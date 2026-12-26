//! Tier 0 direct reference-model conformance DST tracks covering `symbiote-petri`,
//! `symbiote-event-log`, `symbiote-context`, and `symbiote-scheduler`.

#[path = "tier0_reference_models/context.rs"]
mod context;
#[path = "tier0_reference_models/eventlog.rs"]
mod eventlog;
#[path = "tier0_reference_models/petri.rs"]
mod petri;
#[path = "tier0_reference_models/sched.rs"]
mod sched;

#[test]
fn tier0_petri_constructive_validator_firing_splice_and_hostile_json_model() {
    let mut constructors = 0usize;
    let mut fire_steps = 0usize;
    let mut splices = 0usize;
    let mut serde_cases = 0usize;
    for seed in 1u64..=12 {
        let rep = petri::run_tier0_petri_model(seed);
        assert!(rep.is_ok(), "tier0 petri seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            constructors += r.constructor_cases;
            fire_steps += r.fire_steps;
            splices += r.splices;
            serde_cases += r.serde_cases;
        }
    }
    assert!(constructors > 200);
    assert!(fire_steps > 500);
    assert!(splices > 80);
    assert!(serde_cases > 100);
}

#[test]
fn tier0_event_log_causal_reference_model_and_depth_ceiling() {
    let mut proposals = 0usize;
    let mut accepted = 0usize;
    let mut refused = 0usize;
    for seed in 1u64..=16 {
        let rep = eventlog::run_tier0_event_log_model(seed);
        assert!(rep.is_ok(), "tier0 event_log seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            proposals += r.proposals;
            accepted += r.accepted;
            refused += r.refused;
        }
    }
    assert!(proposals > 1000);
    assert!(accepted > 100);
    assert!(refused > 100);
}

#[test]
fn tier0_context_join_lcp_and_watermark_store_reference_model() {
    let mut joins = 0usize;
    let mut store_ops = 0usize;
    for seed in 1u64..=16 {
        let rep = context::run_tier0_context_model(seed);
        assert!(rep.is_ok(), "tier0 context seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            joins += r.joins;
            store_ops += r.store_ops;
        }
    }
    assert_eq!(joins, 16 * 16);
    assert_eq!(store_ops, 16 * 4 * 12);
}

#[test]
fn tier0_scheduler_disposition_ranker_and_batch_reference_model() {
    let mut cases = 0usize;
    for seed in 1u64..=12 {
        let rep = sched::run_tier0_sched_model(seed);
        assert!(rep.is_ok(), "tier0 sched seed {seed} failed: {rep:?}");
        if let Ok(n) = rep {
            cases += n;
        }
    }
    assert!(cases > 200);
}

/// Check one `PetriNet` model seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_petri_seed(seed: u64) -> Result<(), symbiote_sim::SimError> {
    petri::run_tier0_petri_model(seed).map(drop)
}

/// Check one `EventLog` model seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_event_log_seed(seed: u64) -> Result<(), symbiote_sim::SimError> {
    eventlog::run_tier0_event_log_model(seed).map(drop)
}

/// Check one `Context` model seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_context_seed(seed: u64) -> Result<(), symbiote_sim::SimError> {
    context::run_tier0_context_model(seed).map(drop)
}

/// Check one `Scheduler` model seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_scheduler_seed(seed: u64) -> Result<(), symbiote_sim::SimError> {
    sched::run_tier0_sched_model(seed).map(drop)
}
