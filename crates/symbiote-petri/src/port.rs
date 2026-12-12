//! Input arc specification for a `Transition`.

use crate::id::{GuardTag, PlaceId, PortKind};

/// Guarded input arc connecting a `Place` to a `Transition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(deny_unknown_fields))]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[cfg_attr(feature = "schemars", schemars(deny_unknown_fields))]
pub struct InputPort<G = GuardTag> {
    place: PlaceId,
    kind: PortKind,
    #[cfg_attr(feature = "serde", serde(skip_serializing_if = "Option::is_none"))]
    guard: Option<G>,
}

impl<G> InputPort<G> {
    /// Create a new `InputPort` with an explicit `PlaceId`, `PortKind`, and optional guard.
    #[must_use]
    pub const fn new(place: PlaceId, kind: PortKind, guard: Option<G>) -> Self {
        Self { place, kind, guard }
    }

    /// Create a `Dependency` `InputPort` reading from `place`.
    #[must_use]
    pub const fn dependency(place: PlaceId, guard: Option<G>) -> Self {
        Self::new(place, PortKind::Dependency, guard)
    }

    /// Create a `Control` `InputPort` reading from `place`.
    #[must_use]
    pub const fn control(place: PlaceId, guard: Option<G>) -> Self {
        Self::new(place, PortKind::Control, guard)
    }

    /// Return the source `PlaceId` for this arc.
    #[must_use]
    pub const fn place(&self) -> PlaceId {
        self.place
    }

    /// Return the `PortKind` classification for this arc.
    #[must_use]
    pub const fn kind(&self) -> PortKind {
        self.kind
    }

    /// Return the optional guard predicate value for this arc.
    #[must_use]
    pub const fn guard(&self) -> Option<&G> {
        self.guard.as_ref()
    }

    /// Return `true` when this arc has kind `PortKind::Dependency`.
    #[must_use]
    pub const fn is_dependency(&self) -> bool {
        matches!(self.kind, PortKind::Dependency)
    }

    /// Return `true` when this arc has kind `PortKind::Control`.
    #[must_use]
    pub const fn is_control(&self) -> bool {
        matches!(self.kind, PortKind::Control)
    }
}

#[cfg(test)]
mod tests {
    use super::InputPort;
    use crate::id::{GuardTag, PlaceId, PortKind};

    #[test]
    fn input_port_constructors_preserve_fields() {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let g1 = GuardTag::const_new::<7>();

        let dep = InputPort::dependency(p1, Some(g1));
        assert_eq!(dep.place(), p1);
        assert_eq!(dep.kind(), PortKind::Dependency);
        assert_eq!(dep.guard(), Some(&g1));
        assert!(dep.is_dependency());
        assert!(!dep.is_control());

        let ctrl: InputPort = InputPort::control(p2, None);
        assert_eq!(ctrl.place(), p2);
        assert_eq!(ctrl.kind(), PortKind::Control);
        assert_eq!(ctrl.guard(), None);
        assert!(!ctrl.is_dependency());
        assert!(ctrl.is_control());
    }
}
