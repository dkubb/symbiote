use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use symbiote_event_log::EventId;

use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FailureClass, FormatVersion, GitOid,
    HumanVerdict, LinkedTags, MutantSpec, MutationExitCheck, ObservationPayload,
    OrthogonalChallengeKind, PreferenceRule, PreferenceStatus, PreferenceTension, PreventionLayer,
    ProposalPayload, RationaleText, ReproWitness, RequirementTag, RetirementGateStatus, RuleId,
    RuleTransition, RuleTransitionKind, RuleTransitions, RulingError, RulingRequest, SignalBody,
    SignalEvent, SignalEventParams, SignalLane, SignalLog, SignalSource, SignalSummary,
    TradeOffCaseStudy, WorkStratum, analyze_signal_log, apply_human_ruling,
    classify_observation_failure_class, effective_claim_status, plan_promotions,
};
#[cfg(feature = "serde")]
use symbiote_babl::{PromotionPlan, PromotionReport};

fn oid() -> Result<GitOid, String> {
    GitOid::try_new("a".repeat(40)).map_err(|e| format!("{e:?}"))
}

fn ev_id(p: u16, s: u64) -> Result<EventId, String> {
    EventId::try_new(p, s).map_err(|e| format!("{e:?}"))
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

fn krate(raw: &str) -> Result<CrateName, String> {
    CrateName::try_new(String::from(raw)).map_err(|e| format!("{e:?}"))
}

fn tag(raw: &str) -> Result<RequirementTag, String> {
    RequirementTag::parse(raw).map_err(|e| format!("{e:?}"))
}

fn obs_event(
    source: SignalSource,
    stratum: WorkStratum,
    crates: &[&str],
    tags: &[&str],
    text: &str,
    target_layer: Option<PreventionLayer>,
    witness: Option<ReproWitness>,
) -> Result<SignalEvent, String> {
    let mut crate_vec = Vec::new();
    for c in crates {
        crate_vec.push(krate(c)?);
    }
    let mut tag_vec = Vec::new();
    for t in tags {
        tag_vec.push(tag(t)?);
    }
    SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source,
        stratum,
        status: ClaimStatus::Observed,
        commit_oid: oid()?,
        affected_crates: AffectedCrates::try_new(crate_vec).unwrap_or_default(),
        linked_tags: LinkedTags::try_new(tag_vec).unwrap_or_default(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: summary(text)?,
            target_layer,
            witness,
        }),
    })
    .map_err(|e| format!("{e:?}"))
}

fn make_pref(
    id: &str,
    stratum: WorkStratum,
    layer: PreventionLayer,
    topic: &str,
    crates: &[&str],
    tags: &[&str],
) -> Result<PreferenceRule, String> {
    let mut cv = Vec::new();
    for c in crates {
        cv.push(krate(c)?);
    }
    let mut tv = Vec::new();
    for t in tags {
        tv.push(tag(t)?);
    }
    Ok(PreferenceRule {
        rule_id: rule_id(id)?,
        title: summary(id)?,
        stratum,
        layer,
        status: PreferenceStatus::Active,
        topic: rule_id(topic)?,
        affected_crates: AffectedCrates::try_new(cv).unwrap_or_default(),
        linked_tags: LinkedTags::try_new(tv).unwrap_or_default(),
        supersedes_rule: None,
    })
}

fn seed_engine_prefs() -> Result<Vec<PreferenceRule>, String> {
    Ok(vec![
        make_pref(
            "pref:boundary-prose",
            WorkStratum::L2,
            PreventionLayer::Guidance,
            "boundary_invariant_violation",
            &["symbiote-kernel"],
            &["@BABL-13"],
        )?,
        make_pref("pref:alpha", WorkStratum::L4, PreventionLayer::TypeShape, "topic:t", &[], &[])?,
        make_pref("pref:beta", WorkStratum::L4, PreventionLayer::Guidance, "topic:t", &[], &[])?,
        make_pref(
            "pref:dt-strong",
            WorkStratum::L2,
            PreventionLayer::DeterministicTool,
            "topic:eval-compact",
            &[],
            &[],
        )?,
        make_pref(
            "pref:eval-weak",
            WorkStratum::L2,
            PreventionLayer::Evaluation,
            "topic:eval-compact",
            &[],
            &[],
        )?,
        make_pref(
            "pref:tag-only",
            WorkStratum::L1,
            PreventionLayer::TypeShape,
            "boundary_invariant_violation",
            &["symbiote-petri"],
            &["@BABL-13"],
        )?,
        make_pref(
            "pref:topic-only",
            WorkStratum::L1,
            PreventionLayer::TypeShape,
            "static_policy_violation",
            &["symbiote-petri"],
            &[],
        )?,
        make_pref(
            "pref:dt-strong-guidance",
            WorkStratum::L2,
            PreventionLayer::DeterministicTool,
            "topic:dt-g",
            &[],
            &[],
        )?,
        make_pref(
            "pref:guidance-weak",
            WorkStratum::L2,
            PreventionLayer::Guidance,
            "topic:dt-g",
            &[],
            &[],
        )?,
    ])
}

fn seed_engine_observations(log: &mut SignalLog) -> Result<(), String> {
    let obs_list = [
        (
            ev_id(1, 1)?,
            obs_event(
                SignalSource::DstSweep,
                WorkStratum::L1,
                &["symbiote-kernel"],
                &["@BABL-13"],
                "seed hit invariant issue",
                None,
                Some(ReproWitness::DstSeed {
                    seed: 42,
                    scenario: tag("@BABL-13")?,
                    artifact_digest: None,
                }),
            )?,
        ),
        (
            ev_id(1, 2)?,
            obs_event(
                SignalSource::SoftLimit,
                WorkStratum::L2,
                &["symbiote-runtime"],
                &["@BABL-13"],
                "soft limit crossing",
                Some(PreventionLayer::TypeShape),
                None,
            )?,
        ),
        (
            ev_id(1, 3)?,
            obs_event(
                SignalSource::DstCov,
                WorkStratum::L2,
                &["symbiote-babl"],
                &[],
                "coverage plateau 1",
                None,
                None,
            )?,
        ),
        (
            ev_id(1, 4)?,
            obs_event(
                SignalSource::DstMutants,
                WorkStratum::L2,
                &["symbiote-babl"],
                &[],
                "coverage plateau 2",
                None,
                Some(ReproWitness::SurvivingMutant {
                    mutant: MutantSpec::try_new(String::from("src/lib.rs:1:1"))
                        .map_err(|e| format!("{e:?}"))?,
                    target_crate: krate("symbiote-babl")?,
                    artifact_digest: None,
                }),
            )?,
        ),
        (
            ev_id(1, 5)?,
            obs_event(
                SignalSource::CrossReview,
                WorkStratum::L4,
                &[],
                &[],
                "foreign pack dissent",
                Some(PreventionLayer::Guidance),
                None,
            )?,
        ),
        (
            ev_id(1, 7)?,
            obs_event(
                SignalSource::StaticVerify,
                WorkStratum::L3,
                &["symbiote-kernel"],
                &["@BABL-15"],
                "clippy lint failed in twin 1",
                None,
                None,
            )?,
        ),
        (
            ev_id(1, 8)?,
            obs_event(
                SignalSource::CrossReview,
                WorkStratum::L2,
                &["symbiote-runtime"],
                &["@BABL-15"],
                "clippy lint failed in twin 2",
                Some(PreventionLayer::TypeShape),
                None,
            )?,
        ),
    ];
    for (id, ev) in obs_list {
        assert!(log.admit(id, ev).is_ok());
    }
    Ok(())
}

fn seed_engine_fixture() -> Result<(SignalLog, Vec<PreferenceRule>), String> {
    let mut log = SignalLog::with_defaults();
    seed_engine_observations(&mut log)?;
    let tension_ev = SignalEvent::try_new(SignalEventParams {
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
                rule_id("pref:alpha")?,
                rule_id("pref:beta")?,
                WorkStratum::L4,
                rationale("competing rules")?,
            )
            .map_err(|e| format!("{e:?}"))?,
        ),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(ev_id(1, 6)?, tension_ev).is_ok());
    let contested_prop = SignalEvent::try_new(SignalEventParams {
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
                rule_id("prop:contested")?,
                PreventionLayer::TypeShape,
                Some(PreventionLayer::Guidance),
                summary("contested proposal")?,
                rationale("rationale")?,
                None,
            )
            .map_err(|e| format!("{e:?}"))?,
        ),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(ev_id(1, 9)?, contested_prop).is_ok());
    let mut dummy_prefs = Vec::new();
    assert!(
        apply_human_ruling(
            &mut log,
            &mut dummy_prefs,
            RulingRequest {
                event_id: ev_id(1, 10)?,
                target_event: ev_id(1, 9)?,
                verdict: HumanVerdict::Contested,
                commit_oid: oid()?,
                rationale: rationale(&format!("needs\nmore\tevidence {}", "x".repeat(600)))?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        )
        .is_ok()
    );
    Ok((log, seed_engine_prefs()?))
}

#[test]
fn closed_sets_and_observation_classifier_cover_all_sources() -> Result<(), String> {
    for &c in FailureClass::members() {
        assert_eq!(FailureClass::parse(c.as_str()), Ok(c));
    }
    for &l in SignalLane::members() {
        assert_eq!(SignalLane::parse(l.as_str()), Ok(l));
    }
    for &k in OrthogonalChallengeKind::members() {
        assert_eq!(OrthogonalChallengeKind::parse(k.as_str()), Ok(k));
    }

    assert_eq!(
        classify_observation_failure_class(&obs_event(
            SignalSource::CrossReview,
            WorkStratum::L2,
            &[],
            &[],
            "added unsafe construct",
            None,
            None
        )?),
        FailureClass::InvalidStateRepresentation
    );
    assert_eq!(
        classify_observation_failure_class(&obs_event(
            SignalSource::SoftLimit,
            WorkStratum::L2,
            &[],
            &[],
            "capacity crossing",
            None,
            None
        )?),
        FailureClass::BoundaryInvariantViolation
    );
    assert_eq!(
        classify_observation_failure_class(&obs_event(
            SignalSource::StaticVerify,
            WorkStratum::L3,
            &[],
            &[],
            "clippy lint failed",
            None,
            None
        )?),
        FailureClass::StaticPolicyViolation
    );
    assert_eq!(
        classify_observation_failure_class(&obs_event(
            SignalSource::DstSweep,
            WorkStratum::L2,
            &[],
            &[],
            "seed failed",
            None,
            None
        )?),
        FailureClass::OracleOrCoverageGap
    );
    Ok(())
}

#[test]
fn classifier_handles_hints_proposals_and_tensions() -> Result<(), String> {
    for (hint, expected) in [
        (Some(PreventionLayer::TypeShape), FailureClass::InvalidStateRepresentation),
        (Some(PreventionLayer::BoundaryProof), FailureClass::BoundaryInvariantViolation),
        (Some(PreventionLayer::DeterministicTool), FailureClass::StaticPolicyViolation),
        (Some(PreventionLayer::Evaluation), FailureClass::OracleOrCoverageGap),
        (Some(PreventionLayer::Guidance), FailureClass::ProcessGuidanceGap),
        (None, FailureClass::ProcessGuidanceGap),
    ] {
        assert_eq!(
            classify_observation_failure_class(&obs_event(
                SignalSource::CleanRoomRebuildDrill,
                WorkStratum::L4,
                &[],
                &[],
                "neutral drill note",
                hint,
                None
            )?),
            expected
        );
    }
    let prop_ev = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::CleanRoomRebuildDrill,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Proposed,
        commit_oid: oid()?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Proposal(
            ProposalPayload::try_new(
                rule_id("p:1")?,
                PreventionLayer::TypeShape,
                None,
                summary("tighten domain")?,
                rationale("rationale")?,
                None,
            )
            .map_err(|e| format!("{e:?}"))?,
        ),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        classify_observation_failure_class(&prop_ev),
        FailureClass::InvalidStateRepresentation
    );

    let tension_ev = SignalEvent::try_new(SignalEventParams {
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
                rule_id("r:1")?,
                rule_id("r:2")?,
                WorkStratum::L4,
                rationale("ctx")?,
            )
            .map_err(|e| format!("{e:?}"))?,
        ),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(classify_observation_failure_class(&tension_ev), FailureClass::ProcessGuidanceGap);
    Ok(())
}

/// `T-BUG-REPORT-DROPS-CAUSES`: a cluster counts each signal, but names only
/// the first 64 as its causes, and nothing says that others are missing.
#[test]
fn a_cluster_of_more_than_64_signals_leaves_out_causes() -> Result<(), String> {
    let cluster_of = |signals: u64| -> Result<_, String> {
        let mut log = SignalLog::with_defaults();
        for seq in 1..=signals {
            let event = obs_event(
                SignalSource::StaticVerify,
                WorkStratum::L3,
                &["symbiote-babl"],
                &["@BABL-13"],
                "the same weakness again",
                Some(PreventionLayer::DeterministicTool),
                None,
            )?;
            assert!(log.admit(ev_id(1, seq)?, event).is_ok());
        }
        let report = analyze_signal_log(&log, &[]);
        assert_eq!(report.clusters.len(), 1);
        let cluster = &report.clusters[0];
        Ok((cluster.recurrence_count, cluster.causal_parents.as_slice().to_vec()))
    };

    let (count, causes) = cluster_of(64)?;
    assert_eq!((count, causes.len()), (64, 64));
    assert_eq!(causes.last(), Some(&ev_id(1, 64)?));

    let (count, causes) = cluster_of(65)?;
    assert_eq!((count, causes.len()), (65, 64));
    assert!(!causes.contains(&ev_id(1, 65)?));
    Ok(())
}

#[test]
fn clustering_ranking_and_retirement_ruling_flow() -> Result<(), String> {
    let (mut log, mut prefs) = seed_engine_fixture()?;
    let report = analyze_signal_log(&log, &prefs);
    assert_eq!(report.total_events, 10);
    assert_eq!(report.clusters.len(), 4);
    assert_eq!(report.orthogonal_challenges.len(), 7);

    let plan = plan_promotions(&log, &prefs);
    assert_eq!(plan.proposals.len(), 4);
    assert_eq!(plan.orthogonal_challenges.len(), 7);
    let boundary_prop = plan
        .proposals
        .iter()
        .find(|p| p.failure_class == FailureClass::BoundaryInvariantViolation)
        .ok_or_else(|| String::from("missing boundary proposal"))?;
    assert!(boundary_prop.paired_compaction.is_some());
    assert_eq!(boundary_prop.lane, SignalLane::AlignmentRanked);

    let prop_ev = boundary_prop.to_signal_event(oid()?).map_err(|e| format!("{e:?}"))?;
    let prop_id = ev_id(2, 1)?;
    assert!(log.admit(prop_id, prop_ev).is_ok());

    let before_score = boundary_prop.evidence.score;
    let outcome = apply_human_ruling(
        &mut log,
        &mut prefs,
        RulingRequest {
            event_id: ev_id(9, 1)?,
            target_event: prop_id,
            verdict: HumanVerdict::Accepted,
            commit_oid: oid()?,
            rationale: rationale("Verified replacement kills all mutants")?,
            trade_off: None,
            supersedes_rule: Some(rule_id("pref:boundary-prose")?),
            retirement_gate: Some(MutationExitCheck {
                replacement_layer: PreventionLayer::TypeShape,
                retired_layer: PreventionLayer::Guidance,
                mutants_tested: 5,
                mutants_killed: 5,
                witness: None,
            }),
        },
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(outcome.resulting_status, ClaimStatus::Accepted);
    assert_eq!(prefs[0].status, PreferenceStatus::Retired);
    assert_eq!(effective_claim_status(&log, prop_id), Some(ClaimStatus::Accepted));
    assert_eq!(effective_claim_status(&log, ev_id(99, 1)?), None);

    let after_plan = plan_promotions(&log, &prefs);
    let after_score = after_plan
        .proposals
        .iter()
        .find(|p| p.cluster_id == boundary_prop.cluster_id)
        .map_or(u32::MAX, |p| p.evidence.score);
    assert!(after_score < before_score);

    #[cfg(feature = "serde")]
    {
        let r_json = serde_json::to_string(&report).map_err(|e| format!("{e:?}"))?;
        let r_dec: PromotionReport = serde_json::from_str(&r_json).map_err(|e| format!("{e:?}"))?;
        assert_eq!(r_dec, report);

        let p_json = serde_json::to_string(&after_plan).map_err(|e| format!("{e:?}"))?;
        let p_dec: PromotionPlan = serde_json::from_str(&p_json).map_err(|e| format!("{e:?}"))?;
        assert_eq!(p_dec, after_plan);
    }
    Ok(())
}

#[test]
fn human_ruling_rejects_invalid_transitions_gates_and_duplicates() -> Result<(), String> {
    let (mut log, mut prefs) = seed_engine_fixture()?;
    let plan = plan_promotions(&log, &prefs);
    let prop_id = ev_id(2, 1)?;
    assert!(
        log.admit(
            prop_id,
            plan.proposals[0].to_signal_event(oid()?).map_err(|e| format!("{e:?}"))?
        )
        .is_ok()
    );

    assert_eq!(
        apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: ev_id(9, 1)?,
                target_event: ev_id(99, 99)?,
                verdict: HumanVerdict::Accepted,
                commit_oid: oid()?,
                rationale: rationale("missing")?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        ),
        Err(RulingError::UnknownTargetEvent { target: ev_id(99, 99)? })
    );
    assert_eq!(
        apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: ev_id(9, 1)?,
                target_event: ev_id(1, 1)?,
                verdict: HumanVerdict::Accepted,
                commit_oid: oid()?,
                rationale: rationale("cannot auto-accept observed")?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        ),
        Err(RulingError::InvalidClaimTransition {
            target: ev_id(1, 1)?,
            from: ClaimStatus::Observed,
            to: ClaimStatus::Accepted,
        })
    );
    assert_eq!(
        apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: ev_id(9, 1)?,
                target_event: prop_id,
                verdict: HumanVerdict::Accepted,
                commit_oid: oid()?,
                rationale: rationale("retire without mutants")?,
                trade_off: None,
                supersedes_rule: Some(rule_id("pref:boundary-prose")?),
                retirement_gate: Some(MutationExitCheck {
                    replacement_layer: PreventionLayer::TypeShape,
                    retired_layer: PreventionLayer::Guidance,
                    mutants_tested: 0,
                    mutants_killed: 0,
                    witness: None,
                }),
            },
        ),
        Err(RulingError::RetirementGateUnsatisfied {
            status: RetirementGateStatus::PendingMutationEvidence,
        })
    );
    Ok(())
}

#[test]
fn human_ruling_tradeoff_and_contestation_paths() -> Result<(), String> {
    let (mut log, mut prefs) = seed_engine_fixture()?;
    let e3 = ev_id(1, 3)?;
    let e5 = ev_id(1, 5)?;
    let e6 = ev_id(1, 6)?;

    prefs[1].status = PreferenceStatus::Contested;
    prefs[2].status = PreferenceStatus::Contested;
    let study = TradeOffCaseStudy::try_new(
        rule_id("pref:alpha")?,
        rule_id("pref:beta")?,
        WorkStratum::L4,
        rationale("alpha wins")?,
        rationale("context")?,
    )
    .map_err(|e| format!("{e:?}"))?;
    let t_outcome = apply_human_ruling(
        &mut log,
        &mut prefs,
        RulingRequest {
            event_id: ev_id(9, 2)?,
            target_event: e6,
            verdict: HumanVerdict::Modified,
            commit_oid: oid()?,
            rationale: rationale("resolve tension")?,
            trade_off: Some(study),
            supersedes_rule: Some(rule_id("pref:beta")?),
            retirement_gate: None,
        },
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(t_outcome.resulting_status, ClaimStatus::Accepted);
    assert_eq!(prefs[1].status, PreferenceStatus::Active);
    assert_eq!(prefs[2].status, PreferenceStatus::Superseded);

    assert!(
        apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: ev_id(9, 3)?,
                target_event: e3,
                verdict: HumanVerdict::Contested,
                commit_oid: oid()?,
                rationale: rationale("disputed plateau")?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        )
        .is_ok()
    );
    let rejected_outcome = apply_human_ruling(
        &mut log,
        &mut prefs,
        RulingRequest {
            event_id: ev_id(9, 4)?,
            target_event: e5,
            verdict: HumanVerdict::Rejected,
            commit_oid: oid()?,
            rationale: rationale("out of scope [retires=pref:alpha]")?,
            trade_off: None,
            supersedes_rule: Some(rule_id("pref:alpha")?),
            retirement_gate: Some(MutationExitCheck {
                replacement_layer: PreventionLayer::TypeShape,
                retired_layer: PreventionLayer::Guidance,
                mutants_tested: 0,
                mutants_killed: 0,
                witness: None,
            }),
        },
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(prefs[1].status, PreferenceStatus::Active);
    assert_eq!(rejected_outcome.transitioned_rules, []);
    assert!(matches!(
        rejected_outcome.event.body(),
        SignalBody::HumanRuling(payload)
            if payload.rule_transitions == Some(RuleTransitions::empty())
    ));
    let final_report = analyze_signal_log(&log, &prefs);
    assert!(
        final_report.orthogonal_challenges.iter().any(|c| c.event_id == ev_id(9, 3).unwrap_or(e3))
    );
    Ok(())
}

#[test]
fn human_ruling_re_supersede_and_admission_refusal_guards() -> Result<(), String> {
    let (mut log, mut prefs) = seed_engine_fixture()?;
    let e3 = ev_id(1, 3)?;
    prefs[2].status = PreferenceStatus::Superseded;
    assert!(
        apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: ev_id(9, 3)?,
                target_event: e3,
                verdict: HumanVerdict::Contested,
                commit_oid: oid()?,
                rationale: rationale("contested")?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        )
        .is_ok()
    );
    assert!(matches!(
        apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: ev_id(9, 5)?,
                target_event: e3,
                verdict: HumanVerdict::Accepted,
                commit_oid: oid()?,
                rationale: rationale("duplicate supersede")?,
                trade_off: None,
                supersedes_rule: Some(rule_id("pref:beta")?),
                retirement_gate: None,
            },
        ),
        Err(RulingError::InvalidPreferenceTransition { .. })
    ));
    let bad_study = TradeOffCaseStudy::try_new(
        rule_id("pref:alpha")?,
        rule_id("pref:beta")?,
        WorkStratum::L4,
        rationale("again")?,
        rationale("ctx")?,
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(matches!(
        apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: ev_id(9, 6)?,
                target_event: e3,
                verdict: HumanVerdict::Accepted,
                commit_oid: oid()?,
                rationale: rationale("bad tradeoff")?,
                trade_off: Some(bad_study),
                supersedes_rule: None,
                retirement_gate: None,
            },
        ),
        Err(RulingError::InvalidPreferenceTransition { .. })
    ));
    assert!(matches!(
        apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: ev_id(9, 3)?,
                target_event: e3,
                verdict: HumanVerdict::Accepted,
                commit_oid: oid()?,
                rationale: rationale("dup id")?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        ),
        Err(RulingError::AdmissionRefused { .. })
    ));
    Ok(())
}

mod effective_claim_status {
    use super::*;

    #[test]
    fn delegates_to_signal_log_projected_status() -> Result<(), String> {
        let (log, _) = seed_engine_fixture()?;
        assert_eq!(effective_claim_status(&log, ev_id(1, 1)?), Some(ClaimStatus::Observed));
        assert_eq!(effective_claim_status(&log, ev_id(1, 9)?), Some(ClaimStatus::Contested));
        assert_eq!(effective_claim_status(&log, ev_id(99, 1)?), None);
        Ok(())
    }
}

mod apply_human_ruling {
    use super::*;

    #[test]
    fn enforces_lifecycle_gates_preferences_and_admission_atomically() -> Result<(), String> {
        clustering_ranking_and_retirement_ruling_flow()?;
        human_ruling_rejects_invalid_transitions_gates_and_duplicates()?;
        human_ruling_tradeoff_and_contestation_paths()?;
        human_ruling_re_supersede_and_admission_refusal_guards()?;
        Ok(())
    }

    #[test]
    fn supersedes_accepted_proposal_with_retirement_gate_and_blocks_post_superseded()
    -> Result<(), String> {
        let (mut log, mut prefs) = seed_engine_fixture()?;
        let plan = plan_promotions(&log, &prefs);
        let prop_id = ev_id(2, 1)?;
        assert!(
            log.admit(
                prop_id,
                plan.proposals[0].to_signal_event(oid()?).map_err(|e| format!("{e:?}"))?
            )
            .is_ok()
        );
        assert!(
            apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: ev_id(9, 1)?,
                    target_event: prop_id,
                    verdict: HumanVerdict::Accepted,
                    commit_oid: oid()?,
                    rationale: rationale("accept first")?,
                    trade_off: None,
                    supersedes_rule: None,
                    retirement_gate: None,
                },
            )
            .is_ok()
        );

        // Unsatisfied retirement gate fails closed on HumanVerdict::Superseded.
        assert_eq!(
            apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: ev_id(9, 2)?,
                    target_event: prop_id,
                    verdict: HumanVerdict::Superseded,
                    commit_oid: oid()?,
                    rationale: rationale("supersede without mutants")?,
                    trade_off: None,
                    supersedes_rule: Some(rule_id("pref:boundary-prose")?),
                    retirement_gate: Some(MutationExitCheck {
                        replacement_layer: PreventionLayer::TypeShape,
                        retired_layer: PreventionLayer::Guidance,
                        mutants_tested: 2,
                        mutants_killed: 1,
                        witness: None,
                    }),
                },
            ),
            Err(RulingError::RetirementGateUnsatisfied {
                status: RetirementGateStatus::SurvivingMutantsRemain,
            })
        );

        // Satisfied retirement gate supersedes the accepted proposal and retires the rule
        // while keeping a 4096-byte rationale intact via typed `rule_transitions`.
        let long_text = "r".repeat(4096);
        let outcome = apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: ev_id(9, 2)?,
                target_event: prop_id,
                verdict: HumanVerdict::Superseded,
                commit_oid: oid()?,
                rationale: rationale(&long_text)?,
                trade_off: None,
                supersedes_rule: Some(rule_id("pref:boundary-prose")?),
                retirement_gate: Some(MutationExitCheck {
                    replacement_layer: PreventionLayer::TypeShape,
                    retired_layer: PreventionLayer::Guidance,
                    mutants_tested: 2,
                    mutants_killed: 2,
                    witness: None,
                }),
            },
        )
        .map_err(|e| format!("{e:?}"))?;
        assert_eq!(outcome.prior_status, ClaimStatus::Accepted);
        assert_eq!(outcome.resulting_status, ClaimStatus::Superseded);
        assert_eq!(effective_claim_status(&log, prop_id), Some(ClaimStatus::Superseded));
        assert_eq!(prefs[0].status, PreferenceStatus::Retired);
        let expected_transitions = RuleTransitions::try_new(vec![RuleTransition {
            rule_id: rule_id("pref:boundary-prose")?,
            target: RuleTransitionKind::Retired,
        }])
        .map_err(|e| format!("{e:?}"))?;
        assert!(matches!(
            outcome.event.body(),
            SignalBody::HumanRuling(payload)
                if payload.rationale.as_str() == long_text
                    && payload.rule_transitions.as_ref() == Some(&expected_transitions)
        ));
        assert_post_superseded_blocked(&mut log, &mut prefs, prop_id)
    }

    #[test]
    fn refuses_contradictory_rulings_targeting_trade_off_winner_for_active_and_contested_rules()
    -> Result<(), String> {
        let (mut log, mut prefs) = seed_engine_fixture()?;
        let e6 = ev_id(1, 6)?;
        let alpha = rule_id("pref:alpha")?;
        let beta = rule_id("pref:beta")?;
        let study = TradeOffCaseStudy::try_new(
            alpha.clone(),
            beta,
            WorkStratum::L4,
            rationale("alpha wins")?,
            rationale("context")?,
        )
        .map_err(|e| format!("{e:?}"))?;
        let satisfied_gate = MutationExitCheck {
            replacement_layer: PreventionLayer::TypeShape,
            retired_layer: PreventionLayer::Guidance,
            mutants_tested: 2,
            mutants_killed: 2,
            witness: None,
        };

        for winner_status in [PreferenceStatus::Contested, PreferenceStatus::Active] {
            prefs[1].status = winner_status;
            prefs[2].status = PreferenceStatus::Contested;
            let log_before = log.clone();
            let prefs_before = prefs.clone();

            for verdict in
                [HumanVerdict::Accepted, HumanVerdict::Modified, HumanVerdict::Superseded]
            {
                for (gate, expected_target) in [
                    (None, RuleTransitionKind::Superseded),
                    (Some(satisfied_gate.clone()), RuleTransitionKind::Retired),
                ] {
                    assert_eq!(
                        apply_human_ruling(
                            &mut log,
                            &mut prefs,
                            RulingRequest {
                                event_id: ev_id(9, 20)?,
                                target_event: e6,
                                verdict,
                                commit_oid: oid()?,
                                rationale: rationale("contradictory winner transition")?,
                                trade_off: Some(study.clone()),
                                supersedes_rule: Some(alpha.clone()),
                                retirement_gate: gate,
                            },
                        ),
                        Err(RulingError::ContradictoryRuleTransition {
                            rule_id: alpha.clone(),
                            target: expected_target,
                        })
                    );
                    assert_eq!(log.accepted(), log_before.accepted());
                    assert_eq!(prefs, prefs_before);
                }
            }
        }

        // Non-agreeing verdicts ignore `supersedes_rule` and `trade_off`, keeping the trade-off
        // in the log as a note while emitting empty `rule_transitions`.
        prefs[1].status = PreferenceStatus::Contested;
        prefs[2].status = PreferenceStatus::Contested;
        let non_agree_before = prefs.clone();
        let rejected = apply_human_ruling(
            &mut log,
            &mut prefs,
            RulingRequest {
                event_id: ev_id(9, 21)?,
                target_event: e6,
                verdict: HumanVerdict::Rejected,
                commit_oid: oid()?,
                rationale: rationale("rejected with trade-off note and ignored supersedes_rule")?,
                trade_off: Some(study.clone()),
                supersedes_rule: Some(alpha),
                retirement_gate: None,
            },
        )
        .map_err(|e| format!("{e:?}"))?;
        assert_eq!(rejected.transitioned_rules, []);
        assert_eq!(prefs, non_agree_before);
        assert!(matches!(
            rejected.event.body(),
            SignalBody::HumanRuling(payload)
                if payload.trade_off.as_ref() == Some(&study)
                    && payload.rule_transitions == Some(RuleTransitions::empty())
        ));
        Ok(())
    }

    #[test]
    fn non_agreeing_rulings_keep_trade_off_as_log_note_without_changing_preferences()
    -> Result<(), String> {
        let (mut log, mut prefs) = seed_engine_fixture()?;
        let alpha = rule_id("pref:alpha")?;
        let beta = rule_id("pref:beta")?;
        let study = TradeOffCaseStudy::try_new(
            alpha.clone(),
            beta,
            WorkStratum::L4,
            rationale("alpha wins")?,
            rationale("note context")?,
        )
        .map_err(|e| format!("{e:?}"))?;
        prefs[1].status = PreferenceStatus::Contested;
        prefs[2].status = PreferenceStatus::Contested;
        let before = prefs.clone();

        for (seq, target_ev, verdict) in [
            (21u64, ev_id(1, 6)?, HumanVerdict::Rejected),
            (22u64, ev_id(1, 1)?, HumanVerdict::Deferred),
            (23u64, ev_id(1, 2)?, HumanVerdict::Contested),
        ] {
            let outcome = apply_human_ruling(
                &mut log,
                &mut prefs,
                RulingRequest {
                    event_id: ev_id(9, seq)?,
                    target_event: target_ev,
                    verdict,
                    commit_oid: oid()?,
                    rationale: rationale("non-agreeing ruling retains trade-off as a note")?,
                    trade_off: Some(study.clone()),
                    supersedes_rule: Some(alpha.clone()),
                    retirement_gate: None,
                },
            )
            .map_err(|e| format!("{e:?}"))?;
            assert_eq!(outcome.transitioned_rules, []);
            assert_eq!(prefs, before);
            assert!(matches!(
                outcome.event.body(),
                SignalBody::HumanRuling(payload)
                    if payload.trade_off.as_ref() == Some(&study)
                        && payload.rule_transitions == Some(RuleTransitions::empty())
            ));
        }
        assert_eq!(log.trade_off_case_studies().count(), 3);
        Ok(())
    }

    fn assert_post_superseded_blocked(
        log: &mut SignalLog,
        prefs: &mut [PreferenceRule],
        prop_id: EventId,
    ) -> Result<(), String> {
        assert_eq!(
            apply_human_ruling(
                log,
                prefs,
                RulingRequest {
                    event_id: ev_id(9, 3)?,
                    target_event: prop_id,
                    verdict: HumanVerdict::Contested,
                    commit_oid: oid()?,
                    rationale: rationale("cannot reopen superseded")?,
                    trade_off: None,
                    supersedes_rule: None,
                    retirement_gate: None,
                },
            ),
            Err(RulingError::InvalidClaimTransition {
                target: prop_id,
                from: ClaimStatus::Superseded,
                to: ClaimStatus::Contested,
            })
        );
        Ok(())
    }
}

/// What a ruling does at once must be what a replay of the log gives later.
mod preference_changes {
    use symbiote_babl::resolve_preference_states;

    use super::*;

    const WEAK: &str = "pref:weak";
    const STRONG: &str = "pref:strong";

    fn rules() -> Result<Vec<PreferenceRule>, String> {
        let rule = |id, layer| make_pref(id, WorkStratum::L2, layer, "topic:t", &[], &[]);
        Ok(vec![rule(STRONG, PreventionLayer::TypeShape)?, rule(WEAK, PreventionLayer::Guidance)?])
    }

    fn observe(log: &mut SignalLog, seq: u64, witness: Option<ReproWitness>) -> Result<(), String> {
        let event = obs_event(
            SignalSource::DstMutants,
            WorkStratum::L2,
            &["symbiote-babl"],
            &[],
            "seen",
            None,
            witness,
        )?;
        log.admit(ev_id(1, seq)?, event).map(drop).map_err(|e| format!("{e:?}"))
    }

    /// The states of the weak rule: at once after the ruling, and after a replay of the log.
    fn rule_on_weak(
        verdict: HumanVerdict,
        text: &str,
        supersedes: bool,
    ) -> Result<[PreferenceStatus; 2], String> {
        let mut log = SignalLog::with_defaults();
        observe(&mut log, 1, None)?;
        // An observation must be proposed before it can be accepted.
        let request = |seq, verdict, text| -> Result<RulingRequest, String> {
            Ok(RulingRequest {
                event_id: ev_id(9, seq)?,
                target_event: ev_id(1, 1)?,
                verdict,
                commit_oid: oid()?,
                rationale: rationale(text)?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            })
        };
        let mut live = rules()?;
        apply_human_ruling(&mut log, &mut live, request(1, HumanVerdict::Deferred, "later")?)
            .map(drop)
            .map_err(|e| format!("{e:?}"))?;
        let mut ruling = request(2, verdict, text)?;
        if supersedes {
            ruling.supersedes_rule = Some(rule_id(WEAK)?);
        }
        apply_human_ruling(&mut log, &mut live, ruling).map(drop).map_err(|e| format!("{e:?}"))?;
        Ok([live[1].status, resolve_preference_states(&rules()?, &log)[1].status])
    }

    #[test]
    fn an_accepted_ruling_supersedes_a_rule_now_and_after_a_replay() {
        let superseded = Ok([PreferenceStatus::Superseded; 2]);
        assert_eq!(rule_on_weak(HumanVerdict::Accepted, "short", true), superseded);
    }

    #[test]
    fn a_ruling_with_a_long_rationale_keeps_its_rule_change() {
        let states = rule_on_weak(HumanVerdict::Accepted, &"x".repeat(4096), true);
        assert!(states.is_ok(), "the ruling must be recorded: {states:?}");
        assert_eq!(
            states,
            Ok([PreferenceStatus::Superseded; 2]),
            "a rule change must survive a replay"
        );
    }

    #[test]
    fn a_rationale_that_quotes_a_marker_changes_no_rule() {
        let text = "This does not undo [retires=pref:weak].";
        let states = rule_on_weak(HumanVerdict::Accepted, text, false);
        assert!(states.is_ok(), "the ruling must be recorded: {states:?}");
        assert_eq!(
            states,
            Ok([PreferenceStatus::Active; 2]),
            "the text of a rationale changes no rule"
        );
    }

    #[test]
    fn a_ruling_that_supersedes_its_winner_is_refused_or_replays_the_same() {
        let states = rule_on_tension(1, HumanVerdict::Accepted, Some(WEAK));
        assert_eq!(states, Ok(None), "a ruling that supersedes its winner must be refused");
    }

    #[test]
    fn a_ruling_that_supersedes_or_retires_an_active_winner_is_refused_without_mutation()
    -> Result<(), String> {
        let mut log = SignalLog::with_defaults();
        observe(&mut log, 1, None)?;
        let mut live = rules()?;
        apply_human_ruling(
            &mut log,
            &mut live,
            RulingRequest {
                event_id: ev_id(9, 1)?,
                target_event: ev_id(1, 1)?,
                verdict: HumanVerdict::Deferred,
                commit_oid: oid()?,
                rationale: rationale("propose")?,
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
            },
        )
        .map_err(|e| format!("{e:?}"))?;
        let study = TradeOffCaseStudy::try_new(
            rule_id(STRONG)?,
            rule_id(WEAK)?,
            WorkStratum::L2,
            rationale("strong prevails")?,
            rationale("ctx")?,
        )
        .map_err(|e| format!("{e:?}"))?;
        let before_log = log.clone();
        let before_live = live.clone();
        assert_eq!(
            apply_human_ruling(
                &mut log,
                &mut live,
                RulingRequest {
                    event_id: ev_id(9, 2)?,
                    target_event: ev_id(1, 1)?,
                    verdict: HumanVerdict::Accepted,
                    commit_oid: oid()?,
                    rationale: rationale("retire active winner")?,
                    trade_off: Some(study),
                    supersedes_rule: Some(rule_id(STRONG)?),
                    retirement_gate: Some(MutationExitCheck {
                        replacement_layer: PreventionLayer::TypeShape,
                        retired_layer: PreventionLayer::Guidance,
                        mutants_tested: 1,
                        mutants_killed: 1,
                        witness: None,
                    }),
                },
            ),
            Err(RulingError::ContradictoryRuleTransition {
                rule_id: rule_id(STRONG)?,
                target: RuleTransitionKind::Retired,
            })
        );
        assert_eq!(log.accepted(), before_log.accepted());
        assert_eq!(live, before_live);
        assert_eq!(resolve_preference_states(&rules()?, &log), live);
        Ok(())
    }

    #[test]
    fn a_trade_off_of_a_ruling_that_does_not_agree_changes_no_rule() {
        for verdict in [HumanVerdict::Rejected, HumanVerdict::Deferred, HumanVerdict::Contested] {
            let states = rule_on_tension(2, verdict, None);
            assert!(matches!(states, Ok(Some(_))), "the ruling must be recorded: {states:?}");
            assert_eq!(
                states,
                Ok(Some([[PreferenceStatus::Contested; 2]; 2])),
                "a trade-off changes no rule unless the ruling agrees"
            );
        }
    }

    #[test]
    fn a_trade_off_on_a_non_agreeing_ruling_stays_in_the_log_as_a_note_even_for_terminal_rules()
    -> Result<(), String> {
        let mut log = SignalLog::with_defaults();
        observe(&mut log, 1, None)?;
        observe(&mut log, 2, None)?;
        observe(&mut log, 3, None)?;
        let study = TradeOffCaseStudy::try_new(
            rule_id(STRONG)?,
            rule_id(WEAK)?,
            WorkStratum::L2,
            rationale("strong wins")?,
            rationale("note context")?,
        )
        .map_err(|e| format!("{e:?}"))?;
        let mut live = rules()?;
        live[0].status = PreferenceStatus::Contested;
        live[1].status = PreferenceStatus::Retired;
        let initial = live.clone();

        for (seq, verdict) in [
            (1u64, HumanVerdict::Rejected),
            (2u64, HumanVerdict::Deferred),
            (3u64, HumanVerdict::Contested),
        ] {
            let outcome = apply_human_ruling(
                &mut log,
                &mut live,
                RulingRequest {
                    event_id: ev_id(9, seq)?,
                    target_event: ev_id(1, seq)?,
                    verdict,
                    commit_oid: oid()?,
                    rationale: rationale("kept as note only")?,
                    trade_off: Some(study.clone()),
                    supersedes_rule: None,
                    retirement_gate: None,
                },
            )
            .map_err(|e| format!("{e:?}"))?;
            assert_eq!(outcome.transitioned_rules, []);
            assert_eq!(live, initial);
            assert_eq!(resolve_preference_states(&initial, &log), initial);
        }
        assert_eq!(log.trade_off_case_studies().count(), 3);
        Ok(())
    }

    /// The states of two contested rules after a ruling with a trade-off that the weak one wins: at
    /// once, and after a replay. `None` if the ruling is refused. Event 1 is the tension between
    /// the rules, and event 2 is an observation.
    fn rule_on_tension(
        target: u64,
        verdict: HumanVerdict,
        supersedes: Option<&str>,
    ) -> Result<Option<[[PreferenceStatus; 2]; 2]>, String> {
        let mut log = SignalLog::with_defaults();
        let tension = PreferenceTension::try_new(
            rule_id(STRONG)?,
            rule_id(WEAK)?,
            WorkStratum::L2,
            rationale("both can't hold")?,
        );
        let event = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::CrossReview,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Contested,
            commit_oid: oid()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::PreferenceTension(tension.map_err(|e| format!("{e:?}"))?),
        });
        let event = event.map_err(|e| format!("{e:?}"))?;
        log.admit(ev_id(1, 1)?, event).map(drop).map_err(|e| format!("{e:?}"))?;
        observe(&mut log, 2, None)?;
        let study = TradeOffCaseStudy::try_new(
            rule_id(WEAK)?,
            rule_id(STRONG)?,
            WorkStratum::L2,
            rationale("why")?,
            rationale("context")?,
        );
        let request = RulingRequest {
            event_id: ev_id(9, 1)?,
            target_event: ev_id(1, target)?,
            verdict,
            commit_oid: oid()?,
            rationale: rationale("weak wins")?,
            trade_off: Some(study.map_err(|e| format!("{e:?}"))?),
            supersedes_rule: supersedes.map(rule_id).transpose()?,
            retirement_gate: None,
        };
        let mut live = resolve_preference_states(&rules()?, &log);
        let is_recorded = apply_human_ruling(&mut log, &mut live, request).is_ok();
        let replayed = resolve_preference_states(&rules()?, &log);
        let states = |rules: &[PreferenceRule]| [rules[0].status, rules[1].status];
        Ok(is_recorded.then_some([states(&live), states(&replayed)]))
    }

    /// The gate for the weak rule when a mutant survived and a backtest was clean.
    fn gate(mutant_seq: u64, backtest_seq: u64) -> Result<RetirementGateStatus, String> {
        let mut log = SignalLog::with_defaults();
        for seq in 1..=2 {
            if seq == mutant_seq {
                let mutant = MutantSpec::try_new(String::from("replace + with -"));
                let mutant = mutant.map_err(|e| format!("{e:?}"))?;
                let target_crate = krate("symbiote-babl")?;
                let artifact_digest = None;
                let witness =
                    ReproWitness::SurvivingMutant { mutant, target_crate, artifact_digest };
                observe(&mut log, seq, Some(witness))?;
            }
            if seq == backtest_seq {
                let payload = ProposalPayload::try_new(
                    rule_id(STRONG)?,
                    PreventionLayer::TypeShape,
                    None,
                    summary("strong")?,
                    rationale("strong")?,
                    Some(ReproWitness::HistoricalBacktest {
                        fix_commit: oid()?,
                        pre_fix_caught: true,
                        post_fix_false_positives: 0,
                        detector_rule: rule_id(STRONG)?,
                    }),
                );
                let event = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::CrossReview,
                    stratum: WorkStratum::L2,
                    status: ClaimStatus::Proposed,
                    commit_oid: oid()?,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: SignalBody::Proposal(payload.map_err(|e| format!("{e:?}"))?),
                });
                let event = event.map_err(|e| format!("{e:?}"))?;
                log.admit(ev_id(1, seq)?, event).map(drop).map_err(|e| format!("{e:?}"))?;
            }
        }
        let report = analyze_signal_log(&log, &rules()?);
        let proposal = report.compaction_proposals.first().ok_or("no compaction proposal")?;
        Ok(proposal.gate_status)
    }

    #[test]
    fn a_mutant_that_survives_after_a_clean_backtest_blocks_retirement() {
        assert_eq!(gate(0, 1), Ok(RetirementGateStatus::Satisfied));
        assert_eq!(gate(2, 1), Ok(RetirementGateStatus::SurvivingMutantsRemain));
    }

    #[test]
    fn a_mutant_that_survived_before_a_clean_backtest_blocks_retirement() {
        let status = gate(1, 2);
        assert!(status.is_ok(), "there must be a proposal: {status:?}");
        assert_eq!(
            status,
            Ok(RetirementGateStatus::SurvivingMutantsRemain),
            "a surviving mutant blocks retirement in any order"
        );
    }
}

mod plan_promotions {
    use super::*;

    #[test]
    fn ranks_cluster_proposals_with_preferences_and_deterministic_ordering() -> Result<(), String> {
        let (log, prefs) = seed_engine_fixture()?;
        let plan = plan_promotions(&log, &prefs);
        assert_ne!(plan.proposals.len(), 0);
        for pair in plan.proposals.windows(2) {
            assert!(
                pair[0].evidence.score >= pair[1].evidence.score,
                "proposals must be ordered descending by score"
            );
        }
        assert!(
            plan.proposals.iter().any(|p| p
                .proposal
                .rule_id()
                .as_str()
                .starts_with("promote:cluster:"))
        );
        Ok(())
    }

    struct BtObs<'a> {
        source: SignalSource,
        stratum: WorkStratum,
        crates: &'a [&'a str],
        tags: &'a [&'a str],
        summary: &'a str,
        target_layer: Option<PreventionLayer>,
        rule: &'a str,
        caught: bool,
        fp: u32,
    }

    fn admit_bt(log: &mut SignalLog, seq: u64, spec: &BtObs<'_>) -> Result<EventId, String> {
        let ev = obs_event(
            spec.source,
            spec.stratum,
            spec.crates,
            spec.tags,
            spec.summary,
            spec.target_layer,
            Some(ReproWitness::HistoricalBacktest {
                fix_commit: oid()?,
                pre_fix_caught: spec.caught,
                post_fix_false_positives: spec.fp,
                detector_rule: rule_id(spec.rule)?,
            }),
        )?;
        let id = ev_id(15, seq)?;
        assert!(log.admit(id, ev).is_ok());
        Ok(id)
    }

    #[test]
    fn emits_separate_proposals_per_clean_detector_rule_beside_cluster_proposals()
    -> Result<(), String> {
        let mut log = SignalLog::with_defaults();
        let r_a = "backtest:ast_grep_rule:x-unwrap-1111111111111111";
        let r_b = "backtest:ast_grep_rule:x-expect-2222222222222222";
        let dt = Some(PreventionLayer::DeterministicTool);

        let id1 = admit_bt(
            &mut log,
            1,
            &BtObs {
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L1,
                crates: &["symbiote-babl"],
                tags: &["@BABL-22"],
                summary: "ToolCandidateBacktested: kind=ast_grep_rule verdict=clean_catch candidate_digest=1111111111111111",
                target_layer: dt,
                rule: r_a,
                caught: true,
                fp: 0,
            },
        )?;
        let id2 = admit_bt(
            &mut log,
            2,
            &BtObs {
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L3,
                crates: &["symbiote-kernel"],
                tags: &["@BABL-21"],
                summary: "ToolCandidateBacktested: kind=ast_grep_rule verdict=clean_catch candidate_digest=1111111111111111",
                target_layer: dt,
                rule: r_a,
                caught: true,
                fp: 0,
            },
        )?;
        let _ = admit_bt(
            &mut log,
            3,
            &BtObs {
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L2,
                crates: &["symbiote-babl"],
                tags: &["@BABL-22"],
                summary: "plain backtest without tokens",
                target_layer: None,
                rule: r_b,
                caught: true,
                fp: 0,
            },
        )?;

        let plan = plan_promotions(&log, &[]);
        let prop_a = plan
            .proposals
            .iter()
            .find(|p| p.proposal.rule_id().as_str() == r_a)
            .ok_or_else(|| String::from("missing proposal for r_a"))?;
        assert!(prop_a.proposal.summary().as_str().contains("kind=ast_grep_rule"));
        assert!(prop_a.proposal.summary().as_str().contains("candidate_digest=1111111111111111"));
        assert_eq!(prop_a.evidence.recurrence_count, 2);
        assert_eq!(prop_a.stratum, WorkStratum::L3);
        assert!(prop_a.evidence.has_clean_backtest);
        assert!(prop_a.evidence.causal_parents.contains(&id1));
        assert!(prop_a.evidence.causal_parents.contains(&id2));

        let prop_b = plan
            .proposals
            .iter()
            .find(|p| p.proposal.rule_id().as_str() == r_b)
            .ok_or_else(|| String::from("missing proposal for r_b"))?;
        assert!(!prop_b.proposal.summary().as_str().contains("kind="));
        assert!(!prop_b.proposal.summary().as_str().contains("candidate_digest="));
        assert_eq!(prop_b.proposal.supersedes_layer(), None);
        assert!(
            plan.proposals.iter().any(|p| p.proposal.rule_id().as_str().starts_with("promote:"))
        );
        Ok(())
    }

    #[test]
    fn suppresses_missed_false_positive_regressed_and_rejected_backtest_observations()
    -> Result<(), String> {
        let mut log = SignalLog::with_defaults();
        let dt = Some(PreventionLayer::DeterministicTool);
        let r_miss = "backtest:ast_grep_rule:missed-3333333333333333";
        let r_fp = "backtest:ast_grep_rule:fp-4444444444444444";
        let r_regressed = "backtest:ast_grep_rule:regressed-5555555555555555";
        let r_rej_obs = "backtest:ast_grep_rule:rej-obs-6666666666666666";

        for (seq, rule, caught, fp) in [
            (1, r_miss, false, 0),
            (2, r_fp, true, 2),
            (3, r_regressed, true, 0),
            (4, r_regressed, true, 1),
        ] {
            let _ = admit_bt(
                &mut log,
                seq,
                &BtObs {
                    source: SignalSource::StaticVerify,
                    stratum: WorkStratum::L2,
                    crates: &[],
                    tags: &["@BABL-22"],
                    summary: "ToolCandidateBacktested: kind=ast_grep_rule candidate_digest=3333333333333333",
                    target_layer: dt,
                    rule,
                    caught,
                    fp,
                },
            )?;
        }
        let rej_id = admit_bt(
            &mut log,
            5,
            &BtObs {
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                crates: &[],
                tags: &["@BABL-22"],
                summary: "ToolCandidateBacktested: kind=ast_grep_rule candidate_digest=6666666666666666",
                target_layer: dt,
                rule: r_rej_obs,
                caught: true,
                fp: 0,
            },
        )?;
        let mut no_prefs = Vec::new();
        assert!(
            apply_human_ruling(
                &mut log,
                &mut no_prefs,
                RulingRequest {
                    event_id: ev_id(14, 1)?,
                    target_event: rej_id,
                    verdict: HumanVerdict::Rejected,
                    commit_oid: oid()?,
                    rationale: rationale("bad observation")?,
                    trade_off: None,
                    supersedes_rule: None,
                    retirement_gate: None,
                },
            )
            .is_ok()
        );

        let plan = plan_promotions(&log, &[]);
        for suppressed in [r_miss, r_fp, r_regressed, r_rej_obs] {
            assert!(
                !plan.proposals.iter().any(|p| p.proposal.rule_id().as_str() == suppressed),
                "unexpected proposal for `{suppressed}`"
            );
        }
        Ok(())
    }

    fn rule_on(
        log: &mut SignalLog,
        seq: u64,
        target_event: EventId,
        verdict: HumanVerdict,
        why: &str,
    ) -> Result<(), String> {
        let mut prefs = Vec::new();
        assert!(
            apply_human_ruling(
                log,
                &mut prefs,
                RulingRequest {
                    event_id: ev_id(14, seq)?,
                    target_event,
                    verdict,
                    commit_oid: oid()?,
                    rationale: rationale(why)?,
                    trade_off: None,
                    supersedes_rule: None,
                    retirement_gate: None,
                },
            )
            .is_ok()
        );
        Ok(())
    }

    #[test]
    fn suppresses_active_or_decided_proposals_and_reproposes_after_new_clean_backtest()
    -> Result<(), String> {
        let mut log = SignalLog::with_defaults();
        let rule_a = "team:ban-unwrap";
        let has_rule = |l: &SignalLog| {
            plan_promotions(l, &[])
                .proposals
                .iter()
                .any(|p| p.proposal.rule_id().as_str() == rule_a)
        };

        let _ = admit_bt(
            &mut log,
            1,
            &BtObs {
                source: SignalSource::CrossReview,
                stratum: WorkStratum::L2,
                crates: &[],
                tags: &[],
                summary: "ToolCandidateBacktested: kind=clippy_config candidate_digest=aaaaaaaaaaaaaaaa",
                target_layer: Some(PreventionLayer::TypeShape),
                rule: rule_a,
                caught: true,
                fp: 0,
            },
        )?;
        let plan1 = plan_promotions(&log, &[]);
        let p_a = plan1
            .proposals
            .iter()
            .find(|p| p.proposal.rule_id().as_str() == rule_a)
            .ok_or_else(|| String::from("missing initial proposal for rule_a"))?;
        assert_eq!(p_a.proposal.supersedes_layer(), Some(PreventionLayer::Guidance));

        let prop1_id = ev_id(13, 1)?;
        assert!(
            log.admit(prop1_id, p_a.to_signal_event(oid()?).map_err(|e| format!("{e:?}"))?).is_ok()
        );
        assert!(!has_rule(&log));

        rule_on(&mut log, 1, prop1_id, HumanVerdict::Rejected, "needs narrower rule")?;
        assert!(!has_rule(&log));

        let _ = admit_bt(
            &mut log,
            2,
            &BtObs {
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                crates: &[],
                tags: &[],
                summary: "ToolCandidateBacktested: kind=clippy_config candidate_digest=bbbbbbbbbbbbbbbb",
                target_layer: Some(PreventionLayer::DeterministicTool),
                rule: rule_a,
                caught: true,
                fp: 0,
            },
        )?;
        let plan4 = plan_promotions(&log, &[]);
        let p_a2 = plan4
            .proposals
            .iter()
            .find(|p| p.proposal.rule_id().as_str() == rule_a)
            .ok_or_else(|| String::from("missing re-proposal for rule_a"))?;
        assert!(p_a2.proposal.summary().as_str().contains("candidate_digest=bbbbbbbbbbbbbbbb"));

        let prop2_id = ev_id(13, 2)?;
        assert!(
            log.admit(prop2_id, p_a2.to_signal_event(oid()?).map_err(|e| format!("{e:?}"))?)
                .is_ok()
        );
        rule_on(&mut log, 2, prop2_id, HumanVerdict::Accepted, "accepted")?;
        let _ = admit_bt(
            &mut log,
            3,
            &BtObs {
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                crates: &[],
                tags: &[],
                summary: "ToolCandidateBacktested: kind=clippy_config candidate_digest=bbbbbbbbbbbbbbbb",
                target_layer: Some(PreventionLayer::DeterministicTool),
                rule: rule_a,
                caught: true,
                fp: 0,
            },
        )?;
        assert!(!has_rule(&log));
        Ok(())
    }

    #[test]
    fn deduplicates_backtest_rule_colliding_with_cluster_proposal_rule_id() -> Result<(), String> {
        let mut collision_log = SignalLog::with_defaults();
        let rule_b = "promote:cluster:static_policy_violation:workspace";
        let _ = admit_bt(
            &mut collision_log,
            1,
            &BtObs {
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                crates: &[],
                tags: &[],
                summary: "ToolCandidateBacktested: kind=ast_grep_rule candidate_digest=cccccccccccccccc",
                target_layer: Some(PreventionLayer::DeterministicTool),
                rule: rule_b,
                caught: true,
                fp: 0,
            },
        )?;
        let collision_plan = plan_promotions(&collision_log, &[]);
        let matching: Vec<_> = collision_plan
            .proposals
            .iter()
            .filter(|p| p.proposal.rule_id().as_str() == rule_b)
            .collect();
        assert_eq!(matching.len(), 1);
        assert!(
            matching[0].proposal.summary().as_str().contains("candidate_digest=cccccccccccccccc")
        );
        Ok(())
    }
}
