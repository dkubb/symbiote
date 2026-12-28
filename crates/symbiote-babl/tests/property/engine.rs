use alloc::format;
use alloc::string::String;
use alloc::vec;
use proptest::prelude::*;
use symbiote_event_log::EventId;

use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FailureClass, FormatVersion, GitOid,
    HumanVerdict, LinkedTags, MutantSpec, MutationExitCheck, ObservationPayload,
    OrthogonalChallengeKind, PreferenceRule, PreferenceStatus, PreferenceTension, PreventionLayer,
    ProposalPayload, RationaleText, ReproWitness, RequirementTag, RuleId, RuleTransition,
    RuleTransitionKind, RuleTransitions, RulingError, RulingRequest, SignalBody, SignalEvent,
    SignalEventParams, SignalLane, SignalLog, SignalSource, SignalSummary, TradeOffCaseStudy,
    WorkStratum, analyze_signal_log, apply_human_ruling, classify_observation_failure_class,
    effective_claim_status, plan_promotions, resolve_preference_states,
};
#[cfg(feature = "serde")]
use symbiote_babl::{PromotionPlan, PromotionReport};

fn oid() -> Result<GitOid, TestCaseError> {
    GitOid::try_new("c".repeat(40)).map_err(|e| TestCaseError::fail(format!("{e:?}")))
}

proptest! {
    #[test]
    fn failure_class_and_lane_closed_sets_round_trip(
        class in prop::sample::select(FailureClass::members()),
        lane in prop::sample::select(SignalLane::members()),
        kind in prop::sample::select(OrthogonalChallengeKind::members()),
        src in prop::sample::select(SignalSource::members()),
        hint in prop::option::of(prop::sample::select(PreventionLayer::members())),
        msg_idx in 0usize..5,
    ) {
        prop_assert_eq!(FailureClass::parse(class.as_str()), Ok(class));
        prop_assert_eq!(SignalLane::parse(lane.as_str()), Ok(lane));
        prop_assert_eq!(OrthogonalChallengeKind::parse(kind.as_str()), Ok(kind));

        let msgs = ["unsafe code", "soft limit hit", "clippy lint", "plain note", "invalid state"];
        if src.allows_status(ClaimStatus::Observed) {
            let sum = SignalSummary::try_new(String::from(msgs[msg_idx]))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: src,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: oid()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: sum,
                    target_layer: hint,
                    witness: None,
                }),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let _ = classify_observation_failure_class(&ev);
        }
        // Cover every hint arm under a neutral CleanRoomRebuildDrill observation.
        let neutral = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::CleanRoomRebuildDrill,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Observed,
            commit_oid: oid()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: SignalSummary::try_new(String::from("neutral drill note"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                target_layer: hint,
                witness: None,
            }),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let _ = classify_observation_failure_class(&neutral);
    }

    #[test]
    fn engine_never_regresses_layers_or_suppresses_orthogonal_challenges(
        recurrence in 1u8..=3,
        include_foreign in any::<bool>(),
        include_tension in any::<bool>(),
        include_dst_witness in any::<bool>(),
        include_tag in any::<bool>(),
        include_crate in any::<bool>(),
        verdict in prop::sample::select(HumanVerdict::members()),
        mutants_tested in 0u32..3,
        mutants_killed in 0u32..3,
    ) {
        let mut log = SignalLog::with_defaults();
        let mut seq = 1u64;
        let krate = CrateName::try_new(String::from("symbiote-babl"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let tag = RequirementTag::parse("@BABL-14")
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;

        let crates = if include_crate {
            AffectedCrates::try_new(vec![krate.clone()]).unwrap_or_default()
        } else {
            AffectedCrates::empty()
        };
        let tags = if include_tag {
            LinkedTags::try_new(vec![tag.clone()]).unwrap_or_default()
        } else {
            LinkedTags::empty()
        };

        for i in 0..recurrence {
            let witness = if include_dst_witness && i == 1 {
                Some(ReproWitness::DstSeed {
                    seed: u64::from(i) + 1,
                    scenario: tag.clone(),
                    artifact_digest: None,
                })
            } else if !include_dst_witness && i == 1 {
                let mutant = MutantSpec::try_new(String::from("src/lib.rs:1:1"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                Some(ReproWitness::SurvivingMutant {
                    mutant,
                    target_crate: krate.clone(),
                    artifact_digest: None,
                })
            } else {
                None
            };
            let src = if include_dst_witness {
                match i {
                    0 => SignalSource::StaticVerify,
                    1 => SignalSource::DstSweep,
                    _ => SignalSource::SoftLimit,
                }
            } else {
                SignalSource::DstCov
            };
            let ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: src,
                stratum: if i % 2 == 0 { WorkStratum::L1 } else { WorkStratum::L2 },
                status: ClaimStatus::Observed,
                commit_oid: oid()?,
                affected_crates: crates.clone(),
                linked_tags: tags.clone(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: SignalSummary::try_new(String::from(if include_dst_witness {
                        "recurring boundary check"
                    } else {
                        "recurring plateau note"
                    }))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_layer: if i == 0 || !include_dst_witness {
                        None
                    } else {
                        Some(PreventionLayer::TypeShape)
                    },
                    witness,
                }),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let id = EventId::try_new(1, seq)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(id, ev).is_ok());
            seq += 1;
        }

        if include_foreign {
            let foreign = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L4,
                status: ClaimStatus::Observed,
                commit_oid: oid()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: SignalSummary::try_new(String::from("foreign note"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_layer: Some(PreventionLayer::Guidance),
                    witness: None,
                }),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let id = EventId::try_new(1, seq)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(id, foreign).is_ok());
            seq += 1;
        }

        let p1_id = RuleId::try_new(String::from("p:1"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let p2_id = RuleId::try_new(String::from("p:2"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;

        let mut tension_id = None;
        if include_tension {
            let tid = EventId::try_new(1, seq)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let tension = PreferenceTension::try_new(
                p1_id.clone(),
                p2_id.clone(),
                WorkStratum::L4,
                RationaleText::try_new(String::from("ctx"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            )
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let t_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L4,
                status: ClaimStatus::Contested,
                commit_oid: oid()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::PreferenceTension(tension),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(tid, t_ev).is_ok());
            tension_id = Some(tid);
        }

        let mut prefs = vec![
            PreferenceRule {
                rule_id: p1_id.clone(),
                title: SignalSummary::try_new(String::from("p1"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                stratum: WorkStratum::L2,
                layer: PreventionLayer::Guidance,
                status: if include_tension { PreferenceStatus::Contested } else { PreferenceStatus::Active },
                topic: RuleId::try_new(String::from("boundary_invariant_violation"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                affected_crates: crates,
                linked_tags: tags,
                supersedes_rule: None,
            },
            PreferenceRule {
                rule_id: p2_id.clone(),
                title: SignalSummary::try_new(String::from("p2"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                stratum: WorkStratum::L4,
                layer: PreventionLayer::DeterministicTool,
                status: PreferenceStatus::Active,
                topic: RuleId::try_new(String::from("other"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                supersedes_rule: None,
            },
            PreferenceRule {
                rule_id: RuleId::try_new(String::from("p:weak-other"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                title: SignalSummary::try_new(String::from("weak"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                stratum: WorkStratum::L4,
                layer: PreventionLayer::Evaluation,
                status: PreferenceStatus::Active,
                topic: RuleId::try_new(String::from("other"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                supersedes_rule: None,
            },
            PreferenceRule {
                rule_id: RuleId::try_new(String::from("p:already-strong"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                title: SignalSummary::try_new(String::from("strong"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                stratum: WorkStratum::L2,
                layer: PreventionLayer::TypeShape,
                status: PreferenceStatus::Active,
                topic: RuleId::try_new(String::from("boundary_invariant_violation"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                supersedes_rule: None,
            },
            PreferenceRule {
                rule_id: RuleId::try_new(String::from("p:dt-g-strong"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                title: SignalSummary::try_new(String::from("dt g"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                stratum: WorkStratum::L2,
                layer: PreventionLayer::DeterministicTool,
                status: PreferenceStatus::Active,
                topic: RuleId::try_new(String::from("dt-g"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                supersedes_rule: None,
            },
            PreferenceRule {
                rule_id: RuleId::try_new(String::from("p:dt-g-weak"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                title: SignalSummary::try_new(String::from("g weak"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                stratum: WorkStratum::L2,
                layer: PreventionLayer::Guidance,
                status: PreferenceStatus::Active,
                topic: RuleId::try_new(String::from("dt-g"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                supersedes_rule: None,
            },
        ];

        let report = analyze_signal_log(&log, &prefs);
        for cluster in &report.clusters {
            prop_assert!(cluster.recommended_layer.can_supersede(cluster.current_layer));
        }
        if include_foreign {
            prop_assert!(
                report
                    .orthogonal_challenges
                    .iter()
                    .any(|c| c.kind == OrthogonalChallengeKind::ForeignPackFinding)
            );
        }
        if include_tension {
            prop_assert!(
                report
                    .orthogonal_challenges
                    .iter()
                    .any(|c| c.kind == OrthogonalChallengeKind::ContestedPreferenceTension)
            );
        }

        let plan = plan_promotions(&log, &prefs);
        for pair in plan.proposals.windows(2) {
            prop_assert!(pair[0].evidence.score >= pair[1].evidence.score);
        }
        prop_assert!(!plan.proposals.is_empty());

        let prop_ev = plan.proposals[0]
            .to_signal_event(oid()?)
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let _ = classify_observation_failure_class(&prop_ev);
        let prop_id = EventId::try_new(2, 1)
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert!(log.admit(prop_id, prop_ev).is_ok());
        prop_assert_eq!(effective_claim_status(&log, prop_id), Some(ClaimStatus::Proposed));
        let unknown_id = EventId::try_new(77, 1)
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert_eq!(effective_claim_status(&log, unknown_id), None);

        let gate = MutationExitCheck {
            replacement_layer: PreventionLayer::TypeShape,
            retired_layer: PreventionLayer::Guidance,
            mutants_tested,
            mutants_killed,
            witness: None,
        };
        let ruling_res = apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: EventId::try_new(3, 1)
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                target_event: prop_id,
                verdict,
                commit_oid: oid()?,
                rationale: RationaleText::try_new(String::from("ruling"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                trade_off: None,
                supersedes_rule: Some(p1_id.clone()),
                retirement_gate: Some(gate.clone()),
            },
        );
        if verdict == HumanVerdict::Deferred {
            let is_invalid = matches!(ruling_res, Err(RulingError::InvalidClaimTransition { .. }));
            prop_assert!(is_invalid);
        } else if matches!(
            verdict,
            HumanVerdict::Accepted | HumanVerdict::Modified | HumanVerdict::Superseded
        ) && !gate.is_satisfied()
        {
            let is_unsat = matches!(ruling_res, Err(RulingError::RetirementGateUnsatisfied { .. }));
            prop_assert!(is_unsat);
        } else {
            prop_assert!(ruling_res.is_ok());
        }

        if let Some(tid) = tension_id {
            let study = TradeOffCaseStudy::try_new(
                p1_id,
                p2_id.clone(),
                WorkStratum::L4,
                RationaleText::try_new(String::from("why"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                RationaleText::try_new(String::from("ctx"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            )
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            drop(apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: EventId::try_new(4, 1)
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_event: tid,
                    verdict: HumanVerdict::Accepted,
                    commit_oid: oid()?,
                    rationale: RationaleText::try_new(String::from("resolved"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: Some(study),
                    supersedes_rule: Some(p2_id),
                    retirement_gate: None,
                },
            ));
        }

        drop(apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: EventId::try_new(5, 1)
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                target_event: EventId::try_new(88, 1)
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                verdict: HumanVerdict::Accepted,
                commit_oid: oid()?,
                rationale: RationaleText::try_new(String::from("x"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        ));
        let prop_only = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: WorkStratum::L3,
            status: ClaimStatus::Proposed,
            commit_oid: oid()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Proposal(
                ProposalPayload::try_new(
                    RuleId::try_new(String::from("p:x"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    PreventionLayer::DeterministicTool,
                    None,
                    SignalSummary::try_new(String::from("s"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    RationaleText::try_new(String::from("r"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    None,
                )
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            ),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let _ = classify_observation_failure_class(&prop_only);
        let t_class_ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::CrossReview,
            stratum: WorkStratum::L4,
            status: ClaimStatus::Contested,
            commit_oid: oid()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::PreferenceTension(
                PreferenceTension::try_new(
                    RuleId::try_new(String::from("c:1"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    RuleId::try_new(String::from("c:2"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    WorkStratum::L4,
                    RationaleText::try_new(String::from("ctx"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                )
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            ),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert_eq!(classify_observation_failure_class(&t_class_ev), FailureClass::ProcessGuidanceGap);

        // Cover rejected observation exclusion, terminal preference rejection, and duplicate admission refusal.
        let obs1_id = EventId::try_new(1, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        drop(apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: EventId::try_new(6, 0).unwrap_or(obs1_id),
                target_event: obs1_id,
                verdict: HumanVerdict::Rejected,
                commit_oid: oid()?,
                rationale: RationaleText::try_new(String::from("dup id refusal"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        ));
        drop(apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: EventId::try_new(7, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                target_event: obs1_id,
                verdict: HumanVerdict::Rejected,
                commit_oid: oid()?,
                rationale: RationaleText::try_new(String::from("reject obs"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        ));
        let p_only_id = EventId::try_new(6, 1)
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert!(log.admit(p_only_id, prop_only).is_ok());
        drop(apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: EventId::try_new(6, 2)
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                target_event: p_only_id,
                verdict: HumanVerdict::Contested,
                commit_oid: oid()?,
                rationale: RationaleText::try_new(format!("disputed\nprop\t{}", "x".repeat(600)))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        ));
        // Also cover InvalidPreferenceTransition for both trade_off and supersedes_rule.
        prefs[0].status = PreferenceStatus::Retired;
        let bad_study = TradeOffCaseStudy::try_new(
            RuleId::try_new(String::from("p:2")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            RuleId::try_new(String::from("p:1")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            WorkStratum::L4,
            RationaleText::try_new(String::from("w")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            RationaleText::try_new(String::from("c")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
        )
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        drop(apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: EventId::try_new(8, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                target_event: p_only_id,
                verdict: HumanVerdict::Accepted,
                commit_oid: oid()?,
                rationale: RationaleText::try_new(String::from("bad study")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                trade_off: Some(bad_study),
                supersedes_rule: None,
                retirement_gate: None,
            },
        ));
        drop(apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: EventId::try_new(8, 2).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                target_event: p_only_id,
                verdict: HumanVerdict::Accepted,
                commit_oid: oid()?,
                rationale: RationaleText::try_new(String::from("bad sup")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                trade_off: None,
                supersedes_rule: Some(RuleId::try_new(String::from("p:1")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?),
                retirement_gate: None,
            },
        ));
        let final_plan = plan_promotions(&log, &prefs);
        #[cfg(feature = "serde")]
        {
            let j_r = serde_json::to_string(&report)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let d_r: PromotionReport =
                serde_json::from_str(&j_r).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert_eq!(d_r, report);
            let j_p = serde_json::to_string(&final_plan)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let d_p: PromotionPlan =
                serde_json::from_str(&j_p).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert_eq!(d_p, final_plan);
        }
    }
}

mod effective_claim_status {
    use super::*;

    proptest! {
        #[test]
        fn matches_signal_log_effective_status(
            verdict in prop::sample::select(HumanVerdict::members()),
        ) {
            let mut log = SignalLog::with_defaults();
            let id1 = EventId::try_new(1, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let id2 = EventId::try_new(1, 2).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let missing = EventId::try_new(99, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert_eq!(effective_claim_status(&log, missing), None);

            let prop_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Proposed,
                commit_oid: oid()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Proposal(
                    ProposalPayload::try_new(
                        RuleId::try_new(String::from("p:e"))
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        PreventionLayer::TypeShape,
                        None,
                        SignalSummary::try_new(String::from("s"))
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        RationaleText::try_new(String::from("r"))
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        None,
                    )
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                ),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(id1, prop_ev).is_ok());
            prop_assert_eq!(effective_claim_status(&log, id1), log.effective_status(id1));

            let mut prefs = alloc::vec::Vec::new();
            let res = apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: id2,
                    target_event: id1,
                    verdict,
                    commit_oid: oid()?,
                    rationale: RationaleText::try_new(String::from("r"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: None,
                    supersedes_rule: None,
                    retirement_gate: None,
                },
            );
            if verdict == HumanVerdict::Deferred {
                prop_assert!(res.is_err());
            } else {
                prop_assert!(res.is_ok());
            }
            prop_assert_eq!(effective_claim_status(&log, id1), log.effective_status(id1));
        }
    }
}

mod apply_human_ruling {
    use super::*;

    proptest! {
        #[test]
        fn enforces_projected_lifecycle_gates_and_preferences(
            verdict in prop::sample::select(HumanVerdict::members()),
            mutants_tested in 0u32..3,
            mutants_killed in 0u32..3,
            include_trade_off in any::<bool>(),
            quote_marker in any::<bool>(),
            supersede_target in 0u8..3,
            winner_active in any::<bool>(),
            with_gate in any::<bool>(),
        ) {
            let mut log = SignalLog::with_defaults();
            let p1 = RuleId::try_new(String::from("p:1")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let p2 = RuleId::try_new(String::from("p:2")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let p3 = RuleId::try_new(String::from("p:3")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let prop_id = EventId::try_new(1, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let obs_id = EventId::try_new(1, 2).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;

            let prop_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Proposed,
                commit_oid: oid()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Proposal(
                    ProposalPayload::try_new(
                        p1.clone(),
                        PreventionLayer::TypeShape,
                        None,
                        SignalSummary::try_new(String::from("s")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        RationaleText::try_new(String::from("r")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        None,
                    )
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                ),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(prop_id, prop_ev).is_ok());

            let obs_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::SoftLimit,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: oid()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: SignalSummary::try_new(String::from("obs")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_layer: None,
                    witness: None,
                }),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(obs_id, obs_ev).is_ok());

            let initial_prefs = vec![
                PreferenceRule {
                    rule_id: p1.clone(),
                    title: SignalSummary::try_new(String::from("p1")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    stratum: WorkStratum::L2,
                    layer: PreventionLayer::TypeShape,
                    status: if winner_active {
                        PreferenceStatus::Active
                    } else {
                        PreferenceStatus::Contested
                    },
                    topic: p1.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    supersedes_rule: None,
                },
                PreferenceRule {
                    rule_id: p2.clone(),
                    title: SignalSummary::try_new(String::from("p2")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    stratum: WorkStratum::L2,
                    layer: PreventionLayer::Guidance,
                    status: PreferenceStatus::Contested,
                    topic: p1.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    supersedes_rule: None,
                },
                PreferenceRule {
                    rule_id: p3.clone(),
                    title: SignalSummary::try_new(String::from("p3")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    stratum: WorkStratum::L2,
                    layer: PreventionLayer::Guidance,
                    status: PreferenceStatus::Active,
                    topic: p3.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    supersedes_rule: None,
                },
            ];
            let mut prefs = initial_prefs.clone();

            // Unknown target fails closed.
            let missing_id = EventId::try_new(99, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert_eq!(
                apply_human_ruling(
                    &mut log,
                    &mut prefs,
                    RulingRequest {
                        event_id: EventId::try_new(2, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        target_event: missing_id,
                        verdict: HumanVerdict::Accepted,
                        commit_oid: oid()?,
                        rationale: RationaleText::try_new(String::from("missing")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        trade_off: None,
                        supersedes_rule: None,
                        retirement_gate: None,
                    },
                ),
                Err(RulingError::UnknownTargetEvent { target: missing_id })
            );

            // Duplicate event id causes AdmissionRefused.
            let dup_res = apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: prop_id,
                    target_event: obs_id,
                    verdict: HumanVerdict::Rejected,
                    commit_oid: oid()?,
                    rationale: RationaleText::try_new(String::from("dup")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: None,
                    supersedes_rule: None,
                    retirement_gate: None,
                },
            );
            let is_dup = matches!(dup_res, Err(RulingError::AdmissionRefused { .. }));
            prop_assert!(is_dup);

            let trade_off = if include_trade_off {
                Some(
                    TradeOffCaseStudy::try_new(
                        p1.clone(),
                        p2.clone(),
                        WorkStratum::L2,
                        RationaleText::try_new(String::from("why")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        RationaleText::try_new(String::from("ctx")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    )
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                )
            } else {
                None
            };
            let gate = MutationExitCheck {
                replacement_layer: PreventionLayer::TypeShape,
                retired_layer: PreventionLayer::Guidance,
                mutants_tested,
                mutants_killed,
                witness: None,
            };
            let rationale_raw = if quote_marker {
                String::from("Quotes [retires=p:3] [supersedes=p:2] without changing rules")
            } else {
                "r".repeat(4096)
            };
            let rationale_val = RationaleText::try_new(rationale_raw.clone())
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let supersedes_rule = match supersede_target {
                1 => Some(p2.clone()),
                2 => Some(p1.clone()),
                _ => None,
            };
            let retirement_gate = with_gate.then(|| gate.clone());
            let log_before = log.clone();
            let prefs_before = prefs.clone();
            let res = apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: EventId::try_new(3, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_event: prop_id,
                    verdict,
                    commit_oid: oid()?,
                    rationale: rationale_val,
                    trade_off: trade_off.clone(),
                    supersedes_rule: supersedes_rule.clone(),
                    retirement_gate,
                },
            );
            let agrees = matches!(
                verdict,
                HumanVerdict::Accepted | HumanVerdict::Modified | HumanVerdict::Superseded
            );
            if verdict == HumanVerdict::Deferred {
                let is_invalid = matches!(res, Err(RulingError::InvalidClaimTransition { .. }));
                prop_assert!(is_invalid);
                prop_assert_eq!(log.accepted(), log_before.accepted());
                prop_assert_eq!(&prefs, &prefs_before);
            } else if agrees && with_gate && !gate.is_satisfied() {
                let is_unsat = matches!(res, Err(RulingError::RetirementGateUnsatisfied { .. }));
                prop_assert!(is_unsat);
                prop_assert_eq!(log.accepted(), log_before.accepted());
                prop_assert_eq!(&prefs, &prefs_before);
            } else if agrees && include_trade_off && supersede_target == 2 {
                let expected_target = if with_gate {
                    RuleTransitionKind::Retired
                } else {
                    RuleTransitionKind::Superseded
                };
                prop_assert_eq!(
                    res,
                    Err(RulingError::ContradictoryRuleTransition {
                        rule_id: p1.clone(),
                        target: expected_target,
                    })
                );
                prop_assert_eq!(log.accepted(), log_before.accepted());
                prop_assert_eq!(&prefs, &prefs_before);
            } else {
                prop_assert!(res.is_ok());
                if let Ok(outcome) = res {
                    prop_assert_eq!(outcome.prior_status, ClaimStatus::Proposed);
                    prop_assert_eq!(outcome.resulting_status, verdict.resulting_claim_status());
                    prop_assert_eq!(log.effective_status(prop_id), Some(outcome.resulting_status));
                    let expected_kind = if with_gate && gate.is_satisfied() {
                        RuleTransitionKind::Retired
                    } else {
                        RuleTransitionKind::Superseded
                    };
                    let expected_transitions = if agrees {
                        match &supersedes_rule {
                            Some(sup_id) => RuleTransitions::try_new(vec![RuleTransition {
                                rule_id: sup_id.clone(),
                                target: expected_kind,
                            }])
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                            None => RuleTransitions::empty(),
                        }
                    } else {
                        RuleTransitions::empty()
                    };
                    let payload_matches = matches!(
                        outcome.event.body(),
                        SignalBody::HumanRuling(payload)
                            if payload.verdict == verdict
                                && payload.rationale.as_str() == rationale_raw
                                && payload.trade_off == trade_off
                                && payload.rule_transitions.as_ref() == Some(&expected_transitions)
                    );
                    prop_assert!(payload_matches);
                    if agrees {
                        let expected_p1 = if !include_trade_off && supersede_target == 2 {
                            expected_kind.target_status()
                        } else if include_trade_off || winner_active {
                            PreferenceStatus::Active
                        } else {
                            PreferenceStatus::Contested
                        };
                        let expected_p2 = if include_trade_off {
                            PreferenceStatus::Superseded
                        } else if supersede_target == 1 {
                            expected_kind.target_status()
                        } else {
                            PreferenceStatus::Contested
                        };
                        prop_assert_eq!(prefs[0].status, expected_p1);
                        prop_assert_eq!(prefs[1].status, expected_p2);
                    } else {
                        // Non-agreeing verdicts keep `trade_off` in the log as a note without
                        // mutating any preference state.
                        prop_assert!(outcome.transitioned_rules.is_empty());
                        prop_assert_eq!(prefs[0].status, prefs_before[0].status);
                        prop_assert_eq!(prefs[1].status, prefs_before[1].status);
                    }
                    // Quoted markers in rationale must never change `p:3`, and live states must
                    // match full log replay via `resolve_preference_states`.
                    prop_assert_eq!(prefs[2].status, PreferenceStatus::Active);
                    let replayed = resolve_preference_states(&initial_prefs, &log);
                    prop_assert_eq!(&replayed, &prefs);
                }
            }

            // A non-agreeing Deferred ruling carrying a trade-off on an observation keeps the
            // trade-off in the log as a note and leaves all preference states unchanged, even
            // when the yielding rule is already terminal.
            prefs[1].status = PreferenceStatus::Retired;
            let bad_trade = TradeOffCaseStudy::try_new(
                p1,
                p2.clone(),
                WorkStratum::L2,
                RationaleText::try_new(String::from("why")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                RationaleText::try_new(String::from("ctx")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            )
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let prefs_before_note = prefs.clone();
            let note_verdict = match supersede_target {
                0 => HumanVerdict::Deferred,
                1 => HumanVerdict::Contested,
                _ => HumanVerdict::Rejected,
            };
            let note_res = apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: EventId::try_new(4, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_event: obs_id,
                    verdict: note_verdict,
                    commit_oid: oid()?,
                    rationale: RationaleText::try_new(String::from("trade-off note")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: Some(bad_trade.clone()),
                    supersedes_rule: None,
                    retirement_gate: None,
                },
            );
            prop_assert!(note_res.is_ok());
            if let Ok(note_outcome) = note_res {
                prop_assert!(note_outcome.transitioned_rules.is_empty());
                let kept_note = matches!(
                    note_outcome.event.body(),
                    SignalBody::HumanRuling(payload)
                        if payload.trade_off.as_ref() == Some(&bad_trade)
                            && payload.rule_transitions == Some(RuleTransitions::empty())
                );
                prop_assert!(kept_note);
            }
            prop_assert_eq!(&prefs, &prefs_before_note);

            // Re-superseding terminal preference fails closed for agreeing rulings on both
            // `trade_off` and `supersedes_rule`.
            let p_id2 = EventId::try_new(5, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let prop_ev2 = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Proposed,
                commit_oid: oid()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Proposal(
                    ProposalPayload::try_new(
                        RuleId::try_new(String::from("p:3")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        PreventionLayer::TypeShape,
                        None,
                        SignalSummary::try_new(String::from("s2")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        RationaleText::try_new(String::from("r2")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        None,
                    )
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                ),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(p_id2, prop_ev2).is_ok());
            let bad_trade_res = apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: EventId::try_new(5, 2).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_event: p_id2,
                    verdict: HumanVerdict::Accepted,
                    commit_oid: oid()?,
                    rationale: RationaleText::try_new(String::from("bad trade")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: Some(bad_trade),
                    supersedes_rule: None,
                    retirement_gate: None,
                },
            );
            let is_bad_trade = matches!(bad_trade_res, Err(RulingError::InvalidPreferenceTransition { .. }));
            prop_assert!(is_bad_trade);
            let bad_sup_res = apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: EventId::try_new(5, 3).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_event: p_id2,
                    verdict: HumanVerdict::Accepted,
                    commit_oid: oid()?,
                    rationale: RationaleText::try_new(String::from("bad sup")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: None,
                    supersedes_rule: Some(p2),
                    retirement_gate: None,
                },
            );
            let is_bad_sup = matches!(bad_sup_res, Err(RulingError::InvalidPreferenceTransition { .. }));
            prop_assert!(is_bad_sup);
        }
    }
}

mod plan_promotions {
    use super::*;

    struct PropBtObs<'a> {
        source: SignalSource,
        stratum: WorkStratum,
        with_crate: bool,
        with_tag: bool,
        summary_text: &'a str,
        target_layer: Option<PreventionLayer>,
        detector_rule: &'a str,
        pre_fix_caught: bool,
        post_fix_false_positives: u32,
    }

    fn mk_backtest_obs(spec: &PropBtObs<'_>) -> Result<SignalEvent, TestCaseError> {
        let crates = if spec.with_crate {
            let c = CrateName::try_new(String::from("symbiote-babl"))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            AffectedCrates::try_new(vec![c]).unwrap_or_default()
        } else {
            AffectedCrates::empty()
        };
        let tags = if spec.with_tag {
            let t = RequirementTag::parse("@BABL-22")
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            LinkedTags::try_new(vec![t]).unwrap_or_default()
        } else {
            LinkedTags::empty()
        };
        let rule = RuleId::try_new(String::from(spec.detector_rule))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: spec.source,
            stratum: spec.stratum,
            status: ClaimStatus::Observed,
            commit_oid: oid()?,
            affected_crates: crates,
            linked_tags: tags,
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: SignalSummary::try_new(String::from(spec.summary_text))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                target_layer: spec.target_layer,
                witness: Some(ReproWitness::HistoricalBacktest {
                    fix_commit: oid()?,
                    pre_fix_caught: spec.pre_fix_caught,
                    post_fix_false_positives: spec.post_fix_false_positives,
                    detector_rule: rule,
                }),
            }),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))
    }

    proptest! {
        #[test]
        fn emits_backtest_proposals_only_for_latest_clean_eligible_rules(
            second_clean in any::<bool>(),
            second_fp in 0u32..2,
            reject_then_retest in any::<bool>(),
            with_tokens in any::<bool>(),
            collide_cluster_id in any::<bool>(),
        ) {
            let mut log = SignalLog::with_defaults();
            let mut prefs = alloc::vec::Vec::new();

            let rule_primary = if collide_cluster_id {
                "promote:cluster:static_policy_violation:workspace"
            } else {
                "backtest:ast_grep_rule:primary-1111111111111111"
            };
            let rule_secondary = "backtest:ast_grep_rule:secondary-2222222222222222";
            let rule_rejected_obs = "backtest:ast_grep_rule:rej-3333333333333333";

            let sum_primary = if with_tokens {
                "ToolCandidateBacktested: kind=ast_grep_rule verdict=clean_catch candidate_digest=1111111111111111"
            } else {
                "plain backtest without metadata tokens"
            };

            let ev1 = mk_backtest_obs(&PropBtObs {
                source: if with_tokens { SignalSource::StaticVerify } else { SignalSource::CrossReview },
                stratum: WorkStratum::L1,
                with_crate: !collide_cluster_id,
                with_tag: !collide_cluster_id,
                summary_text: sum_primary,
                target_layer: if with_tokens { Some(PreventionLayer::DeterministicTool) } else { None },
                detector_rule: rule_primary,
                pre_fix_caught: true,
                post_fix_false_positives: 0,
            })?;
            let id1 = EventId::try_new(15, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(id1, ev1).is_ok());

            // Second observation on primary: higher stratum L3 and clean catch
            let ev2 = mk_backtest_obs(&PropBtObs {
                source: if with_tokens { SignalSource::StaticVerify } else { SignalSource::CrossReview },
                stratum: WorkStratum::L3,
                with_crate: !collide_cluster_id,
                with_tag: !collide_cluster_id,
                summary_text: sum_primary,
                target_layer: if with_tokens {
                    Some(PreventionLayer::DeterministicTool)
                } else if second_clean {
                    None
                } else {
                    Some(PreventionLayer::TypeShape)
                },
                detector_rule: rule_primary,
                pre_fix_caught: true,
                post_fix_false_positives: 0,
            })?;
            let id2 = EventId::try_new(15, 2).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(id2, ev2).is_ok());

            // Secondary rule under same failure class/tag: either clean, missed, or FP
            let ev3 = mk_backtest_obs(&PropBtObs {
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                with_crate: true,
                with_tag: true,
                summary_text: "ToolCandidateBacktested: kind=ast_grep_rule candidate_digest=2222222222222222",
                target_layer: Some(PreventionLayer::DeterministicTool),
                detector_rule: rule_secondary,
                pre_fix_caught: second_clean,
                post_fix_false_positives: second_fp,
            })?;
            let id3 = EventId::try_new(15, 3).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(id3, ev3).is_ok());

            // Rejected observation is skipped when building backtest proposals
            let ev_rej = mk_backtest_obs(&PropBtObs {
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                with_crate: false,
                with_tag: false,
                summary_text: "ToolCandidateBacktested: kind=ast_grep_rule candidate_digest=3333333333333333",
                target_layer: Some(PreventionLayer::DeterministicTool),
                detector_rule: rule_rejected_obs,
                pre_fix_caught: true,
                post_fix_false_positives: 0,
            })?;
            let id_rej = EventId::try_new(15, 4).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(id_rej, ev_rej).is_ok());
            let rej_obs_res = apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: EventId::try_new(14, 1)
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_event: id_rej,
                    verdict: HumanVerdict::Rejected,
                    commit_oid: oid()?,
                    rationale: RationaleText::try_new(String::from("reject obs"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: None,
                    supersedes_rule: None,
                    retirement_gate: None,
                },
            );
            prop_assert!(rej_obs_res.is_ok());

            let plan = plan_promotions(&log, &prefs);
            let primary_props: alloc::vec::Vec<_> = plan
                .proposals
                .iter()
                .filter(|p| p.proposal.rule_id().as_str() == rule_primary)
                .collect();
            prop_assert_eq!(primary_props.len(), 1);
            prop_assert!(primary_props[0].evidence.has_clean_backtest);
            if with_tokens {
                prop_assert!(primary_props[0].proposal.summary().as_str().contains("kind=ast_grep_rule"));
                prop_assert!(primary_props[0].proposal.summary().as_str().contains("candidate_digest=1111111111111111"));
            }

            let has_secondary = plan
                .proposals
                .iter()
                .any(|p| p.proposal.rule_id().as_str() == rule_secondary);
            prop_assert_eq!(has_secondary, second_clean && second_fp == 0);
            prop_assert!(!plan.proposals.iter().any(|p| p.proposal.rule_id().as_str() == rule_rejected_obs));

            // Recording the primary proposal suppresses duplicates while active.
            let prop_ev = primary_props[0]
                .to_signal_event(oid()?)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let prop_id = EventId::try_new(13, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(prop_id, prop_ev).is_ok());
            let after_record = plan_promotions(&log, &prefs);
            prop_assert!(
                !after_record.proposals.iter().any(|p| p.cluster_id.as_str() == rule_primary)
            );

            if reject_then_retest {
                let rej_prop_res = apply_human_ruling(
                    &mut log,
                    &mut prefs,
                    RulingRequest {
                        event_id: EventId::try_new(14, 2)
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        target_event: prop_id,
                        verdict: HumanVerdict::Rejected,
                        commit_oid: oid()?,
                        rationale: RationaleText::try_new(String::from("reject"))
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        trade_off: None,
                        supersedes_rule: None,
                        retirement_gate: None,
                    },
                );
                prop_assert!(rej_prop_res.is_ok());
                let after_reject = plan_promotions(&log, &prefs);
                prop_assert!(
                    !after_reject.proposals.iter().any(|p| p.cluster_id.as_str() == rule_primary)
                );

                let ev_new = mk_backtest_obs(&PropBtObs {
                    source: SignalSource::StaticVerify,
                    stratum: WorkStratum::L2,
                    with_crate: false,
                    with_tag: false,
                    summary_text: "ToolCandidateBacktested: kind=ast_grep_rule candidate_digest=4444444444444444",
                    target_layer: Some(PreventionLayer::DeterministicTool),
                    detector_rule: rule_primary,
                    pre_fix_caught: true,
                    post_fix_false_positives: 0,
                })?;
                let id_new = EventId::try_new(15, 5).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                prop_assert!(log.admit(id_new, ev_new).is_ok());
                let after_retest = plan_promotions(&log, &prefs);
                prop_assert!(
                    after_retest.proposals.iter().any(|p| p.cluster_id.as_str() == rule_primary)
                );
            }
        }
    }
}
