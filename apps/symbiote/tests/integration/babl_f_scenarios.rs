//! Integration scenarios binding `@BABL-17`, `@BABL-18`, and `@BABL-19` from
//! `spec/features/babl.feature` plus V1 golden fixture compatibility checks.

use core::num::NonZeroU32;
use core::sync::atomic::AtomicBool;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use symbiote::{
    BablFPreferenceCounts, BurndownReport, OutputFormat, decode_babl_f_signal_log_str,
    execute_command_with_ports, format_babl_f_backtest, format_babl_f_decide,
    format_babl_f_propose, format_babl_f_report, parse_cli_args, run_cli,
};
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandArgs, CommandSpec, CommandStdin, ExitCode, ProcessError,
    ProcessExit, ProcessFailure, ProcessOutput, ProcessRunner, ProgramName, StdProcessRunner,
};
use symbiote_babl::{
    AffectedCrates, BacktestVerdict, BurndownGateStatus, BurndownMode, CandidateDetectorKind,
    CandidateSpec, CausalParents, ClaimStatus, CompactionProposal, CrateName, FormatVersion,
    GitOid, HumanRulingPayload, HumanVerdict, LinkedTags, MaintenanceFootprint, ObservationPayload,
    OrthogonalChallenge, PreferenceAlignmentFinding, PreferenceRule, PreferenceStatus,
    PreferenceTension, PreventionLayer, PromotionProposal, ProposalPayload, RationaleText,
    RequirementTag, RetirementGateStatus, RuleId, SignalBody, SignalEvent, SignalEventParams,
    SignalLog, SignalSource, SignalSummary, WeaknessCluster, WorkStratum,
    format_backtest_summary_text,
};
use symbiote_babl_runner::backtest::{
    RatifiedCandidateCheck, candidate_short_digest_hex, derive_burndown_task_id,
};
use symbiote_event_log::EventId;
use symbiote_runtime::{
    ManualClock, ManualDrainWait, ManualTempIdPort, SystemClock, encode_babl_signal_record,
};

#[path = "babl_f_scenarios/backtest_tools.rs"]
mod backtest_tools;

static SCENARIO_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_scenario_dir(label: &str) -> PathBuf {
    let seq = SCENARIO_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{label}-{}-{seq}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    drop(fs::create_dir_all(&dir));
    dir
}

const FIXED_COMMIT_OID: &str = "0123456789abcdef0123456789abcdef01234567";

const SAMPLE_PREFERENCES_MD: &str = concat!(
    "# Local Preferences\n\n",
    "## L2 Engineering\n\n",
    "- **Bounded Domain Types**\n",
    "  - `id`: `local:bounded-domains`\n",
    "  - `stratum`: `L2`\n",
    "  - `layer`: `boundary_proof`\n",
    "  - `topic`: `boundary_invariant_violation`\n",
    "- **Manual Soft Limit Checklist**\n",
    "  - `id`: `local:manual-soft-limit-checklist`\n",
    "  - `stratum`: `L2`\n",
    "  - `layer`: `guidance`\n",
    "  - `topic`: `boundary_invariant_violation`\n",
    "- **Type-Shape Bounds Invariant**\n",
    "  - `id`: `local:type-safe-bounds`\n",
    "  - `stratum`: `L2`\n",
    "  - `layer`: `type_shape`\n",
    "  - `topic`: `boundary_invariant_violation`\n",
    "- **Runtime Bounds Evaluation Check**\n",
    "  - `id`: `local:runtime-bounds-guard`\n",
    "  - `stratum`: `L2`\n",
    "  - `layer`: `evaluation`\n",
    "  - `topic`: `boundary_invariant_violation`\n",
);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldenReportV1 {
    format_version: u8,
    subcommand: String,
    signal_log: String,
    total_events: usize,
    preference_counts: BablFPreferenceCounts,
    clusters: Vec<WeaknessCluster>,
    preferences: Vec<PreferenceRule>,
    alignment_findings: Vec<PreferenceAlignmentFinding>,
    compaction_proposals: Vec<CompactionProposal>,
    orthogonal_challenges: Vec<OrthogonalChallenge>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldenProposeV1 {
    format_version: u8,
    subcommand: String,
    signal_log: String,
    commit_oid: String,
    record_mode: String,
    recorded_event_ids: Vec<String>,
    proposals: Vec<PromotionProposal>,
    compaction_proposals: Vec<CompactionProposal>,
    alignment_findings: Vec<PreferenceAlignmentFinding>,
    orthogonal_challenges: Vec<OrthogonalChallenge>,
    preferences: Vec<PreferenceRule>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldenTransitionedRuleV1 {
    rule_id: RuleId,
    status: PreferenceStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldenDecideV1 {
    format_version: u8,
    subcommand: String,
    signal_log: String,
    event_id: String,
    target_event: String,
    verdict: HumanVerdict,
    prior_status: ClaimStatus,
    resulting_status: ClaimStatus,
    retirement_gate_status: Option<RetirementGateStatus>,
    transitioned_rules: Vec<GoldenTransitionedRuleV1>,
    event: SignalEvent,
}

fn build_seed_signal_log_jsonl() -> Result<String, String> {
    let oid = GitOid::try_new(FIXED_COMMIT_OID).map_err(|e| e.to_string())?;
    let krate = CrateName::try_new("symbiote-babl".to_owned()).map_err(|e| e.to_string())?;
    let crates = AffectedCrates::try_new(vec![krate]).map_err(|e| e.to_string())?;
    let tag = RequirementTag::parse("@BABL-13").map_err(|e| e.to_string())?;
    let tags = LinkedTags::try_new(vec![tag]).map_err(|e| e.to_string())?;

    let mut log = SignalLog::with_defaults();
    let mut lines = Vec::new();

    for (seq, summary_text) in [
        (1u64, "soft limit crossed in symbiote-babl (episode 1)"),
        (2u64, "soft limit crossed in symbiote-babl (episode 2)"),
    ] {
        let ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::SoftLimit,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Observed,
            commit_oid: oid.clone(),
            affected_crates: crates.clone(),
            linked_tags: tags.clone(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: SignalSummary::try_new(summary_text.to_owned())
                    .map_err(|e| e.to_string())?,
                target_layer: Some(PreventionLayer::Evaluation),
                witness: None,
            }),
        })
        .map_err(|e| e.to_string())?;
        let acc = log
            .admit(EventId::try_new(10, seq).map_err(|e| format!("{e:?}"))?, ev)
            .map_err(|e| format!("{e:?}"))?;
        lines.push(encode_babl_signal_record(&acc));
    }

    let foreign = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::CrossReview,
        stratum: WorkStratum::L3,
        status: ClaimStatus::Observed,
        commit_oid: oid.clone(),
        affected_crates: crates,
        linked_tags: tags,
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: SignalSummary::try_new(
                "foreign pack review challenges implicit budget default".to_owned(),
            )
            .map_err(|e| e.to_string())?,
            target_layer: Some(PreventionLayer::Guidance),
            witness: None,
        }),
    })
    .map_err(|e| e.to_string())?;
    let acc_foreign = log
        .admit(EventId::try_new(12, 1).map_err(|e| format!("{e:?}"))?, foreign)
        .map_err(|e| format!("{e:?}"))?;
    lines.push(encode_babl_signal_record(&acc_foreign));

    let tension = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::CrossReview,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Contested,
        commit_oid: oid,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::PreferenceTension(
            PreferenceTension::try_new(
                RuleId::try_new("local:bounded-domains".to_owned()).map_err(|e| e.to_string())?,
                RuleId::try_new("local:manual-soft-limit-checklist".to_owned())
                    .map_err(|e| e.to_string())?,
                WorkStratum::L2,
                RationaleText::try_new(
                    "Proof boundary supersedes manual soft-limit checklist.".to_owned(),
                )
                .map_err(|e| e.to_string())?,
            )
            .map_err(|e| e.to_string())?,
        ),
    })
    .map_err(|e| e.to_string())?;
    let acc_tension = log
        .admit(EventId::try_new(12, 2).map_err(|e| format!("{e:?}"))?, tension)
        .map_err(|e| format!("{e:?}"))?;
    lines.push(encode_babl_signal_record(&acc_tension));

    Ok(format!("{}\n", lines.join("\n")))
}

/// `@BABL-17`: Running `sym babl-f report` emits clusters, preference alignment,
/// compaction proposals, and orthogonal challenges in text and V1 JSON matching
/// the checked-in V1 golden fixture.
#[test]
fn babl_17_report_emits_clusters_alignment_and_orthogonal_challenges() -> Result<(), String> {
    let dir = fresh_scenario_dir("babl-17-report");
    let log_file = dir.join("signals.jsonl");
    let pref_file = dir.join("PREFERENCES.md");
    fs::write(&log_file, build_seed_signal_log_jsonl()?).map_err(|e| e.to_string())?;
    fs::write(&pref_file, SAMPLE_PREFERENCES_MD).map_err(|e| e.to_string())?;

    let log_str = log_file.to_string_lossy().into_owned();
    let pref_str = pref_file.to_string_lossy().into_owned();

    let text_out =
        run_cli(["babl-f", "report", "--signal-log", &log_str, "--preferences", &pref_str])
            .map_err(|e| e.to_string())?;
    assert!(text_out.contains("Symbiote babl-f Report"));
    assert!(text_out.contains("total_events: 4"));
    assert!(text_out.contains("orthogonal_challenges: 2"));

    let json_out = run_cli([
        "babl-f",
        "report",
        "--signal-log",
        &log_str,
        "--preferences",
        &pref_str,
        "--json",
    ])
    .map_err(|e| e.to_string())?;
    let mut parsed: GoldenReportV1 =
        serde_json::from_str(&json_out).map_err(|e| format!("decode live report: {e}"))?;
    assert_eq!(parsed.format_version, 1);
    assert_eq!(parsed.subcommand, "report");
    assert_eq!(parsed.total_events, 4);
    assert_eq!(parsed.clusters.len(), 2);
    assert_eq!(parsed.orthogonal_challenges.len(), 2);
    assert_ne!(parsed.alignment_findings.len(), 0);
    assert_ne!(parsed.compaction_proposals.len(), 0);

    // Normalize temporary signal_log path to match checked-in V1 golden fixture exactly
    parsed.signal_log = "signals.jsonl".to_owned();
    let golden_raw = include_str!("../fixtures/babl_f_report_v1.json");
    let golden: GoldenReportV1 =
        serde_json::from_str(golden_raw).map_err(|e| format!("decode golden report: {e}"))?;
    assert_eq!(parsed, golden);

    let roundtrip_val: Value =
        serde_json::from_str(&serde_json::to_string(&golden).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    assert_eq!(roundtrip_val["format_version"], 1);

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

/// `@BABL-18`: Running `sym babl-f propose` is read-only by default and durably
/// appends `FormatVersion::V1` `Proposed` signals when `--record` is passed,
/// matching the checked-in V1 golden fixture.
#[test]
fn babl_18_propose_dry_run_then_record_matches_v1_golden_fixture() -> Result<(), String> {
    let dir = fresh_scenario_dir("babl-18-propose");
    let log_file = dir.join("signals.jsonl");
    let pref_file = dir.join("PREFERENCES.md");
    let initial_log = build_seed_signal_log_jsonl()?;
    fs::write(&log_file, &initial_log).map_err(|e| e.to_string())?;
    fs::write(&pref_file, SAMPLE_PREFERENCES_MD).map_err(|e| e.to_string())?;

    let log_str = log_file.to_string_lossy().into_owned();
    let pref_str = pref_file.to_string_lossy().into_owned();

    // Read-only default invocation does not mutate the log file
    let dry_json = run_cli([
        "babl-f",
        "propose",
        "--signal-log",
        &log_str,
        "--preferences",
        &pref_str,
        "--commit",
        FIXED_COMMIT_OID,
        "--json",
    ])
    .map_err(|e| e.to_string())?;
    let dry_parsed: GoldenProposeV1 =
        serde_json::from_str(&dry_json).map_err(|e| format!("decode dry propose: {e}"))?;
    assert_eq!(dry_parsed.format_version, 1);
    assert_eq!(dry_parsed.record_mode, "dry_run");
    assert_eq!(dry_parsed.recorded_event_ids, Vec::<String>::new());
    assert_eq!(fs::read_to_string(&log_file).map_err(|e| e.to_string())?, initial_log);

    // Recording mode appends explicit V1 Proposed SignalEvents durably
    let rec_json = run_cli([
        "babl-f",
        "propose",
        "--signal-log",
        &log_str,
        "--preferences",
        &pref_str,
        "--commit",
        FIXED_COMMIT_OID,
        "--record",
        "--json",
    ])
    .map_err(|e| e.to_string())?;
    let mut rec_parsed: GoldenProposeV1 =
        serde_json::from_str(&rec_json).map_err(|e| format!("decode recorded propose: {e}"))?;
    assert_eq!(rec_parsed.format_version, 1);
    assert_eq!(rec_parsed.record_mode, "append_to_log");
    assert_eq!(rec_parsed.recorded_event_ids, vec!["13:1".to_owned(), "13:2".to_owned()]);
    assert_eq!(rec_parsed.orthogonal_challenges.len(), 2);

    // Replaying the mutated log succeeds cleanly with 6 admitted causal events
    let updated_raw = fs::read_to_string(&log_file).map_err(|e| e.to_string())?;
    let (replayed_log, _) =
        decode_babl_f_signal_log_str(&updated_raw).map_err(|e| e.to_string())?;
    assert_eq!(replayed_log.len(), 6);

    rec_parsed.signal_log = "signals.jsonl".to_owned();
    let golden_raw = include_str!("../fixtures/babl_f_propose_v1.json");
    let golden: GoldenProposeV1 =
        serde_json::from_str(golden_raw).map_err(|e| format!("decode golden propose: {e}"))?;
    assert_eq!(rec_parsed, golden);

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

fn assert_invalid_decides_fail_closed(log_str: &str) -> Result<(), String> {
    let before = fs::read_to_string(log_str).map_err(|e| e.to_string())?;
    assert!(
        run_cli([
            "babl-f",
            "decide",
            "--signal-log",
            log_str,
            "--target",
            "99:99",
            "--verdict",
            "accept",
            "--rationale",
            "Unknown parent must fail closed.",
        ])
        .is_err()
    );
    assert!(
        run_cli([
            "babl-f",
            "decide",
            "--signal-log",
            log_str,
            "--target",
            "13:1",
            "--verdict",
            "accept",
            "--rationale",
            "   ",
        ])
        .is_err()
    );
    assert!(
        run_cli([
            "babl-f",
            "decide",
            "--signal-log",
            log_str,
            "--target",
            "13:1",
            "--verdict",
            "accept",
            "--rationale",
            "Unsatisfied retirement gate must fail closed.",
            "--supersedes",
            "local:manual-soft-limit-checklist",
            "--replacement-layer",
            "boundary_proof",
            "--retired-layer",
            "guidance",
            "--mutants-tested",
            "5",
            "--mutants-killed",
            "4",
        ])
        .is_err()
    );
    assert_eq!(fs::read_to_string(log_str).map_err(|e| e.to_string())?, before);
    Ok(())
}

fn run_valid_golden_decide(log_str: &str, pref_str: &str) -> Result<String, String> {
    run_cli([
        "babl-f",
        "decide",
        "--signal-log",
        log_str,
        "--preferences",
        pref_str,
        "--target",
        "13:1",
        "--verdict",
        "accept",
        "--rationale",
        "Promote soft-limit handling to boundary proof and retire manual checklist.",
        "--commit",
        FIXED_COMMIT_OID,
        "--supersedes",
        "local:manual-soft-limit-checklist",
        "--winning-rule",
        "local:bounded-domains",
        "--yielding-rule",
        "local:manual-soft-limit-checklist",
        "--trade-off-why",
        "Machine-checked boundary proof eliminates manual drift.",
        "--trade-off-context",
        "L2 soft-limit boundary verification.",
        "--replacement-layer",
        "boundary_proof",
        "--retired-layer",
        "guidance",
        "--mutants-tested",
        "4",
        "--mutants-killed",
        "4",
        "--json",
    ])
    .map_err(|e| e.to_string())
}

/// `@BABL-19`: Running `sym babl-f decide` records validated human rulings with
/// trade-off case studies, preference supersession, and satisfied retirement
/// gates while failing closed on invalid inputs without mutating the signal log.
#[test]
fn babl_19_decide_records_validated_rulings_and_fails_closed() -> Result<(), String> {
    let dir = fresh_scenario_dir("babl-19-decide");
    let log_file = dir.join("signals.jsonl");
    let pref_file = dir.join("PREFERENCES.md");
    fs::write(&log_file, build_seed_signal_log_jsonl()?).map_err(|e| e.to_string())?;
    fs::write(&pref_file, SAMPLE_PREFERENCES_MD).map_err(|e| e.to_string())?;

    let log_str = log_file.to_string_lossy().into_owned();
    let pref_str = pref_file.to_string_lossy().into_owned();

    let _propose_out = run_cli([
        "babl-f",
        "propose",
        "--signal-log",
        &log_str,
        "--preferences",
        &pref_str,
        "--commit",
        FIXED_COMMIT_OID,
        "--record",
    ])
    .map_err(|e| e.to_string())?;

    assert_invalid_decides_fail_closed(&log_str)?;

    let decide_json = run_valid_golden_decide(&log_str, &pref_str)?;

    let mut parsed: GoldenDecideV1 =
        serde_json::from_str(&decide_json).map_err(|e| format!("decode decide: {e}"))?;
    assert_eq!(parsed.format_version, 1);
    assert_eq!(parsed.subcommand, "decide");
    assert_eq!(parsed.event_id, "14:1");
    assert_eq!(parsed.target_event, "13:1");
    assert_eq!(parsed.verdict, HumanVerdict::Accepted);
    assert_eq!(parsed.prior_status, ClaimStatus::Proposed);
    assert_eq!(parsed.resulting_status, ClaimStatus::Accepted);
    assert_eq!(parsed.retirement_gate_status, Some(RetirementGateStatus::Satisfied));

    let after_valid = fs::read_to_string(&log_file).map_err(|e| e.to_string())?;
    assert!(
        run_cli([
            "babl-f",
            "decide",
            "--signal-log",
            &log_str,
            "--target",
            "13:1",
            "--verdict",
            "reject",
            "--rationale",
            "Cannot reject an already accepted proposal.",
        ])
        .is_err()
    );
    assert_eq!(fs::read_to_string(&log_file).map_err(|e| e.to_string())?, after_valid);

    let post_report_json = run_cli([
        "babl-f",
        "report",
        "--signal-log",
        &log_str,
        "--preferences",
        &pref_str,
        "--json",
    ])
    .map_err(|e| e.to_string())?;
    let post_report: GoldenReportV1 =
        serde_json::from_str(&post_report_json).map_err(|e| e.to_string())?;
    assert_eq!(post_report.preference_counts.retired, 0);
    assert_eq!(post_report.preference_counts.superseded, 1);
    assert_eq!(post_report.preference_counts.active, 3);

    parsed.signal_log = "signals.jsonl".to_owned();
    let golden_raw = include_str!("../fixtures/babl_f_decide_v1.json");
    let golden: GoldenDecideV1 =
        serde_json::from_str(golden_raw).map_err(|e| format!("decode golden decide: {e}"))?;
    assert_eq!(parsed, golden);

    assert_supersede_and_terminal_refusal(&log_str, &log_file)?;

    let _ = (
        format_babl_f_report,
        format_babl_f_propose,
        format_babl_f_decide,
        format_babl_f_backtest,
        OutputFormat::Json,
    );
    drop(fs::remove_dir_all(&dir));
    Ok(())
}

fn assert_supersede_and_terminal_refusal(log_str: &str, log_file: &Path) -> Result<(), String> {
    let sup_json = run_cli([
        "babl-f",
        "decide",
        "--signal-log",
        log_str,
        "--target",
        "13:1",
        "--verdict",
        "supersede",
        "--rationale",
        "Supersede accepted proposal with stronger boundary invariant.",
        "--commit",
        FIXED_COMMIT_OID,
        "--json",
    ])
    .map_err(|e| e.to_string())?;
    let sup_parsed: GoldenDecideV1 =
        serde_json::from_str(&sup_json).map_err(|e| format!("decode supersede decide: {e}"))?;
    assert_eq!(sup_parsed.verdict, HumanVerdict::Superseded);
    assert_eq!(sup_parsed.prior_status, ClaimStatus::Accepted);
    assert_eq!(sup_parsed.resulting_status, ClaimStatus::Superseded);

    let after_superseded = fs::read_to_string(log_file).map_err(|e| e.to_string())?;
    assert!(
        run_cli([
            "babl-f",
            "decide",
            "--signal-log",
            log_str,
            "--target",
            "13:1",
            "--verdict",
            "contest",
            "--rationale",
            "Cannot contest a superseded proposal.",
        ])
        .is_err()
    );
    assert_eq!(fs::read_to_string(log_file).map_err(|e| e.to_string())?, after_superseded);
    Ok(())
}

const FIXED_PARENT_OID: &str = "fedcba9876543210fedcba9876543210fedcba98";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct GoldenBacktestV1 {
    format_version: u8,
    subcommand: String,
    signal_log: String,
    event_id: String,
    fix_commit: String,
    parent_commit: String,
    detector_kind: CandidateDetectorKind,
    candidate: String,
    rule_id: RuleId,
    pre_fix_caught: bool,
    pre_fix_witness: Option<String>,
    post_fix_false_positives: u32,
    verdict: BacktestVerdict,
    footprint: MaintenanceFootprint,
    cleaned_worktrees: u32,
    burndown: BurndownReport,
    event: SignalEvent,
}

fn run_real_git(repo_dir: &Path, args: &[&str]) -> Result<String, String> {
    let mut runner = StdProcessRunner::with_clock(SystemClock::new());
    let mut full = vec!["-C".to_owned(), repo_dir.to_string_lossy().into_owned()];
    full.extend(args.iter().map(|s| (*s).to_owned()));
    let spec = CommandSpec {
        program: ProgramName::try_new("git".to_owned()).map_err(|e| e.to_string())?,
        args: CommandArgs::try_new(full).map_err(|e| e.to_string())?,
        stdin: CommandStdin::empty(),
        working_dir: None,
    };
    let out = runner
        .run_with_timeout(&spec, CliTimeoutSecs::const_new::<30>())
        .map_err(|e| e.to_string())?;
    if !out.exit.is_success() {
        return Err(format!("git {:?} failed: {}", args, out.stderr));
    }
    Ok(out.stdout.trim_ascii().to_owned())
}

fn init_bug_and_fix_git_repo(repo_dir: &Path) -> Result<(GitOid, GitOid), String> {
    fs::create_dir_all(repo_dir.join("src")).map_err(|e| e.to_string())?;
    drop(run_real_git(repo_dir, &["init", "-b", "main"])?);
    drop(run_real_git(repo_dir, &["config", "user.name", "Symbiote Test"])?);
    drop(run_real_git(repo_dir, &["config", "user.email", "test@example.com"])?);

    // Commit 1 (pre-fix parent): introduces `.unwrap()` bug.
    fs::write(repo_dir.join("src/lib.rs"), "pub fn bad() -> i32 { Some(1).unwrap() }\n")
        .map_err(|e| e.to_string())?;
    drop(run_real_git(repo_dir, &["add", "src/lib.rs"])?);
    drop(run_real_git(repo_dir, &["commit", "-m", "Add buggy implementation"])?);
    let parent_oid = GitOid::try_new(run_real_git(repo_dir, &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;

    // Commit 2 (fix commit): eliminates `.unwrap()`.
    fs::write(repo_dir.join("src/lib.rs"), "pub fn good() -> Option<i32> { Some(1) }\n")
        .map_err(|e| e.to_string())?;
    drop(run_real_git(repo_dir, &["add", "src/lib.rs"])?);
    drop(run_real_git(repo_dir, &["commit", "-m", "Fix unwrap call"])?);
    let fix_oid = GitOid::try_new(run_real_git(repo_dir, &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;

    Ok((parent_oid, fix_oid))
}

struct RealGitInspectingRunner {
    git_runner: StdProcessRunner<SystemClock>,
    clock: Arc<ManualClock>,
    detector_calls: usize,
    autofix_calls: Arc<AtomicU64>,
    dag_chart_calls: Vec<Vec<String>>,
    fail_detector_io: bool,
    apply_autofix_edit: bool,
    apply_special_path_edits: bool,
    autofix_exit_code: u8,
    create_branch_during_autofix: Option<(PathBuf, String, String)>,
}

impl RealGitInspectingRunner {
    fn new(clock: Arc<ManualClock>) -> Self {
        Self {
            git_runner: StdProcessRunner::with_clock(SystemClock::new()),
            clock,
            detector_calls: 0,
            autofix_calls: Arc::new(AtomicU64::new(0)),
            dag_chart_calls: Vec::new(),
            fail_detector_io: false,
            apply_autofix_edit: false,
            apply_special_path_edits: false,
            autofix_exit_code: 0,
            create_branch_during_autofix: None,
        }
    }
    fn apply_autofix_worktree_edits(&self, spec: &CommandSpec) {
        let Some(wd) = &spec.working_dir else {
            return;
        };
        let root = Path::new(wd.as_str());
        if self.apply_autofix_edit {
            drop(fs::write(
                root.join("src/lib.rs"),
                "// autofixed\npub fn good() -> Option<i32> { Some(1) }\n",
            ));
        }
        if self.apply_special_path_edits {
            drop(fs::write(root.join(" b/f"), "edited leading space\n"));
            drop(fs::write(root.join("trail "), "edited trailing space\n"));
            drop(fs::write(root.join(" "), "edited space only\n"));
            drop(fs::write(root.join("has\"quote.rs"), "// edited quote\n"));
            drop(fs::write(root.join("caf\u{00e9}.rs"), "// edited utf8\n"));
            drop(run_real_git(root, &["mv", "old_name.rs", " b/renamed.rs"]));
            drop(fs::create_dir_all(root.join("new dir")));
            drop(fs::write(root.join("new dir/untracked.rs"), "// new untracked\n"));
        }
    }
}

impl ProcessRunner for RealGitInspectingRunner {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        if spec.program.as_str() == "dag-chart" {
            self.dag_chart_calls.push(spec.args.as_slice().to_vec());
            return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "queued\n", ""));
        }
        self.git_runner.run(spec)
    }

    fn run_with_timeout(
        &mut self,
        spec: &CommandSpec,
        timeout: CliTimeoutSecs,
    ) -> Result<ProcessOutput, ProcessError> {
        if spec.program.as_str() == "dag-chart" {
            self.dag_chart_calls.push(spec.args.as_slice().to_vec());
            let args: Vec<&str> = spec.args.as_slice().iter().map(String::as_str).collect();
            let valid = matches!(
                args.as_slice(),
                ["--file", _, "add", "--title", _, "--description", _, _]
                    | ["--file", _, "show", _]
            );
            if !valid {
                return Ok(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::new(2)),
                    "",
                    "error: unrecognized subcommand",
                ));
            }
            return Ok(ProcessOutput::new(ProcessExit::SUCCESS, "queued\n", ""));
        }
        self.git_runner.run_with_timeout(spec, timeout)
    }

    fn run_with_env_policy(
        &mut self,
        spec: &CommandSpec,
        _env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        if self.fail_detector_io {
            return Err(ProcessFailure::from_error(ProcessError::IoFailed(
                "injected detector failure".to_owned(),
            )));
        }
        let is_autofix = spec.args.as_slice().iter().any(|a| a == "--fix" || a == "--update-all");
        if is_autofix {
            let _ = self.autofix_calls.fetch_add(1, Ordering::Relaxed);
            if let Some((repo_dir, branch_name, target_oid)) =
                self.create_branch_during_autofix.take()
            {
                drop(run_real_git(&repo_dir, &["branch", &branch_name, &target_oid]));
            }
            if self.autofix_exit_code != 0 {
                return Ok(Some(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::new(self.autofix_exit_code)),
                    "",
                    "autofix failed\n",
                )));
            }
            self.apply_autofix_worktree_edits(spec);
            return Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "autofix ok\n", "")));
        }

        self.detector_calls += 1;
        let step_ms = if self.detector_calls % 2 == 1 { 25 } else { 15 };
        let _ = self.clock.advance_millis(step_ms);

        let src = spec
            .working_dir
            .as_ref()
            .and_then(|wd| fs::read_to_string(Path::new(wd.as_str()).join("src/lib.rs")).ok())
            .unwrap_or_default();
        let words: Vec<&str> = spec.args.as_slice().iter().map(String::as_str).collect();
        let has_bug = src.contains(".unwrap()");
        match (spec.program.as_str(), words.as_slice()) {
            ("cargo", ["clippy", ..]) => {
                if has_bug {
                    let msg = r#"{"reason":"compiler-message","message":{"level":"error","message":"used unwrap","code":{"code":"clippy::unwrap_used"},"rendered":"src/lib.rs:1: error: clippy::unwrap_used\n"}}"#;
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::Exited(ExitCode::new(101)),
                        format!("{msg}\n"),
                        "",
                    )))
                } else {
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        r#"{"reason":"build-finished","success":true}"#,
                        "",
                    )))
                }
            }
            ("ast-grep", ["scan", ..]) => {
                if has_bug {
                    let msg = r#"{"file":"src/lib.rs","range":{"start":{"line":0,"column":20}},"ruleId":"unwrap","text":"Some(1).unwrap()"}"#;
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::Exited(ExitCode::new(1)),
                        format!("{msg}\n"),
                        "Error: 1 error(s) found in code.\n",
                    )))
                } else {
                    Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "", "")))
                }
            }
            ("cargo", ["xtask", "verify", ..]) => {
                if has_bug {
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::Exited(ExitCode::new(1)),
                        "",
                        "xtask `verify` failed: src/lib.rs uses unwrap\n",
                    )))
                } else {
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        "verify: passed no-Python, AST hygiene, and SDLC ratchets\n",
                        "",
                    )))
                }
            }
            ("cargo", ["test", ..]) => {
                if has_bug {
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::Exited(ExitCode::new(101)),
                        "running 1 test\ntest babl_20 ... FAILED\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
                        "",
                    )))
                } else {
                    Ok(Some(ProcessOutput::new(
                        ProcessExit::SUCCESS,
                        "running 1 test\ntest babl_20 ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
                        "",
                    )))
                }
            }
            _ => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "ok\n", ""))),
        }
    }
}

fn normalize_backtest_for_golden(
    parsed: &mut GoldenBacktestV1,
    tag_str: &str,
) -> Result<(), String> {
    let fixed_oid = GitOid::try_new(FIXED_COMMIT_OID).map_err(|e| e.to_string())?;
    let candidate = CandidateSpec::try_new(parsed.candidate.clone()).map_err(|e| e.to_string())?;
    let digest = candidate_short_digest_hex(parsed.detector_kind, &candidate, None);
    if let SignalBody::Observation(obs) = parsed.event.body() {
        assert!(obs.summary.as_str().contains(&format!("candidate_digest={digest}")));
    }
    let fixed_summary = format!(
        "{} candidate_digest={digest}",
        format_backtest_summary_text(
            parsed.detector_kind,
            &parsed.rule_id,
            &fixed_oid,
            parsed.pre_fix_caught,
            parsed.post_fix_false_positives,
            parsed.footprint,
        ),
    );
    "signals.jsonl".clone_into(&mut parsed.signal_log);
    FIXED_COMMIT_OID.clone_into(&mut parsed.fix_commit);
    FIXED_PARENT_OID.clone_into(&mut parsed.parent_commit);
    "15:1".clone_into(&mut parsed.event_id);
    let krate = CrateName::try_new("symbiote-babl".to_owned()).map_err(|e| e.to_string())?;
    let tag = RequirementTag::parse(tag_str).map_err(|e| e.to_string())?;
    parsed.event = symbiote_babl::build_backtest_signal_event(symbiote_babl::BacktestEventParams {
        fix_commit: fixed_oid,
        detector_kind: parsed.detector_kind,
        rule_id: parsed.rule_id.clone(),
        stratum: WorkStratum::L2,
        pre_fix_caught: parsed.pre_fix_caught,
        post_fix_false_positives: parsed.post_fix_false_positives,
        summary: SignalSummary::try_new(fixed_summary).map_err(|e| e.to_string())?,
        affected_crates: AffectedCrates::try_new(vec![krate]).map_err(|e| e.to_string())?,
        linked_tags: LinkedTags::try_new(vec![tag]).map_err(|e| e.to_string())?,
        causal_parents: CausalParents::empty(),
    });
    Ok(())
}

struct BacktestFixturePaths<'a> {
    repo_dir: &'a Path,
    scratch_dir: &'a Path,
    log_file: &'a Path,
}

fn assert_other_detector_kinds_and_cleanup_on_error(
    paths: &BacktestFixturePaths<'_>,
    fix_oid: &GitOid,
    primary_cmd: &symbiote::CliCommand,
    clock: &Arc<ManualClock>,
    temp_id: &ManualTempIdPort,
    drain: &ManualDrainWait,
) -> Result<(), String> {
    for (kind, spec) in [
        ("ast-grep-rule", "$X.unwrap()"),
        ("xtask-verify-check", "verify"),
        ("generator-improvement", "babl_20"),
    ] {
        let k_cmd = parse_cli_args([
            "babl-f",
            "backtest",
            "--fix",
            fix_oid.as_str(),
            "--candidate",
            spec,
            "--kind",
            kind,
            "--repo",
            &paths.repo_dir.to_string_lossy(),
            "--scratch-dir",
            &paths.scratch_dir.to_string_lossy(),
            "--signal-log",
            &paths.log_file.to_string_lossy(),
        ])
        .map_err(|e| e.to_string())?;
        let text_out = execute_command_with_ports(
            &k_cmd,
            RealGitInspectingRunner::new(Arc::clone(clock)),
            |_| None,
            clock.as_ref(),
            temp_id,
            drain,
        )
        .map_err(|e| e.to_string())?;
        assert!(text_out.contains("Symbiote babl-f Historical Backtest"));
    }

    let mut failing_runner = RealGitInspectingRunner::new(Arc::clone(clock));
    failing_runner.fail_detector_io = true;
    assert!(
        execute_command_with_ports(
            primary_cmd,
            failing_runner,
            |_| None,
            clock.as_ref(),
            temp_id,
            drain,
        )
        .is_err()
    );
    let after_err: Vec<_> =
        fs::read_dir(paths.scratch_dir).map_err(|e| e.to_string())?.flatten().collect();
    assert_eq!(after_err.len(), 0);
    Ok(())
}

/// `@BABL-21`: Running `sym babl-f backtest` against a real temporary Git repository
/// pins detached worktrees at `<fix-commit>~1` and `<fix-commit>`, evaluates all four
/// detector kinds, removes scratch worktrees even on error, keeps `main` untouched,
/// durably logs a V1 `ToolCandidateBacktested` event, and matches the V1 golden fixture.
#[test]
fn babl_21_backtest_real_git_worktree_lifecycle_and_golden_fixture() -> Result<(), String> {
    let dir = fresh_scenario_dir("babl-21-backtest");
    let repo_dir = dir.join("repo");
    let scratch_dir = dir.join("scratch");
    let log_file = dir.join("signals.jsonl");
    let (parent_oid, fix_oid) = init_bug_and_fix_git_repo(&repo_dir)?;

    let active_wip = repo_dir.join("active-wip.txt");
    fs::write(&active_wip, "untouched-wip").map_err(|e| e.to_string())?;

    let clock = Arc::new(ManualClock::new());
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(21).ok_or("nz")?);
    let drain = ManualDrainWait::new(Arc::clone(&clock));

    let cmd = parse_cli_args([
        "babl-f",
        "backtest",
        "--fix",
        fix_oid.as_str(),
        "--candidate",
        "clippy::unwrap_used",
        "--kind",
        "clippy-config",
        "--rule-id",
        "clippy:unwrap-used",
        "--repo",
        &repo_dir.to_string_lossy(),
        "--scratch-dir",
        &scratch_dir.to_string_lossy(),
        "--signal-log",
        &log_file.to_string_lossy(),
        "--crate",
        "symbiote-babl",
        "--tag",
        "@BABL-21",
        "--json",
    ])
    .map_err(|e| e.to_string())?;

    let json_out = execute_command_with_ports(
        &cmd,
        RealGitInspectingRunner::new(Arc::clone(&clock)),
        |_| None,
        clock.as_ref(),
        &temp_id,
        &drain,
    )
    .map_err(|e| e.to_string())?;

    let mut parsed: GoldenBacktestV1 =
        serde_json::from_str(&json_out).map_err(|e| format!("decode backtest: {e}"))?;
    assert_eq!(parsed.format_version, 1);
    assert_eq!(parsed.subcommand, "backtest");
    assert_eq!(parsed.fix_commit, fix_oid.as_str());
    assert_eq!(parsed.parent_commit, parent_oid.as_str());
    assert!(parsed.pre_fix_caught);
    assert_eq!(parsed.post_fix_false_positives, 0);
    assert_eq!(parsed.verdict, BacktestVerdict::CleanCatch);
    assert_eq!(parsed.cleaned_worktrees, 2);
    assert_eq!(parsed.burndown.mode, BurndownMode::Disabled);
    assert_eq!(parsed.burndown.gate_status, BurndownGateStatus::Disabled);

    let remaining: Vec<_> =
        fs::read_dir(&scratch_dir).map_err(|e| e.to_string())?.flatten().collect();
    assert_eq!(remaining.len(), 0);
    assert_eq!(fs::read_to_string(&active_wip).map_err(|e| e.to_string())?, "untouched-wip");
    assert_eq!(run_real_git(&repo_dir, &["rev-parse", "main"])?, fix_oid.as_str());

    let (replayed, _) =
        decode_babl_f_signal_log_str(&fs::read_to_string(&log_file).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    assert_eq!(replayed.len(), 1);

    normalize_backtest_for_golden(&mut parsed, "@BABL-21")?;
    let golden: GoldenBacktestV1 =
        serde_json::from_str(include_str!("../fixtures/babl_f_backtest_v1.json"))
            .map_err(|e| format!("decode golden backtest: {e}"))?;
    assert_eq!(parsed, golden);
    let rt_val: Value =
        serde_json::from_str(&serde_json::to_string(&golden).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    assert_eq!(rt_val["format_version"], 1);

    let paths = BacktestFixturePaths {
        repo_dir: &repo_dir,
        scratch_dir: &scratch_dir,
        log_file: &log_file,
    };
    assert_other_detector_kinds_and_cleanup_on_error(
        &paths, &fix_oid, &cmd, &clock, &temp_id, &drain,
    )?;
    drop(fs::remove_dir_all(&dir));
    Ok(())
}

/// `@BABL-21`: Running `sym babl-f backtest` with `--repo <elsewhere>` and a
/// relative `--scratch-dir` resolves the scratch directory once against the
/// current working directory so real `git -C` worktrees, `CARGO_TARGET_DIR`,
/// detector `working_dir`, and cleanup all target the same absolute directory.
#[test]
fn babl_21_backtest_real_git_relative_scratch_dir_unifies_paths_and_cleans_up() -> Result<(), String>
{
    let dir = fresh_scenario_dir("babl-21-backtest-rel");
    let repo_dir = dir.join("repo");
    let rel_scratch = format!("target/babl21-rel-scratch-{}", std::process::id());
    let abs_scratch = std::path::absolute(Path::new(&rel_scratch)).map_err(|e| e.to_string())?;
    drop(fs::remove_dir_all(&abs_scratch));
    let log_file = dir.join("signals.jsonl");
    let (_parent_oid, fix_oid) = init_bug_and_fix_git_repo(&repo_dir)?;

    let clock = Arc::new(ManualClock::new());
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(22).ok_or("nz")?);
    let drain = ManualDrainWait::new(Arc::clone(&clock));

    let cmd = parse_cli_args([
        "babl-f",
        "backtest",
        "--fix",
        fix_oid.as_str(),
        "--candidate",
        "clippy::unwrap_used",
        "--kind",
        "clippy-config",
        "--repo",
        &repo_dir.to_string_lossy(),
        "--scratch-dir",
        &rel_scratch,
        "--signal-log",
        &log_file.to_string_lossy(),
        "--json",
    ])
    .map_err(|e| e.to_string())?;

    let json_out = execute_command_with_ports(
        &cmd,
        RealGitInspectingRunner::new(Arc::clone(&clock)),
        |_| None,
        clock.as_ref(),
        &temp_id,
        &drain,
    )
    .map_err(|e| e.to_string())?;
    let parsed: GoldenBacktestV1 =
        serde_json::from_str(&json_out).map_err(|e| format!("decode backtest: {e}"))?;
    assert_eq!(parsed.verdict, BacktestVerdict::CleanCatch);
    assert_eq!(parsed.cleaned_worktrees, 2);

    let remaining: Vec<_> =
        fs::read_dir(&abs_scratch).map_err(|e| e.to_string())?.flatten().collect();
    assert_eq!(remaining.len(), 0);
    assert!(!repo_dir.join("target").exists());

    drop(fs::remove_dir_all(&dir));
    drop(fs::remove_dir_all(&abs_scratch));
    Ok(())
}

fn write_proposed_and_ratified_log(path: &Path, commit: &GitOid) -> Result<(), String> {
    let mut log = SignalLog::with_defaults();
    let mut lines = Vec::new();
    let p_unrat_id = EventId::try_new(13, 1).map_err(|e| format!("{e:?}"))?;
    let p_rat_id = EventId::try_new(13, 2).map_err(|e| format!("{e:?}"))?;
    let p_legacy_id = EventId::try_new(13, 3).map_err(|e| format!("{e:?}"))?;
    let r_rat_id = EventId::try_new(14, 1).map_err(|e| format!("{e:?}"))?;
    let r_legacy_id = EventId::try_new(14, 2).map_err(|e| format!("{e:?}"))?;
    let unwrap_spec =
        CandidateSpec::try_new("clippy::unwrap_used".to_owned()).map_err(|e| e.to_string())?;
    let unwrap_digest =
        candidate_short_digest_hex(CandidateDetectorKind::ClippyConfig, &unwrap_spec, None);

    for (id, rule_name, summary) in [
        (p_unrat_id, "clippy:unratified", "propose clippy:unratified".to_owned()),
        (
            p_rat_id,
            "clippy:unwrap-used",
            format!(
                "propose clippy:unwrap-used kind=clippy_config candidate_digest={unwrap_digest}"
            ),
        ),
        (
            p_legacy_id,
            "backtest:clippy_config:clippy-unwrap-used",
            "propose legacy clippy unwrap".to_owned(),
        ),
    ] {
        let payload = ProposalPayload::try_new(
            RuleId::try_new(rule_name.to_owned()).map_err(|e| e.to_string())?,
            PreventionLayer::DeterministicTool,
            None,
            SignalSummary::try_new(summary).map_err(|e| e.to_string())?,
            RationaleText::try_new("ban panics".to_owned()).map_err(|e| e.to_string())?,
            None,
        )
        .map_err(|e| e.to_string())?;
        let ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Proposed,
            commit_oid: commit.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Proposal(payload),
        })
        .map_err(|e| e.to_string())?;
        let acc = log.admit(id, ev).map_err(|e| format!("{e:?}"))?;
        lines.push(encode_babl_signal_record(&acc));
    }

    for (ruling_id, target_event) in [(r_rat_id, p_rat_id), (r_legacy_id, p_legacy_id)] {
        let ruling = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Accepted,
            commit_oid: commit.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::try_new(vec![target_event])
                .map_err(|e| e.to_string())?,
            body: SignalBody::HumanRuling(HumanRulingPayload {
                target_event,
                verdict: HumanVerdict::Accepted,
                rationale: RationaleText::try_new("ratified".to_owned())
                    .map_err(|e| e.to_string())?,
                trade_off: None,
                rule_transitions: None,
            }),
        })
        .map_err(|e| e.to_string())?;
        let acc_r = log.admit(ruling_id, ruling).map_err(|e| format!("{e:?}"))?;
        lines.push(encode_babl_signal_record(&acc_r));
    }
    fs::write(path, format!("{}\n", lines.join("\n"))).map_err(|e| e.to_string())
}

fn assert_burndown_refusals_and_queue(
    paths: &BacktestFixturePaths<'_>,
    fix_oid: &GitOid,
    initial_log: &str,
    clock: &Arc<ManualClock>,
    temp_id: &ManualTempIdPort,
    drain: &ManualDrainWait,
) -> Result<(), String> {
    for (rule_id, candidate, mode, extra) in [
        (Some("clippy:unratified"), "clippy::unwrap_used", "queue-plan-task", Vec::<&str>::new()),
        (None, "clippy::unwrap_used", "queue-plan-task", Vec::<&str>::new()),
        (
            Some("backtest:clippy_config:clippy-unwrap-used"),
            "clippy::unwrap_used",
            "queue-plan-task",
            Vec::<&str>::new(),
        ),
        (Some("clippy:unwrap-used"), "clippy::expect_used", "queue-plan-task", Vec::<&str>::new()),
        (
            Some("clippy:unwrap-used"),
            "clippy::unwrap_used",
            "draft-branch",
            vec!["--draft-branch", "main"],
        ),
    ] {
        let mut argv = vec![
            "babl-f",
            "backtest",
            "--fix",
            fix_oid.as_str(),
            "--candidate",
            candidate,
            "--repo",
            paths.repo_dir.to_str().ok_or("utf8")?,
            "--scratch-dir",
            paths.scratch_dir.to_str().ok_or("utf8")?,
            "--signal-log",
            paths.log_file.to_str().ok_or("utf8")?,
            "--burndown",
            mode,
        ];
        if let Some(rid) = rule_id {
            argv.push("--rule-id");
            argv.push(rid);
        }
        argv.extend(extra);
        let cmd = parse_cli_args(argv).map_err(|e| e.to_string())?;
        assert!(
            execute_command_with_ports(
                &cmd,
                RealGitInspectingRunner::new(Arc::clone(clock)),
                |_| None,
                clock.as_ref(),
                temp_id,
                drain,
            )
            .is_err()
        );
        assert_eq!(fs::read_to_string(paths.log_file).map_err(|e| e.to_string())?, initial_log);
    }

    let queue_cmd = parse_cli_args([
        "babl-f",
        "backtest",
        "--fix",
        fix_oid.as_str(),
        "--candidate",
        "clippy::unwrap_used",
        "--rule-id",
        "clippy:unwrap-used",
        "--repo",
        &paths.repo_dir.to_string_lossy(),
        "--scratch-dir",
        &paths.scratch_dir.to_string_lossy(),
        "--signal-log",
        &paths.log_file.to_string_lossy(),
        "--burndown",
        "queue-plan-task",
        "--plan-file",
        "plan.yaml",
        "--json",
    ])
    .map_err(|e| e.to_string())?;
    let queue_json = execute_command_with_ports(
        &queue_cmd,
        RealGitInspectingRunner::new(Arc::clone(clock)),
        |_| None,
        clock.as_ref(),
        temp_id,
        drain,
    )
    .map_err(|e| e.to_string())?;
    let queue_parsed: GoldenBacktestV1 =
        serde_json::from_str(&queue_json).map_err(|e| format!("decode queue: {e}"))?;
    assert_eq!(queue_parsed.burndown.mode, BurndownMode::QueuePlanTask);
    assert_eq!(queue_parsed.burndown.gate_status, BurndownGateStatus::Permitted);
    assert_eq!(queue_parsed.burndown.candidate_check, Some(RatifiedCandidateCheck::Verified));
    let expected_task_id = derive_burndown_task_id(
        &RuleId::try_new("clippy:unwrap-used".to_owned()).map_err(|e| e.to_string())?,
    );
    assert_eq!(queue_parsed.burndown.queued_task_id.as_deref(), Some(expected_task_id.as_str()));
    Ok(())
}

/// `@BABL-22`: Opt-in sandboxed burn-down fails closed on unratified rules and
/// protected base branches without mutating the repository, plan, or signal log,
/// and executes tracked `QueuePlanTask` and isolated `DraftBranch` autofixes only
/// for ratified rules without ever mutating `main`, matching the V1 golden fixture.
#[test]
fn babl_22_sandboxed_burndown_gating_and_isolated_draft_branch_golden() -> Result<(), String> {
    let dir = fresh_scenario_dir("babl-22-burndown");
    let repo_dir = dir.join("repo");
    let scratch_dir = dir.join("scratch");
    let log_file = dir.join("signals.jsonl");
    let (_, fix_oid) = init_bug_and_fix_git_repo(&repo_dir)?;
    write_proposed_and_ratified_log(&log_file, &fix_oid)?;
    let initial_log = fs::read_to_string(&log_file).map_err(|e| e.to_string())?;

    let clock = Arc::new(ManualClock::new());
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(22).ok_or("nz")?);
    let drain = ManualDrainWait::new(Arc::clone(&clock));

    let paths = BacktestFixturePaths {
        repo_dir: &repo_dir,
        scratch_dir: &scratch_dir,
        log_file: &log_file,
    };
    assert_burndown_refusals_and_queue(&paths, &fix_oid, &initial_log, &clock, &temp_id, &drain)?;

    let draft_cmd = parse_cli_args([
        "babl-f",
        "backtest",
        "--fix",
        fix_oid.as_str(),
        "--candidate",
        "clippy::unwrap_used",
        "--kind",
        "clippy-config",
        "--rule-id",
        "clippy:unwrap-used",
        "--repo",
        &repo_dir.to_string_lossy(),
        "--scratch-dir",
        &scratch_dir.to_string_lossy(),
        "--signal-log",
        &log_file.to_string_lossy(),
        "--crate",
        "symbiote-babl",
        "--tag",
        "@BABL-22",
        "--burndown",
        "draft-branch",
        "--draft-branch",
        "draft/burndown-unwrap",
        "--autofix-tool",
        "clippy-fix",
        "--json",
    ])
    .map_err(|e| e.to_string())?;
    let mut draft_runner = RealGitInspectingRunner::new(Arc::clone(&clock));
    draft_runner.apply_autofix_edit = true;
    let draft_json = execute_command_with_ports(
        &draft_cmd,
        draft_runner,
        |_| None,
        clock.as_ref(),
        &temp_id,
        &drain,
    )
    .map_err(|e| e.to_string())?;
    let mut parsed: GoldenBacktestV1 =
        serde_json::from_str(&draft_json).map_err(|e| format!("decode draft: {e}"))?;
    assert_eq!(parsed.cleaned_worktrees, 3);
    assert_eq!(parsed.burndown.draft_branch.as_deref(), Some("draft/burndown-unwrap"));
    assert_eq!(parsed.burndown.changed_files, vec!["src/lib.rs".to_owned()]);

    assert_eq!(run_real_git(&repo_dir, &["rev-parse", "main"])?, fix_oid.as_str());
    let draft_tip = run_real_git(&repo_dir, &["rev-parse", "draft/burndown-unwrap"])?;
    assert_ne!(draft_tip, fix_oid.as_str());
    let remaining: Vec<_> =
        fs::read_dir(&scratch_dir).map_err(|e| e.to_string())?.flatten().collect();
    assert_eq!(remaining.len(), 0);

    normalize_backtest_for_golden(&mut parsed, "@BABL-22")?;
    let golden: GoldenBacktestV1 =
        serde_json::from_str(include_str!("../fixtures/babl_f_backtest_burndown_v1.json"))
            .map_err(|e| format!("decode golden burndown: {e}"))?;
    assert_eq!(parsed, golden);

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

fn parse_draft_branch_backtest_cmd(
    paths: &BacktestFixturePaths<'_>,
    fix_oid: &GitOid,
    branch: &str,
) -> Result<symbiote::CliCommand, String> {
    parse_cli_args([
        "babl-f",
        "backtest",
        "--fix",
        fix_oid.as_str(),
        "--candidate",
        "clippy::unwrap_used",
        "--kind",
        "clippy-config",
        "--rule-id",
        "clippy:unwrap-used",
        "--repo",
        &paths.repo_dir.to_string_lossy(),
        "--scratch-dir",
        &paths.scratch_dir.to_string_lossy(),
        "--signal-log",
        &paths.log_file.to_string_lossy(),
        "--crate",
        "symbiote-babl",
        "--tag",
        "@BABL-22",
        "--burndown",
        "draft-branch",
        "--draft-branch",
        branch,
        "--autofix-tool",
        "clippy-fix",
        "--json",
    ])
    .map_err(|e| e.to_string())
}

/// `@BABL-22`: Failed or no-change draft-branch autofix runs leave no branch behind in real
/// Git, report `draft_branch: None` on zero changes, clean up every detached worktree, and
/// allow a subsequent retry with the same branch name to succeed.
#[test]
fn babl_22_draft_branch_failed_and_noop_autofix_leave_no_branch_in_real_git() -> Result<(), String>
{
    let dir = fresh_scenario_dir("babl-22-draft-retry");
    let repo_dir = dir.join("repo");
    let scratch_dir = dir.join("scratch");
    let log_file = dir.join("signals.jsonl");
    let (_, fix_oid) = init_bug_and_fix_git_repo(&repo_dir)?;
    write_proposed_and_ratified_log(&log_file, &fix_oid)?;

    let clock = Arc::new(ManualClock::new());
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(23).ok_or("nz")?);
    let drain = ManualDrainWait::new(Arc::clone(&clock));
    let paths = BacktestFixturePaths {
        repo_dir: &repo_dir,
        scratch_dir: &scratch_dir,
        log_file: &log_file,
    };
    let retry_cmd = parse_draft_branch_backtest_cmd(&paths, &fix_oid, "draft/retryable")?;

    // 1. Failed autofix leaves NO branch behind and cleans up the detached worktree.
    let mut fail_runner = RealGitInspectingRunner::new(Arc::clone(&clock));
    fail_runner.autofix_exit_code = 101;
    let failed = execute_command_with_ports(
        &retry_cmd,
        fail_runner,
        |_| None,
        clock.as_ref(),
        &temp_id,
        &drain,
    );
    assert!(failed.is_err(), "failed autofix must fail closed: {failed:?}");
    assert!(
        run_real_git(&repo_dir, &["show-ref", "--verify", "--quiet", "refs/heads/draft/retryable"])
            .is_err()
    );
    assert_eq!(fs::read_dir(&scratch_dir).map_err(|e| e.to_string())?.flatten().count(), 0);

    // 2. No-change autofix leaves NO branch behind and reports draft_branch: None.
    let noop_runner = RealGitInspectingRunner::new(Arc::clone(&clock));
    let noop_json = execute_command_with_ports(
        &retry_cmd,
        noop_runner,
        |_| None,
        clock.as_ref(),
        &temp_id,
        &drain,
    )
    .map_err(|e| e.to_string())?;
    let noop_parsed: GoldenBacktestV1 =
        serde_json::from_str(&noop_json).map_err(|e| format!("decode noop: {e}"))?;
    assert_eq!(noop_parsed.cleaned_worktrees, 3);
    assert_eq!(noop_parsed.burndown.draft_branch, None);
    assert_eq!(noop_parsed.burndown.changed_files.len(), 0);
    assert!(
        run_real_git(&repo_dir, &["show-ref", "--verify", "--quiet", "refs/heads/draft/retryable"])
            .is_err()
    );
    assert_eq!(fs::read_dir(&scratch_dir).map_err(|e| e.to_string())?.flatten().count(), 0);

    // 3. Subsequent retry with real changes succeeds and creates the draft branch at the new commit.
    let mut ok_runner = RealGitInspectingRunner::new(Arc::clone(&clock));
    ok_runner.apply_autofix_edit = true;
    let ok_json = execute_command_with_ports(
        &retry_cmd,
        ok_runner,
        |_| None,
        clock.as_ref(),
        &temp_id,
        &drain,
    )
    .map_err(|e| e.to_string())?;
    let ok_parsed: GoldenBacktestV1 =
        serde_json::from_str(&ok_json).map_err(|e| format!("decode ok: {e}"))?;
    assert_eq!(ok_parsed.burndown.draft_branch.as_deref(), Some("draft/retryable"));
    assert_eq!(ok_parsed.burndown.changed_files, vec!["src/lib.rs".to_owned()]);
    assert_ne!(run_real_git(&repo_dir, &["rev-parse", "draft/retryable"])?, fix_oid.as_str());
    assert_eq!(run_real_git(&repo_dir, &["rev-parse", "main"])?, fix_oid.as_str());

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

/// `@BABL-22`: Draft-branch burn-down fails closed before autofix when the target branch
/// already exists and never deletes or moves a pre-existing branch upfront or under a race.
#[test]
fn babl_22_draft_branch_preserves_preexisting_and_raced_branch_in_real_git() -> Result<(), String> {
    let dir = fresh_scenario_dir("babl-22-draft-preserve");
    let repo_dir = dir.join("repo");
    let scratch_dir = dir.join("scratch");
    let log_file = dir.join("signals.jsonl");
    let (parent_oid, fix_oid) = init_bug_and_fix_git_repo(&repo_dir)?;
    write_proposed_and_ratified_log(&log_file, &fix_oid)?;

    let clock = Arc::new(ManualClock::new());
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(24).ok_or("nz")?);
    let drain = ManualDrainWait::new(Arc::clone(&clock));
    let paths = BacktestFixturePaths {
        repo_dir: &repo_dir,
        scratch_dir: &scratch_dir,
        log_file: &log_file,
    };

    // 1. Pre-existing branch fails closed upfront without running autofix, deleting, or moving it.
    drop(run_real_git(&repo_dir, &["branch", "draft/preexisting", parent_oid.as_str()])?);
    let existing_cmd = parse_draft_branch_backtest_cmd(&paths, &fix_oid, "draft/preexisting")?;
    let mut existing_runner = RealGitInspectingRunner::new(Arc::clone(&clock));
    existing_runner.apply_autofix_edit = true;
    let existing_autofix_calls = Arc::clone(&existing_runner.autofix_calls);
    let existing_res = execute_command_with_ports(
        &existing_cmd,
        existing_runner,
        |_| None,
        clock.as_ref(),
        &temp_id,
        &drain,
    );
    assert!(existing_res.is_err(), "pre-existing branch must fail closed: {existing_res:?}");
    assert_eq!(existing_autofix_calls.load(Ordering::Relaxed), 0);
    assert_eq!(run_real_git(&repo_dir, &["rev-parse", "draft/preexisting"])?, parent_oid.as_str());

    // 2. Concurrent branch creation race during autofix fails closed without moving/deleting it.
    let raced_cmd = parse_draft_branch_backtest_cmd(&paths, &fix_oid, "draft/raced")?;
    let mut raced_runner = RealGitInspectingRunner::new(Arc::clone(&clock));
    raced_runner.apply_autofix_edit = true;
    raced_runner.create_branch_during_autofix =
        Some((repo_dir.clone(), "draft/raced".to_owned(), parent_oid.as_str().to_owned()));
    let raced_res = execute_command_with_ports(
        &raced_cmd,
        raced_runner,
        |_| None,
        clock.as_ref(),
        &temp_id,
        &drain,
    );
    assert!(raced_res.is_err(), "concurrently created branch must fail closed: {raced_res:?}");
    assert_eq!(run_real_git(&repo_dir, &["rev-parse", "draft/raced"])?, parent_oid.as_str());
    assert_eq!(fs::read_dir(&scratch_dir).map_err(|e| e.to_string())?.flatten().count(), 0);
    assert_eq!(run_real_git(&repo_dir, &["rev-parse", "main"])?, fix_oid.as_str());

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

/// `@BABL-22`: Draft-branch burn-down parses real
/// `git status --porcelain -z --untracked-files=all` output, preserving
/// leading/trailing spaces, space-only filenames, quotes, non-ASCII UTF-8,
/// renamed destination paths, and nested untracked files even when repo config
/// sets `status.showUntrackedFiles=no`.
#[test]
fn babl_22_draft_branch_preserves_space_quoted_utf8_and_renamed_paths_in_real_git()
-> Result<(), String> {
    let dir = fresh_scenario_dir("babl-22-porcelain-z");
    let repo_dir = dir.join("repo");
    let scratch_dir = dir.join("scratch");
    let log_file = dir.join("signals.jsonl");
    drop(init_bug_and_fix_git_repo(&repo_dir)?);
    // Pin rename detection on and disable default untracked reporting to verify
    // `--untracked-files=all` overrides repo/user `status.showUntrackedFiles=no`.
    drop(run_real_git(&repo_dir, &["config", "status.renames", "true"])?);
    drop(run_real_git(&repo_dir, &["config", "status.showUntrackedFiles", "no"])?);

    // Add tracked files with leading-space folder, trailing space, space-only name,
    // double quote, non-ASCII UTF-8, and a file to be renamed into `" b/"`.
    fs::create_dir_all(repo_dir.join(" b")).map_err(|e| e.to_string())?;
    fs::write(repo_dir.join(" b/f"), "orig\n").map_err(|e| e.to_string())?;
    fs::write(repo_dir.join("trail "), "orig\n").map_err(|e| e.to_string())?;
    fs::write(repo_dir.join(" "), "orig\n").map_err(|e| e.to_string())?;
    fs::write(repo_dir.join("has\"quote.rs"), "// orig\n").map_err(|e| e.to_string())?;
    fs::write(repo_dir.join("caf\u{00e9}.rs"), "// orig\n").map_err(|e| e.to_string())?;
    fs::write(repo_dir.join("old_name.rs"), "// orig\n").map_err(|e| e.to_string())?;
    // Re-introduce buggy src/lib.rs on parent then fix it so backtest sees a clean catch.
    fs::write(repo_dir.join("src/lib.rs"), "pub fn bad(v: Option<i32>) -> i32 { v.unwrap() }\n")
        .map_err(|e| e.to_string())?;
    drop(run_real_git(&repo_dir, &["add", "-A"])?);
    drop(run_real_git(&repo_dir, &["commit", "-m", "bug with special paths"])?);
    fs::write(repo_dir.join("src/lib.rs"), "pub fn good() -> Option<i32> { Some(1) }\n")
        .map_err(|e| e.to_string())?;
    drop(run_real_git(&repo_dir, &["add", "-A"])?);
    drop(run_real_git(&repo_dir, &["commit", "-m", "fix with special paths"])?);
    let fix_oid = GitOid::try_new(run_real_git(&repo_dir, &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;
    write_proposed_and_ratified_log(&log_file, &fix_oid)?;

    let clock = Arc::new(ManualClock::new());
    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(25).ok_or("nz")?);
    let drain = ManualDrainWait::new(Arc::clone(&clock));
    let paths = BacktestFixturePaths {
        repo_dir: &repo_dir,
        scratch_dir: &scratch_dir,
        log_file: &log_file,
    };
    let cmd = parse_draft_branch_backtest_cmd(&paths, &fix_oid, "draft/special-paths")?;
    let mut runner = RealGitInspectingRunner::new(Arc::clone(&clock));
    runner.apply_special_path_edits = true;
    let out_json =
        execute_command_with_ports(&cmd, runner, |_| None, clock.as_ref(), &temp_id, &drain)
            .map_err(|e| e.to_string())?;
    let parsed: GoldenBacktestV1 =
        serde_json::from_str(&out_json).map_err(|e| format!("decode special paths: {e}"))?;
    assert_eq!(parsed.burndown.draft_branch.as_deref(), Some("draft/special-paths"));

    let mut actual = parsed.burndown.changed_files;
    actual.sort();
    let mut expected = vec![
        " ".to_owned(),
        " b/f".to_owned(),
        " b/renamed.rs".to_owned(),
        "caf\u{00e9}.rs".to_owned(),
        "has\"quote.rs".to_owned(),
        "new dir/untracked.rs".to_owned(),
        "trail ".to_owned(),
    ];
    expected.sort();
    assert_eq!(actual, expected);
    assert_eq!(run_real_git(&repo_dir, &["rev-parse", "main"])?, fix_oid.as_str());
    assert_ne!(run_real_git(&repo_dir, &["rev-parse", "draft/special-paths"])?, fix_oid.as_str());

    drop(fs::remove_dir_all(&dir));
    Ok(())
}

/// Known flaw: `T-BUG-WATCH-PASSES-BECOME-WEAKNESSES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "passing watch checks generated promotion proposals")]
fn rejects_promotions_for_passing_watch_checks() {
    let dir = fresh_scenario_dir("passing-watch");
    let log = dir.join("signals.jsonl");
    let passes = include_str!("../fixtures/watch_signal_log_v2.jsonl");
    assert!(fs::write(&log, passes).is_ok(), "could not seed watch log");
    let plan = run_cli([
        "babl-f",
        "propose",
        "--signal-log",
        &log.to_string_lossy(),
        "--record",
        "--json",
    ])
    .map_err(|e| e.to_string())
    .and_then(|json| serde_json::from_str::<GoldenProposeV1>(&json).map_err(|e| e.to_string()));
    let recorded = fs::read_to_string(&log);
    drop(fs::remove_dir_all(dir));
    assert!(plan.is_ok(), "could not read promotion plan: {plan:?}");
    if let Ok(plan) = plan {
        assert!(
            plan.proposals.is_empty() && plan.recorded_event_ids.is_empty(),
            "passing watch checks generated promotion proposals: {:?}",
            plan.recorded_event_ids
        );
    }
    assert_eq!(recorded.as_deref().ok(), Some(passes));
}

/// Known flaw: `T-BUG-BACKTEST-ACCEPTS-BROKEN-BUILD`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "backtest recorded a clean catch despite a compiler error")]
fn rejects_clippy_findings_from_a_workspace_that_failed_to_compile() {
    let dir = fresh_scenario_dir("broken-build");
    let log = dir.join("signals.jsonl");
    let command = parse_cli_args([
        "babl-f",
        "backtest",
        "--fix",
        FIXED_COMMIT_OID,
        "--candidate",
        "clippy::unwrap_used",
        "--kind",
        "clippy-config",
        "--repo",
        &dir.to_string_lossy(),
        "--scratch-dir",
        &dir.to_string_lossy(),
        "--signal-log",
        &log.to_string_lossy(),
    ]);
    let Ok(command) = command else {
        assert!(command.is_ok(), "invalid backtest arguments");
        return;
    };

    // Parallel Cargo jobs report a denied lint in one crate and a type error in another.
    let mut runner = symbiote_adapter_cli::FakeProcessRunner::new();
    runner.push_stdout("1111111111111111111111111111111111111111");
    runner.push_stdout(""); // Add the parent worktree.
    runner.push_output(ProcessOutput::new(
        ProcessExit::Exited(ExitCode::new(101)),
        concat!(
            r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"clippy::unwrap_used"},"message":"used unwrap"}}"#,
            "\n",
            r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0308"},"message":"mismatched types"}}"#,
            "\n"
        ),
        "error: could not compile",
    ));
    // Remove and prune, add the fix, run cleanly, remove and prune.
    for _ in 0..6 {
        runner.push_stdout("");
    }
    let result = symbiote::execute_command_with(&command, runner, |_| None);
    let record = fs::read_to_string(&log);
    assert!(fs::remove_dir_all(dir).is_ok());
    assert!(
        !record.as_ref().is_ok_and(|line| line.contains("verdict=clean_catch")),
        "backtest recorded a clean catch despite a compiler error"
    );
    assert!(result.is_err_and(|e| e.to_string().contains("did not run")));
    assert!(match record {
        Ok(text) => text.is_empty(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    });
}

/// Known flaw: `T-BUG-REJECTED-PROPOSAL-BLOCKS-LATER-ONES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "new evidence needs a fresh proposal after rejection")]
fn records_a_new_proposal_when_a_rejected_finding_recurs() {
    let dir = fresh_scenario_dir("rejected-cluster");
    let result = record_recurrence(&dir.join("signals.jsonl"));
    drop(fs::remove_dir_all(dir));
    assert!(result.is_ok(), "scenario setup failed {result:?}");
    assert_eq!(
        result,
        Ok(vec!["13:2".to_owned()]),
        "new evidence needs a fresh proposal after rejection"
    );
}

fn record_recurrence(path: &Path) -> Result<Vec<String>, String> {
    use std::io::Write as _;

    let log = path.to_string_lossy();
    let append_finding = |commit: &str| {
        let finding = serde_json::json!({
            "format_version": 1, "source": "cross_review", "stratum": "L1",
            "status": "observed", "commit_oid": commit, "affected_crates": [],
            "linked_tags": ["@APP-01"], "causal_parents": [],
            "body": {"kind": "observation", "target_layer": "deterministic_tool",
                     "summary": "added panic-prone shortcut in `file1.rs`", "witness": null}
        });
        let mut file = fs::OpenOptions::new().create(true).append(true).open(path)?;
        writeln!(file, "{finding}")
    };
    let record = || -> Result<GoldenProposeV1, String> {
        let output = run_cli(["babl-f", "propose", "--signal-log", &log, "--record", "--json"])
            .map_err(|e| e.to_string())?;
        serde_json::from_str(&output).map_err(|e| e.to_string())
    };

    append_finding(FIXED_COMMIT_OID).map_err(|e| e.to_string())?;
    assert_eq!(record()?.recorded_event_ids, ["13:1"]);
    run_cli([
        "babl-f",
        "decide",
        "--signal-log",
        &log,
        "--target",
        "13:1",
        "--verdict",
        "reject",
        "--rationale",
        "One occurrence does not justify a new check",
    ])
    .map_err(|e| e.to_string())?;
    assert_eq!(record()?.recorded_event_ids, Vec::<String>::new());

    append_finding("fedcba9876543210fedcba9876543210fedcba98").map_err(|e| e.to_string())?;
    let next = record()?;
    assert_eq!(next.proposals.len(), 1);
    assert_eq!(next.proposals[0].evidence.causal_parents.as_slice().len(), 2);
    Ok(next.recorded_event_ids)
}
