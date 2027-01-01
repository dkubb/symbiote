use core::borrow::Borrow;
use core::str::FromStr;

use schemars::JsonSchema as _;
use symbiote_provider_contract::{MAX_PROMPT_BYTES, PromptText, PromptTextError};

const EXPECTED_MAX_PROMPT_BYTES: usize = 131_072;

mod prompt_text_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                #[test]
                fn formats_empty_too_large_and_embedded_nul_without_echoing_payload_text() {
                    let empty_err = PromptTextError::Empty;
                    assert_eq!(empty_err.to_string(), "prompt text must not be empty");
                    let dyn_empty: &dyn std::error::Error = &empty_err;
                    assert!(dyn_empty.source().is_none());

                    let too_large_err = PromptTextError::TooLarge {
                        actual: MAX_PROMPT_BYTES + 1,
                        max: MAX_PROMPT_BYTES,
                    };
                    assert_eq!(
                        too_large_err.to_string(),
                        format!(
                            "prompt byte length {} exceeds maximum {MAX_PROMPT_BYTES}",
                            MAX_PROMPT_BYTES + 1
                        )
                    );
                    let dyn_len: &dyn std::error::Error = &too_large_err;
                    assert!(dyn_len.source().is_none());

                    let nul_err = PromptTextError::EmbeddedNul { byte_offset: 6 };
                    assert_eq!(
                        nul_err.to_string(),
                        "prompt text contains a NUL byte at byte offset 6"
                    );
                    let dyn_nul: &dyn std::error::Error = &nul_err;
                    assert!(dyn_nul.source().is_none());
                }
            }
        }
    }
}

mod prompt_text {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn enforces_byte_bounds_multibyte_edges_and_rejects_nul_without_echo() {
            assert_eq!(MAX_PROMPT_BYTES, EXPECTED_MAX_PROMPT_BYTES);
            assert_eq!(
                PromptText::try_new("x".to_owned()).as_ref().map(PromptText::as_str),
                Ok("x")
            );
            let below_max = "a".repeat(EXPECTED_MAX_PROMPT_BYTES - 1);
            assert_eq!(
                PromptText::try_new(below_max.clone()).as_ref().map(PromptText::as_str),
                Ok(below_max.as_str())
            );
            let max_raw = "a".repeat(EXPECTED_MAX_PROMPT_BYTES);
            assert_eq!(
                PromptText::try_new(max_raw.clone()).as_ref().map(PromptText::as_str),
                Ok(max_raw.as_str())
            );
            // Multibyte UTF-8 at exact max and max + 1 (2-byte 'é' and 3-byte '€').
            let mut exact_utf8 = "a".repeat(EXPECTED_MAX_PROMPT_BYTES - 2);
            exact_utf8.push('é');
            assert_eq!(exact_utf8.len(), EXPECTED_MAX_PROMPT_BYTES);
            assert!(PromptText::try_new(exact_utf8).is_ok());

            let mut over_utf8 = "a".repeat(EXPECTED_MAX_PROMPT_BYTES - 2);
            over_utf8.push('€');
            assert_eq!(over_utf8.len(), EXPECTED_MAX_PROMPT_BYTES + 1);
            assert_eq!(
                PromptText::try_new(over_utf8),
                Err(PromptTextError::TooLarge {
                    actual: EXPECTED_MAX_PROMPT_BYTES + 1,
                    max: EXPECTED_MAX_PROMPT_BYTES,
                })
            );

            assert_eq!(PromptText::try_new(String::new()), Err(PromptTextError::Empty));
            assert_eq!(
                PromptText::try_new("a".repeat(MAX_PROMPT_BYTES + 1)),
                Err(PromptTextError::TooLarge {
                    actual: MAX_PROMPT_BYTES + 1,
                    max: MAX_PROMPT_BYTES,
                })
            );
            assert_eq!(
                PromptText::try_new(format!("\0{}", "a".repeat(MAX_PROMPT_BYTES))),
                Err(PromptTextError::TooLarge {
                    actual: MAX_PROMPT_BYTES + 1,
                    max: MAX_PROMPT_BYTES,
                })
            );
            assert_eq!(
                PromptText::try_new("\0".to_owned()),
                Err(PromptTextError::EmbeddedNul { byte_offset: 0 })
            );
            let nul_err = PromptText::try_new("canary-left\0canary-right\0tail".to_owned())
                .expect_err("embedded NUL must fail closed");
            assert_eq!(nul_err, PromptTextError::EmbeddedNul { byte_offset: 11 });
            assert!(!nul_err.to_string().contains("canary-left"), "{nul_err}");
            assert!(!nul_err.to_string().contains("canary-right"), "{nul_err}");
            assert_eq!(
                PromptText::try_new("é\0".to_owned()),
                Err(PromptTextError::EmbeddedNul { byte_offset: 2 })
            );
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn borrows_exact_validated_prompt_slice() {
            let prompt = PromptText::try_new("Execute Job 1\nwith details".to_owned()).expect("ok");
            assert_eq!(prompt.as_str(), "Execute Job 1\nwith details");
        }
    }

    mod as_inner {
        use super::*;

        #[test]
        fn borrows_exact_validated_prompt_string() {
            let prompt = PromptText::try_new("Execute Job 1".to_owned()).expect("ok");
            assert_eq!(prompt.as_inner().as_str(), "Execute Job 1");
        }
    }

    mod into_inner {
        use super::*;

        #[test]
        fn unwraps_exact_owned_prompt_string() {
            let prompt = PromptText::try_new("Execute Job 1".to_owned()).expect("ok");
            assert_eq!(prompt.into_inner(), "Execute Job 1");
        }
    }

    mod clone {
        use super::*;

        #[test]
        fn clones_exact_validated_prompt_payload() {
            let prompt = PromptText::try_new("Execute Job 1".to_owned()).expect("ok");
            let cloned = prompt.clone();
            assert_eq!(cloned, prompt);
            assert_eq!(cloned.as_str(), "Execute Job 1");
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn exposes_underlying_str_reference() {
                let prompt = PromptText::try_new("Execute Job 1".to_owned()).expect("ok");
                let s: &str = prompt.as_ref();
                assert_eq!(s, "Execute Job 1");
            }
        }
    }

    mod borrow {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn borrows_exact_underlying_str() {
                let prompt = PromptText::try_new("Execute Job 1".to_owned()).expect("ok");
                let s: &str = prompt.borrow();
                assert_eq!(s, "Execute Job 1");
            }
        }
    }

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                #[test]
                fn formats_exact_prompt_text() {
                    let prompt =
                        PromptText::try_new("Execute Job 1\nline 2".to_owned()).expect("ok");
                    assert_eq!(prompt.to_string(), "Execute Job 1\nline 2");
                }
            }
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn validates_before_allocating_and_enforces_exact_bounds_and_nul() {
            let ok = PromptText::from_str("Execute Job 1\nwith details");
            assert_eq!(ok.as_ref().map(PromptText::as_str), Ok("Execute Job 1\nwith details"));
            let at_max = "b".repeat(MAX_PROMPT_BYTES);
            assert_eq!(
                PromptText::from_str(&at_max).as_ref().map(PromptText::as_str),
                Ok(at_max.as_str())
            );
            assert_eq!(PromptText::from_str(""), Err(PromptTextError::Empty));
            let over = "b".repeat(MAX_PROMPT_BYTES + 1);
            assert_eq!(
                PromptText::from_str(&over),
                Err(PromptTextError::TooLarge {
                    actual: MAX_PROMPT_BYTES + 1,
                    max: MAX_PROMPT_BYTES,
                })
            );
            assert_eq!(
                PromptText::from_str("bad\0prompt"),
                Err(PromptTextError::EmbeddedNul { byte_offset: 3 })
            );
        }
    }

    mod try_from {
        use super::*;

        mod string {
            use super::*;

            #[test]
            fn converts_owned_string_with_identical_validation() {
                let ok = PromptText::try_from("Execute Job 3".to_owned());
                assert_eq!(ok.as_ref().map(PromptText::as_str), Ok("Execute Job 3"));
                assert_eq!(PromptText::try_from(String::new()), Err(PromptTextError::Empty));
                assert_eq!(
                    PromptText::try_from("x\0y".to_owned()),
                    Err(PromptTextError::EmbeddedNul { byte_offset: 1 })
                );
            }
        }

        mod str {
            use super::*;

            #[test]
            fn converts_borrowed_str_with_identical_validation() {
                let ok = PromptText::try_from("Execute Job 4");
                assert_eq!(ok.as_ref().map(PromptText::as_str), Ok("Execute Job 4"));
                assert_eq!(PromptText::try_from(""), Err(PromptTextError::Empty));
                assert_eq!(
                    PromptText::try_from("x\0y"),
                    Err(PromptTextError::EmbeddedNul { byte_offset: 1 })
                );
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            #[test]
            fn serializes_exact_prompt_string() {
                let prompt = PromptText::try_new("Execute Job 2".to_owned()).expect("ok");
                assert_eq!(
                    serde_json::to_string(&prompt).ok().as_deref(),
                    Some("\"Execute Job 2\"")
                );
            }
        }

        mod deserialize {
            use super::*;

            #[test]
            fn deserializes_valid_bounds_and_rejects_empty_oversized_or_nul() {
                let prompt = PromptText::try_new("Execute Job 2".to_owned()).expect("ok");
                assert_eq!(
                    serde_json::from_str::<PromptText>("\"Execute Job 2\"").ok(),
                    Some(prompt)
                );

                let below_max = format!("\"{}\"", "a".repeat(EXPECTED_MAX_PROMPT_BYTES - 1));
                assert_eq!(
                    serde_json::from_str::<PromptText>(&below_max).ok().map(|p| p.as_str().len()),
                    Some(EXPECTED_MAX_PROMPT_BYTES - 1)
                );
                let exact_max = format!("\"{}\"", "a".repeat(EXPECTED_MAX_PROMPT_BYTES));
                assert_eq!(
                    serde_json::from_str::<PromptText>(&exact_max).ok().map(|p| p.as_str().len()),
                    Some(EXPECTED_MAX_PROMPT_BYTES)
                );
                let exact_utf8 = format!("\"{}é\"", "a".repeat(EXPECTED_MAX_PROMPT_BYTES - 2));
                assert_eq!(
                    serde_json::from_str::<PromptText>(&exact_utf8).ok().map(|p| p.as_str().len()),
                    Some(EXPECTED_MAX_PROMPT_BYTES)
                );
                let over_utf8 = format!("\"{}€\"", "a".repeat(EXPECTED_MAX_PROMPT_BYTES - 2));
                assert!(serde_json::from_str::<PromptText>(&over_utf8).is_err());

                assert!(serde_json::from_str::<PromptText>("\"\"").is_err());
                assert!(serde_json::from_str::<PromptText>("123").is_err());
                let too_large = format!("\"{}\"", "a".repeat(EXPECTED_MAX_PROMPT_BYTES + 1));
                assert!(serde_json::from_str::<PromptText>(&too_large).is_err());

                let nul_err =
                    serde_json::from_str::<PromptText>(r#""canary-left\u0000canary-right""#)
                        .expect_err("JSON NUL escape must fail closed");
                assert!(nul_err.to_string().contains("NUL byte at byte offset 11"), "{nul_err}");
                assert!(!nul_err.to_string().contains("canary-left"), "{nul_err}");
                assert!(!nul_err.to_string().contains("canary-right"), "{nul_err}");
            }
        }
    }

    mod json_schema {
        use super::*;

        mod inline_schema {
            use super::*;

            #[test]
            fn marks_prompt_text_schema_inline() {
                assert!(PromptText::inline_schema());
            }
        }

        mod schema_name {
            use super::*;

            #[test]
            fn reports_canonical_schema_name() {
                assert_eq!(PromptText::schema_name(), "PromptText");
            }
        }

        mod schema_id {
            use super::*;

            #[test]
            fn reports_canonical_schema_id() {
                assert_eq!(PromptText::schema_id(), "symbiote_provider_contract::PromptText");
            }
        }

        #[expect(
            clippy::module_inception,
            reason = "RTI owner module for schemars::JsonSchema::json_schema"
        )]
        mod json_schema {
            use super::*;

            #[test]
            fn declares_exact_length_bounds_and_nul_exclusion_pattern() {
                let mut generator = schemars::SchemaGenerator::default();
                let schema = PromptText::json_schema(&mut generator);
                assert_eq!(
                    schema,
                    schemars::json_schema!({
                        "type": "string",
                        "minLength": 1,
                        "maxLength": EXPECTED_MAX_PROMPT_BYTES,
                        "pattern": "^[^\\u0000]*$"
                    })
                );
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
