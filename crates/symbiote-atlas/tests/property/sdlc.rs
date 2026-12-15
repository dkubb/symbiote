use alloc::borrow::ToOwned;
use alloc::vec::Vec;

use proptest::prelude::*;
use symbiote_petri::{ColoredToken, GuardTag, TransitionBody, TransitionId};

use super::{
    GUARD_PIPELINE_APPROVED, GUARD_PIPELINE_REVISE, GUARD_REVIEW_CLEAN, GUARD_REVIEW_FINDINGS,
    builtin_sdlc_patterns, register_builtin_sdlc_patterns, sdlc_full_pipeline_pattern,
    sdlc_implement_and_gate_pattern, sdlc_integrate_pattern, sdlc_review_and_fixup_pattern,
};
use crate::action::{MAX_TOKEN_BUDGET, ModelName, ProviderFamily, TokenBudget, WorkflowAction};
use crate::catalog::{CatalogError, InMemoryPatternCatalog, PatternCatalog};
use crate::id::{PatternId, PatternVersion};
use crate::pattern::Pattern;
use crate::routing::{ModelRoute, RoutingPolicy};

fn policy_from_budgets(budgets: [u32; 5]) -> Option<RoutingPolicy> {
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

mod sdlc_implement_and_gate_pattern {
    use super::*;

    proptest! {
        #[test]
        fn always_charges_exact_implement_budget_across_policies(
            budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
        ) {
            let policy = policy_from_budgets(budgets);
            prop_assert!(policy.is_some());
            if let Some(policy) = policy {
                let pat = sdlc_implement_and_gate_pattern();
                prop_assert_eq!(pat.id().as_str(), "core/sdlc-implement-gate");
                prop_assert_eq!(pat.version(), PatternVersion::const_new::<1>());
                let summary = policy.summarize_workflow(pat.workflow());
                prop_assert!(summary.is_ok());
                if let Ok(summary) = summary {
                    prop_assert_eq!(*summary.native_transitions(), 5);
                    prop_assert_eq!(*summary.llm_transitions(), 1);
                    prop_assert_eq!(*summary.total_transitions(), 6);
                    prop_assert_eq!(*summary.max_llm_token_budget(), u64::from(budgets[1]));
                }
            }
        }
    }
}

mod sdlc_review_and_fixup_pattern {
    use super::*;

    proptest! {
        #[test]
        fn charges_review_plus_fixup_and_routes_both_guards_deterministically(
            budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
            clean_branch in any::<bool>(),
            token_id in 1u64..=10_000u64,
        ) {
            let policy = policy_from_budgets(budgets);
            prop_assert!(policy.is_some());
            if let Some(policy) = policy {
                let pat = sdlc_review_and_fixup_pattern();
                prop_assert_eq!(pat.id().as_str(), "core/sdlc-review-fixup");
                prop_assert_eq!(pat.version(), PatternVersion::const_new::<1>());
                let summary = policy.summarize_workflow(pat.workflow());
                prop_assert!(summary.is_ok());
                if let Ok(summary) = summary {
                    prop_assert_eq!(*summary.native_transitions(), 3);
                    prop_assert_eq!(*summary.llm_transitions(), 2);
                    prop_assert_eq!(*summary.total_transitions(), 5);
                    prop_assert_eq!(
                        *summary.max_llm_token_budget(),
                        u64::from(budgets[2]) + u64::from(budgets[3])
                    );
                }

                let wf = pat.workflow();
                let guard = if clean_branch { GUARD_REVIEW_CLEAN } else { GUARD_REVIEW_FINDINGS };
                let tok = ColoredToken::new(token_id, token_id, guard);
                let after_review = wf
                    .fire(&wf.initial_marking(tok), TransitionId::const_new::<1>(), &[0], &tok)
                    .ok();
                prop_assert!(after_review.is_some());
                if let Some(after_review) = after_review {
                    if clean_branch {
                        prop_assert!(!wf.is_enabled(after_review.marking(), TransitionId::const_new::<3>(), &[0]));
                        let done = wf.fire(after_review.marking(), TransitionId::const_new::<2>(), &[0], &tok).ok();
                        prop_assert_eq!(done.map(|r| r.marking().count_at(wf.exit())), Some(1));
                    } else {
                        prop_assert!(!wf.is_enabled(after_review.marking(), TransitionId::const_new::<2>(), &[0]));
                        let done = wf
                            .fire(after_review.marking(), TransitionId::const_new::<3>(), &[0], &tok)
                            .ok()
                            .and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<4>(), &[0], &tok).ok())
                            .and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<5>(), &[0], &tok).ok());
                        prop_assert_eq!(done.map(|r| r.marking().count_at(wf.exit())), Some(1));
                    }
                }
            }
        }
    }
}

mod sdlc_integrate_pattern {
    use super::*;

    proptest! {
        #[test]
        fn always_incurs_zero_llm_budget_across_all_policies(
            budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
        ) {
            let policy = policy_from_budgets(budgets);
            prop_assert!(policy.is_some());
            if let Some(policy) = policy {
                let pat = sdlc_integrate_pattern();
                prop_assert_eq!(pat.id().as_str(), "core/sdlc-integrate");
                prop_assert_eq!(pat.version(), PatternVersion::const_new::<1>());
                let summary = policy.summarize_workflow(pat.workflow());
                prop_assert!(summary.is_ok());
                if let Ok(summary) = summary {
                    prop_assert_eq!(*summary.native_transitions(), 3);
                    prop_assert_eq!(*summary.llm_transitions(), 0);
                    prop_assert_eq!(*summary.total_transitions(), 3);
                    prop_assert_eq!(*summary.max_llm_token_budget(), 0);
                }
            }
        }
    }
}

mod sdlc_full_pipeline_pattern {
    use super::*;

    proptest! {
        #[test]
        fn charges_three_llm_steps_and_routes_both_guards_and_nested_child(
            budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
            approved in any::<bool>(),
            token_id in 1u64..=10_000u64,
        ) {
            let policy = policy_from_budgets(budgets);
            prop_assert!(policy.is_some());
            if let Some(policy) = policy {
                let pat = sdlc_full_pipeline_pattern();
                prop_assert_eq!(pat.id().as_str(), "core/sdlc-full-pipeline");
                prop_assert_eq!(pat.version(), PatternVersion::const_new::<1>());
                let summary = policy.summarize_workflow(pat.workflow());
                prop_assert!(summary.is_ok());
                if let Ok(summary) = summary {
                    prop_assert_eq!(*summary.native_transitions(), 6);
                    prop_assert_eq!(*summary.llm_transitions(), 3);
                    prop_assert_eq!(*summary.total_transitions(), 9);
                    prop_assert_eq!(
                        *summary.max_llm_token_budget(),
                        u64::from(budgets[1]) + u64::from(budgets[2]) + u64::from(budgets[3])
                    );
                }

                let wf = pat.workflow();
                let guard = if approved { GUARD_PIPELINE_APPROVED } else { GUARD_PIPELINE_REVISE };
                let tok = ColoredToken::new(token_id, token_id, guard);
                let at_decision = wf
                    .fire(&wf.initial_marking(tok), TransitionId::const_new::<1>(), &[0], &tok)
                    .ok()
                    .and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &tok).ok())
                    .and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &tok).ok())
                    .and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<4>(), &[0], &tok).ok());
                prop_assert!(at_decision.is_some());
                if let Some(at_decision) = at_decision {
                    let branch_tid = if approved {
                        prop_assert!(!wf.is_enabled(at_decision.marking(), TransitionId::const_new::<6>(), &[0]));
                        TransitionId::const_new::<5>()
                    } else {
                        prop_assert!(!wf.is_enabled(at_decision.marking(), TransitionId::const_new::<5>(), &[0]));
                        let composites: Vec<_> = wf
                            .net()
                            .transitions()
                            .iter()
                            .filter_map(|tr| match tr.body() {
                                TransitionBody::Composite(c) => Some(c.as_ref()),
                                TransitionBody::Atomic(_) => None,
                            })
                            .collect();
                        prop_assert_eq!(composites.len(), 1);
                        for child in composites {
                            let child_done = child
                                .fire(&child.initial_marking(tok), TransitionId::const_new::<1>(), &[0], &tok)
                                .ok()
                                .and_then(|r| child.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &tok).ok())
                                .and_then(|r| child.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &tok).ok());
                            prop_assert_eq!(child_done.map(|r| r.marking().count_at(child.exit())), Some(1));
                        }
                        TransitionId::const_new::<6>()
                    };
                    let done = wf
                        .fire(at_decision.marking(), branch_tid, &[0], &tok)
                        .ok()
                        .and_then(|r| wf.fire(r.marking(), TransitionId::const_new::<7>(), &[0], &tok).ok());
                    prop_assert_eq!(done.map(|r| r.marking().count_at(wf.exit())), Some(1));
                }
            }
        }
    }
}

mod builtin_sdlc_patterns {
    use super::*;

    proptest! {
        #[test]
        fn every_builtin_pattern_keeps_native_majority_and_integrate_stays_zero_tokens(
            budgets in prop::array::uniform5(1u32..=MAX_TOKEN_BUDGET),
        ) {
            let policy = policy_from_budgets(budgets);
            prop_assert!(policy.is_some());
            if let Some(policy) = policy {
                let patterns = builtin_sdlc_patterns();
                for window in patterns.windows(2) {
                    prop_assert!(window[0].id() < window[1].id());
                }
                for pattern in patterns {
                    let summary = policy.summarize_workflow(pattern.workflow());
                    prop_assert!(summary.is_ok());
                    if let Ok(summary) = summary {
                        prop_assert!(*summary.native_transitions() > *summary.llm_transitions());
                        prop_assert_eq!(
                            u32::from(*summary.native_transitions())
                                + u32::from(*summary.llm_transitions()),
                            u32::from(*summary.total_transitions())
                        );
                    }
                }

                let integrate = sdlc_integrate_pattern();
                let integrate_summary = policy.summarize_workflow(integrate.workflow());
                prop_assert!(integrate_summary.is_ok());
                if let Ok(summary) = integrate_summary {
                    prop_assert_eq!(*summary.llm_transitions(), 0);
                    prop_assert_eq!(*summary.max_llm_token_budget(), 0);
                }
            }
        }
    }
}

mod register_builtin_sdlc_patterns {
    use super::super::test_support::BatchOnlyCatalog;
    use super::*;

    struct PropRecordingCatalog {
        inner: InMemoryPatternCatalog<WorkflowAction, GuardTag>,
        order: Vec<PatternId>,
        fail_on_call: Option<usize>,
        calls: usize,
    }

    impl PropRecordingCatalog {
        const fn new(fail_on_call: Option<usize>) -> Self {
            Self { inner: InMemoryPatternCatalog::new(), order: Vec::new(), fail_on_call, calls: 0 }
        }
    }

    impl PatternCatalog<WorkflowAction, GuardTag> for PropRecordingCatalog {
        fn register(
            &mut self,
            pattern: Pattern<WorkflowAction, GuardTag>,
        ) -> Result<(), CatalogError> {
            let call = self.calls;
            self.calls += 1;
            if self.fail_on_call == Some(call) {
                return Err(CatalogError::DuplicateVersion {
                    id: pattern.id().clone(),
                    version: pattern.version(),
                });
            }
            let id = pattern.id().clone();
            self.inner.register(pattern)?;
            self.order.push(id);
            Ok(())
        }

        fn get(
            &self,
            id: &PatternId,
            version: PatternVersion,
        ) -> Option<&Pattern<WorkflowAction, GuardTag>> {
            self.inner.get(id, version)
        }

        fn latest(&self, id: &PatternId) -> Option<&Pattern<WorkflowAction, GuardTag>> {
            self.inner.latest(id)
        }

        fn list_ids(&self) -> Vec<PatternId> {
            self.inner.list_ids()
        }
    }

    proptest! {
        #[test]
        fn registers_in_sorted_order_and_preflights_any_pre_registered_builtin_atomically(
            pre_idx in 0usize..4usize,
            fail_idx in 0usize..4usize,
        ) {
            let mut fresh = PropRecordingCatalog::new(None);
            prop_assert_eq!(register_builtin_sdlc_patterns(&mut fresh), Ok(()));
            let expected: Vec<PatternId> =
                builtin_sdlc_patterns().into_iter().map(|p| p.id().clone()).collect();
            prop_assert_eq!(fresh.order.clone(), expected.clone());
            prop_assert_eq!(fresh.list_ids(), expected.clone());
            prop_assert!(fresh.latest(&expected[pre_idx]).is_some());
            prop_assert_eq!(fresh.inner.len(), 4);

            let pre_pattern = builtin_sdlc_patterns()[pre_idx].clone();
            prop_assert!(fresh.register(pre_pattern.clone()).is_err());
            let mut partial = PropRecordingCatalog::new(None);
            prop_assert_eq!(partial.inner.register(pre_pattern.clone()), Ok(()));
            let err = register_builtin_sdlc_patterns(&mut partial);
            prop_assert_eq!(
                err,
                Err(CatalogError::DuplicateVersion {
                    id: pre_pattern.id().clone(),
                    version: pre_pattern.version(),
                })
            );
            prop_assert_eq!(partial.inner.len(), 1);
            prop_assert!(partial.order.is_empty());

            let mut mem = InMemoryPatternCatalog::new();
            prop_assert_eq!(mem.register(pre_pattern.clone()), Ok(()));
            prop_assert_eq!(
                register_builtin_sdlc_patterns(&mut mem),
                Err(CatalogError::DuplicateVersion {
                    id: pre_pattern.id().clone(),
                    version: pre_pattern.version(),
                })
            );
            prop_assert_eq!(mem.len(), 1);
            prop_assert_eq!(mem.list_ids(), alloc::vec![pre_pattern.id().clone()]);

            let mut failing = PropRecordingCatalog::new(Some(fail_idx));
            let prop_err = register_builtin_sdlc_patterns(&mut failing);
            prop_assert_eq!(
                prop_err,
                Err(CatalogError::DuplicateVersion {
                    id: expected[fail_idx].clone(),
                    version: PatternVersion::const_new::<1>(),
                })
            );
            prop_assert_eq!(failing.inner.len(), fail_idx);
            prop_assert_eq!(failing.order, expected[..fail_idx].to_vec());
        }
    }

    proptest! {
        #[test]
        fn delegates_directly_to_register_batch_and_propagates_batch_rejection(
            pre_idx in 0usize..4usize,
        ) {
            let builtins = builtin_sdlc_patterns();
            let expected: Vec<PatternId> =
                builtins.iter().map(|pat| pat.id().clone()).collect();
            let target = builtins[pre_idx].clone();

            let mut fresh = BatchOnlyCatalog::new();
            prop_assert_eq!(register_builtin_sdlc_patterns(&mut fresh), Ok(()));
            prop_assert_eq!(fresh.direct_register_calls, 0);
            prop_assert_eq!(&fresh.batches, &alloc::vec![expected.clone()]);
            prop_assert_eq!(fresh.list_ids(), expected.clone());
            prop_assert_eq!(fresh.get(target.id(), target.version()), Some(&target));
            prop_assert_eq!(fresh.latest(target.id()), Some(&target));

            let mut seeded = BatchOnlyCatalog::new();
            prop_assert_eq!(seeded.inner.register(target.clone()), Ok(()));
            prop_assert_eq!(
                register_builtin_sdlc_patterns(&mut seeded),
                Err(CatalogError::DuplicateVersion {
                    id: target.id().clone(),
                    version: target.version(),
                })
            );
            prop_assert_eq!(seeded.direct_register_calls, 0);
            prop_assert_eq!(seeded.batches, alloc::vec![expected]);
            prop_assert_eq!(seeded.inner.len(), 1);

            prop_assert!(fresh.register(target).is_err());
            prop_assert_eq!(fresh.direct_register_calls, 1);
        }
    }
}
