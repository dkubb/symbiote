//! Atlas routing, cost-summary, SDLC pattern, combinator, catalog, and splice-chaos DST tracks.

#[path = "atlas_contracts/chaos.rs"]
mod chaos;
#[path = "atlas_contracts/routing.rs"]
mod routing;

#[test]
fn atlas_routing_cost_summary_hostile_json_and_sdlc_pattern_contracts() {
    let mut workflows = 0usize;
    let mut actions = 0usize;
    let mut summary_tuples = 0usize;
    let mut overflow_checks = 0usize;
    let mut sdlc_registrations = 0usize;
    let mut hostile_refused = 0usize;
    for seed in 1u64..=12 {
        let rep = routing::run_atlas_routing_chaos(seed);
        assert!(rep.is_ok(), "atlas routing seed {seed} failed: {rep:?}");
        if let Ok(r) = rep {
            workflows += r.workflows;
            actions += r.actions_resolved;
            summary_tuples += r.summary_tuples;
            overflow_checks += r.overflow_checks;
            sdlc_registrations += r.sdlc_registrations;
            hostile_refused += r.hostile_json_refused;
        }
    }
    assert_eq!(workflows, 12 * 6);
    assert!(actions > 200);
    assert_eq!(summary_tuples, 12 * 16);
    assert!(overflow_checks >= 30);
    assert_eq!(sdlc_registrations, 12 * 6);
    assert!(hostile_refused > 1000);
}

#[test]
fn atlas_combinator_catalog_pattern_json_and_splice_world_chaos() {
    let mut proposed = 0usize;
    let mut admitted = 0usize;
    for seed in 1u64..=16 {
        let rep = chaos::run_atlas_chaos(seed);
        assert!(rep.is_ok(), "atlas chaos seed {seed} failed: {rep:?}");
        if let Ok((p, a)) = rep {
            proposed += p;
            admitted += a;
        }
    }
    assert!(proposed > 5, "expected >5 proposed atlas splices, got {proposed}");
    assert!(admitted > 5, "expected >5 admitted atlas splices, got {admitted}");
}

/// Check one Atlas routing contract seed for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_routing_seed(seed: u64) -> Result<(), symbiote_sim::SimError> {
    routing::run_atlas_routing_chaos(seed).map(drop)
}

/// Check one generated Atlas world for the seed-window sweep.
#[cfg(all(feature = "adapters", feature = "file-store", unix))]
pub(crate) fn check_world_seed(seed: u64) -> Result<(), symbiote_sim::SimError> {
    chaos::run_atlas_chaos(seed).map(drop)
}
