use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use symbiote_event_log::{CausalRecord as _, EventId};
use symbiote_kernel::ArtifactDigest;

use symbiote_babl::{
    AffectedCrates, BoundedListError, BoundedUniqueList, CausalParents, ClaimStatus, CrateName,
    FormatVersion, GitOid, HumanRulingPayload, HumanVerdict, LinkedTags, MAX_RULE_TRANSITIONS,
    MutantSpec, ObservationPayload, PreferenceStatus, PreferenceTension, PreferenceTensionError,
    PreventionLayer, ProposalPayload, ProposalPayloadError, RationaleText, ReproWitness,
    RequirementTag, RetirementGateStatus, RuleId, RuleTransition, RuleTransitionKind,
    RuleTransitions, SignalBody, SignalBodyKind, SignalEvent, SignalEventError, SignalEventParams,
    SignalSource, SignalSummary, TradeOffCaseStudy, TradeOffCaseStudyError,
    UnsupportedFormatVersion, WorkStratum,
};

fn ev_id(producer: u16, seq: u64) -> Result<EventId, String> {
    EventId::try_new(producer, seq).map_err(|e| format!("{e:?}"))
}

fn sample_oid() -> Result<GitOid, String> {
    GitOid::try_new("0123456789abcdef".repeat(4)).map_err(|e| format!("{e:?}"))
}

fn sample_rule(s: &str) -> Result<RuleId, String> {
    RuleId::try_new(String::from(s)).map_err(|e| format!("{e:?}"))
}

fn sample_rationale(s: &str) -> Result<RationaleText, String> {
    RationaleText::try_new(String::from(s)).map_err(|e| format!("{e:?}"))
}

fn sample_summary(s: &str) -> Result<SignalSummary, String> {
    SignalSummary::try_new(String::from(s)).map_err(|e| format!("{e:?}"))
}

fn sample_crate(s: &str) -> Result<CrateName, String> {
    CrateName::try_new(String::from(s)).map_err(|e| format!("{e:?}"))
}

fn sample_tag(s: &str) -> Result<RequirementTag, String> {
    RequirementTag::parse(s).map_err(|e| format!("{e:?}"))
}

fn sample_digest() -> Result<ArtifactDigest, String> {
    ArtifactDigest::try_new(format!("sha256:{}", "a".repeat(64))).map_err(|e| format!("{e:?}"))
}

#[test]
fn bounded_unique_list_enforces_capacity_and_uniqueness_and_serde() {
    let empty: BoundedUniqueList<u8, 2> = BoundedUniqueList::default();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert_eq!(empty.as_slice(), [0u8; 0]);
    assert!(!empty.contains(&1));

    let valid = BoundedUniqueList::<u8, 2>::try_new(vec![1, 2]);
    assert!(valid.is_ok());
    if let Ok(list) = valid {
        assert!(!list.is_empty());
        assert_eq!(list.len(), 2);
        assert_eq!(list.as_slice(), &[1, 2]);
        assert!(list.contains(&2));
        #[cfg(feature = "serde")]
        {
            let encoded = serde_json::to_string(&list);
            assert_eq!(encoded.as_deref().ok(), Some("[1,2]"));
            assert_eq!(serde_json::from_str::<BoundedUniqueList<u8, 2>>("[1,2]").ok(), Some(list));
            assert!(serde_json::from_str::<BoundedUniqueList<u8, 2>>("[1,1]").is_err());
            assert!(serde_json::from_str::<BoundedUniqueList<u8, 2>>("[1,2,3]").is_err());
            assert!(serde_json::from_str::<BoundedUniqueList<u8, 2>>("123").is_err());
        }
    }

    assert_eq!(
        BoundedUniqueList::<u8, 2>::try_new(vec![1, 2, 3]),
        Err(BoundedListError::TooManyElements { found: 3, max: 2 })
    );
    assert_eq!(
        format!("{}", BoundedListError::TooManyElements { found: 3, max: 2 }),
        "bounded list length 3 exceeds maximum 2"
    );
    assert_eq!(
        BoundedUniqueList::<u8, 2>::try_new(vec![7, 7]),
        Err(BoundedListError::DuplicateElement { index: 1 })
    );
    assert_eq!(
        format!("{}", BoundedListError::DuplicateElement { index: 1 }),
        "bounded list contains duplicate element at index 1"
    );
}

mod bounded_unique_list {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn accepts_bounded_distinct_and_rejects_overflow_or_duplicates() {
            assert_eq!(BoundedUniqueList::<u8, 3>::try_new(vec![]).map(|l| l.len()), Ok(0));
            assert_eq!(
                BoundedUniqueList::<u8, 3>::try_new(vec![1, 2, 3]).map(|l| l.as_slice().to_vec()),
                Ok(vec![1, 2, 3])
            );
            assert_eq!(
                BoundedUniqueList::<u8, 3>::try_new(vec![1, 2, 3, 4]),
                Err(BoundedListError::TooManyElements { found: 4, max: 3 })
            );
            assert_eq!(
                BoundedUniqueList::<u8, 3>::try_new(vec![1, 2, 1]),
                Err(BoundedListError::DuplicateElement { index: 2 })
            );
            assert_eq!(
                BoundedUniqueList::<u8, 3>::try_new(vec![5, 5, 9]),
                Err(BoundedListError::DuplicateElement { index: 1 })
            );
        }
    }

    mod as_slice {
        use super::*;

        #[test]
        fn returns_exact_validated_slice() -> Result<(), String> {
            assert_eq!(BoundedUniqueList::<u8, 3>::empty().as_slice(), &[0u8; 0]);
            let list =
                BoundedUniqueList::<u8, 3>::try_new(vec![4, 9]).map_err(|e| format!("{e:?}"))?;
            assert_eq!(list.as_slice(), &[4, 9]);
            Ok(())
        }
    }

    mod contains {
        use super::*;

        #[test]
        fn finds_present_elements_and_returns_false_for_absent() -> Result<(), String> {
            assert!(!BoundedUniqueList::<u8, 3>::empty().contains(&1));
            let list = BoundedUniqueList::<u8, 3>::try_new(vec![3, 7, 11])
                .map_err(|e| format!("{e:?}"))?;
            assert!(list.contains(&3));
            assert!(list.contains(&7));
            assert!(list.contains(&11));
            assert!(!list.contains(&5));
            Ok(())
        }
    }
}

mod bounded_list_error {
    use super::*;

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            #[test]
            fn formats_overflow_and_duplicate_variants() {
                assert_eq!(
                    format!("{}", BoundedListError::TooManyElements { found: 5, max: 3 }),
                    "bounded list length 5 exceeds maximum 3"
                );
                assert_eq!(
                    format!("{}", BoundedListError::DuplicateElement { index: 2 }),
                    "bounded list contains duplicate element at index 2"
                );
            }
        }
    }
}

#[test]
fn repro_witness_and_tensions_enforce_invariants() -> Result<(), String> {
    let dst = ReproWitness::DstSeed {
        seed: 7,
        scenario: sample_tag("@BABL-05")?,
        artifact_digest: Some(sample_digest()?),
    };
    assert!(!dst.is_clean_backtest_catch());

    let mutant = ReproWitness::SurvivingMutant {
        mutant: MutantSpec::try_new(String::from("src/lib.rs:1:1 op"))
            .map_err(|e| format!("{e:?}"))?,
        target_crate: sample_crate("symbiote-babl")?,
        artifact_digest: None,
    };
    assert!(!mutant.is_clean_backtest_catch());

    let art = ReproWitness::ArtifactEvidence { digest: sample_digest()? };
    assert!(!art.is_clean_backtest_catch());

    let clean_bt = ReproWitness::HistoricalBacktest {
        fix_commit: sample_oid()?,
        pre_fix_caught: true,
        post_fix_false_positives: 0,
        detector_rule: sample_rule("babl:r1")?,
    };
    assert!(clean_bt.is_clean_backtest_catch());

    let fp_bt = ReproWitness::HistoricalBacktest {
        fix_commit: sample_oid()?,
        pre_fix_caught: true,
        post_fix_false_positives: 1,
        detector_rule: sample_rule("babl:r1")?,
    };
    assert!(!fp_bt.is_clean_backtest_catch());

    let miss_bt = ReproWitness::HistoricalBacktest {
        fix_commit: sample_oid()?,
        pre_fix_caught: false,
        post_fix_false_positives: 0,
        detector_rule: sample_rule("babl:r1")?,
    };
    assert!(!miss_bt.is_clean_backtest_catch());

    let r1 = sample_rule("rule:a")?;
    let r2 = sample_rule("rule:b")?;
    let ctx = sample_rationale("competing rules")?;
    assert_eq!(
        PreferenceTension::try_new(r1.clone(), r1.clone(), WorkStratum::L4, ctx.clone()),
        Err(PreferenceTensionError::IdenticalRules)
    );
    let tension = PreferenceTension::try_new(r1.clone(), r2.clone(), WorkStratum::L4, ctx.clone());
    assert!(tension.is_ok());
    if let Ok(t) = tension {
        assert_eq!(t.first_rule(), &r1);
        assert_eq!(t.second_rule(), &r2);
        assert_eq!(t.stratum(), WorkStratum::L4);
        assert_eq!(t.context(), &ctx);
        #[cfg(feature = "serde")]
        {
            let json = serde_json::to_string(&t);
            assert!(json.is_ok());
            if let Ok(raw) = json {
                assert_eq!(serde_json::from_str::<PreferenceTension>(&raw).ok(), Some(t));
            }
            let dup_json =
                r#"{"first_rule":"rule:a","second_rule":"rule:a","stratum":"L4","context":"x"}"#;
            assert!(serde_json::from_str::<PreferenceTension>(dup_json).is_err());
        }
    }
    Ok(())
}

#[test]
fn trade_off_case_studies_and_proposals_enforce_invariants() -> Result<(), String> {
    let r1 = sample_rule("rule:a")?;
    let r2 = sample_rule("rule:b")?;
    let ctx = sample_rationale("competing rules")?;
    let why = sample_rationale("stable ABI wins")?;
    let clean_bt = ReproWitness::HistoricalBacktest {
        fix_commit: sample_oid()?,
        pre_fix_caught: true,
        post_fix_false_positives: 0,
        detector_rule: sample_rule("babl:r1")?,
    };

    assert_eq!(
        TradeOffCaseStudy::try_new(
            r1.clone(),
            r1.clone(),
            WorkStratum::L4,
            why.clone(),
            ctx.clone(),
        ),
        Err(TradeOffCaseStudyError::IdenticalRules)
    );
    let study = TradeOffCaseStudy::try_new(
        r1.clone(),
        r2.clone(),
        WorkStratum::L4,
        why.clone(),
        ctx.clone(),
    );
    assert!(study.is_ok());
    if let Ok(s) = study {
        assert_eq!(s.winning_rule(), &r1);
        assert_eq!(s.yielding_rule(), &r2);
        assert_eq!(s.stratum(), WorkStratum::L4);
        assert_eq!(s.why(), &why);
        assert_eq!(s.context(), &ctx);
        #[cfg(feature = "serde")]
        {
            let json = serde_json::to_string(&s);
            assert!(json.is_ok());
            if let Ok(raw) = json {
                assert_eq!(serde_json::from_str::<TradeOffCaseStudy>(&raw).ok(), Some(s));
            }
            let dup_json = r#"{"winning_rule":"rule:a","yielding_rule":"rule:a","stratum":"L4","why":"w","context":"c"}"#;
            assert!(serde_json::from_str::<TradeOffCaseStudy>(dup_json).is_err());
        }
    }

    let sum = sample_summary("strengthen rule")?;
    assert_eq!(
        ProposalPayload::try_new(
            r1.clone(),
            PreventionLayer::Guidance,
            Some(PreventionLayer::TypeShape),
            sum.clone(),
            why.clone(),
            None,
        ),
        Err(ProposalPayloadError::RegressesPreventionLayer {
            target: PreventionLayer::Guidance,
            older: PreventionLayer::TypeShape,
        })
    );
    let prop = ProposalPayload::try_new(
        r1.clone(),
        PreventionLayer::TypeShape,
        Some(PreventionLayer::Guidance),
        sum.clone(),
        why.clone(),
        Some(clean_bt.clone()),
    );
    assert!(prop.is_ok());
    if let Ok(p) = prop {
        assert_eq!(p.rule_id(), &r1);
        assert_eq!(p.target_layer(), PreventionLayer::TypeShape);
        assert_eq!(p.supersedes_layer(), Some(PreventionLayer::Guidance));
        assert_eq!(p.summary(), &sum);
        assert_eq!(p.rationale(), &why);
        assert_eq!(p.witness(), Some(&clean_bt));
        #[cfg(feature = "serde")]
        {
            let json = serde_json::to_string(&p);
            assert!(json.is_ok());
            if let Ok(raw) = json {
                assert_eq!(serde_json::from_str::<ProposalPayload>(&raw).ok(), Some(p));
            }
            let bad_prop = r#"{"rule_id":"rule:a","target_layer":"guidance","supersedes_layer":"type_shape","summary":"s","rationale":"r"}"#;
            assert!(serde_json::from_str::<ProposalPayload>(bad_prop).is_err());
        }
    }
    Ok(())
}

fn make_signal(
    source: SignalSource,
    stratum: WorkStratum,
    status: ClaimStatus,
    parents: CausalParents,
    body: SignalBody,
) -> Result<SignalEvent, SignalEventError> {
    let Ok(oid) = sample_oid() else {
        return Err(SignalEventError::UnsupportedFormatVersion(UnsupportedFormatVersion {
            found: 0,
        }));
    };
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

#[test]
fn signal_event_validates_observation_and_ruling_invariants() -> Result<(), String> {
    for &kind in SignalBodyKind::members() {
        assert_eq!(SignalBodyKind::parse(kind.as_str()), Ok(kind));
    }

    let parent_id = ev_id(1, 1)?;
    let crates = AffectedCrates::try_new(vec![sample_crate("symbiote-babl")?])
        .map_err(|e| format!("{e:?}"))?;
    let tags = LinkedTags::try_new(vec![sample_tag("@BABL-04")?]).map_err(|e| format!("{e:?}"))?;
    let parents = CausalParents::try_new(vec![parent_id]).map_err(|e| format!("{e:?}"))?;
    let oid = sample_oid()?;

    let obs_body = SignalBody::Observation(ObservationPayload {
        summary: sample_summary("obs")?,
        target_layer: None,
        witness: None,
    });
    assert_eq!(obs_body.kind(), SignalBodyKind::Observation);
    assert_eq!(obs_body.human_verdict(), None);

    let obs_event = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::DstSweep,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Observed,
        commit_oid: oid.clone(),
        affected_crates: crates.clone(),
        linked_tags: tags.clone(),
        causal_parents: CausalParents::empty(),
        body: obs_body.clone(),
    });
    assert!(obs_event.is_ok());
    if let Ok(ev) = obs_event {
        assert_eq!(ev.format_version(), FormatVersion::V1);
        assert_eq!(ev.source(), SignalSource::DstSweep);
        assert_eq!(ev.stratum(), WorkStratum::L2);
        assert_eq!(ev.status(), ClaimStatus::Observed);
        assert_eq!(ev.commit_oid(), &oid);
        assert_eq!(ev.affected_crates(), &crates);
        assert_eq!(ev.linked_tags(), &tags);
        assert!(ev.causal_parents().is_empty());
        assert_eq!(ev.causes(), []);
        assert_eq!(ev.body(), &obs_body);
    }

    assert_eq!(
        make_signal(
            SignalSource::SoftLimit,
            WorkStratum::L1,
            ClaimStatus::Accepted,
            CausalParents::empty(),
            obs_body.clone(),
        ),
        Err(SignalEventError::UnauthorizedSourceStatus {
            signal_source: SignalSource::SoftLimit,
            status: ClaimStatus::Accepted,
        })
    );
    assert_eq!(
        make_signal(
            SignalSource::DstSweep,
            WorkStratum::L2,
            ClaimStatus::Proposed,
            CausalParents::empty(),
            obs_body,
        ),
        Err(SignalEventError::IncompatibleBodyStatus {
            body: SignalBodyKind::Observation,
            status: ClaimStatus::Proposed,
        })
    );

    let deferred_ruling = SignalBody::HumanRuling(HumanRulingPayload {
        target_event: parent_id,
        verdict: HumanVerdict::Deferred,
        rationale: sample_rationale("defer")?,
        trade_off: None,
        rule_transitions: Some(RuleTransitions::empty()),
    });
    assert_eq!(deferred_ruling.kind(), SignalBodyKind::HumanRuling);
    assert_eq!(deferred_ruling.human_verdict(), Some(HumanVerdict::Deferred));
    assert_eq!(
        make_signal(
            SignalSource::StaticVerify,
            WorkStratum::L3,
            ClaimStatus::Proposed,
            parents,
            deferred_ruling.clone(),
        ),
        Err(SignalEventError::HumanRulingRequiresHumanSource { found: SignalSource::StaticVerify })
    );
    assert_eq!(
        make_signal(
            SignalSource::HumanRuling,
            WorkStratum::L3,
            ClaimStatus::Proposed,
            CausalParents::empty(),
            deferred_ruling,
        ),
        Err(SignalEventError::MissingRulingParent { target_event: parent_id })
    );
    Ok(())
}

#[test]
fn signal_event_validates_tension_proposal_and_format_version_wire() -> Result<(), String> {
    let parent_id = ev_id(1, 1)?;
    let crates = AffectedCrates::try_new(vec![sample_crate("symbiote-babl")?])
        .map_err(|e| format!("{e:?}"))?;
    let tags = LinkedTags::try_new(vec![sample_tag("@BABL-04")?]).map_err(|e| format!("{e:?}"))?;
    let parents = CausalParents::try_new(vec![parent_id]).map_err(|e| format!("{e:?}"))?;
    let oid = sample_oid()?;

    let tension = PreferenceTension::try_new(
        sample_rule("r:1")?,
        sample_rule("r:2")?,
        WorkStratum::L4,
        sample_rationale("tension")?,
    )
    .map_err(|e| format!("{e:?}"))?;
    let tension_body = SignalBody::PreferenceTension(tension);
    assert_eq!(tension_body.kind(), SignalBodyKind::PreferenceTension);
    assert_eq!(tension_body.human_verdict(), None);
    assert_eq!(
        make_signal(
            SignalSource::CrossReview,
            WorkStratum::L2,
            ClaimStatus::Contested,
            CausalParents::empty(),
            tension_body.clone(),
        ),
        Err(SignalEventError::TensionStratumMismatch {
            signal_stratum: WorkStratum::L2,
            body_stratum: WorkStratum::L4,
        })
    );
    assert!(
        make_signal(
            SignalSource::CrossReview,
            WorkStratum::L4,
            ClaimStatus::Contested,
            CausalParents::empty(),
            tension_body,
        )
        .is_ok()
    );

    let prop_body = SignalBody::Proposal(
        ProposalPayload::try_new(
            sample_rule("r:prop")?,
            PreventionLayer::BoundaryProof,
            None,
            sample_summary("add proof")?,
            sample_rationale("stronger")?,
            None,
        )
        .map_err(|e| format!("{e:?}"))?,
    );
    assert_eq!(prop_body.kind(), SignalBodyKind::Proposal);
    assert_eq!(prop_body.human_verdict(), None);
    assert!(
        SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Proposed,
            commit_oid: oid,
            affected_crates: crates,
            linked_tags: tags,
            causal_parents: parents.clone(),
            body: prop_body,
        })
        .is_ok()
    );

    let ruling_transitions = RuleTransitions::try_new(vec![RuleTransition {
        rule_id: sample_rule("r:old")?,
        target: RuleTransitionKind::Superseded,
    }])
    .map_err(|e| format!("{e:?}"))?;
    let ruling_event = make_signal(
        SignalSource::HumanRuling,
        WorkStratum::L4,
        ClaimStatus::Accepted,
        parents,
        SignalBody::HumanRuling(HumanRulingPayload {
            target_event: parent_id,
            verdict: HumanVerdict::Accepted,
            rationale: sample_rationale("accepted")?,
            trade_off: None,
            rule_transitions: Some(ruling_transitions),
        }),
    );
    assert!(ruling_event.is_ok());
    #[cfg(feature = "serde")]
    if let Ok(ev) = ruling_event {
        let raw = serde_json::to_string(&ev).map_err(|e| format!("{e:?}"))?;
        assert_eq!(serde_json::from_str::<SignalEvent>(&raw).ok(), Some(ev));
        for bad in ["\"format_version\":2", "\"format_version\":0"] {
            assert!(
                serde_json::from_str::<SignalEvent>(&raw.replacen("\"format_version\":1", bad, 1))
                    .is_err()
            );
        }
    }
    let err_wrap: SignalEventError = UnsupportedFormatVersion { found: 2 }.into();
    assert!(format!("{err_wrap}").contains('2'));
    assert!(CausalParents::try_new(Vec::new()).is_ok());
    Ok(())
}

mod rule_transition_kind {
    use super::*;

    mod target_status {
        use super::*;

        #[test]
        fn maps_each_kind_to_its_terminal_preference_status() {
            assert_eq!(
                RuleTransitionKind::Superseded.target_status(),
                PreferenceStatus::Superseded
            );
            assert_eq!(RuleTransitionKind::Retired.target_status(), PreferenceStatus::Retired);
            for &kind in RuleTransitionKind::members() {
                assert_eq!(RuleTransitionKind::parse(kind.as_str()), Ok(kind));
                assert!(kind.target_status().is_terminal());
                assert!(!kind.target_status().is_active());
            }
        }
    }

    mod for_retirement_gate {
        use super::*;

        #[test]
        fn selects_retired_only_when_gate_is_satisfied() {
            assert_eq!(
                RuleTransitionKind::for_retirement_gate(None),
                RuleTransitionKind::Superseded
            );
            for &status in RetirementGateStatus::members() {
                let expected = if status == RetirementGateStatus::Satisfied {
                    RuleTransitionKind::Retired
                } else {
                    RuleTransitionKind::Superseded
                };
                assert_eq!(RuleTransitionKind::for_retirement_gate(Some(status)), expected);
            }
        }
    }
}

mod rule_transitions {
    use super::*;

    mod empty {
        use super::*;

        #[test]
        fn constructs_empty_list_matching_default() {
            let empty = RuleTransitions::empty();
            assert!(empty.is_empty());
            assert_eq!(empty.len(), 0);
            assert_eq!(empty.as_slice(), []);
            assert_eq!(RuleTransitions::default(), empty);
        }
    }

    mod try_new {
        use super::*;

        #[test]
        fn enforces_capacity_and_distinct_rule_ids_across_targets() -> Result<(), String> {
            let r1 = sample_rule("r:1")?;
            let r2 = sample_rule("r:2")?;
            let t1 = RuleTransition { rule_id: r1.clone(), target: RuleTransitionKind::Superseded };
            let t2 = RuleTransition { rule_id: r2, target: RuleTransitionKind::Retired };
            let list = RuleTransitions::try_new(vec![t1.clone(), t2.clone()])
                .map_err(|e| format!("{e:?}"))?;
            assert_eq!(list.len(), 2);
            assert!(!list.is_empty());
            assert_eq!(list.as_slice(), &[t1.clone(), t2]);
            assert_eq!(list.clone(), list);

            // Duplicate rule_id even with conflicting target kind fails closed.
            let conflict = RuleTransition { rule_id: r1, target: RuleTransitionKind::Retired };
            assert_eq!(
                RuleTransitions::try_new(vec![t1, conflict]),
                Err(BoundedListError::DuplicateElement { index: 1 })
            );

            // Overflow beyond MAX_RULE_TRANSITIONS fails closed.
            let mut too_many = Vec::with_capacity(MAX_RULE_TRANSITIONS + 1);
            for idx in 0..=MAX_RULE_TRANSITIONS {
                too_many.push(RuleTransition {
                    rule_id: sample_rule(&format!("r:{idx}"))?,
                    target: RuleTransitionKind::Superseded,
                });
            }
            assert_eq!(
                RuleTransitions::try_new(too_many),
                Err(BoundedListError::TooManyElements {
                    found: MAX_RULE_TRANSITIONS + 1,
                    max: MAX_RULE_TRANSITIONS,
                })
            );

            #[cfg(feature = "serde")]
            {
                let json = serde_json::to_string(&list).map_err(|e| format!("{e:?}"))?;
                assert_eq!(serde_json::from_str::<RuleTransitions>(&json).ok(), Some(list));
                assert!(
                    serde_json::from_str::<RuleTransitions>(
                        r#"[{"rule_id":"r:1","target":"superseded"},{"rule_id":"r:1","target":"retired"}]"#
                    )
                    .is_err()
                );
                assert!(
                    serde_json::from_str::<RuleTransitions>(
                        r#"[{"rule_id":"r:1","target":"superseded","extra":1}]"#
                    )
                    .is_err()
                );
                assert!(serde_json::from_str::<RuleTransitions>("42").is_err());
            }
            Ok(())
        }
    }

    mod as_slice {
        use super::*;

        #[test]
        fn returns_validated_transition_slice() -> Result<(), String> {
            let t = RuleTransition {
                rule_id: sample_rule("r:a")?,
                target: RuleTransitionKind::Retired,
            };
            let list = RuleTransitions::try_new(vec![t.clone()]).map_err(|e| format!("{e:?}"))?;
            assert_eq!(list.as_slice(), &[t]);
            Ok(())
        }
    }

    mod len {
        use super::*;

        #[test]
        fn returns_exact_element_count() -> Result<(), String> {
            assert_eq!(RuleTransitions::empty().len(), 0);
            let t = RuleTransition {
                rule_id: sample_rule("r:a")?,
                target: RuleTransitionKind::Superseded,
            };
            let list = RuleTransitions::try_new(vec![t]).map_err(|e| format!("{e:?}"))?;
            assert_eq!(list.len(), 1);
            Ok(())
        }
    }

    mod is_empty {
        use super::*;

        #[test]
        fn returns_true_only_for_zero_length_list() -> Result<(), String> {
            assert!(RuleTransitions::empty().is_empty());
            let t = RuleTransition {
                rule_id: sample_rule("r:a")?,
                target: RuleTransitionKind::Superseded,
            };
            let list = RuleTransitions::try_new(vec![t]).map_err(|e| format!("{e:?}"))?;
            assert!(!list.is_empty());
            Ok(())
        }
    }

    mod target_for_rule {
        use super::*;

        #[test]
        fn returns_unique_target_for_matching_rule_or_none() -> Result<(), String> {
            let r_a = sample_rule("r:a")?;
            let r_b = sample_rule("r:b")?;
            let r_c = sample_rule("r:c")?;
            assert_eq!(RuleTransitions::empty().target_for_rule(&r_a), None);

            let list = RuleTransitions::try_new(vec![
                RuleTransition { rule_id: r_a.clone(), target: RuleTransitionKind::Superseded },
                RuleTransition { rule_id: r_b.clone(), target: RuleTransitionKind::Retired },
            ])
            .map_err(|e| format!("{e:?}"))?;
            assert_eq!(list.target_for_rule(&r_a), Some(RuleTransitionKind::Superseded));
            assert_eq!(list.target_for_rule(&r_b), Some(RuleTransitionKind::Retired));
            assert_eq!(list.target_for_rule(&r_c), None);
            Ok(())
        }
    }
}

mod signal_event {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn enforces_cross_field_and_ruling_rule_transitions_invariants() -> Result<(), String> {
            signal_event_validates_observation_and_ruling_invariants()?;
            signal_event_validates_tension_proposal_and_format_version_wire()?;

            let parent_id = ev_id(1, 1)?;
            let parents = CausalParents::try_new(vec![parent_id]).map_err(|e| format!("{e:?}"))?;
            let r_win = sample_rule("r:win")?;
            let r_yield = sample_rule("r:yield")?;
            let r_old = sample_rule("r:old")?;
            let study = TradeOffCaseStudy::try_new(
                r_win.clone(),
                r_yield.clone(),
                WorkStratum::L2,
                sample_rationale("win prevails")?,
                sample_rationale("ctx")?,
            )
            .map_err(|e| format!("{e:?}"))?;
            let non_empty = RuleTransitions::try_new(vec![RuleTransition {
                rule_id: r_old.clone(),
                target: RuleTransitionKind::Superseded,
            }])
            .map_err(|e| format!("{e:?}"))?;

            for &verdict in HumanVerdict::members() {
                let status = verdict.resulting_claim_status();
                for transitions in [None, Some(RuleTransitions::empty())] {
                    assert!(
                        make_signal(
                            SignalSource::HumanRuling,
                            WorkStratum::L2,
                            status,
                            parents.clone(),
                            SignalBody::HumanRuling(HumanRulingPayload {
                                target_event: parent_id,
                                verdict,
                                rationale: sample_rationale("ok")?,
                                trade_off: Some(study.clone()),
                                rule_transitions: transitions,
                            }),
                        )
                        .is_ok()
                    );
                }

                let res = make_signal(
                    SignalSource::HumanRuling,
                    WorkStratum::L2,
                    status,
                    parents.clone(),
                    SignalBody::HumanRuling(HumanRulingPayload {
                        target_event: parent_id,
                        verdict,
                        rationale: sample_rationale("with transition")?,
                        trade_off: None,
                        rule_transitions: Some(non_empty.clone()),
                    }),
                );
                if matches!(
                    verdict,
                    HumanVerdict::Accepted | HumanVerdict::Modified | HumanVerdict::Superseded
                ) {
                    assert!(res.is_ok());
                } else {
                    assert_eq!(res, Err(SignalEventError::UnauthorizedRuleTransitions { verdict }));
                }
            }
            assert_trade_off_winner_contradiction_rejected(
                parent_id, &parents, &study, &r_win, &r_yield, &r_old,
            )
        }

        fn assert_trade_off_winner_contradiction_rejected(
            parent_id: EventId,
            parents: &CausalParents,
            study: &TradeOffCaseStudy,
            r_win: &RuleId,
            r_yield: &RuleId,
            r_old: &RuleId,
        ) -> Result<(), String> {
            // Transitioning the yielding rule or an unrelated rule alongside a trade-off succeeds.
            for target in [RuleTransitionKind::Superseded, RuleTransitionKind::Retired] {
                for rule_id in [r_yield, r_old] {
                    let transitions = RuleTransitions::try_new(vec![RuleTransition {
                        rule_id: rule_id.clone(),
                        target,
                    }])
                    .map_err(|e| format!("{e:?}"))?;
                    assert!(
                        make_signal(
                            SignalSource::HumanRuling,
                            WorkStratum::L2,
                            ClaimStatus::Accepted,
                            parents.clone(),
                            SignalBody::HumanRuling(HumanRulingPayload {
                                target_event: parent_id,
                                verdict: HumanVerdict::Accepted,
                                rationale: sample_rationale("non-contradictory")?,
                                trade_off: Some(study.clone()),
                                rule_transitions: Some(transitions),
                            }),
                        )
                        .is_ok()
                    );
                }

                // Transitioning the trade-off winner fails closed with ContradictoryRuleTransition.
                let bad_transitions = RuleTransitions::try_new(vec![
                    RuleTransition {
                        rule_id: r_old.clone(),
                        target: RuleTransitionKind::Superseded,
                    },
                    RuleTransition { rule_id: r_win.clone(), target },
                ])
                .map_err(|e| format!("{e:?}"))?;
                assert_eq!(
                    make_signal(
                        SignalSource::HumanRuling,
                        WorkStratum::L2,
                        ClaimStatus::Accepted,
                        parents.clone(),
                        SignalBody::HumanRuling(HumanRulingPayload {
                            target_event: parent_id,
                            verdict: HumanVerdict::Accepted,
                            rationale: sample_rationale("contradictory")?,
                            trade_off: Some(study.clone()),
                            rule_transitions: Some(bad_transitions),
                        }),
                    ),
                    Err(SignalEventError::ContradictoryRuleTransition {
                        rule_id: r_win.clone(),
                        target,
                    })
                );
            }
            Ok(())
        }
    }
}
