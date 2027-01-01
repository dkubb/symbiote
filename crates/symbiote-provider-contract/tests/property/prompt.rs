use core::borrow::Borrow;
use core::str::FromStr;

use proptest::prelude::*;
use schemars::JsonSchema as _;
use symbiote_provider_contract::{MAX_PROMPT_BYTES, PromptText, PromptTextError};

mod prompt_text_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                proptest! {
                    #[test]
                    fn formats_every_variant_without_echoing_payloads(
                        actual in (MAX_PROMPT_BYTES + 1)..=(MAX_PROMPT_BYTES + 64),
                        offset in 0usize..MAX_PROMPT_BYTES,
                    ) {
                        prop_assert_eq!(
                            PromptTextError::Empty.to_string(),
                            "prompt text must not be empty"
                        );
                        let len_err = PromptTextError::TooLarge { actual, max: MAX_PROMPT_BYTES };
                        let expected_len =
                            format!("prompt byte length {actual} exceeds maximum {MAX_PROMPT_BYTES}");
                        prop_assert_eq!(len_err.to_string(), expected_len);
                        let nul_err = PromptTextError::EmbeddedNul { byte_offset: offset };
                        let expected_nul =
                            format!("prompt text contains a NUL byte at byte offset {offset}");
                        prop_assert_eq!(nul_err.to_string(), expected_nul);
                    }
                }
            }
        }
    }
}

mod prompt_text {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn accepts_non_empty_nul_free_and_enforces_exact_max_boundaries(
                raw in "[^\\x00]{0,128}",
                filler in prop_oneof![Just('a'), Just('z')],
                tail_choice in 0u8..3,
            ) {
                const EXPECTED_MAX_PROMPT_BYTES: usize = 131_072;
                prop_assert_eq!(MAX_PROMPT_BYTES, EXPECTED_MAX_PROMPT_BYTES);
                let expected_ok = !raw.is_empty() && raw.len() <= EXPECTED_MAX_PROMPT_BYTES;
                let parsed = PromptText::try_new(raw.clone());
                prop_assert_eq!(parsed.is_ok(), expected_ok);
                match parsed {
                    Ok(prompt) => prop_assert_eq!(prompt.as_str(), raw.as_str()),
                    Err(err) => prop_assert_eq!(err, PromptTextError::Empty),
                }

                // Exercise max - 1, max, and max + 1 (including multibyte UTF-8).
                let (candidate, expected_len) = match tail_choice {
                    0 => {
                        let mut s = String::with_capacity(EXPECTED_MAX_PROMPT_BYTES - 1);
                        for _ in 0..(EXPECTED_MAX_PROMPT_BYTES - 1) {
                            s.push(filler);
                        }
                        (s, EXPECTED_MAX_PROMPT_BYTES - 1)
                    }
                    1 => {
                        let mut s = String::with_capacity(EXPECTED_MAX_PROMPT_BYTES);
                        for _ in 0..(EXPECTED_MAX_PROMPT_BYTES - 2) {
                            s.push(filler);
                        }
                        s.push('é');
                        (s, EXPECTED_MAX_PROMPT_BYTES)
                    }
                    _ => {
                        let mut s = String::with_capacity(EXPECTED_MAX_PROMPT_BYTES + 1);
                        for _ in 0..(EXPECTED_MAX_PROMPT_BYTES - 2) {
                            s.push(filler);
                        }
                        s.push('€');
                        (s, EXPECTED_MAX_PROMPT_BYTES + 1)
                    }
                };
                prop_assert_eq!(candidate.len(), expected_len);
                let boundary = PromptText::try_new(candidate);
                if expected_len <= EXPECTED_MAX_PROMPT_BYTES {
                    prop_assert_eq!(boundary.as_ref().map(|p| p.as_str().len()), Ok(expected_len));
                } else {
                    prop_assert_eq!(
                        boundary,
                        Err(PromptTextError::TooLarge {
                            actual: expected_len,
                            max: EXPECTED_MAX_PROMPT_BYTES,
                        })
                    );
                }
            }

            #[test]
            fn rejects_embedded_nul_at_exact_first_byte_offset_without_echoing_canaries(
                left_tag in "[a-z0-9]{4,12}",
                right_tag in "[a-z0-9]{4,12}",
                prefix_utf8 in prop_oneof![Just(""), Just("é"), Just("€")],
            ) {
                let prefix_canary = format!("canary-L-{prefix_utf8}{left_tag}");
                let suffix_canary = format!("canary-R-{right_tag}");
                let expected_offset = prefix_canary.len();
                let raw = format!("{prefix_canary}\0{suffix_canary}\0");
                let err = PromptText::try_new(raw);
                let expected = PromptTextError::EmbeddedNul { byte_offset: expected_offset };
                prop_assert_eq!(err.as_ref().err(), Some(&expected));
                let Err(e) = err else {
                    return Err(TestCaseError::fail("expected EmbeddedNul error"));
                };
                let rendered = e.to_string();
                let expected_needle = format!("byte offset {expected_offset}");
                prop_assert!(rendered.contains(&expected_needle));
                prop_assert!(!rendered.contains(&prefix_canary));
                prop_assert!(!rendered.contains(&suffix_canary));
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_validated_slice(raw in "[^\\x00]{1,64}") {
                let prompt = PromptText::try_new(raw.clone()).map_err(|e| TestCaseError::fail(e.to_string()))?;
                prop_assert_eq!(prompt.as_str(), raw.as_str());
            }
        }
    }

    mod as_inner {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_validated_string_ref(raw in "[^\\x00]{1,64}") {
                let prompt = PromptText::try_new(raw.clone()).map_err(|e| TestCaseError::fail(e.to_string()))?;
                prop_assert_eq!(prompt.as_inner().as_str(), raw.as_str());
            }
        }
    }

    mod into_inner {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_owned_string(raw in "[^\\x00]{1,64}") {
                let prompt = PromptText::try_new(raw.clone()).map_err(|e| TestCaseError::fail(e.to_string()))?;
                prop_assert_eq!(prompt.into_inner(), raw);
            }
        }
    }

    mod clone {
        use super::*;

        proptest! {
            #[test]
            fn preserves_value_across_clone(raw in "[^\\x00]{1,64}") {
                let prompt = PromptText::try_new(raw.clone()).map_err(|e| TestCaseError::fail(e.to_string()))?;
                let cloned = prompt.clone();
                prop_assert_eq!(cloned.as_str(), raw.as_str());
                prop_assert_eq!(cloned, prompt);
            }
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn returns_exact_str_ref(raw in "[^\\x00]{1,64}") {
                    let prompt = PromptText::try_new(raw.clone()).map_err(|e| TestCaseError::fail(e.to_string()))?;
                    let s: &str = prompt.as_ref();
                    prop_assert_eq!(s, raw.as_str());
                }
            }
        }
    }

    mod borrow {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn returns_exact_borrowed_str(raw in "[^\\x00]{1,64}") {
                    let prompt = PromptText::try_new(raw.clone()).map_err(|e| TestCaseError::fail(e.to_string()))?;
                    let s: &str = prompt.borrow();
                    prop_assert_eq!(s, raw.as_str());
                }
            }
        }
    }

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                proptest! {
                    #[test]
                    fn formats_exact_prompt_text(raw in "[^\\x00]{1,64}") {
                        let prompt = PromptText::try_new(raw.clone()).map_err(|e| TestCaseError::fail(e.to_string()))?;
                        prop_assert_eq!(prompt.to_string(), raw);
                    }
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_try_new_across_valid_nul_and_oversized_inputs(
                prefix in "[^\\x00]{0,16}",
                inject_nul in any::<bool>(),
                suffix in "[^\\x00]{0,16}",
            ) {
                let raw = if inject_nul {
                    format!("{prefix}\0{suffix}")
                } else {
                    format!("{prefix}{suffix}")
                };
                prop_assert_eq!(PromptText::from_str(&raw), PromptText::try_new(raw));

                let over = "a".repeat(MAX_PROMPT_BYTES + 1);
                prop_assert_eq!(
                    PromptText::from_str(&over),
                    Err(PromptTextError::TooLarge {
                        actual: MAX_PROMPT_BYTES + 1,
                        max: MAX_PROMPT_BYTES,
                    })
                );
            }
        }
    }

    mod try_from {
        use super::*;

        mod string {
            use super::*;

            proptest! {
                #[test]
                fn agrees_with_try_new(
                    prefix in "[^\\x00]{0,16}",
                    inject_nul in any::<bool>(),
                    suffix in "[^\\x00]{0,16}",
                ) {
                    let raw = if inject_nul {
                        format!("{prefix}\0{suffix}")
                    } else {
                        format!("{prefix}{suffix}")
                    };
                    prop_assert_eq!(PromptText::try_from(raw.clone()), PromptText::try_new(raw));
                }
            }
        }

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn agrees_with_from_str(
                    prefix in "[^\\x00]{0,16}",
                    inject_nul in any::<bool>(),
                    suffix in "[^\\x00]{0,16}",
                ) {
                    let raw = if inject_nul {
                        format!("{prefix}\0{suffix}")
                    } else {
                        format!("{prefix}{suffix}")
                    };
                    prop_assert_eq!(PromptText::try_from(raw.as_str()), PromptText::from_str(&raw));
                }
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            proptest! {
                #[test]
                fn serializes_valid_prompt_as_json_string(raw in "[a-z0-9 _-]{1,32}") {
                    let prompt = PromptText::try_new(raw.clone()).map_err(|e| TestCaseError::fail(e.to_string()))?;
                    let encoded = serde_json::to_string(&prompt).map_err(|e| TestCaseError::fail(e.to_string()))?;
                    let expected = format!("\"{raw}\"");
                    prop_assert_eq!(encoded, expected);
                }
            }
        }

        mod deserialize {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_valid_json_enforces_bounds_and_rejects_nul_without_echo(
                    left_tag in "[a-z0-9]{4,12}",
                    right_tag in "[a-z0-9]{4,12}",
                    boundary_choice in 0u8..3,
                ) {
                    let valid = format!("p-{left_tag}-{right_tag}");
                    let prompt = PromptText::try_new(valid).map_err(|e| TestCaseError::fail(e.to_string()))?;
                    let encoded = serde_json::to_string(&prompt).map_err(|e| TestCaseError::fail(e.to_string()))?;
                    let decoded: PromptText = serde_json::from_str(&encoded).map_err(|e| TestCaseError::fail(e.to_string()))?;
                    prop_assert_eq!(decoded, prompt);

                    let prefix_canary = format!("canary-L-{left_tag}");
                    let suffix_canary = format!("canary-R-{right_tag}");
                    let expected_offset = prefix_canary.len();
                    let nul_json = format!("\"{prefix_canary}\\u0000{suffix_canary}\"");
                    let Err(err) = serde_json::from_str::<PromptText>(&nul_json) else {
                        return Err(TestCaseError::fail("expected NUL JSON deserialization error"));
                    };
                    let msg = err.to_string();
                    let expected_needle = format!("byte offset {expected_offset}");
                    prop_assert!(msg.contains(&expected_needle));
                    prop_assert!(!msg.contains(&prefix_canary));
                    prop_assert!(!msg.contains(&suffix_canary));

                    let boundary_json = match boundary_choice {
                        0 => format!("\"{}\"", "a".repeat(MAX_PROMPT_BYTES - 1)),
                        1 => format!("\"{}é\"", "a".repeat(MAX_PROMPT_BYTES - 2)),
                        _ => format!("\"{}€\"", "a".repeat(MAX_PROMPT_BYTES - 2)),
                    };
                    let boundary_res = serde_json::from_str::<PromptText>(&boundary_json);
                    if boundary_choice < 2 {
                        prop_assert!(boundary_res.is_ok());
                    } else {
                        prop_assert!(boundary_res.is_err());
                    }

                    prop_assert!(serde_json::from_str::<PromptText>("\"\"").is_err());
                    prop_assert!(serde_json::from_str::<PromptText>("123").is_err());
                }
            }
        }
    }

    mod json_schema {
        use super::*;

        mod inline_schema {
            use super::*;

            proptest! {
                #[test]
                fn always_inlines(_unit in Just(())) {
                    prop_assert!(PromptText::inline_schema());
                }
            }
        }

        mod schema_name {
            use super::*;

            proptest! {
                #[test]
                fn always_reports_prompt_text(_unit in Just(())) {
                    prop_assert_eq!(PromptText::schema_name(), "PromptText");
                }
            }
        }

        mod schema_id {
            use super::*;

            proptest! {
                #[test]
                fn always_reports_canonical_id(_unit in Just(())) {
                    prop_assert_eq!(
                        PromptText::schema_id(),
                        "symbiote_provider_contract::PromptText"
                    );
                }
            }
        }

        #[expect(
            clippy::module_inception,
            reason = "RTI owner module for schemars::JsonSchema::json_schema"
        )]
        mod json_schema {
            use super::*;

            proptest! {
                #[test]
                fn always_declares_exact_bounds_and_nul_exclusion(_unit in Just(())) {
                    let mut generator = schemars::SchemaGenerator::default();
                    let schema = PromptText::json_schema(&mut generator);
                    prop_assert_eq!(
                        schema,
                        schemars::json_schema!({
                            "type": "string",
                            "minLength": 1,
                            "maxLength": MAX_PROMPT_BYTES,
                            "pattern": "^[^\\u0000]*$"
                        })
                    );
                }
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
                            let escape_seq = format!("\\u{{{:04x}}}", ch as u32);
                            prop_assert!(!encoded.contains(&escape_seq));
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
