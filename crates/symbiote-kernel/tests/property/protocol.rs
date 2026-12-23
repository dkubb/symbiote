use proptest::prelude::*;
use symbiote_event_log::{CausalRecord, EventId};

use super::{Command, Fact};
use crate::domain::JobId;

proptest! {
    #[test]
    fn fact_causes_returns_exact_declared_slice(seq in 1u64..=10_000, job_raw in 1u64..=10_000) {
        if let (Ok(eid), Some(job)) = (EventId::try_new(1, seq), JobId::try_from_u64(job_raw)) {
            let fact = Fact::JobSubmitted {
                job,
                deadline_epoch_ms: None,
                producer_descriptor_id: None,
                consumed_guidance_count: None,
                causes: vec![eid],
            };
            prop_assert_eq!(fact.causes(), &[eid]);
            let cmd = Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None };
            prop_assert_eq!(cmd, Command::SubmitJob { job, deadline_epoch_ms: None, producer_descriptor_id: None });
        }
    }
}
