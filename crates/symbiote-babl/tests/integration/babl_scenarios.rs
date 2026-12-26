//! Integration scenarios binding `spec/features/babl.feature` `@BABL-*` tags.

use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion, GitOid, GitOidError,
    HumanRulingPayload, HumanVerdict, LinkedTags, MutantSpec, ObservationPayload,
    PreferenceTension, PreferenceTensionError, PreventionLayer, ProposalPayload,
    ProposalPayloadError, RationaleText, ReproWitness, RequirementTag, RequirementTagError, RuleId,
    SignalAdmissionError, SignalBody, SignalBodyKind, SignalEvent, SignalEventError,
    SignalEventParams, SignalLog, SignalSource, SignalSummary, TradeOffCaseStudy,
    TradeOffCaseStudyError, UnsupportedFormatVersion, WorkStratum, check_claim_transition,
    check_human_verdict_status, check_layer_supersedes, check_source_allows_status,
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
        rationale,
        trade_off: None,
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
            oid,
            SignalSource::HumanRuling,
            WorkStratum::L3,
            ClaimStatus::Proposed,
            CausalParents::empty(),
            ruling,
        ),
        Err(SignalEventError::MissingRulingParent { target_event: parent })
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
    SignalBody::HumanRuling(HumanRulingPayload { target_event, verdict, rationale, trade_off })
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
        oid,
        SignalSource::HumanRuling,
        WorkStratum::L4,
        ClaimStatus::Rejected,
        CausalParents::try_new(vec![missing]).ok().unwrap_or_default(),
        ruling_body(missing, HumanVerdict::Rejected, rationale, None),
    )
    .map_err(|e| format!("{e:?}"))?;
    assert!(matches!(log.admit(e5, orphan), Err(Refusal::MissingCause { .. })));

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
