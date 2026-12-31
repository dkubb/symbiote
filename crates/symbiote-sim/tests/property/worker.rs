use proptest::prelude::*;
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::{
    CancelSignal, DispatchedJob, EventId, WorkerJobOwnership, WorkerPort, WorkerReport,
};

use super::{CancelRaceMode, CapabilityBehavior, SimWorker};
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

mod sim_worker {
    use super::*;

    mod register_context_outcome {
        use super::*;

        proptest! {
            #[test]
            fn selects_matching_marker_or_conflict_sentinel(
                has_alpha in any::<bool>(),
                has_beta in any::<bool>(),
                tag_a_raw in 2u16..=500,
                tag_b_raw in 501u16..=1000,
            ) {
                if let (Some(tag_a), Some(tag_b)) = (
                    GuardTag::try_from_u16(tag_a_raw),
                    GuardTag::try_from_u16(tag_b_raw),
                ) {
                    let cap = CapabilityId::const_new::<7>();
                    let mut worker = SimWorker::new(SimSeed(9), FaultProfile::clean());
                    let _ = worker
                        .register_capability(cap, CapabilityBehavior::ok("step"))
                        .register_context_outcome(cap, "alpha", tag_a)
                        .register_context_outcome(cap, "beta", tag_b);

                    let mut items = Vec::new();
                    if has_alpha {
                        items.push("alpha".to_owned());
                    }
                    if has_beta {
                        items.push("beta".to_owned());
                    }
                    let ctx = match Context::try_new(items) {
                        Ok(val) => val,
                        Err(err) => {
                            return Err(TestCaseError::fail(format!(
                                "unexpected Context::try_new error: {err}"
                            )));
                        }
                    };
                    let job = DispatchedJob {
                        job_id: JobId::const_new::<1>(),
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(cap, ctx),
                        deadline_epoch_ms: None,
                    };
                    prop_assert_eq!(worker.dispatch(job), Ok(()));
                    let _ = worker.step_delivery();
                    drop(worker.poll_report());
                    let _ = worker.step_delivery();
                    let expected = match (has_alpha, has_beta) {
                        (true, true) => GuardTag::const_new::<1024>(),
                        (true, false) => tag_a,
                        (false, true) => tag_b,
                        (false, false) => GuardTag::const_new::<1>(),
                    };
                    prop_assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::Succeeded {
                            job: JobId::const_new::<1>(),
                            outcome: expected,
                            context_delta: vec!["step".to_owned()],
                            expansion: None,
                        })
                    );
                }
            }
        }
    }

    mod register_scope_expansion {
        use symbiote_atlas::sequence;
        use symbiote_kernel::ScopeInstanceId;
        use symbiote_runtime::ExpansionProposal;

        use super::*;

        proptest! {
            #[test]
            fn emits_expansion_for_each_distinct_scope_exactly_once(
                scope_a_raw in 1u64..=100,
                scope_b_raw in 1u64..=100,
            ) {
                if let (Some(scope_a), Some(scope_b), Ok(wf)) = (
                    ScopeInstanceId::try_from_u64(scope_a_raw),
                    ScopeInstanceId::try_from_u64(scope_b_raw),
                    sequence(vec![CapabilityId::const_new::<9>()]),
                ) {
                    let cap = CapabilityId::const_new::<6>();
                    let mut worker = SimWorker::new(SimSeed(5), FaultProfile::clean());
                    let _ = worker
                        .register_capability(cap, CapabilityBehavior::ok("inner"))
                        .register_scope_expansion(cap, ExpansionProposal::Inline(wf.clone()));

                    let first = DispatchedJob {
                        job_id: JobId::const_new::<1>(),
                        scope: scope_a,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(cap, Context::empty()),
                        deadline_epoch_ms: None,
                    };
                    let second = DispatchedJob {
                        job_id: JobId::const_new::<2>(),
                        scope: scope_b,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(cap, Context::empty()),
                        deadline_epoch_ms: None,
                    };
                    prop_assert_eq!(worker.dispatch(first), Ok(()));
                    prop_assert_eq!(worker.dispatch(second), Ok(()));
                    let _ = worker.step_delivery();
                    drop(worker.poll_report());
                    drop(worker.poll_report());
                    let _ = worker.step_delivery();

                    let first_rep = worker.poll_report();
                    let second_rep = worker.poll_report();
                    let first_expanded = matches!(
                        first_rep,
                        Some(WorkerReport::Succeeded { expansion: Some(_), .. })
                    );
                    let second_expanded = matches!(
                        second_rep,
                        Some(WorkerReport::Succeeded { expansion: Some(_), .. })
                    );
                    prop_assert!(first_expanded);
                    prop_assert_eq!(second_expanded, scope_a != scope_b);
                }
            }
        }
    }

    proptest! {
        #[test]
        fn produces_identical_report_stream_for_identical_seed(
            seed in any::<u64>(),
            job_count in 1usize..=6,
            variable_latency in any::<bool>(),
            hostile_pct in crate::fault::arb_percent_bimodal(),
        ) {
            const JOB_IDS: [JobId; 6] = [
                JobId::const_new::<1>(),
                JobId::const_new::<2>(),
                JobId::const_new::<3>(),
                JobId::const_new::<4>(),
                JobId::const_new::<5>(),
                JobId::const_new::<6>(),
            ];
            let run_once = |s: u64| {
                let mut worker = SimWorker::new(SimSeed(s), FaultProfile::chaos())
                    .with_variable_latency(variable_latency)
                    .with_hostile_report_pct(hostile_pct);
                for job_id in JOB_IDS.into_iter().take(job_count) {
                    let job = DispatchedJob {
                        job_id,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    drop(worker.dispatch(job));
                }
                let mut reports = Vec::new();
                for _ in 0..8 {
                    let _ = worker.step_delivery();
                    while let Some(rep) = worker.poll_report() {
                        reports.push(rep);
                    }
                }
                reports
            };
            prop_assert_eq!(run_once(seed), run_once(seed));
        }

        #[test]
        fn durable_poll_redelivers_until_acknowledged_for_any_job_id(raw_job in 1u64..=10_000) {
            if let Some(job_id) = JobId::try_from_u64(raw_job) {
                let mut worker = SimWorker::new(SimSeed(raw_job), FaultProfile::clean());
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(
                        CapabilityId::const_new::<1>(),
                        Context::empty(),
                    ),
                    deadline_epoch_ms: None,
                };
                prop_assert_eq!(worker.job_ownership(job_id), WorkerJobOwnership::Unknown);
                prop_assert_eq!(worker.dispatch(job), Ok(()));
                prop_assert_eq!(worker.job_ownership(job_id), WorkerJobOwnership::Owned);
                let _ = worker.step_delivery();
                let started = worker.poll_durable_report();
                prop_assert_eq!(started.clone(), Some(WorkerReport::Started { job: job_id }));
                prop_assert_eq!(worker.poll_durable_report(), started);
                worker.acknowledge_report(job_id);
                let _ = worker.step_delivery();
                let terminal = worker.poll_durable_report();
                prop_assert!(terminal.is_some());
                prop_assert_eq!(worker.poll_durable_report(), terminal);
                prop_assert!(worker.has_pending_work());
                prop_assert_eq!(worker.job_ownership(job_id), WorkerJobOwnership::Owned);
                worker.acknowledge_report(job_id);
                prop_assert!(!worker.has_pending_work());
                prop_assert_eq!(worker.job_ownership(job_id), WorkerJobOwnership::Unknown);
            }
        }

        #[test]
        fn interruption_leaves_the_job_in_doubt(seed in any::<u64>(), job in 1u64..=10000) {
            super::super::tests::check_interruption(seed, job);
        }

        #[test]
        fn dispatched_send_cancel_always_honors_ack_first_after_started(
            seed in any::<u64>(),
            raw_job in 1u64..=10_000,
        ) {
            if let Some(job_id) = JobId::try_from_u64(raw_job) {
                let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean())
                    .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(
                        CapabilityId::const_new::<1>(),
                        Context::empty(),
                    ),
                    deadline_epoch_ms: None,
                };
                prop_assert_eq!(worker.dispatch(job), Ok(()));
                if let Ok(cancel_event) = EventId::try_new(1, 1) {
                    worker.send_cancel(job_id, CancelSignal::Requested(cancel_event));
                    prop_assert_eq!(worker.step_delivery(), 1);
                    prop_assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: job_id }));
                    prop_assert_eq!(worker.step_delivery(), 3);
                    prop_assert_eq!(worker.observed_cancel_races(), 1);
                    prop_assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::CancelAcknowledged { job: job_id, cancel_event })
                    );
                    let saw_stale_success = matches!(
                        worker.poll_report(),
                        Some(WorkerReport::Succeeded { job, .. }) if job == job_id
                    );
                    prop_assert!(saw_stale_success);
                    prop_assert_eq!(
                        worker.poll_report(),
                        Some(WorkerReport::Failed {
                            job: job_id,
                            reason: symbiote_kernel::FailureKind::Cancelled,
                        })
                    );
                }
            }
        }

        #[test]
        fn enforces_write_once_session_binding(
            seed in any::<u64>(),
            sid_a_raw in 1u64..=10_000,
            sid_b_raw in 1u64..=10_000,
            digest_a in any::<u128>(),
            digest_b in any::<u128>(),
        ) {
            if let (Some(sid_a), Some(sid_b)) = (
                symbiote_kernel::SessionId::try_from_u64(sid_a_raw),
                symbiote_kernel::SessionId::try_from_u64(sid_b_raw),
            ) {
                let b_a = symbiote_runtime::SessionBinding::new(
                    sid_a,
                    symbiote_runtime::SessionOriginDigest::from_u128(digest_a),
                );
                let b_b = symbiote_runtime::SessionBinding::new(
                    sid_b,
                    symbiote_runtime::SessionOriginDigest::from_u128(digest_b),
                );
                let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
                prop_assert_eq!(worker.session_binding(), None);
                prop_assert_eq!(worker.bind_session(b_a), Ok(()));
                prop_assert_eq!(worker.session_binding(), Some(b_a));
                prop_assert_eq!(worker.bind_session(b_a), Ok(()));
                prop_assert_eq!(
                    worker.bind_session(b_b),
                    if b_a == b_b {
                        Ok(())
                    } else {
                        Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
                    }
                );
                prop_assert_eq!(worker.session_binding(), Some(b_a));
            }
        }
    }

    mod worker_port {
        use super::*;

        mod send_cancel {
            use super::*;

            proptest! {
                #[test]
                fn echoes_exact_cancel_event_token_for_any_job_and_race_mode(
                    seed in any::<u64>(),
                    raw_job in 1u64..=10_000,
                    producer in 1u16..=64,
                    seq in 1u64..=10_000,
                    ack_first in any::<bool>(),
                ) {
                    if let (Some(job_id), Ok(cancel_event)) =
                        (JobId::try_from_u64(raw_job), EventId::try_new(producer, seq))
                    {
                        let mode = if ack_first {
                            CancelRaceMode::AlwaysAckFirst
                        } else {
                            CancelRaceMode::AlwaysSuccessFirst
                        };
                        let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean())
                            .with_cancel_race_mode(mode);
                        let job = DispatchedJob {
                            job_id,
                            scope: ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<1>(),
                            input: EffectiveInput::new(
                                CapabilityId::const_new::<1>(),
                                Context::empty(),
                            ),
                            deadline_epoch_ms: None,
                        };
                        prop_assert_eq!(worker.dispatch(job), Ok(()));
                        worker.send_cancel(job_id, CancelSignal::Requested(cancel_event));
                        prop_assert_eq!(worker.step_delivery(), 1);
                        prop_assert_eq!(
                            worker.poll_report(),
                            Some(WorkerReport::Started { job: job_id })
                        );
                        let expected_ack = WorkerReport::CancelAcknowledged {
                            job: job_id,
                            cancel_event,
                        };
                        if ack_first {
                            prop_assert_eq!(worker.step_delivery(), 3);
                            prop_assert_eq!(worker.poll_report(), Some(expected_ack));
                            let saw_stale = matches!(
                                worker.poll_report(),
                                Some(WorkerReport::Succeeded { job, .. }) if job == job_id
                            );
                            prop_assert!(saw_stale);
                            prop_assert_eq!(
                                worker.poll_report(),
                                Some(WorkerReport::Failed {
                                    job: job_id,
                                    reason: symbiote_kernel::FailureKind::Cancelled,
                                })
                            );
                        } else {
                            prop_assert_eq!(worker.step_delivery(), 2);
                            let saw_succ = matches!(
                                worker.poll_report(),
                                Some(WorkerReport::Succeeded { job, .. }) if job == job_id
                            );
                            prop_assert!(saw_succ);
                            prop_assert_eq!(worker.poll_report(), Some(expected_ack));
                        }
                    }
                }
            }
        }
    }

    mod release_expansions_held_by {
        use symbiote_runtime::ExpansionProposal;

        use super::*;

        proptest! {
            #[test]
            fn releasing_holder_always_allows_replacement_to_propose_once_only_expansion(
                seed in any::<u64>(),
                raw_holder in 1u64..=100,
                raw_replacement in 101u64..=200,
            ) {
                let pat = symbiote_atlas::PatternId::try_new("prop/once".to_owned()).ok();
                if let (Some(pat), Some(holder), Some(replacement)) = (
                    pat,
                    JobId::try_from_u64(raw_holder),
                    JobId::try_from_u64(raw_replacement),
                ) {
                    let exp = ExpansionProposal::PatternRef { id: pat, version: None };
                    let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
                    worker.register_capability(
                        CapabilityId::const_new::<1>(),
                        CapabilityBehavior::ok("x").with_expansion(exp.clone(), true),
                    );
                    let mk = |job_id: JobId| DispatchedJob {
                        job_id,
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    prop_assert_eq!(worker.dispatch(mk(holder)), Ok(()));
                    let _ = worker.step_delivery();
                    drop(worker.poll_report());
                    let _ = worker.step_delivery();
                    let first = worker.poll_report();
                    let first_has_exp = matches!(
                        first,
                        Some(WorkerReport::Succeeded { expansion: Some(_), .. })
                    );
                    prop_assert!(first_has_exp);

                    worker.release_expansions_held_by(holder);
                    prop_assert_eq!(worker.dispatch(mk(replacement)), Ok(()));
                    let _ = worker.step_delivery();
                    drop(worker.poll_report());
                    let _ = worker.step_delivery();
                    let second = worker.poll_report();
                    let second_has_exp = matches!(
                        second,
                        Some(WorkerReport::Succeeded { expansion: Some(ref got), .. })
                            if *got == exp
                    );
                    prop_assert!(second_has_exp);
                }
            }
        }
    }

    mod is_superseded {
        use symbiote_kernel::SessionId;
        use symbiote_runtime::{
            ExpansionProposal, SessionBinding, SessionOriginDigest, WorkerRetentionState,
        };

        use super::*;

        proptest! {
            #[test]
            fn marks_exactly_notified_job_as_superseded(
                seed in any::<u64>(),
                raw_a in 1u64..=100,
                raw_b in 101u64..=200,
            ) {
                if let (Some(a), Some(b)) =
                    (JobId::try_from_u64(raw_a), JobId::try_from_u64(raw_b))
                {
                    let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
                    prop_assert_eq!(worker.profile(), FaultProfile::clean());
                    prop_assert_eq!(worker.dispatched_count(), 0);
                    prop_assert_eq!(worker.reorder_events(), 0);
                    prop_assert_eq!(worker.malformed_splices_injected(), 0);
                    prop_assert_eq!(worker.oversized_splices_injected(), 0);
                    prop_assert_eq!(worker.observed_cancel_races(), 0);
                    prop_assert_eq!(worker.success_won_cancel_races(), 0);
                    prop_assert_eq!(worker.hostile_reports_injected(), 0);
                    prop_assert_eq!(worker.explicit_policy_retries(), 0);
                    prop_assert_eq!(worker.poll_sequenced_report(), None);
                    prop_assert_eq!(worker.retention_state(), WorkerRetentionState::Clean);

                    // Binding and verification before any work is retained.
                    let binding = SessionBinding::new(
                        SessionId::const_new::<1>(),
                        SessionOriginDigest::from_u128(1),
                    );
                    prop_assert!(worker.bind_session(binding).is_ok());
                    prop_assert!(worker.verify_session_binding(binding).is_ok());

                    // Buffered pending work with dispatched_count == 0 still reports RetainingWork.
                    let mut pending_only = SimWorker::new(SimSeed(seed), FaultProfile::clean());
                    pending_only.ready_reports.push_back(WorkerReport::Started { job: a });
                    prop_assert_eq!(
                        pending_only.retention_state(),
                        WorkerRetentionState::RetainingWork
                    );

                    // Cancel request without prior dispatch marks retention_state as RetainingWork.
                    worker.send_cancel(a, CancelSignal::FenceRetired);
                    prop_assert_eq!(worker.retention_state(), WorkerRetentionState::RetainingWork);

                    prop_assert!(!worker.is_superseded(a));
                    prop_assert!(!worker.is_superseded(b));
                    worker.notify_job_retried(a);
                    prop_assert!(worker.is_superseded(a));
                    prop_assert!(!worker.is_superseded(b));

                    // Cancel request on an InDoubt { will_retry: true } job converts it to will_retry: false
                    // so reconciliation runs instead of retrying a cancelled job.
                    let in_doubt_profile = FaultProfile {
                        in_doubt_pct: crate::fault::Percent::HUNDRED,
                        ..FaultProfile::clean()
                    };
                    let mut w_doubt = SimWorker::new(SimSeed(seed), in_doubt_profile);
                    let doubt_job = DispatchedJob {
                        job_id: JobId::const_new::<401>(),
                        scope: ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::empty(),
                        ),
                        deadline_epoch_ms: None,
                    };
                    prop_assert_eq!(w_doubt.dispatch(doubt_job), Ok(()));
                    let _ = w_doubt.step_delivery();
                    drop(w_doubt.poll_report());
                    w_doubt.send_cancel(JobId::const_new::<401>(), CancelSignal::FenceRetired);
                    let _ = w_doubt.step_delivery();
                    prop_assert_eq!(
                        w_doubt.poll_report(),
                        Some(WorkerReport::Reconciled { job: JobId::const_new::<401>() })
                    );

                    // Durable report polling, mismatched acknowledge_report, and poll_report draining unacked_report;
                    // plus expand_once=false vs expand_once=true second-call skipping, and CancelSignal::Unconfirmed
                    // (no cancel_token) in both AlwaysAckFirst and AlwaysSuccessFirst modes.
                    let pat = symbiote_atlas::PatternId::try_new("prop/repeat".to_owned()).ok();
                    if let Some(pat) = pat {
                        let exp = ExpansionProposal::PatternRef { id: pat, version: None };
                        let cap_repeat = CapabilityId::const_new::<2>();
                        let cap_once = CapabilityId::const_new::<3>();
                        for mode in [CancelRaceMode::AlwaysAckFirst, CancelRaceMode::AlwaysSuccessFirst] {
                            let mut w = SimWorker::new(SimSeed(seed), FaultProfile::clean())
                                .with_cancel_race_mode(mode);
                            let _ = w
                                .register_capability(
                                    cap_repeat,
                                    CapabilityBehavior::ok("r").with_expansion(exp.clone(), false),
                                )
                                .register_capability(
                                    cap_once,
                                    CapabilityBehavior::ok("o").with_expansion(exp.clone(), true),
                                );
                            let mk = |job_id: JobId, cap: CapabilityId| DispatchedJob {
                                job_id,
                                scope: ROOT_SCOPE_ID,
                                transition: TransitionId::const_new::<1>(),
                                input: EffectiveInput::new(cap, Context::empty()),
                                deadline_epoch_ms: None,
                            };
                            prop_assert_eq!(w.dispatch(mk(a, cap_repeat)), Ok(()));
                            let _ = w.step_delivery();
                            // Poll durable report -> acknowledge wrong job leaves it unacked -> poll_report drains it.
                            let durable = w.poll_durable_report();
                            prop_assert!(durable.is_some());
                            w.acknowledge_report(b);
                            prop_assert!(w.unacknowledged_report().is_some());
                            prop_assert_eq!(w.poll_report(), durable);
                            prop_assert_eq!(w.unacknowledged_report(), None);

                            // Trigger CancelRace without a cancel_token (`CancelSignal::FenceRetired`).
                            w.send_cancel(a, CancelSignal::FenceRetired);
                            let _ = w.step_delivery();
                            while w.poll_report().is_some() {}

                            // Second dispatch of expand_once=true skips expansion after first succeeds.
                            let once_first = JobId::const_new::<301>();
                            let once_second = JobId::const_new::<302>();
                            prop_assert_eq!(w.dispatch(mk(once_first, cap_once)), Ok(()));
                            let _ = w.step_delivery();
                            drop(w.poll_report());
                            let _ = w.step_delivery();
                            let first_once = w.poll_report();
                            let first_ok = matches!(
                                first_once,
                                Some(WorkerReport::Succeeded { expansion: Some(_), .. })
                            );
                            prop_assert!(first_ok);
                            prop_assert_eq!(w.dispatch(mk(once_second, cap_once)), Ok(()));
                            let _ = w.step_delivery();
                            drop(w.poll_report());
                            let _ = w.step_delivery();
                            let second_once = w.poll_report();
                            let second_none = matches!(
                                second_once,
                                Some(WorkerReport::Succeeded { expansion: None, .. })
                            );
                            prop_assert!(second_none);
                        }
                    }
                }
            }
        }
    }
}
