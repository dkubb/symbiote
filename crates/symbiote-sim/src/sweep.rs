//! Continuous multi-scenario DST sweep aggregating all simulation worlds and invariant oracles.

use crate::deep_hierarchy::{DeepHierarchyScenario, EXPECTED_DEEP_HIERARCHY_CONTEXT};
use crate::fault::FaultProfile;
use crate::guarded_branching::{
    BranchSelection, EXPECTED_GUARDED_CONTEXT, GuardedBranchingScenario, GuardedOutcome,
    TAG_CONTROL_DENY, TAG_PATH_UNMATCHED,
};
use crate::oracle::OracleError;
use crate::rng::SimSeed;
use crate::scenario::{
    DemoScenario, EXPECTED_DEMO_CONTEXT, SimError, run_concurrent_splice_overflow_with_trials,
};
use crate::scheduler_stress::{EXPECTED_SCHEDULER_CONTEXT, SchedulerStressScenario};

#[cfg(feature = "adapters")]
use crate::adapter_chaos::{
    EXPECTED_ADAPTER_CONTEXT, run_artifact_store_chaos, run_cli_adapter_chaos,
    run_llm_adapter_chaos,
};

/// Aggregate deterministic metrics collected across a multi-scenario chaos sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuousSweepMetrics {
    /// Starting seed for the consecutive sweep range.
    pub start_seed: SimSeed,
    /// Number of consecutive seeds executed per scenario track.
    pub seed_count: u64,
    /// Number of randomized causal linearizations checked per session.
    pub confluence_trials_per_run: usize,
    /// Total live `Coordinator` `Session`s executed across all scenarios and policies.
    pub total_sessions: usize,
    /// Total [`symbiote_runtime::Coordinator::tick`] calls executed.
    pub total_ticks: usize,
    /// Total mid-flight `Coordinator` crashes recovered via `Coordinator::recover`.
    pub total_crashes_recovered: usize,
    /// Total transient `EventLogStore` persistence faults recovered with intact store parity.
    pub total_store_faults_recovered: usize,
    /// Total dynamic `SpliceAdmitted` facts committed.
    pub total_splices_admitted: usize,
    /// Total inadmissible `SpliceRejected` facts recorded.
    pub total_splices_rejected: usize,
    /// Total `JobRetried` facts executed after accepted `RetrySafetyEvidence`.
    pub total_retries_executed: usize,
    /// Total cooperative cancellation races initiated.
    pub total_cancel_races: usize,
    /// Total deliberate unmatched `GuardTag` runs cleanly diagnosed as `TickOutcome::Stuck`.
    pub total_stuck_diagnosed: usize,
    /// Total `TickOutcome::Blocked` scheduler saturation ticks observed.
    pub total_blocked_ticks: usize,
    /// Total `FailureKind::ValidationRejected` adapter failures observed.
    pub total_adapter_validation_failures: usize,
    /// Total `FailureKind::CapabilityError` adapter failures observed.
    pub total_adapter_capability_failures: usize,
    /// Total `FailureKind::TimedOut` adapter failures observed.
    pub total_adapter_timeout_failures: usize,
    /// Total pre-execution adapter `JobCancelled` completions observed.
    pub total_adapter_cancelled_jobs: usize,
    /// Total `ArtifactStore` availability fault lookups verified across all five modes.
    pub total_artifact_faults_verified: usize,
    /// Total randomized Kahn causal linearizations verified by `verify_replay_confluence`.
    pub total_confluence_trials_passed: usize,
}

impl ContinuousSweepMetrics {
    const fn empty(start_seed: SimSeed, seed_count: u64, confluence_trials_per_run: usize) -> Self {
        Self {
            start_seed,
            seed_count,
            confluence_trials_per_run,
            total_sessions: 0,
            total_ticks: 0,
            total_crashes_recovered: 0,
            total_store_faults_recovered: 0,
            total_splices_admitted: 0,
            total_splices_rejected: 0,
            total_retries_executed: 0,
            total_cancel_races: 0,
            total_stuck_diagnosed: 0,
            total_blocked_ticks: 0,
            total_adapter_validation_failures: 0,
            total_adapter_capability_failures: 0,
            total_adapter_timeout_failures: 0,
            total_adapter_cancelled_jobs: 0,
            total_artifact_faults_verified: 0,
            total_confluence_trials_passed: 0,
        }
    }
}

/// Execute every DST scenario across `seed_count` consecutive seeds starting at `start_seed`.
///
/// Covers `DemoScenario`, `DeepHierarchyScenario`, `GuardedBranchingScenario`,
/// `SchedulerStressScenario` (all six capacity/ranker combinations), and (when
/// `adapters` is enabled) `ArtifactStore`, `CliWorkerPort` (`agy` and `codex`),
/// and `OpenResponsesWorkerPort` chaos worlds.
///
/// # Errors
///
/// Returns the first [`SimError`] encountered on any seed or scenario invariant check.
pub fn run_continuous_sweep(
    start_seed: u64,
    seed_count: u64,
    confluence_trials: usize,
    profile: FaultProfile,
) -> Result<ContinuousSweepMetrics, SimError> {
    let demo = DemoScenario::new().with_confluence_trials(confluence_trials);
    let deep = DeepHierarchyScenario::new().with_confluence_trials(confluence_trials);
    let guarded = GuardedBranchingScenario::new().with_confluence_trials(confluence_trials);
    let sched = SchedulerStressScenario::new().with_confluence_trials(confluence_trials);

    let expected_demo: Vec<String> =
        EXPECTED_DEMO_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let expected_deep: Vec<String> =
        EXPECTED_DEEP_HIERARCHY_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let expected_guarded: Vec<String> =
        EXPECTED_GUARDED_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let expected_sched: Vec<String> =
        EXPECTED_SCHEDULER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

    let mut metrics =
        ContinuousSweepMetrics::empty(SimSeed(start_seed), seed_count, confluence_trials);

    for offset in 0..seed_count {
        let raw_seed = start_seed.wrapping_add(offset);
        let seed = SimSeed(raw_seed);

        let demo_rep = demo.run(seed, profile)?;
        if demo_rep.final_context_items != expected_demo || demo_rep.splices_admitted != 2 {
            return Err(SimError::Oracle(OracleError::StateMismatch { field: "demo_context" }));
        }
        metrics.total_sessions += 1;
        metrics.total_ticks += demo_rep.ticks;
        metrics.total_crashes_recovered += demo_rep.crashes_recovered;
        metrics.total_store_faults_recovered += demo_rep.store_faults_recovered;
        metrics.total_splices_admitted += demo_rep.splices_admitted;
        metrics.total_splices_rejected += demo_rep.splices_rejected;
        metrics.total_retries_executed += demo_rep.retries_executed;
        metrics.total_cancel_races += demo_rep.cancel_races_tested;
        metrics.total_confluence_trials_passed += demo_rep.confluence_trials_passed;

        let deep_rep = deep.run(seed, profile)?;
        if deep_rep.final_context_items != expected_deep
            || deep_rep.splices_admitted != 2
            || deep_rep.scope_rollup.len() != 5
        {
            return Err(SimError::Oracle(OracleError::StateMismatch { field: "deep_hierarchy" }));
        }
        metrics.total_sessions += 1;
        metrics.total_ticks += deep_rep.ticks;
        metrics.total_crashes_recovered += deep_rep.crashes_recovered;
        metrics.total_store_faults_recovered += deep_rep.store_faults_recovered;
        metrics.total_splices_admitted += deep_rep.splices_admitted;
        metrics.total_splices_rejected += deep_rep.splices_rejected;
        metrics.total_retries_executed += deep_rep.retries_executed;
        metrics.total_cancel_races += deep_rep.cancel_races_tested;
        metrics.total_confluence_trials_passed += deep_rep.confluence_trials_passed;

        let overflow_rep =
            run_concurrent_splice_overflow_with_trials(raw_seed, profile, confluence_trials)?;
        if overflow_rep.splices_admitted != 1 || overflow_rep.splices_rejected != 1 {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "concurrent_splice_overflow",
            }));
        }
        metrics.total_sessions += 1;
        metrics.total_ticks += overflow_rep.ticks;
        metrics.total_crashes_recovered += overflow_rep.crashes_recovered;
        metrics.total_store_faults_recovered += overflow_rep.store_faults_recovered;
        metrics.total_splices_admitted += overflow_rep.splices_admitted;
        metrics.total_splices_rejected += overflow_rep.splices_rejected;
        metrics.total_retries_executed += overflow_rep.retries_executed;
        metrics.total_cancel_races += overflow_rep.cancel_races_tested;
        metrics.total_confluence_trials_passed += overflow_rep.confluence_trials_passed;

        let guard_rep = guarded.run(seed, profile)?;
        verify_guarded_report(&guard_rep, &expected_guarded)?;
        metrics.total_sessions += 1;
        metrics.total_ticks += guard_rep.ticks;
        metrics.total_crashes_recovered += guard_rep.crashes_recovered;
        metrics.total_store_faults_recovered += guard_rep.store_faults_recovered;
        metrics.total_confluence_trials_passed += guard_rep.confluence_trials_passed;
        if matches!(guard_rep.outcome, GuardedOutcome::Stuck { .. }) {
            metrics.total_stuck_diagnosed += 1;
        }

        let diff_rep = sched.run_differential(seed, profile)?;
        for run in &diff_rep.runs {
            if run.final_context_items != expected_sched
                || run.max_admitted_observed > run.capacity.as_usize()
            {
                return Err(SimError::Oracle(OracleError::StateMismatch {
                    field: "scheduler_stress",
                }));
            }
            metrics.total_sessions += 1;
            metrics.total_ticks += run.ticks;
            metrics.total_blocked_ticks += run.blocked_ticks;
            metrics.total_crashes_recovered += run.crashes_recovered;
            metrics.total_store_faults_recovered += run.store_faults_recovered;
            metrics.total_confluence_trials_passed += run.confluence_trials_passed;
        }

        #[cfg(feature = "adapters")]
        run_adapter_tracks(raw_seed, profile, &mut metrics)?;
    }

    Ok(metrics)
}

fn verify_guarded_report(
    rep: &crate::guarded_branching::GuardedBranchReport,
    expected_context: &[String],
) -> Result<(), SimError> {
    match (&rep.selection, &rep.outcome) {
        (
            BranchSelection::Alpha | BranchSelection::Beta | BranchSelection::Gamma,
            GuardedOutcome::Completed { executed_branches, final_context_items },
        ) if final_context_items == expected_context
            && rep
                .selection
                .expected_branch_capability()
                .is_some_and(|c| executed_branches == &[c]) =>
        {
            Ok(())
        }
        (BranchSelection::UnmatchedRouter, GuardedOutcome::Stuck { unmatched })
            if unmatched.len() == 1 && *unmatched[0].token.tag() == TAG_PATH_UNMATCHED =>
        {
            Ok(())
        }
        (BranchSelection::UnmatchedControl, GuardedOutcome::Stuck { unmatched })
            if unmatched.len() == 1 && *unmatched[0].token.tag() == TAG_CONTROL_DENY =>
        {
            Ok(())
        }
        _ => Err(SimError::Oracle(OracleError::StateMismatch { field: "guarded_branching" })),
    }
}

#[cfg(feature = "adapters")]
fn run_adapter_tracks(
    raw_seed: u64,
    profile: FaultProfile,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    use symbiote_adapter_cli::CliProviderKind;

    let expected_adapter: Vec<String> =
        EXPECTED_ADAPTER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

    let art = run_artifact_store_chaos(raw_seed)?;
    metrics.total_artifact_faults_verified += art.available_hits
        + art.transient_faults
        + art.missing_faults
        + art.invalid_faults
        + art.redacted_faults
        + art.oversized_rejections;

    for provider in [CliProviderKind::Agy, CliProviderKind::Codex] {
        let cli_rep = run_cli_adapter_chaos(raw_seed, provider, profile)?;
        if cli_rep.final_context_items != expected_adapter || cli_rep.splices_admitted != 1 {
            return Err(SimError::Oracle(OracleError::StateMismatch { field: "cli_adapter" }));
        }
        record_adapter_metrics(&cli_rep, metrics);
    }

    let llm_rep = run_llm_adapter_chaos(raw_seed, profile)?;
    if llm_rep.final_context_items != expected_adapter || llm_rep.splices_admitted != 1 {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "llm_adapter" }));
    }
    record_adapter_metrics(&llm_rep, metrics);
    Ok(())
}

#[cfg(feature = "adapters")]
const fn record_adapter_metrics(
    rep: &crate::adapter_chaos::AdapterChaosReport,
    metrics: &mut ContinuousSweepMetrics,
) {
    metrics.total_sessions += 1;
    metrics.total_ticks += rep.ticks;
    metrics.total_blocked_ticks += rep.blocked_ticks;
    metrics.total_crashes_recovered += rep.crashes_recovered;
    metrics.total_store_faults_recovered += rep.store_faults_recovered;
    metrics.total_splices_admitted += rep.splices_admitted;
    metrics.total_adapter_validation_failures += rep.validation_failures;
    metrics.total_adapter_capability_failures += rep.capability_failures;
    metrics.total_adapter_timeout_failures += rep.timeout_failures;
    metrics.total_adapter_cancelled_jobs += rep.cancelled_jobs;
    metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
}

#[cfg(test)]
mod tests {
    use super::run_continuous_sweep;
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    mod run_continuous_sweep {
        use super::*;

        #[test]
        fn fast_multi_scenario_chaos_sweep_exercises_every_world_and_fault_class() {
            let result = run_continuous_sweep(1, 10, 4, FaultProfile::chaos());
            assert_eq!(
                result.map(|m| {
                    assert_eq!(m.start_seed, SimSeed(1));
                    assert_eq!(m.seed_count, 10);
                    assert_eq!(m.confluence_trials_per_run, 4);
                    // Per seed: 1 demo + 1 deep + 1 overflow + 1 guarded + 6 scheduler + 3 adapters = 13 sessions.
                    assert_eq!(m.total_sessions, 130);
                    assert!(m.total_ticks > 1000);
                    assert!(m.total_crashes_recovered > 0);
                    assert!(m.total_store_faults_recovered > 0);
                    assert_eq!(m.total_splices_admitted, 80);
                    assert!(m.total_splices_rejected >= 10);
                    assert!(m.total_retries_executed > 0);
                    assert!(m.total_cancel_races > 0);
                    assert_eq!(m.total_stuck_diagnosed, 4);
                    assert!(m.total_blocked_ticks > 0);
                    assert!(m.total_adapter_validation_failures > 0);
                    assert!(m.total_adapter_capability_failures > 0);
                    assert!(m.total_adapter_timeout_failures > 0);
                    assert!(m.total_adapter_cancelled_jobs > 0);
                    assert_eq!(m.total_artifact_faults_verified, 500);
                    assert!(m.total_confluence_trials_passed >= 520);
                }),
                Ok(())
            );
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::run_continuous_sweep;
    use crate::fault::FaultProfile;

    mod run_continuous_sweep {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn reproduces_identical_metrics_for_any_start_seed(seed in any::<u64>()) {
                let first = run_continuous_sweep(seed, 2, 2, FaultProfile::chaos());
                let second = run_continuous_sweep(seed, 2, 2, FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
            }
        }
    }
}
