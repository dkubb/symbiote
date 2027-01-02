//! Public trait manifest and `symbiote-sim` injectable-port parity ratchet.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use proc_macro2::{TokenStream, TokenTree};

pub(super) use crate::domain::PublicTraitKind;

use super::cfg_resolver::{
    CfgExpr, Satisfiability, conjoin_attrs_cfg, conjoin_attrs_cfg_strict, parse_cfg_attr_args,
    resolve_include_macro_file_strict, resolve_inline_mod_dirs, resolve_out_of_line_mod_files_all,
};
use super::import_resolver::{CrateExportGraph, ImportScope, format_mod_path};
use super::syn_helpers::{
    collect_matcher_metavars, extract_macro_rules_arms, is_macro_rules_path, item_attrs,
    module_search_dirs_for_known_root, read_and_parse_rust_file, unraw_ident,
};
use super::workspace::{
    CrateTargetKind, collect_crate_entry_files, discover_package_dirs, target_crate_ident,
};

/// Closed-manifest entry classifying one `pub trait` declared under `crates/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PublicTraitManifestEntry {
    pub(super) crate_name: &'static str,
    pub(super) trait_name: &'static str,
    pub(super) kind: PublicTraitKind,
}

/// Canonical closed manifest of every `pub trait` declared across `crates/`.
///
/// Any new `pub trait` must be classified here as either [`PublicTraitKind::Port`]
/// (requiring a deterministic simulator implementation in `crates/symbiote-sim/src/`)
/// or [`PublicTraitKind::DomainTrait`], and any removed trait fails verification
/// until pruned.
pub(super) const PUBLIC_TRAIT_MANIFEST: &[PublicTraitManifestEntry] = &[
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "CgroupV2Fs",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "CommandArgBoundedStrPredicate",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "ManagedChildPort",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "NulFreeChar",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "NulFreeSealed",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "NulFreeStrPredicate",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "Orphan",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "ProcessControlPort",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "ProcessRunner",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "ProcessSpawner",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "SpawnedProcess",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-cli",
        trait_name: "StaticCommandArg",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-llm",
        trait_name: "HttpTransport",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-llm",
        trait_name: "HttpTransportSpawner",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-adapter-llm",
        trait_name: "SpawnedHttpRequest",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-atlas",
        trait_name: "PatternCatalog",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-context",
        trait_name: "ContextItemBytes",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-event-log",
        trait_name: "CausalRecord",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-petri",
        trait_name: "GuardedToken",
        kind: PublicTraitKind::DomainTrait,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ArtifactStore",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ClockPort",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "ContextStoreSink",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "DrainWaitPort",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "EventLogStore",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "RuntimeEnv",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "SignalLogStore",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "SoftLimitObserver",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "TempIdPort",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-runtime",
        trait_name: "WorkerPort",
        kind: PublicTraitKind::Port,
    },
    PublicTraitManifestEntry {
        crate_name: "symbiote-scheduler",
        trait_name: "Ranker",
        kind: PublicTraitKind::Port,
    },
];

/// Enforce closed `pub trait` classification across `crates/` and verify every
/// declared [`PublicTraitKind::Port`] has a non-test `impl` in `crates/symbiote-sim/src/`.
pub(crate) fn check_port_parity(repo_root: &Path) -> Result<(), String> {
    check_port_parity_with(repo_root, PUBLIC_TRAIT_MANIFEST)
}

type DiscoveredPubTraitMap = BTreeMap<(String, String), DiscoveredPubTrait>;

fn discover_workspace_pub_traits(
    crates_dir: &Path,
) -> Result<(DiscoveredPubTraitMap, BTreeMap<String, CrateExportGraph>), String> {
    let packages = discover_package_dirs(crates_dir)?;
    let mut discovered_traits: BTreeMap<(String, String), DiscoveredPubTrait> = BTreeMap::new();
    let mut crate_lib_reexports: BTreeMap<String, CrateExportGraph> = BTreeMap::new();
    for (pkg_name, pkg_dir) in &packages {
        let mut crate_traits = Vec::new();
        let target_graphs = collect_crate_pub_traits(pkg_dir, &mut crate_traits)?;
        for (kind, _, graph) in target_graphs {
            if kind == CrateTargetKind::Lib {
                crate_lib_reexports.insert(pkg_name.clone(), graph);
            }
        }
        for trait_info in crate_traits {
            let key = (pkg_name.clone(), trait_info.trait_name.clone());
            if let Some(existing) = discovered_traits.get_mut(&key) {
                if existing.canonical_file == trait_info.canonical_file
                    && existing.line == trait_info.line
                    && existing.mod_path == trait_info.mod_path
                {
                    existing.cfg = CfgExpr::or(existing.cfg.clone(), trait_info.cfg);
                    if trait_info.target_kind == CrateTargetKind::Lib {
                        existing.target_kind = CrateTargetKind::Lib;
                        existing.lib_cfg =
                            CfgExpr::or(existing.lib_cfg.clone(), trait_info.lib_cfg);
                    }
                    continue;
                }
                let first_mod = format_mod_path(pkg_name, &existing.mod_path);
                let second_mod = format_mod_path(pkg_name, &trait_info.mod_path);
                return Err(format!(
                    "ambiguous duplicate `pub trait {}` in `{pkg_name}`: declared at `{}:{}` (module `{first_mod}`) and `{}:{}` (module `{second_mod}`)",
                    trait_info.trait_name,
                    existing.file.display(),
                    existing.line,
                    trait_info.file.display(),
                    trait_info.line,
                ));
            }
            discovered_traits.insert(key, trait_info);
        }
    }
    Ok((discovered_traits, crate_lib_reexports))
}

pub(super) fn check_port_parity_with(
    repo_root: &Path,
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

    let (discovered_traits, crate_lib_reexports) =
        discover_workspace_pub_traits(&repo_root.join("crates"))?;

    for ((crate_name, trait_name), trait_info) in &discovered_traits {
        if !manifest_map.contains_key(&(crate_name.as_str(), trait_name.as_str())) {
            return Err(format!(
                "unclassified `pub trait {trait_name}` in `{crate_name}` (`{}:{}`): classify it as `Port` or `DomainTrait` in `PUBLIC_TRAIT_MANIFEST`",
                trait_info.file.display(),
                trait_info.line,
            ));
        }
    }

    for entry in manifest {
        if !discovered_traits
            .contains_key(&(entry.crate_name.to_owned(), entry.trait_name.to_owned()))
        {
            return Err(format!(
                "stale `PUBLIC_TRAIT_MANIFEST` entry `{}::{}` no longer exists under `crates/`",
                entry.crate_name, entry.trait_name
            ));
        }
    }

    let expected_ports: BTreeMap<(String, String), (&str, &str)> = manifest
        .iter()
        .filter(|entry| entry.kind.requires_sim_impl())
        .map(|entry| {
            (
                (entry.crate_name.replace('-', "_"), entry.trait_name.to_owned()),
                (entry.crate_name, entry.trait_name),
            )
        })
        .collect();

    if expected_ports.is_empty() {
        return Ok(());
    }

    let expected_port_paths =
        build_expected_port_paths(&expected_ports, &discovered_traits, &crate_lib_reexports)?;

    let sim_dir = repo_root.join("crates/symbiote-sim");
    if !sim_dir.join("src").is_dir() {
        return Err(format!(
            "missing simulator crate source directory `{}`",
            sim_dir.join("src").display()
        ));
    }
    let implemented_ports = collect_sim_implemented_ports(&sim_dir, &expected_port_paths)?;
    let mut missing: Vec<String> = Vec::new();
    for (key, (crate_name, trait_name)) in &expected_ports {
        if !implemented_ports.contains(key) {
            missing.push(format!("{crate_name}::{trait_name}"));
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "port-parity violation: `crates/symbiote-sim/src/` lacks simulator `impl` for port(s): {}",
            missing.join(", ")
        ));
    }

    Ok(())
}

pub(super) type CfgPathCatalog = BTreeMap<Vec<String>, BTreeMap<(String, String), CfgExpr>>;

pub(super) fn insert_cfg_path_entry(
    map: &mut CfgPathCatalog,
    path: Vec<String>,
    key: (String, String),
    cfg: CfgExpr,
) {
    if !cfg.is_possibly_satisfiable() {
        return;
    }
    map.entry(path)
        .or_default()
        .entry(key)
        .and_modify(|prev| *prev = CfgExpr::or(prev.clone(), cfg.clone()))
        .or_insert(cfg);
}

/// Resolved lookup tables for all [`PublicTraitKind::Port`] traits across the
/// workspace, supporting both external (`public_paths`) and crate-internal
/// (`internal_paths`) path resolution.
#[derive(Debug, Default)]
pub(super) struct PortTraitCatalog {
    pub(super) public_paths: CfgPathCatalog,
    pub(super) internal_paths: CfgPathCatalog,
}

impl PortTraitCatalog {
    pub(super) fn match_resolved_trait(
        &self,
        current_crate_ident: &str,
        resolved: &[String],
        query_cfg: &CfgExpr,
    ) -> Option<&(String, String)> {
        if let Some(entries) = self.public_paths.get(resolved)
            && let Some((key, _)) = entries.iter().find(|(_, cfg)| {
                CfgExpr::and(query_cfg.clone(), (*cfg).clone()).is_possibly_satisfiable()
            })
        {
            return Some(key);
        }
        if resolved.first().map(String::as_str) == Some(current_crate_ident)
            && let Some(entries) = self.internal_paths.get(resolved)
            && let Some((key, _)) = entries.iter().find(|(_, cfg)| {
                CfgExpr::and(query_cfg.clone(), (*cfg).clone()).is_possibly_satisfiable()
            })
        {
            return Some(key);
        }
        None
    }
}

/// Build a [`PortTraitCatalog`] covering every [`PublicTraitKind::Port`] entry
/// in `manifest` across `all_packages`.
pub(super) fn build_port_trait_catalog(
    all_packages: &[(String, PathBuf)],
    manifest: &[PublicTraitManifestEntry],
) -> Result<PortTraitCatalog, String> {
    let mut wanted_by_crate: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for entry in manifest {
        if entry.kind.requires_sim_impl() {
            wanted_by_crate.entry(entry.crate_name).or_default().insert(entry.trait_name);
        }
    }
    if wanted_by_crate.is_empty() {
        return Ok(PortTraitCatalog::default());
    }

    let mut public_paths = CfgPathCatalog::new();
    let mut internal_paths = CfgPathCatalog::new();
    for (pkg_name, pkg_dir) in all_packages {
        let Some(wanted_traits) = wanted_by_crate.get(pkg_name.as_str()) else {
            continue;
        };
        let crate_ident = pkg_name.replace('-', "_");
        let mut crate_traits = Vec::new();
        let target_graphs = collect_crate_pub_traits(pkg_dir, &mut crate_traits)?;
        for trait_info in crate_traits {
            if !wanted_traits.contains(trait_info.trait_name.as_str()) {
                continue;
            }
            let key = (crate_ident.clone(), trait_info.trait_name.clone());
            let target_ident =
                target_crate_ident(pkg_name, trait_info.target_idx, trait_info.target_kind);
            let mut defining_path = Vec::with_capacity(2 + trait_info.mod_path.len());
            defining_path.push(target_ident.clone());
            defining_path.extend(trait_info.mod_path.iter().cloned());
            defining_path.push(trait_info.trait_name.clone());
            insert_cfg_path_entry(
                &mut internal_paths,
                defining_path.clone(),
                key.clone(),
                trait_info.cfg.clone(),
            );
            if trait_info.target_kind == CrateTargetKind::Lib {
                insert_cfg_path_entry(
                    &mut public_paths,
                    defining_path,
                    key.clone(),
                    trait_info.cfg.clone(),
                );
            }

            let reexports = &target_graphs[trait_info.target_idx].2;
            let mut rel_target = trait_info.mod_path;
            rel_target.push(trait_info.trait_name);
            if trait_info.target_kind == CrateTargetKind::Lib {
                for (exported_path, export_cfg) in
                    reexports.public_export_paths_for(&crate_ident, &rel_target)?
                {
                    let eff = CfgExpr::and(trait_info.cfg.clone(), export_cfg);
                    insert_cfg_path_entry(&mut public_paths, exported_path, key.clone(), eff);
                }
            }
            for (internal_path, internal_cfg) in
                reexports.export_paths_for(&target_ident, &rel_target, true)?
            {
                let eff = CfgExpr::and(trait_info.cfg.clone(), internal_cfg);
                insert_cfg_path_entry(&mut internal_paths, internal_path, key.clone(), eff);
            }
        }
    }

    Ok(PortTraitCatalog { public_paths, internal_paths })
}

fn build_expected_port_paths(
    expected_ports: &BTreeMap<(String, String), (&str, &str)>,
    discovered_traits: &BTreeMap<(String, String), DiscoveredPubTrait>,
    crate_lib_reexports: &BTreeMap<String, CrateExportGraph>,
) -> Result<CfgPathCatalog, String> {
    let mut expected_port_paths = CfgPathCatalog::new();
    for (key, &(crate_name, trait_name)) in expected_ports {
        let trait_info = &discovered_traits[&(crate_name.to_owned(), trait_name.to_owned())];
        if trait_info.target_kind != CrateTargetKind::Lib {
            continue;
        }
        let crate_ident = &key.0;
        let mut defining_path = Vec::with_capacity(2 + trait_info.mod_path.len());
        defining_path.push(crate_ident.clone());
        defining_path.extend(trait_info.mod_path.iter().cloned());
        defining_path.push(trait_name.to_owned());
        insert_cfg_path_entry(
            &mut expected_port_paths,
            defining_path,
            key.clone(),
            trait_info.lib_cfg.clone(),
        );

        let reexports = &crate_lib_reexports[crate_name];
        let mut rel_target = trait_info.mod_path.clone();
        rel_target.push(trait_name.to_owned());
        for (exported_path, export_cfg) in
            reexports.public_export_paths_for(crate_ident, &rel_target)?
        {
            let eff = CfgExpr::and(trait_info.lib_cfg.clone(), export_cfg);
            insert_cfg_path_entry(&mut expected_port_paths, exported_path, key.clone(), eff);
        }
    }
    Ok(expected_port_paths)
}

fn is_verus_item_macro_path(path: &syn::Path) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    matches!(
        seg_refs.as_slice(),
        ["verus"] | ["verin" | "builtin_macros", "verus"] | ["vstd", "prelude", "verus"]
    )
}

fn is_compile_error_macro_path(path: &syn::Path) -> bool {
    let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    matches!(seg_refs.as_slice(), ["compile_error"] | ["core" | "std", "compile_error"])
}

fn is_safe_trait_discovery_metavar_kind(kind: &str) -> bool {
    matches!(kind, "ty" | "literal" | "lifetime" | "path" | "pat" | "pat_param" | "vis" | "meta")
}

fn body_may_emit_trait_or_mod(
    stream: TokenStream,
    bindings: &BTreeMap<String, BTreeSet<String>>,
) -> bool {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    for (idx, tt) in tokens.iter().enumerate() {
        match tt {
            TokenTree::Punct(p) if p.as_char() == '$' => {
                if let Some(TokenTree::Ident(var)) = tokens.get(idx + 1) {
                    let var_name = unraw_ident(var);
                    if var_name != "crate" {
                        let Some(kinds) = bindings.get(&var_name) else {
                            return true;
                        };
                        if kinds.iter().any(|k| !is_safe_trait_discovery_metavar_kind(k)) {
                            return true;
                        }
                    }
                }
            }
            TokenTree::Ident(ident) => {
                let text = unraw_ident(ident);
                if matches!(text.as_str(), "trait" | "mod" | "include") {
                    return true;
                }
                if matches!(tokens.get(idx + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!') {
                    return true;
                }
            }
            TokenTree::Group(group) => {
                if body_may_emit_trait_or_mod(group.stream(), bindings) {
                    return true;
                }
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
    false
}

fn macro_rules_arm_may_emit_trait_or_mod(matcher: TokenStream, body: TokenStream) -> bool {
    let mut bindings = BTreeMap::new();
    collect_matcher_metavars(matcher, &mut bindings);
    body_may_emit_trait_or_mod(body, &bindings)
}

fn meta_macro_use_cfg(meta: &syn::Meta, inherited_cfg: &CfgExpr) -> CfgExpr {
    let segs: Vec<String> =
        meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    if seg_refs.as_slice() == ["macro_use"] {
        return inherited_cfg.clone();
    }
    if matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"])
        && let syn::Meta::List(list) = meta
        && let Some((pred, metas)) = parse_cfg_attr_args(list.tokens.clone())
    {
        let combined = CfgExpr::and(inherited_cfg.clone(), pred);
        if combined.is_possibly_satisfiable() {
            return metas.iter().fold(CfgExpr::False, |acc, nested| {
                CfgExpr::or(acc, meta_macro_use_cfg(nested, &combined))
            });
        }
    }
    CfgExpr::False
}

fn macro_use_attr_cfg(attrs: &[syn::Attribute], inherited_cfg: &CfgExpr) -> CfgExpr {
    attrs.iter().fold(CfgExpr::False, |acc, attr| {
        CfgExpr::or(acc, meta_macro_use_cfg(&attr.meta, inherited_cfg))
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MacroSafetyEntry {
    cfg: CfgExpr,
    is_safe: bool,
}

type MacroSafetyMap = BTreeMap<String, Vec<MacroSafetyEntry>>;

fn record_macro_safety(
    macro_safety: &mut MacroSafetyMap,
    name: String,
    def_cfg: &CfgExpr,
    is_safe: bool,
) {
    let entries = macro_safety.entry(name).or_default();
    let not_def = def_cfg.clone().negate();
    let mut kept = Vec::with_capacity(entries.len() + 1);
    for mut entry in entries.drain(..) {
        entry.cfg = CfgExpr::and(entry.cfg, not_def.clone());
        if entry.cfg.is_possibly_satisfiable() {
            kept.push(entry);
        }
    }
    kept.push(MacroSafetyEntry { cfg: def_cfg.clone(), is_safe });
    *entries = kept;
}

fn is_macro_safe_under_cfg(
    macro_safety: &MacroSafetyMap,
    name: &str,
    invoke_cfg: &CfgExpr,
) -> bool {
    let Some(entries) = macro_safety.get(name) else {
        return false;
    };
    let mut safe_covered = CfgExpr::False;
    for entry in entries {
        let active = CfgExpr::and(invoke_cfg.clone(), entry.cfg.clone());
        if !active.is_possibly_satisfiable() {
            continue;
        }
        if !entry.is_safe {
            return false;
        }
        safe_covered = CfgExpr::or(safe_covered, entry.cfg.clone());
    }
    let uncovered = CfgExpr::and(invoke_cfg.clone(), safe_covered.negate());
    uncovered.satisfiability() == Satisfiability::Unsat
}

fn merge_macro_use_exports(
    parent_macros: &mut MacroSafetyMap,
    child_macros: &MacroSafetyMap,
    before_child: &MacroSafetyMap,
    branch_cfg: &CfgExpr,
) {
    for (name, child_entries) in child_macros {
        if before_child.get(name) == Some(child_entries) {
            continue;
        }
        let parent_entries = parent_macros.entry(name.clone()).or_default();
        let not_branch = branch_cfg.clone().negate();
        let mut merged = Vec::new();
        for mut entry in parent_entries.drain(..) {
            entry.cfg = CfgExpr::and(entry.cfg, not_branch.clone());
            if entry.cfg.is_possibly_satisfiable() {
                merged.push(entry);
            }
        }
        for entry in child_entries {
            let scoped = CfgExpr::and(entry.cfg.clone(), branch_cfg.clone());
            if scoped.is_possibly_satisfiable() {
                merged.push(MacroSafetyEntry { cfg: scoped, is_safe: entry.is_safe });
            }
        }
        *parent_entries = merged;
    }
}

fn token_stream_has_pub_trait_or_mod_or_include(stream: TokenStream) -> bool {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    for (idx, tt) in tokens.iter().enumerate() {
        match tt {
            TokenTree::Ident(ident) => {
                let text = unraw_ident(ident);
                if text == "pub"
                    && matches!(tokens.get(idx + 1), Some(TokenTree::Ident(next)) if unraw_ident(next) == "trait")
                {
                    return true;
                }
                if text == "include"
                    && matches!(tokens.get(idx + 1), Some(TokenTree::Punct(p)) if p.as_char() == '!')
                {
                    return true;
                }
                if text == "mod" && matches!(tokens.get(idx + 1), Some(TokenTree::Ident(_))) {
                    return true;
                }
            }
            TokenTree::Group(group) => {
                if token_stream_has_pub_trait_or_mod_or_include(group.stream()) {
                    return true;
                }
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
    }
    false
}

#[derive(Debug, Clone)]
struct DiscoveredPubTrait {
    mod_path: Vec<String>,
    trait_name: String,
    file: PathBuf,
    canonical_file: PathBuf,
    line: usize,
    cfg: CfgExpr,
    lib_cfg: CfgExpr,
    target_idx: usize,
    target_kind: CrateTargetKind,
}

fn collect_crate_pub_traits(
    pkg_dir: &Path,
    out: &mut Vec<DiscoveredPubTrait>,
) -> Result<Vec<(CrateTargetKind, usize, CrateExportGraph)>, String> {
    let mut target_graphs = Vec::new();
    let mut active_stack = BTreeSet::new();
    for (target_idx, entry) in collect_crate_entry_files(pkg_dir)?.into_iter().enumerate() {
        let mut macro_safety = BTreeMap::new();
        let mut reexports = CrateExportGraph::default();
        let start_len = out.len();
        let _inner_macro_use_cfg = collect_pub_traits_in_file(
            pkg_dir,
            &entry.path,
            true,
            &[],
            &CfgExpr::True,
            &mut macro_safety,
            &mut active_stack,
            &mut reexports,
            out,
        )?;
        for trait_info in &mut out[start_len..] {
            trait_info.target_idx = target_idx;
            trait_info.target_kind = entry.kind;
            trait_info.lib_cfg = if entry.kind == CrateTargetKind::Lib {
                trait_info.cfg.clone()
            } else {
                CfgExpr::False
            };
        }
        target_graphs.push((entry.kind, target_idx, reexports));
    }
    Ok(target_graphs)
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree trait discovery threads explicit crate, module path, cfg, macro scope, and cycle guard"
)]
fn collect_pub_traits_in_file(
    pkg_dir: &Path,
    file: &Path,
    is_root_or_path_attr: bool,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    macro_safety: &mut MacroSafetyMap,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    out: &mut Vec<DiscoveredPubTrait>,
) -> Result<CfgExpr, String> {
    let canonical = crate::canonical_or_original(file);
    if !active_stack.insert(canonical.clone()) {
        return Ok(CfgExpr::False);
    }
    let result = (|| {
        let parsed = read_and_parse_rust_file(file)?;
        let Some(file_cfg) = conjoin_attrs_cfg(inherited_cfg, &parsed.attrs) else {
            return Ok(CfgExpr::False);
        };
        let inner_macro_use_cfg = macro_use_attr_cfg(&parsed.attrs, &file_cfg);
        let file_dir = file.parent().unwrap_or(Path::new(""));
        let (path_attr_dir, submod_dir) =
            module_search_dirs_for_known_root(file, is_root_or_path_attr);
        collect_pub_traits_in_items(
            pkg_dir,
            file,
            &canonical,
            file_dir,
            &path_attr_dir,
            &submod_dir,
            mod_path,
            &file_cfg,
            &parsed.items,
            macro_safety,
            active_stack,
            reexports,
            out,
        )?;
        Ok(inner_macro_use_cfg)
    })();
    active_stack.remove(&canonical);
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree trait discovery threads explicit module path, directories, cfg, macro scope, and cycle guard"
)]
fn collect_pub_traits_in_items(
    pkg_dir: &Path,
    file: &Path,
    canonical_file: &Path,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    items: &[syn::Item],
    macro_safety: &mut MacroSafetyMap,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    out: &mut Vec<DiscoveredPubTrait>,
) -> Result<(), String> {
    reexports.record_from_module_items(mod_path, items, inherited_cfg);
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        match item {
            syn::Item::Trait(item_trait) => {
                if matches!(item_trait.vis, syn::Visibility::Public(_)) {
                    let line = item_trait.ident.span().start().line;
                    out.push(DiscoveredPubTrait {
                        mod_path: mod_path.to_vec(),
                        trait_name: unraw_ident(&item_trait.ident),
                        file: file.to_path_buf(),
                        canonical_file: canonical_file.to_path_buf(),
                        line,
                        cfg: item_cfg.clone(),
                        lib_cfg: CfgExpr::False,
                        target_idx: 0,
                        target_kind: CrateTargetKind::Bin,
                    });
                }
            }
            syn::Item::Mod(item_mod) => {
                collect_pub_traits_in_mod(
                    pkg_dir,
                    file,
                    canonical_file,
                    file_dir,
                    path_attr_dir,
                    submod_dir,
                    mod_path,
                    &item_cfg,
                    item_mod,
                    macro_safety,
                    active_stack,
                    reexports,
                    out,
                )?;
            }
            syn::Item::Macro(item_macro) => {
                collect_pub_traits_in_item_macro(
                    pkg_dir,
                    file,
                    file_dir,
                    mod_path,
                    &item_cfg,
                    item_macro,
                    macro_safety,
                    active_stack,
                    reexports,
                    out,
                )?;
            }
            _ => {}
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree trait discovery threads explicit module path, directories, cfg, macro scope, and cycle guard"
)]
fn collect_pub_traits_in_mod(
    pkg_dir: &Path,
    file: &Path,
    canonical_file: &Path,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    mod_path: &[String],
    item_cfg: &CfgExpr,
    item_mod: &syn::ItemMod,
    macro_safety: &mut MacroSafetyMap,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    out: &mut Vec<DiscoveredPubTrait>,
) -> Result<(), String> {
    let mut child_mod_path = mod_path.to_vec();
    child_mod_path.push(unraw_ident(&item_mod.ident));
    let outer_macro_use_cfg = macro_use_attr_cfg(&item_mod.attrs, item_cfg);
    let before_child = macro_safety.clone();
    if let Some((_, mod_items)) = &item_mod.content {
        for (inner_dir, branch_cfg) in
            resolve_inline_mod_dirs(item_mod, path_attr_dir, submod_dir, file, item_cfg)?
        {
            let mut child_macros = before_child.clone();
            collect_pub_traits_in_items(
                pkg_dir,
                file,
                canonical_file,
                file_dir,
                &inner_dir,
                &inner_dir,
                &child_mod_path,
                &branch_cfg,
                mod_items,
                &mut child_macros,
                active_stack,
                reexports,
                out,
            )?;
            let export_cfg = CfgExpr::and(branch_cfg, outer_macro_use_cfg.clone());
            if export_cfg.is_possibly_satisfiable() {
                merge_macro_use_exports(macro_safety, &child_macros, &before_child, &export_cfg);
            }
        }
    } else {
        for (mod_file, is_path_attr, branch_cfg) in
            resolve_out_of_line_mod_files_all(item_mod, path_attr_dir, submod_dir, file, item_cfg)?
        {
            let mut child_macros = before_child.clone();
            let inner_macro_use_cfg = collect_pub_traits_in_file(
                pkg_dir,
                &mod_file,
                is_path_attr,
                &child_mod_path,
                &branch_cfg,
                &mut child_macros,
                active_stack,
                reexports,
                out,
            )?;
            let export_cfg = CfgExpr::and(
                branch_cfg,
                CfgExpr::or(outer_macro_use_cfg.clone(), inner_macro_use_cfg),
            );
            if export_cfg.is_possibly_satisfiable() {
                merge_macro_use_exports(macro_safety, &child_macros, &before_child, &export_cfg);
            }
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "item-macro trait discovery threads explicit crate, module path, cfg, macro scope, and cycle guard"
)]
fn collect_pub_traits_in_item_macro(
    pkg_dir: &Path,
    file: &Path,
    file_dir: &Path,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    item_macro: &syn::ItemMacro,
    macro_safety: &mut MacroSafetyMap,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    out: &mut Vec<DiscoveredPubTrait>,
) -> Result<(), String> {
    if is_macro_rules_path(&item_macro.mac.path) {
        if let Some(name) = &item_macro.ident {
            let arms = extract_macro_rules_arms(item_macro.mac.tokens.clone());
            let is_safe = !arms.is_empty()
                && arms
                    .into_iter()
                    .all(|(matcher, body)| !macro_rules_arm_may_emit_trait_or_mod(matcher, body));
            record_macro_safety(macro_safety, unraw_ident(name), inherited_cfg, is_safe);
        }
        return Ok(());
    }
    if let Some(inc_file) =
        resolve_include_macro_file_strict(&item_macro.mac, file_dir, pkg_dir, file)?
    {
        let _inner_macro_use_cfg = collect_pub_traits_in_file(
            pkg_dir,
            &inc_file,
            true,
            mod_path,
            inherited_cfg,
            macro_safety,
            active_stack,
            reexports,
            out,
        )?;
        return Ok(());
    }
    if is_compile_error_macro_path(&item_macro.mac.path) {
        return Ok(());
    }
    if is_verus_item_macro_path(&item_macro.mac.path) {
        if token_stream_has_pub_trait_or_mod_or_include(item_macro.mac.tokens.clone()) {
            let line =
                item_macro.mac.path.segments.first().map_or(1, |s| s.ident.span().start().line);
            return Err(format!(
                "unsupported `verus!` block containing `pub trait`, `mod`, or `include!` in `{}:{line}`",
                file.display()
            ));
        }
        return Ok(());
    }
    if let Some(ident) = item_macro.mac.path.get_ident()
        && is_macro_safe_under_cfg(macro_safety, &unraw_ident(ident), inherited_cfg)
    {
        return Ok(());
    }
    let macro_name = item_macro
        .mac
        .path
        .segments
        .iter()
        .map(|seg| unraw_ident(&seg.ident))
        .collect::<Vec<_>>()
        .join("::");
    let line = item_macro.mac.path.segments.first().map_or(1, |s| s.ident.span().start().line);
    Err(format!(
        "unsupported item macro invocation `{macro_name}!` in `{}:{line}` could hide `pub trait` or `mod` declarations",
        file.display()
    ))
}

fn collect_sim_implemented_ports(
    sim_dir: &Path,
    expected_port_paths: &CfgPathCatalog,
) -> Result<BTreeSet<(String, String)>, String> {
    let mut implemented = BTreeSet::new();
    let mut active_stack = BTreeSet::new();
    for (target_idx, entry) in collect_crate_entry_files(sim_dir)?.into_iter().enumerate() {
        let target_ident = target_crate_ident("symbiote-sim", target_idx, entry.kind);
        collect_sim_impls_in_file(
            sim_dir,
            &target_ident,
            &entry.path,
            &[],
            true,
            None,
            &CfgExpr::True,
            expected_port_paths,
            &mut active_stack,
            &mut implemented,
        )?;
    }
    Ok(implemented)
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree traversal threads explicit file, module path, path-attr, parent scope, cfg, and cycle-guard state"
)]
fn collect_sim_impls_in_file(
    sim_dir: &Path,
    target_ident: &str,
    file: &Path,
    mod_path: &[String],
    is_root_or_path_attr: bool,
    parent_scope: Option<&ImportScope>,
    inherited_cfg: &CfgExpr,
    expected_port_paths: &CfgPathCatalog,
    active_stack: &mut BTreeSet<PathBuf>,
    implemented: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    let canonical = crate::canonical_or_original(file);
    if !active_stack.insert(canonical.clone()) {
        return Ok(());
    }
    let result = (|| {
        let parsed = read_and_parse_rust_file(file)?;
        let Some(file_cfg) = conjoin_attrs_cfg_strict(inherited_cfg, &parsed.attrs) else {
            return Ok(());
        };
        let file_dir = file.parent().unwrap_or(Path::new(""));
        let (path_attr_dir, submod_dir) =
            module_search_dirs_for_known_root(file, is_root_or_path_attr);
        let mut scope = ImportScope::from_items(
            target_ident,
            mod_path,
            parent_scope,
            false,
            &file_cfg,
            &parsed.items,
        )?;
        let mut include_cycle = BTreeSet::from([canonical.clone()]);
        let mut parsed_includes = BTreeMap::new();
        scope.absorb_included_items_with_cache(
            sim_dir,
            file,
            file_dir,
            &file_cfg,
            &parsed.items,
            false,
            &mut include_cycle,
            None,
            Some(&mut parsed_includes),
        )?;
        collect_sim_impls_in_items(
            sim_dir,
            target_ident,
            file,
            file_dir,
            &path_attr_dir,
            &submod_dir,
            mod_path,
            &file_cfg,
            &parsed.items,
            &scope,
            &parsed_includes,
            expected_port_paths,
            active_stack,
            implemented,
        )
    })();
    active_stack.remove(&canonical);
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree traversal threads explicit file/module directories, module path, cfg, scope, include cache, and cycle-guard state"
)]
fn collect_sim_impls_in_items(
    sim_dir: &Path,
    target_ident: &str,
    source_file: &Path,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    items: &[syn::Item],
    scope: &ImportScope,
    parsed_includes: &BTreeMap<PathBuf, syn::File>,
    expected_port_paths: &CfgPathCatalog,
    active_stack: &mut BTreeSet<PathBuf>,
    implemented: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg_strict(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        match item {
            syn::Item::Impl(item_impl) => {
                if let Some((trait_path, _)) = &item_impl.trait_ {
                    for (candidate, effective_cfg) in scope.resolve_path(trait_path, &item_cfg)? {
                        if let Some(entries) = expected_port_paths.get(&candidate) {
                            for (key, export_cfg) in entries {
                                if CfgExpr::and(effective_cfg.clone(), export_cfg.clone())
                                    .is_definitely_satisfiable()
                                {
                                    implemented.insert(key.clone());
                                }
                            }
                        }
                    }
                }
            }
            syn::Item::Mod(item_mod) => {
                collect_sim_impls_in_mod(
                    sim_dir,
                    target_ident,
                    source_file,
                    file_dir,
                    path_attr_dir,
                    submod_dir,
                    mod_path,
                    &item_cfg,
                    item_mod,
                    scope,
                    expected_port_paths,
                    active_stack,
                    implemented,
                )?;
            }
            syn::Item::Macro(item_macro) => {
                if let Ok(Some(inc_file)) = resolve_include_macro_file_strict(
                    &item_macro.mac,
                    file_dir,
                    sim_dir,
                    source_file,
                ) {
                    collect_sim_impls_in_included_file(
                        sim_dir,
                        target_ident,
                        &inc_file,
                        mod_path,
                        &item_cfg,
                        scope,
                        parsed_includes,
                        expected_port_paths,
                        active_stack,
                        implemented,
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-tree traversal threads explicit file/module directories, module path, cfg, scope, and cycle-guard state"
)]
fn collect_sim_impls_in_mod(
    sim_dir: &Path,
    target_ident: &str,
    source_file: &Path,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    mod_path: &[String],
    item_cfg: &CfgExpr,
    item_mod: &syn::ItemMod,
    scope: &ImportScope,
    expected_port_paths: &CfgPathCatalog,
    active_stack: &mut BTreeSet<PathBuf>,
    implemented: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    let mut child_mod_path = mod_path.to_vec();
    child_mod_path.push(unraw_ident(&item_mod.ident));
    if let Some((_, mod_items)) = &item_mod.content {
        for (inner_dir, branch_cfg) in
            resolve_inline_mod_dirs(item_mod, path_attr_dir, submod_dir, source_file, item_cfg)?
        {
            if !branch_cfg.is_definitely_satisfiable() {
                continue;
            }
            let mut child_scope = ImportScope::from_items(
                target_ident,
                &child_mod_path,
                Some(scope),
                false,
                &branch_cfg,
                mod_items,
            )?;
            let mut include_cycle = BTreeSet::new();
            let mut parsed_includes = BTreeMap::new();
            child_scope.absorb_included_items_with_cache(
                sim_dir,
                source_file,
                file_dir,
                &branch_cfg,
                mod_items,
                false,
                &mut include_cycle,
                None,
                Some(&mut parsed_includes),
            )?;
            collect_sim_impls_in_items(
                sim_dir,
                target_ident,
                source_file,
                file_dir,
                &inner_dir,
                &inner_dir,
                &child_mod_path,
                &branch_cfg,
                mod_items,
                &child_scope,
                &parsed_includes,
                expected_port_paths,
                active_stack,
                implemented,
            )?;
        }
    } else {
        for (mod_file, is_path_attr, branch_cfg) in resolve_out_of_line_mod_files_all(
            item_mod,
            path_attr_dir,
            submod_dir,
            source_file,
            item_cfg,
        )? {
            if !branch_cfg.is_definitely_satisfiable() {
                continue;
            }
            collect_sim_impls_in_file(
                sim_dir,
                target_ident,
                &mod_file,
                &child_mod_path,
                is_path_attr,
                Some(scope),
                &branch_cfg,
                expected_port_paths,
                active_stack,
                implemented,
            )?;
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "included-file traversal threads sim dir, include path, module path, cfg, scope, include cache, and cycle-guard state"
)]
fn collect_sim_impls_in_included_file(
    sim_dir: &Path,
    target_ident: &str,
    inc_file: &Path,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    scope: &ImportScope,
    parsed_includes: &BTreeMap<PathBuf, syn::File>,
    expected_port_paths: &CfgPathCatalog,
    active_stack: &mut BTreeSet<PathBuf>,
    implemented: &mut BTreeSet<(String, String)>,
) -> Result<(), String> {
    let canonical = crate::canonical_or_original(inc_file);
    if !active_stack.insert(canonical.clone()) {
        return Ok(());
    }
    let inc_result = (|| {
        let Some(parsed) = parsed_includes.get(&canonical) else {
            return Ok(());
        };
        let Some(inc_cfg) = conjoin_attrs_cfg_strict(inherited_cfg, &parsed.attrs) else {
            return Ok(());
        };
        let inc_dir = inc_file.parent().unwrap_or(Path::new(""));
        collect_sim_impls_in_items(
            sim_dir,
            target_ident,
            inc_file,
            inc_dir,
            inc_dir,
            inc_dir,
            mod_path,
            &inc_cfg,
            &parsed.items,
            scope,
            parsed_includes,
            expected_port_paths,
            active_stack,
            implemented,
        )
    })();
    active_stack.remove(&canonical);
    inc_result
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/port_parity.rs"]
mod proptests;
