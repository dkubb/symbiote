use core::str::FromStr;

use symbiote_kernel::SessionId;
use verin::{ClosedSet, DomainType};

use super::{
    ArtifactDigest, ArtifactStatus, CorruptLogReason, FormatVersion, InvalidRecordReason,
    LogDigestStatus, LogTailHealth, PersistedArtifactKind, SessionBinding, SessionOriginDigest,
    SessionRunSalt, StoreCapacityResource, StoreCausalRefusalKind, StoreErrorKind,
    StoreFailureClass, StoreIdentityTarget, StoreIoErrorKind, StoreIoOp, StoreKind, StorePathError,
    StoreRollbackPhase, StoreUnsupportedOperation, TickKind, TickMode, UnsupportedFormatVersion,
    WorkerJobOwnership, WorkerRetentionState, WorkerSessionError, WorkerSessionSlot,
    check_line_digest_requirement, fnv1a_128_hex,
};

mod fnv1a_128_hex {
    use super::*;

    #[test]
    fn matches_known_fnv1a_128_test_vectors() {
        assert_eq!(fnv1a_128_hex(b""), "6c62272e07bb014262b821756295c58d");
        assert_eq!(fnv1a_128_hex(b"foobar"), "343e1662793c64bf6f0d3597ba446f18");
    }
}

mod artifact_digest {
    use super::*;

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

mod artifact_status {
    use super::*;

    #[test]
    fn enforces_five_state_closed_set_wire_round_trip() {
        assert_eq!(
            ArtifactStatus::members(),
            &[
                ArtifactStatus::Available,
                ArtifactStatus::TransientlyUnavailable,
                ArtifactStatus::DurablyMissing,
                ArtifactStatus::Invalid,
                ArtifactStatus::Redacted,
            ]
        );
        for (idx, &status) in ArtifactStatus::members().iter().enumerate() {
            assert_eq!(status.index(), idx);
            assert_eq!(*status.refined_index().as_inner(), idx);
            assert_eq!(ArtifactStatus::verus_from_index(idx), Some(status));
            assert_eq!(ArtifactStatus::parse(status.as_str()), Ok(status));
            assert_eq!(ArtifactStatus::from_str(status.as_str()), Ok(status));
            assert_eq!(ArtifactStatus::verus_parse_bytes(status.as_str().as_bytes()), Some(status));
            assert_eq!(status.to_string(), status.as_str());
        }
        assert_eq!(ArtifactStatus::verus_from_index(5), None);
        assert_eq!(ArtifactStatus::verus_parse_bytes(b"unknown"), None);
        assert!(ArtifactStatus::parse("unknown").is_err());
        assert!(ArtifactStatus::from_str("unknown").is_err());
    }

    mod is_available {
        use super::*;

        #[test]
        fn returns_true_only_for_available() {
            assert!(ArtifactStatus::Available.is_available());
            assert!(!ArtifactStatus::TransientlyUnavailable.is_available());
            assert!(!ArtifactStatus::DurablyMissing.is_available());
            assert!(!ArtifactStatus::Invalid.is_available());
            assert!(!ArtifactStatus::Redacted.is_available());
        }
    }

    mod is_retryable {
        use super::*;

        #[test]
        fn returns_true_only_for_transiently_unavailable() {
            assert!(!ArtifactStatus::Available.is_retryable());
            assert!(ArtifactStatus::TransientlyUnavailable.is_retryable());
            assert!(!ArtifactStatus::DurablyMissing.is_retryable());
            assert!(!ArtifactStatus::Invalid.is_retryable());
            assert!(!ArtifactStatus::Redacted.is_retryable());
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_wire_values() {
        for &status in ArtifactStatus::members() {
            let encoded = serde_json::to_string(&status);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<ArtifactStatus>(&json).ok(), Some(status));
            }
        }
        assert!(serde_json::from_str::<ArtifactStatus>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<ArtifactStatus>("42").is_err());
    }
}

mod tick_kind {
    use super::*;

    #[test]
    fn enforces_seven_state_closed_set_wire_round_trip() {
        assert_eq!(
            TickKind::members(),
            &[
                TickKind::Progressed,
                TickKind::ReportRefused,
                TickKind::ReportDropped,
                TickKind::Completed,
                TickKind::Blocked,
                TickKind::Stuck,
                TickKind::Idle,
            ]
        );
        for (idx, &kind) in TickKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(TickKind::verus_from_index(idx), Some(kind));
            assert_eq!(TickKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(TickKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(TickKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(TickKind::verus_from_index(7), None);
        assert_eq!(TickKind::verus_parse_bytes(b"unknown"), None);
        assert!(TickKind::parse("unknown").is_err());
        assert!(TickKind::from_str("unknown").is_err());
    }

    mod made_progress {
        use super::*;

        #[test]
        fn returns_true_only_for_progressed_and_report_refused() {
            assert!(TickKind::Progressed.made_progress());
            assert!(TickKind::ReportRefused.made_progress());
            assert!(!TickKind::ReportDropped.made_progress());
            assert!(!TickKind::Completed.made_progress());
            assert!(!TickKind::Blocked.made_progress());
            assert!(!TickKind::Stuck.made_progress());
            assert!(!TickKind::Idle.made_progress());
        }
    }

    mod is_terminal {
        use super::*;

        #[test]
        fn returns_true_only_for_completed_and_stuck() {
            assert!(!TickKind::Progressed.is_terminal());
            assert!(!TickKind::ReportRefused.is_terminal());
            assert!(!TickKind::ReportDropped.is_terminal());
            assert!(TickKind::Completed.is_terminal());
            assert!(!TickKind::Blocked.is_terminal());
            assert!(TickKind::Stuck.is_terminal());
            assert!(!TickKind::Idle.is_terminal());
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_wire_values() {
        for &kind in TickKind::members() {
            let encoded = serde_json::to_string(&kind);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<TickKind>(&json).ok(), Some(kind));
            }
        }
        assert!(serde_json::from_str::<TickKind>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<TickKind>("42").is_err());
    }
}

mod tick_mode {
    use super::*;

    #[test]
    fn enforces_two_state_closed_set_wire_round_trip() {
        assert_eq!(TickMode::members(), &[TickMode::Normal, TickMode::DrainOnly]);
        for (idx, &mode) in TickMode::members().iter().enumerate() {
            assert_eq!(mode.index(), idx);
            assert_eq!(*mode.refined_index().as_inner(), idx);
            assert_eq!(TickMode::verus_from_index(idx), Some(mode));
            assert_eq!(TickMode::parse(mode.as_str()), Ok(mode));
            assert_eq!(TickMode::from_str(mode.as_str()), Ok(mode));
            assert_eq!(TickMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
            assert_eq!(mode.to_string(), mode.as_str());
        }
        assert_eq!(TickMode::verus_from_index(2), None);
        assert_eq!(TickMode::verus_parse_bytes(b"unknown"), None);
        assert!(TickMode::parse("unknown").is_err());
        assert!(TickMode::from_str("unknown").is_err());
    }

    mod allows_job_submission {
        use super::*;

        #[test]
        fn returns_true_only_for_normal_mode() {
            assert!(TickMode::Normal.allows_job_submission());
            assert!(!TickMode::DrainOnly.allows_job_submission());
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_wire_values() {
        for &mode in TickMode::members() {
            let encoded = serde_json::to_string(&mode);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<TickMode>(&json).ok(), Some(mode));
            }
        }
        assert!(serde_json::from_str::<TickMode>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<TickMode>("42").is_err());
    }
}

mod worker_job_ownership {
    use super::*;

    #[test]
    fn enforces_two_state_closed_set_wire_round_trip() {
        assert_eq!(
            WorkerJobOwnership::members(),
            &[WorkerJobOwnership::Unknown, WorkerJobOwnership::Owned]
        );
        for (idx, &ownership) in WorkerJobOwnership::members().iter().enumerate() {
            assert_eq!(ownership.index(), idx);
            assert_eq!(*ownership.refined_index().as_inner(), idx);
            assert_eq!(WorkerJobOwnership::verus_from_index(idx), Some(ownership));
            assert_eq!(WorkerJobOwnership::parse(ownership.as_str()), Ok(ownership));
            assert_eq!(WorkerJobOwnership::from_str(ownership.as_str()), Ok(ownership));
            assert_eq!(
                WorkerJobOwnership::verus_parse_bytes(ownership.as_str().as_bytes()),
                Some(ownership)
            );
            assert_eq!(ownership.to_string(), ownership.as_str());
        }
        assert_eq!(WorkerJobOwnership::verus_from_index(2), None);
        assert_eq!(WorkerJobOwnership::verus_parse_bytes(b"other"), None);
        assert!(WorkerJobOwnership::parse("other").is_err());
        assert!(WorkerJobOwnership::from_str("other").is_err());
    }

    mod is_owned {
        use super::*;

        #[test]
        fn returns_true_only_for_owned() {
            assert!(!WorkerJobOwnership::Unknown.is_owned());
            assert!(WorkerJobOwnership::Owned.is_owned());
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_wire_values() {
        for &ownership in WorkerJobOwnership::members() {
            let encoded = serde_json::to_string(&ownership);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<WorkerJobOwnership>(&json).ok(), Some(ownership));
            }
        }
        assert!(serde_json::from_str::<WorkerJobOwnership>("\"other\"").is_err());
        assert!(serde_json::from_str::<WorkerJobOwnership>("42").is_err());
    }
}

mod worker_report_digest {
    use super::super::WorkerReportDigest;

    mod from_parts {
        use super::*;

        #[test]
        fn constructs_digest_from_high_and_low_halves() {
            let d = WorkerReportDigest::from_parts(0x1111_2222_3333_4444, 0x5555_6666_7777_8888);
            assert_eq!(d.high(), 0x1111_2222_3333_4444);
            assert_eq!(d.low(), 0x5555_6666_7777_8888);
            assert_eq!(
                d.as_u128(),
                (u128::from(0x1111_2222_3333_4444_u64) << 64)
                    | u128::from(0x5555_6666_7777_8888_u64)
            );
        }
    }

    mod high {
        use super::*;

        #[test]
        fn returns_upper_64_bits() {
            assert_eq!(WorkerReportDigest::from_parts(42, 99).high(), 42);
        }
    }

    mod low {
        use super::*;

        #[test]
        fn returns_lower_64_bits() {
            assert_eq!(WorkerReportDigest::from_parts(42, 99).low(), 99);
        }
    }

    mod from_u128 {
        use super::*;

        #[test]
        fn round_trips_128_bit_value() {
            let raw = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210_u128;
            let digest = WorkerReportDigest::from_u128(raw);
            assert_eq!(digest.as_u128(), raw);
            assert_ne!(digest, WorkerReportDigest::from_u128(raw ^ 1));
        }
    }

    mod as_u128 {
        use super::*;

        #[test]
        fn reconstructs_high_and_low_bits_losslessly() {
            assert_eq!(WorkerReportDigest::from_u128(0).as_u128(), 0);
            assert_eq!(WorkerReportDigest::from_u128(u128::MAX).as_u128(), u128::MAX);
            assert_eq!(WorkerReportDigest::from_u128(1u128 << 64).as_u128(), 1u128 << 64);
        }
    }
}

mod session_origin_digest {
    use super::*;

    mod from_parts {
        use super::*;

        #[test]
        fn constructs_digest_from_high_and_low_halves() {
            let d = SessionOriginDigest::from_parts(0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210);
            assert_eq!(d.high(), 0x0123_4567_89ab_cdef);
            assert_eq!(d.low(), 0xfedc_ba98_7654_3210);
            assert_eq!(d.to_string(), "0123456789abcdeffedcba9876543210");
        }
    }

    mod from_u128 {
        use super::*;

        #[test]
        fn splits_128_bit_value_into_big_endian_halves() {
            let d = SessionOriginDigest::from_u128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
            assert_eq!(
                d,
                SessionOriginDigest::from_parts(0x0123_4567_89ab_cdef, 0xfedc_ba98_7654_3210)
            );
        }
    }

    mod high {
        use super::*;

        #[test]
        fn returns_upper_64_bits() {
            let d = SessionOriginDigest::from_parts(0x1111_2222_3333_4444, 0x5555_6666_7777_8888);
            assert_eq!(d.high(), 0x1111_2222_3333_4444);
        }
    }

    mod low {
        use super::*;

        #[test]
        fn returns_lower_64_bits() {
            let d = SessionOriginDigest::from_parts(0x1111_2222_3333_4444, 0x5555_6666_7777_8888);
            assert_eq!(d.low(), 0x5555_6666_7777_8888);
        }
    }

    mod as_u128 {
        use super::*;

        #[test]
        fn reconstructs_big_endian_128_bit_value() {
            let raw = 0x0123_4567_89ab_cdef_fedc_ba98_7654_3210;
            assert_eq!(SessionOriginDigest::from_u128(raw).as_u128(), raw);
        }
    }

    mod from_bytes {
        use super::*;

        #[test]
        fn hashes_bytes_deterministically_with_fnv1a_128() {
            let empty = SessionOriginDigest::from_bytes(b"");
            assert_eq!(empty.to_string(), "6c62272e07bb014262b821756295c58d");
            let foobar = SessionOriginDigest::from_bytes(b"foobar");
            assert_eq!(foobar.to_string(), "343e1662793c64bf6f0d3597ba446f18");
            assert_ne!(empty, foobar);
        }
    }

    mod with_run_salt {
        use super::*;

        #[test]
        fn disambiguates_distinct_run_salts_deterministically() {
            let base = SessionOriginDigest::from_bytes(b"same-plan");
            let s1 = SessionRunSalt::const_new::<1>();
            let s2 = SessionRunSalt::const_new::<2>();
            let d1 = base.with_run_salt(s1);
            let d1_again = base.with_run_salt(s1);
            let d2 = base.with_run_salt(s2);
            assert_eq!(d1, d1_again);
            assert_ne!(d1, base);
            assert_ne!(d1, d2);
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_denies_unknown_fields() {
        let d = SessionOriginDigest::from_u128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
        let encoded = serde_json::to_string(&d);
        assert!(encoded.is_ok());
        if let Ok(json) = encoded {
            assert_eq!(serde_json::from_str::<SessionOriginDigest>(&json).ok(), Some(d));
        }
        assert!(
            serde_json::from_str::<SessionOriginDigest>(r#"{"high":1,"low":2,"extra":true}"#)
                .is_err()
        );
    }
}

mod session_binding {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn pairs_session_id_and_origin_digest() {
            let sid = SessionId::const_new::<42>();
            let digest = SessionOriginDigest::from_bytes(b"origin-a");
            let binding = SessionBinding::new(sid, digest);
            assert_eq!(binding.session_id(), sid);
            assert_eq!(binding.origin_digest(), digest);
            assert_eq!(binding.to_string(), format!("session {sid} ({digest})"));
        }
    }

    mod session_id {
        use super::*;

        #[test]
        fn returns_bound_session_id() {
            let sid = SessionId::const_new::<7>();
            let binding = SessionBinding::new(sid, SessionOriginDigest::from_parts(1, 2));
            assert_eq!(binding.session_id(), sid);
        }
    }

    mod origin_digest {
        use super::*;

        #[test]
        fn returns_bound_origin_digest() {
            let digest = SessionOriginDigest::from_parts(9, 10);
            let binding = SessionBinding::new(SessionId::const_new::<7>(), digest);
            assert_eq!(binding.origin_digest(), digest);
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_denies_unknown_fields() {
        let binding = SessionBinding::new(
            SessionId::const_new::<42>(),
            SessionOriginDigest::from_bytes(b"origin-a"),
        );
        let encoded = serde_json::to_string(&binding);
        assert!(encoded.is_ok());
        if let Ok(json) = encoded {
            assert_eq!(serde_json::from_str::<SessionBinding>(&json).ok(), Some(binding));
        }
        assert!(
            serde_json::from_str::<SessionBinding>(
                r#"{"session_id":42,"origin_digest":{"high":1,"low":2},"extra":1}"#
            )
            .is_err()
        );
    }
}

mod worker_session_slot {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn constructs_unbound_slot_matching_default() {
            let slot = WorkerSessionSlot::new();
            assert_eq!(slot, WorkerSessionSlot::default());
            assert_eq!(slot.binding(), None);
        }
    }

    mod binding {
        use super::*;

        #[test]
        fn returns_none_until_bound_then_returns_bound_session() {
            let mut slot = WorkerSessionSlot::new();
            assert_eq!(slot.binding(), None);
            let b = SessionBinding::new(
                SessionId::const_new::<1>(),
                SessionOriginDigest::from_bytes(b"slot"),
            );
            assert_eq!(slot.bind_or_verify(b), Ok(()));
            assert_eq!(slot.binding(), Some(b));
        }
    }

    mod bind_or_verify {
        use super::*;

        #[test]
        fn binds_once_succeeds_idempotently_and_rejects_mismatches_without_overwrite() {
            let b_a = SessionBinding::new(
                SessionId::const_new::<41>(),
                SessionOriginDigest::from_bytes(b"goal-A"),
            );
            let b_b_same_id = SessionBinding::new(
                SessionId::const_new::<41>(),
                SessionOriginDigest::from_bytes(b"goal-B"),
            );
            let b_same_high_diff_low = SessionBinding::new(
                SessionId::const_new::<41>(),
                SessionOriginDigest::from_parts(
                    b_a.origin_digest().high(),
                    b_a.origin_digest().low().wrapping_add(1),
                ),
            );
            let b_c_diff_id = SessionBinding::new(
                SessionId::const_new::<42>(),
                SessionOriginDigest::from_bytes(b"goal-A"),
            );

            let mut slot = WorkerSessionSlot::new();
            assert_eq!(slot.bind_or_verify(b_a), Ok(()));
            assert_eq!(slot.binding(), Some(b_a));
            assert_eq!(slot.bind_or_verify(b_a), Ok(()));
            assert_eq!(slot.binding(), Some(b_a));

            assert_eq!(slot.bind_or_verify(b_b_same_id), Err(b_a));
            assert_eq!(slot.binding(), Some(b_a));
            assert_eq!(slot.bind_or_verify(b_same_high_diff_low), Err(b_a));
            assert_eq!(slot.binding(), Some(b_a));
            assert_eq!(slot.bind_or_verify(b_c_diff_id), Err(b_a));
            assert_eq!(slot.binding(), Some(b_a));
        }
    }

    mod bind_or_verify_with_state {
        use super::*;

        #[test]
        fn rejects_dirty_unbound_binds_clean_and_allows_idempotent_bound_reattach() {
            let b_a = SessionBinding::new(
                SessionId::const_new::<41>(),
                SessionOriginDigest::from_bytes(b"goal-A"),
            );
            let b_b = SessionBinding::new(
                SessionId::const_new::<42>(),
                SessionOriginDigest::from_bytes(b"goal-B"),
            );
            let b_same_id_diff_high = SessionBinding::new(
                SessionId::const_new::<41>(),
                SessionOriginDigest::from_parts(
                    b_a.origin_digest().high().wrapping_add(1),
                    b_a.origin_digest().low(),
                ),
            );
            let b_same_high_diff_low = SessionBinding::new(
                SessionId::const_new::<41>(),
                SessionOriginDigest::from_parts(
                    b_a.origin_digest().high(),
                    b_a.origin_digest().low().wrapping_add(1),
                ),
            );

            let mut slot = WorkerSessionSlot::new();
            assert_eq!(
                slot.bind_or_verify_with_state(b_a, WorkerRetentionState::RetainingWork),
                Err(WorkerSessionError::DirtyUnbound)
            );
            assert_eq!(slot.binding(), None);

            assert_eq!(slot.bind_or_verify_with_state(b_a, WorkerRetentionState::Clean), Ok(()));
            assert_eq!(slot.binding(), Some(b_a));
            assert_eq!(
                slot.bind_or_verify_with_state(b_a, WorkerRetentionState::RetainingWork),
                Ok(())
            );
            assert_eq!(
                slot.bind_or_verify_with_state(b_b, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b_a))
            );
            assert_eq!(
                slot.bind_or_verify_with_state(b_same_id_diff_high, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b_a))
            );
            assert_eq!(
                slot.bind_or_verify_with_state(b_same_high_diff_low, WorkerRetentionState::Clean),
                Err(WorkerSessionError::AlreadyBound(b_a))
            );
            assert_eq!(slot.binding(), Some(b_a));
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_for_unbound_and_bound_slots_and_denies_unknown_fields() {
        let empty = WorkerSessionSlot::new();
        let empty_json = serde_json::to_string(&empty);
        assert!(empty_json.is_ok());
        if let Ok(json) = empty_json {
            assert_eq!(serde_json::from_str::<WorkerSessionSlot>(&json).ok(), Some(empty));
        }

        let mut bound = WorkerSessionSlot::new();
        let binding = SessionBinding::new(
            SessionId::const_new::<42>(),
            SessionOriginDigest::from_bytes(b"slot-serde"),
        );
        assert_eq!(bound.bind_or_verify(binding), Ok(()));
        let bound_json = serde_json::to_string(&bound);
        assert!(bound_json.is_ok());
        if let Ok(json) = bound_json {
            assert_eq!(serde_json::from_str::<WorkerSessionSlot>(&json).ok(), Some(bound));
        }

        assert!(
            serde_json::from_str::<WorkerSessionSlot>(r#"{"bound":null,"extra":true}"#).is_err()
        );
    }
}

mod worker_retention_state {
    use super::*;

    #[test]
    fn enforces_two_state_closed_set_wire_round_trip() {
        assert_eq!(
            WorkerRetentionState::members(),
            &[WorkerRetentionState::Clean, WorkerRetentionState::RetainingWork]
        );
        for (idx, &state) in WorkerRetentionState::members().iter().enumerate() {
            assert_eq!(state.index(), idx);
            assert_eq!(*state.refined_index().as_inner(), idx);
            assert_eq!(WorkerRetentionState::verus_from_index(idx), Some(state));
            assert_eq!(WorkerRetentionState::parse(state.as_str()), Ok(state));
            assert_eq!(WorkerRetentionState::from_str(state.as_str()), Ok(state));
            assert_eq!(
                WorkerRetentionState::verus_parse_bytes(state.as_str().as_bytes()),
                Some(state)
            );
            assert_eq!(state.to_string(), state.as_str());
        }
        assert_eq!(WorkerRetentionState::verus_from_index(2), None);
        assert_eq!(WorkerRetentionState::verus_parse_bytes(b"other"), None);
        assert!(WorkerRetentionState::parse("other").is_err());
    }

    mod is_clean {
        use super::*;

        #[test]
        fn returns_true_only_for_clean() {
            assert!(WorkerRetentionState::Clean.is_clean());
            assert!(!WorkerRetentionState::RetainingWork.is_clean());
        }
    }

    mod has_retained_work {
        use super::*;

        #[test]
        fn returns_true_only_for_retaining_work() {
            assert!(!WorkerRetentionState::Clean.has_retained_work());
            assert!(WorkerRetentionState::RetainingWork.has_retained_work());
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_wire_values() {
        for &state in WorkerRetentionState::members() {
            let encoded = serde_json::to_string(&state);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<WorkerRetentionState>(&json).ok(), Some(state));
            }
        }
        assert!(serde_json::from_str::<WorkerRetentionState>("\"other\"").is_err());
        assert!(serde_json::from_str::<WorkerRetentionState>("42").is_err());
    }
}

mod worker_session_error {
    use super::*;

    #[test]
    fn displays_both_variants() {
        let b = SessionBinding::new(
            SessionId::const_new::<7>(),
            SessionOriginDigest::from_bytes(b"err"),
        );
        assert!(WorkerSessionError::AlreadyBound(b).to_string().contains("already bound"));
        assert!(WorkerSessionError::DirtyUnbound.to_string().contains("retained work"));
    }
}

mod log_tail_health {
    use super::*;

    #[test]
    fn round_trips_closed_set_and_reports_torn_state() {
        assert_eq!(
            LogTailHealth::members(),
            &[LogTailHealth::Clean, LogTailHealth::TornTrailingLine]
        );
        assert!(!LogTailHealth::Clean.is_torn());
        assert!(LogTailHealth::TornTrailingLine.is_torn());
        for (idx, &health) in LogTailHealth::members().iter().enumerate() {
            assert_eq!(LogTailHealth::verus_from_index(idx), Some(health));
            assert_eq!(LogTailHealth::parse(health.as_str()), Ok(health));
            assert_eq!(LogTailHealth::from_str(health.as_str()), Ok(health));
            assert_eq!(LogTailHealth::verus_parse_bytes(health.as_str().as_bytes()), Some(health));
        }
        assert_eq!(LogTailHealth::verus_from_index(2), None);
        assert!(LogTailHealth::parse("unknown").is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_wire_values() {
        for &health in LogTailHealth::members() {
            let encoded = serde_json::to_string(&health).ok();
            let decoded = encoded.as_deref().and_then(|s| serde_json::from_str(s).ok());
            assert_eq!(decoded, Some(health));
        }
        assert!(serde_json::from_str::<LogTailHealth>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<LogTailHealth>("42").is_err());
    }
}

mod log_digest_status {
    use super::*;

    #[test]
    fn round_trips_closed_set_and_combines_monotonically() {
        assert_eq!(
            LogDigestStatus::members(),
            &[LogDigestStatus::Verified, LogDigestStatus::LegacyUnchecked]
        );
        for (idx, &status) in LogDigestStatus::members().iter().enumerate() {
            assert_eq!(LogDigestStatus::verus_from_index(idx), Some(status));
            assert_eq!(LogDigestStatus::parse(status.as_str()), Ok(status));
            assert_eq!(LogDigestStatus::from_str(status.as_str()), Ok(status));
            assert_eq!(
                LogDigestStatus::verus_parse_bytes(status.as_str().as_bytes()),
                Some(status)
            );
        }
        assert_eq!(LogDigestStatus::verus_from_index(2), None);
        assert!(LogDigestStatus::parse("unknown").is_err());
    }

    mod is_verified {
        use super::*;

        #[test]
        fn returns_true_only_for_verified() {
            assert!(LogDigestStatus::Verified.is_verified());
            assert!(!LogDigestStatus::LegacyUnchecked.is_verified());
        }
    }

    mod is_legacy_unchecked {
        use super::*;

        #[test]
        fn returns_true_only_for_legacy_unchecked() {
            assert!(!LogDigestStatus::Verified.is_legacy_unchecked());
            assert!(LogDigestStatus::LegacyUnchecked.is_legacy_unchecked());
        }
    }

    mod combine {
        use super::*;

        #[test]
        fn preserves_verified_identity_and_absorbs_legacy_unchecked() {
            assert_eq!(
                LogDigestStatus::Verified.combine(LogDigestStatus::Verified),
                LogDigestStatus::Verified
            );
            assert_eq!(
                LogDigestStatus::Verified.combine(LogDigestStatus::LegacyUnchecked),
                LogDigestStatus::LegacyUnchecked
            );
            assert_eq!(
                LogDigestStatus::LegacyUnchecked.combine(LogDigestStatus::Verified),
                LogDigestStatus::LegacyUnchecked
            );
            assert_eq!(
                LogDigestStatus::LegacyUnchecked.combine(LogDigestStatus::LegacyUnchecked),
                LogDigestStatus::LegacyUnchecked
            );
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_wire_values() {
        for &status in LogDigestStatus::members() {
            let encoded = serde_json::to_string(&status).ok();
            let decoded = encoded.as_deref().and_then(|s| serde_json::from_str(s).ok());
            assert_eq!(decoded, Some(status));
        }
        assert!(serde_json::from_str::<LogDigestStatus>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<LogDigestStatus>("42").is_err());
    }
}

mod check_line_digest_requirement {
    use super::*;

    #[test]
    fn enforces_v3_digest_biconditional_across_all_supported_versions() {
        assert_eq!(
            check_line_digest_requirement(FormatVersion::CURRENT, true),
            Ok(LogDigestStatus::Verified)
        );
        assert_eq!(
            check_line_digest_requirement(FormatVersion::CURRENT, false),
            Err(CorruptLogReason::LineDigestMissing)
        );
        for legacy in [FormatVersion::LEGACY_V0, FormatVersion::V1, FormatVersion::V2] {
            assert_eq!(
                check_line_digest_requirement(legacy, false),
                Ok(LogDigestStatus::LegacyUnchecked)
            );
            assert_eq!(
                check_line_digest_requirement(legacy, true),
                Err(CorruptLogReason::LineDigestMismatch)
            );
        }
    }
}

mod job_report_seq {
    use core::str::FromStr;

    use super::super::JobReportSeq;

    #[test]
    fn enforces_positive_i64_max_bounds_and_next_progression() {
        assert_eq!(JobReportSeq::INITIAL.as_u64(), 1);
        assert_eq!(JobReportSeq::INITIAL.next().map(JobReportSeq::as_u64), Some(2));
        assert_eq!(JobReportSeq::MAX.as_u64(), 9_223_372_036_854_775_807);
        assert_eq!(JobReportSeq::MAX.next(), None);
        assert!(JobReportSeq::try_from_u64(0).is_none());
        assert!(JobReportSeq::try_from_u64(9_223_372_036_854_775_808).is_none());
        assert_eq!(JobReportSeq::from_str("1"), Ok(JobReportSeq::INITIAL));
        assert_eq!(JobReportSeq::from_str("9223372036854775807"), Ok(JobReportSeq::MAX));
        assert!(JobReportSeq::from_str("0").is_err());
        assert!(JobReportSeq::from_str("9223372036854775808").is_err());
        assert!(JobReportSeq::from_str("not-a-number").is_err());
    }
}

mod job_report_cursor {
    use super::super::{JobReportCursor, JobReportSeq};

    mod after_consumed {
        use super::*;

        #[test]
        fn advances_within_bounds_and_exhausts_at_max() {
            assert_eq!(
                JobReportCursor::after_consumed(JobReportSeq::INITIAL),
                JobReportCursor::Next(JobReportSeq::const_new::<2>())
            );
            assert_eq!(
                JobReportCursor::after_consumed(JobReportSeq::MAX),
                JobReportCursor::Exhausted
            );
        }
    }

    mod is_consumed {
        use super::*;

        #[test]
        fn classifies_sequences_before_next_and_all_sequences_when_exhausted() {
            let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
            assert!(c2.is_consumed(JobReportSeq::INITIAL));
            assert!(!c2.is_consumed(JobReportSeq::const_new::<2>()));
            assert!(!c2.is_consumed(JobReportSeq::MAX));
            assert!(JobReportCursor::Exhausted.is_consumed(JobReportSeq::INITIAL));
            assert!(JobReportCursor::Exhausted.is_consumed(JobReportSeq::MAX));
        }
    }

    mod next_seq {
        use super::*;

        #[test]
        fn returns_some_for_next_and_none_for_exhausted() {
            let s3 = JobReportSeq::const_new::<3>();
            assert_eq!(JobReportCursor::Next(s3).next_seq(), Some(s3));
            assert_eq!(JobReportCursor::Exhausted.next_seq(), None);
        }
    }

    mod is_exhausted {
        use super::*;

        #[test]
        fn returns_true_only_for_exhausted() {
            assert!(!JobReportCursor::INITIAL.is_exhausted());
            assert!(!JobReportCursor::Next(JobReportSeq::MAX).is_exhausted());
            assert!(JobReportCursor::Exhausted.is_exhausted());
        }
    }

    mod max_cursor {
        use super::*;

        #[test]
        fn orders_exhausted_strictly_above_every_next_cursor() {
            let c1 = JobReportCursor::INITIAL;
            let c2 = JobReportCursor::Next(JobReportSeq::const_new::<2>());
            let c_max = JobReportCursor::Next(JobReportSeq::MAX);
            assert_eq!(c1.max_cursor(c2), c2);
            assert_eq!(c2.max_cursor(c1), c2);
            assert_eq!(c_max.max_cursor(JobReportCursor::Exhausted), JobReportCursor::Exhausted);
            assert_eq!(JobReportCursor::Exhausted.max_cursor(c_max), JobReportCursor::Exhausted);
            assert!(c_max < JobReportCursor::Exhausted);
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_as_integer_or_null() {
        let c5 = JobReportCursor::Next(JobReportSeq::const_new::<5>());
        assert_eq!(serde_json::to_string(&c5).ok().as_deref(), Some("5"));
        assert_eq!(serde_json::from_str::<JobReportCursor>("5").ok(), Some(c5));
        assert_eq!(
            serde_json::to_string(&JobReportCursor::Exhausted).ok().as_deref(),
            Some("null")
        );
        assert_eq!(
            serde_json::from_str::<JobReportCursor>("null").ok(),
            Some(JobReportCursor::Exhausted)
        );
        assert!(serde_json::from_str::<JobReportCursor>("0").is_err());
    }
}

mod report_seq_disposition {
    #[cfg(feature = "serde")]
    use super::super::ReportSeqDisposition;

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_wire_values() {
        for &disp in ReportSeqDisposition::members() {
            let encoded = serde_json::to_string(&disp).ok();
            let decoded = encoded.as_deref().and_then(|s| serde_json::from_str(s).ok());
            assert_eq!(decoded, Some(disp));
        }
        assert!(serde_json::from_str::<ReportSeqDisposition>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<ReportSeqDisposition>("42").is_err());
    }
}

mod check_report_seq {
    use super::super::{JobReportSeq, ReportSeqDisposition, check_report_seq};

    #[test]
    fn classifies_in_order_future_and_stale_sequences() {
        let s1 = JobReportSeq::const_new::<1>();
        let s2 = JobReportSeq::const_new::<2>();
        let s3 = JobReportSeq::const_new::<3>();
        assert_eq!(check_report_seq(s2, s2), ReportSeqDisposition::InOrder);
        assert_eq!(check_report_seq(s2, s3), ReportSeqDisposition::OutOfOrderFuture);
        assert_eq!(check_report_seq(s2, s1), ReportSeqDisposition::StaleOrDuplicate);
        assert_eq!(
            ReportSeqDisposition::members(),
            &[
                ReportSeqDisposition::InOrder,
                ReportSeqDisposition::OutOfOrderFuture,
                ReportSeqDisposition::StaleOrDuplicate,
            ]
        );
        for (idx, &disp) in ReportSeqDisposition::members().iter().enumerate() {
            assert_eq!(ReportSeqDisposition::verus_from_index(idx), Some(disp));
            assert_eq!(ReportSeqDisposition::parse(disp.as_str()), Ok(disp));
        }
    }
}

mod persisted_artifact_kind {
    use super::*;

    #[test]
    fn enforces_five_state_closed_set_wire_round_trip() {
        assert_eq!(
            PersistedArtifactKind::members(),
            &[
                PersistedArtifactKind::EventLog,
                PersistedArtifactKind::ContextLog,
                PersistedArtifactKind::ContextSnapshot,
                PersistedArtifactKind::PlanBindings,
                PersistedArtifactKind::ProducerDescriptor,
            ]
        );
        for (idx, &kind) in PersistedArtifactKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(PersistedArtifactKind::verus_from_index(idx), Some(kind));
            assert_eq!(PersistedArtifactKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(PersistedArtifactKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(
                PersistedArtifactKind::verus_parse_bytes(kind.as_str().as_bytes()),
                Some(kind)
            );
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(PersistedArtifactKind::verus_from_index(5), None);
        assert_eq!(PersistedArtifactKind::verus_parse_bytes(b"unknown"), None);
        assert!(PersistedArtifactKind::parse("unknown").is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_wire_values() {
        for &kind in PersistedArtifactKind::members() {
            let encoded = serde_json::to_string(&kind).ok();
            let decoded = encoded.as_deref().and_then(|s| serde_json::from_str(s).ok());
            assert_eq!(decoded, Some(kind));
        }
        assert!(serde_json::from_str::<PersistedArtifactKind>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<PersistedArtifactKind>("42").is_err());
    }
}

mod format_version {
    use super::*;

    #[test]
    fn accepts_v0_v1_v2_v3_and_rejects_future_versions() {
        assert_eq!(FormatVersion::LEGACY_V0, FormatVersion::legacy_v0());
        assert_eq!(FormatVersion::CURRENT, FormatVersion::current());
        assert_eq!(FormatVersion::try_new(0), Ok(FormatVersion::LEGACY_V0));
        assert_eq!(FormatVersion::try_new(1), Ok(FormatVersion::V1));
        assert_eq!(FormatVersion::try_new(2), Ok(FormatVersion::V2));
        assert_eq!(FormatVersion::try_new(3), Ok(FormatVersion::CURRENT));
        assert!(FormatVersion::try_new(4).is_err());
        assert!(FormatVersion::try_new(99).is_err());
        assert!(FormatVersion::try_new(u8::MAX).is_err());
        assert_eq!(FormatVersion::from_str("0"), Ok(FormatVersion::LEGACY_V0));
        assert_eq!(FormatVersion::from_str("1"), Ok(FormatVersion::V1));
        assert_eq!(FormatVersion::from_str("2"), Ok(FormatVersion::V2));
        assert_eq!(FormatVersion::from_str("3"), Ok(FormatVersion::CURRENT));
        assert!(FormatVersion::from_str("4").is_err());
        assert!(FormatVersion::from_str("abc").is_err());
        let _schema = FormatVersion::schema();
    }

    mod legacy_v0 {
        use super::*;

        #[test]
        fn returns_zero_version() {
            assert_eq!(FormatVersion::legacy_v0().as_u8(), 0);
        }
    }

    mod current {
        use super::*;

        #[test]
        fn returns_three_version() {
            assert_eq!(FormatVersion::current().as_u8(), 3);
        }
    }

    mod as_u8 {
        use super::*;

        #[test]
        fn returns_underlying_numeric_version() {
            assert_eq!(FormatVersion::LEGACY_V0.as_u8(), 0);
            assert_eq!(FormatVersion::V1.as_u8(), 1);
            assert_eq!(FormatVersion::V2.as_u8(), 2);
            assert_eq!(FormatVersion::CURRENT.as_u8(), 3);
        }
    }

    mod is_legacy {
        use super::*;

        #[test]
        fn identifies_v0_exclusively() {
            assert!(FormatVersion::LEGACY_V0.is_legacy());
            assert!(!FormatVersion::V1.is_legacy());
            assert!(!FormatVersion::V2.is_legacy());
            assert!(!FormatVersion::CURRENT.is_legacy());
        }
    }

    mod is_current {
        use super::*;

        #[test]
        fn identifies_v3_exclusively() {
            assert!(!FormatVersion::LEGACY_V0.is_current());
            assert!(!FormatVersion::V1.is_current());
            assert!(!FormatVersion::V2.is_current());
            assert!(FormatVersion::CURRENT.is_current());
        }
    }

    mod requires_line_digest {
        use super::*;

        #[test]
        fn requires_line_digest_for_v3_exclusively() {
            assert!(!FormatVersion::LEGACY_V0.requires_line_digest());
            assert!(!FormatVersion::V1.requires_line_digest());
            assert!(!FormatVersion::V2.requires_line_digest());
            assert!(FormatVersion::CURRENT.requires_line_digest());
        }
    }

    mod decode_optional {
        use super::*;

        #[test]
        fn decodes_omitted_v0_v1_v2_v3_and_rejects_future_versions() {
            for &artifact in PersistedArtifactKind::members() {
                assert_eq!(
                    FormatVersion::decode_optional(artifact, None),
                    Ok(FormatVersion::LEGACY_V0)
                );
                assert_eq!(
                    FormatVersion::decode_optional(artifact, Some(0)),
                    Ok(FormatVersion::LEGACY_V0)
                );
                assert_eq!(
                    FormatVersion::decode_optional(artifact, Some(1)),
                    Ok(FormatVersion::V1)
                );
                assert_eq!(
                    FormatVersion::decode_optional(artifact, Some(2)),
                    Ok(FormatVersion::V2)
                );
                assert_eq!(
                    FormatVersion::decode_optional(artifact, Some(3)),
                    Ok(FormatVersion::CURRENT)
                );
                for future in [4u64, 99, u64::MAX] {
                    let err = FormatVersion::decode_optional(artifact, Some(future));
                    assert!(err.is_err());
                    if let Err(unsupported) = err {
                        assert_eq!(unsupported.artifact(), artifact);
                        assert_eq!(unsupported.found(), future);
                        assert_eq!(unsupported.max_supported(), FormatVersion::CURRENT);
                        let rendered = unsupported.to_string();
                        assert!(rendered.contains(&future.to_string()));
                        assert!(rendered.contains(artifact.as_str()));
                        assert!(rendered.contains("maximum supported: 3"));
                    }
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_future_and_non_integer_values() {
        assert_eq!(serde_json::to_string(&FormatVersion::LEGACY_V0).ok().as_deref(), Some("0"));
        assert_eq!(serde_json::to_string(&FormatVersion::V1).ok().as_deref(), Some("1"));
        assert_eq!(serde_json::to_string(&FormatVersion::V2).ok().as_deref(), Some("2"));
        assert_eq!(serde_json::to_string(&FormatVersion::CURRENT).ok().as_deref(), Some("3"));
        assert_eq!(serde_json::from_str::<FormatVersion>("0").ok(), Some(FormatVersion::LEGACY_V0));
        assert_eq!(serde_json::from_str::<FormatVersion>("1").ok(), Some(FormatVersion::V1));
        assert_eq!(serde_json::from_str::<FormatVersion>("2").ok(), Some(FormatVersion::V2));
        assert_eq!(serde_json::from_str::<FormatVersion>("3").ok(), Some(FormatVersion::CURRENT));
        assert!(serde_json::from_str::<FormatVersion>("4").is_err());
        assert!(serde_json::from_str::<FormatVersion>("-1").is_err());
        assert!(serde_json::from_str::<FormatVersion>("null").is_err());
        assert!(serde_json::from_str::<FormatVersion>("\"3\"").is_err());
    }
}

mod unsupported_format_version {
    use super::*;

    mod artifact {
        use super::*;

        #[test]
        fn returns_rejected_artifact_kind() {
            let err = FormatVersion::decode_optional(PersistedArtifactKind::PlanBindings, Some(4));
            assert_eq!(
                err.err().map(UnsupportedFormatVersion::artifact),
                Some(PersistedArtifactKind::PlanBindings)
            );
        }
    }

    mod found {
        use super::*;

        #[test]
        fn returns_observed_future_version_number() {
            let err = FormatVersion::decode_optional(PersistedArtifactKind::EventLog, Some(99));
            assert_eq!(err.err().map(UnsupportedFormatVersion::found), Some(99));
        }
    }

    mod max_supported {
        use super::*;

        #[test]
        fn returns_current_supported_version() {
            let err = FormatVersion::decode_optional(PersistedArtifactKind::ContextLog, Some(4));
            assert_eq!(
                err.err().map(UnsupportedFormatVersion::max_supported),
                Some(FormatVersion::CURRENT)
            );
        }
    }
}

mod report_refusal_kind {
    use crate::ReportRefusalKind;

    mod is_domain {
        use super::*;

        #[test]
        fn partitions_domain_and_causal_refusals_across_all_members() {
            for &kind in ReportRefusalKind::members() {
                assert_eq!(kind.is_domain(), kind == ReportRefusalKind::DomainRejected);
                assert_eq!(kind.is_causal(), !kind.is_domain());
            }
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_and_wrong_type_values() {
        for &kind in ReportRefusalKind::members() {
            let encoded = serde_json::to_string(&kind);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<ReportRefusalKind>(&json).ok(), Some(kind));
            }
        }
        assert!(serde_json::from_str::<ReportRefusalKind>("\"capacity_exceeded\"").is_err());
        assert!(serde_json::from_str::<ReportRefusalKind>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<ReportRefusalKind>("42").is_err());
        assert!(serde_json::from_str::<ReportRefusalKind>("null").is_err());
    }
}

mod report_refusal_reason {
    use symbiote_event_log::{EventId, Refusal};
    use symbiote_kernel::{JobId, KernelError};

    use crate::{ReportRefusalKind, ReportRefusalReason};

    mod try_from_refusal {
        use super::*;

        #[test]
        fn maps_every_non_capacity_refusal_with_identical_display_and_kind() {
            let e1 = EventId::try_new(1, 1);
            let e2 = EventId::try_new(1, 2);
            assert!(e1.is_ok() && e2.is_ok());
            if let (Ok(e1), Ok(e2)) = (e1, e2) {
                let cases = [
                    (Refusal::RepeatedAcceptedId(e1), ReportRefusalKind::RepeatedAcceptedId),
                    (Refusal::RepeatedRejectedId(e1), ReportRefusalKind::RepeatedRejectedId),
                    (Refusal::MissingCause(e1), ReportRefusalKind::MissingCause),
                    (
                        Refusal::NonMonotonicProducerCause { proposed: e1, cause: e2 },
                        ReportRefusalKind::NonMonotonicProducerCause,
                    ),
                    (
                        Refusal::DomainRejected(KernelError::UnknownJob(JobId::const_new::<7>())),
                        ReportRefusalKind::DomainRejected,
                    ),
                ];
                for (refusal, expected_kind) in cases {
                    let expected_text = refusal.to_string();
                    let expected_refusal = refusal.clone();
                    let converted = ReportRefusalReason::try_from_refusal(refusal);
                    assert!(converted.is_some());
                    if let Some(reason) = converted {
                        assert_eq!(reason.kind(), expected_kind);
                        assert_eq!(reason.to_string(), expected_text);
                        assert_eq!(reason.into_refusal(), expected_refusal);
                    }
                }
            }
            assert_eq!(
                ReportRefusalReason::try_from_refusal(Refusal::<KernelError>::CapacityExceeded),
                None
            );
        }
    }
}

mod diagnose_tick_outcome {
    use symbiote_kernel::UnmatchedDataToken;
    use symbiote_scheduler::{AdmissionCount, BlockedCounts, CreatedJobCount};

    use crate::{DiagnosedTickOutcome, TickDiagnosisInput, TickKind, diagnose_tick_outcome};

    #[test]
    fn maps_every_disposition_and_completion_flag_without_fallback() {
        let counts = BlockedCounts::try_new(
            AdmissionCount::const_new::<1>(),
            CreatedJobCount::const_new::<2>(),
        );
        assert!(counts.is_ok());
        if let Ok(counts) = counts {
            let selected = diagnose_tick_outcome::<Vec<UnmatchedDataToken>>(
                TickDiagnosisInput::Selected(counts),
            );
            assert_eq!(selected, DiagnosedTickOutcome::Blocked(counts));
            assert_eq!(selected.kind(), TickKind::Blocked);

            let blocked = diagnose_tick_outcome::<Vec<UnmatchedDataToken>>(
                TickDiagnosisInput::Blocked(counts),
            );
            assert_eq!(blocked, DiagnosedTickOutcome::Blocked(counts));
            assert_eq!(blocked.kind(), TickKind::Blocked);
        }

        let stuck =
            diagnose_tick_outcome::<Vec<UnmatchedDataToken>>(TickDiagnosisInput::Stuck(Vec::new()));
        assert_eq!(stuck, DiagnosedTickOutcome::Stuck(Vec::new()));
        assert_eq!(stuck.kind(), TickKind::Stuck);

        let completed =
            diagnose_tick_outcome::<Vec<UnmatchedDataToken>>(TickDiagnosisInput::Waiting {
                root_exited: true,
                scopes_drained: true,
            });
        assert_eq!(completed, DiagnosedTickOutcome::Completed);
        assert_eq!(completed.kind(), TickKind::Completed);

        for (root_exited, scopes_drained) in [(true, false), (false, true), (false, false)] {
            let idle =
                diagnose_tick_outcome::<Vec<UnmatchedDataToken>>(TickDiagnosisInput::Waiting {
                    root_exited,
                    scopes_drained,
                });
            assert_eq!(idle, DiagnosedTickOutcome::Idle);
            assert_eq!(idle.kind(), TickKind::Idle);
        }
    }
}

macro_rules! closed_set_unit_tests {
    ($mod_name:ident, $ty:ident, $len:expr) => {
        mod $mod_name {
            use super::*;

            #[test]
            fn round_trips_closed_set_indices_and_wire_names() {
                assert_eq!($ty::members().len(), $len);
                for (idx, &member) in $ty::members().iter().enumerate() {
                    assert_eq!(member.index(), idx);
                    assert_eq!(*member.refined_index().as_inner(), idx);
                    assert_eq!($ty::verus_from_index(idx), Some(member));
                    assert_eq!($ty::parse(member.as_str()), Ok(member));
                    assert_eq!($ty::from_str(member.as_str()), Ok(member));
                    assert_eq!($ty::verus_parse_bytes(member.as_str().as_bytes()), Some(member));
                    assert_eq!(member.to_string(), member.as_str());
                }
                assert_eq!($ty::verus_from_index($len), None);
                assert_eq!($ty::verus_parse_bytes(b"__invalid__"), None);
                assert!($ty::parse("__invalid__").is_err());
            }

            #[cfg(feature = "serde")]
            #[test]
            fn round_trips_json_and_rejects_invalid_and_wrong_type_values() {
                for &member in $ty::members() {
                    let encoded = serde_json::to_string(&member);
                    assert!(encoded.is_ok());
                    if let Ok(json) = encoded {
                        assert_eq!(serde_json::from_str::<$ty>(&json).ok(), Some(member));
                    }
                }
                assert!(serde_json::from_str::<$ty>("\"__invalid__\"").is_err());
                assert!(serde_json::from_str::<$ty>("42").is_err());
                assert!(serde_json::from_str::<$ty>("null").is_err());
            }
        }
    };
}

closed_set_unit_tests!(store_failure_class, StoreFailureClass, 2);
closed_set_unit_tests!(store_capacity_resource, StoreCapacityResource, 6);
closed_set_unit_tests!(invalid_record_reason, InvalidRecordReason, 14);
closed_set_unit_tests!(store_unsupported_operation, StoreUnsupportedOperation, 3);
closed_set_unit_tests!(store_causal_refusal_kind, StoreCausalRefusalKind, 5);
closed_set_unit_tests!(corrupt_log_reason, CorruptLogReason, 13);
closed_set_unit_tests!(store_path_error, StorePathError, 5);
closed_set_unit_tests!(store_kind, StoreKind, 2);
closed_set_unit_tests!(store_identity_target, StoreIdentityTarget, 3);
closed_set_unit_tests!(store_rollback_phase, StoreRollbackPhase, 6);
closed_set_unit_tests!(store_io_op, StoreIoOp, 17);

mod store_error_kind {
    use super::*;

    #[test]
    fn round_trips_closed_set_and_partitions_permanent_vs_transient() {
        assert_eq!(StoreErrorKind::members().len(), 15);
        for (idx, &kind) in StoreErrorKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(StoreErrorKind::verus_from_index(idx), Some(kind));
            assert_eq!(StoreErrorKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(StoreErrorKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(StoreErrorKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());

            let expected_transient = matches!(kind, StoreErrorKind::LockHeld | StoreErrorKind::Io);
            assert_eq!(kind.is_transient(), expected_transient);
            assert_eq!(kind.is_permanent(), !expected_transient);
            assert_eq!(
                kind.failure_class(),
                if expected_transient {
                    StoreFailureClass::Transient
                } else {
                    StoreFailureClass::Permanent
                }
            );
            assert_eq!(
                kind.is_permanent_record_error(),
                matches!(kind, StoreErrorKind::RecordTooLarge | StoreErrorKind::InvalidRecord)
            );
            if kind.is_permanent_record_error() {
                assert!(kind.is_permanent());
            }
        }
        assert_eq!(StoreErrorKind::verus_from_index(15), None);
        assert_eq!(StoreErrorKind::verus_parse_bytes(b"__invalid__"), None);
        assert!(StoreErrorKind::parse("__invalid__").is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_and_wrong_type_values() {
        for &kind in StoreErrorKind::members() {
            let encoded = serde_json::to_string(&kind);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<StoreErrorKind>(&json).ok(), Some(kind));
            }
        }
        assert!(serde_json::from_str::<StoreErrorKind>("\"backend\"").is_err());
        assert!(serde_json::from_str::<StoreErrorKind>("42").is_err());
        assert!(serde_json::from_str::<StoreErrorKind>("null").is_err());
    }
}

mod store_io_error_kind {
    use super::*;

    #[test]
    fn round_trips_closed_set_and_maps_all_std_io_error_kinds() {
        assert_eq!(StoreIoErrorKind::members().len(), 13);
        for (idx, &kind) in StoreIoErrorKind::members().iter().enumerate() {
            assert_eq!(kind.index(), idx);
            assert_eq!(*kind.refined_index().as_inner(), idx);
            assert_eq!(StoreIoErrorKind::verus_from_index(idx), Some(kind));
            assert_eq!(StoreIoErrorKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(StoreIoErrorKind::from_str(kind.as_str()), Ok(kind));
            assert_eq!(StoreIoErrorKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(StoreIoErrorKind::verus_from_index(13), None);
        assert!(StoreIoErrorKind::parse("__invalid__").is_err());

        let mapped = [
            (std::io::ErrorKind::NotFound, StoreIoErrorKind::NotFound),
            (std::io::ErrorKind::PermissionDenied, StoreIoErrorKind::PermissionDenied),
            (std::io::ErrorKind::AlreadyExists, StoreIoErrorKind::AlreadyExists),
            (std::io::ErrorKind::WouldBlock, StoreIoErrorKind::WouldBlock),
            (std::io::ErrorKind::Interrupted, StoreIoErrorKind::Interrupted),
            (std::io::ErrorKind::TimedOut, StoreIoErrorKind::TimedOut),
            (std::io::ErrorKind::WriteZero, StoreIoErrorKind::WriteZero),
            (std::io::ErrorKind::UnexpectedEof, StoreIoErrorKind::UnexpectedEof),
            (std::io::ErrorKind::StorageFull, StoreIoErrorKind::StorageFull),
            (std::io::ErrorKind::NotADirectory, StoreIoErrorKind::NotADirectory),
            (std::io::ErrorKind::IsADirectory, StoreIoErrorKind::IsADirectory),
            (std::io::ErrorKind::InvalidInput, StoreIoErrorKind::InvalidInput),
            (std::io::ErrorKind::BrokenPipe, StoreIoErrorKind::Other),
        ];
        for (std_kind, expected) in mapped {
            assert_eq!(StoreIoErrorKind::from_io_error_kind(std_kind), expected);
        }
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_and_wrong_type_values() {
        for &kind in StoreIoErrorKind::members() {
            let encoded = serde_json::to_string(&kind);
            assert!(encoded.is_ok());
            if let Ok(json) = encoded {
                assert_eq!(serde_json::from_str::<StoreIoErrorKind>(&json).ok(), Some(kind));
            }
        }
        assert!(serde_json::from_str::<StoreIoErrorKind>("\"__invalid__\"").is_err());
        assert!(serde_json::from_str::<StoreIoErrorKind>("42").is_err());
        assert!(serde_json::from_str::<StoreIoErrorKind>("null").is_err());
    }
}
