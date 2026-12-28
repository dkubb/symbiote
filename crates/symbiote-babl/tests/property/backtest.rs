use alloc::string::{String, ToString};
use alloc::vec;
use core::str::FromStr as _;

use proptest::prelude::*;
use symbiote_event_log::EventId;
use verin::ClosedSet as _;

use symbiote_babl::{
    AffectedCrates, AutofixToolKind, BacktestEventParams, BacktestVerdict, BurndownGateStatus,
    BurndownMode, CandidateDetectorKind, CandidateSpec, CausalParents, ClaimStatus,
    DraftBranchSafety, FootprintBytes, FootprintDepsCount, FootprintLines, FootprintRuntimeMs,
    FormatVersion, GitOid, HumanRulingPayload, HumanVerdict, LinkedTags, MAX_FOOTPRINT_BYTES,
    MAX_FOOTPRINT_DEPS, MAX_FOOTPRINT_LINES, MAX_FOOTPRINT_RUNTIME_MS, MaintenanceFootprint,
    ObservationPayload, PreventionLayer, ProposalPayload, RationaleText, ReproWitness, RuleId,
    SignalBody, SignalEvent, SignalEventParams, SignalLog, SignalSource, SignalSummary,
    WorkStratum, build_backtest_signal_event, classify_draft_branch_name, effective_rule_status,
    evaluate_burndown_gate, format_backtest_summary_text, latest_rule_proposal,
};

fn oid_from_byte(b: u8) -> Option<GitOid> {
    let hex_digit = char::from_digit(u32::from(b % 16), 16)?;
    let mut s = String::with_capacity(40);
    for _ in 0..40 {
        s.push(hex_digit);
    }
    GitOid::try_new(s).ok()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn closed_sets_and_footprint_domains_enforce_bounds_and_round_trip(
        lines in 0u32..=MAX_FOOTPRINT_LINES,
        bytes in 0u32..=MAX_FOOTPRINT_BYTES,
        pre_ms in 0u32..=MAX_FOOTPRINT_RUNTIME_MS,
        post_ms in 0u32..=MAX_FOOTPRINT_RUNTIME_MS,
        deps in 0u16..=MAX_FOOTPRINT_DEPS,
        pre_caught in any::<bool>(),
        post_fp in 0u32..4,
        oid_seed in any::<u8>(),
        stratum in prop::sample::select(WorkStratum::members()),
        kind in prop::sample::select(CandidateDetectorKind::members()),
        tool in prop::sample::select(AutofixToolKind::members()),
        mode in prop::sample::select(BurndownMode::members()),
    ) {
        // Closed sets full round-trips + invalid indices/bytes
        for (i, &k) in CandidateDetectorKind::members().iter().enumerate() {
            prop_assert_eq!(k.index(), i);
            prop_assert_eq!(*k.refined_index().as_inner(), i);
            prop_assert_eq!(CandidateDetectorKind::verus_from_index(i), Some(k));
            prop_assert_eq!(CandidateDetectorKind::verus_parse_bytes(k.as_str().as_bytes()), Some(k));
            prop_assert_eq!(CandidateDetectorKind::parse(k.as_str()), Ok(k));
            prop_assert_eq!(CandidateDetectorKind::from_str(k.as_str()), Ok(k));
            prop_assert_eq!(k.to_string(), k.as_str());
        }
        prop_assert_eq!(CandidateDetectorKind::verus_from_index(4), None);
        prop_assert_eq!(CandidateDetectorKind::verus_parse_bytes(b"bad"), None);
        prop_assert!(CandidateDetectorKind::parse("bad").is_err());

        for (i, &t) in AutofixToolKind::members().iter().enumerate() {
            prop_assert_eq!(t.index(), i);
            prop_assert_eq!(*t.refined_index().as_inner(), i);
            prop_assert_eq!(AutofixToolKind::verus_from_index(i), Some(t));
            prop_assert_eq!(AutofixToolKind::verus_parse_bytes(t.as_str().as_bytes()), Some(t));
            prop_assert_eq!(AutofixToolKind::parse(t.as_str()), Ok(t));
            prop_assert_eq!(AutofixToolKind::from_str(t.as_str()), Ok(t));
            prop_assert_eq!(t.to_string(), t.as_str());
        }
        prop_assert_eq!(AutofixToolKind::verus_from_index(2), None);
        prop_assert_eq!(AutofixToolKind::verus_parse_bytes(b"bad"), None);
        prop_assert!(AutofixToolKind::parse("bad").is_err());
        let _ = tool;

        prop_assert_eq!(BurndownMode::default(), BurndownMode::Disabled);
        prop_assert_eq!(mode.mutates_workspace_or_plan(), mode != BurndownMode::Disabled);
        for (i, &m) in BurndownMode::members().iter().enumerate() {
            prop_assert_eq!(m.index(), i);
            prop_assert_eq!(*m.refined_index().as_inner(), i);
            prop_assert_eq!(BurndownMode::verus_from_index(i), Some(m));
            prop_assert_eq!(BurndownMode::verus_parse_bytes(m.as_str().as_bytes()), Some(m));
            prop_assert_eq!(BurndownMode::parse(m.as_str()), Ok(m));
            prop_assert_eq!(BurndownMode::from_str(m.as_str()), Ok(m));
            prop_assert_eq!(m.to_string(), m.as_str());
        }
        prop_assert_eq!(BurndownMode::verus_from_index(3), None);
        prop_assert_eq!(BurndownMode::verus_parse_bytes(b"bad"), None);
        prop_assert!(BurndownMode::parse("bad").is_err());

        for (i, &v) in BacktestVerdict::members().iter().enumerate() {
            prop_assert_eq!(v.index(), i);
            prop_assert_eq!(*v.refined_index().as_inner(), i);
            prop_assert_eq!(BacktestVerdict::verus_from_index(i), Some(v));
            prop_assert_eq!(BacktestVerdict::verus_parse_bytes(v.as_str().as_bytes()), Some(v));
            prop_assert_eq!(BacktestVerdict::parse(v.as_str()), Ok(v));
            prop_assert_eq!(BacktestVerdict::from_str(v.as_str()), Ok(v));
            prop_assert_eq!(v.to_string(), v.as_str());
        }
        prop_assert_eq!(BacktestVerdict::verus_from_index(3), None);
        prop_assert_eq!(BacktestVerdict::verus_parse_bytes(b"bad"), None);
        prop_assert!(BacktestVerdict::parse("bad").is_err());

        for (i, &s) in DraftBranchSafety::members().iter().enumerate() {
            prop_assert_eq!(s.index(), i);
            prop_assert_eq!(*s.refined_index().as_inner(), i);
            prop_assert_eq!(DraftBranchSafety::verus_from_index(i), Some(s));
            prop_assert_eq!(DraftBranchSafety::verus_parse_bytes(s.as_str().as_bytes()), Some(s));
            prop_assert_eq!(DraftBranchSafety::parse(s.as_str()), Ok(s));
            prop_assert_eq!(DraftBranchSafety::from_str(s.as_str()), Ok(s));
            prop_assert_eq!(s.to_string(), s.as_str());
            prop_assert_eq!(s.is_safe_draft(), s == DraftBranchSafety::SafeDraft);
        }
        prop_assert_eq!(DraftBranchSafety::verus_from_index(3), None);
        prop_assert_eq!(DraftBranchSafety::verus_parse_bytes(b"bad"), None);
        prop_assert!(DraftBranchSafety::parse("bad").is_err());

        for (i, &g) in BurndownGateStatus::members().iter().enumerate() {
            prop_assert_eq!(g.index(), i);
            prop_assert_eq!(*g.refined_index().as_inner(), i);
            prop_assert_eq!(BurndownGateStatus::verus_from_index(i), Some(g));
            prop_assert_eq!(BurndownGateStatus::verus_parse_bytes(g.as_str().as_bytes()), Some(g));
            prop_assert_eq!(BurndownGateStatus::parse(g.as_str()), Ok(g));
            prop_assert_eq!(BurndownGateStatus::from_str(g.as_str()), Ok(g));
            prop_assert_eq!(g.to_string(), g.as_str());
            prop_assert_eq!(g.permits_execution(), g == BurndownGateStatus::Permitted);
        }
        prop_assert_eq!(BurndownGateStatus::verus_from_index(4), None);
        prop_assert_eq!(BurndownGateStatus::verus_parse_bytes(b"bad"), None);
        prop_assert!(BurndownGateStatus::parse("bad").is_err());

        // Detector kind methods
        let expected_layer = match kind {
            CandidateDetectorKind::GeneratorImprovement => PreventionLayer::Evaluation,
            CandidateDetectorKind::ClippyConfig
            | CandidateDetectorKind::AstGrepRule
            | CandidateDetectorKind::XtaskVerifyCheck => PreventionLayer::DeterministicTool,
        };
        prop_assert_eq!(kind.target_prevention_layer(), expected_layer);
        let expected_src = match kind {
            CandidateDetectorKind::GeneratorImprovement => SignalSource::DstSweep,
            CandidateDetectorKind::ClippyConfig
            | CandidateDetectorKind::AstGrepRule
            | CandidateDetectorKind::XtaskVerifyCheck => SignalSource::StaticVerify,
        };
        prop_assert_eq!(kind.signal_source(), expected_src);
        prop_assert_eq!(
            kind.default_external_dependencies().as_u16(),
            u16::from(kind == CandidateDetectorKind::AstGrepRule)
        );

        let verdict = BacktestVerdict::classify(pre_caught, post_fp);
        prop_assert_eq!(verdict.is_clean_catch(), pre_caught && post_fp == 0);

        // Domain types
        let spec = CandidateSpec::try_new(String::from("clippy::unwrap_used"));
        prop_assert!(spec.is_ok());
        prop_assert!(CandidateSpec::try_new(String::new()).is_err());

        let fl = FootprintLines::try_new(lines).ok();
        let fb = FootprintBytes::try_new(bytes).ok();
        let fp_pre = FootprintRuntimeMs::try_new(pre_ms).ok();
        let fp_post = FootprintRuntimeMs::try_new(post_ms).ok();
        let fd = FootprintDepsCount::try_new(deps).ok();
        prop_assert_eq!(FootprintLines::from_str(&lines.to_string()).ok(), fl);
        prop_assert!(FootprintLines::from_str("bad").is_err());
        prop_assert_eq!(FootprintBytes::from_str(&bytes.to_string()).ok(), fb);
        prop_assert!(FootprintBytes::from_str("bad").is_err());
        prop_assert_eq!(FootprintRuntimeMs::from_str(&pre_ms.to_string()).ok(), fp_pre);
        prop_assert!(FootprintRuntimeMs::from_str("bad").is_err());
        prop_assert_eq!(FootprintDepsCount::from_str(&deps.to_string()).ok(), fd);
        prop_assert!(FootprintDepsCount::from_str("bad").is_err());
        prop_assert!(FootprintLines::try_new(MAX_FOOTPRINT_LINES + 1).is_err());
        prop_assert!(FootprintBytes::try_new(MAX_FOOTPRINT_BYTES + 1).is_err());
        prop_assert!(FootprintRuntimeMs::try_new(MAX_FOOTPRINT_RUNTIME_MS + 1).is_err());
        prop_assert!(FootprintDepsCount::try_new(MAX_FOOTPRINT_DEPS + 1).is_err());

        if let (Some(spec_lines), Some(spec_bytes), Some(pre_fix_runtime_ms), Some(post_fix_runtime_ms), Some(external_dependencies)) =
            (fl, fb, fp_pre, fp_post, fd)
        {
            prop_assert_eq!(spec_lines.as_u32(), lines);
            prop_assert_eq!(spec_bytes.as_u32(), bytes);
            prop_assert_eq!(pre_fix_runtime_ms.as_u32(), pre_ms);
            prop_assert_eq!(post_fix_runtime_ms.as_u64(), u64::from(post_ms));
            prop_assert_eq!(external_dependencies.as_u16(), deps);

            let footprint = MaintenanceFootprint {
                spec_lines,
                spec_bytes,
                pre_fix_runtime_ms,
                post_fix_runtime_ms,
                external_dependencies,
            };
            prop_assert_eq!(footprint.total_runtime_ms(), u64::from(pre_ms) + u64::from(post_ms));

            #[cfg(feature = "serde")]
            {
                let json = serde_json::to_string(&footprint).ok();
                prop_assert!(json.is_some());
                if let Some(encoded) = json {
                    let round: Option<MaintenanceFootprint> = serde_json::from_str(&encoded).ok();
                    prop_assert_eq!(round, Some(footprint));
                    let tampered = encoded.replace('}', r#","extra":1}"#);
                    prop_assert!(serde_json::from_str::<MaintenanceFootprint>(&tampered).is_err());
                }
            }

            if let (Some(commit), Ok(rule_id)) = (oid_from_byte(oid_seed), RuleId::try_new(String::from("rule:prop"))) {
                let text = format_backtest_summary_text(kind, &rule_id, &commit, pre_caught, post_fp, footprint);
                if let Ok(sum) = SignalSummary::try_new(text) {
                    let ev = build_backtest_signal_event(BacktestEventParams {
                        fix_commit: commit.clone(),
                        detector_kind: kind,
                        rule_id: rule_id.clone(),
                        stratum,
                        pre_fix_caught: pre_caught,
                        post_fix_false_positives: post_fp,
                        summary: sum,
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: CausalParents::empty(),
                    });
                    prop_assert_eq!(ev.format_version(), FormatVersion::V1);
                    prop_assert_eq!(ev.status(), ClaimStatus::Observed);
                    prop_assert_eq!(ev.source(), expected_src);
                    if let SignalBody::Observation(obs) = ev.body() {
                        prop_assert_eq!(
                            obs.witness.as_ref(),
                            Some(&ReproWitness::HistoricalBacktest {
                                fix_commit: commit,
                                pre_fix_caught: pre_caught,
                                post_fix_false_positives: post_fp,
                                detector_rule: rule_id,
                            })
                        );
                    } else {
                        prop_assert!(false);
                    }
                }
            }
        }
    }

    #[test]
    fn burndown_gate_and_branch_classifier_fail_closed_across_log_states(
        ratify in any::<bool>(),
        mode in prop::sample::select(BurndownMode::members()),
        branch_choice in 0usize..12,
    ) {
        let long_branch = String::from("x").repeat(257);
        let branch_candidates: [Option<&str>; 12] = [
            None,
            Some(""),
            Some(long_branch.as_str()),
            Some("-bad"),
            Some("/bad"),
            Some("bad/"),
            Some("bad."),
            Some("a..b"),
            Some("a//b"),
            Some("a b"),
            Some("main"),
            Some("draft/safe-fix_1.0"),
        ];
        let branch = branch_candidates[branch_choice];
        if let Some(b) = branch {
            let safety = classify_draft_branch_name(b);
            if b == "main" {
                prop_assert_eq!(safety, DraftBranchSafety::ProtectedBranch);
            } else if b == "draft/safe-fix_1.0" {
                prop_assert_eq!(safety, DraftBranchSafety::SafeDraft);
            } else {
                prop_assert_eq!(safety, DraftBranchSafety::InvalidRef);
            }
        }

        let mut log = SignalLog::with_defaults();
        if let (Some(commit), Ok(r_target), Ok(r_other), Ok(sum), Ok(rat), Ok(id_obs), Ok(id_other), Ok(id_prop), Ok(id_ruling)) = (
            oid_from_byte(1),
            RuleId::try_new(String::from("rule:target")),
            RuleId::try_new(String::from("rule:other")),
            SignalSummary::try_new(String::from("summary")),
            RationaleText::try_new(String::from("rationale")),
            EventId::try_new(1, 1),
            EventId::try_new(1, 2),
            EventId::try_new(1, 3),
            EventId::try_new(2, 1),
        ) {
            // Empty log => None
            prop_assert_eq!(latest_rule_proposal(&log, &r_target), None);
            prop_assert_eq!(effective_rule_status(&log, &r_target), None);
            if let Ok(obs) = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: commit.clone(),
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: sum.clone(),
                    target_layer: None,
                    witness: None,
                }),
            }) {
                prop_assert!(log.admit(id_obs, obs).is_ok());
            }
            if let Ok(p_other) = ProposalPayload::try_new(
                r_other,
                PreventionLayer::DeterministicTool,
                None,
                sum.clone(),
                rat.clone(),
                None,
            ) && let Ok(ev_other) = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Proposed,
                commit_oid: commit.clone(),
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Proposal(p_other),
            }) {
                prop_assert!(log.admit(id_other, ev_other).is_ok());
            }
            if let Ok(p_target) = ProposalPayload::try_new(
                r_target.clone(),
                PreventionLayer::DeterministicTool,
                None,
                sum,
                rat.clone(),
                None,
            ) && let Ok(ev_prop) = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Proposed,
                commit_oid: commit.clone(),
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Proposal(p_target),
            }) {
                prop_assert!(log.admit(id_prop, ev_prop).is_ok());
            }

            if ratify
                && let Ok(parents) = CausalParents::try_new(vec![id_prop])
                && let Ok(ruling) = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::HumanRuling,
                    stratum: WorkStratum::L2,
                    status: ClaimStatus::Accepted,
                    commit_oid: commit,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: parents,
                    body: SignalBody::HumanRuling(HumanRulingPayload {
                        target_event: id_prop,
                        verdict: HumanVerdict::Accepted,
                        rationale: rat,
                        trade_off: None,
                        rule_transitions: None,
                    }),
                })
            {
                prop_assert!(log.admit(id_ruling, ruling).is_ok());
            }

            let expected_status = if ratify { ClaimStatus::Accepted } else { ClaimStatus::Proposed };
            prop_assert_eq!(latest_rule_proposal(&log, &r_target), Some((id_prop, expected_status)));
            prop_assert_eq!(effective_rule_status(&log, &r_target), Some(expected_status));

            let gate = evaluate_burndown_gate(&log, &r_target, mode, branch);
            let branch_safe = branch.is_some_and(|b| classify_draft_branch_name(b).is_safe_draft());
            let expected_gate = match mode {
                BurndownMode::Disabled => BurndownGateStatus::Disabled,
                BurndownMode::QueuePlanTask => {
                    if ratify {
                        BurndownGateStatus::Permitted
                    } else {
                        BurndownGateStatus::UnratifiedRule
                    }
                }
                BurndownMode::DraftBranch => {
                    if !ratify {
                        BurndownGateStatus::UnratifiedRule
                    } else if !branch_safe {
                        BurndownGateStatus::ProtectedBranchForbidden
                    } else {
                        BurndownGateStatus::Permitted
                    }
                }
            };
            prop_assert_eq!(gate, expected_gate);
        }
    }
}

mod latest_rule_proposal {
    use super::*;

    proptest! {
        #[test]
        fn returns_none_without_proposal_and_latest_id_with_effective_status(
            add_second in any::<bool>(),
            verdict in prop::option::of(prop::sample::select(HumanVerdict::members())),
        ) {
            let mut log = SignalLog::with_defaults();
            if let (Some(commit), Ok(target), Ok(other), Ok(sum), Ok(rat)) = (
                oid_from_byte(5),
                RuleId::try_new(String::from("rule:prop-latest")),
                RuleId::try_new(String::from("rule:prop-other")),
                SignalSummary::try_new(String::from("summary")),
                RationaleText::try_new(String::from("rationale")),
            ) {
                prop_assert_eq!(latest_rule_proposal(&log, &target), None);
                if let (Ok(id_obs), Ok(obs)) = (
                    EventId::try_new(1, 1),
                    SignalEvent::try_new(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::StaticVerify,
                        stratum: WorkStratum::L2,
                        status: ClaimStatus::Observed,
                        commit_oid: commit.clone(),
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: CausalParents::empty(),
                        body: SignalBody::Observation(ObservationPayload {
                            summary: sum.clone(),
                            target_layer: None,
                            witness: None,
                        }),
                    }),
                ) {
                    prop_assert!(log.admit(id_obs, obs).is_ok());
                }
                if let (Ok(id_other), Ok(p_other)) = (
                    EventId::try_new(1, 2),
                    ProposalPayload::try_new(
                        other,
                        PreventionLayer::DeterministicTool,
                        None,
                        sum.clone(),
                        rat.clone(),
                        None,
                    ),
                ) && let Ok(ev_other) = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::StaticVerify,
                    stratum: WorkStratum::L2,
                    status: ClaimStatus::Proposed,
                    commit_oid: commit.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: SignalBody::Proposal(p_other),
                }) {
                    prop_assert!(log.admit(id_other, ev_other).is_ok());
                }
                prop_assert_eq!(latest_rule_proposal(&log, &target), None);

                if let (Ok(p1), Ok(p1_payload)) = (
                    EventId::try_new(1, 3),
                    ProposalPayload::try_new(
                        target.clone(),
                        PreventionLayer::DeterministicTool,
                        None,
                        sum.clone(),
                        rat.clone(),
                        None,
                    ),
                ) && let Ok(ev1) = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::StaticVerify,
                    stratum: WorkStratum::L2,
                    status: ClaimStatus::Proposed,
                    commit_oid: commit.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: SignalBody::Proposal(p1_payload),
                }) {
                    prop_assert!(log.admit(p1, ev1).is_ok());
                    let mut latest_id = p1;
                    if add_second
                        && let (Ok(p2), Ok(p2_payload)) = (
                            EventId::try_new(1, 4),
                            ProposalPayload::try_new(
                                target.clone(),
                                PreventionLayer::DeterministicTool,
                                None,
                                sum,
                                rat.clone(),
                                None,
                            ),
                        )
                        && let Ok(ev2) = SignalEvent::try_new(SignalEventParams {
                            format_version: FormatVersion::V1,
                            source: SignalSource::StaticVerify,
                            stratum: WorkStratum::L2,
                            status: ClaimStatus::Proposed,
                            commit_oid: commit.clone(),
                            affected_crates: AffectedCrates::empty(),
                            linked_tags: LinkedTags::empty(),
                            causal_parents: CausalParents::empty(),
                            body: SignalBody::Proposal(p2_payload),
                        })
                    {
                        prop_assert!(log.admit(p2, ev2).is_ok());
                        latest_id = p2;
                    }

                    let mut expected_status = ClaimStatus::Proposed;
                    if let Some(v) = verdict
                        && v != HumanVerdict::Deferred
                        && let (Ok(rid), Ok(parents)) =
                            (EventId::try_new(2, 1), CausalParents::try_new(vec![latest_id]))
                        && let Ok(r_ev) = SignalEvent::try_new(SignalEventParams {
                            format_version: FormatVersion::V1,
                            source: SignalSource::HumanRuling,
                            stratum: WorkStratum::L2,
                            status: v.resulting_claim_status(),
                            commit_oid: commit,
                            affected_crates: AffectedCrates::empty(),
                            linked_tags: LinkedTags::empty(),
                            causal_parents: parents,
                            body: SignalBody::HumanRuling(HumanRulingPayload {
                                target_event: latest_id,
                                verdict: v,
                                rationale: rat,
                                trade_off: None,
                                rule_transitions: None,
                            }),
                        })
                    {
                        prop_assert!(log.admit(rid, r_ev).is_ok());
                        expected_status = v.resulting_claim_status();
                    }
                    prop_assert_eq!(
                        latest_rule_proposal(&log, &target),
                        Some((latest_id, expected_status))
                    );
                }
            }
        }
    }
}

mod effective_rule_status {
    use super::*;

    proptest! {
        #[test]
        fn equals_status_component_of_latest_rule_proposal(
            add_proposal in any::<bool>(),
            verdict in prop::option::of(prop::sample::select(HumanVerdict::members())),
        ) {
            let mut log = SignalLog::with_defaults();
            if let (Some(commit), Ok(target), Ok(sum), Ok(rat)) = (
                oid_from_byte(7),
                RuleId::try_new(String::from("rule:prop-status")),
                SignalSummary::try_new(String::from("summary")),
                RationaleText::try_new(String::from("rationale")),
            ) {
                if add_proposal
                    && let (Ok(pid), Ok(payload)) = (
                        EventId::try_new(1, 1),
                        ProposalPayload::try_new(
                            target.clone(),
                            PreventionLayer::DeterministicTool,
                            None,
                            sum,
                            rat.clone(),
                            None,
                        ),
                    )
                    && let Ok(ev) = SignalEvent::try_new(SignalEventParams {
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
                {
                    prop_assert!(log.admit(pid, ev).is_ok());
                    if let Some(v) = verdict
                        && v != HumanVerdict::Deferred
                        && let (Ok(rid), Ok(parents)) =
                            (EventId::try_new(2, 1), CausalParents::try_new(vec![pid]))
                        && let Ok(r_ev) = SignalEvent::try_new(SignalEventParams {
                            format_version: FormatVersion::V1,
                            source: SignalSource::HumanRuling,
                            stratum: WorkStratum::L2,
                            status: v.resulting_claim_status(),
                            commit_oid: commit,
                            affected_crates: AffectedCrates::empty(),
                            linked_tags: LinkedTags::empty(),
                            causal_parents: parents,
                            body: SignalBody::HumanRuling(HumanRulingPayload {
                                target_event: pid,
                                verdict: v,
                                rationale: rat,
                                trade_off: None,
                                rule_transitions: None,
                            }),
                        })
                    {
                        prop_assert!(log.admit(rid, r_ev).is_ok());
                    }
                }
                prop_assert_eq!(
                    effective_rule_status(&log, &target),
                    latest_rule_proposal(&log, &target).map(|(_, st)| st)
                );
            }
        }
    }
}
