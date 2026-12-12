//! Behavioral integration tests bound 1:1 to `spec/features/scheduler.feature`.

#![forbid(unsafe_code)]

use std::error::Error;

use symbiote_event_log::CausalDepth;
use symbiote_kernel::{CapabilityId, CreatedJobSummary, INITIAL_REVISION_ID, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_scheduler::{
    CapabilityPriorityRanker, Capacity, CausalFifoRanker, DispositionKind, rank_created_jobs,
};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

fn summary(job_id: u64, capability: u16, depth: u32) -> TestResult<CreatedJobSummary> {
    Ok(CreatedJobSummary {
        job_id: JobId::try_new(job_id)?,
        scope: ROOT_SCOPE_ID,
        revision: INITIAL_REVISION_ID,
        transition: TransitionId::const_new::<1>(),
        capability: CapabilityId::try_new(capability)?,
        causal_depth: CausalDepth::try_new(depth)?,
    })
}

/// Scenario `@SCHED-01`: `Capacity` enforces positive bounds and `DispositionKind` defines strict priority order.
#[test]
fn sched_01_capacity_bounds_and_disposition_kind_priority() -> TestResult {
    assert!(Capacity::try_new(0).is_err());
    assert!(Capacity::try_new(1025).is_err());
    assert_eq!(Capacity::try_new(1)?.as_usize(), 1);
    assert_eq!(Capacity::try_new(1024)?.as_usize(), 1024);

    assert_eq!(
        DispositionKind::members(),
        &[
            DispositionKind::Selected,
            DispositionKind::Blocked,
            DispositionKind::Stuck,
            DispositionKind::Waiting,
        ]
    );
    assert!(DispositionKind::Selected < DispositionKind::Blocked);
    assert!(DispositionKind::Blocked < DispositionKind::Stuck);
    assert!(DispositionKind::Stuck < DispositionKind::Waiting);
    Ok(())
}

/// Scenario `@SCHED-02`: `rank_created_jobs` orders `Created` `Job`s deterministically under built-in `Ranker`s.
#[test]
fn sched_02_rank_created_jobs_deterministic_and_permutation_invariant() -> TestResult {
    let j1 = summary(9, 4, 2)?;
    let j2 = summary(3, 2, 1)?;
    let j3 = summary(1, 8, 1)?;
    let j4 = summary(5, 2, 2)?;
    let j5 = summary(2, 2, 2)?;

    let forward = [j1, j2, j3, j4, j5];
    let reversed = [j5, j4, j3, j2, j1];
    let scrambled = [j4, j1, j5, j3, j2];

    let expected_fifo = vec![j3.job_id, j2.job_id, j5.job_id, j4.job_id, j1.job_id];
    assert_eq!(rank_created_jobs(&forward, &CausalFifoRanker), expected_fifo);
    assert_eq!(rank_created_jobs(&reversed, &CausalFifoRanker), expected_fifo);
    assert_eq!(rank_created_jobs(&scrambled, &CausalFifoRanker), expected_fifo);

    let expected_cap = vec![j2.job_id, j5.job_id, j4.job_id, j1.job_id, j3.job_id];
    assert_eq!(rank_created_jobs(&forward, &CapabilityPriorityRanker), expected_cap);
    assert_eq!(rank_created_jobs(&reversed, &CapabilityPriorityRanker), expected_cap);
    assert_eq!(rank_created_jobs(&scrambled, &CapabilityPriorityRanker), expected_cap);
    Ok(())
}
