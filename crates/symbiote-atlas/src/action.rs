//! Zero-token native and capability-routed LLM `Transition` payloads for `symbiote-atlas`.

use alloc::string::String;
#[cfg(feature = "serde")]
use core::fmt;
use core::num::NonZeroU32;

#[cfg(verus_keep_ghost)]
use vstd::prelude::View;

/// Maximum LLM token budget permitted on one `ModelRoute` (`2_000_000`).
pub const MAX_TOKEN_BUDGET: u32 = 2_000_000;

/// Closed set of deterministic zero-token mechanical operations executed without an LLM call.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NativeOperation {
    /// Prepare or verify a task Git worktree without LLM tokens.
    #[verin(wire = "worktree_setup")]
    WorktreeSetup,
    /// Execute deterministic formatting verification (`cargo xtask fmt-check`).
    #[verin(wire = "format_check")]
    FormatCheck,
    /// Execute deterministic linter verification (`cargo xtask lint`).
    #[verin(wire = "lint_check")]
    LintCheck,
    /// Execute deterministic unit and integration test gates (`cargo xtask test`).
    #[verin(wire = "unit_test_gate")]
    UnitTestGate,
    /// Execute deterministic repository hygiene checks (`cargo xtask verify`).
    #[verin(wire = "verify_gate")]
    VerifyGate,
    /// Execute deterministic Verus formal verification (`cargo xtask verus`).
    #[verin(wire = "verus_gate")]
    VerusGate,
    /// Rebase and integrate a verified branch onto the target branch.
    #[verin(wire = "rebase_and_integrate")]
    RebaseAndIntegrate,
    /// Record deterministic plan status updates after verification.
    #[verin(wire = "plan_status_record")]
    PlanStatusRecord,
}

/// Closed set of LLM task capability classes used for deterministic model routing.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CapabilityClass {
    /// Task planning and decomposition into bounded work units.
    #[verin(wire = "plan")]
    Plan,
    /// Code, test, proof, and specification authoring.
    #[verin(wire = "implement")]
    Implement,
    /// Independent adversarial or trailing code review.
    #[verin(wire = "review")]
    Review,
    /// Targeted defect or review-finding remediation.
    #[verin(wire = "fixup")]
    Fixup,
    /// Lightweight status compaction and handoff synthesis.
    #[verin(wire = "summarize")]
    Summarize,
}

/// Closed set of supported LLM or CLI execution provider families.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderFamily {
    /// `OpenAI` API provider family.
    #[verin(wire = "openai")]
    OpenAi,
    /// Google Gemini API provider family.
    #[verin(wire = "gemini")]
    Gemini,
    /// Anthropic API provider family.
    #[verin(wire = "anthropic")]
    Anthropic,
    /// Local Codex CLI provider family.
    #[verin(wire = "codex_cli")]
    CodexCli,
    /// Local Antigravity CLI provider family.
    #[verin(wire = "antigravity_cli")]
    AntigravityCli,
}

/// Validated model identifier paired with a [`ProviderFamily`] on a `ModelRoute`.
///
/// Trims leading and trailing ASCII whitespace on construction and permits `1`
/// to `128` ASCII bytes from `[A-Za-z0-9._:/-]`.
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=128),
    each_char(ascii_alphanumeric | '-' | '_' | '.' | ':' | '/')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelName(String);

/// Bounded positive LLM token budget in `1..=2_000_000` backed by [`NonZeroU32`].
///
/// Zero is unrepresentable in layout and `Option<TokenBudget>` uses niche
/// optimization (`size_of::<Option<TokenBudget>>() == size_of::<u32>()`).
#[verin::domain(1..=2_000_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TokenBudget(NonZeroU32);

const _: () = assert!(core::mem::size_of::<Option<TokenBudget>>() == core::mem::size_of::<u32>());

/// Bounded non-empty ASCII label identifying a `Transition` inside a `WorkflowNet`.
///
/// Trims leading and trailing ASCII whitespace on construction and permits `1`
/// to `64` ASCII bytes from `[A-Za-z0-9._:/-]`.
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=64),
    each_char(ascii_alphanumeric | '-' | '_' | '.' | ':' | '/')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StepLabel(String);

/// Deterministic zero-token mechanical `Transition` payload.
///
/// Structurally cannot hold an LLM [`ProviderFamily`], [`ModelName`], or
/// non-zero [`TokenBudget`].
#[verin::model]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NativeTransition {
    /// Bounded ASCII label identifying this native `Transition`.
    label: StepLabel,
    /// Deterministic zero-token operation executed by this `Transition`.
    operation: NativeOperation,
}

/// LLM-backed `Transition` payload carrying a [`CapabilityClass`] without a raw model identifier.
///
/// Concrete provider, model, and token-budget binding is resolved
/// deterministically through a `RoutingPolicy`.
#[verin::model]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LlmTransition {
    /// Bounded ASCII label identifying this LLM `Transition`.
    label: StepLabel,
    /// Capability class resolved deterministically through a `RoutingPolicy`.
    capability: CapabilityClass,
}

verin::verus! {
    /// Closed union classifying an atomic `WorkflowNet` `Transition` payload as
    /// either a zero-token [`NativeTransition`] or a routed [`LlmTransition`].
    #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub enum WorkflowAction {
        /// Deterministic zero-token mechanical `Transition`.
        Native(NativeTransition),
        /// Capability-routed LLM `Transition`.
        Llm(LlmTransition),
    }

    impl TokenBudget {
        /// Return the underlying raw `u32` token budget in `1..=2_000_000`.
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 2_000_000,
        {
            self.as_inner().get()
        }
    }

    impl NativeTransition {
        /// Return the upper bound on LLM tokens consumed by a [`NativeTransition`], always `0`.
        #[inline]
        #[must_use]
        pub const fn token_cost_bound(&self) -> (out: u32)
            ensures
                out == 0u32,
        {
            0
        }
    }

    impl WorkflowAction {
        /// Construct a zero-token [`WorkflowAction::Native`] payload.
        #[inline]
        #[must_use]
        pub fn native(label: StepLabel, operation: NativeOperation) -> (out: Self)
            ensures
                out matches Self::Native(tr)
                    && tr.spec_label() == label
                    && tr.spec_operation() == operation,
        {
            Self::Native(NativeTransition::new(label, operation))
        }

        /// Construct a capability-routed [`WorkflowAction::Llm`] payload.
        #[inline]
        #[must_use]
        pub fn llm(label: StepLabel, capability: CapabilityClass) -> (out: Self)
            ensures
                out matches Self::Llm(tr)
                    && tr.spec_label() == label
                    && tr.spec_capability() == capability,
        {
            Self::Llm(LlmTransition::new(label, capability))
        }

        /// Return the bounded [`StepLabel`] identifying this `Transition` payload.
        #[inline]
        #[must_use]
        pub fn label(&self) -> (out: &StepLabel)
            ensures
                match self {
                    Self::Native(tr) => *out == tr.spec_label(),
                    Self::Llm(tr) => *out == tr.spec_label(),
                },
        {
            match self {
                Self::Native(tr) => tr.label(),
                Self::Llm(tr) => tr.label(),
            }
        }

        /// Return `true` when this payload is a zero-token [`WorkflowAction::Native`].
        #[inline]
        #[must_use]
        pub const fn is_native(&self) -> (out: bool)
            ensures
                out == matches!(*self, Self::Native(_)),
        {
            matches!(self, Self::Native(_))
        }

        /// Return `true` when this payload is a routed [`WorkflowAction::Llm`].
        #[inline]
        #[must_use]
        pub const fn is_llm(&self) -> (out: bool)
            ensures
                out == matches!(*self, Self::Llm(_)),
        {
            matches!(self, Self::Llm(_))
        }

        /// Borrow the inner [`NativeTransition`] when this payload is [`WorkflowAction::Native`].
        #[inline]
        #[must_use]
        pub const fn as_native(&self) -> (out: Option<&NativeTransition>)
            ensures
                match self {
                    Self::Native(tr) => out == Some(tr),
                    Self::Llm(_) => out is None,
                },
        {
            match self {
                Self::Native(tr) => Some(tr),
                Self::Llm(_) => None,
            }
        }

        /// Borrow the inner [`LlmTransition`] when this payload is [`WorkflowAction::Llm`].
        #[inline]
        #[must_use]
        pub const fn as_llm(&self) -> (out: Option<&LlmTransition>)
            ensures
                match self {
                    Self::Native(_) => out is None,
                    Self::Llm(tr) => out == Some(tr),
                },
        {
            match self {
                Self::Native(_) => None,
                Self::Llm(tr) => Some(tr),
            }
        }
    }
}

#[cfg(feature = "schemars")]
#[derive(schemars::JsonSchema)]
#[schemars(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[expect(dead_code, reason = "variants exist to derive JsonSchema outside verin::verus!")]
enum WorkflowActionSchema {
    Native(NativeTransition),
    Llm(LlmTransition),
}

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for WorkflowAction {
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("WorkflowAction")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        <WorkflowActionSchema as schemars::JsonSchema>::json_schema(generator)
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for WorkflowAction {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        use serde::ser::SerializeMap;

        if serializer.is_human_readable() {
            let mut map = serializer.serialize_map(Some(3))?;
            match self {
                Self::Native(tr) => {
                    map.serialize_entry("kind", "native")?;
                    map.serialize_entry("label", tr.label())?;
                    map.serialize_entry("operation", tr.operation())?;
                }
                Self::Llm(tr) => {
                    map.serialize_entry("kind", "llm")?;
                    map.serialize_entry("label", tr.label())?;
                    map.serialize_entry("capability", tr.capability())?;
                }
            }
            map.end()
        } else {
            match self {
                Self::Native(tr) => {
                    serializer.serialize_newtype_variant("WorkflowAction", 0, "native", tr)
                }
                Self::Llm(tr) => {
                    serializer.serialize_newtype_variant("WorkflowAction", 1, "llm", tr)
                }
            }
        }
    }
}

#[cfg(feature = "serde")]
const MAX_SERDE_DIAGNOSTIC_BYTES: usize = 64;

#[cfg(feature = "serde")]
const WORKFLOW_ACTION_FIELDS: &[&str] = &["kind", "label", "operation", "capability"];

#[cfg(feature = "serde")]
const WORKFLOW_ACTION_VARIANTS: &[&str] = &["native", "llm"];

#[cfg(feature = "serde")]
const fn bounded_serde_label(raw: &str) -> &str {
    if raw.len() <= MAX_SERDE_DIAGNOSTIC_BYTES { raw } else { "<oversized>" }
}

#[cfg(feature = "serde")]
#[derive(Clone, Copy)]
enum ActionField {
    Kind,
    Label,
    Operation,
    Capability,
}

#[cfg(feature = "serde")]
#[derive(Clone, Copy)]
enum ActionKind {
    Native,
    Llm,
}

#[cfg(feature = "serde")]
fn next_action_field<'de, M>(map: &mut M) -> Result<Option<ActionField>, M::Error>
where
    M: serde::de::MapAccess<'de>,
{
    struct FieldSeed;

    impl<'de> serde::de::DeserializeSeed<'de> for FieldSeed {
        type Value = ActionField;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct FieldVisitor;

            impl serde::de::Visitor<'_> for FieldVisitor {
                type Value = ActionField;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str(
                        "a WorkflowAction field (`kind`, `label`, `operation`, or `capability`)",
                    )
                }

                fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    match value {
                        "kind" => Ok(ActionField::Kind),
                        "label" => Ok(ActionField::Label),
                        "operation" => Ok(ActionField::Operation),
                        "capability" => Ok(ActionField::Capability),
                        other => Err(serde::de::Error::unknown_field(
                            bounded_serde_label(other),
                            WORKFLOW_ACTION_FIELDS,
                        )),
                    }
                }
            }

            deserializer.deserialize_identifier(FieldVisitor)
        }
    }

    map.next_key_seed(FieldSeed)
}

#[cfg(feature = "serde")]
fn next_action_kind<'de, M>(map: &mut M) -> Result<ActionKind, M::Error>
where
    M: serde::de::MapAccess<'de>,
{
    struct KindSeed;

    impl<'de> serde::de::DeserializeSeed<'de> for KindSeed {
        type Value = ActionKind;

        fn deserialize<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            struct KindVisitor;

            impl serde::de::Visitor<'_> for KindVisitor {
                type Value = ActionKind;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a WorkflowAction kind (`native` or `llm`)")
                }

                fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    match value {
                        "native" => Ok(ActionKind::Native),
                        "llm" => Ok(ActionKind::Llm),
                        other => Err(serde::de::Error::unknown_variant(
                            bounded_serde_label(other),
                            WORKFLOW_ACTION_VARIANTS,
                        )),
                    }
                }
            }

            deserializer.deserialize_str(KindVisitor)
        }
    }

    map.next_value_seed(KindSeed)
}

#[cfg(feature = "serde")]
fn deserialize_workflow_action_map<'de, D>(deserializer: D) -> Result<WorkflowAction, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct WorkflowActionMapVisitor;

    impl<'de> serde::de::Visitor<'de> for WorkflowActionMapVisitor {
        type Value = WorkflowAction;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a tagged WorkflowAction object with kind `native` or `llm`")
        }

        fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
        where
            M: serde::de::MapAccess<'de>,
        {
            let mut kind: Option<ActionKind> = None;
            let mut label: Option<StepLabel> = None;
            let mut operation: Option<NativeOperation> = None;
            let mut capability: Option<CapabilityClass> = None;

            while let Some(field) = next_action_field(&mut map)? {
                match field {
                    ActionField::Kind => {
                        if kind.is_some() {
                            return Err(serde::de::Error::duplicate_field("kind"));
                        }
                        kind = Some(next_action_kind(&mut map)?);
                    }
                    ActionField::Label => {
                        if label.is_some() {
                            return Err(serde::de::Error::duplicate_field("label"));
                        }
                        label = Some(map.next_value()?);
                    }
                    ActionField::Operation => {
                        if operation.is_some() {
                            return Err(serde::de::Error::duplicate_field("operation"));
                        }
                        operation = Some(map.next_value()?);
                    }
                    ActionField::Capability => {
                        if capability.is_some() {
                            return Err(serde::de::Error::duplicate_field("capability"));
                        }
                        capability = Some(map.next_value()?);
                    }
                }
            }

            let kind = kind.ok_or_else(|| serde::de::Error::missing_field("kind"))?;
            let label = label.ok_or_else(|| serde::de::Error::missing_field("label"))?;
            match kind {
                ActionKind::Native => {
                    if capability.is_some() {
                        return Err(serde::de::Error::unknown_field(
                            "capability",
                            &["kind", "label", "operation"],
                        ));
                    }
                    let operation =
                        operation.ok_or_else(|| serde::de::Error::missing_field("operation"))?;
                    Ok(WorkflowAction::native(label, operation))
                }
                ActionKind::Llm => {
                    if operation.is_some() {
                        return Err(serde::de::Error::unknown_field(
                            "operation",
                            &["kind", "label", "capability"],
                        ));
                    }
                    let capability =
                        capability.ok_or_else(|| serde::de::Error::missing_field("capability"))?;
                    Ok(WorkflowAction::llm(label, capability))
                }
            }
        }
    }

    deserializer.deserialize_map(WorkflowActionMapVisitor)
}

#[cfg(feature = "serde")]
fn deserialize_workflow_action_enum<'de, D>(deserializer: D) -> Result<WorkflowAction, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Clone, Copy)]
    enum CompactActionVariant {
        Native,
        Llm,
    }

    impl<'de> serde::Deserialize<'de> for CompactActionVariant {
        fn deserialize<D2>(deserializer: D2) -> Result<Self, D2::Error>
        where
            D2: serde::Deserializer<'de>,
        {
            struct CompactActionVariantVisitor;

            impl serde::de::Visitor<'_> for CompactActionVariantVisitor {
                type Value = CompactActionVariant;

                fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                    f.write_str("a WorkflowAction variant (`native`/0 or `llm`/1)")
                }

                fn visit_u32<E>(self, value: u32) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    match value {
                        0 => Ok(CompactActionVariant::Native),
                        1 => Ok(CompactActionVariant::Llm),
                        other => Err(serde::de::Error::invalid_value(
                            serde::de::Unexpected::Unsigned(u64::from(other)),
                            &self,
                        )),
                    }
                }

                fn visit_str<E>(self, value: &str) -> Result<Self::Value, E>
                where
                    E: serde::de::Error,
                {
                    match value {
                        "native" => Ok(CompactActionVariant::Native),
                        "llm" => Ok(CompactActionVariant::Llm),
                        other => Err(serde::de::Error::unknown_variant(
                            bounded_serde_label(other),
                            WORKFLOW_ACTION_VARIANTS,
                        )),
                    }
                }
            }

            deserializer.deserialize_identifier(CompactActionVariantVisitor)
        }
    }

    struct WorkflowActionEnumVisitor;

    impl<'de> serde::de::Visitor<'de> for WorkflowActionEnumVisitor {
        type Value = WorkflowAction;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a compact WorkflowAction enum (`native` or `llm`)")
        }

        fn visit_enum<A>(self, data: A) -> Result<Self::Value, A::Error>
        where
            A: serde::de::EnumAccess<'de>,
        {
            use serde::de::VariantAccess;

            let (variant, access) = data.variant::<CompactActionVariant>()?;
            match variant {
                CompactActionVariant::Native => {
                    let tr = access.newtype_variant::<NativeTransition>()?;
                    Ok(WorkflowAction::Native(tr))
                }
                CompactActionVariant::Llm => {
                    let tr = access.newtype_variant::<LlmTransition>()?;
                    Ok(WorkflowAction::Llm(tr))
                }
            }
        }
    }

    deserializer.deserialize_enum(
        "WorkflowAction",
        WORKFLOW_ACTION_VARIANTS,
        WorkflowActionEnumVisitor,
    )
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for WorkflowAction {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            deserialize_workflow_action_map(deserializer)
        } else {
            deserialize_workflow_action_enum(deserializer)
        }
    }
}

#[cfg(feature = "proptest")]
impl proptest::arbitrary::Arbitrary for WorkflowAction {
    type Parameters = ();
    type Strategy = proptest::strategy::BoxedStrategy<Self>;

    fn arbitrary_with((): Self::Parameters) -> Self::Strategy {
        use proptest::prelude::*;

        prop_oneof![
            any::<NativeTransition>().prop_map(Self::Native),
            any::<LlmTransition>().prop_map(Self::Llm),
        ]
        .boxed()
    }
}

#[cfg(test)]
mod tests {
    use alloc::borrow::ToOwned;
    use alloc::string::{String, ToString};
    use core::num::NonZeroU32;
    use core::str::FromStr;

    use verin::ClosedSet;

    use super::{
        CapabilityClass, LlmTransition, MAX_TOKEN_BUDGET, ModelName, NativeOperation,
        NativeTransition, ProviderFamily, StepLabel, TokenBudget, WorkflowAction,
    };

    mod native_operation {
        use super::*;

        #[test]
        fn enforces_closed_set_wire_values_and_index_round_trips() {
            let expected = [
                (NativeOperation::WorktreeSetup, "worktree_setup"),
                (NativeOperation::FormatCheck, "format_check"),
                (NativeOperation::LintCheck, "lint_check"),
                (NativeOperation::UnitTestGate, "unit_test_gate"),
                (NativeOperation::VerifyGate, "verify_gate"),
                (NativeOperation::VerusGate, "verus_gate"),
                (NativeOperation::RebaseAndIntegrate, "rebase_and_integrate"),
                (NativeOperation::PlanStatusRecord, "plan_status_record"),
            ];
            assert_eq!(NativeOperation::members().len(), expected.len());
            for (idx, (variant, wire)) in expected.into_iter().enumerate() {
                assert_eq!(variant.as_str(), wire);
                assert_eq!(variant.to_string(), wire);
                assert_eq!(NativeOperation::parse(wire), Ok(variant));
                assert_eq!(NativeOperation::from_str(wire), Ok(variant));
                assert_eq!(variant.index(), idx);
                assert_eq!(*variant.refined_index().as_inner(), idx);
                assert_eq!(NativeOperation::verus_from_index(idx), Some(variant));
                assert_eq!(NativeOperation::verus_parse_bytes(wire.as_bytes()), Some(variant));
                assert_eq!(NativeOperation::members().get(idx).copied(), Some(variant));
            }
            assert_eq!(NativeOperation::verus_from_index(expected.len()), None);
            assert_eq!(NativeOperation::verus_parse_bytes(b"unknown_op"), None);
            assert_eq!(NativeOperation::members().get(expected.len()), None);
            assert!(NativeOperation::parse("unknown_op").is_err());
            assert!(NativeOperation::from_str("unknown_op").is_err());
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &variant in NativeOperation::members() {
                let encoded = serde_json::to_string(&variant);
                assert_eq!(
                    encoded.as_deref().ok(),
                    Some(alloc::format!("\"{}\"", variant.as_str())).as_deref()
                );
                assert_eq!(
                    encoded.ok().and_then(|raw| serde_json::from_str::<NativeOperation>(&raw).ok()),
                    Some(variant)
                );
            }
            assert!(serde_json::from_str::<NativeOperation>("\"shell_exec\"").is_err());
            assert!(serde_json::from_str::<NativeOperation>("123").is_err());
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(NativeOperation);
            assert!(schema.as_object().is_some());
        }
    }

    mod capability_class {
        use super::*;

        #[test]
        fn enforces_closed_set_wire_values_and_index_round_trips() {
            let expected = [
                (CapabilityClass::Plan, "plan"),
                (CapabilityClass::Implement, "implement"),
                (CapabilityClass::Review, "review"),
                (CapabilityClass::Fixup, "fixup"),
                (CapabilityClass::Summarize, "summarize"),
            ];
            assert_eq!(CapabilityClass::members().len(), expected.len());
            for (idx, (variant, wire)) in expected.into_iter().enumerate() {
                assert_eq!(variant.as_str(), wire);
                assert_eq!(variant.to_string(), wire);
                assert_eq!(CapabilityClass::parse(wire), Ok(variant));
                assert_eq!(CapabilityClass::from_str(wire), Ok(variant));
                assert_eq!(variant.index(), idx);
                assert_eq!(*variant.refined_index().as_inner(), idx);
                assert_eq!(CapabilityClass::verus_from_index(idx), Some(variant));
                assert_eq!(CapabilityClass::verus_parse_bytes(wire.as_bytes()), Some(variant));
                assert_eq!(CapabilityClass::members().get(idx).copied(), Some(variant));
            }
            assert_eq!(CapabilityClass::verus_from_index(expected.len()), None);
            assert_eq!(CapabilityClass::verus_parse_bytes(b"deploy"), None);
            assert_eq!(CapabilityClass::members().get(expected.len()), None);
            assert!(CapabilityClass::parse("deploy").is_err());
            assert!(CapabilityClass::from_str("deploy").is_err());
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &variant in CapabilityClass::members() {
                let encoded = serde_json::to_string(&variant);
                assert_eq!(
                    encoded.ok().and_then(|raw| serde_json::from_str::<CapabilityClass>(&raw).ok()),
                    Some(variant)
                );
            }
            assert!(serde_json::from_str::<CapabilityClass>("\"unknown\"").is_err());
            assert!(serde_json::from_str::<CapabilityClass>("123").is_err());
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(CapabilityClass);
            assert!(schema.as_object().is_some());
        }
    }

    mod provider_family {
        use super::*;

        #[test]
        fn enforces_closed_set_wire_values_and_index_round_trips() {
            let expected = [
                (ProviderFamily::OpenAi, "openai"),
                (ProviderFamily::Gemini, "gemini"),
                (ProviderFamily::Anthropic, "anthropic"),
                (ProviderFamily::CodexCli, "codex_cli"),
                (ProviderFamily::AntigravityCli, "antigravity_cli"),
            ];
            assert_eq!(ProviderFamily::members().len(), expected.len());
            for (idx, (variant, wire)) in expected.into_iter().enumerate() {
                assert_eq!(variant.as_str(), wire);
                assert_eq!(variant.to_string(), wire);
                assert_eq!(ProviderFamily::parse(wire), Ok(variant));
                assert_eq!(ProviderFamily::from_str(wire), Ok(variant));
                assert_eq!(variant.index(), idx);
                assert_eq!(*variant.refined_index().as_inner(), idx);
                assert_eq!(ProviderFamily::verus_from_index(idx), Some(variant));
                assert_eq!(ProviderFamily::verus_parse_bytes(wire.as_bytes()), Some(variant));
                assert_eq!(ProviderFamily::members().get(idx).copied(), Some(variant));
            }
            assert_eq!(ProviderFamily::verus_from_index(expected.len()), None);
            assert_eq!(ProviderFamily::verus_parse_bytes(b"local_raw"), None);
            assert_eq!(ProviderFamily::members().get(expected.len()), None);
            assert!(ProviderFamily::parse("local_raw").is_err());
            assert!(ProviderFamily::from_str("local_raw").is_err());
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_wire_values() {
            for &variant in ProviderFamily::members() {
                let encoded = serde_json::to_string(&variant);
                assert_eq!(
                    encoded.ok().and_then(|raw| serde_json::from_str::<ProviderFamily>(&raw).ok()),
                    Some(variant)
                );
            }
            assert!(serde_json::from_str::<ProviderFamily>("\"other\"").is_err());
            assert!(serde_json::from_str::<ProviderFamily>("123").is_err());
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(ProviderFamily);
            assert!(schema.as_object().is_some());
        }
    }

    mod model_name {
        use super::*;

        #[test]
        fn trims_and_enforces_ascii_charset_and_length() {
            let trimmed = ModelName::try_new("  openai/gpt-5.4:latest_1  ".to_owned());
            assert_eq!(trimmed.as_ref().map(ModelName::as_str), Ok("openai/gpt-5.4:latest_1"));
            assert_eq!(
                trimmed.as_ref().map(ToString::to_string).as_deref(),
                Ok("openai/gpt-5.4:latest_1")
            );
            assert_eq!(
                ModelName::from_str("gemini-2.5-pro").as_ref().map(ModelName::as_str),
                Ok("gemini-2.5-pro")
            );
            assert_eq!(
                ModelName::try_from("claude-sonnet-4-6").as_ref().map(ModelName::as_str),
                Ok("claude-sonnet-4-6")
            );
            let max_raw = "m".repeat(128);
            assert_eq!(
                ModelName::try_new(max_raw.clone()).as_ref().map(ModelName::as_str),
                Ok(max_raw.as_str())
            );

            assert!(ModelName::try_new(String::new()).is_err());
            assert!(ModelName::try_new("   \t\n ".to_owned()).is_err());
            assert!(ModelName::try_new("m".repeat(129)).is_err());
            assert!(ModelName::try_new("has space".to_owned()).is_err());
            assert!(ModelName::try_new("bad\nline".to_owned()).is_err());
            assert!(ModelName::try_new("bad\u{0000}nul".to_owned()).is_err());
            assert!(ModelName::try_new("caf\u{00e9}".to_owned()).is_err());
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_invalid_values() {
            let name = ModelName::try_new("  gpt-5.4  ".to_owned());
            assert_eq!(
                name.as_ref().ok().and_then(|v| serde_json::to_string(v).ok()).as_deref(),
                Some("\"gpt-5.4\"")
            );
            assert_eq!(serde_json::from_str::<ModelName>("\"  gpt-5.4  \"").ok(), name.ok());
            assert!(serde_json::from_str::<ModelName>("\"\"").is_err());
            assert!(serde_json::from_str::<ModelName>("\"has space\"").is_err());
            assert!(serde_json::from_str::<ModelName>("42").is_err());
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(ModelName);
            assert!(schema.as_object().is_some());
        }
    }

    mod token_budget {
        use super::*;

        #[test]
        fn enforces_positive_nonzero_bounds_up_to_two_million() {
            let min = TokenBudget::const_new::<1>();
            let max = TokenBudget::const_new::<2_000_000>();
            assert_eq!(min.as_u32(), 1);
            assert_eq!(max.as_u32(), MAX_TOKEN_BUDGET);
            assert_eq!(min.into_inner().get(), 1);
            assert_eq!(max.as_inner().get(), MAX_TOKEN_BUDGET);
            assert!(min < max);

            let parsed_min = NonZeroU32::new(1).and_then(|nz| TokenBudget::try_new(nz).ok());
            assert_eq!(parsed_min, Some(min));
            let parsed_max =
                NonZeroU32::new(MAX_TOKEN_BUDGET).and_then(|nz| TokenBudget::try_new(nz).ok());
            assert_eq!(parsed_max, Some(max));
            let over_max = NonZeroU32::new(MAX_TOKEN_BUDGET + 1).map(TokenBudget::try_new);
            assert!(matches!(over_max, Some(Err(_))));

            assert_eq!(TokenBudget::from_str("64000").map(TokenBudget::as_u32), Ok(64_000));
            assert!(TokenBudget::from_str("0").is_err());
            assert!(TokenBudget::from_str("2000001").is_err());
            assert!(TokenBudget::from_str("bad").is_err());
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_zero_or_oversized() {
            let budget = TokenBudget::const_new::<32_768>();
            assert_eq!(serde_json::to_string(&budget).ok().as_deref(), Some("32768"));
            assert_eq!(serde_json::from_str::<TokenBudget>("32768").ok(), Some(budget));
            assert!(serde_json::from_str::<TokenBudget>("0").is_err());
            assert!(serde_json::from_str::<TokenBudget>("2000001").is_err());
            assert!(serde_json::from_str::<TokenBudget>("\"32768\"").is_err());
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(TokenBudget);
            assert!(schema.as_object().is_some());
        }

        mod as_u32 {
            use super::*;

            #[test]
            fn returns_exact_raw_budget_value() {
                assert_eq!(TokenBudget::const_new::<1>().as_u32(), 1);
                assert_eq!(TokenBudget::const_new::<64_000>().as_u32(), 64_000);
                assert_eq!(TokenBudget::const_new::<2_000_000>().as_u32(), MAX_TOKEN_BUDGET);
            }
        }
    }

    mod step_label {
        use super::*;

        #[test]
        fn trims_and_enforces_ascii_bounds() {
            let label = StepLabel::try_new("  verify-gate_1:v1  ".to_owned());
            assert_eq!(label.as_ref().map(StepLabel::as_str), Ok("verify-gate_1:v1"));
            assert_eq!(label.as_ref().map(|v| v.as_inner().as_str()), Ok("verify-gate_1:v1"));
            assert_eq!(label.as_ref().map(ToString::to_string).as_deref(), Ok("verify-gate_1:v1"));
            assert_eq!(label.clone().map(StepLabel::into_inner).as_deref(), Ok("verify-gate_1:v1"));
            assert_eq!(
                StepLabel::from_str("lint/check").as_ref().map(StepLabel::as_str),
                Ok("lint/check")
            );
            assert_eq!(
                StepLabel::try_from("build.1").as_ref().map(StepLabel::as_str),
                Ok("build.1")
            );

            let max_raw = "s".repeat(64);
            assert_eq!(
                StepLabel::try_new(max_raw.clone()).as_ref().map(StepLabel::as_str),
                Ok(max_raw.as_str())
            );

            assert!(StepLabel::try_new(String::new()).is_err());
            assert!(StepLabel::try_new("   \r\n ".to_owned()).is_err());
            assert!(StepLabel::try_new("s".repeat(65)).is_err());
            assert!(StepLabel::try_new("bad space".to_owned()).is_err());
            assert!(StepLabel::try_new("bad\tchar".to_owned()).is_err());
            assert!(StepLabel::try_new("caf\u{00e9}".to_owned()).is_err());
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_invalid_values() {
            let label = StepLabel::try_new("format-check".to_owned());
            assert_eq!(
                label.as_ref().ok().and_then(|v| serde_json::to_string(v).ok()).as_deref(),
                Some("\"format-check\"")
            );
            assert_eq!(serde_json::from_str::<StepLabel>("\"  format-check \"").ok(), label.ok());
            assert!(serde_json::from_str::<StepLabel>("\"\"").is_err());
            assert!(serde_json::from_str::<StepLabel>("\"bad label\"").is_err());
            assert!(serde_json::from_str::<StepLabel>("123").is_err());
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(StepLabel);
            assert!(schema.as_object().is_some());
        }
    }

    mod native_transition {
        use super::*;

        #[test]
        fn exposes_label_operation_and_zero_token_cost_bound() {
            let checked = StepLabel::try_new("format-check".to_owned()).map(|label| {
                let tr = NativeTransition::new(label.clone(), NativeOperation::FormatCheck);
                assert_eq!(tr.label(), &label);
                assert_eq!(*tr.operation(), NativeOperation::FormatCheck);
                assert_eq!(tr.token_cost_bound(), 0);
                assert_eq!(tr.into_parts(), (label, NativeOperation::FormatCheck));
            });
            assert_eq!(checked, Ok(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_fields() {
            let checked = StepLabel::try_new("lint-check".to_owned()).map(|label| {
                let tr = NativeTransition::new(label, NativeOperation::LintCheck);
                let encoded = serde_json::to_string(&tr);
                assert_eq!(
                    encoded
                        .ok()
                        .and_then(|raw| serde_json::from_str::<NativeTransition>(&raw).ok()),
                    Some(tr.clone())
                );
                assert!(
                    serde_json::from_str::<NativeTransition>(
                        r#"{"label":"lint-check","operation":"lint_check","model":"gpt-5"}"#
                    )
                    .is_err()
                );
                assert!(
                    serde_json::from_str::<NativeTransition>(r#"["lint-check","lint_check"]"#)
                        .is_err()
                );
                assert!(serde_json::from_str::<NativeTransition>("123").is_err());
            });
            assert_eq!(checked, Ok(()));
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(NativeTransition);
            assert!(schema.as_object().is_some());
        }

        mod token_cost_bound {
            use super::*;

            #[test]
            fn always_returns_zero_for_native_transitions() {
                let checked = StepLabel::try_new("format-check".to_owned()).map(|label| {
                    for &op in NativeOperation::members() {
                        let tr = NativeTransition::new(label.clone(), op);
                        assert_eq!(tr.token_cost_bound(), 0);
                    }
                });
                assert_eq!(checked, Ok(()));
            }
        }
    }

    mod llm_transition {
        use super::*;

        #[test]
        fn exposes_label_and_capability() {
            let checked = StepLabel::try_new("code-review".to_owned()).map(|label| {
                let tr = LlmTransition::new(label.clone(), CapabilityClass::Review);
                assert_eq!(tr.label(), &label);
                assert_eq!(*tr.capability(), CapabilityClass::Review);
                assert_eq!(tr.into_parts(), (label, CapabilityClass::Review));
            });
            assert_eq!(checked, Ok(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_unknown_fields() {
            let checked = StepLabel::try_new("implement".to_owned()).map(|label| {
                let tr = LlmTransition::new(label, CapabilityClass::Implement);
                let encoded = serde_json::to_string(&tr);
                assert_eq!(
                    encoded.ok().and_then(|raw| serde_json::from_str::<LlmTransition>(&raw).ok()),
                    Some(tr.clone())
                );
                assert!(
                    serde_json::from_str::<LlmTransition>(
                        r#"{"label":"implement","capability":"implement","model":"gpt-5"}"#
                    )
                    .is_err()
                );
                assert!(
                    serde_json::from_str::<LlmTransition>(r#"["implement","implement"]"#).is_err()
                );
                assert!(serde_json::from_str::<LlmTransition>("123").is_err());
            });
            assert_eq!(checked, Ok(()));
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_json_schema() {
            let schema = schemars::schema_for!(LlmTransition);
            assert!(schema.as_object().is_some());
        }
    }

    mod workflow_action {
        use super::*;

        #[test]
        fn constructs_and_inspects_native_and_llm_variants() {
            let pair = StepLabel::try_new("verify-gate".to_owned())
                .ok()
                .zip(StepLabel::try_new("implement".to_owned()).ok());
            let checked = pair.map(|(native_label, llm_label)| {
                let native =
                    WorkflowAction::native(native_label.clone(), NativeOperation::VerifyGate);
                assert!(native.is_native());
                assert!(!native.is_llm());
                assert_eq!(native.label(), &native_label);
                assert_eq!(
                    native.as_native(),
                    Some(&NativeTransition::new(native_label, NativeOperation::VerifyGate))
                );
                assert_eq!(native.as_llm(), None);

                let llm = WorkflowAction::llm(llm_label.clone(), CapabilityClass::Implement);
                assert!(!llm.is_native());
                assert!(llm.is_llm());
                assert_eq!(llm.label(), &llm_label);
                assert_eq!(llm.as_native(), None);
                assert_eq!(
                    llm.as_llm(),
                    Some(&LlmTransition::new(llm_label, CapabilityClass::Implement))
                );
            });
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "serde")]
        #[test]
        fn round_trips_json_and_rejects_malformed_duplicate_and_unknown_fields() {
            let pair = StepLabel::try_new("verus-gate".to_owned())
                .ok()
                .zip(StepLabel::try_new("fixup".to_owned()).ok());
            let checked = pair.map(|(native_label, llm_label)| {
                let native = WorkflowAction::native(native_label, NativeOperation::VerusGate);
                let native_json = serde_json::to_string(&native);
                assert_eq!(
                    native_json.as_deref().ok(),
                    Some(r#"{"kind":"native","label":"verus-gate","operation":"verus_gate"}"#)
                );
                assert_eq!(
                    native_json
                        .ok()
                        .and_then(|raw| serde_json::from_str::<WorkflowAction>(&raw).ok()),
                    Some(native)
                );

                let llm = WorkflowAction::llm(llm_label, CapabilityClass::Fixup);
                let llm_json = serde_json::to_string(&llm);
                assert_eq!(
                    llm_json.as_deref().ok(),
                    Some(r#"{"kind":"llm","label":"fixup","capability":"fixup"}"#)
                );
                assert_eq!(
                    llm_json
                        .ok()
                        .and_then(|raw| serde_json::from_str::<WorkflowAction>(&raw).ok()),
                    Some(llm)
                );

                let invalid_payloads = [
                    "123",
                    r#"["native","a","format_check"]"#,
                    r#"{"label":"a","operation":"format_check"}"#,
                    r#"{"kind":"native","kind":"native","label":"a","operation":"format_check"}"#,
                    r#"{"kind":123,"label":"a","operation":"format_check"}"#,
                    r#"{"kind":"unknown","label":"a","operation":"format_check"}"#,
                    r#"{"kind":"native","operation":"format_check"}"#,
                    r#"{"kind":"native","label":"a","label":"b","operation":"format_check"}"#,
                    r#"{"kind":"native","label":"bad label","operation":"format_check"}"#,
                    r#"{"kind":"native","label":"a"}"#,
                    r#"{"kind":"native","label":"a","operation":"format_check","operation":"lint_check"}"#,
                    r#"{"kind":"native","label":"a","operation":"bogus"}"#,
                    r#"{"kind":"native","label":"a","operation":"format_check","capability":"plan"}"#,
                    r#"{"kind":"native","label":"a","operation":"format_check","model":"gpt-5"}"#,
                    r#"{"kind":"llm","label":"a"}"#,
                    r#"{"kind":"llm","label":"a","capability":"plan","capability":"review"}"#,
                    r#"{"kind":"llm","label":"a","capability":"bogus"}"#,
                    r#"{"kind":"llm","label":"a","capability":"plan","operation":"format_check"}"#,
                    r#"{"kind":"llm","label":"a","capability":"plan","token_budget":1000}"#,
                    r"{1:2}",
                ];
                for payload in invalid_payloads {
                    assert!(
                        serde_json::from_str::<WorkflowAction>(payload).is_err(),
                        "expected invalid WorkflowAction JSON to be rejected: {payload}"
                    );
                }

                let oversized_key = "k".repeat(256);
                let oversized_key_json = alloc::format!(
                    r#"{{"kind":"native","label":"a","operation":"format_check","{oversized_key}":1}}"#
                );
                let key_err = serde_json::from_str::<WorkflowAction>(&oversized_key_json)
                    .err()
                    .map(|err| err.to_string());
                assert!(key_err.as_deref().is_some_and(|msg| msg.contains("<oversized>")));
                assert!(key_err.as_deref().is_some_and(|msg| !msg.contains(&oversized_key)));

                let oversized_kind = "x".repeat(256);
                let oversized_kind_json = alloc::format!(
                    r#"{{"kind":"{oversized_kind}","label":"a","operation":"format_check"}}"#
                );
                let kind_err = serde_json::from_str::<WorkflowAction>(&oversized_kind_json)
                    .err()
                    .map(|err| err.to_string());
                assert!(kind_err.as_deref().is_some_and(|msg| msg.contains("<oversized>")));
                assert!(kind_err.as_deref().is_some_and(|msg| !msg.contains(&oversized_kind)));

                let non_string_key =
                    ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                        core::iter::once((1u32, 2u32)),
                    );
                let non_str_err =
                    <WorkflowAction as ::serde::Deserialize>::deserialize(non_string_key)
                        .err()
                        .map(|err| err.to_string());
                assert!(non_str_err.as_deref().is_some_and(|msg| msg.contains("WorkflowAction field")));
            });
            assert_eq!(checked, Some(()));
        }

        #[cfg(feature = "schemars")]
        #[test]
        fn exports_closed_json_schema() {
            let schema = schemars::schema_for!(WorkflowAction);
            assert!(schema.as_object().is_some());
        }

        mod native {
            use super::*;

            #[test]
            fn constructs_native_variant_with_label_and_operation() {
                let checked = StepLabel::try_new("verify-gate".to_owned()).map(|label| {
                    let action = WorkflowAction::native(label.clone(), NativeOperation::VerifyGate);
                    assert_eq!(
                        action,
                        WorkflowAction::Native(NativeTransition::new(
                            label,
                            NativeOperation::VerifyGate
                        ))
                    );
                });
                assert_eq!(checked, Ok(()));
            }
        }

        mod llm {
            use super::*;

            #[test]
            fn constructs_llm_variant_with_label_and_capability() {
                let checked = StepLabel::try_new("implement".to_owned()).map(|label| {
                    let action = WorkflowAction::llm(label.clone(), CapabilityClass::Implement);
                    assert_eq!(
                        action,
                        WorkflowAction::Llm(LlmTransition::new(label, CapabilityClass::Implement))
                    );
                });
                assert_eq!(checked, Ok(()));
            }
        }

        mod label {
            use super::*;

            #[test]
            fn returns_inner_step_label_for_both_variants() {
                let checked = StepLabel::try_new("fmt".to_owned())
                    .ok()
                    .zip(StepLabel::try_new("review".to_owned()).ok())
                    .map(|(n_lbl, l_lbl)| {
                        let native =
                            WorkflowAction::native(n_lbl.clone(), NativeOperation::FormatCheck);
                        let llm = WorkflowAction::llm(l_lbl.clone(), CapabilityClass::Review);
                        assert_eq!(native.label(), &n_lbl);
                        assert_eq!(llm.label(), &l_lbl);
                    });
                assert_eq!(checked, Some(()));
            }
        }

        mod is_native {
            use super::*;

            #[test]
            fn returns_true_only_for_native_variant() {
                let checked = StepLabel::try_new("step".to_owned()).map(|label| {
                    let native = WorkflowAction::native(label.clone(), NativeOperation::LintCheck);
                    let llm = WorkflowAction::llm(label, CapabilityClass::Plan);
                    assert!(native.is_native());
                    assert!(!llm.is_native());
                });
                assert_eq!(checked, Ok(()));
            }
        }

        mod is_llm {
            use super::*;

            #[test]
            fn returns_true_only_for_llm_variant() {
                let checked = StepLabel::try_new("step".to_owned()).map(|label| {
                    let native = WorkflowAction::native(label.clone(), NativeOperation::LintCheck);
                    let llm = WorkflowAction::llm(label, CapabilityClass::Plan);
                    assert!(!native.is_llm());
                    assert!(llm.is_llm());
                });
                assert_eq!(checked, Ok(()));
            }
        }

        mod as_native {
            use super::*;

            #[test]
            fn borrows_native_transition_or_returns_none_for_llm() {
                let checked = StepLabel::try_new("step".to_owned()).map(|label| {
                    let tr = NativeTransition::new(label.clone(), NativeOperation::VerusGate);
                    let native = WorkflowAction::Native(tr.clone());
                    let llm = WorkflowAction::llm(label, CapabilityClass::Fixup);
                    assert_eq!(native.as_native(), Some(&tr));
                    assert_eq!(llm.as_native(), None);
                });
                assert_eq!(checked, Ok(()));
            }
        }

        mod as_llm {
            use super::*;

            #[test]
            fn borrows_llm_transition_or_returns_none_for_native() {
                let checked = StepLabel::try_new("step".to_owned()).map(|label| {
                    let tr = LlmTransition::new(label.clone(), CapabilityClass::Summarize);
                    let llm = WorkflowAction::Llm(tr.clone());
                    let native = WorkflowAction::native(label, NativeOperation::PlanStatusRecord);
                    assert_eq!(llm.as_llm(), Some(&tr));
                    assert_eq!(native.as_llm(), None);
                });
                assert_eq!(checked, Ok(()));
            }
        }

        #[cfg(feature = "serde")]
        mod serde {
            use super::*;

            mod serialize {
                use super::*;
                use crate::compact_codec::{BinToken, encode_tokens};

                #[test]
                fn serializes_human_readable_json_and_compact_enum_variants() {
                    let pair = StepLabel::try_new("verus-gate".to_owned())
                        .ok()
                        .zip(StepLabel::try_new("fixup".to_owned()).ok());
                    let checked = pair.map(|(native_label, llm_label)| {
                        let native =
                            WorkflowAction::native(native_label, NativeOperation::VerusGate);
                        assert_eq!(
                            serde_json::to_string(&native).ok().as_deref(),
                            Some(
                                r#"{"kind":"native","label":"verus-gate","operation":"verus_gate"}"#
                            )
                        );
                        assert!(encode_tokens(&native, true, None).is_ok());
                        assert_eq!(
                            encode_tokens(&native, false, None),
                            Ok(alloc::vec![
                                BinToken::U32(0),
                                BinToken::Str("verus-gate".to_owned()),
                                BinToken::Str("verus_gate".to_owned()),
                            ])
                        );
                        for fail_step in 0..=6 {
                            assert!(encode_tokens(&native, true, Some(fail_step)).is_err());
                        }
                        for fail_step in 0..=3 {
                            assert!(encode_tokens(&native, false, Some(fail_step)).is_err());
                        }

                        let llm = WorkflowAction::llm(llm_label, CapabilityClass::Fixup);
                        assert_eq!(
                            serde_json::to_string(&llm).ok().as_deref(),
                            Some(r#"{"kind":"llm","label":"fixup","capability":"fixup"}"#)
                        );
                        assert_eq!(
                            encode_tokens(&llm, false, None),
                            Ok(alloc::vec![
                                BinToken::U32(1),
                                BinToken::Str("fixup".to_owned()),
                                BinToken::Str("fixup".to_owned()),
                            ])
                        );
                        for fail_step in 0..=6 {
                            assert!(encode_tokens(&llm, true, Some(fail_step)).is_err());
                        }
                        for fail_step in 0..=3 {
                            assert!(encode_tokens(&llm, false, Some(fail_step)).is_err());
                        }
                    });
                    assert_eq!(checked, Some(()));
                }
            }
            mod deserialize {
                use super::*;
                use crate::compact_codec::{
                    BinToken, decode_tokens, decode_tokens_with_mode, encode_tokens,
                };

                #[test]
                fn deserializes_compact_enum_variants_and_rejects_invalid_discriminators() {
                    let pair = StepLabel::try_new("verus-gate".to_owned())
                        .ok()
                        .zip(StepLabel::try_new("fixup".to_owned()).ok());
                    let checked = pair.map(|(native_label, llm_label)| {
                        let native =
                            WorkflowAction::native(native_label, NativeOperation::VerusGate);
                        let llm = WorkflowAction::llm(llm_label, CapabilityClass::Fixup);

                        for action in [&native, &llm] {
                            let tokens = encode_tokens(action, false, None).ok();
                            assert_eq!(
                                tokens.and_then(|t| decode_tokens::<WorkflowAction>(t).ok()),
                                Some(action.clone())
                            );
                        }

                        assert_eq!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::Str("native".to_owned()),
                                BinToken::Str("verus-gate".to_owned()),
                                BinToken::Str("verus_gate".to_owned()),
                            ]),
                            Ok(native)
                        );
                        assert_eq!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::Str("llm".to_owned()),
                                BinToken::Str("fixup".to_owned()),
                                BinToken::Str("fixup".to_owned()),
                            ]),
                            Ok(llm)
                        );

                        assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![BinToken::NotEnum])
                                .is_err()
                        );
                        assert!(
                            decode_tokens_with_mode::<WorkflowAction>(
                                alloc::vec![BinToken::U32(0)],
                                true,
                            )
                            .is_err()
                        );
                        assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::U32(2),
                                BinToken::Str("verus-gate".to_owned()),
                                BinToken::Str("verus_gate".to_owned()),
                            ])
                            .is_err()
                        );
                        assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::U16(0),
                                BinToken::Str("verus-gate".to_owned()),
                                BinToken::Str("verus_gate".to_owned()),
                            ])
                            .is_err()
                        );
                        assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::Str("bogus".to_owned()),
                                BinToken::Str("verus-gate".to_owned()),
                                BinToken::Str("verus_gate".to_owned()),
                            ])
                            .is_err()
                        );
                        let oversized = "x".repeat(256);
                        let oversized_compact = decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::Str(oversized),
                            BinToken::Str("verus-gate".to_owned()),
                            BinToken::Str("verus_gate".to_owned()),
                        ])
                        .err()
                        .map(|err| err.to_string());
                        assert!(
                            oversized_compact.as_deref().is_some_and(|m| m.contains("<oversized>"))
                        );
                        assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::U32(0),
                                BinToken::Str("verus-gate".to_owned()),
                                BinToken::Str("bogus".to_owned()),
                            ])
                            .is_err()
                        );
                        assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::U32(1),
                                BinToken::Str("fixup".to_owned()),
                                BinToken::Str("bogus".to_owned()),
                            ])
                            .is_err()
                        );
                    });
                    assert_eq!(checked, Some(()));
                }

                #[test]
                fn deserializes_strict_json_and_rejects_malformed_and_numeric_discriminators() {
                    let pair = StepLabel::try_new("verus-gate".to_owned())
                        .ok()
                        .zip(StepLabel::try_new("fixup".to_owned()).ok());
                    let checked = pair.map(|(native_label, llm_label)| {
                        let native =
                            WorkflowAction::native(native_label, NativeOperation::VerusGate);
                        let llm = WorkflowAction::llm(llm_label, CapabilityClass::Fixup);

                        for action in [&native, &llm] {
                            let json = serde_json::to_string(action).ok();
                            assert_eq!(
                                json.and_then(|raw| {
                                    serde_json::from_str::<WorkflowAction>(&raw).ok()
                                }),
                                Some(action.clone())
                            );
                        }

                        let invalid_json = [
                            "123",
                            r#"["native","a","format_check"]"#,
                            r#"{"label":"a","operation":"format_check"}"#,
                            r#"{"kind":0,"label":"a","operation":"format_check"}"#,
                            r#"{"kind":1,"label":"a","capability":"fixup"}"#,
                            r#"{"kind":"native","kind":"native","label":"a","operation":"format_check"}"#,
                            r#"{"kind":"unknown","label":"a","operation":"format_check"}"#,
                            r#"{"kind":"native","operation":"format_check"}"#,
                            r#"{"kind":"native","label":"a","label":"b","operation":"format_check"}"#,
                            r#"{"kind":"native","label":"bad label","operation":"format_check"}"#,
                            r#"{"kind":"native","label":"a"}"#,
                            r#"{"kind":"native","label":"a","operation":"format_check","operation":"lint_check"}"#,
                            r#"{"kind":"native","label":"a","operation":"bogus"}"#,
                            r#"{"kind":"native","label":"a","operation":"format_check","capability":"plan"}"#,
                            r#"{"kind":"native","label":"a","operation":"format_check","model":"gpt-5"}"#,
                            r#"{"kind":"llm","label":"a"}"#,
                            r#"{"kind":"llm","label":"a","capability":"plan","capability":"review"}"#,
                            r#"{"kind":"llm","label":"a","capability":"bogus"}"#,
                            r#"{"kind":"llm","label":"a","capability":"plan","operation":"format_check"}"#,
                            r#"{"kind":"llm","label":"a","capability":"plan","token_budget":1000}"#,
                        ];
                        for payload in invalid_json {
                            assert!(serde_json::from_str::<WorkflowAction>(payload).is_err());
                        }
                        let oversized = "x".repeat(256);
                        let oversized_key_json = alloc::format!(
                            r#"{{"kind":"native","label":"a","operation":"format_check","{oversized}":1}}"#
                        );
                        assert!(
                            serde_json::from_str::<WorkflowAction>(&oversized_key_json)
                                .err()
                                .map(|e| e.to_string())
                                .as_deref()
                                .is_some_and(|m| m.contains("<oversized>"))
                        );
                        let oversized_kind_json = alloc::format!(
                            r#"{{"kind":"{oversized}","label":"a","operation":"format_check"}}"#
                        );
                        assert!(
                            serde_json::from_str::<WorkflowAction>(&oversized_kind_json)
                                .err()
                                .map(|e| e.to_string())
                                .as_deref()
                                .is_some_and(|m| m.contains("<oversized>"))
                        );
                        let non_string_key =
                            ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                                core::iter::once((1u32, 2u32)),
                            );
                        assert!(
                            <WorkflowAction as ::serde::Deserialize>::deserialize(non_string_key)
                                .is_err()
                        );
                    });
                    assert_eq!(checked, Some(()));
                }
            }
        }

        #[cfg(feature = "proptest")]
        mod proptest {
            use super::*;

            mod arbitrary {
                use super::*;

                #[expect(
                    clippy::module_inception,
                    reason = "RTI mirrors proptest::arbitrary::Arbitrary::arbitrary_with as proptest::arbitrary::arbitrary::arbitrary_with"
                )]
                mod arbitrary {
                    use super::*;

                    mod arbitrary_with {
                        use ::proptest::prelude::Arbitrary;
                        use ::proptest::strategy::{Strategy, ValueTree};
                        use ::proptest::test_runner::TestRunner;

                        use super::*;

                        #[test]
                        fn generates_both_native_and_llm_actions_deterministically() {
                            let strategy = <WorkflowAction as Arbitrary>::arbitrary_with(());
                            let mut runner = TestRunner::deterministic();
                            let mut saw_native = false;
                            let mut saw_llm = false;
                            for _ in 0..32 {
                                let generated = strategy.new_tree(&mut runner).map(|tree| {
                                    let action = tree.current();
                                    assert_ne!(
                                        action.as_native().is_some(),
                                        action.as_llm().is_some()
                                    );
                                    saw_native |= action.is_native();
                                    saw_llm |= action.is_llm();
                                });
                                assert_eq!(generated, Ok(()));
                            }
                            assert!(saw_native);
                            assert!(saw_llm);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::borrow::ToOwned;
    use core::num::NonZeroU32;

    use proptest::prelude::*;
    use verin::ClosedSet;

    use super::{
        CapabilityClass, LlmTransition, MAX_TOKEN_BUDGET, ModelName, NativeOperation,
        NativeTransition, ProviderFamily, StepLabel, TokenBudget, WorkflowAction,
    };

    fn is_identifier_byte(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
    }

    mod native_operation {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..NativeOperation::members().len()) {
                let op = NativeOperation::members().get(idx).copied();
                prop_assert!(op.is_some());
                if let Some(op) = op {
                    prop_assert_eq!(op.index(), idx);
                    prop_assert_eq!(NativeOperation::parse(op.as_str()), Ok(op));
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_values_are_valid_closed_set_members(op in any::<NativeOperation>()) {
                prop_assert_eq!(NativeOperation::parse(op.as_str()), Ok(op));
            }
        }
    }

    mod capability_class {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..CapabilityClass::members().len()) {
                let cap = CapabilityClass::members().get(idx).copied();
                prop_assert!(cap.is_some());
                if let Some(cap) = cap {
                    prop_assert_eq!(cap.index(), idx);
                    prop_assert_eq!(CapabilityClass::parse(cap.as_str()), Ok(cap));
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_values_are_valid_closed_set_members(cap in any::<CapabilityClass>()) {
                prop_assert_eq!(CapabilityClass::parse(cap.as_str()), Ok(cap));
            }
        }
    }

    mod provider_family {
        use super::*;

        proptest! {
            #[test]
            fn index_and_wire_representation_round_trip(idx in 0usize..ProviderFamily::members().len()) {
                let family = ProviderFamily::members().get(idx).copied();
                prop_assert!(family.is_some());
                if let Some(family) = family {
                    prop_assert_eq!(family.index(), idx);
                    prop_assert_eq!(ProviderFamily::parse(family.as_str()), Ok(family));
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_values_are_valid_closed_set_members(family in any::<ProviderFamily>()) {
                prop_assert_eq!(ProviderFamily::parse(family.as_str()), Ok(family));
            }
        }
    }

    mod model_name {
        use super::*;

        proptest! {
            #[test]
            fn try_new_matches_trimmed_charset_and_length(raw in "[a-zA-Z0-9._:/ \\t-]{0,140}") {
                let trimmed = raw.trim_ascii().to_owned();
                let expected_ok = !trimmed.is_empty()
                    && trimmed.len() <= 128
                    && trimmed.bytes().all(is_identifier_byte);
                let result = ModelName::try_new(raw);
                prop_assert_eq!(result.is_ok(), expected_ok);
                if let Ok(name) = result {
                    prop_assert_eq!(name.as_str(), trimmed.as_str());
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_values_satisfy_model_name_bounds(name in any::<ModelName>()) {
                prop_assert!(!name.as_str().is_empty());
                prop_assert!(name.as_str().len() <= 128);
            }
        }
    }

    mod token_budget {
        use super::*;

        proptest! {
            #[test]
            fn try_new_matches_bounded_positive_range(raw in 1u32..=3_000_000u32) {
                let nz = NonZeroU32::new(raw);
                prop_assert!(nz.is_some());
                if let Some(nz) = nz {
                    let result = TokenBudget::try_new(nz);
                    prop_assert_eq!(result.is_ok(), raw <= MAX_TOKEN_BUDGET);
                    if let Ok(budget) = result {
                        prop_assert_eq!(budget.as_u32(), raw);
                    }
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_values_satisfy_positive_bounds(budget in any::<TokenBudget>()) {
                prop_assert!(budget.as_u32() >= 1);
                prop_assert!(budget.as_u32() <= MAX_TOKEN_BUDGET);
            }
        }

        mod as_u32 {
            use super::*;

            proptest! {
                #[test]
                fn returns_underlying_nonzero_value(raw in 1u32..=MAX_TOKEN_BUDGET) {
                    let budget = NonZeroU32::new(raw).and_then(|nz| TokenBudget::try_new(nz).ok());
                    prop_assert!(budget.is_some());
                    if let Some(budget) = budget {
                        prop_assert_eq!(budget.as_u32(), raw);
                        prop_assert_eq!(budget.as_u32(), budget.into_inner().get());
                    }
                }
            }
        }
    }

    mod step_label {
        use super::*;

        proptest! {
            #[test]
            fn try_new_matches_trimmed_charset_and_length(raw in "[a-zA-Z0-9._:/ \\t-]{0,76}") {
                let trimmed = raw.trim_ascii().to_owned();
                let expected_ok = !trimmed.is_empty()
                    && trimmed.len() <= 64
                    && trimmed.bytes().all(is_identifier_byte);
                let result = StepLabel::try_new(raw);
                prop_assert_eq!(result.is_ok(), expected_ok);
                if let Ok(label) = result {
                    prop_assert_eq!(label.as_str(), trimmed.as_str());
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_values_satisfy_step_label_bounds(label in any::<StepLabel>()) {
                prop_assert!(!label.as_str().is_empty());
                prop_assert!(label.as_str().len() <= 64);
            }
        }
    }

    mod native_transition {
        use super::*;

        proptest! {
            #[test]
            fn always_has_zero_token_cost_bound(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                op_idx in 0usize..NativeOperation::members().len(),
            ) {
                let built = StepLabel::try_new(raw_label).ok().zip(
                    NativeOperation::members().get(op_idx).copied(),
                );
                prop_assert!(built.is_some());
                if let Some((label, op)) = built {
                    let tr = NativeTransition::new(label, op);
                    prop_assert_eq!(tr.token_cost_bound(), 0);
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_native_transitions_have_zero_token_cost(tr in any::<NativeTransition>()) {
                prop_assert_eq!(tr.token_cost_bound(), 0);
            }
        }

        mod token_cost_bound {
            use super::*;

            proptest! {
                #[test]
                fn is_always_zero_across_labels_and_operations(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    op_idx in 0usize..NativeOperation::members().len(),
                ) {
                    let built = StepLabel::try_new(raw_label)
                        .ok()
                        .zip(NativeOperation::members().get(op_idx).copied());
                    prop_assert!(built.is_some());
                    if let Some((label, op)) = built {
                        let tr = NativeTransition::new(label, op);
                        prop_assert_eq!(tr.token_cost_bound(), 0);
                    }
                }
            }
        }
    }

    mod llm_transition {
        use super::*;

        proptest! {
            #[test]
            fn preserves_capability_round_trip(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let built = StepLabel::try_new(raw_label).ok().zip(
                    CapabilityClass::members().get(cap_idx).copied(),
                );
                prop_assert!(built.is_some());
                if let Some((label, cap)) = built {
                    let tr = LlmTransition::new(label, cap);
                    prop_assert_eq!(CapabilityClass::parse(tr.capability().as_str()), Ok(cap));
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_llm_transitions_preserve_capability(tr in any::<LlmTransition>()) {
                prop_assert_eq!(
                    CapabilityClass::parse(tr.capability().as_str()),
                    Ok(*tr.capability())
                );
            }
        }
    }

    mod workflow_action {
        use super::*;

        proptest! {
            #[test]
            fn preserves_label_and_disjoint_variant_classification(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                is_native in any::<bool>(),
                op_idx in 0usize..NativeOperation::members().len(),
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let built = StepLabel::try_new(raw_label).ok().map(|label| {
                    if is_native {
                        let op = NativeOperation::members()
                            .get(op_idx)
                            .copied()
                            .unwrap_or(NativeOperation::FormatCheck);
                        (label.clone(), WorkflowAction::native(label, op))
                    } else {
                        let cap = CapabilityClass::members()
                            .get(cap_idx)
                            .copied()
                            .unwrap_or(CapabilityClass::Implement);
                        (label.clone(), WorkflowAction::llm(label, cap))
                    }
                });
                prop_assert!(built.is_some());
                if let Some((label, action)) = built {
                    prop_assert_eq!(action.label(), &label);
                    prop_assert_eq!(action.is_native(), is_native);
                    prop_assert_eq!(action.is_llm(), !is_native);
                    prop_assert_eq!(action.as_native().is_some(), is_native);
                    prop_assert_eq!(action.as_llm().is_some(), !is_native);
                    #[cfg(feature = "serde")]
                    {
                        let encoded = serde_json::to_string(&action);
                        prop_assert_eq!(
                            encoded
                                .ok()
                                .and_then(|raw| serde_json::from_str::<WorkflowAction>(&raw).ok()),
                            Some(action)
                        );
                    }
                }
            }
        }

        #[cfg(feature = "proptest")]
        proptest! {
            #[test]
            fn arbitrary_actions_partition_into_native_or_llm(action in any::<WorkflowAction>()) {
                prop_assert_ne!(action.is_native(), action.is_llm());
            }
        }

        mod native {
            use super::*;

            proptest! {
                #[test]
                fn wraps_label_and_operation_in_native_variant(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    op_idx in 0usize..NativeOperation::members().len(),
                ) {
                    let built = StepLabel::try_new(raw_label)
                        .ok()
                        .zip(NativeOperation::members().get(op_idx).copied());
                    prop_assert!(built.is_some());
                    if let Some((label, op)) = built {
                        let action = WorkflowAction::native(label.clone(), op);
                        prop_assert_eq!(
                            action,
                            WorkflowAction::Native(NativeTransition::new(label, op))
                        );
                    }
                }
            }
        }

        mod llm {
            use super::*;

            proptest! {
                #[test]
                fn wraps_label_and_capability_in_llm_variant(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    cap_idx in 0usize..CapabilityClass::members().len(),
                ) {
                    let built = StepLabel::try_new(raw_label)
                        .ok()
                        .zip(CapabilityClass::members().get(cap_idx).copied());
                    prop_assert!(built.is_some());
                    if let Some((label, cap)) = built {
                        let action = WorkflowAction::llm(label.clone(), cap);
                        prop_assert_eq!(
                            action,
                            WorkflowAction::Llm(LlmTransition::new(label, cap))
                        );
                    }
                }
            }
        }

        mod label {
            use super::*;

            proptest! {
                #[test]
                fn preserves_label_across_both_variants(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    is_native in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                ) {
                    let built = StepLabel::try_new(raw_label).ok().map(|label| {
                        let action = if is_native {
                            WorkflowAction::native(label.clone(), NativeOperation::members()[op_idx])
                        } else {
                            WorkflowAction::llm(label.clone(), CapabilityClass::members()[cap_idx])
                        };
                        (label, action)
                    });
                    prop_assert!(built.is_some());
                    if let Some((label, action)) = built {
                        prop_assert_eq!(action.label(), &label);
                    }
                }
            }
        }

        mod is_native {
            use super::*;

            proptest! {
                #[test]
                fn matches_native_variant_membership(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    is_native in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                ) {
                    let action = StepLabel::try_new(raw_label).ok().map(|label| {
                        if is_native {
                            WorkflowAction::native(label, NativeOperation::members()[op_idx])
                        } else {
                            WorkflowAction::llm(label, CapabilityClass::members()[cap_idx])
                        }
                    });
                    prop_assert!(action.is_some());
                    if let Some(action) = action {
                        prop_assert_eq!(action.is_native(), is_native);
                    }
                }
            }
        }

        mod is_llm {
            use super::*;

            proptest! {
                #[test]
                fn matches_llm_variant_membership(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    is_llm in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                ) {
                    let action = StepLabel::try_new(raw_label).ok().map(|label| {
                        if is_llm {
                            WorkflowAction::llm(label, CapabilityClass::members()[cap_idx])
                        } else {
                            WorkflowAction::native(label, NativeOperation::members()[op_idx])
                        }
                    });
                    prop_assert!(action.is_some());
                    if let Some(action) = action {
                        prop_assert_eq!(action.is_llm(), is_llm);
                    }
                }
            }
        }

        mod as_native {
            use super::*;

            proptest! {
                #[test]
                fn returns_some_for_native_and_none_for_llm(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    is_native in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                ) {
                    let built = StepLabel::try_new(raw_label).ok().map(|label| {
                        let op = NativeOperation::members()[op_idx];
                        let cap = CapabilityClass::members()[cap_idx];
                        if is_native {
                            let expected = NativeTransition::new(label.clone(), op);
                            (Some(expected), WorkflowAction::native(label, op))
                        } else {
                            (None, WorkflowAction::llm(label, cap))
                        }
                    });
                    prop_assert!(built.is_some());
                    if let Some((expected, action)) = built {
                        prop_assert_eq!(action.as_native(), expected.as_ref());
                    }
                }
            }
        }

        mod as_llm {
            use super::*;

            proptest! {
                #[test]
                fn returns_some_for_llm_and_none_for_native(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    is_llm in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                ) {
                    let built = StepLabel::try_new(raw_label).ok().map(|label| {
                        let op = NativeOperation::members()[op_idx];
                        let cap = CapabilityClass::members()[cap_idx];
                        if is_llm {
                            let expected = LlmTransition::new(label.clone(), cap);
                            (Some(expected), WorkflowAction::llm(label, cap))
                        } else {
                            (None, WorkflowAction::native(label, op))
                        }
                    });
                    prop_assert!(built.is_some());
                    if let Some((expected, action)) = built {
                        prop_assert_eq!(action.as_llm(), expected.as_ref());
                    }
                }
            }
        }

        #[cfg(feature = "serde")]
        mod serde {
            use super::*;

            mod serialize {
                use super::*;
                use crate::compact_codec::{BinToken, encode_tokens};

                proptest! {
                    #[test]
                    fn emits_expected_json_and_compact_tokens_across_variants(
                        raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                        is_native in any::<bool>(),
                        op_idx in 0usize..NativeOperation::members().len(),
                        cap_idx in 0usize..CapabilityClass::members().len(),
                        hr_fail in 0usize..=6usize,
                        compact_fail in 0usize..=3usize,
                    ) {
                        let label = StepLabel::try_new(raw_label).ok();
                        prop_assert!(label.is_some());
                        if let Some(label) = label {
                            let label_str = label.as_str().to_owned();
                            if is_native {
                                let op = NativeOperation::members()[op_idx];
                                let action = WorkflowAction::native(label, op);
                                let json = serde_json::to_string(&action);
                                prop_assert_eq!(
                                    json.ok(),
                                    Some(alloc::format!(
                                        r#"{{"kind":"native","label":"{label_str}","operation":"{}"}}"#,
                                        op.as_str()
                                    ))
                                );
                                prop_assert_eq!(
                                    encode_tokens(&action, false, None),
                                    Ok(alloc::vec![
                                        BinToken::U32(0),
                                        BinToken::Str(label_str),
                                        BinToken::Str(op.as_str().to_owned()),
                                    ])
                                );
                                prop_assert!(encode_tokens(&action, true, Some(hr_fail)).is_err());
                                prop_assert!(encode_tokens(&action, false, Some(compact_fail)).is_err());
                            } else {
                                let cap = CapabilityClass::members()[cap_idx];
                                let action = WorkflowAction::llm(label, cap);
                                let json = serde_json::to_string(&action);
                                prop_assert_eq!(
                                    json.ok(),
                                    Some(alloc::format!(
                                        r#"{{"kind":"llm","label":"{label_str}","capability":"{}"}}"#,
                                        cap.as_str()
                                    ))
                                );
                                prop_assert_eq!(
                                    encode_tokens(&action, false, None),
                                    Ok(alloc::vec![
                                        BinToken::U32(1),
                                        BinToken::Str(label_str),
                                        BinToken::Str(cap.as_str().to_owned()),
                                    ])
                                );
                                prop_assert!(encode_tokens(&action, true, Some(hr_fail)).is_err());
                                prop_assert!(encode_tokens(&action, false, Some(compact_fail)).is_err());
                            }
                        }
                    }
                }
            }
            mod deserialize {
                use alloc::string::ToString;

                use super::*;
                use crate::compact_codec::{
                    BinToken, decode_tokens, decode_tokens_with_mode, encode_tokens,
                };

                proptest! {
                    #[test]
                    fn round_trips_json_and_compact_and_rejects_invalid_discriminators(
                        raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                        is_native in any::<bool>(),
                        op_idx in 0usize..NativeOperation::members().len(),
                        cap_idx in 0usize..CapabilityClass::members().len(),
                        bad_variant in 2u32..=100u32,
                    ) {
                        let label = StepLabel::try_new(raw_label).ok();
                        prop_assert!(label.is_some());
                        if let Some(label) = label {
                            let label_str = label.as_str().to_owned();
                            let op = NativeOperation::members()[op_idx];
                            let cap = CapabilityClass::members()[cap_idx];
                            let action = if is_native {
                                WorkflowAction::native(label, op)
                            } else {
                                WorkflowAction::llm(label, cap)
                            };

                            let json = serde_json::to_string(&action).ok();
                            prop_assert_eq!(
                                json.and_then(|raw| serde_json::from_str::<WorkflowAction>(&raw).ok()),
                                Some(action.clone())
                            );
                            let tokens = encode_tokens(&action, false, None).ok();
                            prop_assert_eq!(
                                tokens.and_then(|t| decode_tokens::<WorkflowAction>(t).ok()),
                                Some(action.clone())
                            );

                            // String variant name in compact mode round-trips too.
                            let variant_str = if is_native { "native" } else { "llm" };
                            let tail = if is_native { op.as_str() } else { cap.as_str() };
                            prop_assert_eq!(
                                decode_tokens::<WorkflowAction>(alloc::vec![
                                    BinToken::Str(variant_str.to_owned()),
                                    BinToken::Str(label_str.clone()),
                                    BinToken::Str(tail.to_owned()),
                                ]),
                                Ok(action)
                            );

                            // Out-of-range numeric variant index on complete payload fails.
                            prop_assert!(
                                decode_tokens::<WorkflowAction>(alloc::vec![
                                    BinToken::U32(bad_variant),
                                    BinToken::Str(label_str.clone()),
                                    BinToken::Str(tail.to_owned()),
                                ])
                                .is_err()
                            );
                            // Numeric discriminator on complete JSON payload fails.
                            let bad_json = if is_native {
                                alloc::format!(
                                    r#"{{"kind":0,"label":"{label_str}","operation":"{}"}}"#,
                                    op.as_str()
                                )
                            } else {
                                alloc::format!(
                                    r#"{{"kind":1,"label":"{label_str}","capability":"{}"}}"#,
                                    cap.as_str()
                                )
                            };
                            prop_assert!(serde_json::from_str::<WorkflowAction>(&bad_json).is_err());
                            prop_assert!(
                                decode_tokens::<WorkflowAction>(alloc::vec![BinToken::NotEnum])
                                    .is_err()
                            );
                            prop_assert!(
                                decode_tokens_with_mode::<WorkflowAction>(
                                    alloc::vec![BinToken::U32(0)],
                                    true,
                                )
                                .is_err()
                            );
                            prop_assert!(
                                decode_tokens::<WorkflowAction>(alloc::vec![
                                    BinToken::U16(0),
                                    BinToken::Str(label_str.clone()),
                                    BinToken::Str(tail.to_owned()),
                                ])
                                .is_err()
                            );
                            prop_assert!(
                                decode_tokens::<WorkflowAction>(alloc::vec![
                                    BinToken::Str("bogus".to_owned()),
                                    BinToken::Str(label_str),
                                    BinToken::Str(tail.to_owned()),
                                ])
                                .is_err()
                            );
                        }
                    }

                    #[test]
                    fn rejects_malformed_json_and_compact_payloads(
                        raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                        raw_label2 in "[a-zA-Z0-9._:/-]{1,64}",
                        op_idx in 0usize..NativeOperation::members().len(),
                        op2_idx in 0usize..NativeOperation::members().len(),
                        cap_idx in 0usize..CapabilityClass::members().len(),
                        cap2_idx in 0usize..CapabilityClass::members().len(),
                        extra_suffix in "[a-z0-9_]{0,60}",
                        oversized_len in 65usize..=128usize,
                    ) {
                        let op = NativeOperation::members()[op_idx].as_str();
                        let op2 = NativeOperation::members()[op2_idx].as_str();
                        let cap = CapabilityClass::members()[cap_idx].as_str();
                        let cap2 = CapabilityClass::members()[cap2_idx].as_str();
                        let short_unknown = alloc::format!("x_{extra_suffix}");
                        let exact_boundary = alloc::format!("x_{}", "a".repeat(62));
                        let oversized_unknown = "z".repeat(oversized_len);

                        // Duplicate JSON fields.
                        let dup_kind = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"native","kind":"llm","label":"{raw_label}","operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(dup_kind.as_deref().is_some_and(|m| m.contains("duplicate field")));
                        prop_assert!(dup_kind.as_deref().is_some_and(|m| m.contains("kind")));

                        let dup_label = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"native","label":"{raw_label}","label":"{raw_label2}","operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(dup_label.as_deref().is_some_and(|m| m.contains("duplicate field")));
                        prop_assert!(dup_label.as_deref().is_some_and(|m| m.contains("label")));

                        let dup_op = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"native","label":"{raw_label}","operation":"{op}","operation":"{op2}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(dup_op.as_deref().is_some_and(|m| m.contains("duplicate field")));
                        prop_assert!(dup_op.as_deref().is_some_and(|m| m.contains("operation")));

                        let dup_cap = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"llm","label":"{raw_label}","capability":"{cap}","capability":"{cap2}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(dup_cap.as_deref().is_some_and(|m| m.contains("duplicate field")));
                        prop_assert!(dup_cap.as_deref().is_some_and(|m| m.contains("capability")));

                        // Missing required JSON fields.
                        let missing_kind = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"label":"{raw_label}","operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(missing_kind.as_deref().is_some_and(|m| m.contains("missing field")));
                        prop_assert!(missing_kind.as_deref().is_some_and(|m| m.contains("kind")));

                        let missing_label = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"native","operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(missing_label.as_deref().is_some_and(|m| m.contains("missing field")));
                        prop_assert!(missing_label.as_deref().is_some_and(|m| m.contains("label")));

                        let missing_op = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"native","label":"{raw_label}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(missing_op.as_deref().is_some_and(|m| m.contains("missing field")));
                        prop_assert!(missing_op.as_deref().is_some_and(|m| m.contains("operation")));

                        let missing_cap = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"llm","label":"{raw_label}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(missing_cap.as_deref().is_some_and(|m| m.contains("missing field")));
                        prop_assert!(missing_cap.as_deref().is_some_and(|m| m.contains("capability")));

                        // Unknown and cross-variant JSON fields.
                        let unknown_short = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"native","label":"{raw_label}","operation":"{op}","{short_unknown}":true}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(unknown_short.as_deref().is_some_and(|m| m.contains("unknown field")));
                        prop_assert!(unknown_short.as_deref().is_some_and(|m| m.contains(&short_unknown)));

                        let unknown_boundary = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"native","label":"{raw_label}","operation":"{op}","{exact_boundary}":true}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(unknown_boundary.as_deref().is_some_and(|m| m.contains(&exact_boundary)));
                        prop_assert!(unknown_boundary.as_deref().is_some_and(|m| !m.contains("<oversized>")));

                        let unknown_oversized = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"native","label":"{raw_label}","operation":"{op}","{oversized_unknown}":true}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(unknown_oversized.as_deref().is_some_and(|m| m.contains("unknown field")));
                        prop_assert!(unknown_oversized.as_deref().is_some_and(|m| m.contains("<oversized>")));

                        let native_with_cap = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"native","label":"{raw_label}","operation":"{op}","capability":"{cap}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(native_with_cap.as_deref().is_some_and(|m| m.contains("unknown field")));
                        prop_assert!(native_with_cap.as_deref().is_some_and(|m| m.contains("capability")));

                        let llm_with_op = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"llm","label":"{raw_label}","capability":"{cap}","operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(llm_with_op.as_deref().is_some_and(|m| m.contains("unknown field")));
                        prop_assert!(llm_with_op.as_deref().is_some_and(|m| m.contains("operation")));

                        // Unknown kinds, invalid inner values, non-map JSON, and non-string keys.
                        let bad_kind_short = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"{short_unknown}","label":"{raw_label}","operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(bad_kind_short.as_deref().is_some_and(|m| m.contains(&short_unknown)));

                        let bad_kind_oversized = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                            r#"{{"kind":"{oversized_unknown}","label":"{raw_label}","operation":"{op}"}}"#
                        ))
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(bad_kind_oversized.as_deref().is_some_and(|m| m.contains("<oversized>")));

                        let bad_label_json = alloc::format!(
                            r#"{{"kind":"native","label":"bad label","operation":"{op}"}}"#
                        );
                        prop_assert!(
                            serde_json::from_str::<WorkflowAction>(&bad_label_json).is_err()
                        );
                        let bad_op_json = alloc::format!(
                            r#"{{"kind":"native","label":"{raw_label}","operation":"bogus"}}"#
                        );
                        prop_assert!(serde_json::from_str::<WorkflowAction>(&bad_op_json).is_err());
                        let bad_cap_json = alloc::format!(
                            r#"{{"kind":"llm","label":"{raw_label}","capability":"bogus"}}"#
                        );
                        prop_assert!(serde_json::from_str::<WorkflowAction>(&bad_cap_json).is_err());
                        prop_assert!(serde_json::from_str::<WorkflowAction>("123").is_err());

                        let non_string_key =
                            ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                                core::iter::once((1u32, 2u32)),
                            );
                        let key_err =
                            <WorkflowAction as ::serde::Deserialize>::deserialize(non_string_key)
                                .err()
                                .map(|e| e.to_string());
                        prop_assert!(
                            key_err.as_deref().is_some_and(|m| m.contains("WorkflowAction field"))
                        );

                        // Compact-mode oversized variant and malformed inner payloads.
                        let compact_oversized = decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::Str(oversized_unknown),
                            BinToken::Str(raw_label.clone()),
                            BinToken::Str(op.to_owned()),
                        ])
                        .err()
                        .map(|e| e.to_string());
                        prop_assert!(
                            compact_oversized.as_deref().is_some_and(|m| m.contains("<oversized>"))
                        );
                        prop_assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::U32(0),
                                BinToken::Str(raw_label.clone()),
                                BinToken::Str("bogus".to_owned()),
                            ])
                            .is_err()
                        );
                        prop_assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::U32(1),
                                BinToken::Str(raw_label),
                                BinToken::Str("bogus".to_owned()),
                            ])
                            .is_err()
                        );
                    }
                }
            }
        }

        #[cfg(feature = "proptest")]
        mod proptest {
            use super::*;

            mod arbitrary {
                use super::*;

                #[expect(
                    clippy::module_inception,
                    reason = "RTI mirrors proptest::arbitrary::Arbitrary::arbitrary_with as proptest::arbitrary::arbitrary::arbitrary_with"
                )]
                mod arbitrary {
                    use super::*;

                    mod arbitrary_with {
                        use super::*;

                        proptest! {
                            #![proptest_config(ProptestConfig {
                                max_local_rejects: 0,
                                ..ProptestConfig::default()
                            })]

                            #[test]
                            fn generates_valid_native_and_llm_actions_without_rejections(
                                action in <WorkflowAction as Arbitrary>::arbitrary_with(()),
                            ) {
                                prop_assert_ne!(action.as_native().is_some(), action.as_llm().is_some());
                                prop_assert!(!action.label().as_str().is_empty());
                                prop_assert!(action.label().as_str().len() <= 64);
                            }
                        }
                    }
                }
            }
        }
    }
}
