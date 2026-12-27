//! Bounded identifier and classification types for `symbiote-petri`.

use core::num::{NonZeroU8, NonZeroU16};

/// Bounded identifier for a `Place` inside a `PetriNet`.
///
/// Valid values lie in `1..=4096`. Backed by [`NonZeroU16`] so `0` is
/// unrepresentable in layout and `Option<PlaceId>` carries zero size overhead.
#[verin::domain(1..=4096)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PlaceId(NonZeroU16);

const _: () = assert!(core::mem::size_of::<Option<PlaceId>>() == core::mem::size_of::<PlaceId>());

/// Bounded identifier for a `Transition` inside a `PetriNet`.
///
/// Valid values lie in `1..=4096`. Backed by [`NonZeroU16`] so `0` is
/// unrepresentable in layout and `Option<TransitionId>` carries zero size overhead.
#[verin::domain(1..=4096)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TransitionId(NonZeroU16);

const _: () =
    assert!(core::mem::size_of::<Option<TransitionId>>() == core::mem::size_of::<TransitionId>());

/// Bounded identifier for a finite input-arc guard tag.
///
/// Valid values lie in `1..=1024`. Backed by [`NonZeroU16`] so `0` is
/// unrepresentable in layout and `Option<GuardTag>` carries zero size overhead.
#[verin::domain(1..=1024)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GuardTag(NonZeroU16);

const _: () = assert!(core::mem::size_of::<Option<GuardTag>>() == core::mem::size_of::<GuardTag>());

/// Bounded positive transitive output fan-out (`1..=64`) represented by one
/// write to a `WorkflowNet`'s `exit` place during nested splicing.
///
/// Backed by [`NonZeroU8`] so `0` is unrepresentable in layout and
/// `Option<ExitOutputFanout>` carries zero size overhead.
#[verin::domain(1..=64)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExitOutputFanout(NonZeroU8);

const _: () =
    assert!(core::mem::size_of::<Option<ExitOutputFanout>>() == core::mem::size_of::<u8>());

impl ExitOutputFanout {
    /// Unit exit output fan-out (`1`).
    pub const ONE: Self = Self::const_new::<1>();

    /// Maximum bounded exit output fan-out (`64`).
    pub const MAX: Self = Self::const_new::<64>();

    /// Validate `raw` (`1..=64`) and construct an [`ExitOutputFanout`].
    #[inline]
    #[must_use]
    pub fn try_from_usize(raw: usize) -> Option<Self> {
        u8::try_from(raw).ok().and_then(NonZeroU8::new).and_then(|nz| Self::try_new(nz).ok())
    }
}

impl Default for ExitOutputFanout {
    #[inline]
    fn default() -> Self {
        Self::ONE
    }
}

verin::verus! {
    impl PlaceId {
        /// Return the underlying positive `PlaceId` value (`1..=4096`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 4096,
        {
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=4096`) and construct a [`PlaceId`].
        #[inline]
        #[must_use]
        pub const fn try_from_u16(raw: u16) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 4096) <==> out is Some,
                out matches Some(id) ==> id@ == raw,
        {
            match NonZeroU16::new(raw) {
                Some(nz) => match Self::try_new(nz) {
                    Ok(id) => Some(id),
                    Err(_) => None,
                },
                None => None,
            }
        }
    }

    impl TransitionId {
        /// Return the underlying positive `TransitionId` value (`1..=4096`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 4096,
        {
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=4096`) and construct a [`TransitionId`].
        #[inline]
        #[must_use]
        pub const fn try_from_u16(raw: u16) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 4096) <==> out is Some,
                out matches Some(id) ==> id@ == raw,
        {
            match NonZeroU16::new(raw) {
                Some(nz) => match Self::try_new(nz) {
                    Ok(id) => Some(id),
                    Err(_) => None,
                },
                None => None,
            }
        }
    }

    impl GuardTag {
        /// Return the underlying positive `GuardTag` value (`1..=1024`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 1024,
        {
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=1024`) and construct a [`GuardTag`].
        #[inline]
        #[must_use]
        pub const fn try_from_u16(raw: u16) -> (out: Option<Self>)
            ensures
                (1 <= raw && raw <= 1024) <==> out is Some,
                out matches Some(id) ==> id@ == raw,
        {
            match NonZeroU16::new(raw) {
                Some(nz) => match Self::try_new(nz) {
                    Ok(id) => Some(id),
                    Err(_) => None,
                },
                None => None,
            }
        }
    }

    impl ExitOutputFanout {
        /// Return the underlying positive exit output fan-out (`1..=64`).
        #[inline]
        #[must_use]
        pub const fn as_u8(self) -> (out: u8)
            ensures
                out == self@,
                1 <= out && out <= 64,
        {
            self.as_inner().get()
        }

        /// Return the underlying positive exit output fan-out as `usize` (`1..=64`).
        #[inline]
        #[must_use]
        pub const fn as_usize(self) -> (out: usize)
            ensures
                out as u8 == self@,
                1 <= out && out <= 64,
        {
            self.as_u8() as usize
        }

        /// Clamp `raw` into the valid positive exit output fan-out range `1..=64` (`ONE..=MAX`).
        #[inline]
        #[must_use]
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Verus proves raw <= 255 before narrowing usize to u8"
        )]
        pub const fn saturating_from_usize(raw: usize) -> (out: Self)
            ensures
                raw == 0 ==> out@ == 1,
                1 <= raw && raw <= 64 ==> out@ == raw,
                raw > 64 ==> out@ == 64,
        {
            if raw > 255 {
                return Self::const_new::<64>();
            }
            match NonZeroU8::new(raw as u8) {
                None => Self::const_new::<1>(),
                Some(nz) => match Self::try_new(nz) {
                    Ok(val) => val,
                    Err(_) => Self::const_new::<64>(),
                },
            }
        }
    }
}

/// Closed classification of an input arc on a `Transition`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PortKind {
    /// Supplies input data and guard matching.
    #[verin(wire = "dependency")]
    Dependency,
    /// Supplies synchronization and guard matching only.
    #[verin(wire = "control")]
    Control,
}

/// Validated pair of distinct `entry` and `exit` `Place` identifiers for a `WorkflowNet`.
#[verin::model]
#[verin::check(
    SameEntryAndExit,
    "entry and exit places must differ",
    exec = Self::check_distinct,
    spec = Self::spec_distinct
)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WorkflowEndpoints {
    /// Unique unwritten entry `Place`.
    entry: PlaceId,
    /// Unique unread exit `Place`.
    exit: PlaceId,
}

verin::verus! {
    impl WorkflowEndpoints {
        /// Specification predicate enforcing `entry@ != exit@`.
        pub open spec fn spec_distinct(entry: PlaceId, exit: PlaceId) -> bool {
            entry@ != exit@
        }

        /// Executable predicate matching [`Self::spec_distinct`].
        #[inline]
        #[expect(
            clippy::trivially_copy_pass_by_ref,
            reason = "verin::check passes model fields by shared reference"
        )]
        fn check_distinct(entry: &PlaceId, exit: &PlaceId) -> (out: bool)
            ensures
                out == Self::spec_distinct(*entry, *exit),
        {
            entry.as_u16() != exit.as_u16()
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/id.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/id.rs"]
mod proptests;
