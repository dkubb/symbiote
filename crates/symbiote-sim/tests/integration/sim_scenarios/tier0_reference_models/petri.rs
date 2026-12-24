//! Constructive generator, 26-family structural mutation validator, non-FIFO
//! firing oracle, exact fresh-ID splice oracle, and recursive hostile-JSON
//! conformance track for `symbiote-petri`.

use std::collections::{BTreeMap, BTreeSet};

use symbiote_petri::{
    ColoredToken, FireError, GuardTag, InputPort, MAX_COMPOSITE_DEPTH, MAX_INPUT_PORTS,
    MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, Marking, PetriNet, PetriNetError, PlaceId,
    PortKind, SpliceError, Transition, TransitionBody, TransitionError, TransitionId, WorkflowNet,
    WorkflowNetError,
};
use symbiote_sim::{OracleError, SimError, SimRng};

type Wf = WorkflowNet<u32, GuardTag>;
type Tok = ColoredToken<u8, u8, GuardTag>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct PetriModelReport {
    pub(super) constructor_cases: usize,
    pub(super) fire_steps: usize,
    pub(super) splices: usize,
    pub(super) serde_cases: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn pid(raw: u16) -> PlaceId {
    PlaceId::try_from_u16(raw.clamp(1, 4096)).unwrap_or(PlaceId::const_new::<1>())
}

fn tid(raw: u16) -> TransitionId {
    TransitionId::try_from_u16(raw.clamp(1, 4096)).unwrap_or(TransitionId::const_new::<1>())
}

fn gtag(raw: u16) -> GuardTag {
    GuardTag::try_from_u16(raw.clamp(1, 1024)).unwrap_or(GuardTag::const_new::<1>())
}

#[derive(Debug, Clone)]
enum RawBody {
    Atomic(u32),
    Composite(Box<Wf>, usize),
}

#[derive(Debug, Clone)]
struct RawTr {
    id: u16,
    inputs: Vec<(u16, PortKind, Option<u16>)>,
    outputs: Vec<u16>,
    body: RawBody,
}

#[derive(Debug, Clone)]
struct RawWf {
    places: Vec<u16>,
    transitions: Vec<RawTr>,
    entry: u16,
    exit: u16,
    terminals: Vec<u16>,
}

fn ref_depth(wf: &Wf) -> usize {
    wf.net()
        .transitions()
        .iter()
        .map(|t| match t.body() {
            TransitionBody::Composite(c) => ref_depth(c) + 1,
            TransitionBody::Atomic(_) => 0,
        })
        .max()
        .unwrap_or(0)
}

fn distinct_ids(rng: &mut SimRng, n: usize, hi: u16) -> Vec<u16> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        let raw = 1 + u16::try_from(rng.next_usize_below(usize::from(hi))).unwrap_or(0);
        if seen.insert(raw) {
            out.push(raw);
        }
    }
    out
}

#[allow(clippy::too_many_lines, reason = "constructive valid workflow generator")]
fn gen_valid(rng: &mut SimRng, steps: usize, children: &[(Wf, usize)]) -> RawWf {
    let wide = steps <= 40 && rng.chance_percent(10);
    let id_hi: u16 = if wide || rng.chance_percent(30) { 4096 } else { 600 };
    let pool_n = if wide { steps * 70 + 80 } else { steps * 4 + 80 };
    let mut place_pool = distinct_ids(rng, pool_n, id_hi).into_iter();
    let mut tr_pool = distinct_ids(rng, steps * 4 + 8, id_hi).into_iter();
    let mut next_place = || place_pool.next().unwrap_or(1);
    let mut transitions = Vec::new();
    let entry = next_place();
    let exit = next_place();
    let mut places = vec![entry, exit];
    let mut terminals = Vec::new();
    let mut frontier = vec![entry];
    let mut interior: Vec<u16> = Vec::new();
    let loop_heavy = rng.chance_percent(15);
    let mut guard_base: u16 = 1 + u16::try_from(rng.next_usize_below(900)).unwrap_or(0);
    let body = |rng: &mut SimRng| {
        let ok: Vec<&(Wf, usize)> =
            children.iter().filter(|(_, d)| *d < MAX_COMPOSITE_DEPTH).collect();
        if !ok.is_empty() && rng.chance_percent(12) {
            let (c, d) = ok[rng.next_usize_below(ok.len())];
            RawBody::Composite(Box::new(c.clone()), *d)
        } else {
            RawBody::Atomic(u32::try_from(rng.next_usize_below(1000)).unwrap_or(0))
        }
    };
    let kind = |rng: &mut SimRng| {
        if rng.chance_percent(25) { PortKind::Control } else { PortKind::Dependency }
    };
    for _ in 0..steps {
        if frontier.is_empty() {
            break;
        }
        let fi = rng.next_usize_below(frontier.len());
        let op = if loop_heavy && rng.chance_percent(60) { 4 } else { rng.next_usize_below(6) };
        match op {
            0 | 1 => {
                let p = frontier.swap_remove(fi);
                let n_out = if wide && places.len() < 120 && rng.chance_percent(30) {
                    60 + rng.next_usize_below(5)
                } else {
                    1 + rng.next_usize_below(3)
                };
                let outs: Vec<u16> = (0..n_out).map(|_| next_place()).collect();
                let guard = rng.chance_percent(20).then_some(guard_base);
                transitions.push(RawTr {
                    id: tr_pool.next().unwrap_or(1),
                    inputs: vec![(p, kind(rng), guard)],
                    outputs: outs.clone(),
                    body: body(rng),
                });
                places.extend(&outs);
                frontier.extend(&outs);
                interior.extend(&outs);
            }
            2 if frontier.len() >= 2 => {
                let n_in = 2 + rng.next_usize_below(frontier.len().min(3) - 1);
                let mut ins = Vec::new();
                for _ in 0..n_in {
                    let i = rng.next_usize_below(frontier.len());
                    ins.push((frontier.swap_remove(i), kind(rng), None));
                }
                let out = next_place();
                transitions.push(RawTr {
                    id: tr_pool.next().unwrap_or(1),
                    inputs: ins,
                    outputs: vec![out],
                    body: body(rng),
                });
                places.push(out);
                frontier.push(out);
                interior.push(out);
            }
            3 => {
                let p = frontier.swap_remove(fi);
                let n_br = 2 + rng.next_usize_below(3);
                for b in 0..n_br {
                    let out = next_place();
                    guard_base = guard_base % 1000 + 1;
                    transitions.push(RawTr {
                        id: tr_pool.next().unwrap_or(1),
                        inputs: vec![(
                            p,
                            kind(rng),
                            Some(guard_base + u16::try_from(b).unwrap_or(0)),
                        )],
                        outputs: vec![out],
                        body: body(rng),
                    });
                    places.push(out);
                    frontier.push(out);
                    interior.push(out);
                }
                guard_base = guard_base % 1000 + 8;
            }
            4 if !interior.is_empty() => {
                let p = frontier.swap_remove(fi);
                let back = interior[rng.next_usize_below(interior.len())];
                let out = next_place();
                guard_base = guard_base % 1000 + 1;
                transitions.push(RawTr {
                    id: tr_pool.next().unwrap_or(1),
                    inputs: vec![(p, kind(rng), Some(guard_base))],
                    outputs: vec![back],
                    body: body(rng),
                });
                transitions.push(RawTr {
                    id: tr_pool.next().unwrap_or(1),
                    inputs: vec![(p, kind(rng), Some(guard_base + 1))],
                    outputs: vec![out],
                    body: body(rng),
                });
                guard_base = guard_base % 1000 + 4;
                places.push(out);
                frontier.push(out);
                interior.push(out);
            }
            _ if frontier.len() >= 2 => {
                let p = frontier.swap_remove(fi);
                let t = next_place();
                transitions.push(RawTr {
                    id: tr_pool.next().unwrap_or(1),
                    inputs: vec![(p, kind(rng), None)],
                    outputs: vec![t],
                    body: body(rng),
                });
                places.push(t);
                terminals.push(t);
            }
            _ => {}
        }
    }
    let ins: Vec<(u16, PortKind, Option<u16>)> =
        frontier.iter().map(|&p| (p, PortKind::Dependency, None)).collect();
    let groups = 1 + rng.next_usize_below(ins.len().min(3));
    let mut parts: Vec<Vec<(u16, PortKind, Option<u16>)>> = vec![Vec::new(); groups];
    for (i, port) in ins.into_iter().enumerate() {
        parts[i % groups].push(port);
    }
    for chunk in parts.iter().flat_map(|g| g.chunks(MAX_INPUT_PORTS)) {
        transitions.push(RawTr {
            id: tr_pool.next().unwrap_or(1),
            inputs: chunk.to_vec(),
            outputs: vec![exit],
            body: body(rng),
        });
    }
    rng.shuffle(&mut places);
    rng.shuffle(&mut transitions);
    rng.shuffle(&mut terminals);
    RawWf { places, transitions, entry, exit, terminals }
}

fn raw_inputs(t: &RawTr) -> Vec<InputPort<GuardTag>> {
    t.inputs.iter().map(|&(p, k, g)| InputPort::new(pid(p), k, g.map(gtag))).collect()
}

fn raw_body(t: &RawTr) -> TransitionBody<u32, GuardTag> {
    match &t.body {
        RawBody::Atomic(a) => TransitionBody::Atomic(*a),
        RawBody::Composite(c, _) => TransitionBody::Composite(c.clone()),
    }
}

fn ref_transition_error(t: &RawTr) -> Option<TransitionError> {
    if t.inputs.is_empty() {
        return Some(TransitionError::EmptyInputs);
    }
    if t.inputs.len() > MAX_INPUT_PORTS {
        return Some(TransitionError::TooManyInputs {
            count: t.inputs.len(),
            max: MAX_INPUT_PORTS,
        });
    }
    if t.outputs.len() > MAX_OUTPUT_PLACES {
        return Some(TransitionError::TooManyOutputs {
            count: t.outputs.len(),
            max: MAX_OUTPUT_PLACES,
        });
    }
    if let RawBody::Composite(_, d) = &t.body
        && d + 1 > MAX_COMPOSITE_DEPTH
    {
        return Some(TransitionError::CompositeDepthExceeded {
            depth: d + 1,
            max: MAX_COMPOSITE_DEPTH,
        });
    }
    None
}

fn arcs_conflict(a: (usize, u16, Option<u16>), b: (usize, u16, Option<u16>)) -> bool {
    a.0 != b.0 && a.1 == b.1 && (a.2.is_none() || b.2.is_none() || a.2 == b.2)
}

#[allow(
    clippy::option_option,
    reason = "None = valid, Some(None) = conflict witness checked separately, Some(Some(e)) = exact error"
)]
fn ref_net_error(w: &RawWf) -> Option<Option<PetriNetError>> {
    if w.places.is_empty() {
        return Some(Some(PetriNetError::EmptyPlaces));
    }
    if w.places.len() > MAX_PLACES {
        return Some(Some(PetriNetError::TooManyPlaces { count: w.places.len(), max: MAX_PLACES }));
    }
    if w.transitions.len() > MAX_TRANSITIONS {
        return Some(Some(PetriNetError::TooManyTransitions {
            count: w.transitions.len(),
            max: MAX_TRANSITIONS,
        }));
    }
    let mut ps = BTreeSet::new();
    for &p in &w.places {
        if !ps.insert(p) {
            return Some(Some(PetriNetError::DuplicatePlace(pid(p))));
        }
    }
    let mut ts = BTreeSet::new();
    for t in &w.transitions {
        if !ts.insert(t.id) {
            return Some(Some(PetriNetError::DuplicateTransition(tid(t.id))));
        }
        for &(p, _, _) in &t.inputs {
            if !ps.contains(&p) {
                return Some(Some(PetriNetError::UnknownInputPlace {
                    transition: tid(t.id),
                    place: pid(p),
                }));
            }
        }
        for &p in &t.outputs {
            if !ps.contains(&p) {
                return Some(Some(PetriNetError::UnknownOutputPlace {
                    transition: tid(t.id),
                    place: pid(p),
                }));
            }
        }
    }
    let arcs: Vec<(usize, u16, Option<u16>)> = w
        .transitions
        .iter()
        .enumerate()
        .flat_map(|(i, t)| t.inputs.iter().map(move |&(p, _, g)| (i, p, g)))
        .collect();
    for i in 0..arcs.len() {
        for j in (i + 1)..arcs.len() {
            if arcs_conflict(arcs[i], arcs[j]) {
                return Some(None);
            }
        }
    }
    None
}

fn check_conflict_witness(w: &RawWf, err: PetriNetError) -> bool {
    let (place, first, second, unguarded) = match err {
        PetriNetError::UnguardedConflict { place, first, second } => (place, first, second, true),
        PetriNetError::DuplicateConflictGuard { place, first, second } => {
            (place, first, second, false)
        }
        PetriNetError::EmptyPlaces
        | PetriNetError::TooManyPlaces { .. }
        | PetriNetError::TooManyTransitions { .. }
        | PetriNetError::DuplicatePlace(_)
        | PetriNetError::DuplicateTransition(_)
        | PetriNetError::UnknownInputPlace { .. }
        | PetriNetError::UnknownOutputPlace { .. } => return false,
    };
    let find = |id: TransitionId| w.transitions.iter().position(|t| tid(t.id) == id);
    let (Some(a), Some(b)) = (find(first), find(second)) else {
        return false;
    };
    if a >= b {
        return false;
    }
    let p = place.as_u16();
    w.transitions[a].inputs.iter().filter(|x| x.0 == p).any(|x| {
        w.transitions[b].inputs.iter().filter(|y| y.0 == p).any(|y| {
            let conflict = arcs_conflict((a, p, x.2), (b, p, y.2));
            conflict && unguarded == (x.2.is_none() || y.2.is_none())
        })
    })
}

fn ref_workflow_error(w: &RawWf) -> Option<WorkflowNetError> {
    if w.entry == w.exit {
        return Some(WorkflowNetError::SameEntryAndExit(pid(w.entry)));
    }
    let has = |p: u16| w.places.contains(&p);
    if !has(w.entry) {
        return Some(WorkflowNetError::UnknownEntryPlace(pid(w.entry)));
    }
    if !has(w.exit) {
        return Some(WorkflowNetError::UnknownExitPlace(pid(w.exit)));
    }
    if let Some(t) = w.transitions.iter().find(|t| t.outputs.contains(&w.entry)) {
        return Some(WorkflowNetError::EntryHasIncomingArc { transition: tid(t.id) });
    }
    if let Some(t) = w.transitions.iter().find(|t| t.inputs.iter().any(|i| i.0 == w.exit)) {
        return Some(WorkflowNetError::ExitHasOutgoingArc { transition: tid(t.id) });
    }
    let mut seen = BTreeSet::new();
    for &term in &w.terminals {
        if !seen.insert(term) {
            return Some(WorkflowNetError::DuplicateTerminal(pid(term)));
        }
        if !has(term) {
            return Some(WorkflowNetError::UnknownTerminalPlace(pid(term)));
        }
        if term == w.entry || term == w.exit {
            return Some(WorkflowNetError::TerminalConflictsWithEndpoint(pid(term)));
        }
        if let Some(t) = w.transitions.iter().find(|t| t.inputs.iter().any(|i| i.0 == term)) {
            return Some(WorkflowNetError::TerminalHasOutgoingArc {
                place: pid(term),
                transition: tid(t.id),
            });
        }
        let deg: usize =
            w.transitions.iter().map(|t| t.outputs.iter().filter(|&&o| o == term).count()).sum();
        if deg != 1 {
            return Some(WorkflowNetError::TerminalInvalidInDegree {
                place: pid(term),
                in_degree: deg,
            });
        }
    }
    let mut fwd: BTreeSet<u16> = BTreeSet::from([w.entry]);
    loop {
        let before = fwd.len();
        for t in &w.transitions {
            if t.inputs.iter().any(|i| fwd.contains(&i.0)) {
                fwd.extend(&t.outputs);
            }
        }
        if fwd.len() == before {
            break;
        }
    }
    if let Some(&p) = w.places.iter().find(|p| !fwd.contains(p)) {
        return Some(WorkflowNetError::UnreachablePlaceFromEntry(pid(p)));
    }
    let mut bwd: BTreeSet<u16> = BTreeSet::from([w.exit]);
    bwd.extend(&w.terminals);
    let mut tdone: BTreeSet<u16> = BTreeSet::new();
    loop {
        let before = bwd.len() + tdone.len();
        for t in &w.transitions {
            if t.outputs.iter().any(|o| bwd.contains(o)) {
                let _new = tdone.insert(t.id);
                bwd.extend(t.inputs.iter().map(|i| i.0));
            }
        }
        if bwd.len() + tdone.len() == before {
            break;
        }
    }
    if let Some(&p) = w.places.iter().find(|p| !bwd.contains(p)) {
        return Some(WorkflowNetError::PlaceCannotReachExitOrTerminal(pid(p)));
    }
    if let Some(t) = w.transitions.iter().find(|t| !tdone.contains(&t.id)) {
        return Some(WorkflowNetError::TransitionCannotReachExitOrTerminal(tid(t.id)));
    }
    None
}

enum BuildErr {
    Transition(TransitionError),
    Net(PetriNetError),
    Workflow(WorkflowNetError),
}

fn build(w: &RawWf) -> Result<Wf, BuildErr> {
    let mut trs = Vec::new();
    for t in &w.transitions {
        trs.push(
            Transition::try_new(
                tid(t.id),
                raw_inputs(t),
                t.outputs.iter().map(|&p| pid(p)).collect(),
                raw_body(t),
            )
            .map_err(BuildErr::Transition)?,
        );
    }
    let net = PetriNet::try_new(w.places.iter().map(|&p| pid(p)).collect(), trs)
        .map_err(BuildErr::Net)?;
    WorkflowNet::try_new(
        net,
        pid(w.entry),
        pid(w.exit),
        w.terminals.iter().map(|&p| pid(p)).collect(),
    )
    .map_err(BuildErr::Workflow)
}

fn check_construction(w: &RawWf) -> Result<Option<Wf>, SimError> {
    let got = build(w);
    let expected_tr = w.transitions.iter().find_map(ref_transition_error);
    match (expected_tr, &got) {
        (Some(e), Err(BuildErr::Transition(g))) if e == *g => {
            if g.to_string().is_empty() {
                return Err(fail("t0_petri_display"));
            }
            return Ok(None);
        }
        (Some(_), _) => return Err(fail("t0_petri_transition_err")),
        (None, Err(BuildErr::Transition(_))) => return Err(fail("t0_petri_transition_unexpected")),
        (None, _) => {}
    }
    match (ref_net_error(w), &got) {
        (Some(Some(e)), Err(BuildErr::Net(g))) if e == *g => {
            drop(g.to_string());
            return Ok(None);
        }
        (Some(None), Err(BuildErr::Net(g))) if check_conflict_witness(w, *g) => {
            drop(g.to_string());
            return Ok(None);
        }
        (Some(_), _) => return Err(fail("t0_petri_net_err")),
        (None, Err(BuildErr::Net(_))) => return Err(fail("t0_petri_net_unexpected")),
        (None, _) => {}
    }
    match (ref_workflow_error(w), got) {
        (Some(e), Err(BuildErr::Workflow(g))) if e == g => {
            drop(g.to_string());
            Ok(None)
        }
        (None, Ok(wf)) => {
            if wf.entry() != pid(w.entry)
                || wf.exit() != pid(w.exit)
                || wf.terminals().len() != w.terminals.len()
                || wf.net().places().len() != w.places.len()
                || wf.composite_depth() != ref_depth(&wf)
            {
                return Err(fail("t0_petri_accessors"));
            }
            for t in wf.net().transitions() {
                let deps = t.dependency_inputs().count();
                let ctrls = t.control_inputs().count();
                if deps + ctrls != t.inputs().len()
                    || t.is_atomic() == t.is_composite()
                    || wf.net().transition(t.id()).map(Transition::id) != Some(t.id())
                {
                    return Err(fail("t0_petri_transition_accessors"));
                }
                for port in t.inputs() {
                    if port.is_control() == port.is_dependency()
                        || !wf.net().has_place(port.place())
                        || wf.is_terminal(port.place())
                    {
                        return Err(fail("t0_petri_port_accessors"));
                    }
                }
            }
            Ok(Some(wf))
        }
        _ => Err(fail("t0_petri_workflow_err")),
    }
}

#[allow(clippy::too_many_lines, reason = "26-family structural mutation dispatch")]
#[allow(clippy::many_single_char_names, reason = "concise mutation locals")]
fn mutate(rng: &mut SimRng, w: &RawWf, children: &[(Wf, usize)]) -> RawWf {
    let mut m = w.clone();
    let any_place = |rng: &mut SimRng, m: &RawWf| m.places[rng.next_usize_below(m.places.len())];
    let fresh_place = |m: &RawWf| (1..=4096u16).find(|p| !m.places.contains(p)).unwrap_or(4096);
    let nt = m.transitions.len();
    match rng.next_usize_below(26) {
        0 => m.exit = m.entry,
        1 => m.entry = fresh_place(&m),
        2 => m.exit = fresh_place(&m),
        3 if nt > 0 => {
            let i = rng.next_usize_below(nt);
            m.transitions[i].outputs.push(m.entry);
        }
        4 if nt > 0 => {
            let i = rng.next_usize_below(nt);
            let g = rng.chance_percent(50).then_some(1000);
            m.transitions[i].inputs.push((m.exit, PortKind::Control, g));
        }
        5 => m.terminals.push(any_place(rng, &m)),
        6 => m.terminals.push(fresh_place(&m)),
        7 => m.terminals.push(m.entry),
        8 => m.terminals.push(m.exit),
        9 if !m.terminals.is_empty() => m.terminals.push(m.terminals[0]),
        10 => m.places.push(fresh_place(&m)),
        11 if nt > 0 => {
            let p = fresh_place(&m);
            m.places.push(p);
            let i = rng.next_usize_below(nt);
            m.transitions[i].outputs.push(p);
        }
        12 if nt > 0 => {
            let i = rng.next_usize_below(nt);
            m.transitions[i].outputs.clear();
        }
        13 => m.places.push(any_place(rng, &m)),
        14 if nt > 0 => {
            let i = rng.next_usize_below(nt);
            let mut dup = m.transitions[i].clone();
            dup.outputs.clear();
            m.transitions.push(dup);
        }
        15 if nt > 0 => {
            let i = rng.next_usize_below(nt);
            let p = fresh_place(&m);
            m.transitions[i].inputs.push((p, PortKind::Dependency, None));
        }
        16 if nt > 0 => {
            let i = rng.next_usize_below(nt);
            let p = fresh_place(&m);
            m.transitions[i].outputs.push(p);
        }
        17 if nt > 0 => {
            let i = rng.next_usize_below(nt);
            let (p, _, g) = m.transitions[i].inputs[0];
            let guard = if rng.chance_percent(50) { None } else { g };
            let id = (1..=4096u16)
                .rev()
                .find(|c| !m.transitions.iter().any(|t| t.id == *c))
                .unwrap_or(1);
            m.transitions.push(RawTr {
                id,
                inputs: vec![(p, PortKind::Dependency, guard)],
                outputs: vec![m.exit],
                body: RawBody::Atomic(7),
            });
        }
        18 if nt > 0 => {
            let i = rng.next_usize_below(nt);
            m.transitions[i].inputs.clear();
        }
        19 if nt > 0 => {
            let i = rng.next_usize_below(nt);
            let p = m.transitions[i].inputs[0];
            m.transitions[i].inputs = vec![p; MAX_INPUT_PORTS + 1];
        }
        20 if nt > 0 => {
            let i = rng.next_usize_below(nt);
            let p = m.transitions[i].outputs.first().copied().unwrap_or(m.exit);
            m.transitions[i].outputs = vec![p; MAX_OUTPUT_PLACES + rng.next_usize_below(2)];
        }
        21 => m.places.clear(),
        22 => {
            let mut extra = 1u16;
            while m.places.len() <= MAX_PLACES {
                if !m.places.contains(&extra) {
                    m.places.push(extra);
                }
                extra += 1;
            }
        }
        23 if nt > 0 => {
            let base = m.transitions[0].clone();
            let mut next = 1u16;
            while m.transitions.len() <= MAX_TRANSITIONS {
                if !m.transitions.iter().any(|t| t.id == next) {
                    let mut c = base.clone();
                    c.id = next;
                    m.transitions.push(c);
                }
                next += 1;
            }
        }
        24 if nt > 0 && !children.is_empty() => {
            let i = rng.next_usize_below(nt);
            let (c, d) = &children[rng.next_usize_below(children.len())];
            m.transitions[i].body = RawBody::Composite(Box::new(c.clone()), *d);
        }
        _ if nt > 1 => {
            let i = rng.next_usize_below(nt);
            drop(m.transitions.remove(i));
        }
        _ => {}
    }
    m
}

fn depth_chain(depth: usize) -> Option<(Wf, usize)> {
    let mut cur: Option<Wf> = None;
    for _ in 0..depth {
        let body =
            cur.map_or(TransitionBody::Atomic(1), |c| TransitionBody::Composite(Box::new(c)));
        let t = Transition::try_new(
            tid(1),
            vec![InputPort::dependency(pid(1), None)],
            vec![pid(2)],
            body,
        )
        .ok()?;
        let net = PetriNet::try_new(vec![pid(1), pid(2)], vec![t]).ok()?;
        cur = Some(WorkflowNet::try_new(net, pid(1), pid(2), vec![]).ok()?);
    }
    cur.map(|c| {
        let d = ref_depth(&c);
        (c, d)
    })
}

type RefMarking = BTreeMap<PlaceId, Vec<Tok>>;

fn ref_push(m: &mut RefMarking, p: PlaceId, t: Tok) {
    let v = m.entry(p).or_default();
    v.push(t);
    v.sort();
}

fn ref_fire(
    wf: &Wf,
    m: &RefMarking,
    t: TransitionId,
    sel: &[usize],
    produced: Tok,
) -> Result<(RefMarking, Vec<Tok>), FireError> {
    let Some(tr) = wf.net().transitions().iter().find(|x| x.id() == t) else {
        return Err(FireError::UnknownTransition(t));
    };
    if sel.len() != tr.inputs().len() {
        return Err(FireError::InputArityMismatch {
            expected: tr.inputs().len(),
            actual: sel.len(),
        });
    }
    let mut used = Vec::new();
    let mut consumed = Vec::new();
    for (pi, (port, &ix)) in tr.inputs().iter().zip(sel).enumerate() {
        let toks = m.get(&port.place()).map_or(&[][..], Vec::as_slice);
        if ix >= toks.len() {
            return Err(FireError::TokenIndexOutOfBounds {
                place: port.place(),
                index: ix,
                available: toks.len(),
            });
        }
        if used.contains(&(port.place(), ix)) {
            return Err(FireError::DuplicateTokenSelection { place: port.place(), index: ix });
        }
        used.push((port.place(), ix));
        if let Some(g) = port.guard()
            && toks[ix].tag() != g
        {
            return Err(FireError::GuardMismatch { place: port.place(), port_index: pi });
        }
        consumed.push(toks[ix]);
    }
    let mut next = m.clone();
    for (p, toks) in &mut next {
        let mut keep = Vec::new();
        for (i, tk) in toks.iter().enumerate() {
            if !used.contains(&(*p, i)) {
                keep.push(*tk);
            }
        }
        *toks = keep;
    }
    next.retain(|_, v| !v.is_empty());
    for &o in tr.outputs() {
        ref_push(&mut next, o, produced);
    }
    Ok((next, consumed))
}

fn marking_matches(m: &Marking<Tok>, r: &RefMarking) -> bool {
    let got: Vec<(PlaceId, Vec<Tok>)> = m.places().map(|(p, s)| (p, s.to_vec())).collect();
    let want: Vec<(PlaceId, Vec<Tok>)> = r.iter().map(|(p, v)| (*p, v.clone())).collect();
    got == want
        && m.total_tokens() == r.values().map(Vec::len).sum::<usize>()
        && m.is_empty() == r.is_empty()
        && r.iter().all(|(p, v)| m.count_at(*p) == v.len() && m.tokens_at(*p) == v.as_slice())
}

fn random_token(rng: &mut SimRng, guards: &[GuardTag]) -> Tok {
    let tag = if !guards.is_empty() && rng.chance_percent(70) {
        guards[rng.next_usize_below(guards.len())]
    } else {
        gtag(1 + u16::try_from(rng.next_usize_below(1024)).unwrap_or(0))
    };
    ColoredToken::new(
        u8::try_from(rng.next_usize_below(4)).unwrap_or(0),
        u8::try_from(rng.next_usize_below(4)).unwrap_or(0),
        tag,
    )
}

fn check_firing(rng: &mut SimRng, wf: &Wf, report: &mut PetriModelReport) -> Result<(), SimError> {
    let guards: Vec<GuardTag> = wf
        .net()
        .transitions()
        .iter()
        .flat_map(|t| t.inputs().iter().filter_map(|p| p.guard().copied()))
        .collect();
    let start = random_token(rng, &guards);
    let mut marking = wf.initial_marking(start);
    let mut model: RefMarking = BTreeMap::new();
    ref_push(&mut model, wf.entry(), start);
    for _ in 0..rng.next_usize_below(4) {
        let p = wf.net().places()[rng.next_usize_below(wf.net().places().len())];
        let tk = random_token(rng, &guards);
        marking.push(p, tk);
        ref_push(&mut model, p, tk);
    }
    for _ in 0..24 {
        report.fire_steps += 1;
        let trs = wf.net().transitions();
        let tr_id = if rng.chance_percent(5) {
            tid(4096)
        } else {
            trs[rng.next_usize_below(trs.len())].id()
        };
        let sel: Vec<usize> = match wf.net().transition(tr_id) {
            Some(tr) if rng.chance_percent(70) => {
                let mut taken: Vec<(PlaceId, usize)> = Vec::new();
                tr.inputs()
                    .iter()
                    .map(|port| {
                        let toks = marking.tokens_at(port.place());
                        let pick = (0..toks.len()).find(|&i| {
                            !taken.contains(&(port.place(), i))
                                && port.guard().is_none_or(|g| toks[i].matches_guard(g))
                        });
                        let i = pick.unwrap_or(0);
                        taken.push((port.place(), i));
                        i
                    })
                    .collect()
            }
            Some(tr) => {
                let n =
                    if rng.chance_percent(10) { tr.inputs().len() + 1 } else { tr.inputs().len() };
                (0..n).map(|_| rng.next_usize_below(3)).collect()
            }
            None => vec![0],
        };
        let produced = random_token(rng, &guards);
        let expected = ref_fire(wf, &model, tr_id, &sel, produced);
        let enabled = wf.is_enabled(&marking, tr_id, &sel);
        let got = wf.fire(&marking, tr_id, &sel, &produced);
        match (expected, got) {
            (Ok((m2, c2)), Ok(out)) => {
                if !enabled || out.consumed() != c2.as_slice() {
                    return Err(fail("t0_petri_fire_consumed"));
                }
                let (next, consumed) = out.into_parts();
                if consumed != c2 || !marking_matches(&next, &m2) {
                    return Err(fail("t0_petri_fire_marking"));
                }
                marking = next;
                model = m2;
            }
            (Err(e), Err(g)) if e == g && !enabled => {
                if g.to_string().is_empty() {
                    return Err(fail("t0_petri_fire_display"));
                }
            }
            _ => return Err(fail("t0_petri_fire_mismatch")),
        }
        if rng.chance_percent(10) {
            let p = wf.net().places()[rng.next_usize_below(wf.net().places().len())];
            let ix = rng.next_usize_below(3);
            let got = marking.remove_at(p, ix);
            let want = model.get_mut(&p).and_then(|v| (ix < v.len()).then(|| v.remove(ix)));
            model.retain(|_, v| !v.is_empty());
            if got != want || !marking_matches(&marking, &model) {
                return Err(fail("t0_petri_remove_at"));
            }
        }
    }
    if marking != marking.clone() || Marking::<Tok>::default() != Marking::empty() {
        return Err(fail("t0_petri_marking_eq"));
    }
    serde_marking(rng, &marking, report)
}

#[allow(clippy::too_many_lines, reason = "reference splice preconditions and map verification")]
fn check_splice(
    rng: &mut SimRng,
    parent: &Wf,
    child: &Wf,
    report: &mut PetriModelReport,
) -> Result<(), SimError> {
    report.splices += 1;
    let target = if rng.chance_percent(5) {
        tid(4096)
    } else {
        let trs = parent.net().transitions();
        trs[rng.next_usize_below(trs.len())].id()
    };
    let got = parent.splice(target, child);
    let expected_err = (|| {
        let Some(tt) = parent.net().transition(target) else {
            return Some(SpliceError::UnknownTargetTransition(target));
        };
        let child_non_exit = child.net().places().len() - 1;
        let tp = parent.net().places().len() + child_non_exit;
        if tp > MAX_PLACES {
            return Some(SpliceError::PlaceLimitExceeded { total: tp, max: MAX_PLACES });
        }
        let tt_n = parent.net().transitions().len() + child.net().transitions().len();
        if tt_n > MAX_TRANSITIONS {
            return Some(SpliceError::TransitionLimitExceeded {
                total: tt_n,
                max: MAX_TRANSITIONS,
            });
        }
        let exit_deg: usize = child
            .net()
            .transitions()
            .iter()
            .map(|t| t.outputs().iter().filter(|&&o| o == child.exit()).count())
            .sum();
        for &o in tt.outputs() {
            if parent.is_terminal(o) && exit_deg != 1 {
                return Some(SpliceError::TerminalInDegreeExceeded {
                    place: o,
                    in_degree: exit_deg,
                });
            }
        }
        for ct in child.net().transitions() {
            let n: usize = ct
                .outputs()
                .iter()
                .map(|&o| if o == child.exit() { tt.outputs().len() } else { 1 })
                .sum();
            if n > MAX_OUTPUT_PLACES {
                return Some(SpliceError::OutputPortLimitExceeded {
                    transition: ct.id(),
                    count: n,
                    max: MAX_OUTPUT_PLACES,
                });
            }
        }
        None
    })();
    let spliced = match (expected_err, got) {
        (Some(e), Err(g)) if e == g => {
            drop(g.to_string());
            return Ok(());
        }
        (None, Ok(s)) => s,
        _ => return Err(fail("t0_petri_splice_err")),
    };
    let parent_places: BTreeSet<PlaceId> = parent.net().places().iter().copied().collect();
    let fresh_p: Vec<PlaceId> = (1..=4096u16)
        .map(pid)
        .filter(|p| !parent_places.contains(p))
        .take(child.net().places().len() - 1)
        .collect();
    let child_non_exit: Vec<PlaceId> =
        child.net().places().iter().copied().filter(|&p| p != child.exit()).collect();
    let want_place_map: BTreeMap<PlaceId, PlaceId> =
        child_non_exit.iter().copied().zip(fresh_p.iter().copied()).collect();
    let parent_tids: BTreeSet<TransitionId> =
        parent.net().transitions().iter().map(Transition::id).collect();
    let fresh_t: Vec<TransitionId> = (1..=4096u16)
        .map(tid)
        .filter(|t| !parent_tids.contains(t))
        .take(child.net().transitions().len())
        .collect();
    let want_transition_map: BTreeMap<TransitionId, TransitionId> =
        child.net().transitions().iter().map(Transition::id).zip(fresh_t.iter().copied()).collect();
    if *spliced.place_map() != want_place_map
        || *spliced.transition_map() != want_transition_map
        || spliced.spliced_entry() != want_place_map[&child.entry()]
    {
        return Err(fail("t0_petri_splice_maps"));
    }
    let wf = spliced.workflow();
    let Some(tt) = wf.net().transition(target) else {
        return Err(fail("t0_petri_splice_target"));
    };
    if tt.outputs() != [spliced.spliced_entry()] {
        return Err(fail("t0_petri_splice_target_outputs"));
    }
    let net = PetriNet::try_new(wf.net().places().to_vec(), wf.net().transitions().to_vec());
    let revalidated = net.map_err(BuildErr::Net).and_then(|n| {
        WorkflowNet::try_new(n, wf.entry(), wf.exit(), wf.terminals().to_vec())
            .map_err(BuildErr::Workflow)
    });
    match revalidated {
        Ok(r) if r == *wf => {}
        _ => return Err(fail("t0_petri_splice_revalidate")),
    }
    if ref_depth(wf) != wf.composite_depth()
        || wf.composite_depth() != parent.composite_depth().max(child.composite_depth())
    {
        return Err(fail("t0_petri_splice_depth"));
    }
    let (w2, e2, pm2, tm2) = spliced.clone().into_parts();
    if w2 != spliced.into_workflow()
        || e2 != want_place_map[&child.entry()]
        || pm2 != want_place_map
        || tm2 != want_transition_map
    {
        return Err(fail("t0_petri_splice_parts"));
    }
    check_firing(rng, &w2, report)
}

fn hostile_variants(v: &serde_json::Value, rng: &mut SimRng, keep: usize) -> Vec<(String, bool)> {
    fn walk(
        v: &serde_json::Value,
        path: &mut Vec<serde_json::Value>,
        out: &mut Vec<Vec<serde_json::Value>>,
    ) {
        match v {
            serde_json::Value::Object(map) => {
                out.push(path.clone());
                for (k, child) in map {
                    path.push(serde_json::Value::String(k.clone()));
                    walk(child, path, out);
                    drop(path.pop());
                }
            }
            serde_json::Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    path.push(serde_json::Value::from(i));
                    walk(child, path, out);
                    drop(path.pop());
                }
            }
            serde_json::Value::Null
            | serde_json::Value::Bool(_)
            | serde_json::Value::Number(_)
            | serde_json::Value::String(_) => {}
        }
    }
    fn render(v: &serde_json::Value, path: &[serde_json::Value], obj_text: &str) -> String {
        let mut root = v.clone();
        let mut cur = &mut root;
        for seg in path {
            cur = match seg {
                serde_json::Value::String(k) => &mut cur[k.as_str()],
                serde_json::Value::Number(n) => {
                    &mut cur[usize::try_from(n.as_u64().unwrap_or(0)).unwrap_or(0)]
                }
                serde_json::Value::Null
                | serde_json::Value::Bool(_)
                | serde_json::Value::Array(_)
                | serde_json::Value::Object(_) => cur,
            };
        }
        *cur = serde_json::Value::String("__T0_PLACEHOLDER__".to_owned());
        let text = serde_json::to_string(&root).unwrap_or_default();
        text.replacen("\"__T0_PLACEHOLDER__\"", obj_text, 1)
    }
    let mut paths = Vec::new();
    walk(v, &mut Vec::new(), &mut paths);
    rng.shuffle(&mut paths);
    paths.truncate(keep);
    let mut out = Vec::new();
    for path in paths {
        let mut cur = v;
        for seg in &path {
            cur = match seg {
                serde_json::Value::String(k) => &cur[k.as_str()],
                serde_json::Value::Number(n) => {
                    &cur[usize::try_from(n.as_u64().unwrap_or(0)).unwrap_or(0)]
                }
                serde_json::Value::Null
                | serde_json::Value::Bool(_)
                | serde_json::Value::Array(_)
                | serde_json::Value::Object(_) => cur,
            };
        }
        let serde_json::Value::Object(map) = cur.clone() else {
            continue;
        };
        if map.len() == 1 && map.keys().all(|k| k == "Atomic" || k == "Composite") {
            continue;
        }
        let keys: Vec<String> = map.keys().cloned().collect();
        let obj_text = serde_json::to_string(&map).unwrap_or_default();
        let unk = format!("{},\"t0_unknown\":1}}", &obj_text[..obj_text.len() - 1]);
        out.push((render(v, &path, &unk), false));
        for k in &keys {
            let val = serde_json::to_string(&map[k]).unwrap_or_default();
            let dup = format!("{},\"{k}\":{val}}}", &obj_text[..obj_text.len() - 1]);
            out.push((render(v, &path, &dup), false));
            let mut missing = map.clone();
            drop(missing.remove(k));
            let must_fail = k != "guard";
            out.push((
                render(v, &path, &serde_json::to_string(&missing).unwrap_or_default()),
                must_fail,
            ));
            let mut confused = map.clone();
            drop(confused.insert(k.clone(), serde_json::Value::Bool(true)));
            out.push((
                render(v, &path, &serde_json::to_string(&confused).unwrap_or_default()),
                true,
            ));
        }
        out.push((render(v, &path, "[]"), true));
    }
    out
}

fn serde_workflow(
    rng: &mut SimRng,
    wf: &Wf,
    report: &mut PetriModelReport,
) -> Result<(), SimError> {
    let Ok(text) = serde_json::to_string(wf) else {
        return Err(fail("t0_petri_ser"));
    };
    if serde_json::from_str::<Wf>(&text).ok().as_ref() != Some(wf) {
        return Err(fail("t0_petri_serde_roundtrip"));
    }
    report.serde_cases += 1;
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Ok(());
    };
    let variants = hostile_variants(&value, rng, 6);
    for _ in 0..variants.len().min(12) {
        let (bad, must_fail) = &variants[rng.next_usize_below(variants.len())];
        report.serde_cases += 1;
        match serde_json::from_str::<Wf>(bad) {
            Ok(got) => {
                if *must_fail || bad.contains("t0_unknown") {
                    return Err(fail("t0_petri_serde_hostile_accepted"));
                }
                let again = serde_json::to_string(&got).unwrap_or_default();
                if serde_json::from_str::<Wf>(&again).ok().as_ref() != Some(&got) {
                    return Err(fail("t0_petri_serde_hostile_roundtrip"));
                }
            }
            Err(e) => {
                if e.to_string().is_empty() {
                    return Err(fail("t0_petri_serde_msg"));
                }
            }
        }
    }
    if let Some(t) = wf.net().transitions().first() {
        let tt = serde_json::to_string(t).unwrap_or_default();
        if serde_json::from_str::<Transition<u32, GuardTag>>(&tt).ok().as_ref() != Some(t) {
            return Err(fail("t0_petri_serde_transition"));
        }
        if let Some(p) = t.inputs().first() {
            let pt = serde_json::to_string(p).unwrap_or_default();
            if serde_json::from_str::<InputPort<GuardTag>>(&pt).ok().as_ref() != Some(p) {
                return Err(fail("t0_petri_serde_port"));
            }
        }
        let mut tv: serde_json::Value = serde_json::from_str(&tt).unwrap_or_default();
        tv["inputs"] = serde_json::Value::Array(vec![]);
        if serde_json::from_value::<Transition<u32, GuardTag>>(tv).is_ok() {
            return Err(fail("t0_petri_serde_empty_inputs"));
        }
    }
    let nt = serde_json::to_string(wf.net()).unwrap_or_default();
    if serde_json::from_str::<PetriNet<u32, GuardTag>>(&nt).ok().as_ref() != Some(wf.net()) {
        return Err(fail("t0_petri_serde_net"));
    }
    for bad in [
        r#"{"place":0,"kind":"dependency"}"#,
        r#"{"place":4097,"kind":"control"}"#,
        r#"{"place":1,"kind":"bogus"}"#,
        "7",
    ] {
        if serde_json::from_str::<InputPort<GuardTag>>(bad).is_ok() {
            return Err(fail("t0_petri_serde_port_domain"));
        }
    }
    Ok(())
}

fn serde_marking(
    rng: &mut SimRng,
    m: &Marking<Tok>,
    report: &mut PetriModelReport,
) -> Result<(), SimError> {
    report.serde_cases += 1;
    let text = serde_json::to_string(m).unwrap_or_default();
    if serde_json::from_str::<Marking<Tok>>(&text).ok().as_ref() != Some(m) {
        return Err(fail("t0_petri_serde_marking"));
    }
    let mut shuffled: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
    if let Some(places) = shuffled["places"].as_object_mut() {
        for v in places.values_mut() {
            if let Some(arr) = v.as_array_mut() {
                arr.reverse();
            }
        }
    }
    if serde_json::from_value::<Marking<Tok>>(shuffled).ok().as_ref() != Some(m) {
        return Err(fail("t0_petri_serde_marking_canonical"));
    }
    if serde_json::from_str::<Marking<Tok>>(r#"{"places":{"1":[],"1":[]}}"#).is_ok()
        || serde_json::from_str::<Marking<Tok>>(r#"{"places":{},"x":1}"#).is_ok()
    {
        return Err(fail("t0_petri_serde_marking_hostile"));
    }
    if let Some((_, toks)) = m.places().next() {
        let tk = toks[0];
        let tt = serde_json::to_string(&tk).unwrap_or_default();
        if serde_json::from_str::<Tok>(&tt).ok() != Some(tk) {
            return Err(fail("t0_petri_serde_token"));
        }
        let (o, d, g) = tk.into_parts();
        if (o, d, g) != (*tk.origin(), *tk.data(), *tk.tag()) {
            return Err(fail("t0_petri_token_parts"));
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&tt) {
            for (bad, _) in hostile_variants(&v, rng, 2) {
                if rng.chance_percent(50) && serde_json::from_str::<Tok>(&bad).is_ok() {
                    return Err(fail("t0_petri_serde_token_hostile"));
                }
            }
        }
    }
    Ok(())
}

pub(super) fn run_tier0_petri_model(seed: u64) -> Result<PetriModelReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x7e7a_0b1d_5eed_0001);
    let mut report = PetriModelReport::default();
    let mut children: Vec<(Wf, usize)> = Vec::new();
    if rng.chance_percent(35) {
        let d = MAX_COMPOSITE_DEPTH + rng.next_usize_below(2);
        if let Some(c) = depth_chain(d) {
            children.push(c);
        }
    }
    let mut valid: Vec<Wf> = Vec::new();
    for round in 0..8 {
        let steps = if round == 0 && rng.chance_percent(25) {
            40 + rng.next_usize_below(30)
        } else {
            1 + rng.next_usize_below(10)
        };
        let raw = gen_valid(&mut rng, steps, &children);
        report.constructor_cases += 1;
        let Some(wf) = check_construction(&raw)? else {
            return Err(fail("t0_petri_generator_invalid"));
        };
        if children.len() < 6 && rng.chance_percent(50) {
            children.push((wf.clone(), ref_depth(&wf)));
        }
        if round == 0
            && let Some((chain, d)) =
                children.first().filter(|(_, d)| *d >= MAX_COMPOSITE_DEPTH - 1)
        {
            let mut deep = raw.clone();
            deep.transitions[0].body = RawBody::Composite(Box::new(chain.clone()), *d);
            report.constructor_cases += 1;
            drop(check_construction(&deep)?);
        }
        for _ in 0..3 {
            let mutated = mutate(&mut rng, &raw, &children);
            report.constructor_cases += 1;
            drop(check_construction(&mutated)?);
        }
        if rng.chance_percent(60) {
            check_firing(&mut rng, &wf, &mut report)?;
        }
        if rng.chance_percent(40) {
            serde_workflow(&mut rng, &wf, &mut report)?;
        }
        valid.push(wf);
    }
    for _ in 0..8 {
        let p = &valid[rng.next_usize_below(valid.len())];
        let c = &valid[rng.next_usize_below(valid.len())];
        check_splice(&mut rng, p, c, &mut report)?;
    }
    if rng.chance_percent(30) {
        let mut cur = valid[0].clone();
        let child = valid[rng.next_usize_below(valid.len())].clone();
        for _ in 0..48 {
            let trs = cur.net().transitions();
            let target = trs[rng.next_usize_below(trs.len())].id();
            check_splice(&mut rng, &cur, &child, &mut report)?;
            match cur.splice(target, &child) {
                Ok(s) => cur = s.into_workflow(),
                Err(_) => break,
            }
        }
    }
    Ok(report)
}
