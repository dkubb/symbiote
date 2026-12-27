//! `sym watch`, `sym review` and `sym babl-f` on the one signal log that they share.
//!
//! Each seed runs a mix of these commands on one repository: watches that pass or fail, reviews
//! that add observations, proposals with and without recording, rulings on claims that may be
//! decided or not there, and reports. In some seeds each command names a log of its own place, in
//! others some name the default log and the rest find it through `git`. A kill can cut the last lines of a command at any byte, so that the next one starts from less. A small account
//! of the signals says what the log must have.
//!
//! Oracles:
//! - each command uses the same log, and the watch and `sym babl-f` can read what the others wrote;
//! - a command adds exactly its signals, with their content and the next number of its producer,
//!   and changes no earlier byte. One that is refused, or that only reads, writes nothing;
//! - a ruling is recorded or refused as the account says, and the claims and preference rules that
//!   a later command sees are those of the account;
//! - each undecided observation is in one cluster, and recorded proposals are not recorded again.
//!
//! A known flaw is left out until it is fixed: `sym watch` can't read what the others wrote
//! (`T-BUG-WATCH-REFUSES-RULING-IN-LOG`), so that it runs only before them. Commands also run
//! concurrently on the shared log (including pairs of rulings, proposals, reviews, and reads),
//! proving exclusive locking prevents duplicate producer numbers while read-only commands stay
//! non-blocking.

use core::fmt::Write as _;
use core::num::NonZeroU32;
use core::sync::atomic::AtomicBool;
#[cfg(unix)]
use core::time::Duration;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
#[cfg(unix)]
use std::io::Write as _;
#[cfg(unix)]
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::rc::Rc;
#[cfg(unix)]
use std::sync::mpsc;
use std::sync::{Arc, Barrier};
use std::thread;

use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ProcessError, ProcessExit, ProcessFailure,
    ProcessOutput, ProcessRunner,
};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion, GitOid, HumanVerdict,
    LinkedTags, MAX_CAUSAL_PARENTS, ObservationPayload, PreferenceStatus, RationaleText,
    ReproWitness, RuleId, SignalBody, SignalEvent, SignalEventParams, SignalLog, SignalSource,
    SignalSummary, WorkStratum,
};
use symbiote_babl_runner::babl_f::{
    BablFCommand, BablFDecideOptions, BablFOutput, BablFProposeOptions, BablFRecordMode,
    BablFReportOptions, decode_babl_f_signal_log_str, execute_babl_f_with_ports,
};
use symbiote_babl_runner::error::RunnerError;
use symbiote_babl_runner::review::{PreferencesPath, append_signals_jsonl};
use symbiote_babl_runner::types::{OutputFormat, PollIntervalMs, SeedCount};
use symbiote_babl_runner::watch::{
    GitRefName, SignalLogPath, WatchCycleLimit, WatchExplorationMode, WatchMaxPasses, WatchOptions,
    WatchPassBudgetSecs, WatchRepoPath, WatchScratchDir, execute_watch_with_ports,
};
use symbiote_event_log::EventId;
use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{ManualClock, ManualDrainWait, ManualTempIdPort};
use symbiote_sim::{SimError, SimRng};

use crate::preference_rulings::{may_become, status_after};
use crate::runner_contract::{Scratch, check, fail};

const STEPS: usize = 14;
const RULES: usize = 3;
/// The producers, as the specification of the log numbers them.
const WATCH: u16 = 7;
const REVIEW: u16 = 12;
const PROPOSAL: u16 = 13;
const PERSON: u16 = 14;
const DEFAULT_LOG: &str = ".git/symbiote/babl-f-signals.jsonl";
const WHY: &str = "because";
const CRATES: [&str; 3] = ["symbiote-kernel", "symbiote-petri", "xtask"];

/// Counters returned by [`run_shared_log_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SharedLogReport {
    watched: usize,
    /// Watches whose sweep had failures.
    failed: usize,
    reviewed: usize,
    proposed: usize,
    only_planned: usize,
    /// Proposals that were known already, so that nothing was recorded.
    repeated: usize,
    ruled: usize,
    refused: usize,
    /// Rulings that took a preference rule out of use.
    superseded: usize,
    reported: usize,
    killed: usize,
    /// Kills that left a part of a line.
    torn: usize,
    /// Concurrent multi-thread steps executed against the shared log.
    concurrent: usize,
    /// Concurrent writers refused cleanly with `RunnerError::SignalLogLocked`.
    contended: usize,
}

fn made<T, E>(result: Result<T, E>) -> Result<T, SimError> {
    result.map_err(|_err| fail("shared_log_fixture"))
}

fn oid(commit: usize) -> String {
    format!("{:040x}", commit + 0xabc)
}

fn rule(index: usize) -> Result<RuleId, SimError> {
    made(RuleId::try_new(format!("local:rule-{index}")))
}

/// What a signal is about.
#[derive(Debug, Clone)]
enum About {
    /// A command of the watch that passed.
    Passed,
    /// A seed that failed in a sweep of the watch.
    Failed(u64),
    Review(Box<SignalEvent>),
    Proposal(RuleId),
    /// A ruling on a claim, and the preference rule that it takes out of use.
    Ruling(EventId, HumanVerdict, Option<usize>),
}

/// One signal that the log must have.
#[derive(Debug, Clone)]
struct Signal {
    id: EventId,
    status: ClaimStatus,
    commit: String,
    about: About,
}

impl Signal {
    const fn is_observation(&self) -> bool {
        matches!(self.about, About::Passed | About::Failed(_) | About::Review(_))
    }

    fn is_in(&self, event: &SignalEvent) -> bool {
        let is_same = match (&self.about, event.body()) {
            (About::Passed, SignalBody::Observation(read)) => read.witness.is_none(),
            (About::Failed(at), SignalBody::Observation(read)) => {
                matches!(read.witness, Some(ReproWitness::DstSeed { seed, .. }) if seed == *at)
            }
            (About::Review(written), SignalBody::Observation(_)) => **written == *event,
            (About::Proposal(rule), SignalBody::Proposal(read)) => read.rule_id() == rule,
            (About::Ruling(target, verdict, _), SignalBody::HumanRuling(read)) => {
                read.target_event == *target
                    && read.verdict == *verdict
                    && read.rationale.as_str() == WHY
            }
            _ => false,
        };
        is_same && event.status() == self.status && event.commit_oid().as_str() == self.commit
    }
}

/// Answers `git`, and each command of the watch.
struct Repo {
    dir: PathBuf,
    commit: usize,
    is_relative: bool,
    /// The seeds that fail in the sweep, or none if the first command ends without a sweep.
    failed: Vec<u64>,
}

impl ProcessRunner for Repo {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let words: Vec<&str> = spec.args.as_slice().iter().map(String::as_str).collect();
        let out = match words[..] {
            ["-C", _, "rev-parse", "--git-common-dir"] if self.is_relative => ".git\n".to_owned(),
            ["-C", _, "rev-parse", "--git-common-dir"] => {
                format!("{}\n", self.dir.join(".git").display())
            }
            ["-C", _, "rev-parse", "--verify", _] => format!("{}\n", oid(self.commit)),
            ["-C", _, "worktree", "add", "--detach", path, _] => {
                fs::create_dir_all(path).map_err(|err| ProcessError::IoFailed(err.to_string()))?;
                String::new()
            }
            ["-C", _, "worktree", ..] => String::new(),
            _ => return Err(ProcessError::NoScriptedResponse),
        };
        Ok(ProcessOutput::new(ProcessExit::SUCCESS, out, String::new()))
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
        if !is_sweep || self.failed.is_empty() {
            let output = ProcessOutput::new(ProcessExit::SUCCESS, String::new(), String::new());
            return Ok(Some(output));
        }
        let mut out = String::new();
        for seed in &self.failed {
            let _ = writeln!(
                out,
                "DST-FAILURE track=t seed={seed} trials=1 repeats=true replay=\"r\" error=E"
            );
        }
        out.push_str(
            "dst: all 9 seed-window tracks finished start_seed=0 seeds=25 trials=1 (failed: t)\n",
        );
        Ok(Some(ProcessOutput::new(ProcessExit::Exited(1.into()), out, String::new())))
    }
}

/// One prepared operation that participates in a concurrent two-thread race.
enum RaceOp {
    Decide {
        target: EventId,
        verdict: HumanVerdict,
        old: Option<usize>,
        log_opt: Option<SignalLogPath>,
        repo: Repo,
    },
    ProposeRecord {
        log_opt: Option<SignalLogPath>,
        repo: Repo,
    },
    Review {
        events: Vec<SignalEvent>,
    },
    Report {
        log_opt: Option<SignalLogPath>,
        repo: Repo,
    },
    ProposeDry {
        log_opt: Option<SignalLogPath>,
        repo: Repo,
    },
}

/// Output captured from executing one [`RaceOp`] on a thread.
enum RaceOut {
    BablF(Box<BablFOutput>),
    Review,
}

type RacePair = (Result<RaceOut, RunnerError>, Result<RaceOut, RunnerError>);

impl RaceOp {
    const fn is_read_only(&self) -> bool {
        matches!(self, Self::Report { .. } | Self::ProposeDry { .. })
    }
}

fn claims_of(signals: &[Signal]) -> BTreeMap<EventId, ClaimStatus> {
    let mut claims = BTreeMap::new();
    for signal in signals {
        let _ = claims.insert(signal.id, signal.status);
        if let About::Ruling(target, ..) = &signal.about {
            let _ = claims.insert(*target, signal.status);
        }
    }
    claims
}

fn superseded_of(signals: &[Signal]) -> BTreeSet<usize> {
    signals
        .iter()
        .filter_map(|signal| match &signal.about {
            About::Ruling(.., rule) => *rule,
            About::Passed | About::Failed(_) | About::Review(_) | About::Proposal(_) => None,
        })
        .collect()
}

fn next_id_in(signals: &[Signal], producer: u16) -> Result<EventId, SimError> {
    let known = signals.iter().filter(|signal| *signal.id.producer() == producer).count();
    let next = u64::try_from(known + 1).unwrap_or(u64::MAX);
    made(EventId::try_new(producer, next))
}

fn expected_matches_disk(log: &SignalLog, signals: &[Signal]) -> bool {
    if log.accepted().len() != signals.len() {
        return false;
    }
    let claims = claims_of(signals);
    log.accepted()
        .iter()
        .zip(signals)
        .all(|(read, signal)| read.id() == signal.id && signal.is_in(read.payload()))
        && claims.iter().all(|(id, status)| log.effective_status(*id) == Some(*status))
}

fn try_apply_propose_race(
    before: &[Signal],
    expected_log: &Path,
    is_recorded: bool,
    out: &BablFOutput,
) -> Result<Option<Vec<Signal>>, SimError> {
    let BablFOutput::Propose(told) = out else {
        return Err(fail("shared_log_other_output"));
    };
    check(Path::new(told.signal_log.as_str()) == expected_log, "shared_log_other_place")?;
    let claims = claims_of(before);
    let open: BTreeSet<EventId> = before
        .iter()
        .filter(|signal| signal.is_observation() && !is_decided(&claims, signal.id))
        .map(|signal| signal.id)
        .collect();
    let count: usize = told
        .plan
        .proposals
        .iter()
        .map(|proposal| usize::from(proposal.evidence.recurrence_count))
        .sum();
    let named: BTreeSet<EventId> = told
        .plan
        .proposals
        .iter()
        .flat_map(|proposal| proposal.evidence.causal_parents.as_slice().iter().copied())
        .collect();
    let is_whole =
        if open.len() <= MAX_CAUSAL_PARENTS { named == open } else { named.is_subset(&open) };
    if count != open.len() || !is_whole {
        return Ok(None);
    }
    let mut known: BTreeSet<RuleId> = before
        .iter()
        .filter_map(|signal| match &signal.about {
            About::Proposal(id) => Some(id.clone()),
            About::Passed | About::Failed(_) | About::Review(_) | About::Ruling(..) => None,
        })
        .collect();
    let commit = before.last().map_or_else(String::new, |signal| signal.commit.clone());
    let mut after = before.to_vec();
    let mut recorded = Vec::new();
    for proposal in told.plan.proposals.iter().filter(|_| is_recorded) {
        let id = proposal.proposal.rule_id();
        if known.insert(id.clone()) {
            let event = next_id_in(&after, PROPOSAL)?;
            recorded.push(event);
            after.push(Signal {
                id: event,
                status: ClaimStatus::Proposed,
                commit: commit.clone(),
                about: About::Proposal(id.clone()),
            });
        }
    }
    Ok((told.recorded_event_ids == recorded).then_some(after))
}

fn try_apply_decide_race(
    before: &[Signal],
    expected_log: &Path,
    target: EventId,
    verdict: HumanVerdict,
    old: Option<usize>,
    result: &Result<RaceOut, RunnerError>,
) -> Result<Option<Vec<Signal>>, SimError> {
    let status = status_after(verdict);
    let agrees = matches!(status, ClaimStatus::Accepted | ClaimStatus::Superseded);
    let effective_old = old.filter(|_| agrees);
    let from = claims_of(before).get(&target).copied();
    let may = from.is_some_and(|from| may_become(from, status))
        && effective_old.is_none_or(|idx| !superseded_of(before).contains(&idx));
    match result {
        Err(RunnerError::InvalidConfig { field, .. }) => {
            let expected_field = if from.is_some() { "decide" } else { "target" };
            Ok((!may && *field == expected_field).then(|| before.to_vec()))
        }
        Ok(RaceOut::BablF(out)) => {
            let BablFOutput::Decide(told) = out.as_ref() else {
                return Err(fail("shared_log_other_output"));
            };
            check(Path::new(told.signal_log.as_str()) == expected_log, "shared_log_other_place")?;
            if !may {
                return Ok(None);
            }
            let id = next_id_in(before, PERSON)?;
            let mut changed = Vec::new();
            if let Some(idx) = effective_old {
                changed.push((rule(idx)?, PreferenceStatus::Superseded));
            }
            let matches_out = told.event_id == id
                && Some(told.prior_status) == from
                && told.resulting_status == status
                && told.transitioned_rules == changed;
            if !matches_out {
                return Ok(None);
            }
            let decided = before.iter().find(|signal| signal.id == target);
            let commit = decided.map_or_else(String::new, |signal| signal.commit.clone());
            let mut after = before.to_vec();
            after.push(Signal {
                id,
                status,
                commit,
                about: About::Ruling(target, verdict, effective_old),
            });
            Ok(Some(after))
        }
        _ => Err(fail("shared_log_concurrent_unexpected_error")),
    }
}

/// Check whether `(op, res)` is a valid linearizable step starting from `before`,
/// returning `Ok(Some(after))` on match, `Ok(None)` if this ordering does not
/// explain `res`, or `Err` on a structurally illegal error.
fn try_apply_race_step(
    before: &[Signal],
    expected_log: &Path,
    op: &RaceOp,
    res: &Result<RaceOut, RunnerError>,
) -> Result<Option<Vec<Signal>>, SimError> {
    match (op, res) {
        (
            RaceOp::Report { .. } | RaceOp::ProposeDry { .. },
            Err(RunnerError::SignalLogLocked { .. }),
        ) => Err(fail("shared_log_readonly_blocked_by_lock")),
        (
            RaceOp::Decide { .. } | RaceOp::ProposeRecord { .. } | RaceOp::Review { .. },
            Err(RunnerError::SignalLogLocked { .. }),
        ) => Ok(Some(before.to_vec())),
        (RaceOp::Review { events }, Ok(RaceOut::Review)) => {
            let mut after = before.to_vec();
            for event in events {
                let id = next_id_in(&after, REVIEW)?;
                let commit = event.commit_oid().as_str().to_owned();
                after.push(Signal {
                    id,
                    status: ClaimStatus::Observed,
                    commit,
                    about: About::Review(Box::new(event.clone())),
                });
            }
            Ok(Some(after))
        }
        (RaceOp::Report { .. }, Ok(RaceOut::BablF(out))) => {
            let BablFOutput::Report(told) = out.as_ref() else {
                return Err(fail("shared_log_other_output"));
            };
            check(Path::new(told.signal_log.as_str()) == expected_log, "shared_log_other_place")?;
            if told.report.total_events != before.len() {
                return Ok(None);
            }
            let gone = superseded_of(before);
            let rules_match = told.report.preferences.len() == RULES
                && told.preference_counts.superseded == gone.len()
                && told.preference_counts.active == RULES - gone.len()
                && told.report.preferences.iter().enumerate().all(|(index, read)| {
                    let expected_status = if gone.contains(&index) {
                        PreferenceStatus::Superseded
                    } else {
                        PreferenceStatus::Active
                    };
                    rule(index).is_ok_and(|id| read.rule_id == id) && read.status == expected_status
                });
            Ok(rules_match.then(|| before.to_vec()))
        }
        (RaceOp::ProposeDry { .. } | RaceOp::ProposeRecord { .. }, Ok(RaceOut::BablF(out))) => {
            try_apply_propose_race(
                before,
                expected_log,
                matches!(op, RaceOp::ProposeRecord { .. }),
                out.as_ref(),
            )
        }
        (RaceOp::Decide { target, verdict, old, .. }, result) => {
            try_apply_decide_race(before, expected_log, *target, *verdict, *old, result)
        }
        _ => Err(fail("shared_log_concurrent_unexpected_error")),
    }
}

/// The repository, its log, and the account of it.
struct World {
    _dir: Scratch,
    root: PathBuf,
    log: PathBuf,
    /// Whether the log is where `git` leads to.
    is_default: bool,
    clock: Arc<ManualClock>,
    ids: ManualTempIdPort,
    signals: Vec<Signal>,
    report: SharedLogReport,
}

impl World {
    fn new(rng: &mut SimRng) -> Result<Self, SimError> {
        let dir = Scratch::new().ok_or_else(|| fail("shared_log_fixture"))?;
        let root = dir.path().to_path_buf();
        let is_default = rng.chance_percent(70);
        let log = root.join(if is_default { DEFAULT_LOG } else { "elsewhere/signals.jsonl" });
        let mut preferences = "# Preferences\n\n## Rules\n\n".to_owned();
        for index in 0..RULES {
            let _ = writeln!(
                preferences,
                "- **Rule {index}:** text.\n  - `id`: `local:rule-{index}`\n  - `stratum`: `L2`"
            );
        }
        made(fs::write(root.join("PREFERENCES.md"), preferences))?;
        Ok(Self {
            _dir: dir,
            ids: ManualTempIdPort::new(&root, NonZeroU32::MIN),
            root,
            log,
            is_default,
            clock: Arc::new(ManualClock::new()),
            signals: Vec::new(),
            report: SharedLogReport::default(),
        })
    }

    /// The bytes of the log, or nothing if there is no log.
    fn bytes(&self) -> Result<Option<Vec<u8>>, SimError> {
        self.log.exists().then(|| made(fs::read(&self.log))).transpose()
    }

    fn repo_path(&self) -> Result<WatchRepoPath, SimError> {
        made(WatchRepoPath::try_new(self.root.to_string_lossy().into_owned()))
    }

    /// The path of the log, or nothing, so that the command must find it.
    fn log_option(&self, rng: &mut SimRng) -> Result<Option<SignalLogPath>, SimError> {
        let path = SignalLogPath::try_new(self.log.to_string_lossy().into_owned());
        let path = made(path)?;
        Ok((!self.is_default || rng.chance_percent(40)).then_some(path))
    }

    fn preferences(&self) -> Result<Option<PreferencesPath>, SimError> {
        let path = self.root.join("PREFERENCES.md").to_string_lossy().into_owned();
        made(PreferencesPath::try_new(path)).map(Some)
    }

    fn next_id(&self, producer: u16) -> Result<EventId, SimError> {
        let known = self.signals.iter().filter(|signal| *signal.id.producer() == producer).count();
        let next = u64::try_from(known + 1).unwrap_or(u64::MAX);
        made(EventId::try_new(producer, next))
    }

    /// The state of each claim after all rulings.
    fn claims(&self) -> BTreeMap<EventId, ClaimStatus> {
        let mut claims = BTreeMap::new();
        for signal in &self.signals {
            let _ = claims.insert(signal.id, signal.status);
            if let About::Ruling(target, ..) = &signal.about {
                let _ = claims.insert(*target, signal.status);
            }
        }
        claims
    }

    fn superseded(&self) -> BTreeSet<usize> {
        let gone = self.signals.iter().filter_map(|signal| match &signal.about {
            About::Ruling(.., rule) => *rule,
            About::Passed | About::Failed(_) | About::Review(_) | About::Proposal(_) => None,
        });
        gone.collect()
    }

    fn repo(&self, rng: &mut SimRng) -> Repo {
        Repo {
            dir: self.root.clone(),
            commit: rng.next_usize_below(3),
            is_relative: rng.chance_percent(50),
            failed: Vec::new(),
        }
    }

    /// Run a `sym babl-f` command.
    fn run(&self, rng: &mut SimRng, command: &BablFCommand) -> Result<BablFOutput, RunnerError> {
        let mut repo = self.repo(rng);
        execute_babl_f_with_ports(command, &mut repo, &self.clock, &self.ids)
    }

    fn check_place(&self, told: &SignalLogPath) -> Result<(), SimError> {
        check(Path::new(told.as_str()) == self.log, "shared_log_other_place")
    }

    fn watch(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let mut repo = self.repo(rng);
        repo.failed = (0..25).filter(|_| rng.chance_percent(8)).collect();
        let scratch = self.root.join("scratch").to_string_lossy().into_owned();
        let options = WatchOptions {
            git_ref: made(GitRefName::try_new("main".to_owned()))?,
            repo_path: self.repo_path()?,
            scratch_dir: Some(made(WatchScratchDir::try_new(scratch))?),
            signal_log_path: self.log_option(rng)?,
            poll_ms: PollIntervalMs::const_new::<1000>(),
            pass_budget_secs: WatchPassBudgetSecs::const_new::<300>(),
            // A window must start at seed 0, because the answer names it.
            dst_seeds: SeedCount::const_new::<25>(),
            max_passes: WatchMaxPasses::const_new::<2>(),
            cycle_limit: WatchCycleLimit::Once,
            exploration_mode: WatchExplorationMode::SinglePass,
            cov_probe_every: None,
            mutants_probe_every: None,
            max_window_budget_ms: None,
            format: OutputFormat::Json,
        };
        // The next window of a commit starts later, and this repository answers only for seed 0.
        repo.commit = self.report.watched;
        let wait = ManualDrainWait::new(Arc::clone(&self.clock));
        let go_on = AtomicBool::new(false);
        let ended =
            execute_watch_with_ports(&options, &mut repo, &self.clock, &self.ids, &wait, &go_on);
        let told = ended.map_err(|_err| fail("shared_log_watch_refused"))?;
        self.check_place(&told.signal_log_path)?;
        let mut found = vec![About::Passed];
        found.extend(repo.failed.iter().copied().map(About::Failed));
        if repo.failed.is_empty() {
            found.push(About::Passed);
        }
        for about in found {
            let (id, status) = (self.next_id(WATCH)?, ClaimStatus::Observed);
            self.signals.push(Signal { id, status, commit: oid(repo.commit), about });
        }
        self.report.failed += usize::from(!repo.failed.is_empty());
        self.report.watched += 1;
        Ok(())
    }

    fn review(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let mut events = Vec::new();
        for _ in 0..=rng.next_usize_below(3) {
            let name = CRATES[rng.next_usize_below(CRATES.len())];
            let name = made(CrateName::try_new(name.to_owned()))?;
            events.push(made(SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: made(GitOid::try_new(oid(rng.next_usize_below(3))))?,
                affected_crates: made(AffectedCrates::try_new(vec![name]))?,
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: made(SignalSummary::try_new("seen in a review".to_owned()))?,
                    target_layer: None,
                    witness: None,
                }),
            }))?);
        }
        if let Some(dir) = self.log.parent() {
            made(fs::create_dir_all(dir))?;
        }
        check(append_signals_jsonl(&self.log, &events).is_ok(), "shared_log_review_refused")?;
        for event in events {
            let (id, commit) = (self.next_id(REVIEW)?, event.commit_oid().as_str().to_owned());
            let about = About::Review(Box::new(event));
            self.signals.push(Signal { id, status: ClaimStatus::Observed, commit, about });
        }
        self.report.reviewed += 1;
        Ok(())
    }

    fn propose(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let is_recorded = rng.chance_percent(70);
        let command = BablFCommand::Propose(BablFProposeOptions {
            repo_path: self.repo_path()?,
            signal_log: self.log_option(rng)?,
            preferences: self.preferences()?,
            commit_oid: None,
            record_mode: if is_recorded {
                BablFRecordMode::AppendToLog
            } else {
                BablFRecordMode::DryRun
            },
            format: OutputFormat::Json,
        });
        let Ok(BablFOutput::Propose(told)) = self.run(rng, &command) else {
            return Err(fail("shared_log_propose_refused"));
        };
        self.check_place(&told.signal_log)?;
        let claims = self.claims();
        let open: BTreeSet<EventId> = self
            .signals
            .iter()
            .filter(|signal| signal.is_observation() && !is_decided(&claims, signal.id))
            .map(|signal| signal.id)
            .collect();
        let evidence = || told.plan.proposals.iter().map(|proposal| &proposal.evidence);
        let count: usize = evidence().map(|one| usize::from(one.recurrence_count)).sum();
        let named: BTreeSet<EventId> =
            evidence().flat_map(|one| one.causal_parents.as_slice().iter().copied()).collect();
        // A proposal names only its first observations.
        let is_whole =
            if open.len() <= MAX_CAUSAL_PARENTS { named == open } else { named.is_subset(&open) };
        check(count == open.len() && is_whole, "shared_log_observation_without_proposal")?;
        let mut known: BTreeSet<RuleId> = BTreeSet::new();
        for signal in &self.signals {
            if let About::Proposal(rule) = &signal.about {
                let _ = known.insert(rule.clone());
            }
        }
        // Without a choice, a proposal is about the commit of the last signal.
        let commit = self.signals.last().map_or_else(String::new, |signal| signal.commit.clone());
        let mut recorded = Vec::new();
        for proposal in told.plan.proposals.iter().filter(|_| is_recorded) {
            let id = proposal.proposal.rule_id();
            if known.insert(id.clone()) {
                let event = self.next_id(PROPOSAL)?;
                recorded.push(event);
                self.signals.push(Signal {
                    id: event,
                    status: ClaimStatus::Proposed,
                    commit: commit.clone(),
                    about: About::Proposal(id.clone()),
                });
            }
        }
        check(told.recorded_event_ids == recorded, "shared_log_recorded_proposals")?;
        self.report.proposed += usize::from(!recorded.is_empty());
        self.report.only_planned += usize::from(!is_recorded);
        self.report.repeated +=
            usize::from(is_recorded && recorded.is_empty() && !told.plan.proposals.is_empty());
        Ok(())
    }

    fn decide(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let target = if self.signals.is_empty() || rng.chance_percent(8) {
            made(EventId::try_new(99, 1))?
        } else {
            self.signals[rng.next_usize_below(self.signals.len())].id
        };
        let verdict = HumanVerdict::members()[rng.next_usize_below(HumanVerdict::members().len())];
        let old = rng.chance_percent(40).then(|| rng.next_usize_below(RULES));
        let command = BablFCommand::Decide(Box::new(BablFDecideOptions {
            repo_path: self.repo_path()?,
            signal_log: self.log_option(rng)?,
            target_event: target,
            verdict,
            rationale: made(RationaleText::try_new(WHY.to_owned()))?,
            preferences: self.preferences()?,
            commit_oid: None,
            supersedes_rule: old.map(rule).transpose()?,
            trade_off: None,
            retirement_gate: None,
            format: OutputFormat::Json,
        }));
        let status = status_after(verdict);
        let agrees = matches!(status, ClaimStatus::Accepted | ClaimStatus::Superseded);
        let old = old.filter(|_| agrees);
        let from = self.claims().get(&target).copied();
        let may = from.is_some_and(|from| may_become(from, status))
            && old.is_none_or(|old| !self.superseded().contains(&old));
        let told = self.run(rng, &command);
        check(told.is_ok() == may, "shared_log_ruling_allowed")?;
        let told = match told {
            Ok(BablFOutput::Decide(told)) => told,
            Ok(_) => return Err(fail("shared_log_other_output")),
            Err(error) => {
                let field = if from.is_some() { "decide" } else { "target" };
                let is_same =
                    matches!(error, RunnerError::InvalidConfig { field: at, .. } if at == field);
                check(is_same, "shared_log_ruling_error")?;
                self.report.refused += 1;
                return Ok(());
            }
        };
        self.check_place(&told.signal_log)?;
        let id = self.next_id(PERSON)?;
        let mut changed = Vec::new();
        if let Some(old) = old {
            changed.push((rule(old)?, PreferenceStatus::Superseded));
        }
        let is_same = told.event_id == id
            && Some(told.prior_status) == from
            && told.resulting_status == status
            && told.transitioned_rules == changed;
        check(is_same, "shared_log_ruling_told")?;
        // Without a choice, a ruling is about the commit of its target.
        let decided = self.signals.iter().find(|signal| signal.id == target);
        let commit = decided.map_or_else(String::new, |signal| signal.commit.clone());
        let about = About::Ruling(target, verdict, old);
        self.signals.push(Signal { id, status, commit, about });
        self.report.ruled += 1;
        self.report.superseded += usize::from(old.is_some());
        Ok(())
    }

    fn look(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let command = BablFCommand::Report(BablFReportOptions {
            repo_path: self.repo_path()?,
            signal_log: self.log_option(rng)?,
            preferences: self.preferences()?,
            format: OutputFormat::Json,
        });
        let has_log = self.log.exists();
        let told = match self.run(rng, &command) {
            Ok(BablFOutput::Report(told)) if has_log => told,
            // Without a log there is nothing to report on.
            Err(RunnerError::Io { .. }) if !has_log => return Ok(()),
            _ => return Err(fail("shared_log_report_refused")),
        };
        self.check_place(&told.signal_log)?;
        check(told.report.total_events == self.signals.len(), "shared_log_report_events")?;
        let gone = self.superseded();
        check(told.report.preferences.len() == RULES, "shared_log_report_rules")?;
        for (index, read) in told.report.preferences.iter().enumerate() {
            let status = if gone.contains(&index) {
                PreferenceStatus::Superseded
            } else {
                PreferenceStatus::Active
            };
            let is_same = read.rule_id == rule(index)? && read.status == status;
            check(is_same, "shared_log_report_rules")?;
        }
        let is_same = told.preference_counts.superseded == gone.len()
            && told.preference_counts.active == RULES - gone.len();
        check(is_same, "shared_log_report_rules")?;
        self.report.reported += 1;
        Ok(())
    }

    /// Read the log as `sym babl-f` does, and compare it with the account.
    fn check_log(&self, before: Option<&[u8]>, had: usize) -> Result<(), SimError> {
        let bytes = self.bytes()?;
        if had == self.signals.len() {
            check(bytes.as_deref() == before, "shared_log_written")?;
        }
        let Some(bytes) = bytes else {
            return check(self.signals.is_empty(), "shared_log_missing");
        };
        // A command that writes takes a part of a line away, which a kill left.
        let kept = whole_lines(before.unwrap_or_default());
        check(bytes.starts_with(kept), "shared_log_changed")?;
        if !self.is_default {
            check(!self.root.join(DEFAULT_LOG).exists(), "shared_log_other_place")?;
        }
        let text = String::from_utf8(whole_lines(&bytes).to_vec())
            .map_err(|_err| fail("shared_log_text"))?;
        let (log, _): (SignalLog, _) =
            decode_babl_f_signal_log_str(&text).map_err(|_err| fail("shared_log_not_readable"))?;
        let claims = self.claims();
        let is_same = log.accepted().len() == self.signals.len()
            && log
                .accepted()
                .iter()
                .zip(&self.signals)
                .all(|(read, signal)| read.id() == signal.id && signal.is_in(read.payload()));
        check(is_same, "shared_log_signals")?;
        let is_same = claims.iter().all(|(id, status)| log.effective_status(*id) == Some(*status));
        check(is_same, "shared_log_claims")
    }

    /// Cut the log at a byte of what the last command wrote.
    fn kill(&mut self, rng: &mut SimRng, before: &[u8], had: usize) -> Result<(), SimError> {
        let bytes = self.bytes()?.unwrap_or_default();
        let from = whole_lines(before).len();
        let cut = &bytes[..from + rng.next_usize_below(bytes.len() - from)];
        made(fs::write(&self.log, cut))?;
        let new = cut[from..].iter().filter(|byte| **byte == b'\n');
        self.signals.truncate(had + new.count());
        self.report.killed += 1;
        self.report.torn += usize::from(whole_lines(cut).len() < cut.len());
        // Now there are only the first signals, and a file even if there are none.
        self.check_log(Some(cut), self.signals.len())
    }

    fn make_review_events(rng: &mut SimRng) -> Result<Vec<SignalEvent>, SimError> {
        let mut events = Vec::new();
        for _ in 0..=rng.next_usize_below(2) {
            let name = CRATES[rng.next_usize_below(CRATES.len())];
            let name = made(CrateName::try_new(name.to_owned()))?;
            events.push(made(SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: made(GitOid::try_new(oid(rng.next_usize_below(3))))?,
                affected_crates: made(AffectedCrates::try_new(vec![name]))?,
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: made(SignalSummary::try_new(
                        "seen in a concurrent review".to_owned(),
                    ))?,
                    target_layer: None,
                    witness: None,
                }),
            }))?);
        }
        Ok(events)
    }

    fn build_race_op(&self, rng: &mut SimRng, kind: usize) -> Result<RaceOp, SimError> {
        match kind {
            0 => {
                let target = if self.signals.is_empty() || rng.chance_percent(10) {
                    made(EventId::try_new(99, 1))?
                } else {
                    self.signals[rng.next_usize_below(self.signals.len())].id
                };
                let verdict =
                    HumanVerdict::members()[rng.next_usize_below(HumanVerdict::members().len())];
                let old = rng.chance_percent(35).then(|| rng.next_usize_below(RULES));
                Ok(RaceOp::Decide {
                    target,
                    verdict,
                    old,
                    log_opt: self.log_option(rng)?,
                    repo: self.repo(rng),
                })
            }
            1 => Ok(RaceOp::ProposeRecord { log_opt: self.log_option(rng)?, repo: self.repo(rng) }),
            2 => Ok(RaceOp::Review { events: Self::make_review_events(rng)? }),
            3 => Ok(RaceOp::Report { log_opt: self.log_option(rng)?, repo: self.repo(rng) }),
            _ => Ok(RaceOp::ProposeDry { log_opt: self.log_option(rng)?, repo: self.repo(rng) }),
        }
    }

    fn run_babl_f_race_cmd(&self, cmd: &BablFCommand, repo: &Repo) -> Result<RaceOut, RunnerError> {
        let clock = ManualClock::new();
        let ids = ManualTempIdPort::new(&self.root, NonZeroU32::MIN);
        let mut runner = Repo {
            dir: repo.dir.clone(),
            commit: repo.commit,
            is_relative: repo.is_relative,
            failed: Vec::new(),
        };
        execute_babl_f_with_ports(cmd, &mut runner, &clock, &ids)
            .map(|out| RaceOut::BablF(Box::new(out)))
    }

    fn run_race_op(
        &self,
        op: &RaceOp,
        prefs_override: Option<PreferencesPath>,
    ) -> Result<RaceOut, RunnerError> {
        let repo_path = WatchRepoPath::try_new(self.root.to_string_lossy().into_owned())
            .map_err(|err| RunnerError::InvalidConfig { field: "repo", detail: err.to_string() })?;
        let prefs = match prefs_override {
            Some(path) => Some(path),
            None => PreferencesPath::try_new(
                self.root.join("PREFERENCES.md").to_string_lossy().into_owned(),
            )
            .ok(),
        };
        with_sync(Rc::new(|_| Ok(())), || match op {
            RaceOp::Decide { target, verdict, old, log_opt, repo } => {
                let supersedes_rule = old
                    .map(|idx| RuleId::try_new(format!("local:rule-{idx}")))
                    .transpose()
                    .map_err(|err| RunnerError::InvalidConfig {
                        field: "supersedes",
                        detail: err.to_string(),
                    })?;
                let rationale = RationaleText::try_new(WHY.to_owned()).map_err(|err| {
                    RunnerError::InvalidConfig { field: "rationale", detail: err.to_string() }
                })?;
                let cmd = BablFCommand::Decide(Box::new(BablFDecideOptions {
                    repo_path,
                    signal_log: log_opt.clone(),
                    target_event: *target,
                    verdict: *verdict,
                    rationale,
                    preferences: prefs,
                    commit_oid: None,
                    supersedes_rule,
                    trade_off: None,
                    retirement_gate: None,
                    format: OutputFormat::Json,
                }));
                self.run_babl_f_race_cmd(&cmd, repo)
            }
            RaceOp::ProposeRecord { log_opt, repo } => {
                let cmd = BablFCommand::Propose(BablFProposeOptions {
                    repo_path,
                    signal_log: log_opt.clone(),
                    preferences: prefs,
                    commit_oid: None,
                    record_mode: BablFRecordMode::AppendToLog,
                    format: OutputFormat::Json,
                });
                self.run_babl_f_race_cmd(&cmd, repo)
            }
            RaceOp::Review { events } => {
                if let Some(dir) = self.log.parent() {
                    drop(fs::create_dir_all(dir));
                }
                append_signals_jsonl(&self.log, events).map(|()| RaceOut::Review)
            }
            RaceOp::Report { log_opt, repo } => {
                let cmd = BablFCommand::Report(BablFReportOptions {
                    repo_path,
                    signal_log: log_opt.clone(),
                    preferences: prefs,
                    format: OutputFormat::Json,
                });
                self.run_babl_f_race_cmd(&cmd, repo)
            }
            RaceOp::ProposeDry { log_opt, repo } => {
                let cmd = BablFCommand::Propose(BablFProposeOptions {
                    repo_path,
                    signal_log: log_opt.clone(),
                    preferences: prefs,
                    commit_oid: None,
                    record_mode: BablFRecordMode::DryRun,
                    format: OutputFormat::Json,
                });
                self.run_babl_f_race_cmd(&cmd, repo)
            }
        })
    }

    fn execute_barrier_race(&self, first_op: &RaceOp, second_op: &RaceOp) -> RacePair {
        let barrier = Barrier::new(2);
        thread::scope(|scope| {
            let world = self;
            let b_ref = &barrier;
            let h1 = scope.spawn(move || {
                let _ = b_ref.wait();
                world.run_race_op(first_op, None)
            });
            let h2 = scope.spawn(move || {
                let _ = b_ref.wait();
                world.run_race_op(second_op, None)
            });
            let ra = h1.join().unwrap_or(Err(RunnerError::Io {
                operation: "join race thread a",
                detail: "panicked".to_owned(),
            }));
            let rb = h2.join().unwrap_or(Err(RunnerError::Io {
                operation: "join race thread b",
                detail: "panicked".to_owned(),
            }));
            (ra, rb)
        })
    }

    #[cfg(unix)]
    fn execute_pipe_race(
        &self,
        first_op: &RaceOp,
        second_op: &RaceOp,
    ) -> Result<RacePair, SimError> {
        let (reader, mut writer) = made(std::io::pipe())?;
        let pipe_pref = made(PreferencesPath::try_new(format!("/dev/fd/{}", reader.as_raw_fd())))?;
        Ok(thread::scope(|scope| {
            let world = self;
            let h1 = scope.spawn(move || {
                let res = world.run_race_op(first_op, Some(pipe_pref));
                drop(reader);
                res
            });
            drop(writer.write_all(&vec![b'\n'; 1 << 18]));
            let (done, is_done) = mpsc::channel::<()>();
            let h2 = scope.spawn(move || {
                let res = world.run_race_op(second_op, None);
                drop(done);
                res
            });
            let _ = is_done.recv_timeout(Duration::from_secs(2));
            drop(writer);
            let ra = h1.join().unwrap_or(Err(RunnerError::Io {
                operation: "join race thread a",
                detail: "panicked".to_owned(),
            }));
            let rb = h2.join().unwrap_or(Err(RunnerError::Io {
                operation: "join race thread b",
                detail: "panicked".to_owned(),
            }));
            (ra, rb)
        }))
    }

    /// Run two commands concurrently on threads and verify linearizability against the account.
    fn race(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let first_kind = rng.next_usize_below(3);
        let second_kind = rng.next_usize_below(5);
        let mut first_op = self.build_race_op(rng, first_kind)?;
        let second_op = self.build_race_op(rng, second_kind)?;

        #[cfg(unix)]
        let use_pipe = rng.chance_percent(50)
            && matches!(first_op, RaceOp::Decide { .. } | RaceOp::ProposeRecord { .. });
        #[cfg(not(unix))]
        let use_pipe = false;

        if use_pipe && let RaceOp::Decide { ref mut old, .. } = first_op {
            *old = None;
        }

        let (res_a, res_b) = if use_pipe {
            #[cfg(unix)]
            {
                self.execute_pipe_race(&first_op, &second_op)?
            }
            #[cfg(not(unix))]
            {
                self.execute_barrier_race(&first_op, &second_op)
            }
        } else {
            self.execute_barrier_race(&first_op, &second_op)
        };

        let bytes = self.bytes()?.unwrap_or_default();
        let text = String::from_utf8(whole_lines(&bytes).to_vec())
            .map_err(|_err| fail("shared_log_text"))?;
        let (disk_log, _): (SignalLog, _) =
            decode_babl_f_signal_log_str(&text).map_err(|_err| fail("shared_log_not_readable"))?;

        let next_signals = if second_op.is_read_only() {
            check(
                !matches!(res_a, Err(RunnerError::SignalLogLocked { .. })),
                "shared_log_readonly_blocked_writer",
            )?;
            let after = try_apply_race_step(&self.signals, &self.log, &first_op, &res_a)?
                .filter(|after| expected_matches_disk(&disk_log, after))
                .ok_or_else(|| fail("shared_log_concurrent_not_linearizable"))?;
            // A lock-free reader racing a multi-line writer observes any committed line prefix
            // between `before` and `after` without blocking or mutating the log.
            let mut reader_matched = false;
            for prefix_len in self.signals.len()..=after.len() {
                if try_apply_race_step(&after[..prefix_len], &self.log, &second_op, &res_b)?
                    .is_some()
                {
                    reader_matched = true;
                    break;
                }
            }
            check(reader_matched, "shared_log_concurrent_not_linearizable")?;
            after
        } else {
            let ab = try_apply_race_step(&self.signals, &self.log, &first_op, &res_a)?
                .map(|mid| try_apply_race_step(&mid, &self.log, &second_op, &res_b))
                .transpose()?
                .flatten()
                .filter(|after| expected_matches_disk(&disk_log, after));
            let ba = if ab.is_some() {
                None
            } else {
                try_apply_race_step(&self.signals, &self.log, &second_op, &res_b)?
                    .map(|mid| try_apply_race_step(&mid, &self.log, &first_op, &res_a))
                    .transpose()?
                    .flatten()
                    .filter(|after| expected_matches_disk(&disk_log, after))
            };
            ab.or(ba).ok_or_else(|| fail("shared_log_concurrent_not_linearizable"))?
        };
        self.signals = next_signals;
        self.report.concurrent += 1;
        if matches!(res_a, Err(RunnerError::SignalLogLocked { .. })) {
            self.report.contended += 1;
        }
        if matches!(res_b, Err(RunnerError::SignalLogLocked { .. })) {
            self.report.contended += 1;
        }
        if second_op.is_read_only() && res_b.is_ok() {
            if matches!(second_op, RaceOp::Report { .. }) {
                self.report.reported += 1;
            } else {
                self.report.only_planned += 1;
            }
        }
        Ok(())
    }

    fn step(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let (before, had) = (self.bytes()?, self.signals.len());
        // Known flaw: `T-BUG-WATCH-REFUSES-RULING-IN-LOG`. With the fix, always let it run.
        let can_watch = self.signals.iter().all(|signal| *signal.id.producer() == WATCH);
        match rng.next_usize_below(100) {
            0..30 if can_watch => self.watch(rng)?,
            0..40 => self.review(rng)?,
            40..56 if had > 0 => self.propose(rng)?,
            56..74 if had > 0 => self.decide(rng)?,
            74..92 if had > 0 => self.race(rng)?,
            _ => self.look(rng)?,
        }
        self.check_log(before.as_deref(), had)?;
        if self.signals.len() > had && rng.chance_percent(12) {
            self.kill(rng, before.as_deref().unwrap_or_default(), had)?;
        }
        Ok(())
    }
}

/// The bytes up to the last line break.
fn whole_lines(bytes: &[u8]) -> &[u8] {
    let end = bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |last| last + 1);
    &bytes[..end]
}

fn is_decided(claims: &BTreeMap<EventId, ClaimStatus>, id: EventId) -> bool {
    matches!(claims.get(&id), Some(ClaimStatus::Superseded | ClaimStatus::Rejected))
}

/// Run a mix of commands over one signal log.
pub(crate) fn run_shared_log_chaos(seed: u64) -> Result<SharedLogReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x51ed_4600);
    let mut world = World::new(&mut rng)?;
    // The disk is not part of this track, and a sync takes long.
    with_sync(Rc::new(|_| Ok(())), || {
        for _ in 0..STEPS {
            world.step(&mut rng)?;
        }
        Ok(())
    })?;
    Ok(world.report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-46`).
#[test]
fn commands_that_share_a_signal_log_read_and_keep_each_others_signals() {
    let mut total = [0_usize; 14];
    for seed in 1..=30 {
        let ran = run_shared_log_chaos(seed);
        assert!(ran.is_ok(), "shared log seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        for (sum, count) in total.iter_mut().zip([
            ran.watched,
            ran.failed,
            ran.reviewed,
            ran.proposed,
            ran.only_planned,
            ran.repeated,
            ran.ruled,
            ran.refused,
            ran.superseded,
            ran.reported,
            ran.killed,
            ran.torn,
            ran.concurrent,
            ran.contended,
        ]) {
            *sum += count;
        }
    }
    assert!(total.iter().all(|count| *count > 0), "{total:?}");
}
