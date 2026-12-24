use symbiote_adapter_cli::{
    CgroupProcsState, ContainmentTier, SessionEscapeStatus, TerminationProofBasis,
};

use crate::fault::FaultProfile;

use super::{
    EXPECTED_PROCESS_CONTROL_CONTEXT, build_process_control_workflow, run_process_control_chaos,
    run_setsid_containment_chaos,
};

mod build_process_control_workflow {
    use super::*;

    #[test]
    fn constructs_valid_workflow_with_four_terminal_side_branches() {
        let wf = build_process_control_workflow();
        assert!(wf.is_some());
        if let Some(wf) = wf {
            assert_eq!(wf.terminals().len(), 4);
            assert_eq!(wf.net().transitions().len(), 8);
        }
    }
}

mod run_process_control_chaos {
    use super::*;

    const REAP_CHECK_MIN: usize = 50;

    #[test]
    fn exercises_all_six_process_control_fault_classes_deterministically() {
        let expected: Vec<String> =
            EXPECTED_PROCESS_CONTROL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
        let report = run_process_control_chaos(1, FaultProfile::clean());
        assert!(report.is_ok(), "unexpected error: {report:?}");
        if let Ok(rep) = report {
            assert_eq!(rep.final_context_items, expected);
            assert_eq!(rep.spawn_count, 8);
            assert!(rep.group_kill_calls >= 10);
            assert!(rep.direct_kill_calls >= 5);
            assert!(rep.zombie_probe_calls >= 2);
            assert!(rep.group_probe_calls >= REAP_CHECK_MIN);
            assert!(rep.reaped_absent_probe_calls >= 2);
            assert_eq!(rep.cancelled_jobs, 2);
            assert_eq!(rep.failed_jobs, 2);
            assert!(rep.abort_exhaustion_verified);
            assert!(rep.init_cleanup_verified);
            assert_eq!(rep.confluence_trials_passed, 8);
        }
    }

    #[test]
    fn staging_port_forwards_poll_ownership_clock_and_enforces_tick_budget() {
        use std::rc::Rc;
        use std::sync::Arc;

        use symbiote_adapter_cli::{
            CliProviderConfig, CliTimeoutSecs, ConcurrentCliWorkerPort, StdProcessRunner,
        };
        use symbiote_atlas::InMemoryPatternCatalog;
        use symbiote_context::ContextStore;
        use symbiote_kernel::JobId;
        use symbiote_runtime::{Coordinator, DeterministicEnv, WorkerJobOwnership, WorkerPort};
        use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

        use super::super::{ProcessControlStagingPort, StagingMode, drive_process_control_session};
        use crate::fault::Percent;
        use crate::ports::{SimClock, SimProcessControlPort};
        use crate::rng::{SimRng, SimSeed};
        use crate::scenario::SimError;
        use crate::store::FaultyEventLogStore;

        let clock = Arc::new(SimClock::new());
        let runner = StdProcessRunner::with_clock_control_and_timeout(
            Arc::clone(&clock),
            SimProcessControlPort::new(),
            CliTimeoutSecs::const_new::<1>(),
        );
        let worker = ConcurrentCliWorkerPort::with_clock(
            CliProviderConfig::codex(),
            runner,
            Arc::clone(&clock),
            Vec::new(),
        );
        let mut staging = ProcessControlStagingPort::new(
            worker,
            SimRng::from_u64(1),
            StagingMode::StandardFaults,
        );
        assert_eq!(staging.poll_report(), None);
        assert_eq!(staging.poll_sequenced_report(), None);
        assert_eq!(staging.unacknowledged_report_seq(), None);
        assert_eq!(staging.job_ownership(JobId::const_new::<1>()), WorkerJobOwnership::Unknown);
        assert!(staging.current_epoch_millis().is_some());
        let binding = symbiote_runtime::SessionBinding::new(
            symbiote_kernel::SessionId::const_new::<1>(),
            symbiote_runtime::SessionOriginDigest::from_bytes(b"staging-port"),
        );
        let ctx = symbiote_context::Context::default();
        assert_eq!(staging.session_binding(), None);
        assert_eq!(staging.session_initial_context(), None);
        assert_eq!(staging.verify_session_binding(binding), Ok(()));
        assert_eq!(staging.verify_session_binding_with_context(binding, &ctx), Ok(()));
        assert_eq!(staging.bind_session(binding), Ok(()));
        assert_eq!(staging.bind_session_with_context(binding, &ctx), Ok(()));
        staging.restore_job_report_cursor(
            JobId::const_new::<1>(),
            symbiote_runtime::JobReportCursor::Next(
                symbiote_runtime::JobReportSeq::const_new::<1>(),
            ),
        );
        staging.deliver_steering_guidance(JobId::const_new::<1>(), &[]);

        let state_ref = Rc::clone(&staging.0);
        let capacity = Capacity::const_new::<2>();
        let mut coord = Coordinator::new(
            FaultyEventLogStore::new(SimSeed(1), Percent::ZERO),
            InMemoryPatternCatalog::new(),
            staging,
            DeterministicEnv::new(),
            SchedulerPolicy::new(capacity, CausalFifoRanker),
            ContextStore::new(),
        );
        let mut store_faults = 0usize;
        assert_eq!(
            drive_process_control_session(
                &mut coord,
                &clock,
                &state_ref,
                capacity,
                0,
                &mut store_faults,
            ),
            Err(SimError::TickBudgetExceeded { limit: 0 })
        );
    }
}

mod run_setsid_containment_chaos {
    use super::*;

    #[test]
    fn verifies_full_containment_and_process_group_only_setsid_boundaries() {
        let expected: Vec<String> =
            EXPECTED_PROCESS_CONTROL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

        let full = run_setsid_containment_chaos(
            1,
            ContainmentTier::FullContainment,
            FaultProfile::clean(),
        );
        assert!(full.is_ok(), "unexpected full-containment error: {full:?}");
        if let Ok(rep) = full {
            assert_eq!(rep.containment_tier, ContainmentTier::FullContainment);
            assert_eq!(rep.final_context_items, expected);
            assert_eq!(rep.spawn_count, 8);
            assert_eq!(rep.full_containment_kills, 4);
            assert_eq!(rep.surviving_escaped_descendants, 0);
            assert_eq!(rep.cancelled_jobs, 2);
            assert_eq!(rep.failed_jobs, 2);
            assert_eq!(rep.escapee_witness_basis, TerminationProofBasis::CgroupV2Empty);
            assert_eq!(rep.escapee_witness_tier, ContainmentTier::FullContainment);
            assert_eq!(rep.escapee_witness_status, SessionEscapeStatus::Contained);
            assert_eq!(rep.same_group_witness_status, SessionEscapeStatus::Contained);
            assert_eq!(rep.completed_output_tier, ContainmentTier::FullContainment);
            assert_eq!(rep.cgroup_kill_writes, 1);
            assert_eq!(rep.cgroup_procs_after_kill, Some(CgroupProcsState::Empty));
            assert_eq!(rep.cgroup_live_pids_after_kill, 0);
            assert_eq!(rep.cgroup_leaf_count_after_cleanup, 0);
            assert_eq!(rep.confluence_trials_passed, 8);
        }

        let pg = run_setsid_containment_chaos(
            1,
            ContainmentTier::ProcessGroupOnly,
            FaultProfile::clean(),
        );
        assert!(pg.is_ok(), "unexpected process-group-only error: {pg:?}");
        if let Ok(rep) = pg {
            assert_eq!(rep.containment_tier, ContainmentTier::ProcessGroupOnly);
            assert_eq!(rep.final_context_items, expected);
            assert_eq!(rep.spawn_count, 8);
            assert_eq!(rep.full_containment_kills, 0);
            assert_eq!(rep.surviving_escaped_descendants, 4);
            assert_eq!(rep.cancelled_jobs, 2);
            assert_eq!(rep.failed_jobs, 2);
            assert_eq!(rep.escapee_witness_basis, TerminationProofBasis::LeaderAndGroupReaped);
            assert_eq!(rep.escapee_witness_tier, ContainmentTier::ProcessGroupOnly);
            assert_eq!(rep.escapee_witness_status, SessionEscapeStatus::EscapeDetected);
            assert_eq!(
                rep.same_group_witness_status,
                SessionEscapeStatus::UnverifiedProcessGroupOnly
            );
            assert_eq!(rep.completed_output_tier, ContainmentTier::ProcessGroupOnly);
            assert_eq!(rep.cgroup_kill_writes, 0);
            assert_eq!(rep.cgroup_procs_after_kill, None);
            assert_eq!(rep.cgroup_live_pids_after_kill, 0);
            assert_eq!(rep.cgroup_leaf_count_after_cleanup, 0);
            assert_eq!(rep.confluence_trials_passed, 8);
        }

        assert!(!super::super::is_stdin_writer_failure(&Err(
            symbiote_adapter_cli::ProcessFailure::Terminal(
                symbiote_adapter_cli::ProcessError::IoFailed("other io error".to_owned()),
            ),
        )));
    }
}

mod run_clock_deadline_and_stop_contract_track {
    use super::super::run_clock_deadline_and_stop_contract_track;

    #[test]
    fn enforces_sim_clock_deadline_stop_ownership_working_dir_and_secret_echo() {
        for seed in 1u64..=6 {
            let rep = run_clock_deadline_and_stop_contract_track(seed);
            assert!(rep.is_ok(), "clock deadline seed {seed} failed: {rep:?}");
            if let Ok(r) = rep {
                assert!(r.no_early_timeout_verified);
                assert!(r.ownership_held_until_stop_verified);
                assert_eq!(r.timed_out_count, 1);
                assert_eq!(r.working_dir_contracts_verified, 1);
            }
        }
    }
}

#[test]
fn staging_port_sends_and_records_the_guidance() {
    use std::sync::Arc;

    use symbiote_adapter_cli::{
        CliProviderConfig, CliTimeoutSecs, ConcurrentCliWorkerPort, StdProcessRunner,
    };
    use symbiote_runtime::{ProducerProvenance, WorkerPort as _};

    use crate::guidance::{hint, job};
    use crate::ports::{SimClock, SimProcessControlPort};
    use crate::rng::SimRng;

    let clock = Arc::new(SimClock::new());
    let runner = StdProcessRunner::with_clock_control_and_timeout(
        Arc::clone(&clock),
        SimProcessControlPort::new(),
        CliTimeoutSecs::const_new::<1>(),
    );
    let worker =
        ConcurrentCliWorkerPort::with_clock(CliProviderConfig::codex(), runner, clock, Vec::new());
    let mut port = super::ProcessControlStagingPort::new(
        worker,
        SimRng::from_u64(1),
        super::StagingMode::StandardFaults,
    );
    let checked = hint("keep the public API").map(|entry| {
        let guidance = [entry];

        let provenance = port.steered_producer_provenance(&job(), &guidance);
        assert!(port.dispatch_with_guidance(job(), &guidance).is_ok());
        for _ in 0..4 {
            let _report = port.poll_report();
        }

        let specs = port.0.borrow().worker.spawner().control().recorded_specs();
        let sent = specs.first().map_or_default(|spec| spec.stdin.as_str().to_owned());
        assert!(sent.contains("keep the public API"), "{sent:?}");
        assert!(matches!(
            provenance,
            ProducerProvenance::Recorded(recorded) if recorded.prompt() == sent.as_bytes()
        ));

        let plain_job = symbiote_runtime::DispatchedJob {
            job_id: symbiote_kernel::JobId::const_new::<2>(),
            ..job()
        };
        let plain_provenance = port.producer_provenance(&plain_job);
        assert!(port.dispatch(plain_job).is_ok());
        for _ in 0..4 {
            let _report = port.poll_report();
        }
        let specs = port.0.borrow().worker.spawner().control().recorded_specs();
        let plain_sent = specs.get(1).map_or_default(|spec| spec.stdin.as_str().to_owned());
        assert!(!plain_sent.contains("keep the public API"), "{plain_sent:?}");
        assert!(matches!(
            plain_provenance,
            ProducerProvenance::Recorded(recorded) if recorded.prompt() == plain_sent.as_bytes()
        ));
    });
    assert_eq!(checked, Some(()));
}

mod run_port_lifecycle_and_orphan_drain_track {
    use super::super::run_port_lifecycle_and_orphan_drain_track;

    #[test]
    fn drains_orphans_under_virtual_time_and_verifies_redaction_and_deadline_crash() {
        for seed in 1u64..=6 {
            let rep = run_port_lifecycle_and_orphan_drain_track(seed);
            assert!(rep.is_ok(), "port lifecycle seed {seed} failed: {rep:?}");
            if let Ok(r) = rep {
                assert!(r.orphan_drain_waits > 0);
                assert!(r.orphan_drain_virtual_ms >= 10_000);
                assert!(r.exhausted_backoff_orphan_drained);
                assert!(r.redaction_contracts_verified);
                assert!(r.durable_deadline_crash_verified);
            }
        }
    }

    #[test]
    fn extract_unconfirmed_stop_handle_returns_none_for_ok_and_terminal_failures() {
        use symbiote_adapter_cli::{ProcessError, ProcessFailure};

        assert!(super::super::extract_unconfirmed_stop_handle(Ok(None)).is_none());
        assert!(
            super::super::extract_unconfirmed_stop_handle(Err(ProcessFailure::Terminal(
                ProcessError::IoFailed("boom".to_owned()),
            )))
            .is_none()
        );
    }
}
