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

#[cfg(all(feature = "verus", verus_keep_ghost))]
use vstd::prelude::{Seq, View, int, nat};

#[cfg(all(feature = "verus", verus_keep_ghost))]
#[allow(
    missing_docs,
    reason = "private Verus proof module is compiled only under verus_keep_ghost"
)]
mod verus_proofs;

#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
/// Maximum item count permitted inside one [`Context`].
pub const MAX_CONTEXT_ITEMS: usize = 256;

#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
/// Maximum distinct [`Context`] entries permitted inside one [`ContextStore`].
pub const MAX_CONTEXT_STORE_ENTRIES: usize = 65_537;

#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
/// Maximum total raw item payload bytes permitted inside one [`Context`]
/// (`2 MiB`, bounded so worst-case `6x` JSON escaping stays under `16 MiB`).
pub const MAX_CONTEXT_TOTAL_BYTES: usize = 2 * 1024 * 1024;

#[cfg(all(feature = "verus", verus_keep_ghost))]
vstd::prelude::verus! {
    /// Maximum item count permitted inside one [`Context`].
    pub const MAX_CONTEXT_ITEMS: usize = 256;

    /// Maximum distinct [`Context`] entries permitted inside one [`ContextStore`].
    pub const MAX_CONTEXT_STORE_ENTRIES: usize = 65_537;

    /// Maximum total raw item payload bytes permitted inside one [`Context`].
    pub const MAX_CONTEXT_TOTAL_BYTES: usize = 2 * 1024 * 1024;
}

/// Immutable identifier that references a [`Context`] value.
///
/// Valid identifiers lie in the inclusive range `1..=9_223_372_036_854_775_807`.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContextId(u64);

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

#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
/// Immutable, bounded sequence of context items.
///
/// Every [`Context`] holds at most [`MAX_CONTEXT_ITEMS`] items.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Context<Item> {
    items: Vec<Item>,
}

#[cfg(all(feature = "verus", verus_keep_ghost))]
vstd::prelude::verus! {
    /// Immutable, bounded sequence of context items.
    ///
    /// Every [`Context`] holds at most [`MAX_CONTEXT_ITEMS`] items.
    #[derive(Debug, PartialEq, Eq, Hash)]
    pub struct Context<Item> {
        items: Vec<Item>,
    }
}

#[cfg(all(feature = "verus", verus_keep_ghost))]
impl<Item: Clone> Clone for Context<Item> {
    fn clone(&self) -> Self {
        Self { items: self.items.clone() }
    }
}

#[cfg(all(feature = "verus", verus_keep_ghost))]
verin::verus! {
    impl<Item> View for Context<Item> {
        type V = Seq<Item>;

        closed spec fn view(&self) -> Seq<Item> {
            self.items@
        }
    }
}

verin::verus! {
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

/// Payload byte-accounting contract for items stored inside a [`Context`].
///
/// Implementations report the logical raw byte size of one item so both
/// in-memory and durable stores enforce the exact same
/// [`MAX_CONTEXT_TOTAL_BYTES`] cap deterministically.
pub trait ContextItemBytes {
    /// Return the logical raw payload byte count of this context item.
    fn context_item_bytes(&self) -> usize;
}

impl ContextItemBytes for str {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        self.len()
    }
}

impl ContextItemBytes for [u8] {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        self.len()
    }
}

impl ContextItemBytes for alloc::string::String {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        self.len()
    }
}

impl ContextItemBytes for Vec<u8> {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        self.len()
    }
}

impl<T: ContextItemBytes + ?Sized> ContextItemBytes for &T {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        (**self).context_item_bytes()
    }
}

impl<T: ContextItemBytes + ?Sized> ContextItemBytes for alloc::boxed::Box<T> {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        (**self).context_item_bytes()
    }
}

impl<T: ContextItemBytes + alloc::borrow::ToOwned + ?Sized> ContextItemBytes
    for alloc::borrow::Cow<'_, T>
{
    #[inline]
    fn context_item_bytes(&self) -> usize {
        (**self).context_item_bytes()
    }
}

impl<T: ContextItemBytes> ContextItemBytes for Option<T> {
    #[inline]
    fn context_item_bytes(&self) -> usize {
        self.as_ref().map_or(0, ContextItemBytes::context_item_bytes)
    }
}

macro_rules! impl_fixed_size_context_item_bytes {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl ContextItemBytes for $ty {
                #[inline]
                fn context_item_bytes(&self) -> usize {
                    core::mem::size_of::<Self>()
                }
            }
        )+
    };
}

impl_fixed_size_context_item_bytes!(
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    bool,
    char,
    ()
);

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
        let mut total: usize = 0;
        let mut i: usize = 0;
        while i < sizes.len()
            invariant
                i <= sizes@.len(),
                total <= MAX_CONTEXT_TOTAL_BYTES,
                total as nat == spec_sum_bytes(sizes@, i as nat),
            decreases sizes@.len() - i,
        {
            let item_bytes = sizes[i];
            match checked_add_payload_bytes(total, item_bytes) {
                Ok(next) => {
                    total = next;
                }
                Err(err) => {
                    proof {
                        assert(
                            spec_sum_bytes(sizes@, (i + 1) as nat)
                                == total as nat + item_bytes as nat
                        );
                        lemma_sum_bytes_monotone(sizes@, (i + 1) as nat, sizes@.len());
                    }
                    return Err(err);
                }
            }
            i += 1;
        }
        Ok(total)
    }
}

/// Validate that total raw item payload bytes across borrowed `slices` do not
/// exceed [`MAX_CONTEXT_TOTAL_BYTES`] without cloning any item.
///
/// # Errors
///
/// Returns [`ContextError::ByteLimitExceeded`] when the combined payload byte
/// count exceeds [`MAX_CONTEXT_TOTAL_BYTES`].
pub fn check_slices_byte_limit<Item: ContextItemBytes>(
    slices: &[&[Item]],
) -> Result<usize, ContextError> {
    let sizes: Vec<usize> = slices
        .iter()
        .flat_map(|slice| slice.iter().map(ContextItemBytes::context_item_bytes))
        .collect();
    checked_total_payload_bytes(&sizes)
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

/// Structural value-equality (`Eq + Hash`) `(capability, Context)` input key.
///
/// Equality and hashing compare the capability and bounded [`Context`] by
/// value rather than storing a cryptographic digest, deliberately excluding
/// runtime attempt identifiers and timing metadata so equal capabilities with
/// equal [`Context`] values share one key.
#[cfg(not(all(feature = "verus", verus_keep_ghost)))]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EffectiveInput<Cap, Item> {
    capability: Cap,
    context: Context<Item>,
}

#[cfg(all(feature = "verus", verus_keep_ghost))]
vstd::prelude::verus! {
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
}

verin::verus! {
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
        self.next_id = ContextId::try_new(id.into_inner() + 1).ok();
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
                ContextId::try_new(max_id.into_inner() + 1).ok()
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
mod tests {
    use alloc::string::ToString;
    use alloc::vec;
    use alloc::vec::Vec;

    #[cfg(feature = "proptest")]
    use proptest::prelude::*;

    use super::{
        Context, ContextError, ContextId, ContextItemBytes, ContextStore, ContextStoreError,
        EffectiveInput, MAX_CONTEXT_ITEMS, MAX_CONTEXT_STORE_ENTRIES, MAX_CONTEXT_TOTAL_BYTES,
        check_slices_byte_limit, common_prefix_len,
    };

    /// Bound to `spec/features/context.feature` (`@CTX-001`).
    #[test]
    fn ctx_001_context_id_accepts_valid_identifiers() {
        let min = ContextId::try_new(1);
        assert!(min.is_ok());
        assert_eq!(min.map(ContextId::into_inner), Ok(1));

        let max = ContextId::try_new(9_223_372_036_854_775_807);
        assert!(max.is_ok());
        assert_eq!(max.map(|id| *id.as_inner()), Ok(9_223_372_036_854_775_807));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-002`).
    #[test]
    fn ctx_002_context_id_rejects_out_of_range_identifiers() {
        assert!(ContextId::try_new(0).is_err());
        assert!(ContextId::try_new(9_223_372_036_854_775_808).is_err());
        assert!(ContextId::try_new(u64::MAX).is_err());
    }

    #[test]
    fn context_id_const_new_ordering_and_parsing() {
        let first = ContextId::const_new::<1>();
        let second = ContextId::const_new::<2>();
        assert!(first < second);
        assert_eq!(first.to_string(), "1");
        assert_eq!(second.to_string(), "2");
        assert_eq!("42".parse::<ContextId>().ok(), ContextId::try_new(42).ok());
        assert!("0".parse::<ContextId>().is_err());
        assert!("not-a-number".parse::<ContextId>().is_err());
    }

    #[test]
    fn context_error_closed_set_round_trip_and_display() {
        assert_eq!(
            ContextError::members(),
            &[
                ContextError::EmptyJoin,
                ContextError::LimitExceeded,
                ContextError::StoreCapacityExceeded,
                ContextError::ByteLimitExceeded,
            ]
        );
        for &err in ContextError::members() {
            assert_eq!(ContextError::parse(err.as_str()), Ok(err));
            assert_eq!(err.to_string(), err.as_str());
        }
        assert!(ContextError::parse("unknown").is_err());
    }

    #[test]
    fn context_item_bytes_and_check_byte_limit_enforce_bound() {
        struct SyntheticBytes(usize);

        impl ContextItemBytes for SyntheticBytes {
            fn context_item_bytes(&self) -> usize {
                self.0
            }
        }

        let checked = (|| -> Option<()> {
            assert_eq!("abc".context_item_bytes(), 3);
            assert_eq!(alloc::string::String::from("hello").context_item_bytes(), 5);
            assert_eq!(vec![1u8, 2, 3, 4].context_item_bytes(), 4);
            assert_eq!(alloc::boxed::Box::<str>::from("xy").context_item_bytes(), 2);
            assert_eq!(alloc::borrow::Cow::Borrowed("abcd").context_item_bytes(), 4);
            assert_eq!(Some("z").context_item_bytes(), 1);
            assert_eq!(None::<&str>.context_item_bytes(), 0);
            assert_eq!(42u64.context_item_bytes(), 8);
            assert_eq!(().context_item_bytes(), 0);

            let exact = Context::try_new(vec![
                SyntheticBytes(MAX_CONTEXT_TOTAL_BYTES - 10),
                SyntheticBytes(10),
            ])
            .ok()?;
            assert_eq!(exact.total_payload_bytes(), MAX_CONTEXT_TOTAL_BYTES);
            assert_eq!(exact.check_byte_limit(), Ok(MAX_CONTEXT_TOTAL_BYTES));

            let over_by_one =
                Context::try_new(vec![SyntheticBytes(MAX_CONTEXT_TOTAL_BYTES), SyntheticBytes(1)])
                    .ok()?;
            assert_eq!(over_by_one.total_payload_bytes(), MAX_CONTEXT_TOTAL_BYTES + 1);
            assert_eq!(over_by_one.check_byte_limit(), Err(ContextError::ByteLimitExceeded));

            let saturating =
                Context::try_new(vec![SyntheticBytes(usize::MAX), SyntheticBytes(usize::MAX)])
                    .ok()?;
            assert_eq!(saturating.total_payload_bytes(), usize::MAX);
            assert_eq!(saturating.check_byte_limit(), Err(ContextError::ByteLimitExceeded));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-003`).
    #[test]
    fn ctx_003_empty_context_has_zero_items() {
        let ctx: Context<u64> = Context::empty();
        assert_eq!(ctx.len(), 0);
        assert!(ctx.is_empty());
        assert_eq!(ctx.items(), &[] as &[u64]);
        assert_eq!(Context::<u64>::default(), ctx);
    }

    /// Bound to `spec/features/context.feature` (`@CTX-004`).
    #[test]
    fn ctx_004_context_accepts_up_to_max_items() {
        let raw: Vec<usize> = (0..MAX_CONTEXT_ITEMS).collect();
        let ctx = Context::try_new(raw.clone());
        assert_eq!(ctx.as_ref().map(Context::len), Ok(MAX_CONTEXT_ITEMS));
        assert_eq!(ctx.as_ref().map(Context::is_empty), Ok(false));
        assert_eq!(ctx.as_ref().map(Context::items), Ok(raw.as_slice()));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-005`).
    #[test]
    fn ctx_005_context_rejects_above_max_items() {
        let raw: Vec<usize> = (0..=MAX_CONTEXT_ITEMS).collect();
        assert_eq!(Context::try_new(raw), Err(ContextError::LimitExceeded));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-006`).
    #[test]
    fn ctx_006_context_extend_appends_immutably() {
        let base = Context::try_new(vec![1_u64, 2]);
        let expected = Context::try_new(vec![1_u64, 2, 3, 4]);
        assert_eq!(base.as_ref().map(|ctx| ctx.extend(&[3, 4])), Ok(expected));
        assert_eq!(base.as_ref().map(Context::items), Ok(&[1_u64, 2][..]));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-007`).
    #[test]
    fn ctx_007_context_extend_rejects_overflow_above_max() {
        let base = Context::try_new(vec![7_u64; MAX_CONTEXT_ITEMS - 1]);
        assert_eq!(
            base.as_ref().map(|ctx| ctx.extend(&[1, 2])),
            Ok(Err(ContextError::LimitExceeded))
        );
        assert_eq!(
            base.as_ref().map(|ctx| ctx.extend(&[1]).map(|c| c.len())),
            Ok(Ok(MAX_CONTEXT_ITEMS))
        );
    }

    /// Bound to `spec/features/context.feature` (`@CTX-008`).
    #[test]
    fn ctx_008_common_prefix_len_finds_maximal_shared_prefix() {
        let empty: &[&[u64]] = &[];
        assert_eq!(common_prefix_len(empty), 0);
        assert_eq!(common_prefix_len(&[&[1_u64, 2, 3][..]]), 3);
        assert_eq!(common_prefix_len(&[&[1_u64, 2, 3][..], &[1, 2, 4][..], &[1, 2, 5, 6][..]]), 2);
        assert_eq!(common_prefix_len(&[&[1_u64, 2, 3][..], &[1, 2][..]]), 2);
        assert_eq!(common_prefix_len(&[&[1_u64, 2][..], &[3, 4][..]]), 0);
    }

    /// Bound to `spec/features/context.feature` (`@CTX-009`).
    #[test]
    fn ctx_009_join_rejects_empty_input_slice() {
        let empty: &[&Context<u64>] = &[];
        assert_eq!(Context::join(empty), Err(ContextError::EmptyJoin));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-010`).
    #[test]
    fn ctx_010_join_singleton_is_identity() {
        let single = Context::try_new(vec![1_u64, 2, 3]);
        assert_eq!(single.as_ref().map(|ctx| Context::join(&[ctx])), Ok(single.clone()));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-011`).
    #[test]
    fn ctx_011_join_deduplicates_longest_common_prefix() {
        let left = Context::try_new(vec![1_u64, 2, 3]);
        let right = Context::try_new(vec![1_u64, 2, 4]);
        let expected = Context::try_new(vec![1_u64, 2, 3, 4]);
        assert_eq!(
            left.as_ref().ok().zip(right.as_ref().ok()).map(|(l, r)| Context::join(&[l, r])),
            Some(expected)
        );
    }

    /// Bound to `spec/features/context.feature` (`@CTX-012`).
    #[test]
    fn ctx_012_join_preserves_declared_port_order() {
        let a = Context::try_new(vec![1_u64, 2]);
        let b = Context::try_new(vec![1_u64, 3]);
        let ab = Context::try_new(vec![1_u64, 2, 3]);
        let ba = Context::try_new(vec![1_u64, 3, 2]);
        assert_eq!(
            a.as_ref().ok().zip(b.as_ref().ok()).map(|(lhs, rhs)| Context::join(&[lhs, rhs])),
            Some(ab)
        );
        assert_eq!(
            b.as_ref().ok().zip(a.as_ref().ok()).map(|(lhs, rhs)| Context::join(&[lhs, rhs])),
            Some(ba)
        );
    }

    /// Bound to `spec/features/context.feature` (`@CTX-013`).
    #[test]
    fn ctx_013_join_rejects_combined_length_above_max() {
        let a = Context::try_new(vec![1_u64; 200]);
        let b = Context::try_new(vec![2_u64; 100]);
        assert_eq!(
            a.as_ref().ok().zip(b.as_ref().ok()).map(|(lhs, rhs)| Context::join(&[lhs, rhs])),
            Some(Err(ContextError::LimitExceeded))
        );
    }

    /// Bound to `spec/features/context.feature` (`@CTX-014`).
    #[test]
    fn ctx_014_effective_input_equal_when_capability_and_context_match() {
        use core::hash::{Hash, Hasher};

        #[derive(Default)]
        struct SumHasher(u64);
        impl Hasher for SumHasher {
            fn finish(&self) -> u64 {
                self.0
            }
            fn write(&mut self, bytes: &[u8]) {
                for &b in bytes {
                    self.0 = self.0.wrapping_mul(31).wrapping_add(u64::from(b));
                }
            }
        }

        let ctx_a = Context::try_new(vec![1_u64, 2]);
        let ctx_b = Context::try_new(vec![1_u64, 2]);
        let pair = ctx_a.ok().zip(ctx_b.ok()).map(|(a, b)| {
            let key_a = EffectiveInput::new("summarize", a);
            let key_b = EffectiveInput::new("summarize", b);
            assert_eq!(key_a, key_b);
            assert_eq!(key_a.capability(), &"summarize");
            assert_eq!(key_a.context().items(), &[1, 2]);

            let mut h_a = SumHasher::default();
            key_a.hash(&mut h_a);
            let mut h_b = SumHasher::default();
            key_b.hash(&mut h_b);
            assert_eq!(h_a.finish(), h_b.finish());

            let (cap, ctx) = key_a.into_parts();
            assert_eq!(cap, "summarize");
            assert_eq!(ctx.items(), &[1, 2]);
        });
        assert_eq!(pair, Some(()));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-015`).
    #[test]
    fn ctx_015_effective_input_differs_when_capability_or_context_differs() {
        let ctx_a = Context::try_new(vec![1_u64, 2]);
        let ctx_b = Context::try_new(vec![1_u64, 3]);
        let checked = ctx_a.ok().zip(ctx_b.ok()).map(|(a, b)| {
            let base = EffectiveInput::new("summarize", a.clone());
            let other_cap = EffectiveInput::new("translate", a);
            let other_ctx = EffectiveInput::new("summarize", b);
            assert_ne!(base, other_cap);
            assert_ne!(base, other_ctx);
        });
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-016`).
    #[test]
    fn ctx_016_context_store_allocates_and_deduplicates_deterministically() {
        let mut store: ContextStore<u64> = ContextStore::default();
        assert!(store.is_empty());
        assert_eq!(store.len(), 0);
        assert_eq!(store.get(ContextId::const_new::<1>()), None);

        let a = Context::try_new(vec![1_u64, 2]);
        let b = Context::try_new(vec![1_u64, 3]);
        let checked = a.ok().zip(b.ok()).map(|(ctx_a, ctx_b)| {
            assert_eq!(store.find_id(&ctx_a), None);
            let id1 = store.intern(ctx_a.clone());
            let id2 = store.intern(ctx_b.clone());
            let id1_again = store.intern(ctx_a.clone());

            assert_eq!(id1, Ok(ContextId::const_new::<1>()));
            assert_eq!(id2, Ok(ContextId::const_new::<2>()));
            assert_eq!(id1_again, id1);
            assert_eq!(store.len(), 2);
            assert!(!store.is_empty());
            assert_eq!(store.get(ContextId::const_new::<1>()), Some(&ctx_a));
            assert_eq!(store.get(ContextId::const_new::<2>()), Some(&ctx_b));
            assert_eq!(store.find_id(&ctx_b), Some(ContextId::const_new::<2>()));
        });
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-017`).
    #[test]
    fn ctx_017_context_store_rejects_new_entries_when_id_range_exhausted() {
        let max_id = ContextId::const_new::<9_223_372_036_854_775_807>();
        let mut store: ContextStore<u64> = ContextStore::with_start_id(max_id);
        let a = Context::try_new(vec![1_u64]);
        let b = Context::try_new(vec![2_u64]);
        let checked = a.ok().zip(b.ok()).map(|(ctx_a, ctx_b)| {
            assert_eq!(store.intern(ctx_a.clone()), Ok(max_id));
            assert_eq!(store.intern(ctx_a), Ok(max_id));
            assert_eq!(store.intern(ctx_b), Err(ContextError::LimitExceeded));
            assert_eq!(store.len(), 1);
        });
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-018`).
    #[test]
    fn ctx_018_context_store_enforces_entry_cap_and_resolves_hash_collisions() {
        #[derive(Debug, Clone, PartialEq, Eq)]
        struct CollidingItem(u64);

        impl core::hash::Hash for CollidingItem {
            fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                state.write_u8(0);
            }
        }

        impl ContextItemBytes for CollidingItem {
            fn context_item_bytes(&self) -> usize {
                core::mem::size_of::<u64>()
            }
        }

        // 1. Hash collisions in one bucket disambiguate cleanly by exact Eq.
        let collision_checked = (|| -> Option<()> {
            let mut col_store: ContextStore<CollidingItem> = ContextStore::new();
            let a = Context::try_new(vec![CollidingItem(1)]).ok()?;
            let b = Context::try_new(vec![CollidingItem(2)]).ok()?;
            let id_a = col_store.intern(a.clone()).ok()?;
            let id_b = col_store.intern(b.clone()).ok()?;
            assert_ne!(id_a, id_b);
            assert_eq!(col_store.find_id(&a), Some(id_a));
            assert_eq!(col_store.find_id(&b), Some(id_b));
            assert_eq!(col_store.intern(b.clone()), Ok(id_b));

            let restored = ContextStore::from_entries([(id_b, b), (id_a, a)]).ok()?;
            assert_eq!(restored, col_store);
            Some(())
        })();
        assert_eq!(collision_checked, Some(()));

        // 2. Real MAX_CONTEXT_STORE_ENTRIES (65_537) cap interns fast via hash index,
        // still deduplicates existing entries at cap, and rejects the 65_538th distinct entry.
        let cap_checked = (|| -> Option<()> {
            let mut store: ContextStore<usize> = ContextStore::new();
            for i in 0..MAX_CONTEXT_STORE_ENTRIES {
                let ctx = Context::try_new(vec![i]).ok()?;
                let expected_id = ContextId::try_new((i + 1) as u64).ok()?;
                assert_eq!(store.intern(ctx), Ok(expected_id));
            }
            assert_eq!(store.len(), MAX_CONTEXT_STORE_ENTRIES);
            // Existing entry deduplicates even at full store capacity.
            assert_eq!(
                store.intern(Context::try_new(vec![0]).ok()?),
                Ok(ContextId::const_new::<1>())
            );
            // New entry past capacity fails closed with StoreCapacityExceeded.
            assert_eq!(
                store.intern(Context::try_new(vec![MAX_CONTEXT_STORE_ENTRIES]).ok()?),
                Err(ContextError::StoreCapacityExceeded)
            );
            // Restoring MAX_CONTEXT_STORE_ENTRIES + 1 entries fails closed with CapacityExceeded.
            let mut oversized = store.entries();
            let extra_id = ContextId::try_new((MAX_CONTEXT_STORE_ENTRIES + 1) as u64).ok()?;
            oversized.push((extra_id, Context::try_new(vec![MAX_CONTEXT_STORE_ENTRIES]).ok()?));
            let err = ContextStore::from_entries(oversized);
            assert_eq!(
                err,
                Err(ContextStoreError::CapacityExceeded {
                    count: MAX_CONTEXT_STORE_ENTRIES + 1,
                    max: MAX_CONTEXT_STORE_ENTRIES,
                })
            );
            if let Err(display_err) = err {
                assert!(display_err.to_string().contains("exceeds maximum"));
            }
            Some(())
        })();
        assert_eq!(cap_checked, Some(()));
    }

    #[test]
    fn context_store_hash_buckets_rehash_and_compare_by_value() {
        let checked = (|| -> Option<()> {
            let mut a: ContextStore<usize> = ContextStore::new();
            let c0 = Context::try_new(vec![0]).ok()?;
            assert_eq!(a.find_id(&c0), None);
            for i in 0..40 {
                let ctx = Context::try_new(vec![i]).ok()?;
                let id = a.intern(ctx.clone()).ok()?;
                assert_eq!(a.find_id(&ctx), Some(id));
            }
            // Equal after rebuilding from reversed entry order (different insertion order, same bijection).
            let mut rev_entries = a.entries();
            rev_entries.reverse();
            let b = ContextStore::from_entries(rev_entries).ok()?;
            assert_eq!(a, b);

            // Different next_id, length, key set, or value makes stores unequal.
            let c_diff_next = ContextStore::with_start_id(ContextId::const_new::<2>());
            assert_ne!(ContextStore::<usize>::new(), c_diff_next);
            let mut shorter = ContextStore::<usize>::new();
            let _ = shorter.intern(c0.clone()).ok()?;
            assert_ne!(a, shorter);
            let mut diff_val = ContextStore::<usize>::new();
            let _ = diff_val.intern(Context::try_new(vec![999]).ok()?).ok()?;
            assert_ne!(shorter, diff_val);
            let diff_key = ContextStore::from_entries_with_next_id(
                [(ContextId::const_new::<2>(), c0)],
                Some(ContextId::const_new::<3>()),
            )
            .ok()?;
            let same_next = ContextStore::from_entries_with_next_id(
                [(ContextId::const_new::<1>(), Context::try_new(vec![0]).ok()?)],
                Some(ContextId::const_new::<3>()),
            )
            .ok()?;
            assert_ne!(diff_key, same_next);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn context_store_hash_mixing_spreads_uniform_byte_family_without_spurious_eq() {
        use core::hash::{Hash, Hasher};
        use core::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct EqCountedByte {
            byte: u8,
            eq_calls: alloc::sync::Arc<AtomicUsize>,
        }

        impl Clone for EqCountedByte {
            fn clone(&self) -> Self {
                Self { byte: self.byte, eq_calls: alloc::sync::Arc::clone(&self.eq_calls) }
            }
        }

        impl PartialEq for EqCountedByte {
            fn eq(&self, other: &Self) -> bool {
                let _ = self.eq_calls.fetch_add(1, Ordering::Relaxed);
                self.byte == other.byte
            }
        }

        impl Eq for EqCountedByte {}

        impl Hash for EqCountedByte {
            fn hash<H: Hasher>(&self, state: &mut H) {
                self.byte.hash(state);
            }
        }

        impl ContextItemBytes for EqCountedByte {
            fn context_item_bytes(&self) -> usize {
                1
            }
        }

        let checked = (|| -> Option<()> {
            let eq_calls = alloc::sync::Arc::new(AtomicUsize::new(0));
            let make_ctx = |byte: u8| {
                let items: Vec<EqCountedByte> = (0..256)
                    .map(|_| EqCountedByte { byte, eq_calls: alloc::sync::Arc::clone(&eq_calls) })
                    .collect();
                Context::try_new(items).ok()
            };

            let mut store: ContextStore<EqCountedByte> = ContextStore::new();
            let mut entries = Vec::with_capacity(192);
            for i in 0u8..192 {
                let ctx = make_ctx(i)?;
                let id = store.intern(ctx.clone()).ok()?;
                entries.push((id, ctx));
            }

            // 192 distinct repeated-byte contexts must spread across many buckets and
            // require zero full-context equality comparisons during insertion.
            assert_eq!(store.by_hash.buckets.len(), 256);
            let non_empty_buckets =
                store.by_hash.buckets.iter().filter(|bucket| !bucket.is_empty()).count();
            let max_bucket_len = store.by_hash.buckets.iter().map(Vec::len).max().unwrap_or(0);
            assert!(
                non_empty_buckets >= 100,
                "expected well-spread buckets, got only {non_empty_buckets} non-empty"
            );
            assert!(max_bucket_len <= 8, "expected small max bucket depth, got {max_bucket_len}");
            assert_eq!(eq_calls.load(Ordering::Relaxed), 0);

            // Absent 193rd repeated-byte context compares hashes only (0 eq calls).
            let absent = make_ctx(192)?;
            assert_eq!(store.find_id(&absent), None);
            assert_eq!(eq_calls.load(Ordering::Relaxed), 0);

            // Reconstructing via from_entries also avoids spurious equality comparisons.
            let rebuilt = ContextStore::from_entries(entries).ok()?;
            assert_eq!(eq_calls.load(Ordering::Relaxed), 0);
            assert_eq!(rebuilt.len(), 192);
            assert_eq!(rebuilt.find_id(&absent), None);
            assert_eq!(eq_calls.load(Ordering::Relaxed), 0);

            // Looking up one present entry checks equality only against its own matching slot.
            let present = make_ctx(7)?;
            assert_eq!(store.find_id(&present), Some(ContextId::const_new::<8>()));
            assert_eq!(eq_calls.load(Ordering::Relaxed), 256);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-019`).
    #[test]
    fn ctx_019_context_store_enforces_max_context_total_bytes() {
        let checked = (|| -> Option<()> {
            let mut store: ContextStore<alloc::string::String> = ContextStore::new();
            let exact = Context::try_new(vec!["a".repeat(MAX_CONTEXT_TOTAL_BYTES)]).ok()?;
            let id = store.intern(exact.clone()).ok()?;
            assert_eq!(id, ContextId::const_new::<1>());
            assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));

            let oversized =
                Context::try_new(vec!["a".repeat(MAX_CONTEXT_TOTAL_BYTES), "b".into()]).ok()?;
            let mut persist_called = false;
            let interned = store.intern_with_persist(oversized.clone(), |_, _| {
                persist_called = true;
                Ok::<(), ()>(())
            });
            assert_eq!(interned, Ok(Err(ContextError::ByteLimitExceeded)));
            assert!(!persist_called);
            assert_eq!(store.len(), 1);
            assert_eq!(store.next_id(), Some(ContextId::const_new::<2>()));

            let restore_err =
                ContextStore::from_entries([(ContextId::const_new::<1>(), oversized)]);
            assert_eq!(
                restore_err,
                Err(ContextStoreError::ByteLimitExceeded {
                    id: ContextId::const_new::<1>(),
                    actual: MAX_CONTEXT_TOTAL_BYTES + 1,
                    max: MAX_CONTEXT_TOTAL_BYTES,
                })
            );
            if let Err(display_err) = restore_err {
                assert!(display_err.to_string().contains("payload size"));
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn context_store_intern_with_persist_commits_only_after_callback_succeeds() {
        let checked = (|| -> Option<()> {
            let mut store: ContextStore<u64> = ContextStore::new();
            let c1 = Context::try_new(vec![1_u64]).ok()?;
            let c2 = Context::try_new(vec![2_u64]).ok()?;

            // Failing persist leaves store and next_id completely unchanged.
            let failed = store.intern_with_persist(c1.clone(), |id, ctx| {
                assert_eq!(id, ContextId::const_new::<1>());
                assert_eq!(ctx, &c1);
                Err("disk full")
            });
            assert_eq!(failed, Err("disk full"));
            assert!(store.is_empty());
            assert_eq!(store.next_id(), Some(ContextId::const_new::<1>()));

            // Succeeding persist commits entry and advances next_id.
            let mut persisted = Vec::new();
            let ok = store.intern_with_persist(c1.clone(), |id, ctx| -> Result<(), &'static str> {
                persisted.push((id, ctx.clone()));
                Ok(())
            });
            assert_eq!(ok, Ok(Ok(ContextId::const_new::<1>())));
            assert_eq!(persisted, vec![(ContextId::const_new::<1>(), c1.clone())]);

            // Interning an already-present Context skips persist callback.
            let mut called = false;
            let reused = store.intern_with_persist(c1, |_, _| -> Result<(), &'static str> {
                called = true;
                Ok(())
            });
            assert_eq!(reused, Ok(Ok(ContextId::const_new::<1>())));
            assert!(!called);

            // Exhausted ContextId range returns Ok(Err(LimitExceeded)) without invoking persist.
            let mut exhausted: ContextStore<u64> =
                ContextStore::from_entries_with_next_id(Vec::new(), None).ok()?;
            let mut called_exhausted = false;
            let over = exhausted.intern_with_persist(c2, |_, _| -> Result<(), &'static str> {
                called_exhausted = true;
                Ok(())
            });
            assert_eq!(over, Ok(Err(ContextError::LimitExceeded)));
            assert!(!called_exhausted);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn context_store_entries_and_from_entries_preserve_ids_and_reject_duplicates() {
        let checked = (|| -> Option<()> {
            let empty: ContextStore<u64> = ContextStore::from_entries(Vec::new()).ok()?;
            assert!(empty.is_empty());
            assert_eq!(empty.entries(), Vec::new());

            let c1 = Context::try_new(vec![1_u64]).ok()?;
            let c2 = Context::try_new(vec![2_u64]).ok()?;
            let c3 = Context::try_new(vec![3_u64]).ok()?;

            // Out-of-order input with gaps restores sorted entries and advances next_id past max.
            let id2 = ContextId::const_new::<2>();
            let id7 = ContextId::const_new::<7>();
            let mut restored =
                ContextStore::from_entries(vec![(id7, c2.clone()), (id2, c1.clone())]).ok()?;
            assert_eq!(restored.entries(), vec![(id2, c1.clone()), (id7, c2.clone())]);
            assert_eq!(restored.intern(c1.clone()), Ok(id2));
            assert_eq!(restored.intern(c3), Ok(ContextId::const_new::<8>()));

            // Exhausted max ContextId restores with next_id = None.
            let max_id = ContextId::const_new::<9_223_372_036_854_775_807>();
            let mut at_max = ContextStore::from_entries(vec![(max_id, c1.clone())]).ok()?;
            assert_eq!(at_max.intern(c1.clone()), Ok(max_id));
            assert_eq!(at_max.intern(c2.clone()), Err(ContextError::LimitExceeded));

            // Duplicate ContextId fails closed with ContextStoreError::DuplicateId.
            let dup = ContextStore::from_entries(vec![(id2, c1.clone()), (id2, c2.clone())]);
            assert_eq!(dup, Err(ContextStoreError::DuplicateId(id2)));
            if let Err(err) = dup {
                assert_eq!(err.to_string(), "duplicate context id 2");
            }

            // Explicit watermark preserves empty custom start_id and rejects watermarks <= max_id.
            let mut empty_custom: ContextStore<u64> =
                ContextStore::from_entries_with_next_id(Vec::new(), Some(id7)).ok()?;
            assert_eq!(empty_custom.next_id(), Some(id7));
            assert_eq!(empty_custom.intern(c1.clone()), Ok(id7));
            assert_eq!(empty_custom.next_id(), Some(ContextId::const_new::<8>()));

            let mut exhausted_empty: ContextStore<u64> =
                ContextStore::from_entries_with_next_id(Vec::new(), None).ok()?;
            assert_eq!(exhausted_empty.next_id(), None);
            assert_eq!(exhausted_empty.intern(c1.clone()), Err(ContextError::LimitExceeded));

            let valid_gap = ContextStore::from_entries_with_next_id(
                vec![(id2, c1.clone())],
                Some(ContextId::const_new::<10>()),
            )
            .ok()?;
            assert_eq!(valid_gap.next_id(), Some(ContextId::const_new::<10>()));

            let non_empty_exhausted =
                ContextStore::from_entries_with_next_id(vec![(id2, c1.clone())], None).ok()?;
            assert_eq!(non_empty_exhausted.next_id(), None);

            let bad_watermark =
                ContextStore::from_entries_with_next_id(vec![(id7, c2.clone())], Some(id7));
            assert_eq!(
                bad_watermark,
                Err(ContextStoreError::NextIdNotPastMax { max_id: id7, next_id: id7 })
            );
            if let Err(err) = bad_watermark {
                assert!(err.to_string().contains("must exceed maximum stored id 7"));
            }
            assert_eq!(
                ContextStore::from_entries_with_next_id(vec![(id7, c2)], Some(id2)),
                Err(ContextStoreError::NextIdNotPastMax { max_id: id7, next_id: id2 })
            );
            assert_eq!(
                ContextStore::from_entries_with_next_id(
                    vec![(id2, c1.clone()), (id2, c1.clone())],
                    Some(id7)
                ),
                Err(ContextStoreError::DuplicateId(id2))
            );

            // Duplicate Context value under distinct ContextIds fails closed with DuplicateContext.
            let dup_ctx = ContextStore::from_entries(vec![(id2, c1.clone()), (id7, c1)]);
            assert_eq!(
                dup_ctx,
                Err(ContextStoreError::DuplicateContext { existing: id2, duplicate: id7 })
            );
            if let Err(err) = dup_ctx {
                assert_eq!(err.to_string(), "duplicate context value across ids 2 and 7");
            }
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn context_and_id_serde_round_trip_and_dos_cap() {
        let id = ContextId::const_new::<7>();
        assert_eq!(serde_json::to_string(&id).as_deref().ok(), Some("7"));
        assert_eq!(serde_json::from_str::<ContextId>("7").ok(), Some(id));
        assert!(serde_json::from_str::<ContextId>("0").is_err());

        let ctx = Context::try_new(vec![1_u64, 2, 3]);
        assert_eq!(
            ctx.as_ref().ok().and_then(|c| serde_json::to_string(c).ok()).as_deref(),
            Some("[1,2,3]")
        );
        assert_eq!(serde_json::from_str::<Context<u64>>("[1,2,3]").ok(), ctx.ok());

        let oversized = vec![1_u64; MAX_CONTEXT_ITEMS + 1];
        let oversized_res = serde_json::to_string(&oversized)
            .ok()
            .map(|json| serde_json::from_str::<Context<u64>>(&json).is_err());
        assert_eq!(oversized_res, Some(true));

        let key_json = Context::try_new(vec![10_u64, 20])
            .ok()
            .map(|ctx| EffectiveInput::new(7_u32, ctx))
            .and_then(|key| {
                serde_json::to_string(&key).ok().map(|json| {
                    let exact = json == r#"{"capability":7,"context":[10,20]}"#;
                    let decoded = serde_json::from_str::<EffectiveInput<u32, u64>>(&json).ok();
                    exact && decoded == Some(key)
                })
            });
        assert_eq!(key_json, Some(true));
        assert!(
            serde_json::from_str::<EffectiveInput<u32, u64>>(
                r#"{"capability":7,"context":[1],"extra":true}"#
            )
            .is_err()
        );
    }

    #[cfg(feature = "proptest")]
    #[test]
    fn context_id_and_context_proptest_strategies() {
        verin::testing::assert_boundaries::<ContextId>();
        let mut runner = proptest::test_runner::TestRunner::deterministic();
        assert!(any::<ContextError>().new_tree(&mut runner).is_ok());
        let sampled_len = any::<Context<u8>>()
            .new_tree(&mut runner)
            .map(|tree| tree.current().len() <= MAX_CONTEXT_ITEMS);
        assert_eq!(sampled_len, Ok(true));
        let sampled_key = any::<EffectiveInput<u16, u8>>()
            .new_tree(&mut runner)
            .map(|tree| tree.current().context().len() <= MAX_CONTEXT_ITEMS);
        assert_eq!(sampled_key, Ok(true));
    }

    mod check_slices_byte_limit {
        use core::sync::atomic::{AtomicUsize, Ordering};

        use super::*;

        #[derive(Debug)]
        struct CountedBytes {
            bytes: usize,
            clones: alloc::sync::Arc<AtomicUsize>,
        }

        impl PartialEq for CountedBytes {
            fn eq(&self, other: &Self) -> bool {
                self.bytes == other.bytes
            }
        }

        impl Eq for CountedBytes {}

        impl Clone for CountedBytes {
            fn clone(&self) -> Self {
                let _ = self.clones.fetch_add(1, Ordering::Relaxed);
                Self { bytes: self.bytes, clones: alloc::sync::Arc::clone(&self.clones) }
            }
        }

        impl ContextItemBytes for CountedBytes {
            fn context_item_bytes(&self) -> usize {
                self.bytes
            }
        }

        #[test]
        fn enforces_exact_boundary_without_cloning_items() {
            let clones = alloc::sync::Arc::new(AtomicUsize::new(0));
            let half_a = [CountedBytes {
                bytes: MAX_CONTEXT_TOTAL_BYTES / 2,
                clones: alloc::sync::Arc::clone(&clones),
            }];
            let half_b = [CountedBytes {
                bytes: MAX_CONTEXT_TOTAL_BYTES / 2,
                clones: alloc::sync::Arc::clone(&clones),
            }];
            let one = [CountedBytes { bytes: 1, clones: alloc::sync::Arc::clone(&clones) }];

            assert_eq!(check_slices_byte_limit::<CountedBytes>(&[]), Ok(0));
            assert_eq!(
                check_slices_byte_limit(&[&half_a[..], &half_b[..]]),
                Ok(MAX_CONTEXT_TOTAL_BYTES)
            );
            assert_eq!(
                check_slices_byte_limit(&[&half_a[..], &half_b[..], &one[..]]),
                Err(ContextError::ByteLimitExceeded)
            );
            assert_eq!(clones.load(Ordering::Relaxed), 0);
        }
    }

    mod context {
        use core::sync::atomic::{AtomicUsize, Ordering};

        use super::*;

        #[derive(Debug)]
        struct CountedItem {
            tag: u8,
            bytes: usize,
            clones: alloc::sync::Arc<AtomicUsize>,
        }

        impl PartialEq for CountedItem {
            fn eq(&self, other: &Self) -> bool {
                self.tag == other.tag && self.bytes == other.bytes
            }
        }

        impl Eq for CountedItem {}

        impl Clone for CountedItem {
            fn clone(&self) -> Self {
                let _ = self.clones.fetch_add(1, Ordering::Relaxed);
                Self {
                    tag: self.tag,
                    bytes: self.bytes,
                    clones: alloc::sync::Arc::clone(&self.clones),
                }
            }
        }

        impl ContextItemBytes for CountedItem {
            fn context_item_bytes(&self) -> usize {
                self.bytes
            }
        }

        mod extend_checked_bytes {
            use super::*;

            #[test]
            fn rejects_item_and_byte_overflows_with_zero_clones() {
                let checked = (|| -> Option<()> {
                    let clones = alloc::sync::Arc::new(AtomicUsize::new(0));
                    let make = |tag, bytes| CountedItem {
                        tag,
                        bytes,
                        clones: alloc::sync::Arc::clone(&clones),
                    };
                    let base =
                        Context::try_new(vec![make(1, MAX_CONTEXT_TOTAL_BYTES / 2 + 1)]).ok()?;
                    let over = [make(2, MAX_CONTEXT_TOTAL_BYTES / 2 + 1)];
                    assert_eq!(
                        base.extend_checked_bytes(&over),
                        Err(ContextError::ByteLimitExceeded)
                    );
                    assert_eq!(clones.load(Ordering::Relaxed), 0);

                    let full = Context::try_new(vec![0u8; MAX_CONTEXT_ITEMS]).ok()?;
                    assert_eq!(full.extend_checked_bytes(&[1u8]), Err(ContextError::LimitExceeded));

                    // Exact MAX_CONTEXT_ITEMS boundary (255 + 1 = 256 succeeds; 255 + 2 fails).
                    let almost_full = Context::try_new(vec![0u8; MAX_CONTEXT_ITEMS - 1]).ok()?;
                    let exact_full = almost_full.extend_checked_bytes(&[1u8]).ok()?;
                    assert_eq!(exact_full.len(), MAX_CONTEXT_ITEMS);
                    assert_eq!(
                        almost_full.extend_checked_bytes(&[1u8, 2u8]),
                        Err(ContextError::LimitExceeded)
                    );

                    let fits = [make(3, MAX_CONTEXT_TOTAL_BYTES / 2 - 1)];
                    let extended = base.extend_checked_bytes(&fits).ok()?;
                    assert_eq!(extended.len(), 2);
                    assert_eq!(clones.load(Ordering::Relaxed), 2);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod join_checked_bytes {
            use super::*;

            #[test]
            fn rejects_empty_item_and_byte_overflows_with_zero_clones() {
                let checked = (|| -> Option<()> {
                    assert_eq!(
                        Context::<u8>::join_checked_bytes(&[]),
                        Err(ContextError::EmptyJoin)
                    );

                    let clones = alloc::sync::Arc::new(AtomicUsize::new(0));
                    let make = |tag, bytes| CountedItem {
                        tag,
                        bytes,
                        clones: alloc::sync::Arc::clone(&clones),
                    };
                    let left =
                        Context::try_new(vec![make(0, 16), make(1, MAX_CONTEXT_TOTAL_BYTES / 2)])
                            .ok()?;
                    let right =
                        Context::try_new(vec![make(0, 16), make(2, MAX_CONTEXT_TOTAL_BYTES / 2)])
                            .ok()?;
                    assert_eq!(
                        Context::join_checked_bytes(&[&left, &right]),
                        Err(ContextError::ByteLimitExceeded)
                    );
                    assert_eq!(clones.load(Ordering::Relaxed), 0);

                    let big_a = Context::try_new((0..200u16).collect()).ok()?;
                    let big_b = Context::try_new((1000..1200u16).collect()).ok()?;
                    assert_eq!(
                        Context::join_checked_bytes(&[&big_a, &big_b]),
                        Err(ContextError::LimitExceeded)
                    );

                    // Exact MAX_CONTEXT_ITEMS disjoint join boundary (128 + 128 = 256; 128 + 129 fails).
                    let half = MAX_CONTEXT_ITEMS / 2;
                    let half_a = Context::try_new((0..u16::try_from(half).ok()?).collect()).ok()?;
                    let half_b =
                        Context::try_new((1000..1000 + u16::try_from(half).ok()?).collect())
                            .ok()?;
                    let exact_join = Context::join_checked_bytes(&[&half_a, &half_b]).ok()?;
                    assert_eq!(exact_join.len(), MAX_CONTEXT_ITEMS);
                    let over_b =
                        Context::try_new((1000..1000 + u16::try_from(half + 1).ok()?).collect())
                            .ok()?;
                    assert_eq!(
                        Context::join_checked_bytes(&[&half_a, &over_b]),
                        Err(ContextError::LimitExceeded)
                    );

                    let small_l = Context::try_new(vec![make(0, 10), make(1, 20)]).ok()?;
                    let small_r = Context::try_new(vec![make(0, 10), make(2, 30)]).ok()?;
                    let joined = Context::join_checked_bytes(&[&small_l, &small_r]).ok()?;
                    assert_eq!(joined.len(), 3);
                    assert_eq!(clones.load(Ordering::Relaxed), 3);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }
    }

    mod context_store {
        use super::*;

        mod find_id {
            use super::*;

            #[test]
            fn locates_interned_contexts_handles_collisions_and_returns_none_when_absent() {
                #[derive(Debug, Clone, PartialEq, Eq)]
                struct FixedHash(u8);

                impl core::hash::Hash for FixedHash {
                    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
                        state.write_u8(7);
                    }
                }

                impl ContextItemBytes for FixedHash {
                    fn context_item_bytes(&self) -> usize {
                        1
                    }
                }

                let checked = (|| -> Option<()> {
                    let mut store = ContextStore::<usize>::new();
                    let empty = Context::empty();
                    assert_eq!(store.find_id(&empty), None);
                    for i in 0..40 {
                        let ctx = Context::try_new(vec![i]).ok()?;
                        let id = store.intern(ctx.clone()).ok()?;
                        assert_eq!(store.find_id(&ctx), Some(id));
                    }
                    assert_eq!(store.find_id(&Context::try_new(vec![999]).ok()?), None);

                    let mut col = ContextStore::<FixedHash>::new();
                    let a = Context::try_new(vec![FixedHash(1)]).ok()?;
                    let b = Context::try_new(vec![FixedHash(2)]).ok()?;
                    let c = Context::try_new(vec![FixedHash(3)]).ok()?;
                    let id_a = col.intern(a.clone()).ok()?;
                    let id_b = col.intern(b.clone()).ok()?;
                    assert_eq!(col.find_id(&a), Some(id_a));
                    assert_eq!(col.find_id(&b), Some(id_b));
                    assert_eq!(col.find_id(&c), None);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod intern {
            use super::*;

            #[test]
            fn allocates_deduplicates_and_rejects_byte_and_id_overflows() {
                let checked = (|| -> Option<()> {
                    let mut store = ContextStore::<alloc::string::String>::new();
                    let c1 = Context::try_new(vec!["alpha".into()]).ok()?;
                    let id1 = store.intern(c1.clone()).ok()?;
                    assert_eq!(id1, ContextId::const_new::<1>());
                    assert_eq!(store.intern(c1), Ok(id1));

                    let oversized =
                        Context::try_new(vec!["x".repeat(MAX_CONTEXT_TOTAL_BYTES), "!".into()])
                            .ok()?;
                    assert_eq!(store.intern(oversized), Err(ContextError::ByteLimitExceeded));

                    let max_id = ContextId::const_new::<9_223_372_036_854_775_807>();
                    let mut at_max = ContextStore::<u8>::with_start_id(max_id);
                    assert_eq!(at_max.intern(Context::try_new(vec![1]).ok()?), Ok(max_id));
                    assert_eq!(
                        at_max.intern(Context::try_new(vec![2]).ok()?),
                        Err(ContextError::LimitExceeded)
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod intern_with_persist {
            use super::*;

            #[test]
            fn persists_fresh_valid_entries_and_rolls_back_on_error_or_rejection() {
                let checked = (|| -> Option<()> {
                    let mut store = ContextStore::<alloc::string::String>::new();
                    let ok_ctx = Context::try_new(vec!["hello".into()]).ok()?;
                    let over =
                        Context::try_new(vec!["a".repeat(MAX_CONTEXT_TOTAL_BYTES), "b".into()])
                            .ok()?;

                    let mut calls = 0usize;
                    assert_eq!(
                        store.intern_with_persist(over, |_, _| -> Result<(), &'static str> {
                            calls += 1;
                            Ok(())
                        }),
                        Ok(Err(ContextError::ByteLimitExceeded))
                    );
                    assert_eq!(calls, 0);

                    assert_eq!(
                        store.intern_with_persist(ok_ctx.clone(), |id, ctx| {
                            calls += 1;
                            assert_eq!(id, ContextId::const_new::<1>());
                            assert_eq!(ctx, &ok_ctx);
                            Err("io")
                        }),
                        Err("io")
                    );
                    assert_eq!(calls, 1);
                    assert!(store.is_empty());

                    assert_eq!(
                        store.intern_with_persist(
                            ok_ctx.clone(),
                            |_, _| -> Result<(), &'static str> {
                                calls += 1;
                                Ok(())
                            }
                        ),
                        Ok(Ok(ContextId::const_new::<1>()))
                    );
                    assert_eq!(calls, 2);

                    assert_eq!(
                        store.intern_with_persist(ok_ctx, |_, _| -> Result<(), &'static str> {
                            calls += 1;
                            Ok(())
                        }),
                        Ok(Ok(ContextId::const_new::<1>()))
                    );
                    assert_eq!(calls, 2);

                    let mut exhausted =
                        ContextStore::<u8>::from_entries_with_next_id(Vec::new(), None).ok()?;
                    assert_eq!(
                        exhausted.intern_with_persist(
                            Context::try_new(vec![1]).ok()?,
                            |_, _| -> Result<(), &'static str> {
                                calls += 1;
                                Ok(())
                            }
                        ),
                        Ok(Err(ContextError::LimitExceeded))
                    );
                    assert_eq!(calls, 2);
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod from_entries {
            use super::*;

            #[test]
            fn restores_bijection_and_rejects_duplicate_id_context_and_oversized_payload() {
                let checked = (|| -> Option<()> {
                    let id2 = ContextId::const_new::<2>();
                    let id5 = ContextId::const_new::<5>();
                    let a = Context::try_new(vec!["a".into()]).ok()?;
                    let b = Context::try_new(vec!["b".into()]).ok()?;
                    let restored = ContextStore::<alloc::string::String>::from_entries([
                        (id5, b.clone()),
                        (id2, a.clone()),
                    ])
                    .ok()?;
                    assert_eq!(restored.entries(), vec![(id2, a.clone()), (id5, b)]);
                    assert_eq!(restored.next_id(), Some(ContextId::const_new::<6>()));

                    assert_eq!(
                        ContextStore::from_entries([(id2, a.clone()), (id2, a.clone())]),
                        Err(ContextStoreError::DuplicateId(id2))
                    );
                    assert_eq!(
                        ContextStore::from_entries([(id2, a.clone()), (id5, a)]),
                        Err(ContextStoreError::DuplicateContext { existing: id2, duplicate: id5 })
                    );
                    let over =
                        Context::try_new(vec!["z".repeat(MAX_CONTEXT_TOTAL_BYTES), "!".into()])
                            .ok()?;
                    assert_eq!(
                        ContextStore::from_entries([(id2, over)]),
                        Err(ContextStoreError::ByteLimitExceeded {
                            id: id2,
                            actual: MAX_CONTEXT_TOTAL_BYTES + 1,
                            max: MAX_CONTEXT_TOTAL_BYTES,
                        })
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod from_entries_with_next_id {
            use super::*;

            #[test]
            fn preserves_valid_watermarks_and_rejects_watermark_at_or_below_max() {
                let checked = (|| -> Option<()> {
                    let id3 = ContextId::const_new::<3>();
                    let id8 = ContextId::const_new::<8>();
                    let c = Context::try_new(vec![42u8]).ok()?;

                    let empty_custom =
                        ContextStore::<u8>::from_entries_with_next_id(Vec::new(), Some(id8))
                            .ok()?;
                    assert_eq!(empty_custom.next_id(), Some(id8));

                    let valid =
                        ContextStore::from_entries_with_next_id([(id3, c.clone())], Some(id8))
                            .ok()?;
                    assert_eq!(valid.next_id(), Some(id8));

                    let exhausted =
                        ContextStore::from_entries_with_next_id([(id3, c.clone())], None).ok()?;
                    assert_eq!(exhausted.next_id(), None);

                    assert_eq!(
                        ContextStore::from_entries_with_next_id([(id3, c.clone())], Some(id3)),
                        Err(ContextStoreError::NextIdNotPastMax { max_id: id3, next_id: id3 })
                    );
                    assert_eq!(
                        ContextStore::from_entries_with_next_id([(id8, c)], Some(id3),),
                        Err(ContextStoreError::NextIdNotPastMax { max_id: id8, next_id: id3 })
                    );
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod provenance_witness {
            use super::*;

            #[test]
            fn tracks_append_only_growth_and_forked_clones_precisely() {
                let checked = (|| -> Option<()> {
                    let mut s0: ContextStore<u32> = ContextStore::new();
                    let w0_empty = s0.provenance_witness();
                    assert!(s0.is_monotonic_extension_of(&w0_empty));

                    let _ = s0.intern(Context::try_new(vec![1]).ok()?).ok()?;
                    let w0_one = s0.provenance_witness();
                    assert!(s0.is_monotonic_extension_of(&w0_empty));
                    assert!(s0.is_monotonic_extension_of(&w0_one));

                    let mut s1 = s0.clone();
                    assert!(s1.is_monotonic_extension_of(&w0_one));

                    // Diverging intern on s0 invalidates w0_two for s1, and w1_two for s0.
                    let _ = s0.intern(Context::try_new(vec![2]).ok()?).ok()?;
                    let w0_two = s0.provenance_witness();
                    let _ = s1.intern(Context::try_new(vec![3]).ok()?).ok()?;
                    let w1_two = s1.provenance_witness();

                    assert!(s0.is_monotonic_extension_of(&w0_two));
                    assert!(!s1.is_monotonic_extension_of(&w0_two));
                    assert!(s1.is_monotonic_extension_of(&w0_one));
                    assert!(s1.is_monotonic_extension_of(&w1_two));
                    assert!(!s0.is_monotonic_extension_of(&w1_two));

                    // Independent store built from_entries never matches another store's witness.
                    let independent = ContextStore::from_entries(s0.entries()).ok()?;
                    assert!(!independent.is_monotonic_extension_of(&w0_one));
                    assert!(!independent.is_monotonic_extension_of(&w0_two));

                    // Deep clone chain past MAX_STORE_LINEAGE_DEPTH resets cleanly and fails closed.
                    let mut deep = s0.clone();
                    for _ in 0..=crate::MAX_STORE_LINEAGE_DEPTH {
                        deep = deep.clone();
                    }
                    assert!(!deep.is_monotonic_extension_of(&w0_one));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod is_monotonic_extension_of {
            use super::*;

            #[test]
            fn handles_two_hop_clones_and_rejects_unrelated_or_pre_growth_witnesses() {
                let checked = (|| -> Option<()> {
                    let mut base: ContextStore<u32> = ContextStore::new();
                    let _ = base.intern(Context::try_new(vec![10]).ok()?).ok()?;
                    let w_base_1 = base.provenance_witness();

                    let mut mid = base.clone();
                    let _ = mid.intern(Context::try_new(vec![20]).ok()?).ok()?;
                    let w_mid_2 = mid.provenance_witness();

                    let mut leaf = mid.clone();
                    let _ = leaf.intern(Context::try_new(vec![30]).ok()?).ok()?;

                    assert!(leaf.is_monotonic_extension_of(&w_base_1));
                    assert!(leaf.is_monotonic_extension_of(&w_mid_2));
                    assert!(!mid.is_monotonic_extension_of(&leaf.provenance_witness()));

                    let _ = base.intern(Context::try_new(vec![99]).ok()?).ok()?;
                    assert!(!leaf.is_monotonic_extension_of(&base.provenance_witness()));
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::vec;
    use alloc::vec::Vec;

    use proptest::prelude::*;

    use super::{
        Context, ContextError, ContextId, ContextItemBytes, ContextStore, ContextStoreError,
        MAX_CONTEXT_ITEMS, MAX_CONTEXT_TOTAL_BYTES, check_slices_byte_limit, common_prefix_len,
    };

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct PropSyntheticBytes(usize);

    impl ContextItemBytes for PropSyntheticBytes {
        fn context_item_bytes(&self) -> usize {
            self.0
        }
    }

    mod check_slices_byte_limit {
        use super::*;

        proptest! {
            #[test]
            fn matches_exact_sum_across_arbitrary_slice_partitions(
                groups in prop::collection::vec(
                    prop::collection::vec(
                        prop_oneof![
                            0usize..=1024,
                            (MAX_CONTEXT_TOTAL_BYTES / 2 - 2)..=(MAX_CONTEXT_TOTAL_BYTES / 2 + 2),
                        ],
                        0..=4,
                    ),
                    0..=6,
                ),
            ) {
                let owned: Vec<Vec<PropSyntheticBytes>> = groups
                    .iter()
                    .map(|g| g.iter().copied().map(PropSyntheticBytes).collect())
                    .collect();
                let slices: Vec<&[PropSyntheticBytes]> = owned.iter().map(Vec::as_slice).collect();
                let sum: u128 = groups
                    .iter()
                    .flatten()
                    .map(|&n| u128::try_from(n).unwrap_or(0))
                    .sum();
                let max_u128 = u128::try_from(MAX_CONTEXT_TOTAL_BYTES).unwrap_or(0);
                if sum <= max_u128 {
                    prop_assert_eq!(
                        check_slices_byte_limit(&slices),
                        Ok(usize::try_from(sum).unwrap_or(0))
                    );
                } else {
                    prop_assert_eq!(
                        check_slices_byte_limit(&slices),
                        Err(ContextError::ByteLimitExceeded)
                    );
                }
            }
        }
    }

    mod context {
        use super::*;

        mod extend_checked_bytes {
            use super::*;

            proptest! {
                #[test]
                fn matches_extend_and_byte_limit_contract(
                    base_sizes in prop::collection::vec(0usize..=MAX_CONTEXT_TOTAL_BYTES / 2, 0..=8),
                    suffix_sizes in prop::collection::vec(0usize..=MAX_CONTEXT_TOTAL_BYTES / 2, 0..=8),
                ) {
                    let base_items: Vec<PropSyntheticBytes> =
                        base_sizes.iter().copied().map(PropSyntheticBytes).collect();
                    let suffix_items: Vec<PropSyntheticBytes> =
                        suffix_sizes.iter().copied().map(PropSyntheticBytes).collect();
                    if let Ok(base) = Context::try_new(base_items) {
                        let sum: u128 = base_sizes
                            .iter()
                            .chain(suffix_sizes.iter())
                            .map(|&n| u128::try_from(n).unwrap_or(0))
                            .sum();
                        let res = base.extend_checked_bytes(&suffix_items);
                        if sum <= u128::try_from(MAX_CONTEXT_TOTAL_BYTES).unwrap_or(0) {
                            prop_assert_eq!(res, base.extend(&suffix_items));
                        } else {
                            prop_assert_eq!(res, Err(ContextError::ByteLimitExceeded));
                        }
                    }
                }

                #[test]
                fn enforces_exact_item_count_boundary_at_max_context_items(
                    base_len in (MAX_CONTEXT_ITEMS - 2)..=MAX_CONTEXT_ITEMS,
                    suffix_len in 0usize..=3,
                ) {
                    let base = Context::try_new(vec![1u8; base_len]);
                    prop_assert!(base.is_ok());
                    if let Ok(base) = base {
                        let suffix = vec![2u8; suffix_len];
                        let res = base.extend_checked_bytes(&suffix);
                        if base_len + suffix_len <= MAX_CONTEXT_ITEMS {
                            prop_assert_eq!(res.map(|c| c.len()), Ok(base_len + suffix_len));
                        } else {
                            prop_assert_eq!(res, Err(ContextError::LimitExceeded));
                        }
                    }
                }
            }
        }

        mod join_checked_bytes {
            use super::*;

            proptest! {
                #[test]
                fn matches_join_and_byte_limit_contract(
                    raw_inputs in prop::collection::vec(
                        prop::collection::vec(
                            prop_oneof![
                                0usize..=1024,
                                (MAX_CONTEXT_TOTAL_BYTES / 2 - 2)..=(MAX_CONTEXT_TOTAL_BYTES / 2 + 2),
                            ],
                            0..=4,
                        ),
                        1..=5,
                    ),
                ) {
                    let contexts: Vec<Context<PropSyntheticBytes>> = raw_inputs
                        .iter()
                        .filter_map(|items| {
                            Context::try_new(
                                items.iter().copied().map(PropSyntheticBytes).collect(),
                            )
                            .ok()
                        })
                        .collect();
                    let refs: Vec<&Context<PropSyntheticBytes>> = contexts.iter().collect();
                    let checked = Context::join_checked_bytes(&refs);
                    let plain = Context::join(&refs);
                    match plain {
                        Ok(ctx) if ctx.check_byte_limit().is_ok() => prop_assert_eq!(checked, Ok(ctx)),
                        Ok(_) => prop_assert_eq!(checked, Err(ContextError::ByteLimitExceeded)),
                        Err(err) => prop_assert_eq!(checked, Err(err)),
                    }
                }

                #[test]
                fn enforces_exact_disjoint_join_count_boundary_at_max_context_items(
                    left_len in (MAX_CONTEXT_ITEMS / 2 - 2)..=(MAX_CONTEXT_ITEMS / 2 + 2),
                    right_len in (MAX_CONTEXT_ITEMS / 2 - 2)..=(MAX_CONTEXT_ITEMS / 2 + 2),
                ) {
                    let left = Context::try_new((0..u16::try_from(left_len).unwrap_or(0)).collect());
                    let right = Context::try_new(
                        (1000..1000 + u16::try_from(right_len).unwrap_or(0)).collect(),
                    );
                    prop_assert!(left.is_ok() && right.is_ok());
                    if let (Ok(left), Ok(right)) = (left, right) {
                        let res = Context::join_checked_bytes(&[&left, &right]);
                        if left_len + right_len <= MAX_CONTEXT_ITEMS {
                            prop_assert_eq!(res.map(|c| c.len()), Ok(left_len + right_len));
                        } else {
                            prop_assert_eq!(res, Err(ContextError::LimitExceeded));
                        }
                    }
                }
            }
        }

        mod total_payload_bytes {
            use super::*;

            proptest! {
                #[test]
                fn matches_saturating_sum_of_item_bytes(
                    sizes in prop::collection::vec(0usize..=MAX_CONTEXT_TOTAL_BYTES, 0..=16),
                ) {
                    let expected = sizes.iter().copied().fold(0usize, usize::saturating_add);
                    let items: Vec<PropSyntheticBytes> =
                        sizes.into_iter().map(PropSyntheticBytes).collect();
                    let ctx = Context::try_new(items);
                    prop_assert!(ctx.is_ok());
                    if let Ok(ctx) = ctx {
                        prop_assert_eq!(ctx.total_payload_bytes(), expected);
                    }
                }
            }
        }

        mod check_byte_limit {
            use super::*;

            proptest! {
                #[test]
                fn accepts_iff_exact_sum_within_max_context_total_bytes(
                    sizes in prop::collection::vec(
                        prop_oneof![
                            0usize..=4_096,
                            (MAX_CONTEXT_TOTAL_BYTES / 2 - 4)..=(MAX_CONTEXT_TOTAL_BYTES / 2 + 4),
                            (MAX_CONTEXT_TOTAL_BYTES - 2)..=(MAX_CONTEXT_TOTAL_BYTES + 2),
                        ],
                        0..=8,
                    ),
                ) {
                    let exact_sum: u128 = sizes.iter().map(|&n| u128::try_from(n).unwrap_or(0)).sum();
                    let items: Vec<PropSyntheticBytes> =
                        sizes.into_iter().map(PropSyntheticBytes).collect();
                    let ctx = Context::try_new(items);
                    prop_assert!(ctx.is_ok());
                    if let Ok(ctx) = ctx {
                        let max_u128 = u128::try_from(MAX_CONTEXT_TOTAL_BYTES).unwrap_or(0);
                        if exact_sum <= max_u128 {
                            prop_assert_eq!(
                                ctx.check_byte_limit(),
                                Ok(usize::try_from(exact_sum).unwrap_or(0))
                            );
                        } else {
                            prop_assert_eq!(
                                ctx.check_byte_limit(),
                                Err(ContextError::ByteLimitExceeded)
                            );
                        }
                    }
                }
            }
        }
    }

    mod context_store {
        use super::*;

        mod find_id {
            use super::*;

            proptest! {
                #[test]
                fn returns_assigned_id_for_present_contexts_and_none_for_absent(
                    values in prop::collection::vec(0_u8..48, 0..=40),
                    probe in 48_u8..64,
                ) {
                    let mut store = ContextStore::<u8>::new();
                    let mut expected = alloc::collections::BTreeMap::new();
                    for v in values {
                        let ctx = Context::try_new(vec![v]);
                        prop_assert!(ctx.is_ok());
                        if let Ok(ctx) = ctx {
                            let id = store.intern(ctx.clone());
                            prop_assert!(id.is_ok());
                            if let Ok(id) = id {
                                let _ = expected.entry(v).or_insert(id);
                                prop_assert_eq!(store.find_id(&ctx), expected.get(&v).copied());
                            }
                        }
                    }
                    let absent = Context::try_new(vec![probe]);
                    prop_assert!(absent.is_ok());
                    if let Ok(absent) = absent {
                        prop_assert_eq!(store.find_id(&absent), None);
                    }
                }
            }
        }

        mod intern {
            use super::*;

            proptest! {
                #[test]
                fn enforces_byte_limit_and_deduplicates_across_rehash_sizes(
                    sizes in prop::collection::vec(
                        prop_oneof![
                            0usize..=1024,
                            (MAX_CONTEXT_TOTAL_BYTES - 2)..=(MAX_CONTEXT_TOTAL_BYTES + 2),
                        ],
                        0..=32,
                    ),
                ) {
                    let mut store = ContextStore::new();
                    for size in sizes {
                        let ctx = Context::try_new(vec![PropSyntheticBytes(size)]);
                        prop_assert!(ctx.is_ok());
                        if let Ok(ctx) = ctx {
                            let res = store.intern(ctx.clone());
                            if size <= MAX_CONTEXT_TOTAL_BYTES {
                                prop_assert!(res.is_ok());
                                prop_assert_eq!(store.intern(ctx.clone()), res);
                                prop_assert_eq!(store.find_id(&ctx), res.ok());
                            } else {
                                prop_assert_eq!(res, Err(ContextError::ByteLimitExceeded));
                                prop_assert_eq!(store.find_id(&ctx), None);
                            }
                        }
                    }
                }
            }
        }

        mod intern_with_persist {
            use super::*;

            proptest! {
                #[test]
                fn invokes_persist_only_for_fresh_valid_contexts_and_preserves_state_on_err(
                    sizes in prop::collection::vec(
                        prop_oneof![
                            0usize..=64,
                            (MAX_CONTEXT_TOTAL_BYTES - 1)..=(MAX_CONTEXT_TOTAL_BYTES + 1),
                        ],
                        0..=24,
                    ),
                    fail_persist in any::<bool>(),
                ) {
                    let mut store = ContextStore::<PropSyntheticBytes>::new();
                    for size in sizes {
                        let ctx = Context::try_new(vec![PropSyntheticBytes(size)]);
                        prop_assert!(ctx.is_ok());
                        if let Ok(ctx) = ctx {
                            let already = store.find_id(&ctx);
                            let len_before = store.len();
                            let next_before = store.next_id();
                            let mut called = false;
                            let res = store.intern_with_persist(ctx.clone(), |_, _| {
                                called = true;
                                if fail_persist { Err("persist-err") } else { Ok(()) }
                            });
                            if size > MAX_CONTEXT_TOTAL_BYTES {
                                prop_assert_eq!(res, Ok(Err(ContextError::ByteLimitExceeded)));
                                prop_assert!(!called);
                                prop_assert_eq!(store.len(), len_before);
                                prop_assert_eq!(store.next_id(), next_before);
                            } else if let Some(existing) = already {
                                prop_assert_eq!(res, Ok(Ok(existing)));
                                prop_assert!(!called);
                                prop_assert_eq!(store.len(), len_before);
                            } else if fail_persist {
                                prop_assert_eq!(res, Err("persist-err"));
                                prop_assert!(called);
                                prop_assert_eq!(store.len(), len_before);
                                prop_assert_eq!(store.next_id(), next_before);
                            } else {
                                prop_assert!(matches!(res, Ok(Ok(_))));
                                prop_assert!(called);
                                prop_assert_eq!(store.len(), len_before + 1);
                            }
                        }
                    }
                }
            }
        }

        mod from_entries {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_unique_entries_and_rejects_duplicate_ids_or_values(
                    raw_ids in prop::collection::vec(1_u64..=128, 0..=16),
                    raw_vals in prop::collection::vec(0_u8..16, 0..=16),
                ) {
                    let count = raw_ids.len().min(raw_vals.len());
                    let mut entries = Vec::with_capacity(count);
                    let mut seen_ids = alloc::collections::BTreeSet::new();
                    let mut seen_vals = alloc::collections::BTreeSet::new();
                    let mut dup_id = None;
                    let mut dup_val = false;
                    for i in 0..count {
                        let id = ContextId::try_new(raw_ids[i]);
                        let ctx = Context::try_new(vec![raw_vals[i]]);
                        prop_assert!(id.is_ok() && ctx.is_ok());
                        if let (Ok(id), Ok(ctx)) = (id, ctx) {
                            if dup_id.is_none() && !dup_val {
                                if !seen_ids.insert(id) {
                                    dup_id = Some(id);
                                } else if !seen_vals.insert(raw_vals[i]) {
                                    dup_val = true;
                                }
                            }
                            entries.push((id, ctx));
                        }
                    }
                    let res = ContextStore::from_entries(entries.clone());
                    if let Some(id) = dup_id {
                        prop_assert_eq!(res, Err(ContextStoreError::DuplicateId(id)));
                    } else if dup_val {
                        let is_dup_ctx = matches!(res, Err(ContextStoreError::DuplicateContext { .. }));
                        prop_assert!(is_dup_ctx);
                    } else {
                        prop_assert!(res.is_ok());
                        if let Ok(store) = res {
                            prop_assert_eq!(store.len(), count);
                            for (id, ctx) in &entries {
                                prop_assert_eq!(store.get(*id), Some(ctx));
                                prop_assert_eq!(store.find_id(ctx), Some(*id));
                            }
                        }
                    }
                }
            }
        }

        mod from_entries_with_next_id {
            use super::*;

            proptest! {
                #[test]
                fn accepts_watermarks_strictly_past_max_and_rejects_at_or_below_max(
                    max_raw in 1_u64..=512,
                    candidate_raw in 1_u64..=1024,
                    use_none in any::<bool>(),
                ) {
                    let max_id = ContextId::try_new(max_raw);
                    let candidate = ContextId::try_new(candidate_raw);
                    let ctx = Context::try_new(vec![1u8]);
                    prop_assert!(max_id.is_ok() && candidate.is_ok() && ctx.is_ok());
                    if let (Ok(max_id), Ok(candidate), Ok(ctx)) = (max_id, candidate, ctx) {
                        let watermark = if use_none { None } else { Some(candidate) };
                        let res = ContextStore::from_entries_with_next_id([(max_id, ctx)], watermark);
                        if use_none || candidate > max_id {
                            prop_assert_eq!(res.map(|s| s.next_id()), Ok(watermark));
                        } else {
                            prop_assert_eq!(
                                res,
                                Err(ContextStoreError::NextIdNotPastMax {
                                    max_id,
                                    next_id: candidate,
                                })
                            );
                        }
                    }
                }
            }
        }

        mod provenance_witness {
            use super::*;

            proptest! {
                #[test]
                fn remains_valid_under_append_and_clones_and_rejects_divergent_forks(
                    prefix in prop::collection::vec(0_u8..32, 0..=8),
                    left_extra in prop::collection::vec(32_u8..64, 1..=6),
                    right_extra in prop::collection::vec(64_u8..96, 1..=6),
                    clone_hops in 0usize..=20,
                ) {
                    let mut store = ContextStore::new();
                    for v in prefix {
                        if let Ok(ctx) = Context::try_new(vec![v]) {
                            let _ = store.intern(ctx);
                        }
                    }
                    let w_prefix = store.provenance_witness();
                    prop_assert!(store.is_monotonic_extension_of(&w_prefix));

                    let mut fork = store.clone();
                    for v in left_extra {
                        if let Ok(ctx) = Context::try_new(vec![v]) {
                            let _ = store.intern(ctx);
                        }
                    }
                    let w_left = store.provenance_witness();
                    for v in right_extra {
                        if let Ok(ctx) = Context::try_new(vec![v]) {
                            let _ = fork.intern(ctx);
                        }
                    }
                    let w_right = fork.provenance_witness();

                    prop_assert!(store.is_monotonic_extension_of(&w_prefix));
                    prop_assert!(fork.is_monotonic_extension_of(&w_prefix));
                    prop_assert!(!fork.is_monotonic_extension_of(&w_left));
                    prop_assert!(!store.is_monotonic_extension_of(&w_right));

                    let mut chained = store.clone();
                    for _ in 0..clone_hops {
                        chained = chained.clone();
                    }
                    let expected = clone_hops < crate::MAX_STORE_LINEAGE_DEPTH;
                    prop_assert_eq!(chained.is_monotonic_extension_of(&w_left), expected);
                }
            }
        }

        mod is_monotonic_extension_of {
            use super::*;

            proptest! {
                #[test]
                fn rejects_independent_rebuilt_stores_and_pre_intern_forks(
                    items in prop::collection::vec(0_u8..64, 1..=8),
                ) {
                    let mut orig = ContextStore::new();
                    let pre_clone = orig.clone();
                    for v in items {
                        if let Ok(ctx) = Context::try_new(vec![v]) {
                            let _ = orig.intern(ctx);
                        }
                    }
                    let w = orig.provenance_witness();
                    prop_assert!(orig.is_monotonic_extension_of(&w));
                    prop_assert!(!pre_clone.is_monotonic_extension_of(&w));
                    if let Ok(rebuilt) = ContextStore::from_entries(orig.entries()) {
                        prop_assert!(!rebuilt.is_monotonic_extension_of(&w));
                    }
                }
            }
        }
    }

    proptest! {
        #[test]
        fn prop_context_id_accepts_in_range(raw in 1_u64..=9_223_372_036_854_775_807) {
            let id = ContextId::try_new(raw);
            prop_assert!(id.is_ok());
            prop_assert_eq!(id.map(ContextId::into_inner), Ok(raw));
        }

        #[test]
        fn prop_context_id_rejects_above_max(raw in 9_223_372_036_854_775_808_u64..=u64::MAX) {
            prop_assert!(ContextId::try_new(raw).is_err());
        }

        #[test]
        fn prop_context_try_new_and_extend_respect_max_bound(
            base in prop::collection::vec(any::<u16>(), 0..=MAX_CONTEXT_ITEMS),
            suffix in prop::collection::vec(any::<u16>(), 0..=64),
        ) {
            let ctx = Context::try_new(base.clone());
            prop_assert_eq!(ctx.as_ref().map(Context::items), Ok(base.as_slice()));
            let res = ctx.and_then(|c| c.extend(&suffix));
            if base.len() + suffix.len() <= MAX_CONTEXT_ITEMS {
                let mut expected = base;
                expected.extend_from_slice(&suffix);
                prop_assert_eq!(res.as_ref().map(Context::items), Ok(expected.as_slice()));
            } else {
                prop_assert_eq!(res, Err(ContextError::LimitExceeded));
            }
        }

        #[test]
        fn prop_common_prefix_len_is_common_and_maximal(
            inputs in prop::collection::vec(prop::collection::vec(0_u8..4, 0..16), 1..8),
        ) {
            let slices: Vec<&[u8]> = inputs.iter().map(Vec::as_slice).collect();
            let prefix = common_prefix_len(&slices);
            for slice in &slices {
                prop_assert!(prefix <= slice.len());
                prop_assert_eq!(&slice[..prefix], &slices[0][..prefix]);
            }
            let at_shortest = slices.iter().any(|slice| slice.len() == prefix);
            let differs_at_prefix = slices
                .iter()
                .any(|slice| slice.len() > prefix && slices[0].len() > prefix && slice[prefix] != slices[0][prefix]);
            prop_assert!(at_shortest || differs_at_prefix);
        }

        #[test]
        fn prop_join_matches_lcp_and_port_order_and_bound(
            raw_inputs in prop::collection::vec(prop::collection::vec(0_u8..4, 0..=80), 1..=6),
        ) {
            let contexts: Vec<Context<u8>> = raw_inputs
                .iter()
                .filter_map(|items| Context::try_new(items.clone()).ok())
                .collect();
            prop_assert_eq!(contexts.len(), raw_inputs.len());
            let refs: Vec<&Context<u8>> = contexts.iter().collect();
            let slices: Vec<&[u8]> = contexts.iter().map(Context::items).collect();
            let prefix = common_prefix_len(&slices);

            let mut expected = Vec::new();
            expected.extend_from_slice(&slices[0][..prefix]);
            for slice in &slices {
                expected.extend_from_slice(&slice[prefix..]);
            }

            let joined = Context::join(&refs);
            if expected.len() <= MAX_CONTEXT_ITEMS {
                prop_assert_eq!(joined.as_ref().map(Context::items), Ok(expected.as_slice()));
                prop_assert!(joined.as_ref().is_ok_and(|ctx| ctx.len() <= MAX_CONTEXT_ITEMS));
            } else {
                prop_assert_eq!(joined, Err(ContextError::LimitExceeded));
            }
        }

        #[test]
        fn prop_context_store_intern_is_idempotent_and_retrievable(
            raw_inputs in prop::collection::vec(prop::collection::vec(0_u8..4, 0..=16), 0..=12),
        ) {
            let mut store = ContextStore::new();
            for raw in raw_inputs {
                let ctx = Context::try_new(raw);
                prop_assert!(ctx.is_ok());
                if let Ok(ctx) = ctx {
                    let first = store.intern(ctx.clone());
                    let second = store.intern(ctx.clone());
                    prop_assert_eq!(first, second);
                    prop_assert_eq!(first.ok().and_then(|id| store.get(id)), Some(&ctx));
                    prop_assert_eq!(store.find_id(&ctx), first.ok());
                }
            }
        }

        #[test]
        fn prop_context_store_entries_round_trip_and_advance_watermark(
            pairs in prop::collection::btree_map(
                1_u64..=1024,
                prop::collection::vec(0_u8..4, 0..=8),
                0..=12,
            ),
        ) {
            let entries: Vec<(ContextId, Context<u8>)> = pairs
                .into_iter()
                .filter_map(|(raw_id, items)| {
                    ContextId::try_new(raw_id).ok().zip(Context::try_new(items).ok())
                })
                .collect();
            let mut seen_values = Vec::new();
            let mut has_dup_value = false;
            for (_, ctx) in &entries {
                if seen_values.contains(ctx) {
                    has_dup_value = true;
                    break;
                }
                seen_values.push(ctx.clone());
            }
            let restored = ContextStore::from_entries(entries.clone());
            if has_dup_value {
                let is_dup = matches!(restored, Err(ContextStoreError::DuplicateContext { .. }));
                prop_assert!(is_dup);
            } else {
                prop_assert!(restored.is_ok());
                if let Ok(mut store) = restored {
                    prop_assert_eq!(store.entries(), entries.clone());
                    let max_id = entries.iter().map(|(id, _)| id.into_inner()).max().unwrap_or(0);
                    let fresh_ctx = Context::try_new(vec![99_u8]);
                    if let Ok(fresh) = fresh_ctx {
                        let allocated = store.intern(fresh);
                        prop_assert_eq!(
                            allocated.map(ContextId::into_inner),
                            Ok(max_id + 1)
                        );
                    }
                }
            }
        }
    }
}
