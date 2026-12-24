//! Differential check between the kernel's cached token-lineage join path and
//! direct context-store lineage recomputation over an identical `ContextStore`.

use std::collections::BTreeSet;

use symbiote_context::ContextStore;
use symbiote_kernel::{ExecutionState, Fact, JobId};
use symbiote_sim::{OracleError, SimError};

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

/// Build an independent `ContextStore` holding the exact same contexts under identical IDs.
pub(super) fn same_contexts(
    contexts: &ContextStore<String>,
) -> Result<ContextStore<String>, SimError> {
    let mut copy = ContextStore::new();
    for (id, context) in contexts.entries() {
        if copy.intern(context) != Ok(id) {
            return Err(fail("kernel_join_copy"));
        }
    }
    Ok(copy)
}

fn jobs_of(state: &ExecutionState) -> BTreeSet<JobId> {
    let mut jobs = BTreeSet::new();
    for event in state.view().event_log().accepted() {
        if let Fact::JobCreated { job, .. } | Fact::JobRetried { replacement: job, .. } =
            event.payload()
        {
            let _inserted = jobs.insert(*job);
        }
    }
    jobs
}

/// Verify that cached-lineage and fresh-store derivation agree on every job input
/// and every ready composite entry input (including exact error parity).
pub(super) fn check_join_paths(
    state: &ExecutionState,
    jobs: &[JobId],
    contexts: &ContextStore<String>,
    copy: &ContextStore<String>,
) -> Result<(), SimError> {
    let mut all = jobs_of(state);
    all.extend(jobs);
    for job in all {
        let here = state.derive_effective_input(job, contexts);
        if here != state.derive_effective_input(job, copy) {
            return Err(fail("kernel_join_job_input"));
        }
    }
    let view = state.view();
    for ready in view.ready_composite_entries() {
        let here = view.derive_composite_entry_input(&ready, contexts).map(|input| input.context);
        let there = view.derive_composite_entry_input(&ready, copy).map(|input| input.context);
        if here != there {
            return Err(fail("kernel_join_composite_input"));
        }
    }
    Ok(())
}
