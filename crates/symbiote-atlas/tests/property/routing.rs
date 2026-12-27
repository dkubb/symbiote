use alloc::borrow::ToOwned;
use alloc::vec;
use alloc::vec::Vec;

use proptest::prelude::*;
use symbiote_petri::{InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet};

use super::{
    ActionExecutionPlan, CostSummaryError, ModelRoute, RoutingPolicy, WorkflowCostSummary,
};
use crate::action::{
    CapabilityClass, MAX_TOKEN_BUDGET, ModelName, NativeOperation, ProviderFamily, StepLabel,
    TokenBudget, WorkflowAction,
};
use crate::combinators::{composite_step, sequence};

fn test_policy(budgets: [u32; 5]) -> Option<RoutingPolicy> {
    let make = |provider: ProviderFamily, name: &str, raw_budget: u32| -> Option<ModelRoute> {
        let model = ModelName::try_new(name.to_owned()).ok();
        let budget =
            core::num::NonZeroU32::new(raw_budget).and_then(|nz| TokenBudget::try_new(nz).ok());
        model.zip(budget).map(|(m, b)| ModelRoute::new(provider, m, b))
    };
    make(ProviderFamily::OpenAi, "gpt-5.4", budgets[0])
        .zip(make(ProviderFamily::CodexCli, "gpt-5.4-codex", budgets[1]))
        .zip(make(ProviderFamily::Gemini, "gemini-2.5-pro", budgets[2]))
        .zip(make(ProviderFamily::Anthropic, "claude-sonnet-4-6", budgets[3]))
        .zip(make(ProviderFamily::AntigravityCli, "gemini-2.5-flash", budgets[4]))
        .map(|((((plan, implement), review), fixup), summarize)| {
            RoutingPolicy::new(plan, implement, review, fixup, summarize)
        })
}

fn repeat_composite_prop(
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

fn build_action_vec(kinds: Vec<(bool, usize, usize)>) -> Option<Vec<WorkflowAction>> {
    kinds
        .into_iter()
        .enumerate()
        .map(|(idx, (is_native, op_idx, cap_idx))| {
            StepLabel::try_new(alloc::format!("step-{idx}")).ok().map(|lbl| {
                if is_native {
                    let op = NativeOperation::members()[op_idx % NativeOperation::members().len()];
                    WorkflowAction::native(lbl, op)
                } else {
                    let cap =
                        CapabilityClass::members()[cap_idx % CapabilityClass::members().len()];
                    WorkflowAction::llm(lbl, cap)
                }
            })
        })
        .collect()
}

mod routing_policy {
    use super::*;

    proptest! {
        #[test]
        fn converting_llm_action_to_native_strictly_reduces_budget(
            budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
            kinds in prop::collection::vec((any::<bool>(), 0usize..8usize, 0usize..5usize), 1..=24),
        ) {
            let built_policy = test_policy(budgets);
            prop_assert!(built_policy.is_some());
            if let Some(policy) = built_policy {
                let mut actions: Vec<WorkflowAction> = Vec::with_capacity(kinds.len());
                for (idx, (is_native, op_idx, cap_idx)) in kinds.into_iter().enumerate() {
                    let label = StepLabel::try_new(alloc::format!("step-{idx}"));
                    prop_assert!(label.is_ok());
                    if let Ok(lbl) = label {
                        let action = if is_native {
                            let op = NativeOperation::members()[op_idx % NativeOperation::members().len()];
                            WorkflowAction::native(lbl, op)
                        } else {
                            let cap = CapabilityClass::members()[cap_idx % CapabilityClass::members().len()];
                            WorkflowAction::llm(lbl, cap)
                        };
                        actions.push(action);
                    }
                }

                let before = WorkflowCostSummary::summarize_actions(&policy, &actions);
                prop_assert!(before.is_some());
                if let Some(before) = before {
                    prop_assert_eq!(
                        u32::from(*before.native_transitions()) + u32::from(*before.llm_transitions()),
                        u32::from(*before.total_transitions())
                    );
                    if *before.llm_transitions() == 0 {
                        prop_assert_eq!(*before.max_llm_token_budget(), 0);
                    }
                    if let Some((llm_idx, llm_action)) =
                        actions.iter().enumerate().find(|(_, a)| a.is_llm())
                    {
                        let mut converted = actions.clone();
                        converted[llm_idx] = WorkflowAction::native(
                            llm_action.label().clone(),
                            NativeOperation::VerifyGate,
                        );
                        let after = WorkflowCostSummary::summarize_actions(&policy, &converted);
                        prop_assert!(after.is_some());
                        if let Some(after) = after {
                            prop_assert!(*after.max_llm_token_budget() < *before.max_llm_token_budget());
                            prop_assert_eq!(*after.native_transitions(), *before.native_transitions() + 1);
                            prop_assert_eq!(*after.llm_transitions() + 1, *before.llm_transitions());
                        }
                    }
                }
            }
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_routing_policy_resolves_every_capability_with_positive_budget(
            policy in any::<RoutingPolicy>(),
            action in any::<WorkflowAction>(),
        ) {
            let plan = policy.resolve_action(&action);
            if action.is_native() {
                prop_assert_eq!(plan.token_cost_bound(), 0);
            } else {
                prop_assert!(plan.token_cost_bound() >= 1);
                prop_assert!(plan.token_cost_bound() <= MAX_TOKEN_BUDGET);
            }
        }
    }

    mod route_for {
        use super::*;

        proptest! {
            #[test]
            fn returns_matching_configured_route_for_every_capability(
                budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let policy = test_policy(budgets);
                prop_assert!(policy.is_some());
                if let Some(policy) = policy {
                    let cap = CapabilityClass::members()[cap_idx];
                    let route = policy.route_for(cap);
                    let expected = match cap {
                        CapabilityClass::Plan => policy.plan(),
                        CapabilityClass::Implement => policy.implement(),
                        CapabilityClass::Review => policy.review(),
                        CapabilityClass::Fixup => policy.fixup(),
                        CapabilityClass::Summarize => policy.summarize(),
                    };
                    prop_assert_eq!(route, expected);
                }
            }
        }
    }

    mod resolve_action {
        use super::*;

        proptest! {
            #[test]
            fn resolves_native_and_llm_actions_deterministically(
                budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                is_native in any::<bool>(),
                op_idx in 0usize..NativeOperation::members().len(),
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let built = test_policy(budgets).zip(StepLabel::try_new("step".to_owned()).ok());
                prop_assert!(built.is_some());
                if let Some((policy, label)) = built {
                    if is_native {
                        let op = NativeOperation::members()[op_idx];
                        let action = WorkflowAction::native(label, op);
                        prop_assert_eq!(
                            policy.resolve_action(&action),
                            ActionExecutionPlan::Native { operation: op }
                        );
                    } else {
                        let cap = CapabilityClass::members()[cap_idx];
                        let action = WorkflowAction::llm(label, cap);
                        prop_assert_eq!(
                            policy.resolve_action(&action),
                            ActionExecutionPlan::Llm {
                                capability: cap,
                                route: policy.route_for(cap).clone(),
                            }
                        );
                    }
                }
            }
        }
    }

    mod summarize_workflow {
        use super::*;

        proptest! {
            #[test]
            fn matches_flattened_summarize_actions_across_nested_composites(
                budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                prefix_kinds in prop::collection::vec((any::<bool>(), 0usize..8usize, 0usize..5usize), 1..=6),
                inner_kinds in prop::collection::vec((any::<bool>(), 0usize..8usize, 0usize..5usize), 1..=6),
                sibling_kinds in prop::collection::vec((any::<bool>(), 0usize..8usize, 0usize..5usize), 1..=6),
            ) {
                let built = test_policy(budgets)
                    .zip(build_action_vec(prefix_kinds))
                    .zip(build_action_vec(inner_kinds))
                    .zip(build_action_vec(sibling_kinds));
                prop_assert!(built.is_some());
                if let Some((((policy, prefix), inner_actions), sibling_actions)) = built {
                    let nested_child = sequence(inner_actions.clone())
                        .ok()
                        .and_then(|wf| composite_step(wf).ok());
                    let sibling_wf = sequence(sibling_actions.clone()).ok();
                    let combined = nested_child.zip(sibling_wf).and_then(|(nested, sibling)| {
                        let place_count = prefix.len() + 3;
                        let places = (1..=place_count)
                            .map(|idx| u16::try_from(idx).ok().and_then(PlaceId::try_from_u16))
                            .collect::<Option<Vec<_>>>();
                        places.and_then(|places| {
                            let atomic_trs = prefix
                                .iter()
                                .enumerate()
                                .map(|(idx, action)| {
                                    u16::try_from(idx + 1)
                                        .ok()
                                        .and_then(TransitionId::try_from_u16)
                                        .and_then(|tid| {
                                            Transition::try_atomic(
                                                tid,
                                                vec![InputPort::dependency(places[idx], None)],
                                                vec![places[idx + 1]],
                                                action.clone(),
                                            )
                                            .ok()
                                        })
                                })
                                .collect::<Option<Vec<_>>>();
                            let nested_tr = u16::try_from(prefix.len() + 1)
                                .ok()
                                .and_then(TransitionId::try_from_u16)
                                .and_then(|tid| {
                                    Transition::try_composite(
                                        tid,
                                        vec![InputPort::dependency(places[prefix.len()], None)],
                                        vec![places[prefix.len() + 1]],
                                        nested,
                                    )
                                    .ok()
                                });
                            let sibling_tr = u16::try_from(prefix.len() + 2)
                                .ok()
                                .and_then(TransitionId::try_from_u16)
                                .and_then(|tid| {
                                    Transition::try_composite(
                                        tid,
                                        vec![InputPort::dependency(
                                            places[prefix.len() + 1],
                                            None,
                                        )],
                                        vec![places[prefix.len() + 2]],
                                        sibling,
                                    )
                                    .ok()
                                });
                            atomic_trs.zip(nested_tr).zip(sibling_tr).and_then(
                                |((mut transitions, nested_tr), sibling_tr)| {
                                    transitions.push(nested_tr);
                                    transitions.push(sibling_tr);
                                    let start = places[0];
                                    let end = places[place_count - 1];
                                    PetriNet::try_new(places, transitions).ok().and_then(|net| {
                                        WorkflowNet::try_new(net, start, end, Vec::new()).ok()
                                    })
                                },
                            )
                        })
                    });
                    prop_assert!(combined.is_some());
                    if let Some(wf) = combined {
                        let mut flattened = prefix;
                        flattened.extend(inner_actions);
                        flattened.extend(sibling_actions);
                        let expected = WorkflowCostSummary::summarize_actions(&policy, &flattened);
                        prop_assert_eq!(policy.summarize_workflow(&wf).ok(), expected);
                    }
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn rejects_merge_nested_and_atomic_overflow_above_u16_max(
                budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                op_idx in 0usize..NativeOperation::members().len(),
            ) {
                let built = test_policy(budgets).zip(StepLabel::try_new("step".to_owned()).ok());
                prop_assert!(built.is_some());
                if let Some((policy, label)) = built {
                    let step = WorkflowAction::native(label, NativeOperation::members()[op_idx]);
                    let leaf_255 = sequence(vec![step.clone(); 255]).ok();
                    let mid_255 = leaf_255.as_ref().and_then(|wf| repeat_composite_prop(wf, 255));
                    let merge_overflow =
                        mid_255.as_ref().and_then(|wf| repeat_composite_prop(wf, 2));
                    prop_assert_eq!(
                        merge_overflow.as_ref().map(|wf| policy.summarize_workflow(wf)),
                        Some(Err(CostSummaryError::TransitionCountOverflow))
                    );

                    let nested_err = merge_overflow.and_then(|wf| composite_step(wf).ok());
                    prop_assert_eq!(
                        nested_err.as_ref().map(|wf| policy.summarize_workflow(wf)),
                        Some(Err(CostSummaryError::TransitionCountOverflow))
                    );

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
                                .and_then(|net| {
                                    WorkflowNet::try_new(net, p1, p5, Vec::new()).ok()
                                })
                        });
                    prop_assert_eq!(
                        atomic_overflow.as_ref().map(|wf| policy.summarize_workflow(wf)),
                        Some(Err(CostSummaryError::TransitionCountOverflow))
                    );
                }
            }

            #[test]
            fn stops_projection_at_u16_max_plus_one_for_oversized_composite_trees(
                budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                op_idx in 0usize..NativeOperation::members().len(),
                outer_count in 2u16..=16u16,
            ) {
                fn count_projected_atomic(nodes: &[crate::routing::ActionTreeNode]) -> usize {
                    nodes
                        .iter()
                        .map(|node| match node {
                            crate::routing::ActionTreeNode::Atomic(_) => 1,
                            crate::routing::ActionTreeNode::Composite(children) => {
                                count_projected_atomic(children)
                            }
                        })
                        .sum()
                }

                let built = test_policy(budgets).zip(StepLabel::try_new("step".to_owned()).ok());
                prop_assert!(built.is_some());
                if let Some((policy, label)) = built {
                    let step = WorkflowAction::native(label, NativeOperation::members()[op_idx]);
                    let leaf_255 = sequence(vec![step; 255]).ok();
                    let mid_255 = leaf_255.as_ref().and_then(|wf| repeat_composite_prop(wf, 255));
                    let huge =
                        mid_255.as_ref().and_then(|wf| repeat_composite_prop(wf, outer_count));
                    prop_assert_eq!(
                        huge.as_ref().map(|wf| {
                            let mut observed = 0usize;
                            let nodes =
                                crate::routing::project_action_nodes_bounded(wf, &mut observed);
                            (observed, count_projected_atomic(&nodes))
                        }),
                        Some((65_536usize, 65_536usize))
                    );
                    prop_assert_eq!(
                        huge.as_ref().map(|wf| policy.summarize_workflow(wf)),
                        Some(Err(CostSummaryError::TransitionCountOverflow))
                    );

                    // Exact 65_535 atomic actions (255 * 255 + 255 + 255) projects and summarizes cleanly.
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
                                PetriNet::try_new(vec![p1, p2, p3, p4], vec![tr1, tr2, tr3])
                                    .ok()
                            })
                            .and_then(|net| WorkflowNet::try_new(net, p1, p4, Vec::new()).ok())
                    });
                    prop_assert_eq!(
                        exact_max.as_ref().map(|wf| {
                            let mut observed = 0usize;
                            let nodes =
                                crate::routing::project_action_nodes_bounded(wf, &mut observed);
                            (observed, count_projected_atomic(&nodes))
                        }),
                        Some((65_535usize, 65_535usize))
                    );
                    prop_assert_eq!(
                        exact_max
                            .as_ref()
                            .and_then(|wf| policy.summarize_workflow(wf).ok())
                            .map(WorkflowCostSummary::into_parts),
                        Some((65_535, 0, 65_535, 0))
                    );
                }
            }
        }
    }
}

mod action_execution_plan {
    use super::*;

    #[cfg(feature = "proptest")]
    proptest! {
        #[test]
        fn arbitrary_execution_plan_obeys_token_bounds(plan in any::<ActionExecutionPlan>()) {
            match plan {
                ActionExecutionPlan::Native { .. } => prop_assert_eq!(plan.token_cost_bound(), 0),
                ActionExecutionPlan::Llm { .. } => {
                    prop_assert!(plan.token_cost_bound() >= 1);
                    prop_assert!(plan.token_cost_bound() <= MAX_TOKEN_BUDGET);
                }
            }
        }
    }

    mod token_cost_bound {
        use super::*;

        proptest! {
            #[test]
            fn returns_zero_for_native_and_exact_budget_for_llm(
                is_native in any::<bool>(),
                op_idx in 0usize..NativeOperation::members().len(),
                cap_idx in 0usize..CapabilityClass::members().len(),
                raw_budget in 1u32..=MAX_TOKEN_BUDGET,
            ) {
                if is_native {
                    let plan = ActionExecutionPlan::Native {
                        operation: NativeOperation::members()[op_idx],
                    };
                    prop_assert_eq!(plan.token_cost_bound(), 0);
                } else {
                    let route = ModelName::try_new("gpt-5.4".to_owned())
                        .ok()
                        .zip(
                            core::num::NonZeroU32::new(raw_budget)
                                .and_then(|nz| TokenBudget::try_new(nz).ok()),
                        )
                        .map(|(m, b)| ModelRoute::new(ProviderFamily::OpenAi, m, b));
                    prop_assert!(route.is_some());
                    if let Some(route) = route {
                        let plan = ActionExecutionPlan::Llm {
                            capability: CapabilityClass::members()[cap_idx],
                            route,
                        };
                        prop_assert_eq!(plan.token_cost_bound(), raw_budget);
                    }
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
                    is_native in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                    prov_idx in 0usize..ProviderFamily::members().len(),
                    raw_model in "[a-zA-Z0-9._:/-]{1,128}",
                    raw_budget in 1u32..=MAX_TOKEN_BUDGET,
                ) {
                    if is_native {
                        let op = NativeOperation::members()[op_idx];
                        let plan = ActionExecutionPlan::Native { operation: op };
                        prop_assert_eq!(
                            serde_json::to_string(&plan).ok(),
                            Some(alloc::format!(
                                r#"{{"kind":"native","operation":"{}"}}"#,
                                op.as_str()
                            ))
                        );
                        prop_assert_eq!(
                            encode_tokens(&plan, true, None),
                            Ok(vec![
                                BinToken::Str("kind".to_owned()),
                                BinToken::Str("native".to_owned()),
                                BinToken::Str("operation".to_owned()),
                                BinToken::Str(op.as_str().to_owned()),
                            ])
                        );
                        prop_assert_eq!(
                            encode_tokens(&plan, false, None),
                            Ok(vec![BinToken::U32(0), BinToken::Str(op.as_str().to_owned())])
                        );
                        for fail_step in 0..=4 {
                            prop_assert!(encode_tokens(&plan, true, Some(fail_step)).is_err());
                        }
                        prop_assert!(encode_tokens(&plan, false, Some(0)).is_err());
                    } else {
                        let cap = CapabilityClass::members()[cap_idx];
                        let prov = ProviderFamily::members()[prov_idx];
                        let route = ModelName::try_new(raw_model)
                            .ok()
                            .zip(
                                core::num::NonZeroU32::new(raw_budget)
                                    .and_then(|nz| TokenBudget::try_new(nz).ok()),
                            )
                            .map(|(m, b)| ModelRoute::new(prov, m, b));
                        prop_assert!(route.is_some());
                        if let Some(route) = route {
                            let model_str = route.model().as_str().to_owned();
                            let plan = ActionExecutionPlan::Llm { capability: cap, route };
                            prop_assert_eq!(
                                serde_json::to_string(&plan).ok(),
                                Some(alloc::format!(
                                    r#"{{"kind":"llm","capability":"{}","route":{{"provider":"{}","model":"{model_str}","token_budget":{raw_budget}}}}}"#,
                                    cap.as_str(),
                                    prov.as_str(),
                                ))
                            );
                            prop_assert_eq!(
                                encode_tokens(&plan, true, None),
                                Ok(vec![
                                    BinToken::Str("kind".to_owned()),
                                    BinToken::Str("llm".to_owned()),
                                    BinToken::Str("capability".to_owned()),
                                    BinToken::Str(cap.as_str().to_owned()),
                                    BinToken::Str("route".to_owned()),
                                    BinToken::Str("provider".to_owned()),
                                    BinToken::Str(prov.as_str().to_owned()),
                                    BinToken::Str("model".to_owned()),
                                    BinToken::Str(model_str.clone()),
                                    BinToken::Str("token_budget".to_owned()),
                                    BinToken::U32(raw_budget),
                                ])
                            );
                            prop_assert_eq!(
                                encode_tokens(&plan, false, None),
                                Ok(vec![
                                    BinToken::U32(1),
                                    BinToken::Str(cap.as_str().to_owned()),
                                    BinToken::Str(prov.as_str().to_owned()),
                                    BinToken::Str(model_str),
                                    BinToken::U32(raw_budget),
                                ])
                            );
                            for fail_step in 0..=6 {
                                prop_assert!(
                                    encode_tokens(&plan, true, Some(fail_step)).is_err()
                                );
                            }
                            for fail_step in 0..=2 {
                                prop_assert!(
                                    encode_tokens(&plan, false, Some(fail_step)).is_err()
                                );
                            }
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
                    is_native in any::<bool>(),
                    op_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                    prov_idx in 0usize..ProviderFamily::members().len(),
                    raw_budget in 1u32..=MAX_TOKEN_BUDGET,
                    bad_variant in 2u32..=100u32,
                ) {
                    if is_native {
                        let op = NativeOperation::members()[op_idx];
                        let plan = ActionExecutionPlan::Native { operation: op };
                        let json = serde_json::to_string(&plan).ok();
                        prop_assert_eq!(
                            json.and_then(|raw| serde_json::from_str::<ActionExecutionPlan>(&raw).ok()),
                            Some(plan.clone())
                        );
                        let tokens = encode_tokens(&plan, false, None).ok();
                        prop_assert_eq!(
                            tokens.and_then(|t| decode_tokens::<ActionExecutionPlan>(t).ok()),
                            Some(plan.clone())
                        );
                        prop_assert_eq!(
                            decode_tokens::<ActionExecutionPlan>(vec![
                                BinToken::Str("native".to_owned()),
                                BinToken::Str(op.as_str().to_owned()),
                            ]),
                            Ok(plan)
                        );
                        prop_assert!(
                            decode_tokens::<ActionExecutionPlan>(vec![
                                BinToken::U32(bad_variant),
                                BinToken::Str(op.as_str().to_owned()),
                            ])
                            .is_err()
                        );
                        let bad_json = alloc::format!(
                            r#"{{"kind":0,"operation":"{}"}}"#,
                            op.as_str()
                        );
                        prop_assert!(serde_json::from_str::<ActionExecutionPlan>(&bad_json).is_err());
                    } else {
                        let cap = CapabilityClass::members()[cap_idx];
                        let prov = ProviderFamily::members()[prov_idx];
                        let route = ModelName::try_new("gpt-5.4".to_owned())
                            .ok()
                            .zip(
                                core::num::NonZeroU32::new(raw_budget)
                                    .and_then(|nz| TokenBudget::try_new(nz).ok()),
                            )
                            .map(|(m, b)| ModelRoute::new(prov, m, b));
                        prop_assert!(route.is_some());
                        if let Some(route) = route {
                            let plan = ActionExecutionPlan::Llm { capability: cap, route };
                            let json = serde_json::to_string(&plan).ok();
                            prop_assert_eq!(
                                json.and_then(|raw| serde_json::from_str::<ActionExecutionPlan>(&raw).ok()),
                                Some(plan.clone())
                            );
                            let tokens = encode_tokens(&plan, false, None).ok();
                            prop_assert_eq!(
                                tokens.and_then(|t| decode_tokens::<ActionExecutionPlan>(t).ok()),
                                Some(plan.clone())
                            );
                            prop_assert_eq!(
                                decode_tokens::<ActionExecutionPlan>(vec![
                                    BinToken::Str("llm".to_owned()),
                                    BinToken::Str(cap.as_str().to_owned()),
                                    BinToken::Str(prov.as_str().to_owned()),
                                    BinToken::Str("gpt-5.4".to_owned()),
                                    BinToken::U32(raw_budget),
                                ]),
                                Ok(plan)
                            );
                            prop_assert!(
                                decode_tokens::<ActionExecutionPlan>(vec![
                                    BinToken::U32(bad_variant),
                                    BinToken::Str(cap.as_str().to_owned()),
                                    BinToken::Str(prov.as_str().to_owned()),
                                    BinToken::Str("gpt-5.4".to_owned()),
                                    BinToken::U32(raw_budget),
                                ])
                                .is_err()
                            );
                            let bad_json = alloc::format!(
                                r#"{{"kind":1,"capability":"{}","route":{{"provider":"{}","model":"gpt-5.4","token_budget":{raw_budget}}}}}"#,
                                cap.as_str(),
                                prov.as_str()
                            );
                            prop_assert!(
                                serde_json::from_str::<ActionExecutionPlan>(&bad_json).is_err()
                            );
                        }
                    }
                    prop_assert!(
                        decode_tokens::<ActionExecutionPlan>(vec![BinToken::NotEnum]).is_err()
                    );
                    prop_assert!(
                        decode_tokens_with_mode::<ActionExecutionPlan>(
                            vec![BinToken::U32(0)],
                            true,
                        )
                        .is_err()
                    );
                }

                #[test]
                fn rejects_malformed_json_and_compact_payloads(
                    op_idx in 0usize..NativeOperation::members().len(),
                    op2_idx in 0usize..NativeOperation::members().len(),
                    cap_idx in 0usize..CapabilityClass::members().len(),
                    cap2_idx in 0usize..CapabilityClass::members().len(),
                    prov_idx in 0usize..ProviderFamily::members().len(),
                    raw_model in "[a-zA-Z0-9._:/-]{1,128}",
                    raw_budget in 1u32..=MAX_TOKEN_BUDGET,
                    extra_suffix in "[a-z0-9_]{0,60}",
                    oversized_len in 65usize..=128usize,
                ) {
                    let op = NativeOperation::members()[op_idx].as_str();
                    let op2 = NativeOperation::members()[op2_idx].as_str();
                    let cap = CapabilityClass::members()[cap_idx].as_str();
                    let cap2 = CapabilityClass::members()[cap2_idx].as_str();
                    let prov = ProviderFamily::members()[prov_idx].as_str();
                    let route_json = alloc::format!(
                        r#"{{"provider":"{prov}","model":"{raw_model}","token_budget":{raw_budget}}}"#
                    );
                    let short_unknown = alloc::format!("x_{extra_suffix}");
                    let exact_boundary = alloc::format!("x_{}", "a".repeat(62));
                    let oversized_unknown = "z".repeat(oversized_len);

                    // Duplicate JSON fields.
                    let dup_kind = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"native","kind":"llm","operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(dup_kind.as_deref().is_some_and(|m| m.contains("duplicate field")));
                    prop_assert!(dup_kind.as_deref().is_some_and(|m| m.contains("kind")));

                    let dup_op = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"native","operation":"{op}","operation":"{op2}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(dup_op.as_deref().is_some_and(|m| m.contains("duplicate field")));
                    prop_assert!(dup_op.as_deref().is_some_and(|m| m.contains("operation")));

                    let dup_cap = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"llm","capability":"{cap}","capability":"{cap2}","route":{route_json}}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(dup_cap.as_deref().is_some_and(|m| m.contains("duplicate field")));
                    prop_assert!(dup_cap.as_deref().is_some_and(|m| m.contains("capability")));

                    let dup_route = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"llm","capability":"{cap}","route":{route_json},"route":{route_json}}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(dup_route.as_deref().is_some_and(|m| m.contains("duplicate field")));
                    prop_assert!(dup_route.as_deref().is_some_and(|m| m.contains("route")));

                    // Missing required JSON fields.
                    let missing_kind = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(missing_kind.as_deref().is_some_and(|m| m.contains("missing field")));
                    prop_assert!(missing_kind.as_deref().is_some_and(|m| m.contains("kind")));

                    let missing_op = serde_json::from_str::<ActionExecutionPlan>(r#"{"kind":"native"}"#)
                        .err()
                        .map(|e| e.to_string());
                    prop_assert!(missing_op.as_deref().is_some_and(|m| m.contains("missing field")));
                    prop_assert!(missing_op.as_deref().is_some_and(|m| m.contains("operation")));

                    let missing_cap = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"llm","route":{route_json}}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(missing_cap.as_deref().is_some_and(|m| m.contains("missing field")));
                    prop_assert!(missing_cap.as_deref().is_some_and(|m| m.contains("capability")));

                    let missing_route = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"llm","capability":"{cap}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(missing_route.as_deref().is_some_and(|m| m.contains("missing field")));
                    prop_assert!(missing_route.as_deref().is_some_and(|m| m.contains("route")));

                    // Unknown and cross-variant JSON fields.
                    let unknown_short = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"native","operation":"{op}","{short_unknown}":true}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(unknown_short.as_deref().is_some_and(|m| m.contains("unknown field")));
                    prop_assert!(unknown_short.as_deref().is_some_and(|m| m.contains(&short_unknown)));

                    let unknown_boundary = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"native","operation":"{op}","{exact_boundary}":true}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(unknown_boundary.as_deref().is_some_and(|m| m.contains(&exact_boundary)));
                    prop_assert!(unknown_boundary.as_deref().is_some_and(|m| !m.contains("<oversized>")));

                    let unknown_oversized = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"native","operation":"{op}","{oversized_unknown}":true}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(unknown_oversized.as_deref().is_some_and(|m| m.contains("unknown field")));
                    prop_assert!(unknown_oversized.as_deref().is_some_and(|m| m.contains("<oversized>")));

                    let native_with_cap = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"native","operation":"{op}","capability":"{cap}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(native_with_cap.as_deref().is_some_and(|m| m.contains("unknown field")));
                    prop_assert!(native_with_cap.as_deref().is_some_and(|m| m.contains("capability")));

                    let native_with_route = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"native","operation":"{op}","route":{route_json}}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(native_with_route.as_deref().is_some_and(|m| m.contains("unknown field")));
                    prop_assert!(native_with_route.as_deref().is_some_and(|m| m.contains("route")));

                    let llm_with_op = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"llm","capability":"{cap}","route":{route_json},"operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(llm_with_op.as_deref().is_some_and(|m| m.contains("unknown field")));
                    prop_assert!(llm_with_op.as_deref().is_some_and(|m| m.contains("operation")));

                    // Unknown kinds, invalid inner values, non-map JSON, and non-string keys.
                    let bad_kind_short = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"{short_unknown}","operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(bad_kind_short.as_deref().is_some_and(|m| m.contains(&short_unknown)));

                    let bad_kind_oversized = serde_json::from_str::<ActionExecutionPlan>(&alloc::format!(
                        r#"{{"kind":"{oversized_unknown}","operation":"{op}"}}"#
                    ))
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(bad_kind_oversized.as_deref().is_some_and(|m| m.contains("<oversized>")));

                    let bad_op_json = r#"{"kind":"native","operation":"bogus"}"#;
                    prop_assert!(
                        serde_json::from_str::<ActionExecutionPlan>(bad_op_json).is_err()
                    );
                    let bad_cap_json = alloc::format!(
                        r#"{{"kind":"llm","capability":"bogus","route":{route_json}}}"#
                    );
                    prop_assert!(
                        serde_json::from_str::<ActionExecutionPlan>(&bad_cap_json).is_err()
                    );
                    let bad_route_json = alloc::format!(
                        r#"{{"kind":"llm","capability":"{cap}","route":123}}"#
                    );
                    prop_assert!(
                        serde_json::from_str::<ActionExecutionPlan>(&bad_route_json).is_err()
                    );
                    prop_assert!(serde_json::from_str::<ActionExecutionPlan>("123").is_err());

                    let non_string_key =
                        ::serde::de::value::MapDeserializer::<_, ::serde::de::value::Error>::new(
                            core::iter::once((1u32, 2u32)),
                        );
                    let key_err =
                        <ActionExecutionPlan as ::serde::Deserialize>::deserialize(non_string_key)
                            .err()
                            .map(|e| e.to_string());
                    prop_assert!(
                        key_err.as_deref().is_some_and(|m| m.contains("ActionExecutionPlan field"))
                    );

                    // Compact-mode malformed variant and payload rejection branches.
                    prop_assert!(
                        decode_tokens::<ActionExecutionPlan>(vec![
                            BinToken::U16(0),
                            BinToken::Str(op.to_owned()),
                        ])
                        .is_err()
                    );
                    prop_assert!(
                        decode_tokens::<ActionExecutionPlan>(vec![
                            BinToken::Str(short_unknown),
                            BinToken::Str(op.to_owned()),
                        ])
                        .is_err()
                    );
                    let compact_oversized = decode_tokens::<ActionExecutionPlan>(vec![
                        BinToken::Str(oversized_unknown),
                        BinToken::Str(op.to_owned()),
                    ])
                    .err()
                    .map(|e| e.to_string());
                    prop_assert!(
                        compact_oversized.as_deref().is_some_and(|m| m.contains("<oversized>"))
                    );
                    prop_assert!(
                        decode_tokens::<ActionExecutionPlan>(vec![
                            BinToken::U32(0),
                            BinToken::Str("bogus".to_owned()),
                        ])
                        .is_err()
                    );
                    prop_assert!(
                        decode_tokens::<ActionExecutionPlan>(vec![
                            BinToken::U32(1),
                            BinToken::Str("bogus".to_owned()),
                            BinToken::Str(prov.to_owned()),
                            BinToken::Str(raw_model),
                            BinToken::U32(raw_budget),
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
                        fn generates_valid_native_and_llm_plans_without_rejections(
                            plan in <ActionExecutionPlan as Arbitrary>::arbitrary_with(()),
                        ) {
                            match plan {
                                ActionExecutionPlan::Native { .. } => {
                                    prop_assert_eq!(plan.token_cost_bound(), 0);
                                }
                                ActionExecutionPlan::Llm { .. } => {
                                    prop_assert!(plan.token_cost_bound() >= 1);
                                    prop_assert!(plan.token_cost_bound() <= MAX_TOKEN_BUDGET);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

mod workflow_cost_summary {
    use super::*;

    proptest! {
        #[test]
        fn try_new_matches_count_and_budget_invariants(
            native in 0u16..=100u16,
            llm in 0u16..=100u16,
            total in 0u16..=200u16,
            budget in 0u64..=5_000_000u64,
        ) {
            let count_ok = u32::from(native) + u32::from(llm) == u32::from(total);
            let budget_ok = if llm == 0 {
                budget == 0
            } else {
                budget >= u64::from(llm) && budget <= u64::from(llm) * u64::from(MAX_TOKEN_BUDGET)
            };
            prop_assert_eq!(
                WorkflowCostSummary::try_new(native, llm, total, budget).is_ok(),
                count_ok && budget_ok
            );
            prop_assert!(WorkflowCostSummary::try_new(0, 2, 2, 1).is_err());
        }
    }

    #[cfg(feature = "proptest")]
    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 512,
            max_local_rejects: 0,
            ..ProptestConfig::default()
        })]

        #[test]
        fn arbitrary_generates_valid_summaries_without_rejections(
            summary in any::<WorkflowCostSummary>(),
        ) {
            let native = *summary.native_transitions();
            let llm = *summary.llm_transitions();
            let total = *summary.total_transitions();
            let budget = *summary.max_llm_token_budget();
            prop_assert_eq!(u32::from(native) + u32::from(llm), u32::from(total));
            if llm == 0 {
                prop_assert_eq!(budget, 0);
            } else {
                prop_assert!(budget >= u64::from(llm));
                prop_assert!(budget <= u64::from(llm) * u64::from(MAX_TOKEN_BUDGET));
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
                            cases: 512,
                            max_local_rejects: 0,
                            ..ProptestConfig::default()
                        })]

                        #[test]
                        fn generates_valid_summaries_with_zero_local_rejects(
                            summary in <WorkflowCostSummary as Arbitrary>::arbitrary_with(()),
                        ) {
                            let (native, llm, total, budget) = summary.into_parts();
                            prop_assert_eq!(u32::from(native) + u32::from(llm), u32::from(total));
                            if llm == 0 {
                                prop_assert_eq!(budget, 0);
                            } else {
                                prop_assert!(budget >= u64::from(llm));
                                prop_assert!(budget <= u64::from(llm) * u64::from(MAX_TOKEN_BUDGET));
                            }
                        }
                    }
                }
            }
        }
    }

    mod zero {
        use super::*;

        proptest! {
            #[test]
            fn acts_as_merge_identity_with_all_zero_fields(
                native in 0u16..=1_000u16,
                llm in 0u16..=1_000u16,
                per_llm in 1u32..=MAX_TOKEN_BUDGET,
            ) {
                let z = WorkflowCostSummary::zero();
                prop_assert_eq!(z.into_parts(), (0, 0, 0, 0));
                let total = native + llm;
                let budget = u64::from(llm) * u64::from(per_llm);
                let summary = WorkflowCostSummary::try_new(native, llm, total, budget).ok();
                prop_assert!(summary.is_some());
                if let Some(summary) = summary {
                    prop_assert_eq!(z.merge(summary), Some(summary));
                    prop_assert_eq!(summary.merge(z), Some(summary));
                }
            }
        }
    }

    mod record_action {
        use super::*;

        proptest! {
            #[test]
            fn updates_counts_and_budget_or_returns_none_at_u16_max(
                budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                native in 0u16..=1_000u16,
                llm in 0u16..=1_000u16,
                is_native in any::<bool>(),
                op_idx in 0usize..NativeOperation::members().len(),
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let built = test_policy(budgets).zip(StepLabel::try_new("step".to_owned()).ok());
                prop_assert!(built.is_some());
                if let Some((policy, label)) = built {
                    let base_budget = u64::from(llm) * u64::from(budgets[0]);
                    let base = WorkflowCostSummary::try_new(native, llm, native + llm, base_budget).ok();
                    let max_summary = WorkflowCostSummary::try_new(u16::MAX, 0, u16::MAX, 0).ok();
                    prop_assert!(base.is_some());
                    prop_assert!(max_summary.is_some());
                    if let (Some(base), Some(max_summary)) = (base, max_summary) {
                        if is_native {
                            let action =
                                WorkflowAction::native(label, NativeOperation::members()[op_idx]);
                            prop_assert_eq!(
                                base.record_action(&policy, &action)
                                    .map(WorkflowCostSummary::into_parts),
                                Some((native + 1, llm, native + llm + 1, base_budget))
                            );
                            prop_assert_eq!(max_summary.record_action(&policy, &action), None);
                        } else {
                            let cap = CapabilityClass::members()[cap_idx];
                            let action = WorkflowAction::llm(label, cap);
                            let step_budget = u64::from(policy.route_for(cap).token_budget().as_u32());
                            prop_assert_eq!(
                                base.record_action(&policy, &action)
                                    .map(WorkflowCostSummary::into_parts),
                                Some((native, llm + 1, native + llm + 1, base_budget + step_budget))
                            );
                            prop_assert_eq!(max_summary.record_action(&policy, &action), None);
                        }
                    }
                }
            }
        }
    }

    mod merge {
        use super::*;

        proptest! {
            #[test]
            fn adds_fields_within_u16_max_and_rejects_overflow(
                t1 in 0u16..=u16::MAX,
                t2 in 0u16..=u16::MAX,
                llm1_raw in 0u16..=u16::MAX,
                llm2_raw in 0u16..=u16::MAX,
            ) {
                let l1 = llm1_raw.min(t1);
                let l2 = llm2_raw.min(t2);
                let n1 = t1 - l1;
                let n2 = t2 - l2;
                let b1 = u64::from(l1) * 100;
                let b2 = u64::from(l2) * 200;
                let pair = WorkflowCostSummary::try_new(n1, l1, t1, b1)
                    .ok()
                    .zip(WorkflowCostSummary::try_new(n2, l2, t2, b2).ok());
                prop_assert!(pair.is_some());
                if let Some((a, b)) = pair {
                    let sum = a.merge(b);
                    if u32::from(t1) + u32::from(t2) > u32::from(u16::MAX) {
                        prop_assert_eq!(sum, None);
                    } else {
                        prop_assert_eq!(
                            sum.map(WorkflowCostSummary::into_parts),
                            Some((n1 + n2, l1 + l2, t1 + t2, b1 + b2))
                        );
                    }
                }
            }

            #[test]
            fn accepts_exact_u16_max_and_rejects_u16_max_plus_one(
                t1 in 1u16..=u16::MAX,
                l1_raw in 0u16..=u16::MAX,
                l2_raw in 0u16..=u16::MAX,
                per_llm in 1u32..=MAX_TOKEN_BUDGET,
            ) {
                let t2_exact = u16::MAX - t1;
                let t2_over = t2_exact + 1;
                let l1 = l1_raw.min(t1);
                let n1 = t1 - l1;
                let l2 = l2_raw.min(t2_exact);
                let n2 = t2_exact - l2;
                let b1 = u64::from(l1) * u64::from(per_llm);
                let b2 = u64::from(l2) * u64::from(per_llm);
                let built = WorkflowCostSummary::try_new(n1, l1, t1, b1)
                    .ok()
                    .zip(WorkflowCostSummary::try_new(n2, l2, t2_exact, b2).ok())
                    .zip(WorkflowCostSummary::try_new(n2 + 1, l2, t2_over, b2).ok());
                prop_assert!(built.is_some());
                if let Some(((a, b_exact), b_over)) = built {
                    prop_assert_eq!(
                        a.merge(b_exact).map(WorkflowCostSummary::into_parts),
                        Some((n1 + n2, l1 + l2, u16::MAX, b1 + b2))
                    );
                    prop_assert_eq!(a.merge(b_over), None);
                }
            }
        }
    }

    mod summarize_actions {
        use super::*;

        proptest! {
            #[test]
            fn matches_sequential_record_action_folding(
                budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                kinds in prop::collection::vec((any::<bool>(), 0usize..8usize, 0usize..5usize), 0..=24),
            ) {
                let built = test_policy(budgets).zip(build_action_vec(kinds));
                prop_assert!(built.is_some());
                if let Some((policy, actions)) = built {
                    let folded = actions.iter().try_fold(
                        WorkflowCostSummary::zero(),
                        |acc, action| acc.record_action(&policy, action),
                    );
                    prop_assert_eq!(
                        WorkflowCostSummary::summarize_actions(&policy, &actions),
                        folded
                    );
                }
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(4))]

            #[test]
            fn accepts_exact_u16_max_and_rejects_u16_max_plus_one(
                budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
                op_idx in 0usize..NativeOperation::members().len(),
                cap_idx in 0usize..CapabilityClass::members().len(),
            ) {
                let built = test_policy(budgets).zip(StepLabel::try_new("step".to_owned()).ok());
                prop_assert!(built.is_some());
                if let Some((policy, label)) = built {
                    let native =
                        WorkflowAction::native(label.clone(), NativeOperation::members()[op_idx]);
                    let cap = CapabilityClass::members()[cap_idx];
                    let llm = WorkflowAction::llm(label, cap);
                    let step_budget = u64::from(policy.route_for(cap).token_budget().as_u32());

                    let mut actions = vec![native; usize::from(u16::MAX) - 1];
                    actions.push(llm.clone());
                    prop_assert_eq!(actions.len(), usize::from(u16::MAX));
                    prop_assert_eq!(
                        WorkflowCostSummary::summarize_actions(&policy, &actions)
                            .map(WorkflowCostSummary::into_parts),
                        Some((u16::MAX - 1, 1, u16::MAX, step_budget))
                    );

                    actions.push(llm);
                    prop_assert_eq!(actions.len(), usize::from(u16::MAX) + 1);
                    prop_assert_eq!(
                        WorkflowCostSummary::summarize_actions(&policy, &actions),
                        None
                    );
                }
            }
        }
    }
}

#[cfg(feature = "serde")]
mod compact_model_serde {
    use super::*;
    use crate::compact_codec::{decode_tokens, encode_tokens};

    proptest! {
        #[test]
        fn model_route_routing_policy_and_cost_summary_round_trip_compact_and_propagate_errors(
            budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
            native in 0u16..=500,
            llm in 0u16..=500,
        ) {
            let built_policy = test_policy(budgets);
            prop_assert!(built_policy.is_some());
            if let Some(policy) = built_policy {
                let route = policy.route_for(CapabilityClass::Plan).clone();
                let route_compact = encode_tokens(&route, false, None);
                prop_assert!(route_compact.is_ok());
                if let Ok(tokens) = route_compact {
                    prop_assert_eq!(decode_tokens::<ModelRoute>(tokens), Ok(route.clone()));
                }
                prop_assert!(encode_tokens(&route, true, None).is_ok());
                for step in 0..=3 {
                    prop_assert!(encode_tokens(&route, true, Some(step)).is_err());
                    prop_assert!(encode_tokens(&route, false, Some(step)).is_err());
                }

                let policy_compact = encode_tokens(&policy, false, None);
                prop_assert!(policy_compact.is_ok());
                if let Ok(tokens) = policy_compact {
                    prop_assert_eq!(decode_tokens::<RoutingPolicy>(tokens), Ok(policy.clone()));
                }
                prop_assert!(encode_tokens(&policy, true, None).is_ok());
                for step in 0..=45 {
                    prop_assert!(encode_tokens(&policy, true, Some(step)).is_err());
                }
                for step in 0..=25 {
                    prop_assert!(encode_tokens(&policy, false, Some(step)).is_err());
                }

                let total = native + llm;
                let max_budget = u64::from(llm) * u64::from(budgets[0]);
                let summary = WorkflowCostSummary::try_new(native, llm, total, max_budget);
                prop_assert!(summary.is_ok());
                if let Ok(summary) = summary {
                    let summary_compact = encode_tokens(&summary, false, None);
                    prop_assert!(summary_compact.is_ok());
                    if let Ok(tokens) = summary_compact {
                        prop_assert_eq!(decode_tokens::<WorkflowCostSummary>(tokens), Ok(summary));
                    }
                    prop_assert!(encode_tokens(&summary, true, None).is_ok());
                    for step in 0..=4 {
                        prop_assert!(encode_tokens(&summary, true, Some(step)).is_err());
                        prop_assert!(encode_tokens(&summary, false, Some(step)).is_err());
                    }
                }
            }
        }
    }
}

#[cfg(feature = "schemars")]
mod routing_schemas {
    use schemars::JsonSchema;

    use super::*;

    proptest! {
        #[test]
        fn workflow_cost_summary_and_execution_plan_export_closed_schemas(_dummy in 0u8..1) {
            prop_assert_eq!(
                <WorkflowCostSummary as JsonSchema>::schema_name(),
                "WorkflowCostSummary"
            );
            let cost_schema = schemars::schema_for!(WorkflowCostSummary).to_value();
            prop_assert_eq!(
                cost_schema.get("title"),
                Some(&serde_json::json!("WorkflowCostSummary"))
            );
            prop_assert_eq!(
                cost_schema.get("additionalProperties"),
                Some(&serde_json::json!(false))
            );
            prop_assert!(cost_schema.get("oneOf").is_some());

            prop_assert_eq!(
                <ActionExecutionPlan as JsonSchema>::schema_name(),
                "ActionExecutionPlan"
            );
            let plan_schema = schemars::schema_for!(ActionExecutionPlan).to_value();
            prop_assert_eq!(
                plan_schema.get("title"),
                Some(&serde_json::json!("ActionExecutionPlan"))
            );
            prop_assert!(plan_schema.get("oneOf").is_some());
        }
    }
}
