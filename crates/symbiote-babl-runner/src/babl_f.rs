//! CLI orchestration for `sym babl-f <report|propose|decide>`.
//!
//! Reads append-only `FormatVersion::V1` `babl-f` JSONL signal logs and
//! optional residual-preference Markdown files (`spec/PREFERENCES.md`), runs
//! `symbiote-babl`'s pure deterministic clustering, prevention-ladder routing,
//! alignment ranking, Orthogonal Challenges extraction, and cross-preference
//! compaction analysis, and records validated proposals or human rulings back
//! into the causal signal log with explicit fsync durability.

use core::sync::atomic::AtomicBool;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io;
use std::path::Path;

use symbiote_adapter_cli::{CliTimeoutSecs, ProcessRunner};
use symbiote_babl::{
    AffectedCrates, ClaimStatus, CompactionProposal, FormatVersion, GitOid, HumanVerdict,
    LinkedTags, MutationExitCheck, OrthogonalChallenge, PreferenceAlignmentFinding, PreferenceRule,
    PreferenceStatus, PreventionLayer, PromotionPlan, PromotionProposal, PromotionReport,
    RationaleText, RetirementGateStatus, RuleId, RulingRequest, SignalBody, SignalEvent, SignalLog,
    SignalSummary, TradeOffCaseStudy, WorkStratum, analyze_signal_log, apply_human_ruling,
    plan_promotions,
};
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_runtime::sync_probe::{sync_data, truncate_and_sync_file};
use symbiote_runtime::{
    ClockPort, FALLBACK_COMMIT_OID_HEX, MAX_BABL_SIGNAL_LINE_BYTES, SignalLogStore, TempIdPort,
    decode_babl_signal_record, encode_babl_signal_record,
};

use crate::backtest::{
    BablFBacktestOptions, BablFBacktestOutput, execute_babl_f_backtest_with_ports_and_interrupt,
};
use crate::error::{RunnerError, check_optional_interrupt};
use crate::review::{PreferencesPath, SignalLogPath};
use crate::types::{
    ExclusiveFileGuard, LockedAppendOps, LockedAppendResult, LockedTailRepairOps, OutputFormat,
    append_locked_file, committed_jsonl_prefix_utf8, lock_signal_log_file,
    read_and_repair_locked_jsonl, read_locked_jsonl_prefix, write_locked_bytes,
};
#[cfg(verus_keep_ghost)]
use crate::watch::WATCH_PRODUCER_ID;
use crate::watch::{
    DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS, SignalLogRecord as WatchSignalLogRecord, WatchRepoPath,
    resolve_signal_log_path_with_interrupt,
};

verin::verus! {
    /// Dedicated `EventId` producer identifier when importing bare `sym review` signals (`12`).
    pub const BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID: u16 = 12;

    /// Dedicated `EventId` producer identifier for synthesized `sym babl-f propose` events (`13`).
    pub const BABLF_PROPOSAL_PRODUCER_ID: u16 = 13;

    /// Dedicated `EventId` producer identifier for `sym babl-f decide` human rulings (`14`).
    pub const BABLF_HUMAN_RULING_PRODUCER_ID: u16 = 14;

    /// Dedicated `EventId` producer identifier for `sym babl-f backtest` observations (`15`).
    pub const BABLF_BACKTEST_PRODUCER_ID: u16 = 15;

    /// Formal proof that `babl-f` CLI producer identifiers are non-zero, pairwise
    /// distinct, and disjoint from watch (`7`), soft-limit (`10`), and run-plan
    /// telemetry (`11`) producer identifiers.
    pub(crate) proof fn lemma_babl_f_producer_ids_distinct_and_nonzero()
        ensures
            BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID >= 1,
            BABLF_PROPOSAL_PRODUCER_ID >= 1,
            BABLF_HUMAN_RULING_PRODUCER_ID >= 1,
            BABLF_BACKTEST_PRODUCER_ID >= 1,
            BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID != BABLF_PROPOSAL_PRODUCER_ID,
            BABLF_PROPOSAL_PRODUCER_ID != BABLF_HUMAN_RULING_PRODUCER_ID,
            BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID != BABLF_HUMAN_RULING_PRODUCER_ID,
            BABLF_BACKTEST_PRODUCER_ID != BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID,
            BABLF_BACKTEST_PRODUCER_ID != BABLF_PROPOSAL_PRODUCER_ID,
            BABLF_BACKTEST_PRODUCER_ID != BABLF_HUMAN_RULING_PRODUCER_ID,
            BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID != WATCH_PRODUCER_ID,
            BABLF_PROPOSAL_PRODUCER_ID != WATCH_PRODUCER_ID,
            BABLF_HUMAN_RULING_PRODUCER_ID != WATCH_PRODUCER_ID,
            BABLF_BACKTEST_PRODUCER_ID != WATCH_PRODUCER_ID,
            BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID != 10u16,
            BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID != 11u16,
            BABLF_BACKTEST_PRODUCER_ID != 10u16,
            BABLF_BACKTEST_PRODUCER_ID != 11u16,
    {
    }
}

/// Closed four-variant subcommand selector for `sym babl-f`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BablFSubcommand {
    /// Inspect signal clusters, preference alignment, and orthogonal challenges read-only.
    #[verin(wire = "report")]
    Report,
    /// Rank promotion and compaction proposals with optional append-only log recording.
    #[verin(wire = "propose")]
    Propose,
    /// Record an explicit human ruling and preference supersession into the causal log.
    #[verin(wire = "decide")]
    Decide,
    /// Backtest a candidate detector against `<fix-commit>~1` and `<fix-commit>` in detached worktrees.
    #[verin(wire = "backtest")]
    Backtest,
}

/// Closed two-state persistence mode for `sym babl-f propose`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BablFRecordMode {
    /// Fail-closed read-only planning without writing to `--signal-log` (default).
    #[default]
    #[verin(wire = "dry_run")]
    DryRun,
    /// Append newly synthesized `Proposed` signals durably to `--signal-log`.
    #[verin(wire = "append_to_log")]
    AppendToLog,
}

verin::verus! {
    impl BablFRecordMode {
        /// Return `true` iff this mode appends synthesized proposals to the signal log.
        #[inline]
        #[must_use]
        pub const fn writes_to_log(self) -> (out: bool)
            ensures
                out <==> self == Self::AppendToLog,
        {
            matches!(self, Self::AppendToLog)
        }
    }
}

/// Validated options for `sym babl-f report`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BablFReportOptions {
    /// Local Git repository path used when `--signal-log` is omitted (default `"."`).
    pub repo_path: WatchRepoPath,
    /// Optional explicit path to the append-only `babl-f` JSONL causal signal log.
    pub signal_log: Option<SignalLogPath>,
    /// Optional path to a residual-preferences Markdown file (`spec/PREFERENCES.md`).
    pub preferences: Option<PreferencesPath>,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// Validated options for `sym babl-f propose`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BablFProposeOptions {
    /// Local Git repository path used when `--signal-log` is omitted (default `"."`).
    pub repo_path: WatchRepoPath,
    /// Optional explicit path to the append-only `babl-f` JSONL causal signal log.
    pub signal_log: Option<SignalLogPath>,
    /// Optional path to a residual-preferences Markdown file (`spec/PREFERENCES.md`).
    pub preferences: Option<PreferencesPath>,
    /// Optional explicit commit OID stamped on emitted proposals.
    pub commit_oid: Option<GitOid>,
    /// Whether synthesized proposals are appended durably (`AppendToLog`) or read-only (`DryRun`).
    pub record_mode: BablFRecordMode,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// Validated trade-off case study input captured from `sym babl-f decide` flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BablFTradeOffInput {
    /// Prevailing [`RuleId`].
    pub winning_rule: RuleId,
    /// Distinct yielding [`RuleId`].
    pub yielding_rule: RuleId,
    /// Rationale explaining why `winning_rule` prevailed.
    pub why: RationaleText,
    /// Bounded situational context for the trade-off.
    pub context: RationaleText,
}

/// Validated options for `sym babl-f decide`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BablFDecideOptions {
    /// Local Git repository path used when `--signal-log` is omitted (default `"."`).
    pub repo_path: WatchRepoPath,
    /// Optional explicit path to the append-only `babl-f` JSONL causal signal log.
    pub signal_log: Option<SignalLogPath>,
    /// Causal parent [`EventId`] targeted by this human ruling.
    pub target_event: EventId,
    /// Explicit [`HumanVerdict`] selected by the repository owner.
    pub verdict: HumanVerdict,
    /// Bounded human rationale explaining the ruling.
    pub rationale: RationaleText,
    /// Optional path to a residual-preferences Markdown file (`spec/PREFERENCES.md`).
    pub preferences: Option<PreferencesPath>,
    /// Optional explicit commit OID stamped on the emitted human ruling.
    pub commit_oid: Option<GitOid>,
    /// Optional older [`RuleId`] superseded or retired by this ruling.
    pub supersedes_rule: Option<RuleId>,
    /// Optional trade-off case study captured alongside the ruling.
    pub trade_off: Option<BablFTradeOffInput>,
    /// Optional mutation-exit-check evidence gating retirement acceptance.
    pub retirement_gate: Option<MutationExitCheck>,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// Validated `sym babl-f` subcommand dispatch payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BablFCommand {
    /// Execute `sym babl-f report`.
    Report(BablFReportOptions),
    /// Execute `sym babl-f propose`.
    Propose(BablFProposeOptions),
    /// Execute `sym babl-f decide`.
    Decide(Box<BablFDecideOptions>),
    /// Execute `sym babl-f backtest`.
    Backtest(Box<BablFBacktestOptions>),
}

impl BablFCommand {
    /// Return the configured [`OutputFormat`] for this `babl-f` command.
    #[inline]
    #[must_use]
    pub const fn format(&self) -> OutputFormat {
        match self {
            Self::Report(opts) => opts.format,
            Self::Propose(opts) => opts.format,
            Self::Decide(opts) => opts.format,
            Self::Backtest(opts) => opts.format,
        }
    }
}

/// Summary counts of preference lifecycle states after replaying the causal log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BablFPreferenceCounts {
    /// Number of active preference rules governing alignment ranking.
    pub active: usize,
    /// Number of contested preference rules under active tension.
    pub contested: usize,
    /// Number of superseded preference rules.
    pub superseded: usize,
    /// Number of retired preference rules.
    pub retired: usize,
}

impl BablFPreferenceCounts {
    /// Count preference rules by [`PreferenceStatus`].
    #[must_use]
    pub fn from_rules(rules: &[PreferenceRule]) -> Self {
        let mut counts = Self { active: 0, contested: 0, superseded: 0, retired: 0 };
        for rule in rules {
            match rule.status {
                PreferenceStatus::Active => counts.active += 1,
                PreferenceStatus::Contested => counts.contested += 1,
                PreferenceStatus::Superseded => counts.superseded += 1,
                PreferenceStatus::Retired => counts.retired += 1,
            }
        }
        counts
    }
}

/// Observable output produced by `sym babl-f report`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BablFReportOutput {
    /// Inspected signal log path.
    pub signal_log: SignalLogPath,
    /// Preference lifecycle counts across the resolved preference union.
    pub preference_counts: BablFPreferenceCounts,
    /// Deterministic analysis report from `symbiote-babl`.
    pub report: PromotionReport,
}

/// Observable output produced by `sym babl-f propose`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BablFProposeOutput {
    /// Inspected or updated signal log path.
    pub signal_log: SignalLogPath,
    /// Commit OID linked to synthesized proposal signals.
    pub commit_oid: GitOid,
    /// Persistence mode (`DryRun` or `AppendToLog`).
    pub record_mode: BablFRecordMode,
    /// Newly recorded causal `EventId`s appended when `record_mode == AppendToLog`.
    pub recorded_event_ids: Vec<EventId>,
    /// Complete promotion plan from `symbiote-babl`.
    pub plan: PromotionPlan,
}

/// Observable output produced by `sym babl-f decide`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BablFDecideOutput {
    /// Updated signal log path.
    pub signal_log: SignalLogPath,
    /// Newly admitted human ruling [`EventId`].
    pub event_id: EventId,
    /// Causal parent [`EventId`] ruled on.
    pub target_event: EventId,
    /// Applied [`HumanVerdict`].
    pub verdict: HumanVerdict,
    /// Effective [`ClaimStatus`] prior to this ruling.
    pub prior_status: ClaimStatus,
    /// Resulting [`ClaimStatus`] recorded on the ruling.
    pub resulting_status: ClaimStatus,
    /// Verified [`RetirementGateStatus`] when retirement evidence accompanied the ruling.
    pub retirement_gate_status: Option<RetirementGateStatus>,
    /// Preference rules transitioned by this ruling.
    pub transitioned_rules: Vec<(RuleId, PreferenceStatus)>,
    /// Admitted `HumanRuling` [`SignalEvent`].
    pub event: SignalEvent,
}

/// Unified output returned by [`execute_babl_f_with_ports`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BablFOutput {
    /// Output from `sym babl-f report`.
    Report(BablFReportOutput),
    /// Output from `sym babl-f propose`.
    Propose(BablFProposeOutput),
    /// Output from `sym babl-f decide`.
    Decide(BablFDecideOutput),
    /// Output from `sym babl-f backtest`.
    Backtest(Box<BablFBacktestOutput>),
}

/// Parse an `EventId` CLI argument in canonical `<producer>:<seq>` form (e.g. `7:2`).
///
/// # Errors
///
/// Returns an explanatory validation error if the separator is missing, either
/// component is not a positive integer, or `EventId` bounds fail.
pub fn parse_event_id_arg(raw: &str) -> Result<EventId, String> {
    let trimmed = raw.trim_ascii();
    let (prod_raw, seq_raw) = trimmed
        .split_once(':')
        .ok_or_else(|| "expected `<producer>:<seq>` (for example `10:1`)".to_owned())?;
    let producer: u16 = prod_raw
        .parse()
        .map_err(|_| format!("invalid producer `{prod_raw}`; expected 1..=65535"))?;
    let seq: u64 = seq_raw
        .parse()
        .map_err(|_| format!("invalid sequence `{seq_raw}`; expected positive u64"))?;
    EventId::try_new(producer, seq).map_err(|err| format!("invalid event id: {err:?}"))
}

/// Parse a [`HumanVerdict`] CLI argument accepting either short verb forms
/// (`accept`, `modify`, `supersede`, `reject`, `contest`, `defer`) or canonical
/// wire forms (`accepted`, `modified`, `superseded`, `rejected`, `contested`,
/// `deferred`).
///
/// # Errors
///
/// Returns an error string naming the accepted values on unknown input.
pub fn parse_human_verdict_arg(raw: &str) -> Result<HumanVerdict, String> {
    match raw.trim_ascii() {
        "accept" | "accepted" => Ok(HumanVerdict::Accepted),
        "modify" | "modified" => Ok(HumanVerdict::Modified),
        "supersede" | "superseded" => Ok(HumanVerdict::Superseded),
        "reject" | "rejected" => Ok(HumanVerdict::Rejected),
        "contest" | "contested" => Ok(HumanVerdict::Contested),
        "defer" | "deferred" => Ok(HumanVerdict::Deferred),
        _ => Err(
            "expected one of: accept, modify, supersede, reject, contest, defer (or accepted, modified, superseded, rejected, contested, deferred)"
                .to_owned(),
        ),
    }
}

fn babl_f_err(field: &'static str, detail: impl Into<String>) -> RunnerError {
    RunnerError::InvalidConfig { field, detail: detail.into() }
}

fn slugify_pref_id(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for ch in raw.chars() {
        if out.len() >= 96 {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        let _ = out.pop();
    }
    if out.is_empty() { "rule".to_owned() } else { out }
}

fn parse_stratum_bullet(raw: &str) -> Option<WorkStratum> {
    let cleaned = raw.trim().trim_matches('`').trim_end_matches('.');
    let token = cleaned.split_ascii_whitespace().next()?;
    WorkStratum::parse(token.trim_matches('`')).ok()
}

fn infer_layer_from_owner(owner: &str) -> PreventionLayer {
    let lower = owner.to_ascii_lowercase();
    if ["type", "verin"].iter().any(|kw| lower.contains(kw)) {
        PreventionLayer::TypeShape
    } else if ["verus", "proof"].iter().any(|kw| lower.contains(kw)) {
        PreventionLayer::BoundaryProof
    } else if ["clippy", "xtask verify", "deny", "docs"].iter().any(|kw| lower.contains(kw)) {
        PreventionLayer::DeterministicTool
    } else if ["coverage", "rti", "dst", "test"].iter().any(|kw| lower.contains(kw)) {
        PreventionLayer::Evaluation
    } else {
        PreventionLayer::Guidance
    }
}

fn clean_bullet_value(raw: &str) -> &str {
    raw.trim().trim_end_matches('.').trim().trim_matches('`').trim()
}

fn build_parsed_preference_rule(
    line_no: usize,
    first: &str,
    rest: &[&str],
) -> Result<PreferenceRule, RunnerError> {
    let body = first[2..].trim();
    let title_str = body
        .strip_prefix("**")
        .and_then(|tail| tail.split_once("**"))
        .map_or(body, |(t, _)| t.trim_end_matches(':').trim());

    let mut stratum: Option<WorkStratum> = None;
    let mut explicit_id: Option<String> = None;
    let mut explicit_layer: Option<PreventionLayer> = None;
    let mut owner_text = String::new();
    let mut explicit_topic: Option<RuleId> = None;
    let mut supersedes_rule: Option<RuleId> = None;

    for line in rest {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("- `stratum`:") {
            stratum = parse_stratum_bullet(val);
        } else if let Some(val) = trimmed.strip_prefix("- `id`:") {
            explicit_id = Some(clean_bullet_value(val).to_owned());
        } else if let Some(val) = trimmed.strip_prefix("- `enforcement_owner`:") {
            owner_text.push_str(val.trim());
        } else if let Some(val) = trimmed.strip_prefix("- `layer`:") {
            let cleaned = clean_bullet_value(val);
            let parsed = PreventionLayer::parse(cleaned).map_err(|_| {
                babl_f_err("preferences", format!("invalid `layer` `{cleaned}` at line {line_no}"))
            })?;
            explicit_layer = Some(parsed);
        } else if let Some(val) = trimmed.strip_prefix("- `topic`:") {
            let cleaned = clean_bullet_value(val);
            let parsed = RuleId::try_new(cleaned.to_owned())
                .map_err(|err| babl_f_err("preferences", format!("line {line_no}: {err}")))?;
            explicit_topic = Some(parsed);
        } else if let Some(val) = trimmed.strip_prefix("- `supersedes`:") {
            let cleaned = clean_bullet_value(val);
            let parsed = RuleId::try_new(cleaned.to_owned())
                .map_err(|err| babl_f_err("preferences", format!("line {line_no}: {err}")))?;
            supersedes_rule = Some(parsed);
        }
    }

    let stratum = stratum.ok_or_else(|| {
        babl_f_err(
            "preferences",
            format!("preference `{title_str}` at line {line_no} lacks valid `- `stratum`:`"),
        )
    })?;
    let raw_rule_id =
        explicit_id.unwrap_or_else(|| format!("local:{}", slugify_pref_id(title_str)));
    let rule_id = RuleId::try_new(raw_rule_id)
        .map_err(|err| babl_f_err("preferences", format!("line {line_no}: {err}")))?;
    let title_bounded: String = title_str.chars().take(512).collect();
    let title = SignalSummary::try_new(title_bounded)
        .map_err(|err| babl_f_err("preferences", err.to_string()))?;
    let layer = explicit_layer.unwrap_or_else(|| infer_layer_from_owner(&owner_text));
    let topic = explicit_topic.unwrap_or_else(|| rule_id.clone());

    Ok(PreferenceRule {
        rule_id,
        title,
        stratum,
        layer,
        status: PreferenceStatus::Active,
        topic,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        supersedes_rule,
    })
}

/// Parse residual preferences Markdown (`spec/PREFERENCES.md`) into pure
/// `symbiote-babl` [`PreferenceRule`] entries fail-closed.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when any preference bullet lacks a
/// valid `- `stratum`:` field or specifies an invalid `id`, `layer`, `topic`, or
/// `supersedes` identifier.
pub fn parse_babl_f_preferences_markdown(
    markdown: &str,
) -> Result<Vec<PreferenceRule>, RunnerError> {
    let mut in_section = false;
    let mut in_fence = false;
    let mut raw_entries: Vec<(usize, &str, Vec<&str>)> = Vec::new();
    let mut current: Option<(usize, &str, Vec<&str>)> = None;

    for (idx, line) in markdown.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        if line.starts_with("## ") {
            if let Some(entry) = current.take() {
                raw_entries.push(entry);
            }
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        if line.starts_with("- ") || line.starts_with("* ") {
            if let Some(entry) = current.take() {
                raw_entries.push(entry);
            }
            current = Some((idx + 1, line, Vec::new()));
        } else if let Some((_, _, ref mut rest)) = current {
            rest.push(line);
        }
    }
    if let Some(entry) = current.take() {
        raw_entries.push(entry);
    }

    let mut rules = Vec::with_capacity(raw_entries.len());
    for (line_no, first, rest) in raw_entries {
        rules.push(build_parsed_preference_rule(line_no, first, &rest)?);
    }
    Ok(rules)
}

/// Map of producer IDs to their latest `(seq, EventId)` heads.
pub type ProducerHeads = BTreeMap<u16, (u64, EventId)>;

enum DecodedSignalLine {
    BablRecord { event_id: EventId, expected_depth: u16, event: SignalEvent },
    WatchRecord(Box<WatchSignalLogRecord>),
    BareReviewEvent { event_id: EventId, event: SignalEvent },
}

/// Replayed contents of a shared `babl-f` / `sym watch` / `sym review` JSONL signal log.
pub(crate) struct ReplayedSharedSignalLog {
    pub(crate) watch_records: Vec<WatchSignalLogRecord>,
    pub(crate) log: SignalLog,
    pub(crate) heads: ProducerHeads,
}

fn decode_shared_signal_line(
    raw_line: &str,
    line_no: usize,
    import_seq: &mut u64,
) -> Result<DecodedSignalLine, RunnerError> {
    if let Ok(rec) = decode_babl_signal_record(raw_line, line_no) {
        return Ok(DecodedSignalLine::BablRecord {
            event_id: rec.event_id(),
            expected_depth: rec.depth().as_u16(),
            event: rec.event().clone(),
        });
    }
    if let Ok(watch_rec) = serde_json::from_str::<WatchSignalLogRecord>(raw_line) {
        return Ok(DecodedSignalLine::WatchRecord(Box::new(watch_rec)));
    }
    if let Ok(event) = serde_json::from_str::<SignalEvent>(raw_line) {
        let seq = *import_seq;
        *import_seq = seq.saturating_add(1);
        let id = EventId::try_new(BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, seq)
            .map_err(|err| babl_f_err("signal_log", format!("line {line_no}: {err:?}")))?;
        return Ok(DecodedSignalLine::BareReviewEvent { event_id: id, event });
    }
    Err(babl_f_err(
        "signal_log",
        format!(
            "line {line_no} failed babl-f/watch signal log decoding (unsupported version, unknown field, or invariant violation)"
        ),
    ))
}

/// Decode one JSONL line from a `babl-f`, `sym watch`, or `sym review` signal log.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] on unsupported version, unknown field,
/// or domain invariant violation.
pub fn decode_signal_line(
    raw_line: &str,
    line_no: usize,
    import_seq: &mut u64,
) -> Result<(EventId, Option<u16>, SignalEvent), RunnerError> {
    match decode_shared_signal_line(raw_line, line_no, import_seq)? {
        DecodedSignalLine::BablRecord { event_id, expected_depth, event } => {
            Ok((event_id, Some(expected_depth), event))
        }
        DecodedSignalLine::WatchRecord(watch_rec) => {
            Ok((watch_rec.event_id, None, watch_rec.event))
        }
        DecodedSignalLine::BareReviewEvent { event_id, event } => Ok((event_id, None, event)),
    }
}

/// Replay a shared `babl-f` / `sym watch` / `sym review` JSONL string into
/// watch records, a full-capacity causal [`SignalLog`], and per-producer heads
/// fail-closed.
pub(crate) fn replay_shared_signal_log_str(
    content: &str,
) -> Result<ReplayedSharedSignalLog, RunnerError> {
    let mut watch_records = Vec::new();
    let mut log = SignalLog::new(EventCapacity::MAX, EventCapacity::MAX);
    let mut heads: ProducerHeads = BTreeMap::new();
    let mut import_seq = 1u64;

    for (idx, raw_line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if raw_line.trim().is_empty() {
            continue;
        }
        if raw_line.len() > MAX_BABL_SIGNAL_LINE_BYTES {
            return Err(babl_f_err(
                "signal_log",
                format!("line {line_no} exceeds maximum {MAX_BABL_SIGNAL_LINE_BYTES} bytes"),
            ));
        }
        let decoded = decode_shared_signal_line(raw_line, line_no, &mut import_seq)?;
        let (event_id, expected_depth, event, maybe_watch_rec) = match decoded {
            DecodedSignalLine::BablRecord { event_id, expected_depth, event } => {
                (event_id, Some(expected_depth), event, None)
            }
            DecodedSignalLine::WatchRecord(watch_rec) => {
                let id = watch_rec.event_id;
                let event = watch_rec.event.clone();
                (id, None, event, Some(*watch_rec))
            }
            DecodedSignalLine::BareReviewEvent { event_id, event } => (event_id, None, event, None),
        };
        let accepted = log.admit(event_id, event).map_err(|refusal| {
            babl_f_err(
                "signal_log",
                format!("line {line_no} causal admission refused: {refusal:?}"),
            )
        })?;
        if let Some(recorded_depth) = expected_depth
            && accepted.depth().as_u16() != recorded_depth
        {
            return Err(babl_f_err(
                "signal_log",
                format!(
                    "line {line_no} causal depth mismatch: recorded {recorded_depth}, computed {}",
                    accepted.depth().as_u16()
                ),
            ));
        }
        if let Some(watch_rec) = maybe_watch_rec {
            watch_records.push(watch_rec);
        }
        let admitted = accepted.id();
        let _ = heads.insert(*admitted.producer(), (*admitted.seq(), admitted));
    }

    Ok(ReplayedSharedSignalLog { watch_records, log, heads })
}

/// Replay a `babl-f` JSONL string into a validated causal [`SignalLog`] and
/// per-producer monotonic sequence heads fail-closed.
///
/// Accepts canonical `BablSignalLogRecord` lines (verifying recorded `depth`),
/// `sym watch` `SignalLogRecord` lines, and bare `sym review` `SignalEvent`
/// lines while rejecting unsupported `format_version` discriminators, unknown
/// fields, over-length lines, tampered causal depths, and causal violations.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] on any decoding or causal violation.
pub fn decode_babl_f_signal_log_str(
    content: &str,
) -> Result<(SignalLog, ProducerHeads), RunnerError> {
    let replayed = replay_shared_signal_log_str(content)?;
    Ok((replayed.log, replayed.heads))
}

/// Load and replay an append-only `babl-f` JSONL signal log file read-only from disk.
///
/// Ignores any uncommitted trailing line without a terminating `\n` without
/// mutating the file, while failing closed on any damaged `\n`-terminated line.
/// When `allow_missing` is `true` and `path` does not yet exist, returns an empty
/// [`SignalLog`] and empty [`ProducerHeads`].
///
/// # Errors
///
/// Returns [`RunnerError::Io`] on filesystem read failure (including missing
/// files when `allow_missing` is `false`) or [`RunnerError::InvalidConfig`] when
/// any committed `\n`-terminated line fails UTF-8, fail-closed decoding, or
/// causal admission.
pub fn load_babl_f_signal_log_file(
    path: &Path,
    allow_missing: bool,
) -> Result<(SignalLog, ProducerHeads), RunnerError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if allow_missing && err.kind() == io::ErrorKind::NotFound => {
            return Ok((
                SignalLog::new(EventCapacity::MAX, EventCapacity::MAX),
                ProducerHeads::new(),
            ));
        }
        Err(err) => {
            return Err(RunnerError::Io {
                operation: "read babl-f signal log",
                detail: err.to_string(),
            });
        }
    };
    let (committed, _) = committed_jsonl_prefix_utf8(&bytes, "signal_log")?;
    decode_babl_f_signal_log_str(committed)
}

fn load_signal_log_file(path: &SignalLogPath) -> Result<(SignalLog, ProducerHeads), RunnerError> {
    load_babl_f_signal_log_file(Path::new(path.as_str()), false)
}

fn load_optional_preferences(
    path: Option<&PreferencesPath>,
) -> Result<Vec<PreferenceRule>, RunnerError> {
    let Some(pref_path) = path else {
        return Ok(Vec::new());
    };
    let raw = fs::read_to_string(Path::new(pref_path.as_str())).map_err(|err| RunnerError::Io {
        operation: "read preferences file",
        detail: err.to_string(),
    })?;
    parse_babl_f_preferences_markdown(&raw)
}

/// Operation labels reported in [`RunnerError::Io`] for a [`LockedBablSignalLog`] session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LockedSignalLogOps {
    pub(crate) create_parent: &'static str,
    pub(crate) open: &'static str,
    pub(crate) lock: &'static str,
    pub(crate) read: &'static str,
    pub(crate) truncate_tail: &'static str,
    pub(crate) inspect: &'static str,
    pub(crate) write: &'static str,
    pub(crate) sync: &'static str,
    pub(crate) rollback: &'static str,
}

impl LockedSignalLogOps {
    pub(crate) const BABL_F: Self = Self {
        create_parent: "create babl-f signal log parent directory",
        open: "open babl-f signal log for append",
        lock: "lock babl-f signal log for append",
        read: "read babl-f signal log",
        truncate_tail: "truncate torn babl-f signal log tail",
        inspect: "inspect babl-f signal log length",
        write: "append babl-f signal log",
        sync: "sync babl-f signal log",
        rollback: "rollback babl-f signal log",
    };

    pub(crate) const WATCH: Self = Self {
        create_parent: "create signal log parent directory",
        open: "open watch signal log",
        lock: "lock watch signal log",
        read: "read watch signal log",
        truncate_tail: "truncate torn watch signal log tail",
        inspect: "inspect watch signal log length",
        write: "append watch signal log",
        sync: "sync watch signal log",
        rollback: "rollback watch signal log",
    };
}

/// Exclusively locked `babl-f` signal log session binding the held OS writer lock
/// to the replayed [`SignalLog`] and [`ProducerHeads`].
///
/// Acquires the exclusive writer lock before reading, decoding, allocating
/// producer sequence numbers, or appending. Any uncommitted torn trailing line
/// is truncated and synced only when the caller actually appends, so refused
/// validations or no-op invocations release the lock without mutating disk.
#[derive(Debug)]
pub(crate) struct LockedBablSignalLog {
    lock: ExclusiveFileGuard,
    ops: LockedSignalLogOps,
    log: SignalLog,
    heads: ProducerHeads,
    pending_torn_tail_len: Option<u64>,
}

impl LockedBablSignalLog {
    pub(crate) fn open(
        path: &Path,
        create_if_missing: bool,
        ops: LockedSignalLogOps,
    ) -> Result<Self, RunnerError> {
        if create_if_missing
            && let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
        {
            fs::create_dir_all(parent).map_err(|err| RunnerError::Io {
                operation: ops.create_parent,
                detail: err.to_string(),
            })?;
        }
        let file = OpenOptions::new()
            .create(create_if_missing)
            .read(true)
            .append(true)
            .open(path)
            .map_err(|err| RunnerError::Io { operation: ops.open, detail: err.to_string() })?;
        let mut lock = lock_signal_log_file(file, path, ops.lock)?;
        let ((log, heads), pending_torn_tail_len) = read_locked_jsonl_prefix(
            lock.file_mut(),
            "signal_log",
            ops.read,
            &mut decode_babl_f_signal_log_str,
        )?;
        Ok(Self { lock, ops, log, heads, pending_torn_tail_len })
    }

    pub(crate) const fn log(&self) -> &SignalLog {
        &self.log
    }

    pub(crate) const fn log_mut(&mut self) -> &mut SignalLog {
        &mut self.log
    }

    pub(crate) const fn heads(&self) -> &ProducerHeads {
        &self.heads
    }

    pub(crate) const fn parts_mut(&mut self) -> (&mut SignalLog, &mut ProducerHeads) {
        (&mut self.log, &mut self.heads)
    }

    pub(crate) fn append_lines_result_with_interrupt(
        &mut self,
        lines: &[&str],
        interrupt: Option<&AtomicBool>,
    ) -> Result<LockedAppendResult, RunnerError> {
        check_optional_interrupt(interrupt)?;
        if let Some(committed_len) = self.pending_torn_tail_len {
            let _ = truncate_and_sync_file(self.lock.file_mut(), committed_len)
                .and_then(|_| io::Seek::seek(self.lock.file_mut(), io::SeekFrom::End(0)))
                .map_err(|err| RunnerError::Io {
                    operation: self.ops.truncate_tail,
                    detail: err.to_string(),
                })?;
            self.pending_torn_tail_len = None;
            check_optional_interrupt(interrupt)?;
        }
        let total_cap: usize = lines.iter().map(|line| line.len() + 1).sum();
        let mut buf = String::with_capacity(total_cap);
        for line in lines {
            buf.push_str(line);
            buf.push('\n');
        }
        let write_op = self.ops.write;
        append_locked_file(
            self.lock.file_mut(),
            LockedAppendOps {
                inspect: self.ops.inspect,
                sync: self.ops.sync,
                rollback: self.ops.rollback,
            },
            &mut |f| write_locked_bytes(f, buf.as_bytes(), write_op),
            &mut sync_data,
        )
    }

    pub(crate) fn append_line_result(
        &mut self,
        line: &str,
    ) -> Result<LockedAppendResult, RunnerError> {
        self.append_lines_result_with_interrupt(&[line], None)
    }

    pub(crate) fn append_lines_if_not_interrupted(
        &mut self,
        lines: &[&str],
        interrupt: Option<&AtomicBool>,
    ) -> Result<(), RunnerError> {
        self.append_lines_result_with_interrupt(lines, interrupt)
            .and_then(LockedAppendResult::into_result)
    }
}

/// Durably append one single-writer-locked JSONL line with `sync_data` and
/// automatic truncation rollback on write or sync failure.
///
/// # Errors
///
/// Returns [`RunnerError::SignalLogLocked`] if another active writer holds the
/// exclusive lock, or [`RunnerError::Io`] if directory creation, file open, OS
/// locking, pre-append length inspection, write/sync, or rollback fails.
pub fn append_line_durably(path: &Path, line: &str) -> Result<(), RunnerError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|err| RunnerError::Io {
            operation: "create babl-f signal log parent directory",
            detail: err.to_string(),
        })?;
    }
    let file =
        OpenOptions::new().create(true).read(true).append(true).open(path).map_err(|err| {
            RunnerError::Io {
                operation: "open babl-f signal log for append",
                detail: err.to_string(),
            }
        })?;
    let mut lock = lock_signal_log_file(file, path, "lock babl-f signal log for append")?;
    drop(read_and_repair_locked_jsonl(
        lock.file_mut(),
        LockedTailRepairOps {
            read: "read babl-f signal log",
            truncate: "truncate torn babl-f signal log tail",
        },
    )?);
    let mut buf = String::with_capacity(line.len() + 1);
    buf.push_str(line);
    buf.push('\n');
    append_locked_file(
        lock.file_mut(),
        LockedAppendOps {
            inspect: "inspect babl-f signal log length",
            sync: "sync babl-f signal log",
            rollback: "rollback babl-f signal log",
        },
        &mut |f| write_locked_bytes(f, buf.as_bytes(), "append babl-f signal log"),
        &mut sync_data,
    )
    .and_then(LockedAppendResult::into_result)
}

/// Allocate the next monotonic [`EventId`] for `producer` from `heads`.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if `producer` is zero or overflows.
pub fn next_producer_event_id(
    heads: &ProducerHeads,
    producer: u16,
) -> Result<EventId, RunnerError> {
    let next_seq = heads.get(&producer).map_or(1, |(seq, _)| seq.saturating_add(1));
    EventId::try_new(producer, next_seq).map_err(|err| babl_f_err("signal_log", format!("{err:?}")))
}

/// Resolve the commit OID stamped on synthesized `babl-f propose` events.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] when neither an explicit OID, existing
/// log entry, nor valid fallback hex is available.
pub fn resolve_propose_commit_oid(
    explicit: Option<&GitOid>,
    log: &SignalLog,
    fallback_hex: Option<&str>,
) -> Result<GitOid, RunnerError> {
    if let Some(oid) = explicit {
        return Ok(oid.clone());
    }
    if let Some(last) = log.accepted().last() {
        return Ok(last.payload().commit_oid().clone());
    }
    fallback_hex
        .and_then(|raw| GitOid::try_new(raw).ok())
        .ok_or_else(|| babl_f_err("commit", "unable to resolve fallback commit OID"))
}

/// Admit a synthesized proposal event into `log` and return its `(EventId, JSON)` pair.
///
/// # Errors
///
/// Returns [`RunnerError::InvalidConfig`] if ID allocation or causal admission fails.
pub fn admit_and_encode_proposal_event(
    log: &mut SignalLog,
    heads: &mut ProducerHeads,
    event: SignalEvent,
) -> Result<(EventId, String), RunnerError> {
    let id = next_producer_event_id(heads, BABLF_PROPOSAL_PRODUCER_ID)?;
    let accepted = log
        .admit(id, event)
        .map_err(|refusal| babl_f_err("propose", format!("refused: {refusal:?}")))?;
    let encoded = encode_babl_signal_record(&accepted);
    let admitted_id = accepted.id();
    let _ = heads.insert(*admitted_id.producer(), (*admitted_id.seq(), admitted_id));
    Ok((admitted_id, encoded))
}

fn encode_ruling_record_json(event_id: EventId, depth: u16, event: &SignalEvent) -> String {
    serde_json::json!({
        "format_version": FormatVersion::V1,
        "event_id": event_id,
        "depth": depth,
        "event": event,
    })
    .to_string()
}

fn resolve_babl_f_signal_log(
    explicit: Option<&SignalLogPath>,
    repo_path: &WatchRepoPath,
    runner: &mut dyn ProcessRunner,
    interrupt: Option<&AtomicBool>,
) -> Result<SignalLogPath, RunnerError> {
    resolve_signal_log_path_with_interrupt(
        explicit,
        runner,
        repo_path,
        CliTimeoutSecs::const_new::<DEFAULT_GIT_DISCOVERY_TIMEOUT_SECS>(),
        interrupt,
    )
}

fn execute_babl_f_report_with_interrupt(
    opts: &BablFReportOptions,
    runner: &mut dyn ProcessRunner,
    interrupt: Option<&AtomicBool>,
) -> Result<BablFReportOutput, RunnerError> {
    check_optional_interrupt(interrupt)?;
    let signal_log =
        resolve_babl_f_signal_log(opts.signal_log.as_ref(), &opts.repo_path, runner, interrupt)?;
    let (log, _) = load_signal_log_file(&signal_log)?;
    let prefs = load_optional_preferences(opts.preferences.as_ref())?;
    let report = analyze_signal_log(&log, &prefs);
    let preference_counts = BablFPreferenceCounts::from_rules(&report.preferences);
    check_optional_interrupt(interrupt).map(|()| BablFReportOutput {
        signal_log,
        preference_counts,
        report,
    })
}

/// Execute `sym babl-f report`: read the causal signal log (defaulting to the
/// repository common Git directory when `--signal-log` is omitted) and optional
/// preferences file, emitting clusters, resolved preference states, alignment
/// findings, compaction proposals, and orthogonal challenges read-only.
///
/// # Errors
///
/// Returns [`RunnerError`] if resolving, reading, or validating the signal log or
/// preferences fails.
pub fn execute_babl_f_report(
    opts: &BablFReportOptions,
    runner: &mut dyn ProcessRunner,
) -> Result<BablFReportOutput, RunnerError> {
    execute_babl_f_report_with_interrupt(opts, runner, None)
}

fn proposal_already_recorded(log: &SignalLog, proposal: &PromotionProposal) -> bool {
    if proposal.cluster_id.as_str() == proposal.proposal.rule_id().as_str() {
        // Backtest promotion proposals are already gated by `plan_promotions`
        // via `check_backtest_proposal_eligibility`.
        return false;
    }
    log.accepted().iter().any(|accepted| match accepted.payload().body() {
        SignalBody::Proposal(existing) => existing.rule_id() == proposal.proposal.rule_id(),
        _ => false,
    })
}

/// Execute `sym babl-f propose` with an explicit fallback commit OID hex string.
///
/// In [`BablFRecordMode::DryRun`], reads the signal log strictly read-only
/// without acquiring a writer lock or mutating the file. In
/// [`BablFRecordMode::AppendToLog`], acquires the exclusive writer lock before
/// reading, planning, allocating producer sequence numbers, repairing any torn
/// trailing line, and appending new proposals durably under that single lock.
///
/// # Errors
///
/// Returns [`RunnerError::SignalLogLocked`] if recording contends with another
/// active writer, or [`RunnerError`] if resolving, reading, validating,
/// admitting, or syncing fails.
fn execute_babl_f_propose_with_fallback_and_interrupt(
    opts: &BablFProposeOptions,
    runner: &mut dyn ProcessRunner,
    fallback_hex: Option<&str>,
    interrupt: Option<&AtomicBool>,
) -> Result<BablFProposeOutput, RunnerError> {
    check_optional_interrupt(interrupt)?;
    let signal_log =
        resolve_babl_f_signal_log(opts.signal_log.as_ref(), &opts.repo_path, runner, interrupt)?;
    let mut recorded_event_ids = Vec::new();

    if opts.record_mode.writes_to_log() {
        let mut locked = LockedBablSignalLog::open(
            Path::new(signal_log.as_str()),
            false,
            LockedSignalLogOps::BABL_F,
        )?;
        let prefs = load_optional_preferences(opts.preferences.as_ref())?;
        let commit_oid =
            resolve_propose_commit_oid(opts.commit_oid.as_ref(), locked.log(), fallback_hex)?;
        let plan = plan_promotions(locked.log(), &prefs);
        let pending_events: Vec<SignalEvent> = plan
            .proposals
            .iter()
            .filter(|proposal| !proposal_already_recorded(locked.log(), proposal))
            .filter_map(|proposal| proposal.to_signal_event(commit_oid.clone()).ok())
            .collect();
        let mut encoded_lines = Vec::with_capacity(pending_events.len());
        for event in pending_events {
            let (log_mut, heads_mut) = locked.parts_mut();
            let (admitted_id, encoded) =
                admit_and_encode_proposal_event(log_mut, heads_mut, event)?;
            encoded_lines.push(encoded);
            recorded_event_ids.push(admitted_id);
        }
        if !encoded_lines.is_empty() {
            let line_refs: Vec<&str> = encoded_lines.iter().map(String::as_str).collect();
            locked.append_lines_if_not_interrupted(&line_refs, interrupt)?;
        }
        let final_interrupt = if encoded_lines.is_empty() { interrupt } else { None };
        return check_optional_interrupt(final_interrupt).map(|()| BablFProposeOutput {
            signal_log,
            commit_oid,
            record_mode: opts.record_mode,
            recorded_event_ids,
            plan,
        });
    }

    let (log, _) = load_signal_log_file(&signal_log)?;
    let prefs = load_optional_preferences(opts.preferences.as_ref())?;
    let commit_oid = resolve_propose_commit_oid(opts.commit_oid.as_ref(), &log, fallback_hex)?;
    let plan = plan_promotions(&log, &prefs);

    check_optional_interrupt(interrupt).map(|()| BablFProposeOutput {
        signal_log,
        commit_oid,
        record_mode: opts.record_mode,
        recorded_event_ids,
        plan,
    })
}

/// Execute `sym babl-f propose` with an explicit fallback commit OID hex string.
///
/// In [`BablFRecordMode::DryRun`], reads the signal log strictly read-only
/// without acquiring a writer lock or mutating the file. In
/// [`BablFRecordMode::AppendToLog`], acquires the exclusive writer lock before
/// reading, planning, allocating producer sequence numbers, repairing any torn
/// trailing line, and appending new proposals durably under that single lock.
///
/// # Errors
///
/// Returns [`RunnerError::SignalLogLocked`] if recording contends with another
/// active writer, or [`RunnerError`] if resolving, reading, validating,
/// admitting, or syncing fails.
pub fn execute_babl_f_propose_with_fallback(
    opts: &BablFProposeOptions,
    runner: &mut dyn ProcessRunner,
    fallback_hex: Option<&str>,
) -> Result<BablFProposeOutput, RunnerError> {
    execute_babl_f_propose_with_fallback_and_interrupt(opts, runner, fallback_hex, None)
}

/// Execute `sym babl-f propose`: rank promotion proposals alongside the
/// dedicated Orthogonal Challenges lane and paired compaction proposals,
/// optionally appending newly synthesized `Proposed` signals durably when
/// `record_mode == BablFRecordMode::AppendToLog`.
///
/// # Errors
///
/// Returns [`RunnerError`] if resolving, reading, validating, admitting, or
/// syncing fails.
pub fn execute_babl_f_propose(
    opts: &BablFProposeOptions,
    runner: &mut dyn ProcessRunner,
) -> Result<BablFProposeOutput, RunnerError> {
    execute_babl_f_propose_with_fallback(opts, runner, Some(FALLBACK_COMMIT_OID_HEX))
}

/// Execute `sym babl-f decide`: acquire the exclusive writer lock on
/// `--signal-log` first, then read and replay the log, validate causal parent
/// linkage, `ClaimStatus` transitions, optional trade-off case study,
/// preference supersession, and retirement mutation exit gate, allocate the
/// next monotonic ruling sequence number, and durably append the `HumanRuling`
/// signal under that same held exclusive lock.
///
/// # Errors
///
/// Returns [`RunnerError::SignalLogLocked`] if another active writer already
/// holds the exclusive lock, or [`RunnerError`] fail-closed without mutating
/// `--signal-log` if resolution, target lookup, lifecycle transition, trade-off
/// validation, preference transition, retirement gate, or file persistence fails.
fn execute_babl_f_decide_with_interrupt(
    opts: &BablFDecideOptions,
    runner: &mut dyn ProcessRunner,
    interrupt: Option<&AtomicBool>,
) -> Result<BablFDecideOutput, RunnerError> {
    check_optional_interrupt(interrupt)?;
    let signal_log =
        resolve_babl_f_signal_log(opts.signal_log.as_ref(), &opts.repo_path, runner, interrupt)?;
    let mut locked = LockedBablSignalLog::open(
        Path::new(signal_log.as_str()),
        false,
        LockedSignalLogOps::BABL_F,
    )?;
    let raw_prefs = load_optional_preferences(opts.preferences.as_ref())?;
    let mut resolved_prefs = symbiote_babl::resolve_preference_states(&raw_prefs, locked.log());

    let target = locked.log().get(opts.target_event).ok_or_else(|| {
        babl_f_err("target", format!("unknown target event `{}` in signal log", opts.target_event))
    })?;
    let target_stratum = target.payload().stratum();
    let target_depth = target.depth().as_u16();
    let commit_oid =
        opts.commit_oid.clone().unwrap_or_else(|| target.payload().commit_oid().clone());

    let trade_off = match &opts.trade_off {
        Some(input) => Some(
            TradeOffCaseStudy::try_new(
                input.winning_rule.clone(),
                input.yielding_rule.clone(),
                target_stratum,
                input.why.clone(),
                input.context.clone(),
            )
            .map_err(|err| babl_f_err("trade_off", err.to_string()))?,
        ),
        None => None,
    };

    let event_id = next_producer_event_id(locked.heads(), BABLF_HUMAN_RULING_PRODUCER_ID)?;
    let outcome = apply_human_ruling(
        locked.log_mut(),
        &mut resolved_prefs,
        RulingRequest {
            event_id,
            target_event: opts.target_event,
            verdict: opts.verdict,
            commit_oid,
            rationale: opts.rationale.clone(),
            trade_off,
            supersedes_rule: opts.supersedes_rule.clone(),
            retirement_gate: opts.retirement_gate.clone(),
        },
    )
    .map_err(|err| babl_f_err("decide", err.to_string()))?;

    let encoded = encode_ruling_record_json(
        outcome.accepted_event_id,
        target_depth.saturating_add(1),
        &outcome.event,
    );
    locked.append_lines_if_not_interrupted(&[encoded.as_str()], interrupt)?;

    Ok(BablFDecideOutput {
        signal_log,
        event_id: outcome.accepted_event_id,
        target_event: outcome.target_event,
        verdict: outcome.verdict,
        prior_status: outcome.prior_status,
        resulting_status: outcome.resulting_status,
        retirement_gate_status: outcome.retirement_gate_status,
        transitioned_rules: outcome.transitioned_rules,
        event: outcome.event,
    })
}

/// Execute `sym babl-f decide`: acquire the exclusive writer lock on
/// `--signal-log` first, then read and replay the log, validate causal parent
/// linkage, `ClaimStatus` transitions, optional trade-off case study,
/// preference supersession, and retirement mutation exit gate, allocate the
/// next monotonic ruling sequence number, and durably append the `HumanRuling`
/// signal under that same held exclusive lock.
///
/// # Errors
///
/// Returns [`RunnerError::SignalLogLocked`] if another active writer already
/// holds the exclusive lock, or [`RunnerError`] fail-closed without mutating
/// `--signal-log` if resolution, target lookup, lifecycle transition, trade-off
/// validation, preference transition, retirement gate, or file persistence fails.
pub fn execute_babl_f_decide(
    opts: &BablFDecideOptions,
    runner: &mut dyn ProcessRunner,
) -> Result<BablFDecideOutput, RunnerError> {
    execute_babl_f_decide_with_interrupt(opts, runner, None)
}

/// Execute `sym babl-f report` directly over an injected [`SignalLogStore`]
/// without filesystem I/O, enabling direct Tier 4 `symbiote-sim` simulation.
#[must_use]
pub fn execute_babl_f_report_with_store(
    store: &dyn SignalLogStore,
    prefs: &[PreferenceRule],
    signal_log: SignalLogPath,
) -> BablFReportOutput {
    let report = analyze_signal_log(store.signal_log(), prefs);
    let preference_counts = BablFPreferenceCounts::from_rules(&report.preferences);
    BablFReportOutput { signal_log, preference_counts, report }
}

/// Execute `sym babl-f propose` directly over an injected [`SignalLogStore`]
/// without filesystem I/O, enabling direct Tier 4 `symbiote-sim` simulation.
///
/// # Errors
///
/// Returns [`RunnerError`] if commit OID resolution or store persistence fails.
pub fn execute_babl_f_propose_with_store(
    store: &mut dyn SignalLogStore,
    prefs: &[PreferenceRule],
    signal_log: SignalLogPath,
    commit_oid: Option<&GitOid>,
    record_mode: BablFRecordMode,
) -> Result<BablFProposeOutput, RunnerError> {
    let commit_oid = resolve_propose_commit_oid(commit_oid, store.signal_log(), None)?;
    let plan = plan_promotions(store.signal_log(), prefs);
    let mut recorded_event_ids = Vec::new();
    if record_mode.writes_to_log() {
        let pending_events: Vec<SignalEvent> = plan
            .proposals
            .iter()
            .filter(|proposal| !proposal_already_recorded(store.signal_log(), proposal))
            .filter_map(|proposal| proposal.to_signal_event(commit_oid.clone()).ok())
            .collect();
        for event in pending_events {
            let accepted = store.append_next(BABLF_PROPOSAL_PRODUCER_ID, event).map_err(|err| {
                RunnerError::Io {
                    operation: "append babl-f proposal to SignalLogStore",
                    detail: err.to_string(),
                }
            })?;
            recorded_event_ids.push(accepted.id());
        }
    }
    Ok(BablFProposeOutput { signal_log, commit_oid, record_mode, recorded_event_ids, plan })
}

/// Execute `sym babl-f decide` directly over an injected [`SignalLogStore`]
/// without filesystem I/O, enabling direct Tier 4 `symbiote-sim` simulation.
///
/// # Errors
///
/// Returns [`RunnerError`] if target lookup, lifecycle validation, retirement
/// gate checks, or store persistence fails.
pub fn execute_babl_f_decide_with_store(
    store: &mut dyn SignalLogStore,
    prefs: &[PreferenceRule],
    opts: &BablFDecideOptions,
    signal_log: SignalLogPath,
) -> Result<BablFDecideOutput, RunnerError> {
    let mut working_log = store.signal_log().clone();
    let mut resolved_prefs = symbiote_babl::resolve_preference_states(prefs, &working_log);
    let target = working_log.get(opts.target_event).ok_or_else(|| {
        babl_f_err("target", format!("unknown target event `{}` in signal log", opts.target_event))
    })?;
    let target_stratum = target.payload().stratum();
    let commit_oid =
        opts.commit_oid.clone().unwrap_or_else(|| target.payload().commit_oid().clone());
    let trade_off = match &opts.trade_off {
        Some(input) => Some(
            TradeOffCaseStudy::try_new(
                input.winning_rule.clone(),
                input.yielding_rule.clone(),
                target_stratum,
                input.why.clone(),
                input.context.clone(),
            )
            .map_err(|err| babl_f_err("trade_off", err.to_string()))?,
        ),
        None => None,
    };
    let next_seq = store.next_seq_for(BABLF_HUMAN_RULING_PRODUCER_ID);
    let event_id = symbiote_runtime::allocate_next_signal_id(
        store.signal_log().len(),
        next_seq,
        BABLF_HUMAN_RULING_PRODUCER_ID,
    )
    .map_err(|err| babl_f_err("signal_log", err.to_string()))?;
    let outcome = apply_human_ruling(
        &mut working_log,
        &mut resolved_prefs,
        RulingRequest {
            event_id,
            target_event: opts.target_event,
            verdict: opts.verdict,
            commit_oid,
            rationale: opts.rationale.clone(),
            trade_off,
            supersedes_rule: opts.supersedes_rule.clone(),
            retirement_gate: opts.retirement_gate.clone(),
        },
    )
    .map_err(|err| babl_f_err("decide", err.to_string()))?;
    let accepted =
        store.append_event(outcome.accepted_event_id, outcome.event.clone()).map_err(|err| {
            RunnerError::Io {
                operation: "append babl-f ruling to SignalLogStore",
                detail: err.to_string(),
            }
        })?;
    Ok(BablFDecideOutput {
        signal_log,
        event_id: accepted.id(),
        target_event: outcome.target_event,
        verdict: outcome.verdict,
        prior_status: outcome.prior_status,
        resulting_status: outcome.resulting_status,
        retirement_gate_status: outcome.retirement_gate_status,
        transitioned_rules: outcome.transitioned_rules,
        event: outcome.event,
    })
}

/// Dispatch a validated [`BablFCommand`] into its report, propose, decide, or
/// backtest handler using injectable [`ProcessRunner`], [`ClockPort`],
/// [`TempIdPort`], and cooperative `interrupt` flag (`SIGINT`/`SIGTERM`).
///
/// # Errors
///
/// Returns [`RunnerError::Interrupted`] if `interrupt` is set before or during
/// execution (without writing to the signal log while still running backtest
/// scratch cleanup), or propagates another [`RunnerError`] from the selected
/// `babl-f` subcommand.
pub fn execute_babl_f_with_ports_and_interrupt(
    command: &BablFCommand,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
    interrupt: &AtomicBool,
) -> Result<BablFOutput, RunnerError> {
    let flag = Some(interrupt);
    match command {
        BablFCommand::Report(opts) => {
            execute_babl_f_report_with_interrupt(opts, runner, flag).map(BablFOutput::Report)
        }
        BablFCommand::Propose(opts) => execute_babl_f_propose_with_fallback_and_interrupt(
            opts,
            runner,
            Some(FALLBACK_COMMIT_OID_HEX),
            flag,
        )
        .map(BablFOutput::Propose),
        BablFCommand::Decide(opts) => {
            execute_babl_f_decide_with_interrupt(opts, runner, flag).map(BablFOutput::Decide)
        }
        BablFCommand::Backtest(opts) => {
            execute_babl_f_backtest_with_ports_and_interrupt(opts, runner, clock, temp_id, flag)
                .map(|out| BablFOutput::Backtest(Box::new(out)))
        }
    }
}

/// Dispatch a validated [`BablFCommand`] into its report, propose, decide, or
/// backtest handler using injectable [`ProcessRunner`], [`ClockPort`], and
/// [`TempIdPort`] seams.
///
/// # Errors
///
/// Propagates [`RunnerError`] from the selected `babl-f` subcommand.
pub fn execute_babl_f_with_ports(
    command: &BablFCommand,
    runner: &mut dyn ProcessRunner,
    clock: &dyn ClockPort,
    temp_id: &dyn TempIdPort,
) -> Result<BablFOutput, RunnerError> {
    match command {
        BablFCommand::Report(opts) => execute_babl_f_report(opts, runner).map(BablFOutput::Report),
        BablFCommand::Propose(opts) => {
            execute_babl_f_propose(opts, runner).map(BablFOutput::Propose)
        }
        BablFCommand::Decide(opts) => execute_babl_f_decide(opts, runner).map(BablFOutput::Decide),
        BablFCommand::Backtest(opts) => {
            execute_babl_f_backtest_with_ports_and_interrupt(opts, runner, clock, temp_id, None)
                .map(|out| BablFOutput::Backtest(Box::new(out)))
        }
    }
}

/// Re-exported compaction list type for golden fixture deserialization tests.
pub type BablFCompactionList = Vec<CompactionProposal>;
/// Re-exported alignment finding list type for CLI formatting.
pub type BablFAlignmentList = Vec<PreferenceAlignmentFinding>;
/// Re-exported orthogonal challenge list type for CLI formatting.
pub type BablFChallengeList = Vec<OrthogonalChallenge>;
/// Re-exported `FormatVersion` for V1 compatibility checks.
pub const BABLF_SIGNAL_FORMAT_VERSION: FormatVersion = FormatVersion::V1;
