//! Scoped hierarchical `WorkflowNet` validation and queries.

use alloc::collections::{BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::fmt;

use crate::id::{GuardTag, PlaceId, TransitionId, WorkflowEndpoints};
use crate::marking::Marking;
use crate::net::{PetriNet, TransitionBody};
use crate::proofs::count_place_occurrences;

/// Rejection returned when a `WorkflowNet` violates endpoint, `Terminal`, or reachability rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkflowNetError {
    /// Entry and exit places are identical.
    SameEntryAndExit(PlaceId),
    /// Entry `PlaceId` is not declared in the underlying `PetriNet`.
    UnknownEntryPlace(PlaceId),
    /// Exit `PlaceId` is not declared in the underlying `PetriNet`.
    UnknownExitPlace(PlaceId),
    /// Entry `PlaceId` has an incoming output arc from a `Transition`.
    EntryHasIncomingArc {
        /// `TransitionId` writing to `entry`.
        transition: TransitionId,
    },
    /// Exit `PlaceId` has an outgoing input arc to a `Transition`.
    ExitHasOutgoingArc {
        /// `TransitionId` reading from `exit`.
        transition: TransitionId,
    },
    /// Two entries in `terminals` share the same `PlaceId`.
    DuplicateTerminal(PlaceId),
    /// A `Terminal` `PlaceId` is not declared in the underlying `PetriNet`.
    UnknownTerminalPlace(PlaceId),
    /// A `Terminal` `PlaceId` collides with `entry` or `exit`.
    TerminalConflictsWithEndpoint(PlaceId),
    /// A `Terminal` `PlaceId` has an outgoing input arc to a `Transition`.
    TerminalHasOutgoingArc {
        /// Conflicting `Terminal` `PlaceId`.
        place: PlaceId,
        /// `TransitionId` reading from the `Terminal`.
        transition: TransitionId,
    },
    /// A `Terminal` `PlaceId` does not have exact in-degree 1.
    TerminalInvalidInDegree {
        /// Violating `Terminal` `PlaceId`.
        place: PlaceId,
        /// Observed incoming arc count.
        in_degree: usize,
    },
    /// A declared `PlaceId` cannot be reached from `entry`.
    UnreachablePlaceFromEntry(PlaceId),
    /// A declared `PlaceId` cannot reach `exit` or any `Terminal`.
    PlaceCannotReachExitOrTerminal(PlaceId),
    /// A declared `TransitionId` cannot reach `exit` or any `Terminal`.
    TransitionCannotReachExitOrTerminal(TransitionId),
}

impl fmt::Display for WorkflowNetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SameEntryAndExit(place) => {
                write!(f, "workflow entry and exit places must differ (got {})", place.as_inner())
            }
            Self::UnknownEntryPlace(place) => {
                write!(f, "workflow entry place {} is not declared in petri net", place.as_inner())
            }
            Self::UnknownExitPlace(place) => {
                write!(f, "workflow exit place {} is not declared in petri net", place.as_inner())
            }
            Self::EntryHasIncomingArc { transition } => write!(
                f,
                "workflow entry place must remain unwritten (written by transition {})",
                transition.as_inner()
            ),
            Self::ExitHasOutgoingArc { transition } => write!(
                f,
                "workflow exit place must remain unread (read by transition {})",
                transition.as_inner()
            ),
            Self::DuplicateTerminal(place) => {
                write!(f, "workflow declares duplicate terminal place {}", place.as_inner())
            }
            Self::UnknownTerminalPlace(place) => write!(
                f,
                "workflow terminal place {} is not declared in petri net",
                place.as_inner()
            ),
            Self::TerminalConflictsWithEndpoint(place) => write!(
                f,
                "workflow terminal place {} must differ from entry and exit",
                place.as_inner()
            ),
            Self::TerminalHasOutgoingArc { place, transition } => write!(
                f,
                "workflow terminal place {} must remain unread (read by transition {})",
                place.as_inner(),
                transition.as_inner()
            ),
            Self::TerminalInvalidInDegree { place, in_degree } => write!(
                f,
                "workflow terminal place {} must have in-degree 1 (got {in_degree})",
                place.as_inner()
            ),
            Self::UnreachablePlaceFromEntry(place) => {
                write!(f, "place {} is unreachable from workflow entry", place.as_inner())
            }
            Self::PlaceCannotReachExitOrTerminal(place) => {
                write!(f, "place {} cannot reach workflow exit or any terminal", place.as_inner())
            }
            Self::TransitionCannotReachExitOrTerminal(transition) => write!(
                f,
                "transition {} cannot reach workflow exit or any terminal",
                transition.as_inner()
            ),
        }
    }
}

impl core::error::Error for WorkflowNetError {}

/// Validated `PetriNet` with one unwritten `entry`, one unread `exit`, and optional `Terminal` places.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowNet<A, G = GuardTag> {
    net: PetriNet<A, G>,
    endpoints: WorkflowEndpoints,
    terminals: Vec<PlaceId>,
}

impl<A, G> WorkflowNet<A, G> {
    /// Validate and construct a `WorkflowNet` over a validated `PetriNet`.
    ///
    /// Enforces:
    /// - `entry != exit`, both declared in `net`.
    /// - `entry` is unwritten and `exit` is unread.
    /// - Each `Terminal` is unique, declared, distinct from `entry` and `exit`,
    ///   unread, and has exact in-degree 1.
    /// - Every `Place` is reachable from `entry`, and every `Place` and
    ///   `Transition` can reach `exit` or a `Terminal`.
    ///
    /// # Errors
    ///
    /// Returns [`WorkflowNetError`] when any endpoint, `Terminal`, or
    /// reachability invariant fails.
    pub fn try_new(
        net: PetriNet<A, G>,
        entry: PlaceId,
        exit: PlaceId,
        terminals: Vec<PlaceId>,
    ) -> Result<Self, WorkflowNetError> {
        let Ok(endpoints) = WorkflowEndpoints::try_new(entry, exit) else {
            return Err(WorkflowNetError::SameEntryAndExit(entry));
        };

        if !net.has_place(entry) {
            return Err(WorkflowNetError::UnknownEntryPlace(entry));
        }
        if !net.has_place(exit) {
            return Err(WorkflowNetError::UnknownExitPlace(exit));
        }

        if let Some(writer) = net.transitions_writing(entry).next() {
            return Err(WorkflowNetError::EntryHasIncomingArc { transition: writer.id() });
        }
        if let Some(reader) = net.transitions_reading(exit).next() {
            return Err(WorkflowNetError::ExitHasOutgoingArc { transition: reader.id() });
        }

        let all_outputs: Vec<u16> = net
            .transitions()
            .iter()
            .flat_map(|t| t.outputs().iter().map(|p| *p.as_inner()))
            .collect();

        let mut terminal_set = BTreeSet::new();
        for &term in &terminals {
            if !terminal_set.insert(term) {
                return Err(WorkflowNetError::DuplicateTerminal(term));
            }
            if !net.has_place(term) {
                return Err(WorkflowNetError::UnknownTerminalPlace(term));
            }
            if term == entry || term == exit {
                return Err(WorkflowNetError::TerminalConflictsWithEndpoint(term));
            }
            if let Some(reader) = net.transitions_reading(term).next() {
                return Err(WorkflowNetError::TerminalHasOutgoingArc {
                    place: term,
                    transition: reader.id(),
                });
            }
            let in_degree = count_place_occurrences(&all_outputs, *term.as_inner());
            if in_degree != 1 {
                return Err(WorkflowNetError::TerminalInvalidInDegree { place: term, in_degree });
            }
        }

        verify_forward_reachability(&net, entry)?;
        verify_backward_reachability(&net, exit, &terminals)?;

        Ok(Self { net, endpoints, terminals })
    }

    /// Return the underlying validated `PetriNet`.
    #[must_use]
    pub const fn net(&self) -> &PetriNet<A, G> {
        &self.net
    }

    /// Return the verified `WorkflowEndpoints` pair.
    #[must_use]
    pub const fn endpoints(&self) -> WorkflowEndpoints {
        self.endpoints
    }

    /// Return the unique unwritten `entry` `PlaceId`.
    #[must_use]
    pub const fn entry(&self) -> PlaceId {
        *self.endpoints.entry()
    }

    /// Return the unique unread `exit` `PlaceId`.
    #[must_use]
    pub const fn exit(&self) -> PlaceId {
        *self.endpoints.exit()
    }

    /// Return the slice of declared `Terminal` `PlaceId`s.
    #[must_use]
    pub fn terminals(&self) -> &[PlaceId] {
        &self.terminals
    }

    /// Return `true` when `place` is declared as a `Terminal`.
    #[must_use]
    pub fn is_terminal(&self, place: PlaceId) -> bool {
        self.terminals.contains(&place)
    }

    /// Return the maximum composite nesting depth contained in this `WorkflowNet`.
    ///
    /// A flat `WorkflowNet` with only atomic transitions has depth `0`.
    #[must_use]
    pub fn composite_depth(&self) -> usize {
        let mut max_depth = 0;
        for transition in self.net.transitions() {
            if let TransitionBody::Composite(child) = transition.body() {
                max_depth = max_depth.max(child.composite_depth() + 1);
            }
        }
        max_depth
    }

    /// Construct an initial `Marking` holding one `Token` at `entry`.
    #[must_use]
    pub fn initial_marking<T>(&self, entry_token: T) -> Marking<T> {
        Marking::with_token(self.entry(), entry_token)
    }

    /// Construct a `WorkflowNet` from parts already validated by `splice`.
    pub(crate) const fn from_spliced_parts(
        net: PetriNet<A, G>,
        endpoints: WorkflowEndpoints,
        terminals: Vec<PlaceId>,
    ) -> Self {
        Self { net, endpoints, terminals }
    }
}

fn verify_forward_reachability<A, G>(
    net: &PetriNet<A, G>,
    entry: PlaceId,
) -> Result<(), WorkflowNetError> {
    let mut visited_places = BTreeSet::new();
    let mut visited_transitions = BTreeSet::new();
    let mut queue = VecDeque::new();

    let _inserted = visited_places.insert(entry);
    queue.push_back(entry);

    while let Some(place) = queue.pop_front() {
        for transition in net.transitions_reading(place) {
            if visited_transitions.insert(transition.id()) {
                for &out_place in transition.outputs() {
                    if visited_places.insert(out_place) {
                        queue.push_back(out_place);
                    }
                }
            }
        }
    }

    for &place in net.places() {
        if !visited_places.contains(&place) {
            return Err(WorkflowNetError::UnreachablePlaceFromEntry(place));
        }
    }

    Ok(())
}

fn verify_backward_reachability<A, G>(
    net: &PetriNet<A, G>,
    exit: PlaceId,
    terminals: &[PlaceId],
) -> Result<(), WorkflowNetError> {
    let mut can_finish_places = BTreeSet::new();
    let mut can_finish_transitions = BTreeSet::new();
    let mut queue = VecDeque::new();

    let _inserted = can_finish_places.insert(exit);
    queue.push_back(exit);
    for &term in terminals {
        let _term_inserted = can_finish_places.insert(term);
        queue.push_back(term);
    }

    while let Some(place) = queue.pop_front() {
        for transition in net.transitions_writing(place) {
            if can_finish_transitions.insert(transition.id()) {
                for port in transition.inputs() {
                    if can_finish_places.insert(port.place()) {
                        queue.push_back(port.place());
                    }
                }
            }
        }
    }

    for &place in net.places() {
        if !can_finish_places.contains(&place) {
            return Err(WorkflowNetError::PlaceCannotReachExitOrTerminal(place));
        }
    }

    for transition in net.transitions() {
        if !can_finish_transitions.contains(&transition.id()) {
            return Err(WorkflowNetError::TransitionCannotReachExitOrTerminal(transition.id()));
        }
    }

    Ok(())
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
struct RawWorkflowNetRef<'a, A, G> {
    net: &'a PetriNet<A, G>,
    entry: PlaceId,
    exit: PlaceId,
    terminals: &'a [PlaceId],
}

#[cfg(feature = "serde")]
impl<A, G> serde::Serialize for WorkflowNet<A, G>
where
    A: serde::Serialize,
    G: serde::Serialize,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let wire = RawWorkflowNetRef {
            net: &self.net,
            entry: self.entry(),
            exit: self.exit(),
            terminals: &self.terminals,
        };
        wire.serialize(serializer)
    }
}

#[cfg(feature = "schemars")]
#[derive(schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
#[expect(dead_code, reason = "fields exist to derive JsonSchema for WorkflowNet")]
struct RawWorkflowNet<A, G = GuardTag> {
    net: PetriNet<A, G>,
    entry: PlaceId,
    exit: PlaceId,
    terminals: Vec<PlaceId>,
}

#[cfg(feature = "serde")]
impl<'de, A, G> serde::Deserialize<'de> for WorkflowNet<A, G>
where
    A: serde::Deserialize<'de>,
    G: serde::Deserialize<'de> + Eq,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct WorkflowNetVisitor<A, G>(core::marker::PhantomData<(A, G)>);

        impl<'de, A, G> serde::de::Visitor<'de> for WorkflowNetVisitor<A, G>
        where
            A: serde::Deserialize<'de>,
            G: serde::Deserialize<'de> + Eq,
        {
            type Value = WorkflowNet<A, G>;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a JSON object representing WorkflowNet")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                const FIELDS: &[&str] = &["net", "entry", "exit", "terminals"];
                let mut net: Option<PetriNet<A, G>> = None;
                let mut entry: Option<PlaceId> = None;
                let mut exit: Option<PlaceId> = None;
                let mut terminals: Option<Vec<PlaceId>> = None;

                while let Some(key) = map.next_key::<alloc::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "net" => {
                            if net.is_some() {
                                return Err(serde::de::Error::duplicate_field("net"));
                            }
                            net = Some(map.next_value()?);
                        }
                        "entry" => {
                            if entry.is_some() {
                                return Err(serde::de::Error::duplicate_field("entry"));
                            }
                            entry = Some(map.next_value()?);
                        }
                        "exit" => {
                            if exit.is_some() {
                                return Err(serde::de::Error::duplicate_field("exit"));
                            }
                            exit = Some(map.next_value()?);
                        }
                        "terminals" => {
                            if terminals.is_some() {
                                return Err(serde::de::Error::duplicate_field("terminals"));
                            }
                            terminals = Some(map.next_value()?);
                        }
                        other => return Err(serde::de::Error::unknown_field(other, FIELDS)),
                    }
                }

                let net = net.ok_or_else(|| serde::de::Error::missing_field("net"))?;
                let entry = entry.ok_or_else(|| serde::de::Error::missing_field("entry"))?;
                let exit = exit.ok_or_else(|| serde::de::Error::missing_field("exit"))?;
                let terminals =
                    terminals.ok_or_else(|| serde::de::Error::missing_field("terminals"))?;
                WorkflowNet::try_new(net, entry, exit, terminals).map_err(serde::de::Error::custom)
            }
        }

        deserializer.deserialize_map(WorkflowNetVisitor(core::marker::PhantomData))
    }
}

#[cfg(feature = "schemars")]
impl<A, G> schemars::JsonSchema for WorkflowNet<A, G>
where
    A: schemars::JsonSchema,
    G: schemars::JsonSchema,
{
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("WorkflowNet")
    }

    fn schema_id() -> alloc::borrow::Cow<'static, str> {
        let a_id = A::schema_id();
        let g_id = G::schema_id();
        alloc::borrow::Cow::Owned(alloc::format!(
            "{}::WorkflowNet<{}:{}, {}:{}>",
            module_path!(),
            a_id.len(),
            a_id,
            g_id.len(),
            g_id
        ))
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RawWorkflowNet::<A, G>::json_schema(generator)
    }
}

#[cfg(all(test, feature = "schemars"))]
mod tests {
    use alloc::borrow::Cow;
    use alloc::string::String;
    use schemars::JsonSchema;

    use super::WorkflowNet;
    use crate::id::GuardTag;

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

    mod workflow_net {
        mod json_schema {
            mod schema_id {
                use super::super::super::*;

                #[test]
                fn delimits_action_and_guard_parameters_unambiguously() {
                    let s_id = String::schema_id();
                    let g_id = GuardTag::schema_id();
                    let id = <WorkflowNet<String, GuardTag> as JsonSchema>::schema_id();
                    assert_eq!(
                        id.as_ref(),
                        alloc::format!(
                            "symbiote_petri::workflow::WorkflowNet<{}:{s_id}, {}:{g_id}>",
                            s_id.len(),
                            g_id.len()
                        )
                    );
                    assert_ne!(
                        <WorkflowNet<PartA, PartBc> as JsonSchema>::schema_id(),
                        <WorkflowNet<PartAb, PartC> as JsonSchema>::schema_id()
                    );
                    assert_ne!(
                        <WorkflowNet<CommaLeft, PartC> as JsonSchema>::schema_id(),
                        <WorkflowNet<PartA, CommaRight> as JsonSchema>::schema_id()
                    );
                    assert_ne!(
                        <WorkflowNet<FramedLeft, PartC> as JsonSchema>::schema_id(),
                        <WorkflowNet<PartA, FramedRight> as JsonSchema>::schema_id()
                    );
                }
            }
        }
    }
}

#[cfg(all(test, feature = "schemars"))]
mod proptests {
    use alloc::borrow::Cow;
    use alloc::string::String;
    use proptest::prelude::*;
    use schemars::JsonSchema;

    use super::WorkflowNet;
    use crate::id::GuardTag;

    fn pick_workflow_net_id(action: u8, guard: u8) -> Cow<'static, str> {
        match (action % 3, guard % 3) {
            (0, 0) => <WorkflowNet<String, GuardTag> as JsonSchema>::schema_id(),
            (0, 1) => <WorkflowNet<String, u16> as JsonSchema>::schema_id(),
            (0, _) => <WorkflowNet<String, bool> as JsonSchema>::schema_id(),
            (1, 0) => <WorkflowNet<u16, GuardTag> as JsonSchema>::schema_id(),
            (1, 1) => <WorkflowNet<u16, u16> as JsonSchema>::schema_id(),
            (1, _) => <WorkflowNet<u16, bool> as JsonSchema>::schema_id(),
            (_, 0) => <WorkflowNet<bool, GuardTag> as JsonSchema>::schema_id(),
            (_, 1) => <WorkflowNet<bool, u16> as JsonSchema>::schema_id(),
            (_, _) => <WorkflowNet<bool, bool> as JsonSchema>::schema_id(),
        }
    }

    mod workflow_net {
        mod json_schema {
            mod schema_id {
                use super::super::super::*;

                proptest! {
                    #[test]
                    fn injective_across_parameter_pairs(
                        a1 in 0u8..3,
                        g1 in 0u8..3,
                        a2 in 0u8..3,
                        g2 in 0u8..3,
                    ) {
                        let id1 = pick_workflow_net_id(a1, g1);
                        let id2 = pick_workflow_net_id(a2, g2);
                        prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                        prop_assert!(id1.starts_with("symbiote_petri::workflow::WorkflowNet<"));
                        prop_assert!(id1.contains(", "));
                        prop_assert!(id1.ends_with('>'));
                    }
                }
            }
        }
    }
}
