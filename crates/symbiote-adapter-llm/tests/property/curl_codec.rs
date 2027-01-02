use core::str::FromStr;

use proptest::prelude::*;
use symbiote_adapter_cli::FakeProcessRunner;
use symbiote_adapter_llm::{
    BearerToken, CurlHttpTransport, EndpointUrl, GeminiApiKey, HttpBody, HttpHeader,
    HttpHeaderName, HttpHeaderPlainValue, HttpHeaders, HttpRequest, HttpTransport, TimeoutSecs,
};

fn reference_escape_curl_value(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '"' => out.push_str(r#"\""#),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '\t' => out.push_str(r"\t"),
            other => out.push(other),
        }
    }
    out
}

fn reference_unescape_curl_quoted(line: &str, key: &str) -> Result<String, String> {
    let prefix = format!("{key} = \"");
    let Some(rest) = line.strip_prefix(&prefix) else {
        return Err(format!("missing key prefix {prefix:?} in {line:?}"));
    };
    let Some(inner) = rest.strip_suffix('"') else {
        return Err(format!("missing closing quote in {line:?}"));
    };
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('t') => out.push('\t'),
                other => return Err(format!("unexpected escape sequence \\{other:?}")),
            }
        } else {
            out.push(ch);
        }
    }
    Ok(out)
}

fn record_stdin(request: &HttpRequest) -> Result<String, TestCaseError> {
    let mut runner = FakeProcessRunner::new();
    runner.push_stdout("{}\n200");
    let mut transport = CurlHttpTransport::new(runner);
    transport
        .post_json(request)
        .map_err(|err| TestCaseError::fail(format!("post_json failed: {err}")))?;
    let recorded = transport.runner().recorded();
    if recorded.len() != 1 {
        return Err(TestCaseError::fail(format!(
            "expected exactly 1 recorded command, got {}",
            recorded.len()
        )));
    }
    Ok(recorded[0].stdin.as_str().to_owned())
}

mod curl_config_value {
    use super::*;

    mod as_str {
        use super::*;

        proptest! {
            #[test]
            fn encodes_validated_text_for_every_variant(
                query in "[A-Za-z0-9=&_-]{1,16}",
                name_raw in "[A-Za-z0-9_-]{1,20}",
                plain_raw in "[A-Za-z0-9/_.,:=-]{1,20}",
                secret in "[A-Za-z0-9_-]{4,20}",
                body_raw in "[A-Za-z0-9{}:, _-]{1,24}",
            ) {
                let url_raw = format!("https://api.example.com/v1/responses?{query}");
                let url = EndpointUrl::from_str(&url_raw)
                    .map_err(|err| TestCaseError::fail(format!("url failed: {err}")))?;
                let name = HttpHeaderName::try_new(name_raw.clone())
                    .map_err(|err| TestCaseError::fail(format!("header name failed: {err}")))?;
                let plain = HttpHeaderPlainValue::try_new(plain_raw.clone())
                    .map_err(|err| TestCaseError::fail(format!("header value failed: {err}")))?;
                let bearer_raw = format!("sk-{secret}");
                let bearer = BearerToken::try_new(bearer_raw.clone())
                    .map_err(|err| TestCaseError::fail(format!("bearer failed: {err}")))?;
                let key_raw = format!("AIza-{secret}");
                let key = GeminiApiKey::try_new(key_raw.clone())
                    .map_err(|err| TestCaseError::fail(format!("api key failed: {err}")))?;
                let body = HttpBody::try_new(body_raw.clone())
                    .map_err(|err| TestCaseError::fail(format!("body failed: {err}")))?;
                let headers = HttpHeaders::try_new(vec![
                    HttpHeader::plain(name, plain),
                    HttpHeader::authorization_bearer(bearer),
                    HttpHeader::gemini_api_key(key),
                ])
                .map_err(|err| TestCaseError::fail(format!("headers failed: {err}")))?;

                let req = HttpRequest {
                    url,
                    headers,
                    body,
                    timeout_secs: TimeoutSecs::const_new::<30>(),
                };
                let cfg = record_stdin(&req)?;
                let lines: Vec<&str> = cfg.lines().collect();
                let expected_lines = if name_raw.eq_ignore_ascii_case("content-type") { 5 } else { 6 };
                prop_assert_eq!(lines.len(), expected_lines);
                prop_assert_eq!(
                    reference_unescape_curl_quoted(lines[0], "url"),
                    Ok(url_raw)
                );
                let offset = usize::from(!name_raw.eq_ignore_ascii_case("content-type"));
                prop_assert_eq!(
                    reference_unescape_curl_quoted(lines[1 + offset], "header"),
                    Ok(format!("{name_raw}: {plain_raw}"))
                );
                prop_assert_eq!(
                    reference_unescape_curl_quoted(lines[2 + offset], "header"),
                    Ok(format!("Authorization: Bearer {bearer_raw}"))
                );
                prop_assert_eq!(
                    reference_unescape_curl_quoted(lines[3 + offset], "header"),
                    Ok(format!("x-goog-api-key: {key_raw}"))
                );
                prop_assert_eq!(
                    reference_unescape_curl_quoted(lines[4 + offset], "data-raw"),
                    Ok(body_raw)
                );
            }
        }
    }
}

mod escape_curl_config_value {
    use super::*;

    proptest! {
        #[test]
        fn matches_independent_escape_and_unescape_oracle_for_all_validated_variants(
            query_raw in "[A-Za-z0-9\\\\\"=&_-]{1,16}",
            name_raw in "[A-Za-z0-9_-]{1,16}",
            plain_raw in "[A-Za-z0-9\\\\\"/_.,:=-]{1,16}",
            secret in "[A-Za-z0-9\\\\\"_-]{4,16}",
            body_raw in "[A-Za-z0-9\\\\\"\\n\\r\\té€{}:, _-]{1,24}",
        ) {
            let url_raw = format!("https://api.example.com/v1/responses?q={query_raw}");
            let url = EndpointUrl::from_str(&url_raw)
                .map_err(|err| TestCaseError::fail(format!("url failed: {err}")))?;
            let name = HttpHeaderName::try_new(name_raw.clone())
                .map_err(|err| TestCaseError::fail(format!("header name failed: {err}")))?;
            let plain = HttpHeaderPlainValue::try_new(plain_raw.clone())
                .map_err(|err| TestCaseError::fail(format!("header value failed: {err}")))?;
            let bearer_raw = format!("sk-{secret}");
            let bearer = BearerToken::try_new(bearer_raw.clone())
                .map_err(|err| TestCaseError::fail(format!("bearer failed: {err}")))?;
            let key_raw = format!("AIza-{secret}");
            let key = GeminiApiKey::try_new(key_raw.clone())
                .map_err(|err| TestCaseError::fail(format!("api key failed: {err}")))?;
            let body = HttpBody::try_new(body_raw.clone())
                .map_err(|err| TestCaseError::fail(format!("body failed: {err}")))?;
            let headers = HttpHeaders::try_new(vec![
                HttpHeader::plain(name, plain),
                HttpHeader::authorization_bearer(bearer),
                HttpHeader::gemini_api_key(key),
            ])
            .map_err(|err| TestCaseError::fail(format!("headers failed: {err}")))?;

            let req = HttpRequest {
                url,
                headers,
                body,
                timeout_secs: TimeoutSecs::const_new::<30>(),
            };
            let cfg = record_stdin(&req)?;
            prop_assert!(!cfg.contains('\0'));
            prop_assert!(!cfg.contains('\r'));
            prop_assert!(!cfg.contains('\t'));

            let lines: Vec<&str> = cfg.lines().collect();
            let offset = usize::from(!name_raw.eq_ignore_ascii_case("content-type"));
            prop_assert_eq!(lines.len(), 5 + offset);

            prop_assert_eq!(
                lines[0],
                format!("url = \"{}\"", reference_escape_curl_value(&url_raw))
            );
            prop_assert_eq!(
                reference_unescape_curl_quoted(lines[0], "url"),
                Ok(url_raw)
            );
            prop_assert_eq!(
                lines[1 + offset],
                format!(
                    "header = \"{}: {}\"",
                    reference_escape_curl_value(&name_raw),
                    reference_escape_curl_value(&plain_raw)
                )
            );
            prop_assert_eq!(
                reference_unescape_curl_quoted(lines[1 + offset], "header"),
                Ok(format!("{name_raw}: {plain_raw}"))
            );
            prop_assert_eq!(
                lines[2 + offset],
                format!(
                    "header = \"Authorization: Bearer {}\"",
                    reference_escape_curl_value(&bearer_raw)
                )
            );
            prop_assert_eq!(
                reference_unescape_curl_quoted(lines[2 + offset], "header"),
                Ok(format!("Authorization: Bearer {bearer_raw}"))
            );
            prop_assert_eq!(
                lines[3 + offset],
                format!(
                    "header = \"x-goog-api-key: {}\"",
                    reference_escape_curl_value(&key_raw)
                )
            );
            prop_assert_eq!(
                reference_unescape_curl_quoted(lines[3 + offset], "header"),
                Ok(format!("x-goog-api-key: {key_raw}"))
            );
            let escaped_body = reference_escape_curl_value(&body_raw);
            prop_assert!(escaped_body.len() <= 2 * body_raw.len());
            prop_assert_eq!(
                lines[4 + offset],
                format!("data-raw = \"{escaped_body}\"")
            );
            prop_assert_eq!(
                reference_unescape_curl_quoted(lines[4 + offset], "data-raw"),
                Ok(body_raw)
            );
        }
    }
}

mod build_curl_stdin_config {
    use super::*;

    proptest! {
        #[test]
        fn output_contains_no_nul_bytes_and_round_trips_all_request_fields(
            body_inner in "[a-zA-Z0-9\\\\\"\\n\\r\\t _-]{1,24}",
            trace_val in "[a-zA-Z0-9\\\\\"_-]{1,16}",
            secret in "[a-zA-Z0-9_-]{4,16}",
            include_content_type in any::<bool>(),
        ) {
            let url_raw = "https://api.example.com/v1/responses";
            let url = EndpointUrl::from_str(url_raw)
                .map_err(|err| TestCaseError::fail(format!("url failed: {err}")))?;
            let bearer_raw = format!("sk-{secret}");
            let bearer = BearerToken::from_str(&bearer_raw)
                .map_err(|err| TestCaseError::fail(format!("bearer failed: {err}")))?;
            let api_key_raw = format!("AIza-{secret}");
            let api_key = GeminiApiKey::from_str(&api_key_raw)
                .map_err(|err| TestCaseError::fail(format!("api key failed: {err}")))?;
            let trace_name = HttpHeaderName::from_str("X-Trace")
                .map_err(|err| TestCaseError::fail(format!("trace name failed: {err}")))?;
            let plain = HttpHeaderPlainValue::from_str(&trace_val)
                .map_err(|err| TestCaseError::fail(format!("trace val failed: {err}")))?;
            let body_raw = format!("{{\"m\":\"{body_inner}\"}}");
            let body = HttpBody::from_str(&body_raw)
                .map_err(|err| TestCaseError::fail(format!("body failed: {err}")))?;

            let mut raw_headers = vec![
                HttpHeader::plain(trace_name, plain),
                HttpHeader::authorization_bearer(bearer),
                HttpHeader::gemini_api_key(api_key),
            ];
            if include_content_type {
                raw_headers.push(HttpHeader::content_type_json());
            }
            let headers = HttpHeaders::try_new(raw_headers)
                .map_err(|err| TestCaseError::fail(format!("headers failed: {err}")))?;

            let req = HttpRequest {
                url,
                headers,
                body,
                timeout_secs: TimeoutSecs::const_new::<30>(),
            };
            let cfg = record_stdin(&req)?;
            prop_assert!(!cfg.contains('\0'));
            let lines: Vec<&str> = cfg.lines().collect();
            prop_assert_eq!(lines.len(), 6);
            prop_assert_eq!(
                reference_unescape_curl_quoted(lines[0], "url"),
                Ok(url_raw.to_owned())
            );
            let decoded_headers: Vec<String> = lines[1..5]
                .iter()
                .map(|line| {
                    reference_unescape_curl_quoted(line, "header")
                        .map_err(|err| TestCaseError::fail(format!("header unescape failed: {err}")))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let expected_headers = if include_content_type {
                vec![
                    format!("X-Trace: {trace_val}"),
                    format!("Authorization: Bearer {bearer_raw}"),
                    format!("x-goog-api-key: {api_key_raw}"),
                    "Content-Type: application/json".to_owned(),
                ]
            } else {
                vec![
                    "Content-Type: application/json".to_owned(),
                    format!("X-Trace: {trace_val}"),
                    format!("Authorization: Bearer {bearer_raw}"),
                    format!("x-goog-api-key: {api_key_raw}"),
                ]
            };
            prop_assert_eq!(decoded_headers, expected_headers);
            prop_assert_eq!(
                reference_unescape_curl_quoted(lines[5], "data-raw"),
                Ok(body_raw)
            );
        }
    }
}

mod build_curl_argv {
    use core::num::NonZeroU16;

    use symbiote_runtime::ManualClock;

    use super::*;

    proptest! {
        #[test]
        fn always_emits_globoff_and_canonical_argv_for_glob_bearing_urls(
            left in "[a-z0-9]{1,8}",
            right in "[a-z0-9]{1,8}",
            lo in 0u8..=4,
            hi in 5u8..=9,
            timeout_raw in 1u16..=600,
        ) {
            let url_raw = format!(
                "https://api.example.com/v1/items/[{lo}-{hi}]?region={{{left},{right}}}"
            );
            let url = EndpointUrl::from_str(&url_raw)
                .map_err(|err| TestCaseError::fail(format!("url failed: {err}")))?;
            let body = HttpBody::from_str(r#"{"ok":true}"#)
                .map_err(|err| TestCaseError::fail(format!("body failed: {err}")))?;
            let timeout_secs = NonZeroU16::new(timeout_raw)
                .and_then(|nz| TimeoutSecs::try_new(nz).ok())
                .ok_or_else(|| TestCaseError::fail("timeout construction failed"))?;
            let req = HttpRequest {
                url,
                headers: HttpHeaders::for_json_request(None),
                body,
                timeout_secs,
            };

            let mut runner = FakeProcessRunner::new();
            runner.push_stdout("{}\n200");
            let mut transport = CurlHttpTransport::with_clock(runner, ManualClock::new());
            transport
                .post_json(&req)
                .map_err(|err| TestCaseError::fail(format!("post_json failed: {err}")))?;
            let recorded = transport.runner().recorded();
            prop_assert_eq!(recorded.len(), 1);
            let spec = &recorded[0];
            let args: Vec<&str> =
                spec.args.iter().map(symbiote_adapter_cli::CommandArg::as_str).collect();
            let expected_timeout = timeout_raw.to_string();
            prop_assert_eq!(args.len(), 11);
            prop_assert_eq!(args[0], "-q");
            prop_assert_eq!(args[1], "-sS");
            prop_assert_eq!(args[2], "--globoff");
            prop_assert_eq!(args[3], "-X");
            prop_assert_eq!(args[4], "POST");
            prop_assert_eq!(args[5], "--max-time");
            prop_assert_eq!(args[6], expected_timeout.as_str());
            prop_assert_eq!(args[7], "--write-out");
            prop_assert_eq!(args[8], "\n%{http_code}");
            prop_assert_eq!(args[9], "-K");
            prop_assert_eq!(args[10], "-");
            let first_line = spec
                .stdin
                .as_str()
                .lines()
                .next()
                .ok_or_else(|| TestCaseError::fail("missing url config line"))?;
            prop_assert_eq!(reference_unescape_curl_quoted(first_line, "url"), Ok(url_raw));
        }
    }
}
