//! Differential `symbiote-scheduler` plan, ranker, and validated-batch reference model.

use std::collections::BTreeSet;

use symbiote_context::{Context, ContextId, ContextStore};
use symbiote_event_log::{CausalDepth, EventId};
use symbiote_kernel::{
    CapabilityId, CreatedJobSummary, ExecutionView, Fact, JobId, KernelToken, ROOT_SCOPE_ID,
    RevisionId, ScopeInstanceId, SessionId, UnmatchedDataToken,
};
use symbiote_petri::{ColoredToken, GuardTag, PlaceId, TransitionId};
use symbiote_runtime::{Coordinator, DeterministicEnv, InMemoryEventLogStore, TickOutcome};
use symbiote_scheduler::{
    CapabilityPriorityRanker, Capacity, CausalFifoRanker, DispositionKind, MAX_SELECTED_BATCH,
    Ranker, SchedulerPolicy, SelectedBatch, SelectedBatchError, SessionDisposition,
    UnmatchedTokenBatch, UnmatchedTokenBatchError, plan_submissions, rank_created_jobs,
    verify_ranked_prefix,
};
use symbiote_sim::{
    FaultProfile, OracleError, SimError, SimRng, SimSeed, SimWorker, generate_world,
};

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn ref_rank<K: Ord>(
    jobs: &[CreatedJobSummary],
    key: impl Fn(&CreatedJobSummary) -> K,
) -> Vec<JobId> {
    let mut v: Vec<(K, CausalDepth, JobId)> =
        jobs.iter().map(|j| (key(j), j.causal_depth, j.job_id)).collect();
    v.sort();
    v.into_iter().map(|(_, _, id)| id).collect()
}

fn check_policy<R: Ranker>(
    rng: &mut SimRng,
    view: ExecutionView<'_>,
    policy: &SchedulerPolicy<R>,
    ranked_ref: &[JobId],
) -> Result<(), SimError> {
    let created = view.created_jobs();
    let mut shuffled = created.clone();
    rng.shuffle(&mut shuffled);
    let ranked = rank_created_jobs(&shuffled, policy.ranker());
    if ranked != ranked_ref {
        return Err(fail("t0_sched_rank"));
    }
    let cap = policy.capacity().as_usize();
    let admitted = view.admission_count();
    let available = cap.saturating_sub(admitted);
    let unmatched = view.unmatched_guarded_tokens();
    let ready = !view.ready_atomic_transitions().is_empty()
        || !view.ready_composite_entries().is_empty()
        || !view.ready_composite_exits().is_empty()
        || !view.pending_expansions().is_empty();
    let got = plan_submissions(&view, policy);
    let ok = match &got {
        SessionDisposition::Selected(b) => {
            !created.is_empty()
                && available > 0
                && b.as_slice() == &ranked_ref[..available.min(created.len())]
        }
        SessionDisposition::Blocked(_) => {
            (created.is_empty() || available == 0) && (!created.is_empty() || admitted > 0)
        }
        SessionDisposition::Stuck(b) => {
            created.is_empty() && admitted == 0 && !ready && b.as_slice() == unmatched.as_slice()
        }
        SessionDisposition::Waiting => {
            created.is_empty() && admitted == 0 && (unmatched.is_empty() || ready)
        }
    };
    if !ok {
        return Err(fail("t0_sched_disposition"));
    }
    let kind_ok = matches!(
        (&got, got.kind()),
        (SessionDisposition::Selected(_), DispositionKind::Selected)
            | (SessionDisposition::Blocked(_), DispositionKind::Blocked)
            | (SessionDisposition::Stuck(_), DispositionKind::Stuck)
            | (SessionDisposition::Waiting, DispositionKind::Waiting)
    );
    let text = serde_json::to_string(&got).unwrap_or_default();
    if !kind_ok || serde_json::from_str::<SessionDisposition>(&text).ok().as_ref() != Some(&got) {
        return Err(fail("t0_sched_disposition_serde"));
    }
    let max_batch = available.min(created.len());
    let n = rng.next_usize_below(ranked_ref.len() + 2);
    let mut cand: Vec<JobId> = ranked_ref.iter().copied().take(n).collect();
    match rng.next_usize_below(4) {
        0 if cand.len() >= 2 => cand.swap(0, 1),
        1 => cand.push(JobId::try_from_u64(999_999).unwrap_or(JobId::const_new::<1>())),
        2 if !cand.is_empty() => cand.push(cand[0]),
        _ => {}
    }
    let want = cand.len() <= max_batch && ranked_ref.starts_with(&cand);
    if verify_ranked_prefix(&view, policy, &cand) != want {
        return Err(fail("t0_sched_prefix"));
    }
    Ok(())
}

fn check_scheduler_view(rng: &mut SimRng, view: ExecutionView<'_>) -> Result<(), SimError> {
    let created = view.created_jobs();
    let caps = [1usize, 2, 3, 4, 1024];
    let cap = Capacity::try_from_usize(caps[rng.next_usize_below(caps.len())])
        .unwrap_or(Capacity::const_new::<1>());
    let fifo_ref = ref_rank(&created, |_| ());
    check_policy(rng, view, &SchedulerPolicy::new(cap, CausalFifoRanker), &fifo_ref)?;
    let prio_ref = ref_rank(&created, |j| j.capability);
    check_policy(rng, view, &SchedulerPolicy::new(cap, CapabilityPriorityRanker), &prio_ref)
}

fn job(raw: u64) -> JobId {
    JobId::try_from_u64(raw.max(1)).unwrap_or(JobId::const_new::<1>())
}

fn token(rng: &mut SimRng) -> Result<UnmatchedDataToken, SimError> {
    let origin = EventId::try_new(1, 1 + rng.next_u64() % 4).or(Err(fail("t0_sched_eid")))?;
    let t: KernelToken = ColoredToken::new(
        origin,
        ContextId::try_from_u64(1 + rng.next_u64() % 3).unwrap_or(ContextId::const_new::<1>()),
        GuardTag::try_from_u16(1 + u16::try_from(rng.next_usize_below(3)).unwrap_or(0))
            .unwrap_or(GuardTag::const_new::<1>()),
    );
    Ok(UnmatchedDataToken {
        session_id: SessionId::const_new::<1>(),
        scope: if rng.chance_percent(50) {
            ROOT_SCOPE_ID
        } else {
            ScopeInstanceId::try_from_u64(2).unwrap_or(ROOT_SCOPE_ID)
        },
        place: PlaceId::try_from_u16(1 + u16::try_from(rng.next_usize_below(3)).unwrap_or(0))
            .unwrap_or(PlaceId::const_new::<1>()),
        token_index: rng.next_usize_below(3),
        token: t,
    })
}

fn check_batch_types(rng: &mut SimRng) -> Result<(), SimError> {
    let n = match rng.next_usize_below(6) {
        0 => 0,
        1 => MAX_SELECTED_BATCH + rng.next_usize_below(3) - 1,
        _ => rng.next_usize_below(8),
    };
    let space = if rng.chance_percent(50) { 4 } else { 1_000_000 };
    let jobs: Vec<JobId> = (0..n).map(|_| job(1 + rng.next_u64() % space)).collect();
    let want = if jobs.is_empty() {
        Err(SelectedBatchError::Empty)
    } else if jobs.len() > MAX_SELECTED_BATCH {
        Err(SelectedBatchError::TooMany { count: jobs.len(), max: MAX_SELECTED_BATCH })
    } else {
        let mut visited = BTreeSet::new();
        jobs.iter()
            .find(|j| !visited.insert(**j))
            .map_or(Ok(()), |d| Err(SelectedBatchError::DuplicateJobId(*d)))
    };
    match (&want, SelectedBatch::try_new(jobs.clone())) {
        (Ok(()), Ok(b)) => {
            let it: Vec<JobId> = (&b).into_iter().copied().collect();
            let deref: &[JobId] = &b;
            if b.as_slice() != jobs.as_slice()
                || b.as_ref() != jobs.as_slice()
                || deref != jobs.as_slice()
                || it != jobs
                || b.clone().into_vec() != jobs
                || b.into_iter().collect::<Vec<_>>() != jobs
            {
                return Err(fail("t0_sched_batch_accessors"));
            }
        }
        (Err(e), Err(g)) if *e == g => {
            if g.to_string().is_empty() {
                return Err(fail("t0_sched_batch_display"));
            }
        }
        _ => return Err(fail("t0_sched_batch")),
    }
    let text = serde_json::to_string(&jobs).unwrap_or_default();
    if serde_json::from_str::<SelectedBatch>(&text).is_ok() != want.is_ok() {
        return Err(fail("t0_sched_batch_serde"));
    }

    let mut toks = Vec::new();
    for _ in 0..rng.next_usize_below(5) {
        toks.push(token(rng)?);
    }
    let want_u = if toks.is_empty() {
        Err(UnmatchedTokenBatchError::Empty)
    } else {
        let mut visited = BTreeSet::new();
        toks.iter()
            .find(|t| !visited.insert((t.scope, t.place, t.token_index)))
            .map_or(Ok(()), |d| Err(UnmatchedTokenBatchError::DuplicateToken(*d)))
    };
    match (&want_u, UnmatchedTokenBatch::try_new(toks.clone())) {
        (Ok(()), Ok(b)) => {
            let it: Vec<UnmatchedDataToken> = (&b).into_iter().copied().collect();
            let deref: &[UnmatchedDataToken] = &b;
            if b.as_slice() != toks.as_slice()
                || b.as_ref() != toks.as_slice()
                || deref != toks.as_slice()
                || it != toks
                || b.clone().into_vec() != toks
                || b.clone().into_iter().collect::<Vec<_>>() != toks
            {
                return Err(fail("t0_sched_unmatched_accessors"));
            }
            if SessionDisposition::Stuck(b).kind() != DispositionKind::Stuck
                || SessionDisposition::Waiting.kind() != DispositionKind::Waiting
            {
                return Err(fail("t0_sched_kind"));
            }
        }
        (Err(e), Err(g)) if *e == g => {
            if g.to_string().is_empty() {
                return Err(fail("t0_sched_unmatched_display"));
            }
        }
        _ => return Err(fail("t0_sched_unmatched")),
    }
    let utext = serde_json::to_string(&toks).unwrap_or_default();
    if serde_json::from_str::<UnmatchedTokenBatch>(&utext).is_ok() != want_u.is_ok() {
        return Err(fail("t0_sched_unmatched_serde"));
    }
    Ok(())
}

fn check_live_world_views(seed: u64, rng: &mut SimRng) -> Result<usize, SimError> {
    let Some(world) = generate_world(seed) else {
        return Ok(0);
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
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        world.catalog.clone(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(world.capacity, CausalFifoRanker),
        ContextStore::new(),
    );
    let init = Context::try_new(vec!["sched-root".to_owned()]).unwrap_or_default();
    if coord
        .start_session(
            SessionId::const_new::<1>(),
            world.workflow,
            init,
            GuardTag::const_new::<1>(),
        )
        .is_err()
    {
        return Ok(0);
    }
    let mut checked = 0usize;
    for _ in 0..256 {
        check_scheduler_view(rng, coord.view())?;
        checked += 1;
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
    Ok(checked)
}

pub(super) fn run_tier0_sched_model(seed: u64) -> Result<usize, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x7e7a_0b1d_5eed_0004);
    let mut cases = 0usize;
    for _ in 0..24 {
        check_batch_types(&mut rng)?;
        cases += 1;
    }
    let summaries: Vec<CreatedJobSummary> = (0..rng.next_usize_below(12))
        .map(|i| CreatedJobSummary {
            session_id: SessionId::const_new::<1>(),
            job_id: job(1 + u64::try_from(i).unwrap_or(0) * 7 + rng.next_u64() % 5),
            scope: ROOT_SCOPE_ID,
            revision: RevisionId::const_new::<1>(),
            transition: TransitionId::const_new::<1>(),
            capability: CapabilityId::try_from_u16(
                1 + u16::try_from(rng.next_usize_below(3)).unwrap_or(0),
            )
            .unwrap_or(CapabilityId::const_new::<1>()),
            causal_depth: CausalDepth::try_new(u16::try_from(rng.next_usize_below(4)).unwrap_or(0))
                .unwrap_or(CausalDepth::ZERO),
        })
        .collect();
    let mut dedup = BTreeSet::new();
    let summaries: Vec<CreatedJobSummary> =
        summaries.into_iter().filter(|s| dedup.insert(s.job_id)).collect();
    let mut sh = summaries.clone();
    rng.shuffle(&mut sh);
    if rank_created_jobs(&sh, &CapabilityPriorityRanker) != ref_rank(&summaries, |j| j.capability)
        || rank_created_jobs(&sh, &CausalFifoRanker) != ref_rank(&summaries, |_| ())
    {
        return Err(fail("t0_sched_rank_synthetic"));
    }
    cases += check_live_world_views(seed, &mut rng)?;
    Ok(cases)
}
