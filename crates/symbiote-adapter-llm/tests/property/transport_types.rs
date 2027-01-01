use core::borrow::Borrow as _;
use core::str::FromStr;

use proptest::prelude::*;
use schemars::JsonSchema as _;
use symbiote_adapter_llm::{HttpBody, HttpBodyError, HttpHeaderName, HttpHeaderPlainValue};

const MAX_HTTP_BODY_BYTES: usize = 1_048_576;

mod http_header_name {
    use super::*;

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_canonical_and_custom_nul_free_header_names(
                custom in "[A-Za-z0-9_-]{1,32}",
            ) {
                prop_assert_eq!(HttpHeaderName::CONTENT_TYPE.as_str(), "Content-Type");
                prop_assert_eq!(HttpHeaderName::AUTHORIZATION.as_str(), "Authorization");
                prop_assert_eq!(HttpHeaderName::X_GOOG_API_KEY.as_str(), "x-goog-api-key");
                let name = HttpHeaderName::try_new(custom.clone())
                    .map_err(|err| TestCaseError::fail(format!("header name failed: {err}")))?;
                prop_assert_eq!(name.as_str(), custom.as_str());
                prop_assert!(!name.as_str().contains('\0'));
            }
        }
    }
}

mod http_header_plain_value {
    use super::*;

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_canonical_and_custom_nul_free_header_values(
                custom in "[A-Za-z0-9/_.,:;=-]{1,32}",
            ) {
                prop_assert_eq!(HttpHeaderPlainValue::APPLICATION_JSON.as_str(), "application/json");
                let value = HttpHeaderPlainValue::try_new(custom.clone())
                    .map_err(|err| TestCaseError::fail(format!("header value failed: {err}")))?;
                prop_assert_eq!(value.as_str(), custom.as_str());
                prop_assert!(!value.as_str().contains('\0'));
            }
        }
    }
}

mod first_http_nul_byte {
    use super::*;

    proptest! {
        #[test]
        fn finds_exact_first_nul_offset_or_none_via_http_body(
            prefix in "[a-zA-Z0-9é€\"\\\\\\n\\r\\t]{0,24}",
            suffix in "[a-zA-Z0-9\\x00]{0,16}",
        ) {
            if !prefix.is_empty() {
                prop_assert!(HttpBody::try_new(prefix.clone()).is_ok());
            }
            let combined = format!("{prefix}\0{suffix}");
            prop_assert_eq!(
                HttpBody::try_new(combined),
                Err(HttpBodyError::EmbeddedNul { byte_offset: prefix.len() })
            );
        }
    }
}

mod http_body {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn accepts_non_empty_nul_free_and_rejects_nul_without_echoing_canaries(
                prefix in "[a-zA-Z0-9é€_-]{1,20}",
                suffix in "[a-zA-Z0-9_-]{1,16}",
            ) {
                prop_assert_eq!(
                    HttpBody::try_new(String::new()),
                    Err(HttpBodyError::ByteLen { actual: 0, max: MAX_HTTP_BODY_BYTES })
                );

                let prefix_canary = format!("pref-{prefix}-guard");
                let suffix_canary = format!("suff-{suffix}-guard");
                let valid = format!("{{{prefix_canary}:{suffix_canary}}}");
                let parsed = HttpBody::try_new(valid.clone());
                prop_assert_eq!(parsed.as_ref().map(HttpBody::as_str), Ok(valid.as_str()));

                let with_nul = format!("{prefix_canary}\0{suffix_canary}");
                let rejected = HttpBody::try_new(with_nul);
                prop_assert_eq!(
                    rejected.as_ref().err().copied(),
                    Some(HttpBodyError::EmbeddedNul { byte_offset: prefix_canary.len() })
                );
                let Err(err) = rejected else {
                    return Err(TestCaseError::fail("expected embedded NUL rejection"));
                };
                let message = err.to_string();
                let offset_str = prefix_canary.len().to_string();
                prop_assert!(message.contains(&offset_str));
                prop_assert!(!message.contains(&prefix_canary));
                prop_assert!(!message.contains(&suffix_canary));
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_validated_text(raw in "[a-zA-Z0-9{}:\", _\\n\\r\\t\\\\é]{1,32}") {
                let parsed = HttpBody::try_new(raw.clone());
                prop_assert_eq!(parsed.as_ref().map(HttpBody::as_str), Ok(raw.as_str()));
            }
        }
    }

    mod as_inner {
        use super::*;

        proptest! {
            #[test]
            fn borrows_exact_validated_string(raw in "[a-zA-Z0-9{}:\", _\\n\\r\\t\\\\é]{1,32}") {
                let body = HttpBody::try_new(raw.clone())
                    .map_err(|err| TestCaseError::fail(format!("valid body failed: {err}")))?;
                prop_assert_eq!(body.as_inner().as_str(), raw.as_str());
            }
        }
    }

    mod into_inner {
        use super::*;

        proptest! {
            #[test]
            fn recovers_exact_validated_string(raw in "[a-zA-Z0-9{}:\", _\\n\\r\\t\\\\é]{1,32}") {
                let parsed = HttpBody::try_new(raw.clone());
                prop_assert_eq!(parsed.map(HttpBody::into_inner), Ok(raw));
            }
        }
    }

    mod clone {
        use super::*;

        proptest! {
            #[test]
            fn clones_equal_body(raw in "[a-zA-Z0-9{}:\", _-]{1,32}") {
                let body = HttpBody::try_new(raw.clone())
                    .map_err(|err| TestCaseError::fail(format!("valid body failed: {err}")))?;
                let cloned = body.clone();
                prop_assert_eq!(cloned.as_str(), raw.as_str());
                prop_assert_eq!(cloned, body);
            }
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn matches_as_str(raw in "[a-zA-Z0-9{}:\", _-]{1,32}") {
                    let body = HttpBody::try_new(raw.clone())
                        .map_err(|err| TestCaseError::fail(format!("valid body failed: {err}")))?;
                    let borrowed: &str = body.as_ref();
                    prop_assert_eq!(borrowed, raw.as_str());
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
                fn matches_as_str(raw in "[a-zA-Z0-9{}:\", _-]{1,32}") {
                    let body = HttpBody::try_new(raw.clone())
                        .map_err(|err| TestCaseError::fail(format!("valid body failed: {err}")))?;
                    let borrowed: &str = body.borrow();
                    prop_assert_eq!(borrowed, raw.as_str());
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
                    fn displays_exact_body_text(raw in "[a-zA-Z0-9{}:\", _-]{1,32}") {
                        let body = HttpBody::try_new(raw.clone())
                            .map_err(|err| TestCaseError::fail(format!("valid body failed: {err}")))?;
                        let rendered = format!("{body}");
                        prop_assert_eq!(rendered, raw);
                    }
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn matches_try_new_for_valid_and_nul_inputs(
                prefix in "[a-zA-Z0-9{}:\", _-]{0,16}",
                suffix in "[a-zA-Z0-9{}:\", _-]{0,16}",
            ) {
                let valid = format!("{{{prefix}{suffix}}}");
                prop_assert_eq!(HttpBody::from_str(&valid), HttpBody::try_new(valid.clone()));

                let with_nul = format!("{prefix}\0{suffix}");
                prop_assert_eq!(
                    HttpBody::from_str(&with_nul),
                    Err(HttpBodyError::EmbeddedNul { byte_offset: prefix.len() })
                );
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn enforces_exact_upper_bound_with_ascii_and_multibyte_tail(
                delta in -1isize..=1isize,
                multibyte in any::<bool>(),
                tail_char in prop_oneof![Just('a'), Just('x'), Just('z')],
            ) {
                let target_len = MAX_HTTP_BODY_BYTES.saturating_add_signed(delta);
                let raw = if multibyte {
                    let tail = "€";
                    let mut buf = String::with_capacity(target_len);
                    for _ in 0..(target_len - tail.len()) {
                        buf.push(tail_char);
                    }
                    buf.push_str(tail);
                    buf
                } else {
                    let mut buf = String::with_capacity(target_len);
                    for _ in 0..target_len {
                        buf.push(tail_char);
                    }
                    buf
                };
                prop_assert_eq!(raw.len(), target_len);

                if delta <= 0 {
                    let from_str = HttpBody::from_str(&raw);
                    let try_from_ref = HttpBody::try_from(raw.as_str());
                    let try_new = HttpBody::try_new(raw.clone());
                    prop_assert_eq!(from_str.as_ref().map(|b| b.as_str().len()), Ok(target_len));
                    prop_assert_eq!(try_from_ref.as_ref().map(|b| b.as_str().len()), Ok(target_len));
                    prop_assert_eq!(try_new.as_ref().map(|b| b.as_str().len()), Ok(target_len));
                } else {
                    let expected_err =
                        HttpBodyError::ByteLen { actual: target_len, max: MAX_HTTP_BODY_BYTES };
                    prop_assert_eq!(HttpBody::from_str(&raw), Err(expected_err));
                    prop_assert_eq!(HttpBody::try_from(raw.as_str()), Err(expected_err));
                    prop_assert_eq!(HttpBody::try_new(raw), Err(expected_err));
                }
            }
        }
    }

    mod try_from {
        use super::*;

        mod string {
            use super::*;

            proptest! {
                #[test]
                fn matches_try_new(raw in "[a-zA-Z0-9{}:\", _-]{1,32}") {
                    prop_assert_eq!(HttpBody::try_from(raw.clone()), HttpBody::try_new(raw));
                }
            }
        }

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn matches_from_str_and_rejects_nul_without_echoing_canaries(
                    prefix in "[a-zA-Z0-9é€_-]{1,16}",
                    suffix in "[a-zA-Z0-9_-]{1,16}",
                ) {
                    let valid = format!("{prefix}-{suffix}");
                    prop_assert_eq!(HttpBody::try_from(valid.as_str()), HttpBody::from_str(&valid));
                    prop_assert_eq!(
                        HttpBody::try_from(""),
                        Err(HttpBodyError::ByteLen { actual: 0, max: MAX_HTTP_BODY_BYTES })
                    );
                    let prefix_canary = format!("bpref-{prefix}-guard");
                    let suffix_canary = format!("bsuff-{suffix}-guard");
                    let with_nul = format!("{prefix_canary}\0{suffix_canary}");
                    let rejected = HttpBody::try_from(with_nul.as_str());
                    prop_assert_eq!(
                        rejected.as_ref().err().copied(),
                        Some(HttpBodyError::EmbeddedNul { byte_offset: prefix_canary.len() })
                    );
                    let Err(err) = rejected else {
                        return Err(TestCaseError::fail("expected embedded NUL rejection"));
                    };
                    let message = err.to_string();
                    let offset_str = prefix_canary.len().to_string();
                    prop_assert!(message.contains(&offset_str));
                    prop_assert!(!message.contains(&prefix_canary));
                    prop_assert!(!message.contains(&suffix_canary));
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
                fn serializes_identically_to_raw_string(raw in "[a-zA-Z0-9{}:\", _-]{1,32}") {
                    let body = HttpBody::try_new(raw.clone())
                        .map_err(|err| TestCaseError::fail(format!("valid body failed: {err}")))?;
                    prop_assert_eq!(
                        serde_json::to_string(&body).ok(),
                        serde_json::to_string(&raw).ok()
                    );
                }
            }
        }

        mod deserialize {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_valid_and_rejects_nul_without_echoing_canaries(
                    prefix in "[a-zA-Z0-9é€_-]{1,16}",
                    suffix in "[a-zA-Z0-9_-]{1,16}",
                ) {
                    let prefix_canary = format!("jpref-{prefix}-guard");
                    let suffix_canary = format!("jsuff-{suffix}-guard");
                    let valid = format!("{prefix_canary}-{suffix_canary}");
                    let encoded = serde_json::to_string(&valid)
                        .map_err(|err| TestCaseError::fail(format!("json encode failed: {err}")))?;
                    let decoded = serde_json::from_str::<HttpBody>(&encoded)
                        .map_err(|err| TestCaseError::fail(format!("json decode failed: {err}")))?;
                    prop_assert_eq!(decoded.into_inner(), valid);

                    prop_assert!(serde_json::from_str::<HttpBody>("123").is_err());
                    prop_assert!(serde_json::from_str::<HttpBody>("\"\"").is_err());

                    let nul_json = format!("\"{prefix_canary}\\u0000{suffix_canary}\"");
                    let rejected = serde_json::from_str::<HttpBody>(&nul_json);
                    let Err(err) = rejected else {
                        return Err(TestCaseError::fail("expected serde embedded NUL rejection"));
                    };
                    let message = err.to_string();
                    let offset_str = prefix_canary.len().to_string();
                    prop_assert!(message.contains(&offset_str));
                    prop_assert!(!message.contains(&prefix_canary));
                    prop_assert!(!message.contains(&suffix_canary));
                }
            }

            proptest! {
                #![proptest_config(ProptestConfig::with_cases(12))]

                #[test]
                fn enforces_exact_serde_upper_bound_with_ascii_and_multibyte_tail(
                    delta in -1isize..=1isize,
                    multibyte in any::<bool>(),
                ) {
                    let target_len = MAX_HTTP_BODY_BYTES.saturating_add_signed(delta);
                    let mut json = String::with_capacity(target_len + 2);
                    json.push('"');
                    if multibyte {
                        let tail = "€";
                        for _ in 0..(target_len - tail.len()) {
                            json.push('q');
                        }
                        json.push_str(tail);
                    } else {
                        for _ in 0..target_len {
                            json.push('q');
                        }
                    }
                    json.push('"');

                    let decoded = serde_json::from_str::<HttpBody>(&json);
                    if delta <= 0 {
                        let body = decoded.map_err(|err| {
                            TestCaseError::fail(format!("bounded serde body failed: {err}"))
                        })?;
                        prop_assert_eq!(body.as_str().len(), target_len);
                    } else {
                        prop_assert!(decoded.is_err());
                    }
                }
            }
        }
    }

    mod json_schema {
        use super::*;

        proptest! {
            #[test]
            fn emits_exact_bounded_nul_excluding_schema(_seed in 0u8..=4u8) {
                prop_assert!(HttpBody::inline_schema());
                let schema_name = HttpBody::schema_name();
                let schema_id = HttpBody::schema_id();
                prop_assert_eq!(schema_name.as_ref(), "HttpBody");
                prop_assert_eq!(schema_id.as_ref(), "symbiote_adapter_llm::HttpBody");

                let schema = schemars::schema_for!(HttpBody);
                let obj = schema.as_object();
                prop_assert_eq!(
                    obj.and_then(|map| map.get("type")).and_then(serde_json::Value::as_str),
                    Some("string")
                );
                prop_assert_eq!(
                    obj.and_then(|map| map.get("minLength")).and_then(serde_json::Value::as_u64),
                    Some(1)
                );
                prop_assert_eq!(
                    obj.and_then(|map| map.get("maxLength")).and_then(serde_json::Value::as_u64),
                    Some(MAX_HTTP_BODY_BYTES as u64)
                );
                prop_assert_eq!(
                    obj.and_then(|map| map.get("pattern")).and_then(serde_json::Value::as_str),
                    Some("^[^\\u0000]*$")
                );
            }
        }
    }
}

mod http_body_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                proptest! {
                    #[test]
                    fn renders_non_empty_messages_for_both_variants(
                        actual in 0usize..=2_000_000,
                        byte_offset in 0usize..=1_048_575,
                    ) {
                        let len_msg =
                            HttpBodyError::ByteLen { actual, max: MAX_HTTP_BODY_BYTES }.to_string();
                        let actual_str = actual.to_string();
                        prop_assert!(len_msg.contains(&actual_str));

                        let nul_msg = HttpBodyError::EmbeddedNul { byte_offset }.to_string();
                        let offset_str = byte_offset.to_string();
                        prop_assert!(nul_msg.contains(&offset_str));
                    }
                }
            }
        }
    }
}
