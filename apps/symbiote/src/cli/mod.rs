//! Fail-closed command-line argument model and parser for `symbiote`.
//!
//! Uses `verin` closed sets and bounded domains so invalid subcommands,
//! unsupported provider values, out-of-range counts, empty goals, and secret
//! CLI flags fail closed before composition starts.

mod babl_f;
mod review;
mod run;
mod task_timeout;
mod types;
mod watch;

use core::error::Error as _;
use std::ffi::{OsStr, OsString};

use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Parser, Subcommand};
#[cfg(feature = "sim")]
use symbiote_sim::SimSeed;

use self::babl_f::{ClapBablFArgs, build_babl_f_command};
use self::review::{ClapReviewArgs, build_review_options};
#[cfg(feature = "sim")]
use self::run::{ClapDemoArgs, ClapDstArgs};
use self::run::{
    ClapReconcileArgs, ClapRunArgs, ClapRunPlanArgs, ClapStatusArgs, build_reconcile_options,
    build_run_options, build_run_plan_options,
};
use self::watch::{ClapWatchArgs, build_watch_options};

#[cfg(feature = "sim")]
pub use self::run::{DemoOptions, DstOptions};
pub use self::run::{ReconcileOptions, RunOptions, RunPlanOptions, StatusOptions};
pub use self::task_timeout::TaskTimeout;
#[cfg(verus_keep_ghost)]
pub(crate) use self::types::lemma_cli_defaults_in_bounds;
pub use self::types::{
    AppCommand, CatalogMode, CliCommand, CliEnvPassthrough, CliInfoText, CliParseError,
    CliProviderChoice, DEFAULT_DST_SEEDS, DEFAULT_MAX_BLOCKED_POLLS, DEFAULT_MAX_TICKS,
    DEFAULT_PLAN_CAPACITY, DEFAULT_PLAN_MAX_TICKS, DEFAULT_POLL_INTERVAL_MS, DEFAULT_SEED,
    DemoMode, ExecutionMode, GoalText, MAX_BLOCKED_POLLS, MAX_PLAN_CAPACITY, MAX_SESSION_TICKS,
    MaxBlockedPolls, MaxTicks, OutputFormat, PlanCapacity, PlanFilterMode, PlanPath,
    PollIntervalMs, ProviderChoice, ReconcileEvidence, ReconcileTarget, ResumeMode, SeedCount,
    StateDirPath, usage_text,
};

#[derive(Parser, Debug)]
#[command(
    name = "sym",
    version = env!("CARGO_PKG_VERSION"),
    about = "Symbiote Petri-net agentic workflow harness",
    subcommand_required = true,
    arg_required_else_help = false
)]
struct ClapCli {
    #[command(subcommand)]
    command: ClapCommand,
}

#[derive(Subcommand, Debug)]
enum ClapCommand {
    /// Run the hierarchical dynamic-splice workflow simulation demo.
    #[cfg(feature = "sim")]
    Demo(ClapDemoArgs),
    /// Run a multi-seed chaos deterministic simulation sweep.
    #[cfg(feature = "sim")]
    Dst(ClapDstArgs),
    /// Emit the structured provider response JSON Schema.
    Schema,
    /// Run a live provider workflow session.
    Run(ClapRunArgs),
    /// Compile and run a plan.yaml workflow through concurrent CLI workers.
    #[command(name = "run-plan")]
    RunPlan(ClapRunPlanArgs),
    /// Inspect a durable session state directory read-only.
    Status(ClapStatusArgs),
    /// Reconcile stranded in-doubt jobs with explicit operator retry evidence.
    Reconcile(ClapReconcileArgs),
    /// Watch a local Git ref and run budgeted verification passes over detached worktrees.
    Watch(ClapWatchArgs),
    /// Run a read-only foreign babl-f cross-review against a pinned Git revision range.
    Review(ClapReviewArgs),
    /// Run babl-f promotion, alignment, compaction, and human-ruling workflows.
    #[command(name = "babl-f")]
    BablF(ClapBablFArgs),
}

fn matched_secret_flag_bytes(arg: &[u8]) -> Option<&'static str> {
    const SECRET_FLAGS: [(&[u8], &str); 4] = [
        (b"--api-key", "--api-key"),
        (b"--bearer-token", "--bearer-token"),
        (b"--token", "--token"),
        (b"--secret", "--secret"),
    ];
    SECRET_FLAGS.into_iter().find_map(|(prefix, canonical)| {
        if arg == prefix || arg.strip_prefix(prefix).is_some_and(|tail| tail.first() == Some(&b'='))
        {
            Some(canonical)
        } else {
            None
        }
    })
}

fn canonical_flag_name(raw: &str) -> &'static str {
    let head = raw.split_whitespace().next().unwrap_or(raw);
    match head {
        #[cfg(feature = "sim")]
        "--seed" => "--seed",
        #[cfg(feature = "sim")]
        "--chaos" => "--chaos",
        "--json" => "--json",
        #[cfg(feature = "sim")]
        "--start-seed" => "--start-seed",
        #[cfg(feature = "sim")]
        "--seeds" => "--seeds",
        "--provider" => "--provider",
        "--goal" => "--goal",
        "--model" => "--model",
        "--base-url" => "--base-url",
        "--worker-mode" => "--worker-mode",
        "--pass-env" => "--pass-env",
        "--pass-secret-env" => "--pass-secret-env",
        "--max-ticks" => "--max-ticks",
        "--capacity" => "--capacity",
        "--filter" => "--filter",
        "--catalog" => "--catalog",
        "--state-dir" => "--state-dir",
        "--resume" => "--resume",
        "--dry-run" => "--dry-run",
        "--poll-ms" => "--poll-ms",
        "--max-blocked-polls" => "--max-blocked-polls",
        "--task-timeout" => "--task-timeout",
        "--liveness-timeout-secs" => "--liveness-timeout-secs",
        "--build-cache" => "--build-cache",
        "--gate-cmd" => "--gate-cmd",
        "--gate-spec" => "--gate-spec",
        "--max-task-tries" => "--max-task-tries",
        "--job" => "--job",
        "--all" => "--all",
        "--evidence" => "--evidence",
        "--ref" => "--ref",
        "--repo" => "--repo",
        "--scratch-dir" => "--scratch-dir",
        "--signal-log" => "--signal-log",
        "--pass-budget-secs" => "--pass-budget-secs",
        "--dst-seeds" => "--dst-seeds",
        "--max-passes" => "--max-passes",
        "--continuous" => "--continuous",
        "--cov-probe-every" => "--cov-probe-every",
        "--mutants-probe-every" => "--mutants-probe-every",
        "--max-window-budget-ms" => "--max-window-budget-ms",
        "--once" => "--once",
        "--max-cycles" => "--max-cycles",
        "--pack" => "--pack",
        "--rev" => "--rev",
        "--stratum" => "--stratum",
        "--output-log" => "--output-log",
        "--preferences" => "--preferences",
        "--commit" => "--commit",
        "--record" => "--record",
        "--target" => "--target",
        "--verdict" => "--verdict",
        "--rationale" => "--rationale",
        "--supersedes" => "--supersedes",
        "--winning-rule" => "--winning-rule",
        "--yielding-rule" => "--yielding-rule",
        "--trade-off-why" => "--trade-off-why",
        "--trade-off-context" => "--trade-off-context",
        "--replacement-layer" => "--replacement-layer",
        "--retired-layer" => "--retired-layer",
        "--mutants-tested" => "--mutants-tested",
        "--mutants-killed" => "--mutants-killed",
        "--fix" => "--fix",
        "--candidate" => "--candidate",
        "--kind" => "--kind",
        "--rule-id" => "--rule-id",
        "--timeout-secs" => "--timeout-secs",
        "--crate" => "--crate",
        "--tag" => "--tag",
        "--burndown" => "--burndown",
        "--plan-file" => "--plan-file",
        "--draft-branch" => "--draft-branch",
        "--autofix-tool" => "--autofix-tool",
        "<plan.yaml>" => "<plan.yaml>",
        "<state-dir>" => "<state-dir>",
        _ => "<argument>",
    }
}

fn try_cli_info_text(raw: String) -> Result<CliInfoText, CliParseError> {
    CliInfoText::try_new(raw).map_err(|err| CliParseError::UnexpectedArgument(err.to_string()))
}

fn bound_cli_info_text(raw: String) -> Result<CliInfoText, CliParseError> {
    let trimmed = if raw.len() > 16_384 {
        let cut = raw.floor_char_boundary(16_384);
        raw[..cut].to_owned()
    } else if raw.is_empty() {
        usage_text().to_owned()
    } else {
        raw
    };
    try_cli_info_text(trimmed)
}

fn value_taking_flag_name(token: &str) -> Option<&'static str> {
    match token {
        #[cfg(feature = "sim")]
        "--seed" => Some("--seed"),
        #[cfg(feature = "sim")]
        "--start-seed" => Some("--start-seed"),
        #[cfg(feature = "sim")]
        "--seeds" => Some("--seeds"),
        "--provider" => Some("--provider"),
        "--goal" => Some("--goal"),
        "--model" => Some("--model"),
        "--base-url" => Some("--base-url"),
        "--worker-mode" => Some("--worker-mode"),
        "--pass-env" => Some("--pass-env"),
        "--pass-secret-env" => Some("--pass-secret-env"),
        "--max-ticks" => Some("--max-ticks"),
        "--capacity" => Some("--capacity"),
        "--filter" => Some("--filter"),
        "--catalog" => Some("--catalog"),
        "--state-dir" => Some("--state-dir"),
        "--poll-ms" => Some("--poll-ms"),
        "--max-blocked-polls" => Some("--max-blocked-polls"),
        "--task-timeout" => Some("--task-timeout"),
        "--liveness-timeout-secs" => Some("--liveness-timeout-secs"),
        "--build-cache" => Some("--build-cache"),
        "--gate-cmd" => Some("--gate-cmd"),
        "--gate-spec" => Some("--gate-spec"),
        "--max-task-tries" => Some("--max-task-tries"),
        "--job" => Some("--job"),
        "--evidence" => Some("--evidence"),
        "--ref" => Some("--ref"),
        "--repo" => Some("--repo"),
        "--scratch-dir" => Some("--scratch-dir"),
        "--signal-log" => Some("--signal-log"),
        "--pass-budget-secs" => Some("--pass-budget-secs"),
        "--dst-seeds" => Some("--dst-seeds"),
        "--max-passes" => Some("--max-passes"),
        "--cov-probe-every" => Some("--cov-probe-every"),
        "--mutants-probe-every" => Some("--mutants-probe-every"),
        "--max-window-budget-ms" => Some("--max-window-budget-ms"),
        "--max-cycles" => Some("--max-cycles"),
        "--pack" => Some("--pack"),
        "--rev" => Some("--rev"),
        "--stratum" => Some("--stratum"),
        "--output-log" => Some("--output-log"),
        "--preferences" => Some("--preferences"),
        "--commit" => Some("--commit"),
        "--target" => Some("--target"),
        "--verdict" => Some("--verdict"),
        "--rationale" => Some("--rationale"),
        "--supersedes" => Some("--supersedes"),
        "--winning-rule" => Some("--winning-rule"),
        "--yielding-rule" => Some("--yielding-rule"),
        "--trade-off-why" => Some("--trade-off-why"),
        "--trade-off-context" => Some("--trade-off-context"),
        "--replacement-layer" => Some("--replacement-layer"),
        "--retired-layer" => Some("--retired-layer"),
        "--mutants-tested" => Some("--mutants-tested"),
        "--mutants-killed" => Some("--mutants-killed"),
        "--fix" => Some("--fix"),
        "--candidate" => Some("--candidate"),
        "--kind" => Some("--kind"),
        "--rule-id" => Some("--rule-id"),
        "--timeout-secs" => Some("--timeout-secs"),
        "--crate" => Some("--crate"),
        "--tag" => Some("--tag"),
        "--burndown" => Some("--burndown"),
        "--plan-file" => Some("--plan-file"),
        "--draft-branch" => Some("--draft-branch"),
        "--autofix-tool" => Some("--autofix-tool"),
        _ => None,
    }
}

fn preceding_value_flag(argv: &[String], offending: &str) -> Option<&'static str> {
    for pair in argv.windows(2) {
        if pair[0] == "--" {
            break;
        }
        let matches_token = pair[1] == offending
            || (offending.starts_with('-')
                && !offending.starts_with("--")
                && offending.len() == 2
                && pair[1].starts_with('-')
                && !pair[1].starts_with("--")
                && pair[1][1..].contains(&offending[1..]));
        if matches_token && let Some(flag) = value_taking_flag_name(&pair[0]) {
            return Some(flag);
        }
    }
    None
}

fn value_flag_missing_before_flag_token(argv: &[String]) -> Option<&'static str> {
    for pair in argv.windows(2) {
        if pair[0] == "--" {
            break;
        }
        if pair[1].starts_with('-')
            && let Some(flag) = value_taking_flag_name(&pair[0])
        {
            return Some(flag);
        }
    }
    None
}

fn is_redacted_value_flag(flag: &str) -> bool {
    matches!(flag, "--pass-env" | "--pass-secret-env")
}

fn map_clap_error(err: &clap::Error, argv: &[String]) -> Result<CliCommand, CliParseError> {
    match err.kind() {
        ErrorKind::DisplayHelp => {
            if let Some(prev_flag) = value_flag_missing_before_flag_token(argv) {
                return Err(CliParseError::MissingFlagValue(prev_flag));
            }
            bound_cli_info_text(err.to_string()).map(CliCommand::Help)
        }
        ErrorKind::DisplayVersion => {
            if let Some(prev_flag) = value_flag_missing_before_flag_token(argv) {
                return Err(CliParseError::MissingFlagValue(prev_flag));
            }
            bound_cli_info_text(err.to_string()).map(CliCommand::Version)
        }
        ErrorKind::MissingSubcommand | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand => {
            Err(CliParseError::MissingSubcommand)
        }
        ErrorKind::InvalidSubcommand => {
            let sub = err.get(ContextKind::InvalidSubcommand).map_or_default(ToString::to_string);
            Err(CliParseError::UnknownSubcommand(sub))
        }
        ErrorKind::UnknownArgument => {
            let arg = err.get(ContextKind::InvalidArg).map_or_default(ToString::to_string);
            if arg.starts_with('-')
                && let Some(prev_flag) = preceding_value_flag(argv, &arg)
            {
                return Err(CliParseError::MissingFlagValue(prev_flag));
            }
            if arg.starts_with('-') {
                Err(CliParseError::UnknownFlag(arg))
            } else {
                Err(CliParseError::UnexpectedArgument(arg))
            }
        }
        ErrorKind::TooManyValues => {
            let arg = err
                .get(ContextKind::InvalidValue)
                .or_else(|| err.get(ContextKind::InvalidArg))
                .map_or_default(ToString::to_string);
            Err(CliParseError::UnexpectedArgument(arg))
        }
        ErrorKind::ArgumentConflict => {
            let raw = err.get(ContextKind::InvalidArg).map_or_default(ToString::to_string);
            Err(CliParseError::DuplicateFlag(canonical_flag_name(&raw)))
        }
        ErrorKind::InvalidValue => {
            let raw_arg = err.get(ContextKind::InvalidArg).map_or_default(ToString::to_string);
            let flag = canonical_flag_name(&raw_arg);
            let value = err.get(ContextKind::InvalidValue).map(ToString::to_string);
            match value {
                None => Err(CliParseError::MissingFlagValue(flag)),
                Some(val) if val.is_empty() => Err(CliParseError::MissingFlagValue(flag)),
                Some(val) => {
                    let (safe_value, detail) = if is_redacted_value_flag(flag) {
                        ("<redacted>".to_owned(), "invalid environment variable name".to_owned())
                    } else {
                        (val, err.to_string())
                    };
                    Err(CliParseError::InvalidFlagValue { flag, value: safe_value, detail })
                }
            }
        }
        ErrorKind::ValueValidation => {
            let raw_arg = err.get(ContextKind::InvalidArg).map_or_default(ToString::to_string);
            let flag = canonical_flag_name(&raw_arg);
            let value = if is_redacted_value_flag(flag) {
                "<redacted>".to_owned()
            } else {
                err.get(ContextKind::InvalidValue).map_or_default(ToString::to_string)
            };
            let detail = err.source().map_or_else(
                || {
                    if is_redacted_value_flag(flag) {
                        "invalid environment variable name".to_owned()
                    } else {
                        err.to_string()
                    }
                },
                ToString::to_string,
            );
            Err(CliParseError::InvalidFlagValue { flag, value, detail })
        }
        ErrorKind::MissingRequiredArgument => {
            let first = match err.get(ContextKind::InvalidArg) {
                Some(ContextValue::Strings(items)) => items.first().map(String::as_str),
                Some(ContextValue::String(item)) => Some(item.as_str()),
                _ => None,
            }
            .unwrap_or("");
            let flag = canonical_flag_name(first);
            if matches!(flag, "<plan.yaml>" | "<state-dir>") {
                Err(CliParseError::MissingPositionalArgument(flag))
            } else {
                Err(CliParseError::MissingRequiredFlag(flag))
            }
        }
        _ => Err(CliParseError::UnexpectedArgument(err.to_string())),
    }
}

/// Parse OS-native command-line arguments (excluding `argv[0]`) into a validated [`CliCommand`].
///
/// Pre-scans raw argument bytes before UTF-8 decoding or `clap` parsing so
/// forbidden secret flags (`--api-key`, `--bearer-token`, `--token`, `--secret`,
/// with or without `=<value>` and even with non-UTF-8 payloads) always fail
/// closed with [`CliParseError::SecretFlagForbidden`] without panicking or
/// echoing secret values.
///
/// # Errors
///
/// Returns [`CliParseError`] if arguments contain invalid UTF-8, a forbidden
/// secret flag, missing/unknown subcommand, duplicate/conflicting flags,
/// invalid domain values, or provider-incompatible options.
pub fn parse_cli_args_os<I, S>(args: I) -> Result<CliCommand, CliParseError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let raw_args: Vec<OsString> = args.into_iter().map(Into::into).collect();
    parse_cli_args_os_vec(raw_args)
}

fn parse_cli_args_os_vec(raw_args: Vec<OsString>) -> Result<CliCommand, CliParseError> {
    for raw in &raw_args {
        if let Some(flag) = matched_secret_flag_bytes(OsStr::as_encoded_bytes(raw.as_os_str())) {
            return Err(CliParseError::SecretFlagForbidden(flag));
        }
    }

    let mut tokens = Vec::with_capacity(raw_args.len() + 1);
    tokens.push("sym".to_owned());
    for raw in raw_args {
        let utf8 = raw.into_string().map_err(|_| CliParseError::InvalidUtf8Argument)?;
        tokens.push(utf8);
    }

    let parsed = match ClapCli::try_parse_from(&tokens) {
        Ok(cli) => cli,
        Err(err) => return map_clap_error(&err, &tokens),
    };

    match parsed.command {
        #[cfg(feature = "sim")]
        ClapCommand::Demo(args) => Ok(CliCommand::Demo(DemoOptions {
            seed: args.seed.unwrap_or(SimSeed::new(DEFAULT_SEED)),
            mode: if args.chaos { DemoMode::Chaos } else { DemoMode::Clean },
            format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        #[cfg(feature = "sim")]
        ClapCommand::Dst(args) => Ok(CliCommand::Dst(DstOptions {
            start_seed: args.start_seed.unwrap_or(SimSeed::new(DEFAULT_SEED)),
            seeds: args.seeds.unwrap_or(SeedCount::const_new::<DEFAULT_DST_SEEDS>()),
            format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        ClapCommand::Schema => Ok(CliCommand::Schema),
        ClapCommand::Run(args) => build_run_options(args).map(CliCommand::Run),
        ClapCommand::RunPlan(args) => build_run_plan_options(args).map(CliCommand::RunPlan),
        ClapCommand::Status(args) => Ok(CliCommand::Status(StatusOptions {
            state_dir: args.state_dir,
            format: if args.json { OutputFormat::Json } else { OutputFormat::Text },
        })),
        ClapCommand::Reconcile(args) => build_reconcile_options(args).map(CliCommand::Reconcile),
        ClapCommand::Watch(args) => build_watch_options(args).map(CliCommand::Watch),
        ClapCommand::Review(args) => Ok(CliCommand::Review(build_review_options(args))),
        ClapCommand::BablF(args) => build_babl_f_command(args).map(CliCommand::BablF),
    }
}

fn requested_output_format_os_iter(args: &mut dyn Iterator<Item = OsString>) -> OutputFormat {
    let mut expect_value = false;
    for os in args {
        let bytes = OsStr::as_encoded_bytes(os.as_os_str());
        if bytes == b"--" {
            break;
        }
        if expect_value {
            expect_value = false;
            if !bytes.starts_with(b"-") {
                continue;
            }
        }
        if bytes == b"--json" {
            return OutputFormat::Json;
        }
        if let Some(token) = os.to_str()
            && value_taking_flag_name(token).is_some()
        {
            expect_value = true;
        }
    }
    OutputFormat::Text
}

/// Detect whether an OS-native CLI argument vector requests structured `--json`
/// output, even when full argument parsing later fails closed.
///
/// Stops scanning at `--` and skips non-flag values following value-taking flags
/// while operating safely on non-UTF-8 arguments without echoing values.
#[must_use]
pub fn requested_output_format_os<I, S>(args: I) -> OutputFormat
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    requested_output_format_os_iter(&mut args.into_iter().map(Into::into))
}

/// Parse UTF-8 command-line arguments (excluding `argv[0]`) into a validated [`CliCommand`].
///
/// # Errors
///
/// Returns [`CliParseError`] if the subcommand is missing or unknown, any flag
/// is unknown, duplicated, forbidden as a secret flag, missing its value, fails
/// domain validation, or violates provider-specific constraints.
pub fn parse_cli_args<I, S>(args: I) -> Result<CliCommand, CliParseError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    parse_cli_args_os(args.into_iter().map(|s| OsString::from(s.as_ref())))
}

#[cfg(test)]
#[path = "../../tests/unit/cli.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/cli.rs"]
mod proptests;
