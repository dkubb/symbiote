//! Constructive parametric `WorkflowNet` and dynamic `Splice` generator with
//! bimodal fault sampling, differential policy verification, and shared
//! `proptest::Strategy` builders.

use std::collections::BTreeMap;

#[cfg(any(test, feature = "proptest"))]
use proptest::prelude::*;
use symbiote_atlas::{
    InMemoryPatternCatalog, Pattern, PatternCatalog, PatternId, PatternVersion, composite_step,
    fan_out_join, guarded_branch, sequence, with_terminal_branch,
};
use symbiote_context::{Context, ContextId, ContextStore};
use symbiote_kernel::{CapabilityId, Fact, KernelToken, SessionId};
use symbiote_petri::{
    FireError, GuardTag, InputPort, MAX_OUTPUT_PLACES, Marking, PetriNet, PlaceId, Transition,
    TransitionId, WorkflowNet,
};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogStore, ExpansionProposal, RuntimeError, TickKind,
    TickOutcome,
};
use symbiote_scheduler::{
    CapabilityPriorityRanker, Capacity, CausalFifoRanker, Ranker, SchedulerPolicy,
};

use crate::fault::{FaultProfile, Percent};
use crate::oracle::{
    check_step_invariants_with_contexts, check_store_parity, verify_replay_confluence_with_contexts,
};
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::scheduler_stress::RankerKind;
use crate::store::{
    FaultyEventLogStore, retry_store_write, start_session_with_retries, step_tick_with_store_parity,
};
use crate::worker::{CapabilityBehavior, SimWorker};

/// Candidate scheduler capacities sampled across generated worlds.
pub const GEN_CAPACITIES: [Capacity; 6] = [
    Capacity::const_new::<1>(),
    Capacity::const_new::<2>(),
    Capacity::const_new::<3>(),
    Capacity::const_new::<4>(),
    Capacity::const_new::<8>(),
    Capacity::const_new::<16>(),
];

/// Multi-version `PatternId` carrying a top-level `Terminal` side-branch for `version: None` splices.
pub const GEN_TERMINAL_SPLICE_PATTERN: &str = "gen/terminal-splice";

/// Multi-version `PatternId` carrying a guarded `DirectExit` child workflow.
pub const GEN_DIRECT_EXIT_PATTERN: &str = "gen/direct-exit";

const TAG_DEFAULT: GuardTag = GuardTag::const_new::<1>();
const TAG_LOOP_AGAIN: GuardTag = GuardTag::const_new::<2>();
const TAG_LOOP_DONE: GuardTag = GuardTag::const_new::<3>();
const TAG_SAME_PLACE_GUARDED: GuardTag = GuardTag::const_new::<10>();
const TAG_SAME_PLACE_OTHER: GuardTag = GuardTag::const_new::<20>();

const MAX_GEN_TICKS: usize = 4096;
const MAX_GEN_CRASHES: usize = 12;
const MAX_PLACE_BUDGET: usize = 140;

/// Generated valid `WorkflowNet` paired with matching `SimWorker` configuration,
/// multi-version `PatternCatalog`, bimodal `FaultProfile`, and scheduler policy.
#[derive(Debug, Clone)]
pub struct GeneratedWorld {
    /// Seed used to generate this world.
    pub seed: SimSeed,
    /// Constructively valid root [`WorkflowNet`].
    pub workflow: WorkflowNet<CapabilityId, GuardTag>,
    /// Multi-version [`InMemoryPatternCatalog`] (`v1..=v3`) for dynamic splices.
    pub catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    /// Deterministic per-capability execution behaviors matching `workflow` and `catalog`.
    pub behaviors: BTreeMap<CapabilityId, CapabilityBehavior>,
    /// Context-driven outcome rules used by bounded feedback loops.
    pub context_outcomes: Vec<(CapabilityId, String, GuardTag)>,
    /// Scope-local dynamic splice expansions.
    pub scope_expansions: Vec<(CapabilityId, ExpansionProposal)>,
    /// Corner-biased bimodal [`FaultProfile`].
    pub profile: FaultProfile,
    /// Sampled scheduler [`Capacity`].
    pub capacity: Capacity,
    /// Sampled scheduler [`RankerKind`].
    pub ranker: RankerKind,
    /// Whether `SimWorker` uses skewed variable-latency subset delivery.
    pub variable_latency: bool,
    /// Probability of injecting protocol-hostile worker reports.
    pub hostile_report_pct: Percent,
    /// Number of top-level serial stages composed into `workflow`.
    pub stage_count: usize,
    /// Maximum nested `Composite` depth generated inside `workflow`.
    pub max_composite_depth: usize,
}

/// Verification summary returned by [`run_generated_workflow_chaos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedChaosReport {
    /// Seed that generated and drove this simulation world.
    pub seed: SimSeed,
    /// Scheduler [`Capacity`] exercised by the chaos run.
    pub capacity: Capacity,
    /// Scheduler [`RankerKind`] exercised by the chaos run.
    pub ranker: RankerKind,
    /// Sampled bimodal [`FaultProfile`].
    pub profile: FaultProfile,
    /// Total `Coordinator::tick` calls executed in the chaos run.
    pub ticks: usize,
    /// Mid-flight `Coordinator::recover` crashes survived.
    pub crashes_recovered: usize,
    /// Transient `EventLogStore` persistence faults survived.
    pub store_faults_recovered: usize,
    /// Dynamic `SpliceAdmitted` facts committed during the chaos run.
    pub splices_admitted: usize,
    /// Dynamic `SpliceRejected` facts committed during the chaos run.
    pub splices_rejected: usize,
    /// `CompositeEntryRejected` facts admitted from genuinely overflowing divergent branches.
    pub composite_entry_rejections: usize,
    /// Protocol-hostile or stale worker reports refused via `ReportRefused`.
    pub reports_refused: usize,
    /// Total randomized causal linearizations verified via `verify_replay_confluence`.
    pub confluence_trials_passed: usize,
    /// Whether the clean differential `(Capacity, Ranker)` reference run matched root exit `Context`.
    pub differential_policy_verified: bool,
    /// Final `Context` items carried by the root `exit` `Token`.
    pub final_context_items: Vec<String>,
}

struct WorldGenState {
    rng: SimRng,
    next_cap: u16,
    behaviors: BTreeMap<CapabilityId, CapabilityBehavior>,
    context_outcomes: Vec<(CapabilityId, String, GuardTag)>,
    scope_expansions: Vec<(CapabilityId, ExpansionProposal)>,
    main_splice_candidates: Vec<CapabilityId>,
    side_fork_candidates: Vec<CapabilityId>,
    single_terminal_candidates: Vec<CapabilityId>,
    place_budget_used: usize,
    deepest_composite: usize,
}

impl WorldGenState {
    fn new(seed: SimSeed) -> Self {
        Self {
            rng: SimRng::new(seed),
            next_cap: 1000,
            behaviors: BTreeMap::new(),
            context_outcomes: Vec::new(),
            scope_expansions: Vec::new(),
            main_splice_candidates: Vec::new(),
            side_fork_candidates: Vec::new(),
            single_terminal_candidates: Vec::new(),
            place_budget_used: 1,
            deepest_composite: 0,
        }
    }

    fn alloc_cap(&mut self, prefix: &str) -> CapabilityId {
        let raw = self.next_cap;
        self.next_cap = self.next_cap.saturating_add(1);
        let cap = CapabilityId::try_new(raw).unwrap_or(CapabilityId::const_new::<1000>());
        drop(self.behaviors.insert(cap, CapabilityBehavior::ok(format!("{prefix}-{raw}"))));
        cap
    }

    fn alloc_isolated_cap(&mut self, prefix: &str) -> CapabilityId {
        let raw = self.next_cap;
        self.next_cap = self.next_cap.saturating_add(1);
        let cap = CapabilityId::try_new(raw).unwrap_or(CapabilityId::const_new::<1000>());
        drop(
            self.behaviors
                .insert(cap, CapabilityBehavior::ok(format!("{prefix}-{raw}")).isolated()),
        );
        cap
    }

    fn gen_workflow(
        &mut self,
        depth: usize,
        max_depth: usize,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let stage_count = if depth == 0 {
            2 + self.rng.next_usize_below(4)
        } else {
            1 + self.rng.next_usize_below(2)
        };
        let mut stages = Vec::with_capacity(stage_count);
        for _ in 0..stage_count {
            if self.place_budget_used >= MAX_PLACE_BUDGET {
                break;
            }
            if let Some(stage) = self.gen_stage(depth, max_depth) {
                self.place_budget_used += stage.net().places().len().saturating_sub(1);
                stages.push(stage);
            }
        }
        if stages.is_empty() {
            let fallback = self.alloc_cap("seq");
            stages.push(sequence(vec![fallback]).ok()?);
        }
        compose_serial(&stages)
    }

    fn gen_stage(
        &mut self,
        depth: usize,
        max_depth: usize,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let choice = self.rng.next_usize_below(9);
        match choice {
            0 => self.gen_sequence_stage(),
            1 => self.gen_fan_out_join_stage(),
            2 => self.gen_guarded_branch_stage(),
            3 if depth < max_depth && self.place_budget_used + 12 < MAX_PLACE_BUDGET => {
                self.gen_composite_stage(depth + 1, max_depth)
            }
            4 => self.gen_terminal_branch_stage(),
            5 => self.gen_multi_port_same_place_stage(),
            6 => self.gen_control_only_atomic_stage(),
            7 => self.gen_bounded_feedback_loop_stage(),
            _ => self.gen_divergent_composite_overflow_stage(),
        }
    }

    fn gen_sequence_stage(&mut self) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let len = 1 + self.rng.next_usize_below(3);
        let mut caps = Vec::with_capacity(len);
        for _ in 0..len {
            let cap = self.alloc_cap("seq");
            self.main_splice_candidates.push(cap);
            caps.push(cap);
        }
        sequence(caps).ok()
    }

    fn gen_fan_out_join_stage(&mut self) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let width = 1 + self.rng.next_usize_below(6);
        let starter = self.alloc_cap("fork");
        let mut branches = Vec::with_capacity(width);
        for _ in 0..width {
            let cap = self.alloc_cap("par");
            self.main_splice_candidates.push(cap);
            branches.push(cap);
        }
        let joiner = self.alloc_cap("join");
        fan_out_join(starter, branches, joiner).ok()
    }

    fn gen_guarded_branch_stage(&mut self) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let count = 2 + self.rng.next_usize_below(3);
        let router = self.alloc_cap("route");
        let picked_idx = self.rng.next_usize_below(count);
        let mut branches = Vec::with_capacity(count);
        for idx in 0..count {
            let raw_tag = u16::try_from(30 + idx).unwrap_or(30);
            let tag = GuardTag::try_new(raw_tag).unwrap_or(TAG_DEFAULT);
            let cap = self.alloc_cap("branch");
            if idx == picked_idx {
                drop(self.behaviors.insert(
                    router,
                    CapabilityBehavior::ok(format!("route-{}", router.as_u16())).with_outcome(tag),
                ));
                self.main_splice_candidates.push(cap);
            }
            branches.push((tag, cap));
        }
        let joiner = if self.rng.chance_percent(50) { Some(self.alloc_cap("merge")) } else { None };
        guarded_branch(router, branches, joiner).ok()
    }

    fn gen_composite_stage(
        &mut self,
        child_depth: usize,
        max_depth: usize,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        if child_depth > self.deepest_composite {
            self.deepest_composite = child_depth;
        }
        let inner = self.gen_workflow(child_depth, max_depth)?;
        if self.rng.chance_percent(40) {
            build_control_only_composite(inner)
        } else {
            composite_step(inner).ok()
        }
    }

    fn gen_terminal_branch_stage(&mut self) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let main_cap = self.alloc_cap("main-term");
        self.main_splice_candidates.push(main_cap);
        let side_cap = self.alloc_isolated_cap("side-term");
        if self.rng.chance_percent(50) {
            self.side_fork_candidates.push(side_cap);
            build_two_terminal_side_branch(main_cap, side_cap)
        } else {
            self.single_terminal_candidates.push(side_cap);
            with_terminal_branch(main_cap, side_cap).ok()
        }
    }

    fn gen_multi_port_same_place_stage(&mut self) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let fork = self.alloc_cap("sp-fork");
        let b1 = self.alloc_cap("sp-guarded");
        let b2 = self.alloc_cap("sp-other");
        let join = self.alloc_cap("sp-join");
        drop(
            self.behaviors.insert(
                b1,
                CapabilityBehavior::ok(format!("sp-g-{}", b1.as_u16()))
                    .with_outcome(TAG_SAME_PLACE_GUARDED),
            ),
        );
        drop(
            self.behaviors.insert(
                b2,
                CapabilityBehavior::ok(format!("sp-o-{}", b2.as_u16()))
                    .with_outcome(TAG_SAME_PLACE_OTHER),
            ),
        );
        build_multi_port_same_place(fork, b1, b2, join)
    }

    fn gen_control_only_atomic_stage(&mut self) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let cap = self.alloc_cap("ctrl-atom");
        self.main_splice_candidates.push(cap);
        build_control_only_atomic(cap)
    }

    fn gen_bounded_feedback_loop_stage(&mut self) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let init_cap = self.alloc_cap("loop-init");
        let body_cap = self.alloc_cap("loop-body");
        let exit_cap = self.alloc_cap("loop-exit");
        let marker = format!("loop-tick-{}", body_cap.as_u16());
        drop(
            self.behaviors.insert(
                init_cap,
                CapabilityBehavior::ok(format!("loop-init-{}", init_cap.as_u16()))
                    .with_outcome(TAG_LOOP_AGAIN),
            ),
        );
        drop(
            self.behaviors.insert(
                body_cap,
                CapabilityBehavior::ok(marker.clone()).with_outcome(TAG_LOOP_AGAIN),
            ),
        );
        self.context_outcomes.push((body_cap, marker, TAG_LOOP_DONE));
        build_bounded_feedback_loop(init_cap, body_cap, exit_cap)
    }

    fn gen_divergent_composite_overflow_stage(
        &mut self,
    ) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
        let main_cap = self.alloc_cap("ovf-main");
        self.main_splice_candidates.push(main_cap);
        let fill_a = self.alloc_cap("ovf-fill-a");
        let fill_b = self.alloc_cap("ovf-fill-b");
        let inner_cap = self.alloc_cap("ovf-inner");
        let a_raw = fill_a.as_u16();
        let b_raw = fill_b.as_u16();
        let items_a: Vec<String> = (0..130usize).map(|i| format!("ovf-a-{a_raw}-{i}")).collect();
        let items_b: Vec<String> = (0..130usize).map(|i| format!("ovf-b-{b_raw}-{i}")).collect();
        drop(self.behaviors.insert(
            fill_a,
            CapabilityBehavior {
                outcome: TAG_DEFAULT,
                context_delta: items_a,
                expansion: None,
                expand_once: false,
                isolated_branch: false,
            },
        ));
        drop(self.behaviors.insert(
            fill_b,
            CapabilityBehavior {
                outcome: TAG_DEFAULT,
                context_delta: items_b,
                expansion: None,
                expand_once: false,
                isolated_branch: false,
            },
        ));
        build_divergent_composite_overflow(main_cap, fill_a, fill_b, inner_cap)
    }

    fn build_catalog_and_wire_splices(&mut self) -> InMemoryPatternCatalog<CapabilityId, GuardTag> {
        let mut catalog = InMemoryPatternCatalog::new();
        let splice_main = self.alloc_cap("spl-main");
        let splice_side = self.alloc_isolated_cap("spl-side");
        let direct_router = self.alloc_cap("spl-droute");
        let direct_a = self.alloc_cap("spl-da");
        let direct_b = self.alloc_cap("spl-db");
        let tag_a = GuardTag::const_new::<41>();
        let tag_b = GuardTag::const_new::<42>();
        drop(
            self.behaviors.insert(
                direct_router,
                CapabilityBehavior::ok(format!("spl-droute-{}", direct_router.as_u16()))
                    .with_outcome(tag_a),
            ),
        );

        if let (Ok(id), Ok(term_wf)) = (
            PatternId::try_new(GEN_TERMINAL_SPLICE_PATTERN.to_owned()),
            with_terminal_branch(splice_main, splice_side),
        ) {
            for version in [
                PatternVersion::const_new::<1>(),
                PatternVersion::const_new::<2>(),
                PatternVersion::const_new::<3>(),
            ] {
                drop(catalog.register(Pattern::new(id.clone(), version, term_wf.clone())));
            }
        }

        if let (Ok(id), Ok(direct_wf)) = (
            PatternId::try_new(GEN_DIRECT_EXIT_PATTERN.to_owned()),
            guarded_branch(direct_router, vec![(tag_a, direct_a), (tag_b, direct_b)], None),
        ) {
            for version in [PatternVersion::const_new::<1>(), PatternVersion::const_new::<2>()] {
                drop(catalog.register(Pattern::new(id.clone(), version, direct_wf.clone())));
            }
        }

        // Attach up to one valid dynamic splice on a main-path capability.
        if !self.main_splice_candidates.is_empty() && self.rng.chance_percent(75) {
            let idx = self.rng.next_usize_below(self.main_splice_candidates.len());
            let target_cap = self.main_splice_candidates[idx];
            let proposal = if self.rng.chance_percent(60) {
                PatternId::try_new(GEN_TERMINAL_SPLICE_PATTERN.to_owned())
                    .ok()
                    .map(|id| ExpansionProposal::PatternRef { id, version: None })
            } else {
                let inline_step = self.alloc_cap("spl-inline");
                let inline_side = self.alloc_isolated_cap("spl-inline-side");
                with_terminal_branch(inline_step, inline_side).ok().map(ExpansionProposal::Inline)
            };
            if let Some(exp) = proposal {
                self.scope_expansions.push((target_cap, exp));
            }
        }

        // Attach adversarial OutputPortLimitExceeded splice on a 2-output isolated side-fork.
        if !self.side_fork_candidates.is_empty()
            && self.rng.chance_percent(75)
            && let Some(high_fanout) = build_high_fanout_splice_child(self.alloc_cap("spl-hi"))
        {
            let idx = self.rng.next_usize_below(self.side_fork_candidates.len());
            let target = self.side_fork_candidates[idx];
            self.scope_expansions.push((target, ExpansionProposal::Inline(high_fanout)));
        }

        // Attach adversarial TerminalInDegreeExceeded splice on a single-terminal side-branch.
        if !self.single_terminal_candidates.is_empty()
            && self.rng.chance_percent(75)
            && let Ok(id) = PatternId::try_new(GEN_DIRECT_EXIT_PATTERN.to_owned())
        {
            let idx = self.rng.next_usize_below(self.single_terminal_candidates.len());
            let target = self.single_terminal_candidates[idx];
            self.scope_expansions
                .push((target, ExpansionProposal::PatternRef { id, version: None }));
        }

        catalog
    }
}

fn place_id(raw: usize) -> Option<PlaceId> {
    u16::try_from(raw).ok().and_then(|v| PlaceId::try_new(v).ok())
}

fn transition_id(raw: usize) -> Option<TransitionId> {
    u16::try_from(raw).ok().and_then(|v| TransitionId::try_new(v).ok())
}

/// Serially compose one or more valid [`WorkflowNet`] fragments into one combined
/// valid [`WorkflowNet`] while remapping places, transitions, and `Terminal`s.
#[must_use]
pub fn compose_serial(
    stages: &[WorkflowNet<CapabilityId, GuardTag>],
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    if stages.is_empty() {
        return None;
    }
    let entry = PlaceId::const_new::<1>();
    let mut current = entry;
    let mut next_place = 2usize;
    let mut next_trans = 1usize;
    let mut places = vec![entry];
    let mut transitions = Vec::new();
    let mut terminals = Vec::new();

    for stage in stages {
        let stage_exit = place_id(next_place)?;
        next_place += 1;
        places.push(stage_exit);

        let mut pmap: BTreeMap<PlaceId, PlaceId> = BTreeMap::new();
        let _ = pmap.insert(stage.entry(), current);
        let _ = pmap.insert(stage.exit(), stage_exit);
        for &p in stage.net().places() {
            if p != stage.entry() && p != stage.exit() {
                let fresh = place_id(next_place)?;
                next_place += 1;
                places.push(fresh);
                let _ = pmap.insert(p, fresh);
            }
        }
        for tr in stage.net().transitions() {
            let tid = transition_id(next_trans)?;
            next_trans += 1;
            let mapped_inputs: Vec<InputPort<GuardTag>> = tr
                .inputs()
                .iter()
                .map(|port| {
                    let mapped_place = pmap.get(&port.place()).copied().unwrap_or(port.place());
                    InputPort::new(mapped_place, port.kind(), port.guard().copied())
                })
                .collect();
            let mapped_outputs: Vec<PlaceId> =
                tr.outputs().iter().map(|out| pmap.get(out).copied().unwrap_or(*out)).collect();
            let built = match tr.body() {
                symbiote_petri::TransitionBody::Atomic(cap) => {
                    Transition::try_atomic(tid, mapped_inputs, mapped_outputs, *cap).ok()?
                }
                symbiote_petri::TransitionBody::Composite(child) => {
                    Transition::try_composite(tid, mapped_inputs, mapped_outputs, (**child).clone())
                        .ok()?
                }
            };
            transitions.push(built);
        }
        for &term in stage.terminals() {
            let mapped = pmap.get(&term).copied().unwrap_or(term);
            terminals.push(mapped);
        }
        current = stage_exit;
    }

    let net = PetriNet::try_new(places, transitions).ok()?;
    WorkflowNet::try_new(net, entry, current, terminals).ok()
}

fn build_control_only_atomic(cap: CapabilityId) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let tr = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::control(p1, None)],
        vec![p2],
        cap,
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

fn build_control_only_composite(
    inner: WorkflowNet<CapabilityId, GuardTag>,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let tr = Transition::try_composite(
        TransitionId::const_new::<1>(),
        vec![InputPort::control(p1, None)],
        vec![p2],
        inner,
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
    WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()
}

fn build_two_terminal_side_branch(
    main_cap: CapabilityId,
    side_cap: CapabilityId,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let t_main = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p3, p2],
        main_cap,
    )
    .ok()?;
    let t_side = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p4, p5],
        side_cap,
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2, p3, p4, p5], vec![t_main, t_side]).ok()?;
    WorkflowNet::try_new(net, p1, p3, vec![p4, p5]).ok()
}

fn build_multi_port_same_place(
    fork: CapabilityId,
    b1: CapabilityId,
    b2: CapabilityId,
    join: CapabilityId,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let t_fork = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2, p3],
        fork,
    )
    .ok()?;
    let t_b1 = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p4],
        b1,
    )
    .ok()?;
    let t_b2 = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p4],
        b2,
    )
    .ok()?;
    let t_join = Transition::try_atomic(
        TransitionId::const_new::<4>(),
        vec![
            InputPort::dependency(p4, None),
            InputPort::dependency(p4, Some(TAG_SAME_PLACE_GUARDED)),
        ],
        vec![p5],
        join,
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2, p3, p4, p5], vec![t_fork, t_b1, t_b2, t_join]).ok()?;
    WorkflowNet::try_new(net, p1, p5, Vec::new()).ok()
}

fn build_bounded_feedback_loop(
    init_cap: CapabilityId,
    body_cap: CapabilityId,
    exit_cap: CapabilityId,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let t_init = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        init_cap,
    )
    .ok()?;
    let t_body = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, Some(TAG_LOOP_AGAIN))],
        vec![p2],
        body_cap,
    )
    .ok()?;
    let t_exit = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p2, Some(TAG_LOOP_DONE))],
        vec![p3],
        exit_cap,
    )
    .ok()?;
    let net = PetriNet::try_new(vec![p1, p2, p3], vec![t_init, t_body, t_exit]).ok()?;
    WorkflowNet::try_new(net, p1, p3, Vec::new()).ok()
}

/// Build a `WorkflowNet` fragment whose healthy main step advances `p1 -> p2` while forking two
/// control-gated filler branches (`fill_a` and `fill_b`) whose distinct 130-item
/// outputs converge into a 2-port `Composite` targeting a `Terminal` place.
/// Because `130 + 130 = 260 > MAX_CONTEXT_ITEMS (256)` across two distinct
/// `ContextId`s, `Coordinator` admits genuine `Fact::CompositeEntryRejected`
/// while the main path completes cleanly.
fn build_divergent_composite_overflow(
    main_cap: CapabilityId,
    fill_a: CapabilityId,
    fill_b: CapabilityId,
    inner_cap: CapabilityId,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let p_entry = PlaceId::const_new::<1>();
    let p_exit = PlaceId::const_new::<2>();
    let left_in = PlaceId::const_new::<3>();
    let right_in = PlaceId::const_new::<4>();
    let left_out = PlaceId::const_new::<5>();
    let right_out = PlaceId::const_new::<6>();
    let p_term = PlaceId::const_new::<7>();

    let t_main = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p_entry, None)],
        vec![p_exit, left_in, right_in],
        main_cap,
    )
    .ok()?;
    let t_fill_a = Transition::try_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::control(left_in, None)],
        vec![left_out],
        fill_a,
    )
    .ok()?;
    let t_fill_b = Transition::try_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::control(right_in, None)],
        vec![right_out],
        fill_b,
    )
    .ok()?;
    let inner = sequence(vec![inner_cap]).ok()?;
    let t_comp = Transition::try_composite(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(left_out, None), InputPort::dependency(right_out, None)],
        vec![p_term],
        inner,
    )
    .ok()?;
    let net = PetriNet::try_new(
        vec![p_entry, p_exit, left_in, right_in, left_out, right_out, p_term],
        vec![t_main, t_fill_a, t_fill_b, t_comp],
    )
    .ok()?;
    WorkflowNet::try_new(net, p_entry, p_exit, vec![p_term]).ok()
}

/// Build a valid single-transition `WorkflowNet` with `MAX_OUTPUT_PLACES` (64)
/// output places (`1 exit + 63 terminals`). When spliced into a target transition
/// with `>= 2` outputs, rewritten output arity is `63 + target_outputs >= 65 > 64`,
/// cleanly triggering [`symbiote_petri::SpliceError::OutputPortLimitExceeded`].
fn build_high_fanout_splice_child(
    cap: CapabilityId,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let entry = PlaceId::const_new::<1>();
    let exit = PlaceId::const_new::<2>();
    let terminal_count = MAX_OUTPUT_PLACES - 1;
    let mut places = Vec::with_capacity(terminal_count + 2);
    places.push(entry);
    places.push(exit);
    let mut outputs = Vec::with_capacity(MAX_OUTPUT_PLACES);
    outputs.push(exit);
    let mut terminals = Vec::with_capacity(terminal_count);
    for idx in 0..terminal_count {
        let p = place_id(3 + idx)?;
        places.push(p);
        outputs.push(p);
        terminals.push(p);
    }
    let tr = Transition::try_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(entry, None)],
        outputs,
        cap,
    )
    .ok()?;
    let net = PetriNet::try_new(places, vec![tr]).ok()?;
    WorkflowNet::try_new(net, entry, exit, terminals).ok()
}

/// Deterministically construct a complete randomized [`GeneratedWorld`] from `seed`.
#[must_use]
pub fn generate_world(seed: u64) -> Option<GeneratedWorld> {
    let sim_seed = SimSeed(seed);
    let mut st = WorldGenState::new(sim_seed);
    let max_depth = st.rng.next_usize_below(4);
    let workflow = st.gen_workflow(0, max_depth)?;
    let catalog = st.build_catalog_and_wire_splices();
    let profile = FaultProfile::sample_bimodal(&mut st.rng);
    let capacity = GEN_CAPACITIES[st.rng.next_usize_below(GEN_CAPACITIES.len())];
    let ranker = if st.rng.chance_percent(50) {
        RankerKind::CausalFifo
    } else {
        RankerKind::CapabilityPriority
    };
    let variable_latency = st.rng.chance_percent(65);
    let hostile_report_pct = Percent::sample_bimodal(&mut st.rng);
    let stage_count = workflow.net().transitions().len();

    Some(GeneratedWorld {
        seed: sim_seed,
        workflow,
        catalog,
        behaviors: st.behaviors,
        context_outcomes: st.context_outcomes,
        scope_expansions: st.scope_expansions,
        profile,
        capacity,
        ranker,
        variable_latency,
        hostile_report_pct,
        stage_count,
        max_composite_depth: st.deepest_composite,
    })
}

fn configure_worker(world: &GeneratedWorld, seed: u64, clean: bool) -> SimWorker {
    let profile = if clean { FaultProfile::clean() } else { world.profile };
    let mut worker = SimWorker::new(SimSeed(seed), profile);
    if !clean {
        worker = worker
            .with_variable_latency(world.variable_latency)
            .with_hostile_report_pct(world.hostile_report_pct);
    }
    for (&cap, behavior) in &world.behaviors {
        let _ = worker.register_capability(cap, behavior.clone());
    }
    for (cap, marker, tag) in &world.context_outcomes {
        let _ = worker.register_context_outcome(*cap, marker.clone(), *tag);
    }
    for (cap, exp) in &world.scope_expansions {
        let _ = worker.register_scope_expansion(*cap, exp.clone());
    }
    worker
}

struct GenRunMetrics {
    ticks: usize,
    crashes_recovered: usize,
    store_faults_recovered: usize,
    splices_admitted: usize,
    splices_rejected: usize,
    composite_entry_rejections: usize,
    reports_refused: usize,
    confluence_trials_passed: usize,
    final_context_items: Vec<String>,
}

#[derive(Default)]
struct GenLoopCounters {
    ticks: usize,
    crashes_recovered: usize,
    store_faults_recovered: usize,
    reports_refused: usize,
    confluence_trials_passed: usize,
    mid_flight_checked: bool,
}

type GenCoordinator<R> = Coordinator<
    String,
    FaultyEventLogStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    SimWorker,
    DeterministicEnv,
    R,
>;

fn finalize_generated_run<R: Ranker>(
    coord: &GenCoordinator<R>,
    exit_tokens: &[symbiote_kernel::KernelToken],
    seed: u64,
    clean: bool,
    counters: &GenLoopCounters,
) -> Result<GenRunMetrics, SimError> {
    let snapshot =
        coord.store().load_snapshot().map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
    let trials = if clean { 4 } else { 12 };
    let conf = verify_replay_confluence_with_contexts(
        &snapshot,
        coord.contexts(),
        seed ^ 0x369d_ea0f_31a5_3f85,
        trials,
    )
    .map_err(SimError::Oracle)?;
    let mut splices_admitted = 0usize;
    let mut splices_rejected = 0usize;
    let mut composite_entry_rejections = 0usize;
    for ev in &snapshot.accepted {
        match ev.payload() {
            Fact::SpliceAdmitted { .. } => splices_admitted += 1,
            Fact::SpliceRejected { .. } => splices_rejected += 1,
            Fact::CompositeEntryRejected { .. } => composite_entry_rejections += 1,
            _ => {}
        }
    }
    let final_context_items = exit_tokens
        .first()
        .and_then(|tok| coord.contexts().get(*tok.data()))
        .map_or_default(|c| c.items().to_vec());
    Ok(GenRunMetrics {
        ticks: counters.ticks,
        crashes_recovered: counters.crashes_recovered,
        store_faults_recovered: counters.store_faults_recovered,
        splices_admitted,
        splices_rejected,
        composite_entry_rejections,
        reports_refused: counters.reports_refused,
        confluence_trials_passed: counters.confluence_trials_passed + conf.trials_passed,
        final_context_items,
    })
}

fn recover_generated_coord<R: Ranker + Clone>(
    coord: GenCoordinator<R>,
    world: &GeneratedWorld,
    capacity: Capacity,
    ranker: &R,
) -> Result<GenCoordinator<R>, SimError> {
    let durable_store = coord.store().clone();
    let durable_worker = coord.worker().clone();
    let durable_contexts = coord.contexts().clone();
    drop(coord);
    let recovered = Coordinator::recover(
        durable_store,
        world.catalog.clone(),
        durable_worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, ranker.clone()),
        durable_contexts,
    )
    .map_err(SimError::Runtime)?;
    check_step_invariants_with_contexts(&recovered.view(), recovered.contexts(), capacity)
        .map_err(SimError::Oracle)?;
    check_store_parity(&recovered.view(), recovered.store()).map_err(SimError::Oracle)?;
    Ok(recovered)
}

fn execute_generated_with_ranker<R: Ranker + Clone>(
    world: &GeneratedWorld,
    capacity: Capacity,
    ranker: &R,
    clean: bool,
) -> Result<GenRunMetrics, SimError> {
    let seed = world.seed.as_u64();
    let fault_pct = if clean { Percent::ZERO } else { world.profile.store_fault_pct };
    let store = FaultyEventLogStore::new(SimSeed(seed ^ 0xa54f_f53a_5f1d_36f1), fault_pct);
    let worker = configure_worker(world, seed ^ 0x9e37_79b9_7f4a_7c15, clean);
    let mut coord = Coordinator::new(
        store,
        world.catalog.clone(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, ranker.clone()),
        ContextStore::new(),
    );
    let init_ctx = Context::try_new(vec!["gen-root".to_owned()]).unwrap_or_default();
    let mut counters = GenLoopCounters::default();
    start_session_with_retries(
        &mut coord,
        SessionId::const_new::<1>(),
        world.workflow.clone(),
        init_ctx,
        TAG_DEFAULT,
        capacity,
        &mut counters.store_faults_recovered,
    )?;

    let mut rng = SimRng::from_u64(seed ^ 0xbf58_476d_1ce4_e5b9);
    while counters.ticks < MAX_GEN_TICKS {
        let Some(outcome) = step_tick_with_store_parity(
            &mut coord,
            capacity,
            &mut counters.ticks,
            &mut counters.store_faults_recovered,
        )?
        else {
            if !clean
                && counters.crashes_recovered < MAX_GEN_CRASHES
                && rng.chance_percent(world.profile.crash_recover_pct.as_u8())
            {
                coord = recover_generated_coord(coord, world, capacity, ranker)?;
                counters.crashes_recovered += 1;
            }
            continue;
        };

        match outcome {
            TickOutcome::Completed(exit_tokens) => {
                return finalize_generated_run(&coord, &exit_tokens, seed, clean, &counters);
            }
            TickOutcome::Progressed(accepted) => {
                handle_progressed_fact(
                    &mut coord,
                    world,
                    &accepted,
                    capacity,
                    clean,
                    &mut rng,
                    &mut counters.store_faults_recovered,
                )?;
                if !clean
                    && !counters.mid_flight_checked
                    && counters.ticks >= 12
                    && !coord.view().is_root_exited()
                {
                    counters.mid_flight_checked = true;
                    let mid_snap = coord
                        .store()
                        .load_snapshot()
                        .map_err(|err| SimError::Runtime(RuntimeError::Store(err)))?;
                    let mid_conf = verify_replay_confluence_with_contexts(
                        &mid_snap,
                        coord.contexts(),
                        seed ^ 0x94d0_49bb_1331_11eb,
                        6,
                    )
                    .map_err(SimError::Oracle)?;
                    counters.confluence_trials_passed += mid_conf.trials_passed;
                }
            }
            TickOutcome::ReportRefused { .. } => {
                counters.reports_refused += 1;
            }
            TickOutcome::Blocked { .. } => {
                let _ = coord.worker_mut().step_delivery();
            }
            TickOutcome::Stuck(_) | TickOutcome::Idle => {
                return Err(SimError::SessionDidNotComplete(outcome.kind()));
            }
        }

        if !clean
            && counters.crashes_recovered < MAX_GEN_CRASHES
            && rng.chance_percent(world.profile.crash_recover_pct.as_u8())
        {
            coord = recover_generated_coord(coord, world, capacity, ranker)?;
            counters.crashes_recovered += 1;
        }
    }

    Err(SimError::TickBudgetExceeded { limit: MAX_GEN_TICKS })
}

fn handle_progressed_fact<R: Ranker>(
    coord: &mut Coordinator<
        String,
        FaultyEventLogStore,
        InMemoryPatternCatalog<CapabilityId, GuardTag>,
        SimWorker,
        DeterministicEnv,
        R,
    >,
    world: &GeneratedWorld,
    accepted: &symbiote_event_log::Accepted<Fact>,
    capacity: Capacity,
    clean: bool,
    rng: &mut SimRng,
    store_faults_recovered: &mut usize,
) -> Result<(), SimError> {
    match accepted.payload().clone() {
        Fact::JobRunning { job, .. }
            if !clean && rng.chance_percent(world.profile.cancel_race_pct.as_u8()) =>
        {
            let is_isolated = coord
                .view()
                .job(job)
                .and_then(|rec| world.behaviors.get(&rec.capability))
                .is_some_and(|b| b.isolated_branch);
            if is_isolated {
                drop(retry_store_write(
                    coord,
                    |c| c.request_cancel(job),
                    |c| {
                        check_step_invariants_with_contexts(&c.view(), c.contexts(), capacity)?;
                        check_store_parity(&c.view(), c.store())
                    },
                    store_faults_recovered,
                )?);
                check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
                    .map_err(SimError::Oracle)?;
                check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
            }
        }
        Fact::RetryEvidenceRecorded { job, .. }
            if coord.view().job(job).is_some_and(|rec| !rec.cancel_requested) =>
        {
            let retried = retry_store_write(
                coord,
                |c| c.retry_job(job, accepted.id()),
                |c| {
                    check_step_invariants_with_contexts(&c.view(), c.contexts(), capacity)?;
                    check_store_parity(&c.view(), c.store())
                },
                store_faults_recovered,
            )?;
            if let Fact::JobRetried { superseded, .. } = retried.payload() {
                coord.worker_mut().notify_job_retried(*superseded);
            }
            check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
                .map_err(SimError::Oracle)?;
            check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
        }
        _ => {}
    }
    Ok(())
}

fn sim_kernel_token(seq: u64, ctx: ContextId, tag: GuardTag) -> Option<KernelToken> {
    let origin = symbiote_event_log::EventId::try_new(1, seq).ok()?;
    Some(KernelToken::new(origin, ctx, tag))
}

fn verify_petri_fire_error_boundaries() -> bool {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let t_id = TransitionId::const_new::<1>();
    let missing_tid = TransitionId::const_new::<99>();
    let Ok(t_dup) = Transition::try_atomic(
        t_id,
        vec![
            InputPort::dependency(p1, None),
            InputPort::dependency(p1, Some(TAG_SAME_PLACE_GUARDED)),
        ],
        vec![p2],
        CapabilityId::const_new::<1>(),
    ) else {
        return false;
    };
    let Ok(net) = PetriNet::try_new(vec![p1, p2], vec![t_dup]) else {
        return false;
    };
    let Ok(wf) = WorkflowNet::try_new(net, p1, p2, Vec::new()) else {
        return false;
    };
    let (Some(tok1), Some(tok2), Some(produced)) = (
        sim_kernel_token(1, ContextId::const_new::<10>(), GuardTag::const_new::<1>()),
        sim_kernel_token(2, ContextId::const_new::<20>(), TAG_SAME_PLACE_GUARDED),
        sim_kernel_token(3, ContextId::const_new::<30>(), GuardTag::const_new::<1>()),
    ) else {
        return false;
    };
    let mut marking: Marking<KernelToken> = Marking::empty();
    marking.push(p1, tok1);
    marking.push(p1, tok2);

    let unknown = wf.fire(&marking, missing_tid, &[0, 1], &produced);
    let arity = wf.fire(&marking, t_id, &[0], &produced);
    let oob = wf.fire(&marking, t_id, &[0, 5], &produced);
    let dup = wf.fire(&marking, t_id, &[1, 1], &produced);
    let guard = wf.fire(&marking, t_id, &[1, 0], &produced);
    let valid = wf.fire(&marking, t_id, &[0, 1], &produced);

    matches!(&unknown, Err(FireError::UnknownTransition(_)))
        && unknown.as_ref().is_err_and(|e| !e.to_string().is_empty())
        && matches!(&arity, Err(FireError::InputArityMismatch { .. }))
        && arity.as_ref().is_err_and(|e| !e.to_string().is_empty())
        && matches!(&oob, Err(FireError::TokenIndexOutOfBounds { .. }))
        && oob.as_ref().is_err_and(|e| !e.to_string().is_empty())
        && matches!(&dup, Err(FireError::DuplicateTokenSelection { .. }))
        && dup.as_ref().is_err_and(|e| !e.to_string().is_empty())
        && matches!(&guard, Err(FireError::GuardMismatch { .. }))
        && guard.as_ref().is_err_and(|e| !e.to_string().is_empty())
        && valid.as_ref().is_ok_and(|out| {
            out.consumed().len() == 2
                && out.marking().tokens_at(p2).len() == 1
                && out.clone().into_parts().1.len() == 2
        })
}

fn verify_petri_fire_semantics(wf: &WorkflowNet<CapabilityId, GuardTag>) -> bool {
    let (Some(entry_tok), Some(produced), Some(tok_a), Some(tok_b)) = (
        sim_kernel_token(1, ContextId::const_new::<1>(), GuardTag::const_new::<1>()),
        sim_kernel_token(2, ContextId::const_new::<2>(), GuardTag::const_new::<1>()),
        sim_kernel_token(3, ContextId::const_new::<3>(), GuardTag::const_new::<1>()),
        sim_kernel_token(4, ContextId::const_new::<4>(), GuardTag::const_new::<1>()),
    ) else {
        return false;
    };
    let mut marking: Marking<KernelToken> = Marking::empty();
    marking.push(wf.entry(), entry_tok);

    let Some(first_tid) = wf
        .net()
        .transitions()
        .iter()
        .find(|t| t.inputs().len() == 1 && t.inputs()[0].place() == wf.entry())
        .map(Transition::id)
    else {
        return true;
    };
    if !wf.is_enabled(&marking, first_tid, &[0]) {
        return false;
    }
    let Ok(outcome) = wf.fire(&marking, first_tid, &[0], &produced) else {
        return false;
    };
    let (after_first, consumed) = outcome.into_parts();
    if consumed.len() != 1 {
        return false;
    }

    // Check commutation whenever two input-disjoint single-input transitions are concurrently enabled.
    let enabled: Vec<(TransitionId, PlaceId)> = wf
        .net()
        .transitions()
        .iter()
        .filter(|t| t.inputs().len() == 1 && wf.is_enabled(&after_first, t.id(), &[0]))
        .map(|t| (t.id(), t.inputs()[0].place()))
        .collect();
    if enabled.len() >= 2 && enabled[0].1 != enabled[1].1 {
        let ab = wf
            .fire(&after_first, enabled[0].0, &[0], &tok_a)
            .and_then(|o| wf.fire(o.marking(), enabled[1].0, &[0], &tok_b));
        let ba = wf
            .fire(&after_first, enabled[1].0, &[0], &tok_b)
            .and_then(|o| wf.fire(o.marking(), enabled[0].0, &[0], &tok_a));
        if let (Ok(ab_out), Ok(ba_out)) = (ab, ba)
            && ab_out.marking() != ba_out.marking()
        {
            return false;
        }
    }

    verify_petri_fire_error_boundaries()
}

/// Generate a random valid [`GeneratedWorld`] from `seed`, execute it under
/// bimodal chaos + crash recovery + variable-latency/hostile worker delivery +
/// 15-field replay confluence, and verify differential root-exit `Context`
/// equivalence against an alternate `(Capacity, Ranker)` policy.
///
/// # Errors
///
/// Returns [`SimError`] if world generation, runtime execution, invariant
/// checking, replay confluence, or differential policy equivalence fails.
pub fn run_generated_workflow_chaos(seed: u64) -> Result<GeneratedChaosReport, SimError> {
    let world = generate_world(seed).ok_or(SimError::SessionDidNotComplete(TickKind::Idle))?;
    if !verify_petri_fire_semantics(&world.workflow) {
        return Err(SimError::Oracle(crate::oracle::OracleError::StateMismatch {
            field: "petri_fire_semantics",
        }));
    }
    let chaos_metrics = match world.ranker {
        RankerKind::CausalFifo => {
            execute_generated_with_ranker(&world, world.capacity, &CausalFifoRanker, false)?
        }
        RankerKind::CapabilityPriority => {
            execute_generated_with_ranker(&world, world.capacity, &CapabilityPriorityRanker, false)?
        }
    };

    // Differential reference under flipped Ranker + shifted Capacity with clean profile.
    let alt_cap_idx = GEN_CAPACITIES
        .iter()
        .position(|&c| c == world.capacity)
        .map_or(0, |idx| (idx + 1) % GEN_CAPACITIES.len());
    let alt_capacity = GEN_CAPACITIES[alt_cap_idx];
    let ref_metrics = match world.ranker {
        RankerKind::CausalFifo => {
            execute_generated_with_ranker(&world, alt_capacity, &CapabilityPriorityRanker, true)?
        }
        RankerKind::CapabilityPriority => {
            execute_generated_with_ranker(&world, alt_capacity, &CausalFifoRanker, true)?
        }
    };

    if chaos_metrics.final_context_items != ref_metrics.final_context_items {
        return Err(SimError::Oracle(crate::oracle::OracleError::StateMismatch {
            field: "differential_root_exit_context",
        }));
    }

    Ok(GeneratedChaosReport {
        seed: world.seed,
        capacity: world.capacity,
        ranker: world.ranker,
        profile: world.profile,
        ticks: chaos_metrics.ticks,
        crashes_recovered: chaos_metrics.crashes_recovered,
        store_faults_recovered: chaos_metrics.store_faults_recovered,
        splices_admitted: chaos_metrics.splices_admitted,
        splices_rejected: chaos_metrics.splices_rejected,
        composite_entry_rejections: chaos_metrics.composite_entry_rejections,
        reports_refused: chaos_metrics.reports_refused,
        confluence_trials_passed: chaos_metrics.confluence_trials_passed
            + ref_metrics.confluence_trials_passed,
        differential_policy_verified: true,
        final_context_items: chaos_metrics.final_context_items,
    })
}

/// Reusable `proptest` strategy sampling scheduler [`Capacity`] values across
/// `[1, 2, 3, 4, 8, 16]`.
#[cfg(any(test, feature = "proptest"))]
pub fn arb_capacity() -> impl Strategy<Value = Capacity> {
    prop::sample::select(&GEN_CAPACITIES[..])
}

/// Reusable `proptest` strategy sampling [`RankerKind`].
#[cfg(any(test, feature = "proptest"))]
pub fn arb_ranker_kind() -> impl Strategy<Value = RankerKind> {
    prop_oneof![Just(RankerKind::CausalFifo), Just(RankerKind::CapabilityPriority),]
}

/// Reusable `proptest` strategy constructing valid parametric [`WorkflowNet`]s
/// up to nested composite depth `max_depth` (`0..=3`).
#[cfg(any(test, feature = "proptest"))]
pub fn arb_workflow_net(
    max_depth: usize,
) -> impl Strategy<Value = WorkflowNet<CapabilityId, GuardTag>> {
    let clamped = max_depth.min(3);
    any::<u64>().prop_filter_map("valid generated workflow", move |seed| {
        let mut st = WorldGenState::new(SimSeed(seed));
        st.gen_workflow(0, clamped)
    })
}

/// Reusable `proptest` strategy constructing full [`GeneratedWorld`] instances
/// combining random topologies, bimodal fault profiles, and `(Capacity, Ranker)` pairs.
#[cfg(any(test, feature = "proptest"))]
pub fn arb_generated_world() -> impl Strategy<Value = GeneratedWorld> {
    (
        any::<u64>(),
        crate::fault::arb_fault_profile_bimodal(),
        arb_capacity(),
        arb_ranker_kind(),
        any::<bool>(),
        crate::fault::arb_percent_bimodal(),
    )
        .prop_filter_map(
            "valid generated world",
            |(seed, profile, capacity, ranker, variable_latency, hostile_report_pct)| {
                generate_world(seed).map(|mut world| {
                    world.profile = profile;
                    world.capacity = capacity;
                    world.ranker = ranker;
                    world.variable_latency = variable_latency;
                    world.hostile_report_pct = hostile_report_pct;
                    world
                })
            },
        )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use symbiote_petri::TransitionBody;

    use super::{
        GEN_CAPACITIES, build_high_fanout_splice_child, generate_world,
        run_generated_workflow_chaos,
    };
    use crate::scheduler_stress::RankerKind;

    mod generate_world {
        use super::*;

        #[test]
        fn spans_capacities_rankers_depths_and_all_structural_gadgets() {
            let mut capacities = BTreeSet::new();
            let mut saw_fifo = false;
            let mut saw_cap_prio = false;
            let mut saw_composite = false;
            let mut saw_terminal = false;
            let mut saw_multi_port_same_place = false;
            let mut saw_control_only = false;

            for seed in 1u64..=80 {
                let world = generate_world(seed);
                assert!(world.is_some(), "seed {seed} must generate a valid world");
                if let Some(w) = world {
                    let _ = capacities.insert(w.capacity);
                    match w.ranker {
                        RankerKind::CausalFifo => saw_fifo = true,
                        RankerKind::CapabilityPriority => saw_cap_prio = true,
                    }
                    if w.max_composite_depth > 0 {
                        saw_composite = true;
                    }
                    if !w.workflow.terminals().is_empty() {
                        saw_terminal = true;
                    }
                    for tr in w.workflow.net().transitions() {
                        if matches!(tr.body(), TransitionBody::Composite(_)) {
                            saw_composite = true;
                        }
                        if tr.inputs().iter().all(|p| !p.is_dependency()) {
                            saw_control_only = true;
                        }
                        if tr.inputs().len() == 2
                            && tr.inputs()[0].place() == tr.inputs()[1].place()
                        {
                            saw_multi_port_same_place = true;
                        }
                    }
                }
            }

            assert_eq!(capacities.len(), GEN_CAPACITIES.len());
            assert!(saw_fifo);
            assert!(saw_cap_prio);
            assert!(saw_composite);
            assert!(saw_terminal);
            assert!(saw_multi_port_same_place);
            assert!(saw_control_only);
        }

        #[test]
        fn high_fanout_splice_child_triggers_output_port_limit_exceeded_on_two_output_target() {
            let parent = super::super::build_two_terminal_side_branch(
                symbiote_kernel::CapabilityId::const_new::<1>(),
                symbiote_kernel::CapabilityId::const_new::<2>(),
            );
            let child =
                build_high_fanout_splice_child(symbiote_kernel::CapabilityId::const_new::<3>());
            assert!(parent.is_some());
            assert!(child.is_some());
            if let (Some(p), Some(c)) = (parent, child) {
                let res = p.splice(symbiote_petri::TransitionId::const_new::<2>(), &c);
                assert!(matches!(
                    res,
                    Err(symbiote_petri::SpliceError::OutputPortLimitExceeded {
                        count: 65,
                        max: 64,
                        ..
                    })
                ));
            }
        }
    }

    mod run_generated_workflow_chaos {
        use super::*;

        #[test]
        fn fifty_generated_worlds_converge_under_bimodal_chaos_and_differential_policies() {
            let mut total_admitted = 0usize;
            let mut total_rejected = 0usize;
            let mut total_comp_rejected = 0usize;
            let mut total_refused = 0usize;
            let mut total_crashes = 0usize;
            let mut total_store_faults = 0usize;

            for seed in 1u64..=50 {
                let report = run_generated_workflow_chaos(seed);
                assert!(report.is_ok(), "seed {seed} failed: {report:?}");
                if let Ok(rep) = report {
                    assert!(rep.differential_policy_verified);
                    assert!(rep.confluence_trials_passed >= 16);
                    assert!(rep.ticks > 0);
                    assert_ne!(rep.final_context_items, Vec::<String>::new());
                    total_admitted += rep.splices_admitted;
                    total_rejected += rep.splices_rejected;
                    total_comp_rejected += rep.composite_entry_rejections;
                    total_refused += rep.reports_refused;
                    total_crashes += rep.crashes_recovered;
                    total_store_faults += rep.store_faults_recovered;
                }
            }

            assert!(total_admitted > 0, "expected valid splices to be admitted");
            assert!(total_rejected > 0, "expected adversarial splices to be rejected");
            assert!(
                total_comp_rejected > 0,
                "expected divergent composite overflow rejections to be admitted"
            );
            assert!(total_refused > 0, "expected hostile/stale reports to be refused");
            assert!(total_crashes > 0, "expected mid-flight crashes to be recovered");
            assert!(total_store_faults > 0, "expected transient store faults to be recovered");
        }
    }
}

#[cfg(test)]
mod proptests {
    use proptest::prelude::*;

    use super::{arb_generated_world, arb_workflow_net, run_generated_workflow_chaos};

    mod arb_workflow_net {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn always_generates_valid_non_empty_workflow_net(
                wf in arb_workflow_net(3),
            ) {
                prop_assert!(!wf.net().places().is_empty());
                prop_assert!(!wf.net().transitions().is_empty());
                prop_assert_ne!(wf.entry(), wf.exit());
            }
        }
    }

    mod run_generated_workflow_chaos {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn is_seed_deterministic_and_policy_equivalent(seed in any::<u64>()) {
                let first = run_generated_workflow_chaos(seed);
                let second = run_generated_workflow_chaos(seed);
                prop_assert_eq!(&first, &second);
                prop_assert!(first.is_ok(), "seed {seed} failed: {first:?}");
            }

            #[test]
            fn arb_generated_world_preserves_valid_fault_and_capacity_bounds(
                world in arb_generated_world(),
            ) {
                prop_assert!(world.capacity.as_usize() >= 1);
                prop_assert!(world.hostile_report_pct.as_u8() <= 100);
                prop_assert!(!world.workflow.net().transitions().is_empty());
            }
        }
    }
}
