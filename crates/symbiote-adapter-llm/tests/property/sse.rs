use proptest::prelude::*;

use super::{MAX_SSE_EVENTS, SseEvent, SseFailureClass, SseParseError, parse_sse_events};

mod parse_sse_events {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_sequence_of_single_line_data_events(
            payloads in prop::collection::vec("[a-zA-Z0-9_{}\":, .-]{1,32}", 1..=8),
            use_crlf in any::<bool>(),
        ) {
            prop_assume!(payloads.iter().all(|p| p != "[DONE]"));
            let sep = if use_crlf { "\r\n" } else { "\n" };
            let mut raw = String::new();
            for payload in &payloads {
                raw.push_str("data: ");
                raw.push_str(payload);
                raw.push_str(sep);
                raw.push_str(sep);
            }
            let expected: Vec<SseEvent> = payloads
                .into_iter()
                .map(|data| SseEvent { event: None, data })
                .collect();
            prop_assert_eq!(parse_sse_events(&raw), Ok(expected));
        }

        #[test]
        fn handles_comments_event_names_control_fields_done_eof_and_error_bounds(
            ev_name in "[a-z0-9._-]{1,16}",
            line_a in "[a-zA-Z0-9_-]{1,16}",
            line_b in "[a-zA-Z0-9_-]{1,16}",
            bad_field in "[a-z]{4,10}",
        ) {
            prop_assume!(
                bad_field != "event"
                    && bad_field != "data"
                    && bad_field != "id"
                    && bad_field != "retry"
                    && line_a != "[DONE]"
                    && line_b != "[DONE]"
            );

            // Comments, id/retry control fields, dangling event flushed on blank line, multi-line data, and [DONE] stop.
            let raw = format!(
                ":keepalive\nevent: orphan\n\nid: 7\nretry: 1000\nevent: {ev_name}\ndata: {line_a}\ndata: {line_b}\ndata: [DONE]\ndata: ignored_after_done\n"
            );
            prop_assert_eq!(
                parse_sse_events(&raw),
                Ok(vec![SseEvent { event: Some(ev_name), data: format!("{line_a}\n{line_b}") }])
            );

            // Trailing EOF without blank line still flushes the final event.
            let eof_only = format!("data: {line_a}");
            prop_assert_eq!(
                parse_sse_events(&eof_only),
                Ok(vec![SseEvent { event: None, data: line_a }])
            );

            // Empty / comment-only / [DONE]-only streams fail closed with EmptyStream (Incomplete).
            prop_assert_eq!(parse_sse_events(""), Err(SseParseError::EmptyStream));
            prop_assert_eq!(parse_sse_events(":comment\n\ndata: [DONE]\n"), Err(SseParseError::EmptyStream));
            prop_assert_eq!(SseParseError::EmptyStream.failure_class(), SseFailureClass::Incomplete);
            prop_assert!(!SseParseError::EmptyStream.to_string().is_empty());

            // Missing colon and unknown field names fail closed with MalformedLine (Malformed).
            let missing_colon = SseParseError::MalformedLine("no_colon_line".to_owned());
            prop_assert_eq!(parse_sse_events("no_colon_line\n"), Err(missing_colon.clone()));
            prop_assert_eq!(missing_colon.failure_class(), SseFailureClass::Malformed);
            prop_assert!(!missing_colon.to_string().is_empty());
            let bad_line = format!("{bad_field}: value");
            prop_assert_eq!(
                parse_sse_events(&bad_line),
                Err(SseParseError::MalformedLine(bad_line))
            );
            let too_many = SseParseError::TooManyEvents { max: MAX_SSE_EVENTS };
            prop_assert_eq!(too_many.failure_class(), SseFailureClass::Malformed);
            prop_assert!(!too_many.to_string().is_empty());
            let incomplete_dbg = format!("{:?}", SseFailureClass::Incomplete);
            let malformed_dbg = format!("{:?}", SseFailureClass::Malformed);
            prop_assert!(!incomplete_dbg.is_empty());
            prop_assert!(!malformed_dbg.is_empty());
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn rejects_streams_exceeding_max_sse_events_on_blank_done_and_eof_flushes(
            payload in "[a-z0-9]{1,4}",
        ) {
            let mut full = String::with_capacity((MAX_SSE_EVENTS + 2) * 16);
            for _ in 0..MAX_SSE_EVENTS {
                full.push_str("data: ");
                full.push_str(&payload);
                full.push_str("\n\n");
            }
            let over_blank = format!("{full}data: {payload}\n\n");
            prop_assert_eq!(
                parse_sse_events(&over_blank),
                Err(SseParseError::TooManyEvents { max: MAX_SSE_EVENTS })
            );
            let over_done = format!("{full}data: {payload}\ndata: [DONE]\n");
            prop_assert_eq!(
                parse_sse_events(&over_done),
                Err(SseParseError::TooManyEvents { max: MAX_SSE_EVENTS })
            );
            let over_eof = format!("{full}data: {payload}");
            prop_assert_eq!(
                parse_sse_events(&over_eof),
                Err(SseParseError::TooManyEvents { max: MAX_SSE_EVENTS })
            );
        }
    }
}
