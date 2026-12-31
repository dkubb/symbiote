//! `run-plan` that gets a signal to stop at one of its progress lines, and is then resumed.
//!
//! `sym` answers the signal with what to do next: resume, reconcile a job in doubt first, or check
//! a program that may still be running. So without another signal the plan must come to its end, by
//! a resume, or by `sym reconcile` and a resume if the first one asks for that.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};

use serde::Deserialize;
use symbiote::{AppError, StatusDisposition};
use symbiote_kernel::JobId;
use symbiote_runtime::sync_probe::with_sync;

use super::resume_settings::{Session, Settings};
use super::state_damage::{Resume, new_session, reconcile, resume};
use super::{ExpectedTaskOutcome, PlanModel, ScratchDir, TraceLine, build_seeded_plan};

/// Two independent tasks between a fork and a join.
const PLAN_SEED: u64 = 4;
/// More lines than a run of the plan prints.
const MAX_LINES: usize = 100;
const DONE: Resume = Resume::Completed { right: true };

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Running {
    None,
    /// No job, but one task has ended and another has not started.
    BetweenTasks,
    One,
    TwoOrMore,
}

/// What was running at one signal, and how the run ended that went on.
#[derive(Debug)]
struct Interrupted {
    line: usize,
    running: Running,
    end: Resume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StepKind {
    Task,
    PlanFork,
    PlanJoin,
}

/// Progress this plan can report up to and including the signal.
#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Progress {
    SessionStarted,
    JobCreated { job_id: JobId, step_kind: StepKind },
    JobSubmitted { job_id: JobId },
    JobRunning { job_id: JobId },
    JobSucceeded { job_id: JobId },
    JobFailed { job_id: JobId },
    JobCancelled { job_id: JobId },
    WorkerTelemetry { job_id: JobId },
    Completed,
}

fn running_at_signal(prefix: &[TraceLine]) -> Result<Running, String> {
    #[derive(PartialEq, Eq)]
    enum Phase {
        Created,
        Submitted,
        Running,
        Ended,
    }

    let mut jobs = BTreeMap::new();
    let mut tasks = BTreeSet::new();
    for (index, (_, line)) in prefix.iter().enumerate() {
        let number = index + 1;
        let event: Progress =
            serde_json::from_str(line).map_err(|e| format!("line {number}: {e}"))?;
        let valid = match event {
            Progress::SessionStarted => number == 1,
            Progress::JobCreated { job_id, step_kind } => {
                if step_kind == StepKind::Task {
                    let _new = tasks.insert(job_id);
                }
                jobs.insert(job_id, Phase::Created).is_none()
            }
            Progress::JobSubmitted { job_id } => {
                jobs.insert(job_id, Phase::Submitted) == Some(Phase::Created)
            }
            Progress::JobRunning { job_id } => {
                jobs.insert(job_id, Phase::Running) == Some(Phase::Submitted)
            }
            Progress::JobSucceeded { job_id }
            | Progress::JobFailed { job_id }
            | Progress::JobCancelled { job_id } => {
                matches!(jobs.insert(job_id, Phase::Ended), Some(Phase::Submitted | Phase::Running))
            }
            // The last sample can follow the job's result.
            Progress::WorkerTelemetry { job_id } => {
                jobs.get(&job_id).is_some_and(|phase| *phase != Phase::Created)
            }
            Progress::Completed => jobs.values().all(|phase| *phase == Phase::Ended),
        };
        if !valid {
            return Err(format!("unexpected progress at line {number}: {line}"));
        }
    }
    // The coordinator dispatches the worker before it prints job_submitted.
    // The worker's confirmation (job_running) comes on a later tick.
    let running = jobs.values().filter(|phase| matches!(phase, Phase::Submitted | Phase::Running));
    let task_is = |wanted| tasks.iter().any(|job_id| jobs.get(job_id) == Some(&wanted));
    Ok(match running.count() {
        0 if task_is(Phase::Ended) && task_is(Phase::Created) => Running::BetweenTasks,
        0 => Running::None,
        1 => Running::One,
        _ => Running::TwoOrMore,
    })
}

/// Go on without a signal, as `sym` tells, and tell how the last resume ended.
fn go_on(session: &mut Session) -> Result<Resume, String> {
    session.ports.interrupt.store(false, Ordering::Release);
    let end = resume(session, &Settings::new())?;
    if end == Resume::Stopped && reconcile(session, &session.state_dir)? {
        return resume(session, &Settings::new());
    }
    Ok(end)
}

/// Interrupt a run of the plan at each of its lines, and go on.
fn interrupt_at_each_line(
    model: &PlanModel,
    settings: &Settings,
) -> Result<Vec<Interrupted>, String> {
    let mut seen = Vec::new();
    for at in 1..MAX_LINES {
        let scratch = ScratchDir::new("interrupt")?;
        let mut session = new_session(&scratch, model.clone())?;
        let flag = Arc::clone(&session.ports.interrupt);
        let mut lines = 0;
        let mut see = |_: &str| {
            lines += 1;
            if lines == at {
                flag.store(true, Ordering::Release);
            }
        };
        let ended = session.run_with(settings, false, usize::MAX, &mut see)?;
        let prefix =
            session.trace.get(..at).ok_or_else(|| format!("run ended before line {at}"))?;
        let running = running_at_signal(prefix)?;
        match ended.ok_or("a run crashed by itself")? {
            Ok(_) => {
                let completed = prefix.last().is_some_and(|(_, line)| {
                    matches!(serde_json::from_str(line), Ok(Progress::Completed))
                });
                if lines != at || !completed {
                    return Err(format!("run ignored the signal at line {at}"));
                }
                return Ok(seen);
            }
            Err(AppError::Interrupted { .. }) => {}
            Err(error) => return Err(format!("line {at}: {error}")),
        }
        seen.push(Interrupted { line: at, running, end: go_on(&mut session)? });
    }
    Err("run-plan prints too many lines".to_owned())
}

/// Interrupt a plan whose tasks run one after the other, and one whose tasks overlap.
fn interrupt_both_plans() -> Result<Vec<Interrupted>, String> {
    let mut model = build_seeded_plan(PLAN_SEED, false);
    let mut seen = interrupt_at_each_line(&model, &Settings::new())?;
    // The second task starts while the first worker answers its second prompt.
    model.tasks.first_mut().ok_or("empty plan")?.expected =
        ExpectedTaskOutcome::AskAgainThenSucceed;
    seen.extend(interrupt_at_each_line(&model, &[("capacity", Some("2"))].into())?);
    Ok(seen)
}

/// The signals of [`interrupt_both_plans`], which both tests look at.
fn interrupted() -> &'static [Interrupted] {
    static SEEN: OnceLock<Result<Vec<Interrupted>, String>> = OnceLock::new();
    // The disk keeps its power, so no sync needs to reach it.
    let run = || with_sync(Rc::new(|_: &File| Ok(())), interrupt_both_plans);
    let seen = SEEN.get_or_init(run);
    assert!(seen.is_ok(), "{seen:?}");
    let seen = seen.as_deref().unwrap_or_default();
    for kind in [Running::None, Running::BetweenTasks, Running::One, Running::TwoOrMore] {
        assert!(seen.iter().any(|case| case.running == kind), "no signal with {kind:?}: {seen:?}");
    }
    seen
}

#[test]
fn a_resume_goes_on_after_a_signal_between_jobs() {
    for case in interrupted() {
        let idle = matches!(case.running, Running::None | Running::BetweenTasks);
        if idle {
            assert_eq!(case.end, DONE, "signal between jobs at line {}", case.line);
        }
    }
}

/// Bound to `spec/features/app.feature` (`@APP-55`).
#[test]
fn a_resume_tries_a_job_again_that_a_signal_stopped() {
    for case in interrupted() {
        assert_eq!(case.end, DONE, "signal at line {}", case.line);
    }
}

/// Bound to `spec/features/app.feature` (`@APP-55`, `@APP-56`).
#[test]
fn only_a_read_only_task_restarts_without_reconciliation() -> Result<(), String> {
    for (mode, expected) in
        [("read-only", StatusDisposition::Active), ("workspace-write", StatusDisposition::InDoubt)]
    {
        let scratch = ScratchDir::new("interrupt-task")?;
        let mut session = new_session(&scratch, build_seeded_plan(PLAN_SEED, false))?;
        let settings = [("worker_mode", Some(mode)), ("capacity", Some("1"))].into();
        let flag = Arc::clone(&session.ports.interrupt);
        let mut task = None;
        let mut see = |line: &str| match serde_json::from_str(line) {
            Ok(Progress::JobCreated { job_id, step_kind: StepKind::Task }) if task.is_none() => {
                task = Some(job_id);
            }
            Ok(Progress::JobSubmitted { job_id }) if Some(job_id) == task => {
                flag.store(true, Ordering::Release);
            }
            _ => {}
        };

        let stopped = session.run_with(&settings, false, usize::MAX, &mut see)?;

        assert!(matches!(stopped, Some(Err(AppError::Interrupted { .. }))), "{mode} {stopped:?}");
        assert_eq!(session.status()?.0, expected);
        flag.store(false, Ordering::Release);
        if expected == StatusDisposition::InDoubt {
            let starts = session.starts();
            assert_eq!(resume(&mut session, &settings)?, Resume::Stopped);
            assert_eq!(session.starts(), starts);
            assert!(reconcile(&session, &session.state_dir)?);
        }
        assert_eq!(resume(&mut session, &settings)?, DONE);
    }
    Ok(())
}
