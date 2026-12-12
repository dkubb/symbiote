//! CLI provider gateway translating between Symbiote jobs and local `agy` or `codex` CLIs.
//!
//! Mirrors each provider's non-interactive command-line arguments and structured
//! output format (plain text, `agy` JSON receipt, `agy` `stream-json` NDJSON,
//! and `codex exec --json` JSONL events) fail-closed.

use core::fmt;

use serde_json::Value;

use crate::runner::{CommandArgs, CommandSpec, CommandStdin, ProgramName, WorkingDir};

/// Closed set of supported local agent CLI providers.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CliProviderKind {
    /// Google Antigravity CLI (`agy`).
    #[verin(wire = "agy")]
    Agy,
    /// Codex CLI (`codex`).
    #[verin(wire = "codex")]
    Codex,
}

impl CliProviderKind {
    /// Return the default executable name resolved from `PATH`.
    #[inline]
    #[must_use]
    pub const fn default_program(self) -> &'static str {
        self.as_str()
    }
}

/// Configuration for invoking a local agent CLI binary as a provider.
///
/// Defaults resolve `agy` or `codex` from `PATH` with zero hardcoded machine paths.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CliProviderConfig {
    /// Target local CLI provider kind.
    pub provider: CliProviderKind,
    /// Executable binary name resolved via `PATH` or explicit override.
    pub program: String,
    /// Additional provider-specific CLI arguments appended before prompt delivery.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Optional model identifier passed via `--model`.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional working directory for child process execution.
    #[serde(default)]
    pub working_dir: Option<String>,
}

impl CliProviderConfig {
    /// Construct a default [`CliProviderConfig`] resolving the binary from `PATH`.
    #[must_use]
    pub fn new(provider: CliProviderKind) -> Self {
        Self {
            provider,
            program: provider.default_program().to_owned(),
            extra_args: Vec::new(),
            model: None,
            working_dir: None,
        }
    }

    /// Construct a default configuration for the `agy` CLI.
    #[must_use]
    pub fn agy() -> Self {
        Self::new(CliProviderKind::Agy)
    }

    /// Construct a default configuration for the `codex` CLI.
    #[must_use]
    pub fn codex() -> Self {
        Self::new(CliProviderKind::Codex)
    }
}

/// Typed fail-closed error returned when extracting assistant text from CLI stdout fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliGatewayError {
    /// CLI standard output was empty or whitespace-only.
    EmptyOutput,
    /// CLI output reported a provider-side error status or failure event.
    ProviderReportedError(String),
    /// CLI JSON or JSONL stream could not be decoded according to the provider grammar.
    MalformedProviderOutput(String),
    /// CLI stream finished without emitting an assistant response.
    MissingAssistantText,
}

impl fmt::Display for CliGatewayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyOutput => write!(f, "cli provider wrote empty stdout"),
            Self::ProviderReportedError(detail) => {
                write!(f, "cli provider reported error: {detail}")
            }
            Self::MalformedProviderOutput(detail) => {
                write!(f, "malformed cli provider output: {detail}")
            }
            Self::MissingAssistantText => {
                write!(f, "cli provider output did not include assistant text")
            }
        }
    }
}

impl core::error::Error for CliGatewayError {}

/// Build the exact non-interactive [`CommandSpec`] for `config` and `prompt`.
///
/// - For [`CliProviderKind::Agy`], uses `--sandbox --output-format json --mode plan`
///   and passes `--print=<prompt>` with empty `stdin` so leading `-` values are
///   never parsed as flags and `stdin` closes immediately.
/// - For [`CliProviderKind::Codex`], uses
///   `exec --json --ephemeral --sandbox read-only --color never` with `-` so
///   instructions stream via `stdin` without shell or `ARG_MAX` limits.
#[must_use]
pub fn build_command_spec(config: &CliProviderConfig, prompt: &str) -> CommandSpec {
    let mut args = Vec::new();
    let stdin = match config.provider {
        CliProviderKind::Agy => {
            args.push("--sandbox".to_owned());
            args.push("--output-format".to_owned());
            args.push("json".to_owned());
            args.push("--mode".to_owned());
            args.push("plan".to_owned());
            if let Some(model) = &config.model {
                args.push("--model".to_owned());
                args.push(model.clone());
            }
            args.extend(config.extra_args.iter().cloned());
            args.push(format!("--print={prompt}"));
            String::new()
        }
        CliProviderKind::Codex => {
            args.push("exec".to_owned());
            args.push("--json".to_owned());
            args.push("--ephemeral".to_owned());
            args.push("--sandbox".to_owned());
            args.push("read-only".to_owned());
            args.push("--color".to_owned());
            args.push("never".to_owned());
            if let Some(model) = &config.model {
                args.push("--model".to_owned());
                args.push(model.clone());
            }
            args.extend(config.extra_args.iter().cloned());
            args.push("-".to_owned());
            prompt.to_owned()
        }
    };

    let default_program = match config.provider {
        CliProviderKind::Agy => ProgramName::AGY,
        CliProviderKind::Codex => ProgramName::CODEX,
    };
    let program = ProgramName::try_new(config.program.clone()).unwrap_or(default_program);
    let working_dir =
        config.working_dir.as_ref().and_then(|dir| WorkingDir::try_new(dir.clone()).ok());

    CommandSpec {
        program,
        args: CommandArgs::try_new(args).unwrap_or_default(),
        stdin: CommandStdin::try_new(stdin).unwrap_or_default(),
        working_dir,
    }
}

/// Extract the final assistant text payload from provider-specific CLI `stdout`.
///
/// Supports plain text, `agy` JSON receipts (`.structured_output` or `.response`),
/// `agy` `stream-json` NDJSON streams ending in an `event == "result"` entry,
/// and `codex exec --json` JSONL event streams (`item.completed` or `agent_message`).
///
/// # Errors
///
/// Returns [`CliGatewayError`] when stdout is empty, reports a provider error,
/// contains malformed JSON/JSONL, or lacks an assistant response.
pub fn extract_cli_assistant_text(
    provider: CliProviderKind,
    stdout: &str,
) -> Result<String, CliGatewayError> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err(CliGatewayError::EmptyOutput);
    }
    match provider {
        CliProviderKind::Agy => extract_agy_stdout(trimmed),
        CliProviderKind::Codex => extract_codex_stdout(trimmed),
    }
}

fn extract_agy_stdout(trimmed: &str) -> Result<String, CliGatewayError> {
    if !trimmed.starts_with('{') {
        return Ok(trimmed.to_owned());
    }

    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) {
        if map.contains_key("event") {
            return extract_agy_ndjson(trimmed);
        }
        if map.contains_key("status")
            || map.contains_key("response")
            || map.contains_key("structured_output")
        {
            return extract_agy_receipt(&map);
        }
        return Ok(trimmed.to_owned());
    }

    if trimmed.contains('\n') {
        return extract_agy_ndjson(trimmed);
    }

    Err(CliGatewayError::MalformedProviderOutput("invalid JSON receipt from agy".to_owned()))
}

fn extract_agy_receipt(map: &serde_json::Map<String, Value>) -> Result<String, CliGatewayError> {
    if let Some(status) = map.get("status").and_then(Value::as_str)
        && status != "SUCCESS"
    {
        let detail = map.get("error").and_then(Value::as_str).unwrap_or(status);
        return Err(CliGatewayError::ProviderReportedError(detail.to_owned()));
    }

    if let Some(structured) = map.get("structured_output")
        && !structured.is_null()
    {
        return Ok(structured.to_string());
    }

    if let Some(response) = map.get("response").and_then(Value::as_str)
        && !response.trim().is_empty()
    {
        return Ok(response.to_owned());
    }

    Err(CliGatewayError::MissingAssistantText)
}

fn extract_agy_ndjson(trimmed: &str) -> Result<String, CliGatewayError> {
    let mut last_event: Option<serde_json::Map<String, Value>> = None;
    for line in trimmed.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let value: Value = serde_json::from_str(line)
            .map_err(|err| CliGatewayError::MalformedProviderOutput(err.to_string()))?;
        let Some(obj) = value.as_object() else {
            return Err(CliGatewayError::MalformedProviderOutput(
                "expected JSON object in agy stream-json".to_owned(),
            ));
        };
        last_event = Some(obj.clone());
    }

    let Some(final_obj) =
        last_event.filter(|obj| obj.get("event").and_then(Value::as_str) == Some("result"))
    else {
        return Err(CliGatewayError::MissingAssistantText);
    };

    let Some(result_obj) = final_obj.get("result").and_then(Value::as_object) else {
        return Err(CliGatewayError::MalformedProviderOutput(
            "agy result event missing object `result` field".to_owned(),
        ));
    };

    extract_agy_receipt(result_obj)
}

fn extract_codex_stdout(trimmed: &str) -> Result<String, CliGatewayError> {
    if !trimmed.starts_with('{') {
        return Ok(trimmed.to_owned());
    }

    if !trimmed.contains('\n')
        && let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed)
        && !map.contains_key("type")
    {
        return Ok(trimmed.to_owned());
    }

    let mut last_text: Option<String> = None;
    for line in trimmed.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let value: Value = serde_json::from_str(line)
            .map_err(|err| CliGatewayError::MalformedProviderOutput(err.to_string()))?;
        let Some(obj) = value.as_object() else {
            return Err(CliGatewayError::MalformedProviderOutput(
                "expected JSON object in codex JSONL stream".to_owned(),
            ));
        };

        match obj.get("type").and_then(Value::as_str) {
            Some("error") => {
                let detail = obj.get("message").and_then(Value::as_str).unwrap_or("error");
                return Err(CliGatewayError::ProviderReportedError(detail.to_owned()));
            }
            Some("turn.failed") => {
                let detail = obj
                    .get("error")
                    .and_then(Value::as_object)
                    .and_then(|err_obj| err_obj.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("turn failed");
                return Err(CliGatewayError::ProviderReportedError(detail.to_owned()));
            }
            Some("item.completed") => {
                if let Some(item) = obj.get("item").and_then(Value::as_object)
                    && let Some(text) = extract_codex_item_text(item)
                {
                    last_text = Some(text);
                }
            }
            Some("agent_message") => {
                if let Some(text) = obj.get("text").and_then(Value::as_str)
                    && !text.trim().is_empty()
                {
                    last_text = Some(text.to_owned());
                }
            }
            _ => {}
        }
    }

    last_text.ok_or(CliGatewayError::MissingAssistantText)
}

fn extract_codex_item_text(item: &serde_json::Map<String, Value>) -> Option<String> {
    match item.get("type").and_then(Value::as_str) {
        Some("agent_message") => item
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .map(ToOwned::to_owned),
        Some("message") => {
            let mut combined = String::new();
            for part in item.get("content").and_then(Value::as_array).into_iter().flatten() {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    combined.push_str(text);
                }
            }
            (!combined.trim().is_empty()).then_some(combined)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use verin::ClosedSet;

    use super::{
        CliGatewayError, CliProviderConfig, CliProviderKind, build_command_spec,
        extract_cli_assistant_text,
    };

    mod cli_provider_kind {
        use super::*;

        #[test]
        fn round_trips_closed_set_wire_values_and_default_programs() {
            assert_eq!(CliProviderKind::members(), &[CliProviderKind::Agy, CliProviderKind::Codex]);
            for (idx, &kind) in CliProviderKind::members().iter().enumerate() {
                assert_eq!(kind.index(), idx);
                assert_eq!(*kind.refined_index().as_inner(), idx);
                assert_eq!(CliProviderKind::verus_from_index(idx), Some(kind));
                assert_eq!(
                    CliProviderKind::verus_parse_bytes(kind.as_str().as_bytes()),
                    Some(kind)
                );
                assert_eq!(CliProviderKind::parse(kind.as_str()), Ok(kind));
                assert_eq!(CliProviderKind::from_str(kind.as_str()), Ok(kind));
                assert_eq!(kind.default_program(), kind.as_str());
                assert_eq!(kind.to_string(), kind.as_str());
            }
            assert_eq!(CliProviderKind::verus_from_index(2), None);
            assert_eq!(CliProviderKind::verus_parse_bytes(b"unknown"), None);
            assert!(CliProviderKind::parse("unknown").is_err());
            assert!(CliProviderKind::from_str("unknown").is_err());
            assert!(schemars::schema_for!(CliProviderKind).as_object().is_some());
        }
    }

    mod cli_provider_config {
        use super::*;

        #[test]
        fn constructs_path_resolved_defaults_and_round_trips_json() {
            let agy = CliProviderConfig::agy();
            assert_eq!(agy.provider, CliProviderKind::Agy);
            assert_eq!(agy.program, "agy");
            assert_eq!(agy.extra_args, Vec::<String>::new());
            assert_eq!(agy.model, None);
            assert_eq!(agy.working_dir, None);

            let codex = CliProviderConfig::codex();
            assert_eq!(codex.provider, CliProviderKind::Codex);
            assert_eq!(codex.program, "codex");

            let encoded = serde_json::to_string(&agy);
            assert_eq!(
                encoded.ok().and_then(|s| serde_json::from_str::<CliProviderConfig>(&s).ok()),
                Some(agy)
            );
            assert!(
                serde_json::from_str::<CliProviderConfig>(
                    r#"{"provider":"agy","program":"agy","extra_field":1}"#
                )
                .is_err()
            );
        }
    }

    mod cli_gateway_error {
        use super::*;

        #[test]
        fn displays_all_variants() {
            let variants = [
                CliGatewayError::EmptyOutput,
                CliGatewayError::ProviderReportedError("model missing".to_owned()),
                CliGatewayError::MalformedProviderOutput("bad json".to_owned()),
                CliGatewayError::MissingAssistantText,
            ];
            for err in variants {
                assert_ne!(err.to_string(), "");
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }
    }

    mod build_command_spec {
        use super::*;

        #[test]
        fn builds_exact_agy_and_codex_invocations() {
            let mut agy_cfg = CliProviderConfig::agy();
            agy_cfg.model = Some("gemini-3.1-pro".to_owned());
            agy_cfg.extra_args = vec!["--print-timeout".to_owned(), "2m".to_owned()];
            agy_cfg.working_dir = Some("/workspace/repo".to_owned());

            let agy_spec = build_command_spec(&agy_cfg, "--leading-dash prompt");
            assert_eq!(agy_spec.program.as_str(), "agy");
            assert_eq!(
                agy_spec.args.as_slice(),
                &[
                    "--sandbox",
                    "--output-format",
                    "json",
                    "--mode",
                    "plan",
                    "--model",
                    "gemini-3.1-pro",
                    "--print-timeout",
                    "2m",
                    "--print=--leading-dash prompt",
                ]
            );
            assert_eq!(agy_spec.stdin.as_str(), "");
            assert_eq!(
                agy_spec.working_dir.as_ref().map(crate::runner::WorkingDir::as_str),
                Some("/workspace/repo")
            );

            let mut codex_cfg = CliProviderConfig::codex();
            codex_cfg.model = Some("gpt-5.4".to_owned());
            codex_cfg.extra_args = vec!["--skip-git-repo-check".to_owned()];

            let codex_spec = build_command_spec(&codex_cfg, "structured prompt");
            assert_eq!(codex_spec.program.as_str(), "codex");
            assert_eq!(
                codex_spec.args.as_slice(),
                &[
                    "exec",
                    "--json",
                    "--ephemeral",
                    "--sandbox",
                    "read-only",
                    "--color",
                    "never",
                    "--model",
                    "gpt-5.4",
                    "--skip-git-repo-check",
                    "-",
                ]
            );
            assert_eq!(codex_spec.stdin.as_str(), "structured prompt");
            assert_eq!(codex_spec.working_dir, None);

            let minimal_agy = build_command_spec(&CliProviderConfig::agy(), "hi");
            assert!(!minimal_agy.args.iter().any(|arg| arg == "--model"));
            let minimal_codex = build_command_spec(&CliProviderConfig::codex(), "hi");
            assert!(!minimal_codex.args.iter().any(|arg| arg == "--model"));
        }
    }

    mod extract_cli_assistant_text {
        use super::*;

        #[test]
        fn extracts_agy_plain_json_receipt_structured_output_and_stream_json() {
            assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, "   \n "),
                Err(CliGatewayError::EmptyOutput)
            );
            assert_eq!(
                extract_cli_assistant_text(
                    CliProviderKind::Agy,
                    "```json\n{\"outcome\":1,\"context_delta\":[]}\n```"
                ),
                Ok("```json\n{\"outcome\":1,\"context_delta\":[]}\n```".to_owned())
            );
            assert_eq!(
                extract_cli_assistant_text(
                    CliProviderKind::Agy,
                    r#"{"outcome":1,"context_delta":[]}"#
                ),
                Ok(r#"{"outcome":1,"context_delta":[]}"#.to_owned())
            );

            let receipt_resp = r#"{"status":"SUCCESS","conversation_id":"c-1","response":"{\"outcome\":1,\"context_delta\":[\"ok\"]}"}"#;
            assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, receipt_resp),
                Ok(r#"{"outcome":1,"context_delta":["ok"]}"#.to_owned())
            );

            let receipt_structured = r#"{"status":"SUCCESS","conversation_id":"c-2","response":"prose","structured_output":{"outcome":2,"context_delta":[]}}"#;
            assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, receipt_structured),
                Ok(r#"{"context_delta":[],"outcome":2}"#.to_owned())
            );

            let stream_ok = concat!(
                "{\"event\":\"turn_start\"}\n",
                "{\"event\":\"result\",\"result\":{\"status\":\"SUCCESS\",\"conversation_id\":\"c-3\",\"response\":\"{\\\"outcome\\\":3,\\\"context_delta\\\":[]}\"}}\n"
            );
            assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, stream_ok),
                Ok(r#"{"outcome":3,"context_delta":[]}"#.to_owned())
            );

            let single_line_event =
                r#"{"event":"result","result":{"status":"SUCCESS","response":"done"}}"#;
            assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, single_line_event),
                Ok("done".to_owned())
            );

            // Error and malformed agy cases.
            assert_eq!(
                extract_cli_assistant_text(
                    CliProviderKind::Agy,
                    r#"{"status":"ERROR","error":"unknown model"}"#
                ),
                Err(CliGatewayError::ProviderReportedError("unknown model".to_owned()))
            );
            assert_eq!(
                extract_cli_assistant_text(
                    CliProviderKind::Agy,
                    r#"{"status":"SUCCESS","response":"   "}"#
                ),
                Err(CliGatewayError::MissingAssistantText)
            );
            assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"progress\"}\n"),
                Err(CliGatewayError::MissingAssistantText)
            );
            assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"result\"}\n"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ));
            assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, "{not-valid-json"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ));
            assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"x\"}\nnot-json"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ));
            assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Agy, "{\"event\":\"x\"}\n[]"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ));
        }

        #[test]
        fn extracts_codex_plain_json_and_jsonl_events() {
            assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Codex, ""),
                Err(CliGatewayError::EmptyOutput)
            );
            assert_eq!(
                extract_cli_assistant_text(
                    CliProviderKind::Codex,
                    "```json\n{\"outcome\":1,\"context_delta\":[]}\n```"
                ),
                Ok("```json\n{\"outcome\":1,\"context_delta\":[]}\n```".to_owned())
            );
            assert_eq!(
                extract_cli_assistant_text(
                    CliProviderKind::Codex,
                    r#"{"outcome":1,"context_delta":[]}"#
                ),
                Ok(r#"{"outcome":1,"context_delta":[]}"#.to_owned())
            );

            let jsonl_agent_msg = concat!(
                "{\"type\":\"thread.started\",\"thread_id\":\"t-1\"}\n",
                "{\"type\":\"item.completed\",\"item\":{\"id\":\"r1\",\"type\":\"reasoning\",\"text\":\"thinking\"}}\n",
                "{\"type\":\"item.completed\",\"item\":{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"{\\\"outcome\\\":1,\\\"context_delta\\\":[\\\"codex-ok\\\"]}\"}}\n",
                "{\"type\":\"turn.completed\"}\n"
            );
            assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Codex, jsonl_agent_msg),
                Ok(r#"{"outcome":1,"context_delta":["codex-ok"]}"#.to_owned())
            );

            let jsonl_content_msg = "{\"type\":\"item.completed\",\"item\":{\"type\":\"message\",\"content\":[{\"type\":\"metadata\"},{\"type\":\"output_text\",\"text\":\"{\\\"outcome\\\":2,\"},{\"type\":\"output_text\",\"text\":\"\\\"context_delta\\\":[]}\"}]}}\n";
            assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Codex, jsonl_content_msg),
                Ok(r#"{"outcome":2,"context_delta":[]}"#.to_owned())
            );

            let direct_agent_msg = "{\"type\":\"agent_message\",\"text\":\"direct\"}\n";
            assert_eq!(
                extract_cli_assistant_text(CliProviderKind::Codex, direct_agent_msg),
                Ok("direct".to_owned())
            );
            assert_eq!(
                extract_cli_assistant_text(
                    CliProviderKind::Codex,
                    "{\"type\":\"agent_message\",\"text\":\"   \"}\n"
                ),
                Err(CliGatewayError::MissingAssistantText)
            );

            // Error and malformed codex cases.
            assert_eq!(
                extract_cli_assistant_text(
                    CliProviderKind::Codex,
                    r#"{"type":"error","message":"rate limited"}"#
                ),
                Err(CliGatewayError::ProviderReportedError("rate limited".to_owned()))
            );
            assert_eq!(
                extract_cli_assistant_text(
                    CliProviderKind::Codex,
                    r#"{"type":"turn.failed","error":{"message":"sandbox denied"}}"#
                ),
                Err(CliGatewayError::ProviderReportedError("sandbox denied".to_owned()))
            );
            assert_eq!(
                extract_cli_assistant_text(
                    CliProviderKind::Codex,
                    "{\"type\":\"thread.started\"}\n{\"type\":\"turn.completed\"}"
                ),
                Err(CliGatewayError::MissingAssistantText)
            );
            assert!(matches!(
                extract_cli_assistant_text(CliProviderKind::Codex, "{broken"),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ));
            assert!(matches!(
                extract_cli_assistant_text(
                    CliProviderKind::Codex,
                    "{\"type\":\"thread.started\"}\n[]"
                ),
                Err(CliGatewayError::MalformedProviderOutput(_))
            ));
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{
        CliProviderConfig, CliProviderKind, build_command_spec, extract_cli_assistant_text,
    };

    mod build_command_spec {
        use super::*;

        proptest! {
            #[test]
            fn delivers_any_prompt_safely_for_both_providers(
                prompt in "[-a-zA-Z0-9_{}\":, \\n]{0,64}",
                model in prop::option::of("[a-z0-9.-]{1,24}"),
            ) {
                let mut agy_cfg = CliProviderConfig::agy();
                agy_cfg.model.clone_from(&model);
                let agy_spec = build_command_spec(&agy_cfg, &prompt);
                prop_assert_eq!(agy_spec.program.as_str(), "agy");
                prop_assert_eq!(agy_spec.stdin.as_str(), "");
                let expected_flag = format!("--print={prompt}");
                prop_assert_eq!(agy_spec.args.last().map(String::as_str), Some(expected_flag.as_str()));

                let mut codex_cfg = CliProviderConfig::codex();
                codex_cfg.model = model;
                let codex_spec = build_command_spec(&codex_cfg, &prompt);
                prop_assert_eq!(codex_spec.program.as_str(), "codex");
                prop_assert_eq!(codex_spec.stdin.as_str(), prompt.as_str());
                prop_assert_eq!(codex_spec.args.first().map(String::as_str), Some("exec"));
                prop_assert_eq!(codex_spec.args.last().map(String::as_str), Some("-"));
            }
        }
    }

    mod extract_cli_assistant_text {
        use super::*;

        proptest! {
            #[test]
            fn extracts_non_empty_assistant_payload_from_agy_and_codex_envelopes(
                body in "[a-zA-Z0-9_{}\":, -]{1,48}"
            ) {
                prop_assume!(!body.trim().is_empty());

                let agy_receipt = serde_json::json!({
                    "status": "SUCCESS",
                    "conversation_id": "conv-prop",
                    "response": body,
                });
                let agy_out = extract_cli_assistant_text(
                    CliProviderKind::Agy,
                    &agy_receipt.to_string(),
                );
                prop_assert_eq!(agy_out, Ok(body.clone()));

                let codex_event = serde_json::json!({
                    "type": "item.completed",
                    "item": {
                        "id": "msg-1",
                        "type": "agent_message",
                        "text": body,
                    }
                });
                let codex_stream = format!(
                    "{{\"type\":\"thread.started\"}}\n{codex_event}\n{{\"type\":\"turn.completed\"}}"
                );
                let codex_out = extract_cli_assistant_text(CliProviderKind::Codex, &codex_stream);
                prop_assert_eq!(codex_out, Ok(body));
            }
        }
    }
}
