//! `sym babl-f backtest` many times over one repository and one signal log.
//!
//! The workshop answers `git`, the detectors, the autofix tools and `dag-chart`. A detector finds
//! something, finds nothing, or is broken in one of the ways of its kind. Any command can fail.
//! Between the runs a person proposes rules and rules on them, and during a run someone can
//! propose the rule again, or save another text of the rule file.
//!
//! Oracles, from the options, the log and what the workshop answered:
//! - a run has a result exactly if its burn-down is allowed, before and after the detector ran, and
//!   no command that counts failed. The first failure ends the work, except for the cleanup;
//! - the detector runs on the parent, then on the fix, in a worktree of that commit, with the rule
//!   file as it was at the start;
//! - a result adds one signal to the log, with what the detector told, and else the log stays;
//! - a branch or a task is made only by a run with a result, for a rule that a person accepted, and
//!   no other branch or task changes;
//! - no worktree, target directory or rule copy stays.

use core::num::NonZeroU32;
use core::sync::atomic::AtomicBool;
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use serde_json::json;
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ExitCode, FakeProcessRunner, ProcessError,
    ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner, SharedBuildCacheMode,
};
use symbiote_babl::{
    AffectedCrates, BacktestVerdict, BurndownMode, CandidateDetectorKind, CandidateSpec,
    CausalParents, ClaimStatus, FormatVersion, GitOid, HumanVerdict, LinkedTags, PreventionLayer,
    ProposalPayload, RationaleText, ReproWitness, RuleId, SignalBody, SignalEvent,
    SignalEventParams, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_babl_runner::babl_f::{
    BABLF_PROPOSAL_PRODUCER_ID, BablFDecideOptions, execute_babl_f_decide,
};
use symbiote_babl_runner::backtest::{
    BablFBacktestOptions, BablFBacktestOutput, DraftBranchName, RatifiedCandidateCheck,
    derive_default_rule_id_with_content, execute_babl_f_backtest_with_ports,
};
use symbiote_babl_runner::types::{OutputFormat, PlanPath};
use symbiote_babl_runner::watch::{SignalLogPath, WatchRepoPath, WatchScratchDir};
use symbiote_event_log::EventId;
use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{FileSignalLogStore, ManualClock, ManualTempIdPort, SignalLogStore as _};
use symbiote_sim::{SimError, SimRng};

use crate::runner_contract::{Scratch, check, fail};

const FIX: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PARENT: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const STEPS: usize = 14;
const LIMIT_SECS: u16 = 300;
const RULE_FILE: &str = "unwrap.yml";
const RULE: &str = "id: unwrap\nlanguage: rust\nseverity: error\nrule:\n  pattern: $X.unwrap()\n";
const FIXING_RULE: &str = "id: unwrap\nlanguage: rust\nseverity: error\nrule:\n  pattern: $X.unwrap()\nfix: $X.unwrap_or_default()\n";
const BRANCHES: [&str; 3] = ["draft/one", "draft/two", "main"];

const CANDIDATES: [(CandidateDetectorKind, &str); 6] = [
    (CandidateDetectorKind::ClippyConfig, "clippy::unwrap_used"),
    (CandidateDetectorKind::AstGrepRule, "$X.unwrap()"),
    (CandidateDetectorKind::AstGrepRule, RULE_FILE),
    (CandidateDetectorKind::XtaskVerifyCheck, "verify"),
    (CandidateDetectorKind::XtaskVerifyCheck, "doc_refs"),
    (CandidateDetectorKind::GeneratorImprovement, "unwrap_never"),
];

/// Counters returned by [`run_backtest_loop_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct BacktestLoopReport {
    clean_catches: usize,
    missed: usize,
    false_positives: usize,
    broken_detectors: usize,
    /// Commands that failed.
    faults: usize,
    /// Burn-downs that the gate refused before any work.
    refused: usize,
    /// Burn-downs that were refused because the log changed during the detector runs.
    overtaken: usize,
    /// Rule files that were saved again during a run.
    saved_again: usize,
    queued: usize,
    /// Tasks that were there already, and fit.
    queued_before: usize,
    drafted: usize,
    /// Autofixes that changed nothing.
    unchanged: usize,
    /// Drafts whose branch was there already.
    taken_branches: usize,
    /// Accepted rules without a record of the candidate that was meant.
    unverified: usize,
    torn: usize,
}

fn made<T, E>(result: Result<T, E>) -> Result<T, SimError> {
    result.map_err(|_| fail("backtest_fixture"))
}

fn text_of(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// What makes a candidate the one that a person accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Identity {
    kind: CandidateDetectorKind,
    candidate: &'static str,
    rule_file: Option<Vec<u8>>,
}

/// A line of the log.
#[derive(Debug, Clone)]
enum Line {
    Backtest { rule: RuleId, identity: Identity },
    Proposal { rule: RuleId, id: EventId },
    Ruling { target: EventId, status: ClaimStatus },
}

/// The latest proposal of `rule`, its status, and where the last ruling on it is.
fn claim(lines: &[Line], rule: &RuleId) -> Option<(EventId, ClaimStatus, usize)> {
    let latest = lines.iter().rev().find_map(|line| match line {
        Line::Proposal { rule: known, id } if known == rule => Some(*id),
        Line::Proposal { .. } | Line::Backtest { .. } | Line::Ruling { .. } => None,
    })?;
    let ruling = lines.iter().enumerate().rev().find_map(|(at, line)| match line {
        Line::Ruling { target, status } if *target == latest => Some((*status, at)),
        Line::Ruling { .. } | Line::Backtest { .. } | Line::Proposal { .. } => None,
    });
    let (status, at) = ruling.unwrap_or((ClaimStatus::Proposed, lines.len()));
    Some((latest, status, at))
}

/// Whether a person accepted `rule` for the candidate, as far as the log tells.
fn ratified(
    lines: &[Line],
    rule: &RuleId,
    derived: &RuleId,
    identity: &Identity,
) -> Option<RatifiedCandidateCheck> {
    let (_, status, ruled_at) = claim(lines, rule)?;
    if status != ClaimStatus::Accepted {
        return None;
    }
    if rule == derived {
        return Some(RatifiedCandidateCheck::Verified);
    }
    // The name says which candidate it is for, and it is another one.
    if rule.as_str().starts_with("backtest:") {
        return None;
    }
    let mut known = lines[..ruled_at].iter().filter_map(|line| match line {
        Line::Backtest { rule: tested, identity } if tested == rule => Some(identity),
        Line::Backtest { .. } | Line::Proposal { .. } | Line::Ruling { .. } => None,
    });
    let Some(first) = known.next() else {
        return Some(RatifiedCandidateCheck::UnverifiedExplicitRuleId);
    };
    (first == identity && known.all(|other| other == identity))
        .then_some(RatifiedCandidateCheck::Verified)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answer {
    Clean,
    Found(u32),
    Broken(usize),
}

impl Answer {
    fn draw(rng: &mut SimRng, is_likely: bool) -> Self {
        if rng.chance_percent(12) {
            Self::Broken(rng.next_usize_below(3))
        } else if rng.chance_percent(if is_likely { 80 } else { 15 }) {
            Self::Found(u32::try_from(rng.next_usize_below(4)).unwrap_or(0) + 1)
        } else {
            Self::Clean
        }
    }

    /// How many findings a detector of `kind` can tell of.
    const fn count(self, kind: CandidateDetectorKind) -> u32 {
        match (self, kind) {
            (Self::Clean | Self::Broken(_), _) => 0,
            (Self::Found(_), CandidateDetectorKind::XtaskVerifyCheck) => 1,
            (Self::Found(count), _) => count,
        }
    }

    /// The output of a detector of `kind`.
    fn output(self, kind: CandidateDetectorKind, candidate: &str) -> ProcessOutput {
        let end = |code: u8, out: String, err: &str| {
            ProcessOutput::new(ProcessExit::Exited(ExitCode::new(code)), out, err.to_owned())
        };
        if self == Self::Broken(0) {
            return ProcessOutput::new(ProcessExit::Signaled, String::new(), "killed".to_owned());
        }
        let is_first = self == Self::Broken(1);
        match kind {
            CandidateDetectorKind::ClippyConfig => {
                let message = |lint: &str| {
                    let message =
                        json!({"level": "error", "message": "no", "code": {"code": lint}});
                    json!({"reason": "compiler-message", "message": message}).to_string() + "\n"
                };
                let noise = json!({"reason": "compiler-artifact"}).to_string() + "\n";
                match self {
                    Self::Clean => end(0, noise, ""),
                    Self::Found(count) => {
                        let found: String = (0..count).map(|_| message(candidate)).collect();
                        end(101, noise + &found + &message("E0308"), "error: could not compile")
                    }
                    Self::Broken(_) if is_first => end(101, message("E0308"), "error: no"),
                    Self::Broken(_) => end(1, message(candidate), "error: no such command"),
                }
            }
            CandidateDetectorKind::AstGrepRule => match self {
                Self::Clean => end(0, String::new(), ""),
                Self::Found(count) => {
                    let found = json!({"file": "src/lib.rs", "text": "x.unwrap()"});
                    let found = format!("{found}\n").repeat(usize::try_from(count).unwrap_or(0));
                    end(1, found, "Error: some error(s) found in code.")
                }
                Self::Broken(_) => {
                    end(if is_first { 6 } else { 2 }, String::new(), "Error: Cannot read rule")
                }
            },
            CandidateDetectorKind::XtaskVerifyCheck => match self {
                Self::Clean if candidate == "verify" => {
                    end(0, "verify: passed all checks\n".to_owned(), "")
                }
                Self::Clean => end(0, format!("verify: passed {candidate}\n"), ""),
                Self::Found(_) => {
                    let told = format!("xtask `verify` failed: {candidate}: a finding");
                    end(1, String::new(), &told)
                }
                Self::Broken(_) if is_first => end(0, String::new(), ""),
                Self::Broken(_) => {
                    let told = format!("xtask `verify` failed: unknown verify check `{candidate}`");
                    end(1, String::new(), &told)
                }
            },
            CandidateDetectorKind::GeneratorImprovement => {
                let told = |word: &str, passed: u32, failed: u32| {
                    format!("test result: {word}. {passed} passed; {failed} failed; 0 ignored\n")
                };
                match self {
                    Self::Clean => end(0, told("ok", 0, 0) + &told("ok", 3, 0), ""),
                    Self::Found(count) => end(101, told("FAILED", 1, count), "error: test failed"),
                    Self::Broken(_) if is_first => end(0, told("ok", 0, 0), ""),
                    Self::Broken(_) => end(101, String::new(), "error: could not compile"),
                }
            }
        }
    }
}

/// What someone else does while the detector runs.
#[derive(Debug, Clone)]
enum Meanwhile {
    Nothing,
    SaveRuleFile,
    ProposeAgain(RuleId),
}

/// The repository and the tools of one run.
struct Workshop<'a> {
    rng: &'a mut SimRng,
    report: &'a mut BacktestLoopReport,
    clock: Arc<ManualClock>,
    places: &'a Places,
    identity: &'a Identity,
    answers: [Answer; 2],
    meanwhile: Meanwhile,
    /// The id of the proposal that was made during the run.
    proposed: Option<EventId>,
    branches: BTreeSet<String>,
    /// The title and the description of each task.
    tasks: BTreeMap<String, (String, String)>,
    worktrees: BTreeMap<PathBuf, String>,
    added: u32,
    detected: usize,
    took_ms: [u64; 2],
    autofixes: usize,
    changed: Vec<String>,
    is_committed: bool,
    /// A command that counts failed.
    failed: bool,
    /// The cleanup failed, so that git may still know a worktree.
    is_unclean: bool,
    /// The first broken rule.
    broken: Option<&'static str>,
}

type Ran = Result<ProcessOutput, ProcessError>;

fn end(code: u8, text: &str) -> ProcessOutput {
    let (out, err) = if code == 0 { (text, "") } else { ("", text) };
    ProcessOutput::new(ProcessExit::Exited(ExitCode::new(code)), out.to_owned(), err.to_owned())
}

impl Workshop<'_> {
    fn must(&mut self, holds: bool, rule: &'static str) {
        if !holds && self.broken.is_none() {
            self.broken = Some(rule);
        }
    }

    /// A command of the work, not of the cleanup, starts. It may fail for no reason of its own.
    fn work(&mut self) -> Option<Ran> {
        self.must(!self.failed, "backtest_goes_on_after_a_failure");
        if !self.rng.chance_percent(2) {
            return None;
        }
        self.failed = true;
        self.report.faults += 1;
        Some(match self.rng.next_usize_below(3) {
            0 => Err(ProcessError::IoFailed("made to fail".to_owned())),
            1 => Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::DEFAULT }),
            _ => Ok(end(128, "fatal: made to fail")),
        })
    }

    fn git(&mut self, place: &str, words: &[&str]) -> Ran {
        let is_cleanup = matches!(words, ["worktree", "remove" | "prune", ..]);
        if is_cleanup {
            if self.rng.chance_percent(3) {
                self.is_unclean = true;
                return Ok(end(128, "fatal: made to fail"));
            }
        } else if let Some(failed) = self.work() {
            // A failed `worktree add` can leave a part of the worktree.
            if let ["worktree", "add", _, path, _] = words
                && self.rng.chance_percent(50)
            {
                drop(fs::create_dir_all(path));
            }
            if words.starts_with(&["worktree", "add"]) {
                self.added += 1;
            }
            return failed;
        }
        let is_in_repo = Path::new(place) == self.places.repo;
        let is_draft =
            self.worktrees.get(Path::new(place)).is_some_and(|commit| commit.as_str() == FIX);
        let needs_draft = matches!(
            words,
            ["add" | "commit" | "status" | "branch", ..] | ["rev-parse", "--verify", "HEAD"]
        );
        self.must(if needs_draft { is_draft } else { is_in_repo }, "backtest_git_in_another_place");
        Ok(match *words {
            ["rev-parse", "--verify", "HEAD"] => {
                self.must(self.is_committed, "backtest_rev_parse_before_the_commit");
                end(0, &format!("{FIX}\n"))
            }
            ["rev-parse", "--verify", rev] => {
                self.must(rev == format!("{FIX}~1^{{commit}}"), "backtest_parent_of_another");
                end(0, &format!("{PARENT}\n"))
            }
            ["show-ref", "--verify", "--quiet", name] => {
                let name = name.strip_prefix("refs/heads/").unwrap_or_default();
                let is_taken = self.branches.contains(name);
                self.failed |= is_taken;
                self.report.taken_branches += usize::from(is_taken);
                end(u8::from(!is_taken), "")
            }
            ["worktree", "add", "--detach", path, commit] => {
                self.added += 1;
                drop(fs::create_dir_all(path));
                drop(self.worktrees.insert(PathBuf::from(path), commit.to_owned()));
                end(0, "")
            }
            ["worktree", "remove", "--force", "--force", path] => {
                drop(self.worktrees.remove(Path::new(path)));
                drop(fs::remove_dir_all(path));
                end(0, "")
            }
            ["worktree", "prune"] => {
                self.worktrees.retain(|path, _| path.is_dir());
                end(0, "")
            }
            ["status", "--porcelain", "-z", "--untracked-files=all"] => {
                let told: Vec<String> =
                    self.changed.iter().map(|path| format!(" M {path}\0")).collect();
                end(0, &told.concat())
            }
            ["add", "-A"] => end(0, ""),
            ["commit", "-m", _] => {
                self.must(!self.changed.is_empty(), "backtest_commit_of_nothing");
                self.is_committed = true;
                end(0, "")
            }
            ["branch", name, target] => {
                self.must(self.is_committed, "backtest_branch_before_the_commit");
                self.must(target == FIX, "backtest_branch_unexpected_target");
                let is_new = self.branches.insert(name.to_owned());
                self.must(is_new, "backtest_branch_was_there");
                end(0, "")
            }
            _ => {
                self.must(false, "backtest_unknown_git_command");
                end(129, "error: unknown")
            }
        })
    }

    fn dag_chart(&mut self, words: &[&str]) -> Ran {
        if let Some(failed) = self.work() {
            return failed;
        }
        let plan = text_of(&self.places.plan);
        Ok(match *words {
            ["--file", file, "add", "--title", title, "--description", description, id] => {
                self.must(file == plan, "backtest_task_in_another_plan");
                if self.tasks.contains_key(id) {
                    return Ok(end(1, &format!("Error: task already exists: {id}")));
                }
                let task = (title.to_owned(), description.to_owned());
                drop(self.tasks.insert(id.to_owned(), task));
                self.report.queued += 1;
                end(0, "")
            }
            ["--file", file, "show", id] => {
                self.must(file == plan, "backtest_task_in_another_plan");
                let Some((title, description)) = self.tasks.get(id) else {
                    self.must(false, "backtest_shows_no_task");
                    return Ok(end(1, "Error: unknown task"));
                };
                let told = json!({"id": id, "title": title, "description": description});
                // The task of this name can be for something else, also for another candidate of a
                // rule that the user named.
                let (kind, candidate) = (self.identity.kind.as_str(), self.identity.candidate);
                if description.contains(&format!("{kind} candidate `{candidate}`")) {
                    self.report.queued_before += 1;
                } else {
                    self.failed = true;
                }
                end(0, &told.to_string())
            }
            _ => {
                self.must(false, "backtest_unknown_task_command");
                end(2, "error: unknown")
            }
        })
    }

    /// The rule that a command of `ast-grep` was given.
    fn check_rule(&mut self, words: &[&str]) {
        let named =
            words.iter().position(|word| *word == "--rule").and_then(|at| words.get(at + 1));
        let given = named.and_then(|path| fs::read(path).ok());
        let is_right = if self.identity.rule_file.is_some() {
            given == self.identity.rule_file
        } else {
            let inline = words.iter().any(|word| {
                serde_json::from_str::<serde_json::Value>(word)
                    .is_ok_and(|rule| rule["rule"]["pattern"] == self.identity.candidate)
            });
            named.is_none() && inline
        };
        self.must(is_right, "backtest_rule_of_another_text");
    }

    fn detect(&mut self, commit: &str, words: &[&str]) -> ProcessOutput {
        let side = self.detected;
        self.detected += 1;
        self.must([PARENT, FIX].get(side) == Some(&commit), "backtest_detector_on_another_commit");
        if self.identity.kind == CandidateDetectorKind::AstGrepRule {
            self.check_rule(words);
        } else {
            self.must(words.last() == Some(&self.identity.candidate), "backtest_other_candidate");
        }
        if side == 0 {
            self.meddle();
        }
        let took = 1 + self.rng.next_usize_below(5_000) as u64;
        let _ = self.clock.advance(Duration::from_millis(took));
        let Some(answer) = self.answers.get(side).copied() else {
            self.must(false, "backtest_detector_ran_again");
            return end(1, "");
        };
        self.took_ms[side] = took;
        if matches!(answer, Answer::Broken(_)) {
            self.failed = true;
            self.report.broken_detectors += 1;
        }
        answer.output(self.identity.kind, self.identity.candidate)
    }

    /// Someone else works in the repository.
    fn meddle(&mut self) {
        match self.meanwhile.clone() {
            Meanwhile::Nothing => {}
            Meanwhile::SaveRuleFile => {
                self.report.saved_again += 1;
                drop(fs::write(self.places.repo.join(RULE_FILE), "id: another\n"));
            }
            Meanwhile::ProposeAgain(rule) => {
                self.proposed = propose(&self.places.log, &rule).ok();
                self.must(self.proposed.is_some(), "backtest_log_in_use_too_early");
            }
        }
    }

    fn autofix(&mut self, commit: &str, words: &[&str]) -> ProcessOutput {
        self.autofixes += 1;
        self.must(self.detected == 2 && commit == FIX, "backtest_autofix_in_another_place");
        if self.identity.kind == CandidateDetectorKind::AstGrepRule {
            self.check_rule(words);
        } else {
            self.must(words.last() == Some(&self.identity.candidate), "backtest_other_candidate");
        }
        if self.rng.chance_percent(15) {
            self.failed = true;
            return end(101, "error: the fix does not compile");
        }
        if self.rng.chance_percent(70) {
            self.changed = vec!["src/lib.rs".to_owned(), "docs/notes.md".to_owned()];
        }
        end(0, "")
    }
}

impl ProcessRunner for Workshop<'_> {
    fn run(&mut self, spec: &CommandSpec) -> Ran {
        let words: Vec<&str> =
            spec.args.as_slice().iter().map(symbiote_adapter_cli::CommandArg::as_str).collect();
        match (spec.program.as_str(), words.as_slice()) {
            ("git", ["-C", place, rest @ ..]) => self.git(place, rest),
            ("dag-chart", rest) => self.dag_chart(rest),
            _ => {
                self.must(false, "backtest_unknown_program");
                Err(ProcessError::NoScriptedResponse)
            }
        }
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        limit: Option<CliTimeoutSecs>,
        _: Option<u64>,
        _: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if let Some(failed) = self.work() {
            return failed.map(Some).map_err(ProcessFailure::Terminal);
        }
        self.must(limit.map(CliTimeoutSecs::as_u16) == Some(LIMIT_SECS), "backtest_time_limit");
        // It must not build in the target directory of the user.
        let has_own_target = match env_policy.build_cache() {
            SharedBuildCacheMode::SharedTargetDir(dir) => {
                let dir = Path::new(dir.as_str());
                dir.starts_with(&self.places.scratch) && dir.is_dir()
            }
            SharedBuildCacheMode::Disabled | SharedBuildCacheMode::Sccache => false,
        };
        self.must(has_own_target, "backtest_target_directory");
        let words: Vec<&str> =
            spec.args.as_slice().iter().map(symbiote_adapter_cli::CommandArg::as_str).collect();
        let place = spec.working_dir.as_ref().map(|dir| PathBuf::from(dir.as_str()));
        let commit = place.and_then(|place| self.worktrees.get(&place).cloned());
        let Some(commit) = commit else {
            self.must(false, "backtest_tool_outside_of_a_worktree");
            return Err(ProcessFailure::Terminal(ProcessError::NoScriptedResponse));
        };
        let is_autofix = words.iter().any(|word| ["--fix", "--update-all"].contains(word));
        Ok(Some(if is_autofix {
            self.autofix(&commit, &words)
        } else {
            self.detect(&commit, &words)
        }))
    }
}

/// The paths of one repository.
struct Places {
    _dir: Scratch,
    repo: PathBuf,
    scratch: PathBuf,
    log: PathBuf,
    plan: PathBuf,
}

/// Write a proposal of `rule` to the log.
fn propose(log: &Path, rule: &RuleId) -> Result<EventId, SimError> {
    let payload = made(ProposalPayload::try_new(
        rule.clone(),
        PreventionLayer::DeterministicTool,
        None,
        made(SignalSummary::try_new("use the rule".to_owned()))?,
        made(RationaleText::try_new("it finds a real defect".to_owned()))?,
        None,
    ))?;
    let event = made(SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::StaticVerify,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Proposed,
        commit_oid: made(GitOid::try_new(FIX))?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Proposal(payload),
    }))?;
    let mut store = made(FileSignalLogStore::open(log))?;
    made(store.append_next(BABLF_PROPOSAL_PRODUCER_ID, event)).map(|accepted| accepted.id())
}

/// The state that stays between the runs.
struct Shop {
    places: Places,
    clock: Arc<ManualClock>,
    ids: ManualTempIdPort,
    lines: Vec<Line>,
    branches: BTreeSet<String>,
    tasks: BTreeMap<String, (String, String)>,
    /// The candidate of each derived rule id.
    named: BTreeMap<RuleId, Identity>,
}

/// What the options allow before any work, according to the log.
struct Allowed {
    check: Option<RatifiedCandidateCheck>,
    is_allowed: bool,
}

impl Shop {
    fn new() -> Result<Self, SimError> {
        let dir = Scratch::new().ok_or_else(|| fail("backtest_fixture"))?;
        let root = dir.path().to_path_buf();
        let places = Places {
            _dir: dir,
            repo: root.join("repo"),
            scratch: root.join("scratch"),
            log: root.join("signals.jsonl"),
            plan: root.join("repo/plan.yaml"),
        };
        made(fs::create_dir_all(&places.repo))?;
        Ok(Self {
            places,
            clock: Arc::new(ManualClock::new()),
            ids: ManualTempIdPort::new(root, NonZeroU32::MIN),
            lines: Vec::new(),
            branches: BTreeSet::from(["draft/two".to_owned(), "main".to_owned()]),
            tasks: BTreeMap::new(),
            named: BTreeMap::new(),
        })
    }

    /// Choose a candidate, and write its rule file as it is now.
    fn candidate(&self, rng: &mut SimRng) -> Result<Identity, SimError> {
        let (kind, candidate) = CANDIDATES[rng.next_usize_below(CANDIDATES.len())];
        let rule_file = if candidate == RULE_FILE {
            let path = self.places.repo.join(RULE_FILE);
            let text = if rng.chance_percent(70) { FIXING_RULE } else { RULE };
            made(fs::write(path, text))?;
            Some(text.as_bytes().to_vec())
        } else {
            None
        };
        Ok(Identity { kind, candidate, rule_file })
    }

    /// The rule id that a backtest without an explicit one uses. No two candidates share one.
    fn derive(&mut self, identity: &Identity) -> Result<RuleId, SimError> {
        let candidate = made(CandidateSpec::try_new(identity.candidate.to_owned()))?;
        let rule_file = identity.rule_file.as_deref();
        let rule = made(derive_default_rule_id_with_content(
            "backtest",
            identity.kind,
            &candidate,
            rule_file,
        ))?;
        let known = self.named.entry(rule.clone()).or_insert_with(|| identity.clone());
        check(known == identity, "backtest_rule_id_of_two_candidates")?;
        Ok(rule)
    }

    /// The derived id of the candidate, the one of another candidate, or a name of the user.
    fn rule(&mut self, rng: &mut SimRng, identity: &Identity) -> Result<RuleId, SimError> {
        let derived = self.derive(identity)?;
        match rng.next_usize_below(10) {
            0 => Ok(self.named.keys().next().cloned().unwrap_or(derived)),
            1..=3 => made(RuleId::try_new("team:no-unwrap".to_owned())),
            _ => Ok(derived),
        }
    }

    /// Propose a rule, or rule on an open proposal.
    fn decide(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let identity = self.candidate(rng)?;
        let rule = self.rule(rng, &identity)?;
        let id = propose(&self.places.log, &rule)?;
        self.lines.push(Line::Proposal { rule, id });
        let (verdict, status) = match rng.next_usize_below(10) {
            0 => return Ok(()),
            1 => (HumanVerdict::Rejected, ClaimStatus::Rejected),
            2 => (HumanVerdict::Contested, ClaimStatus::Contested),
            _ => (HumanVerdict::Accepted, ClaimStatus::Accepted),
        };
        let options = BablFDecideOptions {
            repo_path: made(WatchRepoPath::try_new(text_of(&self.places.repo)))?,
            signal_log: Some(made(SignalLogPath::try_new(text_of(&self.places.log)))?),
            target_event: id,
            verdict,
            rationale: made(RationaleText::try_new("a person says so".to_owned()))?,
            preferences: None,
            commit_oid: None,
            supersedes_rule: None,
            trade_off: None,
            retirement_gate: None,
            format: OutputFormat::Json,
        };
        let ruled = made(execute_babl_f_decide(&options, &mut FakeProcessRunner::new()))?;
        check(ruled.resulting_status == status, "backtest_status_of_a_ruling")?;
        self.lines.push(Line::Ruling { target: id, status });
        Ok(())
    }

    fn options(
        &self,
        rng: &mut SimRng,
        identity: &Identity,
        rule: Option<RuleId>,
    ) -> Result<BablFBacktestOptions, SimError> {
        let mode = [
            BurndownMode::Disabled,
            BurndownMode::QueuePlanTask,
            BurndownMode::DraftBranch,
            BurndownMode::DraftBranch,
        ][rng.next_usize_below(4)];
        let branch = match rng.next_usize_below(8) {
            0 => None,
            1 => Some(BRANCHES[1]),
            2 => Some(BRANCHES[2]),
            _ => Some(BRANCHES[0]),
        };
        let branch =
            branch.map(|name| made(DraftBranchName::try_new(name.to_owned()))).transpose()?;
        Ok(BablFBacktestOptions {
            fix_commit: made(GitOid::try_new(FIX))?,
            candidate: made(CandidateSpec::try_new(identity.candidate.to_owned()))?,
            detector_kind: identity.kind,
            rule_id: rule,
            repo_path: made(WatchRepoPath::try_new(text_of(&self.places.repo)))?,
            scratch_dir: Some(made(WatchScratchDir::try_new(text_of(&self.places.scratch)))?),
            signal_log: Some(made(SignalLogPath::try_new(text_of(&self.places.log)))?),
            timeout_secs: CliTimeoutSecs::const_new::<LIMIT_SECS>(),
            stratum: WorkStratum::L2,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            burndown_mode: mode,
            plan_file: Some(made(PlanPath::try_new(text_of(&self.places.plan)))?),
            draft_branch: branch,
            autofix_tool: None,
            format: OutputFormat::Json,
        })
    }

    fn allowed(
        &self,
        options: &BablFBacktestOptions,
        rule: &RuleId,
        derived: &RuleId,
        identity: &Identity,
    ) -> Allowed {
        let check = ratified(&self.lines, rule, derived, identity);
        let is_allowed = match options.burndown_mode {
            BurndownMode::Disabled => return Allowed { check: None, is_allowed: true },
            BurndownMode::QueuePlanTask => check.is_some(),
            BurndownMode::DraftBranch => {
                let branch = options.draft_branch.as_ref().map(DraftBranchName::as_str);
                let has_fix = match identity.kind {
                    CandidateDetectorKind::ClippyConfig => true,
                    CandidateDetectorKind::AstGrepRule => {
                        identity.rule_file.as_deref() == Some(FIXING_RULE.as_bytes())
                    }
                    CandidateDetectorKind::XtaskVerifyCheck
                    | CandidateDetectorKind::GeneratorImprovement => false,
                };
                check.is_some() && has_fix && branch.is_some_and(|name| name != "main")
            }
        };
        Allowed { check, is_allowed }
    }

    fn whole_lines(&self) -> Vec<u8> {
        let bytes = fs::read(&self.places.log).unwrap_or_default();
        let end = bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |last| last + 1);
        bytes[..end].to_vec()
    }

    /// Run a backtest, and check what it told and what it left.
    fn backtest(
        &mut self,
        rng: &mut SimRng,
        report: &mut BacktestLoopReport,
    ) -> Result<(), SimError> {
        let identity = self.candidate(rng)?;
        let derived = self.derive(&identity)?;
        let rule = self.rule(rng, &identity)?;
        let explicit = (rule != derived).then(|| rule.clone());
        let options = self.options(rng, &identity, explicit)?;
        let allowed = self.allowed(&options, &rule, &derived, &identity);
        let before = self.whole_lines();
        if !before.is_empty() && rng.chance_percent(10) {
            made(fs::write(&self.places.log, [before.as_slice(), b"{\"torn"].concat()))?;
            report.torn += 1;
        }
        if options.burndown_mode == BurndownMode::QueuePlanTask && rng.chance_percent(10) {
            let id = symbiote_babl_runner::backtest::derive_burndown_task_id(&rule);
            drop(self.tasks.insert(id, ("a task".to_owned(), "another".to_owned())));
        }
        let meanwhile = match rng.next_usize_below(8) {
            0 => Meanwhile::ProposeAgain(rule.clone()),
            1 if identity.rule_file.is_some() => Meanwhile::SaveRuleFile,
            _ => Meanwhile::Nothing,
        };
        let answers = [Answer::draw(rng, true), Answer::draw(rng, false)];
        let mut workshop = Workshop {
            rng,
            report,
            clock: Arc::clone(&self.clock),
            places: &self.places,
            identity: &identity,
            answers,
            meanwhile,
            proposed: None,
            branches: self.branches.clone(),
            tasks: self.tasks.clone(),
            worktrees: BTreeMap::new(),
            added: 0,
            detected: 0,
            took_ms: [0; 2],
            autofixes: 0,
            changed: Vec::new(),
            is_committed: false,
            failed: false,
            is_unclean: false,
            broken: None,
        };
        let told = execute_babl_f_backtest_with_ports(
            &options,
            &mut workshop,
            self.clock.as_ref(),
            &self.ids,
        );
        if let Some(rule) = workshop.broken {
            return Err(fail(rule));
        }
        let is_overtaken =
            workshop.proposed.is_some() && options.burndown_mode != BurndownMode::Disabled;
        let has_result = allowed.is_allowed && !workshop.failed && !is_overtaken;
        check(told.is_ok() == has_result, "backtest_result")?;
        check(workshop.is_unclean || workshop.worktrees.is_empty(), "backtest_worktree_left")?;
        let left = fs::read_dir(&self.places.scratch).into_iter().flatten().flatten();
        check(left.count() == 0, "backtest_directory_left")?;
        let is_untouched = workshop.added == 0 && workshop.autofixes == 0;
        check(allowed.is_allowed || is_untouched, "backtest_work_without_leave")?;
        check(!is_overtaken || workshop.autofixes == 0, "backtest_fix_without_leave")?;

        if let Some(id) = workshop.proposed {
            self.lines.push(Line::Proposal { rule: rule.clone(), id });
        }
        let (branches, tasks) = (workshop.branches.clone(), workshop.tasks.clone());
        workshop.report.refused += usize::from(!allowed.is_allowed);
        workshop.report.overtaken += usize::from(is_overtaken && !workshop.failed);
        if let Ok(told) = &told {
            check_told(told, &options, &rule, &allowed, &workshop)?;
            count(workshop.report, told, &allowed);
            self.check_burndown(told, &options, &workshop)?;
            self.lines.push(Line::Backtest { rule, identity: identity.clone() });
        } else {
            check(branches == self.branches, "backtest_branch_without_a_result")?;
            check(tasks == self.tasks, "backtest_task_without_a_result")?;
        }
        (self.branches, self.tasks) = (branches, tasks);
        // A draft is looked at and removed at some time.
        let _ = self.branches.remove("draft/one");
        self.check_log(&before, told.as_ref().ok())
    }

    /// The branches and tasks that a run with a result made.
    fn check_burndown(
        &self,
        told: &BablFBacktestOutput,
        options: &BablFBacktestOptions,
        workshop: &Workshop<'_>,
    ) -> Result<(), SimError> {
        let burndown = &told.burndown;
        let mut branches = self.branches.clone();
        let named = burndown.draft_branch.as_deref();
        match options.burndown_mode {
            BurndownMode::DraftBranch => {
                let asked = options.draft_branch.as_ref().map(DraftBranchName::as_str);
                let expected = asked.filter(|_| !workshop.changed.is_empty());
                check(named == expected, "backtest_told_branch")?;
                branches.extend(expected.map(str::to_owned));
                check(burndown.changed_files == workshop.changed, "backtest_told_files")?;
            }
            BurndownMode::Disabled | BurndownMode::QueuePlanTask => {
                check(named.is_none() && workshop.autofixes == 0, "backtest_told_branch")?;
            }
        }
        check(workshop.branches == branches, "backtest_branches")?;
        let mut tasks = workshop.tasks.clone();
        let queued = burndown.queued_task_id.as_deref();
        let is_queue = options.burndown_mode == BurndownMode::QueuePlanTask;
        check(queued.is_some() == is_queue, "backtest_told_task")?;
        if let Some(id) = queued {
            let task = tasks.get(id).ok_or_else(|| fail("backtest_told_task"))?;
            check(task.1.contains(options.candidate.as_str()), "backtest_task_of_another")?;
            if !self.tasks.contains_key(id) {
                drop(tasks.remove(id));
            }
        }
        check(tasks == self.tasks, "backtest_tasks")
    }

    /// The log has all that it had, what someone else added, and the signal of a result.
    fn check_log(&self, before: &[u8], told: Option<&BablFBacktestOutput>) -> Result<(), SimError> {
        let bytes = self.whole_lines();
        check(bytes.starts_with(before), "backtest_log_changed")?;
        if !self.places.log.exists() {
            return check(self.lines.is_empty(), "backtest_log_missing");
        }
        let log = FileSignalLogStore::load_readonly(&self.places.log)
            .map_err(|_| fail("backtest_log_not_readable"))?;
        check(log.len() == self.lines.len(), "backtest_log_signals")?;
        let Some(told) = told else { return Ok(()) };
        let last = log.accepted().last().ok_or_else(|| fail("backtest_log_signals"))?;
        let is_same = last.id() == told.event_id && *last.payload() == told.event;
        check(is_same, "backtest_signal_of_another")
    }
}

/// Compare what a run told with what the detector told.
fn check_told(
    told: &BablFBacktestOutput,
    options: &BablFBacktestOptions,
    rule: &RuleId,
    allowed: &Allowed,
    workshop: &Workshop<'_>,
) -> Result<(), SimError> {
    let [pre, post] = workshop.answers.map(|answer| answer.count(options.detector_kind));
    let verdict = match (pre, post) {
        (0, _) => BacktestVerdict::MissedPreFix,
        (_, 0) => BacktestVerdict::CleanCatch,
        _ => BacktestVerdict::PostFixFalsePositive,
    };
    check(told.verdict == verdict, "backtest_verdict")?;
    let is_counted = (told.pre_fix_caught, told.post_fix_false_positives) == (pre > 0, post);
    check(is_counted, "backtest_counts")?;
    check(told.pre_fix_witness.is_some() == (pre > 0), "backtest_witness")?;
    let took = [told.footprint.pre_fix_runtime_ms, told.footprint.post_fix_runtime_ms]
        .map(|ms| u64::from(ms.as_u32()));
    check(took == workshop.took_ms, "backtest_times")?;
    let size =
        workshop.identity.rule_file.as_ref().map_or(options.candidate.as_str().len(), Vec::len);
    check(u32::try_from(size) == Ok(told.footprint.spec_bytes.as_u32()), "backtest_rule_size")?;
    check(told.cleaned_worktrees == workshop.added, "backtest_told_worktrees")?;
    check(told.burndown.candidate_check == allowed.check, "backtest_candidate_check")?;
    let is_witness = match told.event.body() {
        SignalBody::Observation(seen) => {
            seen.witness
                == Some(ReproWitness::HistoricalBacktest {
                    fix_commit: options.fix_commit.clone(),
                    pre_fix_caught: pre > 0,
                    post_fix_false_positives: post,
                    detector_rule: rule.clone(),
                })
        }
        SignalBody::Proposal(_) | SignalBody::PreferenceTension(_) | SignalBody::HumanRuling(_) => {
            false
        }
    };
    check(is_witness && told.rule_id == *rule, "backtest_signal")
}

fn count(report: &mut BacktestLoopReport, told: &BablFBacktestOutput, allowed: &Allowed) {
    match told.verdict {
        BacktestVerdict::CleanCatch => report.clean_catches += 1,
        BacktestVerdict::MissedPreFix => report.missed += 1,
        BacktestVerdict::PostFixFalsePositive => report.false_positives += 1,
    }
    let is_draft = told.burndown.mode == BurndownMode::DraftBranch;
    let has_branch = told.burndown.draft_branch.is_some();
    report.drafted += usize::from(has_branch);
    report.unchanged += usize::from(is_draft && !has_branch);
    let is_unverified = allowed.check == Some(RatifiedCandidateCheck::UnverifiedExplicitRuleId);
    report.unverified += usize::from(is_unverified);
}

/// Backtest, propose and rule in one repository.
pub(crate) fn run_backtest_loop_chaos(seed: u64) -> Result<BacktestLoopReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x6b1d_52e7);
    let mut report = BacktestLoopReport::default();
    let mut shop = Shop::new()?;
    // The disk is not part of this track, and a sync takes long.
    with_sync(Rc::new(|_| Ok(())), || {
        for _ in 0..STEPS {
            if rng.chance_percent(40) {
                shop.decide(&mut rng)?;
            } else {
                shop.backtest(&mut rng, &mut report)?;
            }
        }
        Ok(())
    })?;
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-47`).
#[test]
fn a_backtest_changes_something_only_for_a_result_and_an_accepted_rule() {
    let mut total = [0_usize; 15];
    for seed in 1..=150 {
        let ran = run_backtest_loop_chaos(seed);
        assert!(ran.is_ok(), "backtest loop seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        for (sum, count) in total.iter_mut().zip([
            ran.clean_catches,
            ran.missed,
            ran.false_positives,
            ran.broken_detectors,
            ran.faults,
            ran.refused,
            ran.overtaken,
            ran.saved_again,
            ran.queued,
            ran.queued_before,
            ran.drafted,
            ran.unchanged,
            ran.taken_branches,
            ran.unverified,
            ran.torn,
        ]) {
            *sum += count;
        }
    }
    assert!(total.iter().all(|count| *count > 0), "{total:?}");
}
