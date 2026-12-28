//! A process that is killed, and the next one that gets the same process ID.
//!
//! In a container each start of a program often has the same ID. The names of temporary files
//! have the ID and a number that starts at 1 in each process, so the next process asks for the
//! names that the killed one used.

use core::num::NonZeroU32;
use core::sync::atomic::{AtomicU64, Ordering};
use std::fs::{self, File};
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::path::Path;
use std::rc::Rc;

use symbiote_babl_runner::RunnerError;
use symbiote_babl_runner::watch::{persist_pass_output_artifact, watch_artifacts_dir};
use symbiote_kernel::ArtifactDigest;
use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{
    ArtifactStore as _, ArtifactStoreError, FileArtifactStore, ManualTempIdPort,
};
use symbiote_sim::SimError;

use crate::runner_contract::{Scratch, check, fail};

const OUTPUT: &[u8] = b"the output of a job\n";

/// The names that a new process with the ID 7 gives. Only its nonce is its own.
fn new_process(dir: &Path) -> ManualTempIdPort {
    static STARTS: AtomicU64 = AtomicU64::new(1);
    let nonce = STARTS.fetch_add(1, Ordering::Relaxed) << 32;
    ManualTempIdPort::new(dir, NonZeroU32::MIN.saturating_add(6)).with_nonce_base(nonce)
}

/// Run `work`, and kill it at its first sync. Nothing after that point runs.
fn kill_at_first_sync<T>(work: impl FnOnce() -> T) -> Result<(), SimError> {
    let kill = |_: &File| -> io::Result<()> { resume_unwind(Box::new("killed")) };
    let ended = with_sync(Rc::new(kill), || catch_unwind(AssertUnwindSafe(work)).is_ok());
    check(!ended, "reused_id_work_without_a_sync")
}

/// The kill left its temporary file in `dir`, and nothing else.
fn check_one_file(dir: &Path) -> Result<(), SimError> {
    let count = fs::read_dir(dir).map_or(0, Iterator::count);
    check(count == 1, "reused_id_files_after_the_kill")
}

fn scratch() -> Result<Scratch, SimError> {
    Scratch::new().ok_or_else(|| fail("reused_id_fixture"))
}

/// What the artifact store of the next process says to the same artifact.
fn put_after_kill() -> Result<Result<ArtifactDigest, ArtifactStoreError>, SimError> {
    let root = scratch()?;
    let dir = root.path().join("artifacts");
    let open = || {
        FileArtifactStore::open_with_temp_id(&dir, new_process(&dir))
            .map_err(|_| fail("reused_id_store_does_not_open"))
    };
    let mut store = open()?;
    kill_at_first_sync(|| store.put(OUTPUT).is_ok())?;
    check_one_file(&dir)?;
    Ok(open()?.put(OUTPUT))
}

/// What the next watch says to the same output of a pass.
fn watch_after_kill() -> Result<Result<ArtifactDigest, RunnerError>, SimError> {
    let root = scratch()?;
    let log = root.path().join("signals.jsonl");
    let persist = || persist_pass_output_artifact(&log, &new_process(root.path()), OUTPUT);
    kill_at_first_sync(persist)?;
    check_one_file(&watch_artifacts_dir(&log))?;
    Ok(persist())
}

/// Known flaw: `T-BUG-REUSED-PROCESS-ID-BLOCKS-WRITES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the next process cannot store the artifact")]
fn an_artifact_is_stored_after_a_kill_when_the_process_id_is_the_same() {
    let stored = put_after_kill();
    assert!(stored.is_ok(), "fixture: {stored:?}");
    assert!(matches!(stored, Ok(Ok(_))), "the next process cannot store the artifact: {stored:?}");
}

/// Known flaw: `T-BUG-REUSED-PROCESS-ID-BLOCKS-WRITES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the next watch cannot store the output")]
fn a_watch_stores_an_output_after_a_kill_when_the_process_id_is_the_same() {
    let stored = watch_after_kill();
    assert!(stored.is_ok(), "fixture: {stored:?}");
    assert!(matches!(stored, Ok(Ok(_))), "the next watch cannot store the output: {stored:?}");
}
