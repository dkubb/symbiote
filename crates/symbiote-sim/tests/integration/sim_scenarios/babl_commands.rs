//! `sym babl-f` on a log in a file, next to the same commands on a log in memory.
//!
//! Each seed writes a preferences file from a list of rules, and gives both logs the same
//! signals. Then it reports, proposes and decides on both, often with a target, a trade-off or a
//! proof for retirement that must be refused. Now and then a writer dies and leaves a part of a
//! line at the end of the file, a sync fails, or the preferences file is damaged.
//!
//! Oracles:
//! - the preferences are read as the rules that were written, and a damaged file is refused;
//! - each command gives the same answer, or the same refusal, on the file and in memory;
//! - a proposal that is in the log is not recorded again;
//! - a command whose sync failed says so, leaves no part of a line and no ruling, and does its
//!   work when it runs again;
//! - after each command both logs have the same signals, and a refused one changes no byte.

use core::cell::Cell;
use core::fmt::Write as _;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::rc::Rc;

use symbiote_adapter_cli::FakeProcessRunner;
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion, GitOid, HumanVerdict,
    LinkedTags, MutantSpec, MutationExitCheck, ObservationPayload, PreferenceRule,
    PreferenceStatus, PreventionLayer, RationaleText, ReproWitness, RuleId, SignalBody,
    SignalEvent, SignalEventParams, SignalLog, SignalSource, SignalSummary, WorkStratum,
};
use symbiote_babl_runner::RunnerError;
use symbiote_babl_runner::babl_f::{
    BablFCommand, BablFDecideOptions, BablFOutput, BablFProposeOptions, BablFRecordMode,
    BablFReportOptions, BablFTradeOffInput, append_line_durably, decode_babl_f_signal_log_str,
    execute_babl_f_decide_with_store, execute_babl_f_propose_with_store,
    execute_babl_f_report_with_store, execute_babl_f_with_ports, parse_babl_f_preferences_markdown,
};
use symbiote_babl_runner::review::PreferencesPath;
use symbiote_babl_runner::types::OutputFormat;
use symbiote_babl_runner::watch::{SignalLogPath, WatchRepoPath};
use symbiote_event_log::EventId;
use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{
    InMemorySignalLogStore, ManualClock, ManualTempIdPort, SignalLogStore as _,
    encode_babl_signal_record,
};
use symbiote_sim::{SimError, SimRng};

use crate::runner_contract::{Scratch, check, fail};

const STEPS: usize = 18;
/// The producers of the signals. A command has another one for its own.
const MACHINES: [u16; 2] = [1, 2];
/// Titles, and the identifier that comes from each.
const TITLES: [(&str, &str); 7] = [
    ("Use strict types", "local:use-strict-types"),
    ("A: b (c)!", "local:a-b-c"),
    ("...", "local:rule"),
    ("X2  y", "local:x2-y"),
    ("- `code` first", "local:code-first"),
    ("UPPER_case", "local:upper-case"),
    ("9 lives.", "local:9-lives"),
];
/// Owners, and the layer that comes from each.
const OWNERS: [(&str, PreventionLayer); 8] = [
    ("`prose/rubric` (`active`).", PreventionLayer::Guidance),
    ("A Verin model", PreventionLayer::TypeShape),
    ("the type system", PreventionLayer::TypeShape),
    ("a Verus proof", PreventionLayer::BoundaryProof),
    ("`clippy` lints", PreventionLayer::DeterministicTool),
    ("`cargo xtask verify`", PreventionLayer::DeterministicTool),
    ("`cargo xtask coverage`", PreventionLayer::Evaluation),
    ("", PreventionLayer::Guidance),
];
const TOPICS: [&str; 3] = ["topic:a", "boundary_invariant_violation", "static_policy_violation"];

/// How often each case was reached.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct BablCommandReport {
    pub(crate) ruled: usize,
    pub(crate) refused: usize,
    pub(crate) proposed: usize,
    pub(crate) moved_rules: usize,
    pub(crate) torn: usize,
    pub(crate) damaged: usize,
    pub(crate) failed_syncs: usize,
}

fn made<T, E>(result: Result<T, E>) -> Result<T, SimError> {
    result.map_err(|_err| fail("babl_commands_setup"))
}

fn pick<T: Copy>(rng: &mut SimRng, from: &[T]) -> T {
    from[rng.next_usize_below(from.len())]
}

fn oid(digit: &str) -> Result<GitOid, SimError> {
    made(GitOid::try_new(digit.repeat(40)))
}

fn rule_id(raw: &str) -> Result<RuleId, SimError> {
    made(RuleId::try_new(raw.to_owned()))
}

fn words(raw: &str) -> Result<RationaleText, SimError> {
    made(RationaleText::try_new(raw.to_owned()))
}

/// Make rules, and the file that has them.
fn preferences(rng: &mut SimRng) -> Result<(Vec<PreferenceRule>, String), SimError> {
    let mut titles = TITLES.to_vec();
    rng.shuffle(&mut titles);
    let mut rules: Vec<PreferenceRule> = Vec::new();
    let mut file =
        "# Preferences\n\n- a list before the rules\n\n## Rules\n\nSome text.\n\n".to_owned();
    for (at, (title, slug)) in titles.into_iter().take(2 + rng.next_usize_below(5)).enumerate() {
        let stratum = pick(rng, WorkStratum::members());
        let (owner, from_owner) = pick(rng, &OWNERS);
        let mut lines = vec![match rng.next_usize_below(3) {
            0 => format!("- `stratum`: `{}`.", stratum.as_str()),
            1 => format!("- `stratum`: `{} Some Name`.", stratum.as_str()),
            _ => format!("- `stratum`: {}", stratum.as_str()),
        }];
        lines.push(format!("- `enforcement_owner`: {owner}"));
        let mut id = slug.to_owned();
        if rng.chance_percent(40) {
            id = format!("rule:{at}");
            lines.push(format!("- `id`: `{id}`."));
        }
        let mut layer = from_owner;
        if rng.chance_percent(30) {
            layer = pick(rng, PreventionLayer::members());
            lines.push(format!("- `layer`: `{}`", layer.as_str()));
        }
        let mut topic = id.clone();
        if rng.chance_percent(50) {
            pick(rng, &TOPICS).clone_into(&mut topic);
            lines.push(format!("- `topic`: {topic}."));
        }
        let mut supersedes_rule = None;
        if let Some(old) = rules.first().filter(|_| rng.chance_percent(20)) {
            lines.push(format!("- `supersedes`: `{}`", old.rule_id.as_str()));
            supersedes_rule = Some(old.rule_id.clone());
        }
        lines.push("- `Revisit when:` it is time.".to_owned());
        rng.shuffle(&mut lines);
        let mark = pick(rng, &["-", "*"]);
        let _ = match rng.next_usize_below(3) {
            0 => writeln!(file, "{mark} **{title}:** Some text\n    on two lines."),
            1 => writeln!(file, "{mark} **{title}** Some **bold** text."),
            _ => writeln!(file, "{mark} {title}"),
        };
        for line in lines {
            let _ = writeln!(file, "    {line}");
        }
        file.push_str(pick(
            rng,
            &["", "\n", "\n```\n- code\n## More\n```\n\n", "\n## More\n\ntext\n"],
        ));
        rules.push(PreferenceRule {
            rule_id: rule_id(&id)?,
            title: made(SignalSummary::try_new(title.to_owned()))?,
            stratum,
            layer,
            status: PreferenceStatus::Active,
            topic: rule_id(&topic)?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            supersedes_rule,
        });
    }
    Ok((rules, file))
}

/// Both logs, and what the commands need.
struct World {
    store: InMemorySignalLogStore,
    log: PathBuf,
    log_name: SignalLogPath,
    prefs: PathBuf,
    prefs_name: PreferencesPath,
    rules: Vec<PreferenceRule>,
    file: String,
    clock: ManualClock,
    ids: ManualTempIdPort,
    report: BablCommandReport,
    _scratch: Scratch,
}

fn same_logs(file: &SignalLog, memory: &SignalLog) -> bool {
    let lines =
        |log: &SignalLog| log.accepted().iter().map(encode_babl_signal_record).collect::<Vec<_>>();
    lines(file) == lines(memory)
}

impl World {
    fn new(rng: &mut SimRng) -> Result<Self, SimError> {
        let scratch = Scratch::new().ok_or_else(|| fail("babl_commands_setup"))?;
        let (log, prefs) = (scratch.path().join("signals.jsonl"), scratch.path().join("p.md"));
        let (rules, file) = preferences(rng)?;
        check(
            parse_babl_f_preferences_markdown(&file).as_ref() == Ok(&rules),
            "babl_commands_preferences",
        )?;
        made(fs::write(&prefs, &file))?;
        made(fs::write(&log, ""))?;
        Ok(Self {
            store: InMemorySignalLogStore::new(),
            log_name: made(SignalLogPath::try_new(log.to_string_lossy().into_owned()))?,
            prefs_name: made(PreferencesPath::try_new(prefs.to_string_lossy().into_owned()))?,
            log,
            prefs,
            rules,
            file,
            clock: ManualClock::new(),
            ids: ManualTempIdPort::new(scratch.path().to_owned(), core::num::NonZeroU32::MIN),
            report: BablCommandReport::default(),
            _scratch: scratch,
        })
    }

    fn backtest(&self, rng: &mut SimRng) -> Result<ReproWitness, SimError> {
        Ok(ReproWitness::HistoricalBacktest {
            fix_commit: oid("b")?,
            pre_fix_caught: rng.chance_percent(80),
            post_fix_false_positives: u32::from(rng.chance_percent(20)),
            detector_rule: self.some_rule(rng)?,
        })
    }

    /// A rule of the file, and sometimes one that no file has.
    fn some_rule(&self, rng: &mut SimRng) -> Result<RuleId, SimError> {
        if rng.chance_percent(10) {
            return rule_id("rule:unknown");
        }
        // The first rule comes up often, so that it is ruled on again.
        if rng.chance_percent(40) {
            return Ok(self.rules[0].rule_id.clone());
        }
        Ok(self.rules[rng.next_usize_below(self.rules.len())].rule_id.clone())
    }

    /// Give both logs one signal.
    fn signal(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let summary =
            pick(rng, &["a soft limit was crossed", "clippy found it", "an unsafe block", "seen"]);
        let witness = match rng.next_usize_below(4) {
            0 => Some(ReproWitness::SurvivingMutant {
                mutant: made(MutantSpec::try_new("replace + with -".to_owned()))?,
                target_crate: made(CrateName::try_new("symbiote-kernel".to_owned()))?,
                artifact_digest: None,
            }),
            1 => Some(self.backtest(rng)?),
            _ => None,
        };
        let event = made(SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: pick(rng, &[SignalSource::CrossReview, SignalSource::DstSweep]),
            stratum: pick(rng, WorkStratum::members()),
            status: pick(rng, &[ClaimStatus::Observed, ClaimStatus::Inferred]),
            commit_oid: oid(pick(rng, &["a", "c"]))?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: made(SignalSummary::try_new(summary.to_owned()))?,
                target_layer: rng.chance_percent(40).then(|| pick(rng, PreventionLayer::members())),
                witness,
            }),
        }))?;
        let accepted = made(self.store.append_next(pick(rng, &MACHINES), event))?;
        let line = encode_babl_signal_record(&accepted);
        append_line_durably(&self.log, &line).map_err(|_err| fail("babl_commands_append"))
    }

    /// Leave a part of a line, as a writer that died does.
    fn tear(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let mut bytes = made(fs::read(&self.log))?;
        let end = bytes.iter().position(|byte| *byte == b'\n').unwrap_or(0);
        let part = bytes[..rng.next_usize_below(end + 1)].to_vec();
        self.report.torn += usize::from(!part.is_empty());
        bytes.extend(part);
        made(fs::write(&self.log, bytes))
    }

    fn repo() -> Result<WatchRepoPath, SimError> {
        made(WatchRepoPath::try_new(".".to_owned()))
    }

    /// Any signal, and sometimes one that is not there.
    fn target(&self, rng: &mut SimRng) -> Result<EventId, SimError> {
        let all = self.store.signal_log().accepted();
        if all.is_empty() || rng.chance_percent(8) {
            return made(EventId::try_new(99, 1));
        }
        // Only a proposal can be accepted, and so change a rule.
        let proposals: Vec<EventId> = all
            .iter()
            .filter(|event| matches!(event.payload().body(), SignalBody::Proposal(_)))
            .map(symbiote_event_log::Accepted::id)
            .collect();
        if !proposals.is_empty() && rng.chance_percent(60) {
            return Ok(pick(rng, &proposals));
        }
        Ok(all[rng.next_usize_below(all.len())].id())
    }

    fn decision(
        &self,
        rng: &mut SimRng,
        preferences: Option<PreferencesPath>,
    ) -> Result<BablFDecideOptions, SimError> {
        let trade_off = if rng.chance_percent(30) {
            Some(BablFTradeOffInput {
                winning_rule: self.some_rule(rng)?,
                yielding_rule: self.some_rule(rng)?,
                why: words("it is safer")?,
                context: words("in a test")?,
            })
        } else {
            None
        };
        let retirement_gate = if rng.chance_percent(30) {
            let tested = u32::from(rng.chance_percent(80)) * 3;
            Some(MutationExitCheck {
                replacement_layer: PreventionLayer::TypeShape,
                retired_layer: PreventionLayer::Guidance,
                mutants_tested: tested,
                mutants_killed: if rng.chance_percent(80) { tested } else { 1 },
                witness: None,
            })
        } else {
            None
        };
        Ok(BablFDecideOptions {
            repo_path: Self::repo()?,
            signal_log: Some(self.log_name.clone()),
            target_event: self.target(rng)?,
            verdict: if rng.chance_percent(40) {
                HumanVerdict::Accepted
            } else {
                pick(rng, HumanVerdict::members())
            },
            rationale: words("a ruling")?,
            preferences,
            commit_oid: if rng.chance_percent(50) { Some(oid("d")?) } else { None },
            supersedes_rule: if rng.chance_percent(40) { Some(self.some_rule(rng)?) } else { None },
            trade_off,
            retirement_gate,
            format: OutputFormat::Json,
        })
    }

    fn command(&self, rng: &mut SimRng) -> Result<BablFCommand, SimError> {
        let preferences = rng.chance_percent(85).then(|| self.prefs_name.clone());
        Ok(match rng.next_usize_below(5) {
            0 => BablFCommand::Report(BablFReportOptions {
                repo_path: Self::repo()?,
                signal_log: Some(self.log_name.clone()),
                preferences,
                format: OutputFormat::Json,
            }),
            1 | 2 => BablFCommand::Propose(BablFProposeOptions {
                repo_path: Self::repo()?,
                signal_log: Some(self.log_name.clone()),
                preferences,
                // In memory there is no commit to fall back to.
                commit_oid: if self.store.signal_log().is_empty() || rng.chance_percent(40) {
                    Some(oid("e")?)
                } else {
                    None
                },
                record_mode: if rng.chance_percent(75) {
                    BablFRecordMode::AppendToLog
                } else {
                    BablFRecordMode::DryRun
                },
                format: OutputFormat::Json,
            }),
            _ => BablFCommand::Decide(Box::new(self.decision(rng, preferences)?)),
        })
    }

    fn on_file(&self, command: &BablFCommand) -> Result<BablFOutput, RunnerError> {
        with_sync(Rc::new(|_: &fs::File| Ok(())), || {
            execute_babl_f_with_ports(
                command,
                &mut FakeProcessRunner::new(),
                &self.clock,
                &self.ids,
            )
        })
    }

    fn in_memory(&mut self, command: &BablFCommand) -> Result<BablFOutput, SimError> {
        let log = self.log_name.clone();
        let rules = |path: &Option<PreferencesPath>| {
            if path.is_some() { self.rules.clone() } else { Vec::new() }
        };
        let done = match command {
            BablFCommand::Report(opts) => {
                let rules = rules(&opts.preferences);
                Ok(BablFOutput::Report(execute_babl_f_report_with_store(&self.store, &rules, log)))
            }
            BablFCommand::Propose(opts) => {
                let rules = rules(&opts.preferences);
                let commit = opts.commit_oid.as_ref();
                execute_babl_f_propose_with_store(
                    &mut self.store,
                    &rules,
                    log,
                    commit,
                    opts.record_mode,
                )
                .map(BablFOutput::Propose)
            }
            BablFCommand::Decide(opts) => {
                let rules = rules(&opts.preferences);
                execute_babl_f_decide_with_store(&mut self.store, &rules, opts, log)
                    .map(BablFOutput::Decide)
            }
            BablFCommand::Backtest(_) => return Err(fail("babl_commands_setup")),
        };
        done.map_err(|_err| fail("babl_commands_refused_in_memory"))
    }

    fn count(&mut self, output: &BablFOutput) {
        match output {
            BablFOutput::Propose(done) => self.report.proposed += done.recorded_event_ids.len(),
            BablFOutput::Decide(done) => {
                self.report.ruled += 1;
                self.report.moved_rules += done.transitioned_rules.len();
            }
            BablFOutput::Report(_) | BablFOutput::Backtest(_) => {}
        }
    }

    /// Let one sync of the file fail, and maybe the next one too, which undoes the write. Then run
    /// the command again on both logs.
    fn run_with_failed_sync(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let command = self.command(rng)?;
        let before = made(fs::read(&self.log))?;
        let whole = before.iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1);
        let first = rng.next_usize_below(3);
        let last = first + rng.next_usize_below(2);
        let count = Rc::new(Cell::new(0_usize));
        let seen = Rc::clone(&count);
        let sync = move |_: &fs::File| {
            let at = seen.replace(seen.get() + 1);
            if (first..=last).contains(&at) { Err(io::Error::other("no sync")) } else { Ok(()) }
        };
        let done = with_sync(Rc::new(sync), || {
            execute_babl_f_with_ports(
                &command,
                &mut FakeProcessRunner::new(),
                &self.clock,
                &self.ids,
            )
        });
        let after = made(fs::read(&self.log))?;
        if count.get() > first {
            self.report.failed_syncs += 1;
            check(done.is_err(), "babl_commands_failed_sync_is_not_told")?;
            check(after.starts_with(&before[..whole]), "babl_commands_failed_sync_lost_lines")?;
            let added = after.get(whole..).unwrap_or_default();
            check(
                before == after || added.is_empty() || added.ends_with(b"\n"),
                "babl_commands_failed_sync_left_a_part",
            )?;
            // Proposals are written one by one, so those before the failed one stay.
            let may_add = matches!(command, BablFCommand::Propose(_)) && first > 0;
            check(
                before == after || added.is_empty() || may_add,
                "babl_commands_failed_sync_kept",
            )?;
            let again = self.on_file(&command);
            let memory = self.in_memory(&command);
            check(again.is_ok() == memory.is_ok(), "babl_commands_retry_differs")?;
        } else {
            let memory = self.in_memory(&command);
            check(done.is_ok() == memory.is_ok(), "babl_commands_answers_differ")?;
        }
        self.check_logs(&made(fs::read(&self.log))?)
    }

    /// Run one command on both logs.
    fn run(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let command = self.command(rng)?;
        let before = made(fs::read(&self.log))?;
        let size = self.store.signal_log().len();
        let file = self.on_file(&command);
        let memory = self.in_memory(&command);
        let mut after = made(fs::read(&self.log))?;
        match (file, memory) {
            (Ok(file), Ok(memory)) => {
                check(file == memory, "babl_commands_answers_differ")?;
                self.count(&file);
                self.check_repeat(&command)?;
                after = made(fs::read(&self.log))?;
            }
            (Err(_), Err(_)) => {
                self.report.refused += 1;
                let whole = before.iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1);
                check(after == before || after == before[..whole], "babl_commands_refusal_wrote")?;
                check(self.store.signal_log().len() == size, "babl_commands_refusal_kept")?;
            }
            (Ok(_), Err(_)) => return Err(fail("babl_commands_only_memory_refuses")),
            (Err(_), Ok(_)) => return Err(fail("babl_commands_only_file_refuses")),
        }
        self.check_logs(&after)
    }

    /// Proposals that are in the log are not recorded again.
    fn check_repeat(&mut self, command: &BablFCommand) -> Result<(), SimError> {
        if !matches!(command, BablFCommand::Propose(_)) {
            return Ok(());
        }
        let (Ok(BablFOutput::Propose(file)), BablFOutput::Propose(memory)) =
            (self.on_file(command), self.in_memory(command)?)
        else {
            return Err(fail("babl_commands_repeat_refused"));
        };
        let none = file.recorded_event_ids.is_empty() && memory.recorded_event_ids.is_empty();
        check(none, "babl_commands_proposed_twice")
    }

    fn check_logs(&self, bytes: &[u8]) -> Result<(), SimError> {
        let whole = bytes.iter().rposition(|byte| *byte == b'\n').map_or(0, |at| at + 1);
        let text = made(core::str::from_utf8(&bytes[..whole]))?;
        let (log, _heads) =
            decode_babl_f_signal_log_str(text).map_err(|_err| fail("babl_commands_log_unread"))?;
        check(same_logs(&log, self.store.signal_log()), "babl_commands_logs_differ")
    }

    /// Damage the preferences file. No command that reads it may write.
    fn damage(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let bad = pick(
            rng,
            &[
                "- **No stratum**\n    - `id`: rule:x\n",
                "- **Bad stratum**\n    - `stratum`: L5\n",
                "- **Bad id**\n    - `stratum`: L1\n    - `id`: a b\n",
                "- **Bad layer**\n    - `stratum`: L1\n    - `layer`: strong\n",
                "- **Bad topic**\n    - `stratum`: L1\n    - `topic`: a b\n",
                "- **Bad old rule**\n    - `stratum`: L1\n    - `supersedes`: a b\n",
            ],
        );
        made(fs::write(&self.prefs, format!("{}\n## Last\n\n{bad}", self.file)))?;
        let before = made(fs::read(&self.log))?;
        let options = BablFProposeOptions {
            repo_path: Self::repo()?,
            signal_log: Some(self.log_name.clone()),
            preferences: Some(self.prefs_name.clone()),
            commit_oid: Some(oid("e")?),
            record_mode: BablFRecordMode::AppendToLog,
            format: OutputFormat::Json,
        };
        let refused = self.on_file(&BablFCommand::Propose(options));
        check(
            matches!(refused, Err(RunnerError::InvalidConfig { field: "preferences", .. })),
            "babl_commands_damaged_preferences",
        )?;
        let after = made(fs::read(&self.log))?;
        check(before.starts_with(&after), "babl_commands_damage_wrote")?;
        self.check_logs(&after)?;
        self.report.damaged += 1;
        made(fs::write(&self.prefs, &self.file))
    }
}

pub(crate) fn run_babl_commands_chaos(seed: u64) -> Result<BablCommandReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x3f86_a1d9_5c02_e74b);
    let mut world = World::new(&mut rng)?;
    for _ in 0..STEPS {
        if rng.chance_percent(10) {
            world.tear(&mut rng)?;
        }
        match rng.next_usize_below(20) {
            0..=6 => {
                with_sync(Rc::new(|_: &fs::File| Ok(())), || world.signal(&mut rng))?;
            }
            7 => world.damage(&mut rng)?,
            8 | 9 => world.run_with_failed_sync(&mut rng)?,
            _ => world.run(&mut rng)?,
        }
    }
    Ok(world.report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-54`).
#[test]
fn babl_f_does_the_same_on_a_file_and_in_memory() {
    let mut total = BablCommandReport::default();
    for seed in 1..=60 {
        let ran = run_babl_commands_chaos(seed);
        assert!(ran.is_ok(), "babl commands seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        total.ruled += ran.ruled;
        total.refused += ran.refused;
        total.proposed += ran.proposed;
        total.moved_rules += ran.moved_rules;
        total.torn += ran.torn;
        total.damaged += ran.damaged;
        total.failed_syncs += ran.failed_syncs;
    }
    assert!(total.ruled > 0 && total.refused > 0 && total.proposed > 0, "{total:?}");
    assert!(total.failed_syncs > 0, "{total:?}");
    assert!(total.moved_rules > 0 && total.torn > 0 && total.damaged > 0, "{total:?}");
}
