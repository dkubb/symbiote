//! Three-level nested composite `WorkflowNet` and concurrent same-composite DST scenario.

use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, fan_out_join,
    sequence,
};
use symbiote_context::Context;
use symbiote_kernel::CapabilityId;
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};
use symbiote_runtime::ExpansionProposal;
use symbiote_scheduler::Capacity;

use crate::fault::FaultProfile;
use crate::rng::SimSeed;
use crate::scenario::{DemoScenario, SimError, SimReport};
use crate::worker::{CapabilityBehavior, SimWorker};

/// Capability identifier for the root fan-out `Transition`.
pub const CAP_DEEP_SPLIT: CapabilityId = CapabilityId::const_new::<101>();
/// Capability identifier for parallel branch A feeding the shared composite `Transition`.
pub const CAP_DEEP_BRANCH_A: CapabilityId = CapabilityId::const_new::<102>();
/// Capability identifier for parallel branch B feeding the shared composite `Transition`.
pub const CAP_DEEP_BRANCH_B: CapabilityId = CapabilityId::const_new::<103>();
/// Capability identifier for the Level 1 child starter `Transition`.
pub const CAP_L1_START: CapabilityId = CapabilityId::const_new::<104>();
/// Capability identifier for the Level 2 child fan-out starter `Transition`.
pub const CAP_L2_START: CapabilityId = CapabilityId::const_new::<105>();
/// Capability identifier for the Level 2 child parallel left `Transition`.
pub const CAP_L2_LEFT: CapabilityId = CapabilityId::const_new::<106>();
/// Capability identifier for the Level 2 child parallel right `Transition`.
pub const CAP_L2_RIGHT: CapabilityId = CapabilityId::const_new::<107>();
/// Capability identifier for the Level 2 child join `Transition`.
pub const CAP_L2_JOIN: CapabilityId = CapabilityId::const_new::<108>();
/// Capability identifier inside the dynamic `Splice` admitted in each Level 2 `ScopeInstance`.
pub const CAP_L2_SPLICE_CHECK: CapabilityId = CapabilityId::const_new::<109>();
/// Capability identifier for the Level 1 exit router `Transition`.
pub const CAP_L1_FINISH: CapabilityId = CapabilityId::const_new::<110>();
/// Capability identifier for the guarded branch A collector `Transition`.
pub const CAP_DEEP_COLLECT_A: CapabilityId = CapabilityId::const_new::<111>();
/// Capability identifier for the guarded branch B collector `Transition`.
pub const CAP_DEEP_COLLECT_B: CapabilityId = CapabilityId::const_new::<112>();
/// Capability identifier for the root deterministic join `Transition`.
pub const CAP_DEEP_JOIN: CapabilityId = CapabilityId::const_new::<113>();
/// Capability identifier for the isolated `Terminal` side-branch `Transition`.
pub const CAP_DEEP_AUDIT: CapabilityId = CapabilityId::const_new::<114>();

/// Guard tag emitted when a concurrent composite `ScopeInstance` carries branch A `Context`.
pub const TAG_DEEP_BRANCH_A: GuardTag = GuardTag::const_new::<2>();
/// Guard tag emitted when a concurrent composite `ScopeInstance` carries branch B `Context`.
pub const TAG_DEEP_BRANCH_B: GuardTag = GuardTag::const_new::<3>();

/// Canonical `PatternId` registered for the Level 2 child-scope `Splice` `Pattern`.
pub const DEEP_CHILD_SPLICE_PATTERN: &str = "deep/child-check";

/// Exact deterministic `Context` sequence produced at root `exit` by [`DeepHierarchyScenario`].
pub const EXPECTED_DEEP_HIERARCHY_CONTEXT: [&str; 21] = [
    "goal",
    "split",
    "branch-a",
    "l1-start",
    "l2-start",
    "l2-splice",
    "l2-left",
    "l2-right",
    "l2-join",
    "l1-finish",
    "collect-a",
    "branch-b",
    "l1-start",
    "l2-start",
    "l2-splice",
    "l2-left",
    "l2-right",
    "l2-join",
    "l1-finish",
    "collect-b",
    "deep-join",
];

/// Three-level nested composite `WorkflowNet` scenario with concurrent same-composite invocations.
///
/// Fires two parallel branches carrying distinct `ContextId`s into the same
/// `Composite(Level1)` `Transition`, which nests `Composite(Level2)` with
/// internal fan-out/fan-in and a per-scope dynamic `Splice`. Verifies zero
/// cross-scope `Token` contamination and deterministic declared-port `Context`
/// join across all five `ScopeInstance`s under seeded faults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeepHierarchyScenario {
    capacity: Capacity,
    confluence_trials: usize,
    max_ticks: usize,
}

impl Default for DeepHierarchyScenario {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl DeepHierarchyScenario {
    /// Construct a [`DeepHierarchyScenario`] with capacity `6`, `10` confluence trials, and `4096` max ticks.
    #[inline]
    #[must_use]
    pub const fn new() -> Self {
        Self { capacity: Capacity::const_new::<6>(), confluence_trials: 10, max_ticks: 4096 }
    }

    /// Override the scheduler [`Capacity`] enforced during simulation.
    #[inline]
    #[must_use]
    pub const fn with_capacity(mut self, capacity: Capacity) -> Self {
        self.capacity = capacity;
        self
    }

    /// Override the number of randomized causal linearizations verified at completion.
    #[inline]
    #[must_use]
    pub const fn with_confluence_trials(mut self, trials: usize) -> Self {
        self.confluence_trials = trials;
        self
    }

    /// Override the maximum tick budget before returning [`SimError::TickBudgetExceeded`].
    #[inline]
    #[must_use]
    pub const fn with_max_ticks(mut self, max_ticks: usize) -> Self {
        self.max_ticks = max_ticks;
        self
    }

    /// Build the three-level nested `WorkflowNet` (`Root -> Level1 -> Level2`).
    #[must_use]
    pub fn build_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let level1 = build_level1_workflow()?;

        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let p3 = PlaceId::const_new::<3>();
        let p4 = PlaceId::const_new::<4>();
        let p5 = PlaceId::const_new::<5>();
        let p6 = PlaceId::const_new::<6>();
        let p7 = PlaceId::const_new::<7>();
        let p8 = PlaceId::const_new::<8>();
        let p9 = PlaceId::const_new::<9>();
        let p10 = PlaceId::const_new::<10>();

        let t_split = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, None)],
            vec![p2, p3, p9],
            CAP_DEEP_SPLIT,
        )
        .ok()?;
        let t_branch_a = Transition::try_atomic(
            TransitionId::const_new::<2>(),
            vec![InputPort::dependency(p2, None)],
            vec![p4],
            CAP_DEEP_BRANCH_A,
        )
        .ok()?;
        let t_branch_b = Transition::try_atomic(
            TransitionId::const_new::<3>(),
            vec![InputPort::dependency(p3, None)],
            vec![p4],
            CAP_DEEP_BRANCH_B,
        )
        .ok()?;
        let t_comp_l1 = Transition::try_composite(
            TransitionId::const_new::<4>(),
            vec![InputPort::dependency(p4, None)],
            vec![p5],
            level1,
        )
        .ok()?;
        let t_collect_a = Transition::try_atomic(
            TransitionId::const_new::<5>(),
            vec![InputPort::dependency(p5, Some(TAG_DEEP_BRANCH_A))],
            vec![p6],
            CAP_DEEP_COLLECT_A,
        )
        .ok()?;
        let t_collect_b = Transition::try_atomic(
            TransitionId::const_new::<6>(),
            vec![InputPort::dependency(p5, Some(TAG_DEEP_BRANCH_B))],
            vec![p7],
            CAP_DEEP_COLLECT_B,
        )
        .ok()?;
        let t_join = Transition::try_atomic(
            TransitionId::const_new::<7>(),
            vec![InputPort::dependency(p6, None), InputPort::dependency(p7, None)],
            vec![p8],
            CAP_DEEP_JOIN,
        )
        .ok()?;
        let t_audit = Transition::try_atomic(
            TransitionId::const_new::<8>(),
            vec![InputPort::dependency(p9, None)],
            vec![p10],
            CAP_DEEP_AUDIT,
        )
        .ok()?;

        let root_net = PetriNet::try_new(
            vec![p1, p2, p3, p4, p5, p6, p7, p8, p9, p10],
            vec![
                t_split,
                t_branch_a,
                t_branch_b,
                t_comp_l1,
                t_collect_a,
                t_collect_b,
                t_join,
                t_audit,
            ],
        )
        .ok()?;
        WorkflowNet::try_new(root_net, p1, p8, vec![p10]).ok()
    }

    /// Build the `InMemoryPatternCatalog` holding the Level 2 child-scope `Splice` `Pattern`.
    #[must_use]
    pub fn build_catalog() -> InMemoryPatternCatalog<CapabilityId, GuardTag> {
        let mut catalog = InMemoryPatternCatalog::new();
        let pid = PatternId::try_new(DEEP_CHILD_SPLICE_PATTERN.to_owned()).ok();
        let wf = sequence(vec![CAP_L2_SPLICE_CHECK]).ok();
        drop(pid.zip(wf).map(|(id, child_wf)| {
            catalog.register(Pattern::new(id, PatternVersion::const_new::<1>(), child_wf))
        }));
        catalog
    }

    /// Build the seeded [`SimWorker`] for the three-level concurrent composite scenario.
    #[must_use]
    pub fn build_worker(seed: SimSeed, profile: FaultProfile) -> SimWorker {
        let mut worker = SimWorker::new(seed, profile);
        let _ = worker
            .register_capability(CAP_DEEP_SPLIT, CapabilityBehavior::ok("split"))
            .register_capability(CAP_DEEP_BRANCH_A, CapabilityBehavior::ok("branch-a"))
            .register_capability(CAP_DEEP_BRANCH_B, CapabilityBehavior::ok("branch-b"))
            .register_capability(CAP_L1_START, CapabilityBehavior::ok("l1-start"))
            .register_capability(CAP_L2_START, CapabilityBehavior::ok("l2-start"))
            .register_capability(CAP_L2_SPLICE_CHECK, CapabilityBehavior::ok("l2-splice"))
            .register_capability(CAP_L2_LEFT, CapabilityBehavior::ok("l2-left"))
            .register_capability(CAP_L2_RIGHT, CapabilityBehavior::ok("l2-right"))
            .register_capability(CAP_L2_JOIN, CapabilityBehavior::ok("l2-join"))
            .register_capability(CAP_L1_FINISH, CapabilityBehavior::ok("l1-finish"))
            .register_capability(CAP_DEEP_COLLECT_A, CapabilityBehavior::ok("collect-a"))
            .register_capability(CAP_DEEP_COLLECT_B, CapabilityBehavior::ok("collect-b"))
            .register_capability(CAP_DEEP_JOIN, CapabilityBehavior::ok("deep-join"))
            .register_capability(CAP_DEEP_AUDIT, CapabilityBehavior::ok("audit").isolated())
            .register_context_outcome(CAP_L1_FINISH, "branch-a", TAG_DEEP_BRANCH_A)
            .register_context_outcome(CAP_L1_FINISH, "branch-b", TAG_DEEP_BRANCH_B);

        let _ = PatternId::try_new(DEEP_CHILD_SPLICE_PATTERN.to_owned()).ok().map(|id| {
            worker.register_scope_expansion(
                CAP_L2_START,
                ExpansionProposal::PatternRef {
                    id,
                    version: Some(PatternVersion::const_new::<1>()),
                },
            );
        });
        worker
    }

    /// Execute the three-level concurrent composite scenario under `seed` and `profile`.
    ///
    /// # Errors
    ///
    /// Returns [`SimError`] if execution, step invariants, tick budget, or
    /// causal replay confluence fail.
    pub fn run(&self, seed: SimSeed, profile: FaultProfile) -> Result<SimReport, SimError> {
        Self::build_workflow()
            .ok_or(SimError::SessionDidNotComplete(symbiote_runtime::TickKind::Idle))
            .and_then(|workflow| {
                let catalog = Self::build_catalog();
                let worker = Self::build_worker(seed, profile);
                let initial_context = Context::try_new(vec!["goal".to_owned()]).unwrap_or_default();
                DemoScenario::new()
                    .with_capacity(self.capacity)
                    .with_confluence_trials(self.confluence_trials)
                    .with_max_ticks(self.max_ticks)
                    .run_custom(seed, profile, workflow, &catalog, worker, initial_context)
            })
    }
}

/// Run [`DeepHierarchyScenario`] for a single `seed` and `profile`.
///
/// # Errors
///
/// Returns [`SimError`] if execution, invariants, or replay confluence fail.
pub fn run_deep_hierarchy_scenario(
    seed: u64,
    profile: FaultProfile,
) -> Result<SimReport, SimError> {
    DeepHierarchyScenario::new().run(SimSeed(seed), profile)
}

fn build_level1_workflow() -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let level2 = fan_out_join(CAP_L2_START, vec![CAP_L2_LEFT, CAP_L2_RIGHT], CAP_L2_JOIN).ok()?;
    let l1_p1 = PlaceId::const_new::<1>();
    let l1_p2 = PlaceId::const_new::<2>();
    let l1_p3 = PlaceId::const_new::<3>();
    let l1_p4 = PlaceId::const_new::<4>();
    let l1_start = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(l1_p1, None)],
        vec![l1_p2],
        CAP_L1_START,
    )
    .ok()?;
    let l1_nested = Transition::try_composite(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(l1_p2, None)],
        vec![l1_p3],
        level2,
    )
    .ok()?;
    let l1_finish = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(l1_p3, None)],
        vec![l1_p4],
        CAP_L1_FINISH,
    )
    .ok()?;
    let level1_net =
        PetriNet::try_new(vec![l1_p1, l1_p2, l1_p3, l1_p4], vec![l1_start, l1_nested, l1_finish])
            .ok()?;
    WorkflowNet::try_new(level1_net, l1_p1, l1_p4, Vec::new()).ok()
}

#[cfg(test)]
mod tests {
    use symbiote_kernel::{ROOT_SCOPE_ID, RevisionId};
    use symbiote_scheduler::Capacity;

    use super::{
        DeepHierarchyScenario, EXPECTED_DEEP_HIERARCHY_CONTEXT, run_deep_hierarchy_scenario,
    };
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    fn expected_context() -> Vec<String> {
        EXPECTED_DEEP_HIERARCHY_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
    }

    mod deep_hierarchy_scenario {
        use super::*;

        #[test]
        fn clean_run_executes_five_scopes_and_two_child_splices() {
            let scenario = DeepHierarchyScenario::default()
                .with_capacity(Capacity::const_new::<6>())
                .with_confluence_trials(8)
                .with_max_ticks(2048);
            let report = scenario.run(SimSeed(1), FaultProfile::clean());
            assert_eq!(
                report.map(|rep| {
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.crashes_recovered, 0);
                    assert_eq!(rep.rejected_events, 0);
                    assert_eq!(rep.confluence_trials_passed, 8);
                    assert_eq!(rep.final_context_items, expected_context());
                    assert_eq!(rep.scope_rollup.len(), 5);
                    assert_eq!(rep.scope_rollup[0].scope_id, ROOT_SCOPE_ID);
                    assert_eq!(rep.scope_rollup[0].revision, RevisionId::const_new::<1>());
                    assert!(rep.scope_rollup.iter().all(|s| {
                        s.output_state.is_returned()
                            && s.drain_state.is_drained()
                            && s.open_jobs == 0
                    }));
                    let spliced_children = rep
                        .scope_rollup
                        .iter()
                        .filter(|s| s.revision > RevisionId::const_new::<1>())
                        .count();
                    assert_eq!(spliced_children, 2);
                }),
                Ok(())
            );
        }

        #[test]
        fn chaos_sweep_isolates_concurrent_composite_scopes_across_seeds() {
            let mut total_crashes = 0usize;
            let mut total_retries = 0usize;
            for seed in 1u64..=24 {
                let report = run_deep_hierarchy_scenario(seed, FaultProfile::chaos());
                assert_eq!(
                    report.map(|rep| {
                        assert_eq!(rep.splices_admitted, 2);
                        assert_eq!(rep.scope_rollup.len(), 5);
                        assert!(rep.scope_rollup.iter().all(|s| {
                            s.output_state.is_returned()
                                && s.drain_state.is_drained()
                                && s.open_jobs == 0
                        }));
                        assert_eq!(rep.final_context_items, expected_context());
                        total_crashes += rep.crashes_recovered;
                        total_retries += rep.retries_executed;
                    }),
                    Ok(())
                );
            }
            assert!(total_crashes > 0);
            assert!(total_retries > 0);
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{DeepHierarchyScenario, EXPECTED_DEEP_HIERARCHY_CONTEXT};
    use crate::fault::FaultProfile;
    use crate::rng::SimSeed;

    mod deep_hierarchy_scenario {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(12))]

            #[test]
            fn any_seed_under_chaos_completes_with_identical_five_scope_context(
                seed in any::<u64>(),
            ) {
                let first = DeepHierarchyScenario::new()
                    .with_confluence_trials(4)
                    .run(SimSeed(seed), FaultProfile::chaos());
                let second = DeepHierarchyScenario::new()
                    .with_confluence_trials(4)
                    .run(SimSeed(seed), FaultProfile::chaos());
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok());
                if let Ok(rep) = first {
                    let expected: Vec<String> =
                        EXPECTED_DEEP_HIERARCHY_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                    prop_assert_eq!(rep.final_context_items, expected);
                    prop_assert_eq!(rep.splices_admitted, 2);
                    prop_assert_eq!(rep.scope_rollup.len(), 5);
                    prop_assert!(rep.scope_rollup.iter().all(|s| s.output_state.is_returned()
                        && s.drain_state.is_drained()
                        && s.open_jobs == 0));
                }
            }
        }
    }
}
