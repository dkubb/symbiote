use proptest::prelude::*;
use symbiote_atlas::{ModelName, PatternId, PatternVersion};
use symbiote_kernel::ArtifactDigest;

use super::{
    ProducerDescriptor, ProducerDescriptorLookup, ProducerPatternRef, ProviderName,
    RecordedProducer,
};
use crate::artifact_store::{ArtifactLookup, ArtifactStore, InMemoryArtifactStore};
use crate::domain::FormatVersion;

mod provider_name {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_trimmed_length_and_lowercase_alphabet(raw in "[ a-zA-Z0-9_/-]{0,72}") {
            let trimmed = raw.trim_ascii();
            let expected_ok = !trimmed.is_empty()
                && trimmed.len() <= 64
                && trimmed.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_'
                });
            let parsed = ProviderName::try_new(raw.clone());
            prop_assert_eq!(parsed.is_ok(), expected_ok);
            if let Ok(name) = parsed {
                prop_assert_eq!(name.as_str(), trimmed);
                prop_assert_eq!(name.first_byte(), trimmed.as_bytes()[0]);
            }
        }
    }
}

mod producer_descriptor {
    use super::*;

    mod encode_canonical_json {
        use super::*;

        proptest! {
            #[test]
            fn encodes_any_valid_descriptor_canonically_and_matches_serde(
                provider_raw in "[a-z0-9_-]{1,32}",
                model_raw in prop::option::of("[A-Za-z0-9._:/-]{1,48}"),
                instr_bytes in prop::option::of(prop::collection::vec(any::<u8>(), 0..=128)),
                prompt_bytes in prop::option::of(prop::collection::vec(any::<u8>(), 0..=128)),
                pattern_opt in prop::option::of(("[a-z0-9_/-]{1,32}", 1u16..=65535u16)),
            ) {
                if let Ok(provider) = ProviderName::try_new(provider_raw) {
                    let model = model_raw.and_then(|m| ModelName::try_new(m).ok());
                    let instr_digest =
                        instr_bytes.as_deref().and_then(|b| ArtifactDigest::from_bytes(b).ok());
                    let prompt_digest =
                        prompt_bytes.as_deref().and_then(|b| ArtifactDigest::from_bytes(b).ok());
                    let mut desc =
                        ProducerDescriptor::new(provider, model, instr_digest, prompt_digest);
                    if let Some((pat_raw, ver_raw)) = pattern_opt
                        && let (Ok(pat_id), Some(pat_ver)) =
                            (PatternId::try_new(pat_raw), PatternVersion::try_from_u16(ver_raw))
                    {
                        desc = desc.with_pattern(ProducerPatternRef::new(pat_id, pat_ver));
                    }

                    let canonical = desc.encode_canonical_json();
                    let starts_ok = canonical.starts_with(br#"{"format_version":2,"provider":""#);
                    let ends_ok = canonical.ends_with(b"}");
                    prop_assert!(starts_ok);
                    prop_assert!(ends_ok);
                    prop_assert_eq!(
                        ArtifactDigest::from_bytes(&canonical).ok(),
                        desc.content_digest().ok()
                    );
                    prop_assert_eq!(
                        ProducerDescriptor::decode_canonical_json(&canonical).ok(),
                        Some(desc.clone())
                    );
                    for ver in [FormatVersion::LEGACY_V0, FormatVersion::V1, FormatVersion::CURRENT] {
                        let ver_desc = desc.clone().with_format_version(ver);
                        let ver_bytes = ver_desc.encode_canonical_json();
                        prop_assert_eq!(ver_bytes.clone(), desc.encode_canonical_json_for_version(ver));
                        prop_assert_eq!(
                            ProducerDescriptor::decode_canonical_json(&ver_bytes).ok(),
                            Some(ver_desc.clone())
                        );
                        #[cfg(feature = "serde")]
                        {
                            prop_assert_eq!(
                                serde_json::to_vec(&ver_desc).ok(),
                                Some(ver_bytes.clone())
                            );
                            prop_assert_eq!(
                                ProducerDescriptor::decode_json(&ver_bytes).ok(),
                                Some(ver_desc)
                            );
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    mod load_from {
        use super::*;
        use crate::{ArtifactStatus, ArtifactStoreError};

        struct CorruptStore {
            digest: ArtifactDigest,
            corrupted: Vec<u8>,
        }

        impl ArtifactStore for CorruptStore {
            fn put(&mut self, _bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
                Ok(self.digest.clone())
            }

            fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
                if digest == &self.digest {
                    ArtifactLookup::Available(self.corrupted.clone())
                } else {
                    ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
                }
            }
        }

        proptest! {
            #[test]
            fn resolves_stored_descriptors_and_classifies_unavailable_corrupted_future_and_invalid(
                provider_raw in "[a-z0-9_-]{1,24}",
                model_raw in prop::option::of("[A-Za-z0-9._:/-]{1,32}"),
                instr_bytes in prop::option::of(prop::collection::vec(any::<u8>(), 0..=64)),
                prompt_bytes in prop::option::of(prop::collection::vec(any::<u8>(), 0..=64)),
                pattern_opt in prop::option::of(("[a-z0-9_/-]{1,24}", 1u16..=65535u16)),
                future_ver in 3u16..=20u16,
            ) {
                if let Ok(provider) = ProviderName::try_new(provider_raw) {
                    let model = model_raw.and_then(|m| ModelName::try_new(m).ok());
                    let instr_digest =
                        instr_bytes.as_deref().and_then(|b| ArtifactDigest::from_bytes(b).ok());
                    let prompt_digest =
                        prompt_bytes.as_deref().and_then(|b| ArtifactDigest::from_bytes(b).ok());
                    let mut desc =
                        ProducerDescriptor::new(provider, model, instr_digest, prompt_digest);
                    if let Some((pat_raw, ver_raw)) = pattern_opt
                        && let (Ok(pat_id), Some(pat_ver)) =
                            (PatternId::try_new(pat_raw), PatternVersion::try_from_u16(ver_raw))
                    {
                        desc = desc.with_pattern(ProducerPatternRef::new(pat_id, pat_ver));
                    }

                    let mut store = InMemoryArtifactStore::new();
                    let digest = desc.store_in(&mut store);
                    prop_assert!(digest.is_ok());
                    if let Ok(digest) = digest {
                        prop_assert_eq!(
                            ProducerDescriptor::load_from(&store, &digest),
                            ProducerDescriptorLookup::Available(desc)
                        );
                        store.set_status_override(digest.clone(), ArtifactStatus::DurablyMissing);
                        prop_assert_eq!(
                            ProducerDescriptor::load_from(&store, &digest),
                            ProducerDescriptorLookup::Unavailable(ArtifactStatus::DurablyMissing)
                        );
                        store.clear_status_override(&digest);

                        let corrupt = CorruptStore {
                            digest: digest.clone(),
                            corrupted: b"not-matching-digest".to_vec(),
                        };
                        prop_assert_eq!(
                            ProducerDescriptor::load_from(&corrupt, &digest),
                            ProducerDescriptorLookup::Unavailable(ArtifactStatus::Invalid)
                        );
                    }

                    let future_json =
                        format!(r#"{{"format_version":{future_ver},"provider":"codex"}}"#);
                    if let Ok(future_digest) = store.put(future_json.as_bytes()) {
                        let is_future = matches!(
                            ProducerDescriptor::load_from(&store, &future_digest),
                            ProducerDescriptorLookup::UnsupportedFormatVersion(err)
                                if err.found() == u64::from(future_ver)
                        );
                        prop_assert!(is_future);
                    }

                    if let Ok(bad_digest) = store.put(br#"{"format_version":2,"bad":true}"#) {
                        let is_invalid = matches!(
                            ProducerDescriptor::load_from(&store, &bad_digest),
                            ProducerDescriptorLookup::InvalidPayload(_)
                        );
                        prop_assert!(is_invalid);
                    }
                }
            }
        }
    }

    mod format_version_allows_digest {
        use super::*;

        proptest! {
            #[test]
            fn matches_version_discrimination_for_all_digest_forms(
                ver_raw in 0u8..=2u8,
                payload in prop::collection::vec(any::<u8>(), 0..=64),
            ) {
                if let Ok(ver) = FormatVersion::try_new(ver_raw) {
                    if let Ok(legacy) = ArtifactDigest::from_bytes(&payload) {
                        prop_assert!(ProducerDescriptor::format_version_allows_digest(ver, &legacy));
                    }
                    if let Ok(labeled_fnv) = ArtifactDigest::fnv1a128_from_bytes(&payload) {
                        prop_assert_eq!(
                            ProducerDescriptor::format_version_allows_digest(ver, &labeled_fnv),
                            ver == FormatVersion::CURRENT
                        );
                    }
                    if let Ok(labeled_sha) = ArtifactDigest::sha256_from_bytes(&payload) {
                        prop_assert_eq!(
                            ProducerDescriptor::format_version_allows_digest(ver, &labeled_sha),
                            ver == FormatVersion::CURRENT
                        );
                    }
                }
            }
        }
    }

    mod content_digest_with_algorithm {
        use symbiote_kernel::DigestAlgorithm;

        use super::*;

        proptest! {
            #[test]
            fn matches_direct_algorithm_hash_of_canonical_json(
                provider_raw in "[a-z0-9_-]{1,24}",
                prompt_bytes in prop::collection::vec(any::<u8>(), 0..=64),
            ) {
                if let (Ok(provider), Ok(prompt_digest)) = (
                    ProviderName::try_new(provider_raw),
                    ArtifactDigest::sha256_from_bytes(&prompt_bytes),
                ) {
                    let desc = ProducerDescriptor::new(provider, None, None, Some(prompt_digest));
                    let canonical = desc.encode_canonical_json();
                    for alg in [DigestAlgorithm::Fnv1a128, DigestAlgorithm::Sha256] {
                        prop_assert_eq!(
                            desc.content_digest_with_algorithm(alg).ok(),
                            ArtifactDigest::from_bytes_with_algorithm(alg, &canonical).ok()
                        );
                    }
                }
            }
        }
    }

    mod content_digest_sha256 {
        use super::*;

        proptest! {
            #[test]
            fn verifies_canonical_json_bytes_under_sha256(
                provider_raw in "[a-z0-9_-]{1,24}",
                prompt_bytes in prop::collection::vec(any::<u8>(), 0..=64),
            ) {
                if let (Ok(provider), Ok(prompt_digest)) = (
                    ProviderName::try_new(provider_raw),
                    ArtifactDigest::sha256_from_bytes(&prompt_bytes),
                ) {
                    let desc = ProducerDescriptor::new(provider, None, None, Some(prompt_digest));
                    let digest = desc.content_digest_sha256();
                    prop_assert!(digest.is_ok());
                    if let Ok(d) = digest {
                        prop_assert!(d.is_cryptographic());
                        prop_assert!(d.verify_bytes(&desc.encode_canonical_json()));
                    }
                }
            }
        }
    }
}

mod recorded_producer {
    use super::*;

    mod to_descriptor {
        use super::*;

        proptest! {
            #[test]
            fn derives_exact_digests_matching_input_bytes(
                provider_raw in "[a-z0-9_-]{1,24}",
                model_raw in prop::option::of("[A-Za-z0-9._:/-]{1,32}"),
                instr_bytes in prop::option::of(prop::collection::vec(any::<u8>(), 0..=64)),
                prompt_bytes in prop::collection::vec(any::<u8>(), 0..=64),
                pattern_opt in prop::option::of(("[a-z0-9_/-]{1,24}", 1u16..=65535u16)),
            ) {
                if let Ok(provider) = ProviderName::try_new(provider_raw) {
                    let model = model_raw.and_then(|m| ModelName::try_new(m).ok());
                    let mut recorded = RecordedProducer::new(
                        provider.clone(),
                        model.clone(),
                        instr_bytes.clone(),
                        prompt_bytes.clone(),
                    );
                    let mut expected = ProducerDescriptor::new(
                        provider,
                        model,
                        instr_bytes.as_deref().and_then(|b| ArtifactDigest::from_bytes(b).ok()),
                        ArtifactDigest::from_bytes(&prompt_bytes).ok(),
                    );
                    if let Some((pat_raw, ver_raw)) = pattern_opt
                        && let (Ok(pat_id), Some(pat_ver)) =
                            (PatternId::try_new(pat_raw), PatternVersion::try_from_u16(ver_raw))
                    {
                        let pat = ProducerPatternRef::new(pat_id, pat_ver);
                        recorded = recorded.with_pattern(pat.clone());
                        expected = expected.with_pattern(pat);
                    }
                    prop_assert_eq!(recorded.to_descriptor().ok(), Some(expected));
                }
            }
        }
    }

    mod store_in {
        use super::*;

        proptest! {
            #[test]
            fn persists_all_present_artifacts_and_descriptor_canonically(
                provider_raw in "[a-z0-9_-]{1,24}",
                model_raw in prop::option::of("[A-Za-z0-9._:/-]{1,32}"),
                instr_bytes in prop::option::of(prop::collection::vec(any::<u8>(), 0..=64)),
                prompt_bytes in prop::collection::vec(any::<u8>(), 0..=64),
                pattern_opt in prop::option::of(("[a-z0-9_/-]{1,24}", 1u16..=65535u16)),
            ) {
                if let Ok(provider) = ProviderName::try_new(provider_raw) {
                    let model = model_raw.and_then(|m| ModelName::try_new(m).ok());
                    let mut recorded = RecordedProducer::new(
                        provider,
                        model,
                        instr_bytes.clone(),
                        prompt_bytes.clone(),
                    );
                    if let Some((pat_raw, ver_raw)) = pattern_opt
                        && let (Ok(pat_id), Some(pat_ver)) =
                            (PatternId::try_new(pat_raw), PatternVersion::try_from_u16(ver_raw))
                    {
                        recorded = recorded.with_pattern(ProducerPatternRef::new(pat_id, pat_ver));
                    }

                    let mut store = InMemoryArtifactStore::new();
                    let stored = recorded.store_in(&mut store);
                    prop_assert!(stored.is_ok());
                    if let (Ok(digest), Ok(expected_desc)) = (stored, recorded.to_descriptor()) {
                        prop_assert_eq!(Some(digest.clone()), expected_desc.content_digest().ok());
                        if let (Some(bytes), Some(instr_d)) =
                            (instr_bytes, expected_desc.instruction_digest())
                        {
                            prop_assert_eq!(store.get(instr_d), ArtifactLookup::Available(bytes));
                        }
                        if let Some(prompt_d) = expected_desc.prompt_digest() {
                            prop_assert_eq!(
                                store.get(prompt_d),
                                ArtifactLookup::Available(prompt_bytes)
                            );
                        }
                        prop_assert_eq!(
                            ProducerDescriptor::load_canonical_from(&store, &digest),
                            ProducerDescriptorLookup::Available(expected_desc.clone())
                        );
                        #[cfg(feature = "serde")]
                        prop_assert_eq!(
                            ProducerDescriptor::load_from(&store, &digest),
                            ProducerDescriptorLookup::Available(expected_desc)
                        );
                    }
                }
            }
        }
    }

    mod to_descriptor_with_algorithm {
        use symbiote_kernel::DigestAlgorithm;

        use super::*;

        proptest! {
            #[test]
            fn derives_exact_labeled_digests_for_both_algorithms(
                provider_raw in "[a-z0-9_-]{1,24}",
                instr_bytes in prop::option::of(prop::collection::vec(any::<u8>(), 0..=64)),
                prompt_bytes in prop::collection::vec(any::<u8>(), 0..=64),
            ) {
                if let Ok(provider) = ProviderName::try_new(provider_raw) {
                    let recorded = RecordedProducer::new(provider, None, instr_bytes.clone(), prompt_bytes.clone());
                    for alg in [DigestAlgorithm::Fnv1a128, DigestAlgorithm::Sha256] {
                        let desc = recorded.to_descriptor_with_algorithm(alg);
                        prop_assert!(desc.is_ok());
                        if let Ok(d) = desc {
                            prop_assert_eq!(
                                d.prompt_digest().map(ArtifactDigest::algorithm),
                                Some(alg)
                            );
                            prop_assert!(d.prompt_digest().is_some_and(|pd| pd.verify_bytes(&prompt_bytes)));
                            if let Some(instr) = &instr_bytes {
                                let instr_ok = d.instruction_digest().is_some_and(|id| {
                                    id.algorithm() == alg && id.verify_bytes(instr)
                                });
                                prop_assert!(instr_ok);
                            }
                        }
                    }
                }
            }
        }
    }

    mod to_sha256_descriptor {
        use super::*;

        proptest! {
            #[test]
            fn derives_cryptographic_sha256_descriptor_that_round_trips_canonically(
                provider_raw in "[a-z0-9_-]{1,24}",
                prompt_bytes in prop::collection::vec(any::<u8>(), 0..=64),
            ) {
                if let Ok(provider) = ProviderName::try_new(provider_raw) {
                    let recorded = RecordedProducer::new(provider, None, None, prompt_bytes.clone());
                    let desc = recorded.to_sha256_descriptor();
                    prop_assert!(desc.is_ok());
                    if let Ok(d) = desc {
                        prop_assert!(d.prompt_digest().is_some_and(ArtifactDigest::is_cryptographic));
                        prop_assert!(d.prompt_digest().is_some_and(|pd| pd.verify_bytes(&prompt_bytes)));
                        let canonical = d.encode_canonical_json();
                        prop_assert_eq!(ProducerDescriptor::decode_canonical_json(&canonical).ok(), Some(d));
                    }
                }
            }
        }
    }
}
