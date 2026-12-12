//! Integration tests for `CausalRecord`.

use symbiote_event_log::{CausalRecord, EventId};

struct SampleFact {
    causes: Vec<EventId>,
}

impl CausalRecord for SampleFact {
    fn causes(&self) -> &[EventId] {
        &self.causes
    }
}

#[test]
fn causal_record_exposes_declared_causes() -> Result<(), Box<dyn std::error::Error>> {
    let cause = EventId::try_new(1, 1)?;
    let fact = SampleFact { causes: vec![cause] };
    assert_eq!(fact.causes(), &[cause]);
    Ok(())
}
