use core::num::NonZeroU16;

use proptest::prelude::*;
use verin::Predicate;

use super::{BearerToken, EndpointUrl, HttpScheme, ModelName, OpenResponsesConfig, TimeoutSecs};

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
            }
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
        ) {
            if let (Ok(url), Ok(model), Ok(token)) = (
                EndpointUrl::try_new("https://api.example.com/v1".to_owned()),
                ModelName::try_new("gpt-5.4".to_owned()),
                BearerToken::try_new(secret.clone()),
            ) {
                let cfg = OpenResponsesConfig::new(url, model).with_bearer_token(token);
                prop_assert!(cfg.is_ok());
                if let Ok(cfg) = cfg {
                    let rendered = format!("{cfg:?}");
                    prop_assert!(!rendered.contains(&secret));
                    prop_assert!(rendered.contains("BearerToken(<redacted>)"));
                    if let Ok(encoded) = serde_json::to_string(&cfg) {
                        prop_assert!(!encoded.contains(&secret));
                    }
                }
            }
        }
    }
}
