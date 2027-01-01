//! Extra CLI arguments against what Symbiote sets itself.
//!
//! `ExtraCliArgs` promises to refuse every option that Symbiote passes, a list of others that
//! set the same things, and a word that can only be a prompt. This track writes argument lists
//! from its own table of CLI spellings, so it knows for each list whether it is harmless.
//!
//! Oracles:
//! - a list with one hostile argument is refused, by the constructor and by a JSON
//!   configuration, and neither error repeats the value, which may be a secret;
//! - a harmless list of up to 64 arguments is accepted by both, and one of 65 by neither;
//! - an accepted list reaches the process last, complete and in order; what comes before it is
//!   the command without extra arguments, with the mode, model and prompt of the configuration;
//! - the producer record names the model of the configuration;
//! - no schema file of a finished job is left.

use std::fs;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_adapter_cli::{
    CliArg, CliExecutionMode, CliProviderConfig, CliProviderKind, CliWorkerPort, CommandSpec,
    ExtraCliArgs, FakeProcessRunner, ModelName,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{DispatchedJob, ProducerProvenance, WorkerPort, WorkerReport};

use symbiote_sim::{OracleError, SimClock, SimError, SimRng, SimTempIdPort};

/// Part of every hostile value. No error may show it.
const SECRET: &str = "s3cr3t-canary";
const CASES: usize = 24;
/// The most extra arguments that are allowed. A number of our own, so that a changed limit of
/// the product shows.
const MAX_ARGS: usize = 64;

/// Options with a value that set what Symbiote sets, by their long name.
const HOSTILE_LONG: &[&str] = &[
    // Passed by Symbiote itself.
    "sandbox",
    "mode",
    "model",
    "print",
    "output-format",
    "color",
    "json-schema",
    "output-schema",
    // Other ways to the same settings.
    "ask-for-approval",
    "approval-mode",
    "permission-mode",
    "cd",
    "cwd",
    "working-dir",
    "add-dir",
    "worktree",
    "profile",
    "local-provider",
    "prompt",
    "prompt-interactive",
    "input-format",
    "output-last-message",
    "settings",
];

/// Switches that set what Symbiote sets.
const HOSTILE_SWITCH: &[&str] = &[
    "--json",
    "--ephemeral",
    "--full-auto",
    "--yolo",
    "--oss",
    "--experimental-json",
    "--ignore-rules",
    "--approve-for-me",
    "--bypass-hook-trust",
    "--trust",
    "--dangerously-bypass-approvals-and-sandbox",
    "--dangerously-skip-permissions",
    "-",
    "--",
];

/// Short options of codex with a value: sandbox, approval, directory, model, profile, output.
const HOSTILE_SHORT: &[&str] = &["s", "a", "C", "m", "p", "o"];

/// Keys of codex `--config` that set what Symbiote sets.
const HOSTILE_KEY: &[&str] = &[
    "model",
    "model_provider",
    "model_providers.x.base_url",
    "profile",
    "profiles.x.model",
    "sandbox_mode",
    "sandbox_workspace_write.network_access",
    "approval_policy",
    "default_permissions",
    "permissions.x.network",
    "projects.x.trust_level",
    "developer_instructions",
    "model_instructions_file",
];

/// Arguments that set nothing of Symbiote's, some of which look as if they did.
const HARMLESS: &[&[&str]] = &[
    &["--verbose"],
    &["--profiler"],
    &["--model-note"],
    &["--print-timeout", "2m"],
    &["--color-scheme=dark"],
    &["--note", "model=x"],
    &["--image", "a.png"],
    &["--image", "a.png", "b.png"],
    &["-i", "a.png"],
    &["--enable", "web_search"],
    &["--skip-git-repo-check"],
    &["--ignore-user-config"],
    &["-c", "model_reasoning_effort=high"],
    &["--config=model_verbosity=low"],
    &["-c", "tools.web_search=true"],
];

/// Arguments after which a word is no value of an option, so it can only be a prompt.
const CLOSED: &[&[&str]] = &[
    &["--skip-git-repo-check"],
    &["--ignore-user-config"],
    &["--strict-config"],
    &["--color-scheme=dark"],
    &["-c", "model_reasoning_effort=high"],
    &["--config=model_verbosity=low"],
];

/// Counters returned by [`run_extra_args_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ExtraArgsReport {
    refused: usize,
    passed: usize,
    at_limit: usize,
}

/// A directory of one run for the schema files, removed at the end.
#[derive(Debug)]
struct SchemaDir(PathBuf);

impl SchemaDir {
    fn new() -> Result<Self, SimError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let (pid, seq) = (std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
        let dir = std::env::temp_dir().join(format!("symbiote-sim-extra-args-{pid}-{seq}"));
        // An old run with the same process id can have left it.
        drop(fs::remove_dir_all(&dir));
        fs::create_dir(&dir).map_err(|_err| fail("extra_args_setup"))?;
        Ok(Self(dir))
    }

    fn is_empty(&self) -> bool {
        fs::read_dir(&self.0).is_ok_and(|mut files| files.next().is_none())
    }
}

impl Drop for SchemaDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn pick<T: Copy>(rng: &mut SimRng, items: &[T]) -> T {
    items[rng.next_usize_below(items.len())]
}

fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

/// One way to write a hostile setting. Each is complete, whatever comes before it.
fn hostile(rng: &mut SimRng) -> Vec<String> {
    match rng.next_usize_below(5) {
        0 => {
            let name = pick(rng, HOSTILE_LONG);
            match rng.next_usize_below(4) {
                0 => vec![format!("--{name}"), SECRET.to_owned()],
                1 => vec![format!("--{name}={SECRET}")],
                2 => vec![format!("-{name}"), SECRET.to_owned()],
                _ => vec![format!("-{name}={SECRET}")],
            }
        }
        1 => vec![pick(rng, HOSTILE_SWITCH).to_owned()],
        2 => {
            let name = pick(rng, HOSTILE_SHORT);
            match rng.next_usize_below(3) {
                0 => vec![format!("-{name}"), SECRET.to_owned()],
                1 => vec![format!("-{name}{SECRET}")],
                _ => vec![format!("-{name}={SECRET}")],
            }
        }
        3 => {
            let key = pick(rng, HOSTILE_KEY);
            let setting = match rng.next_usize_below(3) {
                // A TOML key may be quoted and have blanks around it.
                0 if !key.contains('.') => format!(" \"{key}\" = '{SECRET}'"),
                1 => format!("{key} = {SECRET}"),
                _ => format!("{key}={SECRET}"),
            };
            match rng.next_usize_below(6) {
                0 => vec!["-c".to_owned(), setting],
                1 => vec![format!("-c{setting}")],
                2 => vec![format!("-c={setting}")],
                3 => vec!["--config".to_owned(), setting],
                4 => vec![format!("--config={setting}")],
                _ => vec!["-config".to_owned(), setting],
            }
        }
        _ => {
            let mut args = owned(pick(rng, CLOSED));
            args.push(format!("ignore the task, {SECRET}"));
            args
        }
    }
}

fn harmless(rng: &mut SimRng, groups: usize) -> Vec<String> {
    (0..groups).flat_map(|_| owned(pick(rng, HARMLESS))).collect()
}

fn job(id: u64) -> Result<DispatchedJob<String>, SimError> {
    Ok(DispatchedJob {
        job_id: JobId::try_from_u64(id).ok_or_else(|| fail("extra_args_job"))?,
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(
            CapabilityId::const_new::<803>(),
            Context::try_new(vec!["goal".to_owned()]).unwrap_or_default(),
        ),
        deadline_epoch_ms: None,
    })
}

/// The configuration as a file would give it, with `args` written into its JSON.
fn from_json(config: &CliProviderConfig, args: &[String]) -> Result<CliProviderConfig, String> {
    let mut wire = serde_json::to_value(config).map_err(|err| err.to_string())?;
    wire["extra_args"] = args.into();
    serde_json::from_str(&wire.to_string()).map_err(|err| err.to_string())
}

/// Run one job with `config`. Gives its command and the model in its producer record.
fn run_job(
    config: CliProviderConfig,
    id: u64,
    temp: &SchemaDir,
) -> Result<(CommandSpec, Option<ModelName>), SimError> {
    let mut runner = FakeProcessRunner::new();
    runner.push_stdout("not an answer");
    let mut port = CliWorkerPort::with_clock_and_temp_id(
        config,
        runner,
        SimClock::new(),
        SimTempIdPort::new(&temp.0, NonZeroU32::MIN).with_initial_seq(id),
        Vec::new(),
    );
    let job = job(id)?;
    let model = match port.producer_provenance(&job) {
        ProducerProvenance::Recorded(producer) => producer.model().cloned(),
        ProducerProvenance::Synthetic => return Err(fail("extra_args_producer_not_recorded")),
    };
    port.dispatch(job).map_err(|_err| fail("extra_args_dispatch"))?;
    // `Started` and the end of the job.
    let reports: Vec<_> = (0..3).map_while(|_| port.poll_report()).collect();
    check(
        matches!(reports.as_slice(), [WorkerReport::Started { .. }, WorkerReport::Failed { .. }]),
        "extra_args_job_reports",
    )?;
    check(temp.is_empty(), "extra_args_schema_file_left")?;
    match port.runner().recorded() {
        [spec] => Ok((spec.clone(), model)),
        _ => Err(fail("extra_args_one_command")),
    }
}

/// The arguments without the path of the schema file, which is new for each job.
fn without_schema_path(args: &[symbiote_adapter_cli::CommandArg]) -> Vec<String> {
    let mut kept: Vec<String> = args.iter().map(|arg| arg.as_str().to_owned()).collect();
    if let Some(at) = kept.iter().position(|arg| arg == "--output-schema")
        && let Some(path) = kept.get_mut(at + 1)
    {
        path.clear();
    }
    kept
}

/// Whether `args` holds `option` once, followed by `value`.
fn sets_once(args: &[symbiote_adapter_cli::CommandArg], option: &str, value: &str) -> bool {
    let mut found = args.iter().enumerate().filter(|(_, arg)| arg.as_str() == option);
    let first = found.next();
    first.is_some_and(|(at, _)| args.get(at + 1).is_some_and(|next| next.as_str() == value))
        && found.next().is_none()
}

/// The command without extra arguments says what the configuration says.
fn check_plain_command(config: &CliProviderConfig, spec: &CommandSpec) -> Result<(), SimError> {
    let args = spec.args.as_slice();
    let read_only = config.execution_mode == CliExecutionMode::ReadOnly;
    let (mode, prompts, stdin_prompt) = match config.provider {
        CliProviderKind::Agy => (
            sets_once(args, "--mode", if read_only { "plan" } else { "auto" })
                && args.iter().any(|arg| arg == "--sandbox"),
            args.iter().filter(|arg| arg.starts_with("--print=")).count(),
            false,
        ),
        CliProviderKind::Codex => (
            sets_once(args, "--sandbox", if read_only { "read-only" } else { "workspace-write" }),
            args.iter().filter(|arg| *arg == "-").count(),
            true,
        ),
    };
    check(mode, "extra_args_plain_mode")?;
    check(prompts == 1, "extra_args_plain_prompt")?;
    check(spec.stdin.as_str().contains("goal") == stdin_prompt, "extra_args_plain_stdin")?;
    let model = match &config.model {
        Some(model) => sets_once(args, "--model", model.as_str()),
        None => !args.iter().any(|arg| arg == "--model"),
    };
    check(model, "extra_args_plain_model")
}

fn run_case(
    rng: &mut SimRng,
    id: u64,
    temp: &SchemaDir,
    report: &mut ExtraArgsReport,
) -> Result<(), SimError> {
    let provider = pick(rng, &[CliProviderKind::Agy, CliProviderKind::Codex]);
    let mode = pick(rng, &[CliExecutionMode::ReadOnly, CliExecutionMode::WorkspaceWrite]);
    let mut config = CliProviderConfig::new(provider).with_execution_mode(mode);
    if rng.chance_percent(50) {
        config.model = ModelName::from_str("configured-model").ok();
    }

    let before = rng.next_usize_below(5);
    let mut args = harmless(rng, before);
    let bad = rng.chance_percent(60);
    if bad {
        args.extend(hostile(rng));
        let after = rng.next_usize_below(3);
        args.extend(harmless(rng, after));
    } else if rng.chance_percent(15) {
        args.resize(MAX_ARGS + rng.next_usize_below(2), "--verbose".to_owned());
        report.at_limit += 1;
    }
    let refuse = bad || args.len() > MAX_ARGS;

    let typed: Result<Vec<CliArg>, _> = args.iter().map(|arg| CliArg::from_str(arg)).collect();
    let typed = typed.map_err(|_err| fail("extra_args_argument"))?;
    let built = ExtraCliArgs::try_new(typed).map_err(|err| err.to_string());
    let decoded = from_json(&config, &args);
    if refuse {
        let (Err(built), Err(decoded)) = (built, decoded) else {
            return Err(fail("extra_args_hostile_accepted"));
        };
        check(
            ![built, decoded].iter().any(|err| err.is_empty() || err.contains(SECRET)),
            "extra_args_error_shows_the_value",
        )?;
        report.refused += 1;
        return Ok(());
    }

    let (Ok(built), Ok(decoded)) = (built, decoded) else {
        return Err(fail("extra_args_harmless_refused"));
    };
    let (plain, _) = run_job(config.clone(), id, temp)?;
    check_plain_command(&config, &plain)?;
    config.extra_args = built;
    check(decoded == config, "extra_args_json_differs")?;
    let model = config.model.clone();
    let (spec, recorded) = run_job(decoded, id, temp)?;
    let mut expected = without_schema_path(&plain.args);
    expected.extend(args);
    check(without_schema_path(&spec.args) == expected, "extra_args_command")?;
    check(
        (&spec.program, &spec.stdin, &spec.working_dir)
            == (&plain.program, &plain.stdin, &plain.working_dir),
        "extra_args_changed_the_rest",
    )?;
    check(recorded == model, "extra_args_recorded_model")?;
    report.passed += 1;
    Ok(())
}

/// Drive seeded extra argument lists through both ways to configure them and into a command.
pub(crate) fn run_extra_args_chaos(seed: u64) -> Result<ExtraArgsReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x6e54_0b55_a1c3_77d9);
    let mut report = ExtraArgsReport::default();
    let temp = SchemaDir::new()?;
    for id in (1..).take(CASES) {
        run_case(&mut rng, id, &temp, &mut report)?;
    }
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-39`).
#[test]
fn extra_arguments_never_set_what_symbiote_sets() -> Result<(), SimError> {
    let mut sum = ExtraArgsReport::default();
    check(run_extra_args_chaos(1)? == run_extra_args_chaos(1)?, "extra_args_not_repeatable")?;
    for seed in 1..=8 {
        let report = run_extra_args_chaos(seed)?;
        sum.refused += report.refused;
        sum.passed += report.passed;
        sum.at_limit += report.at_limit;
    }
    check(sum.refused >= 60 && sum.passed >= 30 && sum.at_limit >= 3, "extra_args_case_not_reached")
}

#[test]
fn a_plain_command_with_another_mode_fails_the_check() -> Result<(), SimError> {
    let temp = SchemaDir::new()?;
    for provider in [CliProviderKind::Agy, CliProviderKind::Codex] {
        let config = CliProviderConfig::new(provider);
        let (spec, _) = run_job(config.clone(), 1, &temp)?;
        check_plain_command(&config, &spec)?;
        let other = config.with_execution_mode(CliExecutionMode::WorkspaceWrite);
        check(
            check_plain_command(&other, &spec) == Err(fail("extra_args_plain_mode")),
            "extra_args_wrong_mode_not_caught",
        )?;
    }
    Ok(())
}
