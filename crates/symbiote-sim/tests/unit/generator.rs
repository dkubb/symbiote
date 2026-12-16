use std::collections::BTreeSet;

use symbiote_petri::TransitionBody;

use super::{
    GEN_CAPACITIES, build_high_fanout_splice_child, generate_world, run_generated_workflow_chaos,
};
use crate::scheduler_stress::RankerKind;

mod generate_world {
    use super::*;

    #[test]
    fn spans_capacities_rankers_depths_and_all_structural_gadgets() {
        let mut capacities = BTreeSet::new();
        let mut saw_fifo = false;
        let mut saw_cap_prio = false;
        let mut saw_composite = false;
        let mut saw_terminal = false;
        let mut saw_multi_port_same_place = false;
        let mut saw_control_only = false;

        for seed in 1u64..=80 {
            let world = generate_world(seed);
            assert!(world.is_some(), "seed {seed} must generate a valid world");
            if let Some(w) = world {
                let _ = capacities.insert(w.capacity);
                match w.ranker {
                    RankerKind::CausalFifo => saw_fifo = true,
                    RankerKind::CapabilityPriority => saw_cap_prio = true,
                }
                if w.max_composite_depth > 0 {
                    saw_composite = true;
                }
                if !w.workflow.terminals().is_empty() {
                    saw_terminal = true;
                }
                for tr in w.workflow.net().transitions() {
                    if matches!(tr.body(), TransitionBody::Composite(_)) {
                        saw_composite = true;
                    }
                    if tr.inputs().iter().all(|p| !p.is_dependency()) {
                        saw_control_only = true;
                    }
                    if tr.inputs().len() == 2 && tr.inputs()[0].place() == tr.inputs()[1].place() {
                        saw_multi_port_same_place = true;
                    }
                }
            }
        }

        assert_eq!(capacities.len(), GEN_CAPACITIES.len());
        assert!(saw_fifo);
        assert!(saw_cap_prio);
        assert!(saw_composite);
        assert!(saw_terminal);
        assert!(saw_multi_port_same_place);
        assert!(saw_control_only);
    }

    #[test]
    fn high_fanout_splice_child_triggers_output_port_limit_exceeded_on_two_output_target() {
        let parent = super::super::build_two_terminal_side_branch(
            symbiote_kernel::CapabilityId::const_new::<1>(),
            symbiote_kernel::CapabilityId::const_new::<2>(),
        );
        let child = build_high_fanout_splice_child(symbiote_kernel::CapabilityId::const_new::<3>());
        assert!(parent.is_some());
        assert!(child.is_some());
        if let (Some(p), Some(c)) = (parent, child) {
            let res = p.splice(symbiote_petri::TransitionId::const_new::<2>(), &c);
            assert!(matches!(
                res,
                Err(symbiote_petri::SpliceError::OutputPortLimitExceeded {
                    count: 65,
                    max: 64,
                    ..
                })
            ));
        }
    }

    #[test]
    fn compose_serial_rejects_empty_and_budget_cap_falls_back_to_single_stage() {
        assert_eq!(super::super::compose_serial(&[]), None);

        let mut st = super::super::WorldGenState::new(crate::rng::SimSeed(1));
        st.place_budget_used = super::super::MAX_PLACE_BUDGET;
        let wf = st.gen_workflow(0, 1);
        assert!(wf.is_some());
        if let Some(world) = generate_world(1) {
            let res = super::super::execute_generated_with_ranker(
                &world,
                world.capacity,
                &symbiote_scheduler::CausalFifoRanker,
                true,
                0,
            );
            assert_eq!(res.err(), Some(crate::scenario::SimError::TickBudgetExceeded { limit: 0 }));
        }
    }
}

mod run_generated_workflow_chaos {
    use super::*;

    #[test]
    fn fifty_generated_worlds_converge_under_bimodal_chaos_and_differential_policies() {
        let mut total_admitted = 0usize;
        let mut total_rejected = 0usize;
        let mut total_comp_rejected = 0usize;
        let mut total_refused = 0usize;
        let mut total_crashes = 0usize;
        let mut total_store_faults = 0usize;

        for seed in 1u64..=50 {
            let report = run_generated_workflow_chaos(seed);
            assert!(report.is_ok(), "seed {seed} failed: {report:?}");
            if let Ok(rep) = report {
                assert!(rep.differential_policy_verified);
                assert!(rep.confluence_trials_passed >= 16);
                assert!(rep.ticks > 0);
                assert_ne!(rep.final_context_items, Vec::<String>::new());
                total_admitted += rep.splices_admitted;
                total_rejected += rep.splices_rejected;
                total_comp_rejected += rep.composite_entry_rejections;
                total_refused += rep.reports_refused;
                total_crashes += rep.crashes_recovered;
                total_store_faults += rep.store_faults_recovered;
            }
        }

        assert!(total_admitted > 0, "expected valid splices to be admitted");
        assert!(total_rejected > 0, "expected adversarial splices to be rejected");
        assert!(
            total_comp_rejected > 0,
            "expected divergent composite overflow rejections to be admitted"
        );
        assert!(total_refused > 0, "expected hostile/stale reports to be refused");
        assert!(total_crashes > 0, "expected mid-flight crashes to be recovered");
        assert!(total_store_faults > 0, "expected transient store faults to be recovered");
    }
}
