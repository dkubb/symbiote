//! `sym watch` through many runs over one repository, one signal log and moving commits.
//!
//! The runner of the watch is a repository of its own here: it answers `git` and `cargo xtask`,
//! moves the watched ref to a newer or an older commit at any question, and knows for each commit
//! which seeds fail. A sweep ends well, with failures and a receipt, without a receipt, at its
//! time limit, with an error of the runner, or by an interrupt. `git` fails now and then. A run
//! can also be killed: then what it did after that moment did not happen, and its last lines are
//! in the log up to any byte.
//!
//! Oracles, from the options and what the repository answered:
//! - each cycle runs the commands of its plan in order, in a worktree of the commit that `git`
//!   named last and with the time that is left. It leaves commands out only when the ref has moved
//!   or the time is over, and a run has as many cycles as it was told;
//! - a sweep starts where the last finished one of its commit ended, and a commit gets no more
//!   cycles of commands in one run after three sweeps that broke without a finished one between;
//! - the log can be read after each run, keeps all that it had, and gets for each command exactly
//!   the signals that follow from its end and its output;
//! - each artifact that the log names is there, and has the whole output of its command;
//! - the report tells each command and each one that was left out, and counts them;
//! - a run that ends leaves no worktree and no target directory, also none of a killed run.

use core::fmt::Write as _;
use core::num::{NonZeroU16, NonZeroU32};
use core::sync::atomic::{AtomicBool, Ordering};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ExitCode, FakeProcessRunner, ProcessError,
    ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner,
};
use symbiote_babl::{ClaimStatus, HumanVerdict, RationaleText, ReproWitness, SignalBody};
use symbiote_babl_runner::babl_f::{
    BablFDecideOptions, BablFProposeOptions, BablFRecordMode, execute_babl_f_decide,
    execute_babl_f_propose,
};
use symbiote_babl_runner::types::{OutputFormat, PollIntervalMs, SeedCount};
use symbiote_babl_runner::watch::{
    GitRefName, SignalLogPath, SignalLogRecord, WATCH_PRODUCER_ID, WatchCycleLimit,
    WatchExplorationMode, WatchMaxCycles, WatchMaxPasses, WatchOptions, WatchPassBudgetSecs,
    WatchPassKind, WatchPassOutcome, WatchProbeCadence, WatchRepoPath, WatchReport,
    WatchScratchDir, WatchStopReason, WatchWindowBudgetMs, execute_watch_with_ports,
    load_signal_log, watch_artifacts_dir,
};
use symbiote_event_log::EventId;
use symbiote_kernel::ArtifactDigest;
use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{ClockPort as _, ManualClock, ManualDrainWait, ManualTempIdPort};
use symbiote_sim::{SimError, SimRng};

use crate::runner_contract::{Scratch, check, fail};

const COMMITS: usize = 4;
const RUNS: usize = 5;
/// The specified limit, not taken from the watch.
const MOST_BROKEN_SWEEPS: u8 = 3;
/// The specified inclusive upper bound for starting a DST seed window, not taken from the watch.
const MAX_ELIGIBLE_SEED_CURSOR: u64 = 1_000_000_000;
/// The time limit of one command, in seconds.
const LIMIT_SECS: u16 = 300;

/// Counters returned by [`run_watch_loop_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct WatchLoopReport {
    /// Sweeps that finished with failures.
    failed_sweeps: usize,
    /// Sweeps that broke, or that have no receipt of their window.
    broken_sweeps: usize,
    timed_out: usize,
    interrupted: usize,
    /// Runs that ended because `git` failed.
    git_failed: usize,
    /// Commands that were left out because the watched ref had moved.
    overtaken: usize,
    /// Commands that were left out because the time of the cycle was over.
    out_of_time: usize,
    /// Commits that got no more commands after three broken sweeps.
    given_up: usize,
    mutants: usize,
    killed: usize,
    /// Kills that left a part of a line, or a line without its end.
    torn: usize,
    /// Kills between two signals of one sweep.
    split: usize,
    /// Human rulings recorded via `sym babl-f decide` between watch runs.
    rulings: usize,
    /// Proposals recorded via `sym babl-f propose --record` between watch runs.
    proposals: usize,
    /// Cycles where a commit had exhausted its seed-window space while `max_passes >= 2`.
    exhausted: usize,
}

/// Whether `seed` fails on `commit`.
const fn fails(commit: usize, seed: u64) -> bool {
    (seed.wrapping_mul(7) + commit as u64).is_multiple_of(9)
}

fn oid(commit: usize) -> String {
    format!("{:040x}", (commit as u128 + 1) * 0x1234_5678_9abc_def0_1234_5678)
}

/// What a command leaves in the log.
#[derive(Debug, Clone)]
struct Effect {
    commit: usize,
    kind: WatchPassKind,
    outcome: WatchPassOutcome,
    /// The window of a finished sweep.
    window: Option<Window>,
    /// The seeds that the output of a sweep names as failed.
    failed: Vec<u64>,
    /// What the artifact must have, if the command failed. A command that ran out of time has no
    /// output to keep.
    shown: Option<String>,
}

impl Effect {
    const fn new(commit: usize, kind: WatchPassKind, outcome: WatchPassOutcome) -> Self {
        Self { commit, kind, outcome, window: None, failed: Vec::new(), shown: None }
    }

    fn signals(&self) -> usize {
        self.failed.len().max(1)
    }
}

/// What the report must tell about a command.
#[derive(Debug)]
struct Told {
    commit: usize,
    kind: WatchPassKind,
    outcome: WatchPassOutcome,
    took_ms: u64,
    window: Option<Window>,
}

/// A window that the log has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Window {
    start: u64,
    seeds: u32,
}

/// What the log must have, according to the answers of the repository.
#[derive(Debug, Clone, Default)]
struct Known {
    verified: BTreeSet<usize>,
    windows: BTreeMap<usize, Vec<Window>>,
}

impl Known {
    fn next_seed(&self, commit: usize) -> u64 {
        let last = self.windows.get(&commit).and_then(|windows| windows.last());
        last.map_or(0, |window| window.start + u64::from(window.seeds))
    }

    fn take(&mut self, effect: &Effect) {
        if effect.kind == WatchPassKind::StaticVerify {
            let _ = self.verified.insert(effect.commit);
        }
        if let Some(window) = effect.window {
            self.windows.entry(effect.commit).or_default().push(window);
        }
    }
}

/// The state when a command started.
#[derive(Debug)]
struct Moment {
    log_len: usize,
    known: Known,
    worktrees: BTreeMap<PathBuf, usize>,
    head: usize,
    effect: Option<Effect>,
}

/// The repository, and the runner of one run of the watch.
struct Repo<'a> {
    rng: &'a mut SimRng,
    report: &'a mut WatchLoopReport,
    clock: Arc<ManualClock>,
    interrupt: &'a AtomicBool,
    log: &'a Path,
    options: &'a WatchOptions,
    /// The rest of the plan of this cycle.
    planned: VecDeque<WatchPassKind>,
    /// When the first command of this cycle started.
    cycle_from: Option<u64>,
    /// The time of the cycle is over, which the watch sees after its next question.
    is_cut: bool,
    /// The commit whose plan was run to its end last.
    done: Option<usize>,
    cycles: u32,
    overtaken: u32,
    seeds: u32,
    head: usize,
    /// The commit that the watch was told last.
    told: Option<usize>,
    known: Known,
    worktrees: BTreeMap<PathBuf, usize>,
    moments: Vec<Moment>,
    /// The effect of the last command, once the watch goes on.
    pending: Option<Effect>,
    broken_sweeps: BTreeMap<usize, u8>,
    told_passes: Vec<Told>,
    git_failed: bool,
    /// Whether random runner, git, and preemption faults are enabled.
    faults_enabled: bool,
    /// The first broken rule.
    broken: Option<&'static str>,
}

fn length(path: &Path) -> usize {
    fs::metadata(path).map_or(0, |meta| usize::try_from(meta.len()).unwrap_or(usize::MAX))
}

impl Repo<'_> {
    fn must(&mut self, holds: bool, rule: &'static str) {
        if !holds && self.broken.is_none() {
            self.broken = Some(rule);
        }
    }

    fn settle(&mut self) {
        if let Some(effect) = self.pending.take() {
            self.known.take(&effect);
        }
    }

    fn start_command(&mut self) {
        self.settle();
        self.moments.push(Moment {
            log_len: length(self.log),
            known: self.known.clone(),
            worktrees: self.worktrees.clone(),
            head: self.head,
            effect: None,
        });
    }

    const fn is_continuous(&self) -> bool {
        self.options.exploration_mode.is_continuous()
    }

    /// The commands of one cycle, according to the documentation of the options.
    fn plan(&self, commit: usize) -> VecDeque<WatchPassKind> {
        let mut plan = VecDeque::new();
        if self.tries(commit) >= MOST_BROKEN_SWEEPS {
            return plan;
        }
        let passes = self.options.max_passes.as_u8();
        let is_first = !self.is_continuous() || !self.known.verified.contains(&commit);
        let has_dst = passes >= 2 && self.known.next_seed(commit) <= MAX_ELIGIBLE_SEED_CURSOR;
        let windows = self.known.windows.get(&commit).map_or(0, Vec::len);
        let is_due = |every: Option<WatchProbeCadence>, initial_allowed: bool| {
            every.map_or(is_first && initial_allowed, |every| {
                has_dst && (windows + 1).is_multiple_of(usize::from(every.as_u16()))
            })
        };
        if is_first {
            plan.push_back(WatchPassKind::StaticVerify);
        }
        if has_dst {
            plan.push_back(WatchPassKind::DstSweep);
        }
        if is_due(self.options.cov_probe_every, passes >= 3) {
            plan.push_back(WatchPassKind::DstCovProbe);
        }
        if is_due(self.options.mutants_probe_every, passes == 4) {
            plan.push_back(WatchPassKind::DstMutantsProbe);
        }
        plan
    }

    fn tries(&self, commit: usize) -> u8 {
        self.broken_sweeps.get(&commit).copied().unwrap_or(0)
    }

    /// Check a command and the time that it gets.
    fn check_command(
        &mut self,
        commit: usize,
        args: &[symbiote_adapter_cli::CommandArg],
        limit_ms: Option<u64>,
    ) -> WatchPassKind {
        let now = self.clock.now().as_millis();
        let spent = now - *self.cycle_from.get_or_insert(now);
        let limit = u64::from(LIMIT_SECS) * 1000;
        let left = self
            .options
            .max_window_budget_ms
            .map_or(limit, |most| most.as_u64().saturating_sub(spent));
        self.must(limit_ms == Some(left.min(limit)), "watch_time_of_a_command");
        self.must(!self.planned.is_empty(), "watch_command_without_plan");
        let kind = self.planned.pop_front().unwrap_or(WatchPassKind::StaticVerify);
        let (start, seeds) = (self.known.next_seed(commit).to_string(), self.seeds.to_string());
        let parent = format!("{}~1", oid(commit));
        let must: &[&str] = match kind {
            WatchPassKind::StaticVerify => &["verify"],
            // The first window of a commit also runs the fixed tests.
            WatchPassKind::DstSweep if start == "0" => {
                &["dst", "--profile", "bounded", "--start-seed", &start, "--seeds", &seeds]
            }
            WatchPassKind::DstSweep => &[
                "dst",
                "--profile",
                "bounded",
                "--start-seed",
                &start,
                "--seeds",
                &seeds,
                "--seed-tracks-only",
            ],
            WatchPassKind::DstCovProbe => &["dst-cov"],
            WatchPassKind::DstMutantsProbe => &["dst-mutants", "--base", &parent],
        };
        let is_same = args
            .iter()
            .map(symbiote_adapter_cli::CommandArg::as_str)
            .eq(["xtask"].iter().chain(must).copied());
        self.must(is_same, "watch_command_not_as_planned");
        kind
    }

    /// Start a cycle for the commit that the watch was told last.
    fn start_cycle(&mut self) {
        self.cycles += 1;
        self.must(self.cycles <= self.most_cycles(), "watch_too_many_cycles");
        self.cycle_from = None;
        // A single pass leaves a commit alone that is done.
        let is_done = !self.is_continuous() && self.done == Some(self.head);
        if !is_done
            && self.tries(self.head) < MOST_BROKEN_SWEEPS
            && self.options.max_passes.as_u8() >= 2
            && self.known.next_seed(self.head) > MAX_ELIGIBLE_SEED_CURSOR
        {
            self.report.exhausted += 1;
        }
        self.planned = if is_done { VecDeque::new() } else { self.plan(self.head) };
    }

    const fn most_cycles(&self) -> u32 {
        match self.options.cycle_limit {
            WatchCycleLimit::Bounded(most) => most.as_u32(),
            WatchCycleLimit::Once => 1,
            WatchCycleLimit::UntilInterrupted => u32::MAX,
        }
    }

    /// See whether the time of this cycle is over, or its plan.
    fn end_command(&mut self, commit: usize) {
        let spent = self.clock.now().as_millis() - self.cycle_from.unwrap_or(0);
        let is_over = self.options.max_window_budget_ms.is_some_and(|most| most.as_u64() <= spent);
        if self.planned.is_empty() {
            self.done = Some(commit);
        } else {
            self.is_cut = is_over;
        }
    }

    /// Leave out the rest of the plan of a cycle for `commit`.
    fn leave_out(&mut self, commit: usize, outcome: WatchPassOutcome) {
        if let Some(kind) = self.planned.pop_front() {
            self.told_passes.push(Told { commit, kind, outcome, took_ms: 0, window: None });
            // Only a command without time leaves a signal, after this question.
            if outcome == WatchPassOutcome::TimedOut {
                self.report.out_of_time += 1;
                self.set_effect(Effect::new(commit, kind, outcome));
            }
        }
        self.planned.clear();
        self.is_cut = false;
    }

    fn set_effect(&mut self, effect: Effect) {
        if let Some(moment) = self.moments.last_mut() {
            moment.effect = Some(effect.clone());
        }
        self.pending = Some(effect);
    }

    /// The watch asked for the commit, before a cycle or between two commands of one.
    fn tell_head(&mut self) {
        let last = self.told.replace(self.head);
        match last {
            Some(last) if !self.planned.is_empty() => {
                if last != self.head {
                    self.leave_out(last, WatchPassOutcome::Preempted);
                    self.overtaken += 1;
                    self.report.overtaken += 1;
                    // The next cycle takes this answer.
                    if self.cycles < self.most_cycles() {
                        self.start_cycle();
                    }
                } else if self.is_cut {
                    self.leave_out(last, WatchPassOutcome::TimedOut);
                }
            }
            _ => self.start_cycle(),
        }
    }

    fn git(
        &mut self,
        args: &[symbiote_adapter_cli::CommandArg],
    ) -> Result<ProcessOutput, ProcessError> {
        let word = |at: usize| args.get(at).map_or("", symbiote_adapter_cli::CommandArg::as_str);
        let ok =
            |stdout: String| Ok(ProcessOutput::new(ProcessExit::SUCCESS, stdout, String::new()));
        match (word(0), word(1)) {
            ("rev-parse", "--verify") if word(2) == "main^{commit}" => {
                // Before the first command of a cycle there is nothing to ask.
                let is_early = !self.planned.is_empty() && self.cycle_from.is_none();
                self.must(!is_early, "watch_left_a_commit_out");
                if self.faults_enabled && self.rng.chance_percent(2) {
                    self.git_failed = true;
                    return Err(ProcessError::IoFailed("no git".to_owned()));
                }
                if self.faults_enabled && self.rng.chance_percent(12) {
                    self.head = self.rng.next_usize_below(COMMITS);
                }
                self.tell_head();
                ok(format!("{}\n", oid(self.head)))
            }
            ("worktree", "add") => {
                let path = PathBuf::from(word(3));
                let commit = (0..COMMITS).find(|commit| oid(*commit) == word(4));
                self.must(word(2) == "--detach" && commit.is_some(), "watch_worktree_of_no_commit");
                if self.faults_enabled && self.rng.chance_percent(3) {
                    self.git_failed = true;
                    let exit = ProcessExit::Exited(ExitCode::from(128));
                    return Ok(ProcessOutput::new(exit, String::new(), "no".to_owned()));
                }
                drop(fs::create_dir_all(&path));
                let _ = self.worktrees.insert(path, commit.unwrap_or(COMMITS));
                ok(String::new())
            }
            ("worktree", "remove") => {
                let _ = self.worktrees.remove(Path::new(word(3)));
                ok(String::new())
            }
            ("worktree", "prune") => ok(String::new()),
            _ => {
                self.must(false, "watch_unknown_git_command");
                ok(String::new())
            }
        }
    }

    /// Answer a sweep that starts at `start`: its effect, exit and output.
    fn sweep(&mut self, start: u64, commit: usize) -> (Effect, ProcessExit, String) {
        let mut effect = Effect::new(commit, WatchPassKind::DstSweep, WatchPassOutcome::Passed);
        let end = start + u64::from(self.seeds);
        let mut lines = String::new();
        effect.failed = (start..end).filter(|seed| fails(commit, *seed)).collect();
        for seed in &effect.failed {
            let _ = writeln!(
                lines,
                "DST-FAILURE track=t seed={seed} trials=1 repeats=true replay=\"r {seed}\" error=E"
            );
        }
        let receipt = |start: u64| {
            format!(
                "dst: all 9 seed-window tracks finished start_seed={start} seeds={} trials=1 \
                 (failed: t)\n",
                self.seeds
            )
        };
        if self.faults_enabled && self.rng.chance_percent(25) {
            // Some failures may be known, but not that each track finished this window.
            if self.rng.chance_percent(30) {
                lines.push_str(&receipt(end));
            }
            lines.push_str("error: a track broke\n");
            self.break_sweep(commit);
            effect.outcome = WatchPassOutcome::HarnessFailed;
            effect.shown = Some(lines.clone());
            return (effect, ProcessExit::Exited(101.into()), lines);
        }
        let _ = self.broken_sweeps.remove(&commit);
        effect.window = Some(Window { start, seeds: self.seeds });
        if lines.is_empty() {
            return (effect, ProcessExit::SUCCESS, lines);
        }
        self.report.failed_sweeps += 1;
        lines.push_str(&receipt(start));
        effect.outcome = WatchPassOutcome::OracleFailed;
        effect.shown = Some(lines.clone());
        (effect, ProcessExit::Exited(1.into()), lines)
    }

    fn break_sweep(&mut self, commit: usize) {
        self.report.broken_sweeps += 1;
        let count = self.broken_sweeps.entry(commit).or_insert(0);
        *count += 1;
        self.report.given_up += usize::from(*count == MOST_BROKEN_SWEEPS);
    }

    fn cargo(
        &mut self,
        spec: &CommandSpec,
        limit_ms: Option<u64>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let dir = spec.working_dir.as_ref().map_or("", |dir| dir.as_str());
        let commit = self.worktrees.get(Path::new(dir)).copied();
        self.must(commit.is_some() && commit == self.told, "watch_command_on_an_old_commit");
        let commit = commit.unwrap_or(0);
        let start = self.known.next_seed(commit);
        let kind = self.check_command(commit, spec.args.as_slice(), limit_ms);
        let trouble = if self.faults_enabled { self.rng.next_usize_below(100) } else { 99 };
        let left = limit_ms.unwrap_or(0);
        let work = if self.faults_enabled { 1 + self.rng.next_usize_below(400) as u64 } else { 1 };
        let is_late =
            self.faults_enabled && ((5..10).contains(&trouble) || (work >= left && trouble >= 5));
        let took_ms = if is_late { left } else { work.min(left) };
        let _ = self.clock.advance_millis(took_ms);

        if trouble < 5 {
            self.interrupt.store(true, Ordering::Release);
            self.report.interrupted += 1;
            let outcome = WatchPassOutcome::Preempted;
            self.told_passes.push(Told { commit, kind, outcome, took_ms, window: None });
            return Ok(None);
        }
        let (effect, ran) = if is_late {
            self.report.timed_out += 1;
            let timeout = CliTimeoutSecs::const_new::<LIMIT_SECS>();
            let error = ProcessError::TimedOut { timeout };
            let effect = Effect::new(commit, kind, WatchPassOutcome::TimedOut);
            (effect, Err(ProcessFailure::from_error(error)))
        } else if kind == WatchPassKind::DstSweep && trouble < 13 {
            self.break_sweep(commit);
            let mut effect = Effect::new(commit, kind, WatchPassOutcome::HarnessFailed);
            effect.shown = Some("no cargo".to_owned());
            let error = ProcessError::IoFailed("no cargo".to_owned());
            (effect, Err(ProcessFailure::from_error(error)))
        } else if kind == WatchPassKind::DstSweep {
            let (effect, exit, lines) = self.sweep(start, commit);
            let (out, err) = if self.rng.chance_percent(50) {
                (String::new(), lines)
            } else {
                (lines, String::new())
            };
            (effect, Ok(Some(ProcessOutput::new(exit, out, err))))
        } else if trouble < 30 {
            let exit = ProcessExit::Exited(ExitCode::from(1));
            let (outcome, out) = if kind == WatchPassKind::DstMutantsProbe && trouble < 22 {
                self.report.mutants += 1;
                (WatchPassOutcome::OracleFailed, "MISSED crates/symbiote-petri/src/net.rs:1:1: x")
            } else {
                (WatchPassOutcome::HarnessFailed, "error")
            };
            let mut effect = Effect::new(commit, kind, outcome);
            effect.shown = Some(out.to_owned());
            (effect, Ok(Some(ProcessOutput::new(exit, out.to_owned(), String::new()))))
        } else {
            let out = "TOTAL 1% 1% 1% (lines: 70/100)".to_owned();
            let output = ProcessOutput::new(ProcessExit::SUCCESS, out, String::new());
            (Effect::new(commit, kind, WatchPassOutcome::Passed), Ok(Some(output)))
        };
        self.end_command(commit);
        let (outcome, window) = (effect.outcome, effect.window);
        self.told_passes.push(Told { commit, kind, outcome, took_ms, window });
        self.set_effect(effect);
        ran
    }
}

impl ProcessRunner for Repo<'_> {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.start_command();
        let [flag, _, args @ ..] = spec.args.as_slice() else {
            return Err(ProcessError::NoScriptedResponse);
        };
        self.must(spec.program.as_str() == "git" && flag == "-C", "watch_unknown_program");
        self.git(args)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        _: &ChildEnvPolicy,
        limit: Option<CliTimeoutSecs>,
        limit_ms: Option<u64>,
        _: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        self.start_command();
        self.must(spec.program.as_str() == "cargo", "watch_unknown_program");
        self.must(limit.map(CliTimeoutSecs::as_u16) == Some(LIMIT_SECS), "watch_time_of_a_command");
        self.cargo(spec, limit_ms)
    }
}

/// The paths of one repository.
struct Places {
    dir: Scratch,
    log: PathBuf,
    worktrees: PathBuf,
}

fn options(rng: &mut SimRng, places: &Places) -> Option<WatchOptions> {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let mut number = |most: usize| {
        let more = u32::try_from(rng.next_usize_below(most)).unwrap_or(0);
        NonZeroU32::MIN.saturating_add(more)
    };
    let (cycles, seeds, budget) = (number(8), number(24), number(800).saturating_add(200));
    let mut cadence = || -> Option<WatchProbeCadence> {
        let windows = NonZeroU16::try_from(number(3)).ok()?;
        WatchProbeCadence::try_new(windows).ok()
    };
    let (cov_cadence, mutants_cadence) = (cadence()?, cadence()?);
    let is_continuous = rng.chance_percent(80);
    let max_passes = match rng.next_usize_below(10) {
        0 => WatchMaxPasses::const_new::<1>(),
        1..=2 => WatchMaxPasses::const_new::<2>(),
        3..=4 => WatchMaxPasses::const_new::<3>(),
        _ => WatchMaxPasses::const_new::<4>(),
    };
    let budget = WatchWindowBudgetMs::try_new(budget).ok()?;
    let max_window_budget_ms = rng.chance_percent(30).then_some(budget);
    let mode = if is_continuous {
        WatchExplorationMode::Continuous
    } else {
        WatchExplorationMode::SinglePass
    };
    Some(WatchOptions {
        git_ref: GitRefName::try_new("main".to_owned()).ok()?,
        repo_path: WatchRepoPath::try_new(".".to_owned()).ok()?,
        scratch_dir: Some(WatchScratchDir::try_new(text(&places.worktrees)).ok()?),
        signal_log_path: Some(SignalLogPath::try_new(text(&places.log)).ok()?),
        poll_ms: PollIntervalMs::const_new::<1000>(),
        pass_budget_secs: WatchPassBudgetSecs::const_new::<LIMIT_SECS>(),
        dst_seeds: SeedCount::try_new(seeds).ok()?,
        max_passes,
        cycle_limit: WatchCycleLimit::Bounded(WatchMaxCycles::try_new(cycles).ok()?),
        exploration_mode: mode,
        cov_probe_every: rng.chance_percent(50).then_some(cov_cadence),
        mutants_probe_every: rng.chance_percent(50).then_some(mutants_cadence),
        max_window_budget_ms,
        format: OutputFormat::Json,
    })
}

/// The commit, the text and the witness of a signal.
fn read_signal(record: &SignalLogRecord) -> Result<(usize, &str, Option<&ReproWitness>), SimError> {
    let named = record.event.commit_oid().as_str();
    let commit = (0..COMMITS).find(|commit| oid(*commit) == named);
    let commit = commit.ok_or_else(|| fail("watch_signal_of_no_commit"))?;
    match record.event.body() {
        SignalBody::Observation(observed) => {
            Ok((commit, observed.summary.as_str(), observed.witness.as_ref()))
        }
        SignalBody::Proposal(_) | SignalBody::PreferenceTension(_) | SignalBody::HumanRuling(_) => {
            Err(fail("watch_signal_is_no_observation"))
        }
    }
}

/// The artifact that a witness names.
const fn artifact(witness: Option<&ReproWitness>) -> Option<&ArtifactDigest> {
    match witness {
        Some(
            ReproWitness::DstSeed { artifact_digest, .. }
            | ReproWitness::SurvivingMutant { artifact_digest, .. },
        ) => artifact_digest.as_ref(),
        Some(ReproWitness::ArtifactEvidence { digest }) => Some(digest),
        Some(ReproWitness::HistoricalBacktest { .. }) | None => None,
    }
}

/// Read an artifact, which must be what its name says.
fn read_artifact(places: &Places, digest: &ArtifactDigest) -> Result<String, SimError> {
    let path = watch_artifacts_dir(&places.log).join(digest.storage_file_name());
    let bytes = fs::read(path).map_err(|_| fail("watch_artifact_missing"))?;
    let is_same = ArtifactDigest::sha256_from_bytes(&bytes).ok().as_ref() == Some(digest);
    check(is_same, "watch_artifact_changed")?;
    String::from_utf8(bytes).map_err(|_| fail("watch_artifact_changed"))
}

/// Check the signals that one command left.
fn check_signals(
    places: &Places,
    effect: &Effect,
    records: &[SignalLogRecord],
) -> Result<(), SimError> {
    check(records.len() == effect.signals(), "watch_signals_of_a_command")?;
    let head = format!("sym watch {} {} on ", effect.kind.as_str(), effect.outcome.as_str());
    let has_mutant = effect.kind == WatchPassKind::DstMutantsProbe
        && effect.outcome == WatchPassOutcome::OracleFailed;
    let mut seeds = effect.failed.iter();
    for record in records {
        let (commit, text, witness) = read_signal(record)?;
        check(commit == effect.commit, "watch_signal_of_another_commit")?;
        check(text.starts_with(&head), "watch_signal_of_another_command")?;
        let is_right = match witness {
            Some(ReproWitness::DstSeed { seed, .. }) => seeds.next() == Some(seed),
            Some(ReproWitness::SurvivingMutant { .. }) => has_mutant,
            Some(ReproWitness::ArtifactEvidence { .. }) => {
                effect.shown.is_some() && effect.failed.is_empty() && !has_mutant
            }
            Some(ReproWitness::HistoricalBacktest { .. }) => false,
            None => effect.shown.is_none(),
        };
        check(is_right, "watch_witness_of_a_signal")?;
        let artifact = artifact(witness).map(|digest| read_artifact(places, digest)).transpose()?;
        check(artifact.is_some() == effect.shown.is_some(), "watch_failure_and_artifact")?;
        if let (Some(artifact), Some(shown)) = (artifact, &effect.shown) {
            let is_whole = [effect.kind.as_str(), &oid(commit), shown]
                .iter()
                .all(|part| artifact.contains(part));
            check(is_whole, "watch_artifact_of_another")?;
        }
    }
    check(seeds.next().is_none(), "watch_failures_in_log")
}

fn lines(bytes: &[u8]) -> usize {
    bytes.split(|byte| *byte == b'\n').count() - 1
}

/// Read the log as the next run will. Compare it with what it had `before` the run, and with what
/// the repository answered since.
fn check_log(
    places: &Places,
    before: &[SignalLogRecord],
    non_watch_lines: usize,
    known: &Known,
    moments: &[Moment],
) -> Result<(Vec<SignalLogRecord>, Vec<EventId>), SimError> {
    let (records, signal_log) =
        load_signal_log(&places.log).map_err(|_| fail("watch_log_not_readable"))?;
    check(records.starts_with(before), "watch_log_lost_signals")?;
    check(signal_log.len() == records.len() + non_watch_lines, "watch_log_causal_count")?;
    let bytes = fs::read(&places.log).unwrap_or_default();
    let first = moments.first().map_or(bytes.len(), |moment| moment.log_len);
    check(
        lines(&bytes[..first]) == before.len() + non_watch_lines,
        "watch_signal_before_a_command",
    )?;
    let mut last_signals = Vec::new();
    for (at, moment) in moments.iter().enumerate() {
        let end = moments.get(at + 1).map_or(bytes.len(), |next| next.log_len);
        let start_watch = lines(&bytes[..moment.log_len])
            .checked_sub(non_watch_lines)
            .ok_or_else(|| fail("watch_log_lines"))?;
        let end_watch = lines(&bytes[..end])
            .checked_sub(non_watch_lines)
            .ok_or_else(|| fail("watch_log_lines"))?;
        let signals = records.get(start_watch..end_watch).ok_or_else(|| fail("watch_log_lines"))?;
        match &moment.effect {
            Some(effect) => {
                check_signals(places, effect, signals)?;
                last_signals.extend(signals.last().map(|record| record.event_id));
            }
            None => check(signals.is_empty(), "watch_signal_without_a_command")?,
        }
    }
    let mut artifacts = BTreeSet::new();
    let mut windows: BTreeMap<usize, Vec<Window>> = BTreeMap::new();
    for record in &records {
        let (commit, _, witness) = read_signal(record)?;
        // The new ones were read above. The next run must not take the old ones away.
        if let Some(digest) = artifact(witness).filter(|digest| artifacts.insert(digest.as_str())) {
            drop(read_artifact(places, digest)?);
        }
        if let Some(window) = record.seed_window {
            let window = Window { start: window.start_seed(), seeds: window.seed_count().as_u32() };
            windows.entry(commit).or_default().push(window);
        }
    }
    check(windows == known.windows, "watch_windows_in_log")?;
    Ok((records, last_signals))
}

/// What the report of a run must tell.
struct Expected<'a> {
    told_passes: &'a [Told],
    is_interrupted: bool,
    is_continuous: bool,
    cycles: u32,
    overtaken: u32,
    done: Option<usize>,
    /// The last signal of each command that left some.
    last_signals: &'a [EventId],
    signals: usize,
}

fn check_report(report: &WatchReport, expected: &Expected<'_>) -> Result<(), SimError> {
    let passes = expected.told_passes;
    let is_same = report.passes.len() == passes.len()
        && report.passes.iter().zip(passes).all(|(pass, told)| {
            let window = pass.seed_window.map(|window| Window {
                start: window.start_seed(),
                seeds: window.seed_count().as_u32(),
            });
            pass.commit_oid.as_str() == oid(told.commit)
                && (pass.pass, pass.outcome, pass.elapsed_ms, window)
                    == (told.kind, told.outcome, told.took_ms, told.window)
        });
    check(is_same, "watch_report_passes")?;
    let has_signals = report.passes.iter().zip(passes).all(|(pass, told)| {
        pass.event_id.is_some() == (told.outcome != WatchPassOutcome::Preempted)
    });
    let signals = report.passes.iter().filter_map(|pass| pass.event_id);
    check(has_signals && signals.eq(expected.last_signals.iter().copied()), "watch_report_events")?;
    check(usize::try_from(report.signals_emitted) == Ok(expected.signals), "watch_report_signals")?;
    let is_stopped = report.stop_reason == WatchStopReason::Interrupted;
    check(is_stopped == expected.is_interrupted, "watch_report_stop")?;
    check(report.exploration.is_some() == expected.is_continuous, "watch_report_exploration")?;
    check(report.preemptions == expected.overtaken, "watch_report_preemptions")?;
    check(report.cycles_executed == expected.cycles, "watch_report_cycles")?;
    let done = report.last_completed_commit.as_ref().map(|commit| commit.as_str().to_owned());
    check(done == expected.done.map(oid), "watch_report_done")?;
    if let Some(summary) = &report.exploration {
        let windows = passes.iter().filter(|told| told.window.is_some()).count();
        let mutants = passes.iter().filter(|told| {
            told.kind == WatchPassKind::DstMutantsProbe
                && told.outcome == WatchPassOutcome::OracleFailed
        });
        let has_windows = usize::try_from(summary.seed_windows_executed) == Ok(windows);
        let has_mutants =
            usize::try_from(summary.surviving_mutants_detected) == Ok(mutants.count());
        check(has_windows && has_mutants, "watch_report_counts")?;
    }
    Ok(())
}

/// Undo what a run did after it was killed in or after one of its commands. Returns what the log
/// then has, how many watch lines that is, and the watched commit.
fn kill(
    rng: &mut SimRng,
    report: &mut WatchLoopReport,
    places: &Places,
    non_watch_lines: usize,
    moments: &[Moment],
) -> Result<(Known, usize, usize), SimError> {
    let at = rng.next_usize_below(moments.len().max(1));
    let moment = moments.get(at).ok_or_else(|| fail("watch_ran_nothing"))?;
    let bytes = fs::read(&places.log).unwrap_or_default();
    let end = moments.get(at + 1).map_or(bytes.len(), |next| next.log_len);
    let cut = moment.log_len + rng.next_usize_below(end - moment.log_len + 1);
    let whole = bytes[..cut].iter().rposition(|byte| *byte == b'\n').map_or(0, |last| last + 1);
    report.torn += usize::from(whole < cut);
    if !bytes.is_empty() {
        fs::write(&places.log, &bytes[..cut]).map_err(|_| fail("watch_fixture"))?;
    }
    let mut known = moment.known.clone();
    if let Some(effect) = moment.effect.as_ref().filter(|_| whole > moment.log_len) {
        let is_split = effect.window.is_some() && whole < end;
        report.split += usize::from(is_split);
        if !is_split {
            known.take(effect);
        }
    }
    for path in moment.worktrees.keys() {
        let target = path.to_string_lossy().replace("watch-wt-", "watch-target-");
        fs::create_dir_all(path).map_err(|_| fail("watch_fixture"))?;
        fs::create_dir_all(target).map_err(|_| fail("watch_fixture"))?;
    }
    // An artifact that no signal names may be there or not.
    let log = String::from_utf8_lossy(&bytes[..whole]).into_owned();
    for entry in fs::read_dir(watch_artifacts_dir(&places.log)).into_iter().flatten().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let digest = ArtifactDigest::from_storage_file_name(&name);
        let is_named = digest.is_ok_and(|digest| log.contains(digest.as_str()));
        if !is_named && rng.chance_percent(70) {
            fs::remove_file(entry.path()).map_err(|_| fail("watch_fixture"))?;
        }
    }
    report.killed += 1;
    let watch_count = lines(&bytes[..whole])
        .checked_sub(non_watch_lines)
        .ok_or_else(|| fail("watch_log_lines"))?;
    Ok((known, watch_count, moment.head))
}

/// Record one human ruling (`sym babl-f decide`) targeting an open watch signal.
fn record_ruling(
    rng: &mut SimRng,
    report: &mut WatchLoopReport,
    places: &Places,
    repo_path: WatchRepoPath,
    signal_log_path: SignalLogPath,
    before: &[SignalLogRecord],
    non_watch_lines: &mut usize,
) -> Result<(), SimError> {
    let (_, causal_log) =
        load_signal_log(&places.log).map_err(|_| fail("watch_log_not_readable"))?;
    let open_candidates: Vec<(EventId, ClaimStatus)> = before
        .iter()
        .filter_map(|rec| {
            let status = causal_log.effective_status(rec.event_id)?;
            matches!(status, ClaimStatus::Observed | ClaimStatus::Proposed | ClaimStatus::Contested)
                .then_some((rec.event_id, status))
        })
        .collect();
    if open_candidates.is_empty() {
        return Ok(());
    }
    let (target_event, status) = open_candidates[rng.next_usize_below(open_candidates.len())];
    let verdicts: &[HumanVerdict] = match status {
        ClaimStatus::Observed => {
            &[HumanVerdict::Rejected, HumanVerdict::Contested, HumanVerdict::Deferred]
        }
        ClaimStatus::Proposed => &[
            HumanVerdict::Accepted,
            HumanVerdict::Modified,
            HumanVerdict::Superseded,
            HumanVerdict::Rejected,
            HumanVerdict::Contested,
        ],
        ClaimStatus::Contested => &[
            HumanVerdict::Accepted,
            HumanVerdict::Modified,
            HumanVerdict::Superseded,
            HumanVerdict::Rejected,
            HumanVerdict::Deferred,
        ],
        ClaimStatus::Inferred
        | ClaimStatus::Accepted
        | ClaimStatus::Superseded
        | ClaimStatus::Rejected => &[],
    };
    if verdicts.is_empty() {
        return Ok(());
    }
    let verdict = verdicts[rng.next_usize_below(verdicts.len())];
    let rationale = RationaleText::try_new("dst watch loop ruling".to_owned())
        .map_err(|_| fail("watch_fixture"))?;
    let opts = BablFDecideOptions {
        repo_path,
        signal_log: Some(signal_log_path),
        target_event,
        verdict,
        rationale,
        preferences: None,
        commit_oid: None,
        supersedes_rule: None,
        trade_off: None,
        retirement_gate: None,
        format: OutputFormat::Json,
    };
    let mut runner = FakeProcessRunner::new();
    let ruled = with_sync(Rc::new(|_| Ok(())), || execute_babl_f_decide(&opts, &mut runner))
        .map_err(|_| fail("watch_ruling_failed"))?;
    *non_watch_lines += 1;
    report.rulings += 1;
    let (recs_after, log_after) =
        load_signal_log(&places.log).map_err(|_| fail("watch_log_not_readable"))?;
    check(recs_after == before, "watch_ruling_mutated_watch_records")?;
    check(log_after.len() == before.len() + *non_watch_lines, "watch_log_causal_count")?;
    check(
        log_after.effective_status(target_event) == Some(ruled.resulting_status),
        "watch_ruling_effective_status",
    )
}

/// Record promotion proposals (`sym babl-f propose --record`) into the shared signal log.
fn record_proposals(
    report: &mut WatchLoopReport,
    places: &Places,
    repo_path: WatchRepoPath,
    signal_log_path: SignalLogPath,
    before: &[SignalLogRecord],
    non_watch_lines: &mut usize,
) -> Result<(), SimError> {
    let opts = BablFProposeOptions {
        repo_path,
        signal_log: Some(signal_log_path),
        preferences: None,
        commit_oid: None,
        record_mode: BablFRecordMode::AppendToLog,
        format: OutputFormat::Json,
    };
    let mut runner = FakeProcessRunner::new();
    let proposed = with_sync(Rc::new(|_| Ok(())), || execute_babl_f_propose(&opts, &mut runner))
        .map_err(|_| fail("watch_propose_failed"))?;
    let added = proposed.recorded_event_ids.len();
    *non_watch_lines += added;
    report.proposals += added;
    let (recs_after, log_after) =
        load_signal_log(&places.log).map_err(|_| fail("watch_log_not_readable"))?;
    check(recs_after == before, "watch_propose_mutated_watch_records")?;
    check(log_after.len() == before.len() + *non_watch_lines, "watch_log_causal_count")
}

/// Record a human ruling (`sym babl-f decide`) or promotion proposal (`sym babl-f propose`)
/// into the shared signal log between watch runs, verifying that watch-log replay stays intact.
fn interleave_babl_f_records(
    rng: &mut SimRng,
    report: &mut WatchLoopReport,
    places: &Places,
    before: &[SignalLogRecord],
    non_watch_lines: &mut usize,
) -> Result<(), SimError> {
    if before.is_empty() {
        return Ok(());
    }
    let log_str = places.log.to_string_lossy().into_owned();
    let signal_log_path = SignalLogPath::try_new(log_str).map_err(|_| fail("watch_fixture"))?;
    let repo_path = WatchRepoPath::try_new(".".to_owned()).map_err(|_| fail("watch_fixture"))?;
    if rng.chance_percent(55) {
        record_ruling(
            rng,
            report,
            places,
            repo_path.clone(),
            signal_log_path.clone(),
            before,
            non_watch_lines,
        )?;
    }
    if rng.chance_percent(40) {
        record_proposals(report, places, repo_path, signal_log_path, before, non_watch_lines)?;
    }
    Ok(())
}

/// Seed the watch signal log with valid `FormatVersion` 2 completed-window records so
/// subsequent runs start near or beyond `MAX_ELIGIBLE_SEED_CURSOR`.
fn seed_prior_windows(
    places: &Places,
    entries: &[(usize, u64, u32)],
) -> Result<(Known, Vec<SignalLogRecord>), SimError> {
    if let Some(parent) = places.log.parent() {
        fs::create_dir_all(parent).map_err(|_| fail("watch_fixture"))?;
    }
    let mut known = Known::default();
    let mut content = String::new();
    for (idx, &(commit, start_seed, seeds)) in entries.iter().enumerate() {
        let seq = idx + 1;
        let commit_oid = oid(commit);
        let short_oid = &commit_oid[..12];
        let next_seed = start_seed + u64::from(seeds);
        let record = serde_json::json!({
            "format_version": 2,
            "event_id": { "producer": WATCH_PRODUCER_ID, "seq": seq },
            "event": {
                "format_version": 1,
                "source": "dst_sweep",
                "stratum": "L2",
                "status": "observed",
                "commit_oid": commit_oid,
                "affected_crates": [],
                "linked_tags": [],
                "causal_parents": [],
                "body": {
                    "kind": "observation",
                    "summary": format!("sym watch dst_sweep passed on commit {short_oid}"),
                    "target_layer": "evaluation",
                },
            },
            "seed_window": {
                "start_seed": start_seed,
                "seed_count": seeds,
                "next_seed": next_seed,
            },
        });
        let _ = writeln!(content, "{record}");
        known.windows.entry(commit).or_default().push(Window { start: start_seed, seeds });
    }
    fs::write(&places.log, content).map_err(|_| fail("watch_fixture"))?;
    let (records, _) = load_signal_log(&places.log).map_err(|_| fail("watch_fixture"))?;
    Ok((known, records))
}

/// Run the watch several times over one repository.
pub(crate) fn run_watch_loop_chaos(seed: u64) -> Result<WatchLoopReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x3a7c_4100);
    let mut babl_rng = SimRng::from_u64(seed ^ 0x9e37_79b9);
    let mut report = WatchLoopReport::default();
    let dir = Scratch::new().ok_or_else(|| fail("watch_fixture"))?;
    let (log, worktrees) = (dir.path().join("log/signals.jsonl"), dir.path().join("scratch"));
    let places = Places { dir, log, worktrees };
    let clock = Arc::new(ManualClock::new());
    let wait = ManualDrainWait::new(Arc::clone(&clock));
    let ids = ManualTempIdPort::new(places.dir.path(), NonZeroU32::MIN);
    let (mut known, mut before, mut head) = if seed.is_multiple_of(4) {
        let (known, before) = seed_prior_windows(&places, &[(1, MAX_ELIGIBLE_SEED_CURSOR - 1, 1)])?;
        (known, before, 1)
    } else {
        (Known::default(), Vec::new(), 0)
    };
    let mut non_watch_lines = 0_usize;
    for _ in 0..RUNS {
        let options = options(&mut rng, &places).ok_or_else(|| fail("watch_fixture"))?;
        let interrupt = AtomicBool::new(false);
        let is_continuous = options.exploration_mode.is_continuous();
        let mut repo = Repo {
            rng: &mut rng,
            report: &mut report,
            clock: Arc::clone(&clock),
            interrupt: &interrupt,
            log: &places.log,
            options: &options,
            planned: VecDeque::new(),
            cycle_from: None,
            is_cut: false,
            done: None,
            cycles: 0,
            overtaken: 0,
            seeds: options.dst_seeds.as_u32(),
            head,
            told: None,
            known,
            worktrees: BTreeMap::new(),
            moments: Vec::new(),
            pending: None,
            broken_sweeps: BTreeMap::new(),
            told_passes: Vec::new(),
            git_failed: false,
            faults_enabled: true,
            broken: None,
        };
        // The disk is not part of this track, and a sync takes long.
        let ended = with_sync(Rc::new(|_| Ok(())), || {
            execute_watch_with_ports(&options, &mut repo, &clock, &ids, &wait, &interrupt)
        });
        repo.settle();
        let is_interrupted = interrupt.load(Ordering::Acquire);
        repo.must(ended.is_err() == repo.git_failed, "watch_run_end");
        if !is_interrupted && !repo.git_failed {
            repo.must(repo.planned.is_empty(), "watch_left_commands_out");
            repo.must(repo.cycles == repo.most_cycles(), "watch_left_cycles_out");
        }
        let Repo { known: end, moments, told_passes, broken, cycles, overtaken, done, .. } = repo;
        let last = repo.head;
        head = last;
        if let Some(rule) = broken {
            return Err(fail(rule));
        }
        let (records, last_signals) = check_log(&places, &before, non_watch_lines, &end, &moments)?;
        // Something else, such as a lock file, may stay.
        let left = fs::read_dir(&places.worktrees).into_iter().flatten().flatten().any(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            name.contains("watch-wt-") || name.contains("watch-target-")
        });
        check(!left, "watch_worktree_left")?;
        if let Ok(told) = &ended {
            let effects = moments.iter().filter_map(|moment| moment.effect.as_ref());
            let expected = Expected {
                told_passes: &told_passes,
                is_interrupted,
                is_continuous,
                cycles,
                overtaken,
                done,
                last_signals: &last_signals,
                signals: effects.map(Effect::signals).sum(),
            };
            check_report(told, &expected)?;
        }
        report.git_failed += usize::from(ended.is_err());
        (known, before) = (end, records);
        if rng.chance_percent(35) {
            let count;
            (known, count, head) = kill(&mut rng, &mut report, &places, non_watch_lines, &moments)?;
            before.truncate(count);
        }
        interleave_babl_f_records(
            &mut babl_rng,
            &mut report,
            &places,
            &before,
            &mut non_watch_lines,
        )?;
    }
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-45`).
#[test]
fn watch_keeps_each_failure_and_seed_position_over_many_runs() {
    let mut total = [0_usize; 15];
    for seed in 1..=40 {
        let ran = run_watch_loop_chaos(seed);
        assert!(ran.is_ok(), "watch loop seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        for (sum, count) in total.iter_mut().zip([
            ran.failed_sweeps,
            ran.broken_sweeps,
            ran.timed_out,
            ran.interrupted,
            ran.git_failed,
            ran.overtaken,
            ran.out_of_time,
            ran.given_up,
            ran.mutants,
            ran.killed,
            ran.torn,
            ran.split,
            ran.rulings,
            ran.proposals,
            ran.exhausted,
        ]) {
            *sum += count;
        }
    }
    assert!(total.iter().all(|count| *count > 0), "{total:?}");
}

fn run_deterministic_watch(
    prior: &[(usize, u64, u32)],
    max_passes: WatchMaxPasses,
    exploration_mode: WatchExplorationMode,
    cycle_limit: WatchCycleLimit,
    cov_probe_every: Option<WatchProbeCadence>,
    mutants_probe_every: Option<WatchProbeCadence>,
) -> Result<(WatchReport, WatchLoopReport, Known), SimError> {
    let dir = Scratch::new().ok_or_else(|| fail("watch_fixture"))?;
    let (log, worktrees) = (dir.path().join("log/signals.jsonl"), dir.path().join("scratch"));
    let places = Places { dir, log, worktrees };
    let (known, before) = seed_prior_windows(&places, prior)?;
    let text = |path: &Path| path.to_string_lossy().into_owned();
    let options = WatchOptions {
        git_ref: GitRefName::try_new("main".to_owned()).map_err(|_| fail("watch_fixture"))?,
        repo_path: WatchRepoPath::try_new(".".to_owned()).map_err(|_| fail("watch_fixture"))?,
        scratch_dir: Some(
            WatchScratchDir::try_new(text(&places.worktrees)).map_err(|_| fail("watch_fixture"))?,
        ),
        signal_log_path: Some(
            SignalLogPath::try_new(text(&places.log)).map_err(|_| fail("watch_fixture"))?,
        ),
        poll_ms: PollIntervalMs::const_new::<1000>(),
        pass_budget_secs: WatchPassBudgetSecs::const_new::<LIMIT_SECS>(),
        dst_seeds: SeedCount::const_new::<1>(),
        max_passes,
        cycle_limit,
        exploration_mode,
        cov_probe_every,
        mutants_probe_every,
        max_window_budget_ms: None,
        format: OutputFormat::Json,
    };
    let clock = Arc::new(ManualClock::new());
    let wait = ManualDrainWait::new(Arc::clone(&clock));
    let ids = ManualTempIdPort::new(places.dir.path(), NonZeroU32::MIN);
    let interrupt = AtomicBool::new(false);
    let mut rng = SimRng::from_u64(0x5eed_cafe);
    let mut loop_report = WatchLoopReport::default();
    let mut repo = Repo {
        rng: &mut rng,
        report: &mut loop_report,
        clock: Arc::clone(&clock),
        interrupt: &interrupt,
        log: &places.log,
        options: &options,
        planned: VecDeque::new(),
        cycle_from: None,
        is_cut: false,
        done: None,
        cycles: 0,
        overtaken: 0,
        seeds: options.dst_seeds.as_u32(),
        head: 1,
        told: None,
        known,
        worktrees: BTreeMap::new(),
        moments: Vec::new(),
        pending: None,
        broken_sweeps: BTreeMap::new(),
        told_passes: Vec::new(),
        git_failed: false,
        faults_enabled: false,
        broken: None,
    };
    let ended = with_sync(Rc::new(|_| Ok(())), || {
        execute_watch_with_ports(&options, &mut repo, &clock, &ids, &wait, &interrupt)
    })
    .map_err(|_| fail("watch_run_end"))?;
    repo.settle();
    if let Some(rule) = repo.broken {
        return Err(fail(rule));
    }
    let Repo { known: end, moments, told_passes, cycles, overtaken, done, .. } = repo;
    let (_, last_signals) = check_log(&places, &before, 0, &end, &moments)?;
    let effects = moments.iter().filter_map(|moment| moment.effect.as_ref());
    let expected = Expected {
        told_passes: &told_passes,
        is_interrupted: false,
        is_continuous: exploration_mode.is_continuous(),
        cycles,
        overtaken,
        done,
        last_signals: &last_signals,
        signals: effects.map(Effect::signals).sum(),
    };
    check_report(&ended, &expected)?;
    Ok((ended, loop_report, end))
}

/// Bound to `spec/features/watch.feature` (`@WATCH-07`).
#[test]
fn watch_skips_periodic_probes_after_seed_cursor_exhausts() {
    let every_1 = Some(WatchProbeCadence::const_new::<1>());

    // Cursor starts at 1,000,000,000 (inclusive upper bound): cycle 1 executes DST + periodic
    // probes and advances cursor to 1,000,000,001, then cycles 2 and 3 skip DST and probes.
    let crossed = run_deterministic_watch(
        &[(1, MAX_ELIGIBLE_SEED_CURSOR - 1, 1)],
        WatchMaxPasses::const_new::<2>(),
        WatchExplorationMode::Continuous,
        WatchCycleLimit::Bounded(WatchMaxCycles::const_new::<3>()),
        every_1,
        every_1,
    );
    assert!(crossed.is_ok(), "cursor boundary crossing failed: {crossed:?}");
    if let Ok((report, loop_report, known)) = crossed {
        let kinds: Vec<WatchPassKind> = report.passes.iter().map(|pass| pass.pass).collect();
        assert_eq!(
            kinds,
            vec![
                WatchPassKind::StaticVerify,
                WatchPassKind::DstSweep,
                WatchPassKind::DstCovProbe,
                WatchPassKind::DstMutantsProbe,
            ]
        );
        assert_eq!(report.cycles_executed, 3);
        assert_eq!(loop_report.exhausted, 2);
        assert_eq!(known.next_seed(1), MAX_ELIGIBLE_SEED_CURSOR + 1);
    }

    // Already exhausted (1,000,000,001) with periodic cadences: only StaticVerify runs.
    let exhausted_periodic = run_deterministic_watch(
        &[(1, MAX_ELIGIBLE_SEED_CURSOR, 1)],
        WatchMaxPasses::const_new::<4>(),
        WatchExplorationMode::SinglePass,
        WatchCycleLimit::Once,
        every_1,
        every_1,
    );
    assert!(exhausted_periodic.is_ok(), "exhausted periodic failed: {exhausted_periodic:?}");
    if let Ok((report, loop_report, _)) = exhausted_periodic {
        let kinds: Vec<WatchPassKind> = report.passes.iter().map(|pass| pass.pass).collect();
        assert_eq!(kinds, vec![WatchPassKind::StaticVerify]);
        assert_eq!(loop_report.exhausted, 1);
    }

    // Already exhausted (1,000,000,001) without periodic cadences under max_passes = 4:
    // budget-selected probes still run in the initial cycle without DstSweep.
    let exhausted_budget = run_deterministic_watch(
        &[(1, MAX_ELIGIBLE_SEED_CURSOR, 1)],
        WatchMaxPasses::const_new::<4>(),
        WatchExplorationMode::SinglePass,
        WatchCycleLimit::Once,
        None,
        None,
    );
    assert!(exhausted_budget.is_ok(), "exhausted budget failed: {exhausted_budget:?}");
    if let Ok((report, loop_report, _)) = exhausted_budget {
        let kinds: Vec<WatchPassKind> = report.passes.iter().map(|pass| pass.pass).collect();
        assert_eq!(
            kinds,
            vec![
                WatchPassKind::StaticVerify,
                WatchPassKind::DstCovProbe,
                WatchPassKind::DstMutantsProbe,
            ]
        );
        assert_eq!(loop_report.exhausted, 1);
    }
}
