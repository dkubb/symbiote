//! `sym watch` on a disk that loses its power.
//!
//! The watch runs a few sweeps that all fail, on a log that it makes itself. `PowerRecorder`
//! follows each sync and takes disks as they can be after a loss of power at that moment. When
//! the watch starts a command, the signals of the commands before it are done, so they must be on
//! each later disk, and each signal must have its artifact with the whole output.

use core::fmt::Write as _;
use core::num::NonZeroU32;
use core::sync::atomic::AtomicBool;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ProcessError, ProcessExit, ProcessFailure,
    ProcessOutput, ProcessRunner,
};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, FormatVersion, GitOid, LinkedTags,
    ObservationPayload, ReproWitness, SignalBody, SignalEvent, SignalEventParams, SignalSource,
    SignalSummary, WorkStratum,
};
use symbiote_babl_runner::review::append_signals_jsonl;
use symbiote_babl_runner::types::{OutputFormat, PollIntervalMs, SeedCount};
use symbiote_babl_runner::watch::{
    GitRefName, SignalLogPath, WatchCycleLimit, WatchExplorationMode, WatchMaxCycles,
    WatchMaxPasses, WatchOptions, WatchPassBudgetSecs, WatchRepoPath, WatchScratchDir,
    execute_watch_with_ports, load_signal_log, watch_artifacts_dir,
};
use symbiote_kernel::ArtifactDigest;
use symbiote_runtime::{ManualClock, ManualDrainWait, ManualTempIdPort};
use symbiote_sim::{DirOrder, PowerCrash, PowerRecorder, SimError, SimRng};

use crate::runner_contract::{Scratch, check, fail};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const SEEDS: u32 = 4;
/// Disks that are looked at for each seed.
const DISKS: usize = 12;

/// What the disks after a loss of power did not have.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Lost {
    /// Signals of commands that were done.
    signals: usize,
    /// Artifacts that a signal on the same disk names.
    artifacts: usize,
}

fn lines(bytes: &[u8]) -> usize {
    bytes.split(|byte| *byte == b'\n').count() - 1
}

/// Answers `git` and `cargo`, and tells the recorder which signals are done.
struct Repo<'a> {
    log: &'a Path,
    disk: &'a PowerRecorder,
}

impl Repo<'_> {
    fn start_command(&self) {
        self.disk.acknowledge(lines(&fs::read(self.log).unwrap_or_default()));
    }
}

impl ProcessRunner for Repo<'_> {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        self.start_command();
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
        self.start_command();
        let args = spec.args.as_slice();
        let Some(start) = args.iter().position(|arg| arg == "--start-seed") else {
            return Ok(Some(ProcessOutput::new(
                ProcessExit::SUCCESS,
                String::new(),
                String::new(),
            )));
        };
        let start = args.get(start + 1).map_or("", symbiote_adapter_cli::CommandArg::as_str);
        let mut text = String::new();
        let _ = writeln!(
            text,
            "DST-FAILURE track=t seed={start} trials=1 repeats=true replay=\"r {start}\" error=E\n\
             dst: all 9 seed-window tracks finished start_seed={start} seeds={SEEDS} trials=1 \
             (failed: t)"
        );
        Ok(Some(ProcessOutput::new(ProcessExit::Exited(1.into()), text, String::new())))
    }
}

fn options(log: &Path, worktrees: &Path, cycles: NonZeroU32) -> Option<WatchOptions> {
    let text = |path: &Path| path.to_string_lossy().into_owned();
    Some(WatchOptions {
        git_ref: GitRefName::try_new("main".to_owned()).ok()?,
        repo_path: WatchRepoPath::try_new(".".to_owned()).ok()?,
        scratch_dir: Some(WatchScratchDir::try_new(text(worktrees)).ok()?),
        signal_log_path: Some(SignalLogPath::try_new(text(log)).ok()?),
        poll_ms: PollIntervalMs::const_new::<1000>(),
        pass_budget_secs: WatchPassBudgetSecs::const_new::<300>(),
        dst_seeds: SeedCount::try_new(NonZeroU32::new(SEEDS)?).ok()?,
        max_passes: WatchMaxPasses::const_new::<4>(),
        cycle_limit: WatchCycleLimit::Bounded(WatchMaxCycles::try_new(cycles).ok()?),
        exploration_mode: WatchExplorationMode::Continuous,
        cov_probe_every: None,
        mutants_probe_every: None,
        max_window_budget_ms: None,
        format: OutputFormat::Json,
    })
}

/// Count what is not on the disk `at`, as it was after `crash`.
fn read_disk(crash: &PowerCrash, at: &Path) -> Result<Lost, SimError> {
    crash.write_to(at).map_err(|_| fail("power_fixture"))?;
    let log = at.join("log/signals.jsonl");
    let mut lost = Lost::default();
    let mut bytes = fs::read(&log).unwrap_or_default();
    bytes.truncate(bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |end| end + 1));
    lost.signals = crash.acknowledged().saturating_sub(lines(&bytes));
    if bytes.is_empty() {
        return Ok(lost);
    }
    fs::write(&log, &bytes).map_err(|_| fail("power_fixture"))?;
    let (records, _) = load_signal_log(&log).map_err(|_| fail("power_log_not_readable"))?;
    for record in &records {
        let SignalBody::Observation(observation) = record.event.body() else {
            return Err(fail("power_signal_kind"));
        };
        let digest = match &observation.witness {
            Some(
                ReproWitness::DstSeed { artifact_digest, .. }
                | ReproWitness::SurvivingMutant { artifact_digest, .. },
            ) => artifact_digest.as_ref(),
            Some(ReproWitness::ArtifactEvidence { digest }) => Some(digest),
            Some(ReproWitness::HistoricalBacktest { .. }) | None => None,
        };
        let Some(digest) = digest else { continue };
        let file = watch_artifacts_dir(&log).join(digest.storage_file_name());
        match fs::read(file) {
            Ok(bytes) => {
                let found = ArtifactDigest::sha256_from_bytes(&bytes).ok();
                check(found.as_ref() == Some(digest), "power_artifact_changed")?;
            }
            Err(_) => lost.artifacts += 1,
        }
    }
    Ok(lost)
}

/// Run the watch on a disk with `order`, and look at the disks after a loss of power.
fn lose_power(seed: u64, order: DirOrder) -> Result<Lost, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x77a7_c400);
    let dir = Scratch::new().ok_or_else(|| fail("power_fixture"))?;
    let root: PathBuf = dir.path().join("disk");
    fs::create_dir(&root).map_err(|_| fail("power_fixture"))?;
    let log = root.join("log/signals.jsonl");
    let disk =
        PowerRecorder::with_order(&root, order, seed, DISKS).map_err(|_| fail("power_fixture"))?;
    let more = u32::try_from(rng.next_usize_below(3)).unwrap_or(0);
    let cycles = NonZeroU32::MIN.saturating_add(more);
    let options =
        options(&log, &dir.path().join("scratch"), cycles).ok_or_else(|| fail("power_fixture"))?;
    let clock = Arc::new(ManualClock::new());
    let wait = ManualDrainWait::new(Arc::clone(&clock));
    let ids = ManualTempIdPort::new(dir.path(), NonZeroU32::MIN);
    let mut repo = Repo { log: &log, disk: &disk };
    let ended = disk.run(|| {
        let interrupt = AtomicBool::new(false);
        execute_watch_with_ports(&options, &mut repo, &clock, &ids, &wait, &interrupt)
    });
    check(ended.is_ok(), "power_watch_failed")?;
    let done = lines(&fs::read(&log).unwrap_or_default());
    check(done > usize::try_from(more).unwrap_or(0), "power_watch_wrote_too_little")?;
    disk.acknowledge(done);
    let mut lost = Lost::default();
    let crashes = disk.crashes().map_err(|_| fail("power_fixture"))?;
    for (number, crash) in crashes.iter().enumerate() {
        let found = read_disk(crash, &dir.path().join(format!("after-{number}")))?;
        lost.signals += found.signals;
        lost.artifacts += found.artifacts;
    }
    Ok(lost)
}

/// What 20 seeds lose.
fn lose_power_often(order: DirOrder) -> Result<Lost, SimError> {
    (0..20).try_fold(Lost::default(), |sum, seed| {
        let lost = lose_power(seed, order)?;
        Ok(Lost { signals: sum.signals + lost.signals, artifacts: sum.artifacts + lost.artifacts })
    })
}

/// On such a disk, the sync of the log also keeps its name, so no signal is lost. An artifact can
/// be, because the line that names it may be on the disk before the new name of the artifact.
#[test]
fn a_journaled_disk_keeps_each_signal_of_the_watch() {
    let lost = lose_power_often(DirOrder::Journaled);
    assert_eq!(lost.map(|lost| lost.signals), Ok(0));
}

/// Known flaw: `T-BUG-WATCH-DOES-NOT-SYNC-DIRECTORIES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the log of the watch is gone after a loss of power")]
fn a_new_log_stays_when_the_power_is_lost() {
    let lost = lose_power_often(DirOrder::Posix);
    assert!(lost.is_ok(), "the watch does not run: {lost:?}");
    let signals = lost.map_or(0, |lost| lost.signals);
    assert_eq!(signals, 0, "the log of the watch is gone after a loss of power");
}

/// Known flaw: `T-BUG-WATCH-DOES-NOT-SYNC-DIRECTORIES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a signal names an artifact that is gone after a loss of power")]
fn an_artifact_stays_when_the_power_is_lost() {
    for order in [DirOrder::Journaled, DirOrder::Posix] {
        let lost = lose_power_often(order);
        assert!(lost.is_ok(), "the watch does not run: {lost:?}");
        let artifacts = lost.map_or(0, |lost| lost.artifacts);
        assert_eq!(artifacts, 0, "a signal names an artifact that is gone after a loss of power");
    }
}

/// Append one review to a new log in a directory that is on the disk already. Returns how many
/// disks have no signal after the review had ended.
fn review_then_lose_power(seed: u64, order: DirOrder) -> Result<usize, SimError> {
    let dir = Scratch::new().ok_or_else(|| fail("power_fixture"))?;
    let root = dir.path().join("disk");
    fs::create_dir_all(root.join("log")).map_err(|_| fail("power_fixture"))?;
    let log = root.join("log/signals.jsonl");
    let summary =
        SignalSummary::try_new("review point".to_owned()).map_err(|_| fail("power_fixture"))?;
    let event = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::CrossReview,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Observed,
        commit_oid: GitOid::try_new(COMMIT).map_err(|_| fail("power_fixture"))?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary,
            target_layer: None,
            witness: None,
        }),
    })
    .map_err(|_| fail("power_fixture"))?;
    let disk =
        PowerRecorder::with_order(&root, order, seed, DISKS).map_err(|_| fail("power_fixture"))?;
    let added = disk.run(|| append_signals_jsonl(&log, &[event]));
    check(added.is_ok(), "power_review_failed")?;
    disk.acknowledge(1);
    let crashes = disk.crashes().map_err(|_| fail("power_fixture"))?;
    let mut lost = 0;
    for (number, crash) in crashes.iter().enumerate() {
        lost += read_disk(crash, &dir.path().join(format!("after-{number}")))?.signals;
    }
    Ok(lost)
}

fn review_and_lose_power_often(order: DirOrder) -> Result<usize, SimError> {
    (0..20).try_fold(0, |sum, seed| Ok(sum + review_then_lose_power(seed, order)?))
}

/// Known flaw: `T-BUG-WATCH-DOES-NOT-SYNC-DIRECTORIES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the log of a review is gone after a loss of power")]
fn a_new_log_of_a_review_stays_when_the_power_is_lost() {
    assert_eq!(review_and_lose_power_often(DirOrder::Journaled), Ok(0), "the review does not run");
    let lost = review_and_lose_power_often(DirOrder::Posix);
    assert!(lost.is_ok(), "the review does not run: {lost:?}");
    assert_eq!(lost, Ok(0), "the log of a review is gone after a loss of power");
}
