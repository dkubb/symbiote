//! Named, versioned, validated externalized `WorkflowNet` `Pattern` wrapper and JSON Schema export.

use alloc::string::String;
#[cfg(feature = "serde")]
use core::fmt;

use symbiote_petri::{GuardTag, WorkflowNet};

use crate::id::{PatternId, PatternVersion};

/// Maximum permitted UTF-8 byte length for a serialized [`PatternJson`] document (`1 MiB`).
pub const MAX_PATTERN_JSON_BYTES: usize = 1_048_576;

/// Bounded UTF-8 JSON document string representing a serialized [`Pattern`].
///
/// Trims leading and trailing ASCII whitespace on construction and enforces a
/// `2..=1_048_576` byte bound (`1 MiB` cap) before JSON parsing.
#[verin::domain(normalize(trim_ascii), bytes(2..=1_048_576))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PatternJson(String);

/// Error returned when serializing a [`Pattern`] into a bounded [`PatternJson`] document.
#[cfg(feature = "serde")]
#[derive(Debug)]
pub enum PatternSerializeError {
    /// Underlying JSON serialization failed.
    Serialize(serde_json::Error),
    /// Serialized UTF-8 JSON length exceeded [`MAX_PATTERN_JSON_BYTES`].
    ExceedsMaxBytes {
        /// Actual serialized UTF-8 byte length.
        actual: usize,
        /// Maximum permitted byte length ([`MAX_PATTERN_JSON_BYTES`]).
        limit: usize,
    },
}

#[cfg(feature = "serde")]
impl fmt::Display for PatternSerializeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Serialize(err) => write!(f, "failed to serialize pattern JSON: {err}"),
            Self::ExceedsMaxBytes { actual, limit } => {
                write!(f, "serialized pattern JSON of {actual} bytes exceeds maximum {limit} bytes")
            }
        }
    }
}

#[cfg(feature = "serde")]
impl core::error::Error for PatternSerializeError {
    fn source(&self) -> Option<&(dyn core::error::Error + 'static)> {
        match self {
            Self::Serialize(err) => Some(err),
            Self::ExceedsMaxBytes { .. } => None,
        }
    }
}

/// Named, versioned, validated externalized `WorkflowNet` stored in a `PatternCatalog`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Pattern<A, G = GuardTag> {
    id: PatternId,
    version: PatternVersion,
    workflow: WorkflowNet<A, G>,
}

impl<A, G> Pattern<A, G> {
    /// Construct a `Pattern` from an already-validated `PatternId`, `PatternVersion`, and `WorkflowNet`.
    #[inline]
    #[must_use]
    pub const fn new(id: PatternId, version: PatternVersion, workflow: WorkflowNet<A, G>) -> Self {
        Self { id, version, workflow }
    }

    /// Return the normalized `PatternId` identifying this `Pattern`.
    #[inline]
    #[must_use]
    pub const fn id(&self) -> &PatternId {
        &self.id
    }

    /// Return the bounded `PatternVersion` for this `Pattern`.
    #[inline]
    #[must_use]
    pub const fn version(&self) -> PatternVersion {
        self.version
    }

    /// Return the validated `WorkflowNet` carried by this `Pattern`.
    #[inline]
    #[must_use]
    pub const fn workflow(&self) -> &WorkflowNet<A, G> {
        &self.workflow
    }

    /// Consume this `Pattern` and return its validated `WorkflowNet`.
    #[inline]
    #[must_use]
    pub fn into_workflow(self) -> WorkflowNet<A, G> {
        self.workflow
    }

    /// Consume this `Pattern` and return `(id, version, workflow)`.
    #[inline]
    #[must_use]
    pub fn into_parts(self) -> (PatternId, PatternVersion, WorkflowNet<A, G>) {
        (self.id, self.version, self.workflow)
    }

    /// Serialize this `Pattern` into a bounded [`PatternJson`] document.
    ///
    /// # Errors
    ///
    /// Returns [`PatternSerializeError::Serialize`] when serializing `A` or `G` fails,
    /// or [`PatternSerializeError::ExceedsMaxBytes`] when the compact JSON exceeds
    /// [`MAX_PATTERN_JSON_BYTES`].
    #[cfg(feature = "serde")]
    pub fn to_json(&self) -> Result<PatternJson, PatternSerializeError>
    where
        A: serde::Serialize,
        G: serde::Serialize,
    {
        let json = serde_json::to_string(self).map_err(PatternSerializeError::Serialize)?;
        let actual = json.len();
        PatternJson::try_new(json).map_err(|_| PatternSerializeError::ExceedsMaxBytes {
            actual,
            limit: MAX_PATTERN_JSON_BYTES,
        })
    }

    /// Deserialize and validate a `Pattern` from a bounded [`PatternJson`] payload.
    ///
    /// Rejects unknown fields, invalid `PatternId` or `PatternVersion` values,
    /// and any `WorkflowNet` or `PetriNet` invariant violation.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] when JSON parsing or domain validation fails.
    #[cfg(feature = "serde")]
    pub fn from_json(json: &PatternJson) -> Result<Self, serde_json::Error>
    where
        A: serde::de::DeserializeOwned,
        G: serde::de::DeserializeOwned + Eq,
    {
        serde_json::from_str(json.as_str())
    }
}

#[cfg(feature = "schemars")]
#[derive(schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
#[expect(dead_code, reason = "fields exist to derive JsonSchema")]
struct RawPattern<A, G = GuardTag> {
    id: PatternId,
    version: PatternVersion,
    workflow: WorkflowNet<A, G>,
}

#[cfg(feature = "serde")]
const MAX_SERDE_DIAGNOSTIC_BYTES: usize = 64;

#[cfg(feature = "serde")]
const PATTERN_FIELDS: &[&str] = &["id", "version", "workflow"];

#[cfg(feature = "serde")]
const fn bounded_serde_label(raw: &str) -> &str {
    if raw.len() <= MAX_SERDE_DIAGNOSTIC_BYTES { raw } else { "<oversized>" }
}

#[cfg(feature = "serde")]
#[derive(Clone, Copy)]
enum PatternField {
    Id,
    Version,
    Workflow,
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for PatternField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct PatternFieldVisitor;

        impl serde::de::Visitor<'_> for PatternFieldVisitor {
            type Value = PatternField;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a Pattern field (`id`, `version`, or `workflow`)")
            }

            fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                match value {
                    "id" => Ok(PatternField::Id),
                    "version" => Ok(PatternField::Version),
                    "workflow" => Ok(PatternField::Workflow),
                    other => Err(serde::de::Error::unknown_field(
                        bounded_serde_label(other),
                        PATTERN_FIELDS,
                    )),
                }
            }
        }

        deserializer.deserialize_identifier(PatternFieldVisitor)
    }
}

#[cfg(feature = "serde")]
struct PatternVisitor<A, G>(core::marker::PhantomData<fn() -> (A, G)>);

#[cfg(feature = "serde")]
impl<'de, A, G> serde::de::Visitor<'de> for PatternVisitor<A, G>
where
    A: serde::Deserialize<'de>,
    G: serde::Deserialize<'de> + Eq,
{
    type Value = Pattern<A, G>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a Pattern JSON object")
    }

    fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
    where
        M: serde::de::MapAccess<'de>,
    {
        let mut id: Option<PatternId> = None;
        let mut version: Option<PatternVersion> = None;
        let mut workflow: Option<WorkflowNet<A, G>> = None;

        while let Some(field) = map.next_key::<PatternField>()? {
            match field {
                PatternField::Id => {
                    if id.is_some() {
                        return Err(serde::de::Error::duplicate_field("id"));
                    }
                    id = Some(map.next_value()?);
                }
                PatternField::Version => {
                    if version.is_some() {
                        return Err(serde::de::Error::duplicate_field("version"));
                    }
                    version = Some(map.next_value()?);
                }
                PatternField::Workflow => {
                    if workflow.is_some() {
                        return Err(serde::de::Error::duplicate_field("workflow"));
                    }
                    workflow = Some(map.next_value()?);
                }
            }
        }

        let id = id.ok_or_else(|| serde::de::Error::missing_field("id"))?;
        let version = version.ok_or_else(|| serde::de::Error::missing_field("version"))?;
        let workflow = workflow.ok_or_else(|| serde::de::Error::missing_field("workflow"))?;
        Ok(Pattern::new(id, version, workflow))
    }
}

#[cfg(feature = "serde")]
impl<'de, A, G> serde::Deserialize<'de> for Pattern<A, G>
where
    A: serde::Deserialize<'de>,
    G: serde::Deserialize<'de> + Eq,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(PatternVisitor(core::marker::PhantomData))
    }
}

#[cfg(feature = "schemars")]
impl<A, G> schemars::JsonSchema for Pattern<A, G>
where
    A: schemars::JsonSchema,
    G: schemars::JsonSchema,
{
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("Pattern")
    }

    fn schema_id() -> alloc::borrow::Cow<'static, str> {
        let a_id = A::schema_id();
        let g_id = G::schema_id();
        alloc::borrow::Cow::Owned(alloc::format!(
            "{}::Pattern<{}:{}, {}:{}>",
            module_path!(),
            a_id.len(),
            a_id,
            g_id.len(),
            g_id
        ))
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RawPattern::<A, G>::json_schema(generator)
    }
}

/// Export the closed JSON Schema for `Pattern<A, G>`.
///
/// The exported schema describes `id`, `version`, and the full `WorkflowNet`
/// payload with `additionalProperties: false` so structured outputs stay
/// within the validated wire grammar.
#[cfg(feature = "schemars")]
#[must_use]
pub fn pattern_json_schema<A, G>() -> schemars::Schema
where
    A: schemars::JsonSchema,
    G: schemars::JsonSchema,
{
    schemars::schema_for!(Pattern<A, G>)
}

#[cfg(test)]
#[path = "../tests/unit/pattern.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/pattern.rs"]
mod proptests;
