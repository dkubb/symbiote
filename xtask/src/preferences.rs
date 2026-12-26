//! Prose-union preference inventory and deterministic-tool provenance checks for
//! `cargo xtask preferences` and `check_preferences_union_provenance`.
//!
//! Operationalizes `True Preferences = Union(Deterministic Tools U Residual Prose)`:
//! every deterministic rule (`xtask verify`, workspace `rustc`/Clippy lints,
//! `.cargo/clippy.toml` `disallowed-methods`, `.cargo/deny.toml`, and
//! `rules/ast-grep/primitive-obsession.yml`) carries plain-language prose
//! metadata alongside residual prose in `spec/PREFERENCES.md`, grouped by
//! [`WorkStratum`].

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use yaml_rust2::{Yaml, YamlLoader};

use crate::domain::{NonEmptyProvenanceField, WorkStratum};
use crate::verify_checks::{
    VERIFY_CHECK_DESCRIPTORS, VerifyCheckDescriptor, is_closing_fence, parse_opening_fence,
};

const USAGE_HINT: &str = "usage: cargo xtask preferences [--stratum <L4|L3|L2|L1>]";

/// Structured plain-language prose metadata for a deterministic tool rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ToolRuleDescriptor {
    /// Exact rule key matched against the enforcing configuration file.
    pub(crate) key: &'static str,
    /// Human-readable source tool label (`rustc`, `clippy`, `cargo-deny`).
    pub(crate) tool: &'static str,
    /// Work Stratum governing this rule (`L4`–`L1`).
    pub(crate) stratum: WorkStratum,
    /// Plain-language rule statement.
    pub(crate) rule: &'static str,
    /// Concrete bad pattern prevented or expected engineering outcome preserved.
    pub(crate) distinction: &'static str,
    /// Motivating `Task:` ID.
    pub(crate) origin_task: &'static str,
    /// Owning enforcement surface and active status.
    pub(crate) enforcement_owner: &'static str,
    /// Concrete condition justifying revising or retiring the rule.
    pub(crate) revisit_when: &'static str,
}

/// Owned entry in the unified preference prose union.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PreferenceUnionEntry {
    pub(crate) id: String,
    pub(crate) source: String,
    pub(crate) stratum: WorkStratum,
    pub(crate) rule: String,
    pub(crate) distinction: String,
    pub(crate) origin_task: String,
    pub(crate) enforcement_owner: String,
    pub(crate) revisit_when: String,
}

/// 1:1 prose descriptors for `[workspace.lints.rust]` and `[workspace.lints.clippy]`
/// in root `Cargo.toml`.
pub(crate) const WORKSPACE_LINT_DESCRIPTORS: &[ToolRuleDescriptor] = &[
    ToolRuleDescriptor {
        key: "rust::unsafe_code",
        tool: "rustc",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Forbid unsafe Rust across every workspace crate and xtask.",
        distinction: "Eliminates undefined behavior risk by construction across the entire codebase.",
        origin_task: "T-PETRI (ratified in 20f0b849)",
        enforcement_owner: "Cargo.toml [workspace.lints.rust] unsafe_code = forbid (active)",
        revisit_when: "a verified FFI or SIMD path proves impossible in safe Rust and receives explicit ratification",
    },
    ToolRuleDescriptor {
        key: "rust::warnings",
        tool: "rustc",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Treat all compiler warnings as hard errors.",
        distinction: "Prevents warning debt from accumulating or masking real compiler diagnostics.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.rust] warnings = deny (active)",
        revisit_when: "Symbiote adopts a different warning-gating policy",
    },
    ToolRuleDescriptor {
        key: "rust::future_incompatible",
        tool: "rustc",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Deny all Rust future-incompatible lints workspace-wide.",
        distinction: "Keeps the codebase forward-compatible with upcoming Rust toolchain releases.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.rust] future_incompatible = deny (active)",
        revisit_when: "Rust deprecates the future_incompatible lint group",
    },
    ToolRuleDescriptor {
        key: "rust::missing_docs",
        tool: "rustc",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Require rustdoc comments on every public module, type, variant, field, and function.",
        distinction: "Keeps every public surface self-documenting in STE using approved glossary vocabulary.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.rust] missing_docs = deny (active)",
        revisit_when: "public API documentation is generated from another canonical spec format",
    },
    ToolRuleDescriptor {
        key: "rust::let_underscore_drop",
        tool: "rustc",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Forbid discarding values with non-trivial Drop implementations via `let _ = ...`.",
        distinction: "Prevents accidental premature drops of RAII guards, locks, and temp handles.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.rust] let_underscore_drop = deny (active)",
        revisit_when: "Rust makes let_underscore_drop a hard compiler error by default",
    },
    ToolRuleDescriptor {
        key: "rust::unused",
        tool: "rustc",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Deny unused imports, variables, dead code, and unused must_use results.",
        distinction: "Prevents dead scaffolding and silently ignored Results from lingering in commits.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.rust] unused = deny (active)",
        revisit_when: "Symbiote changes its dead-code policy",
    },
    ToolRuleDescriptor {
        key: "rust::rust_2018_idioms",
        tool: "rustc",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Enforce Rust 2018 idioms including explicit elided lifetimes and bare-trait-object bans.",
        distinction: "Keeps lifetime and trait-object signatures explicit and readable for reviewers.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.rust] rust_2018_idioms = deny (active)",
        revisit_when: "later Rust editions subsume all rust_2018_idioms lints",
    },
    ToolRuleDescriptor {
        key: "rust::rust_2024_compatibility",
        tool: "rustc",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Enforce Rust 2024 edition compatibility lints across the workspace.",
        distinction: "Prevents pre-2024 patterns from regressing after adopting Rust edition 2024.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.rust] rust_2024_compatibility = deny (active)",
        revisit_when: "Symbiote upgrades to a newer Rust edition",
    },
    ToolRuleDescriptor {
        key: "rust::unexpected_cfgs",
        tool: "rustc",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Deny unknown #[cfg(...)] flags outside explicitly declared kani, verus_only, and verus_keep_ghost.",
        distinction: "Catches typoed feature or verifier cfg gates that would silently disable code or proofs.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.rust] unexpected_cfgs = deny (active)",
        revisit_when: "formal verification cfgs are standardized directly in Cargo",
    },
    ToolRuleDescriptor {
        key: "clippy::all",
        tool: "clippy",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Deny all default Clippy correctness, suspicious, style, complexity, and perf lints.",
        distinction: "Catches common Rust logic bugs and non-idiomatic constructs automatically in fast lint checks.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.clippy] all = deny (active)",
        revisit_when: "Clippy replaces the `all` lint group",
    },
    ToolRuleDescriptor {
        key: "clippy::pedantic",
        tool: "clippy",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Deny Clippy pedantic lints across the workspace and xtask.",
        distinction: "Enforces strict casting, explicitness, function-size discipline, and clean API conventions.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.clippy] pedantic = deny (active)",
        revisit_when: "a pedantic lint causes systemic false positives requiring targeted opt-out",
    },
    ToolRuleDescriptor {
        key: "clippy::allow_attributes_without_reason",
        tool: "clippy",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Require an explicit `reason = \"...\"` string on every #[allow] or #[expect] attribute.",
        distinction: "Forces every lint suppression to document why it exists and pairs with Rust 2024 #[expect] staleness detection.",
        origin_task: "T-SDLC-RATCHET-W2 (ratified in 421a89bb)",
        enforcement_owner: "Cargo.toml [workspace.lints.clippy] allow_attributes_without_reason = deny (active)",
        revisit_when: "clippy::allow_attributes is denied workspace-wide with zero exemptions",
    },
    ToolRuleDescriptor {
        key: "clippy::disallowed_methods",
        tool: "clippy",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Deny every method listed under `disallowed-methods` in `.cargo/clippy.toml` across all workspace crates.",
        distinction: "Enforces type-resolved OS clock, thread sleep, and process-execution bans at compile time instead of bespoke AST scanners.",
        origin_task: "T-REFACTOR-XTASK-CLIPPY-DISALLOWED-AND-OID",
        enforcement_owner: "Cargo.toml [workspace.lints.clippy] disallowed_methods = deny + .cargo/clippy.toml (active)",
        revisit_when: "Clippy replaces disallowed-methods configuration with a different mechanism",
    },
    ToolRuleDescriptor {
        key: "clippy::unwrap_used",
        tool: "clippy",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Forbid `.unwrap()` in production crates and xtask.",
        distinction: "Eliminates uncontextualized panics and forces explicit Result/Option error propagation.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.clippy] unwrap_used = deny (active)",
        revisit_when: "never — production crates must remain panic-free",
    },
    ToolRuleDescriptor {
        key: "clippy::expect_used",
        tool: "clippy",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Forbid `.expect()` outside explicitly justified compile-time static invariants.",
        distinction: "Prevents disguised panics on fallible runtime operations.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.clippy] expect_used = deny (active)",
        revisit_when: "never — runtime fallibility must return typed errors",
    },
    ToolRuleDescriptor {
        key: "clippy::panic",
        tool: "clippy",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Forbid explicit `panic!()` macros in production crates and xtask.",
        distinction: "Ensures libraries and CLI commands fail closed with typed errors rather than aborting.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.clippy] panic = deny (active)",
        revisit_when: "never — production crates must remain panic-free",
    },
    ToolRuleDescriptor {
        key: "clippy::todo",
        tool: "clippy",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Forbid `todo!()` placeholders in committed code.",
        distinction: "Prevents unfinished stub paths from shipping into publishable commits.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.clippy] todo = deny (active)",
        revisit_when: "never — incomplete work belongs in plan.yaml, not stub panics",
    },
    ToolRuleDescriptor {
        key: "clippy::unimplemented",
        tool: "clippy",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Forbid `unimplemented!()` placeholders in committed code.",
        distinction: "Prevents runtime panics from stubbed trait or branch arms.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.clippy] unimplemented = deny (active)",
        revisit_when: "never — unsupported states must be excluded by types or typed errors",
    },
    ToolRuleDescriptor {
        key: "clippy::unreachable",
        tool: "clippy",
        stratum: WorkStratum::L1ConcreteExecutionAndTriage,
        rule: "Forbid `unreachable!()` assertions in production code.",
        distinction: "Forces exhaustive typing or Verus proofs instead of unchecked reachability assumptions.",
        origin_task: "T-PETRI (vs-next baseline)",
        enforcement_owner: "Cargo.toml [workspace.lints.clippy] unreachable = deny (active)",
        revisit_when: "never — impossible branches must be eliminated by representation",
    },
];

/// 1:1 prose descriptors for `disallowed-methods` in `.cargo/clippy.toml`.
pub(crate) const CLIPPY_DISALLOWED_METHOD_DESCRIPTORS: &[ToolRuleDescriptor] = &[
    ToolRuleDescriptor {
        key: "std::time::Instant::now",
        tool: "clippy",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Forbid direct `std::time::Instant::now` calls outside the `SystemClock` composition root in `crates/symbiote-runtime/src/clock.rs`.",
        distinction: "Ensures monotonic timeouts and elapsed-time measurements remain deterministic under DST via injected `ClockPort`.",
        origin_task: "T-SEAM-ADAPTER-CLOCK-AND-TEMP-ID-PORT (migrated to clippy.toml in T-REFACTOR-XTASK-CLIPPY-DISALLOWED-AND-OID)",
        enforcement_owner: ".cargo/clippy.toml disallowed-methods via cargo xtask lint (active)",
        revisit_when: "Rust or WASI capability sandboxing prevents ambient monotonic clock access at compile time",
    },
    ToolRuleDescriptor {
        key: "std::time::SystemTime::now",
        tool: "clippy",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Forbid direct `std::time::SystemTime::now` calls outside the `SystemClock` composition root in `crates/symbiote-runtime/src/clock.rs`.",
        distinction: "Prevents non-deterministic wall-clock reads from bypassing injected `ClockPort` under DST.",
        origin_task: "T-SEAM-ADAPTER-CLOCK-AND-TEMP-ID-PORT (migrated to clippy.toml in T-REFACTOR-XTASK-CLIPPY-DISALLOWED-AND-OID)",
        enforcement_owner: ".cargo/clippy.toml disallowed-methods via cargo xtask lint (active)",
        revisit_when: "Rust or WASI capability sandboxing prevents ambient wall-clock access at compile time",
    },
    ToolRuleDescriptor {
        key: "std::thread::sleep",
        tool: "clippy",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Forbid direct `std::thread::sleep` calls outside the `SystemClock` composition root in `crates/symbiote-runtime/src/clock.rs`.",
        distinction: "Prevents hidden real-time thread sleeps from stalling tests or breaking virtual-time progression under DST.",
        origin_task: "T-SEAM-ADAPTER-CLOCK-AND-TEMP-ID-PORT (migrated to clippy.toml in T-REFACTOR-XTASK-CLIPPY-DISALLOWED-AND-OID)",
        enforcement_owner: ".cargo/clippy.toml disallowed-methods via cargo xtask lint (active)",
        revisit_when: "Rust or WASI capability sandboxing prevents ambient thread sleeps at compile time",
    },
    ToolRuleDescriptor {
        key: "std::process::Command::new",
        tool: "clippy",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Forbid direct `std::process::Command::new` outside the `symbiote-adapter-cli` bounded helper runner and `StdProcessRunner` composition roots.",
        distinction: "Prevents ad-hoc OS subprocess spawning (such as raw `/bin/kill` or `/bin/ps` calls) from bypassing environment isolation, timeouts, and containment.",
        origin_task: "T-BUG-BOUNDED-CLI-PROCESS-HELPERS (migrated to clippy.toml in T-REFACTOR-XTASK-CLIPPY-DISALLOWED-AND-OID)",
        enforcement_owner: ".cargo/clippy.toml disallowed-methods via cargo xtask lint (active)",
        revisit_when: "Rust or WASI capability sandboxing prevents ambient process creation at compile time",
    },
    ToolRuleDescriptor {
        key: "std::process::Command::output",
        tool: "clippy",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Forbid unbounded `std::process::Command::output` calls in production crates and apps.",
        distinction: "Prevents hung child processes or unbounded stdout/stderr reads from wedging or OOM-ing the harness.",
        origin_task: "T-BUG-BOUNDED-CLI-PROCESS-HELPERS (migrated to clippy.toml in T-REFACTOR-XTASK-CLIPPY-DISALLOWED-AND-OID)",
        enforcement_owner: ".cargo/clippy.toml disallowed-methods via cargo xtask lint (active)",
        revisit_when: "Rust std::process adds mandatory bounded timeout and output-cap APIs",
    },
    ToolRuleDescriptor {
        key: "std::process::Command::status",
        tool: "clippy",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Forbid unbounded `std::process::Command::status` calls in production crates and apps.",
        distinction: "Prevents hung external helper processes from blocking the harness indefinitely without a `ClockPort` deadline.",
        origin_task: "T-BUG-BOUNDED-CLI-PROCESS-HELPERS (migrated to clippy.toml in T-REFACTOR-XTASK-CLIPPY-DISALLOWED-AND-OID)",
        enforcement_owner: ".cargo/clippy.toml disallowed-methods via cargo xtask lint (active)",
        revisit_when: "Rust std::process adds mandatory bounded timeout APIs",
    },
    ToolRuleDescriptor {
        key: "std::process::Child::wait_with_output",
        tool: "clippy",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Forbid unbounded `std::process::Child::wait_with_output` calls in production crates and apps.",
        distinction: "Prevents hung child processes or unbounded pipe reads from wedging or exhausting memory.",
        origin_task: "T-BUG-BOUNDED-CLI-PROCESS-HELPERS (migrated to clippy.toml in T-REFACTOR-XTASK-CLIPPY-DISALLOWED-AND-OID)",
        enforcement_owner: ".cargo/clippy.toml disallowed-methods via cargo xtask lint (active)",
        revisit_when: "Rust std::process adds mandatory bounded timeout and output-cap APIs",
    },
];

/// 1:1 prose descriptors for enforced rules in `.cargo/deny.toml`.
pub(crate) const CARGO_DENY_RULE_DESCRIPTORS: &[ToolRuleDescriptor] = &[
    ToolRuleDescriptor {
        key: "licenses.allow",
        tool: "cargo-deny",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Allow only permissive OSI licenses listed explicitly in `.cargo/deny.toml` (`MIT`, `Apache-2.0`, `BSD-2/3-Clause`, `Unicode-3.0`, `Zlib`).",
        distinction: "Prevents incompatible or copyleft dependencies from entering the supply chain unnoticed.",
        origin_task: "T-PETRI (supply-chain gate)",
        enforcement_owner: ".cargo/deny.toml [licenses] via cargo xtask deny (active)",
        revisit_when: "project licensing policy expands to permit additional dependency licenses",
    },
    ToolRuleDescriptor {
        key: "bans.wildcards",
        tool: "cargo-deny",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Forbid wildcard (`*`) dependency version requirements across manifests.",
        distinction: "Ensures reproducible dependency resolution bounded by explicit semantic versions.",
        origin_task: "T-PETRI (supply-chain gate)",
        enforcement_owner: ".cargo/deny.toml [bans] wildcards = deny via cargo xtask deny (active)",
        revisit_when: "Cargo rejects wildcard dependencies natively",
    },
    ToolRuleDescriptor {
        key: "bans.deny.anyhow",
        tool: "cargo-deny",
        stratum: WorkStratum::L2ContractsAndDataModels,
        rule: "Ban the `anyhow` crate workspace-wide; model errors as exhaustive typed enums using `thiserror`.",
        distinction: "Prevents untyped boxed error erasure from bypassing exhaustive caller error handling.",
        origin_task: "T-REFACTOR-THISERROR (ratified in 07a941f3)",
        enforcement_owner: ".cargo/deny.toml [bans] deny = [anyhow] via cargo xtask deny (active)",
        revisit_when: "Rust stabilizes standard core error derives or workspace error conventions change",
    },
    ToolRuleDescriptor {
        key: "sources.unknown-registry",
        tool: "cargo-deny",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Deny crates from any registry other than the official crates.io index.",
        distinction: "Prevents rogue or private package registries from substituting dependencies.",
        origin_task: "T-PETRI (supply-chain gate)",
        enforcement_owner: ".cargo/deny.toml [sources] unknown-registry = deny via cargo xtask deny (active)",
        revisit_when: "an audited internal Cargo registry is explicitly adopted",
    },
    ToolRuleDescriptor {
        key: "sources.unknown-git",
        tool: "cargo-deny",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Deny git dependencies outside the explicit allowlist (`https://github.com/dkubb/verin.git`).",
        distinction: "Prevents unreviewed git repositories from entering the build graph.",
        origin_task: "T-DEPS-VERIN-PORTABLE-PIN",
        enforcement_owner: ".cargo/deny.toml [sources] unknown-git = deny via cargo xtask deny (active)",
        revisit_when: "verin is published to crates.io and all git dependencies are retired",
    },
    ToolRuleDescriptor {
        key: "sources.required-git-spec",
        tool: "cargo-deny",
        stratum: WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Require every allowed git dependency to pin an immutable commit `rev` (never a floating branch or tag).",
        distinction: "Prevents moving upstream commits from silently altering builds or Verus proofs.",
        origin_task: "T-DEPS-VERIN-PORTABLE-PIN",
        enforcement_owner: ".cargo/deny.toml [sources] required-git-spec = rev via cargo xtask deny (active)",
        revisit_when: "all git dependencies are retired in favor of versioned crates.io releases",
    },
];

/// Entrypoint for `cargo xtask preferences [--stratum <L4|L3|L2|L1>]`.
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let filter = parse_args(extra_args)?;
    let entries = collect_preferences_union(repo_root)?;
    print!("{}", format_preferences_union(&entries, filter));
    Ok(())
}

/// Parse optional `--stratum <L4|L3|L2|L1>` flag for `cargo xtask preferences`.
pub(crate) fn parse_args(extra_args: &[String]) -> Result<Option<WorkStratum>, String> {
    match extra_args {
        [] => Ok(None),
        [flag, val] if flag == "--stratum" => Ok(Some(WorkStratum::parse_flexible(val)?)),
        [single] => {
            if let Some(val) = single.strip_prefix("--stratum=") {
                Ok(Some(WorkStratum::parse_flexible(val)?))
            } else {
                Err(format!("unsupported preferences argument: `{single}` ({USAGE_HINT})"))
            }
        }
        _ => Err(format!(
            "unsupported preferences arguments: `{}` ({USAGE_HINT})",
            extra_args.join(" ")
        )),
    }
}

/// Mechanical `cargo xtask verify` check verifying 1:1 readable prose metadata
/// across workspace lints, `.cargo/clippy.toml` `disallowed-methods`,
/// `.cargo/deny.toml`, `ast-grep` rules, and `spec/PREFERENCES.md` strata.
pub(crate) fn check_preferences_union_provenance(repo_root: &Path) -> Result<(), String> {
    validate_workspace_lint_descriptors(repo_root, WORKSPACE_LINT_DESCRIPTORS)?;
    validate_clippy_disallowed_method_descriptors(repo_root, CLIPPY_DISALLOWED_METHOD_DESCRIPTORS)?;
    validate_cargo_deny_descriptors(repo_root, CARGO_DENY_RULE_DESCRIPTORS)?;
    drop(parse_ast_grep_rule_preferences(repo_root)?);
    drop(parse_residual_preferences(repo_root)?);
    Ok(())
}

/// Collect the complete prose union of deterministic tools and residual prose.
pub(crate) fn collect_preferences_union(
    repo_root: &Path,
) -> Result<Vec<PreferenceUnionEntry>, String> {
    validate_workspace_lint_descriptors(repo_root, WORKSPACE_LINT_DESCRIPTORS)?;
    validate_clippy_disallowed_method_descriptors(repo_root, CLIPPY_DISALLOWED_METHOD_DESCRIPTORS)?;
    validate_cargo_deny_descriptors(repo_root, CARGO_DENY_RULE_DESCRIPTORS)?;
    let ast_grep_entries = parse_ast_grep_rule_preferences(repo_root)?;
    let residual_entries = parse_residual_preferences(repo_root)?;

    let mut entries = Vec::new();
    for desc in crate::TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS.iter().chain(VERIFY_CHECK_DESCRIPTORS) {
        entries.push(from_verify_descriptor(desc));
    }
    for desc in WORKSPACE_LINT_DESCRIPTORS
        .iter()
        .chain(CLIPPY_DISALLOWED_METHOD_DESCRIPTORS)
        .chain(CARGO_DENY_RULE_DESCRIPTORS)
    {
        entries.push(from_tool_descriptor(desc));
    }
    entries.extend(ast_grep_entries);
    entries.extend(residual_entries);
    Ok(entries)
}

fn from_verify_descriptor(desc: &VerifyCheckDescriptor) -> PreferenceUnionEntry {
    PreferenceUnionEntry {
        id: desc.name.to_owned(),
        source: "xtask verify".to_owned(),
        stratum: desc.stratum,
        rule: desc.rule.to_owned(),
        distinction: desc.distinction.to_owned(),
        origin_task: desc.origin_task.to_owned(),
        enforcement_owner: desc.enforcement_owner.to_owned(),
        revisit_when: desc.revisit_when.to_owned(),
    }
}

fn from_tool_descriptor(desc: &ToolRuleDescriptor) -> PreferenceUnionEntry {
    PreferenceUnionEntry {
        id: desc.key.to_owned(),
        source: desc.tool.to_owned(),
        stratum: desc.stratum,
        rule: desc.rule.to_owned(),
        distinction: desc.distinction.to_owned(),
        origin_task: desc.origin_task.to_owned(),
        enforcement_owner: desc.enforcement_owner.to_owned(),
        revisit_when: desc.revisit_when.to_owned(),
    }
}

fn validate_tool_descriptor_fields(
    manifest_name: &str,
    descriptors: &[ToolRuleDescriptor],
) -> Result<BTreeSet<String>, String> {
    let mut keys = BTreeSet::new();
    for desc in descriptors {
        let key = NonEmptyProvenanceField::try_new(desc.key.to_owned())
            .map_err(|_| format!("`{manifest_name}` contains a descriptor with an empty `key`"))?;
        if !keys.insert(key.as_str().to_owned()) {
            return Err(format!("duplicate `{manifest_name}` descriptor key `{key}`"));
        }
        for (field, val) in [
            ("tool", desc.tool),
            ("rule", desc.rule),
            ("distinction", desc.distinction),
            ("origin_task", desc.origin_task),
            ("enforcement_owner", desc.enforcement_owner),
            ("revisit_when", desc.revisit_when),
        ] {
            drop(NonEmptyProvenanceField::try_new(val.to_owned()).map_err(|_| {
                format!("`{manifest_name}` entry `{key}` has an empty `{field}` field")
            })?);
        }
    }
    Ok(keys)
}

pub(crate) fn validate_workspace_lint_descriptors(
    repo_root: &Path,
    descriptors: &[ToolRuleDescriptor],
) -> Result<(), String> {
    let declared = validate_tool_descriptor_fields("WORKSPACE_LINT_DESCRIPTORS", descriptors)?;
    let manifest_path = repo_root.join("Cargo.toml");
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
    let parsed: toml::Value = toml::from_str(&raw)
        .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;

    let lints = parsed
        .get("workspace")
        .and_then(|w| w.get("lints"))
        .and_then(toml::Value::as_table)
        .ok_or_else(|| format!("missing `[workspace.lints]` in `{}`", manifest_path.display()))?;

    let mut actual = BTreeSet::new();
    for group in ["rust", "clippy"] {
        let table = lints.get(group).and_then(toml::Value::as_table).ok_or_else(|| {
            format!("missing `[workspace.lints.{group}]` in `{}`", manifest_path.display())
        })?;
        for name in table.keys() {
            actual.insert(format!("{group}::{name}"));
        }
    }

    ensure_exact_key_parity("WORKSPACE_LINT_DESCRIPTORS", &manifest_path, &declared, &actual)
}

pub(crate) fn validate_clippy_disallowed_method_descriptors(
    repo_root: &Path,
    descriptors: &[ToolRuleDescriptor],
) -> Result<(), String> {
    let declared =
        validate_tool_descriptor_fields("CLIPPY_DISALLOWED_METHOD_DESCRIPTORS", descriptors)?;
    let clippy_path = repo_root.join(".cargo/clippy.toml");
    let raw = fs::read_to_string(&clippy_path)
        .map_err(|err| format!("failed to read `{}`: {err}", clippy_path.display()))?;
    let parsed: toml::Value = toml::from_str(&raw)
        .map_err(|err| format!("failed to parse `{}`: {err}", clippy_path.display()))?;

    let mut actual = BTreeSet::new();
    if let Some(entries) = parsed.get("disallowed-methods").and_then(toml::Value::as_array) {
        for item in entries {
            let path = item
                .as_str()
                .or_else(|| item.get("path").and_then(toml::Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(path) = path {
                actual.insert(path.to_owned());
            }
        }
    }

    ensure_exact_key_parity(
        "CLIPPY_DISALLOWED_METHOD_DESCRIPTORS",
        &clippy_path,
        &declared,
        &actual,
    )
}

pub(crate) fn validate_cargo_deny_descriptors(
    repo_root: &Path,
    descriptors: &[ToolRuleDescriptor],
) -> Result<(), String> {
    let declared = validate_tool_descriptor_fields("CARGO_DENY_RULE_DESCRIPTORS", descriptors)?;
    let deny_path = repo_root.join(".cargo/deny.toml");
    let raw = fs::read_to_string(&deny_path)
        .map_err(|err| format!("failed to read `{}`: {err}", deny_path.display()))?;
    let parsed: toml::Value = toml::from_str(&raw)
        .map_err(|err| format!("failed to parse `{}`: {err}", deny_path.display()))?;

    let mut actual = BTreeSet::new();
    if parsed.get("licenses").and_then(|l| l.get("allow")).and_then(toml::Value::as_array).is_some()
    {
        actual.insert("licenses.allow".to_owned());
    }
    if let Some(bans) = parsed.get("bans").and_then(toml::Value::as_table) {
        if bans.get("wildcards").and_then(toml::Value::as_str) == Some("deny") {
            actual.insert("bans.wildcards".to_owned());
        }
        if let Some(deny_list) = bans.get("deny").and_then(toml::Value::as_array) {
            for item in deny_list {
                if let Some(crate_name) = item.get("crate").and_then(toml::Value::as_str) {
                    actual.insert(format!("bans.deny.{crate_name}"));
                }
            }
        }
    }
    if let Some(sources) = parsed.get("sources").and_then(toml::Value::as_table) {
        for key in ["unknown-registry", "unknown-git", "required-git-spec"] {
            if sources.contains_key(key) {
                actual.insert(format!("sources.{key}"));
            }
        }
    }

    ensure_exact_key_parity("CARGO_DENY_RULE_DESCRIPTORS", &deny_path, &declared, &actual)
}

fn ensure_exact_key_parity(
    manifest_name: &str,
    config_path: &Path,
    declared: &BTreeSet<String>,
    actual: &BTreeSet<String>,
) -> Result<(), String> {
    for key in actual {
        if !declared.contains(key) {
            return Err(format!(
                "missing `{manifest_name}` prose descriptor for `{key}` configured in `{}`",
                config_path.display()
            ));
        }
    }
    for key in declared {
        if !actual.contains(key) {
            return Err(format!(
                "stale `{manifest_name}` prose descriptor `{key}` is not configured in `{}`",
                config_path.display()
            ));
        }
    }
    Ok(())
}

/// Parse all rules from `rules/ast-grep/primitive-obsession.yml` and validate
/// their embedded prose `note:` metadata (`stratum`, `origin_task`, `distinction`,
/// `revisit_when`).
pub(crate) fn parse_ast_grep_rule_preferences(
    repo_root: &Path,
) -> Result<Vec<PreferenceUnionEntry>, String> {
    let rules_path = repo_root.join("rules/ast-grep/primitive-obsession.yml");
    let raw = fs::read_to_string(&rules_path)
        .map_err(|err| format!("failed to read `{}`: {err}", rules_path.display()))?;
    let docs = YamlLoader::load_from_str(&raw)
        .map_err(|err| format!("failed to parse YAML in `{}`: {err}", rules_path.display()))?;

    if docs.is_empty() {
        return Err(format!("no ast-grep rules found in `{}`", rules_path.display()));
    }

    let mut entries = Vec::new();
    for (idx, doc) in docs.iter().enumerate() {
        let Some(map) = doc.as_hash() else {
            return Err(format!(
                "ast-grep document #{idx} in `{}` is not a YAML mapping",
                rules_path.display()
            ));
        };
        let id = yaml_non_empty_str(map, "id", &rules_path, idx)?;
        let message = yaml_non_empty_str(map, "message", &rules_path, idx)?;
        let note = yaml_non_empty_str(map, "note", &rules_path, idx)?;

        let mut stratum_raw: Option<String> = None;
        let mut origin_task: Option<String> = None;
        let mut distinction: Option<String> = None;
        let mut revisit_when: Option<String> = None;

        for line in note.lines() {
            let trimmed = line.trim();
            if let Some((k, v)) = trimmed.split_once(':') {
                let val = v.trim();
                if val.is_empty() {
                    continue;
                }
                match k.trim() {
                    "stratum" => stratum_raw = Some(val.to_owned()),
                    "origin_task" => origin_task = Some(val.to_owned()),
                    "distinction" => distinction = Some(val.to_owned()),
                    "revisit_when" => revisit_when = Some(val.to_owned()),
                    _ => {}
                }
            }
        }

        let stratum_str = stratum_raw.ok_or_else(|| {
            format!(
                "ast-grep rule `{id}` in `{}` is missing `stratum:` in `note`",
                rules_path.display()
            )
        })?;
        let stratum = WorkStratum::parse_flexible(&stratum_str).map_err(|err| {
            format!(
                "ast-grep rule `{id}` in `{}` has invalid `stratum`: {err}",
                rules_path.display()
            )
        })?;
        let origin_task = origin_task.ok_or_else(|| {
            format!(
                "ast-grep rule `{id}` in `{}` is missing `origin_task:` in `note`",
                rules_path.display()
            )
        })?;
        let distinction = distinction.ok_or_else(|| {
            format!(
                "ast-grep rule `{id}` in `{}` is missing `distinction:` in `note`",
                rules_path.display()
            )
        })?;
        let revisit_when = revisit_when.ok_or_else(|| {
            format!(
                "ast-grep rule `{id}` in `{}` is missing `revisit_when:` in `note`",
                rules_path.display()
            )
        })?;

        entries.push(PreferenceUnionEntry {
            id: id.clone(),
            source: "ast-grep".to_owned(),
            stratum,
            rule: message,
            distinction,
            origin_task,
            enforcement_owner: format!(
                "rules/ast-grep/primitive-obsession.yml::{id} via cargo xtask primitive-audit (active)"
            ),
            revisit_when,
        });
    }
    Ok(entries)
}

fn yaml_non_empty_str(
    map: &yaml_rust2::yaml::Hash,
    key: &str,
    path: &Path,
    idx: usize,
) -> Result<String, String> {
    let val = map
        .get(&Yaml::String(key.to_owned()))
        .and_then(Yaml::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("ast-grep rule #{idx} in `{}` is missing non-empty `{key}`", path.display())
        })?;
    Ok(val.to_owned())
}

/// Parse residual prose preferences from `spec/PREFERENCES.md`, requiring every
/// entry under a `## ` section to carry a valid `stratum` metadata bullet.
pub(crate) fn parse_residual_preferences(
    repo_root: &Path,
) -> Result<Vec<PreferenceUnionEntry>, String> {
    let path = repo_root.join("spec/PREFERENCES.md");
    let content = fs::read_to_string(&path)
        .map_err(|err| format!("failed to read `{}`: {err}", path.display()))?;

    let mut raw_entries: Vec<(usize, &str, Vec<&str>)> = Vec::new();
    let mut active_fence: Option<(u8, usize)> = None;
    let mut in_section = false;
    let mut current: Option<(usize, &str, Vec<&str>)> = None;

    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if let Some((fence_byte, fence_len)) = active_fence {
            if is_closing_fence(line, fence_byte, fence_len) {
                active_fence = None;
            }
            if let Some((_, _, ref mut lines)) = current {
                lines.push(line);
            }
            continue;
        }
        if let Some(fence) = parse_opening_fence(line) {
            active_fence = Some(fence);
            if let Some((_, _, ref mut lines)) = current {
                lines.push(line);
            }
            continue;
        }
        if line.starts_with("## ") {
            if let Some(entry) = current.take() {
                raw_entries.push(entry);
            }
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        if line.starts_with("- ") || line.starts_with("* ") {
            if let Some(entry) = current.take() {
                raw_entries.push(entry);
            }
            current = Some((line_no, line, Vec::new()));
        } else if let Some((_, _, ref mut lines)) = current {
            lines.push(line);
        }
    }
    if let Some(entry) = current.take() {
        raw_entries.push(entry);
    }

    let mut entries = Vec::with_capacity(raw_entries.len());
    for (start_line, first, rest) in raw_entries {
        entries.push(parse_single_residual_entry(&path, start_line, first, &rest)?);
    }
    Ok(entries)
}

fn parse_single_residual_entry(
    path: &Path,
    start_line: usize,
    first: &str,
    rest_lines: &[&str],
) -> Result<PreferenceUnionEntry, String> {
    let body =
        first.strip_prefix("- ").or_else(|| first.strip_prefix("* ")).unwrap_or(first).trim();
    let title = body
        .strip_prefix("**")
        .and_then(|rest| rest.split_once("**"))
        .map_or_else(|| body.to_owned(), |(t, _)| t.trim_end_matches(':').trim().to_owned());

    let mut stratum: Option<WorkStratum> = None;
    let mut origin_task = String::new();
    let mut enforcement_owner = String::new();
    let mut revisit_when = String::new();
    let mut prose = vec![body];
    let mut active_meta: Option<&'static str> = None;

    for &line in rest_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            active_meta = None;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- `stratum`:") {
            stratum = Some(WorkStratum::parse_flexible(rest).map_err(|err| {
                format!("preference `{title}` at `{}:{start_line}`: {err}", path.display())
            })?);
            active_meta = None;
        } else if let Some(rest) = trimmed.strip_prefix("- `origin_task`:") {
            rest.trim().clone_into(&mut origin_task);
            active_meta = Some("origin_task");
        } else if let Some(rest) = trimmed.strip_prefix("- `enforcement_owner`:") {
            rest.trim().clone_into(&mut enforcement_owner);
            active_meta = Some("enforcement_owner");
        } else if let Some(rest) = trimmed.strip_prefix("- `Revisit when:`") {
            rest.trim().clone_into(&mut revisit_when);
            active_meta = Some("revisit_when");
        } else if let Some(slot) = active_meta {
            let target = match slot {
                "origin_task" => &mut origin_task,
                "enforcement_owner" => &mut enforcement_owner,
                _ => &mut revisit_when,
            };
            if !target.is_empty() {
                target.push(' ');
            }
            target.push_str(trimmed);
        } else {
            prose.push(trimmed);
        }
    }

    let stratum = stratum.ok_or_else(|| {
        format!(
            "preference `{title}` at `{}:{start_line}` is missing `- `stratum`:` metadata",
            path.display()
        )
    })?;

    Ok(PreferenceUnionEntry {
        id: title,
        source: "spec/PREFERENCES.md".to_owned(),
        stratum,
        rule: prose.join(" "),
        distinction:
            "Residual engineering judgment enforced via rubric and review until mechanized."
                .to_owned(),
        origin_task,
        enforcement_owner,
        revisit_when,
    })
}

/// Format the prose union grouped by [`WorkStratum`] (`L4` -> `L3` -> `L2` -> `L1`).
#[must_use]
pub(crate) fn format_preferences_union(
    entries: &[PreferenceUnionEntry],
    filter: Option<WorkStratum>,
) -> String {
    let mut out = String::from(
        "# Symbiote True Preferences Union (Deterministic Tools U Residual Prose)\n\n",
    );
    let strata: Vec<WorkStratum> = match filter {
        Some(only) => vec![only],
        None => WorkStratum::members().to_vec(),
    };

    let total: usize =
        entries.iter().filter(|entry| filter.is_none_or(|s| entry.stratum == s)).count();
    let _ = writeln!(out, "Total entries: {total}\n");

    for stratum in strata {
        let group: Vec<&PreferenceUnionEntry> =
            entries.iter().filter(|entry| entry.stratum == stratum).collect();
        let _ = writeln!(out, "## {} ({})\n", stratum.as_str(), group.len());
        for entry in group {
            let _ = writeln!(out, "- **{}** [{}]: {}", entry.id, entry.source, entry.rule);
            let _ = writeln!(out, "    - `distinction`: {}", entry.distinction);
            let _ = writeln!(out, "    - `origin_task`: {}", entry.origin_task);
            let _ = writeln!(out, "    - `enforcement_owner`: {}", entry.enforcement_owner);
            let _ = writeln!(out, "    - `Revisit when:` {}", entry.revisit_when);
        }
        out.push('\n');
    }
    out
}

#[cfg(test)]
#[path = "../tests/unit/preferences.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/preferences.rs"]
mod proptests;
