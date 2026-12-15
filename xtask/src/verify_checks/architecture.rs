//! Architecture documentation parity and crate-tier dependency ratchets.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::glossary::extract_backtick_tokens;
use super::port_parity::{PUBLIC_TRAIT_MANIFEST, PublicTraitKind, PublicTraitManifestEntry};
use super::verin_pin::resolve_dep_package_from_spec;
use super::workspace::discover_workspace_member_manifests;

/// Verify that `docs/architecture.md` stays synchronized with root `Cargo.toml`
/// workspace members and `PUBLIC_TRAIT_MANIFEST` (every workspace package is
/// documented, zero stale `symbiote-*` crate names appear, and the trait
/// inventory table matches `PUBLIC_TRAIT_MANIFEST` in both directions).
pub(crate) fn check_architecture_doc_parity(repo_root: &Path) -> Result<(), String> {
    check_architecture_doc_parity_with(repo_root, PUBLIC_TRAIT_MANIFEST)
}

pub(super) fn check_architecture_doc_parity_with(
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

pub(super) fn check_crate_tier_dependencies_with(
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
