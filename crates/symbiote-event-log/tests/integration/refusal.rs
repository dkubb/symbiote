//! Integration tests for `Refusal`.

use symbiote_event_log::{EventId, Refusal};

#[test]
fn refusal_displays_every_variant_and_implements_error() -> Result<(), Box<dyn std::error::Error>> {
    let e1 = EventId::try_new(1, 5)?;
    let e2 = EventId::try_new(1, 3)?;

    let cases: Vec<(Refusal<&str>, &str)> = vec![
        (Refusal::RepeatedAcceptedId(e1), "event id 1:5 is already accepted"),
        (Refusal::RepeatedRejectedId(e1), "event id 1:5 is permanently rejected"),
        (Refusal::MissingCause(e2), "causal ancestor 1:3 is missing"),
        (
            Refusal::NonMonotonicProducerCause { proposed: e2, cause: e1 },
            "proposed event 1:3 does not strictly follow same-producer cause 1:5",
        ),
        (Refusal::DomainRejected("invalid state"), "domain check rejected proposal: invalid state"),
        (Refusal::CapacityExceeded, "event log capacity exceeded"),
    ];

    for (refusal, expected) in cases {
        assert_eq!(refusal.to_string(), expected);
        assert_eq!(refusal.clone(), refusal);
        assert_ne!(format!("{refusal:?}"), "");
        let as_error: &dyn core::error::Error = &refusal;
        assert_eq!(as_error.to_string(), expected);
    }
    Ok(())
}

#[cfg(feature = "serde")]
#[test]
fn refusal_serde_round_trips() -> Result<(), Box<dyn std::error::Error>> {
    let refusal: Refusal<String> = Refusal::NonMonotonicProducerCause {
        proposed: EventId::try_new(1, 2)?,
        cause: EventId::try_new(1, 4)?,
    };
    let json = serde_json::to_string(&refusal)?;
    let decoded: Refusal<String> = serde_json::from_str(&json)?;
    assert_eq!(decoded, refusal);
    Ok(())
}
