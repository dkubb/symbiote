//! `run-plan` that gets a signal to stop at one of its progress lines, and is then resumed.
//!
//! `sym` answers the signal with "session interrupted cleanly; pass --resume with --state-dir to
//! continue". So without another signal the plan must come to its end, by a resume, or by
//! `sym reconcile` and a resume if the first one asks for that.

use std::collections::BTreeSet;
use std::fs::File;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use symbiote::AppError;
use symbiote_runtime::sync_probe::with_sync;

use super::resume_settings::{Session, Settings};
use super::state_damage::{Resume, new_session, reconcile, resume};
use super::{ScratchDir, build_seeded_plan};

/// The plan has a first task, two after it that can run at the same time, and a last one.
const PLAN_SEED: u64 = 4;
/// More lines than a run of the plan prints.
const MAX_LINES: usize = 100;

/// The progress lines at which a signal came, by what became of the plan.
#[derive(Debug, Default)]
struct Interrupted {
    done: BTreeSet<usize>,
    /// The plan did not end, and the signal had stopped a job.
    stuck_with_a_job: BTreeSet<usize>,
    /// The plan did not end, and no job had been running at the signal.
    stuck_without_a_job: BTreeSet<usize>,
}

/// Go on without a signal, as `sym` tells. Tells if the plan came to its end.
fn goes_on(session: &mut Session) -> Result<bool, String> {
    session.ports.interrupt.store(false, Ordering::Release);
    for _ in 0..2 {
        if resume(session, &Settings::new())? == (Resume::Completed { right: true }) {
            return Ok(true);
        }
        if !reconcile(session, &session.state_dir)? {
            break;
        }
    }
    Ok(false)
}

/// Interrupt a run of the plan at each of its lines, and go on.
fn interrupt_at_each_line() -> Result<Interrupted, String> {
    let mut seen = Interrupted::default();
    for at in 1..MAX_LINES {
        let scratch = ScratchDir::new("interrupt")?;
        let mut session = new_session(&scratch, build_seeded_plan(PLAN_SEED, false))?;
        let flag = Arc::clone(&session.ports.interrupt);
        let mut lines = 0;
        let mut see = |_: &str| {
            lines += 1;
            flag.store(lines >= at, Ordering::Release);
        };
        let ended = session.run_with(&Settings::new(), false, usize::MAX, &mut see)?;
        match ended.ok_or("a run crashed by itself")? {
            Ok(_) => return Ok(seen),
            Err(AppError::Interrupted { .. }) => {}
            Err(error) => return Err(format!("line {at}: {error}")),
        }
        let stopped = session.trace.iter().any(|line| line.contains("\"job_cancelled\""));
        let _new = match (goes_on(&mut session)?, stopped) {
            (true, _) => seen.done.insert(at),
            (false, true) => seen.stuck_with_a_job.insert(at),
            (false, false) => seen.stuck_without_a_job.insert(at),
        };
    }
    Err("run-plan prints too many lines".to_owned())
}

/// The signals of [`interrupt_at_each_line`], which both tests look at.
fn interrupted() -> &'static Interrupted {
    static NONE: Interrupted = Interrupted {
        done: BTreeSet::new(),
        stuck_with_a_job: BTreeSet::new(),
        stuck_without_a_job: BTreeSet::new(),
    };
    static SEEN: OnceLock<Result<Interrupted, String>> = OnceLock::new();
    // The disk keeps its power, so no sync needs to reach it.
    let run = || with_sync(Rc::new(|_: &File| Ok(())), interrupt_at_each_line);
    let seen = SEEN.get_or_init(run);
    assert!(seen.is_ok(), "{seen:?}");
    seen.as_ref().unwrap_or(&NONE)
}

/// Known flaw: `T-BUG-RESUME-KEEPS-PAUSE-OF-SIGNAL`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a resume starts no job after a signal")]
fn a_resume_goes_on_after_a_signal_between_jobs() {
    let seen = interrupted();
    let stuck = &seen.stuck_without_a_job;
    assert_eq!(stuck, &BTreeSet::new(), "a resume starts no job after a signal: {seen:?}");
}

/// Known flaw: `T-BUG-SIGNAL-ENDS-RUNNING-TASKS`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "a job that a signal stopped is never tried again")]
fn a_resume_tries_a_job_again_that_a_signal_stopped() {
    let seen = interrupted();
    let stuck = &seen.stuck_with_a_job;
    assert_eq!(
        stuck,
        &BTreeSet::new(),
        "a job that a signal stopped is never tried again: {seen:?}"
    );
}
