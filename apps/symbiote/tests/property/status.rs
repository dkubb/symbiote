use proptest::prelude::*;

use super::{
    CancelRequestState, ContextLogTailHealth, ContextRecoveryStatus, EventLogTailHealth,
    ProvenanceLogTailHealth, StatusDisposition,
};

mod status_closed_sets {
    use super::*;

    proptest! {
        #[test]
        fn disposition_and_recovery_closed_sets_round_trip(
            disp_idx in 0usize..7,
            cancel_idx in 0usize..2,
            ctx_idx in 0usize..2,
            ev_tail_idx in 0usize..3,
            tail_idx in 0usize..4,
            prov_tail_idx in 0usize..3,
            torn in any::<bool>(),
        ) {
            let disp = StatusDisposition::members()[disp_idx];
            prop_assert_eq!(StatusDisposition::parse(disp.as_str()), Ok(disp));
            let cancel = CancelRequestState::members()[cancel_idx];
            prop_assert_eq!(CancelRequestState::parse(cancel.as_str()), Ok(cancel));
            let ctx = ContextRecoveryStatus::members()[ctx_idx];
            prop_assert_eq!(ContextRecoveryStatus::parse(ctx.as_str()), Ok(ctx));
            let ev_tail = EventLogTailHealth::members()[ev_tail_idx];
            prop_assert_eq!(EventLogTailHealth::parse(ev_tail.as_str()), Ok(ev_tail));
            let raw_tail = if torn {
                symbiote_runtime::LogTailHealth::TornTrailingLine
            } else {
                symbiote_runtime::LogTailHealth::Clean
            };
            let mapped = EventLogTailHealth::from(raw_tail);
            prop_assert_eq!(
                mapped,
                if torn { EventLogTailHealth::TornTrailingLine } else { EventLogTailHealth::Clean }
            );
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
                1 => StatusDisposition::InDoubt,
                3 => StatusDisposition::Completed,
                4 if drop_writer => StatusDisposition::Idle,
                0 | 2 | 4 => StatusDisposition::Active,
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

        #[test]
        fn fails_closed_on_missing_dir_and_corrupt_log_provenance_or_bindings(
            corrupt_kind in 0u8..4,
            junk in "[a-z0-9]{1,8}",
        ) {
            let Ok(tmp) = super::super::tests::TempStatusDir::new("prop-status-err") else {
                return Err(TestCaseError::fail("failed to create TempStatusDir"));
            };
            let Some(state_dir) = tmp.state_dir() else {
                return Err(TestCaseError::fail("failed to build StateDirPath"));
            };
            let Ok(persistence) = SessionPersistence::open(state_dir.as_str()) else {
                return Err(TestCaseError::fail("failed to open SessionPersistence"));
            };
            let Ok((store, ctx_log, _ctxs)) = persistence.open_session_logs::<String>() else {
                return Err(TestCaseError::fail("failed to open session logs"));
            };
            drop(store);
            drop(ctx_log);

            let dir = std::path::Path::new(state_dir.as_str());
            match corrupt_kind {
                0 => {
                    let missing = dir.join(format!("missing-{junk}"));
                    let Ok(missing_sd) =
                        crate::cli::StateDirPath::try_new(missing.to_string_lossy().into_owned())
                    else {
                        return Err(TestCaseError::fail("invalid missing StateDirPath"));
                    };
                    prop_assert!(inspect_session_status(&missing_sd).is_err());
                }
                1 => {
                    let bad = format!("{{{junk}\n");
                    let wrote = std::fs::write(dir.join("event_log.jsonl"), bad).is_ok();
                    prop_assert!(wrote);
                    prop_assert!(inspect_session_status(&state_dir).is_err());
                }
                2 => {
                    let bad = format!("{{{junk}\n");
                    let wrote = std::fs::write(dir.join("provenance.jsonl"), bad).is_ok();
                    prop_assert!(wrote);
                    prop_assert!(inspect_session_status(&state_dir).is_err());
                }
                _ => {
                    let bad = format!("{{{junk}");
                    let wrote = std::fs::write(dir.join("plan_bindings.json"), bad).is_ok();
                    prop_assert!(wrote);
                    prop_assert!(inspect_session_status(&state_dir).is_err());
                }
            }
        }

        #[test]
        fn propagates_store_artifact_plan_errors_and_surfaces_v3_vs_legacy_digest_status(
            goal_item in "[a-z]{3,10}",
            corrupt_kind in 0u8..=3,
        ) {
            let Ok(tmp) = super::super::tests::TempStatusDir::new("prop-status-err") else {
                return Err(TestCaseError::fail("temp dir"));
            };
            let Some(state_dir) = tmp.state_dir() else {
                return Err(TestCaseError::fail("state dir"));
            };
            let Ok(persistence) = SessionPersistence::open(state_dir.as_str()) else {
                return Err(TestCaseError::fail("open persistence"));
            };
            let Ok((store, ctx_log, ctxs)) = persistence.open_session_logs::<String>() else {
                return Err(TestCaseError::fail("open logs"));
            };
            let Some(wf) = super::super::tests::one_step_workflow(None) else {
                return Err(TestCaseError::fail("workflow"));
            };
            let Ok(init_ctx) = Context::try_new(vec![goal_item]) else {
                return Err(TestCaseError::fail("context"));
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

            let Ok(v3_summary) = inspect_session_status(&state_dir) else {
                return Err(TestCaseError::fail("v3 status"));
            };
            prop_assert_eq!(
                v3_summary.event_log_digest_status,
                symbiote_runtime::LogDigestStatus::Verified
            );
            prop_assert_eq!(
                v3_summary.context_log_digest_status,
                symbiote_runtime::LogDigestStatus::Verified
            );

            // Downgrade both logs to V2 -> LegacyUnchecked surfaced in status summary.
            let ev_path = persistence.event_log_path();
            let ctx_path = persistence.context_log_path();
            let (Ok(ev_raw), Ok(ctx_raw)) =
                (std::fs::read_to_string(&ev_path), std::fs::read_to_string(&ctx_path))
            else {
                return Err(TestCaseError::fail("read logs"));
            };
            let to_v2 = |raw: &str| -> String {
                let mut out = String::new();
                for line in raw.lines() {
                    if let Some(idx) = line.find(",\"line_digest\":\"") {
                        out.push_str(
                            &line[..idx].replace("\"format_version\":3", "\"format_version\":2"),
                        );
                        out.push_str("}\n");
                    }
                }
                out
            };
            prop_assert!(std::fs::write(&ev_path, to_v2(&ev_raw)).is_ok());
            prop_assert!(std::fs::write(&ctx_path, to_v2(&ctx_raw)).is_ok());
            let Ok(v2_summary) = inspect_session_status(&state_dir) else {
                return Err(TestCaseError::fail("v2 status"));
            };
            prop_assert_eq!(
                v2_summary.event_log_digest_status,
                symbiote_runtime::LogDigestStatus::LegacyUnchecked
            );
            prop_assert_eq!(
                v2_summary.context_log_digest_status,
                symbiote_runtime::LogDigestStatus::LegacyUnchecked
            );

            // Exercise all 4 early-return Err paths in inspect_session_status.
            match corrupt_kind {
                0 => {
                    let missing_path =
                        std::path::Path::new(state_dir.as_str()).join("missing-subdir");
                    if let Some(s) = missing_path.to_str()
                        && let Ok(missing_dir) = crate::cli::StateDirPath::try_new(s.to_owned())
                    {
                        prop_assert!(inspect_session_status(&missing_dir).is_err());
                    }
                }
                1 => {
                    prop_assert!(std::fs::write(&ev_path, b"not-json\n").is_ok());
                    prop_assert!(inspect_session_status(&state_dir).is_err());
                }
                2 => {
                    let artifacts_path = persistence.artifacts_dir();
                    drop(std::fs::remove_dir_all(&artifacts_path));
                    prop_assert!(std::fs::write(&artifacts_path, b"not-a-dir").is_ok());
                    prop_assert!(inspect_session_status(&state_dir).is_err());
                }
                _ => {
                    let bindings_path =
                        std::path::Path::new(state_dir.as_str()).join("plan_bindings.json");
                    let corrupt_bytes = b"{corrupt";
                    prop_assert!(std::fs::write(&bindings_path, corrupt_bytes).is_ok());
                    prop_assert!(inspect_session_status(&state_dir).is_err());
                }
            }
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

mod complete_status_surface {
    use core::str::FromStr;
    use std::fs::{self, File};
    use std::io;

    use proptest::prelude::*;
    use symbiote_kernel::{
        ArtifactDigest, CapabilityId, ExecutionState, JobId, JobPhase, ROOT_SCOPE_ID,
    };
    use symbiote_petri::TransitionId;
    use symbiote_runtime::{
        ArtifactLookup, ArtifactStatus, ArtifactStore, ArtifactStoreError, ProducerDescriptor,
        ProviderName, SessionPersistence,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::super::{
        CancelRequestState, CapacityProgressState, JobProducerProvenance, JobStatusSummary,
        OpenReadOnlyRegularError, StatusDiagnostic, StatusDisposition, WriterLockState,
        artifact_status_severity, bound_diagnostic, checked_reconcile_provenance_list,
        classify_capacity_progress, classify_writer_lock_result,
        format_unavailable_artifact_detail, inspect_session_status,
        open_readonly_nonblocking_verified, open_readonly_regular_file,
        open_readwrite_regular_file, probe_writer_lock_state, require_intact_job_artifacts,
        resolve_job_producer, unavailable_job_artifact, verify_descriptor_leaves,
    };
    use crate::cli::StateDirPath;
    use crate::provenance::{
        MAX_RECONCILE_PROVENANCE_PER_JOB, ReconcileProvenanceList, ReconcileRationaleProvenance,
        WorktreeCommitProvenance,
    };

    struct StatusPropStore {
        entries: std::collections::BTreeMap<ArtifactDigest, ArtifactLookup>,
    }

    impl StatusPropStore {
        fn new() -> Self {
            Self { entries: std::collections::BTreeMap::new() }
        }
    }

    impl ArtifactStore for StatusPropStore {
        fn put(&mut self, bytes: &[u8]) -> Result<ArtifactDigest, ArtifactStoreError> {
            let d = ArtifactDigest::from_bytes(bytes).map_err(ArtifactStoreError::InvalidDigest)?;
            drop(self.entries.insert(d.clone(), ArtifactLookup::Available(bytes.to_vec())));
            Ok(d)
        }

        fn get(&self, digest: &ArtifactDigest) -> ArtifactLookup {
            self.entries
                .get(digest)
                .cloned()
                .unwrap_or(ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing))
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn covers_bound_diagnostic_file_open_guards_lock_probe_and_artifact_verification(
            slug in "[a-z0-9]{2,8}",
            over_len in 1_025usize..1_100,
        ) {
            // bound_diagnostic: empty, normal, >1024 truncated
            prop_assert_eq!(bound_diagnostic("   "), None);
            prop_assert_eq!(bound_diagnostic("ok").map(|d| d.as_str().to_owned()), Some("ok".to_owned()));
            prop_assert_eq!(bound_diagnostic(&"x".repeat(over_len)).map(|d| d.as_str().len()), Some(1_024));

            // open_readonly_nonblocking_verified / open_readonly_regular_file / open_readwrite_regular_file
            let base = std::env::temp_dir().join(format!("sym-status-fs-{}-{slug}", std::process::id()));
            drop(fs::remove_dir_all(&base));
            prop_assert!(fs::create_dir_all(&base).is_ok());

            let missing = base.join("missing");
            let reg = base.join("regular.txt");
            let sub_dir = base.join("subdir");
            prop_assert!(fs::write(&reg, "hi").is_ok());
            prop_assert!(fs::create_dir_all(&sub_dir).is_ok());

            let is_nf1 = matches!(open_readonly_nonblocking_verified(&missing), Err(OpenReadOnlyRegularError::NotFound));
            prop_assert!(is_nf1);
            let is_nr1 = matches!(open_readonly_nonblocking_verified(&sub_dir), Err(OpenReadOnlyRegularError::NonRegular));
            prop_assert!(is_nr1);
            let is_nf2 = matches!(open_readonly_regular_file(&missing), Err(OpenReadOnlyRegularError::NotFound));
            prop_assert!(is_nf2);
            let is_nr2 = matches!(open_readonly_regular_file(&sub_dir), Err(OpenReadOnlyRegularError::NonRegular));
            prop_assert!(is_nr2);
            prop_assert!(open_readwrite_regular_file(&reg).is_ok());
            // Path with NUL byte -> Io error
            let bad_path = std::path::Path::new("bad\0path");
            let is_io1 = matches!(open_readonly_nonblocking_verified(bad_path), Err(OpenReadOnlyRegularError::Io(_)));
            prop_assert!(is_io1);
            let is_io2 = matches!(open_readonly_regular_file(bad_path), Err(OpenReadOnlyRegularError::Io(_)));
            prop_assert!(is_io2);

            #[cfg(unix)]
            {
                use std::os::unix::fs::symlink;
                let link_reg = base.join("link_reg");
                let link_dir = base.join("link_dir");
                let link_dangling = base.join("link_dangling");
                let link_loop_a = base.join("loop_a");
                let link_loop_b = base.join("loop_b");
                prop_assert!(symlink(&reg, &link_reg).is_ok());
                prop_assert!(symlink(&sub_dir, &link_dir).is_ok());
                prop_assert!(symlink(base.join("nowhere"), &link_dangling).is_ok());
                prop_assert!(symlink(&link_loop_b, &link_loop_a).is_ok());
                prop_assert!(symlink(&link_loop_a, &link_loop_b).is_ok());

                prop_assert!(open_readonly_regular_file(&link_reg).is_ok());
                let is_link_nr = matches!(open_readonly_regular_file(&link_dir), Err(OpenReadOnlyRegularError::NonRegular));
                prop_assert!(is_link_nr);
                let is_dang = matches!(open_readonly_regular_file(&link_dangling), Err(OpenReadOnlyRegularError::DanglingSymlink(_)));
                prop_assert!(is_dang);
                let is_loop_io = matches!(open_readonly_regular_file(&link_loop_a), Err(OpenReadOnlyRegularError::Io(_)));
                prop_assert!(is_loop_io);
            }

            // classify_writer_lock_result & probe_writer_lock_state
            if let Ok(f) = File::open(&reg) {
                prop_assert_eq!(classify_writer_lock_result(&f, &Ok(())), WriterLockState::Inactive);
                prop_assert_eq!(
                    classify_writer_lock_result(&f, &Err(std::fs::TryLockError::WouldBlock)),
                    WriterLockState::Active
                );
                prop_assert_eq!(
                    classify_writer_lock_result(
                        &f,
                        &Err(std::fs::TryLockError::Error(io::Error::other("lock err"))),
                    ),
                    WriterLockState::Inactive
                );
            }
            prop_assert_eq!(probe_writer_lock_state(&missing), WriterLockState::Inactive);

            // classify_capacity_progress on NotStarted
            let empty_state = ExecutionState::new();
            let policy = SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker);
            prop_assert_eq!(classify_capacity_progress(empty_state.view(), policy), CapacityProgressState::NotStarted);

            // unavailable_job_artifact & format_unavailable_artifact_detail across all 3 artifact kinds
            if let (Ok(d), Ok(diag)) = (
                ArtifactDigest::from_bytes(b"u"),
                StatusDiagnostic::from_str("broken artifact"),
            ) {
                let mut job = JobStatusSummary {
                    job_id: JobId::const_new::<1>(),
                    scope: ROOT_SCOPE_ID,
                    transition: TransitionId::const_new::<1>(),
                    capability: CapabilityId::const_new::<1001>(),
                    phase: JobPhase::Succeeded,
                    cancel_state: CancelRequestState::None,
                    producer: JobProducerProvenance::Unrecorded,
                    worktree_commits: WorktreeCommitProvenance::Unrecorded,
                    reconciliations: ReconcileProvenanceList::default(),
                };
                prop_assert!(unavailable_job_artifact(&job).is_none());
                job.worktree_commits = WorktreeCommitProvenance::Unavailable {
                    artifact_digest: d.clone(),
                    status: ArtifactStatus::Invalid,
                    diagnostic: Some(diag.clone()),
                };
                prop_assert_eq!(unavailable_job_artifact(&job).map(|(k, _)| k), Some("worktree commit"));
                job.worktree_commits = WorktreeCommitProvenance::Unrecorded;
                if let Ok(recs) = ReconcileProvenanceList::try_new(vec![
                    ReconcileRationaleProvenance::Unavailable {
                        witness_id: None,
                        artifact_digest: d.clone(),
                        status: ArtifactStatus::DurablyMissing,
                        diagnostic: None,
                    },
                ]) {
                    job.reconciliations = recs;
                    prop_assert_eq!(unavailable_job_artifact(&job).map(|(k, _)| k), Some("reconciliation rationale"));
                }
                let detail_some = format_unavailable_artifact_detail(
                    crate::plan_runner::SessionMutationAction::Resume,
                    JobId::const_new::<1>(),
                    "producer",
                    Some(&diag),
                );
                let detail_none = format_unavailable_artifact_detail(
                    crate::plan_runner::SessionMutationAction::Reconcile,
                    JobId::const_new::<1>(),
                    "producer",
                    None,
                );
                prop_assert!(detail_some.contains("cannot resume with an unavailable producer artifact"));
                prop_assert!(detail_some.contains("broken artifact"));
                prop_assert!(detail_none.contains("cannot reconcile with an unavailable producer artifact"));
                prop_assert!(detail_none.contains("no diagnostic"));

                // checked_reconcile_provenance_list overflow
                let over_rec = vec![
                    ReconcileRationaleProvenance::Unavailable {
                        witness_id: None,
                        artifact_digest: d.clone(),
                        status: ArtifactStatus::Invalid,
                        diagnostic: None,
                    };
                    MAX_RECONCILE_PROVENANCE_PER_JOB + 1
                ];
                prop_assert!(checked_reconcile_provenance_list(over_rec).is_err());

                // artifact_status_severity across all 5 statuses
                prop_assert!(artifact_status_severity(ArtifactStatus::Available) < artifact_status_severity(ArtifactStatus::Redacted));
                prop_assert!(artifact_status_severity(ArtifactStatus::Redacted) < artifact_status_severity(ArtifactStatus::DurablyMissing));
                prop_assert!(artifact_status_severity(ArtifactStatus::DurablyMissing) < artifact_status_severity(ArtifactStatus::TransientlyUnavailable));
                prop_assert!(artifact_status_severity(ArtifactStatus::TransientlyUnavailable) < artifact_status_severity(ArtifactStatus::Invalid));

                // verify_descriptor_leaves when BOTH instruction & prompt fail (both severity orderings)
                if let (Ok(d_instr), Ok(d_prompt), Ok(prov)) = (
                    ArtifactDigest::from_bytes(b"instr"),
                    ArtifactDigest::from_bytes(b"prompt"),
                    ProviderName::try_new("codex".to_owned()),
                ) {
                    let desc = ProducerDescriptor::new(prov, None, Some(d_instr.clone()), Some(d_prompt.clone()));
                    let mut store_a = StatusPropStore::new();
                    drop(store_a.entries.insert(d_instr.clone(), ArtifactLookup::Unavailable(ArtifactStatus::Redacted)));
                    drop(store_a.entries.insert(d_prompt.clone(), ArtifactLookup::Unavailable(ArtifactStatus::Invalid)));
                    let res_a = verify_descriptor_leaves(&store_a, &d, &desc);
                    let a_ok = matches!(res_a, Some(JobProducerProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }));
                    // Prompt-only unavailable on StatusPropStore (instruction available & matching)
                    let mut store_p_only = StatusPropStore::new();
                    drop(store_p_only.entries.insert(d_instr.clone(), ArtifactLookup::Available(b"instr".to_vec())));
                    drop(store_p_only.entries.insert(d_prompt.clone(), ArtifactLookup::Unavailable(ArtifactStatus::DurablyMissing)));
                    let res_p_only = verify_descriptor_leaves(&store_p_only, &d, &desc);
                    let p_only_ok = matches!(res_p_only, Some(JobProducerProvenance::Unavailable { status: ArtifactStatus::DurablyMissing, .. }));
                    prop_assert!(p_only_ok);
                    prop_assert!(a_ok);

                    let mut store_b = StatusPropStore::new();
                    drop(store_b.entries.insert(d_instr, ArtifactLookup::Unavailable(ArtifactStatus::Invalid)));
                    drop(store_b.entries.insert(d_prompt, ArtifactLookup::Unavailable(ArtifactStatus::Redacted)));
                    let res_b = verify_descriptor_leaves(&store_b, &d, &desc);
                    let b_ok = matches!(res_b, Some(JobProducerProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }));
                    prop_assert!(b_ok);
                }

                // resolve_job_producer: artifacts=None, Unavailable, InvalidPayload, UnsupportedFormatVersion,
                // and verify_leaf_artifact digest mismatch (Available with tampered bytes!)
                let none_store: Option<&StatusPropStore> = None;
                prop_assert_eq!(resolve_job_producer(none_store, Some(&d)), Ok(JobProducerProvenance::Unrecorded));
                prop_assert_eq!(resolve_job_producer(Some(&StatusPropStore::new()), None), Ok(JobProducerProvenance::Unrecorded));

                if let (Ok(d_leaf), Ok(prov)) = (
                    ArtifactDigest::from_bytes(b"expected-leaf"),
                    ProviderName::try_new("codex".to_owned()),
                ) {
                    let desc = ProducerDescriptor::new(prov, None, Some(d_leaf.clone()), None);
                    let mut s_tamper = StatusPropStore::new();
                    if let Ok(desc_bytes) = serde_json::to_vec(&serde_json::json!({
                        "format_version": 1,
                        "provider": desc.provider().as_str(),
                        "instruction_digest": d_leaf.as_str(),
                    })) && let Ok(desc_d) = s_tamper.put(&desc_bytes)
                    {
                        // Store tampered bytes under d_leaf so verify_leaf_artifact hits digest mismatch (line 710)!
                        drop(s_tamper.entries.insert(d_leaf.clone(), ArtifactLookup::Available(b"tampered!".to_vec())));
                        let res_mis = resolve_job_producer(Some(&s_tamper), Some(&desc_d));
                        let mis_ok = matches!(res_mis, Ok(JobProducerProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }));
                        prop_assert!(mis_ok);
                        // Now store valid bytes under d_leaf so resolve_job_producer hits Resolved on StatusPropStore too!
                        drop(s_tamper.entries.insert(d_leaf, ArtifactLookup::Available(b"expected-leaf".to_vec())));
                        let res_ok = resolve_job_producer(Some(&s_tamper), Some(&desc_d));
                        let is_res = matches!(res_ok, Ok(JobProducerProvenance::Resolved { .. }));
                        prop_assert!(is_res);
                    }
                }
                // Labeled sha256: and fnv1a128: leaf digests verify cleanly when intact and fail when tampered.
                for alg in [
                    symbiote_kernel::DigestAlgorithm::Sha256,
                    symbiote_kernel::DigestAlgorithm::Fnv1a128,
                ] {
                    if let Ok(labeled_d) = ArtifactDigest::from_bytes_with_algorithm(alg, b"labeled-leaf") {
                        let mut s_labeled = StatusPropStore::new();
                        drop(s_labeled.entries.insert(
                            labeled_d.clone(),
                            ArtifactLookup::Available(b"labeled-leaf".to_vec()),
                        ));
                        prop_assert_eq!(super::super::verify_leaf_artifact(&s_labeled, &labeled_d), None);
                        drop(s_labeled.entries.insert(
                            labeled_d.clone(),
                            ArtifactLookup::Available(b"tampered-labeled-leaf".to_vec()),
                        ));
                        prop_assert_eq!(
                            super::super::verify_leaf_artifact(&s_labeled, &labeled_d),
                            Some(ArtifactStatus::Invalid)
                        );
                    }
                }

                let mut s_prop = StatusPropStore::new();
                let res_unavail = resolve_job_producer(Some(&s_prop), Some(&d));
                let unavail_ok = matches!(res_unavail, Ok(JobProducerProvenance::Unavailable { status: ArtifactStatus::DurablyMissing, .. }));
                prop_assert!(unavail_ok);

                if let Ok(bad_json_d) = s_prop.put(b"{bad") {
                    let res_inv = resolve_job_producer(Some(&s_prop), Some(&bad_json_d));
                    let inv_ok = matches!(res_inv, Ok(JobProducerProvenance::Unavailable { status: ArtifactStatus::Invalid, .. }));
                    prop_assert!(inv_ok);
                }
                if let Ok(fut_ver_d) = s_prop.put(br#"{"format_version":99,"provider":"codex"}"#) {
                    let res_fut = resolve_job_producer(Some(&s_prop), Some(&fut_ver_d));
                    let fut_ok = matches!(res_fut, Err(crate::AppError::UnsupportedFormatVersion(_)));
                    prop_assert!(fut_ok);
                }
            }

            // inspect_session_status & require_intact_job_artifacts error paths + worktree_commits & synthetic recovery
            let unstarted = base.join("unstarted");
            prop_assert!(fs::create_dir_all(&unstarted).is_ok());
            if let Ok(sd) = StateDirPath::try_new(unstarted.to_string_lossy().into_owned()) {
                // Empty dir (no event_log.jsonl) -> NotStarted + EventLogTailHealth::Missing
                let empty_ok = inspect_session_status(&sd).is_ok_and(|s| {
                    s.disposition == StatusDisposition::NotStarted
                        && s.event_log_tail_health == crate::status::EventLogTailHealth::Missing
                        && s.context_log_tail_health == crate::status::ContextLogTailHealth::Missing
                });
                prop_assert!(empty_ok);
                // Only empty contexts.jsonl -> NotStarted + EventLogTailHealth::Missing + Clean contexts
                prop_assert!(fs::write(unstarted.join("contexts.jsonl"), b"").is_ok());
                let empty_ctx_ok = inspect_session_status(&sd).is_ok_and(|s| {
                    s.disposition == StatusDisposition::NotStarted
                        && s.event_log_tail_health == crate::status::EventLogTailHealth::Missing
                        && s.context_log_tail_health == crate::status::ContextLogTailHealth::Clean
                });
                prop_assert!(empty_ctx_ok);
                // Non-empty contexts.jsonl without event_log.jsonl -> damage!
                prop_assert!(fs::write(unstarted.join("contexts.jsonl"), b"x").is_ok());
                prop_assert!(inspect_session_status(&sd).is_err());
                drop(fs::remove_file(unstarted.join("contexts.jsonl")));
                // Directory at contexts.jsonl without event_log.jsonl -> damage!
                prop_assert!(fs::create_dir(unstarted.join("contexts.jsonl")).is_ok());
                prop_assert!(inspect_session_status(&sd).is_err());
                drop(fs::remove_dir(unstarted.join("contexts.jsonl")));
                // plan_bindings.json without event_log.jsonl -> damage!
                let empty_json = "{}";
                prop_assert!(fs::write(unstarted.join("plan_bindings.json"), empty_json).is_ok());
                prop_assert!(inspect_session_status(&sd).is_err());
                drop(fs::remove_file(unstarted.join("plan_bindings.json")));
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let exec_only = base.join("unstarted_exec_only");
                    prop_assert!(fs::create_dir_all(&exec_only).is_ok());
                    if let Ok(esd) = StateDirPath::try_new(exec_only.to_string_lossy().into_owned())
                    {
                        drop(fs::set_permissions(&exec_only, fs::Permissions::from_mode(0o111)));
                        let r = inspect_session_status(&esd);
                        drop(fs::set_permissions(&exec_only, fs::Permissions::from_mode(0o700)));
                        prop_assert!(r.is_err());
                    }
                }
            }
            if let Ok(persist) = SessionPersistence::open(&unstarted)
                && let Ok((store, ctx_log, _ctxs)) = persist.open_session_logs::<String>()
            {
                drop(store);
                drop(ctx_log);
                if let Ok(sd) = StateDirPath::try_new(unstarted.to_string_lossy().into_owned()) {
                    let st = inspect_session_status(&sd);
                    prop_assert!(st.is_ok_and(|s| s.disposition == StatusDisposition::NotStarted));
                }
                prop_assert!(
                    require_intact_job_artifacts(
                        crate::plan_runner::SessionMutationAction::Resume,
                        &unstarted,
                        empty_state.view(),
                    )
                    .is_ok()
                );

                // Corrupt provenance.jsonl -> both inspect_session_status and require_intact_job_artifacts fail!
                let bad_jsonl = "{bad\n";
                prop_assert!(fs::write(unstarted.join("provenance.jsonl"), bad_jsonl).is_ok());
                prop_assert!(
                    require_intact_job_artifacts(
                        crate::plan_runner::SessionMutationAction::Resume,
                        &unstarted,
                        empty_state.view(),
                    )
                    .is_err()
                );
                if let Ok(sd) = StateDirPath::try_new(unstarted.to_string_lossy().into_owned()) {
                    prop_assert!(inspect_session_status(&sd).is_err());
                }
                drop(fs::remove_file(unstarted.join("provenance.jsonl")));

                // File at artifacts/ path -> check_directory_health fails!
                drop(fs::remove_dir_all(unstarted.join("artifacts")));
                prop_assert!(fs::write(unstarted.join("artifacts"), "not-a-dir").is_ok());
                prop_assert!(
                    require_intact_job_artifacts(
                        crate::plan_runner::SessionMutationAction::Reconcile,
                        &unstarted,
                        empty_state.view(),
                    )
                    .is_err()
                );
                drop(fs::remove_file(unstarted.join("artifacts")));

                // Missing state_dir -> open_readonly fails!
                let missing_dir = base.join("no-such-state");
                prop_assert!(
                    require_intact_job_artifacts(
                        crate::plan_runner::SessionMutationAction::Resume,
                        &missing_dir,
                        empty_state.view(),
                    )
                    .is_err()
                );
                if let Ok(msd) = StateDirPath::try_new(missing_dir.to_string_lossy().into_owned()) {
                    prop_assert!(inspect_session_status(&msd).is_err());
                }
            }

            // Seeded session: damaged worktree_commits artifact -> require_intact_job_artifacts returns Err!
            // Plus invalid plan_bindings.json -> inspect_session_status returns Err (line 931)
            // Plus corrupt event_log.jsonl -> inspect_session_status returns Err (line 926)
            // Plus synthetic step classification (plan.is_synthetic_step -> Active on BlockedByAdmitted!)
            let seeded_dir = base.join("seeded_status");
            prop_assert!(fs::create_dir_all(&seeded_dir).is_ok());
            if let Ok(persist) = SessionPersistence::open(&seeded_dir)
                && let Ok((store, ctx_log, ctxs)) = persist.open_session_logs::<String>()
                && let Some(wf) = super::super::tests::one_step_workflow(None)
                && let Ok(init_ctx) = symbiote_context::Context::try_new(vec!["g".to_owned()])
            {
                let mut coord = symbiote_runtime::Coordinator::with_context_sink(
                    store,
                    symbiote_atlas::InMemoryPatternCatalog::<CapabilityId, symbiote_petri::GuardTag>::new(),
                    super::super::tests::ScriptedStatusWorker::new(),
                    symbiote_runtime::DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                );
                prop_assert!(coord.start_session(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    wf,
                    init_ctx,
                    symbiote_petri::GuardTag::const_new::<1>(),
                ).is_ok());
                prop_assert!(coord.tick().is_ok());
                prop_assert!(coord.tick().is_ok());
                prop_assert!(coord.mark_in_doubt(JobId::const_new::<1>()).is_ok());
                // Write a worktree_commits provenance entry pointing at a missing artifact digest
                if let Ok(missing_wt_d) = ArtifactDigest::from_bytes(b"missing-wt") {
                    prop_assert!(
                        crate::provenance::record_reconcile_rationale_provenance(
                            &seeded_dir,
                            JobId::const_new::<1>(),
                            None,
                            &missing_wt_d,
                        )
                        .is_ok()
                    );
                    let wt_line = format!(
                        "{{\"kind\":\"worktree_commits\",\"format_version\":1,\"job_id\":1,\"artifact_digest\":\"{}\"}}\n",
                        missing_wt_d.as_str()
                    );
                    prop_assert!(fs::write(seeded_dir.join("provenance.jsonl"), &wt_line).is_ok());
                    // Damaged worktree artifact fails require_intact_job_artifacts for both Resume and Reconcile!
                    prop_assert!(
                        require_intact_job_artifacts(
                            crate::plan_runner::SessionMutationAction::Resume,
                            &seeded_dir,
                            coord.view(),
                        )
                        .is_err()
                    );
                    prop_assert!(
                        require_intact_job_artifacts(
                            crate::plan_runner::SessionMutationAction::Reconcile,
                            &seeded_dir,
                            coord.view(),
                        )
                        .is_err()
                    );
                }
                // Exercise collect_job_summaries::<FileArtifactStore> with:
                // 1) job_id absent from view (branch 820 false)
                // 2) artifacts: None + Some(producer_descriptor_id) (branch 770 false)
                // 3) verify_leaf_artifact::<FileArtifactStore> digest mismatch (branch 707 false)
                // 4) resolve_job_statuses UnsupportedFormatVersion propagation (lines 821, 878)
                let empty_view_state = ExecutionState::new();
                prop_assert!(
                    super::super::collect_job_summaries::<symbiote_runtime::FileArtifactStore>(
                        coord.view().event_log().accepted(),
                        empty_view_state.view(),
                        None,
                        None,
                    )
                    .is_ok_and(|list| list.is_empty())
                );
                if let Ok(art_store) = persist.open_artifact_store() {
                    let mut art_store = art_store;
                    let leaf_bytes = b"leaf-payload";
                    if let Ok(leaf_d) = art_store.put(leaf_bytes)
                        && let Ok(prov_name) = ProviderName::try_new("codex".to_owned())
                        && let Ok(desc_d) = ProducerDescriptor::new(
                            prov_name,
                            None,
                            Some(leaf_d.clone()),
                            None,
                        )
                        .store_in(&mut art_store)
                    {
                        // Tamper leaf file on disk so FileArtifactStore sees digest mismatch!
                        let leaf_hex = leaf_d.as_str().trim_start_matches("sha256:");
                        let leaf_path = seeded_dir.join("artifacts").join(format!("{leaf_hex}.bin"));
                        let orig_leaf = fs::read(&leaf_path).ok();
                        if orig_leaf.is_some() {
                            prop_assert!(fs::write(&leaf_path, b"tampered-leaf").is_ok());
                            let ro_store = persist.open_readonly_artifact_store();
                            prop_assert_eq!(
                                super::super::verify_leaf_artifact(&ro_store, &leaf_d),
                                Some(ArtifactStatus::Invalid)
                            );
                            if let Some(orig) = orig_leaf {
                                prop_assert!(fs::write(&leaf_path, orig).is_ok());
                            }
                        }
                        // Unrecorded producer when artifacts is None (line 770) on FileArtifactStore
                        prop_assert_eq!(
                            resolve_job_producer::<symbiote_runtime::FileArtifactStore>(None, Some(&desc_d)),
                            Ok(JobProducerProvenance::Unrecorded)
                        );
                        // UnsupportedFormatVersion propagation through collect_job_summaries & resolve_job_statuses
                        let unsup_dir = base.join("unsup_prod");
                        prop_assert!(fs::create_dir_all(&unsup_dir).is_ok());
                        if let Ok(up) = SessionPersistence::open(&unsup_dir)
                            && let Ok(mut u_art) = up.open_artifact_store()
                            && let Ok(u_desc_d) = u_art.put(b"{\"format_version\":99,\"provider\":\"codex\"}")
                            && let Some(uwf) = super::super::tests::one_step_workflow(None)
                            && let Ok(e1) = symbiote_event_log::EventId::try_new(1, 1)
                            && let Ok(e2) = symbiote_event_log::EventId::try_new(1, 2)
                            && let Ok(e3) = symbiote_event_log::EventId::try_new(1, 3)
                        {
                            let mut ustate = ExecutionState::new();
                            drop(ustate.apply(symbiote_event_log::Proposal::new(
                                e1,
                                symbiote_kernel::Command::StartSession {
                                    session: symbiote_kernel::SessionId::const_new::<1>(),
                                    workflow: uwf,
                                    initial_context_id: symbiote_context::ContextId::const_new::<1>(),
                                    entry_outcome: symbiote_petri::GuardTag::const_new::<1>(),
                                    run_salt: None,
                                },
                            )));
                            drop(ustate.apply(symbiote_event_log::Proposal::new(
                                e2,
                                symbiote_kernel::Command::CreateJob {
                                    scope: ROOT_SCOPE_ID,
                                    transition: TransitionId::const_new::<1>(),
                                    job: JobId::const_new::<1>(),
                                    selected_indices: vec![0],
                                },
                            )));
                            drop(ustate.apply(symbiote_event_log::Proposal::new(
                                e3,
                                symbiote_kernel::Command::SubmitJob {
                                    job: JobId::const_new::<1>(),
                                    deadline_epoch_ms: None,
                                    producer_descriptor_id: Some(u_desc_d),
                                },
                            )));
                            let res_unsup = super::super::resolve_job_statuses(&unsup_dir, ustate.view());
                            let is_unsup = matches!(
                                res_unsup,
                                Err(crate::session::AppError::UnsupportedFormatVersion(_))
                            );
                            prop_assert!(is_unsup);
                        }
                    }
                }
                // Check classify_status_disposition with recoverable synthetic step (branch 650)
                let synth_plan_json = r#"{"format_version":2,"filter":"runnable","capacity":1,"bindings":[{"transition_id":1,"capability_id":1001,"kind":"plan_fork"}]}"#;
                prop_assert!(fs::write(seeded_dir.join("plan_bindings.json"), synth_plan_json).is_ok());
                drop(fs::remove_file(seeded_dir.join("provenance.jsonl")));
                drop(coord);
                if let Ok(sd) = StateDirPath::try_new(seeded_dir.to_string_lossy().into_owned()) {
                    let synth_st = inspect_session_status(&sd);
                    prop_assert!(synth_st.is_ok_and(|s| s.disposition == StatusDisposition::Active));

                    // Invalid plan_bindings.json fails load_status_plan (line 931)
                    let bad_json = "{bad";
                    let bad_jsonl = "{bad\n";
                    prop_assert!(fs::write(seeded_dir.join("plan_bindings.json"), bad_json).is_ok());
                    prop_assert!(inspect_session_status(&sd).is_err());

                    // Corrupt event_log.jsonl fails validate_session_state_readonly (line 926)
                    prop_assert!(fs::write(seeded_dir.join("event_log.jsonl"), bad_jsonl).is_ok());
                    prop_assert!(inspect_session_status(&sd).is_err());
                }
            }

            // Cover classify_capacity_progress branches for ready composite entry / exit
            // via a single-composite workflow!
            let p_in = symbiote_petri::PlaceId::const_new::<1>();
            let p_out = symbiote_petri::PlaceId::const_new::<2>();
            if let Ok(sub_wf) = symbiote_atlas::sequence(vec![CapabilityId::const_new::<1>()])
                && let Ok(comp_tr) = symbiote_petri::Transition::try_composite(
                    TransitionId::const_new::<1>(),
                    vec![symbiote_petri::InputPort::dependency(p_in, None)],
                    vec![p_out],
                    sub_wf,
                )
                && let Ok(net) = symbiote_petri::PetriNet::try_new(vec![p_in, p_out], vec![comp_tr])
                && let Ok(comp_wf) =
                    symbiote_petri::WorkflowNet::try_new(net, p_in, p_out, Vec::new())
                && let Ok(ctx0) = symbiote_context::Context::try_new(vec!["g".to_owned()])
            {
                let mut coord = symbiote_runtime::Coordinator::new(
                    symbiote_runtime::InMemoryEventLogStore::new(),
                    symbiote_atlas::InMemoryPatternCatalog::<
                        CapabilityId,
                        symbiote_petri::GuardTag,
                    >::new(),
                    super::super::tests::ScriptedStatusWorker::new(),
                    symbiote_runtime::DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    symbiote_context::ContextStore::new(),
                );
                if coord.start_session(
                    symbiote_kernel::SessionId::const_new::<1>(),
                    comp_wf,
                    ctx0,
                    symbiote_petri::GuardTag::const_new::<1>(),
                ).is_ok() {
                    // Ready composite entry -> CanProgress (branch 571)!
                    prop_assert_eq!(
                        classify_capacity_progress(coord.view(), policy),
                        CapacityProgressState::CanProgress
                    );
                    // Enter composite, create+submit child job, complete child job -> ready composite exit (branch 572)!
                    prop_assert!(coord.tick().is_ok()); // CompositeEntered
                    prop_assert!(coord.tick().is_ok()); // JobCreated (child)
                    prop_assert!(coord.tick().is_ok()); // JobSubmitted (child)
                    let child_job = JobId::const_new::<1>();
                    coord.worker_mut().reports.push_back(symbiote_runtime::WorkerReport::Succeeded {
                        job: child_job,
                        outcome: symbiote_petri::GuardTag::const_new::<1>(),
                        context_delta: vec!["child".to_owned()],
                        expansion: None,
                    });
                    prop_assert!(coord.tick().is_ok()); // JobRunning
                    prop_assert!(coord.tick().is_ok()); // JobSucceeded -> child exit token ready!
                    prop_assert!(!coord.view().ready_composite_exits().is_empty());
                    prop_assert_eq!(
                        classify_capacity_progress(coord.view(), policy),
                        CapacityProgressState::CanProgress
                    );
                }
            }

            drop(fs::remove_dir_all(&base));
        }
    }
}
