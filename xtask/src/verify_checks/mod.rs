//! Mechanical SDLC ratchet checks invoked by `cargo xtask verify`.

mod cfg_resolver;
mod composition_root;
mod gherkin;
mod glossary;
mod import_resolver;
mod json_schema;
mod port_parity;
mod rust_lexer;
mod skills;
mod source_hygiene;
mod syn_helpers;
mod test_layout;
mod verin_pin;
mod verin_verus;
mod workflows;
mod workspace;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(test)]
use cfg_resolver::{CfgExpr, Satisfiability, parse_cfg_expr_tokens};
pub(crate) use composition_root::check_composition_root_isolation;
#[cfg(test)]
use composition_root::{
    AssocCallKind, COMPOSITION_ROOT_ALLOWLIST, CONCRETE_REAL_WORLD_PORTS, CompositionRootAllowance,
    ConcreteRealWorldPort, check_composition_root_isolation_with,
    verify_concrete_port_definition_exists,
};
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
use glossary::{extract_backtick_tokens, is_word_or_hyphen_char};
#[cfg(test)]
use import_resolver::{ImportTarget, push_unique_resolved_bounded, push_unique_target_bounded};
pub(crate) use json_schema::check_generic_json_schema_id;
#[cfg(test)]
use json_schema::find_generic_json_schema_impl_missing_schema_id;
pub(crate) use port_parity::check_port_parity;
#[cfg(test)]
use port_parity::check_port_parity_with;
use port_parity::{PUBLIC_TRAIT_MANIFEST, PublicTraitKind, PublicTraitManifestEntry};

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
use syn::visit::{self, Visit};
use syn_helpers::unraw_ident;
#[cfg(test)]
use test_layout::check_tests_before_proptests_in_source;
pub(crate) use test_layout::{check_external_test_layout, check_tests_before_proptests};
#[cfg(test)]
use verin_pin::parse_crate_verus_manifest;
use verin_pin::resolve_dep_package_from_spec;
pub(crate) use verin_pin::{check_verin_pin_parity, check_verus_feature_forwarding};
pub(crate) use verin_verus::check_verin_crates_enable_verus;
#[cfg(test)]
use verin_verus::{check_verin_crates_enable_verus_with_allowlist, source_uses_verin_macros};
pub(crate) use workflows::check_github_workflows_pinned;
#[cfg(test)]
use workflows::find_workflow_pinning_violation;
use workspace::discover_workspace_member_manifests;
use yaml_rust2::{Yaml, YamlLoader};

use crate::collect_files;

/// Structured constraint provenance for a mechanical `cargo xtask verify` check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VerifyCheckDescriptor {
    /// Exact function name invoked by `run_verify` or `verify_checks::run_all`.
    pub(crate) name: &'static str,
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
        origin_task: "T-VERIFY-RATCHET (layer-scoped in T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/glossary.rs::check_glossary_forbidden_synonyms) (active)",
        revisit_when: "a sentence-level STE and glossary linter replaces token-based synonym matching",
    },
    VerifyCheckDescriptor {
        name: "check_no_personal_paths",
        origin_task: "T-VERIFY-RATCHET",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/source_hygiene.rs::check_no_personal_paths) (active)",
        revisit_when: "repository artifact generation no longer runs in local developer checkouts",
    },
    VerifyCheckDescriptor {
        name: "check_tests_before_proptests",
        origin_task: "T-VERIFY-RATCHET",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/test_layout.rs::check_tests_before_proptests) (active)",
        revisit_when: "rti stops depending on module declaration order between tests and proptests",
    },
    VerifyCheckDescriptor {
        name: "check_external_test_layout",
        origin_task: "T-REFACTOR-TEST-LAYOUT-UNIT-INTEGRATION-PROPERTY",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/test_layout.rs::check_external_test_layout) (active)",
        revisit_when: "workspace test layout conventions change or cargo-verus-mutants natively isolates inline test modules",
    },
    VerifyCheckDescriptor {
        name: "check_verus_feature_forwarding",
        origin_task: "T-VERIFY-RATCHET (workspace-dep resolution hardened in T-DEPS-VERIN-PORTABLE-PIN)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/verin_pin.rs::check_verus_feature_forwarding) (active)",
        revisit_when: "Cargo or Verus automatically propagates the verus feature across workspace dependencies",
    },
    VerifyCheckDescriptor {
        name: "check_verin_crates_enable_verus",
        origin_task: "T-AUDIT-VERIN (commit 278de4ce; migrated to syn AST in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/verin_verus.rs::check_verin_crates_enable_verus) (active)",
        revisit_when: "verin unconditionally requires Verus verification metadata on every consuming package",
    },
    VerifyCheckDescriptor {
        name: "check_no_load_snapshot_unwrap_or_default",
        origin_task: "T-SDLC-RATCHET-W2",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/source_hygiene.rs::check_no_load_snapshot_unwrap_or_default) (active)",
        revisit_when: "a workspace-wide dylint or Clippy lint rejects all fallible Result unwrap_or_default swallowing",
    },
    VerifyCheckDescriptor {
        name: "check_no_oracle_fingerprint_sort",
        origin_task: "T-SDLC-RATCHET-W2",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/source_hygiene.rs::check_no_oracle_fingerprint_sort) (active)",
        revisit_when: "ExecutionView outputs are proven canonically ordered in Verus and StateFingerprint takes immutable slices only",
    },
    VerifyCheckDescriptor {
        name: "check_skills_artifacts",
        origin_task: "T-SDLC-RATCHET-W2",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/skills.rs::check_skills_artifacts) (active)",
        revisit_when: "an upstream skills validator enforces symbiote-* naming, frontmatter schema, index parity, and relative links in CI",
    },
    VerifyCheckDescriptor {
        name: "check_gherkin_scenario_tag_parity",
        origin_task: "T-BACKFILL-GHERKIN-PARITY (commit 8a453d8f; executable-test binding enforced in T-VERIFY-GATE-AND-DOC-HONESTY)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/gherkin.rs::check_gherkin_scenario_tag_parity) (active)",
        revisit_when: "behavioral contracts move to a compiler-checked executable specification runner",
    },
    VerifyCheckDescriptor {
        name: "check_gherkin_no_implementation_leakage",
        origin_task: "T-REFACTOR-GHERKIN-CONTRACT-DECOUPLING",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/gherkin.rs::check_gherkin_no_implementation_leakage) (active)",
        revisit_when: "Gherkin steps are parsed against a closed domain DSL grammar that rejects Rust symbols and test-double names",
    },
    VerifyCheckDescriptor {
        name: "check_generic_json_schema_id",
        origin_task: "T-BUG-SCHEMA-IDENTITY-AND-FEATURES (migrated to syn AST in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/json_schema.rs::check_generic_json_schema_id) (active)",
        revisit_when: "schemars natively includes generic type arguments in generated schema_id values without collision",
    },
    VerifyCheckDescriptor {
        name: "check_github_workflows_pinned",
        origin_task: "T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV (YAML parser hardened in T-VERIFY-GATE-HARDENING-CODEX)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/workflows.rs::check_github_workflows_pinned) (active)",
        revisit_when: "GitHub repository rulesets enforce commit-SHA action pinning and explicit runner versions natively",
    },
    VerifyCheckDescriptor {
        name: "check_verin_pin_parity",
        origin_task: "T-DEPS-VERIN-PORTABLE-PIN (hardened in T-VERIFY-VERIN-PIN-CODEX)",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/verin_pin.rs::check_verin_pin_parity) (active)",
        revisit_when: "verin is published as a versioned crate on crates.io and xtask shares the workspace lockfile",
    },
    VerifyCheckDescriptor {
        name: "check_port_parity",
        origin_task: "T-VERIFY-PORT-PARITY",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/port_parity.rs::check_port_parity) (active)",
        revisit_when: "a compiler macro or trait registry guarantees every injectable port trait has a symbiote-sim implementation",
    },
    VerifyCheckDescriptor {
        name: "check_architecture_doc_parity",
        origin_task: "T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/mod.rs::check_architecture_doc_parity) (active)",
        revisit_when: "docs/architecture.md crate and trait tables are generated mechanically from Cargo.toml and PUBLIC_TRAIT_MANIFEST",
    },
    VerifyCheckDescriptor {
        name: "check_crate_tier_dependencies",
        origin_task: "T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/mod.rs::check_crate_tier_dependencies) (active)",
        revisit_when: "Cargo natively supports declarative workspace dependency layer policies",
    },
    VerifyCheckDescriptor {
        name: "check_composition_root_isolation",
        origin_task: "T-VERIFY-PORT-PARITY",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/composition_root/mod.rs::check_composition_root_isolation) (active)",
        revisit_when: "Rust crate visibility or sealed composition-root capability tokens reject direct concrete port construction at compile time",
    },
    VerifyCheckDescriptor {
        name: "check_xtask_command_doc_parity",
        origin_task: "T-VERIFY-GATE-AND-DOC-HONESTY",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/mod.rs::check_xtask_command_doc_parity) (active)",
        revisit_when: "CLI command documentation is generated directly from TaskCommand metadata",
    },
    VerifyCheckDescriptor {
        name: "check_plan_yaml_provenance",
        origin_task: "T-VERIFY-GATE-AND-DOC-HONESTY",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/mod.rs::check_plan_yaml_provenance) (active)",
        revisit_when: "dag-chart validate enforces reachable git_head_revision OIDs and mandatory evidence records natively",
    },
    VerifyCheckDescriptor {
        name: "check_constraint_provenance",
        origin_task: "T-VERIFY-CONSTRAINT-PROVENANCE-SWEEP",
        enforcement_owner: "xtask verify (xtask/src/verify_checks/mod.rs::check_constraint_provenance) (active)",
        revisit_when: "all preferences, checks, and allowlists are stored in a single schema-validated constraint manifest",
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
        name: "UNVERIFIED_VERIN_CRATE_ALLOWLIST",
        source_file: "xtask/src/verify_checks/verin_verus.rs",
        origin_task: "T-AUDIT-VERIN (commit 278de4ce)",
        enforcement_owner: "xtask verify (check_verin_crates_enable_verus) (active)",
        revisit_when: "apps/symbiote and crates/symbiote-adapter-llm enable [package.metadata.verus] verify = true (shrinking ratchet fails automatically once stale)",
    },
    AllowlistProvenanceDescriptor {
        name: "COMPOSITION_ROOT_ALLOWLIST",
        source_file: "xtask/src/verify_checks/composition_root/mod.rs",
        origin_task: "T-VERIFY-PORT-PARITY (updated in T-SEAM-CLOCK-AND-PROCESS-CONTROL)",
        enforcement_owner: "xtask verify (check_composition_root_isolation) (active)",
        revisit_when: "convenience constructors (StdProcessRunner::new, CliWorkerPort::new, OpenResponsesWorkerPort::new) are removed or sealed behind composition-root capability tokens",
    },
    AllowlistProvenanceDescriptor {
        name: "PLAN_BROKEN_OID_ALLOWLIST",
        source_file: "xtask/src/verify_checks/mod.rs",
        origin_task: "T-VERIFY-GATE-AND-DOC-HONESTY (emptied in T-AUDIT-COMPLETED-PLAN-CLAUSE-PARITY)",
        enforcement_owner: "xtask verify (check_plan_yaml_provenance) (active)",
        revisit_when: "keep permanently empty; remove only if historical OID waiver test scaffolding is retired",
    },
    AllowlistProvenanceDescriptor {
        name: "PLAN_MISSING_EVIDENCE_ALLOWLIST",
        source_file: "xtask/src/verify_checks/mod.rs",
        origin_task: "T-VERIFY-GATE-AND-DOC-HONESTY (emptied in T-AUDIT-COMPLETED-PLAN-CLAUSE-PARITY)",
        enforcement_owner: "xtask verify (check_plan_yaml_provenance) (active)",
        revisit_when: "keep permanently empty; remove only if historical evidence waiver test scaffolding is retired",
    },
    AllowlistProvenanceDescriptor {
        name: "ALLOWED_INTRA_TIER_DESIGN_EDGES",
        source_file: "xtask/src/verify_checks/mod.rs",
        origin_task: "T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC, T-REFACTOR-SHARED-PROVIDER-CONTRACT-CRATE",
        enforcement_owner: "xtask verify (check_crate_tier_dependencies) (active)",
        revisit_when: "symbiote-scheduler/symbiote-kernel or symbiote-provider-contract/symbiote-runtime move to distinct architectural tiers or merge",
    },
    AllowlistProvenanceDescriptor {
        name: "LATERAL_TIER_DEBT_ALLOWLIST",
        source_file: "xtask/src/verify_checks/mod.rs",
        origin_task: "T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC, T-REFACTOR-SHARED-PROVIDER-CONTRACT-CRATE",
        enforcement_owner: "xtask verify (check_crate_tier_dependencies) (active)",
        revisit_when: "T-EFF-NATIVE-PROVIDERS replaces CurlHttpTransport with native HTTP so symbiote-adapter-llm drops its remaining ProcessRunner dependency on symbiote-adapter-cli",
    },
];

/// Run all mechanical SDLC ratchet checks against `repo_root`.
pub(crate) fn run_all(repo_root: &Path) -> Result<(), String> {
    check_glossary_forbidden_synonyms(repo_root)?;
    check_no_personal_paths(repo_root)?;
    check_tests_before_proptests(repo_root)?;
    check_external_test_layout(repo_root)?;
    check_verus_feature_forwarding(repo_root)?;
    check_verin_crates_enable_verus(repo_root)?;
    check_no_load_snapshot_unwrap_or_default(repo_root)?;
    check_no_oracle_fingerprint_sort(repo_root)?;
    check_skills_artifacts(repo_root)?;
    check_gherkin_scenario_tag_parity(repo_root)?;
    check_gherkin_no_implementation_leakage(repo_root)?;
    check_generic_json_schema_id(repo_root)?;
    check_github_workflows_pinned(repo_root)?;
    check_verin_pin_parity(repo_root)?;
    check_port_parity(repo_root)?;
    check_architecture_doc_parity(repo_root)?;
    check_crate_tier_dependencies(repo_root)?;
    check_composition_root_isolation(repo_root)?;
    check_xtask_command_doc_parity(repo_root)?;
    check_plan_yaml_provenance(repo_root)?;
    check_constraint_provenance(repo_root)?;
    Ok(())
}

/// Enforce that every documented `cargo xtask <cmd>` in `AGENTS.md`, `docs/`,
/// `spec/`, and `skills/` parses as a real `TaskCommand` unless explicitly
/// annotated `planned (<TASK-ID>)` on the same sentence/line.
pub(crate) fn check_xtask_command_doc_parity(repo_root: &Path) -> Result<(), String> {
    let mut md_files = Vec::new();
    let agents_md = repo_root.join("AGENTS.md");
    if agents_md.is_file() {
        md_files.push(agents_md);
    }
    for root in ["docs", "spec", "skills"] {
        let mut dir_files = Vec::new();
        collect_files(&repo_root.join(root), &mut dir_files)?;
        dir_files.sort();
        for file in dir_files {
            if file.extension().and_then(|e| e.to_str()) == Some("md") {
                md_files.push(file);
            }
        }
    }

    for file in md_files {
        let content = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        check_xtask_commands_in_markdown(&file, &content)?;
    }

    Ok(())
}

fn check_xtask_commands_in_markdown(file: &Path, content: &str) -> Result<(), String> {
    let lines: Vec<&str> = content.lines().collect();
    let mut active_fence: Option<(u8, usize)> = None;

    for (line_idx, &line) in lines.iter().enumerate() {
        if let Some((fence_byte, fence_len)) = active_fence {
            if is_closing_fence(line, fence_byte, fence_len) {
                active_fence = None;
                continue;
            }
            let trimmed = line.trim_start();
            if trimmed.starts_with('#') {
                continue;
            }
            for cmd in extract_cargo_xtask_subcommands(trimmed) {
                if !crate::is_valid_xtask_command(cmd) && !contains_nonempty_planned_paren(line) {
                    return Err(format!(
                        "unknown `cargo xtask {cmd}` in fenced code block at `{}:{}` (not a valid TaskCommand)",
                        file.display(),
                        line_idx + 1,
                    ));
                }
            }
            continue;
        }

        if let Some(fence) = parse_opening_fence(line) {
            active_fence = Some(fence);
            continue;
        }

        for (span_start, span_end, span_text) in extract_inline_backtick_spans(line) {
            for cmd in extract_cargo_xtask_subcommands(span_text) {
                if crate::is_valid_xtask_command(cmd) {
                    continue;
                }
                if has_planned_annotation_in_sentence(&lines, line_idx, span_start, span_end) {
                    continue;
                }
                return Err(format!(
                    "unknown `cargo xtask {cmd}` documented at `{}:{}` (not a valid TaskCommand and not annotated `planned (<TASK-ID>)` on the same sentence/line)",
                    file.display(),
                    line_idx + 1,
                ));
            }
        }
    }

    Ok(())
}

fn parse_opening_fence(line: &str) -> Option<(u8, usize)> {
    let trimmed = line.trim_start();
    let first = *trimmed.as_bytes().first()?;
    if first != b'`' && first != b'~' {
        return None;
    }
    let count = trimmed.bytes().take_while(|&b| b == first).count();
    (count >= 3).then_some((first, count))
}

fn is_closing_fence(line: &str, fence_byte: u8, min_len: usize) -> bool {
    let trimmed = line.trim();
    let count = trimmed.bytes().take_while(|&b| b == fence_byte).count();
    count >= min_len && count == trimmed.len()
}

fn extract_inline_backtick_spans(line: &str) -> Vec<(usize, usize, &str)> {
    let bytes = line.as_bytes();
    let len = bytes.len();
    let mut spans = Vec::new();
    let mut i = 0;

    while i < len {
        if bytes[i] != b'`' {
            i += 1;
            continue;
        }
        let tick_start = i;
        while i < len && bytes[i] == b'`' {
            i += 1;
        }
        let tick_len = i - tick_start;
        let content_start = i;

        let mut j = content_start;
        let mut found_close = None;
        while j < len {
            if bytes[j] != b'`' {
                j += 1;
                continue;
            }
            let close_start = j;
            while j < len && bytes[j] == b'`' {
                j += 1;
            }
            if j - close_start == tick_len {
                found_close = Some((close_start, j));
                break;
            }
        }

        if let Some((close_start, close_end)) = found_close {
            spans.push((tick_start, close_end, &line[content_start..close_start]));
            i = close_end;
        }
    }

    spans
}

fn extract_cargo_xtask_subcommands(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut cmds = Vec::new();
    let mut idx = 0;

    while idx < len {
        let Some(rel) = text[idx..].find("cargo") else {
            break;
        };
        let cargo_start = idx + rel;
        let cargo_end = cargo_start + "cargo".len();
        let prev_ok = cargo_start == 0
            || bytes[cargo_start - 1].is_ascii_whitespace()
            || matches!(bytes[cargo_start - 1], b';' | b'&' | b'|' | b'(' | b',');
        idx = cargo_end;
        if !prev_ok || cargo_end >= len || !bytes[cargo_end].is_ascii_whitespace() {
            continue;
        }

        let mut cur = cargo_end;
        while cur < len && matches!(bytes[cur], b' ' | b'\t') {
            cur += 1;
        }
        if !text[cur..].starts_with("xtask") {
            continue;
        }
        let xtask_end = cur + "xtask".len();
        if xtask_end < len && !bytes[xtask_end].is_ascii_whitespace() {
            continue;
        }

        let mut sub_start = xtask_end;
        while sub_start < len && matches!(bytes[sub_start], b' ' | b'\t') {
            sub_start += 1;
        }
        if sub_start >= len {
            continue;
        }
        let mut sub_end = sub_start;
        while sub_end < len && !bytes[sub_end].is_ascii_whitespace() {
            sub_end += 1;
        }
        let raw_token = text[sub_start..sub_end].trim_end_matches([';', ',', ')', ']', '.']);
        if raw_token.is_empty()
            || raw_token.starts_with('-')
            || (raw_token.starts_with('<') && raw_token.ends_with('>'))
        {
            continue;
        }
        cmds.push(raw_token);
        idx = sub_end;
    }

    cmds
}

fn is_clause_boundary_after(bytes: &[u8], pos: usize) -> bool {
    match bytes[pos] {
        b'|' => true,
        b'.' | b';' | b'!' | b'?' => pos + 1 == bytes.len() || bytes[pos + 1].is_ascii_whitespace(),
        _ => false,
    }
}

fn is_markdown_block_break(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.is_empty()
        || trimmed.starts_with('#')
        || trimmed.starts_with('|')
        || parse_opening_fence(line).is_some()
}

fn starts_markdown_list_item(line: &str) -> bool {
    let trimmed = line.trim_start();
    if trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("+ ") {
        return true;
    }
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    digits > 0
        && trimmed.as_bytes().get(digits) == Some(&b'.')
        && trimmed.as_bytes().get(digits + 1) == Some(&b' ')
}

fn has_planned_annotation_in_sentence(
    lines: &[&str],
    line_idx: usize,
    span_start: usize,
    span_end: usize,
) -> bool {
    let line = lines[line_idx];
    let bytes = line.as_bytes();

    let mut prefix_start = 0usize;
    let mut p = span_start;
    while p > 0 {
        p -= 1;
        if is_clause_boundary_after(bytes, p) {
            prefix_start = p + 1;
            break;
        }
    }

    let mut suffix_end = bytes.len();
    for (q, _) in bytes.iter().enumerate().skip(span_end) {
        if is_clause_boundary_after(bytes, q) {
            suffix_end = q + 1;
            break;
        }
    }

    let mut parts: Vec<&str> = Vec::new();

    if prefix_start == 0 && !line.trim_start().starts_with('|') && !starts_markdown_list_item(line)
    {
        let mut back_parts: Vec<&str> = Vec::new();
        let mut cur = line_idx;
        while cur > 0 {
            cur -= 1;
            let prev = lines[cur];
            if is_markdown_block_break(prev) {
                break;
            }
            let prev_trimmed = prev.trim_end();
            if prev_trimmed.ends_with(['.', ';', '!', '?']) {
                break;
            }
            let prev_bytes = prev.as_bytes();
            let mut cut = 0usize;
            for q in (0..prev_bytes.len()).rev() {
                if is_clause_boundary_after(prev_bytes, q) {
                    cut = q + 1;
                    break;
                }
            }
            back_parts.push(&prev[cut..]);
            if cut > 0 || starts_markdown_list_item(prev) {
                break;
            }
        }
        back_parts.reverse();
        parts.extend(back_parts);
    }

    parts.push(&line[prefix_start..suffix_end]);

    if suffix_end == bytes.len()
        && !line.trim_start().starts_with('|')
        && !line.trim_end().ends_with(['.', ';', '!', '?'])
    {
        let mut cur = line_idx + 1;
        while cur < lines.len() {
            let next = lines[cur];
            if is_markdown_block_break(next) || starts_markdown_list_item(next) {
                break;
            }
            let next_bytes = next.as_bytes();
            let mut cut = next_bytes.len();
            for q in 0..next_bytes.len() {
                if is_clause_boundary_after(next_bytes, q) {
                    cut = q + 1;
                    break;
                }
            }
            parts.push(&next[..cut]);
            if cut < next_bytes.len() || next.trim_end().ends_with(['.', ';', '!', '?']) {
                break;
            }
            cur += 1;
        }
    }

    let sentence = parts.join(" ");
    contains_nonempty_planned_paren(&sentence)
}

fn contains_nonempty_planned_paren(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let mut rest = lower.as_str();
    while let Some(pos) = rest.find("planned (") {
        let after_open = &rest[pos + "planned (".len()..];
        if let Some(close) = after_open.find(')') {
            let inside = after_open[..close].trim().trim_matches('`').trim();
            if !inside.is_empty() {
                return true;
            }
        }
        rest = after_open;
    }
    false
}

/// Shrinking allow-list of completed `plan.yaml` tasks with pre-existing
/// zero-padded unresolvable `git_head_revision` OIDs (emptied once all broken
/// OIDs were repaired).
///
/// Origin task: `T-VERIFY-GATE-AND-DOC-HONESTY`.
/// Revisit when: keep permanently empty; any non-empty entry would re-admit
/// unresolvable `git_head_revision` debt.
const PLAN_BROKEN_OID_ALLOWLIST: &[&str] = &[];

/// Shrinking allow-list of pre-v3 completed `plan.yaml` tasks that predate the
/// `evidence:` / `evidence_waived:` requirement (emptied once all 69 historical
/// tasks received explicit waiver records under
/// `T-AUDIT-COMPLETED-PLAN-CLAUSE-PARITY`).
///
/// Origin task: `T-VERIFY-GATE-AND-DOC-HONESTY`.
/// Revisit when: keep permanently empty; no completed task may omit evidence.
const PLAN_MISSING_EVIDENCE_ALLOWLIST: &[&str] = &[];

struct CompletedPlanTask {
    id: String,
    git_head_revision: Option<String>,
    has_evidence_or_waiver: bool,
    is_decision_record: bool,
}

/// Enforce that every `completed` task in `plan.yaml` has a resolvable
/// `git_head_revision` commit OID and a non-empty `evidence:` or
/// `evidence_waived:` field, governed by shrinking allow-lists for pre-v3 debt.
pub(crate) fn check_plan_yaml_provenance(repo_root: &Path) -> Result<(), String> {
    check_plan_yaml_provenance_with(
        repo_root,
        PLAN_BROKEN_OID_ALLOWLIST,
        PLAN_MISSING_EVIDENCE_ALLOWLIST,
    )
}

fn check_plan_yaml_provenance_with(
    repo_root: &Path,
    broken_oid_allowlist: &[&str],
    missing_evidence_allowlist: &[&str],
) -> Result<(), String> {
    let plan_path = repo_root.join("plan.yaml");
    if !plan_path.is_file() {
        return Err(format!("missing plan manifest `{}`", plan_path.display()));
    }
    let content = fs::read_to_string(&plan_path)
        .map_err(|err| format!("failed to read `{}`: {err}", plan_path.display()))?;
    let completed = parse_completed_plan_tasks(&plan_path, &content)?;

    let missing_ev_allowed: BTreeSet<&str> = missing_evidence_allowlist.iter().copied().collect();
    let mut observed_missing_ev = BTreeSet::new();
    for task in &completed {
        if !task.has_evidence_or_waiver {
            if missing_ev_allowed.contains(task.id.as_str()) {
                observed_missing_ev.insert(task.id.clone());
            } else {
                return Err(format!(
                    "completed task `{}` in `{}` lacks non-empty `evidence:` or `evidence_waived:`",
                    task.id,
                    plan_path.display(),
                ));
            }
        }
    }
    for &allowed in missing_evidence_allowlist {
        if !observed_missing_ev.contains(allowed) {
            return Err(format!(
                "stale PLAN_MISSING_EVIDENCE_ALLOWLIST entry `{allowed}`: remove it from `xtask/src/verify_checks.rs` to tighten the ratchet"
            ));
        }
    }

    let syntax_valid_oids: Vec<&str> = completed
        .iter()
        .filter_map(|task| task.git_head_revision.as_deref())
        .filter(|rev| is_valid_git_oid_syntax(rev))
        .collect();
    let is_shallow = is_git_shallow_repository(repo_root)?;
    let resolved_commits: BTreeSet<String> = if is_shallow {
        BTreeSet::new()
    } else {
        resolve_git_commit_oids_batch(repo_root, &syntax_valid_oids)?
    };

    let broken_oid_allowed: BTreeSet<&str> = broken_oid_allowlist.iter().copied().collect();
    let mut observed_broken_oids = BTreeSet::new();
    for task in &completed {
        let oid_problem = match task.git_head_revision.as_deref() {
            None if task.is_decision_record => None,
            None => Some("missing `git_head_revision`".to_owned()),
            Some(rev) if !is_valid_git_oid_syntax(rev) => {
                Some(format!("invalid OID syntax `{rev}`"))
            }
            Some(rev) if is_shallow => is_zero_padded_placeholder_oid(rev)
                .then(|| format!("zero-padded placeholder OID `{rev}`")),
            Some(rev) => (!resolved_commits.contains(rev))
                .then(|| format!("unresolvable commit OID `{rev}`")),
        };
        if let Some(reason) = oid_problem {
            if broken_oid_allowed.contains(task.id.as_str()) {
                observed_broken_oids.insert(task.id.clone());
            } else {
                return Err(format!(
                    "completed task `{}` in `{}` has invalid `git_head_revision`: {reason}",
                    task.id,
                    plan_path.display(),
                ));
            }
        }
    }
    for &allowed in broken_oid_allowlist {
        if !observed_broken_oids.contains(allowed) {
            return Err(format!(
                "stale PLAN_BROKEN_OID_ALLOWLIST entry `{allowed}`: remove it from `xtask/src/verify_checks.rs` to tighten the ratchet"
            ));
        }
    }

    Ok(())
}

fn yaml_value_is_non_empty(val: &Yaml) -> bool {
    match val {
        Yaml::String(s) => !s.trim().is_empty(),
        Yaml::Array(arr) => !arr.is_empty(),
        Yaml::Hash(map) => !map.is_empty(),
        Yaml::Integer(_) | Yaml::Real(_) | Yaml::Boolean(_) => true,
        Yaml::Null | Yaml::Alias(_) | Yaml::BadValue => false,
    }
}

fn parse_completed_plan_tasks(
    plan_path: &Path,
    content: &str,
) -> Result<Vec<CompletedPlanTask>, String> {
    let docs = YamlLoader::load_from_str(content)
        .map_err(|err| format!("failed to parse YAML in `{}`: {err}", plan_path.display()))?;
    let Some(root) = docs.first().and_then(Yaml::as_hash) else {
        return Err(format!("expected top-level YAML mapping in `{}`", plan_path.display()));
    };
    let tasks_key = Yaml::String("tasks".to_owned());
    let Some(tasks) = root.get(&tasks_key).and_then(Yaml::as_vec) else {
        return Err(format!("missing `tasks:` sequence in `{}`", plan_path.display()));
    };

    let id_key = Yaml::String("id".to_owned());
    let status_key = Yaml::String("status".to_owned());
    let rev_key = Yaml::String("git_head_revision".to_owned());
    let ev_key = Yaml::String("evidence".to_owned());
    let waived_key = Yaml::String("evidence_waived".to_owned());
    let decision_key = Yaml::String("decision".to_owned());
    let answer_key = Yaml::String("answer".to_owned());
    let decision_maker_key = Yaml::String("decision_maker".to_owned());

    let mut seen_ids = BTreeSet::new();
    let mut completed = Vec::new();
    for (idx, item) in tasks.iter().enumerate() {
        let Some(map) = item.as_hash() else {
            return Err(format!(
                "task entry #{idx} in `{}` is not a YAML mapping",
                plan_path.display(),
            ));
        };
        let Some(id) = map.get(&id_key).and_then(Yaml::as_str).map(str::trim) else {
            return Err(format!(
                "task entry #{idx} in `{}` is missing string `id`",
                plan_path.display(),
            ));
        };
        if id.is_empty() {
            return Err(format!("task entry #{idx} in `{}` has empty `id`", plan_path.display()));
        }
        if !seen_ids.insert(id.to_owned()) {
            return Err(format!("duplicate task `id` `{id}` in `{}`", plan_path.display()));
        }
        let status = map.get(&status_key).and_then(Yaml::as_str).map_or("", str::trim);
        if status != "completed" {
            continue;
        }
        let git_head_revision = map
            .get(&rev_key)
            .and_then(Yaml::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let has_evidence = map.get(&ev_key).is_some_and(yaml_value_is_non_empty);
        let has_waiver = map.get(&waived_key).is_some_and(yaml_value_is_non_empty);
        let is_decision_record = map.get(&decision_key).and_then(Yaml::as_hash).is_some_and(|d| {
            d.get(&answer_key).is_some_and(yaml_value_is_non_empty)
                && d.get(&decision_maker_key).is_some_and(yaml_value_is_non_empty)
                && d.get(&ev_key).is_some_and(yaml_value_is_non_empty)
        });
        completed.push(CompletedPlanTask {
            id: id.to_owned(),
            git_head_revision,
            has_evidence_or_waiver: has_evidence || has_waiver || is_decision_record,
            is_decision_record,
        });
    }

    Ok(completed)
}

fn is_valid_git_oid_syntax(rev: &str) -> bool {
    (7..=40).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_zero_padded_placeholder_oid(rev: &str) -> bool {
    rev.len() == 40 && rev.ends_with("0000000000000000")
}

fn is_git_shallow_repository(repo_root: &Path) -> Result<bool, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["rev-parse", "--is-shallow-repository"])
        .output()
        .map_err(|err| format!("failed to run `git rev-parse --is-shallow-repository`: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`git rev-parse --is-shallow-repository` failed in `{}`: {}",
            repo_root.display(),
            stderr.trim(),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "true")
}

fn resolve_git_commit_oids_batch(
    repo_root: &Path,
    oids: &[&str],
) -> Result<BTreeSet<String>, String> {
    let mut unique: Vec<&str> = Vec::new();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for &oid in oids {
        if seen.insert(oid) {
            unique.push(oid);
        }
    }
    if unique.is_empty() {
        return Ok(BTreeSet::new());
    }

    let mut child = Command::new("git")
        .arg("-C")
        .arg(repo_root)
        .args(["cat-file", "--batch-check=%(objecttype)"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to spawn `git cat-file --batch-check`: {err}"))?;

    if let Some(mut stdin) = child.stdin.take() {
        for oid in &unique {
            writeln!(stdin, "{oid}")
                .map_err(|err| format!("failed to write OID to `git cat-file`: {err}"))?;
        }
    }

    let output =
        child.wait_with_output().map_err(|err| format!("failed to await `git cat-file`: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git cat-file --batch-check` failed: {}", stderr.trim()));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    if lines.len() != unique.len() {
        return Err(format!(
            "`git cat-file --batch-check` returned {} lines for {} OIDs",
            lines.len(),
            unique.len(),
        ));
    }

    let mut resolved = BTreeSet::new();
    for (oid, line) in unique.iter().zip(lines.iter()) {
        if line.trim() == "commit" {
            resolved.insert((*oid).to_owned());
        }
    }
    Ok(resolved)
}

/// Verify that `docs/architecture.md` stays synchronized with root `Cargo.toml`
/// workspace members and `PUBLIC_TRAIT_MANIFEST` (every workspace package is
/// documented, zero stale `symbiote-*` crate names appear, and the trait
/// inventory table matches `PUBLIC_TRAIT_MANIFEST` in both directions).
pub(crate) fn check_architecture_doc_parity(repo_root: &Path) -> Result<(), String> {
    check_architecture_doc_parity_with(repo_root, PUBLIC_TRAIT_MANIFEST)
}

fn check_architecture_doc_parity_with(
    repo_root: &Path,
    manifest: &[PublicTraitManifestEntry],
) -> Result<(), String> {
    let root_manifest = repo_root.join("Cargo.toml");
    let root_toml = fs::read_to_string(&root_manifest)
        .map_err(|err| format!("failed to read `{}`: {err}", root_manifest.display()))?;
    let root_table: toml::Table = toml::from_str(&root_toml)
        .map_err(|err| format!("failed to parse `{}`: {err}", root_manifest.display()))?;
    let manifest_paths = discover_workspace_member_manifests(repo_root, &root_table)?;

    let mut workspace_packages: BTreeSet<String> = BTreeSet::new();
    for manifest_path in manifest_paths {
        let content = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let parsed: toml::Table = toml::from_str(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        let pkg_name = parsed
            .get("package")
            .and_then(toml::Value::as_table)
            .and_then(|pkg| pkg.get("name"))
            .and_then(toml::Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| format!("missing `[package] name` in `{}`", manifest_path.display()))?;
        workspace_packages.insert(pkg_name.to_owned());
    }

    let arch_path = repo_root.join("docs/architecture.md");
    let arch_md = fs::read_to_string(&arch_path)
        .map_err(|err| format!("failed to read `{}`: {err}", arch_path.display()))?;

    let mut backtick_tokens: BTreeSet<String> = BTreeSet::new();
    for line in arch_md.lines() {
        for tok in extract_backtick_tokens(line) {
            backtick_tokens.insert(tok.to_owned());
        }
    }

    for pkg in &workspace_packages {
        if !backtick_tokens.contains(pkg) {
            return Err(format!(
                "workspace package `{pkg}` is missing from `{}`",
                arch_path.display(),
            ));
        }
    }

    for tok in &backtick_tokens {
        let is_crate_token = tok.starts_with("symbiote-")
            && tok.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if is_crate_token && !workspace_packages.contains(tok) {
            return Err(format!(
                "stale crate reference `{tok}` in `{}` does not match any workspace package",
                arch_path.display(),
            ));
        }
    }

    let doc_traits = parse_architecture_trait_inventory(&arch_md)
        .map_err(|err| format!("invalid trait inventory in `{}`: {err}", arch_path.display()))?;

    let mut manifest_map: BTreeMap<(&str, &str), PublicTraitKind> = BTreeMap::new();
    for entry in manifest {
        if manifest_map.insert((entry.crate_name, entry.trait_name), entry.kind).is_some() {
            return Err(format!(
                "duplicate `PUBLIC_TRAIT_MANIFEST` entry `{}::{}`",
                entry.crate_name, entry.trait_name
            ));
        }
    }

    for ((crate_name, trait_name), expected_kind) in &manifest_map {
        let key = ((*crate_name).to_owned(), (*trait_name).to_owned());
        match doc_traits.get(&key) {
            None => {
                return Err(format!(
                    "`PUBLIC_TRAIT_MANIFEST` entry `{crate_name}::{trait_name}` ({expected_kind:?}) is missing from `{}` inventory table",
                    arch_path.display(),
                ));
            }
            Some(actual_kind) if actual_kind != expected_kind => {
                return Err(format!(
                    "`{}` lists `{crate_name}::{trait_name}` as `{actual_kind:?}`, expected `{expected_kind:?}`",
                    arch_path.display(),
                ));
            }
            Some(_) => {}
        }
    }

    for (crate_name, trait_name) in doc_traits.keys() {
        if !manifest_map.contains_key(&(crate_name.as_str(), trait_name.as_str())) {
            return Err(format!(
                "stale trait inventory entry `{crate_name}::{trait_name}` in `{}` is not in `PUBLIC_TRAIT_MANIFEST`",
                arch_path.display(),
            ));
        }
    }

    Ok(())
}

fn parse_architecture_trait_inventory(
    arch_md: &str,
) -> Result<BTreeMap<(String, String), PublicTraitKind>, String> {
    let mut in_table = false;
    let mut found_table = false;
    let mut entries: BTreeMap<(String, String), PublicTraitKind> = BTreeMap::new();

    for (line_idx, line) in arch_md.lines().enumerate() {
        let trimmed = line.trim();
        if !trimmed.starts_with('|') {
            if in_table {
                in_table = false;
            }
            continue;
        }
        let cells: Vec<&str> = trimmed.trim_matches('|').split('|').map(str::trim).collect();
        if !in_table {
            if cells.len() >= 3
                && cells[0].eq_ignore_ascii_case("Crate")
                && cells[1].eq_ignore_ascii_case("Trait")
                && cells[2].eq_ignore_ascii_case("Kind")
            {
                in_table = true;
                found_table = true;
            }
            continue;
        }
        if cells.first().is_some_and(|c| {
            !c.is_empty() && c.chars().all(|ch| ch == '-' || ch == ':' || ch.is_ascii_whitespace())
        }) {
            continue;
        }
        if cells.len() < 3 {
            return Err(format!(
                "trait inventory row on line {} has {} columns (expected at least 3)",
                line_idx + 1,
                cells.len(),
            ));
        }
        let crate_name = cells[0].trim_matches('`').trim();
        let trait_name = cells[1].trim_matches('`').trim();
        let kind_raw = cells[2].trim_matches('`').trim();
        if crate_name.is_empty() || trait_name.is_empty() {
            return Err(format!(
                "trait inventory row on line {} has empty Crate or Trait cell",
                line_idx + 1,
            ));
        }
        let kind = match kind_raw {
            "Port" => PublicTraitKind::Port,
            "DomainTrait" => PublicTraitKind::DomainTrait,
            other => {
                return Err(format!(
                    "line {} (`{crate_name}::{trait_name}`): invalid Kind `{other}` (expected `Port` or `DomainTrait`)",
                    line_idx + 1,
                ));
            }
        };
        if entries.insert((crate_name.to_owned(), trait_name.to_owned()), kind).is_some() {
            return Err(format!(
                "duplicate trait inventory entry `{crate_name}::{trait_name}` on line {}",
                line_idx + 1,
            ));
        }
    }

    if !found_table {
        return Err(
            "missing trait inventory table header `| Crate | Trait | Kind | ... |`".to_owned()
        );
    }

    Ok(entries)
}

/// Maximum valid architectural tier value declared in `[package.metadata.symbiote] tier`.
const MAX_SYMBIOTE_CRATE_TIER: u8 = 5;

/// Intentional intra-tier dependency edges that belong to the target architecture.
///
/// `origin_task`: `T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC`, `T-REFACTOR-SHARED-PROVIDER-CONTRACT-CRATE`.
/// `Revisit when:` `symbiote-scheduler`/`symbiote-kernel` or
/// `symbiote-provider-contract`/`symbiote-runtime` move to distinct
/// architectural tiers in `docs/architecture.md` or merge.
const ALLOWED_INTRA_TIER_DESIGN_EDGES: &[(&str, &str)] = &[
    ("symbiote-provider-contract", "symbiote-runtime"),
    ("symbiote-scheduler", "symbiote-kernel"),
];

/// Shrinking debt allowlist of lateral same-tier workspace dependencies.
///
/// `origin_task`: `T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC`, narrowed by
/// `T-REFACTOR-SHARED-PROVIDER-CONTRACT-CRATE` strictly to `CurlHttpTransport`'s
/// `ProcessRunner`/`ChildEnvPolicy` seam after shared wire DTOs, `PromptText`,
/// strict schemas, and ACL validation moved into `symbiote-provider-contract`.
/// `Revisit when:` `T-EFF-NATIVE-PROVIDERS` replaces `CurlHttpTransport` with
/// native HTTP and removes the remaining `symbiote-adapter-cli` dependency.
/// This list is a shrinking ratchet: any new lateral edge fails `cargo xtask verify`,
/// and any resolved entry fails until pruned here.
const LATERAL_TIER_DEBT_ALLOWLIST: &[(&str, &str)] =
    &[("symbiote-adapter-llm", "symbiote-adapter-cli")];

/// Enforce `[package.metadata.symbiote] tier = <0..=5>` across all workspace
/// members and verify strictly downward dependency direction (`dep.tier < pkg.tier`)
/// outside explicit intra-tier design edges and the shrinking lateral debt allowlist.
pub(crate) fn check_crate_tier_dependencies(repo_root: &Path) -> Result<(), String> {
    check_crate_tier_dependencies_with(
        repo_root,
        ALLOWED_INTRA_TIER_DESIGN_EDGES,
        LATERAL_TIER_DEBT_ALLOWLIST,
    )
}

struct CrateTierManifest {
    package_name: String,
    tier: u8,
    deps: Vec<String>,
}

fn parse_crate_tier_manifest(
    manifest_path: &Path,
    workspace_deps: &toml::Table,
) -> Result<CrateTierManifest, String> {
    let content = fs::read_to_string(manifest_path)
        .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
    let parsed: toml::Table = toml::from_str(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
    let package = parsed.get("package").and_then(toml::Value::as_table);
    let pkg_name = package
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| format!("missing `[package] name` in `{}`", manifest_path.display()))?;

    let tier_val = package
        .and_then(|pkg| pkg.get("metadata"))
        .and_then(toml::Value::as_table)
        .and_then(|meta| meta.get("symbiote"))
        .and_then(toml::Value::as_table)
        .and_then(|sym| sym.get("tier"))
        .ok_or_else(|| {
            format!(
                "package `{pkg_name}` ({}) is missing `[package.metadata.symbiote] tier`",
                manifest_path.display(),
            )
        })?;
    let tier_i64 = tier_val.as_integer().ok_or_else(|| {
        format!(
            "package `{pkg_name}` ({}) `[package.metadata.symbiote] tier` must be an integer in 0..={MAX_SYMBIOTE_CRATE_TIER}",
            manifest_path.display(),
        )
    })?;
    let tier = u8::try_from(tier_i64)
        .ok()
        .filter(|&t| t <= MAX_SYMBIOTE_CRATE_TIER)
        .ok_or_else(|| {
            format!(
                "package `{pkg_name}` ({}) `[package.metadata.symbiote] tier = {tier_i64}` is out of range (expected 0..={MAX_SYMBIOTE_CRATE_TIER})",
                manifest_path.display(),
            )
        })?;

    let mut deps = Vec::new();
    collect_normal_dep_packages(&parsed, workspace_deps, &mut deps);
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                collect_normal_dep_packages(target_tbl, workspace_deps, &mut deps);
            }
        }
    }

    Ok(CrateTierManifest { package_name: pkg_name.to_owned(), tier, deps })
}

fn check_crate_tier_dependencies_with(
    repo_root: &Path,
    design_intra_tier_edges: &[(&str, &str)],
    debt_allowlist: &[(&str, &str)],
) -> Result<(), String> {
    let root_manifest = repo_root.join("Cargo.toml");
    let root_toml = fs::read_to_string(&root_manifest)
        .map_err(|err| format!("failed to read `{}`: {err}", root_manifest.display()))?;
    let root_table: toml::Table = toml::from_str(&root_toml)
        .map_err(|err| format!("failed to parse `{}`: {err}", root_manifest.display()))?;
    let workspace_deps = crate::parse_workspace_dependencies(&root_toml)?;
    let manifest_paths = discover_workspace_member_manifests(repo_root, &root_table)?;

    let mut pkg_tiers: BTreeMap<String, u8> = BTreeMap::new();
    let mut pkg_deps: BTreeMap<String, (PathBuf, Vec<String>)> = BTreeMap::new();

    for manifest_path in manifest_paths {
        let info = parse_crate_tier_manifest(&manifest_path, &workspace_deps)?;
        pkg_tiers.insert(info.package_name.clone(), info.tier);
        pkg_deps.insert(info.package_name, (manifest_path, info.deps));
    }

    let design_set: BTreeSet<(&str, &str)> = design_intra_tier_edges.iter().copied().collect();
    let debt_set: BTreeSet<(&str, &str)> = debt_allowlist.iter().copied().collect();
    let mut seen_design: BTreeSet<(&str, &str)> = BTreeSet::new();
    let mut seen_debt: BTreeSet<(&str, &str)> = BTreeSet::new();

    for (from_pkg, (manifest_path, deps)) in &pkg_deps {
        let Some(&from_tier) = pkg_tiers.get(from_pkg) else {
            continue;
        };
        for to_pkg in deps {
            let Some(&to_tier) = pkg_tiers.get(to_pkg) else {
                continue;
            };
            if from_tier == 0 {
                return Err(format!(
                    "Tier 0 package `{from_pkg}` ({}) must not depend on workspace package `{to_pkg}` (tier {to_tier})",
                    manifest_path.display(),
                ));
            }
            if to_tier > from_tier {
                return Err(format!(
                    "upward tier dependency violation: `{from_pkg}` (tier {from_tier}, {}) depends on `{to_pkg}` (tier {to_tier})",
                    manifest_path.display(),
                ));
            }
            if to_tier == from_tier {
                let edge = (from_pkg.as_str(), to_pkg.as_str());
                if design_set.contains(&edge) {
                    seen_design.insert(edge);
                } else if debt_set.contains(&edge) {
                    seen_debt.insert(edge);
                } else {
                    return Err(format!(
                        "forbidden lateral tier dependency: `{from_pkg}` (tier {from_tier}, {}) depends on `{to_pkg}` (tier {to_tier})",
                        manifest_path.display(),
                    ));
                }
            }
        }
    }

    for &(from_pkg, to_pkg) in design_intra_tier_edges {
        if !seen_design.contains(&(from_pkg, to_pkg)) {
            return Err(format!(
                "stale `ALLOWED_INTRA_TIER_DESIGN_EDGES` entry `{from_pkg} -> {to_pkg}` no longer exists as a same-tier dependency"
            ));
        }
    }

    for &(from_pkg, to_pkg) in debt_allowlist {
        if !seen_debt.contains(&(from_pkg, to_pkg)) {
            return Err(format!(
                "stale `LATERAL_TIER_DEBT_ALLOWLIST` entry `{from_pkg} -> {to_pkg}` is resolved and must be removed"
            ));
        }
    }

    Ok(())
}

fn collect_normal_dep_packages(
    table: &toml::Table,
    workspace_deps: &toml::Table,
    out: &mut Vec<String>,
) {
    let Some(deps) = table.get("dependencies").and_then(toml::Value::as_table) else {
        return;
    };
    for (dep_key, dep_val) in deps {
        let pkg = resolve_dep_package_from_spec(dep_key, dep_val, workspace_deps, true);
        out.push(pkg);
    }
}

/// Enforce structured constraint provenance across `spec/PREFERENCES.md`,
/// `cargo xtask verify` checks, and `xtask` allowlists (`recursive-ratchet.md` §6–7):
/// 1. Every ratified rule entry in `spec/PREFERENCES.md` must declare non-empty
///    `origin_task`, `enforcement_owner` (with explicit `active` or
///    `planned (<TASK-ID>)` status), and `Revisit when:` metadata.
/// 2. Every `check_*` function invoked by `verify_checks::run_all` and
///    `main.rs::run_verify` must have an exact 1:1 non-empty
///    `VerifyCheckDescriptor` entry (zero missing and zero stale descriptors).
/// 3. Every `*_ALLOWLIST` and tracked exemption constant across `xtask/src/`
///    (plus `rules/ast-grep/primitive-obsession.yml` exemptions) must have an
///    exact 1:1 non-empty `AllowlistProvenanceDescriptor` entry.
pub(crate) fn check_constraint_provenance(repo_root: &Path) -> Result<(), String> {
    check_constraint_provenance_with(
        repo_root,
        VERIFY_CHECK_DESCRIPTORS,
        crate::TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS,
        ALLOWLIST_PROVENANCE_DESCRIPTORS,
        crate::primitive_audit::PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS,
    )
}

fn check_constraint_provenance_with(
    repo_root: &Path,
    verify_descriptors: &[VerifyCheckDescriptor],
    top_level_descriptors: &[VerifyCheckDescriptor],
    allowlist_descriptors: &[AllowlistProvenanceDescriptor],
    primitive_audit_descriptors: &[AllowlistProvenanceDescriptor],
) -> Result<(), String> {
    let preferences_path = repo_root.join("spec/PREFERENCES.md");
    let preferences_md = fs::read_to_string(&preferences_path)
        .map_err(|err| format!("failed to read `{}`: {err}", preferences_path.display()))?;
    validate_preferences_provenance(&preferences_path, &preferences_md)?;

    let verify_checks_mod_path = repo_root.join("xtask/src/verify_checks/mod.rs");
    let verify_checks_file_path = repo_root.join("xtask/src/verify_checks.rs");
    let (verify_checks_rel, verify_checks_path) = if verify_checks_mod_path.is_file() {
        ("xtask/src/verify_checks/mod.rs", verify_checks_mod_path)
    } else {
        ("xtask/src/verify_checks.rs", verify_checks_file_path)
    };
    let verify_checks_src = fs::read_to_string(&verify_checks_path)
        .map_err(|err| format!("failed to read `{}`: {err}", verify_checks_path.display()))?;
    let verify_checks_ast = syn::parse_file(&verify_checks_src).map_err(|err| {
        format!(
            "failed to parse `{}` for constraint provenance: {err}",
            verify_checks_path.display()
        )
    })?;
    validate_verify_check_descriptors(
        &verify_checks_path,
        &verify_checks_ast,
        "run_all",
        "VERIFY_CHECK_DESCRIPTORS",
        verify_descriptors,
    )?;

    let main_path = repo_root.join("xtask/src/main.rs");
    let main_src = fs::read_to_string(&main_path)
        .map_err(|err| format!("failed to read `{}`: {err}", main_path.display()))?;
    let main_ast = syn::parse_file(&main_src).map_err(|err| {
        format!("failed to parse `{}` for constraint provenance: {err}", main_path.display())
    })?;
    validate_verify_check_descriptors(
        &main_path,
        &main_ast,
        "run_verify",
        "TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS",
        top_level_descriptors,
    )?;

    let mut xtask_src_files = Vec::new();
    collect_files(&repo_root.join("xtask/src"), &mut xtask_src_files)?;
    xtask_src_files.sort();
    let mut parsed_xtask_sources: Vec<(String, syn::File)> = Vec::new();
    for file in xtask_src_files {
        if file.extension().and_then(|ext| ext.to_str()) != Some("rs") {
            continue;
        }
        let rel = file.strip_prefix(repo_root).unwrap_or(&file);
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if rel_str == "xtask/src/main.rs" || rel_str == verify_checks_rel {
            continue;
        }
        let src = fs::read_to_string(&file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        let parsed = syn::parse_file(&src).map_err(|err| {
            format!("failed to parse `{}` for constraint provenance: {err}", file.display())
        })?;
        parsed_xtask_sources.push((rel_str, parsed));
    }

    let mut all_sources: Vec<(&str, &syn::File)> =
        vec![("xtask/src/main.rs", &main_ast), (verify_checks_rel, &verify_checks_ast)];
    for (rel_str, parsed) in &parsed_xtask_sources {
        all_sources.push((rel_str.as_str(), parsed));
    }

    validate_allowlist_provenance_descriptors(
        repo_root,
        &all_sources,
        allowlist_descriptors,
        primitive_audit_descriptors,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProvenanceKey {
    OriginTask,
    EnforcementOwner,
    RevisitWhen,
}

impl ProvenanceKey {
    const fn label(self) -> &'static str {
        match self {
            Self::OriginTask => "origin_task",
            Self::EnforcementOwner => "enforcement_owner",
            Self::RevisitWhen => "Revisit when:",
        }
    }
}

fn validate_preferences_provenance(path: &Path, content: &str) -> Result<(), String> {
    let mut entries: Vec<(usize, Vec<&str>)> = Vec::new();
    let mut active_fence: Option<(u8, usize)> = None;
    let mut in_section = false;
    let mut current: Option<(usize, Vec<&str>)> = None;

    for (idx, line) in content.lines().enumerate() {
        let line_no = idx + 1;
        if let Some((fence_byte, fence_len)) = active_fence {
            if is_closing_fence(line, fence_byte, fence_len) {
                active_fence = None;
            }
            if let Some((_, ref mut lines)) = current {
                lines.push(line);
            }
            continue;
        }
        if let Some(fence) = parse_opening_fence(line) {
            active_fence = Some(fence);
            if let Some((_, ref mut lines)) = current {
                lines.push(line);
            }
            continue;
        }

        if line.starts_with("## ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        if line.starts_with("- ") || line.starts_with("* ") {
            if let Some(entry) = current.take() {
                entries.push(entry);
            }
            current = Some((line_no, vec![line]));
            continue;
        }
        if let Some((_, ref mut lines)) = current {
            lines.push(line);
        }
    }
    if let Some(entry) = current.take() {
        entries.push(entry);
    }

    if entries.is_empty() {
        return Err(format!(
            "no preference rule entries found under `## ` sections in `{}`",
            path.display()
        ));
    }

    for (start_line, entry_lines) in entries {
        validate_single_preference_entry(path, start_line, &entry_lines)?;
    }
    Ok(())
}

fn validate_single_preference_entry(
    path: &Path,
    start_line: usize,
    entry_lines: &[&str],
) -> Result<(), String> {
    let title = extract_preference_title(entry_lines.first().copied().unwrap_or_default());
    let mut origin_task: Option<String> = None;
    let mut enforcement_owner: Option<String> = None;
    let mut revisit_when: Option<String> = None;
    let mut active_key: Option<(ProvenanceKey, usize)> = None;
    let mut active_fence: Option<(u8, usize)> = None;

    for &line in entry_lines.iter().skip(1) {
        if let Some((fence_byte, fence_len)) = active_fence {
            if is_closing_fence(line, fence_byte, fence_len) {
                active_fence = None;
            }
            continue;
        }
        if let Some(fence) = parse_opening_fence(line) {
            active_fence = Some(fence);
            active_key = None;
            continue;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            active_key = None;
            continue;
        }
        let indent = line.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
        let nested_bullet = indent >= 2 && (trimmed.starts_with("- ") || trimmed.starts_with("* "));
        if nested_bullet {
            let body = trimmed[2..].trim_start();
            if let Some((key, value)) = parse_preference_metadata_bullet(body) {
                let slot = match key {
                    ProvenanceKey::OriginTask => &mut origin_task,
                    ProvenanceKey::EnforcementOwner => &mut enforcement_owner,
                    ProvenanceKey::RevisitWhen => &mut revisit_when,
                };
                if slot.is_some() {
                    return Err(format!(
                        "duplicate `{}` metadata in preference `{title}` at `{}:{start_line}`",
                        key.label(),
                        path.display(),
                    ));
                }
                *slot = Some(value.to_owned());
                active_key = Some((key, indent));
            } else {
                active_key = None;
            }
            continue;
        }

        if starts_markdown_list_item(line) {
            active_key = None;
            continue;
        }

        if let Some((key, bullet_indent)) = active_key
            && indent > bullet_indent
        {
            let slot = match key {
                ProvenanceKey::OriginTask => &mut origin_task,
                ProvenanceKey::EnforcementOwner => &mut enforcement_owner,
                ProvenanceKey::RevisitWhen => &mut revisit_when,
            };
            if let Some(existing) = slot.as_mut() {
                if !existing.is_empty() {
                    existing.push(' ');
                }
                existing.push_str(trimmed);
            }
        } else {
            active_key = None;
        }
    }

    validate_non_placeholder_metadata(
        path,
        start_line,
        &title,
        ProvenanceKey::OriginTask,
        origin_task.as_deref(),
    )?;
    let owner_val = validate_non_placeholder_metadata(
        path,
        start_line,
        &title,
        ProvenanceKey::EnforcementOwner,
        enforcement_owner.as_deref(),
    )?;
    validate_enforcement_owner_status(path, start_line, &title, owner_val)?;
    validate_non_placeholder_metadata(
        path,
        start_line,
        &title,
        ProvenanceKey::RevisitWhen,
        revisit_when.as_deref(),
    )?;

    Ok(())
}

fn extract_preference_title(first_line: &str) -> String {
    let body = first_line.trim_start_matches(['-', '*', ' ']).trim();
    if let Some(after_bold) = body.strip_prefix("**")
        && let Some(end_bold) = after_bold.find("**")
    {
        return after_bold[..end_bold].trim_end_matches(':').trim().to_owned();
    }
    body.chars().take(60).collect()
}

fn parse_preference_metadata_bullet(body: &str) -> Option<(ProvenanceKey, &str)> {
    let colon_idx = body.find(':')?;
    let raw_key = body[..colon_idx].trim();
    let mut raw_val = &body[colon_idx + 1..];

    if raw_key.starts_with('`') && !raw_key.ends_with('`') {
        raw_val = raw_val.strip_prefix('`').unwrap_or(raw_val);
    } else if raw_key.starts_with("**") && !raw_key.ends_with("**") {
        raw_val = raw_val.strip_prefix("**").unwrap_or(raw_val);
    }

    let normalized_key = raw_key.trim_matches(['`', '*', ' ']);
    let key = if normalized_key == "origin_task" {
        ProvenanceKey::OriginTask
    } else if normalized_key == "enforcement_owner" {
        ProvenanceKey::EnforcementOwner
    } else if normalized_key.eq_ignore_ascii_case("revisit when") {
        ProvenanceKey::RevisitWhen
    } else {
        return None;
    };
    Some((key, raw_val.trim()))
}

fn validate_non_placeholder_metadata<'a>(
    path: &Path,
    start_line: usize,
    title: &str,
    key: ProvenanceKey,
    value: Option<&'a str>,
) -> Result<&'a str, String> {
    let Some(raw) = value else {
        return Err(format!(
            "preference `{title}` at `{}:{start_line}` is missing `{}` provenance metadata",
            path.display(),
            key.label(),
        ));
    };
    let trimmed = raw.trim();
    let normalized = trimmed.trim_matches(['`', '.', ' ']).to_ascii_lowercase();
    if trimmed.is_empty() || matches!(normalized.as_str(), "tbd" | "todo" | "none" | "n/a") {
        return Err(format!(
            "preference `{title}` at `{}:{start_line}` has empty or placeholder `{}` value `{trimmed}`",
            path.display(),
            key.label(),
        ));
    }
    Ok(trimmed)
}

fn validate_enforcement_owner_status(
    path: &Path,
    start_line: usize,
    title: &str,
    owner_val: &str,
) -> Result<(), String> {
    let lower = owner_val.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut has_active = false;
    let mut has_planned = false;

    for (idx, _) in lower.match_indices("active") {
        let prev_ok = idx == 0 || !is_word_or_hyphen_char(bytes[idx - 1]);
        let end = idx + "active".len();
        let next_ok = end == bytes.len() || !is_word_or_hyphen_char(bytes[end]);
        if prev_ok && next_ok {
            has_active = true;
            break;
        }
    }

    for (idx, _) in lower.match_indices("planned") {
        let prev_ok = idx == 0 || !is_word_or_hyphen_char(bytes[idx - 1]);
        let end = idx + "planned".len();
        let next_ok = end == bytes.len() || !is_word_or_hyphen_char(bytes[end]);
        if !prev_ok || !next_ok {
            continue;
        }
        let after = lower[end..].trim_start_matches(['`', '*', ' ', '\t']);
        let valid_task_paren = after
            .strip_prefix('(')
            .and_then(|rest| rest.find(')').map(|close| &rest[..close]))
            .is_some_and(|inside| !inside.trim().trim_matches('`').trim().is_empty());
        if !valid_task_paren {
            return Err(format!(
                "preference `{title}` at `{}:{start_line}` uses `planned` without a non-empty `(<TASK-ID>)` in `enforcement_owner`: `{owner_val}`",
                path.display(),
            ));
        }
        has_planned = true;
    }

    if !has_active && !has_planned {
        return Err(format!(
            "preference `{title}` at `{}:{start_line}` must tag `enforcement_owner` with explicit `active` or `planned (<TASK-ID>)` status: `{owner_val}`",
            path.display(),
        ));
    }

    Ok(())
}

fn validate_verify_check_descriptors(
    source_path: &Path,
    parsed_file: &syn::File,
    fn_name: &str,
    manifest_name: &str,
    descriptors: &[VerifyCheckDescriptor],
) -> Result<(), String> {
    let invoked = collect_check_calls_in_fn(source_path, parsed_file, fn_name)?;
    if invoked.is_empty() {
        return Err(format!(
            "no `check_*` calls found in `fn {fn_name}` of `{}`",
            source_path.display()
        ));
    }

    let mut seen_names = BTreeSet::new();
    for descriptor in descriptors {
        let name = descriptor.name.trim();
        if name.is_empty() {
            return Err(format!("`{manifest_name}` contains a descriptor with an empty `name`"));
        }
        if !seen_names.insert(name) {
            return Err(format!("duplicate `{manifest_name}` entry `{name}`"));
        }
        if descriptor.origin_task.trim().is_empty() {
            return Err(format!(
                "`{manifest_name}` entry `{name}` has an empty `origin_task` field"
            ));
        }
        if descriptor.enforcement_owner.trim().is_empty() {
            return Err(format!(
                "`{manifest_name}` entry `{name}` has an empty `enforcement_owner` field"
            ));
        }
        if descriptor.revisit_when.trim().is_empty() {
            return Err(format!(
                "`{manifest_name}` entry `{name}` has an empty `revisit_when` field"
            ));
        }
    }

    for check_name in &invoked {
        if !seen_names.contains(check_name.as_str()) {
            return Err(format!(
                "missing `{manifest_name}` provenance descriptor for `{check_name}` invoked by `fn {fn_name}` in `{}`",
                source_path.display(),
            ));
        }
    }

    for desc_name in &seen_names {
        if !invoked.contains(*desc_name) {
            return Err(format!(
                "stale `{manifest_name}` provenance descriptor `{desc_name}` is not invoked by `fn {fn_name}` in `{}`",
                source_path.display(),
            ));
        }
    }

    Ok(())
}

fn collect_check_calls_in_fn(
    source_path: &Path,
    parsed_file: &syn::File,
    fn_name: &str,
) -> Result<BTreeSet<String>, String> {
    struct CheckCallVisitor {
        calls: BTreeSet<String>,
    }
    impl<'ast> Visit<'ast> for CheckCallVisitor {
        fn visit_expr_call(&mut self, node: &'ast syn::ExprCall) {
            if let syn::Expr::Path(expr_path) = node.func.as_ref()
                && let Some(last) = expr_path.path.segments.last()
            {
                let ident = unraw_ident(&last.ident);
                if ident.starts_with("check_") {
                    self.calls.insert(ident);
                }
            }
            visit::visit_expr_call(self, node);
        }
    }

    let target_fn = parsed_file.items.iter().find_map(|item| match item {
        syn::Item::Fn(item_fn) if unraw_ident(&item_fn.sig.ident) == fn_name => Some(item_fn),
        _ => None,
    });
    let Some(target_fn) = target_fn else {
        return Err(format!("missing `fn {fn_name}` in `{}`", source_path.display()));
    };

    let mut visitor = CheckCallVisitor { calls: BTreeSet::new() };
    visitor.visit_block(&target_fn.block);
    Ok(visitor.calls)
}

fn validate_allowlist_provenance_descriptors(
    repo_root: &Path,
    parsed_sources: &[(&str, &syn::File)],
    allowlist_descriptors: &[AllowlistProvenanceDescriptor],
    primitive_audit_descriptors: &[AllowlistProvenanceDescriptor],
) -> Result<(), String> {
    let mut discovered: BTreeMap<String, String> = BTreeMap::new();
    for &(rel_path, parsed_file) in parsed_sources {
        for item in &parsed_file.items {
            if let syn::Item::Const(item_const) = item {
                let name = unraw_ident(&item_const.ident);
                if name.ends_with("_ALLOWLIST")
                    || matches!(
                        name.as_str(),
                        "CONTEXT_SENSITIVE_SYNONYMS" | "ALLOWED_INTRA_TIER_DESIGN_EDGES"
                    )
                {
                    discovered.insert(name, rel_path.to_owned());
                }
            }
        }
    }

    let mut seen_allowlists = BTreeSet::new();
    for descriptor in allowlist_descriptors {
        validate_allowlist_descriptor_fields(
            repo_root,
            "ALLOWLIST_PROVENANCE_DESCRIPTORS",
            descriptor,
            &mut seen_allowlists,
        )?;
        let Some(actual_file) = discovered.get(descriptor.name.trim()) else {
            return Err(format!(
                "stale `ALLOWLIST_PROVENANCE_DESCRIPTORS` entry `{}` has no matching allowlist constant in `xtask/src/`",
                descriptor.name.trim(),
            ));
        };
        if actual_file != descriptor.source_file.trim() {
            return Err(format!(
                "`ALLOWLIST_PROVENANCE_DESCRIPTORS` entry `{}` declares `source_file = \"{}\"` but constant lives in `{actual_file}`",
                descriptor.name.trim(),
                descriptor.source_file.trim(),
            ));
        }
    }

    for (const_name, rel_path) in &discovered {
        if !seen_allowlists.contains(const_name.as_str()) {
            return Err(format!(
                "missing `ALLOWLIST_PROVENANCE_DESCRIPTORS` provenance entry for allowlist constant `{const_name}` in `{rel_path}`"
            ));
        }
    }

    if primitive_audit_descriptors.is_empty() {
        return Err(
            "`PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS` must record provenance for `rules/ast-grep/primitive-obsession.yml` exemptions"
                .to_owned(),
        );
    }
    let mut seen_primitive_exemptions = BTreeSet::new();
    for descriptor in primitive_audit_descriptors {
        validate_allowlist_descriptor_fields(
            repo_root,
            "PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS",
            descriptor,
            &mut seen_primitive_exemptions,
        )?;
    }

    Ok(())
}

fn validate_allowlist_descriptor_fields<'a>(
    repo_root: &Path,
    manifest_name: &str,
    descriptor: &'a AllowlistProvenanceDescriptor,
    seen: &mut BTreeSet<&'a str>,
) -> Result<(), String> {
    let name = descriptor.name.trim();
    if name.is_empty() {
        return Err(format!("`{manifest_name}` contains a descriptor with an empty `name`"));
    }
    if !seen.insert(name) {
        return Err(format!("duplicate `{manifest_name}` entry `{name}`"));
    }
    let source_file = descriptor.source_file.trim();
    if source_file.is_empty() {
        return Err(format!("`{manifest_name}` entry `{name}` has an empty `source_file` field"));
    }
    if !repo_root.join(source_file).is_file() {
        return Err(format!(
            "`{manifest_name}` entry `{name}` references missing `source_file` `{source_file}`"
        ));
    }
    if descriptor.origin_task.trim().is_empty() {
        return Err(format!("`{manifest_name}` entry `{name}` has an empty `origin_task` field"));
    }
    if descriptor.enforcement_owner.trim().is_empty() {
        return Err(format!(
            "`{manifest_name}` entry `{name}` has an empty `enforcement_owner` field"
        ));
    }
    if descriptor.revisit_when.trim().is_empty() {
        return Err(format!("`{manifest_name}` entry `{name}` has an empty `revisit_when` field"));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/unit/verify_checks.rs"]
mod tests;
