//! `sym babl-f backtest` after another one that was killed while its detector ran.

use core::num::NonZeroU32;
use std::fs;
use std::path::{Path, PathBuf};

use symbiote_adapter_cli::{
    CliTimeoutSecs, CommandSpec, ProcessError, ProcessExit, ProcessOutput, ProcessRunner,
};
use symbiote_babl::{
    AffectedCrates, BurndownMode, CandidateDetectorKind, CandidateSpec, GitOid, LinkedTags,
    WorkStratum,
};
use symbiote_babl_runner::backtest::{BablFBacktestOptions, execute_babl_f_backtest_with_ports};
use symbiote_babl_runner::types::OutputFormat;
use symbiote_babl_runner::watch::{SignalLogPath, WatchRepoPath, WatchScratchDir};
use symbiote_runtime::{ManualClock, ManualTempIdPort};
use symbiote_sim::{SimError, run_until_simulated_crash, simulate_crash};

use crate::runner_contract::{Scratch, check, fail};

const FIX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PARENT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

/// Answers `git` and a detector that finds nothing, or kills the backtest when it starts.
struct Tools {
    kills: bool,
}

impl ProcessRunner for Tools {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let words = spec.args.as_slice();
        let has = |word: &str| words.iter().any(|arg| arg == word);
        if spec.program.as_str() != "git" {
            if self.kills {
                simulate_crash();
            }
        } else if has("add") {
            let place = words.iter().find(|arg| Path::new(arg).is_absolute() && arg.contains("wt"));
            let made = place.map(fs::create_dir_all);
            if !matches!(made, Some(Ok(()))) {
                return Err(ProcessError::IoFailed("no place for a worktree".to_owned()));
            }
        }
        let answer = if has("rev-parse") { PARENT } else { "" };
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, answer.to_owned(), String::new()))
    }
}

fn options(root: &Path) -> Option<BablFBacktestOptions> {
    let text = |name: &str| root.join(name).to_string_lossy().into_owned();
    Some(BablFBacktestOptions {
        fix_commit: GitOid::try_new(FIX).ok()?,
        candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned()).ok()?,
        detector_kind: CandidateDetectorKind::ClippyConfig,
        rule_id: None,
        repo_path: WatchRepoPath::try_new(text("repo")).ok()?,
        scratch_dir: Some(WatchScratchDir::try_new(text("scratch")).ok()?),
        signal_log: Some(SignalLogPath::try_new(text("signals.jsonl")).ok()?),
        timeout_secs: CliTimeoutSecs::const_new::<300>(),
        stratum: WorkStratum::L2,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        burndown_mode: BurndownMode::Disabled,
        plan_file: None,
        draft_branch: None,
        autofix_tool: None,
        format: OutputFormat::Json,
    })
}

/// Run a backtest as the process `id`. Tells if it came to its end.
fn backtest(root: &Path, id: u32, kills: bool) -> Result<bool, SimError> {
    let options = options(root).ok_or_else(|| fail("backtest_kill_fixture"))?;
    let names = ManualTempIdPort::new(root, NonZeroU32::MIN.saturating_add(id));
    let clock = ManualClock::new();
    let mut tools = Tools { kills };
    match run_until_simulated_crash(|| {
        execute_babl_f_backtest_with_ports(&options, &mut tools, &clock, &names)
    }) {
        Ok(Ok(_)) => Ok(true),
        Ok(Err(_)) => Err(fail("backtest_kill_run_failed")),
        Err(_) => Ok(false),
    }
}

fn left_in(dir: &Path) -> Result<Vec<PathBuf>, SimError> {
    let entries = fs::read_dir(dir).map_err(|_| fail("backtest_kill_fixture"))?;
    Ok(entries.flatten().map(|entry| entry.path()).collect())
}

/// What is in the scratch directory after a killed backtest and a whole one.
fn left_after_a_kill() -> Result<Vec<PathBuf>, SimError> {
    let root = Scratch::new().ok_or_else(|| fail("backtest_kill_fixture"))?;
    let scratch = root.path().join("scratch");
    fs::create_dir(root.path().join("repo")).map_err(|_| fail("backtest_kill_fixture"))?;
    check(backtest(root.path(), 1, false)?, "backtest_kill_without_a_kill")?;
    check(left_in(&scratch)?.is_empty(), "backtest_kill_leftovers_without_a_kill")?;
    check(!backtest(root.path(), 2, true)?, "backtest_kill_did_not_come")?;
    check(!left_in(&scratch)?.is_empty(), "backtest_kill_left_nothing")?;
    check(backtest(root.path(), 3, false)?, "backtest_kill_without_a_kill")?;
    left_in(&scratch)
}

/// Known flaw: `T-BUG-KILLED-BACKTEST-LEAVES-DIRECTORIES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a killed backtest leaves directories")]
fn a_backtest_removes_what_a_killed_one_left() {
    let left = left_after_a_kill();
    assert!(left.is_ok(), "{left:?}");
    let left = left.unwrap_or_default();
    assert!(left.is_empty(), "a killed backtest leaves directories: {left:?}");
}
