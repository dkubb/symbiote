//! `ProcessRunner` / `ProcessSpawner` DST contract track for `symbiote-adapter-cli`.

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[path = "runner_contract/stop.rs"]
mod stop;

use core::str::FromStr;
use core::time::Duration;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::num::NonZeroU8;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use symbiote_adapter_cli::{
    CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ExitCode, FailedProcessExit,
    FakeProcessRunner, NonZeroExitCode, ProcessError, ProcessExit, ProcessOutput, ProcessRunner,
    ProcessSpawner, ProcessStopStatus, ProgramName, SharedProcessRunner, SpawnedProcess,
    StdProcessRunner, ThreadedProcessSpawner, WorkingDir,
};
use symbiote_runtime::{ClockPort, MonotonicInstant, SystemClock};
use symbiote_sim::{
    OracleError, ProcessGroupProbeStatus, SimError, SimRng, probe_process_group_alive,
};

const WAIT_LIMIT: Duration = Duration::from_secs(30);
static SCRATCH_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct RunnerContractReport {
    domain_cases: usize,
    shared_calls: usize,
    real_spawns: usize,
    cancelled_mid_flight: usize,
    threaded_kill_refusals: usize,
    std_kill_refusals: usize,
}

macro_rules! json_roundtrip {
    ($v:expr) => {
        serde_json::to_string($v).ok().and_then(|s| serde_json::from_str(&s).ok())
    };
}

pub(crate) fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

pub(crate) fn check(cond: bool, field: &'static str) -> Result<(), SimError> {
    if cond { Ok(()) } else { Err(fail(field)) }
}

fn hash_of<T: Hash>(v: &T) -> u64 {
    let mut h = DefaultHasher::new();
    v.hash(&mut h);
    h.finish()
}

const fn clock() -> SystemClock {
    SystemClock::new()
}

fn until<T>(label: &'static str, mut ready: impl FnMut() -> Option<T>) -> Result<T, SimError> {
    let clk = clock();
    let start = clk.now();
    loop {
        if let Some(value) = ready() {
            return Ok(value);
        }
        let waited = clk.now().as_millis().saturating_sub(start.as_millis());
        if Duration::from_millis(waited) > WAIT_LIMIT {
            return Err(fail(label));
        }
        std::thread::yield_now();
    }
}

pub(crate) struct Patience {
    start: MonotonicInstant,
    label: &'static str,
}

impl Patience {
    pub(crate) fn new(label: &'static str) -> Self {
        Self { start: clock().now(), label }
    }

    pub(crate) fn check(&self) -> Result<(), SimError> {
        let waited = clock().now().as_millis().saturating_sub(self.start.as_millis());
        if Duration::from_millis(waited) > WAIT_LIMIT { Err(fail(self.label)) } else { Ok(()) }
    }

    fn nap(&self) -> Result<(), SimError> {
        self.check()?;
        std::thread::yield_now();
        Ok(())
    }
}

pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub(crate) fn new() -> Option<Self> {
        let id = SCRATCH_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("symbiote-sim-rc-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir).ok()?;
        Some(Self(dir))
    }

    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(std::fs::remove_dir_all(&self.0));
    }
}

fn wait_for_file(path: &std::path::Path) -> Result<(), SimError> {
    until("runner_marker_timeout", || {
        std::fs::metadata(path).is_ok_and(|m| m.len() > 0).then_some(())
    })
}

fn gen_text(rng: &mut SimRng, max: usize) -> String {
    let len = match rng.next_usize_below(6) {
        0 => 0,
        1 => max,
        2 => max + 1,
        _ => rng.next_usize_below(max.min(40) + 1),
    };
    (0..len)
        .map(|_| match rng.next_usize_below(20) {
            0 => ' ',
            1 => '\t',
            2 => '\u{7}',
            3 => '\u{e9}',
            _ => char::from(0x21 + u8::try_from(rng.next_usize_below(94)).unwrap_or(0)),
        })
        .collect()
}

fn program_name_model(raw: &str) -> Option<String> {
    let t = raw.trim_matches(|c: char| c.is_ascii_whitespace());
    (!t.is_empty() && t.len() <= 256 && t.chars().all(|c| (' '..='~').contains(&c)))
        .then(|| t.to_owned())
}

fn check_domain_timeouts_and_names(
    rng: &mut SimRng,
    report: &mut RunnerContractReport,
) -> Result<(), SimError> {
    for raw in [
        0u32,
        1,
        2,
        3_599,
        3_600,
        3_601,
        u32::from(u16::MAX),
        u32::try_from(rng.next_u64() % 4_000).unwrap_or(0),
    ] {
        let parsed = CliTimeoutSecs::from_str(&raw.to_string());
        check(parsed.is_ok() == (1..=3_600).contains(&raw), "runner_timeout_range")?;
        if let Ok(t) = parsed {
            check(
                t.as_duration() == Duration::from_secs(u64::from(raw)),
                "runner_timeout_duration",
            )?;
            check(t.as_millis() == u64::from(raw) * 1_000, "runner_timeout_millis")?;
            check(t <= CliTimeoutSecs::MAX, "runner_timeout_max")?;
        }
        report.domain_cases += 1;
    }
    check(CliTimeoutSecs::default() == CliTimeoutSecs::DEFAULT, "runner_timeout_default")?;

    let mut names = Vec::new();
    for _ in 0..12 {
        let mut raw = gen_text(rng, 256);
        if rng.chance_percent(20) {
            raw = format!("  {raw}\t");
        }
        let got = ProgramName::try_new(raw.clone());
        let want = program_name_model(&raw);
        check(
            got.as_ref().ok().map(ProgramName::as_str) == want.as_deref(),
            "runner_program_name_model",
        )?;
        check(
            ProgramName::from_str(&raw).ok() == got.clone().ok(),
            "runner_program_name_from_str",
        )?;
        check(
            ProgramName::try_from(raw.as_str()).ok() == got.clone().ok(),
            "runner_program_name_try_from",
        )?;
        match got {
            Ok(n) => {
                check(n.to_string() == n.as_str(), "runner_program_name_display")?;
                let rt: Option<ProgramName> = json_roundtrip!(&n);
                check(rt.as_ref() == Some(&n), "runner_program_name_json")?;
                names.push(n);
            }
            Err(e) => check(!e.to_string().is_empty(), "runner_program_name_error_display")?,
        }
        report.domain_cases += 1;
    }
    for (b, text) in
        [(ProgramName::AGY, "agy"), (ProgramName::CODEX, "codex"), (ProgramName::CURL, "curl")]
    {
        let custom = ProgramName::try_new(text).map_err(|_| fail("runner_builtin_custom"))?;
        check(
            b == custom && hash_of(&b) == hash_of(&custom) && b.cmp(&custom).is_eq(),
            "runner_builtin_eq_custom",
        )?;
        let rt: Option<ProgramName> = json_roundtrip!(&b);
        check(rt.as_ref() == Some(&custom), "runner_builtin_json")?;
        names.push(b);
    }
    for a in &names {
        for b in &names {
            check(a.cmp(b) == a.as_str().cmp(b.as_str()), "runner_program_name_ord")?;
            check(a.partial_cmp(b) == Some(a.cmp(b)), "runner_program_name_partial_ord")?;
            check((a == b) <= (hash_of(a) == hash_of(b)), "runner_program_name_hash")?;
        }
    }
    Ok(())
}

fn check_domain_args_and_stdin(
    rng: &mut SimRng,
    report: &mut RunnerContractReport,
) -> Result<(), SimError> {
    let raw = gen_text(rng, 4_096);
    let wd = WorkingDir::try_new(raw.clone());
    let t = raw.trim_matches(|c: char| c.is_ascii_whitespace());
    let ok = !t.is_empty() && t.len() <= 4_096 && t.chars().all(|c| (' '..='~').contains(&c));
    check(wd.is_ok() == ok, "runner_working_dir_model")?;
    if let Ok(w) = wd {
        let rt: Option<WorkingDir> = json_roundtrip!(&w);
        check(rt.as_ref() == Some(&w), "runner_working_dir_json")?;
    }

    for n in [0usize, 1, 127, 128, 129, rng.next_usize_below(140)] {
        let args: Vec<String> = (0..n).map(|i| format!("a{i}")).collect();
        let got = CommandArgs::try_new(args.clone());
        check(got.is_ok() == (n <= 128), "runner_args_bound")?;
        match got {
            Ok(a) => {
                check(a.as_slice() == args.as_slice(), "runner_args_slice")?;
                let rt: Option<CommandArgs> = json_roundtrip!(&a);
                check(
                    rt.as_ref().map(CommandArgs::as_slice) == Some(args.as_slice()),
                    "runner_args_json",
                )?;
            }
            Err(e) => check(!e.to_string().is_empty(), "runner_args_error_display")?,
        }
        report.domain_cases += 1;
    }
    check(CommandArgs::empty().as_slice().is_empty(), "runner_args_empty")?;

    let secret = format!("sekrit-{}", rng.next_u64());
    let s = CommandStdin::try_new(secret.clone()).map_err(|_| fail("runner_stdin_small"))?;
    check(
        s.as_str() == secret
            && CommandStdin::from_str(&secret).ok().as_ref().map(CommandStdin::as_str)
                == Some(secret.as_str()),
        "runner_stdin_value",
    )?;
    let redacted = format!("<redacted {} bytes>", secret.len());
    check(s.to_string() == redacted, "runner_stdin_display_redaction")?;
    check(format!("{s:?}") == format!("CommandStdin({redacted})"), "runner_stdin_debug_redaction")?;
    check(CommandStdin::empty().is_empty(), "runner_stdin_empty")?;
    if rng.chance_percent(20) {
        let edge = 4_194_304 + rng.next_usize_below(2);
        let got = CommandStdin::try_new("x".repeat(edge));
        check(got.is_ok() == (edge <= 4_194_304), "runner_stdin_bound")?;
        if let Err(e) = got {
            check(!e.to_string().is_empty(), "runner_stdin_error_display")?;
        }
    }
    Ok(())
}

fn check_domain_exits(report: &mut RunnerContractReport) -> Result<(), SimError> {
    for raw_code in 0..=u8::MAX {
        let code = ExitCode::from(raw_code);
        check(
            code.as_u8() == raw_code
                && code == ExitCode::new(raw_code)
                && code.to_string() == raw_code.to_string(),
            "runner_exit_code",
        )?;
        let nz = NonZeroExitCode::try_new(raw_code);
        check(nz.is_ok() == (raw_code != 0), "runner_nonzero_exit_code")?;
        let exit = ProcessExit::Exited(code);
        check(
            exit.is_success() == (raw_code == 0) && exit.exit_code() == Some(code),
            "runner_process_exit",
        )?;
        match nz {
            Ok(n) => {
                check(
                    n.as_u8() == raw_code
                        && n.as_non_zero().get() == raw_code
                        && n.to_string() == raw_code.to_string(),
                    "runner_nonzero_value",
                )?;
                check(
                    NonZeroU8::new(raw_code).map(NonZeroExitCode::from) == Some(n)
                        && ExitCode::from(n) == code,
                    "runner_nonzero_from",
                )?;
                let failed = exit.into_failed();
                check(failed == Some(FailedProcessExit::Exited(n)), "runner_into_failed")?;
                if let Some(f) = failed {
                    check(
                        f.exit_code() == Some(n)
                            && f.into_process_exit() == exit
                            && !f.to_string().is_empty(),
                        "runner_failed_exit",
                    )?;
                }
            }
            Err(e) => {
                check(
                    exit.into_failed().is_none() && !e.to_string().is_empty(),
                    "runner_zero_exit",
                )?;
            }
        }
    }
    check(
        FailedProcessExit::Signaled.exit_code().is_none() && !ProcessExit::Signaled.is_success(),
        "runner_signaled",
    )?;
    for e in [
        ProcessError::SpawnFailed { program: "p".to_owned(), detail: "d".to_owned() },
        ProcessError::IoFailed("io".to_owned()),
        ProcessError::TimedOut { timeout: CliTimeoutSecs::DEFAULT },
        ProcessError::NoScriptedResponse,
        ProcessError::TooManyOrphans,
        ProcessError::RunnerPanicked,
    ] {
        check(!e.to_string().is_empty(), "runner_process_error_display")?;
    }
    report.domain_cases += 256;
    Ok(())
}

fn spec_for(program: &ProgramName, script: &str) -> Result<CommandSpec, SimError> {
    Ok(CommandSpec {
        program: program.clone(),
        args: CommandArgs::try_new(vec!["-c".to_owned(), script.to_owned()])
            .map_err(|_| fail("runner_spec"))?,
        stdin: CommandStdin::empty(),
        working_dir: None,
    })
}

fn scripted(rng: &mut SimRng, i: usize) -> Result<ProcessOutput, ProcessError> {
    match rng.next_usize_below(4) {
        0 => Err(ProcessError::IoFailed(format!("io{i}"))),
        1 => Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::DEFAULT }),
        _ => Ok(ProcessOutput::new(
            ProcessExit::Exited(ExitCode::from(u8::try_from(i % 3).unwrap_or(0))),
            format!("out{i}"),
            String::new(),
        )),
    }
}

#[derive(Clone)]
struct Ticking {
    now: Arc<AtomicU64>,
    step: Arc<AtomicU64>,
}

impl ClockPort for Ticking {
    fn now(&self) -> MonotonicInstant {
        let step = self.step.load(Ordering::Relaxed);
        MonotonicInstant::from_millis(self.now.fetch_add(step, Ordering::Relaxed))
    }

    fn sleep(&self, duration: Duration) {
        let by = u64::try_from(duration.as_millis()).unwrap_or(u64::MAX);
        let _before = self.now.fetch_add(by, Ordering::Relaxed);
    }
}

type Limit = Option<(CliTimeoutSecs, u64)>;

struct Noting {
    inner: FakeProcessRunner,
    limits: Vec<Limit>,
}

impl ProcessRunner for Noting {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.limits.push(None);
        self.inner.run(spec)
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        self.limits.push(Some((timeout, u64::MAX)));
        self.inner.run(spec)
    }

    fn run_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
    ) -> Result<ProcessOutput, ProcessError> {
        self.limits.push(Some((timeout, budget_ms)));
        self.inner.run(spec)
    }

    fn run_cancellable_with_budget(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
        budget_ms: u64,
        cancelled: &AtomicBool,
    ) -> Result<Option<ProcessOutput>, ProcessError> {
        if cancelled.load(Ordering::Acquire) {
            return Ok(None);
        }
        self.run_with_budget(spec, timeout, budget_ms).map(Some)
    }
}

fn check_shared_poison(
    shared: &mut SharedProcessRunner<Noting, Ticking>,
    program: &ProgramName,
    report: &mut RunnerContractReport,
) -> Result<(), SimError> {
    let poison = shared.clone();
    drop(
        std::thread::spawn(move || {
            drop(poison.inspect::<()>(|_| {
                std::panic::resume_unwind(Box::new("poison the shared runner"))
            }));
        })
        .join(),
    );
    let spec = spec_for(program, "true")?;
    let cancelled = AtomicBool::new(false);
    let t = CliTimeoutSecs::DEFAULT;
    let io = |r: Result<Option<ProcessOutput>, ProcessError>| {
        matches!(r, Err(ProcessError::IoFailed(_)))
    };
    check(
        io(shared.run(&spec).map(Some))
            && io(shared.run_with_timeout(&spec, t).map(Some))
            && io(shared.run_with_budget(&spec, t, 5).map(Some))
            && io(shared.run_cancellable(&spec, &cancelled))
            && io(shared.run_cancellable_with_timeout(&spec, t, &cancelled))
            && io(shared.run_cancellable_with_budget(&spec, t, 5, &cancelled))
            && matches!(shared.inspect(|_| ()), Err(ProcessError::IoFailed(_)))
            && shared.max_timeout().is_none(),
        "runner_shared_poisoned",
    )?;
    report.shared_calls += 7;
    Ok(())
}

fn check_shared(rng: &mut SimRng, report: &mut RunnerContractReport) -> Result<(), SimError> {
    let program = ProgramName::AGY;
    let n = 4 + rng.next_usize_below(12);
    let responses: Vec<_> = (0..n).map(|i| scripted(rng, i)).collect();
    let clock = Ticking { now: Arc::default(), step: Arc::default() };
    let mut shared = SharedProcessRunner::with_clock(
        Noting { inner: FakeProcessRunner::with_responses(responses.clone()), limits: Vec::new() },
        clock.clone(),
    );
    check(shared.max_timeout().is_none(), "runner_shared_max_timeout_fake")?;
    let mut next = 0usize;
    let mut recorded = 0usize;
    let cancelled = AtomicBool::new(false);
    for step in 0..n + 4 {
        let spec = spec_for(&program, &format!("echo {step}"))?;
        let cancel_now = rng.chance_percent(25);
        cancelled.store(cancel_now, Ordering::Release);
        let method = rng.next_usize_below(6);
        let budget = 1 + rng.next_u64() % [8, 10_000][rng.next_usize_below(2)];
        let waited = rng.next_u64() % 8;
        clock.step.store(waited, Ordering::Relaxed);
        let secs = [1, 2, 30][rng.next_usize_below(3)];
        let t = match secs {
            1 => CliTimeoutSecs::const_new::<1>(),
            2 => CliTimeoutSecs::const_new::<2>(),
            _ => CliTimeoutSecs::const_new::<30>(),
        };
        let limit = match method {
            0 | 3 => None,
            1 | 4 => Some(secs * 1_000),
            _ => Some(budget.min(secs * 1_000)),
        };
        let got: Result<Option<ProcessOutput>, ProcessError> = match method {
            0 => shared.run(&spec).map(Some),
            1 => shared.run_with_timeout(&spec, t).map(Some),
            2 => shared.run_with_budget(&spec, t, budget).map(Some),
            3 => shared.run_cancellable(&spec, &cancelled),
            4 => shared.run_cancellable_with_timeout(&spec, t, &cancelled),
            _ => shared.run_cancellable_with_budget(&spec, t, budget, &cancelled),
        };
        report.shared_calls += 1;
        let skipped = method >= 3 && cancel_now;
        if skipped {
            check(matches!(got, Ok(None)), "runner_shared_cancel_not_skipped")?;
        } else if limit.is_some_and(|ms| ms <= waited) {
            check(
                matches!(got, Err(ProcessError::TimedOut { timeout }) if timeout == t),
                "runner_shared_spent_budget",
            )?;
        } else {
            let want =
                responses.get(next).cloned().unwrap_or(Err(ProcessError::NoScriptedResponse));
            check(got == want.map(Some), "runner_shared_response_order")?;
            next += 1;
            recorded += 1;
            let arrived = shared
                .inspect(|g| g.limits.last().copied())
                .map_err(|_| fail("runner_shared_lock"))?;
            let due = limit.map(|ms| (t, ms - waited));
            check(arrived == Some(due), "runner_shared_budget_lost")?;
        }
        let (len, remaining, last) = shared
            .inspect(|g| {
                let g = &g.inner;
                (g.recorded().len(), g.remaining(), g.recorded().last().cloned())
            })
            .map_err(|_| fail("runner_shared_lock"))?;
        check(len == recorded && remaining == n.saturating_sub(next), "runner_shared_recorded")?;
        if !skipped && limit.is_none_or(|ms| ms > waited) {
            check(last.as_ref() == Some(&spec), "runner_shared_recorded_spec")?;
        }
    }
    if rng.chance_percent(30) {
        check_shared_poison(&mut shared, &program, report)?;
    }
    let wrapped =
        SharedProcessRunner::new(StdProcessRunner::new().with_timeout(CliTimeoutSecs::MAX));
    let under_lock = wrapped
        .inspect(|_| wrapped.max_timeout())
        .map_err(|_| fail("runner_shared_wrapper_lock"))?;
    check(under_lock == Some(CliTimeoutSecs::MAX), "runner_shared_wrapper_max_timeout")
}

fn group_alive(pid_file: &std::path::Path) -> Result<bool, SimError> {
    let text = std::fs::read_to_string(pid_file).map_err(|_| fail("runner_group_no_pid"))?;
    let pid = text.trim().parse::<u32>().map_err(|_| fail("runner_group_no_pid"))?;
    probe_process_group_alive("/bin/sh", pid)
        .map(|status| status == ProcessGroupProbeStatus::Alive)
        .map_err(|_| fail("runner_group_probe"))
}

fn check_real_zero_and_cancel(
    rng: &mut SimRng,
    runner: &mut StdProcessRunner,
    sh: &ProgramName,
    marker: &std::path::Path,
    configured: CliTimeoutSecs,
    report: &mut RunnerContractReport,
) -> Result<CommandSpec, SimError> {
    let marker_s = marker.to_string_lossy().into_owned();
    let touch = spec_for(sh, &format!("echo $$ > '{marker_s}'"))?;
    let requested =
        [CliTimeoutSecs::const_new::<1>(), CliTimeoutSecs::MAX][rng.next_usize_below(2)];
    let effective = requested.min(configured);

    let cancelled = AtomicBool::new(false);
    for r in [
        runner.run_with_budget(&touch, requested, 0).map(Some),
        runner.run_cancellable_with_budget(&touch, requested, 0, &cancelled),
        runner.spawn_with_budget(&touch, requested, 0).map(|_| None),
    ] {
        check(
            matches!(r, Err(ProcessError::TimedOut { timeout }) if timeout == effective),
            "runner_zero_budget",
        )?;
    }
    cancelled.store(true, Ordering::Release);
    check(
        matches!(runner.run_cancellable(&touch, &cancelled), Ok(None))
            && matches!(
                runner.run_cancellable_with_timeout(&touch, requested, &cancelled),
                Ok(None)
            )
            && matches!(
                runner.run_cancellable_with_budget(&touch, requested, 1_000, &cancelled),
                Ok(None)
            ),
        "runner_precancelled",
    )?;
    check(std::fs::metadata(marker).is_err(), "runner_spawned_without_budget")?;

    let hang = spec_for(sh, &format!("echo $$ > '{marker_s}'; sleep 300 & sleep 300"))?;
    let flag = Arc::new(AtomicBool::new(false));
    let setter = {
        let flag = Arc::clone(&flag);
        let marker = marker.to_path_buf();
        std::thread::spawn(move || {
            let alive = wait_for_file(&marker).and_then(|()| group_alive(&marker));
            flag.store(true, Ordering::Release);
            (alive, Patience::new("runner_cancel_stop_timeout"))
        })
    };
    let got = match rng.next_usize_below(3) {
        0 => runner.run_cancellable(&hang, &flag),
        1 => runner.run_cancellable_with_timeout(&hang, configured, &flag),
        _ => runner.run_cancellable_with_budget(&hang, configured, 300_000, &flag),
    };
    let (alive, stop) = setter.join().map_err(|_| fail("runner_cancel_setter"))?;
    report.real_spawns += 1;
    check(alive?, "runner_cancel_live_group_not_seen")?;
    check(matches!(got, Ok(None)), "runner_cancel_mid_flight_result")?;
    stop.check()?;
    check(!group_alive(marker)?, "runner_cancel_left_group_alive")?;
    report.cancelled_mid_flight += 1;
    drop(std::fs::remove_file(marker));
    Ok(hang)
}

fn check_real(rng: &mut SimRng, report: &mut RunnerContractReport) -> Result<(), SimError> {
    let dir = Scratch::new().ok_or_else(|| fail("runner_scratch"))?;
    let sh = ProgramName::try_new("/bin/sh").map_err(|_| fail("runner_sh"))?;
    let marker = dir.0.join("marker");
    let configured = CliTimeoutSecs::const_new::<300>();
    let mut runner = StdProcessRunner::new().with_timeout(configured);
    check(
        runner.timeout() == configured && ProcessRunner::max_timeout(&runner) == Some(configured),
        "runner_std_timeout",
    )?;
    let hang = check_real_zero_and_cancel(rng, &mut runner, &sh, &marker, configured, report)?;

    let mut h = runner.spawn(&hang).map_err(|_| fail("runner_spawn"))?;
    report.real_spawns += 1;
    wait_for_file(&marker)?;
    check(group_alive(&marker)?, "runner_live_group_not_seen")?;
    check(
        matches!(h.poll_stop_status(), ProcessStopStatus::StillRunning),
        "runner_live_not_running",
    )?;
    check(matches!(h.try_wait(), Ok(None)), "runner_live_try_wait")?;
    let patience = Patience::new("runner_kill_group_timeout");
    while let Err(err) = h.kill() {
        report.std_kill_refusals += 1;
        check(matches!(err, ProcessError::IoFailed(_)), "runner_kill_refusal_kind")?;
        patience.nap()?;
    }
    check(!group_alive(&marker)?, "runner_kill_left_group_alive")?;
    check(
        matches!(h.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)),
        "runner_killed_not_stopped",
    )?;
    check(matches!(h.try_wait(), Err(ProcessError::IoFailed(_))), "runner_spent_try_wait")?;
    check(h.kill().is_ok(), "runner_spent_kill")?;
    drop(std::fs::remove_file(&marker));

    let code = u8::try_from(rng.next_usize_below(3)).unwrap_or(0);
    let mut h = runner
        .spawn(&spec_for(&sh, &format!("printf x; exit {code}"))?)
        .map_err(|_| fail("runner_spawn"))?;
    report.real_spawns += 1;
    let out = until("runner_short_child_timeout", || h.try_wait().transpose())?
        .map_err(|_| fail("runner_exit_error"))?;
    check(
        out.stdout == "x" && out.exit == ProcessExit::Exited(ExitCode::from(code)),
        "runner_exit_output",
    )?;
    check(
        matches!(h.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)),
        "runner_exited_not_stopped",
    )?;
    check(matches!(h.try_wait(), Err(ProcessError::IoFailed(_))), "runner_exited_spent")?;

    let mut threaded = ThreadedProcessSpawner::new(runner);
    check(
        ProcessSpawner::max_timeout(&threaded) == Some(configured),
        "runner_threaded_max_timeout",
    )?;
    let mut th = match rng.next_usize_below(3) {
        0 => threaded.spawn(&hang),
        1 => threaded.spawn_with_timeout(&hang, configured),
        _ => threaded.spawn_with_budget(&hang, configured, 300_000),
    }
    .map_err(|_| fail("runner_threaded_spawn"))?;
    report.real_spawns += 1;
    wait_for_file(&marker)?;
    check(group_alive(&marker)?, "runner_live_group_not_seen")?;
    check(
        matches!(th.poll_stop_status(), ProcessStopStatus::StillRunning) && !th.is_cancelled(),
        "runner_threaded_live",
    )?;
    let patience = Patience::new("runner_threaded_kill_timeout");
    while th.kill().is_err() {
        report.threaded_kill_refusals += 1;
        check(th.is_cancelled(), "runner_threaded_not_cancelled")?;
        patience.nap()?;
    }
    check(!group_alive(&marker)?, "runner_threaded_left_group_alive")?;
    check(
        matches!(th.poll_stop_status(), ProcessStopStatus::ConfirmedStopped(_)),
        "runner_threaded_not_stopped",
    )?;
    check(matches!(th.try_wait(), Err(ProcessError::IoFailed(_))), "runner_threaded_spent")
}

fn run_runner_contract_chaos(seed: u64) -> Result<RunnerContractReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x0c0f_fee5);
    let mut report = RunnerContractReport::default();
    check_domain_timeouts_and_names(&mut rng, &mut report)?;
    check_domain_args_and_stdin(&mut rng, &mut report)?;
    check_domain_exits(&mut report)?;
    check_shared(&mut rng, &mut report)?;
    if seed % 2 == 1 {
        check_real(&mut rng, &mut report)?;
    }
    Ok(report)
}

#[test]
fn runner_contract_seeded_sweep() {
    let mut total = RunnerContractReport::default();
    for seed in 1..=6 {
        let rep = run_runner_contract_chaos(seed);
        assert!(rep.is_ok(), "runner_contract seed={seed} failed: {rep:?}");
        if let Ok(r) = rep {
            total.domain_cases += r.domain_cases;
            total.shared_calls += r.shared_calls;
            total.real_spawns += r.real_spawns;
            total.cancelled_mid_flight += r.cancelled_mid_flight;
        }
    }
    assert!(total.domain_cases > 1_500);
    assert!(total.shared_calls > 30);
    assert!(total.real_spawns >= 12);
    assert_eq!(total.cancelled_mid_flight, 3);
}

/// Makes a process that has ended, in a group of its own, and that nobody collects.
///
/// `set -m` gives the child its own group. The shell then becomes a `sleep`, which never waits for
/// a child.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn probe_group_of_ended_process() -> Result<bool, SimError> {
    let dir = Scratch::new().ok_or_else(|| fail("runner_scratch"))?;
    let bash = ProgramName::try_new("/bin/bash").map_err(|_| fail("runner_sh"))?;
    let marker = dir.0.join("marker");
    let marker_s = marker.to_string_lossy().into_owned();
    let mut runner = StdProcessRunner::new();
    let parent =
        format!("set -m; sh -c \"echo \\$\\$ > '{marker_s}'; exec sleep 1\" & exec sleep 300");
    let mut parent = runner.spawn(&spec_for(&bash, &parent)?).map_err(|_| fail("runner_spawn"))?;
    wait_for_file(&marker)?;

    let state = spec_for(&bash, &format!("ps -o stat= -p \"$(cat '{marker_s}')\""))?;
    until("runner_child_did_not_end", || {
        runner.run(&state).ok().filter(|out| out.stdout.trim_start().starts_with('Z'))
    })?;
    let alive = group_alive(&marker);

    let patience = Patience::new("runner_kill_group_timeout");
    while parent.kill().is_err() {
        patience.nap()?;
    }
    alive
}

/// A process that has ended does no work, so its group is not alive, also before the system has
/// collected it. `sym` sees it so. The probe of the simulator asks `kill -0`, which on Linux still
/// finds such a process, so tracks can say by chance that a cancel left a group alive.
///
/// Known flaw: `T-BUG-SIM-PROBE-SEES-ENDED-PROCESS-ALIVE`. Remove `should_panic` with the fix.
#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
#[cfg_attr(target_os = "linux", should_panic(expected = "the group of an ended process is alive"))]
fn the_group_of_an_ended_process_is_not_alive() {
    let alive = probe_group_of_ended_process();
    assert!(alive.is_ok(), "the probe failed: {alive:?}");
    assert_eq!(alive, Ok(false), "the group of an ended process is alive");
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn runner_contract_stop_exhaustion_and_zombie_group_confirmation() {
    let res = stop::run();
    assert!(res.is_ok(), "runner_contract::stop failed: {res:?}");
}

/// Check one process runner contract seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_seed(seed: u64) -> Result<(), SimError> {
    run_runner_contract_chaos(seed).map(drop)
}
