//! Continuous multi-scenario DST sweep aggregating all simulation worlds and invariant oracles.

use symbiote_context::MAX_CONTEXT_ITEMS;
use symbiote_petri::MAX_TRANSITIONS;

use crate::boundary_chaos::{
    BoundaryCompositeOverflowScenario, BoundaryContextJoinScenario,
    BoundaryLoopAndRetryChaosScenario, BoundarySpliceRaceScenario,
    EXPECTED_COMPOSITE_OVERFLOW_CONTEXT, SpliceCeilingKind,
};
use crate::deep_hierarchy::{DeepHierarchyScenario, EXPECTED_DEEP_HIERARCHY_CONTEXT};
use crate::fault::FaultProfile;
use crate::generator::run_generated_workflow_chaos;
use crate::guarded_branching::{
    BranchSelection, EXPECTED_GUARDED_CONTEXT, GuardedBranchingScenario, GuardedOutcome,
    TAG_CONTROL_DENY, TAG_PATH_UNMATCHED,
};
use crate::nested_terminal_chaos::{EXPECTED_NESTED_TERMINAL_CONTEXT, NestedTerminalChaosScenario};
use crate::oracle::OracleError;
use crate::plan_chaos::run_plan_to_petri_chaos;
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
#[cfg(feature = "adapters")]
use crate::concurrent_adapter_chaos::{
    EXPECTED_CONCURRENT_CONTEXT, run_concurrent_cli_adapter_chaos, run_concurrent_llm_adapter_chaos,
};
#[cfg(feature = "file-store")]
use crate::file_store_chaos::run_file_store_chaos;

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
    /// Total inadmissible `CompositeEntryRejected` facts recorded.
    pub total_composite_entry_rejections: usize,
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
    /// Total protocol-hostile or stale worker reports refused via `ReportRefused` in generated worlds.
    pub total_reports_refused: usize,
    /// Total parametric generated worlds verified for differential `(Capacity, Ranker)` equivalence.
    pub total_generated_differential_verified: usize,
    /// Total randomized `TaskGraph` plans compiled and verified across differential capacities.
    pub total_plans_verified: usize,
    /// Total durable on-disk `SessionPersistence` chaos runs verified against in-memory parity.
    pub total_file_store_runs_verified: usize,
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
            total_composite_entry_rejections: 0,
            total_retries_executed: 0,
            total_cancel_races: 0,
            total_stuck_diagnosed: 0,
            total_blocked_ticks: 0,
            total_adapter_validation_failures: 0,
            total_adapter_capability_failures: 0,
            total_adapter_timeout_failures: 0,
            total_adapter_cancelled_jobs: 0,
            total_artifact_faults_verified: 0,
            total_reports_refused: 0,
            total_generated_differential_verified: 0,
            total_plans_verified: 0,
            total_file_store_runs_verified: 0,
            total_confluence_trials_passed: 0,
        }
    }
}

/// Execute every DST scenario across `seed_count` consecutive seeds starting at `start_seed`.
///
/// Covers `DemoScenario`, `DeepHierarchyScenario`, concurrent splice overflow,
/// `GuardedBranchingScenario`, `SchedulerStressScenario` (all six capacity/ranker
/// combinations), `NestedTerminalChaosScenario`, `BoundarySpliceRaceScenario`
/// (`MAX_PLACES` and `MAX_TRANSITIONS`), `BoundaryLoopAndRetryChaosScenario`,
/// `BoundaryContextJoinScenario`, `BoundaryCompositeOverflowScenario`, and (when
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
        record_sim_report(&demo_rep, &mut metrics);

        let deep_rep = deep.run(seed, profile)?;
        if deep_rep.final_context_items != expected_deep
            || deep_rep.splices_admitted != 2
            || deep_rep.scope_rollup.len() != 5
        {
            return Err(SimError::Oracle(OracleError::StateMismatch { field: "deep_hierarchy" }));
        }
        record_sim_report(&deep_rep, &mut metrics);

        let overflow_rep =
            run_concurrent_splice_overflow_with_trials(raw_seed, profile, confluence_trials)?;
        if overflow_rep.splices_admitted != 1 || overflow_rep.splices_rejected != 1 {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "concurrent_splice_overflow",
            }));
        }
        record_sim_report(&overflow_rep, &mut metrics);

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

        run_expanded_chaos_tracks(seed, confluence_trials, profile, &mut metrics)?;

        #[cfg(feature = "file-store")]
        if offset.is_multiple_of(10) {
            run_file_store_track(raw_seed, profile, &mut metrics)?;
        }

        #[cfg(feature = "adapters")]
        run_adapter_tracks(raw_seed, profile, &mut metrics)?;
    }

    Ok(metrics)
}

const fn record_sim_report(rep: &crate::scenario::SimReport, metrics: &mut ContinuousSweepMetrics) {
    metrics.total_sessions += 1;
    metrics.total_ticks += rep.ticks;
    metrics.total_crashes_recovered += rep.crashes_recovered;
    metrics.total_store_faults_recovered += rep.store_faults_recovered;
    metrics.total_splices_admitted += rep.splices_admitted;
    metrics.total_splices_rejected += rep.splices_rejected;
    metrics.total_retries_executed += rep.retries_executed;
    metrics.total_cancel_races += rep.cancel_races_tested;
    metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
}

fn run_expanded_chaos_tracks(
    seed: SimSeed,
    confluence_trials: usize,
    profile: FaultProfile,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    let expected_nt: Vec<String> =
        EXPECTED_NESTED_TERMINAL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let expected_ovf: Vec<String> =
        EXPECTED_COMPOSITE_OVERFLOW_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

    let nt_rep = NestedTerminalChaosScenario::new()
        .with_confluence_trials(confluence_trials)
        .run(seed, profile)?;
    if nt_rep.final_context_items != expected_nt
        || nt_rep.splices_admitted != 4
        || nt_rep.scope_rollup.len() != 6
    {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "nested_terminal_chaos",
        }));
    }
    metrics.total_sessions += 1;
    metrics.total_ticks += nt_rep.ticks;
    metrics.total_crashes_recovered += nt_rep.crashes_recovered;
    metrics.total_store_faults_recovered += nt_rep.store_faults_recovered;
    metrics.total_splices_admitted += nt_rep.splices_admitted;
    metrics.total_splices_rejected += nt_rep.splices_rejected;
    metrics.total_retries_executed += nt_rep.retries_executed;
    metrics.total_cancel_races += nt_rep.cancel_races_tested;
    metrics.total_confluence_trials_passed += nt_rep.confluence_trials_passed;

    let splice = BoundarySpliceRaceScenario::new().with_confluence_trials(confluence_trials);
    for ceiling in [SpliceCeilingKind::MaxPlaces, SpliceCeilingKind::MaxTransitions] {
        let sp_rep = splice.run(ceiling, seed, profile)?;
        if sp_rep.splices_admitted != 2
            || sp_rep.splices_rejected != 1
            || (ceiling == SpliceCeilingKind::MaxTransitions
                && sp_rep.final_transition_count != MAX_TRANSITIONS)
        {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "boundary_splice_race",
            }));
        }
        metrics.total_sessions += 1;
        metrics.total_ticks += sp_rep.ticks;
        metrics.total_crashes_recovered += sp_rep.crashes_recovered;
        metrics.total_store_faults_recovered += sp_rep.store_faults_recovered;
        metrics.total_splices_admitted += sp_rep.splices_admitted;
        metrics.total_splices_rejected += sp_rep.splices_rejected;
        metrics.total_confluence_trials_passed += sp_rep.confluence_trials_passed;
    }

    let loop_rep = BoundaryLoopAndRetryChaosScenario::new()
        .with_confluence_trials(confluence_trials)
        .run(seed, profile)?;
    if loop_rep.loop_iterations != 4
        || loop_rep.splices_admitted != 4
        || !loop_rep.cancel_observed_timeout_verified
    {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "boundary_loop_retry" }));
    }
    metrics.total_sessions += 1;
    metrics.total_ticks += loop_rep.ticks;
    metrics.total_crashes_recovered += loop_rep.crashes_recovered;
    metrics.total_store_faults_recovered += loop_rep.store_faults_recovered;
    metrics.total_splices_admitted += loop_rep.splices_admitted;
    metrics.total_retries_executed += loop_rep.retries_executed;
    metrics.total_confluence_trials_passed += loop_rep.confluence_trials_passed;

    let ctx_rep = BoundaryContextJoinScenario::new()
        .with_confluence_trials(confluence_trials)
        .run(seed, profile)?;
    if ctx_rep.final_context_len != MAX_CONTEXT_ITEMS {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "boundary_context_join",
        }));
    }
    metrics.total_sessions += 1;
    metrics.total_ticks += ctx_rep.ticks;
    metrics.total_crashes_recovered += ctx_rep.crashes_recovered;
    metrics.total_store_faults_recovered += ctx_rep.store_faults_recovered;
    metrics.total_confluence_trials_passed += ctx_rep.confluence_trials_passed;

    let ovf_rep = BoundaryCompositeOverflowScenario::new()
        .with_confluence_trials(confluence_trials)
        .run(seed, profile)?;
    if ovf_rep.composite_entry_rejections != 2
        || ovf_rep.atomic_join_overflow_rejections != 1
        || ovf_rep.splices_admitted != 2
        || ovf_rep.final_context_items != expected_ovf
    {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "boundary_composite_overflow",
        }));
    }
    metrics.total_sessions += 1;
    metrics.total_ticks += ovf_rep.ticks;
    metrics.total_crashes_recovered += ovf_rep.crashes_recovered;
    metrics.total_store_faults_recovered += ovf_rep.store_faults_recovered;
    metrics.total_splices_admitted += ovf_rep.splices_admitted;
    metrics.total_composite_entry_rejections += ovf_rep.composite_entry_rejections;
    metrics.total_confluence_trials_passed += ovf_rep.confluence_trials_passed;
    run_generated_chaos_track(seed, metrics)
}

fn run_generated_chaos_track(
    seed: SimSeed,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    let gen_rep = run_generated_workflow_chaos(seed.as_u64())?;
    if !gen_rep.differential_policy_verified {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "generated_workflow_chaos",
        }));
    }
    // Counts both the chaos session and the clean differential reference session.
    metrics.total_sessions += 2;
    metrics.total_ticks += gen_rep.ticks;
    metrics.total_crashes_recovered += gen_rep.crashes_recovered;
    metrics.total_store_faults_recovered += gen_rep.store_faults_recovered;
    metrics.total_splices_admitted += gen_rep.splices_admitted;
    metrics.total_splices_rejected += gen_rep.splices_rejected;
    metrics.total_composite_entry_rejections += gen_rep.composite_entry_rejections;
    metrics.total_reports_refused += gen_rep.reports_refused;
    metrics.total_generated_differential_verified += 1;
    metrics.total_confluence_trials_passed += gen_rep.confluence_trials_passed;

    let plan_rep = run_plan_to_petri_chaos(seed.as_u64())?;
    if !plan_rep.differential_capacity_verified {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "plan_to_petri_chaos" }));
    }
    metrics.total_sessions += 2;
    metrics.total_ticks += plan_rep.ticks;
    metrics.total_crashes_recovered += plan_rep.crashes_recovered;
    metrics.total_store_faults_recovered += plan_rep.store_faults_recovered;
    metrics.total_reports_refused += plan_rep.reports_refused;
    metrics.total_plans_verified += 1;
    metrics.total_confluence_trials_passed += plan_rep.confluence_trials_passed;
    Ok(())
}

#[cfg(feature = "file-store")]
fn run_file_store_track(
    raw_seed: u64,
    profile: FaultProfile,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    let fs_rep = run_file_store_chaos(raw_seed, profile)?;
    if !fs_rep.in_memory_parity_verified || !fs_rep.contexts_snapshot_round_trip_verified {
        return Err(SimError::Oracle(OracleError::StateMismatch { field: "file_store_chaos" }));
    }
    metrics.total_sessions += 2;
    metrics.total_ticks += fs_rep.ticks;
    metrics.total_crashes_recovered += fs_rep.disk_reopens;
    metrics.total_splices_admitted += fs_rep.splices_admitted;
    metrics.total_reports_refused += fs_rep.reports_refused;
    metrics.total_file_store_runs_verified += 1;
    metrics.total_confluence_trials_passed += fs_rep.confluence_trials_passed;
    Ok(())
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

    let expected_conc: Vec<String> =
        EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    for provider in [CliProviderKind::Agy, CliProviderKind::Codex] {
        let conc_cli = run_concurrent_cli_adapter_chaos(raw_seed, provider, profile)?;
        if conc_cli.final_context_items != expected_conc {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "concurrent_cli_adapter",
            }));
        }
        record_concurrent_metrics(&conc_cli, metrics);
    }
    let conc_llm = run_concurrent_llm_adapter_chaos(raw_seed, profile)?;
    if conc_llm.final_context_items != expected_conc {
        return Err(SimError::Oracle(OracleError::StateMismatch {
            field: "concurrent_llm_adapter",
        }));
    }
    record_concurrent_metrics(&conc_llm, metrics);
    Ok(())
}

#[cfg(feature = "adapters")]
const fn record_concurrent_metrics(
    rep: &crate::concurrent_adapter_chaos::ConcurrentAdapterChaosReport,
    metrics: &mut ContinuousSweepMetrics,
) {
    metrics.total_sessions += 1;
    metrics.total_ticks += rep.ticks;
    metrics.total_blocked_ticks += rep.blocked_ticks;
    metrics.total_crashes_recovered += rep.crashes_recovered;
    metrics.total_store_faults_recovered += rep.store_faults_recovered;
    metrics.total_adapter_cancelled_jobs += rep.cancelled_jobs;
    metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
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
                    // Per seed: 21 prior tracks + 2 plan-to-Petri differential + 3 concurrent adapters
                    // = 26 sessions/seed, plus 2 file-store parity sessions on every 10th seed = 262.
                    assert_eq!(m.total_sessions, 262);
                    assert!(m.total_ticks > 1000);
                    assert!(m.total_crashes_recovered > 0);
                    assert!(m.total_store_faults_recovered > 0);
                    assert!(m.total_splices_admitted >= 220);
                    assert!(m.total_splices_rejected >= 30);
                    assert!(m.total_composite_entry_rejections >= 20);
                    assert!(m.total_retries_executed > 0);
                    assert!(m.total_cancel_races > 0);
                    assert_eq!(m.total_stuck_diagnosed, 4);
                    assert!(m.total_blocked_ticks > 0);
                    assert!(m.total_adapter_validation_failures > 0);
                    assert!(m.total_adapter_capability_failures > 0);
                    assert!(m.total_adapter_timeout_failures > 0);
                    assert!(m.total_adapter_cancelled_jobs > 0);
                    assert_eq!(m.total_artifact_faults_verified, 500);
                    assert!(m.total_reports_refused > 0);
                    assert_eq!(m.total_generated_differential_verified, 10);
                    assert_eq!(m.total_plans_verified, 10);
                    assert_eq!(m.total_file_store_runs_verified, 1);
                    assert!(m.total_confluence_trials_passed >= 1300);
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
