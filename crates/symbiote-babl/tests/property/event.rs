use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use proptest::prelude::*;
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

fn ev_id(producer: u16, seq: u64) -> Result<EventId, TestCaseError> {
    EventId::try_new(producer, seq).map_err(|e| TestCaseError::fail(format!("{e:?}")))
}

proptest! {
    #[test]
    fn bounded_unique_list_accepts_unique_within_cap_and_rejects_overflow_or_dups(
        xs in prop::collection::vec(0u8..20, 0..=4),
    ) {
        let empty = BoundedUniqueList::<u8, 3>::default();
        prop_assert!(empty.is_empty());
        prop_assert_eq!(empty.len(), 0);
        prop_assert!(empty.as_slice().is_empty());

        let has_dup = xs.iter().enumerate().any(|(i, x)| xs[..i].contains(x));
        let res = BoundedUniqueList::<u8, 3>::try_new(xs.clone());
        if xs.len() > 3 {
            let err = BoundedListError::TooManyElements { found: xs.len(), max: 3 };
            prop_assert_eq!(res, Err(err));
            prop_assert_eq!(
                format!("{err}"),
                format!("bounded list length {} exceeds maximum 3", xs.len())
            );
        } else if has_dup {
            let is_dup = matches!(res, Err(BoundedListError::DuplicateElement { .. }));
            prop_assert!(is_dup);
            if let Err(err @ BoundedListError::DuplicateElement { index }) = res {
                prop_assert_eq!(
                    format!("{err}"),
                    format!("bounded list contains duplicate element at index {index}")
                );
            }
        } else {
            prop_assert!(res.is_ok());
            if let Ok(list) = res {
                prop_assert_eq!(list.len(), xs.len());
                prop_assert_eq!(list.is_empty(), xs.is_empty());
                prop_assert_eq!(list.as_slice(), xs.as_slice());
                for x in &xs {
                    prop_assert!(list.contains(x));
                }
                #[cfg(feature = "serde")]
                {
                    let json = serde_json::to_string(&list);
                    prop_assert!(json.is_ok());
                    if let Ok(raw) = json {
                        prop_assert_eq!(
                            serde_json::from_str::<BoundedUniqueList<u8, 3>>(&raw).ok(),
                            Some(list)
                        );
                    }
                    prop_assert!(serde_json::from_str::<BoundedUniqueList<u8, 3>>("[1,1]").is_err());
                    prop_assert!(serde_json::from_str::<BoundedUniqueList<u8, 3>>("42").is_err());
                }
            }
        }
    }

    #[test]
    fn witnesses_tensions_trade_offs_and_proposals_enforce_distinctness_and_ladder_laws(
        seed in any::<u64>(),
        pre_caught in any::<bool>(),
        post_fps in 0u32..4,
        stratum in prop::sample::select(WorkStratum::members()),
        target_layer in prop::sample::select(PreventionLayer::members()),
        older_layer in prop::sample::select(PreventionLayer::members()),
        a_tag in "[a-z]{2,6}",
        b_tag in "[a-z]{2,6}",
    ) {
        let oid = GitOid::try_new("0123456789abcdef".repeat(4));
        let tag = RequirementTag::parse("@BABL-05");
        let cname = CrateName::try_new(String::from("symbiote-babl"));
        let digest = ArtifactDigest::try_new(format!("sha256:{}", "b".repeat(64)));
        let mutant = MutantSpec::try_new(String::from("src/lib.rs:1:1 mut"));
        let r_a = RuleId::try_new(format!("ra:{a_tag}"));
        let r_b = RuleId::try_new(format!("rb:{b_tag}"));
        let summary = SignalSummary::try_new(String::from("prop summary"));
        let why = RationaleText::try_new(String::from("prop why"));
        let ctx = RationaleText::try_new(String::from("prop ctx"));

        if let (
            Ok(oid),
            Ok(tag),
            Ok(cname),
            Ok(digest),
            Ok(mutant),
            Ok(r_a),
            Ok(r_b),
            Ok(summary),
            Ok(why),
            Ok(ctx),
        ) = (oid, tag, cname, digest, mutant, r_a, r_b, summary, why, ctx)
        {
            let w_dst = ReproWitness::DstSeed { seed, scenario: tag, artifact_digest: Some(digest.clone()) };
            let w_mut = ReproWitness::SurvivingMutant { mutant, target_crate: cname, artifact_digest: None };
            let w_art = ReproWitness::ArtifactEvidence { digest };
            let w_bt = ReproWitness::HistoricalBacktest {
                fix_commit: oid,
                pre_fix_caught: pre_caught,
                post_fix_false_positives: post_fps,
                detector_rule: r_a.clone(),
            };
            prop_assert!(!w_dst.is_clean_backtest_catch());
            prop_assert!(!w_mut.is_clean_backtest_catch());
            prop_assert!(!w_art.is_clean_backtest_catch());
            prop_assert_eq!(w_bt.is_clean_backtest_catch(), pre_caught && post_fps == 0);

            // PreferenceTension rejects identical rules and round-trips distinct rules
            prop_assert_eq!(
                PreferenceTension::try_new(r_a.clone(), r_a.clone(), stratum, ctx.clone()),
                Err(PreferenceTensionError::IdenticalRules)
            );
            let ten = PreferenceTension::try_new(r_a.clone(), r_b.clone(), stratum, ctx.clone());
            prop_assert!(ten.is_ok());
            if let Ok(t) = ten {
                prop_assert_eq!(t.first_rule(), &r_a);
                prop_assert_eq!(t.second_rule(), &r_b);
                prop_assert_eq!(t.stratum(), stratum);
                prop_assert_eq!(t.context(), &ctx);
                #[cfg(feature = "serde")]
                {
                    let enc = serde_json::to_string(&t);
                    prop_assert!(enc.is_ok());
                    if let Ok(raw) = enc {
                        prop_assert_eq!(serde_json::from_str::<PreferenceTension>(&raw).ok(), Some(t));
                    }
                    let dup = r#"{"first_rule":"same","second_rule":"same","stratum":"L4","context":"c"}"#;
                    prop_assert!(serde_json::from_str::<PreferenceTension>(dup).is_err());
                }
            }

            // TradeOffCaseStudy rejects identical rules and round-trips distinct rules
            prop_assert_eq!(
                TradeOffCaseStudy::try_new(r_a.clone(), r_a.clone(), stratum, why.clone(), ctx.clone()),
                Err(TradeOffCaseStudyError::IdenticalRules)
            );
            let st = TradeOffCaseStudy::try_new(r_a.clone(), r_b.clone(), stratum, why.clone(), ctx.clone());
            prop_assert!(st.is_ok());
            if let Ok(s) = st {
                prop_assert_eq!(s.winning_rule(), &r_a);
                prop_assert_eq!(s.yielding_rule(), &r_b);
                prop_assert_eq!(s.stratum(), stratum);
                prop_assert_eq!(s.why(), &why);
                prop_assert_eq!(s.context(), &ctx);
                #[cfg(feature = "serde")]
                {
                    let enc = serde_json::to_string(&s);
                    prop_assert!(enc.is_ok());
                    if let Ok(raw) = enc {
                        prop_assert_eq!(serde_json::from_str::<TradeOffCaseStudy>(&raw).ok(), Some(s));
                    }
                    let dup = r#"{"winning_rule":"same","yielding_rule":"same","stratum":"L4","why":"w","context":"c"}"#;
                    prop_assert!(serde_json::from_str::<TradeOffCaseStudy>(dup).is_err());
                }
            }

            // ProposalPayload enforces non-regressing prevention-layer supersession
            let prop_res = ProposalPayload::try_new(
                r_a.clone(),
                target_layer,
                Some(older_layer),
                summary.clone(),
                why.clone(),
                Some(w_bt.clone()),
            );
            if target_layer.can_supersede(older_layer) {
                prop_assert!(prop_res.is_ok());
                if let Ok(p) = prop_res {
                    prop_assert_eq!(p.rule_id(), &r_a);
                    prop_assert_eq!(p.target_layer(), target_layer);
                    prop_assert_eq!(p.supersedes_layer(), Some(older_layer));
                    prop_assert_eq!(p.summary(), &summary);
                    prop_assert_eq!(p.rationale(), &why);
                    prop_assert_eq!(p.witness(), Some(&w_bt));
                    #[cfg(feature = "serde")]
                    {
                        let enc = serde_json::to_string(&p);
                        prop_assert!(enc.is_ok());
                        if let Ok(raw) = enc {
                            prop_assert_eq!(serde_json::from_str::<ProposalPayload>(&raw).ok(), Some(p));
                        }
                    }
                }
            } else {
                prop_assert_eq!(
                    prop_res,
                    Err(ProposalPayloadError::RegressesPreventionLayer {
                        target: target_layer,
                        older: older_layer,
                    })
                );
            }
            #[cfg(feature = "serde")]
            {
                let reg = r#"{"rule_id":"r:1","target_layer":"guidance","supersedes_layer":"type_shape","summary":"s","rationale":"r"}"#;
                prop_assert!(serde_json::from_str::<ProposalPayload>(reg).is_err());
            }
        }
    }

    #[test]
    fn signal_event_cross_field_validation_and_wire_format_version_enforced(
        verdict in prop::sample::select(HumanVerdict::members()),
        stratum in prop::sample::select(WorkStratum::members()),
        bad_ver in prop_oneof![
            Just(0u8),
            Just(FormatVersion::CURRENT.as_inner().get() + 1),
            (FormatVersion::CURRENT.as_inner().get() + 1)..=u8::MAX,
        ],
    ) {
        for &kind in SignalBodyKind::members() {
            prop_assert_eq!(SignalBodyKind::parse(kind.as_str()), Ok(kind));
        }

        let oid = GitOid::try_new("a".repeat(40));
        let cname = CrateName::try_new(String::from("symbiote-babl"));
        let tag = RequirementTag::parse("@BABL-04");
        let r1 = RuleId::try_new(String::from("r:one"));
        let r2 = RuleId::try_new(String::from("r:two"));
        let summary = SignalSummary::try_new(String::from("sum"));
        let rationale = RationaleText::try_new(String::from("rat"));
        let parent = ev_id(1, 1)?;

        if let (Ok(oid), Ok(cname), Ok(tag), Ok(r1), Ok(r2), Ok(summary), Ok(rationale)) =
            (oid, cname, tag, r1, r2, summary, rationale)
        {
            let crates = AffectedCrates::try_new(vec![cname]).ok().unwrap_or_default();
            let tags = LinkedTags::try_new(vec![tag]).ok().unwrap_or_default();
            let parents = CausalParents::try_new(vec![parent]).ok().unwrap_or_default();

            // 1) Valid observation + unauthorized status + incompatible body
            let obs_body = SignalBody::Observation(ObservationPayload {
                summary: summary.clone(),
                target_layer: None,
                witness: None,
            });
            prop_assert_eq!(obs_body.kind(), SignalBodyKind::Observation);
            prop_assert_eq!(obs_body.human_verdict(), None);
            let obs_ok = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::DstSweep,
                stratum,
                status: ClaimStatus::Observed,
                commit_oid: oid.clone(),
                affected_crates: crates.clone(),
                linked_tags: tags.clone(),
                causal_parents: CausalParents::empty(),
                body: obs_body.clone(),
            });
            prop_assert!(obs_ok.is_ok());
            if let Ok(ev) = obs_ok {
                prop_assert_eq!(ev.format_version(), FormatVersion::V1);
                prop_assert_eq!(ev.source(), SignalSource::DstSweep);
                prop_assert_eq!(ev.stratum(), stratum);
                prop_assert_eq!(ev.status(), ClaimStatus::Observed);
                prop_assert_eq!(ev.commit_oid(), &oid);
                prop_assert_eq!(ev.affected_crates(), &crates);
                prop_assert_eq!(ev.linked_tags(), &tags);
                prop_assert!(ev.causal_parents().is_empty());
                prop_assert!(ev.causes().is_empty());
                prop_assert_eq!(ev.body(), &obs_body);
            }

            prop_assert_eq!(
                SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::DstSweep,
                    stratum,
                    status: ClaimStatus::Accepted,
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: obs_body.clone(),
                }),
                Err(SignalEventError::UnauthorizedSourceStatus {
                    signal_source: SignalSource::DstSweep,
                    status: ClaimStatus::Accepted,
                })
            );
            prop_assert_eq!(
                SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::DstSweep,
                    stratum,
                    status: ClaimStatus::Proposed,
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: obs_body,
                }),
                Err(SignalEventError::IncompatibleBodyStatus {
                    body: SignalBodyKind::Observation,
                    status: ClaimStatus::Proposed,
                })
            );

            // 2) Proposal body
            if let Ok(prop_payload) = ProposalPayload::try_new(
                r1.clone(),
                PreventionLayer::TypeShape,
                None,
                summary,
                rationale.clone(),
                None,
            ) {
                let prop_body = SignalBody::Proposal(prop_payload);
                prop_assert_eq!(prop_body.kind(), SignalBodyKind::Proposal);
                prop_assert_eq!(prop_body.human_verdict(), None);
                let prop_ok = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::StaticVerify,
                    stratum,
                    status: ClaimStatus::Proposed,
                    commit_oid: oid.clone(),
                    affected_crates: crates,
                    linked_tags: tags,
                    causal_parents: parents.clone(),
                    body: prop_body,
                })
                .is_ok();
                prop_assert!(prop_ok);
            }

            // 3) PreferenceTension matching vs mismatched stratum
            let other_stratum = if stratum == WorkStratum::L4 { WorkStratum::L1 } else { WorkStratum::L4 };
            if let Ok(tension) = PreferenceTension::try_new(r1, r2, stratum, rationale.clone()) {
                let t_body = SignalBody::PreferenceTension(tension);
                prop_assert_eq!(t_body.kind(), SignalBodyKind::PreferenceTension);
                prop_assert_eq!(t_body.human_verdict(), None);
                prop_assert_eq!(
                    SignalEvent::try_new(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::CrossReview,
                        stratum: other_stratum,
                        status: ClaimStatus::Contested,
                        commit_oid: oid.clone(),
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: CausalParents::empty(),
                        body: t_body.clone(),
                    }),
                    Err(SignalEventError::TensionStratumMismatch {
                        signal_stratum: other_stratum,
                        body_stratum: stratum,
                    })
                );
                let ten_ok = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::CrossReview,
                    stratum,
                    status: ClaimStatus::Contested,
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: t_body,
                })
                .is_ok();
                prop_assert!(ten_ok);
            }

            // 4) HumanRuling: non-human source rejected, missing parent rejected, valid round-trips & rejects bad format_version
            let r_body = SignalBody::HumanRuling(HumanRulingPayload {
                target_event: parent,
                verdict,
                rationale: rationale.clone(),
                trade_off: None,
                rule_transitions: Some(RuleTransitions::empty()),
            });
            prop_assert_eq!(r_body.kind(), SignalBodyKind::HumanRuling);
            prop_assert_eq!(r_body.human_verdict(), Some(verdict));

            let defer_body = SignalBody::HumanRuling(HumanRulingPayload {
                target_event: parent,
                verdict: HumanVerdict::Deferred,
                rationale,
                trade_off: None,
                rule_transitions: None,
            });
            prop_assert_eq!(
                SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::StaticVerify,
                    stratum,
                    status: ClaimStatus::Proposed,
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: parents.clone(),
                    body: defer_body,
                }),
                Err(SignalEventError::HumanRulingRequiresHumanSource {
                    found: SignalSource::StaticVerify,
                })
            );

            prop_assert_eq!(
                SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::HumanRuling,
                    stratum,
                    status: verdict.resulting_claim_status(),
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: r_body.clone(),
                }),
                Err(SignalEventError::MissingRulingParent { target_event: parent })
            );

            let valid_ruling = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::HumanRuling,
                stratum,
                status: verdict.resulting_claim_status(),
                commit_oid: oid,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: parents,
                body: r_body,
            });
            prop_assert!(valid_ruling.is_ok());
            #[cfg(feature = "serde")]
            if let Ok(ev) = valid_ruling {
                let encoded = serde_json::to_string(&ev);
                prop_assert!(encoded.is_ok());
                if let Ok(raw) = encoded {
                    prop_assert_eq!(serde_json::from_str::<SignalEvent>(&raw).ok(), Some(ev));
                    let current = FormatVersion::CURRENT.as_inner().get();
                    let current_field = format!("\"format_version\":{current}");
                    for ver in [bad_ver, current + 1] {
                        let bad_ver_field = format!("\"format_version\":{ver}");
                        let tampered = raw.replacen(&current_field, &bad_ver_field, 1);
                        prop_assert!(serde_json::from_str::<SignalEvent>(&tampered).is_err());
                    }
                }
            }
            let err_from: SignalEventError = UnsupportedFormatVersion { found: bad_ver }.into();
            prop_assert!(matches!(err_from, SignalEventError::UnsupportedFormatVersion(_)));
            let empty_ids: Vec<EventId> = Vec::new();
            prop_assert!(CausalParents::try_new(empty_ids).is_ok());
        }
    }
}

mod bounded_unique_list {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn enforces_capacity_and_first_duplicate_index(
                xs in prop::collection::vec(0u8..8, 0..=5),
            ) {
                let first_dup = xs
                    .iter()
                    .enumerate()
                    .find_map(|(i, x)| xs[..i].contains(x).then_some(i));
                let res = BoundedUniqueList::<u8, 3>::try_new(xs.clone());
                if xs.len() > 3 {
                    prop_assert_eq!(
                        res,
                        Err(BoundedListError::TooManyElements { found: xs.len(), max: 3 })
                    );
                } else if let Some(index) = first_dup {
                    prop_assert_eq!(res, Err(BoundedListError::DuplicateElement { index }));
                } else {
                    prop_assert!(res.is_ok());
                    if let Ok(list) = res {
                        prop_assert_eq!(list.as_slice(), xs.as_slice());
                    }
                }
            }
        }
    }

    mod as_slice {
        use super::*;

        proptest! {
            #[test]
            fn returns_slice_matching_distinct_input(
                xs in prop::collection::btree_set(0u8..32, 0..=3),
            ) {
                let vec_xs: Vec<u8> = xs.into_iter().collect();
                let list = BoundedUniqueList::<u8, 3>::try_new(vec_xs.clone());
                prop_assert!(list.is_ok());
                if let Ok(list) = list {
                    prop_assert_eq!(list.as_slice(), vec_xs.as_slice());
                }
            }
        }
    }

    mod contains {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_slice_membership(
                xs in prop::collection::btree_set(0u8..16, 0..=3),
                needle in 0u8..16,
            ) {
                let vec_xs: Vec<u8> = xs.into_iter().collect();
                let list = BoundedUniqueList::<u8, 3>::try_new(vec_xs.clone());
                prop_assert!(list.is_ok());
                if let Ok(list) = list {
                    prop_assert_eq!(list.contains(&needle), vec_xs.contains(&needle));
                }
            }
        }
    }
}

mod bounded_list_error {
    use super::*;

    mod display {
        use super::*;

        mod fmt {
            use super::*;

            proptest! {
                #[test]
                fn renders_exact_messages_for_both_variants(
                    found in 1usize..64,
                    max in 0usize..64,
                    index in 0usize..64,
                ) {
                    let too_many = BoundedListError::TooManyElements { found, max };
                    prop_assert_eq!(
                        format!("{too_many}"),
                        format!("bounded list length {found} exceeds maximum {max}")
                    );
                    let dup = BoundedListError::DuplicateElement { index };
                    prop_assert_eq!(
                        format!("{dup}"),
                        format!("bounded list contains duplicate element at index {index}")
                    );
                }
            }
        }
    }
}

mod rule_transition_kind {
    use super::*;

    mod target_status {
        use super::*;

        proptest! {
            #[test]
            fn maps_every_variant_to_terminal_status(
                kind in prop::sample::select(RuleTransitionKind::members()),
            ) {
                prop_assert_eq!(RuleTransitionKind::parse(kind.as_str()), Ok(kind));
                let status = kind.target_status();
                prop_assert!(status.is_terminal());
                prop_assert!(!status.is_active());
                let expected = match kind {
                    RuleTransitionKind::Superseded => PreferenceStatus::Superseded,
                    RuleTransitionKind::Retired => PreferenceStatus::Retired,
                };
                prop_assert_eq!(status, expected);
            }
        }
    }

    mod for_retirement_gate {
        use super::*;

        proptest! {
            #[test]
            fn returns_retired_iff_gate_is_satisfied(
                gate in prop::option::of(prop::sample::select(RetirementGateStatus::members())),
            ) {
                let kind = RuleTransitionKind::for_retirement_gate(gate);
                let expected = if gate == Some(RetirementGateStatus::Satisfied) {
                    RuleTransitionKind::Retired
                } else {
                    RuleTransitionKind::Superseded
                };
                prop_assert_eq!(kind, expected);
            }
        }
    }
}

mod rule_transitions {
    use super::*;

    fn mk_transition(id_num: u8, retire: bool) -> Result<RuleTransition, TestCaseError> {
        let rule_id = RuleId::try_new(format!("r:{id_num}"))
            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
        let target =
            if retire { RuleTransitionKind::Retired } else { RuleTransitionKind::Superseded };
        Ok(RuleTransition { rule_id, target })
    }

    mod empty {
        use super::*;

        proptest! {
            #[test]
            fn always_empty_and_equal_to_default(_seed in any::<u8>()) {
                let empty = RuleTransitions::empty();
                prop_assert!(empty.is_empty());
                prop_assert_eq!(empty.len(), 0);
                prop_assert!(empty.as_slice().is_empty());
                prop_assert_eq!(RuleTransitions::default(), empty);
            }
        }
    }

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn enforces_distinct_rule_ids_capacity_and_serde_round_trip(
                pairs in prop::collection::vec((0u8..8, any::<bool>()), 0..=6),
                overflow in any::<bool>(),
            ) {
                if overflow {
                    let mut elems = Vec::with_capacity(MAX_RULE_TRANSITIONS + 1);
                    for i in 0..=MAX_RULE_TRANSITIONS {
                        let rule_id = RuleId::try_new(format!("ov:{i}"))
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                        elems.push(RuleTransition {
                            rule_id,
                            target: RuleTransitionKind::Superseded,
                        });
                    }
                    prop_assert_eq!(
                        RuleTransitions::try_new(elems),
                        Err(BoundedListError::TooManyElements {
                            found: MAX_RULE_TRANSITIONS + 1,
                            max: MAX_RULE_TRANSITIONS,
                        })
                    );
                }

                let mut elems = Vec::with_capacity(pairs.len());
                for &(id_num, retire) in &pairs {
                    elems.push(mk_transition(id_num, retire)?);
                }
                let first_dup = pairs
                    .iter()
                    .enumerate()
                    .find_map(|(i, (id_num, _))| {
                        pairs[..i].iter().any(|(prev, _)| prev == id_num).then_some(i)
                    });
                let res = RuleTransitions::try_new(elems.clone());
                if let Some(index) = first_dup {
                    prop_assert_eq!(res, Err(BoundedListError::DuplicateElement { index }));
                } else {
                    prop_assert!(res.is_ok());
                    if let Ok(list) = res {
                        prop_assert_eq!(list.as_slice(), elems.as_slice());
                        prop_assert_eq!(list.len(), elems.len());
                        prop_assert_eq!(list.is_empty(), elems.is_empty());
                        prop_assert_eq!(&list.clone(), &list);
                        #[cfg(feature = "serde")]
                        {
                            let raw = serde_json::to_string(&list)
                                .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                            prop_assert_eq!(
                                serde_json::from_str::<RuleTransitions>(&raw).ok(),
                                Some(list)
                            );
                            let dup_json = r#"[{"rule_id":"r:0","target":"superseded"},{"rule_id":"r:0","target":"retired"}]"#;
                            prop_assert!(serde_json::from_str::<RuleTransitions>(dup_json).is_err());
                            let extra_json = r#"[{"rule_id":"r:0","target":"superseded","extra":1}]"#;
                            prop_assert!(serde_json::from_str::<RuleTransitions>(extra_json).is_err());
                            prop_assert!(serde_json::from_str::<RuleTransitions>("42").is_err());
                        }
                    }
                }
            }
        }
    }

    mod as_slice {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_validated_slice(
                ids in prop::collection::btree_set(0u8..32, 0..=4),
                retire in any::<bool>(),
            ) {
                let mut elems = Vec::with_capacity(ids.len());
                for id_num in ids {
                    elems.push(mk_transition(id_num, retire)?);
                }
                let list = RuleTransitions::try_new(elems.clone())
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                prop_assert_eq!(list.as_slice(), elems.as_slice());
            }
        }
    }

    mod len {
        use super::*;

        proptest! {
            #[test]
            fn matches_element_count(ids in prop::collection::btree_set(0u8..32, 0..=4)) {
                let mut elems = Vec::with_capacity(ids.len());
                for id_num in ids {
                    elems.push(mk_transition(id_num, false)?);
                }
                let list = RuleTransitions::try_new(elems.clone())
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                prop_assert_eq!(list.len(), elems.len());
            }
        }
    }

    mod is_empty {
        use super::*;

        proptest! {
            #[test]
            fn matches_zero_len(ids in prop::collection::btree_set(0u8..32, 0..=3)) {
                let mut elems = Vec::with_capacity(ids.len());
                for id_num in ids {
                    elems.push(mk_transition(id_num, true)?);
                }
                let list = RuleTransitions::try_new(elems.clone())
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                prop_assert_eq!(list.is_empty(), elems.is_empty());
            }
        }
    }

    mod target_for_rule {
        use super::*;

        proptest! {
            #[test]
            fn finds_exact_target_for_present_and_absent_rules(
                entries in prop::collection::btree_map(
                    0u8..12,
                    prop::sample::select(RuleTransitionKind::members()),
                    0..=6,
                ),
                query_idx in 0u8..14,
            ) {
                let mut elems = Vec::with_capacity(entries.len());
                for (&idx, &target) in &entries {
                    elems.push(RuleTransition {
                        rule_id: RuleId::try_new(format!("r:{idx}"))
                            .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                        target,
                    });
                }
                let list = RuleTransitions::try_new(elems)
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                let query = RuleId::try_new(format!("r:{query_idx}"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                prop_assert_eq!(list.target_for_rule(&query), entries.get(&query_idx).copied());
            }
        }
    }
}

mod signal_event {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn enforces_cross_field_and_ruling_rule_transitions_invariants(
                verdict in prop::sample::select(HumanVerdict::members()),
                stratum in prop::sample::select(WorkStratum::members()),
                other_stratum in prop::sample::select(WorkStratum::members()),
                with_transition in any::<bool>(),
                with_trade_off in any::<bool>(),
                target_winner in any::<bool>(),
                retire in any::<bool>(),
            ) {
                let oid = GitOid::try_new("0123456789abcdef".repeat(4))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                let parent = ev_id(1, 1)?;
                let parents = CausalParents::try_new(vec![parent])
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                let summary = SignalSummary::try_new(String::from("sum"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                let rationale = RationaleText::try_new(String::from("ruling"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                let r1 = RuleId::try_new(String::from("r:old"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;
                let r2 = RuleId::try_new(String::from("r:new"))
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?;

                // Observation valid + unauthorized source + incompatible body/status.
                let obs_body = SignalBody::Observation(ObservationPayload {
                    summary: summary.clone(),
                    target_layer: None,
                    witness: None,
                });
                let obs_ok = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::DstSweep,
                    stratum,
                    status: ClaimStatus::Observed,
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: obs_body.clone(),
                })
                .is_ok();
                prop_assert!(obs_ok);
                prop_assert_eq!(
                    SignalEvent::try_new(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::SoftLimit,
                        stratum,
                        status: ClaimStatus::Accepted,
                        commit_oid: oid.clone(),
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: CausalParents::empty(),
                        body: obs_body.clone(),
                    }),
                    Err(SignalEventError::UnauthorizedSourceStatus {
                        signal_source: SignalSource::SoftLimit,
                        status: ClaimStatus::Accepted,
                    })
                );
                prop_assert_eq!(
                    SignalEvent::try_new(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::DstSweep,
                        stratum,
                        status: ClaimStatus::Proposed,
                        commit_oid: oid.clone(),
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: CausalParents::empty(),
                        body: obs_body,
                    }),
                    Err(SignalEventError::IncompatibleBodyStatus {
                        body: SignalBodyKind::Observation,
                        status: ClaimStatus::Proposed,
                    })
                );

                // Proposal valid.
                let prop_body = SignalBody::Proposal(
                    ProposalPayload::try_new(
                        r1.clone(),
                        PreventionLayer::TypeShape,
                        None,
                        summary,
                        rationale.clone(),
                        None,
                    )
                    .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                );
                let prop_ok = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::StaticVerify,
                    stratum,
                    status: ClaimStatus::Proposed,
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: prop_body,
                })
                .is_ok();
                prop_assert!(prop_ok);

                // PreferenceTension stratum match vs mismatch.
                let tension_body = SignalBody::PreferenceTension(
                    PreferenceTension::try_new(r1.clone(), r2.clone(), stratum, rationale.clone())
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                );
                let tension_res = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::CrossReview,
                    stratum: other_stratum,
                    status: ClaimStatus::Contested,
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: tension_body,
                });
                if other_stratum == stratum {
                    prop_assert!(tension_res.is_ok());
                } else {
                    prop_assert_eq!(
                        tension_res,
                        Err(SignalEventError::TensionStratumMismatch {
                            signal_stratum: other_stratum,
                            body_stratum: stratum,
                        })
                    );
                }

                // HumanRuling: non-human source, missing parent, verdict check, and winner contradiction.
                let trade_off = if with_trade_off {
                    Some(
                        TradeOffCaseStudy::try_new(
                            r2.clone(),
                            r1.clone(),
                            stratum,
                            rationale.clone(),
                            rationale.clone(),
                        )
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    )
                } else {
                    None
                };
                let target_kind = if retire {
                    RuleTransitionKind::Retired
                } else {
                    RuleTransitionKind::Superseded
                };
                let transitioned_rule = if target_winner { r2.clone() } else { r1 };
                let transitions = if with_transition {
                    Some(
                        RuleTransitions::try_new(vec![RuleTransition {
                            rule_id: transitioned_rule,
                            target: target_kind,
                        }])
                        .map_err(|e| TestCaseError::fail(format!("{e:?}")))?,
                    )
                } else {
                    Some(RuleTransitions::empty())
                };
                let ruling_body = SignalBody::HumanRuling(HumanRulingPayload {
                    target_event: parent,
                    verdict,
                    rationale: rationale.clone(),
                    trade_off,
                    rule_transitions: transitions,
                });
                prop_assert_eq!(
                    SignalEvent::try_new(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::StaticVerify,
                        stratum,
                        status: ClaimStatus::Proposed,
                        commit_oid: oid.clone(),
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: parents.clone(),
                        body: SignalBody::HumanRuling(HumanRulingPayload {
                            target_event: parent,
                            verdict: HumanVerdict::Deferred,
                            rationale,
                            trade_off: None,
                            rule_transitions: None,
                        }),
                    }),
                    Err(SignalEventError::HumanRulingRequiresHumanSource {
                        found: SignalSource::StaticVerify,
                    })
                );
                prop_assert_eq!(
                    SignalEvent::try_new(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::HumanRuling,
                        stratum,
                        status: verdict.resulting_claim_status(),
                        commit_oid: oid.clone(),
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: CausalParents::empty(),
                        body: ruling_body.clone(),
                    }),
                    Err(SignalEventError::MissingRulingParent { target_event: parent })
                );

                let res = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::HumanRuling,
                    stratum,
                    status: verdict.resulting_claim_status(),
                    commit_oid: oid,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: parents,
                    body: ruling_body,
                });
                let agrees = matches!(
                    verdict,
                    HumanVerdict::Accepted | HumanVerdict::Modified | HumanVerdict::Superseded
                );
                if with_transition && !agrees {
                    prop_assert_eq!(res, Err(SignalEventError::UnauthorizedRuleTransitions { verdict }));
                } else if with_transition && with_trade_off && target_winner {
                    prop_assert_eq!(
                        res,
                        Err(SignalEventError::ContradictoryRuleTransition {
                            rule_id: r2,
                            target: target_kind,
                        })
                    );
                } else {
                    prop_assert!(res.is_ok());
                }
            }
        }
    }
}
