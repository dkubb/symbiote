use alloc::borrow::ToOwned;
use alloc::vec::Vec;

use symbiote_petri::{ColoredToken, TransitionId};

use super::{
    GUARD_PIPELINE_APPROVED, GUARD_PIPELINE_REVISE, GUARD_REVIEW_CLEAN, GUARD_REVIEW_FINDINGS,
    builtin_sdlc_patterns, register_builtin_sdlc_patterns, sdlc_full_pipeline_pattern,
    sdlc_implement_and_gate_pattern, sdlc_integrate_pattern, sdlc_review_and_fixup_pattern,
};
use crate::action::{ModelName, ProviderFamily, TokenBudget};
use crate::catalog::{CatalogError, InMemoryPatternCatalog, PatternCatalog};
use crate::id::{PatternId, PatternVersion};
#[cfg(feature = "serde")]
use crate::pattern::Pattern;
use crate::routing::{ModelRoute, RoutingPolicy};

fn sample_policy() -> Option<RoutingPolicy> {
    let make = |provider: ProviderFamily, model: &str, budget: TokenBudget| {
        ModelName::try_new(model.to_owned()).ok().map(|m| ModelRoute::new(provider, m, budget))
    };
    make(ProviderFamily::OpenAi, "gpt-5.4", TokenBudget::const_new::<64_000>())
        .zip(make(ProviderFamily::CodexCli, "gpt-5.4-codex", TokenBudget::const_new::<128_000>()))
        .zip(make(ProviderFamily::Gemini, "gemini-2.5-pro", TokenBudget::const_new::<96_000>()))
        .zip(make(
            ProviderFamily::Anthropic,
            "claude-sonnet-4-6",
            TokenBudget::const_new::<48_000>(),
        ))
        .zip(make(
            ProviderFamily::AntigravityCli,
            "gemini-2.5-flash",
            TokenBudget::const_new::<16_000>(),
        ))
        .map(|((((plan, implement), review), fixup), summarize)| {
            RoutingPolicy::new(plan, implement, review, fixup, summarize)
        })
}

mod sdlc_implement_and_gate_pattern {
    use super::*;

    #[test]
    fn builds_six_transition_workflow_with_five_native_and_one_llm() {
        let pat = sdlc_implement_and_gate_pattern();
        assert_eq!(pat.id().as_str(), "core/sdlc-implement-gate");
        assert_eq!(pat.version(), PatternVersion::const_new::<1>());
        assert_eq!(pat.workflow().net().transitions().len(), 6);

        let checked = sample_policy()
            .and_then(|policy| policy.summarize_workflow(pat.workflow()).ok())
            .map(|summary| {
                assert_eq!(*summary.native_transitions(), 5);
                assert_eq!(*summary.llm_transitions(), 1);
                assert_eq!(*summary.total_transitions(), 6);
                assert_eq!(*summary.max_llm_token_budget(), 128_000);
            });
        assert_eq!(checked, Some(()));

        #[cfg(feature = "serde")]
        {
            let round_trip = pat.to_json().ok().and_then(|json| Pattern::from_json(&json).ok());
            assert_eq!(round_trip, Some(pat));
        }
    }
}

mod sdlc_review_and_fixup_pattern {
    use super::*;

    #[test]
    fn routes_clean_and_findings_branches_without_deadlock() {
        let pat = sdlc_review_and_fixup_pattern();
        assert_eq!(pat.id().as_str(), "core/sdlc-review-fixup");
        assert_eq!(pat.version(), PatternVersion::const_new::<1>());

        let checked = sample_policy()
            .and_then(|policy| policy.summarize_workflow(pat.workflow()).ok())
            .map(|summary| {
                assert_eq!(*summary.native_transitions(), 3);
                assert_eq!(*summary.llm_transitions(), 2);
                assert_eq!(*summary.total_transitions(), 5);
                assert_eq!(*summary.max_llm_token_budget(), 96_000 + 48_000);
            });
        assert_eq!(checked, Some(()));

        let wf = pat.workflow();
        let clean_tok = ColoredToken::new(1u64, 1u64, GUARD_REVIEW_CLEAN);
        let m_clean = wf
            .fire(&wf.initial_marking(clean_tok), TransitionId::const_new::<1>(), &[0], &clean_tok)
            .ok()
            .and_then(|r| {
                assert!(!wf.is_enabled(r.marking(), TransitionId::const_new::<3>(), &[0]));
                wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &clean_tok).ok()
            });
        assert_eq!(m_clean.map(|r| r.marking().count_at(wf.exit())), Some(1));

        let findings_tok = ColoredToken::new(2u64, 2u64, GUARD_REVIEW_FINDINGS);
        let m_findings = wf
            .fire(
                &wf.initial_marking(findings_tok),
                TransitionId::const_new::<1>(),
                &[0],
                &findings_tok,
            )
            .ok()
            .and_then(|r| {
                assert!(!wf.is_enabled(r.marking(), TransitionId::const_new::<2>(), &[0]));
                wf.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &findings_tok).ok()
            })
            .and_then(|r| {
                wf.fire(r.marking(), TransitionId::const_new::<4>(), &[0], &findings_tok).ok()
            })
            .and_then(|r| {
                wf.fire(r.marking(), TransitionId::const_new::<5>(), &[0], &findings_tok).ok()
            });
        assert_eq!(m_findings.map(|r| r.marking().count_at(wf.exit())), Some(1));

        #[cfg(feature = "serde")]
        {
            let round_trip = pat.to_json().ok().and_then(|json| Pattern::from_json(&json).ok());
            assert_eq!(round_trip, Some(pat));
        }
    }
}

mod sdlc_integrate_pattern {
    use super::*;

    #[test]
    fn builds_pure_zero_token_deterministic_workflow() {
        let pat = sdlc_integrate_pattern();
        assert_eq!(pat.id().as_str(), "core/sdlc-integrate");
        assert_eq!(pat.version(), PatternVersion::const_new::<1>());
        assert_eq!(pat.workflow().net().transitions().len(), 3);

        let checked = sample_policy()
            .and_then(|policy| policy.summarize_workflow(pat.workflow()).ok())
            .map(|summary| {
                assert_eq!(*summary.native_transitions(), 3);
                assert_eq!(*summary.llm_transitions(), 0);
                assert_eq!(*summary.total_transitions(), 3);
                assert_eq!(*summary.max_llm_token_budget(), 0);
            });
        assert_eq!(checked, Some(()));

        #[cfg(feature = "serde")]
        {
            let round_trip = pat.to_json().ok().and_then(|json| Pattern::from_json(&json).ok());
            assert_eq!(round_trip, Some(pat));
        }
    }
}

mod sdlc_full_pipeline_pattern {
    use symbiote_petri::TransitionBody;

    use super::*;
    use crate::action::{CapabilityClass, NativeOperation, StepLabel, WorkflowAction};

    #[test]
    fn composes_guarded_revision_composite_with_more_native_than_llm_transitions() {
        let pat = sdlc_full_pipeline_pattern();
        assert_eq!(pat.id().as_str(), "core/sdlc-full-pipeline");
        assert_eq!(pat.version(), PatternVersion::const_new::<1>());
        assert_ne!(GUARD_PIPELINE_APPROVED, GUARD_PIPELINE_REVISE);

        let checked = sample_policy()
            .and_then(|policy| policy.summarize_workflow(pat.workflow()).ok())
            .map(|summary| {
                assert_eq!(*summary.native_transitions(), 6);
                assert_eq!(*summary.llm_transitions(), 3);
                assert_eq!(*summary.total_transitions(), 9);
                assert!(*summary.native_transitions() > *summary.llm_transitions());
                assert_eq!(*summary.max_llm_token_budget(), 128_000 + 96_000 + 48_000);
            });
        assert_eq!(checked, Some(()));

        let wf = pat.workflow();
        let approved_tok = ColoredToken::new(1u64, 1u64, GUARD_PIPELINE_APPROVED);
        let m_approved = wf
            .fire(
                &wf.initial_marking(approved_tok),
                TransitionId::const_new::<1>(),
                &[0],
                &approved_tok,
            )
            .ok()
            .and_then(|r| {
                wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &approved_tok).ok()
            })
            .and_then(|r| {
                wf.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &approved_tok).ok()
            })
            .and_then(|r| {
                wf.fire(r.marking(), TransitionId::const_new::<4>(), &[0], &approved_tok).ok()
            })
            .and_then(|r| {
                assert!(wf.is_enabled(r.marking(), TransitionId::const_new::<5>(), &[0]));
                assert!(!wf.is_enabled(r.marking(), TransitionId::const_new::<6>(), &[0]));
                wf.fire(r.marking(), TransitionId::const_new::<5>(), &[0], &approved_tok).ok()
            })
            .and_then(|r| {
                wf.fire(r.marking(), TransitionId::const_new::<7>(), &[0], &approved_tok).ok()
            });
        assert_eq!(m_approved.map(|r| r.marking().count_at(wf.exit())), Some(1));

        #[cfg(feature = "serde")]
        {
            let round_trip = pat.to_json().ok().and_then(|json| Pattern::from_json(&json).ok());
            assert_eq!(round_trip, Some(pat));
        }
    }

    #[test]
    fn routes_revise_branch_and_nested_composite_child_sequence_to_exit() {
        let pat = sdlc_full_pipeline_pattern();
        let wf = pat.workflow();
        let revise_tok = ColoredToken::new(2u64, 2u64, GUARD_PIPELINE_REVISE);
        let m_revise = wf
            .fire(
                &wf.initial_marking(revise_tok),
                TransitionId::const_new::<1>(),
                &[0],
                &revise_tok,
            )
            .ok()
            .and_then(|r| {
                wf.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &revise_tok).ok()
            })
            .and_then(|r| {
                wf.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &revise_tok).ok()
            })
            .and_then(|r| {
                wf.fire(r.marking(), TransitionId::const_new::<4>(), &[0], &revise_tok).ok()
            })
            .and_then(|r| {
                assert!(!wf.is_enabled(r.marking(), TransitionId::const_new::<5>(), &[0]));
                assert!(wf.is_enabled(r.marking(), TransitionId::const_new::<6>(), &[0]));
                wf.fire(r.marking(), TransitionId::const_new::<6>(), &[0], &revise_tok).ok()
            })
            .and_then(|r| {
                wf.fire(r.marking(), TransitionId::const_new::<7>(), &[0], &revise_tok).ok()
            });
        assert_eq!(m_revise.map(|r| r.marking().count_at(wf.exit())), Some(1));

        let composites: Vec<_> = wf
            .net()
            .transitions()
            .iter()
            .filter_map(|tr| match tr.body() {
                TransitionBody::Composite(child) => Some(child.as_ref()),
                TransitionBody::Atomic(_) => None,
            })
            .collect();
        assert_eq!(composites.len(), 1);
        for child in composites {
            assert_eq!(child.net().transitions().len(), 3);
            let expected_actions = [
                StepLabel::try_new("fixup".to_owned())
                    .map(|l| WorkflowAction::llm(l, CapabilityClass::Fixup)),
                StepLabel::try_new("verify-gate-fixup".to_owned())
                    .map(|l| WorkflowAction::native(l, NativeOperation::VerifyGate)),
                StepLabel::try_new("rebase-and-integrate-fixup".to_owned())
                    .map(|l| WorkflowAction::native(l, NativeOperation::RebaseAndIntegrate)),
            ];
            for (tr, expected) in child.net().transitions().iter().zip(expected_actions) {
                assert_eq!(expected.map(TransitionBody::Atomic), Ok(tr.body().clone()));
            }

            let child_tok = ColoredToken::new(3u64, 3u64, GUARD_PIPELINE_REVISE);
            let child_done = child
                .fire(
                    &child.initial_marking(child_tok),
                    TransitionId::const_new::<1>(),
                    &[0],
                    &child_tok,
                )
                .ok()
                .and_then(|r| {
                    child.fire(r.marking(), TransitionId::const_new::<2>(), &[0], &child_tok).ok()
                })
                .and_then(|r| {
                    child.fire(r.marking(), TransitionId::const_new::<3>(), &[0], &child_tok).ok()
                });
            assert_eq!(child_done.map(|r| r.marking().count_at(child.exit())), Some(1));
        }
    }
}

mod builtin_sdlc_patterns {
    use super::*;

    #[test]
    fn returns_all_four_builtin_patterns_in_sorted_id_order() {
        let patterns = builtin_sdlc_patterns();
        let ids: Vec<&str> = patterns.iter().map(|pat| pat.id().as_str()).collect();
        assert_eq!(
            ids,
            alloc::vec![
                "core/sdlc-full-pipeline",
                "core/sdlc-implement-gate",
                "core/sdlc-integrate",
                "core/sdlc-review-fixup",
            ]
        );
        assert_eq!(patterns[0], sdlc_full_pipeline_pattern());
        assert_eq!(patterns[1], sdlc_implement_and_gate_pattern());
        assert_eq!(patterns[2], sdlc_integrate_pattern());
        assert_eq!(patterns[3], sdlc_review_and_fixup_pattern());
    }
}

mod register_builtin_sdlc_patterns {
    use super::super::test_support::BatchOnlyCatalog;
    use super::*;
    use crate::action::WorkflowAction;
    use crate::pattern::Pattern;
    use symbiote_petri::GuardTag;

    struct RecordingCatalog {
        inner: InMemoryPatternCatalog<WorkflowAction, GuardTag>,
        registered_order: Vec<PatternId>,
        fail_on_call: Option<usize>,
        calls: usize,
    }

    impl RecordingCatalog {
        const fn new(fail_on_call: Option<usize>) -> Self {
            Self {
                inner: InMemoryPatternCatalog::new(),
                registered_order: Vec::new(),
                fail_on_call,
                calls: 0,
            }
        }
    }

    impl PatternCatalog<WorkflowAction, GuardTag> for RecordingCatalog {
        fn register(
            &mut self,
            pattern: Pattern<WorkflowAction, GuardTag>,
        ) -> Result<(), CatalogError> {
            let idx = self.calls;
            self.calls += 1;
            if self.fail_on_call == Some(idx) {
                return Err(CatalogError::DuplicateVersion {
                    id: pattern.id().clone(),
                    version: pattern.version(),
                });
            }
            let id = pattern.id().clone();
            self.inner.register(pattern)?;
            self.registered_order.push(id);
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

    #[test]
    fn registers_all_four_patterns_sorted_and_rejects_duplicate_registration() {
        let mut catalog = RecordingCatalog::new(None);
        assert_eq!(register_builtin_sdlc_patterns(&mut catalog), Ok(()));
        assert_eq!(catalog.inner.len(), 4);

        let expected_ids: Vec<&str> = [
            "core/sdlc-full-pipeline",
            "core/sdlc-implement-gate",
            "core/sdlc-integrate",
            "core/sdlc-review-fixup",
        ]
        .into_iter()
        .collect();
        let observed_order: Vec<&str> =
            catalog.registered_order.iter().map(PatternId::as_str).collect();
        assert_eq!(observed_order, expected_ids);
        let listed = catalog.list_ids();
        let listed_strs: Vec<&str> = listed.iter().map(PatternId::as_str).collect();
        assert_eq!(listed_strs, expected_ids);

        for pattern in builtin_sdlc_patterns() {
            assert_eq!(catalog.latest(pattern.id()), Some(&pattern));
            assert_eq!(catalog.get(pattern.id(), pattern.version()), Some(&pattern));
        }

        let expected_dup =
            PatternId::try_new("core/sdlc-full-pipeline".to_owned()).ok().map(|id| {
                CatalogError::DuplicateVersion { id, version: PatternVersion::const_new::<1>() }
            });
        assert_eq!(register_builtin_sdlc_patterns(&mut catalog).err(), expected_dup);
        assert!(catalog.register(sdlc_integrate_pattern()).is_err());
        assert_eq!(catalog.registered_order.len(), 4);
    }

    #[test]
    fn preflights_all_patterns_before_mutating_catalog_and_propagates_register_errors() {
        let mut catalog = InMemoryPatternCatalog::new();
        let integrate = sdlc_integrate_pattern();
        assert_eq!(catalog.register(integrate.clone()), Ok(()));
        assert_eq!(catalog.len(), 1);

        let err = register_builtin_sdlc_patterns(&mut catalog);
        assert_eq!(
            err,
            Err(CatalogError::DuplicateVersion {
                id: integrate.id().clone(),
                version: integrate.version(),
            })
        );
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog.list_ids(), alloc::vec![integrate.id().clone()]);

        let mut rejecting = RecordingCatalog::new(Some(1));
        let prop_err = register_builtin_sdlc_patterns(&mut rejecting);
        assert_eq!(
            prop_err,
            Err(CatalogError::DuplicateVersion {
                id: sdlc_implement_and_gate_pattern().id().clone(),
                version: PatternVersion::const_new::<1>(),
            })
        );
        // Default register_batch does not roll back entries committed before a mid-batch error.
        assert_eq!(rejecting.inner.len(), 1);
        assert_eq!(
            rejecting.registered_order,
            alloc::vec![sdlc_full_pipeline_pattern().id().clone()]
        );
    }

    #[test]
    fn delegates_directly_to_register_batch_without_calling_register() {
        let expected: Vec<PatternId> =
            builtin_sdlc_patterns().into_iter().map(|pat| pat.id().clone()).collect();
        let mut catalog = BatchOnlyCatalog::new();

        assert_eq!(register_builtin_sdlc_patterns(&mut catalog), Ok(()));
        assert_eq!(catalog.direct_register_calls, 0);
        assert_eq!(catalog.batches, alloc::vec![expected.clone()]);
        assert_eq!(catalog.list_ids(), expected);
        for pat in builtin_sdlc_patterns() {
            assert_eq!(catalog.get(pat.id(), pat.version()), Some(&pat));
            assert_eq!(catalog.latest(pat.id()), Some(&pat));
        }

        assert_eq!(
            register_builtin_sdlc_patterns(&mut catalog),
            Err(CatalogError::DuplicateVersion {
                id: sdlc_full_pipeline_pattern().id().clone(),
                version: PatternVersion::const_new::<1>(),
            })
        );
        assert_eq!(catalog.direct_register_calls, 0);
        assert_eq!(catalog.batches.len(), 2);

        assert!(catalog.register(sdlc_integrate_pattern()).is_err());
        assert_eq!(catalog.direct_register_calls, 1);
    }
}
