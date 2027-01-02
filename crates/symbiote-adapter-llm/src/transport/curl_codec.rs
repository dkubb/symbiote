//! `curl -K -` stdin config encoding, stdout parsing, security checks, and verified timeout budgets.

use core::fmt::Write as _;
use core::num::NonZeroU16;

#[cfg(verus_keep_ghost)]
use symbiote_adapter_cli::spec_cli_bytes_nul_free;
use symbiote_adapter_cli::{
    CliTimeoutSecs, CommandArg, CommandArgs, CommandSpec, CommandStdin, ExitCode,
    MAX_CLI_TIMEOUT_SECS, MAX_COMMAND_STDIN_BYTES, ProcessError, ProcessExit, ProcessOutput,
    ProcessStopStatus, ProgramName, ShortCommandArg, StaticArgStr, short_command_arg,
};
use symbiote_runtime::{ClockPort, MonotonicInstant};
#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int, reveal_strlit, seq};
#[cfg(verus_keep_ghost)]
use vstd::std_specs::iter::IteratorSpec;

use super::types::is_sensitive_header_name;
#[cfg(verus_keep_ghost)]
use super::types::{
    spec_http_bytes_nul_free, spec_http_bytes_printable_ascii, spec_http_header_name_bytes,
};
use super::wrappers::{remaining_budget_ms, shortest_http_budget_ms};
use super::{
    HttpBody, HttpHeaderName, HttpHeaderPlainValue, HttpHeaderValue, HttpRequest, HttpResponse,
    HttpResponseBody, HttpStatusCode, HttpStopStatus, TransportError,
};
#[cfg(verus_keep_ghost)]
use crate::config::spec_http_scheme_bytes;
use crate::config::{
    BearerToken, EndpointUrl, GeminiApiKey, MAX_TIMEOUT_SECS, TimeoutSecs, timeout_secs_from_u16,
};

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
        CommandArg::concat_short([
            ShortCommandArg::from(secs),
            short_command_arg!("."),
            ShortCommandArg::from(millis / 100),
            ShortCommandArg::from((millis / 10) % 10),
            ShortCommandArg::from(millis % 10),
        ])
    }
}

verin::verus! {
    /// Total number of `curl` argv tokens produced for every HTTP POST invocation.
    pub(super) const CURL_ARGV_LEN: usize = 11;

    proof fn lemma_http_nul_free_implies_cli_nul_free(bytes: Seq<u8>)
        requires
            spec_http_bytes_nul_free(bytes),
        ensures
            spec_cli_bytes_nul_free(bytes),
    {
    }

    /// Closed set of static `curl` argv tokens required for every HTTP POST invocation.
    #[derive(Clone, Copy)]
    pub(super) enum CurlFixedArg {
        /// Disable `~/.curlrc` loading (`-q`, required as argv[0]).
        DisableCurlrc,
        /// Suppress progress meter while keeping error output (`-sS`).
        SilentShowError,
        /// Disable URL globbing so `{...}` and `[...]` never expand into multiple targets (`--globoff`).
        GlobOff,
        /// Explicit HTTP method flag (`-X`).
        RequestMethodFlag,
        /// HTTP POST method value (`POST`).
        PostMethod,
        /// Per-request timeout flag (`--max-time`).
        MaxTimeFlag,
        /// Stdout status-framing format flag (`--write-out`).
        WriteOutFlag,
        /// Trailing HTTP status code format (`\n%{http_code}`).
        WriteOutHttpCode,
        /// Config file flag (`-K`).
        ConfigFlag,
        /// Standard input config source (`-`).
        ConfigStdin,
    }

    impl CurlFixedArg {
        /// Spec UTF-8 wire bytes for each fixed `curl` argv token.
        pub(super) open spec fn spec_wire_bytes(self) -> Seq<u8> {
            match self {
                Self::DisableCurlrc => vstd::utf8::encode_utf8("-q"@),
                Self::SilentShowError => vstd::utf8::encode_utf8("-sS"@),
                Self::GlobOff => vstd::utf8::encode_utf8("--globoff"@),
                Self::RequestMethodFlag => vstd::utf8::encode_utf8("-X"@),
                Self::PostMethod => vstd::utf8::encode_utf8("POST"@),
                Self::MaxTimeFlag => vstd::utf8::encode_utf8("--max-time"@),
                Self::WriteOutFlag => vstd::utf8::encode_utf8("--write-out"@),
                Self::WriteOutHttpCode => vstd::utf8::encode_utf8("\n%{http_code}"@),
                Self::ConfigFlag => vstd::utf8::encode_utf8("-K"@),
                Self::ConfigStdin => vstd::utf8::encode_utf8("-"@),
            }
        }

        /// Return the canonical bounded NUL-free `curl` argv token verified inside Verus.
        pub(super) const fn wire_str(self) -> (out: &'static str)
            ensures
                vstd::utf8::encode_utf8(out@) == self.spec_wire_bytes(),
                vstd::utf8::encode_utf8(out@).len() <= symbiote_adapter_cli::MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
        {
            match self {
                Self::DisableCurlrc => {
                    proof {
                        reveal_strlit("-q");
                        lemma_nul_free_bytes_iff_nul_free_chars("-q"@);
                        lemma_http_nul_free_implies_cli_nul_free(vstd::utf8::encode_utf8("-q"@));
                    }
                    "-q"
                }
                Self::SilentShowError => {
                    proof {
                        reveal_strlit("-sS");
                        lemma_nul_free_bytes_iff_nul_free_chars("-sS"@);
                        lemma_http_nul_free_implies_cli_nul_free(vstd::utf8::encode_utf8("-sS"@));
                    }
                    "-sS"
                }
                Self::GlobOff => {
                    proof {
                        reveal_strlit("--globoff");
                        lemma_nul_free_bytes_iff_nul_free_chars("--globoff"@);
                        lemma_http_nul_free_implies_cli_nul_free(
                            vstd::utf8::encode_utf8("--globoff"@),
                        );
                    }
                    "--globoff"
                }
                Self::RequestMethodFlag => {
                    proof {
                        reveal_strlit("-X");
                        lemma_nul_free_bytes_iff_nul_free_chars("-X"@);
                        lemma_http_nul_free_implies_cli_nul_free(vstd::utf8::encode_utf8("-X"@));
                    }
                    "-X"
                }
                Self::PostMethod => {
                    proof {
                        reveal_strlit("POST");
                        lemma_nul_free_bytes_iff_nul_free_chars("POST"@);
                        lemma_http_nul_free_implies_cli_nul_free(vstd::utf8::encode_utf8("POST"@));
                    }
                    "POST"
                }
                Self::MaxTimeFlag => {
                    proof {
                        reveal_strlit("--max-time");
                        lemma_nul_free_bytes_iff_nul_free_chars("--max-time"@);
                        lemma_http_nul_free_implies_cli_nul_free(
                            vstd::utf8::encode_utf8("--max-time"@),
                        );
                    }
                    "--max-time"
                }
                Self::WriteOutFlag => {
                    proof {
                        reveal_strlit("--write-out");
                        lemma_nul_free_bytes_iff_nul_free_chars("--write-out"@);
                        lemma_http_nul_free_implies_cli_nul_free(
                            vstd::utf8::encode_utf8("--write-out"@),
                        );
                    }
                    "--write-out"
                }
                Self::WriteOutHttpCode => {
                    proof {
                        reveal_strlit("\n%{http_code}");
                        lemma_nul_free_bytes_iff_nul_free_chars("\n%{http_code}"@);
                        lemma_http_nul_free_implies_cli_nul_free(
                            vstd::utf8::encode_utf8("\n%{http_code}"@),
                        );
                    }
                    "\n%{http_code}"
                }
                Self::ConfigFlag => {
                    proof {
                        reveal_strlit("-K");
                        lemma_nul_free_bytes_iff_nul_free_chars("-K"@);
                        lemma_http_nul_free_implies_cli_nul_free(vstd::utf8::encode_utf8("-K"@));
                    }
                    "-K"
                }
                Self::ConfigStdin => {
                    proof {
                        reveal_strlit("-");
                        lemma_nul_free_bytes_iff_nul_free_chars("-"@);
                        lemma_http_nul_free_implies_cli_nul_free(vstd::utf8::encode_utf8("-"@));
                    }
                    "-"
                }
            }
        }

        /// Convert this fixed `curl` token into a verified bounded NUL-free [`CommandArg`].
        pub(super) fn to_command_arg(self) -> (out: CommandArg)
            ensures
                out@ == self.spec_wire_bytes(),
                out@.len() <= symbiote_adapter_cli::MAX_COMMAND_ARG_BYTES,
                spec_cli_bytes_nul_free(out@),
        {
            let raw = self.wire_str();
            // `wire_str` proves both `<= MAX_COMMAND_ARG_BYTES` (131_071) and NUL-freedom
            // in Verus, so `try_new` always returns `Some`.
            let validated = StaticArgStr::try_new(raw).unwrap_or(StaticArgStr::empty());
            CommandArg::from_static_str(validated)
        }
    }

    /// Canonical ordered UTF-8 byte sequence required for every `curl` POST invocation.
    pub(super) open spec fn spec_expected_curl_argv_bytes(max_time_bytes: Seq<u8>) -> Seq<Seq<u8>> {
        seq![
            CurlFixedArg::DisableCurlrc.spec_wire_bytes(),
            CurlFixedArg::SilentShowError.spec_wire_bytes(),
            CurlFixedArg::GlobOff.spec_wire_bytes(),
            CurlFixedArg::RequestMethodFlag.spec_wire_bytes(),
            CurlFixedArg::PostMethod.spec_wire_bytes(),
            CurlFixedArg::MaxTimeFlag.spec_wire_bytes(),
            max_time_bytes,
            CurlFixedArg::WriteOutFlag.spec_wire_bytes(),
            CurlFixedArg::WriteOutHttpCode.spec_wire_bytes(),
            CurlFixedArg::ConfigFlag.spec_wire_bytes(),
            CurlFixedArg::ConfigStdin.spec_wire_bytes(),
        ]
    }

    /// Spec predicate asserting `argv` passes `--globoff` to disable URL globbing.
    pub(super) open spec fn spec_curl_argv_disables_globbing(argv: Seq<Seq<u8>>) -> bool {
        exists|i: int|
            0 <= i < argv.len()
                && (#[trigger] argv[i]) == vstd::utf8::encode_utf8("--globoff"@)
    }

    /// Spec predicate asserting `argv` disables `.curlrc` first with `-q`.
    pub(super) open spec fn spec_curl_argv_disables_curlrc_first(argv: Seq<Seq<u8>>) -> bool {
        argv.len() > 0 && argv[0] == vstd::utf8::encode_utf8("-q"@)
    }

    /// Spec predicate asserting `argv` passes `-K -` so credentials and URLs stay on stdin.
    pub(super) open spec fn spec_curl_argv_reads_stdin_config(argv: Seq<Seq<u8>>) -> bool {
        exists|i: int|
            0 <= i && i + 1 < argv.len()
                && (#[trigger] argv[i]) == vstd::utf8::encode_utf8("-K"@)
                && argv[i + 1] == vstd::utf8::encode_utf8("-"@)
    }

    /// Construct the runtime `curl` POST [`CommandArgs`] with `-q`, `--globoff`,
    /// and `-K -` verified directly inside Verus.
    pub(super) fn build_curl_command_args(max_time_arg: CommandArg) -> (out: CommandArgs)
        ensures
            out@.len() == CURL_ARGV_LEN,
            out@.len() <= symbiote_adapter_cli::MAX_COMMAND_ARGS,
            CommandArgs::spec_arg_bytes(out@) == spec_expected_curl_argv_bytes(max_time_arg@),
            spec_curl_argv_disables_curlrc_first(CommandArgs::spec_arg_bytes(out@)),
            spec_curl_argv_disables_globbing(CommandArgs::spec_arg_bytes(out@)),
            spec_curl_argv_reads_stdin_config(CommandArgs::spec_arg_bytes(out@)),
    {
        let args: [CommandArg; CURL_ARGV_LEN] = [
            CurlFixedArg::DisableCurlrc.to_command_arg(),
            CurlFixedArg::SilentShowError.to_command_arg(),
            CurlFixedArg::GlobOff.to_command_arg(),
            CurlFixedArg::RequestMethodFlag.to_command_arg(),
            CurlFixedArg::PostMethod.to_command_arg(),
            CurlFixedArg::MaxTimeFlag.to_command_arg(),
            max_time_arg,
            CurlFixedArg::WriteOutFlag.to_command_arg(),
            CurlFixedArg::WriteOutHttpCode.to_command_arg(),
            CurlFixedArg::ConfigFlag.to_command_arg(),
            CurlFixedArg::ConfigStdin.to_command_arg(),
        ];
        let out = CommandArgs::from_validated_array(args);
        proof {
            let argv = CommandArgs::spec_arg_bytes(out@);
            assert(argv =~= spec_expected_curl_argv_bytes(max_time_arg@));
            assert(argv[0] == vstd::utf8::encode_utf8("-q"@));
            assert(argv[2] == vstd::utf8::encode_utf8("--globoff"@));
            assert(argv[9] == vstd::utf8::encode_utf8("-K"@));
            assert(argv[10] == vstd::utf8::encode_utf8("-"@));
        }
        out
    }
}

pub(super) fn build_curl_command_spec_with_max_time(
    program: &ProgramName,
    stdin: CommandStdin,
    max_time_arg: CommandArg,
) -> CommandSpec {
    let args = build_curl_command_args(max_time_arg);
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

verin::verus! {
    /// Spec expansion of one non-NUL scalar into a double-quoted `curl -K -` config value.
    pub(super) open spec fn spec_escape_curl_char(ch: char) -> Seq<char> {
        match ch {
            '\\' => seq!['\\', '\\'],
            '"' => seq!['\\', '"'],
            '\n' => seq!['\\', 'n'],
            '\r' => seq!['\\', 'r'],
            '\t' => seq!['\\', 't'],
            other => seq![other],
        }
    }

    /// Spec expansion of a scalar sequence for a double-quoted `curl -K -` config value.
    pub(super) open spec fn spec_escape_curl_chars(chars: Seq<char>) -> Seq<char>
        decreases chars.len(),
    {
        if chars.len() == 0 {
            Seq::empty()
        } else {
            spec_escape_curl_chars(chars.drop_last()) + spec_escape_curl_char(chars.last())
        }
    }

    /// Spec predicate asserting `chars` contains no embedded NUL (`'\0'`) scalar.
    pub(super) open spec fn spec_chars_nul_free(chars: Seq<char>) -> bool {
        forall|i: int| 0 <= i < chars.len() ==> (#[trigger] chars[i]) != '\0'
    }

    /// Spec predicate asserting `chars` contains no raw NUL or unescaped line/tab controls.
    pub(super) open spec fn spec_escaped_curl_chars_safe(chars: Seq<char>) -> bool {
        forall|i: int|
            0 <= i < chars.len() ==> {
                let c = #[trigger] chars[i];
                c != '\0' && c != '\n' && c != '\r' && c != '\t'
            }
    }

    proof fn lemma_encode_scalar_nul_free_iff_nonzero(ch: char)
        ensures
            spec_http_bytes_nul_free(vstd::utf8::encode_scalar(ch as u32)) <==> ch != '\0',
    {
        let cp = ch as u32;
        let bytes = vstd::utf8::encode_scalar(cp);
        if cp <= 0x7f {
            assert(bytes == seq![vstd::utf8::leading_byte_width_1(cp)]);
            assert((cp as u8) == 0u8 <==> cp == 0u32) by (bit_vector)
                requires cp <= 0x7fu32;
            assert(vstd::utf8::leading_byte_width_1(cp) == (cp as u8)) by (bit_vector)
                requires cp <= 0x7fu32;
            assert(bytes[0] == vstd::utf8::leading_byte_width_1(cp));
        } else if cp <= 0x7ff {
            assert(bytes.len() == 2);
            assert(vstd::utf8::leading_byte_width_2(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::last_continuation_byte(cp) != 0u8) by (bit_vector);
        } else if cp <= 0xffff {
            assert(bytes.len() == 3);
            assert(vstd::utf8::leading_byte_width_3(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::second_last_continuation_byte(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::last_continuation_byte(cp) != 0u8) by (bit_vector);
        } else {
            assert(bytes.len() == 4);
            assert(vstd::utf8::leading_byte_width_4(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::third_last_continuation_byte(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::second_last_continuation_byte(cp) != 0u8) by (bit_vector);
            assert(vstd::utf8::last_continuation_byte(cp) != 0u8) by (bit_vector);
        }
    }

    proof fn lemma_encode_utf8_singleton(ch: char)
        ensures
            vstd::utf8::encode_utf8(seq![ch]) =~= vstd::utf8::encode_scalar(ch as u32),
    {
        let s = seq![ch];
        vstd::utf8::encode_utf8_first_scalar(s);
        assert(s.skip(1) =~= Seq::empty());
        assert(vstd::utf8::encode_utf8(Seq::empty()) =~= Seq::empty());
    }

    proof fn lemma_escape_curl_char_utf8_bytes_bound(ch: char)
        ensures
            vstd::utf8::encode_utf8(spec_escape_curl_char(ch)).len()
                <= 2 * vstd::utf8::encode_scalar(ch as u32).len(),
    {
        let escaped = spec_escape_curl_char(ch);
        let raw_scalar = vstd::utf8::encode_scalar(ch as u32);
        match ch {
            '\\' | '"' | '\n' | '\r' | '\t' => {
                assert(raw_scalar.len() == 1);
                let tail = escaped.skip(1);
                assert(tail =~= seq![escaped[1]]);
                vstd::utf8::encode_utf8_first_scalar(escaped);
                lemma_encode_utf8_singleton(escaped[1]);
                assert(vstd::utf8::encode_scalar(escaped[0] as u32).len() == 1);
                assert(vstd::utf8::encode_scalar(escaped[1] as u32).len() == 1);
                assert(vstd::utf8::encode_utf8(escaped).len() == 2);
            }
            _ => {
                assert(escaped =~= seq![ch]);
                lemma_encode_utf8_singleton(ch);
            }
        }
    }

    proof fn lemma_escape_curl_chars_utf8_bytes_bound(chars: Seq<char>)
        ensures
            vstd::utf8::encode_utf8(spec_escape_curl_chars(chars)).len()
                <= 2 * vstd::utf8::encode_utf8(chars).len(),
        decreases chars.len(),
    {
        if chars.len() > 0 {
            let prefix = chars.drop_last();
            let last = chars.last();
            let last_seq = seq![last];
            assert(chars =~= prefix + last_seq);
            lemma_encode_utf8_singleton(last);
            vstd::utf8::encode_utf8_concat(prefix, last_seq);
            vstd::utf8::encode_utf8_concat(
                spec_escape_curl_chars(prefix),
                spec_escape_curl_char(last),
            );
            lemma_escape_curl_chars_utf8_bytes_bound(prefix);
            lemma_escape_curl_char_utf8_bytes_bound(last);
        }
    }

    proof fn lemma_nul_free_bytes_iff_nul_free_chars(chars: Seq<char>)
        ensures
            spec_http_bytes_nul_free(vstd::utf8::encode_utf8(chars))
                <==> spec_chars_nul_free(chars),
            vstd::utf8::encode_utf8(chars).len() <= 4 * chars.len(),
        decreases chars.len(),
    {
        if chars.len() > 0 {
            let first = chars[0];
            let rest = chars.drop_first();
            let first_bytes = vstd::utf8::encode_scalar(first as u32);
            let rest_bytes = vstd::utf8::encode_utf8(rest);
            let all_bytes = vstd::utf8::encode_utf8(chars);
            assert(all_bytes == first_bytes + rest_bytes);
            lemma_encode_scalar_nul_free_iff_nonzero(first);
            lemma_nul_free_bytes_iff_nul_free_chars(rest);

            if spec_http_bytes_nul_free(all_bytes) {
                assert(spec_http_bytes_nul_free(first_bytes)) by {
                    assert forall|k: int| 0 <= k < first_bytes.len()
                        implies (#[trigger] first_bytes[k]) != 0u8 by {
                        assert(first_bytes[k] == all_bytes[k]);
                    };
                };
                assert(spec_http_bytes_nul_free(rest_bytes)) by {
                    assert forall|k: int| 0 <= k < rest_bytes.len()
                        implies (#[trigger] rest_bytes[k]) != 0u8 by {
                        assert(rest_bytes[k] == all_bytes[first_bytes.len() + k]);
                    };
                };
                assert forall|i: int| 0 <= i < chars.len() implies (#[trigger] chars[i]) != '\0' by {
                    if i > 0 {
                        assert(chars[i] == rest[i - 1]);
                    }
                };
            }
            if spec_chars_nul_free(chars) {
                assert(first != '\0');
                assert(spec_chars_nul_free(rest)) by {
                    assert forall|i: int| 0 <= i < rest.len() implies (#[trigger] rest[i]) != '\0' by {
                        assert(rest[i] == chars[i + 1]);
                    };
                };
                assert forall|k: int| 0 <= k < all_bytes.len()
                    implies (#[trigger] all_bytes[k]) != 0u8 by {
                    if k < first_bytes.len() {
                        assert(all_bytes[k] == first_bytes[k]);
                    } else {
                        assert(all_bytes[k] == rest_bytes[k - first_bytes.len()]);
                    }
                };
            }
        }
    }

    fn escape_nul_free_curl_config_value(raw: &str) -> (out: String)
        requires
            spec_chars_nul_free(raw@),
        ensures
            out@ == spec_escape_curl_chars(raw@),
            spec_escaped_curl_chars_safe(out@),
            out@.len() <= 2 * raw@.len(),
    {
        let mut escaped = String::new();
        let mut chars = raw.chars();
        #[cfg(verus_keep_ghost)]
        let ghost mut consumed: int = 0;

        loop
            invariant_except_break
                chars.remaining() == raw@.skip(consumed),
                chars.obeys_prophetic_iter_laws(),
            invariant
                0 <= consumed <= raw@.len(),
                spec_chars_nul_free(raw@),
                escaped@ == spec_escape_curl_chars(raw@.take(consumed)),
                spec_escaped_curl_chars_safe(escaped@),
                escaped@.len() <= 2 * consumed,
            ensures
                consumed == raw@.len(),
                escaped@ == spec_escape_curl_chars(raw@),
                spec_escaped_curl_chars_safe(escaped@),
                escaped@.len() <= 2 * raw@.len(),
            decreases raw@.len() - consumed,
        {
            match chars.next() {
                None => {
                    proof {
                        assert(consumed == raw@.len());
                        assert(raw@.take(consumed) =~= raw@);
                    }
                    break;
                }
                Some(ch) => {
                    #[cfg(verus_keep_ghost)]
                    let ghost prev = escaped@;
                    proof {
                        assert(raw@[consumed] == ch);
                        assert(ch != '\0');
                        assert(raw@.take(consumed + 1).drop_last() =~= raw@.take(consumed));
                        assert(raw@.take(consumed + 1).last() == ch);
                    }
                    match ch {
                        '\\' => {
                            escaped.push('\\');
                            escaped.push('\\');
                        }
                        '"' => {
                            escaped.push('\\');
                            escaped.push('"');
                        }
                        '\n' => {
                            escaped.push('\\');
                            escaped.push('n');
                        }
                        '\r' => {
                            escaped.push('\\');
                            escaped.push('r');
                        }
                        '\t' => {
                            escaped.push('\\');
                            escaped.push('t');
                        }
                        other => escaped.push(other),
                    }
                    proof {
                        let added = spec_escape_curl_char(ch);
                        assert(escaped@ =~= prev + added);
                        consumed = consumed + 1;
                        assert(escaped@ =~= spec_escape_curl_chars(raw@.take(consumed)));
                        assert forall|i: int| 0 <= i < escaped@.len() implies {
                            let c = #[trigger] escaped@[i];
                            c != '\0' && c != '\n' && c != '\r' && c != '\t'
                        } by {
                            if i < prev.len() {
                                assert(escaped@[i] == prev[i]);
                            } else {
                                assert(escaped@[i] == added[i - prev.len()]);
                            }
                        };
                    }
                }
            }
        }
        escaped
    }

    /// Closed set of Verus-verified NUL-free values permitted inside double-quoted
    /// `curl -K -` stdin config entries.
    #[derive(Clone, Copy)]
    pub(super) enum CurlConfigValue<'a> {
        /// Validated single-line HTTP or HTTPS endpoint URL.
        EndpointUrl(&'a EndpointUrl),
        /// Validated ASCII token HTTP header name.
        HeaderName(&'a HttpHeaderName),
        /// Validated single-line non-secret HTTP header value.
        HeaderPlainValue(&'a HttpHeaderPlainValue),
        /// Sealed single-line bearer authentication token.
        BearerToken(&'a BearerToken),
        /// Sealed single-line Gemini API key.
        GeminiApiKey(&'a GeminiApiKey),
        /// Bounded non-empty NUL-free HTTP request body.
        HttpBody(&'a HttpBody),
    }

    impl CurlConfigValue<'_> {
        /// Spec UTF-8 byte sequence carried by this validated curl config value.
        pub(super) open spec fn spec_bytes(self) -> Seq<u8> {
            match self {
                CurlConfigValue::EndpointUrl(url) => url@,
                CurlConfigValue::HeaderName(name) => name@,
                CurlConfigValue::HeaderPlainValue(value) => value@,
                CurlConfigValue::BearerToken(token) => token@,
                CurlConfigValue::GeminiApiKey(key) => key@,
                CurlConfigValue::HttpBody(body) => body@,
            }
        }

        /// Variant-specific validity contract preserved by [`Self::as_str`].
        pub(super) open spec fn spec_value_valid(self, bytes: Seq<u8>) -> bool {
            match self {
                CurlConfigValue::EndpointUrl(_) => {
                    8 <= bytes.len()
                        && bytes.len() <= 2048
                        && spec_http_bytes_printable_ascii(bytes)
                        && spec_http_scheme_bytes(bytes)
                }
                CurlConfigValue::HeaderName(_) => {
                    1 <= bytes.len()
                        && bytes.len() <= 128
                        && spec_http_header_name_bytes(bytes)
                }
                CurlConfigValue::HeaderPlainValue(_) => {
                    1 <= bytes.len()
                        && bytes.len() <= 4096
                        && spec_http_bytes_printable_ascii(bytes)
                }
                CurlConfigValue::BearerToken(_) => {
                    1 <= bytes.len()
                        && bytes.len() <= 4096
                        && spec_http_bytes_printable_ascii(bytes)
                }
                CurlConfigValue::GeminiApiKey(_) => {
                    1 <= bytes.len()
                        && bytes.len() <= 4096
                        && spec_http_bytes_printable_ascii(bytes)
                }
                CurlConfigValue::HttpBody(_) => {
                    1 <= bytes.len()
                        && bytes.len() <= 1_048_576
                        && spec_http_bytes_nul_free(bytes)
                }
            }
        }

        /// Borrow the validated NUL-free UTF-8 text of this curl config value.
        pub(super) fn as_str(&self) -> (out: &str)
            ensures
                vstd::utf8::encode_utf8(out@) == self.spec_bytes(),
                1 <= vstd::utf8::encode_utf8(out@).len(),
                vstd::utf8::encode_utf8(out@).len() <= 1_048_576,
                spec_http_bytes_nul_free(vstd::utf8::encode_utf8(out@)),
                self.spec_value_valid(vstd::utf8::encode_utf8(out@)),
        {
            match self {
                CurlConfigValue::EndpointUrl(url) => url.as_str(),
                CurlConfigValue::HeaderName(name) => name.as_str(),
                CurlConfigValue::HeaderPlainValue(value) => value.as_str(),
                CurlConfigValue::BearerToken(token) => token.expose_secret(),
                CurlConfigValue::GeminiApiKey(key) => key.expose_secret(),
                CurlConfigValue::HttpBody(body) => body.as_str(),
            }
        }
    }

    /// Escape one validated NUL-free value for a double-quoted `curl -K -` config entry.
    pub(super) fn escape_curl_config_value(value: CurlConfigValue<'_>) -> (out: String)
        ensures
            out@ == spec_escape_curl_chars(vstd::utf8::decode_utf8(value.spec_bytes())),
            spec_escaped_curl_chars_safe(out@),
            vstd::utf8::encode_utf8(out@).len() <= 2 * value.spec_bytes().len(),
            vstd::utf8::encode_utf8(out@).len() <= 2 * 1_048_576,
    {
        let raw = value.as_str();
        proof {
            vstd::utf8::encode_utf8_decode_utf8(raw@);
            lemma_nul_free_bytes_iff_nul_free_chars(raw@);
            lemma_escape_curl_chars_utf8_bytes_bound(raw@);
        }
        escape_nul_free_curl_config_value(raw)
    }
}

pub(super) fn build_curl_stdin_config(request: &HttpRequest) -> String {
    let mut cfg = String::new();
    let escaped_url = escape_curl_config_value(CurlConfigValue::EndpointUrl(&request.url));
    let _ = writeln!(cfg, "url = \"{escaped_url}\"");

    let has_content_type = request
        .headers
        .iter()
        .any(|header| header.name.as_str().eq_ignore_ascii_case("content-type"));
    if !has_content_type {
        let _ = writeln!(cfg, "header = \"Content-Type: application/json\"");
    }

    for header in request.headers.iter() {
        let escaped_name = escape_curl_config_value(CurlConfigValue::HeaderName(&header.name));
        let escaped_value = match &header.value {
            HttpHeaderValue::Plain(value) => {
                escape_curl_config_value(CurlConfigValue::HeaderPlainValue(value))
            }
            HttpHeaderValue::Bearer(token) => {
                format!("Bearer {}", escape_curl_config_value(CurlConfigValue::BearerToken(token)))
            }
            HttpHeaderValue::ApiKey(key) => {
                escape_curl_config_value(CurlConfigValue::GeminiApiKey(key))
            }
        };
        let _ = writeln!(cfg, "header = \"{escaped_name}: {escaped_value}\"");
    }

    let escaped_body = escape_curl_config_value(CurlConfigValue::HttpBody(&request.body));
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

#[cfg(test)]
#[path = "../../tests/unit/curl_codec.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/curl_codec.rs"]
mod proptests;
