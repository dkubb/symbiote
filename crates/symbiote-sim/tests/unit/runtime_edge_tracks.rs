use symbiote_kernel::JobId;
use symbiote_runtime::WorkerPort as _;

#[cfg(feature = "adapters")]
use super::run_provider_json_edge_track;
use super::{
    CancelTokenInnerWorker, run_coordinator_misuse_and_runtime_faults_track,
    run_ordered_reports_and_cancel_token_track,
};

mod run_ordered_reports_and_cancel_token_track {
    use super::*;

    #[test]
    fn enforces_orderer_model_cancel_tokens_and_recovery_across_seeds() {
        for seed in 1u64..=8 {
            let rep = run_ordered_reports_and_cancel_token_track(seed);
            assert!(rep.is_ok(), "ordered seed {seed} failed: {rep:?}");
            if let Ok(r) = rep {
                assert_eq!(r.orderer_reports_delivered, 10);
                assert!(r.orderer_refusals_verified >= 4);
                assert!(r.session_ticks >= 4);
                assert_eq!(r.cancel_token_refusals, 1);
                assert_eq!(r.confluence_trials_passed, 4);
            }
        }

        // Exercise fallback WorkerPort methods on CancelTokenInnerWorker for full coverage.
        let mut inner = CancelTokenInnerWorker::new();
        inner.send_cancel(JobId::const_new::<1>(), symbiote_runtime::CancelSignal::FenceRetired);
        assert_eq!(inner.poll_report(), None);
        assert_eq!(inner.session_binding(), None);
        assert_eq!(inner.session_initial_context(), None);
    }
}

mod run_coordinator_misuse_and_runtime_faults_track {
    use super::*;

    #[test]
    fn refuses_misuse_without_log_mutation_and_returns_worker_intact() {
        for seed in 1u64..=8 {
            let rep = run_coordinator_misuse_and_runtime_faults_track(seed);
            assert!(rep.is_ok(), "misuse seed {seed} failed: {rep:?}");
            if let Ok(r) = rep {
                assert_eq!(r.misuse_refusals_verified, 4);
                assert_eq!(r.intact_worker_returns_verified, 2);
            }
        }
    }
}

#[cfg(feature = "adapters")]
mod run_provider_json_edge_track {
    use super::*;

    #[test]
    fn parses_valid_envelopes_rejects_hostile_json_and_blocks_secret_echo() {
        for seed in 1u64..=8 {
            let rep = run_provider_json_edge_track(seed);
            assert!(rep.is_ok(), "provider json seed {seed} failed: {rep:?}");
            if let Ok(r) = rep {
                assert_eq!(r.valid_envelopes_verified, 6);
                assert_eq!(r.hostile_inputs_rejected, 18);
            }
        }
    }
}
