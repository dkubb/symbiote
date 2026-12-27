mod probe_json_format_version {
    use super::super::{FormatVersionProbeError, probe_json_format_version};
    use crate::{FormatVersion, PersistedArtifactKind};

    #[test]
    fn classifies_omitted_through_current_future_invalid_and_malformed_json() {
        for &artifact in &[
            PersistedArtifactKind::EventLog,
            PersistedArtifactKind::ContextLog,
            PersistedArtifactKind::ContextSnapshot,
            PersistedArtifactKind::PlanBindings,
            PersistedArtifactKind::ProducerDescriptor,
        ] {
            assert_eq!(
                probe_json_format_version(br#"{"kind":"accepted"}"#, artifact),
                Ok(FormatVersion::LEGACY_V0)
            );
            assert_eq!(
                probe_json_format_version(br#"{"format_version":0,"kind":"accepted"}"#, artifact),
                Ok(FormatVersion::LEGACY_V0)
            );
            assert_eq!(
                probe_json_format_version(br#"{"format_version":1,"kind":"accepted"}"#, artifact),
                Ok(FormatVersion::V1)
            );
            assert_eq!(
                probe_json_format_version(br#"{"format_version":2,"kind":"accepted"}"#, artifact),
                Ok(FormatVersion::V2)
            );
            assert_eq!(
                probe_json_format_version(br#"{"format_version":3,"kind":"accepted"}"#, artifact),
                Ok(FormatVersion::CURRENT)
            );

            let current = u64::from(FormatVersion::CURRENT.as_u8());
            for future in [current + 1, 99, u64::MAX] {
                let raw = format!(r#"{{"format_version":{future},"future_only":true}}"#);
                let res = probe_json_format_version(raw.as_bytes(), artifact);
                assert!(matches!(
                    res,
                    Err(FormatVersionProbeError::Unsupported(err))
                        if err.artifact() == artifact
                            && err.found() == future
                            && err.max_supported() == FormatVersion::CURRENT
                ));
            }

            for invalid in [
                br#"{"format_version":-1}"#.as_slice(),
                br#"{"format_version":1.5}"#.as_slice(),
                br#"{"format_version":null}"#.as_slice(),
                br#"{"format_version":"1"}"#.as_slice(),
                br#"{"format_version":true}"#.as_slice(),
                br#"{"format_version":[]}"#.as_slice(),
                br#"{"format_version":1,"format_version":1}"#.as_slice(),
                br#"{"format_version":null,"format_version":2}"#.as_slice(),
            ] {
                assert!(matches!(
                    probe_json_format_version(invalid, artifact),
                    Err(FormatVersionProbeError::InvalidField(_))
                ));
            }

            for malformed in [
                b"{truncated".as_slice(),
                b"[1,2]".as_slice(),
                b"42".as_slice(),
                br#"{"format_version":}"#.as_slice(),
            ] {
                assert!(matches!(
                    probe_json_format_version(malformed, artifact),
                    Err(FormatVersionProbeError::MalformedJson(_))
                ));
            }
        }
    }
}
