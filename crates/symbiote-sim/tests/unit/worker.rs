use symbiote_atlas::sequence;
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, FailureKind, JobId, ROOT_SCOPE_ID};
use symbiote_petri::{GuardTag, TransitionId};
use symbiote_runtime::{
    CancelSignal, DispatchedJob, EventId, ExpansionProposal, WorkerJobOwnership, WorkerPort,
    WorkerReport,
};

use super::{CancelRaceMode, CapabilityBehavior, SimWorker};
use crate::fault::{FaultProfile, Percent};
use crate::rng::SimSeed;

fn dispatched(job: u64, cap: u16, tr: u16) -> DispatchedJob<String> {
    let job_res = JobId::try_from_u64(job);
    assert!(job_res.is_some(), "invalid test JobId({job})");
    let tr_res = TransitionId::try_from_u16(tr);
    assert!(tr_res.is_some(), "invalid test TransitionId({tr})");
    let cap_res = CapabilityId::try_from_u16(cap);
    assert!(cap_res.is_some(), "invalid test CapabilityId({cap})");
    DispatchedJob {
        job_id: job_res.unwrap_or(JobId::const_new::<1>()),
        scope: ROOT_SCOPE_ID,
        transition: tr_res.unwrap_or(TransitionId::const_new::<1>()),
        input: EffectiveInput::new(
            cap_res.unwrap_or(CapabilityId::const_new::<1>()),
            Context::empty(),
        ),
        deadline_epoch_ms: None,
    }
}

pub(super) fn check_interruption(seed: u64, raw_job: u64) {
    let mut worker = SimWorker::new(SimSeed(seed), FaultProfile::clean());
    let input = dispatched(raw_job, 1, 1);
    let job = input.job_id;
    for running in [false, true] {
        worker.dispatch(input.clone()).expect("dispatch");
        if running {
            assert_eq!(worker.step_delivery(), 1);
            assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job }));
        }

        worker.send_cancel(job, CancelSignal::Interrupted);

        assert_eq!(worker.poll_report(), Some(WorkerReport::InDoubt { job }));
        assert_eq!(worker.step_delivery(), 0);
        assert_eq!(worker.poll_report(), None);
        assert_eq!(worker.observed_cancel_races(), 0);
        assert_eq!(worker.job_ownership(job), WorkerJobOwnership::Unknown);
        worker.send_cancel(job, CancelSignal::Interrupted);
        assert_eq!(worker.poll_report(), None);
    }

    let profile = FaultProfile { in_doubt_pct: Percent::HUNDRED, ..FaultProfile::clean() };
    let mut doubtful = SimWorker::new(SimSeed(seed), profile);
    doubtful.dispatch(input.clone()).expect("dispatch");
    assert_eq!(doubtful.step_delivery(), 1);
    doubtful.send_cancel(job, CancelSignal::Interrupted);
    assert_eq!(doubtful.poll_report(), Some(WorkerReport::InDoubt { job }));
    assert_eq!(doubtful.step_delivery(), 0);
    assert_eq!(doubtful.poll_report(), None);

    let mut cancelling = SimWorker::new(SimSeed(seed), FaultProfile::clean())
        .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
    let cancel_event = EventId::try_new(1, 1).expect("request");
    cancelling.dispatch(input).expect("dispatch");
    cancelling.send_cancel(job, CancelSignal::Requested(cancel_event));
    cancelling.send_cancel(job, CancelSignal::Interrupted);
    assert_eq!(cancelling.step_delivery(), 1);
    assert_eq!(cancelling.poll_report(), Some(WorkerReport::Started { job }));
    assert_eq!(cancelling.step_delivery(), 3);
    assert_eq!(
        cancelling.poll_report(),
        Some(WorkerReport::CancelAcknowledged { job, cancel_event })
    );
}

/// Bound to `spec/features/sim.feature` (`@SIM-58`).
#[test]
fn interruption_leaves_a_dispatched_or_running_job_in_doubt() {
    check_interruption(1, 1);
}

mod capability_behavior {
    use super::*;

    #[test]
    fn configures_outcome_expansion_and_isolation_flags() {
        let wf = sequence(vec![CapabilityId::const_new::<9>()]).ok();
        let checked = wf.map(|wf| {
            let b = CapabilityBehavior::ok("plan")
                .with_outcome(GuardTag::const_new::<2>())
                .with_expansion(ExpansionProposal::Inline(wf.clone()), true)
                .isolated();
            assert_eq!(b.outcome, GuardTag::const_new::<2>());
            assert_eq!(b.context_delta, vec!["plan".to_owned()]);
            assert_eq!(b.expansion, Some(ExpansionProposal::Inline(wf)));
            assert!(b.expand_once);
            assert!(b.isolated_branch);
        });
        assert_eq!(checked, Some(()));
    }
}

mod sim_worker {
    use super::*;

    #[test]
    fn runs_clean_dispatch_expand_once_and_default_capability_fallback() {
        let inline_wf = sequence(vec![CapabilityId::const_new::<8>()]).ok();
        let checked = inline_wf.map(|wf| {
            let mut worker = SimWorker::new(SimSeed(1), FaultProfile::clean());
            assert_eq!(worker.profile(), FaultProfile::clean());
            assert!(!worker.has_pending_work());
            assert_eq!(worker.dispatched_count(), 0);
            let _ = worker.register_capability(
                CapabilityId::const_new::<1>(),
                CapabilityBehavior::ok("plan")
                    .with_expansion(ExpansionProposal::Inline(wf.clone()), true),
            );

            // Dispatch cap 1 twice (expand_once suppresses second expansion) and unregistered cap 2.
            assert_eq!(worker.dispatch(dispatched(1, 1, 1)), Ok(()));
            assert_eq!(worker.dispatch(dispatched(2, 1, 1)), Ok(()));
            assert_eq!(worker.dispatch(dispatched(3, 2, 2)), Ok(()));
            assert_eq!(worker.dispatched_count(), 3);
            assert!(worker.has_pending_work());

            assert_eq!(worker.step_delivery(), 3);
            for expected_job in
                [JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>()]
            {
                assert_eq!(worker.poll_report(), Some(WorkerReport::Started { job: expected_job }));
            }

            assert_eq!(worker.step_delivery(), 3);
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: JobId::const_new::<1>(),
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["plan".to_owned()],
                    expansion: Some(ExpansionProposal::Inline(wf)),
                })
            );
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: JobId::const_new::<2>(),
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["plan".to_owned()],
                    expansion: None,
                })
            );
            assert_eq!(
                worker.poll_report(),
                Some(WorkerReport::Succeeded {
                    job: JobId::const_new::<3>(),
                    outcome: GuardTag::const_new::<1>(),
                    context_delta: vec!["cap:2".to_owned()],
                    expansion: None,
                })
            );
            assert_eq!(worker.poll_report(), None);
            assert!(!worker.has_pending_work());
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn injects_reorder_in_doubt_retry_late_notification_and_malformed_splice() {
        let profile = FaultProfile {
            reorder_pct: Percent::HUNDRED,
            in_doubt_pct: Percent::HUNDRED,
            malformed_splice_pct: Percent::HUNDRED,
            ..FaultProfile::clean()
        };
        let mut worker = SimWorker::new(SimSeed(7), profile);
        let _ = worker.register_capability(
            CapabilityId::const_new::<10>(),
            CapabilityBehavior::ok("audit").isolated(),
        );

        // Dispatch 4 jobs on the same transition so both retry and reconcile paths trigger.
        for idx in 1u64..=4 {
            assert_eq!(worker.dispatch(dispatched(idx, 10, 1)), Ok(()));
        }
        assert_eq!(worker.step_delivery(), 4);
        assert_eq!(worker.reorder_events(), 1);
        for _ in 0..4 {
            assert!(matches!(worker.poll_report(), Some(WorkerReport::InDoubt { .. })));
        }

        // Second wave emits either Reconciled or RetryEvidence; awaiting-retry stays staged.
        assert_eq!(worker.step_delivery(), 4);
        let mut retried_jobs = Vec::new();
        while let Some(report) = worker.poll_report() {
            if let WorkerReport::RetryEvidence { job, .. } = report {
                retried_jobs.push(job);
            }
        }
        // Advance once while some jobs are still AwaitingRetry to exercise retention path.
        let _ = worker.step_delivery();
        while worker.poll_report().is_some() {}
        for job in retried_jobs {
            worker.notify_job_retried(job);
            assert!(matches!(worker.poll_report(), Some(WorkerReport::LateNotification { .. })));
        }
        assert!(worker.malformed_splices_injected() >= 1);

        // Oversized inline expansion injection when malformed_splice_pct is 0.
        let oversized_profile = FaultProfile::clean().with_oversized_splice_pct(Percent::HUNDRED);
        let mut oversized_worker = SimWorker::new(SimSeed(9), oversized_profile);
        let _ = oversized_worker.register_capability(
            CapabilityId::const_new::<10>(),
            CapabilityBehavior::ok("audit").isolated(),
        );
        assert_eq!(oversized_worker.dispatch(dispatched(1, 10, 1)), Ok(()));
        assert_eq!(oversized_worker.step_delivery(), 1);
        drop(oversized_worker.poll_report());
        assert_eq!(oversized_worker.step_delivery(), 1);
        assert!(matches!(
            oversized_worker.poll_report(),
            Some(WorkerReport::Succeeded {
                expansion: Some(ExpansionProposal::Inline(wf)),
                ..
            }) if wf.net().places().len() == symbiote_petri::MAX_PLACES
        ));
        assert_eq!(oversized_worker.oversized_splices_injected(), 1);
    }

    #[test]
    fn resolves_cancel_races_under_all_three_modes() {
        let checked = EventId::try_new(1, 1).ok().map(|cancel_event| {
            let mut ack_worker = SimWorker::new(SimSeed(1), FaultProfile::clean())
                .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
            assert_eq!(ack_worker.dispatch(dispatched(1, 1, 1)), Ok(()));
            // send_cancel while Dispatched is honored once Started moves the job to Running.
            ack_worker.send_cancel(JobId::const_new::<1>(), CancelSignal::Requested(cancel_event));
            assert_eq!(ack_worker.step_delivery(), 1);
            assert!(matches!(ack_worker.poll_report(), Some(WorkerReport::Started { .. })));
            // Idempotent redelivery after Started does not disturb CancelRace state.
            ack_worker.send_cancel(JobId::const_new::<1>(), CancelSignal::Requested(cancel_event));
            assert_eq!(ack_worker.step_delivery(), 3);
            assert_eq!(ack_worker.observed_cancel_races(), 1);
            assert!(matches!(
                ack_worker.poll_report(),
                Some(WorkerReport::CancelAcknowledged { .. })
            ));
            assert!(matches!(ack_worker.poll_report(), Some(WorkerReport::Succeeded { .. })));
            assert_eq!(
                ack_worker.poll_report(),
                Some(WorkerReport::Failed {
                    job: JobId::const_new::<1>(),
                    reason: FailureKind::Cancelled,
                })
            );

            let mut succ_worker = SimWorker::new(SimSeed(2), FaultProfile::clean())
                .with_cancel_race_mode(CancelRaceMode::AlwaysSuccessFirst);
            assert_eq!(succ_worker.dispatch(dispatched(1, 1, 1)), Ok(()));
            assert_eq!(succ_worker.step_delivery(), 1);
            drop(succ_worker.poll_report());
            succ_worker.send_cancel(JobId::const_new::<1>(), CancelSignal::Requested(cancel_event));
            assert_eq!(succ_worker.step_delivery(), 2);
            assert_eq!(succ_worker.success_won_cancel_races(), 1);
            assert!(matches!(succ_worker.poll_report(), Some(WorkerReport::Succeeded { .. })));
            assert!(matches!(
                succ_worker.poll_report(),
                Some(WorkerReport::CancelAcknowledged { .. })
            ));

            // Randomized mode on isolated vs main-path jobs.
            let mut rand_worker = SimWorker::new(SimSeed(5), FaultProfile::clean());
            let _ = rand_worker.register_capability(
                CapabilityId::const_new::<10>(),
                CapabilityBehavior::ok("side").isolated(),
            );
            assert_eq!(rand_worker.dispatch(dispatched(1, 1, 1)), Ok(()));
            assert_eq!(rand_worker.dispatch(dispatched(2, 10, 2)), Ok(()));
            assert_eq!(rand_worker.step_delivery(), 2);
            while rand_worker.poll_report().is_some() {}
            rand_worker.send_cancel(JobId::const_new::<1>(), CancelSignal::Requested(cancel_event));
            rand_worker.send_cancel(JobId::const_new::<2>(), CancelSignal::Requested(cancel_event));
            assert!(rand_worker.step_delivery() >= 4);
            assert!(rand_worker.success_won_cancel_races() >= 1);
        });
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn job_ownership_releases_only_after_awaiting_retry_report_is_acknowledged() {
        let profile = FaultProfile { in_doubt_pct: Percent::HUNDRED, ..FaultProfile::clean() };
        let mut saw_retry_release = false;
        let mut saw_reconcile_stay_owned = false;

        for seed in 1_u64..=32 {
            let mut worker = SimWorker::new(SimSeed(seed), profile);
            let j1 = JobId::const_new::<1>();
            assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Unknown);

            assert_eq!(worker.dispatch(dispatched(1, 1, 1)), Ok(()));
            assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);

            // Step 1: Dispatched -> InDoubt { will_retry }, emits WorkerReport::InDoubt.
            assert_eq!(worker.step_delivery(), 1);
            assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
            assert!(matches!(worker.poll_durable_report(), Some(WorkerReport::InDoubt { .. })));
            worker.acknowledge_report(j1);
            // Still genuinely owned while in InDoubt phase.
            assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);

            // Step 2: either RetryEvidence (-> AwaitingRetry) or Reconciled (-> Running).
            assert_eq!(worker.step_delivery(), 1);
            assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
            let report = worker.poll_durable_report();
            assert!(matches!(
                report,
                Some(WorkerReport::RetryEvidence { .. } | WorkerReport::Reconciled { .. })
            ));
            if matches!(report, Some(WorkerReport::RetryEvidence { .. })) {
                // Still Owned while RetryEvidence is unacknowledged.
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                worker.acknowledge_report(j1);
                // Once acknowledged and parked in AwaitingRetry, ownership is released.
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Unknown);
                saw_retry_release = true;
            } else {
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                worker.acknowledge_report(j1);
                // Still Owned while Running.
                assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
                saw_reconcile_stay_owned = true;
            }
            if saw_retry_release && saw_reconcile_stay_owned {
                break;
            }
        }
        assert!(saw_retry_release);
        assert!(saw_reconcile_stay_owned);
    }

    mod register_context_outcome {
        use super::*;

        fn dispatched_with_ctx(job: u64, cap: u16, items: Vec<&str>) -> DispatchedJob<String> {
            let ctx_res = Context::try_new(items.into_iter().map(ToOwned::to_owned).collect());
            assert!(ctx_res.is_ok(), "invalid test Context items: {ctx_res:?}");
            let job_res = JobId::try_from_u64(job);
            assert!(job_res.is_some(), "invalid test JobId({job})");
            let cap_res = CapabilityId::try_from_u16(cap);
            assert!(cap_res.is_some(), "invalid test CapabilityId({cap})");
            DispatchedJob {
                job_id: job_res.unwrap_or(JobId::const_new::<1>()),
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(
                    cap_res.unwrap_or(CapabilityId::const_new::<1>()),
                    match ctx_res {
                        Ok(val) => val,
                        Err(_) => Context::empty(),
                    },
                ),
                deadline_epoch_ms: None,
            }
        }

        #[test]
        fn routes_single_marker_falls_back_on_none_and_fails_closed_on_conflict() {
            let cap = CapabilityId::const_new::<5>();
            let mut worker = SimWorker::new(SimSeed(3), FaultProfile::clean());
            let _ = worker
                .register_capability(
                    cap,
                    CapabilityBehavior::ok("done").with_outcome(GuardTag::const_new::<1>()),
                )
                .register_context_outcome(cap, "alpha", GuardTag::const_new::<2>())
                .register_context_outcome(cap, "beta", GuardTag::const_new::<3>());

            assert_eq!(worker.dispatch(dispatched_with_ctx(1, 5, vec!["alpha"])), Ok(()));
            assert_eq!(worker.dispatch(dispatched_with_ctx(2, 5, vec!["beta"])), Ok(()));
            assert_eq!(worker.dispatch(dispatched_with_ctx(3, 5, vec!["other"])), Ok(()));
            assert_eq!(worker.dispatch(dispatched_with_ctx(4, 5, vec!["alpha", "beta"])), Ok(()));

            assert_eq!(worker.step_delivery(), 4);
            for _ in 0..4 {
                assert!(matches!(worker.poll_report(), Some(WorkerReport::Started { .. })));
            }
            assert_eq!(worker.step_delivery(), 4);
            let expected = [
                (JobId::const_new::<1>(), GuardTag::const_new::<2>()),
                (JobId::const_new::<2>(), GuardTag::const_new::<3>()),
                (JobId::const_new::<3>(), GuardTag::const_new::<1>()),
                (JobId::const_new::<4>(), GuardTag::const_new::<1024>()),
            ];
            for (job, outcome) in expected {
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job,
                        outcome,
                        context_delta: vec!["done".to_owned()],
                        expansion: None,
                    })
                );
            }
        }
    }

    mod register_scope_expansion {
        use symbiote_kernel::ScopeInstanceId;

        use super::*;

        #[test]
        fn expands_once_per_scope_instance_independently() {
            let wf = sequence(vec![CapabilityId::const_new::<9>()]).ok();
            let checked = wf.map(|wf| {
                let cap = CapabilityId::const_new::<6>();
                let mut worker = SimWorker::new(SimSeed(4), FaultProfile::clean());
                let _ = worker
                    .register_capability(cap, CapabilityBehavior::ok("inner"))
                    .register_scope_expansion(cap, ExpansionProposal::Inline(wf.clone()));

                let make = |job_id: JobId, scope: ScopeInstanceId| DispatchedJob {
                    job_id,
                    scope,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(cap, Context::empty()),
                    deadline_epoch_ms: None,
                };

                assert_eq!(
                    worker
                        .dispatch(make(JobId::const_new::<1>(), ScopeInstanceId::const_new::<2>())),
                    Ok(())
                );
                assert_eq!(
                    worker
                        .dispatch(make(JobId::const_new::<2>(), ScopeInstanceId::const_new::<2>())),
                    Ok(())
                );
                assert_eq!(
                    worker
                        .dispatch(make(JobId::const_new::<3>(), ScopeInstanceId::const_new::<3>())),
                    Ok(())
                );

                assert_eq!(worker.step_delivery(), 3);
                for _ in 0..3 {
                    drop(worker.poll_report());
                }
                assert_eq!(worker.step_delivery(), 3);

                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<1>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["inner".to_owned()],
                        expansion: Some(ExpansionProposal::Inline(wf.clone())),
                    })
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<2>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["inner".to_owned()],
                        expansion: None,
                    })
                );
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Succeeded {
                        job: JobId::const_new::<3>(),
                        outcome: GuardTag::const_new::<1>(),
                        context_delta: vec!["inner".to_owned()],
                        expansion: Some(ExpansionProposal::Inline(wf)),
                    })
                );
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod variable_latency_and_hostile_mode {
        use symbiote_atlas::{InMemoryPatternCatalog, fan_out_join, sequence};
        use symbiote_context::{Context, ContextStore};
        use symbiote_kernel::{CapabilityId, Fact, SessionId};
        use symbiote_petri::GuardTag;
        use symbiote_runtime::{
            Coordinator, DeterministicEnv, EventLogStore, InMemoryEventLogStore, TickOutcome,
        };
        use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

        use super::*;
        use crate::fault::Percent;
        use crate::oracle::{check_step_invariants, check_store_parity, verify_replay_confluence};

        #[test]
        fn variable_latency_advances_proper_subset_and_eventually_drains_all_jobs() {
            let mut worker =
                SimWorker::new(SimSeed(42), FaultProfile::clean()).with_variable_latency(true);
            for job_id in [
                JobId::const_new::<1>(),
                JobId::const_new::<2>(),
                JobId::const_new::<3>(),
                JobId::const_new::<4>(),
                JobId::const_new::<5>(),
                JobId::const_new::<6>(),
            ] {
                let job = DispatchedJob {
                    job_id,
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                    deadline_epoch_ms: None,
                };
                assert_eq!(worker.dispatch(job), Ok(()));
            }

            let mut saw_partial_wave = false;
            let mut completed = 0usize;
            for _ in 0..32 {
                if !worker.has_pending_work() {
                    break;
                }
                let emitted = worker.step_delivery();
                if emitted > 0 && emitted < 6 {
                    saw_partial_wave = true;
                }
                while let Some(rep) = worker.poll_report() {
                    if matches!(rep, WorkerReport::Succeeded { .. }) {
                        completed += 1;
                    }
                }
            }
            assert!(saw_partial_wave, "expected at least one skewed partial-subset wave");
            assert_eq!(completed, 6);
            assert!(!worker.has_pending_work());
        }

        fn build_hostile_test_worker(seed: SimSeed) -> SimWorker {
            let mut worker = SimWorker::new(seed, FaultProfile::chaos())
                .with_variable_latency(true)
                .with_hostile_report_pct(Percent::HUNDRED);
            for (cap, label) in [
                (CapabilityId::const_new::<1>(), "split"),
                (CapabilityId::const_new::<2>(), "b1"),
                (CapabilityId::const_new::<3>(), "b2"),
                (CapabilityId::const_new::<4>(), "b3"),
                (CapabilityId::const_new::<5>(), "join"),
            ] {
                let _ = worker.register_capability(cap, CapabilityBehavior::ok(label));
            }
            worker
        }

        #[test]
        fn hostile_worker_reports_are_refused_without_corrupting_coordinator_or_confluence() {
            let wf = fan_out_join(
                CapabilityId::const_new::<1>(),
                vec![
                    CapabilityId::const_new::<2>(),
                    CapabilityId::const_new::<3>(),
                    CapabilityId::const_new::<4>(),
                ],
                CapabilityId::const_new::<5>(),
            )
            .ok();
            let init = Context::try_new(vec!["root".to_owned()]).ok();
            let checked = wf.zip(init).map(|(wf, init)| {
                let capacity = Capacity::const_new::<4>();
                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    build_hostile_test_worker(SimSeed(99)),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(capacity, CausalFifoRanker),
                    ContextStore::new(),
                );
                assert!(
                    coord
                        .start_session(
                            SessionId::const_new::<1>(),
                            wf,
                            init,
                            GuardTag::const_new::<1>(),
                        )
                        .is_ok()
                );

                let mut refused = 0usize;
                let mut completed_ctx = Vec::new();
                for _ in 0..512 {
                    match coord.tick() {
                        Ok(TickOutcome::Completed(tokens)) => {
                            completed_ctx = tokens
                                .first()
                                .and_then(|tok| coord.contexts().get(*tok.data()))
                                .map_or_default(|c| c.items().to_vec());
                            break;
                        }
                        Ok(TickOutcome::Progressed(accepted)) => {
                            if let Fact::RetryEvidenceRecorded { job, .. } = accepted.payload()
                                && let Ok(retried) = coord.retry_job(*job, accepted.id())
                                && let Fact::JobRetried { superseded, .. } = retried.payload()
                            {
                                coord.worker_mut().notify_job_retried(*superseded);
                            }
                        }
                        Ok(TickOutcome::ReportRefused { .. }) => {
                            refused += 1;
                        }
                        Ok(TickOutcome::Blocked { .. }) => {
                            let _ = coord.worker_mut().step_delivery();
                        }
                        other => {
                            assert!(other.is_ok(), "unexpected tick outcome: {other:?}");
                            break;
                        }
                    }
                    assert_eq!(check_step_invariants(&coord.view(), capacity), Ok(()));
                    assert_eq!(check_store_parity(&coord.view(), coord.store()), Ok(()));
                }

                assert_eq!(
                    completed_ctx,
                    vec![
                        "root".to_owned(),
                        "split".to_owned(),
                        "b1".to_owned(),
                        "b2".to_owned(),
                        "b3".to_owned(),
                        "join".to_owned(),
                    ]
                );
                assert!(refused > 0, "expected hostile probes to trigger ReportRefused");
                assert!(coord.worker().hostile_reports_injected() > 0);
                let snap = coord.store().load_snapshot();
                assert!(snap.is_ok());
                if let Ok(snapshot) = snap {
                    assert_eq!(snapshot.rejected.len(), refused);
                    assert!(verify_replay_confluence(&snapshot, 77, 16).is_ok());
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn in_doubt_retries_exercise_explicit_policy_evidence_across_seeds() {
            let mut explicit_total = 0usize;
            for seed in 1u64..=32 {
                let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
                let init = Context::try_new(vec!["a".to_owned()]).ok();
                if let (Some(wf), Some(init)) = (wf, init) {
                    let profile = FaultProfile::try_from_raw(0, 100, 0, 0, 0)
                        .unwrap_or_else(|_| FaultProfile::chaos());
                    let worker = SimWorker::new(SimSeed(seed), profile);
                    let mut coord = Coordinator::new(
                        InMemoryEventLogStore::new(),
                        InMemoryPatternCatalog::new(),
                        worker,
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        ContextStore::new(),
                    );
                    drop(coord.start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        init,
                        GuardTag::const_new::<1>(),
                    ));
                    for _ in 0..32 {
                        match coord.tick() {
                            Ok(TickOutcome::Completed(_)) => break,
                            Ok(TickOutcome::Progressed(ev)) => {
                                if let Fact::RetryEvidenceRecorded { job, .. } = ev.payload()
                                    && let Ok(r) = coord.retry_job(*job, ev.id())
                                    && let Fact::JobRetried { superseded, .. } = r.payload()
                                {
                                    coord.worker_mut().notify_job_retried(*superseded);
                                }
                            }
                            Ok(TickOutcome::Blocked { .. }) => {
                                let _ = coord.worker_mut().step_delivery();
                            }
                            _ => {}
                        }
                    }
                    explicit_total += coord.worker().explicit_policy_retries();
                }
            }
            assert!(explicit_total > 0, "expected explicit_policy retry evidence to fire");
        }

        #[test]
        fn durable_poll_retains_unacknowledged_report_and_tracks_ownership() {
            let mut worker = SimWorker::new(SimSeed(7), FaultProfile::clean());
            let j1 = JobId::const_new::<1>();
            let other = JobId::const_new::<99>();

            assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Unknown);
            assert_eq!(worker.poll_durable_report(), None);
            worker.acknowledge_report(j1);

            assert_eq!(worker.dispatch(dispatched(1, 1, 1)), Ok(()));
            assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
            assert_eq!(worker.job_ownership(other), WorkerJobOwnership::Unknown);
            assert_eq!(worker.step_delivery(), 1);

            let started = WorkerReport::Started { job: j1 };
            assert_eq!(worker.poll_durable_report(), Some(started.clone()));
            assert_eq!(worker.poll_durable_report(), Some(started.clone()));
            worker.acknowledge_report(other);
            assert_eq!(worker.poll_durable_report(), Some(started));
            worker.acknowledge_report(j1);
            assert_eq!(worker.step_delivery(), 1);

            let succeeded = worker.poll_durable_report();
            assert!(matches!(succeeded, Some(WorkerReport::Succeeded { job, .. }) if job == j1));
            assert!(worker.has_pending_work());
            assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Owned);
            assert_eq!(worker.poll_durable_report(), succeeded);
            assert_eq!(worker.poll_report(), succeeded);
            assert!(!worker.has_pending_work());
            assert_eq!(worker.job_ownership(j1), WorkerJobOwnership::Unknown);
            assert_eq!(worker.poll_durable_report(), None);
        }

        #[test]
        fn honors_single_send_cancel_on_dispatched_and_reconciled_in_doubt_jobs() {
            let checked = EventId::try_new(1, 1).ok().map(|cancel_event| {
                let j1 = JobId::const_new::<1>();

                // Direct SimWorker: one send_cancel while Dispatched cancels after Started.
                let mut direct = SimWorker::new(SimSeed(41), FaultProfile::clean())
                    .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                assert_eq!(direct.dispatch(dispatched(1, 1, 1)), Ok(()));
                direct.send_cancel(j1, CancelSignal::Requested(cancel_event));
                assert_eq!(direct.step_delivery(), 1);
                assert_eq!(direct.poll_report(), Some(WorkerReport::Started { job: j1 }));
                assert_eq!(direct.step_delivery(), 3);
                assert_eq!(direct.observed_cancel_races(), 1);
                assert_eq!(
                    direct.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event })
                );
                assert!(
                    matches!(direct.poll_report(), Some(WorkerReport::Succeeded { job, .. }) if job == j1)
                );
                assert_eq!(
                    direct.poll_report(),
                    Some(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled })
                );

                // InDoubt job that reconciles back to Running also honors earlier send_cancel.
                let mut profile = FaultProfile::clean();
                profile.in_doubt_pct = Percent::HUNDRED;
                let mut in_doubt_worker = None;
                for seed in 1u64..=32 {
                    let mut candidate = SimWorker::new(SimSeed(seed), profile)
                        .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                    assert_eq!(candidate.dispatch(dispatched(1, 1, 1)), Ok(()));
                    candidate.send_cancel(j1, CancelSignal::Requested(cancel_event));
                    assert_eq!(candidate.step_delivery(), 1);
                    assert_eq!(candidate.poll_report(), Some(WorkerReport::InDoubt { job: j1 }));
                    assert_eq!(candidate.step_delivery(), 1);
                    if candidate.poll_report() == Some(WorkerReport::Reconciled { job: j1 }) {
                        in_doubt_worker = Some(candidate);
                        break;
                    }
                }
                assert!(in_doubt_worker.is_some());
                if let Some(mut reconciled) = in_doubt_worker {
                    assert_eq!(reconciled.step_delivery(), 3);
                    assert_eq!(reconciled.observed_cancel_races(), 1);
                    assert_eq!(
                        reconciled.poll_report(),
                        Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event })
                    );
                }
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn honors_recovered_submitted_cancel_under_always_ack_first() {
            let j1 = JobId::const_new::<1>();
            let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok();
            let checked = wf.and_then(|wf| {
                let tag = GuardTag::const_new::<1>();
                let worker = SimWorker::new(SimSeed(42), FaultProfile::clean())
                    .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                let mut before = symbiote_runtime::Coordinator::new(
                    symbiote_runtime::InMemoryEventLogStore::new(),
                    symbiote_atlas::InMemoryPatternCatalog::new(),
                    worker,
                    symbiote_runtime::DeterministicEnv::new(),
                    symbiote_scheduler::SchedulerPolicy::new(
                        symbiote_scheduler::Capacity::const_new::<1>(),
                        symbiote_scheduler::CausalFifoRanker,
                    ),
                    symbiote_context::ContextStore::new(),
                );
                before
                    .start_session(
                        symbiote_kernel::SessionId::const_new::<42>(),
                        wf,
                        Context::empty(),
                        tag,
                    )
                    .ok()?;
                assert_eq!(
                    before.tick().map(|o| o.kind()),
                    Ok(symbiote_runtime::TickKind::Progressed)
                );
                assert_eq!(
                    before.tick().map(|o| o.kind()),
                    Ok(symbiote_runtime::TickKind::Progressed)
                );
                assert_eq!(
                    before.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                    Some(symbiote_kernel::JobPhase::Submitted)
                );
                let retained_before_cancel = before.worker().clone();
                before.request_cancel(j1).ok()?;

                let mut recovered = symbiote_runtime::Coordinator::recover(
                    before.store().clone(),
                    symbiote_atlas::InMemoryPatternCatalog::new(),
                    retained_before_cancel,
                    symbiote_runtime::DeterministicEnv::new(),
                    symbiote_scheduler::SchedulerPolicy::new(
                        symbiote_scheduler::Capacity::const_new::<1>(),
                        symbiote_scheduler::CausalFifoRanker,
                    ),
                    before.contexts().clone(),
                )
                .ok()?;

                assert_eq!(recovered.worker_mut().step_delivery(), 1);
                assert_eq!(
                    recovered.tick().map(|o| o.kind()),
                    Ok(symbiote_runtime::TickKind::Progressed)
                );
                assert_eq!(recovered.worker_mut().step_delivery(), 3);
                assert_eq!(
                    recovered.tick().map(|o| o.kind()),
                    Ok(symbiote_runtime::TickKind::Progressed)
                );
                assert_eq!(
                    recovered.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                    Some(symbiote_kernel::JobPhase::CancelObserved)
                );
                assert_eq!(
                    recovered.tick().map(|o| o.kind()),
                    Ok(symbiote_runtime::TickKind::ReportRefused)
                );
                assert_eq!(
                    recovered.tick().map(|o| o.kind()),
                    Ok(symbiote_runtime::TickKind::Progressed)
                );
                assert_eq!(
                    recovered.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                    Some(symbiote_kernel::JobPhase::Cancelled)
                );
                Some(())
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn send_cancel_transitions_awaiting_retry_to_reconciled_cancel_race() {
            let cap = CapabilityId::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let mut worker = SimWorker::new(SimSeed(1), FaultProfile::clean())
                .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
            worker.register_capability(cap, CapabilityBehavior::ok("r").isolated());
            let dispatched = DispatchedJob {
                job_id: j1,
                scope: symbiote_kernel::ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(cap, Context::empty()),
                deadline_epoch_ms: None,
            };
            assert_eq!(worker.dispatch(dispatched), Ok(()));
            worker.in_flight[0].phase = crate::worker::InFlightPhase::AwaitingRetry;
            assert_eq!(worker.step_delivery(), 0);

            // Cancelling an AwaitingRetry job must reconcile and finish cancel instead of stranding.
            let checked = EventId::try_new(1, 1).ok().map(|cancel_event| {
                worker.send_cancel(j1, CancelSignal::Requested(cancel_event));
                assert_eq!(worker.step_delivery(), 1);
                assert_eq!(worker.poll_report(), Some(WorkerReport::Reconciled { job: j1 }));
                assert_eq!(worker.step_delivery(), 3);
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event })
                );
                let _stale_success = worker.poll_report();
                assert_eq!(
                    worker.poll_report(),
                    Some(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled })
                );
            });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn binds_session_once_and_rejects_mismatches() {
            let b_a = symbiote_runtime::SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<41>(),
                symbiote_runtime::SessionOriginDigest::from_bytes(b"sim-a"),
            );
            let b_b = symbiote_runtime::SessionBinding::new(
                symbiote_kernel::SessionId::const_new::<42>(),
                symbiote_runtime::SessionOriginDigest::from_bytes(b"sim-b"),
            );
            let mut worker = SimWorker::new(SimSeed(7), FaultProfile::clean());
            assert_eq!(worker.session_binding(), None);
            assert_eq!(worker.bind_session(b_a), Ok(()));
            assert_eq!(worker.session_binding(), Some(b_a));
            assert_eq!(worker.bind_session(b_a), Ok(()));
            assert_eq!(
                worker.bind_session(b_b),
                Err(symbiote_runtime::WorkerSessionError::AlreadyBound(b_a))
            );
            assert_eq!(worker.session_binding(), Some(b_a));

            // Dirty unbound worker holding dispatched work fails closed on bind_session.
            let mut dirty = SimWorker::new(SimSeed(8), FaultProfile::clean());
            assert_eq!(dirty.dispatch(dispatched(1, 1, 1)), Ok(()));
            assert_eq!(
                dirty.bind_session(b_a),
                Err(symbiote_runtime::WorkerSessionError::DirtyUnbound)
            );
            assert_eq!(dirty.session_binding(), None);
        }

        #[test]
        fn rejects_unsolicited_bare_cancel_ack_under_seed_zero_and_completes_genuine_success() {
            use symbiote_atlas::InMemoryPatternCatalog;
            use symbiote_kernel::{JobPhase, SessionId};
            use symbiote_runtime::{
                Coordinator, DeterministicEnv, InMemoryEventLogStore, TickKind,
            };
            use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

            let checked = (|| -> Option<()> {
                let cap = CapabilityId::const_new::<1>();
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let wf = sequence(vec![cap]).ok()?;
                let worker = SimWorker::new(SimSeed(0), FaultProfile::clean())
                    .with_hostile_report_pct(Percent::HUNDRED);

                let mut coord = Coordinator::new(
                    InMemoryEventLogStore::new(),
                    InMemoryPatternCatalog::new(),
                    worker,
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ContextStore::<String>::new(),
                );
                drop(
                    coord
                        .start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag)
                        .ok()?,
                );
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

                // First wave: hostile premature probe refused, then Started accepted.
                let wave1 = coord.worker_mut().step_delivery();
                assert!(wave1 >= 2);
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
                assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
                assert_eq!(
                    coord.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                    Some(JobPhase::Running)
                );

                // Second wave queues an unsolicited bare CancelAcknowledged, genuine Succeeded,
                // and a stale report; request_cancel BEFORE polling that wave.
                let wave2 = coord.worker_mut().step_delivery();
                assert!(wave2 >= 2);
                drop(coord.request_cancel(j1).ok()?);

                // Unsolicited bare CancelAcknowledged MUST be refused (never CancelObserved),
                // allowing the genuine Succeeded report to win and complete the Session.
                let mut saw_refusal = false;
                let mut saw_succeeded = false;
                for _ in 0..8 {
                    match coord.tick().ok()?.kind() {
                        TickKind::ReportRefused => saw_refusal = true,
                        TickKind::Progressed => {
                            if coord.view().job(j1).map(symbiote_kernel::JobRecord::phase)
                                == Some(JobPhase::Succeeded)
                            {
                                saw_succeeded = true;
                            }
                        }
                        TickKind::Completed => break,
                        TickKind::Blocked
                        | TickKind::Stuck
                        | TickKind::Idle
                        | TickKind::ReportDropped => return None,
                    }
                }
                assert!(saw_refusal);
                assert!(saw_succeeded);
                assert_eq!(
                    coord.view().job(j1).map(symbiote_kernel::JobRecord::phase),
                    Some(JobPhase::Succeeded)
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }

    mod worker_port {
        use symbiote_event_log::EventId;

        use super::*;

        mod send_cancel {
            use super::*;

            #[test]
            fn echoes_exact_cancel_event_token_in_ack_first_and_success_first_races() {
                let checked = EventId::try_new(1, 77).ok().map(|cancel_event| {
                    let job_id = JobId::const_new::<1>();

                    // 1. AlwaysAckFirst emits CancelAcknowledged before stale Succeeded.
                    let mut ack_first = SimWorker::new(SimSeed(5), FaultProfile::clean())
                        .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                    assert_eq!(ack_first.dispatch(dispatched(1, 1, 1)), Ok(()));
                    ack_first.send_cancel(job_id, CancelSignal::Requested(cancel_event));
                    assert_eq!(ack_first.step_delivery(), 1);
                    assert_eq!(
                        ack_first.poll_report(),
                        Some(WorkerReport::Started { job: job_id })
                    );
                    assert_eq!(ack_first.step_delivery(), 3);
                    assert_eq!(
                        ack_first.poll_report(),
                        Some(WorkerReport::CancelAcknowledged { job: job_id, cancel_event })
                    );
                    assert!(matches!(
                        ack_first.poll_report(),
                        Some(WorkerReport::Succeeded { job, .. }) if job == job_id
                    ));
                    assert_eq!(
                        ack_first.poll_report(),
                        Some(WorkerReport::Failed { job: job_id, reason: FailureKind::Cancelled })
                    );

                    // 2. AlwaysSuccessFirst emits Succeeded then CancelAcknowledged.
                    let mut succ_first = SimWorker::new(SimSeed(6), FaultProfile::clean())
                        .with_cancel_race_mode(CancelRaceMode::AlwaysSuccessFirst);
                    assert_eq!(succ_first.dispatch(dispatched(1, 1, 1)), Ok(()));
                    assert_eq!(succ_first.step_delivery(), 1);
                    assert_eq!(
                        succ_first.poll_report(),
                        Some(WorkerReport::Started { job: job_id })
                    );
                    succ_first.send_cancel(job_id, CancelSignal::Requested(cancel_event));
                    assert_eq!(succ_first.step_delivery(), 2);
                    assert!(matches!(
                        succ_first.poll_report(),
                        Some(WorkerReport::Succeeded { job, .. }) if job == job_id
                    ));
                    assert_eq!(
                        succ_first.poll_report(),
                        Some(WorkerReport::CancelAcknowledged { job: job_id, cancel_event })
                    );
                });
                assert_eq!(checked, Some(()));
            }
        }

        mod producer_provenance {
            use symbiote_runtime::ProducerProvenance;

            use super::*;

            #[test]
            fn canonical_length_prefixed_framing_prevents_pipe_delimiter_collisions() {
                let checked = (|| -> Option<()> {
                    let worker = SimWorker::new(SimSeed(7), FaultProfile::clean());
                    let job_single = DispatchedJob {
                        job_id: JobId::const_new::<1>(),
                        scope: symbiote_kernel::ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::try_new(vec!["a|b".to_owned()]).ok()?,
                        ),
                        deadline_epoch_ms: None,
                    };
                    let job_split = DispatchedJob {
                        job_id: JobId::const_new::<1>(),
                        scope: symbiote_kernel::ROOT_SCOPE_ID,
                        transition: TransitionId::const_new::<1>(),
                        input: EffectiveInput::new(
                            CapabilityId::const_new::<1>(),
                            Context::try_new(vec!["a".to_owned(), "b".to_owned()]).ok()?,
                        ),
                        deadline_epoch_ms: None,
                    };

                    let ProducerProvenance::Recorded(rec_single) =
                        worker.producer_provenance(&job_single)
                    else {
                        return None;
                    };
                    let ProducerProvenance::Recorded(rec_split) =
                        worker.producer_provenance(&job_split)
                    else {
                        return None;
                    };

                    assert!(rec_single.instructions().is_some());
                    assert_ne!(rec_single.prompt(), b"");
                    assert_ne!(rec_single.prompt(), rec_split.prompt());

                    let desc_single = rec_single.to_descriptor().ok()?;
                    let desc_split = rec_split.to_descriptor().ok()?;
                    assert_eq!(desc_single.provider().as_str(), "sim");
                    assert_eq!(desc_single.instruction_digest(), desc_split.instruction_digest());
                    assert_ne!(desc_single.prompt_digest(), desc_split.prompt_digest());
                    assert_ne!(desc_single.content_digest().ok(), desc_split.content_digest().ok());
                    Some(())
                })();
                assert_eq!(checked, Some(()));
            }
        }

        mod retention_state {
            use symbiote_runtime::WorkerRetentionState;

            use super::*;

            #[test]
            fn reports_retaining_work_for_pending_report_or_cancel_without_dispatch() {
                let mut pending_worker = SimWorker::new(SimSeed(31), FaultProfile::clean());
                assert_eq!(pending_worker.retention_state(), WorkerRetentionState::Clean);
                pending_worker.notify_job_retried(JobId::const_new::<1>());
                assert_eq!(pending_worker.dispatched_count(), 0);
                assert_eq!(pending_worker.retention_state(), WorkerRetentionState::RetainingWork);

                let mut cancel_worker = SimWorker::new(SimSeed(32), FaultProfile::clean());
                assert_eq!(cancel_worker.retention_state(), WorkerRetentionState::Clean);
                cancel_worker.send_cancel(JobId::const_new::<1>(), CancelSignal::FenceRetired);
                assert_eq!(cancel_worker.dispatched_count(), 0);
                assert!(!cancel_worker.has_pending_work());
                assert_eq!(cancel_worker.retention_state(), WorkerRetentionState::RetainingWork);

                // Exercise explicit WorkerPort contract methods on SimWorker.
                let mut clean_worker = SimWorker::new(SimSeed(33), FaultProfile::clean())
                    .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
                let j1 = JobId::const_new::<1>();
                assert_eq!(clean_worker.poll_sequenced_report(), None);
                assert_eq!(clean_worker.unacknowledged_report_seq(), None);
                let binding = symbiote_runtime::SessionBinding::new(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    symbiote_runtime::SessionOriginDigest::from_bytes(b"sim-bind"),
                );
                assert_eq!(clean_worker.verify_session_binding(binding), Ok(()));
                clean_worker.restore_job_report_cursor(
                    j1,
                    symbiote_runtime::JobReportCursor::Next(
                        symbiote_runtime::JobReportSeq::INITIAL,
                    ),
                );
                clean_worker.deliver_steering_guidance(j1, &[]);
                // FenceRetired on a Running job suppresses CancelAcknowledged and emits Failed.
                assert_eq!(clean_worker.dispatch(dispatched(1, 1, 1)), Ok(()));
                assert_eq!(clean_worker.step_delivery(), 1);
                assert_eq!(clean_worker.poll_report(), Some(WorkerReport::Started { job: j1 }));
                clean_worker.send_cancel(j1, CancelSignal::FenceRetired);
                assert!(clean_worker.step_delivery() >= 1);
                let mut saw_failed = false;
                while let Some(rep) = clean_worker.poll_report() {
                    assert!(!matches!(rep, WorkerReport::CancelAcknowledged { .. }));
                    if matches!(rep, WorkerReport::Failed { job, .. } if job == j1) {
                        saw_failed = true;
                    }
                }
                assert!(saw_failed);

                // FenceRetired under AlwaysSuccessFirst also omits CancelAcknowledged.
                let mut success_first = SimWorker::new(SimSeed(34), FaultProfile::clean())
                    .with_cancel_race_mode(CancelRaceMode::AlwaysSuccessFirst);
                assert_eq!(success_first.dispatch(dispatched(1, 1, 1)), Ok(()));
                assert_eq!(success_first.step_delivery(), 1);
                assert_eq!(success_first.poll_report(), Some(WorkerReport::Started { job: j1 }));
                success_first.send_cancel(j1, CancelSignal::FenceRetired);
                assert_eq!(success_first.step_delivery(), 1);
                assert!(matches!(
                    success_first.poll_report(),
                    Some(WorkerReport::Succeeded { job, .. }) if job == j1
                ));
                assert_eq!(success_first.poll_report(), None);
            }

            #[test]
            fn covers_single_actionable_variable_latency_pre_dispatched_cancel_and_hostile_timeout()
            {
                let j1 = JobId::const_new::<1>();
                // Variable latency with 2 staged jobs where only 1 is actionable hits the
                // `actionable.len() <= 1` fast path in `select_advancing_jobs`.
                let mut var_worker =
                    SimWorker::new(SimSeed(35), FaultProfile::clean()).with_variable_latency(true);
                assert_eq!(var_worker.dispatch(dispatched(1, 1, 1)), Ok(()));
                assert_eq!(var_worker.dispatch(dispatched(2, 2, 1)), Ok(()));
                var_worker.in_flight[0].phase = crate::worker::InFlightPhase::AwaitingRetry;
                assert_eq!(var_worker.step_delivery(), 1);
                assert_eq!(
                    var_worker.poll_report(),
                    Some(WorkerReport::Started { job: JobId::const_new::<2>() })
                );

                // Cancel sent while Dispatched under AlwaysSuccessFirst enters
                // `resolve_cancel_ack_first` on transition from Dispatched.
                let checked_ev = EventId::try_new(1, 1).ok();
                assert!(checked_ev.is_some());
                if let Some(cancel_event) = checked_ev {
                    let mut pre_cancel = SimWorker::new(SimSeed(36), FaultProfile::clean())
                        .with_cancel_race_mode(CancelRaceMode::AlwaysSuccessFirst);
                    assert_eq!(pre_cancel.dispatch(dispatched(1, 1, 1)), Ok(()));
                    pre_cancel.send_cancel(j1, CancelSignal::Requested(cancel_event));
                    assert_eq!(pre_cancel.step_delivery(), 1);
                    assert_eq!(pre_cancel.poll_report(), Some(WorkerReport::Started { job: j1 }));
                    assert_eq!(pre_cancel.step_delivery(), 2);
                    assert_eq!(pre_cancel.success_won_cancel_races(), 1);
                    assert!(matches!(
                        pre_cancel.poll_report(),
                        Some(WorkerReport::Succeeded { job, .. }) if job == j1
                    ));
                    assert_eq!(
                        pre_cancel.poll_report(),
                        Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event })
                    );

                    // Hostile cancel-ack-first path deterministically emits TimedOut for a fixed seed.
                    let mut saw_timed_out = false;
                    for seed in 1u64..=32 {
                        let mut hostile = SimWorker::new(SimSeed(seed), FaultProfile::clean())
                            .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst)
                            .with_hostile_report_pct(Percent::HUNDRED);
                        assert_eq!(hostile.dispatch(dispatched(1, 1, 1)), Ok(()));
                        let _ = hostile.step_delivery();
                        while hostile.poll_report().is_some() {}
                        hostile.send_cancel(j1, CancelSignal::Requested(cancel_event));
                        let _ = hostile.step_delivery();
                        while let Some(rep) = hostile.poll_report() {
                            if matches!(
                                rep,
                                WorkerReport::Failed { job, reason: FailureKind::TimedOut }
                                    if job == j1
                            ) {
                                saw_timed_out = true;
                            }
                        }
                        if saw_timed_out {
                            break;
                        }
                    }
                    assert!(saw_timed_out, "expected hostile cancel-ack-first to emit TimedOut");
                }
            }
        }
    }

    mod release_expansions_held_by {
        use symbiote_atlas::PatternId;

        use super::*;

        #[test]
        fn releases_capability_and_scope_expansions_on_superseded_and_stale_cancel_jobs() {
            let pat = PatternId::try_new("remediation/once".to_owned()).ok();
            let scope_pat = PatternId::try_new("remediation/scope-once".to_owned()).ok();
            assert!(pat.is_some());
            assert!(scope_pat.is_some());
            let (Some(pat), Some(scope_pat)) = (pat, scope_pat) else {
                return;
            };
            let cap_exp = ExpansionProposal::PatternRef { id: pat, version: None };
            let scope_exp = ExpansionProposal::PatternRef { id: scope_pat, version: None };

            // Case 1: Ack-first cancel race emits a stale Succeeded report that must NOT
            // leak the once-only capability or scope expansion lock to subsequent jobs.
            let mut cancel_worker = SimWorker::new(SimSeed(41), FaultProfile::clean())
                .with_cancel_race_mode(CancelRaceMode::AlwaysAckFirst);
            cancel_worker.register_capability(
                CapabilityId::const_new::<1>(),
                CapabilityBehavior::ok("c1").with_expansion(cap_exp.clone(), true),
            );
            cancel_worker
                .register_scope_expansion(CapabilityId::const_new::<2>(), scope_exp.clone());

            let cancel_event = EventId::try_new(1, 1).ok();
            assert!(cancel_event.is_some());
            let Some(cancel_event) = cancel_event else {
                return;
            };

            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            assert_eq!(cancel_worker.dispatch(dispatched(1, 1, 1)), Ok(()));
            assert_eq!(cancel_worker.dispatch(dispatched(2, 2, 2)), Ok(()));
            assert_eq!(cancel_worker.step_delivery(), 2);
            drop(cancel_worker.poll_report());
            drop(cancel_worker.poll_report());
            cancel_worker.send_cancel(j1, CancelSignal::Requested(cancel_event));
            cancel_worker.send_cancel(j2, CancelSignal::Requested(cancel_event));
            assert_eq!(cancel_worker.step_delivery(), 6);
            while cancel_worker.poll_report().is_some() {}

            // Replacement jobs for the same capability and scope must still receive the expansions.
            assert_eq!(cancel_worker.dispatch(dispatched(3, 1, 1)), Ok(()));
            assert_eq!(cancel_worker.dispatch(dispatched(4, 2, 2)), Ok(()));
            assert_eq!(cancel_worker.step_delivery(), 2);
            drop(cancel_worker.poll_report());
            drop(cancel_worker.poll_report());
            assert_eq!(cancel_worker.step_delivery(), 2);
            let rep3 = cancel_worker.poll_report();
            let rep4 = cancel_worker.poll_report();
            assert!(matches!(
                rep3,
                Some(WorkerReport::Succeeded { job, expansion: Some(ref exp), .. })
                    if job == JobId::const_new::<3>() && *exp == cap_exp
            ));
            assert!(matches!(
                rep4,
                Some(WorkerReport::Succeeded { job, expansion: Some(ref exp), .. })
                    if job == JobId::const_new::<4>() && *exp == scope_exp
            ));

            // Case 2: Explicit release_expansions_held_by and notify_job_retried free only
            // the targeted job's lock without disturbing other holders.
            assert!(!cancel_worker.is_superseded(JobId::const_new::<3>()));
            cancel_worker.release_expansions_held_by(JobId::const_new::<99>());
            // Still held by job 3, so job 5 sees None.
            assert_eq!(cancel_worker.dispatch(dispatched(5, 1, 1)), Ok(()));
            assert_eq!(cancel_worker.step_delivery(), 1);
            drop(cancel_worker.poll_report());
            assert_eq!(cancel_worker.step_delivery(), 1);
            assert!(matches!(
                cancel_worker.poll_report(),
                Some(WorkerReport::Succeeded { job, expansion: None, .. })
                    if job == JobId::const_new::<5>()
            ));

            // Superseding job 3 via notify_job_retried marks it superseded and frees cap_exp.
            cancel_worker.notify_job_retried(JobId::const_new::<3>());
            assert!(cancel_worker.is_superseded(JobId::const_new::<3>()));
            drop(cancel_worker.poll_report()); // LateNotification
            assert_eq!(cancel_worker.dispatch(dispatched(6, 1, 1)), Ok(()));
            assert_eq!(cancel_worker.step_delivery(), 1);
            drop(cancel_worker.poll_report());
            assert_eq!(cancel_worker.step_delivery(), 1);
            assert!(matches!(
                cancel_worker.poll_report(),
                Some(WorkerReport::Succeeded { job, expansion: Some(ref exp), .. })
                    if job == JobId::const_new::<6>() && *exp == cap_exp
            ));
        }
    }

    mod is_superseded {
        use super::*;

        #[test]
        fn tracks_superseded_jobs_accurately() {
            let mut worker = SimWorker::new(SimSeed(42), FaultProfile::clean());
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            assert!(!worker.is_superseded(j1));
            assert!(!worker.is_superseded(j2));
            worker.notify_job_retried(j1);
            assert!(worker.is_superseded(j1));
            assert!(!worker.is_superseded(j2));
        }
    }
}
