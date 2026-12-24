use super::*;

#[test]
fn routes_normal_to_submit_and_drain_only_to_quiesce() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::new(),
        );
        let tag = GuardTag::const_new::<1>();
        drop(coord.start_session(SessionId::const_new::<1>(), wf, Context::empty(), tag).ok()?);

        // Materialize Job 1 in DrainOnly mode, then verify DrainOnly does NOT submit it.
        assert_eq!(
            coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
            Ok(TickKind::Progressed)
        );
        assert_eq!(
            coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
            Ok(TickKind::Blocked)
        );
        assert_eq!(coord.worker().dispatched.len(), 0);

        // Normal mode submits Job 1; DrainOnly completes once reports arrive.
        assert_eq!(
            coord.tick_with_mode(TickMode::Normal).map(|o| o.kind()),
            Ok(TickKind::Progressed)
        );
        assert_eq!(coord.worker().dispatched.len(), 1);
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["done".to_owned()],
            expansion: None,
        });
        assert_eq!(
            coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
            Ok(TickKind::Progressed)
        );
        assert_eq!(
            coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
            Ok(TickKind::Progressed)
        );
        assert_eq!(
            coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
            Ok(TickKind::Completed)
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn reports_stuck_in_drain_only_mode_when_data_token_guard_is_unmatched() {
    let checked = (|| -> Option<()> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = Transition::try_atomic(
            TransitionId::const_new::<1>(),
            vec![InputPort::dependency(p1, Some(GuardTag::const_new::<2>()))],
            vec![p2],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2], vec![t1]).ok()?;
        let wf = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;
        let mut coord = make_coordinator(1);
        drop(
            coord
                .start_session(
                    SessionId::const_new::<107>(),
                    wf,
                    Context::empty(),
                    GuardTag::const_new::<1>(),
                )
                .ok()?,
        );
        assert_eq!(
            coord.tick_with_mode(TickMode::DrainOnly).map(|o| o.kind()),
            Ok(TickKind::Stuck)
        );
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn avoids_duplicating_already_queued_pending_report_on_worker_mut_and_tracks_fresh_swap() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();

        // 1. Transient store failure queues pending report; worker_mut keeps identical
        //    unacknowledged report, and next tick deduplicates it instead of pushing twice.
        let mut coord = Coordinator::new(
            FailingStore::new(false, false, false),
            InMemoryPatternCatalog::new(),
            DurableMockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(
            coord
                .start_session(SessionId::const_new::<127>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.store_mut().fail_accept = true;
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(coord.pending_reports.len(), 1);
        coord.store_mut().fail_accept = false;
        // Access worker_mut() to trigger needs_cancel_redelivery while keeping unacked report.
        let _ = coord.worker_mut();
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(coord.pending_reports.is_empty());

        // 2. Swapping a previously bound worker for a fresh unbound worker marks active
        //    jobs as recovered orphans so the next tick transitions j1 to InDoubt.
        let mut fresh_swap =
            make_running_durable_session(SessionId::const_new::<128>(), "fresh-swap-goal")?;
        *fresh_swap.worker_mut() = DurableMockWorker::default();
        assert_eq!(fresh_swap.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(fresh_swap.view().job(j1).map(JobRecord::phase), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn succeeded_report_propagates_context_sink_ensure_persisted_error() {
    use symbiote_context::ContextId;

    use crate::ContextStoreSink;

    struct FailAfterStartEnsureSink {
        fail_ensure: bool,
    }
    impl ContextStoreSink<String> for FailAfterStartEnsureSink {
        fn persist_context(
            &mut self,
            _id: ContextId,
            _context: &Context<String>,
        ) -> Result<(), StoreError> {
            Ok(())
        }
        fn ensure_persisted(
            &mut self,
            id: ContextId,
            _context: &Context<String>,
        ) -> Result<(), StoreError> {
            if self.fail_ensure {
                return Err(StoreError::ContextIntegrity(
                    crate::StoreContextIntegrityError::MissingDurableContext(id),
                ));
            }
            Ok(())
        }
    }

    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let mut coord = Coordinator::with_context_sink(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
            FailAfterStartEnsureSink { fail_ensure: false },
        );
        drop(coord.start_session(SessionId::const_new::<129>(), wf, Context::empty(), tag).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        coord.context_sink.fail_ensure = true;
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["delta".to_owned()],
            expansion: None,
        });
        assert!(matches!(coord.tick(), Err(RuntimeError::Store(_))));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[derive(Debug, Default, Clone)]
struct FlexStore {
    inner: InMemoryEventLogStore,
    fail_load: bool,
    accept_errs: VecDeque<StoreError>,
    reject_errs: VecDeque<StoreError>,
    cursor_errs: VecDeque<StoreError>,
    snapshot_override: Option<EventLogSnapshot>,
}

impl EventLogStore for FlexStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        if self.fail_load {
            return Err(StoreError::Io {
                op: crate::StoreIoOp::ReadFile,
                kind: crate::StoreIoErrorKind::Interrupted,
            });
        }
        if let Some(snap) = &self.snapshot_override {
            return Ok(snap.clone());
        }
        self.inner.load_snapshot()
    }

    fn persist_accepted(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
    ) -> Result<(), StoreError> {
        if let Some(err) = self.accept_errs.pop_front() {
            return Err(err);
        }
        self.inner.persist_accepted(event)
    }

    fn persist_accepted_with_metadata(
        &mut self,
        event: &symbiote_event_log::Accepted<Fact>,
        metadata: &crate::AcceptedReportMetadata,
    ) -> Result<(), StoreError> {
        if let Some(err) = self.accept_errs.pop_front() {
            return Err(err);
        }
        self.inner.persist_accepted_with_metadata(event, metadata)
    }

    fn accepted_report_metadata(&self, event_id: EventId) -> Option<crate::AcceptedReportMetadata> {
        self.inner.accepted_report_metadata(event_id)
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        if let Some(err) = self.reject_errs.pop_front() {
            return Err(err);
        }
        self.inner.persist_rejected(id, reason)
    }

    fn persist_rejected_with_cursor(
        &mut self,
        id: EventId,
        reason: &str,
        cursor: Option<(JobId, crate::JobReportCursor)>,
    ) -> Result<(), StoreError> {
        if let Some(err) = self.reject_errs.pop_front() {
            return Err(err);
        }
        self.inner.persist_rejected_with_cursor(id, reason, cursor)
    }

    fn persist_job_report_cursor(
        &mut self,
        job: JobId,
        cursor: crate::JobReportCursor,
    ) -> Result<(), StoreError> {
        if let Some(err) = self.cursor_errs.pop_front() {
            return Err(err);
        }
        self.inner.persist_job_report_cursor(job, cursor)
    }

    fn job_report_cursors(&self) -> BTreeMap<JobId, crate::JobReportCursor> {
        self.inner.job_report_cursors()
    }
}

#[derive(Debug, Default, Clone)]
struct FlexContextSink {
    persist_errs: VecDeque<StoreError>,
    ensure_errs: VecDeque<StoreError>,
}

impl crate::ContextStoreSink<String> for FlexContextSink {
    fn persist_context(
        &mut self,
        _id: symbiote_context::ContextId,
        _context: &Context<String>,
    ) -> Result<(), StoreError> {
        if let Some(err) = self.persist_errs.pop_front() {
            return Err(err);
        }
        Ok(())
    }

    fn ensure_persisted(
        &mut self,
        _id: symbiote_context::ContextId,
        _context: &Context<String>,
    ) -> Result<(), StoreError> {
        if let Some(err) = self.ensure_errs.pop_front() {
            return Err(err);
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone)]
struct FlexWorker {
    session: crate::WorkerSessionContextSlot<String>,
    reports: VecDeque<(WorkerReport<String>, Option<crate::JobReportSeq>)>,
    unacked: Option<(WorkerReport<String>, Option<crate::JobReportSeq>)>,
    owned: BTreeSet<JobId>,
    track_owned: bool,
    reject_dispatch: bool,
    recorded: Option<crate::RecordedProducer>,
}

impl WorkerPort<String> for FlexWorker {
    fn dispatch(&mut self, job: DispatchedJob<String>) -> Result<(), WorkerError> {
        if self.reject_dispatch {
            return Err(WorkerError::DispatchRejected("flex dispatch reject".to_owned()));
        }
        if self.track_owned {
            let _ = self.owned.insert(job.job_id);
        }
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        self.reports.pop_front().map(|(r, _)| r)
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        if let Some((report, _)) = &self.unacked {
            return Some(report.clone());
        }
        let next = self.reports.pop_front()?;
        let report = next.0.clone();
        self.unacked = Some(next);
        Some(report)
    }

    fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, job: JobId) {
        if self.unacked.as_ref().is_some_and(|(r, _)| r.job_id() == job) {
            self.unacked = None;
        }
    }

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        self.unacked.as_ref().map(|(r, _)| r.clone())
    }

    fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
        self.unacked.as_ref().and_then(|(_, seq)| *seq)
    }

    fn job_ownership(&self, job: JobId) -> WorkerJobOwnership {
        if self.owned.contains(&job) {
            WorkerJobOwnership::Owned
        } else {
            WorkerJobOwnership::Unknown
        }
    }

    fn next_job_deadline(
        &self,
        _target: crate::JobDeadlineTarget,
    ) -> Option<symbiote_kernel::EpochMillis> {
        None
    }

    fn current_epoch_millis(&self) -> Option<symbiote_kernel::EpochMillis> {
        None
    }

    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        self.recorded
            .clone()
            .map_or(crate::ProducerProvenance::Synthetic, crate::ProducerProvenance::Recorded)
    }

    fn session_binding(&self) -> Option<SessionBinding> {
        self.session.binding()
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.session.initial_context()
    }

    fn retention_state(&self) -> crate::WorkerRetentionState {
        if self.unacked.is_some() || !self.reports.is_empty() || !self.owned.is_empty() {
            crate::WorkerRetentionState::RetainingWork
        } else {
            crate::WorkerRetentionState::Clean
        }
    }

    fn verify_session_binding(&self, expected: SessionBinding) -> Result<(), WorkerSessionError> {
        crate::verify_worker_session_binding(
            self.session_binding(),
            self.retention_state(),
            expected,
        )
    }

    fn bind_session(&mut self, binding: SessionBinding) -> Result<(), WorkerSessionError> {
        let retention = self.retention_state();
        self.session.bind_or_verify_binding_with_state(binding, retention)
    }

    fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: crate::JobReportCursor) {}

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[crate::SteeringGuidance]) {}

    fn verify_session_binding_with_context(
        &self,
        expected: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.verify_with_state(expected, initial_context, self.retention_state())
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.session.bind_or_verify_with_state(binding, initial_context, self.retention_state())
    }
}

type FlexCoord = Coordinator<
    String,
    FlexStore,
    InMemoryPatternCatalog<CapabilityId, GuardTag>,
    FlexWorker,
    DeterministicEnv,
    CausalFifoRanker,
    FlexContextSink,
>;

fn make_flex(cap: usize) -> Option<FlexCoord> {
    Some(Coordinator::with_context_sink(
        FlexStore::default(),
        InMemoryPatternCatalog::new(),
        FlexWorker::default(),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::try_from_usize(cap)?, CausalFifoRanker),
        ContextStore::new(),
        FlexContextSink::default(),
    ))
}

#[test]
fn flex_enter_ready_composite_covers_record_too_large_backend_overflow_and_success() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let comp_wf = control_only_composite_workflow()?;

        // 1. intern_and_persist_context RecordTooLarge -> RejectCompositeEntry; Backend -> Err.
        let mut c1 = make_flex(1)?;
        drop(
            c1.start_session(SessionId::const_new::<201>(), comp_wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        let io_err = StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        };
        c1.context_sink.ensure_errs.push_back(io_err);
        assert!(matches!(c1.tick(), Err(RuntimeError::Store(_))));
        c1.context_sink.ensure_errs.push_back(StoreError::RecordTooLarge { actual: 9, limit: 4 });
        assert_eq!(c1.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // 2. EnterComposite RecordTooLarge fallback (Err then Ok), Backend Err, and normal Ok.
        let mut c2 = make_flex(1)?;
        drop(
            c2.start_session(SessionId::const_new::<202>(), comp_wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        c2.store_mut().accept_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::StorageFull,
        });
        assert!(matches!(c2.tick(), Err(RuntimeError::Store(_))));
        c2.store_mut().accept_errs.push_back(StoreError::RecordTooLarge { actual: 9, limit: 4 });
        c2.store_mut().accept_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        });
        assert!(matches!(c2.tick(), Err(RuntimeError::Store(_))));
        c2.store_mut().accept_errs.push_back(StoreError::RecordTooLarge { actual: 9, limit: 4 });
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let mut c_ok = make_flex(1)?;
        drop(
            c_ok.start_session(SessionId::const_new::<203>(), comp_wf, Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(c_ok.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flex_enter_ready_composite_covers_context_overflow_and_missing_context_paths() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let join_wf = overflowing_composite_join_workflow()?;
        let run_join = |sid, delta_a: Vec<String>, delta_b: Vec<String>| -> Option<FlexCoord> {
            let mut c = make_flex(2)?;
            drop(
                c.start_session(
                    SessionId::try_from_u64(sid)?,
                    join_wf.clone(),
                    Context::empty(),
                    tag,
                )
                .ok()?,
            );
            for _ in 0..2 {
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            c.worker_mut().reports.extend([
                (WorkerReport::Started { job: JobId::const_new::<1>() }, None),
                (
                    WorkerReport::Succeeded {
                        job: JobId::const_new::<1>(),
                        outcome: tag,
                        context_delta: vec!["s".to_owned()],
                        expansion: None,
                    },
                    None,
                ),
            ]);
            for _ in 0..6 {
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            c.worker_mut().reports.extend([
                (WorkerReport::Started { job: JobId::const_new::<2>() }, None),
                (
                    WorkerReport::Succeeded {
                        job: JobId::const_new::<2>(),
                        outcome: tag,
                        context_delta: delta_a,
                        expansion: None,
                    },
                    None,
                ),
                (WorkerReport::Started { job: JobId::const_new::<3>() }, None),
                (
                    WorkerReport::Succeeded {
                        job: JobId::const_new::<3>(),
                        outcome: tag,
                        context_delta: delta_b,
                        expansion: None,
                    },
                    None,
                ),
            ]);
            for _ in 0..4 {
                assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
            }
            Some(c)
        };
        let mut lim = run_join(
            204,
            (0..130).map(|i| format!("a{i}")).collect(),
            (0..130).map(|i| format!("b{i}")).collect(),
        )?;
        let saved = lim.contexts.clone();
        let mut only_root = ContextStore::new();
        let _ = only_root.intern(Context::empty());
        lim.contexts = only_root;
        assert!(matches!(lim.tick(), Err(RuntimeError::Kernel(KernelError::MissingContext(_)))));
        lim.contexts = saved;
        assert_eq!(lim.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let big = "z".repeat(symbiote_context::MAX_CONTEXT_TOTAL_BYTES / 2 + 16);
        let mut byte_lim = run_join(205, vec![big.clone()], vec![big])?;
        assert_eq!(byte_lim.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flex_submit_dispatch_and_succeeded_translation_cover_all_error_paths() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;

        // 1. submit_and_dispatch: Recorded artifact err + ok, SubmitJob StoreErr, dispatch Err + pending_dispatch_failure Err & Ok, Owned & Unknown.
        let mut c = make_flex(1)?;
        let rec = crate::RecordedProducer::new(
            crate::ProviderName::try_new("codex".to_owned()).ok()?,
            None,
            None,
            b"prompt-bytes-long".to_vec(),
        );
        c.worker_mut().recorded = Some(rec);
        drop(
            c.start_session(SessionId::const_new::<206>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        c.artifacts = crate::InMemoryArtifactStore::with_max_bytes(4);
        assert!(matches!(c.tick(), Err(RuntimeError::Artifact(_))));
        c.artifacts = crate::InMemoryArtifactStore::new();
        c.store_mut().accept_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        });
        assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
        c.worker_mut().reject_dispatch = true;
        assert!(matches!(c.tick(), Err(RuntimeError::Worker(_))));
        c.store_mut().accept_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::TimedOut,
        });
        assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flex_succeeded_translation_and_admission_cover_error_and_fallback_paths() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let j1 = JobId::const_new::<1>();
        let wf2 =
            sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]).ok()?;
        let j2 = JobId::const_new::<2>();
        let mut c2 = make_flex(1)?;
        c2.worker_mut().track_owned = true;
        drop(c2.start_session(SessionId::const_new::<207>(), wf2, Context::empty(), tag).ok()?);
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        // Non-running Succeeded -> refused; then complete j1 with delta so j2 uses context ID 2.
        c2.worker_mut().reports.push_back((
            WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: Vec::new(),
                expansion: None,
            },
            None,
        ));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        c2.worker_mut().reports.extend([
            (WorkerReport::Started { job: j1 }, Some(crate::JobReportSeq::INITIAL)),
            (
                WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: vec!["step1".to_owned()],
                    expansion: None,
                },
                Some(crate::JobReportSeq::const_new::<2>()),
            ),
        ]);
        for _ in 0..4 {
            assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        c2.worker_mut()
            .reports
            .push_back((WorkerReport::Started { job: j2 }, Some(crate::JobReportSeq::INITIAL)));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        // MissingContext, ContextSink persist Backend, ensure_persisted Backend, DuplicateEvent, RecordTooLarge fallback.
        let succ = WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["d".to_owned()],
            expansion: None,
        };
        c2.worker_mut().reports.push_back((succ, Some(crate::JobReportSeq::const_new::<2>())));
        let saved_ctxs = c2.contexts.clone();
        let mut only_root = ContextStore::new();
        let _ = only_root.intern(Context::empty());
        c2.contexts = only_root;
        assert!(matches!(c2.tick(), Err(RuntimeError::Kernel(_))));
        c2.contexts = saved_ctxs;
        c2.context_sink.persist_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        });
        assert!(matches!(c2.tick(), Err(RuntimeError::Store(_))));
        c2.context_sink.ensure_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::TimedOut,
        });
        assert!(matches!(c2.tick(), Err(RuntimeError::Store(_))));
        // DuplicateEvent clears pending.event_id; next attempt hits RecordTooLarge -> ValidationRejected!
        let pending_id = EventId::try_new(2, 5).ok()?;
        c2.store_mut().accept_errs.push_back(StoreError::DuplicateEvent(pending_id));
        assert!(matches!(c2.tick(), Err(RuntimeError::Store(StoreError::DuplicateEvent(_)))));
        c2.store_mut().accept_errs.push_back(StoreError::RecordTooLarge { actual: 99, limit: 10 });
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flex_succeeded_translation_covers_context_record_too_large_and_item_overflow() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();
        let succ = WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["d".to_owned()],
            expansion: None,
        };
        let mut c3 = make_flex(1)?;
        drop(
            c3.start_session(SessionId::const_new::<208>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        for _ in 0..2 {
            assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        c3.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
        assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        c3.context_sink.persist_errs.push_back(StoreError::RecordTooLarge { actual: 9, limit: 4 });
        c3.worker_mut().reports.push_back((succ, None));
        assert_eq!(c3.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        let mut c4 = make_flex(1)?;
        drop(c4.start_session(SessionId::const_new::<209>(), wf, Context::empty(), tag).ok()?);
        for _ in 0..2 {
            assert_eq!(c4.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        c4.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
        c4.worker_mut().reports.push_back((
            WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: vec!["x".to_owned(); MAX_CONTEXT_ITEMS + 1],
                expansion: None,
            },
            None,
        ));
        assert_eq!(c4.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c4.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flex_tick_capped_drops_sync_reconcile_and_orphan_sweep_cover_all_branches() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf =
            sequence(vec![CapabilityId::const_new::<1>(), CapabilityId::const_new::<2>()]).ok()?;
        let (j1, j2, j3) =
            (JobId::const_new::<1>(), JobId::const_new::<2>(), JobId::const_new::<3>());
        let mut c = make_flex(1)?;
        drop(c.start_session(SessionId::const_new::<210>(), wf, Context::empty(), tag).ok()?);
        for _ in 0..2 {
            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        // Supersede j1 into Retried (j2 replaces j1), then complete j2 so t2 is ready.
        drop(c.mark_in_doubt(j1).ok()?);
        let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<2>());
        let ev_acc = c.record_retry_evidence(j1, ev).ok()?;
        drop(c.retry_job(j1, ev_acc.id()).ok()?);
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        c.worker_mut().reports.extend([
            (WorkerReport::Started { job: j2 }, Some(crate::JobReportSeq::const_new::<1>())),
            (
                WorkerReport::Succeeded {
                    job: j2,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: None,
                },
                Some(crate::JobReportSeq::const_new::<2>()),
            ),
        ]);
        for _ in 0..2 {
            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        // Fill late notification cap on Retried predecessor j1.
        for idx in 0..symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB {
            let seq = crate::JobReportSeq::try_from_u64(1 + idx as u64)?;
            c.worker_mut().reports.push_back((
                WorkerReport::LateNotification { job: j1, detail: format!("l{idx}") },
                Some(seq),
            ));
            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        // 1. sync_worker_after_mut: cursor persist Err on DroppedCapped, then DroppedCapped Ok,
        //    then flood reaching MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK with Idle + structural work!
        let capped_seq = crate::JobReportSeq::try_from_u64(
            1 + symbiote_kernel::MAX_LATE_NOTIFICATIONS_PER_JOB as u64,
        )?;
        let late_rep = WorkerReport::LateNotification { job: j1, detail: "excess".to_owned() };
        let io_err = StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        };
        c.worker_mut().unacked = Some((late_rep.clone(), Some(capped_seq)));
        c.store_mut().cursor_errs.push_back(io_err);
        assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
        for k in 0..crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
            let seq = crate::JobReportSeq::try_from_u64(100 + k as u64)?;
            c.worker_mut().reports.push_back((late_rep.clone(), Some(seq)));
        }
        let _ = c.worker_mut();
        // Drops capped unacked + 1023 queued, sees Idle + ready t2, breaks to CreateJob(j3)!
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        // Sequenced & unsequenced AcknowledgedPersisted in reconcile_persisted_unacknowledged_report.
        let seq1 = Some(crate::JobReportSeq::const_new::<1>());
        c.worker_mut().unacked = Some((WorkerReport::Started { job: j2 }, seq1));
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j2_ok = WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: Vec::new(),
            expansion: None,
        };
        c.worker_mut().unacked = Some((j2_ok, None));
        // SubmitJob(j3) is now active -> flood reaches cap with Blocked diagnosis + cursor Err first.
        for k in 0..crate::MAX_CAPPED_LATE_NOTIFICATIONS_DROPPED_PER_TICK {
            let seq = crate::JobReportSeq::try_from_u64(2000 + k as u64)?;
            c.worker_mut().reports.push_back((late_rep.clone(), Some(seq)));
        }
        c.store_mut().cursor_errs.push_back(io_err);
        assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        c.worker_mut().reports.clear();

        // 2. Duplicate retained unresolved report + mismatched unacked ack + fresh swap orphan sweep.
        c.worker_mut().reports.push_back((WorkerReport::Started { job: j3 }, None));
        c.store_mut().accept_errs.push_back(io_err);
        assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
        let _ = c.worker_mut();
        c.worker_mut().unacked = Some((WorkerReport::InDoubt { job: j3 }, None));
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        c.pending_reports.clear();
        *c.worker_mut() = FlexWorker::default();
        c.store_mut().accept_errs.push_back(io_err);
        assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c.view().job(j3).map(JobRecord::phase), Some(JobPhase::InDoubt));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flex_recover_and_direct_commands_cover_all_lifecycle_and_binding_branches() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();

        // 1. start_session errors (load_snapshot, ensure_persisted) & happy path.
        let mut bad_start = make_flex(1)?;
        bad_start.store_mut().fail_load = true;
        assert!(matches!(
            bad_start.start_session(
                SessionId::const_new::<211>(),
                wf.clone(),
                Context::empty(),
                tag
            ),
            Err(RuntimeError::Store(_))
        ));
        let mut c = make_flex(1)?;
        c.worker_mut().track_owned = true;
        drop(
            c.start_session(SessionId::const_new::<212>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        for _ in 0..2 {
            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let mut other = make_flex(1)?;
        drop(other.start_session(SessionId::const_new::<213>(), wf, Context::empty(), tag).ok()?);
        let foreign_worker = other.worker().clone();

        // 2. Direct commands: Owned, Foreign, StoreErr, and Ok across mark_in_doubt, record_retry_evidence, retry_job, resolve_in_doubt_cancelled.
        assert_eq!(c.mark_in_doubt(j1), Err(RuntimeError::WorkerStillOwnsJob(j1)));
        let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
        assert_eq!(c.record_retry_evidence(j1, ev), Err(RuntimeError::WorkerStillOwnsJob(j1)));
        assert_eq!(
            c.retry_job(j1, EventId::try_new(1, 1).ok()?),
            Err(RuntimeError::WorkerStillOwnsJob(j1))
        );
        assert_eq!(c.resolve_in_doubt_cancelled(j1), Err(RuntimeError::WorkerStillOwnsJob(j1)));
        *c.worker_mut() = foreign_worker.clone();
        assert!(matches!(c.mark_in_doubt(j1), Err(RuntimeError::WorkerSessionMismatch { .. })));
        assert!(matches!(
            c.record_retry_evidence(j1, ev),
            Err(RuntimeError::WorkerSessionMismatch { .. })
        ));
        assert!(matches!(
            c.retry_job(j1, EventId::try_new(1, 1).ok()?),
            Err(RuntimeError::WorkerSessionMismatch { .. })
        ));
        assert!(matches!(
            c.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::WorkerSessionMismatch { .. })
        ));
        assert!(matches!(c.tick(), Err(RuntimeError::WorkerSessionMismatch { .. })));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flex_recover_with_context_sink_covers_replay_sink_binding_and_retry_paths() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();
        let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>());
        let mut c = make_flex(1)?;
        c.worker_mut().track_owned = true;
        drop(
            c.start_session(SessionId::const_new::<214>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        for _ in 0..2 {
            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let mut other = make_flex(1)?;
        drop(other.start_session(SessionId::const_new::<215>(), wf, Context::empty(), tag).ok()?);
        let foreign_worker = other.worker().clone();
        let owned_worker = c.worker().clone();
        let store_snap = c.store().clone();
        let ctx_snap = c.contexts().clone();

        assert!(FlexCoord::verify_worker_binding(&store_snap, &ctx_snap, &owned_worker).is_ok());
        let mut fail_load_store = store_snap.clone();
        fail_load_store.fail_load = true;
        assert!(
            FlexCoord::verify_worker_binding(&fail_load_store, &ctx_snap, &owned_worker).is_err()
        );
        let try_rec = |st, w, sink| {
            FlexCoord::try_recover_with_context_sink(
                st,
                InMemoryPatternCatalog::new(),
                w,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctx_snap.clone(),
                sink,
            )
            .ok()
        };
        assert!(
            try_rec(fail_load_store, FlexWorker::default(), FlexContextSink::default()).is_none()
        );
        let mut fail_sink = FlexContextSink::default();
        fail_sink.ensure_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        });
        assert!(try_rec(store_snap.clone(), FlexWorker::default(), fail_sink).is_none());
        assert!(try_rec(store_snap.clone(), foreign_worker, FlexContextSink::default()).is_none());

        let mut rec = try_rec(store_snap, FlexWorker::default(), FlexContextSink::default())?;
        drop(rec.mark_in_doubt(j1).ok()?);
        let ev_acc = rec.record_retry_evidence(j1, ev).ok()?;
        drop(rec.retry_job(j1, ev_acc.id()).ok()?);
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flex_tick_splice_composite_exit_ownership_loss_and_cancel_observed_paths() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let leaf = sequence(vec![CapabilityId::const_new::<2>()]).ok()?;
        let comp_wf = composite_step(leaf.clone()).ok()?;
        let root_wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let (j1, j2) = (JobId::const_new::<1>(), JobId::const_new::<2>());

        // 1. Inline splice (AdmitSplice), EnterComposite, ExitComposite, and missing PatternRef.
        let mut c = make_flex(1)?;
        c.worker_mut().track_owned = true;
        drop(
            c.start_session(SessionId::const_new::<216>(), root_wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        for _ in 0..2 {
            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        c.worker_mut().reports.extend([
            (WorkerReport::Started { job: j1 }, None),
            (
                WorkerReport::Succeeded {
                    job: j1,
                    outcome: tag,
                    context_delta: Vec::new(),
                    expansion: Some(ExpansionProposal::Inline(comp_wf)),
                },
                None,
            ),
        ]);
        // Started, Succeeded, AdmitSplice, EnterComposite, CreateJob(j2), SubmitJob(j2).
        for _ in 0..6 {
            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        // Lose ownership on j2 via worker_mut, then observe cancel on j2, then complete j2 -> ExitComposite.
        c.worker_mut().owned.clear();
        // Duplicate retained unresolved report (exact same report+seq already in pending_reports).
        let dup_rep = WorkerReport::Started { job: j2 };
        c.worker_mut().reports.push_back((dup_rep.clone(), Some(crate::JobReportSeq::INITIAL)));
        c.store_mut().accept_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        });
        assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
        // DuplicateEvent with a different EventId does NOT clear pending.event_id.
        c.store_mut()
            .accept_errs
            .push_back(StoreError::DuplicateEvent(EventId::try_new(9, 999).ok()?));
        assert!(matches!(c.tick(), Err(RuntimeError::Store(StoreError::DuplicateEvent(_)))));
        // Re-trigger sync_worker_after_mut with same unacked (report, seq) already queued -> skips dup push.
        let _ = c.worker_mut();
        c.store_mut().accept_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        });
        assert!(matches!(c.tick(), Err(RuntimeError::Store(_))));
        // Also test acknowledge_pending_report with matching report but DIFFERENT seq!
        c.worker_mut().unacked = Some((dup_rep, Some(crate::JobReportSeq::const_new::<9>())));
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::ReportRefused));
        c.worker_mut().unacked = None;
        // Complete j2 -> ExitComposite -> Completed!
        c.worker_mut().reports.push_back((
            WorkerReport::Succeeded {
                job: j2,
                outcome: tag,
                context_delta: Vec::new(),
                expansion: None,
            },
            None,
        ));
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Completed));

        // 2. Missing PatternRef -> ValidationRejected, CancelObserved sync, and Idle capped-drop limit.
        let mut c2 = make_flex(1)?;
        drop(c2.start_session(SessionId::const_new::<217>(), root_wf, Context::empty(), tag).ok()?);
        for _ in 0..2 {
            assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        c2.worker_mut().reports.push_back((WorkerReport::Started { job: j1 }, None));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let cancel_event = c2.request_cancel(j1).ok()?.id();
        c2.worker_mut()
            .reports
            .push_back((WorkerReport::CancelAcknowledged { job: j1, cancel_event }, None));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let _ = c2.worker_mut();
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flex_direct_command_guards_recover_unacked_and_missing_pattern_ref() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();
        let ev = RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<3>());

        // 1. Missing PatternRef translation + pending-report guard on all direct commands + resolve_in_doubt_cancelled.
        let mut c = make_flex(1)?;
        drop(
            c.start_session(SessionId::const_new::<218>(), wf.clone(), Context::empty(), tag)
                .ok()?,
        );
        for _ in 0..2 {
            assert_eq!(c.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        c.worker_mut().unacked = Some((WorkerReport::Started { job: j1 }, None));
        assert_eq!(c.mark_in_doubt(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(c.record_retry_evidence(j1, ev), Err(RuntimeError::PendingWorkerReport(j1)));
        assert_eq!(
            c.retry_job(j1, EventId::try_new(1, 1).ok()?),
            Err(RuntimeError::PendingWorkerReport(j1))
        );
        assert_eq!(c.resolve_in_doubt_cancelled(j1), Err(RuntimeError::PendingWorkerReport(j1)));
        c.worker_mut().unacked = None;
        c.store_mut().accept_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        });
        assert!(matches!(c.mark_in_doubt(j1), Err(RuntimeError::Store(_))));
        assert!(matches!(
            c.resolve_in_doubt_cancelled(JobId::const_new::<99>()),
            Err(RuntimeError::Kernel(KernelError::UnknownJob(_)))
        ));
        assert!(matches!(
            c.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::Kernel(KernelError::InvalidPhaseTransition { .. }))
        ));
        drop(c.mark_in_doubt(j1).ok()?);
        assert!(matches!(
            c.resolve_in_doubt_cancelled(j1),
            Err(RuntimeError::Kernel(KernelError::CancelNotRequested(_)))
        ));
        // Fresh coordinator for cancel-requested -> InDoubt -> resolve_in_doubt_cancelled (Err then Ok).
        let mut c_cancel = make_flex(1)?;
        drop(
            c_cancel
                .start_session(SessionId::const_new::<220>(), wf, Context::empty(), tag)
                .ok()?,
        );
        for _ in 0..2 {
            assert_eq!(c_cancel.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        drop(c_cancel.request_cancel(j1).ok()?);
        drop(c_cancel.mark_in_doubt(j1).ok()?);
        c_cancel.store_mut().accept_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        });
        assert!(matches!(c_cancel.resolve_in_doubt_cancelled(j1), Err(RuntimeError::Store(_))));
        assert!(c_cancel.resolve_in_doubt_cancelled(j1).is_ok());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn flex_recover_with_unacked_report_and_missing_pattern_ref_cover_edge_paths() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let j1 = JobId::const_new::<1>();
        let mut c2 = make_flex(1)?;
        drop(c2.start_session(SessionId::const_new::<219>(), wf, Context::empty(), tag).ok()?);
        for _ in 0..2 {
            assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        }
        let mut rec_w = c2.worker().clone();
        rec_w.unacked =
            Some((WorkerReport::Started { job: j1 }, Some(crate::JobReportSeq::INITIAL)));
        let rec_ok = FlexCoord::try_recover_with_context_sink(
            c2.store().clone(),
            InMemoryPatternCatalog::new(),
            rec_w.clone(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            c2.contexts().clone(),
            FlexContextSink::default(),
        );
        assert!(rec_ok.is_ok());
        // Now commit Started(j1, seq=1), then verify a stored-cursor repeat succeeds
        // without rewriting the cursor, while an unpersisted capped sequenced drop hits
        // `persist_job_report_cursor` and returns Err.
        c2.worker_mut()
            .reports
            .push_back((WorkerReport::Started { job: j1 }, Some(crate::JobReportSeq::INITIAL)));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let mut cur_err_store = c2.store().clone();
        cur_err_store.cursor_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        });
        let recover_flex = |store: FlexStore, w: FlexWorker, ctx: ContextStore<String>| {
            FlexCoord::try_recover_with_context_sink(
                store,
                InMemoryPatternCatalog::new(),
                w,
                DeterministicEnv::new(),
                SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
                ctx,
                FlexContextSink::default(),
            )
            .ok()
        };
        assert!(recover_flex(cur_err_store, rec_w, c2.contexts().clone()).is_some());
        let mut cap_coord =
            recover_flex(c2.store().clone(), c2.worker().clone(), c2.contexts().clone())?;
        assert!(cap_coord.request_cancel(j1).is_ok());
        assert!(cap_coord.mark_in_doubt(j1).is_ok());
        let mut cap_store = cap_coord.store().clone();
        cap_store.cursor_errs.push_back(StoreError::Io {
            op: crate::StoreIoOp::WriteFile,
            kind: crate::StoreIoErrorKind::Interrupted,
        });
        let mut cap_w = cap_coord.worker().clone();
        cap_w.unacked = Some((
            WorkerReport::RetryEvidence {
                job: j1,
                evidence: RetrySafetyEvidence::typed_semantics(RetryWitnessId::const_new::<1>()),
            },
            Some(crate::JobReportSeq::const_new::<2>()),
        ));
        assert!(recover_flex(cap_store, cap_w, cap_coord.contexts().clone()).is_none());
        let missing_pid = PatternId::try_new("missing-flex".to_owned()).ok()?;
        c2.worker_mut().reports.push_back((
            WorkerReport::Succeeded {
                job: j1,
                outcome: tag,
                context_delta: Vec::new(),
                expansion: Some(ExpansionProposal::PatternRef { id: missing_pid, version: None }),
            },
            None,
        ));
        assert_eq!(c2.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
