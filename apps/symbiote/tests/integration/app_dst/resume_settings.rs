//! `run-plan --resume` with other settings, and over the `plan_bindings.json` of older versions.
//!
//! A session with drawn settings crashes at a random progress line. Its bindings file stays as it
//! is, or is cut down to what an older version wrote. Then it is resumed with the settings that
//! the file holds, or with one of them changed.
//!
//! The rules come from the help text of the settings and from the scenarios below, not from the
//! code that compares them:
//! - `sym status` reads each version of the file;
//! - a setting that differs from the file is refused by its name. No line of progress is
//!   printed, no worker starts, and no byte in the state directory changes;
//! - a capacity that is left out is that of the file. Version 0 means capacity 1, no catalog,
//!   workers that only read, and no forwarded variables;
//! - an omitted task timeout inherits the saved limit, or PT1H for an older file;
//! - a file without a provider takes the provider and the model of the resume;
//! - a file without a base directory is refused, unless it has an absolute directory for each
//!   task;
//! - with equal settings the session goes on to the trace and the context of its plan, also
//!   after a refusal.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use symbiote::{
    AppError, PlanExecutionOutput, StatusDisposition, execute_plan_with_ports,
    inspect_session_status,
};
use symbiote_sim::{SimRng, run_until_simulated_crash, simulate_crash};

use super::{
    AppDstPorts, AppDstSpawner, AppWorldState, PlanModel, ScratchDir, build_seeded_plan,
    crash_snapshot_in_flight_jobs, extract_final_context, initial_context_item,
    parse_run_plan_opts, read_durable_job_hints, run_reconcile_command,
    validate_resume_in_doubt_stop, verify_plan_trace,
};

/// The values of settings, by the field name of a refusal.
pub(super) type Settings = BTreeMap<&'static str, Option<&'static str>>;

const CHOICES: [(&str, &str, [Option<&str>; 2]); 8] = [
    ("capacity", "--capacity", [Some("2"), Some("3")]),
    ("worker_mode", "--worker-mode", [Some("read-only"), Some("workspace-write")]),
    ("catalog", "--catalog", [Some("none"), Some("starter")]),
    ("provider", "--provider", [Some("agy"), Some("codex")]),
    ("model", "--model", [None, Some("model-a")]),
    ("pass_env", "--pass-env", [None, Some("DST_REGION")]),
    ("pass_secret_env", "--pass-secret-env", [None, Some("DST_API_KEY")]),
    ("task_timeout", "--task-timeout", [Some("PT45M"), Some("PT1H")]),
];

/// Change each setting, omit capacity or the timeout, or repeat all settings.
const CHANGES: usize = CHOICES.len() + 3;

/// What an older version left out of `plan_bindings.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BindingsFile {
    Current,
    VersionOne,
    NoProvider,
    NoBaseDir,
    VersionZero,
}

const FILES: [BindingsFile; 5] = [
    BindingsFile::Current,
    BindingsFile::VersionOne,
    BindingsFile::NoProvider,
    BindingsFile::NoBaseDir,
    BindingsFile::VersionZero,
];

/// What one seed of [`run_app_resume_settings_seed`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Resumed {
    file: BindingsFile,
    /// The field that the refusal named, if the resume had to be refused.
    refused: Option<&'static str>,
}

fn change_bindings(
    path: &Path,
    change: impl FnOnce(&mut Value) -> Result<(), String>,
) -> Result<(), String> {
    let text = fs::read(path).map_err(|e| format!("read bindings: {e}"))?;
    let mut root = serde_json::from_slice(&text).map_err(|e| format!("parse bindings: {e}"))?;
    change(&mut root)?;
    fs::write(path, root.to_string()).map_err(|e| format!("write bindings: {e}"))
}

/// Cut the bindings down to `file`, and give the settings that it then holds.
fn downgrade(path: &Path, file: BindingsFile, started: &Settings) -> Result<Settings, String> {
    let mut held = started.clone();
    let gone: &[&str] = match file {
        BindingsFile::Current => return Ok(held),
        BindingsFile::VersionOne => &[],
        BindingsFile::NoProvider => &["provider", "model"],
        BindingsFile::NoBaseDir => &["base_dir"],
        BindingsFile::VersionZero => {
            held.extend([
                ("capacity", Some("1")),
                ("worker_mode", Some("read-only")),
                ("catalog", Some("none")),
                ("pass_env", None),
                ("pass_secret_env", None),
            ]);
            &[
                "format_version",
                "provider",
                "model",
                "base_dir",
                "capacity",
                "worker_mode",
                "catalog",
                "pass_env",
                "pass_secret_env",
            ]
        }
    };
    let _previous = held.insert("task_timeout", Some("PT1H"));
    if gone.contains(&"provider") {
        held.retain(|name, _| !["provider", "model"].contains(name));
    }
    change_bindings(path, |root| {
        let fields = root.as_object_mut().ok_or("the bindings are no object")?;
        if fields.insert("format_version".to_owned(), json!(1)) != Some(json!(3)) {
            return Err("new bindings do not have version 3".to_owned());
        }
        let _old = fields.remove("task_timeout_secs");
        fields.retain(|name, _| !gone.contains(&name.as_str()));
        Ok(())
    })?;
    Ok(held)
}

/// Take the absolute directory of one task out of the bindings.
fn forget_directory(path: &Path, task: usize, relative: bool) -> Result<(), String> {
    change_bindings(path, |root| {
        let steps = root["bindings"].as_array_mut().ok_or("no bindings")?;
        let mut tasks = steps.iter_mut().filter(|step| step["kind"] == "task");
        let step = tasks.nth(task).ok_or("too few tasks")?;
        step["working_dir"] = if relative { json!("work") } else { Value::Null };
        Ok(())
    })
}

/// Each path below `root`, with its bytes if it is a file.
pub(super) fn image_of(root: &Path) -> Result<BTreeMap<PathBuf, Option<Vec<u8>>>, String> {
    let mut image = BTreeMap::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir).map_err(|e| format!("list state: {e}"))? {
            let path = entry.map_err(|e| format!("list state: {e}"))?.path();
            let bytes = if path.is_dir() {
                dirs.push(path.clone());
                None
            } else {
                Some(fs::read(&path).map_err(|e| format!("read state: {e}"))?)
            };
            let _old = image.insert(path, bytes);
        }
    }
    Ok(image)
}

/// One session, and all progress lines that it printed.
pub(super) struct Session {
    pub(super) plan_path: PathBuf,
    pub(super) state_dir: PathBuf,
    pub(super) model: PlanModel,
    pub(super) world: Arc<Mutex<AppWorldState>>,
    pub(super) ports: AppDstPorts,
    pub(super) trace: Vec<super::TraceLine>,
}

impl Session {
    /// Run or resume with `settings`. It crashes after `crash_after` lines and gives `None` then.
    pub(super) fn run(
        &mut self,
        settings: &Settings,
        resume: bool,
        crash_after: usize,
    ) -> Result<Option<Result<PlanExecutionOutput, AppError>>, String> {
        self.run_with(settings, resume, crash_after, &mut |_| {})
    }

    /// Like [`Self::run`], and show each progress line to `see`.
    pub(super) fn run_with(
        &mut self,
        settings: &Settings,
        resume: bool,
        crash_after: usize,
        see: &mut dyn FnMut(&str),
    ) -> Result<Option<Result<PlanExecutionOutput, AppError>>, String> {
        let plan = self.plan_path.to_str().ok_or("non-utf8 plan")?;
        let state = self.state_dir.to_str().ok_or("non-utf8 state")?;
        let mut args = vec!["run-plan", plan, "--state-dir", state];
        for (name, flag, _) in CHOICES {
            if let Some(Some(value)) = settings.get(name) {
                args.extend([flag, *value]);
            }
        }
        args.extend(resume.then_some("--resume"));
        let opts = parse_run_plan_opts(&args)?;
        let (ports, trace) = (&self.ports, &mut self.trace);
        let last = trace.len().saturating_add(crash_after);
        let run = run_until_simulated_crash(|| {
            execute_plan_with_ports(
                &opts,
                AppDstSpawner {
                    model: self.model.clone(),
                    world: Arc::clone(&self.world),
                    clock: Arc::clone(&ports.clock),
                },
                ports.clock.as_ref(),
                &ports.temp_id,
                &ports.drain_wait,
                &ports.interrupt,
                |line| {
                    trace.push(super::observed(&ports.clock, line));
                    see(line);
                    if trace.len() >= last {
                        simulate_crash();
                    }
                },
            )
        });
        Ok(run.ok())
    }

    pub(super) fn starts(&self) -> u32 {
        self.world.lock().map_or(0, |guard| guard.dispatches.values().sum())
    }

    pub(super) fn status(
        &self,
    ) -> Result<(StatusDisposition, BTreeSet<symbiote_kernel::JobId>), String> {
        let state = self.state_dir.to_str().ok_or("non-utf8 state")?;
        let args = ["run-plan", "-", "--state-dir", state];
        let dir = parse_run_plan_opts(&args)?.state_dir.ok_or("missing state dir")?;
        let status = inspect_session_status(&dir).map_err(|e| format!("status: {e}"))?;
        Ok((status.disposition, crash_snapshot_in_flight_jobs(status.jobs.as_slice())))
    }

    /// Resume with `settings` until the plan is done, and check the whole session.
    fn finish(&mut self, settings: &Settings) -> Result<(), String> {
        let mut reconciled = false;
        for _ in 0..2 {
            let (disposition, in_flight) = self.status()?;
            if reconciled || disposition == StatusDisposition::InDoubt {
                let state = self.state_dir.to_str().ok_or("non-utf8 state")?;
                let ports = &self.ports;
                drop(run_reconcile_command(
                    state,
                    ports.clock.as_ref(),
                    &ports.temp_id,
                    &ports.drain_wait,
                )?);
                reconciled = true;
            }
            match self.run(settings, true, usize::MAX)?.ok_or("a run crashed by itself")? {
                Ok(output) => {
                    return verify_plan_trace(
                        &self.model,
                        &initial_context_item(&self.plan_path),
                        &self.trace,
                        &read_durable_job_hints(&self.state_dir)?,
                        Some(&extract_final_context(&output)?),
                    );
                }
                Err(AppError::JobsInDoubt(jobs)) => {
                    validate_resume_in_doubt_stop("resume", reconciled, &in_flight, &jobs)?;
                    reconciled = true;
                }
                Err(error) => return Err(format!("equal settings were refused: {error}")),
            }
        }
        Err("the session never completed".to_owned())
    }
}

/// The settings to start with. The starter catalog does not go with workers that write.
fn draw_settings(rng: &mut SimRng, change: usize) -> Settings {
    let mut started: Settings = CHOICES
        .iter()
        .map(|(name, _, values)| (*name, values[rng.next_usize_below(values.len())]))
        .collect();
    let writes = started["worker_mode"] == Some("workspace-write");
    match CHOICES.get(change).map(|choice| choice.0) {
        Some("worker_mode") => drop(started.insert("catalog", Some("none"))),
        Some("catalog") => drop(started.insert("worker_mode", Some("read-only"))),
        _ if writes => drop(started.insert("catalog", Some("none"))),
        _ => {}
    }
    started
}

/// Resume with `asked`. It must be refused by one of the names in `refusals`, and do nothing.
fn refuse(
    session: &mut Session,
    asked: &Settings,
    refusals: &[&'static str],
) -> Result<&'static str, String> {
    let before = (image_of(&session.state_dir)?, session.trace.len(), session.starts());
    let end = session.run(asked, true, usize::MAX)?;
    let named = match &end {
        Some(Err(AppError::InvalidConfig { field, .. })) => {
            refusals.iter().copied().find(|name| name == field)
        }
        _ => None,
    };
    if before != (image_of(&session.state_dir)?, session.trace.len(), session.starts()) {
        return Err(": a refused resume did something".to_owned());
    }
    named.ok_or_else(|| format!(": no refusal of {refusals:?}, but {end:?}"))
}

/// Each group of seeds exercises all setting changes for one kind of bindings file.
fn run_app_resume_settings_seed(seed: u64) -> Result<Resumed, String> {
    let mut rng = SimRng::from_u64(seed ^ 0x5e77_1465);
    let pick = |value: u64, len: usize| {
        usize::try_from(value % u64::try_from(len).unwrap_or(1)).unwrap_or_default()
    };
    let change = pick(seed, CHANGES);
    let file = FILES[pick(seed / CHANGES as u64, FILES.len())];

    let scratch = ScratchDir::new(&format!("settings-{seed}"))?;
    let model = build_seeded_plan(seed, false);
    let started = draw_settings(&mut rng, change);
    // Tasks that write at the same time may not share a directory.
    let writes = started["worker_mode"] == Some("workspace-write")
        || CHOICES.get(change).is_some_and(|choice| choice.0 == "worker_mode");
    let own_dirs = writes || rng.chance_percent(50);
    let mut plan = model.render_yaml();
    for task in model.tasks.iter().filter(|_| own_dirs) {
        let work = scratch.path().join(format!("work-{}", task.id));
        fs::create_dir(&work).map_err(|e| format!("create work: {e}"))?;
        let title = format!("  title: Task {}\n", task.id);
        // A JSON string is also a quoted string of YAML.
        let line = format!("{title}  git_worktree_path: {}\n", json!(work.to_str()));
        plan = plan.replace(&title, &line);
    }
    let mut session = Session {
        plan_path: scratch.path().join("plan.yaml"),
        state_dir: scratch.path().join("state"),
        model,
        world: Arc::new(Mutex::new(AppWorldState::default())),
        ports: AppDstPorts::new(scratch.path(), 1_700_000_000_000),
        trace: Vec::new(),
    };
    fs::write(&session.plan_path, plan).map_err(|e| format!("write plan: {e}"))?;

    let crash_after = 1 + rng.next_usize_below(18);
    let story = format!("seed {seed} {file:?} own_dirs={own_dirs} {started:?} {crash_after} lines");
    if let Some(Err(error)) = session.run(&started, false, crash_after)? {
        return Err(format!("{story}: the first run failed: {error}"));
    }

    let bindings = session.state_dir.join("plan_bindings.json");
    let held = downgrade(&bindings, file, &started).map_err(|e| format!("{story}: {e}"))?;
    let no_base = matches!(file, BindingsFile::NoBaseDir | BindingsFile::VersionZero);
    let base_is_lost = no_base && rng.chance_percent(33);
    let (disposition, _) = session.status().map_err(|e| format!("{story}: {e}"))?;
    if !matches!(
        disposition,
        StatusDisposition::Active | StatusDisposition::InDoubt | StatusDisposition::Completed
    ) {
        return Err(format!("{story}: status said {disposition:?}"));
    }

    let mut same = started;
    same.extend(held.clone());
    let mut asked = same.clone();
    if let Some((name, _, values)) = CHOICES.get(change) {
        let other = values.iter().copied().find(|value| *value != asked[name]);
        let _old = asked.insert(name, other.unwrap_or_default());
    }
    if change == CHOICES.len() {
        let _capacity = asked.remove("capacity");
    } else if change == CHOICES.len() + 1 {
        let _timeout = asked.remove("task_timeout");
    }
    let mut refusals: Vec<&'static str> = asked
        .iter()
        .filter(|(name, value)| held.get(*name).is_some_and(|held| held != *value))
        .map(|(name, _)| *name)
        .collect();
    let story = format!("{story}, asked {asked:?}");
    if base_is_lost {
        // First the changed setting alone, because the lost directory is a second reason.
        if !refusals.is_empty() {
            let _name = refuse(&mut session, &asked, &refusals).map_err(|e| story.clone() + &e)?;
        }
        let task = rng.next_usize_below(session.model.tasks.len());
        forget_directory(&bindings, task, rng.chance_percent(50))?;
        refusals.push("plan_path");
    }

    if refusals.is_empty() {
        session.finish(&asked).map_err(|e| format!("{story}: {e}"))?;
        return Ok(Resumed { file, refused: None });
    }
    let named = refuse(&mut session, &asked, &refusals).map_err(|e| story.clone() + &e)?;
    if !base_is_lost {
        session.finish(&same).map_err(|e| format!("{story}, after a refusal: {e}"))?;
    }
    Ok(Resumed { file, refused: Some(named) })
}

/// Drop the details of a seed, for the seed window.
pub(super) fn check_seed(seed: u64) -> Result<(), String> {
    run_app_resume_settings_seed(seed).map(drop)
}

/// Each setting is refused by its name, and each kind of bindings file can be resumed.
///
/// Bound to `spec/features/app.feature` (`@APP-45`).
#[test]
fn a_resume_refuses_each_changed_setting_by_name() {
    let mut refused = BTreeSet::new();
    let mut resumed = BTreeSet::new();
    for seed in 0..(CHANGES * FILES.len()) as u64 {
        let result = run_app_resume_settings_seed(seed);
        assert!(result.is_ok(), "{result:?}");
        if let Ok(Resumed { file, refused: name }) = result {
            match name {
                Some(name) => drop(refused.insert(name)),
                None => drop(resumed.insert(file)),
            }
        }
    }
    let mut names: BTreeSet<&str> = CHOICES.iter().map(|choice| choice.0).collect();
    assert!(names.insert("plan_path"));
    assert_eq!(refused, names);
    assert_eq!(resumed, BTreeSet::from(FILES));
}
