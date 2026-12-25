use proptest::prelude::*;
use symbiote_adapter_cli::CliProviderKind;

use super::{
    EXPECTED_ADAPTER_CONTEXT, run_artifact_store_chaos, run_cli_adapter_chaos,
    run_llm_adapter_chaos,
};
use crate::fault::FaultProfile;

mod run_artifact_store_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn deterministic_across_identical_seeds(seed in any::<u64>()) {
            use symbiote_adapter_cli::{CliProviderConfig, CliWorkerPort, FakeProcessRunner};
            use symbiote_kernel::{JobId, SessionId};
            use symbiote_runtime::{
                ArtifactLookup, ArtifactStatus, ManualClock, SessionBinding, SessionOriginDigest,
                WorkerPort as _, WorkerReport,
            };

            let a = run_artifact_store_chaos(seed);
            let b = run_artifact_store_chaos(seed);
            prop_assert_eq!(&a, &b);
            prop_assert!(a.is_ok());

            // Mismatched artifact lookup fails closed.
            let mut art_rep = super::super::ArtifactChaosReport {
                seed: crate::rng::SimSeed(seed),
                stored_count: 0,
                oversized_rejections: 0,
                available_hits: 0,
                transient_faults: 0,
                missing_faults: 0,
                invalid_faults: 0,
                redacted_faults: 0,
            };
            prop_assert!(
                super::super::record_artifact_fault_lookup(
                    ArtifactStatus::Available,
                    ArtifactLookup::Unavailable(ArtifactStatus::Redacted),
                    b"x",
                    &mut art_rep,
                )
                .is_err()
            );

            // Exercise SharedWorker and DelayedSharedWorker forwarding + delay gate edges.
            let mut runner = FakeProcessRunner::new();
            runner.push_stdout("{\"type\":\"agent_message\",\"text\":\"{\\\"outcome\\\":1,\\\"context_delta\\\":[]}\"}");
            let inner = CliWorkerPort::with_clock(
                CliProviderConfig::codex(),
                runner,
                ManualClock::new(),
                Vec::new(),
            );
            let mut shared = super::super::SharedWorker::new(inner);
            let binding =
                SessionBinding::new(SessionId::const_new::<1>(), SessionOriginDigest::from_u128(1));
            prop_assert!(shared.bind_session(binding).is_ok());
            prop_assert!(shared.verify_session_binding(binding).is_ok());
            prop_assert_eq!(shared.session_initial_context(), None);
            prop_assert_eq!(shared.poll_report(), None);
            prop_assert_eq!(shared.poll_sequenced_report(), None);
            prop_assert_eq!(shared.unacknowledged_report(), None);
            prop_assert_eq!(shared.unacknowledged_report_seq(), None);
            let sample = crate::guidance::job();
            drop(shared.producer_provenance(&sample));
            shared.deliver_steering_guidance(sample.job_id, &[]);
            prop_assert!(shared.dispatch(sample.clone()).is_ok());

            let mut delayed = super::super::DelayedSharedWorker::new(shared, seed, false);
            prop_assert!(delayed.bind_session(binding).is_ok());
            prop_assert!(delayed.verify_session_binding(binding).is_ok());
            prop_assert_eq!(delayed.session_initial_context(), None);
            prop_assert_eq!(delayed.unacknowledged_report(), None);
            prop_assert_eq!(delayed.unacknowledged_report_seq(), None);
            prop_assert!(delayed.poll_sequenced_report().is_some());
            drop(delayed.producer_provenance(&sample));
            delayed.deliver_steering_guidance(sample.job_id, &[]);
            drop(delayed.poll_report());
            let sample2 = symbiote_runtime::DispatchedJob {
                job_id: JobId::const_new::<2>(),
                ..sample
            };
            drop(delayed.dispatch(sample2));
            // Exposed -> None transition & wrong-job acknowledge_delayed_report no-op.
            let delay_cell = core::cell::RefCell::new(super::super::DelayState {
                rng: crate::rng::SimRng::from_u64(seed),
                inject_delays: false,
                gate: super::super::DelayGate::Exposed(JobId::const_new::<1>()),
            });
            super::super::acknowledge_delayed_report(&delay_cell, JobId::const_new::<9>());
            prop_assert!(super::super::is_delay_exposed(&delay_cell));
            let polled_none = super::super::poll_delayed_durable_report(&delay_cell, &mut || None);
            prop_assert_eq!(polled_none, None);
            prop_assert!(!super::super::is_delay_exposed(&delay_cell));
            let mut one_rep = Some(WorkerReport::Started { job: JobId::const_new::<3>() });
            let polled_some =
                super::super::poll_delayed_durable_report(&delay_cell, &mut || one_rep.take());
            prop_assert!(polled_some.is_some());
            // Exposed re-poll returning Some keeps Exposed.
            let mut same_rep = Some(WorkerReport::Started { job: JobId::const_new::<3>() });
            prop_assert!(
                super::super::poll_delayed_durable_report(&delay_cell, &mut || same_rep.take())
                    .is_some()
            );

            // Exercise all validation-fault and provider-grammar-fault arms deterministically.
            let mut rng = crate::rng::SimRng::from_u64(seed);
            for _ in 0..64 {
                prop_assert!(!super::super::build_envelope_validation_fault_text(&mut rng).is_empty());
                prop_assert!(
                    !super::super::build_provider_grammar_fault_stdout(
                        CliProviderKind::Agy,
                        &mut rng,
                    )
                    .is_empty()
                );
                prop_assert!(
                    !super::super::build_provider_grammar_fault_stdout(
                        CliProviderKind::Codex,
                        &mut rng,
                    )
                    .is_empty()
                );
            }
        }
    }
}

mod run_cli_adapter_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn completes_canonically_for_any_seed_and_provider(
            seed in any::<u64>(),
            use_codex in any::<bool>(),
        ) {
            let provider = if use_codex {
                CliProviderKind::Codex
            } else {
                CliProviderKind::Agy
            };
            let first = run_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
            let second = run_cli_adapter_chaos(seed, provider, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
            if let Ok(rep) = first {
                let expected: Vec<String> =
                    EXPECTED_ADAPTER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert_eq!(rep.splices_admitted, 1);
            }
        }
    }
}

mod run_llm_adapter_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn completes_canonically_for_any_seed(seed in any::<u64>()) {
            let first = run_llm_adapter_chaos(seed, FaultProfile::chaos());
            let second = run_llm_adapter_chaos(seed, FaultProfile::chaos());
            prop_assert_eq!(&first, &second);
            prop_assert!(first.is_ok());
            if let Ok(rep) = first {
                let expected: Vec<String> =
                    EXPECTED_ADAPTER_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
                prop_assert_eq!(rep.final_context_items, expected);
                prop_assert_eq!(rep.splices_admitted, 1);
            }
        }
    }
}
