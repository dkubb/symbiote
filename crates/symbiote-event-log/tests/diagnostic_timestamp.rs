//! Integration tests for `DiagnosticTimestamp`.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use symbiote_event_log::DiagnosticTimestamp;

#[test]
fn diagnostic_timestamp_wraps_and_exposes_raw_nanos() {
    let early = DiagnosticTimestamp::new(100);
    let late = DiagnosticTimestamp::new(200);

    assert_eq!(early.as_u64(), 100);
    assert_eq!(late.as_u64(), 200);
    assert!(early < late);
    assert_eq!(early.cmp(&late), std::cmp::Ordering::Less);
    assert_ne!(format!("{early:?}"), "");

    let mut hasher_a = DefaultHasher::new();
    early.hash(&mut hasher_a);
    let mut hasher_b = DefaultHasher::new();
    DiagnosticTimestamp::new(100).hash(&mut hasher_b);
    assert_eq!(hasher_a.finish(), hasher_b.finish());
}

#[cfg(feature = "serde")]
#[test]
fn diagnostic_timestamp_serde_round_trips() -> Result<(), Box<dyn std::error::Error>> {
    let ts = DiagnosticTimestamp::new(1_700_000_000_000_000_000);
    let json = serde_json::to_string(&ts)?;
    let decoded: DiagnosticTimestamp = serde_json::from_str(&json)?;
    assert_eq!(decoded, ts);
    Ok(())
}
