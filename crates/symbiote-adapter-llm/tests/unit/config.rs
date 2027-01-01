use core::borrow::Borrow;
use core::num::NonZeroU16;
use core::str::FromStr;

use schemars::JsonSchema as _;
use verin::Predicate;

use super::{
    BearerToken, DEFAULT_TIMEOUT_SECS, EndpointUrl, EndpointUrlError, GeminiApiKey,
    GeminiCachedContentError, GeminiCachedContentName, GeminiCachedContentPredicate, GeminiConfig,
    GeminiConfigError, HttpScheme, HttpSchemeError, MAX_TIMEOUT_SECS, ModelName,
    OpenResponsesConfig, PromptCacheKey, SystemInstructions, TimeoutSecs, timeout_secs_from_u16,
    timeout_secs_saturating_from_u16,
};
use crate::accounting::{
    MicrosPerMillionTokens, TokenPricing, ToolDefinition, ToolDefinitions, ToolDescription,
    ToolName,
};

mod bearer_token {
    use super::*;

    #[test]
    fn validates_redacts_debug_and_rejects_control_characters() {
        let token = BearerToken::try_new("  sk-secret-token-123  ");
        assert_eq!(token.as_ref().map(BearerToken::expose_secret), Ok("sk-secret-token-123"));
        assert_eq!(
            BearerToken::from_str("sk-abc").as_ref().map(BearerToken::expose_secret),
            Ok("sk-abc")
        );
        assert_eq!(
            BearerToken::try_from("sk-xyz").as_ref().map(BearerToken::expose_secret),
            Ok("sk-xyz")
        );
        if let Ok(tok) = &token {
            let debug = format!("{tok:?}");
            assert_eq!(debug, "BearerToken(<redacted>)");
            assert!(!debug.contains("sk-secret-token-123"));
            let inner_debug = format!("{:?}", tok.0);
            assert_eq!(inner_debug, "ValidBearerToken(<redacted>)");
            assert!(!inner_debug.contains("sk-secret-token-123"));
        }

        for bad in [
            String::new(),
            "   ".to_owned(),
            "sk-part1\r\nX-Injected: 1".to_owned(),
            "a".repeat(4097),
        ] {
            let err = BearerToken::try_new(bad);
            assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(e) = err {
                let dyn_err: &dyn core::error::Error = &e;
                assert_eq!(dyn_err.to_string(), e.to_string());
            }
        }

        assert_eq!(
            serde_json::from_str::<BearerToken>("\"sk-json\"")
                .ok()
                .as_ref()
                .map(BearerToken::expose_secret),
            Some("sk-json")
        );
        assert!(serde_json::from_str::<BearerToken>("\"bad\\nline\"").is_err());
        assert!(serde_json::from_str::<BearerToken>("123").is_err());
    }

    mod expose_secret {
        use super::*;

        #[test]
        fn returns_exact_trimmed_printable_ascii_token() {
            let token = BearerToken::try_new("  sk-live-secret-42  ").expect("token");
            assert_eq!(token.expose_secret(), "sk-live-secret-42");
            assert!(token.expose_secret().bytes().all(|b| (0x20..=0x7e).contains(&b)));
        }
    }
}

mod system_instructions {
    use super::*;

    #[test]
    fn trims_and_enforces_non_empty_upper_bound() {
        let ok = SystemInstructions::try_new("  Return strict JSON.  ".to_owned());
        assert_eq!(ok.as_ref().map(SystemInstructions::as_str), Ok("Return strict JSON."));
        assert!(SystemInstructions::try_new(String::new()).is_err());
        assert!(SystemInstructions::try_new("   ".to_owned()).is_err());
        assert!(SystemInstructions::try_new("a".repeat(32_769)).is_err());
        assert!(serde_json::from_str::<SystemInstructions>("\"Return strict JSON.\"").is_ok());
        assert!(serde_json::from_str::<SystemInstructions>("123").is_err());
        assert!(schemars::schema_for!(SystemInstructions).as_object().is_some());
    }
}

mod http_scheme_error {
    use super::*;

    #[test]
    fn displays_all_variants() {
        let variants = [
            HttpSchemeError::UnsupportedScheme,
            HttpSchemeError::MissingHost,
            HttpSchemeError::InvalidHost,
            HttpSchemeError::InvalidPort,
            HttpSchemeError::ContainsFragment,
            HttpSchemeError::ContainsWhitespace,
        ];
        for err in variants {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }
}

mod http_scheme {
    use super::*;

    mod predicate {
        use super::*;

        mod check {
            use super::*;

            #[test]
            fn accepts_http_and_https_hosts_and_rejects_invalid_schemes_or_whitespace() {
                assert_eq!(HttpScheme::check("http://127.0.0.1:8080"), Ok(()));
                assert_eq!(HttpScheme::check("https://api.example.com/v1"), Ok(()));
                assert_eq!(HttpScheme::check("https://my-api.example.com/v1"), Ok(()));
                assert_eq!(HttpScheme::check("https://api.example.com./v1?x=1"), Ok(()));
                assert_eq!(HttpScheme::check("http://[::1]:8080/v1"), Ok(()));
                assert_eq!(HttpScheme::check("https://[2001:db8::1]/v1%20a?k=v"), Ok(()));
                assert_eq!(
                    HttpScheme::check("ftp://example.com"),
                    Err(HttpSchemeError::UnsupportedScheme)
                );
                assert_eq!(HttpScheme::check("http:///path"), Err(HttpSchemeError::MissingHost));
                assert_eq!(HttpScheme::check("https://"), Err(HttpSchemeError::MissingHost));
                assert_eq!(HttpScheme::check("https://?q=1"), Err(HttpSchemeError::MissingHost));
                assert_eq!(HttpScheme::check("https://#frag"), Err(HttpSchemeError::MissingHost));
                assert_eq!(
                    HttpScheme::check("https://:8080/v1"),
                    Err(HttpSchemeError::MissingHost)
                );
                assert_eq!(
                    HttpScheme::check("https://user@example.com/v1"),
                    Err(HttpSchemeError::InvalidHost)
                );
                assert_eq!(HttpScheme::check("https://./v1"), Err(HttpSchemeError::InvalidHost));
                assert_eq!(
                    HttpScheme::check("https://bad..host/v1"),
                    Err(HttpSchemeError::InvalidHost)
                );
                assert_eq!(HttpScheme::check("https://-bad/v1"), Err(HttpSchemeError::InvalidHost));
                assert_eq!(
                    HttpScheme::check("https://bad_host.example.com/v1"),
                    Err(HttpSchemeError::InvalidHost)
                );
                assert_eq!(
                    HttpScheme::check("https://bad_host.example.com:8080/v1"),
                    Err(HttpSchemeError::InvalidHost)
                );
                assert_eq!(HttpScheme::check("https://[::1/v1"), Err(HttpSchemeError::InvalidHost));
                assert_eq!(
                    HttpScheme::check("https://[not-ipv6]/v1"),
                    Err(HttpSchemeError::InvalidHost)
                );
                assert_eq!(
                    HttpScheme::check("https://[::1]junk/v1"),
                    Err(HttpSchemeError::InvalidHost)
                );
                assert_eq!(
                    HttpScheme::check("https://a:b:c/v1"),
                    Err(HttpSchemeError::InvalidHost)
                );
                assert_eq!(
                    HttpScheme::check("https://example.com:0/v1"),
                    Err(HttpSchemeError::InvalidPort)
                );
                assert_eq!(
                    HttpScheme::check("https://example.com:abc/v1"),
                    Err(HttpSchemeError::InvalidPort)
                );
                assert_eq!(
                    HttpScheme::check("https://example.com:70000/v1"),
                    Err(HttpSchemeError::InvalidPort)
                );
                assert_eq!(
                    HttpScheme::check("https://example.com:/v1"),
                    Err(HttpSchemeError::InvalidPort)
                );
                assert_eq!(
                    HttpScheme::check("https://[::1]:0/v1"),
                    Err(HttpSchemeError::InvalidPort)
                );
                assert_eq!(
                    HttpScheme::check("https://example.com/v1#frag"),
                    Err(HttpSchemeError::ContainsFragment)
                );
                assert_eq!(
                    HttpScheme::check("https://api.example.com/v1 bad"),
                    Err(HttpSchemeError::ContainsWhitespace)
                );
            }

            #[test]
            fn enforces_rfc_1035_dns_label_and_hostname_length_bounds() {
                assert_eq!(
                    HttpScheme::check("https://example.com../v1"),
                    Err(HttpSchemeError::InvalidHost)
                );
                assert_eq!(
                    HttpScheme::check("https://.example.com/v1"),
                    Err(HttpSchemeError::InvalidHost)
                );
                assert_eq!(HttpScheme::check("https://bad-/v1"), Err(HttpSchemeError::InvalidHost));

                // RFC 1035 DNS label (<= 63) and total hostname (<= 253) bounds.
                let lbl63 = "a".repeat(63);
                let lbl64 = "a".repeat(64);
                assert_eq!(HttpScheme::check(&format!("https://{lbl63}/v1")), Ok(()));
                assert_eq!(
                    HttpScheme::check(&format!("https://{lbl64}/v1")),
                    Err(HttpSchemeError::InvalidHost)
                );
                let host_253 = format!("{lbl63}.{lbl63}.{lbl63}.{}", "b".repeat(61));
                let host_254 = format!("{lbl63}.{lbl63}.{lbl63}.{}", "b".repeat(62));
                assert_eq!(host_253.len(), 253);
                assert_eq!(host_254.len(), 254);
                assert_eq!(HttpScheme::check(&format!("https://{host_253}/v1")), Ok(()));
                assert_eq!(HttpScheme::check(&format!("https://{host_253}./v1")), Ok(()));
                assert_eq!(
                    HttpScheme::check(&format!("https://{host_254}/v1")),
                    Err(HttpSchemeError::InvalidHost)
                );
                assert_eq!(
                    HttpScheme::check(&format!("https://{host_254}./v1")),
                    Err(HttpSchemeError::InvalidHost)
                );
            }
        }
    }
}

mod endpoint_url {
    use super::*;

    fn url_of_len(len: usize) -> String {
        let prefix = "http://a/";
        if len <= 7 {
            "http://".to_owned()
        } else if len == 8 {
            "http://a".to_owned()
        } else {
            format!("{prefix}{}", "x".repeat(len - prefix.len()))
        }
    }

    mod try_new {
        use super::*;

        #[test]
        fn enforces_trim_bounds_printable_ascii_nul_and_scheme() {
            let trimmed = EndpointUrl::try_new("  https://api.example.com/v1/  ".to_owned());
            assert_eq!(
                trimmed.as_ref().map(EndpointUrl::as_str),
                Ok("https://api.example.com/v1/")
            );

            for valid_len in [8usize, 2047, 2048] {
                let candidate = url_of_len(valid_len);
                assert_eq!(candidate.len(), valid_len);
                let parsed = EndpointUrl::try_new(candidate.clone());
                assert_eq!(parsed.as_ref().map(EndpointUrl::as_str), Ok(candidate.as_str()));
            }
            for invalid_len in [7usize, 2049] {
                let candidate = url_of_len(invalid_len);
                assert_eq!(candidate.len(), invalid_len);
                assert_eq!(
                    EndpointUrl::try_new(candidate),
                    Err(EndpointUrlError::ByteLen { actual: invalid_len })
                );
            }

            assert_eq!(
                EndpointUrl::try_new("https://example.com/\0bad".to_owned()),
                Err(EndpointUrlError::InvalidChar { byte_offset: 20, ch: '\0' })
            );
            assert_eq!(
                EndpointUrl::try_new("https://example.com/é".to_owned()),
                Err(EndpointUrlError::InvalidChar { byte_offset: 20, ch: 'é' })
            );
            assert_eq!(
                EndpointUrl::try_new("ftp://example.com".to_owned()),
                Err(EndpointUrlError::HttpScheme(HttpSchemeError::UnsupportedScheme))
            );
            assert_eq!(
                EndpointUrl::try_new("https://:@example.test".to_owned()),
                Err(EndpointUrlError::HttpScheme(HttpSchemeError::InvalidHost))
            );
            assert_eq!(
                EndpointUrl::try_new("https://:p@h".to_owned()),
                Err(EndpointUrlError::HttpScheme(HttpSchemeError::InvalidHost))
            );
            assert_eq!(
                EndpointUrl::try_new("https://:8080".to_owned()),
                Err(EndpointUrlError::HttpScheme(HttpSchemeError::MissingHost))
            );
            for bad in [
                "http://".to_owned(),
                "ftp://example.com".to_owned(),
                "https://example.com/\nline".to_owned(),
                "https://example.com/\0nul".to_owned(),
                "https://example.com/é".to_owned(),
                "https://example.com/ has space".to_owned(),
                url_of_len(2049),
            ] {
                let err = EndpointUrl::try_new(bad);
                assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
                if let Err(e) = err {
                    let msg = e.to_string();
                    assert!(!msg.contains("example.com"), "{msg}");
                    assert!(!msg.contains('é'), "{msg}");
                    let dyn_err: &dyn core::error::Error = &e;
                    assert_eq!(dyn_err.to_string(), msg);
                }
            }
        }
    }

    mod as_str {
        use super::*;

        #[test]
        fn borrows_exact_validated_url_slice() {
            let url = EndpointUrl::try_new("https://api.example.com/v1/".to_owned());
            assert_eq!(url.as_ref().map(EndpointUrl::as_str), Ok("https://api.example.com/v1/"));
        }
    }

    mod as_inner {
        use super::*;

        #[test]
        fn borrows_underlying_validated_string() {
            let url = EndpointUrl::try_new("https://api.example.com/v1/".to_owned());
            assert_eq!(
                url.as_ref().map(|u| u.as_inner().as_str()),
                Ok("https://api.example.com/v1/")
            );
        }
    }

    mod into_inner {
        use super::*;

        #[test]
        fn consumes_and_returns_owned_string() {
            let url = EndpointUrl::try_new("https://api.example.com/v1/".to_owned());
            assert_eq!(
                url.map(EndpointUrl::into_inner),
                Ok("https://api.example.com/v1/".to_owned())
            );
        }
    }

    mod clone {
        use super::*;

        #[test]
        fn clones_equal_endpoint_url() {
            let url = EndpointUrl::try_new("https://api.example.com/v1/".to_owned());
            assert!(url.is_ok());
            if let Ok(url) = url {
                let cloned = url.clone();
                assert_eq!(cloned, url);
                assert_eq!(cloned.as_str(), "https://api.example.com/v1/");
            }
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn borrows_as_str_slice() {
                let url = EndpointUrl::try_new("https://api.example.com/v1/".to_owned());
                assert!(url.is_ok());
                if let Ok(url) = url {
                    let borrowed: &str = url.as_ref();
                    assert_eq!(borrowed, "https://api.example.com/v1/");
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
                let url = EndpointUrl::try_new("https://api.example.com/v1/".to_owned());
                assert!(url.is_ok());
                if let Ok(url) = url {
                    let borrowed: &str = url.borrow();
                    assert_eq!(borrowed, "https://api.example.com/v1/");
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
                fn displays_underlying_url() {
                    let url = EndpointUrl::try_new("https://api.example.com/v1/".to_owned());
                    assert_eq!(
                        url.map(|u| u.to_string()),
                        Ok("https://api.example.com/v1/".to_owned())
                    );
                }
            }
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn validates_borrowed_bounds_printable_ascii_nul_and_scheme_before_allocating() {
            for valid_len in [8usize, 2047, 2048] {
                let candidate = url_of_len(valid_len);
                assert_eq!(
                    EndpointUrl::from_str(&candidate).as_ref().map(EndpointUrl::as_str),
                    Ok(candidate.as_str())
                );
            }
            for invalid_len in [7usize, 2049] {
                let candidate = url_of_len(invalid_len);
                assert_eq!(
                    EndpointUrl::from_str(&candidate),
                    Err(EndpointUrlError::ByteLen { actual: invalid_len })
                );
            }
            assert_eq!(
                EndpointUrl::from_str("  http://a  ").as_ref().map(EndpointUrl::as_str),
                Ok("http://a")
            );
            assert_eq!(
                EndpointUrl::from_str("https://example.com/\0bad"),
                Err(EndpointUrlError::InvalidChar { byte_offset: 20, ch: '\0' })
            );
            assert_eq!(
                EndpointUrl::from_str("https://example.com/é"),
                Err(EndpointUrlError::InvalidChar { byte_offset: 20, ch: 'é' })
            );
            assert_eq!(
                EndpointUrl::from_str("ftp://example.com"),
                Err(EndpointUrlError::HttpScheme(HttpSchemeError::UnsupportedScheme))
            );
            for edge in ["https://:@example.test", "https://:p@h", "https://:8080"] {
                let via_from_str = EndpointUrl::from_str(edge);
                let via_try_new = EndpointUrl::try_new(edge.to_owned());
                let via_try_from_str = EndpointUrl::try_from(edge);
                assert_eq!(via_from_str, via_try_new, "{edge}");
                assert_eq!(via_try_from_str, via_try_new, "{edge}");
                let json = serde_json::to_string(edge).expect("encode edge");
                let de_err = serde_json::from_str::<EndpointUrl>(&json).expect_err("reject edge");
                assert_eq!(
                    de_err.to_string(),
                    via_try_new.expect_err("expected error").to_string(),
                    "{edge}"
                );
            }
        }
    }

    mod try_from {
        use super::*;

        mod string {
            use super::*;

            #[test]
            fn delegates_to_try_new() {
                assert_eq!(
                    EndpointUrl::try_from("http://localhost:8080".to_owned())
                        .as_ref()
                        .map(EndpointUrl::as_str),
                    Ok("http://localhost:8080")
                );
                assert_eq!(
                    EndpointUrl::try_from("https://example.com/é".to_owned()),
                    Err(EndpointUrlError::InvalidChar { byte_offset: 20, ch: 'é' })
                );
            }
        }

        mod str {
            use super::*;

            #[test]
            fn delegates_to_from_str() {
                assert_eq!(
                    EndpointUrl::try_from("http://localhost:8080")
                        .as_ref()
                        .map(EndpointUrl::as_str),
                    Ok("http://localhost:8080")
                );
                assert_eq!(
                    EndpointUrl::try_from("https://example.com/\0bad"),
                    Err(EndpointUrlError::InvalidChar { byte_offset: 20, ch: '\0' })
                );
                assert_eq!(
                    EndpointUrl::try_from("https://example.com/é"),
                    Err(EndpointUrlError::InvalidChar { byte_offset: 20, ch: 'é' })
                );
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            #[test]
            fn serializes_transparent_url_string() {
                let url = EndpointUrl::try_new("https://api.example.com/v1/".to_owned());
                let encoded = url.as_ref().ok().and_then(|u| serde_json::to_string(u).ok());
                assert_eq!(encoded.as_deref(), Some("\"https://api.example.com/v1/\""));
            }
        }

        mod deserialize {
            use super::*;

            #[test]
            fn round_trips_bounds_and_rejects_invalid_urls_without_echoing_canaries() {
                for valid_len in [8usize, 2047, 2048] {
                    let candidate = url_of_len(valid_len);
                    let canonical_json = format!("\"{candidate}\"");
                    let padded_json = format!("\" \\t{candidate}\\r\\n\"");
                    for input_json in [&canonical_json, &padded_json] {
                        let decoded = serde_json::from_str::<EndpointUrl>(input_json)
                            .expect("valid boundary URL must deserialize");
                        assert_eq!(decoded.as_str(), candidate.as_str());
                        let re_encoded = serde_json::to_string(&decoded)
                            .expect("valid boundary URL must serialize");
                        assert_eq!(re_encoded, canonical_json);
                        let round_tripped = serde_json::from_str::<EndpointUrl>(&re_encoded)
                            .expect("canonical JSON must deserialize");
                        assert_eq!(round_tripped, decoded);
                    }
                }
                for invalid_len in [7usize, 2049] {
                    let candidate = url_of_len(invalid_len);
                    let json = format!("\"{candidate}\"");
                    let de_err = serde_json::from_str::<EndpointUrl>(&json)
                        .expect_err("out-of-range JSON URL must fail");
                    let expected = EndpointUrl::try_new(candidate).expect_err("out-of-range URL");
                    assert_eq!(de_err.to_string(), expected.to_string());
                }

                let over_with_nul =
                    format!("{}\0", "https://a.example/".to_owned() + &"x".repeat(2030));
                assert_eq!(over_with_nul.len(), 2049);
                for bad_raw in [
                    "ftp://pref-canary.example/suff-canary".to_owned(),
                    "https://".to_owned(),
                    "https:///pref-canary/suff-canary".to_owned(),
                    "http:///pref-canary/suff-canary".to_owned(),
                    "https://pref-canary.example/\0suff-canary".to_owned(),
                    "https://pref-canary.example/é-suff-canary".to_owned(),
                    "ftp://pref-canary.example/a b-suff-canary".to_owned(),
                    "https:///a b-pref-canary-suff-canary".to_owned(),
                    "ftp://pref-canary.example/\0suff-canary".to_owned(),
                    over_with_nul,
                ] {
                    let via_try_new = EndpointUrl::try_new(bad_raw.clone())
                        .expect_err("try_new must reject invalid URL");
                    let via_from_str = EndpointUrl::from_str(&bad_raw)
                        .expect_err("from_str must reject invalid URL");
                    let via_try_from_str = EndpointUrl::try_from(bad_raw.as_str())
                        .expect_err("TryFrom<&str> must reject invalid URL");
                    let via_try_from_string = EndpointUrl::try_from(bad_raw.clone())
                        .expect_err("TryFrom<String> must reject invalid URL");
                    assert_eq!(via_from_str, via_try_new, "{bad_raw:?}");
                    assert_eq!(via_try_from_str, via_try_new, "{bad_raw:?}");
                    assert_eq!(via_try_from_string, via_try_new, "{bad_raw:?}");

                    let bad_json = serde_json::to_string(&bad_raw).expect("encode bad URL");
                    let de_err = serde_json::from_str::<EndpointUrl>(&bad_json)
                        .expect_err("deserialize must reject invalid URL");
                    let msg = de_err.to_string();
                    assert_eq!(msg, via_try_new.to_string(), "{bad_raw:?}");
                    assert!(!msg.contains("pref-canary"), "{msg}");
                    assert!(!msg.contains("suff-canary"), "{msg}");
                    assert!(!msg.contains('é'), "{msg}");
                }
                assert!(serde_json::from_str::<EndpointUrl>("123").is_err());
            }
        }
    }

    mod schemars {
        mod json_schema {
            mod inline_schema {
                use super::super::super::*;

                #[test]
                fn marks_endpoint_url_schema_inline() {
                    assert!(EndpointUrl::inline_schema());
                }
            }

            mod schema_name {
                use super::super::super::*;

                #[test]
                fn reports_canonical_schema_name() {
                    assert_eq!(EndpointUrl::schema_name().as_ref(), "EndpointUrl");
                }
            }

            mod schema_id {
                use super::super::super::*;

                #[test]
                fn reports_canonical_schema_id() {
                    assert_eq!(
                        EndpointUrl::schema_id().as_ref(),
                        "symbiote_adapter_llm::EndpointUrl"
                    );
                }
            }

            #[test]
            fn delegates_to_printable_line_schema_matching_validator_bounds_and_ascii_pattern() {
                use super::super::*;

                let mut gen_endpoint = ::schemars::SchemaGenerator::default();
                let mut gen_inner = ::schemars::SchemaGenerator::default();
                assert_eq!(
                    EndpointUrl::json_schema(&mut gen_endpoint),
                    crate::config::ValidEndpointUrlStr::json_schema(&mut gen_inner)
                );

                let schema = ::schemars::schema_for!(EndpointUrl);
                let obj = schema.as_object();
                assert_eq!(
                    obj.and_then(|m| m.get("title")).and_then(serde_json::Value::as_str),
                    Some("EndpointUrl")
                );
                assert_eq!(
                    obj.and_then(|m| m.get("type")).and_then(serde_json::Value::as_str),
                    Some("string")
                );
                assert_eq!(
                    obj.and_then(|m| m.get("minLength")).and_then(serde_json::Value::as_u64),
                    Some(8)
                );
                assert_eq!(
                    obj.and_then(|m| m.get("maxLength")).and_then(serde_json::Value::as_u64),
                    Some(2112)
                );
                assert_eq!(
                    obj.and_then(|m| m.get("pattern")).and_then(serde_json::Value::as_str),
                    Some(r"^[\x09\x0a\x0c\x0d ]*(?:[!-~](?:[ ]*[!-~])*[\x09\x0a\x0c\x0d ]*)?$")
                );

                let ser_schema = ::schemars::generate::SchemaSettings::draft2020_12()
                    .for_serialize()
                    .into_generator()
                    .into_root_schema_for::<EndpointUrl>();
                let ser_obj = ser_schema.as_object();
                assert_eq!(
                    ser_obj.and_then(|m| m.get("maxLength")).and_then(serde_json::Value::as_u64),
                    Some(2048)
                );
                assert_eq!(
                    ser_obj.and_then(|m| m.get("pattern")).and_then(serde_json::Value::as_str),
                    Some("^[ -~]*$")
                );
            }
        }
    }

    mod responses_url {
        use super::*;

        #[test]
        fn strips_trailing_slashes_and_appends_responses() {
            let plain = EndpointUrl::from_str("http://127.0.0.1:8080");
            assert_eq!(
                plain.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                Ok("http://127.0.0.1:8080/responses")
            );

            let single_slash = EndpointUrl::from_str("https://api.example.com/v1/");
            assert_eq!(
                single_slash.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                Ok("https://api.example.com/v1/responses")
            );

            let multi_slash = EndpointUrl::from_str("https://api.example.com/v1///");
            assert_eq!(
                multi_slash.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                Ok("https://api.example.com/v1/responses")
            );

            let with_query = EndpointUrl::from_str("https://api.example.com/v1?x=1&tenant=t");
            assert_eq!(
                with_query.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                Ok("https://api.example.com/v1/responses?x=1&tenant=t")
            );

            let slash_and_query = EndpointUrl::from_str("https://api.example.com/v1///?x=1");
            assert_eq!(
                slash_and_query.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                Ok("https://api.example.com/v1/responses?x=1")
            );

            let root_query = EndpointUrl::from_str("https://api.example.com?x=1");
            assert_eq!(
                root_query.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                Ok("https://api.example.com/responses?x=1")
            );

            let ipv6_escaped = EndpointUrl::from_str("https://[::1]:8080/v1%20a/?tenant=t");
            assert_eq!(
                ipv6_escaped.and_then(|u| u.responses_url()).as_ref().map(EndpointUrl::as_str),
                Ok("https://[::1]:8080/v1%20a/responses?tenant=t")
            );

            let near_limit =
                EndpointUrl::try_new(format!("https://api.example.com/{}", "a".repeat(2020)));
            assert!(near_limit.is_ok_and(|u| u.responses_url().is_err()));
        }
    }
}

mod model_name {
    use super::*;

    #[test]
    fn validates_allowed_characters_and_length_bounds() {
        let trimmed = ModelName::try_new("  openai/gpt-5.4:latest_v1  ".to_owned());
        assert_eq!(trimmed.as_ref().map(ModelName::as_str), Ok("openai/gpt-5.4:latest_v1"));
        assert_eq!(
            trimmed.as_ref().map(ToString::to_string).as_deref(),
            Ok("openai/gpt-5.4:latest_v1")
        );
        assert_eq!(ModelName::from_str("gpt-5.4").as_ref().map(ModelName::as_str), Ok("gpt-5.4"));
        assert_eq!(ModelName::try_from("gpt-5.4").as_ref().map(ModelName::as_str), Ok("gpt-5.4"));
        let max = "a".repeat(128);
        assert_eq!(
            ModelName::try_new(max.clone()).as_ref().map(ModelName::as_str),
            Ok(max.as_str())
        );

        for bad in [
            String::new(),
            "   ".to_owned(),
            "a".repeat(129),
            "bad model".to_owned(),
            "bad@model".to_owned(),
        ] {
            let err = ModelName::try_new(bad);
            assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
        }
        assert!(schemars::schema_for!(ModelName).as_object().is_some());
    }
}

mod timeout_secs {
    use super::*;

    #[test]
    fn validates_inclusive_range_1_to_600() {
        let min = TimeoutSecs::const_new::<1>();
        let max = TimeoutSecs::const_new::<600>();
        assert_eq!(min.as_u16(), 1);
        assert_eq!(max.as_u16(), 600);
        assert_eq!(min.as_millis(), 1_000);
        assert_eq!(max.as_millis(), 600_000);
        assert_eq!(min.to_string(), "1");
        assert_eq!(TimeoutSecs::from_str("60").map(TimeoutSecs::as_u16), Ok(60));
        assert_eq!(
            NonZeroU16::new(60)
                .and_then(|nz| TimeoutSecs::try_from(nz).ok())
                .map(TimeoutSecs::as_u16),
            Some(60)
        );
        assert_eq!(
            NonZeroU16::new(DEFAULT_TIMEOUT_SECS)
                .and_then(|nz| TimeoutSecs::try_new(nz).ok())
                .map(TimeoutSecs::as_u16),
            Some(60)
        );
        assert_eq!(timeout_secs_from_u16(0), None);
        assert_eq!(timeout_secs_from_u16(DEFAULT_TIMEOUT_SECS).map(TimeoutSecs::as_u16), Some(60));
        assert_eq!(timeout_secs_from_u16(601), None);
        assert_eq!(timeout_secs_saturating_from_u16(0).as_u16(), 1);
        assert_eq!(timeout_secs_saturating_from_u16(DEFAULT_TIMEOUT_SECS).as_u16(), 60);
        assert_eq!(timeout_secs_saturating_from_u16(MAX_TIMEOUT_SECS).as_u16(), MAX_TIMEOUT_SECS);
        assert_eq!(timeout_secs_saturating_from_u16(601).as_u16(), MAX_TIMEOUT_SECS);
        assert!(
            NonZeroU16::new(601)
                .map(TimeoutSecs::try_new)
                .is_some_and(|res| res.as_ref().is_err_and(|e| !e.to_string().is_empty()))
        );
        assert!(TimeoutSecs::from_str("not-a-num").is_err());
        assert!(schemars::schema_for!(TimeoutSecs).as_object().is_some());
    }
}

mod prompt_cache_key {
    use super::*;

    #[test]
    fn trims_and_enforces_printable_line_bounds() {
        let ok = PromptCacheKey::try_new("  symbiote-plan-v1  ".to_owned());
        assert_eq!(ok.as_ref().map(PromptCacheKey::as_str), Ok("symbiote-plan-v1"));
        assert!(PromptCacheKey::try_new(String::new()).is_err());
        assert!(PromptCacheKey::try_new("bad\nkey".to_owned()).is_err());
        assert!(PromptCacheKey::try_new("k".repeat(257)).is_err());
        assert!(serde_json::from_str::<PromptCacheKey>("\"symbiote-plan-v1\"").is_ok());
        assert!(serde_json::from_str::<PromptCacheKey>("123").is_err());
        assert!(schemars::schema_for!(PromptCacheKey).as_object().is_some());
    }
}

mod open_responses_config {
    use super::*;

    #[test]
    fn validate_responses_endpoint_rejects_near_limit_base_url() {
        let prefix = "https://api.example.com/";
        let near_limit = format!("{prefix}{}", "a".repeat(2_044 - prefix.len()));
        let checked = EndpointUrl::try_new(near_limit)
            .ok()
            .zip(ModelName::from_str("gpt-5.4").ok())
            .map(|(url, model)| {
                let cfg = OpenResponsesConfig::new(url, model);
                assert!(cfg.validate_responses_endpoint().is_err());
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn constructs_config_redacts_debug_and_skips_serializing_bearer_token() {
        let built = EndpointUrl::from_str("https://api.example.com/v1")
            .ok()
            .zip(ModelName::from_str("gpt-5.4").ok())
            .zip(BearerToken::from_str("sk-super-secret-token-999").ok())
            .zip(SystemInstructions::from_str("Return strict JSON.").ok())
            .map(|(((url, model), token), instructions)| {
                let base = OpenResponsesConfig::new(url, model);
                assert_eq!(base.timeout_secs.as_u16(), DEFAULT_TIMEOUT_SECS);
                assert_eq!(base.bearer_token, None);
                assert_eq!(base.instructions, None);
                assert_eq!(
                    base.validate_responses_endpoint().as_ref().map(EndpointUrl::as_str),
                    Ok("https://api.example.com/v1/responses")
                );

                let without_token_debug = format!("{base:?}");
                assert!(without_token_debug.contains("bearer_token: None"));

                let configured = base.with_bearer_token(token).ok().map(|c| {
                    c.with_timeout_secs(TimeoutSecs::const_new::<30>())
                        .with_instructions(instructions)
                });
                assert!(configured.is_some());
                if let Some(configured) = configured {
                    assert_eq!(configured.timeout_secs.as_u16(), 30);
                    assert_eq!(
                        configured.base_url().as_str(),
                        "https://api.example.com/v1"
                    );
                    assert_eq!(
                        configured.bearer_token().map(BearerToken::expose_secret),
                        Some("sk-super-secret-token-999")
                    );
                    assert_eq!(
                        configured.instructions.as_ref().map(SystemInstructions::as_str),
                        Some("Return strict JSON.")
                    );

                    let debug_text = format!("{configured:?}");
                    assert!(!debug_text.contains("sk-super-secret-token-999"));
                    assert!(debug_text.contains("BearerToken(<redacted>)"));

                    // Serializing OpenResponsesConfig MUST omit bearer_token so secrets never leak.
                    let encoded = serde_json::to_string(&configured).ok();
                    assert!(encoded.as_deref().is_some_and(|s| {
                        !s.contains("sk-super-secret-token-999") && !s.contains("bearer_token")
                    }));
                    let mut expected_without_secret = configured;
                    expected_without_secret.bearer_token = None;
                    assert_eq!(
                        encoded
                            .as_deref()
                            .and_then(|s| serde_json::from_str::<OpenResponsesConfig>(s).ok()),
                        Some(expected_without_secret)
                    );
                }

                // Deserializing JSON containing a bearer_token still validates it into BearerToken.
                let deserialized_with_token = serde_json::from_str::<OpenResponsesConfig>(
                    r#"{"base_url":"http://127.0.0.1:8080","model":"gpt-5.4","bearer_token":"sk-from-json"}"#,
                );
                assert_eq!(
                    deserialized_with_token
                        .as_ref()
                        .ok()
                        .and_then(OpenResponsesConfig::bearer_token)
                        .map(BearerToken::expose_secret),
                    Some("sk-from-json")
                );

                // Default timeout when omitted in JSON.
                let minimal = serde_json::from_str::<OpenResponsesConfig>(
                    r#"{"base_url":"http://127.0.0.1:8080","model":"gpt-5.4"}"#,
                );
                assert_eq!(
                    minimal.as_ref().map(|cfg| cfg.timeout_secs.as_u16()).ok(),
                    Some(DEFAULT_TIMEOUT_SECS)
                );
                assert!(
                    serde_json::from_str::<OpenResponsesConfig>(
                        r#"{"base_url":"http://127.0.0.1:8080","model":"gpt-5.4","extra":1}"#
                    )
                    .is_err()
                );
                assert!(serde_json::from_str::<OpenResponsesConfig>("{}").is_err());
                assert!(
                    serde_json::from_str::<OpenResponsesConfig>(
                        r#"{"base_url":"http://127.0.0.1:8080"}"#
                    )
                    .is_err()
                );
                assert!(serde_json::from_str::<ModelName>("\"gpt-5.4\"").is_ok());
                assert!(serde_json::from_str::<ModelName>("123").is_err());
                assert!(serde_json::from_str::<EndpointUrl>("123").is_err());
            });
        assert_eq!(built, Some(()));
    }

    #[test]
    fn configures_caching_streaming_pricing_and_tools_with_serde_round_trip() {
        let checked = EndpointUrl::from_str("https://api.example.com/v1")
            .ok()
            .zip(ModelName::from_str("gpt-5.4").ok())
            .zip(PromptCacheKey::try_new("cache-key-1".to_owned()).ok())
            .zip(ToolName::try_new("emit_plan".to_owned()).ok())
            .zip(ToolDescription::try_new("Emit plan JSON.".to_owned()).ok())
            .and_then(|((((url, model), cache_key), tname), tdesc)| {
                let tools = ToolDefinitions::try_new(vec![ToolDefinition::new(
                    tname,
                    tdesc,
                    serde_json::json!({"type": "object"}),
                    true,
                )])
                .ok()?;
                let pricing = TokenPricing::new(
                    MicrosPerMillionTokens::const_new::<2_500_000>(),
                    MicrosPerMillionTokens::const_new::<250_000>(),
                    MicrosPerMillionTokens::const_new::<10_000_000>(),
                );
                let cfg = OpenResponsesConfig::new(url, model)
                    .with_prompt_cache_key(cache_key)
                    .with_streaming(true)
                    .with_pricing(pricing)
                    .with_tools(tools);
                assert_eq!(
                    cfg.prompt_cache_key.as_ref().map(PromptCacheKey::as_str),
                    Some("cache-key-1")
                );
                assert!(cfg.stream);
                assert_eq!(cfg.pricing, Some(pricing));
                assert_eq!(cfg.tools.len(), 1);
                let encoded = serde_json::to_string(&cfg).ok()?;
                let decoded = serde_json::from_str::<OpenResponsesConfig>(&encoded).ok()?;
                assert_eq!(decoded, cfg);
                Some(())
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn rejects_bearer_token_over_non_loopback_http_and_allows_https_or_loopback() {
        use super::super::OpenResponsesConfigError;

        let err = OpenResponsesConfigError::InsecureBearerEndpoint;
        let dyn_err: &dyn core::error::Error = &err;
        assert_eq!(dyn_err.to_string(), err.to_string());
        assert!(err.to_string().contains("https://"));

        let checked = ModelName::from_str("gpt-5.4")
            .ok()
            .zip(BearerToken::from_str("sk-loopback-or-tls").ok())
            .map(|(model, token)| {
                for allowed_url in [
                    "https://api.example.com/v1",
                    "https://10.0.0.1:8443/v1",
                    "http://localhost/v1",
                    "http://LOCALHOST:8080/v1",
                    "http://localhost.:8080/v1",
                    "http://127.0.0.1/v1",
                    "http://127.0.0.1:8080/v1",
                    "http://[::1]/v1",
                    "http://[::1]:8080/v1",
                    "http://[0:0:0:0:0:0:0:1]:8080/v1",
                ] {
                    let url = EndpointUrl::from_str(allowed_url);
                    assert!(url.as_ref().is_ok_and(EndpointUrl::allows_bearer_token));
                    if let Ok(parsed_url) = url {
                        assert!(
                            OpenResponsesConfig::new(parsed_url, model.clone())
                                .with_bearer_token(token.clone())
                                .is_ok(),
                            "expected bearer token allowed for `{allowed_url}`"
                        );
                    }
                    let raw_json = serde_json::json!({
                        "base_url": allowed_url,
                        "model": "gpt-5.4",
                        "bearer_token": "sk-loopback-or-tls",
                    })
                    .to_string();
                    assert!(
                        serde_json::from_str::<OpenResponsesConfig>(&raw_json).is_ok(),
                        "expected serde allowed for `{allowed_url}`"
                    );
                }

                for rejected_url in [
                    "http://api.example.com/v1",
                    "http://api.example.com:8080/v1",
                    "http://10.0.0.1:8080/v1",
                    "http://127.0.0.2:8080/v1",
                    "http://localhost.evil.com/v1",
                    "http://[2001:db8::1]:8080/v1",
                ] {
                    let url = EndpointUrl::from_str(rejected_url);
                    assert!(url.as_ref().is_ok_and(|u| !u.allows_bearer_token()));
                    if let Ok(parsed_url) = url {
                        // Plain http without bearer token remains valid.
                        let without_token =
                            OpenResponsesConfig::new(parsed_url.clone(), model.clone());
                        assert_eq!(without_token.bearer_token(), None);
                        // Attaching a bearer token MUST fail closed.
                        assert_eq!(
                            OpenResponsesConfig::new(parsed_url, model.clone())
                                .with_bearer_token(token.clone()),
                            Err(OpenResponsesConfigError::InsecureBearerEndpoint),
                            "expected bearer token rejected for `{rejected_url}`"
                        );
                    }
                    let raw_json = serde_json::json!({
                        "base_url": rejected_url,
                        "model": "gpt-5.4",
                        "bearer_token": "sk-loopback-or-tls",
                    })
                    .to_string();
                    assert!(
                        serde_json::from_str::<OpenResponsesConfig>(&raw_json).is_err(),
                        "expected serde rejected for `{rejected_url}`"
                    );
                }
            });
        assert_eq!(checked, Some(()));
    }
}

mod gemini_api_key {
    use super::*;

    mod expose_secret {
        use super::*;

        #[test]
        fn returns_exact_trimmed_printable_ascii_key() {
            let key = GeminiApiKey::try_new("  AIzaSy-live-42  ").expect("key");
            assert_eq!(key.expose_secret(), "AIzaSy-live-42");
            assert!(key.expose_secret().bytes().all(|b| (0x20..=0x7e).contains(&b)));
        }
    }

    #[test]
    fn validates_redacts_debug_and_rejects_control_characters() {
        let key = GeminiApiKey::try_new("  AIzaSy-secret-key-123  ");
        assert_eq!(key.as_ref().map(GeminiApiKey::expose_secret), Ok("AIzaSy-secret-key-123"));
        assert_eq!(
            GeminiApiKey::from_str("AIza-abc").as_ref().map(GeminiApiKey::expose_secret),
            Ok("AIza-abc")
        );
        assert_eq!(
            GeminiApiKey::try_from("AIza-xyz").as_ref().map(GeminiApiKey::expose_secret),
            Ok("AIza-xyz")
        );
        if let Ok(k) = &key {
            let cloned = k.clone();
            assert_eq!(cloned, *k);
            let debug = format!("{k:?}");
            assert_eq!(debug, "GeminiApiKey(<redacted>)");
            assert!(!debug.contains("AIzaSy-secret-key-123"));
            let inner_debug = format!("{:?}", k.0);
            assert_eq!(inner_debug, "ValidGeminiApiKey(<redacted>)");
            assert!(!inner_debug.contains("AIzaSy-secret-key-123"));
        }

        for bad in
            [String::new(), "   ".to_owned(), "AIza\r\nInjected: 1".to_owned(), "k".repeat(4097)]
        {
            let err = GeminiApiKey::try_new(bad);
            assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
            if let Err(e) = err {
                let dyn_err: &dyn core::error::Error = &e;
                assert_eq!(dyn_err.to_string(), e.to_string());
            }
        }

        assert_eq!(
            serde_json::from_str::<GeminiApiKey>("\"AIza-json\"")
                .ok()
                .as_ref()
                .map(GeminiApiKey::expose_secret),
            Some("AIza-json")
        );
        assert!(serde_json::from_str::<GeminiApiKey>("123").is_err());
    }
}

mod gemini_cached_content_name {
    use super::*;

    #[test]
    fn validates_resource_names_and_displays_predicate_errors() {
        for err in [
            GeminiCachedContentError::MissingResourceSegment,
            GeminiCachedContentError::InvalidCharacters,
        ] {
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }

        assert!(GeminiCachedContentPredicate::check("cachedContents/abc_123-def.1").is_ok());
        assert!(
            GeminiCachedContentName::try_new(
                "  projects/p1/locations/us-central1/cachedContents/cache_9  ".to_owned()
            )
            .is_ok()
        );
        assert_eq!(
            GeminiCachedContentPredicate::check("cachedContents/"),
            Err(GeminiCachedContentError::MissingResourceSegment)
        );
        assert_eq!(
            GeminiCachedContentPredicate::check("cachedContents/a/b"),
            Err(GeminiCachedContentError::MissingResourceSegment)
        );
        assert_eq!(
            GeminiCachedContentPredicate::check("other/123"),
            Err(GeminiCachedContentError::MissingResourceSegment)
        );
        assert_eq!(
            GeminiCachedContentPredicate::check("cachedContents/bad space"),
            Err(GeminiCachedContentError::InvalidCharacters)
        );
        assert!(serde_json::from_str::<GeminiCachedContentName>("\"cachedContents/ok-1\"").is_ok());
        assert!(serde_json::from_str::<GeminiCachedContentName>("123").is_err());
        assert!(schemars::schema_for!(GeminiCachedContentName).as_object().is_some());
    }
}

mod gemini_config {
    use super::*;

    #[test]
    fn normalizes_endpoints_redacts_api_key_and_enforces_tls_or_loopback() {
        let err = GeminiConfigError::InsecureApiKeyEndpoint;
        let dyn_err: &dyn core::error::Error = &err;
        assert_eq!(dyn_err.to_string(), err.to_string());

        let checked = EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta/")
            .ok()
            .zip(ModelName::from_str("gemini-2.5-pro").ok())
            .zip(ModelName::from_str("models/gemini-2.5-flash").ok())
            .and_then(|((url, model), prefixed_model)| {
                let base = GeminiConfig::new(url.clone(), model.clone());
                assert_eq!(base.base_url(), &url);
                assert_eq!(base.api_key(), None);
                assert_eq!(
                    base.validate_generate_content_endpoint().as_ref().map(EndpointUrl::as_str),
                    Ok("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent")
                );
                assert_eq!(
                    base.validate_stream_generate_content_endpoint()
                        .as_ref()
                        .map(EndpointUrl::as_str),
                    Ok("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse")
                );
                assert_eq!(
                    base.validate_endpoint().as_ref().map(EndpointUrl::as_str),
                    Ok("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:generateContent")
                );

                // Model already prefixed with `models/` and query preservation.
                let with_query =
                    EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta?x=1")
                        .ok()?;
                assert_eq!(
                    with_query
                        .gemini_generate_content_url(&prefixed_model, false)
                        .as_ref()
                        .map(EndpointUrl::as_str),
                    Ok("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent?x=1")
                );
                assert_eq!(
                    with_query
                        .gemini_generate_content_url(&prefixed_model, true)
                        .as_ref()
                        .map(EndpointUrl::as_str),
                    Ok("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?x=1&alt=sse")
                );
                let with_sse = EndpointUrl::from_str(
                    "https://generativelanguage.googleapis.com/v1beta?alt=sse",
                )
                .ok()?;
                assert_eq!(
                    with_sse
                        .gemini_generate_content_url(&model, true)
                        .as_ref()
                        .map(EndpointUrl::as_str),
                    Ok("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse")
                );
                Some(())
            });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn redacts_api_key_round_trips_serde_and_rejects_insecure_http_endpoints() {
        let checked = EndpointUrl::from_str("https://generativelanguage.googleapis.com/v1beta")
            .ok()
            .zip(ModelName::from_str("gemini-2.5-pro").ok())
            .zip(GeminiApiKey::from_str("AIza-super-secret-999").ok())
            .zip(SystemInstructions::from_str("Return strict JSON.").ok())
            .zip(GeminiCachedContentName::try_new("cachedContents/c1".to_owned()).ok())
            .and_then(|((((url, model), key), instr), cached)| {
                let base = GeminiConfig::new(url, model.clone());
                let pricing = TokenPricing::new(
                    MicrosPerMillionTokens::const_new::<1_250_000>(),
                    MicrosPerMillionTokens::const_new::<312_500>(),
                    MicrosPerMillionTokens::const_new::<10_000_000>(),
                );
                let tool_name = ToolName::try_new("emit_plan".to_owned()).ok()?;
                let tool_desc = ToolDescription::try_new("Emit plan.".to_owned()).ok()?;
                let tools = ToolDefinitions::try_new(vec![ToolDefinition::new(
                    tool_name,
                    tool_desc,
                    serde_json::json!({"type": "object"}),
                    false,
                )])
                .ok()?;

                let configured = base
                    .with_api_key(key.clone())
                    .ok()?
                    .with_timeout_secs(TimeoutSecs::const_new::<45>())
                    .with_instructions(instr)
                    .with_cached_content(cached)
                    .with_streaming(true)
                    .with_pricing(pricing)
                    .with_tools(tools);
                assert_eq!(
                    configured.api_key().map(GeminiApiKey::expose_secret),
                    Some("AIza-super-secret-999")
                );
                assert_eq!(
                    configured.validate_endpoint().as_ref().map(EndpointUrl::as_str),
                    Ok("https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse")
                );

                let debug_text = format!("{configured:?}");
                assert!(!debug_text.contains("AIza-super-secret-999"));
                assert!(debug_text.contains("GeminiApiKey(<redacted>)"));

                let encoded = serde_json::to_string(&configured).ok()?;
                assert!(!encoded.contains("AIza-super-secret-999"));
                assert!(!encoded.contains("api_key"));
                let mut expected_no_key = configured;
                expected_no_key.api_key = None;
                assert_eq!(
                    serde_json::from_str::<GeminiConfig>(&encoded).ok(),
                    Some(expected_no_key)
                );

                // Insecure plaintext non-loopback endpoint must fail closed when attaching api_key.
                let insecure_url = EndpointUrl::from_str("http://api.example.com/v1beta").ok()?;
                assert_eq!(
                    GeminiConfig::new(insecure_url, model).with_api_key(key),
                    Err(GeminiConfigError::InsecureApiKeyEndpoint)
                );
                assert!(
                    serde_json::from_str::<GeminiConfig>(
                        r#"{"base_url":"http://api.example.com/v1beta","model":"gemini-2.5-pro","api_key":"AIza-bad"}"#
                    )
                    .is_err()
                );
                assert!(
                    serde_json::from_str::<GeminiConfig>(
                        r#"{"base_url":"http://127.0.0.1:8080/v1beta","model":"gemini-2.5-pro","api_key":"AIza-loopback"}"#
                    )
                    .is_ok()
                );
                Some(())
            });
        assert_eq!(checked, Some(()));
    }
}
