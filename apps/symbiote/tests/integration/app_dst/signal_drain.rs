//! `run-plan` that gets a signal to stop at a random progress line of a random plan.
//!
//! Some of its programs never end by themselves, and some runs are also killed while they still
//! clean up after the signal. The resume checks live in `interrupt.rs`.
//! - no program starts after the signal;
//! - each program that would run on is stopped when `run-plan` returns;
//! - `run-plan` says that it was interrupted, unless the plan had ended by then, and that is its
//!   last progress line;
//! - `sym status` reads the session, and never calls it corrupt;
//! - after a kill during the cleanup, `sym reconcile` settles each job that `sym status` calls in
//!   doubt.

use std::fs::File;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use symbiote::{AppError, StatusDisposition};
use symbiote_runtime::sync_probe::with_sync;
use symbiote_sim::SimRng;

use super::resume_settings::{Session, Settings};
use super::state_damage::{new_session, reconcile};
use super::{ScratchDir, build_random_plan, is_the_end};

/// The signal comes at one of this many first lines.
const SIGNAL_LINES: usize = 30;
/// A kill comes at one of this many lines after the signal.
const KILL_LINES: usize = 6;

/// What one seed went through.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Drained {
    /// The plan ended before the signal.
    in_time: usize,
    at_limit: bool,
    interrupted: usize,
    /// Programs that never end by themselves, and were stopped.
    stopped: usize,
    /// Kills during the cleanup.
    killed: usize,
    /// Kills that left a job in doubt.
    in_doubt: usize,
}

/// How the run ended, or `None` for a kill, and how many programs had started at the signal.
type RunEnd = (Option<Result<(), AppError>>, Option<usize>);

/// Run the plan with a signal at `signal_at`.
fn run_with_a_signal(
    session: &mut Session,
    settings: &Settings,
    signal_at: usize,
    kill_after: usize,
) -> Result<RunEnd, String> {
    let (flag, world) = (Arc::clone(&session.ports.interrupt), Arc::clone(&session.world));
    let (mut lines, mut started) = (0, None);
    let mut see = |_: &str| {
        lines += 1;
        if lines == signal_at {
            started = world.lock().ok().map(|world| world.timings.len());
            flag.store(true, Ordering::Release);
        }
    };
    let end = session.run_with(settings, false, kill_after, &mut see)?;
    session.ports.interrupt.store(false, Ordering::Release);
    Ok((end.map(|result| result.map(drop)), started))
}

/// `sym status` and `sym reconcile` after a kill during the cleanup.
fn check_after_a_kill(session: &Session, seen: &mut Drained) -> Result<(), String> {
    seen.killed = 1;
    if session.status()?.0 != StatusDisposition::InDoubt {
        return Ok(());
    }
    seen.in_doubt = 1;
    if !reconcile(session, &session.state_dir)? {
        return Err("sym reconcile was refused after a kill".to_owned());
    }
    match session.status()? {
        (StatusDisposition::InDoubt, open) => Err(format!("jobs still in doubt: {open:?}")),
        _ => Ok(()),
    }
}

/// Whether the run ended by itself because a task had failed three times, before the signal came.
fn ended_at_the_limit(error: &AppError, timings: &[(String, u64, Option<u64>, bool)]) -> bool {
    let AppError::InvalidConfig { field: "run-plan", detail } = error else { return false };
    detail.contains("retry limit")
        && timings.iter().any(|(task, ..)| {
            detail.contains(&format!("`{task}`"))
                && timings.iter().filter(|(other, ..)| other == task).count() == 3
        })
}

fn run_app_signal_drain_seed(seed: u64) -> Result<Drained, String> {
    let mut rng = SimRng::from_u64(seed ^ 0x5167_0a11);
    let scratch = ScratchDir::new(&format!("signal-{seed}"))?;
    let mut session = new_session(&scratch, build_random_plan(&mut rng, seed))?;
    if rng.chance_percent(60) {
        let hangs = &session.model.tasks[rng.next_usize_below(session.model.tasks.len())];
        let mut world = session.world.lock().map_err(|e| e.to_string())?;
        world.hang_task = Some(hangs.id.clone());
    }
    let capacity = if rng.chance_percent(50) { "2" } else { "3" };
    let signal_at = 1 + rng.next_usize_below(SIGNAL_LINES);
    let kill_after = if rng.chance_percent(40) {
        signal_at + 1 + rng.next_usize_below(KILL_LINES)
    } else {
        usize::MAX
    };
    let asked: Settings = [("capacity", Some(capacity))].into();
    let (end, started) = run_with_a_signal(&mut session, &asked, signal_at, kill_after)?;

    let mut drained = Drained::default();
    let timings = session.world.lock().map_err(|e| e.to_string())?.timings.clone();
    if started.is_some_and(|started| timings.len() > started) {
        return Err(format!("programs started after the signal: {started:?}, {timings:?}"));
    }
    if session.status()?.0 == StatusDisposition::Corrupt {
        return Err("the signal damaged the session".to_owned());
    }
    let (_, last) = session.trace.last().ok_or("no progress")?;
    match end {
        None => return check_after_a_kill(&session, &mut drained).map(|()| drained),
        Some(Err(AppError::Interrupted { .. })) if last.contains("\"interrupted\"") => {
            drained.interrupted = 1;
        }
        Some(Ok(()) | Err(AppError::SessionHalted(_))) if is_the_end(last) => drained.in_time = 1,
        Some(Err(error)) if is_the_end(last) && ended_at_the_limit(&error, &timings) => {
            drained.in_time = 1;
            drained.at_limit = true;
        }
        Some(other) => return Err(format!("{other:?} after the line {last}")),
    }
    for (task, _, stopped_at, hangs) in &timings {
        if *hangs && stopped_at.is_none() {
            return Err(format!("the program of `{task}` still runs"));
        }
        drained.stopped += usize::from(*hangs);
    }
    Ok(drained)
}

/// Drop the details of a seed, for the seed window. A loss of power is not part of this track, so
/// no sync needs to reach the disk.
pub(super) fn check_seed(seed: u64) -> Result<(), String> {
    run_seed(seed).map(drop)
}

fn run_seed(seed: u64) -> Result<Drained, String> {
    with_sync(Rc::new(|_: &File| Ok(())), || run_app_signal_drain_seed(seed))
        .map_err(|error| format!("seed {seed}: {error}"))
}

/// The seeds go through each case.
///
/// Bound to `spec/features/app.feature` (`@APP-48`).
#[test]
fn signals_come_at_many_points_of_a_session() {
    let mut all = Drained::default();
    // Only a kill before the read-only worker's evidence can strand its Job.
    for seed in 0..120 {
        let result = run_seed(seed);
        assert!(result.is_ok(), "{result:?}");
        let one = result.unwrap_or_default();
        all.in_time += one.in_time;
        all.interrupted += one.interrupted;
        all.stopped += one.stopped;
        all.killed += one.killed;
        all.in_doubt += one.in_doubt;
    }
    let counts = [all.in_time, all.interrupted, all.stopped, all.killed, all.in_doubt];
    assert!(counts.iter().all(|count| *count >= 2), "a case is rare: {all:?}");
}

/// In this seed a task fails three times in one run, which then ends before the signal comes.
///
/// Bound to `spec/features/app.feature` (`@APP-48`, `@APP-51`).
#[test]
fn a_run_can_end_at_the_retry_limit_before_the_signal() {
    assert_eq!(run_seed(10_042_062).map(|seen| seen.at_limit), Ok(true));
}
