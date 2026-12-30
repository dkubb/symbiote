//! `curl -K -` stdin config encoding, stdout parsing, security checks, and verified timeout budgets.

use core::fmt::Write as _;
use core::num::NonZeroU16;

use symbiote_adapter_cli::{
    CliTimeoutSecs, CommandArg, CommandArgs, CommandSpec, CommandStdin, ExitCode,
    MAX_CLI_TIMEOUT_SECS, MAX_COMMAND_STDIN_BYTES, ProcessError, ProcessExit, ProcessOutput,
    ProcessStopStatus, ProgramName, static_command_arg,
};
use symbiote_runtime::{ClockPort, MonotonicInstant};
#[cfg(verus_keep_ghost)]
use vstd::prelude::int;

use super::types::is_sensitive_header_name;
use super::wrappers::{remaining_budget_ms, shortest_http_budget_ms};
use super::{
    HttpHeaderValue, HttpRequest, HttpResponse, HttpResponseBody, HttpStatusCode, HttpStopStatus,
    TransportError,
};
use crate::config::{MAX_TIMEOUT_SECS, TimeoutSecs, timeout_secs_from_u16};

/// Canonical `curl` exit code for operation timeout (`CURLE_OPERATION_TIMEDOUT`).
const CURL_EXIT_TIMED_OUT: ExitCode = ExitCode::const_new::<28>();

pub(super) fn request_carries_auth_credential(request: &HttpRequest) -> bool {
    request.headers.iter().any(|header| {
        matches!(header.value, HttpHeaderValue::Bearer(_) | HttpHeaderValue::ApiKey(_))
            || is_sensitive_header_name(header.name.as_str())
    })
}

pub(super) fn validate_transport_security(request: &HttpRequest) -> Result<(), TransportError> {
    if request_carries_auth_credential(request) && !request.url.allows_bearer_token() {
        return Err(TransportError::InsecureAuthorizationEndpoint);
    }
    Ok(())
}

pub(super) fn encode_curl_stdin_with_limit(
    stdin_raw: String,
    max_bytes: usize,
) -> Result<CommandStdin, TransportError> {
    let actual = stdin_raw.len();
    if actual > max_bytes {
        return Err(TransportError::RequestBodyTooLarge { actual, max: max_bytes });
    }
    CommandStdin::try_new(stdin_raw)
        .map_err(|_| TransportError::RequestBodyTooLarge { actual, max: MAX_COMMAND_STDIN_BYTES })
}

pub(super) fn format_curl_max_time(remaining_request_ms: u64) -> CommandArg {
    if remaining_request_ms.is_multiple_of(1_000) {
        CommandArg::from(remaining_request_ms / 1_000)
    } else {
        let secs = remaining_request_ms / 1_000;
        let millis = remaining_request_ms % 1_000;
        CommandArg::concat([
            CommandArg::from(secs),
            static_command_arg!("."),
            CommandArg::from(millis / 100),
            CommandArg::from((millis / 10) % 10),
            CommandArg::from(millis % 10),
        ])
    }
}

pub(super) fn build_curl_command_spec_with_max_time(
    program: &ProgramName,
    stdin: CommandStdin,
    max_time_arg: CommandArg,
) -> CommandSpec {
    let args = CommandArgs::from_validated_array([
        static_command_arg!("-q"),
        static_command_arg!("-sS"),
        static_command_arg!("-X"),
        static_command_arg!("POST"),
        static_command_arg!("--max-time"),
        max_time_arg,
        static_command_arg!("--write-out"),
        static_command_arg!("\n%{http_code}"),
        static_command_arg!("-K"),
        static_command_arg!("-"),
    ]);
    CommandSpec { program: program.clone(), args, stdin, working_dir: None }
}

pub(super) fn build_curl_command_spec_with_limit(
    program: &ProgramName,
    request: &HttpRequest,
    max_stdin_bytes: usize,
) -> Result<CommandSpec, TransportError> {
    validate_transport_security(request)?;
    let stdin_raw = build_curl_stdin_config(request);
    let stdin = encode_curl_stdin_with_limit(stdin_raw, max_stdin_bytes)?;
    Ok(build_curl_command_spec_with_max_time(
        program,
        stdin,
        CommandArg::from(u64::from(request.timeout_secs.into_inner().get())),
    ))
}

pub(super) fn build_curl_command_spec(
    program: &ProgramName,
    request: &HttpRequest,
) -> Result<CommandSpec, TransportError> {
    build_curl_command_spec_with_limit(program, request, MAX_COMMAND_STDIN_BYTES)
}

pub(super) fn interpret_curl_output(
    output: &ProcessOutput,
) -> Result<HttpResponse, TransportError> {
    if output.exit == ProcessExit::Exited(CURL_EXIT_TIMED_OUT) {
        return Err(TransportError::TimedOut("curl operation timed out".to_owned()));
    }

    if !output.exit.is_success() {
        return Err(TransportError::IoFailed(format!("curl {}", output.exit)));
    }

    parse_curl_stdout(&output.stdout)
}

pub(super) fn map_process_error(err: &ProcessError) -> TransportError {
    match err {
        ProcessError::TimedOut { .. } => {
            TransportError::TimedOut("curl process exceeded wall-clock timeout".to_owned())
        }
        ProcessError::SpawnFailed { .. } => {
            TransportError::IoFailed("curl process failed to spawn".to_owned())
        }
        ProcessError::IoFailed(_) => TransportError::IoFailed("curl process I/O failed".to_owned()),
        ProcessError::UnconfirmedTermination(detail) => TransportError::UnconfirmedTermination(
            format!("curl process termination unconfirmed: {detail}"),
        ),
        ProcessError::TooManyOrphans => TransportError::IoFailed(err.to_string()),
        ProcessError::IncompleteOutput(_) => {
            TransportError::IoFailed("curl process output is incomplete".to_owned())
        }
        ProcessError::NoScriptedResponse => {
            TransportError::IoFailed("curl runner had no scripted response".to_owned())
        }
        ProcessError::RunnerPanicked => TransportError::TransportPanicked,
    }
}

verin::verus! {
    pub(super) fn clamp_cli_timeout_to_http(runner_cap: Option<CliTimeoutSecs>) -> (out: Option<TimeoutSecs>)
        ensures
            match (runner_cap, out) {
                (None, None) => true,
                (Some(cap), Some(clamped)) =>
                    clamped@ <= cap@
                    && clamped@ <= MAX_TIMEOUT_SECS
                    && (cap@ <= MAX_TIMEOUT_SECS ==> clamped@ == cap@)
                    && (cap@ > MAX_TIMEOUT_SECS ==> clamped@ == MAX_TIMEOUT_SECS),
                _ => false,
            },
    {
        let cap = runner_cap?;
        let cap_secs = cap.as_u16();
        let raw = if cap_secs <= MAX_TIMEOUT_SECS { cap_secs } else { MAX_TIMEOUT_SECS };
        timeout_secs_from_u16(raw)
    }

    pub(super) fn cli_timeout_from_u16(raw: u16) -> (out: Option<CliTimeoutSecs>)
        ensures
            (1 <= raw && raw <= 3_600) <==> out is Some,
            out matches Some(val) ==> val@ == raw,
    {
        let nz = NonZeroU16::new(raw)?;
        CliTimeoutSecs::try_new(nz).ok()
    }
}

pub(super) fn curl_request_budget_ms(
    request: &HttpRequest,
    runner_cap: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
) -> u64 {
    shortest_http_budget_ms(request.timeout_secs, clamp_cli_timeout_to_http(runner_cap), budget_ms)
}

const _: () = assert!(MAX_CLI_TIMEOUT_SECS == 3_600, "curl_process_limit uses this maximum");

verin::verus! {
    /// Specification number of seconds that `runner_cap` allows, at most `3_600`.
    pub(super) open spec fn spec_curl_cap_secs(runner_cap: Option<CliTimeoutSecs>) -> int {
        match runner_cap {
            Some(cap) => cap@ as int,
            None => 3_600,
        }
    }

    /// Return the process timeout and the exact budget in milliseconds for one curl run.
    ///
    /// The budget is `remaining_request_ms`, cut to the cap. The timeout is that budget in
    /// whole seconds, rounded up, because `StdProcessRunner` uses the earlier of the two as
    /// its deadline.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::manual_div_ceil,
        reason = "Verus proves remaining_request_ms < cap_ms <= 3_600_000 so (remaining_request_ms + 999) / 1_000 <= 3_600 fits losslessly in u16; manual expression lets Verus reason over integer division"
    )]
    pub(super) fn curl_process_limit(
        remaining_request_ms: u64,
        runner_cap: Option<CliTimeoutSecs>,
    ) -> (out: (CliTimeoutSecs, u64))
        ensures
            out.1 == if remaining_request_ms <= spec_curl_cap_secs(runner_cap) * 1_000 {
                remaining_request_ms as int
            } else {
                spec_curl_cap_secs(runner_cap) * 1_000
            },
            1 <= out.0@ && out.0@ <= spec_curl_cap_secs(runner_cap),
            out.0@ * 1_000 >= out.1,
            out.0@ > 1 ==> (out.0@ - 1) * 1_000 < out.1,
    {
        let cap = match runner_cap {
            Some(cap) => cap,
            None => CliTimeoutSecs::const_new::<3_600>(),
        };
        let cap_ms = cap.as_millis();
        if remaining_request_ms >= cap_ms {
            return (cap, cap_ms);
        }
        let ceil_secs = ((remaining_request_ms + 999) / 1_000) as u16;
        // Only a spent budget gives zero seconds, which is not a valid timeout.
        let timeout =
            cli_timeout_from_u16(ceil_secs).unwrap_or(CliTimeoutSecs::const_new::<1>());
        (timeout, remaining_request_ms)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal curl dispatch preparation helper with injectable clock, setup hook, and stdin byte cap"
)]
pub(super) fn prepare_curl_dispatch_with_clock_and_limit<Clk: ClockPort>(
    program: &ProgramName,
    request: &HttpRequest,
    runner_cap: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
    started_at: MonotonicInstant,
    clock: &Clk,
    setup_hook: &mut dyn FnMut(),
    max_stdin_bytes: usize,
) -> Result<(CommandSpec, CliTimeoutSecs, u64), TransportError> {
    let request_budget_ms = curl_request_budget_ms(request, runner_cap, budget_ms);
    if request_budget_ms == 0 {
        return Err(TransportError::TimedOut("request deadline budget exhausted".to_owned()));
    }
    validate_transport_security(request)?;
    let stdin_raw = build_curl_stdin_config(request);
    let stdin = encode_curl_stdin_with_limit(stdin_raw, max_stdin_bytes)?;
    setup_hook();
    let remaining_request_ms = remaining_budget_ms(started_at, clock, request_budget_ms);
    if remaining_request_ms == 0 {
        return Err(TransportError::TimedOut("request deadline budget exhausted".to_owned()));
    }
    let spec = build_curl_command_spec_with_max_time(
        program,
        stdin,
        format_curl_max_time(remaining_request_ms),
    );
    let (timeout, process_budget_ms) = curl_process_limit(remaining_request_ms, runner_cap);
    Ok((spec, timeout, process_budget_ms))
}

pub(super) fn prepare_curl_dispatch_with_clock<Clk: ClockPort>(
    program: &ProgramName,
    request: &HttpRequest,
    runner_cap: Option<CliTimeoutSecs>,
    budget_ms: Option<u64>,
    started_at: MonotonicInstant,
    clock: &Clk,
    setup_hook: &mut dyn FnMut(),
) -> Result<(CommandSpec, CliTimeoutSecs, u64), TransportError> {
    prepare_curl_dispatch_with_clock_and_limit(
        program,
        request,
        runner_cap,
        budget_ms,
        started_at,
        clock,
        setup_hook,
        MAX_COMMAND_STDIN_BYTES,
    )
}

pub(super) fn map_curl_stop_status(status: ProcessStopStatus) -> HttpStopStatus {
    match status {
        ProcessStopStatus::ConfirmedWithOutput { output, .. } => interpret_curl_output(&output)
            .map_or(HttpStopStatus::ConfirmedStopped, HttpStopStatus::ConfirmedWithResponse),
        ProcessStopStatus::ConfirmedStopped(_) => HttpStopStatus::ConfirmedStopped,
        ProcessStopStatus::StillRunning => HttpStopStatus::StillRunning,
        ProcessStopStatus::Inconclusive => HttpStopStatus::Inconclusive,
    }
}

pub(super) fn escape_curl_config_value(raw: &str) -> String {
    let mut escaped = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            other => escaped.push(other),
        }
    }
    escaped
}

pub(super) fn build_curl_stdin_config(request: &HttpRequest) -> String {
    let mut cfg = String::new();
    let escaped_url = escape_curl_config_value(request.url.as_str());
    let _ = writeln!(cfg, "url = \"{escaped_url}\"");

    let has_content_type = request
        .headers
        .iter()
        .any(|header| header.name.as_str().eq_ignore_ascii_case("content-type"));
    if !has_content_type {
        let _ = writeln!(cfg, "header = \"Content-Type: application/json\"");
    }

    for header in request.headers.iter() {
        let escaped_name = escape_curl_config_value(header.name.as_str());
        let escaped_value = match &header.value {
            HttpHeaderValue::Plain(value) => escape_curl_config_value(value.as_str()),
            HttpHeaderValue::Bearer(token) => {
                format!("Bearer {}", escape_curl_config_value(token.expose_secret()))
            }
            HttpHeaderValue::ApiKey(key) => escape_curl_config_value(key.expose_secret()),
        };
        let _ = writeln!(cfg, "header = \"{escaped_name}: {escaped_value}\"");
    }

    let escaped_body = escape_curl_config_value(request.body.as_str());
    let _ = writeln!(cfg, "data-raw = \"{escaped_body}\"");
    cfg
}

pub(super) fn parse_curl_stdout(stdout: &str) -> Result<HttpResponse, TransportError> {
    let Some((body, status_line)) = stdout.rsplit_once('\n') else {
        return Err(TransportError::InvalidResponse(
            "curl output missing trailing HTTP status line".to_owned(),
        ));
    };
    let raw_code = status_line
        .trim()
        .parse::<u16>()
        .map_err(|_| TransportError::InvalidResponse("unparseable HTTP status code".to_owned()))?;
    let status_code = NonZeroU16::new(raw_code)
        .and_then(|nz| HttpStatusCode::try_new(nz).ok())
        .ok_or_else(|| {
            TransportError::InvalidResponse(format!(
                "HTTP status code {raw_code} outside 100..=599"
            ))
        })?;
    let body = HttpResponseBody::try_new(body.to_owned()).map_err(|err| {
        TransportError::InvalidResponse(format!("HTTP response body invalid: {err}"))
    })?;
    Ok(HttpResponse { status_code, body })
}
