use core::num::NonZeroU16;
use core::str::FromStr as _;

use proptest::prelude::*;
use verin::Predicate;

use super::{
    BearerToken, EndpointUrl, GeminiApiKey, GeminiCachedContentError, GeminiCachedContentName,
    GeminiCachedContentPredicate, GeminiConfig, GeminiConfigError, HttpScheme, HttpSchemeError,
    MAX_TIMEOUT_SECS, ModelName, OpenResponsesConfig, OpenResponsesConfigError, PromptCacheKey,
    SystemInstructions, TimeoutSecs, timeout_secs_from_u16, timeout_secs_saturating_from_u16,
};
use crate::accounting::{MicrosPerMillionTokens, TokenPricing, ToolDefinitions};

mod bearer_token {
    use super::*;

    proptest! {
        #[test]
        fn debug_redacts_bearer_token_and_inner_domain_value(
            secret in "tok-[a-zA-Z0-9]{8,24}",
        ) {
            let token = BearerToken::try_new(secret.clone());
            prop_assert!(token.is_ok());
            if let Ok(tok) = token {
                let outer_debug = format!("{tok:?}");
                prop_assert_eq!(outer_debug.as_str(), "BearerToken(<redacted>)");
                prop_assert!(!outer_debug.contains(&secret));

                let inner_debug = format!("{:?}", tok.0);
                prop_assert_eq!(inner_debug.as_str(), "ValidBearerToken(<redacted>)");
                prop_assert!(!inner_debug.contains(&secret));

                prop_assert_eq!(tok.expose_secret(), secret.as_str());
                prop_assert_eq!(&tok.clone(), &tok);
                prop_assert_eq!(BearerToken::from_str(&secret).ok(), Some(tok.clone()));
                prop_assert_eq!(BearerToken::try_from(secret.as_str()).ok(), Some(tok.clone()));
                let json_tok = format!("\"{secret}\"");
                prop_assert_eq!(serde_json::from_str::<BearerToken>(&json_tok).ok(), Some(tok));
            }
            prop_assert!(BearerToken::try_new("   ").is_err());
            prop_assert!(serde_json::from_str::<BearerToken>("\"\"").is_err());

            // Mirror sealed credential invariants for GeminiApiKey.
            let gkey = GeminiApiKey::try_new(secret.clone());
            prop_assert!(gkey.is_ok());
            if let Ok(key) = gkey {
                let g_outer = format!("{key:?}");
                let g_inner = format!("{:?}", key.0);
                prop_assert_eq!(g_outer.as_str(), "GeminiApiKey(<redacted>)");
                prop_assert_eq!(g_inner.as_str(), "ValidGeminiApiKey(<redacted>)");
                prop_assert_eq!(key.expose_secret(), secret.as_str());
                prop_assert_eq!(&key.clone(), &key);
                prop_assert_eq!(GeminiApiKey::from_str(&secret).ok(), Some(key.clone()));
                prop_assert_eq!(GeminiApiKey::try_from(secret.as_str()).ok(), Some(key.clone()));
                let json_key = format!("\"{secret}\"");
                prop_assert_eq!(serde_json::from_str::<GeminiApiKey>(&json_key).ok(), Some(key));
            }
            prop_assert!(GeminiApiKey::try_new(" \n ").is_err());
            prop_assert!(serde_json::from_str::<GeminiApiKey>("\"\"").is_err());
        }
    }
}

mod gemini_cached_content {
    use super::*;

    proptest! {
        #[test]
        fn predicate_accepts_well_formed_resource_names_and_rejects_malformed_ones(
            id in "[a-zA-Z0-9_.-]{1,24}",
            proj in "[a-z0-9-]{1,12}",
        ) {
            let short = format!("cachedContents/{id}");
            let full = format!("projects/{proj}/locations/us-central1/cachedContents/{id}");
            prop_assert_eq!(GeminiCachedContentPredicate::check(&short), Ok(()));
            prop_assert_eq!(GeminiCachedContentPredicate::check(&full), Ok(()));
            prop_assert!(GeminiCachedContentName::try_new(full).is_ok());

            prop_assert_eq!(
                GeminiCachedContentPredicate::check(&format!("cachedContents/{id}?bad")),
                Err(GeminiCachedContentError::InvalidCharacters)
            );
            prop_assert_eq!(
                GeminiCachedContentPredicate::check(&format!("projects/{proj}/other/{id}")),
                Err(GeminiCachedContentError::MissingResourceSegment)
            );
            prop_assert_eq!(
                GeminiCachedContentPredicate::check("cachedContents/"),
                Err(GeminiCachedContentError::MissingResourceSegment)
            );
            prop_assert_eq!(
                GeminiCachedContentPredicate::check(&format!("cachedContents/{id}/extra")),
                Err(GeminiCachedContentError::MissingResourceSegment)
            );
        }
    }
}

mod http_scheme {
    use super::*;

    mod predicate {
        use super::*;

        mod check {
            use super::*;

            proptest! {
                #[test]
                fn accepts_valid_http_and_https_urls(
                    https in any::<bool>(),
                    host in "[a-z0-9]{1,8}(\\.[a-z0-9]{1,8}){0,2}",
                    port in prop::option::of(1u16..=65535),
                    path in "[a-z0-9/_-]{0,24}",
                    query in prop::option::of("[a-z0-9=&_-]{1,16}"),
                ) {
                    let scheme = if https { "https://" } else { "http://" };
                    let authority = match port {
                        Some(p) => format!("{host}:{p}"),
                        None => host,
                    };
                    let base = if path.is_empty() {
                        format!("{scheme}{authority}")
                    } else {
                        format!("{scheme}{authority}/{path}")
                    };
                    let url = match query {
                        Some(q) => format!("{base}?{q}"),
                        None => base,
                    };
                    prop_assert_eq!(HttpScheme::check(&url), Ok(()));
                }

                #[test]
                fn rejects_invalid_schemes_authorities_ipv6_ports_fragments_and_whitespace(
                    port in 1u16..=65535,
                    bad_port_num in 65536u32..=99999,
                ) {
                    // Valid IPv6 authorities (with and without port).
                    prop_assert_eq!(HttpScheme::check("https://[::1]/v1"), Ok(()));
                    prop_assert_eq!(HttpScheme::check(&format!("http://[::1]:{port}/v1")), Ok(()));

                    // Whitespace, scheme, and fragment rejections.
                    prop_assert_eq!(HttpScheme::check("https://example.com/a b"), Err(HttpSchemeError::ContainsWhitespace));
                    prop_assert_eq!(HttpScheme::check("ftp://example.com/v1"), Err(HttpSchemeError::UnsupportedScheme));
                    prop_assert_eq!(HttpScheme::check("https://example.com/v1#frag"), Err(HttpSchemeError::ContainsFragment));

                    // Authority rejections: empty, userinfo, malformed IPv6, bad hostnames, bad ports.
                    prop_assert_eq!(HttpScheme::check("https:///v1"), Err(HttpSchemeError::MissingHost));
                    prop_assert_eq!(HttpScheme::check("https://:8080/v1"), Err(HttpSchemeError::MissingHost));
                    prop_assert_eq!(HttpScheme::check("https://user@example.com/v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://[::1/v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://[not-ipv6]/v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://[::1]extra/v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://[::1]:0/v1"), Err(HttpSchemeError::InvalidPort));
                    prop_assert_eq!(HttpScheme::check("https://example.com:80:90/v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://./v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://a..b/v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://-abc/v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://-abc:8080/v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://abc-/v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://a_b.com/v1"), Err(HttpSchemeError::InvalidHost));
                    prop_assert_eq!(HttpScheme::check("https://example.com:/v1"), Err(HttpSchemeError::InvalidPort));
                    prop_assert_eq!(HttpScheme::check("https://example.com:abc/v1"), Err(HttpSchemeError::InvalidPort));
                    prop_assert_eq!(HttpScheme::check("https://example.com:0/v1"), Err(HttpSchemeError::InvalidPort));
                    prop_assert_eq!(
                        HttpScheme::check(&format!("https://example.com:{bad_port_num}/v1")),
                        Err(HttpSchemeError::InvalidPort)
                    );
                }

                #[test]
                fn enforces_rfc_1035_label_and_hostname_length_bounds(
                    label_len in 1usize..=80,
                    tail_len in 55usize..=63,
                    trailing_dot in any::<bool>(),
                ) {
                    let single_label = "a".repeat(label_len);
                    let single_url = format!("https://{single_label}/v1");
                    prop_assert_eq!(HttpScheme::check(&single_url).is_ok(), label_len <= 63);
                    prop_assert_eq!(EndpointUrl::try_new(single_url).is_ok(), label_len <= 63);

                    let lbl63 = "a".repeat(63);
                    let base_host = format!("{lbl63}.{lbl63}.{lbl63}.{}", "b".repeat(tail_len));
                    let dot = if trailing_dot { "." } else { "" };
                    let total_url = format!("https://{base_host}{dot}/v1");
                    let expected_ok = base_host.len() <= 253;
                    prop_assert_eq!(HttpScheme::check(&total_url).is_ok(), expected_ok);
                    prop_assert_eq!(EndpointUrl::try_new(total_url).is_ok(), expected_ok);
                }
            }
        }
    }
}

mod endpoint_url {
    use super::*;

    mod responses_url {
        use super::*;

        proptest! {
            #[test]
            fn always_ends_with_single_slash_responses(
                https in any::<bool>(),
                host in "[a-z0-9]{1,8}(\\.[a-z0-9]{1,8}){0,2}",
                slashes in 0usize..=4,
                query in prop::option::of("[a-z0-9=&_-]{1,16}"),
            ) {
                let scheme = if https { "https://" } else { "http://" };
                let suffix = "/".repeat(slashes);
                let raw = match &query {
                    Some(q) => format!("{scheme}{host}/v1{suffix}?{q}"),
                    None => format!("{scheme}{host}/v1{suffix}"),
                };
                if let Ok(url) = EndpointUrl::try_new(raw) {
                    let computed = url.responses_url();
                    let expected = match &query {
                        Some(q) => format!("{scheme}{host}/v1/responses?{q}"),
                        None => format!("{scheme}{host}/v1/responses"),
                    };
                    prop_assert_eq!(
                        computed.as_ref().map(EndpointUrl::as_str).ok(),
                        Some(expected.as_str())
                    );
                }
            }

            #[test]
            fn gemini_generate_content_url_and_bearer_allowance_preserve_canonical_rules(
                model_tail in "[a-z0-9.-]{1,16}",
                prefixed in any::<bool>(),
                port in 1u16..=65535,
            ) {
                let model_raw = if prefixed { format!("models/{model_tail}") } else { model_tail.clone() };
                if let (Ok(base_plain), Ok(base_q), Ok(base_sse), Ok(model)) = (
                    EndpointUrl::try_new("https://generativelanguage.googleapis.com/v1beta/".to_owned()),
                    EndpointUrl::try_new("https://generativelanguage.googleapis.com/v1beta/?key=abc".to_owned()),
                    EndpointUrl::try_new("https://generativelanguage.googleapis.com/v1beta?alt=sse&x=1".to_owned()),
                    ModelName::try_new(model_raw),
                ) {
                    prop_assert_eq!(
                        base_plain.gemini_generate_content_url(&model, false).map(|u| u.as_str().to_owned()).ok(),
                        Some(format!("https://generativelanguage.googleapis.com/v1beta/models/{model_tail}:generateContent"))
                    );
                    prop_assert_eq!(
                        base_q.gemini_generate_content_url(&model, false).map(|u| u.as_str().to_owned()).ok(),
                        Some(format!("https://generativelanguage.googleapis.com/v1beta/models/{model_tail}:generateContent?key=abc"))
                    );
                    prop_assert_eq!(
                        base_plain.gemini_generate_content_url(&model, true).map(|u| u.as_str().to_owned()).ok(),
                        Some(format!("https://generativelanguage.googleapis.com/v1beta/models/{model_tail}:streamGenerateContent?alt=sse"))
                    );
                    prop_assert_eq!(
                        base_q.gemini_generate_content_url(&model, true).map(|u| u.as_str().to_owned()).ok(),
                        Some(format!("https://generativelanguage.googleapis.com/v1beta/models/{model_tail}:streamGenerateContent?key=abc&alt=sse"))
                    );
                    prop_assert_eq!(
                        base_sse.gemini_generate_content_url(&model, true).map(|u| u.as_str().to_owned()).ok(),
                        Some(format!("https://generativelanguage.googleapis.com/v1beta/models/{model_tail}:streamGenerateContent?alt=sse&x=1"))
                    );
                }

                for (url_str, allowed) in [
                    ("https://api.example.com/v1".to_owned(), true),
                    (format!("http://localhost:{port}/v1"), true),
                    ("http://LOCALHOST./v1".to_owned(), true),
                    (format!("http://127.0.0.1:{port}/v1"), true),
                    (format!("http://[::1]:{port}/v1"), true),
                    ("http://[::1]/v1".to_owned(), true),
                    ("http://example.com/v1".to_owned(), false),
                    ("http://[2001:db8::1]/v1".to_owned(), false),
                ] {
                    if let Ok(u) = EndpointUrl::try_new(url_str) {
                        prop_assert_eq!(u.allows_bearer_token(), allowed);
                    }
                }
            }
        }
    }
}

mod model_name {
    use super::*;

    fn is_allowed_byte(byte: u8) -> bool {
        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
    }

    proptest! {
        #[test]
        fn try_new_matches_trimmed_alphabet_and_bounds(raw in "[A-Za-z0-9._:/@ \\t-]{0,140}") {
            let trimmed = raw.trim_ascii().to_owned();
            let expected_ok = !trimmed.is_empty()
                && trimmed.len() <= 128
                && trimmed.bytes().all(is_allowed_byte);
            let result = ModelName::try_new(raw);
            prop_assert_eq!(result.is_ok(), expected_ok);
            if let Ok(name) = result {
                prop_assert_eq!(name.as_str(), trimmed.as_str());
            }
        }
    }
}

mod timeout_secs {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_inclusive_range(raw in any::<u16>()) {
            let expected_ok = (1..=600).contains(&raw);
            let parsed = NonZeroU16::new(raw).and_then(|nz| TimeoutSecs::try_new(nz).ok());
            prop_assert_eq!(parsed.is_some(), expected_ok);
            prop_assert_eq!(TimeoutSecs::from_str(&raw.to_string()).ok(), parsed);
            prop_assert!(TimeoutSecs::from_str("not-a-timeout").is_err());
            prop_assert_eq!(timeout_secs_from_u16(raw), parsed);
            let sat = timeout_secs_saturating_from_u16(raw);
            prop_assert_eq!(sat.as_u16(), raw.clamp(1, MAX_TIMEOUT_SECS));
            if let Some(secs) = parsed {
                prop_assert_eq!(secs.as_u16(), raw);
                prop_assert_eq!(secs.as_millis(), u64::from(raw) * 1_000);
            }
        }
    }
}

mod open_responses_config {
    use super::*;

    proptest! {
        #[test]
        fn debug_never_exposes_non_empty_bearer_token(
            secret in "tok-[a-zA-Z0-9]{8,24}",
            timeout_raw in 1u16..=600,
        ) {
            if let (Ok(url), Ok(http_url), Ok(model), Ok(token), Some(timeout), Ok(instr), Ok(cache_key), Ok(cached_name)) = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                EndpointUrl::try_new("http://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
                BearerToken::try_new(secret.clone()),
                timeout_secs_from_u16(timeout_raw),
                SystemInstructions::try_new("be helpful".to_owned()),
                PromptCacheKey::try_new("cache-k1".to_owned()),
                GeminiCachedContentName::try_new("cachedContents/abc123".to_owned()),
            ) {
                let pricing = TokenPricing::new(
                    MicrosPerMillionTokens::ZERO,
                    MicrosPerMillionTokens::ZERO,
                    MicrosPerMillionTokens::ZERO,
                );
                let cfg = OpenResponsesConfig::new(url.clone(), model.clone())
                    .with_timeout_secs(timeout)
                    .with_instructions(instr.clone())
                    .with_prompt_cache_key(cache_key)
                    .with_streaming(true)
                    .with_pricing(pricing)
                    .with_tools(ToolDefinitions::empty())
                    .with_bearer_token(token.clone());
                prop_assert!(cfg.is_ok());
                if let Ok(cfg) = cfg {
                    prop_assert_eq!(cfg.base_url(), &url);
                    prop_assert_eq!(cfg.bearer_token(), Some(&token));
                    prop_assert!(cfg.validate_responses_endpoint().is_ok());
                    let rendered = format!("{cfg:?}");
                    prop_assert!(!rendered.contains(&secret));
                    prop_assert!(rendered.contains("BearerToken(<redacted>)"));
                    if let Ok(encoded) = serde_json::to_string(&cfg) {
                        prop_assert!(!encoded.contains(&secret));
                        let round_trip: Result<OpenResponsesConfig, _> = serde_json::from_str(&encoded);
                        prop_assert!(round_trip.is_ok());
                    }
                }
                // Insecure HTTP endpoint rejects bearer_token via builder AND serde Deserialize.
                prop_assert_eq!(
                    OpenResponsesConfig::new(http_url.clone(), model.clone()).with_bearer_token(token),
                    Err(OpenResponsesConfigError::InsecureBearerEndpoint)
                );
                let insecure_json = format!(
                    r#"{{"base_url":"http://api.example.com/v1","model":"gpt-5.4","bearer_token":"{secret}"}}"#
                );
                prop_assert!(serde_json::from_str::<OpenResponsesConfig>(&insecure_json).is_err());
                let secure_json = format!(
                    r#"{{"base_url":"https://api.example.com/v1","model":"gpt-5.4","bearer_token":"{secret}"}}"#
                );
                prop_assert!(serde_json::from_str::<OpenResponsesConfig>(&secure_json).is_ok());

                // Full GeminiConfig builder, endpoint validators, Debug redaction, and serde round-trip.
                if let Ok(api_key) = GeminiApiKey::try_new(secret.clone()) {
                    let gcfg = GeminiConfig::new(url.clone(), model.clone())
                        .with_timeout_secs(timeout)
                        .with_instructions(instr)
                        .with_cached_content(cached_name)
                        .with_streaming(true)
                        .with_pricing(pricing)
                        .with_tools(ToolDefinitions::empty())
                        .with_api_key(api_key.clone());
                    prop_assert!(gcfg.is_ok());
                    if let Ok(gcfg) = gcfg {
                        prop_assert_eq!(gcfg.base_url(), &url);
                        prop_assert_eq!(gcfg.api_key(), Some(&api_key));
                        prop_assert!(gcfg.validate_generate_content_endpoint().is_ok());
                        prop_assert!(gcfg.validate_stream_generate_content_endpoint().is_ok());
                        prop_assert!(gcfg.validate_endpoint().is_ok());
                        let grendered = format!("{gcfg:?}");
                        prop_assert!(!grendered.contains(&secret));
                        prop_assert!(grendered.contains("GeminiApiKey(<redacted>)"));
                        if let Ok(gencoded) = serde_json::to_string(&gcfg) {
                            prop_assert!(!gencoded.contains(&secret));
                            let grt: Result<GeminiConfig, _> = serde_json::from_str(&gencoded);
                            prop_assert!(grt.is_ok());
                        }
                    }
                    prop_assert_eq!(
                        GeminiConfig::new(http_url, model).with_api_key(api_key),
                        Err(GeminiConfigError::InsecureApiKeyEndpoint)
                    );
                    let ginsecure = format!(
                        r#"{{"base_url":"http://api.example.com/v1","model":"gpt-5.4","api_key":"{secret}"}}"#
                    );
                    prop_assert!(serde_json::from_str::<GeminiConfig>(&ginsecure).is_err());
                    let gsecure = format!(
                        r#"{{"base_url":"https://api.example.com/v1","model":"gpt-5.4","api_key":"{secret}"}}"#
                    );
                    prop_assert!(serde_json::from_str::<GeminiConfig>(&gsecure).is_ok());
                }
            }
            prop_assert_eq!(super::timeout_secs_from_u16(0), None);
        }
    }
}
