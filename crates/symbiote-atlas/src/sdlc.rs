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
/// Delegates to [`PatternCatalog::register_batch`] with [`builtin_sdlc_patterns`]
/// in sorted `PatternId` order. Duplicate collisions detected during preflight
/// leave `catalog` unchanged, and catalogs that implement transactional
/// [`PatternCatalog::register_batch`] (such as
/// [`InMemoryPatternCatalog`](crate::catalog::InMemoryPatternCatalog)) provide
/// all-or-nothing atomicity. Custom catalogs using the default `register_batch`
/// implementation cannot roll back earlier entries if [`PatternCatalog::register`]
/// fails mid-batch.
///
/// # Errors
///
/// Returns [`CatalogError::DuplicateVersion`] if any built-in `(PatternId, PatternVersion)`
/// is already registered in `catalog`, or propagates any error returned by
/// [`PatternCatalog::register_batch`].
pub fn register_builtin_sdlc_patterns(
    catalog: &mut impl PatternCatalog<WorkflowAction, GuardTag>,
) -> Result<(), CatalogError> {
    catalog.register_batch(builtin_sdlc_patterns())
}

#[cfg(test)]
#[path = "../tests/unit/sdlc_test_support.rs"]
mod test_support;

#[cfg(test)]
#[path = "../tests/unit/sdlc.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/sdlc.rs"]
mod proptests;
