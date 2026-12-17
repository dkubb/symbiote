use alloc::borrow::ToOwned;

use proptest::prelude::*;

use super::PatternJson;

mod pattern_json {
    use super::*;

    proptest! {
        #[test]
        fn trims_and_matches_byte_bounds(raw in "[a-z0-9{}\" :]{0,32}") {
            let trimmed = raw.trim_ascii().to_owned();
            let expected_ok = (2..=1_048_576).contains(&trimmed.len());
            let parsed = PatternJson::try_new(raw);
            prop_assert_eq!(parsed.is_ok(), expected_ok);
            if let Ok(pj) = parsed {
                prop_assert_eq!(pj.as_str(), trimmed.as_str());
            }
        }
    }
}

#[cfg(any(feature = "serde", feature = "schemars"))]
mod pattern {
    #[cfg(feature = "serde")]
    use alloc::string::String;
    #[cfg(feature = "serde")]
    use alloc::vec;

    #[cfg(feature = "serde")]
    use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};

    #[cfg(feature = "serde")]
    use super::*;
    #[cfg(feature = "serde")]
    use crate::id::{PatternId, PatternVersion};
    #[cfg(feature = "serde")]
    use crate::pattern::Pattern;

    #[cfg(feature = "serde")]
    proptest! {
        #[test]
        fn json_round_trip_preserves_pattern(
            raw_id in "[a-z0-9_/-]{1,32}",
            raw_ver in 1u16..=u16::MAX,
            action in "[a-z0-9_-]{1,24}",
        ) {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let tr = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::dependency(p1, None)],
                vec![p2],
                action,
            );
            let id = PatternId::try_new(raw_id);
            let ver = PatternVersion::try_from_u16(raw_ver);
            if let (Ok(tr), Ok(id), Some(ver)) = (tr, id, ver)
                && let Ok(net) = PetriNet::try_new(vec![p1, p2], vec![tr])
                && let Ok(wf) = WorkflowNet::try_new(net, p1, p2, vec![])
            {
                let pattern = Pattern::new(id, ver, wf);
                let encoded = pattern.to_json();
                prop_assert!(encoded.is_ok());
                if let Ok(pj) = encoded {
                    let decoded = Pattern::<String>::from_json(&pj);
                    prop_assert_eq!(decoded.ok(), Some(pattern));
                }
            }
        }
    }

    #[cfg(feature = "schemars")]
    mod json_schema {
        mod schema_id {
            use alloc::borrow::Cow;
            use alloc::string::String;
            use proptest::prelude::*;
            use schemars::JsonSchema;
            use symbiote_petri::GuardTag;

            use crate::pattern::Pattern;

            fn pick_pattern_id(action: u8, guard: u8) -> Cow<'static, str> {
                match (action % 3, guard % 3) {
                    (0, 0) => <Pattern<String, GuardTag> as JsonSchema>::schema_id(),
                    (0, 1) => <Pattern<String, u16> as JsonSchema>::schema_id(),
                    (0, _) => <Pattern<String, bool> as JsonSchema>::schema_id(),
                    (1, 0) => <Pattern<u16, GuardTag> as JsonSchema>::schema_id(),
                    (1, 1) => <Pattern<u16, u16> as JsonSchema>::schema_id(),
                    (1, _) => <Pattern<u16, bool> as JsonSchema>::schema_id(),
                    (_, 0) => <Pattern<bool, GuardTag> as JsonSchema>::schema_id(),
                    (_, 1) => <Pattern<bool, u16> as JsonSchema>::schema_id(),
                    (_, _) => <Pattern<bool, bool> as JsonSchema>::schema_id(),
                }
            }

            proptest! {
                #[test]
                fn injective_across_parameter_pairs(
                    a1 in 0u8..3,
                    g1 in 0u8..3,
                    a2 in 0u8..3,
                    g2 in 0u8..3,
                ) {
                    let id1 = pick_pattern_id(a1, g1);
                    let id2 = pick_pattern_id(a2, g2);
                    prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                    prop_assert!(id1.starts_with("symbiote_atlas::pattern::Pattern<"));
                    prop_assert!(id1.contains(", "));
                    prop_assert!(id1.ends_with('>'));
                }
            }
        }
    }
}
