//! `sym reconcile` that is killed at one of its syncs, and then run again.
//!
//! What it wrote before the kill stays, as after the end of a process. The second run may be
//! refused, because no job is in doubt any more. Then `sym status` must show the reason of the
//! operator for each job that was retried or cancelled.

use core::cell::Cell;
use std::fs::File;
use std::path::Path;
use std::rc::Rc;

use symbiote::{JobStatusSummary, StateDirPath, StatusDisposition, inspect_session_status};
use symbiote_kernel::{JobId, JobPhase};
use symbiote_runtime::sync_probe::with_sync;
use symbiote_sim::{run_until_simulated_crash, simulate_crash};

use super::resume_settings::{Session, Settings};
use super::state_damage::{copy_of, new_session, reconcile};
use super::{ScratchDir, build_seeded_plan};

/// More syncs than one `sym reconcile` of the session makes.
const MAX_SYNCS: usize = 64;

pub(super) fn jobs_of(state_dir: &Path) -> Result<Vec<JobStatusSummary>, String> {
    let dir = StateDirPath::try_new(state_dir.to_string_lossy().into_owned())
        .map_err(|e| format!("state path: {e}"))?;
    let status = inspect_session_status(&dir).map_err(|e| format!("status: {e}"))?;
    Ok(status.jobs.iter().cloned().collect())
}

const fn is_open(job: &JobStatusSummary) -> bool {
    matches!(job.phase, JobPhase::Submitted | JobPhase::Running | JobPhase::InDoubt)
}

/// A session that crashed with a job in doubt, and the jobs that are open in it.
fn session_in_doubt() -> Result<(ScratchDir, Session, Vec<JobId>), String> {
    for crash_after in 1..=24 {
        let scratch = ScratchDir::new("reconcile-kill")?;
        let mut session = new_session(&scratch, build_seeded_plan(1, false))?;
        drop(session.run(&Settings::new(), false, crash_after)?);
        if session.status()?.0 == StatusDisposition::InDoubt {
            let jobs = jobs_of(&session.state_dir)?;
            let open = jobs.iter().filter(|job| is_open(job)).map(|job| job.job_id).collect();
            return Ok((scratch, session, open));
        }
    }
    Err("no session with a job in doubt".to_owned())
}

/// Kill `sym reconcile` at the sync number `at`. Tells if it came that far.
fn reconcile_killed_at(session: &Session, state_dir: &Path, at: usize) -> Result<bool, String> {
    let count = Cell::new(0);
    let hook = move |_: &File| {
        if count.replace(count.get() + 1) == at {
            simulate_crash();
        }
        Ok(())
    };
    let ended =
        run_until_simulated_crash(|| with_sync(Rc::new(hook), || reconcile(session, state_dir)));
    match ended {
        Ok(Ok(true)) => Ok(false),
        Ok(other) => Err(format!("sym reconcile without a kill: {other:?}")),
        Err(_) => Ok(true),
    }
}

/// The syncs at which a kill loses the reason of a job, and the number of all syncs.
fn kills_that_lose_the_reason() -> Result<(Vec<usize>, usize), String> {
    let (scratch, session, open) = session_in_doubt()?;
    let mut lost = Vec::new();
    for at in 0..MAX_SYNCS {
        let copy = scratch.path().join(format!("kill-{at}"));
        copy_of(&session.state_dir, &copy)?;
        let killed = reconcile_killed_at(&session, &copy, at)?;
        let _again = reconcile(&session, &copy)?;
        let jobs = jobs_of(&copy)?;
        let settled = jobs.iter().filter(|job| open.contains(&job.job_id));
        for job in settled {
            if is_open(job) {
                return Err(format!("kill {at}: job {:?} is still open", job.job_id));
            }
            if job.reconciliations.is_empty() {
                lost.push(at);
            }
        }
        if !killed {
            return Ok((lost, at));
        }
    }
    Err("sym reconcile makes too many syncs".to_owned())
}

/// Known flaw: `T-BUG-KILLED-RECONCILE-LOSES-REASON`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "kills lose the reason")]
fn a_killed_reconcile_does_not_lose_the_reason_of_the_operator() {
    let result = kills_that_lose_the_reason();
    assert!(result.is_ok(), "{result:?}");
    let (lost, syncs) = result.unwrap_or_default();
    assert!(syncs > 0, "sym reconcile makes no sync");
    assert_eq!(lost, Vec::<usize>::new(), "kills lose the reason, of {syncs} syncs");
}
