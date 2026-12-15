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
#[path = "../tests/unit/action.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/action.rs"]
mod proptests;
