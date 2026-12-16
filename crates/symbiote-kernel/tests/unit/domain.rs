use core::str::FromStr;

use symbiote_petri::{PlaceId, SpliceError, TransitionId};
use verin::ClosedSet;

use super::{
    CapabilityId, CompositeEntryRejectionReason, EpochMillis, ExpansionState, FailureKind,
    INITIAL_REVISION_ID, JobId, JobPhase, ROOT_SCOPE_ID, RetrySafetyEvidence, RetrySafetyKind,
    RetryWitnessId, RetryWitnessIdError, RevisionId, ScopeDrainState, ScopeInstanceId,
    ScopeOutputState, SessionId, SpliceAdmissibility, SpliceRejectionReason,
};

mod capability_id {
    use super::CapabilityId;

    mod saturating_from_u16 {
        use super::CapabilityId;

        #[test]
        fn clamps_zero_to_one_and_preserves_positive_values() {
            assert_eq!(CapabilityId::saturating_from_u16(0), CapabilityId::const_new::<1>());
            assert_eq!(CapabilityId::saturating_from_u16(1), CapabilityId::const_new::<1>());
            assert_eq!(CapabilityId::saturating_from_u16(1000), CapabilityId::const_new::<1000>());
            assert_eq!(
                CapabilityId::saturating_from_u16(u16::MAX),
                CapabilityId::const_new::<65_535>()
            );
        }
    }
}

mod epoch_millis {
    use super::EpochMillis;

    mod from_millis {
        use super::EpochMillis;

        #[test]
        fn constructs_zero_and_arbitrary_timestamps() {
            assert_eq!(EpochMillis::ZERO, EpochMillis::from_millis(0));
            assert_eq!(EpochMillis::from_millis(1_700_000_000_000).as_millis(), 1_700_000_000_000);
            assert_eq!(EpochMillis::from_millis(u64::MAX).as_millis(), u64::MAX);
        }
    }

    mod as_millis {
        use super::EpochMillis;

        #[test]
        fn returns_underlying_millisecond_count() {
            assert_eq!(EpochMillis::ZERO.as_millis(), 0);
            assert_eq!(EpochMillis::from_millis(42).as_millis(), 42);
        }
    }

    mod saturating_add_millis {
        use super::EpochMillis;

        #[test]
        fn advances_timestamp_within_bounds() {
            let start = EpochMillis::from_millis(1_700_000_000_000);
            assert_eq!(
                start.saturating_add_millis(5_000),
                EpochMillis::from_millis(1_700_000_005_000)
            );
        }

        #[test]
        fn saturates_at_u64_max_on_overflow() {
            assert_eq!(
                EpochMillis::from_millis(u64::MAX - 5).saturating_add_millis(10),
                EpochMillis::from_millis(u64::MAX)
            );
        }
    }

    mod has_reached {
        use super::EpochMillis;

        #[test]
        fn returns_false_strictly_before_deadline() {
            let deadline = EpochMillis::from_millis(1_700_000_005_000);
            assert!(!EpochMillis::from_millis(1_700_000_004_999).has_reached(deadline));
        }

        #[test]
        fn returns_true_at_and_after_deadline() {
            let deadline = EpochMillis::from_millis(1_700_000_005_000);
            assert!(deadline.has_reached(deadline));
            assert!(EpochMillis::from_millis(1_700_000_005_001).has_reached(deadline));
        }
    }

    #[cfg(feature = "serde")]
    mod serde {
        use super::EpochMillis;

        #[test]
        fn roundtrips_as_json_u64() {
            let ts = EpochMillis::from_millis(1_700_000_005_000);
            let json = serde_json::to_string(&ts).ok();
            assert_eq!(json.as_deref(), Some("1700000005000"));
            let decoded: Result<EpochMillis, _> = serde_json::from_str("1700000005000");
            assert_eq!(decoded.ok(), Some(ts));
        }
    }
}

const MAX_I64_U64: u64 = 9_223_372_036_854_775_807;

#[test]
fn domain_identifiers_enforce_bounds_and_parse() {
    assert_eq!(SessionId::try_new(1).map(SessionId::as_u64), Ok(1));
    assert_eq!(SessionId::try_new(MAX_I64_U64).map(SessionId::as_u64), Ok(MAX_I64_U64));
    assert!(SessionId::try_new(0).is_err());
    assert!(SessionId::try_new(MAX_I64_U64 + 1).is_err());
    assert_eq!(SessionId::from_str("7").map(SessionId::as_u64), Ok(7));
    assert!(SessionId::from_str("0").is_err());
    assert!(SessionId::from_str("bad").is_err());

    assert_eq!(INITIAL_REVISION_ID.as_u64(), 1);
    assert_eq!(RevisionId::try_new(MAX_I64_U64).map(RevisionId::as_u64), Ok(MAX_I64_U64));
    assert!(RevisionId::try_new(0).is_err());
    assert!(RevisionId::try_new(MAX_I64_U64 + 1).is_err());
    assert_eq!(RevisionId::from_str("2").map(RevisionId::as_u64), Ok(2));
    assert!(RevisionId::from_str("0").is_err());
    assert!(RevisionId::from_str("bad").is_err());

    assert_eq!(JobId::try_new(1).map(JobId::as_u64), Ok(1));
    assert_eq!(JobId::try_new(MAX_I64_U64).map(JobId::as_u64), Ok(MAX_I64_U64));
    assert!(JobId::try_new(0).is_err());
    assert!(JobId::try_new(MAX_I64_U64 + 1).is_err());
    assert_eq!(JobId::from_str("3").map(JobId::as_u64), Ok(3));
    assert!(JobId::from_str("0").is_err());
    assert!(JobId::from_str("bad").is_err());

    assert_eq!(ROOT_SCOPE_ID.as_u64(), 1);
    assert_eq!(ScopeInstanceId::try_new(MAX_I64_U64).map(ScopeInstanceId::as_u64), Ok(MAX_I64_U64));
    assert!(ScopeInstanceId::try_new(0).is_err());
    assert!(ScopeInstanceId::try_new(MAX_I64_U64 + 1).is_err());
    assert_eq!(ScopeInstanceId::from_str("4").map(ScopeInstanceId::as_u64), Ok(4));
    assert!(ScopeInstanceId::from_str("0").is_err());
    assert!(ScopeInstanceId::from_str("bad").is_err());

    assert_eq!(CapabilityId::try_new(1).map(CapabilityId::as_u16), Ok(1));
    assert_eq!(CapabilityId::try_new(u16::MAX).map(CapabilityId::as_u16), Ok(u16::MAX));
    assert!(CapabilityId::try_new(0).is_err());
    assert_eq!(CapabilityId::from_str("5").map(CapabilityId::as_u16), Ok(5));
    assert!(CapabilityId::from_str("0").is_err());
    assert!(CapabilityId::from_str("bad").is_err());

    assert_eq!(super::LateNotificationCount::ZERO.as_u8(), 0);
    assert_eq!(super::LateNotificationCount::ZERO.as_usize(), 0);
    assert!(super::LateNotificationCount::ZERO.can_record());
    assert_eq!(super::LateNotificationCount::MAX.as_usize(), super::MAX_LATE_NOTIFICATIONS_PER_JOB);
    assert!(!super::LateNotificationCount::MAX.can_record());
    assert_eq!(super::LateNotificationCount::MAX.increment(), None);
    assert!(super::LateNotificationCount::try_new(65).is_err());
    assert_eq!(
        super::LateNotificationCount::ZERO.increment().map(super::LateNotificationCount::as_u8),
        Some(1)
    );
}

#[test]
fn job_phase_closed_set_and_predicates() {
    assert_eq!(JobPhase::members().len(), 9);
    for (idx, &phase) in JobPhase::members().iter().enumerate() {
        assert_eq!(phase.index(), idx);
        assert_eq!(*phase.refined_index().as_inner(), idx);
        assert_eq!(JobPhase::verus_from_index(idx), Some(phase));
        assert_eq!(JobPhase::parse(phase.as_str()), Ok(phase));
        assert_eq!(JobPhase::from_str(phase.as_str()), Ok(phase));
        assert_eq!(JobPhase::verus_parse_bytes(phase.as_str().as_bytes()), Some(phase));
        assert_eq!(phase.to_string(), phase.as_str());
        assert_eq!(phase.is_open(), !phase.is_terminal());
    }
    assert_eq!(JobPhase::verus_from_index(9), None);
    assert_eq!(JobPhase::verus_parse_bytes(b"unknown"), None);
    assert!(JobPhase::parse("unknown").is_err());
    assert!(JobPhase::from_str("unknown").is_err());

    assert!(!JobPhase::Created.is_admitted());
    assert!(JobPhase::Created.is_open());
    assert!(JobPhase::Submitted.is_admitted());
    assert!(JobPhase::Running.is_admitted());
    assert!(JobPhase::InDoubt.is_admitted());
    assert!(JobPhase::CancelObserved.is_admitted());
    assert!(!JobPhase::Succeeded.is_admitted());
    assert!(JobPhase::Succeeded.is_terminal());
    assert!(!JobPhase::Failed.is_admitted());
    assert!(JobPhase::Failed.is_terminal());
    assert!(!JobPhase::Cancelled.is_admitted());
    assert!(JobPhase::Cancelled.is_terminal());
    assert!(!JobPhase::Retried.is_admitted());
    assert!(JobPhase::Retried.is_terminal());
}

#[test]
fn scope_output_state_closed_set_and_predicate() {
    assert_eq!(ScopeOutputState::members().len(), 2);
    for (idx, &state) in ScopeOutputState::members().iter().enumerate() {
        assert_eq!(state.index(), idx);
        assert_eq!(*state.refined_index().as_inner(), idx);
        assert_eq!(ScopeOutputState::verus_from_index(idx), Some(state));
        assert_eq!(ScopeOutputState::parse(state.as_str()), Ok(state));
        assert_eq!(ScopeOutputState::from_str(state.as_str()), Ok(state));
        assert_eq!(ScopeOutputState::verus_parse_bytes(state.as_str().as_bytes()), Some(state));
        assert_eq!(state.to_string(), state.as_str());
    }
    assert_eq!(ScopeOutputState::verus_from_index(2), None);
    assert_eq!(ScopeOutputState::verus_parse_bytes(b"unknown"), None);
    assert!(ScopeOutputState::parse("unknown").is_err());
    assert!(ScopeOutputState::from_str("unknown").is_err());
    assert!(!ScopeOutputState::Pending.is_returned());
    assert!(ScopeOutputState::Returned.is_returned());
}

#[test]
fn scope_drain_state_closed_set_and_predicate() {
    assert_eq!(ScopeDrainState::members().len(), 2);
    for (idx, &state) in ScopeDrainState::members().iter().enumerate() {
        assert_eq!(state.index(), idx);
        assert_eq!(*state.refined_index().as_inner(), idx);
        assert_eq!(ScopeDrainState::verus_from_index(idx), Some(state));
        assert_eq!(ScopeDrainState::parse(state.as_str()), Ok(state));
        assert_eq!(ScopeDrainState::from_str(state.as_str()), Ok(state));
        assert_eq!(ScopeDrainState::verus_parse_bytes(state.as_str().as_bytes()), Some(state));
        assert_eq!(state.to_string(), state.as_str());
    }
    assert_eq!(ScopeDrainState::verus_from_index(2), None);
    assert_eq!(ScopeDrainState::verus_parse_bytes(b"unknown"), None);
    assert!(ScopeDrainState::parse("unknown").is_err());
    assert!(ScopeDrainState::from_str("unknown").is_err());
    assert!(!ScopeDrainState::Active.is_drained());
    assert!(ScopeDrainState::Drained.is_drained());
}

#[test]
fn expansion_state_closed_set_and_predicates() {
    assert_eq!(ExpansionState::members().len(), 3);
    for (idx, &state) in ExpansionState::members().iter().enumerate() {
        assert_eq!(state.index(), idx);
        assert_eq!(*state.refined_index().as_inner(), idx);
        assert_eq!(ExpansionState::verus_from_index(idx), Some(state));
        assert_eq!(ExpansionState::parse(state.as_str()), Ok(state));
        assert_eq!(ExpansionState::from_str(state.as_str()), Ok(state));
        assert_eq!(ExpansionState::verus_parse_bytes(state.as_str().as_bytes()), Some(state));
        assert_eq!(state.to_string(), state.as_str());
        assert_eq!(state.is_pending(), !state.is_resolved());
    }
    assert_eq!(ExpansionState::verus_from_index(3), None);
    assert_eq!(ExpansionState::verus_parse_bytes(b"unknown"), None);
    assert!(ExpansionState::parse("unknown").is_err());
    assert!(ExpansionState::from_str("unknown").is_err());
    assert!(ExpansionState::Pending.is_pending());
    assert!(!ExpansionState::Pending.is_resolved());
    assert!(ExpansionState::Admitted.is_resolved());
    assert!(ExpansionState::Rejected.is_resolved());
}

#[test]
fn splice_admissibility_closed_set_and_predicate() {
    assert_eq!(SpliceAdmissibility::members().len(), 2);
    for (idx, &admissibility) in SpliceAdmissibility::members().iter().enumerate() {
        assert_eq!(admissibility.index(), idx);
        assert_eq!(*admissibility.refined_index().as_inner(), idx);
        assert_eq!(SpliceAdmissibility::verus_from_index(idx), Some(admissibility));
        assert_eq!(SpliceAdmissibility::parse(admissibility.as_str()), Ok(admissibility));
        assert_eq!(SpliceAdmissibility::from_str(admissibility.as_str()), Ok(admissibility));
        assert_eq!(
            SpliceAdmissibility::verus_parse_bytes(admissibility.as_str().as_bytes()),
            Some(admissibility)
        );
        assert_eq!(admissibility.to_string(), admissibility.as_str());
    }
    assert_eq!(SpliceAdmissibility::verus_from_index(2), None);
    assert_eq!(SpliceAdmissibility::verus_parse_bytes(b"unknown"), None);
    assert!(SpliceAdmissibility::parse("unknown").is_err());
    assert!(SpliceAdmissibility::from_str("unknown").is_err());
    assert!(SpliceAdmissibility::Admissible.is_admissible());
    assert!(!SpliceAdmissibility::Inadmissible.is_admissible());
}

#[test]
fn splice_rejection_reason_closed_set_and_splice_error_mapping() {
    assert_eq!(
        SpliceRejectionReason::members(),
        &[
            SpliceRejectionReason::UnknownTargetTransition,
            SpliceRejectionReason::PlaceLimitExceeded,
            SpliceRejectionReason::TransitionLimitExceeded,
            SpliceRejectionReason::OutputPortLimitExceeded,
            SpliceRejectionReason::TerminalInDegreeExceeded,
            SpliceRejectionReason::RevisionSpaceExhausted,
            SpliceRejectionReason::InvalidTargetOutputs,
        ]
    );
    assert_eq!(SpliceRejectionReason::RevisionSpaceExhausted.index(), 5);
    assert_eq!(SpliceRejectionReason::InvalidTargetOutputs.index(), 6);
    assert!(RevisionId::const_new::<1>().has_next());
    assert_eq!(RevisionId::const_new::<1>().next(), Some(RevisionId::const_new::<2>()));
    assert!(!RevisionId::MAX.has_next());
    assert_eq!(RevisionId::MAX.next(), None);
    assert_eq!(SpliceRejectionReason::RevisionSpaceExhausted.as_str(), "revision_space_exhausted");
    assert_eq!(SpliceRejectionReason::InvalidTargetOutputs.as_str(), "invalid_target_outputs");
    for (idx, &reason) in SpliceRejectionReason::members().iter().enumerate() {
        assert_eq!(reason.index(), idx);
        assert_eq!(*reason.refined_index().as_inner(), idx);
        assert_eq!(SpliceRejectionReason::verus_from_index(idx), Some(reason));
        assert_eq!(SpliceRejectionReason::parse(reason.as_str()), Ok(reason));
        assert_eq!(SpliceRejectionReason::from_str(reason.as_str()), Ok(reason));
        assert_eq!(
            SpliceRejectionReason::verus_parse_bytes(reason.as_str().as_bytes()),
            Some(reason)
        );
        assert_eq!(reason.to_string(), reason.as_str());
    }
    assert_eq!(SpliceRejectionReason::verus_from_index(7), None);
    assert_eq!(SpliceRejectionReason::verus_parse_bytes(b"unknown"), None);
    assert!(SpliceRejectionReason::parse("unknown").is_err());
    assert!(SpliceRejectionReason::from_str("unknown").is_err());

    let t1 = TransitionId::const_new::<1>();
    let p1 = PlaceId::const_new::<1>();
    assert_eq!(
        SpliceRejectionReason::from(SpliceError::UnknownTargetTransition(t1)),
        SpliceRejectionReason::UnknownTargetTransition
    );
    assert_eq!(
        SpliceRejectionReason::from(SpliceError::PlaceLimitExceeded {
            total: symbiote_petri::MAX_PLACES + 1,
            max: symbiote_petri::MAX_PLACES,
        }),
        SpliceRejectionReason::PlaceLimitExceeded
    );
    assert_eq!(
        SpliceRejectionReason::from(SpliceError::TransitionLimitExceeded {
            total: symbiote_petri::MAX_TRANSITIONS + 1,
            max: symbiote_petri::MAX_TRANSITIONS,
        }),
        SpliceRejectionReason::TransitionLimitExceeded
    );
    assert_eq!(
        SpliceRejectionReason::from(SpliceError::OutputPortLimitExceeded {
            transition: t1,
            count: 65,
            max: 64,
        }),
        SpliceRejectionReason::OutputPortLimitExceeded
    );
    assert_eq!(
        SpliceRejectionReason::from(SpliceError::TerminalInDegreeExceeded {
            place: p1,
            in_degree: 2,
        }),
        SpliceRejectionReason::TerminalInDegreeExceeded
    );
    assert_eq!(
        SpliceRejectionReason::from(SpliceError::EmptyTargetOutputs),
        SpliceRejectionReason::InvalidTargetOutputs
    );
    assert_eq!(
        SpliceRejectionReason::from(SpliceError::UnknownTargetOutputPlace(p1)),
        SpliceRejectionReason::InvalidTargetOutputs
    );
    assert_eq!(
        SpliceRejectionReason::from(SpliceError::TargetOutputTargetsEntry(p1)),
        SpliceRejectionReason::InvalidTargetOutputs
    );
}

#[test]
fn composite_entry_rejection_reason_closed_set_round_trips() {
    assert_eq!(
        CompositeEntryRejectionReason::members(),
        &[
            CompositeEntryRejectionReason::ContextLimitExceeded,
            CompositeEntryRejectionReason::RecordTooLarge,
            CompositeEntryRejectionReason::InvalidRecord,
        ]
    );
    for (idx, &reason) in CompositeEntryRejectionReason::members().iter().enumerate() {
        assert_eq!(reason.index(), idx);
        assert_eq!(*reason.refined_index().as_inner(), idx);
        assert_eq!(CompositeEntryRejectionReason::verus_from_index(idx), Some(reason));
        assert_eq!(CompositeEntryRejectionReason::parse(reason.as_str()), Ok(reason));
        assert_eq!(CompositeEntryRejectionReason::from_str(reason.as_str()), Ok(reason));
        assert_eq!(
            CompositeEntryRejectionReason::verus_parse_bytes(reason.as_str().as_bytes()),
            Some(reason)
        );
        assert_eq!(reason.to_string(), reason.as_str());
    }
    assert_eq!(CompositeEntryRejectionReason::verus_from_index(3), None);
    assert_eq!(CompositeEntryRejectionReason::verus_parse_bytes(b"unknown"), None);
    assert!(CompositeEntryRejectionReason::parse("unknown").is_err());
    assert!(CompositeEntryRejectionReason::from_str("unknown").is_err());
}

#[test]
fn failure_kind_and_retry_safety_evidence_round_trip() {
    assert_eq!(FailureKind::members().len(), 4);
    for (idx, &kind) in FailureKind::members().iter().enumerate() {
        assert_eq!(kind.index(), idx);
        assert_eq!(*kind.refined_index().as_inner(), idx);
        assert_eq!(FailureKind::verus_from_index(idx), Some(kind));
        assert_eq!(FailureKind::parse(kind.as_str()), Ok(kind));
        assert_eq!(FailureKind::from_str(kind.as_str()), Ok(kind));
        assert_eq!(FailureKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
        assert_eq!(kind.to_string(), kind.as_str());
    }
    assert_eq!(FailureKind::verus_from_index(4), None);
    assert_eq!(FailureKind::verus_parse_bytes(b"other"), None);
    assert!(FailureKind::parse("other").is_err());
    assert!(FailureKind::from_str("other").is_err());

    assert_eq!(RetrySafetyKind::members().len(), 2);
    for (idx, &kind) in RetrySafetyKind::members().iter().enumerate() {
        assert_eq!(kind.index(), idx);
        assert_eq!(*kind.refined_index().as_inner(), idx);
        assert_eq!(RetrySafetyKind::verus_from_index(idx), Some(kind));
        assert_eq!(RetrySafetyKind::parse(kind.as_str()), Ok(kind));
        assert_eq!(RetrySafetyKind::from_str(kind.as_str()), Ok(kind));
        assert_eq!(RetrySafetyKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
        assert_eq!(kind.to_string(), kind.as_str());
    }
    assert_eq!(RetrySafetyKind::verus_from_index(2), None);
    assert_eq!(RetrySafetyKind::verus_parse_bytes(b"other"), None);
    assert!(RetrySafetyKind::parse("other").is_err());
    assert!(RetrySafetyKind::from_str("other").is_err());

    assert_eq!(RetryWitnessIdError::members().len(), 3);
    for (idx, &err) in RetryWitnessIdError::members().iter().enumerate() {
        assert_eq!(err.index(), idx);
        assert_eq!(*err.refined_index().as_inner(), idx);
        assert_eq!(RetryWitnessIdError::verus_from_index(idx), Some(err));
        assert_eq!(RetryWitnessIdError::parse(err.as_str()), Ok(err));
        assert_eq!(RetryWitnessIdError::from_str(err.as_str()), Ok(err));
        assert_eq!(RetryWitnessIdError::verus_parse_bytes(err.as_str().as_bytes()), Some(err));
        assert_eq!(err.to_string(), err.as_str());
    }
    assert_eq!(RetryWitnessIdError::verus_from_index(3), None);
    assert_eq!(RetryWitnessIdError::verus_parse_bytes(b"other"), None);
    assert!(RetryWitnessIdError::parse("other").is_err());
    assert!(RetryWitnessIdError::from_str("other").is_err());

    assert_eq!(RetryWitnessId::try_new(0), Err(RetryWitnessIdError::Zero));
    assert_eq!(RetryWitnessId::try_new(MAX_I64_U64 + 1), Err(RetryWitnessIdError::ExceedsMax));
    assert_eq!(RetryWitnessId::from_str("0"), Err(RetryWitnessIdError::Zero));
    assert_eq!(
        RetryWitnessId::from_str("9223372036854775808"),
        Err(RetryWitnessIdError::ExceedsMax)
    );
    assert_eq!(RetryWitnessId::from_str("bad"), Err(RetryWitnessIdError::InvalidSyntax));
    assert_eq!(RetryWitnessId::try_from(42u64).map(RetryWitnessId::as_u64), Ok(42));
    assert_eq!(RetryWitnessId::from_str("42").map(RetryWitnessId::as_u64), Ok(42));
    assert_eq!(RetryWitnessId::MAX.as_u64(), MAX_I64_U64);
    assert_eq!(RetryWitnessId::const_new::<42>().as_non_zero().get(), 42);
    assert_eq!(RetryWitnessId::const_new::<42>().to_string(), "42");

    let w42 = RetryWitnessId::const_new::<42>();
    let w99 = RetryWitnessId::const_new::<99>();
    let typed = RetrySafetyEvidence::typed_semantics(w42);
    let policy = RetrySafetyEvidence::explicit_policy(w99);
    assert_eq!(typed.kind(), RetrySafetyKind::TypedSemantics);
    assert_eq!(typed.witness_id(), w42);
    assert_eq!(typed.to_string(), "typed_semantics:42");
    assert_eq!(policy.kind(), RetrySafetyKind::ExplicitPolicy);
    assert_eq!(policy.witness_id(), w99);
    assert_eq!(policy.to_string(), "explicit_policy:99");
    assert_ne!(typed, policy);
}

#[cfg(feature = "serde")]
#[test]
fn domain_types_serde_round_trip() -> Result<(), Box<dyn std::error::Error>> {
    let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<11>());
    let json = serde_json::to_string(&evidence)?;
    assert_eq!(json, r#"{"typed_semantics":11}"#);
    let decoded: RetrySafetyEvidence = serde_json::from_str(&json)?;
    assert_eq!(decoded, evidence);

    let policy = RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<7>());
    let policy_json = serde_json::to_string(&policy)?;
    assert_eq!(policy_json, r#"{"explicit_policy":7}"#);
    assert_eq!(serde_json::from_str::<RetrySafetyEvidence>(&policy_json)?, policy);

    assert!(serde_json::from_str::<RetrySafetyEvidence>("true").is_err());
    assert!(serde_json::from_str::<RetrySafetyEvidence>(r#"{"typed_semantics":0}"#).is_err());
    assert!(
        serde_json::from_str::<RetrySafetyEvidence>(r#"{"explicit_policy":9223372036854775808}"#)
            .is_err()
    );
    assert!(serde_json::from_str::<RetrySafetyEvidence>(r#"{"TypedSemantics":11}"#).is_err());

    let phase = JobPhase::CancelObserved;
    let phase_json = serde_json::to_string(&phase)?;
    assert_eq!(serde_json::from_str::<JobPhase>(&phase_json)?, phase);

    let output_state = ScopeOutputState::Returned;
    let output_json = serde_json::to_string(&output_state)?;
    assert_eq!(serde_json::from_str::<ScopeOutputState>(&output_json)?, output_state);

    let drain_state = ScopeDrainState::Drained;
    let drain_json = serde_json::to_string(&drain_state)?;
    assert_eq!(serde_json::from_str::<ScopeDrainState>(&drain_json)?, drain_state);

    let expansion_state = ExpansionState::Rejected;
    let expansion_json = serde_json::to_string(&expansion_state)?;
    assert_eq!(serde_json::from_str::<ExpansionState>(&expansion_json)?, expansion_state);

    let admissibility = SpliceAdmissibility::Inadmissible;
    let admissibility_json = serde_json::to_string(&admissibility)?;
    assert_eq!(serde_json::from_str::<SpliceAdmissibility>(&admissibility_json)?, admissibility);

    let rejection_reason = SpliceRejectionReason::PlaceLimitExceeded;
    let rejection_json = serde_json::to_string(&rejection_reason)?;
    assert_eq!(serde_json::from_str::<SpliceRejectionReason>(&rejection_json)?, rejection_reason);

    let composite_reason = CompositeEntryRejectionReason::ContextLimitExceeded;
    let composite_json = serde_json::to_string(&composite_reason)?;
    assert_eq!(
        serde_json::from_str::<CompositeEntryRejectionReason>(&composite_json)?,
        composite_reason
    );
    Ok(())
}

#[cfg(feature = "schemars")]
#[test]
fn domain_types_expose_json_schema() {
    let cap_schema = schemars::schema_for!(CapabilityId);
    assert!(cap_schema.as_object().is_some());
    let wf_schema =
        schemars::schema_for!(symbiote_petri::WorkflowNet<CapabilityId, symbiote_petri::GuardTag>);
    assert!(wf_schema.as_object().is_some());
}

mod session_run_salt {
    use core::num::NonZeroU64;
    use core::str::FromStr as _;

    use super::super::SessionRunSalt;

    #[test]
    fn accepts_positive_i64_max_range_and_rejects_zero_or_overflow() {
        let one = SessionRunSalt::const_new::<1>();
        assert_eq!(one.as_inner().get(), 1);
        assert_eq!(NonZeroU64::new(1).and_then(|nz| SessionRunSalt::try_new(nz).ok()), Some(one));
        assert_eq!(SessionRunSalt::from_str("1").ok(), Some(one));
        assert_eq!(one.to_string(), "1");
        assert!(
            NonZeroU64::new(9_223_372_036_854_775_807)
                .is_some_and(|nz| SessionRunSalt::try_new(nz).is_ok())
        );
        assert!(
            NonZeroU64::new(9_223_372_036_854_775_808)
                .is_some_and(|nz| SessionRunSalt::try_new(nz).is_err())
        );
        assert!(SessionRunSalt::from_str("0").is_err());

        #[cfg(feature = "serde")]
        {
            let encoded = serde_json::to_string(&one);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<SessionRunSalt>(&json).ok(), Some(one));
            }
            assert!(serde_json::from_str::<SessionRunSalt>("0").is_err());
        }
    }
}

mod retry_evidence_count {
    use super::super::{MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount};

    #[test]
    fn enforces_zero_to_max_bound_and_increment() {
        assert_eq!(RetryEvidenceCount::ZERO.as_u8(), 0);
        assert_eq!(RetryEvidenceCount::ZERO.as_usize(), 0);
        assert!(RetryEvidenceCount::ZERO.can_record());
        assert_eq!(RetryEvidenceCount::MAX.as_usize(), MAX_RETRY_EVIDENCE_PER_JOB);
        assert!(!RetryEvidenceCount::MAX.can_record());
        assert_eq!(RetryEvidenceCount::MAX.increment(), None);
        assert!(RetryEvidenceCount::try_new(17).is_err());

        let mut cur = RetryEvidenceCount::ZERO;
        for expected in 1..=16u8 {
            let next = cur.increment();
            assert_eq!(next.map(RetryEvidenceCount::as_u8), Some(expected));
            if let Some(updated) = next {
                cur = updated;
            }
        }
        assert_eq!(cur, RetryEvidenceCount::MAX);
        assert_eq!(cur.increment(), None);
    }

    mod from_str {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors FromStr::from_str"
        )]
        mod from_str {
            use core::str::FromStr;

            use super::super::super::super::RetryEvidenceCount;

            #[test]
            fn parses_valid_and_rejects_invalid_strings() {
                assert_eq!(RetryEvidenceCount::from_str("0").ok(), Some(RetryEvidenceCount::ZERO));
                assert_eq!(RetryEvidenceCount::from_str("16").ok(), Some(RetryEvidenceCount::MAX));
                assert!(RetryEvidenceCount::from_str("17").is_err());
                assert!(RetryEvidenceCount::from_str("bad").is_err());
            }
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::super::RetryEvidenceCount;

            #[test]
            fn round_trips_valid_and_rejects_invalid_wire_values() {
                assert_eq!(
                    serde_json::from_str::<RetryEvidenceCount>("16").ok(),
                    Some(RetryEvidenceCount::MAX)
                );
                assert!(serde_json::from_str::<RetryEvidenceCount>("17").is_err());
                assert!(serde_json::from_str::<RetryEvidenceCount>("\"bad\"").is_err());
            }
        }
    }
}

mod session_late_notification_count {
    use super::super::{MAX_LATE_NOTIFICATIONS_PER_SESSION, SessionLateNotificationCount};

    #[test]
    fn enforces_zero_to_max_bound_and_increment() {
        assert_eq!(SessionLateNotificationCount::ZERO.as_u16(), 0);
        assert_eq!(SessionLateNotificationCount::ZERO.as_usize(), 0);
        assert!(SessionLateNotificationCount::ZERO.can_record());
        assert_eq!(
            SessionLateNotificationCount::MAX.as_usize(),
            MAX_LATE_NOTIFICATIONS_PER_SESSION
        );
        assert!(!SessionLateNotificationCount::MAX.can_record());
        assert_eq!(SessionLateNotificationCount::MAX.increment(), None);
        assert!(SessionLateNotificationCount::try_new(513).is_err());

        let mut cur = SessionLateNotificationCount::ZERO;
        for expected in 1..=512u16 {
            let next = cur.increment();
            assert_eq!(next.map(SessionLateNotificationCount::as_u16), Some(expected));
            if let Some(updated) = next {
                cur = updated;
            }
        }
        assert_eq!(cur, SessionLateNotificationCount::MAX);
        assert_eq!(cur.increment(), None);
    }

    mod from_str {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors FromStr::from_str"
        )]
        mod from_str {
            use core::str::FromStr;

            use super::super::super::super::SessionLateNotificationCount;

            #[test]
            fn parses_valid_and_rejects_invalid_strings() {
                assert_eq!(
                    SessionLateNotificationCount::from_str("0").ok(),
                    Some(SessionLateNotificationCount::ZERO)
                );
                assert_eq!(
                    SessionLateNotificationCount::from_str("512").ok(),
                    Some(SessionLateNotificationCount::MAX)
                );
                assert!(SessionLateNotificationCount::from_str("513").is_err());
                assert!(SessionLateNotificationCount::from_str("bad").is_err());
            }
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::super::SessionLateNotificationCount;

            #[test]
            fn round_trips_valid_and_rejects_invalid_wire_values() {
                assert_eq!(
                    serde_json::from_str::<SessionLateNotificationCount>("512").ok(),
                    Some(SessionLateNotificationCount::MAX)
                );
                assert!(serde_json::from_str::<SessionLateNotificationCount>("513").is_err());
                assert!(serde_json::from_str::<SessionLateNotificationCount>("\"bad\"").is_err());
            }
        }
    }
}

mod late_notification_count {
    mod from_str {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors FromStr::from_str"
        )]
        mod from_str {
            use core::str::FromStr;

            use super::super::super::super::LateNotificationCount;

            #[test]
            fn parses_valid_and_rejects_invalid_strings() {
                assert_eq!(
                    LateNotificationCount::from_str("0").ok(),
                    Some(LateNotificationCount::ZERO)
                );
                assert_eq!(
                    LateNotificationCount::from_str("64").ok(),
                    Some(LateNotificationCount::MAX)
                );
                assert!(LateNotificationCount::from_str("65").is_err());
                assert!(LateNotificationCount::from_str("bad").is_err());
            }
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::super::LateNotificationCount;

            #[test]
            fn round_trips_valid_and_rejects_invalid_wire_values() {
                assert_eq!(
                    serde_json::from_str::<LateNotificationCount>("64").ok(),
                    Some(LateNotificationCount::MAX)
                );
                assert!(serde_json::from_str::<LateNotificationCount>("65").is_err());
                assert!(serde_json::from_str::<LateNotificationCount>("\"bad\"").is_err());
            }
        }
    }
}

mod splice_rejection_reason {
    use symbiote_petri::{PlaceId, SpliceError, TransitionId};

    use super::super::SpliceRejectionReason;

    mod from_splice_error {
        use super::*;

        #[test]
        fn classifies_every_splice_error_variant_into_its_rejection_reason() {
            let t1 = TransitionId::const_new::<1>();
            let p1 = PlaceId::const_new::<1>();
            assert_eq!(
                SpliceRejectionReason::from_splice_error(SpliceError::UnknownTargetTransition(t1)),
                SpliceRejectionReason::UnknownTargetTransition
            );
            assert_eq!(
                SpliceRejectionReason::from_splice_error(SpliceError::PlaceLimitExceeded {
                    total: symbiote_petri::MAX_PLACES + 1,
                    max: symbiote_petri::MAX_PLACES,
                }),
                SpliceRejectionReason::PlaceLimitExceeded
            );
            assert_eq!(
                SpliceRejectionReason::from_splice_error(SpliceError::TransitionLimitExceeded {
                    total: symbiote_petri::MAX_TRANSITIONS + 1,
                    max: symbiote_petri::MAX_TRANSITIONS,
                }),
                SpliceRejectionReason::TransitionLimitExceeded
            );
            assert_eq!(
                SpliceRejectionReason::from_splice_error(SpliceError::OutputPortLimitExceeded {
                    transition: t1,
                    count: 65,
                    max: 64
                }),
                SpliceRejectionReason::OutputPortLimitExceeded
            );
            assert_eq!(
                SpliceRejectionReason::from_splice_error(SpliceError::TerminalInDegreeExceeded {
                    place: p1,
                    in_degree: 2
                }),
                SpliceRejectionReason::TerminalInDegreeExceeded
            );
            assert_eq!(
                SpliceRejectionReason::from_splice_error(SpliceError::EmptyTargetOutputs),
                SpliceRejectionReason::InvalidTargetOutputs
            );
            assert_eq!(
                SpliceRejectionReason::from_splice_error(SpliceError::UnknownTargetOutputPlace(p1)),
                SpliceRejectionReason::InvalidTargetOutputs
            );
            assert_eq!(
                SpliceRejectionReason::from_splice_error(SpliceError::TargetOutputTargetsEntry(p1)),
                SpliceRejectionReason::InvalidTargetOutputs
            );
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::SpliceRejectionReason;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<SpliceRejectionReason>("123").is_err());
            }
        }
    }
}

mod fnv1a_128 {
    use super::super::fnv1a_128;

    #[test]
    fn matches_known_fnv1a_128_vectors() {
        assert_eq!(fnv1a_128(b""), 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d);
        assert_eq!(fnv1a_128(b"foobar"), 0x343e_1662_793c_64bf_6f0d_3597_ba44_6f18);
    }
}

mod fnv1a_128_hex {
    use super::super::fnv1a_128_hex;

    #[test]
    fn matches_known_fnv1a_128_hex_vectors() {
        assert_eq!(fnv1a_128_hex(b""), "6c62272e07bb014262b821756295c58d");
        assert_eq!(fnv1a_128_hex(b"foobar"), "343e1662793c64bf6f0d3597ba446f18");
    }
}

mod artifact_digest {
    use core::str::FromStr;

    use verin::DomainType;

    use super::super::ArtifactDigest;

    #[test]
    fn accepts_valid_hex_and_rejects_invalid_length_or_chars() {
        let valid = "0123456789abcdef0123456789abcdef";
        let parsed = ArtifactDigest::try_new(valid.to_owned());
        assert_eq!(parsed.as_ref().map(ArtifactDigest::as_str), Ok(valid));
        assert_eq!(parsed.as_ref().map(|d| d.as_inner().as_str()), Ok(valid));
        assert_eq!(parsed.as_ref().map(ToString::to_string).as_deref(), Ok(valid));
        assert_eq!(ArtifactDigest::from_str(valid).ok(), parsed.clone().ok());
        assert_eq!(ArtifactDigest::try_from(valid).ok(), parsed.clone().ok());
        assert_eq!(parsed.map(ArtifactDigest::into_inner), Ok(valid.to_owned()));
        let _schema = ArtifactDigest::schema();

        assert!(ArtifactDigest::try_new("0".repeat(31)).is_err());
        assert!(ArtifactDigest::try_new("0".repeat(33)).is_err());
        assert!(ArtifactDigest::try_new("A".repeat(32)).is_err());
        assert!(ArtifactDigest::try_new("g".repeat(32)).is_err());
        assert!(ArtifactDigest::from_str("bad").is_err());
    }

    mod from_bytes {
        use super::*;

        #[test]
        fn hashes_payload_deterministically_into_valid_digest() {
            let empty = ArtifactDigest::from_bytes(b"");
            assert_eq!(
                empty.as_ref().map(ArtifactDigest::as_str),
                Ok("6c62272e07bb014262b821756295c58d")
            );
            let first = ArtifactDigest::from_bytes(b"symbiote");
            let second = ArtifactDigest::from_bytes(b"symbiote");
            let other = ArtifactDigest::from_bytes(b"symbiote!");
            assert_eq!(first, second);
            assert_ne!(first, other);
        }
    }

    mod first_hex_byte {
        use super::*;

        #[test]
        fn returns_leading_ascii_hex_byte() {
            let d0 = ArtifactDigest::try_new("0".repeat(32));
            assert_eq!(d0.as_ref().map(ArtifactDigest::first_hex_byte), Ok(b'0'));
            let df = ArtifactDigest::try_new("f".repeat(32));
            assert_eq!(df.as_ref().map(ArtifactDigest::first_hex_byte), Ok(b'f'));
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_wire_values() {
        let digest = ArtifactDigest::from_bytes(b"payload");
        assert!(digest.is_ok());
        if let Ok(d) = digest {
            let encoded = serde_json::to_string(&d);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<ArtifactDigest>(&json).ok(), Some(d));
            }
        }
        assert!(serde_json::from_str::<ArtifactDigest>("\"short\"").is_err());
        assert!(serde_json::from_str::<ArtifactDigest>("123").is_err());
    }
}

#[cfg(feature = "serde")]
mod job_phase {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::JobPhase;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<JobPhase>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod scope_output_state {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::ScopeOutputState;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<ScopeOutputState>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod scope_drain_state {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::ScopeDrainState;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<ScopeDrainState>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod expansion_state {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::ExpansionState;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<ExpansionState>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod splice_admissibility {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::SpliceAdmissibility;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<SpliceAdmissibility>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod composite_entry_rejection_reason {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::CompositeEntryRejectionReason;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<CompositeEntryRejectionReason>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod failure_kind {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::FailureKind;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<FailureKind>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod retry_witness_id_error {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::RetryWitnessIdError;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<RetryWitnessIdError>("123").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod retry_witness_id {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::RetryWitnessId;

            #[test]
            fn rejects_non_integer_wire_values() {
                assert!(serde_json::from_str::<RetryWitnessId>("\"bad\"").is_err());
            }
        }
    }
}

#[cfg(feature = "serde")]
mod retry_safety_kind {
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use super::super::super::RetrySafetyKind;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<RetrySafetyKind>("123").is_err());
            }
        }
    }
}
