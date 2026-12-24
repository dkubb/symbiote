//! Transitive-closure causal reference-model conformance track for `symbiote-event-log`.

use std::collections::{BTreeMap, BTreeSet};

use symbiote_event_log::{
    Accepted, CausalDepth, CausalRecord, DEFAULT_MAX_EVENTS, EventCapacity, EventId, EventLog,
    EventLogIdSnapshot, Proposal, Refusal,
};
use symbiote_sim::{OracleError, SimError, SimRng};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct EventLogModelReport {
    pub(super) proposals: usize,
    pub(super) accepted: usize,
    pub(super) refused: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Ev {
    causes: Vec<EventId>,
    tag: u8,
}

impl CausalRecord for Ev {
    fn causes(&self) -> &[EventId] {
        &self.causes
    }
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn eid(p: u16, s: u64) -> Result<EventId, SimError> {
    EventId::try_new(p.max(1), s.max(1)).or(Err(fail("t0_evlog_eid")))
}

#[derive(Debug, Clone, Default)]
struct Model {
    order: Vec<EventId>,
    events: BTreeMap<EventId, (Ev, u32)>,
    rejected: BTreeSet<EventId>,
    max: usize,
}

impl Model {
    fn capped(&self, e: Refusal<u8>) -> (Refusal<u8>, bool) {
        if matches!(e, Refusal::RepeatedAcceptedId(_) | Refusal::RepeatedRejectedId(_)) {
            (e, false)
        } else if self.rejected.len() >= self.max {
            (Refusal::CapacityExceeded, false)
        } else {
            (e, true)
        }
    }

    fn ancestors(&self, causes: &[EventId]) -> BTreeSet<EventId> {
        let mut out = BTreeSet::new();
        let mut stack: Vec<EventId> = causes.to_vec();
        while let Some(e) = stack.pop() {
            if out.insert(e)
                && let Some((ev, _)) = self.events.get(&e)
            {
                stack.extend(ev.causes.iter().copied());
            }
        }
        out
    }

    fn check(&self, id: EventId, ev: &Ev) -> Result<u32, Refusal<u8>> {
        if self.events.contains_key(&id) {
            return Err(Refusal::RepeatedAcceptedId(id));
        }
        if self.rejected.contains(&id) {
            return Err(Refusal::RepeatedRejectedId(id));
        }
        if self.order.len() >= self.max {
            return Err(Refusal::CapacityExceeded);
        }
        let mut depth = 0u32;
        for &c in &ev.causes {
            let Some((_, d)) = self.events.get(&c) else {
                return Err(Refusal::MissingCause(c));
            };
            let anc = self.ancestors(&[c]);
            if let Some(worst) =
                anc.iter().filter(|a| a.producer() == id.producer()).max_by_key(|a| *a.seq())
                && *worst.seq() >= *id.seq()
            {
                return Err(Refusal::NonMonotonicProducerCause { proposed: id, cause: *worst });
            }
            depth = depth.max(d + 1);
        }
        if ev.causes.iter().any(|c| self.events.get(c).is_some_and(|(_, d)| *d == 65_535)) {
            return Err(Refusal::CapacityExceeded);
        }
        Ok(depth)
    }
}

fn compare_state(log: &EventLog<Ev>, m: &Model) -> Result<(), SimError> {
    let ids: Vec<EventId> = log.accepted().iter().map(Accepted::id).collect();
    if ids != m.order
        || log.rejected() != &m.rejected
        || log.len() != m.order.len()
        || log.is_empty() != m.order.is_empty()
    {
        return Err(fail("t0_evlog_state"));
    }
    for a in log.accepted() {
        let Some((ev, d)) = m.events.get(&a.id()) else {
            return Err(fail("t0_evlog_unknown_accepted"));
        };
        if a.payload() != ev
            || a.depth().as_u32() != *d
            || log.causal_depth(a.id()) != Some(a.depth())
            || log.get(a.id()) != Some(a)
            || !log.contains_accepted(a.id())
            || log.contains_rejected(a.id())
        {
            return Err(fail("t0_evlog_accepted_fields"));
        }
    }
    let snap = log.snapshot_ids();
    if snap.accepted() != ids.as_slice() || snap.rejected() != &m.rejected {
        return Err(fail("t0_evlog_snapshot"));
    }
    Ok(())
}

fn random_ev(rng: &mut SimRng, m: &Model, producers: u16) -> Result<Ev, SimError> {
    let mut causes = Vec::new();
    for _ in 0..rng.next_usize_below(4) {
        if !m.order.is_empty() && rng.chance_percent(85) {
            causes.push(m.order[rng.next_usize_below(m.order.len())]);
        } else {
            let p = 1 + u16::try_from(rng.next_usize_below(usize::from(producers))).unwrap_or(0);
            causes.push(eid(p, 1 + rng.next_u64() % 40)?);
        }
    }
    Ok(Ev { causes, tag: u8::try_from(rng.next_usize_below(256)).unwrap_or(0) })
}

fn check_causal_order(rng: &mut SimRng, log: &EventLog<Ev>, m: &Model) -> Result<(), SimError> {
    let mut perm = m.order.clone();
    match rng.next_usize_below(5) {
        0 => {}
        1 => rng.shuffle(&mut perm),
        2 if !perm.is_empty() => {
            let i = rng.next_usize_below(perm.len());
            perm[i] = perm[0];
        }
        3 => perm.push(eid(9, 9_999)?),
        _ if perm.len() > 1 => {
            let i = rng.next_usize_below(perm.len() - 1);
            perm.swap(i, i + 1);
        }
        _ => {}
    }
    let want = perm.len() == m.order.len() && {
        let mut seen = BTreeSet::new();
        perm.iter().all(|id| {
            let ok = m.events.get(id).is_some_and(|(ev, _)| {
                !seen.contains(id) && ev.causes.iter().all(|c| seen.contains(c))
            });
            let _fresh = seen.insert(*id);
            ok
        })
    };
    if log.is_valid_causal_order(&perm) != want {
        return Err(fail("t0_evlog_causal_order"));
    }
    Ok(())
}

fn check_serde(rng: &mut SimRng, log: &EventLog<Ev>) -> Result<(), SimError> {
    let snap = log.snapshot_ids();
    let text = serde_json::to_string(&snap).unwrap_or_default();
    if serde_json::from_str::<EventLogIdSnapshot>(&text).ok().as_ref() != Some(&snap) {
        return Err(fail("t0_evlog_snapshot_serde"));
    }
    if let Some(first) = snap.accepted().first() {
        let mut v: serde_json::Value = serde_json::from_str(&text).unwrap_or_default();
        let fv = serde_json::to_value(first).unwrap_or_default();
        if rng.chance_percent(50) {
            if let Some(a) = v["accepted"].as_array_mut() {
                a.push(fv);
            }
        } else if let Some(r) = v["rejected"].as_array_mut() {
            r.push(fv);
        }
        if serde_json::from_value::<EventLogIdSnapshot>(v).is_ok() {
            return Err(fail("t0_evlog_snapshot_hostile"));
        }
    }
    if serde_json::from_str::<EventLogIdSnapshot>(r#"{"accepted":[],"rejected":[],"x":0}"#).is_ok()
    {
        return Err(fail("t0_evlog_snapshot_unknown"));
    }
    let prop = Proposal::with_diagnostic(eid(1, 1)?, 1u32, 5u64);
    let pt = serde_json::to_string(&prop).unwrap_or_default();
    if serde_json::from_str::<Proposal<u32, u64>>(&pt).ok().as_ref() != Some(&prop)
        || *prop.diagnostic() != 5
        || prop.id() != eid(1, 1)?
        || *prop.payload() != 1
        || prop.clone().into_parts().2 != 5
    {
        return Err(fail("t0_evlog_proposal"));
    }
    Ok(())
}

fn step_restore_or_reject(
    mode: usize,
    log: &mut EventLog<Ev>,
    m: &mut Model,
    id: EventId,
    ev: &Ev,
    expected: &Result<u32, Refusal<u8>>,
    report: &mut EventLogModelReport,
) -> Result<(), SimError> {
    if mode == 2 {
        let mapped = log.restore_accepted(id, ev.clone()).map_err(|e| match e {
            Refusal::RepeatedAcceptedId(i) => Refusal::RepeatedAcceptedId(i),
            Refusal::RepeatedRejectedId(i) => Refusal::RepeatedRejectedId(i),
            Refusal::MissingCause(i) => Refusal::MissingCause(i),
            Refusal::NonMonotonicProducerCause { proposed, cause } => {
                Refusal::NonMonotonicProducerCause { proposed, cause }
            }
            Refusal::CapacityExceeded => Refusal::CapacityExceeded,
            Refusal::DomainRejected(never) => match never {},
        });
        let want = expected.clone().map_err(|e| m.capped(e).0);
        let restore_recorded = expected.clone().err().is_some_and(|e| m.capped(e).1);
        match (&want, &mapped) {
            (Ok(d), Ok(a)) if a.depth().as_u32() == *d && a.id() == id => {
                m.order.push(id);
                drop(m.events.insert(id, (ev.clone(), *d)));
                report.accepted += 1;
            }
            (Err(e), Err(g)) if e == g => {
                report.refused += 1;
                if restore_recorded {
                    let _new = m.rejected.insert(id);
                }
            }
            _ => return Err(fail("t0_evlog_restore")),
        }
    } else {
        let want_err = m.events.contains_key(&id);
        let full = !m.rejected.contains(&id) && m.rejected.len() >= m.max;
        match log.record_rejected(id) {
            Err(Refusal::RepeatedAcceptedId(i)) if want_err && i == id => {}
            Err(Refusal::CapacityExceeded) if !want_err && full => {}
            Ok(()) if !want_err && !full => {
                let _new = m.rejected.insert(id);
            }
            _ => return Err(fail("t0_evlog_record_rejected")),
        }
    }
    compare_state(log, m)
}

#[allow(clippy::too_many_lines, reason = "linear event-log model stream driver")]
fn run_stream(rng: &mut SimRng, report: &mut EventLogModelReport) -> Result<(), SimError> {
    let producers = 1 + u16::try_from(rng.next_usize_below(4)).unwrap_or(0);
    let max =
        if rng.chance_percent(15) { DEFAULT_MAX_EVENTS } else { 1 + rng.next_usize_below(30) };
    let mut log: EventLog<Ev> = if max == DEFAULT_MAX_EVENTS && rng.chance_percent(50) {
        EventLog::new()
    } else {
        EventLog::with_max_events(EventCapacity::try_from_usize(max).unwrap_or(EventCapacity::MAX))
    };
    if log.max_rejected().as_usize() != max
        || log.max_events().as_usize() != max
        || !log.is_empty()
        || EventLog::<Ev>::default() != EventLog::new()
    {
        return Err(fail("t0_evlog_ctor"));
    }
    let mut m = Model { max, ..Model::default() };
    let mut next_seq: BTreeMap<u16, u64> = BTreeMap::new();
    let steps = 20 + rng.next_usize_below(60);
    for _ in 0..steps {
        report.proposals += 1;
        let p = 1 + u16::try_from(rng.next_usize_below(usize::from(producers))).unwrap_or(0);
        let id = match rng.next_usize_below(10) {
            0 if !m.order.is_empty() => m.order[rng.next_usize_below(m.order.len())],
            1 if !m.rejected.is_empty() => {
                *m.rejected.iter().next().ok_or(fail("t0_evlog_rejected"))?
            }
            2 => eid(p, 1 + rng.next_u64() % 8)?,
            _ => {
                let s = next_seq.entry(p).or_insert(0);
                *s += 1 + u64::try_from(rng.next_usize_below(2)).unwrap_or(0);
                eid(p, *s)?
            }
        };
        let ev = random_ev(rng, &m, producers)?;
        let expected = m.check(id, &ev);
        let mode = rng.next_usize_below(4);
        if mode >= 2 {
            step_restore_or_reject(mode, &mut log, &mut m, id, &ev, &expected, report)?;
            continue;
        }
        let domain_reject = rng.chance_percent(8);
        let (admit_expected, admit_recorded) = match (&expected, domain_reject) {
            (Ok(_), true) => {
                let (e, rec) = m.capped(Refusal::DomainRejected(7u8));
                (Err(e), rec)
            }
            (Ok(d), false) => (Ok(*d), false),
            (Err(e), _) => {
                let (e, rec) = m.capped(e.clone());
                (Err(e), rec)
            }
        };
        let persist_fail = rng.chance_percent(6);
        let before = log.clone();
        let got: Result<Accepted<Ev>, Refusal<u8>> =
            if mode == 0 {
                log.admit(Proposal::new(id, ev.clone()), |_, _| {
                    if domain_reject { Err(7u8) } else { Ok(()) }
                })
            } else {
                let mut persisted = false;
                let out = log.admit_with_persist(
                    Proposal::with_diagnostic(id, ev.clone(), 42u64),
                    |l, e| {
                        if l.len() != before.len() || e != &ev {
                            Err(9u8)
                        } else if domain_reject {
                            Err(7u8)
                        } else {
                            Ok(())
                        }
                    },
                    |_| {
                        persisted = true;
                        if persist_fail { Err("io") } else { Ok(()) }
                    },
                );
                match out {
                    Err(_) => {
                        if log != before || !persisted {
                            return Err(fail("t0_evlog_persist_fail_mutated"));
                        }
                        continue;
                    }
                    Ok(r) => {
                        if (admit_expected.is_ok() || admit_recorded) != persisted {
                            return Err(fail("t0_evlog_persist_called"));
                        }
                        r
                    }
                }
            };
        match (&admit_expected, &got) {
            (Ok(d), Ok(a)) if a.depth().as_u32() == *d && a.id() == id && a.payload() == &ev => {
                m.order.push(id);
                drop(m.events.insert(id, (ev.clone(), *d)));
                report.accepted += 1;
                if a.clone().into_payload() != ev {
                    return Err(fail("t0_evlog_into_payload"));
                }
            }
            (Err(e), Err(g)) if e == g => {
                report.refused += 1;
                if g.to_string().is_empty() {
                    return Err(fail("t0_evlog_refusal_display"));
                }
                let rt = serde_json::to_string(g).unwrap_or_default();
                if serde_json::from_str::<Refusal<u8>>(&rt).ok().as_ref() != Some(g) {
                    return Err(fail("t0_evlog_refusal_serde"));
                }
                if admit_recorded {
                    let _new = m.rejected.insert(id);
                }
            }
            _ => return Err(fail("t0_evlog_admit")),
        }
        compare_state(&log, &m)?;
        if rng.chance_percent(15) {
            check_causal_order(rng, &log, &m)?;
        }
    }
    check_causal_order(rng, &log, &m)?;
    check_serde(rng, &log)
}

fn depth_overflow_probe() -> Result<(), SimError> {
    let mut log: EventLog<Ev> = EventLog::with_max_events(EventCapacity::MAX);
    let mut prev: Option<EventId> = None;
    for s in 1..=65_536u64 {
        let causes = prev.into_iter().collect();
        match log.admit(Proposal::new(eid(1, s)?, Ev { causes, tag: 0 }), |_, _| Ok::<(), u8>(())) {
            Ok(a) => prev = Some(a.id()),
            Err(_) => return Err(fail("t0_evlog_chain")),
        }
    }
    if log.causal_depth(eid(1, 65_536)?) != Some(CausalDepth::MAX) {
        return Err(fail("t0_evlog_chain_depth"));
    }
    let overflow_id = eid(2, 1)?;
    let r = log
        .admit(Proposal::new(overflow_id, Ev { causes: vec![eid(1, 65_536)?], tag: 0 }), |_, _| {
            Ok::<(), u8>(())
        });
    if r != Err(Refusal::CapacityExceeded) || !log.contains_rejected(overflow_id) {
        return Err(fail("t0_evlog_depth_overflow"));
    }
    Ok(())
}

pub(super) fn run_tier0_event_log_model(seed: u64) -> Result<EventLogModelReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x7e7a_0b1d_5eed_0002);
    let mut report = EventLogModelReport::default();
    for _ in 0..6 {
        run_stream(&mut rng, &mut report)?;
    }
    if seed == 7 {
        depth_overflow_probe()?;
    }
    Ok(report)
}
