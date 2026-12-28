//! The signals of `sym run-plan` in a log that other programs also use.
//!
//! A run submits jobs, looks at them, and ends them in each way. The log is free, in use, or damaged,
//! and a sync can fail. A run can end, and the next one goes on with the same log.
//!
//! Oracles:
//! - a job is one signal for its time and one for its cost, however often the run looks at it;
//! - each signal is in the log, waits for it, or counts as not saved, in the order of the events;
//! - a run tells once how many signals are not saved, and nothing if all are;
//! - the signals of other programs stay.

use core::cell::{Cell, RefCell};
use core::num::{NonZeroU16, NonZeroU32, NonZeroU64};
use core::time::Duration;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use symbiote_adapter_cli::{CliFailureClass, CliFailureDiagnostic, WorkerProgressTelemetry};
use symbiote_babl::{CausalParents, ClaimStatus, GitOid, SignalBody, SignalSource};
use symbiote_babl_runner::telemetry::{
    CostBudgetMicros, DeferredSignalLimit, JobTelemetrySample, LatencyBudgetMs,
    OperationalSignalKind, RunPlanTelemetryEmitter, SignalSinkMode, TelemetryBudget,
    TokenBudgetLimit, build_operational_signal_event,
};
use symbiote_context::ContextId;
use symbiote_event_log::EventId;
use symbiote_kernel::{Fact, FailureKind, JobId, RetrySafetyEvidence, RetryWitnessId};
use symbiote_petri::GuardTag;
use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{
    FileSignalLogStore, ManualClock, RUN_PLAN_TELEMETRY_PRODUCER_ID, SignalLogStore,
};
use symbiote_sim::{SimError, SimRng};

use crate::runner_contract::{Scratch, check, fail};

const RUNS: usize = 3;
const STEPS: usize = 40;
const MOST_MS: u32 = 1_000;
const MOST_TOKENS: u32 = 500;
const MOST_COST: u32 = 300;
/// How many signals wait while the log is in use.
const MOST_WAITING: u16 = 4;
/// The number of another program in the log.
const OTHER: u16 = 77;
const COMMIT: &str = "cccccccccccccccccccccccccccccccccccccccc";

/// Counters returned by [`run_run_signals_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RunSignalsReport {
    saved: usize,
    /// Looks at a job that is already known to be over its budget.
    looked_again: usize,
    waited: usize,
    /// Signals that did not fit in what waits.
    left_out: usize,
    damaged: usize,
    failed_syncs: usize,
    warned: usize,
    quiet: usize,
    foreign: usize,
}

fn made<T, E>(result: Result<T, E>) -> Result<T, SimError> {
    result.map_err(|_| fail("run_signals_fixture"))
}

fn budget() -> Result<TelemetryBudget, SimError> {
    let number = |raw| NonZeroU32::new(raw).ok_or_else(|| fail("run_signals_fixture"));
    Ok(TelemetryBudget {
        max_latency_ms: made(LatencyBudgetMs::try_new(number(MOST_MS)?))?,
        max_total_tokens: made(TokenBudgetLimit::try_new(number(MOST_TOKENS)?))?,
        max_cost_micros: made(CostBudgetMicros::try_new(number(MOST_COST)?))?,
    })
}

fn job_of(id: u64) -> Result<JobId, SimError> {
    let id = NonZeroU64::new(id).ok_or_else(|| fail("run_signals_fixture"))?;
    made(JobId::try_new(id))
}

fn commit() -> Result<GitOid, SimError> {
    made(GitOid::try_new(COMMIT))
}

#[derive(Debug, Clone, Copy, Default)]
struct Job {
    started: u64,
    is_slow: bool,
    is_costly: bool,
}

/// What the run should have done with its signals.
#[derive(Debug)]
struct Account {
    mode: SignalSinkMode,
    waiting: Vec<String>,
    saved: Vec<String>,
    unsaved: usize,
}

struct Run<'a> {
    rng: &'a mut SimRng,
    report: &'a mut RunSignalsReport,
    emitter: RunPlanTelemetryEmitter,
    account: Account,
    jobs: BTreeMap<u64, Job>,
    next_job: u64,
    clock: &'a ManualClock,
    now: u64,
    log: &'a PathBuf,
    /// Another program that has the log open.
    other: Option<FileSignalLogStore>,
    is_damaged: bool,
    syncs: &'a Cell<bool>,
    opened: Rc<RefCell<usize>>,
}

/// The words that tell the signals of a kind apart, and the text that each has.
fn about(kind: OperationalSignalKind, text: &str) -> String {
    format!("{} {text}", kind.as_str())
}

impl Run<'_> {
    /// The run has something to tell, or looks whether the log is free.
    fn expect(&mut self, texts: Vec<String>, is_flush: bool) {
        let tries =
            if is_flush { usize::from(!self.account.waiting.is_empty()) } else { texts.len() };
        let mut texts = texts.into_iter();
        for _ in 0..tries {
            if self.account.mode == SignalSinkMode::LazyPending && self.other.is_none() {
                let waiting = core::mem::take(&mut self.account.waiting);
                if self.is_damaged {
                    self.account.mode = SignalSinkMode::PermanentlyFailed;
                    self.account.unsaved += waiting.len();
                    self.report.damaged += 1;
                } else {
                    self.account.mode = SignalSinkMode::Active;
                    self.account.saved.extend(waiting);
                }
            }
            let Some(text) = texts.next() else { return };
            match self.account.mode {
                SignalSinkMode::Active => self.account.saved.push(text),
                SignalSinkMode::PermanentlyFailed => self.account.unsaved += 1,
                SignalSinkMode::LazyPending => {
                    if self.account.waiting.len() < usize::from(MOST_WAITING) {
                        self.account.waiting.push(text);
                        self.report.waited += 1;
                    } else {
                        self.account.unsaved += 1;
                        self.report.left_out += 1;
                    }
                }
            }
        }
    }

    fn check_account(&self) -> Result<(), SimError> {
        let emitter = &self.emitter;
        check(emitter.sink_mode() == self.account.mode, "run_signals_mode")?;
        let waiting = self.account.waiting.len();
        check(emitter.deferred_signal_count() == waiting, "run_signals_waiting")?;
        let unsaved = u64::try_from(self.account.unsaved + waiting).unwrap_or(u64::MAX);
        check(emitter.unsaved_signal_count() == unsaved, "run_signals_not_saved")
    }

    fn slow(&mut self, id: u64, elapsed: u64, is_done: bool) -> Vec<String> {
        let mut job = self.jobs.get(&id).copied().unwrap_or_default();
        let is_over = elapsed > u64::from(MOST_MS);
        let is_new = is_over && !job.is_slow;
        self.report.looked_again += usize::from(is_over && job.is_slow);
        job.is_slow |= is_over;
        if is_done {
            let _ = self.jobs.remove(&id);
        } else {
            let _ = self.jobs.insert(id, job);
        }
        let text = format!("run-plan latency excursion on job {id}: elapsed {elapsed} ms");
        let text = about(OperationalSignalKind::LatencyExcursion, &text);
        if is_new { vec![text] } else { Vec::new() }
    }

    fn look(&mut self, id: u64) -> Result<(), SimError> {
        let job_id = job_of(id)?;
        let job = self.jobs.get(&id).copied().unwrap_or_default();
        let tokens = u64::try_from(self.rng.next_usize_below(600)).unwrap_or(0);
        let cost = u64::try_from(self.rng.next_usize_below(350)).unwrap_or(0);
        let elapsed_ms = self.now - job.started;
        let mut texts = self.slow(id, elapsed_ms, false);
        let is_costly = tokens > u64::from(MOST_TOKENS) || cost > u64::from(MOST_COST);
        if is_costly && !job.is_costly {
            let text = format!("run-plan token/cost excursion on job {id}: total_tokens {tokens} ");
            texts.push(about(OperationalSignalKind::TokenCostExcursion, &text));
        }
        if let Some(job) = self.jobs.get_mut(&id) {
            job.is_costly |= is_costly;
        }
        self.expect(texts, false);
        let sample =
            JobTelemetrySample { job_id, elapsed_ms, total_tokens: tokens, cost_micros: cost };
        self.emitter.observe_job_telemetry(sample);
        Ok(())
    }

    fn submit(&mut self) -> Result<(), SimError> {
        let id = self.next_job;
        self.next_job += 1;
        let _ = self.jobs.insert(id, Job { started: self.now, ..Job::default() });
        self.tell(
            &Fact::JobSubmitted {
                job: job_of(id)?,
                causes: vec![],
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumed_guidance_count: None,
            },
            None,
            None,
        );
        Ok(())
    }

    fn tell(
        &mut self,
        fact: &Fact,
        failed: Option<&CliFailureDiagnostic>,
        worker: Option<WorkerProgressTelemetry>,
    ) {
        self.emitter.observe_fact_with_clock(self.clock, fact, failed, worker);
    }

    fn end(&mut self, id: u64) -> Result<(), SimError> {
        let job = job_of(id)?;
        let started = self.jobs.get(&id).map_or(self.now, |job| job.started);
        // The worker can have a longer time than the run, as it starts to count earlier.
        let more = self.rng.next_usize_below(3) * 300;
        let elapsed_ms = self.now - started + u64::try_from(more).unwrap_or(0);
        let worker = self.rng.chance_percent(60).then_some(WorkerProgressTelemetry {
            job_id: job,
            elapsed_ms,
            bytes_observed: 1,
            idle_ms: 0,
        });
        let elapsed = if worker.is_some() { elapsed_ms } else { self.now - started };
        let mut texts = self.slow(id, elapsed, true);
        let causes = vec![];
        let (fact, failed) = match self.rng.next_usize_below(5) {
            0 => (Fact::JobCancelled { job, causes }, None),
            1 | 2 => (
                Fact::JobSucceeded {
                    job,
                    output_context_id: ContextId::const_new::<1>(),
                    outcome: GuardTag::const_new::<1>(),
                    proposed_expansion: None,
                    causes,
                },
                None,
            ),
            at => {
                let classes = CliFailureClass::members();
                let class = classes[self.rng.next_usize_below(classes.len())];
                let reason = if self.rng.chance_percent(50) {
                    FailureKind::ValidationRejected
                } else {
                    FailureKind::CapabilityError
                };
                // Some classes need more than their name, and then the run has no details.
                let diagnostic = CliFailureDiagnostic::try_new(class, None, None).ok();
                let diagnostic = diagnostic.filter(|_| at == 3);
                let class = diagnostic.as_ref().map(CliFailureDiagnostic::class);
                let is_refused = class.map_or(reason == FailureKind::ValidationRejected, |class| {
                    [
                        CliFailureClass::EmptyOutput,
                        CliFailureClass::MalformedOutput,
                        CliFailureClass::MissingAssistantText,
                        CliFailureClass::ValidationRejected,
                    ]
                    .contains(&class)
                });
                if is_refused {
                    let text = format!("provider parse rejection on job {id} (");
                    texts.push(about(OperationalSignalKind::ProviderParseRejection, &text));
                }
                (Fact::JobFailed { job, reason, causes }, diagnostic)
            }
        };
        self.expect(texts, false);
        self.tell(&fact, failed.as_ref(), worker);
        Ok(())
    }

    /// The run does not know how the job ended, and tries it again with a new one.
    fn retry(&mut self, id: u64) -> Result<(), SimError> {
        let job = job_of(id)?;
        let new = self.next_job;
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
        let facts = [
            (Fact::JobInDoubt { job, causes: vec![] }, format!("on job {id}: job entered")),
            (
                Fact::RetryEvidenceRecorded { job, evidence, causes: vec![] },
                format!("on job {id}: retry safety"),
            ),
            (
                Fact::JobRetried {
                    superseded: job,
                    replacement: job_of(new)?,
                    evidence_event: made(EventId::try_new(1, 1))?,
                    causes: vec![],
                },
                format!("job {id} retried as replacement job {new}"),
            ),
        ];
        for (fact, text) in facts {
            self.expect(vec![about(OperationalSignalKind::RetryOrInDoubt, &text)], false);
            self.tell(&fact, None, None);
            self.check_account()?;
        }
        let _ = self.jobs.remove(&id);
        self.submit()
    }

    /// Someone else opens, uses, or closes the log.
    fn meddle(&mut self) -> Result<(), SimError> {
        if self.other.take().is_some() {
            return Ok(());
        }
        let opened = FileSignalLogStore::open(self.log);
        let can_open = self.account.mode != SignalSinkMode::Active && !self.is_damaged;
        check(opened.is_ok() == can_open, "run_signals_log_open_twice")?;
        self.other = opened.ok();
        if let Some(other) = &mut self.other
            && self.rng.chance_percent(50)
        {
            let kind = OperationalSignalKind::RetryOrInDoubt;
            let event = build_operational_signal_event(
                kind,
                "of another",
                commit()?,
                CausalParents::empty(),
            );
            let event = event.ok_or_else(|| fail("run_signals_fixture"))?;
            drop(made(other.append_next(OTHER, event))?);
            self.report.foreign += 1;
        }
        Ok(())
    }

    /// The sync of one signal fails. Then it is only sure that no signal is lost without a sign.
    fn fail_sync(&mut self) -> Result<bool, SimError> {
        if self.account.mode != SignalSinkMode::Active {
            return Ok(false);
        }
        self.syncs.set(false);
        let id = self.next_job;
        self.next_job += 1;
        let fact = Fact::JobInDoubt { job: job_of(id)?, causes: vec![] };
        self.tell(&fact, None, None);
        self.syncs.set(true);
        check(self.emitter.unsaved_signal_count() > 0, "run_signals_failed_sync_is_quiet")?;
        check(
            self.emitter.last_persist_error().is_some(),
            "run_signals_failed_sync_has_no_reason",
        )?;
        self.report.failed_syncs += 1;
        Ok(true)
    }

    fn step(&mut self) -> Result<bool, SimError> {
        let _ = self.clock.advance(Duration::from_millis(100));
        self.now += 100;
        let ids: Vec<u64> = self.jobs.keys().copied().collect();
        let id = ids.get(self.rng.next_usize_below(ids.len().max(1))).copied();
        match (self.rng.next_usize_below(100), id) {
            (0..15, _) | (_, None) => self.submit()?,
            (15..60, Some(id)) => self.look(id)?,
            (60..75, Some(id)) => self.end(id)?,
            (75..80, Some(id)) => self.retry(id)?,
            (80..90, _) => self.meddle()?,
            (90..97, _) => {
                self.expect(Vec::new(), true);
                self.emitter.flush_deferred();
            }
            _ => {
                if self.rng.chance_percent(25) && self.fail_sync()? {
                    return Ok(false);
                }
            }
        }
        self.check_account()?;
        Ok(true)
    }

    /// End the run, and check what it tells about its signals.
    fn finish(&mut self) -> Result<(), SimError> {
        self.expect(Vec::new(), true);
        let mut told = Vec::new();
        self.emitter.finish_and_warn(&mut told);
        self.check_account()?;
        let told = String::from_utf8_lossy(&told).into_owned();
        let unsaved = self.account.unsaved + self.account.waiting.len();
        if unsaved == 0 {
            self.report.quiet += 1;
            return check(told.is_empty(), "run_signals_warns_of_nothing");
        }
        self.report.warned += 1;
        let start = format!("symbiote: warning: {unsaved} signal");
        check(told.starts_with(&start) && told.lines().count() == 1, "run_signals_warning")
    }
}

/// Compare the log with the signals that all runs saved.
fn check_log(log: &PathBuf, saved: &[String], foreign: usize) -> Result<(), SimError> {
    if !log.exists() {
        return check(saved.is_empty() && foreign == 0, "run_signals_no_log");
    }
    let read =
        FileSignalLogStore::load_readonly(log).map_err(|_| fail("run_signals_log_not_readable"))?;
    let (mut own, mut others, mut last) = (Vec::new(), 0, None);
    for signal in read.accepted() {
        let event = signal.payload();
        if *signal.id().producer() == OTHER {
            others += 1;
            continue;
        }
        check(*signal.id().producer() == RUN_PLAN_TELEMETRY_PRODUCER_ID, "run_signals_producer")?;
        let is_right = event.source() == SignalSource::RunPlanTelemetry
            && event.status() == ClaimStatus::Observed
            && event.commit_oid().as_str() == COMMIT;
        check(is_right, "run_signals_event")?;
        let parents: Vec<EventId> = event.causal_parents().as_slice().to_vec();
        check(parents == last.into_iter().collect::<Vec<_>>(), "run_signals_order")?;
        last = Some(signal.id());
        if let SignalBody::Observation(seen) = event.body() {
            own.push(seen.summary.as_str().to_owned());
        }
    }
    check(others == foreign, "run_signals_of_others")?;
    check(own.len() == saved.len(), "run_signals_number")?;
    let is_same = own.iter().zip(saved).all(|(own, saved)| {
        saved.split_once(' ').is_some_and(|(_, text)| own.contains(text.trim_end()))
    });
    check(is_same, "run_signals_text")
}

/// Run plans with jobs that take too long, while others use the log.
pub(crate) fn run_run_signals_chaos(seed: u64) -> Result<RunSignalsReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x77a1_03bd);
    let mut report = RunSignalsReport::default();
    let dir = Scratch::new().ok_or_else(|| fail("run_signals_fixture"))?;
    let log = dir.path().join("signals.jsonl");
    let clock = ManualClock::new();
    let syncs = Rc::new(Cell::new(true));
    let asked = Rc::clone(&syncs);
    let sync = move |_: &fs::File| {
        if asked.get() { Ok(()) } else { Err(std::io::Error::other("made to fail")) }
    };
    let limit = NonZeroU16::new(MOST_WAITING).ok_or_else(|| fail("run_signals_fixture"))?;
    let limit = made(DeferredSignalLimit::try_new(limit))?;
    let mut saved = Vec::new();
    let mut now = 0;
    with_sync(Rc::new(sync), || {
        for _ in 0..RUNS {
            let whole = fs::read(&log).unwrap_or_default();
            let is_damaged = rng.chance_percent(15);
            if is_damaged {
                made(fs::write(&log, [whole.as_slice(), b"{\"no\"}\n"].concat()))?;
            }
            let tries = Rc::new(RefCell::new(0));
            let (path, opens) = (log.clone(), Rc::clone(&tries));
            let opener = Box::new(move || {
                *opens.borrow_mut() += 1;
                let store = FileSignalLogStore::open(&path)?;
                Ok(Box::new(store) as Box<dyn SignalLogStore>)
            });
            let emitter = RunPlanTelemetryEmitter::lazy_with_opener_and_limit(
                opener,
                commit()?,
                budget()?,
                limit,
            );
            let mut run = Run {
                rng: &mut rng,
                report: &mut report,
                emitter,
                account: Account {
                    mode: SignalSinkMode::LazyPending,
                    waiting: Vec::new(),
                    saved: Vec::new(),
                    unsaved: 0,
                },
                jobs: BTreeMap::new(),
                next_job: 1,
                clock: &clock,
                now,
                log: &log,
                other: None,
                is_damaged,
                syncs: &syncs,
                opened: tries,
            };
            let mut is_sure = true;
            for _ in 0..STEPS {
                is_sure = run.step()?;
                if !is_sure {
                    break;
                }
            }
            if is_sure {
                run.finish()?;
            }
            now = run.now;
            let count = *run.opened.borrow();
            // A damaged log is read once, and not again for each signal.
            check(!is_damaged || count <= 1 || run.report.waited > 0, "run_signals_reads_again")?;
            let account = core::mem::take(&mut run.account.saved);
            drop(run);
            if is_damaged {
                let kept = fs::read(&log).unwrap_or_default();
                let is_kept = kept == [whole.as_slice(), b"{\"no\"}\n"].concat();
                check(is_kept, "run_signals_damaged_log_changed")?;
                made(fs::write(&log, &whole))?;
            }
            saved.extend(account);
            report.saved = saved.len();
            if is_sure {
                check_log(&log, &saved, report.foreign)?;
            } else {
                // The log can have the signal whose sync failed, or not.
                let read = FileSignalLogStore::load_readonly(&log)
                    .map_err(|_| fail("run_signals_log_not_readable"))?;
                let known = saved.len() + report.foreign;
                check((known..=known + 1).contains(&read.len()), "run_signals_after_a_failure")?;
                return Ok(());
            }
        }
        Ok(())
    })?;
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-49`).
#[test]
fn each_signal_of_a_run_is_saved_or_counted() {
    let mut total = [0_usize; 9];
    for seed in 1..=150 {
        let ran = run_run_signals_chaos(seed);
        assert!(ran.is_ok(), "run signals seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        for (sum, count) in total.iter_mut().zip([
            ran.saved,
            ran.looked_again,
            ran.waited,
            ran.left_out,
            ran.damaged,
            ran.failed_syncs,
            ran.warned,
            ran.quiet,
            ran.foreign,
        ]) {
            *sum += count;
        }
    }
    assert!(total.iter().all(|count| *count > 0), "{total:?}");
}
