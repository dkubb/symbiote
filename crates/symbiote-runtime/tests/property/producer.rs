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
                        && let (Ok(pat_id), Ok(pat_ver)) =
                            (PatternId::try_new(pat_raw), PatternVersion::try_new(ver_raw))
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
                        && let (Ok(pat_id), Ok(pat_ver)) =
                            (PatternId::try_new(pat_raw), PatternVersion::try_new(ver_raw))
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
                prompt_bytes in prop::option::of(prop::collection::vec(any::<u8>(), 0..=64)),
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
                        prompt_bytes.as_deref().and_then(|b| ArtifactDigest::from_bytes(b).ok()),
                    );
                    if let Some((pat_raw, ver_raw)) = pattern_opt
                        && let (Ok(pat_id), Ok(pat_ver)) =
                            (PatternId::try_new(pat_raw), PatternVersion::try_new(ver_raw))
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
                prompt_bytes in prop::option::of(prop::collection::vec(any::<u8>(), 0..=64)),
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
                        && let (Ok(pat_id), Ok(pat_ver)) =
                            (PatternId::try_new(pat_raw), PatternVersion::try_new(ver_raw))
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
                        if let (Some(bytes), Some(prompt_d)) =
                            (prompt_bytes, expected_desc.prompt_digest())
                        {
                            prop_assert_eq!(store.get(prompt_d), ArtifactLookup::Available(bytes));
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
}
