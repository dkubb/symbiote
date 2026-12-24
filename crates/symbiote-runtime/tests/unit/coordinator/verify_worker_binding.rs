use super::*;

#[test]
fn checks_compatibility_without_consuming_worker() {
    let checked = (|| -> Option<()> {
        let a = make_running_durable_session(SessionId::const_new::<80>(), "goal-A")?;
        let b = make_running_durable_session(SessionId::const_new::<81>(), "goal-B")?;
        let binding_a = a.session_binding()?;
        let binding_b = b.session_binding()?;

        assert_eq!(
            DurableCoord::verify_worker_binding(a.store(), a.contexts(), a.worker()),
            Ok(Some(binding_a))
        );
        assert_eq!(
            DurableCoord::verify_worker_binding(b.store(), b.contexts(), a.worker()),
            Err(RuntimeError::WorkerSessionMismatch {
                expected: Some(binding_b),
                actual: binding_a,
            })
        );
        assert_eq!(
            DurableCoord::verify_worker_binding(
                &InMemoryEventLogStore::new(),
                &ContextStore::new(),
                &DurableMockWorker::default(),
            ),
            Ok(None)
        );
        assert!(matches!(
            Coordinator::<
                String,
                FailingStore,
                InMemoryPatternCatalog<CapabilityId, GuardTag>,
                DurableMockWorker,
                DeterministicEnv,
                CausalFifoRanker,
            >::verify_worker_binding(
                &FailingStore::new(true, false, false),
                &ContextStore::new(),
                &DurableMockWorker::default(),
            ),
            Err(RuntimeError::Store(_))
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

enum BindBehavior {
    BindMatching(SessionBinding, Context<String>),
    BindWithoutRecord,
    RejectVerify(WorkerSessionError),
    AlreadyBound(SessionBinding),
    DirtyUnbound,
    MismatchedAfterBind(SessionBinding),
    MismatchedContextAfterBind(SessionBinding, Context<String>),
}

struct BindEdgeWorker {
    behavior: BindBehavior,
    bound: Option<SessionBinding>,
    bound_ctx: Option<Context<String>>,
}

impl WorkerPort<String> for BindEdgeWorker {
    fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn poll_durable_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    fn poll_sequenced_report(&mut self) -> Option<crate::SequencedWorkerReport<String>> {
        None
    }

    fn acknowledge_report(&mut self, _job: JobId) {}

    fn unacknowledged_report(&self) -> Option<WorkerReport<String>> {
        None
    }

    fn unacknowledged_report_seq(&self) -> Option<crate::JobReportSeq> {
        None
    }

    fn job_ownership(&self, _job: JobId) -> WorkerJobOwnership {
        WorkerJobOwnership::Unknown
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

    fn session_binding(&self) -> Option<SessionBinding> {
        self.bound
    }

    fn retention_state(&self) -> crate::WorkerRetentionState {
        crate::WorkerRetentionState::Clean
    }

    fn session_initial_context(&self) -> Option<&Context<String>> {
        self.bound_ctx.as_ref()
    }

    fn verify_session_binding(&self, _expected: SessionBinding) -> Result<(), WorkerSessionError> {
        Ok(())
    }

    fn verify_session_binding_with_context(
        &self,
        _expected: SessionBinding,
        _initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        if let BindBehavior::RejectVerify(err) = self.behavior {
            return Err(err);
        }
        Ok(())
    }

    fn bind_session(&mut self, _binding: SessionBinding) -> Result<(), WorkerSessionError> {
        match &self.behavior {
            BindBehavior::BindMatching(expected, ctx) => {
                self.bound = Some(*expected);
                self.bound_ctx = Some(ctx.clone());
                Ok(())
            }
            BindBehavior::BindWithoutRecord => Ok(()),
            BindBehavior::RejectVerify(err) => Err(*err),
            BindBehavior::AlreadyBound(other) => Err(WorkerSessionError::AlreadyBound(*other)),
            BindBehavior::DirtyUnbound => Err(WorkerSessionError::DirtyUnbound),
            BindBehavior::MismatchedAfterBind(other) => {
                self.bound = Some(*other);
                Ok(())
            }
            BindBehavior::MismatchedContextAfterBind(expected, other_ctx) => {
                self.bound = Some(*expected);
                self.bound_ctx = Some(other_ctx.clone());
                Ok(())
            }
        }
    }

    fn bind_session_with_context(
        &mut self,
        binding: SessionBinding,
        initial_context: &Context<String>,
    ) -> Result<(), WorkerSessionError> {
        self.verify_session_binding_with_context(binding, initial_context)?;
        self.bind_session(binding)
    }

    fn restore_job_report_cursor(&mut self, _job: JobId, _cursor: crate::JobReportCursor) {}

    fn deliver_steering_guidance(&mut self, _job: JobId, _guidance: &[crate::SteeringGuidance]) {}
}

#[test]
fn verify_or_bind_worker_reports_bind_errors_and_post_bind_mismatch() {
    let expected = SessionBinding::new(
        SessionId::const_new::<82>(),
        SessionOriginDigest::from_bytes(b"expected-bind"),
    );
    let other = SessionBinding::new(
        SessionId::const_new::<83>(),
        SessionOriginDigest::from_bytes(b"other-bind"),
    );

    let empty_ctx = Context::<String>::empty();
    let other_ctx = Context::try_new(vec!["other".to_owned()]).unwrap_or_else(|_| Context::empty());
    let mut already = BindEdgeWorker {
        behavior: BindBehavior::AlreadyBound(other),
        bound: None,
        bound_ctx: None,
    };
    assert_eq!(
        crate::coordinator::verify_or_bind_worker(&mut already, Some((expected, &empty_ctx))),
        Err(RuntimeError::WorkerSessionMismatch { expected: Some(expected), actual: other })
    );

    let mut dirty =
        BindEdgeWorker { behavior: BindBehavior::DirtyUnbound, bound: None, bound_ctx: None };
    assert_eq!(
        crate::coordinator::verify_or_bind_worker(&mut dirty, Some((expected, &empty_ctx))),
        Err(RuntimeError::DirtyUnboundWorker { expected: Some(expected) })
    );

    let mut mismatched = BindEdgeWorker {
        behavior: BindBehavior::MismatchedAfterBind(other),
        bound: None,
        bound_ctx: None,
    };
    assert_eq!(
        crate::coordinator::verify_or_bind_worker(&mut mismatched, Some((expected, &empty_ctx)),),
        Err(RuntimeError::WorkerSessionMismatch { expected: Some(expected), actual: other })
    );

    // Unbound worker carrying an initial context fails pre-start compatibility check.
    let unbound_with_ctx = BindEdgeWorker {
        behavior: BindBehavior::DirtyUnbound,
        bound: None,
        bound_ctx: Some(other_ctx.clone()),
    };
    assert_eq!(
        crate::coordinator::check_worker_binding_compatible(&unbound_with_ctx, None),
        Err(RuntimeError::DirtyUnboundWorker { expected: None })
    );

    // Worker whose post-bind initial context differs from expected fails closed.
    let mut mismatched_ctx = BindEdgeWorker {
        behavior: BindBehavior::MismatchedContextAfterBind(expected, other_ctx),
        bound: None,
        bound_ctx: None,
    };
    assert_eq!(
        crate::coordinator::verify_or_bind_worker(
            &mut mismatched_ctx,
            Some((expected, &empty_ctx)),
        ),
        Err(RuntimeError::WorkerSessionMismatch { expected: Some(expected), actual: expected })
    );
}

#[test]
fn verify_or_bind_worker_accepts_clean_and_matching_and_propagates_verify_error() {
    let expected = SessionBinding::new(
        SessionId::const_new::<82>(),
        SessionOriginDigest::from_bytes(b"expected-bind"),
    );
    let empty_ctx = Context::<String>::empty();
    let mut clean_none =
        BindEdgeWorker { behavior: BindBehavior::BindWithoutRecord, bound: None, bound_ctx: None };
    assert_eq!(crate::coordinator::verify_or_bind_worker(&mut clean_none, None), Ok(()));
    assert_eq!(
        crate::coordinator::verify_or_bind_worker(&mut clean_none, Some((expected, &empty_ctx)),),
        Ok(())
    );
    let mut matching = BindEdgeWorker {
        behavior: BindBehavior::BindMatching(expected, empty_ctx.clone()),
        bound: None,
        bound_ctx: None,
    };
    assert_eq!(
        crate::coordinator::verify_or_bind_worker(&mut matching, Some((expected, &empty_ctx)),),
        Ok(())
    );
    let mut verify_err = BindEdgeWorker {
        behavior: BindBehavior::RejectVerify(WorkerSessionError::DirtyUnbound),
        bound: None,
        bound_ctx: None,
    };
    assert_eq!(
        crate::coordinator::verify_or_bind_worker(&mut verify_err, Some((expected, &empty_ctx)),),
        Err(RuntimeError::DirtyUnboundWorker { expected: Some(expected) })
    );
}
