//! Integration scenarios binding `@BABL-17`, `@BABL-18`, and `@BABL-19` from
//! `spec/features/babl.feature` plus V1 golden fixture compatibility checks.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use symbiote::{
    BablFPreferenceCounts, OutputFormat, decode_babl_f_signal_log_str, format_babl_f_decide,
    format_babl_f_propose, format_babl_f_report, run_cli,
};
use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CompactionProposal, CrateName, FormatVersion,
    GitOid, HumanVerdict, LinkedTags, ObservationPayload, OrthogonalChallenge,
    PreferenceAlignmentFinding, PreferenceRule, PreferenceStatus, PreferenceTension,
    PreventionLayer, PromotionProposal, RationaleText, RequirementTag, RetirementGateStatus,
    RuleId, SignalBody, SignalEvent, SignalEventParams, SignalLog, SignalSource, SignalSummary,
    WeaknessCluster, WorkStratum,
};
use symbiote_event_log::EventId;
use symbiote_runtime::encode_babl_signal_record;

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

    let _ = (format_babl_f_report, format_babl_f_propose, format_babl_f_decide, OutputFormat::Json);
    drop(fs::remove_dir_all(&dir));
    Ok(())
}
