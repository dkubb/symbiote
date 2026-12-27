//! Fail-closed `format_version` JSON object header probe for durable `Session` artifacts.

use crate::domain::{FormatVersion, PersistedArtifactKind, UnsupportedFormatVersion};

/// Classification of failures when probing `format_version` from a persisted
/// JSON object before full schema deserialization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FormatVersionProbeError {
    /// JSON object declared a numeric `format_version` strictly greater than
    /// [`FormatVersion::CURRENT`].
    Unsupported(UnsupportedFormatVersion),
    /// JSON object declared a non-integer, negative, `null`, out-of-range, or
    /// duplicate `format_version` field.
    InvalidField(String),
    /// Input bytes were not a valid JSON object.
    MalformedJson(String),
}

enum RawFormatVersionField {
    Omitted,
    Present(u64),
    Invalid(String),
}

struct FormatVersionHeaderProbe {
    raw: RawFormatVersionField,
}

impl<'de> serde::Deserialize<'de> for FormatVersionHeaderProbe {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ProbeVisitor;

        impl<'de> serde::de::Visitor<'de> for ProbeVisitor {
            type Value = FormatVersionHeaderProbe;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a versioned JSON object")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                let mut raw = RawFormatVersionField::Omitted;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "format_version" {
                        let value = map.next_value::<serde_json::Value>()?;
                        raw = match raw {
                            RawFormatVersionField::Omitted => match value {
                                serde_json::Value::Number(num) => match num.as_u64() {
                                    Some(ver) => RawFormatVersionField::Present(ver),
                                    None => RawFormatVersionField::Invalid(format!(
                                        "format_version `{num}` must be a non-negative integer"
                                    )),
                                },
                                other => RawFormatVersionField::Invalid(format!(
                                    "format_version `{other}` must be a non-negative integer"
                                )),
                            },
                            RawFormatVersionField::Present(_)
                            | RawFormatVersionField::Invalid(_) => RawFormatVersionField::Invalid(
                                "duplicate field `format_version`".to_owned(),
                            ),
                        };
                    } else {
                        let _ = map.next_value::<serde::de::IgnoredAny>()?;
                    }
                }
                Ok(FormatVersionHeaderProbe { raw })
            }
        }

        deserializer.deserialize_map(ProbeVisitor)
    }
}

/// Probe and validate the top-level `format_version` discriminator of a
/// persisted JSON object before full schema deserialization.
///
/// - Omitted `format_version` decodes explicitly as [`FormatVersion::LEGACY_V0`] (`0`).
/// - `format_version: 0` decodes as [`FormatVersion::LEGACY_V0`] (`0`).
/// - `format_version: 1` decodes as [`FormatVersion::V1`] (`1`).
/// - `format_version: 2` decodes as [`FormatVersion::V2`] (`2`).
/// - `format_version: 3` decodes as [`FormatVersion::CURRENT`] (`3`).
/// - Any integer `format_version > 3` fails closed with
///   [`FormatVersionProbeError::Unsupported`] even when unknown future fields
///   or variants are present.
/// - Non-integer, negative, `null`, or duplicate `format_version` values fail
///   closed with [`FormatVersionProbeError::InvalidField`].
///
/// # Errors
///
/// Returns [`FormatVersionProbeError`] when `bytes` is not a valid JSON object,
/// carries a malformed `format_version`, or declares an unsupported future
/// `format_version`.
pub fn probe_json_format_version(
    bytes: &[u8],
    artifact: PersistedArtifactKind,
) -> Result<FormatVersion, FormatVersionProbeError> {
    let probe: FormatVersionHeaderProbe = serde_json::from_slice(bytes)
        .map_err(|err| FormatVersionProbeError::MalformedJson(err.to_string()))?;
    let raw = match probe.raw {
        RawFormatVersionField::Omitted => None,
        RawFormatVersionField::Present(ver) => Some(ver),
        RawFormatVersionField::Invalid(msg) => {
            return Err(FormatVersionProbeError::InvalidField(msg));
        }
    };
    FormatVersion::decode_optional(artifact, raw).map_err(FormatVersionProbeError::Unsupported)
}

#[cfg(test)]
#[path = "../tests/unit/format_version.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/format_version.rs"]
mod proptests;
