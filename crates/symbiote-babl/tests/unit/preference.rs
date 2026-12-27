use alloc::format;
use alloc::string::String;
use alloc::vec;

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

fn oid() -> Result<GitOid, String> {
    GitOid::try_new("a".repeat(40)).map_err(|e| format!("{e:?}"))
}

fn rule_id(raw: &str) -> Result<RuleId, String> {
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

fn make_rule(
    id: &str,
    stratum: WorkStratum,
    layer: PreventionLayer,
    topic: &str,
    crates: &[&str],
    supersedes: Option<&str>,
) -> Result<PreferenceRule, String> {
    let crate_list =
        crates.iter().filter_map(|c| CrateName::try_new(String::from(*c)).ok()).collect();
    let sup = match supersedes {
        Some(s) => Some(rule_id(s)?),
        None => None,
    };
    Ok(PreferenceRule {
        rule_id: rule_id(id)?,
        title: summary(id)?,
        stratum,
        layer,
        status: PreferenceStatus::Active,
        topic: rule_id(topic)?,
        affected_crates: AffectedCrates::try_new(crate_list).unwrap_or_default(),
        linked_tags: LinkedTags::empty(),
        supersedes_rule: sup,
    })
}

#[test]
fn preference_status_and_retirement_gate_methods_cover_all_variants() {
    for &st in PreferenceStatus::members() {
        assert_eq!(PreferenceStatus::parse(st.as_str()), Ok(st));
        assert_eq!(
            st.is_terminal(),
            matches!(st, PreferenceStatus::Superseded | PreferenceStatus::Retired)
        );
        assert_eq!(st.is_active(), st == PreferenceStatus::Active);
        for &next in PreferenceStatus::members() {
            assert_eq!(st.can_transition_to(next), !st.is_terminal() && st != next);
        }
    }
    for &g in RetirementGateStatus::members() {
        assert_eq!(RetirementGateStatus::parse(g.as_str()), Ok(g));
        assert_eq!(g.is_satisfied(), g == RetirementGateStatus::Satisfied);
    }
    for &k in PreferenceAlignmentKind::members() {
        assert_eq!(PreferenceAlignmentKind::parse(k.as_str()), Ok(k));
    }

    let ok_check = MutationExitCheck {
        replacement_layer: PreventionLayer::TypeShape,
        retired_layer: PreventionLayer::Guidance,
        mutants_tested: 4,
        mutants_killed: 4,
        witness: None,
    };
    assert_eq!(ok_check.gate_status(), RetirementGateStatus::Satisfied);
    assert!(ok_check.is_satisfied());

    let pending = MutationExitCheck {
        replacement_layer: PreventionLayer::TypeShape,
        retired_layer: PreventionLayer::Guidance,
        mutants_tested: 0,
        mutants_killed: 0,
        witness: None,
    };
    assert_eq!(pending.gate_status(), RetirementGateStatus::PendingMutationEvidence);
    assert!(!pending.is_satisfied());
}

#[test]
fn long_rule_ids_and_ruling_markers_are_bounded_through_public_apis() -> Result<(), String> {
    let mut log = SignalLog::with_defaults();
    let prop_id = ev_id(8, 1)?;
    admit_proposal(
        &mut log,
        prop_id,
        WorkStratum::L2,
        "rule:driver",
        PreventionLayer::TypeShape,
        None,
        None,
    )?;
    let ruling = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::HumanRuling,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Accepted,
        commit_oid: oid()?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::try_new(vec![prop_id]).unwrap_or_default(),
        body: SignalBody::HumanRuling(HumanRulingPayload {
            target_event: prop_id,
            verdict: HumanVerdict::Accepted,
            rationale: rationale(
                "Adopted [supersedes=rule:old] [retires=rule:legacy] [retires=] [supersedes=unclosed",
            )?,
            trade_off: None,
            rule_transitions: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(ev_id(8, 2)?, ruling).is_ok());

    let rules = vec![
        make_rule("rule:old", WorkStratum::L2, PreventionLayer::Guidance, "topic:m", &[], None)?,
        make_rule(
            "rule:legacy",
            WorkStratum::L2,
            PreventionLayer::Evaluation,
            "topic:m2",
            &[],
            None,
        )?,
    ];
    let resolved = resolve_preference_states(&rules, &log);
    assert_eq!(resolved[0].status, PreferenceStatus::Superseded);
    assert_eq!(resolved[1].status, PreferenceStatus::Retired);

    let long_strong = format!("rule:{}", "a".repeat(80));
    let long_weak = format!("rule:{}", "b".repeat(80));
    let long_rules = vec![
        make_rule(
            &long_strong,
            WorkStratum::L3,
            PreventionLayer::TypeShape,
            "topic:long",
            &[],
            None,
        )?,
        make_rule(&long_weak, WorkStratum::L2, PreventionLayer::Guidance, "topic:long", &[], None)?,
    ];
    let (_, compactions) =
        check_cross_preference_alignment(&long_rules, &SignalLog::with_defaults());
    assert_eq!(compactions.len(), 1);
    assert_eq!(compactions[0].proposal_id.as_str().len(), 128);
    Ok(())
}

#[test]
fn resolve_preference_states_replays_tensions_tradeoffs_and_markers() -> Result<(), String> {
    let mut log = SignalLog::with_defaults();
    let e1 = ev_id(1, 1)?;
    let tension = PreferenceTension::try_new(
        rule_id("pref:a")?,
        rule_id("pref:b")?,
        WorkStratum::L2,
        rationale("tension")?,
    )
    .map_err(|e| format!("{e:?}"))?;
    let ev1 = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::CrossReview,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Contested,
        commit_oid: oid()?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::PreferenceTension(tension),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(e1, ev1).is_ok());

    let rules = vec![
        make_rule("pref:a", WorkStratum::L2, PreventionLayer::TypeShape, "topic:1", &[], None)?,
        make_rule("pref:b", WorkStratum::L2, PreventionLayer::Guidance, "topic:1", &[], None)?,
        make_rule("pref:c", WorkStratum::L2, PreventionLayer::Evaluation, "topic:2", &[], None)?,
    ];
    let after_tension = resolve_preference_states(&rules, &log);
    assert_eq!(after_tension[0].status, PreferenceStatus::Contested);
    assert_eq!(after_tension[1].status, PreferenceStatus::Contested);

    let study = TradeOffCaseStudy::try_new(
        rule_id("pref:a")?,
        rule_id("pref:b")?,
        WorkStratum::L2,
        rationale("types win")?,
        rationale("context")?,
    )
    .map_err(|e| format!("{e:?}"))?;
    let ruling = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::HumanRuling,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Accepted,
        commit_oid: oid()?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::try_new(vec![e1]).unwrap_or_default(),
        body: SignalBody::HumanRuling(HumanRulingPayload {
            target_event: e1,
            verdict: HumanVerdict::Accepted,
            rationale: rationale("Decided [retires=pref:c] [supersedes=unknown:rule]")?,
            trade_off: Some(study),
            rule_transitions: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(ev_id(2, 1)?, ruling).is_ok());

    let obs = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::DstSweep,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Observed,
        commit_oid: oid()?,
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
    assert!(log.admit(ev_id(3, 1)?, obs).is_ok());

    let after_ruling = resolve_preference_states(&rules, &log);
    assert_eq!(after_ruling[0].status, PreferenceStatus::Active);
    assert_eq!(after_ruling[1].status, PreferenceStatus::Superseded);
    assert_eq!(after_ruling[2].status, PreferenceStatus::Retired);

    // Also resolve against an empty rule slice to cover absent-rule lookup paths.
    assert_eq!(resolve_preference_states(&[], &log), []);
    Ok(())
}

fn admit_proposal(
    log: &mut SignalLog,
    id: EventId,
    stratum: WorkStratum,
    rule: &str,
    layer: PreventionLayer,
    supersedes: Option<PreventionLayer>,
    witness: Option<ReproWitness>,
) -> Result<(), String> {
    let ev = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::StaticVerify,
        stratum,
        status: ClaimStatus::Proposed,
        commit_oid: oid()?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Proposal(
            ProposalPayload::try_new(
                rule_id(rule)?,
                layer,
                supersedes,
                summary(rule)?,
                rationale("r")?,
                witness,
            )
            .map_err(|e| format!("{e:?}"))?,
        ),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(id, ev).is_ok());
    Ok(())
}

fn admit_mutant_obs(log: &mut SignalLog, id: EventId, crate_name: &str) -> Result<(), String> {
    let krate = CrateName::try_new(String::from(crate_name)).map_err(|e| format!("{e:?}"))?;
    let mutant =
        MutantSpec::try_new(String::from("src/lib.rs:1:1")).map_err(|e| format!("{e:?}"))?;
    let obs = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::DstMutants,
        stratum: WorkStratum::L1,
        status: ClaimStatus::Observed,
        commit_oid: oid()?,
        affected_crates: AffectedCrates::try_new(vec![krate.clone()]).unwrap_or_default(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: summary("surviving mutant")?,
            target_layer: Some(PreventionLayer::Evaluation),
            witness: Some(ReproWitness::SurvivingMutant {
                mutant,
                target_crate: krate,
                artifact_digest: None,
            }),
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(id, obs).is_ok());
    Ok(())
}

fn admit_tension_and_ruling(
    log: &mut SignalLog,
    tension_id: EventId,
    ruling_id: EventId,
    first: &str,
    second: &str,
    verdict: HumanVerdict,
) -> Result<(), String> {
    let t_ev = SignalEvent::try_new(SignalEventParams {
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
                rule_id(first)?,
                rule_id(second)?,
                WorkStratum::L4,
                rationale("tension")?,
            )
            .map_err(|e| format!("{e:?}"))?,
        ),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(tension_id, t_ev).is_ok());
    let r_ev = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::HumanRuling,
        stratum: WorkStratum::L4,
        status: verdict.resulting_claim_status(),
        commit_oid: oid()?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::try_new(vec![tension_id]).unwrap_or_default(),
        body: SignalBody::HumanRuling(HumanRulingPayload {
            target_event: tension_id,
            verdict,
            rationale: rationale("ruling")?,
            trade_off: None,
            rule_transitions: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(ruling_id, r_ev).is_ok());
    Ok(())
}

fn build_alignment_log() -> Result<SignalLog, String> {
    let mut log = SignalLog::with_defaults();
    admit_proposal(
        &mut log,
        ev_id(1, 1)?,
        WorkStratum::L2,
        "rule:strong",
        PreventionLayer::TypeShape,
        Some(PreventionLayer::Guidance),
        Some(ReproWitness::HistoricalBacktest {
            fix_commit: oid()?,
            pre_fix_caught: true,
            post_fix_false_positives: 0,
            detector_rule: rule_id("rule:strong")?,
        }),
    )?;
    admit_proposal(
        &mut log,
        ev_id(1, 7)?,
        WorkStratum::L2,
        "rule:strong",
        PreventionLayer::TypeShape,
        None,
        None,
    )?;
    admit_proposal(
        &mut log,
        ev_id(1, 8)?,
        WorkStratum::L3,
        "rule:explicit-right-strong",
        PreventionLayer::DeterministicTool,
        None,
        Some(ReproWitness::HistoricalBacktest {
            fix_commit: oid()?,
            pre_fix_caught: true,
            post_fix_false_positives: 1,
            detector_rule: rule_id("rule:explicit-right-strong")?,
        }),
    )?;
    admit_proposal(
        &mut log,
        ev_id(1, 10)?,
        WorkStratum::L4,
        "rule:explicit-strong",
        PreventionLayer::BoundaryProof,
        None,
        Some(ReproWitness::HistoricalBacktest {
            fix_commit: oid()?,
            pre_fix_caught: false,
            post_fix_false_positives: 0,
            detector_rule: rule_id("rule:explicit-strong")?,
        }),
    )?;
    admit_mutant_obs(&mut log, ev_id(1, 2)?, "symbiote-babl")?;
    admit_mutant_obs(&mut log, ev_id(1, 4)?, "symbiote-kernel")?;
    admit_tension_and_ruling(
        &mut log,
        ev_id(1, 5)?,
        ev_id(1, 6)?,
        "rule:rt1",
        "rule:rt2",
        HumanVerdict::Accepted,
    )?;
    admit_tension_and_ruling(
        &mut log,
        ev_id(1, 3)?,
        ev_id(1, 9)?,
        "rule:t1",
        "rule:t2",
        HumanVerdict::Deferred,
    )?;
    Ok(log)
}

fn build_alignment_rules() -> Result<alloc::vec::Vec<PreferenceRule>, String> {
    Ok(vec![
        make_rule(
            "rule:weak",
            WorkStratum::L3,
            PreventionLayer::Guidance,
            "topic:a",
            &["symbiote-babl"],
            None,
        )?,
        make_rule(
            "rule:strong",
            WorkStratum::L2,
            PreventionLayer::TypeShape,
            "topic:a",
            &["symbiote-babl"],
            None,
        )?,
        make_rule(
            "rule:dup-b",
            WorkStratum::L2,
            PreventionLayer::Evaluation,
            "topic:b",
            &[],
            None,
        )?,
        make_rule(
            "rule:dup-a",
            WorkStratum::L2,
            PreventionLayer::Evaluation,
            "topic:b",
            &[],
            None,
        )?,
        make_rule(
            "rule:explicit-strong",
            WorkStratum::L4,
            PreventionLayer::BoundaryProof,
            "topic:c",
            &[],
            Some("rule:explicit-weak"),
        )?,
        make_rule(
            "rule:explicit-weak",
            WorkStratum::L1,
            PreventionLayer::Guidance,
            "topic:d",
            &[],
            None,
        )?,
        make_rule(
            "rule:explicit-right-weak",
            WorkStratum::L1,
            PreventionLayer::Guidance,
            "topic:e",
            &[],
            None,
        )?,
        make_rule(
            "rule:explicit-right-strong",
            WorkStratum::L3,
            PreventionLayer::DeterministicTool,
            "topic:f",
            &[],
            Some("rule:explicit-right-weak"),
        )?,
        make_rule(
            "rule:dup-x",
            WorkStratum::L2,
            PreventionLayer::Evaluation,
            "topic:dup2",
            &[],
            None,
        )?,
        make_rule(
            "rule:dup-y",
            WorkStratum::L2,
            PreventionLayer::Evaluation,
            "topic:dup2",
            &[],
            None,
        )?,
        make_rule(
            "rule:unrelated",
            WorkStratum::L1,
            PreventionLayer::Guidance,
            "topic:z",
            &[],
            None,
        )?,
    ])
}

#[test]
fn check_cross_preference_alignment_emits_compactions_duplicates_and_tensions() -> Result<(), String>
{
    let log = build_alignment_log()?;
    let rules = build_alignment_rules()?;

    let (findings, compactions) = check_cross_preference_alignment(&rules, &log);
    assert!(findings.iter().any(|f| f.kind == PreferenceAlignmentKind::SupersededByStrongerLayer));
    let dups: alloc::vec::Vec<_> = findings
        .iter()
        .filter(|f| f.kind == PreferenceAlignmentKind::DuplicateAtSameLayer)
        .collect();
    assert_eq!(dups.len(), 2);
    for dup in dups {
        assert!(dup.primary_rule < dup.secondary_rule);
    }
    assert!(findings.iter().any(|f| f.kind == PreferenceAlignmentKind::ActiveTension));
    assert_eq!(compactions.len(), 3);

    let strong_id = rule_id("rule:strong")?;
    let strong_compact = compactions
        .iter()
        .find(|c| c.superseding_rule == strong_id)
        .ok_or_else(|| String::from("missing strong compaction"))?;
    assert_eq!(strong_compact.gate_status, RetirementGateStatus::SurvivingMutantsRemain);

    #[cfg(feature = "serde")]
    {
        let json = serde_json::to_string(&compactions).map_err(|e| format!("{e:?}"))?;
        let decoded: alloc::vec::Vec<CompactionProposal> =
            serde_json::from_str(&json).map_err(|e| format!("{e:?}"))?;
        assert_eq!(decoded, compactions);

        let f_json = serde_json::to_string(&findings).map_err(|e| format!("{e:?}"))?;
        let f_dec: alloc::vec::Vec<PreferenceAlignmentFinding> =
            serde_json::from_str(&f_json).map_err(|e| format!("{e:?}"))?;
        assert_eq!(f_dec, findings);
    }
    Ok(())
}

mod mutation_evidence_counts {
    use super::*;

    mod empty {
        use super::*;

        #[test]
        fn starts_at_zero_tested_killed_and_surviving() {
            let counts = MutationEvidenceCounts::empty();
            assert_eq!(counts.mutants_tested(), 0);
            assert_eq!(counts.mutants_killed(), 0);
            assert_eq!(counts.surviving_mutants(), 0);
        }
    }

    mod try_new {
        use super::*;

        #[test]
        fn accepts_killed_le_tested_and_rejects_killed_gt_tested() {
            let zero = MutationEvidenceCounts::try_new(0, 0);
            assert_eq!(zero, Some(MutationEvidenceCounts::empty()));

            let valid = MutationEvidenceCounts::try_new(5, 3);
            assert!(valid.is_some());
            if let Some(counts) = valid {
                assert_eq!(counts.mutants_tested(), 5);
                assert_eq!(counts.mutants_killed(), 3);
                assert_eq!(counts.surviving_mutants(), 2);
            }

            let equal_max = MutationEvidenceCounts::try_new(u32::MAX, u32::MAX);
            assert!(equal_max.is_some());
            if let Some(counts) = equal_max {
                assert_eq!(counts.mutants_tested(), u32::MAX);
                assert_eq!(counts.mutants_killed(), u32::MAX);
                assert_eq!(counts.surviving_mutants(), 0);
            }

            assert_eq!(MutationEvidenceCounts::try_new(0, 1), None);
            assert_eq!(MutationEvidenceCounts::try_new(4, 5), None);
            assert_eq!(MutationEvidenceCounts::try_new(u32::MAX - 1, u32::MAX), None);
        }
    }

    mod mutants_tested {
        use super::*;

        #[test]
        fn returns_total_tested_count() -> Result<(), String> {
            assert_eq!(MutationEvidenceCounts::empty().mutants_tested(), 0);
            let counts = MutationEvidenceCounts::try_new(7, 4).ok_or("valid counts")?;
            assert_eq!(counts.mutants_tested(), 7);
            Ok(())
        }
    }

    mod mutants_killed {
        use super::*;

        #[test]
        fn returns_killed_count() -> Result<(), String> {
            assert_eq!(MutationEvidenceCounts::empty().mutants_killed(), 0);
            let counts = MutationEvidenceCounts::try_new(7, 4).ok_or("valid counts")?;
            assert_eq!(counts.mutants_killed(), 4);
            Ok(())
        }
    }

    mod surviving_mutants {
        use super::*;

        #[test]
        fn returns_difference_between_tested_and_killed() -> Result<(), String> {
            assert_eq!(MutationEvidenceCounts::empty().surviving_mutants(), 0);
            let clean = MutationEvidenceCounts::try_new(7, 7).ok_or("valid counts")?;
            assert_eq!(clean.surviving_mutants(), 0);
            let surviving = MutationEvidenceCounts::try_new(7, 4).ok_or("valid counts")?;
            assert_eq!(surviving.surviving_mutants(), 3);
            Ok(())
        }
    }

    mod record_backtest {
        use super::*;

        #[test]
        fn accumulates_clean_and_unclean_backtests_and_preserves_survivors_at_saturation()
        -> Result<(), String> {
            let start = MutationEvidenceCounts::empty();
            let one_clean = start.record_backtest(true, 0);
            assert_eq!(one_clean.mutants_tested(), 1);
            assert_eq!(one_clean.mutants_killed(), 1);
            assert_eq!(one_clean.surviving_mutants(), 0);

            let two_clean = one_clean.record_backtest(true, 0);
            assert_eq!(two_clean.mutants_tested(), 2);
            assert_eq!(two_clean.mutants_killed(), 2);
            assert_eq!(two_clean.surviving_mutants(), 0);

            let missed = two_clean.record_backtest(false, 0);
            assert_eq!(missed.mutants_tested(), 3);
            assert_eq!(missed.mutants_killed(), 2);
            assert_eq!(missed.surviving_mutants(), 1);

            let fp = start.record_backtest(true, 1);
            assert_eq!(fp.mutants_tested(), 1);
            assert_eq!(fp.mutants_killed(), 0);
            assert_eq!(fp.surviving_mutants(), 1);

            // Clean backtest after a survivor preserves surviving_mutants > 0.
            let after_fp = fp.record_backtest(true, 0);
            assert_eq!(after_fp.mutants_tested(), 2);
            assert_eq!(after_fp.mutants_killed(), 1);
            assert_eq!(after_fp.surviving_mutants(), 1);

            // Boundary just below saturation increments normally.
            let near_max =
                MutationEvidenceCounts::try_new(u32::MAX - 1, u32::MAX - 2).ok_or("valid")?;
            let near_clean = near_max.record_backtest(true, 0);
            assert_eq!(near_clean.mutants_tested(), u32::MAX);
            assert_eq!(near_clean.mutants_killed(), u32::MAX - 1);
            assert_eq!(near_clean.surviving_mutants(), 1);

            // At u32::MAX saturation, clean backtest never allows killed to catch up to tested.
            let sat_survivor = near_clean.record_backtest(true, 0);
            assert_eq!(sat_survivor.mutants_tested(), u32::MAX);
            assert_eq!(sat_survivor.mutants_killed(), u32::MAX - 1);
            assert_eq!(sat_survivor.surviving_mutants(), 1);

            // At (u32::MAX, u32::MAX), clean backtest stays saturated clean; unclean forces 1 survivor.
            let sat_clean = MutationEvidenceCounts::try_new(u32::MAX, u32::MAX).ok_or("valid")?;
            let still_clean = sat_clean.record_backtest(true, 0);
            assert_eq!(still_clean.mutants_tested(), u32::MAX);
            assert_eq!(still_clean.mutants_killed(), u32::MAX);
            let now_surviving = sat_clean.record_backtest(false, 0);
            assert_eq!(now_surviving.mutants_tested(), u32::MAX);
            assert_eq!(now_surviving.mutants_killed(), u32::MAX - 1);
            assert_eq!(now_surviving.surviving_mutants(), 1);

            // At (u32::MAX, u32::MAX - 2), unclean backtest preserves existing gap without shrinking it.
            let sat_two = MutationEvidenceCounts::try_new(u32::MAX, u32::MAX - 2).ok_or("valid")?;
            let sat_two_after = sat_two.record_backtest(false, 0);
            assert_eq!(sat_two_after.mutants_tested(), u32::MAX);
            assert_eq!(sat_two_after.mutants_killed(), u32::MAX - 2);
            assert_eq!(sat_two_after.surviving_mutants(), 2);
            Ok(())
        }
    }

    mod record_surviving_mutant {
        use super::*;

        #[test]
        fn increments_tested_only_and_keeps_positive_survivors_at_saturation() -> Result<(), String>
        {
            let start = MutationEvidenceCounts::empty();
            let one = start.record_surviving_mutant();
            assert_eq!(one.mutants_tested(), 1);
            assert_eq!(one.mutants_killed(), 0);
            assert_eq!(one.surviving_mutants(), 1);

            let sat_clean = MutationEvidenceCounts::try_new(u32::MAX, u32::MAX).ok_or("valid")?;
            let sat_after = sat_clean.record_surviving_mutant();
            assert_eq!(sat_after.mutants_tested(), u32::MAX);
            assert_eq!(sat_after.mutants_killed(), u32::MAX - 1);
            assert_eq!(sat_after.surviving_mutants(), 1);
            Ok(())
        }
    }
}

mod check_cross_preference_alignment {
    use super::*;

    fn pair_rules() -> Result<alloc::vec::Vec<PreferenceRule>, String> {
        Ok(vec![
            make_rule(
                "rule:strong",
                WorkStratum::L2,
                PreventionLayer::TypeShape,
                "topic:order",
                &["symbiote-babl"],
                None,
            )?,
            make_rule(
                "rule:weak",
                WorkStratum::L2,
                PreventionLayer::Guidance,
                "topic:order",
                &["symbiote-babl"],
                None,
            )?,
        ])
    }

    fn clean_backtest(rule: &str) -> Result<ReproWitness, String> {
        Ok(ReproWitness::HistoricalBacktest {
            fix_commit: oid()?,
            pre_fix_caught: true,
            post_fix_false_positives: 0,
            detector_rule: rule_id(rule)?,
        })
    }

    fn unclean_backtest(rule: &str) -> Result<ReproWitness, String> {
        Ok(ReproWitness::HistoricalBacktest {
            fix_commit: oid()?,
            pre_fix_caught: true,
            post_fix_false_positives: 1,
            detector_rule: rule_id(rule)?,
        })
    }

    #[test]
    fn accumulates_backtests_and_surviving_mutants_independently_of_order() -> Result<(), String> {
        let rules = pair_rules()?;

        // Order A: surviving mutant before clean backtest.
        let mut mutant_first = SignalLog::with_defaults();
        admit_mutant_obs(&mut mutant_first, ev_id(6, 1)?, "symbiote-babl")?;
        admit_proposal(
            &mut mutant_first,
            ev_id(6, 2)?,
            WorkStratum::L2,
            "rule:strong",
            PreventionLayer::TypeShape,
            Some(PreventionLayer::Guidance),
            Some(clean_backtest("rule:strong")?),
        )?;

        // Order B: clean backtest before surviving mutant.
        let mut backtest_first = SignalLog::with_defaults();
        admit_proposal(
            &mut backtest_first,
            ev_id(6, 1)?,
            WorkStratum::L2,
            "rule:strong",
            PreventionLayer::TypeShape,
            Some(PreventionLayer::Guidance),
            Some(clean_backtest("rule:strong")?),
        )?;
        admit_mutant_obs(&mut backtest_first, ev_id(6, 2)?, "symbiote-babl")?;

        let (_, comp_a) = check_cross_preference_alignment(&rules, &mutant_first);
        let (_, comp_b) = check_cross_preference_alignment(&rules, &backtest_first);
        assert_eq!(comp_a.len(), 1);
        assert_eq!(comp_b.len(), 1);
        assert_eq!(comp_a[0].gate_status, RetirementGateStatus::SurvivingMutantsRemain);
        assert_eq!(comp_b[0].gate_status, RetirementGateStatus::SurvivingMutantsRemain);
        assert_eq!(comp_a[0].mutation_exit_check.mutants_tested, 2);
        assert_eq!(comp_a[0].mutation_exit_check.mutants_killed, 1);
        assert_eq!(comp_b[0].mutation_exit_check.mutants_tested, 2);
        assert_eq!(comp_b[0].mutation_exit_check.mutants_killed, 1);

        // Two clean backtests accumulate to 2/2 and satisfy the gate.
        let mut two_clean = SignalLog::with_defaults();
        for seq in 1..=2 {
            admit_proposal(
                &mut two_clean,
                ev_id(6, seq)?,
                WorkStratum::L2,
                "rule:strong",
                PreventionLayer::TypeShape,
                Some(PreventionLayer::Guidance),
                Some(clean_backtest("rule:strong")?),
            )?;
        }
        let (_, comp_two) = check_cross_preference_alignment(&rules, &two_clean);
        assert_eq!(comp_two.len(), 1);
        assert_eq!(comp_two[0].gate_status, RetirementGateStatus::Satisfied);
        assert_eq!(comp_two[0].mutation_exit_check.mutants_tested, 2);
        assert_eq!(comp_two[0].mutation_exit_check.mutants_killed, 2);

        // An unclean backtest followed by a clean backtest accumulates to 1/2 and stays blocked.
        let mut unclean_then_clean = SignalLog::with_defaults();
        admit_proposal(
            &mut unclean_then_clean,
            ev_id(6, 1)?,
            WorkStratum::L2,
            "rule:strong",
            PreventionLayer::TypeShape,
            Some(PreventionLayer::Guidance),
            Some(unclean_backtest("rule:strong")?),
        )?;
        admit_proposal(
            &mut unclean_then_clean,
            ev_id(6, 2)?,
            WorkStratum::L2,
            "rule:strong",
            PreventionLayer::TypeShape,
            Some(PreventionLayer::Guidance),
            Some(clean_backtest("rule:strong")?),
        )?;
        let (_, comp_mixed) = check_cross_preference_alignment(&rules, &unclean_then_clean);
        assert_eq!(comp_mixed.len(), 1);
        assert_eq!(comp_mixed[0].gate_status, RetirementGateStatus::SurvivingMutantsRemain);
        assert_eq!(comp_mixed[0].mutation_exit_check.mutants_tested, 2);
        assert_eq!(comp_mixed[0].mutation_exit_check.mutants_killed, 1);
        Ok(())
    }

    #[test]
    fn detects_compactions_duplicates_and_re_contested_tensions() -> Result<(), String> {
        check_cross_preference_alignment_emits_compactions_duplicates_and_tensions()?;

        // A tension resolved by Accepted and later re-contested must resurface as ActiveTension.
        let mut log = SignalLog::with_defaults();
        let (t_id, accept_id, recontest_id) = (ev_id(4, 1)?, ev_id(4, 2)?, ev_id(4, 3)?);
        admit_tension_and_ruling(
            &mut log,
            t_id,
            accept_id,
            "rule:r1",
            "rule:r2",
            HumanVerdict::Accepted,
        )?;
        let (before_findings, _) = check_cross_preference_alignment(&[], &log);
        assert!(!before_findings.iter().any(|f| f.kind == PreferenceAlignmentKind::ActiveTension));

        let recontest = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum: WorkStratum::L4,
            status: ClaimStatus::Contested,
            commit_oid: oid()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::try_new(vec![t_id]).unwrap_or_default(),
            body: SignalBody::HumanRuling(HumanRulingPayload {
                target_event: t_id,
                verdict: HumanVerdict::Contested,
                rationale: rationale("re-contested by new evidence")?,
                trade_off: None,
                rule_transitions: Some(RuleTransitions::empty()),
            }),
        })
        .map_err(|e| format!("{e:?}"))?;
        assert!(log.admit(recontest_id, recontest).is_ok());

        let (after_findings, _) = check_cross_preference_alignment(&[], &log);
        assert!(after_findings.iter().any(|f| f.kind == PreferenceAlignmentKind::ActiveTension));
        Ok(())
    }
}

mod resolve_preference_states {
    use super::*;

    fn admit_ruling(
        log: &mut SignalLog,
        id: EventId,
        target_event: EventId,
        verdict: HumanVerdict,
        text: &str,
        rule_transitions: Option<RuleTransitions>,
    ) -> Result<(), String> {
        let ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum: WorkStratum::L2,
            status: verdict.resulting_claim_status(),
            commit_oid: oid()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::try_new(vec![target_event]).unwrap_or_default(),
            body: SignalBody::HumanRuling(HumanRulingPayload {
                target_event,
                verdict,
                rationale: rationale(text)?,
                trade_off: None,
                rule_transitions,
            }),
        })
        .map_err(|e| format!("{e:?}"))?;
        assert!(log.admit(id, ev).is_ok());
        Ok(())
    }

    #[test]
    fn replays_tensions_tradeoffs_and_markers_on_accepted_and_superseded_rulings()
    -> Result<(), String> {
        resolve_preference_states_replays_tensions_tradeoffs_and_markers()?;

        let mut log = SignalLog::with_defaults();
        let (prop_id, accept_id, supersede_id) = (ev_id(5, 1)?, ev_id(5, 2)?, ev_id(5, 3)?);
        admit_proposal(
            &mut log,
            prop_id,
            WorkStratum::L2,
            "pref:old",
            PreventionLayer::Evaluation,
            None,
            None,
        )?;
        admit_ruling(
            &mut log,
            accept_id,
            prop_id,
            HumanVerdict::Accepted,
            "accepted initially",
            Some(RuleTransitions::empty()),
        )?;
        admit_ruling(
            &mut log,
            supersede_id,
            prop_id,
            HumanVerdict::Superseded,
            "replaced [supersedes=pref:old]",
            None,
        )?;

        let rules = vec![
            make_rule(
                "pref:old",
                WorkStratum::L2,
                PreventionLayer::Evaluation,
                "topic:sup",
                &[],
                None,
            )?,
            make_rule(
                "pref:kept",
                WorkStratum::L2,
                PreventionLayer::Evaluation,
                "topic:kept",
                &[],
                None,
            )?,
        ];
        // A Rejected ruling must not apply `[supersedes=...]` or `[retires=...]` markers.
        let (kept_prop_id, reject_id) = (ev_id(5, 4)?, ev_id(5, 5)?);
        admit_proposal(
            &mut log,
            kept_prop_id,
            WorkStratum::L2,
            "pref:kept",
            PreventionLayer::Evaluation,
            None,
            None,
        )?;
        admit_ruling(
            &mut log,
            reject_id,
            kept_prop_id,
            HumanVerdict::Rejected,
            "rejected [supersedes=pref:kept]",
            None,
        )?;

        let resolved = resolve_preference_states(&rules, &log);
        assert_eq!(resolved[0].status, PreferenceStatus::Superseded);
        assert_eq!(resolved[1].status, PreferenceStatus::Active);
        Ok(())
    }

    #[test]
    fn replays_explicit_rule_transitions_without_parsing_rationale_markers() -> Result<(), String> {
        let mut explicit_log = SignalLog::with_defaults();
        let (ep1, er1, ep2, er2) = (ev_id(6, 1)?, ev_id(6, 2)?, ev_id(6, 3)?, ev_id(6, 4)?);
        admit_proposal(
            &mut explicit_log,
            ep1,
            WorkStratum::L2,
            "pref:explicit-ret",
            PreventionLayer::TypeShape,
            None,
            None,
        )?;
        let explicit_ruling = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Accepted,
            commit_oid: oid()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::try_new(vec![ep1]).unwrap_or_default(),
            body: SignalBody::HumanRuling(HumanRulingPayload {
                target_event: ep1,
                verdict: HumanVerdict::Accepted,
                rationale: rationale("quotes [retires=pref:quoted] [supersedes=pref:quoted]")?,
                trade_off: None,
                rule_transitions: Some(
                    RuleTransitions::try_new(vec![
                        RuleTransition {
                            rule_id: rule_id("pref:explicit-ret")?,
                            target: RuleTransitionKind::Retired,
                        },
                        RuleTransition {
                            rule_id: rule_id("pref:missing")?,
                            target: RuleTransitionKind::Superseded,
                        },
                    ])
                    .map_err(|e| format!("{e:?}"))?,
                ),
            }),
        })
        .map_err(|e| format!("{e:?}"))?;
        assert!(explicit_log.admit(er1, explicit_ruling).is_ok());

        admit_proposal(
            &mut explicit_log,
            ep2,
            WorkStratum::L2,
            "pref:quoted",
            PreventionLayer::Guidance,
            None,
            None,
        )?;
        let empty_explicit = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Accepted,
            commit_oid: oid()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::try_new(vec![ep2]).unwrap_or_default(),
            body: SignalBody::HumanRuling(HumanRulingPayload {
                target_event: ep2,
                verdict: HumanVerdict::Accepted,
                rationale: rationale("mentions [retires=pref:quoted] without acting")?,
                trade_off: None,
                rule_transitions: Some(RuleTransitions::empty()),
            }),
        })
        .map_err(|e| format!("{e:?}"))?;
        assert!(explicit_log.admit(er2, empty_explicit).is_ok());

        let explicit_rules = vec![
            make_rule(
                "pref:explicit-ret",
                WorkStratum::L2,
                PreventionLayer::Guidance,
                "topic:e1",
                &[],
                None,
            )?,
            make_rule(
                "pref:quoted",
                WorkStratum::L2,
                PreventionLayer::Guidance,
                "topic:e2",
                &[],
                None,
            )?,
        ];
        let explicit_resolved = resolve_preference_states(&explicit_rules, &explicit_log);
        assert_eq!(explicit_resolved[0].status, PreferenceStatus::Retired);
        assert_eq!(explicit_resolved[1].status, PreferenceStatus::Active);
        Ok(())
    }

    #[test]
    fn ignores_trade_off_on_non_agreeing_rulings_while_preserving_log_note() -> Result<(), String> {
        let rules = vec![
            make_rule(
                "pref:win",
                WorkStratum::L2,
                PreventionLayer::TypeShape,
                "topic:w",
                &[],
                None,
            )?,
            make_rule(
                "pref:yield",
                WorkStratum::L2,
                PreventionLayer::Guidance,
                "topic:w",
                &[],
                None,
            )?,
        ];
        let study = TradeOffCaseStudy::try_new(
            rule_id("pref:win")?,
            rule_id("pref:yield")?,
            WorkStratum::L2,
            rationale("win beats yield")?,
            rationale("note context")?,
        )
        .map_err(|e| format!("{e:?}"))?;

        for verdict in [HumanVerdict::Rejected, HumanVerdict::Deferred, HumanVerdict::Contested] {
            let mut log = SignalLog::with_defaults();
            let (t_id, obs_id, r_id) = (ev_id(7, 1)?, ev_id(7, 2)?, ev_id(7, 3)?);
            let t_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Contested,
                commit_oid: oid()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::PreferenceTension(
                    PreferenceTension::try_new(
                        rule_id("pref:win")?,
                        rule_id("pref:yield")?,
                        WorkStratum::L2,
                        rationale("contested pair")?,
                    )
                    .map_err(|e| format!("{e:?}"))?,
                ),
            })
            .map_err(|e| format!("{e:?}"))?;
            assert!(log.admit(t_id, t_ev).is_ok());

            let obs_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::DstSweep,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Observed,
                commit_oid: oid()?,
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
            assert!(log.admit(obs_id, obs_ev).is_ok());

            let ruling_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::HumanRuling,
                stratum: WorkStratum::L2,
                status: verdict.resulting_claim_status(),
                commit_oid: oid()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::try_new(vec![obs_id]).unwrap_or_default(),
                body: SignalBody::HumanRuling(HumanRulingPayload {
                    target_event: obs_id,
                    verdict,
                    rationale: rationale("non-agreeing trade-off note")?,
                    trade_off: Some(study.clone()),
                    rule_transitions: Some(RuleTransitions::empty()),
                }),
            })
            .map_err(|e| format!("{e:?}"))?;
            assert!(log.admit(r_id, ruling_ev).is_ok());

            assert_eq!(
                log.trade_off_case_studies().collect::<alloc::vec::Vec<_>>(),
                vec![(r_id, &study)]
            );
            let resolved = resolve_preference_states(&rules, &log);
            assert_eq!(resolved[0].status, PreferenceStatus::Contested);
            assert_eq!(resolved[1].status, PreferenceStatus::Contested);
        }
        Ok(())
    }
}
