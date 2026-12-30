use core::str::FromStr;

use symbiote_provider_contract::{MAX_PROMPT_BYTES, PromptText};

mod prompt_text {
    use super::*;

    #[test]
    fn enforces_non_empty_and_upper_byte_bounds() {
        let ok = PromptText::from_str("Execute Job 1\nwith details");
        assert_eq!(ok.as_ref().map(PromptText::as_str), Ok("Execute Job 1\nwith details"));
        let max_raw = "a".repeat(MAX_PROMPT_BYTES);
        assert_eq!(
            PromptText::try_new(max_raw.clone()).as_ref().map(PromptText::as_str),
            Ok(max_raw.as_str())
        );
        assert!(PromptText::try_new(String::new()).is_err());
        assert!(PromptText::try_new("a".repeat(MAX_PROMPT_BYTES + 1)).is_err());
        assert!(schemars::schema_for!(PromptText).as_object().is_some());
    }

    #[test]
    fn round_trips_json_and_rejects_empty_or_oversized_wire_values() {
        let prompt = PromptText::try_new("Execute Job 2".to_owned());
        let encoded = prompt.as_ref().ok().and_then(|p| serde_json::to_string(p).ok());
        assert_eq!(encoded.as_deref(), Some("\"Execute Job 2\""));
        assert_eq!(
            encoded.as_deref().and_then(|s| serde_json::from_str::<PromptText>(s).ok()),
            prompt.ok()
        );
        assert!(serde_json::from_str::<PromptText>("\"\"").is_err());
        let too_large = format!("\"{}\"", "a".repeat(MAX_PROMPT_BYTES + 1));
        assert!(serde_json::from_str::<PromptText>(&too_large).is_err());
    }

    mod quote_control_text {
        use super::*;

        fn decode_quoted(quoted: &str) -> Option<String> {
            let body = quoted.strip_prefix('"')?.strip_suffix('"')?;
            let mut out = String::new();
            let mut chars = body.chars();
            while let Some(ch) = chars.next() {
                if ch != '\\' {
                    out.push(ch);
                    continue;
                }
                match chars.next()? {
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '0' => out.push('\0'),
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    'u' => {
                        if chars.next()? != '{' {
                            return None;
                        }
                        let mut hex = String::new();
                        for hc in chars.by_ref() {
                            if hc == '}' {
                                break;
                            }
                            hex.push(hc);
                        }
                        let code = u32::from_str_radix(&hex, 16).ok()?;
                        out.push(char::from_u32(code)?);
                    }
                    _ => return None,
                }
            }
            Some(out)
        }

        #[test]
        fn leaves_plain_text_and_ordinary_whitespace_unquoted() {
            for plain in [
                "",
                "Plain prose with \"quotes\" and \\0 literal",
                "Line 1\n\tLine 2",
                " ~\u{00a0}\u{2027}\u{202a}café",
            ] {
                assert_eq!(PromptText::quote_control_text(plain), None, "{plain:?}");
            }
        }

        #[test]
        fn quotes_controls_losslessly_and_distinguishes_nul_from_literal_escape() {
            let raw_nul = "Handle a\0b in the input";
            let quoted_nul = PromptText::quote_control_text(raw_nul);
            assert_eq!(quoted_nul.as_deref(), Some(r#""Handle a\0b in the input""#));
            assert_eq!(quoted_nul.as_deref().and_then(decode_quoted).as_deref(), Some(raw_nul));

            let literal_escape = r"Handle a\0b in the input";
            assert_eq!(PromptText::quote_control_text(literal_escape), None);

            let mixed =
                "a\0b and \\0 \"q\"\n\r\t\x01\x1f\x7f\u{0080}\u{0085}\u{009f}\u{2028}\u{2029}";
            let quoted_mixed = PromptText::quote_control_text(mixed);
            assert_eq!(
                quoted_mixed.as_deref(),
                Some(
                    r#""a\0b and \\0 \"q\"\n\r\t\u{0001}\u{001f}\u{007f}\u{0080}\u{0085}\u{009f}\u{2028}\u{2029}""#
                )
            );
            assert!(quoted_mixed.as_deref().is_some_and(|s| !s.contains('\0')));
            assert_eq!(quoted_mixed.as_deref().and_then(decode_quoted).as_deref(), Some(mixed));
        }
    }
}
