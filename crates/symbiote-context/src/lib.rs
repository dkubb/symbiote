//! Bounded immutable context values, longest-common-prefix join, and
//! content-addressed input keys.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::error::Error;
use core::hash::{Hash, Hasher};
use core::num::NonZeroU64;

#[cfg(all(feature = "verus", verus_keep_ghost))]
use vstd::laws_eq::obeys_concrete_eq;
#[cfg(all(feature = "verus", verus_keep_ghost))]
use vstd::pervasive::{FnWithRequiresEnsures, cloned, obeys_clone_eq};
#[cfg(all(feature = "verus", verus_keep_ghost))]
use vstd::prelude::{Seq, View, int, nat, old, seq};
#[cfg(all(feature = "verus", verus_keep_ghost))]
use vstd::std_specs::cmp::PartialEqSpec;

#[cfg(all(feature = "verus", verus_keep_ghost))]
#[allow(
    missing_docs,
    reason = "private Verus proof module is compiled only under verus_keep_ghost"
)]
mod verus_proofs;

#[cfg(all(feature = "verus", verus_keep_ghost))]
use verus_proofs::{
    join_preserves_common_prefix_and_port_order, join_respects_bound, join_singleton_is_identity,
    lemma_common_prefix_unique, lemma_concat_slices_push, lemma_concat_slices_upto_prefix,
    lemma_concat_slices_upto_step, lemma_item_bytes_prefix, lemma_item_bytes_push,
    lemma_suffix_concat_upto_mono, lemma_suffix_concat_upto_step, spec_common_prefix_len,
    spec_concat_slices, spec_concat_slices_upto, spec_context_views, spec_is_common_prefix,
    spec_is_maximal_common_prefix, spec_item_bytes, spec_join, spec_slice_views,
    spec_suffix_concat, spec_suffix_concat_upto,
};

verin::verus! {
    /// Expected realistic worst-case (`1x`) item count inside one [`Context`] (`128`).
    ///
    /// Hard ceiling [`MAX_CONTEXT_ITEMS`] (`256`) is sized at `2x` this watermark.
    pub const EXPECTED_MAX_CONTEXT_ITEMS: usize = 128;

    /// Maximum item count permitted inside one [`Context`] (`256`, `2x`
    /// [`EXPECTED_MAX_CONTEXT_ITEMS`]).
    pub const MAX_CONTEXT_ITEMS: usize = 256;

    /// Expected realistic worst-case (`1x`) distinct [`Context`] entries inside one
    /// [`ContextStore`] (`32_769`: `1` initial context plus `32_768` events).
    pub const EXPECTED_MAX_CONTEXT_STORE_ENTRIES: usize = 32_769;

    /// Maximum distinct [`Context`] entries permitted inside one [`ContextStore`]
    /// (`65_537`: `1` initial context plus `65_536` events).
    pub const MAX_CONTEXT_STORE_ENTRIES: usize = 65_537;

    /// Expected realistic worst-case (`1x`) total raw item payload bytes inside one
    /// [`Context`] (`1 MiB`).
    ///
    /// Hard ceiling [`MAX_CONTEXT_TOTAL_BYTES`] (`2 MiB`) is sized at `2x` this
    /// watermark so soft-limit telemetry warns before refusal.
    pub const EXPECTED_MAX_CONTEXT_TOTAL_BYTES: usize = 1024 * 1024;

    /// Maximum total raw item payload bytes permitted inside one [`Context`]
    /// (`2 MiB`, `2x` [`EXPECTED_MAX_CONTEXT_TOTAL_BYTES`], bounded so worst-case
    /// `6x` JSON escaping stays under `16 MiB`).
    pub const MAX_CONTEXT_TOTAL_BYTES: usize = 2 * 1024 * 1024;
}

const _: () = assert!(
    MAX_CONTEXT_ITEMS == EXPECTED_MAX_CONTEXT_ITEMS * 2,
    "MAX_CONTEXT_ITEMS must equal 2x EXPECTED_MAX_CONTEXT_ITEMS"
);
const _: () = assert!(
    MAX_CONTEXT_TOTAL_BYTES == EXPECTED_MAX_CONTEXT_TOTAL_BYTES * 2,
    "MAX_CONTEXT_TOTAL_BYTES must equal 2x EXPECTED_MAX_CONTEXT_TOTAL_BYTES"
);
const _: () = assert!(
    MAX_CONTEXT_STORE_ENTRIES == (EXPECTED_MAX_CONTEXT_STORE_ENTRIES - 1) * 2 + 1,
    "MAX_CONTEXT_STORE_ENTRIES must equal 1 + 2x expected event-derived entries"
);

/// Immutable identifier that references a [`Context`] value.
///
/// Valid identifiers lie in the inclusive range `1..=9_223_372_036_854_775_807`.
/// Backed by [`NonZeroU64`] so `0` is unrepresentable in layout and
/// `Option<ContextId>` carries zero size overhead.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContextId(NonZeroU64);

const _: () =
    assert!(core::mem::size_of::<Option<ContextId>>() == core::mem::size_of::<ContextId>());

verin::verus! {
    impl ContextId {
        /// Return the underlying positive `u64` identifier (`1..=9_223_372_036_854_775_807`).
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@,
                1 <= out && out <= 9_223_372_036_854_775_807,
        {
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=9_223_372_036_854_775_807`) and construct a [`ContextId`].
        #[inline]
        #[must_use]
        pub fn try_from_u64(raw: u64) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 9_223_372_036_854_775_807) <==> out is Some,
                out matches Some(id) ==> id@ == raw,
        {
            let nz = NonZeroU64::new(raw)?;
            Self::try_new(nz).ok()
        }
    }
}

/// Typed error returned when a [`Context`] operation violates a domain bound.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContextError {
    /// Join input slice is empty.
    #[verin(wire = "empty_join")]
    EmptyJoin,
    /// Item count exceeds [`MAX_CONTEXT_ITEMS`] or identifier range is exhausted.
    #[verin(wire = "limit_exceeded")]
    LimitExceeded,
    /// Distinct store entry count exceeds [`MAX_CONTEXT_STORE_ENTRIES`].
    #[verin(wire = "store_capacity_exceeded")]
    StoreCapacityExceeded,
    /// Total raw item payload bytes exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    #[verin(wire = "byte_limit_exceeded")]
    ByteLimitExceeded,
}

impl Error for ContextError {}

verin::verus! {
    /// Static UTF-8 string slice validated against [`MAX_CONTEXT_TOTAL_BYTES`]
    /// (`0..=2 MiB`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct BoundedStaticStr {
        value: &'static str,
    }

    impl BoundedStaticStr {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            vstd::utf8::encode_utf8(self.value@).len() <= MAX_CONTEXT_TOTAL_BYTES
        }

        /// Specification accessor for the validated UTF-8 byte length.
        pub closed spec fn spec_byte_len(self) -> nat {
            vstd::utf8::encode_utf8(self.value@).len()
        }

        /// Empty validated static string (`0` bytes).
        #[inline]
        #[must_use]
        pub const fn empty() -> (out: Self)
            ensures
                out.spec_byte_len() == 0,
        {
            proof {
                vstd::prelude::reveal_strlit("");
            }
            Self { value: "" }
        }

        /// Validate `value` against [`MAX_CONTEXT_TOTAL_BYTES`] (`2 MiB`).
        #[inline]
        #[must_use]
        pub const fn try_new(value: &'static str) -> (out: Option<Self>)
            ensures
                (vstd::utf8::encode_utf8(value@).len() <= MAX_CONTEXT_TOTAL_BYTES) <==> out is Some,
                out matches Some(s) ==> s.spec_byte_len() == vstd::utf8::encode_utf8(value@).len(),
        {
            let bytes = value.as_bytes();
            if bytes.len() > MAX_CONTEXT_TOTAL_BYTES {
                return None;
            }
            Some(Self { value })
        }

        /// Borrow the validated static string slice (`len <= MAX_CONTEXT_TOTAL_BYTES`).
        #[inline]
        #[must_use]
        pub const fn as_str(self) -> (out: &'static str)
            ensures
                vstd::utf8::encode_utf8(out@).len() == self.spec_byte_len(),
                vstd::utf8::encode_utf8(out@).len() <= MAX_CONTEXT_TOTAL_BYTES,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.value
        }
    }

    /// Immutable, bounded sequence of context items.
    ///
    /// Every [`Context`] holds at most [`MAX_CONTEXT_ITEMS`] (`256`) items and at
    /// most [`MAX_CONTEXT_TOTAL_BYTES`] (`2 MiB`) total raw payload bytes by
    /// construction.
    #[derive(Debug)]
    pub struct Context<Item> {
        items: Vec<Item>,
        total_bytes: usize,
    }

    #[cfg(all(feature = "verus", verus_keep_ghost))]
    impl<Item> View for Context<Item> {
        type V = Seq<Item>;

        closed spec fn view(&self) -> Seq<Item> {
            self.items@
        }
    }

    impl<Item> Context<Item> {
        /// Structural invariant enforcing both `self.items@.len() <= MAX_CONTEXT_ITEMS`
        /// and `self.total_bytes <= MAX_CONTEXT_TOTAL_BYTES`.
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.items@.len() <= MAX_CONTEXT_ITEMS
                && self.total_bytes <= MAX_CONTEXT_TOTAL_BYTES
        }

        /// Specification accessor for the verified total raw item payload bytes.
        pub closed spec fn spec_total_bytes(self) -> nat {
            self.total_bytes as nat
        }

        /// Returns an empty [`Context`] with zero items and zero payload bytes.
        #[inline]
        #[must_use]
        pub fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
                out.spec_total_bytes() == 0,
        {
            Self { items: Vec::new(), total_bytes: 0 }
        }

        /// Verified internal constructor enforcing both [`MAX_CONTEXT_ITEMS`]
        /// and [`MAX_CONTEXT_TOTAL_BYTES`] for pre-accumulated `total_bytes`.
        #[inline]
        pub(crate) fn from_verified_parts(
            items: Vec<Item>,
            total_bytes: usize,
        ) -> (out: Result<Self, ContextError>)
            ensures
                out matches Ok(ctx) ==> (
                    ctx@ == items@
                    && items@.len() <= MAX_CONTEXT_ITEMS
                    && ctx.spec_total_bytes() == total_bytes as nat
                    && total_bytes <= MAX_CONTEXT_TOTAL_BYTES
                ),
                out matches Err(ContextError::LimitExceeded) ==> items@.len() > MAX_CONTEXT_ITEMS,
                out matches Err(ContextError::ByteLimitExceeded) ==> (
                    items@.len() <= MAX_CONTEXT_ITEMS && total_bytes > MAX_CONTEXT_TOTAL_BYTES
                ),
                out matches Err(err) ==> (
                    err == ContextError::LimitExceeded || err == ContextError::ByteLimitExceeded
                ),
        {
            if items.len() > MAX_CONTEXT_ITEMS {
                return Err(ContextError::LimitExceeded);
            }
            if total_bytes > MAX_CONTEXT_TOTAL_BYTES {
                return Err(ContextError::ByteLimitExceeded);
            }
            Ok(Self { items, total_bytes })
        }

        /// Verified internal constructor for a single item whose byte size is
        /// already proven `<= MAX_CONTEXT_TOTAL_BYTES`.
        #[inline]
        #[must_use]
        #[expect(
            clippy::vec_init_then_push,
            reason = "Verus verifies Vec::with_capacity + push directly without vec! macro expansion"
        )]
        pub(crate) fn from_bounded_singleton(item: Item, total_bytes: usize) -> (out: Self)
            requires
                total_bytes <= MAX_CONTEXT_TOTAL_BYTES,
            ensures
                out@.len() == 1,
                out@[0] == item,
                out.spec_total_bytes() == total_bytes as nat,
        {
            let mut items = Vec::with_capacity(1);
            items.push(item);
            Self { items, total_bytes }
        }

        /// Returns the immutable slice of items in this [`Context`].
        #[inline]
        #[must_use]
        pub fn items(&self) -> (out: &[Item])
            ensures
                out@ == self@,
                out@.len() <= MAX_CONTEXT_ITEMS,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.items.as_slice()
        }

        /// Returns the number of items in this [`Context`].
        #[inline]
        #[must_use]
        pub fn len(&self) -> (out: usize)
            ensures
                out as nat == self@.len(),
                out <= MAX_CONTEXT_ITEMS,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.items.len()
        }

        /// Returns `true` when this [`Context`] contains zero items.
        #[inline]
        #[must_use]
        pub fn is_empty(&self) -> (out: bool)
            ensures
                out <==> self@.len() == 0,
        {
            self.items.is_empty()
        }

        /// Returns the verified total raw payload bytes across all items in this
        /// [`Context`] (`0..=MAX_CONTEXT_TOTAL_BYTES`).
        #[inline]
        #[must_use]
        pub const fn total_payload_bytes(&self) -> (out: usize)
            ensures
                out as nat == self.spec_total_bytes(),
                out <= MAX_CONTEXT_TOTAL_BYTES,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.total_bytes
        }
    }
}

impl<Item: PartialEq> PartialEq for Context<Item> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.items == other.items
    }
}

impl<Item: Eq> Eq for Context<Item> {}

impl<Item: Hash> Hash for Context<Item> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.items.hash(state);
    }
}

impl<Item: Clone> Clone for Context<Item> {
    #[inline]
    fn clone(&self) -> Self {
        Self { items: self.items.clone(), total_bytes: self.total_bytes }
    }
}

impl<Item> Default for Context<Item> {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl Context<alloc::string::String> {
    /// Construct a single-item [`Context<alloc::string::String>`] from a
    /// pre-validated [`BoundedStaticStr`] (`len <= MAX_CONTEXT_TOTAL_BYTES`).
    #[inline]
    #[must_use]
    pub fn from_static_str(label: BoundedStaticStr) -> Self {
        let s = label.as_str();
        Self::from_bounded_singleton(alloc::string::ToString::to_string(s), s.len())
    }
}

/// Payload byte-accounting and canonical byte-encoding contract for items stored
/// inside a [`Context`].
///
/// Implementations report the logical raw byte size of one item so both
/// in-memory and durable stores enforce the exact same
/// [`MAX_CONTEXT_TOTAL_BYTES`] cap deterministically, and feed a deterministic,
/// platform-independent canonical byte stream for durable content digests
/// without depending on Rust's `std::hash::Hash`.
pub trait ContextItemBytes {
    /// Return the logical raw payload byte count of this context item.
    fn context_item_bytes(&self) -> usize;

    /// Feed a deterministic, platform-independent canonical byte encoding of
    /// this context item into `sink`.
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8]));
}

impl ContextItemBytes for str {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        self.len()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        let len = u64::try_from(self.len()).unwrap_or(u64::MAX);
        sink(&len.to_le_bytes());
        sink(self.as_bytes());
    }
}

impl ContextItemBytes for [u8] {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        self.len()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        let len = u64::try_from(self.len()).unwrap_or(u64::MAX);
        sink(&len.to_le_bytes());
        sink(self);
    }
}

impl ContextItemBytes for alloc::string::String {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        self.len()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        self.as_str().feed_canonical_bytes(sink);
    }
}

impl ContextItemBytes for Vec<u8> {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        self.len()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        self.as_slice().feed_canonical_bytes(sink);
    }
}

impl<T: ContextItemBytes + ?Sized> ContextItemBytes for &T {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        (**self).context_item_bytes()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        (**self).feed_canonical_bytes(sink);
    }
}

impl<T: ContextItemBytes + ?Sized> ContextItemBytes for alloc::boxed::Box<T> {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        (**self).context_item_bytes()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        (**self).feed_canonical_bytes(sink);
    }
}

impl<T: ContextItemBytes + alloc::borrow::ToOwned + ?Sized> ContextItemBytes
    for alloc::borrow::Cow<'_, T>
{
    #[inline]
    fn context_item_bytes(&self) -> usize {
        (**self).context_item_bytes()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        (**self).feed_canonical_bytes(sink);
    }
}

impl<T: ContextItemBytes> ContextItemBytes for Option<T> {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        self.as_ref().map_or(0, ContextItemBytes::context_item_bytes)
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        match self {
            None => sink(&[0u8]),
            Some(value) => {
                sink(&[1u8]);
                value.feed_canonical_bytes(sink);
            }
        }
    }
}

macro_rules! impl_le_int_context_item_bytes {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl ContextItemBytes for $ty {
                #[inline]
                fn context_item_bytes(&self) -> usize {
                    core::mem::size_of::<Self>()
                }

                #[inline]
                fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
                    sink(&self.to_le_bytes());
                }
            }
        )+
    };
}

impl_le_int_context_item_bytes!(u8, u16, u32, u64, u128, i8, i16, i32, i64, i128);

impl ContextItemBytes for usize {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        core::mem::size_of::<Self>()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        sink(&u64::try_from(*self).unwrap_or(u64::MAX).to_le_bytes());
    }
}

impl ContextItemBytes for isize {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        core::mem::size_of::<Self>()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        sink(&i64::try_from(*self).unwrap_or(i64::MAX).to_le_bytes());
    }
}

impl ContextItemBytes for bool {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        core::mem::size_of::<Self>()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        sink(&[u8::from(*self)]);
    }
}

impl ContextItemBytes for char {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        core::mem::size_of::<Self>()
    }

    #[inline]
    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        sink(&u32::from(*self).to_le_bytes());
    }
}

impl ContextItemBytes for () {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        0
    }

    #[inline]
    fn feed_canonical_bytes(&self, _sink: &mut dyn FnMut(&[u8])) {}
}

verin::verus! {
    /// Checks store entry capacity before admitting one new distinct entry,
    /// proving zero overflow on `current_len + 1`.
    pub(crate) fn check_store_capacity(current_len: usize) -> (out: Result<usize, ContextError>)
        ensures
            out matches Ok(next_len) ==> (
                current_len < MAX_CONTEXT_STORE_ENTRIES
                && next_len == current_len + 1
                && next_len <= MAX_CONTEXT_STORE_ENTRIES
            ),
            out matches Err(err) ==> (
                err == ContextError::StoreCapacityExceeded
                && current_len >= MAX_CONTEXT_STORE_ENTRIES
            ),
    {
        if current_len >= MAX_CONTEXT_STORE_ENTRIES {
            return Err(ContextError::StoreCapacityExceeded);
        }
        Ok(current_len + 1)
    }

    /// Accumulates one item's payload byte size against [`MAX_CONTEXT_TOTAL_BYTES`]
    /// without overflowing `usize`.
    pub(crate) fn checked_add_payload_bytes(
        total: usize,
        item_bytes: usize,
    ) -> (out: Result<usize, ContextError>)
        requires
            total <= MAX_CONTEXT_TOTAL_BYTES,
        ensures
            out matches Ok(next) ==> (
                next as nat == total as nat + item_bytes as nat
                && next <= MAX_CONTEXT_TOTAL_BYTES
            ),
            out matches Err(err) ==> (
                err == ContextError::ByteLimitExceeded
                && total as nat + item_bytes as nat > MAX_CONTEXT_TOTAL_BYTES
            ),
    {
        if item_bytes > MAX_CONTEXT_TOTAL_BYTES - total {
            return Err(ContextError::ByteLimitExceeded);
        }
        Ok(total + item_bytes)
    }
    /// Spec sum of item payload byte sizes over `sizes[0..n]`.
    pub open spec fn spec_sum_bytes(sizes: Seq<usize>, n: nat) -> nat
        decreases n,
    {
        if n == 0 {
            0
        } else {
            spec_sum_bytes(sizes, (n - 1) as nat) + sizes[(n - 1) as int] as nat
        }
    }

    /// Monotonicity lemma: a prefix byte sum never exceeds the full byte sum.
    proof fn lemma_sum_bytes_monotone(sizes: Seq<usize>, k: nat, n: nat)
        requires
            k <= n,
            n <= sizes.len(),
        ensures
            spec_sum_bytes(sizes, k) <= spec_sum_bytes(sizes, n),
        decreases n - k,
    {
        if k < n {
            lemma_sum_bytes_monotone(sizes, k, (n - 1) as nat);
        }
    }

    /// Verified streaming payload-byte accumulator bounded by [`MAX_CONTEXT_TOTAL_BYTES`].
    pub(crate) struct PayloadByteAccumulator {
        total: usize,
    }

    impl PayloadByteAccumulator {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.total <= MAX_CONTEXT_TOTAL_BYTES
        }

        /// Specification accessor for the accumulated raw byte count.
        pub closed spec fn spec_total(self) -> nat {
            self.total as nat
        }

        /// Creates a zero-byte accumulator.
        #[inline]
        pub(crate) const fn new() -> (out: Self)
            ensures
                out.spec_total() == 0,
        {
            Self { total: 0 }
        }

        /// Streams one item's payload byte size into the accumulator without
        /// overflowing `usize` or exceeding [`MAX_CONTEXT_TOTAL_BYTES`].
        #[inline]
        pub(crate) fn add_item_bytes(
            &mut self,
            item_bytes: usize,
        ) -> (out: Result<(), ContextError>)
            ensures
                out matches Ok(()) ==> (
                    final(self).spec_total() == old(self).spec_total() + item_bytes as nat
                    && final(self).spec_total() <= MAX_CONTEXT_TOTAL_BYTES
                ),
                out matches Err(err) ==> (
                    err == ContextError::ByteLimitExceeded
                    && old(self).spec_total() + item_bytes as nat > MAX_CONTEXT_TOTAL_BYTES
                    && final(self).spec_total() == old(self).spec_total()
                ),
        {
            proof {
                vstd::prelude::use_type_invariant(&*self);
            }
            match checked_add_payload_bytes(self.total, item_bytes) {
                Ok(next) => {
                    self.total = next;
                    Ok(())
                }
                Err(err) => Err(err),
            }
        }

        /// Returns the verified accumulated payload byte count.
        #[inline]
        pub(crate) const fn total(&self) -> (out: usize)
            ensures
                out as nat == self.spec_total(),
                out <= MAX_CONTEXT_TOTAL_BYTES,
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            self.total
        }
    }

    /// Accumulates all item payload byte sizes against [`MAX_CONTEXT_TOTAL_BYTES`]
    /// without overflowing `usize`, accepting iff the exact sum does not exceed
    /// [`MAX_CONTEXT_TOTAL_BYTES`].
    pub(crate) fn checked_total_payload_bytes(
        sizes: &[usize],
    ) -> (out: Result<usize, ContextError>)
        ensures
            out matches Ok(total) ==> (
                total as nat == spec_sum_bytes(sizes@, sizes@.len())
                && total <= MAX_CONTEXT_TOTAL_BYTES
            ),
            out matches Err(err) ==> (
                err == ContextError::ByteLimitExceeded
                && spec_sum_bytes(sizes@, sizes@.len()) > MAX_CONTEXT_TOTAL_BYTES
            ),
    {
        let mut acc = PayloadByteAccumulator::new();
        let mut i: usize = 0;
        while i < sizes.len()
            invariant
                i <= sizes@.len(),
                acc.spec_total() == spec_sum_bytes(sizes@, i as nat),
            decreases sizes@.len() - i,
        {
            let item_bytes = sizes[i];
            match acc.add_item_bytes(item_bytes) {
                Ok(()) => {}
                Err(err) => {
                    proof {
                        assert(
                            spec_sum_bytes(sizes@, (i + 1) as nat)
                                == acc.spec_total() + item_bytes as nat
                        );
                        lemma_sum_bytes_monotone(sizes@, (i + 1) as nat, sizes@.len());
                    }
                    return Err(err);
                }
            }
            i += 1;
        }
        Ok(acc.total())
    }

    /// `true` when the contract of `size_of` allows only `size(item)` as the result for `item`.
    ///
    /// No `size` fits a `size_of` whose contract leaves its result open.
    #[verifier::prophetic]
    pub(crate) closed spec fn spec_has_sizes<Item, F: Fn(&Item) -> usize>(
        size_of: F,
        size: spec_fn(Item) -> nat,
    ) -> bool {
        forall|item: &Item, bytes: usize|
            #[trigger] size_of.ensures((item,), bytes) ==> bytes == size(*item)
    }

    /// Streams raw payload byte counts across borrowed `slices` directly into
    /// [`PayloadByteAccumulator`] without allocating an intermediate `Vec`,
    /// exiting immediately on the first item that overflows [`MAX_CONTEXT_TOTAL_BYTES`].
    pub(crate) fn checked_slices_byte_limit_streaming<Item, F: Fn(&Item) -> usize>(
        slices: &[&[Item]],
        size_of: F,
    ) -> (out: Result<usize, ContextError>)
        requires
            forall|x: &Item| #[trigger] size_of.requires((x,)),
        ensures
            out matches Ok(total) ==> total <= MAX_CONTEXT_TOTAL_BYTES,
            out matches Err(err) ==> err == ContextError::ByteLimitExceeded,
            forall|size: spec_fn(Item) -> nat| #[trigger] spec_has_sizes(size_of, size) ==> {
                let bytes = spec_item_bytes(spec_concat_slices(spec_slice_views(slices@)), size);
                match out {
                    Ok(total) => total == bytes,
                    Err(_) => bytes > MAX_CONTEXT_TOTAL_BYTES,
                }
            },
    {
        let mut acc = PayloadByteAccumulator::new();
        let mut s: usize = 0;
        while s < slices.len()
            invariant
                s <= slices@.len(),
                forall|x: &Item| #[trigger] size_of.requires((x,)),
                forall|size: spec_fn(Item) -> nat| #[trigger] spec_has_sizes(size_of, size)
                    ==> acc.spec_total() == spec_item_bytes(
                        spec_concat_slices_upto(spec_slice_views(slices@), s as int),
                        size,
                    ),
            decreases slices@.len() - s,
        {
            let slice = slices[s];
            let mut i: usize = 0;
            while i < slice.len()
                invariant
                    i <= slice@.len(),
                    forall|x: &Item| #[trigger] size_of.requires((x,)),
                    s < slices@.len(),
                    slice@ == slices@[s as int]@,
                    forall|size: spec_fn(Item) -> nat| #[trigger] spec_has_sizes(size_of, size)
                        ==> acc.spec_total() == spec_item_bytes(
                            spec_concat_slices_upto(spec_slice_views(slices@), s as int)
                                + slice@.subrange(0, i as int),
                            size,
                        ),
                decreases slice@.len() - i,
            {
                let item_bytes = size_of(&slice[i]);
                proof {
                    let views = spec_slice_views(slices@);
                    let before = spec_concat_slices_upto(views, s as int);
                    let next = before + slice@.subrange(0, i + 1);
                    assert(next =~= (before + slice@.subrange(0, i as int)).push(slice@[i as int]));
                    lemma_concat_slices_upto_prefix(views, s + 1, views.len() as int);
                    let all = spec_concat_slices(views);
                    assert(spec_concat_slices_upto(views, s + 1) =~= before + slice@);
                    assert((before + slice@).subrange(0, next.len() as int) =~= next);
                    let rest = all.subrange(next.len() as int, all.len() as int);
                    assert(all.subrange(0, next.len() as int) =~= next) by {
                        let start = before + slice@;
                        assert(all.subrange(0, start.len() as int).subrange(0, next.len() as int)
                            =~= all.subrange(0, next.len() as int));
                    };
                    assert(all =~= next + rest);
                    assert forall|size: spec_fn(Item) -> nat|
                        #[trigger] spec_has_sizes(size_of, size) implies
                        acc.spec_total() + item_bytes == spec_item_bytes(next, size)
                        && spec_item_bytes(next, size)
                            <= spec_item_bytes(all, size) by {
                        lemma_item_bytes_push(
                            before + slice@.subrange(0, i as int),
                            slice@[i as int],
                            size,
                        );
                        lemma_item_bytes_prefix(next, rest, size);
                    }
                }
                match acc.add_item_bytes(item_bytes) {
                    Ok(()) => {}
                    Err(err) => return Err(err),
                }
                i += 1;
            }
            proof {
                assert(slice@.subrange(0, slice@.len() as int) =~= slice@);
            }
            s += 1;
        }
        Ok(acc.total())
    }

    /// Computes the length of the longest common prefix across all `inputs`.
    ///
    /// Returns `0` when `inputs` is empty. Under Verus, proves directly on the
    /// shipped generic implementation that every input has length at least `out`,
    /// and for any `Item: Eq` obeying concrete equality (`obeys_concrete_eq`),
    /// `out` equals the unique maximal longest common prefix length
    /// `spec_common_prefix_len`.
    #[must_use]
    pub fn common_prefix_len<Item: Eq>(inputs: &[&[Item]]) -> (out: usize)
        ensures
            inputs@.len() == 0 ==> out == 0,
            inputs@.len() > 0 ==> (
                forall|k: int| 0 <= k && k < inputs@.len() ==> out <= (#[trigger] inputs@[k])@.len()
            ),
            (inputs@.len() > 0 && obeys_concrete_eq::<Item>()) ==> (
                out as int == spec_common_prefix_len(spec_slice_views(inputs@))
                && spec_is_common_prefix(spec_slice_views(inputs@), out as int)
                && spec_is_maximal_common_prefix(spec_slice_views(inputs@), out as int)
            ),
    {
        if inputs.is_empty() {
            return 0;
        }
        let first = inputs[0];
        let mut prefix_len: usize = first.len();
        let mut idx: usize = 1;
        proof {
            if obeys_concrete_eq::<Item>() {
                reveal(obeys_concrete_eq);
                let init = spec_slice_views(inputs@).subrange(0, 1);
                assert(init[0] == first@);
                assert(init[0].len() == prefix_len as int);
            }
        }
        while idx < inputs.len()
            invariant
                1 <= idx && idx <= inputs@.len(),
                first@ == inputs@[0]@,
                prefix_len <= first@.len(),
                forall|k: int| 0 <= k && k < idx ==> prefix_len <= (#[trigger] inputs@[k])@.len(),
                obeys_concrete_eq::<Item>() ==> (
                    spec_is_common_prefix(
                        spec_slice_views(inputs@).subrange(0, idx as int),
                        prefix_len as int,
                    )
                    && spec_is_maximal_common_prefix(
                        spec_slice_views(inputs@).subrange(0, idx as int),
                        prefix_len as int,
                    )
                ),
            decreases inputs@.len() - idx,
        {
            let other = inputs[idx];
            let limit = if prefix_len <= other.len() { prefix_len } else { other.len() };
            let mut matched: usize = 0;
            while matched < limit && first[matched] == other[matched]
                invariant
                    matched <= limit,
                    limit <= prefix_len,
                    limit <= other@.len(),
                    prefix_len <= first@.len(),
                    obeys_concrete_eq::<Item>() ==> (
                        forall|i: int| 0 <= i && i < matched ==> #[trigger] other@[i] == first@[i]
                    ),
                decreases limit - matched,
            {
                proof {
                    if obeys_concrete_eq::<Item>() {
                        reveal(obeys_concrete_eq);
                    }
                }
                matched += 1;
            }
            proof {
                if obeys_concrete_eq::<Item>() {
                    let prev_len = prefix_len as int;
                    let prev_sub = spec_slice_views(inputs@).subrange(0, idx as int);
                    reveal(obeys_concrete_eq);
                    let next_sub = spec_slice_views(inputs@).subrange(0, (idx + 1) as int);
                    assert(next_sub[0] == first@);
                    assert(prev_sub[0] == first@);
                    assert(next_sub[idx as int] == other@);
                    assert forall|k: int|
                        #![trigger next_sub[k]]
                        0 <= k && k < next_sub.len() implies (
                            matched as int <= next_sub[k].len()
                            && (forall|i: int|
                                0 <= i && i < matched as int
                                    ==> #[trigger] next_sub[k][i] == next_sub[0][i])
                        ) by {
                        if k < idx as int {
                            assert(prev_sub[k] == next_sub[k]);
                            assert(matched as int <= prev_len);
                            assert forall|i: int|
                                0 <= i && i < matched as int
                                implies #[trigger] next_sub[k][i] == next_sub[0][i] by {
                                assert(prev_sub[k][i] == prev_sub[0][i]);
                            };
                        } else {
                            assert(next_sub[k] == other@);
                        }
                    };
                    if matched < limit {
                        assert(other@[matched as int] != first@[matched as int]);
                        assert(
                            next_sub[idx as int][matched as int] != next_sub[0][matched as int]
                        );
                    } else if prev_len > other@.len() {
                        assert(matched as int == other@.len());
                        assert(next_sub[idx as int].len() == matched as int);
                    } else {
                        assert(matched as int == prev_len);
                        if exists|k: int|
                            0 <= k && k < prev_sub.len() && (#[trigger] prev_sub[k]).len() == prev_len
                        {
                            let k = choose|k: int|
                                0 <= k && k < prev_sub.len()
                                    && (#[trigger] prev_sub[k]).len() == prev_len;
                            assert(next_sub[k] == prev_sub[k]);
                            assert(next_sub[k].len() == matched as int);
                        } else {
                            let k = choose|k: int|
                                0 <= k && k < prev_sub.len()
                                    && prev_len < (#[trigger] prev_sub[k]).len()
                                    && prev_len < prev_sub[0].len()
                                    && prev_sub[k][prev_len] != prev_sub[0][prev_len];
                            assert(next_sub[k] == prev_sub[k]);
                            assert(
                                next_sub[k][matched as int] != next_sub[0][matched as int]
                            );
                        }
                    }
                }
            }
            prefix_len = matched;
            idx += 1;
        }
        proof {
            if obeys_concrete_eq::<Item>() {
                let views = spec_slice_views(inputs@);
                assert(views.subrange(0, views.len() as int) =~= views);
                lemma_common_prefix_unique(views, prefix_len as int);
            }
        }
        prefix_len
    }

    /// Return the first `prefix_len` items of the first slice, then the items of each slice
    /// after its first `prefix_len`.
    fn join_parts<'a, Item>(slices: &[&'a [Item]], prefix_len: usize) -> (parts: Vec<&'a [Item]>)
        requires
            slices@.len() > 0,
            forall|k: int|
                0 <= k && k < slices@.len() ==> prefix_len <= (#[trigger] slices@[k])@.len(),
        ensures
            spec_concat_slices(spec_slice_views(parts@))
                == slices@[0]@.subrange(0, prefix_len as int)
                    + spec_suffix_concat(spec_slice_views(slices@), prefix_len as int),
    {
        let mut parts = Vec::with_capacity(slices.len().saturating_add(1));
        parts.push(slices[0].split_at(prefix_len).0);
        let mut idx: usize = 0;
        proof {
            let views = spec_slice_views(parts@);
            assert(spec_concat_slices_upto(views, 0) =~= Seq::<Item>::empty());
            assert(spec_concat_slices(views) =~= slices@[0]@.subrange(0, prefix_len as int));
        }
        while idx < slices.len()
            invariant
                idx <= slices@.len(),
                slices@.len() > 0,
                forall|k: int|
                    0 <= k && k < slices@.len() ==> prefix_len <= (#[trigger] slices@[k])@.len(),
                parts@.len() == idx + 1,
                spec_concat_slices(spec_slice_views(parts@))
                    =~= slices@[0]@.subrange(0, prefix_len as int)
                        + spec_suffix_concat_upto(
                            spec_slice_views(slices@),
                            prefix_len as int,
                            idx as int,
                        ),
            decreases slices@.len() - idx,
        {
            let part = slices[idx].split_at(prefix_len).1;
            proof {
                let views = spec_slice_views(parts@);
                lemma_concat_slices_push(views, part@);
                assert(spec_slice_views(parts@.push(part)) =~= views.push(part@));
            }
            parts.push(part);
            idx += 1;
        }
        parts
    }

    /// Total item count and total payload bytes of `slices`, when one [`Context`] can hold
    /// them all.
    pub(crate) fn checked_slices_limits<Item, F: Fn(&Item) -> usize>(
        slices: &[&[Item]],
        size_of: F,
    ) -> (out: Result<(usize, usize), ContextError>)
        requires
            forall|x: &Item| #[trigger] size_of.requires((x,)),
        ensures
            out matches Ok((items, bytes)) ==> (
                items as nat == spec_concat_slices(spec_slice_views(slices@)).len()
                && items <= MAX_CONTEXT_ITEMS
                && bytes <= MAX_CONTEXT_TOTAL_BYTES
            ),
            forall|size: spec_fn(Item) -> nat| #[trigger] spec_has_sizes(size_of, size) ==> {
                let bytes = spec_item_bytes(spec_concat_slices(spec_slice_views(slices@)), size);
                match out {
                    Ok((_, total)) => total == bytes,
                    Err(ContextError::ByteLimitExceeded) => bytes > MAX_CONTEXT_TOTAL_BYTES,
                    Err(_) => true,
                }
            },
            out matches Err(ContextError::LimitExceeded) ==> (
                spec_concat_slices(spec_slice_views(slices@)).len() > MAX_CONTEXT_ITEMS
            ),
            out matches Err(ContextError::ByteLimitExceeded) ==> (
                spec_concat_slices(spec_slice_views(slices@)).len() <= MAX_CONTEXT_ITEMS
            ),
            out matches Err(err) ==> (
                err == ContextError::LimitExceeded || err == ContextError::ByteLimitExceeded
            ),
    {
        let mut total_len: usize = 0;
        let mut s_idx: usize = 0;
        while s_idx < slices.len()
            invariant
                s_idx <= slices@.len(),
                total_len <= MAX_CONTEXT_ITEMS,
                total_len as nat
                    == spec_concat_slices_upto(spec_slice_views(slices@), s_idx as int).len(),
            decreases slices@.len() - s_idx,
        {
            let slice = slices[s_idx];
            if slice.len() > MAX_CONTEXT_ITEMS - total_len {
                proof {
                    let views = spec_slice_views(slices@);
                    lemma_concat_slices_upto_step(views, (s_idx + 1) as int);
                    lemma_concat_slices_upto_prefix(views, (s_idx + 1) as int, views.len() as int);
                }
                return Err(ContextError::LimitExceeded);
            }
            total_len += slice.len();
            s_idx += 1;
            proof {
                lemma_concat_slices_upto_step(spec_slice_views(slices@), s_idx as int);
            }
        }
        #[expect(
            clippy::question_mark,
            reason = "Verus requires explicit match instead of ? inside verin::verus!"
        )]
        let total_bytes = match checked_slices_byte_limit_streaming(slices, size_of) {
            Ok(bytes) => bytes,
            Err(err) => return Err(err),
        };
        Ok((total_len, total_bytes))
    }

    /// Clone the items of `slices` in order into one vector.
    ///
    /// `capacity` is the number of items, and only saves reallocations.
    fn clone_slices<Item: Clone>(slices: &[&[Item]], capacity: usize) -> (joined: Vec<Item>)
        ensures
            joined@.len() == spec_concat_slices(spec_slice_views(slices@)).len(),
            obeys_clone_eq::<Item>() ==> joined@ =~= spec_concat_slices(spec_slice_views(slices@)),
    {
        let mut joined: Vec<Item> = Vec::with_capacity(capacity);
        let mut p_idx: usize = 0;
        while p_idx < slices.len()
            invariant
                p_idx <= slices@.len(),
                joined@.len()
                    == spec_concat_slices_upto(spec_slice_views(slices@), p_idx as int).len(),
                obeys_clone_eq::<Item>()
                    ==> joined@
                        =~= spec_concat_slices_upto(spec_slice_views(slices@), p_idx as int),
            decreases slices@.len() - p_idx,
        {
            let slice = slices[p_idx];
            let mut i_idx: usize = 0;
            while i_idx < slice.len()
                invariant
                    p_idx < slices@.len(),
                    slice@ == slices@[p_idx as int]@,
                    i_idx <= slice@.len(),
                    joined@.len()
                        == spec_concat_slices_upto(spec_slice_views(slices@), p_idx as int)
                            .len() + i_idx,
                    obeys_clone_eq::<Item>() ==> (
                        joined@
                            =~= spec_concat_slices_upto(spec_slice_views(slices@), p_idx as int)
                                + slice@.subrange(0, i_idx as int)
                    ),
                decreases slice@.len() - i_idx,
            {
                let cloned_item = slice[i_idx].clone();
                proof {
                    assert(cloned(slice@[i_idx as int], cloned_item));
                }
                joined.push(cloned_item);
                i_idx += 1;
                proof {
                    if obeys_clone_eq::<Item>() {
                        assert(cloned_item == slice@[(i_idx - 1) as int]);
                        assert(
                            joined@
                                =~= spec_concat_slices_upto(
                                    spec_slice_views(slices@),
                                    p_idx as int,
                                ) + slice@.subrange(0, i_idx as int)
                        );
                    }
                }
            }
            p_idx += 1;
            proof {
                let views = spec_slice_views(slices@);
                lemma_concat_slices_upto_step(views, p_idx as int);
                if obeys_clone_eq::<Item>() {
                    assert(slice@.subrange(0, slice@.len() as int) =~= slice@);
                    assert(joined@ =~= spec_concat_slices_upto(views, p_idx as int));
                }
            }
        }
        joined
    }

    /// Borrowed item slices that fit in one [`Context`] when they are joined in order.
    ///
    /// The only constructor checks [`MAX_CONTEXT_ITEMS`] and [`MAX_CONTEXT_TOTAL_BYTES`], so
    /// code that holds a [`BoundedSlices`] cannot have left a limit out. The byte size of an
    /// item must not change while it is borrowed here, and a clone must have the same size.
    #[derive(Debug)]
    pub struct BoundedSlices<'a, Item> {
        slices: Vec<&'a [Item]>,
        total_len: usize,
        total_bytes: usize,
    }

    impl<'a, Item> BoundedSlices<'a, Item> {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            spec_concat_slices(spec_slice_views(self.slices@)).len() <= MAX_CONTEXT_ITEMS
                && self.total_bytes <= MAX_CONTEXT_TOTAL_BYTES
        }

        /// Specification of the joined items.
        pub closed spec fn spec_items(self) -> Seq<Item> {
            spec_concat_slices(spec_slice_views(self.slices@))
        }

        /// Specification of the payload bytes of all items.
        pub closed spec fn spec_total_bytes(self) -> nat {
            self.total_bytes as nat
        }

        /// Check both limits before any item is cloned.
        pub(crate) fn try_new_with_size_fn<F: Fn(&Item) -> usize>(
            slices: Vec<&'a [Item]>,
            size_of: F,
        ) -> (out: Result<Self, ContextError>)
            requires
                forall|x: &Item| #[trigger] size_of.requires((x,)),
            ensures
                ({
                    let items = spec_concat_slices(spec_slice_views(slices@));
                    match out {
                        Ok(bounded) => bounded.spec_items() == items
                            && items.len() <= MAX_CONTEXT_ITEMS
                            && bounded.spec_total_bytes() <= MAX_CONTEXT_TOTAL_BYTES
                            && forall|size: spec_fn(Item) -> nat|
                                #[trigger] spec_has_sizes(size_of, size)
                                    ==> bounded.spec_total_bytes() == spec_item_bytes(items, size),
                        Err(ContextError::LimitExceeded) => items.len() > MAX_CONTEXT_ITEMS,
                        Err(err) => err == ContextError::ByteLimitExceeded
                            && items.len() <= MAX_CONTEXT_ITEMS
                            && forall|size: spec_fn(Item) -> nat|
                                #[trigger] spec_has_sizes(size_of, size)
                                    ==> spec_item_bytes(items, size) > MAX_CONTEXT_TOTAL_BYTES,
                    }
                }),
        {
            match checked_slices_limits(slices.as_slice(), size_of) {
                Ok((total_len, total_bytes)) => Ok(Self { slices, total_len, total_bytes }),
                Err(err) => Err(err),
            }
        }
    }

    impl<Item: Clone> BoundedSlices<'_, Item> {
        /// Clone the items in order into a [`Context`].
        #[must_use]
        pub fn to_context(&self) -> (out: Context<Item>)
            ensures
                out@.len() == self.spec_items().len(),
                obeys_clone_eq::<Item>() ==> out@ =~= self.spec_items(),
                out.spec_total_bytes() == self.spec_total_bytes(),
        {
            proof {
                vstd::prelude::use_type_invariant(self);
            }
            Context { items: clone_slices(self.slices.as_slice(), self.total_len), total_bytes: self.total_bytes }
        }
    }

    impl<Item: Clone> Context<Item> {
        /// Verified generic concatenation of borrowed `slices`, enforcing both
        /// [`MAX_CONTEXT_ITEMS`] and [`MAX_CONTEXT_TOTAL_BYTES`] before cloning
        /// any item.
        pub(crate) fn try_from_slices_with_size_fn<F: Fn(&Item) -> usize>(
            slices: &[&[Item]],
            size_of: F,
        ) -> (out: Result<Self, ContextError>)
            requires
                forall|x: &Item| #[trigger] size_of.requires((x,)),
            ensures
                out matches Ok(ctx) ==> (
                    ctx@.len() <= MAX_CONTEXT_ITEMS
                    && ctx@.len() == spec_concat_slices(spec_slice_views(slices@)).len()
                    && ctx.spec_total_bytes() <= MAX_CONTEXT_TOTAL_BYTES
                    && (obeys_clone_eq::<Item>()
                        ==> ctx@ =~= spec_concat_slices(spec_slice_views(slices@)))
                ),
                forall|size: spec_fn(Item) -> nat| #[trigger] spec_has_sizes(size_of, size) ==> {
                    let bytes =
                        spec_item_bytes(spec_concat_slices(spec_slice_views(slices@)), size);
                    match out {
                        Ok(ctx) => ctx.spec_total_bytes() == bytes,
                        Err(ContextError::ByteLimitExceeded) => bytes > MAX_CONTEXT_TOTAL_BYTES,
                        Err(_) => true,
                    }
                },
                out matches Err(ContextError::LimitExceeded) ==> (
                    spec_concat_slices(spec_slice_views(slices@)).len() > MAX_CONTEXT_ITEMS
                ),
                out matches Err(ContextError::ByteLimitExceeded) ==> (
                    spec_concat_slices(spec_slice_views(slices@)).len() <= MAX_CONTEXT_ITEMS
                ),
                out matches Err(err) ==> (
                    err == ContextError::LimitExceeded || err == ContextError::ByteLimitExceeded
                ),
        {
            #[expect(
                clippy::question_mark,
                reason = "Verus requires explicit match instead of ? inside verin::verus!"
            )]
            let (total_len, total_bytes) = match checked_slices_limits(slices, size_of) {
                Ok(totals) => totals,
                Err(err) => return Err(err),
            };
            let joined = clone_slices(slices, total_len);
            Ok(Self { items: joined, total_bytes })
        }

        /// Verified generic [`Context::extend`] enforcing both
        /// [`MAX_CONTEXT_ITEMS`] and [`MAX_CONTEXT_TOTAL_BYTES`] on borrowed
        /// slices before cloning any item.
        pub(crate) fn extend_with_size_fn<F: Fn(&Item) -> usize>(
            &self,
            suffix: &[Item],
            size_of: F,
        ) -> (out: Result<Self, ContextError>)
            requires
                forall|x: &Item| #[trigger] size_of.requires((x,)),
            ensures
                out matches Ok(ctx) ==> (
                    ctx@.len() == self@.len() + suffix@.len()
                    && ctx@.len() <= MAX_CONTEXT_ITEMS
                    && ctx.spec_total_bytes() <= MAX_CONTEXT_TOTAL_BYTES
                    && (obeys_clone_eq::<Item>() ==> ctx@ =~= self@ + suffix@)
                ),
                forall|size: spec_fn(Item) -> nat| #[trigger] spec_has_sizes(size_of, size) ==> {
                    let bytes = spec_item_bytes(self@ + suffix@, size);
                    match out {
                        Ok(ctx) => ctx.spec_total_bytes() == bytes,
                        Err(ContextError::ByteLimitExceeded) => bytes > MAX_CONTEXT_TOTAL_BYTES,
                        Err(_) => true,
                    }
                },
                out matches Err(ContextError::LimitExceeded) ==> (
                    self@.len() + suffix@.len() > MAX_CONTEXT_ITEMS
                ),
                out matches Err(ContextError::ByteLimitExceeded) ==> (
                    self@.len() + suffix@.len() <= MAX_CONTEXT_ITEMS
                ),
                out matches Err(err) ==> (
                    err == ContextError::LimitExceeded || err == ContextError::ByteLimitExceeded
                ),
        {
            let base_items = self.items();
            let parts = [base_items, suffix];
            proof {
                let views = spec_slice_views(parts@);
                assert(views.len() == 2);
                assert(views[0] == base_items@);
                assert(views[1] == suffix@);
                assert(spec_concat_slices_upto(views, 0) =~= Seq::<Item>::empty());
                assert(spec_concat_slices_upto(views, 1) =~= base_items@);
                assert(spec_concat_slices(views) =~= base_items@ + suffix@);
            }
            Self::try_from_slices_with_size_fn(&parts, size_of)
        }
    }

    impl<Item: Clone + Eq> Context<Item> {
        /// Verified generic [`Context::join`] enforcing empty-input rejection,
        /// maximal common prefix extraction, exact declared port-order suffix
        /// concatenation, singleton identity, [`MAX_CONTEXT_ITEMS`], and
        /// [`MAX_CONTEXT_TOTAL_BYTES`] on borrowed slices before cloning.
        pub(crate) fn join_with_size_fn<F: Fn(&Item) -> usize>(
            inputs_in_port_order: &[&Self],
            size_of: F,
        ) -> (out: Result<Self, ContextError>)
            requires
                forall|x: &Item| #[trigger] size_of.requires((x,)),
            ensures
                inputs_in_port_order@.len() == 0 ==> out == Err(ContextError::EmptyJoin),
                out matches Err(ContextError::EmptyJoin) ==> inputs_in_port_order@.len() == 0,
                out matches Err(ContextError::LimitExceeded) ==> (
                    inputs_in_port_order@.len() > 0
                    && (obeys_concrete_eq::<Item>()
                        ==> spec_join(spec_context_views(inputs_in_port_order@)).len()
                            > MAX_CONTEXT_ITEMS)
                ),
                out matches Err(ContextError::ByteLimitExceeded) ==> (
                    inputs_in_port_order@.len() > 0
                    && (obeys_concrete_eq::<Item>()
                        ==> spec_join(spec_context_views(inputs_in_port_order@)).len()
                            <= MAX_CONTEXT_ITEMS)
                ),
                out matches Ok(ctx) ==> (
                    inputs_in_port_order@.len() > 0
                    && ctx@.len() <= MAX_CONTEXT_ITEMS
                    && ctx.spec_total_bytes() <= MAX_CONTEXT_TOTAL_BYTES
                    && ((obeys_concrete_eq::<Item>() && obeys_clone_eq::<Item>()) ==> (
                        ctx@ =~= spec_join(spec_context_views(inputs_in_port_order@))
                        && ({
                            let views = spec_context_views(inputs_in_port_order@);
                            let p = spec_common_prefix_len(views);
                            p <= ctx@.len()
                                && ctx@.subrange(0, p) =~= views[0].subrange(0, p)
                                && ctx@.subrange(p, ctx@.len() as int)
                                    =~= spec_suffix_concat(views, p)
                        })
                        && (inputs_in_port_order@.len() == 1
                            ==> ctx@ =~= inputs_in_port_order@[0]@)
                    ))
                ),
                forall|size: spec_fn(Item) -> nat| #[trigger] spec_has_sizes(size_of, size) ==> {
                    let bytes =
                        spec_item_bytes(spec_join(spec_context_views(inputs_in_port_order@)), size);
                    obeys_concrete_eq::<Item>() ==> match out {
                        Ok(ctx) => ctx.spec_total_bytes() == bytes,
                        Err(ContextError::ByteLimitExceeded) => bytes > MAX_CONTEXT_TOTAL_BYTES,
                        Err(_) => true,
                    }
                },
        {
            if inputs_in_port_order.is_empty() {
                return Err(ContextError::EmptyJoin);
            }
            let mut slices: Vec<&[Item]> = Vec::with_capacity(inputs_in_port_order.len());
            let mut s_idx: usize = 0;
            while s_idx < inputs_in_port_order.len()
                invariant
                    s_idx <= inputs_in_port_order@.len(),
                    slices@.len() == s_idx,
                    forall|k: int|
                        0 <= k && k < s_idx ==> (
                            (#[trigger] slices@[k])@ == spec_context_views(inputs_in_port_order@)[k]
                            && slices@[k]@.len() <= MAX_CONTEXT_ITEMS
                        ),
                decreases inputs_in_port_order@.len() - s_idx,
            {
                slices.push(inputs_in_port_order[s_idx].items());
                s_idx += 1;
            }
            proof {
                assert(spec_slice_views(slices@) =~= spec_context_views(inputs_in_port_order@));
            }
            let prefix_len = common_prefix_len(slices.as_slice());

            let first_slice = slices[0];
            let mut total_len: usize = prefix_len;
            let mut c_idx: usize = 0;
            proof {
                let views = spec_context_views(inputs_in_port_order@);
                assert(slices@[0]@.len() <= MAX_CONTEXT_ITEMS);
                assert(prefix_len <= MAX_CONTEXT_ITEMS);
                if obeys_concrete_eq::<Item>() {
                    assert(spec_is_common_prefix(views, prefix_len as int));
                    assert(views[0] == slices@[0]@);
                }
            }
            while c_idx < slices.len()
                invariant
                    c_idx <= slices@.len(),
                    slices@.len() == inputs_in_port_order@.len(),
                    inputs_in_port_order@.len() > 0,
                    spec_slice_views(slices@) =~= spec_context_views(inputs_in_port_order@),
                    forall|k: int|
                        0 <= k && k < slices@.len() ==> prefix_len <= (#[trigger] slices@[k])@.len(),
                    total_len <= MAX_CONTEXT_ITEMS,
                    total_len as int
                        == prefix_len as int
                            + spec_suffix_concat_upto(
                                spec_context_views(inputs_in_port_order@),
                                prefix_len as int,
                                c_idx as int,
                            ).len(),
                    obeys_concrete_eq::<Item>() ==> (
                        prefix_len as int
                            == spec_common_prefix_len(spec_context_views(inputs_in_port_order@))
                        && spec_is_common_prefix(
                            spec_context_views(inputs_in_port_order@),
                            prefix_len as int,
                        )
                    ),
                decreases slices@.len() - c_idx,
            {
                let slice = slices[c_idx];
                let suffix_len = slice.len() - prefix_len;
                if suffix_len > MAX_CONTEXT_ITEMS - total_len {
                    proof {
                        let views = spec_context_views(inputs_in_port_order@);
                        if obeys_concrete_eq::<Item>() {
                            lemma_suffix_concat_upto_step(
                                views,
                                prefix_len as int,
                                (c_idx + 1) as int,
                            );
                            lemma_suffix_concat_upto_mono(
                                views,
                                prefix_len as int,
                                (c_idx + 1) as int,
                                views.len() as int,
                            );
                            assert(
                                views[0].subrange(0, prefix_len as int).len()
                                    == prefix_len as int
                            );
                            assert(spec_join(views).len() > MAX_CONTEXT_ITEMS);
                        }
                    }
                    return Err(ContextError::LimitExceeded);
                }
                total_len += suffix_len;
                c_idx += 1;
                proof {
                    if obeys_concrete_eq::<Item>() {
                        lemma_suffix_concat_upto_step(
                            spec_context_views(inputs_in_port_order@),
                            prefix_len as int,
                            c_idx as int,
                        );
                    }
                }
            }

            proof {
                let views = spec_context_views(inputs_in_port_order@);
                if obeys_concrete_eq::<Item>() {
                    assert(views[0].subrange(0, prefix_len as int).len() == prefix_len as int);
                    assert(spec_join(views).len() == total_len as nat);
                    assert(spec_join(views).len() <= MAX_CONTEXT_ITEMS);
                }
            }

            let parts = join_parts(slices.as_slice(), prefix_len);
            #[expect(
                clippy::question_mark,
                reason = "Verus proves the early return on the explicit match"
            )]
            let total_bytes = match checked_slices_byte_limit_streaming(&parts, size_of) {
                Ok(bytes) => bytes,
                Err(err) => return Err(err),
            };

            let mut joined: Vec<Item> = Vec::with_capacity(total_len);
            let mut p_idx: usize = 0;
            while p_idx < prefix_len
                invariant
                    inputs_in_port_order@.len() > 0,
                    p_idx <= prefix_len,
                    prefix_len <= first_slice@.len(),
                    first_slice@ == spec_context_views(inputs_in_port_order@)[0],
                    joined@.len() == p_idx,
                    obeys_clone_eq::<Item>() ==> (
                        joined@
                            =~= spec_context_views(inputs_in_port_order@)[0]
                                .subrange(0, p_idx as int)
                    ),
                decreases prefix_len - p_idx,
            {
                let cloned_item = first_slice[p_idx].clone();
                proof {
                    assert(cloned(first_slice@[p_idx as int], cloned_item));
                }
                joined.push(cloned_item);
                p_idx += 1;
                proof {
                    if obeys_clone_eq::<Item>() {
                        assert(cloned_item == first_slice@[(p_idx - 1) as int]);
                        assert(
                            joined@
                                =~= spec_context_views(inputs_in_port_order@)[0]
                                    .subrange(0, p_idx as int)
                        );
                    }
                }
            }

            let mut port_idx: usize = 0;
            while port_idx < slices.len()
                invariant
                    port_idx <= slices@.len(),
                    slices@.len() == inputs_in_port_order@.len(),
                    inputs_in_port_order@.len() > 0,
                    spec_slice_views(slices@) =~= spec_context_views(inputs_in_port_order@),
                    forall|k: int|
                        0 <= k && k < slices@.len() ==> prefix_len <= (#[trigger] slices@[k])@.len(),
                    total_len <= MAX_CONTEXT_ITEMS,
                    total_len as int
                        == prefix_len as int
                            + spec_suffix_concat(
                                spec_context_views(inputs_in_port_order@),
                                prefix_len as int,
                            ).len(),
                    joined@.len()
                        == prefix_len as int
                            + spec_suffix_concat_upto(
                                spec_context_views(inputs_in_port_order@),
                                prefix_len as int,
                                port_idx as int,
                            ).len(),
                    obeys_clone_eq::<Item>() ==> (
                        joined@
                            =~= spec_context_views(inputs_in_port_order@)[0]
                                .subrange(0, prefix_len as int)
                                + spec_suffix_concat_upto(
                                    spec_context_views(inputs_in_port_order@),
                                    prefix_len as int,
                                    port_idx as int,
                                )
                    ),
                    obeys_concrete_eq::<Item>() ==> (
                        prefix_len as int
                            == spec_common_prefix_len(spec_context_views(inputs_in_port_order@))
                        && spec_is_common_prefix(
                            spec_context_views(inputs_in_port_order@),
                            prefix_len as int,
                        )
                    ),
                decreases slices@.len() - port_idx,
            {
                let slice = slices[port_idx];
                let mut item_idx: usize = prefix_len;
                while item_idx < slice.len()
                    invariant
                        inputs_in_port_order@.len() > 0,
                        port_idx < slices@.len(),
                        slice@ == slices@[port_idx as int]@,
                        prefix_len <= spec_context_views(inputs_in_port_order@)[0].len(),
                        prefix_len <= item_idx && item_idx <= slice@.len(),
                        joined@.len()
                            == prefix_len as int
                                + spec_suffix_concat_upto(
                                    spec_context_views(inputs_in_port_order@),
                                    prefix_len as int,
                                    port_idx as int,
                                ).len() + (item_idx - prefix_len),
                        obeys_clone_eq::<Item>() ==> (
                            joined@
                                =~= spec_context_views(inputs_in_port_order@)[0]
                                    .subrange(0, prefix_len as int)
                                    + spec_suffix_concat_upto(
                                        spec_context_views(inputs_in_port_order@),
                                        prefix_len as int,
                                        port_idx as int,
                                    ) + slice@.subrange(prefix_len as int, item_idx as int)
                        ),
                    decreases slice@.len() - item_idx,
                {
                    let cloned_item = slice[item_idx].clone();
                    proof {
                        assert(cloned(slice@[item_idx as int], cloned_item));
                    }
                    joined.push(cloned_item);
                    item_idx += 1;
                    proof {
                        if obeys_clone_eq::<Item>() {
                            assert(cloned_item == slice@[(item_idx - 1) as int]);
                            assert(
                                joined@
                                    =~= spec_context_views(inputs_in_port_order@)[0]
                                        .subrange(0, prefix_len as int)
                                        + spec_suffix_concat_upto(
                                            spec_context_views(inputs_in_port_order@),
                                            prefix_len as int,
                                            port_idx as int,
                                        ) + slice@.subrange(prefix_len as int, item_idx as int)
                            );
                        }
                    }
                }
                port_idx += 1;
                proof {
                    let views = spec_context_views(inputs_in_port_order@);
                    if obeys_concrete_eq::<Item>() {
                        lemma_suffix_concat_upto_step(views, prefix_len as int, port_idx as int);
                    }
                    if obeys_clone_eq::<Item>() {
                        assert(
                            joined@
                                =~= views[0].subrange(0, prefix_len as int)
                                    + spec_suffix_concat_upto(
                                        views,
                                        prefix_len as int,
                                        port_idx as int,
                                    )
                        );
                    }
                }
            }

            proof {
                let views = spec_context_views(inputs_in_port_order@);
                if obeys_concrete_eq::<Item>() {
                    join_preserves_common_prefix_and_port_order(views);
                    join_respects_bound(views);
                    if obeys_clone_eq::<Item>() {
                        assert(joined@ =~= spec_join(views));
                        if inputs_in_port_order@.len() == 1 {
                            assert(views =~= seq![inputs_in_port_order@[0]@]);
                            join_singleton_is_identity(inputs_in_port_order@[0]@);
                        }
                    }
                }
            }
            Ok(Self { items: joined, total_bytes })
        }
    }
}

/// Validate that total raw item payload bytes across borrowed `slices` do not
/// exceed [`MAX_CONTEXT_TOTAL_BYTES`] by streaming item sizes without allocating
/// or cloning any item.
///
/// # Errors
///
/// Returns [`ContextError::ByteLimitExceeded`] when the combined payload byte
/// count exceeds [`MAX_CONTEXT_TOTAL_BYTES`].
pub fn check_slices_byte_limit<Item: ContextItemBytes>(
    slices: &[&[Item]],
) -> Result<usize, ContextError> {
    checked_slices_byte_limit_streaming(slices, ContextItemBytes::context_item_bytes)
}

#[inline]
const fn check_item_count(len: usize) -> Result<(), ContextError> {
    if len > MAX_CONTEXT_ITEMS {
        return Err(ContextError::LimitExceeded);
    }
    Ok(())
}

#[inline]
const fn check_singleton_bytes(total_bytes: usize) -> Result<usize, ContextError> {
    if total_bytes > MAX_CONTEXT_TOTAL_BYTES {
        return Err(ContextError::ByteLimitExceeded);
    }
    Ok(total_bytes)
}

#[cfg(feature = "serde")]
#[inline]
fn check_next_deserialized_item(
    current_len: usize,
    bytes: &mut PayloadByteAccumulator,
    item_bytes: usize,
) -> Result<(), &'static str> {
    if current_len == MAX_CONTEXT_ITEMS {
        return Err("context item count exceeds MAX_CONTEXT_ITEMS");
    }
    bytes
        .add_item_bytes(item_bytes)
        .map_err(|_| "context payload size exceeds MAX_CONTEXT_TOTAL_BYTES")
}

impl<Item: ContextItemBytes> Context<Item> {
    /// Constructs a [`Context`] when `items.len() <= MAX_CONTEXT_ITEMS` and
    /// total raw item payload bytes do not exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::LimitExceeded`] when `items` contains more than
    /// [`MAX_CONTEXT_ITEMS`] items, or [`ContextError::ByteLimitExceeded`] when
    /// combined payload bytes exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    #[inline]
    pub fn try_new(items: Vec<Item>) -> Result<Self, ContextError> {
        check_item_count(items.len())?;
        let total_bytes = check_slices_byte_limit(&[items.as_slice()])?;
        Ok(Self { items, total_bytes })
    }

    /// Constructs a [`Context`] containing a single `item` when its raw payload
    /// byte size does not exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::ByteLimitExceeded`] when `item` exceeds
    /// [`MAX_CONTEXT_TOTAL_BYTES`].
    #[inline]
    pub fn try_singleton(item: Item) -> Result<Self, ContextError> {
        let total_bytes = check_singleton_bytes(item.context_item_bytes())?;
        Ok(Self::from_bounded_singleton(item, total_bytes))
    }
}

impl<'a, Item: ContextItemBytes> BoundedSlices<'a, Item> {
    /// Checks that one [`Context`] can hold all items of `slices`, without cloning any item.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::LimitExceeded`] when total items exceed
    /// [`MAX_CONTEXT_ITEMS`], or [`ContextError::ByteLimitExceeded`] when
    /// combined payload bytes exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    pub fn try_new(slices: Vec<&'a [Item]>) -> Result<Self, ContextError> {
        Self::try_new_with_size_fn(slices, ContextItemBytes::context_item_bytes)
    }
}

impl<Item: Clone + ContextItemBytes> Context<Item> {
    /// Concatenates borrowed item `slices` in order into a bounded [`Context`],
    /// enforcing both [`MAX_CONTEXT_ITEMS`] and [`MAX_CONTEXT_TOTAL_BYTES`] on
    /// borrowed items before cloning any item.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::LimitExceeded`] when total items exceed
    /// [`MAX_CONTEXT_ITEMS`], or [`ContextError::ByteLimitExceeded`] when
    /// combined payload bytes exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    pub fn try_from_slices(slices: &[&[Item]]) -> Result<Self, ContextError> {
        Self::try_from_slices_with_size_fn(slices, ContextItemBytes::context_item_bytes)
    }

    /// Returns a new [`Context`] containing this context's items followed by
    /// `suffix`, enforcing both [`MAX_CONTEXT_ITEMS`] and
    /// [`MAX_CONTEXT_TOTAL_BYTES`] on borrowed items before cloning.
    ///
    /// This method does not mutate `self` and does not allocate when either
    /// bound would be exceeded.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::LimitExceeded`] when `self.len() + suffix.len()`
    /// exceeds [`MAX_CONTEXT_ITEMS`], or [`ContextError::ByteLimitExceeded`]
    /// when combined payload bytes exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    pub fn extend(&self, suffix: &[Item]) -> Result<Self, ContextError> {
        self.extend_with_size_fn(suffix, ContextItemBytes::context_item_bytes)
    }
}

impl<Item: Clone + PartialEq + Eq + ContextItemBytes> Context<Item> {
    /// Joins contexts in declared input-port order, enforcing both
    /// [`MAX_CONTEXT_ITEMS`] and [`MAX_CONTEXT_TOTAL_BYTES`] on borrowed slices
    /// before cloning any item.
    ///
    /// This method emits the longest common prefix once and then appends each
    /// input suffix in the exact order of `inputs_in_port_order`.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::EmptyJoin`] when `inputs_in_port_order` is empty,
    /// [`ContextError::LimitExceeded`] when combined item count exceeds
    /// [`MAX_CONTEXT_ITEMS`], or [`ContextError::ByteLimitExceeded`] when
    /// combined payload bytes exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    pub fn join(inputs_in_port_order: &[&Self]) -> Result<Self, ContextError> {
        Self::join_with_size_fn(inputs_in_port_order, ContextItemBytes::context_item_bytes)
    }
}

verin::verus! {
    /// Structural value-equality (`Eq + Hash`) `(capability, Context)` input key.
    ///
    /// Equality and hashing compare the capability and bounded [`Context`] by
    /// value rather than storing a cryptographic digest, deliberately excluding
    /// runtime attempt identifiers and timing metadata so equal capabilities with
    /// equal [`Context`] values share one key.
    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    pub struct EffectiveInput<Cap, Item> {
        capability: Cap,
        context: Context<Item>,
    }

    impl<Cap, Item> EffectiveInput<Cap, Item> {
        /// Specification accessor for the capability field.
        pub closed spec fn spec_capability(self) -> Cap {
            self.capability
        }

        /// Specification accessor for the [`Context`] field.
        pub closed spec fn spec_context(self) -> Context<Item> {
            self.context
        }

        /// Constructs an [`EffectiveInput`] pairing `capability` and `context`.
        #[inline]
        #[must_use]
        pub const fn new(capability: Cap, context: Context<Item>) -> (out: Self)
            ensures
                out.spec_capability() == capability,
                out.spec_context() == context,
        {
            Self { capability, context }
        }

        /// Returns the capability identifier stored in this key.
        #[inline]
        #[must_use]
        pub const fn capability(&self) -> (out: &Cap)
            ensures
                *out == self.spec_capability(),
        {
            &self.capability
        }

        /// Returns the bounded [`Context`] stored in this key.
        #[inline]
        #[must_use]
        pub const fn context(&self) -> (out: &Context<Item>)
            ensures
                *out == self.spec_context(),
        {
            &self.context
        }

        /// Consumes this key and returns its `(capability, context)` parts.
        #[inline]
        #[must_use]
        pub fn into_parts(self) -> (out: (Cap, Context<Item>))
            ensures
                out.0 == self.spec_capability(),
                out.1 == self.spec_context(),
        {
            (self.capability, self.context)
        }
    }
}

/// Typed error returned when restoring a [`ContextStore`] snapshot fails.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
pub enum ContextStoreError {
    /// Snapshot contained duplicate entries for the same [`ContextId`].
    #[error("duplicate context id {0}")]
    DuplicateId(ContextId),
    /// Restored next allocation watermark is not strictly greater than the highest stored [`ContextId`].
    #[error("next context id {next_id} must exceed maximum stored id {max_id}")]
    NextIdNotPastMax {
        /// Highest stored [`ContextId`] in the snapshot.
        max_id: ContextId,
        /// Invalid proposed next allocation [`ContextId`].
        next_id: ContextId,
    },
    /// Snapshot assigned two distinct [`ContextId`] handles to identical [`Context`] values.
    #[error("duplicate context value across ids {existing} and {duplicate}")]
    DuplicateContext {
        /// Earlier [`ContextId`] already bound to the identical [`Context`].
        existing: ContextId,
        /// Later conflicting [`ContextId`] bound to the same [`Context`].
        duplicate: ContextId,
    },
    /// Snapshot contained more than [`MAX_CONTEXT_STORE_ENTRIES`] distinct entries.
    #[error("context store entry count {count} exceeds maximum {max}")]
    CapacityExceeded {
        /// Entry count that exceeded the maximum.
        count: usize,
        /// Maximum permitted entry count.
        max: usize,
    },
}

struct ContextValueHasher {
    state: u64,
}

impl ContextValueHasher {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;

    const fn new() -> Self {
        Self { state: Self::OFFSET_BASIS }
    }
}

impl Hasher for ContextValueHasher {
    fn finish(&self) -> u64 {
        self.state
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.state ^= u64::from(byte);
            self.state = self.state.wrapping_mul(Self::PRIME);
        }
    }
}

fn hash_context<Item: Hash>(context: &Context<Item>) -> u64 {
    let mut hasher = ContextValueHasher::new();
    context.hash(&mut hasher);
    hasher.finish()
}

#[derive(Debug, Clone)]
struct StoredContext<Item> {
    id: ContextId,
    hash: u64,
    context: Context<Item>,
}

#[derive(Debug, Clone)]
struct HashBucketTable {
    buckets: Vec<Vec<usize>>,
    len: usize,
}

impl HashBucketTable {
    const INITIAL_BUCKETS: usize = 16;

    const fn new() -> Self {
        Self { buckets: Vec::new(), len: 0 }
    }

    #[allow(
        clippy::cast_possible_truncation,
        reason = "mixed 64-bit hash is immediately masked by power-of-two table capacity"
    )]
    const fn bucket_index(hash: u64, bucket_count: usize) -> usize {
        // SplitMix64 finalizer spreads high FNV-1a bits into the low index bits so
        // uniform repeated-byte payloads do not collapse into a single bucket.
        let mut mixed = hash;
        mixed ^= mixed >> 30;
        mixed = mixed.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed ^= mixed >> 27;
        mixed = mixed.wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^= mixed >> 31;
        (mixed as usize) & (bucket_count - 1)
    }

    fn bucket(&self, hash: u64) -> &[usize] {
        if self.buckets.is_empty() {
            return &[];
        }
        &self.buckets[Self::bucket_index(hash, self.buckets.len())]
    }

    fn insert<Item>(&mut self, hash: u64, slot: usize, existing: &[StoredContext<Item>]) {
        if self.buckets.is_empty() {
            self.buckets = alloc::vec![Vec::new(); Self::INITIAL_BUCKETS];
        } else if (self.len + 1) * 4 > self.buckets.len() * 3 {
            let new_cap = self.buckets.len() * 2;
            let mut next = alloc::vec![Vec::new(); new_cap];
            for (existing_slot, entry) in existing.iter().enumerate() {
                next[Self::bucket_index(entry.hash, new_cap)].push(existing_slot);
            }
            self.buckets = next;
        }
        let idx = Self::bucket_index(hash, self.buckets.len());
        self.buckets[idx].push(slot);
        self.len += 1;
    }
}

const MAX_STORE_LINEAGE_DEPTH: usize = 16;

#[derive(Debug)]
struct StoreLineageNode {
    parent: Option<(Arc<Self>, usize)>,
    depth: usize,
}

impl StoreLineageNode {
    fn root() -> Arc<Self> {
        Arc::new(Self { parent: None, depth: 0 })
    }

    fn fork(parent: &Arc<Self>, parent_len: usize) -> Arc<Self> {
        if parent.depth < MAX_STORE_LINEAGE_DEPTH {
            Arc::new(Self {
                parent: Some((Arc::clone(parent), parent_len)),
                depth: parent.depth + 1,
            })
        } else {
            Self::root()
        }
    }
}

/// Opaque append-only provenance witness for a [`ContextStore`] snapshot.
///
/// A store satisfies [`ContextStore::is_monotonic_extension_of`] for a witness
/// only when every `(ContextId, Context)` pair present when the witness was
/// captured remains present with the exact same value.
#[derive(Debug, Clone)]
pub struct ContextStoreWitness {
    node: Arc<StoreLineageNode>,
    len: usize,
}

/// Pure in-memory registry mapping [`ContextId`] handles to [`Context`] values.
///
/// Identifiers allocate deterministically in ascending order, identical
/// [`Context`] values reuse their first assigned [`ContextId`] via an expected
/// `O(1)` hash-bucket reverse index, and distinct entries are bounded by
/// [`MAX_CONTEXT_STORE_ENTRIES`].
#[derive(Debug)]
pub struct ContextStore<Item> {
    entries: BTreeMap<ContextId, usize>,
    storage: Vec<StoredContext<Item>>,
    by_hash: HashBucketTable,
    next_id: Option<ContextId>,
    lineage: Arc<StoreLineageNode>,
}

impl<Item: Clone> Clone for ContextStore<Item> {
    fn clone(&self) -> Self {
        Self {
            entries: self.entries.clone(),
            storage: self.storage.clone(),
            by_hash: self.by_hash.clone(),
            next_id: self.next_id,
            lineage: StoreLineageNode::fork(&self.lineage, self.entries.len()),
        }
    }
}

impl<Item: PartialEq> PartialEq for ContextStore<Item> {
    fn eq(&self, other: &Self) -> bool {
        self.next_id == other.next_id
            && self.entries.len() == other.entries.len()
            && self
                .entries
                .iter()
                .all(|(&id, &slot)| other.get(id) == Some(&self.storage[slot].context))
    }
}

impl<Item: Eq> Eq for ContextStore<Item> {}

impl<Item> ContextStore<Item> {
    /// Creates an empty [`ContextStore`] that starts allocating at `ContextId(1)`.
    #[inline]
    #[must_use]
    pub fn new() -> Self {
        Self::with_start_id(ContextId::const_new::<1>())
    }

    /// Creates an empty [`ContextStore`] that starts allocating at `start_id`.
    #[inline]
    #[must_use]
    pub fn with_start_id(start_id: ContextId) -> Self {
        Self {
            entries: BTreeMap::new(),
            storage: Vec::new(),
            by_hash: HashBucketTable::new(),
            next_id: Some(start_id),
            lineage: StoreLineageNode::root(),
        }
    }

    /// Captures an append-only provenance witness for the current stored bindings.
    #[inline]
    #[must_use]
    pub fn provenance_witness(&self) -> ContextStoreWitness {
        ContextStoreWitness { node: Arc::clone(&self.lineage), len: self.entries.len() }
    }

    /// Returns `true` when this store is proven by construction to be a monotonic
    /// append-only extension of the store snapshot that produced `witness`.
    #[must_use]
    pub fn is_monotonic_extension_of(&self, witness: &ContextStoreWitness) -> bool {
        let mut cursor = &self.lineage;
        let mut available_len = self.entries.len();
        loop {
            if Arc::ptr_eq(cursor, &witness.node) {
                return available_len >= witness.len;
            }
            let Some((parent, parent_len)) = cursor.parent.as_ref() else {
                return false;
            };
            available_len = available_len.min(*parent_len);
            cursor = parent;
        }
    }

    /// Returns the number of stored [`Context`] values.
    #[inline]
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when the store contains zero [`Context`] values.
    #[inline]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Returns the next [`ContextId`] to be allocated, or `None` when exhausted.
    #[inline]
    #[must_use]
    pub const fn next_id(&self) -> Option<ContextId> {
        self.next_id
    }

    /// Returns the [`Context`] associated with `id`, if present.
    #[inline]
    #[must_use]
    pub fn get(&self, id: ContextId) -> Option<&Context<Item>> {
        self.entries.get(&id).map(|&slot| &self.storage[slot].context)
    }

    /// Returns the maximum verified payload byte length among all interned
    /// [`Context`] values in this store (`0` when empty).
    #[inline]
    #[must_use]
    pub fn max_payload_bytes(&self) -> usize {
        self.storage.iter().map(|entry| entry.context.total_payload_bytes()).max().unwrap_or(0)
    }

    /// Finds the deterministic [`ContextId`] assigned to a stored [`Context`]
    /// equal to `context` via expected `O(1)` hash-bucket lookup and exact
    /// equality verification.
    #[must_use]
    pub fn find_id(&self, context: &Context<Item>) -> Option<ContextId>
    where
        Item: Eq + Hash,
    {
        let hash = hash_context(context);
        self.by_hash.bucket(hash).iter().copied().find_map(|slot| {
            let entry = &self.storage[slot];
            (entry.hash == hash && entry.context == *context).then_some(entry.id)
        })
    }

    /// Returns the existing [`ContextId`] for `context` or stores `context`
    /// under the next deterministic [`ContextId`].
    ///
    /// Requires `Item: Eq + Hash` so non-reflexive `PartialEq` types such as `f64`
    /// cannot break bijection:
    ///
    /// ```compile_fail,E0277
    /// use symbiote_context::{Context, ContextItemBytes, ContextStore};
    ///
    /// #[derive(PartialEq)]
    /// struct NonEqFloat(f64);
    ///
    /// impl ContextItemBytes for NonEqFloat {
    ///     fn context_item_bytes(&self) -> usize {
    ///         core::mem::size_of::<f64>()
    ///     }
    ///     fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
    ///         sink(&self.0.to_le_bytes());
    ///     }
    /// }
    ///
    /// let mut store = ContextStore::<NonEqFloat>::new();
    /// let ctx = Context::try_new(vec![NonEqFloat(f64::NAN)]).unwrap();
    /// let _ = store.intern(ctx);
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::StoreCapacityExceeded`] when `context` is not
    /// present and the store already holds [`MAX_CONTEXT_STORE_ENTRIES`] entries.
    /// Returns [`ContextError::LimitExceeded`] when `context` is not present
    /// and the [`ContextId`] range is exhausted.
    pub fn intern(&mut self, context: Context<Item>) -> Result<ContextId, ContextError>
    where
        Item: Eq + Hash,
    {
        let Ok(outcome) =
            self.intern_with_persist(context, |_, _| Ok::<(), core::convert::Infallible>(()));
        outcome
    }

    /// Returns the existing [`ContextId`] for `context`, or invokes `persist`
    /// with the next deterministic `(ContextId, &Context<Item>)` before
    /// committing `context` into this store.
    ///
    /// When `context` is already interned, `persist` is not called.
    /// When `persist` returns `Err(err)`, the store remains unchanged.
    ///
    /// # Errors
    ///
    /// Returns `Err(err)` when `persist` fails. Returns
    /// `Ok(Err(ContextError::StoreCapacityExceeded))` when `context` is not
    /// present and the store already holds [`MAX_CONTEXT_STORE_ENTRIES`] entries.
    /// Returns `Ok(Err(ContextError::LimitExceeded))` when `context` is not
    /// present and the [`ContextId`] range is exhausted.
    pub fn intern_with_persist<E>(
        &mut self,
        context: Context<Item>,
        persist: impl FnOnce(ContextId, &Context<Item>) -> Result<(), E>,
    ) -> Result<Result<ContextId, ContextError>, E>
    where
        Item: Eq + Hash,
    {
        let hash = hash_context(&context);
        if let Some(existing) = self.by_hash.bucket(hash).iter().copied().find_map(|slot| {
            let entry = &self.storage[slot];
            (entry.hash == hash && entry.context == context).then_some(entry.id)
        }) {
            return Ok(Ok(existing));
        }
        if let Err(err) = check_store_capacity(self.entries.len()) {
            return Ok(Err(err));
        }
        let Some(id) = self.next_id else {
            return Ok(Err(ContextError::LimitExceeded));
        };
        persist(id, &context)?;
        self.next_id = ContextId::try_from_u64(id.as_u64() + 1);
        let slot = self.storage.len();
        self.by_hash.insert(hash, slot, &self.storage);
        self.storage.push(StoredContext { id, hash, context });
        let _ = self.entries.insert(id, slot);
        Ok(Ok(id))
    }

    /// Exports all `(ContextId, Context)` pairs in ascending [`ContextId`] order.
    #[must_use]
    pub fn entries(&self) -> Vec<(ContextId, Context<Item>)>
    where
        Item: Clone,
    {
        self.entries.iter().map(|(&id, &slot)| (id, self.storage[slot].context.clone())).collect()
    }

    /// Restores a [`ContextStore`] from explicit `(ContextId, Context)` pairs.
    ///
    /// Preserves every exact [`ContextId`] assignment, enforces bijection
    /// between [`ContextId`] and [`Context`] values, enforces
    /// [`MAX_CONTEXT_STORE_ENTRIES`], and advances the next allocation
    /// identifier strictly past the maximum restored [`ContextId`].
    ///
    /// Requires `Item: Eq + Hash` so non-reflexive `PartialEq` types such as `f64`
    /// cannot bypass duplicate-context checks:
    ///
    /// ```compile_fail,E0277
    /// use symbiote_context::{Context, ContextId, ContextItemBytes, ContextStore};
    ///
    /// #[derive(Clone, PartialEq)]
    /// struct NonEqFloat(f64);
    ///
    /// impl ContextItemBytes for NonEqFloat {
    ///     fn context_item_bytes(&self) -> usize {
    ///         core::mem::size_of::<f64>()
    ///     }
    ///     fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
    ///         sink(&self.0.to_le_bytes());
    ///     }
    /// }
    ///
    /// let ctx = Context::try_new(vec![NonEqFloat(f64::NAN)]).unwrap();
    /// let _ = ContextStore::from_entries([
    ///     (ContextId::const_new::<1>(), ctx.clone()),
    ///     (ContextId::const_new::<2>(), ctx),
    /// ]);
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ContextStoreError::DuplicateId`] when `entries` contains two
    /// pairs with the same [`ContextId`], [`ContextStoreError::DuplicateContext`]
    /// when two distinct [`ContextId`]s map to equal [`Context`] values, or
    /// [`ContextStoreError::CapacityExceeded`] when more than
    /// [`MAX_CONTEXT_STORE_ENTRIES`] entries are supplied.
    pub fn from_entries(
        entries: impl IntoIterator<Item = (ContextId, Context<Item>)>,
    ) -> Result<Self, ContextStoreError>
    where
        Item: Eq + Hash,
    {
        let (map, storage, by_hash) = collect_unique_entries(entries)?;
        let next_id =
            map.keys().next_back().copied().map_or(Some(ContextId::const_new::<1>()), |max_id| {
                ContextId::try_from_u64(max_id.as_u64() + 1)
            });
        Ok(Self { entries: map, storage, by_hash, next_id, lineage: StoreLineageNode::root() })
    }

    /// Restores a [`ContextStore`] from explicit `(ContextId, Context)` pairs
    /// and an explicit `next_id` allocation watermark.
    ///
    /// Preserves custom start identifiers even when `entries` is empty and
    /// enforces bijection between [`ContextId`] and [`Context`] values.
    ///
    /// # Errors
    ///
    /// Returns [`ContextStoreError::DuplicateId`] when `entries` contains two
    /// pairs with the same [`ContextId`], [`ContextStoreError::DuplicateContext`]
    /// when two distinct [`ContextId`]s map to equal [`Context`] values,
    /// [`ContextStoreError::CapacityExceeded`] when more than
    /// [`MAX_CONTEXT_STORE_ENTRIES`] entries are supplied, or
    /// [`ContextStoreError::NextIdNotPastMax`] when `next_id` is `Some(candidate)`
    /// with `candidate <= max_id`.
    pub fn from_entries_with_next_id(
        entries: impl IntoIterator<Item = (ContextId, Context<Item>)>,
        next_id: Option<ContextId>,
    ) -> Result<Self, ContextStoreError>
    where
        Item: Eq + Hash,
    {
        let (map, storage, by_hash) = collect_unique_entries(entries)?;
        if let (Some(&max_id), Some(candidate)) = (map.keys().next_back(), next_id)
            && candidate <= max_id
        {
            return Err(ContextStoreError::NextIdNotPastMax { max_id, next_id: candidate });
        }
        Ok(Self { entries: map, storage, by_hash, next_id, lineage: StoreLineageNode::root() })
    }
}

type CollectedEntries<Item> =
    (BTreeMap<ContextId, usize>, Vec<StoredContext<Item>>, HashBucketTable);

fn collect_unique_entries<Item: Eq + Hash>(
    entries: impl IntoIterator<Item = (ContextId, Context<Item>)>,
) -> Result<CollectedEntries<Item>, ContextStoreError> {
    let mut map: BTreeMap<ContextId, usize> = BTreeMap::new();
    let mut storage: Vec<StoredContext<Item>> = Vec::new();
    let mut by_hash = HashBucketTable::new();
    for (id, ctx) in entries {
        if map.contains_key(&id) {
            return Err(ContextStoreError::DuplicateId(id));
        }
        let hash = hash_context(&ctx);
        if let Some(existing) = by_hash.bucket(hash).iter().copied().find_map(|slot| {
            let entry = &storage[slot];
            (entry.hash == hash && entry.context == ctx).then_some(entry.id)
        }) {
            return Err(ContextStoreError::DuplicateContext { existing, duplicate: id });
        }
        if check_store_capacity(map.len()).is_err() {
            return Err(ContextStoreError::CapacityExceeded {
                count: map.len() + 1,
                max: MAX_CONTEXT_STORE_ENTRIES,
            });
        }
        let slot = storage.len();
        by_hash.insert(hash, slot, &storage);
        storage.push(StoredContext { id, hash, context: ctx });
        let _ = map.insert(id, slot);
    }
    Ok((map, storage, by_hash))
}

impl<Item> Default for ContextStore<Item> {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(feature = "serde")]
impl<Item: serde::Serialize> serde::Serialize for Context<Item> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.items.serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de, Item: serde::Deserialize<'de> + ContextItemBytes> serde::Deserialize<'de>
    for Context<Item>
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BoundedItemsVisitor<Item>(core::marker::PhantomData<Item>);

        impl<'de, Item: serde::Deserialize<'de> + ContextItemBytes> serde::de::Visitor<'de>
            for BoundedItemsVisitor<Item>
        {
            type Value = Context<Item>;

            fn expecting(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                formatter.write_str("a sequence of at most MAX_CONTEXT_ITEMS context items")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> Result<Self::Value, A::Error> {
                let cap = seq.size_hint().unwrap_or(0).min(MAX_CONTEXT_ITEMS);
                let mut items = Vec::with_capacity(cap);
                let mut bytes = PayloadByteAccumulator::new();
                while let Some(item) = seq.next_element::<Item>()? {
                    check_next_deserialized_item(
                        items.len(),
                        &mut bytes,
                        item.context_item_bytes(),
                    )
                    .map_err(serde::de::Error::custom)?;
                    items.push(item);
                }
                Ok(Context { items, total_bytes: bytes.total() })
            }
        }

        deserializer.deserialize_seq(BoundedItemsVisitor(core::marker::PhantomData))
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize)]
#[serde(rename = "EffectiveInput")]
struct EffectiveInputWireRef<'a, Cap, Item> {
    capability: &'a Cap,
    context: &'a Context<Item>,
}

#[cfg(feature = "serde")]
#[derive(serde::Deserialize)]
#[serde(rename = "EffectiveInput", deny_unknown_fields)]
#[serde(bound(
    deserialize = "Cap: serde::Deserialize<'de>, Item: serde::Deserialize<'de> + ContextItemBytes"
))]
struct EffectiveInputWire<Cap, Item> {
    capability: Cap,
    context: Context<Item>,
}

#[cfg(feature = "serde")]
impl<Cap: serde::Serialize, Item: serde::Serialize> serde::Serialize for EffectiveInput<Cap, Item> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        EffectiveInputWireRef { capability: &self.capability, context: &self.context }
            .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de, Cap: serde::Deserialize<'de>, Item: serde::Deserialize<'de> + ContextItemBytes>
    serde::Deserialize<'de> for EffectiveInput<Cap, Item>
{
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let wire = EffectiveInputWire::<Cap, Item>::deserialize(deserializer)?;
        Ok(Self { capability: wire.capability, context: wire.context })
    }
}

#[cfg(feature = "serde")]
const _: () = {
    trait AssertSerde: serde::Serialize + for<'de> serde::Deserialize<'de> {
        const OK: () = ();
    }
    impl<T: serde::Serialize + for<'de> serde::Deserialize<'de>> AssertSerde for T {}

    let () = <ContextId as AssertSerde>::OK;
    let () = <ContextError as AssertSerde>::OK;
    let () = <Context<u64> as AssertSerde>::OK;
    let () = <EffectiveInput<u32, u64> as AssertSerde>::OK;
};

#[cfg(feature = "proptest")]
impl<Item> proptest::arbitrary::Arbitrary for Context<Item>
where
    Item: proptest::arbitrary::Arbitrary + ContextItemBytes + 'static,
    Item::Strategy: 'static,
{
    type Parameters = Item::Parameters;
    type Strategy = proptest::strategy::BoxedStrategy<Self>;

    fn arbitrary_with(args: Self::Parameters) -> Self::Strategy {
        use proptest::prelude::Strategy;

        proptest::collection::vec(
            proptest::arbitrary::any_with::<Item>(args),
            0..=MAX_CONTEXT_ITEMS,
        )
        .prop_map(|raw_items| {
            let mut items = Vec::with_capacity(raw_items.len());
            let mut acc = PayloadByteAccumulator::new();
            for item in raw_items {
                if acc.add_item_bytes(item.context_item_bytes()).is_ok() {
                    items.push(item);
                }
            }
            Self { items, total_bytes: acc.total() }
        })
        .boxed()
    }
}

#[cfg(feature = "proptest")]
impl<Cap, Item> proptest::arbitrary::Arbitrary for EffectiveInput<Cap, Item>
where
    Cap: proptest::arbitrary::Arbitrary + 'static,
    Cap::Strategy: 'static,
    Item: proptest::arbitrary::Arbitrary + ContextItemBytes + 'static,
    Item::Strategy: 'static,
{
    type Parameters = (Cap::Parameters, Item::Parameters);
    type Strategy = proptest::strategy::BoxedStrategy<Self>;

    fn arbitrary_with(args: Self::Parameters) -> Self::Strategy {
        use proptest::prelude::Strategy;

        (
            proptest::arbitrary::any_with::<Cap>(args.0),
            proptest::arbitrary::any_with::<Context<Item>>(args.1),
        )
            .prop_map(|(capability, context)| Self::new(capability, context))
            .boxed()
    }
}

#[cfg(test)]
#[path = "../tests/unit/lib.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/lib.rs"]
mod proptests;
