use std::cell::RefCell;

use super::*;
use crate::{MAX_PENDING_STEERING_GUIDANCE, SteeringError, SteeringGuidance};

/// Records the guidance passed to provenance lookup and steered dispatch.
#[derive(Default)]
struct GuidanceWorker {
    recorded: RefCell<Vec<Vec<SteeringGuidance>>>,
    delivered: Vec<Vec<SteeringGuidance>>,
}

impl WorkerPort<String> for GuidanceWorker {
    fn dispatch(&mut self, _job: DispatchedJob<String>) -> Result<(), WorkerError> {
        Err(WorkerError::DispatchRejected("guidance was left out".to_owned()))
    }

    fn dispatch_with_guidance(
        &mut self,
        _job: DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> Result<(), WorkerError> {
        self.delivered.push(guidance.to_vec());
        Ok(())
    }

    fn send_cancel(&mut self, _job: JobId, _signal: crate::CancelSignal) {}

    fn producer_provenance(&self, _job: &DispatchedJob<String>) -> crate::ProducerProvenance {
        crate::ProducerProvenance::Synthetic
    }

    fn steered_producer_provenance(
        &self,
        job: &DispatchedJob<String>,
        guidance: &[SteeringGuidance],
    ) -> crate::ProducerProvenance {
        self.recorded.borrow_mut().push(guidance.to_vec());
        self.producer_provenance(job)
    }

    fn poll_report(&mut self) -> Option<WorkerReport<String>> {
        None
    }

    impl_unit_stateless_worker_tail!(String);
}

fn check_guidance_of_one_job(guidance: &[SteeringGuidance]) {
    let mut coord = Coordinator::new(
        InMemoryEventLogStore::new(),
        InMemoryPatternCatalog::new(),
        crate::OrderedWorkerPort::new(GuidanceWorker::default()),
        DeterministicEnv::new(),
        SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
        ContextStore::<String>::new(),
    );
    let workflow = sequence(vec![CapabilityId::const_new::<1>()]).expect("workflow");
    let tag = GuardTag::const_new::<1>();
    drop(
        coord
            .start_session(SessionId::const_new::<1>(), workflow, Context::empty(), tag)
            .expect("start"),
    );
    for item in guidance {
        assert!(coord.inject_guidance(item.clone()).is_ok());
    }

    for _ in 0..2 {
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed));
    }

    let worker = coord.worker().inner();
    assert_eq!(*worker.recorded.borrow(), [guidance]);
    assert_eq!(worker.delivered, [guidance]);
}

#[test]
fn asks_for_provenance_and_dispatches_with_the_queued_guidance() {
    let guidance = ["first", "second"]
        .map(|text| SteeringGuidance::try_new(text.to_owned()).expect("guidance"));
    check_guidance_of_one_job(&guidance);
}

#[test]
fn dispatches_without_guidance_through_the_same_steered_path() {
    check_guidance_of_one_job(&[]);
}

#[test]
fn enforces_queue_limit_and_persists_guidance_consumption_on_submit() {
    let checked = (|| -> Option<()> {
        let tag = GuardTag::const_new::<1>();
        let wf = sequence(vec![CapabilityId::const_new::<1>()]).ok()?;
        let worker =
            MockWorker { reject_dispatch: Some("worker busy".to_owned()), ..MockWorker::default() };
        let mut coord = Coordinator::new(
            InMemoryEventLogStore::new(),
            InMemoryPatternCatalog::new(),
            worker,
            DeterministicEnv::new(),
            SchedulerPolicy::new(Capacity::const_new::<1>(), CausalFifoRanker),
            ContextStore::<String>::new(),
        );
        drop(coord.start_session(SessionId::const_new::<503>(), wf, Context::empty(), tag).ok()?);
        drop(coord.pause_admissions().ok()?);
        for idx in 0..MAX_PENDING_STEERING_GUIDANCE {
            let item = SteeringGuidance::try_new(format!("g-{idx}")).ok()?;
            drop(coord.inject_guidance(item).ok()?);
            assert_eq!(coord.pending_guidance().len(), idx + 1);
        }
        let overflow = SteeringGuidance::try_new("overflow".to_owned()).ok()?;
        let err = coord.inject_guidance(overflow);
        assert_eq!(
            err,
            Err(RuntimeError::Steering(SteeringError::QueueFull {
                max: MAX_PENDING_STEERING_GUIDANCE,
            }))
        );
        assert!(err.err().is_some_and(|e| {
            e.to_string().contains(&MAX_PENDING_STEERING_GUIDANCE.to_string())
        }));
        // Resume and attempt dispatch: JobSubmitted durably consumes queued guidance before dispatch.
        drop(coord.resume_admissions().ok()?);
        assert_eq!(coord.tick().map(|o| o.kind()), Ok(TickKind::Progressed)); // JobCreated
        assert!(matches!(coord.tick(), Err(RuntimeError::Worker(_))));
        assert_eq!(coord.pending_guidance(), []);
        assert_eq!(
            coord.view().job_consumed_guidance(JobId::const_new::<1>()).len(),
            MAX_PENDING_STEERING_GUIDANCE
        );
        let while_pending_cleanup = SteeringGuidance::try_new("blocked".to_owned()).ok()?;
        assert!(matches!(
            coord.inject_guidance(while_pending_cleanup),
            Err(RuntimeError::PendingDispatchFailure(_))
        ));
        Some(())
    })();
    assert_eq!(checked, Some(()));
}
