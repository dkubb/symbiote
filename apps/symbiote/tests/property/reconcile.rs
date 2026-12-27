use core::str::FromStr;

use proptest::prelude::*;
use symbiote_atlas::InMemoryPatternCatalog;
use symbiote_context::Context;
use symbiote_kernel::{CapabilityId, JobId, SessionId};
use symbiote_petri::GuardTag;
use symbiote_runtime::{Coordinator, DeterministicEnv, SessionPersistence};
use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

use super::{ReconcileResolution, is_reconcilable_phase, reconcile_session_jobs};
use crate::cli::{OutputFormat, ReconcileEvidence, ReconcileOptions, ReconcileTarget};
use crate::status::{StatusDisposition, inspect_session_status};

mod reconcile_session_jobs {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(10))]

        #[test]
        fn reconciles_any_evidence_target_and_cancel_state_cleanly(
            evidence_raw in "[a-z][a-z0-9 _-]{0,24}",
            target_kind in 0u8..3,
            cancel_j2 in any::<bool>(),
            mark_j2_in_doubt in any::<bool>(),
            mark_j3_in_doubt in any::<bool>(),
        ) {
            let Ok(evidence) = ReconcileEvidence::from_str(&evidence_raw) else {
                return Err(TestCaseError::fail("invalid ReconcileEvidence"));
            };
            let Ok(tmp) = super::super::tests::TempReconcileDir::new("prop-reconcile") else {
                return Err(TestCaseError::fail("failed to create TempReconcileDir"));
            };
            let Some(state_dir) = tmp.state_dir() else {
                return Err(TestCaseError::fail("failed to build StateDirPath"));
            };
            let Some(wf) = super::super::tests::two_parallel_workflow() else {
                return Err(TestCaseError::fail("failed to build two_parallel_workflow"));
            };
            let Ok(persistence) = SessionPersistence::open(state_dir.as_str()) else {
                return Err(TestCaseError::fail("failed to open SessionPersistence"));
            };
            let Ok((store, ctx_log, ctxs)) = persistence.open_session_logs::<String>() else {
                return Err(TestCaseError::fail("failed to open session logs"));
            };
            let Ok(init_ctx) = Context::try_new(vec!["root".to_owned()]) else {
                return Err(TestCaseError::fail("failed to build initial Context"));
            };

            let tag = GuardTag::const_new::<1>();
            let j1 = JobId::const_new::<1>();
            let j2 = JobId::const_new::<2>();
            let j3 = JobId::const_new::<3>();
            let mut coord = Coordinator::with_context_sink(
                store,
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                super::super::tests::ScriptedWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                ctxs,
                ctx_log,
            );
            prop_assert!(
                coord.start_session(SessionId::const_new::<1>(), wf, init_ctx, tag).is_ok()
            );
            prop_assert!(coord.tick().is_ok());
            prop_assert!(coord.tick().is_ok());
            coord
                .worker_mut()
                .reports
                .push_back(symbiote_runtime::WorkerReport::Started { job: j1 });
            coord.worker_mut().reports.push_back(
                symbiote_runtime::WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["forked".to_owned()],
                    expansion: None,
                },
            );
            for _ in 0..6 {
                prop_assert!(coord.tick().is_ok());
            }
            if cancel_j2 {
                prop_assert!(coord.request_cancel(j2).is_ok());
            }
            if mark_j2_in_doubt {
                prop_assert!(coord.mark_in_doubt(j2).is_ok());
            }
            if mark_j3_in_doubt {
                prop_assert!(coord.mark_in_doubt(j3).is_ok());
            }
            drop(coord);

            let target = match target_kind {
                0 => ReconcileTarget::Job(j2),
                1 => ReconcileTarget::Job(j3),
                _ => ReconcileTarget::All,
            };
            let Ok(summary) = reconcile_session_jobs(&ReconcileOptions {
                state_dir: state_dir.clone(),
                target,
                evidence,
                format: OutputFormat::Json,
            }) else {
                return Err(TestCaseError::fail("reconcile_session_jobs failed"));
            };
            let expected_ids: Vec<JobId> = match target {
                ReconcileTarget::Job(id) => vec![id],
                ReconcileTarget::All => vec![j2, j3],
            };
            let expected_remaining_ids: Vec<JobId> = match target {
                ReconcileTarget::Job(id) if id == j2 => vec![j3],
                ReconcileTarget::Job(_) => vec![j2],
                ReconcileTarget::All => Vec::new(),
            };
            let expected_count = expected_ids.len();
            let expected_remaining = expected_remaining_ids.len();
            let expected_disposition = if expected_remaining > 0 {
                StatusDisposition::InDoubt
            } else {
                StatusDisposition::Active
            };
            let actual_ids: Vec<JobId> =
                summary.reconciled_jobs.iter().map(|entry| entry.original_job).collect();
            prop_assert_eq!(actual_ids, expected_ids);
            prop_assert_eq!(summary.reconciled_jobs.len(), expected_count);
            prop_assert_eq!(summary.remaining_in_doubt.as_usize(), expected_remaining);
            prop_assert_eq!(summary.disposition, expected_disposition);
            for entry in summary.reconciled_jobs.as_slice() {
                if entry.original_job == j2 && cancel_j2 {
                    let is_cancelled = matches!(
                        entry.resolution,
                        ReconcileResolution::Cancelled { .. }
                    );
                    prop_assert!(is_cancelled);
                } else {
                    let is_retried = matches!(
                        entry.resolution,
                        ReconcileResolution::Retried { .. }
                    );
                    prop_assert!(is_retried);
                }
            }
            let Ok(post) = inspect_session_status(&state_dir) else {
                return Err(TestCaseError::fail("post-reconcile inspect_session_status failed"));
            };
            let actual_remaining_ids: Vec<JobId> = post
                .jobs
                .iter()
                .filter(|j| is_reconcilable_phase(j.phase))
                .map(|j| j.job_id)
                .collect();
            prop_assert_eq!(actual_remaining_ids, expected_remaining_ids);
            prop_assert_eq!(post.disposition, expected_disposition);
        }
    }
}

mod reconciled_job_list {
    use symbiote_event_log::EventId;

    use super::*;
    use crate::reconcile::{ReconciledJobEntry, ReconciledJobList};

    fn make_entries(count: usize) -> Option<Vec<ReconciledJobEntry>> {
        let mut out = Vec::with_capacity(count);
        for idx in 1..=count {
            let raw = u64::try_from(idx).ok()?;
            out.push(ReconciledJobEntry {
                original_job: JobId::try_from_u64(raw)?,
                resolution: ReconcileResolution::Cancelled {
                    cancelled_event: EventId::try_new(1, raw).ok()?,
                },
            });
        }
        Some(out)
    }

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn accepts_any_small_length_and_rejects_above_max(len in 0usize..=16, overflow in 1usize..=8) {
                let Some(items) = make_entries(len) else {
                    return Err(TestCaseError::fail("failed to build entries"));
                };
                let ok = ReconciledJobList::try_new(items.clone());
                prop_assert!(ok.is_ok());
                if let Ok(list) = ok {
                    prop_assert_eq!(list.as_slice(), items.as_slice());
                }
                let Some(unit) = make_entries(1).and_then(|v| v.into_iter().next()) else {
                    return Err(TestCaseError::fail("failed to build unit entry"));
                };
                let over_len = crate::status::MAX_STATUS_JOBS + overflow;
                let err = ReconciledJobList::try_new(vec![unit; over_len]);
                prop_assert!(err.is_err());
                if let Err(e) = err {
                    prop_assert_eq!(e.actual(), over_len);
                    prop_assert_eq!(e.max(), crate::status::MAX_STATUS_JOBS);
                }
            }
        }
    }

    mod as_slice {
        use super::*;

        proptest! {
            #[test]
            fn preserves_input_order_and_length(len in 0usize..=16) {
                let Some(items) = make_entries(len) else {
                    return Err(TestCaseError::fail("failed to build entries"));
                };
                let Ok(list) = ReconciledJobList::try_new(items.clone()) else {
                    return Err(TestCaseError::fail("expected ReconciledJobList::try_new Ok"));
                };
                prop_assert_eq!(list.as_slice(), items.as_slice());
            }
        }
    }

    mod deref {
        use super::*;

        #[expect(
            clippy::module_inception,
            reason = "RTI trait-method module layout for Deref::deref"
        )]
        mod deref {
            use super::*;

            proptest! {
                #[test]
                fn matches_as_slice_for_every_list(len in 0usize..=16) {
                    let Some(items) = make_entries(len) else {
                        return Err(TestCaseError::fail("failed to build entries"));
                    };
                    let Ok(list) = ReconciledJobList::try_new(items) else {
                        return Err(TestCaseError::fail("expected ReconciledJobList::try_new Ok"));
                    };
                    let slice: &[ReconciledJobEntry] = &list;
                    prop_assert_eq!(slice, list.as_slice());
                }
            }
        }
    }
}

mod complete_reconcile_surface {
    use core::str::FromStr;
    use std::fs;

    use proptest::prelude::*;
    use symbiote_atlas::InMemoryPatternCatalog;
    use symbiote_context::{Context, ContextId, EffectiveInput};
    use symbiote_event_log::{EventCapacity, EventId};
    use symbiote_kernel::{
        CapabilityId, Fact, JobId, KernelError, ROOT_SCOPE_ID, RetrySafetyEvidence, SessionId,
    };
    use symbiote_petri::{GuardTag, TransitionId};
    use symbiote_runtime::{
        CancelSignal, Coordinator, DeterministicEnv, DispatchedJob, EventLogStore as _,
        JobDeadlineTarget, JobReportCursor, JobReportSeq, RuntimeError, SessionBinding,
        SessionOriginDigest, SessionPersistence, StoreError, StoreIoErrorKind, StoreIoOp,
        WorkerJobOwnership, WorkerPort, WorkerRetentionState,
    };
    use symbiote_scheduler::{Capacity, CausalFifoRanker, SchedulerPolicy};

    use super::super::{
        LockedReconcileError, ReconcileResolution, ReconcileWorker, ReconciledJobEntry,
        ReconciledJobList, checked_reconciled_job_list, derive_retry_witness_id,
        extract_replacement_job, reconcile_session_jobs, reconcile_session_jobs_with_max_events,
        require_reconcile_session_id, required_reconcile_resources,
        validate_reconcile_contexts_and_targets, validate_reconcile_event_snapshot,
        validate_retry_evidence_headroom,
    };
    use crate::cli::{
        OutputFormat, ReconcileEvidence, ReconcileOptions, ReconcileTarget, StateDirPath,
    };
    use crate::session::AppError;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn covers_reconcile_worker_errors_headroom_capacity_and_reuse_paths(
            slug in "[a-z0-9]{2,8}",
            evidence_raw in "[a-z][a-z0-9 _-]{2,16}",
        ) {
            // ReconciledJobList Default & Clone
            let empty_list = ReconciledJobList::default();
            prop_assert_eq!(empty_list.clone(), empty_list);

            // ReconcileWorker full WorkerPort contract
            let mut rw = ReconcileWorker::default();
            let job_id_1 = JobId::const_new::<1>();
            let disp = DispatchedJob {
                job_id: job_id_1,
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                input: EffectiveInput::new(CapabilityId::const_new::<1>(), Context::empty()),
                deadline_epoch_ms: None,
            };
            prop_assert!(rw.dispatch(disp.clone()).is_err());
            rw.send_cancel(job_id_1, CancelSignal::FenceRetired);
            prop_assert!(rw.poll_report().is_none());
            prop_assert!(rw.poll_durable_report().is_none());
            prop_assert!(rw.poll_sequenced_report().is_none());
            rw.acknowledge_report(job_id_1);
            prop_assert!(rw.unacknowledged_report().is_none());
            prop_assert!(rw.unacknowledged_report_seq().is_none());
            prop_assert_eq!(rw.job_ownership(job_id_1), WorkerJobOwnership::Unknown);
            let dl_target = JobDeadlineTarget {
                scope: ROOT_SCOPE_ID,
                transition: TransitionId::const_new::<1>(),
                capability: CapabilityId::const_new::<1>(),
            };
            prop_assert!(rw.next_job_deadline(dl_target).is_none());
            drop(rw.producer_provenance(&disp));
            prop_assert!(rw.current_epoch_millis().is_none());
            prop_assert!(rw.session_binding().is_none());
            prop_assert_eq!(rw.retention_state(), WorkerRetentionState::Clean);
            let binding = SessionBinding::new(
                SessionId::const_new::<1>(),
                SessionOriginDigest::from_bytes(b"rec-prop"),
            );
            prop_assert!(rw.verify_session_binding(binding).is_ok());
            prop_assert!(rw.bind_session(binding).is_ok());
            prop_assert_eq!(rw.session_binding(), Some(binding));
            prop_assert!(rw.session_initial_context().is_none());
            let ctx0 = Context::empty();
            prop_assert!(rw.verify_session_binding_with_context(binding, &ctx0).is_ok());
            prop_assert!(rw.bind_session_with_context(binding, &ctx0).is_ok());
            prop_assert!(rw.session_initial_context().is_some());
            rw.restore_job_report_cursor(job_id_1, JobReportCursor::Next(JobReportSeq::INITIAL));
            rw.deliver_steering_guidance(job_id_1, &[]);

            // LockedReconcileError From conversions, extract_replacement_job error, checked_reconciled_job_list error
            let _from_store = LockedReconcileError::from(StoreError::Io {
                op: StoreIoOp::ReadFile,
                kind: StoreIoErrorKind::Other,
            });
            let _from_app = LockedReconcileError::from(AppError::MissingConfig("X"));
            let non_retry_fact = Fact::SessionCancelled {
                session: SessionId::const_new::<1>(),
                causes: Vec::new(),
            };
            prop_assert!(extract_replacement_job(job_id_1, &non_retry_fact).is_err());
            if let Ok(ev_id) = EventId::try_new(1, 1) {
                let unit = ReconciledJobEntry {
                    original_job: JobId::const_new::<1>(),
                    resolution: ReconcileResolution::Cancelled { cancelled_event: ev_id },
                };
                prop_assert!(
                    checked_reconciled_job_list(vec![unit; crate::status::MAX_STATUS_JOBS + 1]).is_err()
                );
            }

            let Ok(evidence) = ReconcileEvidence::from_str(&evidence_raw) else {
                return Err(TestCaseError::fail("invalid evidence"));
            };

            // Missing dir, dir without event_log.jsonl, empty event_log.jsonl
            let base = std::env::temp_dir().join(format!("sym-rec-err-{}-{slug}", std::process::id()));
            drop(fs::remove_dir_all(&base));
            if let Ok(missing_sd) = StateDirPath::try_new(base.to_string_lossy().into_owned()) {
                let opts_missing = ReconcileOptions {
                    state_dir: missing_sd,
                    target: ReconcileTarget::All,
                    evidence: evidence.clone(),
                    format: OutputFormat::Json,
                };
                prop_assert!(reconcile_session_jobs(&opts_missing).is_err());
                prop_assert!(
                    validate_reconcile_event_snapshot(
                        &opts_missing,
                        &symbiote_runtime::EventLogSnapshot::default(),
                    )
                    .is_err()
                );
            }
            prop_assert!(fs::create_dir_all(&base).is_ok());
            if let Ok(empty_sd) = StateDirPath::try_new(base.to_string_lossy().into_owned()) {
                // No event_log.jsonl yet
                let opts_no_log = ReconcileOptions {
                    state_dir: empty_sd.clone(),
                    target: ReconcileTarget::All,
                    evidence: evidence.clone(),
                    format: OutputFormat::Json,
                };
                prop_assert!(reconcile_session_jobs(&opts_no_log).is_err());
                // Empty event_log.jsonl
                prop_assert!(fs::write(base.join("event_log.jsonl"), "").is_ok());
                let opts_empty_log = ReconcileOptions {
                    state_dir: empty_sd,
                    target: ReconcileTarget::All,
                    evidence: evidence.clone(),
                    format: OutputFormat::Json,
                };
                prop_assert!(reconcile_session_jobs(&opts_empty_log).is_err());
            }

            // Seeded session: missing job target, non-reconcilable phase, zero reconcilable for All,
            // capacity exceeded, retry evidence headroom exceeded, and reusing existing matching evidence!
            if let Ok(tmp) = super::super::tests::TempReconcileDir::new("prop-rec-edge")
                && let Some(state_dir) = tmp.state_dir()
                && let Some(wf) = super::super::tests::two_parallel_workflow()
                && let Ok(persistence) = SessionPersistence::open(state_dir.as_str())
                && let Ok((store, ctx_log, ctxs)) = persistence.open_session_logs::<String>()
                && let Ok(init_ctx) = Context::try_new(vec!["root".to_owned()])
            {
                let tag = GuardTag::const_new::<1>();
                let j1 = JobId::const_new::<1>();
                let j2 = JobId::const_new::<2>();
                let sid = SessionId::const_new::<1>();
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    super::super::tests::ScriptedWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                );
                prop_assert!(coord.start_session(sid, wf, init_ctx, tag).is_ok());
                // Job 1 Created only (non-reconcilable phase)
                prop_assert!(coord.tick().is_ok());
                drop(coord);

                // Non-existent job & non-reconcilable phase & All with zero reconcilable
                for target in [
                    ReconcileTarget::Job(JobId::const_new::<99>()),
                    ReconcileTarget::Job(j1),
                    ReconcileTarget::All,
                ] {
                    let opts_target = ReconcileOptions {
                        state_dir: state_dir.clone(),
                        target,
                        evidence: evidence.clone(),
                        format: OutputFormat::Json,
                    };
                    prop_assert!(reconcile_session_jobs(&opts_target).is_err());
                }

                // Reopen, advance to j1 Succeeded -> j2 Submitted -> mark_in_doubt(j2), record matching evidence!
                if let Ok(p2) = SessionPersistence::open(state_dir.as_str())
                    && let Ok((s2, cl2, cx2)) = p2.open_session_logs::<String>()
                    && let Ok(mut c2) = Coordinator::recover_with_context_sink(
                        s2,
                        InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                        super::super::tests::ScriptedWorker::default(),
                        DeterministicEnv::new(),
                        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                        cx2,
                        cl2,
                    )
                {
                    prop_assert!(c2.tick().is_ok()); // submit j1
                    c2.worker_mut().reports.push_back(symbiote_runtime::WorkerReport::Started { job: j1 });
                    c2.worker_mut().reports.push_back(symbiote_runtime::WorkerReport::Succeeded {
                        job: j1,
                        outcome: tag,
                        context_delta: vec!["ok".to_owned()],
                        expansion: None,
                    });
                    for _ in 0..6 {
                        prop_assert!(c2.tick().is_ok());
                    }
                    prop_assert!(c2.mark_in_doubt(j2).is_ok());
                    let witness = derive_retry_witness_id(sid, j2, &evidence);
                    prop_assert!(
                        c2.record_retry_evidence(j2, RetrySafetyEvidence::explicit_policy(witness))
                            .is_ok()
                    );
                    let cur_events = c2.view().event_log().len();
                    drop(c2);

                    // EventLogCapacityExceeded when max_events equals cur_events
                    if let Some(tight_cap) = EventCapacity::try_from_usize(cur_events) {
                        let cap_err = reconcile_session_jobs_with_max_events(
                            &ReconcileOptions {
                                state_dir: state_dir.clone(),
                                target: ReconcileTarget::Job(j2),
                                evidence: evidence.clone(),
                                format: OutputFormat::Json,
                            },
                            tight_cap,
                        );
                        prop_assert_eq!(
                            cap_err,
                            Err(AppError::Runtime(RuntimeError::EventLogCapacityExceeded))
                        );
                    }

                    // Reconcile reusing existing matching evidence!
                    let reused = reconcile_session_jobs(&ReconcileOptions {
                        state_dir: state_dir.clone(),
                        target: ReconcileTarget::Job(j2),
                        evidence: evidence.clone(),
                        format: OutputFormat::Json,
                    });
                    prop_assert!(reused.is_ok());

                    // Reconcile remaining job j3 via Target::All AFTER j2 was already retried ->
                    // exercises Fact::JobRetried in collect_all_job_ids (line 312)!
                    let after_retry = reconcile_session_jobs(&ReconcileOptions {
                        state_dir: state_dir.clone(),
                        target: ReconcileTarget::All,
                        evidence: evidence.clone(),
                        format: OutputFormat::Json,
                    });
                    prop_assert!(after_retry.is_ok());

                    // Fill replacement job with MAX_RETRY_EVIDENCE_PER_JOB (16) distinct witnesses -> RetryEvidenceLimitExceeded!
                    if let Ok(reused_summary) = &reused
                        && let Some(first_entry) = reused_summary.reconciled_jobs.as_slice().first()
                        && let ReconcileResolution::Retried { replacement_job: repl_job, .. } =
                            first_entry.resolution
                        && let Ok(p3) = SessionPersistence::open(state_dir.as_str())
                        && let Ok((s3, cl3, cx3)) = p3.open_session_logs::<String>()
                        && let Ok(mut c3) = Coordinator::recover_with_context_sink(
                            s3,
                            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                            super::super::tests::ScriptedWorker::default(),
                            DeterministicEnv::new(),
                            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                            cx3,
                            cl3,
                        )
                    {
                        prop_assert!(c3.tick().is_ok());
                        prop_assert!(c3.mark_in_doubt(repl_job).is_ok());
                        for w in 1u64..=(symbiote_kernel::MAX_RETRY_EVIDENCE_PER_JOB as u64) {
                            if let Some(wid) = symbiote_kernel::RetryWitnessId::try_from_u64(w) {
                                prop_assert!(
                                    c3.record_retry_evidence(
                                        repl_job,
                                        RetrySafetyEvidence::explicit_policy(wid),
                                    )
                                    .is_ok()
                                );
                            }
                        }
                        drop(c3);

                        let lim_err = reconcile_session_jobs(&ReconcileOptions {
                            state_dir: state_dir.clone(),
                            target: ReconcileTarget::Job(repl_job),
                            evidence: evidence.clone(),
                            format: OutputFormat::Json,
                        });
                        let is_limit_err = matches!(
                            lim_err,
                            Err(AppError::Runtime(RuntimeError::Kernel(
                                KernelError::RetryEvidenceLimitExceeded { .. }
                            )))
                        );
                        prop_assert!(is_limit_err);
                    }
                }
            }

            // Direct helper error branches: require_reconcile_session_id, missing job in headroom/resources,
            // validate_reconcile_event_snapshot (bad replay, rejected conflict, unstarted), validate_reconcile_contexts_and_targets
            let empty_exec = symbiote_kernel::ExecutionState::new();
            prop_assert!(require_reconcile_session_id(empty_exec.view()).is_err());
            let missing_j = JobId::const_new::<999>();
            prop_assert!(
                validate_retry_evidence_headroom(
                    empty_exec.view(),
                    SessionId::const_new::<1>(),
                    &[missing_j],
                    &evidence,
                )
                .is_ok()
            );
            let zero_budget = required_reconcile_resources(
                empty_exec.view(),
                SessionId::const_new::<1>(),
                &[missing_j],
                &evidence,
            );
            prop_assert_eq!(zero_budget.events, 0);
            prop_assert_eq!(zero_budget.replacement_jobs, 0);

            if let Ok(dummy_sd) = StateDirPath::try_new(base.to_string_lossy().into_owned()) {
                let dummy_opts = ReconcileOptions {
                    state_dir: dummy_sd,
                    target: ReconcileTarget::All,
                    evidence: evidence.clone(),
                    format: OutputFormat::Json,
                };
                // Snapshot with rejected event only -> require_reconcile_session_id fails!
                if let Ok(e1) = EventId::try_new(1, 1) {
                    let only_rej = symbiote_runtime::EventLogSnapshot {
                        accepted: Vec::new(),
                        rejected: vec![e1],
                    };
                    prop_assert!(validate_reconcile_event_snapshot(&dummy_opts, &only_rej).is_err());
                    // Snapshot with bad accepted fact -> replay fails!
                    let mut bad_log = symbiote_event_log::EventLog::new();
                    if let Ok(bad_ev) = bad_log.admit(
                        symbiote_event_log::Proposal::new(
                            e1,
                            Fact::SessionCancelled {
                                session: SessionId::const_new::<1>(),
                                causes: Vec::new(),
                            },
                        ),
                        |_, _| Ok::<(), ()>(()),
                    ) {
                        let bad_acc = symbiote_runtime::EventLogSnapshot {
                            accepted: vec![bad_ev],
                            rejected: Vec::new(),
                        };
                        prop_assert!(validate_reconcile_event_snapshot(&dummy_opts, &bad_acc).is_err());
                    }
                }
                // validate_reconcile_contexts_and_targets with missing plan_bindings / corrupt provenance
                prop_assert!(
                    validate_reconcile_contexts_and_targets(
                        &dummy_opts,
                        &base,
                        &empty_exec,
                        SessionId::const_new::<1>(),
                        &symbiote_runtime::EventLogSnapshot::default(),
                        &symbiote_context::ContextStore::new(),
                        EventCapacity::MAX,
                    )
                    .is_err()
                );
            }

            // Reconcile readonly error branches: corrupt event_log, unstarted rejected-only log,
            // missing contexts, corrupt artifacts dir, corrupt plan_bindings, corrupt provenance.jsonl
            if let Ok(ro_tmp) = super::super::tests::TempReconcileDir::new("prop-rec-ro-errs")
                && let Some(ro_sd) = ro_tmp.state_dir()
                && let Some(wf) = super::super::tests::two_parallel_workflow()
                && let Ok(p) = SessionPersistence::open(ro_sd.as_str())
                && let Ok((store, ctx_log, ctxs)) = p.open_session_logs::<String>()
                && let Ok(init_ctx) = Context::try_new(vec!["g".to_owned()])
            {
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    super::super::tests::ScriptedWorker::default(),
                    DeterministicEnv::new(),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                );
                prop_assert!(coord.start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    init_ctx,
                    GuardTag::const_new::<1>(),
                ).is_ok());
                prop_assert!(coord.tick().is_ok());
                prop_assert!(coord.tick().is_ok());
                prop_assert!(coord.mark_in_doubt(JobId::const_new::<1>()).is_ok());
                let ro_dir = std::path::PathBuf::from(ro_sd.as_str());
                let snap = coord.store().load_snapshot().ok();
                let st_view = snap
                    .as_ref()
                    .and_then(|s| symbiote_kernel::ExecutionState::replay(&s.accepted).ok());
                drop(coord);

                let ro_opts = ReconcileOptions {
                    state_dir: ro_sd.clone(),
                    target: ReconcileTarget::All,
                    evidence: evidence.clone(),
                    format: OutputFormat::Json,
                };
                // 1. Corrupt provenance.jsonl -> line 587 & 539
                let bad_jsonl = "{bad\n";
                let bad_json = "{bad";
                let orig_bindings = fs::read_to_string(ro_dir.join("plan_bindings.json")).unwrap_or_default();
                let loaded_ctxs = symbiote_runtime::FileContextLog::<String>::load_readonly(ro_sd.as_str()).ok();
                if let (Some(snap), Some(st_exec), Some(valid_ctxs)) = (&snap, &st_view, &loaded_ctxs) {
                    // Snapshot conflict (accepted + rejected same id) -> line 507
                    if let Some(first_acc) = snap.accepted.first() {
                        let conflict_snap = symbiote_runtime::EventLogSnapshot {
                            accepted: snap.accepted.clone(),
                            rejected: vec![first_acc.id()],
                        };
                        prop_assert!(validate_reconcile_event_snapshot(&ro_opts, &conflict_snap).is_err());
                    }
                    // validate_reconcile_snapshot error propagation (line 628)
                    prop_assert!(
                        super::super::validate_reconcile_snapshot(
                            &ro_opts,
                            &ro_dir,
                            &symbiote_runtime::EventLogSnapshot::default(),
                            valid_ctxs,
                            EventCapacity::MAX,
                        )
                        .is_err()
                    );
                    // Missing context in validate_reconcile_contexts_and_targets -> line 534
                    prop_assert!(
                        validate_reconcile_contexts_and_targets(
                            &ro_opts,
                            &ro_dir,
                            st_exec,
                            SessionId::const_new::<1>(),
                            snap,
                            &symbiote_context::ContextStore::new(),
                            EventCapacity::MAX,
                        )
                        .is_err()
                    );
                    // Invalid target in validate_reconcile_contexts_and_targets -> line 539
                    let bad_target_opts = ReconcileOptions {
                        state_dir: ro_sd.clone(),
                        target: ReconcileTarget::Job(JobId::const_new::<99>()),
                        evidence: evidence.clone(),
                        format: OutputFormat::Json,
                    };
                    prop_assert!(
                        validate_reconcile_contexts_and_targets(
                            &bad_target_opts,
                            &ro_dir,
                            st_exec,
                            SessionId::const_new::<1>(),
                            snap,
                            valid_ctxs,
                            EventCapacity::MAX,
                        )
                        .is_err()
                    );
                    // Corrupt plan_bindings.json with valid contexts -> line 538!
                    prop_assert!(fs::write(ro_dir.join("plan_bindings.json"), bad_json).is_ok());
                    prop_assert!(
                        validate_reconcile_contexts_and_targets(
                            &ro_opts,
                            &ro_dir,
                            st_exec,
                            SessionId::const_new::<1>(),
                            snap,
                            valid_ctxs,
                            EventCapacity::MAX,
                        )
                        .is_err()
                    );
                    prop_assert!(fs::write(ro_dir.join("plan_bindings.json"), &orig_bindings).is_ok());
                    // Missing referenced job artifact fails BOTH read-only (even while locked) AND under-lock!
                    if let Ok(missing_art) = symbiote_kernel::ArtifactDigest::from_bytes(b"prop-missing-art") {
                        prop_assert!(
                            crate::provenance::record_reconcile_rationale_provenance(
                                &ro_dir,
                                JobId::const_new::<1>(),
                                None,
                                &missing_art,
                            )
                            .is_ok()
                        );
                        let under_lock_art_err = super::super::validate_reconcile_snapshot(
                            &ro_opts,
                            &ro_dir,
                            snap,
                            valid_ctxs,
                            EventCapacity::MAX,
                        );
                        let is_locked_art_err = matches!(
                            under_lock_art_err,
                            Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                                if detail.contains("cannot reconcile with an unavailable reconciliation rationale artifact")
                        );
                        prop_assert!(is_locked_art_err);
                        if let Ok(ctx_lock) = fs::OpenOptions::new()
                            .read(true)
                            .append(true)
                            .open(ro_dir.join("contexts.jsonl"))
                            && ctx_lock.try_lock().is_ok()
                        {
                            let ro_art_err = reconcile_session_jobs(&ro_opts);
                            let is_ro_art_err = matches!(
                                ro_art_err,
                                Err(AppError::InvalidConfig { field: "state_dir", ref detail })
                                    if detail.contains("cannot reconcile with an unavailable reconciliation rationale artifact")
                            );
                            prop_assert!(is_ro_art_err);
                            drop(ctx_lock.unlock());
                        }
                        drop(fs::remove_file(ro_dir.join("provenance.jsonl")));
                    }
                    // Corrupt provenance.jsonl with valid contexts -> line 539!
                    prop_assert!(fs::write(ro_dir.join("provenance.jsonl"), bad_jsonl).is_ok());
                    prop_assert!(
                        validate_reconcile_contexts_and_targets(
                            &ro_opts,
                            &ro_dir,
                            st_exec,
                            SessionId::const_new::<1>(),
                            snap,
                            valid_ctxs,
                            EventCapacity::MAX,
                        )
                        .is_err()
                    );
                    prop_assert!(reconcile_session_jobs(&ro_opts).is_err());
                    drop(fs::remove_file(ro_dir.join("provenance.jsonl")));
                }

                // 2. Active lock on contexts.jsonl -> LockedReconcileError::from(StoreError) & line 771!
                if let Ok(ctx_lock) = fs::OpenOptions::new()
                    .read(true)
                    .append(true)
                    .open(ro_dir.join("contexts.jsonl"))
                    && ctx_lock.try_lock().is_ok()
                {
                    let lock_res = reconcile_session_jobs(&ro_opts);
                    let is_lock_held = matches!(
                        lock_res,
                        Err(AppError::Runtime(RuntimeError::Store(
                            symbiote_runtime::StoreError::LockHeld
                        )))
                    );
                    prop_assert!(is_lock_held);
                    drop(ctx_lock.unlock());
                }

                // 3. Corrupt plan_bindings.json -> line 586
                prop_assert!(fs::write(ro_dir.join("plan_bindings.json"), bad_json).is_ok());
                prop_assert!(reconcile_session_jobs(&ro_opts).is_err());
                prop_assert!(fs::write(ro_dir.join("plan_bindings.json"), &orig_bindings).is_ok());

                // 4. File at artifacts/ -> line 585
                drop(fs::remove_dir_all(ro_dir.join("artifacts")));
                prop_assert!(fs::write(ro_dir.join("artifacts"), "file").is_ok());
                prop_assert!(reconcile_session_jobs(&ro_opts).is_err());
                drop(fs::remove_file(ro_dir.join("artifacts")));

                // 5. Missing contexts.jsonl -> line 580
                let orig_ctx = fs::read_to_string(ro_dir.join("contexts.jsonl")).unwrap_or_default();
                drop(fs::remove_file(ro_dir.join("contexts.jsonl")));
                prop_assert!(reconcile_session_jobs(&ro_opts).is_err());
                prop_assert!(fs::write(ro_dir.join("contexts.jsonl"), &orig_ctx).is_ok());

                // 6. Corrupt event_log.jsonl -> line 568 & 579 (open_readonly / validate_session_state_readonly)
                prop_assert!(fs::write(ro_dir.join("event_log.jsonl"), bad_jsonl).is_ok());
                prop_assert!(reconcile_session_jobs(&ro_opts).is_err());

                // 7. Rejected-only event_log.jsonl (unstarted session) -> require_reconcile_session_id line 579!
                if let Ok(unstarted_tmp) = super::super::tests::TempReconcileDir::new("prop-rec-unstarted")
                    && let Some(unstarted_sd) = unstarted_tmp.state_dir()
                    && let Ok(up) = SessionPersistence::open(unstarted_sd.as_str())
                    && let Ok(mut us) = up.open_event_log()
                    && let Ok(e1) = EventId::try_new(1, 1)
                {
                    use symbiote_runtime::EventLogStore as _;
                    prop_assert!(us.persist_rejected(e1, "only rejected").is_ok());
                    drop(us);
                    let unstarted_opts = ReconcileOptions {
                        state_dir: unstarted_sd,
                        target: ReconcileTarget::All,
                        evidence: evidence.clone(),
                        format: OutputFormat::Json,
                    };
                    prop_assert!(reconcile_session_jobs(&unstarted_opts).is_err());
                }
            }

            // EventSeqExhausted (line 478) & JobIdExhausted (line 481) preflight checks!
            if let Ok(ev_tmp) = super::super::tests::TempReconcileDir::new("prop-rec-ev-exh")
                && let Some(ev_sd) = ev_tmp.state_dir()
                && let Some(wf) = super::super::tests::two_parallel_workflow()
                && let Ok(p) = SessionPersistence::open(ev_sd.as_str())
                && let Ok((store, ctx_log, ctxs)) = p.open_session_logs::<String>()
                && let Ok(init_ctx) = Context::try_new(vec!["g".to_owned()])
            {
                let j_near_max = JobId::const_new::<9_223_372_036_854_775_807>();
                let mut coord = Coordinator::with_context_sink(
                    store,
                    InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                    super::super::tests::ScriptedWorker::default(),
                    DeterministicEnv::with_initial_ids(
                        j_near_max,
                        symbiote_kernel::ScopeInstanceId::const_new::<2>(),
                        symbiote_kernel::RevisionId::const_new::<2>(),
                    ),
                    SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                    ctxs,
                    ctx_log,
                );
                prop_assert!(coord.start_session(
                    SessionId::const_new::<1>(),
                    wf,
                    init_ctx,
                    GuardTag::const_new::<1>(),
                ).is_ok());
                prop_assert!(coord.tick().is_ok());
                prop_assert!(coord.tick().is_ok());
                prop_assert!(coord.mark_in_doubt(j_near_max).is_ok());
                drop(coord);

                // JobIdExhausted on line 481!
                let job_exh = reconcile_session_jobs(&ReconcileOptions {
                    state_dir: ev_sd.clone(),
                    target: ReconcileTarget::Job(j_near_max),
                    evidence: evidence.clone(),
                    format: OutputFormat::Json,
                });
                let is_job_exh = matches!(
                    job_exh,
                    Err(AppError::Runtime(RuntimeError::Env(
                        symbiote_runtime::EnvError::JobIdExhausted
                    )))
                );
                prop_assert!(is_job_exh);

                // Now pin event sequence near limit -> EventSeqExhausted on line 478!
                if let Ok(p2) = SessionPersistence::open(ev_sd.as_str())
                    && let Ok(mut s2) = p2.open_event_log()
                    && let Ok(penultimate) = EventId::try_new(1, 9_223_372_036_854_775_806)
                {
                    use symbiote_runtime::EventLogStore as _;
                    prop_assert!(s2.persist_rejected(penultimate, "pin seq").is_ok());
                    drop(s2);
                    let ev_exh = reconcile_session_jobs(&ReconcileOptions {
                        state_dir: ev_sd,
                        target: ReconcileTarget::Job(j_near_max),
                        evidence: evidence.clone(),
                        format: OutputFormat::Json,
                    });
                    let is_ev_exh = matches!(
                        ev_exh,
                        Err(AppError::Runtime(RuntimeError::Env(
                            symbiote_runtime::EnvError::EventSeqExhausted(_)
                        )))
                    );
                    prop_assert!(is_ev_exh);
                }
            }

            let _ = ContextId::const_new::<1>();
            drop(fs::remove_dir_all(&base));
        }
    }
}
