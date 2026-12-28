use alloc::borrow::ToOwned;

use proptest::prelude::*;

use symbiote_atlas::PatternJson;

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

#[expect(
    clippy::module_inception,
    reason = "RTI owner path mirrors module pattern and type Pattern"
)]
mod pattern {
    #[cfg(feature = "serde")]
    use alloc::string::String;
    use alloc::vec;

    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    use super::*;
    #[cfg(feature = "serde")]
    use symbiote_atlas::{MAX_PATTERN_JSON_BYTES, PatternSerializeError};
    use symbiote_atlas::{Pattern, PatternId, PatternVersion};

    proptest! {
        #[test]
        fn into_workflow_and_into_parts_preserve_constructed_components(
            raw_id in "[a-z0-9_/-]{1,32}",
            raw_ver in 1u16..=u16::MAX,
            action in "[a-z0-9_-]{1,24}",
        ) {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let tr = Transition::try_atomic(
                TransitionId::const_new::<1>(),
                vec![InputPort::<GuardTag>::dependency(p1, None)],
                vec![p2],
                action,
            );
            let id = PatternId::try_new(raw_id);
            let ver = PatternVersion::try_from_u16(raw_ver);
            let built = tr.ok().zip(id.ok()).zip(ver).and_then(|((tr, id), ver)| {
                let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
                let wf = WorkflowNet::try_new(net, p1, p2, vec![]).ok()?;
                Some((id, ver, wf))
            });
            let Some((id, ver, wf)) = built else {
                return Err(proptest::test_runner::TestCaseError::fail("valid pattern fixture"));
            };
            let pattern = Pattern::new(id.clone(), ver, wf.clone());
            prop_assert_eq!(pattern.clone().into_workflow(), wf.clone());
            prop_assert_eq!(pattern.into_parts(), (id, ver, wf));
        }
    }

    #[cfg(feature = "serde")]
    enum MaybeFailAction {
        Ok(String),
        Fail,
    }

    #[cfg(feature = "serde")]
    impl serde::Serialize for MaybeFailAction {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            match self {
                Self::Ok(s) => serializer.serialize_str(s),
                Self::Fail => Err(serde::ser::Error::custom("injected action serialize error")),
            }
        }
    }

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
                vec![InputPort::<GuardTag>::dependency(p1, None)],
                vec![p2],
                action,
            );
            let id = PatternId::try_new(raw_id);
            let ver = PatternVersion::try_from_u16(raw_ver);
            let built = tr.ok().zip(id.ok()).zip(ver).and_then(|((tr, id), ver)| {
                let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
                let wf = WorkflowNet::try_new(net, p1, p2, vec![]).ok()?;
                Some(Pattern::new(id, ver, wf))
            });
            let Some(pattern) = built else {
                return Err(proptest::test_runner::TestCaseError::fail("valid pattern fixture"));
            };
            let encoded = pattern.to_json();
            prop_assert!(encoded.is_ok());
            if let Ok(pj) = encoded {
                let decoded = Pattern::<String>::from_json(&pj);
                prop_assert_eq!(decoded.ok(), Some(pattern));
            }
        }

        #[test]
        fn to_json_enforces_serialize_errors_and_max_byte_limit(
            raw_id in "[a-z0-9_/-]{1,16}",
            raw_ver in 1u16..=100,
            mode in 0u8..3,
        ) {
            let p1 = PlaceId::const_new::<1>();
            let p2 = PlaceId::const_new::<2>();
            let action = match mode {
                0 => MaybeFailAction::Ok("ok".to_owned()),
                1 => MaybeFailAction::Fail,
                _ => MaybeFailAction::Ok("a".repeat(MAX_PATTERN_JSON_BYTES + 1)),
            };
            let built = PatternId::try_new(raw_id)
                .ok()
                .zip(PatternVersion::try_from_u16(raw_ver))
                .zip(
                    Transition::try_atomic(
                        TransitionId::const_new::<1>(),
                        vec![InputPort::<GuardTag>::dependency(p1, None)],
                        vec![p2],
                        action,
                    )
                    .ok()
                    .and_then(|tr| PetriNet::try_new(vec![p1, p2], vec![tr]).ok())
                    .and_then(|net| WorkflowNet::try_new(net, p1, p2, vec![]).ok()),
                );
            prop_assert!(built.is_some());
            if let Some(((id, ver), wf)) = built {
                let pat = Pattern::new(id, ver, wf);
                let res = pat.to_json();
                match mode {
                    0 => prop_assert!(res.is_ok()),
                    1 => prop_assert!(matches!(res, Err(PatternSerializeError::Serialize(_)))),
                    _ => {
                        let is_oversized = matches!(
                            res,
                            Err(PatternSerializeError::ExceedsMaxBytes { actual, limit })
                                if actual > MAX_PATTERN_JSON_BYTES
                                    && limit == MAX_PATTERN_JSON_BYTES
                        );
                        prop_assert!(is_oversized);
                    }
                }
            }
        }

        #[test]
        fn deserialize_rejects_positional_unknown_duplicate_missing_and_malformed_fields(
            raw_id in "[a-z0-9_/-]{1,16}",
            raw_ver in 1u16..=100,
            short_unknown in "[a-z]{4,12}",
            oversized_extra in 1usize..=16,
        ) {
            let wf_json = r#"{"net":{"places":[1,2],"transitions":[{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":"step"}}]},"entry":1,"exit":2,"terminals":[]}"#;

            // Positional array hits PatternVisitor::expecting.
            let positional = alloc::format!(r#"["{raw_id}",{raw_ver},{wf_json}]"#);
            prop_assert!(serde_json::from_str::<Pattern<String>>(&positional).is_err());

            // Non-string field identifier hits PatternFieldVisitor::expecting via public Deserialize.
            let bad_map: serde::de::value::MapDeserializer<'_, _, serde::de::value::Error> =
                serde::de::value::MapDeserializer::new(core::iter::once((u32::from(raw_ver), 2u32)));
            let field_err_msg = <Pattern<String> as serde::Deserialize>::deserialize(bad_map)
                .err()
                .map(|e| alloc::format!("{e}"));
            prop_assert!(field_err_msg.is_some_and(|msg| msg.contains("Pattern field")));

            // Short unknown field is echoed; >64-byte unknown field is bounded as `<oversized>`.
            if !matches!(short_unknown.as_str(), "id" | "version" | "workflow") {
                let short_wire = alloc::format!(
                    r#"{{"id":"{raw_id}","version":{raw_ver},"workflow":{wf_json},"{short_unknown}":1}}"#
                );
                let short_err_msg = serde_json::from_str::<Pattern<String>>(&short_wire)
                    .err()
                    .map(|e| alloc::format!("{e}"));
                prop_assert!(short_err_msg.is_some_and(|msg| msg.contains(&short_unknown)));
            }
            let long_key = "k".repeat(64 + oversized_extra);
            let long_wire = alloc::format!(
                r#"{{"id":"{raw_id}","version":{raw_ver},"workflow":{wf_json},"{long_key}":1}}"#
            );
            let long_err_msg = serde_json::from_str::<Pattern<String>>(&long_wire)
                .err()
                .map(|e| alloc::format!("{e}"));
            prop_assert!(long_err_msg.is_some_and(|msg| msg.contains("<oversized>")));

            let invalid_cases = [
                alloc::format!(r#"{{"id":"{raw_id}","id":"{raw_id}","version":{raw_ver},"workflow":{wf_json}}}"#),
                alloc::format!(r#"{{"id":"{raw_id}","version":{raw_ver},"version":{raw_ver},"workflow":{wf_json}}}"#),
                alloc::format!(r#"{{"id":"{raw_id}","version":{raw_ver},"workflow":{wf_json},"workflow":{wf_json}}}"#),
                alloc::format!(r#"{{"version":{raw_ver},"workflow":{wf_json}}}"#),
                alloc::format!(r#"{{"id":"{raw_id}","workflow":{wf_json}}}"#),
                alloc::format!(r#"{{"id":"{raw_id}","version":{raw_ver}}}"#),
                alloc::format!(r#"{{"id":123,"version":{raw_ver},"workflow":{wf_json}}}"#),
                alloc::format!(r#"{{"id":"{raw_id}","version":"bad","workflow":{wf_json}}}"#),
                alloc::format!(r#"{{"id":"{raw_id}","version":{raw_ver},"workflow":123}}"#),
            ];
            for bad in invalid_cases {
                prop_assert!(serde_json::from_str::<Pattern<String>>(&bad).is_err());
            }
        }
    }

    #[cfg(feature = "schemars")]
    mod json_schema {
        use alloc::string::String;

        use proptest::prelude::*;
        use schemars::JsonSchema;
        use symbiote_petri::GuardTag;

        use symbiote_atlas::{Pattern, pattern_json_schema};

        proptest! {
            #[test]
            fn pattern_json_schema_exports_closed_object_schema(_dummy in 0u8..1) {
                let schema_val = pattern_json_schema::<String, GuardTag>().to_value();
                let direct_val = schemars::schema_for!(Pattern<String, GuardTag>).to_value();
                prop_assert_eq!(&schema_val, &direct_val);
                prop_assert_eq!(
                    <Pattern<String, GuardTag> as JsonSchema>::schema_name(),
                    "Pattern"
                );
                prop_assert_eq!(
                    schema_val.get("additionalProperties"),
                    Some(&serde_json::json!(false))
                );
            }
        }

        mod schema_id {
            use alloc::borrow::Cow;
            use alloc::string::String;
            use proptest::prelude::*;
            use schemars::JsonSchema;
            use symbiote_petri::GuardTag;

            use symbiote_atlas::Pattern;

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
