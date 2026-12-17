#[cfg(feature = "serde")]
use proptest::prelude::*;

#[cfg(feature = "serde")]
use super::InputPort;
#[cfg(feature = "serde")]
use crate::id::{PlaceId, PortKind};

#[cfg(feature = "serde")]
proptest! {
    #[test]
    fn nullable_guard_round_trips_distinct_states(
        place_raw in 1u16..=4096,
        is_control in any::<bool>(),
        guard in prop_oneof![
            Just(None),
            Just(Some(None)),
            any::<u8>().prop_map(|v| Some(Some(v))),
        ],
    ) {
        let place = PlaceId::try_from_u16(place_raw);
        prop_assert!(place.is_some());
        if let Some(place) = place {
            let kind = if is_control { PortKind::Control } else { PortKind::Dependency };
            let port = InputPort::new(place, kind, guard);
            let encoded = serde_json::to_string(&port);
            prop_assert!(encoded.is_ok());
            if let Ok(wire) = encoded {
                prop_assert_eq!(wire.contains("\"guard\""), guard.is_some());
                let decoded = serde_json::from_str::<InputPort<Option<u8>>>(&wire);
                prop_assert_eq!(decoded.ok(), Some(port));
            }
        }
    }
}

#[cfg(feature = "schemars")]
mod input_port {
    mod json_schema {
        mod schema_id {
            use alloc::borrow::Cow;
            use proptest::prelude::*;
            use schemars::JsonSchema;

            use crate::id::GuardTag;
            use crate::port::InputPort;

            fn pick_port_id(kind: u8) -> Cow<'static, str> {
                match kind % 3 {
                    0 => <InputPort<GuardTag> as JsonSchema>::schema_id(),
                    1 => <InputPort<u16> as JsonSchema>::schema_id(),
                    _ => <InputPort<bool> as JsonSchema>::schema_id(),
                }
            }

            proptest! {
                #[test]
                fn injective_across_guard_types(a in 0u8..3, b in 0u8..3) {
                    let id_a = pick_port_id(a);
                    let id_b = pick_port_id(b);
                    prop_assert_eq!(id_a == id_b, a == b);
                    prop_assert!(id_a.starts_with("symbiote_petri::port::InputPort<"));
                    prop_assert!(id_a.ends_with('>'));
                }
            }
        }
    }
}
