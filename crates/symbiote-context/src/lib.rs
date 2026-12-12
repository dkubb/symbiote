//! Bounded immutable context values, longest-common-prefix join, and
//! content-addressed input keys.

#![no_std]
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate alloc;

#[cfg(all(feature = "verus", verus_keep_ghost))]
#[allow(missing_docs)]
mod verus_proofs;

/// Immutable identifier that references a context value.
///
/// Valid identifiers lie in the inclusive range `1..=9_223_372_036_854_775_807`.
#[verin::domain(1..=9223372036854775807)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContextId(u64);

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use proptest::prelude::*;

    use super::ContextId;

    /// Bound to `spec/features/context.feature` (`@CTX-001`).
    #[test]
    fn ctx_001_context_id_accepts_valid_identifiers() {
        let min = ContextId::try_new(1);
        assert!(min.is_ok());
        assert_eq!(min.map(ContextId::into_inner), Ok(1));

        let max = ContextId::try_new(9_223_372_036_854_775_807);
        assert!(max.is_ok());
        assert_eq!(max.map(|id| *id.as_inner()), Ok(9_223_372_036_854_775_807));
    }

    /// Bound to `spec/features/context.feature` (`@CTX-002`).
    #[test]
    fn ctx_002_context_id_rejects_out_of_range_identifiers() {
        assert!(ContextId::try_new(0).is_err());
        assert!(ContextId::try_new(9_223_372_036_854_775_808).is_err());
        assert!(ContextId::try_new(u64::MAX).is_err());
    }

    #[test]
    fn context_id_const_new_ordering_and_parsing() {
        let first = ContextId::const_new::<1>();
        let second = ContextId::const_new::<2>();
        assert!(first < second);
        assert_eq!(first.to_string(), "1");
        assert_eq!(second.to_string(), "2");
        assert_eq!("42".parse::<ContextId>().ok(), ContextId::try_new(42).ok());
        assert!("0".parse::<ContextId>().is_err());
        assert!("not-a-number".parse::<ContextId>().is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn context_id_serde_round_trip_and_rejection() {
        let id = ContextId::const_new::<7>();
        let encoded = serde_json::to_string(&id);
        assert_eq!(encoded.as_deref().ok(), Some("7"));
        assert_eq!(serde_json::from_str::<ContextId>("7").ok(), Some(id));
        assert!(serde_json::from_str::<ContextId>("0").is_err());
        assert!(serde_json::from_str::<ContextId>("9223372036854775808").is_err());
    }

    #[cfg(feature = "proptest")]
    #[test]
    fn context_id_verin_boundary_probes() {
        verin::testing::assert_boundaries::<ContextId>();
    }

    proptest! {
        #[test]
        fn prop_context_id_accepts_in_range(raw in 1_u64..=9_223_372_036_854_775_807) {
            let id = ContextId::try_new(raw);
            prop_assert!(id.is_ok());
            prop_assert_eq!(id.map(ContextId::into_inner), Ok(raw));
        }

        #[test]
        fn prop_context_id_rejects_above_max(raw in 9_223_372_036_854_775_808_u64..=u64::MAX) {
            prop_assert!(ContextId::try_new(raw).is_err());
        }
    }
}
