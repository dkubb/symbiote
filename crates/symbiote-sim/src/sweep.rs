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
use crate::oracle::{FaultFiredCounts, FaultFiredFloor, OracleError, check_min_faults_fired};
use crate::plan_chaos::run_plan_to_petri_chaos;
use crate::rng::{SimSeed, SimulationSeedTriple};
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
    /// Starting independent 3-seed triple for the sweep range.
    pub start_seed_triple: SimulationSeedTriple,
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
    #[cfg(test)]
    const fn empty(start_seed: SimSeed, seed_count: u64, confluence_trials_per_run: usize) -> Self {
        Self::empty_with_seeds(
            start_seed,
            SimulationSeedTriple::from_single_seed(start_seed.as_u64()),
            seed_count,
            confluence_trials_per_run,
        )
    }

    const fn empty_with_seeds(
        start_seed: SimSeed,
        start_seed_triple: SimulationSeedTriple,
        seed_count: u64,
        confluence_trials_per_run: usize,
    ) -> Self {
        Self {
            start_seed,
            start_seed_triple,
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

fn ensure_sweep_state(condition: bool, field: &'static str) -> Result<(), SimError> {
    if condition { Ok(()) } else { Err(SimError::Oracle(OracleError::StateMismatch { field })) }
}

fn check_and_record_demo(
    rep: &crate::scenario::SimReport,
    expected_demo: &[String],
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(
        rep.final_context_items == expected_demo && rep.splices_admitted == 2,
        "demo_context",
    )
    .map(|()| record_sim_report(rep, metrics))
}

fn check_and_record_deep(
    rep: &crate::scenario::SimReport,
    expected_deep: &[String],
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(
        rep.final_context_items == expected_deep
            && rep.splices_admitted == 2
            && rep.scope_rollup.len() == 5,
        "deep_hierarchy",
    )
    .map(|()| record_sim_report(rep, metrics))
}

fn check_and_record_overflow(
    rep: &crate::scenario::SimReport,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(
        rep.splices_admitted == 1 && rep.splices_rejected == 1,
        "concurrent_splice_overflow",
    )
    .map(|()| record_sim_report(rep, metrics))
}

fn check_and_record_guarded(
    rep: &crate::guarded_branching::GuardedBranchReport,
    expected_guarded: &[String],
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    verify_guarded_report(rep, expected_guarded).map(|()| {
        metrics.total_sessions += 1;
        metrics.total_ticks += rep.ticks;
        metrics.total_crashes_recovered += rep.crashes_recovered;
        metrics.total_store_faults_recovered += rep.store_faults_recovered;
        metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
        if matches!(rep.outcome, GuardedOutcome::Stuck { .. }) {
            metrics.total_stuck_diagnosed += 1;
        }
    })
}

fn check_and_record_scheduler(
    runs: &[crate::scheduler_stress::PolicyRunReport],
    expected_sched: &[String],
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    runs.iter().try_for_each(|run| {
        ensure_sweep_state(
            run.final_context_items == expected_sched
                && run.max_admitted_observed <= run.capacity.as_usize(),
            "scheduler_stress",
        )
        .map(|()| {
            metrics.total_sessions += 1;
            metrics.total_ticks += run.ticks;
            metrics.total_blocked_ticks += run.blocked_ticks;
            metrics.total_crashes_recovered += run.crashes_recovered;
            metrics.total_store_faults_recovered += run.store_faults_recovered;
            metrics.total_confluence_trials_passed += run.confluence_trials_passed;
        })
    })
}

fn check_and_record_nested_terminal(
    rep: &crate::nested_terminal_chaos::NestedTerminalReport,
    expected_nt: &[String],
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(
        rep.final_context_items == expected_nt
            && rep.splices_admitted == 4
            && rep.scope_rollup.len() == 6,
        "nested_terminal_chaos",
    )
    .map(|()| {
        metrics.total_sessions += 1;
        metrics.total_ticks += rep.ticks;
        metrics.total_crashes_recovered += rep.crashes_recovered;
        metrics.total_store_faults_recovered += rep.store_faults_recovered;
        metrics.total_splices_admitted += rep.splices_admitted;
        metrics.total_splices_rejected += rep.splices_rejected;
        metrics.total_retries_executed += rep.retries_executed;
        metrics.total_cancel_races += rep.cancel_races_tested;
        metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
    })
}

fn check_and_record_splice_race(
    ceiling: SpliceCeilingKind,
    rep: &crate::boundary_chaos::SpliceRaceReport,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    let transition_ok = ceiling != SpliceCeilingKind::MaxTransitions
        || rep.final_transition_count == MAX_TRANSITIONS;
    ensure_sweep_state(
        rep.splices_admitted == 2 && rep.splices_rejected == 1 && transition_ok,
        "boundary_splice_race",
    )
    .map(|()| {
        metrics.total_sessions += 1;
        metrics.total_ticks += rep.ticks;
        metrics.total_crashes_recovered += rep.crashes_recovered;
        metrics.total_store_faults_recovered += rep.store_faults_recovered;
        metrics.total_splices_admitted += rep.splices_admitted;
        metrics.total_splices_rejected += rep.splices_rejected;
        metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
    })
}

fn check_and_record_loop_retry(
    rep: &crate::boundary_chaos::LoopRetryChaosReport,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(
        rep.loop_iterations == 4
            && rep.splices_admitted == 4
            && rep.cancel_observed_timeout_verified,
        "boundary_loop_retry",
    )
    .map(|()| {
        metrics.total_sessions += 1;
        metrics.total_ticks += rep.ticks;
        metrics.total_crashes_recovered += rep.crashes_recovered;
        metrics.total_store_faults_recovered += rep.store_faults_recovered;
        metrics.total_splices_admitted += rep.splices_admitted;
        metrics.total_retries_executed += rep.retries_executed;
        metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
    })
}

fn check_and_record_context_join(
    rep: &crate::boundary_chaos::ContextJoinBoundaryReport,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(rep.final_context_len == MAX_CONTEXT_ITEMS, "boundary_context_join").map(
        |()| {
            metrics.total_sessions += 1;
            metrics.total_ticks += rep.ticks;
            metrics.total_crashes_recovered += rep.crashes_recovered;
            metrics.total_store_faults_recovered += rep.store_faults_recovered;
            metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
        },
    )
}

fn check_and_record_composite_overflow(
    rep: &crate::boundary_chaos::CompositeOverflowReport,
    expected_ovf: &[String],
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(
        rep.composite_entry_rejections == 2
            && rep.atomic_join_overflow_rejections == 1
            && rep.splices_admitted == 2
            && rep.final_context_items == expected_ovf,
        "boundary_composite_overflow",
    )
    .map(|()| {
        metrics.total_sessions += 1;
        metrics.total_ticks += rep.ticks;
        metrics.total_crashes_recovered += rep.crashes_recovered;
        metrics.total_store_faults_recovered += rep.store_faults_recovered;
        metrics.total_splices_admitted += rep.splices_admitted;
        metrics.total_composite_entry_rejections += rep.composite_entry_rejections;
        metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
    })
}

fn check_and_record_generated(
    rep: &crate::generator::GeneratedChaosReport,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(rep.differential_policy_verified, "generated_workflow_chaos").map(|()| {
        // Counts both the chaos session and the clean differential reference session.
        metrics.total_sessions += 2;
        metrics.total_ticks += rep.ticks;
        metrics.total_crashes_recovered += rep.crashes_recovered;
        metrics.total_store_faults_recovered += rep.store_faults_recovered;
        metrics.total_splices_admitted += rep.splices_admitted;
        metrics.total_splices_rejected += rep.splices_rejected;
        metrics.total_composite_entry_rejections += rep.composite_entry_rejections;
        metrics.total_reports_refused += rep.reports_refused;
        metrics.total_generated_differential_verified += 1;
        metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
    })
}

fn check_and_record_plan(
    rep: &crate::plan_chaos::PlanChaosReport,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(rep.differential_capacity_verified, "plan_to_petri_chaos").map(|()| {
        metrics.total_sessions += 2;
        metrics.total_ticks += rep.ticks;
        metrics.total_crashes_recovered += rep.crashes_recovered;
        metrics.total_store_faults_recovered += rep.store_faults_recovered;
        metrics.total_reports_refused += rep.reports_refused;
        metrics.total_plans_verified += 1;
        metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
    })
}

#[cfg(feature = "file-store")]
fn check_and_record_file_store(
    rep: &crate::file_store_chaos::FileStoreChaosReport,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(
        rep.in_memory_parity_verified && rep.contexts_snapshot_round_trip_verified,
        "file_store_chaos",
    )
    .map(|()| {
        metrics.total_sessions += 2;
        metrics.total_ticks += rep.ticks;
        metrics.total_crashes_recovered += rep.disk_reopens;
        metrics.total_splices_admitted += rep.splices_admitted;
        metrics.total_reports_refused += rep.reports_refused;
        metrics.total_file_store_runs_verified += 1;
        metrics.total_confluence_trials_passed += rep.confluence_trials_passed;
    })
}

#[cfg(feature = "adapters")]
fn check_and_record_adapter(
    rep: &crate::adapter_chaos::AdapterChaosReport,
    expected_adapter: &[String],
    field: &'static str,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(
        rep.final_context_items == expected_adapter && rep.splices_admitted == 1,
        field,
    )
    .map(|()| record_adapter_metrics(rep, metrics))
}

#[cfg(feature = "adapters")]
fn check_and_record_concurrent(
    rep: &crate::concurrent_adapter_chaos::ConcurrentAdapterChaosReport,
    expected_conc: &[String],
    field: &'static str,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    ensure_sweep_state(rep.final_context_items == expected_conc, field)
        .map(|()| record_concurrent_metrics(rep, metrics))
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
    let start_triple = SimulationSeedTriple::from_single_seed(start_seed);
    run_continuous_sweep_internal(
        SimSeed(start_seed),
        start_triple,
        seed_count,
        confluence_trials,
        profile,
        false,
    )
}

/// Execute every DST scenario across `seed_count` consecutive [`SimulationSeedTriple`]
/// steps starting at `start_seeds`.
///
/// # Errors
///
/// Returns the first [`SimError`] encountered on any seed or scenario invariant check.
pub fn run_continuous_sweep_with_seeds(
    start_seeds: SimulationSeedTriple,
    seed_count: u64,
    confluence_trials: usize,
    profile: FaultProfile,
) -> Result<ContinuousSweepMetrics, SimError> {
    run_continuous_sweep_internal(
        start_seeds.workflow_sim_seed(),
        start_seeds,
        seed_count,
        confluence_trials,
        profile,
        true,
    )
}

fn run_continuous_sweep_internal(
    start_seed: SimSeed,
    start_triple: SimulationSeedTriple,
    seed_count: u64,
    confluence_trials: usize,
    profile: FaultProfile,
    use_explicit_triple: bool,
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

    let mut metrics = ContinuousSweepMetrics::empty_with_seeds(
        start_seed,
        start_triple,
        seed_count,
        confluence_trials,
    );

    (0..seed_count)
        .try_for_each(|offset| {
            let raw_seed = start_seed.as_u64().wrapping_add(offset);
            let seed = SimSeed(raw_seed);
            let step_triple = if use_explicit_triple {
                start_triple.advance(offset)
            } else {
                SimulationSeedTriple::from_single_seed(raw_seed)
            };

            let demo_res = if use_explicit_triple {
                demo.run_with_seeds(step_triple, profile)
            } else {
                demo.run(seed, profile)
            };
            demo_res
                .and_then(|rep| check_and_record_demo(&rep, &expected_demo, &mut metrics))
                .and_then(|()| deep.run(seed, profile))
                .and_then(|rep| check_and_record_deep(&rep, &expected_deep, &mut metrics))
                .and_then(|()| {
                    run_concurrent_splice_overflow_with_trials(raw_seed, profile, confluence_trials)
                })
                .and_then(|rep| check_and_record_overflow(&rep, &mut metrics))
                .and_then(|()| guarded.run(seed, profile))
                .and_then(|rep| check_and_record_guarded(&rep, &expected_guarded, &mut metrics))
                .and_then(|()| sched.run_differential(seed, profile))
                .and_then(|diff| {
                    check_and_record_scheduler(&diff.runs, &expected_sched, &mut metrics)
                })
                .and_then(|()| {
                    run_expanded_chaos_tracks(
                        seed,
                        step_triple,
                        use_explicit_triple,
                        confluence_trials,
                        profile,
                        &mut metrics,
                    )
                })
                .and_then(|()| {
                    #[cfg(feature = "file-store")]
                    if offset.is_multiple_of(10) {
                        return run_file_store_track(raw_seed, profile, &mut metrics);
                    }
                    Ok(())
                })
                .and_then(|()| {
                    #[cfg(feature = "adapters")]
                    {
                        run_adapter_tracks(raw_seed, profile, &mut metrics)
                    }
                    #[cfg(not(feature = "adapters"))]
                    {
                        Ok(())
                    }
                })
        })
        .and_then(|()| {
            let observed = FaultFiredCounts {
                crashes: metrics.total_crashes_recovered,
                store_faults: metrics.total_store_faults_recovered,
                retries: metrics.total_retries_executed,
                cancel_races: metrics.total_cancel_races,
                splices_rejected: metrics.total_splices_rejected,
                reports_refused: metrics.total_reports_refused,
            };
            let floor = FaultFiredFloor::for_chaos_sweep(profile, seed_count);
            check_min_faults_fired(observed, floor).map_err(SimError::Oracle).map(|()| metrics)
        })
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
    step_triple: SimulationSeedTriple,
    use_explicit_triple: bool,
    confluence_trials: usize,
    profile: FaultProfile,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    let expected_nt: Vec<String> =
        EXPECTED_NESTED_TERMINAL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
    let expected_ovf: Vec<String> =
        EXPECTED_COMPOSITE_OVERFLOW_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

    NestedTerminalChaosScenario::new()
        .with_confluence_trials(confluence_trials)
        .run(seed, profile)
        .and_then(|rep| check_and_record_nested_terminal(&rep, &expected_nt, metrics))
        .and_then(|()| {
            let splice =
                BoundarySpliceRaceScenario::new().with_confluence_trials(confluence_trials);
            [SpliceCeilingKind::MaxPlaces, SpliceCeilingKind::MaxTransitions]
                .into_iter()
                .try_for_each(|ceiling| {
                    splice
                        .run(ceiling, seed, profile)
                        .and_then(|rep| check_and_record_splice_race(ceiling, &rep, metrics))
                })
        })
        .and_then(|()| {
            BoundaryLoopAndRetryChaosScenario::new()
                .with_confluence_trials(confluence_trials)
                .run(seed, profile)
        })
        .and_then(|rep| check_and_record_loop_retry(&rep, metrics))
        .and_then(|()| {
            BoundaryContextJoinScenario::new()
                .with_confluence_trials(confluence_trials)
                .run(seed, profile)
        })
        .and_then(|rep| check_and_record_context_join(&rep, metrics))
        .and_then(|()| {
            BoundaryCompositeOverflowScenario::new()
                .with_confluence_trials(confluence_trials)
                .run(seed, profile)
        })
        .and_then(|rep| check_and_record_composite_overflow(&rep, &expected_ovf, metrics))
        .and_then(|()| run_generated_chaos_track(seed, step_triple, use_explicit_triple, metrics))
}

fn run_generated_chaos_track(
    seed: SimSeed,
    step_triple: SimulationSeedTriple,
    use_explicit_triple: bool,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    let gen_res = if use_explicit_triple {
        crate::generator::run_generated_workflow_chaos_with_seeds(step_triple)
    } else {
        run_generated_workflow_chaos(seed.as_u64())
    };
    gen_res
        .and_then(|rep| check_and_record_generated(&rep, metrics))
        .and_then(|()| run_plan_to_petri_chaos(seed.as_u64()))
        .and_then(|rep| check_and_record_plan(&rep, metrics))
}

#[cfg(feature = "file-store")]
fn run_file_store_track(
    raw_seed: u64,
    profile: FaultProfile,
    metrics: &mut ContinuousSweepMetrics,
) -> Result<(), SimError> {
    run_file_store_chaos(raw_seed, profile)
        .and_then(|rep| check_and_record_file_store(&rep, metrics))
}

fn verify_guarded_report(
    rep: &crate::guarded_branching::GuardedBranchReport,
    expected_context: &[String],
) -> Result<(), SimError> {
    let valid = match (&rep.selection, &rep.outcome) {
        (
            BranchSelection::Alpha | BranchSelection::Beta | BranchSelection::Gamma,
            GuardedOutcome::Completed { executed_branches, final_context_items },
        ) => {
            final_context_items == expected_context
                && rep
                    .selection
                    .expected_branch_capability()
                    .is_some_and(|c| executed_branches == &[c])
        }
        (BranchSelection::UnmatchedRouter, GuardedOutcome::Stuck { unmatched }) => {
            unmatched.len() == 1 && *unmatched[0].token.tag() == TAG_PATH_UNMATCHED
        }
        (BranchSelection::UnmatchedControl, GuardedOutcome::Stuck { unmatched }) => {
            unmatched.len() == 1 && *unmatched[0].token.tag() == TAG_CONTROL_DENY
        }
        (
            BranchSelection::Alpha | BranchSelection::Beta | BranchSelection::Gamma,
            GuardedOutcome::Stuck { .. },
        )
        | (
            BranchSelection::UnmatchedRouter | BranchSelection::UnmatchedControl,
            GuardedOutcome::Completed { .. },
        ) => false,
    };
    ensure_sweep_state(valid, "guarded_branching")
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
    let expected_conc: Vec<String> =
        EXPECTED_CONCURRENT_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

    run_artifact_store_chaos(raw_seed)
        .map(|art| {
            metrics.total_artifact_faults_verified += art.available_hits
                + art.transient_faults
                + art.missing_faults
                + art.invalid_faults
                + art.redacted_faults
                + art.oversized_rejections;
        })
        .and_then(|()| {
            [CliProviderKind::Agy, CliProviderKind::Codex].into_iter().try_for_each(|provider| {
                run_cli_adapter_chaos(raw_seed, provider, profile).and_then(|rep| {
                    check_and_record_adapter(&rep, &expected_adapter, "cli_adapter", metrics)
                })
            })
        })
        .and_then(|()| run_llm_adapter_chaos(raw_seed, profile))
        .and_then(|rep| check_and_record_adapter(&rep, &expected_adapter, "llm_adapter", metrics))
        .and_then(|()| {
            [CliProviderKind::Agy, CliProviderKind::Codex].into_iter().try_for_each(|provider| {
                run_concurrent_cli_adapter_chaos(raw_seed, provider, profile).and_then(|rep| {
                    check_and_record_concurrent(
                        &rep,
                        &expected_conc,
                        "concurrent_cli_adapter",
                        metrics,
                    )
                })
            })
        })
        .and_then(|()| run_concurrent_llm_adapter_chaos(raw_seed, profile))
        .and_then(|rep| {
            check_and_record_concurrent(&rep, &expected_conc, "concurrent_llm_adapter", metrics)
        })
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
#[path = "../tests/unit/sweep.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/sweep.rs"]
mod proptests;
