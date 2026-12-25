use alloc::borrow::ToOwned;
use core::num::NonZeroU32;

use proptest::prelude::*;
use verin::ClosedSet;

use super::{
    CapabilityClass, LlmTransition, MAX_TOKEN_BUDGET, NativeOperation, NativeTransition,
    ProviderFamily, StepLabel, TokenBudget, WorkflowAction,
};

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
}

mod native_operation {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..NativeOperation::members().len()) {
            let op = NativeOperation::members().get(idx).copied();
            prop_assert!(op.is_some());
            if let Some(op) = op {
                prop_assert_eq!(op.index(), idx);
                prop_assert_eq!(NativeOperation::parse(op.as_str()), Ok(op));
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_values_are_valid_closed_set_members(op in any::<NativeOperation>()) {
            prop_assert_eq!(NativeOperation::parse(op.as_str()), Ok(op));
        }
    }
}

mod capability_class {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..CapabilityClass::members().len()) {
            let cap = CapabilityClass::members().get(idx).copied();
            prop_assert!(cap.is_some());
            if let Some(cap) = cap {
                prop_assert_eq!(cap.index(), idx);
                prop_assert_eq!(CapabilityClass::parse(cap.as_str()), Ok(cap));
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_values_are_valid_closed_set_members(cap in any::<CapabilityClass>()) {
            prop_assert_eq!(CapabilityClass::parse(cap.as_str()), Ok(cap));
        }
    }
}

mod provider_family {
    use super::*;

    proptest! {
        #[test]
        fn index_and_wire_representation_round_trip(idx in 0usize..ProviderFamily::members().len()) {
            let family = ProviderFamily::members().get(idx).copied();
            prop_assert!(family.is_some());
            if let Some(family) = family {
                prop_assert_eq!(family.index(), idx);
                prop_assert_eq!(ProviderFamily::parse(family.as_str()), Ok(family));
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_values_are_valid_closed_set_members(family in any::<ProviderFamily>()) {
            prop_assert_eq!(ProviderFamily::parse(family.as_str()), Ok(family));
        }
    }
}

mod token_budget {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_bounded_positive_range(raw in 1u32..=3_000_000u32) {
            let nz = NonZeroU32::new(raw);
            prop_assert!(nz.is_some());
            if let Some(nz) = nz {
                let result = TokenBudget::try_new(nz);
                prop_assert_eq!(result.is_ok(), raw <= MAX_TOKEN_BUDGET);
                let raw_str = alloc::format!("{raw}");
                prop_assert_eq!(raw_str.parse::<TokenBudget>().ok(), result.ok());
                let non_numeric = alloc::format!("x{raw}");
                prop_assert!(non_numeric.parse::<TokenBudget>().is_err());
                if let Ok(budget) = result {
                    prop_assert_eq!(budget.as_u32(), raw);
                }
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_values_satisfy_positive_bounds(budget in any::<TokenBudget>()) {
            prop_assert!(budget.as_u32() >= 1);
            prop_assert!(budget.as_u32() <= MAX_TOKEN_BUDGET);
        }
    }

    mod as_u32 {
        use super::*;

        proptest! {
            #[test]
            fn returns_underlying_nonzero_value(raw in 1u32..=MAX_TOKEN_BUDGET) {
                let budget = NonZeroU32::new(raw).and_then(|nz| TokenBudget::try_new(nz).ok());
                prop_assert!(budget.is_some());
                if let Some(budget) = budget {
                    prop_assert_eq!(budget.as_u32(), raw);
                    prop_assert_eq!(budget.as_u32(), budget.into_inner().get());
                }
            }
        }
    }
}

mod step_label {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_trimmed_charset_and_length(raw in "[a-zA-Z0-9._:/ \\t-]{0,76}") {
            let trimmed = raw.trim_ascii().to_owned();
            let expected_ok = !trimmed.is_empty()
                && trimmed.len() <= 64
                && trimmed.bytes().all(is_identifier_byte);
            let result = StepLabel::try_new(raw);
            prop_assert_eq!(result.is_ok(), expected_ok);
            if let Ok(label) = result {
                prop_assert_eq!(label.as_str(), trimmed.as_str());
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_values_satisfy_step_label_bounds(label in any::<StepLabel>()) {
            prop_assert!(!label.as_str().is_empty());
            prop_assert!(label.as_str().len() <= 64);
        }
    }
}

mod native_transition {
    use super::*;

    proptest! {
        #[test]
        fn always_has_zero_token_cost_bound(
            raw_label in "[a-zA-Z0-9._:/-]{1,64}",
            op_idx in 0usize..NativeOperation::members().len(),
        ) {
            let built = StepLabel::try_new(raw_label).ok().zip(
                NativeOperation::members().get(op_idx).copied(),
            );
            prop_assert!(built.is_some());
            if let Some((label, op)) = built {
                let tr = NativeTransition::new(label, op);
                prop_assert_eq!(tr.token_cost_bound(), 0);
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_native_transitions_have_zero_token_cost(tr in any::<NativeTransition>()) {
            prop_assert_eq!(tr.token_cost_bound(), 0);
        }
    }

    mod token_cost_bound {
        use super::*;

        proptest! {
            #[test]
            fn is_always_zero_across_labels_and_operations(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                op_idx in 0usize..NativeOperation::members().len(),
            ) {
                let built = StepLabel::try_new(raw_label)
                    .ok()
                    .zip(NativeOperation::members().get(op_idx).copied());
                prop_assert!(built.is_some());
                if let Some((label, op)) = built {
                    let tr = NativeTransition::new(label, op);
                    prop_assert_eq!(tr.token_cost_bound(), 0);
                }
            }
        }
    }
}

mod llm_transition {
    use super::*;

    proptest! {
        #[test]
        fn preserves_capability_round_trip(
            raw_label in "[a-zA-Z0-9._:/-]{1,64}",
            cap_idx in 0usize..CapabilityClass::members().len(),
        ) {
            let built = StepLabel::try_new(raw_label).ok().zip(
                CapabilityClass::members().get(cap_idx).copied(),
            );
            prop_assert!(built.is_some());
            if let Some((label, cap)) = built {
                let tr = LlmTransition::new(label, cap);
                prop_assert_eq!(CapabilityClass::parse(tr.capability().as_str()), Ok(cap));
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_llm_transitions_preserve_capability(tr in any::<LlmTransition>()) {
            prop_assert_eq!(
                CapabilityClass::parse(tr.capability().as_str()),
                Ok(*tr.capability())
            );
        }
    }
}

mod workflow_action {
    use super::*;

    proptest! {
        #[test]
        fn preserves_label_and_disjoint_variant_classification(
            raw_label in "[a-zA-Z0-9._:/-]{1,64}",
            is_native in any::<bool>(),
            op_idx in 0usize..NativeOperation::members().len(),
            cap_idx in 0usize..CapabilityClass::members().len(),
        ) {
            let built = StepLabel::try_new(raw_label).ok().map(|label| {
                if is_native {
                    let op = NativeOperation::members()
                        .get(op_idx)
                        .copied()
                        .unwrap_or(NativeOperation::FormatCheck);
                    (label.clone(), WorkflowAction::native(label, op))
                } else {
                    let cap = CapabilityClass::members()
                        .get(cap_idx)
                        .copied()
                        .unwrap_or(CapabilityClass::Implement);
                    (label.clone(), WorkflowAction::llm(label, cap))
                }
            });
            prop_assert!(built.is_some());
            if let Some((label, action)) = built {
                prop_assert_eq!(action.label(), &label);
                prop_assert_eq!(action.is_native(), is_native);
                prop_assert_eq!(action.is_llm(), !is_native);
                prop_assert_eq!(action.as_native().is_some(), is_native);
                prop_assert_eq!(action.as_llm().is_some(), !is_native);
                #[cfg(feature = "serde")]
                {
                    let encoded = serde_json::to_string(&action);
                    prop_assert_eq!(
                        encoded
                            .ok()
                            .and_then(|raw| serde_json::from_str::<WorkflowAction>(&raw).ok()),
                        Some(action)
                    );
                }
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_actions_partition_into_native_or_llm(action in any::<WorkflowAction>()) {
            prop_assert_ne!(action.is_native(), action.is_llm());
        }
    }

    mod native {
        use super::*;

        proptest! {
            #[test]
            fn wraps_label_and_operation_in_native_variant(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                op_idx in 0usize..NativeOperation::members().len(),
            ) {
                let built = StepLabel::try_new(raw_label)
                    .ok()
                    .zip(NativeOperation::members().get(op_idx).copied());
                prop_assert!(built.is_some());
                if let Some((label, op)) = built {
                    let action = WorkflowAction::native(label.clone(), op);
                    prop_assert_eq!(
                        action,
                        WorkflowAction::Native(NativeTransition::new(label, op))
                    );
                }
            }
        }
    }

    mod llm {
        use super::*;

        proptest! {
            #[test]
            fn wraps_label_and_capability_in_llm_variant(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let built = StepLabel::try_new(raw_label)
                    .ok()
                    .zip(CapabilityClass::members().get(cap_idx).copied());
                prop_assert!(built.is_some());
                if let Some((label, cap)) = built {
                    let action = WorkflowAction::llm(label.clone(), cap);
                    prop_assert_eq!(
                        action,
                        WorkflowAction::Llm(LlmTransition::new(label, cap))
                    );
                }
            }
        }
    }

    mod label {
        use super::*;

        proptest! {
            #[test]
            fn preserves_label_across_both_variants(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                is_native in any::<bool>(),
                op_idx in 0usize..NativeOperation::members().len(),
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let built = StepLabel::try_new(raw_label).ok().map(|label| {
                    let action = if is_native {
                        WorkflowAction::native(label.clone(), NativeOperation::members()[op_idx])
                    } else {
                        WorkflowAction::llm(label.clone(), CapabilityClass::members()[cap_idx])
                    };
                    (label, action)
                });
                prop_assert!(built.is_some());
                if let Some((label, action)) = built {
                    prop_assert_eq!(action.label(), &label);
                }
            }
        }
    }

    mod is_native {
        use super::*;

        proptest! {
            #[test]
            fn matches_native_variant_membership(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                is_native in any::<bool>(),
                op_idx in 0usize..NativeOperation::members().len(),
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let action = StepLabel::try_new(raw_label).ok().map(|label| {
                    if is_native {
                        WorkflowAction::native(label, NativeOperation::members()[op_idx])
                    } else {
                        WorkflowAction::llm(label, CapabilityClass::members()[cap_idx])
                    }
                });
                prop_assert!(action.is_some());
                if let Some(action) = action {
                    prop_assert_eq!(action.is_native(), is_native);
                }
            }
        }
    }

    mod is_llm {
        use super::*;

        proptest! {
            #[test]
            fn matches_llm_variant_membership(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                is_llm in any::<bool>(),
                op_idx in 0usize..NativeOperation::members().len(),
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let action = StepLabel::try_new(raw_label).ok().map(|label| {
                    if is_llm {
                        WorkflowAction::llm(label, CapabilityClass::members()[cap_idx])
                    } else {
                        WorkflowAction::native(label, NativeOperation::members()[op_idx])
                    }
                });
                prop_assert!(action.is_some());
                if let Some(action) = action {
                    prop_assert_eq!(action.is_llm(), is_llm);
                }
            }
        }
    }

    mod as_native {
        use super::*;

        proptest! {
            #[test]
            fn returns_some_for_native_and_none_for_llm(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                is_native in any::<bool>(),
                op_idx in 0usize..NativeOperation::members().len(),
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let built = StepLabel::try_new(raw_label).ok().map(|label| {
                    let op = NativeOperation::members()[op_idx];
                    let cap = CapabilityClass::members()[cap_idx];
                    if is_native {
                        let expected = NativeTransition::new(label.clone(), op);
                        (Some(expected), WorkflowAction::native(label, op))
                    } else {
                        (None, WorkflowAction::llm(label, cap))
                    }
                });
                prop_assert!(built.is_some());
                if let Some((expected, action)) = built {
                    prop_assert_eq!(action.as_native(), expected.as_ref());
                }
            }
        }
    }

    mod as_llm {
        use super::*;

        proptest! {
            #[test]
            fn returns_some_for_llm_and_none_for_native(
                raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                is_llm in any::<bool>(),
                op_idx in 0usize..NativeOperation::members().len(),
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let built = StepLabel::try_new(raw_label).ok().map(|label| {
                    let op = NativeOperation::members()[op_idx];
                    let cap = CapabilityClass::members()[cap_idx];
                    if is_llm {
                        let expected = LlmTransition::new(label.clone(), cap);
                        (Some(expected), WorkflowAction::llm(label, cap))
                    } else {
                        (None, WorkflowAction::native(label, op))
                    }
                });
                prop_assert!(built.is_some());
                if let Some((expected, action)) = built {
                    prop_assert_eq!(action.as_llm(), expected.as_ref());
                }
            }
        }
    }

    #[cfg(feature = "serde")]
    mod serde {
        use super::*;

        mod serialize {
            use super::*;
            use crate::compact_codec::{BinToken, encode_tokens};

            proptest! {
                #[test]
                fn emits_expected_json_and_compact_tokens_across_variants(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    is_native in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                    hr_fail in 0usize..=6usize,
                    compact_fail in 0usize..=3usize,
                ) {
                    let label = StepLabel::try_new(raw_label).ok();
                    prop_assert!(label.is_some());
                    if let Some(label) = label {
                        let label_str = label.as_str().to_owned();
                        if is_native {
                            let op = NativeOperation::members()[op_idx];
                            let action = WorkflowAction::native(label, op);
                            let json = serde_json::to_string(&action);
                            prop_assert_eq!(
                                json.ok(),
                                Some(alloc::format!(
                                    r#"{{"kind":"native","label":"{label_str}","operation":"{}"}}"#,
                                    op.as_str()
                                ))
                            );
                            prop_assert_eq!(
                                encode_tokens(&action, true, None),
                                Ok(alloc::vec![
                                    BinToken::Str("kind".to_owned()),
                                    BinToken::Str("native".to_owned()),
                                    BinToken::Str("label".to_owned()),
                                    BinToken::Str(label_str.clone()),
                                    BinToken::Str("operation".to_owned()),
                                    BinToken::Str(op.as_str().to_owned()),
                                ])
                            );
                            prop_assert_eq!(
                                encode_tokens(&action, false, None),
                                Ok(alloc::vec![
                                    BinToken::U32(0),
                                    BinToken::Str(label_str),
                                    BinToken::Str(op.as_str().to_owned()),
                                ])
                            );
                            prop_assert!(encode_tokens(&action, true, Some(hr_fail)).is_err());
                            prop_assert!(encode_tokens(&action, false, Some(compact_fail)).is_err());
                        } else {
                            let cap = CapabilityClass::members()[cap_idx];
                            let action = WorkflowAction::llm(label, cap);
                            let json = serde_json::to_string(&action);
                            prop_assert_eq!(
                                json.ok(),
                                Some(alloc::format!(
                                    r#"{{"kind":"llm","label":"{label_str}","capability":"{}"}}"#,
                                    cap.as_str()
                                ))
                            );
                            prop_assert_eq!(
                                encode_tokens(&action, true, None),
                                Ok(alloc::vec![
                                    BinToken::Str("kind".to_owned()),
                                    BinToken::Str("llm".to_owned()),
                                    BinToken::Str("label".to_owned()),
                                    BinToken::Str(label_str.clone()),
                                    BinToken::Str("capability".to_owned()),
                                    BinToken::Str(cap.as_str().to_owned()),
                                ])
                            );
                            prop_assert_eq!(
                                encode_tokens(&action, false, None),
                                Ok(alloc::vec![
                                    BinToken::U32(1),
                                    BinToken::Str(label_str),
                                    BinToken::Str(cap.as_str().to_owned()),
                                ])
                            );
                            prop_assert!(encode_tokens(&action, true, Some(hr_fail)).is_err());
                            prop_assert!(encode_tokens(&action, false, Some(compact_fail)).is_err());
                        }
                    }
                }
            }
        }
        mod deserialize {
            use alloc::string::ToString;

            use super::*;
            use crate::compact_codec::{
                BinToken, decode_tokens, decode_tokens_with_mode, encode_tokens,
            };

            proptest! {
                #[test]
                fn round_trips_json_and_compact_and_rejects_invalid_discriminators(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    is_native in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                    bad_variant in 2u32..=100u32,
                ) {
                    let label = StepLabel::try_new(raw_label).ok();
                    prop_assert!(label.is_some());
                    if let Some(label) = label {
                        let label_str = label.as_str().to_owned();
                        let op = NativeOperation::members()[op_idx];
                        let cap = CapabilityClass::members()[cap_idx];
                        let action = if is_native {
                            WorkflowAction::native(label, op)
                        } else {
                            WorkflowAction::llm(label, cap)
                        };

                        let json = serde_json::to_string(&action).ok();
                        prop_assert_eq!(
                            json.and_then(|raw| serde_json::from_str::<WorkflowAction>(&raw).ok()),
                            Some(action.clone())
                        );
                        let tokens = encode_tokens(&action, false, None).ok();
                        prop_assert_eq!(
                            tokens.and_then(|t| decode_tokens::<WorkflowAction>(t).ok()),
                            Some(action.clone())
                        );

                        // String variant name in compact mode round-trips too.
                        let variant_str = if is_native { "native" } else { "llm" };
                        let tail = if is_native { op.as_str() } else { cap.as_str() };
                        prop_assert_eq!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::Str(variant_str.to_owned()),
                                BinToken::Str(label_str.clone()),
                                BinToken::Str(tail.to_owned()),
                            ]),
                            Ok(action)
                        );

                        // Out-of-range numeric variant index on complete payload fails.
                        prop_assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::U32(bad_variant),
                                BinToken::Str(label_str.clone()),
                                BinToken::Str(tail.to_owned()),
                            ])
                            .is_err()
                        );
                        // Numeric discriminator on complete JSON payload fails.
                        let bad_json = if is_native {
                            alloc::format!(
                                r#"{{"kind":0,"label":"{label_str}","operation":"{}"}}"#,
                                op.as_str()
                            )
                        } else {
                            alloc::format!(
                                r#"{{"kind":1,"label":"{label_str}","capability":"{}"}}"#,
                                cap.as_str()
                            )
                        };
                        prop_assert!(serde_json::from_str::<WorkflowAction>(&bad_json).is_err());
                        prop_assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![BinToken::NotEnum])
                                .is_err()
                        );
                        prop_assert!(
                            decode_tokens_with_mode::<WorkflowAction>(
                                alloc::vec![BinToken::U32(0)],
                                true,
                            )
                            .is_err()
                        );
                        prop_assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::U16(0),
                                BinToken::Str(label_str.clone()),
                                BinToken::Str(tail.to_owned()),
                            ])
                            .is_err()
                        );
                        prop_assert!(
                            decode_tokens::<WorkflowAction>(alloc::vec![
                                BinToken::Str("bogus".to_owned()),
                                BinToken::Str(label_str),
                                BinToken::Str(tail.to_owned()),
                            ])
                            .is_err()
                        );
                    }
                }

                #[test]
                fn rejects_malformed_json_and_compact_payloads(
                    raw_label in "[a-zA-Z0-9._:/-]{1,64}",
                    raw_label2 in "[a-zA-Z0-9._:/-]{1,64}",
                    op_idx in 0usize..NativeOperation::members().len(),
                    op2_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                    cap2_idx in 0usize..CapabilityClass::members().len(),
                    extra_suffix in "[a-z0-9_]{0,60}",
                    oversized_len in 65usize..=128usize,
                ) {
                    let op = NativeOperation::members()[op_idx].as_str();
                    let op2 = NativeOperation::members()[op2_idx].as_str();
                    let cap = CapabilityClass::members()[cap_idx].as_str();
                    let cap2 = CapabilityClass::members()[cap2_idx].as_str();
                    let short_unknown = alloc::format!("x_{extra_suffix}");
                    let exact_boundary = alloc::format!("x_{}", "a".repeat(62));
                    let oversized_unknown = "z".repeat(oversized_len);

                    // Duplicate JSON fields.
                    let dup_kind = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"native","kind":"llm","label":"{raw_label}","operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(dup_kind.as_deref().is_some_and(|m| m.contains("duplicate field")));
                    prop_assert!(dup_kind.as_deref().is_some_and(|m| m.contains("kind")));

                    let dup_label = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"native","label":"{raw_label}","label":"{raw_label2}","operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(dup_label.as_deref().is_some_and(|m| m.contains("duplicate field")));
                    prop_assert!(dup_label.as_deref().is_some_and(|m| m.contains("label")));

                    let dup_op = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"native","label":"{raw_label}","operation":"{op}","operation":"{op2}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(dup_op.as_deref().is_some_and(|m| m.contains("duplicate field")));
                    prop_assert!(dup_op.as_deref().is_some_and(|m| m.contains("operation")));

                    let dup_cap = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"llm","label":"{raw_label}","capability":"{cap}","capability":"{cap2}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(dup_cap.as_deref().is_some_and(|m| m.contains("duplicate field")));
                    prop_assert!(dup_cap.as_deref().is_some_and(|m| m.contains("capability")));

                    // Missing required JSON fields.
                    let missing_kind = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"label":"{raw_label}","operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(missing_kind.as_deref().is_some_and(|m| m.contains("missing field")));
                    prop_assert!(missing_kind.as_deref().is_some_and(|m| m.contains("kind")));

                    let missing_label = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"native","operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(missing_label.as_deref().is_some_and(|m| m.contains("missing field")));
                    prop_assert!(missing_label.as_deref().is_some_and(|m| m.contains("label")));

                    let missing_op = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"native","label":"{raw_label}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(missing_op.as_deref().is_some_and(|m| m.contains("missing field")));
                    prop_assert!(missing_op.as_deref().is_some_and(|m| m.contains("operation")));

                    let missing_cap = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"llm","label":"{raw_label}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(missing_cap.as_deref().is_some_and(|m| m.contains("missing field")));
                    prop_assert!(missing_cap.as_deref().is_some_and(|m| m.contains("capability")));

                    // Unknown and cross-variant JSON fields.
                    let unknown_short = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"native","label":"{raw_label}","operation":"{op}","{short_unknown}":true}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(unknown_short.as_deref().is_some_and(|m| m.contains("unknown field")));
                    prop_assert!(unknown_short.as_deref().is_some_and(|m| m.contains(&short_unknown)));

                    let unknown_boundary = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"native","label":"{raw_label}","operation":"{op}","{exact_boundary}":true}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(unknown_boundary.as_deref().is_some_and(|m| m.contains(&exact_boundary)));
                    prop_assert!(unknown_boundary.as_deref().is_some_and(|m| !m.contains("<oversized>")));

                    let unknown_oversized = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"native","label":"{raw_label}","operation":"{op}","{oversized_unknown}":true}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(unknown_oversized.as_deref().is_some_and(|m| m.contains("unknown field")));
                    prop_assert!(unknown_oversized.as_deref().is_some_and(|m| m.contains("<oversized>")));

                    let native_with_cap = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"native","label":"{raw_label}","operation":"{op}","capability":"{cap}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(native_with_cap.as_deref().is_some_and(|m| m.contains("unknown field")));
                    prop_assert!(native_with_cap.as_deref().is_some_and(|m| m.contains("capability")));

                    let llm_with_op = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"llm","label":"{raw_label}","capability":"{cap}","operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(llm_with_op.as_deref().is_some_and(|m| m.contains("unknown field")));
                    prop_assert!(llm_with_op.as_deref().is_some_and(|m| m.contains("operation")));

                    // Unknown kinds, invalid inner values, non-map JSON, and non-string keys.
                    let bad_kind_short = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"{short_unknown}","label":"{raw_label}","operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(bad_kind_short.as_deref().is_some_and(|m| m.contains(&short_unknown)));

                    let bad_kind_oversized = serde_json::from_str::<WorkflowAction>(&alloc::format!(
                        r#"{{"kind":"{oversized_unknown}","label":"{raw_label}","operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(bad_kind_oversized.as_deref().is_some_and(|m| m.contains("<oversized>")));

                    let bad_label_json = alloc::format!(
                        r#"{{"kind":"native","label":"bad label","operation":"{op}"}}"#
                    );
                    prop_assert!(
                        serde_json::from_str::<WorkflowAction>(&bad_label_json).is_err()
                    );
                    let bad_op_json = alloc::format!(
                        r#"{{"kind":"native","label":"{raw_label}","operation":"bogus"}}"#
                    );
                    prop_assert!(serde_json::from_str::<WorkflowAction>(&bad_op_json).is_err());
                    let bad_cap_json = alloc::format!(
                        r#"{{"kind":"llm","label":"{raw_label}","capability":"bogus"}}"#
                    );
                    prop_assert!(serde_json::from_str::<WorkflowAction>(&bad_cap_json).is_err());
                    prop_assert!(serde_json::from_str::<WorkflowAction>("123").is_err());

                    let non_string_key =
                        ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                            core::iter::once((1u32, 2u32)),
                        );
                    let key_err =
                        <WorkflowAction as ::serde::Deserialize>::deserialize(non_string_key)
                            .err()
                            .map(|e| e.to_string());
                    prop_assert!(
                        key_err.as_deref().is_some_and(|m| m.contains("WorkflowAction field"))
                    );

                    // Compact-mode oversized variant and malformed inner payloads.
                    let compact_oversized = decode_tokens::<WorkflowAction>(alloc::vec![
                        BinToken::Str(oversized_unknown),
                        BinToken::Str(raw_label.clone()),
                        BinToken::Str(op.to_owned()),
                    ])
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(
                        compact_oversized.as_deref().is_some_and(|m| m.contains("<oversized>"))
                    );
                    prop_assert!(
                        decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::U32(0),
                            BinToken::Str(raw_label.clone()),
                            BinToken::Str("bogus".to_owned()),
                        ])
                        .is_err()
                    );
                    prop_assert!(
                        decode_tokens::<WorkflowAction>(alloc::vec![
                            BinToken::U32(1),
                            BinToken::Str(raw_label),
                            BinToken::Str("bogus".to_owned()),
                        ])
                        .is_err()
                    );
                }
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
                    use super::*;

                    proptest! {
                        #![proptest_config(ProptestConfig {
                            max_local_rejects: 0,
                            ..ProptestConfig::default()
                        })]

                        #[test]
                        fn generates_valid_native_and_llm_actions_without_rejections(
                            action in <WorkflowAction as Arbitrary>::arbitrary_with(()),
                        ) {
                            prop_assert_ne!(action.as_native().is_some(), action.as_llm().is_some());
                            prop_assert!(!action.label().as_str().is_empty());
                            prop_assert!(action.label().as_str().len() <= 64);
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "schemars")]
    mod json_schema {
        use schemars::JsonSchema;

        use super::*;

        proptest! {
            #[test]
            fn exports_tagged_workflow_action_schema(_dummy in 0u8..1) {
                prop_assert_eq!(<WorkflowAction as JsonSchema>::schema_name(), "WorkflowAction");
                let schema = schemars::schema_for!(WorkflowAction).to_value();
                prop_assert_eq!(schema.get("title"), Some(&serde_json::json!("WorkflowAction")));
                prop_assert!(schema.get("oneOf").is_some());
            }
        }
    }
}
