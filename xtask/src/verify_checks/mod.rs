//! Mechanical SDLC ratchet checks invoked by `cargo xtask verify`.

mod architecture;
mod blackbox_imports;
mod cfg_resolver;
mod composition_root;
mod doc_refs;
mod domain_backing;
mod ensures_snapshot;
mod gherkin;
mod glossary;
mod import_resolver;
mod json_schema;
mod plan_order;
mod plan_ports;
mod plan_provenance;
mod plan_tasks;
mod port_parity;
mod provenance;
mod skills;
mod source_hygiene;
mod syn_helpers;
mod test_layout;
mod verin_pin;
mod verin_verus;
mod workflows;
mod workspace;
mod xtask_docs;

use std::path::Path;

#[cfg(test)]
use crate::domain::StaticCrateEdge;
pub(crate) use architecture::{check_architecture_doc_parity, check_crate_tier_dependencies};
#[cfg(test)]
use architecture::{check_architecture_doc_parity_with, check_crate_tier_dependencies_with};
pub(crate) use blackbox_imports::check_blackbox_unit_prop_imports;
#[cfg(test)]
use blackbox_imports::test_support::find_whitebox_import;
#[cfg(test)]
use blackbox_imports::{
    BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST, check_blackbox_unit_prop_imports_with,
};
#[cfg(test)]
use cfg_resolver::{CfgExpr, Satisfiability, parse_cfg_expr_tokens};
pub(crate) use cfg_resolver::{eval_static_str_tokens, extract_unconditional_mod_path_attrs};
pub(crate) use composition_root::check_composition_root_isolation;
#[cfg(test)]
use composition_root::{
    AssocCallKind, COMPOSITION_ROOT_ALLOWLIST, CONCRETE_REAL_WORLD_PORTS, CompositionRootAllowance,
    ConcreteRealWorldPort, EXEMPT_PORT_IMPLEMENTATIONS, ExemptPortImplementation,
    check_composition_root_isolation_with, check_composition_root_isolation_with_classification,
    verify_concrete_port_definition_exists,
};
pub(crate) use doc_refs::check_doc_repo_path_references;
pub(crate) use domain_backing::check_verin_domain_backing;
#[cfg(test)]
use domain_backing::find_verin_domain_backing_violations;
pub(crate) use ensures_snapshot::{check_ensures_clauses, write_ensures_snapshot};
pub(crate) use gherkin::{
    check_gherkin_no_implementation_leakage, check_gherkin_scenario_tag_parity,
};
#[cfg(test)]
use gherkin::{
    extract_gherkin_step_text, extract_scenario_tags, find_gherkin_implementation_leakage_in_step,
};
pub(crate) use glossary::check_glossary_forbidden_synonyms;
#[cfg(test)]
use glossary::{
    CONTEXT_SENSITIVE_SYNONYMS, GlossaryScope, extract_rust_doc_comment_line,
    find_glossary_synonym_in_line, parse_glossary_forbidden_synonyms,
};
#[cfg(test)]
use import_resolver::{ImportTarget, push_unique_resolved_bounded, push_unique_target_bounded};
pub(crate) use json_schema::check_generic_json_schema_id;
#[cfg(test)]
use json_schema::find_generic_json_schema_impl_missing_schema_id;
use plan_order::check_plan_yaml_order;
pub(crate) use plan_ports::check_plan_yaml_port_budget;
#[cfg(test)]
use plan_ports::{
    PLAN_PORT_HARD_LIMIT, PLAN_PORT_SOFT_LIMIT, PlanPortCounts, count_plan_yaml_ports,
    evaluate_plan_port_budget,
};
pub(crate) use plan_provenance::check_plan_yaml_provenance;
pub(crate) use port_parity::check_port_parity;
#[cfg(test)]
use port_parity::{
    PUBLIC_TRAIT_MANIFEST, PublicTraitKind, PublicTraitManifestEntry, check_port_parity_with,
};
pub(crate) use provenance::check_constraint_provenance;
#[cfg(test)]
use provenance::check_constraint_provenance_with;
pub(crate) use skills::check_skills_artifacts;
#[cfg(test)]
use skills::{extract_relative_markdown_links, parse_skill_frontmatter};
pub(crate) use source_hygiene::{
    check_no_load_snapshot_unwrap_or_default, check_no_oracle_fingerprint_sort,
    check_no_personal_paths,
};
#[cfg(test)]
use source_hygiene::{
    check_no_oracle_fingerprint_sort_in_source, find_load_snapshot_unwrap_or_default,
    find_personal_path_in_line,
};
pub(crate) use syn_helpers::{module_search_dirs, unraw_ident};
#[cfg(test)]
use test_layout::check_tests_before_proptests_in_source;
pub(crate) use test_layout::{
    check_external_test_layout, check_proptest_module_isolation, check_tests_before_proptests,
};
#[cfg(test)]
use verin_pin::parse_crate_verus_manifest;
pub(crate) use verin_pin::{check_verin_pin_parity, check_verus_feature_forwarding};
pub(crate) use verin_verus::{check_verin_crates_enable_verus, source_uses_verin_macros};
pub(crate) use workflows::check_github_workflows_pinned;
#[cfg(test)]
use workflows::find_workflow_pinning_violation;
pub(crate) use workspace::{discover_workspace_member_manifests, read_manifest_table};
pub(crate) use xtask_docs::{
    check_xtask_command_doc_parity, is_closing_fence, is_markdown_separator_cell,
    parse_opening_fence,
};

use crate::domain::{RatchetVerifyCheck, WorkStratum};

/// Structured constraint provenance for a mechanical `cargo xtask verify` check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VerifyCheckDescriptor {
    /// Exact function name invoked by `run_verify` or `verify_checks::run_all`.
    pub(crate) name: &'static str,
    /// Work Stratum governing this check (`L4`–`L1`).
    pub(crate) stratum: WorkStratum,
    /// Plain-language rule enforced by this check.
    pub(crate) rule: &'static str,
    /// Concrete bad pattern prevented or expected engineering outcome preserved.
    pub(crate) distinction: &'static str,
    /// Motivating `Task:` ID (or documented bootstrap commit/incident).
    pub(crate) origin_task: &'static str,
    /// Owning enforcement surface and explicit active status.
    pub(crate) enforcement_owner: &'static str,
    /// Concrete evidence or changed condition justifying revising or retiring the check.
    pub(crate) revisit_when: &'static str,
}

/// Structured constraint provenance for a shrinking or boundary allowlist in `xtask`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AllowlistProvenanceDescriptor {
    /// Exact constant identifier or exemption surface name.
    pub(crate) name: &'static str,
    /// Repository-relative file declaring the allowlist or exemption.
    pub(crate) source_file: &'static str,
    /// Motivating `Task:` ID.
    pub(crate) origin_task: &'static str,
    /// Owning enforcement surface and explicit active status.
    pub(crate) enforcement_owner: &'static str,
    /// Concrete evidence or changed condition justifying revising or retiring the allowlist.
    pub(crate) revisit_when: &'static str,
}

/// Structured provenance manifest covering every mechanical check invoked by
/// [`run_all`]. Enforced for exact 1:1 parity by [`check_constraint_provenance`].
pub(crate) const VERIFY_CHECK_DESCRIPTORS: &[VerifyCheckDescriptor] = &[
    VerifyCheckDescriptor {
        name: "check_glossary_forbidden_synonyms",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Use canonical spec/GLOSSARY.md domain terms within each architectural scope and reject forbidden synonyms.",
        distinction: "Prevents silent vocabulary drift across specs, code, and docs without false positives on external boundaries.",
        origin_task: "T-VERIFY-RATCHET (layer-scoped in T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/glossary.rs::check_glossary_forbidden_synonyms) (active)",
        revisit_when: "a sentence-level STE and glossary linter replaces token-based synonym matching",
    },
    VerifyCheckDescriptor {
        name: "check_no_personal_paths",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Keep committed source, specs, and docs free of machine-specific personal filesystem paths.",
        distinction: "Prevents unportable local checkout paths from leaking into repository artifacts.",
        origin_task: "T-VERIFY-RATCHET",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/source_hygiene.rs::check_no_personal_paths) (active)",
        revisit_when: "repository artifact generation no longer runs in local developer checkouts",
    },
    VerifyCheckDescriptor {
        name: "check_tests_before_proptests",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Declare mod tests before mod proptests in every Rust file that defines both.",
        distinction: "Keeps test layout predictable for RTI isolated unit-vs-property discovery.",
        origin_task: "T-VERIFY-RATCHET",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/test_layout.rs::check_tests_before_proptests) (active)",
        revisit_when: "rti stops depending on module declaration order between tests and proptests",
    },
    VerifyCheckDescriptor {
        name: "check_external_test_layout",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Keep production src/ modules clean by placing unit, integration, and property test bodies under ./tests/ via #[path].",
        distinction: "Prevents inline test bloat from crowding single-session working sets while preserving RTI method-scoped paths.",
        origin_task: "T-REFACTOR-TEST-LAYOUT-UNIT-INTEGRATION-PROPERTY",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/test_layout.rs::check_external_test_layout) (active)",
        revisit_when: "workspace test layout conventions change or cargo-verus-mutants natively isolates inline test modules",
    },
    VerifyCheckDescriptor {
        name: "check_proptest_module_isolation",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Place every proptest! block inside a module named proptests.",
        distinction: "Allows cargo xtask coverage --fixed and --property to partition fixed and property suites cleanly without incidental overlap.",
        origin_task: "T-EFF-XTASK-PER-SUITE-COVERAGE",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/test_layout.rs::check_proptest_module_isolation) (active)",
        revisit_when: "cargo nextest natively distinguishes property tests via structured test metadata rather than module path",
    },
    VerifyCheckDescriptor {
        name: "check_blackbox_unit_prop_imports",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Require public-API-only `use <crate_name>::...;` imports in `tests/unit/`, `tests/property/`, and `tests/common/`, forbidding new `super::`, `crate::`, and crate-private root imports outside the shrinking legacy allowlist.",
        distinction: "Bridges #[path]-mounted unit and property tests toward external black-box [[test]] binaries so new tests cannot depend on private internals.",
        origin_task: "T-VERIFY-BLACKBOX-UNIT-PROP-IMPORTS",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/blackbox_imports.rs::check_blackbox_unit_prop_imports) (active)",
        revisit_when: "T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS migrates the remaining legacy workspace packages off #[path] mounts to standalone external [[test]] binaries",
    },
    VerifyCheckDescriptor {
        name: "check_verus_feature_forwarding",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Forward the verus Cargo feature consistently across all workspace dependencies that enable verin/verus.",
        distinction: "Prevents silent Verus verification gaps when a crate enables verus without forwarding it to upstream domain crates.",
        origin_task: "T-VERIFY-RATCHET (workspace-dep resolution hardened in T-DEPS-VERIN-PORTABLE-PIN)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/verin_pin.rs::check_verus_feature_forwarding) (active)",
        revisit_when: "Cargo or Verus automatically propagates the verus feature across workspace dependencies",
    },
    VerifyCheckDescriptor {
        name: "check_verin_crates_enable_verus",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Require every crate using verin domain/model/closed_set macros to declare Verus verification metadata and a verus feature.",
        distinction: "Ensures verin invariants are actually verified by Verus rather than compiled only as plain Rust checks.",
        origin_task: "T-AUDIT-VERIN (commit 278de4ce; migrated to syn AST in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/verin_verus.rs::check_verin_crates_enable_verus) (active)",
        revisit_when: "verin unconditionally requires Verus verification metadata on every consuming package",
    },
    VerifyCheckDescriptor {
        name: "check_no_load_snapshot_unwrap_or_default",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Never swallow EventLogStore::load_snapshot() or fallible domain errors with .unwrap_or_default().",
        distinction: "Prevents silent fallback to empty state that masks corrupt persistence or bypasses clippy::unwrap_used.",
        origin_task: "T-SDLC-RATCHET-W2",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/source_hygiene.rs::check_no_load_snapshot_unwrap_or_default) (active)",
        revisit_when: "a typed Clippy lint or workspace-wide Result fallback ban rejects load_snapshot().unwrap_or* and .ok().unwrap_or* chains without false positives on Option defaults",
    },
    VerifyCheckDescriptor {
        name: "check_no_oracle_fingerprint_sort",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Compare raw ExecutionView outputs in replay-confluence oracles and StateFingerprint without local .sort() normalization.",
        distinction: "Prevents test oracles from masking real arrival-order divergence behind ad-hoc sorting.",
        origin_task: "T-SDLC-RATCHET-W2",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/source_hygiene.rs::check_no_oracle_fingerprint_sort) (active)",
        revisit_when: "ExecutionView outputs are proven canonically ordered in Verus and StateFingerprint takes immutable slices only",
    },
    VerifyCheckDescriptor {
        name: "check_skills_artifacts",
        stratum: WorkStratum::L4Governance,
        rule: "Require every repo skill under skills/ to follow symbiote-* naming, valid SKILL.md frontmatter, skills/README.md index parity, and live relative links.",
        distinction: "Prevents stale skill indexes, broken relative links, and malformed SOP metadata from degrading agent orientation.",
        origin_task: "T-SDLC-RATCHET-W2",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/skills.rs::check_skills_artifacts) (active)",
        revisit_when: "an upstream skills validator enforces symbiote-* naming, frontmatter schema, index parity, and relative links in CI",
    },
    VerifyCheckDescriptor {
        name: "check_gherkin_scenario_tag_parity",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Bind 100% of @TAG scenarios in spec/features/*.feature to executable tests and bind every @DST tag to a crates/symbiote-sim oracle.",
        distinction: "Prevents unverified behavioral specs and ensures @DST contract changes update simulation oracles in lockstep.",
        origin_task: "T-BACKFILL-GHERKIN-PARITY (commit 8a453d8f; executable-test binding enforced in T-VERIFY-GATE-AND-DOC-HONESTY; @DST oracle linkage enforced in T-VERIFY-DST-FEATURE-TAGS)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/gherkin.rs::check_gherkin_scenario_tag_parity) (active)",
        revisit_when: "behavioral contracts move to a compiler-checked executable specification runner",
    },
    VerifyCheckDescriptor {
        name: "check_gherkin_no_implementation_leakage",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Express Gherkin steps strictly in observable boundary language with zero Rust Type::path symbols, SCREAMING_SNAKE_CASE constants, crate names, or test-double names.",
        distinction: "Keeps .feature specs clean-room rebuildable and decoupled from internal Rust implementation names.",
        origin_task: "T-REFACTOR-GHERKIN-CONTRACT-DECOUPLING (hardened in T-REFACTOR-XTASK-CLIPPY-DISALLOWED-AND-OID)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/gherkin.rs::check_gherkin_no_implementation_leakage) (active)",
        revisit_when: "Gherkin steps are parsed against a closed domain DSL grammar that rejects Rust symbols, constants, crate names, and test-double names",
    },
    VerifyCheckDescriptor {
        name: "check_generic_json_schema_id",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Ensure generic JsonSchema types override schema_id to incorporate generic type arguments without colliding.",
        distinction: "Prevents silent JSON Schema collisions between distinct instantiations of generic domain containers.",
        origin_task: "T-BUG-SCHEMA-IDENTITY-AND-FEATURES (migrated to syn AST in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/json_schema.rs::check_generic_json_schema_id) (active)",
        revisit_when: "schemars natively includes generic type arguments in generated schema_id values without collision",
    },
    VerifyCheckDescriptor {
        name: "check_github_workflows_pinned",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Pin all GitHub Actions via explicit version tags backed by .github/workflows/actions.lock and forbid -latest/:latest runners or floating refs.",
        distinction: "Eliminates supply-chain drift and silent CI environment changes across workflow runs.",
        origin_task: "T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV (YAML parser hardened in T-VERIFY-GATE-HARDENING-CODEX; migrated to actions.lock in T-CHANGE-GH-ACTIONS-LOCKFILE)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/workflows.rs::check_github_workflows_pinned) (active)",
        revisit_when: "GitHub repository rulesets enforce .github/workflows/actions.lock verification and explicit runner versions natively",
    },
    VerifyCheckDescriptor {
        name: "check_verin_pin_parity",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Keep the pinned verin git revision identical across root Cargo.toml, xtask/Cargo.toml, Cargo.lock, and xtask/Cargo.lock.",
        distinction: "Prevents workspace and xtask proof/macro semantics from diverging across different verin commits.",
        origin_task: "T-DEPS-VERIN-PORTABLE-PIN (hardened in T-VERIFY-VERIN-PIN-CODEX)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/verin_pin.rs::check_verin_pin_parity) (active)",
        revisit_when: "verin is published as a versioned crate on crates.io and xtask shares the workspace lockfile",
    },
    VerifyCheckDescriptor {
        name: "check_port_parity",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Classify every pub trait in runtime/scheduler/adapter crates in the closed port manifest and require a crates/symbiote-sim implementation for every Port.",
        distinction: "Prevents simulator lag when new injectable I/O boundaries are introduced in production crates.",
        origin_task: "T-VERIFY-PORT-PARITY",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/port_parity.rs::check_port_parity) (active)",
        revisit_when: "a compiler macro or trait registry guarantees every injectable port trait has a symbiote-sim implementation",
    },
    VerifyCheckDescriptor {
        name: "check_architecture_doc_parity",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Keep docs/architecture.md crate inventory, tiers, and port trait tables synchronized with Cargo.toml and PUBLIC_TRAIT_MANIFEST.",
        distinction: "Prevents architectural documentation from drifting behind actual workspace crates and injectable seams.",
        origin_task: "T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/architecture.rs::check_architecture_doc_parity) (active)",
        revisit_when: "docs/architecture.md crate and trait tables are generated mechanically from Cargo.toml and PUBLIC_TRAIT_MANIFEST",
    },
    VerifyCheckDescriptor {
        name: "check_crate_tier_dependencies",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Enforce strictly downward workspace crate dependencies by [package.metadata.symbiote] tier (0..=5) with zero Tier 0 workspace deps.",
        distinction: "Prevents upward layering violations and undocumented lateral coupling between deep library crates.",
        origin_task: "T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/architecture.rs::check_crate_tier_dependencies) (active)",
        revisit_when: "Cargo natively supports declarative workspace dependency layer policies",
    },
    VerifyCheckDescriptor {
        name: "check_composition_root_isolation",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Confine direct construction of concrete real-world port implementations (SystemClock, OsTempIdPort, OS runners, HTTP transports, file stores) to explicit composition roots.",
        distinction: "Guarantees inner runtime and adapter code remains Sans-I/O and testable under Deterministic Simulation Testing.",
        origin_task: "T-VERIFY-PORT-PARITY",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/composition_root/mod.rs::check_composition_root_isolation) (active)",
        revisit_when: "Rust crate visibility or sealed composition-root capability tokens reject direct concrete port construction at compile time",
    },
    VerifyCheckDescriptor {
        name: "check_xtask_command_doc_parity",
        stratum: WorkStratum::L4Governance,
        rule: "Require every cargo xtask <cmd> documented in AGENTS.md, docs/, spec/, and skills/ to match a real TaskCommand unless explicitly marked planned (<TASK-ID>).",
        distinction: "Enforces gate honesty by preventing unimplemented commands from being documented in present tense.",
        origin_task: "T-VERIFY-GATE-AND-DOC-HONESTY",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/xtask_docs.rs::check_xtask_command_doc_parity) (active)",
        revisit_when: "CLI command documentation is generated directly from TaskCommand metadata",
    },
    VerifyCheckDescriptor {
        name: "check_plan_yaml_provenance",
        stratum: WorkStratum::L4Governance,
        rule: "Require every completed task in plan.yaml to record a reachable git_head_revision ancestor of HEAD and non-empty verification evidence.",
        distinction: "Prevents false-closed tasks and unverified completion claims from entering plan.yaml.",
        origin_task: "T-VERIFY-GATE-AND-DOC-HONESTY",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/plan_provenance.rs::check_plan_yaml_provenance) (active)",
        revisit_when: "dag-chart validate enforces reachable git_head_revision OIDs and mandatory evidence records natively",
    },
    VerifyCheckDescriptor {
        name: "check_plan_yaml_port_budget",
        stratum: WorkStratum::L4Governance,
        rule: "Keep plan.yaml root (first task) and leaf (end task) counts within the 64-port PlanFork/PlanJoin hard limit and warn at the 48-task soft threshold to archive completed tasks into docs/plan-archive.yaml.",
        distinction: "Prevents live plan.yaml from silently reaching the 64-port symbiote-petri ceiling and breaking dry-run compilation across branches.",
        origin_task: "T-SDLC-ARCHIVE-COMPLETED-PLAN-LEAVES",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/plan_ports.rs::check_plan_yaml_port_budget) (active)",
        revisit_when: "symbiote-plan compiles multi-layer PlanFork and PlanJoin trees that lift the flat 64-port ceiling",
    },
    VerifyCheckDescriptor {
        name: "check_plan_yaml_order",
        stratum: WorkStratum::L4Governance,
        rule: "Keep plan.yaml tasks and depends_on lists in dag-chart's canonical order.",
        distinction: "Detects task and prerequisite order drift after concurrent plan edits.",
        origin_task: "T-SDLC-CANONICAL-PLAN-YAML",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/plan_order.rs::check_plan_yaml_order) (active)",
        revisit_when: "CI can use dag-chart to check canonical plan ordering directly",
    },
    VerifyCheckDescriptor {
        name: "check_constraint_provenance",
        stratum: WorkStratum::L4Governance,
        rule: "Require structured provenance (origin_task, enforcement_owner with active/planned status, and live Revisit when: triggers with zero completed task IDs) on all preferences, verify descriptors, and allowlists.",
        distinction: "Prevents undocumented policy rules and fossilized allowlists whose motivating assumption has expired.",
        origin_task: "T-VERIFY-CONSTRAINT-PROVENANCE-SWEEP (completed revisit_when task ratchet added in T-REFACTOR-XTASK-CLIPPY-DISALLOWED-AND-OID)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/provenance.rs::check_constraint_provenance) (active)",
        revisit_when: "all preferences, checks, and allowlists are stored in a single schema-validated constraint manifest",
    },
    VerifyCheckDescriptor {
        name: "check_preferences_union_provenance",
        stratum: WorkStratum::L4Governance,
        rule: "Require 1:1 readable prose metadata (rule, distinction, stratum, origin_task, Revisit when:) across workspace lints, cargo-deny rules, ast-grep rules, and spec/PREFERENCES.md strata.",
        distinction: "Guarantees cargo xtask preferences prints a complete, drift-free prose union of deterministic tools and residual prose.",
        origin_task: "T-SDLC-PREFERENCES-UNION-AND-GRADUATION",
        enforcement_owner: "xtask verify (xtask/src/preferences.rs::check_preferences_union_provenance) (active)",
        revisit_when: "Cargo, cargo-deny, and ast-grep natively carry unified first-class preference metadata schemas",
    },
    VerifyCheckDescriptor {
        name: "check_doc_repo_path_references",
        stratum: WorkStratum::L4Governance,
        rule: "Verify that repository file paths cited across documentation resolve to real files in the checkout.",
        distinction: "Prevents stale file citations from misleading fresh agents after refactors or module splits.",
        origin_task: "T-DOC-POST-WAVE5-SYNC-AND-REF-CHECK",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/doc_refs.rs::check_doc_repo_path_references) (active)",
        revisit_when: "documentation path citations are generated mechanically or validated by a workspace-wide link and symbol checker",
    },
    VerifyCheckDescriptor {
        name: "check_verin_domain_backing",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Use the smallest fixed-width integer and matching NonZero* inner type on every #[verin::domain] whose bounds exclude 0.",
        distinction: "Minimizes representable invalid state space and eliminates Option<T> size overhead across domain models.",
        origin_task: "T-MODEL-NONZERO-DOMAINS",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/domain_backing.rs::check_verin_domain_backing) (active)",
        revisit_when: "verin automatically infers minimal fixed-width and NonZero* integer backing types directly from declared #[verin::domain] bounds",
    },
    VerifyCheckDescriptor {
        name: "check_ensures_clauses",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Review changes to the generated snapshot of exported Verus postconditions in the five core crates.",
        distinction: "Detects additions, removals, and modifications of postconditions even when Verus still proves the source.",
        origin_task: "T-BUG-WEAKENED-ENSURES-PASS-UNNOTICED",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/ensures_snapshot.rs::check_ensures_clauses) and xtask verus (active)",
        revisit_when: "a verified contract compatibility check can detect weakening and removal directly",
    },
];

/// Structured provenance manifest covering every allowlist and exemption
/// constant declared across `xtask/src/`. Enforced for exact 1:1 parity by
/// [`check_constraint_provenance`].
pub(crate) const ALLOWLIST_PROVENANCE_DESCRIPTORS: &[AllowlistProvenanceDescriptor] = &[
    AllowlistProvenanceDescriptor {
        name: "CONTEXT_SENSITIVE_SYNONYMS",
        source_file: "xtask/src/verify_checks/glossary.rs",
        origin_task: "T-VERIFY-RATCHET (shrunk from 15 to 9 entries in T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC)",
        enforcement_owner: "xtask verify (check_glossary_forbidden_synonyms) (active)",
        revisit_when: "a sentence-level or POS-aware doc checker replaces token matching or core prose eliminates the remaining polysemous terms",
    },
    AllowlistProvenanceDescriptor {
        name: "COMPOSITION_ROOT_ALLOWLIST",
        source_file: "xtask/src/verify_checks/composition_root/mod.rs",
        origin_task: "T-VERIFY-PORT-PARITY (updated in T-SEAM-CLOCK-AND-PROCESS-CONTROL and T-VERIFY-COMPOSITION-ROOT-AND-COVERAGE-FLOOR)",
        enforcement_owner: "xtask verify (check_composition_root_isolation) (active)",
        revisit_when: "convenience constructors (StdProcessRunner::new, CliWorkerPort::new, OpenResponsesWorkerPort::new) are removed or sealed behind composition-root capability tokens",
    },
    AllowlistProvenanceDescriptor {
        name: "EXEMPT_PORT_IMPLEMENTATIONS",
        source_file: "xtask/src/verify_checks/composition_root/mod.rs",
        origin_task: "T-VERIFY-COMPOSITION-ROOT-AND-COVERAGE-FLOOR",
        enforcement_owner: "xtask verify (check_composition_root_isolation) (active)",
        revisit_when: "compiler-enforced port markers or sealed capability tokens distinguish pure/in-memory port implementations from real-world I/O ports without a manual classification table",
    },
    AllowlistProvenanceDescriptor {
        name: "ALLOWED_INTRA_TIER_DESIGN_EDGES",
        source_file: "xtask/src/verify_checks/architecture.rs",
        origin_task: "T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC, T-REFACTOR-SHARED-PROVIDER-CONTRACT-CRATE",
        enforcement_owner: "xtask verify (check_crate_tier_dependencies) (active)",
        revisit_when: "symbiote-scheduler/symbiote-kernel or symbiote-provider-contract/symbiote-runtime move to distinct architectural tiers or merge",
    },
    AllowlistProvenanceDescriptor {
        name: "LATERAL_TIER_DEBT_ALLOWLIST",
        source_file: "xtask/src/verify_checks/architecture.rs",
        origin_task: "T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC, T-REFACTOR-SHARED-PROVIDER-CONTRACT-CRATE",
        enforcement_owner: "xtask verify (check_crate_tier_dependencies) (active)",
        revisit_when: "T-Q-UNWIRED-ROUTING-AND-GEMINI decides whether to replace CurlHttpTransport with native HTTP or prune it so symbiote-adapter-llm drops its remaining ProcessRunner dependency on symbiote-adapter-cli",
    },
    AllowlistProvenanceDescriptor {
        name: "BLACKBOX_UNIT_PROP_IMPORT_ALLOWLIST",
        source_file: "xtask/src/verify_checks/blackbox_imports.rs",
        origin_task: "T-VERIFY-BLACKBOX-UNIT-PROP-IMPORTS",
        enforcement_owner: "xtask verify (check_blackbox_unit_prop_imports) (active)",
        revisit_when: "T-REFACTOR-EXTERNAL-BLACKBOX-RTI-TESTS migrates the remaining legacy workspace packages off #[path] mounts to standalone external [[test]] binaries",
    },
];

/// Run all mechanical SDLC ratchet checks against `repo_root`, or only
/// `selected` when `Some`.
pub(crate) fn run_all(
    repo_root: &Path,
    selected: Option<RatchetVerifyCheck>,
) -> Result<(), String> {
    for &kind in RatchetVerifyCheck::members() {
        if selected.is_some_and(|target| target != kind) {
            continue;
        }
        let result = match kind {
            RatchetVerifyCheck::GlossaryForbiddenSynonyms => {
                check_glossary_forbidden_synonyms(repo_root)
            }
            RatchetVerifyCheck::NoPersonalPaths => check_no_personal_paths(repo_root),
            RatchetVerifyCheck::TestsBeforeProptests => check_tests_before_proptests(repo_root),
            RatchetVerifyCheck::ExternalTestLayout => check_external_test_layout(repo_root),
            RatchetVerifyCheck::ProptestModuleIsolation => {
                check_proptest_module_isolation(repo_root)
            }
            RatchetVerifyCheck::BlackboxUnitPropImports => {
                check_blackbox_unit_prop_imports(repo_root)
            }
            RatchetVerifyCheck::VerusFeatureForwarding => check_verus_feature_forwarding(repo_root),
            RatchetVerifyCheck::VerinCratesEnableVerus => {
                check_verin_crates_enable_verus(repo_root)
            }
            RatchetVerifyCheck::NoLoadSnapshotUnwrapOrDefault => {
                check_no_load_snapshot_unwrap_or_default(repo_root)
            }
            RatchetVerifyCheck::NoOracleFingerprintSort => {
                check_no_oracle_fingerprint_sort(repo_root)
            }
            RatchetVerifyCheck::SkillsArtifacts => check_skills_artifacts(repo_root),
            RatchetVerifyCheck::GherkinScenarioTagParity => {
                check_gherkin_scenario_tag_parity(repo_root)
            }
            RatchetVerifyCheck::GherkinNoImplementationLeakage => {
                check_gherkin_no_implementation_leakage(repo_root)
            }
            RatchetVerifyCheck::GenericJsonSchemaId => check_generic_json_schema_id(repo_root),
            RatchetVerifyCheck::GithubWorkflowsPinned => check_github_workflows_pinned(repo_root),
            RatchetVerifyCheck::VerinPinParity => check_verin_pin_parity(repo_root),
            RatchetVerifyCheck::PortParity => check_port_parity(repo_root),
            RatchetVerifyCheck::ArchitectureDocParity => check_architecture_doc_parity(repo_root),
            RatchetVerifyCheck::CrateTierDependencies => check_crate_tier_dependencies(repo_root),
            RatchetVerifyCheck::CompositionRootIsolation => {
                check_composition_root_isolation(repo_root)
            }
            RatchetVerifyCheck::XtaskCommandDocParity => check_xtask_command_doc_parity(repo_root),
            RatchetVerifyCheck::PlanYamlProvenance => check_plan_yaml_provenance(repo_root),
            RatchetVerifyCheck::PlanYamlPortBudget => check_plan_yaml_port_budget(repo_root),
            RatchetVerifyCheck::PlanYamlOrder => check_plan_yaml_order(repo_root),
            RatchetVerifyCheck::ConstraintProvenance => check_constraint_provenance(repo_root),
            RatchetVerifyCheck::PreferencesUnionProvenance => {
                crate::preferences::check_preferences_union_provenance(repo_root)
            }
            RatchetVerifyCheck::DocRepoPathReferences => check_doc_repo_path_references(repo_root),
            RatchetVerifyCheck::VerinDomainBacking => check_verin_domain_backing(repo_root),
            RatchetVerifyCheck::EnsuresSnapshot => check_ensures_clauses(repo_root),
        };
        result?;
    }
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests initialize disposable local git repositories"
)]
#[path = "../../tests/unit/verify_checks/mod.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/verify_checks/mod.rs"]
mod proptests;
