//! Fail-closed command-line argument model and parser for `symbiote`.
//!
//! Uses `verin` closed sets and bounded domains so invalid subcommands,
//! unsupported provider values, out-of-range counts, empty goals, and secret
//! CLI flags fail closed before composition starts.

use core::fmt;

use symbiote_adapter_llm::{EndpointUrl, ModelName};
use symbiote_sim::SimSeed;

/// Default initial seed for the `demo` and `dst` subcommands (`1`).
pub const DEFAULT_SEED: u64 = 1;

/// Default seed count for the `dst` chaos sweep (`25`).
pub const DEFAULT_DST_SEEDS: u64 = 25;

/// Default maximum `Coordinator::tick` budget for `run` (`128`).
pub const DEFAULT_MAX_TICKS: usize = 128;

/// Maximum permitted `Coordinator::tick` budget for a live `Session` (`10_000`).
pub const MAX_SESSION_TICKS: usize = 10_000;

/// Closed set of supported `symbiote` CLI subcommands.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AppCommand {
    /// Execute the hierarchical `WorkflowNet` dynamic `Splice` simulation demo.
    #[verin(wire = "demo")]
    Demo,
    /// Execute a multi-seed chaos Deterministic Simulation Testing sweep.
    #[verin(wire = "dst")]
    Dst,
    /// Emit the structured provider response JSON Schema.
    #[verin(wire = "schema")]
    Schema,
    /// Execute a live provider `Session` wired through `Coordinator`.
    #[verin(wire = "run")]
    Run,
}

/// Closed set of supported provider backends for the `run` subcommand.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProviderChoice {
    /// Local Antigravity CLI (`agy`) via `CliWorkerPort`.
    #[verin(wire = "agy")]
    Agy,
    /// Local Codex CLI (`codex`) via `CliWorkerPort`.
    #[verin(wire = "codex")]
    Codex,
    /// `OpenResponses` HTTP endpoint via `OpenResponsesWorkerPort`.
    #[verin(wire = "openresponses")]
    OpenResponses,
}

/// Bounded count of consecutive seeds executed by `dst` (`1..=100_000`).
#[verin::domain(1..=100_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SeedCount(u64);

/// Bounded maximum `Coordinator::tick` limit for a live `Session` (`1..=10_000`).
#[verin::domain(1..=10_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MaxTicks(usize);

/// Validated non-empty goal text supplied to `run --goal` (`1..=4096` UTF-8 bytes after trim).
#[verin::domain(normalize(trim_ascii), bytes(1..=4096))]
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GoalText(String);

/// Closed set selecting human-readable text or structured JSON CLI output.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OutputFormat {
    /// Human-readable plain text summary output.
    #[verin(wire = "text")]
    Text,
    /// Pretty-printed structured JSON output.
    #[verin(wire = "json")]
    Json,
}

/// Closed set selecting clean or chaos fault injection for `demo`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DemoMode {
    /// Execute with zero injected faults (`FaultProfile::clean()`).
    #[verin(wire = "clean")]
    Clean,
    /// Execute with deterministic chaos fault injection (`FaultProfile::chaos()`).
    #[verin(wire = "chaos")]
    Chaos,
}

/// Validated options for the `demo` subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DemoOptions {
    /// Explicit seed passed to `symbiote_sim::run_hierarchical_splice_demo`.
    pub seed: SimSeed,
    /// Fault profile mode (`Clean` or `Chaos`).
    pub mode: DemoMode,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

impl Default for DemoOptions {
    #[inline]
    fn default() -> Self {
        Self { seed: SimSeed::new(DEFAULT_SEED), mode: DemoMode::Clean, format: OutputFormat::Text }
    }
}

/// Validated options for the `dst` subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DstOptions {
    /// Starting seed for `symbiote_sim::run_seed_sweep`.
    pub start_seed: SimSeed,
    /// Number of consecutive seeds executed under `FaultProfile::chaos()`.
    pub seeds: SeedCount,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

impl Default for DstOptions {
    #[inline]
    fn default() -> Self {
        Self {
            start_seed: SimSeed::new(DEFAULT_SEED),
            seeds: SeedCount::const_new::<DEFAULT_DST_SEEDS>(),
            format: OutputFormat::Text,
        }
    }
}

/// Validated options for the `run` subcommand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunOptions {
    /// Selected `WorkerPort` provider backend.
    pub provider: ProviderChoice,
    /// Initial goal placed in the root `Context`.
    pub goal: GoalText,
    /// Optional validated model identifier forwarded to the provider adapter.
    pub model: Option<ModelName>,
    /// Optional validated `OpenResponses` endpoint base URL (`openresponses` provider only).
    pub base_url: Option<EndpointUrl>,
    /// Maximum `Coordinator::tick` budget before halting with a budget error.
    pub max_ticks: MaxTicks,
    /// Output formatting mode (`Text` or `Json`).
    pub format: OutputFormat,
}

/// Fully parsed, validated CLI invocation ready for dispatch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    /// Execute the hierarchical `WorkflowNet` dynamic `Splice` demo.
    Demo(DemoOptions),
    /// Execute a multi-seed chaos Deterministic Simulation Testing sweep.
    Dst(DstOptions),
    /// Emit the structured provider response JSON Schema.
    Schema,
    /// Execute a live provider `Session`.
    Run(RunOptions),
}

/// Typed fail-closed error returned when CLI arguments violate grammar or bounds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliParseError {
    /// No subcommand argument was supplied.
    MissingSubcommand,
    /// Leading subcommand argument is outside [`AppCommand`].
    UnknownSubcommand(String),
    /// A subcommand received an unexpected argument or extra token.
    UnexpectedArgument(String),
    /// A subcommand received an unrecognized flag.
    UnknownFlag(String),
    /// Caller attempted to pass a secret credential through a CLI flag.
    SecretFlagForbidden(String),
    /// A value-taking flag lacked its following value argument.
    MissingFlagValue(&'static str),
    /// A flag value failed parsing or domain validation.
    InvalidFlagValue {
        /// Flag name whose value failed validation.
        flag: &'static str,
        /// Rejected raw value string.
        value: String,
        /// Human-readable validation reason.
        detail: String,
    },
    /// A required flag was omitted from the invocation.
    MissingRequiredFlag(&'static str),
    /// A flag is invalid for the selected [`ProviderChoice`].
    UnsupportedFlagForProvider {
        /// Unsupported flag name.
        flag: &'static str,
        /// Selected provider backend.
        provider: ProviderChoice,
    },
}

impl fmt::Display for CliParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSubcommand => {
                write!(f, "missing subcommand\n\n{}", usage_text())
            }
            Self::UnknownSubcommand(raw) => {
                write!(f, "unknown subcommand `{raw}`\n\n{}", usage_text())
            }
            Self::UnexpectedArgument(arg) => {
                write!(f, "unexpected argument `{arg}`")
            }
            Self::UnknownFlag(flag) => write!(f, "unknown flag `{flag}`"),
            Self::SecretFlagForbidden(flag) => write!(
                f,
                "secret flag `{flag}` is forbidden; pass credentials via OPENRESPONSES_API_KEY or OPENAI_API_KEY"
            ),
            Self::MissingFlagValue(flag) => write!(f, "missing value for `{flag}`"),
            Self::InvalidFlagValue { flag, value, detail } => {
                write!(f, "invalid value `{value}` for `{flag}`: {detail}")
            }
            Self::MissingRequiredFlag(flag) => write!(f, "missing required flag `{flag}`"),
            Self::UnsupportedFlagForProvider { flag, provider } => {
                write!(f, "flag `{flag}` is not supported for provider `{}`", provider.as_str())
            }
        }
    }
}

impl core::error::Error for CliParseError {}

/// Return concise CLI usage text listing all [`AppCommand`] subcommands and flags.
#[inline]
#[must_use]
pub const fn usage_text() -> &'static str {
    concat!(
        "Usage: symbiote <command> [options]\n",
        "Commands:\n",
        "  demo   [--seed <u64>] [--chaos] [--json]\n",
        "  dst    [--start-seed <u64>] [--seeds <1..=100000>] [--json]\n",
        "  schema\n",
        "  run    --provider <agy|codex|openresponses> --goal <TEXT> [--model <NAME>] [--base-url <URL>] [--max-ticks <1..=10000>] [--json]",
    )
}

/// Parse command-line arguments (excluding `argv[0]`) into a validated [`CliCommand`].
///
/// # Errors
///
/// Returns [`CliParseError`] if the subcommand is missing or unknown, any flag
/// is unknown, forbidden as a secret flag, missing its value, fails domain
/// validation, or violates provider-specific constraints.
pub fn parse_cli_args<I, S>(args: I) -> Result<CliCommand, CliParseError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let tokens: Vec<String> = args.into_iter().map(|s| s.as_ref().to_owned()).collect();
    let Some((first, rest)) = tokens.split_first() else {
        return Err(CliParseError::MissingSubcommand);
    };

    let cmd =
        AppCommand::parse(first).map_err(|_| CliParseError::UnknownSubcommand(first.clone()))?;

    match cmd {
        AppCommand::Demo => parse_demo_args(rest).map(CliCommand::Demo),
        AppCommand::Dst => parse_dst_args(rest).map(CliCommand::Dst),
        AppCommand::Schema => parse_schema_args(rest),
        AppCommand::Run => parse_run_args(rest).map(CliCommand::Run),
    }
}

fn is_secret_flag(arg: &str) -> bool {
    const SECRET_FLAGS: [&str; 4] = ["--api-key", "--bearer-token", "--token", "--secret"];
    SECRET_FLAGS.iter().any(|&prefix| {
        arg == prefix || arg.strip_prefix(prefix).is_some_and(|tail| tail.starts_with('='))
    })
}

fn reject_unrecognized(arg: &str) -> CliParseError {
    if is_secret_flag(arg) {
        CliParseError::SecretFlagForbidden(arg.to_owned())
    } else if arg.starts_with('-') {
        CliParseError::UnknownFlag(arg.to_owned())
    } else {
        CliParseError::UnexpectedArgument(arg.to_owned())
    }
}

fn next_flag_value<'a>(
    flag: &'static str,
    iter: &mut core::slice::Iter<'a, String>,
) -> Result<&'a str, CliParseError> {
    iter.next().map(String::as_str).ok_or(CliParseError::MissingFlagValue(flag))
}

fn parse_u64_flag(flag: &'static str, raw: &str) -> Result<u64, CliParseError> {
    raw.parse::<u64>().map_err(|err| CliParseError::InvalidFlagValue {
        flag,
        value: raw.to_owned(),
        detail: err.to_string(),
    })
}

fn parse_demo_args(args: &[String]) -> Result<DemoOptions, CliParseError> {
    let mut opts = DemoOptions::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--seed" => {
                let raw = next_flag_value("--seed", &mut iter)?;
                opts.seed = SimSeed::new(parse_u64_flag("--seed", raw)?);
            }
            "--chaos" => opts.mode = DemoMode::Chaos,
            "--json" => opts.format = OutputFormat::Json,
            other => return Err(reject_unrecognized(other)),
        }
    }
    Ok(opts)
}

fn parse_dst_args(args: &[String]) -> Result<DstOptions, CliParseError> {
    let mut opts = DstOptions::default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--start-seed" => {
                let raw = next_flag_value("--start-seed", &mut iter)?;
                opts.start_seed = SimSeed::new(parse_u64_flag("--start-seed", raw)?);
            }
            "--seeds" => {
                let raw = next_flag_value("--seeds", &mut iter)?;
                let parsed = parse_u64_flag("--seeds", raw)?;
                opts.seeds =
                    SeedCount::try_new(parsed).map_err(|err| CliParseError::InvalidFlagValue {
                        flag: "--seeds",
                        value: raw.to_owned(),
                        detail: err.to_string(),
                    })?;
            }
            "--json" => opts.format = OutputFormat::Json,
            other => return Err(reject_unrecognized(other)),
        }
    }
    Ok(opts)
}

fn parse_schema_args(args: &[String]) -> Result<CliCommand, CliParseError> {
    if let Some(extra) = args.first() {
        return Err(reject_unrecognized(extra));
    }
    Ok(CliCommand::Schema)
}

fn parse_run_args(args: &[String]) -> Result<RunOptions, CliParseError> {
    let mut provider: Option<ProviderChoice> = None;
    let mut goal: Option<GoalText> = None;
    let mut model: Option<ModelName> = None;
    let mut base_url: Option<EndpointUrl> = None;
    let mut max_ticks = MaxTicks::const_new::<DEFAULT_MAX_TICKS>();
    let mut format = OutputFormat::Text;

    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--provider" => {
                let raw = next_flag_value("--provider", &mut iter)?;
                let parsed =
                    ProviderChoice::parse(raw).map_err(|_| CliParseError::InvalidFlagValue {
                        flag: "--provider",
                        value: raw.to_owned(),
                        detail: "expected one of: agy, codex, openresponses".to_owned(),
                    })?;
                provider = Some(parsed);
            }
            "--goal" => {
                let raw = next_flag_value("--goal", &mut iter)?;
                let parsed = GoalText::try_new(raw.to_owned()).map_err(|err| {
                    CliParseError::InvalidFlagValue {
                        flag: "--goal",
                        value: raw.to_owned(),
                        detail: err.to_string(),
                    }
                })?;
                goal = Some(parsed);
            }
            "--model" => {
                let raw = next_flag_value("--model", &mut iter)?;
                let parsed = ModelName::try_new(raw.to_owned()).map_err(|err| {
                    CliParseError::InvalidFlagValue {
                        flag: "--model",
                        value: raw.to_owned(),
                        detail: err.to_string(),
                    }
                })?;
                model = Some(parsed);
            }
            "--base-url" => {
                let raw = next_flag_value("--base-url", &mut iter)?;
                let parsed = EndpointUrl::try_new(raw.to_owned()).map_err(|err| {
                    CliParseError::InvalidFlagValue {
                        flag: "--base-url",
                        value: raw.to_owned(),
                        detail: err.to_string(),
                    }
                })?;
                base_url = Some(parsed);
            }
            "--max-ticks" => {
                let raw = next_flag_value("--max-ticks", &mut iter)?;
                let parsed =
                    raw.parse::<usize>().map_err(|err| CliParseError::InvalidFlagValue {
                        flag: "--max-ticks",
                        value: raw.to_owned(),
                        detail: err.to_string(),
                    })?;
                max_ticks =
                    MaxTicks::try_new(parsed).map_err(|err| CliParseError::InvalidFlagValue {
                        flag: "--max-ticks",
                        value: raw.to_owned(),
                        detail: err.to_string(),
                    })?;
            }
            "--json" => format = OutputFormat::Json,
            other => return Err(reject_unrecognized(other)),
        }
    }

    let provider = provider.ok_or(CliParseError::MissingRequiredFlag("--provider"))?;
    let goal = goal.ok_or(CliParseError::MissingRequiredFlag("--goal"))?;

    if base_url.is_some() && provider != ProviderChoice::OpenResponses {
        return Err(CliParseError::UnsupportedFlagForProvider { flag: "--base-url", provider });
    }

    Ok(RunOptions { provider, goal, model, base_url, max_ticks, format })
}

#[cfg(test)]
mod tests {
    use core::str::FromStr;

    use symbiote_adapter_llm::{EndpointUrl, ModelName};
    use symbiote_sim::SimSeed;
    use verin::ClosedSet;

    use super::{
        AppCommand, CliCommand, CliParseError, DEFAULT_DST_SEEDS, DEFAULT_MAX_TICKS, DEFAULT_SEED,
        DemoMode, DemoOptions, DstOptions, GoalText, MaxTicks, OutputFormat, ProviderChoice,
        RunOptions, SeedCount, parse_cli_args, usage_text,
    };

    mod output_format_and_demo_mode {
        use super::*;

        #[test]
        fn round_trips_closed_set_wire_values() {
            assert_eq!(OutputFormat::members(), &[OutputFormat::Text, OutputFormat::Json]);
            for (idx, &fmt) in OutputFormat::members().iter().enumerate() {
                assert_eq!(fmt.index(), idx);
                assert_eq!(OutputFormat::parse(fmt.as_str()), Ok(fmt));
                assert_eq!(OutputFormat::from_str(fmt.as_str()), Ok(fmt));
                assert_eq!(fmt.to_string(), fmt.as_str());
            }
            assert!(OutputFormat::parse("xml").is_err());

            assert_eq!(DemoMode::members(), &[DemoMode::Clean, DemoMode::Chaos]);
            for (idx, &mode) in DemoMode::members().iter().enumerate() {
                assert_eq!(mode.index(), idx);
                assert_eq!(DemoMode::parse(mode.as_str()), Ok(mode));
                assert_eq!(DemoMode::from_str(mode.as_str()), Ok(mode));
                assert_eq!(mode.to_string(), mode.as_str());
            }
            assert!(DemoMode::parse("invalid").is_err());
        }
    }

    mod app_command {
        use super::*;

        #[test]
        fn round_trips_closed_set_wire_values() {
            assert_eq!(
                AppCommand::members(),
                &[AppCommand::Demo, AppCommand::Dst, AppCommand::Schema, AppCommand::Run]
            );
            for (idx, &cmd) in AppCommand::members().iter().enumerate() {
                assert_eq!(cmd.index(), idx);
                assert_eq!(*cmd.refined_index().as_inner(), idx);
                assert_eq!(AppCommand::verus_from_index(idx), Some(cmd));
                assert_eq!(AppCommand::verus_parse_bytes(cmd.as_str().as_bytes()), Some(cmd));
                assert_eq!(AppCommand::parse(cmd.as_str()), Ok(cmd));
                assert_eq!(AppCommand::from_str(cmd.as_str()), Ok(cmd));
                assert_eq!(cmd.to_string(), cmd.as_str());
            }
            assert_eq!(AppCommand::verus_from_index(4), None);
            assert_eq!(AppCommand::verus_parse_bytes(b"unknown"), None);
            assert!(AppCommand::parse("unknown").is_err());
            assert!(AppCommand::from_str("unknown").is_err());
        }
    }

    mod provider_choice {
        use super::*;

        #[test]
        fn round_trips_closed_set_wire_values() {
            assert_eq!(
                ProviderChoice::members(),
                &[ProviderChoice::Agy, ProviderChoice::Codex, ProviderChoice::OpenResponses]
            );
            for (idx, &choice) in ProviderChoice::members().iter().enumerate() {
                assert_eq!(choice.index(), idx);
                assert_eq!(*choice.refined_index().as_inner(), idx);
                assert_eq!(ProviderChoice::verus_from_index(idx), Some(choice));
                assert_eq!(
                    ProviderChoice::verus_parse_bytes(choice.as_str().as_bytes()),
                    Some(choice)
                );
                assert_eq!(ProviderChoice::parse(choice.as_str()), Ok(choice));
                assert_eq!(ProviderChoice::from_str(choice.as_str()), Ok(choice));
                assert_eq!(choice.to_string(), choice.as_str());
            }
            assert_eq!(ProviderChoice::verus_from_index(3), None);
            assert_eq!(ProviderChoice::verus_parse_bytes(b"other"), None);
            assert!(ProviderChoice::parse("other").is_err());
            assert!(ProviderChoice::from_str("other").is_err());
        }
    }

    mod seed_count {
        use super::*;

        #[test]
        fn enforces_bounds_1_to_100_000() {
            assert_eq!(SeedCount::const_new::<DEFAULT_DST_SEEDS>().into_inner(), 25);
            assert_eq!(SeedCount::from_str("1").map(SeedCount::into_inner), Ok(1));
            assert_eq!(SeedCount::try_from(100_000u64).map(SeedCount::into_inner), Ok(100_000));
            assert_eq!(SeedCount::const_new::<1>().to_string(), "1");
            assert!(SeedCount::try_new(0).is_err());
            assert!(SeedCount::try_new(100_001).is_err());
            assert!(SeedCount::from_str("bad").is_err());
        }
    }

    mod max_ticks {
        use super::*;

        #[test]
        fn enforces_bounds_1_to_10_000() {
            assert_eq!(MaxTicks::const_new::<DEFAULT_MAX_TICKS>().into_inner(), 128);
            assert_eq!(MaxTicks::from_str("1").map(MaxTicks::into_inner), Ok(1));
            assert_eq!(MaxTicks::try_from(10_000usize).map(MaxTicks::into_inner), Ok(10_000));
            assert_eq!(MaxTicks::const_new::<1>().to_string(), "1");
            assert!(MaxTicks::try_new(0).is_err());
            assert!(MaxTicks::try_new(10_001).is_err());
            assert!(MaxTicks::from_str("bad").is_err());
        }
    }

    mod goal_text {
        use super::*;

        #[test]
        fn trims_and_enforces_non_empty_bound() {
            let trimmed = GoalText::try_new("  ship feature  ".to_owned());
            assert_eq!(trimmed.as_ref().map(GoalText::as_str), Ok("ship feature"));
            assert_eq!(trimmed.as_ref().map(ToString::to_string).as_deref(), Ok("ship feature"));
            assert_eq!(GoalText::from_str("plan").as_ref().map(GoalText::as_str), Ok("plan"));
            assert_eq!(GoalText::try_from("verify").as_ref().map(GoalText::as_str), Ok("verify"));
            assert!(GoalText::try_new(String::new()).is_err());
            assert!(GoalText::try_new("   ".to_owned()).is_err());
            assert!(GoalText::try_new("a".repeat(4097)).is_err());
        }
    }

    mod cli_parse_error {
        use super::*;

        #[test]
        fn displays_all_variants() {
            let cases = [
                CliParseError::MissingSubcommand,
                CliParseError::UnknownSubcommand("bogus".to_owned()),
                CliParseError::UnexpectedArgument("extra".to_owned()),
                CliParseError::UnknownFlag("--bogus".to_owned()),
                CliParseError::SecretFlagForbidden("--api-key".to_owned()),
                CliParseError::MissingFlagValue("--seed"),
                CliParseError::InvalidFlagValue {
                    flag: "--seed",
                    value: "abc".to_owned(),
                    detail: "invalid digit".to_owned(),
                },
                CliParseError::MissingRequiredFlag("--goal"),
                CliParseError::UnsupportedFlagForProvider {
                    flag: "--base-url",
                    provider: ProviderChoice::Agy,
                },
            ];
            for err in cases {
                assert_ne!(err.to_string(), "");
                let dyn_err: &dyn core::error::Error = &err;
                assert_eq!(dyn_err.to_string(), err.to_string());
            }
        }
    }

    mod usage_text {
        use super::*;

        #[test]
        fn mentions_all_subcommands() {
            let text = usage_text();
            assert!(text.contains("demo"));
            assert!(text.contains("dst"));
            assert!(text.contains("schema"));
            assert!(text.contains("run"));
        }
    }

    mod parse_cli_args {
        use super::*;

        #[test]
        fn parses_demo_dst_schema_and_run_with_defaults_and_overrides() {
            assert_eq!(
                parse_cli_args(["demo"]),
                Ok(CliCommand::Demo(DemoOptions {
                    seed: SimSeed::new(DEFAULT_SEED),
                    mode: DemoMode::Clean,
                    format: OutputFormat::Text,
                }))
            );
            assert_eq!(
                parse_cli_args(["demo", "--seed", "42", "--chaos", "--json"]),
                Ok(CliCommand::Demo(DemoOptions {
                    seed: SimSeed::new(42),
                    mode: DemoMode::Chaos,
                    format: OutputFormat::Json,
                }))
            );

            assert_eq!(
                parse_cli_args(["dst"]),
                Ok(CliCommand::Dst(DstOptions {
                    start_seed: SimSeed::new(DEFAULT_SEED),
                    seeds: SeedCount::const_new::<DEFAULT_DST_SEEDS>(),
                    format: OutputFormat::Text,
                }))
            );
            assert_eq!(
                parse_cli_args(["dst", "--start-seed", "10", "--seeds", "5", "--json"]),
                Ok(CliCommand::Dst(DstOptions {
                    start_seed: SimSeed::new(10),
                    seeds: SeedCount::const_new::<5>(),
                    format: OutputFormat::Json,
                }))
            );

            assert_eq!(parse_cli_args(["schema"]), Ok(CliCommand::Schema));

            let setup = GoalText::from_str("build feature")
                .ok()
                .zip(ModelName::from_str("gpt-5.4").ok())
                .zip(EndpointUrl::from_str("https://api.example.com/v1").ok());
            assert_eq!(
                setup.map(|((g, m), url)| {
                    assert_eq!(
                        parse_cli_args([
                            "run",
                            "--provider",
                            "openresponses",
                            "--goal",
                            "  build feature  ",
                            "--model",
                            "gpt-5.4",
                            "--base-url",
                            "https://api.example.com/v1",
                            "--max-ticks",
                            "64",
                            "--json",
                        ]),
                        Ok(CliCommand::Run(RunOptions {
                            provider: ProviderChoice::OpenResponses,
                            goal: g,
                            model: Some(m),
                            base_url: Some(url),
                            max_ticks: MaxTicks::const_new::<64>(),
                            format: OutputFormat::Json,
                        }))
                    );
                }),
                Some(())
            );
        }

        #[test]
        fn rejects_invalid_demo_dst_and_schema_args() {
            assert_eq!(parse_cli_args(Vec::<String>::new()), Err(CliParseError::MissingSubcommand));
            assert_eq!(
                parse_cli_args(["unknown"]),
                Err(CliParseError::UnknownSubcommand("unknown".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["demo", "--bogus"]),
                Err(CliParseError::UnknownFlag("--bogus".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["demo", "positional"]),
                Err(CliParseError::UnexpectedArgument("positional".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["demo", "--seed"]),
                Err(CliParseError::MissingFlagValue("--seed"))
            );
            assert!(matches!(
                parse_cli_args(["demo", "--seed", "not-a-num"]),
                Err(CliParseError::InvalidFlagValue { flag: "--seed", .. })
            ));
            assert_eq!(
                parse_cli_args(["dst", "--start-seed"]),
                Err(CliParseError::MissingFlagValue("--start-seed"))
            );
            assert!(matches!(
                parse_cli_args(["dst", "--start-seed", "bad"]),
                Err(CliParseError::InvalidFlagValue { flag: "--start-seed", .. })
            ));
            assert_eq!(
                parse_cli_args(["dst", "--seeds"]),
                Err(CliParseError::MissingFlagValue("--seeds"))
            );
            assert!(matches!(
                parse_cli_args(["dst", "--seeds", "bad"]),
                Err(CliParseError::InvalidFlagValue { flag: "--seeds", .. })
            ));
            assert!(matches!(
                parse_cli_args(["dst", "--seeds", "0"]),
                Err(CliParseError::InvalidFlagValue { flag: "--seeds", .. })
            ));
            assert_eq!(
                parse_cli_args(["dst", "--bad"]),
                Err(CliParseError::UnknownFlag("--bad".to_owned()))
            );
            assert_eq!(
                parse_cli_args(["schema", "--json"]),
                Err(CliParseError::UnknownFlag("--json".to_owned()))
            );
        }

        #[test]
        fn rejects_invalid_run_args_and_secret_flags() {
            assert_eq!(
                parse_cli_args(["run", "--goal", "x"]),
                Err(CliParseError::MissingRequiredFlag("--provider"))
            );
            assert_eq!(
                parse_cli_args(["run", "--provider", "agy"]),
                Err(CliParseError::MissingRequiredFlag("--goal"))
            );
            for flag in ["--provider", "--goal", "--model", "--base-url", "--max-ticks"] {
                assert_eq!(
                    parse_cli_args(["run", flag]),
                    Err(CliParseError::MissingFlagValue(flag))
                );
            }
            assert!(matches!(
                parse_cli_args(["run", "--provider", "invalid", "--goal", "x"]),
                Err(CliParseError::InvalidFlagValue { flag: "--provider", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run", "--provider", "agy", "--goal", "   "]),
                Err(CliParseError::InvalidFlagValue { flag: "--goal", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run", "--provider", "agy", "--goal", "x", "--model", "   "]),
                Err(CliParseError::InvalidFlagValue { flag: "--model", .. })
            ));
            assert!(matches!(
                parse_cli_args([
                    "run",
                    "--provider",
                    "openresponses",
                    "--goal",
                    "x",
                    "--base-url",
                    "  ",
                ]),
                Err(CliParseError::InvalidFlagValue { flag: "--base-url", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run", "--provider", "agy", "--goal", "x", "--max-ticks", "abc"]),
                Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", .. })
            ));
            assert!(matches!(
                parse_cli_args(["run", "--provider", "agy", "--goal", "x", "--max-ticks", "0"]),
                Err(CliParseError::InvalidFlagValue { flag: "--max-ticks", .. })
            ));
            assert_eq!(
                parse_cli_args([
                    "run",
                    "--provider",
                    "codex",
                    "--goal",
                    "x",
                    "--base-url",
                    "https://api.example.com/v1",
                ]),
                Err(CliParseError::UnsupportedFlagForProvider {
                    flag: "--base-url",
                    provider: ProviderChoice::Codex,
                })
            );
            for secret_flag in
                ["--api-key", "--api-key=sk-123", "--bearer-token", "--token=xyz", "--secret"]
            {
                assert_eq!(
                    parse_cli_args([
                        "run",
                        "--provider",
                        "openresponses",
                        "--goal",
                        "x",
                        secret_flag
                    ]),
                    Err(CliParseError::SecretFlagForbidden(secret_flag.to_owned()))
                );
            }
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;
    use symbiote_sim::SimSeed;

    use super::{
        CliCommand, CliParseError, DemoMode, OutputFormat, ProviderChoice, parse_cli_args,
    };

    mod parse_cli_args {
        use super::*;

        proptest! {
            #[test]
            fn parses_any_valid_demo_and_dst_flag_combinations(
                seed in any::<u64>(),
                chaos in any::<bool>(),
                json in any::<bool>(),
                count in 1u64..=100_000,
            ) {
                let expected_mode = if chaos { DemoMode::Chaos } else { DemoMode::Clean };
                let expected_format = if json { OutputFormat::Json } else { OutputFormat::Text };
                let seed_str = seed.to_string();
                let mut demo_args = vec!["demo".to_owned(), "--seed".to_owned(), seed_str.clone()];
                if chaos {
                    demo_args.push("--chaos".to_owned());
                }
                if json {
                    demo_args.push("--json".to_owned());
                }
                let parsed_demo = parse_cli_args(&demo_args);
                prop_assert!(matches!(
                    parsed_demo,
                    Ok(CliCommand::Demo(opts))
                        if opts.seed == SimSeed::new(seed)
                            && opts.mode == expected_mode
                            && opts.format == expected_format
                ));

                let mut dst_args = vec![
                    "dst".to_owned(),
                    "--start-seed".to_owned(),
                    seed_str,
                    "--seeds".to_owned(),
                    count.to_string(),
                ];
                if json {
                    dst_args.push("--json".to_owned());
                }
                let parsed_dst = parse_cli_args(&dst_args);
                prop_assert!(matches!(
                    parsed_dst,
                    Ok(CliCommand::Dst(opts))
                        if opts.start_seed == SimSeed::new(seed)
                            && opts.seeds.into_inner() == count
                            && opts.format == expected_format
                ));
            }

            #[test]
            fn rejects_any_secret_flag_value_combination(
                prefix in prop_oneof!["--api-key", "--bearer-token", "--token", "--secret"],
                val in "[a-zA-Z0-9_-]{1,24}",
                inline_eq in any::<bool>(),
            ) {
                let flag = if inline_eq { format!("{prefix}={val}") } else { prefix.clone() };
                let res = parse_cli_args([
                    "run",
                    "--provider",
                    "openresponses",
                    "--goal",
                    "ship",
                    flag.as_str(),
                ]);
                prop_assert_eq!(res, Err(CliParseError::SecretFlagForbidden(flag)));
            }

            #[test]
            fn parses_valid_run_invocations_across_all_providers(
                provider_idx in 0usize..3,
                goal in "[a-zA-Z0-9 _.-]{1,64}",
                max_ticks in 1usize..=10_000,
                json in any::<bool>(),
            ) {
                prop_assume!(!goal.trim().is_empty());
                let provider = ProviderChoice::members()[provider_idx];
                let expected_format = if json { OutputFormat::Json } else { OutputFormat::Text };
                let mut args = vec![
                    "run".to_owned(),
                    "--provider".to_owned(),
                    provider.as_str().to_owned(),
                    "--goal".to_owned(),
                    goal.clone(),
                    "--max-ticks".to_owned(),
                    max_ticks.to_string(),
                ];
                if json {
                    args.push("--json".to_owned());
                }
                let parsed = parse_cli_args(&args);
                prop_assert!(matches!(
                    parsed,
                    Ok(CliCommand::Run(opts))
                        if opts.provider == provider
                            && opts.goal.as_str() == goal.trim()
                            && opts.max_ticks.into_inner() == max_ticks
                            && opts.format == expected_format
                ));
            }
        }
    }
}
