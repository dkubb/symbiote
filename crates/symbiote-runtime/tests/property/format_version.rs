mod probe_json_format_version {
    use proptest::prelude::*;

    use super::super::{FormatVersionProbeError, probe_json_format_version};
    use crate::{FormatVersion, PersistedArtifactKind};

    proptest! {
        #[test]
        fn decodes_up_to_current_version_and_rejects_every_future_version(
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
                let json = match raw {
                    None => r#"{"kind":"entry","extra_future_field":true}"#.to_owned(),
                    Some(v) => format!(r#"{{"format_version":{v},"kind":"future","extra":1}}"#),
                };
                let res = probe_json_format_version(json.as_bytes(), artifact);
                match raw {
                    None | Some(0) => prop_assert_eq!(res, Ok(FormatVersion::LEGACY_V0)),
                    Some(v) if v <= current => {
                        let Ok(ver) = res else {
                            return Err(TestCaseError::fail(format!(
                                "expected Ok for format_version {v}, got {res:?}"
                            )));
                        };
                        prop_assert_eq!(u64::from(ver.as_u8()), v);
                        if v == current {
                            prop_assert_eq!(ver, FormatVersion::CURRENT);
                        }
                    }
                    Some(future) => prop_assert!(matches!(
                        res,
                        Err(FormatVersionProbeError::Unsupported(err))
                            if err.artifact() == artifact
                                && err.found() == future
                                && err.max_supported() == FormatVersion::CURRENT
                    )),
                }
                Ok(())
            };

            check(raw)?;
            check(Some(current))?;
            check(Some(current + 1))?;
        }

        #[test]
        fn rejects_negative_and_string_format_versions_as_invalid_field(
            artifact_idx in 0usize..5,
            neg in 1i64..=10_000,
            text in "[a-z0-9]{1,8}",
        ) {
            let artifact = PersistedArtifactKind::members()[artifact_idx];
            let neg_json = format!(r#"{{"format_version":-{neg}}}"#);
            prop_assert!(matches!(
                probe_json_format_version(neg_json.as_bytes(), artifact),
                Err(FormatVersionProbeError::InvalidField(_))
            ));
            let str_json = format!(r#"{{"format_version":"{text}"}}"#);
            prop_assert!(matches!(
                probe_json_format_version(str_json.as_bytes(), artifact),
                Err(FormatVersionProbeError::InvalidField(_))
            ));
            let malformed = format!("{{{text}");
            prop_assert!(matches!(
                probe_json_format_version(malformed.as_bytes(), artifact),
                Err(FormatVersionProbeError::MalformedJson(_))
            ));
            // Non-object JSON, float version, and duplicate format_version all fail closed.
            let non_obj = probe_json_format_version(b"[1,2,3]", artifact);
            prop_assert!(matches!(non_obj, Err(FormatVersionProbeError::MalformedJson(_))));
            let float_ver = probe_json_format_version(br#"{"format_version":1.5}"#, artifact);
            prop_assert!(matches!(float_ver, Err(FormatVersionProbeError::InvalidField(_))));
            let dup_ver = probe_json_format_version(
                br#"{"format_version":1,"format_version":2}"#,
                artifact,
            );
            prop_assert!(matches!(dup_ver, Err(FormatVersionProbeError::InvalidField(_))));
            let trunc_ver = probe_json_format_version(br#"{"format_version":"#, artifact);
            prop_assert!(matches!(trunc_ver, Err(FormatVersionProbeError::MalformedJson(_))));
            let trunc_other = probe_json_format_version(br#"{"other":"#, artifact);
            prop_assert!(matches!(trunc_other, Err(FormatVersionProbeError::MalformedJson(_))));
        }
    }
}
