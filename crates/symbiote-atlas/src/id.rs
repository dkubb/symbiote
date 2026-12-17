//! Bounded identifier types for `symbiote-atlas`.

use alloc::string::String;
use core::num::NonZeroU16;

/// Normalized, bounded identifier for a `Pattern` stored in a `PatternCatalog`.
///
/// Leading and trailing ASCII whitespace is trimmed on construction. Valid
/// values hold 1 to 64 ASCII bytes containing only lowercase letters, digits,
/// `-`, `_`, and `/`.
#[verin::domain(
    normalize(trim_ascii),
    bytes(1..=64),
    each_char(ascii_lowercase | ascii_digit | '-' | '_' | '/')
)]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PatternId(String);

/// Bounded positive version number for a `Pattern` stored in a `PatternCatalog`.
///
/// Valid values lie in `1..=65535`. Backed by [`NonZeroU16`] so `0` is
/// unrepresentable in layout and `Option<PatternVersion>` carries zero size overhead.
#[verin::domain(1..=65535)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PatternVersion(NonZeroU16);

const _: () = assert!(
    core::mem::size_of::<Option<PatternVersion>>() == core::mem::size_of::<PatternVersion>()
);

/// Validated model identifier submitted to local CLI, `OpenResponses`, or routed providers.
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

verin::verus! {
    impl PatternVersion {
        /// Return the underlying positive `u16` version in `1..=65535`.
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                1 <= out && out <= 65_535,
        {
            self.as_inner().get()
        }

        /// Validate `raw` (`1..=65535`) and construct a [`PatternVersion`].
        #[inline]
        #[must_use]
        pub fn try_from_u16(raw: u16) -> (out: Option<Self>)
            ensures
                (raw >= 1) <==> out is Some,
                out matches Some(ver) ==> ver@ == raw,
        {
            let nz = NonZeroU16::new(raw)?;
            Self::try_new(nz).ok()
        }
    }

    impl PatternId {
        /// Return the first ASCII byte of this validated [`PatternId`].
        ///
        /// Verus proves panic-free indexing and alphabet membership with zero
        /// preconditions.
        #[inline]
        #[must_use]
        pub fn first_byte(&self) -> (out: u8)
            ensures
                out == self@[0],
                1 <= self@.len() && self@.len() <= 64,
                self@ == vstd::utf8::encode_utf8(self.spec_chars()),
                forall|i: vstd::prelude::int| 0 <= i < self@.len() ==> (
                    (b'a' <= #[trigger] self@[i] && self@[i] <= b'z')
                        || (b'0' <= self@[i] && self@[i] <= b'9')
                        || self@[i] == b'-'
                        || self@[i] == b'_'
                        || self@[i] == b'/'
                ),
                (b'a' <= out && out <= b'z')
                    || (b'0' <= out && out <= b'9')
                    || out == b'-'
                    || out == b'_'
                    || out == b'/',
        {
            self.as_str().as_bytes()[0]
        }
    }

    impl PatternVersion {
        /// Return the next sequential [`PatternVersion`], or `None` at `65535`.
        ///
        /// Verus proves overflow-free incrementing with zero preconditions.
        #[inline]
        #[must_use]
        pub fn next_version(self) -> (out: Option<Self>)
            ensures
                match out {
                    Some(next) => next@ == self@ + 1 && self@ < 65535,
                    None => self@ == 65535,
                },
        {
            let raw = self.as_u16();
            if raw == u16::MAX {
                None
            } else {
                Self::try_from_u16(raw + 1)
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/id.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/id.rs"]
mod proptests;
