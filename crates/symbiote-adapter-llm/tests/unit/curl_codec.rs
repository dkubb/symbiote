use core::str::FromStr;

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

fn record_stdin(request: &HttpRequest) -> Result<String, String> {
    let mut runner = FakeProcessRunner::new();
    runner.push_stdout("{}\n200");
    let mut transport = CurlHttpTransport::new(runner);
    transport.post_json(request).map_err(|err| format!("post_json failed: {err}"))?;
    let recorded = transport.runner().recorded();
    if recorded.len() != 1 {
        return Err(format!("expected exactly 1 recorded command, got {}", recorded.len()));
    }
    Ok(recorded[0].stdin.as_str().to_owned())
}

mod curl_config_value {
    use super::*;

    mod as_str {
        use super::*;

        #[test]
        fn encodes_validated_text_for_all_curl_config_value_variants() {
            let checked = EndpointUrl::from_str("https://api.example.com/v1/responses?k=v")
                .ok()
                .zip(HttpHeaderName::try_new("X-Trace-Id").ok())
                .zip(HttpHeaderPlainValue::try_new("plain-value").ok())
                .zip(BearerToken::try_new("sk-secret-value").ok())
                .zip(GeminiApiKey::try_new("AIza-secret-key").ok())
                .zip(HttpBody::try_new(r#"{"ok":true}"#.to_owned()).ok())
                .and_then(|(((((url, name), plain), bearer), key), body)| {
                    let headers = HttpHeaders::try_new(vec![
                        HttpHeader::plain(name, plain),
                        HttpHeader::authorization_bearer(bearer),
                        HttpHeader::gemini_api_key(key),
                    ])
                    .ok()?;
                    let req = HttpRequest {
                        url,
                        headers,
                        body,
                        timeout_secs: TimeoutSecs::const_new::<30>(),
                    };
                    let cfg = record_stdin(&req).ok()?;
                    let lines: Vec<&str> = cfg.lines().collect();
                    assert_eq!(lines.len(), 6);
                    assert_eq!(
                        reference_unescape_curl_quoted(lines[0], "url").as_deref(),
                        Ok("https://api.example.com/v1/responses?k=v")
                    );
                    assert_eq!(
                        reference_unescape_curl_quoted(lines[1], "header").as_deref(),
                        Ok("Content-Type: application/json")
                    );
                    assert_eq!(
                        reference_unescape_curl_quoted(lines[2], "header").as_deref(),
                        Ok("X-Trace-Id: plain-value")
                    );
                    assert_eq!(
                        reference_unescape_curl_quoted(lines[3], "header").as_deref(),
                        Ok("Authorization: Bearer sk-secret-value")
                    );
                    assert_eq!(
                        reference_unescape_curl_quoted(lines[4], "header").as_deref(),
                        Ok("x-goog-api-key: AIza-secret-key")
                    );
                    assert_eq!(
                        reference_unescape_curl_quoted(lines[5], "data-raw").as_deref(),
                        Ok(r#"{"ok":true}"#)
                    );
                    Some(())
                });
            assert_eq!(checked, Some(()));
        }
    }
}

mod escape_curl_config_value {
    use super::*;

    #[test]
    fn escapes_all_validated_curl_config_value_variants_matching_oracle() {
        let url_raw = "https://api.example.com/v1/responses?q=\"quoted\"\\slash";
        let plain_raw = "val\"with\\slash";
        let bearer_raw = "sk-tok\"\\1";
        let key_raw = "AIza-key\"\\2";
        let body_raw = "a\\b\"c\nd\re\tf-é-€";

        let checked = EndpointUrl::from_str(url_raw)
            .ok()
            .zip(HttpHeaderName::try_new("X-Trace").ok())
            .zip(HttpHeaderPlainValue::try_new(plain_raw).ok())
            .zip(BearerToken::try_new(bearer_raw).ok())
            .zip(GeminiApiKey::try_new(key_raw).ok())
            .zip(HttpBody::try_new(body_raw.to_owned()).ok())
            .and_then(|(((((url, name), plain), bearer), key), body)| {
                let headers = HttpHeaders::try_new(vec![
                    HttpHeader::plain(name, plain),
                    HttpHeader::authorization_bearer(bearer),
                    HttpHeader::gemini_api_key(key),
                ])
                .ok()?;
                let req = HttpRequest {
                    url,
                    headers,
                    body,
                    timeout_secs: TimeoutSecs::const_new::<30>(),
                };
                let cfg = record_stdin(&req).ok()?;
                assert!(!cfg.contains('\0'));
                let lines: Vec<&str> = cfg.lines().collect();
                assert_eq!(lines.len(), 6);
                assert_eq!(lines[0], format!("url = \"{}\"", reference_escape_curl_value(url_raw)));
                assert_eq!(
                    lines[2],
                    format!("header = \"X-Trace: {}\"", reference_escape_curl_value(plain_raw))
                );
                assert_eq!(
                    lines[3],
                    format!(
                        "header = \"Authorization: Bearer {}\"",
                        reference_escape_curl_value(bearer_raw)
                    )
                );
                assert_eq!(
                    lines[4],
                    format!(
                        "header = \"x-goog-api-key: {}\"",
                        reference_escape_curl_value(key_raw)
                    )
                );
                assert_eq!(
                    lines[5],
                    format!("data-raw = \"{}\"", reference_escape_curl_value(body_raw))
                );
                assert_eq!(reference_unescape_curl_quoted(lines[0], "url").as_deref(), Ok(url_raw));
                assert_eq!(
                    reference_unescape_curl_quoted(lines[5], "data-raw").as_deref(),
                    Ok(body_raw)
                );
                Some(())
            });
        assert_eq!(checked, Some(()));
    }
}

mod build_curl_stdin_config {
    use super::*;

    #[test]
    fn encodes_url_headers_and_body_without_nul_and_injects_default_content_type() {
        let checked = EndpointUrl::from_str("https://api.example.com/v1/responses")
            .ok()
            .zip(BearerToken::from_str("sk-bearer-token").ok())
            .zip(GeminiApiKey::from_str("AIza-api-key").ok())
            .zip(HttpHeaderName::from_str("X-Trace").ok())
            .zip(HttpHeaderPlainValue::from_str("val\"with\\slash").ok())
            .zip(HttpBody::from_str("{\"a\":\"b\\c\nd\re\tf\"}").ok())
            .and_then(|(((((url, bearer), api_key), trace_name), trace_val), body)| {
                let headers = HttpHeaders::try_new(vec![
                    HttpHeader::plain(trace_name, trace_val),
                    HttpHeader::authorization_bearer(bearer),
                    HttpHeader::gemini_api_key(api_key),
                ])
                .ok()?;
                let req = HttpRequest {
                    url: url.clone(),
                    headers,
                    body: body.clone(),
                    timeout_secs: TimeoutSecs::const_new::<30>(),
                };
                let cfg = record_stdin(&req).ok()?;
                assert!(!cfg.contains('\0'));
                assert!(cfg.contains("url = \"https://api.example.com/v1/responses\"\n"));
                assert!(cfg.contains("header = \"Content-Type: application/json\"\n"));
                assert!(cfg.contains("header = \"X-Trace: val\\\"with\\\\slash\"\n"));
                assert!(cfg.contains("header = \"Authorization: Bearer sk-bearer-token\"\n"));
                assert!(cfg.contains("header = \"x-goog-api-key: AIza-api-key\"\n"));
                assert!(cfg.contains("data-raw = \"{\\\"a\\\":\\\"b\\\\c\\nd\\re\\tf\\\"}\"\n"));

                let explicit_ct = HttpRequest {
                    url,
                    headers: HttpHeaders::for_json_request(None),
                    body,
                    timeout_secs: TimeoutSecs::const_new::<30>(),
                };
                let explicit_cfg = record_stdin(&explicit_ct).ok()?;
                assert_eq!(explicit_cfg.matches("Content-Type: application/json").count(), 1);
                Some(())
            });
        assert_eq!(checked, Some(()));
    }
}
