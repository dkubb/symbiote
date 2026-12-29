//! Bound the Codex log by bytes read and the answer by bytes kept. The gateway still gets
//! JSONL, so an answer that itself looks like an event is decoded exactly once.

use symbiote_provider_contract::parse_strict_json_value;

use super::bounded_output::BoundedOutput;
use super::streams::output_limit_exceeded_detail;
use super::types::MAX_PROCESS_OUTPUT_BYTES;
use crate::provider::{CliProviderKind, extract_cli_assistant_text};
use crate::worker_log::{MAX_WORKER_LOG_BYTES, accepts_chunk};

fn line_limit() -> String {
    format!("Codex worker stdout line exceeded {MAX_PROCESS_OUTPUT_BYTES} byte limit")
}

/// Only fixed limit diagnostics can cross the gateway. Other I/O errors may contain secrets.
pub(crate) fn limit_summary(detail: &str) -> Option<String> {
    [
        output_limit_exceeded_detail(MAX_PROCESS_OUTPUT_BYTES),
        output_limit_exceeded_detail(MAX_WORKER_LOG_BYTES),
        line_limit(),
    ]
    .into_iter()
    .find(|message| message == detail)
}

pub(super) enum Capture {
    Full(BoundedOutput),
    Worker { observed: usize, stdout: Option<CodexLog> },
}

/// Plain-text replies and ordinary commands both need the complete stream.
fn append_full(bytes: &mut BoundedOutput, chunk: &[u8]) -> Result<(), String> {
    *bytes = core::mem::take(bytes)
        .with_chunk(chunk)
        .map_err(|_| output_limit_exceeded_detail(MAX_PROCESS_OUTPUT_BYTES))?;
    Ok(())
}

impl Default for Capture {
    fn default() -> Self {
        Self::Full(BoundedOutput::new())
    }
}

impl Capture {
    pub(super) const fn len(&self) -> usize {
        match self {
            Self::Full(bytes) => bytes.len(),
            Self::Worker { observed, .. } => *observed,
        }
    }

    pub(super) fn append(&mut self, chunk: &[u8], other: usize) -> Result<(), String> {
        match self {
            Self::Full(bytes) => return append_full(bytes, chunk),
            Self::Worker { observed, stdout } => {
                if !accepts_chunk(other + *observed, chunk.len(), std::io::stderr()) {
                    return Err(output_limit_exceeded_detail(MAX_WORKER_LOG_BYTES));
                }
                *observed += chunk.len();
                if let Some(log) = stdout {
                    log.append(chunk)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn end_of_output(&mut self) -> Result<(), String> {
        if let Self::Worker { stdout: Some(log), .. } = self {
            log.end_line()?;
        }
        Ok(())
    }

    pub(super) fn into_bytes(self) -> Vec<u8> {
        match self {
            Self::Full(bytes) => bytes.into_bytes(),
            Self::Worker { stdout, .. } => stdout.map_or_else(Vec::new, CodexLog::finish),
        }
    }
}

/// Keep the first line intact until a second event distinguishes JSONL from a direct answer.
/// A malformed event or failed turn is final, even if more text follows.
enum Answer {
    First(Vec<u8>),
    Plain(BoundedOutput),
    Events { last_text: Option<Vec<u8>>, pending_error: Option<Vec<u8>> },
    Failed(Vec<u8>),
}

#[derive(Default)]
pub(super) struct CodexLog {
    line: Line,
    answer: Option<Answer>,
}

impl CodexLog {
    fn append(&mut self, chunk: &[u8]) -> Result<(), String> {
        for part in chunk.split_inclusive(|byte| *byte == b'\n') {
            let mut remaining = part;
            if !matches!(self.answer, Some(Answer::Plain(_))) {
                let piece = part.strip_suffix(b"\n");
                self.line.append(piece.unwrap_or(part))?;
                if piece.is_none() {
                    continue;
                }
                self.end_line()?;
                remaining = b"\n";
            }
            if let Some(Answer::Plain(bytes)) = &mut self.answer {
                append_full(bytes, remaining)?;
            }
        }
        Ok(())
    }

    fn end_line(&mut self) -> Result<(), String> {
        let line = match core::mem::take(&mut self.line) {
            Line::Buffered(line) => line,
            Line::Oversized(large) => {
                if !large.is_command() {
                    return Err(line_limit());
                }
                self.start_events();
                return Ok(());
            }
        };
        let text = String::from_utf8_lossy(line.as_slice());
        if text.trim().is_empty() {
            return Ok(());
        }
        if self.answer.is_none() && !text.trim_start().starts_with('{') {
            self.answer = Some(Answer::Plain(line));
            return Ok(());
        }
        let mut line = line.into_bytes();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if self.answer.is_none() {
            self.answer = Some(Answer::First(line));
        } else {
            self.start_events();
            self.event(line);
        }
        Ok(())
    }

    fn start_events(&mut self) {
        if matches!(self.answer, None | Some(Answer::First(_))) {
            let first =
                self.answer.replace(Answer::Events { last_text: None, pending_error: None });
            if let Some(Answer::First(line)) = first {
                self.event(line);
            }
        }
    }

    fn event(&mut self, line: Vec<u8>) {
        let Some(Answer::Events { last_text, pending_error }) = &mut self.answer else {
            return;
        };
        let text = String::from_utf8_lossy(&line);
        let Ok(event @ serde_json::Value::Object(_)) = parse_strict_json_value(text.trim()) else {
            // A non-object after an event must not become a standalone plain-text answer.
            self.answer = Some(Answer::Failed(if text.trim_start().starts_with('{') {
                line
            } else {
                b"{".to_vec()
            }));
            return;
        };
        match (event["type"].as_str(), event["item"]["type"].as_str()) {
            (Some("turn.started"), _) => *last_text = None,
            (Some("turn.completed"), _) => *pending_error = None,
            (Some("turn.failed"), _) => self.answer = Some(Answer::Failed(line)),
            (Some("error"), _) => *pending_error = Some(line),
            (Some("agent_message"), _)
            | (Some("item.completed"), Some("agent_message" | "message")) => {
                // Only ask the gateway about possible answers. A command can be several MiB.
                if extract_cli_assistant_text(CliProviderKind::Codex, &text).is_ok() {
                    *last_text = Some(line);
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> Vec<u8> {
        match self.answer {
            None => Vec::new(),
            Some(Answer::First(line) | Answer::Failed(line)) => line,
            Some(Answer::Plain(bytes)) => bytes.into_bytes(),
            Some(Answer::Events { last_text, pending_error }) => pending_error
                .or(last_text)
                .unwrap_or_else(|| br#"{"type":"turn.started"}"#.to_vec()),
        }
    }
}

/// Only a complete, unmodified line may supply an answer.
enum Line {
    Buffered(BoundedOutput),
    Oversized(LargeLine),
}

impl Default for Line {
    fn default() -> Self {
        Self::Buffered(BoundedOutput::new())
    }
}

impl Line {
    fn append(&mut self, piece: &[u8]) -> Result<(), String> {
        let line = match self {
            Self::Oversized(large) => return large.append(piece),
            Self::Buffered(line) => line,
        };
        match core::mem::take(line).with_chunk(piece) {
            Ok(longer) => *line = longer,
            Err(prefix) => {
                let mut large = LargeLine::default();
                for bytes in [prefix.as_slice(), piece] {
                    large.append(bytes)?;
                }
                *self = Self::Oversized(large);
            }
        }
        Ok(())
    }
}

/// The command tag can follow the output. Elide long strings and check the remaining
/// structure with the strict parser. Even with every character written as a JSON Unicode
/// escape, the longest tag we need fits in six bytes per character.
#[derive(Default)]
struct LargeLine {
    bytes: Vec<u8>,
    string_start: Option<usize>,
    escaped: bool,
}

impl LargeLine {
    fn append(&mut self, piece: &[u8]) -> Result<(), String> {
        const MAX_TAG_BYTES: usize = 6 * "command_execution".len();
        for &byte in piece {
            if let Some(start) = self.string_start {
                let long = self.bytes.len() - start > MAX_TAG_BYTES;
                if byte == b'"' && !self.escaped {
                    self.string_start = None;
                    if long {
                        self.bytes.truncate(start);
                    }
                } else {
                    self.escaped = byte == b'\\' && !self.escaped;
                    if long {
                        continue;
                    }
                }
            } else if byte == b'"' {
                self.string_start = Some(self.bytes.len() + 1);
            } else if byte.is_ascii_whitespace() {
                continue;
            }
            if self.bytes.len() == MAX_PROCESS_OUTPUT_BYTES {
                return Err(line_limit());
            }
            self.bytes.push(byte);
        }
        Ok(())
    }

    fn is_command(&self) -> bool {
        let Ok(text) = str::from_utf8(&self.bytes) else {
            return false;
        };
        parse_strict_json_value(text).is_ok_and(|event| {
            matches!(
                event["type"].as_str(),
                Some("item.started" | "item.updated" | "item.completed")
            ) && event["item"]["type"] == "command_execution"
        })
    }
}

#[cfg(test)]
#[path = "../../tests/unit/codex_log.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/codex_log.rs"]
mod proptests;
