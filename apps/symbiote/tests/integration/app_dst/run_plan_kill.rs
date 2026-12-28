//! `run-plan` that is killed at one of its syncs, and then resumed until its plan is done.
//!
//! What it wrote before the kill stays, as after the end of a process. All tasks work in a Git
//! repository, so `sym status` must show the start and the end commit of each job that succeeded.

use core::cell::Cell;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::rc::Rc;
use std::thread::{self, ScopedJoinHandle};

use symbiote::WorktreeCommitProvenance;
use symbiote_kernel::JobPhase;
use symbiote_runtime::sync_probe::with_sync;
use symbiote_sim::{run_until_simulated_crash, simulate_crash};

use super::reconcile_kill::jobs_of;
use super::resume_settings::{Session, Settings};
use super::state_damage::{Resume, new_session, reconcile, resume};
use super::{ScratchDir, build_seeded_plan};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
/// More syncs than one run of the plan makes.
const MAX_SYNCS: usize = 400;
const THREADS: usize = 4;

/// A session whose tasks work in a Git repository.
fn session_in_a_repository() -> Result<(ScratchDir, Session), String> {
    let scratch = ScratchDir::new("run-plan-kill")?;
    let git = scratch.path().join(".git");
    fs::create_dir(&git)
        .and_then(|()| fs::write(git.join("HEAD"), COMMIT))
        .map_err(|e| format!("repository: {e}"))?;
    let session = new_session(&scratch, build_seeded_plan(1, false))?;
    Ok((scratch, session))
}

/// Run the plan, and kill it at the sync number `at`. Tells if it came that far.
fn run_killed_at(session: &mut Session, at: usize) -> Result<bool, String> {
    let count = Cell::new(0);
    let hook = move |_: &File| {
        if count.replace(count.get() + 1) == at {
            simulate_crash();
        }
        Ok(())
    };
    let run = || session.run(&Settings::new(), false, usize::MAX);
    // `Session::run` gives `None` for the kill itself.
    match run_until_simulated_crash(|| with_sync(Rc::new(hook), run)) {
        Ok(Ok(Some(Ok(_)))) => Ok(false),
        Ok(Ok(None)) | Err(_) => Ok(true),
        Ok(other) => Err(format!("run-plan without a kill: {:?}", other.map(|_| ()))),
    }
}

/// Resume until the plan is done, with a reconcile when it asks for one.
fn finish(session: &mut Session) -> Result<(), String> {
    for _ in 0..4 {
        match resume(session, &Settings::new())? {
            Resume::Completed { .. } => return Ok(()),
            Resume::Stopped => {
                let _done = reconcile(session, &session.state_dir)?;
            }
            Resume::Refused => {
                // Nothing was started yet, so that a fresh run is the right one.
                let _fresh = session.run(&Settings::new(), false, usize::MAX)?;
            }
        }
    }
    Err("the plan did not end".to_owned())
}

/// The syncs at which a kill loses the end commit of a job, and the number of all syncs.
///
/// Each thread takes the kills of its own share.
fn kills_that_lose_the_end_commit() -> Result<(BTreeSet<usize>, usize), String> {
    let shares = thread::scope(|scope| {
        let threads: Vec<_> =
            (0..THREADS).map(|first| scope.spawn(move || kills_of_one_share(first))).collect();
        threads.into_iter().map(ScopedJoinHandle::join).collect::<Vec<_>>()
    });
    let mut all = (BTreeSet::new(), usize::MAX);
    for share in shares {
        let (lost, syncs) = share.map_err(|_| "a thread panicked")??;
        all.0.extend(lost);
        all.1 = all.1.min(syncs);
    }
    Ok(all)
}

/// The kills at the sync `first` and each one [`THREADS`] further after it.
fn kills_of_one_share(first: usize) -> Result<(BTreeSet<usize>, usize), String> {
    let mut lost = BTreeSet::new();
    for at in (first..MAX_SYNCS).step_by(THREADS) {
        let (_scratch, mut session) = session_in_a_repository()?;
        let killed = run_killed_at(&mut session, at)?;
        if killed {
            // The disk keeps its power, so that these syncs need not reach it.
            with_sync(Rc::new(|_: &File| Ok(())), || finish(&mut session))
                .map_err(|e| format!("kill {at}: {e}"))?;
        }
        for job in jobs_of(&session.state_dir)? {
            let is_whole = matches!(
                &job.worktree_commits,
                WorktreeCommitProvenance::Resolved { span, .. } if span.is_complete()
            );
            if job.phase == JobPhase::Succeeded && !is_whole {
                let _new = lost.insert(at);
            }
        }
        if !killed {
            return Ok((lost, at));
        }
    }
    Err("run-plan makes too many syncs".to_owned())
}

/// Known flaw: `T-BUG-KILLED-RUN-PLAN-LOSES-END-COMMIT`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "kills lose the end commit")]
fn a_killed_run_plan_does_not_lose_the_end_commit_of_a_job() {
    let result = kills_that_lose_the_end_commit();
    assert!(result.is_ok(), "{result:?}");
    let (lost, syncs) = result.unwrap_or_default();
    assert!(syncs > 0, "run-plan makes no sync");
    assert_eq!(lost, BTreeSet::new(), "kills lose the end commit, of {syncs} syncs");
}
