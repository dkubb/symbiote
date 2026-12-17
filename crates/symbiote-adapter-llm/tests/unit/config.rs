use core::num::NonZeroU16;
use core::str::FromStr;

use verin::Predicate;

use super::{
    BearerToken, DEFAULT_TIMEOUT_SECS, EndpointUrl, GeminiApiKey, GeminiCachedContentError,
    GeminiCachedContentName, GeminiCachedContentPredicate, GeminiConfig, GeminiConfigError,
    HttpScheme, HttpSchemeError, MAX_TIMEOUT_SECS, ModelName, OpenResponsesConfig, PromptCacheKey,
    SystemInstructions, TimeoutSecs, timeout_secs_from_u16, timeout_secs_saturating_from_u16,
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

    #[test]
    fn validates_trims_and_serializes_bounds() {
        let url = EndpointUrl::try_new("  https://api.example.com/v1/  ".to_owned());
        assert_eq!(url.as_ref().map(EndpointUrl::as_str), Ok("https://api.example.com/v1/"));
        assert_eq!(
            url.as_ref().map(ToString::to_string).as_deref(),
            Ok("https://api.example.com/v1/")
        );
        assert_eq!(
            EndpointUrl::from_str("http://a").as_ref().map(EndpointUrl::as_str),
            Ok("http://a")
        );
        assert_eq!(
            EndpointUrl::try_from("http://localhost:8080").as_ref().map(EndpointUrl::as_str),
            Ok("http://localhost:8080")
        );
        for bad in [
            "http://".to_owned(),
            "ftp://example.com".to_owned(),
            "https://example.com/\nline".to_owned(),
            "https://example.com/ has space".to_owned(),
            format!("https://example.com/{}", "a".repeat(2040)),
        ] {
            let err = EndpointUrl::try_new(bad);
            assert!(err.as_ref().is_err_and(|e| !e.to_string().is_empty()));
        }

        let encoded = url.as_ref().ok().and_then(|u| serde_json::to_string(u).ok());
        assert_eq!(encoded.as_deref(), Some("\"https://api.example.com/v1/\""));
        assert_eq!(
            serde_json::from_str::<EndpointUrl>("\"https://api.example.com/v1/\"").ok(),
            url.ok()
        );
        assert!(serde_json::from_str::<EndpointUrl>("\"ftp://bad.example\"").is_err());
        assert!(schemars::schema_for!(EndpointUrl).as_object().is_some());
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
