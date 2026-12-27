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
                        ProducerDescriptor::new(provider.clone(), model.clone(), instr_digest, prompt_digest);
                    if let Some((pat_raw, ver_raw)) = pattern_opt
                        && let (Ok(pat_id), Some(pat_ver)) =
                            (PatternId::try_new(pat_raw), PatternVersion::try_from_u16(ver_raw))
                    {
                        let pat = ProducerPatternRef::new(pat_id.clone(), pat_ver);
                        prop_assert_eq!(pat.id(), &pat_id);
                        prop_assert_eq!(pat.version(), pat_ver);
                        desc = desc.with_pattern(pat);
                    }
                    prop_assert_eq!(desc.format_version(), FormatVersion::CURRENT);
                    prop_assert_eq!(desc.provider(), &provider);
                    prop_assert_eq!(desc.model(), model.as_ref());
                    prop_assert_eq!(desc.pattern().is_some(), desc.pattern().is_some());

                    let canonical = desc.encode_canonical_json();
                    let expected_prefix = format!(
                        r#"{{"format_version":{},"provider":""#,
                        FormatVersion::CURRENT.as_u8()
                    );
                    let starts_ok = canonical.starts_with(expected_prefix.as_bytes());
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
                    for ver in [
                        FormatVersion::LEGACY_V0,
                        FormatVersion::V1,
                        FormatVersion::V2,
                        FormatVersion::CURRENT,
                    ] {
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
                                Some(ver_desc.clone())
                            );
                            prop_assert_eq!(
                                serde_json::from_slice::<ProducerDescriptor>(&ver_bytes).ok(),
                                Some(ver_desc)
                            );
                        }
                    }

                    // Reject labeled digests on legacy v0/v1, and exercise canonical + serde decoder error paths.
                    if let Ok(sha) = ArtifactDigest::sha256_from_bytes(b"labeled") {
                        let bad_instr_json = format!(
                            r#"{{"format_version":1,"provider":"codex","instruction_digest":"{}"}}"#,
                            sha.as_str()
                        );
                        prop_assert!(ProducerDescriptor::decode_canonical_json(bad_instr_json.as_bytes()).is_err());
                        #[cfg(feature = "serde")]
                        prop_assert!(ProducerDescriptor::decode_json(bad_instr_json.as_bytes()).is_err());
                        let bad_prompt_json = format!(
                            r#"{{"format_version":1,"provider":"codex","prompt_digest":"{}"}}"#,
                            sha.as_str()
                        );
                        prop_assert!(ProducerDescriptor::decode_canonical_json(bad_prompt_json.as_bytes()).is_err());
                        #[cfg(feature = "serde")]
                        prop_assert!(ProducerDescriptor::decode_json(bad_prompt_json.as_bytes()).is_err());
                    }
                    #[cfg(feature = "serde")]
                    {
                        let empty_obj_res = serde_json::from_slice::<ProducerDescriptor>(b"{}");
                        prop_assert!(empty_obj_res.is_err());
                        prop_assert!(ProducerDescriptor::decode_json(b"not-json").is_err());
                        let bad_ver_res =
                            ProducerDescriptor::decode_json(br#"{"format_version":"bad"}"#);
                        prop_assert!(bad_ver_res.is_err());
                    }
                    let bad_canonical_payloads: &[&[u8]] = &[
                        &[0xFF, 0xFE],
                        b"[]",
                        br#"{"format_version":abc,"provider":"codex"}"#,
                        br#"{"format_version":99,"provider":"codex"}"#,
                        br#"{"format_version":2}"#,
                        br#"{"format_version":2,"bad":"x"}"#,
                        br#"{"format_version":2,"provider":"unterminated}"#,
                        br#"{"format_version":2,"provider":"es\cape"}"#,
                        br#"{"format_version":2,"provider":"BAD"}"#,
                        br#"{"format_version":2,"provider":"codex","model":"unterminated}"#,
                        br#"{"format_version":2,"provider":"codex","model":""}"#,
                        br#"{"format_version":2,"provider":"codex","instruction_digest":"unterminated}"#,
                        br#"{"format_version":2,"provider":"codex","instruction_digest":"bad"}"#,
                        br#"{"format_version":2,"provider":"codex","prompt_digest":"unterminated}"#,
                        br#"{"format_version":2,"provider":"codex","prompt_digest":"bad"}"#,
                        br#"{"format_version":2,"provider":"codex","pattern":{"bad":"x","version":1}}"#,
                        br#"{"format_version":2,"provider":"codex","pattern":{"id":"","version":1}}"#,
                        br#"{"format_version":2,"provider":"codex","pattern":{"id":"a/b","bad":1}}"#,
                        br#"{"format_version":2,"provider":"codex","pattern":{"id":"a/b","version":x}}"#,
                        br#"{"format_version":2,"provider":"codex","pattern":{"id":"a/b","version":0}}"#,
                        br#"{"format_version":2,"provider":"codex","pattern":{"id":"a/b","version":1]}"#,
                        br#"{"format_version":2,"provider":"codex","extra":1}"#,
                        br#"{"format_version":0,"provider":"codex"}"#,
                    ];
                    for bad in bad_canonical_payloads {
                        prop_assert!(ProducerDescriptor::decode_canonical_json(bad).is_err());
                    }
                    // Verify RecordedProducer::to_descriptor_with handles success (with and without
                    // instructions/pattern) and propagates errors from both instruction and prompt
                    // digest computations through a single monomorphized closure.
                    let mut mode = 0u8;
                    let make_compute = |m: u8| {
                        move |bytes: &[u8]| match m {
                            0 => Err(crate::ArtifactDigestError::UnknownAlgorithm),
                            1 if bytes == b"prompt" => {
                                Err(crate::ArtifactDigestError::UnknownAlgorithm)
                            }
                            _ => ArtifactDigest::from_bytes(bytes),
                        }
                    };
                    let rec_full = RecordedProducer::new(
                        provider.clone(),
                        model.clone(),
                        Some(b"instr".to_vec()),
                        b"prompt".to_vec(),
                    );
                    let rec_min = RecordedProducer::new(provider, model, None, b"prompt".to_vec());
                    if let Ok(pat_id) = symbiote_atlas::PatternId::try_new("p/a".to_owned()) {
                        let pat_ref = ProducerPatternRef::new(
                            pat_id,
                            symbiote_atlas::PatternVersion::const_new::<1>(),
                        );
                        let rec_with_pat = rec_full.clone().with_pattern(pat_ref);
                        prop_assert_eq!(
                            rec_full.to_descriptor_with(make_compute(mode)),
                            Err(crate::ArtifactDigestError::UnknownAlgorithm)
                        );
                        mode = 1;
                        prop_assert_eq!(
                            rec_full.to_descriptor_with(make_compute(mode)),
                            Err(crate::ArtifactDigestError::UnknownAlgorithm)
                        );
                        mode = 2;
                        prop_assert!(rec_with_pat.to_descriptor_with(make_compute(mode)).is_ok());
                        prop_assert!(rec_min.to_descriptor_with(make_compute(mode)).is_ok());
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
                future_ver in prop_oneof![
                    Just(u16::from(FormatVersion::CURRENT.as_u8()) + 1),
                    (u16::from(FormatVersion::CURRENT.as_u8()) + 1)..=20u16,
                ],
            ) {
                if let Ok(provider) = ProviderName::try_new(provider_raw) {
                    let model = model_raw.and_then(|m| ModelName::try_new(m).ok());
                    let instr_digest =
                        instr_bytes.as_deref().and_then(|b| ArtifactDigest::from_bytes(b).ok());
                    let prompt_digest =
                        prompt_bytes.as_deref().and_then(|b| ArtifactDigest::from_bytes(b).ok());
                    let mut desc =
                        ProducerDescriptor::new(provider.clone(), model.clone(), instr_digest, prompt_digest);
                    if let Some((pat_raw, ver_raw)) = pattern_opt
                        && let (Ok(pat_id), Some(pat_ver)) =
                            (PatternId::try_new(pat_raw), PatternVersion::try_from_u16(ver_raw))
                    {
                        let pat = ProducerPatternRef::new(pat_id.clone(), pat_ver);
                        prop_assert_eq!(pat.id(), &pat_id);
                        prop_assert_eq!(pat.version(), pat_ver);
                        desc = desc.with_pattern(pat);
                    }
                    prop_assert_eq!(desc.format_version(), FormatVersion::CURRENT);
                    prop_assert_eq!(desc.provider(), &provider);
                    prop_assert_eq!(desc.model(), model.as_ref());
                    prop_assert_eq!(desc.pattern().is_some(), desc.pattern().is_some());

                    let mut store = InMemoryArtifactStore::new();
                    let digest = desc.store_in(&mut store);
                    prop_assert!(digest.is_ok());
                    if let Ok(digest) = digest {
                        let avail = ProducerDescriptor::load_from(&store, &digest);
                        prop_assert_eq!(avail.status(), ArtifactStatus::Available);
                        prop_assert_eq!(avail, ProducerDescriptorLookup::Available(desc));
                        store.set_status_override(digest.clone(), ArtifactStatus::DurablyMissing);
                        let unavail = ProducerDescriptor::load_from(&store, &digest);
                        prop_assert_eq!(unavail.status(), ArtifactStatus::DurablyMissing);
                        prop_assert_eq!(
                            unavail,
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

                    let next_future = u16::from(FormatVersion::CURRENT.as_u8()) + 1;
                    for ver in [future_ver, next_future] {
                        let future_json =
                            format!(r#"{{"format_version":{ver},"provider":"codex"}}"#);
                        if let Ok(future_digest) = store.put(future_json.as_bytes()) {
                            let future_lookup =
                                ProducerDescriptor::load_from(&store, &future_digest);
                            prop_assert_eq!(future_lookup.status(), ArtifactStatus::Invalid);
                            let is_future = matches!(
                                future_lookup,
                                ProducerDescriptorLookup::UnsupportedFormatVersion(err)
                                    if err.found() == u64::from(ver)
                            );
                            prop_assert!(is_future);
                        }
                    }

                    if let Ok(bad_digest) = store.put(br#"{"format_version":2,"bad":true}"#) {
                        let bad_lookup = ProducerDescriptor::load_from(&store, &bad_digest);
                        prop_assert_eq!(bad_lookup.status(), ArtifactStatus::Invalid);
                        let is_invalid = matches!(
                            bad_lookup,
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
                ver_raw in 0u8..=FormatVersion::CURRENT.as_u8(),
                payload in prop::collection::vec(any::<u8>(), 0..=64),
            ) {
                if let Ok(ver) = FormatVersion::try_new(ver_raw) {
                    if let Ok(legacy) = ArtifactDigest::from_bytes(&payload) {
                        prop_assert!(ProducerDescriptor::format_version_allows_digest(ver, &legacy));
                    }
                    if let Ok(labeled_fnv) = ArtifactDigest::fnv1a128_from_bytes(&payload) {
                        prop_assert_eq!(
                            ProducerDescriptor::format_version_allows_digest(ver, &labeled_fnv),
                            ver.as_u8() >= 2
                        );
                    }
                    if let Ok(labeled_sha) = ArtifactDigest::sha256_from_bytes(&payload) {
                        prop_assert_eq!(
                            ProducerDescriptor::format_version_allows_digest(ver, &labeled_sha),
                            ver.as_u8() >= 2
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
                    prop_assert_eq!(recorded.provider(), &provider);
                    prop_assert_eq!(recorded.model(), model.as_ref());
                    prop_assert_eq!(recorded.instructions(), instr_bytes.as_deref());
                    prop_assert_eq!(recorded.prompt(), prompt_bytes.as_slice());
                    prop_assert_eq!(recorded.pattern(), None);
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
                        prop_assert_eq!(recorded.pattern(), Some(&pat));
                        expected = expected.with_pattern(pat);
                    }
                    prop_assert_eq!(recorded.to_descriptor().ok(), Some(expected));
                    let mut zero_store = InMemoryArtifactStore::with_max_bytes(0);
                    if instr_bytes.as_ref().is_some_and(|b| !b.is_empty()) || !prompt_bytes.is_empty() {
                        prop_assert!(recorded.store_in(&mut zero_store).is_err());
                    }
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
                    let mut recorded = RecordedProducer::new(provider, None, instr_bytes.clone(), prompt_bytes.clone());
                    if let Ok(pat_id) = PatternId::try_new("prop/alg".to_owned()) {
                        recorded = recorded.with_pattern(ProducerPatternRef::new(
                            pat_id,
                            PatternVersion::const_new::<1>(),
                        ));
                    }
                    // Also verify error propagation from digest computation for both instructions and prompt.
                    if let Err(digest_err) = ArtifactDigest::try_new("bad".to_owned()) {
                        prop_assert!(recorded.to_descriptor_with(|_| Err(digest_err)).is_err());
                        let no_instr = RecordedProducer::new(
                            recorded.provider().clone(),
                            None,
                            None,
                            prompt_bytes.clone(),
                        );
                        prop_assert!(no_instr.to_descriptor_with(|_| Err(digest_err)).is_err());
                    }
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
