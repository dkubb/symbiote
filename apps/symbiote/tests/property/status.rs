use proptest::prelude::*;

use super::{
    CancelRequestState, ContextLogTailHealth, ContextRecoveryStatus, ProvenanceLogTailHealth,
    StatusDisposition,
};

mod status_closed_sets {
    use super::*;

    proptest! {
        #[test]
        fn disposition_and_recovery_closed_sets_round_trip(
            disp_idx in 0usize..7,
            cancel_idx in 0usize..2,
            ctx_idx in 0usize..2,
            tail_idx in 0usize..4,
            prov_tail_idx in 0usize..3,
        ) {
            let disp = StatusDisposition::members()[disp_idx];
            prop_assert_eq!(StatusDisposition::parse(disp.as_str()), Ok(disp));
            let cancel = CancelRequestState::members()[cancel_idx];
            prop_assert_eq!(CancelRequestState::parse(cancel.as_str()), Ok(cancel));
            let ctx = ContextRecoveryStatus::members()[ctx_idx];
            prop_assert_eq!(ContextRecoveryStatus::parse(ctx.as_str()), Ok(ctx));
            let tail = ContextLogTailHealth::members()[tail_idx];
            prop_assert_eq!(ContextLogTailHealth::parse(tail.as_str()), Ok(tail));
            let prov_tail = ProvenanceLogTailHealth::members()[prov_tail_idx];
            prop_assert_eq!(ProvenanceLogTailHealth::parse(prov_tail.as_str()), Ok(prov_tail));
        }
    }
}

mod inspect_session_status {
    use symbiote_atlas::InMemoryPatternCatalog;
    use symbiote_context::Context;
    use symbiote_kernel::{FailureKind, JobId, SessionId};
    use symbiote_petri::GuardTag;
    use symbiote_runtime::{Coordinator, DeterministicEnv, SessionPersistence, WorkerReport};
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::super::inspect_session_status;
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn classifies_live_crashed_and_terminal_sessions_accurately(
            session_raw in 1u64..=16,
            scenario in 0u8..=5,
            drop_writer in any::<bool>(),
            goal_item in "[a-z]{1,8}",
        ) {
            let Some(session_id) = SessionId::try_from_u64(session_raw) else {
                return Err(TestCaseError::fail("invalid SessionId"));
            };
            let Ok(tmp) = super::super::tests::TempStatusDir::new("prop-status") else {
                return Err(TestCaseError::fail("failed to create TempStatusDir"));
            };
            let Some(state_dir) = tmp.state_dir() else {
                return Err(TestCaseError::fail("failed to construct StateDirPath"));
            };
            let Ok(persistence) = SessionPersistence::open(state_dir.as_str()) else {
                return Err(TestCaseError::fail("failed to open SessionPersistence"));
            };
            let Ok((store, ctx_log, ctxs)) = persistence.open_session_logs::<String>() else {
                return Err(TestCaseError::fail("failed to open session logs"));
            };
            let Ok(init_ctx) = Context::try_new(vec![goal_item.clone()]) else {
                return Err(TestCaseError::fail("failed to construct initial Context"));
            };
            let guard = if scenario == 5 { Some(GuardTag::const_new::<2>()) } else { None };
            let Some(wf) = super::super::tests::one_step_workflow(guard) else {
                return Err(TestCaseError::fail("failed to construct one-step workflow"));
            };

            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::<symbiote_kernel::CapabilityId, GuardTag>::new(),
                super::super::tests::ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            );
            prop_assert!(coord.start_session(session_id, wf, init_ctx, tag).is_ok());

            if scenario != 5 {
                prop_assert!(coord.tick().is_ok());
                prop_assert!(coord.tick().is_ok());
                prop_assert!(coord.tick().is_ok());
            }
            match scenario {
                1 => prop_assert!(coord.mark_in_doubt(j1).is_ok()),
                2 => {
                    let cancel_res = coord.request_cancel(j1);
                    prop_assert!(cancel_res.is_ok());
                    if let Ok(accepted) = cancel_res {
                        coord.worker_mut().reports.push_back(WorkerReport::CancelAcknowledged {
                            job: j1,
                            cancel_event: accepted.id(),
                        });
                    }
                    prop_assert!(coord.tick().is_ok());
                }
                3 => {
                    coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["done".to_owned()],
                        expansion: None,
                    });
                    prop_assert!(coord.tick().is_ok());
                }
                4 => {
                    coord.worker_mut().reports.push_back(WorkerReport::Failed {
                        job: j1,
                        reason: FailureKind::CapabilityError,
                    });
                    prop_assert!(coord.tick().is_ok());
                }
                _ => {}
            }
            #[cfg(windows)]
            let drop_writer = {
                let _ = drop_writer;
                true
            };
            let holder = if drop_writer {
                drop(coord);
                None
            } else {
                Some(coord)
            };

            let Ok(summary) = inspect_session_status(&state_dir) else {
                return Err(TestCaseError::fail("inspect_session_status failed"));
            };
            let expected = match scenario {
                0 if drop_writer => StatusDisposition::InDoubt,
                0 | 2 => StatusDisposition::Active,
                1 => StatusDisposition::InDoubt,
                3 => StatusDisposition::Completed,
                4 => StatusDisposition::Idle,
                _ => StatusDisposition::Stuck,
            };
            prop_assert_eq!(summary.session_id, Some(session_id));
            prop_assert_eq!(summary.disposition, expected);
            prop_assert_eq!(summary.context_status, ContextRecoveryStatus::Verified);
            if scenario == 3 {
                prop_assert_eq!(
                    summary.final_context.as_ref().map(Context::items),
                    Some(&[goal_item, "done".to_owned()][..])
                );
            } else {
                prop_assert_eq!(summary.final_context, None);
            }
            drop(holder);
        }

        #[test]
        fn classifies_two_in_doubt_plus_one_created_by_persisted_capacity(
            cap in 1usize..=6,
        ) {
            let Ok(tmp) = super::super::tests::TempStatusDir::new("prop-cap-status") else {
                return Err(TestCaseError::fail("failed to create TempStatusDir"));
            };
            let Some(state_dir) = tmp.state_dir() else {
                return Err(TestCaseError::fail("failed to construct StateDirPath"));
            };
            if super::super::tests::build_two_in_doubt_one_created_session(&state_dir)
                .is_none()
            {
                return Err(TestCaseError::fail("failed to seed session"));
            }
            let json = format!(r#"{{"filter":"runnable","capacity":{cap},"bindings":[]}}"#);
            prop_assert!(
                std::fs::write(
                    std::path::Path::new(state_dir.as_str()).join("plan_bindings.json"),
                    json,
                )
                .is_ok()
            );
            let Ok(summary) = inspect_session_status(&state_dir) else {
                return Err(TestCaseError::fail("inspect_session_status failed"));
            };
            let expected = if cap > 2 {
                StatusDisposition::Active
            } else {
                StatusDisposition::InDoubt
            };
            prop_assert_eq!(summary.disposition, expected);
        }

        #[test]
        fn never_reports_active_when_context_log_is_missing_or_truncated(
            mode in 0u8..=2,
        ) {
            let Ok(tmp) = super::super::tests::TempStatusDir::new("prop-corrupt-ctx") else {
                return Err(TestCaseError::fail("failed to create TempStatusDir"));
            };
            let Some(state_dir) = tmp.state_dir() else {
                return Err(TestCaseError::fail("failed to construct StateDirPath"));
            };
            let Ok(persistence) = SessionPersistence::open(state_dir.as_str()) else {
                return Err(TestCaseError::fail("failed to open SessionPersistence"));
            };
            let Ok((store, ctx_log, ctxs)) = persistence.open_session_logs::<String>() else {
                return Err(TestCaseError::fail("failed to open session logs"));
            };
            let Some(wf) = super::super::tests::one_step_workflow(None) else {
                return Err(TestCaseError::fail("failed to build workflow"));
            };
            let Ok(init_ctx) = Context::try_new(vec!["goal".to_owned()]) else {
                return Err(TestCaseError::fail("failed to build context"));
            };
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::<symbiote_kernel::CapabilityId, GuardTag>::new(),
                super::super::tests::ScriptedStatusWorker::new(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            );
            prop_assert!(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        init_ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            drop(coord);

            let ctx_path = persistence.context_log_path();
            let Ok(raw) = std::fs::read_to_string(&ctx_path) else {
                return Err(TestCaseError::fail("failed to read contexts.jsonl"));
            };
            match mode {
                0 => prop_assert!(std::fs::remove_file(&ctx_path).is_ok()),
                1 => prop_assert!(std::fs::write(&ctx_path, "").is_ok()),
                _ => prop_assert!(std::fs::write(&ctx_path, &raw[..raw.len() / 2]).is_ok()),
            }
            let Ok(summary) = inspect_session_status(&state_dir) else {
                return Err(TestCaseError::fail("inspect_session_status failed"));
            };
            prop_assert_eq!(summary.disposition, StatusDisposition::Corrupt);
            prop_assert_eq!(summary.context_status, ContextRecoveryStatus::Unavailable);
            let expected_tail = match mode {
                0 => ContextLogTailHealth::Missing,
                1 => ContextLogTailHealth::Clean,
                _ => ContextLogTailHealth::TornTrailingLine,
            };
            prop_assert_eq!(summary.context_log_tail_health, expected_tail);
        }

        #[test]
        fn missing_or_tampered_leaf_artifact_never_resolves_or_reports_active(
            damage_prompt in any::<bool>(),
            tamper_instead_of_delete in any::<bool>(),
            instruction_body in "[a-z0-9 ]{1,32}",
            prompt_body in "[a-z0-9 ]{1,32}",
        ) {
            use symbiote_runtime::{
                ArtifactStatus, ProducerProvenance, ProviderName, RecordedProducer,
            };

            struct RecordingWorker {
                recorded: RecordedProducer,
            }

            impl symbiote_runtime::WorkerPort<String> for RecordingWorker {
                fn dispatch(
                    &mut self,
                    _job: symbiote_runtime::DispatchedJob<String>,
                ) -> Result<(), symbiote_runtime::WorkerError> {
                    Ok(())
                }

                fn poll_report(&mut self) -> Option<WorkerReport<String>> {
                    None
                }

                fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
                    None
                }

                fn poll_sequenced_report(
                    &mut self,
                ) -> Option<symbiote_runtime::SequencedWorkerReport<String>> {
                    None
                }

                fn acknowledge_report(&mut self, _job: JobId) {}

                fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
                    None
                }

                fn unacknowledged_report_seq(&self) -> Option<symbiote_runtime::JobReportSeq> {
                    None
                }

                fn job_ownership(&self, _job: JobId) -> symbiote_runtime::WorkerJobOwnership {
                    symbiote_runtime::WorkerJobOwnership::Unknown
                }

                fn next_job_deadline(
                    &self,
                    _target: symbiote_runtime::JobDeadlineTarget,
                ) -> Option<symbiote_kernel::EpochMillis> {
                    None
                }

                fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
                    None
                }

                fn session_binding(&self) -> Option<symbiote_runtime::SessionBinding> {
                    None
                }

                fn retention_state(&self) -> symbiote_runtime::WorkerRetentionState {
                    symbiote_runtime::WorkerRetentionState::Clean
                }

                fn verify_session_binding(
                    &self,
                    expected: symbiote_runtime::SessionBinding,
                ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                    symbiote_runtime::verify_worker_session_binding(
                        self.session_binding(),
                        self.retention_state(),
                        expected,
                    )
                }

                fn bind_session(
                    &mut self,
                    _binding: symbiote_runtime::SessionBinding,
                ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                    Ok(())
                }

                fn session_initial_context(&self) -> Option<&symbiote_runtime::Context<String>> {
                    None
                }

                fn verify_session_binding_with_context(
                    &self,
                    expected: symbiote_runtime::SessionBinding,
                    _expected_initial_context: &symbiote_runtime::Context<String>,
                ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                    self.verify_session_binding(expected)
                }

                fn bind_session_with_context(
                    &mut self,
                    binding: symbiote_runtime::SessionBinding,
                    _initial_context: &symbiote_runtime::Context<String>,
                ) -> Result<(), symbiote_runtime::WorkerSessionError> {
                    self.bind_session(binding)
                }

                fn restore_job_report_cursor(
                    &mut self,
                    _job: JobId,
                    _cursor: symbiote_runtime::JobReportCursor,
                ) {
                }

                fn deliver_steering_guidance(
                    &mut self,
                    _job: JobId,
                    _guidance: &[symbiote_runtime::SteeringGuidance],
                ) {
                }

                fn send_cancel(&mut self, _job: JobId, _signal: symbiote_runtime::CancelSignal) {}

                fn producer_provenance(
                    &self,
                    _job: &symbiote_runtime::DispatchedJob<String>,
                ) -> ProducerProvenance {
                    ProducerProvenance::Recorded(self.recorded.clone())
                }
            }

            let Ok(tmp) = super::super::tests::TempStatusDir::new("prop-leaf-integrity") else {
                return Err(TestCaseError::fail("failed to create TempStatusDir"));
            };
            let Some(state_dir) = tmp.state_dir() else {
                return Err(TestCaseError::fail("failed to construct StateDirPath"));
            };
            let Ok(persistence) = SessionPersistence::open(state_dir.as_str()) else {
                return Err(TestCaseError::fail("failed to open SessionPersistence"));
            };
            let Ok((store, ctx_log, ctxs)) = persistence.open_session_logs::<String>() else {
                return Err(TestCaseError::fail("failed to open session logs"));
            };
            let Ok(artifacts) = persistence.open_artifact_store() else {
                return Err(TestCaseError::fail("failed to open FileArtifactStore"));
            };
            let Ok(provider) = ProviderName::try_new("codex".to_owned()) else {
                return Err(TestCaseError::fail("invalid provider"));
            };
            let recorded = RecordedProducer::new(
                provider,
                None,
                Some(instruction_body.into_bytes()),
                prompt_body.into_bytes(),
            );
            let Ok(expected_desc) = recorded.to_descriptor() else {
                return Err(TestCaseError::fail("failed to derive descriptor"));
            };
            let Some(wf) = super::super::tests::one_step_workflow(None) else {
                return Err(TestCaseError::fail("failed to build workflow"));
            };
            let Ok(init_ctx) = Context::try_new(vec!["goal".to_owned()]) else {
                return Err(TestCaseError::fail("failed to build context"));
            };
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::<symbiote_kernel::CapabilityId, GuardTag>::new(),
                RecordingWorker { recorded },
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            )
            .with_artifact_store(artifacts);
            prop_assert!(
                coord
                    .start_session(
                        SessionId::const_new::<1>(),
                        wf,
                        init_ctx,
                        GuardTag::const_new::<1>(),
                    )
                    .is_ok()
            );
            prop_assert!(coord.tick().is_ok());
            prop_assert!(coord.tick().is_ok());
            drop(coord);

            let leaf_digest = if damage_prompt {
                expected_desc.prompt_digest()
            } else {
                expected_desc.instruction_digest()
            };
            let Some(leaf_digest) = leaf_digest else {
                return Err(TestCaseError::fail("missing leaf digest"));
            };
            let leaf_path = persistence.artifacts_dir().join(leaf_digest.as_str());
            if tamper_instead_of_delete {
                prop_assert!(std::fs::write(&leaf_path, b"corrupted-leaf-payload!").is_ok());
            } else {
                prop_assert!(std::fs::remove_file(&leaf_path).is_ok());
            }

            let Ok(summary) = inspect_session_status(&state_dir) else {
                return Err(TestCaseError::fail("inspect_session_status failed"));
            };
            prop_assert_eq!(summary.disposition, StatusDisposition::Corrupt);
            let expected_status = if tamper_instead_of_delete {
                ArtifactStatus::Invalid
            } else {
                ArtifactStatus::DurablyMissing
            };
            let matches_unavailable = matches!(
                &summary.jobs[0].producer,
                super::super::JobProducerProvenance::Unavailable { status, .. }
                    if *status == expected_status
            );
            prop_assert!(matches_unavailable);
        }
    }
}

mod session_record_list {
    use proptest::prelude::*;
    use symbiote_context::ContextId;
    use symbiote_event_log::EventId;
    use symbiote_kernel::{
        CoordinatorSteeringState, SessionId, SessionLateNotificationCount, SessionRecord,
        SessionStatus,
    };

    use super::super::SessionRecordList;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn preserves_exact_entries_for_bounded_counts(count in 0usize..=8) {
                let checked = (|| -> Option<()> {
                    let mut items = Vec::with_capacity(count);
                    for idx in 1..=count {
                        let raw = u64::try_from(idx).ok()?;
                        items.push(SessionRecord {
                            session_id: SessionId::try_from_u64(raw)?,
                            status: SessionStatus::Active,
                            initial_context_id: ContextId::try_from_u64(raw)?,
                            head: ContextId::try_from_u64(raw)?,
                            run_salt: None,
                            start_event: EventId::try_new(1, raw).ok()?,
                            steering_state: CoordinatorSteeringState::Running,
                            late_notification_count: SessionLateNotificationCount::ZERO,
                        });
                    }
                    let list = SessionRecordList::try_new(items.clone()).ok()?;
                    assert_eq!(list.as_slice(), items.as_slice());
                    assert_eq!(&*list, items.as_slice());
                    Some(())
                })();
                prop_assert_eq!(checked, Some(()));
            }
        }
    }

    mod as_slice {
        use super::*;

        proptest! {
            #[test]
            fn matches_deref_slice_len(count in 0usize..=4) {
                let checked = (|| -> Option<()> {
                    let mut items = Vec::with_capacity(count);
                    for idx in 1..=count {
                        let raw = u64::try_from(idx).ok()?;
                        items.push(SessionRecord {
                            session_id: SessionId::try_from_u64(raw)?,
                            status: SessionStatus::Completed,
                            initial_context_id: ContextId::try_from_u64(raw)?,
                            head: ContextId::try_from_u64(raw)?,
                            run_salt: None,
                            start_event: EventId::try_new(1, raw).ok()?,
                            steering_state: CoordinatorSteeringState::Running,
                            late_notification_count: SessionLateNotificationCount::ZERO,
                        });
                    }
                    let list = SessionRecordList::try_new(items).ok()?;
                    assert_eq!(list.as_slice().len(), count);
                    Some(())
                })();
                prop_assert_eq!(checked, Some(()));
            }
        }
    }
}
