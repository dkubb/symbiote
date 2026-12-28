use alloc::borrow::ToOwned;
use alloc::string::ToString;
use alloc::vec;
use alloc::vec::Vec;

use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};

use symbiote_atlas::{
    ActionExecutionPlan, CapabilityClass, CostSummaryError, MAX_TOKEN_BUDGET,
    MAX_WORKFLOW_TOKEN_BUDGET, ModelName, ModelRoute, NativeOperation, ProviderFamily,
    RoutingPolicy, StepLabel, TokenBudget, WorkflowAction, WorkflowCostSummary,
    WorkflowCostSummaryError, composite_step, sequence,
};

#[cfg(feature = "serde")]
#[expect(
    clippy::duplicate_mod,
    reason = "blackbox_imports forbids cross-module crate::/super:: imports in tests/unit/"
)]
#[path = "../common/compact_codec.rs"]
mod compact_codec;

#[cfg(feature = "serde")]
mod compact_codec_contract {
    use alloc::string::{String, ToString};
    use alloc::vec;
    use alloc::vec::Vec;

    use serde::de::{Deserializer as _, VariantAccess as _};
    use serde::ser::Serializer as _;

    use super::compact_codec::{
        ArityBinaryDeserializer, BinToken, BinaryEnumAccess, CodecError, TokenSerializer,
        decode_tokens, encode_tokens,
    };

    struct OneElemVisitor;

    impl<'de> serde::de::Visitor<'de> for OneElemVisitor {
        type Value = u32;

        fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("one u32")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<u32, A::Error> {
            seq.next_element::<u32>()?.ok_or_else(|| serde::de::Error::invalid_length(0, &self))
        }

        fn visit_newtype_struct<D: serde::de::Deserializer<'de>>(
            self,
            deserializer: D,
        ) -> Result<u32, D::Error> {
            serde::Deserialize::deserialize(deserializer)
        }
    }

    #[test]
    fn enforces_scalar_seq_and_tuple_codec_contract() {
        assert_eq!(<CodecError as serde::ser::Error>::custom("ser").to_string(), "ser");
        assert_eq!(<CodecError as serde::de::Error>::custom("de").to_string(), "de");
        assert_eq!(encode_tokens(&7u16, false, None), Ok(vec![BinToken::U16(7)]));
        assert_eq!(encode_tokens(&8u32, false, None), Ok(vec![BinToken::U32(8)]));
        assert_eq!(encode_tokens(&9u64, false, None), Ok(vec![BinToken::U64(9)]));
        assert_eq!(decode_tokens::<u16>(vec![BinToken::U16(7)]), Ok(7));
        assert_eq!(decode_tokens::<u32>(vec![BinToken::U32(8)]), Ok(8));
        assert_eq!(decode_tokens::<u64>(vec![BinToken::U64(9)]), Ok(9));
        assert_eq!(
            decode_tokens::<String>(vec![BinToken::Str(String::from("ok"))]),
            Ok(String::from("ok"))
        );
        assert!(decode_tokens::<u16>(vec![BinToken::U32(1)]).is_err());
        assert!(decode_tokens::<u32>(vec![BinToken::U16(1)]).is_err());
        assert!(decode_tokens::<u64>(vec![BinToken::U16(1)]).is_err());
        assert!(decode_tokens::<String>(vec![BinToken::U16(1)]).is_err());
        assert!(decode_tokens::<u16>(vec![]).is_err());
        assert!(decode_tokens::<u32>(vec![]).is_err());
        assert!(decode_tokens::<u64>(vec![]).is_err());
        assert!(decode_tokens::<String>(vec![]).is_err());
        assert!(decode_tokens::<Vec<u32>>(vec![]).is_err());
        assert!(decode_tokens::<u16>(vec![BinToken::U16(1), BinToken::U16(2)]).is_err());

        let seq_tokens = encode_tokens(&vec![1u32, 2u32], false, None);
        assert_eq!(seq_tokens, Ok(vec![BinToken::U64(2), BinToken::U32(1), BinToken::U32(2)]));
        assert_eq!(
            decode_tokens::<Vec<u32>>(vec![BinToken::U64(2), BinToken::U32(1), BinToken::U32(2)]),
            Ok(vec![1, 2])
        );
        assert_eq!(decode_tokens::<Vec<u32>>(vec![BinToken::U64(0)]), Ok(Vec::new()));
        assert_eq!(
            decode_tokens::<Vec<u32>>(vec![BinToken::U64(1u64 << 32)]),
            Err(CodecError(String::from("seq length overflow: 4294967296")))
        );
        assert!(decode_tokens::<Vec<u32>>(vec![BinToken::U32(1)]).is_err());
        assert!(encode_tokens(&vec![1u32], false, Some(0)).is_err());
        assert!(encode_tokens(&vec![1u32], false, Some(1)).is_err());

        let tup_tokens = encode_tokens(&(1u16, 2u32), false, None);
        assert_eq!(tup_tokens, Ok(vec![BinToken::U16(1), BinToken::U32(2)]));
        assert_eq!(
            decode_tokens::<(u16, u32)>(vec![BinToken::U16(1), BinToken::U32(2)]),
            Ok((1, 2))
        );
        assert!(encode_tokens(&(1u16, 2u32), false, Some(0)).is_err());
        assert!(encode_tokens(&(1u16, 2u32), false, Some(1)).is_err());
    }

    #[test]
    fn rejects_ignored_any_and_unsupported_types_and_exercises_variants() {
        assert!(decode_tokens::<serde::de::IgnoredAny>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<bool>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<i8>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<i16>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<i32>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<i64>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<u8>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<f32>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<f64>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<char>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<Option<u32>>(vec![BinToken::U32(0)]).is_err());
        assert!(decode_tokens::<()>(vec![BinToken::U32(0)]).is_err());
        assert!(
            decode_tokens::<alloc::collections::BTreeMap<u32, u32>>(vec![BinToken::U32(0)])
                .is_err()
        );

        let mut out = Vec::new();
        let mut step = 0usize;
        let mut ser = TokenSerializer {
            out: &mut out,
            human_readable: false,
            fail_at: None,
            step: &mut step,
        };
        assert!((&mut ser).serialize_bool(true).is_err());
        assert!((&mut ser).serialize_i8(0).is_err());
        assert!((&mut ser).serialize_i16(0).is_err());
        assert!((&mut ser).serialize_i32(0).is_err());
        assert!((&mut ser).serialize_i64(0).is_err());
        assert!((&mut ser).serialize_u8(0).is_err());
        assert!((&mut ser).serialize_f32(0.0).is_err());
        assert!((&mut ser).serialize_f64(0.0).is_err());
        assert!((&mut ser).serialize_char('a').is_err());
        assert!((&mut ser).serialize_bytes(b"a").is_err());
        assert!((&mut ser).serialize_none().is_err());
        assert!((&mut ser).serialize_some(&1u32).is_err());
        assert!((&mut ser).serialize_unit().is_err());
        assert!((&mut ser).serialize_unit_struct("U").is_err());
        assert!((&mut ser).serialize_unit_variant("E", 0, "A").is_err());
        assert!((&mut ser).serialize_tuple_struct("TS", 1).is_err());
        assert!((&mut ser).serialize_seq(None).is_err());

        let tv = (&mut ser).serialize_tuple_variant("E", 0, "A", 1);
        assert!(
            tv.and_then(|mut s| {
                let first = serde::ser::SerializeTupleVariant::serialize_field(&mut s, &1u32);
                assert!(first.is_ok());
                serde::ser::SerializeTupleVariant::end(s)
            })
            .is_ok()
        );
        let sv = (&mut ser).serialize_struct_variant("E", 1, "B", 1);
        assert!(
            sv.and_then(|mut s| {
                let first = serde::ser::SerializeStructVariant::serialize_field(&mut s, "x", &2u32);
                assert!(first.is_ok());
                serde::ser::SerializeStructVariant::end(s)
            })
            .is_ok()
        );
        ser.fail_at = Some(*ser.step);
        assert!((&mut ser).serialize_tuple_variant("E", 0, "A", 1).is_err());
        ser.fail_at = Some(*ser.step);
        assert!((&mut ser).serialize_struct_variant("E", 1, "B", 1).is_err());
        ser.fail_at = Some(*ser.step + 1);
        assert!(
            (&mut ser)
                .serialize_tuple_variant("E", 0, "A", 1)
                .and_then(|mut s| serde::ser::SerializeTupleVariant::serialize_field(&mut s, &1u32))
                .is_err()
        );
        ser.fail_at = Some(*ser.step + 1);
        assert!(
            (&mut ser)
                .serialize_struct_variant("E", 1, "B", 1)
                .and_then(|mut s| {
                    serde::ser::SerializeStructVariant::serialize_field(&mut s, "x", &1u32)
                })
                .is_err()
        );

        assert!((&mut ser).serialize_newtype_struct("NT", &42u32).is_ok());
    }

    #[test]
    fn exercises_enum_variant_and_error_deserialization_paths() {
        let mut de_nt = ArityBinaryDeserializer {
            tokens: vec![BinToken::U32(42)],
            pos: 0,
            human_readable: false,
        };
        assert_eq!((&mut de_nt).deserialize_newtype_struct("NT", OneElemVisitor), Ok(42));
        let mut de_err = ArityBinaryDeserializer {
            tokens: vec![BinToken::U32(0)],
            pos: 0,
            human_readable: false,
        };
        assert!((&mut de_err).deserialize_unit_struct("U", serde::de::IgnoredAny).is_err());
        assert!((&mut de_err).deserialize_tuple_struct("TS", 2, serde::de::IgnoredAny).is_err());
        assert!((&mut de_err).deserialize_bytes(serde::de::IgnoredAny).is_err());
        assert!((&mut de_err).deserialize_byte_buf(serde::de::IgnoredAny).is_err());
        let mut de_unit_v =
            ArityBinaryDeserializer { tokens: vec![], pos: 0, human_readable: false };
        assert!(BinaryEnumAccess { de: &mut de_unit_v }.unit_variant().is_err());
        let mut de_tup_v = ArityBinaryDeserializer {
            tokens: vec![BinToken::U32(7)],
            pos: 0,
            human_readable: false,
        };
        assert_eq!(BinaryEnumAccess { de: &mut de_tup_v }.tuple_variant(1, OneElemVisitor), Ok(7));
        let mut de_tup_err = ArityBinaryDeserializer {
            tokens: vec![BinToken::U16(7)],
            pos: 0,
            human_readable: false,
        };
        assert!(BinaryEnumAccess { de: &mut de_tup_err }.tuple_variant(1, OneElemVisitor).is_err());
        let mut de_tup_empty =
            ArityBinaryDeserializer { tokens: vec![], pos: 0, human_readable: false };
        assert!(
            BinaryEnumAccess { de: &mut de_tup_empty }.tuple_variant(0, OneElemVisitor).is_err()
        );
        let mut de_struct_v = ArityBinaryDeserializer {
            tokens: vec![BinToken::U32(9)],
            pos: 0,
            human_readable: false,
        };
        assert_eq!(
            BinaryEnumAccess { de: &mut de_struct_v }.struct_variant(&["x"], OneElemVisitor),
            Ok(9)
        );
        let mut de_id = ArityBinaryDeserializer {
            tokens: vec![
                BinToken::U32(0),
                BinToken::Str(String::from("k")),
                BinToken::U16(1),
                BinToken::U64(9),
                BinToken::NotEnum,
            ],
            pos: 0,
            human_readable: false,
        };
        for _ in 0..5 {
            assert!((&mut de_id).deserialize_identifier(serde::de::IgnoredAny).is_ok());
        }
        assert!((&mut de_id).deserialize_identifier(serde::de::IgnoredAny).is_err());
        let mut de_str = ArityBinaryDeserializer {
            tokens: vec![BinToken::U32(0), BinToken::Str(String::from("hi"))],
            pos: 0,
            human_readable: false,
        };
        assert!((&mut de_str).deserialize_str(serde::de::IgnoredAny).is_err());
        assert!((&mut de_str).deserialize_str(serde::de::IgnoredAny).is_ok());
        assert!((&mut de_str).deserialize_str(serde::de::IgnoredAny).is_err());
    }
}

fn route(provider: ProviderFamily, raw_model: &str, budget: TokenBudget) -> Option<ModelRoute> {
    ModelName::try_new(raw_model.to_owned())
        .ok()
        .map(|model| ModelRoute::new(provider, model, budget))
}

fn sample_policy() -> Option<RoutingPolicy> {
    let plan = route(ProviderFamily::OpenAi, "gpt-5.4", TokenBudget::const_new::<64_000>());
    let implement =
        route(ProviderFamily::CodexCli, "gpt-5.4-codex", TokenBudget::const_new::<128_000>());
    let review =
        route(ProviderFamily::Gemini, "gemini-2.5-pro", TokenBudget::const_new::<96_000>());
    let fixup =
        route(ProviderFamily::Anthropic, "claude-sonnet-4-6", TokenBudget::const_new::<48_000>());
    let summarize = route(
        ProviderFamily::AntigravityCli,
        "gemini-2.5-flash",
        TokenBudget::const_new::<16_000>(),
    );
    plan.zip(implement).zip(review).zip(fixup).zip(summarize).map(
        |((((plan_r, impl_r), review_r), fixup_r), sum_r)| {
            RoutingPolicy::new(plan_r, impl_r, review_r, fixup_r, sum_r)
        },
    )
}

fn native_action(label: &str, op: NativeOperation) -> Option<WorkflowAction> {
    StepLabel::try_new(label.to_owned()).ok().map(|lbl| WorkflowAction::native(lbl, op))
}

fn llm_action(label: &str, cap: CapabilityClass) -> Option<WorkflowAction> {
    StepLabel::try_new(label.to_owned()).ok().map(|lbl| WorkflowAction::llm(lbl, cap))
}

fn repeat_composite(
    child: &WorkflowNet<WorkflowAction>,
    count: u16,
) -> Option<WorkflowNet<WorkflowAction>> {
    let places: Option<Vec<PlaceId>> = (1..=count + 1).map(PlaceId::try_from_u16).collect();
    places.and_then(|places| {
        let transitions: Option<Vec<Transition<WorkflowAction>>> = (1..=count)
            .map(|i| {
                TransitionId::try_from_u16(i).and_then(|tid| {
                    let input = InputPort::dependency(places[usize::from(i - 1)], None);
                    let output = places[usize::from(i)];
                    Transition::try_composite(tid, vec![input], vec![output], child.clone()).ok()
                })
            })
            .collect();
        let entry = places[0];
        let exit = places[usize::from(count)];
        transitions
            .and_then(|trs| PetriNet::try_new(places, trs).ok())
            .and_then(|net| WorkflowNet::try_new(net, entry, exit, Vec::new()).ok())
    })
}

mod model_route {
    use super::*;

    #[test]
    fn exposes_accessors_and_into_parts() {
        let checked =
            route(ProviderFamily::Gemini, "gemini-2.5-pro", TokenBudget::const_new::<50_000>())
                .map(|r| {
                    assert_eq!(*r.provider(), ProviderFamily::Gemini);
                    assert_eq!(r.model().as_str(), "gemini-2.5-pro");
                    assert_eq!(r.token_budget().as_u32(), 50_000);
                    let (p, m, b) = r.into_parts();
                    assert_eq!(p, ProviderFamily::Gemini);
                    assert_eq!(m.as_str(), "gemini-2.5-pro");
                    assert_eq!(b.as_u32(), 50_000);
                });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_unknown_fields_and_zero_budget() {
        let checked = route(ProviderFamily::OpenAi, "gpt-5.4", TokenBudget::const_new::<10_000>())
            .map(|r| {
                let encoded = serde_json::to_string(&r);
                assert_eq!(
                    encoded.ok().and_then(|raw| serde_json::from_str::<ModelRoute>(&raw).ok()),
                    Some(r)
                );
                assert!(
                    serde_json::from_str::<ModelRoute>(
                        r#"{"provider":"openai","model":"gpt-5.4","token_budget":0}"#
                    )
                    .is_err()
                );
                assert!(
                    serde_json::from_str::<ModelRoute>(
                        r#"{"provider":"openai","model":"gpt-5.4","token_budget":10,"extra":1}"#
                    )
                    .is_err()
                );
                assert!(serde_json::from_str::<ModelRoute>(r#"["openai","gpt-5.4",10]"#).is_err());
                assert!(serde_json::from_str::<ModelRoute>("123").is_err());
            });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(ModelRoute);
        assert!(schema.as_object().is_some());
    }
}

mod action_execution_plan {
    use super::*;

    #[test]
    fn reports_zero_for_native_and_route_budget_for_llm() {
        let checked = route(ProviderFamily::OpenAi, "gpt-5.4", TokenBudget::const_new::<42_000>())
            .map(|r| {
                let native =
                    ActionExecutionPlan::Native { operation: NativeOperation::FormatCheck };
                assert_eq!(native.token_cost_bound(), 0);

                let llm = ActionExecutionPlan::Llm { capability: CapabilityClass::Plan, route: r };
                assert_eq!(llm.token_cost_bound(), 42_000);
            });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_invalid_and_duplicate_fields() {
        let checked =
                route(ProviderFamily::Gemini, "gemini-2.5-pro", TokenBudget::const_new::<80_000>())
                    .map(|r| {
                        let native =
                            ActionExecutionPlan::Native { operation: NativeOperation::VerifyGate };
                        let native_json = serde_json::to_string(&native);
                        assert_eq!(
                            native_json.as_deref().ok(),
                            Some(r#"{"kind":"native","operation":"verify_gate"}"#)
                        );
                        assert_eq!(
                            native_json.ok().and_then(|raw| {
                                serde_json::from_str::<ActionExecutionPlan>(&raw).ok()
                            }),
                            Some(native)
                        );

                        let llm = ActionExecutionPlan::Llm {
                            capability: CapabilityClass::Review,
                            route: r,
                        };
                        let llm_json = serde_json::to_string(&llm);
                        assert_eq!(
                            llm_json.ok().and_then(|raw| {
                                serde_json::from_str::<ActionExecutionPlan>(&raw).ok()
                            }),
                            Some(llm)
                        );

                        let route_json = r#"{"provider":"gemini","model":"gemini-2.5-pro","token_budget":80000}"#;
                        let invalid_payloads = [
                            "123".to_owned(),
                            r#"["native","verify_gate"]"#.to_owned(),
                            r"{1:2}".to_owned(),
                            r#"{"operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"native","kind":"llm","operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":123,"operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"bogus","operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"native"}"#.to_owned(),
                            r#"{"kind":"native","operation":"verify_gate","operation":"lint_check"}"#.to_owned(),
                            r#"{"kind":"native","operation":"bogus"}"#.to_owned(),
                            r#"{"kind":"native","operation":"verify_gate","capability":"plan"}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"native","operation":"verify_gate","route":{route_json}}}"#),
                            r#"{"kind":"native","operation":"verify_gate","extra":true}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","route":{route_json}}}"#),
                            r#"{"kind":"llm","capability":"plan"}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","capability":"review","route":{route_json}}}"#),
                            alloc::format!(r#"{{"kind":"llm","capability":"bogus","route":{route_json}}}"#),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","route":{route_json},"route":{route_json}}}"#),
                            r#"{"kind":"llm","capability":"plan","route":123}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","route":{route_json},"operation":"verify_gate"}}"#),
                        ];
                        for payload in &invalid_payloads {
                            assert!(
                                serde_json::from_str::<ActionExecutionPlan>(payload).is_err(),
                                "expected invalid ActionExecutionPlan JSON to be rejected: {payload}"
                            );
                        }

                        let oversized_key = "k".repeat(256);
                        let oversized_key_json = alloc::format!(
                            r#"{{"kind":"native","operation":"verify_gate","{oversized_key}":1}}"#
                        );
                        let key_err =
                            serde_json::from_str::<ActionExecutionPlan>(&oversized_key_json)
                                .err()
                                .map(|err| err.to_string());
                        assert!(key_err.as_deref().is_some_and(|msg| msg.contains("<oversized>")));
                        assert!(
                            key_err.as_deref().is_some_and(|msg| !msg.contains(&oversized_key))
                        );

                        let oversized_kind = "x".repeat(256);
                        let oversized_kind_json = alloc::format!(
                            r#"{{"kind":"{oversized_kind}","operation":"verify_gate"}}"#
                        );
                        let kind_err =
                            serde_json::from_str::<ActionExecutionPlan>(&oversized_kind_json)
                                .err()
                                .map(|err| err.to_string());
                        assert!(kind_err.as_deref().is_some_and(|msg| msg.contains("<oversized>")));
                        assert!(
                            kind_err.as_deref().is_some_and(|msg| !msg.contains(&oversized_kind))
                        );

                        let non_string_key =
                            ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                                core::iter::once((1u32, 2u32)),
                            );
                        let non_str_err =
                            <ActionExecutionPlan as ::serde::Deserialize>::deserialize(non_string_key)
                                .err()
                                .map(|err| err.to_string());
                        assert!(
                            non_str_err
                                .as_deref()
                                .is_some_and(|msg| msg.contains("ActionExecutionPlan field"))
                        );
                    });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(ActionExecutionPlan);
        assert!(schema.as_object().is_some());
    }

    mod token_cost_bound {
        use super::*;

        #[test]
        fn returns_zero_for_native_and_route_budget_for_llm() {
            let checked = route(
                ProviderFamily::OpenAi,
                "gpt-5.4",
                TokenBudget::const_new::<42_000>(),
            )
            .map(|r| {
                let native =
                    ActionExecutionPlan::Native { operation: NativeOperation::FormatCheck };
                assert_eq!(native.token_cost_bound(), 0);

                let llm = ActionExecutionPlan::Llm { capability: CapabilityClass::Plan, route: r };
                assert_eq!(llm.token_cost_bound(), 42_000);
            });
            assert_eq!(checked, Some(()));
        }
    }

    #[cfg(feature = "serde")]
    mod serde {
        use super::*;

        mod serialize {
            use super::*;
            use compact_codec::{BinToken, encode_tokens};

            #[test]
            fn serializes_human_readable_json_and_compact_tuple_variants() {
                let checked = route(
                        ProviderFamily::Gemini,
                        "gemini-2.5-pro",
                        TokenBudget::const_new::<96_000>(),
                    )
                    .map(|r| {
                        let native =
                            ActionExecutionPlan::Native { operation: NativeOperation::FormatCheck };
                        assert_eq!(
                            serde_json::to_string(&native).ok().as_deref(),
                            Some(r#"{"kind":"native","operation":"format_check"}"#)
                        );
                        assert!(encode_tokens(&native, true, None).is_ok());
                        assert_eq!(
                            encode_tokens(&native, false, None),
                            Ok(vec![BinToken::U32(0), BinToken::Str("format_check".to_owned())])
                        );
                        for fail_step in 0..=4 {
                            assert!(encode_tokens(&native, true, Some(fail_step)).is_err());
                        }
                        assert!(encode_tokens(&native, false, Some(0)).is_err());

                        let llm = ActionExecutionPlan::Llm {
                            capability: CapabilityClass::Review,
                            route: r,
                        };
                        assert_eq!(
                            serde_json::to_string(&llm).ok().as_deref(),
                            Some(
                                r#"{"kind":"llm","capability":"review","route":{"provider":"gemini","model":"gemini-2.5-pro","token_budget":96000}}"#
                            )
                        );
                        assert!(encode_tokens(&llm, true, None).is_ok());
                        assert_eq!(
                            encode_tokens(&llm, false, None),
                            Ok(vec![
                                BinToken::U32(1),
                                BinToken::Str("review".to_owned()),
                                BinToken::Str("gemini".to_owned()),
                                BinToken::Str("gemini-2.5-pro".to_owned()),
                                BinToken::U32(96_000),
                            ])
                        );
                        for fail_step in 0..=6 {
                            assert!(encode_tokens(&llm, true, Some(fail_step)).is_err());
                        }
                        for fail_step in 0..=2 {
                            assert!(encode_tokens(&llm, false, Some(fail_step)).is_err());
                        }
                    });
                assert_eq!(checked, Some(()));
            }
        }
        mod deserialize {
            use super::*;
            use compact_codec::{BinToken, decode_tokens, decode_tokens_with_mode, encode_tokens};

            #[test]
            fn deserializes_compact_variants_and_rejects_invalid_discriminators() {
                let checked = route(
                    ProviderFamily::Gemini,
                    "gemini-2.5-pro",
                    TokenBudget::const_new::<96_000>(),
                )
                .map(|r| {
                    let native =
                        ActionExecutionPlan::Native { operation: NativeOperation::FormatCheck };
                    let llm =
                        ActionExecutionPlan::Llm { capability: CapabilityClass::Review, route: r };
                    for plan in [&native, &llm] {
                        let tokens = encode_tokens(plan, false, None).ok();
                        assert_eq!(
                            tokens.and_then(|t| decode_tokens::<ActionExecutionPlan>(t).ok()),
                            Some(plan.clone())
                        );
                    }

                    assert_eq!(
                        decode_tokens::<ActionExecutionPlan>(vec![
                            BinToken::Str("native".to_owned()),
                            BinToken::Str("format_check".to_owned()),
                        ]),
                        Ok(native)
                    );
                    assert_eq!(
                        decode_tokens::<ActionExecutionPlan>(vec![
                            BinToken::Str("llm".to_owned()),
                            BinToken::Str("review".to_owned()),
                            BinToken::Str("gemini".to_owned()),
                            BinToken::Str("gemini-2.5-pro".to_owned()),
                            BinToken::U32(96_000),
                        ]),
                        Ok(llm)
                    );

                    let valid_llm_compact = vec![
                        BinToken::U32(1),
                        BinToken::Str("review".to_owned()),
                        BinToken::Str("gemini".to_owned()),
                        BinToken::Str("gemini-2.5-pro".to_owned()),
                        BinToken::U32(96_000),
                    ];
                    let mut invalid_llm_capability = valid_llm_compact.clone();
                    invalid_llm_capability[1] = BinToken::Str("bogus".to_owned());
                    let mut invalid_llm_provider = valid_llm_compact;
                    invalid_llm_provider[2] = BinToken::U32(99);

                    let invalid_compact = [
                        vec![BinToken::NotEnum],
                        vec![BinToken::U32(2), BinToken::Str("format_check".to_owned())],
                        vec![BinToken::U16(0), BinToken::Str("format_check".to_owned())],
                        vec![
                            BinToken::Str("bogus".to_owned()),
                            BinToken::Str("format_check".to_owned()),
                        ],
                        vec![BinToken::U32(0), BinToken::Str("bogus".to_owned())],
                        invalid_llm_capability,
                        invalid_llm_provider,
                    ];
                    for bad in invalid_compact {
                        assert!(decode_tokens::<ActionExecutionPlan>(bad).is_err());
                    }
                    assert!(
                        decode_tokens_with_mode::<ActionExecutionPlan>(
                            vec![BinToken::U32(0)],
                            true,
                        )
                        .is_err()
                    );
                    let oversized = "x".repeat(256);
                    let oversized_err = decode_tokens::<ActionExecutionPlan>(vec![
                        BinToken::Str(oversized),
                        BinToken::Str("format_check".to_owned()),
                    ])
                    .err()
                    .map(|e| e.to_string());
                    assert!(oversized_err.as_deref().is_some_and(|m| m.contains("<oversized>")));
                });
                assert_eq!(checked, Some(()));
            }

            #[test]
            fn rejects_truncated_compact_variants() {
                let truncated = [
                    vec![],
                    vec![BinToken::U32(0)],
                    vec![BinToken::U32(1)],
                    vec![BinToken::U32(1), BinToken::Str("review".to_owned())],
                ];
                for bad in truncated {
                    assert!(decode_tokens::<ActionExecutionPlan>(bad).is_err());
                }
            }

            #[test]
            fn deserializes_strict_json_and_rejects_malformed_and_numeric_discriminators() {
                let checked = route(
                        ProviderFamily::Gemini,
                        "gemini-2.5-pro",
                        TokenBudget::const_new::<80_000>(),
                    )
                    .map(|r| {
                        let native =
                            ActionExecutionPlan::Native { operation: NativeOperation::VerifyGate };
                        let llm = ActionExecutionPlan::Llm {
                            capability: CapabilityClass::Review,
                            route: r,
                        };
                        for plan in [&native, &llm] {
                            let json = serde_json::to_string(plan).ok();
                            assert_eq!(
                                json.and_then(|raw| {
                                    serde_json::from_str::<ActionExecutionPlan>(&raw).ok()
                                }),
                                Some(plan.clone())
                            );
                        }

                        let route_json =
                            r#"{"provider":"gemini","model":"gemini-2.5-pro","token_budget":80000}"#;
                        let invalid = [
                            "123".to_owned(),
                            r#"["native","verify_gate"]"#.to_owned(),
                            r#"{"kind":0,"operation":"verify_gate"}"#.to_owned(),
                            alloc::format!(r#"{{"kind":1,"capability":"review","route":{route_json}}}"#),
                            r#"{"operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"native","kind":"llm","operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"bogus","operation":"verify_gate"}"#.to_owned(),
                            r#"{"kind":"native"}"#.to_owned(),
                            r#"{"kind":"native","operation":"verify_gate","operation":"lint_check"}"#.to_owned(),
                            r#"{"kind":"native","operation":"bogus"}"#.to_owned(),
                            r#"{"kind":"native","operation":"verify_gate","capability":"plan"}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"native","operation":"verify_gate","route":{route_json}}}"#),
                            r#"{"kind":"native","operation":"verify_gate","extra":true}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","route":{route_json}}}"#),
                            r#"{"kind":"llm","capability":"plan"}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","capability":"review","route":{route_json}}}"#),
                            alloc::format!(r#"{{"kind":"llm","capability":"bogus","route":{route_json}}}"#),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","route":{route_json},"route":{route_json}}}"#),
                            r#"{"kind":"llm","capability":"plan","route":123}"#.to_owned(),
                            alloc::format!(r#"{{"kind":"llm","capability":"plan","route":{route_json},"operation":"verify_gate"}}"#),
                        ];
                        for payload in &invalid {
                            assert!(serde_json::from_str::<ActionExecutionPlan>(payload).is_err());
                        }
                        let oversized = "k".repeat(256);
                        let oversized_key = alloc::format!(
                            r#"{{"kind":"native","operation":"verify_gate","{oversized}":1}}"#
                        );
                        assert!(
                            serde_json::from_str::<ActionExecutionPlan>(&oversized_key)
                                .err()
                                .map(|e| e.to_string())
                                .as_deref()
                                .is_some_and(|m| m.contains("<oversized>"))
                        );
                        let oversized_kind = alloc::format!(
                            r#"{{"kind":"{oversized}","operation":"verify_gate"}}"#
                        );
                        assert!(
                            serde_json::from_str::<ActionExecutionPlan>(&oversized_kind)
                                .err()
                                .map(|e| e.to_string())
                                .as_deref()
                                .is_some_and(|m| m.contains("<oversized>"))
                        );
                        let non_string_key =
                            ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                                core::iter::once((1u32, 2u32)),
                            );
                        assert!(
                            <ActionExecutionPlan as ::serde::Deserialize>::deserialize(
                                non_string_key
                            )
                            .is_err()
                        );
                    });
                assert_eq!(checked, Some(()));
            }
        }
    }

    #[cfg(feature = "proptest")]
    mod proptest {
        use super::*;

        mod arbitrary {
            use super::*;

            #[expect(
                clippy::module_inception,
                reason = "RTI mirrors proptest::arbitrary::Arbitrary::arbitrary_with as proptest::arbitrary::arbitrary::arbitrary_with"
            )]
            mod arbitrary {
                use super::*;

                mod arbitrary_with {
                    use ::proptest::prelude::Arbitrary;
                    use ::proptest::strategy::{Strategy, ValueTree};
                    use ::proptest::test_runner::TestRunner;

                    use super::*;

                    #[test]
                    fn generates_both_native_and_llm_plans_deterministically() {
                        let strategy = <ActionExecutionPlan as Arbitrary>::arbitrary_with(());
                        let mut runner = TestRunner::deterministic();
                        let mut saw_native = false;
                        let mut saw_llm = false;
                        for _ in 0..32 {
                            let generated = strategy.new_tree(&mut runner).map(|tree| {
                                let plan = tree.current();
                                match plan {
                                    ActionExecutionPlan::Native { .. } => {
                                        assert_eq!(plan.token_cost_bound(), 0);
                                        saw_native = true;
                                    }
                                    ActionExecutionPlan::Llm { .. } => {
                                        assert!(plan.token_cost_bound() >= 1);
                                        assert!(plan.token_cost_bound() <= MAX_TOKEN_BUDGET);
                                        saw_llm = true;
                                    }
                                }
                            });
                            assert_eq!(generated, Ok(()));
                        }
                        assert!(saw_native);
                        assert!(saw_llm);
                    }
                }
            }
        }
    }
}

mod routing_policy {
    use super::*;

    #[test]
    fn routes_every_capability_and_resolves_native_and_llm_actions() {
        let checked = sample_policy().map(|policy| {
            assert_eq!(policy.route_for(CapabilityClass::Plan), policy.plan());
            assert_eq!(policy.route_for(CapabilityClass::Implement), policy.implement());
            assert_eq!(policy.route_for(CapabilityClass::Review), policy.review());
            assert_eq!(policy.route_for(CapabilityClass::Fixup), policy.fixup());
            assert_eq!(policy.route_for(CapabilityClass::Summarize), policy.summarize());

            for &op in NativeOperation::members() {
                let action = native_action("native-step", op);
                assert_eq!(
                    action.as_ref().map(|a| policy.resolve_action(a)),
                    Some(ActionExecutionPlan::Native { operation: op })
                );
            }

            for &cap in CapabilityClass::members() {
                let action = llm_action("llm-step", cap);
                let expected = ActionExecutionPlan::Llm {
                    capability: cap,
                    route: policy.route_for(cap).clone(),
                };
                assert_eq!(action.as_ref().map(|a| policy.resolve_action(a)), Some(expected));
            }

            let (plan, implement, review, fixup, summarize) = policy.into_parts();
            assert_eq!(plan.model().as_str(), "gpt-5.4");
            assert_eq!(implement.model().as_str(), "gpt-5.4-codex");
            assert_eq!(review.model().as_str(), "gemini-2.5-pro");
            assert_eq!(fixup.model().as_str(), "claude-sonnet-4-6");
            assert_eq!(summarize.model().as_str(), "gemini-2.5-flash");
        });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_missing_capability_or_unknown_field() {
        let checked = sample_policy().map(|policy| {
            let encoded = serde_json::to_string(&policy);
            assert_eq!(
                encoded.ok().and_then(|raw| serde_json::from_str::<RoutingPolicy>(&raw).ok()),
                Some(policy)
            );
            assert!(serde_json::from_str::<RoutingPolicy>(r#"{"plan":{}}"#).is_err());
            assert!(serde_json::from_str::<RoutingPolicy>("[]").is_err());
        });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(RoutingPolicy);
        assert!(schema.as_object().is_some());
    }

    mod route_for {
        use super::*;

        #[test]
        fn returns_exact_route_for_each_capability_class() {
            let checked = sample_policy().map(|policy| {
                assert_eq!(policy.route_for(CapabilityClass::Plan), policy.plan());
                assert_eq!(policy.route_for(CapabilityClass::Implement), policy.implement());
                assert_eq!(policy.route_for(CapabilityClass::Review), policy.review());
                assert_eq!(policy.route_for(CapabilityClass::Fixup), policy.fixup());
                assert_eq!(policy.route_for(CapabilityClass::Summarize), policy.summarize());
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod resolve_action {
        use super::*;

        #[test]
        fn resolves_native_to_zero_token_plan_and_llm_to_routed_plan() {
            let checked = sample_policy().map(|policy| {
                for &op in NativeOperation::members() {
                    let action = native_action("native-step", op);
                    assert_eq!(
                        action.as_ref().map(|a| policy.resolve_action(a)),
                        Some(ActionExecutionPlan::Native { operation: op })
                    );
                }
                for &cap in CapabilityClass::members() {
                    let action = llm_action("llm-step", cap);
                    let expected = ActionExecutionPlan::Llm {
                        capability: cap,
                        route: policy.route_for(cap).clone(),
                    };
                    assert_eq!(action.as_ref().map(|a| policy.resolve_action(a)), Some(expected));
                }
            });
            assert_eq!(checked, Some(()));
        }
    }

    mod summarize_workflow {
        use super::*;

        #[test]
        fn summarizes_pure_native_mixed_and_composite_workflows() {
            let checked = sample_policy()
                .zip(native_action("setup", NativeOperation::WorktreeSetup))
                .zip(llm_action("impl", CapabilityClass::Implement))
                .zip(native_action("fmt", NativeOperation::FormatCheck))
                .zip(llm_action("review", CapabilityClass::Review))
                .map(|((((policy, setup), impl_step), fmt), review)| {
                    let pure_native = sequence(vec![setup.clone(), fmt.clone()]);
                    let native_summary =
                        pure_native.ok().and_then(|wf| policy.summarize_workflow(&wf).ok());
                    assert_eq!(
                        native_summary.map(|s| (
                            *s.native_transitions(),
                            *s.llm_transitions(),
                            *s.total_transitions(),
                            *s.max_llm_token_budget()
                        )),
                        Some((2, 0, 2, 0))
                    );

                    let child = sequence(vec![impl_step, fmt.clone()]).ok();
                    let wrapped = child.and_then(|c| composite_step(c).ok());
                    let mixed_summary = wrapped.and_then(|wf| policy.summarize_workflow(&wf).ok());
                    assert_eq!(
                        mixed_summary.map(|s| (
                            *s.native_transitions(),
                            *s.llm_transitions(),
                            *s.total_transitions(),
                            *s.max_llm_token_budget()
                        )),
                        Some((1, 1, 2, 128_000))
                    );

                    // Outer net with both atomic and composite transitions.
                    let inner = sequence(vec![review, fmt]).ok();
                    let p1 = PlaceId::const_new::<1>();
                    let p2 = PlaceId::const_new::<2>();
                    let p3 = PlaceId::const_new::<3>();
                    let combined = inner.and_then(|child_wf| {
                        let t1 = Transition::try_atomic(
                            TransitionId::const_new::<1>(),
                            vec![InputPort::dependency(p1, None)],
                            vec![p2],
                            setup,
                        )
                        .ok();
                        let t2 = Transition::try_composite(
                            TransitionId::const_new::<2>(),
                            vec![InputPort::dependency(p2, None)],
                            vec![p3],
                            child_wf,
                        )
                        .ok();
                        t1.zip(t2)
                            .and_then(|(a, b)| PetriNet::try_new(vec![p1, p2, p3], vec![a, b]).ok())
                            .and_then(|net| WorkflowNet::try_new(net, p1, p3, Vec::new()).ok())
                    });
                    let combined_summary =
                        combined.and_then(|wf| policy.summarize_workflow(&wf).ok());
                    assert_eq!(
                        combined_summary.map(|s| (
                            *s.native_transitions(),
                            *s.llm_transitions(),
                            *s.total_transitions(),
                            *s.max_llm_token_budget()
                        )),
                        Some((2, 1, 3, 96_000))
                    );
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn rejects_nested_composite_and_atomic_overflow_above_u16_max() {
            let checked = sample_policy()
                .zip(native_action("step", NativeOperation::FormatCheck))
                .map(|(policy, step)| {
                    // Build exact 65_535 atomic transitions via 255 * 255 + 510 = 65_535:
                    // First build 255 atomic transitions, then 255 composites = 65_025.
                    let leaf_255 = sequence(vec![step.clone(); 255]).ok();
                    let mid_255 = leaf_255.as_ref().and_then(|wf| repeat_composite(wf, 255));
                    // 255 * 255 = 65_025; two copies = 130_050 > 65_535 (triggers merge overflow).
                    let merge_overflow = mid_255.as_ref().and_then(|wf| repeat_composite(wf, 2));
                    assert_eq!(
                        merge_overflow.as_ref().map(|wf| policy.summarize_workflow(wf)),
                        Some(Err(CostSummaryError::TransitionCountOverflow))
                    );

                    // Wrapping the overflowing net inside another composite triggers child error propagation.
                    let nested_err = merge_overflow.and_then(|wf| composite_step(wf).ok());
                    assert_eq!(
                        nested_err.as_ref().map(|wf| policy.summarize_workflow(wf)),
                        Some(Err(CostSummaryError::TransitionCountOverflow))
                    );

                    // Exact 65_535 via 255 * 255 (65_025) + 255 + 255 = 65_535, followed by 1 atomic step -> atomic record_action overflow!
                    let atomic_overflow =
                        mid_255.zip(leaf_255).and_then(|(block_65025, block_255)| {
                            let p1 = PlaceId::const_new::<1>();
                            let p2 = PlaceId::const_new::<2>();
                            let p3 = PlaceId::const_new::<3>();
                            let p4 = PlaceId::const_new::<4>();
                            let p5 = PlaceId::const_new::<5>();
                            let t1 = Transition::try_composite(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                block_65025,
                            )
                            .ok();
                            let t2 = Transition::try_composite(
                                TransitionId::const_new::<2>(),
                                vec![InputPort::dependency(p2, None)],
                                vec![p3],
                                block_255.clone(),
                            )
                            .ok();
                            let t3 = Transition::try_composite(
                                TransitionId::const_new::<3>(),
                                vec![InputPort::dependency(p3, None)],
                                vec![p4],
                                block_255,
                            )
                            .ok();
                            let t4 = Transition::try_atomic(
                                TransitionId::const_new::<4>(),
                                vec![InputPort::dependency(p4, None)],
                                vec![p5],
                                step,
                            )
                            .ok();
                            t1.zip(t2)
                                .zip(t3)
                                .zip(t4)
                                .and_then(|(((tr1, tr2), tr3), tr4)| {
                                    PetriNet::try_new(
                                        vec![p1, p2, p3, p4, p5],
                                        vec![tr1, tr2, tr3, tr4],
                                    )
                                    .ok()
                                })
                                .and_then(|net| WorkflowNet::try_new(net, p1, p5, Vec::new()).ok())
                        });
                    assert_eq!(
                        atomic_overflow.as_ref().map(|wf| policy.summarize_workflow(wf)),
                        Some(Err(CostSummaryError::TransitionCountOverflow))
                    );
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn bounds_projection_at_u16_max_plus_one_for_million_action_workflow() {
            let checked = sample_policy()
                .zip(native_action("step", NativeOperation::FormatCheck))
                .map(|(policy, step)| {
                    let leaf_255 = sequence(vec![step.clone(); 255]).ok();
                    let mid_255 = leaf_255.as_ref().and_then(|wf| repeat_composite(wf, 255));
                    // 255 * 255 * 16 = 1_040_400 atomic actions; bounded projection rejects overflow.
                    let huge = mid_255.as_ref().and_then(|wf| repeat_composite(wf, 16));
                    assert_eq!(
                        huge.as_ref().map(|wf| policy.summarize_workflow(wf)),
                        Some(Err(CostSummaryError::TransitionCountOverflow))
                    );
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn accepts_exact_u16_max_and_rejects_u16_max_plus_one_boundary() {
            let checked = sample_policy()
                .zip(native_action("step", NativeOperation::FormatCheck))
                .map(|(policy, step)| {
                    let leaf_255 = sequence(vec![step.clone(); 255]).ok();
                    let mid_255 = leaf_255.as_ref().and_then(|wf| repeat_composite(wf, 255));

                    // Exact 65_536 atomic actions (u16::MAX + 1) rejects with TransitionCountOverflow.
                    let exact_max_plus_one =
                        mid_255.as_ref().zip(leaf_255.as_ref()).and_then(|(b65025, b255)| {
                            let p1 = PlaceId::const_new::<1>();
                            let p2 = PlaceId::const_new::<2>();
                            let p3 = PlaceId::const_new::<3>();
                            let p4 = PlaceId::const_new::<4>();
                            let p5 = PlaceId::const_new::<5>();
                            let t1 = Transition::try_composite(
                                TransitionId::const_new::<1>(),
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                b65025.clone(),
                            )
                            .ok();
                            let t2 = Transition::try_composite(
                                TransitionId::const_new::<2>(),
                                vec![InputPort::dependency(p2, None)],
                                vec![p3],
                                b255.clone(),
                            )
                            .ok();
                            let t3 = Transition::try_composite(
                                TransitionId::const_new::<3>(),
                                vec![InputPort::dependency(p3, None)],
                                vec![p4],
                                b255.clone(),
                            )
                            .ok();
                            let t4 = Transition::try_atomic(
                                TransitionId::const_new::<4>(),
                                vec![InputPort::dependency(p4, None)],
                                vec![p5],
                                step,
                            )
                            .ok();
                            t1.zip(t2)
                                .zip(t3)
                                .zip(t4)
                                .and_then(|(((tr1, tr2), tr3), tr4)| {
                                    PetriNet::try_new(
                                        vec![p1, p2, p3, p4, p5],
                                        vec![tr1, tr2, tr3, tr4],
                                    )
                                    .ok()
                                })
                                .and_then(|net| WorkflowNet::try_new(net, p1, p5, Vec::new()).ok())
                        });
                    assert_eq!(
                        exact_max_plus_one.as_ref().map(|wf| policy.summarize_workflow(wf)),
                        Some(Err(CostSummaryError::TransitionCountOverflow))
                    );
                    let exact_max = mid_255.zip(leaf_255).and_then(|(b65025, b255)| {
                        let p1 = PlaceId::const_new::<1>();
                        let p2 = PlaceId::const_new::<2>();
                        let p3 = PlaceId::const_new::<3>();
                        let p4 = PlaceId::const_new::<4>();
                        let t1 = Transition::try_composite(
                            TransitionId::const_new::<1>(),
                            vec![InputPort::dependency(p1, None)],
                            vec![p2],
                            b65025,
                        )
                        .ok();
                        let t2 = Transition::try_composite(
                            TransitionId::const_new::<2>(),
                            vec![InputPort::dependency(p2, None)],
                            vec![p3],
                            b255.clone(),
                        )
                        .ok();
                        let t3 = Transition::try_composite(
                            TransitionId::const_new::<3>(),
                            vec![InputPort::dependency(p3, None)],
                            vec![p4],
                            b255,
                        )
                        .ok();
                        t1.zip(t2)
                            .zip(t3)
                            .and_then(|((tr1, tr2), tr3)| {
                                PetriNet::try_new(vec![p1, p2, p3, p4], vec![tr1, tr2, tr3]).ok()
                            })
                            .and_then(|net| WorkflowNet::try_new(net, p1, p4, Vec::new()).ok())
                    });
                    assert_eq!(
                        exact_max
                            .as_ref()
                            .and_then(|wf| policy.summarize_workflow(wf).ok())
                            .map(WorkflowCostSummary::into_parts),
                        Some((65_535, 0, 65_535, 0))
                    );
                });
            assert_eq!(checked, Some(()));
        }
    }
}

mod cost_summary_error {
    use super::*;

    #[test]
    fn displays_overflow_message_and_implements_error() {
        let err = CostSummaryError::TransitionCountOverflow;
        assert!(err.to_string().contains("u16"));
        let dyn_err: &dyn core::error::Error = &err;
        assert_eq!(dyn_err.to_string(), err.to_string());
    }
}

mod workflow_cost_summary {
    use super::*;

    #[test]
    fn enforces_cross_field_count_and_budget_invariants() {
        let zero = WorkflowCostSummary::zero();
        assert_eq!(zero.into_parts(), (0, 0, 0, 0));

        let valid = WorkflowCostSummary::try_new(3, 2, 5, 160_000);
        assert_eq!(valid.map(WorkflowCostSummary::into_parts), Ok((3, 2, 5, 160_000)));
        assert!(WorkflowCostSummary::try_new_all(3, 2, 5, 160_000).is_ok());
        assert!(WorkflowCostSummary::try_new_all_capped(4, 3, 2, 5, 160_000).is_ok());

        assert_eq!(
            WorkflowCostSummary::try_new(2, 2, 5, 10_000),
            Err(WorkflowCostSummaryError::TransitionCountMismatch)
        );
        assert_eq!(
            WorkflowCostSummary::try_new(2, 0, 2, 1),
            Err(WorkflowCostSummaryError::TokenBudgetMismatch)
        );
        assert_eq!(
            WorkflowCostSummary::try_new(0, 1, 1, 0),
            Err(WorkflowCostSummaryError::TokenBudgetMismatch)
        );
        assert_eq!(
            WorkflowCostSummary::try_new(0, 1, 1, u64::from(MAX_TOKEN_BUDGET) + 1),
            Err(WorkflowCostSummaryError::TokenBudgetMismatch)
        );
        assert!(WorkflowCostSummary::try_new(0, 0, 0, MAX_WORKFLOW_TOKEN_BUDGET + 1).is_err());
        assert!(WorkflowCostSummary::try_new_all(2, 0, 5, 1).is_err());
        assert!(WorkflowCostSummary::try_new_all_capped(1, 2, 0, 5, 1).is_err());
    }

    #[test]
    fn record_action_merge_and_summarize_actions_respect_limits_and_zero_native_cost() {
        let checked = sample_policy()
            .zip(native_action("fmt", NativeOperation::FormatCheck))
            .zip(llm_action("plan", CapabilityClass::Plan))
            .map(|((policy, native), llm)| {
                let s0 = WorkflowCostSummary::zero();
                let s1 = s0.record_action(&policy, &native);
                assert_eq!(s1.map(WorkflowCostSummary::into_parts), Some((1, 0, 1, 0)));

                let s2 = s1.and_then(|s| s.record_action(&policy, &llm));
                assert_eq!(s2.map(WorkflowCostSummary::into_parts), Some((1, 1, 2, 64_000)));

                let max_native = WorkflowCostSummary::try_new(u16::MAX, 0, u16::MAX, 0).ok();
                assert_eq!(max_native.and_then(|s| s.record_action(&policy, &native)), None);

                let merged = s1.zip(s2).and_then(|(a, b)| a.merge(b));
                assert_eq!(merged.map(WorkflowCostSummary::into_parts), Some((2, 1, 3, 64_000)));
                assert_eq!(max_native.zip(s1).and_then(|(a, b)| a.merge(b)), None);

                let slice = vec![native.clone(), llm, native.clone()];
                let summarized = WorkflowCostSummary::summarize_actions(&policy, &slice);
                assert_eq!(
                    summarized.map(WorkflowCostSummary::into_parts),
                    Some((2, 1, 3, 64_000))
                );

                let oversized = vec![native; usize::from(u16::MAX) + 1];
                assert_eq!(WorkflowCostSummary::summarize_actions(&policy, &oversized), None);
            });
        assert_eq!(checked, Some(()));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trips_json_and_rejects_inconsistent_wire_values() {
        let checked = WorkflowCostSummary::try_new(2, 1, 3, 64_000).map(|summary| {
                let encoded = serde_json::to_string(&summary);
                assert_eq!(
                    encoded
                        .ok()
                        .and_then(|raw| serde_json::from_str::<WorkflowCostSummary>(&raw).ok()),
                    Some(summary)
                );
                assert!(
                    serde_json::from_str::<WorkflowCostSummary>(
                        r#"{"native_transitions":2,"llm_transitions":0,"total_transitions":2,"max_llm_token_budget":10}"#
                    )
                    .is_err()
                );
                assert!(
                    serde_json::from_str::<WorkflowCostSummary>("[2,1,3,64000]").is_err()
                );
            });
        assert_eq!(checked, Ok(()));
    }

    #[cfg(feature = "schemars")]
    #[test]
    fn exports_json_schema() {
        let schema = schemars::schema_for!(WorkflowCostSummary);
        let root = schema.as_value();
        assert_eq!(
            root.get("title").and_then(serde_json::Value::as_str),
            Some("WorkflowCostSummary")
        );
        assert_eq!(
            root.get("additionalProperties").and_then(serde_json::Value::as_bool),
            Some(false)
        );
        assert_eq!(root.get("oneOf").and_then(serde_json::Value::as_array).map(Vec::len), Some(2));
    }

    mod zero {
        use super::*;

        #[test]
        fn constructs_all_zero_summary() {
            assert_eq!(WorkflowCostSummary::zero().into_parts(), (0, 0, 0, 0));
        }
    }

    mod record_action {
        use super::*;

        #[test]
        fn records_native_llm_and_overflow_bounds() {
            let checked = sample_policy()
                .zip(native_action("fmt", NativeOperation::FormatCheck))
                .zip(llm_action("plan", CapabilityClass::Plan))
                .map(|((policy, native), llm)| {
                    let s0 = WorkflowCostSummary::zero();
                    let s1 = s0.record_action(&policy, &native);
                    assert_eq!(s1.map(WorkflowCostSummary::into_parts), Some((1, 0, 1, 0)));

                    let s2 = s1.and_then(|s| s.record_action(&policy, &llm));
                    assert_eq!(s2.map(WorkflowCostSummary::into_parts), Some((1, 1, 2, 64_000)));

                    let max_native = WorkflowCostSummary::try_new(u16::MAX, 0, u16::MAX, 0).ok();
                    assert_eq!(max_native.and_then(|s| s.record_action(&policy, &native)), None);
                    assert_eq!(max_native.and_then(|s| s.record_action(&policy, &llm)), None);
                });
            assert_eq!(checked, Some(()));
        }
    }

    mod merge {
        use super::*;

        #[test]
        fn sums_valid_summaries_and_rejects_u16_overflow() {
            let checked = WorkflowCostSummary::try_new(2, 1, 3, 64_000)
                .ok()
                .zip(WorkflowCostSummary::try_new(1, 2, 3, 96_000).ok())
                .zip(WorkflowCostSummary::try_new(u16::MAX, 0, u16::MAX, 0).ok())
                .map(|((a, b), max_native)| {
                    assert_eq!(
                        a.merge(b).map(WorkflowCostSummary::into_parts),
                        Some((3, 3, 6, 160_000))
                    );
                    assert_eq!(max_native.merge(a), None);
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn accepts_exact_u16_max_sum_and_rejects_u16_max_plus_one() {
            let checked = WorkflowCostSummary::try_new(65_534, 0, 65_534, 0)
                .ok()
                .zip(WorkflowCostSummary::try_new(0, 1, 1, u64::from(MAX_TOKEN_BUDGET)).ok())
                .zip(WorkflowCostSummary::try_new(1, 1, 2, u64::from(MAX_TOKEN_BUDGET)).ok())
                .zip(
                    WorkflowCostSummary::try_new(
                        10_000,
                        20_000,
                        30_000,
                        20_000 * u64::from(MAX_TOKEN_BUDGET),
                    )
                    .ok(),
                )
                .zip(
                    WorkflowCostSummary::try_new(
                        15_535,
                        20_000,
                        35_535,
                        20_000 * u64::from(MAX_TOKEN_BUDGET),
                    )
                    .ok(),
                )
                .zip(
                    WorkflowCostSummary::try_new(
                        15_536,
                        20_000,
                        35_536,
                        20_000 * u64::from(MAX_TOKEN_BUDGET),
                    )
                    .ok(),
                )
                .map(|(((((a65534, one_llm), two_mixed), left_30k), right_35535), right_35536)| {
                    assert_eq!(
                        a65534.merge(one_llm).map(WorkflowCostSummary::into_parts),
                        Some((65_534, 1, u16::MAX, u64::from(MAX_TOKEN_BUDGET)))
                    );
                    assert_eq!(a65534.merge(two_mixed), None);
                    assert_eq!(
                        left_30k.merge(right_35535).map(WorkflowCostSummary::into_parts),
                        Some((25_535, 40_000, u16::MAX, 40_000 * u64::from(MAX_TOKEN_BUDGET)))
                    );
                    assert_eq!(left_30k.merge(right_35536), None);
                });
            assert_eq!(checked, Some(()));
        }
    }

    mod summarize_actions {
        use super::*;

        #[test]
        fn summarizes_empty_mixed_and_rejects_oversized_slices() {
            let checked = sample_policy()
                .zip(native_action("fmt", NativeOperation::FormatCheck))
                .zip(llm_action("plan", CapabilityClass::Plan))
                .map(|((policy, native), llm)| {
                    assert_eq!(
                        WorkflowCostSummary::summarize_actions(&policy, &[])
                            .map(WorkflowCostSummary::into_parts),
                        Some((0, 0, 0, 0))
                    );
                    let slice = vec![native.clone(), llm, native.clone()];
                    assert_eq!(
                        WorkflowCostSummary::summarize_actions(&policy, &slice)
                            .map(WorkflowCostSummary::into_parts),
                        Some((2, 1, 3, 64_000))
                    );
                    let oversized = vec![native; usize::from(u16::MAX) + 1];
                    assert_eq!(WorkflowCostSummary::summarize_actions(&policy, &oversized), None);
                });
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn accepts_exact_u16_max_slice_and_rejects_u16_max_plus_one() {
            let checked = sample_policy()
                .zip(native_action("fmt", NativeOperation::FormatCheck))
                .zip(llm_action("plan", CapabilityClass::Plan))
                .map(|((policy, native), llm)| {
                    let mut actions = vec![native; usize::from(u16::MAX) - 1];
                    actions.push(llm.clone());
                    assert_eq!(actions.len(), usize::from(u16::MAX));
                    assert_eq!(
                        WorkflowCostSummary::summarize_actions(&policy, &actions)
                            .map(WorkflowCostSummary::into_parts),
                        Some((u16::MAX - 1, 1, u16::MAX, 64_000))
                    );

                    actions.push(llm);
                    assert_eq!(actions.len(), usize::from(u16::MAX) + 1);
                    assert_eq!(WorkflowCostSummary::summarize_actions(&policy, &actions), None);
                });
            assert_eq!(checked, Some(()));
        }
    }

    #[cfg(feature = "proptest")]
    mod proptest {
        use super::*;

        mod arbitrary {
            use super::*;

            #[expect(
                clippy::module_inception,
                reason = "RTI mirrors proptest::arbitrary::Arbitrary::arbitrary_with as proptest::arbitrary::arbitrary::arbitrary_with"
            )]
            mod arbitrary {
                use super::*;

                mod arbitrary_with {
                    use ::proptest::prelude::Arbitrary;
                    use ::proptest::strategy::{Strategy, ValueTree};
                    use ::proptest::test_runner::TestRunner;

                    use super::*;

                    #[test]
                    fn generates_zero_llm_and_positive_llm_summaries_deterministically() {
                        let strategy = <WorkflowCostSummary as Arbitrary>::arbitrary_with(());
                        let mut runner = TestRunner::deterministic();
                        let mut saw_zero_llm = false;
                        let mut saw_positive_llm = false;
                        for _ in 0..32 {
                            let generated = strategy.new_tree(&mut runner).map(|tree| {
                                let (native, llm, total, budget) = tree.current().into_parts();
                                assert_eq!(u32::from(native) + u32::from(llm), u32::from(total));
                                if llm == 0 {
                                    assert_eq!(budget, 0);
                                    saw_zero_llm = true;
                                } else {
                                    assert!(budget >= u64::from(llm));
                                    assert!(budget <= u64::from(llm) * u64::from(MAX_TOKEN_BUDGET));
                                    saw_positive_llm = true;
                                }
                            });
                            assert_eq!(generated, Ok(()));
                        }
                        assert!(saw_zero_llm);
                        assert!(saw_positive_llm);
                    }
                }
            }
        }
    }
}
