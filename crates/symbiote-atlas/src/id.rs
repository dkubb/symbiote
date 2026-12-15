//! Bounded identifier types for `symbiote-atlas`.

use alloc::string::String;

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
/// Valid values lie in `1..=65535`.
#[verin::domain(1..=65535)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PatternVersion(u16);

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
            let raw = self.into_inner();
            if raw == u16::MAX {
                None
            } else {
                Self::try_new(raw + 1).ok()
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
