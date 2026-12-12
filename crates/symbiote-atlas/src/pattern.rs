//! Named, versioned, validated externalized `WorkflowNet` `Pattern` wrapper and JSON Schema export.

#[cfg(feature = "serde")]
use alloc::string::String;

use symbiote_petri::{GuardTag, WorkflowNet};

use crate::id::{PatternId, PatternVersion};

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

    /// Serialize this `Pattern` to a JSON string.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] when serializing `A` or `G` fails.
    #[cfg(feature = "serde")]
    pub fn to_json(&self) -> Result<String, serde_json::Error>
    where
        A: serde::Serialize,
        G: serde::Serialize,
    {
        serde_json::to_string(self)
    }

    /// Deserialize and validate a `Pattern` from a JSON string.
    ///
    /// Rejects unknown fields, invalid `PatternId` or `PatternVersion` values,
    /// and any `WorkflowNet` or `PetriNet` invariant violation.
    ///
    /// # Errors
    ///
    /// Returns [`serde_json::Error`] when JSON parsing or domain validation fails.
    #[cfg(feature = "serde")]
    pub fn from_json(json: &str) -> Result<Self, serde_json::Error>
    where
        A: serde::de::DeserializeOwned,
        G: serde::de::DeserializeOwned + Eq,
    {
        serde_json::from_str(json)
    }
}

#[cfg(any(feature = "serde", feature = "schemars"))]
#[cfg_attr(feature = "serde", derive(serde::Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(
        deny_unknown_fields,
        bound(deserialize = "A: serde::Deserialize<'de>, G: serde::Deserialize<'de> + Eq")
    )
)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
struct RawPattern<A, G = GuardTag> {
    id: PatternId,
    version: PatternVersion,
    workflow: WorkflowNet<A, G>,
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
        let raw = RawPattern::<A, G>::deserialize(deserializer)?;
        Ok(Self::new(raw.id, raw.version, raw.workflow))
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
    use alloc::string::String;
    use alloc::vec;

    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    use super::Pattern;
    #[cfg(feature = "schemars")]
    use super::pattern_json_schema;
    use crate::id::{PatternId, PatternVersion};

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
                let decoded = json.ok().and_then(|s| Pattern::<String>::from_json(&s).ok());
                assert_eq!(decoded, Some(pattern));
            });
            assert_eq!(round_trip, Some(()));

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
                            "inputs": [{"place": 1, "kind": "dependency", "guard": null}],
                            "outputs": [2],
                            "body": {"Atomic": "review"}
                        }]
                    },
                    "entry": 1,
                    "exit": 2,
                    "terminals": []
                }
            }"#;
            assert!(Pattern::<String>::from_json(unknown_field).is_err());

            // Invalid WorkflowNet (entry == exit) must fail validation through try_new.
            let invalid_workflow = r#"{
                "id": "core/review-1",
                "version": 1,
                "workflow": {
                    "net": {
                        "places": [1, 2],
                        "transitions": [{
                            "id": 1,
                            "inputs": [{"place": 1, "kind": "dependency", "guard": null}],
                            "outputs": [2],
                            "body": {"Atomic": "review"}
                        }]
                    },
                    "entry": 1,
                    "exit": 1,
                    "terminals": []
                }
            }"#;
            assert!(Pattern::<String>::from_json(invalid_workflow).is_err());

            // Invalid PatternId must be rejected.
            let invalid_id = r#"{
                "id": "UPPERCASE",
                "version": 1,
                "workflow": {
                    "net": {
                        "places": [1, 2],
                        "transitions": [{
                            "id": 1,
                            "inputs": [{"place": 1, "kind": "dependency", "guard": null}],
                            "outputs": [2],
                            "body": {"Atomic": "review"}
                        }]
                    },
                    "entry": 1,
                    "exit": 2,
                    "terminals": []
                }
            }"#;
            assert!(Pattern::<String>::from_json(invalid_id).is_err());

            // Invalid PatternVersion (0) must be rejected.
            let invalid_version = r#"{
                "id": "core/review-1",
                "version": 0,
                "workflow": {
                    "net": {
                        "places": [1, 2],
                        "transitions": [{
                            "id": 1,
                            "inputs": [{"place": 1, "kind": "dependency", "guard": null}],
                            "outputs": [2],
                            "body": {"Atomic": "review"}
                        }]
                    },
                    "entry": 1,
                    "exit": 2,
                    "terminals": []
                }
            }"#;
            assert!(Pattern::<String>::from_json(invalid_version).is_err());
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
    use alloc::string::String;
    use alloc::vec;

    use proptest::prelude::*;
    use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};

    use super::Pattern;
    use crate::id::{PatternId, PatternVersion};

    mod pattern {
        use super::*;

        proptest! {
            #[cfg(feature = "serde")]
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
                    if let Ok(json) = encoded {
                        let decoded = Pattern::<String>::from_json(&json);
                        prop_assert_eq!(decoded.ok(), Some(pattern));
                    }
                }
            }
        }
    }
}
