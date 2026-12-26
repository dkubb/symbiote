//! Bounded Server-Sent Events (SSE) framing parser shared by `OpenResponses`
//! and Gemini streaming response decoders.

use core::fmt;

verin::verus! {
    /// Maximum number of SSE events permitted in a single streamed HTTP response (`4_096`).
    pub const MAX_SSE_EVENTS: usize = 4_096;

    /// Proof that [`MAX_SSE_EVENTS`] is strictly positive.
    proof fn lemma_max_sse_events_positive()
        ensures
            1 <= MAX_SSE_EVENTS,
    {
    }

    /// Typed fail-closed error returned by [`parse_sse_events`].
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum SseParseError {
        /// Stream contained no SSE `data:` events before termination.
        EmptyStream,
        /// Non-blank, non-comment SSE line lacked a `:` field separator or had an unknown syntax.
        MalformedLine(String),
        /// Event count exceeded [`MAX_SSE_EVENTS`].
        TooManyEvents {
            /// Maximum permitted event count.
            max: usize,
        },
    }

    /// Failure classification separating zero-event premature stream closure from
    /// malformed SSE framing or event-count limit violations.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum SseFailureClass {
        /// Stream ended before yielding any event (premature EOF / truncation).
        Incomplete,
        /// Stream violated SSE line framing syntax or exceeded [`MAX_SSE_EVENTS`].
        Malformed,
    }

    impl SseParseError {
        /// Classify an SSE parse failure so streaming decoders never conflate a
        /// zero-event stream closure with malformed model or wire output.
        #[inline]
        #[must_use]
        pub(crate) const fn failure_class(&self) -> (out: SseFailureClass)
            ensures
                match self {
                    SseParseError::EmptyStream => out == SseFailureClass::Incomplete,
                    SseParseError::MalformedLine(_) | SseParseError::TooManyEvents { .. } => {
                        out == SseFailureClass::Malformed
                    }
                },
        {
            match self {
                Self::EmptyStream => SseFailureClass::Incomplete,
                Self::MalformedLine(_) | Self::TooManyEvents { .. } => SseFailureClass::Malformed,
            }
        }
    }
}

impl fmt::Display for SseParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyStream => f.write_str("SSE stream contained zero events"),
            Self::MalformedLine(line) => write!(f, "malformed SSE field line: `{line}`"),
            Self::TooManyEvents { max } => {
                write!(f, "SSE stream exceeded maximum event count {max}")
            }
        }
    }
}

impl core::error::Error for SseParseError {}

/// One decoded Server-Sent Events frame carrying an optional `event:` name and
/// joined `data:` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    /// Optional event type declared via `event: <name>`.
    pub event: Option<String>,
    /// Joined UTF-8 payload assembled from one or more `data:` lines.
    pub data: String,
}

/// Parse an SSE stream for a provider decoder using [`SseParseError::failure_class`]
/// so zero-event streams always map to `incomplete` while framing and bound errors
/// map to `malformed`.
pub(crate) fn parse_sse_stream_events<E>(
    raw: &str,
    incomplete: E,
    malformed: fn(String) -> E,
) -> Result<Vec<SseEvent>, E> {
    parse_sse_events(raw).map_err(|err| match err.failure_class() {
        SseFailureClass::Incomplete => incomplete,
        SseFailureClass::Malformed => malformed(err.to_string()),
    })
}

fn flush_sse_event(
    events: &mut Vec<SseEvent>,
    current_event: &mut Option<String>,
    data_lines: &mut Vec<String>,
) -> Result<(), SseParseError> {
    if data_lines.is_empty() {
        *current_event = None;
        return Ok(());
    }
    if events.len() >= MAX_SSE_EVENTS {
        return Err(SseParseError::TooManyEvents { max: MAX_SSE_EVENTS });
    }
    let data = data_lines.join("\n");
    data_lines.clear();
    events.push(SseEvent { event: current_event.take(), data });
    Ok(())
}

/// Parse a bounded Server-Sent Events (`text/event-stream`) payload into ordered [`SseEvent`] frames.
///
/// Supports LF (`\n`) and CRLF (`\r\n`) line endings, ignores SSE comment lines
/// (`:...`), joins consecutive `data:` lines with `\n`, skips `[DONE]`
/// terminator sentinels, ignores non-payload `id:`/`retry:` control fields, and
/// fails closed on malformed lines, empty streams, or event counts exceeding
/// [`MAX_SSE_EVENTS`].
///
/// # Errors
///
/// Returns [`SseParseError`] if the stream contains malformed lines, exceeds
/// [`MAX_SSE_EVENTS`], or yields zero events.
pub fn parse_sse_events(raw: &str) -> Result<Vec<SseEvent>, SseParseError> {
    let mut events = Vec::new();
    let mut current_event: Option<String> = None;
    let mut data_lines: Vec<String> = Vec::new();

    for raw_line in raw.split('\n') {
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.is_empty() {
            flush_sse_event(&mut events, &mut current_event, &mut data_lines)?;
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        let Some((field, raw_value)) = line.split_once(':') else {
            return Err(SseParseError::MalformedLine(line.to_owned()));
        };
        let value = raw_value.strip_prefix(' ').unwrap_or(raw_value);
        match field {
            "event" => {
                current_event = Some(value.to_owned());
            }
            "data" => {
                if value == "[DONE]" {
                    flush_sse_event(&mut events, &mut current_event, &mut data_lines)?;
                    break;
                }
                data_lines.push(value.to_owned());
            }
            "id" | "retry" => {}
            _ => {
                return Err(SseParseError::MalformedLine(line.to_owned()));
            }
        }
    }

    flush_sse_event(&mut events, &mut current_event, &mut data_lines)?;

    if events.is_empty() {
        return Err(SseParseError::EmptyStream);
    }

    Ok(events)
}

#[cfg(test)]
#[path = "../tests/unit/sse.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/sse.rs"]
mod proptests;
