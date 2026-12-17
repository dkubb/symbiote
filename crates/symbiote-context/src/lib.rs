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
use vstd::pervasive::FnWithRequiresEnsures;
#[cfg(all(feature = "verus", verus_keep_ghost))]
use vstd::prelude::{Seq, View, int, nat, old};

#[cfg(all(feature = "verus", verus_keep_ghost))]
#[allow(
    missing_docs,
    reason = "private Verus proof module is compiled only under verus_keep_ghost"
)]
mod verus_proofs;

verin::verus! {
    /// Maximum item count permitted inside one [`Context`].
    pub const MAX_CONTEXT_ITEMS: usize = 256;

    /// Maximum distinct [`Context`] entries permitted inside one [`ContextStore`].
    pub const MAX_CONTEXT_STORE_ENTRIES: usize = 65_537;

    /// Maximum total raw item payload bytes permitted inside one [`Context`]
    /// (`2 MiB`, bounded so worst-case `6x` JSON escaping stays under `16 MiB`).
    pub const MAX_CONTEXT_TOTAL_BYTES: usize = 2 * 1024 * 1024;
}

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
    /// Immutable, bounded sequence of context items.
    ///
    /// Every [`Context`] holds at most [`MAX_CONTEXT_ITEMS`] items.
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct Context<Item> {
        items: Vec<Item>,
    }

    #[cfg(all(feature = "verus", verus_keep_ghost))]
    impl<Item> View for Context<Item> {
        type V = Seq<Item>;

        closed spec fn view(&self) -> Seq<Item> {
            self.items@
        }
    }

    impl<Item> Context<Item> {
        /// Structural invariant enforcing `self.items@.len() <= MAX_CONTEXT_ITEMS`.
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.items@.len() <= MAX_CONTEXT_ITEMS
        }

        /// Returns an empty [`Context`] with zero items.
        #[inline]
        #[must_use]
        pub fn empty() -> (out: Self)
            ensures
                out@.len() == 0,
        {
            Self { items: Vec::new() }
        }

        /// Returns a [`Context`] containing a single `item`.
        #[inline]
        #[must_use]
        #[expect(
            clippy::vec_init_then_push,
            reason = "Verus verifies Vec::with_capacity + push directly without vec! macro expansion"
        )]
        pub fn singleton(item: Item) -> (out: Self)
            ensures
                out@.len() == 1,
                out@[0] == item,
        {
            let mut items = Vec::with_capacity(1);
            items.push(item);
            Self { items }
        }

        /// Constructs a [`Context`] when `items.len() <= MAX_CONTEXT_ITEMS`.
        ///
        /// # Errors
        ///
        /// Returns [`ContextError::LimitExceeded`] when `items` contains more
        /// than [`MAX_CONTEXT_ITEMS`] items.
        #[inline]
        pub fn try_new(items: Vec<Item>) -> (out: Result<Self, ContextError>)
            ensures
                out matches Ok(ctx) ==> (
                    ctx@ == items@ && items@.len() <= MAX_CONTEXT_ITEMS
                ),
                out matches Err(err) ==> (
                    err == ContextError::LimitExceeded && items@.len() > MAX_CONTEXT_ITEMS
                ),
        {
            if items.len() > MAX_CONTEXT_ITEMS {
                return Err(ContextError::LimitExceeded);
            }
            Ok(Self { items })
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
    }
}

impl<Item: Clone> Clone for Context<Item> {
    #[inline]
    fn clone(&self) -> Self {
        Self { items: self.items.clone() }
    }
}

impl<Item> Default for Context<Item> {
    #[inline]
    fn default() -> Self {
        Self::empty()
    }
}

impl<Item: Clone> Context<Item> {
    /// Returns a new [`Context`] containing this context's items followed by `suffix`.
    ///
    /// This method does not mutate `self` and does not allocate when the combined
    /// length exceeds [`MAX_CONTEXT_ITEMS`].
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::LimitExceeded`] when `self.len() + suffix.len()`
    /// exceeds [`MAX_CONTEXT_ITEMS`].
    pub fn extend(&self, suffix: &[Item]) -> Result<Self, ContextError> {
        let remaining = MAX_CONTEXT_ITEMS - self.items.len();
        if suffix.len() > remaining {
            return Err(ContextError::LimitExceeded);
        }
        let mut combined = Vec::with_capacity(self.items.len() + suffix.len());
        combined.extend_from_slice(&self.items);
        combined.extend_from_slice(suffix);
        Ok(Self { items: combined })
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
    {
        let mut acc = PayloadByteAccumulator::new();
        let mut s: usize = 0;
        while s < slices.len()
            invariant
                s <= slices@.len(),
                forall|x: &Item| #[trigger] size_of.requires((x,)),
            decreases slices@.len() - s,
        {
            let slice = slices[s];
            let mut i: usize = 0;
            while i < slice.len()
                invariant
                    i <= slice@.len(),
                    forall|x: &Item| #[trigger] size_of.requires((x,)),
                decreases slice@.len() - i,
            {
                let item_bytes = size_of(&slice[i]);
                match acc.add_item_bytes(item_bytes) {
                    Ok(()) => {}
                    Err(err) => return Err(err),
                }
                i += 1;
            }
            s += 1;
        }
        Ok(acc.total())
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

impl<Item: ContextItemBytes> Context<Item> {
    /// Return the saturating sum of raw payload bytes across all items in this [`Context`].
    #[must_use]
    pub fn total_payload_bytes(&self) -> usize {
        self.items.iter().fold(0usize, |acc, item| acc.saturating_add(item.context_item_bytes()))
    }

    /// Validate that total item payload bytes do not exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::ByteLimitExceeded`] when the combined payload
    /// byte count exceeds [`MAX_CONTEXT_TOTAL_BYTES`].
    pub fn check_byte_limit(&self) -> Result<usize, ContextError> {
        check_slices_byte_limit(&[self.items.as_slice()])
    }
}

impl<Item: Clone + ContextItemBytes> Context<Item> {
    /// Returns a new [`Context`] containing this context's items followed by
    /// `suffix`, checking both [`MAX_CONTEXT_ITEMS`] and
    /// [`MAX_CONTEXT_TOTAL_BYTES`] on borrowed items before cloning.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::LimitExceeded`] when `self.len() + suffix.len()`
    /// exceeds [`MAX_CONTEXT_ITEMS`], or [`ContextError::ByteLimitExceeded`]
    /// when combined payload bytes exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    pub fn extend_checked_bytes(&self, suffix: &[Item]) -> Result<Self, ContextError> {
        let remaining = MAX_CONTEXT_ITEMS - self.items.len();
        if suffix.len() > remaining {
            return Err(ContextError::LimitExceeded);
        }
        let _ = check_slices_byte_limit(&[self.items.as_slice(), suffix])?;
        let mut combined = Vec::with_capacity(self.items.len() + suffix.len());
        combined.extend_from_slice(&self.items);
        combined.extend_from_slice(suffix);
        Ok(Self { items: combined })
    }
}

impl<Item: Clone + PartialEq + Eq + ContextItemBytes> Context<Item> {
    /// Joins contexts in declared input-port order, checking both
    /// [`MAX_CONTEXT_ITEMS`] and [`MAX_CONTEXT_TOTAL_BYTES`] on borrowed slices
    /// before cloning any item.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::EmptyJoin`] when `inputs_in_port_order` is empty,
    /// [`ContextError::LimitExceeded`] when combined item count exceeds
    /// [`MAX_CONTEXT_ITEMS`], or [`ContextError::ByteLimitExceeded`] when
    /// combined payload bytes exceed [`MAX_CONTEXT_TOTAL_BYTES`].
    pub fn join_checked_bytes(inputs_in_port_order: &[&Self]) -> Result<Self, ContextError> {
        let Some((first, _)) = inputs_in_port_order.split_first() else {
            return Err(ContextError::EmptyJoin);
        };
        let slices: Vec<&[Item]> = inputs_in_port_order.iter().map(|ctx| ctx.items()).collect();
        let prefix_len = common_prefix_len(&slices);

        let mut total_len = prefix_len;
        let mut parts: Vec<&[Item]> = Vec::with_capacity(slices.len() + 1);
        parts.push(&first.items()[..prefix_len]);
        for slice in &slices {
            let suffix = &slice[prefix_len..];
            if suffix.len() > MAX_CONTEXT_ITEMS - total_len {
                return Err(ContextError::LimitExceeded);
            }
            total_len += suffix.len();
            parts.push(suffix);
        }
        let _ = check_slices_byte_limit(&parts)?;

        let mut joined = Vec::with_capacity(total_len);
        for part in parts {
            joined.extend_from_slice(part);
        }
        Ok(Self { items: joined })
    }
}

impl<Item: Clone + PartialEq + Eq> Context<Item> {
    /// Joins contexts in declared input-port order.
    ///
    /// This method emits the longest common prefix once and then appends each
    /// input suffix in the exact order of `inputs_in_port_order`.
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::EmptyJoin`] when `inputs_in_port_order` is empty.
    /// Returns [`ContextError::LimitExceeded`] when the combined item count
    /// exceeds [`MAX_CONTEXT_ITEMS`], without allocating an oversized vector.
    pub fn join(inputs_in_port_order: &[&Self]) -> Result<Self, ContextError> {
        let Some((first, _)) = inputs_in_port_order.split_first() else {
            return Err(ContextError::EmptyJoin);
        };
        let slices: Vec<&[Item]> = inputs_in_port_order.iter().map(|ctx| ctx.items()).collect();
        let prefix_len = common_prefix_len(&slices);

        let mut total_len = prefix_len;
        for slice in &slices {
            let suffix_len = slice.len() - prefix_len;
            if suffix_len > MAX_CONTEXT_ITEMS - total_len {
                return Err(ContextError::LimitExceeded);
            }
            total_len += suffix_len;
        }

        let mut joined = Vec::with_capacity(total_len);
        joined.extend_from_slice(&first.items()[..prefix_len]);
        for slice in &slices {
            joined.extend_from_slice(&slice[prefix_len..]);
        }
        Ok(Self { items: joined })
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContextStoreError {
    /// Snapshot contained duplicate entries for the same [`ContextId`].
    DuplicateId(ContextId),
    /// Restored next allocation watermark is not strictly greater than the highest stored [`ContextId`].
    NextIdNotPastMax {
        /// Highest stored [`ContextId`] in the snapshot.
        max_id: ContextId,
        /// Invalid proposed next allocation [`ContextId`].
        next_id: ContextId,
    },
    /// Snapshot assigned two distinct [`ContextId`] handles to identical [`Context`] values.
    DuplicateContext {
        /// Earlier [`ContextId`] already bound to the identical [`Context`].
        existing: ContextId,
        /// Later conflicting [`ContextId`] bound to the same [`Context`].
        duplicate: ContextId,
    },
    /// Snapshot contained more than [`MAX_CONTEXT_STORE_ENTRIES`] distinct entries.
    CapacityExceeded {
        /// Entry count that exceeded the maximum.
        count: usize,
        /// Maximum permitted entry count.
        max: usize,
    },
    /// Snapshot contained a [`Context`] whose payload exceeded [`MAX_CONTEXT_TOTAL_BYTES`].
    ByteLimitExceeded {
        /// [`ContextId`] of the oversized entry.
        id: ContextId,
        /// Observed payload byte count.
        actual: usize,
        /// Maximum permitted payload byte count.
        max: usize,
    },
}

impl core::fmt::Display for ContextStoreError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::DuplicateId(id) => write!(f, "duplicate context id {id}"),
            Self::NextIdNotPastMax { max_id, next_id } => {
                write!(f, "next context id {next_id} must exceed maximum stored id {max_id}")
            }
            Self::DuplicateContext { existing, duplicate } => {
                write!(f, "duplicate context value across ids {existing} and {duplicate}")
            }
            Self::CapacityExceeded { count, max } => {
                write!(f, "context store entry count {count} exceeds maximum {max}")
            }
            Self::ByteLimitExceeded { id, actual, max } => {
                write!(f, "context {id} payload size {actual} bytes exceeds maximum {max}")
            }
        }
    }
}

impl Error for ContextStoreError {}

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
    /// use symbiote_context::{Context, ContextStore};
    ///
    /// let mut store = ContextStore::<f64>::new();
    /// let ctx = Context::try_new(vec![f64::NAN]).unwrap();
    /// let _ = store.intern(ctx);
    /// ```
    ///
    /// # Errors
    ///
    /// Returns [`ContextError::ByteLimitExceeded`] when `context` exceeds
    /// [`MAX_CONTEXT_TOTAL_BYTES`].
    /// Returns [`ContextError::StoreCapacityExceeded`] when `context` is not
    /// present and the store already holds [`MAX_CONTEXT_STORE_ENTRIES`] entries.
    /// Returns [`ContextError::LimitExceeded`] when `context` is not present
    /// and the [`ContextId`] range is exhausted.
    pub fn intern(&mut self, context: Context<Item>) -> Result<ContextId, ContextError>
    where
        Item: Eq + Hash + ContextItemBytes,
    {
        let Ok(outcome) =
            self.intern_with_persist(context, |_, _| Ok::<(), core::convert::Infallible>(()));
        outcome
    }

    /// Returns the existing [`ContextId`] for `context`, or invokes `persist`
    /// with the next deterministic `(ContextId, &Context<Item>)` before
    /// committing `context` into this store.
    ///
    /// When `context` exceeds [`MAX_CONTEXT_TOTAL_BYTES`] or is already
    /// interned, `persist` is not called.
    /// When `persist` returns `Err(err)`, the store remains unchanged.
    ///
    /// # Errors
    ///
    /// Returns `Err(err)` when `persist` fails. Returns
    /// `Ok(Err(ContextError::ByteLimitExceeded))` when `context` exceeds
    /// [`MAX_CONTEXT_TOTAL_BYTES`]. Returns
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
        Item: Eq + Hash + ContextItemBytes,
    {
        if let Err(err) = context.check_byte_limit() {
            return Ok(Err(err));
        }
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
    /// use symbiote_context::{Context, ContextId, ContextStore};
    ///
    /// let ctx = Context::try_new(vec![f64::NAN]).unwrap();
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
    /// when two distinct [`ContextId`]s map to equal [`Context`] values,
    /// [`ContextStoreError::CapacityExceeded`] when more than
    /// [`MAX_CONTEXT_STORE_ENTRIES`] entries are supplied, or
    /// [`ContextStoreError::ByteLimitExceeded`] when any entry exceeds
    /// [`MAX_CONTEXT_TOTAL_BYTES`].
    pub fn from_entries(
        entries: impl IntoIterator<Item = (ContextId, Context<Item>)>,
    ) -> Result<Self, ContextStoreError>
    where
        Item: Eq + Hash + ContextItemBytes,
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
    /// [`MAX_CONTEXT_STORE_ENTRIES`] entries are supplied,
    /// [`ContextStoreError::ByteLimitExceeded`] when any entry exceeds
    /// [`MAX_CONTEXT_TOTAL_BYTES`], or
    /// [`ContextStoreError::NextIdNotPastMax`] when `next_id` is `Some(candidate)`
    /// with `candidate <= max_id`.
    pub fn from_entries_with_next_id(
        entries: impl IntoIterator<Item = (ContextId, Context<Item>)>,
        next_id: Option<ContextId>,
    ) -> Result<Self, ContextStoreError>
    where
        Item: Eq + Hash + ContextItemBytes,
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

fn collect_unique_entries<Item: Eq + Hash + ContextItemBytes>(
    entries: impl IntoIterator<Item = (ContextId, Context<Item>)>,
) -> Result<CollectedEntries<Item>, ContextStoreError> {
    let mut map: BTreeMap<ContextId, usize> = BTreeMap::new();
    let mut storage: Vec<StoredContext<Item>> = Vec::new();
    let mut by_hash = HashBucketTable::new();
    for (id, ctx) in entries {
        if map.contains_key(&id) {
            return Err(ContextStoreError::DuplicateId(id));
        }
        if ctx.check_byte_limit().is_err() {
            return Err(ContextStoreError::ByteLimitExceeded {
                id,
                actual: ctx.total_payload_bytes(),
                max: MAX_CONTEXT_TOTAL_BYTES,
            });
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

/// Computes the length of the longest common prefix across all `inputs`.
///
/// Returns `0` when `inputs` is empty.
#[must_use]
pub fn common_prefix_len<Item: Eq>(inputs: &[&[Item]]) -> usize {
    let Some((first, rest)) = inputs.split_first() else {
        return 0;
    };
    let mut prefix_len = first.len();
    for other in rest {
        let limit = prefix_len.min(other.len());
        let mut matched = 0;
        while matched < limit && first[matched] == other[matched] {
            matched += 1;
        }
        prefix_len = matched;
    }
    prefix_len
}

#[cfg(feature = "serde")]
impl<Item: serde::Serialize> serde::Serialize for Context<Item> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.items.serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de, Item: serde::Deserialize<'de>> serde::Deserialize<'de> for Context<Item> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BoundedItemsVisitor<Item>(core::marker::PhantomData<Item>);

        impl<'de, Item: serde::Deserialize<'de>> serde::de::Visitor<'de> for BoundedItemsVisitor<Item> {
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
                while let Some(item) = seq.next_element::<Item>()? {
                    if items.len() == MAX_CONTEXT_ITEMS {
                        return Err(serde::de::Error::custom(
                            "context item count exceeds MAX_CONTEXT_ITEMS",
                        ));
                    }
                    items.push(item);
                }
                Ok(Context { items })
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
impl<'de, Cap: serde::Deserialize<'de>, Item: serde::Deserialize<'de>> serde::Deserialize<'de>
    for EffectiveInput<Cap, Item>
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
    Item: proptest::arbitrary::Arbitrary + 'static,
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
        .prop_map(|items| Self { items })
        .boxed()
    }
}

#[cfg(feature = "proptest")]
impl<Cap, Item> proptest::arbitrary::Arbitrary for EffectiveInput<Cap, Item>
where
    Cap: proptest::arbitrary::Arbitrary + 'static,
    Cap::Strategy: 'static,
    Item: proptest::arbitrary::Arbitrary + 'static,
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
