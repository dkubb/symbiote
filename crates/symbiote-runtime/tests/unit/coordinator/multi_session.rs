use core::num::NonZeroU64;

use symbiote_context::Context;
use symbiote_kernel::{
    CoordinatorSteeringState, JobPhase, SessionId, SessionRunSalt, SessionStatus, SteeringGuidance,
};

use super::*;

#[test]
fn drives_concurrent_sessions_with_per_session_controls_and_drains_cancelled_jobs() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let s1 = SessionId::const_new::<1>();
        let s2 = SessionId::const_new::<2>();
        let s3 = SessionId::const_new::<3>();
        let salt = SessionRunSalt::try_new(NonZeroU64::new(77)?).ok()?;

        let mut coord = make_coordinator(2);
        drop(
            coord
                .start_session_with_salt(
                    s1,
                    wf.clone(),
                    Context::try_new(vec!["s1".to_owned()]).ok()?,
                    tag,
                    Some(salt),
                )
                .ok()?,
        );
        drop(
            coord
                .start_session(s2, wf.clone(), Context::try_new(vec!["s2".to_owned()]).ok()?, tag)
                .ok()?,
        );
        drop(coord.start_session(s3, wf, Context::try_new(vec!["s3".to_owned()]).ok()?, tag).ok()?);

        // Pause s2 with guidance; cancel s3; s1 still advances!
        let note = SteeringGuidance::try_new("s2-guidance".to_owned()).ok()?;
        drop(coord.pause_session_admissions(s2).ok()?);
        assert_eq!(coord.session_steering_state(s2), Some(CoordinatorSteeringState::Paused));
        drop(coord.inject_session_guidance(s2, note.clone()).ok()?);
        assert_eq!(coord.session_pending_guidance(s2), std::slice::from_ref(&note));
        assert_eq!(coord.session_pending_guidance(SessionId::const_new::<99>()), &[]);
        assert_eq!(coord.session_steering_state(SessionId::const_new::<99>()), None);

        // Materialize all three Created jobs.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Cancel s3 -> next tick drains s3's Created job as Failed(Cancelled).
        drop(coord.cancel_session(s3).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let s3_job = JobId::const_new::<3>();
        assert_eq!(
            coord.view().job(s3_job).map(symbiote_kernel::JobRecord::phase),
            Some(JobPhase::Cancelled)
        );

        // Next tick submits s1's job (skipping paused s2), then s1 succeeds.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        assert_eq!(coord.view().job_consumed_guidance(j1), &[]);
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j1,
            outcome: tag,
            context_delta: vec!["s1-done".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));

        // Update s1's head context monotonically and complete s1.
        let next_ctx =
            Context::try_new(vec!["s1".to_owned(), "s1-done".to_owned(), "s1-head".to_owned()])
                .ok()?;
        drop(coord.update_session_context(s1, next_ctx).ok()?);
        drop(coord.complete_session(s1).ok()?);
        assert_eq!(coord.view().session(s1).map(|r| r.status), Some(SessionStatus::Completed));

        // Resume s2: delivers guidance to s2's job and completes s2.
        drop(coord.resume_session_admissions(s2).ok()?);
        assert_eq!(coord.session_steering_state(s2), Some(CoordinatorSteeringState::Running));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j2 = JobId::const_new::<2>();
        assert_eq!(coord.view().job_consumed_guidance(j2), &[note]);
        assert_eq!(coord.session_pending_guidance(s2), &[]);
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j2 });
        coord.worker_mut().reports.push_back(WorkerReport::Succeeded {
            job: j2,
            outcome: tag,
            context_delta: vec!["s2-done".to_owned()],
            expansion: None,
        });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(coord.complete_session(s2).ok()?);

        // Recovery preserves all three session states and reverse context ownership.
        let recovered = Coordinator::recover(
            coord.store().clone(),
            InMemoryPatternCatalog::new(),
            MockWorker::default(),
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<2>(), CausalFifoRanker),
            coord.contexts().clone(),
        )
        .ok()?;
        assert_eq!(recovered.view().sessions(), coord.view().sessions());
        assert_eq!(recovered.view().context_owners(), coord.view().context_owners());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}

#[test]
fn enforces_per_session_guidance_queue_capacity_and_drains_running_cancelled_session_jobs() {
    let checked = (|| -> Option<()> {
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let tag = GuardTag::const_new::<1>();
        let s1 = SessionId::const_new::<1>();
        let s2 = SessionId::const_new::<2>();
        let mut coord = make_coordinator(2);
        drop(
            coord
                .start_session(s1, wf.clone(), Context::try_new(vec!["s1".to_owned()]).ok()?, tag)
                .ok()?,
        );
        drop(coord.start_session(s2, wf, Context::try_new(vec!["s2".to_owned()]).ok()?, tag).ok()?);

        // Fill s1's steering guidance queue to MAX_PENDING_STEERING_GUIDANCE (64).
        for idx in 0..symbiote_kernel::MAX_PENDING_STEERING_GUIDANCE {
            let g = SteeringGuidance::try_new(format!("g-{idx}")).ok()?;
            drop(coord.inject_session_guidance(s1, g).ok()?);
        }
        let overflow = SteeringGuidance::try_new("overflow".to_owned()).ok()?;
        assert_eq!(
            coord.inject_session_guidance(s1, overflow),
            Err(RuntimeError::Steering(crate::SteeringError::QueueFull {
                max: symbiote_kernel::MAX_PENDING_STEERING_GUIDANCE,
            }))
        );

        // Create and submit jobs for s1 and s2, then cancel s1 while its job is Running.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        let j1 = JobId::const_new::<1>();
        coord.worker_mut().reports.push_back(WorkerReport::Started { job: j1 });
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        drop(coord.cancel_session(s1).ok()?);

        // First tick after cancel issues RequestCancel + worker.send_cancel for Running j1.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(coord.view().job(j1).is_some_and(JobRecord::is_cancel_requested));
        assert_eq!(coord.worker().cancelled, vec![j1]);

        // Subsequent tick does not duplicate RequestCancel once cancel is already requested.
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Blocked));
        assert_eq!(coord.worker().cancelled, vec![j1]);

        // Cancelling s2 while its job j2 is still Submitted also triggers RequestCancel + send_cancel.
        let j2 = JobId::const_new::<2>();
        drop(coord.cancel_session(s2).ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
        assert!(coord.view().job(j2).is_some_and(JobRecord::is_cancel_requested));
        assert_eq!(coord.worker().cancelled, vec![j1, j2]);
        assert_eq!(
            serde_json::from_str::<SessionStatus>(r#""active""#).ok(),
            Some(SessionStatus::Active)
        );
        assert!(serde_json::from_str::<SessionStatus>(r#""unknown""#).is_err());
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
