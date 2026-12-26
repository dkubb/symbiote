//! Inactivity timeout of `ConcurrentCliWorkerPort` (ACLI-24).
//!
//! Scripted processes write output, stay silent, get heartbeats, end, or refuse to die, on a
//! virtual clock that often stops one millisecond before, at, or after a limit. A small
//! account of each job says what must happen at each poll.
//!
//! Oracles:
//! - a process with new output or a heartbeat inside the inactivity limit is never stopped
//!   before the hard limit, however long it runs;
//! - a process silent for the whole inactivity limit is killed at that poll and ends
//!   `Failed(TimedOut)` with the class `LivenessTimedOut`; at the hard limit the class is
//!   `TimedOut`; without an inactivity limit only the hard one counts;
//! - output that is ready before the hard limit is taken, also after a long silence;
//! - while a kill is refused the job stays owned and unreported, keeps its reason, and is
//!   killed again one time at each poll; nothing else is ever killed;
//! - a heartbeat is taken for a running process only, and telemetry gives the bytes and the
//!   elapsed and idle time of the account, for a finished job those when its end was known.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use symbiote_adapter_cli::{
    CliFailureClass, CliFailureDiagnostic, CliProviderConfig, CliProviderKind, CliTimeoutSecs,
    CommandSpec, ConcurrentCliWorkerPort, LivenessState, LivenessTimeoutSecs, ProcessError,
    ProcessExit, ProcessOutput, ProcessSpawner, SpawnedProcess,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, EpochMillis, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{
    DispatchedJob, MonotonicInstant, WorkerJobOwnership, WorkerPort, WorkerReport,
};

use symbiote_sim::{OracleError, SimClock, SimError, SimRng, SimTempIdPort};

const WORLDS: usize = 6;
const ANSWER: &str = r#"{"outcome":1,"context_delta":["done"]}"#;

/// How many jobs of a seed ended in each way.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LivenessReport {
    /// Jobs that ended with their own output.
    pub answered: usize,
    /// Of `answered`, those that ran for longer than the inactivity limit.
    pub outlived_the_limit: usize,
    /// Jobs stopped for their silence.
    pub stalled: usize,
    /// Jobs stopped at the hard limit.
    pub timed_out: usize,
    /// Stops whose first kill was refused.
    pub refused_kills: usize,
    /// Heartbeats taken.
    pub heartbeats: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

/// Names for the temporary files of a worker, in a new directory of its own.
#[derive(Debug)]
struct TempIds {
    dir: PathBuf,
    ids: Arc<SimTempIdPort>,
}

impl TempIds {
    /// An old run with the same process id can have left its directories, so taken names are
    /// skipped.
    fn new() -> Result<Self, SimError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let made = (0..4_096).find_map(|_| {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let name = format!("symbiote-inactivity-{}-{n}", std::process::id());
            let dir = std::env::temp_dir().join(name);
            std::fs::create_dir(&dir).ok().map(|()| dir)
        });
        let dir = made.ok_or_else(|| fail("liveness_temp_dir"))?;
        let ids = Arc::new(SimTempIdPort::new(&dir, core::num::NonZeroU32::MIN));
        Ok(Self { dir, ids })
    }

    fn port(&self) -> Arc<SimTempIdPort> {
        Arc::clone(&self.ids)
    }

    /// Whether every temporary file was removed again.
    fn is_empty(&self) -> bool {
        std::fs::read_dir(&self.dir).is_ok_and(|mut files| files.next().is_none())
    }
}

impl Drop for TempIds {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.dir));
    }
}

/// What the process of one job does, and what was done to it.
#[derive(Debug, Default)]
struct Script {
    bytes: u64,
    ended: bool,
    refusals: usize,
    kills: usize,
    stopped: bool,
}

#[derive(Debug, Clone, Default)]
struct Process(Arc<Mutex<Script>>);

impl Process {
    fn script(&self) -> MutexGuard<'_, Script> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl SpawnedProcess for Process {
    fn try_wait(&mut self) -> Result<Option<ProcessOutput>, ProcessError> {
        let ended = self.script().ended;
        Ok(ended.then(|| ProcessOutput::new(ProcessExit::SUCCESS, ANSWER, String::new())))
    }

    fn kill(&mut self) -> Result<(), ProcessError> {
        let mut script = self.script();
        script.kills += 1;
        if script.kills > script.refusals {
            script.stopped = true;
            return Ok(());
        }
        Err(ProcessError::IoFailed("scripted kill refusal".to_owned()))
    }

    fn observed_output_bytes(&self) -> u64 {
        self.script().bytes
    }
}

#[derive(Debug, Default)]
struct Spawner(VecDeque<Process>);

impl ProcessSpawner for Spawner {
    type Handle = Process;

    fn spawn(&mut self, _spec: &CommandSpec) -> Result<Process, ProcessError> {
        self.0.pop_front().ok_or(ProcessError::NoScriptedResponse)
    }
}

type Port = ConcurrentCliWorkerPort<Spawner, Arc<SimClock>, Arc<SimTempIdPort>>;

/// How a job must end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Answered,
    Stalled,
    TimedOut,
}

/// The account of one job.
#[derive(Debug)]
struct Account {
    process: Process,
    started: u64,
    /// The last poll that saw new output, or the last heartbeat.
    active: u64,
    seen_bytes: u64,
    end: Option<End>,
    /// When the port first had to act on `end`.
    ended_at: u64,
    /// The poll at which the process was gone.
    over_at: Option<u64>,
}

#[derive(Debug)]
struct Limits {
    hard: CliTimeoutSecs,
    liveness: Option<LivenessTimeoutSecs>,
}

impl Account {
    /// What a poll at `now` must find.
    fn poll(&mut self, now: u64, limits: &Limits) {
        if self.end.is_some() {
            return;
        }
        let script = self.process.script();
        let end = if now - self.started >= limits.hard.as_millis() {
            Some(End::TimedOut)
        } else if script.ended {
            // The answer itself is new output, if it is longer than what was seen.
            if ANSWER.len() as u64 > self.seen_bytes {
                self.active = now;
            }
            Some(End::Answered)
        } else {
            if script.bytes > self.seen_bytes {
                self.seen_bytes = script.bytes;
                self.active = now;
            }
            let silent = limits.liveness.is_some_and(|l| now - self.active >= l.as_millis());
            silent.then_some(End::Stalled)
        };
        if end.is_some() {
            self.end = end;
            self.ended_at = now;
        }
    }

    /// The process has to be killed at this poll.
    fn must_stop(&self) -> bool {
        matches!(self.end, Some(End::Stalled | End::TimedOut)) && !self.process.script().stopped
    }

    /// The job has an end that the port may report.
    fn is_over(&self) -> bool {
        match self.end {
            None => false,
            Some(End::Answered) => true,
            Some(End::Stalled | End::TimedOut) => self.process.script().stopped,
        }
    }
}

#[derive(Debug)]
struct World {
    port: Port,
    clock: Arc<SimClock>,
    now: u64,
    limits: Limits,
    jobs: BTreeMap<JobId, Account>,
    reported: BTreeMap<JobId, WorkerReport<String>>,
}

impl World {
    fn new(rng: &mut SimRng, temp: &TempIds) -> Result<Self, SimError> {
        let seconds = |n: usize| u16::try_from(n).ok().and_then(core::num::NonZeroU16::new);
        let hard = seconds(3 + rng.next_usize_below(6))
            .and_then(|n| CliTimeoutSecs::try_new(n).ok())
            .ok_or_else(|| fail("liveness_hard_limit"))?;
        // Mostly shorter than the hard limit, as in the specification.
        let liveness = match rng.next_usize_below(8) {
            0 => None,
            1 => seconds(usize::from(hard.as_u16()) + rng.next_usize_below(2)),
            _ => seconds(1 + rng.next_usize_below(2)),
        };
        let liveness = liveness.and_then(|n| LivenessTimeoutSecs::try_new(n).ok());
        let provider = [CliProviderKind::Agy, CliProviderKind::Codex][rng.next_usize_below(2)];
        let now = rng.next_u64() % 1_000_000;
        let clock = Arc::new(SimClock::with_origin(
            MonotonicInstant::from_millis(now),
            EpochMillis::from_millis(1_700_000_000_000),
        ));
        let config = CliProviderConfig::new(provider)
            .with_timeout_secs(hard)
            .with_liveness_timeout_secs(liveness);
        let port = ConcurrentCliWorkerPort::with_clock_and_temp_id(
            config,
            Spawner::default(),
            Arc::clone(&clock),
            temp.port(),
            Vec::new(),
        );
        let limits = Limits { hard, liveness };
        let (jobs, reported) = (BTreeMap::new(), BTreeMap::new());
        Ok(Self { port, clock, now, limits, jobs, reported })
    }

    fn start(&mut self, id: u64, refusals: usize) -> Result<(), SimError> {
        let job = JobId::try_from_u64(id).ok_or_else(|| fail("liveness_job"))?;
        let process = Process::default();
        process.script().refusals = refusals;
        self.port.spawner_mut().0.push_back(process.clone());
        let dispatched = self.port.dispatch(DispatchedJob {
            job_id: job,
            scope: ROOT_SCOPE_ID,
            transition: TransitionId::const_new::<1>(),
            input: EffectiveInput::new(
                CapabilityId::const_new::<7>(),
                Context::try_new(vec!["goal".to_owned()]).unwrap_or_default(),
            ),
            deadline_epoch_ms: None,
        });
        dispatched.map_err(|_| fail("liveness_dispatch"))?;
        check(
            matches!(self.port.poll_report(), Some(WorkerReport::Started { job: started }) if started == job),
            "liveness_started",
        )?;
        let (started, seen_bytes) = (self.now, 0);
        let account = Account {
            process,
            started,
            active: started,
            seen_bytes,
            end: None,
            ended_at: 0,
            over_at: None,
        };
        let _new = self.jobs.insert(job, account);
        Ok(())
    }

    /// Time until a limit of a running job, or a little before or after it.
    fn step(&self, rng: &mut SimRng) -> u64 {
        let limits: Vec<u64> = (self.jobs.values())
            .filter(|job| job.end.is_none())
            .flat_map(|job| {
                let silent = self.limits.liveness.map(|l| job.active + l.as_millis());
                [Some(job.started + self.limits.hard.as_millis()), silent]
            })
            .flatten()
            .filter(|at| *at > self.now)
            .collect();
        let wait = rng.next_u64() % 900;
        if limits.is_empty() || rng.chance_percent(45) {
            return wait;
        }
        // The next limit is the one that decides something.
        let next = limits.iter().min().map_or(0, |at| at - self.now);
        (next + rng.next_u64() % 3).saturating_sub(1)
    }

    /// Let the processes do something, and check each heartbeat's answer.
    fn act(&mut self, rng: &mut SimRng, report: &mut LivenessReport) -> Result<(), SimError> {
        let ids: Vec<JobId> = self.jobs.keys().copied().collect();
        for id in ids {
            let Some(job) = self.jobs.get_mut(&id) else { continue };
            match rng.next_usize_below(10) {
                0..=3 => {
                    let more = 1 + rng.next_u64() % 64;
                    let mut script = job.process.script();
                    if !script.ended && !script.stopped {
                        script.bytes += more;
                    }
                }
                4 | 5 => {
                    let running = job.end.is_none();
                    check(self.port.record_job_heartbeat(id) == running, "liveness_heartbeat")?;
                    if running {
                        job.active = self.now;
                        report.heartbeats += 1;
                    }
                }
                6 if job.end.is_none() => job.process.script().ended = true,
                _ => {}
            }
        }
        Ok(())
    }

    /// Poll until nothing is left, and compare with the accounts.
    fn poll(&mut self) -> Result<(), SimError> {
        // The limit of the policy type and the account agree on each running job.
        let policy = self.port.config().liveness_policy();
        for job in self.jobs.values_mut() {
            job.poll(self.now, &self.limits);
            if job.end != Some(End::Answered) && (job.end.is_none() || job.ended_at == self.now) {
                let want = match job.end {
                    Some(End::Stalled) => LivenessState::Stalled,
                    Some(End::TimedOut) => LivenessState::HardTimedOut,
                    _ => LivenessState::Active,
                };
                let state =
                    policy.evaluate_elapsed_ms(self.now - job.started, self.now - job.active);
                check(state == want, "liveness_policy")?;
            }
        }
        let kills: Vec<(bool, usize)> =
            self.jobs.values().map(|job| (job.must_stop(), job.process.script().kills)).collect();
        let mut polls = 0;
        for _ in 0..=self.jobs.len() {
            polls += 1;
            let Some(report) = self.port.poll_report() else { break };
            let id = report.job_id();
            let over = self.jobs.get(&id).is_some_and(Account::is_over);
            check(over, "liveness_reported_too_early")?;
            check(self.reported.insert(id, report).is_none(), "liveness_reported_twice")?;
        }
        // The last poll above went through every job that is left.
        for (job, (must_stop, before)) in self.jobs.values_mut().zip(kills) {
            // A poll tries the kill once. A refused one is for the next poll to try again.
            let kills = job.process.script().kills - before;
            check((kills > 0) == must_stop && kills <= polls, "liveness_kill")?;
            if job.is_over() {
                let _first = job.over_at.get_or_insert(self.now);
            }
        }
        let telemetry: BTreeMap<_, _> =
            self.port.active_job_telemetry().into_iter().map(|t| (t.job_id, t)).collect();
        for (id, job) in &self.jobs {
            let reported = self.reported.contains_key(id);
            check(reported == job.is_over(), "liveness_end_not_reported")?;
            let owned = self.port.job_ownership(*id) == WorkerJobOwnership::Owned;
            check(owned != reported, "liveness_ownership")?;
            check(telemetry.contains_key(id) != reported, "liveness_telemetry_jobs")?;
            if let Some(live) = telemetry.get(id) {
                let bytes = job.process.script().bytes;
                check(
                    (live.elapsed_ms, live.idle_ms, live.bytes_observed)
                        == (self.now - job.started, self.now - job.active, bytes),
                    "liveness_telemetry",
                )?;
            }
        }
        Ok(())
    }

    fn check_ends(&self, report: &mut LivenessReport) -> Result<(), SimError> {
        check(self.port.in_flight_count() == 0, "liveness_jobs_left")?;
        for (id, job) in &self.jobs {
            let end = job.end.ok_or_else(|| fail("liveness_no_end"))?;
            let reason = match self.reported.get(id) {
                Some(WorkerReport::Succeeded { context_delta, .. }) => {
                    check(*context_delta == ["done"], "liveness_answer")?;
                    None
                }
                Some(WorkerReport::Failed { reason, .. }) => Some(*reason),
                _ => return Err(fail("liveness_report")),
            };
            let class = self.port.failure_diagnostic(*id).map(CliFailureDiagnostic::class);
            let want = match end {
                End::Answered => (None, None),
                End::Stalled => {
                    (Some(FailureKind::TimedOut), Some(CliFailureClass::LivenessTimedOut))
                }
                End::TimedOut => (Some(FailureKind::TimedOut), Some(CliFailureClass::TimedOut)),
            };
            check((reason, class) == want, "liveness_reason")?;
            let last = self.port.completed_job_telemetry(*id);
            let last = last.ok_or_else(|| fail("liveness_no_last_telemetry"))?;
            let over = job.over_at.ok_or_else(|| fail("liveness_no_end"))?;
            check(
                (last.elapsed_ms, last.idle_ms) == (over - job.started, over - job.active),
                "liveness_last_times",
            )?;
            let script = job.process.script();
            let answer = if end == End::Answered { ANSWER.len() as u64 } else { 0 };
            check(last.bytes_observed == script.bytes.max(answer), "liveness_last_bytes")?;
            check(end != End::Answered || script.kills == 0, "liveness_killed_after_answer")?;
            let limit = self.limits.liveness.map(LivenessTimeoutSecs::as_millis);
            match end {
                End::Answered => {
                    report.answered += 1;
                    let long = limit.is_some_and(|ms| job.ended_at - job.started > ms);
                    report.outlived_the_limit += usize::from(long);
                }
                End::Stalled => report.stalled += 1,
                End::TimedOut => report.timed_out += 1,
            }
            report.refused_kills += usize::from(script.kills > 1);
        }
        Ok(())
    }
}

fn run_world(
    rng: &mut SimRng,
    temp: &TempIds,
    report: &mut LivenessReport,
) -> Result<(), SimError> {
    let mut world = World::new(rng, temp)?;
    let jobs = 1 + rng.next_u64() % 3;
    for id in 1..=jobs {
        // The port kills 17 times at most. After that only a proof that the process is gone ends
        // the job, and only the product itself can make one, so no script refuses more than 16.
        let refusals = match rng.next_usize_below(10) {
            0..=2 => 1 + rng.next_usize_below(6),
            3 => 7 + rng.next_usize_below(10),
            _ => 0,
        };
        world.start(id, refusals)?;
    }
    // The hard limit ends each job: 9 s at most, in steps of 450 ms on average, then the kills.
    for _ in 0..200 {
        if world.jobs.values().all(Account::is_over) {
            break;
        }
        world.act(rng, report)?;
        let step = world.step(rng);
        world.now += step;
        let _now = world.clock.advance(core::time::Duration::from_millis(step));
        // Output may also come while the clock moves.
        if rng.chance_percent(30) {
            world.act(rng, report)?;
        }
        world.poll()?;
    }
    world.check_ends(report)?;
    check(temp.is_empty(), "liveness_schema_file_left")
}

/// Drive scripted processes through silence, output and heartbeats against both limits.
///
/// # Errors
///
/// Returns [`SimError`] when an oracle of this module fails.
pub fn run_liveness_chaos(seed: u64) -> Result<LivenessReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x11fe_2400_5eed_bea7);
    let mut report = LivenessReport::default();
    let temp = TempIds::new()?;
    for _ in 0..WORLDS {
        run_world(&mut rng, &temp, &mut report)?;
    }
    Ok(report)
}

/// `@SIM-33`
#[test]
fn an_inactivity_limit_stops_only_silent_processes() -> Result<(), SimError> {
    let mut total = LivenessReport::default();
    for seed in 1..=32 {
        let report = run_liveness_chaos(seed)?;
        total.answered += report.answered;
        total.outlived_the_limit += report.outlived_the_limit;
        total.stalled += report.stalled;
        total.timed_out += report.timed_out;
        total.refused_kills += report.refused_kills;
        total.heartbeats += report.heartbeats;
    }
    let LivenessReport {
        answered,
        outlived_the_limit,
        stalled,
        timed_out,
        refused_kills,
        heartbeats,
    } = total;
    let each = [answered, outlived_the_limit, stalled, timed_out, refused_kills, heartbeats];
    assert!(each.iter().all(|count| *count > 0), "{total:?}");
    Ok(())
}
