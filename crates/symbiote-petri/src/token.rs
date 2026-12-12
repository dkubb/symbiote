//! Colored `Token` trait and generic reference-carrying implementation.

use crate::id::GuardTag;

/// Trait for a colored `Token` that matches input-arc guard values.
pub trait GuardedToken<G> {
    /// Return `true` when this `Token` satisfies `guard`.
    fn matches_guard(&self, guard: &G) -> bool;
}

/// Generic immutable colored `Token` carrying provenance, data reference, and guard tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schemars", schemars(deny_unknown_fields))]
pub struct ColoredToken<R, D, G = GuardTag> {
    origin: R,
    data: D,
    tag: G,
}

impl<R, D, G> ColoredToken<R, D, G> {
    /// Create a colored `Token` from an origin reference, a data reference, and a guard tag.
    #[must_use]
    pub const fn new(origin: R, data: D, tag: G) -> Self {
        Self { origin, data, tag }
    }

    /// Return the origin reference stored in this `Token`.
    #[must_use]
    pub const fn origin(&self) -> &R {
        &self.origin
    }

    /// Return the data reference stored in this `Token`.
    #[must_use]
    pub const fn data(&self) -> &D {
        &self.data
    }

    /// Return the guard tag stored in this `Token`.
    #[must_use]
    pub const fn tag(&self) -> &G {
        &self.tag
    }

    /// Consume this `Token` and return its `(origin, data, tag)` tuple.
    #[must_use]
    pub fn into_parts(self) -> (R, D, G) {
        (self.origin, self.data, self.tag)
    }
}

impl<R, D, G: PartialEq> GuardedToken<G> for ColoredToken<R, D, G> {
    fn matches_guard(&self, guard: &G) -> bool {
        self.tag == *guard
    }
}

#[cfg(test)]
mod tests {
    use super::{ColoredToken, GuardedToken};
    use crate::id::GuardTag;

    #[test]
    fn colored_token_exposes_parts_and_matches_guard() {
        let g1 = GuardTag::const_new::<1>();
        let g2 = GuardTag::const_new::<2>();
        let token = ColoredToken::new(10u64, 20u64, g1);

        assert_eq!(*token.origin(), 10);
        assert_eq!(*token.data(), 20);
        assert_eq!(*token.tag(), g1);
        assert!(token.matches_guard(&g1));
        assert!(!token.matches_guard(&g2));
        assert_eq!(token.into_parts(), (10, 20, g1));
    }
}
