//! Verus-verified validation for safe single-line Unicode text.

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, SpecBitAnd, SpecBitOr, SpecShl, int};
#[cfg(verus_keep_ghost)]
use vstd::seq;
#[cfg(verus_keep_ghost)]
use vstd::std_specs::iter::IteratorSpec;

verin::verus! {
    /// Specification predicate: `true` when `cp` is a Unicode control character
    /// (`Cc`: C0 `U+0000..=U+001F`, DEL `U+007F`, or C1 `U+0080..=U+009F`,
    /// which includes `U+0085` NEXT LINE).
    pub open spec fn spec_is_unicode_control(cp: u32) -> bool {
        cp <= 0x001F || (0x007F <= cp && cp <= 0x009F)
    }

    /// Specification predicate: `true` when `cp` is a Unicode line or paragraph
    /// separator (`U+0085` NEXT LINE, `U+2028` LINE SEPARATOR, or `U+2029`
    /// PARAGRAPH SEPARATOR).
    pub open spec fn spec_is_unicode_line_separator(cp: u32) -> bool {
        cp == 0x0085 || cp == 0x2028 || cp == 0x2029
    }

    /// Specification predicate: `true` when `cp` is a Unicode `Bidi_Control`
    /// formatting character (`U+061C` ALM, `U+200E` LRM, `U+200F` RLM,
    /// `U+202A..=U+202E` LRE/RLE/PDF/LRO/RLO, or `U+2066..=U+2069`
    /// LRI/RLI/FSI/PDI).
    pub open spec fn spec_is_unicode_bidi_control(cp: u32) -> bool {
        cp == 0x061C
            || cp == 0x200E
            || cp == 0x200F
            || (0x202A <= cp && cp <= 0x202E)
            || (0x2066 <= cp && cp <= 0x2069)
    }

    /// Specification predicate: `true` when `cp` is a valid Unicode scalar value
    /// permitted in safe single-line text (neither a Unicode control
    /// character, line or paragraph separator, nor `Bidi_Control` character).
    pub open spec fn spec_is_safe_unicode_scalar(cp: u32) -> bool {
        vstd::utf8::is_scalar(cp)
            && !spec_is_unicode_control(cp)
            && !spec_is_unicode_line_separator(cp)
            && !spec_is_unicode_bidi_control(cp)
    }

    /// Specification predicate: `true` when every `char` in `chars` satisfies
    /// [`spec_is_safe_unicode_scalar`].
    pub open spec fn spec_chars_safe_unicode_line(chars: Seq<char>) -> bool {
        forall|i: int|
            0 <= i < chars.len() ==> spec_is_safe_unicode_scalar((#[trigger] chars[i]) as u32)
    }

    /// Specification predicate: `true` when `bytes` is valid UTF-8 whose decoded
    /// scalar sequence satisfies [`spec_chars_safe_unicode_line`].
    pub open spec fn spec_bytes_safe_unicode_line(bytes: Seq<u8>) -> bool {
        vstd::utf8::valid_utf8(bytes)
            && spec_chars_safe_unicode_line(vstd::utf8::decode_utf8(bytes))
    }

    proof fn lemma_utf8_width1_scalar(bytes: Seq<u8>)
        requires
            bytes.len() > 0,
            bytes[0] <= 0x7F,
        ensures
            vstd::utf8::valid_first_scalar(bytes),
            vstd::utf8::length_of_first_scalar(bytes) == 1,
            vstd::utf8::decode_first_scalar(bytes) == bytes[0] as u32,
    {
        let b0 = bytes[0];
        assert(((b0 & 0x7Fu8) as u32) == b0 as u32) by (bit_vector)
            requires
                b0 <= 0x7Fu8;
    }

    proof fn lemma_utf8_width2_scalar(b0: u8, b1: u8)
        requires
            0xC0 <= b0 && b0 <= 0xDF,
            0x80 <= b1 && b1 <= 0xBF,
        ensures
            vstd::utf8::codepoint_width_2(b0, b1) <= 0x07FF,
            (0x80 <= vstd::utf8::codepoint_width_2(b0, b1)) <==> (0xC2 <= b0),
            (0x80 <= vstd::utf8::codepoint_width_2(b0, b1)
                && vstd::utf8::codepoint_width_2(b0, b1) <= 0x009F)
                <==> (b0 == 0xC2 && b1 <= 0x9F),
            (vstd::utf8::codepoint_width_2(b0, b1) == 0x061C) <==> (b0 == 0xD8 && b1 == 0x9C),
    {
        assert(
            ((((b0 & 0x1Fu8) as u32) << 6) | ((b1 & 0x3Fu8) as u32)) <= 0x07FFu32
                && ((0x80u32 <= ((((b0 & 0x1Fu8) as u32) << 6) | ((b1 & 0x3Fu8) as u32)))
                    <==> (0xC2u8 <= b0))
                && ((0x80u32 <= ((((b0 & 0x1Fu8) as u32) << 6) | ((b1 & 0x3Fu8) as u32))
                    && ((((b0 & 0x1Fu8) as u32) << 6) | ((b1 & 0x3Fu8) as u32)) <= 0x009Fu32)
                    <==> (b0 == 0xC2u8 && b1 <= 0x9Fu8))
                && ((((((b0 & 0x1Fu8) as u32) << 6) | ((b1 & 0x3Fu8) as u32)) == 0x061Cu32)
                    <==> (b0 == 0xD8u8 && b1 == 0x9Cu8))
        ) by (bit_vector)
            requires
                0xC0u8 <= b0 && b0 <= 0xDFu8,
                0x80u8 <= b1 && b1 <= 0xBFu8;
    }

    proof fn lemma_utf8_width3_scalar(b0: u8, b1: u8, b2: u8)
        requires
            0xE0 <= b0 && b0 <= 0xEF,
            0x80 <= b1 && b1 <= 0xBF,
            0x80 <= b2 && b2 <= 0xBF,
        ensures
            vstd::utf8::codepoint_width_3(b0, b1, b2) <= 0xFFFF,
            (0x0800 <= vstd::utf8::codepoint_width_3(b0, b1, b2)) <==> !(b0 == 0xE0 && b1 < 0xA0),
            (0xD800 <= vstd::utf8::codepoint_width_3(b0, b1, b2)
                && vstd::utf8::codepoint_width_3(b0, b1, b2) <= 0xDFFF)
                <==> (b0 == 0xED && b1 >= 0xA0),
            (vstd::utf8::codepoint_width_3(b0, b1, b2) == 0x200E)
                <==> (b0 == 0xE2 && b1 == 0x80 && b2 == 0x8E),
            (vstd::utf8::codepoint_width_3(b0, b1, b2) == 0x200F)
                <==> (b0 == 0xE2 && b1 == 0x80 && b2 == 0x8F),
            (0x2028 <= vstd::utf8::codepoint_width_3(b0, b1, b2)
                && vstd::utf8::codepoint_width_3(b0, b1, b2) <= 0x202E)
                <==> (b0 == 0xE2 && b1 == 0x80 && 0xA8 <= b2 && b2 <= 0xAE),
            (0x2066 <= vstd::utf8::codepoint_width_3(b0, b1, b2)
                && vstd::utf8::codepoint_width_3(b0, b1, b2) <= 0x2069)
                <==> (b0 == 0xE2 && b1 == 0x81 && 0xA6 <= b2 && b2 <= 0xA9),
    {
        assert(
            (((((b0 & 0x0Fu8) as u32) << 12)
                | (((b1 & 0x3Fu8) as u32) << 6)
                | ((b2 & 0x3Fu8) as u32)) <= 0xFFFFu32)
                && ((0x0800u32
                    <= ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32)))
                    <==> !(b0 == 0xE0u8 && b1 < 0xA0u8))
                && ((0xD800u32
                    <= ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32))
                    && ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32)) <= 0xDFFFu32)
                    <==> (b0 == 0xEDu8 && b1 >= 0xA0u8))
                && ((((((b0 & 0x0Fu8) as u32) << 12)
                    | (((b1 & 0x3Fu8) as u32) << 6)
                    | ((b2 & 0x3Fu8) as u32)) == 0x200Eu32)
                    <==> (b0 == 0xE2u8 && b1 == 0x80u8 && b2 == 0x8Eu8))
                && ((((((b0 & 0x0Fu8) as u32) << 12)
                    | (((b1 & 0x3Fu8) as u32) << 6)
                    | ((b2 & 0x3Fu8) as u32)) == 0x200Fu32)
                    <==> (b0 == 0xE2u8 && b1 == 0x80u8 && b2 == 0x8Fu8))
                && ((0x2028u32
                    <= ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32))
                    && ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32)) <= 0x202Eu32)
                    <==> (b0 == 0xE2u8 && b1 == 0x80u8 && 0xA8u8 <= b2 && b2 <= 0xAEu8))
                && ((0x2066u32
                    <= ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32))
                    && ((((b0 & 0x0Fu8) as u32) << 12)
                        | (((b1 & 0x3Fu8) as u32) << 6)
                        | ((b2 & 0x3Fu8) as u32)) <= 0x2069u32)
                    <==> (b0 == 0xE2u8 && b1 == 0x81u8 && 0xA6u8 <= b2 && b2 <= 0xA9u8))
        ) by (bit_vector)
            requires
                0xE0u8 <= b0 && b0 <= 0xEFu8,
                0x80u8 <= b1 && b1 <= 0xBFu8,
                0x80u8 <= b2 && b2 <= 0xBFu8;
    }

    proof fn lemma_utf8_width4_scalar(b0: u8, b1: u8, b2: u8, b3: u8)
        requires
            0xF0 <= b0 && b0 <= 0xF7,
            0x80 <= b1 && b1 <= 0xBF,
            0x80 <= b2 && b2 <= 0xBF,
            0x80 <= b3 && b3 <= 0xBF,
        ensures
            (0x1_0000 <= vstd::utf8::codepoint_width_4(b0, b1, b2, b3)
                && vstd::utf8::codepoint_width_4(b0, b1, b2, b3) <= 0x10_FFFF)
                <==> (b0 <= 0xF4 && !(b0 == 0xF0 && b1 < 0x90) && !(b0 == 0xF4 && b1 >= 0x90)),
    {
        assert(
            (0x1_0000u32
                <= ((((b0 & 0x07u8) as u32) << 18)
                    | (((b1 & 0x3Fu8) as u32) << 12)
                    | (((b2 & 0x3Fu8) as u32) << 6)
                    | ((b3 & 0x3Fu8) as u32))
                && ((((b0 & 0x07u8) as u32) << 18)
                    | (((b1 & 0x3Fu8) as u32) << 12)
                    | (((b2 & 0x3Fu8) as u32) << 6)
                    | ((b3 & 0x3Fu8) as u32)) <= 0x10_FFFFu32)
                <==> (b0 <= 0xF4u8
                    && !(b0 == 0xF0u8 && b1 < 0x90u8)
                    && !(b0 == 0xF4u8 && b1 >= 0x90u8))
        ) by (bit_vector)
            requires
                0xF0u8 <= b0 && b0 <= 0xF7u8,
                0x80u8 <= b1 && b1 <= 0xBFu8,
                0x80u8 <= b2 && b2 <= 0xBFu8,
                0x80u8 <= b3 && b3 <= 0xBFu8;
    }

    proof fn lemma_safe_unicode_line_step(bytes: Seq<u8>)
        ensures
            bytes.len() > 0 ==> (
                spec_bytes_safe_unicode_line(bytes) <==> (
                    vstd::utf8::valid_first_scalar(bytes)
                    && spec_is_safe_unicode_scalar(vstd::utf8::decode_first_scalar(bytes))
                    && spec_bytes_safe_unicode_line(vstd::utf8::pop_first_scalar(bytes))
                )
            ),
    {
        if bytes.len() > 0 && vstd::utf8::valid_first_scalar(bytes) {
            let b0 = bytes[0];
            if b0 <= 0x7F {
                lemma_utf8_width1_scalar(bytes);
            } else if 0xC0 <= b0 && b0 <= 0xDF {
                lemma_utf8_width2_scalar(b0, bytes[1]);
            } else if 0xE0 <= b0 && b0 <= 0xEF {
                lemma_utf8_width3_scalar(b0, bytes[1], bytes[2]);
            } else {
                lemma_utf8_width4_scalar(b0, bytes[1], bytes[2], bytes[3]);
            }
            let cp = vstd::utf8::decode_first_scalar(bytes);
            assert(vstd::utf8::is_scalar(cp));
            let rest = vstd::utf8::pop_first_scalar(bytes);
            assert(vstd::utf8::valid_utf8(bytes) <==> vstd::utf8::valid_utf8(rest));
            if vstd::utf8::valid_utf8(bytes) {
                let first_char = cp as char;
                assert(first_char as u32 == cp);
                let decoded = vstd::utf8::decode_utf8(bytes);
                let rest_decoded = vstd::utf8::decode_utf8(rest);
                assert(decoded =~= vstd::prelude::seq![first_char] + rest_decoded);
                if spec_chars_safe_unicode_line(decoded) {
                    assert(decoded[0] == first_char);
                    assert(spec_is_safe_unicode_scalar(cp));
                    assert forall|i: int| 0 <= i < rest_decoded.len() implies
                        spec_is_safe_unicode_scalar((#[trigger] rest_decoded[i]) as u32) by {
                        assert(decoded[i + 1] == rest_decoded[i]);
                    };
                }
                if spec_is_safe_unicode_scalar(cp) && spec_chars_safe_unicode_line(rest_decoded) {
                    assert forall|i: int| 0 <= i < decoded.len() implies
                        spec_is_safe_unicode_scalar((#[trigger] decoded[i]) as u32) by {
                        if i == 0 {
                            assert(decoded[0] == first_char);
                        } else {
                            assert(decoded[i] == rest_decoded[i - 1]);
                        }
                    };
                }
            }
        }
    }

    /// Executable helper checking whether `b` is a UTF-8 continuation byte (`0x80..=0xBF`).
    #[inline]
    const fn is_utf8_continuation(b: u8) -> (out: bool)
        ensures
            out == vstd::utf8::is_continuation_byte(b),
    {
        matches!(b, 0x80..=0xBF)
    }

    proof fn lemma_rejected_unicode_lead(bytes: Seq<u8>)
        requires
            bytes.len() > 0,
            !(0x20 <= bytes[0] <= 0x7E),
            !(0xC2 <= bytes[0] <= 0xF4),
        ensures
            !vstd::utf8::valid_first_scalar(bytes)
                || !spec_is_safe_unicode_scalar(vstd::utf8::decode_first_scalar(bytes)),
    {
        let b0 = bytes[0];
        if b0 <= 0x7F {
            lemma_utf8_width1_scalar(bytes);
        } else if 0xC0 <= b0 && b0 <= 0xC1 {
            if bytes.len() >= 2 && vstd::utf8::is_continuation_byte(bytes[1]) {
                lemma_utf8_width2_scalar(b0, bytes[1]);
            }
        } else if 0xF5 <= b0 && b0 <= 0xF7 {
            if bytes.len() >= 4
                && vstd::utf8::is_continuation_byte(bytes[1])
                && vstd::utf8::is_continuation_byte(bytes[2])
                && vstd::utf8::is_continuation_byte(bytes[3])
            {
                lemma_utf8_width4_scalar(b0, bytes[1], bytes[2], bytes[3]);
            }
        }
    }

    /// Decode and validate the leading UTF-8 scalar at `bytes[i..]`, returning
    /// its UTF-8 byte width (`1..=4`) when it is a valid, safe single-line
    /// Unicode scalar, or `0` when invalid or disallowed.
    fn safe_unicode_scalar_width(bytes: &[u8], i: usize) -> (width: usize)
        requires
            i < bytes@.len(),
        ensures
            width <= bytes@.len() - i,
            (width > 0) <==> ({
                let remaining = bytes@.subrange(i as int, bytes@.len() as int);
                vstd::utf8::valid_first_scalar(remaining)
                    && spec_is_safe_unicode_scalar(vstd::utf8::decode_first_scalar(remaining))
            }),
            width > 0 ==> width == vstd::utf8::length_of_first_scalar(
                bytes@.subrange(i as int, bytes@.len() as int)
            ),
    {
        let len = bytes.len();
        let ghost rem = bytes@.subrange(i as int, len as int);
        proof {
            assert(rem.len() == (len - i) as int);
            assert(rem[0] == bytes@[i as int]);
        }
        let b0 = bytes[i];
        match b0 {
            0x20..=0x7E => {
                proof { lemma_utf8_width1_scalar(rem); }
                1
            }
            0xC2..=0xDF => {
                if len - i < 2 {
                    return 0;
                }
                let b1 = bytes[i + 1];
                if !is_utf8_continuation(b1) {
                    return 0;
                }
                proof {
                    assert(rem[1] == b1);
                    lemma_utf8_width2_scalar(b0, b1);
                }
                if matches!((b0, b1), (0xC2, 0x80..=0x9F) | (0xD8, 0x9C)) {
                    return 0;
                }
                proof {
                    assert(vstd::utf8::valid_first_scalar(rem));
                    assert(vstd::utf8::length_of_first_scalar(rem) == 2);
                    assert(spec_is_safe_unicode_scalar(vstd::utf8::decode_first_scalar(rem)));
                }
                2
            }
            0xE0..=0xEF => {
                if len - i < 3 {
                    return 0;
                }
                let b1 = bytes[i + 1];
                let b2 = bytes[i + 2];
                if !is_utf8_continuation(b1) || !is_utf8_continuation(b2) {
                    return 0;
                }
                proof {
                    assert(rem[1] == b1);
                    assert(rem[2] == b2);
                    lemma_utf8_width3_scalar(b0, b1, b2);
                }
                if matches!(
                    (b0, b1, b2),
                    (0xE0, 0x80..=0x9F, _)
                        | (0xED, 0xA0..=0xBF, _)
                        | (0xE2, 0x80, 0x8E | 0x8F | 0xA8..=0xAE)
                        | (0xE2, 0x81, 0xA6..=0xA9)
                ) {
                    return 0;
                }
                proof {
                    assert(vstd::utf8::valid_first_scalar(rem));
                    assert(vstd::utf8::length_of_first_scalar(rem) == 3);
                    assert(spec_is_safe_unicode_scalar(vstd::utf8::decode_first_scalar(rem)));
                }
                3
            }
            0xF0..=0xF4 => {
                if len - i < 4 {
                    return 0;
                }
                let b1 = bytes[i + 1];
                let b2 = bytes[i + 2];
                let b3 = bytes[i + 3];
                if !is_utf8_continuation(b1)
                    || !is_utf8_continuation(b2)
                    || !is_utf8_continuation(b3)
                {
                    return 0;
                }
                proof {
                    assert(rem[1] == b1);
                    assert(rem[2] == b2);
                    assert(rem[3] == b3);
                    lemma_utf8_width4_scalar(b0, b1, b2, b3);
                }
                if matches!((b0, b1), (0xF0, 0x80..=0x8F) | (0xF4, 0x90..=0xBF)) {
                    return 0;
                }
                proof {
                    assert(vstd::utf8::valid_first_scalar(rem));
                    assert(vstd::utf8::length_of_first_scalar(rem) == 4);
                    assert(spec_is_safe_unicode_scalar(vstd::utf8::decode_first_scalar(rem)));
                }
                4
            }
            _ => {
                proof { lemma_rejected_unicode_lead(rem); }
                0
            }
        }
    }

    proof fn lemma_safe_unicode_line_advance(bytes: Seq<u8>, i: int, width: int)
        ensures
            (0 <= i < bytes.len()
                && 0 < width <= bytes.len() - i
                && vstd::utf8::valid_first_scalar(bytes.subrange(i, bytes.len() as int))
                && vstd::utf8::length_of_first_scalar(bytes.subrange(i, bytes.len() as int))
                    == width
                && spec_is_safe_unicode_scalar(
                    vstd::utf8::decode_first_scalar(bytes.subrange(i, bytes.len() as int)),
                )) ==> (spec_bytes_safe_unicode_line(bytes.subrange(i, bytes.len() as int))
                <==> spec_bytes_safe_unicode_line(bytes.subrange(i + width, bytes.len() as int))),
    {
        if 0 <= i < bytes.len()
            && 0 < width <= bytes.len() - i
            && vstd::utf8::valid_first_scalar(bytes.subrange(i, bytes.len() as int))
            && vstd::utf8::length_of_first_scalar(bytes.subrange(i, bytes.len() as int)) == width
            && spec_is_safe_unicode_scalar(
                vstd::utf8::decode_first_scalar(bytes.subrange(i, bytes.len() as int)),
            )
        {
            let rem = bytes.subrange(i, bytes.len() as int);
            lemma_safe_unicode_line_step(rem);
            assert(
                vstd::utf8::pop_first_scalar(rem)
                    =~= bytes.subrange(i + width, bytes.len() as int)
            );
        }
    }

    /// Validate that raw `bytes` form valid UTF-8 whose every Unicode scalar is
    /// permitted in safe single-line text:
    ///
    /// - Accepts all printable ASCII (`U+0020..=U+007E`) and valid non-ASCII
    ///   Unicode letters, digits, punctuation, symbols, and marks.
    /// - Rejects invalid UTF-8 sequences, all Unicode control characters
    ///   (C0 `U+0000..=U+001F`, DEL `U+007F`, C1 `U+0080..=U+009F` including
    ///   `U+0085` NEXT LINE), Unicode line and paragraph separators (`U+2028`,
    ///   `U+2029`), and all Unicode `Bidi_Control` formatting characters
    ///   (`U+061C`, `U+200E`, `U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`).
    #[must_use]
    pub fn is_safe_unicode_line_bytes(bytes: &[u8]) -> (out: bool)
        ensures
            out <==> spec_bytes_safe_unicode_line(bytes@),
    {
        let len = bytes.len();
        let mut i: usize = 0;
        proof {
            assert(bytes@.subrange(0, len as int) =~= bytes@);
        }
        for _step in 0..len
            invariant
                len == bytes@.len(),
                0 <= i <= len,
                _step <= i,
                spec_bytes_safe_unicode_line(bytes@)
                    <==> spec_bytes_safe_unicode_line(bytes@.subrange(i as int, len as int)),
            ensures
                i == len,
        {
            if i == len {
                break;
            }
            let width = safe_unicode_scalar_width(bytes, i);
            if width == 0 {
                proof {
                    lemma_safe_unicode_line_step(bytes@.subrange(i as int, len as int));
                }
                return false;
            }
            proof {
                lemma_safe_unicode_line_advance(bytes@, i as int, width as int);
            }
            i += width;
        }
        proof {
            let tail = bytes@.subrange(len as int, len as int);
            assert(tail.len() == 0);
            assert(vstd::utf8::valid_utf8(tail));
            assert(vstd::utf8::decode_utf8(tail).len() == 0);
            assert(spec_bytes_safe_unicode_line(tail));
        }
        true
    }

    /// Validate that UTF-8 string slice `s` contains only safe single-line
    /// Unicode scalars (proving exact biconditional equivalence with
    /// `spec_chars_safe_unicode_line`).
    #[inline]
    #[must_use]
    pub fn is_safe_unicode_line(s: &str) -> (out: bool)
        ensures
            out <==> spec_chars_safe_unicode_line(s@),
    {
        let bytes = s.as_bytes();
        proof {
            vstd::utf8::encode_utf8_valid_utf8(s@);
            vstd::utf8::encode_utf8_decode_utf8(s@);
        }
        is_safe_unicode_line_bytes(bytes)
    }

    /// `ch` is the first disallowed character, at UTF-8 byte offset `offset`.
    pub open spec fn spec_first_disallowed_unicode_line_char(
        text: Seq<char>,
        excluded: char,
        offset: usize,
        ch: char,
    ) -> bool {
        exists|i: int|
            0 <= i < text.len() && (#[trigger] text[i]) == ch
                && (!spec_is_safe_unicode_scalar(ch as u32) || ch == excluded)
                && spec_chars_safe_unicode_line(text.take(i))
                && !text.take(i).contains(excluded)
                && offset == vstd::utf8::encode_utf8(text.take(i)).len()
    }

    /// The first character disallowed by the safe-line rule or equal to `excluded`,
    /// at its UTF-8 byte offset.
    pub(crate) fn first_disallowed_unicode_line_char(
        text: &str,
        excluded: char,
    ) -> (out: Option<(usize, char)>)
        ensures
            match out {
                None => spec_chars_safe_unicode_line(text@) && !text@.contains(excluded),
                Some((offset, ch)) =>
                    spec_first_disallowed_unicode_line_char(text@, excluded, offset, ch),
            },
    {
        let bytes = text.as_bytes();
        #[cfg(verus_keep_ghost)]
        let len = bytes.len();
        let mut chars = text.chars();
        let mut offset = 0;
        let ghost mut consumed: int = 0;
        loop
            invariant
                len == bytes@.len(),
                bytes@ == vstd::utf8::encode_utf8(text@),
                chars.obeys_prophetic_iter_laws(),
                chars.remaining() == text@.skip(consumed),
                0 <= consumed <= text@.len(),
                offset == vstd::utf8::encode_utf8(text@.take(consumed)).len(),
                spec_chars_safe_unicode_line(text@.take(consumed)),
                !text@.take(consumed).contains(excluded),
            decreases text@.len() - consumed,
        {
            let Some(ch) = chars.next() else {
                proof { assert(text@.take(consumed) =~= text@); }
                return None;
            };
            proof {
                let prefix = text@.take(consumed);
                let rest = text@.skip(consumed);
                assert(rest[0] == text@[consumed] == ch);
                assert(prefix + rest =~= text@);
                vstd::utf8::encode_utf8_concat(prefix, rest);
                assert(bytes@ == vstd::utf8::encode_utf8(prefix) + vstd::utf8::encode_utf8(rest));
                vstd::utf8::encode_utf8_first_scalar(rest);
                assert(vstd::utf8::encode_utf8(rest).len() > 0);
                assert(bytes@.subrange(offset as int, bytes@.len() as int)
                    =~= vstd::utf8::encode_utf8(rest));
            }
            let width = safe_unicode_scalar_width(bytes, offset);
            if width == 0 || ch == excluded {
                proof { assert(text@[consumed] == ch); }
                return Some((offset, ch));
            }
            proof {
                let prefix = text@.take(consumed);
                assert(text@.take(consumed + 1) =~= prefix.push(ch));
                vstd::utf8::encode_utf8_push(prefix, ch);
                lemma_safe_unicode_line_concat(prefix, seq![ch]);
                assert(prefix.push(ch) =~= prefix + seq![ch]);
                consumed = consumed + 1;
            }
            offset += width;
        }
    }

    /// Proof that [`spec_is_safe_unicode_scalar`] rejects every C0 control,
    /// DEL, C1 control (including `U+0085` NEXT LINE), `U+2028` LINE SEPARATOR,
    /// `U+2029` PARAGRAPH SEPARATOR, and every Unicode `Bidi_Control` scalar
    /// (`U+061C`, `U+200E`, `U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`).
    pub proof fn lemma_safe_unicode_scalar_rejects_unsafe_classes(cp: u32)
        ensures
            cp <= 0x001F ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x007F ==> !spec_is_safe_unicode_scalar(cp),
            (0x0080 <= cp && cp <= 0x009F) ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x0085 ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x2028 ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x2029 ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x061C ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x200E ==> !spec_is_safe_unicode_scalar(cp),
            cp == 0x200F ==> !spec_is_safe_unicode_scalar(cp),
            (0x202A <= cp && cp <= 0x202E) ==> !spec_is_safe_unicode_scalar(cp),
            (0x2066 <= cp && cp <= 0x2069) ==> !spec_is_safe_unicode_scalar(cp),
    {
    }

    /// Proof that [`spec_is_safe_unicode_scalar`] accepts all printable ASCII
    /// (`U+0020..=U+007E`) and representative Unicode letters across scripts
    /// (Latin-1 `ö`/`ß`/`ü`/`é`, Greek `Ω`, Cyrillic `Д`, Hebrew `א`, Arabic
    /// `ع`, CJK `日`, Hangul `한`, and supplementary-plane `😀`).
    pub proof fn lemma_safe_unicode_scalar_accepts_printable_ascii_and_letters(cp: u32)
        ensures
            (0x0020 <= cp && cp <= 0x007E) ==> spec_is_safe_unicode_scalar(cp),
            spec_is_safe_unicode_scalar(0x00DF),
            spec_is_safe_unicode_scalar(0x00E9),
            spec_is_safe_unicode_scalar(0x00F6),
            spec_is_safe_unicode_scalar(0x00FC),
            spec_is_safe_unicode_scalar(0x03A9),
            spec_is_safe_unicode_scalar(0x0414),
            spec_is_safe_unicode_scalar(0x05D0),
            spec_is_safe_unicode_scalar(0x0639),
            spec_is_safe_unicode_scalar(0x65E5),
            spec_is_safe_unicode_scalar(0xD55C),
            spec_is_safe_unicode_scalar(0x1_F600),
    {
    }

    /// Proof that safe single-line Unicode character sequences are closed under
    /// concatenation and subrange slicing.
    pub proof fn lemma_safe_unicode_line_concat(lhs: Seq<char>, rhs: Seq<char>)
        ensures
            spec_chars_safe_unicode_line(lhs + rhs)
                <==> (spec_chars_safe_unicode_line(lhs) && spec_chars_safe_unicode_line(rhs)),
    {
        let joined = lhs + rhs;
        if spec_chars_safe_unicode_line(joined) {
            assert forall|i: int| 0 <= i < lhs.len() implies
                spec_is_safe_unicode_scalar((#[trigger] lhs[i]) as u32) by {
                assert(joined[i] == lhs[i]);
            };
            assert forall|i: int| 0 <= i < rhs.len() implies
                spec_is_safe_unicode_scalar((#[trigger] rhs[i]) as u32) by {
                assert(joined[lhs.len() + i] == rhs[i]);
            };
        }
        if spec_chars_safe_unicode_line(lhs) && spec_chars_safe_unicode_line(rhs) {
            assert forall|i: int| 0 <= i < joined.len() implies
                spec_is_safe_unicode_scalar((#[trigger] joined[i]) as u32) by {
                if i < lhs.len() {
                    assert(joined[i] == lhs[i]);
                } else {
                    assert(joined[i] == rhs[i - lhs.len()]);
                }
            };
        }
    }
}
