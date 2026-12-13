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
pub const MAX_PLACES: usize = 256;

/// Maximum number of `Transition` entries permitted in one `PetriNet`.
pub const MAX_TRANSITIONS: usize = 256;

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
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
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
    assert!(MAX_PLACES == 256);
    assert!(MAX_TRANSITIONS == 256);
};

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
#[cfg_attr(feature = "schemars", schemars(deny_unknown_fields))]
#[cfg_attr(
    not(feature = "serde"),
    expect(dead_code, reason = "fields exist to derive JsonSchema when serde is disabled")
)]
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
        let raw = RawTransition::<A, G>::deserialize(deserializer)?;
        Self::try_new(raw.id, raw.inputs, raw.outputs, raw.body).map_err(serde::de::Error::custom)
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
        RawTransition::<A, G>::schema_id()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RawTransition::<A, G>::json_schema(generator)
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
#[cfg_attr(feature = "schemars", schemars(deny_unknown_fields))]
#[cfg_attr(
    not(feature = "serde"),
    expect(dead_code, reason = "fields exist to derive JsonSchema when serde is disabled")
)]
struct RawPetriNet<A, G = GuardTag> {
    #[cfg_attr(feature = "schemars", schemars(length(min = 1, max = 256)))]
    places: Vec<PlaceId>,
    #[cfg_attr(feature = "schemars", schemars(length(max = 256)))]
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
        let raw = RawPetriNet::<A, G>::deserialize(deserializer)?;
        Self::try_new(raw.places, raw.transitions).map_err(serde::de::Error::custom)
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
        RawPetriNet::<A, G>::schema_id()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RawPetriNet::<A, G>::json_schema(generator)
    }
}
