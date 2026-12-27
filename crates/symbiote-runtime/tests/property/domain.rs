use proptest::prelude::*;
use symbiote_kernel::SessionId;
use verin::ClosedSet;

use super::{
    ArtifactDigest, ArtifactStatus, CorruptLogReason, FormatVersion, LogDigestStatus,
    LogTailHealth, PersistedArtifactKind, SessionBinding, SessionOriginDigest, SessionRunSalt,
    TickKind, TickMode, UnsupportedFormatVersion, WorkerJobOwnership, WorkerRetentionState,
    WorkerSessionError, WorkerSessionSlot, check_line_digest_requirement, fnv1a_128_hex,
};

mod fnv1a_128_hex {
    use super::*;

    proptest! {
        #[test]
        fn always_produces_32_lowercase_hex_bytes(bytes in prop::collection::vec(any::<u8>(), 0..=256)) {
            let hex = fnv1a_128_hex(&bytes);
            prop_assert_eq!(hex.len(), 32);
            prop_assert!(hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
            prop_assert_eq!(hex, fnv1a_128_hex(&bytes));
        }
    }
}

mod artifact_digest {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_exact_length_and_lowercase_hex(raw in "[0-9a-fA-Fg]{0,40}") {
            let expected_ok = raw.len() == 32
                && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            let parsed = ArtifactDigest::try_new(raw.clone());
            prop_assert_eq!(parsed.is_ok(), expected_ok);
            if let Ok(digest) = parsed {
                prop_assert_eq!(digest.as_str(), raw.as_str());
            }
        }
    }

    mod from_bytes {
        use super::*;

        proptest! {
            #[test]
            fn succeeds_for_any_byte_slice_and_matches_fnv1a_128_hex(
                bytes in prop::collection::vec(any::<u8>(), 0..=256)
            ) {
                let digest = ArtifactDigest::from_bytes(&bytes);
                prop_assert!(digest.is_ok());
                if let Ok(d) = digest {
                    let expected = fnv1a_128_hex(&bytes);
                    prop_assert_eq!(d.as_str(), expected.as_str());
                }
            }
        }
    }

    mod first_hex_byte {
        use super::*;

        proptest! {
            #[test]
            fn equals_leading_byte_of_digest_str(raw in "[0-9a-f]{32}") {
                let expected = raw.as_bytes()[0];
                let digest = ArtifactDigest::try_new(raw);
                prop_assert_eq!(digest.as_ref().map(ArtifactDigest::first_hex_byte), Ok(expected));
            }
        }
    }
}

mod artifact_status {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..5) {
            let status = ArtifactStatus::members()[idx];
            prop_assert_eq!(status.index(), idx);
            prop_assert_eq!(ArtifactStatus::verus_from_index(idx), Some(status));
            prop_assert_eq!(ArtifactStatus::parse(status.as_str()), Ok(status));
            prop_assert_eq!(
                ArtifactStatus::verus_parse_bytes(status.as_str().as_bytes()),
                Some(status)
            );
        }
    }

    mod is_available {
        use super::*;

        proptest! {
            #[test]
            fn matches_available_variant(idx in 0usize..5) {
                let status = ArtifactStatus::members()[idx];
                prop_assert_eq!(status.is_available(), status == ArtifactStatus::Available);
            }
        }
    }

    mod is_retryable {
        use super::*;

        proptest! {
            #[test]
            fn matches_transiently_unavailable_variant(idx in 0usize..5) {
                let status = ArtifactStatus::members()[idx];
                prop_assert_eq!(
                    status.is_retryable(),
                    status == ArtifactStatus::TransientlyUnavailable
                );
            }
        }
    }
}

mod tick_kind {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..7) {
            let kind = TickKind::members()[idx];
            prop_assert_eq!(kind.index(), idx);
            prop_assert_eq!(TickKind::verus_from_index(idx), Some(kind));
            prop_assert_eq!(TickKind::parse(kind.as_str()), Ok(kind));
            prop_assert_eq!(TickKind::verus_parse_bytes(kind.as_str().as_bytes()), Some(kind));
        }
    }

    mod made_progress {
        use super::*;

        proptest! {
            #[test]
            fn matches_progressed_or_report_refused(idx in 0usize..7) {
                let kind = TickKind::members()[idx];
                prop_assert_eq!(
                    kind.made_progress(),
                    matches!(kind, TickKind::Progressed | TickKind::ReportRefused)
                );
            }
        }
    }

    mod is_terminal {
        use super::*;

        proptest! {
            #[test]
            fn matches_completed_or_stuck(idx in 0usize..7) {
                let kind = TickKind::members()[idx];
                prop_assert_eq!(
                    kind.is_terminal(),
                    matches!(kind, TickKind::Completed | TickKind::Stuck)
                );
            }
        }
    }
}

mod tick_mode {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..2) {
            let mode = TickMode::members()[idx];
            prop_assert_eq!(mode.index(), idx);
            prop_assert_eq!(TickMode::verus_from_index(idx), Some(mode));
            prop_assert_eq!(TickMode::parse(mode.as_str()), Ok(mode));
            prop_assert_eq!(TickMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
        }
    }

    mod allows_job_submission {
        use super::*;

        proptest! {
            #[test]
            fn matches_normal_variant(idx in 0usize..2) {
                let mode = TickMode::members()[idx];
                prop_assert_eq!(mode.allows_job_submission(), matches!(mode, TickMode::Normal));
            }
        }
    }
}

mod worker_job_ownership {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..2) {
            let ownership = WorkerJobOwnership::members()[idx];
            prop_assert_eq!(ownership.index(), idx);
            prop_assert_eq!(WorkerJobOwnership::verus_from_index(idx), Some(ownership));
            prop_assert_eq!(WorkerJobOwnership::parse(ownership.as_str()), Ok(ownership));
            prop_assert_eq!(
                WorkerJobOwnership::verus_parse_bytes(ownership.as_str().as_bytes()),
                Some(ownership)
            );
        }
    }

    mod is_owned {
        use super::*;

        proptest! {
            #[test]
            fn matches_owned_variant(idx in 0usize..2) {
                let ownership = WorkerJobOwnership::members()[idx];
                prop_assert_eq!(ownership.is_owned(), ownership == WorkerJobOwnership::Owned);
            }
        }
    }
}

mod worker_report_digest {
    use proptest::prelude::*;

    use super::super::WorkerReportDigest;

    mod from_parts {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_any_high_and_low_halves(high in any::<u64>(), low in any::<u64>()) {
                let digest = WorkerReportDigest::from_parts(high, low);
                prop_assert_eq!(digest.high(), high);
                prop_assert_eq!(digest.low(), low);
                prop_assert_eq!(
                    digest.as_u128(),
                    (u128::from(high) << 64) | u128::from(low)
                );
            }
        }
    }

    mod high {
        use super::*;

        proptest! {
            #[test]
            fn equals_upper_64_bits_for_any_u128(value in any::<u128>()) {
                let digest = WorkerReportDigest::from_u128(value);
                prop_assert_eq!(u128::from(digest.high()), value >> 64);
            }
        }
    }

    mod low {
        use super::*;

        proptest! {
            #[test]
            fn equals_lower_64_bits_for_any_u128(value in any::<u128>()) {
                let digest = WorkerReportDigest::from_u128(value);
                prop_assert_eq!(u128::from(digest.low()), value & u128::from(u64::MAX));
            }
        }
    }

    mod from_u128 {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_any_u128_value(value in any::<u128>()) {
                let digest = WorkerReportDigest::from_u128(value);
                prop_assert_eq!(digest.as_u128(), value);
                prop_assert_ne!(digest, WorkerReportDigest::from_u128(value ^ 1));
            }
        }
    }

    mod as_u128 {
        use super::*;

        proptest! {
            #[test]
            fn preserves_all_128_bits(a in any::<u128>(), b in any::<u128>()) {
                let da = WorkerReportDigest::from_u128(a);
                let db = WorkerReportDigest::from_u128(b);
                prop_assert_eq!(da.as_u128(), a);
                prop_assert_eq!(da == db, a == b);
            }
        }
    }
}

mod session_origin_digest {
    use super::*;

    mod from_parts {
        use super::*;

        proptest! {
            #[test]
            fn preserves_high_and_low_halves(high in any::<u64>(), low in any::<u64>()) {
                let d = SessionOriginDigest::from_parts(high, low);
                prop_assert_eq!(d.high(), high);
                prop_assert_eq!(d.low(), low);
                prop_assert_eq!(d.to_string().len(), 32);
            }
        }
    }

    mod from_u128 {
        use super::*;

        proptest! {
            #[test]
            fn splits_and_round_trips_any_u128(value in any::<u128>()) {
                let d = SessionOriginDigest::from_u128(value);
                prop_assert_eq!(d.as_u128(), value);
                prop_assert_eq!(SessionOriginDigest::from_parts(d.high(), d.low()), d);
            }
        }
    }

    mod high {
        use super::*;

        proptest! {
            #[test]
            fn extracts_upper_64_bits(high in any::<u64>(), low in any::<u64>()) {
                prop_assert_eq!(SessionOriginDigest::from_parts(high, low).high(), high);
            }
        }
    }

    mod low {
        use super::*;

        proptest! {
            #[test]
            fn extracts_lower_64_bits(high in any::<u64>(), low in any::<u64>()) {
                prop_assert_eq!(SessionOriginDigest::from_parts(high, low).low(), low);
            }
        }
    }

    mod as_u128 {
        use super::*;

        proptest! {
            #[test]
            fn reconstructs_value_from_parts(high in any::<u64>(), low in any::<u64>()) {
                let expected = (u128::from(high) << 64) | u128::from(low);
                prop_assert_eq!(SessionOriginDigest::from_parts(high, low).as_u128(), expected);
            }
        }
    }

    mod from_bytes {
        use super::*;

        proptest! {
            #[test]
            fn matches_fnv1a_128_hex_for_any_slice(
                bytes in prop::collection::vec(any::<u8>(), 0..=128)
            ) {
                let from_bytes = SessionOriginDigest::from_bytes(&bytes);
                prop_assert_eq!(from_bytes.to_string(), fnv1a_128_hex(&bytes));
            }
        }
    }

    mod with_run_salt {
        use core::num::NonZeroU64;

        use super::*;

        proptest! {
            #[test]
            fn is_deterministic_and_separates_distinct_salts(
                high in any::<u64>(),
                low in any::<u64>(),
                salt_a_raw in 1u64..=9_223_372_036_854_775_807,
                salt_b_raw in 1u64..=9_223_372_036_854_775_807,
            ) {
                if let (Some(nz_a), Some(nz_b)) =
                    (NonZeroU64::new(salt_a_raw), NonZeroU64::new(salt_b_raw))
                    && let (Ok(salt_a), Ok(salt_b)) = (
                        SessionRunSalt::try_new(nz_a),
                        SessionRunSalt::try_new(nz_b),
                    )
                {
                    let base = SessionOriginDigest::from_parts(high, low);
                    let da = base.with_run_salt(salt_a);
                    let db = base.with_run_salt(salt_b);
                    prop_assert_eq!(da, base.with_run_salt(salt_a));
                    prop_assert_ne!(da, base);
                    prop_assert_ne!(db, base);
                    if salt_a == salt_b {
                        prop_assert_eq!(da, db);
                    } else {
                        prop_assert_ne!(da, db);
                    }
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    proptest! {
        #[test]
        fn round_trips_json_for_any_digest(high in any::<u64>(), low in any::<u64>()) {
            let d = SessionOriginDigest::from_parts(high, low);
            let json = serde_json::to_string(&d);
            prop_assert!(json.is_ok());
            if let Ok(encoded) = json {
                prop_assert_eq!(serde_json::from_str::<SessionOriginDigest>(&encoded).ok(), Some(d));
            }
        }
    }
}

mod session_binding {
    use super::*;

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn pairs_any_session_id_and_digest(
                raw_sid in 1u64..=10_000,
                high in any::<u64>(),
                low in any::<u64>(),
            ) {
                if let Some(sid) = SessionId::try_from_u64(raw_sid) {
                    let digest = SessionOriginDigest::from_parts(high, low);
                    let binding = SessionBinding::new(sid, digest);
                    prop_assert_eq!(binding.session_id(), sid);
                    prop_assert_eq!(binding.origin_digest(), digest);
                }
            }
        }
    }

    mod session_id {
        use super::*;

        proptest! {
            #[test]
            fn returns_bound_session_id(raw_sid in 1u64..=10_000, digest in any::<u128>()) {
                if let Some(sid) = SessionId::try_from_u64(raw_sid) {
                    let binding = SessionBinding::new(sid, SessionOriginDigest::from_u128(digest));
                    prop_assert_eq!(binding.session_id(), sid);
                }
            }
        }
    }

    mod origin_digest {
        use super::*;

        proptest! {
            #[test]
            fn returns_bound_origin_digest(raw_sid in 1u64..=10_000, digest in any::<u128>()) {
                if let Some(sid) = SessionId::try_from_u64(raw_sid) {
                    let expected = SessionOriginDigest::from_u128(digest);
                    let binding = SessionBinding::new(sid, expected);
                    prop_assert_eq!(binding.origin_digest(), expected);
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    proptest! {
        #[test]
        fn round_trips_json_for_any_binding(
            raw_sid in 1u64..=10_000,
            high in any::<u64>(),
            low in any::<u64>(),
        ) {
            if let Some(sid) = SessionId::try_from_u64(raw_sid) {
                let binding = SessionBinding::new(sid, SessionOriginDigest::from_parts(high, low));
                let json = serde_json::to_string(&binding);
                prop_assert!(json.is_ok());
                if let Ok(encoded) = json {
                    prop_assert_eq!(serde_json::from_str::<SessionBinding>(&encoded).ok(), Some(binding));
                }
            }
        }
    }
}

mod worker_session_slot {
    use super::*;

    mod new {
        use super::*;

        proptest! {
            #[test]
            fn always_starts_unbound(_unit in any::<u8>()) {
                prop_assert_eq!(WorkerSessionSlot::new().binding(), None);
            }
        }
    }

    mod binding {
        use super::*;

        proptest! {
            #[test]
            fn reflects_none_before_bind_and_some_after(
                raw_sid in 1u64..=10_000,
                digest in any::<u128>(),
            ) {
                if let Some(sid) = SessionId::try_from_u64(raw_sid) {
                    let b = SessionBinding::new(sid, SessionOriginDigest::from_u128(digest));
                    let mut slot = WorkerSessionSlot::new();
                    prop_assert_eq!(slot.binding(), None);
                    prop_assert_eq!(slot.bind_or_verify(b), Ok(()));
                    prop_assert_eq!(slot.binding(), Some(b));
                }
            }
        }
    }

    mod bind_or_verify {
        use super::*;

        proptest! {
            #[test]
            fn enforces_write_once_idempotence_and_mismatch_immutability(
                raw_sid_a in 1u64..=10_000,
                raw_sid_b in 1u64..=10_000,
                digest_a in any::<u128>(),
                digest_b in any::<u128>(),
            ) {
                if let (Some(sid_a), Some(sid_b)) =
                    (SessionId::try_from_u64(raw_sid_a), SessionId::try_from_u64(raw_sid_b))
                {
                    let b_a =
                        SessionBinding::new(sid_a, SessionOriginDigest::from_u128(digest_a));
                    let b_b =
                        SessionBinding::new(sid_b, SessionOriginDigest::from_u128(digest_b));
                    let mut slot = WorkerSessionSlot::new();
                    prop_assert_eq!(slot.binding(), None);
                    prop_assert_eq!(slot.bind_or_verify(b_a), Ok(()));
                    prop_assert_eq!(slot.binding(), Some(b_a));
                    prop_assert_eq!(slot.bind_or_verify(b_a), Ok(()));
                    if b_a == b_b {
                        prop_assert_eq!(slot.bind_or_verify(b_b), Ok(()));
                    } else {
                        prop_assert_eq!(slot.bind_or_verify(b_b), Err(b_a));
                    }
                    prop_assert_eq!(slot.binding(), Some(b_a));
                }
            }
        }
    }

    mod bind_or_verify_with_state {
        use super::*;

        proptest! {
            #[test]
            fn enforces_clean_bind_and_dirty_unbound_rejection(
                raw_sid_a in 1u64..=10_000,
                raw_sid_b in 1u64..=10_000,
                digest_a in any::<u128>(),
                digest_b in any::<u128>(),
                clean_idx in 0usize..2,
            ) {
                if let (Some(sid_a), Some(sid_b)) =
                    (SessionId::try_from_u64(raw_sid_a), SessionId::try_from_u64(raw_sid_b))
                {
                    let b_a = SessionBinding::new(sid_a, SessionOriginDigest::from_u128(digest_a));
                    let b_b = SessionBinding::new(sid_b, SessionOriginDigest::from_u128(digest_b));
                    let retention = WorkerRetentionState::members()[clean_idx];
                    let mut slot = WorkerSessionSlot::new();
                    if retention.is_clean() {
                        prop_assert_eq!(slot.bind_or_verify_with_state(b_a, retention), Ok(()));
                        prop_assert_eq!(slot.binding(), Some(b_a));
                        prop_assert_eq!(
                            slot.bind_or_verify_with_state(
                                b_a,
                                WorkerRetentionState::RetainingWork,
                            ),
                            Ok(())
                        );
                        prop_assert_eq!(
                            slot.bind_or_verify_with_state(b_b, WorkerRetentionState::Clean),
                            if b_a == b_b {
                                Ok(())
                            } else {
                                Err(WorkerSessionError::AlreadyBound(b_a))
                            }
                        );
                        prop_assert_eq!(slot.binding(), Some(b_a));
                    } else {
                        prop_assert_eq!(
                            slot.bind_or_verify_with_state(b_a, retention),
                            Err(WorkerSessionError::DirtyUnbound)
                        );
                        prop_assert_eq!(slot.binding(), None);
                    }
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    proptest! {
        #[test]
        fn round_trips_json_for_unbound_or_bound_slot(
            maybe_bound in proptest::option::of((1u64..=10_000, any::<u64>(), any::<u64>()))
        ) {
            let mut slot = WorkerSessionSlot::new();
            if let Some((raw_sid, high, low)) = maybe_bound
                && let Some(sid) = SessionId::try_from_u64(raw_sid)
            {
                let binding = SessionBinding::new(sid, SessionOriginDigest::from_parts(high, low));
                prop_assert_eq!(slot.bind_or_verify(binding), Ok(()));
            }
            let json = serde_json::to_string(&slot);
            prop_assert!(json.is_ok());
            if let Ok(encoded) = json {
                prop_assert_eq!(serde_json::from_str::<WorkerSessionSlot>(&encoded).ok(), Some(slot));
            }
        }
    }
}

mod worker_retention_state {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..2) {
            let state = WorkerRetentionState::members()[idx];
            prop_assert_eq!(state.index(), idx);
            prop_assert_eq!(WorkerRetentionState::verus_from_index(idx), Some(state));
            prop_assert_eq!(WorkerRetentionState::parse(state.as_str()), Ok(state));
            prop_assert_eq!(
                WorkerRetentionState::verus_parse_bytes(state.as_str().as_bytes()),
                Some(state)
            );
            #[cfg(feature = "serde")]
            {
                let encoded = serde_json::to_string(&state);
                prop_assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    prop_assert_eq!(
                        serde_json::from_str::<WorkerRetentionState>(&json).ok(),
                        Some(state)
                    );
                }
            }
        }
    }

    mod is_clean {
        use super::*;

        proptest! {
            #[test]
            fn matches_clean_variant(idx in 0usize..2) {
                let state = WorkerRetentionState::members()[idx];
                prop_assert_eq!(state.is_clean(), state == WorkerRetentionState::Clean);
            }
        }
    }

    mod has_retained_work {
        use super::*;

        proptest! {
            #[test]
            fn matches_retaining_work_variant(idx in 0usize..2) {
                let state = WorkerRetentionState::members()[idx];
                prop_assert_eq!(
                    state.has_retained_work(),
                    state == WorkerRetentionState::RetainingWork
                );
            }
        }
    }
}

mod log_tail_health {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_closed_set_and_is_torn_predicate(idx in 0usize..2) {
            let health = LogTailHealth::members()[idx];
            prop_assert_eq!(LogTailHealth::verus_from_index(idx), Some(health));
            prop_assert_eq!(LogTailHealth::parse(health.as_str()), Ok(health));
            prop_assert_eq!(health.is_torn(), health == LogTailHealth::TornTrailingLine);
        }
    }
}

mod log_digest_status {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_closed_set(idx in 0usize..2) {
            let status = LogDigestStatus::members()[idx];
            prop_assert_eq!(LogDigestStatus::verus_from_index(idx), Some(status));
            prop_assert_eq!(LogDigestStatus::parse(status.as_str()), Ok(status));
            prop_assert_eq!(status.is_verified(), status == LogDigestStatus::Verified);
            prop_assert_eq!(status.is_legacy_unchecked(), status == LogDigestStatus::LegacyUnchecked);
        }
    }

    mod is_verified {
        use super::*;

        proptest! {
            #[test]
            fn holds_iff_verified(idx in 0usize..2) {
                let status = LogDigestStatus::members()[idx];
                prop_assert_eq!(status.is_verified(), status == LogDigestStatus::Verified);
            }
        }
    }

    mod is_legacy_unchecked {
        use super::*;

        proptest! {
            #[test]
            fn holds_iff_legacy_unchecked(idx in 0usize..2) {
                let status = LogDigestStatus::members()[idx];
                prop_assert_eq!(status.is_legacy_unchecked(), status == LogDigestStatus::LegacyUnchecked);
            }
        }
    }

    mod combine {
        use super::*;

        proptest! {
            #[test]
            fn forms_commutative_idempotent_monoid(a_idx in 0usize..2, b_idx in 0usize..2) {
                let a = LogDigestStatus::members()[a_idx];
                let b = LogDigestStatus::members()[b_idx];
                let combined = a.combine(b);
                prop_assert_eq!(combined, b.combine(a));
                prop_assert_eq!(a.combine(a), a);
                prop_assert_eq!(a.combine(LogDigestStatus::Verified), a);
                prop_assert_eq!(
                    combined == LogDigestStatus::Verified,
                    a == LogDigestStatus::Verified && b == LogDigestStatus::Verified
                );
            }
        }
    }
}

mod check_line_digest_requirement {
    use super::*;

    proptest! {
        #[test]
        fn enforces_v3_digest_biconditional(raw in 0u8..=3, has_verified_digest in any::<bool>()) {
            if let Ok(ver) = FormatVersion::try_new(raw) {
                let res = check_line_digest_requirement(ver, has_verified_digest);
                match (raw == 3, has_verified_digest) {
                    (true, true) => prop_assert_eq!(res, Ok(LogDigestStatus::Verified)),
                    (false, false) => prop_assert_eq!(res, Ok(LogDigestStatus::LegacyUnchecked)),
                    (true, false) => prop_assert_eq!(res, Err(CorruptLogReason::LineDigestMissing)),
                    (false, true) => prop_assert_eq!(res, Err(CorruptLogReason::LineDigestMismatch)),
                }
            }
        }
    }
}

mod job_report_seq {
    use proptest::prelude::*;

    use super::super::JobReportSeq;

    proptest! {
        #[test]
        fn try_from_u64_and_next_match_positive_i64_range(raw in any::<u64>()) {
            let in_range = (1..=9_223_372_036_854_775_807).contains(&raw);
            let parsed = JobReportSeq::try_from_u64(raw);
            prop_assert_eq!(parsed.is_some(), in_range);
            if let Some(seq) = parsed {
                prop_assert_eq!(seq.as_u64(), raw);
                let expected_next =
                    (raw < 9_223_372_036_854_775_807).then_some(raw.saturating_add(1));
                prop_assert_eq!(seq.next().map(JobReportSeq::as_u64), expected_next);
            }
        }
    }
}

mod job_report_cursor {
    use proptest::prelude::*;

    use super::super::{JobReportCursor, JobReportSeq};

    fn cursor_strategy() -> impl Strategy<Value = JobReportCursor> {
        prop::option::of(1u64..=9_223_372_036_854_775_807).prop_map(|opt| {
            opt.and_then(JobReportSeq::try_from_u64)
                .map_or(JobReportCursor::Exhausted, JobReportCursor::Next)
        })
    }

    mod after_consumed {
        use super::*;

        proptest! {
            #[test]
            fn always_marks_consumed_seq_and_exhausts_iff_max(
                raw in 1u64..=9_223_372_036_854_775_807
            ) {
                let Some(seq) = JobReportSeq::try_from_u64(raw) else {
                    return Err(TestCaseError::fail("valid seq raw"));
                };
                let cursor = JobReportCursor::after_consumed(seq);
                prop_assert!(cursor.is_consumed(seq));
                prop_assert_eq!(cursor.is_exhausted(), seq == JobReportSeq::MAX);
                prop_assert_eq!(cursor.next_seq(), seq.next());
            }
        }
    }

    mod is_consumed {
        use super::*;

        proptest! {
            #[test]
            fn matches_strict_less_than_next_or_true_when_exhausted(
                cursor in cursor_strategy(),
                raw in 1u64..=9_223_372_036_854_775_807,
            ) {
                let Some(seq) = JobReportSeq::try_from_u64(raw) else {
                    return Err(TestCaseError::fail("valid seq raw"));
                };
                let expected = match cursor {
                    JobReportCursor::Next(next) => seq < next,
                    JobReportCursor::Exhausted => true,
                };
                prop_assert_eq!(cursor.is_consumed(seq), expected);
            }
        }
    }

    mod next_seq {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_with_variant(cursor in cursor_strategy()) {
                match cursor {
                    JobReportCursor::Next(seq) => prop_assert_eq!(cursor.next_seq(), Some(seq)),
                    JobReportCursor::Exhausted => prop_assert_eq!(cursor.next_seq(), None),
                }
            }
        }
    }

    mod is_exhausted {
        use super::*;

        proptest! {
            #[test]
            fn matches_next_seq_none(cursor in cursor_strategy()) {
                prop_assert_eq!(cursor.is_exhausted(), cursor.next_seq().is_none());
            }
        }
    }

    mod max_cursor {
        use super::*;

        proptest! {
            #[test]
            fn is_commutative_matches_ord_and_unions_consumed_sets(
                a in cursor_strategy(),
                b in cursor_strategy(),
                raw in 1u64..=9_223_372_036_854_775_807,
            ) {
                let Some(seq) = JobReportSeq::try_from_u64(raw) else {
                    return Err(TestCaseError::fail("valid seq raw"));
                };
                let merged = a.max_cursor(b);
                prop_assert_eq!(merged, b.max_cursor(a));
                prop_assert_eq!(merged, a.max(b));
                prop_assert_eq!(merged.is_consumed(seq), a.is_consumed(seq) || b.is_consumed(seq));
            }
        }
    }
}

mod check_report_seq {
    use proptest::prelude::*;

    use super::super::{JobReportSeq, ReportSeqDisposition, check_report_seq};

    proptest! {
        #[test]
        fn matches_total_ordering_over_full_domain(
            expected_raw in 1u64..=9_223_372_036_854_775_807,
            received_raw in 1u64..=9_223_372_036_854_775_807,
        ) {
            if let (Some(expected), Some(received)) =
                (JobReportSeq::try_from_u64(expected_raw), JobReportSeq::try_from_u64(received_raw))
            {
                let expected_disp = match received_raw.cmp(&expected_raw) {
                    core::cmp::Ordering::Equal => ReportSeqDisposition::InOrder,
                    core::cmp::Ordering::Greater => ReportSeqDisposition::OutOfOrderFuture,
                    core::cmp::Ordering::Less => ReportSeqDisposition::StaleOrDuplicate,
                };
                prop_assert_eq!(check_report_seq(expected, received), expected_disp);
            }
        }
    }
}

mod persisted_artifact_kind {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_round_trip(idx in 0usize..5) {
            let kind = PersistedArtifactKind::members()[idx];
            prop_assert_eq!(kind.index(), idx);
            prop_assert_eq!(PersistedArtifactKind::verus_from_index(idx), Some(kind));
            prop_assert_eq!(PersistedArtifactKind::parse(kind.as_str()), Ok(kind));
            prop_assert_eq!(
                PersistedArtifactKind::verus_parse_bytes(kind.as_str().as_bytes()),
                Some(kind)
            );
        }
    }
}

mod format_version {
    use super::*;
    use crate::StoreIoErrorKind;

    proptest! {
        #[test]
        fn try_new_accepts_only_zero_through_three(raw in any::<u8>()) {
            let parsed = FormatVersion::try_new(raw);
            let from_str = raw.to_string().parse::<FormatVersion>();
            prop_assert_eq!(parsed.is_ok(), raw <= 3);
            prop_assert_eq!(from_str.is_ok(), raw <= 3);
            if let Ok(ver) = parsed {
                prop_assert_eq!(ver.as_u8(), raw);
                prop_assert_eq!(ver.is_legacy(), raw == 0);
                prop_assert_eq!(ver.is_current(), raw == 3);
                prop_assert_eq!(ver.requires_line_digest(), raw == 3);
                prop_assert_eq!(from_str.ok(), Some(ver));
            }
            prop_assert!("bad".parse::<FormatVersion>().is_err());
            let seq_str = (u64::from(raw) + 1).to_string();
            prop_assert!(seq_str.parse::<crate::JobReportSeq>().is_ok());
            prop_assert!("0".parse::<crate::JobReportSeq>().is_err());
            if let Err(unsupported) =
                FormatVersion::decode_optional(PersistedArtifactKind::EventLog, Some(u64::from(raw) + 4))
            {
                prop_assert!(!unsupported.to_string().is_empty());
            }
            let binding = SessionBinding::new(
                SessionId::const_new::<1>(),
                SessionOriginDigest::from_u128(u128::from(raw)),
            );
            prop_assert!(!binding.to_string().is_empty());
            for err in [WorkerSessionError::AlreadyBound(binding), WorkerSessionError::DirtyUnbound] {
                prop_assert!(!err.to_string().is_empty());
            }
            // Verify total mapping of std::io::ErrorKind into StoreIoErrorKind.
            let kinds = [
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
            for (io_kind, expected) in kinds {
                prop_assert_eq!(StoreIoErrorKind::from_io_error_kind(io_kind), expected);
            }
            #[cfg(feature = "serde")]
            {
                prop_assert!(serde_json::from_str::<SessionOriginDigest>("123").is_err());
                prop_assert!(serde_json::from_str::<SessionBinding>("123").is_err());
                prop_assert!(serde_json::from_str::<WorkerSessionSlot>("123").is_err());
                prop_assert!(serde_json::from_str::<crate::JobReportCursor>("\"bad\"").is_err());
                let next_cur = crate::JobReportCursor::Next(crate::JobReportSeq::const_new::<1>());
                if let Ok(json_next) = serde_json::to_string(&next_cur) {
                    prop_assert_eq!(serde_json::from_str::<crate::JobReportCursor>(&json_next).ok(), Some(next_cur));
                }
                if let Ok(json_ex) = serde_json::to_string(&crate::JobReportCursor::Exhausted) {
                    prop_assert_eq!(
                        serde_json::from_str::<crate::JobReportCursor>(&json_ex).ok(),
                        Some(crate::JobReportCursor::Exhausted)
                    );
                }
            }
        }
    }

    mod legacy_v0 {
        use super::*;

        proptest! {
            #[test]
            fn always_equals_zero(artifact_idx in 0usize..5) {
                let artifact = PersistedArtifactKind::members()[artifact_idx];
                prop_assert_eq!(FormatVersion::legacy_v0().as_u8(), 0);
                prop_assert_eq!(
                    FormatVersion::decode_optional(artifact, None),
                    Ok(FormatVersion::legacy_v0())
                );
            }
        }
    }

    mod current {
        use super::*;

        proptest! {
            #[test]
            fn always_equals_three(artifact_idx in 0usize..5) {
                let artifact = PersistedArtifactKind::members()[artifact_idx];
                prop_assert_eq!(FormatVersion::current().as_u8(), 3);
                prop_assert_eq!(
                    FormatVersion::decode_optional(artifact, Some(3)),
                    Ok(FormatVersion::current())
                );
            }
        }
    }

    mod as_u8 {
        use super::*;

        proptest! {
            #[test]
            fn matches_raw_domain_value(raw in 0u8..=FormatVersion::CURRENT.as_u8()) {
                if let Ok(ver) = FormatVersion::try_new(raw) {
                    prop_assert_eq!(ver.as_u8(), raw);
                }
            }
        }
    }

    mod is_legacy {
        use super::*;

        proptest! {
            #[test]
            fn holds_iff_zero(raw in 0u8..=FormatVersion::CURRENT.as_u8()) {
                if let Ok(ver) = FormatVersion::try_new(raw) {
                    prop_assert_eq!(ver.is_legacy(), raw == 0);
                }
            }
        }
    }

    mod is_current {
        use super::*;

        proptest! {
            #[test]
            fn holds_iff_current(raw in 0u8..=FormatVersion::CURRENT.as_u8()) {
                if let Ok(ver) = FormatVersion::try_new(raw) {
                    prop_assert_eq!(ver.is_current(), raw == FormatVersion::CURRENT.as_u8());
                }
            }
        }
    }

    mod requires_line_digest {
        use super::*;

        proptest! {
            #[test]
            fn holds_iff_three(raw in 0u8..=FormatVersion::CURRENT.as_u8()) {
                if let Ok(ver) = FormatVersion::try_new(raw) {
                    prop_assert_eq!(ver.requires_line_digest(), raw == 3);
                }
            }
        }
    }

    mod decode_optional {
        use super::*;

        proptest! {
            #[test]
            fn decodes_supported_and_rejects_every_future_version(
                artifact_idx in 0usize..5,
                raw in prop::option::of(prop_oneof![
                    Just(0u64),
                    1u64..=u64::from(FormatVersion::CURRENT.as_u8()),
                    Just(u64::from(FormatVersion::CURRENT.as_u8())),
                    Just(u64::from(FormatVersion::CURRENT.as_u8()) + 1),
                    (u64::from(FormatVersion::CURRENT.as_u8()) + 1)..=100u64,
                    any::<u64>(),
                ]),
            ) {
                let artifact = PersistedArtifactKind::members()[artifact_idx];
                let current = u64::from(FormatVersion::CURRENT.as_u8());
                let check = |raw: Option<u64>| -> Result<(), TestCaseError> {
                    let decoded = FormatVersion::decode_optional(artifact, raw);
                    match raw {
                        None | Some(0) => prop_assert_eq!(decoded, Ok(FormatVersion::LEGACY_V0)),
                        Some(v) if v <= current => {
                            let Ok(ver) = decoded else {
                                return Err(TestCaseError::fail(format!(
                                    "expected Ok for format_version {v}, got {decoded:?}"
                                )));
                            };
                            prop_assert_eq!(u64::from(ver.as_u8()), v);
                            if v == current {
                                prop_assert_eq!(ver, FormatVersion::CURRENT);
                            }
                        }
                        Some(future) => {
                            prop_assert!(decoded.is_err());
                            if let Err(err) = decoded {
                                prop_assert_eq!(err.artifact(), artifact);
                                prop_assert_eq!(err.found(), future);
                                prop_assert_eq!(err.max_supported(), FormatVersion::CURRENT);
                            }
                        }
                    }
                    Ok(())
                };

                check(raw)?;
                check(Some(current))?;
                check(Some(current + 1))?;
            }
        }
    }
}

mod unsupported_format_version {
    use super::*;

    mod artifact {
        use super::*;

        proptest! {
            #[test]
            fn preserves_artifact_for_any_future_version(
                artifact_idx in 0usize..5,
                future in prop_oneof![
                    Just(u64::from(FormatVersion::CURRENT.as_u8()) + 1),
                    (u64::from(FormatVersion::CURRENT.as_u8()) + 1)..=u64::MAX,
                ],
            ) {
                let artifact = PersistedArtifactKind::members()[artifact_idx];
                let next_future = u64::from(FormatVersion::CURRENT.as_u8()) + 1;
                for ver in [future, next_future] {
                    let res = FormatVersion::decode_optional(artifact, Some(ver));
                    prop_assert_eq!(
                        res.err().map(UnsupportedFormatVersion::artifact),
                        Some(artifact)
                    );
                }
            }
        }
    }

    mod found {
        use super::*;

        proptest! {
            #[test]
            fn preserves_observed_version(
                artifact_idx in 0usize..5,
                future in prop_oneof![
                    Just(u64::from(FormatVersion::CURRENT.as_u8()) + 1),
                    (u64::from(FormatVersion::CURRENT.as_u8()) + 1)..=u64::MAX,
                ],
            ) {
                let artifact = PersistedArtifactKind::members()[artifact_idx];
                let next_future = u64::from(FormatVersion::CURRENT.as_u8()) + 1;
                for ver in [future, next_future] {
                    let res = FormatVersion::decode_optional(artifact, Some(ver));
                    prop_assert_eq!(res.err().map(UnsupportedFormatVersion::found), Some(ver));
                }
            }
        }
    }

    mod max_supported {
        use super::*;

        proptest! {
            #[test]
            fn always_reports_current(
                artifact_idx in 0usize..5,
                future in prop_oneof![
                    Just(u64::from(FormatVersion::CURRENT.as_u8()) + 1),
                    (u64::from(FormatVersion::CURRENT.as_u8()) + 1)..=u64::MAX,
                ],
            ) {
                let artifact = PersistedArtifactKind::members()[artifact_idx];
                let next_future = u64::from(FormatVersion::CURRENT.as_u8()) + 1;
                for ver in [future, next_future] {
                    let res = FormatVersion::decode_optional(artifact, Some(ver));
                    prop_assert_eq!(
                        res.err().map(UnsupportedFormatVersion::max_supported),
                        Some(FormatVersion::CURRENT)
                    );
                }
            }
        }
    }
}

mod diagnose_tick_outcome {
    use symbiote_kernel::UnmatchedDataToken;
    use symbiote_scheduler::{AdmissionCount, BlockedCounts, CreatedJobCount};

    use crate::{DiagnosedTickOutcome, TickDiagnosisInput, TickKind, diagnose_tick_outcome};

    use super::*;

    proptest! {
        #[test]
        fn selected_and_blocked_never_collapse_to_idle_and_waiting_completes_iff_exited_and_drained(
            admitted_raw in 0u32..=16,
            queued_raw in 0u32..=16,
            root_exited in any::<bool>(),
            scopes_drained in any::<bool>(),
        ) {
            if let (Ok(admitted), Ok(queued)) = (
                AdmissionCount::try_new(admitted_raw),
                CreatedJobCount::try_new(queued_raw),
            ) && let Ok(counts) = BlockedCounts::try_new(admitted, queued)
            {
                let from_selected = diagnose_tick_outcome::<Vec<UnmatchedDataToken>>(
                    TickDiagnosisInput::Selected(counts),
                );
                prop_assert_ne!(from_selected.kind(), TickKind::Idle);
                prop_assert_eq!(from_selected, DiagnosedTickOutcome::Blocked(counts));

                let from_blocked = diagnose_tick_outcome::<Vec<UnmatchedDataToken>>(
                    TickDiagnosisInput::Blocked(counts),
                );
                prop_assert_ne!(from_blocked.kind(), TickKind::Idle);
                prop_assert_eq!(from_blocked, DiagnosedTickOutcome::Blocked(counts));
            }
            let stuck = diagnose_tick_outcome::<Vec<UnmatchedDataToken>>(
                TickDiagnosisInput::Stuck(Vec::new()),
            );
            prop_assert_eq!(stuck.kind(), TickKind::Stuck);
            let waiting = diagnose_tick_outcome::<Vec<UnmatchedDataToken>>(
                TickDiagnosisInput::Waiting { root_exited, scopes_drained },
            );
            let expected = if root_exited && scopes_drained {
                DiagnosedTickOutcome::Completed
            } else {
                DiagnosedTickOutcome::Idle
            };
            prop_assert_eq!(waiting.kind(), if root_exited && scopes_drained { TickKind::Completed } else { TickKind::Idle });
            prop_assert_eq!(waiting, expected);
            for &kind in super::super::ReportRefusalKind::members() {
                prop_assert_eq!(kind.is_domain(), kind == super::super::ReportRefusalKind::DomainRejected);
                prop_assert_eq!(kind.is_causal(), !kind.is_domain());
            }
            if let Some(sid) = symbiote_kernel::SessionId::try_from_u64(1) {
                let b_base = super::super::SessionBinding::new(
                    sid,
                    super::super::SessionOriginDigest::from_parts(10, 20),
                );
                let b_diff_high = super::super::SessionBinding::new(
                    sid,
                    super::super::SessionOriginDigest::from_parts(11, 20),
                );
                let b_diff_low = super::super::SessionBinding::new(
                    sid,
                    super::super::SessionOriginDigest::from_parts(10, 21),
                );
                let mut slot = super::super::WorkerSessionSlot::new();
                prop_assert_eq!(slot.bind_or_verify(b_base), Ok(()));
                prop_assert_eq!(slot.bind_or_verify(b_base), Ok(()));
                prop_assert_eq!(slot.bind_or_verify(b_diff_high), Err(b_base));
                prop_assert_eq!(slot.bind_or_verify(b_diff_low), Err(b_base));
                prop_assert_eq!(
                    slot.bind_or_verify_with_state(b_diff_high, WorkerRetentionState::Clean),
                    Err(WorkerSessionError::AlreadyBound(b_base))
                );
                prop_assert_eq!(
                    slot.bind_or_verify_with_state(b_diff_low, WorkerRetentionState::Clean),
                    Err(WorkerSessionError::AlreadyBound(b_base))
                );
            }
            // Cover held_report, job_watch, and report_cursors edge branches in property suite.
            prop_assert_eq!(
                crate::held_report::HeldReport::Doubt { in_doubt: true, by_worker: false }
                    .fate(false),
                crate::held_report::HeldReportFate::Queue
            );
            let due_new = crate::job_watch::WorkerSync::Due.worker_bound(true, true);
            prop_assert_eq!(due_new.worker_borrowed(), crate::job_watch::WorkerSync::DueForNewWorker);
            prop_assert_eq!(
                crate::job_watch::WorkerSync::Due.worker_bound(true, false),
                crate::job_watch::WorkerSync::Due
            );
            if let Some(job) = symbiote_kernel::JobId::try_from_u64(1) {
                let mut watches = crate::job_watch::JobWatches::new();
                watches.dispatched(job, true);
                prop_assert_eq!(
                    watches.next_lost(
                        &|_| Some(symbiote_kernel::JobPhase::Running),
                        &|_| false,
                    ),
                    None
                );
                watches.worker_changed(
                    std::collections::BTreeSet::from([job]),
                    true,
                    &|_| Some(symbiote_kernel::JobPhase::Running),
                    &|_| false,
                );
                prop_assert_eq!(
                    watches.next_lost(
                        &|_| Some(symbiote_kernel::JobPhase::Running),
                        &|_| true,
                    ),
                    None
                );
                let mut empty_cursors = crate::report_cursors::ReportCursors::with_max_records(0);
                prop_assert!(
                    empty_cursors
                        .reserve_record(
                            job,
                            super::super::JobReportCursor::Next(super::super::JobReportSeq::const_new::<1>()),
                        )
                        .is_err()
                );
                let mut cursors = crate::report_cursors::ReportCursors::with_max_records(4);
                cursors.rebuild(job, u64::MAX);
                if let Some(job2) = symbiote_kernel::JobId::try_from_u64(2) {
                    for fail in [true, false] {
                        if let Ok(slot) = cursors.reserve_record(
                            job2,
                            super::super::JobReportCursor::Next(super::super::JobReportSeq::const_new::<1>()),
                        ) {
                            let res = slot.commit_after(|| if fail { Err("io") } else { Ok(()) });
                            prop_assert_eq!(res.is_err(), fail);
                        }
                    }
                }
            }
        }
    }
}

mod store_error_kind {
    use super::super::{StoreErrorKind, StoreFailureClass};
    use super::*;

    proptest! {
        #[test]
        fn failure_class_and_predicates_partition_all_members(idx in 0usize..15) {
            let kind = StoreErrorKind::members()[idx];
            prop_assert_eq!(kind.index(), idx);
            prop_assert_eq!(StoreErrorKind::verus_from_index(idx), Some(kind));
            prop_assert_eq!(StoreErrorKind::parse(kind.as_str()), Ok(kind));
            prop_assert_eq!(kind.is_transient(), !kind.is_permanent());
            prop_assert_eq!(
                kind.is_transient(),
                kind.failure_class() == StoreFailureClass::Transient
            );
            if kind.is_permanent_record_error() {
                prop_assert!(kind.is_permanent());
            }
        }
    }
}
