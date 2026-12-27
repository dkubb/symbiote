//! One session on one disk, through many process crashes and power losses.
//!
//! `app_power_loss` loses the power once, on a copy of the disk of an undisturbed run. Here the
//! disk that a power loss leaves is the one that the session goes on with, so that later faults
//! meet what earlier ones left. A process crash leaves writes that are not synced yet, and a
//! later power loss can still take them. The power also fails during `sym reconcile`. Tasks of
//! the plan ask again, stop or fail.
//!
//! What a run does after the power failed did not happen: the disk and the calls of providers
//! go back to that moment.
//!
//! After each run and reconcile:
//! - each event that was ever printed before a fault is in the log;
//! - a task that ended according to the log did so once, as its plan says, and never starts
//!   again;
//! - `sym status` says completed only if each task ended well, idle only if a task failed, and
//!   that nothing started only if the log is empty and no event was printed. It never says
//!   corrupt or stuck.
//!
//! Once the faults stop, the session ends within three runs, with the result of its plan.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use serde_json::Value;
use symbiote::{AppError, HaltKind, StatusDisposition};
use symbiote_runtime::sync_probe::with_sync;
use symbiote_sim::{DirOrder, PowerDisk, PowerNode, SimRng};

use super::resume_settings::{Session, Settings};
use super::{
    AppDstPorts, AppWorldState, ExpectedTaskOutcome, ScratchDir, build_random_plan,
    extract_final_context, initial_context_item, read_durable_job_hints, read_event_log_ids,
    run_reconcile_command, starts_of,
};

/// Runs of one session that a fault may end. After them it must come to its end.
const MAX_ROUNDS: usize = 8;

/// Runs that a session gets to end once the faults stopped: it may ask for a reconcile, and a
/// plan with a failed task is resumed once more.
const CALM_RUNS: usize = 3;

/// What one seed of [`run_app_long_history_seed`] went through.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct History {
    process_crashes: usize,
    power_losses: usize,
    /// Power losses during a reconcile.
    lost_reconciles: usize,
    /// Power losses that took events of the log.
    lost_events: usize,
    /// Runs that had to start anew, because the power failed before the first event.
    restarts: usize,
    halted: bool,
}

/// What was true when the power failed.
#[derive(Debug)]
struct Moment {
    disk: PowerNode,
    /// How many events were printed before.
    printed: usize,
    dispatches: BTreeMap<String, u32>,
}

/// The disk, and the moment at which its power fails.
#[derive(Debug)]
struct Power {
    disk: PowerDisk,
    rng: SimRng,
    providers: Arc<Mutex<AppWorldState>>,
    printed: usize,
    /// Moments that are left until the power fails, if it does.
    left: Option<usize>,
    failed: Option<Moment>,
}

impl Power {
    /// The power can fail now.
    fn moment(&mut self) -> io::Result<()> {
        let Some(left) = self.left else {
            return Ok(());
        };
        self.left = left.checked_sub(1);
        if left == 0 {
            let dispatches = self
                .providers
                .lock()
                .map_or_else(|_| BTreeMap::new(), |all| all.dispatches.clone());
            let disk = self.disk.lose_power(&mut self.rng)?;
            self.failed = Some(Moment { disk, printed: self.printed, dispatches });
        }
        Ok(())
    }

    fn synced(&mut self, file: &File) -> io::Result<()> {
        self.moment()?;
        self.disk.completed(file)?;
        self.moment()
    }
}

/// How a task ended according to the log.
#[derive(Debug, Clone, PartialEq, Eq)]
struct End {
    event: String,
    well: bool,
    /// How often the task had been started by then.
    starts: u32,
}

struct World {
    session: Session,
    settings: Settings,
    rng: SimRng,
    order: DirOrder,
    /// The directory that holds the state directory. It is the disk that loses its power.
    root: PathBuf,
    power: Rc<RefCell<Power>>,
    /// Events that were printed, and that no later fault may take.
    printed: BTreeSet<String>,
    ended: BTreeMap<String, End>,
    history: History,
    story: String,
}

impl World {
    fn tell(&mut self, what: std::fmt::Arguments<'_>) {
        let _ = std::fmt::Write::write_fmt(&mut self.story, what);
    }

    /// Run `body` on the disk. If the power fails, the disk and the providers then go back to
    /// that moment, and the result is the number of events that were printed before.
    fn on_disk<R>(
        &mut self,
        power_fails: bool,
        body: impl FnOnce(&mut Session) -> R,
    ) -> Result<(R, Option<usize>), String> {
        {
            let mut power = self.power.borrow_mut();
            let most = 1 + self.rng.next_usize_below(90);
            power.left = power_fails.then(|| self.rng.next_usize_below(most));
            power.printed = 0;
        }
        let power = Rc::clone(&self.power);
        let result = with_sync(Rc::new(move |file: &File| power.borrow_mut().synced(file)), || {
            body(&mut self.session)
        });
        let failed = self.power.borrow_mut().failed.take();
        let Some(moment) = failed else {
            return Ok((result, None));
        };
        let before = self.log_ids()?;
        fs::remove_dir_all(&self.root).map_err(|e| format!("lose disk: {e}"))?;
        moment.disk.write_to(&self.root).map_err(|e| format!("write disk: {e}"))?;
        self.mount()?;
        self.session.world.lock().map_err(|e| format!("providers: {e}"))?.dispatches =
            moment.dispatches;
        self.history.power_losses += 1;
        self.history.lost_events += usize::from(!before.is_subset(&self.log_ids()?));
        self.tell(format_args!(" power lost after {} events", moment.printed));
        Ok((result, Some(moment.printed)))
    }

    /// After a start of the machine all that is on the disk is there to stay.
    fn mount(&mut self) -> Result<(), String> {
        self.power.borrow_mut().disk =
            PowerDisk::mount(&self.root, self.order).map_err(|e| format!("mount disk: {e}"))?;
        Ok(())
    }

    fn log_ids(&self) -> Result<BTreeSet<String>, String> {
        read_event_log_ids(&self.session.state_dir)
    }

    /// Compare the log with all that was printed, and with the tasks that ended before.
    /// `seen` has the starts of tasks that ended in the last run, at that moment.
    fn check_log(&mut self, seen: &BTreeMap<String, u32>) -> Result<(), String> {
        let ids = self.log_ids()?;
        if let Some(gone) = self.printed.difference(&ids).next() {
            return Err(format!("event {gone} was printed, and is lost"));
        }
        let mut ends = ends_in_log(&self.session)?;
        for (task, end) in &mut ends {
            let now = starts_of(&self.session.world, task);
            // A power loss can take an end that no one saw. Then the task may start again.
            let known = self.ended.get(task).filter(|old| old.event == end.event);
            end.starts = known
                .map_or_else(|| seen.get(&end.event).copied().unwrap_or(now), |old| old.starts);
            if end.starts != now {
                return Err(format!("task `{task}` started again after it ended"));
            }
            let spec = self.session.model.task_spec(task).ok_or("an unknown task ended")?;
            let ends_well = matches!(
                spec.expected,
                ExpectedTaskOutcome::Succeed | ExpectedTaskOutcome::AskAgainThenSucceed
            );
            if end.well != ends_well || now == 0 {
                return Err(format!("task `{task}` ended with {end:?} after {now} starts"));
            }
        }
        self.ended = ends;
        Ok(())
    }

    /// Look at the state directory until no reconcile is needed, and say if the session started.
    fn recover(&mut self, mut power_fails: bool) -> Result<bool, String> {
        for _ in 0..3 {
            if !self.session.state_dir.exists() {
                return Ok(false);
            }
            let (disposition, _) = self.session.status()?;
            self.tell(format_args!(" {disposition:?}"));
            let good = self.ended.values().filter(|end| end.well).count();
            let truth = match disposition {
                StatusDisposition::NotStarted => self.log_ids()?.is_empty(),
                StatusDisposition::Completed => good == self.session.model.tasks.len(),
                StatusDisposition::Idle => good < self.ended.len(),
                StatusDisposition::Active | StatusDisposition::InDoubt => true,
                StatusDisposition::Stuck | StatusDisposition::Corrupt => false,
            };
            if !truth {
                return Err(format!("status is wrong, the log has {:?}", self.ended));
            }
            if disposition == StatusDisposition::NotStarted {
                // Known flaw: `T-BUG-UNSTARTED-SESSION-IS-A-DEAD-END`. Remove this with the fix.
                fs::remove_dir_all(&self.session.state_dir)
                    .map_err(|e| format!("remove state: {e}"))?;
                self.mount()?;
                return Ok(false);
            }
            if disposition != StatusDisposition::InDoubt {
                return Ok(true);
            }
            self.reconcile(power_fails)?;
            power_fails = false;
        }
        Err("jobs stay in doubt after a reconcile".to_owned())
    }

    fn reconcile(&mut self, power_fails: bool) -> Result<(), String> {
        let before = self.log_ids()?;
        let (done, lost) = self.on_disk(power_fails, |session| {
            let state = session.state_dir.to_str().ok_or("non-utf8 state")?;
            let ports = &session.ports;
            run_reconcile_command(state, ports.clock.as_ref(), &ports.temp_id, &ports.drain_wait)
        })?;
        if lost.is_some() {
            self.history.lost_reconciles += 1;
        } else {
            drop(done.map_err(|e| format!("reconcile: {e}"))?);
            if !before.is_subset(&self.log_ids()?) {
                return Err("a reconcile lost events that were in the log".to_owned());
            }
        }
        self.check_log(&BTreeMap::new())
    }

    /// Run or resume the session. `None` is a fault.
    fn run(
        &mut self,
        resume: bool,
        crash_after: usize,
        power_fails: bool,
    ) -> Result<Option<Result<Vec<String>, AppError>>, String> {
        let settings = self.settings.clone();
        let power = Rc::clone(&self.power);
        let mut printed = Vec::new();
        let mut seen = BTreeMap::new();
        let mut broken = None;
        let (run, lost) = self.on_disk(power_fails, |session| {
            let providers = Arc::clone(&session.world);
            let mut tasks = task_names(session)?;
            session.run_with(&settings, resume, crash_after, &mut |line| {
                let Some((event, ended)) = note(line, &mut tasks) else {
                    return;
                };
                if let Some(task) = ended {
                    let _old = seen.insert(event.clone(), starts_of(&providers, &task));
                }
                printed.push(event);
                let mut power = power.borrow_mut();
                power.printed = printed.len();
                if let Err(error) = power.moment() {
                    broken = Some(format!("simulated disk: {error}"));
                }
            })
        })?;
        if let Some(error) = broken {
            return Err(error);
        }
        self.tell(format_args!("; {} events", printed.len()));
        printed.truncate(lost.unwrap_or(usize::MAX));
        self.printed.extend(printed);
        self.check_log(&seen)?;
        if lost.is_some() {
            return Ok(None);
        }
        Ok(match run? {
            None => {
                self.history.process_crashes += 1;
                None
            }
            Some(Ok(output)) => Some(Ok(extract_final_context(&output)?)),
            Some(Err(error)) => Some(Err(error)),
        })
    }
}

/// The plan task of each job in the log.
fn task_names(session: &Session) -> Result<BTreeMap<u64, String>, String> {
    let hints = read_durable_job_hints(&session.state_dir)?;
    let mut tasks = BTreeMap::new();
    for (job, _, task, is_plan_task) in hints.created {
        if let Some(task) = task.filter(|_| is_plan_task) {
            drop(tasks.insert(job, task));
        }
    }
    for (old, new) in hints.retries {
        if let Some(task) = tasks.get(&old).cloned() {
            drop(tasks.insert(new, task));
        }
    }
    Ok(tasks)
}

/// The plan tasks that ended according to the log.
fn ends_in_log(session: &Session) -> Result<BTreeMap<String, End>, String> {
    let path = session.state_dir.join(symbiote_runtime::EVENT_LOG_FILE_NAME);
    let mut ends = BTreeMap::new();
    if !path.exists() {
        return Ok(ends);
    }
    let tasks = task_names(session)?;
    let text = fs::read_to_string(&path).map_err(|e| format!("read event_log: {e}"))?;
    let whole = text.rfind('\n').map_or("", |end| &text[..=end]);
    for line in whole.lines() {
        let record: Value =
            serde_json::from_str(line).map_err(|e| format!("parse event_log: {e}"))?;
        let event = &record["event"];
        for (kind, well) in [("JobSucceeded", true), ("JobFailed", false)] {
            let Some(job) = event["payload"][kind]["job"].as_u64() else {
                continue;
            };
            if let Some(task) = tasks.get(&job) {
                let id = format!("{}:{}", event["id"]["producer"], event["id"]["seq"]);
                let end = End { event: id, well, starts: 0 };
                if ends.insert(task.clone(), end).is_some() {
                    return Err(format!("task `{task}` ended twice"));
                }
            }
        }
    }
    Ok(ends)
}

/// The event of a progress line, and the task that ended with it.
fn note(line: &str, tasks: &mut BTreeMap<u64, String>) -> Option<(String, Option<String>)> {
    let value = serde_json::from_str::<Value>(line).ok()?;
    let event = value["event_id"].as_str()?.to_owned();
    let job = |key: &str| value[key].as_u64();
    let mut ended = None;
    match value["event"].as_str() {
        Some("job_created") if value["step_kind"] == "task" => {
            if let (Some(job), Some(task)) = (job("job_id"), value["task_id"].as_str()) {
                drop(tasks.insert(job, task.to_owned()));
            }
        }
        Some("job_retried") => {
            let old = job("superseded_job_id").and_then(|old| tasks.get(&old).cloned());
            if let (Some(task), Some(new)) = (old, job("replacement_job_id")) {
                drop(tasks.insert(new, task));
            }
        }
        Some("job_succeeded" | "job_failed") => {
            ended = job("job_id").and_then(|job| tasks.get(&job).cloned());
        }
        _ => {}
    }
    Some((event, ended))
}

fn run_app_long_history_seed(seed: u64) -> Result<History, String> {
    let mut rng = SimRng::from_u64(seed ^ 0x10e6_4157);
    let scratch = ScratchDir::new(&format!("history-{seed}"))?;
    let root = scratch.path().join("disk");
    fs::create_dir(&root).map_err(|e| format!("create disk: {e}"))?;
    let model = build_random_plan(&mut rng, seed);
    let capacity = if rng.chance_percent(50) { "1" } else { "3" };
    let session = Session {
        plan_path: scratch.path().join("plan.yaml"),
        state_dir: root.join("state"),
        model,
        world: Arc::new(Mutex::new(AppWorldState::default())),
        ports: AppDstPorts::new(scratch.path(), 1_700_000_000_000),
        trace: Vec::new(),
    };
    fs::write(&session.plan_path, session.model.render_yaml())
        .map_err(|e| format!("write plan: {e}"))?;
    let order = if rng.chance_percent(50) { DirOrder::Posix } else { DirOrder::Journaled };
    let power = Power {
        disk: PowerDisk::mount(&root, order).map_err(|e| format!("mount disk: {e}"))?,
        rng: SimRng::from_u64(rng.next_u64()),
        providers: Arc::clone(&session.world),
        printed: 0,
        left: None,
        failed: None,
    };
    let mut world = World {
        session,
        settings: [("capacity", Some(capacity)), ("catalog", Some("starter"))].into(),
        rng,
        order,
        root,
        power: Rc::new(RefCell::new(power)),
        printed: BTreeSet::new(),
        ended: BTreeMap::new(),
        history: History::default(),
        story: format!("seed {seed} {order:?} capacity {capacity}"),
    };
    match live_and_finish(&mut world) {
        Ok(()) => Ok(world.history),
        Err(error) => Err(format!("{}: {error}", world.story)),
    }
}

fn live_and_finish(world: &mut World) -> Result<(), String> {
    let rounds = 1 + world.rng.next_usize_below(MAX_ROUNDS);
    let can_complete = world.session.model.can_complete();
    for round in 0..rounds + CALM_RUNS {
        let calm = round >= rounds;
        let mut started = false;
        if round > 0 {
            let power_fails = !calm && world.rng.chance_percent(40);
            started = world.recover(power_fails)?;
            world.history.restarts += usize::from(!started);
        }
        let crash_after = if calm { usize::MAX } else { 1 + world.rng.next_usize_below(24) };
        let power_fails = !calm && world.rng.chance_percent(60);
        match world.run(started, crash_after, power_fails)? {
            None | Some(Err(AppError::JobsInDoubt(_))) => {}
            Some(Ok(context)) if can_complete => {
                let initial = initial_context_item(&world.session.plan_path);
                if context != world.session.model.expected_ordered_context(&initial) {
                    return Err(format!("wrong context {context:?}"));
                }
                return check_end(world);
            }
            Some(Err(AppError::SessionHalted(HaltKind::Idle))) if !can_complete => {
                check_end(world)?;
                if std::mem::replace(&mut world.history.halted, true) || calm {
                    return Ok(());
                }
            }
            Some(end) => return Err(format!("ended with {end:?}")),
        }
    }
    Err("the session did not end after the faults stopped".to_owned())
}

/// Exactly the tasks that no failed task comes before have run, and each one ended.
fn check_end(world: &World) -> Result<(), String> {
    let reachable = world.session.model.reachable();
    for task in &world.session.model.tasks {
        let starts = starts_of(&world.session.world, &task.id);
        let must_run = reachable.contains(task.id.as_str());
        if (starts > 0) != must_run || world.ended.contains_key(&task.id) != must_run {
            let end = world.ended.get(&task.id);
            return Err(format!("task `{}` started {starts} times, and has {end:?}", task.id));
        }
    }
    Ok(())
}

/// Drop the details of a seed, for the seed window.
pub(super) fn check_seed(seed: u64) -> Result<(), String> {
    run_app_long_history_seed(seed).map(drop)
}

/// The seeds go through each kind of fault, also more than once in one session.
///
/// Bound to `spec/features/app.feature` (`@APP-47`).
#[test]
fn a_session_outlives_many_crashes_and_power_losses() {
    let mut all = History::default();
    let mut long = 0;
    for seed in 0..30 {
        let result = run_app_long_history_seed(seed);
        assert!(result.is_ok(), "{result:?}");
        let one = result.unwrap_or_default();
        all.process_crashes += one.process_crashes;
        all.power_losses += one.power_losses;
        all.lost_reconciles += one.lost_reconciles;
        all.lost_events += one.lost_events;
        all.restarts += one.restarts;
        all.halted |= one.halted;
        long += usize::from(one.power_losses >= 3);
    }
    let counts = [all.process_crashes, all.lost_reconciles, all.lost_events, all.restarts, long];
    assert!(all.halted && counts.iter().all(|count| *count >= 2), "a case is rare: {all:?}");
}

/// Known flaw: `T-BUG-UNSTARTED-SESSION-IS-A-DEAD-END`. Remove `should_panic` with the fix, and
/// the removal of the state directory in [`World::recover`].
///
/// Bound to `spec/features/app.feature` (`@APP-47`).
#[test]
#[should_panic(expected = "no command can start it")]
fn a_session_that_never_started_can_be_started() {
    let result = start_after_early_power_loss(false)
        .and_then(|new| start_after_early_power_loss(true).map(|resumed| vec![new, resumed]));
    assert!(result.is_ok(), "{result:?}");
    let ends = result.unwrap_or_default();
    let refused = |end: &Started| matches!(end, Err(field) if field == "state_dir");
    assert!(ends.iter().any(|end| !refused(end)), "no command can start it");
    assert!(ends.contains(&Ok(true)), "a command starts it, and gives a wrong result: {ends:?}");
}

/// Whether the plan gave its context, or the field that a refusal names.
type Started = Result<bool, String>;

/// Run or resume a plan over what is left if the power fails before the first event is stored.
fn start_after_early_power_loss(resume: bool) -> Result<Started, String> {
    let scratch = ScratchDir::new("never-started")?;
    let mut session = Session {
        plan_path: scratch.path().join("plan.yaml"),
        state_dir: scratch.path().join("state"),
        model: super::build_seeded_plan(1, false),
        world: Arc::new(Mutex::new(AppWorldState::default())),
        ports: AppDstPorts::new(scratch.path(), 1_700_000_000_000),
        trace: Vec::new(),
    };
    fs::write(&session.plan_path, session.model.render_yaml())
        .and_then(|()| fs::create_dir(&session.state_dir))
        .and_then(|()| fs::write(session.state_dir.join("contexts.jsonl"), ""))
        .map_err(|e| format!("write state: {e}"))?;
    let status = session.status()?.0;
    if status != StatusDisposition::NotStarted {
        return Err(format!("sym status said {status:?}"));
    }
    let end = session.run(&Settings::new(), resume, usize::MAX)?;
    match end.ok_or("a run crashed by itself")? {
        Ok(output) => {
            let initial = initial_context_item(&session.plan_path);
            let expected = session.model.expected_ordered_context(&initial);
            Ok(Ok(extract_final_context(&output)? == expected))
        }
        Err(AppError::InvalidConfig { field, .. }) => Ok(Err(field.to_owned())),
        Err(error) => Err(format!("ended with {error:?}")),
    }
}
