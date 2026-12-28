//! Validated `Transition` and `PetriNet` types enforcing `ConflictsResolved`.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::fmt;

#[cfg(all(feature = "verus", verus_keep_ghost))]
use vstd::prelude::{FnWithRequiresEnsures, Seq, int, nat, old};

use crate::id::{GuardTag, PlaceId, TransitionId};
use crate::port::InputPort;
use crate::proofs::{RawInputArc, find_conflict_arc_pair};
use crate::workflow::WorkflowNet;

/// Maximum number of input ports permitted on one `Transition`.
///
/// Expected worst-case (1x) fan-in on one transition is `32` input ports; this
/// constant sets the ~2x hard ceiling (`64`).
pub const MAX_INPUT_PORTS: usize = 64;

/// Expected worst-case (1x) number of output places on one `Transition`.
///
/// Real workflow transitions rarely fan out beyond `32` output places;
/// [`MAX_OUTPUT_PLACES`] sets the `2x` hard ceiling (`64`) so soft-limit
/// telemetry fires before any transition approaches the hard cap.
pub const EXPECTED_MAX_OUTPUT_PLACES: usize = 32;

/// Maximum composite `WorkflowNet` nesting depth permitted on one `Transition`.
///
/// Expected worst-case (1x) hierarchy depth is `8` levels; this constant sets
/// the ~2x hard ceiling (`16`).
pub const MAX_COMPOSITE_DEPTH: usize = 16;

verin::verus! {
    /// Maximum number of `Place` entries permitted in one `PetriNet`.
    ///
    /// Expected worst-case (1x) workflow size is `512` places; this constant sets
    /// the ~2x hard ceiling (`1024`).
    pub const MAX_PLACES: usize = 1024;

    /// Maximum number of `Transition` entries permitted in one `PetriNet`.
    ///
    /// Expected worst-case (1x) workflow size is `512` transitions; this constant
    /// sets the ~2x hard ceiling (`1024`).
    pub const MAX_TRANSITIONS: usize = 1024;

    /// Maximum number of output places permitted on one `Transition`.
    ///
    /// Sets the `2x` hard ceiling (`64`) above [`EXPECTED_MAX_OUTPUT_PLACES`] (`32`).
    pub const MAX_OUTPUT_PLACES: usize = 64;

    /// Rejection returned when a `Transition` violates its structural bounds.
    ///
    /// Declared inside `verin::verus!` so [`TransitionOutputs`] proofs can
    /// specify exact error variants without Verus escapes; its `Display` and
    /// `core::error::Error` impls therefore remain outside `verin::verus!`.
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

    /// Bounded ordered collection of output [`PlaceId`]s for a [`Transition`].
    ///
    /// Enforces `len() <= MAX_OUTPUT_PLACES` (`64`, `2x` the expected worst case
    /// [`EXPECTED_MAX_OUTPUT_PLACES`] = `32`) by construction via a Verus type
    /// invariant.
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct TransitionOutputs {
        places: Vec<PlaceId>,
    }

    #[cfg(all(feature = "verus", verus_keep_ghost))]
    impl vstd::prelude::View for TransitionOutputs {
        type V = vstd::prelude::Seq<PlaceId>;

        closed spec fn view(&self) -> vstd::prelude::Seq<PlaceId> {
            self.places@
        }
    }

    impl TransitionOutputs {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.places@.len() <= MAX_OUTPUT_PLACES
        }

        /// Construct an empty [`TransitionOutputs`] collection (`len == 0`).
        #[inline]
        #[must_use]
        pub const fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
        {
            Self { places: Vec::new() }
        }

        /// Construct a single-place [`TransitionOutputs`] collection (`len == 1`).
        #[inline]
        #[must_use]
        #[expect(
            clippy::vec_init_then_push,
            reason = "Verus verifies Vec::with_capacity + push postcondition directly"
        )]
        pub fn singleton(place: PlaceId) -> (out: Self)
            ensures
                out@.len() == 1,
                out@[0] == place,
        {
            let mut places = Vec::with_capacity(1);
            places.push(place);
            Self { places }
        }

        /// Validate `places` against [`MAX_OUTPUT_PLACES`] (`64`) and construct
        /// a bounded [`TransitionOutputs`].
        ///
        /// # Errors
        ///
        /// Returns [`TransitionError::TooManyOutputs`] when `places.len() > MAX_OUTPUT_PLACES`.
        pub fn try_new(places: Vec<PlaceId>) -> (out: Result<Self, TransitionError>)
            ensures
                places@.len() <= MAX_OUTPUT_PLACES <==> out is Ok,
                out matches Ok(bounded) ==> bounded@ == places@,
                out matches Err(err) ==> err == (TransitionError::TooManyOutputs {
                    count: places@.len() as usize,
                    max: MAX_OUTPUT_PLACES,
                }),
        {
            if places.len() > MAX_OUTPUT_PLACES {
                return Err(TransitionError::TooManyOutputs {
                    count: places.len(),
                    max: MAX_OUTPUT_PLACES,
                });
            }
            Ok(Self { places })
        }

        /// Borrow the validated output [`PlaceId`] slice (`len <= MAX_OUTPUT_PLACES`).
        #[inline]
        #[must_use]
        pub fn as_slice(&self) -> (out: &[PlaceId])
            ensures
                out@ == self@,
                out@.len() <= MAX_OUTPUT_PLACES,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.places.as_slice()
        }

        /// Return the number of output places (`0..=MAX_OUTPUT_PLACES`).
        #[inline]
        #[must_use]
        pub fn len(&self) -> (out: usize)
            ensures
                out as nat == self@.len(),
                out <= MAX_OUTPUT_PLACES,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.places.len()
        }

        /// Return `true` when this collection contains zero output places.
        #[inline]
        #[must_use]
        pub fn is_empty(&self) -> (out: bool)
            ensures
                out <==> self@.len() == 0,
        {
            self.places.is_empty()
        }

        /// Return a new [`TransitionOutputs`] with `place` appended when
        /// `self.len() < MAX_OUTPUT_PLACES`.
        ///
        /// # Errors
        ///
        /// Returns [`TransitionError::TooManyOutputs`] when appending would
        /// exceed [`MAX_OUTPUT_PLACES`].
        pub fn try_push(self, place: PlaceId) -> (out: Result<Self, TransitionError>)
            ensures
                self@.len() < MAX_OUTPUT_PLACES <==> out is Ok,
                out matches Ok(next) ==> next@ == self@.push(place),
                out matches Err(err) ==> err == (TransitionError::TooManyOutputs {
                    count: (self@.len() + 1) as usize,
                    max: MAX_OUTPUT_PLACES,
                }),
        {
            proof {
                vstd::prelude::use_type_invariant(&self);
            }
            let mut places = self.places;
            if places.len() == MAX_OUTPUT_PLACES {
                return Err(TransitionError::TooManyOutputs {
                    count: MAX_OUTPUT_PLACES + 1,
                    max: MAX_OUTPUT_PLACES,
                });
            }
            places.push(place);
            Ok(Self { places })
        }

        /// Remap each output [`PlaceId`] in place order, preserving the bounded length.
        pub(crate) fn map_places<F: Fn(PlaceId) -> PlaceId>(&self, f: F) -> (out: Self)
            requires
                forall|p: PlaceId| #[trigger] f.requires((p,)),
            ensures
                out@.len() == self@.len(),
                out@.len() <= MAX_OUTPUT_PLACES,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            let len = self.places.len();
            let mut mapped = Vec::with_capacity(len);
            let mut idx: usize = 0;
            while idx < len
                invariant
                    idx <= len,
                    len == self.places@.len(),
                    len <= MAX_OUTPUT_PLACES,
                    mapped@.len() == idx,
                    forall|p: PlaceId| #[trigger] f.requires((p,)),
                decreases len - idx,
            {
                let next = f(self.places[idx]);
                mapped.push(next);
                idx += 1;
            }
            Self { places: mapped }
        }

        /// Compute the saturating rewritten output length when each `child_exit`
        /// occurrence expands to `effective_exit_weight` ports.
        fn rewritten_len_saturated(
            &self,
            child_exit: PlaceId,
            effective_exit_weight: usize,
        ) -> (total: usize)
            ensures
                total as int
                    == if spec_rewritten_len(self@, child_exit, effective_exit_weight as nat)
                        > usize::MAX as nat
                    {
                        usize::MAX as int
                    } else {
                        spec_rewritten_len(self@, child_exit, effective_exit_weight as nat) as int
                    },
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            let len = self.places.len();
            let mut total: usize = 0;
            let mut idx: usize = 0;
            while idx < len
                invariant
                    idx <= len,
                    len == self.places@.len(),
                    len <= MAX_OUTPUT_PLACES,
                    total as int
                        == if spec_rewritten_len(
                            self.places@.subrange(0, idx as int),
                            child_exit,
                            effective_exit_weight as nat,
                        ) > usize::MAX as nat {
                            usize::MAX as int
                        } else {
                            spec_rewritten_len(
                                self.places@.subrange(0, idx as int),
                                child_exit,
                                effective_exit_weight as nat,
                            ) as int
                        },
                decreases len - idx,
            {
                let ghost prev = self.places@.subrange(0, idx as int);
                let ghost next = self.places@.subrange(0, (idx + 1) as int);
                proof {
                    assert(next.drop_last() =~= prev);
                    assert(next.last() == self.places@[idx as int]);
                }
                if self.places[idx].as_u16() == child_exit.as_u16() {
                    total = total.saturating_add(effective_exit_weight);
                } else {
                    total = total.saturating_add(1);
                }
                idx += 1;
            }
            proof {
                assert(self.places@.subrange(0, len as int) =~= self.places@);
            }
            total
        }

        /// Rewrite `self` for a structural splice by expanding every `child_exit`
        /// occurrence into `target_outputs` and mapping every non-exit place through
        /// `map_non_exit`, failing when the effective output fan-out exceeds
        /// `MAX_OUTPUT_PLACES`.
        pub(crate) fn try_rewrite_exit<F>(
            &self,
            child_exit: PlaceId,
            target_outputs: &[PlaceId],
            effective_exit_weight: usize,
            map_non_exit: F,
        ) -> (out: Result<Self, usize>)
        where
            F: Fn(PlaceId) -> PlaceId,
            requires
                target_outputs@.len() <= effective_exit_weight,
                forall|i: int|
                    0 <= i < self@.len() && (#[trigger] self@[i])@ != child_exit@
                        ==> map_non_exit.requires((self@[i],)),
            ensures
                out is Ok <==> spec_rewritten_len(self@, child_exit, effective_exit_weight as nat)
                    <= MAX_OUTPUT_PLACES,
                out matches Err(total) ==> total > MAX_OUTPUT_PLACES
                    && total as int == if spec_rewritten_len(
                        self@,
                        child_exit,
                        effective_exit_weight as nat,
                    ) > usize::MAX as nat {
                        usize::MAX as int
                    } else {
                        spec_rewritten_len(self@, child_exit, effective_exit_weight as nat) as int
                    },
                out matches Ok(rewritten) ==> rewritten@.len()
                    == spec_rewritten_len(self@, child_exit, target_outputs@.len())
                    && rewritten@.len() <= MAX_OUTPUT_PLACES
                    && spec_matches_rewrite(
                        self@,
                        child_exit,
                        target_outputs@,
                        map_non_exit,
                        rewritten@,
                    ),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            let total = self.rewritten_len_saturated(child_exit, effective_exit_weight);
            if total > MAX_OUTPUT_PLACES {
                return Err(total);
            }
            proof {
                lemma_spec_rewritten_len_mono(
                    self.places@,
                    child_exit,
                    target_outputs@.len(),
                    effective_exit_weight as nat,
                );
            }
            let len = self.places.len();
            let mut rewritten = Vec::with_capacity(total);
            let mut out_idx: usize = 0;
            while out_idx < len
                invariant
                    out_idx <= len,
                    len == self.places@.len(),
                    len <= MAX_OUTPUT_PLACES,
                    target_outputs@.len() <= effective_exit_weight,
                    spec_rewritten_len(self.places@, child_exit, target_outputs@.len())
                        <= MAX_OUTPUT_PLACES,
                    rewritten@.len() == spec_rewritten_len(
                        self.places@.subrange(0, out_idx as int),
                        child_exit,
                        target_outputs@.len(),
                    ),
                    spec_matches_rewrite(
                        self.places@.subrange(0, out_idx as int),
                        child_exit,
                        target_outputs@,
                        map_non_exit,
                        rewritten@,
                    ),
                    forall|i: int|
                        0 <= i < self.places@.len() && (#[trigger] self.places@[i])@ != child_exit@
                            ==> map_non_exit.requires((self.places@[i],)),
                decreases len - out_idx,
            {
                let ghost prev = self.places@.subrange(0, out_idx as int);
                let ghost next = self.places@.subrange(0, (out_idx + 1) as int);
                let ghost prev_rewritten = rewritten@;
                proof {
                    assert(next.drop_last() =~= prev);
                    assert(next.last() == self.places@[out_idx as int]);
                }
                let place = self.places[out_idx];
                if place.as_u16() == child_exit.as_u16() {
                    extend_places(&mut rewritten, target_outputs);
                    proof {
                        assert(rewritten@ =~= prev_rewritten + target_outputs@);
                        assert(rewritten@.subrange(
                            rewritten@.len() - target_outputs@.len(),
                            rewritten@.len() as int,
                        ) =~= target_outputs@);
                        assert(rewritten@.subrange(
                            0,
                            rewritten@.len() - target_outputs@.len(),
                        ) =~= prev_rewritten);
                    }
                } else {
                    let mapped = map_non_exit(place);
                    rewritten.push(mapped);
                    proof {
                        assert(rewritten@.last() == mapped);
                        assert(rewritten@.drop_last() =~= prev_rewritten);
                    }
                }
                out_idx += 1;
            }
            proof {
                assert(self.places@.subrange(0, len as int) =~= self.places@);
            }
            Ok(Self { places: rewritten })
        }
    }

    fn extend_places(dst: &mut Vec<PlaceId>, src: &[PlaceId])
        ensures
            final(dst)@ =~= old(dst)@ + src@,
    {
        let mut idx: usize = 0;
        while idx < src.len()
            invariant
                idx <= src@.len(),
                dst@ =~= old(dst)@ + src@.subrange(0, idx as int),
            decreases src@.len() - idx,
        {
            let place = src[idx];
            dst.push(place);
            proof {
                assert(src@.subrange(0, (idx + 1) as int).drop_last()
                    =~= src@.subrange(0, idx as int));
            }
            idx += 1;
        }
        proof {
            assert(src@.subrange(0, src@.len() as int) =~= src@);
        }
    }

    #[verifier::prophetic]
    pub(crate) open spec fn spec_matches_rewrite<F: Fn(PlaceId) -> PlaceId>(
        src: Seq<PlaceId>,
        child_exit: PlaceId,
        target_outputs: Seq<PlaceId>,
        map_non_exit: F,
        dst: Seq<PlaceId>,
    ) -> bool
        decreases src.len(),
    {
        if src.len() == 0 {
            dst.len() == 0
        } else {
            let prefix = src.drop_last();
            let last = src.last();
            if last@ == child_exit@ {
                dst.len() >= target_outputs.len()
                    && dst.subrange(dst.len() - target_outputs.len(), dst.len() as int)
                        =~= target_outputs
                    && spec_matches_rewrite(
                        prefix,
                        child_exit,
                        target_outputs,
                        map_non_exit,
                        dst.subrange(0, dst.len() - target_outputs.len()),
                    )
            } else {
                dst.len() >= 1
                    && map_non_exit.ensures((last,), dst.last())
                    && spec_matches_rewrite(
                        prefix,
                        child_exit,
                        target_outputs,
                        map_non_exit,
                        dst.drop_last(),
                    )
            }
        }
    }

    pub(crate) open spec fn spec_rewritten_len(
        places: Seq<PlaceId>,
        child_exit: PlaceId,
        weight: nat,
    ) -> nat
        decreases places.len(),
    {
        if places.len() == 0 {
            0
        } else {
            spec_rewritten_len(places.drop_last(), child_exit, weight)
                + if places.last()@ == child_exit@ { weight } else { 1nat }
        }
    }

    proof fn lemma_spec_rewritten_len_mono(
        places: Seq<PlaceId>,
        child_exit: PlaceId,
        w_lo: nat,
        w_hi: nat,
    )
        requires
            w_lo <= w_hi,
        ensures
            spec_rewritten_len(places, child_exit, w_lo)
                <= spec_rewritten_len(places, child_exit, w_hi),
        decreases places.len(),
    {
        if places.len() > 0 {
            lemma_spec_rewritten_len_mono(places.drop_last(), child_exit, w_lo, w_hi);
        }
    }
}

const _: () = {
    assert!(MAX_OUTPUT_PLACES == EXPECTED_MAX_OUTPUT_PLACES * 2);
};

impl Clone for TransitionOutputs {
    #[inline]
    fn clone(&self) -> Self {
        Self { places: self.places.clone() }
    }
}

impl Default for TransitionOutputs {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl core::ops::Deref for TransitionOutputs {
    type Target = [PlaceId];

    #[inline]
    fn deref(&self) -> &[PlaceId] {
        self.as_slice()
    }
}

impl AsRef<[PlaceId]> for TransitionOutputs {
    #[inline]
    fn as_ref(&self) -> &[PlaceId] {
        self.as_slice()
    }
}

#[cfg(feature = "serde")]
impl serde::Serialize for TransitionOutputs {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.as_slice().serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for TransitionOutputs {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TransitionOutputsVisitor;

        impl<'de> serde::de::Visitor<'de> for TransitionOutputsVisitor {
            type Value = TransitionOutputs;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "a sequence of at most {MAX_OUTPUT_PLACES} PlaceIds")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let mut out = TransitionOutputs::empty();
                while let Some(place) = seq.next_element::<PlaceId>()? {
                    out = out.try_push(place).map_err(serde::de::Error::custom)?;
                }
                Ok(out)
            }
        }

        deserializer.deserialize_seq(TransitionOutputsVisitor)
    }
}

#[cfg(feature = "schemars")]
#[derive(schemars::JsonSchema)]
#[expect(dead_code, reason = "tuple field exists to derive JsonSchema for TransitionOutputs")]
struct RawTransitionOutputs(#[schemars(length(max = 64))] Vec<PlaceId>);

#[cfg(feature = "schemars")]
impl schemars::JsonSchema for TransitionOutputs {
    fn schema_name() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Borrowed("TransitionOutputs")
    }

    fn schema_id() -> alloc::borrow::Cow<'static, str> {
        alloc::borrow::Cow::Owned(alloc::format!("{}::TransitionOutputs", module_path!()))
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        RawTransitionOutputs::json_schema(generator)
    }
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

verin::verus! {
    /// Body of a `Transition`, either an atomic action or a nested `WorkflowNet`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum TransitionBody<A, G = GuardTag> {
        /// Executable atomic `Transition` carrying a domain-defined payload.
        Atomic(A),
        /// Composite `Transition` invoking a nested validated `WorkflowNet`.
        Composite(Box<WorkflowNet<A, G>>),
    }

    /// Validated `Transition` declaring ordered input ports, bounded output places, and a body.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Transition<A, G = GuardTag> {
        id: TransitionId,
        inputs: Vec<InputPort<G>>,
        outputs: TransitionOutputs,
        body: TransitionBody<A, G>,
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
enum TransitionBodyWireRef<'a, A, G> {
    Atomic(&'a A),
    Composite(&'a WorkflowNet<A, G>),
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(bound(deserialize = "A: serde::Deserialize<'de>, G: serde::Deserialize<'de> + Eq"))]
enum TransitionBodyWire<A, G> {
    Atomic(A),
    Composite(Box<WorkflowNet<A, G>>),
}

#[cfg(feature = "serde")]
impl<A: serde::Serialize, G: serde::Serialize> serde::Serialize for TransitionBody<A, G> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Atomic(action) => {
                TransitionBodyWireRef::<A, G>::Atomic(action).serialize(serializer)
            }
            Self::Composite(child) => {
                TransitionBodyWireRef::<A, G>::Composite(child).serialize(serializer)
            }
        }
    }
}

#[cfg(feature = "serde")]
impl<'de, A, G> serde::Deserialize<'de> for TransitionBody<A, G>
where
    A: serde::Deserialize<'de>,
    G: serde::Deserialize<'de> + Eq,
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match TransitionBodyWire::<A, G>::deserialize(deserializer)? {
            TransitionBodyWire::Atomic(action) => Ok(Self::Atomic(action)),
            TransitionBodyWire::Composite(child) => Ok(Self::Composite(child)),
        }
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
struct TransitionWireRef<'a, A, G> {
    id: TransitionId,
    inputs: &'a [InputPort<G>],
    outputs: &'a [PlaceId],
    body: &'a TransitionBody<A, G>,
}

#[cfg(feature = "serde")]
impl<A: serde::Serialize, G: serde::Serialize> serde::Serialize for Transition<A, G> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        TransitionWireRef {
            id: self.id,
            inputs: &self.inputs,
            outputs: self.outputs.as_slice(),
            body: &self.body,
        }
        .serialize(serializer)
    }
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
        let outputs = TransitionOutputs::try_new(outputs)?;
        Self::try_with_outputs(id, inputs, outputs, body)
    }

    /// Validate and construct a `Transition` from pre-validated [`TransitionOutputs`].
    ///
    /// # Errors
    ///
    /// Returns [`TransitionError`] when `inputs` is empty or exceeds
    /// [`MAX_INPUT_PORTS`], or when composite nesting exceeds
    /// [`MAX_COMPOSITE_DEPTH`].
    pub fn try_with_outputs(
        id: TransitionId,
        inputs: Vec<InputPort<G>>,
        outputs: TransitionOutputs,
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
        self.outputs.as_slice()
    }

    /// Return the bounded [`TransitionOutputs`] collection written when this `Transition` fires.
    #[must_use]
    pub const fn output_places(&self) -> &TransitionOutputs {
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

    /// Construct a `Transition` from parts already validated by `splice`.
    pub(crate) const fn from_spliced_parts(
        id: TransitionId,
        inputs: Vec<InputPort<G>>,
        outputs: TransitionOutputs,
        body: TransitionBody<A, G>,
    ) -> Self {
        Self { id, inputs, outputs, body }
    }
}

verin::verus! {
    impl<A, G> Transition<A, G> {
        /// Spec predicate for [`Self::is_atomic`].
        pub closed spec fn spec_is_atomic(&self) -> bool {
            self.body is Atomic
        }

        /// Spec predicate for [`Self::is_composite`].
        pub closed spec fn spec_is_composite(&self) -> bool {
            self.body is Composite
        }

        /// Return `true` when this `Transition` has an `Atomic` body.
        #[must_use]
        pub const fn is_atomic(&self) -> (out: bool)
            ensures
                out == self.spec_is_atomic(),
                out <==> !self.spec_is_composite(),
        {
            matches!(self.body, TransitionBody::Atomic(_))
        }

        /// Return `true` when this `Transition` has a `Composite` body.
        #[must_use]
        pub const fn is_composite(&self) -> (out: bool)
            ensures
                out == self.spec_is_composite(),
                out <==> !self.spec_is_atomic(),
        {
            matches!(self.body, TransitionBody::Composite(_))
        }
    }
}

/// Rejection returned when a `PetriNet` violates bounds, declaration, or `ConflictsResolved`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PetriNetError {
    /// The `PetriNet` declares zero places.
    #[error("petri net must declare at least one place")]
    EmptyPlaces,
    /// The `PetriNet` declares more than `MAX_PLACES` places.
    #[error("petri net place count {count} exceeds maximum {max}")]
    TooManyPlaces {
        /// Number of supplied places.
        count: usize,
        /// Maximum permitted places.
        max: usize,
    },
    /// The `PetriNet` declares more than `MAX_TRANSITIONS` transitions.
    #[error("petri net transition count {count} exceeds maximum {max}")]
    TooManyTransitions {
        /// Number of supplied transitions.
        count: usize,
        /// Maximum permitted transitions.
        max: usize,
    },
    /// Two entries in `places` share the same `PlaceId`.
    #[error("petri net declares duplicate place {}", .0.as_inner())]
    DuplicatePlace(PlaceId),
    /// Two entries in `transitions` share the same `TransitionId`.
    #[error("petri net declares duplicate transition {}", .0.as_inner())]
    DuplicateTransition(TransitionId),
    /// A `Transition` input port references an undeclared `PlaceId`.
    #[error(
        "transition {} input references undeclared place {}",
        .transition.as_inner(),
        .place.as_inner()
    )]
    UnknownInputPlace {
        /// Owning `TransitionId`.
        transition: TransitionId,
        /// Undeclared `PlaceId`.
        place: PlaceId,
    },
    /// A `Transition` output arc references an undeclared `PlaceId`.
    #[error(
        "transition {} output references undeclared place {}",
        .transition.as_inner(),
        .place.as_inner()
    )]
    UnknownOutputPlace {
        /// Owning `TransitionId`.
        transition: TransitionId,
        /// Undeclared `PlaceId`.
        place: PlaceId,
    },
    /// Two distinct transitions share an input `PlaceId` and at least one arc is unguarded.
    #[error(
        "transitions {} and {} share place {} without guards on both input arcs",
        .first.as_inner(),
        .second.as_inner(),
        .place.as_inner()
    )]
    UnguardedConflict {
        /// Shared input `PlaceId`.
        place: PlaceId,
        /// First conflicting `TransitionId`.
        first: TransitionId,
        /// Second conflicting `TransitionId`.
        second: TransitionId,
    },
    /// Two distinct transitions share an input `PlaceId` with equal guard values.
    #[error(
        "transitions {} and {} share place {} with identical guards",
        .first.as_inner(),
        .second.as_inner(),
        .place.as_inner()
    )]
    DuplicateConflictGuard {
        /// Shared input `PlaceId`.
        place: PlaceId,
        /// First conflicting `TransitionId`.
        first: TransitionId,
        /// Second conflicting `TransitionId`.
        second: TransitionId,
    },
}

verin::verus! {
    /// Validated, immutable, constrained Colored Petri Net satisfying `ConflictsResolved`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct PetriNet<A, G = GuardTag> {
        places: Vec<PlaceId>,
        transitions: Vec<Transition<A, G>>,
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
struct PetriNetWireRef<'a, A, G> {
    places: &'a [PlaceId],
    transitions: &'a [Transition<A, G>],
}

#[cfg(feature = "serde")]
impl<A: serde::Serialize, G: serde::Serialize> serde::Serialize for PetriNet<A, G> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        PetriNetWireRef { places: &self.places, transitions: &self.transitions }
            .serialize(serializer)
    }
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
            raw_arcs.push((t_idx, port.place().as_u16(), guard_idx));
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
                let mut outputs: Option<TransitionOutputs> = None;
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
                Transition::try_with_outputs(id, inputs, outputs, body)
                    .map_err(serde::de::Error::custom)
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

#[cfg(test)]
#[path = "../tests/unit/net.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/net.rs"]
mod proptests;
