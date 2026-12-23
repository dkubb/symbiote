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
                assert!(r.orderers_replaced >= 1);
                assert!(r.resent_reports_verified >= 1);
                assert_eq!(r.confluence_trials_passed, 4);
            }
        }

        // Exercise fallback WorkerPort methods on CancelTokenInnerWorker for full coverage.
        let mut inner = CancelTokenInnerWorker::new();
        let j1 = JobId::const_new::<1>();
        let binding = symbiote_runtime::SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<1>(),
            symbiote_runtime::SessionOriginDigest::from_bytes(b"cancel-token-inner"),
        );
        let ctx = symbiote_context::Context::default();
        inner.send_cancel(j1, symbiote_runtime::CancelSignal::FenceRetired);
        assert_eq!(inner.poll_report(), None);
        assert_eq!(inner.poll_durable_report(), None);
        assert_eq!(inner.poll_sequenced_report(), None);
        inner.acknowledge_report(j1);
        assert_eq!(inner.unacknowledged_report(), None);
        assert_eq!(inner.unacknowledged_report_seq(), None);
        let target = symbiote_runtime::JobDeadlineTarget {
            scope: symbiote_kernel::ROOT_SCOPE_ID,
            transition: symbiote_petri::TransitionId::const_new::<1>(),
            capability: symbiote_kernel::CapabilityId::const_new::<1>(),
        };
        assert_eq!(inner.job_ownership(j1), symbiote_runtime::WorkerJobOwnership::Unknown);
        assert_eq!(inner.next_job_deadline(target), None);
        assert_eq!(inner.current_epoch_millis(), None);
        assert_eq!(inner.retention_state(), symbiote_runtime::WorkerRetentionState::Clean);
        assert_eq!(inner.session_binding(), None);
        assert_eq!(inner.verify_session_binding(binding), Ok(()));
        assert_eq!(inner.bind_session(binding), Ok(()));
        assert_eq!(inner.session_initial_context(), None);
        assert_eq!(inner.verify_session_binding_with_context(binding, &ctx), Ok(()));
        assert_eq!(inner.bind_session_with_context(binding, &ctx), Ok(()));
        inner.restore_job_report_cursor(
            j1,
            symbiote_runtime::JobReportCursor::Next(
                symbiote_runtime::JobReportSeq::const_new::<1>(),
            ),
        );
        inner.deliver_steering_guidance(j1, &[]);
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
