//! Validated `Transition` and `PetriNet` types enforcing `ConflictsResolved`.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::fmt;

use crate::id::{GuardTag, PlaceId, TransitionId};
use crate::port::InputPort;
use crate::proofs::{RawInputArc, find_conflict_arc_pair};
use crate::workflow::WorkflowNet;

/// Maximum number of `Place` entries permitted in one `PetriNet`.
pub const MAX_PLACES: usize = 1024;

/// Maximum number of `Transition` entries permitted in one `PetriNet`.
pub const MAX_TRANSITIONS: usize = 1024;

/// Maximum number of input ports permitted on one `Transition`.
pub const MAX_INPUT_PORTS: usize = 64;

/// Maximum number of output places permitted on one `Transition`.
pub const MAX_OUTPUT_PLACES: usize = 64;

/// Maximum composite `WorkflowNet` nesting depth permitted on one `Transition`.
pub const MAX_COMPOSITE_DEPTH: usize = 16;

/// Rejection returned when a `Transition` violates its structural bounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransitionError {
    /// The `Transition` declares zero input ports.
    EmptyInputs,
    /// The `Transition` declares more than `MAX_INPUT_PORTS` input ports.
    TooManyInputs {
        /// Number of supplied input ports.
        count: usize,
        /// Maximum permitted input ports.
        max: usize,
    },
    /// The `Transition` declares more than `MAX_OUTPUT_PLACES` output places.
    TooManyOutputs {
        /// Number of supplied output places.
        count: usize,
        /// Maximum permitted output places.
        max: usize,
    },
    /// Composite `WorkflowNet` nesting depth exceeds `MAX_COMPOSITE_DEPTH`.
    CompositeDepthExceeded {
        /// Resulting composite nesting depth.
        depth: usize,
        /// Maximum permitted composite nesting depth.
        max: usize,
    },
}

impl fmt::Display for TransitionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyInputs => f.write_str("transition must declare at least one input port"),
            Self::TooManyInputs { count, max } => {
                write!(f, "transition input port count {count} exceeds maximum {max}")
            }
            Self::TooManyOutputs { count, max } => {
                write!(f, "transition output place count {count} exceeds maximum {max}")
            }
            Self::CompositeDepthExceeded { depth, max } => {
                write!(f, "composite workflow nesting depth {depth} exceeds maximum {max}")
            }
        }
    }
}

impl core::error::Error for TransitionError {}

/// Body of a `Transition`, either an atomic action or a nested `WorkflowNet`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(
    feature = "serde",
    serde(bound(deserialize = "A: serde::Deserialize<'de>, G: serde::Deserialize<'de> + Eq"))
)]
pub enum TransitionBody<A, G = GuardTag> {
    /// Executable atomic `Transition` carrying a domain-defined payload.
    Atomic(A),
    /// Composite `Transition` invoking a nested validated `WorkflowNet`.
    Composite(Box<WorkflowNet<A, G>>),
}

/// Validated `Transition` declaring ordered input ports, output places, and a body.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct Transition<A, G = GuardTag> {
    id: TransitionId,
    inputs: Vec<InputPort<G>>,
    outputs: Vec<PlaceId>,
    body: TransitionBody<A, G>,
}

impl<A, G> Transition<A, G> {
    /// Validate and construct a `Transition` preserving declared input-port order.
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError`] when `inputs` is empty or exceeds
    /// [`MAX_INPUT_PORTS`], or when `outputs` exceeds [`MAX_OUTPUT_PLACES`].
    pub fn try_new(
        id: TransitionId,
        inputs: Vec<InputPort<G>>,
        outputs: Vec<PlaceId>,
        body: TransitionBody<A, G>,
    ) -> Result<Self, TransitionError> {
        if inputs.is_empty() {
            return Err(TransitionError::EmptyInputs);
        }
        if inputs.len() > MAX_INPUT_PORTS {
            return Err(TransitionError::TooManyInputs {
                count: inputs.len(),
                max: MAX_INPUT_PORTS,
            });
        }
        if outputs.len() > MAX_OUTPUT_PLACES {
            return Err(TransitionError::TooManyOutputs {
                count: outputs.len(),
                max: MAX_OUTPUT_PLACES,
            });
        }
        if let TransitionBody::Composite(child) = &body {
            let depth = child.composite_depth() + 1;
            if depth > MAX_COMPOSITE_DEPTH {
                return Err(TransitionError::CompositeDepthExceeded {
                    depth,
                    max: MAX_COMPOSITE_DEPTH,
                });
            }
        }
        Ok(Self { id, inputs, outputs, body })
    }

    /// Validate and construct an atomic `Transition`.
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError`] when port bounds are violated.
    pub fn try_atomic(
        id: TransitionId,
        inputs: Vec<InputPort<G>>,
        outputs: Vec<PlaceId>,
        action: A,
    ) -> Result<Self, TransitionError> {
        Self::try_new(id, inputs, outputs, TransitionBody::Atomic(action))
    }

    /// Validate and construct a composite `Transition` wrapping a child `WorkflowNet`.
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError`] when port bounds are violated.
    pub fn try_composite(
        id: TransitionId,
        inputs: Vec<InputPort<G>>,
        outputs: Vec<PlaceId>,
        child: WorkflowNet<A, G>,
    ) -> Result<Self, TransitionError> {
        Self::try_new(id, inputs, outputs, TransitionBody::Composite(Box::new(child)))
    }

    /// Return the unique `TransitionId`.
    #[must_use]
    pub const fn id(&self) -> TransitionId {
        self.id
    }

    /// Return the ordered slice of declared input ports.
    #[must_use]
    pub fn inputs(&self) -> &[InputPort<G>] {
        &self.inputs
    }

    /// Return the slice of output `PlaceId`s written when this `Transition` fires.
    #[must_use]
    pub fn outputs(&self) -> &[PlaceId] {
        &self.outputs
    }

    /// Return the body of this `Transition`.
    #[must_use]
    pub const fn body(&self) -> &TransitionBody<A, G> {
        &self.body
    }

    /// Iterate over `Dependency` input ports in declared port order.
    pub fn dependency_inputs(&self) -> impl Iterator<Item = &InputPort<G>> {
        self.inputs.iter().filter(|port| port.is_dependency())
    }

    /// Iterate over `Control` input ports in declared port order.
    pub fn control_inputs(&self) -> impl Iterator<Item = &InputPort<G>> {
        self.inputs.iter().filter(|port| port.is_control())
    }

    /// Return `true` when this `Transition` has an `Atomic` body.
    #[must_use]
    pub const fn is_atomic(&self) -> bool {
        matches!(self.body, TransitionBody::Atomic(_))
    }

    /// Return `true` when this `Transition` has a `Composite` body.
    #[must_use]
    pub const fn is_composite(&self) -> bool {
        matches!(self.body, TransitionBody::Composite(_))
    }

    /// Construct a `Transition` from parts already validated by `splice`.
    pub(crate) const fn from_spliced_parts(
        id: TransitionId,
        inputs: Vec<InputPort<G>>,
        outputs: Vec<PlaceId>,
        body: TransitionBody<A, G>,
    ) -> Self {
        Self { id, inputs, outputs, body }
    }
}

/// Rejection returned when a `PetriNet` violates bounds, declaration, or `ConflictsResolved`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PetriNetError {
    /// The `PetriNet` declares zero places.
    EmptyPlaces,
    /// The `PetriNet` declares more than `MAX_PLACES` places.
    TooManyPlaces {
        /// Number of supplied places.
        count: usize,
        /// Maximum permitted places.
        max: usize,
    },
    /// The `PetriNet` declares more than `MAX_TRANSITIONS` transitions.
    TooManyTransitions {
        /// Number of supplied transitions.
        count: usize,
        /// Maximum permitted transitions.
        max: usize,
    },
    /// Two entries in `places` share the same `PlaceId`.
    DuplicatePlace(PlaceId),
    /// Two entries in `transitions` share the same `TransitionId`.
    DuplicateTransition(TransitionId),
    /// A `Transition` input port references an undeclared `PlaceId`.
    UnknownInputPlace {
        /// Owning `TransitionId`.
        transition: TransitionId,
        /// Undeclared `PlaceId`.
        place: PlaceId,
    },
    /// A `Transition` output arc references an undeclared `PlaceId`.
    UnknownOutputPlace {
        /// Owning `TransitionId`.
        transition: TransitionId,
        /// Undeclared `PlaceId`.
        place: PlaceId,
    },
    /// Two distinct transitions share an input `PlaceId` and at least one arc is unguarded.
    UnguardedConflict {
        /// Shared input `PlaceId`.
        place: PlaceId,
        /// First conflicting `TransitionId`.
        first: TransitionId,
        /// Second conflicting `TransitionId`.
        second: TransitionId,
    },
    /// Two distinct transitions share an input `PlaceId` with equal guard values.
    DuplicateConflictGuard {
        /// Shared input `PlaceId`.
        place: PlaceId,
        /// First conflicting `TransitionId`.
        first: TransitionId,
        /// Second conflicting `TransitionId`.
        second: TransitionId,
    },
}

impl fmt::Display for PetriNetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPlaces => f.write_str("petri net must declare at least one place"),
            Self::TooManyPlaces { count, max } => {
                write!(f, "petri net place count {count} exceeds maximum {max}")
            }
            Self::TooManyTransitions { count, max } => {
                write!(f, "petri net transition count {count} exceeds maximum {max}")
            }
            Self::DuplicatePlace(place) => {
                write!(f, "petri net declares duplicate place {}", place.as_inner())
            }
            Self::DuplicateTransition(transition) => {
                write!(f, "petri net declares duplicate transition {}", transition.as_inner())
            }
            Self::UnknownInputPlace { transition, place } => write!(
                f,
                "transition {} input references undeclared place {}",
                transition.as_inner(),
                place.as_inner()
            ),
            Self::UnknownOutputPlace { transition, place } => write!(
                f,
                "transition {} output references undeclared place {}",
                transition.as_inner(),
                place.as_inner()
            ),
            Self::UnguardedConflict { place, first, second } => write!(
                f,
                "transitions {} and {} share place {} without guards on both input arcs",
                first.as_inner(),
                second.as_inner(),
                place.as_inner()
            ),
            Self::DuplicateConflictGuard { place, first, second } => write!(
                f,
                "transitions {} and {} share place {} with identical guards",
                first.as_inner(),
                second.as_inner(),
                place.as_inner()
            ),
        }
    }
}

impl core::error::Error for PetriNetError {}

/// Validated, immutable, constrained Colored Petri Net satisfying `ConflictsResolved`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(serde::Serialize))]
pub struct PetriNet<A, G = GuardTag> {
    places: Vec<PlaceId>,
    transitions: Vec<Transition<A, G>>,
}

impl<A, G> PetriNet<A, G> {
    /// Validate and construct a `PetriNet` enforcing bounds, declarations, and `ConflictsResolved`.
    ///
    /// # Errors
    ///
    /// Returns [`PetriNetError`] when place or transition bounds fail, IDs
    /// collide, an arc targets an undeclared `PlaceId`, or two distinct
    /// transitions share an input `PlaceId` without distinct guards.
    pub fn try_new(
        places: Vec<PlaceId>,
        transitions: Vec<Transition<A, G>>,
    ) -> Result<Self, PetriNetError>
    where
        G: Eq,
    {
        if places.is_empty() {
            return Err(PetriNetError::EmptyPlaces);
        }
        if places.len() > MAX_PLACES {
            return Err(PetriNetError::TooManyPlaces { count: places.len(), max: MAX_PLACES });
        }
        if transitions.len() > MAX_TRANSITIONS {
            return Err(PetriNetError::TooManyTransitions {
                count: transitions.len(),
                max: MAX_TRANSITIONS,
            });
        }

        let mut place_set = BTreeSet::new();
        for &place in &places {
            if !place_set.insert(place) {
                return Err(PetriNetError::DuplicatePlace(place));
            }
        }

        let mut transition_set = BTreeSet::new();
        for transition in &transitions {
            if !transition_set.insert(transition.id()) {
                return Err(PetriNetError::DuplicateTransition(transition.id()));
            }
            for port in transition.inputs() {
                if !place_set.contains(&port.place()) {
                    return Err(PetriNetError::UnknownInputPlace {
                        transition: transition.id(),
                        place: port.place(),
                    });
                }
            }
            for &out_place in transition.outputs() {
                if !place_set.contains(&out_place) {
                    return Err(PetriNetError::UnknownOutputPlace {
                        transition: transition.id(),
                        place: out_place,
                    });
                }
            }
        }

        validate_conflicts_resolved(&transitions)?;

        Ok(Self { places, transitions })
    }

    /// Return the slice of declared `PlaceId`s.
    #[must_use]
    pub fn places(&self) -> &[PlaceId] {
        &self.places
    }

    /// Return the slice of declared `Transition`s.
    #[must_use]
    pub fn transitions(&self) -> &[Transition<A, G>] {
        &self.transitions
    }

    /// Return `true` when `place` is declared in this `PetriNet`.
    #[must_use]
    pub fn has_place(&self, place: PlaceId) -> bool {
        self.places.contains(&place)
    }

    /// Look up a `Transition` by its `TransitionId`.
    #[must_use]
    pub fn transition(&self, id: TransitionId) -> Option<&Transition<A, G>> {
        self.transitions.iter().find(|t| t.id() == id)
    }

    /// Iterate over every `Transition` that reads from `place`.
    pub fn transitions_reading(&self, place: PlaceId) -> impl Iterator<Item = &Transition<A, G>> {
        self.transitions.iter().filter(move |t| t.inputs().iter().any(|p| p.place() == place))
    }

    /// Iterate over every `Transition` that writes to `place`.
    pub fn transitions_writing(&self, place: PlaceId) -> impl Iterator<Item = &Transition<A, G>> {
        self.transitions.iter().filter(move |t| t.outputs().contains(&place))
    }

    /// Construct a `PetriNet` from parts already validated by `splice`.
    pub(crate) const fn from_spliced_parts(
        places: Vec<PlaceId>,
        transitions: Vec<Transition<A, G>>,
    ) -> Self {
        Self { places, transitions }
    }
}

fn validate_conflicts_resolved<A, G: Eq>(
    transitions: &[Transition<A, G>],
) -> Result<(), PetriNetError> {
    let mut distinct_guards: Vec<&G> = Vec::new();
    let mut raw_arcs: Vec<RawInputArc> = Vec::new();
    let mut arc_meta: Vec<(TransitionId, PlaceId)> = Vec::new();

    for (t_idx, transition) in transitions.iter().enumerate() {
        for port in transition.inputs() {
            let guard_idx = port.guard().map(|guard| {
                if let Some(pos) = distinct_guards.iter().position(|existing| *existing == guard) {
                    pos
                } else {
                    let pos = distinct_guards.len();
                    distinct_guards.push(guard);
                    pos
                }
            });
            raw_arcs.push((t_idx, *port.place().as_inner(), guard_idx));
            arc_meta.push((transition.id(), port.place()));
        }
    }

    if let Some((i, j)) = find_conflict_arc_pair(&raw_arcs) {
        let (first, place) = arc_meta[i];
        let (second, _) = arc_meta[j];
        let a = raw_arcs[i];
        let b = raw_arcs[j];
        if a.2.is_none() || b.2.is_none() {
            return Err(PetriNetError::UnguardedConflict { place, first, second });
        }
        return Err(PetriNetError::DuplicateConflictGuard { place, first, second });
    }

    Ok(())
}

const _: () = {
    assert!(MAX_INPUT_PORTS == 64);
    assert!(MAX_OUTPUT_PLACES == 64);
    assert!(MAX_PLACES == 1024);
    assert!(MAX_TRANSITIONS == 1024);
};

#[cfg(feature = "schemars")]
#[derive(schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
#[expect(dead_code, reason = "fields exist to derive JsonSchema for Transition")]
struct RawTransition<A, G = GuardTag> {
    id: TransitionId,
    #[cfg_attr(feature = "schemars", schemars(length(min = 1, max = 64)))]
    inputs: Vec<InputPort<G>>,
    #[cfg_attr(feature = "schemars", schemars(length(max = 64)))]
    outputs: Vec<PlaceId>,
    body: TransitionBody<A, G>,
}

#[cfg(feature = "serde")]
impl<'de, A, G> serde::Deserialize<'de> for Transition<A, G>
where
    A: serde::Deserialize<'de>,
    G: serde::Deserialize<'de> + Eq,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct TransitionVisitor<A, G>(core::marker::PhantomData<(A, G)>);

        impl<'de, A, G> serde::de::Visitor<'de> for TransitionVisitor<A, G>
        where
            A: serde::Deserialize<'de>,
            G: serde::Deserialize<'de> + Eq,
        {
            type Value = Transition<A, G>;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a JSON object representing Transition")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                const FIELDS: &[&str] = &["id", "inputs", "outputs", "body"];
                let mut id: Option<TransitionId> = None;
                let mut inputs: Option<Vec<InputPort<G>>> = None;
                let mut outputs: Option<Vec<PlaceId>> = None;
                let mut body: Option<TransitionBody<A, G>> = None;

                while let Some(key) = map.next_key::<alloc::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "id" => {
                            if id.is_some() {
                                return Err(serde::de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value()?);
                        }
                        "inputs" => {
                            if inputs.is_some() {
                                return Err(serde::de::Error::duplicate_field("inputs"));
                            }
                            inputs = Some(map.next_value()?);
                        }
                        "outputs" => {
                            if outputs.is_some() {
                                return Err(serde::de::Error::duplicate_field("outputs"));
                            }
                            outputs = Some(map.next_value()?);
                        }
                        "body" => {
                            if body.is_some() {
                                return Err(serde::de::Error::duplicate_field("body"));
                            }
                            body = Some(map.next_value()?);
                        }
                        other => return Err(serde::de::Error::unknown_field(other, FIELDS)),
                    }
                }

                let id = id.ok_or_else(|| serde::de::Error::missing_field("id"))?;
                let inputs = inputs.ok_or_else(|| serde::de::Error::missing_field("inputs"))?;
                let outputs = outputs.ok_or_else(|| serde::de::Error::missing_field("outputs"))?;
                let body = body.ok_or_else(|| serde::de::Error::missing_field("body"))?;
                Transition::try_new(id, inputs, outputs, body).map_err(serde::de::Error::custom)
            }
        }

        deserializer.deserialize_map(TransitionVisitor(core::marker::PhantomData))
    }
}

#[cfg(feature = "schemars")]
impl<A, G> schemars::JsonSchema for Transition<A, G>
where
    A: schemars::JsonSchema,
    G: schemars::JsonSchema,
{
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("Transition")
    }

    fn schema_id() -> alloc::borrow::Cow<'static, str> {
        let a_id = A::schema_id();
        let g_id = G::schema_id();
        alloc::borrow::Cow::Owned(alloc::format!(
            "{}::Transition<{}:{}, {}:{}>",
            module_path!(),
            a_id.len(),
            a_id,
            g_id.len(),
            g_id
        ))
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RawTransition::<A, G>::json_schema(generator)
    }
}

#[cfg(feature = "schemars")]
#[derive(schemars::JsonSchema)]
#[schemars(deny_unknown_fields)]
#[expect(dead_code, reason = "fields exist to derive JsonSchema for PetriNet")]
struct RawPetriNet<A, G = GuardTag> {
    #[cfg_attr(feature = "schemars", schemars(length(min = 1, max = 1024)))]
    places: Vec<PlaceId>,
    #[cfg_attr(feature = "schemars", schemars(length(max = 1024)))]
    transitions: Vec<Transition<A, G>>,
}

#[cfg(feature = "serde")]
impl<'de, A, G> serde::Deserialize<'de> for PetriNet<A, G>
where
    A: serde::Deserialize<'de>,
    G: serde::Deserialize<'de> + Eq,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct PetriNetVisitor<A, G>(core::marker::PhantomData<(A, G)>);

        impl<'de, A, G> serde::de::Visitor<'de> for PetriNetVisitor<A, G>
        where
            A: serde::Deserialize<'de>,
            G: serde::Deserialize<'de> + Eq,
        {
            type Value = PetriNet<A, G>;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a JSON object representing PetriNet")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                const FIELDS: &[&str] = &["places", "transitions"];
                let mut places: Option<Vec<PlaceId>> = None;
                let mut transitions: Option<Vec<Transition<A, G>>> = None;

                while let Some(key) = map.next_key::<alloc::borrow::Cow<'de, str>>()? {
                    match key.as_ref() {
                        "places" => {
                            if places.is_some() {
                                return Err(serde::de::Error::duplicate_field("places"));
                            }
                            places = Some(map.next_value()?);
                        }
                        "transitions" => {
                            if transitions.is_some() {
                                return Err(serde::de::Error::duplicate_field("transitions"));
                            }
                            transitions = Some(map.next_value()?);
                        }
                        other => return Err(serde::de::Error::unknown_field(other, FIELDS)),
                    }
                }

                let places = places.ok_or_else(|| serde::de::Error::missing_field("places"))?;
                let transitions =
                    transitions.ok_or_else(|| serde::de::Error::missing_field("transitions"))?;
                PetriNet::try_new(places, transitions).map_err(serde::de::Error::custom)
            }
        }

        deserializer.deserialize_map(PetriNetVisitor(core::marker::PhantomData))
    }
}

#[cfg(feature = "schemars")]
impl<A, G> schemars::JsonSchema for PetriNet<A, G>
where
    A: schemars::JsonSchema,
    G: schemars::JsonSchema,
{
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("PetriNet")
    }

    fn schema_id() -> alloc::borrow::Cow<'static, str> {
        let a_id = A::schema_id();
        let g_id = G::schema_id();
        alloc::borrow::Cow::Owned(alloc::format!(
            "{}::PetriNet<{}:{}, {}:{}>",
            module_path!(),
            a_id.len(),
            a_id,
            g_id.len(),
            g_id
        ))
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RawPetriNet::<A, G>::json_schema(generator)
    }
}

#[cfg(feature = "schemars")]
#[derive(schemars::JsonSchema)]
#[expect(dead_code, reason = "variants exist to derive JsonSchema for TransitionBody")]
enum RawTransitionBody<A, G = GuardTag> {
    Atomic(A),
    Composite(Box<WorkflowNet<A, G>>),
}

#[cfg(feature = "schemars")]
impl<A, G> schemars::JsonSchema for TransitionBody<A, G>
where
    A: schemars::JsonSchema,
    G: schemars::JsonSchema,
{
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("TransitionBody")
    }

    fn schema_id() -> alloc::borrow::Cow<'static, str> {
        let a_id = A::schema_id();
        let g_id = G::schema_id();
        alloc::borrow::Cow::Owned(alloc::format!(
            "{}::TransitionBody<{}:{}, {}:{}>",
            module_path!(),
            a_id.len(),
            a_id,
            g_id.len(),
            g_id
        ))
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RawTransitionBody::<A, G>::json_schema(generator)
    }
}

#[cfg(all(test, feature = "schemars"))]
mod tests {
    use alloc::borrow::Cow;
    use alloc::string::String;
    use schemars::JsonSchema;

    use super::{PetriNet, Transition, TransitionBody};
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

    mod transition_body {
        mod json_schema {
            mod schema_id {
                use super::super::super::*;

                #[test]
                fn delimits_action_and_guard_parameters_unambiguously() {
                    let s_id = String::schema_id();
                    let g_id = GuardTag::schema_id();
                    let id = <TransitionBody<String, GuardTag> as JsonSchema>::schema_id();
                    assert_eq!(
                        id.as_ref(),
                        alloc::format!(
                            "symbiote_petri::net::TransitionBody<{}:{s_id}, {}:{g_id}>",
                            s_id.len(),
                            g_id.len()
                        )
                    );
                    assert_ne!(
                        <TransitionBody<PartA, PartBc> as JsonSchema>::schema_id(),
                        <TransitionBody<PartAb, PartC> as JsonSchema>::schema_id()
                    );
                    assert_ne!(
                        <TransitionBody<CommaLeft, PartC> as JsonSchema>::schema_id(),
                        <TransitionBody<PartA, CommaRight> as JsonSchema>::schema_id()
                    );
                    assert_ne!(
                        <TransitionBody<FramedLeft, PartC> as JsonSchema>::schema_id(),
                        <TransitionBody<PartA, FramedRight> as JsonSchema>::schema_id()
                    );
                }
            }
        }
    }

    mod transition {
        mod json_schema {
            mod schema_id {
                use super::super::super::*;

                #[test]
                fn delimits_action_and_guard_parameters_unambiguously() {
                    let s_id = String::schema_id();
                    let g_id = GuardTag::schema_id();
                    let id = <Transition<String, GuardTag> as JsonSchema>::schema_id();
                    assert_eq!(
                        id.as_ref(),
                        alloc::format!(
                            "symbiote_petri::net::Transition<{}:{s_id}, {}:{g_id}>",
                            s_id.len(),
                            g_id.len()
                        )
                    );
                    assert_ne!(
                        <Transition<PartA, PartBc> as JsonSchema>::schema_id(),
                        <Transition<PartAb, PartC> as JsonSchema>::schema_id()
                    );
                    assert_ne!(
                        <Transition<CommaLeft, PartC> as JsonSchema>::schema_id(),
                        <Transition<PartA, CommaRight> as JsonSchema>::schema_id()
                    );
                    assert_ne!(
                        <Transition<FramedLeft, PartC> as JsonSchema>::schema_id(),
                        <Transition<PartA, FramedRight> as JsonSchema>::schema_id()
                    );
                }
            }
        }
    }

    mod petri_net {
        mod json_schema {
            mod schema_id {
                use super::super::super::*;

                #[test]
                fn delimits_action_and_guard_parameters_unambiguously() {
                    let s_id = String::schema_id();
                    let g_id = GuardTag::schema_id();
                    let id = <PetriNet<String, GuardTag> as JsonSchema>::schema_id();
                    assert_eq!(
                        id.as_ref(),
                        alloc::format!(
                            "symbiote_petri::net::PetriNet<{}:{s_id}, {}:{g_id}>",
                            s_id.len(),
                            g_id.len()
                        )
                    );
                    assert_ne!(
                        <PetriNet<PartA, PartBc> as JsonSchema>::schema_id(),
                        <PetriNet<PartAb, PartC> as JsonSchema>::schema_id()
                    );
                    assert_ne!(
                        <PetriNet<CommaLeft, PartC> as JsonSchema>::schema_id(),
                        <PetriNet<PartA, CommaRight> as JsonSchema>::schema_id()
                    );
                    assert_ne!(
                        <PetriNet<FramedLeft, PartC> as JsonSchema>::schema_id(),
                        <PetriNet<PartA, FramedRight> as JsonSchema>::schema_id()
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

    use super::{PetriNet, Transition, TransitionBody};
    use crate::id::GuardTag;

    fn pick_transition_body_id(action: u8, guard: u8) -> Cow<'static, str> {
        match (action % 3, guard % 3) {
            (0, 0) => <TransitionBody<String, GuardTag> as JsonSchema>::schema_id(),
            (0, 1) => <TransitionBody<String, u16> as JsonSchema>::schema_id(),
            (0, _) => <TransitionBody<String, bool> as JsonSchema>::schema_id(),
            (1, 0) => <TransitionBody<u16, GuardTag> as JsonSchema>::schema_id(),
            (1, 1) => <TransitionBody<u16, u16> as JsonSchema>::schema_id(),
            (1, _) => <TransitionBody<u16, bool> as JsonSchema>::schema_id(),
            (_, 0) => <TransitionBody<bool, GuardTag> as JsonSchema>::schema_id(),
            (_, 1) => <TransitionBody<bool, u16> as JsonSchema>::schema_id(),
            (_, _) => <TransitionBody<bool, bool> as JsonSchema>::schema_id(),
        }
    }

    fn pick_transition_id(action: u8, guard: u8) -> Cow<'static, str> {
        match (action % 3, guard % 3) {
            (0, 0) => <Transition<String, GuardTag> as JsonSchema>::schema_id(),
            (0, 1) => <Transition<String, u16> as JsonSchema>::schema_id(),
            (0, _) => <Transition<String, bool> as JsonSchema>::schema_id(),
            (1, 0) => <Transition<u16, GuardTag> as JsonSchema>::schema_id(),
            (1, 1) => <Transition<u16, u16> as JsonSchema>::schema_id(),
            (1, _) => <Transition<u16, bool> as JsonSchema>::schema_id(),
            (_, 0) => <Transition<bool, GuardTag> as JsonSchema>::schema_id(),
            (_, 1) => <Transition<bool, u16> as JsonSchema>::schema_id(),
            (_, _) => <Transition<bool, bool> as JsonSchema>::schema_id(),
        }
    }

    fn pick_petri_net_id(action: u8, guard: u8) -> Cow<'static, str> {
        match (action % 3, guard % 3) {
            (0, 0) => <PetriNet<String, GuardTag> as JsonSchema>::schema_id(),
            (0, 1) => <PetriNet<String, u16> as JsonSchema>::schema_id(),
            (0, _) => <PetriNet<String, bool> as JsonSchema>::schema_id(),
            (1, 0) => <PetriNet<u16, GuardTag> as JsonSchema>::schema_id(),
            (1, 1) => <PetriNet<u16, u16> as JsonSchema>::schema_id(),
            (1, _) => <PetriNet<u16, bool> as JsonSchema>::schema_id(),
            (_, 0) => <PetriNet<bool, GuardTag> as JsonSchema>::schema_id(),
            (_, 1) => <PetriNet<bool, u16> as JsonSchema>::schema_id(),
            (_, _) => <PetriNet<bool, bool> as JsonSchema>::schema_id(),
        }
    }

    mod transition_body {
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
                        let id1 = pick_transition_body_id(a1, g1);
                        let id2 = pick_transition_body_id(a2, g2);
                        prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                        prop_assert!(id1.starts_with("symbiote_petri::net::TransitionBody<"));
                        prop_assert!(id1.contains(", "));
                        prop_assert!(id1.ends_with('>'));
                    }
                }
            }
        }
    }

    mod transition {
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
                        let id1 = pick_transition_id(a1, g1);
                        let id2 = pick_transition_id(a2, g2);
                        prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                        prop_assert!(id1.starts_with("symbiote_petri::net::Transition<"));
                        prop_assert!(id1.contains(", "));
                        prop_assert!(id1.ends_with('>'));
                    }
                }
            }
        }
    }

    mod petri_net {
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
                        let id1 = pick_petri_net_id(a1, g1);
                        let id2 = pick_petri_net_id(a2, g2);
                        prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                        prop_assert!(id1.starts_with("symbiote_petri::net::PetriNet<"));
                        prop_assert!(id1.contains(", "));
                        prop_assert!(id1.ends_with('>'));
                    }
                }
            }
        }
    }
}
