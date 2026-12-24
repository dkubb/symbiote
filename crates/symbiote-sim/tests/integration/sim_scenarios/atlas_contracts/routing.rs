//! Atlas `RoutingPolicy` / `WorkflowAction` / `WorkflowCostSummary` / SDLC pattern track.

use std::collections::{BTreeMap, BTreeSet};

use symbiote_atlas::{
    ActionExecutionPlan, CapabilityClass, CatalogError, CostSummaryError, InMemoryPatternCatalog,
    MAX_TOKEN_BUDGET, ModelName, ModelRoute, NativeOperation, Pattern, PatternCatalog, PatternId,
    PatternVersion, ProviderFamily, RoutingPolicy, StepLabel, TokenBudget, WorkflowAction,
    WorkflowCostSummary, builtin_sdlc_patterns, composite_step, fan_out_join, guarded_branch,
    register_builtin_sdlc_patterns, sequence, with_terminal_branch,
};
use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, PortKind, Transition, TransitionBody, TransitionId,
    WorkflowNet,
};
use symbiote_sim::{OracleError, SimError, SimRng};

type Net = WorkflowNet<WorkflowAction>;

const CAPS: [CapabilityClass; 5] = [
    CapabilityClass::Plan,
    CapabilityClass::Implement,
    CapabilityClass::Review,
    CapabilityClass::Fixup,
    CapabilityClass::Summarize,
];
const OPS: [NativeOperation; 8] = [
    NativeOperation::WorktreeSetup,
    NativeOperation::FormatCheck,
    NativeOperation::LintCheck,
    NativeOperation::UnitTestGate,
    NativeOperation::VerifyGate,
    NativeOperation::VerusGate,
    NativeOperation::RebaseAndIntegrate,
    NativeOperation::PlanStatusRecord,
];
const PROVIDERS: [ProviderFamily; 5] = [
    ProviderFamily::OpenAi,
    ProviderFamily::Gemini,
    ProviderFamily::Anthropic,
    ProviderFamily::CodexCli,
    ProviderFamily::AntigravityCli,
];
const NAME_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-_.:/";
const WORKFLOWS: usize = 6;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct AtlasRoutingReport {
    pub(super) workflows: usize,
    pub(super) actions_resolved: usize,
    pub(super) summary_tuples: usize,
    pub(super) overflow_checks: usize,
    pub(super) sdlc_registrations: usize,
    pub(super) hostile_json_refused: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(cond: bool, field: &'static str) -> Result<(), SimError> {
    if cond { Ok(()) } else { Err(fail(field)) }
}

struct Gen {
    rng: SimRng,
    budgets: BTreeMap<CapabilityClass, u32>,
    routes: BTreeMap<CapabilityClass, ModelRoute>,
    label_n: u32,
}

impl Gen {
    fn budget(&mut self) -> u32 {
        if self.rng.chance_percent(30) {
            [1, 2, MAX_TOKEN_BUDGET - 1, MAX_TOKEN_BUDGET][self.rng.next_usize_below(4)]
        } else {
            1 + u32::try_from(self.rng.next_u64() % u64::from(MAX_TOKEN_BUDGET)).unwrap_or(0)
        }
    }

    fn name(&mut self, max: usize) -> String {
        let len = if self.rng.chance_percent(20) {
            [1, max][self.rng.next_usize_below(2)]
        } else {
            1 + self.rng.next_usize_below(max)
        };
        let mut s: String = (0..len)
            .map(|_| char::from(NAME_CHARS[self.rng.next_usize_below(NAME_CHARS.len())]))
            .collect();
        if self.rng.chance_percent(15) {
            s = format!(" \t{s} ");
        }
        s
    }

    fn label(&mut self) -> Option<StepLabel> {
        self.label_n += 1;
        let raw =
            if self.rng.chance_percent(50) { format!("s{}", self.label_n) } else { self.name(64) };
        StepLabel::try_new(raw).ok()
    }

    fn action(&mut self, recorded: &mut Vec<WorkflowAction>) -> Option<WorkflowAction> {
        let label = self.label()?;
        let a = if self.rng.chance_percent(50) {
            WorkflowAction::native(label, OPS[self.rng.next_usize_below(OPS.len())])
        } else {
            WorkflowAction::llm(label, CAPS[self.rng.next_usize_below(CAPS.len())])
        };
        recorded.push(a.clone());
        Some(a)
    }

    fn actions(
        &mut self,
        n: usize,
        recorded: &mut Vec<WorkflowAction>,
    ) -> Option<Vec<WorkflowAction>> {
        (0..n).map(|_| self.action(recorded)).collect()
    }

    fn net(&mut self, depth: usize, recorded: &mut Vec<WorkflowAction>) -> Option<Net> {
        let choice =
            if depth >= 3 { self.rng.next_usize_below(4) } else { self.rng.next_usize_below(6) };
        match choice {
            0 => {
                let n = 1 + self.rng.next_usize_below(6);
                sequence(self.actions(n, recorded)?).ok()
            }
            1 => {
                let starter = self.action(recorded)?;
                let k = 1 + self.rng.next_usize_below(4);
                let branches = self.actions(k, recorded)?;
                let joiner = self.action(recorded)?;
                fan_out_join(starter, branches, joiner).ok()
            }
            2 => {
                let router = self.action(recorded)?;
                let k = 1 + self.rng.next_usize_below(4);
                let mut branches = Vec::new();
                for i in 0..k {
                    let tag = GuardTag::try_from_u16(u16::try_from(i + 1).ok()?)?;
                    branches.push((tag, self.action(recorded)?));
                }
                let joiner =
                    if self.rng.chance_percent(50) { Some(self.action(recorded)?) } else { None };
                guarded_branch(router, branches, joiner).ok()
            }
            3 => {
                let main = self.action(recorded)?;
                let side = self.action(recorded)?;
                with_terminal_branch(main, side).ok()
            }
            4 => composite_step(self.net(depth + 1, recorded)?).ok(),
            _ => {
                let n = 1 + self.rng.next_usize_below(5);
                let mut bodies = Vec::new();
                for _ in 0..n {
                    if self.rng.chance_percent(40) {
                        bodies.push(Body::Composite(self.net(depth + 1, recorded)?));
                    } else {
                        bodies.push(Body::Atomic(self.action(recorded)?));
                    }
                }
                chain(bodies)
            }
        }
    }

    fn policy(&mut self) -> Option<RoutingPolicy> {
        let mut routes = Vec::new();
        for cap in CAPS {
            let b = self.budget();
            let provider = PROVIDERS[self.rng.next_usize_below(PROVIDERS.len())];
            let raw = self.name(128);
            let model = ModelName::try_new(raw.clone()).ok()?;
            let trimmed =
                ModelName::try_new(raw.trim_matches(|c: char| c.is_ascii_whitespace()).to_owned())
                    .ok()?;
            if model != trimmed {
                return None;
            }
            let route = ModelRoute::new(
                provider,
                model,
                TokenBudget::try_new(core::num::NonZeroU32::new(b)?).ok()?,
            );
            let _prev = self.budgets.insert(cap, b);
            drop(self.routes.insert(cap, route.clone()));
            routes.push(route);
        }
        let mut it = routes.into_iter();
        Some(RoutingPolicy::new(it.next()?, it.next()?, it.next()?, it.next()?, it.next()?))
    }

    fn expected(&self, actions: &[WorkflowAction]) -> (u16, u16, u64) {
        let (mut native, mut llm, mut budget) = (0u16, 0u16, 0u64);
        for a in actions {
            match a {
                WorkflowAction::Native(_) => native += 1,
                WorkflowAction::Llm(tr) => {
                    llm += 1;
                    budget += u64::from(self.budgets.get(tr.capability()).copied().unwrap_or(0));
                }
            }
        }
        (native, llm, budget)
    }
}

enum Body {
    Atomic(WorkflowAction),
    Composite(Net),
}

fn chain(bodies: Vec<Body>) -> Option<Net> {
    let n = bodies.len();
    let places: Vec<PlaceId> = (1..=n + 1)
        .map(|i| PlaceId::try_from_u16(u16::try_from(i).ok()?))
        .collect::<Option<_>>()?;
    let mut transitions = Vec::with_capacity(n);
    for (i, body) in bodies.into_iter().enumerate() {
        let id = TransitionId::try_from_u16(u16::try_from(i + 1).ok()?)?;
        let inputs = vec![InputPort::dependency(places[i], None)];
        let outputs = vec![places[i + 1]];
        transitions.push(match body {
            Body::Atomic(a) => Transition::try_atomic(id, inputs, outputs, a).ok()?,
            Body::Composite(child) => Transition::try_composite(id, inputs, outputs, child).ok()?,
        });
    }
    let net = PetriNet::try_new(places.clone(), transitions).ok()?;
    WorkflowNet::try_new(net, places[0], places[n], Vec::new()).ok()
}

fn summary_parts(s: &WorkflowCostSummary) -> (u16, u16, u16, u64) {
    (
        *s.native_transitions(),
        *s.llm_transitions(),
        *s.total_transitions(),
        *s.max_llm_token_budget(),
    )
}

fn model_accepts(native: u16, llm: u16, total: u16, budget: u64) -> bool {
    u32::from(native) + u32::from(llm) == u32::from(total)
        && if llm == 0 {
            budget == 0
        } else {
            budget >= u64::from(llm) && budget <= u64::from(llm) * u64::from(MAX_TOKEN_BUDGET)
        }
}

fn check_summary_invariants(summary: &WorkflowCostSummary) -> Result<(), SimError> {
    let (native, llm, total, budget) = summary_parts(summary);
    check(model_accepts(native, llm, total, budget), "atlas_summary_invariant")
}

fn check_resolve(g: &Gen, policy: &RoutingPolicy, a: &WorkflowAction) -> Result<(), SimError> {
    let plan = policy.resolve_action(a);
    match (a, &plan) {
        (WorkflowAction::Native(tr), ActionExecutionPlan::Native { operation }) => check(
            operation == tr.operation() && plan.token_cost_bound() == 0,
            "atlas_resolve_native",
        ),
        (WorkflowAction::Llm(tr), ActionExecutionPlan::Llm { capability, route }) => {
            let want = g.routes.get(tr.capability());
            check(
                capability == tr.capability()
                    && Some(route) == want
                    && Some(&plan.token_cost_bound()) == g.budgets.get(tr.capability()),
                "atlas_resolve_llm",
            )
        }
        (WorkflowAction::Native(_), ActionExecutionPlan::Llm { .. })
        | (WorkflowAction::Llm(_), ActionExecutionPlan::Native { .. }) => {
            Err(fail("atlas_resolve_kind"))
        }
    }
}

fn check_json<T>(value: &T, field: &'static str) -> Result<(), SimError>
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq,
{
    let json = serde_json::to_string(value).or(Err(fail(field)))?;
    let back: T = serde_json::from_str(&json).or(Err(fail(field)))?;
    check(&back == value, field)
}

fn check_hostile_json<T>(
    value: &T,
    foreign: &[(&'static str, serde_json::Value)],
    rng: &mut SimRng,
    field: &'static str,
) -> Result<usize, SimError>
where
    T: serde::Serialize + serde::de::DeserializeOwned + PartialEq,
{
    use serde_json::{Map, Value};
    let Ok(Value::Object(obj)) = serde_json::to_value(value) else {
        return Err(fail(field));
    };
    let keys: Vec<String> = obj.keys().cloned().collect();
    let render = |m: &Map<String, Value>| Value::Object(m.clone()).to_string();
    let mut bad: Vec<String> =
        vec!["[]".to_owned(), "null".to_owned(), "\"x\"".to_owned(), "{}".to_owned()];
    let k = &keys[rng.next_usize_below(keys.len())];
    let mut m = obj.clone();
    drop(m.remove(k));
    bad.push(render(&m));
    let mut m = obj.clone();
    drop(m.insert("zz_unknown".to_owned(), Value::from(1)));
    bad.push(render(&m));
    for (extra, right) in foreign {
        if !obj.contains_key(*extra) {
            let mut m = obj.clone();
            drop(m.insert((*extra).to_owned(), right.clone()));
            bad.push(render(&m));
        }
    }
    let mut m = obj.clone();
    drop(m.insert(
        k.clone(),
        if obj.get(k).is_some_and(Value::is_string) {
            Value::from(7)
        } else {
            Value::from("bogus")
        },
    ));
    bad.push(render(&m));
    if obj.contains_key("kind") {
        let mut m = obj.clone();
        drop(m.insert("kind".to_owned(), Value::from("bogus")));
        bad.push(render(&m));
    }
    let dup = format!(
        "{{{}:{},{}",
        Value::from(k.as_str()),
        obj.get(k).map_or_else(String::new, Value::to_string),
        &render(&obj)[1..]
    );
    bad.push(dup);
    let mut refused = 0;
    for text in &bad {
        check(serde_json::from_str::<T>(text).is_err(), field)?;
        refused += 1;
    }
    let reversed = format!(
        "{{{}}}",
        keys.iter()
            .rev()
            .map(|k| format!("{}:{}", Value::from(k.as_str()), obj[k]))
            .collect::<Vec<_>>()
            .join(",")
    );
    check(serde_json::from_str::<T>(&reversed).ok().as_ref() == Some(value), field)?;
    Ok(refused)
}

fn foreign_fields(g: &Gen) -> Result<[(&'static str, serde_json::Value); 4], SimError> {
    let route = g.routes.values().next().ok_or(fail("atlas_no_route"))?;
    Ok([
        ("operation", serde_json::Value::from("format_check")),
        ("capability", serde_json::Value::from("plan")),
        ("route", serde_json::to_value(route).or(Err(fail("atlas_route_json")))?),
        ("kind", serde_json::Value::from("native")),
    ])
}

fn run_workflow_checks(
    g: &mut Gen,
    policy: &RoutingPolicy,
    report: &mut AtlasRoutingReport,
) -> Result<(), SimError> {
    let mut recorded = Vec::new();
    let net = g.net(0, &mut recorded).ok_or(fail("atlas_workflow_refused"))?;
    report.workflows += 1;
    let (en, el, eb) = g.expected(&recorded);
    let total = u16::try_from(recorded.len()).or(Err(fail("atlas_total_len")))?;
    let s = policy.summarize_workflow(&net).or(Err(fail("atlas_summarize_workflow_err")))?;
    check(summary_parts(&s) == (en, el, total, eb), "atlas_summarize_workflow_counts")?;
    check_summary_invariants(&s)?;
    let sa = WorkflowCostSummary::summarize_actions(policy, &recorded)
        .ok_or(fail("atlas_summarize_actions_none"))?;
    check(sa == s, "atlas_summarize_actions_differs")?;
    let mut fold = WorkflowCostSummary::zero();
    let foreign = foreign_fields(g)?;
    for a in &recorded {
        check_resolve(g, policy, a)?;
        report.actions_resolved += 1;
        fold = fold.record_action(policy, a).ok_or(fail("atlas_record_action_none"))?;
    }
    check(fold == s, "atlas_record_fold_differs")?;
    let cut = g.rng.next_usize_below(recorded.len() + 1);
    let (left, right) = recorded.split_at(cut);
    let ls =
        WorkflowCostSummary::summarize_actions(policy, left).ok_or(fail("atlas_split_none"))?;
    let rs =
        WorkflowCostSummary::summarize_actions(policy, right).ok_or(fail("atlas_split_none"))?;
    check(ls.merge(rs) == Some(s) && rs.merge(ls) == Some(s), "atlas_merge_split")?;
    check_json(&s, "atlas_summary_json")?;
    for a in &recorded {
        check_json(a, "atlas_action_json")?;
        check_json(&policy.resolve_action(a), "atlas_plan_json")?;
        report.hostile_json_refused +=
            check_hostile_json(a, &foreign, &mut g.rng, "atlas_action_hostile_json")?;
        report.hostile_json_refused += check_hostile_json(
            &policy.resolve_action(a),
            &foreign,
            &mut g.rng,
            "atlas_plan_hostile_json",
        )?;
    }
    report.hostile_json_refused +=
        check_hostile_json(&s, &foreign, &mut g.rng, "atlas_summary_hostile_json")?;
    let pid = PatternId::try_new(format!("dst/routing-{}", report.workflows))
        .or(Err(fail("atlas_pattern_id")))?;
    let pattern = Pattern::new(pid, PatternVersion::const_new::<1>(), net);
    let json = pattern.to_json().or(Err(fail("atlas_pattern_to_json")))?;
    let back: Pattern<WorkflowAction, GuardTag> =
        Pattern::from_json(&json).or(Err(fail("atlas_pattern_from_json")))?;
    check(policy.summarize_workflow(back.workflow()).ok() == Some(s), "atlas_pattern_json_summary")
}

fn run_tuple_checks(
    g: &mut Gen,
    policy: &RoutingPolicy,
    report: &mut AtlasRoutingReport,
) -> Result<(), SimError> {
    for _ in 0..16 {
        let pick16 = |rng: &mut SimRng| -> u16 {
            if rng.chance_percent(35) {
                [0, 1, u16::MAX - 1, u16::MAX][rng.next_usize_below(4)]
            } else {
                u16::try_from(rng.next_u64() % 64).unwrap_or(0)
            }
        };
        let native = pick16(&mut g.rng);
        let llm = pick16(&mut g.rng);
        let total = if g.rng.chance_percent(70) {
            u16::try_from(u32::from(native) + u32::from(llm)).unwrap_or(u16::MAX)
        } else {
            pick16(&mut g.rng)
        };
        let budget = match g.rng.next_usize_below(5) {
            0 => 0,
            1 => u64::from(llm),
            2 => u64::from(llm) * u64::from(MAX_TOKEN_BUDGET),
            3 => (u64::from(llm) * u64::from(MAX_TOKEN_BUDGET)).saturating_add(1),
            _ => u64::from(llm).saturating_sub(1),
        };
        report.summary_tuples += 1;
        let got = WorkflowCostSummary::try_new(native, llm, total, budget);
        check(got.is_ok() == model_accepts(native, llm, total, budget), "atlas_try_new_model")?;
        if let Ok(s) = got {
            let mut scratch = Vec::new();
            let a = g.action(&mut scratch).ok_or(fail("atlas_gen_action"))?;
            let next = s.record_action(policy, &a);
            check(next.is_none() == (total == u16::MAX), "atlas_record_action_at_max")?;
            if let Some(n) = next {
                check(*n.total_transitions() == total + 1, "atlas_record_action_total")?;
                check_summary_invariants(&n)?;
            }
            let other = WorkflowCostSummary::summarize_actions(policy, &scratch)
                .ok_or(fail("atlas_one_none"))?;
            let merged = s.merge(other);
            check(
                merged.is_none() == (u32::from(total) + 1 > u32::from(u16::MAX)),
                "atlas_merge_overflow",
            )?;
            report.overflow_checks += 1;
        }
    }
    Ok(())
}

fn run_nested_overflow(
    g: &mut Gen,
    policy: &RoutingPolicy,
    report: &mut AtlasRoutingReport,
) -> Result<(), SimError> {
    let mut scratch = Vec::new();
    let leaf: Vec<WorkflowAction> = g.actions(255, &mut scratch).ok_or(fail("atlas_gen_leaf"))?;
    let grand = sequence(leaf).or(Err(fail("atlas_grand_seq")))?;
    for extra_atomic in [false, true] {
        let mut c2: Vec<Body> = (0..3).map(|_| Body::Composite(grand.clone())).collect();
        if extra_atomic {
            c2.push(Body::Atomic(g.action(&mut scratch).ok_or(fail("atlas_gen_action"))?));
        }
        let c2 = chain(c2).ok_or(fail("atlas_chain_c2"))?;
        let mut root: Vec<Body> = (0..254).map(|_| Body::Composite(grand.clone())).collect();
        root.push(Body::Composite(c2));
        let root = chain(root).ok_or(fail("atlas_chain_root"))?;
        let got = policy.summarize_workflow(&root);
        report.overflow_checks += 1;
        if extra_atomic {
            check(
                got == Err(CostSummaryError::TransitionCountOverflow),
                "atlas_nested_overflow_65536",
            )?;
            check(
                !CostSummaryError::TransitionCountOverflow.to_string().is_empty(),
                "atlas_overflow_display",
            )?;
        } else {
            let s = got.or(Err(fail("atlas_nested_65535_refused")))?;
            check(*s.total_transitions() == u16::MAX, "atlas_nested_65535_total")?;
            check_summary_invariants(&s)?;
        }
    }
    let flat: Vec<WorkflowAction> = vec![scratch[0].clone(); usize::from(u16::MAX) + 1];
    check(WorkflowCostSummary::summarize_actions(policy, &flat).is_none(), "atlas_flat_65536")?;
    check(WorkflowCostSummary::summarize_actions(policy, &flat[1..]).is_some(), "atlas_flat_65535")
}

fn ways(net: &Net) -> BTreeSet<String> {
    fn from(
        net: &Net,
        place: PlaceId,
        passed: &[PlaceId],
        way: &str,
        found: &mut BTreeSet<String>,
    ) {
        if passed.contains(&place) {
            let _new = found.insert("a loop".to_owned());
            return;
        }
        let passed = [passed, &[place]].concat();
        let ends = |t: &Transition<WorkflowAction, GuardTag>| {
            t.inputs().iter().all(|input| input.place() != place)
        };
        if place == net.exit() || net.net().transitions().iter().all(ends) {
            let side = if place == net.exit() { "" } else { " and stops" };
            let _new = found.insert(format!("{}{side}", way.trim_start()));
        }
        for t in net.net().transitions() {
            let ([input], [output]) = (t.inputs(), t.outputs()) else {
                let _new = found.insert("a fork or a join".to_owned());
                continue;
            };
            if input.place() != place {
                continue;
            }
            let control = if input.kind() == PortKind::Control { " ~" } else { "" };
            let guard =
                input.guard().map_or_else(String::new, |tag| format!(" ?{}", tag.as_inner()));
            let steps: Vec<String> = match t.body() {
                TransitionBody::Atomic(WorkflowAction::Native(tr)) => {
                    vec![format!("{:?}", tr.operation())]
                }
                TransitionBody::Atomic(WorkflowAction::Llm(tr)) => {
                    vec![format!("{:?}", tr.capability())]
                }
                TransitionBody::Composite(child) => {
                    ways(child).into_iter().map(|w| format!("[{w}]")).collect()
                }
            };
            for step in steps {
                from(net, *output, &passed, &format!("{way}{guard}{control} {step}"), found);
            }
        }
    }
    let mut found = BTreeSet::new();
    from(net, net.entry(), &[], "", &mut found);
    found
}

fn documented_ways(id: &str) -> &'static [&'static str] {
    match id {
        "core/sdlc-implement-gate" => {
            &["WorktreeSetup Implement FormatCheck LintCheck UnitTestGate VerifyGate"]
        }
        "core/sdlc-integrate" => &["VerusGate RebaseAndIntegrate PlanStatusRecord"],
        "core/sdlc-review-fixup" => {
            &["Review ?1 PlanStatusRecord", "Review ?2 Fixup VerifyGate PlanStatusRecord"]
        }
        "core/sdlc-full-pipeline" => &[
            "WorktreeSetup Implement VerifyGate Review ?1 RebaseAndIntegrate PlanStatusRecord",
            "WorktreeSetup Implement VerifyGate Review ?2 [Fixup VerifyGate RebaseAndIntegrate] PlanStatusRecord",
        ],
        _ => &[],
    }
}

fn count_kinds(net: &Net) -> (usize, Vec<CapabilityClass>) {
    let mut native = 0;
    let mut caps = Vec::new();
    for t in net.net().transitions() {
        match t.body() {
            TransitionBody::Atomic(WorkflowAction::Native(_)) => native += 1,
            TransitionBody::Atomic(WorkflowAction::Llm(tr)) => caps.push(*tr.capability()),
            TransitionBody::Composite(child) => {
                let (n, mut c) = count_kinds(child);
                native += n;
                caps.append(&mut c);
            }
        }
    }
    (native, caps)
}

fn run_sdlc_seeded_registrations(
    g: &mut Gen,
    builtins: &[Pattern<WorkflowAction, GuardTag>],
    report: &mut AtlasRoutingReport,
) -> Result<(), SimError> {
    for _ in 0..4 {
        let mut cat: InMemoryPatternCatalog<WorkflowAction, GuardTag> =
            InMemoryPatternCatalog::new();
        let mut colliding = Vec::new();
        for p in builtins {
            let filler = {
                let mut scratch = Vec::new();
                let n = 1 + g.rng.next_usize_below(3);
                sequence(g.actions(n, &mut scratch).ok_or(fail("sdlc_gen"))?)
                    .or(Err(fail("sdlc_filler")))?
            };
            match g.rng.next_usize_below(4) {
                0 => {
                    cat.register(Pattern::new(
                        p.id().clone(),
                        PatternVersion::const_new::<1>(),
                        filler,
                    ))
                    .or(Err(fail("sdlc_seed")))?;
                    colliding.push(p.id().clone());
                }
                1 => cat
                    .register(Pattern::new(
                        p.id().clone(),
                        PatternVersion::const_new::<2>(),
                        filler,
                    ))
                    .or(Err(fail("sdlc_seed")))?,
                2 => cat
                    .register(Pattern::new(
                        PatternId::try_new(format!("{}-x", p.id().as_str()))
                            .or(Err(fail("sdlc_id")))?,
                        PatternVersion::const_new::<1>(),
                        filler,
                    ))
                    .or(Err(fail("sdlc_seed")))?,
                _ => {}
            }
        }
        let before = cat.clone();
        let res = register_builtin_sdlc_patterns(&mut cat);
        report.sdlc_registrations += 1;
        match res {
            Ok(()) => {
                check(colliding.is_empty() && cat.len() == before.len() + 4, "sdlc_seeded_ok")?;
                for p in builtins {
                    check(cat.get(p.id(), p.version()) == Some(p), "sdlc_seeded_get")?;
                }
            }
            Err(CatalogError::DuplicateVersion { id, version }) => {
                check(
                    colliding.contains(&id) && version == PatternVersion::const_new::<1>(),
                    "sdlc_dup_names_collision",
                )?;
                check(cat == before, "sdlc_register_not_atomic")?;
            }
        }
    }
    Ok(())
}

fn run_sdlc_checks(
    g: &mut Gen,
    policy: &RoutingPolicy,
    report: &mut AtlasRoutingReport,
) -> Result<(), SimError> {
    let builtins = builtin_sdlc_patterns();
    check(builtins.windows(2).all(|w| w[0].id() < w[1].id()), "sdlc_builtins_sorted")?;
    for p in &builtins {
        let (native, caps) = count_kinds(p.workflow());
        let documented: BTreeSet<String> =
            documented_ways(p.id().as_str()).iter().map(|w| (*w).to_owned()).collect();
        check(ways(p.workflow()) == documented, "sdlc_documented_shape")?;
        let steps = match p.id().as_str() {
            "core/sdlc-implement-gate" => 6,
            "core/sdlc-integrate" => 3,
            "core/sdlc-review-fixup" => 5,
            _ => 9,
        };
        check(native + caps.len() == steps, "sdlc_documented_steps")?;
        let s = policy.summarize_workflow(p.workflow()).or(Err(fail("sdlc_summarize")))?;
        let want: u64 =
            caps.iter().map(|c| u64::from(g.budgets.get(c).copied().unwrap_or(0))).sum();
        check(
            *s.max_llm_token_budget() == want && usize::from(*s.native_transitions()) == native,
            "sdlc_summary",
        )?;
        let json = p.to_json().or(Err(fail("sdlc_to_json")))?;
        let back: Pattern<WorkflowAction, GuardTag> =
            Pattern::from_json(&json).or(Err(fail("sdlc_from_json")))?;
        check(&back == p, "sdlc_json_roundtrip")?;
    }

    let mut clean: InMemoryPatternCatalog<WorkflowAction, GuardTag> = InMemoryPatternCatalog::new();
    register_builtin_sdlc_patterns(&mut clean).or(Err(fail("sdlc_clean_register")))?;
    check(clean.len() == 4, "sdlc_clean_len")?;
    for p in &builtins {
        check(
            clean.get(p.id(), p.version()) == Some(p) && clean.latest(p.id()) == Some(p),
            "sdlc_clean_get",
        )?;
    }
    let before = clean.clone();
    check(
        matches!(
            register_builtin_sdlc_patterns(&mut clean),
            Err(CatalogError::DuplicateVersion { .. })
        ) && clean == before,
        "sdlc_second_register",
    )?;
    report.sdlc_registrations += 2;
    run_sdlc_seeded_registrations(g, &builtins, report)
}

pub(super) fn run_atlas_routing_chaos(seed: u64) -> Result<AtlasRoutingReport, SimError> {
    let mut g = Gen {
        rng: SimRng::from_u64(seed ^ 0x0a71_a5e0_u64),
        budgets: BTreeMap::new(),
        routes: BTreeMap::new(),
        label_n: 0,
    };
    let mut report = AtlasRoutingReport::default();
    let policy = loop {
        if let Some(p) = g.policy() {
            break p;
        }
    };
    for cap in CAPS {
        check(g.routes.get(&cap) == Some(policy.route_for(cap)), "atlas_route_for")?;
    }
    check_json(&policy, "atlas_policy_json")?;
    let foreign = foreign_fields(&g)?;
    report.hostile_json_refused +=
        check_hostile_json(&policy, &foreign, &mut g.rng, "atlas_policy_hostile_json")?;
    for _ in 0..WORKFLOWS {
        run_workflow_checks(&mut g, &policy, &mut report)?;
    }
    run_tuple_checks(&mut g, &policy, &mut report)?;
    run_sdlc_checks(&mut g, &policy, &mut report)?;
    if seed == 7 {
        run_nested_overflow(&mut g, &policy, &mut report)?;
    }
    Ok(report)
}
