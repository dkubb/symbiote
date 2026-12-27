use alloc::format;
use alloc::string::String;
use alloc::vec;
use proptest::prelude::*;
use symbiote_event_log::EventId;

use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion, GitOid,
    HumanRulingPayload, HumanVerdict, LinkedTags, MutantSpec, MutationEvidenceCounts,
    MutationExitCheck, ObservationPayload, PreferenceAlignmentKind, PreferenceRule,
    PreferenceStatus, PreferenceTension, PreventionLayer, ProposalPayload, RationaleText,
    ReproWitness, RetirementGateStatus, RuleId, RuleTransition, RuleTransitionKind,
    RuleTransitions, SignalBody, SignalEvent, SignalEventParams, SignalLog, SignalSource,
    SignalSummary, TradeOffCaseStudy, WorkStratum, check_cross_preference_alignment,
    resolve_preference_states,
};
#[cfg(feature = "serde")]
use symbiote_babl::{CompactionProposal, PreferenceAlignmentFinding};

fn rule(
    id: &str,
    stratum: WorkStratum,
    layer: PreventionLayer,
    topic: &str,
    crates: &[&str],
    supersedes: Option<&str>,
) -> Result<PreferenceRule, TestCaseError> {
    let crate_list =
        crates.iter().filter_map(|c| CrateName::try_new(String::from(*c)).ok()).collect();
    let rule_id =
        RuleId::try_new(String::from(id)).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
    let title = SignalSummary::try_new(String::from(id))
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
    let topic_id =
        RuleId::try_new(String::from(topic)).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
    let supersedes_rule = match supersedes {
        Some(s) => Some(
            RuleId::try_new(String::from(s)).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
        ),
        None => None,
    };
    Ok(PreferenceRule {
        rule_id,
        title,
        stratum,
        layer,
        status: PreferenceStatus::Active,
        topic: topic_id,
        affected_crates: AffectedCrates::try_new(crate_list).unwrap_or_default(),
        linked_tags: LinkedTags::empty(),
        supersedes_rule,
    })
}

proptest! {
    #[test]
    fn preference_status_and_gate_properties(
        st in prop::sample::select(PreferenceStatus::members()),
        next in prop::sample::select(PreferenceStatus::members()),
        rep in prop::sample::select(PreventionLayer::members()),
        ret in prop::sample::select(PreventionLayer::members()),
        tested in 0u32..5,
        killed in 0u32..5,
        kind in prop::sample::select(PreferenceAlignmentKind::members()),
    ) {
        prop_assert_eq!(PreferenceStatus::parse(st.as_str()), Ok(st));
        prop_assert_eq!(
            st.is_terminal(),
            matches!(st, PreferenceStatus::Superseded | PreferenceStatus::Retired)
        );
        prop_assert_eq!(st.is_active(), st == PreferenceStatus::Active);
        prop_assert_eq!(st.can_transition_to(next), !st.is_terminal() && st != next);
        prop_assert_eq!(PreferenceAlignmentKind::parse(kind.as_str()), Ok(kind));

        let check = MutationExitCheck {
            replacement_layer: rep,
            retired_layer: ret,
            mutants_tested: tested,
            mutants_killed: killed,
            witness: None,
        };
        let gate = check.gate_status();
        prop_assert_eq!(RetirementGateStatus::parse(gate.as_str()), Ok(gate));
        prop_assert_eq!(check.is_satisfied(), gate.is_satisfied());
        prop_assert_eq!(
            check.is_satisfied(),
            rep.is_stronger_than(ret) && tested > 0 && killed == tested
        );
    }

    #[test]
    fn long_rule_ids_and_ruling_markers_stay_bounded_via_public_apis(
        raw in "[a-zA-Z0-9 _!\\n\\t:-]{1,32}",
        pad_len in 64usize..96,
    ) {
        let oid = GitOid::try_new("d".repeat(40))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let mut log = SignalLog::with_defaults();
        let prop_id = EventId::try_new(9, 1)
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let ruling_id = EventId::try_new(9, 2)
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let prop_ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Proposed,
            commit_oid: oid.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Proposal(
                ProposalPayload::try_new(
                    RuleId::try_new(String::from("r:drv"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    PreventionLayer::TypeShape,
                    None,
                    SignalSummary::try_new(String::from("drv"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    RationaleText::try_new(String::from("drv"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    None,
                )
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            ),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert!(log.admit(prop_id, prop_ev).is_ok());

        let marked = format!("{raw} [supersedes=r:1] [retires=r:2] [supersedes=] [supersedes=unclosed");
        let ruling_ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Accepted,
            commit_oid: oid,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::try_new(vec![prop_id]).unwrap_or_default(),
            body: SignalBody::HumanRuling(HumanRulingPayload {
                target_event: prop_id,
                verdict: HumanVerdict::Accepted,
                rationale: RationaleText::try_new(marked)
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                trade_off: None,
                rule_transitions: None,
            }),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert!(log.admit(ruling_id, ruling_ev).is_ok());

        let rules = vec![
            rule("r:1", WorkStratum::L2, PreventionLayer::Guidance, "t:m1", &[], None)?,
            rule("r:2", WorkStratum::L2, PreventionLayer::Evaluation, "t:m2", &[], None)?,
        ];
        let resolved = resolve_preference_states(&rules, &log);
        prop_assert_eq!(resolved[0].status, PreferenceStatus::Superseded);
        prop_assert_eq!(resolved[1].status, PreferenceStatus::Retired);

        let long_strong = format!("r:{}", "a".repeat(pad_len));
        let long_weak = format!("r:{}", "b".repeat(pad_len));
        let long_rules = vec![
            rule(&long_strong, WorkStratum::L3, PreventionLayer::TypeShape, "t:long", &[], None)?,
            rule(&long_weak, WorkStratum::L2, PreventionLayer::Guidance, "t:long", &[], None)?,
        ];
        let (_, compactions) = check_cross_preference_alignment(&long_rules, &SignalLog::with_defaults());
        prop_assert_eq!(compactions.len(), 1);
        prop_assert_eq!(compactions[0].proposal_id.as_str().len(), 128);
    }

    #[test]
    fn resolve_and_alignment_preserve_supersession_and_gate_semantics(
        l1 in prop::sample::select(PreventionLayer::members()),
        l2 in prop::sample::select(PreventionLayer::members()),
        s1 in prop::sample::select(WorkStratum::members()),
        s2 in prop::sample::select(WorkStratum::members()),
        clean_bt in any::<bool>(),
        resolve_tension in any::<bool>(),
        add_mutant in any::<bool>(),
    ) {
        let oid = GitOid::try_new("b".repeat(40))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let mut log = SignalLog::with_defaults();
        let mut seq = 1u64;

        let ra = RuleId::try_new(String::from("r:a"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let prop_payload = ProposalPayload::try_new(
            ra.clone(),
            l1,
            None,
            SignalSummary::try_new(String::from("prop"))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            RationaleText::try_new(String::from("rat"))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            Some(ReproWitness::HistoricalBacktest {
                fix_commit: oid.clone(),
                pre_fix_caught: clean_bt,
                post_fix_false_positives: u32::from(!clean_bt),
                detector_rule: ra,
            }),
        )
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let prop_ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: s1,
            status: ClaimStatus::Proposed,
            commit_oid: oid.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Proposal(prop_payload),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let ev1_id = EventId::try_new(1, seq)
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert!(log.admit(ev1_id, prop_ev).is_ok());
        seq += 1;

        let no_wit_prop = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: s1,
            status: ClaimStatus::Proposed,
            commit_oid: oid.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Proposal(
                ProposalPayload::try_new(
                    RuleId::try_new(String::from("r:a"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    l1,
                    None,
                    SignalSummary::try_new(String::from("nowit"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    RationaleText::try_new(String::from("rat"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    None,
                )
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            ),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let ev1b_id = EventId::try_new(1, seq)
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert!(log.admit(ev1b_id, no_wit_prop).is_ok());
        seq += 1;

        if add_mutant {
            let krate = CrateName::try_new(String::from("symbiote-babl"))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let mutant = MutantSpec::try_new(String::from("m:1"))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let mut_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::DstMutants,
                stratum: s2,
                status: ClaimStatus::Observed,
                commit_oid: oid.clone(),
                affected_crates: AffectedCrates::try_new(vec![krate.clone()]).unwrap_or_default(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: SignalSummary::try_new(String::from("mutant"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_layer: None,
                    witness: Some(ReproWitness::SurvivingMutant {
                        mutant,
                        target_crate: krate,
                        artifact_digest: None,
                    }),
                }),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let ev2_id = EventId::try_new(1, seq)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(ev2_id, mut_ev).is_ok());
            seq += 1;
        }

        let tension_id = EventId::try_new(1, seq)
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let rt1 = RuleId::try_new(String::from("r:t1"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let rt2 = RuleId::try_new(String::from("r:t2"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let tension = PreferenceTension::try_new(
            rt1.clone(),
            rt2.clone(),
            WorkStratum::L2,
            RationaleText::try_new(String::from("ctx"))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
        )
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let t_ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::CrossReview,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Contested,
            commit_oid: oid.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::PreferenceTension(tension),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert!(log.admit(tension_id, t_ev).is_ok());
        seq += 1;

        if resolve_tension {
            let study = TradeOffCaseStudy::try_new(
                rt1,
                rt2,
                WorkStratum::L2,
                RationaleText::try_new(String::from("why"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                RationaleText::try_new(String::from("ctx"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            )
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let r_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::HumanRuling,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Accepted,
                commit_oid: oid,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::try_new(vec![tension_id]).unwrap_or_default(),
                body: SignalBody::HumanRuling(HumanRulingPayload {
                    target_event: tension_id,
                    verdict: HumanVerdict::Accepted,
                    rationale: RationaleText::try_new(String::from("ok [retires=r:ret] [supersedes=r:missing]"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: Some(study),
                    rule_transitions: None,
                }),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let ev_r = EventId::try_new(1, seq)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(ev_r, r_ev).is_ok());
            // Cover absent-rule lookups in resolve_preference_states.
            prop_assert!(resolve_preference_states(&[], &log).is_empty());
        } else {
            let def_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::HumanRuling,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Proposed,
                commit_oid: oid,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::try_new(vec![tension_id]).unwrap_or_default(),
                body: SignalBody::HumanRuling(HumanRulingPayload {
                    target_event: tension_id,
                    verdict: HumanVerdict::Deferred,
                    rationale: RationaleText::try_new(String::from("deferred"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: None,
                    rule_transitions: None,
                }),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let ev_d = EventId::try_new(1, seq)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(ev_d, def_ev).is_ok());
        }

        let rules = if resolve_tension {
            vec![
                rule("r:a", s1, l1, "t:shared", &["symbiote-babl"], None)?,
                rule("r:b", s2, l2, "t:shared", &["symbiote-babl"], None)?,
                rule("r:t1", WorkStratum::L2, PreventionLayer::TypeShape, "t:other", &[], None)?,
                rule("r:t2", WorkStratum::L2, PreventionLayer::Guidance, "t:other2", &[], None)?,
                rule("r:exp-l", WorkStratum::L3, PreventionLayer::TypeShape, "t:e1", &[], Some("r:exp-r"))?,
                rule("r:exp-r", WorkStratum::L1, PreventionLayer::Guidance, "t:e2", &[], None)?,
                rule("r:exp-base", WorkStratum::L1, PreventionLayer::Guidance, "t:e3", &[], None)?,
                rule("r:exp-sup", WorkStratum::L3, PreventionLayer::TypeShape, "t:e4", &[], Some("r:exp-base"))?,
                rule("r:dup-z", WorkStratum::L1, PreventionLayer::Evaluation, "t:dup", &[], None)?,
                rule("r:dup-a", WorkStratum::L1, PreventionLayer::Evaluation, "t:dup", &[], None)?,
                rule("r:ret", WorkStratum::L1, PreventionLayer::Guidance, "t:ret", &[], None)?,
            ]
        } else {
            vec![
                rule("r:a", s1, l1, "t:shared", &["symbiote-kernel"], None)?,
                rule("r:b", s2, l2, "t:shared", &[], None)?,
                rule("r:ret", WorkStratum::L1, PreventionLayer::Guidance, "t:ret", &[], None)?,
            ]
        };
        let resolved = resolve_preference_states(&rules, &log);
        let (findings, compactions) = check_cross_preference_alignment(&resolved, &log);
        #[cfg(feature = "serde")]
        {
            let j_r = serde_json::to_string(&resolved)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let d_r: alloc::vec::Vec<PreferenceRule> =
                serde_json::from_str(&j_r).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert_eq!(d_r, resolved.clone());
            let j_f = serde_json::to_string(&findings)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let d_f: alloc::vec::Vec<PreferenceAlignmentFinding> =
                serde_json::from_str(&j_f).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert_eq!(d_f, findings.clone());
            let j_c = serde_json::to_string(&compactions)
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let d_c: alloc::vec::Vec<CompactionProposal> =
                serde_json::from_str(&j_c).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert_eq!(d_c, compactions.clone());
        }
        if l1 == l2 {
            prop_assert!(
                findings.iter().any(|f| f.kind == PreferenceAlignmentKind::DuplicateAtSameLayer)
            );
        } else {
            prop_assert!(
                findings.iter().any(|f| f.kind == PreferenceAlignmentKind::SupersededByStrongerLayer)
            );
            prop_assert!(!compactions.is_empty());
        }
        prop_assert_eq!(
            findings.iter().any(|f| f.kind == PreferenceAlignmentKind::ActiveTension),
            !resolve_tension
        );
    }
}

mod mutation_evidence_counts {
    use super::*;

    fn counts_strategy() -> impl Strategy<Value = MutationEvidenceCounts> {
        prop_oneof![
            Just(MutationEvidenceCounts::empty()),
            (0u32..32, 0u32..32).prop_filter_map("killed <= tested", |(t, k)| {
                MutationEvidenceCounts::try_new(t, k)
            }),
            Just(
                MutationEvidenceCounts::try_new(u32::MAX - 1, u32::MAX - 1)
                    .unwrap_or(MutationEvidenceCounts::empty())
            ),
            Just(
                MutationEvidenceCounts::try_new(u32::MAX - 1, u32::MAX - 2)
                    .unwrap_or(MutationEvidenceCounts::empty())
            ),
            Just(
                MutationEvidenceCounts::try_new(u32::MAX, u32::MAX)
                    .unwrap_or(MutationEvidenceCounts::empty())
            ),
            Just(
                MutationEvidenceCounts::try_new(u32::MAX, u32::MAX - 1)
                    .unwrap_or(MutationEvidenceCounts::empty())
            ),
            Just(
                MutationEvidenceCounts::try_new(u32::MAX, u32::MAX - 2)
                    .unwrap_or(MutationEvidenceCounts::empty())
            ),
        ]
    }

    mod empty {
        use super::*;

        proptest! {
            #[test]
            fn always_zero(_dummy in any::<u8>()) {
                let c = MutationEvidenceCounts::empty();
                prop_assert_eq!(c.mutants_tested(), 0);
                prop_assert_eq!(c.mutants_killed(), 0);
                prop_assert_eq!(c.surviving_mutants(), 0);
            }
        }
    }

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn accepts_iff_killed_le_tested(
                tested in prop_oneof![0u32..16, (u32::MAX - 2)..=u32::MAX],
                killed in prop_oneof![0u32..16, (u32::MAX - 2)..=u32::MAX],
            ) {
                let out = MutationEvidenceCounts::try_new(tested, killed);
                if killed <= tested {
                    let counts = out.ok_or_else(|| TestCaseError::fail("expected Some"))?;
                    prop_assert_eq!(counts.mutants_tested(), tested);
                    prop_assert_eq!(counts.mutants_killed(), killed);
                    prop_assert_eq!(counts.surviving_mutants(), tested - killed);
                } else {
                    prop_assert_eq!(out, None);
                }
            }
        }
    }

    mod mutants_tested {
        use super::*;

        proptest! {
            #[test]
            fn matches_constructed_tested(
                tested in 0u32..100,
                offset in 0u32..100,
            ) {
                let killed = tested.saturating_sub(offset);
                let counts = MutationEvidenceCounts::try_new(tested, killed)
                    .ok_or_else(|| TestCaseError::fail("valid counts"))?;
                prop_assert_eq!(counts.mutants_tested(), tested);
            }
        }
    }

    mod mutants_killed {
        use super::*;

        proptest! {
            #[test]
            fn matches_constructed_killed_and_never_exceeds_tested(
                tested in 0u32..100,
                offset in 0u32..100,
            ) {
                let killed = tested.saturating_sub(offset);
                let counts = MutationEvidenceCounts::try_new(tested, killed)
                    .ok_or_else(|| TestCaseError::fail("valid counts"))?;
                prop_assert_eq!(counts.mutants_killed(), killed);
                prop_assert!(counts.mutants_killed() <= counts.mutants_tested());
            }
        }
    }

    mod surviving_mutants {
        use super::*;

        proptest! {
            #[test]
            fn equals_tested_minus_killed(
                tested in 0u32..100,
                offset in 0u32..100,
            ) {
                let killed = tested.saturating_sub(offset);
                let counts = MutationEvidenceCounts::try_new(tested, killed)
                    .ok_or_else(|| TestCaseError::fail("valid counts"))?;
                prop_assert_eq!(counts.surviving_mutants(), tested - killed);
            }
        }
    }

    mod record_backtest {
        use super::*;

        proptest! {
            #[test]
            fn monotonically_preserves_survivors_across_backtest_sequences(
                counts in counts_strategy(),
                pre_fix_caught in any::<bool>(),
                post_fix_false_positives in 0u32..3,
            ) {
                let clean = pre_fix_caught && post_fix_false_positives == 0;
                let next = counts.record_backtest(pre_fix_caught, post_fix_false_positives);
                prop_assert!(next.mutants_tested() >= counts.mutants_tested());
                prop_assert!(next.mutants_killed() <= next.mutants_tested());
                prop_assert!(next.surviving_mutants() >= counts.surviving_mutants());
                if counts.surviving_mutants() > 0 || !clean {
                    prop_assert!(next.surviving_mutants() > 0);
                }
                if counts.mutants_tested() < u32::MAX {
                    prop_assert_eq!(next.mutants_tested(), counts.mutants_tested() + 1);
                    prop_assert_eq!(
                        next.mutants_killed(),
                        counts.mutants_killed() + u32::from(clean)
                    );
                } else if clean {
                    prop_assert_eq!(next, counts);
                } else if counts.mutants_killed() == u32::MAX {
                    prop_assert_eq!(next.mutants_tested(), u32::MAX);
                    prop_assert_eq!(next.mutants_killed(), u32::MAX - 1);
                } else {
                    prop_assert_eq!(next, counts);
                }
            }
        }
    }

    mod record_surviving_mutant {
        use super::*;

        proptest! {
            #[test]
            fn always_yields_positive_survivors_and_commutes_with_backtest(
                counts in counts_strategy(),
                pre_fix_caught in any::<bool>(),
                post_fix_false_positives in 0u32..3,
            ) {
                let after = counts.record_surviving_mutant();
                prop_assert!(after.mutants_tested() >= counts.mutants_tested());
                prop_assert!(after.surviving_mutants() >= counts.surviving_mutants());
                prop_assert!(after.surviving_mutants() > 0);
                if counts.mutants_tested() < u32::MAX {
                    prop_assert_eq!(after.mutants_tested(), counts.mutants_tested() + 1);
                    prop_assert_eq!(after.mutants_killed(), counts.mutants_killed());
                } else if counts.mutants_killed() == u32::MAX {
                    prop_assert_eq!(after.mutants_killed(), u32::MAX - 1);
                } else {
                    prop_assert_eq!(after, counts);
                }
                if counts.mutants_tested() <= u32::MAX - 2 {
                    let mutant_then_bt =
                        after.record_backtest(pre_fix_caught, post_fix_false_positives);
                    let bt_then_mutant = counts
                        .record_backtest(pre_fix_caught, post_fix_false_positives)
                        .record_surviving_mutant();
                    prop_assert_eq!(mutant_then_bt, bt_then_mutant);
                    prop_assert!(mutant_then_bt.surviving_mutants() > 0);
                }
            }
        }
    }
}

mod check_cross_preference_alignment {
    use super::*;

    fn admit_bt_proposal(
        log: &mut SignalLog,
        seq: u64,
        oid: &GitOid,
        rule_name: &str,
        layer: PreventionLayer,
        witness: Option<ReproWitness>,
    ) -> Result<(), TestCaseError> {
        let ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Proposed,
            commit_oid: oid.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Proposal(
                ProposalPayload::try_new(
                    RuleId::try_new(String::from(rule_name))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    layer,
                    None,
                    SignalSummary::try_new(String::from("prop"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    RationaleText::try_new(String::from("rat"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    witness,
                )
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            ),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let id = EventId::try_new(2, seq).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert!(log.admit(id, ev).is_ok());
        Ok(())
    }

    fn admit_mutant(
        log: &mut SignalLog,
        seq: u64,
        oid: &GitOid,
        crate_name: &str,
    ) -> Result<(), TestCaseError> {
        let krate = CrateName::try_new(String::from(crate_name))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let mutant = MutantSpec::try_new(String::from("m:1"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::DstMutants,
            stratum: WorkStratum::L1,
            status: ClaimStatus::Observed,
            commit_oid: oid.clone(),
            affected_crates: AffectedCrates::try_new(vec![krate.clone()]).unwrap_or_default(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: SignalSummary::try_new(String::from("mutant"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                target_layer: None,
                witness: Some(ReproWitness::SurvivingMutant {
                    mutant,
                    target_crate: krate,
                    artifact_digest: None,
                }),
            }),
        })
        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let id = EventId::try_new(2, seq).map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        prop_assert!(log.admit(id, ev).is_ok());
        Ok(())
    }

    proptest! {
        #[test]
        fn accumulates_backtests_and_surviving_mutants_order_invariantly(
            backtests in prop::collection::vec((any::<bool>(), 0u32..3), 0..=3),
            survivors in 0u32..=2,
            mutants_first in any::<bool>(),
            filter_crate in any::<bool>(),
        ) {
            let oid = GitOid::try_new("c".repeat(40))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let strong_rule = RuleId::try_new(String::from("r:strong"))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let weak_crates: &[&str] = if filter_crate { &["symbiote-babl"] } else { &[] };
            let rules = vec![
                rule("r:strong", WorkStratum::L2, PreventionLayer::TypeShape, "t:ord", weak_crates, None)?,
                rule("r:weak", WorkStratum::L1, PreventionLayer::Guidance, "t:ord", weak_crates, None)?,
            ];

            let mut log = SignalLog::with_defaults();
            let mut seq = 1u64;
            let push_mutants = |log: &mut SignalLog, seq: &mut u64| -> Result<(), TestCaseError> {
                for _ in 0..survivors {
                    admit_mutant(log, *seq, &oid, "symbiote-babl")?;
                    *seq += 1;
                }
                if filter_crate {
                    // Non-matching crate must be ignored for scoped weak rules.
                    admit_mutant(log, *seq, &oid, "symbiote-kernel")?;
                    *seq += 1;
                }
                Ok(())
            };
            let push_backtests = |log: &mut SignalLog, seq: &mut u64| -> Result<(), TestCaseError> {
                // Witnessless proposal on stronger rule must not affect counts.
                admit_bt_proposal(log, *seq, &oid, "r:strong", PreventionLayer::TypeShape, None)?;
                *seq += 1;
                for &(pre_fix_caught, post_fix_false_positives) in &backtests {
                    admit_bt_proposal(
                        log,
                        *seq,
                        &oid,
                        "r:strong",
                        PreventionLayer::TypeShape,
                        Some(ReproWitness::HistoricalBacktest {
                            fix_commit: oid.clone(),
                            pre_fix_caught,
                            post_fix_false_positives,
                            detector_rule: strong_rule.clone(),
                        }),
                    )?;
                    *seq += 1;
                }
                Ok(())
            };

            if mutants_first {
                push_mutants(&mut log, &mut seq)?;
                push_backtests(&mut log, &mut seq)?;
            } else {
                push_backtests(&mut log, &mut seq)?;
                push_mutants(&mut log, &mut seq)?;
            }

            let (_, compactions) = check_cross_preference_alignment(&rules, &log);
            prop_assert_eq!(compactions.len(), 1);
            let check = &compactions[0].mutation_exit_check;
            let expected_tested = u32::try_from(backtests.len()).unwrap_or(u32::MAX) + survivors;
            let expected_killed: u32 = backtests
                .iter()
                .map(|&(caught, fp)| u32::from(caught && fp == 0))
                .sum();
            prop_assert_eq!(check.mutants_tested, expected_tested);
            prop_assert_eq!(check.mutants_killed, expected_killed);

            let expected_gate = if expected_tested == 0 {
                RetirementGateStatus::PendingMutationEvidence
            } else if expected_killed < expected_tested {
                RetirementGateStatus::SurvivingMutantsRemain
            } else {
                RetirementGateStatus::Satisfied
            };
            prop_assert_eq!(compactions[0].gate_status, expected_gate);
            if survivors > 0 {
                prop_assert_eq!(compactions[0].gate_status, RetirementGateStatus::SurvivingMutantsRemain);
            }
        }

        #[test]
        fn aligns_rules_and_projects_active_tensions_across_recontestation(
            l1 in prop::sample::select(PreventionLayer::members()),
            l2 in prop::sample::select(PreventionLayer::members()),
            recontest in any::<bool>(),
            defer_instead in any::<bool>(),
        ) {
            let oid = GitOid::try_new("b".repeat(40))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let mut log = SignalLog::with_defaults();
            let (t_id, r1_id, r2_id) = (
                EventId::try_new(1, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                EventId::try_new(1, 2).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                EventId::try_new(1, 3).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            );
            let t_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L4,
                status: ClaimStatus::Contested,
                commit_oid: oid.clone(),
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::PreferenceTension(
                    PreferenceTension::try_new(
                        RuleId::try_new(String::from("rt:1")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        RuleId::try_new(String::from("rt:2")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        WorkStratum::L4,
                        RationaleText::try_new(String::from("ctx")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    )
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                ),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(t_id, t_ev).is_ok());

            let first_verdict = if defer_instead { HumanVerdict::Deferred } else { HumanVerdict::Accepted };
            let r1_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::HumanRuling,
                stratum: WorkStratum::L4,
                status: first_verdict.resulting_claim_status(),
                commit_oid: oid.clone(),
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::try_new(vec![t_id]).unwrap_or_default(),
                body: SignalBody::HumanRuling(HumanRulingPayload {
                    target_event: t_id,
                    verdict: first_verdict,
                    rationale: RationaleText::try_new(String::from("r1")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: None,
                    rule_transitions: Some(RuleTransitions::empty()),
                }),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(r1_id, r1_ev).is_ok());

            if recontest {
                let r2_ev = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::HumanRuling,
                    stratum: WorkStratum::L4,
                    status: ClaimStatus::Contested,
                    commit_oid: oid,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::try_new(vec![t_id]).unwrap_or_default(),
                    body: SignalBody::HumanRuling(HumanRulingPayload {
                        target_event: t_id,
                        verdict: HumanVerdict::Contested,
                        rationale: RationaleText::try_new(String::from("r2")).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        trade_off: None,
                        rule_transitions: Some(RuleTransitions::empty()),
                    }),
                })
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                prop_assert!(log.admit(r2_id, r2_ev).is_ok());
            }

            let rules = vec![
                rule("r:a", WorkStratum::L2, l1, "t:shared", &[], None)?,
                rule("r:b", WorkStratum::L2, l2, "t:shared", &[], None)?,
                rule("r:exp-l", WorkStratum::L3, PreventionLayer::TypeShape, "t:e1", &[], Some("r:exp-r"))?,
                rule("r:exp-r", WorkStratum::L1, PreventionLayer::Guidance, "t:e2", &[], None)?,
                rule("r:exp-base", WorkStratum::L1, PreventionLayer::Guidance, "t:e3", &[], None)?,
                rule("r:exp-sup", WorkStratum::L3, PreventionLayer::TypeShape, "t:e4", &[], Some("r:exp-base"))?,
                rule("r:dup-z", WorkStratum::L1, PreventionLayer::Evaluation, "t:dup", &[], None)?,
                rule("r:dup-a", WorkStratum::L1, PreventionLayer::Evaluation, "t:dup", &[], None)?,
            ];
            let (findings, compactions) = check_cross_preference_alignment(&rules, &log);
            let expected_compactions = 2 + usize::from(l1 != l2);
            let expected_dups = 1 + usize::from(l1 == l2);
            let expected_tensions = usize::from(defer_instead || recontest);
            prop_assert_eq!(compactions.len(), expected_compactions);
            prop_assert_eq!(
                findings
                    .iter()
                    .filter(|f| f.kind == PreferenceAlignmentKind::SupersededByStrongerLayer)
                    .count(),
                expected_compactions
            );
            let dup_findings: alloc::vec::Vec<_> = findings
                .iter()
                .filter(|f| f.kind == PreferenceAlignmentKind::DuplicateAtSameLayer)
                .collect();
            prop_assert_eq!(dup_findings.len(), expected_dups);
            for dup in dup_findings {
                prop_assert!(dup.primary_rule < dup.secondary_rule);
            }
            prop_assert_eq!(
                findings
                    .iter()
                    .filter(|f| f.kind == PreferenceAlignmentKind::ActiveTension)
                    .count(),
                expected_tensions
            );
        }
    }
}

mod resolve_preference_states {
    use super::*;

    proptest! {
        #[test]
        fn replays_tensions_tradeoffs_and_markers_for_accepted_and_superseded(
            verdict in prop::sample::select(HumanVerdict::members()),
            include_trade_off in any::<bool>(),
            retire_marker in any::<bool>(),
            use_explicit in any::<bool>(),
        ) {
            let oid = GitOid::try_new("b".repeat(40))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let mut log = SignalLog::with_defaults();
            let (t_id, obs_id, r_id) = (
                EventId::try_new(1, 1).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                EventId::try_new(1, 2).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                EventId::try_new(1, 3).map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
            );
            let r_win = RuleId::try_new(String::from("r:win"))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            let r_yield = RuleId::try_new(String::from("r:yield"))
                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;

            let t_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Contested,
                commit_oid: oid.clone(),
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::PreferenceTension(
                    PreferenceTension::try_new(
                        r_win.clone(),
                        r_yield.clone(),
                        WorkStratum::L2,
                        RationaleText::try_new(String::from("ctx"))
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    )
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                ),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(t_id, t_ev).is_ok());

            let obs_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::DstSweep,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: oid.clone(),
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: SignalSummary::try_new(String::from("obs"))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    target_layer: None,
                    witness: None,
                }),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(obs_id, obs_ev).is_ok());

            let marker_text = if retire_marker {
                "ruling [retires=r:marked] [supersedes=r:unknown]"
            } else {
                "ruling [supersedes=r:marked] [retires=r:unknown]"
            };
            let study = if include_trade_off {
                Some(
                    TradeOffCaseStudy::try_new(
                        r_win,
                        r_yield,
                        WorkStratum::L2,
                        RationaleText::try_new(String::from("why"))
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        RationaleText::try_new(String::from("ctx"))
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    )
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                )
            } else {
                None
            };
            let applies_transitions = matches!(
                verdict,
                HumanVerdict::Accepted | HumanVerdict::Modified | HumanVerdict::Superseded
            );
            let explicit_transitions = if use_explicit {
                if applies_transitions {
                    let target = if retire_marker {
                        RuleTransitionKind::Retired
                    } else {
                        RuleTransitionKind::Superseded
                    };
                    Some(
                        RuleTransitions::try_new(vec![
                            RuleTransition {
                                rule_id: RuleId::try_new(String::from("r:explicit"))
                                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                                target,
                            },
                            RuleTransition {
                                rule_id: RuleId::try_new(String::from("r:missing"))
                                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                                target: RuleTransitionKind::Superseded,
                            },
                        ])
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    )
                } else {
                    Some(RuleTransitions::empty())
                }
            } else {
                None
            };
            let target_event = if verdict == HumanVerdict::Contested { obs_id } else { t_id };
            let r_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::HumanRuling,
                stratum: WorkStratum::L2,
                status: verdict.resulting_claim_status(),
                commit_oid: oid,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::try_new(vec![target_event]).unwrap_or_default(),
                body: SignalBody::HumanRuling(HumanRulingPayload {
                    target_event,
                    verdict,
                    rationale: RationaleText::try_new(String::from(marker_text))
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    trade_off: study.clone(),
                    rule_transitions: explicit_transitions,
                }),
            })
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
            prop_assert!(log.admit(r_id, r_ev).is_ok());
            prop_assert_eq!(
                log.trade_off_case_studies().count(),
                usize::from(include_trade_off)
            );

            let rules = vec![
                rule("r:win", WorkStratum::L2, PreventionLayer::TypeShape, "t:1", &[], None)?,
                rule("r:yield", WorkStratum::L2, PreventionLayer::Guidance, "t:1", &[], None)?,
                rule("r:marked", WorkStratum::L2, PreventionLayer::Evaluation, "t:2", &[], None)?,
                rule("r:explicit", WorkStratum::L2, PreventionLayer::Guidance, "t:3", &[], None)?,
            ];
            let resolved = resolve_preference_states(&rules, &log);
            prop_assert!(resolve_preference_states(&[], &log).is_empty());

            if include_trade_off && applies_transitions {
                prop_assert_eq!(resolved[0].status, PreferenceStatus::Active);
                prop_assert_eq!(resolved[1].status, PreferenceStatus::Superseded);
            } else {
                prop_assert_eq!(resolved[0].status, PreferenceStatus::Contested);
                prop_assert_eq!(resolved[1].status, PreferenceStatus::Contested);
            }
            let expected_target = if retire_marker {
                PreferenceStatus::Retired
            } else {
                PreferenceStatus::Superseded
            };
            if use_explicit {
                // Explicit rule_transitions never parse `[retires=...]` / `[supersedes=...]` from text.
                prop_assert_eq!(resolved[2].status, PreferenceStatus::Active);
                let expected_explicit = if applies_transitions {
                    expected_target
                } else {
                    PreferenceStatus::Active
                };
                prop_assert_eq!(resolved[3].status, expected_explicit);
            } else {
                // Legacy V1 fallback (rule_transitions == None) replays markers only on agreeing verdicts.
                let expected_marked = if applies_transitions {
                    expected_target
                } else {
                    PreferenceStatus::Active
                };
                prop_assert_eq!(resolved[2].status, expected_marked);
                prop_assert_eq!(resolved[3].status, PreferenceStatus::Active);
            }
        }
    }
}
