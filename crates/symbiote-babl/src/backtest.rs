//! Pure Sans-I/O historical backtest, maintenance footprint, and sandboxed
//! autofix burn-down policy domain types for `symbiote-babl`.

use alloc::format;
use alloc::string::String;

use symbiote_event_log::EventId;
use symbiote_kernel::PathText;

use crate::domain::{
    ClaimStatus, GitOid, PreventionLayer, RuleId, SignalSource, SignalSummary, WorkStratum,
};
use crate::engine::effective_claim_status;
use crate::event::{
    AffectedCrates, CausalParents, LinkedTags, ObservationPayload, ReproWitness, SignalBody,
    SignalEvent,
};
use crate::log::SignalLog;
use crate::proofs::{
    check_backtest_verdict, check_burndown_gate, check_candidate_signal_source,
    check_candidate_target_layer, verified_backtest_verdict, verified_candidate_signal_source,
    verified_candidate_target_layer,
};

verin::verus! {
    /// Maximum line count accepted for a candidate detector specification (`100_000`).
    pub const MAX_FOOTPRINT_LINES: u32 = 100_000;

    /// Maximum byte size accepted for a candidate detector specification (`4 MiB`).
    pub const MAX_FOOTPRINT_BYTES: u32 = 4_194_304;

    /// Maximum measured single-side backtest execution duration in milliseconds (`24 h`).
    pub const MAX_FOOTPRINT_RUNTIME_MS: u32 = 86_400_000;

    /// Maximum additional external dependencies tracked by [`MaintenanceFootprint`] (`256`).
    pub const MAX_FOOTPRINT_DEPS: u16 = 256;
}

/// Closed four-variant classification naming the detector mechanism evaluated by a
/// historical backtest.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CandidateDetectorKind {
    /// Clippy lint configuration or workspace `clippy.toml` candidate.
    #[verin(wire = "clippy_config")]
    ClippyConfig,
    /// Exploratory or structural `ast-grep` rule candidate.
    #[verin(wire = "ast_grep_rule")]
    AstGrepRule,
    /// Native Rust `cargo xtask verify` structural check candidate.
    #[verin(wire = "xtask_verify_check")]
    XtaskVerifyCheck,
    /// Constructive property-test or DST generator improvement candidate.
    #[verin(wire = "generator_improvement")]
    GeneratorImprovement,
}

/// Closed two-variant classification naming the automated rewrite tool invoked during
/// opt-in sandboxed burn-down.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AutofixToolKind {
    /// Automated lint rewrite via `cargo clippy --fix`.
    #[verin(wire = "clippy_fix")]
    ClippyFix,
    /// Automated structural rewrite via `ast-grep --rewrite`.
    #[verin(wire = "ast_grep_rewrite")]
    AstGrepRewrite,
}

/// Closed three-state opt-in policy controlling whether a ratified rule triggers
/// tracked plan queueing or an isolated draft-branch autofix without mutating `main`.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BurndownMode {
    /// Opt-out default: performs zero repository or plan mutation.
    #[default]
    #[verin(wire = "disabled")]
    Disabled,
    /// Queue a tracked follow-up task in `plan.yaml` via `dag-chart`.
    #[verin(wire = "queue_plan_task")]
    QueuePlanTask,
    /// Apply ratified autofix inside an isolated temporary draft-branch worktree.
    #[verin(wire = "draft_branch")]
    DraftBranch,
}

/// Closed three-state outcome classifying a pre-fix and post-fix historical backtest.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BacktestVerdict {
    /// Caught the defect at `<fix-commit>~1` with zero false positives at `<fix-commit>`.
    #[verin(wire = "clean_catch")]
    CleanCatch,
    /// Failed to catch the defect at `<fix-commit>~1`.
    #[verin(wire = "missed_pre_fix")]
    MissedPreFix,
    /// Caught the pre-fix defect, but emitted one or more false positives at `<fix-commit>`.
    #[verin(wire = "post_fix_false_positive")]
    PostFixFalsePositive,
}

/// Closed three-state safety classification for a burn-down draft branch name.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DraftBranchSafety {
    /// Safe non-protected local Git branch name suitable for an isolated draft worktree.
    #[verin(wire = "safe_draft")]
    SafeDraft,
    /// Protected base branch (`main`, `master`, `HEAD`, or remote-tracking equivalent).
    #[verin(wire = "protected_branch")]
    ProtectedBranch,
    /// Missing, empty, option-injected, traversal-containing, or malformed Git ref name.
    #[verin(wire = "invalid_ref")]
    InvalidRef,
}

/// Closed four-state fail-closed authorization verdict gating sandboxed burn-down.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BurndownGateStatus {
    /// Burn-down mode is `Disabled`; zero repository or plan mutation is permitted.
    #[verin(wire = "disabled")]
    Disabled,
    /// Rule is ratified (`ClaimStatus::Accepted`) and target safety checks passed.
    #[verin(wire = "permitted")]
    Permitted,
    /// Rule is not currently ratified (`ClaimStatus::Accepted`) in the causal `SignalLog`.
    #[verin(wire = "unratified_rule")]
    UnratifiedRule,
    /// `DraftBranch` targeted a protected branch or an invalid Git branch name.
    #[verin(wire = "protected_branch_forbidden")]
    ProtectedBranchForbidden,
}

/// Role for [`CandidateSpec`].
pub enum CandidateSpecification {}

/// Bounded single-line candidate detector specification, such as a pattern or the path of a rule file (`1..=4096` safe single-line UTF-8 bytes).
pub type CandidateSpec = PathText<CandidateSpecification, 4096>;

/// Bounded line count of a candidate detector specification (`0..=100_000`).
#[verin::domain(0..=100_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FootprintLines(u32);

/// Bounded byte size of a candidate detector specification (`0..=4_194_304`).
#[verin::domain(0..=4_194_304)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FootprintBytes(u32);

/// Bounded measured execution duration in milliseconds (`0..=86_400_000`).
#[verin::domain(0..=86_400_000)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FootprintRuntimeMs(u32);

/// Bounded count of external dependencies introduced by a candidate detector (`0..=256`).
#[verin::domain(0..=256)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FootprintDepsCount(u16);

verin::verus! {
    impl CandidateDetectorKind {
        /// Return the [`PreventionLayer`] targeted by this candidate detector kind.
        #[must_use]
        pub const fn target_prevention_layer(self) -> (res: PreventionLayer)
            ensures
                res == crate::proofs::spec_candidate_target_layer(self),
        {
            verified_candidate_target_layer(self)
        }

        /// Return the automated [`SignalSource`] used when logging a backtest of this kind.
        #[must_use]
        pub const fn signal_source(self) -> (res: SignalSource)
            ensures
                res == crate::proofs::spec_candidate_signal_source(self),
                res.spec_is_automated(),
        {
            verified_candidate_signal_source(self)
        }

        /// Return the default external dependency count for this detector kind
        /// (`1` for external `ast-grep`, `0` for native Rust/Cargo mechanisms).
        #[must_use]
        pub const fn default_external_dependencies(self) -> (res: FootprintDepsCount)
            ensures
                (self == Self::AstGrepRule) ==> res@ == 1u16,
                (self != Self::AstGrepRule) ==> res@ == 0u16,
        {
            match self {
                Self::AstGrepRule => FootprintDepsCount::const_new::<1>(),
                Self::ClippyConfig
                | Self::XtaskVerifyCheck
                | Self::GeneratorImprovement => FootprintDepsCount::const_new::<0>(),
            }
        }
    }

    impl BurndownMode {
        /// Spec predicate identifying modes that trigger workspace or plan mutation.
        pub open spec fn spec_mutates_workspace_or_plan(self) -> bool {
            !matches!(self, Self::Disabled)
        }

        /// Return `true` iff this mode triggers workspace or plan mutation when permitted.
        #[must_use]
        pub const fn mutates_workspace_or_plan(self) -> (res: bool)
            ensures
                res == self.spec_mutates_workspace_or_plan(),
                res <==> (self != Self::Disabled),
        {
            !matches!(self, Self::Disabled)
        }
    }

    impl BacktestVerdict {
        /// Spec predicate identifying a clean historical backtest catch.
        pub open spec fn spec_is_clean_catch(self) -> bool {
            matches!(self, Self::CleanCatch)
        }

        /// Return `true` iff this verdict represents a clean pre-fix catch with zero
        /// post-fix false positives.
        #[must_use]
        pub const fn is_clean_catch(self) -> (res: bool)
            ensures
                res == self.spec_is_clean_catch(),
                res <==> (self == Self::CleanCatch),
        {
            matches!(self, Self::CleanCatch)
        }

        /// Classify a historical backtest observation into its [`BacktestVerdict`].
        #[must_use]
        pub const fn classify(
            pre_fix_caught: bool,
            post_fix_false_positives: u32,
        ) -> (res: Self)
            ensures
                res == crate::proofs::spec_backtest_verdict(
                    pre_fix_caught,
                    post_fix_false_positives,
                ),
                res.spec_is_clean_catch()
                    <==> crate::proofs::spec_clean_backtest_catch(
                        pre_fix_caught,
                        post_fix_false_positives,
                    ),
        {
            verified_backtest_verdict(pre_fix_caught, post_fix_false_positives)
        }
    }

    impl DraftBranchSafety {
        /// Spec predicate identifying a safe non-protected draft branch name.
        pub open spec fn spec_is_safe_draft(self) -> bool {
            matches!(self, Self::SafeDraft)
        }

        /// Return `true` iff this draft branch classification is safe for isolated worktrees.
        #[must_use]
        pub const fn is_safe_draft(self) -> (res: bool)
            ensures
                res == self.spec_is_safe_draft(),
                res <==> (self == Self::SafeDraft),
        {
            matches!(self, Self::SafeDraft)
        }
    }

    impl BurndownGateStatus {
        /// Spec predicate identifying an authorized sandboxed burn-down decision.
        pub open spec fn spec_permits_execution(self) -> bool {
            matches!(self, Self::Permitted)
        }

        /// Return `true` iff sandboxed burn-down execution is authorized.
        #[must_use]
        pub const fn permits_execution(self) -> (res: bool)
            ensures
                res == self.spec_permits_execution(),
                res <==> (self == Self::Permitted),
        {
            matches!(self, Self::Permitted)
        }
    }

    impl FootprintLines {
        /// Return the underlying line count (`0..=100_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out <= MAX_FOOTPRINT_LINES,
        {
            *self.as_inner()
        }
    }

    impl FootprintBytes {
        /// Return the underlying byte size (`0..=4_194_304`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out <= MAX_FOOTPRINT_BYTES,
        {
            *self.as_inner()
        }
    }

    impl FootprintRuntimeMs {
        /// Return the underlying duration in milliseconds (`0..=86_400_000`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                out <= MAX_FOOTPRINT_RUNTIME_MS,
        {
            *self.as_inner()
        }

        /// Return the underlying duration in milliseconds widened to `u64`.
        #[inline]
        #[must_use]
        pub const fn as_u64(self) -> (out: u64)
            ensures
                out == self@ as u64,
                out <= MAX_FOOTPRINT_RUNTIME_MS as u64,
        {
            self.as_u32() as u64
        }
    }

    impl FootprintDepsCount {
        /// Return the underlying external dependency count (`0..=256`).
        #[inline]
        #[must_use]
        pub const fn as_u16(self) -> (out: u16)
            ensures
                out == self@,
                out <= MAX_FOOTPRINT_DEPS,
        {
            *self.as_inner()
        }
    }
}

verin::verus! {
    /// Bounded metric summary quantifying a candidate detector's ongoing maintenance cost.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct MaintenanceFootprint {
        /// Number of lines in the candidate detector configuration or rule specification.
        pub spec_lines: FootprintLines,
        /// Size in UTF-8 bytes of the candidate detector configuration or rule specification.
        pub spec_bytes: FootprintBytes,
        /// Measured execution duration in milliseconds against `<fix-commit>~1`.
        pub pre_fix_runtime_ms: FootprintRuntimeMs,
        /// Measured execution duration in milliseconds against `<fix-commit>`.
        pub post_fix_runtime_ms: FootprintRuntimeMs,
        /// Additional external dependency count introduced by this candidate.
        pub external_dependencies: FootprintDepsCount,
    }

    impl MaintenanceFootprint {
        /// Return combined pre-fix and post-fix execution runtime in milliseconds
        /// (`<= 172_800_000`).
        #[inline]
        #[must_use]
        pub const fn total_runtime_ms(&self) -> (out: u64)
            ensures
                out == self.pre_fix_runtime_ms@ as u64 + self.post_fix_runtime_ms@ as u64,
                out <= 172_800_000u64,
        {
            self.pre_fix_runtime_ms.as_u64() + self.post_fix_runtime_ms.as_u64()
        }
    }
}

#[cfg(feature = "serde")]
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MaintenanceFootprintWireDto {
    spec_lines: FootprintLines,
    spec_bytes: FootprintBytes,
    pre_fix_runtime_ms: FootprintRuntimeMs,
    post_fix_runtime_ms: FootprintRuntimeMs,
    external_dependencies: FootprintDepsCount,
}

#[cfg(feature = "serde")]
impl serde::Serialize for MaintenanceFootprint {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        MaintenanceFootprintWireDto {
            spec_lines: self.spec_lines,
            spec_bytes: self.spec_bytes,
            pre_fix_runtime_ms: self.pre_fix_runtime_ms,
            post_fix_runtime_ms: self.post_fix_runtime_ms,
            external_dependencies: self.external_dependencies,
        }
        .serialize(serializer)
    }
}

#[cfg(feature = "serde")]
impl<'de> serde::Deserialize<'de> for MaintenanceFootprint {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let dto = MaintenanceFootprintWireDto::deserialize(deserializer)?;
        Ok(Self {
            spec_lines: dto.spec_lines,
            spec_bytes: dto.spec_bytes,
            pre_fix_runtime_ms: dto.pre_fix_runtime_ms,
            post_fix_runtime_ms: dto.post_fix_runtime_ms,
            external_dependencies: dto.external_dependencies,
        })
    }
}

/// Classify a candidate draft branch name fail-closed against protected base branches
/// (`main`, `master`, `HEAD`, and remote-tracking equivalents) and malformed Git refs.
#[must_use]
pub fn classify_draft_branch_name(raw: &str) -> DraftBranchSafety {
    let trimmed = raw.trim_ascii();
    let invalid_shape = trimmed.is_empty()
        || trimmed.len() > 256
        || trimmed.starts_with('-')
        || trimmed.starts_with('/')
        || trimmed.ends_with('/')
        || trimmed.ends_with('.')
        || trimmed.contains("..")
        || trimmed.contains("//")
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'));
    if invalid_shape {
        return DraftBranchSafety::InvalidRef;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "main"
            | "master"
            | "head"
            | "refs/heads/main"
            | "refs/heads/master"
            | "origin/main"
            | "origin/master"
    ) {
        DraftBranchSafety::ProtectedBranch
    } else {
        DraftBranchSafety::SafeDraft
    }
}

/// Resolve the latest admitted [`SignalBody::Proposal`] matching `rule_id` in `log`
/// together with its current effective [`ClaimStatus`].
///
/// Returns `None` if no proposal for `rule_id` exists in `log`.
#[must_use]
pub fn latest_rule_proposal(log: &SignalLog, rule_id: &RuleId) -> Option<(EventId, ClaimStatus)> {
    let mut latest_proposal_id: Option<EventId> = None;
    for accepted in log.accepted() {
        if let SignalBody::Proposal(prop) = accepted.payload().body()
            && prop.rule_id() == rule_id
        {
            latest_proposal_id = Some(accepted.id());
        }
    }
    latest_proposal_id.and_then(|id| effective_claim_status(log, id).map(|status| (id, status)))
}

/// Resolve the current effective [`ClaimStatus`] for `rule_id` from the latest
/// admitted [`SignalBody::Proposal`] matching `rule_id` in `log`.
///
/// Returns `None` if no proposal for `rule_id` exists in `log`.
#[must_use]
pub fn effective_rule_status(log: &SignalLog, rule_id: &RuleId) -> Option<ClaimStatus> {
    latest_rule_proposal(log, rule_id).map(|(_, status)| status)
}

/// Evaluate the Verus-verified sandboxed burn-down authorization gate for `rule_id`
/// against `log`, `mode`, and optional `draft_branch`.
#[must_use]
pub fn evaluate_burndown_gate(
    log: &SignalLog,
    rule_id: &RuleId,
    mode: BurndownMode,
    draft_branch: Option<&str>,
) -> BurndownGateStatus {
    let rule_status = effective_rule_status(log, rule_id);
    let branch_safety =
        draft_branch.map_or(DraftBranchSafety::InvalidRef, classify_draft_branch_name);
    check_burndown_gate(mode, rule_status, branch_safety)
}

/// Parameters for constructing a validated `ToolCandidateBacktested` [`SignalEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BacktestEventParams {
    /// Fix commit OID whose `<fix-commit>~1` parent and `<fix-commit>` tip were backtested.
    pub fix_commit: GitOid,
    /// Detector mechanism evaluated.
    pub detector_kind: CandidateDetectorKind,
    /// Candidate rule identifier recorded in the witness and summary.
    pub rule_id: RuleId,
    /// Governing [`WorkStratum`] for this candidate rule.
    pub stratum: WorkStratum,
    /// Whether the candidate detector caught the defect at `<fix-commit>~1`.
    pub pre_fix_caught: bool,
    /// Count of false positives emitted at `<fix-commit>`.
    pub post_fix_false_positives: u32,
    /// Bounded single-line summary describing the backtest evaluation.
    pub summary: SignalSummary,
    /// Bounded duplicate-free set of affected workspace crates.
    pub affected_crates: AffectedCrates,
    /// Bounded duplicate-free set of linked Gherkin requirement tags.
    pub linked_tags: LinkedTags,
    /// Bounded duplicate-free list of causal parent `EventId`s.
    pub causal_parents: CausalParents,
}

/// Format the canonical single-line `ToolCandidateBacktested` summary string.
#[must_use]
pub fn format_backtest_summary_text(
    detector_kind: CandidateDetectorKind,
    rule_id: &RuleId,
    fix_commit: &GitOid,
    pre_fix_caught: bool,
    post_fix_false_positives: u32,
    footprint: MaintenanceFootprint,
) -> String {
    let verdict = check_backtest_verdict(pre_fix_caught, post_fix_false_positives);
    let short_oid = &fix_commit.as_str()[..12];
    format!(
        "ToolCandidateBacktested: kind={} rule={} fix={} verdict={} fp={} lines={} bytes={} ms={}",
        detector_kind.as_str(),
        rule_id.as_str(),
        short_oid,
        verdict.as_str(),
        post_fix_false_positives,
        footprint.spec_lines.as_u32(),
        footprint.spec_bytes.as_u32(),
        footprint.total_runtime_ms(),
    )
}

/// Construct a validated `FormatVersion::V1` `ClaimStatus::Observed` [`SignalEvent`]
/// recording a `ToolCandidateBacktested` evaluation with a [`ReproWitness::HistoricalBacktest`].
///
/// Soundness is guaranteed by construction via Verus-verified
/// `lemma_candidate_signal_source_allows_observed`.
#[must_use]
pub fn build_backtest_signal_event(params: BacktestEventParams) -> SignalEvent {
    let source = check_candidate_signal_source(params.detector_kind);
    let target_layer = check_candidate_target_layer(params.detector_kind);
    let observation = ObservationPayload {
        summary: params.summary,
        target_layer: Some(target_layer),
        witness: Some(ReproWitness::HistoricalBacktest {
            fix_commit: params.fix_commit.clone(),
            pre_fix_caught: params.pre_fix_caught,
            post_fix_false_positives: params.post_fix_false_positives,
            detector_rule: params.rule_id,
        }),
    };
    SignalEvent::from_verified_observation(
        source,
        params.stratum,
        params.fix_commit,
        params.affected_crates,
        params.linked_tags,
        params.causal_parents,
        observation,
    )
}
