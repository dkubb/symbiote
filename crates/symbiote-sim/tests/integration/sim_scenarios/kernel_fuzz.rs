//! Kernel-level command fuzzing, cached-vs-fresh join-path differential checks,
//! and precondition-aware targeted refusal fuzzing over realistic session prefixes.

#[path = "kernel_fuzz/join_paths.rs"]
mod join_paths;
#[path = "kernel_fuzz/targeted.rs"]
mod targeted;

use symbiote_atlas::sequence;
use symbiote_context::{Context, ContextId, ContextStore};
use symbiote_event_log::{Accepted, EventId, Proposal};
use symbiote_kernel::{
    ArtifactDigest, CapabilityId, Command, CompositeEntryRejectionReason, EpochMillis,
    ExecutionState, Fact, FailureKind, JobId, JobPhase, RetryEvidenceCount, RetrySafetyEvidence,
    RetryWitnessId, RevisionId, ScopeInstanceId, SessionId, SessionRunSalt,
};
use symbiote_petri::{GuardTag, TransitionId, WorkflowNet};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogStore, InMemoryEventLogStore, TickOutcome,
};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};
use symbiote_sim::{
    FaultProfile, OracleError, SimError, SimRng, SimSeed, SimWorker, StateFingerprint,
    check_step_invariants_with_contexts, generate_world,
};

use self::join_paths::{check_join_paths, same_contexts};
use self::targeted::{KernelFuzzStats, refusal_kind, run_kernel_targeted_fuzz, state_class};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct KernelFuzzReport {
    accepted: usize,
    refused: usize,
}

struct Pools {
    jobs: Vec<JobId>,
    scopes: Vec<ScopeInstanceId>,
    transitions: Vec<TransitionId>,
    events: Vec<EventId>,
    contexts: Vec<ContextId>,
    caps: Vec<CapabilityId>,
}

fn pick<T: Copy>(rng: &mut SimRng, pool: &[T], fallback: T) -> T {
    if pool.is_empty() { fallback } else { pool[rng.next_usize_below(pool.len())] }
}

fn any_rejection_reason(rng: &mut SimRng) -> CompositeEntryRejectionReason {
    match rng.next_usize_below(3) {
        0 => CompositeEntryRejectionReason::ContextLimitExceeded,
        1 => CompositeEntryRejectionReason::RecordTooLarge,
        _ => CompositeEntryRejectionReason::InvalidRecord,
    }
}

fn any_deadline(rng: &mut SimRng) -> Option<EpochMillis> {
    match rng.next_usize_below(8) {
        0..=2 => None,
        3 => Some(EpochMillis::from_millis(0)),
        4 => Some(EpochMillis::from_millis(u64::MAX)),
        _ => Some(EpochMillis::from_millis(1_700_000_000_000 + rng.next_u64() % 10_000_000)),
    }
}

fn any_producer_descriptor(rng: &mut SimRng) -> Option<ArtifactDigest> {
    if rng.chance_percent(75) {
        return None;
    }
    ArtifactDigest::from_bytes(&rng.next_u64().to_le_bytes()).ok()
}

fn any_run_salt(rng: &mut SimRng) -> Option<SessionRunSalt> {
    match rng.next_usize_below(4) {
        0 | 1 => None,
        2 => Some(SessionRunSalt::const_new::<1>()),
        _ => core::num::NonZeroU64::new(1 + rng.next_u64() % (i64::MAX as u64))
            .and_then(|n| SessionRunSalt::try_new(n).ok()),
    }
}

fn fresh_u64(rng: &mut SimRng) -> u64 {
    1 + u64::try_from(rng.next_usize_below(64)).unwrap_or(0)
}

#[allow(clippy::too_many_lines, reason = "uniform 19-variant command fuzz dispatch")]
fn random_command(
    rng: &mut SimRng,
    pools: &Pools,
    state: &ExecutionState,
    fallback_wf: &WorkflowNet<CapabilityId, GuardTag>,
) -> Command {
    let job = |rng: &mut SimRng| {
        if rng.chance_percent(10) {
            JobId::try_from_u64(fresh_u64(rng) + 500).unwrap_or(JobId::const_new::<1>())
        } else {
            pick(rng, &pools.jobs, JobId::const_new::<1>())
        }
    };
    let scope = |rng: &mut SimRng| {
        if rng.chance_percent(10) {
            ScopeInstanceId::try_from_u64(fresh_u64(rng) + 500)
                .unwrap_or(ScopeInstanceId::const_new::<1>())
        } else {
            pick(rng, &pools.scopes, ScopeInstanceId::const_new::<1>())
        }
    };
    let tr = |rng: &mut SimRng| pick(rng, &pools.transitions, TransitionId::const_new::<1>());
    let ev = |rng: &mut SimRng| {
        pick(rng, &pools.events, EventId::try_new(1, 1).ok().unwrap_or_else(|| pools.events[0]))
    };
    let ctx = |rng: &mut SimRng| pick(rng, &pools.contexts, ContextId::const_new::<1>());
    let indices = |rng: &mut SimRng| -> Vec<usize> {
        (0..rng.next_usize_below(3)).map(|_| rng.next_usize_below(3)).collect()
    };
    let tag = |rng: &mut SimRng| {
        GuardTag::try_from_u16(1 + u16::try_from(rng.next_usize_below(4)).unwrap_or(0))
            .unwrap_or(GuardTag::const_new::<1>())
    };
    let reason = |rng: &mut SimRng| match rng.next_usize_below(4) {
        0 => FailureKind::CapabilityError,
        1 => FailureKind::ValidationRejected,
        2 => FailureKind::TimedOut,
        _ => FailureKind::Cancelled,
    };
    let next_rev = state.view().highest_revision().next().unwrap_or(RevisionId::const_new::<1>());
    match rng.next_usize_below(19) {
        0 => Command::CreateJob {
            scope: scope(rng),
            job: job(rng),
            transition: tr(rng),
            selected_indices: indices(rng),
        },
        1 => Command::EnterComposite {
            parent_scope: scope(rng),
            child_scope: scope(rng),
            transition: tr(rng),
            selected_indices: indices(rng),
            entry_context_id: ctx(rng),
        },
        2 => Command::RejectCompositeEntry {
            parent_scope: scope(rng),
            transition: tr(rng),
            selected_indices: indices(rng),
            reason: any_rejection_reason(rng),
        },
        3 => Command::ExitComposite {
            child_scope: scope(rng),
            exit_token_index: rng.next_usize_below(3),
        },
        4 => Command::SubmitJob {
            job: job(rng),
            deadline_epoch_ms: any_deadline(rng),
            producer_descriptor_id: any_producer_descriptor(rng),
        },
        5 => Command::MarkRunning { job: job(rng) },
        6 => Command::MarkInDoubt { job: job(rng) },
        7 => Command::ReconcileRunning { job: job(rng) },
        8 => Command::RecordRetryEvidence {
            job: job(rng),
            evidence: if rng.chance_percent(50) {
                RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>())
            } else {
                RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<8>())
            },
        },
        9 => Command::RetryJob {
            superseded: job(rng),
            replacement: job(rng),
            evidence_event: ev(rng),
        },
        10 => Command::RequestCancel { job: job(rng) },
        11 => {
            let j = job(rng);
            let request = state.view().cancel_requested_event(j);
            let cancel_event = match request {
                Some(req) if rng.chance_percent(50) => req,
                _ => ev(rng),
            };
            Command::AcknowledgeCancel { job: j, cancel_event }
        }
        12 => Command::ReportSuccess {
            job: job(rng),
            outcome: tag(rng),
            output_context_id: ctx(rng),
            proposed_expansion: if rng.chance_percent(30) {
                sequence(vec![pick(rng, &pools.caps, CapabilityId::const_new::<1>())]).ok()
            } else {
                None
            },
        },
        13 => Command::ReportFailure { job: job(rng), reason: reason(rng) },
        14 => Command::RecordLateNotification { job: job(rng), detail: "fuzz".to_owned() },
        15 => Command::AdmitSplice {
            scope: scope(rng),
            source_result_event: ev(rng),
            new_revision: if rng.chance_percent(80) {
                next_rev
            } else {
                RevisionId::const_new::<1>()
            },
        },
        16 => Command::RejectSplice { scope: scope(rng), source_result_event: ev(rng) },
        17 => Command::StartSession {
            session: SessionId::const_new::<2>(),
            workflow: sequence(vec![pick(rng, &pools.caps, CapabilityId::const_new::<1>())])
                .unwrap_or_else(|_| fallback_wf.clone()),
            initial_context_id: ctx(rng),
            entry_outcome: tag(rng),
            run_salt: any_run_salt(rng),
        },
        _ => Command::ReportSuccess {
            job: job(rng),
            outcome: tag(rng),
            output_context_id: ContextId::try_from_u64(9_999)
                .unwrap_or(ContextId::const_new::<1>()),
            proposed_expansion: None,
        },
    }
}

fn collect_pools(accepted: &[Accepted<Fact>], contexts: &ContextStore<String>) -> Pools {
    let mut pools = Pools {
        jobs: vec![],
        scopes: vec![],
        transitions: vec![],
        events: vec![],
        contexts: vec![],
        caps: vec![],
    };
    for ev in accepted {
        pools.events.push(ev.id());
        match ev.payload() {
            Fact::JobCreated { scope, job, transition, .. } => {
                pools.jobs.push(*job);
                pools.scopes.push(*scope);
                pools.transitions.push(*transition);
            }
            Fact::CompositeEntered { parent_scope, child_scope, transition, .. } => {
                pools.scopes.push(*parent_scope);
                pools.scopes.push(*child_scope);
                pools.transitions.push(*transition);
            }
            Fact::JobRetried { replacement, .. } => pools.jobs.push(*replacement),
            Fact::SessionStarted { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::RetryEvidenceRecorded { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. } => {}
        }
    }
    pools.contexts = contexts.entries().into_iter().map(|(id, _)| id).collect();
    pools
}

struct GuidedSnapshot {
    max_scope: u64,
    fresh_job: JobId,
    jobs: Vec<(JobId, JobPhase)>,
    terminal: Vec<JobId>,
    cancellable: Vec<JobId>,
    acknowledgeable: Vec<JobId>,
    provable: Vec<JobId>,
    retryable: Vec<(JobId, EventId)>,
}

fn build_guided_snapshot(pools: &Pools, state: &ExecutionState) -> Option<GuidedSnapshot> {
    let view = state.view();
    let mut max_job = 0u64;
    let mut max_scope = 0u64;
    for ev in view.event_log().accepted() {
        match ev.payload() {
            Fact::JobCreated { job, scope, .. } => {
                max_job = max_job.max(job.as_u64());
                max_scope = max_scope.max(scope.as_u64());
            }
            Fact::JobRetried { replacement, .. } => max_job = max_job.max(replacement.as_u64()),
            Fact::CompositeEntered { child_scope, .. } => {
                max_scope = max_scope.max(child_scope.as_u64());
            }
            Fact::RetryEvidenceRecorded { .. }
            | Fact::SessionStarted { .. }
            | Fact::CompositeEntryRejected { .. }
            | Fact::CompositeExited { .. }
            | Fact::JobSubmitted { .. }
            | Fact::JobRunning { .. }
            | Fact::JobInDoubt { .. }
            | Fact::CancelRequested { .. }
            | Fact::CancelAcknowledged { .. }
            | Fact::JobSucceeded { .. }
            | Fact::JobFailed { .. }
            | Fact::JobCancelled { .. }
            | Fact::LateNotificationRecorded { .. }
            | Fact::SpliceAdmitted { .. }
            | Fact::SpliceRejected { .. }
            | Fact::AdmissionsPaused { .. }
            | Fact::AdmissionsResumed { .. }
            | Fact::SteeringGuidanceQueued { .. }
            | Fact::SessionCompleted { .. }
            | Fact::SessionCancelled { .. }
            | Fact::ContextUpdated { .. } => {}
        }
    }
    let mut jobs = Vec::new();
    let mut terminal = Vec::new();
    for &j in &pools.jobs {
        if let Some(rec) = view.job(j) {
            jobs.push((j, rec.phase()));
            if matches!(rec.phase(), JobPhase::Retried | JobPhase::Failed | JobPhase::Cancelled) {
                terminal.push(j);
            }
        }
    }
    let cancel_asked =
        |job: &JobId| view.job(*job).is_some_and(symbiote_kernel::JobRecord::is_cancel_requested);
    let cancellable = jobs
        .iter()
        .filter(|(j, p)| matches!(p, JobPhase::Submitted | JobPhase::Running) && !cancel_asked(j))
        .map(|(j, _)| *j)
        .collect();
    let acknowledgeable = jobs
        .iter()
        .filter(|(j, p)| *p == JobPhase::Running && cancel_asked(j))
        .map(|(j, _)| *j)
        .collect();
    let provable = jobs
        .iter()
        .filter(|(j, p)| {
            let full =
                view.retry_evidence_count(*j).is_none_or(|count| count >= RetryEvidenceCount::MAX);
            *p == JobPhase::InDoubt && !cancel_asked(j) && !full
        })
        .map(|(j, _)| *j)
        .collect();
    let retryable = jobs
        .iter()
        .filter(|(j, _)| !cancel_asked(j))
        .flat_map(|&(j, _)| view.current_retry_evidence(j).iter().map(move |&ev| (j, ev)))
        .collect();
    Some(GuidedSnapshot {
        max_scope,
        fresh_job: JobId::try_from_u64(max_job + 1 + 400)?,
        jobs,
        terminal,
        cancellable,
        acknowledgeable,
        provable,
        retryable,
    })
}

#[allow(clippy::too_many_lines, reason = "uniform 16-family state-aware command dispatch")]
fn guided_command(
    rng: &mut SimRng,
    pools: &Pools,
    state: &ExecutionState,
    contexts: &ContextStore<String>,
    dead: &mut bool,
) -> Option<Command> {
    let view = state.view();
    let snap = build_guided_snapshot(pools, state)?;
    let in_phase = |rng: &mut SimRng, phases: &[JobPhase]| -> Option<JobId> {
        let c: Vec<JobId> =
            snap.jobs.iter().filter(|(_, p)| phases.contains(p)).map(|(j, _)| *j).collect();
        (!c.is_empty()).then(|| c[rng.next_usize_below(c.len())])
    };
    let has = |ps: &[JobPhase]| snap.jobs.iter().any(|(_, p)| ps.contains(p));
    let ctx = pick(rng, &pools.contexts, ContextId::const_new::<1>());
    let next_rev = view.highest_revision().next().unwrap_or(RevisionId::const_new::<1>());
    let ready_atomic = view.ready_atomic_transitions();
    let ready_entries = view.ready_composite_entries();
    let ready_exits = view.ready_composite_exits();
    let pending = view.pending_expansions();
    let enabled: Vec<usize> = (0..16usize)
        .filter(|f| match f {
            0 => !ready_atomic.is_empty(),
            1 | 2 => !ready_entries.is_empty(),
            3 => !ready_exits.is_empty(),
            4 | 5 => !pending.is_empty(),
            6 => has(&[JobPhase::Created]),
            7 => has(&[JobPhase::Submitted]),
            8 => has(&[JobPhase::Submitted, JobPhase::Running]),
            9 => has(&[JobPhase::InDoubt]),
            10 => !snap.provable.is_empty(),
            11 => !snap.retryable.is_empty(),
            12 => !snap.cancellable.is_empty(),
            13 => !snap.acknowledgeable.is_empty(),
            14 => has(&[JobPhase::Running]),
            _ => !snap.terminal.is_empty(),
        })
        .collect();
    *dead = !enabled.iter().any(|&f| f != 15);
    if enabled.is_empty() {
        return None;
    }
    match enabled[rng.next_usize_below(enabled.len())] {
        0 => {
            let r = ready_atomic.get(rng.next_usize_below(ready_atomic.len().max(1)))?.clone();
            Some(Command::CreateJob {
                scope: r.scope,
                job: snap.fresh_job,
                transition: r.transition,
                selected_indices: r.selected_indices,
            })
        }
        1 | 2 => {
            let r = ready_entries.get(rng.next_usize_below(ready_entries.len().max(1)))?.clone();
            if rng.chance_percent(70) {
                let input = view.derive_composite_entry_input(&r, contexts).ok()?;
                let entry_context_id = contexts.find_id(&input.context).unwrap_or(ctx);
                let child = ScopeInstanceId::try_from_u64(snap.max_scope + 1 + 400)?;
                Some(Command::EnterComposite {
                    parent_scope: r.scope,
                    child_scope: child,
                    transition: r.transition,
                    selected_indices: r.selected_indices,
                    entry_context_id,
                })
            } else {
                Some(Command::RejectCompositeEntry {
                    parent_scope: r.scope,
                    transition: r.transition,
                    selected_indices: r.selected_indices,
                    reason: any_rejection_reason(rng),
                })
            }
        }
        3 => {
            let (child_scope, exit_token_index) =
                *ready_exits.get(rng.next_usize_below(ready_exits.len().max(1)))?;
            Some(Command::ExitComposite { child_scope, exit_token_index })
        }
        4 | 5 => {
            let (scope, source_result_event) =
                *pending.get(rng.next_usize_below(pending.len().max(1)))?;
            if rng.chance_percent(70) {
                Some(Command::AdmitSplice { scope, source_result_event, new_revision: next_rev })
            } else {
                Some(Command::RejectSplice { scope, source_result_event })
            }
        }
        6 => Some(Command::SubmitJob {
            job: in_phase(rng, &[JobPhase::Created])?,
            deadline_epoch_ms: any_deadline(rng),
            producer_descriptor_id: any_producer_descriptor(rng),
        }),
        7 => Some(Command::MarkRunning { job: in_phase(rng, &[JobPhase::Submitted])? }),
        8 => Some(Command::MarkInDoubt {
            job: in_phase(rng, &[JobPhase::Submitted, JobPhase::Running])?,
        }),
        9 => Some(Command::ReconcileRunning { job: in_phase(rng, &[JobPhase::InDoubt])? }),
        10 => Some(Command::RecordRetryEvidence {
            job: snap.provable[rng.next_usize_below(snap.provable.len())],
            evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<7>()),
        }),
        11 => {
            let (superseded, evidence_event) =
                snap.retryable[rng.next_usize_below(snap.retryable.len())];
            Some(Command::RetryJob { superseded, replacement: snap.fresh_job, evidence_event })
        }
        12 => Some(Command::RequestCancel {
            job: snap.cancellable[rng.next_usize_below(snap.cancellable.len())],
        }),
        13 => {
            let job = snap.acknowledgeable[rng.next_usize_below(snap.acknowledgeable.len())];
            let cancel_event = view.cancel_requested_event(job)?;
            Some(Command::AcknowledgeCancel { job, cancel_event })
        }
        14 => {
            let job = in_phase(rng, &[JobPhase::Running])?;
            if rng.chance_percent(80) {
                let outcome =
                    GuardTag::try_from_u16(1 + u16::try_from(rng.next_usize_below(3)).unwrap_or(0))
                        .unwrap_or(GuardTag::const_new::<1>());
                let proposed_expansion = if rng.chance_percent(25) {
                    sequence(vec![pick(rng, &pools.caps, CapabilityId::const_new::<1>())]).ok()
                } else {
                    None
                };
                let output_context_id = match state.derive_effective_input(job, contexts) {
                    Ok(eff) if rng.chance_percent(90) => {
                        let base = eff.context().items().to_vec();
                        let ext: Vec<ContextId> = contexts
                            .entries()
                            .into_iter()
                            .filter(|(_, c)| c.items().starts_with(&base))
                            .map(|(id, _)| id)
                            .collect();
                        if ext.is_empty() { ctx } else { ext[rng.next_usize_below(ext.len())] }
                    }
                    _ => ctx,
                };
                Some(Command::ReportSuccess { job, outcome, output_context_id, proposed_expansion })
            } else {
                Some(Command::ReportFailure { job, reason: FailureKind::CapabilityError })
            }
        }
        _ => {
            let job = *snap.terminal.get(rng.next_usize_below(snap.terminal.len().max(1)))?;
            Some(Command::RecordLateNotification { job, detail: "fuzz".to_owned() })
        }
    }
}

#[allow(clippy::too_many_lines, reason = "linear prefix-replay and command-fuzz driver")]
fn run_kernel_command_fuzz_stats(
    seed: u64,
    fuzz_stats: &mut KernelFuzzStats,
) -> Result<KernelFuzzReport, SimError> {
    let Some(world) = generate_world(seed) else {
        return Ok(KernelFuzzReport::default());
    };
    let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
    for (&cap, behavior) in &world.behaviors {
        let _prev = worker.register_capability(cap, behavior.clone());
    }
    for (cap, marker, tag) in &world.context_outcomes {
        let _prev = worker.register_context_outcome(*cap, marker.clone(), *tag);
    }
    for (cap, exp) in &world.scope_expansions {
        let _prev = worker.register_scope_expansion(*cap, exp.clone());
    }
    let caps: Vec<CapabilityId> = world.behaviors.keys().copied().collect();
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        world.catalog.clone(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<4>(), CausalFifoRanker),
        ContextStore::new(),
    );
    let init = Context::try_new(vec!["gen-root".to_owned()]).unwrap_or_default();
    if coord
        .start_session(
            SessionId::const_new::<1>(),
            world.workflow.clone(),
            init,
            GuardTag::const_new::<1>(),
        )
        .is_err()
    {
        return Ok(KernelFuzzReport::default());
    }
    for _ in 0..4096 {
        match coord.tick() {
            Ok(TickOutcome::Completed(_) | TickOutcome::Stuck(_) | TickOutcome::Idle) | Err(_) => {
                break;
            }
            Ok(TickOutcome::Blocked(_)) => {
                let _delivered = coord.worker_mut().step_delivery();
            }
            Ok(TickOutcome::Progressed(acc)) => {
                if let Fact::RetryEvidenceRecorded { job, .. } = acc.payload() {
                    drop(coord.retry_job(*job, acc.id()));
                }
            }
            Ok(TickOutcome::ReportRefused { .. } | TickOutcome::ReportDropped { .. }) => {}
        }
    }
    let Ok(snapshot) = coord.store().load_snapshot() else {
        return Ok(KernelFuzzReport::default());
    };
    let contexts = coord.contexts().clone();
    let copy = same_contexts(&contexts)?;
    let mut pools = collect_pools(&snapshot.accepted, &contexts);
    pools.caps = caps;
    let max_cap = Capacity::const_new::<1024>();
    let mut rng = SimRng::from_u64(seed ^ 0x6b3a_51f2_0d9e_44c1);
    let mut report = KernelFuzzReport::default();
    let mut seq = 1_000_000u64;
    let mut budget = 6 * 32usize;
    while budget > 0 {
        let cut = rng.next_usize_below(snapshot.accepted.len() + 1);
        let Ok(mut state) =
            ExecutionState::replay_with_contexts(&snapshot.accepted[..cut], &contexts)
        else {
            return Err(SimError::Oracle(OracleError::StateMismatch {
                field: "kernel_fuzz_prefix_replay",
            }));
        };
        for _ in 0..32 {
            if budget == 0 {
                break;
            }
            budget -= 1;
            seq += 1;
            let Ok(id) = EventId::try_new(3, seq) else { break };
            let mut dead = false;
            let cmd = if rng.chance_percent(70)
                && let Some(c) = guided_command(&mut rng, &pools, &state, &contexts, &mut dead)
            {
                c
            } else {
                random_command(&mut rng, &pools, &state, &world.workflow)
            };
            if dead && rng.chance_percent(75) {
                break;
            }
            let before_len = state.view().event_log().accepted().len();
            let mut next = state.clone();
            match next.apply_with_contexts(Proposal::new(id, cmd), &contexts) {
                Ok(_) => {
                    report.accepted += 1;
                    let _new = fuzz_stats.state_classes.insert(state_class(next.view()));
                    check_step_invariants_with_contexts(&next.view(), &contexts, max_cap)
                        .map_err(SimError::Oracle)?;
                    state = next;
                }
                Err(err) => {
                    report.refused += 1;
                    let _new = fuzz_stats.refusal_kinds.insert(refusal_kind(&err));
                    if err.to_string().is_empty() {
                        return Err(SimError::Oracle(OracleError::StateMismatch {
                            field: "kernel_fuzz_display",
                        }));
                    }
                    let replayed = ExecutionState::replay_with_contexts(
                        next.view().event_log().accepted(),
                        &contexts,
                    )
                    .map_err(|e| SimError::Oracle(OracleError::ReplayFailed(e)))?;
                    let base = ExecutionState::replay_with_contexts(
                        state.view().event_log().accepted(),
                        &contexts,
                    )
                    .map_err(|e| SimError::Oracle(OracleError::ReplayFailed(e)))?;
                    if next.view().event_log().accepted().len() != before_len
                        || StateFingerprint::from_view(&replayed.view())
                            != StateFingerprint::from_view(&base.view())
                    {
                        return Err(SimError::Oracle(OracleError::StateMismatch {
                            field: "kernel_fuzz_refusal_mutated",
                        }));
                    }
                    if rng.chance_percent(25) {
                        state = next;
                    }
                }
            }
        }
        check_join_paths(&state, &pools.jobs, &contexts, &copy)?;
    }
    Ok(report)
}

#[test]
fn kernel_command_fuzz_and_join_paths_preserve_replay_and_lineage_parity() {
    let mut stats = KernelFuzzStats::default();
    let mut accepted = 0usize;
    let mut refused = 0usize;
    for seed in 1u64..=12 {
        let rep = run_kernel_command_fuzz_stats(seed, &mut stats);
        assert!(rep.is_ok(), "kernel command fuzz seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            accepted += r.accepted;
            refused += r.refused;
        }
    }
    assert!(accepted > 50, "expected >50 accepted fuzz commands, got {accepted}");
    assert!(refused > 100, "expected >100 refused fuzz commands, got {refused}");
    assert!(
        stats.refusal_kinds.len() >= 10,
        "expected >=10 distinct refusal kinds, got {}",
        stats.refusal_kinds.len()
    );
}

#[test]
fn kernel_targeted_precondition_fuzz_exercises_broad_refusal_and_recovery_matrix() {
    let mut all_refusals = std::collections::BTreeSet::new();
    let mut accepted = 0usize;
    let mut refused = 0usize;
    for seed in 1u64..=8 {
        let rep = run_kernel_targeted_fuzz(seed);
        assert!(rep.is_ok(), "kernel targeted fuzz seed {seed} failed: {rep:?}");
        if let Ok(stats) = rep {
            accepted += stats.accepted;
            refused += stats.refused;
            all_refusals.extend(stats.refusal_kinds);
        }
    }
    assert!(accepted > 100, "expected >100 accepted targeted commands, got {accepted}");
    assert!(refused > 100, "expected >100 refused targeted commands, got {refused}");
    assert!(
        all_refusals.len() >= 25,
        "expected >=25 distinct refusal kinds, got {}: {all_refusals:?}",
        all_refusals.len()
    );
}

/// Check one kernel command fuzz seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_command_seed(seed: u64) -> Result<(), SimError> {
    run_kernel_command_fuzz_stats(seed, &mut KernelFuzzStats::default()).map(drop)
}

/// Check one targeted kernel fuzz seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_targeted_seed(seed: u64) -> Result<(), SimError> {
    run_kernel_targeted_fuzz(seed).map(drop)
}
