use proptest::prelude::*;

use symbiote_kernel::{
    CapabilityId, CompositeEntryRejectionReason, ExpansionState, JobId, RetrySafetyEvidence,
    RetrySafetyKind, RetryWitnessId, RevisionId, ScopeDrainState, ScopeInstanceId,
    ScopeOutputState, SessionId, SpliceAdmissibility, SpliceRejectionReason,
};

const MAX_I64_U64: u64 = 9_223_372_036_854_775_807;

mod capability_id {
    use super::*;

    mod saturating_from_u16 {
        use super::*;

        proptest! {
            #[test]
            fn clamps_zero_to_one_and_preserves_positive_u16(raw in any::<u16>()) {
                let cap = CapabilityId::saturating_from_u16(raw);
                prop_assert_eq!(cap.as_u16(), raw.max(1));
            }
        }
    }
}

proptest! {
    #[test]
    fn u64_domain_ids_match_positive_i64_range(raw in any::<u64>()) {
        let expected = (1..=MAX_I64_U64).contains(&raw);
        prop_assert_eq!(SessionId::try_from_u64(raw).is_some(), expected);
        let rev = RevisionId::try_from_u64(raw);
        prop_assert_eq!(rev.is_some(), expected);
        if let Some(r) = rev {
            prop_assert_eq!(r.next().map(RevisionId::as_u64), (raw < MAX_I64_U64).then_some(raw + 1));
        }
        prop_assert_eq!(JobId::try_from_u64(raw).is_some(), expected);
        let scope = ScopeInstanceId::try_from_u64(raw);
        prop_assert_eq!(scope.is_some(), expected);
        if let Some(s) = scope {
            prop_assert_eq!(s.as_u64(), raw);
        }
    }

    #[test]
    fn capability_id_matches_nonzero_u16(raw in any::<u16>()) {
        prop_assert_eq!(CapabilityId::try_from_u16(raw).is_some(), raw >= 1);
    }

    #[test]
    fn retry_safety_evidence_preserves_kind_and_id(raw in any::<u64>()) {
        let expected = (1..=MAX_I64_U64).contains(&raw);
        let parsed = RetryWitnessId::try_from_u64(raw);
        prop_assert_eq!(parsed.is_some(), expected);
        if let Some(id) = parsed {
            prop_assert_eq!(id.as_u64(), raw);
            let typed = RetrySafetyEvidence::typed_semantics(id);
            prop_assert_eq!(typed.kind(), RetrySafetyKind::TypedSemantics);
            prop_assert_eq!(typed.witness_id(), id);

            let policy = RetrySafetyEvidence::explicit_policy(id);
            prop_assert_eq!(policy.kind(), RetrySafetyKind::ExplicitPolicy);
            prop_assert_eq!(policy.witness_id(), id);
        }
    }

    #[test]
    fn retry_witness_id_from_masked_u64_masks_63_bits_and_maps_zero_to_one(raw in any::<u64>()) {
        let witness = RetryWitnessId::from_masked_u64(raw);
        let masked = raw & MAX_I64_U64;
        let expected = if masked == 0 { 1 } else { masked };
        prop_assert_eq!(witness.as_u64(), expected);
    }

    #[test]
    fn retry_witness_id_from_job_id_is_lossless(raw in 1u64..=MAX_I64_U64) {
        if let Some(job_id) = JobId::try_from_u64(raw) {
            let via_fn = RetryWitnessId::from_job_id(job_id);
            let via_from = RetryWitnessId::from(job_id);
            prop_assert_eq!(via_fn, via_from);
            prop_assert_eq!(via_from.as_u64(), raw);
        }
    }

    #[test]
    fn scope_output_state_index_and_predicate_match(idx in 0usize..=4) {
        let parsed = ScopeOutputState::verus_from_index(idx);
        prop_assert_eq!(parsed.is_some(), idx < 2);
        if let Some(state) = parsed {
            prop_assert_eq!(state.is_returned(), state == ScopeOutputState::Returned);
        }
    }

    #[test]
    fn scope_drain_state_index_and_predicate_match(idx in 0usize..=4) {
        let parsed = ScopeDrainState::verus_from_index(idx);
        prop_assert_eq!(parsed.is_some(), idx < 2);
        if let Some(state) = parsed {
            prop_assert_eq!(state.is_drained(), state == ScopeDrainState::Drained);
        }
    }

    #[test]
    fn expansion_state_index_and_predicates_match(idx in 0usize..=5) {
        let parsed = ExpansionState::verus_from_index(idx);
        prop_assert_eq!(parsed.is_some(), idx < 3);
        if let Some(state) = parsed {
            let resolved = matches!(state, ExpansionState::Admitted | ExpansionState::Rejected);
            prop_assert_eq!(state.is_resolved(), resolved);
            prop_assert_eq!(state.is_pending(), !resolved);
        }
    }

    #[test]
    fn splice_admissibility_index_and_predicate_match(idx in 0usize..=4) {
        let parsed = SpliceAdmissibility::verus_from_index(idx);
        prop_assert_eq!(parsed.is_some(), idx < 2);
        if let Some(admissibility) = parsed {
            prop_assert_eq!(
                admissibility.is_admissible(),
                admissibility == SpliceAdmissibility::Admissible
            );
        }
    }

    #[test]
    fn splice_rejection_reason_index_round_trips(idx in 0usize..=9) {
        let parsed = SpliceRejectionReason::verus_from_index(idx);
        prop_assert_eq!(parsed.is_some(), idx < 7);
        if let Some(reason) = parsed {
            prop_assert_eq!(
                SpliceRejectionReason::verus_parse_bytes(reason.as_str().as_bytes()),
                Some(reason)
            );
        }
    }

    #[test]
    fn composite_entry_rejection_reason_index_round_trips(idx in 0usize..=5) {
        let parsed = CompositeEntryRejectionReason::verus_from_index(idx);
        prop_assert_eq!(parsed.is_some(), idx < 3);
        if let Some(reason) = parsed {
            prop_assert_eq!(
                CompositeEntryRejectionReason::verus_parse_bytes(reason.as_str().as_bytes()),
                Some(reason)
            );
        }
    }

    #[test]
    fn late_notification_count_respects_bound_and_increment(raw in any::<u8>()) {
        let parsed = symbiote_kernel::LateNotificationCount::try_new(raw);
        prop_assert_eq!(parsed.is_ok(), raw <= 64);
        if let Ok(count) = parsed {
            prop_assert_eq!(count.as_u8(), raw);
            prop_assert_eq!(count.as_usize(), usize::from(raw));
            prop_assert_eq!(count.can_record(), raw < 64);
            prop_assert_eq!(
                count.increment().map(symbiote_kernel::LateNotificationCount::as_u8),
                (raw < 64).then_some(raw + 1)
            );
        }
    }
}

mod session_run_salt {
    use core::num::NonZeroU64;

    use proptest::prelude::*;

    use symbiote_kernel::SessionRunSalt;

    proptest! {
        #[test]
        fn try_new_matches_bounded_positive_range(raw in 1u64..=u64::MAX) {
            if let Some(nz) = NonZeroU64::new(raw) {
                let expected_ok = raw <= 9_223_372_036_854_775_807;
                let parsed = SessionRunSalt::try_new(nz);
                prop_assert_eq!(parsed.is_ok(), expected_ok);
                if let Ok(salt) = parsed {
                    prop_assert_eq!(salt.as_inner().get(), raw);
                    #[cfg(feature = "serde")]
                    {
                        let encoded = serde_json::to_string(&salt);
                        prop_assert!(encoded.is_ok());
                        if let Ok(json) = encoded {
                            prop_assert_eq!(
                                serde_json::from_str::<SessionRunSalt>(&json).ok(),
                                Some(salt)
                            );
                        }
                    }
                }
            }
        }
    }
}

mod retry_evidence_count {
    use proptest::prelude::*;

    use symbiote_kernel::RetryEvidenceCount;

    proptest! {
        #[test]
        fn try_new_and_increment_match_bound(raw in any::<u8>()) {
            let parsed = RetryEvidenceCount::try_new(raw);
            prop_assert_eq!(parsed.is_ok(), raw <= 16);
            if let Ok(count) = parsed {
                prop_assert_eq!(count.as_u8(), raw);
                prop_assert_eq!(count.as_usize(), usize::from(raw));
                prop_assert_eq!(count.can_record(), raw < 16);
                prop_assert_eq!(
                    count.increment().map(RetryEvidenceCount::as_u8),
                    (raw < 16).then_some(raw + 1)
                );
            }
        }
    }
}

mod session_late_notification_count {
    use proptest::prelude::*;

    use symbiote_kernel::SessionLateNotificationCount;

    proptest! {
        #[test]
        fn try_new_and_increment_match_bound(raw in 0u16..=600) {
            let parsed = SessionLateNotificationCount::try_new(raw);
            prop_assert_eq!(parsed.is_ok(), raw <= 512);
            if let Ok(count) = parsed {
                prop_assert_eq!(count.as_u16(), raw);
                prop_assert_eq!(count.as_usize(), usize::from(raw));
                prop_assert_eq!(count.can_record(), raw < 512);
                prop_assert_eq!(
                    count.increment().map(SessionLateNotificationCount::as_u16),
                    (raw < 512).then_some(raw + 1)
                );
            }
        }
    }
}

mod job_lifecycle {
    mod can_retry {
        use proptest::prelude::*;
        use symbiote_event_log::EventId;
        use symbiote_kernel::JobLifecycle;

        proptest! {
            #[test]
            fn permits_only_uncancelled_doubt_or_failure_for_any_event_ids(seq in 1u64..=10_000) {
                let event = |producer| EventId::try_new(producer, seq)
                    .map_err(|err| TestCaseError::fail(err.to_string()));
                let in_doubt_event = event(1)?;
                let cancel = event(2)?;
                let observed = JobLifecycle::CancelObserved {
                    cancel_event: cancel,
                    ack_event: event(3)?,
                    bounding_deadline: None,
                };

                for cancel_request in [None, Some(cancel)] {
                    let doubt = JobLifecycle::InDoubt { in_doubt_event, cancel_request };
                    let failed = JobLifecycle::Failed { cancel_request };
                    prop_assert_eq!(doubt.can_retry(), cancel_request.is_none());
                    prop_assert_eq!(failed.can_retry(), cancel_request.is_none());
                    for job in [
                        JobLifecycle::Submitted { cancel_request },
                        JobLifecycle::Running { cancel_request },
                        JobLifecycle::Succeeded { cancel_request },
                        JobLifecycle::Cancelled { cancel_request },
                    ] {
                        prop_assert!(!job.can_retry(), "{job:?}");
                    }
                }
                for job in [JobLifecycle::Created, observed, JobLifecycle::Retried] {
                    prop_assert!(!job.can_retry(), "{job:?}");
                }
            }
        }
    }
}

mod epoch_millis {
    use proptest::prelude::*;

    use symbiote_kernel::EpochMillis;

    mod from_millis {
        use super::*;

        proptest! {
            #[test]
            fn preserves_arbitrary_millisecond_values_and_order(
                lhs in any::<u64>(),
                rhs in any::<u64>(),
            ) {
                let a = EpochMillis::from_millis(lhs);
                let b = EpochMillis::from_millis(rhs);
                prop_assert_eq!(a.as_millis(), lhs);
                prop_assert_eq!(a == EpochMillis::ZERO, lhs == 0);
                prop_assert_eq!(a.cmp(&b), lhs.cmp(&rhs));
            }
        }
    }

    mod as_millis {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_raw_millisecond_count(raw in any::<u64>()) {
                let ts = EpochMillis::from_millis(raw);
                prop_assert_eq!(ts.as_millis(), raw);
                prop_assert_eq!(EpochMillis::from_millis(ts.as_millis()), ts);
            }
        }
    }

    mod saturating_add_millis {
        use super::*;

        proptest! {
            #[test]
            fn matches_u64_saturating_add(base in any::<u64>(), delta in any::<u64>()) {
                let ts = EpochMillis::from_millis(base);
                let out = ts.saturating_add_millis(delta);
                prop_assert_eq!(out.as_millis(), base.saturating_add(delta));
                prop_assert!(out.has_reached(ts));
            }
        }
    }

    mod has_reached {
        use super::*;

        proptest! {
            #[test]
            fn matches_total_order_on_millis(lhs in any::<u64>(), rhs in any::<u64>()) {
                let a = EpochMillis::from_millis(lhs);
                let b = EpochMillis::from_millis(rhs);
                prop_assert_eq!(a.has_reached(b), lhs >= rhs);
            }
        }
    }

    #[cfg(feature = "serde")]
    mod serde {
        use super::*;

        proptest! {
            #[test]
            fn roundtrips_any_u64_epoch_millis(raw in any::<u64>()) {
                let ts = EpochMillis::from_millis(raw);
                let expected = raw.to_string();
                let encoded = serde_json::to_string(&ts).ok();
                prop_assert_eq!(encoded.as_deref(), Some(expected.as_str()));
                if let Some(json) = encoded {
                    let decoded: Result<EpochMillis, _> = serde_json::from_str(&json);
                    prop_assert_eq!(decoded.ok(), Some(ts));
                }
            }
        }
    }
}

mod splice_rejection_reason {
    use proptest::prelude::*;
    use symbiote_petri::{PlaceId, SpliceError, TransitionId};

    use symbiote_kernel::SpliceRejectionReason;

    mod from_splice_error {
        use super::*;

        proptest! {
            #[test]
            fn classifies_every_splice_error_variant_deterministically(
                variant in 0u8..=7u8,
                id_raw in 1u16..=4096u16,
                count in 2usize..=512usize,
            ) {
                let place = PlaceId::try_from_u16(id_raw);
                let tr = TransitionId::try_from_u16(id_raw);
                prop_assert!(place.is_some());
                prop_assert!(tr.is_some());
                if let (Some(place), Some(tr)) = (place, tr) {
                    let (err, expected) = match variant {
                        0 => (
                            SpliceError::UnknownTargetTransition(tr),
                            SpliceRejectionReason::UnknownTargetTransition,
                        ),
                        1 => (
                            SpliceError::PlaceLimitExceeded {
                                total: count,
                                max: symbiote_petri::MAX_PLACES,
                            },
                            SpliceRejectionReason::PlaceLimitExceeded,
                        ),
                        2 => (
                            SpliceError::TransitionLimitExceeded {
                                total: count,
                                max: symbiote_petri::MAX_TRANSITIONS,
                            },
                            SpliceRejectionReason::TransitionLimitExceeded,
                        ),
                        3 => (
                            SpliceError::OutputPortLimitExceeded {
                                transition: tr,
                                count,
                                max: 64,
                            },
                            SpliceRejectionReason::OutputPortLimitExceeded,
                        ),
                        4 => (
                            SpliceError::TerminalInDegreeExceeded { place, in_degree: count },
                            SpliceRejectionReason::TerminalInDegreeExceeded,
                        ),
                        5 => (
                            SpliceError::EmptyTargetOutputs,
                            SpliceRejectionReason::InvalidTargetOutputs,
                        ),
                        6 => (
                            SpliceError::UnknownTargetOutputPlace(place),
                            SpliceRejectionReason::InvalidTargetOutputs,
                        ),
                        _ => (
                            SpliceError::TargetOutputTargetsEntry(place),
                            SpliceRejectionReason::InvalidTargetOutputs,
                        ),
                    };
                    prop_assert_eq!(SpliceRejectionReason::from_splice_error(err), expected);
                    prop_assert_eq!(SpliceRejectionReason::from(err), expected);
                }
            }
        }
    }
}

mod fnv1a_128 {
    use proptest::prelude::*;

    use symbiote_kernel::{fnv1a_128, fnv1a_128_hex};

    proptest! {
        #[test]
        fn formats_as_exact_32_byte_big_endian_hex(
            bytes in prop::collection::vec(any::<u8>(), 0..=256)
        ) {
            let raw = fnv1a_128(&bytes);
            prop_assert_eq!(format!("{raw:032x}"), fnv1a_128_hex(&bytes));
        }
    }
}

mod fnv1a_128_hex {
    use proptest::prelude::*;

    use symbiote_kernel::fnv1a_128_hex;

    proptest! {
        #[test]
        fn always_produces_32_lowercase_hex_bytes(
            bytes in prop::collection::vec(any::<u8>(), 0..=256)
        ) {
            let hex = fnv1a_128_hex(&bytes);
            prop_assert_eq!(hex.len(), 32);
            prop_assert!(hex.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
            prop_assert_eq!(hex, fnv1a_128_hex(&bytes));
        }
    }
}

mod digest_algorithm {
    use proptest::prelude::*;

    use symbiote_kernel::DigestAlgorithm;

    proptest! {
        #[test]
        fn index_and_wire_metadata_match_closed_set(idx in 0usize..=4) {
            let parsed = DigestAlgorithm::verus_from_index(idx);
            prop_assert_eq!(parsed.is_some(), idx < 2);
            if let Some(alg) = parsed {
                prop_assert_eq!(alg.is_cryptographic(), alg == DigestAlgorithm::Sha256);
                prop_assert_eq!(alg.labeled_len(), alg.prefix_len() + alg.hex_len());
                prop_assert_eq!(alg.prefix().len(), alg.prefix_len());
                prop_assert_eq!(
                    DigestAlgorithm::verus_parse_bytes(alg.as_str().as_bytes()),
                    Some(alg)
                );
            }
        }
    }
}

mod artifact_digest {
    use proptest::prelude::*;

    use symbiote_kernel::sha256_hex;
    use symbiote_kernel::{ArtifactDigest, DigestAlgorithm, fnv1a_128_hex};

    proptest! {
        #[test]
        fn try_new_matches_exact_length_and_lowercase_hex(raw in "[0-9a-fA-Fg]{0,40}") {
            let expected_ok = raw.len() == 32
                && raw.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            let parsed = ArtifactDigest::try_new(raw.clone());
            prop_assert_eq!(parsed.is_ok(), expected_ok);
            if let Ok(digest) = parsed {
                prop_assert_eq!(digest.as_str(), raw.as_str());
                prop_assert_eq!(digest.algorithm(), DigestAlgorithm::Fnv1a128);
                prop_assert!(!digest.is_labeled());
            }
        }

        #[test]
        fn try_new_rejects_unknown_algorithm_prefixes(
            prefix in "(md5|sha1|sha512|blake2|blake3|SHA256|FNV1A128|xxhash64)",
            hex in "[0-9a-f]{32}|[0-9a-f]{64}",
        ) {
            let raw = format!("{prefix}:{hex}");
            prop_assert_eq!(
                ArtifactDigest::try_new(raw),
                Err(symbiote_kernel::ArtifactDigestError::UnknownAlgorithm)
            );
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
                    prop_assert_eq!(d.hex_str(), expected.as_str());
                    prop_assert_eq!(d.algorithm(), DigestAlgorithm::Fnv1a128);
                    prop_assert!(!d.is_labeled());
                    prop_assert!(d.verify_bytes(&bytes));
                }
            }
        }
    }

    mod fnv1a128_from_bytes {
        use super::*;

        proptest! {
            #[test]
            fn produces_labeled_fnv1a128_digest_that_verifies_payload(
                bytes in prop::collection::vec(any::<u8>(), 0..=256)
            ) {
                let digest = ArtifactDigest::fnv1a128_from_bytes(&bytes);
                prop_assert!(digest.is_ok());
                if let Ok(d) = digest {
                    let expected_hex = fnv1a_128_hex(&bytes);
                    prop_assert_eq!(d.as_str(), format!("fnv1a128:{expected_hex}"));
                    prop_assert_eq!(d.hex_str(), expected_hex.as_str());
                    prop_assert_eq!(d.algorithm(), DigestAlgorithm::Fnv1a128);
                    prop_assert!(d.is_labeled());
                    prop_assert!(!d.is_cryptographic());
                    prop_assert!(d.verify_bytes(&bytes));
                }
            }
        }
    }

    mod sha256_from_bytes {
        use super::*;

        proptest! {
            #[test]
            fn produces_labeled_sha256_digest_that_verifies_payload(
                bytes in prop::collection::vec(any::<u8>(), 0..=256)
            ) {
                let digest = ArtifactDigest::sha256_from_bytes(&bytes);
                prop_assert!(digest.is_ok());
                if let Ok(d) = digest {
                    let expected_hex = sha256_hex(&bytes);
                    prop_assert_eq!(d.as_str(), format!("sha256:{expected_hex}"));
                    prop_assert_eq!(d.hex_str(), expected_hex.as_str());
                    prop_assert_eq!(d.algorithm(), DigestAlgorithm::Sha256);
                    prop_assert!(d.is_labeled());
                    prop_assert!(d.is_cryptographic());
                    prop_assert!(d.verify_bytes(&bytes));
                }
            }
        }
    }

    mod verify_bytes {
        use super::*;

        proptest! {
            #[test]
            fn accepts_matching_payload_and_rejects_bit_flip_for_both_algorithms(
                bytes in prop::collection::vec(any::<u8>(), 1..=256),
                flip_pos in any::<usize>(),
                flip_mask in 1u8..=u8::MAX,
            ) {
                let mut tampered = bytes.clone();
                let idx = flip_pos % tampered.len();
                tampered[idx] ^= flip_mask;

                let fnv_legacy = ArtifactDigest::from_bytes(&bytes);
                let fnv_labeled = ArtifactDigest::fnv1a128_from_bytes(&bytes);
                let sha_labeled = ArtifactDigest::sha256_from_bytes(&bytes);
                prop_assert!(fnv_legacy.is_ok());
                prop_assert!(fnv_labeled.is_ok());
                prop_assert!(sha_labeled.is_ok());
                if let (Ok(legacy), Ok(fnv), Ok(sha)) = (fnv_legacy, fnv_labeled, sha_labeled) {
                    prop_assert!(legacy.verify_bytes(&bytes));
                    prop_assert!(!legacy.verify_bytes(&tampered));
                    prop_assert!(fnv.verify_bytes(&bytes));
                    prop_assert!(!fnv.verify_bytes(&tampered));
                    prop_assert!(sha.verify_bytes(&bytes));
                    prop_assert!(!sha.verify_bytes(&tampered));
                }
            }

            #[test]
            fn rejects_single_position_sha256_hex_mutation_and_matches_payload_equality(
                lhs in prop::collection::vec(any::<u8>(), 0..=64),
                rhs in prop::collection::vec(any::<u8>(), 0..=64),
                hex_pos in 0usize..64,
            ) {
                let digest = ArtifactDigest::sha256_from_bytes(&lhs);
                prop_assert!(digest.is_ok());
                if let Ok(digest) = digest {
                    prop_assert!(digest.verify_bytes(&lhs));
                    prop_assert_eq!(digest.verify_bytes(&rhs), lhs == rhs);

                    let mut hex_bytes = digest.hex_str().as_bytes().to_vec();
                    hex_bytes[hex_pos] = if hex_bytes[hex_pos] == b'0' { b'1' } else { b'0' };
                    let mutated_hex = String::from_utf8(hex_bytes);
                    prop_assert!(mutated_hex.is_ok());
                    if let Ok(mutated_hex) = mutated_hex {
                        let altered = ArtifactDigest::try_new(format!("sha256:{mutated_hex}"));
                        prop_assert!(altered.is_ok());
                        if let Ok(altered) = altered {
                            prop_assert!(!altered.verify_bytes(&lhs));
                        }
                    }
                }
            }
        }
    }

    mod storage_file_name {
        use super::*;

        proptest! {
            #[test]
            fn round_trips_through_from_storage_file_name_for_all_forms(
                bytes in prop::collection::vec(any::<u8>(), 0..=128)
            ) {
                for digest in [
                    ArtifactDigest::from_bytes(&bytes),
                    ArtifactDigest::fnv1a128_from_bytes(&bytes),
                    ArtifactDigest::sha256_from_bytes(&bytes),
                ] {
                    prop_assert!(digest.is_ok());
                    if let Ok(d) = digest {
                        let name = d.storage_file_name();
                        prop_assert!(!name.contains(':'));
                        prop_assert!(!name.contains('-'));
                        prop_assert_eq!(ArtifactDigest::from_storage_file_name(&name), Ok(d));
                    }
                }
            }
        }
    }

    mod first_hex_byte {
        use super::*;

        proptest! {
            #[test]
            fn equals_leading_byte_of_hex_payload_across_all_forms(
                raw32 in "[0-9a-f]{32}",
                raw64 in "[0-9a-f]{64}",
            ) {
                let expected32 = raw32.as_bytes()[0];
                let expected64 = raw64.as_bytes()[0];
                let legacy = ArtifactDigest::try_new(raw32.clone());
                let labeled_fnv = ArtifactDigest::try_new(format!("fnv1a128:{raw32}"));
                let labeled_sha = ArtifactDigest::try_new(format!("sha256:{raw64}"));
                prop_assert_eq!(legacy.as_ref().map(ArtifactDigest::first_hex_byte), Ok(expected32));
                prop_assert_eq!(labeled_fnv.as_ref().map(ArtifactDigest::first_hex_byte), Ok(expected32));
                prop_assert_eq!(labeled_sha.as_ref().map(ArtifactDigest::first_hex_byte), Ok(expected64));
            }
        }
    }
}

mod coordinator_steering_state {
    use proptest::prelude::*;

    use symbiote_kernel::CoordinatorSteeringState;

    proptest! {
        #[test]
        fn allows_admissions_and_is_paused_partition_all_members(
            idx in 0usize..CoordinatorSteeringState::members().len(),
        ) {
            let state = CoordinatorSteeringState::members()[idx];
            prop_assert_ne!(state.allows_admissions(), state.is_paused());
            prop_assert_eq!(CoordinatorSteeringState::parse(state.as_str()), Ok(state));
        }
    }
}

mod steering_guidance {
    use proptest::prelude::*;

    use symbiote_kernel::{MAX_STEERING_GUIDANCE_BYTES, SteeringGuidance};

    proptest! {
        #[test]
        fn accepts_trimmed_non_empty_within_bounds_and_rejects_empty_or_oversized(
            raw in "[a-zA-Z0-9 _-]{0,80}",
        ) {
            let trimmed = raw.trim_ascii().to_owned();
            if trimmed.is_empty() {
                prop_assert!(SteeringGuidance::try_new(raw).is_err());
            } else {
                let parsed = SteeringGuidance::try_new(raw);
                prop_assert_eq!(parsed.as_ref().map(SteeringGuidance::as_str), Ok(trimmed.as_str()));
            }
            let oversized = "x".repeat(MAX_STEERING_GUIDANCE_BYTES + 1);
            prop_assert!(SteeringGuidance::try_new(oversized).is_err());
        }
    }
}

mod consumed_guidance_count {
    use proptest::prelude::*;

    use symbiote_kernel::{ConsumedGuidanceCount, MAX_PENDING_STEERING_GUIDANCE};

    proptest! {
        #[test]
        fn from_len_matches_positive_bound_domain(raw in 0usize..=128) {
            let parsed = ConsumedGuidanceCount::from_len(raw);
            if (1..=MAX_PENDING_STEERING_GUIDANCE).contains(&raw) {
                prop_assert_eq!(parsed.map(ConsumedGuidanceCount::as_usize), Some(raw));
                prop_assert_eq!(parsed.map(ConsumedGuidanceCount::as_u8), u8::try_from(raw).ok());
            } else {
                prop_assert_eq!(parsed, None);
            }
        }
    }
}

mod session_status {
    use proptest::prelude::*;

    use symbiote_kernel::SessionStatus;

    mod is_active {
        use super::*;

        proptest! {
            #[test]
            fn complements_is_terminal_and_roundtrips_wire_name(
                idx in 0usize..SessionStatus::members().len(),
            ) {
                let status = SessionStatus::members()[idx];
                prop_assert_ne!(status.is_active(), status.is_terminal());
                prop_assert_eq!(status.is_active(), status == SessionStatus::Active);
                prop_assert_eq!(SessionStatus::parse(status.as_str()), Ok(status));
            }
        }
    }

    mod is_terminal {
        use super::*;

        proptest! {
            #[test]
            fn true_only_for_completed_or_cancelled(
                idx in 0usize..SessionStatus::members().len(),
            ) {
                let status = SessionStatus::members()[idx];
                prop_assert_eq!(
                    status.is_terminal(),
                    matches!(status, SessionStatus::Completed | SessionStatus::Cancelled)
                );
            }
        }
    }
}

mod domain_from_str_and_traits {
    use proptest::prelude::*;
    use symbiote_event_log::EventId;

    #[cfg(feature = "serde")]
    use symbiote_kernel::EpochMillis;
    use symbiote_kernel::{
        ArtifactDigest, CapabilityId, ConsumedGuidanceCount, DigestAlgorithm, JobId, JobLifecycle,
        JobPhase, LateNotificationCount, PendingSteeringGuidance, RetryEvidenceCount,
        RetrySafetyEvidence, RetryWitnessId, RevisionId, ScopeInstanceId, SessionId,
        SessionLateNotificationCount, SessionRunSalt,
    };

    proptest! {
        #[test]
        fn numeric_domains_parse_from_str_and_reject_non_numeric(
            raw_u64 in 0u64..=2000,
            raw_u16 in 0u16..=2000,
            raw_u8 in 0u8..=128,
        ) {
            let s64 = raw_u64.to_string();
            let bad64 = format!("x{raw_u64}");
            prop_assert_eq!(s64.parse::<SessionId>().ok(), SessionId::try_from_u64(raw_u64));
            prop_assert!(bad64.parse::<SessionId>().is_err());
            prop_assert_eq!(
                s64.parse::<SessionRunSalt>().ok(),
                core::num::NonZeroU64::new(raw_u64).and_then(|nz| SessionRunSalt::try_new(nz).ok())
            );
            prop_assert!(bad64.parse::<SessionRunSalt>().is_err());
            prop_assert_eq!(s64.parse::<RevisionId>().ok(), RevisionId::try_from_u64(raw_u64));
            prop_assert!(bad64.parse::<RevisionId>().is_err());
            prop_assert_eq!(s64.parse::<JobId>().ok(), JobId::try_from_u64(raw_u64));
            prop_assert!(bad64.parse::<JobId>().is_err());
            prop_assert_eq!(s64.parse::<ScopeInstanceId>().ok(), ScopeInstanceId::try_from_u64(raw_u64));
            prop_assert!(bad64.parse::<ScopeInstanceId>().is_err());
            prop_assert_eq!(s64.parse::<RetryWitnessId>().ok(), RetryWitnessId::try_from_u64(raw_u64));
            prop_assert!(bad64.parse::<RetryWitnessId>().is_err());

            let s16 = raw_u16.to_string();
            let bad16 = format!("x{raw_u16}");
            prop_assert_eq!(s16.parse::<CapabilityId>().ok(), CapabilityId::try_from_u16(raw_u16));
            prop_assert!(bad16.parse::<CapabilityId>().is_err());
            prop_assert_eq!(
                s16.parse::<SessionLateNotificationCount>().is_ok(),
                SessionLateNotificationCount::try_new(raw_u16).is_ok()
            );
            prop_assert!(bad16.parse::<SessionLateNotificationCount>().is_err());

            let s8 = raw_u8.to_string();
            let bad8 = format!("x{raw_u8}");
            prop_assert_eq!(
                s8.parse::<LateNotificationCount>().is_ok(),
                LateNotificationCount::try_new(raw_u8).is_ok()
            );
            prop_assert!(bad8.parse::<LateNotificationCount>().is_err());
            prop_assert_eq!(
                s8.parse::<RetryEvidenceCount>().is_ok(),
                RetryEvidenceCount::try_new(raw_u8).is_ok()
            );
            prop_assert!(bad8.parse::<RetryEvidenceCount>().is_err());
            prop_assert_eq!(
                s8.parse::<ConsumedGuidanceCount>().ok(),
                ConsumedGuidanceCount::from_len(usize::from(raw_u8))
            );
            prop_assert!(bad8.parse::<ConsumedGuidanceCount>().is_err());
        }

        #[test]
        fn artifact_digest_algorithms_ordering_conversions_and_serde_hold(
            bytes_a in prop::collection::vec(any::<u8>(), 0..=32),
            bytes_b in prop::collection::vec(any::<u8>(), 0..=32),
            alg_idx in 0usize..2,
        ) {
            let alg = if alg_idx == 0 {
                DigestAlgorithm::Fnv1a128
            } else {
                DigestAlgorithm::Sha256
            };
            let d_a = ArtifactDigest::from_bytes_with_algorithm(alg, &bytes_a);
            let d_b = ArtifactDigest::from_bytes_with_algorithm(alg, &bytes_b);
            prop_assert!(d_a.is_ok());
            prop_assert!(d_b.is_ok());
            if let (Ok(da), Ok(db)) = (d_a, d_b) {
                prop_assert_eq!(da.partial_cmp(&db), Some(da.cmp(&db)));
                prop_assert_eq!(da.cmp(&db), da.as_str().cmp(db.as_str()));
                let disp = format!("{da}");
                prop_assert_eq!(disp.as_str(), da.as_str());
                prop_assert_eq!(disp.parse::<ArtifactDigest>(), Ok(da.clone()));
                prop_assert_eq!(ArtifactDigest::try_from(disp.clone()), Ok(da.clone()));
                prop_assert_eq!(ArtifactDigest::try_from(disp.as_str()), Ok(da.clone()));
                // Raw `:` inside a storage filename must be rejected fail-closed.
                prop_assert!(ArtifactDigest::from_storage_file_name(da.as_str()).is_err());
                prop_assert_eq!(da.as_inner().as_str(), da.as_str());
                let owned_inner = da.clone().into_inner();
                prop_assert_eq!(owned_inner.as_str(), da.as_str());
                #[cfg(feature = "serde")]
                {
                    if let Ok(wire) = serde_json::to_string(&da) {
                        prop_assert_eq!(serde_json::from_str::<ArtifactDigest>(&wire).ok(), Some(da));
                    }
                    prop_assert!(serde_json::from_str::<ArtifactDigest>(r#""bad""#).is_err());
                    prop_assert!(serde_json::from_str::<ArtifactDigest>("123").is_err());
                }
            }
            // Cover labeled sha256/fnv1a128 invalid length/hex and byte < '0' rejection paths.
            let bad_sha_len = format!("sha256:{}", "0".repeat(32));
            let bad_sha_hex = format!("sha256:{}", "/".repeat(64));
            let bad_fnv_len = format!("fnv1a128:{}", "0".repeat(64));
            let bad_fnv_hex = format!("fnv1a128:{}", "/".repeat(32));
            let bad_legacy_hex = "/".repeat(32);
            prop_assert!(ArtifactDigest::try_new(bad_sha_len).is_err());
            prop_assert!(ArtifactDigest::try_new(bad_sha_hex).is_err());
            prop_assert!(ArtifactDigest::try_new(bad_fnv_len).is_err());
            prop_assert!(ArtifactDigest::try_new(bad_fnv_hex).is_err());
            prop_assert!(ArtifactDigest::try_new(bad_legacy_hex).is_err());
        }

        #[test]
        fn domain_boundary_helpers_lifecycles_and_pending_guidance_bounds_hold(
            witness_raw in 1u64..=10_000,
            use_policy in any::<bool>(),
        ) {
            prop_assert_eq!(symbiote_kernel::SessionId::try_from_u64(0), None);
            prop_assert_eq!(symbiote_kernel::RevisionId::try_from_u64(0), None);
            prop_assert_eq!(
                symbiote_kernel::RevisionId::try_from_u64(9_223_372_036_854_775_807)
                    .and_then(symbiote_kernel::RevisionId::next),
                None
            );
            prop_assert_eq!(symbiote_kernel::JobId::try_from_u64(0), None);
            prop_assert_eq!(symbiote_kernel::ScopeInstanceId::try_from_u64(0), None);
            prop_assert_eq!(symbiote_kernel::CapabilityId::try_from_u16(0), None);
            prop_assert_eq!(symbiote_kernel::CapabilityId::saturating_from_u16(0).as_u16(), 1);
            prop_assert_eq!(RetryWitnessId::try_from_u64(0), None);
            prop_assert_eq!(RetryWitnessId::from_masked_u64(0).as_u64(), 1);

            for &phase in JobPhase::members() {
                prop_assert_eq!(phase.is_terminal(), !phase.is_open());
            }
            if let (Ok(in_doubt_ev), Ok(cancel_ev), Ok(ack_ev)) = (
                EventId::try_new(1, 2),
                EventId::try_new(1, 3),
                EventId::try_new(1, 4),
            ) {
                for lc in [
                    JobLifecycle::Created,
                    JobLifecycle::Submitted { cancel_request: None },
                    JobLifecycle::Running { cancel_request: None },
                    JobLifecycle::InDoubt { in_doubt_event: in_doubt_ev, cancel_request: None },
                    JobLifecycle::CancelObserved {
                        cancel_event: cancel_ev,
                        ack_event: ack_ev,
                        bounding_deadline: None,
                    },
                    JobLifecycle::Succeeded { cancel_request: None },
                    JobLifecycle::Failed { cancel_request: None },
                    JobLifecycle::Cancelled { cancel_request: None },
                    JobLifecycle::Retried,
                ] {
                    prop_assert_eq!(lc.is_admitted(), lc.phase().is_admitted());
                    prop_assert_eq!(lc.is_open(), lc.phase().is_open());
                    prop_assert_eq!(lc.is_terminal(), !lc.is_open());
                }
            }

            if let Some(wid) = RetryWitnessId::try_from_u64(witness_raw) {
                let ev = if use_policy {
                    RetrySafetyEvidence::explicit_policy(wid)
                } else {
                    RetrySafetyEvidence::typed_semantics(wid)
                };
                let expected = format!("{}:{}", ev.kind().as_str(), ev.witness_id());
                prop_assert_eq!(format!("{ev}"), expected);
            }
            let mut pending = PendingSteeringGuidance::default();
            prop_assert!(pending.is_empty());
            prop_assert_eq!(pending.len(), 0);
            prop_assert!(pending.can_push());
            if let Ok(guidance) = symbiote_kernel::SteeringGuidance::try_new("focus".to_owned()) {
                for _ in 0..symbiote_kernel::MAX_PENDING_STEERING_GUIDANCE {
                    prop_assert!(pending.try_push(guidance.clone()));
                }
                prop_assert!(!pending.can_push());
                prop_assert!(!pending.try_push(guidance));
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn job_lifecycle_serde_round_trips_across_all_nine_phases(
            phase_idx in 0usize..9,
            cancel_requested in any::<bool>(),
            deadline_ms in prop::option::of(0u64..=100_000),
        ) {
            if let (Ok(in_doubt_ev), Ok(cancel_ev), Ok(ack_ev)) = (
                EventId::try_new(1, 2),
                EventId::try_new(1, 3),
                EventId::try_new(1, 4),
            ) {
                let cancel_opt = cancel_requested.then_some(cancel_ev);
                let deadline = deadline_ms.map(EpochMillis::from_millis);
                let lifecycle = match JobPhase::members()[phase_idx] {
                    JobPhase::Created => JobLifecycle::Created,
                    JobPhase::Submitted => JobLifecycle::Submitted { cancel_request: cancel_opt },
                    JobPhase::Running => JobLifecycle::Running { cancel_request: cancel_opt },
                    JobPhase::InDoubt => JobLifecycle::InDoubt {
                        in_doubt_event: in_doubt_ev,
                        cancel_request: cancel_opt,
                    },
                    JobPhase::CancelObserved => JobLifecycle::CancelObserved {
                        cancel_event: cancel_ev,
                        ack_event: ack_ev,
                        bounding_deadline: deadline,
                    },
                    JobPhase::Succeeded => JobLifecycle::Succeeded { cancel_request: cancel_opt },
                    JobPhase::Failed => JobLifecycle::Failed { cancel_request: cancel_opt },
                    JobPhase::Cancelled => JobLifecycle::Cancelled { cancel_request: cancel_opt },
                    JobPhase::Retried => JobLifecycle::Retried,
                };
                if let Ok(wire) = serde_json::to_string(&lifecycle) {
                    prop_assert_eq!(
                        serde_json::from_str::<JobLifecycle>(&wire).ok(),
                        Some(lifecycle)
                    );
                }
                prop_assert!(serde_json::from_str::<JobLifecycle>("123").is_err());
            }
        }
    }
}
