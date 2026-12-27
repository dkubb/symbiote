//! Integration scenarios binding `spec/features/babl.feature` `@BABL-*` tags.

use symbiote_babl::{
    AffectedCrates, AutofixToolKind, BacktestEventParams, BacktestVerdict, BurndownGateStatus,
    BurndownMode, CandidateDetectorKind, CausalParents, ClaimStatus, CrateName, DraftBranchSafety,
    FailureClass, FootprintBytes, FootprintLines, FootprintRuntimeMs, FormatVersion, GitOid,
    GitOidError, HumanRulingPayload, HumanVerdict, LinkedTags, MaintenanceFootprint, MutantSpec,
    MutationExitCheck, ObservationPayload, OrthogonalChallengeKind, PreferenceAlignmentKind,
    PreferenceRule, PreferenceStatus, PreferenceTension, PreferenceTensionError, PreventionLayer,
    ProposalPayload, ProposalPayloadError, RationaleText, ReproWitness, RequirementTag,
    RequirementTagError, RetirementGateStatus, RuleId, RuleTransition, RuleTransitionKind,
    RuleTransitions, RulingError, RulingRequest, SignalAdmissionError, SignalBody, SignalBodyKind,
    SignalEvent, SignalEventError, SignalEventParams, SignalLane, SignalLog, SignalSource,
    SignalSummary, TradeOffCaseStudy, TradeOffCaseStudyError, UnsupportedFormatVersion,
    WorkStratum, analyze_signal_log, apply_human_ruling, build_backtest_signal_event,
    check_backtest_verdict, check_burndown_gate, check_claim_transition,
    check_clean_backtest_catch, check_cross_preference_alignment, check_human_verdict_status,
    check_layer_supersedes, check_source_allows_status, classify_draft_branch_name,
    evaluate_burndown_gate, format_backtest_summary_text, plan_promotions,
    resolve_preference_states,
};
use symbiote_event_log::{CausalDepth, EventId, Refusal};
use symbiote_kernel::ArtifactDigest;

fn make_event(
    oid: GitOid,
    source: SignalSource,
    stratum: WorkStratum,
    status: ClaimStatus,
    parents: CausalParents,
    body: SignalBody,
) -> Result<SignalEvent, SignalEventError> {
    SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source,
        stratum,
        status,
        commit_oid: oid,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: parents,
        body,
    })
}

fn ev_id(producer: u16, seq: u64) -> Result<EventId, String> {
    EventId::try_new(producer, seq).map_err(|e| format!("{e:?}"))
}

/// @BABL-01
#[test]
fn babl_01_closed_sets_and_domain_wrappers_enforce_bounds_and_wire_values() {
    assert_eq!(FormatVersion::decode_wire(1), Ok(FormatVersion::CURRENT));
    assert_eq!(FormatVersion::decode_wire(0), Err(UnsupportedFormatVersion { found: 0 }));
    assert_eq!(FormatVersion::decode_wire(2), Err(UnsupportedFormatVersion { found: 2 }));

    for &s in WorkStratum::members() {
        assert_eq!(WorkStratum::parse(s.as_str()), Ok(s));
    }
    for &c in ClaimStatus::members() {
        assert_eq!(ClaimStatus::parse(c.as_str()), Ok(c));
    }
    for &p in PreventionLayer::members() {
        assert_eq!(PreventionLayer::parse(p.as_str()), Ok(p));
    }
    for &src in SignalSource::members() {
        assert_eq!(SignalSource::parse(src.as_str()), Ok(src));
    }
    for &v in HumanVerdict::members() {
        assert_eq!(HumanVerdict::parse(v.as_str()), Ok(v));
    }
    assert_eq!(HumanVerdict::parse("superseded"), Ok(HumanVerdict::Superseded));
    assert_eq!(HumanVerdict::Superseded.resulting_claim_status(), ClaimStatus::Superseded);

    assert!(GitOid::try_new("a".repeat(40)).is_ok());
    assert!(GitOid::try_new("b".repeat(64)).is_ok());
    assert_eq!(GitOid::try_new("c".repeat(50)), Err(GitOidError::InvalidLength { len: 50 }));
    assert_eq!(GitOid::try_new("z".repeat(40)), Err(GitOidError::InvalidHex));

    assert!(RequirementTag::parse("@BABL-01").is_ok());
    assert_eq!(RequirementTag::parse("BABL-01"), Err(RequirementTagError::MissingAtPrefix));
    assert!(CrateName::try_new(String::from("symbiote-babl")).is_ok());
    assert!(CrateName::try_new(String::from("-symbiote")).is_err());
    assert!(RuleId::try_new(String::from("babl:rule-1")).is_ok());
    assert!(SignalSummary::try_new(String::from("Valid summary")).is_ok());
    assert!(RationaleText::try_new(String::from("Valid rationale")).is_ok());
    assert!(MutantSpec::try_new(String::from("src/lib.rs:1:1 mutant")).is_ok());
}

/// @BABL-02
#[test]
fn babl_02_claim_lifecycle_blocks_terminal_exits_and_raw_auto_acceptance() {
    for &next in ClaimStatus::members() {
        assert!(!check_claim_transition(ClaimStatus::Superseded, next));
        assert!(!check_claim_transition(ClaimStatus::Rejected, next));
        assert!(!check_claim_transition(next, next));
    }
    assert!(!check_claim_transition(ClaimStatus::Observed, ClaimStatus::Accepted));

    for &src in SignalSource::members() {
        if src.is_automated() {
            assert!(!check_source_allows_status(src, ClaimStatus::Accepted));
            assert!(!check_source_allows_status(src, ClaimStatus::Superseded));
            assert!(!check_source_allows_status(src, ClaimStatus::Rejected));
        } else {
            assert!(!check_source_allows_status(src, ClaimStatus::Observed));
            assert!(!check_source_allows_status(src, ClaimStatus::Inferred));
            for &v in HumanVerdict::members() {
                assert!(check_source_allows_status(src, check_human_verdict_status(v)));
            }
        }
    }
}

/// @BABL-03
#[test]
fn babl_03_work_stratum_and_prevention_layer_ordering_and_supersession() {
    let strata = [WorkStratum::L4, WorkStratum::L3, WorkStratum::L2, WorkStratum::L1];
    for (i, &a) in strata.iter().enumerate() {
        for (j, &b) in strata.iter().enumerate() {
            assert_eq!(a.is_higher_than(b), i < j);
        }
    }

    let layers = [
        PreventionLayer::TypeShape,
        PreventionLayer::BoundaryProof,
        PreventionLayer::DeterministicTool,
        PreventionLayer::Evaluation,
        PreventionLayer::Guidance,
    ];
    for (i, &a) in layers.iter().enumerate() {
        for (j, &b) in layers.iter().enumerate() {
            assert_eq!(a.is_stronger_than(b), i < j);
            assert_eq!(check_layer_supersedes(a, b), i <= j);
        }
    }
}

/// @BABL-04
#[test]
fn babl_04_signal_event_cross_field_invariants_reject_illegal_combinations() -> Result<(), String> {
    let oid = GitOid::try_new("a".repeat(40)).map_err(|e| format!("{e:?}"))?;
    let r1 = RuleId::try_new(String::from("r:1")).map_err(|e| format!("{e:?}"))?;
    let summary = SignalSummary::try_new(String::from("s")).map_err(|e| format!("{e:?}"))?;
    let rationale = RationaleText::try_new(String::from("r")).map_err(|e| format!("{e:?}"))?;
    let parent = ev_id(1, 1)?;

    assert_eq!(
        PreferenceTension::try_new(r1.clone(), r1.clone(), WorkStratum::L4, rationale.clone()),
        Err(PreferenceTensionError::IdenticalRules)
    );
    assert_eq!(
        TradeOffCaseStudy::try_new(
            r1.clone(),
            r1.clone(),
            WorkStratum::L4,
            rationale.clone(),
            rationale.clone(),
        ),
        Err(TradeOffCaseStudyError::IdenticalRules)
    );
    assert_eq!(
        ProposalPayload::try_new(
            r1,
            PreventionLayer::Evaluation,
            Some(PreventionLayer::BoundaryProof),
            summary.clone(),
            rationale.clone(),
            None,
        ),
        Err(ProposalPayloadError::RegressesPreventionLayer {
            target: PreventionLayer::Evaluation,
            older: PreventionLayer::BoundaryProof,
        })
    );

    let obs =
        SignalBody::Observation(ObservationPayload { summary, target_layer: None, witness: None });
    assert_eq!(
        make_event(
            oid.clone(),
            SignalSource::DstSweep,
            WorkStratum::L2,
            ClaimStatus::Accepted,
            CausalParents::empty(),
            obs.clone(),
        ),
        Err(SignalEventError::UnauthorizedSourceStatus {
            signal_source: SignalSource::DstSweep,
            status: ClaimStatus::Accepted,
        })
    );
    assert_eq!(
        make_event(
            oid.clone(),
            SignalSource::DstSweep,
            WorkStratum::L2,
            ClaimStatus::Proposed,
            CausalParents::empty(),
            obs,
        ),
        Err(SignalEventError::IncompatibleBodyStatus {
            body: SignalBodyKind::Observation,
            status: ClaimStatus::Proposed,
        })
    );

    let ruling = SignalBody::HumanRuling(HumanRulingPayload {
        target_event: parent,
        verdict: HumanVerdict::Deferred,
        rationale: rationale.clone(),
        trade_off: None,
        rule_transitions: Some(RuleTransitions::empty()),
    });
    assert_eq!(
        make_event(
            oid.clone(),
            SignalSource::StaticVerify,
            WorkStratum::L3,
            ClaimStatus::Proposed,
            CausalParents::try_new(vec![parent]).ok().unwrap_or_default(),
            ruling.clone(),
        ),
        Err(SignalEventError::HumanRulingRequiresHumanSource { found: SignalSource::StaticVerify })
    );
    assert_eq!(
        make_event(
            oid.clone(),
            SignalSource::HumanRuling,
            WorkStratum::L3,
            ClaimStatus::Proposed,
            CausalParents::empty(),
            ruling,
        ),
        Err(SignalEventError::MissingRulingParent { target_event: parent })
    );
    assert_unauthorized_rule_transitions_rejected(oid, parent, rationale)
}

fn assert_unauthorized_rule_transitions_rejected(
    oid: GitOid,
    parent: EventId,
    rationale: RationaleText,
) -> Result<(), String> {
    let r_old = RuleId::try_new(String::from("r:old")).map_err(|e| format!("{e:?}"))?;
    let r_win = RuleId::try_new(String::from("r:win")).map_err(|e| format!("{e:?}"))?;
    let illegal_transitions = RuleTransitions::try_new(vec![RuleTransition {
        rule_id: r_old.clone(),
        target: RuleTransitionKind::Superseded,
    }])
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        make_event(
            oid.clone(),
            SignalSource::HumanRuling,
            WorkStratum::L3,
            ClaimStatus::Rejected,
            CausalParents::try_new(vec![parent]).ok().unwrap_or_default(),
            SignalBody::HumanRuling(HumanRulingPayload {
                target_event: parent,
                verdict: HumanVerdict::Rejected,
                rationale: rationale.clone(),
                trade_off: None,
                rule_transitions: Some(illegal_transitions),
            }),
        ),
        Err(SignalEventError::UnauthorizedRuleTransitions { verdict: HumanVerdict::Rejected })
    );
    let study = TradeOffCaseStudy::try_new(
        r_win.clone(),
        r_old,
        WorkStratum::L3,
        rationale.clone(),
        rationale.clone(),
    )
    .map_err(|e| format!("{e:?}"))?;
    let conflicting = RuleTransitions::try_new(vec![RuleTransition {
        rule_id: r_win.clone(),
        target: RuleTransitionKind::Retired,
    }])
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        make_event(
            oid,
            SignalSource::HumanRuling,
            WorkStratum::L3,
            ClaimStatus::Accepted,
            CausalParents::try_new(vec![parent]).ok().unwrap_or_default(),
            SignalBody::HumanRuling(HumanRulingPayload {
                target_event: parent,
                verdict: HumanVerdict::Accepted,
                rationale,
                trade_off: Some(study),
                rule_transitions: Some(conflicting),
            }),
        ),
        Err(SignalEventError::ContradictoryRuleTransition {
            rule_id: r_win,
            target: RuleTransitionKind::Retired,
        })
    );
    Ok(())
}

/// @BABL-05
#[test]
fn babl_05_repro_witness_clean_catch_and_serialization_semantics() -> Result<(), String> {
    let oid = GitOid::try_new("b".repeat(64)).map_err(|e| format!("{e:?}"))?;
    let digest = ArtifactDigest::try_new(format!("sha256:{}", "c".repeat(64)))
        .map_err(|e| format!("{e:?}"))?;
    let tag = RequirementTag::parse("@BABL-05").map_err(|e| format!("{e:?}"))?;
    let krate = CrateName::try_new(String::from("symbiote-babl")).map_err(|e| format!("{e:?}"))?;
    let rule = RuleId::try_new(String::from("babl:bt")).map_err(|e| format!("{e:?}"))?;
    let mutant = MutantSpec::try_new(String::from("src/event.rs:10:5 replace == with !="))
        .map_err(|e| format!("{e:?}"))?;

    let witnesses = [
        (
            ReproWitness::DstSeed {
                seed: 99,
                scenario: tag,
                artifact_digest: Some(digest.clone()),
            },
            false,
        ),
        (
            ReproWitness::SurvivingMutant { mutant, target_crate: krate, artifact_digest: None },
            false,
        ),
        (ReproWitness::ArtifactEvidence { digest }, false),
        (
            ReproWitness::HistoricalBacktest {
                fix_commit: oid.clone(),
                pre_fix_caught: true,
                post_fix_false_positives: 0,
                detector_rule: rule.clone(),
            },
            true,
        ),
        (
            ReproWitness::HistoricalBacktest {
                fix_commit: oid,
                pre_fix_caught: true,
                post_fix_false_positives: 2,
                detector_rule: rule,
            },
            false,
        ),
    ];
    for (witness, expected_clean) in witnesses {
        assert_eq!(witness.is_clean_backtest_catch(), expected_clean);
        #[cfg(feature = "serde")]
        {
            let encoded = serde_json::to_string(&witness).map_err(|e| format!("{e:?}"))?;
            let decoded: ReproWitness =
                serde_json::from_str(&encoded).map_err(|e| format!("{e:?}"))?;
            assert_eq!(decoded, witness);
        }
    }
    Ok(())
}

fn make_scoped_event(
    oid: GitOid,
    source: SignalSource,
    stratum: WorkStratum,
    status: ClaimStatus,
    scope: (AffectedCrates, LinkedTags, CausalParents),
    body: SignalBody,
) -> Result<SignalEvent, String> {
    SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source,
        stratum,
        status,
        commit_oid: oid,
        affected_crates: scope.0,
        linked_tags: scope.1,
        causal_parents: scope.2,
        body,
    })
    .map_err(|e| format!("{e:?}"))
}

fn ruling_body(
    target_event: EventId,
    verdict: HumanVerdict,
    rationale: RationaleText,
    trade_off: Option<TradeOffCaseStudy>,
) -> SignalBody {
    SignalBody::HumanRuling(HumanRulingPayload {
        target_event,
        verdict,
        rationale,
        trade_off,
        rule_transitions: None,
    })
}

fn assert_projected_terminal_refusal(
    log: &mut SignalLog,
    oid: &GitOid,
    target: EventId,
    rationale: &RationaleText,
) -> Result<(), String> {
    let (e6, e7) = (ev_id(1, 6)?, ev_id(1, 7)?);
    let parents = CausalParents::try_new(vec![target]).ok().unwrap_or_default();
    let reject = make_event(
        oid.clone(),
        SignalSource::HumanRuling,
        WorkStratum::L4,
        ClaimStatus::Rejected,
        parents.clone(),
        ruling_body(target, HumanVerdict::Rejected, rationale.clone(), None),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(e6, reject).is_ok());
    assert_eq!(log.effective_status(target), Some(ClaimStatus::Rejected));
    let resurrect = make_event(
        oid.clone(),
        SignalSource::HumanRuling,
        WorkStratum::L4,
        ClaimStatus::Contested,
        parents,
        ruling_body(target, HumanVerdict::Contested, rationale.clone(), None),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        log.admit(e7, resurrect),
        Err(Refusal::DomainRejected(SignalAdmissionError::InvalidLifecycleTransition {
            target,
            from: ClaimStatus::Rejected,
            to: ClaimStatus::Contested,
        }))
    );

    // Active contested tensions exclude tensions already resolved by a HumanRuling.
    let (t_id, r_id) = (ev_id(1, 8)?, ev_id(1, 9)?);
    let r_a = RuleId::try_new(String::from("pref:t1")).map_err(|e| format!("{e:?}"))?;
    let r_b = RuleId::try_new(String::from("pref:t2")).map_err(|e| format!("{e:?}"))?;
    let tension = PreferenceTension::try_new(r_a, r_b, WorkStratum::L4, rationale.clone())
        .map_err(|e| format!("{e:?}"))?;
    let t_ev = make_event(
        oid.clone(),
        SignalSource::CrossReview,
        WorkStratum::L4,
        ClaimStatus::Contested,
        CausalParents::empty(),
        SignalBody::PreferenceTension(tension.clone()),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(t_id, t_ev).is_ok());
    assert_eq!(log.active_contested_tensions().collect::<Vec<_>>(), vec![(t_id, &tension)]);

    let resolve_t = make_event(
        oid.clone(),
        SignalSource::HumanRuling,
        WorkStratum::L4,
        ClaimStatus::Accepted,
        CausalParents::try_new(vec![t_id]).ok().unwrap_or_default(),
        ruling_body(t_id, HumanVerdict::Accepted, rationale.clone(), None),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(r_id, resolve_t).is_ok());
    assert!(log.active_contested_tensions().next().is_none());

    // Accepted -> Superseded succeeds and terminal Superseded blocks subsequent rulings.
    let (s_id, post_s_id) = (ev_id(1, 10)?, ev_id(1, 11)?);
    let supersede_t = make_event(
        oid.clone(),
        SignalSource::HumanRuling,
        WorkStratum::L4,
        ClaimStatus::Superseded,
        CausalParents::try_new(vec![t_id]).ok().unwrap_or_default(),
        ruling_body(t_id, HumanVerdict::Superseded, rationale.clone(), None),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(s_id, supersede_t).is_ok());
    assert_eq!(log.effective_status(t_id), Some(ClaimStatus::Superseded));
    let reopen_superseded = make_event(
        oid.clone(),
        SignalSource::HumanRuling,
        WorkStratum::L4,
        ClaimStatus::Contested,
        CausalParents::try_new(vec![t_id]).ok().unwrap_or_default(),
        ruling_body(t_id, HumanVerdict::Contested, rationale.clone(), None),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        log.admit(post_s_id, reopen_superseded),
        Err(Refusal::DomainRejected(SignalAdmissionError::InvalidLifecycleTransition {
            target: t_id,
            from: ClaimStatus::Superseded,
            to: ClaimStatus::Contested,
        }))
    );
    Ok(())
}

/// @BABL-06
#[test]
fn babl_06_signal_log_causal_admission_lifecycle_and_queries() -> Result<(), String> {
    let mut log = SignalLog::with_defaults();
    let oid = GitOid::try_new("0123456789abcdef".repeat(4)).map_err(|e| format!("{e:?}"))?;
    let krate = CrateName::try_new(String::from("symbiote-babl")).map_err(|e| format!("{e:?}"))?;
    let tag = RequirementTag::parse("@BABL-06").map_err(|e| format!("{e:?}"))?;
    let r1 = RuleId::try_new(String::from("pref:win")).map_err(|e| format!("{e:?}"))?;
    let r2 = RuleId::try_new(String::from("pref:yield")).map_err(|e| format!("{e:?}"))?;
    let summary = SignalSummary::try_new(String::from("summary")).map_err(|e| format!("{e:?}"))?;
    let rationale =
        RationaleText::try_new(String::from("rationale")).map_err(|e| format!("{e:?}"))?;
    let (e1, e2, e3, e4, e5) =
        (ev_id(1, 1)?, ev_id(1, 2)?, ev_id(1, 3)?, ev_id(1, 4)?, ev_id(1, 5)?);

    let crates = AffectedCrates::try_new(vec![krate.clone()]).ok().unwrap_or_default();
    let tags = LinkedTags::try_new(vec![tag.clone()]).ok().unwrap_or_default();
    let obs = make_scoped_event(
        oid.clone(),
        SignalSource::RunPlanTelemetry,
        WorkStratum::L1,
        ClaimStatus::Observed,
        (crates.clone(), tags.clone(), CausalParents::empty()),
        SignalBody::Observation(ObservationPayload {
            summary: summary.clone(),
            target_layer: None,
            witness: None,
        }),
    )?;
    assert!(log.admit(e1, obs).is_ok());

    let prop_payload = ProposalPayload::try_new(
        r1.clone(),
        PreventionLayer::TypeShape,
        None,
        summary,
        rationale.clone(),
        None,
    )
    .map_err(|e| format!("{e:?}"))?;
    let p_e1 = CausalParents::try_new(vec![e1]).ok().unwrap_or_default();
    let prop = make_event(
        oid.clone(),
        SignalSource::StaticVerify,
        WorkStratum::L2,
        ClaimStatus::Proposed,
        p_e1.clone(),
        SignalBody::Proposal(prop_payload),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(e2, prop).is_ok());

    let study =
        TradeOffCaseStudy::try_new(r1, r2, WorkStratum::L4, rationale.clone(), rationale.clone())
            .map_err(|e| format!("{e:?}"))?;
    let p_e2 = CausalParents::try_new(vec![e2]).ok().unwrap_or_default();
    let accept = make_scoped_event(
        oid.clone(),
        SignalSource::HumanRuling,
        WorkStratum::L4,
        ClaimStatus::Accepted,
        (crates, tags, p_e2),
        ruling_body(e2, HumanVerdict::Accepted, rationale.clone(), Some(study.clone())),
    )?;
    assert!(log.admit(e3, accept).is_ok());
    assert_eq!(log.causal_depth(e3), Some(CausalDepth::const_new::<2>()));

    let bad_accept = make_event(
        oid.clone(),
        SignalSource::HumanRuling,
        WorkStratum::L1,
        ClaimStatus::Accepted,
        p_e1,
        ruling_body(e1, HumanVerdict::Accepted, rationale.clone(), None),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        log.admit(e4, bad_accept),
        Err(Refusal::DomainRejected(SignalAdmissionError::InvalidLifecycleTransition {
            target: e1,
            from: ClaimStatus::Observed,
            to: ClaimStatus::Accepted,
        }))
    );

    let missing = ev_id(9, 1)?;
    let orphan = make_event(
        oid.clone(),
        SignalSource::HumanRuling,
        WorkStratum::L4,
        ClaimStatus::Rejected,
        CausalParents::try_new(vec![missing]).ok().unwrap_or_default(),
        ruling_body(missing, HumanVerdict::Rejected, rationale.clone(), None),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(matches!(log.admit(e5, orphan), Err(Refusal::MissingCause { .. })));

    assert_projected_terminal_refusal(&mut log, &oid, e1, &rationale)?;

    assert_eq!(log.events_for_crate(&krate).count(), 2);
    assert_eq!(log.events_for_tag(&tag).count(), 2);
    assert_eq!(log.trade_off_case_studies().collect::<Vec<_>>(), vec![(e3, &study)]);
    Ok(())
}

/// @BABL-07
#[test]
fn babl_07_golden_v1_fixtures_decode_and_round_trip() -> Result<(), String> {
    #[cfg(feature = "serde")]
    {
        let fixtures = [
            include_str!("../fixtures/v1/observation.json"),
            include_str!("../fixtures/v1/proposal.json"),
            include_str!("../fixtures/v1/tension.json"),
            include_str!("../fixtures/v1/human_ruling.json"),
        ];
        for raw in fixtures {
            let parsed = serde_json::from_str::<SignalEvent>(raw);
            assert!(parsed.is_ok(), "golden fixture failed to decode: {parsed:?}");
            if let Ok(event) = parsed {
                assert_eq!(event.format_version(), FormatVersion::V1);
                let reencoded = serde_json::to_string(&event).map_err(|e| format!("{e:?}"))?;
                let reparsed = serde_json::from_str::<SignalEvent>(&reencoded);
                assert_eq!(reparsed.ok(), Some(event));
            }
        }
    }
    Ok(())
}

/// @BABL-08
#[test]
fn babl_08_tampered_wire_payloads_fail_closed() {
    #[cfg(feature = "serde")]
    {
        let base_obs = include_str!("../fixtures/v1/observation.json");
        let base_ten = include_str!("../fixtures/v1/tension.json");
        let base_ruling = include_str!("../fixtures/v1/human_ruling.json");

        let tampered_cases = [
            base_obs.replacen("\"format_version\": 1,", "", 1),
            base_obs.replacen("\"format_version\": 1", "\"format_version\": 0", 1),
            base_obs.replacen("\"format_version\": 1", "\"format_version\": 2", 1),
            base_obs.replacen(
                "[\"symbiote-kernel\", \"symbiote-babl\"]",
                "[\"symbiote-babl\", \"symbiote-babl\"]",
                1,
            ),
            base_obs.replacen("\"status\": \"observed\"", "\"status\": \"accepted\"", 1),
            base_ten.replacen(
                "\"second_rule\": \"pref:type-resolved-autofix\"",
                "\"second_rule\": \"pref:zero-nightly-abi\"",
                1,
            ),
            base_ruling.replacen("{ \"producer\": 1, \"seq\": 2 }", "", 1),
            base_ruling.replacen(
                "\"verdict\": \"accepted\",",
                "\"verdict\": \"accepted\", \"rule_transitions\": [{\"rule_id\": \"pref:a\", \"target\": \"superseded\"}, {\"rule_id\": \"pref:a\", \"target\": \"retired\"}],",
                1,
            ),
            base_ruling
                .replacen("\"status\": \"accepted\",", "\"status\": \"rejected\",", 1)
                .replacen(
                    "\"verdict\": \"accepted\",",
                    "\"verdict\": \"rejected\", \"rule_transitions\": [{\"rule_id\": \"pref:a\", \"target\": \"retired\"}],",
                    1,
                ),
            base_ruling.replacen(
                "\"verdict\": \"accepted\",",
                "\"verdict\": \"accepted\", \"rule_transitions\": [{\"rule_id\": \"pref:zero-nightly-abi\", \"target\": \"superseded\"}],",
                1,
            ),
            base_ruling.replacen(
                "\"verdict\": \"accepted\",",
                "\"verdict\": \"accepted\", \"rule_transitions\": [{\"rule_id\": \"pref:zero-nightly-abi\", \"target\": \"retired\"}],",
                1,
            ),
            base_obs.replacen(
                "\"causal_parents\": [],",
                "\"causal_parents\": [], \"extra_unknown\": 1,",
                1,
            ),
        ];
        for bad in tampered_cases {
            assert!(
                serde_json::from_str::<SignalEvent>(&bad).is_err(),
                "tampered payload unexpectedly decoded: {bad}"
            );
        }
    }
}

/// @BABL-13
#[test]
fn babl_13_deterministic_clustering_merges_twin_locations_and_routes_up_ladder()
-> Result<(), String> {
    let oid = GitOid::try_new("a".repeat(40)).map_err(|e| format!("{e:?}"))?;
    let mut log = SignalLog::with_defaults();
    let tag_13 = RequirementTag::parse("@BABL-13").map_err(|e| format!("{e:?}"))?;
    let c_kernel =
        CrateName::try_new(String::from("symbiote-kernel")).map_err(|e| format!("{e:?}"))?;
    let c_runtime =
        CrateName::try_new(String::from("symbiote-runtime")).map_err(|e| format!("{e:?}"))?;

    let ev1 = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::SoftLimit,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Observed,
        commit_oid: oid.clone(),
        affected_crates: AffectedCrates::try_new(vec![c_kernel.clone()]).unwrap_or_default(),
        linked_tags: LinkedTags::try_new(vec![tag_13.clone()]).unwrap_or_default(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: SignalSummary::try_new(String::from("soft limit boundary hit"))
                .map_err(|e| format!("{e:?}"))?,
            target_layer: Some(PreventionLayer::BoundaryProof),
            witness: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    let ev2 = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::SoftLimit,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Observed,
        commit_oid: oid,
        affected_crates: AffectedCrates::try_new(vec![c_runtime.clone()]).unwrap_or_default(),
        linked_tags: LinkedTags::try_new(vec![tag_13.clone()]).unwrap_or_default(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: SignalSummary::try_new(String::from("twin soft limit boundary hit"))
                .map_err(|e| format!("{e:?}"))?,
            target_layer: Some(PreventionLayer::BoundaryProof),
            witness: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;

    let id1 = ev_id(10, 1)?;
    let id2 = ev_id(10, 2)?;
    assert!(log.admit(id1, ev1).is_ok());
    assert!(log.admit(id2, ev2).is_ok());

    let report = analyze_signal_log(&log, &[]);
    assert_eq!(report.clusters.len(), 1);
    let cluster = &report.clusters[0];
    assert_eq!(cluster.failure_class, FailureClass::BoundaryInvariantViolation);
    assert_eq!(cluster.recurrence_count, 2);
    assert!(cluster.affected_crates.contains(&c_kernel));
    assert!(cluster.affected_crates.contains(&c_runtime));
    assert!(cluster.linked_tags.contains(&tag_13));
    assert!(cluster.causal_parents.contains(&id1));
    assert!(cluster.causal_parents.contains(&id2));
    assert!(cluster.recommended_layer.can_supersede(cluster.current_layer));
    assert_eq!(cluster.recommended_layer, PreventionLayer::BoundaryProof);
    Ok(())
}

/// @BABL-14
#[test]
fn babl_14_alignment_ranking_stays_separated_from_orthogonal_challenges() -> Result<(), String> {
    let oid = GitOid::try_new("b".repeat(40)).map_err(|e| format!("{e:?}"))?;
    let mut log = SignalLog::with_defaults();
    let tag_14 = RequirementTag::parse("@BABL-14").map_err(|e| format!("{e:?}"))?;
    let c_babl = CrateName::try_new(String::from("symbiote-babl")).map_err(|e| format!("{e:?}"))?;

    let obs_dst = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::DstSweep,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Observed,
        commit_oid: oid.clone(),
        affected_crates: AffectedCrates::try_new(vec![c_babl.clone()]).unwrap_or_default(),
        linked_tags: LinkedTags::try_new(vec![tag_14.clone()]).unwrap_or_default(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: SignalSummary::try_new(String::from("dst counterexample"))
                .map_err(|e| format!("{e:?}"))?,
            target_layer: Some(PreventionLayer::BoundaryProof),
            witness: Some(ReproWitness::DstSeed {
                seed: 7,
                scenario: tag_14.clone(),
                artifact_digest: None,
            }),
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    let obs_foreign = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::CrossReview,
        stratum: WorkStratum::L4,
        status: ClaimStatus::Observed,
        commit_oid: oid.clone(),
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: SignalSummary::try_new(String::from("foreign pack dissent"))
                .map_err(|e| format!("{e:?}"))?,
            target_layer: Some(PreventionLayer::Guidance),
            witness: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    let tension = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::CrossReview,
        stratum: WorkStratum::L4,
        status: ClaimStatus::Contested,
        commit_oid: oid,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::PreferenceTension(
            PreferenceTension::try_new(
                RuleId::try_new(String::from("local:a")).map_err(|e| format!("{e:?}"))?,
                RuleId::try_new(String::from("pack:b")).map_err(|e| format!("{e:?}"))?,
                WorkStratum::L4,
                RationaleText::try_new(String::from("tension")).map_err(|e| format!("{e:?}"))?,
            )
            .map_err(|e| format!("{e:?}"))?,
        ),
    })
    .map_err(|e| format!("{e:?}"))?;

    assert!(log.admit(ev_id(1, 1)?, obs_dst).is_ok());
    assert!(log.admit(ev_id(2, 1)?, obs_foreign).is_ok());
    assert!(log.admit(ev_id(2, 2)?, tension).is_ok());

    let prefs = vec![PreferenceRule {
        rule_id: RuleId::try_new(String::from("local:a")).map_err(|e| format!("{e:?}"))?,
        title: SignalSummary::try_new(String::from("local a")).map_err(|e| format!("{e:?}"))?,
        stratum: WorkStratum::L2,
        layer: PreventionLayer::BoundaryProof,
        status: PreferenceStatus::Active,
        topic: RuleId::try_new(String::from("oracle_or_coverage_gap"))
            .map_err(|e| format!("{e:?}"))?,
        affected_crates: AffectedCrates::try_new(vec![c_babl]).unwrap_or_default(),
        linked_tags: LinkedTags::try_new(vec![tag_14]).unwrap_or_default(),
        supersedes_rule: None,
    }];

    let plan = plan_promotions(&log, &prefs);
    assert!(plan.proposals.iter().all(|p| p.lane == SignalLane::AlignmentRanked));
    assert!(plan.orthogonal_challenges.iter().all(|c| c.lane == SignalLane::OrthogonalChallenge));
    assert!(
        plan.orthogonal_challenges
            .iter()
            .any(|c| c.kind == OrthogonalChallengeKind::ForeignPackFinding)
    );
    assert!(
        plan.orthogonal_challenges
            .iter()
            .any(|c| c.kind == OrthogonalChallengeKind::ContestedPreferenceTension)
    );
    assert!(
        plan.orthogonal_challenges
            .iter()
            .any(|c| c.kind == OrthogonalChallengeKind::DisconfirmingCounterexample)
    );
    Ok(())
}

/// @BABL-15
#[test]
fn babl_15_cross_preference_alignment_emits_mutation_gated_compactions() -> Result<(), String> {
    let log = SignalLog::with_defaults();
    let rules = vec![
        PreferenceRule {
            rule_id: RuleId::try_new(String::from("rule:type-guard"))
                .map_err(|e| format!("{e:?}"))?,
            title: SignalSummary::try_new(String::from("type guard"))
                .map_err(|e| format!("{e:?}"))?,
            stratum: WorkStratum::L2,
            layer: PreventionLayer::TypeShape,
            status: PreferenceStatus::Active,
            topic: RuleId::try_new(String::from("topic:bounds")).map_err(|e| format!("{e:?}"))?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            supersedes_rule: None,
        },
        PreferenceRule {
            rule_id: RuleId::try_new(String::from("rule:prose-guard"))
                .map_err(|e| format!("{e:?}"))?,
            title: SignalSummary::try_new(String::from("prose guard"))
                .map_err(|e| format!("{e:?}"))?,
            stratum: WorkStratum::L2,
            layer: PreventionLayer::Guidance,
            status: PreferenceStatus::Active,
            topic: RuleId::try_new(String::from("topic:bounds")).map_err(|e| format!("{e:?}"))?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            supersedes_rule: None,
        },
        PreferenceRule {
            rule_id: RuleId::try_new(String::from("rule:dup-1")).map_err(|e| format!("{e:?}"))?,
            title: SignalSummary::try_new(String::from("dup 1")).map_err(|e| format!("{e:?}"))?,
            stratum: WorkStratum::L1,
            layer: PreventionLayer::Evaluation,
            status: PreferenceStatus::Active,
            topic: RuleId::try_new(String::from("topic:dup")).map_err(|e| format!("{e:?}"))?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            supersedes_rule: None,
        },
        PreferenceRule {
            rule_id: RuleId::try_new(String::from("rule:dup-2")).map_err(|e| format!("{e:?}"))?,
            title: SignalSummary::try_new(String::from("dup 2")).map_err(|e| format!("{e:?}"))?,
            stratum: WorkStratum::L1,
            layer: PreventionLayer::Evaluation,
            status: PreferenceStatus::Active,
            topic: RuleId::try_new(String::from("topic:dup")).map_err(|e| format!("{e:?}"))?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            supersedes_rule: None,
        },
    ];

    let (findings, compactions) = check_cross_preference_alignment(&rules, &log);
    assert!(findings.iter().any(|f| f.kind == PreferenceAlignmentKind::SupersededByStrongerLayer));
    assert!(findings.iter().any(|f| f.kind == PreferenceAlignmentKind::DuplicateAtSameLayer));
    assert_eq!(compactions.len(), 1);
    assert_eq!(compactions[0].gate_status, RetirementGateStatus::PendingMutationEvidence);
    assert!(!compactions[0].mutation_exit_check.is_satisfied());
    assert_babl_15_monotone_evidence_accumulation(&rules)
}

fn assert_babl_15_monotone_evidence_accumulation(rules: &[PreferenceRule]) -> Result<(), String> {
    let oid = GitOid::try_new("c".repeat(40)).map_err(|e| format!("{e:?}"))?;
    let strong_id =
        RuleId::try_new(String::from("rule:type-guard")).map_err(|e| format!("{e:?}"))?;
    let mutant_ev = || -> Result<SignalEvent, String> {
        let krate =
            CrateName::try_new(String::from("symbiote-babl")).map_err(|e| format!("{e:?}"))?;
        let mutant = MutantSpec::try_new(String::from("src/preference.rs:1:1"))
            .map_err(|e| format!("{e:?}"))?;
        SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::DstMutants,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Observed,
            commit_oid: oid.clone(),
            affected_crates: AffectedCrates::try_new(vec![krate.clone()]).unwrap_or_default(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Observation(ObservationPayload {
                summary: SignalSummary::try_new(String::from("surviving mutant"))
                    .map_err(|e| format!("{e:?}"))?,
                target_layer: None,
                witness: Some(ReproWitness::SurvivingMutant {
                    mutant,
                    target_crate: krate,
                    artifact_digest: None,
                }),
            }),
        })
        .map_err(|e| format!("{e:?}"))
    };
    let clean_bt_ev = || -> Result<SignalEvent, String> {
        SignalEvent::try_new(SignalEventParams {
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
                    strong_id.clone(),
                    PreventionLayer::TypeShape,
                    Some(PreventionLayer::Guidance),
                    SignalSummary::try_new(String::from("clean backtest"))
                        .map_err(|e| format!("{e:?}"))?,
                    RationaleText::try_new(String::from("clean catch"))
                        .map_err(|e| format!("{e:?}"))?,
                    Some(ReproWitness::HistoricalBacktest {
                        fix_commit: oid.clone(),
                        pre_fix_caught: true,
                        post_fix_false_positives: 0,
                        detector_rule: strong_id.clone(),
                    }),
                )
                .map_err(|e| format!("{e:?}"))?,
            ),
        })
        .map_err(|e| format!("{e:?}"))
    };

    // Surviving mutant before a clean backtest still blocks retirement (1/2).
    let mut mutant_before_bt = SignalLog::with_defaults();
    assert!(mutant_before_bt.admit(ev_id(15, 1)?, mutant_ev()?).is_ok());
    assert!(mutant_before_bt.admit(ev_id(15, 2)?, clean_bt_ev()?).is_ok());
    let (_, blocked) = check_cross_preference_alignment(rules, &mutant_before_bt);
    assert_eq!(blocked.len(), 1);
    assert_eq!(blocked[0].gate_status, RetirementGateStatus::SurvivingMutantsRemain);
    assert_eq!(blocked[0].mutation_exit_check.mutants_tested, 2);
    assert_eq!(blocked[0].mutation_exit_check.mutants_killed, 1);

    // Two clean backtests accumulate to 2/2 and satisfy retirement.
    let mut two_backtests = SignalLog::with_defaults();
    assert!(two_backtests.admit(ev_id(15, 1)?, clean_bt_ev()?).is_ok());
    assert!(two_backtests.admit(ev_id(15, 2)?, clean_bt_ev()?).is_ok());
    let (_, satisfied) = check_cross_preference_alignment(rules, &two_backtests);
    assert_eq!(satisfied.len(), 1);
    assert_eq!(satisfied[0].gate_status, RetirementGateStatus::Satisfied);
    assert_eq!(satisfied[0].mutation_exit_check.mutants_tested, 2);
    assert_eq!(satisfied[0].mutation_exit_check.mutants_killed, 2);
    Ok(())
}

/// @BABL-16
#[test]
fn babl_16_human_ruling_validates_gates_and_updates_active_preference_ranking() -> Result<(), String>
{
    let oid = GitOid::try_new("d".repeat(40)).map_err(|e| format!("{e:?}"))?;
    let mut log = SignalLog::with_defaults();
    let tag_16 = RequirementTag::parse("@BABL-16").map_err(|e| format!("{e:?}"))?;
    let c_babl = CrateName::try_new(String::from("symbiote-babl")).map_err(|e| format!("{e:?}"))?;
    let obs_id = ev_id(1, 1)?;
    let obs = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::SoftLimit,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Observed,
        commit_oid: oid.clone(),
        affected_crates: AffectedCrates::try_new(vec![c_babl.clone()]).unwrap_or_default(),
        linked_tags: LinkedTags::try_new(vec![tag_16.clone()]).unwrap_or_default(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: SignalSummary::try_new(String::from("boundary soft limit"))
                .map_err(|e| format!("{e:?}"))?,
            target_layer: Some(PreventionLayer::TypeShape),
            witness: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(obs_id, obs).is_ok());

    let old_rule_id =
        RuleId::try_new(String::from("pref:old-prose")).map_err(|e| format!("{e:?}"))?;
    let mut prefs = vec![PreferenceRule {
        rule_id: old_rule_id.clone(),
        title: SignalSummary::try_new(String::from("old prose")).map_err(|e| format!("{e:?}"))?,
        stratum: WorkStratum::L2,
        layer: PreventionLayer::Guidance,
        status: PreferenceStatus::Active,
        topic: RuleId::try_new(String::from("boundary_invariant_violation"))
            .map_err(|e| format!("{e:?}"))?,
        affected_crates: AffectedCrates::try_new(vec![c_babl]).unwrap_or_default(),
        linked_tags: LinkedTags::try_new(vec![tag_16]).unwrap_or_default(),
        supersedes_rule: None,
    }];

    let before = plan_promotions(&log, &prefs);
    let score_before = before.proposals[0].evidence.score;
    let prop_id = ev_id(2, 1)?;
    let prop_ev = before.proposals[0].to_signal_event(oid.clone()).map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(prop_id, prop_ev).is_ok());

    // Unsatisfied mutation exit gate fails closed without mutating log or preferences.
    let blocked = apply_human_ruling(
        &mut log,
        &mut prefs,
        RulingRequest {
            event_id: ev_id(3, 1)?,
            target_event: prop_id,
            verdict: HumanVerdict::Accepted,
            commit_oid: oid.clone(),
            rationale: RationaleText::try_new(String::from("premature retire"))
                .map_err(|e| format!("{e:?}"))?,
            trade_off: None,
            supersedes_rule: Some(old_rule_id.clone()),
            retirement_gate: Some(MutationExitCheck {
                replacement_layer: PreventionLayer::TypeShape,
                retired_layer: PreventionLayer::Guidance,
                mutants_tested: 3,
                mutants_killed: 2,
                witness: None,
            }),
        },
    );
    assert_eq!(
        blocked,
        Err(RulingError::RetirementGateUnsatisfied {
            status: RetirementGateStatus::SurvivingMutantsRemain,
        })
    );
    assert_eq!(prefs[0].status, PreferenceStatus::Active);
    assert_contradictory_winner_ruling_refused(&mut log, &mut prefs, prop_id, &oid, &old_rule_id)?;
    assert_non_agreeing_trade_off_kept_as_note(&mut log, &mut prefs, &oid, &old_rule_id)?;

    let initial_prefs = prefs.clone();
    assert_retire_with_long_rationale_replays(
        &mut log,
        &mut prefs,
        &initial_prefs,
        prop_id,
        oid.clone(),
        old_rule_id,
    )?;

    let after = plan_promotions(&log, &prefs);
    assert!(after.proposals[0].evidence.score < score_before);
    assert_superseded_accepted_proposal(&mut log, &mut prefs, prop_id, oid)?;
    Ok(())
}

fn assert_contradictory_winner_ruling_refused(
    log: &mut SignalLog,
    prefs: &mut [PreferenceRule],
    prop_id: EventId,
    oid: &GitOid,
    old_rule_id: &RuleId,
) -> Result<(), String> {
    let other_rule =
        RuleId::try_new(String::from("babl:other-rule")).map_err(|e| format!("{e:?}"))?;
    let conflicting_study = TradeOffCaseStudy::try_new(
        old_rule_id.clone(),
        other_rule,
        WorkStratum::L2,
        RationaleText::try_new(String::from("winner")).map_err(|e| format!("{e:?}"))?,
        RationaleText::try_new(String::from("ctx")).map_err(|e| format!("{e:?}"))?,
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        apply_human_ruling(
            log,
            prefs,
            RulingRequest {
                event_id: ev_id(3, 1)?,
                target_event: prop_id,
                verdict: HumanVerdict::Accepted,
                commit_oid: oid.clone(),
                rationale: RationaleText::try_new(String::from("contradicts winner"))
                    .map_err(|e| format!("{e:?}"))?,
                trade_off: Some(conflicting_study),
                supersedes_rule: Some(old_rule_id.clone()),
                retirement_gate: None,
            },
        ),
        Err(RulingError::ContradictoryRuleTransition {
            rule_id: old_rule_id.clone(),
            target: RuleTransitionKind::Superseded,
        })
    );
    assert_eq!(prefs[0].status, PreferenceStatus::Active);
    Ok(())
}

fn assert_non_agreeing_trade_off_kept_as_note(
    log: &mut SignalLog,
    prefs: &mut [PreferenceRule],
    oid: &GitOid,
    old_rule_id: &RuleId,
) -> Result<(), String> {
    let note_obs_id = ev_id(4, 1)?;
    let note_obs = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::SoftLimit,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Observed,
        commit_oid: oid.clone(),
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: SignalSummary::try_new(String::from("note observation"))
                .map_err(|e| format!("{e:?}"))?,
            target_layer: None,
            witness: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(note_obs_id, note_obs).is_ok());

    let other_rule =
        RuleId::try_new(String::from("babl:other-rule")).map_err(|e| format!("{e:?}"))?;
    let note_study = TradeOffCaseStudy::try_new(
        other_rule,
        old_rule_id.clone(),
        WorkStratum::L2,
        RationaleText::try_new(String::from("note winner")).map_err(|e| format!("{e:?}"))?,
        RationaleText::try_new(String::from("note ctx")).map_err(|e| format!("{e:?}"))?,
    )
    .map_err(|e| format!("{e:?}"))?;
    let before = prefs.to_vec();

    // Deferred, Contested, and Rejected rulings keep the trade-off in the log as a note
    // without changing any preference rule state live or on replay.
    for (seq, verdict) in [
        (10u64, HumanVerdict::Deferred),
        (11u64, HumanVerdict::Contested),
        (12u64, HumanVerdict::Rejected),
    ] {
        let outcome = apply_human_ruling(
            log,
            prefs,
            RulingRequest {
                event_id: ev_id(4, seq)?,
                target_event: note_obs_id,
                verdict,
                commit_oid: oid.clone(),
                rationale: RationaleText::try_new(String::from("non-agreeing trade-off note"))
                    .map_err(|e| format!("{e:?}"))?,
                trade_off: Some(note_study.clone()),
                supersedes_rule: None,
                retirement_gate: None,
            },
        )
        .map_err(|e| format!("{e:?}"))?;
        assert_eq!(outcome.transitioned_rules, []);
        assert_eq!(prefs, before.as_slice());
        assert_eq!(resolve_preference_states(&before, log), before);
    }
    assert_eq!(log.trade_off_case_studies().count(), 3);
    Ok(())
}

fn assert_retire_with_long_rationale_replays(
    log: &mut SignalLog,
    prefs: &mut [PreferenceRule],
    initial_prefs: &[PreferenceRule],
    prop_id: EventId,
    oid: GitOid,
    old_rule_id: RuleId,
) -> Result<(), String> {
    let accepted = apply_human_ruling(
        log,
        prefs,
        RulingRequest {
            event_id: ev_id(3, 1)?,
            target_event: prop_id,
            verdict: HumanVerdict::Accepted,
            commit_oid: oid,
            rationale: RationaleText::try_new("a".repeat(4096)).map_err(|e| format!("{e:?}"))?,
            trade_off: None,
            supersedes_rule: Some(old_rule_id),
            retirement_gate: Some(MutationExitCheck {
                replacement_layer: PreventionLayer::TypeShape,
                retired_layer: PreventionLayer::Guidance,
                mutants_tested: 3,
                mutants_killed: 3,
                witness: None,
            }),
        },
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(accepted.resulting_status, ClaimStatus::Accepted);
    assert_eq!(prefs[0].status, PreferenceStatus::Retired);
    assert_eq!(resolve_preference_states(initial_prefs, log)[0].status, PreferenceStatus::Retired);
    Ok(())
}

fn assert_superseded_accepted_proposal(
    log: &mut SignalLog,
    prefs: &mut [PreferenceRule],
    prop_id: EventId,
    oid: GitOid,
) -> Result<(), String> {
    let superseded = apply_human_ruling(
        log,
        prefs,
        RulingRequest {
            event_id: ev_id(3, 2)?,
            target_event: prop_id,
            verdict: HumanVerdict::Superseded,
            commit_oid: oid,
            rationale: RationaleText::try_new(String::from("superseded by stronger rule"))
                .map_err(|e| format!("{e:?}"))?,
            trade_off: None,
            supersedes_rule: None,
            retirement_gate: None,
        },
    )
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(superseded.prior_status, ClaimStatus::Accepted);
    assert_eq!(superseded.resulting_status, ClaimStatus::Superseded);
    assert_eq!(log.effective_status(prop_id), Some(ClaimStatus::Superseded));
    Ok(())
}

fn seed_proposed_rule_log(
    commit: &GitOid,
    rule_id: &RuleId,
) -> Result<(SignalLog, EventId), String> {
    let mut log = SignalLog::with_defaults();
    let prop_payload = ProposalPayload::try_new(
        rule_id.clone(),
        PreventionLayer::DeterministicTool,
        None,
        SignalSummary::try_new(String::from("deny unwrap")).map_err(|e| format!("{e:?}"))?,
        RationaleText::try_new(String::from("prevent panics")).map_err(|e| format!("{e:?}"))?,
        None,
    )
    .map_err(|e| format!("{e:?}"))?;
    let prop_id = ev_id(13, 1)?;
    let prop_ev = make_event(
        commit.clone(),
        SignalSource::StaticVerify,
        WorkStratum::L2,
        ClaimStatus::Proposed,
        CausalParents::empty(),
        SignalBody::Proposal(prop_payload),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(prop_id, prop_ev).is_ok());
    Ok((log, prop_id))
}

/// @BABL-20
#[test]
fn babl_20_backtest_verdict_footprint_and_burndown_gate_enforce_safety_bounds() -> Result<(), String>
{
    for &kind in CandidateDetectorKind::members() {
        assert_eq!(CandidateDetectorKind::parse(kind.as_str()), Ok(kind));
    }
    for &tool in AutofixToolKind::members() {
        assert_eq!(AutofixToolKind::parse(tool.as_str()), Ok(tool));
    }
    for &mode in BurndownMode::members() {
        assert_eq!(BurndownMode::parse(mode.as_str()), Ok(mode));
    }
    for pre_caught in [false, true] {
        for post_fp in [0u32, 1, 5] {
            let verdict = check_backtest_verdict(pre_caught, post_fp);
            assert_eq!(verdict.is_clean_catch(), check_clean_backtest_catch(pre_caught, post_fp));
            assert_eq!(BacktestVerdict::classify(pre_caught, post_fp), verdict);
        }
    }

    let footprint = MaintenanceFootprint {
        spec_lines: FootprintLines::const_new::<8>(),
        spec_bytes: FootprintBytes::const_new::<256>(),
        pre_fix_runtime_ms: FootprintRuntimeMs::const_new::<120>(),
        post_fix_runtime_ms: FootprintRuntimeMs::const_new::<80>(),
        external_dependencies: CandidateDetectorKind::ClippyConfig.default_external_dependencies(),
    };
    assert_eq!(footprint.total_runtime_ms(), 200);

    let commit = GitOid::try_new("e".repeat(40)).map_err(|e| format!("{e:?}"))?;
    let rule_id =
        RuleId::try_new(String::from("clippy:unwrap-used")).map_err(|e| format!("{e:?}"))?;
    let (mut log, prop_id) = seed_proposed_rule_log(&commit, &rule_id)?;

    assert_eq!(
        evaluate_burndown_gate(&log, &rule_id, BurndownMode::Disabled, None),
        BurndownGateStatus::Disabled
    );
    assert_eq!(
        evaluate_burndown_gate(&log, &rule_id, BurndownMode::DraftBranch, Some("draft/unwrap")),
        BurndownGateStatus::UnratifiedRule
    );

    let ruling_ev = make_event(
        commit.clone(),
        SignalSource::HumanRuling,
        WorkStratum::L2,
        ClaimStatus::Accepted,
        CausalParents::try_new(vec![prop_id]).map_err(|e| format!("{e:?}"))?,
        SignalBody::HumanRuling(HumanRulingPayload {
            target_event: prop_id,
            verdict: HumanVerdict::Accepted,
            rationale: RationaleText::try_new(String::from("ratified"))
                .map_err(|e| format!("{e:?}"))?,
            trade_off: None,
            rule_transitions: None,
        }),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(log.admit(ev_id(14, 1)?, ruling_ev).is_ok());

    assert_eq!(
        evaluate_burndown_gate(&log, &rule_id, BurndownMode::QueuePlanTask, None),
        BurndownGateStatus::Permitted
    );
    for forbidden in ["main", "master", "HEAD", "refs/heads/main", "origin/main", "-bad", "a..b"] {
        assert_ne!(classify_draft_branch_name(forbidden), DraftBranchSafety::SafeDraft);
        assert_eq!(
            evaluate_burndown_gate(&log, &rule_id, BurndownMode::DraftBranch, Some(forbidden)),
            BurndownGateStatus::ProtectedBranchForbidden
        );
    }
    assert_eq!(
        evaluate_burndown_gate(&log, &rule_id, BurndownMode::DraftBranch, Some("draft/burndown")),
        BurndownGateStatus::Permitted
    );
    assert_eq!(
        check_burndown_gate(
            BurndownMode::DraftBranch,
            Some(ClaimStatus::Accepted),
            DraftBranchSafety::SafeDraft,
        ),
        BurndownGateStatus::Permitted
    );

    let summary_text = format_backtest_summary_text(
        CandidateDetectorKind::ClippyConfig,
        &rule_id,
        &commit,
        true,
        0,
        footprint,
    );
    let backtest_ev = build_backtest_signal_event(BacktestEventParams {
        fix_commit: commit,
        detector_kind: CandidateDetectorKind::ClippyConfig,
        rule_id,
        stratum: WorkStratum::L2,
        pre_fix_caught: true,
        post_fix_false_positives: 0,
        summary: SignalSummary::try_new(summary_text).map_err(|e| format!("{e:?}"))?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::empty(),
    });
    assert_eq!(backtest_ev.format_version(), FormatVersion::V1);
    assert_eq!(backtest_ev.status(), ClaimStatus::Observed);
    assert!(log.admit(ev_id(15, 1)?, backtest_ev).is_ok());
    Ok(())
}
