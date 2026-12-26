//! Architecture documentation parity and crate-tier dependency ratchets.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use regex_lite::Regex;
use serde::Deserialize;

use crate::domain::{
    CrateEdge, CrateTier, PackageName, PublicTraitKind, StaticCrateEdge, TierDependencyKind,
};

use super::glossary::extract_backtick_tokens;
use super::port_parity::{PUBLIC_TRAIT_MANIFEST, PublicTraitManifestEntry};
use super::verin_pin::resolve_dep_package_from_spec;
use super::workspace::discover_workspace_member_manifests;
use super::xtask_docs::{is_closing_fence, is_markdown_separator_cell, parse_opening_fence};

static SYMBIOTE_CRATE_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^symbiote-[a-z0-9-]{1,64}$").expect("SYMBIOTE_CRATE_TOKEN_RE must compile")
});

static MERMAID_NODE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r#"^([A-Za-z0-9_]{1,64})\["([^"]{1,128})"\]$"#)
        .expect("MERMAID_NODE_RE must compile")
});

static MERMAID_PAREN_PKG_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"\(([a-z0-9-]{1,64})\)$").expect("MERMAID_PAREN_PKG_RE must compile")
});

static MERMAID_PLAIN_PKG_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^[a-z0-9-]{1,64}$").expect("MERMAID_PLAIN_PKG_RE must compile")
});

static MERMAID_EDGE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(
        r#"^([A-Za-z0-9_]{1,64})[ \t]+(?:-->|-\.[ \t]*"[^"]{1,128}"[ \t]*\.->|-\.->)[ \t]+([A-Za-z0-9_]{1,64})$"#,
    )
    .expect("MERMAID_EDGE_RE must compile")
});

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    packages: Vec<CargoMetadataPackage>,
}

#[derive(Debug, Deserialize)]
struct CargoMetadataPackage {
    name: String,
    dependencies: Vec<CargoMetadataDependency>,
}

#[derive(Debug, Deserialize)]
struct CargoMetadataDependency {
    name: String,
    kind: Option<String>,
}

struct DependencyGraph {
    packages: BTreeSet<String>,
    edges: BTreeSet<(String, String)>,
}

/// Verify that `docs/architecture.md` stays synchronized with `cargo metadata`
/// workspace members, internal normal dependency edges in section 2, and
/// `PUBLIC_TRAIT_MANIFEST` (every workspace package is documented, zero stale
/// `symbiote-*` crate names appear, the section 2 Mermaid diagram matches all
/// internal normal dependency edges in both directions, and the trait
/// inventory table matches `PUBLIC_TRAIT_MANIFEST` in both directions).
pub(crate) fn check_architecture_doc_parity(repo_root: &Path) -> Result<(), String> {
    check_architecture_doc_parity_with(repo_root, PUBLIC_TRAIT_MANIFEST)
}

pub(super) fn check_architecture_doc_parity_with(
    repo_root: &Path,
    manifest: &[PublicTraitManifestEntry],
) -> Result<(), String> {
    check_architecture_doc_parity_with_cargo(repo_root, manifest, "cargo")
}

pub(super) fn check_architecture_doc_parity_with_cargo(
    repo_root: &Path,
    manifest: &[PublicTraitManifestEntry],
    cargo_bin: &str,
) -> Result<(), String> {
    let metadata_graph = load_workspace_normal_edges_from_cargo_metadata(repo_root, cargo_bin)?;

    let arch_path = repo_root.join("docs/architecture.md");
    let arch_md = fs::read_to_string(&arch_path)
        .map_err(|err| format!("failed to read `{}`: {err}", arch_path.display()))?;

    let mut backtick_tokens: BTreeSet<String> = BTreeSet::new();
    for line in arch_md.lines() {
        for tok in extract_backtick_tokens(line) {
            backtick_tokens.insert(tok.to_owned());
        }
    }

    for pkg in &metadata_graph.packages {
        if !backtick_tokens.contains(pkg) {
            return Err(format!(
                "workspace package `{pkg}` is missing from `{}`",
                arch_path.display(),
            ));
        }
    }

    for tok in &backtick_tokens {
        if SYMBIOTE_CRATE_TOKEN_RE.is_match(tok) && !metadata_graph.packages.contains(tok) {
            return Err(format!(
                "stale crate reference `{tok}` in `{}` does not match any workspace package",
                arch_path.display(),
            ));
        }
    }

    let diagram = parse_architecture_mermaid_graph(&arch_md)
        .map_err(|err| format!("invalid dependency diagram in `{}`: {err}", arch_path.display()))?;
    verify_mermaid_graph_parity(&arch_path, &metadata_graph, &diagram)?;

    let doc_traits = parse_architecture_trait_inventory(&arch_md)
        .map_err(|err| format!("invalid trait inventory in `{}`: {err}", arch_path.display()))?;
    verify_trait_inventory_parity(&arch_path, &doc_traits, manifest)
}

fn load_workspace_normal_edges_from_cargo_metadata(
    repo_root: &Path,
    cargo_bin: &str,
) -> Result<DependencyGraph, String> {
    let root_manifest = repo_root.join("Cargo.toml");
    let output = Command::new(cargo_bin)
        .args(["metadata", "--no-deps", "--format-version", "1", "--manifest-path"])
        .arg(&root_manifest)
        .output()
        .map_err(|err| {
            format!(
                "failed to execute `cargo metadata --no-deps --format-version 1` for `{}`: {err}",
                root_manifest.display()
            )
        })?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`cargo metadata --no-deps --format-version 1` failed for `{}` ({}): {}",
            root_manifest.display(),
            output.status,
            stderr.trim(),
        ));
    }

    let metadata: CargoMetadata = serde_json::from_slice(&output.stdout).map_err(|err| {
        format!("failed to parse `cargo metadata` JSON for `{}`: {err}", root_manifest.display())
    })?;

    let packages: BTreeSet<String> = metadata.packages.iter().map(|pkg| pkg.name.clone()).collect();
    let mut edges: BTreeSet<(String, String)> = BTreeSet::new();
    for pkg in &metadata.packages {
        for dep in &pkg.dependencies {
            if dep.kind.is_none() && packages.contains(&dep.name) {
                edges.insert((pkg.name.clone(), dep.name.clone()));
            }
        }
    }
    Ok(DependencyGraph { packages, edges })
}

fn extract_section2_mermaid_lines(arch_md: &str) -> Result<Vec<(usize, &str)>, String> {
    let mut in_section2 = false;
    let mut found_section2 = false;
    let mut active_fence: Option<(u8, usize, bool)> = None;
    let mut mermaid_blocks = 0usize;
    let mut mermaid_lines = Vec::new();

    for (idx, line) in arch_md.lines().enumerate() {
        let line_no = idx + 1;
        if let Some((fence_byte, fence_len, is_mermaid)) = active_fence {
            if is_closing_fence(line, fence_byte, fence_len) {
                active_fence = None;
            } else if is_mermaid {
                mermaid_lines.push((line_no, line));
            }
            continue;
        }
        if let Some(trimmed) = line.strip_prefix("## ") {
            if in_section2 {
                break;
            }
            if trimmed.starts_with("2.") {
                in_section2 = true;
                found_section2 = true;
            }
            continue;
        }
        if !in_section2 {
            continue;
        }
        if let Some((fence_byte, fence_len)) = parse_opening_fence(line) {
            let info = line.trim_start()[fence_len..].trim();
            let is_mermaid = info.eq_ignore_ascii_case("mermaid");
            if is_mermaid {
                mermaid_blocks += 1;
                if mermaid_blocks > 1 {
                    return Err(format!(
                        "multiple `mermaid` blocks found in section 2 (second block at line {line_no})"
                    ));
                }
            }
            active_fence = Some((fence_byte, fence_len, is_mermaid));
        }
    }

    if active_fence.is_some() {
        return Err("unclosed fenced code block in section 2".to_owned());
    }
    if !found_section2 {
        return Err("missing section `## 2.` heading".to_owned());
    }
    if mermaid_blocks == 0 {
        return Err("missing `mermaid` dependency diagram block in section 2".to_owned());
    }
    Ok(mermaid_lines)
}

fn resolve_mermaid_node_package(label: &str, line_no: usize) -> Result<String, String> {
    let trimmed = label.trim();
    if let Some(pkg) = MERMAID_PAREN_PKG_RE.captures(trimmed).and_then(|caps| caps.get(1)) {
        return Ok(pkg.as_str().to_owned());
    }
    if MERMAID_PLAIN_PKG_RE.is_match(trimmed) {
        return Ok(trimmed.to_owned());
    }
    Err(format!(
        "line {line_no}: cannot extract workspace package name from Mermaid node label `{trimmed}`"
    ))
}

fn parse_architecture_mermaid_graph(arch_md: &str) -> Result<DependencyGraph, String> {
    let lines = extract_section2_mermaid_lines(arch_md)?;
    let mut node_to_pkg: BTreeMap<String, String> = BTreeMap::new();
    let mut packages: BTreeSet<String> = BTreeSet::new();
    let mut raw_edges: Vec<(usize, String, String)> = Vec::new();

    for (line_no, line) in lines {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("%%")
            || trimmed.starts_with("flowchart ")
            || trimmed.starts_with("graph ")
            || trimmed.starts_with("subgraph ")
            || trimmed == "end"
        {
            continue;
        }
        if let Some(caps) = MERMAID_NODE_RE.captures(trimmed) {
            let node_id = caps.get(1).map_or("", |m| m.as_str());
            let label = caps.get(2).map_or("", |m| m.as_str());
            let pkg = resolve_mermaid_node_package(label, line_no)?;
            if node_to_pkg.insert(node_id.to_owned(), pkg.clone()).is_some() {
                return Err(format!("line {line_no}: duplicate Mermaid node ID `{node_id}`"));
            }
            if !packages.insert(pkg.clone()) {
                return Err(format!("line {line_no}: duplicate Mermaid package node `{pkg}`"));
            }
            continue;
        }
        if let Some(caps) = MERMAID_EDGE_RE.captures(trimmed) {
            let from_id = caps.get(1).map_or("", |m| m.as_str()).to_owned();
            let to_id = caps.get(2).map_or("", |m| m.as_str()).to_owned();
            raw_edges.push((line_no, from_id, to_id));
            continue;
        }
        return Err(format!("line {line_no}: unrecognized Mermaid diagram statement `{trimmed}`"));
    }

    let mut edges: BTreeSet<(String, String)> = BTreeSet::new();
    for (line_no, from_id, to_id) in raw_edges {
        let Some(from_pkg) = node_to_pkg.get(&from_id) else {
            return Err(format!("line {line_no}: edge references undeclared node ID `{from_id}`"));
        };
        let Some(to_pkg) = node_to_pkg.get(&to_id) else {
            return Err(format!("line {line_no}: edge references undeclared node ID `{to_id}`"));
        };
        if !edges.insert((from_pkg.clone(), to_pkg.clone())) {
            return Err(format!(
                "line {line_no}: duplicate dependency edge `{from_pkg} -> {to_pkg}`"
            ));
        }
    }

    Ok(DependencyGraph { packages, edges })
}

fn verify_mermaid_graph_parity(
    arch_path: &Path,
    metadata: &DependencyGraph,
    diagram: &DependencyGraph,
) -> Result<(), String> {
    for pkg in &metadata.packages {
        if !diagram.packages.contains(pkg) {
            return Err(format!(
                "workspace package `{pkg}` is missing from section 2 Mermaid diagram in `{}`",
                arch_path.display(),
            ));
        }
    }
    for pkg in &diagram.packages {
        if !metadata.packages.contains(pkg) {
            return Err(format!(
                "stale package node `{pkg}` in section 2 Mermaid diagram of `{}` is not a workspace package",
                arch_path.display(),
            ));
        }
    }
    for (from_pkg, to_pkg) in &metadata.edges {
        if !diagram.edges.contains(&(from_pkg.clone(), to_pkg.clone())) {
            return Err(format!(
                "missing dependency edge `{from_pkg} -> {to_pkg}` in section 2 Mermaid diagram of `{}` (present in `cargo metadata`)",
                arch_path.display(),
            ));
        }
    }
    for (from_pkg, to_pkg) in &diagram.edges {
        if !metadata.edges.contains(&(from_pkg.clone(), to_pkg.clone())) {
            return Err(format!(
                "extra/stale dependency edge `{from_pkg} -> {to_pkg}` in section 2 Mermaid diagram of `{}` (absent from `cargo metadata` normal dependencies)",
                arch_path.display(),
            ));
        }
    }
    Ok(())
}

fn verify_trait_inventory_parity(
    arch_path: &Path,
    doc_traits: &BTreeMap<(String, String), PublicTraitKind>,
    manifest: &[PublicTraitManifestEntry],
) -> Result<(), String> {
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
        if cells.first().is_some_and(|c| is_markdown_separator_cell(c)) {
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
        let kind = PublicTraitKind::parse(kind_raw).map_err(|_| {
            format!(
                "line {} (`{crate_name}::{trait_name}`): invalid Kind `{kind_raw}` (expected `Port` or `DomainTrait`)",
                line_idx + 1,
            )
        })?;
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

/// Intentional intra-tier dependency edges that belong to the target architecture.
///
/// `origin_task`: `T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC`,
/// `T-REFACTOR-SHARED-PROVIDER-CONTRACT-CRATE`,
/// `T-ADD-LIVE-TELEMETRY-SIGNAL-EMITTER`,
/// `T-ARCH-WAVE-BC-SEAMS-AND-SIGNAL-STORE`.
/// `Revisit when:` `symbiote-scheduler`/`symbiote-kernel`,
/// `symbiote-provider-contract`/`symbiote-runtime`,
/// `symbiote-runtime`/`symbiote-babl`, or
/// `symbiote-babl-runner`/`symbiote-adapter-cli` move to distinct architectural
/// tiers in `docs/architecture.md` or merge.
pub(super) const ALLOWED_INTRA_TIER_DESIGN_EDGES: &[StaticCrateEdge] = &[
    StaticCrateEdge::new("symbiote-babl-runner", "symbiote-adapter-cli"),
    StaticCrateEdge::new("symbiote-provider-contract", "symbiote-runtime"),
    StaticCrateEdge::new("symbiote-runtime", "symbiote-babl"),
    StaticCrateEdge::new("symbiote-scheduler", "symbiote-kernel"),
];

/// Shrinking debt allowlist of lateral same-tier workspace dependencies.
///
/// `origin_task`: `T-DOC-ARCHITECTURE-AND-GLOSSARY-SYNC`, narrowed by
/// `T-REFACTOR-SHARED-PROVIDER-CONTRACT-CRATE` strictly to `CurlHttpTransport`'s
/// `ProcessRunner`/`ChildEnvPolicy` seam after shared wire DTOs, `PromptText`,
/// strict schemas, and ACL validation moved into `symbiote-provider-contract`.
/// `Revisit when:` `T-Q-UNWIRED-ROUTING-AND-GEMINI` decides whether to replace
/// `CurlHttpTransport` with native HTTP or prune it so `symbiote-adapter-llm`
/// drops its remaining `symbiote-adapter-cli` dependency.
/// This list is a shrinking ratchet: any new lateral edge fails `cargo xtask verify`,
/// and any resolved entry fails until pruned here.
pub(super) const LATERAL_TIER_DEBT_ALLOWLIST: &[StaticCrateEdge] =
    &[StaticCrateEdge::new("symbiote-adapter-llm", "symbiote-adapter-cli")];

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
    package_name: PackageName,
    tier: CrateTier,
    deps: Vec<PackageName>,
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
    let raw_pkg_name = package
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        .filter(|name| !name.is_empty())
        .ok_or_else(|| format!("missing `[package] name` in `{}`", manifest_path.display()))?;
    let package_name = PackageName::try_new(raw_pkg_name.to_owned()).map_err(|err| {
        format!("invalid `[package] name` `{raw_pkg_name}` in `{}`: {err}", manifest_path.display())
    })?;

    let tier_val = package
        .and_then(|pkg| pkg.get("metadata"))
        .and_then(toml::Value::as_table)
        .and_then(|meta| meta.get("symbiote"))
        .and_then(toml::Value::as_table)
        .and_then(|sym| sym.get("tier"))
        .ok_or_else(|| {
            format!(
                "package `{package_name}` ({}) is missing `[package.metadata.symbiote] tier`",
                manifest_path.display(),
            )
        })?;
    let tier_i64 = tier_val.as_integer().ok_or_else(|| {
        format!(
            "package `{package_name}` ({}) `[package.metadata.symbiote] tier` must be an integer in 0..={}",
            manifest_path.display(),
            CrateTier::MAX,
        )
    })?;
    let tier = u8::try_from(tier_i64)
        .ok()
        .and_then(|raw| CrateTier::try_new(raw).ok())
        .ok_or_else(|| {
            format!(
                "package `{package_name}` ({}) `[package.metadata.symbiote] tier = {tier_i64}` is out of range (expected 0..={})",
                manifest_path.display(),
                CrateTier::MAX,
            )
        })?;

    let mut raw_deps = Vec::new();
    collect_normal_dep_packages(&parsed, workspace_deps, &mut raw_deps);
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                collect_normal_dep_packages(target_tbl, workspace_deps, &mut raw_deps);
            }
        }
    }
    let deps: Vec<PackageName> =
        raw_deps.into_iter().filter_map(|dep| PackageName::try_new(dep).ok()).collect();

    Ok(CrateTierManifest { package_name, tier, deps })
}

pub(super) fn check_crate_tier_dependencies_with(
    repo_root: &Path,
    design_intra_tier_edges: &[StaticCrateEdge],
    debt_allowlist: &[StaticCrateEdge],
) -> Result<(), String> {
    let root_manifest = repo_root.join("Cargo.toml");
    let root_toml = fs::read_to_string(&root_manifest)
        .map_err(|err| format!("failed to read `{}`: {err}", root_manifest.display()))?;
    let workspace_deps = crate::parse_workspace_dependencies(&root_toml)?;
    let root_table: toml::Table = toml::from_str(&root_toml).unwrap_or_default();
    let manifest_paths = discover_workspace_member_manifests(repo_root, &root_table)?;

    let mut pkg_tiers: BTreeMap<PackageName, CrateTier> = BTreeMap::new();
    let mut pkg_deps: BTreeMap<PackageName, (CrateTier, PathBuf, Vec<PackageName>)> =
        BTreeMap::new();

    for manifest_path in manifest_paths {
        let info = parse_crate_tier_manifest(&manifest_path, &workspace_deps)?;
        pkg_tiers.insert(info.package_name.clone(), info.tier);
        pkg_deps.insert(info.package_name, (info.tier, manifest_path, info.deps));
    }

    let design_edges: Vec<CrateEdge> = design_intra_tier_edges
        .iter()
        .copied()
        .map(CrateEdge::try_from_static)
        .collect::<Result<_, _>>()?;
    let debt_edges: Vec<CrateEdge> =
        debt_allowlist.iter().copied().map(CrateEdge::try_from_static).collect::<Result<_, _>>()?;
    let design_set: BTreeSet<CrateEdge> = design_edges.iter().cloned().collect();
    let debt_set: BTreeSet<CrateEdge> = debt_edges.iter().cloned().collect();
    let mut seen_design: BTreeSet<CrateEdge> = BTreeSet::new();
    let mut seen_debt: BTreeSet<CrateEdge> = BTreeSet::new();

    for (from_pkg, &(from_tier, ref manifest_path, ref deps)) in &pkg_deps {
        for to_pkg in deps {
            let Some(&to_tier) = pkg_tiers.get(to_pkg) else {
                continue;
            };
            match from_tier.classify_dependency(to_tier) {
                TierDependencyKind::Tier0Forbidden => {
                    return Err(format!(
                        "Tier 0 package `{from_pkg}` ({}) must not depend on workspace package `{to_pkg}` (tier {to_tier})",
                        manifest_path.display(),
                    ));
                }
                TierDependencyKind::Upward => {
                    return Err(format!(
                        "upward tier dependency violation: `{from_pkg}` (tier {from_tier}, {}) depends on `{to_pkg}` (tier {to_tier})",
                        manifest_path.display(),
                    ));
                }
                TierDependencyKind::Lateral => {
                    let edge = CrateEdge::new(from_pkg.clone(), to_pkg.clone());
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
                TierDependencyKind::Downward => {}
            }
        }
    }

    for edge in &design_edges {
        if !seen_design.contains(edge) {
            return Err(format!(
                "stale `ALLOWED_INTRA_TIER_DESIGN_EDGES` entry `{edge}` no longer exists as a same-tier dependency"
            ));
        }
    }

    for edge in &debt_edges {
        if !seen_debt.contains(edge) {
            return Err(format!(
                "stale `LATERAL_TIER_DEBT_ALLOWLIST` entry `{edge}` is resolved and must be removed"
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

#[cfg(test)]
#[path = "../../tests/property/verify_checks/architecture.rs"]
mod proptests;
