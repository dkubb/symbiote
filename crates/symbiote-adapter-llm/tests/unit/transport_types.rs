use core::borrow::Borrow;
use core::str::FromStr;

use schemars::JsonSchema as _;
use symbiote_adapter_llm::{HttpBody, HttpBodyError, HttpHeaderName, HttpHeaderPlainValue};

const MAX_HTTP_BODY_BYTES: usize = 1_048_576;

mod http_header_name {
    use super::*;

    mod as_str {
        use super::*;

        #[test]
        fn returns_canonical_and_custom_nul_free_header_names() {
            assert_eq!(HttpHeaderName::CONTENT_TYPE.as_str(), "Content-Type");
            assert_eq!(HttpHeaderName::AUTHORIZATION.as_str(), "Authorization");
            assert_eq!(HttpHeaderName::X_GOOG_API_KEY.as_str(), "x-goog-api-key");
            assert_eq!(
                HttpHeaderName::try_new("X-Trace-Id").as_ref().map(HttpHeaderName::as_str),
                Ok("X-Trace-Id")
            );
        }
    }
}

mod http_header_plain_value {
    use super::*;

    mod as_str {
        use super::*;

        #[test]
        fn returns_canonical_and_custom_nul_free_header_values() {
            assert_eq!(HttpHeaderPlainValue::APPLICATION_JSON.as_str(), "application/json");
            assert_eq!(
                HttpHeaderPlainValue::try_new("text/plain")
                    .as_ref()
                    .map(HttpHeaderPlainValue::as_str),
                Ok("text/plain")
            );
        }
    }
}

mod first_http_nul_byte {
    use super::*;

    #[test]
    fn returns_first_nul_offset_or_none_via_http_body() {
        assert!(HttpBody::try_new(r#"{"ok":true}"#.to_owned()).is_ok());
        assert_eq!(
            HttpBody::try_new("\0".to_owned()),
            Err(HttpBodyError::EmbeddedNul { byte_offset: 0 })
        );
        assert_eq!(
            HttpBody::try_new("ab\0cd\0".to_owned()),
            Err(HttpBodyError::EmbeddedNul { byte_offset: 2 })
        );
        assert_eq!(
            HttpBody::try_new("é\0x".to_owned()),
            Err(HttpBodyError::EmbeddedNul { byte_offset: 2 })
        );
    }
}

mod http_body {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn accepts_valid_non_empty_nul_free_json_bodies_at_exact_boundaries() {
            let body = HttpBody::try_new(r#"{"input":"hello \"world\"\nline2"}"#.to_owned());
            assert_eq!(
                body.as_ref().map(HttpBody::as_str),
                Ok(r#"{"input":"hello \"world\"\nline2"}"#)
            );

            let at_minus_one = HttpBody::try_new("a".repeat(MAX_HTTP_BODY_BYTES - 1));
            assert_eq!(
                at_minus_one.as_ref().map(|value| value.as_str().len()),
                Ok(MAX_HTTP_BODY_BYTES - 1)
            );

            let at_max = HttpBody::try_new("a".repeat(MAX_HTTP_BODY_BYTES));
            assert_eq!(at_max.as_ref().map(|value| value.as_str().len()), Ok(MAX_HTTP_BODY_BYTES));

            let multibyte_at_max = format!("{}é", "a".repeat(MAX_HTTP_BODY_BYTES - 2));
            assert_eq!(
                HttpBody::try_new(multibyte_at_max).map(|value| value.as_str().len()),
                Ok(MAX_HTTP_BODY_BYTES)
            );
        }

        #[test]
        fn rejects_empty_and_oversized_bodies_before_nul_scan() {
            assert_eq!(
                HttpBody::try_new(String::new()),
                Err(HttpBodyError::ByteLen { actual: 0, max: MAX_HTTP_BODY_BYTES })
            );

            let mut oversized_with_nul = "x".repeat(MAX_HTTP_BODY_BYTES);
            oversized_with_nul.push('\0');
            assert_eq!(
                HttpBody::try_new(oversized_with_nul),
                Err(HttpBodyError::ByteLen {
                    actual: MAX_HTTP_BODY_BYTES + 1,
                    max: MAX_HTTP_BODY_BYTES,
                })
            );

            let multibyte_over = format!("{}€", "a".repeat(MAX_HTTP_BODY_BYTES - 2));
            assert_eq!(
                HttpBody::try_new(multibyte_over),
                Err(HttpBodyError::ByteLen {
                    actual: MAX_HTTP_BODY_BYTES + 1,
                    max: MAX_HTTP_BODY_BYTES,
                })
            );
        }

        #[test]
        fn rejects_embedded_nul_at_first_utf8_byte_offset_without_echoing_body() {
            assert_eq!(
                HttpBody::try_new("\0leading".to_owned()),
                Err(HttpBodyError::EmbeddedNul { byte_offset: 0 })
            );
            assert_eq!(
                HttpBody::try_new("secret-body\0tail\0second".to_owned()),
                Err(HttpBodyError::EmbeddedNul { byte_offset: 11 })
            );
            assert_eq!(
                HttpBody::try_new("é\0tail".to_owned()),
                Err(HttpBodyError::EmbeddedNul { byte_offset: 2 })
            );
            let err = HttpBody::try_new("pref-secret-body\0suff-secret-tail".to_owned());
            assert!(err.is_err());
            if let Err(err) = err {
                let message = err.to_string();
                assert!(message.contains("16"));
                assert!(!message.contains("pref-secret-body"));
                assert!(!message.contains("suff-secret-tail"));
            }
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn returns_underlying_slice() {
            let body = HttpBody::try_new(r#"{"k":"v"}"#.to_owned());
            assert_eq!(body.as_ref().map(HttpBody::as_str), Ok(r#"{"k":"v"}"#));
        }
    }

    mod as_inner {
        use super::*;

        #[test]
        fn borrows_underlying_owned_string() {
            let body = HttpBody::try_new(r#"{"inner":1}"#.to_owned());
            assert_eq!(body.as_ref().map(|value| value.as_inner().as_str()), Ok(r#"{"inner":1}"#));
        }
    }

    mod into_inner {
        use super::*;

        #[test]
        fn returns_owned_string() {
            let body = HttpBody::try_new(r#"{"k":"v"}"#.to_owned());
            assert_eq!(body.map(HttpBody::into_inner), Ok(r#"{"k":"v"}"#.to_owned()));
        }
    }

    mod clone {
        use super::*;

        #[test]
        fn clones_equal_body() {
            let body = HttpBody::try_new(r#"{"cloned":true}"#.to_owned());
            assert!(body.is_ok());
            if let Ok(body) = body {
                let cloned = body.clone();
                assert_eq!(cloned, body);
                assert_eq!(cloned.as_str(), r#"{"cloned":true}"#);
            }
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn borrows_as_str_slice() {
                let body = HttpBody::try_new(r#"{"ref":1}"#.to_owned());
                assert!(body.is_ok());
                if let Ok(body) = body {
                    let borrowed: &str = body.as_ref();
                    assert_eq!(borrowed, r#"{"ref":1}"#);
                }
            }
        }
    }

    mod borrow {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn borrows_as_str_slice() {
                let body = HttpBody::try_new(r#"{"borrow":1}"#.to_owned());
                assert!(body.is_ok());
                if let Ok(body) = body {
                    let borrowed: &str = body.borrow();
                    assert_eq!(borrowed, r#"{"borrow":1}"#);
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

                #[test]
                fn displays_underlying_body_text() {
                    let body = HttpBody::try_new(r#"{"display":true}"#.to_owned());
                    assert_eq!(
                        body.map(|value| value.to_string()),
                        Ok(r#"{"display":true}"#.to_owned())
                    );
                }
            }
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn parses_valid_bodies_and_rejects_empty_oversized_and_nul() {
            assert_eq!(HttpBody::from_str("{}").as_ref().map(HttpBody::as_str), Ok("{}"));
            assert_eq!(
                HttpBody::from_str(""),
                Err(HttpBodyError::ByteLen { actual: 0, max: MAX_HTTP_BODY_BYTES })
            );
            assert_eq!(
                HttpBody::from_str(&"a".repeat(MAX_HTTP_BODY_BYTES - 1))
                    .map(|body| body.as_str().len()),
                Ok(MAX_HTTP_BODY_BYTES - 1)
            );
            assert_eq!(
                HttpBody::from_str(&"a".repeat(MAX_HTTP_BODY_BYTES))
                    .map(|body| body.as_str().len()),
                Ok(MAX_HTTP_BODY_BYTES)
            );
            assert_eq!(
                HttpBody::from_str(&"x".repeat(MAX_HTTP_BODY_BYTES + 1)),
                Err(HttpBodyError::ByteLen {
                    actual: MAX_HTTP_BODY_BYTES + 1,
                    max: MAX_HTTP_BODY_BYTES,
                })
            );
            let multibyte_max = format!("{}é", "a".repeat(MAX_HTTP_BODY_BYTES - 2));
            let multibyte_over = format!("{}€", "a".repeat(MAX_HTTP_BODY_BYTES - 2));
            assert_eq!(multibyte_max.len(), MAX_HTTP_BODY_BYTES);
            assert_eq!(multibyte_over.len(), MAX_HTTP_BODY_BYTES + 1);
            assert_eq!(
                HttpBody::from_str(&multibyte_max).map(|body| body.as_str().len()),
                Ok(MAX_HTTP_BODY_BYTES)
            );
            assert_eq!(
                HttpBody::from_str(&multibyte_over),
                Err(HttpBodyError::ByteLen {
                    actual: MAX_HTTP_BODY_BYTES + 1,
                    max: MAX_HTTP_BODY_BYTES,
                })
            );
            assert_eq!(
                HttpBody::from_str("abc\0def"),
                Err(HttpBodyError::EmbeddedNul { byte_offset: 3 })
            );
            assert_eq!(
                HttpBody::from_str("é\0tail"),
                Err(HttpBodyError::EmbeddedNul { byte_offset: 2 })
            );
        }
    }

    mod try_from {
        use super::*;

        mod string {
            use super::*;

            #[test]
            fn delegates_to_try_new() {
                assert_eq!(
                    HttpBody::try_from(r#"{"owned":true}"#.to_owned())
                        .as_ref()
                        .map(HttpBody::as_str),
                    Ok(r#"{"owned":true}"#)
                );
                assert_eq!(
                    HttpBody::try_from("a\0b".to_owned()),
                    Err(HttpBodyError::EmbeddedNul { byte_offset: 1 })
                );
            }
        }

        mod str {
            use super::*;

            #[test]
            fn delegates_to_try_from_borrowed() {
                assert_eq!(
                    HttpBody::try_from(r#"{"borrowed":true}"#).as_ref().map(HttpBody::as_str),
                    Ok(r#"{"borrowed":true}"#)
                );
                let max_str = format!("{}é", "b".repeat(MAX_HTTP_BODY_BYTES - 2));
                let over_str = format!("{}€", "b".repeat(MAX_HTTP_BODY_BYTES - 2));
                assert_eq!(
                    HttpBody::try_from(max_str.as_str()).map(|body| body.as_str().len()),
                    Ok(MAX_HTTP_BODY_BYTES)
                );
                assert_eq!(
                    HttpBody::try_from(over_str.as_str()),
                    Err(HttpBodyError::ByteLen {
                        actual: MAX_HTTP_BODY_BYTES + 1,
                        max: MAX_HTTP_BODY_BYTES,
                    })
                );
                assert_eq!(
                    HttpBody::try_from(""),
                    Err(HttpBodyError::ByteLen { actual: 0, max: MAX_HTTP_BODY_BYTES })
                );
                assert_eq!(
                    HttpBody::try_from("a\0b"),
                    Err(HttpBodyError::EmbeddedNul { byte_offset: 1 })
                );
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            #[test]
            fn serializes_as_transparent_json_string() {
                let body = HttpBody::try_new(r#"{"ok":true}"#.to_owned());
                assert!(body.is_ok());
                if let Ok(body) = body {
                    assert_eq!(
                        serde_json::to_string(&body).ok(),
                        Some("\"{\\\"ok\\\":true}\"".to_owned())
                    );
                }
            }
        }

        mod deserialize {
            use super::*;

            #[test]
            fn accepts_valid_json_string_at_bounds_and_rejects_empty_oversized_and_nul() {
                assert_eq!(
                    serde_json::from_str::<HttpBody>("\"{}\"").ok().map(HttpBody::into_inner),
                    Some("{}".to_owned())
                );
                assert!(serde_json::from_str::<HttpBody>("\"\"").is_err());
                assert!(serde_json::from_str::<HttpBody>("123").is_err());

                let exact_minus_one = format!("\"{}\"", "z".repeat(MAX_HTTP_BODY_BYTES - 1));
                let exact_max = format!("\"{}\"", "z".repeat(MAX_HTTP_BODY_BYTES));
                let multibyte_max = format!("\"{}é\"", "z".repeat(MAX_HTTP_BODY_BYTES - 2));
                let multibyte_over = format!("\"{}€\"", "z".repeat(MAX_HTTP_BODY_BYTES - 2));
                let exact_plus_one = format!("\"{}\"", "z".repeat(MAX_HTTP_BODY_BYTES + 1));

                assert_eq!(
                    serde_json::from_str::<HttpBody>(&exact_minus_one)
                        .ok()
                        .map(|body| body.as_str().len()),
                    Some(MAX_HTTP_BODY_BYTES - 1)
                );
                assert_eq!(
                    serde_json::from_str::<HttpBody>(&exact_max)
                        .ok()
                        .map(|body| body.as_str().len()),
                    Some(MAX_HTTP_BODY_BYTES)
                );
                assert_eq!(
                    serde_json::from_str::<HttpBody>(&multibyte_max)
                        .ok()
                        .map(|body| body.as_str().len()),
                    Some(MAX_HTTP_BODY_BYTES)
                );
                assert!(serde_json::from_str::<HttpBody>(&multibyte_over).is_err());
                assert!(serde_json::from_str::<HttpBody>(&exact_plus_one).is_err());

                let nul_err =
                    serde_json::from_str::<HttpBody>("\"pref-secret-json\\u0000suff-secret-tail\"");
                assert!(nul_err.is_err());
                if let Err(err) = nul_err {
                    let message = err.to_string();
                    assert!(message.contains("16"));
                    assert!(!message.contains("pref-secret-json"));
                    assert!(!message.contains("suff-secret-tail"));
                }
            }
        }
    }

    mod json_schema {
        use super::*;

        #[test]
        fn emits_bounded_nul_excluding_string_schema() {
            assert!(HttpBody::inline_schema());
            assert_eq!(HttpBody::schema_name().as_ref(), "HttpBody");
            assert_eq!(HttpBody::schema_id().as_ref(), "symbiote_adapter_llm::HttpBody");

            let schema = schemars::schema_for!(HttpBody);
            let obj = schema.as_object();
            assert_eq!(
                obj.and_then(|map| map.get("type")).and_then(serde_json::Value::as_str),
                Some("string")
            );
            assert_eq!(
                obj.and_then(|map| map.get("minLength")).and_then(serde_json::Value::as_u64),
                Some(1)
            );
            assert_eq!(
                obj.and_then(|map| map.get("maxLength")).and_then(serde_json::Value::as_u64),
                Some(MAX_HTTP_BODY_BYTES as u64)
            );
            assert_eq!(
                obj.and_then(|map| map.get("pattern")).and_then(serde_json::Value::as_str),
                Some("^[^\\u0000]*$")
            );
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

                #[test]
                fn formats_byte_len_and_embedded_nul_without_echoing_payload() {
                    let byte_len = HttpBodyError::ByteLen { actual: 0, max: MAX_HTTP_BODY_BYTES };
                    assert_eq!(
                        byte_len.to_string(),
                        "HTTP request body byte length 0 is outside 1..=1048576"
                    );
                    let dyn_len: &dyn core::error::Error = &byte_len;
                    assert!(dyn_len.source().is_none());

                    let nul_err = HttpBodyError::EmbeddedNul { byte_offset: 7 };
                    assert_eq!(
                        nul_err.to_string(),
                        "HTTP request body contains a NUL byte at byte offset 7"
                    );
                    let dyn_nul: &dyn core::error::Error = &nul_err;
                    assert!(dyn_nul.source().is_none());
                }
            }
        }
    }
}
