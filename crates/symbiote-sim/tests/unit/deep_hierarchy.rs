use symbiote_kernel::{ROOT_SCOPE_ID, RevisionId};
use symbiote_scheduler::Capacity;

use super::{DeepHierarchyScenario, EXPECTED_DEEP_HIERARCHY_CONTEXT, run_deep_hierarchy_scenario};
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

fn expected_context() -> Vec<String> {
    EXPECTED_DEEP_HIERARCHY_CONTEXT.iter().map(|s| (*s).to_owned()).collect()
}

mod deep_hierarchy_scenario {
    use super::*;

    #[test]
    fn clean_run_executes_five_scopes_and_two_child_splices() {
        let scenario = DeepHierarchyScenario::default()
            .with_capacity(Capacity::const_new::<6>())
            .with_confluence_trials(8)
            .with_max_ticks(2048);
        let report = scenario.run(SimSeed(1), FaultProfile::clean());
        assert_eq!(
            report.map(|rep| {
                assert_eq!(rep.splices_admitted, 2);
                assert_eq!(rep.crashes_recovered, 0);
                assert_eq!(rep.rejected_events, 0);
                assert_eq!(rep.confluence_trials_passed, 8);
                assert_eq!(rep.final_context_items, expected_context());
                assert_eq!(rep.scope_rollup.len(), 5);
                assert_eq!(rep.scope_rollup[0].scope_id, ROOT_SCOPE_ID);
                assert_eq!(rep.scope_rollup[0].revision, RevisionId::const_new::<1>());
                assert!(rep.scope_rollup.iter().all(|s| {
                    s.output_state.is_returned() && s.drain_state.is_drained() && s.open_jobs == 0
                }));
                let spliced_children = rep
                    .scope_rollup
                    .iter()
                    .filter(|s| s.revision > RevisionId::const_new::<1>())
                    .count();
                assert_eq!(spliced_children, 2);
            }),
            Ok(())
        );
    }

    #[test]
    fn chaos_sweep_isolates_concurrent_composite_scopes_across_seeds() {
        let mut total_crashes = 0usize;
        let mut total_retries = 0usize;
        for seed in 1u64..=24 {
            let report = run_deep_hierarchy_scenario(seed, FaultProfile::chaos());
            assert_eq!(
                report.map(|rep| {
                    assert_eq!(rep.splices_admitted, 2);
                    assert_eq!(rep.scope_rollup.len(), 5);
                    assert!(rep.scope_rollup.iter().all(|s| {
                        s.output_state.is_returned()
                            && s.drain_state.is_drained()
                            && s.open_jobs == 0
                    }));
                    assert_eq!(rep.final_context_items, expected_context());
                    total_crashes += rep.crashes_recovered;
                    total_retries += rep.retries_executed;
                }),
                Ok(())
            );
        }
        assert!(total_crashes > 0);
        assert!(total_retries > 0);
    }
}
