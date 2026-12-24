//! Reference-model conformance track for `symbiote-context`.

use symbiote_context::{
    Context, ContextError, ContextId, ContextStore, ContextStoreError, EffectiveInput,
    MAX_CONTEXT_ITEMS, common_prefix_len,
};
use symbiote_sim::{OracleError, SimError, SimRng};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ContextModelReport {
    pub(super) joins: usize,
    pub(super) store_ops: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

const ID_MAX: u64 = 9_223_372_036_854_775_807;

fn cid(raw: u64) -> ContextId {
    ContextId::try_from_u64(raw.clamp(1, ID_MAX)).unwrap_or(ContextId::const_new::<1>())
}

fn naive_lcp(inputs: &[Vec<u16>]) -> usize {
    let Some(first) = inputs.first() else {
        return 0;
    };
    let mut n = 0;
    'outer: loop {
        for other in inputs {
            if n >= other.len() || n >= first.len() || other[n] != first[n] {
                break 'outer;
            }
        }
        n += 1;
    }
    n
}

fn random_len(rng: &mut SimRng) -> usize {
    match rng.next_usize_below(4) {
        0 => rng.next_usize_below(4),
        1 => MAX_CONTEXT_ITEMS - rng.next_usize_below(4),
        2 => MAX_CONTEXT_ITEMS / 2 + rng.next_usize_below(8) - 4,
        _ => rng.next_usize_below(MAX_CONTEXT_ITEMS + 2),
    }
}

fn random_items(rng: &mut SimRng, base: &[u16]) -> Vec<u16> {
    let keep = rng.next_usize_below(base.len() + 1);
    let mut v = base[..keep].to_vec();
    let extra = if rng.chance_percent(50) {
        rng.next_usize_below(6)
    } else {
        random_len(rng).saturating_sub(keep)
    };
    for _ in 0..extra {
        v.push(u16::try_from(rng.next_usize_below(3)).unwrap_or(0));
    }
    v
}

fn check_single_context_serde(rng: &mut SimRng, c: &Context<u16>) -> Result<(), SimError> {
    if Context::join(&[c]).as_ref() != Ok(c) || Context::join(&[c, c]).as_ref() != Ok(c) {
        return Err(fail("t0_ctx_join_identity"));
    }
    let suffix: Vec<u16> = (0..random_len(rng)).map(|_| 9).collect();
    let want_ext = if c.len() + suffix.len() > MAX_CONTEXT_ITEMS {
        Err(ContextError::LimitExceeded)
    } else {
        Ok([c.items(), suffix.as_slice()].concat())
    };
    if c.extend(&suffix).map(|x| x.items().to_vec()) != want_ext {
        return Err(fail("t0_ctx_extend"));
    }
    let text = serde_json::to_string(c).unwrap_or_default();
    if serde_json::from_str::<Context<u16>>(&text).ok().as_ref() != Some(c) {
        return Err(fail("t0_ctx_serde"));
    }
    let over: Vec<u16> = vec![1; MAX_CONTEXT_ITEMS + 1 + rng.next_usize_below(3)];
    if serde_json::from_str::<Context<u16>>(&serde_json::to_string(&over).unwrap_or_default())
        .is_ok()
        || serde_json::from_str::<Context<u16>>("{}").is_ok()
    {
        return Err(fail("t0_ctx_serde_bound"));
    }
    let ei = EffectiveInput::new(7u32, c.clone());
    let et = serde_json::to_string(&ei).unwrap_or_default();
    if serde_json::from_str::<EffectiveInput<u32, u16>>(&et).ok().as_ref() != Some(&ei)
        || *ei.capability() != 7
        || ei.context() != c
        || ei.clone().into_parts() != (7, c.clone())
    {
        return Err(fail("t0_ctx_effective_input"));
    }
    let unk = et.replacen('{', "{\"zz\":1,", 1);
    if serde_json::from_str::<EffectiveInput<u32, u16>>(&unk).is_ok() {
        return Err(fail("t0_ctx_effective_input_unknown"));
    }
    Ok(())
}

fn check_join(rng: &mut SimRng, report: &mut ContextModelReport) -> Result<(), SimError> {
    report.joins += 1;
    let base: Vec<u16> = (0..random_len(rng)).map(|i| u16::try_from(i % 7).unwrap_or(0)).collect();
    let n = rng.next_usize_below(5);
    let raws: Vec<Vec<u16>> = (0..n).map(|_| random_items(rng, &base)).collect();
    let mut ctxs = Vec::new();
    for r in &raws {
        match Context::try_new(r.clone()) {
            Ok(c) if r.len() <= MAX_CONTEXT_ITEMS => {
                if c.items() != r.as_slice() || c.len() != r.len() || c.is_empty() != r.is_empty() {
                    return Err(fail("t0_ctx_try_new_fields"));
                }
                ctxs.push(c);
            }
            Err(ContextError::LimitExceeded) if r.len() > MAX_CONTEXT_ITEMS => {}
            _ => return Err(fail("t0_ctx_try_new")),
        }
    }
    let used: Vec<Vec<u16>> = ctxs.iter().map(|c| c.items().to_vec()).collect();
    let slices: Vec<&[u16]> = used.iter().map(Vec::as_slice).collect();
    let lcp = naive_lcp(&used);
    if common_prefix_len(&slices) != lcp {
        return Err(fail("t0_ctx_lcp"));
    }
    let refs: Vec<&Context<u16>> = ctxs.iter().collect();
    let want: Result<Vec<u16>, ContextError> = if used.is_empty() {
        Err(ContextError::EmptyJoin)
    } else {
        let mut out = used[0][..lcp].to_vec();
        for u in &used {
            out.extend_from_slice(&u[lcp..]);
        }
        if out.len() > MAX_CONTEXT_ITEMS { Err(ContextError::LimitExceeded) } else { Ok(out) }
    };
    let got = Context::join(&refs).map(|c| c.items().to_vec());
    if got != want {
        return Err(fail("t0_ctx_join"));
    }
    if let Some(c) = ctxs.first() {
        check_single_context_serde(rng, c)?;
    }
    if let Err(e) = Context::<u16>::join(&[]) {
        let et = serde_json::to_string(&e).unwrap_or_default();
        if serde_json::from_str::<ContextError>(&et).ok() != Some(e) || e.to_string().is_empty() {
            return Err(fail("t0_ctx_error_serde"));
        }
    }
    if Context::<u16>::default() != Context::empty() {
        return Err(fail("t0_ctx_default"));
    }
    Ok(())
}

fn check_store_restore(store: &ContextStore<u16>, start: u64) -> Result<(), SimError> {
    let entries = store.entries();
    let restored = ContextStore::from_entries(entries.clone());
    let want_next = entries
        .last()
        .map_or(Some(cid(1)), |(id, _)| (id.as_u64() < ID_MAX).then(|| cid(id.as_u64() + 1)));
    match restored {
        Ok(r) if r.entries() == entries && r.next_id() == want_next => {}
        _ => return Err(fail("t0_ctx_from_entries")),
    }
    if let Some((id, c)) = entries.first().cloned() {
        let mut dup_id = entries.clone();
        dup_id.push((id, Context::try_new(vec![999]).unwrap_or_default()));
        let mut dup_ctx = entries.clone();
        let fresh =
            cid(entries.last().map_or(1, |(i, _)| i.as_u64()).saturating_add(1).min(ID_MAX));
        dup_ctx.push((fresh, c));
        let e1 = ContextStore::from_entries(dup_id);
        let e2 = ContextStore::from_entries(dup_ctx);
        if e1 != Err(ContextStoreError::DuplicateId(id)) {
            return Err(fail("t0_ctx_dup_id"));
        }
        let fresh_taken = entries.iter().any(|(i, _)| *i == fresh);
        match e2 {
            Err(ContextStoreError::DuplicateContext { existing, duplicate })
                if !fresh_taken && existing == id && duplicate == fresh => {}
            Err(ContextStoreError::DuplicateId(d)) if fresh_taken && d == fresh => {}
            _ => return Err(fail("t0_ctx_dup_ctx")),
        }
        let max_id = entries.last().map_or(id, |(i, _)| *i);
        let bad = ContextStore::from_entries_with_next_id(entries.clone(), Some(max_id));
        if bad != Err(ContextStoreError::NextIdNotPastMax { max_id, next_id: max_id }) {
            return Err(fail("t0_ctx_watermark"));
        }
        for e in [e1.err(), bad.err()].into_iter().flatten() {
            if e.to_string().is_empty() {
                return Err(fail("t0_ctx_store_err_display"));
            }
        }
        if let Err(e) = e2
            && e.to_string().is_empty()
        {
            return Err(fail("t0_ctx_store_err_display"));
        }
    }
    match ContextStore::from_entries_with_next_id(entries, store.next_id()) {
        Ok(r) if &r == store => {}
        _ => return Err(fail("t0_ctx_from_entries_next")),
    }
    let empty_custom = ContextStore::<u16>::from_entries_with_next_id(Vec::new(), Some(cid(start)));
    if empty_custom.map(|s| s.next_id()) != Ok(Some(cid(start)))
        || ContextStore::<u16>::default() != ContextStore::new()
    {
        return Err(fail("t0_ctx_empty_custom"));
    }
    Ok(())
}

fn check_store(rng: &mut SimRng, report: &mut ContextModelReport) -> Result<(), SimError> {
    let start = match rng.next_usize_below(3) {
        0 => 1,
        1 => ID_MAX - u64::try_from(rng.next_usize_below(4)).unwrap_or(0),
        _ => 1 + rng.next_u64() % 1000,
    };
    let mut store: ContextStore<u16> = if start == 1 && rng.chance_percent(50) {
        ContextStore::new()
    } else {
        ContextStore::with_start_id(cid(start))
    };
    let mut model: Vec<(ContextId, Vec<u16>)> = Vec::new();
    let mut next: Option<u64> = Some(start);
    for _ in 0..12 {
        report.store_ops += 1;
        let items: Vec<u16> = (0..rng.next_usize_below(3))
            .map(|_| u16::try_from(rng.next_usize_below(3)).unwrap_or(0))
            .collect();
        let ctx = Context::try_new(items.clone()).unwrap_or_default();
        let existing = model.iter().find(|(_, v)| *v == items).map(|(i, _)| *i);
        let persist_fail = rng.chance_percent(15);
        let mut called = None;
        let got = store.intern_with_persist(ctx, |id, c| {
            called = Some((id, c.clone()));
            if persist_fail { Err(()) } else { Ok(()) }
        });
        match (existing, next, got) {
            (Some(e), _, Ok(Ok(id))) if id == e && called.is_none() => {}
            (None, None, Ok(Err(ContextError::LimitExceeded))) if called.is_none() => {}
            (None, Some(n), Err(()))
                if persist_fail && called.as_ref().map(|c| c.0) == Some(cid(n)) => {}
            (None, Some(n), Ok(Ok(id))) if !persist_fail && id == cid(n) => {
                model.push((id, items));
                next = (n < ID_MAX).then_some(n + 1);
            }
            _ => return Err(fail("t0_ctx_intern")),
        }
        if store.next_id() != next.map(cid)
            || store.len() != model.len()
            || store.is_empty() != model.is_empty()
        {
            return Err(fail("t0_ctx_store_state"));
        }
        for (id, v) in &model {
            if store.get(*id).map(Context::items) != Some(v.as_slice())
                || store.find_id(&Context::try_new(v.clone()).unwrap_or_default()) != Some(*id)
            {
                return Err(fail("t0_ctx_store_lookup"));
            }
        }
    }
    if rng.chance_percent(50) {
        let _r = store.intern(Context::empty());
    }
    check_store_restore(&store, start)
}

pub(super) fn run_tier0_context_model(seed: u64) -> Result<ContextModelReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x7e7a_0b1d_5eed_0003);
    let mut report = ContextModelReport::default();
    for _ in 0..16 {
        check_join(&mut rng, &mut report)?;
    }
    for _ in 0..4 {
        check_store(&mut rng, &mut report)?;
    }
    Ok(report)
}
