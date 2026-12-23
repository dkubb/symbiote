use symbiote_context::{Context, ContextStore, EXPECTED_MAX_CONTEXT_TOTAL_BYTES};
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_kernel::{CapabilityId, Command, ExecutionState, SessionId};
use symbiote_petri::{
    EXPECTED_MAX_OUTPUT_PLACES, GuardTag, InputPort, MAX_OUTPUT_PLACES, PetriNet, PlaceId,
    Transition, TransitionId, WorkflowNet,
};

use super::{
    BoundedResourceKind, NoopSoftLimitObserver, RecordingSoftLimitObserver, SoftLimitCrossing,
    SoftLimitObserver, observe_custom_soft_limit, observe_execution_soft_limits,
    observe_resource_soft_limit,
};

mod bounded_resource_kind {
    use super::*;

    #[test]
    fn exposes_ordered_1x_and_2x_bounds_and_round_trips_closed_set() {
        assert_eq!(
            BoundedResourceKind::members(),
            &[
                BoundedResourceKind::AcceptedEvents,
                BoundedResourceKind::RejectedEvents,
                BoundedResourceKind::ContextTotalBytes,
                BoundedResourceKind::ContextStoreEntries,
                BoundedResourceKind::TransitionOutputs,
                BoundedResourceKind::UnconfirmedRuns,
                BoundedResourceKind::StoredRefusalsOfJob,
            ]
        );
        for &kind in BoundedResourceKind::members() {
            assert!(kind.expected_worst_case() > 0);
            assert!(kind.expected_worst_case() < kind.hard_ceiling());
            assert_eq!(BoundedResourceKind::parse(kind.as_str()), Ok(kind));
            assert_eq!(kind.to_string(), kind.as_str());
            #[cfg(feature = "serde")]
            {
                let encoded = serde_json::to_string(&kind);
                assert!(encoded.is_ok());
                if let Ok(json_str) = encoded {
                    assert_eq!(
                        serde_json::from_str::<BoundedResourceKind>(&json_str).ok(),
                        Some(kind)
                    );
                }
            }
        }
        assert!(BoundedResourceKind::parse("unknown_resource").is_err());
        #[cfg(feature = "serde")]
        {
            assert!(serde_json::from_str::<BoundedResourceKind>("\"unknown_resource\"").is_err());
            assert!(serde_json::from_str::<BoundedResourceKind>("123").is_err());
        }
    }
}

mod soft_limit_crossing {
    use super::*;

    #[test]
    fn accepts_only_strictly_above_soft_limit_and_within_hard_ceiling() {
        for &kind in BoundedResourceKind::members() {
            let soft = kind.expected_worst_case();
            let hard = kind.hard_ceiling();
            assert_eq!(SoftLimitCrossing::check(kind, 0), None);
            assert_eq!(SoftLimitCrossing::check(kind, soft), None);
            let crossing = SoftLimitCrossing::check(kind, soft + 1);
            assert!(crossing.is_some());
            if let Some(crossing) = crossing {
                assert_eq!(crossing.resource(), kind);
                assert_eq!(crossing.observed(), soft + 1);
                assert_eq!(crossing.soft_limit(), soft);
                assert_eq!(crossing.hard_limit(), hard);
                assert!(crossing.to_string().contains(kind.as_str()));
            }
            assert!(SoftLimitCrossing::check(kind, hard).is_some());
            assert_eq!(SoftLimitCrossing::check(kind, hard + 1), None);
        }
    }
}

mod recording_soft_limit_observer {
    use super::*;

    #[test]
    fn records_highest_observed_crossing_per_resource_and_noop_ignores() {
        let mut noop = NoopSoftLimitObserver;
        observe_resource_soft_limit(
            &mut noop,
            BoundedResourceKind::TransitionOutputs,
            EXPECTED_MAX_OUTPUT_PLACES + 1,
        );

        let mut observer = RecordingSoftLimitObserver::new();
        assert!(observer.is_empty());
        assert_eq!(observer.len(), 0);
        assert_eq!(observer.get(BoundedResourceKind::TransitionOutputs), None);

        // At 1x soft limit -> no crossing.
        observe_resource_soft_limit(
            &mut observer,
            BoundedResourceKind::TransitionOutputs,
            EXPECTED_MAX_OUTPUT_PLACES,
        );
        assert!(observer.is_empty());

        // Above 1x soft limit -> recorded, then updated only when strictly higher.
        observe_resource_soft_limit(
            &mut observer,
            BoundedResourceKind::TransitionOutputs,
            EXPECTED_MAX_OUTPUT_PLACES + 2,
        );
        observe_resource_soft_limit(
            &mut observer,
            BoundedResourceKind::TransitionOutputs,
            EXPECTED_MAX_OUTPUT_PLACES + 1,
        );
        assert_eq!(
            observer.get(BoundedResourceKind::TransitionOutputs).map(SoftLimitCrossing::observed),
            Some(u32::try_from(EXPECTED_MAX_OUTPUT_PLACES + 2).unwrap_or(0))
        );
        observe_resource_soft_limit(
            &mut observer,
            BoundedResourceKind::TransitionOutputs,
            MAX_OUTPUT_PLACES,
        );
        assert_eq!(
            observer.get(BoundedResourceKind::TransitionOutputs).map(SoftLimitCrossing::observed),
            Some(u32::try_from(MAX_OUTPUT_PLACES).unwrap_or(0))
        );
        assert_eq!(observer.len(), 1);
        assert_eq!(observer.crossings().len(), 1);

        // Custom limit edge case: hard_limit == 1 -> soft_limit == 0 -> skipped.
        observe_custom_soft_limit(&mut observer, BoundedResourceKind::AcceptedEvents, 1, 1);
        assert_eq!(observer.get(BoundedResourceKind::AcceptedEvents), None);

        // Direct trait call check.
        if let Some(crossing) = SoftLimitCrossing::check(
            BoundedResourceKind::ContextTotalBytes,
            u32::try_from(EXPECTED_MAX_CONTEXT_TOTAL_BYTES + 1).unwrap_or(0),
        ) {
            observer.observe_soft_limit(crossing);
        }
        assert_eq!(observer.len(), 2);
    }
}

mod observe_execution_soft_limits {
    use super::*;

    #[test]
    fn detects_accepted_rejected_context_and_transition_output_soft_limit_crossings() {
        let checked = (|| -> Option<()> {
            // Build a WorkflowNet with one transition declaring 33 outputs (> 1x = 32, <= 2x = 64).
            let p_entry = PlaceId::const_new::<1>();
            let p_exit = PlaceId::const_new::<2>();
            let outputs = vec![p_exit; EXPECTED_MAX_OUTPUT_PLACES + 1];
            let tr = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p_entry, None::<GuardTag>)],
                outputs,
                CapabilityId::const_new::<1>(),
            )
            .ok()?;
            let net = PetriNet::try_new(vec![p_entry, p_exit], vec![tr]).ok()?;
            let wf = WorkflowNet::try_new(net, p_entry, p_exit, vec![]).ok()?;

            let mut contexts = ContextStore::<String>::new();
            let big_ctx =
                Context::try_new(vec!["x".repeat(EXPECTED_MAX_CONTEXT_TOTAL_BYTES + 1)]).ok()?;
            let init_id = contexts.intern(big_ctx).ok()?;

            let small_cap = EventCapacity::const_new::<2>();
            let mut state = ExecutionState::with_max_events(small_cap);
            let e1 = EventId::try_new(1, 1).ok()?;
            let e2 = EventId::try_new(1, 2).ok()?;
            let e3 = EventId::try_new(1, 3).ok()?;
            let e4 = EventId::try_new(1, 4).ok()?;

            // 2 accepted events against custom cap 2 (soft limit = 1) crosses AcceptedEvents.
            drop(
                state
                    .apply(symbiote_event_log::Proposal::new(
                        e1,
                        Command::StartSession {
                            session: SessionId::const_new::<1>(),
                            workflow: wf,
                            initial_context_id: init_id,
                            entry_outcome: GuardTag::const_new::<1>(),
                            run_salt: None,
                        },
                    ))
                    .ok()?,
            );
            drop(
                state
                    .apply(symbiote_event_log::Proposal::new(
                        e2,
                        Command::CreateJob {
                            job: symbiote_kernel::JobId::const_new::<1>(),
                            scope: symbiote_kernel::ROOT_SCOPE_ID,
                            transition: TransitionId::const_new::<1>(),
                            selected_indices: vec![0],
                        },
                    ))
                    .ok()?,
            );
            // 2 rejected events against custom cap 2 (soft limit = 1) crosses RejectedEvents.
            drop(state.apply(symbiote_event_log::Proposal::new(
                e3,
                Command::MarkRunning { job: symbiote_kernel::JobId::const_new::<99>() },
            )));
            drop(state.apply(symbiote_event_log::Proposal::new(
                e4,
                Command::MarkRunning { job: symbiote_kernel::JobId::const_new::<99>() },
            )));

            let mut observer = RecordingSoftLimitObserver::new();
            observe_execution_soft_limits(
                &mut observer,
                state.view(),
                32_770,
                contexts.max_payload_bytes(),
            );
            assert_eq!(observer.len(), 5);
            assert!(observer.get(BoundedResourceKind::AcceptedEvents).is_some());
            assert!(observer.get(BoundedResourceKind::RejectedEvents).is_some());
            assert!(observer.get(BoundedResourceKind::ContextTotalBytes).is_some());
            assert!(observer.get(BoundedResourceKind::ContextStoreEntries).is_some());
            assert!(observer.get(BoundedResourceKind::TransitionOutputs).is_some());

            // Verify Coordinator::observe_soft_limits delegates cleanly.
            let coord = crate::Coordinator::new(
                crate::InMemoryEventLogStore::new(),
                symbiote_atlas::InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                symbiote_runtime_dummy_worker(),
                crate::DeterministicEnv::new(),
                symbiote_scheduler::SchedulerPolicy::new(
                    symbiote_scheduler::Capacity::const_new::<1>(),
                    symbiote_scheduler::CausalFifoRanker,
                ),
                contexts,
            );
            let mut coord_obs = RecordingSoftLimitObserver::new();
            coord.observe_soft_limits(&mut coord_obs);
            assert!(coord_obs.get(BoundedResourceKind::ContextTotalBytes).is_some());
            drop(coord);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    struct IdleTestWorker;

    impl crate::WorkerPort<String> for IdleTestWorker {
        fn dispatch(
            &mut self,
            _job: crate::DispatchedJob<String>,
        ) -> Result<(), crate::WorkerError> {
            Ok(())
        }

        fn send_cancel(&mut self, _job: symbiote_kernel::JobId, _signal: crate::CancelSignal) {}

        fn poll_report(&mut self) -> Option<crate::WorkerReport<String>> {
            None
        }

        fn poll_durable_report(&mut self) -> Option<crate::WorkerReport<String>> {
            None
        }

        fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<String>> {
            None
        }

        fn acknowledge_report(&mut self, _job: symbiote_kernel::JobId) {}

        fn unacknowledged_report(&self) -> Option<crate::WorkerReport<String>> {
            None
        }

        fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
            None
        }

        fn job_ownership(&self, _job: symbiote_kernel::JobId) -> crate::WorkerJobOwnership {
            crate::WorkerJobOwnership::Unknown
        }

        fn next_job_deadline(
            &self,
            _target: crate::JobDeadlineTarget,
        ) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn producer_provenance(
            &self,
            _job: &crate::DispatchedJob<String>,
        ) -> crate::ProducerProvenance {
            crate::ProducerProvenance::Synthetic
        }

        fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
            None
        }

        fn session_binding(&self) -> Option<crate::SessionBinding> {
            None
        }

        fn retention_state(&self) -> crate::WorkerRetentionState {
            crate::WorkerRetentionState::Clean
        }

        fn verify_session_binding(
            &self,
            _expected: crate::SessionBinding,
        ) -> Result<(), crate::WorkerSessionError> {
            Ok(())
        }

        fn bind_session(
            &mut self,
            _binding: crate::SessionBinding,
        ) -> Result<(), crate::WorkerSessionError> {
            Ok(())
        }

        fn session_initial_context(&self) -> Option<&symbiote_context::Context<String>> {
            None
        }

        fn verify_session_binding_with_context(
            &self,
            _expected: crate::SessionBinding,
            _initial_context: &symbiote_context::Context<String>,
        ) -> Result<(), crate::WorkerSessionError> {
            Ok(())
        }

        fn bind_session_with_context(
            &mut self,
            _binding: crate::SessionBinding,
            _initial_context: &symbiote_context::Context<String>,
        ) -> Result<(), crate::WorkerSessionError> {
            Ok(())
        }

        fn restore_job_report_cursor(
            &mut self,
            _job: symbiote_kernel::JobId,
            _cursor: crate::JobReportCursor,
        ) {
        }

        fn deliver_steering_guidance(
            &mut self,
            _job: symbiote_kernel::JobId,
            _guidance: &[crate::SteeringGuidance],
        ) {
        }
    }

    fn symbiote_runtime_dummy_worker() -> IdleTestWorker {
        IdleTestWorker
    }
}
