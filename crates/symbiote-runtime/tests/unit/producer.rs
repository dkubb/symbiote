use core::str::FromStr;

use symbiote_atlas::{ModelName, PatternId, PatternVersion};
use symbiote_kernel::ArtifactDigest;
use verin::DomainType;

use super::{ProducerDescriptor, ProducerPatternRef, ProviderName};
#[cfg(feature = "serde")]
use super::{ProducerDescriptorDecodeError, ProducerDescriptorLookup};
use crate::artifact_store::{ArtifactStore, ArtifactStoreError, InMemoryArtifactStore};
#[cfg(feature = "serde")]
use crate::domain::{ArtifactStatus, FormatVersion, PersistedArtifactKind};

fn sample_descriptor(with_model: bool, with_pattern: bool) -> Option<ProducerDescriptor> {
    let provider = ProviderName::try_new("codex".to_owned()).ok()?;
    let model = if with_model { Some(ModelName::try_new("gpt-5".to_owned()).ok()?) } else { None };
    let digest = ArtifactDigest::from_bytes(b"rendered-instruction-v1").ok()?;
    let mut desc = ProducerDescriptor::new(provider, model, digest);
    if with_pattern {
        let pattern = ProducerPatternRef::new(
            PatternId::try_new("remediation".to_owned()).ok()?,
            PatternVersion::const_new::<2>(),
        );
        desc = desc.with_pattern(pattern);
    }
    Some(desc)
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
        let checked =
            (|| -> Option<()> {
                let minimal = sample_descriptor(false, false)?;
                assert_eq!(minimal.provider().as_str(), "codex");
                assert_eq!(minimal.model(), None);
                assert_eq!(minimal.pattern(), None);
                let min_json = String::from_utf8(minimal.encode_canonical_json()).ok()?;
                assert!(min_json.starts_with(
                    r#"{"format_version":2,"provider":"codex","instruction_digest":""#
                ));
                assert!(!min_json.contains("\"model\""));
                assert!(!min_json.contains("\"pattern\""));

                let full = sample_descriptor(true, true)?;
                assert_eq!(full.model().map(ModelName::as_str), Some("gpt-5"));
                assert_eq!(
                    full.pattern().map(|p| (p.id().as_str(), *p.version().as_inner())),
                    Some(("remediation", 2))
                );
                let full_json = String::from_utf8(full.encode_canonical_json()).ok()?;
                assert!(full_json.contains(r#""model":"gpt-5""#));
                assert!(full_json.contains(r#""pattern":{"id":"remediation","version":2}"#));
                assert_ne!(minimal.content_digest().ok(), full.content_digest().ok());
                Some(())
            })();
        assert_eq!(checked, Some(()));
    }

    mod encode_canonical_json {
        use super::*;

        #[test]
        fn matches_serde_json_serialization_byte_for_byte() {
            let checked = (|| -> Option<()> {
                for (with_model, with_pattern) in
                    [(false, false), (true, false), (false, true), (true, true)]
                {
                    let desc = sample_descriptor(with_model, with_pattern)?;
                    let canonical = desc.encode_canonical_json();
                    #[cfg(feature = "serde")]
                    {
                        let via_serde = serde_json::to_vec(&desc).ok()?;
                        assert_eq!(canonical, via_serde);
                        let decoded: ProducerDescriptor =
                            serde_json::from_slice(&canonical).ok()?;
                        assert_eq!(decoded, desc);
                    }
                    assert_eq!(
                        ArtifactDigest::from_bytes(&canonical).ok(),
                        desc.content_digest().ok()
                    );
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
                let desc = sample_descriptor(true, true)?;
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
        fn decodes_v0_v1_v2_and_rejects_future_versions_unknown_fields_and_malformed_json() {
            let checked = (|| -> Option<()> {
                let expected = sample_descriptor(true, true)?;
                let instr = expected.instruction_digest().as_str().to_owned();
                let v0 = format!(
                    r#"{{"provider":"codex","model":"gpt-5","instruction_digest":"{instr}","pattern":{{"id":"remediation","version":2}}}}"#
                );
                assert_eq!(ProducerDescriptor::decode_json(v0.as_bytes()), Ok(expected.clone()));

                let v1 = format!(
                    r#"{{"format_version":1,"provider":"codex","model":"gpt-5","instruction_digest":"{instr}","pattern":{{"id":"remediation","version":2}}}}"#
                );
                assert_eq!(ProducerDescriptor::decode_json(v1.as_bytes()), Ok(expected.clone()));

                let v2 = expected.encode_canonical_json();
                assert_eq!(ProducerDescriptor::decode_json(&v2), Ok(expected));

                let future = format!(
                    r#"{{"format_version":3,"provider":"codex","instruction_digest":"{instr}","future_field":true}}"#
                );
                let future_err = ProducerDescriptor::decode_json(future.as_bytes());
                assert!(matches!(
                    future_err,
                    Err(ProducerDescriptorDecodeError::UnsupportedFormatVersion(err))
                        if err.artifact() == PersistedArtifactKind::ProducerDescriptor
                            && err.found() == 3
                            && err.max_supported() == FormatVersion::CURRENT
                ));
                if let Err(err) = future_err {
                    assert!(err.to_string().contains("producer_descriptor.json"));
                }

                let unknown_field = format!(
                    r#"{{"format_version":1,"provider":"codex","instruction_digest":"{instr}","extra":1}}"#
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

        struct TamperedArtifactStore {
            digest: ArtifactDigest,
            bytes: Vec<u8>,
        }

        impl ArtifactStore for TamperedArtifactStore {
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
        fn resolves_available_and_classifies_missing_tampered_future_and_invalid_payloads() {
            let checked = (|| -> Option<()> {
                let desc = sample_descriptor(true, true)?;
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

                // Tampered bytes whose hash does not match digest fail with Invalid.
                let tampered = TamperedArtifactStore {
                    digest: digest.clone(),
                    bytes: b"tampered-bytes".to_vec(),
                };
                let tampered_lookup = ProducerDescriptor::load_from(&tampered, &digest);
                assert_eq!(
                    tampered_lookup,
                    ProducerDescriptorLookup::Unavailable(ArtifactStatus::Invalid)
                );
                assert_eq!(tampered_lookup.status(), ArtifactStatus::Invalid);

                // Validly content-addressed blob with unsupported future format_version fails closed.
                let future_bytes = br#"{"format_version":3,"provider":"codex"}"#;
                let future_digest = store.put(future_bytes).ok()?;
                let future_lookup = ProducerDescriptor::load_from(&store, &future_digest);
                assert!(matches!(
                    future_lookup,
                    ProducerDescriptorLookup::UnsupportedFormatVersion(err)
                        if err.artifact() == PersistedArtifactKind::ProducerDescriptor
                            && err.found() == 3
                ));
                assert_eq!(future_lookup.status(), ArtifactStatus::Invalid);

                // Validly content-addressed non-descriptor JSON returns InvalidPayload.
                let bad_digest = store.put(br#"{"format_version":2,"not":"descriptor"}"#).ok()?;
                let bad_lookup = ProducerDescriptor::load_from(&store, &bad_digest);
                assert!(matches!(bad_lookup, ProducerDescriptorLookup::InvalidPayload(_)));
                assert_eq!(bad_lookup.status(), ArtifactStatus::Invalid);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}
