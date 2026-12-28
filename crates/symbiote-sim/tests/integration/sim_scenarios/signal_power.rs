//! The commands that write the signal log, on a disk that loses its power again and again.
//!
//! In each life of the disk, `sym watch`, reviews, proposals and rulings run on one log, while
//! `PowerRecorder` follows each sync. Then the power is lost at one of these moments. The disk
//! has what it must have by then, and maybe a part of the rest, and the next life starts there.
//!
//! Oracles:
//! - each disk has all that the commands before the loss had written, and its whole lines are the
//!   first lines of the log as it was going to be;
//! - the log can be read, and the commands of the next life run on it and add to it;
//! - a ruling that is refused writes nothing.
//!
//! Two losses are known and left out (`T-BUG-WATCH-DOES-NOT-SYNC-DIRECTORIES`): a log is new only
//! on a disk whose syncs keep all new names, and an artifact that is gone is only counted.

use core::fmt::Write as _;
use core::num::NonZeroU32;
use core::sync::atomic::AtomicBool;
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ProcessError, ProcessExit, ProcessFailure,
    ProcessOutput, ProcessRunner,
};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion, GitOid, HumanVerdict,
    LinkedTags, ObservationPayload, RationaleText, SignalBody, SignalEvent, SignalEventParams,
    SignalLog, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_babl_runner::babl_f::{
    BablFCommand, BablFDecideOptions, BablFProposeOptions, BablFRecordMode,
    decode_babl_f_signal_log_str, execute_babl_f_with_ports,
};
use symbiote_babl_runner::review::{PreferencesPath, append_signals_jsonl};
use symbiote_babl_runner::types::{OutputFormat, PollIntervalMs, SeedCount};
use symbiote_babl_runner::watch::{
    GitRefName, SignalLogPath, WatchCycleLimit, WatchExplorationMode, WatchMaxPasses, WatchOptions,
    WatchPassBudgetSecs, WatchRepoPath, WatchScratchDir, execute_watch_with_ports,
};
use symbiote_event_log::{Accepted, EventId};
use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{ManualClock, ManualDrainWait, ManualTempIdPort};
use symbiote_sim::{DirOrder, PowerCrash, PowerRecorder, SimError, SimRng};

use crate::runner_contract::{Scratch, check, fail};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const LIVES: usize = 3;
const STEPS: usize = 4;
/// Disks that are looked at in each life.
const DISKS: usize = 4;

/// What happened over many seeds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SignalPowerReport {
    pub(crate) watched: usize,
    pub(crate) reviewed: usize,
    pub(crate) proposed: usize,
    pub(crate) ruled: usize,
    pub(crate) refused: usize,
    /// Disks with a part of a line at the end of the log.
    pub(crate) torn: usize,
    /// Disks with fewer lines than the log had later.
    pub(crate) shorter: usize,
    /// Disks without a log.
    pub(crate) empty: usize,
    /// Disks that keep only the names that POSIX asks for.
    pub(crate) posix: usize,
}

fn made<T, E>(result: Result<T, E>) -> Result<T, SimError> {
    result.map_err(|_err| fail("signal_power_fixture"))
}

/// The bytes up to the last line break.
fn whole_lines(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |last| last + 1);
    &bytes[..end]
}

fn log_in(root: &Path) -> PathBuf {
    root.join("log/signals.jsonl")
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Read the log as the commands do.
fn read_log(bytes: &[u8]) -> Result<SignalLog, SimError> {
    let lines = made(String::from_utf8(whole_lines(bytes).to_vec()))?;
    let (log, _) = decode_babl_f_signal_log_str(&lines)
        .map_err(|_err| fail("signal_power_log_not_readable"))?;
    Ok(log)
}

/// Answers `git` and `cargo`. A sweep fails at `failed`, or passes.
struct Repo {
    failed: Option<u64>,
}

impl ProcessRunner for Repo {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let is_question = spec.args.as_slice().iter().any(|arg| arg == "rev-parse");
        let answer = if is_question { COMMIT } else { "" };
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer.to_owned(), String::new()))
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        _: &ChildEnvPolicy,
        _: Option<CliTimeoutSecs>,
        _: Option<u64>,
        _: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let is_sweep = spec.args.as_slice().get(1).is_some_and(|word| word == "dst");
        let (Some(seed), true) = (self.failed, is_sweep) else {
            return Ok(Some(ProcessOutput::new(
                ProcessExit::SUCCESS,
                String::new(),
                String::new(),
            )));
        };
        let mut out = String::new();
        let _ = writeln!(
            out,
            "DST-FAILURE track=t seed={seed} trials=1 repeats=true replay=\"r {seed}\" error=E"
        );
        Ok(Some(ProcessOutput::new(ProcessExit::Exited(1.into()), out, String::new())))
    }
}

/// One life of the disk at `root`.
struct Life<'a> {
    /// A place that is not on the disk.
    outside: &'a Path,
    root: PathBuf,
    log: PathBuf,
    clock: Arc<ManualClock>,
    ids: &'a ManualTempIdPort,
    report: &'a mut SignalPowerReport,
}

impl Life<'_> {
    fn bytes(&self) -> Vec<u8> {
        fs::read(&self.log).unwrap_or_default()
    }

    fn log_path(&self) -> Result<SignalLogPath, SimError> {
        made(SignalLogPath::try_new(text(&self.log)))
    }

    fn preferences(&self) -> Result<Option<PreferencesPath>, SimError> {
        made(PreferencesPath::try_new(text(&self.outside.join("PREFERENCES.md")))).map(Some)
    }

    fn watch(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let options = WatchOptions {
            git_ref: made(GitRefName::try_new("main".to_owned()))?,
            repo_path: made(WatchRepoPath::try_new(".".to_owned()))?,
            scratch_dir: Some(made(WatchScratchDir::try_new(text(&self.outside.join("scratch"))))?),
            signal_log_path: Some(self.log_path()?),
            poll_ms: PollIntervalMs::const_new::<1000>(),
            pass_budget_secs: WatchPassBudgetSecs::const_new::<300>(),
            dst_seeds: SeedCount::const_new::<25>(),
            max_passes: WatchMaxPasses::const_new::<2>(),
            cycle_limit: WatchCycleLimit::Once,
            exploration_mode: WatchExplorationMode::SinglePass,
            cov_probe_every: None,
            mutants_probe_every: None,
            max_window_budget_ms: None,
            format: OutputFormat::Json,
        };
        let failed = rng.chance_percent(60).then(|| rng.next_usize_below(1000) as u64);
        let wait = ManualDrainWait::new(Arc::clone(&self.clock));
        let go_on = AtomicBool::new(false);
        let mut repo = Repo { failed };
        let ended =
            execute_watch_with_ports(&options, &mut repo, &self.clock, self.ids, &wait, &go_on);
        check(ended.is_ok(), "signal_power_watch_refused")?;
        self.report.watched += 1;
        Ok(())
    }

    fn review(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let mut events = Vec::new();
        for number in 0..=rng.next_usize_below(3) {
            let name = made(CrateName::try_new("symbiote-petri".to_owned()))?;
            events.push(made(SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: made(GitOid::try_new(COMMIT))?,
                affected_crates: made(AffectedCrates::try_new(vec![name]))?,
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: made(SignalSummary::try_new(format!("review point {number}")))?,
                    target_layer: None,
                    witness: None,
                }),
            }))?);
        }
        if let Some(dir) = self.log.parent() {
            made(fs::create_dir_all(dir))?;
        }
        check(append_signals_jsonl(&self.log, &events).is_ok(), "signal_power_review_refused")?;
        self.report.reviewed += 1;
        Ok(())
    }

    fn propose(&mut self) -> Result<(), SimError> {
        let command = BablFCommand::Propose(BablFProposeOptions {
            repo_path: made(WatchRepoPath::try_new(".".to_owned()))?,
            signal_log: Some(self.log_path()?),
            preferences: self.preferences()?,
            commit_oid: None,
            record_mode: BablFRecordMode::AppendToLog,
            format: OutputFormat::Json,
        });
        let mut repo = Repo { failed: None };
        let before = self.bytes().len();
        let told = execute_babl_f_with_ports(&command, &mut repo, &self.clock, self.ids);
        check(told.is_ok(), "signal_power_propose_refused")?;
        self.report.proposed += usize::from(self.bytes().len() > before);
        Ok(())
    }

    fn decide(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let before = self.bytes();
        let known: Vec<EventId> = read_log(&before)?.accepted().iter().map(Accepted::id).collect();
        let target = known[rng.next_usize_below(known.len())];
        let verdicts = HumanVerdict::members();
        let command = BablFCommand::Decide(Box::new(BablFDecideOptions {
            repo_path: made(WatchRepoPath::try_new(".".to_owned()))?,
            signal_log: Some(self.log_path()?),
            target_event: target,
            verdict: verdicts[rng.next_usize_below(verdicts.len())],
            rationale: made(RationaleText::try_new("because".to_owned()))?,
            preferences: self.preferences()?,
            commit_oid: None,
            supersedes_rule: None,
            trade_off: None,
            retirement_gate: None,
            format: OutputFormat::Json,
        }));
        let mut repo = Repo { failed: None };
        let told = execute_babl_f_with_ports(&command, &mut repo, &self.clock, self.ids);
        if told.is_ok() {
            self.report.ruled += 1;
            let after = read_log(&self.bytes())?;
            return check(after.len() == known.len() + 1, "signal_power_ruling_not_written");
        }
        self.report.refused += 1;
        check(self.bytes() == before, "signal_power_refused_ruling_wrote")
    }

    fn step(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let before = self.bytes();
        let has_signals = !whole_lines(&before).is_empty();
        match rng.next_usize_below(100) {
            0..35 => self.watch(rng)?,
            35..50 if has_signals => self.propose()?,
            50..75 if has_signals => self.decide(rng)?,
            _ => self.review(rng)?,
        }
        let after = self.bytes();
        check(after.starts_with(whole_lines(&before)), "signal_power_old_lines_changed")
    }

    /// Compare a disk after a loss of power with the log as it was going to be.
    fn check_disk(&mut self, crash: &PowerCrash, at: &Path, end: &[u8]) -> Result<(), SimError> {
        made(crash.write_to(at))?;
        let found = fs::read(log_in(at)).unwrap_or_default();
        let whole = whole_lines(&found);
        check(whole.len() >= crash.acknowledged(), "signal_power_lost_a_signal")?;
        check(end.starts_with(whole), "signal_power_other_lines")?;
        drop(read_log(&found)?);
        self.report.torn += usize::from(whole.len() < found.len());
        self.report.shorter += usize::from(whole.len() < end.len());
        self.report.empty += usize::from(!log_in(at).exists());
        Ok(())
    }
}

/// Run the commands on a disk over a few losses of power.
pub(crate) fn run_signal_power_chaos(seed: u64) -> Result<SignalPowerReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x5160_9a1c);
    let mut report = SignalPowerReport::default();
    let dir = Scratch::new().ok_or_else(|| fail("signal_power_fixture"))?;
    let rules = "# Preferences\n\n## Rules\n\n- **Rule 0:** text.\n  - `id`: `local:rule-0`\n  - \
                 `stratum`: `L2`\n";
    made(fs::write(dir.path().join("PREFERENCES.md"), rules))?;
    let ids = ManualTempIdPort::new(dir.path(), NonZeroU32::MIN);
    let mut root = dir.path().join("disk");
    made(fs::create_dir(&root))?;
    for number in 0..LIVES {
        let mut life = Life {
            outside: dir.path(),
            log: log_in(&root),
            root,
            clock: Arc::new(ManualClock::new()),
            ids: &ids,
            report: &mut report,
        };
        let is_posix = rng.chance_percent(50);
        if is_posix && !life.log.exists() {
            // The name of a new log is not safe on such a disk yet, so it is there before.
            with_sync(Rc::new(|_| Ok(())), || life.review(&mut rng))?;
        }
        life.report.posix += usize::from(is_posix);
        let order = if is_posix { DirOrder::Posix } else { DirOrder::Journaled };
        let disk = made(PowerRecorder::with_order(&life.root, order, rng.next_u64(), DISKS))?;
        disk.acknowledge(whole_lines(&life.bytes()).len());
        for _ in 0..STEPS {
            disk.run(|| life.step(&mut rng))?;
            disk.acknowledge(whole_lines(&life.bytes()).len());
        }
        let end = life.bytes();
        let crashes = made(disk.crashes())?;
        for (at, crash) in crashes.iter().enumerate() {
            life.check_disk(crash, &dir.path().join(format!("disk-{number}-{at}")), &end)?;
        }
        check(!crashes.is_empty(), "signal_power_no_disk")?;
        let next = rng.next_usize_below(crashes.len());
        root = dir.path().join(format!("disk-{number}-{next}"));
    }
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-55`).
#[test]
fn signals_that_were_written_stay_over_many_losses_of_power() {
    let mut total = [0_usize; 9];
    for seed in 1..=40 {
        let ran = run_signal_power_chaos(seed);
        assert!(ran.is_ok(), "signal power seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        for (sum, count) in total.iter_mut().zip([
            ran.watched,
            ran.reviewed,
            ran.proposed,
            ran.ruled,
            ran.refused,
            ran.torn,
            ran.shorter,
            ran.empty,
            ran.posix,
        ]) {
            *sum += count;
        }
    }
    assert!(total.iter().all(|count| *count > 0), "{total:?}");
}
