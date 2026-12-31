mod is_safe_unicode_line_bytes {
    use symbiote_kernel::is_safe_unicode_line_bytes;

    #[test]
    fn accepts_valid_utf8_printable_ascii_and_unicode_across_all_widths() {
        let accepted: &[&[u8]] = &[
            b"",
            b" ",
            b"!",
            b"~",
            b"Compile plan 123",
            // 2-byte boundaries & letters (0xC2..=0xDF)
            &[0xC2, 0xA0], // U+00A0
            &[0xC3, 0x80], // U+00C0 (À)
            &[0xC3, 0x9C], // U+00DC (Ü, b1 == 0x9C with b0 != 0xD8)
            &[0xC3, 0x9F], // U+00DF (ß)
            &[0xC3, 0xA9], // U+00E9 (é)
            &[0xC3, 0xB6], // U+00F6 (ö)
            &[0xC3, 0xBF], // U+00FF (ÿ, continuation upper bound 0xBF)
            &[0xD8, 0x9B], // U+061B (just below ALM)
            &[0xD8, 0x9D], // U+061D (just above ALM)
            &[0xDF, 0xBF], // U+07FF (upper 2-byte bound)
            // 3-byte boundaries & scripts (0xE0..=0xEF)
            &[0xE0, 0xA0, 0x80], // U+0800 (lower 3-byte bound)
            &[0xE1, 0x80, 0x80], // U+1000 (b0 != 0xE0 with b1 < 0xA0)
            &[0xE2, 0x80, 0x8D], // U+200D (just below LRM)
            &[0xE2, 0x80, 0x90], // U+2010 (just above RLM)
            &[0xE2, 0x80, 0xA7], // U+2027 (just below U+2028)
            &[0xE2, 0x80, 0xAF], // U+202F (just above U+202E)
            &[0xE2, 0x81, 0xA5], // U+2065 (just below U+2066)
            &[0xE2, 0x81, 0xAA], // U+206A (just above U+2069)
            &[0xE2, 0x82, 0x8E], // U+208E (b0 == 0xE2, b1 != 0x80, b2 == 0x8E)
            &[0xE2, 0x82, 0xA6], // U+20A6 (b0 == 0xE2, b1 != 0x81, b2 == 0xA6)
            &[0xE3, 0x80, 0x8E], // U+300E (b0 != 0xE2, b1 == 0x80, b2 == 0x8E)
            &[0xE3, 0x81, 0xA6], // U+3066 (b0 != 0xE2, b1 == 0x81, b2 == 0xA6)
            &[0xEC, 0xA0, 0x80], // U+C800 (b0 != 0xED with b1 >= 0xA0)
            &[0xED, 0x9F, 0xBF], // U+D7FF (just below surrogates)
            &[0xEE, 0x80, 0x80], // U+E000 (just above surrogates)
            &[0xEF, 0xBF, 0xBF], // U+FFFF (upper 3-byte bound)
            // 4-byte boundaries & scripts (0xF0..=0xF4)
            &[0xF0, 0x90, 0x80, 0x80], // U+10000 (lower 4-byte bound)
            &[0xF1, 0x80, 0x80, 0x80], // U+40000 (b0 != 0xF0 with b1 < 0x90)
            &[0xF3, 0x90, 0x80, 0x80], // U+D0000 (b0 != 0xF4 with b1 >= 0x90)
            &[0xF4, 0x8F, 0xBF, 0xBF], // U+10FFFF (upper 4-byte bound)
            "Größe prüfen — 日本語 / 한국어 / العربية / עברית / Кириллица 😀".as_bytes(),
        ];
        for bytes in accepted {
            assert!(is_safe_unicode_line_bytes(bytes), "expected acceptance for {bytes:02X?}");
        }
    }

    #[test]
    fn rejects_invalid_utf8_controls_line_separators_and_bidi_controls() {
        let rejected: &[&[u8]] = &[
            // C0 controls and DEL
            &[0x00],
            &[0x09],
            &[0x0A],
            &[0x0D],
            &[0x1B],
            &[0x1F],
            &[0x7F],
            // Multi-byte pairing with C0/DEL to kill relaxed 2-byte lead guards
            &[0x0A, 0x80],
            &[0x7F, 0x80],
            // Lone continuation & invalid leads
            &[0x80],
            &[0xBF],
            &[0xC0, 0xAF],
            &[0xC1, 0xBF],
            &[0xF5, 0x80, 0x80, 0x80],
            &[0xF7, 0xBF, 0xBF, 0xBF],
            &[0xF8],
            &[0xFF],
            // Truncated & bad-continuation 2-byte
            &[0xC2],
            &[b'a', 0xC3],
            &[0xC3, 0x7F],
            &[0xC3, 0xC0],
            // C1 controls (U+0080..=U+009F incl. U+0085) & U+061C
            &[0xC2, 0x80],
            &[0xC2, 0x85],
            &[0xC2, 0x9B],
            &[0xC2, 0x9F],
            &[0xD8, 0x9C],
            // Truncated & bad-continuation 3-byte
            &[0xE0],
            &[0xE0, 0xA0],
            &[b'a', 0xE2, 0x80],
            &[0xE1, 0x7F, 0x80],
            &[0xE1, 0xC0, 0x80],
            &[0xE1, 0x80, 0x7F],
            &[0xE1, 0x80, 0xC0],
            // Overlong 3-byte & UTF-16 surrogates
            &[0xE0, 0x9F, 0xBF],
            &[0xED, 0xA0, 0x80],
            &[0xED, 0xBF, 0xBF],
            // U+200E, U+200F, U+2028..=U+202E, U+2066..=U+2069
            &[0xE2, 0x80, 0x8E],
            &[0xE2, 0x80, 0x8F],
            &[0xE2, 0x80, 0xA8],
            &[0xE2, 0x80, 0xA9],
            &[0xE2, 0x80, 0xAA],
            &[0xE2, 0x80, 0xAB],
            &[0xE2, 0x80, 0xAC],
            &[0xE2, 0x80, 0xAD],
            &[0xE2, 0x80, 0xAE],
            &[0xE2, 0x81, 0xA6],
            &[0xE2, 0x81, 0xA7],
            &[0xE2, 0x81, 0xA8],
            &[0xE2, 0x81, 0xA9],
            // Truncated & bad-continuation 4-byte
            &[0xF0],
            &[0xF0, 0x90],
            &[0xF0, 0x90, 0x80],
            &[b'a', 0xF0, 0x90, 0x80],
            &[0xF0, 0x7F, 0x80, 0x80],
            &[0xF0, 0x90, 0x7F, 0x80],
            &[0xF0, 0x90, 0x80, 0x7F],
            &[0xF0, 0x90, 0x80, 0xC0],
            // Overlong 4-byte & above U+10FFFF
            &[0xF0, 0x8F, 0xBF, 0xBF],
            &[0xF4, 0x90, 0x80, 0x80],
            // Disallowed scalar after a valid prefix
            b"ok\n",
            "Größe\u{202E}end".as_bytes(),
        ];
        for bytes in rejected {
            assert!(!is_safe_unicode_line_bytes(bytes), "expected rejection for {bytes:02X?}");
        }
    }
}

mod is_safe_unicode_line {
    use symbiote_kernel::is_safe_unicode_line;

    #[test]
    fn accepts_multilingual_text_and_rejects_controls_separators_and_bidi() {
        assert!(is_safe_unicode_line(""));
        assert!(is_safe_unicode_line("Größe prüfen — 日本語 / العربية / עברית / 😀"));
        for bad in [
            "\0", "\t", "\n", "\r", "\x1f", "\x7f", "\u{0080}", "\u{0085}", "\u{009f}", "\u{061c}",
            "\u{200e}", "\u{200f}", "\u{2028}", "\u{2029}", "\u{202a}", "\u{202e}", "\u{2066}",
            "\u{2069}",
        ] {
            assert!(!is_safe_unicode_line(bad), "must reject {bad:?}");
        }
    }
}
