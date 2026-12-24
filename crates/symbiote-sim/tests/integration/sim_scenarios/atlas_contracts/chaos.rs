//! Atlas combinator, multi-version `PatternCatalog`, `PatternJson` hostile-input,
//! and live `Coordinator` splice-world differential chaos track.

use std::collections::BTreeMap;

use symbiote_atlas::{
    CombinatorError, InMemoryPatternCatalog, JoinerMode, MAX_FAN_OUT_BRANCHES, Pattern,
    PatternCatalog, PatternId, PatternJson, PatternVersion, composite_step, fan_out_join,
    fan_out_join_place_count, guarded_branch, guarded_branch_place_count, sequence,
    sequence_place_count, with_terminal_branch,
};
use symbiote_context::{Context, ContextStore};
use symbiote_kernel::{CapabilityId, Fact, SessionId};
use symbiote_petri::{GuardTag, MAX_PLACES, MAX_TRANSITIONS, WorkflowNet};
use symbiote_runtime::{
    Coordinator, DeterministicEnv, EventLogStore, ExpansionProposal, InMemoryEventLogStore,
    TickOutcome,
};
use symbiote_scheduler::{
    CapabilityPriorityRanker, Capacity, CausalFifoRanker, Ranker, SchedulerPolicy,
};
use symbiote_sim::{
    CapabilityBehavior, FaultProfile, GEN_CAPACITIES, OracleError, Percent, SimError, SimRng,
    SimSeed, SimWorker, check_step_invariants_with_contexts, check_store_parity, compose_serial,
    verify_replay_confluence_with_contexts,
};

type Net = WorkflowNet<CapabilityId, GuardTag>;

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(cond: bool, field: &'static str) -> Result<(), SimError> {
    if cond { Ok(()) } else { Err(fail(field)) }
}

struct Builder {
    rng: SimRng,
    next_cap: u16,
    behaviors: BTreeMap<CapabilityId, CapabilityBehavior>,
    main_caps: Vec<CapabilityId>,
}

impl Builder {
    fn cap(&mut self, main: bool) -> Result<CapabilityId, SimError> {
        self.next_cap += 1;
        let c = CapabilityId::try_from_u16(self.next_cap).ok_or(fail("atlas_cap"))?;
        drop(self.behaviors.insert(c, CapabilityBehavior::ok(format!("a{}", self.next_cap))));
        if main {
            self.main_caps.push(c);
        }
        Ok(c)
    }

    fn tag(n: u16) -> Result<GuardTag, SimError> {
        GuardTag::try_from_u16(n).ok_or(fail("atlas_tag"))
    }

    fn fragment(&mut self, depth: usize) -> Result<Net, SimError> {
        let r = self.rng.next_usize_below(6);
        let net = match r {
            0 => {
                let k = 1 + self.rng.next_usize_below(4);
                let mut caps = Vec::with_capacity(k);
                for _ in 0..k {
                    caps.push(self.cap(true)?);
                }
                sequence(caps)
            }
            1 => {
                let b = 1 + self.rng.next_usize_below(5);
                let s = self.cap(true)?;
                let mut br = Vec::with_capacity(b);
                for _ in 0..b {
                    br.push(self.cap(true)?);
                }
                let j = self.cap(true)?;
                fan_out_join(s, br, j)
            }
            2 => {
                let b = 1 + self.rng.next_usize_below(4);
                let router = self.cap(false)?;
                let mut branches = Vec::with_capacity(b);
                for i in 0..b {
                    let offset = u16::try_from(i).or(Err(fail("atlas_branch_idx")))?;
                    branches.push((Self::tag(50 + offset)?, self.cap(false)?));
                }
                let chosen = branches[self.rng.next_usize_below(b)].0;
                if let Some(beh) = self.behaviors.get_mut(&router) {
                    *beh = beh.clone().with_outcome(chosen);
                }
                let joiner =
                    if self.rng.chance_percent(50) { Some(self.cap(false)?) } else { None };
                guarded_branch(router, branches, joiner)
            }
            3 if depth > 0 => {
                let inner = self.fragment(depth - 1)?;
                composite_step(inner)
            }
            4 => {
                let main = self.cap(true)?;
                let side = self.cap(false)?;
                if let Some(b) = self.behaviors.get_mut(&side) {
                    *b = b.clone().isolated();
                }
                with_terminal_branch(main, side)
            }
            _ => {
                let c = self.cap(true)?;
                sequence(vec![c])
            }
        };
        net.or(Err(fail("atlas_valid_combinator_rejected")))
    }
}

fn check_combinator_errors(rng: &mut SimRng) -> Result<(), SimError> {
    let cap = CapabilityId::const_new::<7>();
    let n = rng.next_usize_below(300);
    match (n, sequence(vec![cap; n])) {
        (0, Err(CombinatorError::EmptySteps)) => {}
        (n, Err(CombinatorError::PlaceLimitExceeded { required, max })) if n + 1 > MAX_PLACES => {
            check((required, max) == (n + 1, MAX_PLACES), "atlas_seq_limit")?;
        }
        (n, Ok(w)) if (1..MAX_PLACES).contains(&n) => {
            check(
                sequence_place_count(n) == Some(w.net().places().len())
                    && w.net().transitions().len() == n,
                "atlas_seq_counts",
            )?;
        }
        _ => return Err(fail("atlas_seq_unexpected")),
    }
    let b = rng.next_usize_below(80);
    match (b, fan_out_join(cap, vec![cap; b], cap)) {
        (0, Err(CombinatorError::EmptyBranches)) => {}
        (b, Err(CombinatorError::BranchLimitExceeded { count, max }))
            if b > MAX_FAN_OUT_BRANCHES =>
        {
            check((count, max) == (b, MAX_FAN_OUT_BRANCHES), "atlas_fan_limit")?;
        }
        (b, Ok(w)) if (1..=MAX_FAN_OUT_BRANCHES).contains(&b) => {
            check(
                fan_out_join_place_count(b) == Some(w.net().places().len())
                    && w.net().transitions().len() == b + 2,
                "atlas_fan_counts",
            )?;
        }
        _ => return Err(fail("atlas_fan_unexpected")),
    }
    let b = [0usize, 1, 2, 254, 255, 256][rng.next_usize_below(6)];
    let joiner = rng.chance_percent(50);
    let dup = rng.chance_percent(30) && b >= 2;
    let mut branches = Vec::with_capacity(b);
    for i in 0..b {
        let raw = if dup && i == 1 {
            1
        } else {
            1 + u16::try_from(i).or(Err(fail("atlas_guard_idx")))?
        };
        branches.push((Builder::tag(raw)?, cap));
    }
    let res = guarded_branch(cap, branches, joiner.then_some(cap));
    let mode = if joiner { JoinerMode::MergedJoiner } else { JoinerMode::DirectExit };
    let max = if joiner { MAX_TRANSITIONS - 2 } else { MAX_TRANSITIONS - 1 };
    match &res {
        Err(CombinatorError::EmptyBranches) => check(b == 0, "atlas_gb_empty")?,
        Err(CombinatorError::BranchLimitExceeded { count, max: m }) => check(
            b > max && *count == b && *m == max && guarded_branch_place_count(b, mode).is_none(),
            "atlas_gb_limit",
        )?,
        Err(CombinatorError::DuplicateGuard(_)) => check(dup && b <= max, "atlas_gb_dup")?,
        Ok(w) => check(
            (1..=max).contains(&b)
                && !dup
                && guarded_branch_place_count(b, mode) == Some(w.net().places().len())
                && w.net().transitions().len() == b + 1 + usize::from(joiner),
            "atlas_gb_ok",
        )?,
        Err(_) => return Err(fail("atlas_gb_unexpected")),
    }
    if let Err(e) = &res {
        check(!e.to_string().is_empty(), "atlas_gb_err_display")?;
    }
    check(!CombinatorError::EmptySteps.to_string().is_empty(), "atlas_empty_display")?;
    check(
        !CombinatorError::PlaceLimitExceeded { required: 1, max: 1 }.to_string().is_empty(),
        "atlas_limit_display",
    )
}

fn check_catalog(patterns: &[(PatternId, PatternVersion, Net)]) -> Result<(), SimError> {
    let mut cat: InMemoryPatternCatalog<CapabilityId, GuardTag> = InMemoryPatternCatalog::default();
    let mut model: BTreeMap<PatternId, BTreeMap<PatternVersion, Net>> = BTreeMap::new();
    check(cat.is_empty(), "atlas_cat_empty")?;
    for (id, v, wf) in patterns {
        let res = cat.register(Pattern::new(id.clone(), *v, wf.clone()));
        let dup = model.get(id).is_some_and(|m| m.contains_key(v));
        check(res.is_err() == dup, "atlas_cat_dup_mismatch")?;
        if let Err(e) = res {
            check(!e.to_string().is_empty(), "atlas_cat_err_display")?;
        } else {
            drop(model.entry(id.clone()).or_default().insert(*v, wf.clone()));
        }
    }
    check(
        cat.len() == model.values().map(BTreeMap::len).sum::<usize>()
            && cat.is_empty() == model.is_empty()
            && cat.list_ids() == model.keys().cloned().collect::<Vec<_>>(),
        "atlas_cat_len_and_ids",
    )?;
    let absent = PatternVersion::try_from_u16(60_000).ok_or(fail("atlas_absent_ver"))?;
    for (id, versions) in &model {
        let latest = versions.last_key_value().map(|(v, w)| (*v, w));
        check(cat.latest(id).map(|p| (p.version(), p.workflow())) == latest, "atlas_cat_latest")?;
        for (v, w) in versions {
            check(cat.get(id, *v).map(Pattern::workflow) == Some(w), "atlas_cat_get")?;
        }
        check(cat.get(id, absent).is_none(), "atlas_cat_absent_ver")?;
    }
    let missing = PatternId::try_new("zz/missing".to_owned()).or(Err(fail("atlas_missing_id")))?;
    check(cat.latest(&missing).is_none(), "atlas_cat_missing")
}

fn check_pattern_json(
    rng: &mut SimRng,
    patterns: &[(PatternId, PatternVersion, Net)],
) -> Result<(), SimError> {
    for (id, v, wf) in patterns.iter().take(4) {
        let p = Pattern::new(id.clone(), *v, wf.clone());
        let json = p.to_json().or(Err(fail("atlas_pjson_to")))?;
        let back: Pattern<CapabilityId, GuardTag> =
            Pattern::from_json(&json).or(Err(fail("atlas_pjson_from")))?;
        check(back == p, "atlas_pjson_rt")?;
        let (bid, bv, bwf) = back.clone().into_parts();
        check((&bid, bv, &bwf) == (id, *v, wf), "atlas_pjson_parts")?;
        check(back.into_workflow() == *wf, "atlas_pjson_into_wf")?;
        let raw = json.as_str().to_owned();
        let hostile = [
            raw.replacen("{\"id\"", "{\"id\":\"dup\",\"id\"", 1),
            raw.replacen("{\"id\"", "{\"extra\":1,\"id\"", 1),
            raw.replacen("\"version\"", "\"vers\"", 1),
            raw.replacen(&format!("\"version\":{}", v.as_inner()), "\"version\":0", 1),
            raw.replacen(&format!("\"id\":\"{}\"", id.as_str()), "\"id\":\"BAD ID\"", 1),
            raw[..raw.len() / 2].to_owned(),
            raw.replacen("\"workflow\"", "\"workflow\":null,\"workflow2\"", 1),
            raw.replace("\"entry\":1", "\"entry\":999"),
            format!(
                "{{\"version\":{},\"workflow\":{}}}",
                v.as_inner(),
                &raw[raw.find("\"workflow\":").map_or(0, |i| i + 11)..raw.len() - 1]
            ),
            "[]".to_owned(),
            "{}".to_owned(),
        ];
        for (hi, h) in hostile.iter().enumerate() {
            let Ok(pj) = PatternJson::try_new(h.clone()) else { continue };
            if hi == 7 && !raw.contains("\"entry\":1") {
                continue;
            }
            check(
                Pattern::<CapabilityId, GuardTag>::from_json(&pj).is_err(),
                "atlas_pjson_hostile_accepted",
            )?;
        }
        let mut chars: Vec<char> = raw.chars().collect();
        let at = rng.next_usize_below(chars.len());
        chars[at] = ['0', '9', '"', ',', '}', 'x', '-'][rng.next_usize_below(7)];
        let m: String = chars.into_iter().collect();
        if let Ok(pj) = PatternJson::try_new(m)
            && let Ok(p2) = Pattern::<CapabilityId, GuardTag>::from_json(&pj)
        {
            let j2 = p2.to_json().or(Err(fail("atlas_pjson_re_to")))?;
            check(Pattern::from_json(&j2).ok() == Some(p2), "atlas_pjson_re_rt")?;
        }
    }
    check(PatternJson::try_new(" {".to_owned()).is_err(), "atlas_pjson_leading_space")
}

struct AtlasWorld {
    workflow: Net,
    catalog: InMemoryPatternCatalog<CapabilityId, GuardTag>,
    behaviors: BTreeMap<CapabilityId, CapabilityBehavior>,
    scope_expansions: Vec<(CapabilityId, ExpansionProposal)>,
    variable_latency: bool,
    hostile_report_pct: Percent,
}

fn drive_atlas_world<R: Ranker>(
    world: &AtlasWorld,
    seed: u64,
    profile: FaultProfile,
    capacity: Capacity,
    ranker: R,
) -> Result<(Vec<String>, usize), SimError> {
    let mut worker = SimWorker::new(SimSeed(seed), profile)
        .with_variable_latency(world.variable_latency)
        .with_hostile_report_pct(world.hostile_report_pct);
    for (&cap, beh) in &world.behaviors {
        let _prev = worker.register_capability(cap, beh.clone());
    }
    for (cap, exp) in &world.scope_expansions {
        let _prev = worker.register_scope_expansion(*cap, exp.clone());
    }
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        world.catalog.clone(),
        worker,
        DeterministicEnv::new(),
        SchedulerPolicy::new(capacity, ranker),
        ContextStore::new(),
    );
    let init = Context::try_new(vec!["atlas-root".to_owned()]).unwrap_or_default();
    drop(
        coord
            .start_session(
                SessionId::const_new::<1>(),
                world.workflow.clone(),
                init,
                GuardTag::const_new::<1>(),
            )
            .map_err(SimError::Runtime)?,
    );
    let mut admitted = 0usize;
    for _ in 0..4096 {
        let outcome = coord.tick().map_err(SimError::Runtime)?;
        check_step_invariants_with_contexts(&coord.view(), coord.contexts(), capacity)
            .map_err(SimError::Oracle)?;
        check_store_parity(&coord.view(), coord.store()).map_err(SimError::Oracle)?;
        match outcome {
            TickOutcome::Completed(exit) => {
                let items = exit
                    .first()
                    .and_then(|t| coord.contexts().get(*t.data()))
                    .map_or_default(|c| c.items().to_vec());
                let snap = coord
                    .store()
                    .load_snapshot()
                    .map_err(|e| SimError::Runtime(symbiote_runtime::RuntimeError::Store(e)))?;
                let _conf =
                    verify_replay_confluence_with_contexts(&snap, coord.contexts(), seed, 6)
                        .map_err(SimError::Oracle)?;
                return Ok((items, admitted));
            }
            TickOutcome::Progressed(acc) => match acc.payload() {
                Fact::SpliceAdmitted { .. } => admitted += 1,
                Fact::RetryEvidenceRecorded { job, .. } => {
                    let retried = coord.retry_job(*job, acc.id()).map_err(SimError::Runtime)?;
                    if let Fact::JobRetried { superseded, .. } = retried.payload() {
                        coord.worker_mut().notify_job_retried(*superseded);
                    }
                }
                Fact::SessionStarted { .. }
                | Fact::JobCreated { .. }
                | Fact::CompositeEntered { .. }
                | Fact::CompositeEntryRejected { .. }
                | Fact::CompositeExited { .. }
                | Fact::JobSubmitted { .. }
                | Fact::JobRunning { .. }
                | Fact::JobInDoubt { .. }
                | Fact::JobRetried { .. }
                | Fact::CancelRequested { .. }
                | Fact::CancelAcknowledged { .. }
                | Fact::JobSucceeded { .. }
                | Fact::JobFailed { .. }
                | Fact::JobCancelled { .. }
                | Fact::LateNotificationRecorded { .. }
                | Fact::SpliceRejected { .. }
                | Fact::AdmissionsPaused { .. }
                | Fact::AdmissionsResumed { .. }
                | Fact::SteeringGuidanceQueued { .. }
                | Fact::SessionCompleted { .. }
                | Fact::SessionCancelled { .. }
                | Fact::ContextUpdated { .. } => {}
            },
            TickOutcome::Blocked(_) => {
                let _delivered = coord.worker_mut().step_delivery();
            }
            TickOutcome::ReportRefused { .. } => {}
            TickOutcome::Stuck(_) | TickOutcome::Idle | TickOutcome::ReportDropped { .. } => {
                return Err(SimError::SessionDidNotComplete(outcome.kind()));
            }
        }
    }
    Err(SimError::TickBudgetExceeded { limit: 4096 })
}

pub(super) fn run_atlas_chaos(seed: u64) -> Result<(usize, usize), SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x3c6e_f372_fe94_f82b);
    check_combinator_errors(&mut rng)?;
    let mut b = Builder {
        rng: SimRng::from_u64(seed ^ 0xa409_3822_299f_31d0),
        next_cap: 3000,
        behaviors: BTreeMap::new(),
        main_caps: Vec::new(),
    };

    let ids = ["atlas/seq", "atlas/fan", "atlas/term", "atlas/nest"];
    let mut patterns = Vec::new();
    for _ in 0..(3 + rng.next_usize_below(6)) {
        let id = PatternId::try_new(ids[rng.next_usize_below(ids.len())].to_owned())
            .or(Err(fail("atlas_pid")))?;
        let ver_raw = 1 + u16::try_from(rng.next_usize_below(4)).unwrap_or(0);
        let v = PatternVersion::try_from_u16(ver_raw).ok_or(fail("atlas_pver"))?;
        let main_before = b.main_caps.len();
        let wf = b.fragment(2)?;
        b.main_caps.truncate(main_before);
        patterns.push((id, v, wf));
    }
    check_catalog(&patterns)?;
    check_pattern_json(&mut rng, &patterns)?;

    let mut catalog = InMemoryPatternCatalog::new();
    let mut registered = Vec::new();
    for (id, v, wf) in &patterns {
        if catalog.register(Pattern::new(id.clone(), *v, wf.clone())).is_ok() {
            registered.push((id.clone(), *v));
        }
    }
    let stage_count = 1 + rng.next_usize_below(4);
    let mut stages = Vec::with_capacity(stage_count);
    for _ in 0..stage_count {
        stages.push(b.fragment(2)?);
    }
    let root = compose_serial(&stages).ok_or(fail("atlas_compose_serial"))?;

    let mut scope_expansions = Vec::new();
    let mut targets = b.main_caps.clone();
    for _ in 0..rng.next_usize_below(3) {
        if targets.is_empty() {
            break;
        }
        let target = targets.swap_remove(rng.next_usize_below(targets.len()));
        let exp = match rng.next_usize_below(4) {
            0 => {
                let (id, v) = registered[rng.next_usize_below(registered.len())].clone();
                ExpansionProposal::PatternRef { id, version: Some(v) }
            }
            1 => {
                let (id, _) = registered[rng.next_usize_below(registered.len())].clone();
                ExpansionProposal::PatternRef { id, version: None }
            }
            _ => {
                let main_before = b.main_caps.len();
                let wf = b.fragment(1)?;
                b.main_caps.truncate(main_before);
                ExpansionProposal::Inline(wf)
            }
        };
        scope_expansions.push((target, exp));
    }
    let proposed = scope_expansions.len();

    let world = AtlasWorld {
        workflow: root,
        catalog,
        behaviors: b.behaviors,
        scope_expansions,
        variable_latency: rng.chance_percent(50),
        hostile_report_pct: Percent::sample_bimodal(&mut rng),
    };
    let profile = FaultProfile {
        cancel_race_pct: Percent::ZERO,
        store_fault_pct: Percent::ZERO,
        ..FaultProfile::sample_bimodal(&mut rng)
    };
    let cap = GEN_CAPACITIES[rng.next_usize_below(GEN_CAPACITIES.len())];
    let (chaos_items, admitted) = drive_atlas_world(&world, seed, profile, cap, CausalFifoRanker)?;
    let (clean_items, _) = drive_atlas_world(
        &world,
        seed,
        FaultProfile::clean(),
        Capacity::const_new::<1>(),
        CapabilityPriorityRanker,
    )?;
    check(chaos_items == clean_items, "atlas_differential_context_parity")?;
    Ok((proposed, admitted))
}
