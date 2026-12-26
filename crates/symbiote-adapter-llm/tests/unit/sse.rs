use super::{MAX_SSE_EVENTS, SseEvent, SseFailureClass, SseParseError, parse_sse_events};

mod sse_parse_error {
    use super::*;

    #[test]
    fn displays_and_classifies_all_variants() {
        let variants = [
            (SseParseError::EmptyStream, SseFailureClass::Incomplete),
            (SseParseError::MalformedLine("bad".to_owned()), SseFailureClass::Malformed),
            (SseParseError::TooManyEvents { max: MAX_SSE_EVENTS }, SseFailureClass::Malformed),
        ];
        for (err, expected_class) in variants {
            assert_eq!(err.failure_class(), expected_class);
            assert_ne!(format!("{expected_class:?}"), "");
            assert_ne!(err.to_string(), "");
            let dyn_err: &dyn core::error::Error = &err;
            assert_eq!(dyn_err.to_string(), err.to_string());
        }
    }
}

mod parse_sse_events {
    use super::*;

    #[test]
    fn parses_crlf_multiline_comments_control_fields_and_done_sentinel() {
        let raw = concat!(
            ": keep-alive comment\r\n",
            "id: 1\r\n",
            "retry: 1000\r\n",
            "event: response.output_text.delta\r\n",
            "data: {\"part\":1}\r\n",
            "data: {\"part\":2}\r\n",
            "\r\n",
            "event: ignored_empty\r\n",
            "\r\n",
            "data:{\"final\":true}\n",
            "\n",
            "data: [DONE]\n",
            "data: {\"trailing\":\"ignored\"}\n",
        );

        let parsed = parse_sse_events(raw);
        assert_eq!(
            parsed,
            Ok(vec![
                SseEvent {
                    event: Some("response.output_text.delta".to_owned()),
                    data: "{\"part\":1}\n{\"part\":2}".to_owned(),
                },
                SseEvent { event: None, data: "{\"final\":true}".to_owned() },
            ])
        );

        // Trailing event without final blank line is flushed on EOF.
        assert_eq!(
            parse_sse_events("data: {\"eof\":true}"),
            Ok(vec![SseEvent { event: None, data: "{\"eof\":true}".to_owned() }])
        );
    }

    #[test]
    fn rejects_empty_malformed_unknown_field_and_oversized_streams() {
        assert_eq!(parse_sse_events(""), Err(SseParseError::EmptyStream));
        assert_eq!(parse_sse_events(": only comment\n\n"), Err(SseParseError::EmptyStream));
        assert_eq!(parse_sse_events("data: [DONE]\n"), Err(SseParseError::EmptyStream));
        assert_eq!(
            parse_sse_events("not-an-sse-line\n"),
            Err(SseParseError::MalformedLine("not-an-sse-line".to_owned()))
        );
        assert_eq!(
            parse_sse_events("bogus: field\n"),
            Err(SseParseError::MalformedLine("bogus: field".to_owned()))
        );

        let mut too_many = String::new();
        for _ in 0..=MAX_SSE_EVENTS {
            too_many.push_str("data: {}\n\n");
        }
        assert_eq!(
            parse_sse_events(&too_many),
            Err(SseParseError::TooManyEvents { max: MAX_SSE_EVENTS })
        );

        let mut too_many_before_done = String::new();
        for _ in 0..MAX_SSE_EVENTS {
            too_many_before_done.push_str("data: {}\n\n");
        }
        too_many_before_done.push_str("data: {}\ndata: [DONE]\n");
        assert_eq!(
            parse_sse_events(&too_many_before_done),
            Err(SseParseError::TooManyEvents { max: MAX_SSE_EVENTS })
        );

        let mut too_many_at_eof = String::new();
        for _ in 0..MAX_SSE_EVENTS {
            too_many_at_eof.push_str("data: {}\n\n");
        }
        too_many_at_eof.push_str("data: {}");
        assert_eq!(
            parse_sse_events(&too_many_at_eof),
            Err(SseParseError::TooManyEvents { max: MAX_SSE_EVENTS })
        );
    }
}
