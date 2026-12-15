//! Integration tests for `Proposal`.

use symbiote_event_log::{DiagnosticTimestamp, EventId, Proposal};

#[test]
fn proposal_constructs_with_default_and_diagnostic_metadata()
-> Result<(), Box<dyn std::error::Error>> {
    let id = EventId::try_new(1, 1)?;
    let plain = Proposal::new(id, "hello");
    assert_eq!(plain.id(), id);
    assert_eq!(*plain.payload(), "hello");
    assert_eq!(*plain.diagnostic(), ());
    assert_eq!(plain.into_parts(), (id, "hello", ()));

    let ts = DiagnosticTimestamp::new(42);
    let timed = Proposal::with_diagnostic(id, "world", ts);
    assert_eq!(timed.id(), id);
    assert_eq!(*timed.payload(), "world");
    assert_eq!(*timed.diagnostic(), ts);
    assert_eq!(timed.clone().into_parts(), (id, "world", ts));
    assert_ne!(format!("{timed:?}"), "");
    Ok(())
}

#[cfg(feature = "serde")]
#[test]
fn proposal_serde_round_trips() -> Result<(), Box<dyn std::error::Error>> {
    let id = EventId::try_new(2, 3)?;
    let proposal = Proposal::with_diagnostic(id, String::from("fact"), DiagnosticTimestamp::new(9));
    let json = serde_json::to_string(&proposal)?;
    let decoded: Proposal<String, DiagnosticTimestamp> = serde_json::from_str(&json)?;
    assert_eq!(decoded, proposal);
    Ok(())
}
