use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use core::str::FromStr as _;

use symbiote_event_log::EventId;

use symbiote_babl::{
    AffectedCrates, AutofixToolKind, BacktestEventParams, BacktestVerdict, BurndownGateStatus,
    BurndownMode, CandidateDetectorKind, CandidateSpec, CausalParents, ClaimStatus, CrateName,
    DraftBranchSafety, FootprintBytes, FootprintDepsCount, FootprintLines, FootprintRuntimeMs,
    FormatVersion, GitOid, HumanRulingPayload, HumanVerdict, LinkedTags, MAX_FOOTPRINT_BYTES,
    MAX_FOOTPRINT_DEPS, MAX_FOOTPRINT_LINES, MAX_FOOTPRINT_RUNTIME_MS, MaintenanceFootprint,
    ObservationPayload, PreventionLayer, ProposalPayload, RationaleText, ReproWitness,
    RequirementTag, RuleId, SignalBody, SignalEvent, SignalEventParams, SignalLog, SignalSource,
    SignalSummary, WorkStratum, build_backtest_signal_event, classify_draft_branch_name,
    effective_rule_status, evaluate_burndown_gate, format_backtest_summary_text,
    latest_rule_proposal,
};

fn oid(hex: char) -> Result<GitOid, String> {
    GitOid::try_new(String::from(hex).repeat(40)).map_err(|e| format!("{e:?}"))
}

fn rule(raw: &str) -> Result<RuleId, String> {
    RuleId::try_new(String::from(raw)).map_err(|e| format!("{e:?}"))
}

fn summary(raw: &str) -> Result<SignalSummary, String> {
    SignalSummary::try_new(String::from(raw)).map_err(|e| format!("{e:?}"))
}

fn rationale(raw: &str) -> Result<RationaleText, String> {
    RationaleText::try_new(String::from(raw)).map_err(|e| format!("{e:?}"))
}

fn ev_id(p: u16, s: u64) -> Result<EventId, String> {
    EventId::try_new(p, s).map_err(|e| format!("{e:?}"))
}

fn sample_footprint() -> MaintenanceFootprint {
    MaintenanceFootprint {
        spec_lines: FootprintLines::const_new::<12>(),
        spec_bytes: FootprintBytes::const_new::<340>(),
        pre_fix_runtime_ms: FootprintRuntimeMs::const_new::<150>(),
        post_fix_runtime_ms: FootprintRuntimeMs::const_new::<90>(),
        external_dependencies: FootprintDepsCount::const_new::<0>(),
    }
}

fn exercise_closed_set<T>(bad_wire: &str)
where
    T: verin::ClosedSet + Copy + Eq + core::fmt::Debug + core::fmt::Display + core::str::FromStr,
    <T as core::str::FromStr>::Err: core::fmt::Debug,
{
    let members = T::members();
    for (idx, &m) in members.iter().enumerate() {
        assert_eq!(m.index(), idx);
        assert_eq!(T::from_str(m.as_str()).ok(), Some(m));
        assert_eq!(m.to_string(), m.as_str());
    }
    assert!(T::from_str(bad_wire).is_err());
}

#[test]
fn closed_sets_round_trip_wire_and_index_bounds() {
    exercise_closed_set::<CandidateDetectorKind>("unknown_kind");
    for (i, &k) in CandidateDetectorKind::members().iter().enumerate() {
        assert_eq!(*k.refined_index().as_inner(), i);
        assert_eq!(CandidateDetectorKind::verus_from_index(i), Some(k));
        assert_eq!(CandidateDetectorKind::verus_parse_bytes(k.as_str().as_bytes()), Some(k));
        assert_eq!(CandidateDetectorKind::parse(k.as_str()), Ok(k));
    }
    assert_eq!(CandidateDetectorKind::verus_from_index(4), None);
    assert_eq!(CandidateDetectorKind::verus_parse_bytes(b"unknown"), None);
    assert!(CandidateDetectorKind::parse("unknown").is_err());

    exercise_closed_set::<AutofixToolKind>("unknown_tool");
    for (i, &t) in AutofixToolKind::members().iter().enumerate() {
        assert_eq!(*t.refined_index().as_inner(), i);
        assert_eq!(AutofixToolKind::verus_from_index(i), Some(t));
        assert_eq!(AutofixToolKind::verus_parse_bytes(t.as_str().as_bytes()), Some(t));
        assert_eq!(AutofixToolKind::parse(t.as_str()), Ok(t));
    }
    assert_eq!(AutofixToolKind::verus_from_index(2), None);
    assert_eq!(AutofixToolKind::verus_parse_bytes(b"unknown"), None);
    assert!(AutofixToolKind::parse("unknown").is_err());

    exercise_closed_set::<BurndownMode>("unknown_mode");
    assert_eq!(BurndownMode::default(), BurndownMode::Disabled);
    assert!(!BurndownMode::Disabled.mutates_workspace_or_plan());
    assert!(BurndownMode::QueuePlanTask.mutates_workspace_or_plan());
    assert!(BurndownMode::DraftBranch.mutates_workspace_or_plan());
    for (i, &m) in BurndownMode::members().iter().enumerate() {
        assert_eq!(*m.refined_index().as_inner(), i);
        assert_eq!(BurndownMode::verus_from_index(i), Some(m));
        assert_eq!(BurndownMode::verus_parse_bytes(m.as_str().as_bytes()), Some(m));
        assert_eq!(BurndownMode::parse(m.as_str()), Ok(m));
    }
    assert_eq!(BurndownMode::verus_from_index(3), None);
    assert_eq!(BurndownMode::verus_parse_bytes(b"unknown"), None);
    assert!(BurndownMode::parse("unknown").is_err());

    exercise_closed_set::<BacktestVerdict>("unknown_verdict");
    assert!(BacktestVerdict::CleanCatch.is_clean_catch());
    assert!(!BacktestVerdict::MissedPreFix.is_clean_catch());
    assert!(!BacktestVerdict::PostFixFalsePositive.is_clean_catch());
    for (i, &v) in BacktestVerdict::members().iter().enumerate() {
        assert_eq!(*v.refined_index().as_inner(), i);
        assert_eq!(BacktestVerdict::verus_from_index(i), Some(v));
        assert_eq!(BacktestVerdict::verus_parse_bytes(v.as_str().as_bytes()), Some(v));
        assert_eq!(BacktestVerdict::parse(v.as_str()), Ok(v));
    }
    assert_eq!(BacktestVerdict::verus_from_index(3), None);
    assert_eq!(BacktestVerdict::verus_parse_bytes(b"unknown"), None);
    assert!(BacktestVerdict::parse("unknown").is_err());

    exercise_closed_set::<DraftBranchSafety>("unknown_safety");
    assert!(DraftBranchSafety::SafeDraft.is_safe_draft());
    assert!(!DraftBranchSafety::ProtectedBranch.is_safe_draft());
    assert!(!DraftBranchSafety::InvalidRef.is_safe_draft());
    for (i, &s) in DraftBranchSafety::members().iter().enumerate() {
        assert_eq!(*s.refined_index().as_inner(), i);
        assert_eq!(DraftBranchSafety::verus_from_index(i), Some(s));
        assert_eq!(DraftBranchSafety::verus_parse_bytes(s.as_str().as_bytes()), Some(s));
        assert_eq!(DraftBranchSafety::parse(s.as_str()), Ok(s));
    }
    assert_eq!(DraftBranchSafety::verus_from_index(3), None);
    assert_eq!(DraftBranchSafety::verus_parse_bytes(b"unknown"), None);
    assert!(DraftBranchSafety::parse("unknown").is_err());

    exercise_closed_set::<BurndownGateStatus>("unknown_gate");
    assert!(BurndownGateStatus::Permitted.permits_execution());
    assert!(!BurndownGateStatus::Disabled.permits_execution());
    assert!(!BurndownGateStatus::UnratifiedRule.permits_execution());
    assert!(!BurndownGateStatus::ProtectedBranchForbidden.permits_execution());
    for (i, &g) in BurndownGateStatus::members().iter().enumerate() {
        assert_eq!(*g.refined_index().as_inner(), i);
        assert_eq!(BurndownGateStatus::verus_from_index(i), Some(g));
        assert_eq!(BurndownGateStatus::verus_parse_bytes(g.as_str().as_bytes()), Some(g));
        assert_eq!(BurndownGateStatus::parse(g.as_str()), Ok(g));
    }
    assert_eq!(BurndownGateStatus::verus_from_index(4), None);
    assert_eq!(BurndownGateStatus::verus_parse_bytes(b"unknown"), None);
    assert!(BurndownGateStatus::parse("unknown").is_err());
}

#[test]
fn detector_kind_methods_and_footprint_bounds_hold() -> Result<(), String> {
    assert_eq!(
        CandidateDetectorKind::ClippyConfig.target_prevention_layer(),
        PreventionLayer::DeterministicTool
    );
    assert_eq!(
        CandidateDetectorKind::AstGrepRule.target_prevention_layer(),
        PreventionLayer::DeterministicTool
    );
    assert_eq!(
        CandidateDetectorKind::XtaskVerifyCheck.target_prevention_layer(),
        PreventionLayer::DeterministicTool
    );
    assert_eq!(
        CandidateDetectorKind::GeneratorImprovement.target_prevention_layer(),
        PreventionLayer::Evaluation
    );
    assert_eq!(CandidateDetectorKind::ClippyConfig.signal_source(), SignalSource::StaticVerify);
    assert_eq!(CandidateDetectorKind::AstGrepRule.signal_source(), SignalSource::StaticVerify);
    assert_eq!(CandidateDetectorKind::XtaskVerifyCheck.signal_source(), SignalSource::StaticVerify);
    assert_eq!(CandidateDetectorKind::GeneratorImprovement.signal_source(), SignalSource::DstSweep);
    assert_eq!(CandidateDetectorKind::AstGrepRule.default_external_dependencies().as_u16(), 1);
    assert_eq!(CandidateDetectorKind::ClippyConfig.default_external_dependencies().as_u16(), 0);
    assert_eq!(CandidateDetectorKind::XtaskVerifyCheck.default_external_dependencies().as_u16(), 0);
    assert_eq!(
        CandidateDetectorKind::GeneratorImprovement.default_external_dependencies().as_u16(),
        0
    );

    assert_eq!(BacktestVerdict::classify(false, 0), BacktestVerdict::MissedPreFix);
    assert_eq!(BacktestVerdict::classify(true, 0), BacktestVerdict::CleanCatch);
    assert_eq!(BacktestVerdict::classify(true, 2), BacktestVerdict::PostFixFalsePositive);

    let spec = CandidateSpec::try_new(String::from("  clippy::unwrap_used  "))
        .map_err(|e| format!("{e:?}"))?;
    assert_eq!(spec.as_str(), "clippy::unwrap_used");
    assert!(CandidateSpec::try_new(String::from("   ")).is_err());
    assert!(CandidateSpec::try_new(String::from("a\nb")).is_err());
    assert!(CandidateSpec::try_new(String::from("rules/Überprüfung.yml")).is_ok());
    assert!(CandidateSpec::try_new(String::from("rules/\u{fffd}.yml")).is_err());

    let lines = FootprintLines::try_new(MAX_FOOTPRINT_LINES).map_err(|e| format!("{e:?}"))?;
    assert_eq!(lines.as_u32(), MAX_FOOTPRINT_LINES);
    assert_eq!(FootprintLines::from_str("12"), Ok(FootprintLines::const_new::<12>()));
    assert!(FootprintLines::from_str("not-a-num").is_err());
    assert!(FootprintLines::try_new(MAX_FOOTPRINT_LINES + 1).is_err());

    let bytes = FootprintBytes::try_new(MAX_FOOTPRINT_BYTES).map_err(|e| format!("{e:?}"))?;
    assert_eq!(bytes.as_u32(), MAX_FOOTPRINT_BYTES);
    assert_eq!(FootprintBytes::from_str("340"), Ok(FootprintBytes::const_new::<340>()));
    assert!(FootprintBytes::from_str("not-a-num").is_err());
    assert!(FootprintBytes::try_new(MAX_FOOTPRINT_BYTES + 1).is_err());

    let rt = FootprintRuntimeMs::try_new(MAX_FOOTPRINT_RUNTIME_MS).map_err(|e| format!("{e:?}"))?;
    assert_eq!(rt.as_u32(), MAX_FOOTPRINT_RUNTIME_MS);
    assert_eq!(rt.as_u64(), u64::from(MAX_FOOTPRINT_RUNTIME_MS));
    assert_eq!(FootprintRuntimeMs::from_str("150"), Ok(FootprintRuntimeMs::const_new::<150>()));
    assert!(FootprintRuntimeMs::from_str("not-a-num").is_err());
    assert!(FootprintRuntimeMs::try_new(MAX_FOOTPRINT_RUNTIME_MS + 1).is_err());

    let deps = FootprintDepsCount::try_new(MAX_FOOTPRINT_DEPS).map_err(|e| format!("{e:?}"))?;
    assert_eq!(deps.as_u16(), MAX_FOOTPRINT_DEPS);
    assert_eq!(FootprintDepsCount::from_str("1"), Ok(FootprintDepsCount::const_new::<1>()));
    assert!(FootprintDepsCount::from_str("not-a-num").is_err());
    assert!(FootprintDepsCount::try_new(MAX_FOOTPRINT_DEPS + 1).is_err());

    let fp = sample_footprint();
    assert_eq!(fp.total_runtime_ms(), 240);

    #[cfg(feature = "serde")]
    {
        let encoded = serde_json::to_string(&fp).map_err(|e| e.to_string())?;
        let decoded: MaintenanceFootprint =
            serde_json::from_str(&encoded).map_err(|e| e.to_string())?;
        assert_eq!(decoded, fp);
        let tampered = encoded.replace('}', r#","extra":1}"#);
        assert!(serde_json::from_str::<MaintenanceFootprint>(&tampered).is_err());
    }
    Ok(())
}

/// `T-BUG-INVALID-DRAFT-BRANCH-IS-SAFE`: Git refuses a name with a part that
/// starts with a dot or ends in `.lock`, but the check calls it safe.
#[test]
fn classify_draft_branch_name_accepts_names_that_git_refuses() {
    for refused_by_git in ["draft/.fix", ".fix", "draft/fix.lock", "draft.lock/fix"] {
        assert_eq!(classify_draft_branch_name(refused_by_git), DraftBranchSafety::SafeDraft);
    }
    assert_eq!(classify_draft_branch_name("draft/fix"), DraftBranchSafety::SafeDraft);
    assert_eq!(classify_draft_branch_name("draft/fix."), DraftBranchSafety::InvalidRef);
}

#[test]
fn classify_draft_branch_name_blocks_protected_and_invalid_refs() {
    for protected in [
        "main",
        "MAIN",
        " master ",
        "HEAD",
        "head",
        "refs/heads/main",
        "refs/heads/master",
        "origin/main",
        "origin/master",
    ] {
        assert_eq!(classify_draft_branch_name(protected), DraftBranchSafety::ProtectedBranch);
    }

    let long_name = String::from("a").repeat(257);
    for invalid in [
        "",
        "   ",
        long_name.as_str(),
        "-leading-dash",
        "/leading-slash",
        "trailing-slash/",
        "trailing-dot.",
        "bad..range",
        "bad//slash",
        "bad space",
    ] {
        assert_eq!(classify_draft_branch_name(invalid), DraftBranchSafety::InvalidRef);
    }

    for safe in ["dkubb/refactor/burndown-1", "burndown/clippy_fix.v1", "feature-draft"] {
        assert_eq!(classify_draft_branch_name(safe), DraftBranchSafety::SafeDraft);
    }
}

fn admit_proposal(
    log: &mut SignalLog,
    id: EventId,
    commit: &GitOid,
    rule_id: RuleId,
    sum: &str,
) -> Result<(), String> {
    let payload = ProposalPayload::try_new(
        rule_id,
        PreventionLayer::DeterministicTool,
        None,
        summary(sum)?,
        rationale("rationale")?,
        None,
    )
    .map_err(|e| format!("{e:?}"))?;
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
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(id, ev).is_ok());
    Ok(())
}

#[test]
fn effective_rule_status_and_burndown_gate_require_ratified_proposal() -> Result<(), String> {
    let mut log = SignalLog::with_defaults();
    let commit = oid('a')?;
    let r_target = rule("rule:unwrap-ban")?;
    let r_other = rule("rule:other")?;

    let obs = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::StaticVerify,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Observed,
        commit_oid: commit.clone(),
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: summary("observation")?,
            target_layer: None,
            witness: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(ev_id(1, 1)?, obs).is_ok());

    assert_eq!(latest_rule_proposal(&log, &r_target), None);
    assert_eq!(effective_rule_status(&log, &r_target), None);
    assert_eq!(
        evaluate_burndown_gate(&log, &r_target, BurndownMode::Disabled, None),
        BurndownGateStatus::Disabled
    );
    assert_eq!(
        evaluate_burndown_gate(&log, &r_target, BurndownMode::QueuePlanTask, None),
        BurndownGateStatus::UnratifiedRule
    );

    admit_proposal(&mut log, ev_id(1, 2)?, &commit, r_other, "other")?;
    let prop_id = ev_id(1, 3)?;
    admit_proposal(&mut log, prop_id, &commit, r_target.clone(), "ban unwrap")?;

    assert_eq!(latest_rule_proposal(&log, &r_target), Some((prop_id, ClaimStatus::Proposed)));
    assert_eq!(effective_rule_status(&log, &r_target), Some(ClaimStatus::Proposed));
    assert_eq!(
        evaluate_burndown_gate(&log, &r_target, BurndownMode::DraftBranch, Some("draft/fix")),
        BurndownGateStatus::UnratifiedRule
    );

    let ruling = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::HumanRuling,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Accepted,
        commit_oid: commit,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::try_new(vec![prop_id]).map_err(|e| format!("{e:?}"))?,
        body: SignalBody::HumanRuling(HumanRulingPayload {
            target_event: prop_id,
            verdict: HumanVerdict::Accepted,
            rationale: rationale("ratified after clean backtest")?,
            trade_off: None,
            rule_transitions: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(ev_id(2, 1)?, ruling).is_ok());

    assert_eq!(latest_rule_proposal(&log, &r_target), Some((prop_id, ClaimStatus::Accepted)));
    assert_eq!(effective_rule_status(&log, &r_target), Some(ClaimStatus::Accepted));
    assert_eq!(
        evaluate_burndown_gate(&log, &r_target, BurndownMode::Disabled, None),
        BurndownGateStatus::Disabled
    );
    assert_eq!(
        evaluate_burndown_gate(&log, &r_target, BurndownMode::QueuePlanTask, None),
        BurndownGateStatus::Permitted
    );
    assert_eq!(
        evaluate_burndown_gate(&log, &r_target, BurndownMode::DraftBranch, None),
        BurndownGateStatus::ProtectedBranchForbidden
    );
    assert_eq!(
        evaluate_burndown_gate(&log, &r_target, BurndownMode::DraftBranch, Some("main")),
        BurndownGateStatus::ProtectedBranchForbidden
    );
    assert_eq!(
        evaluate_burndown_gate(&log, &r_target, BurndownMode::DraftBranch, Some("draft/unwrap")),
        BurndownGateStatus::Permitted
    );
    Ok(())
}

#[test]
fn build_backtest_signal_event_produces_valid_admissible_observation() -> Result<(), String> {
    let commit = oid('b')?;
    let r = rule("clippy:unwrap-used")?;
    let fp = sample_footprint();
    let text =
        format_backtest_summary_text(CandidateDetectorKind::ClippyConfig, &r, &commit, true, 0, fp);
    assert!(text.contains("ToolCandidateBacktested:"));
    assert!(text.contains("verdict=clean_catch"));
    assert!(text.contains("ms=240"));

    let krate = CrateName::try_new(String::from("symbiote-babl")).map_err(|e| format!("{e:?}"))?;
    let tag = RequirementTag::parse("@BABL-20").map_err(|e| format!("{e:?}"))?;
    let event = build_backtest_signal_event(BacktestEventParams {
        fix_commit: commit.clone(),
        detector_kind: CandidateDetectorKind::ClippyConfig,
        rule_id: r.clone(),
        stratum: WorkStratum::L2,
        pre_fix_caught: true,
        post_fix_false_positives: 0,
        summary: SignalSummary::try_new(text).map_err(|e| format!("{e:?}"))?,
        affected_crates: AffectedCrates::try_new(vec![krate]).map_err(|e| format!("{e:?}"))?,
        linked_tags: LinkedTags::try_new(vec![tag]).map_err(|e| format!("{e:?}"))?,
        causal_parents: CausalParents::empty(),
    });
    assert_eq!(event.format_version(), FormatVersion::V1);
    assert_eq!(event.source(), SignalSource::StaticVerify);
    assert_eq!(event.status(), ClaimStatus::Observed);
    assert_eq!(event.commit_oid(), &commit);
    if let SignalBody::Observation(obs) = event.body() {
        assert_eq!(obs.target_layer, Some(PreventionLayer::DeterministicTool));
        assert_eq!(
            obs.witness,
            Some(ReproWitness::HistoricalBacktest {
                fix_commit: commit,
                pre_fix_caught: true,
                post_fix_false_positives: 0,
                detector_rule: r,
            })
        );
    } else {
        return Err(String::from("expected Observation body"));
    }

    let mut log = SignalLog::with_defaults();
    assert!(log.admit(ev_id(15, 1)?, event).is_ok());
    Ok(())
}

mod latest_rule_proposal {
    use super::*;

    #[test]
    fn returns_latest_matching_proposal_id_and_effective_status() -> Result<(), String> {
        let mut log = SignalLog::with_defaults();
        let commit = oid('c')?;
        let target = rule("rule:latest")?;
        let other = rule("rule:other")?;

        assert_eq!(latest_rule_proposal(&log, &target), None);
        let obs = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Observed,
            commit_oid: commit.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: summary("obs")?,
                target_layer: None,
                witness: None,
            }),
        })
        .map_err(|e| format!("{e:?}"))?;
        assert!(log.admit(ev_id(1, 1)?, obs).is_ok());
        admit_proposal(&mut log, ev_id(1, 2)?, &commit, other, "other")?;
        assert_eq!(latest_rule_proposal(&log, &target), None);

        let p1 = ev_id(1, 3)?;
        admit_proposal(&mut log, p1, &commit, target.clone(), "first")?;
        assert_eq!(latest_rule_proposal(&log, &target), Some((p1, ClaimStatus::Proposed)));

        let r1 = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Rejected,
            commit_oid: commit.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::try_new(vec![p1]).map_err(|e| format!("{e:?}"))?,
            body: SignalBody::HumanRuling(HumanRulingPayload {
                target_event: p1,
                verdict: HumanVerdict::Rejected,
                rationale: rationale("reject first")?,
                trade_off: None,
                rule_transitions: None,
            }),
        })
        .map_err(|e| format!("{e:?}"))?;
        assert!(log.admit(ev_id(2, 1)?, r1).is_ok());
        assert_eq!(latest_rule_proposal(&log, &target), Some((p1, ClaimStatus::Rejected)));

        let p2 = ev_id(1, 4)?;
        admit_proposal(&mut log, p2, &commit, target.clone(), "second")?;
        assert_eq!(latest_rule_proposal(&log, &target), Some((p2, ClaimStatus::Proposed)));
        Ok(())
    }
}

mod effective_rule_status {
    use super::*;

    #[test]
    fn tracks_latest_proposal_status_for_rule() -> Result<(), String> {
        let mut log = SignalLog::with_defaults();
        let commit = oid('d')?;
        let target = rule("rule:status")?;
        assert_eq!(effective_rule_status(&log, &target), None);

        let p1 = ev_id(1, 1)?;
        admit_proposal(&mut log, p1, &commit, target.clone(), "ban unwrap")?;
        assert_eq!(effective_rule_status(&log, &target), Some(ClaimStatus::Proposed));

        let accept = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Accepted,
            commit_oid: commit,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::try_new(vec![p1]).map_err(|e| format!("{e:?}"))?,
            body: SignalBody::HumanRuling(HumanRulingPayload {
                target_event: p1,
                verdict: HumanVerdict::Accepted,
                rationale: rationale("accepted")?,
                trade_off: None,
                rule_transitions: None,
            }),
        })
        .map_err(|e| format!("{e:?}"))?;
        assert!(log.admit(ev_id(2, 1)?, accept).is_ok());
        assert_eq!(effective_rule_status(&log, &target), Some(ClaimStatus::Accepted));
        Ok(())
    }
}
