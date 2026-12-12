//! Verus-verified `verin` domain types for `symbiote-runtime`.

/// Content-addressed 128-bit lowercase hexadecimal digest for an artifact payload.
///
/// Valid values contain exactly 32 lowercase ASCII hexadecimal bytes (`0-9`, `a-f`).
#[verin::domain(bytes(32), each_char(ascii_hexdigit_lower))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtifactDigest(String);

/// Closed five-state availability taxonomy for an artifact lookup.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArtifactStatus {
    /// Artifact bytes are present and valid.
    #[verin(wire = "available")]
    Available,
    /// Artifact cannot be fetched right now; a later lookup may succeed.
    #[verin(wire = "transiently_unavailable")]
    TransientlyUnavailable,
    /// Artifact is permanently absent from storage.
    #[verin(wire = "durably_missing")]
    DurablyMissing,
    /// Stored artifact failed integrity or format validation.
    #[verin(wire = "invalid")]
    Invalid,
    /// Artifact was intentionally removed by redaction policy.
    #[verin(wire = "redacted")]
    Redacted,
}

/// Closed six-state classification of a single `Coordinator::tick` outcome.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TickKind {
    /// One `Fact` was admitted to the `EventLog` and persisted.
    #[verin(wire = "progressed")]
    Progressed,
    /// A worker report failed admission and its `EventId` was persisted as rejected.
    #[verin(wire = "report_refused")]
    ReportRefused,
    /// Root `WorkflowNet` returned exit output and every `ScopeInstance` drained.
    #[verin(wire = "completed")]
    Completed,
    /// Admitted `Job`s or exhausted capacity prevent submitting additional `Job`s.
    #[verin(wire = "blocked")]
    Blocked,
    /// Unmatched guarded `Token`s exist with zero ready work or open `Job`s.
    #[verin(wire = "stuck")]
    Stuck,
    /// Quiescent `Session` awaiting work or `StartSession`.
    #[verin(wire = "idle")]
    Idle,
}

/// Closed two-state ownership classification reported by [`crate::WorkerPort`].
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkerJobOwnership {
    /// Worker holds neither in-flight execution state nor an unacknowledged report for the `Job`.
    #[verin(wire = "unknown")]
    Unknown,
    /// Worker currently holds in-flight execution state or an unacknowledged report for the `Job`.
    #[verin(wire = "owned")]
    Owned,
}

/// Compute the 32-character lowercase hexadecimal FNV-1a 128-bit digest for `bytes`.
#[must_use]
pub fn fnv1a_128_hex(bytes: &[u8]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    const HEX_DIGITS: [u8; 16] = *b"0123456789abcdef";

    let mut hash = OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u128::from(byte);
        hash = hash.wrapping_mul(PRIME);
    }

    let mut hex = String::with_capacity(32);
    for byte in hash.to_be_bytes() {
        hex.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
        hex.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
    }
    hex
}

impl ArtifactDigest {
    /// Compute the deterministic 128-bit content-addressed [`ArtifactDigest`] of `bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`ArtifactDigestError`] if the computed hexadecimal string
    /// violates digest domain invariants.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, ArtifactDigestError> {
        Self::try_new(fnv1a_128_hex(bytes))
    }
}

verin::verus! {
    impl ArtifactDigest {
        /// Return the leading ASCII hexadecimal byte of this validated [`ArtifactDigest`].
        ///
        /// Verus proves panic-free indexing and lowercase hexadecimal membership
        /// with zero preconditions.
        #[inline]
        #[must_use]
        pub fn first_hex_byte(&self) -> (out: u8)
            ensures
                out == self@[0],
                self@.len() == 32,
                self@ == vstd::utf8::encode_utf8(self.spec_chars()),
                forall|i: vstd::prelude::int| 0 <= i < self@.len() ==> (
                    (b'0' <= #[trigger] self@[i] && self@[i] <= b'9')
                        || (b'a' <= self@[i] && self@[i] <= b'f')
                ),
                (b'0' <= out && out <= b'9') || (b'a' <= out && out <= b'f'),
        {
            self.as_str().as_bytes()[0]
        }
    }

    impl ArtifactStatus {
        /// Return `true` when the artifact payload is [`ArtifactStatus::Available`].
        #[inline]
        #[must_use]
        pub const fn is_available(self) -> (out: bool)
            ensures
                out <==> matches!(self, ArtifactStatus::Available),
        {
            matches!(self, Self::Available)
        }

        /// Return `true` when the lookup failure is transient and safe to retry.
        #[inline]
        #[must_use]
        pub const fn is_retryable(self) -> (out: bool)
            ensures
                out <==> matches!(self, ArtifactStatus::TransientlyUnavailable),
        {
            matches!(self, Self::TransientlyUnavailable)
        }
    }

    impl TickKind {
        /// Return `true` when the tick recorded either an accepted `Fact` or a refused report.
        #[inline]
        #[must_use]
        pub const fn made_progress(self) -> (out: bool)
            ensures
                out <==> matches!(self, TickKind::Progressed | TickKind::ReportRefused),
        {
            matches!(self, Self::Progressed | Self::ReportRefused)
        }

        /// Return `true` when the `Session` reached a terminal tick classification (`Completed` or `Stuck`).
        #[inline]
        #[must_use]
        pub const fn is_terminal(self) -> (out: bool)
            ensures
                out <==> matches!(self, TickKind::Completed | TickKind::Stuck),
        {
            matches!(self, Self::Completed | Self::Stuck)
        }
    }

    impl WorkerJobOwnership {
        /// Return `true` when the worker actively owns in-flight state or an unacknowledged report for the `Job`.
        #[inline]
        #[must_use]
        pub const fn is_owned(self) -> (out: bool)
            ensures
                out <==> matches!(self, WorkerJobOwnership::Owned),
        {
            matches!(self, Self::Owned)
        }
    }
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use verin::{ClosedSet, DomainType};

    use super::{ArtifactDigest, ArtifactStatus, TickKind, WorkerJobOwnership, fnv1a_128_hex};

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
                assert_eq!(
                    ArtifactStatus::verus_parse_bytes(status.as_str().as_bytes()),
                    Some(status)
                );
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
        }
    }

    mod tick_kind {
        use super::*;

        #[test]
        fn enforces_six_state_closed_set_wire_round_trip() {
            assert_eq!(
                TickKind::members(),
                &[
                    TickKind::Progressed,
                    TickKind::ReportRefused,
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
            assert_eq!(TickKind::verus_from_index(6), None);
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
                    assert_eq!(
                        serde_json::from_str::<WorkerJobOwnership>(&json).ok(),
                        Some(ownership)
                    );
                }
            }
            assert!(serde_json::from_str::<WorkerJobOwnership>("\"other\"").is_err());
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use verin::ClosedSet;

    use super::{ArtifactDigest, ArtifactStatus, TickKind, WorkerJobOwnership, fnv1a_128_hex};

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
            fn index_and_wire_representation_round_trip(idx in 0usize..6) {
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
                fn matches_progressed_or_report_refused(idx in 0usize..6) {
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
                fn matches_completed_or_stuck(idx in 0usize..6) {
                    let kind = TickKind::members()[idx];
                    prop_assert_eq!(
                        kind.is_terminal(),
                        matches!(kind, TickKind::Completed | TickKind::Stuck)
                    );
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
}
