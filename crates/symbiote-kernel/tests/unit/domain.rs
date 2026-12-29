use core::num::{NonZeroU16, NonZeroU64};
use core::str::FromStr;

use symbiote_petri::{PlaceId, SpliceError, TransitionId};
use verin::ClosedSet;

use symbiote_kernel::{
    CapabilityId, CompositeEntryRejectionReason, EpochMillis, ExpansionState, FailureKind,
    INITIAL_REVISION_ID, JobId, JobPhase, ROOT_SCOPE_ID, RetrySafetyEvidence, RetrySafetyKind,
    RetryWitnessId, RevisionId, ScopeDrainState, ScopeInstanceId, ScopeOutputState, SessionId,
    SpliceAdmissibility, SpliceRejectionReason,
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
    assert_eq!(SessionId::try_from_u64(1).map(SessionId::as_u64), Some(1));
    assert_eq!(SessionId::try_from_u64(MAX_I64_U64).map(SessionId::as_u64), Some(MAX_I64_U64));
    assert_eq!(SessionId::try_from_u64(0), None);
    assert_eq!(SessionId::try_from_u64(MAX_I64_U64 + 1), None);
    assert!(NonZeroU64::new(MAX_I64_U64 + 1).is_some_and(|nz| SessionId::try_new(nz).is_err()));
    assert_eq!(SessionId::from_str("7").map(SessionId::as_u64), Ok(7));
    assert!(SessionId::from_str("0").is_err());
    assert!(SessionId::from_str("bad").is_err());

    assert_eq!(INITIAL_REVISION_ID.as_u64(), 1);
    assert_eq!(RevisionId::try_from_u64(MAX_I64_U64).map(RevisionId::as_u64), Some(MAX_I64_U64));
    assert_eq!(RevisionId::try_from_u64(0), None);
    assert_eq!(RevisionId::try_from_u64(MAX_I64_U64 + 1), None);
    assert!(NonZeroU64::new(MAX_I64_U64 + 1).is_some_and(|nz| RevisionId::try_new(nz).is_err()));
    assert_eq!(RevisionId::from_str("2").map(RevisionId::as_u64), Ok(2));
    assert!(RevisionId::from_str("0").is_err());
    assert!(RevisionId::from_str("bad").is_err());

    assert_eq!(JobId::try_from_u64(1).map(JobId::as_u64), Some(1));
    assert_eq!(JobId::try_from_u64(MAX_I64_U64).map(JobId::as_u64), Some(MAX_I64_U64));
    assert_eq!(JobId::try_from_u64(0), None);
    assert_eq!(JobId::try_from_u64(MAX_I64_U64 + 1), None);
    assert!(NonZeroU64::new(MAX_I64_U64 + 1).is_some_and(|nz| JobId::try_new(nz).is_err()));
    assert_eq!(JobId::from_str("3").map(JobId::as_u64), Ok(3));
    assert!(JobId::from_str("0").is_err());
    assert!(JobId::from_str("bad").is_err());

    assert_eq!(ROOT_SCOPE_ID.as_u64(), 1);
    assert_eq!(
        ScopeInstanceId::try_from_u64(MAX_I64_U64).map(ScopeInstanceId::as_u64),
        Some(MAX_I64_U64)
    );
    assert_eq!(ScopeInstanceId::try_from_u64(0), None);
    assert_eq!(ScopeInstanceId::try_from_u64(MAX_I64_U64 + 1), None);
    assert!(
        NonZeroU64::new(MAX_I64_U64 + 1).is_some_and(|nz| ScopeInstanceId::try_new(nz).is_err())
    );
    assert_eq!(ScopeInstanceId::from_str("4").map(ScopeInstanceId::as_u64), Ok(4));
    assert!(ScopeInstanceId::from_str("0").is_err());
    assert!(ScopeInstanceId::from_str("bad").is_err());

    assert_eq!(CapabilityId::try_from_u16(1).map(CapabilityId::as_u16), Some(1));
    assert_eq!(CapabilityId::try_from_u16(u16::MAX).map(CapabilityId::as_u16), Some(u16::MAX));
    assert_eq!(CapabilityId::try_from_u16(0), None);
    assert_eq!(
        NonZeroU16::new(1).and_then(|nz| CapabilityId::try_new(nz).ok()).map(CapabilityId::as_u16),
        Some(1)
    );
    assert_eq!(CapabilityId::from_str("5").map(CapabilityId::as_u16), Ok(5));
    assert!(CapabilityId::from_str("0").is_err());
    assert!(CapabilityId::from_str("bad").is_err());

    assert_eq!(symbiote_kernel::LateNotificationCount::ZERO.as_u8(), 0);
    assert_eq!(symbiote_kernel::LateNotificationCount::ZERO.as_usize(), 0);
    assert!(symbiote_kernel::LateNotificationCount::ZERO.can_record());
    assert_eq!(
        symbiote_kernel::LateNotificationCount::MAX.as_usize(),
        symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB
    );
    assert!(!symbiote_kernel::LateNotificationCount::MAX.can_record());
    assert_eq!(symbiote_kernel::LateNotificationCount::MAX.increment(), None);
    assert!(symbiote_kernel::LateNotificationCount::try_new(65).is_err());
    assert_eq!(
        symbiote_kernel::LateNotificationCount::ZERO
            .increment()
            .map(symbiote_kernel::LateNotificationCount::as_u8),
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

    assert_eq!(RetryWitnessId::try_from_u64(0), None);
    assert_eq!(RetryWitnessId::try_from_u64(MAX_I64_U64 + 1), None);
    assert!(
        NonZeroU64::new(MAX_I64_U64 + 1).is_some_and(|nz| RetryWitnessId::try_new(nz).is_err())
    );
    assert!(RetryWitnessId::from_str("0").is_err());
    assert!(RetryWitnessId::from_str("9223372036854775808").is_err());
    assert!(RetryWitnessId::from_str("bad").is_err());
    assert_eq!(
        NonZeroU64::new(42)
            .and_then(|nz| RetryWitnessId::try_from(nz).ok())
            .map(RetryWitnessId::as_u64),
        Some(42)
    );
    assert_eq!(RetryWitnessId::try_from_u64(42).map(RetryWitnessId::as_u64), Some(42));
    assert_eq!(RetryWitnessId::from_str("42").map(RetryWitnessId::as_u64), Ok(42));
    assert_eq!(RetryWitnessId::MAX.as_u64(), MAX_I64_U64);
    assert_eq!(RetryWitnessId::const_new::<42>().as_inner().get(), 42);
    assert_eq!(RetryWitnessId::const_new::<42>().to_string(), "42");
    assert_eq!(RetryWitnessId::from_masked_u64(0), RetryWitnessId::const_new::<1>());
    assert_eq!(
        RetryWitnessId::from_masked_u64(0x8000_0000_0000_0000),
        RetryWitnessId::const_new::<1>()
    );
    assert_eq!(RetryWitnessId::from_masked_u64(u64::MAX), RetryWitnessId::MAX);
    assert_eq!(RetryWitnessId::from_masked_u64(0x8000_0000_0000_002a).as_u64(), 42);
    assert_eq!(RetryWitnessId::from_job_id(JobId::const_new::<42>()).as_u64(), 42);
    assert_eq!(RetryWitnessId::from(JobId::const_new::<1>()), RetryWitnessId::const_new::<1>());
    assert_eq!(
        RetryWitnessId::from(JobId::const_new::<9_223_372_036_854_775_807>()),
        RetryWitnessId::MAX
    );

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

    let session_status = symbiote_kernel::SessionStatus::Completed;
    let session_status_json = serde_json::to_string(&session_status)?;
    assert_eq!(
        serde_json::from_str::<symbiote_kernel::SessionStatus>(&session_status_json)?,
        session_status
    );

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

    use symbiote_kernel::SessionRunSalt;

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
    use symbiote_kernel::{MAX_RETRY_EVIDENCE_PER_JOB, RetryEvidenceCount};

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

            use symbiote_kernel::RetryEvidenceCount;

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
            use symbiote_kernel::RetryEvidenceCount;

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
    use symbiote_kernel::{MAX_LATE_NOTIFICATIONS_PER_SESSION, SessionLateNotificationCount};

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

            use symbiote_kernel::SessionLateNotificationCount;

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
            use symbiote_kernel::SessionLateNotificationCount;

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

            use symbiote_kernel::LateNotificationCount;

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
            use symbiote_kernel::LateNotificationCount;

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

    use symbiote_kernel::SpliceRejectionReason;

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
            use symbiote_kernel::SpliceRejectionReason;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<SpliceRejectionReason>("123").is_err());
            }
        }
    }
}

mod fnv1a_128 {
    use symbiote_kernel::fnv1a_128;

    #[test]
    fn matches_known_fnv1a_128_vectors() {
        assert_eq!(fnv1a_128(b""), 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d);
        assert_eq!(fnv1a_128(b"foobar"), 0x343e_1662_793c_64bf_6f0d_3597_ba44_6f18);
    }
}

mod fnv1a_128_hex {
    use symbiote_kernel::fnv1a_128_hex;

    #[test]
    fn matches_known_fnv1a_128_hex_vectors() {
        assert_eq!(fnv1a_128_hex(b""), "6c62272e07bb014262b821756295c58d");
        assert_eq!(fnv1a_128_hex(b"foobar"), "343e1662793c64bf6f0d3597ba446f18");
    }
}

mod artifact_digest_error {
    use core::str::FromStr;

    use verin::ClosedSet;

    use symbiote_kernel::ArtifactDigestError;

    #[test]
    fn enforces_three_state_closed_set_round_trip() {
        assert_eq!(
            ArtifactDigestError::members(),
            &[
                ArtifactDigestError::UnknownAlgorithm,
                ArtifactDigestError::InvalidLength,
                ArtifactDigestError::InvalidHex,
            ]
        );
        for (idx, &err) in ArtifactDigestError::members().iter().enumerate() {
            assert_eq!(err.index(), idx);
            assert_eq!(*err.refined_index().as_inner(), idx);
            assert_eq!(ArtifactDigestError::verus_from_index(idx), Some(err));
            assert_eq!(ArtifactDigestError::parse(err.as_str()), Ok(err));
            assert_eq!(ArtifactDigestError::from_str(err.as_str()), Ok(err));
            assert_eq!(ArtifactDigestError::verus_parse_bytes(err.as_str().as_bytes()), Some(err));
            assert_eq!(err.to_string(), err.as_str());
        }
        assert_eq!(ArtifactDigestError::verus_from_index(3), None);
        assert_eq!(ArtifactDigestError::verus_parse_bytes(b"other"), None);
        assert!(ArtifactDigestError::parse("other").is_err());
        assert!(ArtifactDigestError::from_str("other").is_err());
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use symbiote_kernel::ArtifactDigestError;

            #[test]
            fn round_trips_valid_and_rejects_non_string_wire_values() {
                assert_eq!(
                    serde_json::from_str::<ArtifactDigestError>("\"unknown_algorithm\"").ok(),
                    Some(ArtifactDigestError::UnknownAlgorithm)
                );
                assert!(serde_json::from_str::<ArtifactDigestError>("123").is_err());
            }
        }
    }
}

mod digest_algorithm {
    use core::str::FromStr;

    use verin::ClosedSet;

    use symbiote_kernel::DigestAlgorithm;

    #[test]
    fn enforces_two_state_closed_set_round_trip() {
        assert_eq!(
            DigestAlgorithm::members(),
            &[DigestAlgorithm::Fnv1a128, DigestAlgorithm::Sha256]
        );
        for (idx, &alg) in DigestAlgorithm::members().iter().enumerate() {
            assert_eq!(alg.index(), idx);
            assert_eq!(*alg.refined_index().as_inner(), idx);
            assert_eq!(DigestAlgorithm::verus_from_index(idx), Some(alg));
            assert_eq!(DigestAlgorithm::parse(alg.as_str()), Ok(alg));
            assert_eq!(DigestAlgorithm::from_str(alg.as_str()), Ok(alg));
            assert_eq!(DigestAlgorithm::verus_parse_bytes(alg.as_str().as_bytes()), Some(alg));
            assert_eq!(alg.to_string(), alg.as_str());
        }
        assert_eq!(DigestAlgorithm::verus_from_index(2), None);
        assert_eq!(DigestAlgorithm::verus_parse_bytes(b"md5"), None);
        assert!(DigestAlgorithm::parse("blake3").is_err());
        assert!(DigestAlgorithm::from_str("sha1").is_err());
    }

    mod prefix {
        use super::DigestAlgorithm;

        #[test]
        fn returns_wire_prefix_with_trailing_colon() {
            assert_eq!(DigestAlgorithm::Fnv1a128.prefix(), "fnv1a128:");
            assert_eq!(DigestAlgorithm::Sha256.prefix(), "sha256:");
        }
    }

    mod is_cryptographic {
        use super::DigestAlgorithm;

        #[test]
        fn distinguishes_sha256_from_legacy_fnv1a128() {
            assert!(!DigestAlgorithm::Fnv1a128.is_cryptographic());
            assert!(DigestAlgorithm::Sha256.is_cryptographic());
        }
    }

    mod hex_len {
        use super::DigestAlgorithm;

        #[test]
        fn returns_exact_hex_length_per_algorithm() {
            assert_eq!(DigestAlgorithm::Fnv1a128.hex_len(), 32);
            assert_eq!(DigestAlgorithm::Sha256.hex_len(), 64);
        }
    }

    mod prefix_len {
        use super::DigestAlgorithm;

        #[test]
        fn returns_exact_prefix_length_per_algorithm() {
            assert_eq!(DigestAlgorithm::Fnv1a128.prefix_len(), 9);
            assert_eq!(DigestAlgorithm::Sha256.prefix_len(), 7);
        }
    }

    mod labeled_len {
        use super::DigestAlgorithm;

        #[test]
        fn returns_prefix_plus_hex_length_per_algorithm() {
            assert_eq!(DigestAlgorithm::Fnv1a128.labeled_len(), 41);
            assert_eq!(DigestAlgorithm::Sha256.labeled_len(), 71);
        }
    }

    #[cfg(feature = "serde")]
    mod deserialize {
        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method selector path mirrors Deserialize::deserialize"
        )]
        mod deserialize {
            use symbiote_kernel::DigestAlgorithm;

            #[test]
            fn round_trips_valid_and_rejects_unknown_or_non_string_wire_values() {
                assert_eq!(
                    serde_json::from_str::<DigestAlgorithm>("\"fnv1a128\"").ok(),
                    Some(DigestAlgorithm::Fnv1a128)
                );
                assert_eq!(
                    serde_json::from_str::<DigestAlgorithm>("\"sha256\"").ok(),
                    Some(DigestAlgorithm::Sha256)
                );
                assert!(serde_json::from_str::<DigestAlgorithm>("\"md5\"").is_err());
                assert!(serde_json::from_str::<DigestAlgorithm>("123").is_err());
            }
        }
    }
}

mod artifact_digest {
    use core::str::FromStr;

    use symbiote_kernel::{ArtifactDigest, ArtifactDigestError, DigestAlgorithm};

    #[test]
    fn accepts_legacy_fnv1a128_labeled_fnv1a128_and_sha256_and_rejects_invalid() {
        let legacy = "0123456789abcdef0123456789abcdef";
        let labeled_fnv = format!("fnv1a128:{legacy}");
        let sha_hex = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let labeled_sha = format!("sha256:{sha_hex}");

        let parsed_legacy = ArtifactDigest::try_new(legacy.to_owned());
        assert_eq!(parsed_legacy.as_ref().map(ArtifactDigest::as_str), Ok(legacy));
        assert_eq!(parsed_legacy.as_ref().map(|d| d.as_inner().as_str()), Ok(legacy));
        assert_eq!(parsed_legacy.as_ref().map(ToString::to_string).as_deref(), Ok(legacy));
        assert_eq!(ArtifactDigest::from_str(legacy).ok(), parsed_legacy.clone().ok());
        assert_eq!(ArtifactDigest::try_from(legacy).ok(), parsed_legacy.clone().ok());
        assert_eq!(ArtifactDigest::try_from(legacy.to_owned()).ok(), parsed_legacy.clone().ok());
        assert_eq!(parsed_legacy.clone().map(ArtifactDigest::into_inner), Ok(legacy.to_owned()));

        let parsed_fnv = ArtifactDigest::try_new(labeled_fnv.clone());
        assert_eq!(parsed_fnv.as_ref().map(ArtifactDigest::as_str), Ok(labeled_fnv.as_str()));
        assert_eq!(parsed_fnv.as_ref().map(ArtifactDigest::hex_str), Ok(legacy));

        let parsed_sha = ArtifactDigest::try_new(labeled_sha.clone());
        assert_eq!(parsed_sha.as_ref().map(ArtifactDigest::as_str), Ok(labeled_sha.as_str()));
        assert_eq!(parsed_sha.as_ref().map(ArtifactDigest::hex_str), Ok(sha_hex));

        // Total ordering compares canonical wire strings.
        assert!(parsed_legacy < parsed_fnv);
        assert!(parsed_fnv < parsed_sha);

        // Wrong lengths fail closed.
        assert_eq!(
            ArtifactDigest::try_new("0".repeat(31)),
            Err(ArtifactDigestError::InvalidLength)
        );
        assert_eq!(
            ArtifactDigest::try_new("0".repeat(33)),
            Err(ArtifactDigestError::InvalidLength)
        );
        assert_eq!(
            ArtifactDigest::try_new("0".repeat(64)),
            Err(ArtifactDigestError::InvalidLength)
        );
        assert_eq!(
            ArtifactDigest::try_new(format!("sha256:{}", "0".repeat(32))),
            Err(ArtifactDigestError::InvalidLength)
        );
        assert_eq!(
            ArtifactDigest::try_new(format!("sha256:{}", "0".repeat(63))),
            Err(ArtifactDigestError::InvalidLength)
        );
        assert_eq!(
            ArtifactDigest::try_new(format!("fnv1a128:{}", "0".repeat(64))),
            Err(ArtifactDigestError::InvalidLength)
        );

        // Invalid hex bytes across every ASCII bucket fail closed.
        assert_eq!(ArtifactDigest::try_new(" ".repeat(32)), Err(ArtifactDigestError::InvalidHex));
        assert_eq!(ArtifactDigest::try_new("A".repeat(32)), Err(ArtifactDigestError::InvalidHex));
        assert_eq!(ArtifactDigest::try_new("g".repeat(32)), Err(ArtifactDigestError::InvalidHex));
        assert_eq!(
            ArtifactDigest::try_new(format!("sha256:{}", "A".repeat(64))),
            Err(ArtifactDigestError::InvalidHex)
        );
        assert_eq!(
            ArtifactDigest::try_new(format!("fnv1a128:{}", "g".repeat(32))),
            Err(ArtifactDigestError::InvalidHex)
        );

        // Unknown algorithm prefixes fail closed (including same-length 6-char and 8-char prefixes).
        assert_eq!(
            ArtifactDigest::try_new(format!("md5:{legacy}")),
            Err(ArtifactDigestError::UnknownAlgorithm)
        );
        assert_eq!(
            ArtifactDigest::try_new(format!("sha1:{}", "0".repeat(40))),
            Err(ArtifactDigestError::UnknownAlgorithm)
        );
        assert_eq!(
            ArtifactDigest::try_new(format!("blake2:{sha_hex}")),
            Err(ArtifactDigestError::UnknownAlgorithm)
        );
        assert_eq!(
            ArtifactDigest::try_new(format!("blake3:{sha_hex}")),
            Err(ArtifactDigestError::UnknownAlgorithm)
        );
        assert_eq!(
            ArtifactDigest::try_new(format!("SHA256:{sha_hex}")),
            Err(ArtifactDigestError::UnknownAlgorithm)
        );
        assert_eq!(
            ArtifactDigest::try_new(format!("xxhash64:{legacy}")),
            Err(ArtifactDigestError::UnknownAlgorithm)
        );
        assert_eq!(
            ArtifactDigest::try_new(format!(":{legacy}")),
            Err(ArtifactDigestError::UnknownAlgorithm)
        );
        assert!(ArtifactDigest::from_str("bad").is_err());
    }

    mod from_bytes {
        use super::*;

        #[test]
        fn hashes_payload_deterministically_into_legacy_unlabeled_digest() {
            let empty = ArtifactDigest::from_bytes(b"");
            assert_eq!(
                empty.as_ref().map(ArtifactDigest::as_str),
                Ok("6c62272e07bb014262b821756295c58d")
            );
            assert_eq!(
                empty.as_ref().map(ArtifactDigest::algorithm),
                Ok(DigestAlgorithm::Fnv1a128)
            );
            assert_eq!(empty.as_ref().map(ArtifactDigest::is_labeled), Ok(false));
            assert_eq!(empty.as_ref().map(ArtifactDigest::is_cryptographic), Ok(false));
            let first = ArtifactDigest::from_bytes(b"symbiote");
            let second = ArtifactDigest::from_bytes(b"symbiote");
            let other = ArtifactDigest::from_bytes(b"symbiote!");
            assert_eq!(first, second);
            assert_ne!(first, other);
        }
    }

    mod fnv1a128_from_bytes {
        use super::*;

        #[test]
        fn hashes_payload_into_labeled_fnv1a128_digest() {
            let empty = ArtifactDigest::fnv1a128_from_bytes(b"");
            assert_eq!(
                empty.as_ref().map(ArtifactDigest::as_str),
                Ok("fnv1a128:6c62272e07bb014262b821756295c58d")
            );
            assert_eq!(
                empty.as_ref().map(ArtifactDigest::algorithm),
                Ok(DigestAlgorithm::Fnv1a128)
            );
            assert_eq!(empty.as_ref().map(ArtifactDigest::is_labeled), Ok(true));
            assert_eq!(empty.as_ref().map(ArtifactDigest::is_cryptographic), Ok(false));
        }
    }

    mod sha256_from_bytes {
        use super::*;

        #[test]
        fn hashes_payload_into_labeled_sha256_digest() {
            let empty = ArtifactDigest::sha256_from_bytes(b"");
            assert_eq!(
                empty.as_ref().map(ArtifactDigest::as_str),
                Ok("sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
            );
            assert_eq!(empty.as_ref().map(ArtifactDigest::algorithm), Ok(DigestAlgorithm::Sha256));
            assert_eq!(empty.as_ref().map(ArtifactDigest::is_labeled), Ok(true));
            assert_eq!(empty.as_ref().map(ArtifactDigest::is_cryptographic), Ok(true));
        }
    }

    mod from_bytes_with_algorithm {
        use super::*;

        #[test]
        fn dispatches_to_labeled_digest_for_each_algorithm() {
            assert_eq!(
                ArtifactDigest::from_bytes_with_algorithm(DigestAlgorithm::Fnv1a128, b"abc"),
                ArtifactDigest::fnv1a128_from_bytes(b"abc")
            );
            assert_eq!(
                ArtifactDigest::from_bytes_with_algorithm(DigestAlgorithm::Sha256, b"abc"),
                ArtifactDigest::sha256_from_bytes(b"abc")
            );
        }
    }

    mod verify_bytes {
        use super::*;

        #[test]
        fn verifies_exact_payload_and_rejects_tampering_across_all_digest_forms() {
            let payload = b"untrusted-plan-and-provider-output";
            let tampered = b"untrusted-plan-and-provider-outpuT";

            let legacy = ArtifactDigest::from_bytes(payload);
            let labeled_fnv = ArtifactDigest::fnv1a128_from_bytes(payload);
            let labeled_sha = ArtifactDigest::sha256_from_bytes(payload);

            assert_eq!(legacy.as_ref().map(|d| d.verify_bytes(payload)), Ok(true));
            assert_eq!(legacy.as_ref().map(|d| d.verify_bytes(tampered)), Ok(false));
            assert_eq!(labeled_fnv.as_ref().map(|d| d.verify_bytes(payload)), Ok(true));
            assert_eq!(labeled_fnv.as_ref().map(|d| d.verify_bytes(tampered)), Ok(false));
            assert_eq!(labeled_sha.as_ref().map(|d| d.verify_bytes(payload)), Ok(true));
            assert_eq!(labeled_sha.as_ref().map(|d| d.verify_bytes(tampered)), Ok(false));
        }

        #[test]
        fn rejects_every_single_position_sha256_hex_mismatch_and_length_drift() {
            let empty = ArtifactDigest::sha256_from_bytes(b"");
            assert_eq!(empty.as_ref().map(|d| d.verify_bytes(b"")), Ok(true));
            assert_eq!(empty.as_ref().map(|d| d.verify_bytes(b"x")), Ok(false));

            let payload = b"sha256";
            let digest = ArtifactDigest::sha256_from_bytes(payload);
            assert_eq!(digest.as_ref().map(|d| d.verify_bytes(payload)), Ok(true));
            assert_eq!(digest.as_ref().map(|d| d.verify_bytes(b"sha257")), Ok(false));
            assert_eq!(digest.as_ref().map(|d| d.verify_bytes(b"sha25")), Ok(false));

            if let Ok(valid) = digest {
                let original = valid.hex_str().as_bytes();
                assert_eq!(original.len(), 64);
                for pos in 0..64 {
                    let mut bytes = original.to_vec();
                    bytes[pos] = if bytes[pos] == b'0' { b'1' } else { b'0' };
                    let altered_hex = String::from_utf8(bytes).ok();
                    let altered = altered_hex
                        .and_then(|hex| ArtifactDigest::try_new(format!("sha256:{hex}")).ok());
                    assert_eq!(altered.as_ref().map(|d| d.verify_bytes(payload)), Some(false));
                }
            }
        }
    }

    mod storage_file_name {
        use super::*;

        #[test]
        fn encodes_portable_filenames_without_colons_for_labeled_digests() {
            let legacy = ArtifactDigest::from_bytes(b"");
            let labeled_fnv = ArtifactDigest::fnv1a128_from_bytes(b"");
            let labeled_sha = ArtifactDigest::sha256_from_bytes(b"");

            assert_eq!(
                legacy.as_ref().map(ArtifactDigest::storage_file_name).as_deref(),
                Ok("6c62272e07bb014262b821756295c58d")
            );
            assert_eq!(
                labeled_fnv.as_ref().map(ArtifactDigest::storage_file_name).as_deref(),
                Ok("fnv1a128_6c62272e07bb014262b821756295c58d")
            );
            assert_eq!(
                labeled_sha.as_ref().map(ArtifactDigest::storage_file_name).as_deref(),
                Ok("sha256_e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
            );
        }
    }

    mod from_storage_file_name {
        use super::*;

        #[test]
        fn round_trips_portable_filenames_and_rejects_colons_or_unknown_prefixes() {
            for digest in [
                ArtifactDigest::from_bytes(b"roundtrip"),
                ArtifactDigest::fnv1a128_from_bytes(b"roundtrip"),
                ArtifactDigest::sha256_from_bytes(b"roundtrip"),
            ] {
                assert!(digest.is_ok());
                if let Ok(d) = digest {
                    let name = d.storage_file_name();
                    assert!(!name.contains(':'));
                    assert!(!name.contains('-'));
                    assert_eq!(ArtifactDigest::from_storage_file_name(&name), Ok(d));
                }
            }

            assert_eq!(
                ArtifactDigest::from_storage_file_name(
                    "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
                ),
                Err(ArtifactDigestError::UnknownAlgorithm)
            );
            assert_eq!(
                ArtifactDigest::from_storage_file_name("md5_0123456789abcdef0123456789abcdef"),
                Err(ArtifactDigestError::UnknownAlgorithm)
            );
            assert_eq!(
                ArtifactDigest::from_storage_file_name("sha256_short"),
                Err(ArtifactDigestError::InvalidLength)
            );
            assert_eq!(
                ArtifactDigest::from_storage_file_name("short"),
                Err(ArtifactDigestError::InvalidLength)
            );
        }
    }

    mod first_hex_byte {
        use super::*;

        #[test]
        fn returns_leading_ascii_hex_byte_for_legacy_and_labeled_digests() {
            let d0 = ArtifactDigest::try_new("0".repeat(32));
            assert_eq!(d0.as_ref().map(ArtifactDigest::first_hex_byte), Ok(b'0'));
            let df = ArtifactDigest::try_new("f".repeat(32));
            assert_eq!(df.as_ref().map(ArtifactDigest::first_hex_byte), Ok(b'f'));
            let labeled_fnv = ArtifactDigest::try_new(format!("fnv1a128:{}", "a".repeat(32)));
            assert_eq!(labeled_fnv.as_ref().map(ArtifactDigest::first_hex_byte), Ok(b'a'));
            let labeled_sha = ArtifactDigest::try_new(format!("sha256:{}", "9".repeat(64)));
            assert_eq!(labeled_sha.as_ref().map(ArtifactDigest::first_hex_byte), Ok(b'9'));
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_wire_values() {
        for digest in [
            ArtifactDigest::from_bytes(b"payload"),
            ArtifactDigest::fnv1a128_from_bytes(b"payload"),
            ArtifactDigest::sha256_from_bytes(b"payload"),
        ] {
            assert!(digest.is_ok());
            if let Ok(d) = digest {
                let encoded = serde_json::to_string(&d);
                assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    assert_eq!(serde_json::from_str::<ArtifactDigest>(&json).ok(), Some(d));
                }
            }
        }
        assert!(serde_json::from_str::<ArtifactDigest>("\"short\"").is_err());
        assert!(
            serde_json::from_str::<ArtifactDigest>("\"md5:0123456789abcdef0123456789abcdef\"")
                .is_err()
        );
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
            use symbiote_kernel::JobPhase;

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
            use symbiote_kernel::ScopeOutputState;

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
            use symbiote_kernel::ScopeDrainState;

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
            use symbiote_kernel::ExpansionState;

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
            use symbiote_kernel::SpliceAdmissibility;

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
            use symbiote_kernel::CompositeEntryRejectionReason;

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
            use symbiote_kernel::FailureKind;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<FailureKind>("123").is_err());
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
            use symbiote_kernel::RetryWitnessId;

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
            use symbiote_kernel::RetrySafetyKind;

            #[test]
            fn rejects_non_string_wire_values() {
                assert!(serde_json::from_str::<RetrySafetyKind>("123").is_err());
            }
        }
    }
}

mod job_lifecycle {
    use symbiote_event_log::EventId;

    use symbiote_kernel::{EpochMillis, JobLifecycle, JobPhase};

    fn sample_lifecycles() -> Option<[JobLifecycle; 16]> {
        let e1 = EventId::try_new(1, 1).ok()?;
        let e2 = EventId::try_new(1, 2).ok()?;
        let e3 = EventId::try_new(2, 3).ok()?;
        let dl = EpochMillis::from_millis(9_000);
        Some([
            JobLifecycle::Created,
            JobLifecycle::Submitted { cancel_request: None },
            JobLifecycle::Submitted { cancel_request: Some(e2) },
            JobLifecycle::Running { cancel_request: None },
            JobLifecycle::Running { cancel_request: Some(e2) },
            JobLifecycle::InDoubt { in_doubt_event: e1, cancel_request: None },
            JobLifecycle::InDoubt { in_doubt_event: e1, cancel_request: Some(e2) },
            JobLifecycle::CancelObserved {
                cancel_event: e2,
                ack_event: e3,
                bounding_deadline: None,
            },
            JobLifecycle::CancelObserved {
                cancel_event: e2,
                ack_event: e3,
                bounding_deadline: Some(dl),
            },
            JobLifecycle::Succeeded { cancel_request: None },
            JobLifecycle::Succeeded { cancel_request: Some(e2) },
            JobLifecycle::Failed { cancel_request: None },
            JobLifecycle::Failed { cancel_request: Some(e2) },
            JobLifecycle::Cancelled { cancel_request: None },
            JobLifecycle::Cancelled { cancel_request: Some(e2) },
            JobLifecycle::Retried,
        ])
    }

    mod phase {
        use super::*;

        #[test]
        fn projects_every_variant_to_matching_wire_phase() {
            let expected = [
                JobPhase::Created,
                JobPhase::Submitted,
                JobPhase::Submitted,
                JobPhase::Running,
                JobPhase::Running,
                JobPhase::InDoubt,
                JobPhase::InDoubt,
                JobPhase::CancelObserved,
                JobPhase::CancelObserved,
                JobPhase::Succeeded,
                JobPhase::Succeeded,
                JobPhase::Failed,
                JobPhase::Failed,
                JobPhase::Cancelled,
                JobPhase::Cancelled,
                JobPhase::Retried,
            ];
            let checked = sample_lifecycles().map(|samples| {
                for (lifecycle, phase) in samples.into_iter().zip(expected) {
                    assert_eq!(lifecycle.phase(), phase);
                    assert_eq!(lifecycle.is_admitted(), phase.is_admitted());
                    assert_eq!(lifecycle.is_open(), phase.is_open());
                    assert_eq!(lifecycle.is_terminal(), phase.is_terminal());
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod can_retry {
        use super::*;

        #[test]
        fn permits_only_uncancelled_jobs_in_doubt_or_failed() -> Result<(), &'static str> {
            let samples = sample_lifecycles().ok_or("invalid lifecycle sample")?;

            let eligible: Vec<_> = samples
                .into_iter()
                .filter(|job| job.can_retry())
                .map(|job| (job.phase(), job.cancel_requested_event()))
                .collect();

            assert_eq!(eligible, [(JobPhase::InDoubt, None), (JobPhase::Failed, None)]);
            Ok(())
        }
    }

    mod cancel_requested_event {
        use super::*;

        #[test]
        fn extracts_held_cancel_event_and_witnesses_for_every_variant() {
            let checked = (|| -> Option<()> {
                let e1 = EventId::try_new(1, 1).ok()?;
                let e2 = EventId::try_new(1, 2).ok()?;
                let e3 = EventId::try_new(2, 3).ok()?;
                let dl = EpochMillis::from_millis(9_000);

                assert_eq!(JobLifecycle::Created.cancel_requested_event(), None);
                assert!(!JobLifecycle::Created.is_cancel_requested());
                assert_eq!(JobLifecycle::Created.in_doubt_event(), None);
                assert_eq!(JobLifecycle::Created.cancel_acknowledged_event(), None);
                assert_eq!(JobLifecycle::Created.cancel_observed_deadline(), None);

                let in_doubt_plain =
                    JobLifecycle::InDoubt { in_doubt_event: e1, cancel_request: None };
                assert_eq!(in_doubt_plain.in_doubt_event(), Some(e1));
                assert_eq!(in_doubt_plain.cancel_requested_event(), None);

                let in_doubt_cancel =
                    JobLifecycle::InDoubt { in_doubt_event: e1, cancel_request: Some(e2) };
                assert_eq!(in_doubt_cancel.in_doubt_event(), Some(e1));
                assert_eq!(in_doubt_cancel.cancel_requested_event(), Some(e2));
                assert!(in_doubt_cancel.is_cancel_requested());

                let observed = JobLifecycle::CancelObserved {
                    cancel_event: e2,
                    ack_event: e3,
                    bounding_deadline: Some(dl),
                };
                assert_eq!(observed.cancel_requested_event(), Some(e2));
                assert_eq!(observed.cancel_acknowledged_event(), Some(e3));
                assert_eq!(observed.cancel_observed_deadline(), Some(dl));
                assert_eq!(observed.in_doubt_event(), None);

                assert_eq!(JobLifecycle::Retried.cancel_requested_event(), None);
                assert!(!JobLifecycle::Retried.is_cancel_requested());
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    #[cfg(feature = "serde")]
    mod serialize {
        use super::*;

        #[test]
        fn round_trips_all_variants_and_rejects_invalid_and_wrong_types() {
            let checked = sample_lifecycles().map(|samples| {
                for lifecycle in samples {
                    let json = serde_json::to_string(&lifecycle);
                    assert!(json.is_ok());
                    if let Ok(encoded) = json {
                        assert_eq!(
                            serde_json::from_str::<JobLifecycle>(&encoded).ok(),
                            Some(lifecycle)
                        );
                    }
                }
            });
            assert_eq!(checked, Some(()));
            assert!(serde_json::from_str::<JobLifecycle>(r#"{"phase":"unknown"}"#).is_err());
            assert!(serde_json::from_str::<JobLifecycle>(r#"{"phase":"in_doubt"}"#).is_err());
            assert!(
                serde_json::from_str::<JobLifecycle>(r#"{"phase":"cancel_observed"}"#).is_err()
            );
            assert!(
                serde_json::from_str::<JobLifecycle>(r#"{"phase":"created","extra":1}"#).is_err()
            );
            assert!(serde_json::from_str::<JobLifecycle>("42").is_err());
        }
    }
}

mod coordinator_steering_state {
    use core::str::FromStr as _;

    use verin::ClosedSet as _;

    use symbiote_kernel::CoordinatorSteeringState;

    mod allows_admissions {
        use super::*;

        #[test]
        fn partitions_running_and_paused_wire_forms() {
            assert_eq!(CoordinatorSteeringState::default(), CoordinatorSteeringState::Running);
            assert!(CoordinatorSteeringState::Running.allows_admissions());
            assert!(!CoordinatorSteeringState::Paused.allows_admissions());
            assert_eq!(
                CoordinatorSteeringState::parse("running"),
                Ok(CoordinatorSteeringState::Running)
            );
            assert_eq!(
                CoordinatorSteeringState::from_str("paused"),
                Ok(CoordinatorSteeringState::Paused)
            );
            assert!(CoordinatorSteeringState::parse("invalid").is_err());
        }
    }

    mod is_paused {
        use super::*;

        #[test]
        fn matches_negation_of_allows_admissions() {
            for (idx, &state) in CoordinatorSteeringState::members().iter().enumerate() {
                assert_eq!(state.index(), idx);
                assert_eq!(*state.refined_index().as_inner(), idx);
                assert_eq!(CoordinatorSteeringState::verus_from_index(idx), Some(state));
                assert_eq!(
                    CoordinatorSteeringState::verus_parse_bytes(state.as_str().as_bytes()),
                    Some(state)
                );
                assert_eq!(state.to_string(), state.as_str());
                assert_eq!(state.is_paused(), !state.allows_admissions());
                #[cfg(feature = "serde")]
                {
                    let encoded = serde_json::to_string(&state).ok();
                    assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<CoordinatorSteeringState>(s).ok()),
                        Some(state)
                    );
                }
            }
            assert_eq!(CoordinatorSteeringState::verus_from_index(2), None);
            assert_eq!(CoordinatorSteeringState::verus_parse_bytes(b"other"), None);
            assert!(CoordinatorSteeringState::from_str("other").is_err());
            #[cfg(feature = "serde")]
            {
                assert!(serde_json::from_str::<CoordinatorSteeringState>("\"other\"").is_err());
                assert!(serde_json::from_str::<CoordinatorSteeringState>("123").is_err());
            }
        }
    }
}

mod steering_guidance {
    use core::str::FromStr as _;

    use symbiote_kernel::{MAX_STEERING_GUIDANCE_BYTES, SteeringGuidance};

    mod try_new {
        use super::*;

        #[test]
        fn trims_ascii_whitespace_and_rejects_empty_or_oversized() {
            let valid = SteeringGuidance::try_new("  focus tests  ".to_owned());
            assert_eq!(valid.as_ref().map(SteeringGuidance::as_str), Ok("focus tests"));
            assert_eq!(valid.as_ref().map(ToString::to_string).as_deref(), Ok("focus tests"));
            assert_eq!(SteeringGuidance::from_str("  focus tests  "), valid);
            #[cfg(feature = "serde")]
            {
                if let Ok(ref guidance) = valid {
                    let encoded = serde_json::to_string(guidance).ok();
                    assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<SteeringGuidance>(s).ok()),
                        Some(guidance.clone())
                    );
                }
                assert!(serde_json::from_str::<SteeringGuidance>("\"   \"").is_err());
                assert!(serde_json::from_str::<SteeringGuidance>("123").is_err());
            }
            assert_eq!(valid.map(SteeringGuidance::into_inner).as_deref(), Ok("focus tests"));
            assert!(SteeringGuidance::try_new("   ".to_owned()).is_err());
            assert!(SteeringGuidance::from_str("   ").is_err());
            assert!(SteeringGuidance::try_new("a".repeat(MAX_STEERING_GUIDANCE_BYTES)).is_ok());
            assert!(
                SteeringGuidance::try_new("a".repeat(MAX_STEERING_GUIDANCE_BYTES + 1)).is_err()
            );
        }
    }
}

mod consumed_guidance_count {
    use core::num::NonZeroU8;

    use symbiote_kernel::{ConsumedGuidanceCount, MAX_PENDING_STEERING_GUIDANCE};

    mod from_len {
        use super::*;

        #[test]
        fn accepts_positive_counts_up_to_max_and_rejects_zero_or_overflow() {
            assert_eq!(ConsumedGuidanceCount::from_len(0), None);
            assert_eq!(ConsumedGuidanceCount::from_len(MAX_PENDING_STEERING_GUIDANCE + 1), None);
            let one = ConsumedGuidanceCount::from_len(1);
            assert_eq!(one.map(ConsumedGuidanceCount::as_u8), Some(1));
            assert_eq!(one.map(ConsumedGuidanceCount::as_usize), Some(1));
            let max = ConsumedGuidanceCount::from_len(MAX_PENDING_STEERING_GUIDANCE);
            assert_eq!(max.map(ConsumedGuidanceCount::as_u8), Some(64));
            assert_eq!(max.map(ConsumedGuidanceCount::as_usize), Some(64));
            assert_eq!(max.map(|c| c.to_string()).as_deref(), Some("64"));
            assert_eq!(max.map(ConsumedGuidanceCount::into_inner), NonZeroU8::new(64));
            if let Some(nz1) = NonZeroU8::new(1) {
                assert_eq!(
                    ConsumedGuidanceCount::try_from(nz1),
                    Ok(ConsumedGuidanceCount::const_new::<1>())
                );
            }
            if let Some(nz65) = NonZeroU8::new(65) {
                assert!(ConsumedGuidanceCount::try_new(nz65).is_err());
            }
            #[cfg(feature = "serde")]
            {
                if let Some(c) = max {
                    let encoded = serde_json::to_string(&c).ok();
                    assert_eq!(encoded.as_deref(), Some("64"));
                    assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<ConsumedGuidanceCount>(s).ok()),
                        Some(c)
                    );
                }
                assert!(serde_json::from_str::<ConsumedGuidanceCount>("0").is_err());
                assert!(serde_json::from_str::<ConsumedGuidanceCount>("65").is_err());
                assert!(serde_json::from_str::<ConsumedGuidanceCount>("\"1\"").is_err());
            }
        }
    }
}

mod pending_steering_guidance {
    use symbiote_kernel::{
        ConsumedGuidanceCount, MAX_PENDING_STEERING_GUIDANCE, PendingSteeringGuidance,
        SteeringGuidance,
    };

    mod try_push {
        use super::*;

        #[test]
        fn preserves_fifo_order_bounds_capacity_and_drains_cleanly() {
            let checked = (|| -> Option<()> {
                let mut queue = PendingSteeringGuidance::default();
                assert!(queue.is_empty());
                assert_eq!(queue.len(), 0);
                assert!(queue.can_push());
                assert_eq!(queue.consumed_count(), None);
                assert_eq!(queue.as_slice(), []);

                for idx in 0..MAX_PENDING_STEERING_GUIDANCE {
                    let entry = SteeringGuidance::try_new(format!("g-{idx}")).ok()?;
                    assert!(queue.try_push(entry));
                    assert_eq!(queue.len(), idx + 1);
                }
                assert!(!queue.can_push());
                assert_eq!(queue.consumed_count(), Some(ConsumedGuidanceCount::const_new::<64>()));
                let overflow = SteeringGuidance::try_new("overflow".to_owned()).ok()?;
                assert!(!queue.try_push(overflow));
                assert_eq!(queue.len(), MAX_PENDING_STEERING_GUIDANCE);

                let cloned = queue.clone();
                assert_eq!(cloned, queue);

                let drained = queue.take_all();
                assert_eq!(drained.len(), MAX_PENDING_STEERING_GUIDANCE);
                assert_eq!(drained.first().map(SteeringGuidance::as_str), Some("g-0"));
                assert_eq!(drained.last().map(SteeringGuidance::as_str), Some("g-63"));
                assert!(queue.is_empty());
                assert_eq!(queue.consumed_count(), None);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

mod session_status {
    use core::str::FromStr;

    use verin::ClosedSet;

    use symbiote_kernel::SessionStatus;

    mod is_active {
        use super::*;

        #[test]
        fn partitions_active_and_terminal_variants_with_round_trip_wire_names() {
            assert_eq!(SessionStatus::members().len(), 3);
            assert!(SessionStatus::Active.is_active());
            assert!(!SessionStatus::Active.is_terminal());
            assert!(!SessionStatus::Completed.is_active());
            assert!(SessionStatus::Completed.is_terminal());
            assert!(!SessionStatus::Cancelled.is_active());
            assert!(SessionStatus::Cancelled.is_terminal());

            for (idx, &status) in SessionStatus::members().iter().enumerate() {
                assert_eq!(status.index(), idx);
                assert_eq!(SessionStatus::verus_from_index(idx), Some(status));
                assert_eq!(
                    SessionStatus::verus_parse_bytes(status.as_str().as_bytes()),
                    Some(status)
                );
                assert_eq!(SessionStatus::parse(status.as_str()), Ok(status));
                assert_eq!(SessionStatus::from_str(status.as_str()), Ok(status));
                assert_eq!(status.to_string(), status.as_str());
                #[cfg(feature = "serde")]
                {
                    let encoded = serde_json::to_string(&status).ok();
                    assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<SessionStatus>(s).ok()),
                        Some(status)
                    );
                }
            }
            assert_eq!(SessionStatus::verus_from_index(SessionStatus::members().len()), None);
            assert_eq!(SessionStatus::verus_parse_bytes(b"unknown"), None);
            assert!(SessionStatus::parse("unknown").is_err());
            assert!(SessionStatus::from_str("unknown").is_err());
            assert!(SessionStatus::Active < SessionStatus::Completed);
            assert!(SessionStatus::Completed < SessionStatus::Cancelled);
            let mut status_set = std::collections::BTreeSet::new();
            let mut status_hash = std::collections::HashSet::new();
            for &status in SessionStatus::members() {
                status_set.insert(status);
                status_hash.insert(status);
            }
            assert_eq!(status_set.len(), 3);
            assert_eq!(status_hash.len(), 3);
            #[cfg(feature = "serde")]
            {
                assert!(serde_json::from_str::<SessionStatus>("\"unknown\"").is_err());
                assert!(serde_json::from_str::<SessionStatus>("123").is_err());
            }
            assert_eq!(
                symbiote_kernel::ConsumedGuidanceCount::from_str("1"),
                Ok(symbiote_kernel::ConsumedGuidanceCount::const_new::<1>())
            );
            assert!(symbiote_kernel::ConsumedGuidanceCount::from_str("0").is_err());
            #[cfg(feature = "schemars")]
            assert!(schemars::schema_for!(SessionStatus).as_object().is_some());
        }
    }

    mod is_terminal {
        use super::*;

        #[test]
        fn complements_is_active_for_every_member() {
            for &status in SessionStatus::members() {
                assert_ne!(status.is_active(), status.is_terminal());
            }
        }
    }
}
