//! Jobs whose reports come partly with and partly without sequence numbers.
//!
//! `noisy_reports` chooses one kind for a whole session. Here each job has a script of up to
//! three parts: reports without a number, then some numbered from 1, then some without again.
//! When the kind changes, and now and then in between, another worker takes the job over, after a
//! crash of the coordinator or because it is swapped in. A numbered worker sends all its reports
//! again. A crash can also lose an acknowledgement, so that the worker still holds a report that
//! is settled already, and it can come after a report was delivered but before it was settled.
//!
//! Now and then two workers give one number, the last or an older one, to different reports. Only the first one may count,
//! and the coordinator must tell that it dropped the other, and if the first one was stored. Only
//! if the first one was refused, and the coordinator died or settled other reports after that,
//! nothing is left to compare the other with, and it is dropped without a word.
//!
//! Oracles:
//! - every report is settled exactly once, in the order of the script, and as the kernel must
//!   settle it;
//! - after each report the store holds exactly the cursor after the last number of each job, and
//!   none for a job without numbers;
//! - the worker does not hold a settled report any more, also after a lost acknowledgement.

use std::collections::BTreeMap;

use symbiote_atlas::{InMemoryPatternCatalog, sequence};
use symbiote_context::{Context, ContextStore};
use symbiote_kernel::{CapabilityId, Fact, JobId, SessionId};
use symbiote_petri::GuardTag;
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogStore as _, InMemoryEventLogStore, JobReportCursor,
    JobReportSeq, ReportDropCause, ReportOrderError, ReportRefusalReason, SequencedWorkerReport,
    TickOutcome, WORKER_PRODUCER, WorkerPort as _, WorkerReport,
};
use symbiote_sim::{SimError, SimRng};

use super::noisy_reports::{Noisy, NoisyCoordinator, check, fail, policy};

const SESSIONS: usize = 6;
const MAX_TICKS: usize = 400;

/// Counters returned by [`run_mixed_report_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct MixedReportReport {
    /// Jobs with a report without a number before the first numbered one.
    plain_first: usize,
    /// Jobs with a report without a number after a numbered one.
    plain_last: usize,
    refused: usize,
    /// Numbered reports that arrived again after they were settled.
    resent: usize,
    /// Workers that took over in the middle of a job after a crash.
    crash_takeovers: usize,
    /// Workers that were swapped in in the middle of a job without a crash.
    swaps: usize,
    /// Crashes after a report was delivered but before it was settled.
    unsettled_crashes: usize,
    /// Crashes after which the worker still held a settled report.
    lost_acknowledgements: usize,
    /// Crashes after which the worker had not even noted that it delivered the settled report.
    forgotten_deliveries: usize,
    /// Different reports with a number that was settled before the last one.
    old_numbers: usize,
    /// Numbers that two workers gave to different reports: the first report was refused or
    /// accepted without a crash after it, then the same with a crash.
    rivals: [usize; 4],
}

/// One report of a job, as its script has it.
#[derive(Debug, Clone)]
struct Step {
    report: WorkerReport<String>,
    number: Option<JobReportSeq>,
    /// Whether the kernel must accept it.
    is_good: bool,
}

/// The job that runs.
#[derive(Debug)]
struct Current {
    job: JobId,
    steps: Vec<Step>,
    done: usize,
}

impl Current {
    fn next(&self) -> Option<&Step> {
        self.steps.get(self.done)
    }
}

/// What a job sends: it starts, is in doubt up to twice, and succeeds.
fn script(rng: &mut SimRng, job: JobId) -> Result<Vec<Step>, SimError> {
    let mut reports = vec![(WorkerReport::Started { job }, true)];
    if rng.chance_percent(40) {
        reports.push((WorkerReport::Started { job }, false));
    }
    for _ in 0..rng.next_usize_below(3) {
        reports.push((WorkerReport::InDoubt { job }, true));
        reports.push((WorkerReport::Reconciled { job }, true));
    }
    let success = WorkerReport::Succeeded {
        job,
        outcome: GuardTag::const_new::<1>(),
        context_delta: vec![format!("o{}", job.as_u64())],
        expansion: None,
    };
    reports.push((success, true));
    let first = rng.next_usize_below(reports.len() + 1);
    let end = if rng.chance_percent(60) {
        reports.len()
    } else {
        first + rng.next_usize_below(reports.len() - first + 1)
    };
    let mut steps = Vec::new();
    let mut last = 0;
    for (at, (report, is_good)) in reports.into_iter().enumerate() {
        let number = if (first..end).contains(&at) {
            last += 1;
            Some(JobReportSeq::try_from_u64(last).ok_or_else(|| fail("mixed_fixture"))?)
        } else {
            None
        };
        steps.push(Step { report, number, is_good });
    }
    Ok(steps)
}

/// Whether `fact` is what the kernel records for `report`.
fn records(fact: &Fact, report: &WorkerReport<String>) -> bool {
    match report {
        WorkerReport::Started { job } | WorkerReport::Reconciled { job } => {
            matches!(fact, Fact::JobRunning { job: ran, .. } if ran == job)
        }
        WorkerReport::InDoubt { job } => {
            matches!(fact, Fact::JobInDoubt { job: doubted, .. } if doubted == job)
        }
        WorkerReport::Succeeded { job, .. } => {
            matches!(fact, Fact::JobSucceeded { job: done, .. } if done == job)
        }
        WorkerReport::RetryEvidence { .. }
        | WorkerReport::CancelAcknowledged { .. }
        | WorkerReport::NotDone { .. }
        | WorkerReport::Failed { .. }
        | WorkerReport::LateNotification { .. } => false,
    }
}

/// The coordinator dies, and a new one recovers from its store with `worker`.
fn recover(coord: &NoisyCoordinator, worker: Noisy) -> Result<NoisyCoordinator, SimError> {
    Coordinator::recover(
        coord.store().clone(),
        InMemoryPatternCatalog::new(),
        worker,
        DeterministicEnv::new(),
        policy(),
        coord.contexts().clone(),
    )
    .map_err(SimError::Runtime)
}

struct World {
    coord: NoisyCoordinator,
    current: Option<Current>,
    /// The job whose reports the worker holds, and if they have numbers.
    loaded: Option<(JobId, bool)>,
    /// The cursor after the last settled number of each job.
    cursors: BTreeMap<JobId, JobReportCursor>,
    accepted: usize,
    refused: usize,
    report: MixedReportReport,
}

impl World {
    fn new(jobs: usize, report: MixedReportReport) -> Result<Self, SimError> {
        let capability = |i: usize| u16::try_from(20 + i).ok().and_then(CapabilityId::try_from_u16);
        let net = sequence((0..jobs).filter_map(capability).collect())
            .map_err(|_| fail("mixed_fixture"))?;
        let mut coord: NoisyCoordinator = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            Noisy::new(),
            DeterministicEnv::new(),
            policy(),
            ContextStore::new(),
        );
        let init = Context::try_new(vec!["root".to_owned()]).unwrap_or_default();
        drop(
            coord
                .start_session(SessionId::const_new::<1>(), net, init, GuardTag::const_new::<1>())
                .map_err(SimError::Runtime)?,
        );
        Ok(Self {
            coord,
            current: None,
            loaded: None,
            cursors: BTreeMap::new(),
            accepted: 0,
            refused: 0,
            report,
        })
    }

    /// Draw the reports of a job that has just been dispatched.
    fn begin_job(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let Some(job) = self.coord.worker().dispatched().last().copied() else {
            return Ok(());
        };
        if let Some(current) = &self.current {
            if current.job == job {
                return Ok(());
            }
            check(current.next().is_none(), "mixed_job_ended_early")?;
        }
        let steps = script(rng, job)?;
        let first = steps.iter().position(|step| step.number.is_some());
        let is_last_plain = steps.last().is_some_and(|step| step.number.is_none());
        self.report.plain_first += usize::from(first.is_some_and(|at| at > 0));
        self.report.plain_last += usize::from(first.is_some() && is_last_plain);
        self.current = Some(Current { job, steps, done: 0 });
        Ok(())
    }

    /// Let another worker take over if the worker does not hold the next report.
    fn change_worker(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let Some(current) = &self.current else { return Ok(()) };
        let Some(next) = current.next() else { return Ok(()) };
        let kind = Some((current.job, next.number.is_some()));
        if self.loaded == kind {
            return Ok(());
        }
        let is_midway = usize::from(current.done > 0);
        let successor = self.coord.worker().successor()?;
        if rng.chance_percent(50) {
            self.coord = recover(&self.coord, successor)?;
            self.report.crash_takeovers += is_midway;
        } else {
            *self.coord.worker_mut() = successor;
            // The new worker learns on the next tick what the store knows.
            let idle = self.coord.tick().map_err(SimError::Runtime)?;
            check(matches!(idle, TickOutcome::Blocked(_)), "mixed_swap_not_idle")?;
            self.report.swaps += is_midway;
        }
        self.loaded = kind;
        self.load()
    }

    /// Give the worker the next reports that are of one kind. A numbered worker sends all its
    /// reports again, and may only get rid of the new ones.
    fn load(&mut self) -> Result<(), SimError> {
        let Some(Current { steps, done, .. }) = &self.current else { return Ok(()) };
        let worker = self.coord.worker_mut();
        if steps.get(*done).is_some_and(|step| step.number.is_none()) {
            let plain = steps.iter().skip(*done).take_while(|step| step.number.is_none());
            return plain.into_iter().try_for_each(|step| worker.send(step.report.clone(), None));
        }
        for (at, step) in steps.iter().enumerate() {
            let Some(seq) = step.number else { continue };
            let sent = SequencedWorkerReport { seq, report: step.report.clone() };
            let taken = worker.enqueue_numbered(sent);
            let is_right = if at < *done {
                self.report.resent += 1;
                matches!(taken, Err(ReportOrderError::StaleReportSeq { .. }))
            } else {
                taken.is_ok()
            };
            check(is_right, "mixed_wrong_next_number")?;
        }
        Ok(())
    }

    /// Note that the next report was settled, and compare the store with that.
    fn settle(&mut self, outcome: &TickOutcome) -> Result<Step, SimError> {
        let event = if let TickOutcome::Progressed(event) = outcome { Some(event) } else { None };
        let current = self.current.as_mut().ok_or_else(|| fail("mixed_no_job"))?;
        let step = current.next().cloned().ok_or_else(|| fail("mixed_report_repeated"))?;
        current.done += 1;
        let is_right = event
            .map_or(!step.is_good, |event| step.is_good && records(event.payload(), &step.report));
        check(is_right, "mixed_wrong_outcome")?;
        self.accepted += usize::from(event.is_some());
        self.refused += usize::from(event.is_none());
        self.report.refused += usize::from(event.is_none());
        if let TickOutcome::ReportRefused { id, reason } = outcome {
            let reasons = self.coord.store().rejected_reasons();
            let is_stored = reasons
                .last()
                .is_some_and(|(last, text)| last == id && text.ends_with(&reason.to_string()));
            check(is_stored, "mixed_other_refusal_stored")?;
            let is_domain = matches!(reason, ReportRefusalReason::DomainRejected(_));
            check(is_domain, "mixed_wrong_refusal_reason")?;
        }
        if let Some(number) = step.number {
            let after = JobReportSeq::try_from_u64(number.as_u64() + 1)
                .map_or(JobReportCursor::Exhausted, JobReportCursor::Next);
            let _old = self.cursors.insert(current.job, after);
        }
        self.check_store()?;
        Ok(step)
    }

    /// The store must hold what the coordinator knows. `check_store_parity` does not fit, because
    /// it takes each report of a job with a cursor for a numbered one.
    fn check_store(&self) -> Result<(), SimError> {
        let store = self.coord.store();
        check(store.job_report_cursors() == self.cursors, "mixed_cursors")?;
        let stored = store.load_snapshot().map_err(|_| fail("mixed_store_not_read"))?;
        let view = self.coord.view();
        let log = view.event_log();
        check(stored.accepted.as_slice() == log.accepted(), "mixed_stored_events")?;
        let is_same = stored.rejected.len() == log.rejected().len()
            && stored.rejected.iter().all(|id| log.rejected().contains(id));
        check(is_same, "mixed_stored_refusals")
    }

    /// Two workers give the next number of the job to different reports.
    ///
    /// The first one holds the report of the script when the coordinator recovers, and before the
    /// next tick the second one is swapped in.
    fn settle_with_rival(&mut self, does_crash: bool) -> Result<(), SimError> {
        let current = self.current.as_ref().ok_or_else(|| fail("mixed_no_job"))?;
        let step = current.next().cloned().ok_or_else(|| fail("mixed_no_step"))?;
        let number = step.number.ok_or_else(|| fail("mixed_no_number"))?;
        let job = current.job;
        self.report.swaps += usize::from(current.done > 0);

        let mut first = self.coord.worker().clone();
        check(first.poll_durable_report().as_ref() == Some(&step.report), "mixed_rival_first")?;
        self.coord = recover(&self.coord, first)?;
        *self.coord.worker_mut() = self.rival(&step.report, number)?;

        let first_told = self.coord.tick().map_err(SimError::Runtime)?;
        let is_settled =
            matches!(first_told, TickOutcome::Progressed(_) | TickOutcome::ReportRefused { .. });
        check(is_settled, "mixed_rival_came_first")?;
        drop(self.settle(&first_told)?);
        if does_crash {
            // It dies twice before it could tell that it drops the second report.
            for _ in 0..2 {
                self.coord = recover(&self.coord, self.coord.worker().clone())?;
            }
        }
        self.report.rivals[2 * usize::from(does_crash) + usize::from(step.is_good)] += 1;
        // After a crash nothing is left to compare the second report with if the first was refused.
        self.expect_dropped(job, number, step.is_good, step.is_good || !does_crash)
    }

    /// Another worker that holds a report different from `report` with the same number.
    fn rival(
        &self,
        report: &WorkerReport<String>,
        number: JobReportSeq,
    ) -> Result<Noisy, SimError> {
        let job = report.job_id();
        let other = if matches!(report, WorkerReport::InDoubt { .. }) {
            WorkerReport::Reconciled { job }
        } else {
            WorkerReport::InDoubt { job }
        };
        let mut rival = self.coord.worker().successor()?;
        rival.restore_job_report_cursor(job, JobReportCursor::Next(number));
        rival.send(other, Some(number))?;
        check(rival.poll_durable_report().is_some(), "mixed_rival_not_held")?;
        Ok(rival)
    }

    /// The next tick must drop the held report, because its number belongs to a settled one, and
    /// must say so if `is_told`.
    fn expect_dropped(
        &mut self,
        job: JobId,
        number: JobReportSeq,
        is_recorded: bool,
        is_told: bool,
    ) -> Result<(), SimError> {
        let told = self.coord.tick().map_err(SimError::Runtime)?;
        let cause = ReportDropCause::NumberUsed { seq: number, other_recorded: is_recorded };
        let is_right = if is_told {
            told == TickOutcome::ReportDropped { job, cause }
        } else {
            matches!(told, TickOutcome::Blocked(_))
        };
        check(is_right, "mixed_rival_not_dropped")?;
        check(self.coord.worker().unacknowledged_report().is_none(), "mixed_rival_still_held")?;
        self.loaded = None;
        self.check_store()
    }

    /// Another worker uses a number again that was settled before the last one. Gives `false` if
    /// the job has no such number.
    fn reuse_old_number(&mut self, rng: &mut SimRng) -> Result<bool, SimError> {
        let Some(Current { job, steps, done }) = &self.current else { return Ok(false) };
        let numbered = |step: &Step| step.number.map(|number| (step.clone(), number));
        let mut old: Vec<_> = steps.iter().take(*done).filter_map(numbered).collect();
        drop(old.pop());
        if *done == steps.len() || old.is_empty() {
            return Ok(false);
        }
        let (step, number) = old.swap_remove(rng.next_usize_below(old.len()));
        let job = *job;
        let rival = self.rival(&step.report, number)?;
        if rng.chance_percent(50) {
            self.coord = recover(&self.coord, rival)?;
        } else {
            *self.coord.worker_mut() = rival;
        }
        self.report.old_numbers += 1;
        // The log keeps no content of a refused report, so that the new worker is told nothing.
        self.expect_dropped(job, number, step.is_good, step.is_good)?;
        Ok(true)
    }

    /// One tick, or one report with a rival. Gives `true` when the session is complete.
    fn step(&mut self, rng: &mut SimRng) -> Result<bool, SimError> {
        self.begin_job(rng)?;
        if rng.chance_percent(15) && self.reuse_old_number(rng)? {
            return Ok(false);
        }
        self.change_worker(rng)?;
        let next = self.current.as_ref().and_then(Current::next);
        if next.is_some_and(|step| {
            step.number.is_some() && rng.chance_percent(if step.is_good { 20 } else { 70 })
        }) {
            let does_crash = rng.chance_percent(50);
            return self.settle_with_rival(does_crash).map(|()| false);
        }

        // A repeated report without a number looks like the stored one after a crash.
        let is_distinct = next.is_some_and(|step| step.is_good || step.number.is_some());
        if is_distinct && rng.chance_percent(20) {
            let mut holder = self.coord.worker().clone();
            if holder.poll_durable_report().is_some() {
                self.coord = recover(&self.coord, holder)?;
                self.report.unsettled_crashes += 1;
            }
        }
        let mut before = self.coord.worker().clone();
        let undelivered = before.clone();
        let outcome = self.coord.tick().map_err(SimError::Runtime)?;
        match &outcome {
            TickOutcome::Progressed(event)
                if *event.id().producer() == WORKER_PRODUCER.as_u16() => {}
            TickOutcome::ReportRefused { .. } => {}
            TickOutcome::Completed(_) => return self.check_end().map(|()| true),
            TickOutcome::Stuck(_) | TickOutcome::ReportDropped { .. } => {
                return Err(SimError::SessionDidNotComplete(outcome.kind()));
            }
            TickOutcome::Progressed(_) | TickOutcome::Blocked(_) | TickOutcome::Idle => {
                return Ok(false);
            }
        }
        let step = self.settle(&outcome)?;
        check(
            before.poll_durable_report().as_ref() == Some(&step.report)
                && before.unacknowledged_report_seq() == step.number,
            "mixed_report_out_of_order",
        )?;
        // A takeover would hide a report that is still held.
        let held = self.coord.worker().unacknowledged_report();
        check(held.is_none(), "mixed_report_not_acknowledged")?;
        if rng.chance_percent(20) {
            self.loaded = None;
        }
        // Without a number nobody can know that a report was refused before.
        let is_known = step.is_good || step.number.is_some();
        if is_known && rng.chance_percent(30) {
            self.coord = recover(&self.coord, before)?;
            let held = self.coord.worker().unacknowledged_report();
            check(held.is_none(), "mixed_settled_report_still_held")?;
            self.report.lost_acknowledgements += 1;
        } else if step.number.is_some() && rng.chance_percent(30) {
            // The worker also forgot that it delivered the report.
            self.coord = recover(&self.coord, undelivered)?;
            let after = self.current.as_ref().and_then(Current::next);
            let wanted = after.filter(|step| step.number.is_some()).map(|step| &step.report);
            let sent = self.coord.worker().clone().poll_durable_report();
            check(sent.as_ref() == wanted, "mixed_settled_report_sent_again")?;
            self.report.forgotten_deliveries += 1;
        }
        Ok(false)
    }

    fn check_end(&self) -> Result<(), SimError> {
        let is_done = self.current.as_ref().is_some_and(|current| current.next().is_none());
        check(is_done, "mixed_report_missing")?;
        let view = self.coord.view();
        let events = view.event_log().accepted().iter();
        let stored = events.filter(|event| *event.id().producer() == WORKER_PRODUCER.as_u16());
        let is_exact =
            stored.count() == self.accepted && view.event_log().rejected().len() == self.refused;
        check(is_exact, "mixed_report_count")?;
        self.check_store()
    }
}

/// Run sessions whose jobs are reported on with and without sequence numbers.
pub(crate) fn run_mixed_report_chaos(seed: u64) -> Result<MixedReportReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x0058_0060);
    let mut report = MixedReportReport::default();
    for _ in 0..SESSIONS {
        let jobs = 1 + rng.next_usize_below(3);
        let mut world = World::new(jobs, report)?;
        let mut is_complete = false;
        for _tick in 0..MAX_TICKS {
            is_complete = world.step(&mut rng)?;
            if is_complete {
                break;
            }
        }
        check(is_complete, "mixed_session_too_long")?;
        check(world.coord.worker().dispatched().len() == jobs, "mixed_job_missing")?;
        report = world.report;
    }
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-42`).
#[test]
fn jobs_mix_reports_with_and_without_numbers() {
    let mut total = MixedReportReport::default();
    for seed in 1u64..=12 {
        let report = run_mixed_report_chaos(seed);
        assert!(report.is_ok(), "mixed report seed {seed}: {report:?}");
        let report = report.unwrap_or_default();
        total.plain_first += report.plain_first;
        total.plain_last += report.plain_last;
        total.refused += report.refused;
        total.resent += report.resent;
        total.crash_takeovers += report.crash_takeovers;
        total.swaps += report.swaps;
        total.unsettled_crashes += report.unsettled_crashes;
        total.lost_acknowledgements += report.lost_acknowledgements;
        total.forgotten_deliveries += report.forgotten_deliveries;
        total.old_numbers += report.old_numbers;
        for (sum, count) in total.rivals.iter_mut().zip(report.rivals) {
            *sum += count;
        }
    }
    let least = [
        total.plain_first,
        total.plain_last,
        total.refused,
        total.resent,
        total.crash_takeovers,
        total.swaps,
        total.unsettled_crashes,
        total.lost_acknowledgements,
        total.forgotten_deliveries,
        total.old_numbers,
    ];
    assert!(least.iter().chain(&total.rivals).all(|count| *count >= 3), "{total:?}");
}
