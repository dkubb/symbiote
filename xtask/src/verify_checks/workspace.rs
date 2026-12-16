//! Workspace manifest, package directory, and crate entry-file discovery helpers.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use crate::domain::DepSection;

fn normalize_relative_path(raw: &str) -> Option<String> {
    let normalized = raw.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for seg in normalized.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

fn glob_segment_matches(pattern: &str, candidate: &str) -> bool {
    let pattern_chars: Vec<char> = pattern.chars().collect();
    let candidate_chars: Vec<char> = candidate.chars().collect();
    let (mut pat_idx, mut cand_idx) = (0usize, 0usize);
    let mut wildcard_pat: Option<usize> = None;
    let mut wildcard_cand = 0usize;
    while cand_idx < candidate_chars.len() {
        if pat_idx < pattern_chars.len()
            && (pattern_chars[pat_idx] == '?'
                || pattern_chars[pat_idx] == candidate_chars[cand_idx])
        {
            pat_idx += 1;
            cand_idx += 1;
        } else if pat_idx < pattern_chars.len() && pattern_chars[pat_idx] == '*' {
            wildcard_pat = Some(pat_idx);
            pat_idx += 1;
            wildcard_cand = cand_idx;
        } else if let Some(saved_pat) = wildcard_pat {
            pat_idx = saved_pat + 1;
            wildcard_cand += 1;
            cand_idx = wildcard_cand;
        } else {
            return false;
        }
    }
    while pat_idx < pattern_chars.len() && pattern_chars[pat_idx] == '*' {
        pat_idx += 1;
    }
    pat_idx == pattern_chars.len()
}

fn glob_path_matches(pattern: &str, rel_path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').filter(|seg| !seg.is_empty()).collect();
    let txt_segs: Vec<&str> = rel_path.split('/').filter(|seg| !seg.is_empty()).collect();
    let mut dp = vec![vec![false; txt_segs.len() + 1]; pat_segs.len() + 1];
    dp[0][0] = true;
    for pi in 0..pat_segs.len() {
        if pat_segs[pi] == "**" {
            dp[pi + 1][0] = dp[pi][0];
        }
    }
    for pi in 0..pat_segs.len() {
        for ti in 0..txt_segs.len() {
            if pat_segs[pi] == "**" {
                dp[pi + 1][ti + 1] = dp[pi][ti + 1] || dp[pi + 1][ti];
            } else if glob_segment_matches(pat_segs[pi], txt_segs[ti]) {
                dp[pi + 1][ti + 1] = dp[pi][ti];
            }
        }
    }
    dp[pat_segs.len()][txt_segs.len()]
}

fn is_workspace_excluded(rel_dir: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|pattern| {
        if pattern.contains('*') || pattern.contains('?') {
            glob_path_matches(pattern, rel_dir)
        } else {
            rel_dir == pattern || rel_dir.starts_with(&format!("{pattern}/"))
        }
    })
}

fn expand_member_glob_segments(
    repo_root: &Path,
    cur_rel: &str,
    segments: &[&str],
    out_dirs: &mut BTreeSet<String>,
) -> Result<(), String> {
    let Some((&first, rest)) = segments.split_first() else {
        out_dirs.insert(cur_rel.to_owned());
        return Ok(());
    };
    let cur_dir =
        if cur_rel.is_empty() { repo_root.to_path_buf() } else { repo_root.join(cur_rel) };
    if !cur_dir.is_dir() {
        return Ok(());
    }
    if first == "**" {
        expand_member_glob_segments(repo_root, cur_rel, rest, out_dirs)?;
        let entries = fs::read_dir(&cur_dir)
            .map_err(|err| format!("failed to read `{}`: {err}", cur_dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read workspace entry: {err}"))?;
            if !entry.path().is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if matches!(name.as_str(), ".git" | "target" | ".tools" | "mutants.out") {
                continue;
            }
            let next_rel = if cur_rel.is_empty() { name } else { format!("{cur_rel}/{name}") };
            expand_member_glob_segments(repo_root, &next_rel, segments, out_dirs)?;
        }
        return Ok(());
    }
    if first.contains('*') || first.contains('?') {
        let entries = fs::read_dir(&cur_dir)
            .map_err(|err| format!("failed to read `{}`: {err}", cur_dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read workspace entry: {err}"))?;
            if !entry.path().is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if matches!(name.as_str(), ".git" | "target" | ".tools" | "mutants.out") {
                continue;
            }
            if glob_segment_matches(first, &name) {
                let next_rel = if cur_rel.is_empty() { name } else { format!("{cur_rel}/{name}") };
                expand_member_glob_segments(repo_root, &next_rel, rest, out_dirs)?;
            }
        }
        return Ok(());
    }
    let next_rel = if cur_rel.is_empty() { first.to_owned() } else { format!("{cur_rel}/{first}") };
    expand_member_glob_segments(repo_root, &next_rel, rest, out_dirs)
}

fn collect_in_tree_dep_paths(
    table: &toml::Table,
    manifest_rel_dir: &str,
    workspace_deps: Option<&toml::Table>,
    out_rel_dirs: &mut Vec<String>,
) {
    for &section in DepSection::members() {
        let Some(deps) = table.get(section.as_str()).and_then(toml::Value::as_table) else {
            continue;
        };
        for (dep_key, dep_val) in deps {
            let Some(spec) = dep_val.as_table() else {
                continue;
            };
            if let Some(raw_path) = spec.get("path").and_then(toml::Value::as_str) {
                let combined = if manifest_rel_dir.is_empty() {
                    raw_path.to_owned()
                } else {
                    format!("{manifest_rel_dir}/{raw_path}")
                };
                if let Some(norm) = normalize_relative_path(&combined) {
                    out_rel_dirs.push(norm);
                }
            } else if spec.get("workspace").and_then(toml::Value::as_bool) == Some(true)
                && let Some(ws_path) = workspace_deps
                    .and_then(|deps| deps.get(dep_key))
                    .and_then(toml::Value::as_table)
                    .and_then(|ws_spec| ws_spec.get("path"))
                    .and_then(toml::Value::as_str)
                && let Some(norm) = normalize_relative_path(ws_path)
            {
                out_rel_dirs.push(norm);
            }
        }
    }
    if let Some(targets) = table.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table() {
                collect_in_tree_dep_paths(
                    target_tbl,
                    manifest_rel_dir,
                    workspace_deps,
                    out_rel_dirs,
                );
            }
        }
    }
}

fn manifest_path_for_rel_dir(repo_root: &Path, rel_dir: &str) -> PathBuf {
    if rel_dir.is_empty() {
        repo_root.join("Cargo.toml")
    } else {
        repo_root.join(rel_dir).join("Cargo.toml")
    }
}

fn expand_in_tree_path_members(
    repo_root: &Path,
    workspace_deps: Option<&toml::Table>,
    excludes: &[String],
    member_rel_dirs: &mut BTreeSet<String>,
) {
    // Cargo automatically includes eligible in-tree path dependencies of
    // workspace members unless excluded or belonging to a nested workspace.
    let mut queue: VecDeque<String> = member_rel_dirs.iter().cloned().collect();
    while let Some(rel_dir) = queue.pop_front() {
        let manifest_path = manifest_path_for_rel_dir(repo_root, &rel_dir);
        let Ok(raw) = fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(table) = toml::from_str::<toml::Table>(&raw) else {
            continue;
        };
        let mut dep_rel_dirs = Vec::new();
        collect_in_tree_dep_paths(&table, &rel_dir, workspace_deps, &mut dep_rel_dirs);
        for dep_dir in dep_rel_dirs {
            if dep_dir.is_empty()
                || member_rel_dirs.contains(&dep_dir)
                || is_workspace_excluded(&dep_dir, excludes)
            {
                continue;
            }
            let dep_manifest = repo_root.join(&dep_dir).join("Cargo.toml");
            if !dep_manifest.is_file() {
                continue;
            }
            let is_nested_workspace = fs::read_to_string(&dep_manifest)
                .ok()
                .and_then(|dep_raw| toml::from_str::<toml::Table>(&dep_raw).ok())
                .is_some_and(|dep_tbl| dep_tbl.contains_key("workspace"));
            if is_nested_workspace {
                continue;
            }
            member_rel_dirs.insert(dep_dir.clone());
            queue.push_back(dep_dir);
        }
    }
}

/// Discover workspace member manifests authoritatively from root `Cargo.toml`'s
/// `[workspace].members` (handling glob patterns and explicit paths), respecting
/// `[workspace].exclude`, and following eligible in-tree path dependencies that
/// Cargo automatically includes in the workspace.
pub(super) fn discover_workspace_member_manifests(
    repo_root: &Path,
    root_table: &toml::Table,
) -> Result<Vec<PathBuf>, String> {
    let root_path = repo_root.join("Cargo.toml");
    let Some(workspace) = root_table.get("workspace").and_then(toml::Value::as_table) else {
        return Err(format!("`{}` must define `[workspace]`", root_path.display()));
    };
    let Some(members_arr) = workspace.get("members").and_then(toml::Value::as_array) else {
        return Err(format!("`{}` must define `[workspace].members`", root_path.display()));
    };
    let mut member_patterns = Vec::with_capacity(members_arr.len());
    for entry in members_arr {
        let Some(pat) = entry.as_str().filter(|s| !s.is_empty()) else {
            return Err(format!(
                "`{}` `[workspace].members` entries must be non-empty strings",
                root_path.display(),
            ));
        };
        member_patterns.push(pat);
    }

    let excludes: Vec<String> =
        workspace.get("exclude").and_then(toml::Value::as_array).map_or_default(|arr| {
            arr.iter()
                .filter_map(toml::Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|pat| pat.replace('\\', "/").trim_matches('/').to_owned())
                .collect()
        });

    let mut member_rel_dirs: BTreeSet<String> = BTreeSet::new();
    for pattern in member_patterns {
        let normalized_pat = pattern.replace('\\', "/");
        if normalized_pat.contains('*') || normalized_pat.contains('?') {
            let segments: Vec<&str> =
                normalized_pat.split('/').filter(|seg| !seg.is_empty() && *seg != ".").collect();
            let mut matched = BTreeSet::new();
            expand_member_glob_segments(repo_root, "", &segments, &mut matched)?;
            for rel_dir in matched {
                if !is_workspace_excluded(&rel_dir, &excludes)
                    && manifest_path_for_rel_dir(repo_root, &rel_dir).is_file()
                {
                    member_rel_dirs.insert(rel_dir);
                }
            }
        } else {
            let Some(rel_dir) = normalize_relative_path(&normalized_pat) else {
                return Err(format!(
                    "`{}` `[workspace].members` pattern `{pattern}` escapes workspace root",
                    root_path.display(),
                ));
            };
            if is_workspace_excluded(&rel_dir, &excludes) {
                continue;
            }
            let manifest = manifest_path_for_rel_dir(repo_root, &rel_dir);
            if !manifest.is_file() {
                return Err(format!(
                    "`{}` `[workspace].members` entry `{pattern}` is missing `{}`",
                    root_path.display(),
                    manifest.display(),
                ));
            }
            member_rel_dirs.insert(rel_dir);
        }
    }

    let workspace_deps = workspace.get("dependencies").and_then(toml::Value::as_table);
    expand_in_tree_path_members(repo_root, workspace_deps, &excludes, &mut member_rel_dirs);

    Ok(member_rel_dirs
        .into_iter()
        .map(|rel_dir| manifest_path_for_rel_dir(repo_root, &rel_dir))
        .collect())
}

pub(super) fn discover_package_dirs(root_dir: &Path) -> Result<Vec<(String, PathBuf)>, String> {
    if !root_dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs = Vec::new();
    let entries = fs::read_dir(root_dir)
        .map_err(|err| format!("failed to read `{}`: {err}", root_dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|err| format!("failed to read directory entry: {err}"))?;
        let pkg_dir = entry.path();
        let manifest_path = pkg_dir.join("Cargo.toml");
        if !pkg_dir.is_dir() || !manifest_path.is_file() {
            continue;
        }
        let raw = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let table: toml::Table = toml::from_str(&raw)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        let pkg_name = table
            .get("package")
            .and_then(toml::Value::as_table)
            .and_then(|pkg| pkg.get("name"))
            .and_then(toml::Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| format!("missing `[package] name` in `{}`", manifest_path.display()))?;
        dirs.push((pkg_name, pkg_dir));
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    Ok(dirs)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum CrateTargetKind {
    Lib,
    Bin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CrateEntryFile {
    pub(super) kind: CrateTargetKind,
    pub(super) path: PathBuf,
}

pub(super) fn target_crate_ident(
    pkg_name: &str,
    target_idx: usize,
    kind: CrateTargetKind,
) -> String {
    let base = pkg_name.replace('-', "_");
    match kind {
        CrateTargetKind::Lib => base,
        CrateTargetKind::Bin => format!("{base}#bin{target_idx}"),
    }
}

pub(super) fn collect_crate_entry_files(pkg_dir: &Path) -> Result<Vec<CrateEntryFile>, String> {
    let src_dir = pkg_dir.join("src");
    let mut roots = Vec::new();
    let mut seen_canonical = BTreeSet::new();
    let mut push_root = |kind: CrateTargetKind, candidate: PathBuf| {
        if candidate.is_file() {
            let canonical = fs::canonicalize(&candidate).unwrap_or_else(|_| candidate.clone());
            if seen_canonical.insert((kind, canonical)) {
                roots.push(CrateEntryFile { kind, path: candidate });
            }
        }
    };

    let mut has_explicit_lib = false;
    let mut autolib = true;
    let mut autobins = true;
    let manifest_path = pkg_dir.join("Cargo.toml");
    if manifest_path.is_file() {
        let raw = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let table: toml::Table = toml::from_str(&raw)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        let pkg_table = table.get("package").and_then(toml::Value::as_table);
        let pkg_name = pkg_table.and_then(|pkg| pkg.get("name")).and_then(toml::Value::as_str);
        if let Some(flag) =
            pkg_table.and_then(|pkg| pkg.get("autolib")).and_then(toml::Value::as_bool)
        {
            autolib = flag;
        }
        if let Some(flag) =
            pkg_table.and_then(|pkg| pkg.get("autobins")).and_then(toml::Value::as_bool)
        {
            autobins = flag;
        }
        if let Some(lib_table) = table.get("lib").and_then(toml::Value::as_table) {
            has_explicit_lib = true;
            if let Some(lib_path) = lib_table.get("path").and_then(toml::Value::as_str) {
                push_root(CrateTargetKind::Lib, pkg_dir.join(lib_path));
            } else {
                push_root(CrateTargetKind::Lib, src_dir.join("lib.rs"));
            }
        }
        if let Some(bins) = table.get("bin").and_then(toml::Value::as_array) {
            for bin in bins {
                let Some(bin_table) = bin.as_table() else {
                    continue;
                };
                if let Some(path) = bin_table.get("path").and_then(toml::Value::as_str) {
                    push_root(CrateTargetKind::Bin, pkg_dir.join(path));
                } else if let Some(name) = bin_table.get("name").and_then(toml::Value::as_str) {
                    push_root(CrateTargetKind::Bin, src_dir.join("bin").join(format!("{name}.rs")));
                    push_root(CrateTargetKind::Bin, src_dir.join("bin").join(name).join("main.rs"));
                    if pkg_name.is_none() || pkg_name == Some(name) {
                        push_root(CrateTargetKind::Bin, src_dir.join("main.rs"));
                    }
                }
            }
        }
    }

    if !has_explicit_lib && autolib {
        push_root(CrateTargetKind::Lib, src_dir.join("lib.rs"));
    }
    if autobins {
        push_root(CrateTargetKind::Bin, src_dir.join("main.rs"));
        let bin_dir = src_dir.join("bin");
        if bin_dir.is_dir() {
            let mut bin_entries: Vec<PathBuf> = fs::read_dir(&bin_dir)
                .map_err(|err| format!("failed to read `{}`: {err}", bin_dir.display()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|err| format!("failed to read directory entry: {err}"))?
                .into_iter()
                .map(|entry| entry.path())
                .collect();
            bin_entries.sort();
            for entry in bin_entries {
                if entry.is_file() && entry.extension().and_then(|ext| ext.to_str()) == Some("rs") {
                    push_root(CrateTargetKind::Bin, entry);
                } else if entry.is_dir() {
                    push_root(CrateTargetKind::Bin, entry.join("main.rs"));
                }
            }
        }
    }
    Ok(roots)
}
