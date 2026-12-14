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
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::string::{String, ToString};
    use alloc::vec;
    use core::str::FromStr;

    #[cfg(any(feature = "serde", feature = "schemars"))]
    use symbiote_petri::GuardTag;
    use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};

    #[cfg(feature = "schemars")]
    use super::pattern_json_schema;
    #[cfg(feature = "serde")]
    use super::{MAX_PATTERN_JSON_BYTES, PatternSerializeError};
    use super::{Pattern, PatternJson};
    use crate::id::{PatternId, PatternVersion};

    mod pattern_json {
        use super::*;

        #[test]
        fn trims_and_enforces_byte_bounds() {
            let valid = PatternJson::try_new("  {}  ".to_owned());
            assert_eq!(valid.as_ref().map(PatternJson::as_str), Ok("{}"));
            assert_eq!(valid.as_ref().map(ToString::to_string).as_deref(), Ok("{}"));
            assert_eq!(PatternJson::from_str("{}").as_ref().map(PatternJson::as_str), Ok("{}"));
            assert_eq!(PatternJson::try_from("{}").as_ref().map(PatternJson::as_str), Ok("{}"));
            assert!(PatternJson::try_new(String::new()).is_err());
            assert!(PatternJson::try_new("a".to_owned()).is_err());
            assert!(PatternJson::try_new(" ".repeat(8)).is_err());
            assert!(PatternJson::try_new("a".repeat(1_048_577)).is_err());
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_oversized() {
            let payload = PatternJson::try_new("{}".to_owned());
            let encoded = payload.as_ref().ok().and_then(|p| serde_json::to_string(p).ok());
            assert_eq!(encoded.as_deref(), Some("\"{}\""));
            assert_eq!(
                encoded.as_deref().and_then(|s| serde_json::from_str::<PatternJson>(s).ok()),
                payload.ok()
            );
            assert!(serde_json::from_str::<PatternJson>("\"x\"").is_err());
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            assert!(schemars::schema_for!(PatternJson).as_object().is_some());
        }
    }

    fn sample_workflow(action: &str) -> Option<WorkflowNet<String>> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2],
            action.to_owned(),
        )
        .ok()
        .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
        .and_then(|net| WorkflowNet::try_new(net, p1, p2, vec![]).ok())
    }

    mod pattern {
        use super::*;

        #[test]
        fn exposes_accessors_and_conversions() {
            let id = PatternId::try_new("core/linear".to_owned());
            let version = PatternVersion::const_new::<3>();
            let wf = sample_workflow("plan");

            let checked = id.ok().zip(wf).map(|(pid, workflow)| {
                let pattern = Pattern::new(pid.clone(), version, workflow.clone());
                assert_eq!(pattern.id(), &pid);
                assert_eq!(pattern.version(), version);
                assert_eq!(pattern.workflow(), &workflow);

                let (out_id, out_ver, out_wf) = pattern.clone().into_parts();
                assert_eq!(out_id, pid);
                assert_eq!(out_ver, version);
                assert_eq!(out_wf, workflow);

                assert_eq!(pattern.into_workflow(), workflow);
            });
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn json_round_trip_and_validation_rejections() {
            let id = PatternId::try_new("  core/review-1  ".to_owned());
            let version = PatternVersion::const_new::<2>();
            let wf = sample_workflow("review");

            let round_trip = id.ok().zip(wf).map(|(pid, workflow)| {
                let pattern = Pattern::new(pid, version, workflow);
                let json = pattern.to_json();
                assert!(json.is_ok());
                let decoded = json.ok().and_then(|pj| Pattern::<String>::from_json(&pj).ok());
                assert_eq!(decoded, Some(pattern));
            });
            assert_eq!(round_trip, Some(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn to_json_enforces_max_bytes_and_serialize_errors() {
            use alloc::vec::Vec;
            use core::error::Error as _;

            struct FailingAction;
            impl serde::Serialize for FailingAction {
                fn serialize<S: serde::Serializer>(
                    &self,
                    _serializer: S,
                ) -> Result<S::Ok, S::Error> {
                    Err(serde::ser::Error::custom("cannot serialize action"))
                }
            }

            let checked = (|| -> Option<()> {
                let id = PatternId::try_new("demo".to_owned()).ok()?;
                let ver = PatternVersion::const_new::<1>();
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let tr = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::<GuardTag>::dependency(p1, None)],
                    vec![p2],
                    FailingAction,
                )
                .ok()?;
                let fail_wf = WorkflowNet::try_new(
                    PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?,
                    p1,
                    p2,
                    Vec::new(),
                )
                .ok()?;
                let err = Pattern::new(id.clone(), ver, fail_wf).to_json();
                assert!(matches!(err, Err(PatternSerializeError::Serialize(_))));
                if let Err(e) = err {
                    assert!(e.to_string().contains("failed to serialize pattern JSON"));
                    assert!(e.source().is_some());
                }

                let oversized_wf = sample_workflow(&"x".repeat(MAX_PATTERN_JSON_BYTES))?;
                let size_err = Pattern::new(id, ver, oversized_wf).to_json();
                assert!(matches!(
                    size_err,
                    Err(PatternSerializeError::ExceedsMaxBytes {
                        actual,
                        limit: MAX_PATTERN_JSON_BYTES,
                    }) if actual > MAX_PATTERN_JSON_BYTES
                ));
                if let Err(e) = size_err {
                    assert!(e.to_string().contains("exceeds maximum"));
                    assert!(e.source().is_none());
                }
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn to_json_round_trips_exact_cap_and_96_composite_witness() {
            use alloc::vec::Vec;

            let checked = (|| -> Option<()> {
                let id = PatternId::try_new("demo".to_owned()).ok()?;
                let ver = PatternVersion::const_new::<1>();

                // Accepted 1 MiB exact boundary document must round-trip without inflation.
                let base_pj = Pattern::new(id.clone(), ver, sample_workflow("")?).to_json().ok()?;
                let pad_len = MAX_PATTERN_JSON_BYTES - base_pj.as_str().len();
                let exact_pat =
                    Pattern::new(id.clone(), ver, sample_workflow(&"a".repeat(pad_len))?);
                let exact_pj = exact_pat.to_json().ok()?;
                assert_eq!(exact_pj.as_str().len(), MAX_PATTERN_JSON_BYTES);
                assert_eq!(Pattern::<String>::from_json(&exact_pj).ok(), Some(exact_pat));

                // Astra's 96-composite x 100-atomic witness must stay under 1 MiB and round-trip.
                let child_wf = crate::sequence(vec![1001u16; 100]).ok()?;
                let n = 96u16;
                let ps: Vec<PlaceId> =
                    (1..=n + 1).filter_map(|i| PlaceId::try_new(i).ok()).collect();
                let steps: Vec<Transition<u16>> = (1..=n)
                    .filter_map(|i| {
                        Transition::try_composite(
                            TransitionId::try_new(i).ok()?,
                            vec![InputPort::dependency(ps[usize::from(i - 1)], None)],
                            vec![ps[usize::from(i)]],
                            child_wf.clone(),
                        )
                        .ok()
                    })
                    .collect();
                let wf = WorkflowNet::try_new(
                    PetriNet::try_new(ps.clone(), steps).ok()?,
                    ps[0],
                    ps[usize::from(n)],
                    Vec::new(),
                )
                .ok()?;
                let pat = Pattern::new(id, ver, wf);
                let pj = pat.to_json().ok()?;
                assert!(!pj.as_str().contains("\"guard\":null"));
                assert!(pj.as_str().len() <= MAX_PATTERN_JSON_BYTES);
                let decoded = Pattern::<u16>::from_json(&pj).ok()?;
                assert_eq!(decoded, pat);
                assert_eq!(decoded.to_json().ok(), Some(pj));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn json_deserialization_bounds_oversized_and_non_string_field_keys() {
            let oversized_key = "k".repeat(256);
            let oversized_json = alloc::format!(r#"{{"{oversized_key}":true}}"#);
            let key_err = serde_json::from_str::<Pattern<String>>(&oversized_json)
                .err()
                .map(|err| err.to_string());
            assert!(key_err.as_deref().is_some_and(|msg| msg.contains("<oversized>")));
            assert!(key_err.as_deref().is_some_and(|msg| !msg.contains(&oversized_key)));

            let non_string_key =
                serde::de::value::MapDeserializer::<_, serde::de::value::Error>::new(
                    core::iter::once((1u32, 2u32)),
                );
            let non_str_err = <Pattern<String> as serde::Deserialize>::deserialize(non_string_key)
                .err()
                .map(|err| err.to_string());
            assert!(non_str_err.as_deref().is_some_and(|msg| msg.contains("Pattern field")));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn json_deserialization_rejects_unknown_fields_and_invalid_values() {
            // Unknown top-level field must be rejected.
            let unknown_field = r#"{
                "id": "core/review-1",
                "version": 1,
                "extra": true,
                "workflow": {
                    "net": {
                        "places": [1, 2],
                        "transitions": [{
                            "id": 1,
                            "inputs": [{"place": 1, "kind": "dependency"}],
                            "outputs": [2],
                            "body": {"Atomic": "review"}
                        }]
                    },
                    "entry": 1,
                    "exit": 2,
                    "terminals": []
                }
            }"#;
            assert!(
                PatternJson::from_str(unknown_field)
                    .is_ok_and(|pj| Pattern::<String>::from_json(&pj).is_err())
            );

            // Invalid WorkflowNet (entry == exit) must fail validation through try_new.
            let invalid_workflow = r#"{
                "id": "core/review-1",
                "version": 1,
                "workflow": {
                    "net": {
                        "places": [1, 2],
                        "transitions": [{
                            "id": 1,
                            "inputs": [{"place": 1, "kind": "dependency"}],
                            "outputs": [2],
                            "body": {"Atomic": "review"}
                        }]
                    },
                    "entry": 1,
                    "exit": 1,
                    "terminals": []
                }
            }"#;
            assert!(
                PatternJson::from_str(invalid_workflow)
                    .is_ok_and(|pj| Pattern::<String>::from_json(&pj).is_err())
            );

            // Invalid PatternId must be rejected.
            let invalid_id = r#"{
                "id": "UPPERCASE",
                "version": 1,
                "workflow": {
                    "net": {
                        "places": [1, 2],
                        "transitions": [{
                            "id": 1,
                            "inputs": [{"place": 1, "kind": "dependency"}],
                            "outputs": [2],
                            "body": {"Atomic": "review"}
                        }]
                    },
                    "entry": 1,
                    "exit": 2,
                    "terminals": []
                }
            }"#;
            assert!(
                PatternJson::from_str(invalid_id)
                    .is_ok_and(|pj| Pattern::<String>::from_json(&pj).is_err())
            );

            // Invalid PatternVersion (0) must be rejected.
            let invalid_version = r#"{
                "id": "core/review-1",
                "version": 0,
                "workflow": {
                    "net": {
                        "places": [1, 2],
                        "transitions": [{
                            "id": 1,
                            "inputs": [{"place": 1, "kind": "dependency"}],
                            "outputs": [2],
                            "body": {"Atomic": "review"}
                        }]
                    },
                    "entry": 1,
                    "exit": 2,
                    "terminals": []
                }
            }"#;
            assert!(
                PatternJson::from_str(invalid_version)
                    .is_ok_and(|pj| Pattern::<String>::from_json(&pj).is_err())
            );
        }

        #[cfg(feature = "serde")]
        #[test]
        fn json_deserialization_rejects_positional_arrays_duplicates_and_missing_fields() {
            let wf_json = r#"{"net":{"places":[1,2],"transitions":[{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":"review"}}]},"entry":1,"exit":2,"terminals":[]}"#;
            for bad in [
                alloc::format!(r#"["demo",1,{wf_json}]"#),
                alloc::format!(r#"{{"id":"a","id":"b","version":1,"workflow":{wf_json}}}"#),
                alloc::format!(r#"{{"id":"a","version":1,"version":2,"workflow":{wf_json}}}"#),
                alloc::format!(
                    r#"{{"id":"a","version":1,"workflow":{wf_json},"workflow":{wf_json}}}"#
                ),
                alloc::format!(r#"{{"version":1,"workflow":{wf_json}}}"#),
                alloc::format!(r#"{{"id":"a","workflow":{wf_json}}}"#),
                r#"{"id":"a","version":1}"#.to_owned(),
            ] {
                assert!(
                    PatternJson::from_str(&bad)
                        .is_ok_and(|pj| Pattern::<String>::from_json(&pj).is_err()),
                    "expected error decoding {bad}"
                );
            }
        }

        #[cfg(feature = "serde")]
        #[test]
        fn json_round_trip_preserves_present_nullable_guard_distinct_from_unguarded() {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let t1 = TransitionId::const_new::<1>();
            let mk = |guard: Option<Option<u8>>| {
                let tr = Transition::try_atomic(
                    t1,
                    vec![InputPort::dependency(p1, guard)],
                    vec![p2],
                    (),
                )
                .ok()?;
                let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
                let wf = WorkflowNet::try_new(net, p1, p2, vec![]).ok()?;
                let id = PatternId::try_new("test/guard".to_owned()).ok()?;
                Some(Pattern::new(id, PatternVersion::const_new::<1>(), wf))
            };

            let present_none = mk(Some(None));
            let absent = mk(None);
            assert!(present_none.is_some());
            assert!(absent.is_some());
            if let (Some(present_none), Some(absent)) = (present_none, absent) {
                assert_ne!(present_none, absent);
                let present_wire = present_none.to_json();
                let absent_wire = absent.to_json();
                assert!(present_wire.is_ok());
                assert!(absent_wire.is_ok());
                if let (Ok(pw), Ok(aw)) = (present_wire, absent_wire) {
                    assert_ne!(pw, aw);
                    assert_eq!(Pattern::<(), Option<u8>>::from_json(&pw).ok(), Some(present_none));
                    assert_eq!(Pattern::<(), Option<u8>>::from_json(&aw).ok(), Some(absent));
                }
            }
        }

        #[cfg(feature = "schemars")]
        mod json_schema {
            mod schema_id {
                use alloc::borrow::Cow;
                use alloc::string::String;
                use schemars::JsonSchema;
                use symbiote_petri::GuardTag;

                use crate::pattern::Pattern;

                struct PartA;
                impl JsonSchema for PartA {
                    fn schema_name() -> Cow<'static, str> {
                        Cow::Borrowed("PartA")
                    }
                    fn schema_id() -> Cow<'static, str> {
                        Cow::Borrowed("A")
                    }
                    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                        String::json_schema(generator)
                    }
                }

                struct PartBc;
                impl JsonSchema for PartBc {
                    fn schema_name() -> Cow<'static, str> {
                        Cow::Borrowed("PartBc")
                    }
                    fn schema_id() -> Cow<'static, str> {
                        Cow::Borrowed("BC")
                    }
                    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                        u16::json_schema(generator)
                    }
                }

                struct PartAb;
                impl JsonSchema for PartAb {
                    fn schema_name() -> Cow<'static, str> {
                        Cow::Borrowed("PartAb")
                    }
                    fn schema_id() -> Cow<'static, str> {
                        Cow::Borrowed("AB")
                    }
                    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                        u16::json_schema(generator)
                    }
                }

                struct PartC;
                impl JsonSchema for PartC {
                    fn schema_name() -> Cow<'static, str> {
                        Cow::Borrowed("PartC")
                    }
                    fn schema_id() -> Cow<'static, str> {
                        Cow::Borrowed("C")
                    }
                    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                        String::json_schema(generator)
                    }
                }

                struct CommaLeft;
                impl JsonSchema for CommaLeft {
                    fn schema_name() -> Cow<'static, str> {
                        Cow::Borrowed("CommaLeft")
                    }
                    fn schema_id() -> Cow<'static, str> {
                        Cow::Borrowed("A, B")
                    }
                    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                        String::json_schema(generator)
                    }
                }

                struct CommaRight;
                impl JsonSchema for CommaRight {
                    fn schema_name() -> Cow<'static, str> {
                        Cow::Borrowed("CommaRight")
                    }
                    fn schema_id() -> Cow<'static, str> {
                        Cow::Borrowed("B, C")
                    }
                    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                        u16::json_schema(generator)
                    }
                }

                struct FramedLeft;
                impl JsonSchema for FramedLeft {
                    fn schema_name() -> Cow<'static, str> {
                        Cow::Borrowed("FramedLeft")
                    }
                    fn schema_id() -> Cow<'static, str> {
                        Cow::Borrowed("1:A, 1:B")
                    }
                    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                        String::json_schema(generator)
                    }
                }

                struct FramedRight;
                impl JsonSchema for FramedRight {
                    fn schema_name() -> Cow<'static, str> {
                        Cow::Borrowed("FramedRight")
                    }
                    fn schema_id() -> Cow<'static, str> {
                        Cow::Borrowed("1:B, 1:C")
                    }
                    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
                        u16::json_schema(generator)
                    }
                }

                #[test]
                fn delimits_action_and_guard_parameters_unambiguously() {
                    let s_id = String::schema_id();
                    let g_id = GuardTag::schema_id();
                    let id = <Pattern<String, GuardTag> as JsonSchema>::schema_id();
                    assert_eq!(
                        id.as_ref(),
                        alloc::format!(
                            "symbiote_atlas::pattern::Pattern<{}:{s_id}, {}:{g_id}>",
                            s_id.len(),
                            g_id.len()
                        )
                    );
                    assert_ne!(
                        <Pattern<PartA, PartBc> as JsonSchema>::schema_id(),
                        <Pattern<PartAb, PartC> as JsonSchema>::schema_id()
                    );
                    assert_ne!(
                        <Pattern<CommaLeft, PartC> as JsonSchema>::schema_id(),
                        <Pattern<PartA, CommaRight> as JsonSchema>::schema_id()
                    );
                    assert_ne!(
                        <Pattern<FramedLeft, PartC> as JsonSchema>::schema_id(),
                        <Pattern<PartA, FramedRight> as JsonSchema>::schema_id()
                    );
                }
            }
        }
    }

    #[cfg(feature = "schemars")]
    mod pattern_json_schema_tests {
        use super::*;

        #[test]
        fn exports_closed_schema_with_required_properties() {
            let schema = pattern_json_schema::<String, GuardTag>();
            let value = schema.as_value();
            assert_eq!(value.get("title").and_then(serde_json::Value::as_str), Some("Pattern"));
            assert_eq!(
                value.get("additionalProperties").and_then(serde_json::Value::as_bool),
                Some(false)
            );
            let props = value.get("properties").and_then(serde_json::Value::as_object);
            assert!(props.is_some_and(|map| {
                map.contains_key("id")
                    && map.contains_key("version")
                    && map.contains_key("workflow")
            }));
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::borrow::ToOwned;

    use proptest::prelude::*;

    use super::PatternJson;

    mod pattern_json {
        use super::*;

        proptest! {
            #[test]
            fn trims_and_matches_byte_bounds(raw in "[a-z0-9{}\" :]{0,32}") {
                let trimmed = raw.trim_ascii().to_owned();
                let expected_ok = (2..=1_048_576).contains(&trimmed.len());
                let parsed = PatternJson::try_new(raw);
                prop_assert_eq!(parsed.is_ok(), expected_ok);
                if let Ok(pj) = parsed {
                    prop_assert_eq!(pj.as_str(), trimmed.as_str());
                }
            }
        }
    }

    #[cfg(any(feature = "serde", feature = "schemars"))]
    mod pattern {
        #[cfg(feature = "serde")]
        use alloc::string::String;
        #[cfg(feature = "serde")]
        use alloc::vec;

        #[cfg(feature = "serde")]
        use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};

        #[cfg(feature = "serde")]
        use super::*;
        #[cfg(feature = "serde")]
        use crate::id::{PatternId, PatternVersion};
        #[cfg(feature = "serde")]
        use crate::pattern::Pattern;

        #[cfg(feature = "serde")]
        proptest! {
            #[test]
            fn json_round_trip_preserves_pattern(
                raw_id in "[a-z0-9_/-]{1,32}",
                raw_ver in 1u16..=u16::MAX,
                action in "[a-z0-9_-]{1,24}",
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let tr = Transition::try_atomic(
                    TransitionId::const_new::<1>(),
                    vec![InputPort::dependency(p1, None)],
                    vec![p2],
                    action,
                );
                let id = PatternId::try_new(raw_id);
                let ver = PatternVersion::try_new(raw_ver);
                if let (Ok(tr), Ok(id), Ok(ver)) = (tr, id, ver)
                    && let Ok(net) = PetriNet::try_new(vec![p1, p2], vec![tr])
                    && let Ok(wf) = WorkflowNet::try_new(net, p1, p2, vec![])
                {
                    let pattern = Pattern::new(id, ver, wf);
                    let encoded = pattern.to_json();
                    prop_assert!(encoded.is_ok());
                    if let Ok(pj) = encoded {
                        let decoded = Pattern::<String>::from_json(&pj);
                        prop_assert_eq!(decoded.ok(), Some(pattern));
                    }
                }
            }
        }

        #[cfg(feature = "schemars")]
        mod json_schema {
            mod schema_id {
                use alloc::borrow::Cow;
                use alloc::string::String;
                use proptest::prelude::*;
                use schemars::JsonSchema;
                use symbiote_petri::GuardTag;

                use crate::pattern::Pattern;

                fn pick_pattern_id(action: u8, guard: u8) -> Cow<'static, str> {
                    match (action % 3, guard % 3) {
                        (0, 0) => <Pattern<String, GuardTag> as JsonSchema>::schema_id(),
                        (0, 1) => <Pattern<String, u16> as JsonSchema>::schema_id(),
                        (0, _) => <Pattern<String, bool> as JsonSchema>::schema_id(),
                        (1, 0) => <Pattern<u16, GuardTag> as JsonSchema>::schema_id(),
                        (1, 1) => <Pattern<u16, u16> as JsonSchema>::schema_id(),
                        (1, _) => <Pattern<u16, bool> as JsonSchema>::schema_id(),
                        (_, 0) => <Pattern<bool, GuardTag> as JsonSchema>::schema_id(),
                        (_, 1) => <Pattern<bool, u16> as JsonSchema>::schema_id(),
                        (_, _) => <Pattern<bool, bool> as JsonSchema>::schema_id(),
                    }
                }

                proptest! {
                    #[test]
                    fn injective_across_parameter_pairs(
                        a1 in 0u8..3,
                        g1 in 0u8..3,
                        a2 in 0u8..3,
                        g2 in 0u8..3,
                    ) {
                        let id1 = pick_pattern_id(a1, g1);
                        let id2 = pick_pattern_id(a2, g2);
                        prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                        prop_assert!(id1.starts_with("symbiote_atlas::pattern::Pattern<"));
                        prop_assert!(id1.contains(", "));
                        prop_assert!(id1.ends_with('>'));
                    }
                }
            }
        }
    }
}
