use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use proptest::prelude::*;
use symbiote_event_log::{Accepted, CausalDepth, EventCapacity, EventId, Refusal};

use super::{SignalAdmissionError, SignalLog};
use crate::domain::{
    ClaimStatus, CrateName, FormatVersion, GitOid, HumanVerdict, PreventionLayer, RationaleText,
    RequirementTag, RuleId, SignalSource, SignalSummary, WorkStratum,
};
use crate::event::{
    AffectedCrates, CausalParents, HumanRulingPayload, LinkedTags, ObservationPayload,
    PreferenceTension, ProposalPayload, SignalBody, SignalEvent, SignalEventParams,
    TradeOffCaseStudy,
};

fn ev_id(producer: u16, seq: u64) -> Result<EventId, TestCaseError> {
    EventId::try_new(producer, seq).map_err(|e| TestCaseError::fail(alloc::format!("{e:?}")))
}

proptest! {
    #[test]
    fn signal_log_enforces_causal_closure_lifecycle_laws_and_query_filtering(
        verdict in prop::sample::select(HumanVerdict::members()),
        crate_slug in "[a-z][a-z0-9-]{1,10}",
        tag_digits in "[0-9]{1,4}",
    ) {
        let custom = SignalLog::new(EventCapacity::const_new::<8>(), EventCapacity::const_new::<8>());
        prop_assert!(custom.is_empty());
        prop_assert_eq!(custom.len(), 0);
        prop_assert!(custom.accepted().is_empty());

        let mut log = SignalLog::default();
        let oid = GitOid::try_new("0123456789abcdef".repeat(4));
        let cname = CrateName::try_new(crate_slug);
        let tag = RequirementTag::parse(&alloc::format!("@BABL-{tag_digits}"));
        let r1 = RuleId::try_new(String::from("r:win"));
        let r2 = RuleId::try_new(String::from("r:yield"));
        let summary = SignalSummary::try_new(String::from("s"));
        let rationale = RationaleText::try_new(String::from("r"));

        if let (Ok(oid), Ok(cname), Ok(tag), Ok(r1), Ok(r2), Ok(summary), Ok(rationale)) =
            (oid, cname, tag, r1, r2, summary, rationale)
        {
            let e1 = ev_id(1, 1)?;
            let e2 = ev_id(1, 2)?;
            let e3 = ev_id(1, 3)?;
            let e4 = ev_id(2, 1)?;
            let e5 = ev_id(2, 2)?;

            let obs = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::SoftLimit,
                stratum: WorkStratum::L1,
                status: ClaimStatus::Observed,
                commit_oid: oid.clone(),
                affected_crates: AffectedCrates::try_new(vec![cname.clone()]).ok().unwrap_or_default(),
                linked_tags: LinkedTags::try_new(vec![tag.clone()]).ok().unwrap_or_default(),
                causal_parents: CausalParents::empty(),
                body: SignalBody::Observation(ObservationPayload {
                    summary: summary.clone(),
                    target_layer: None,
                    witness: None,
                }),
            });
            if let Ok(obs_ev) = obs {
                prop_assert!(log.admit(e1, obs_ev).is_ok());
                prop_assert!(!log.is_empty());
                prop_assert_eq!(log.len(), 1);
                prop_assert!(log.get(e1).is_some());
                prop_assert_eq!(log.causal_depth(e1), Some(CausalDepth::ZERO));
            }

            // Proposed child of e1
            if let Ok(prop_body) = ProposalPayload::try_new(
                r1.clone(),
                PreventionLayer::TypeShape,
                None,
                summary,
                rationale.clone(),
                None,
            ) && let Ok(prop_ev) = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::StaticVerify,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Proposed,
                commit_oid: oid.clone(),
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::try_new(vec![e1]).ok().unwrap_or_default(),
                body: SignalBody::Proposal(prop_body),
            }) {
                prop_assert!(log.admit(e2, prop_ev).is_ok());
                prop_assert_eq!(log.causal_depth(e2), Some(CausalDepth::const_new::<1>()));
            }

            // Contested tension
            if let Ok(ten) = PreferenceTension::try_new(r1.clone(), r2.clone(), WorkStratum::L4, rationale.clone())
                && let Ok(ten_ev) = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::CrossReview,
                    stratum: WorkStratum::L4,
                    status: ClaimStatus::Contested,
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: SignalBody::PreferenceTension(ten.clone()),
                })
            {
                prop_assert!(log.admit(e3, ten_ev).is_ok());
                let tensions: Vec<_> = log.contested_tensions().collect();
                prop_assert_eq!(tensions, vec![(e3, &ten)]);
            }

            // Ruling targeting e2 (Proposed): Deferred -> Proposed fails self-transition; others succeed!
            let study = TradeOffCaseStudy::try_new(r1, r2, WorkStratum::L4, rationale.clone(), rationale.clone()).ok();
            if let Ok(ruling_ev) = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::HumanRuling,
                stratum: WorkStratum::L4,
                status: verdict.resulting_claim_status(),
                commit_oid: oid,
                affected_crates: AffectedCrates::try_new(vec![cname.clone()]).ok().unwrap_or_default(),
                linked_tags: LinkedTags::try_new(vec![tag.clone()]).ok().unwrap_or_default(),
                causal_parents: CausalParents::try_new(vec![e2]).ok().unwrap_or_default(),
                body: SignalBody::HumanRuling(HumanRulingPayload {
                    target_event: e2,
                    verdict,
                    rationale,
                    trade_off: study.clone(),
                }),
            }) {
                let res = log.admit(e4, ruling_ev);
                if verdict == HumanVerdict::Deferred {
                    prop_assert_eq!(
                        res,
                        Err(Refusal::DomainRejected(SignalAdmissionError::InvalidLifecycleTransition {
                            target: e2,
                            from: ClaimStatus::Proposed,
                            to: ClaimStatus::Proposed,
                        }))
                    );
                } else {
                    prop_assert!(res.is_ok());
                    prop_assert_eq!(log.causal_depth(e4), Some(CausalDepth::const_new::<2>()));
                    if let Some(ref expected_study) = study {
                        let studies: Vec<_> = log.trade_off_case_studies().collect();
                        prop_assert_eq!(studies, vec![(e4, expected_study)]);
                    }
                    let crate_ids: Vec<EventId> = log.events_for_crate(&cname).map(Accepted::id).collect();
                    prop_assert_eq!(crate_ids, vec![e1, e4]);
                    let tag_ids: Vec<EventId> = log.events_for_tag(&tag).map(Accepted::id).collect();
                    prop_assert_eq!(tag_ids, vec![e1, e4]);
                }
            }
            prop_assert!(log.get(e5).is_none());
            prop_assert!(!log.accepted().is_empty());
        }
    }
}
