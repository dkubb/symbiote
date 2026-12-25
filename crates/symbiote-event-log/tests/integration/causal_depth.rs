//! Integration tests for `CausalDepth`.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use proptest::prelude::*;
use symbiote_event_log::CausalDepth;

#[test]
fn causal_depth_enforces_bounds_and_increments() -> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(CausalDepth::ZERO.as_u16(), 0);
    assert_eq!(CausalDepth::ZERO.as_u32(), 0);
    assert_eq!(CausalDepth::MAX.as_u16(), 65_535);
    assert_eq!(CausalDepth::MAX.as_u32(), 65_535);

    let one = CausalDepth::try_new(1)?;
    assert_eq!(CausalDepth::ZERO.increment(), Some(one));
    assert_eq!(CausalDepth::MAX.increment(), None);
    assert!(CausalDepth::ZERO < one);
    assert_eq!(CausalDepth::ZERO.cmp(&one), std::cmp::Ordering::Less);
    assert_ne!(format!("{one:?}"), "");
    assert_eq!("0".parse::<CausalDepth>(), Ok(CausalDepth::ZERO));
    assert!("65536".parse::<CausalDepth>().is_err());
    assert!("bad".parse::<CausalDepth>().is_err());

    let mut hasher_a = DefaultHasher::new();
    one.hash(&mut hasher_a);
    let mut hasher_b = DefaultHasher::new();
    CausalDepth::try_new(1)?.hash(&mut hasher_b);
    assert_eq!(hasher_a.finish(), hasher_b.finish());
    Ok(())
}

#[cfg(feature = "serde")]
#[test]
fn causal_depth_serde_round_trips_and_rejects_above_max() -> Result<(), Box<dyn std::error::Error>>
{
    let depth = CausalDepth::try_new(12)?;
    let json = serde_json::to_string(&depth)?;
    let decoded: CausalDepth = serde_json::from_str(&json)?;
    assert_eq!(decoded, depth);
    assert!(serde_json::from_str::<CausalDepth>("65536").is_err());
    Ok(())
}

mod proptests {
    use super::*;

    proptest! {
        #[test]
        fn causal_depth_round_trips_valid_range(raw in 0u16..=65_535u16) {
            prop_assert_eq!(CausalDepth::try_new(raw).map(CausalDepth::as_u16), Ok(raw));
            prop_assert_eq!(CausalDepth::try_new(raw).map(CausalDepth::as_u32), Ok(u32::from(raw)));
        }
    }
}
