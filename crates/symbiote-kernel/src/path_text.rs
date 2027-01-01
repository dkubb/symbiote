//! Bounded, safe single-line UTF-8 path text.

use core::cmp::Ordering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;
use core::str::FromStr;

#[cfg(verus_keep_ghost)]
use verin::__private::__verus_internal::{spec_trim_ascii_chars, verus_trim_ascii_string};
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int, use_type_invariant};
#[cfg(verus_keep_ghost)]
use vstd::std_specs::char::is_ascii_whitespace;

use crate::safe_line::first_disallowed_unicode_line_char;
#[cfg(verus_keep_ghost)]
use crate::safe_line::{spec_chars_safe_unicode_line, spec_first_disallowed_unicode_line_char};

// The marker carries no value. Verus supports PhantomData but cannot model function pointers.
#[cfg(verus_keep_ghost)]
type RoleMarker<Role> = PhantomData<Role>;
#[cfg(not(verus_keep_ghost))]
type RoleMarker<Role> = PhantomData<fn() -> Role>;

verin::verus! {
    /// Error returned when path text violates its byte length or character rule.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum PathTextError {
        /// The trimmed UTF-8 byte length fell outside `1..=max`.
        ByteLen {
            /// Actual UTF-8 byte length.
            actual: usize,
            /// Maximum permitted UTF-8 byte length.
            max: usize,
        },
        /// The first disallowed character in the trimmed text.
        UnsafeCharacter {
            /// UTF-8 byte offset in the trimmed text.
            byte_offset: usize,
            /// The disallowed character.
            ch: char,
        },
    }

    /// Path text of 1 through `MAX_BYTES` safe single-line UTF-8 bytes.
    ///
    /// `Role` distinguishes path types without storing a value of that type.
    /// Validation also rejects U+FFFD, which replaces invalid bytes during lossy decoding.
    pub struct PathText<Role, const MAX_BYTES: usize> {
        raw: String,
        role: RoleMarker<Role>,
    }

    #[cfg(verus_keep_ghost)]
    impl<Role, const MAX_BYTES: usize> View for PathText<Role, MAX_BYTES> {
        type V = Seq<char>;

        closed spec fn view(&self) -> Seq<char> {
            self.raw@
        }
    }

    impl<Role, const MAX_BYTES: usize> PathText<Role, MAX_BYTES> {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            1 <= vstd::utf8::encode_utf8(self.raw@).len() <= MAX_BYTES
                && spec_chars_safe_unicode_line(self.raw@)
                && !self.raw@.contains('\u{fffd}')
                && !is_ascii_whitespace(self.raw@[0])
                && !is_ascii_whitespace(self.raw@[self.raw@.len() - 1])
        }

        /// Check already-trimmed path text.
        ///
        /// # Errors
        ///
        /// Returns [`PathTextError::ByteLen`] for an empty or oversized string and
        /// [`PathTextError::UnsafeCharacter`] for a disallowed character.
        pub(crate) fn try_from_trimmed(raw: String) -> (out: Result<Self, PathTextError>)
            requires
                raw@.len() > 0 ==> !is_ascii_whitespace(raw@[0])
                    && !is_ascii_whitespace(raw@[raw@.len() - 1]),
            ensures
                match out {
                    Ok(path) => {
                        path@ == raw@
                            && 1 <= vstd::utf8::encode_utf8(raw@).len() <= MAX_BYTES
                            && spec_chars_safe_unicode_line(raw@)
                            && !raw@.contains('\u{fffd}')
                    }
                    Err(PathTextError::ByteLen { actual, max }) => {
                        actual == vstd::utf8::encode_utf8(raw@).len()
                            && max == MAX_BYTES
                            && (actual == 0 || actual > MAX_BYTES)
                    }
                    Err(PathTextError::UnsafeCharacter { byte_offset, ch }) => {
                        1 <= vstd::utf8::encode_utf8(raw@).len() <= MAX_BYTES
                            && (!spec_chars_safe_unicode_line(raw@) || raw@.contains('\u{fffd}'))
                            && spec_first_disallowed_unicode_line_char(raw@, '\u{fffd}', byte_offset, ch)
                    }
                },
        {
            let text = raw.as_str();
            let bytes = text.as_bytes();
            let len = bytes.len();
            if len == 0 || len > MAX_BYTES {
                return Err(PathTextError::ByteLen { actual: len, max: MAX_BYTES });
            }
            if let Some((byte_offset, ch)) = first_disallowed_unicode_line_char(text, '\u{fffd}') {
                return Err(PathTextError::UnsafeCharacter { byte_offset, ch });
            }
            Ok(Self { raw, role: PhantomData })
        }

        /// Trim ASCII whitespace at both ends and check the remaining path text.
        ///
        /// # Errors
        ///
        /// Returns [`PathTextError`] if the trimmed text is empty, exceeds `MAX_BYTES`
        /// UTF-8 bytes, or contains a disallowed character.
        pub fn try_new(raw: String) -> (out: Result<Self, PathTextError>)
            ensures
                match out {
                    Ok(path) => {
                        path@ =~= spec_trim_ascii_chars(raw@)
                            && 1 <= vstd::utf8::encode_utf8(path@).len() <= MAX_BYTES
                            && spec_chars_safe_unicode_line(path@)
                            && !path@.contains('\u{fffd}')
                            && !is_ascii_whitespace(path@[0])
                            && !is_ascii_whitespace(path@[path@.len() - 1])
                    }
                    Err(PathTextError::ByteLen { actual, max }) => {
                        actual == vstd::utf8::encode_utf8(spec_trim_ascii_chars(raw@)).len()
                            && max == MAX_BYTES
                            && (actual == 0 || actual > MAX_BYTES)
                    }
                    Err(PathTextError::UnsafeCharacter { byte_offset, ch }) => {
                        1 <= vstd::utf8::encode_utf8(spec_trim_ascii_chars(raw@)).len() <= MAX_BYTES
                            && spec_first_disallowed_unicode_line_char(
                                spec_trim_ascii_chars(raw@), '\u{fffd}', byte_offset, ch,
                            )
                    }
                },
        {
            // Verus knows the trim function that verin proves its own domains with.
            #[cfg(verus_keep_ghost)]
            let trimmed = verus_trim_ascii_string(raw);
            #[cfg(not(verus_keep_ghost))]
            let trimmed = <verin::TrimAscii as verin::Normalize<String>>::normalize(raw);
            Self::try_from_trimmed(trimmed)
        }

        /// Borrow the validated path text.
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                out@ == self@,
                1 <= vstd::utf8::encode_utf8(out@).len() <= MAX_BYTES,
                spec_chars_safe_unicode_line(out@),
                !out@.contains('\u{fffd}'),
                !is_ascii_whitespace(out@[0]),
                !is_ascii_whitespace(out@[out@.len() - 1]),
        {
            proof { use_type_invariant(self); }
            self.raw.as_str()
        }
    }

    impl<Role, const MAX_BYTES: usize> Clone for PathText<Role, MAX_BYTES> {
        fn clone(&self) -> (out: Self)
            ensures
                out@ == self@,
        {
            proof { use_type_invariant(self); }
            Self { raw: self.raw.as_str().to_owned(), role: PhantomData }
        }
    }
}

impl fmt::Display for PathTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ByteLen { actual, max } => write!(f, "byte length {actual} is outside 1..={max}"),
            Self::UnsafeCharacter { byte_offset, ch } => {
                let explanation = if *ch == '\u{fffd}' {
                    " The replacement character stands for bytes that are not valid UTF-8."
                } else {
                    ""
                };
                write!(
                    f,
                    "Disallowed character {ch:?} at byte offset {byte_offset}. Use printable characters only.{explanation}"
                )
            }
        }
    }
}

impl std::error::Error for PathTextError {}

impl<Role, const MAX_BYTES: usize> FromStr for PathText<Role, MAX_BYTES> {
    type Err = PathTextError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::try_new(raw.to_owned())
    }
}

impl<Role, const MAX_BYTES: usize> fmt::Display for PathText<Role, MAX_BYTES> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl<Role, const MAX_BYTES: usize> fmt::Debug for PathText<Role, MAX_BYTES> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PathText").field(&self.as_str()).finish()
    }
}

impl<Role, const MAX_BYTES: usize> PartialEq for PathText<Role, MAX_BYTES> {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl<Role, const MAX_BYTES: usize> Eq for PathText<Role, MAX_BYTES> {}

impl<Role, const MAX_BYTES: usize> PartialOrd for PathText<Role, MAX_BYTES> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<Role, const MAX_BYTES: usize> Ord for PathText<Role, MAX_BYTES> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl<Role, const MAX_BYTES: usize> Hash for PathText<Role, MAX_BYTES> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_str().hash(state);
    }
}

#[cfg(feature = "serde")]
impl<Role, const MAX_BYTES: usize> serde::Serialize for PathText<Role, MAX_BYTES> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[cfg(feature = "serde")]
impl<'de, Role, const MAX_BYTES: usize> serde::Deserialize<'de> for PathText<Role, MAX_BYTES> {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = verin::serde_caps::deserialize_capped_string(
            deserializer,
            verin::serde_caps::StrCap::Bytes(MAX_BYTES).with_normalization_slack(),
        )?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(feature = "schemars")]
const PATH_TEXT_JSON_SCHEMA_PATTERN: &str = concat!(
    "^[\\u0009\\u000a\\u000c\\u000d ]*",
    "[^\\u0000-\\u0020\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd]",
    "(?:[^\\u0000-\\u001f\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd]*",
    "[^\\u0000-\\u0020\\u007f-\\u009f\\u061c\\u200e\\u200f\\u2028-\\u202e\\u2066-\\u2069\\ufffd])?",
    "[\\u0009\\u000a\\u000c\\u000d ]*$",
);

#[cfg(feature = "schemars")]
impl<Role, const MAX_BYTES: usize> schemars::JsonSchema for PathText<Role, MAX_BYTES> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        "PathText".into()
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        format!("symbiote_kernel::PathText<{MAX_BYTES}>").into()
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": MAX_BYTES,
            "pattern": PATH_TEXT_JSON_SCHEMA_PATTERN
        })
    }
}
