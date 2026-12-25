//! Verin pin parity and Verus feature-forwarding manifest ratchets.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;

use crate::domain::{DepSection, FullGitSha};

use super::workspace::discover_workspace_member_manifests;

static VERIN_GIT_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(
        r"^(?:git\+)?(?i:https://github\.com/dkubb/verin|ssh://git@github\.com/dkubb/verin|git@github\.com:dkubb/verin)(?:\.git)?/*(?:[?#].*)?$",
    )
    .expect("VERIN_GIT_URL_RE must compile")
});

// Intentionally unanchored exact-length 40-char lowercase Git SHA extractor;
// caller enforces surrounding non-alphanumeric ASCII boundaries.
static FULL_GIT_SHA_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"[0-9a-f]{40}").expect("FULL_GIT_SHA_RE must compile")
});

/// Verify that every crate under `crates/` or `apps/` declaring
/// `[package.metadata.verus] verify = true` forwards `"<dep>/verus"` in its
/// `[features]` `verus = [...]` list for `verin` and every normal workspace
/// `symbiote-*` dependency that also declares `verify = true`, resolving
/// `{ workspace = true }` entries against root `[workspace.dependencies]`.
pub(crate) fn check_verus_feature_forwarding(repo_root: &Path) -> Result<(), String> {
    let root_manifest = repo_root.join("Cargo.toml");
    let root_toml = fs::read_to_string(&root_manifest)
        .map_err(|err| format!("failed to read `{}`: {err}", root_manifest.display()))?;
    let root_table: toml::Table = toml::from_str(&root_toml)
        .map_err(|err| format!("failed to parse `{}`: {err}", root_manifest.display()))?;
    let workspace_deps = root_table
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|ws| ws.get("dependencies"))
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    let mut manifest_paths = discover_workspace_member_manifests(repo_root, &root_table)?;
    let xtask_manifest = repo_root.join("xtask/Cargo.toml");
    if xtask_manifest.is_file() && !manifest_paths.contains(&xtask_manifest) {
        manifest_paths.push(xtask_manifest);
    }

    let mut manifests = Vec::new();
    let mut verified_crates: BTreeSet<String> =
        VERIN_PACKAGES.iter().map(|pkg| (*pkg).to_owned()).collect();
    for manifest_path in manifest_paths {
        let content = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let parsed = parse_crate_verus_manifest(&content, &workspace_deps)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        if parsed.verus_verified {
            verified_crates.insert(parsed.package_name.clone());
        }
        manifests.push((manifest_path, parsed));
    }

    for (manifest_path, parsed) in manifests {
        if !parsed.verus_verified {
            continue;
        }
        for (dep_key, dep_pkg, from_verin_git) in &parsed.verus_candidate_deps {
            if !*from_verin_git && !verified_crates.contains(dep_pkg) {
                continue;
            }
            let expected = format!("{dep_key}/verus");
            let expected_optional = format!("{dep_key}?/verus");
            let forwarded = parsed.verus_feature_entries.as_ref().is_some_and(|entries| {
                entries.iter().any(|entry| entry == &expected || entry == &expected_optional)
            });
            if !forwarded {
                return Err(format!(
                    "Verus crate `{}` ({}) depends on Verus-verified `{dep_pkg}` but `[features] verus` does not include `\"{expected}\"`",
                    parsed.package_name,
                    manifest_path.display(),
                ));
            }
        }
    }

    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct CrateVerusManifest {
    pub(super) package_name: String,
    pub(super) verus_verified: bool,
    pub(super) verus_candidate_deps: Vec<(String, String, bool)>,
    pub(super) verus_feature_entries: Option<Vec<String>>,
}

pub(super) fn resolve_dep_package_from_spec(
    dep_key: &str,
    dep_val: &toml::Value,
    workspace_deps: &toml::Table,
    allow_workspace_lookup: bool,
) -> String {
    if let Some(spec) = dep_val.as_table() {
        if let Some(pkg) = spec.get("package").and_then(toml::Value::as_str) {
            return pkg.to_owned();
        }
        if allow_workspace_lookup
            && spec.get("workspace").and_then(toml::Value::as_bool) == Some(true)
            && let Some(ws_val) = workspace_deps.get(dep_key)
        {
            return resolve_dep_package_from_spec(dep_key, ws_val, workspace_deps, false);
        }
    }
    dep_key.to_owned()
}

fn dep_uses_verin_git_url(
    dep_key: &str,
    dep_val: &toml::Value,
    workspace_deps: &toml::Table,
    allow_workspace_lookup: bool,
) -> bool {
    let Some(spec) = dep_val.as_table() else {
        return false;
    };
    if spec.get("git").and_then(toml::Value::as_str).is_some_and(is_verin_git_url) {
        return true;
    }
    if allow_workspace_lookup
        && spec.get("workspace").and_then(toml::Value::as_bool) == Some(true)
        && let Some(ws_val) = workspace_deps.get(dep_key)
    {
        return dep_uses_verin_git_url(dep_key, ws_val, workspace_deps, false);
    }
    false
}

fn collect_verus_candidate_deps(
    table: &toml::Table,
    workspace_deps: &toml::Table,
    out: &mut Vec<(String, String, bool)>,
) {
    let Some(deps) = table.get("dependencies").and_then(toml::Value::as_table) else {
        return;
    };
    for (dep_key, dep_val) in deps {
        let pkg = resolve_dep_package_from_spec(dep_key, dep_val, workspace_deps, true);
        let from_verin_git = dep_uses_verin_git_url(dep_key, dep_val, workspace_deps, true);
        if is_verin_package_name(&pkg) || pkg.starts_with("symbiote-") || from_verin_git {
            out.push((dep_key.clone(), pkg, from_verin_git));
        }
    }
}

pub(super) fn parse_crate_verus_manifest(
    cargo_toml: &str,
    workspace_deps: &toml::Table,
) -> Result<CrateVerusManifest, String> {
    let parsed: toml::Table =
        toml::from_str(cargo_toml).map_err(|err| format!("invalid Cargo.toml: {err}"))?;
    let package = parsed.get("package").and_then(toml::Value::as_table);
    let package_name = package
        .and_then(|pkg| pkg.get("name"))
        .and_then(toml::Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| "missing `[package] name` in manifest".to_owned())?;
    let verus_verified = package
        .and_then(|pkg| pkg.get("metadata"))
        .and_then(toml::Value::as_table)
        .and_then(|meta| meta.get("verus"))
        .and_then(toml::Value::as_table)
        .and_then(|verus| verus.get("verify"))
        .and_then(toml::Value::as_bool)
        == Some(true);
    let verus_feature_entries = parsed
        .get("features")
        .and_then(toml::Value::as_table)
        .and_then(|features| features.get("verus"))
        .and_then(toml::Value::as_array)
        .map(|items| {
            items.iter().filter_map(|val| val.as_str().map(str::to_owned)).collect::<Vec<String>>()
        });

    let mut verus_candidate_deps = Vec::new();
    collect_verus_candidate_deps(&parsed, workspace_deps, &mut verus_candidate_deps);
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                collect_verus_candidate_deps(target_tbl, workspace_deps, &mut verus_candidate_deps);
            }
        }
    }

    Ok(CrateVerusManifest {
        package_name,
        verus_verified,
        verus_candidate_deps,
        verus_feature_entries,
    })
}

const VERIN_PACKAGES: &[&str] = &["verin", "verin-core", "verin-macros", "verin-macros-impl"];
const VERIN_GIT_URL: &str = "https://github.com/dkubb/verin.git";
const FORBIDDEN_MANIFEST_VERIN_PATH_MARKERS: &[&str] = &[".tools/verin-pin", "symbiote-2026-dec"];

fn is_verin_package_name(name: &str) -> bool {
    VERIN_PACKAGES.contains(&name)
}

fn is_verin_git_url(url: &str) -> bool {
    VERIN_GIT_URL_RE.is_match(url)
}

/// Enforce portable `verin` GitHub pin parity across root `Cargo.toml`,
/// `xtask/Cargo.toml`, workspace crate manifests, both lockfiles,
/// `docs/verification.md`, and `docs/verin-feature-requests.md`.
pub(crate) fn check_verin_pin_parity(repo_root: &Path) -> Result<(), String> {
    let root_path = repo_root.join("Cargo.toml");
    let root_raw = fs::read_to_string(&root_path)
        .map_err(|err| format!("failed to read `{}`: {err}", root_path.display()))?;
    check_manifest_no_legacy_verin_paths(&root_path, &root_raw)?;
    let root_table: toml::Table = toml::from_str(&root_raw)
        .map_err(|err| format!("failed to parse `{}`: {err}", root_path.display()))?;
    check_no_verin_source_overrides(&root_table, &root_path)?;
    let root_rev = extract_root_verin_pin(&root_table, &root_path)?;

    let xtask_path = repo_root.join("xtask/Cargo.toml");
    let xtask_raw = fs::read_to_string(&xtask_path)
        .map_err(|err| format!("failed to read `{}`: {err}", xtask_path.display()))?;
    check_manifest_no_legacy_verin_paths(&xtask_path, &xtask_raw)?;
    let xtask_table: toml::Table = toml::from_str(&xtask_raw)
        .map_err(|err| format!("failed to parse `{}`: {err}", xtask_path.display()))?;
    check_no_verin_source_overrides(&xtask_table, &xtask_path)?;
    check_xtask_verin_pin(&xtask_table, &xtask_path, &root_rev)?;

    let member_manifests = discover_workspace_member_manifests(repo_root, &root_table)?;

    for manifest_path in member_manifests {
        let raw = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        check_manifest_no_legacy_verin_paths(&manifest_path, &raw)?;
        let table: toml::Table = toml::from_str(&raw)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        check_no_verin_source_overrides(&table, &manifest_path)?;
        check_member_verin_inheritance(&table, &manifest_path)?;
    }

    for lock_rel in ["Cargo.lock", "xtask/Cargo.lock"] {
        let lock_path = repo_root.join(lock_rel);
        let lock_raw = fs::read_to_string(&lock_path)
            .map_err(|err| format!("failed to read `{}`: {err}", lock_path.display()))?;
        check_lockfile_verin_pin(&lock_path, &lock_raw, &root_rev)?;
    }

    for doc_rel in ["docs/verification.md", "docs/verin-feature-requests.md"] {
        let docs_path = repo_root.join(doc_rel);
        let docs_md = fs::read_to_string(&docs_path)
            .map_err(|err| format!("failed to read `{}`: {err}", docs_path.display()))?;
        check_verification_doc_verin_pin(&docs_path, &docs_md, &root_rev)?;
    }

    Ok(())
}

fn check_manifest_no_legacy_verin_paths(manifest_path: &Path, raw: &str) -> Result<(), String> {
    let normalized = raw.replace('\\', "/");
    for marker in FORBIDDEN_MANIFEST_VERIN_PATH_MARKERS {
        if normalized.contains(marker) {
            return Err(format!(
                "manifest `{}` references forbidden legacy path marker `{marker}`",
                manifest_path.display(),
            ));
        }
    }
    Ok(())
}

fn check_no_verin_source_overrides(table: &toml::Table, path: &Path) -> Result<(), String> {
    if let Some(patch_root) = table.get("patch").and_then(toml::Value::as_table) {
        for (source_key, patch_val) in patch_root {
            if is_verin_git_url(source_key) {
                return Err(format!(
                    "`{}` forbids `[patch.\"{source_key}\"]` override targeting `verin`",
                    path.display(),
                ));
            }
            if let Some(patch_entries) = patch_val.as_table() {
                for (dep_key, dep_val) in patch_entries {
                    if is_verin_dependency(dep_key, dep_val) {
                        return Err(format!(
                            "`{}` forbids `[patch.\"{source_key}\"].{dep_key}` override targeting `verin`",
                            path.display(),
                        ));
                    }
                }
            }
        }
    }
    if let Some(replace_tbl) = table.get("replace").and_then(toml::Value::as_table) {
        for (spec_key, dep_val) in replace_tbl {
            let targets_verin = if let Some((url, pkg_ver)) = spec_key.split_once('#') {
                let pkg = pkg_ver.split(':').next().unwrap_or(pkg_ver);
                is_verin_git_url(url) || is_verin_package_name(pkg)
            } else {
                let pkg = spec_key.split(':').next().unwrap_or(spec_key);
                is_verin_package_name(pkg)
            };
            if targets_verin || is_verin_dependency(spec_key, dep_val) {
                return Err(format!(
                    "`{}` forbids `[replace]` override `{spec_key}` targeting `verin`",
                    path.display(),
                ));
            }
        }
    }
    Ok(())
}

fn is_verin_dependency(dep_key: &str, dep_val: &toml::Value) -> bool {
    if is_verin_package_name(dep_key) {
        return true;
    }
    let Some(spec) = dep_val.as_table() else {
        return false;
    };
    spec.get("package").and_then(toml::Value::as_str).is_some_and(is_verin_package_name)
        || spec.get("git").and_then(toml::Value::as_str).is_some_and(is_verin_git_url)
}

fn validate_verin_git_pin_spec(spec: &toml::Value, label: &str) -> Result<FullGitSha, String> {
    let Some(table) = spec.as_table() else {
        return Err(format!("{label} must be an inline or standard TOML table"));
    };
    if table.get("git").and_then(toml::Value::as_str) != Some(VERIN_GIT_URL) {
        return Err(format!("{label} must set `git = \"{VERIN_GIT_URL}\"`"));
    }
    let Some(raw_rev) = table.get("rev").and_then(toml::Value::as_str) else {
        return Err(format!("{label} must pin an immutable 40-char `rev`"));
    };
    let rev = FullGitSha::try_new(raw_rev.to_owned()).map_err(|_| {
        format!("{label} `rev = \"{raw_rev}\"` must be a 40-char lowercase git SHA")
    })?;
    for forbidden in ["path", "branch", "tag", "version", "workspace"] {
        if table.contains_key(forbidden) {
            return Err(format!("{label} must not set `{forbidden}` alongside a git `rev` pin"));
        }
    }
    if table.get("default-features").and_then(toml::Value::as_bool) != Some(false) {
        return Err(format!("{label} must set `default-features = false`"));
    }
    Ok(rev)
}

fn extract_root_verin_pin(root: &toml::Table, path: &Path) -> Result<FullGitSha, String> {
    let Some(ws_deps) = root
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|ws| ws.get("dependencies"))
        .and_then(toml::Value::as_table)
    else {
        return Err(format!("`{}` must define `[workspace.dependencies]`", path.display()));
    };
    let Some(verin_spec) = ws_deps.get("verin") else {
        return Err(format!("`{}` must define `[workspace.dependencies].verin`", path.display()));
    };
    let rev = validate_verin_git_pin_spec(
        verin_spec,
        &format!("`{}` `[workspace.dependencies].verin`", path.display()),
    )?;
    for (dep_key, dep_val) in ws_deps {
        if dep_key != "verin" && is_verin_dependency(dep_key, dep_val) {
            return Err(format!(
                "`{}` defines duplicate `verin` workspace dependency `{dep_key}`",
                path.display(),
            ));
        }
    }
    check_no_extra_verin_dep_tables(root, path, false)?;
    if let Some(targets) = root.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                check_no_extra_verin_dep_tables(target_tbl, path, false)?;
            }
        }
    }
    Ok(rev)
}

fn check_xtask_verin_pin(
    xtask: &toml::Table,
    path: &Path,
    expected_rev: &FullGitSha,
) -> Result<(), String> {
    let Some(deps) = xtask.get("dependencies").and_then(toml::Value::as_table) else {
        return Err(format!("`{}` must define `[dependencies]`", path.display()));
    };
    let Some(verin_spec) = deps.get("verin") else {
        return Err(format!("`{}` must define `[dependencies].verin`", path.display()));
    };
    let rev = validate_verin_git_pin_spec(
        verin_spec,
        &format!("`{}` `[dependencies].verin`", path.display()),
    )?;
    if &rev != expected_rev {
        return Err(format!(
            "`{}` pins `verin` rev `{rev}` but root `Cargo.toml` pins `{expected_rev}`",
            path.display(),
        ));
    }
    check_no_extra_verin_dep_tables(xtask, path, true)?;
    if let Some(targets) = xtask.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                check_no_extra_verin_dep_tables(target_tbl, path, false)?;
            }
        }
    }
    Ok(())
}

fn check_no_extra_verin_dep_tables(
    table: &toml::Table,
    path: &Path,
    allow_top_level_dependencies_verin: bool,
) -> Result<(), String> {
    for &section in DepSection::members() {
        let section_name = section.as_str();
        let Some(deps) = table.get(section_name).and_then(toml::Value::as_table) else {
            continue;
        };
        for (dep_key, dep_val) in deps {
            if allow_top_level_dependencies_verin
                && section == DepSection::Dependencies
                && dep_key == "verin"
            {
                continue;
            }
            if is_verin_dependency(dep_key, dep_val) {
                return Err(format!(
                    "`{}` defines duplicate `verin` dependency `{dep_key}` in `[{section_name}]`",
                    path.display(),
                ));
            }
        }
    }
    Ok(())
}

fn check_member_verin_inheritance(member: &toml::Table, path: &Path) -> Result<(), String> {
    check_member_verin_dep_tables(member, path)?;
    if let Some(targets) = member.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                check_member_verin_dep_tables(target_tbl, path)?;
            }
        }
    }
    Ok(())
}

fn check_member_verin_dep_tables(table: &toml::Table, path: &Path) -> Result<(), String> {
    for &section in DepSection::members() {
        let section_name = section.as_str();
        let Some(deps) = table.get(section_name).and_then(toml::Value::as_table) else {
            continue;
        };
        for (dep_key, dep_val) in deps {
            if !is_verin_dependency(dep_key, dep_val) {
                continue;
            }
            if dep_key != "verin" {
                return Err(format!(
                    "`{}` `[{section_name}].{dep_key}` must inherit `verin = {{ workspace = true }}` directly",
                    path.display(),
                ));
            }
            let Some(spec) = dep_val.as_table() else {
                return Err(format!(
                    "`{}` `[{section_name}].verin` must use `{{ workspace = true }}`",
                    path.display(),
                ));
            };
            if spec.get("workspace").and_then(toml::Value::as_bool) != Some(true) {
                return Err(format!(
                    "`{}` `[{section_name}].verin` must set `workspace = true`",
                    path.display(),
                ));
            }
            for forbidden in ["path", "git", "rev", "branch", "tag", "version", "package"] {
                if spec.contains_key(forbidden) {
                    return Err(format!(
                        "`{}` `[{section_name}].verin` must not duplicate `{forbidden}` inline",
                        path.display(),
                    ));
                }
            }
            if spec.get("default-features").and_then(toml::Value::as_bool) == Some(true) {
                return Err(format!(
                    "`{}` `[{section_name}].verin` must not re-enable `default-features = true`",
                    path.display(),
                ));
            }
        }
    }
    Ok(())
}

fn contains_bounded_full_git_sha(text: &str, expected_rev: &FullGitSha) -> bool {
    let bytes = text.as_bytes();
    let expected = expected_rev.as_str();
    FULL_GIT_SHA_RE.find_iter(text).any(|m| {
        let prev_ok = m.start() == 0 || !bytes[m.start() - 1].is_ascii_alphanumeric();
        let next_ok = m.end() == bytes.len() || !bytes[m.end()].is_ascii_alphanumeric();
        prev_ok && next_ok && m.as_str() == expected
    })
}

fn check_lockfile_verin_pin(
    lock_path: &Path,
    lock_raw: &str,
    expected_rev: &FullGitSha,
) -> Result<(), String> {
    let lock_table: toml::Table = toml::from_str(lock_raw)
        .map_err(|err| format!("failed to parse `{}`: {err}", lock_path.display()))?;
    let Some(packages) = lock_table.get("package").and_then(toml::Value::as_array) else {
        return Err(format!("lockfile `{}` is missing `[[package]]` entries", lock_path.display()));
    };
    let expected_source = format!("git+{VERIN_GIT_URL}?rev={expected_rev}#{expected_rev}");
    let mut found_verin = false;
    for pkg_val in packages {
        let Some(pkg) = pkg_val.as_table() else {
            continue;
        };
        let name = pkg.get("name").and_then(toml::Value::as_str);
        let source = pkg.get("source").and_then(toml::Value::as_str);
        let is_verin_entry =
            name.is_some_and(is_verin_package_name) || source.is_some_and(is_verin_git_url);
        if !is_verin_entry {
            continue;
        }
        if name == Some("verin") {
            found_verin = true;
        }
        if source != Some(expected_source.as_str()) {
            let pkg_label = name.unwrap_or("<unnamed>");
            let actual = source.unwrap_or("<local path / missing source>");
            return Err(format!(
                "lockfile `{}` resolves `{pkg_label}` from `{actual}` instead of `{expected_source}`",
                lock_path.display(),
            ));
        }
    }
    if !found_verin {
        return Err(format!(
            "lockfile `{}` does not contain a resolved `verin` package entry",
            lock_path.display(),
        ));
    }
    Ok(())
}

fn check_verification_doc_verin_pin(
    docs_path: &Path,
    docs_md: &str,
    expected_rev: &FullGitSha,
) -> Result<(), String> {
    let normalized = docs_md.replace('\\', "/");
    if normalized.contains(".tools/verin-pin") {
        return Err(format!(
            "`{}` still references legacy `.tools/verin-pin`",
            docs_path.display()
        ));
    }
    if !docs_md.contains(VERIN_GIT_URL) {
        return Err(format!("`{}` must reference `{VERIN_GIT_URL}`", docs_path.display()));
    }
    if !contains_bounded_full_git_sha(docs_md, expected_rev) {
        return Err(format!(
            "`{}` does not reference exact pinned `verin` rev `{expected_rev}`",
            docs_path.display(),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/verin_pin.rs"]
mod proptests;
