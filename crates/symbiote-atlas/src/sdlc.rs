//! Built-in deterministic SDLC `WorkflowNet` `Pattern` constructors and catalog seeding.

use alloc::borrow::ToOwned;
use alloc::vec;
use alloc::vec::Vec;

use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
};

use crate::action::{CapabilityClass, NativeOperation, StepLabel, WorkflowAction};
use crate::catalog::{CatalogError, PatternCatalog};
use crate::combinators::sequence;
use crate::id::{PatternId, PatternVersion};
use crate::pattern::Pattern;

/// Guard selecting the clean review outcome in [`sdlc_review_and_fixup_pattern`].
pub const GUARD_REVIEW_CLEAN: GuardTag = GuardTag::const_new::<1>();

/// Guard selecting the review-findings remediation outcome in [`sdlc_review_and_fixup_pattern`].
pub const GUARD_REVIEW_FINDINGS: GuardTag = GuardTag::const_new::<2>();

/// Guard selecting direct integration after review approval in [`sdlc_full_pipeline_pattern`].
pub const GUARD_PIPELINE_APPROVED: GuardTag = GuardTag::const_new::<1>();

/// Guard selecting revision before integration in [`sdlc_full_pipeline_pattern`].
pub const GUARD_PIPELINE_REVISE: GuardTag = GuardTag::const_new::<2>();

#[expect(
    clippy::expect_used,
    reason = "built-in SDLC PatternId literals satisfy PatternId bounds and are tested exhaustively"
)]
fn builtin_pattern_id(raw: &'static str) -> PatternId {
    PatternId::try_new(raw.to_owned()).expect("built-in SDLC PatternId literal must be valid")
}

#[expect(
    clippy::expect_used,
    reason = "built-in SDLC StepLabel literals satisfy StepLabel bounds and are tested exhaustively"
)]
fn builtin_label(raw: &'static str) -> StepLabel {
    StepLabel::try_new(raw.to_owned()).expect("built-in SDLC StepLabel literal must be valid")
}

fn native_action(label: &'static str, operation: NativeOperation) -> WorkflowAction {
    WorkflowAction::native(builtin_label(label), operation)
}

fn llm_action(label: &'static str, capability: CapabilityClass) -> WorkflowAction {
    WorkflowAction::llm(builtin_label(label), capability)
}

#[expect(
    clippy::expect_used,
    reason = "built-in SDLC sequence topologies satisfy symbiote-petri bounds and are tested exhaustively"
)]
fn builtin_sequence(steps: Vec<WorkflowAction>) -> WorkflowNet<WorkflowAction> {
    sequence(steps).expect("built-in SDLC sequence must satisfy WorkflowNet bounds")
}

#[expect(
    clippy::expect_used,
    reason = "built-in SDLC atomic transitions satisfy port bounds and are tested exhaustively"
)]
fn builtin_atomic(
    id: TransitionId,
    inputs: Vec<InputPort>,
    outputs: Vec<PlaceId>,
    action: WorkflowAction,
) -> Transition<WorkflowAction> {
    Transition::try_atomic(id, inputs, outputs, action)
        .expect("built-in SDLC atomic transition must satisfy port bounds")
}

#[expect(
    clippy::expect_used,
    reason = "built-in SDLC composite transitions satisfy port and depth bounds and are tested exhaustively"
)]
fn builtin_composite(
    id: TransitionId,
    inputs: Vec<InputPort>,
    outputs: Vec<PlaceId>,
    child: WorkflowNet<WorkflowAction>,
) -> Transition<WorkflowAction> {
    Transition::try_composite(id, inputs, outputs, child)
        .expect("built-in SDLC composite transition must satisfy port and depth bounds")
}

#[expect(
    clippy::expect_used,
    reason = "built-in SDLC WorkflowNets satisfy ConflictsResolved and reachability and are tested exhaustively"
)]
fn builtin_workflow(
    places: Vec<PlaceId>,
    transitions: Vec<Transition<WorkflowAction>>,
    entry: PlaceId,
    exit: PlaceId,
) -> WorkflowNet<WorkflowAction> {
    let net = PetriNet::try_new(places, transitions)
        .expect("built-in SDLC PetriNet must satisfy structural bounds");
    WorkflowNet::try_new(net, entry, exit, Vec::new())
        .expect("built-in SDLC WorkflowNet must satisfy endpoint and reachability invariants")
}

/// Build the `core/sdlc-implement-gate` (version `1`) `Pattern`.
///
/// Chains five zero-token native transitions around one `Implement` LLM
/// `Transition`: `WorktreeSetup -> Implement -> FormatCheck -> LintCheck ->
/// UnitTestGate -> VerifyGate`.
#[must_use]
pub fn sdlc_implement_and_gate_pattern() -> Pattern<WorkflowAction, GuardTag> {
    let workflow = builtin_sequence(vec![
        native_action("worktree-setup", NativeOperation::WorktreeSetup),
        llm_action("implement", CapabilityClass::Implement),
        native_action("format-check", NativeOperation::FormatCheck),
        native_action("lint-check", NativeOperation::LintCheck),
        native_action("unit-test-gate", NativeOperation::UnitTestGate),
        native_action("verify-gate", NativeOperation::VerifyGate),
    ]);
    Pattern::new(
        builtin_pattern_id("core/sdlc-implement-gate"),
        PatternVersion::const_new::<1>(),
        workflow,
    )
}

/// Build the `core/sdlc-review-fixup` (version `1`) `Pattern`.
///
/// Runs `CodeReview` (`CapabilityClass::Review`) into a conflict-resolved
/// decision `Place`:
/// - [`GUARD_REVIEW_CLEAN`] routes directly to `PlanStatusRecord` (native).
/// - [`GUARD_REVIEW_FINDINGS`] routes through `Fixup` (`CapabilityClass::Fixup`),
///   `VerifyGate` (native), and `PlanStatusRecord` (native).
#[must_use]
pub fn sdlc_review_and_fixup_pattern() -> Pattern<WorkflowAction, GuardTag> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();

    let review = builtin_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        llm_action("code-review", CapabilityClass::Review),
    );
    let clean_record = builtin_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, Some(GUARD_REVIEW_CLEAN))],
        vec![p5],
        native_action("plan-status-record-clean", NativeOperation::PlanStatusRecord),
    );
    let fixup = builtin_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p2, Some(GUARD_REVIEW_FINDINGS))],
        vec![p3],
        llm_action("fixup", CapabilityClass::Fixup),
    );
    let verify = builtin_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p3, None)],
        vec![p4],
        native_action("verify-gate", NativeOperation::VerifyGate),
    );
    let findings_record = builtin_atomic(
        TransitionId::const_new::<5>(),
        vec![InputPort::dependency(p4, None)],
        vec![p5],
        native_action("plan-status-record-fixup", NativeOperation::PlanStatusRecord),
    );

    let workflow = builtin_workflow(
        vec![p1, p2, p3, p4, p5],
        vec![review, clean_record, fixup, verify, findings_record],
        p1,
        p5,
    );
    Pattern::new(
        builtin_pattern_id("core/sdlc-review-fixup"),
        PatternVersion::const_new::<1>(),
        workflow,
    )
}

/// Build the pure zero-token `core/sdlc-integrate` (version `1`) `Pattern`.
///
/// Chains three deterministic native transitions (`VerusGate ->
/// RebaseAndIntegrate -> PlanStatusRecord`) with zero LLM transitions and a
/// verified zero maximum LLM token budget.
#[must_use]
pub fn sdlc_integrate_pattern() -> Pattern<WorkflowAction, GuardTag> {
    let workflow = builtin_sequence(vec![
        native_action("verus-gate", NativeOperation::VerusGate),
        native_action("rebase-and-integrate", NativeOperation::RebaseAndIntegrate),
        native_action("plan-status-record", NativeOperation::PlanStatusRecord),
    ]);
    Pattern::new(
        builtin_pattern_id("core/sdlc-integrate"),
        PatternVersion::const_new::<1>(),
        workflow,
    )
}

/// Build the composed `core/sdlc-full-pipeline` (version `1`) `Pattern`.
///
/// Wires `WorktreeSetup` (native) -> `Implement` (LLM) -> `VerifyGate` (native)
/// -> `CodeReview` (LLM) into a conflict-resolved guarded branch:
/// - [`GUARD_PIPELINE_APPROVED`] runs `RebaseAndIntegrate` (native).
/// - [`GUARD_PIPELINE_REVISE`] invokes a nested `Composite` `WorkflowNet`
///   (`Fixup` (LLM) -> `VerifyGate` (native) -> `RebaseAndIntegrate` (native)).
///
/// Both branches join into `PlanStatusRecord` (native) -> `exit`, giving six
/// native atomic transitions and three LLM transitions overall.
#[must_use]
pub fn sdlc_full_pipeline_pattern() -> Pattern<WorkflowAction, GuardTag> {
    let p1 = PlaceId::const_new::<1>();
    let p2 = PlaceId::const_new::<2>();
    let p3 = PlaceId::const_new::<3>();
    let p4 = PlaceId::const_new::<4>();
    let p5 = PlaceId::const_new::<5>();
    let p6 = PlaceId::const_new::<6>();
    let p7 = PlaceId::const_new::<7>();

    let revise_child = builtin_sequence(vec![
        llm_action("fixup", CapabilityClass::Fixup),
        native_action("verify-gate-fixup", NativeOperation::VerifyGate),
        native_action("rebase-and-integrate-fixup", NativeOperation::RebaseAndIntegrate),
    ]);

    let t1 = builtin_atomic(
        TransitionId::const_new::<1>(),
        vec![InputPort::dependency(p1, None)],
        vec![p2],
        native_action("worktree-setup", NativeOperation::WorktreeSetup),
    );
    let t2 = builtin_atomic(
        TransitionId::const_new::<2>(),
        vec![InputPort::dependency(p2, None)],
        vec![p3],
        llm_action("implement", CapabilityClass::Implement),
    );
    let t3 = builtin_atomic(
        TransitionId::const_new::<3>(),
        vec![InputPort::dependency(p3, None)],
        vec![p4],
        native_action("verify-gate", NativeOperation::VerifyGate),
    );
    let t4 = builtin_atomic(
        TransitionId::const_new::<4>(),
        vec![InputPort::dependency(p4, None)],
        vec![p5],
        llm_action("code-review", CapabilityClass::Review),
    );
    let t5 = builtin_atomic(
        TransitionId::const_new::<5>(),
        vec![InputPort::dependency(p5, Some(GUARD_PIPELINE_APPROVED))],
        vec![p6],
        native_action("rebase-and-integrate", NativeOperation::RebaseAndIntegrate),
    );
    let t6 = builtin_composite(
        TransitionId::const_new::<6>(),
        vec![InputPort::dependency(p5, Some(GUARD_PIPELINE_REVISE))],
        vec![p6],
        revise_child,
    );
    let t7 = builtin_atomic(
        TransitionId::const_new::<7>(),
        vec![InputPort::dependency(p6, None)],
        vec![p7],
        native_action("plan-status-record", NativeOperation::PlanStatusRecord),
    );

    let workflow = builtin_workflow(
        vec![p1, p2, p3, p4, p5, p6, p7],
        vec![t1, t2, t3, t4, t5, t6, t7],
        p1,
        p7,
    );
    Pattern::new(
        builtin_pattern_id("core/sdlc-full-pipeline"),
        PatternVersion::const_new::<1>(),
        workflow,
    )
}

/// Return all four built-in SDLC `Pattern` entries in deterministic sorted `PatternId` order.
#[must_use]
pub fn builtin_sdlc_patterns() -> [Pattern<WorkflowAction, GuardTag>; 4] {
    [
        sdlc_full_pipeline_pattern(),
        sdlc_implement_and_gate_pattern(),
        sdlc_integrate_pattern(),
        sdlc_review_and_fixup_pattern(),
    ]
}

/// Register all four built-in SDLC `Pattern` entries deterministically in `catalog`.
///
/// Preflights all four built-in `(PatternId, PatternVersion)` pairs before
/// inserting so a duplicate collision leaves `catalog` unchanged.
///
/// # Errors
///
/// Returns [`CatalogError::DuplicateVersion`] if any built-in `(PatternId, PatternVersion)`
/// is already registered in `catalog`.
pub fn register_builtin_sdlc_patterns(
    catalog: &mut impl PatternCatalog<WorkflowAction, GuardTag>,
) -> Result<(), CatalogError> {
    let patterns = builtin_sdlc_patterns();
    for pattern in &patterns {
        if catalog.get(pattern.id(), pattern.version()).is_some() {
            return Err(CatalogError::DuplicateVersion {
                id: pattern.id().clone(),
                version: pattern.version(),
            });
        }
    }
    for pattern in patterns {
        catalog.register(pattern)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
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
            .zip(make(
                ProviderFamily::CodexCli,
                "gpt-5.4-codex",
                TokenBudget::const_new::<128_000>(),
            ))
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
                .fire(
                    &wf.initial_marking(clean_tok),
                    TransitionId::const_new::<1>(),
                    &[0],
                    &clean_tok,
                )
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
        use crate::action::{CapabilityClass, NativeOperation};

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

            let child_wf = wf.net().transition(TransitionId::const_new::<6>()).and_then(|tr| {
                match tr.body() {
                    TransitionBody::Composite(child) => Some(child.as_ref()),
                    TransitionBody::Atomic(_) => None,
                }
            });
            assert!(child_wf.is_some());
            if let Some(child) = child_wf {
                let child_labels: Vec<&str> = child
                    .net()
                    .transitions()
                    .iter()
                    .filter_map(|tr| match tr.body() {
                        TransitionBody::Atomic(action) => Some(action.label().as_str()),
                        TransitionBody::Composite(_) => None,
                    })
                    .collect();
                assert_eq!(
                    child_labels,
                    alloc::vec!["fixup", "verify-gate-fixup", "rebase-and-integrate-fixup"]
                );
                assert!(matches!(
                    child.net().transitions()[0].body(),
                    TransitionBody::Atomic(a)
                        if a.as_llm().is_some_and(|l| *l.capability() == CapabilityClass::Fixup)
                ));
                assert!(matches!(
                    child.net().transitions()[1].body(),
                    TransitionBody::Atomic(a)
                        if a.as_native().is_some_and(|n| *n.operation() == NativeOperation::VerifyGate)
                ));
                assert!(matches!(
                    child.net().transitions()[2].body(),
                    TransitionBody::Atomic(a)
                        if a.as_native().is_some_and(|n| *n.operation() == NativeOperation::RebaseAndIntegrate)
                ));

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
                        child
                            .fire(r.marking(), TransitionId::const_new::<2>(), &[0], &child_tok)
                            .ok()
                    })
                    .and_then(|r| {
                        child
                            .fire(r.marking(), TransitionId::const_new::<3>(), &[0], &child_tok)
                            .ok()
                    });
                assert_eq!(child_done.map(|r| r.marking().count_at(child.exit())), Some(1));
            }
        }
    }

    mod register_builtin_sdlc_patterns {
        use super::*;
        use crate::action::WorkflowAction;
        use crate::pattern::Pattern;
        use symbiote_petri::GuardTag;

        struct RejectingCatalog {
            fail_on: usize,
            calls: usize,
        }

        impl PatternCatalog<WorkflowAction, GuardTag> for RejectingCatalog {
            fn register(
                &mut self,
                pattern: Pattern<WorkflowAction, GuardTag>,
            ) -> Result<(), CatalogError> {
                let idx = self.calls;
                self.calls += 1;
                if idx == self.fail_on {
                    return Err(CatalogError::DuplicateVersion {
                        id: pattern.id().clone(),
                        version: pattern.version(),
                    });
                }
                Ok(())
            }

            fn get(
                &self,
                _id: &PatternId,
                _version: PatternVersion,
            ) -> Option<&Pattern<WorkflowAction, GuardTag>> {
                None
            }

            fn latest(&self, _id: &PatternId) -> Option<&Pattern<WorkflowAction, GuardTag>> {
                None
            }

            fn list_ids(&self) -> Vec<PatternId> {
                Vec::new()
            }
        }

        struct RecordingCatalog {
            inner: InMemoryPatternCatalog<WorkflowAction, GuardTag>,
            registered_order: Vec<PatternId>,
        }

        impl RecordingCatalog {
            const fn new() -> Self {
                Self { inner: InMemoryPatternCatalog::new(), registered_order: Vec::new() }
            }
        }

        impl PatternCatalog<WorkflowAction, GuardTag> for RecordingCatalog {
            fn register(
                &mut self,
                pattern: Pattern<WorkflowAction, GuardTag>,
            ) -> Result<(), CatalogError> {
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
            let mut catalog = RecordingCatalog::new();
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

            let mut rejecting = RejectingCatalog { fail_on: 1, calls: 0 };
            let prop_err = register_builtin_sdlc_patterns(&mut rejecting);
            assert_eq!(
                prop_err,
                Err(CatalogError::DuplicateVersion {
                    id: sdlc_implement_and_gate_pattern().id().clone(),
                    version: PatternVersion::const_new::<1>(),
                })
            );
        }
    }
}

#[cfg(test)]
mod proptests {
    use alloc::borrow::ToOwned;

    use proptest::prelude::*;

    use super::{builtin_sdlc_patterns, sdlc_integrate_pattern};
    use crate::action::{MAX_TOKEN_BUDGET, ModelName, ProviderFamily, TokenBudget};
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
                    for pattern in builtin_sdlc_patterns() {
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
}
