//! `sym babl-f backtest` with tools that end as the real ones do.
//!
//! The unit tests answer each command from a list, whatever its arguments are. Here the arguments
//! count: a wrong option, a missing file or a directory that is not there gives an error.

use core::num::NonZeroU32;
use core::sync::atomic::AtomicBool;
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ExitCode, ProcessError, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessRunner,
};
use symbiote_babl::{
    AffectedCrates, AutofixToolKind, BacktestVerdict, BurndownMode, CandidateDetectorKind,
    CandidateSpec, CausalParents, ClaimStatus, FormatVersion, GitOid, HumanRulingPayload,
    HumanVerdict, LinkedTags, PreventionLayer, ProposalPayload, RationaleText, RuleId, SignalBody,
    SignalEvent, SignalEventParams, SignalLog, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_babl_runner::babl_f::{
    BablFDecideOptions, BablFProposeOptions, BablFRecordMode, decode_babl_f_signal_log_str,
    execute_babl_f_decide, execute_babl_f_propose,
};
use symbiote_babl_runner::backtest::{
    BACKTEST_RULE_STAGE_PREFIX, BablFBacktestOptions, DEFAULT_BACKTEST_TIMEOUT_SECS,
    DraftBranchName, derive_burndown_task_id, derive_default_rule_id_with_prefix,
    execute_babl_f_backtest_with_ports,
};
use symbiote_babl_runner::error::RunnerError;
use symbiote_babl_runner::review::SignalLogPath;
use symbiote_babl_runner::types::{OutputFormat, PlanPath};
use symbiote_babl_runner::watch::{WatchRepoPath, WatchScratchDir};
use symbiote_event_log::EventId;
use symbiote_runtime::{ManualClock, ManualTempIdPort, encode_babl_signal_record};

const FIX_OID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const PARENT_OID: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

static DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_dir(label: &str) -> PathBuf {
    let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("sym-bt-tools-{label}-{}-{seq}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    drop(fs::create_dir_all(&dir));
    dir
}

fn write_ratified_log(path: &Path, rule_name: &str) -> Result<(), String> {
    let oid = GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?;
    let rule_id = RuleId::try_new(rule_name.to_owned()).map_err(|e| e.to_string())?;
    let prop_id = EventId::try_new(13, 1).map_err(|e| format!("{e:?}"))?;
    let ruling_id = EventId::try_new(14, 1).map_err(|e| format!("{e:?}"))?;

    let prop_payload = ProposalPayload::try_new(
        rule_id,
        PreventionLayer::DeterministicTool,
        None,
        SignalSummary::try_new("ban unwrap".to_owned()).map_err(|e| e.to_string())?,
        RationaleText::try_new("prevent panics".to_owned()).map_err(|e| e.to_string())?,
        None,
    )
    .map_err(|e| e.to_string())?;
    let prop_ev = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::StaticVerify,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Proposed,
        commit_oid: oid.clone(),
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Proposal(prop_payload),
    })
    .map_err(|e| e.to_string())?;
    let ruling_ev = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::HumanRuling,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Accepted,
        commit_oid: oid,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::try_new(vec![prop_id]).map_err(|e| e.to_string())?,
        body: SignalBody::HumanRuling(HumanRulingPayload {
            target_event: prop_id,
            verdict: HumanVerdict::Accepted,
            rationale: RationaleText::try_new("ratified".to_owned()).map_err(|e| e.to_string())?,
            trade_off: None,
            rule_transitions: None,
        }),
    })
    .map_err(|e| e.to_string())?;

    let mut log = SignalLog::with_defaults();
    let acc_p = log.admit(prop_id, prop_ev).map_err(|e| format!("{e:?}"))?;
    let acc_r = log.admit(ruling_id, ruling_ev).map_err(|e| format!("{e:?}"))?;
    let content =
        format!("{}\n{}\n", encode_babl_signal_record(&acc_p), encode_babl_signal_record(&acc_r));
    fs::write(path, content).map_err(|e| e.to_string())
}

fn base_opts(dir: &Path) -> Result<BablFBacktestOptions, String> {
    Ok(BablFBacktestOptions {
        fix_commit: GitOid::try_new(FIX_OID).map_err(|e| e.to_string())?,
        candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned())
            .map_err(|e| e.to_string())?,
        detector_kind: CandidateDetectorKind::ClippyConfig,
        rule_id: None,
        repo_path: WatchRepoPath::try_new(dir.to_string_lossy().into_owned())
            .map_err(|e| e.to_string())?,
        scratch_dir: Some(
            WatchScratchDir::try_new(dir.join("scratch").to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        ),
        signal_log: Some(
            SignalLogPath::try_new(dir.join("signals.jsonl").to_string_lossy().into_owned())
                .map_err(|e| e.to_string())?,
        ),
        timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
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

const RULE: &str = "\
id: unwrap
language: rust
severity: error
rule:
  pattern: $X.unwrap()
";

const RULE_WITH_FIX: &str = "\
id: unwrap
language: rust
severity: error
rule:
  pattern: $X.unwrap()
fix: $X.unwrap_or_default()
";

/// A repository, and tools that end as the real ones do.
///
/// `git` keeps the branches and worktrees. `ast-grep` is version 0.45.3: `run` has no `--error` and
/// ends with 0 when it finds something, and `scan` ends with 1 for an error and with 6 if it can't
/// read its rule. `dag-chart` knows `--file <plan> add … <id>`. The parent has one call of `unwrap`,
/// and the fix has none. A command that is not known here gives an error.
struct Workshop {
    repo: PathBuf,
    /// The path, the commit and the branch of each worktree.
    worktrees: Vec<(PathBuf, String, Option<String>)>,
    branches: Vec<String>,
    tasks: Vec<String>,
    /// Stored `dag-chart` tasks keyed by `(plan_file, id, title, description)`.
    plan_tasks: Vec<(String, String, String, String)>,
    /// Whether an autofix changed something.
    has_changes: bool,
    /// Recorded autofix command specifications executed inside worktrees.
    autofix_specs: Vec<CommandSpec>,
    /// Recorded detector command specifications executed inside worktrees.
    detector_specs: Vec<CommandSpec>,
    /// Optional files seeded into created detached worktrees keyed by `(commit, rel_path, content)`.
    commit_files: Vec<(String, String, String)>,
    /// How the detector or the autofix ends in place of its real end, for the next runs.
    ends: VecDeque<ProcessExit>,
}

impl Workshop {
    const fn new(repo: PathBuf) -> Self {
        Self {
            repo,
            worktrees: Vec::new(),
            branches: Vec::new(),
            tasks: Vec::new(),
            plan_tasks: Vec::new(),
            has_changes: false,
            autofix_specs: Vec::new(),
            detector_specs: Vec::new(),
            commit_files: Vec::new(),
            ends: VecDeque::new(),
        }
    }

    fn end(code: u8, text: &str) -> ProcessOutput {
        let (out, err) = if code == 0 { (text, "") } else { ("", text) };
        ProcessOutput::new(ProcessExit::Exited(ExitCode::new(code)), out, err)
    }

    fn git(&mut self, words: &[&str]) -> ProcessOutput {
        match *words {
            ["rev-parse", ..] => Self::end(0, PARENT_OID),
            ["show-ref", "--verify", "--quiet", ref_name] => {
                let branch = ref_name.strip_prefix("refs/heads/").unwrap_or(ref_name);
                let exists = self.branches.iter().any(|known| known == branch);
                Self::end(u8::from(!exists), "")
            }
            ["worktree", "add", "--detach", path, commit] => self.add(path, commit, None),
            ["worktree", "add", "-b", branch, path, commit] => {
                let made = self.branch(branch);
                if made.exit.is_success() { self.add(path, commit, Some(branch)) } else { made }
            }
            ["worktree", "remove", "--force", "--force", path] => {
                let path = self.repo.join(path);
                self.worktrees.retain(|(known, ..)| *known != path);
                drop(fs::remove_dir_all(path));
                Self::end(0, "")
            }
            ["worktree", "prune"] | ["add", ..] => Self::end(0, ""),
            ["status", "--porcelain", "-z", "--untracked-files=all"] => {
                Self::end(0, if self.has_changes { " M src/lib.rs\0" } else { "" })
            }
            ["commit", ..] => {
                let had_changes = core::mem::take(&mut self.has_changes);
                Self::end(u8::from(!had_changes), "")
            }
            ["branch", "-D" | "-d", branch] => {
                let is_used = |known: &(_, _, Option<String>)| known.2.as_deref() == Some(branch);
                if self.worktrees.iter().any(is_used) {
                    return Self::end(1, "error: cannot delete a branch of a worktree");
                }
                self.delete(branch)
            }
            ["update-ref", "-d", name, ..] => {
                self.delete(name.strip_prefix("refs/heads/").unwrap_or(name))
            }
            ["branch", branch, _] => self.branch(branch),
            _ => Self::end(129, "error: this command is not known here"),
        }
    }

    fn branch(&mut self, name: &str) -> ProcessOutput {
        if self.branches.iter().any(|known| known == name) {
            return Self::end(255, "fatal: a branch with that name already exists");
        }
        self.branches.push(name.to_owned());
        Self::end(0, "")
    }

    fn delete(&mut self, branch: &str) -> ProcessOutput {
        self.branches.retain(|known| known != branch);
        Self::end(0, "")
    }

    /// As `git -C <repo>` does, take a relative path from the repository.
    fn add(&mut self, path: &str, commit: &str, branch: Option<&str>) -> ProcessOutput {
        let path = self.repo.join(path);
        drop(fs::create_dir_all(&path));
        for (file_commit, rel_path, content) in &self.commit_files {
            if file_commit == commit {
                let target = path.join(rel_path);
                if let Some(parent) = target.parent() {
                    drop(fs::create_dir_all(parent));
                }
                drop(fs::write(target, content));
            }
        }
        self.worktrees.push((path, commit.to_owned(), branch.map(str::to_owned)));
        Self::end(0, "")
    }

    fn ast_grep(words: &[&str], dir: &Path, commit: &str) -> ProcessOutput {
        let after = |name: &str| {
            let at = words.iter().position(|word| *word == name)?;
            words.get(at + 1).copied()
        };
        let is_scan = match words.first() {
            Some(&"scan") => true,
            Some(&"run") if !words.contains(&"--error") => false,
            _ => return Self::end(2, "error: unexpected argument"),
        };
        let looked_for = if !is_scan {
            after("--pattern").map(str::to_owned)
        } else if let Some(rule) = after("--rule") {
            let Ok(rule) = fs::read_to_string(dir.join(rule)) else {
                return Self::end(6, "Error: Cannot read rule");
            };
            Some(rule)
        } else {
            after("--inline-rules").map(str::to_owned)
        };
        let Some(looked_for) = looked_for else {
            return Self::end(2, "error: a pattern or a rule is missing");
        };
        // Neither revision has Python files. A normal scan succeeds silently.
        if looked_for.contains("language: Python") {
            let summary = if words.contains(&"--inspect=summary") {
                "sg: summary|file: scannedFileCount=0,skippedFileCount=0\n"
            } else {
                ""
            };
            return ProcessOutput::new(ProcessExit::SUCCESS, "", summary);
        }
        let finds = looked_for.contains("$X.unwrap()") && commit == PARENT_OID;
        Self::end(u8::from(finds == is_scan), "Error: 1 error(s) found in code.")
    }

    fn dag_chart(&mut self, words: &[&str]) -> ProcessOutput {
        match words {
            ["--file", plan, "show", id] => {
                if let Some((_, task_id, title, description)) = self
                    .plan_tasks
                    .iter()
                    .find(|(stored_plan, stored_id, ..)| stored_plan == plan && stored_id == id)
                {
                    let payload = serde_json::json!({
                        "id": task_id,
                        "title": title,
                        "description": description,
                        "status": "pending",
                    });
                    Self::end(0, &payload.to_string())
                } else {
                    Self::end(1, &format!("Error: unknown task: {id}"))
                }
            }
            ["--file", plan, "add", rest @ ..] => {
                let mut rest = rest.iter();
                let mut ids = Vec::new();
                let mut title = None;
                let mut description = None;
                while let Some(word) = rest.next() {
                    match *word {
                        "--title" => {
                            title = rest.next().copied();
                        }
                        "--description" => {
                            description = rest.next().copied();
                        }
                        word if word.starts_with('-') => {
                            return Self::end(2, "error: unexpected argument");
                        }
                        id => ids.push(id.to_owned()),
                    }
                }
                let [id] = ids.as_slice() else {
                    return Self::end(2, "error: expected one task id");
                };
                if self
                    .plan_tasks
                    .iter()
                    .any(|(stored_plan, stored_id, ..)| stored_plan == plan && stored_id == id)
                {
                    return Self::end(1, &format!("Error: task already exists: {id}"));
                }
                self.plan_tasks.push((
                    (*plan).to_owned(),
                    id.clone(),
                    title.unwrap_or_default().to_owned(),
                    description.unwrap_or_default().to_owned(),
                ));
                self.tasks.push(id.clone());
                Self::end(0, "")
            }
            _ => Self::end(2, "error: unrecognized subcommand"),
        }
    }
}

impl ProcessRunner for Workshop {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let words: Vec<&str> =
            spec.args.as_slice().iter().map(symbiote_adapter_cli::CommandArg::as_str).collect();
        Ok(match (spec.program.as_str(), words.as_slice()) {
            ("git", ["-C", _, rest @ ..]) => self.git(rest),
            ("dag-chart", words) => self.dag_chart(words),
            _ => Self::end(127, "error: this program is not known here"),
        })
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        _: &ChildEnvPolicy,
        _: Option<CliTimeoutSecs>,
        _: Option<u64>,
        _: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        let dir = spec.working_dir.as_ref().map(|dir| PathBuf::from(dir.as_str()));
        let dir = dir.unwrap_or_default();
        // It starts only in a worktree that git made.
        let place = |path: &Path| fs::canonicalize(path).ok();
        let found = self.worktrees.iter().find(|(path, ..)| place(path) == place(&dir));
        let Some((_, commit, _)) = found.filter(|_| dir.is_dir()) else {
            return Err(ProcessFailure::Terminal(ProcessError::NoScriptedResponse));
        };
        let words: Vec<&str> =
            spec.args.as_slice().iter().map(symbiote_adapter_cli::CommandArg::as_str).collect();
        let is_autofix = words.iter().any(|word| ["--fix", "--update-all"].contains(word));
        if is_autofix {
            self.autofix_specs.push(spec.clone());
        } else {
            self.detector_specs.push(spec.clone());
        }
        if let Some(exit) = self.ends.pop_front() {
            return Ok(Some(ProcessOutput::new(exit, "", "error: made to fail")));
        }
        let told = match (spec.program.as_str(), words.as_slice()) {
            ("ast-grep", _) if !is_autofix => Self::ast_grep(&words, &dir, commit),
            ("ast-grep", ["scan", "--rule", rule, "--update-all", "."]) => {
                if fs::read_to_string(dir.join(rule)).is_ok() {
                    Self::end(0, "Applied 1 changes\n")
                } else {
                    Self::end(6, "Error: Cannot read rule")
                }
            }
            ("ast-grep", _) => Self::end(2, "error: unexpected autofix argument"),
            ("cargo", ["test", ..]) if !is_autofix => Self::end(
                0,
                "running 1 test\ntest some_test ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
            ),
            ("cargo", ["xtask", "verify", "--check", name]) if !is_autofix => {
                Self::end(0, &format!("verify: passed {name}\n"))
            }
            ("cargo", ["xtask", "verify"]) if !is_autofix => Self::end(0, "verify: passed\n"),
            _ => Self::end(0, ""),
        };
        self.has_changes |= is_autofix;
        Ok(Some(told))
    }
}

/// Backtest `candidate` with `ast-grep`, with a log in which the rule `rule:unwrap` is accepted.
fn workshop_opts(dir: &Path, candidate: &str) -> Result<BablFBacktestOptions, String> {
    write_ratified_log(&dir.join("signals.jsonl"), "rule:unwrap")?;
    let mut opts = base_opts(dir)?;
    opts.rule_id = Some(RuleId::try_new("rule:unwrap".to_owned()).map_err(|e| e.to_string())?);
    opts.candidate = CandidateSpec::try_new(candidate.to_owned()).map_err(|e| e.to_string())?;
    opts.detector_kind = CandidateDetectorKind::AstGrepRule;
    Ok(opts)
}

/// `@BABL-21`: A detector that is killed by a signal or exits with a tool error
/// fails closed without producing a backtest verdict or writing to the signal log.
#[test]
fn detector_that_does_not_run_gives_no_result() {
    let dir = fresh_dir("no-run");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    fs::write(dir.join("rule.yml"), RULE).expect("a rule");
    let opts = workshop_opts(&dir, "rule.yml").expect("options");
    let log = fs::read(dir.join("signals.jsonl")).expect("a log");
    let (fine, finding) = (ProcessExit::SUCCESS, ProcessExit::Exited(ExitCode::new(1)));
    let mut refused = Vec::new();
    // The machine kills the detector, or it has an error of its own: on the parent, or on the fix.
    for broken in [ProcessExit::Signaled, ProcessExit::Exited(ExitCode::new(6))] {
        for ends in [[broken, fine], [finding, broken]] {
            let mut tools = Workshop::new(dir.clone());
            tools.ends.extend(ends);
            let clock = ManualClock::new();
            let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids);
            let is_run = tools.ends.len() < ends.len();
            refused.push(is_run && told.is_err());
        }
    }
    let is_same = fs::read(dir.join("signals.jsonl")).is_ok_and(|now| now == log);
    drop(fs::remove_dir_all(&dir));
    assert!(
        refused == [true; 4] && is_same,
        "a detector did not run, and the backtest has a result: {refused:?}"
    );
}

/// `@BABL-21`: Cargo-backed detectors (`ClippyConfig`, `GeneratorImprovement`, and
/// `XtaskVerifyCheck`) also fail closed on compile errors, zero matching tests, or
/// unconfirmed verify checks without writing to the signal log.
#[test]
fn broken_cargo_detectors_give_no_result_and_preserve_signal_log() {
    let dir = fresh_dir("cargo-no-run");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    drop(workshop_opts(&dir, "rule.yml").expect("seed log"));
    let log_before = fs::read(dir.join("signals.jsonl")).expect("a log");
    let clock = ManualClock::new();

    // Clippy compile error (exit 101 with non-JSON error text) on pre-fix -> Err.
    let mut clippy_opts = base_opts(&dir).expect("clippy opts");
    clippy_opts.detector_kind = CandidateDetectorKind::ClippyConfig;
    let mut tools = Workshop::new(dir.clone());
    tools.ends.extend([ProcessExit::Exited(ExitCode::new(101)), ProcessExit::SUCCESS]);
    let res = execute_babl_f_backtest_with_ports(&clippy_opts, &mut tools, &clock, &ids);
    assert!(res.is_err(), "clippy compile error must fail closed: {res:?}");

    // GeneratorImprovement with 0 matching tests (exit 0 without test summary) -> Err.
    let mut test_opts = base_opts(&dir).expect("test opts");
    test_opts.detector_kind = CandidateDetectorKind::GeneratorImprovement;
    test_opts.candidate =
        CandidateSpec::try_new("missing_test".to_owned()).expect("candidate spec");
    let mut tools = Workshop::new(dir.clone());
    tools.ends.extend([ProcessExit::SUCCESS, ProcessExit::SUCCESS]);
    let res = execute_babl_f_backtest_with_ports(&test_opts, &mut tools, &clock, &ids);
    assert!(res.is_err(), "zero-test run must fail closed: {res:?}");

    // XtaskVerifyCheck with exit 101 (xtask failed to compile) -> Err.
    let mut verify_opts = base_opts(&dir).expect("verify opts");
    verify_opts.detector_kind = CandidateDetectorKind::XtaskVerifyCheck;
    verify_opts.candidate = CandidateSpec::try_new("glossary".to_owned()).expect("candidate spec");
    let mut tools = Workshop::new(dir.clone());
    tools.ends.extend([ProcessExit::Exited(ExitCode::new(101)), ProcessExit::SUCCESS]);
    let res = execute_babl_f_backtest_with_ports(&verify_opts, &mut tools, &clock, &ids);
    assert!(res.is_err(), "xtask compile error must fail closed: {res:?}");

    let log_after = fs::read(dir.join("signals.jsonl")).expect("a log");
    drop(fs::remove_dir_all(&dir));
    assert_eq!(log_before, log_after, "failed detectors must not write to the signal log");
}

/// `@BABL-21`: An inline `ast-grep` pattern candidate runs via `ast-grep scan --inline-rules`
/// so a pattern present only in the parent commit yields `BacktestVerdict::CleanCatch`.
#[test]
fn pattern_that_is_only_in_the_parent_is_a_clean_catch() {
    let dir = fresh_dir("pattern");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let opts = workshop_opts(&dir, "$X.unwrap()").expect("options");
    let mut tools = Workshop::new(dir.clone());
    let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
    drop(fs::remove_dir_all(&dir));
    let verdict = told.map(|told| told.verdict);
    assert_eq!(verdict, Ok(BacktestVerdict::CleanCatch), "the pattern is in the parent only");
}

/// `@BABL-21`: A brand-new `ast-grep` rule file absent from old commits is staged
/// into a run-unique scratch directory so both old commits evaluate it and cleanup
/// removes the staged copy on exit.
#[test]
fn new_rule_file_is_used_on_the_old_commits() {
    let dir = fresh_dir("new-rule");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    fs::write(dir.join("rule.yml"), RULE).expect("a rule");
    let opts = workshop_opts(&dir, "rule.yml").expect("options");
    let mut tools = Workshop::new(dir.clone());
    let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
    let scratch_leftovers: Vec<String> = fs::read_dir(dir.join("scratch"))
        .expect("scratch dir")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    drop(fs::remove_dir_all(&dir));
    let report = told.expect("the rule is only in the repository");
    assert_eq!(report.verdict, BacktestVerdict::CleanCatch);
    assert_eq!(
        u32::try_from(RULE.lines().count()).ok(),
        Some(report.footprint.spec_lines.as_u32())
    );
    assert_eq!(u32::try_from(RULE.len()).ok(), Some(report.footprint.spec_bytes.as_u32()));
    assert_eq!(tools.detector_specs.len(), 2);
    assert_eq!(
        tools.detector_specs[0].args.as_slice()[2],
        tools.detector_specs[1].args.as_slice()[2],
        "both old commits must execute the exact same staged rule file"
    );
    assert!(
        tools.detector_specs[0].args.as_slice()[2].contains(BACKTEST_RULE_STAGE_PREFIX),
        "detector must run against staged rule copy, got {:?}",
        tools.detector_specs[0].args.as_slice()
    );
    assert!(
        scratch_leftovers.is_empty(),
        "staged rule directory and target dir must be cleaned up: {scratch_leftovers:?}"
    );
}

/// `@BABL-21`: When an older commit already contains a stale version of the rule file
/// at the same relative path, the backtest evaluates the candidate rule file from
/// `--repo` (via its run-staged copy), never the old commit's version.
#[test]
fn updated_rule_file_overrides_older_commit_version() {
    let dir = fresh_dir("updated-rule");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    fs::write(dir.join("rule.yml"), RULE).expect("candidate rule");
    let stale_rule = "id: stale\nlanguage: rust\nseverity: error\nrule:\n  pattern: $X.never()\n";
    let opts = workshop_opts(&dir, "rule.yml").expect("options");
    let mut tools = Workshop::new(dir.clone());
    tools.commit_files.push((PARENT_OID.to_owned(), "rule.yml".to_owned(), stale_rule.to_owned()));
    tools.commit_files.push((FIX_OID.to_owned(), "rule.yml".to_owned(), stale_rule.to_owned()));
    let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
    drop(fs::remove_dir_all(&dir));
    let report = told.expect("new candidate rule file must override stale commit copy");
    assert_eq!(
        report.verdict,
        BacktestVerdict::CleanCatch,
        "stale rule in parent commit would miss $X.unwrap(); CleanCatch proves candidate rule ran"
    );
    assert_eq!(u32::try_from(RULE.len()).ok(), Some(report.footprint.spec_bytes.as_u32()));
}

/// `@BABL-21`: A missing rule file, broken symlink, or directory `.yml` path fails
/// closed with `RunnerError::InvalidConfig` before any worktree, branch, or signal log
/// write occurs.
#[test]
fn missing_or_non_file_rule_path_fails_before_creating_worktree() {
    let dir = fresh_dir("missing-rule");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    fs::create_dir_all(dir.join("dir_rule.yml")).expect("dir rule");
    #[cfg(unix)]
    std::os::unix::fs::symlink(dir.join("absent-target.yml"), dir.join("broken.yml"))
        .expect("broken symlink");

    let mut cases = vec!["missing.yml", "dir_rule.yml"];
    #[cfg(unix)]
    cases.push("broken.yml");

    for candidate in cases {
        let opts = workshop_opts(&dir, candidate).expect("options");
        let log_before = fs::read(dir.join("signals.jsonl")).expect("log");
        let mut tools = Workshop::new(dir.clone());
        let res = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
        let log_after = fs::read(dir.join("signals.jsonl")).expect("log");
        assert!(
            matches!(res, Err(RunnerError::InvalidConfig { field: "candidate", .. })),
            "invalid rule path `{candidate}` must fail closed with InvalidConfig: {res:?}"
        );
        assert!(tools.worktrees.is_empty(), "no worktree may be created for `{candidate}`");
        assert!(tools.detector_specs.is_empty(), "no detector may run for `{candidate}`");
        assert!(
            !dir.join("scratch").exists(),
            "scratch directory must not even be created for `{candidate}`"
        );
        assert_eq!(log_before, log_after, "signal log must remain untouched");
    }
    drop(fs::remove_dir_all(&dir));
}

/// `@BABL-21`: Two backtests sharing the same scratch directory stage into distinct
/// run-unique directories and remove their staged rule directories on both success and failure.
#[test]
fn concurrent_backtests_use_distinct_staged_rule_dirs_and_clean_up_on_failure() {
    let dir = fresh_dir("concurrent-stage");
    let ids_a = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(1).expect("nz"));
    let ids_b = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(2).expect("nz"));
    fs::write(dir.join("rule.yml"), RULE).expect("rule");
    let opts = workshop_opts(&dir, "rule.yml").expect("options");

    let mut tools_a = Workshop::new(dir.clone());
    let res_a =
        execute_babl_f_backtest_with_ports(&opts, &mut tools_a, &ManualClock::new(), &ids_a);
    assert!(res_a.is_ok(), "run A must succeed: {res_a:?}");

    let mut tools_b = Workshop::new(dir.clone());
    tools_b.ends.push_back(ProcessExit::Exited(ExitCode::new(6)));
    let res_b =
        execute_babl_f_backtest_with_ports(&opts, &mut tools_b, &ManualClock::new(), &ids_b);
    assert!(res_b.is_err(), "run B must fail closed on detector error");

    let staged_a = tools_a.detector_specs[0].args.as_slice()[2].clone();
    let staged_b = tools_b.detector_specs[0].args.as_slice()[2].clone();
    assert_ne!(staged_a, staged_b, "distinct owners must never collide on staged rule path");
    assert!(!Path::new(&staged_a).exists(), "run A staged rule must be cleaned up");
    assert!(!Path::new(&staged_b).exists(), "run B staged rule must be cleaned up on failure");
    drop(fs::remove_dir_all(&dir));
}

/// Bound to `spec/features/babl.feature` (`@BABL-22`).
#[test]
fn burn_down_task_is_queued_with_a_command_that_dag_chart_has() {
    let dir = fresh_dir("queue");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let mut opts = workshop_opts(&dir, "clippy::unwrap_used").expect("options");
    opts.detector_kind = CandidateDetectorKind::ClippyConfig;
    opts.burndown_mode = BurndownMode::QueuePlanTask;
    let mut tools = Workshop::new(dir.clone());
    let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
    let expected_plan = dir.join("plan.yaml").to_string_lossy().into_owned();
    let expected_task_id =
        derive_burndown_task_id(opts.rule_id.as_ref().expect("explicit ratified rule"));
    drop(fs::remove_dir_all(&dir));
    let is_queued = told.as_ref().is_ok_and(|out| {
        out.burndown.plan_file.as_deref() == Some(expected_plan.as_str())
            && out.burndown.queued_task_id.as_deref() == Some(expected_task_id.as_str())
    }) && tools.tasks == [expected_task_id]
        && tools.plan_tasks.iter().any(|(plan, ..)| plan == &expected_plan);
    assert!(is_queued, "dag-chart does not know the command: {told:?}");
}

/// Bound to `spec/features/babl.feature` (`@BABL-22`).
#[test]
fn second_backtest_of_same_rule_and_candidate_reuses_existing_burn_down_task() {
    let dir = fresh_dir("queue-idempotent");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let mut opts = workshop_opts(&dir, "clippy::unwrap_used").expect("options");
    opts.detector_kind = CandidateDetectorKind::ClippyConfig;
    opts.burndown_mode = BurndownMode::QueuePlanTask;
    let clock = ManualClock::new();
    let mut tools = Workshop::new(dir.clone());

    let first = execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids);
    assert!(first.is_ok(), "first queue failed: {first:?}");

    // Second backtest of the same rule & candidate on a different fix commit reuses the task.
    opts.fix_commit =
        GitOid::try_new("cccccccccccccccccccccccccccccccccccccccc").expect("valid fix oid");
    let expected_task_id =
        derive_burndown_task_id(opts.rule_id.as_ref().expect("explicit ratified rule"));
    let second = execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids);
    assert!(second.is_ok(), "idempotent re-run failed: {second:?}");
    assert_eq!(tools.tasks, [expected_task_id]);

    // Conflicting candidate sharing the same rule ID fails closed without appending an observation.
    let log_before_conflict = fs::read(dir.join("signals.jsonl")).expect("log");
    opts.candidate = CandidateSpec::try_new("clippy::expect_used".to_owned()).expect("candidate");
    let conflict = execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids);
    assert!(conflict.is_err(), "conflicting existing task must fail closed: {conflict:?}");
    let log_after_conflict = fs::read(dir.join("signals.jsonl")).expect("log");
    assert_eq!(log_before_conflict, log_after_conflict);

    drop(fs::remove_dir_all(&dir));
}

/// Bound to `spec/features/babl.feature` (`@BABL-22`).
#[test]
fn failed_burn_down_does_not_append_duplicate_observations_to_signal_log() {
    let dir = fresh_dir("failed-burndown-no-log");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let mut opts = workshop_opts(&dir, "clippy::unwrap_used").expect("options");
    opts.detector_kind = CandidateDetectorKind::ClippyConfig;
    opts.burndown_mode = BurndownMode::QueuePlanTask;
    let initial_log = fs::read(dir.join("signals.jsonl")).expect("initial log");
    let clock = ManualClock::new();

    // Seed a conflicting existing task at `<repo>/plan.yaml` so QueuePlanTask fails on every try.
    let expected_task_id =
        derive_burndown_task_id(opts.rule_id.as_ref().expect("explicit ratified rule"));
    let mut tools = Workshop::new(dir.clone());
    tools.plan_tasks.push((
        dir.join("plan.yaml").to_string_lossy().into_owned(),
        expected_task_id,
        "Unrelated task".to_owned(),
        "Belongs to a different rule".to_owned(),
    ));
    for _ in 0..2 {
        let res = execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids);
        assert!(res.is_err(), "failed burn-down must error: {res:?}");
    }
    assert_eq!(fs::read(dir.join("signals.jsonl")).expect("log"), initial_log);

    // Also confirm failed DraftBranch autofix does not append to the signal log.
    opts.burndown_mode = BurndownMode::DraftBranch;
    opts.draft_branch = DraftBranchName::try_new("draft/no-pollute".to_owned()).ok();
    let failed = ProcessExit::Exited(ExitCode::new(101));
    tools.ends.extend([ProcessExit::SUCCESS, ProcessExit::SUCCESS, failed]);
    let draft_res = execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids);
    assert!(draft_res.is_err(), "failed draft autofix must error: {draft_res:?}");
    assert_eq!(fs::read(dir.join("signals.jsonl")).expect("log"), initial_log);

    drop(fs::remove_dir_all(&dir));
}

/// `@BABL-22`: A failed draft-branch autofix leaves no branch behind so a later attempt
/// with the same branch name succeeds.
#[test]
fn draft_can_be_tried_again_after_a_failed_autofix() {
    let dir = fresh_dir("draft-again");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let mut opts = workshop_opts(&dir, "clippy::unwrap_used").expect("options");
    opts.detector_kind = CandidateDetectorKind::ClippyConfig;
    opts.burndown_mode = BurndownMode::DraftBranch;
    opts.draft_branch = DraftBranchName::try_new("draft/unwrap".to_owned()).ok();
    let mut tools = Workshop::new(dir.clone());
    // Both detectors run, and then the autofix fails.
    let failed = ProcessExit::Exited(ExitCode::new(101));
    tools.ends.extend([ProcessExit::SUCCESS, ProcessExit::SUCCESS, failed]);
    let clock = ManualClock::new();
    let first = execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids);
    let again = execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids);
    drop(fs::remove_dir_all(&dir));
    assert!(first.is_err(), "the autofix failed: {first:?}");
    assert!(again.is_ok(), "the branch of the failed draft is in the way: {again:?}");
    assert_eq!(tools.branches, ["draft/unwrap"]);
}

/// `@BABL-22`: A pre-existing draft branch is never deleted or moved and fails closed
/// before autofix runs.
#[test]
fn existing_draft_branch_is_never_deleted_or_moved() {
    let dir = fresh_dir("draft-existing");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let mut opts = workshop_opts(&dir, "clippy::unwrap_used").expect("options");
    opts.detector_kind = CandidateDetectorKind::ClippyConfig;
    opts.burndown_mode = BurndownMode::DraftBranch;
    opts.draft_branch = DraftBranchName::try_new("draft/existing".to_owned()).ok();
    let mut tools = Workshop::new(dir.clone());
    tools.branches.push("draft/existing".to_owned());
    let clock = ManualClock::new();
    let res = execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids);
    drop(fs::remove_dir_all(&dir));
    assert!(res.is_err(), "pre-existing draft branch must fail closed: {res:?}");
    assert_eq!(tools.branches, ["draft/existing"], "pre-existing branch must remain untouched");
    assert_eq!(tools.worktrees.len(), 0, "no scratch worktree may remain");
}

/// Bound to `spec/features/babl.feature` (`@BABL-21`).
#[test]
fn relative_scratch_directory_is_the_same_one_for_git_and_for_the_detector() {
    let dir = fresh_dir("relative");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let mut opts = workshop_opts(&dir, "clippy::unwrap_used").expect("options");
    opts.detector_kind = CandidateDetectorKind::ClippyConfig;
    // Below `target`, because the backtest makes it relative to the crate that is tested.
    let scratch = format!("target/backtest-relative-{}", std::process::id());
    opts.scratch_dir = WatchScratchDir::try_new(scratch.clone()).ok();
    let mut tools = Workshop::new(dir.clone());
    let log = fs::read(dir.join("signals.jsonl")).expect("a log");
    let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
    let is_written = fs::read(dir.join("signals.jsonl")).is_ok_and(|now| now != log);
    let leaves = dir.join("target").exists();
    drop(fs::remove_dir_all(&dir));
    drop(fs::remove_dir_all(&scratch));
    // The backtest may also refuse a relative path before it starts anything.
    let is_refused = matches!(told, Err(RunnerError::InvalidConfig { .. }));
    assert!(
        !leaves && (is_refused || told.is_ok() && is_written),
        "the detector starts in a directory that is not there: {told:?}"
    );
}

/// Regression for `T-BUG-BACKTEST-PATTERNS-SHARE-RULE-ID`: distinct patterns must derive distinct rule IDs.
#[test]
fn different_patterns_have_different_rules() {
    let kind = CandidateDetectorKind::AstGrepRule;
    let rule = |pattern: &str| {
        let candidate = CandidateSpec::try_new(pattern.to_owned()).ok()?;
        derive_default_rule_id_with_prefix("backtest", kind, &candidate).ok()
    };
    let (none, any) = (rule("$X.unwrap()"), rule("$X.unwrap($$$)"));
    assert!(none.is_some() && any.is_some());
    assert_eq!(none, rule("$X.unwrap()"));
    assert_ne!(none, any, "an accepted rule permits another pattern");
}

/// `@BABL-22`: Detectors without a fitting autofix (`GeneratorImprovement` and
/// `XtaskVerifyCheck`) are refused in `DraftBranch` mode before any worktree,
/// branch, or signal-log mutation occurs.
#[test]
fn draft_without_an_autofix_of_its_own_is_refused() {
    for kind in
        [CandidateDetectorKind::GeneratorImprovement, CandidateDetectorKind::XtaskVerifyCheck]
    {
        let dir = fresh_dir("no-autofix");
        let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        let mut opts = workshop_opts(&dir, "some_test").expect("options");
        opts.detector_kind = kind;
        opts.burndown_mode = BurndownMode::DraftBranch;
        opts.draft_branch = DraftBranchName::try_new("draft/unwrap".to_owned()).ok();
        let initial_log = fs::read(dir.join("signals.jsonl")).expect("initial log");
        let mut tools = Workshop::new(dir.clone());
        let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
        let final_log = fs::read(dir.join("signals.jsonl")).expect("final log");
        drop(fs::remove_dir_all(&dir));
        assert!(told.is_err(), "a draft for a test changes code with clippy: {told:?}");
        assert!(tools.branches.is_empty(), "a refused draft makes no branch");
        assert!(tools.worktrees.is_empty(), "a refused draft makes no worktree");
        assert!(tools.autofix_specs.is_empty(), "a refused draft runs no autofix");
        assert_eq!(final_log, initial_log, "a refused draft must not append to the signal log");
    }
}

/// `@BABL-22`: Explicit `--autofix-tool` overrides that do not fit the detector
/// kind fail closed before creating any worktree or branch.
#[test]
fn draft_with_mismatched_explicit_autofix_tool_is_refused() {
    let cases = [
        (CandidateDetectorKind::GeneratorImprovement, "some_test", AutofixToolKind::ClippyFix),
        (CandidateDetectorKind::GeneratorImprovement, "some_test", AutofixToolKind::AstGrepRewrite),
        (CandidateDetectorKind::XtaskVerifyCheck, "glossary", AutofixToolKind::ClippyFix),
        (CandidateDetectorKind::XtaskVerifyCheck, "glossary", AutofixToolKind::AstGrepRewrite),
        (
            CandidateDetectorKind::ClippyConfig,
            "clippy::unwrap_used",
            AutofixToolKind::AstGrepRewrite,
        ),
        (CandidateDetectorKind::AstGrepRule, "rule.yml", AutofixToolKind::ClippyFix),
    ];
    for (kind, candidate, tool) in cases {
        let dir = fresh_dir("mismatch-autofix");
        let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        fs::write(dir.join("rule.yml"), RULE_WITH_FIX).expect("rule with fix");
        let mut opts = workshop_opts(&dir, candidate).expect("options");
        opts.detector_kind = kind;
        opts.burndown_mode = BurndownMode::DraftBranch;
        opts.draft_branch = DraftBranchName::try_new("draft/mismatch".to_owned()).ok();
        opts.autofix_tool = Some(tool);
        let initial_log = fs::read(dir.join("signals.jsonl")).expect("initial log");
        let mut tools = Workshop::new(dir.clone());
        let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
        let final_log = fs::read(dir.join("signals.jsonl")).expect("final log");
        drop(fs::remove_dir_all(&dir));
        assert!(
            matches!(told, Err(RunnerError::InvalidConfig { field: "autofix_tool", .. })),
            "mismatched ({kind:?}, {tool:?}) must fail closed: {told:?}"
        );
        assert_eq!(tools.branches.len(), 0);
        assert_eq!(tools.worktrees.len(), 0);
        assert_eq!(tools.autofix_specs.len(), 0);
        assert_eq!(final_log, initial_log);
    }
}

/// `@BABL-22`: Inline `ast-grep` patterns and YAML rule files without a `fix`
/// rewrite are refused in `DraftBranch` mode before creating any worktree or branch.
#[test]
fn draft_for_ast_grep_without_fix_rewrite_is_refused_before_worktree() {
    for candidate in ["$X.unwrap()", "rule.yml"] {
        let dir = fresh_dir("ag-no-fix");
        let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
        fs::write(dir.join("rule.yml"), RULE).expect("rule without fix");
        let mut opts = workshop_opts(&dir, candidate).expect("options");
        opts.detector_kind = CandidateDetectorKind::AstGrepRule;
        opts.burndown_mode = BurndownMode::DraftBranch;
        opts.draft_branch = DraftBranchName::try_new("draft/no-fix".to_owned()).ok();
        let initial_log = fs::read(dir.join("signals.jsonl")).expect("initial log");
        let mut tools = Workshop::new(dir.clone());
        let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
        let final_log = fs::read(dir.join("signals.jsonl")).expect("final log");
        drop(fs::remove_dir_all(&dir));
        assert!(
            matches!(told, Err(RunnerError::InvalidConfig { field: "autofix_tool", .. })),
            "ast-grep candidate `{candidate}` without fix must fail closed: {told:?}"
        );
        assert_eq!(tools.branches.len(), 0);
        assert_eq!(tools.worktrees.len(), 0);
        assert_eq!(tools.autofix_specs.len(), 0);
        assert_eq!(final_log, initial_log);
    }
}

/// `@BABL-22`: `ClippyConfig` draft burn-down turns off other warnings (`-A warnings`)
/// and forces only the ratified lint (`--force-warn <lint>`).
#[test]
fn draft_clippy_fix_turns_off_other_warnings_and_forces_only_target_lint() {
    let dir = fresh_dir("scoped-clippy-fix");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let mut opts = workshop_opts(&dir, "clippy::needless_return").expect("options");
    opts.detector_kind = CandidateDetectorKind::ClippyConfig;
    opts.burndown_mode = BurndownMode::DraftBranch;
    opts.draft_branch = DraftBranchName::try_new("draft/needless-return".to_owned()).ok();
    let mut tools = Workshop::new(dir.clone());
    let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
    drop(fs::remove_dir_all(&dir));
    assert!(told.is_ok(), "scoped clippy draft must succeed: {told:?}");
    assert_eq!(tools.autofix_specs.len(), 1);
    let args: Vec<&str> = tools.autofix_specs[0]
        .args
        .as_slice()
        .iter()
        .map(symbiote_adapter_cli::CommandArg::as_str)
        .collect();
    assert_eq!(
        args,
        [
            "clippy",
            "--fix",
            "--allow-dirty",
            "--allow-staged",
            "--workspace",
            "--all-targets",
            "--",
            "-A",
            "warnings",
            "--force-warn",
            "clippy::needless_return",
        ]
    );
}

/// `@BABL-22`: An `AstGrepRule` YAML rule file with a `fix` rewrite (both relative
/// and absolute) executes `ast-grep scan --rule <staged-file> --update-all .` inside
/// the isolated draft worktree using the same run-staged copy and cleans it up on exit.
#[test]
fn draft_ast_grep_rule_with_fix_runs_scan_update_all() {
    let dir = fresh_dir("ag-with-fix");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let rule_path = dir.join("rule.yml");
    fs::write(&rule_path, RULE_WITH_FIX).expect("rule with fix");
    let abs_rule = rule_path.to_string_lossy().into_owned();
    for (candidate, branch) in
        [("rule.yml", "draft/ag-fix-rel"), (abs_rule.as_str(), "draft/ag-fix")]
    {
        let mut opts = workshop_opts(&dir, candidate).expect("options");
        opts.detector_kind = CandidateDetectorKind::AstGrepRule;
        opts.burndown_mode = BurndownMode::DraftBranch;
        opts.draft_branch = DraftBranchName::try_new(branch.to_owned()).ok();
        let mut tools = Workshop::new(dir.clone());
        let told = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
        let report = told.expect("ast-grep YAML rule with fix must succeed");
        assert_eq!(report.burndown.autofix_tool, Some(AutofixToolKind::AstGrepRewrite));
        assert_eq!(tools.detector_specs.len(), 2);
        assert_eq!(tools.autofix_specs.len(), 1);
        let detector_staged = tools.detector_specs[0].args.as_slice()[2].as_str();
        let args: Vec<&str> = tools.autofix_specs[0]
            .args
            .as_slice()
            .iter()
            .map(symbiote_adapter_cli::CommandArg::as_str)
            .collect();
        assert_eq!(args, ["scan", "--rule", detector_staged, "--update-all", "."]);
        assert!(detector_staged.contains(BACKTEST_RULE_STAGE_PREFIX));
        assert!(
            !Path::new(detector_staged).exists(),
            "staged rule copy must be removed after draft burn-down"
        );
    }
    drop(fs::remove_dir_all(&dir));
}

/// Backtest a pattern, propose what follows from the log, and accept every proposal. Then queue the
/// burn-down of the same pattern, with nothing but commands of `sym babl-f`.
fn burn_down_after_accepting_all(dir: &Path) -> Result<Result<(), RunnerError>, String> {
    let ids = ManualTempIdPort::new(dir.to_path_buf(), NonZeroU32::MIN);
    let clock = ManualClock::new();
    let mut tools = Workshop::new(dir.to_path_buf());
    let mut opts = base_opts(dir)?;
    opts.candidate = CandidateSpec::try_new("$X.unwrap()".to_owned()).map_err(|e| e.to_string())?;
    opts.detector_kind = CandidateDetectorKind::AstGrepRule;
    drop(
        execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids)
            .map_err(|e| e.to_string())?,
    );
    let propose = BablFProposeOptions {
        repo_path: opts.repo_path.clone(),
        signal_log: opts.signal_log.clone(),
        preferences: None,
        commit_oid: None,
        record_mode: BablFRecordMode::AppendToLog,
        format: OutputFormat::Json,
    };
    let proposed = execute_babl_f_propose(&propose, &mut tools).map_err(|e| e.to_string())?;
    if proposed.recorded_event_ids.is_empty() {
        return Err("nothing was proposed".to_owned());
    }
    for target_event in proposed.recorded_event_ids {
        let decide = BablFDecideOptions {
            repo_path: opts.repo_path.clone(),
            signal_log: opts.signal_log.clone(),
            target_event,
            verdict: HumanVerdict::Accepted,
            rationale: RationaleText::try_new("ban it".to_owned()).map_err(|e| e.to_string())?,
            preferences: None,
            commit_oid: None,
            supersedes_rule: None,
            trade_off: None,
            retirement_gate: None,
            format: OutputFormat::Json,
        };
        drop(execute_babl_f_decide(&decide, &mut tools).map_err(|e| e.to_string())?);
    }
    opts.burndown_mode = BurndownMode::QueuePlanTask;
    opts.plan_file = Some(PlanPath::try_new("plan.yaml".to_owned()).map_err(|e| e.to_string())?);
    Ok(execute_babl_f_backtest_with_ports(&opts, &mut tools, &clock, &ids).map(drop))
}

/// `@BABL-22`: Backtesting a candidate, proposing with `--record`, and accepting
/// the emitted proposals authorizes burning down that exact candidate without
/// manual signal-log edits.
#[test]
fn accepted_backtest_can_be_burned_down() {
    let dir = fresh_dir("accept-all");
    let burned = burn_down_after_accepting_all(&dir);
    drop(fs::remove_dir_all(&dir));
    let burned = burned.expect("each command before the burn-down works");
    assert!(
        burned.is_ok(),
        "a person accepted all, and the burn-down is still refused: {burned:?}"
    );
}

fn accept_event(
    opts: &BablFBacktestOptions,
    target_event: EventId,
    why: &str,
    tools: &mut Workshop,
) -> Result<(), String> {
    drop(
        execute_babl_f_decide(
            &BablFDecideOptions {
                repo_path: opts.repo_path.clone(),
                signal_log: opts.signal_log.clone(),
                target_event,
                verdict: HumanVerdict::Accepted,
                rationale: RationaleText::try_new(why.to_owned()).map_err(|e| e.to_string())?,
                preferences: None,
                commit_oid: None,
                supersedes_rule: None,
                trade_off: None,
                retirement_gate: None,
                format: OutputFormat::Json,
            },
            tools,
        )
        .map_err(|e| e.to_string())?,
    );
    Ok(())
}

/// `@BABL-22`: Two distinct candidates sharing the same failure class and tag each
/// receive their own proposal; accepting one authorizes burning down that candidate
/// without authorizing the other, and subsequent `propose --record` preserves the
/// accepted rule's status.
#[test]
fn two_candidates_get_separate_proposals_and_accepting_one_does_not_allow_the_other() {
    let dir = fresh_dir("two-candidates");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let clock = ManualClock::new();
    let mut tools = Workshop::new(dir.clone());

    let mut opts_a = base_opts(&dir).expect("opts_a");
    opts_a.detector_kind = CandidateDetectorKind::AstGrepRule;
    opts_a.candidate = CandidateSpec::try_new("$X.unwrap()".to_owned()).expect("cand a");
    let mut opts_b = opts_a.clone();
    opts_b.candidate = CandidateSpec::try_new("($X.unwrap())".to_owned()).expect("cand b");

    let bt_a =
        execute_babl_f_backtest_with_ports(&opts_a, &mut tools, &clock, &ids).expect("backtest A");
    let bt_b =
        execute_babl_f_backtest_with_ports(&opts_b, &mut tools, &clock, &ids).expect("backtest B");
    assert_eq!(
        (bt_a.verdict, bt_b.verdict),
        (BacktestVerdict::CleanCatch, BacktestVerdict::CleanCatch)
    );
    assert_ne!(bt_a.rule_id, bt_b.rule_id);

    let mut burndown_a = opts_a.clone();
    burndown_a.burndown_mode = BurndownMode::QueuePlanTask;
    burndown_a.plan_file = Some(PlanPath::try_new("plan.yaml".to_owned()).expect("plan"));
    let pre_msg = execute_babl_f_backtest_with_ports(&burndown_a, &mut tools, &clock, &ids)
        .expect_err("burn-down before propose must fail closed")
        .to_string();
    assert!(
        pre_msg.contains(bt_a.rule_id.as_str()) && pre_msg.contains("sym babl-f propose --record")
    );

    let propose_opts = BablFProposeOptions {
        repo_path: opts_a.repo_path.clone(),
        signal_log: opts_a.signal_log.clone(),
        preferences: None,
        commit_oid: None,
        record_mode: BablFRecordMode::AppendToLog,
        format: OutputFormat::Json,
    };
    let proposed = execute_babl_f_propose(&propose_opts, &mut tools).expect("propose");
    assert!(proposed.plan.proposals.iter().any(|p| p.proposal.rule_id() == &bt_a.rule_id));
    assert!(proposed.plan.proposals.iter().any(|p| p.proposal.rule_id() == &bt_b.rule_id));

    let (decoded, _) =
        decode_babl_f_signal_log_str(&fs::read_to_string(dir.join("signals.jsonl")).expect("log"))
            .expect("decode");
    let find_prop = |rule: &RuleId| {
        decoded.accepted().iter().find_map(|acc| match acc.payload().body() {
            SignalBody::Proposal(p) if p.rule_id() == rule => Some(acc.id()),
            _ => None,
        })
    };
    let (first_proposal, second_proposal) =
        (find_prop(&bt_a.rule_id).expect("prop A"), find_prop(&bt_b.rule_id).expect("prop B"));
    assert_ne!(first_proposal, second_proposal);

    accept_event(&opts_a, first_proposal, "accept A only", &mut tools).expect("accept A");
    assert!(execute_babl_f_backtest_with_ports(&burndown_a, &mut tools, &clock, &ids).is_ok());

    let mut burndown_b = opts_b.clone();
    burndown_b.burndown_mode = BurndownMode::QueuePlanTask;
    burndown_b.plan_file = Some(PlanPath::try_new("plan.yaml".to_owned()).expect("plan"));
    let msg_b = execute_babl_f_backtest_with_ports(&burndown_b, &mut tools, &clock, &ids)
        .expect_err("unaccepted candidate B must be refused")
        .to_string();
    assert!(
        msg_b.contains(&second_proposal.to_string())
            && msg_b.contains(bt_b.rule_id.as_str())
            && msg_b.contains("sym babl-f decide")
    );

    let re_proposed = execute_babl_f_propose(&propose_opts, &mut tools).expect("re-propose");
    assert_eq!(re_proposed.recorded_event_ids, Vec::<EventId>::new());
    assert!(execute_babl_f_backtest_with_ports(&burndown_a, &mut tools, &clock, &ids).is_ok());

    accept_event(&opts_b, second_proposal, "accept B", &mut tools).expect("accept B");
    assert!(execute_babl_f_backtest_with_ports(&burndown_b, &mut tools, &clock, &ids).is_ok());
    drop(fs::remove_dir_all(&dir));
}

/// `@BABL-22`: No backtest rule proposal is emitted when a candidate's latest
/// backtest missed the defect (`MissedPreFix`) or had post-fix false positives
/// (`PostFixFalsePositive`), including when a later non-clean backtest supersedes
/// an earlier `CleanCatch`.
#[test]
fn non_clean_latest_backtest_emits_no_rule_proposal() {
    let dir = fresh_dir("non-clean-no-proposal");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let clock = ManualClock::new();
    let mut tools = Workshop::new(dir.clone());

    // 1. Candidate that misses the pre-fix defect -> MissedPreFix
    let mut miss_opts = base_opts(&dir).expect("miss_opts");
    miss_opts.detector_kind = CandidateDetectorKind::AstGrepRule;
    miss_opts.candidate = CandidateSpec::try_new("$X.never_matches()".to_owned()).expect("miss");
    let miss_out = execute_babl_f_backtest_with_ports(&miss_opts, &mut tools, &clock, &ids)
        .expect("miss backtest");
    assert_eq!(miss_out.verdict, BacktestVerdict::MissedPreFix);

    // 2. Candidate with post-fix false positives -> PostFixFalsePositive
    let mut fp_opts = miss_opts.clone();
    fp_opts.candidate = CandidateSpec::try_new("$X.fp_pattern()".to_owned()).expect("fp");
    tools
        .ends
        .extend([ProcessExit::Exited(ExitCode::new(1)), ProcessExit::Exited(ExitCode::new(1))]);
    let fp_out = execute_babl_f_backtest_with_ports(&fp_opts, &mut tools, &clock, &ids)
        .expect("fp backtest");
    assert_eq!(fp_out.verdict, BacktestVerdict::PostFixFalsePositive);

    // 3. Candidate that first gets CleanCatch, then a later PostFixFalsePositive -> suppressed
    let mut regressed_opts = miss_opts.clone();
    regressed_opts.candidate = CandidateSpec::try_new("$X.unwrap()".to_owned()).expect("regressed");
    let clean_first = execute_babl_f_backtest_with_ports(&regressed_opts, &mut tools, &clock, &ids)
        .expect("clean first");
    assert_eq!(clean_first.verdict, BacktestVerdict::CleanCatch);
    tools
        .ends
        .extend([ProcessExit::Exited(ExitCode::new(1)), ProcessExit::Exited(ExitCode::new(1))]);
    let fp_later = execute_babl_f_backtest_with_ports(&regressed_opts, &mut tools, &clock, &ids)
        .expect("fp later");
    assert_eq!(fp_later.verdict, BacktestVerdict::PostFixFalsePositive);
    assert_eq!(clean_first.rule_id, fp_later.rule_id);

    let proposed = execute_babl_f_propose(
        &BablFProposeOptions {
            repo_path: miss_opts.repo_path.clone(),
            signal_log: miss_opts.signal_log.clone(),
            preferences: None,
            commit_oid: None,
            record_mode: BablFRecordMode::AppendToLog,
            format: OutputFormat::Json,
        },
        &mut tools,
    )
    .expect("propose");
    for rule_id in [&miss_out.rule_id, &fp_out.rule_id, &clean_first.rule_id] {
        assert!(
            !proposed.plan.proposals.iter().any(|p| p.proposal.rule_id() == rule_id),
            "non-clean candidate `{}` must not receive a backtest rule proposal",
            rule_id.as_str(),
        );
    }

    drop(fs::remove_dir_all(&dir));
}

/// Known flaw: `T-BUG-BACKTEST-ACCEPTS-UNKNOWN-LINT`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "backtest recorded a verdict for an unknown Clippy lint")]
fn rejects_unknown_clippy_lint_without_recording_a_verdict() {
    let dir = fresh_dir("unknown-lint");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let mut opts = base_opts(&dir).expect("valid backtest options");
    opts.candidate =
        CandidateSpec::try_new("clippy::unwarp_used".to_owned()).expect("valid candidate syntax");

    // Cargo exits successfully even though Clippy cannot run this check.
    let warning = r#"{"reason":"compiler-message","message":{"level":"warning","code":{"code":"E0602"},"message":"unknown lint: `clippy::unwarp_used`"}}"#;
    let mut tools = symbiote_adapter_cli::FakeProcessRunner::new();
    tools.push_stdout(PARENT_OID);
    for _ in 0..2 {
        tools.push_stdout("");
        tools.push_stdout(warning);
        tools.push_stdout("");
        tools.push_stdout("");
    }

    let result = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
    let recorded = fs::read_to_string(dir.join("signals.jsonl"))
        .is_ok_and(|log| log.contains("missed_pre_fix"));
    drop(fs::remove_dir_all(dir));
    assert!(!recorded, "backtest recorded a verdict for an unknown Clippy lint");
    assert!(result.is_err(), "unknown lint must fail closed");
}

/// Known flaw: `T-BUG-BACKTEST-ACCEPTS-SCAN-OF-NO-FILES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "backtest recorded a verdict after scanning zero files")]
fn rejects_ast_grep_rule_without_matching_source_files() {
    let dir = fresh_dir("zero-files");
    let ids = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
    let rule = "id: test\nlanguage: Python\nrule:\n  pattern: $X.unwrap_or_default()\n";
    fs::write(dir.join("rule.yml"), rule).expect("write Python rule");
    let opts = workshop_opts(&dir, "rule.yml").expect("valid backtest options");
    let log = dir.join("signals.jsonl");
    let before = fs::read(&log).expect("seeded log");
    let mut tools = Workshop::new(dir.clone());
    for commit in [PARENT_OID, FIX_OID] {
        tools.commit_files.push((commit.to_owned(), "lib.rs".to_owned(), "fn f() {}".to_owned()));
    }

    let result = execute_babl_f_backtest_with_ports(&opts, &mut tools, &ManualClock::new(), &ids);
    let after = fs::read(log).expect("read log after backtest");
    drop(fs::remove_dir_all(dir));
    assert!(before == after, "backtest recorded a verdict after scanning zero files");
    assert!(result.is_err(), "a scan without source files must fail closed");
}
