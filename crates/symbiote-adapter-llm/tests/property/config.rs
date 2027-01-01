use core::borrow::Borrow as _;
use core::num::NonZeroU16;
use core::str::FromStr as _;

use proptest::prelude::*;
use schemars::JsonSchema as _;
use verin::Predicate;

use super::{
    BearerToken, EndpointUrl, EndpointUrlError, GeminiApiKey, GeminiCachedContentError,
    GeminiCachedContentName, GeminiCachedContentPredicate, GeminiConfig, GeminiConfigError,
    HttpScheme, HttpSchemeError, MAX_TIMEOUT_SECS, ModelName, OpenResponsesConfig,
    OpenResponsesConfigError, PromptCacheKey, SystemInstructions, TimeoutSecs,
    timeout_secs_from_u16, timeout_secs_saturating_from_u16,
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

    mod expose_secret {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_trimmed_printable_ascii_secret(
                secret in "tok-[a-zA-Z0-9_.-]{1,32}",
                lead in "[ \\t\\r\\n]{0,3}",
                trail in "[ \\t\\r\\n]{0,3}",
            ) {
                let token = BearerToken::try_new(format!("{lead}{secret}{trail}"))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(token.expose_secret(), secret.as_str());
                prop_assert!(token.expose_secret().bytes().all(|b| (0x20..=0x7e).contains(&b)));
            }
        }
    }
}

mod gemini_api_key {
    use super::*;

    mod expose_secret {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_trimmed_printable_ascii_secret(
                secret in "AIza-[a-zA-Z0-9_.-]{1,32}",
                lead in "[ \\t\\r\\n]{0,3}",
                trail in "[ \\t\\r\\n]{0,3}",
            ) {
                let key = GeminiApiKey::try_new(format!("{lead}{secret}{trail}"))
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(key.expose_secret(), secret.as_str());
                prop_assert!(key.expose_secret().bytes().all(|b| (0x20..=0x7e).contains(&b)));
            }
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

    fn url_of_len(len: usize, fill: char) -> String {
        let prefix = "http://a/";
        if len <= 7 {
            "http://".to_owned()
        } else if len == 8 {
            "http://a".to_owned()
        } else {
            let mut out = String::with_capacity(len);
            out.push_str(prefix);
            for _ in 0..(len - prefix.len()) {
                out.push(fill);
            }
            out
        }
    }

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn enforces_exact_byte_bounds_printable_ascii_nul_and_scheme(
                len in prop_oneof![Just(7usize), Just(8), Just(2047), Just(2048), Just(2049)],
                fill in prop_oneof![Just('a'), Just('x'), Just('9')],
                host in "[a-z0-9]{1,8}",
            ) {
                let candidate = url_of_len(len, fill);
                prop_assert_eq!(candidate.len(), len);
                let parsed = EndpointUrl::try_new(candidate.clone());
                if (8..=2048).contains(&len) {
                    prop_assert_eq!(parsed.as_ref().map(EndpointUrl::as_str), Ok(candidate.as_str()));
                } else {
                    prop_assert_eq!(parsed, Err(EndpointUrlError::ByteLen { actual: len }));
                }
                let nul_offset = "https://".len() + host.len() + ".example/".len();
                prop_assert_eq!(
                    EndpointUrl::try_new(format!("https://{host}.example/\0bad")),
                    Err(EndpointUrlError::InvalidChar { byte_offset: nul_offset, ch: '\0' })
                );
                prop_assert_eq!(
                    EndpointUrl::try_new(format!("https://{host}.example/é")),
                    Err(EndpointUrlError::InvalidChar { byte_offset: nul_offset, ch: 'é' })
                );
                prop_assert_eq!(
                    EndpointUrl::try_new(format!("ftp://{host}.example/v1")),
                    Err(EndpointUrlError::HttpScheme(HttpSchemeError::UnsupportedScheme))
                );
                prop_assert_eq!(
                    EndpointUrl::try_new("https://".to_owned()),
                    Err(EndpointUrlError::HttpScheme(HttpSchemeError::MissingHost))
                );
                prop_assert_eq!(
                    EndpointUrl::try_new(format!("https:///{host}")),
                    Err(EndpointUrlError::HttpScheme(HttpSchemeError::MissingHost))
                );
                prop_assert_eq!(
                    EndpointUrl::try_new(format!("http:///{host}")),
                    Err(EndpointUrlError::HttpScheme(HttpSchemeError::MissingHost))
                );
                prop_assert_eq!(
                    EndpointUrl::try_new(format!("https://{host}.example/a b")),
                    Err(EndpointUrlError::HttpScheme(HttpSchemeError::ContainsWhitespace))
                );
                prop_assert_eq!(
                    EndpointUrl::try_new(format!("https://:@{host}.example")),
                    Err(EndpointUrlError::HttpScheme(HttpSchemeError::InvalidHost))
                );
                prop_assert_eq!(
                    EndpointUrl::try_new(format!("https://:{host}@{host}.example")),
                    Err(EndpointUrlError::HttpScheme(HttpSchemeError::InvalidHost))
                );
                prop_assert_eq!(
                    EndpointUrl::try_new("https://:8080".to_owned()),
                    Err(EndpointUrlError::HttpScheme(HttpSchemeError::MissingHost))
                );
            }
        }
    }

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn returns_exact_validated_url(host in "[a-z0-9]{1,12}") {
                let raw = format!("https://{host}.example/v1");
                let url = EndpointUrl::try_new(raw.clone())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(url.as_str(), raw.as_str());
            }
        }
    }

    mod as_inner {
        use super::*;

        proptest! {
            #[test]
            fn borrows_exact_validated_string(host in "[a-z0-9]{1,12}") {
                let raw = format!("https://{host}.example/v1");
                let url = EndpointUrl::try_new(raw.clone())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(url.as_inner().as_str(), raw.as_str());
            }
        }
    }

    mod into_inner {
        use super::*;

        proptest! {
            #[test]
            fn recovers_exact_validated_string(host in "[a-z0-9]{1,12}") {
                let raw = format!("https://{host}.example/v1");
                let url = EndpointUrl::try_new(raw.clone())
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                prop_assert_eq!(url.into_inner(), raw);
            }
        }
    }

    mod clone {
        use super::*;

        proptest! {
            #[test]
            fn clones_equal_url(host in "[a-z0-9]{1,12}") {
                let raw = format!("https://{host}.example/v1");
                let url = EndpointUrl::try_new(raw)
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let cloned = url.clone();
                prop_assert_eq!(cloned, url);
            }
        }
    }

    mod as_ref {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn matches_as_str(host in "[a-z0-9]{1,12}") {
                    let raw = format!("https://{host}.example/v1");
                    let url = EndpointUrl::try_new(raw.clone())
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    let borrowed: &str = url.as_ref();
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
                fn matches_as_str(host in "[a-z0-9]{1,12}") {
                    let raw = format!("https://{host}.example/v1");
                    let url = EndpointUrl::try_new(raw.clone())
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    let borrowed: &str = url.borrow();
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
                    fn displays_exact_url(host in "[a-z0-9]{1,12}") {
                        let raw = format!("https://{host}.example/v1");
                        let url = EndpointUrl::try_new(raw.clone())
                            .map_err(|err| TestCaseError::fail(err.to_string()))?;
                        prop_assert_eq!(url.to_string(), raw);
                    }
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn validates_canonical_and_padded_bounds_ascii_nul_and_scheme(
                len in prop_oneof![Just(7usize), Just(8), Just(2047), Just(2048), Just(2049)],
                fill in prop_oneof![Just('a'), Just('z')],
                lead in "[ \\t\\r\\n]{0,3}",
                trail in "[ \\t\\r\\n]{0,3}",
                host in "[a-z0-9]{1,8}",
            ) {
                let canonical = url_of_len(len, fill);
                let padded = format!("{lead}{canonical}{trail}");
                for input in [&canonical, &padded] {
                    let parsed = EndpointUrl::from_str(input);
                    if (8..=2048).contains(&len) {
                        let url = parsed.map_err(|err| TestCaseError::fail(err.to_string()))?;
                        prop_assert_eq!(url.as_str(), canonical.as_str());
                    } else {
                        prop_assert_eq!(parsed, Err(EndpointUrlError::ByteLen { actual: len }));
                    }
                }

                let nul_offset = "https://".len() + host.len() + ".example/".len();
                let nul_raw = format!("{lead}https://{host}.example/\0bad{trail}");
                prop_assert_eq!(
                    EndpointUrl::from_str(&nul_raw),
                    Err(EndpointUrlError::InvalidChar { byte_offset: nul_offset, ch: '\0' })
                );
                let non_ascii_raw = format!("{lead}https://{host}.example/é{trail}");
                prop_assert_eq!(
                    EndpointUrl::from_str(&non_ascii_raw),
                    Err(EndpointUrlError::InvalidChar { byte_offset: nul_offset, ch: 'é' })
                );
                let bad_scheme_raw = format!("{lead}ftp://{host}.example/v1{trail}");
                prop_assert_eq!(
                    EndpointUrl::from_str(&bad_scheme_raw),
                    Err(EndpointUrlError::HttpScheme(HttpSchemeError::UnsupportedScheme))
                );
                for edge in [
                    format!("{lead}https://:@{host}.example{trail}"),
                    format!("{lead}https://:{host}@{host}.example{trail}"),
                    format!("{lead}https://:8080{trail}"),
                ] {
                    prop_assert_eq!(
                        EndpointUrl::from_str(&edge),
                        EndpointUrl::try_new(edge.clone())
                    );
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
                fn matches_try_new(host in "[a-z0-9]{1,12}") {
                    let raw = format!("https://{host}.example/v1");
                    prop_assert_eq!(EndpointUrl::try_from(raw.clone()), EndpointUrl::try_new(raw));
                }
            }
        }

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn matches_from_str(host in "[a-z0-9]{1,12}") {
                    let raw = format!("https://{host}.example/v1");
                    prop_assert_eq!(EndpointUrl::try_from(raw.as_str()), EndpointUrl::from_str(&raw));
                    let nul_offset = "https://".len() + host.len() + ".example/".len();
                    let nul_raw = format!("https://{host}.example/\0bad");
                    prop_assert_eq!(
                        EndpointUrl::try_from(nul_raw.as_str()),
                        Err(EndpointUrlError::InvalidChar { byte_offset: nul_offset, ch: '\0' })
                    );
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
                fn serializes_identically_to_raw_string(host in "[a-z0-9]{1,12}") {
                    let raw = format!("https://{host}.example/v1");
                    let url = EndpointUrl::try_new(raw.clone())
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    prop_assert_eq!(
                        serde_json::to_string(&url).ok(),
                        serde_json::to_string(&raw).ok()
                    );
                }
            }
        }

        mod deserialize {
            use super::*;

            proptest! {
                #[test]
                fn enforces_exact_bounds_round_trips_generated_urls_and_hides_canaries(
                    len in prop_oneof![Just(7usize), Just(8), Just(2047), Just(2048), Just(2049)],
                    fill in prop_oneof![Just('a'), Just('b')],
                    lead in "[ \\t\\r\\n]{0,3}",
                    trail in "[ \\t\\r\\n]{0,3}",
                    https in any::<bool>(),
                    host in "[a-z0-9]{1,10}",
                    path in "[a-z0-9/_-]{0,16}",
                    left in "[a-z0-9]{3,10}",
                    right in "[a-z0-9]{3,10}",
                ) {
                    let canonical = url_of_len(len, fill);
                    let padded = format!("{lead}{canonical}{trail}");
                    let canonical_json = serde_json::to_string(&canonical)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    for input in [&canonical, &padded] {
                        let json = serde_json::to_string(input)
                            .map_err(|err| TestCaseError::fail(err.to_string()))?;
                        let decoded = serde_json::from_str::<EndpointUrl>(&json);
                        if (8..=2048).contains(&len) {
                            let url = decoded
                                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                            prop_assert_eq!(url.as_str(), canonical.as_str());
                            let serialized = serde_json::to_string(&url)
                                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                            prop_assert_eq!(&serialized, &canonical_json);
                            let round_tripped = serde_json::from_str::<EndpointUrl>(&serialized)
                                .map_err(|err| TestCaseError::fail(err.to_string()))?;
                            prop_assert_eq!(&round_tripped, &url);
                        } else {
                            prop_assert!(decoded.is_err());
                        }
                    }

                    let scheme = if https { "https://" } else { "http://" };
                    let generated_raw = format!("{scheme}{host}.example/{path}");
                    let generated = EndpointUrl::try_new(generated_raw.clone())
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    let encoded = serde_json::to_string(&generated)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    let round_tripped = serde_json::from_str::<EndpointUrl>(&encoded)
                        .map_err(|err| TestCaseError::fail(err.to_string()))?;
                    prop_assert_eq!(&round_tripped, &generated);
                    prop_assert_eq!(round_tripped.as_str(), generated_raw.as_str());

                    let pref = format!("pref-{left}-guard");
                    let suff = format!("suff-{right}-guard");
                    let over_with_nul = format!(
                        "https://{pref}.example/{}\0",
                        "x".repeat(2049 - ("https://.example/\0".len() + pref.len()))
                    );
                    let bad_cases = [
                        format!("ftp://{pref}.example/{suff}"),
                        format!("https://{pref}.example/\0{suff}"),
                        format!("https://{pref}.example/é-{suff}"),
                        format!("ftp://{pref}.example/a b-{suff}"),
                        format!("https:///a b-{pref}-{suff}"),
                        format!("ftp://{pref}.example/\0{suff}"),
                        over_with_nul,
                    ];
                    for bad_raw in &bad_cases {
                        let Err(via_try_new) = EndpointUrl::try_new(bad_raw.clone()) else {
                            return Err(TestCaseError::fail("expected try_new rejection"));
                        };
                        prop_assert_eq!(EndpointUrl::from_str(bad_raw), Err(via_try_new));
                        prop_assert_eq!(EndpointUrl::try_from(bad_raw.as_str()), Err(via_try_new));
                        prop_assert_eq!(EndpointUrl::try_from(bad_raw.clone()), Err(via_try_new));
                        let bad_json = serde_json::to_string(bad_raw)
                            .map_err(|err| TestCaseError::fail(err.to_string()))?;
                        let rejected = serde_json::from_str::<EndpointUrl>(&bad_json);
                        let Err(err) = rejected else {
                            return Err(TestCaseError::fail("expected invalid EndpointUrl rejection"));
                        };
                        let msg = err.to_string();
                        prop_assert_eq!(&msg, &via_try_new.to_string());
                        prop_assert!(!msg.contains(&pref), "{msg}");
                        prop_assert!(!msg.contains(&suff), "{msg}");
                        prop_assert!(!msg.contains('é'), "{msg}");
                    }
                    prop_assert!(serde_json::from_str::<EndpointUrl>("123").is_err());
                }
            }
        }
    }

    mod schemars {
        mod json_schema {
            mod inline_schema {
                use super::super::super::*;

                proptest! {
                    #[test]
                    fn marks_endpoint_url_schema_inline(_seed in 0u8..=4u8) {
                        prop_assert!(EndpointUrl::inline_schema());
                    }
                }
            }

            mod schema_name {
                use super::super::super::*;

                proptest! {
                    #[test]
                    fn reports_canonical_schema_name(_seed in 0u8..=4u8) {
                        let name = EndpointUrl::schema_name();
                        prop_assert_eq!(name.as_ref(), "EndpointUrl");
                    }
                }
            }

            mod schema_id {
                use super::super::super::*;

                proptest! {
                    #[test]
                    fn reports_canonical_schema_id(_seed in 0u8..=4u8) {
                        let id = EndpointUrl::schema_id();
                        prop_assert_eq!(id.as_ref(), "symbiote_adapter_llm::EndpointUrl");
                    }
                }
            }

            use super::super::*;

            proptest! {
                #[test]
                fn delegates_to_printable_line_schema_matching_validator(
                    lead_ws in 0usize..=65,
                    trail_ws in 0usize..=65,
                    body_len in prop_oneof![Just(8usize), Just(64), Just(2047), Just(2048)],
                ) {
                    let mut gen_endpoint = ::schemars::SchemaGenerator::default();
                    let mut gen_inner = ::schemars::SchemaGenerator::default();
                    prop_assert_eq!(
                        EndpointUrl::json_schema(&mut gen_endpoint),
                        crate::config::ValidEndpointUrlStr::json_schema(&mut gen_inner)
                    );

                    let schema = ::schemars::schema_for!(EndpointUrl);
                    let obj = schema.as_object();
                    prop_assert_eq!(
                        obj.and_then(|m| m.get("title")).and_then(serde_json::Value::as_str),
                        Some("EndpointUrl")
                    );
                    prop_assert_eq!(
                        obj.and_then(|m| m.get("type")).and_then(serde_json::Value::as_str),
                        Some("string")
                    );
                    prop_assert_eq!(
                        obj.and_then(|m| m.get("minLength"))
                            .and_then(serde_json::Value::as_u64),
                        Some(8)
                    );
                    prop_assert_eq!(
                        obj.and_then(|m| m.get("maxLength"))
                            .and_then(serde_json::Value::as_u64),
                        Some(2112)
                    );
                    prop_assert_eq!(
                        obj.and_then(|m| m.get("pattern")).and_then(serde_json::Value::as_str),
                        Some(r"^[\x09\x0a\x0c\x0d ]*(?:[!-~](?:[ ]*[!-~])*[\x09\x0a\x0c\x0d ]*)?$")
                    );

                    let ser_schema = ::schemars::generate::SchemaSettings::draft2020_12()
                        .for_serialize()
                        .into_generator()
                        .into_root_schema_for::<EndpointUrl>();
                    let ser_obj = ser_schema.as_object();
                    prop_assert_eq!(
                        ser_obj
                            .and_then(|m| m.get("maxLength"))
                            .and_then(serde_json::Value::as_u64),
                        Some(2048)
                    );
                    prop_assert_eq!(
                        ser_obj
                            .and_then(|m| m.get("pattern"))
                            .and_then(serde_json::Value::as_str),
                        Some("^[ -~]*$")
                    );

                    let url = if body_len == 8 {
                        "http://a".to_owned()
                    } else {
                        format!("http://a/{}", "x".repeat(body_len - 9))
                    };
                    let padded = format!("{}{url}{}", " ".repeat(lead_ws), " ".repeat(trail_ws));
                    let json = serde_json::to_string(&padded).ok();
                    prop_assert!(json.is_some());
                    if let Some(encoded) = json {
                        let decoded = serde_json::from_str::<EndpointUrl>(&encoded);
                        if padded.len() <= 2112 {
                            prop_assert!(decoded.is_ok());
                            if let Ok(parsed) = decoded {
                                prop_assert_eq!(parsed.as_str(), url.as_str());
                                let serialized = serde_json::to_value(&parsed).ok();
                                prop_assert_eq!(
                                    serialized.as_ref().and_then(serde_json::Value::as_str),
                                    Some(url.as_str())
                                );
                                prop_assert!(parsed.as_str().len() <= 2048);
                            }
                        } else {
                            prop_assert!(decoded.is_err());
                        }
                    }

                    // Pin the exact 2112 / 2113-byte ingress slack boundary.
                    let max_url = format!("http://a/{}", "x".repeat(2048 - 9));
                    let at_cap = format!("{}{max_url}", " ".repeat(64));
                    let over_cap = format!("{}{max_url}", " ".repeat(65));
                    let at_cap_json = serde_json::to_string(&at_cap).ok();
                    let over_cap_json = serde_json::to_string(&over_cap).ok();
                    let at_cap_ok = at_cap_json.as_deref().is_some_and(|raw| {
                        serde_json::from_str::<EndpointUrl>(raw)
                            .is_ok_and(|parsed| parsed.as_str() == max_url)
                    });
                    let over_cap_rejected = over_cap_json
                        .as_deref()
                        .is_some_and(|raw| serde_json::from_str::<EndpointUrl>(raw).is_err());
                    prop_assert!(at_cap_ok);
                    prop_assert!(over_cap_rejected);
                }
            }
        }
    }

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
                let url = match EndpointUrl::try_new(raw) {
                    Ok(url) => url,
                    Err(err) => return Err(TestCaseError::fail(format!("valid url failed: {err}"))),
                };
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
