use proptest::prelude::*;

#[cfg(feature = "adapters")]
use super::run_provider_json_edge_track;
use super::{
    run_coordinator_misuse_and_runtime_faults_track, run_ordered_reports_and_cancel_token_track,
};

mod run_ordered_reports_and_cancel_token_track {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            use symbiote_kernel::{JobId, SessionId};
            use symbiote_runtime::{SessionBinding, WorkerPort as _};

            let a = run_ordered_reports_and_cancel_token_track(seed);
            let b = run_ordered_reports_and_cancel_token_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());

            // Verify CancelTokenInnerWorker's direct WorkerPort forwarding and no-op hooks.
            let mut spy = super::super::CancelTokenInnerWorker::new();
            prop_assert_eq!(spy.poll_report(), None);
            prop_assert_eq!(spy.poll_durable_report(), None);
            prop_assert_eq!(spy.unacknowledged_report(), None);
            prop_assert_eq!(spy.unacknowledged_report_seq(), None);
            spy.acknowledge_report(JobId::const_new::<1>());
            spy.deliver_steering_guidance(JobId::const_new::<1>(), &[]);
            let binding = SessionBinding::new(
                SessionId::const_new::<1>(),
                symbiote_runtime::SessionOriginDigest::from_u128(1),
            );
            prop_assert!(spy.bind_session(binding).is_ok());
            prop_assert!(spy.verify_session_binding(binding).is_ok());
        }
    }
}

mod run_coordinator_misuse_and_runtime_faults_track {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_coordinator_misuse_and_runtime_faults_track(seed);
            let b = run_coordinator_misuse_and_runtime_faults_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}

#[cfg(feature = "adapters")]
mod run_provider_json_edge_track {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn deterministic_and_valid_for_any_seed(seed in any::<u64>()) {
            let a = run_provider_json_edge_track(seed);
            let b = run_provider_json_edge_track(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());
        }
    }
}
