use super::*;

#[test]
fn acknowledges_retained_versionless_pattern_ref_when_catalog_advances_v1_to_v2() {
    let checked = (|| -> Option<()> {
        let wf =
            sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]).ok()?;
        let wf_v1 = sequence(vec![CapabilityId::const_new::<10>()]).ok()?;
        let wf_v2 = sequence(vec![CapabilityId::const_new::<20>()]).ok()?;
        let pid = symbiote_atlas::PatternId::try_new("pat/expand".to_owned()).ok()?;
        let (v1, v2) = (
            symbiote_atlas::PatternVersion::const_new::<1>(),
            symbiote_atlas::PatternVersion::const_new::<2>(),
        );
        let (tag, j1) = (GuardTag::const_new::<1>(), JobId::const_new::<1>());
        let mut catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        catalog.register(symbiote_atlas::Pattern::new(pid.clone(), v1, wf_v1)).ok()?;

        let mut before = Coordinator::new(
            InMemoryEventLogStore::new(),
            catalog.clone(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        before.start_session(SessionId::const_new::<901>(), wf, Context::empty(), tag).ok()?;
        for _ in 0..2 {
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let report_v1_ref = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok-v1".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef { id: pid.clone(), version: None }),
        };
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        before.worker_mut().reports.push_back(report_v1_ref.clone());
        for _ in 0..2 {
            assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }

        let succeeded_ev = before
            .store()
            .accepted()
            .iter()
            .find(|ev| matches!(ev.payload(), Fact::JobSucceeded { job, .. } if job == &j1))?;
        assert_eq!(
            before.store().accepted_report_metadata(succeeded_ev.id())?.resolved_pattern,
            Some((pid.clone(), v1))
        );

        // Pattern advances to v2 before crash recovery.
        catalog.register(symbiote_atlas::Pattern::new(pid.clone(), v2, wf_v2.clone())).ok()?;
        let recover_with = |cat, unacked| {
            Coordinator::recover(
                before.store().clone(),
                cat,
                DurableMockWorker {
                    session: before.worker().session,
                    unacked: Some(unacked),
                    ..DurableMockWorker::default()
                },
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
                before.contexts().clone(),
            )
            .ok()
        };

        let after = recover_with(catalog.clone(), report_v1_ref.clone())?;
        assert_eq!(after.worker().unacked, None);
        assert_eq!(after.worker().acked, vec![j1]);
        assert_eq!(after.view().event_log().rejected().len(), 0);

        // Spoofed explicit v2 PatternRef fails closed and is NOT auto-acknowledged.
        let spoofed_after = recover_with(
            catalog,
            WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["ok-v1".to_owned()],
                expansion: Some(ExpansionProposal::PatternRef {
                    id: pid.clone(),
                    version: Some(v2),
                }),
            },
        )?;
        assert!(spoofed_after.worker().unacked.is_some());

        // Catalog missing historical v1 also fails closed.
        let mut v2_only_catalog = InMemoryPatternCatalog::<CapabilityId, GuardTag>::new();
        v2_only_catalog.register(symbiote_atlas::Pattern::new(pid, v2, wf_v2)).ok()?;
        let missing_v1_after = recover_with(v2_only_catalog, report_v1_ref)?;
        assert!(missing_v1_after.worker().unacked.is_some());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn redelivers_outstanding_cancels_and_skips_observed_or_terminal_jobs() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // 1. Running job with persisted CancelRequested -> recover redelivers send_cancel.
        let mut before = make_coordinator(1);
        drop(
            before
                .start_session(SessionId::const_new::<1>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        before.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(before.request_cancel(j1).ok()?);

        let recovered = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.worker().cancelled, vec![j1]);

        // 2. While CancelObserved or Cancelled is persisted, recover STILL redelivers
        //    send_cancel so a retained pre-cancel worker snapshot cannot execute
        //    queued work; once Succeeded wins a cancel race, send_cancel is skipped.
        let cancel_event = before.view().cancel_requested_event(j1)?;
        before
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));
        let recovered_observed = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered_observed.worker().cancelled, vec![j1]);

        before
            .worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled });
        assert_eq!(before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(before.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        let recovered_cancelled = Coordinator::recover(
            before.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered_cancelled.worker().cancelled, vec![j1]);

        // 3. Submitted job with persisted CancelRequested also redelivers send_cancel.
        let mut sub_before = make_coordinator(1);
        drop(
            sub_before
                .start_session(SessionId::const_new::<2>(), wf, Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(sub_before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(sub_before.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(sub_before.request_cancel(j1).ok()?);
        let recovered_sub = Coordinator::recover(
            sub_before.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            sub_before.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered_sub.worker().cancelled, vec![j1]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn worker_mut_replacement_redelivers_outstanding_cancels_before_polling() {
    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();

        let mut coord = make_running_durable_session(SessionId::const_new::<61>(), "g")?;
        let pre_cancel_worker = coord.worker().clone();
        drop(coord.request_cancel(j1).ok()?);
        assert_eq!(coord.worker().cancelled, vec![j1]);

        // Swapping in a retained pre-cancel worker from the same Session must
        // redeliver send_cancel at the start of tick before polling queued work.
        *coord.worker_mut() = pre_cancel_worker;
        assert_eq!(coord.worker().cancelled, Vec::new());
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(coord.worker().cancelled, vec![j1]);

        // Subsequent tick without another worker_mut does not resend cancel.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(coord.worker().cancelled, vec![j1]);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn recovers_unacknowledged_worker_report_into_direct_command_guard() {
    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let evidence = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<21>());
        let mut coord = make_running_durable_session(SessionId::const_new::<62>(), "g")?;
        let bogus_ev = EventId::try_new(9, 1).ok()?;
        coord
            .worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event: bogus_ev });
        // Simulate poll_durable_report succeeded before crash/persist failure.
        assert_eq!(
            coord.worker_mut().poll_durable_report(),
            Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event: bogus_ev })
        );

        // Direct command guard detects unacknowledged report even when pending_report is None.
        assert_eq!(coord.request_cancel(j1), Err(RuntimeError::PendingWorkerReport(j1)));

        // Recovering with the retained worker re-seeds pending_report and blocks
        // direct commands ahead of the first recovered tick.
        let mut recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            coord.worker().clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.request_cancel(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(recovered.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(
            recovered.record_retry_evidence(j1, evidence),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(
            recovered.retry_job(j1, EventId::try_new(1, 1).ok()?),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert!(recovered.request_cancel(j1).is_ok());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn reconciles_already_persisted_cancel_ack_and_terminal_reports_on_recovery() {
    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();

        // 1. Crash window between persisting CancelAcknowledged and calling
        //    acknowledge_report: recovery acknowledges CancelAcknowledged cleanly
        //    so next tick processes queued Failed(Cancelled) with zero refusals.
        let mut c1 = make_running_durable_session(SessionId::const_new::<63>(), "g1")?;
        let cancel_event = c1.request_cancel(j1).ok()?.id();
        c1.worker_mut()
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event });
        c1.worker_mut()
            .reports
            .push_back(WorkerReport::Failed { job: j1, reason: FailureKind::Cancelled });
        let mut worker_before_ack = c1.worker().clone();
        assert_eq!(
            worker_before_ack.poll_durable_report(),
            Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event })
        );
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c1.view().job(j1).map(JobRecord::phase), Some(JobPhase::CancelObserved));

        let mut rec1 = Coordinator::recover(
            c1.store().clone(),
            InMemoryPatternCatalog::new(),
            worker_before_ack,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c1.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec1.worker().unacknowledged_report(), None);
        assert_eq!(rec1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(rec1.view().job(j1).map(JobRecord::phase), Some(JobPhase::Cancelled));
        assert_eq!(rec1.store().rejected_reasons(), &[]);

        // 2. Crash window between persisting JobSucceeded and acknowledge_report.
        let mut c2 = make_running_durable_session(SessionId::const_new::<64>(), "g2")?;
        let succ = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["done".to_owned()],
            expansion: None,
        };
        c2.worker_mut().reports.push_back(succ.clone());
        let mut w2_before_ack = c2.worker().clone();
        assert_eq!(w2_before_ack.poll_durable_report(), Some(succ));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let mut rec2 = Coordinator::recover(
            c2.store().clone(),
            InMemoryPatternCatalog::new(),
            w2_before_ack,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c2.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec2.worker().unacknowledged_report(), None);
        assert_eq!(rec2.tick().map(|o| o.kind()), Ok(TickKind::Completed));
        assert_eq!(rec2.store().rejected_reasons(), &[]);

        // 3. Crash window between persisting JobFailed(TimedOut) and acknowledge_report.
        let mut c3 = make_running_durable_session(SessionId::const_new::<65>(), "g3")?;
        let failed = WorkerReport::Failed { job: j1, reason: FailureKind::TimedOut };
        c3.worker_mut().reports.push_back(failed.clone());
        let mut w3_before_ack = c3.worker().clone();
        assert_eq!(w3_before_ack.poll_durable_report(), Some(failed));
        assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let mut rec3 = Coordinator::recover(
            c3.store().clone(),
            InMemoryPatternCatalog::new(),
            w3_before_ack,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c3.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec3.worker().unacknowledged_report(), None);
        assert_eq!(rec3.tick().map(|o| o.kind()), Ok(TickKind::Idle));
        assert_eq!(rec3.store().rejected_reasons(), &[]);

        // 4. Stale mismatched report (CancelAcknowledged after JobSucceeded) is NOT
        //    auto-acknowledged and still surfaces as ReportRefused.
        let mut w2_stale = c2.worker().clone();
        let bogus_ev = EventId::try_new(9, 2).ok()?;
        w2_stale
            .reports
            .push_back(WorkerReport::CancelAcknowledged { job: j1, cancel_event: bogus_ev });
        assert_eq!(
            w2_stale.poll_durable_report(),
            Some(WorkerReport::CancelAcknowledged { job: j1, cancel_event: bogus_ev })
        );
        let mut rec_stale = Coordinator::recover(
            c2.store().clone(),
            InMemoryPatternCatalog::new(),
            w2_stale,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c2.contexts().clone(),
        )
        .ok()?;
        assert!(rec_stale.worker().unacknowledged_report().is_some());
        assert_eq!(rec_stale.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn reconciles_validation_rejected_success_and_worker_mut_hot_swap() {
    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();

        // Crash window after Succeeded translated to JobFailed(ValidationRejected)
        // (missing PatternRef) before acknowledge_report.
        let mut c5 = make_running_durable_session(SessionId::const_new::<66>(), "g5")?;
        let missing_ref = ExpansionProposal::PatternRef {
            id: PatternId::try_new("missing/ref".to_owned()).ok()?,
            version: None,
        };
        let invalid_succ = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["bad".to_owned()],
            expansion: Some(missing_ref),
        };
        c5.worker_mut().reports.push_back(invalid_succ.clone());
        let mut w5_before_ack = c5.worker().clone();
        assert_eq!(w5_before_ack.poll_durable_report(), Some(invalid_succ));
        assert_eq!(c5.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c5.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));

        // Unsequenced fresh recovery MUST fail closed without exact original-report
        // evidence (never auto-acknowledge ValidationRejected on digest alone).
        let mut rec5 = Coordinator::recover(
            c5.store().clone(),
            InMemoryPatternCatalog::new(),
            w5_before_ack.clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c5.contexts().clone(),
        )
        .ok()?;
        assert!(rec5.worker().unacknowledged_report().is_some());
        assert_eq!(rec5.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(rec5.store().rejected_reasons().len(), 1);

        // Hot-swapping a crash-before-ack worker via worker_mut retains exact in-memory
        // original-report evidence and reconciles cleanly with zero refusals.
        *c5.worker_mut() = w5_before_ack;
        assert_eq!(c5.tick().map(|o| o.kind()), Ok(TickKind::Idle));
        assert_eq!(c5.worker().unacknowledged_report(), None);
        assert_eq!(c5.store().rejected_reasons(), &[]);

        // Distinct valid stale Succeeded after ValidationRejected must NOT be
        // silently acknowledged on recovery; it must surface as ReportRefused.
        let mut w5_stale_valid = c5.worker().clone();
        let stale_valid = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        };
        w5_stale_valid.reports.push_back(stale_valid.clone());
        assert_eq!(w5_stale_valid.poll_durable_report(), Some(stale_valid));
        let mut rec_stale_valid = Coordinator::recover(
            c5.store().clone(),
            InMemoryPatternCatalog::new(),
            w5_stale_valid,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c5.contexts().clone(),
        )
        .ok()?;
        assert!(rec_stale_valid.worker().unacknowledged_report().is_some());
        assert_eq!(rec_stale_valid.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        assert_eq!(rec_stale_valid.store().rejected_reasons().len(), 1);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn reconciles_only_exact_pattern_ref_expansion_on_recovery() {
    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let mut catalog = InMemoryPatternCatalog::new();
        let pid_a = PatternId::try_new("pat/a".to_owned()).ok()?;
        let pid_b = PatternId::try_new("pat/b".to_owned()).ok()?;
        let child_a = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
        let child_b = sequence(vec![CapabilityId::const_new::<3>()]).ok()?;
        catalog
            .register(Pattern::new(pid_a.clone(), PatternVersion::const_new::<1>(), child_a))
            .ok()?;
        catalog
            .register(Pattern::new(pid_b.clone(), PatternVersion::const_new::<1>(), child_b))
            .ok()?;

        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            catalog.clone(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<67>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let succ_a = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef { id: pid_a, version: None }),
        };
        coord.worker_mut().reports.push_back(succ_a.clone());
        let mut w_same = coord.worker().clone();
        assert_eq!(w_same.poll_durable_report(), Some(succ_a));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Exact matching PatternRef reconciles cleanly with zero refusals.
        let rec_same = Coordinator::recover(
            coord.store().clone(),
            catalog.clone(),
            w_same,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec_same.worker().unacknowledged_report(), None);

        // Distinct PatternRef (pat/b != pat/a) is NOT auto-acknowledged and refuses.
        let mut w_diff = coord.worker().clone();
        let succ_b = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef { id: pid_b, version: None }),
        };
        w_diff.reports.push_back(succ_b.clone());
        assert_eq!(w_diff.poll_durable_report(), Some(succ_b));
        let mut rec_diff = Coordinator::recover(
            coord.store().clone(),
            catalog,
            w_diff,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert!(rec_diff.worker().unacknowledged_report().is_some());
        assert_eq!(rec_diff.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn distinguishes_identical_workflow_pattern_refs_and_inline_on_recovery() {
    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let mut catalog = InMemoryPatternCatalog::new();
        let pid_a = PatternId::try_new("pat/a".to_owned()).ok()?;
        let pid_b = PatternId::try_new("pat/b".to_owned()).ok()?;
        let shared_child = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
        catalog
            .register(Pattern::new(
                pid_a.clone(),
                PatternVersion::const_new::<1>(),
                shared_child.clone(),
            ))
            .ok()?;
        catalog
            .register(Pattern::new(
                pid_b.clone(),
                PatternVersion::const_new::<1>(),
                shared_child.clone(),
            ))
            .ok()?;

        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            catalog.clone(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(coord.start_session(SessionId::const_new::<68>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let succ_a = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["ok".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef { id: pid_a, version: None }),
        };
        coord.worker_mut().reports.push_back(succ_a);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // pat/b resolves to the identical workflow, yet must NOT be auto-acknowledged.
        for mismatch in [
            WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["ok".to_owned()],
                expansion: Some(ExpansionProposal::PatternRef { id: pid_b.clone(), version: None }),
            },
            WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["ok".to_owned()],
                expansion: Some(ExpansionProposal::Inline(shared_child.clone())),
            },
        ] {
            let mut w_other = coord.worker().clone();
            w_other.reports.push_back(mismatch.clone());
            assert_eq!(w_other.poll_durable_report(), Some(mismatch));
            let mut rec = Coordinator::recover(
                coord.store().clone(),
                catalog.clone(),
                w_other,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                coord.contexts().clone(),
            )
            .ok()?;
            assert!(rec.worker().unacknowledged_report().is_some());
            assert_eq!(rec.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn distinguishes_validation_rejected_causes_and_recognizes_context_sink_fallback() {
    struct PermanentOversizeSink {
        reject_non_empty: bool,
    }

    impl crate::event_store::ContextStoreSink<String> for PermanentOversizeSink {
        fn persist_context(
            &mut self,
            _id: symbiote_context::ContextId,
            context: &Context<String>,
        ) -> Result<(), StoreError> {
            if self.reject_non_empty && !context.items().is_empty() {
                return Err(StoreError::RecordTooLarge { actual: 9999, limit: 1024 });
            }
            Ok(())
        }
    }

    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();

        // 1. Distinct missing PatternRefs must not match each other's ValidationRejected.
        let mut c1 = make_running_durable_session(SessionId::const_new::<69>(), "v1")?;
        let missing_a = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["bad".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef {
                id: PatternId::try_new("missing/a".to_owned()).ok()?,
                version: None,
            }),
        };
        let missing_b = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["bad".to_owned()],
            expansion: Some(ExpansionProposal::PatternRef {
                id: PatternId::try_new("missing/b".to_owned()).ok()?,
                version: None,
            }),
        };
        c1.worker_mut().reports.push_back(missing_a);
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let mut w_other_missing = c1.worker().clone();
        w_other_missing.reports.push_back(missing_b.clone());
        assert_eq!(w_other_missing.poll_durable_report(), Some(missing_b));
        let mut rec_other = Coordinator::recover(
            c1.store().clone(),
            InMemoryPatternCatalog::new(),
            w_other_missing,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c1.contexts().clone(),
        )
        .ok()?;
        assert!(rec_other.worker().unacknowledged_report().is_some());
        assert_eq!(rec_other.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

        // 2. Permanent context-sink RecordTooLarge fallback IS recognized on recovery.
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut c2 = Coordinator::with_context_sink(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
            PermanentOversizeSink { reject_non_empty: true },
        );
        drop(c2.start_session(SessionId::const_new::<70>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        c2.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let oversized_succ = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["too-large".to_owned()],
            expansion: None,
        };
        c2.worker_mut().reports.push_back(oversized_succ.clone());
        let mut w_before_ack = c2.worker().clone();
        assert_eq!(w_before_ack.poll_durable_report(), Some(oversized_succ));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c2.view().job(j1).map(JobRecord::phase), Some(JobPhase::Failed));

        // Unsequenced fresh recovery fails closed without exact original-report evidence.
        let mut rec_perm = Coordinator::recover_with_context_sink(
            c2.store().clone(),
            InMemoryPatternCatalog::new(),
            w_before_ack.clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c2.contexts().clone(),
            PermanentOversizeSink { reject_non_empty: false },
        )
        .ok()?;
        assert!(rec_perm.worker().unacknowledged_report().is_some());
        assert_eq!(rec_perm.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));

        // Same-process hot-swap retains exact in-memory report evidence and auto-acks.
        *c2.worker_mut() = w_before_ack;
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Idle));
        assert_eq!(c2.worker().unacknowledged_report(), None);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn reconciles_persisted_started_and_reconciled_idempotently() {
    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

        // 1. Crash after persisting JobRunning (Started) + CancelRequested before ack.
        let mut c1 = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        drop(c1.start_session(SessionId::const_new::<68>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        c1.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        let mut w1_unacked = c1.worker().clone();
        assert_eq!(w1_unacked.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(c1.request_cancel(j1).ok()?);
        let rec1 = Coordinator::recover(
            c1.store().clone(),
            InMemoryPatternCatalog::new(),
            w1_unacked,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c1.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec1.worker().unacknowledged_report(), None);
        assert_eq!(rec1.store().rejected_reasons(), &[]);

        // 2. Crash after Reconciled (InDoubt -> Running): Reconciled reconciles
        //    idempotently, while stale Started is NOT auto-acknowledged.
        let mut c2 = make_running_durable_session(SessionId::const_new::<69>(), "g")?;
        c2.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        c2.worker_mut().reports.push_back(WorkerReport::Reconciled { job: j1 });
        let mut w3_rec = c2.worker().clone();
        assert_eq!(w3_rec.poll_durable_report(), Some(WorkerReport::Reconciled { job: j1 }));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let rec3 = Coordinator::recover(
            c2.store().clone(),
            InMemoryPatternCatalog::new(),
            w3_rec,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c2.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec3.worker().unacknowledged_report(), None);

        let mut w3_stale_started = c2.worker().clone();
        w3_stale_started.reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(w3_stale_started.poll_durable_report(), Some(WorkerReport::Started { job: j1 }));
        let mut rec3_stale = Coordinator::recover(
            c2.store().clone(),
            InMemoryPatternCatalog::new(),
            w3_stale_started,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c2.contexts().clone(),
        )
        .ok()?;
        assert!(rec3_stale.worker().unacknowledged_report().is_some());
        assert_eq!(rec3_stale.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn reconciles_persisted_retry_evidence_idempotently() {
    let checked = (|| -> Option<()> {
        let j1 = JobId::const_new::<1>();
        let mut c2 = make_running_durable_session(SessionId::const_new::<70>(), "g")?;
        c2.worker_mut().reports.push_back(WorkerReport::InDoubt { job: j1 });
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let ev1 = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
        let ev2 = RetrySafetyEvidence::explicit_policy(RetryWitnessId::const_new::<2>());
        c2.worker_mut().reports.push_back(WorkerReport::RetryEvidence { job: j1, evidence: ev1 });
        let mut w2_same = c2.worker().clone();
        assert_eq!(
            w2_same.poll_durable_report(),
            Some(WorkerReport::RetryEvidence { job: j1, evidence: ev1 })
        );
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let count_before = c2.view().event_log().accepted().len();

        // Identical RetryEvidence reconciles without duplicating Fact::RetryEvidenceRecorded.
        let rec2_same = Coordinator::recover(
            c2.store().clone(),
            InMemoryPatternCatalog::new(),
            w2_same,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c2.contexts().clone(),
        )
        .ok()?;
        assert_eq!(rec2_same.worker().unacknowledged_report(), None);
        assert_eq!(rec2_same.view().event_log().accepted().len(), count_before);

        // Distinct RetryEvidence is NOT auto-acknowledged and still records cleanly.
        let mut w2_diff = c2.worker().clone();
        w2_diff.reports.push_back(WorkerReport::RetryEvidence { job: j1, evidence: ev2 });
        assert_eq!(
            w2_diff.poll_durable_report(),
            Some(WorkerReport::RetryEvidence { job: j1, evidence: ev2 })
        );
        let mut rec2_diff = Coordinator::recover(
            c2.store().clone(),
            InMemoryPatternCatalog::new(),
            w2_diff,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c2.contexts().clone(),
        )
        .ok()?;
        assert!(rec2_diff.worker().unacknowledged_report().is_some());
        assert_eq!(rec2_diff.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn rejects_dirty_unbound_worker_on_start_session_tick_and_recover() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // Dirty unbound worker holding an unacknowledged report from foreign work.
        let mut dirty = DurableMockWorker::default();
        dirty.reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["foreign".to_owned()],
            expansion: None,
        });
        assert!(dirty.poll_durable_report().is_some());
        assert_eq!(dirty.session_binding(), None);

        // Unstarted Coordinator rejects both tick and start_session without writing EventLogStore.
        let mut unstarted = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            dirty.clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        assert_eq!(unstarted.tick(), Err(RuntimeError::DirtyUnboundWorker { expected: None }));
        assert_eq!(
            unstarted.start_session(SessionId::const_new::<70>(), wf, Context::empty(), tag,),
            Err(RuntimeError::DirtyUnboundWorker { expected: None })
        );
        assert_eq!(unstarted.store().accepted(), []);
        assert_eq!(unstarted.worker().session_binding(), None);

        // Coordinator::recover rejects dirty unbound worker with expected SessionBinding.
        let running = make_running_durable_session(SessionId::const_new::<71>(), "g")?;
        let expected = running.session_binding()?;
        let rec_err = Coordinator::recover(
            running.store().clone(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            dirty,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            running.contexts().clone(),
        );
        assert_eq!(
            rec_err.err(),
            Some(RuntimeError::DirtyUnboundWorker { expected: Some(expected) })
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn rejects_cross_session_worker_across_recover_worker_mut_and_unstarted_coord() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // Exercise both distinct SessionIds (41 vs 42) and equal SessionIds (42 vs 42)
        // with different initial Contexts.
        for session_a in [SessionId::const_new::<41>(), SessionId::const_new::<42>()] {
            let mut a = make_running_durable_session(session_a, "goal-A")?;
            a.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["result-A".to_owned()],
                expansion: None,
            });
            assert!(matches!(
                a.worker_mut().poll_durable_report(),
                Some(WorkerReport::Succeeded { job, .. }) if job == j1
            ));
            let binding_a = a.session_binding()?;
            assert_eq!(a.worker().session_binding(), Some(binding_a));

            let mut b = make_running_durable_session(SessionId::const_new::<42>(), "goal-B")?;
            drop(b.request_cancel(j1).ok()?);
            let binding_b = b.session_binding()?;
            assert_ne!(binding_a, binding_b);

            let foreign_worker = a.worker().clone();
            let expected_mismatch = RuntimeError::WorkerSessionMismatch {
                expected: Some(binding_b),
                actual: binding_a,
            };
            let mismatch = Coordinator::recover(
                b.store().clone(),
                InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
                foreign_worker.clone(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                b.contexts().clone(),
            );
            assert_eq!(mismatch.err(), Some(expected_mismatch.clone()));

            let mut b_rec = Coordinator::recover(
                b.store().clone(),
                InMemoryPatternCatalog::new(),
                DurableMockWorker::default(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                b.contexts().clone(),
            )
            .ok()?;
            *b_rec.worker_mut() = foreign_worker.clone();
            assert_eq!(b_rec.tick(), Err(expected_mismatch.clone()));
            assert_eq!(b_rec.request_cancel(j1), Err(expected_mismatch.clone()));
            assert_eq!(b_rec.mark_in_doubt(j1), Err(expected_mismatch));
            assert!(b_rec.worker().unacked.is_some());
            assert_eq!(b_rec.worker().acked, vec![j1]);
            assert_eq!(b_rec.worker().cancelled, Vec::new());

            let mut unstarted = Coordinator::new(
                InMemoryEventLogStore::new(),
                InMemoryPatternCatalog::new(),
                foreign_worker.clone(),
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ContextStore::new(),
            );
            let expected_unstarted =
                RuntimeError::WorkerSessionMismatch { expected: None, actual: binding_a };
            assert_eq!(unstarted.tick(), Err(expected_unstarted.clone()));
            assert_eq!(
                unstarted.start_session(
                    SessionId::const_new::<99>(),
                    wf.clone(),
                    Context::empty(),
                    tag,
                ),
                Err(expected_unstarted)
            );

            let mut a_rec = Coordinator::recover(
                a.store().clone(),
                InMemoryPatternCatalog::new(),
                foreign_worker,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                a.contexts().clone(),
            )
            .ok()?;
            assert_eq!(a_rec.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            assert_eq!(a_rec.tick().map(|o| o.kind()), Ok(TickKind::Completed));
            assert_eq!(a_rec.worker().acked, vec![j1, j1]);
        }
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Debug, Clone)]
pub(in crate::coordinator) struct EqCountingItem {
    value: u32,
    eq_count: std::sync::Arc<core::sync::atomic::AtomicUsize>,
}

impl PartialEq for EqCountingItem {
    fn eq(&self, other: &Self) -> bool {
        self.eq_count.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        self.value == other.value
    }
}

impl Eq for EqCountingItem {}

impl core::hash::Hash for EqCountingItem {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.value.hash(state);
    }
}

impl symbiote_context::ContextItemBytes for EqCountingItem {
    fn context_item_bytes(&self) -> usize {
        core::mem::size_of::<u32>()
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        self.value.feed_canonical_bytes(sink);
    }
}

#[derive(Debug, Default)]
pub(in crate::coordinator) struct EqCountingWorker {
    pub(in crate::coordinator) dispatched: Vec<DispatchedJob<EqCountingItem>>,
    reports: VecDeque<WorkerReport<EqCountingItem>>,
}

impl WorkerPort<EqCountingItem> for EqCountingWorker {
    fn dispatch(&mut self, job: DispatchedJob<EqCountingItem>) -> Result<(), WorkerError> {
        self.dispatched.push(job);
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

    fn producer_provenance(
        &self,
        _job: &DispatchedJob<EqCountingItem>,
    ) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<EqCountingItem>> {
        self.reports.pop_front()
    }

    impl_unit_stateless_worker_tail!(EqCountingItem);
}

fn build_prefix_fork_join_workflow(
    prefix_steps: usize,
) -> Option<WorkflowNet<CapabilityId, GuardTag>> {
    let mut places = Vec::new();
    let mut transitions = Vec::new();
    let mut next_place = 1u16;
    let mut next_tr = 1u16;
    let mut alloc_place = || -> Option<PlaceId> {
        let p = PlaceId::try_from_u16(next_place)?;
        next_place = next_place.checked_add(1)?;
        places.push(p);
        Some(p)
    };
    let mut alloc_tr = || -> Option<TransitionId> {
        let t = TransitionId::try_from_u16(next_tr)?;
        next_tr = next_tr.checked_add(1)?;
        Some(t)
    };
    let p_entry = alloc_place()?;
    let mut cursor = p_entry;
    for _ in 0..prefix_steps {
        let p_next = alloc_place()?;
        let tr_id = alloc_tr()?;
        let tr = Transition::try_atomic(
            tr_id,
            vec![InputPort::dependency(cursor, None)],
            vec![p_next],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        transitions.push(tr);
        cursor = p_next;
    }
    let p_left_in = alloc_place()?;
    let p_right_in = alloc_place()?;
    let p_left_out = alloc_place()?;
    let p_right_out = alloc_place()?;
    let p_exit = alloc_place()?;
    let fork_tr = Transition::try_atomic(
        alloc_tr()?,
        vec![InputPort::dependency(cursor, None)],
        vec![p_left_in, p_right_in],
        CapabilityId::const_new::<1>(),
    )
    .ok()?;
    let left_tr = Transition::try_atomic(
        alloc_tr()?,
        vec![InputPort::dependency(p_left_in, None)],
        vec![p_left_out],
        CapabilityId::const_new::<2>(),
    )
    .ok()?;
    let right_tr = Transition::try_atomic(
        alloc_tr()?,
        vec![InputPort::dependency(p_right_in, None)],
        vec![p_right_out],
        CapabilityId::const_new::<3>(),
    )
    .ok()?;
    let join_tr = Transition::try_atomic(
        alloc_tr()?,
        vec![InputPort::dependency(p_left_out, None), InputPort::dependency(p_right_out, None)],
        vec![p_exit],
        CapabilityId::const_new::<4>(),
    )
    .ok()?;
    transitions.extend([fork_tr, left_tr, right_tr, join_tr]);
    let net = PetriNet::try_new(places, transitions).ok()?;
    WorkflowNet::try_new(net, p_entry, p_exit, Vec::new()).ok()
}

pub(in crate::coordinator) fn run_prefix_fork_join_to_created_join(
    prefix_steps: usize,
) -> Option<(
    InMemoryEventLogStore,
    ContextStore<EqCountingItem>,
    JobId,
    std::sync::Arc<core::sync::atomic::AtomicUsize>,
)> {
    let eq_count = std::sync::Arc::new(core::sync::atomic::AtomicUsize::new(0));
    let wf = build_prefix_fork_join_workflow(prefix_steps)?;
    let tag = GuardTag::const_new::<1>();
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        EqCountingWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
        ContextStore::<EqCountingItem>::new(),
    );
    let seed = Context::try_new(vec![EqCountingItem {
        value: 0,
        eq_count: std::sync::Arc::clone(&eq_count),
    }])
    .ok()?;
    drop(coord.start_session(SessionId::const_new::<91>(), wf, seed, tag).ok()?);
    let total_pre_join_jobs = prefix_steps + 3;
    let mut next_val = 1u32;
    let mut dispatched_idx = 0usize;
    for _ in 0..(total_pre_join_jobs * 4) {
        if coord.worker().dispatched.len() > dispatched_idx {
            let job = coord.worker().dispatched[dispatched_idx].job_id;
            dispatched_idx += 1;
            let item =
                EqCountingItem { value: next_val, eq_count: std::sync::Arc::clone(&eq_count) };
            next_val += 1;
            coord.worker_mut().reports.push_back(WorkerReport::Started { job });
            coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
                job,
                outcome: tag,
                context_delta: vec![item],
                expansion: None,
            });
        }
        drop(coord.tick().ok()?);
    }
    // One more tick creates the 2-branch join job without dispatching it yet.
    let join_job = loop {
        let out = coord.tick().ok()?;
        if let TickOutcome::Progressed(acc) = out
            && let Fact::JobCreated { job, .. } = acc.payload()
            && job.as_u64() > u64::try_from(total_pre_join_jobs).ok()?
        {
            break *job;
        }
    };
    Some((coord.store().clone(), coord.contexts().clone(), join_job, eq_count))
}

#[test]
fn retains_verified_provenance_cache_across_recovery() {
    let checked = (|| -> Option<()> {
        let (store, contexts, join_job, eq_count) = run_prefix_fork_join_to_created_join(3)?;
        let mut recovered = Coordinator::recover(
            store,
            InMemoryPatternCatalog::new(),
            EqCountingWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            contexts,
        )
        .ok()?;

        eq_count.store(0, core::sync::atomic::Ordering::SeqCst);
        assert_eq!(recovered.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(eq_count.load(core::sync::atomic::Ordering::SeqCst), 0);
        let dispatched = recovered.worker().dispatched.first()?;
        assert_eq!(dispatched.job_id, join_job);
        let recovered_input = dispatched.input.context().clone();

        let unchecked =
            symbiote_kernel::ExecutionState::replay(recovered.view().event_log().accepted())
                .ok()?;
        eq_count.store(0, core::sync::atomic::Ordering::SeqCst);
        let unchecked_input =
            unchecked.derive_effective_input(join_job, recovered.contexts()).ok()?;
        assert!(eq_count.load(core::sync::atomic::Ordering::SeqCst) > 0);
        assert_eq!(recovered_input, *unchecked_input.context());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn preserves_error_precedence_for_valid_conflict_structural_error_and_tampered_context() {
    struct StaticSnapshotStore(EventLogSnapshot);

    impl EventLogStore for StaticSnapshotStore {
        fn persist_accepted(
            &mut self,
            _event: &symbiote_event_log::Accepted<Fact>,
        ) -> Result<(), StoreError> {
            Ok(())
        }

        fn persist_rejected(
            &mut self,
            _event_id: EventId,
            _reason: &str,
        ) -> Result<(), StoreError> {
            Ok(())
        }

        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            Ok(self.0.clone())
        }
    }

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let mut coord = make_coordinator(1);
        let acc = coord
            .start_session(SessionId::const_new::<92>(), wf.clone(), Context::empty(), tag)
            .ok()?;

        // 1. Valid contexts + conflicting rejected ID fails with SnapshotConflict.
        let conflict_with_ctx = StaticSnapshotStore(EventLogSnapshot {
            accepted: vec![acc.clone()],
            rejected: vec![acc.id()],
        });
        let res_conflict = Coordinator::recover(
            conflict_with_ctx,
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        );
        assert_eq!(res_conflict.err(), Some(RuntimeError::SnapshotConflict(acc.id())));

        // 2. Missing context on Fact 0 + structural duplicate SessionStarted on Fact 1
        // preserves structural KernelError precedence over IncompleteContextRecovery.
        let mut env2 = DeterministicEnv::new();
        let _ = crate::env::RuntimeEnv::next_event_id(&mut env2, COORDINATOR_PRODUCER);
        let mut coord2 = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::<CapabilityId, GuardTag>::new(),
            MockWorker::default(),
            env2,
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        let dup_acc =
            coord2.start_session(SessionId::const_new::<92>(), wf, Context::empty(), tag).ok()?;
        let structural_and_missing = StaticSnapshotStore(EventLogSnapshot {
            accepted: vec![acc.clone(), dup_acc.clone()],
            rejected: Vec::new(),
        });
        let res_structural = Coordinator::recover(
            structural_and_missing,
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        assert_eq!(
            res_structural.err(),
            Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
        );

        // 3. Structural error with valid contexts surfaces directly from replay_with_contexts.
        let structural_with_ctx = StaticSnapshotStore(EventLogSnapshot {
            accepted: vec![acc, dup_acc],
            rejected: Vec::new(),
        });
        let res_direct = Coordinator::recover(
            structural_with_ctx,
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            coord.contexts().clone(),
        );
        assert_eq!(
            res_direct.err(),
            Some(RuntimeError::Kernel(KernelError::SessionAlreadyStarted))
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn snapshot_conflict_precedes_non_monotonic_job_output_during_recovery() {
    use symbiote_context::ContextId;

    struct StaticSnapshotStore(EventLogSnapshot);

    impl EventLogStore for StaticSnapshotStore {
        fn persist_accepted(
            &mut self,
            _event: &symbiote_event_log::Accepted<Fact>,
        ) -> Result<(), StoreError> {
            Ok(())
        }

        fn persist_rejected(
            &mut self,
            _event_id: EventId,
            _reason: &str,
        ) -> Result<(), StoreError> {
            Ok(())
        }

        fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
            Ok(self.0.clone())
        }
    }

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = make_coordinator(1);
        let start = coord
            .start_session(
                SessionId::const_new::<94>(),
                wf,
                Context::try_new(vec!["a".to_owned()]).ok()?,
                tag,
            )
            .ok()?;
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["b".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let accepted = coord.view().event_log().accepted().to_vec();
        let bad_contexts = ContextStore::from_entries([
            (ContextId::const_new::<1>(), Context::try_new(vec!["a".to_owned()]).ok()?),
            (ContextId::const_new::<2>(), Context::try_new(vec!["bad".to_owned()]).ok()?),
        ])
        .ok()?;

        // SnapshotConflict must take precedence over JobOutputNotMonotonic.
        let both_broken = StaticSnapshotStore(EventLogSnapshot {
            accepted: accepted.clone(),
            rejected: vec![start.id()],
        });
        let res_conflict = Coordinator::recover(
            both_broken,
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            bad_contexts.clone(),
        );
        assert_eq!(res_conflict.err(), Some(RuntimeError::SnapshotConflict(start.id())));

        // Without the rejected-ID collision, JobOutputNotMonotonic surfaces cleanly.
        let non_mono_only =
            StaticSnapshotStore(EventLogSnapshot { accepted, rejected: Vec::new() });
        let res_non_mono = Coordinator::recover(
            non_mono_only,
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            bad_contexts,
        );
        assert_eq!(
            res_non_mono.err(),
            Some(RuntimeError::Kernel(KernelError::JobOutputNotMonotonic {
                job: j1,
                output_context_id: ContextId::const_new::<2>(),
            }))
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
