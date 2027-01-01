//! Bounded NUL-free instruction payload types shared across Symbiote provider adapters.

use core::borrow::Borrow;
use core::fmt;
use core::str::FromStr;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int, use_type_invariant};

verin::verus! {
    /// Maximum UTF-8 byte length permitted in [`PromptText`] (`128 KiB`).
    pub const MAX_PROMPT_BYTES: usize = 131_072;

    /// Spec predicate asserting `bytes` contains no embedded NUL (`0x00`) byte.
    pub open spec fn spec_bytes_nul_free(bytes: Seq<u8>) -> bool {
        forall|i: int| 0 <= i < bytes.len() ==> (#[trigger] bytes[i]) != 0u8
    }

    /// Spec predicate asserting `offset` is the first embedded NUL (`0x00`) byte in `bytes`.
    pub open spec fn spec_first_nul_byte(bytes: Seq<u8>, offset: int) -> bool {
        0 <= offset < bytes.len()
            && bytes[offset] == 0u8
            && forall|j: int| 0 <= j < offset ==> (#[trigger] bytes[j]) != 0u8
    }

    /// Return the UTF-8 byte offset of the first embedded NUL (`0x00`) byte in `bytes`, or `None`.
    fn first_nul_byte(bytes: &[u8]) -> (out: Option<usize>)
        ensures
            match out {
                None => spec_bytes_nul_free(bytes@),
                Some(offset) => spec_first_nul_byte(bytes@, offset as int),
            },
    {
        let mut i: usize = 0;
        while i < bytes.len()
            invariant
                0 <= i <= bytes.len(),
                forall|j: int| 0 <= j < i ==> (#[trigger] bytes@[j]) != 0u8,
            decreases bytes.len() - i,
        {
            if bytes[i] == 0 {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    /// Validate borrowed UTF-8 bytes against `1..=MAX_PROMPT_BYTES` and NUL-byte freedom
    /// without allocating.
    fn validate_prompt_bytes(bytes: &[u8]) -> (out: Result<(), PromptTextError>)
        ensures
            match out {
                Ok(()) => {
                    1 <= bytes@.len() <= MAX_PROMPT_BYTES && spec_bytes_nul_free(bytes@)
                }
                Err(PromptTextError::Empty) => bytes@.len() == 0,
                Err(PromptTextError::TooLarge { actual, max }) => {
                    actual == bytes@.len() && max == MAX_PROMPT_BYTES && actual > MAX_PROMPT_BYTES
                }
                Err(PromptTextError::EmbeddedNul { byte_offset }) => {
                    1 <= bytes@.len() <= MAX_PROMPT_BYTES
                        && spec_first_nul_byte(bytes@, byte_offset as int)
                }
            },
    {
        let actual = bytes.len();
        if actual == 0 {
            return Err(PromptTextError::Empty);
        }
        if actual > MAX_PROMPT_BYTES {
            return Err(PromptTextError::TooLarge { actual, max: MAX_PROMPT_BYTES });
        }
        match first_nul_byte(bytes) {
            Some(byte_offset) => Err(PromptTextError::EmbeddedNul { byte_offset }),
            None => Ok(()),
        }
    }

    /// Typed error returned when constructing a [`PromptText`] fails validation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum PromptTextError {
        /// Prompt text was empty (`0` UTF-8 bytes).
        Empty,
        /// UTF-8 byte length exceeded `MAX_PROMPT_BYTES`.
        TooLarge {
            /// Observed UTF-8 byte length.
            actual: usize,
            /// Maximum permitted UTF-8 byte length.
            max: usize,
        },
        /// Payload contained an embedded NUL (`\0`) byte.
        EmbeddedNul {
            /// First UTF-8 byte offset containing a NUL (`\0`) byte.
            byte_offset: usize,
        },
    }

    /// Validated non-empty, NUL-free instruction payload sent to a CLI or HTTP
    /// provider (`1..=131_072` UTF-8 bytes).
    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct PromptText {
        inner: String,
    }

    #[cfg(verus_keep_ghost)]
    impl View for PromptText {
        type V = Seq<u8>;

        closed spec fn view(&self) -> Seq<u8> {
            vstd::utf8::encode_utf8(self.inner@)
        }
    }

    impl PromptText {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            1 <= vstd::utf8::encode_utf8(self.inner@).len() <= MAX_PROMPT_BYTES
                && spec_bytes_nul_free(vstd::utf8::encode_utf8(self.inner@))
        }

        /// Validate `raw` against `1..=MAX_PROMPT_BYTES` and NUL-byte freedom
        /// and construct a [`PromptText`].
        ///
        /// # Errors
        ///
        /// Returns [`PromptTextError::Empty`] if `raw` is empty,
        /// [`PromptTextError::TooLarge`] if `raw` exceeds [`MAX_PROMPT_BYTES`], or
        /// [`PromptTextError::EmbeddedNul`] if `raw` contains an embedded NUL (`\0`)
        /// byte, without echoing prompt text.
        pub fn try_new(raw: String) -> (out: Result<Self, PromptTextError>)
            ensures
                match out {
                    Ok(prompt) => {
                        prompt@ == vstd::utf8::encode_utf8(raw@)
                            && 1 <= prompt@.len() <= MAX_PROMPT_BYTES
                            && spec_bytes_nul_free(prompt@)
                    }
                    Err(PromptTextError::Empty) => vstd::utf8::encode_utf8(raw@).len() == 0,
                    Err(PromptTextError::TooLarge { actual, max }) => {
                        actual == vstd::utf8::encode_utf8(raw@).len()
                            && max == MAX_PROMPT_BYTES
                            && actual > MAX_PROMPT_BYTES
                    }
                    Err(PromptTextError::EmbeddedNul { byte_offset }) => {
                        1 <= vstd::utf8::encode_utf8(raw@).len() <= MAX_PROMPT_BYTES
                            && spec_first_nul_byte(
                                vstd::utf8::encode_utf8(raw@),
                                byte_offset as int,
                            )
                    }
                },
        {
            #[expect(
                clippy::redundant_as_str,
                reason = "Verus specs str::as_bytes on String via as_str"
            )]
            match validate_prompt_bytes(raw.as_str().as_bytes()) {
                Ok(()) => Ok(Self { inner: raw }),
                Err(err) => Err(err),
            }
        }

        /// Validate borrowed `raw` before allocating and construct a [`PromptText`].
        fn try_from_borrowed(raw: &str) -> (out: Result<Self, PromptTextError>)
            ensures
                match out {
                    Ok(prompt) => {
                        prompt@ == vstd::utf8::encode_utf8(raw@)
                            && 1 <= prompt@.len() <= MAX_PROMPT_BYTES
                            && spec_bytes_nul_free(prompt@)
                    }
                    Err(PromptTextError::Empty) => vstd::utf8::encode_utf8(raw@).len() == 0,
                    Err(PromptTextError::TooLarge { actual, max }) => {
                        actual == vstd::utf8::encode_utf8(raw@).len()
                            && max == MAX_PROMPT_BYTES
                            && actual > MAX_PROMPT_BYTES
                    }
                    Err(PromptTextError::EmbeddedNul { byte_offset }) => {
                        1 <= vstd::utf8::encode_utf8(raw@).len() <= MAX_PROMPT_BYTES
                            && spec_first_nul_byte(
                                vstd::utf8::encode_utf8(raw@),
                                byte_offset as int,
                            )
                    }
                },
        {
            match validate_prompt_bytes(raw.as_bytes()) {
                Ok(()) => Ok(Self { inner: raw.to_owned() }),
                Err(err) => Err(err),
            }
        }

        /// Borrow the validated NUL-free instruction payload as `&str`.
        #[inline]
        #[must_use]
        pub fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len() <= MAX_PROMPT_BYTES,
                spec_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                use_type_invariant(self);
            }
            self.inner.as_str()
        }

        /// Borrow the underlying validated [`String`].
        #[inline]
        #[must_use]
        pub const fn as_inner(&self) -> (out: &String)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len() <= MAX_PROMPT_BYTES,
                spec_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                use_type_invariant(self);
            }
            &self.inner
        }

        /// Consume this [`PromptText`] and return the underlying validated [`String`].
        #[inline]
        #[must_use]
        pub fn into_inner(self) -> (out: String)
            ensures
                vstd::utf8::encode_utf8(out@) == self@,
                1 <= vstd::utf8::encode_utf8(out@).len() <= MAX_PROMPT_BYTES,
                spec_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            proof {
                use_type_invariant(&self);
            }
            self.inner
        }
    }
}

impl Clone for PromptText {
    #[inline]
    fn clone(&self) -> Self {
        Self { inner: self.inner.clone() }
    }
}

impl fmt::Display for PromptTextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("prompt text must not be empty"),
            Self::TooLarge { actual, max } => {
                write!(f, "prompt byte length {actual} exceeds maximum {max}")
            }
            Self::EmbeddedNul { byte_offset } => {
                write!(f, "prompt text contains a NUL byte at byte offset {byte_offset}")
            }
        }
    }
}

impl std::error::Error for PromptTextError {}

impl AsRef<str> for PromptText {
    #[inline]
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Borrow<str> for PromptText {
    #[inline]
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl fmt::Display for PromptText {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PromptText {
    type Err = PromptTextError;

    #[inline]
    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::try_from_borrowed(raw)
    }
}

impl TryFrom<String> for PromptText {
    type Error = PromptTextError;

    #[inline]
    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::try_new(raw)
    }
}

impl TryFrom<&str> for PromptText {
    type Error = PromptTextError;

    #[inline]
    fn try_from(raw: &str) -> Result<Self, Self::Error> {
        Self::try_from_borrowed(raw)
    }
}

impl serde::Serialize for PromptText {
    #[inline]
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for PromptText {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = verin::serde_caps::deserialize_capped_string(
            deserializer,
            verin::serde_caps::StrCap::Bytes(MAX_PROMPT_BYTES),
        )?;
        Self::try_new(raw).map_err(serde::de::Error::custom)
    }
}

impl schemars::JsonSchema for PromptText {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("PromptText")
    }

    fn schema_id() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("symbiote_provider_contract::PromptText")
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "minLength": 1,
            "maxLength": MAX_PROMPT_BYTES,
            "pattern": "^[^\\u0000]*$"
        })
    }
}

impl verin::Value for PromptText {}
impl verin::WireInjective for PromptText {}
impl verin::NonNullWire for PromptText {}

const _: () = {
    struct AssertStandardTraits<T>(core::marker::PhantomData<T>)
    where
        T: Clone
            + Eq
            + Ord
            + core::hash::Hash
            + fmt::Debug
            + fmt::Display
            + AsRef<str>
            + Borrow<str>
            + FromStr<Err = PromptTextError>
            + TryFrom<String, Error = PromptTextError>
            + for<'a> TryFrom<&'a str, Error = PromptTextError>
            + serde::Serialize
            + for<'de> serde::Deserialize<'de>
            + schemars::JsonSchema
            + verin::Value
            + verin::WireInjective
            + verin::NonNullWire;
    if let Some(value) = Option::<&PromptText>::None {
        let _: &String = value.as_inner();
    }
    let _: Option<AssertStandardTraits<PromptText>> = None;
};

const fn is_escaped_prompt_control(ch: char) -> bool {
    let cp = ch as u32;
    (cp <= 0x1f && ch != '\n' && ch != '\t')
        || (0x7f <= cp && cp <= 0x9f)
        || cp == 0x2028
        || cp == 0x2029
}

impl PromptText {
    /// Return a double-quoted, losslessly escaped representation of `text` when it
    /// contains any control character outside ordinary text newlines and tabs
    /// (C0 `U+0000..=U+001F` excluding `\n` and `\t`, DEL `U+007F`, C1
    /// `U+0080..=U+009F`, or line/paragraph separators `U+2028` and `U+2029`).
    ///
    /// Returns `None` when `text` contains none of those characters so plain prose
    /// renders verbatim without quoting. When `Some` is returned, backslashes,
    /// quotes, `\0`, `\n`, `\r`, `\t`, and every other control or line-separator
    /// scalar are escaped unambiguously (`\\`, `\"`, `\0`, `\n`, `\r`, `\t`, or
    /// `\u{XXXX}`), ensuring raw NUL bytes and literal `\0` remain distinct and
    /// reversible with zero NUL bytes in the output.
    #[must_use]
    pub fn quote_control_text(text: &str) -> Option<String> {
        if !text.chars().any(is_escaped_prompt_control) {
            return None;
        }
        let mut out = String::new();
        out.push('"');
        for ch in text.chars() {
            match ch {
                '\\' => out.push_str(r"\\"),
                '"' => out.push_str(r#"\""#),
                '\0' => out.push_str(r"\0"),
                '\n' => out.push_str(r"\n"),
                '\r' => out.push_str(r"\r"),
                '\t' => out.push_str(r"\t"),
                c if is_escaped_prompt_control(c) => {
                    let _ = core::fmt::Write::write_fmt(
                        &mut out,
                        format_args!("\\u{{{:04x}}}", c as u32),
                    );
                }
                c => out.push(c),
            }
        }
        out.push('"');
        Some(out)
    }
}
