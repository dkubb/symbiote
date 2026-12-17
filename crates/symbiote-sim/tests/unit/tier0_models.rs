use super::{
    ModelEvent, RefEventLog, RefVerdict, run_kernel_targeted_fuzz, run_tier0_context_model,
    run_tier0_event_log_model, run_tier0_petri_model, run_tier0_scheduler_model, verdict_matches,
    verify_graduated_tier0_cap_parity_witnesses,
};
use crate::rng::SimSeed;

mod run_tier0_petri_model {
    use super::*;

    #[test]
    fn verifies_petri_boundaries_firing_and_splices_across_seeds() {
        for seed in 1u64..=8 {
            let res = run_tier0_petri_model(seed);
            assert!(res.is_ok(), "tier0 petri seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.seed, SimSeed(seed));
                assert_eq!(rep.boundary_rejections, 8);
                assert!(rep.fire_steps_verified >= 4);
                assert_eq!(rep.splices_verified, 1);
            }
        }
    }
}

mod run_tier0_event_log_model {
    use symbiote_event_log::{EventId, EventLog, Proposal, Refusal};

    use super::*;

    #[test]
    fn verifies_event_log_causal_model_and_refusal_matching() {
        for seed in 1u64..=12 {
            let res = run_tier0_event_log_model(seed);
            assert!(res.is_ok(), "tier0 event-log seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.seed, SimSeed(seed));
                assert_eq!(rep.proposals_checked, 28);
                assert!(rep.accepted_count > 0);
                assert!(rep.refused_count > 0);
            }
        }

        // Exercise same-producer violation and verdict_matches negative arm directly.
        if let (Ok(e1), Ok(e2)) = (EventId::try_new(1, 2), EventId::try_new(1, 1)) {
            let cap4 = symbiote_event_log::EventCapacity::const_new::<4>();
            let mut log: EventLog<ModelEvent> = EventLog::with_limits(cap4, cap4);
            let mut model = RefEventLog::new(4, 4);
            let ev1 = ModelEvent { causes: vec![], domain_ok: true };
            let r1 = log.admit(Proposal::new(e1, ev1.clone()), |_, _| Ok::<(), u8>(()));
            let m1 = model.admit(e1, ev1);
            assert!(verdict_matches(&r1, &m1));

            let ev2 = ModelEvent { causes: vec![e1], domain_ok: true };
            let r2 = log.admit(Proposal::new(e2, ev2.clone()), |_, _| Ok::<(), u8>(()));
            let m2 = model.admit(e2, ev2);
            assert!(verdict_matches(&r2, &m2));
            assert!(!verdict_matches(&r2, &RefVerdict::Accepted(0)));
            assert!(!verdict_matches(&Err(Refusal::CapacityExceeded), &RefVerdict::DomainRejected));
        }
    }
}

mod run_tier0_context_model {
    use super::*;

    #[test]
    fn verifies_context_joins_bounds_and_store_bijection() {
        for seed in 1u64..=8 {
            let res = run_tier0_context_model(seed);
            assert!(res.is_ok(), "tier0 context seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.seed, SimSeed(seed));
                assert_eq!(rep.joins_verified, 16);
                assert!(rep.store_ops_verified >= 18);
            }
        }
    }
}

mod run_tier0_scheduler_model {
    use super::*;

    #[test]
    fn verifies_all_four_dispositions_rankers_and_batch_bounds() {
        for seed in 1u64..=8 {
            let res = run_tier0_scheduler_model(seed);
            assert!(res.is_ok(), "tier0 scheduler seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.seed, SimSeed(seed));
                assert_eq!(rep.policy_checks_verified, 8);
                assert_eq!(rep.batch_checks_verified, 3);
            }
        }
    }
}

mod run_kernel_targeted_fuzz {
    use super::*;

    #[test]
    fn drives_valid_progress_and_precondition_refusals_with_confluence() {
        for seed in 1u64..=8 {
            let res = run_kernel_targeted_fuzz(seed);
            assert!(res.is_ok(), "kernel targeted seed {seed} failed: {res:?}");
            if let Ok(rep) = res {
                assert_eq!(rep.seed, SimSeed(seed));
                assert!(rep.commands_accepted >= 15);
                assert!(rep.commands_refused >= 12);
                assert_eq!(rep.repeated_rejections_verified, rep.commands_refused);
                assert_eq!(rep.confluence_trials_passed, 6);
            }
        }
    }
}

mod verify_graduated_tier0_cap_parity_witnesses {
    use super::*;

    #[test]
    fn confirms_all_graduated_tier0_cap_and_soft_limit_witnesses() {
        assert!(verify_graduated_tier0_cap_parity_witnesses());
    }
}
