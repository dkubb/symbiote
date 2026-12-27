use core::str::FromStr;

use symbiote_atlas::{ModelName, PatternId, PatternVersion};
use symbiote_kernel::ArtifactDigest;
use verin::DomainType;

use super::{
    ProducerDescriptor, ProducerDescriptorDecodeError, ProducerDescriptorLookup,
    ProducerPatternRef, ProducerProvenance, ProviderName, RecordedProducer,
};
use crate::artifact_store::{
    ArtifactLookup, ArtifactStore, ArtifactStoreError, InMemoryArtifactStore,
};
use crate::domain::{ArtifactStatus, FormatVersion, PersistedArtifactKind};

const FLAG_MODEL: u8 = 1 << 0;
const FLAG_INSTRUCTIONS: u8 = 1 << 1;
const FLAG_PROMPT: u8 = 1 << 2;
const FLAG_PATTERN: u8 = 1 << 3;
const FLAGS_MINIMAL: u8 = 0;
const FLAGS_V1_FULL: u8 = FLAG_MODEL | FLAG_INSTRUCTIONS | FLAG_PATTERN;
const FLAGS_FULL: u8 = FLAG_MODEL | FLAG_INSTRUCTIONS | FLAG_PROMPT | FLAG_PATTERN;

fn sample_descriptor(flags: u8) -> Option<ProducerDescriptor> {
    let provider = ProviderName::try_new("codex".to_owned()).ok()?;
    let model = if flags & FLAG_MODEL != 0 {
        Some(ModelName::try_new("gpt-5".to_owned()).ok()?)
    } else {
        None
    };
    let instruction_digest = if flags & FLAG_INSTRUCTIONS != 0 {
        Some(ArtifactDigest::from_bytes(b"standing-instruction-policy-v2").ok()?)
    } else {
        None
    };
    let prompt_digest = if flags & FLAG_PROMPT != 0 {
        Some(ArtifactDigest::from_bytes(b"rendered-prompt-v2").ok()?)
    } else {
        None
    };
    let mut desc = ProducerDescriptor::new(provider, model, instruction_digest, prompt_digest);
    if flags & FLAG_PATTERN != 0 {
        let pattern = ProducerPatternRef::new(
            PatternId::try_new("remediation".to_owned()).ok()?,
            PatternVersion::const_new::<2>(),
        );
        desc = desc.with_pattern(pattern);
    }
    Some(desc)
}

fn sample_recorded(flags: u8) -> Option<RecordedProducer> {
    let provider = ProviderName::try_new("codex".to_owned()).ok()?;
    let model = if flags & FLAG_MODEL != 0 {
        Some(ModelName::try_new("gpt-5".to_owned()).ok()?)
    } else {
        None
    };
    let instructions = if flags & FLAG_INSTRUCTIONS != 0 {
        Some(b"standing-instruction-policy-v2".to_vec())
    } else {
        None
    };
    let prompt = b"rendered-prompt-v2".to_vec();
    let mut recorded = RecordedProducer::new(provider, model, instructions, prompt);
    if flags & FLAG_PATTERN != 0 {
        let pattern = ProducerPatternRef::new(
            PatternId::try_new("remediation".to_owned()).ok()?,
            PatternVersion::const_new::<2>(),
        );
        recorded = recorded.with_pattern(pattern);
    }
    Some(recorded)
}

mod provider_name {
    use super::*;

    #[test]
    fn normalizes_and_enforces_bounds_and_alphabet() {
        let parsed = ProviderName::try_new("  codex_cli-1  ".to_owned());
        assert_eq!(parsed.as_ref().map(ProviderName::as_str), Ok("codex_cli-1"));
        assert_eq!(ProviderName::from_str("agy").as_ref().map(ProviderName::as_str), Ok("agy"));
        assert_eq!(
            ProviderName::try_from("openresponses").ok().map(ProviderName::into_inner),
            Some("openresponses".to_owned())
        );
        let _schema = ProviderName::schema();

        assert!(ProviderName::try_new(String::new()).is_err());
        assert!(ProviderName::try_new("   ".to_owned()).is_err());
        assert!(ProviderName::try_new("a".repeat(65)).is_err());
        assert!(ProviderName::try_new("OpenAI".to_owned()).is_err());
        assert!(ProviderName::try_new("bad/provider".to_owned()).is_err());
        assert!(ProviderName::try_new("bad space".to_owned()).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn deserializes_valid_json_and_rejects_invalid_wire_values() {
        assert_eq!(
            serde_json::from_str::<ProviderName>(r#""  codex-1  ""#)
                .ok()
                .as_ref()
                .map(ProviderName::as_str),
            Some("codex-1")
        );
        assert_eq!(
            serde_json::from_slice::<ProviderName>(br#""agy""#)
                .ok()
                .as_ref()
                .map(ProviderName::as_str),
            Some("agy")
        );
        assert!(serde_json::from_str::<ProviderName>(r#""BadProvider""#).is_err());
        assert!(serde_json::from_str::<ProviderName>("123").is_err());
    }

    mod first_byte {
        use super::*;

        #[test]
        fn returns_leading_ascii_byte() {
            assert_eq!(
                ProviderName::try_new("agy".to_owned()).as_ref().map(ProviderName::first_byte),
                Ok(b'a')
            );
            assert_eq!(
                ProviderName::try_new("_x".to_owned()).as_ref().map(ProviderName::first_byte),
                Ok(b'_')
            );
            assert_eq!(
                ProviderName::try_new("-9".to_owned()).as_ref().map(ProviderName::first_byte),
                Ok(b'-')
            );
            assert_eq!(
                ProviderName::try_new("0z".to_owned()).as_ref().map(ProviderName::first_byte),
                Ok(b'0')
            );
        }
    }
}

mod producer_pattern_ref {
    use super::*;

    #[test]
    fn constructs_and_exposes_id_and_version() {
        let checked = PatternId::try_new("fan-out-implement".to_owned()).ok().map(|id| {
            let pat = ProducerPatternRef::new(id.clone(), PatternVersion::const_new::<3>());
            assert_eq!(pat.id(), &id);
            assert_eq!(pat.version(), PatternVersion::const_new::<3>());
        });
        assert_eq!(checked, Some(()));
    }
}

mod producer_descriptor {
    use super::*;

    #[test]
    fn constructs_accessors_and_canonical_json_encoding() {
        let checked = (|| -> Option<()> {
            let minimal = sample_descriptor(FLAGS_MINIMAL)?;
            assert_eq!(minimal.format_version(), FormatVersion::CURRENT);
            assert_eq!(minimal.provider().as_str(), "codex");
            assert_eq!(minimal.model(), None);
            assert_eq!(minimal.instruction_digest(), None);
            assert_eq!(minimal.prompt_digest(), None);
            assert_eq!(minimal.pattern(), None);
            let min_json = String::from_utf8(minimal.encode_canonical_json()).ok()?;
            assert_eq!(min_json, r#"{"format_version":3,"provider":"codex"}"#);

            let full = sample_descriptor(FLAGS_FULL)?;
            assert_eq!(full.model().map(ModelName::as_str), Some("gpt-5"));
            assert_eq!(
                full.instruction_digest(),
                ArtifactDigest::from_bytes(b"standing-instruction-policy-v2").ok().as_ref()
            );
            assert_eq!(
                full.prompt_digest(),
                ArtifactDigest::from_bytes(b"rendered-prompt-v2").ok().as_ref()
            );
            assert_eq!(
                full.pattern().map(|p| (p.id().as_str(), p.version().as_u16())),
                Some(("remediation", 2))
            );
            let full_json = String::from_utf8(full.encode_canonical_json()).ok()?;
            assert!(full_json.contains(r#""model":"gpt-5""#));
            assert!(full_json.contains(r#""instruction_digest":""#));
            assert!(full_json.contains(r#""prompt_digest":""#));
            assert!(full_json.contains(r#""pattern":{"id":"remediation","version":2}"#));
            assert_ne!(minimal.content_digest().ok(), full.content_digest().ok());
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    mod format_version {
        use super::*;

        #[test]
        fn defaults_to_current_and_preserves_explicit_override() {
            let checked = sample_descriptor(FLAGS_MINIMAL).map(|desc| {
                assert_eq!(desc.format_version(), FormatVersion::CURRENT);
                assert_eq!(
                    desc.clone().with_format_version(FormatVersion::LEGACY_V0).format_version(),
                    FormatVersion::LEGACY_V0
                );
                assert_eq!(
                    desc.with_format_version(FormatVersion::V1).format_version(),
                    FormatVersion::V1
                );
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod with_format_version {
        use super::*;

        #[test]
        fn updates_format_version_without_altering_other_fields() {
            let checked = sample_descriptor(FLAGS_V1_FULL).map(|desc| {
                let v1 = desc.clone().with_format_version(FormatVersion::V1);
                assert_eq!(v1.format_version(), FormatVersion::V1);
                assert_eq!(v1.provider(), desc.provider());
                assert_eq!(v1.model(), desc.model());
                assert_eq!(v1.instruction_digest(), desc.instruction_digest());
                assert_eq!(v1.prompt_digest(), desc.prompt_digest());
                assert_eq!(v1.pattern(), desc.pattern());
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod encode_canonical_json_for_version {
        use super::*;

        #[test]
        fn emits_v0_omitted_and_explicit_versions_through_current() {
            let checked = (|| -> Option<()> {
                let desc = sample_descriptor(FLAGS_V1_FULL)?;
                let v0 = String::from_utf8(
                    desc.encode_canonical_json_for_version(FormatVersion::LEGACY_V0),
                )
                .ok()?;
                let v1 =
                    String::from_utf8(desc.encode_canonical_json_for_version(FormatVersion::V1))
                        .ok()?;
                let v2 =
                    String::from_utf8(desc.encode_canonical_json_for_version(FormatVersion::V2))
                        .ok()?;
                let v3 = String::from_utf8(
                    desc.encode_canonical_json_for_version(FormatVersion::CURRENT),
                )
                .ok()?;
                assert!(v0.starts_with(r#"{"provider":"codex""#));
                assert!(!v0.contains("format_version"));
                assert!(v1.starts_with(r#"{"format_version":1,"provider":"codex""#));
                assert!(v2.starts_with(r#"{"format_version":2,"provider":"codex""#));
                assert!(v3.starts_with(r#"{"format_version":3,"provider":"codex""#));
                assert_eq!(
                    desc.clone()
                        .with_format_version(FormatVersion::LEGACY_V0)
                        .encode_canonical_json(),
                    v0.as_bytes()
                );
                assert_eq!(
                    desc.with_format_version(FormatVersion::V1).encode_canonical_json(),
                    v1.as_bytes()
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod decode_canonical_json {
        use super::*;

        #[test]
        fn decodes_canonical_v0_through_current_and_rejects_future_non_canonical_and_malformed() {
            let checked = (|| -> Option<()> {
                for version in [
                    FormatVersion::LEGACY_V0,
                    FormatVersion::V1,
                    FormatVersion::V2,
                    FormatVersion::CURRENT,
                ] {
                    for flags in 0u8..16 {
                        let desc = sample_descriptor(flags)?.with_format_version(version);
                        let bytes = desc.encode_canonical_json();
                        assert_eq!(ProducerDescriptor::decode_canonical_json(&bytes), Ok(desc));
                    }
                }

                let next_future = u64::from(FormatVersion::CURRENT.as_u8()) + 1;
                let future = format!(
                    r#"{{"format_version":{next_future},"provider":"codex","future":true}}"#
                );
                assert!(matches!(
                    ProducerDescriptor::decode_canonical_json(future.as_bytes()),
                    Err(ProducerDescriptorDecodeError::UnsupportedFormatVersion(err))
                        if err.artifact() == PersistedArtifactKind::ProducerDescriptor
                            && err.found() == next_future
                            && err.max_supported() == FormatVersion::CURRENT
                ));
                assert!(matches!(
                    ProducerDescriptor::decode_canonical_json(br#"{"format_version":999}"#),
                    Err(ProducerDescriptorDecodeError::UnsupportedFormatVersion(err))
                        if err.found() == 999
                ));

                // Malformed, non-canonical, and invalid-domain payloads all fail closed.
                let bad_inputs: &[&[u8]] = &[
                    &[0xff, 0xfe],
                    b"not-an-object",
                    b" {\"format_version\":2,\"provider\":\"codex\"}",
                    br#"{"format_version":"bad","provider":"codex"}"#,
                    br#"{"format_version":2}"#,
                    br#"{"format_version":0,"provider":"codex"}"#,
                    br#"{"format_version":02,"provider":"codex"}"#,
                    br#"{"format_version":2,"provider":"codex"#,
                    br#"{"format_version":2,"provider":"codex}"#,
                    br#"{"format_version":2,"provider":"codex","model":"gpt5}"#,
                    br#"{"format_version":2,"provider":"codex","instruction_digest":"abc}"#,
                    br#"{"format_version":2,"provider":"codex","prompt_digest":"abc}"#,
                    br#"{"format_version":2,"provider":"codex","pattern":{"id":"ok}}"#,
                    br#"{"format_version":2,"provider":"co\"dex"}"#,
                    br#"{"format_version":2,"provider":" codex "}"#,
                    br#"{"format_version":2,"provider":"BAD"}"#,
                    br#"{"format_version":2,"provider":"codex","model":"bad model"}"#,
                    br#"{"format_version":2,"provider":"codex","instruction_digest":"not-hex"}"#,
                    br#"{"format_version":2,"provider":"codex","prompt_digest":"not-hex"}"#,
                    br#"{"format_version":2,"provider":"codex","pattern":{"id":"BAD","version":1}}"#,
                    br#"{"format_version":2,"provider":"codex","pattern":{"id":"ok"}}"#,
                    br#"{"format_version":2,"provider":"codex","pattern":{"id":"ok","version":bad}}"#,
                    br#"{"format_version":2,"provider":"codex","pattern":{"id":"ok","version":0}}"#,
                    br#"{"format_version":2,"provider":"codex","pattern":{"id":"ok","version":1}"#,
                    br#"{"format_version":2,"provider":"codex","extra":1}"#,
                    br#"{"format_version":2,"provider":"codex"#,
                    br#"{"format_version":2,"provider":"codex","pattern":{"id":"ok","version":1},"extra":1}"#,
                ];
                for bad in bad_inputs {
                    let res = ProducerDescriptor::decode_canonical_json(bad);
                    assert!(
                        matches!(res, Err(ProducerDescriptorDecodeError::InvalidPayload(_))),
                        "expected InvalidPayload for {:?}, got {res:?}",
                        String::from_utf8_lossy(bad)
                    );
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod load_canonical_from {
        use super::*;

        struct CorruptedCanonicalStore {
            digest: ArtifactDigest,
            bytes: Vec<u8>,
        }

        impl ArtifactStore for CorruptedCanonicalStore {
            fn put(&mut self, _bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
                Ok(self.digest.clone())
            }

            fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
                if digest == &self.digest {
                    ArtifactLookup::Available(self.bytes.clone())
                } else {
                    ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
                }
            }
        }

        #[test]
        fn resolves_v0_through_current_and_classifies_missing_corrupt_future_and_invalid() {
            let checked = (|| -> Option<()> {
                let mut store = InMemoryArtifactStore::new();
                for version in [
                    FormatVersion::LEGACY_V0,
                    FormatVersion::V1,
                    FormatVersion::V2,
                    FormatVersion::CURRENT,
                ] {
                    let desc = sample_descriptor(FLAGS_V1_FULL)?.with_format_version(version);
                    let digest = desc.store_in(&mut store).ok()?;
                    let found = ProducerDescriptor::load_canonical_from(&store, &digest);
                    assert_eq!(found, ProducerDescriptorLookup::Available(desc));
                    assert_eq!(found.status(), ArtifactStatus::Available);
                }

                let absent = ArtifactDigest::from_bytes(b"missing-canonical").ok()?;
                let missing = ProducerDescriptor::load_canonical_from(&store, &absent);
                assert_eq!(
                    missing,
                    ProducerDescriptorLookup::Unavailable(ArtifactStatus::DurablyMissing)
                );
                assert_eq!(missing.status(), ArtifactStatus::DurablyMissing);

                let desc = sample_descriptor(FLAGS_FULL)?;
                let digest = desc.content_digest().ok()?;
                let corrupt = CorruptedCanonicalStore {
                    digest: digest.clone(),
                    bytes: b"mismatched".to_vec(),
                };
                assert_eq!(
                    ProducerDescriptor::load_canonical_from(&corrupt, &digest),
                    ProducerDescriptorLookup::Unavailable(ArtifactStatus::Invalid)
                );

                let next_future = u64::from(FormatVersion::CURRENT.as_u8()) + 1;
                let future_json =
                    format!(r#"{{"format_version":{next_future},"provider":"codex"}}"#);
                let future_digest = store.put(future_json.as_bytes()).ok()?;
                let future_lookup = ProducerDescriptor::load_canonical_from(&store, &future_digest);
                assert!(matches!(
                    future_lookup,
                    ProducerDescriptorLookup::UnsupportedFormatVersion(err)
                        if err.found() == next_future
                ));
                assert_eq!(future_lookup.status(), ArtifactStatus::Invalid);

                let bad_digest = store.put(br#"{"format_version":2,"bad":true}"#).ok()?;
                let bad_lookup = ProducerDescriptor::load_canonical_from(&store, &bad_digest);
                assert!(matches!(bad_lookup, ProducerDescriptorLookup::InvalidPayload(_)));
                assert_eq!(bad_lookup.status(), ArtifactStatus::Invalid);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod encode_canonical_json {
        use super::*;

        #[test]
        fn matches_serde_json_serialization_byte_for_byte() {
            let checked = (|| -> Option<()> {
                for version in [
                    FormatVersion::LEGACY_V0,
                    FormatVersion::V1,
                    FormatVersion::V2,
                    FormatVersion::CURRENT,
                ] {
                    for flags in 0u8..16 {
                        let desc = sample_descriptor(flags)?.with_format_version(version);
                        let canonical = desc.encode_canonical_json();
                        #[cfg(feature = "serde")]
                        {
                            let via_serde = serde_json::to_vec(&desc).ok()?;
                            assert_eq!(canonical, via_serde);
                            let decoded: ProducerDescriptor =
                                serde_json::from_slice(&canonical).ok()?;
                            assert_eq!(decoded, desc);
                            let canonical_str = core::str::from_utf8(&canonical).ok()?;
                            assert_eq!(
                                serde_json::from_str::<ProducerDescriptor>(canonical_str)
                                    .ok()
                                    .as_ref(),
                                Some(&desc)
                            );
                            assert!(serde_json::from_str::<ProducerDescriptor>("{}").is_err());
                            assert!(
                                serde_json::from_str::<ProducerDescriptor>("not-json").is_err()
                            );
                        }
                        assert_eq!(
                            ArtifactDigest::from_bytes(&canonical).ok(),
                            desc.content_digest().ok()
                        );
                    }
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod store_in {
        use super::*;

        #[test]
        fn stores_canonically_and_propagates_store_errors() {
            let checked = (|| -> Option<()> {
                let desc = sample_descriptor(FLAGS_FULL)?;
                let mut store = InMemoryArtifactStore::new();
                let digest = desc.store_in(&mut store).ok()?;
                assert_eq!(Some(digest.clone()), desc.content_digest().ok());
                assert_eq!(desc.store_in(&mut store), Ok(digest));
                assert_eq!(store.len(), 1);

                let mut tiny = InMemoryArtifactStore::with_max_bytes(8);
                assert!(matches!(
                    desc.store_in(&mut tiny),
                    Err(ArtifactStoreError::PayloadTooLarge { max_bytes: 8, .. })
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    #[cfg(feature = "serde")]
    mod decode_json {
        use super::*;

        #[test]
        fn decodes_v0_through_current_and_rejects_future_versions_unknown_fields_and_malformed_json()
         {
            let checked = (|| -> Option<()> {
                let expected_v0 =
                    sample_descriptor(FLAGS_V1_FULL)?.with_format_version(FormatVersion::LEGACY_V0);
                let expected_v1 =
                    sample_descriptor(FLAGS_V1_FULL)?.with_format_version(FormatVersion::V1);
                let instr = expected_v1.instruction_digest()?.as_str().to_owned();
                let v0 = format!(
                    r#"{{"provider":"codex","model":"gpt-5","instruction_digest":"{instr}","pattern":{{"id":"remediation","version":2}}}}"#
                );
                let decoded_v0 = ProducerDescriptor::decode_json(v0.as_bytes());
                assert_eq!(decoded_v0, Ok(expected_v0));
                assert_eq!(decoded_v0.ok()?.encode_canonical_json(), v0.as_bytes());

                let v1 = format!(
                    r#"{{"format_version":1,"provider":"codex","model":"gpt-5","instruction_digest":"{instr}","pattern":{{"id":"remediation","version":2}}}}"#
                );
                let decoded_v1 = ProducerDescriptor::decode_json(v1.as_bytes());
                assert_eq!(decoded_v1, Ok(expected_v1));
                assert_eq!(decoded_v1.ok()?.encode_canonical_json(), v1.as_bytes());

                let expected_v2 =
                    sample_descriptor(FLAGS_FULL)?.with_format_version(FormatVersion::V2);
                let v2 = expected_v2.encode_canonical_json();
                assert_eq!(ProducerDescriptor::decode_json(&v2), Ok(expected_v2));

                let expected_current = sample_descriptor(FLAGS_FULL)?;
                let current_bytes = expected_current.encode_canonical_json();
                assert_eq!(ProducerDescriptor::decode_json(&current_bytes), Ok(expected_current));

                let next_future = u64::from(FormatVersion::CURRENT.as_u8()) + 1;
                let future = format!(
                    r#"{{"format_version":{next_future},"provider":"codex","instruction_digest":"{instr}","future_field":true}}"#
                );
                let future_err = ProducerDescriptor::decode_json(future.as_bytes());
                assert!(matches!(
                    future_err,
                    Err(ProducerDescriptorDecodeError::UnsupportedFormatVersion(err))
                        if err.artifact() == PersistedArtifactKind::ProducerDescriptor
                            && err.found() == next_future
                            && err.max_supported() == FormatVersion::CURRENT
                ));
                if let Err(err) = future_err {
                    assert!(err.to_string().contains("producer_descriptor.json"));
                }

                let unknown_field = format!(
                    r#"{{"format_version":2,"provider":"codex","instruction_digest":"{instr}","extra":1}}"#
                );
                let invalid = ProducerDescriptor::decode_json(unknown_field.as_bytes());
                assert!(matches!(invalid, Err(ProducerDescriptorDecodeError::InvalidPayload(_))));
                if let Err(err) = invalid {
                    assert!(err.to_string().contains("invalid producer descriptor payload"));
                }

                assert!(matches!(
                    ProducerDescriptor::decode_json(b"{not-json"),
                    Err(ProducerDescriptorDecodeError::InvalidPayload(_))
                ));
                assert!(matches!(
                    ProducerDescriptor::decode_json(br#"{"format_version":"bad"}"#),
                    Err(ProducerDescriptorDecodeError::InvalidPayload(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    #[cfg(feature = "serde")]
    mod load_from {
        use super::*;

        struct CorruptedArtifactStore {
            digest: ArtifactDigest,
            bytes: Vec<u8>,
        }

        impl ArtifactStore for CorruptedArtifactStore {
            fn put(&mut self, _bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
                Ok(self.digest.clone())
            }

            fn get(&self, digest: &ArtifactDigest) -> crate::ArtifactLookup {
                if digest == &self.digest {
                    crate::ArtifactLookup::Available(self.bytes.clone())
                } else {
                    crate::ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)
                }
            }
        }

        #[test]
        fn resolves_available_and_classifies_missing_corrupted_future_and_invalid_payloads() {
            let checked = (|| -> Option<()> {
                let desc = sample_descriptor(FLAGS_FULL)?;
                let mut store = InMemoryArtifactStore::new();
                let digest = desc.store_in(&mut store).ok()?;

                let found = ProducerDescriptor::load_from(&store, &digest);
                assert_eq!(found, ProducerDescriptorLookup::Available(desc));
                assert_eq!(found.status(), ArtifactStatus::Available);

                // Status override propagates exact ArtifactStatus.
                store.set_status_override(digest.clone(), ArtifactStatus::Redacted);
                let redacted = ProducerDescriptor::load_from(&store, &digest);
                assert_eq!(
                    redacted,
                    ProducerDescriptorLookup::Unavailable(ArtifactStatus::Redacted)
                );
                assert_eq!(redacted.status(), ArtifactStatus::Redacted);
                store.clear_status_override(&digest);

                // Absent digest returns DurablyMissing.
                let absent = ArtifactDigest::from_bytes(b"never-stored-producer").ok()?;
                let missing = ProducerDescriptor::load_from(&store, &absent);
                assert_eq!(
                    missing,
                    ProducerDescriptorLookup::Unavailable(ArtifactStatus::DurablyMissing)
                );
                assert_eq!(missing.status(), ArtifactStatus::DurablyMissing);

                // Corrupted bytes whose digest mismatches fail with Invalid.
                let corrupted = CorruptedArtifactStore {
                    digest: digest.clone(),
                    bytes: b"mismatched-bytes".to_vec(),
                };
                let corrupted_lookup = ProducerDescriptor::load_from(&corrupted, &digest);
                assert_eq!(
                    corrupted_lookup,
                    ProducerDescriptorLookup::Unavailable(ArtifactStatus::Invalid)
                );
                assert_eq!(corrupted_lookup.status(), ArtifactStatus::Invalid);

                // Validly content-addressed blob with unsupported future format_version fails closed.
                let future_bytes = br#"{"format_version":4,"provider":"codex"}"#;
                let future_digest = store.put(future_bytes).ok()?;
                let future_lookup = ProducerDescriptor::load_from(&store, &future_digest);
                assert!(matches!(
                    future_lookup,
                    ProducerDescriptorLookup::UnsupportedFormatVersion(err)
                        if err.artifact() == PersistedArtifactKind::ProducerDescriptor
                            && err.found() == 4
                ));
                assert_eq!(future_lookup.status(), ArtifactStatus::Invalid);

                // Validly content-addressed non-descriptor JSON returns InvalidPayload.
                let bad_digest = store.put(br#"{"format_version":2,"not":"descriptor"}"#).ok()?;
                let bad_lookup = ProducerDescriptor::load_from(&store, &bad_digest);
                assert!(matches!(bad_lookup, ProducerDescriptorLookup::InvalidPayload(_)));
                assert_eq!(bad_lookup.status(), ArtifactStatus::Invalid);

                // SHA-256 content-addressed descriptor loads and verifies through load_from/load_canonical_from.
                let sha_desc = sample_recorded(FLAGS_FULL)?.to_sha256_descriptor().ok()?;
                let sha_bytes = sha_desc.encode_canonical_json();
                let sha_digest = store.put_sha256(&sha_bytes).ok()?;
                assert_eq!(Some(sha_digest.clone()), sha_desc.content_digest_sha256().ok());
                assert_eq!(
                    ProducerDescriptor::load_from(&store, &sha_digest),
                    ProducerDescriptorLookup::Available(sha_desc.clone())
                );
                assert_eq!(
                    ProducerDescriptor::load_canonical_from(&store, &sha_digest),
                    ProducerDescriptorLookup::Available(sha_desc)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod format_version_allows_digest {
        use super::*;

        #[test]
        fn allows_unlabeled_through_current_and_restricts_labeled_digests_to_v2_and_newer() {
            let checked = (|| -> Option<()> {
                let legacy = ArtifactDigest::from_bytes(b"payload").ok()?;
                let labeled_fnv = ArtifactDigest::fnv1a128_from_bytes(b"payload").ok()?;
                let labeled_sha = ArtifactDigest::sha256_from_bytes(b"payload").ok()?;

                for ver in [
                    FormatVersion::LEGACY_V0,
                    FormatVersion::V1,
                    FormatVersion::V2,
                    FormatVersion::CURRENT,
                ] {
                    assert!(ProducerDescriptor::format_version_allows_digest(ver, &legacy));
                }
                for ver in [FormatVersion::LEGACY_V0, FormatVersion::V1] {
                    assert!(!ProducerDescriptor::format_version_allows_digest(ver, &labeled_fnv));
                    assert!(!ProducerDescriptor::format_version_allows_digest(ver, &labeled_sha));
                }
                for ver in [FormatVersion::V2, FormatVersion::CURRENT] {
                    assert!(ProducerDescriptor::format_version_allows_digest(ver, &labeled_fnv));
                    assert!(ProducerDescriptor::format_version_allows_digest(ver, &labeled_sha));
                }

                // Legacy v0 and v1 payloads with labeled instruction or prompt digests fail closed.
                let sha_str = labeled_sha.as_str();
                for bad_json in [
                    format!(r#"{{"provider":"codex","instruction_digest":"{sha_str}"}}"#),
                    format!(
                        r#"{{"format_version":1,"provider":"codex","instruction_digest":"{sha_str}"}}"#
                    ),
                    format!(r#"{{"provider":"codex","prompt_digest":"{sha_str}"}}"#),
                    format!(
                        r#"{{"format_version":1,"provider":"codex","prompt_digest":"{sha_str}"}}"#
                    ),
                ] {
                    assert!(matches!(
                        ProducerDescriptor::decode_canonical_json(bad_json.as_bytes()),
                        Err(ProducerDescriptorDecodeError::InvalidPayload(_))
                    ));
                    #[cfg(feature = "serde")]
                    assert!(matches!(
                        ProducerDescriptor::decode_json(bad_json.as_bytes()),
                        Err(ProducerDescriptorDecodeError::InvalidPayload(_))
                    ));
                }

                // Unknown prefixes (md5, sha1, blake2) fail closed even under format_version 2.
                for bad_prefix in [
                    "md5:0123456789abcdef0123456789abcdef",
                    "sha1:0123456789abcdef0123456789abcdef01234567",
                    "blake2:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
                ] {
                    let json = format!(
                        r#"{{"format_version":2,"provider":"codex","prompt_digest":"{bad_prefix}"}}"#
                    );
                    assert!(matches!(
                        ProducerDescriptor::decode_canonical_json(json.as_bytes()),
                        Err(ProducerDescriptorDecodeError::InvalidPayload(_))
                    ));
                    #[cfg(feature = "serde")]
                    assert!(matches!(
                        ProducerDescriptor::decode_json(json.as_bytes()),
                        Err(ProducerDescriptorDecodeError::InvalidPayload(_))
                    ));
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod content_digest_with_algorithm {
        use symbiote_kernel::DigestAlgorithm;

        use super::*;

        #[test]
        fn computes_labeled_fnv1a128_and_sha256_digests_of_canonical_json() {
            let checked = (|| -> Option<()> {
                let desc = sample_descriptor(FLAGS_FULL)?;
                let canonical = desc.encode_canonical_json();
                assert_eq!(
                    desc.content_digest_with_algorithm(DigestAlgorithm::Fnv1a128),
                    ArtifactDigest::fnv1a128_from_bytes(&canonical)
                );
                assert_eq!(
                    desc.content_digest_with_algorithm(DigestAlgorithm::Sha256),
                    ArtifactDigest::sha256_from_bytes(&canonical)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod content_digest_sha256 {
        use super::*;

        #[test]
        fn computes_cryptographic_sha256_digest_of_canonical_json() {
            let checked = (|| -> Option<()> {
                let desc = sample_descriptor(FLAGS_FULL)?;
                let digest = desc.content_digest_sha256().ok()?;
                assert!(digest.is_cryptographic());
                assert!(digest.verify_bytes(&desc.encode_canonical_json()));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

mod recorded_producer {
    use super::*;

    #[test]
    fn exposes_accessors_and_derives_matching_descriptor() {
        let checked = (|| -> Option<()> {
            let full = sample_recorded(FLAGS_FULL)?;
            assert_eq!(full.provider().as_str(), "codex");
            assert_eq!(full.model().map(ModelName::as_str), Some("gpt-5"));
            assert_eq!(full.instructions(), Some(b"standing-instruction-policy-v2".as_slice()));
            assert_eq!(full.prompt(), b"rendered-prompt-v2");
            assert_eq!(
                full.pattern().map(|p| (p.id().as_str(), p.version().as_u16())),
                Some(("remediation", 2))
            );
            assert_eq!(full.to_descriptor().ok(), sample_descriptor(FLAGS_FULL));

            let minimal = sample_recorded(FLAGS_MINIMAL)?;
            assert_eq!(minimal.model(), None);
            assert_eq!(minimal.instructions(), None);
            assert_eq!(minimal.prompt(), b"rendered-prompt-v2");
            assert_eq!(minimal.pattern(), None);
            assert_eq!(minimal.to_descriptor().ok(), sample_descriptor(FLAG_PROMPT));

            assert_eq!(
                ProducerProvenance::Recorded(full.clone()),
                ProducerProvenance::Recorded(full)
            );
            assert_ne!(ProducerProvenance::Synthetic, ProducerProvenance::Recorded(minimal));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    mod to_descriptor {
        use super::*;

        #[test]
        fn matches_direct_descriptor_construction_across_optional_fields() {
            let checked = (|| -> Option<()> {
                for flags in 0u8..16 {
                    let recorded = sample_recorded(flags)?;
                    let expected = sample_descriptor(flags | FLAG_PROMPT)?;
                    assert_eq!(recorded.to_descriptor(), Ok(expected));
                }
                let full = sample_recorded(FLAGS_FULL)?;
                let minimal = sample_recorded(FLAGS_MINIMAL)?;
                let compute = |bytes: &[u8]| -> Result<
                    symbiote_kernel::ArtifactDigest,
                    symbiote_kernel::ArtifactDigestError,
                > {
                    if bytes == b"bad-instr" {
                        return Err(symbiote_kernel::ArtifactDigestError::InvalidHex);
                    }
                    if bytes == b"bad-prompt" {
                        return Err(symbiote_kernel::ArtifactDigestError::InvalidLength);
                    }
                    symbiote_kernel::ArtifactDigest::sha256_from_bytes(bytes)
                };
                assert!(full.to_descriptor_with(compute).is_ok());
                assert!(minimal.to_descriptor_with(compute).is_ok());
                let bad_instr = super::RecordedProducer::new(
                    full.provider().clone(),
                    full.model().cloned(),
                    Some(b"bad-instr".to_vec()),
                    b"ok-prompt".to_vec(),
                );
                assert_eq!(
                    bad_instr.to_descriptor_with(compute),
                    Err(symbiote_kernel::ArtifactDigestError::InvalidHex)
                );
                let bad_prompt = super::RecordedProducer::new(
                    minimal.provider().clone(),
                    None,
                    None,
                    b"bad-prompt".to_vec(),
                );
                assert_eq!(
                    bad_prompt.to_descriptor_with(compute),
                    Err(symbiote_kernel::ArtifactDigestError::InvalidLength)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod store_in {
        use super::*;

        #[test]
        fn persists_instructions_prompt_and_descriptor_and_propagates_errors() {
            let checked = (|| -> Option<()> {
                let recorded = sample_recorded(FLAGS_FULL)?;
                let expected_desc = recorded.to_descriptor().ok()?;
                let mut store = InMemoryArtifactStore::new();
                let desc_digest = recorded.store_in(&mut store).ok()?;

                assert_eq!(Some(desc_digest.clone()), expected_desc.content_digest().ok());
                assert_eq!(store.len(), 3);
                assert_eq!(
                    store.get(expected_desc.instruction_digest()?),
                    ArtifactLookup::Available(b"standing-instruction-policy-v2".to_vec())
                );
                assert_eq!(
                    store.get(expected_desc.prompt_digest()?),
                    ArtifactLookup::Available(b"rendered-prompt-v2".to_vec())
                );
                #[cfg(feature = "serde")]
                assert_eq!(
                    ProducerDescriptor::load_from(&store, &desc_digest),
                    ProducerDescriptorLookup::Available(expected_desc)
                );

                // Minimal without instruction still stores the required prompt and descriptor blobs.
                let minimal = sample_recorded(FLAGS_MINIMAL)?;
                let mut min_store = InMemoryArtifactStore::new();
                let min_digest = minimal.store_in(&mut min_store).ok()?;
                assert_eq!(min_store.len(), 2);
                assert_eq!(Some(min_digest), minimal.to_descriptor().ok()?.content_digest().ok());

                // Payload limit errors on instruction, prompt, or descriptor fail closed.
                let mut tiny_for_instr = InMemoryArtifactStore::with_max_bytes(4);
                assert!(matches!(
                    recorded.store_in(&mut tiny_for_instr),
                    Err(ArtifactStoreError::PayloadTooLarge { max_bytes: 4, .. })
                ));

                let mut tiny_for_prompt = InMemoryArtifactStore::with_max_bytes(16);
                let prompt_only = RecordedProducer::new(
                    ProviderName::try_new("codex".to_owned()).ok()?,
                    None,
                    Some(b"short".to_vec()),
                    b"this prompt exceeds sixteen bytes".to_vec(),
                );
                assert!(matches!(
                    prompt_only.store_in(&mut tiny_for_prompt),
                    Err(ArtifactStoreError::PayloadTooLarge { max_bytes: 16, .. })
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod to_descriptor_with_algorithm {
        use symbiote_kernel::DigestAlgorithm;

        use super::*;

        #[test]
        fn derives_algorithm_labeled_digests_across_optional_fields() {
            let checked = (|| -> Option<()> {
                for alg in [DigestAlgorithm::Fnv1a128, DigestAlgorithm::Sha256] {
                    for flags in [FLAGS_MINIMAL, FLAGS_FULL] {
                        let recorded = sample_recorded(flags)?;
                        let desc = recorded.to_descriptor_with_algorithm(alg).ok()?;
                        assert_eq!(
                            desc.instruction_digest().map(ArtifactDigest::algorithm),
                            recorded.instructions().map(|_| alg)
                        );
                        assert_eq!(desc.prompt_digest().map(ArtifactDigest::algorithm), Some(alg));
                        assert!(desc.prompt_digest()?.verify_bytes(recorded.prompt()));
                    }
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod to_sha256_descriptor {
        use super::*;

        #[test]
        fn derives_cryptographic_sha256_instruction_and_prompt_digests() {
            let checked = (|| -> Option<()> {
                let recorded = sample_recorded(FLAGS_FULL)?;
                let desc = recorded.to_sha256_descriptor().ok()?;
                assert!(desc.instruction_digest()?.is_cryptographic());
                assert!(desc.prompt_digest()?.is_cryptographic());
                assert!(desc.instruction_digest()?.verify_bytes(recorded.instructions()?));
                assert!(desc.prompt_digest()?.verify_bytes(recorded.prompt()));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}
