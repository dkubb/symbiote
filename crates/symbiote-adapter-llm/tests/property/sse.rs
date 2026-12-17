use proptest::prelude::*;

use super::{SseEvent, parse_sse_events};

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
    }
}
