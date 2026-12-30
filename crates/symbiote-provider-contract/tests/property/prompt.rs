use proptest::prelude::*;

use symbiote_provider_contract::{MAX_PROMPT_BYTES, PromptText};

mod prompt_text {
    use super::*;

    proptest! {
        #[test]
        fn accepts_any_non_empty_utf8_payload_within_byte_limit(raw in "[^\\x00]{0,256}") {
            let expected_ok = !raw.is_empty() && raw.len() <= MAX_PROMPT_BYTES;
            let parsed = PromptText::try_new(raw.clone());
            prop_assert_eq!(parsed.is_ok(), expected_ok);
            if let Ok(prompt) = parsed {
                prop_assert_eq!(prompt.as_str(), raw.as_str());
            }
        }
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

        fn expected_escaped(ch: char) -> bool {
            let cp = ch as u32;
            (cp <= 0x1f && ch != '\n' && ch != '\t')
                || (0x7f..=0x9f).contains(&cp)
                || matches!(ch, '\u{2028}' | '\u{2029}')
        }

        fn corpus_char() -> impl Strategy<Value = char> {
            prop_oneof![
                Just('\0'),
                Just('\x01'),
                Just('\t'),
                Just('\n'),
                Just('\r'),
                Just('\x1f'),
                Just(' '),
                Just('"'),
                Just('\\'),
                Just('0'),
                Just('a'),
                Just('~'),
                Just('\x7f'),
                Just('\u{0080}'),
                Just('\u{0085}'),
                Just('\u{009f}'),
                Just('\u{00a0}'),
                Just('\u{2027}'),
                Just('\u{2028}'),
                Just('\u{2029}'),
                Just('\u{202a}'),
            ]
        }

        proptest! {
            #[test]
            fn quotes_iff_control_present_and_round_trips_losslessly(
                chars in prop::collection::vec(corpus_char(), 0..24),
            ) {
                let text: String = chars.into_iter().collect();
                let needs_quoting = text.chars().any(expected_escaped);
                let quoted = PromptText::quote_control_text(&text);
                prop_assert_eq!(quoted.is_some(), needs_quoting);
                if let Some(encoded) = quoted {
                    prop_assert!(encoded.starts_with('"') && encoded.ends_with('"'));
                    prop_assert!(!encoded.contains('\0'));
                    prop_assert!(!encoded.chars().any(expected_escaped));
                    prop_assert!(!encoded.contains('\n') && !encoded.contains('\t'));
                    for ch in text.chars() {
                        if !expected_escaped(ch) && !matches!(ch, '\\' | '"' | '\n' | '\t') {
                            prop_assert!(
                                !encoded.contains(&format!("\\u{{{:04x}}}", ch as u32)),
                                "printable {ch:?} must stay verbatim in {encoded}"
                            );
                        }
                    }
                    prop_assert_eq!(decode_quoted(&encoded), Some(text));
                }
            }

            #[test]
            fn distinguishes_raw_nul_from_literal_backslash_zero(
                prefix in "[a-z ]{0,8}",
                suffix in "[a-z ]{0,8}",
            ) {
                let with_nul = format!("{prefix}\0{suffix}");
                let with_literal = format!("{prefix}\\0{suffix}");
                let with_both = format!("{prefix}\0\\0{suffix}");
                let q_nul = PromptText::quote_control_text(&with_nul);
                let q_lit = PromptText::quote_control_text(&with_literal);
                let q_both = PromptText::quote_control_text(&with_both);
                prop_assert_eq!(q_lit, None);
                prop_assert_eq!(q_nul.as_deref().and_then(decode_quoted), Some(with_nul));
                prop_assert_eq!(q_both.as_deref().and_then(decode_quoted), Some(with_both));
                prop_assert_ne!(q_nul, q_both);
            }
        }
    }
}
