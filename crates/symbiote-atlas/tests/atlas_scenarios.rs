//! Behavioral scenario tests bound 1:1 to `spec/features/atlas.feature`.

#![forbid(unsafe_code)]

use std::error::Error;

use symbiote_atlas::{PatternId, PatternVersion};

type TestResult = Result<(), Box<dyn Error>>;

/// Scenario `@ATLAS-01`: `PatternId` trims ASCII whitespace and accepts valid lowercase identifiers.
#[test]
fn atlas_01_pattern_id_trims_and_accepts_valid_identifiers() -> TestResult {
    let trimmed = PatternId::try_new(" \tcore/review_loop-1\n ".to_owned())?;
    assert_eq!(trimmed.as_str(), "core/review_loop-1");

    let max_raw = "a".repeat(64);
    let max_id = PatternId::try_new(max_raw.clone())?;
    assert_eq!(max_id.as_str(), max_raw.as_str());
    Ok(())
}

/// Scenario `@ATLAS-02`: `PatternId` rejects empty, oversized, uppercase, and non-ASCII identifiers.
#[test]
fn atlas_02_pattern_id_rejects_invalid_identifiers() {
    assert!(PatternId::try_new(String::new()).is_err());
    assert!(PatternId::try_new("   \t\r\n ".to_owned()).is_err());
    assert!(PatternId::try_new("a".repeat(65)).is_err());
    assert!(PatternId::try_new("Invalid/Upper".to_owned()).is_err());
    assert!(PatternId::try_new("bad.char".to_owned()).is_err());
    assert!(PatternId::try_new("caf\u{00e9}".to_owned()).is_err());
}

/// Scenario `@ATLAS-03`: `PatternVersion` enforces positive bounds and overflow-safe incrementing.
#[test]
fn atlas_03_pattern_version_bounds_and_next_version() -> TestResult {
    assert!(PatternVersion::try_new(0).is_err());

    let v1 = PatternVersion::try_new(1)?;
    let v2 = PatternVersion::try_new(2)?;
    let max = PatternVersion::try_new(65535)?;

    assert_eq!(v1.next_version(), Some(v2));
    assert_eq!(max.next_version(), None);
    Ok(())
}
