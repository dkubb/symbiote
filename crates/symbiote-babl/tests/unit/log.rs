use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use symbiote_event_log::{Accepted, CausalDepth, EventCapacity, EventId, Refusal};

use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FormatVersion, GitOid,
    HumanRulingPayload, HumanVerdict, LinkedTags, ObservationPayload, PreferenceTension,
    PreventionLayer, ProposalPayload, RationaleText, RequirementTag, RuleId, SignalAdmissionError,
    SignalBody, SignalEvent, SignalEventParams, SignalLog, SignalSource, SignalSummary,
    TradeOffCaseStudy, WorkStratum,
};

fn ev_id(producer: u16, seq: u64) -> Result<EventId, String> {
    EventId::try_new(producer, seq).map_err(|e| format!("{e:?}"))
}

fn oid() -> Result<GitOid, String> {
    GitOid::try_new("0123456789abcdef".repeat(4)).map_err(|e| format!("{e:?}"))
}

fn rule(s: &str) -> Result<RuleId, String> {
    RuleId::try_new(String::from(s)).map_err(|e| format!("{e:?}"))
}

fn rat(s: &str) -> Result<RationaleText, String> {
    RationaleText::try_new(String::from(s)).map_err(|e| format!("{e:?}"))
}

fn sum(s: &str) -> Result<SignalSummary, String> {
    SignalSummary::try_new(String::from(s)).map_err(|e| format!("{e:?}"))
}

fn krate(s: &str) -> Result<CrateName, String> {
    CrateName::try_new(String::from(s)).map_err(|e| format!("{e:?}"))
}

fn tag(s: &str) -> Result<RequirementTag, String> {
    RequirementTag::parse(s).map_err(|e| format!("{e:?}"))
}

fn obs_event(crates: AffectedCrates, tags: LinkedTags) -> Result<SignalEvent, String> {
    SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::DstSweep,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Observed,
        commit_oid: oid()?,
        affected_crates: crates,
        linked_tags: tags,
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: sum("obs")?,
            target_layer: None,
            witness: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))
}

#[test]
fn signal_log_rejects_illegal_lifecycle_and_missing_cause() -> Result<(), String> {
    let custom = SignalLog::new(EventCapacity::const_new::<16>(), EventCapacity::const_new::<16>());
    assert!(custom.is_empty());
    assert_eq!(custom.len(), 0);
    assert_eq!(custom.accepted(), []);

    let mut log = SignalLog::default();
    let e1 = ev_id(1, 1)?;
    let e2 = ev_id(1, 2)?;
    let e3 = ev_id(1, 3)?;

    assert!(log.admit(e1, obs_event(AffectedCrates::empty(), LinkedTags::empty())?).is_ok());
    assert!(!log.is_empty());
    assert_eq!(log.len(), 1);
    assert!(log.get(e1).is_some());
    assert_eq!(log.causal_depth(e1), Some(CausalDepth::ZERO));

    let bad_accept = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::HumanRuling,
        stratum: WorkStratum::L2,
        status: ClaimStatus::Accepted,
        commit_oid: oid()?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::try_new(vec![e1]).ok().unwrap_or_default(),
        body: SignalBody::HumanRuling(HumanRulingPayload {
            target_event: e1,
            verdict: HumanVerdict::Accepted,
            rationale: rat("cannot accept raw observation")?,
            trade_off: None,
            rule_transitions: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert_eq!(
        log.admit(e2, bad_accept),
        Err(Refusal::DomainRejected(SignalAdmissionError::InvalidLifecycleTransition {
            target: e1,
            from: ClaimStatus::Observed,
            to: ClaimStatus::Accepted,
        }))
    );

    let missing_parent = ev_id(9, 9)?;
    let orphan_ruling = SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source: SignalSource::HumanRuling,
        stratum: WorkStratum::L4,
        status: ClaimStatus::Rejected,
        commit_oid: oid()?,
        affected_crates: AffectedCrates::empty(),
        linked_tags: LinkedTags::empty(),
        causal_parents: CausalParents::try_new(vec![missing_parent]).ok().unwrap_or_default(),
        body: SignalBody::HumanRuling(HumanRulingPayload {
            target_event: missing_parent,
            verdict: HumanVerdict::Rejected,
            rationale: rat("missing")?,
            trade_off: None,
            rule_transitions: None,
        }),
    })
    .map_err(|e| format!("{e:?}"))?;
    assert!(matches!(log.admit(e3, orphan_ruling), Err(Refusal::MissingCause { .. })));
    Ok(())
}

fn build_event(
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
        commit_oid: oid()?,
        affected_crates: scope.0,
        linked_tags: scope.1,
        causal_parents: scope.2,
        body,
    })
    .map_err(|e| format!("{e:?}"))
}

#[test]
fn signal_log_admits_causal_chain_and_supports_queries() -> Result<(), String> {
    let mut log = SignalLog::default();
    let (e1, e2, e3, e4) = (ev_id(1, 1)?, ev_id(1, 2)?, ev_id(2, 1)?, ev_id(2, 2)?);
    let c_babl = krate("symbiote-babl")?;
    let c_kern = krate("symbiote-kernel")?;
    let t_06 = tag("@BABL-06")?;
    let t_04 = tag("@BABL-04")?;
    let babl_crates = AffectedCrates::try_new(vec![c_babl.clone()]).ok().unwrap_or_default();
    let kern_crates = AffectedCrates::try_new(vec![c_kern.clone()]).ok().unwrap_or_default();
    let tags_06 = LinkedTags::try_new(vec![t_06.clone()]).ok().unwrap_or_default();
    let tags_04 = LinkedTags::try_new(vec![t_04]).ok().unwrap_or_default();

    assert!(log.admit(e1, obs_event(babl_crates.clone(), tags_06.clone())?).is_ok());

    let prop_payload = ProposalPayload::try_new(
        rule("babl:p1")?,
        PreventionLayer::TypeShape,
        Some(PreventionLayer::Guidance),
        sum("promote to type")?,
        rat("stronger")?,
        None,
    )
    .map_err(|e| format!("{e:?}"))?;
    let proposal = build_event(
        SignalSource::StaticVerify,
        WorkStratum::L2,
        ClaimStatus::Proposed,
        (kern_crates, tags_04.clone(), CausalParents::try_new(vec![e1]).ok().unwrap_or_default()),
        SignalBody::Proposal(prop_payload),
    )?;
    assert!(log.admit(e2, proposal).is_ok());
    assert_eq!(log.causal_depth(e2), Some(CausalDepth::const_new::<1>()));

    let tension = PreferenceTension::try_new(
        rule("pref:a")?,
        rule("pref:b")?,
        WorkStratum::L4,
        rat("clash")?,
    )
    .map_err(|e| format!("{e:?}"))?;
    let tension_ev = build_event(
        SignalSource::CrossReview,
        WorkStratum::L4,
        ClaimStatus::Contested,
        (babl_crates.clone(), tags_04, CausalParents::empty()),
        SignalBody::PreferenceTension(tension.clone()),
    )?;
    assert!(log.admit(e3, tension_ev).is_ok());

    let study = TradeOffCaseStudy::try_new(
        rule("pref:a")?,
        rule("pref:b")?,
        WorkStratum::L4,
        rat("stable wins")?,
        rat("context")?,
    )
    .map_err(|e| format!("{e:?}"))?;
    let ruling = build_event(
        SignalSource::HumanRuling,
        WorkStratum::L4,
        ClaimStatus::Accepted,
        (babl_crates, tags_06, CausalParents::try_new(vec![e2, e3]).ok().unwrap_or_default()),
        SignalBody::HumanRuling(HumanRulingPayload {
            target_event: e2,
            verdict: HumanVerdict::Accepted,
            rationale: rat("approved")?,
            trade_off: Some(study.clone()),
            rule_transitions: None,
        }),
    )?;
    assert!(log.admit(e4, ruling).is_ok());
    assert_eq!(log.causal_depth(e4), Some(CausalDepth::const_new::<2>()));

    assert_eq!(log.accepted().len(), 4);
    let babl_ids: Vec<EventId> = log.events_for_crate(&c_babl).map(Accepted::id).collect();
    assert_eq!(babl_ids, vec![e1, e3, e4]);
    let kern_ids: Vec<EventId> = log.events_for_crate(&c_kern).map(Accepted::id).collect();
    assert_eq!(kern_ids, vec![e2]);
    let t06_ids: Vec<EventId> = log.events_for_tag(&t_06).map(Accepted::id).collect();
    assert_eq!(t06_ids, vec![e1, e4]);
    assert_eq!(log.contested_tensions().collect::<Vec<_>>(), vec![(e3, &tension)]);
    assert_eq!(log.trade_off_case_studies().collect::<Vec<_>>(), vec![(e4, &study)]);
    Ok(())
}

mod signal_log {
    use super::*;

    fn ruling_event(
        target_event: EventId,
        verdict: HumanVerdict,
        rationale_text: &str,
    ) -> Result<SignalEvent, String> {
        build_event(
            SignalSource::HumanRuling,
            WorkStratum::L4,
            verdict.resulting_claim_status(),
            (
                AffectedCrates::empty(),
                LinkedTags::empty(),
                CausalParents::try_new(vec![target_event]).map_err(|e| format!("{e:?}"))?,
            ),
            SignalBody::HumanRuling(HumanRulingPayload {
                target_event,
                verdict,
                rationale: rat(rationale_text)?,
                trade_off: None,
                rule_transitions: None,
            }),
        )
    }

    mod effective_status {
        use super::*;

        #[test]
        fn projects_birth_status_and_human_rulings_in_admission_order() -> Result<(), String> {
            let mut log = SignalLog::default();
            let (e1, e2, e3, e4, missing) =
                (ev_id(1, 1)?, ev_id(1, 2)?, ev_id(1, 3)?, ev_id(2, 1)?, ev_id(9, 9)?);

            assert_eq!(log.effective_status(missing), None);
            assert!(
                log.admit(e1, obs_event(AffectedCrates::empty(), LinkedTags::empty())?).is_ok()
            );
            assert_eq!(log.effective_status(e1), Some(ClaimStatus::Observed));

            // Unrelated event does not alter e1's projected status.
            assert!(
                log.admit(e4, obs_event(AffectedCrates::empty(), LinkedTags::empty())?).is_ok()
            );
            assert_eq!(log.effective_status(e1), Some(ClaimStatus::Observed));

            assert!(log.admit(e2, ruling_event(e1, HumanVerdict::Contested, "contest")?).is_ok());
            assert_eq!(log.effective_status(e1), Some(ClaimStatus::Contested));
            assert_eq!(log.effective_status(e4), Some(ClaimStatus::Observed));

            assert!(log.admit(e3, ruling_event(e1, HumanVerdict::Accepted, "accept")?).is_ok());
            assert_eq!(log.effective_status(e1), Some(ClaimStatus::Accepted));
            Ok(())
        }
    }

    mod admit {
        use super::*;

        #[test]
        fn enforces_projected_status_and_blocks_post_terminal_resurrection() -> Result<(), String> {
            let mut log = SignalLog::default();
            let (e1, e2, e3, e4, e5, e6, e7) = (
                ev_id(1, 1)?,
                ev_id(1, 2)?,
                ev_id(1, 3)?,
                ev_id(1, 4)?,
                ev_id(2, 1)?,
                ev_id(2, 2)?,
                ev_id(2, 3)?,
            );

            // Multi-step chain: Observed -> Contested -> Accepted, then Accepted -> Rejected fails
            // even though birth status Observed -> Rejected would have been allowed.
            assert!(
                log.admit(e1, obs_event(AffectedCrates::empty(), LinkedTags::empty())?).is_ok()
            );
            assert!(log.admit(e2, ruling_event(e1, HumanVerdict::Contested, "contest")?).is_ok());
            assert!(log.admit(e3, ruling_event(e1, HumanVerdict::Accepted, "accept")?).is_ok());
            assert_eq!(
                log.admit(e4, ruling_event(e1, HumanVerdict::Rejected, "cannot reject accepted")?),
                Err(Refusal::DomainRejected(SignalAdmissionError::InvalidLifecycleTransition {
                    target: e1,
                    from: ClaimStatus::Accepted,
                    to: ClaimStatus::Rejected,
                }))
            );

            // Accepted -> Superseded succeeds and terminal Superseded blocks any subsequent ruling.
            let (e8, e9) = (ev_id(3, 1)?, ev_id(3, 2)?);
            assert!(
                log.admit(e8, ruling_event(e1, HumanVerdict::Superseded, "supersede")?).is_ok()
            );
            assert_eq!(log.effective_status(e1), Some(ClaimStatus::Superseded));
            assert_eq!(
                log.admit(e9, ruling_event(e1, HumanVerdict::Contested, "reopen superseded")?),
                Err(Refusal::DomainRejected(SignalAdmissionError::InvalidLifecycleTransition {
                    target: e1,
                    from: ClaimStatus::Superseded,
                    to: ClaimStatus::Contested,
                }))
            );

            // Terminal Rejected blocks any subsequent resurrection ruling.
            assert!(
                log.admit(e5, obs_event(AffectedCrates::empty(), LinkedTags::empty())?).is_ok()
            );
            assert!(log.admit(e6, ruling_event(e5, HumanVerdict::Rejected, "reject")?).is_ok());
            assert_eq!(log.effective_status(e5), Some(ClaimStatus::Rejected));
            assert_eq!(
                log.admit(e7, ruling_event(e5, HumanVerdict::Contested, "resurrect")?),
                Err(Refusal::DomainRejected(SignalAdmissionError::InvalidLifecycleTransition {
                    target: e5,
                    from: ClaimStatus::Rejected,
                    to: ClaimStatus::Contested,
                }))
            );
            Ok(())
        }
    }

    mod active_contested_tensions {
        use super::*;

        fn tension_event(
            first: &str,
            second: &str,
        ) -> Result<(PreferenceTension, SignalEvent), String> {
            let tension = PreferenceTension::try_new(
                rule(first)?,
                rule(second)?,
                WorkStratum::L4,
                rat("competing rules")?,
            )
            .map_err(|e| format!("{e:?}"))?;
            let ev = build_event(
                SignalSource::CrossReview,
                WorkStratum::L4,
                ClaimStatus::Contested,
                (AffectedCrates::empty(), LinkedTags::empty(), CausalParents::empty()),
                SignalBody::PreferenceTension(tension.clone()),
            )?;
            Ok((tension, ev))
        }

        #[test]
        fn excludes_resolved_tensions_and_restores_recontested_tensions() -> Result<(), String> {
            let mut log = SignalLog::default();
            let (t1_id, t2_id, r1_id, r2_id) =
                (ev_id(1, 1)?, ev_id(1, 2)?, ev_id(2, 1)?, ev_id(2, 2)?);
            let (t1, t1_ev) = tension_event("pref:a", "pref:b")?;
            let (t2, t2_ev) = tension_event("pref:c", "pref:d")?;

            assert!(log.admit(t1_id, t1_ev).is_ok());
            assert!(log.admit(t2_id, t2_ev).is_ok());
            assert_eq!(
                log.active_contested_tensions().collect::<Vec<_>>(),
                vec![(t1_id, &t1), (t2_id, &t2)]
            );

            // Resolving t1 via Accepted removes it from active_contested_tensions while keeping t2.
            assert!(
                log.admit(r1_id, ruling_event(t1_id, HumanVerdict::Accepted, "resolved")?).is_ok()
            );
            assert_eq!(log.contested_tensions().count(), 2);
            assert_eq!(log.active_contested_tensions().collect::<Vec<_>>(), vec![(t2_id, &t2)]);

            // Re-contesting t1 restores it to active_contested_tensions.
            assert!(
                log.admit(r2_id, ruling_event(t1_id, HumanVerdict::Contested, "reopened")?).is_ok()
            );
            assert_eq!(
                log.active_contested_tensions().collect::<Vec<_>>(),
                vec![(t1_id, &t1), (t2_id, &t2)]
            );
            Ok(())
        }
    }
}
