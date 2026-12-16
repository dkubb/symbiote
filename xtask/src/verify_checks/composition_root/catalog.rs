//! Concrete port catalog, export collection, and associated-API classification.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::{ConcreteRealWorldPort, normalize_repo_rel_path};
use crate::verify_checks::cfg_resolver::{
    CfgExpr, conjoin_attrs_cfg, item_is_cfg_test, parse_cfg_attr_args,
    resolve_include_macro_file_strict, resolve_inline_mod_dirs, resolve_out_of_line_mod_files_all,
};
use crate::verify_checks::import_resolver::{CrateExportGraph, ImportScope};
use crate::verify_checks::port_parity::{CfgPathCatalog, insert_cfg_path_entry};
use crate::verify_checks::syn_helpers::{
    SynUseBinding, collect_item_use_bindings, item_attrs, module_search_dirs_for_known_root,
    unraw_ident,
};
use crate::verify_checks::workspace::{
    CrateTargetKind, collect_crate_entry_files, target_crate_ident,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::verify_checks) enum AssocCallKind {
    KnownConstructor,
    KnownNonConstructor,
    Unresolved,
}

pub(super) fn peel_type_parens_and_groups(mut ty: &syn::Type) -> &syn::Type {
    loop {
        match ty {
            syn::Type::Paren(tp) => ty = tp.elem.as_ref(),
            syn::Type::Group(tg) => ty = tg.elem.as_ref(),
            _ => return ty,
        }
    }
}

#[derive(Debug, Clone)]
pub(in crate::verify_checks) struct ConcretePortInfo {
    pub(super) port: ConcreteRealWorldPort,
    pub(super) constructors: BTreeSet<String>,
    pub(super) non_constructors: BTreeSet<String>,
    pub(super) trait_non_constructors: BTreeMap<Vec<String>, BTreeSet<String>>,
}

fn is_std_constructor_trait_path(path: &[String]) -> bool {
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    matches!(
        refs.as_slice(),
        ["core" | "std", "default", "Default"]
            | ["core" | "std", "convert", "From" | "TryFrom"]
            | ["core" | "std", "str", "FromStr"]
            | ["core" | "std", "prelude", .., "Default" | "From" | "TryFrom"]
    )
}

fn is_verified_std_non_constructor_trait_method(path: &[String], item_name: &str) -> bool {
    let refs: Vec<&str> = path.iter().map(String::as_str).collect();
    match refs.as_slice() {
        ["core" | "std", "cmp", "PartialEq"] | ["core" | "std", "prelude", .., "PartialEq"] => {
            matches!(item_name, "eq" | "ne")
        }
        ["core" | "std", "cmp", "PartialOrd"] | ["core" | "std", "prelude", .., "PartialOrd"] => {
            matches!(item_name, "partial_cmp" | "lt" | "le" | "gt" | "ge")
        }
        ["core" | "std", "cmp", "Ord"] | ["core" | "std", "prelude", .., "Ord"] => {
            matches!(item_name, "cmp" | "max" | "min" | "clamp")
        }
        ["core" | "std", "hash", "Hash"] => matches!(item_name, "hash" | "hash_slice"),
        ["core" | "std" | "alloc", "fmt", "Debug" | "Display"] => item_name == "fmt",
        ["core" | "std", "clone", "Clone"] | ["core" | "std", "prelude", .., "Clone"] => {
            matches!(item_name, "clone" | "clone_from")
        }
        ["core" | "std", "ops", "Drop"] | ["core" | "std", "prelude", .., "Drop"] => {
            item_name == "drop"
        }
        _ => false,
    }
}

fn is_prelude_constructor_trait_name(name: &str) -> bool {
    matches!(name, "Default" | "From" | "TryFrom")
}

fn is_verified_prelude_non_constructor_trait_method(name: &str, item_name: &str) -> bool {
    match name {
        "PartialEq" => matches!(item_name, "eq" | "ne"),
        "PartialOrd" => matches!(item_name, "partial_cmp" | "lt" | "le" | "gt" | "ge"),
        "Ord" => matches!(item_name, "cmp" | "max" | "min" | "clamp"),
        "Clone" => matches!(item_name, "clone" | "clone_from"),
        "Drop" => item_name == "drop",
        _ => false,
    }
}

impl ConcretePortInfo {
    pub(in crate::verify_checks) fn classify_assoc(&self, assoc_name: &str) -> AssocCallKind {
        if self.constructors.contains(assoc_name) {
            return AssocCallKind::KnownConstructor;
        }
        if self.non_constructors.contains(assoc_name) {
            return AssocCallKind::KnownNonConstructor;
        }
        AssocCallKind::Unresolved
    }

    fn is_verified_non_constructor_trait_method(&self, path: &[String], item_name: &str) -> bool {
        is_verified_std_non_constructor_trait_method(path, item_name)
            || self
                .trait_non_constructors
                .get(path)
                .is_some_and(|methods| methods.contains(item_name))
    }

    fn classify_qualified_trait_item(
        &self,
        raw_trait_segs: &[String],
        resolved_traits: &[Vec<String>],
        item_name: &str,
    ) -> AssocCallKind {
        if !resolved_traits.is_empty() {
            if resolved_traits.iter().any(|path| is_std_constructor_trait_path(path)) {
                return AssocCallKind::KnownConstructor;
            }
            if resolved_traits
                .iter()
                .all(|path| self.is_verified_non_constructor_trait_method(path, item_name))
            {
                return AssocCallKind::KnownNonConstructor;
            }
            return AssocCallKind::Unresolved;
        }
        if let [single] = raw_trait_segs {
            if is_prelude_constructor_trait_name(single) {
                return AssocCallKind::KnownConstructor;
            }
            if is_verified_prelude_non_constructor_trait_method(single, item_name) {
                return AssocCallKind::KnownNonConstructor;
            }
        }
        AssocCallKind::Unresolved
    }

    pub(super) fn is_constructing_assoc(&self, assoc_name: &str) -> bool {
        !matches!(self.classify_assoc(assoc_name), AssocCallKind::KnownNonConstructor)
    }

    pub(super) fn is_constructing_qualified_trait_item(
        &self,
        raw_trait_segs: &[String],
        resolved_traits: &[Vec<String>],
        item_name: &str,
    ) -> bool {
        !matches!(
            self.classify_qualified_trait_item(raw_trait_segs, resolved_traits, item_name),
            AssocCallKind::KnownNonConstructor
        )
    }
}

pub(super) struct ConcretePortCatalog {
    pub(super) port_by_key: BTreeMap<(String, String), ConcretePortInfo>,
    pub(super) public_paths: CfgPathCatalog,
    pub(super) internal_paths: CfgPathCatalog,
}

type FoundConcreteTargets = BTreeMap<(String, String), BTreeMap<Vec<String>, CfgExpr>>;

#[expect(
    clippy::too_many_arguments,
    reason = "export graph traversal threads repo root, package dir, file, module path, cfg, cycle guard, and concrete type targets"
)]
fn collect_concrete_port_exports_in_file(
    repo_root: &Path,
    pkg_dir: &Path,
    file: &Path,
    is_root_or_path_attr: bool,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    wanted_defs: &BTreeSet<(String, String)>,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    found_targets: &mut FoundConcreteTargets,
) -> Result<(), String> {
    let canonical = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if !active_stack.insert(canonical.clone()) {
        return Ok(());
    }
    let result = (|| {
        let content = fs::read_to_string(file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        let parsed = syn::parse_file(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", file.display()))?;
        let Some(file_cfg) = conjoin_attrs_cfg(inherited_cfg, &parsed.attrs) else {
            return Ok(());
        };
        let file_dir = file.parent().unwrap_or_else(|| Path::new(""));
        let (path_attr_dir, submod_dir) =
            module_search_dirs_for_known_root(file, is_root_or_path_attr);
        let rel_file = normalize_repo_rel_path(repo_root, file);
        collect_concrete_port_exports_in_items(
            repo_root,
            pkg_dir,
            file,
            &rel_file,
            file_dir,
            &path_attr_dir,
            &submod_dir,
            mod_path,
            &file_cfg,
            &parsed.items,
            wanted_defs,
            active_stack,
            reexports,
            found_targets,
        )
    })();
    active_stack.remove(&canonical);
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "export graph item traversal threads module path, dirs, cfg, cycle guard, and concrete type targets"
)]
fn collect_concrete_port_exports_in_items(
    repo_root: &Path,
    pkg_dir: &Path,
    source_file: &Path,
    rel_file: &str,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    items: &[syn::Item],
    wanted_defs: &BTreeSet<(String, String)>,
    active_stack: &mut BTreeSet<PathBuf>,
    reexports: &mut CrateExportGraph,
    found_targets: &mut FoundConcreteTargets,
) -> Result<(), String> {
    reexports.record_from_module_items(mod_path, items, inherited_cfg);
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        match item {
            syn::Item::Struct(syn::ItemStruct { ident, .. })
            | syn::Item::Enum(syn::ItemEnum { ident, .. }) => {
                let name = unraw_ident(ident);
                let key = (rel_file.to_owned(), name.clone());
                if wanted_defs.contains(&key) {
                    let mut target = mod_path.to_vec();
                    target.push(name);
                    found_targets
                        .entry(key)
                        .or_default()
                        .entry(target)
                        .and_modify(|prev| *prev = CfgExpr::or(prev.clone(), item_cfg.clone()))
                        .or_insert_with(|| item_cfg.clone());
                }
            }
            syn::Item::Mod(item_mod) => {
                let mut child_mod_path = mod_path.to_vec();
                child_mod_path.push(unraw_ident(&item_mod.ident));
                if let Some((_, mod_items)) = &item_mod.content {
                    for (inner_dir, branch_cfg) in resolve_inline_mod_dirs(
                        item_mod,
                        path_attr_dir,
                        submod_dir,
                        source_file,
                        &item_cfg,
                    )? {
                        collect_concrete_port_exports_in_items(
                            repo_root,
                            pkg_dir,
                            source_file,
                            rel_file,
                            file_dir,
                            &inner_dir,
                            &inner_dir,
                            &child_mod_path,
                            &branch_cfg,
                            mod_items,
                            wanted_defs,
                            active_stack,
                            reexports,
                            found_targets,
                        )?;
                    }
                } else {
                    for (mod_file, is_path_attr, branch_cfg) in resolve_out_of_line_mod_files_all(
                        item_mod,
                        path_attr_dir,
                        submod_dir,
                        source_file,
                        &item_cfg,
                    )? {
                        collect_concrete_port_exports_in_file(
                            repo_root,
                            pkg_dir,
                            &mod_file,
                            is_path_attr,
                            &child_mod_path,
                            &branch_cfg,
                            wanted_defs,
                            active_stack,
                            reexports,
                            found_targets,
                        )?;
                    }
                }
            }
            syn::Item::Macro(item_macro) => {
                if let Some(inc_file) = resolve_include_macro_file_strict(
                    &item_macro.mac,
                    file_dir,
                    pkg_dir,
                    source_file,
                )? {
                    collect_concrete_port_exports_in_file(
                        repo_root,
                        pkg_dir,
                        &inc_file,
                        true,
                        mod_path,
                        &item_cfg,
                        wanted_defs,
                        active_stack,
                        reexports,
                        found_targets,
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

pub(super) fn build_concrete_port_catalog(
    repo_root: &Path,
    all_packages: &[(String, PathBuf)],
    mut port_by_key: BTreeMap<(String, String), ConcretePortInfo>,
    ports_by_crate_name: &BTreeMap<&str, Vec<ConcreteRealWorldPort>>,
) -> Result<ConcretePortCatalog, String> {
    let mut public_paths = CfgPathCatalog::new();
    let mut internal_paths = CfgPathCatalog::new();
    for (pkg_name, pkg_dir) in all_packages {
        let Some(owned_ports) = ports_by_crate_name.get(pkg_name.as_str()) else {
            continue;
        };
        let crate_ident = pkg_name.replace('-', "_");
        let wanted_defs: BTreeSet<(String, String)> = owned_ports
            .iter()
            .map(|p| (p.defining_file.to_owned(), p.type_name.to_owned()))
            .collect();
        for (target_idx, entry) in collect_crate_entry_files(pkg_dir)?.into_iter().enumerate() {
            let mut reexports = CrateExportGraph::default();
            let mut found_targets = FoundConcreteTargets::new();
            let mut active_stack = BTreeSet::new();
            collect_concrete_port_exports_in_file(
                repo_root,
                pkg_dir,
                &entry.path,
                true,
                &[],
                &CfgExpr::True,
                &wanted_defs,
                &mut active_stack,
                &mut reexports,
                &mut found_targets,
            )?;
            let target_ident = target_crate_ident(pkg_name, target_idx, entry.kind);
            for port in owned_ports {
                let key = (crate_ident.clone(), port.type_name.to_owned());
                let def_key = (port.defining_file.to_owned(), port.type_name.to_owned());
                if let Some(rel_targets) = found_targets.get(&def_key) {
                    for (rel_target, target_cfg) in rel_targets {
                        if entry.kind == CrateTargetKind::Lib {
                            for (path, export_cfg) in
                                reexports.public_export_paths_for(&crate_ident, rel_target)?
                            {
                                let eff = CfgExpr::and(target_cfg.clone(), export_cfg);
                                insert_cfg_path_entry(&mut public_paths, path, key.clone(), eff);
                            }
                        }
                        for (path, internal_cfg) in
                            reexports.export_paths_for(&target_ident, rel_target, true)?
                        {
                            let eff = CfgExpr::and(target_cfg.clone(), internal_cfg);
                            insert_cfg_path_entry(&mut internal_paths, path, key.clone(), eff);
                        }
                    }
                    if entry.kind == CrateTargetKind::Lib
                        && let Some(info) = port_by_key.get_mut(&key)
                    {
                        let existing: Vec<(Vec<String>, BTreeSet<String>)> = info
                            .trait_non_constructors
                            .iter()
                            .filter(|(p, _)| {
                                p.first().map(String::as_str) == Some(crate_ident.as_str())
                            })
                            .map(|(p, m)| (p.clone(), m.clone()))
                            .collect();
                        for (trait_path, methods) in existing {
                            if trait_path.len() < 2 {
                                continue;
                            }
                            for (exported, _) in
                                reexports.public_export_paths_for(&crate_ident, &trait_path[1..])?
                            {
                                info.trait_non_constructors
                                    .entry(exported)
                                    .or_default()
                                    .extend(methods.iter().cloned());
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(ConcretePortCatalog { port_by_key, public_paths, internal_paths })
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-path discovery threads repo root, package dir, source file, module path, cfg, target file, cycle guard, and output set"
)]
fn collect_file_mod_paths_in_file(
    repo_root: &Path,
    pkg_dir: &Path,
    file: &Path,
    is_root_or_path_attr: bool,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    target_rel_file: &str,
    active_stack: &mut BTreeSet<PathBuf>,
    out_mod_paths: &mut BTreeSet<Vec<String>>,
) -> Result<(), String> {
    let canonical = fs::canonicalize(file).unwrap_or_else(|_| file.to_path_buf());
    if !active_stack.insert(canonical.clone()) {
        return Ok(());
    }
    let result = (|| {
        let content = fs::read_to_string(file)
            .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
        let parsed = syn::parse_file(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", file.display()))?;
        let Some(file_cfg) = conjoin_attrs_cfg(inherited_cfg, &parsed.attrs) else {
            return Ok(());
        };
        let rel_file = normalize_repo_rel_path(repo_root, file);
        if rel_file == target_rel_file {
            out_mod_paths.insert(mod_path.to_vec());
        }
        let file_dir = file.parent().unwrap_or_else(|| Path::new(""));
        let (path_attr_dir, submod_dir) =
            module_search_dirs_for_known_root(file, is_root_or_path_attr);
        collect_file_mod_paths_in_items(
            repo_root,
            pkg_dir,
            file,
            file_dir,
            &path_attr_dir,
            &submod_dir,
            mod_path,
            &file_cfg,
            &parsed.items,
            target_rel_file,
            active_stack,
            out_mod_paths,
        )
    })();
    active_stack.remove(&canonical);
    result
}

#[expect(
    clippy::too_many_arguments,
    reason = "module-path discovery threads repo root, package dir, source file dirs, module path, cfg, target file, cycle guard, and output set"
)]
fn collect_file_mod_paths_in_items(
    repo_root: &Path,
    pkg_dir: &Path,
    source_file: &Path,
    file_dir: &Path,
    path_attr_dir: &Path,
    submod_dir: &Path,
    mod_path: &[String],
    inherited_cfg: &CfgExpr,
    items: &[syn::Item],
    target_rel_file: &str,
    active_stack: &mut BTreeSet<PathBuf>,
    out_mod_paths: &mut BTreeSet<Vec<String>>,
) -> Result<(), String> {
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        match item {
            syn::Item::Mod(item_mod) => {
                let mut child_mod_path = mod_path.to_vec();
                child_mod_path.push(unraw_ident(&item_mod.ident));
                if let Some((_, mod_items)) = &item_mod.content {
                    for (inner_dir, branch_cfg) in resolve_inline_mod_dirs(
                        item_mod,
                        path_attr_dir,
                        submod_dir,
                        source_file,
                        &item_cfg,
                    )? {
                        collect_file_mod_paths_in_items(
                            repo_root,
                            pkg_dir,
                            source_file,
                            file_dir,
                            &inner_dir,
                            &inner_dir,
                            &child_mod_path,
                            &branch_cfg,
                            mod_items,
                            target_rel_file,
                            active_stack,
                            out_mod_paths,
                        )?;
                    }
                } else {
                    for (mod_file, is_path_attr, branch_cfg) in resolve_out_of_line_mod_files_all(
                        item_mod,
                        path_attr_dir,
                        submod_dir,
                        source_file,
                        &item_cfg,
                    )? {
                        collect_file_mod_paths_in_file(
                            repo_root,
                            pkg_dir,
                            &mod_file,
                            is_path_attr,
                            &child_mod_path,
                            &branch_cfg,
                            target_rel_file,
                            active_stack,
                            out_mod_paths,
                        )?;
                    }
                }
            }
            syn::Item::Macro(item_macro) => {
                if let Some(inc_file) = resolve_include_macro_file_strict(
                    &item_macro.mac,
                    file_dir,
                    pkg_dir,
                    source_file,
                )? {
                    collect_file_mod_paths_in_file(
                        repo_root,
                        pkg_dir,
                        &inc_file,
                        true,
                        mod_path,
                        &item_cfg,
                        target_rel_file,
                        active_stack,
                        out_mod_paths,
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn discover_defining_file_mod_paths(
    repo_root: &Path,
    entry: ConcreteRealWorldPort,
) -> Result<Vec<Vec<String>>, String> {
    let full_path = repo_root.join(entry.defining_file);
    let mut pkg_dir = None;
    let mut cur = full_path.parent();
    while let Some(dir) = cur {
        if dir.join("Cargo.toml").is_file() {
            pkg_dir = Some(dir.to_path_buf());
            break;
        }
        if dir == repo_root {
            break;
        }
        cur = dir.parent();
    }
    let Some(pkg_dir) = pkg_dir else {
        return Ok(vec![Vec::new()]);
    };
    let mut mod_paths = BTreeSet::new();
    let mut active_stack = BTreeSet::new();
    for root in collect_crate_entry_files(&pkg_dir)? {
        collect_file_mod_paths_in_file(
            repo_root,
            &pkg_dir,
            &root.path,
            true,
            &[],
            &CfgExpr::True,
            entry.defining_file,
            &mut active_stack,
            &mut mod_paths,
        )?;
    }
    if mod_paths.is_empty() { Ok(vec![Vec::new()]) } else { Ok(mod_paths.into_iter().collect()) }
}

pub(in crate::verify_checks) fn verify_concrete_port_definition_exists(
    repo_root: &Path,
    entry: ConcreteRealWorldPort,
) -> Result<ConcretePortInfo, String> {
    let full_path = repo_root.join(entry.defining_file);
    let content = fs::read_to_string(&full_path).map_err(|err| {
        format!(
            "concrete port `{}::{}` defining file `{}` unreadable: {err}",
            entry.crate_name, entry.type_name, entry.defining_file
        )
    })?;
    let parsed = syn::parse_file(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", full_path.display()))?;
    if !items_define_type(&parsed.items, entry.type_name) {
        return Err(format!(
            "stale `CONCRETE_REAL_WORLD_PORTS` entry: `{}` does not define `{}`",
            entry.defining_file, entry.type_name
        ));
    }
    let mut constructors = BTreeSet::new();
    let mut non_constructors = BTreeSet::new();
    let mut trait_non_constructors: BTreeMap<Vec<String>, BTreeSet<String>> = BTreeMap::new();
    let mut derives_default = false;
    let crate_ident = entry.crate_name.replace('-', "_");
    let base_mod_paths = discover_defining_file_mod_paths(repo_root, entry)?;
    for base_mod_path in &base_mod_paths {
        let self_aliases = SelfAliasTable::from_items(
            &parsed.items,
            base_mod_path,
            &crate_ident,
            entry.type_name,
            &CfgExpr::True,
        )?;
        let scope = ImportScope::from_items(
            &crate_ident,
            base_mod_path,
            None,
            false,
            &CfgExpr::True,
            &parsed.items,
        )?;
        collect_type_associated_api(
            &parsed.items,
            &crate_ident,
            base_mod_path,
            &scope,
            entry.type_name,
            &self_aliases,
            &CfgExpr::True,
            &mut constructors,
            &mut non_constructors,
            &mut trait_non_constructors,
            &mut derives_default,
        )?;
    }
    if derives_default {
        return Err(format!(
            "composition-root violation in `{}`: concrete real-world port `{}::{}` must not derive `Default` (enables non-root construction via `Default::default()` or `#[derive(Default)]`)",
            entry.defining_file, entry.crate_name, entry.type_name
        ));
    }
    for std_ctor in ["default", "from", "try_from", "from_str"] {
        if !non_constructors.contains(std_ctor) {
            constructors.insert(std_ctor.to_owned());
        }
    }
    Ok(ConcretePortInfo { port: entry, constructors, non_constructors, trait_non_constructors })
}

fn record_derived_trait_methods(
    trait_name: &str,
    constructors: &mut BTreeSet<String>,
    non_constructors: &mut BTreeSet<String>,
    derives_default: &mut bool,
) {
    match trait_name {
        "Default" => {
            *derives_default = true;
            constructors.insert("default".to_owned());
        }
        "PartialEq" => {
            for name in ["eq", "ne"] {
                non_constructors.insert(name.to_owned());
            }
        }
        "PartialOrd" => {
            for name in ["partial_cmp", "lt", "le", "gt", "ge"] {
                non_constructors.insert(name.to_owned());
            }
        }
        "Ord" => {
            for name in ["cmp", "max", "min", "clamp"] {
                non_constructors.insert(name.to_owned());
            }
        }
        "Hash" => {
            for name in ["hash", "hash_slice"] {
                non_constructors.insert(name.to_owned());
            }
        }
        "Debug" => {
            non_constructors.insert("fmt".to_owned());
        }
        "Clone" => {
            for name in ["clone", "clone_from"] {
                non_constructors.insert(name.to_owned());
            }
        }
        _ => {}
    }
}

fn collect_derived_trait_api_from_meta(
    meta: &syn::Meta,
    inherited_cfg: &CfgExpr,
    constructors: &mut BTreeSet<String>,
    non_constructors: &mut BTreeSet<String>,
    derives_default: &mut bool,
) {
    let segs: Vec<String> =
        meta.path().segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
    let seg_refs: Vec<&str> = segs.iter().map(String::as_str).collect();
    let syn::Meta::List(list) = meta else {
        return;
    };
    if matches!(seg_refs.as_slice(), ["derive"] | ["core" | "std", "derive"]) {
        let parser = syn::punctuated::Punctuated::<syn::Path, syn::Token![,]>::parse_terminated;
        if let Ok(paths) = syn::parse::Parser::parse2(parser, list.tokens.clone()) {
            for path in paths {
                if let Some(last) = path.segments.last() {
                    record_derived_trait_methods(
                        &unraw_ident(&last.ident),
                        constructors,
                        non_constructors,
                        derives_default,
                    );
                }
            }
        }
        return;
    }
    if matches!(seg_refs.as_slice(), ["cfg_attr"] | ["core" | "std", "cfg_attr"])
        && let Some((pred, metas)) = parse_cfg_attr_args(list.tokens.clone())
    {
        let combined = CfgExpr::and(inherited_cfg.clone(), pred);
        if combined.is_possibly_satisfiable() {
            for nested in &metas {
                collect_derived_trait_api_from_meta(
                    nested,
                    &combined,
                    constructors,
                    non_constructors,
                    derives_default,
                );
            }
        }
    }
}

#[derive(Debug, Default)]
struct SelfAliasTable {
    crate_ident: String,
    alias_paths: BTreeSet<Vec<String>>,
    mod_uses: BTreeMap<Vec<String>, Vec<SynUseBinding>>,
}

impl SelfAliasTable {
    fn normalize_rel_path(
        &self,
        mod_path: &[String],
        segs: &[String],
        leading_colon: bool,
    ) -> Option<Vec<String>> {
        let first = segs.first().map(String::as_str)?;
        if leading_colon {
            if first == self.crate_ident {
                return Some(segs[1..].to_vec());
            }
            return Some(segs.to_vec());
        }
        match first {
            "self" => {
                let mut out = mod_path.to_vec();
                out.extend(segs[1..].iter().cloned());
                Some(out)
            }
            "super" => {
                let super_count = segs.iter().take_while(|seg| seg.as_str() == "super").count();
                if super_count > mod_path.len() {
                    return None;
                }
                let mut out = mod_path[..mod_path.len() - super_count].to_vec();
                out.extend(segs[super_count..].iter().cloned());
                Some(out)
            }
            "crate" => Some(segs[1..].to_vec()),
            _ if first == self.crate_ident => Some(segs[1..].to_vec()),
            _ => {
                let mut out = mod_path.to_vec();
                out.extend(segs.iter().cloned());
                Some(out)
            }
        }
    }

    fn resolve_path_candidates(&self, mod_path: &[String], path: &syn::Path) -> Vec<Vec<String>> {
        let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        if segs.is_empty() {
            return Vec::new();
        }
        let leading_colon = path.leading_colon.is_some();
        let mut out = Vec::new();
        if let Some(direct) = self.normalize_rel_path(mod_path, &segs, leading_colon) {
            out.push(direct);
        }
        if leading_colon {
            return out;
        }
        if let Some((first, tail)) = segs.split_first()
            && let Some(bindings) = self.mod_uses.get(mod_path)
        {
            for binding in bindings {
                if binding.path.is_empty() {
                    continue;
                }
                match &binding.local_name {
                    Some(local) if local == first => {
                        let mut expanded = binding.path.clone();
                        expanded.extend(tail.iter().cloned());
                        if let Some(norm) =
                            self.normalize_rel_path(mod_path, &expanded, binding.leading_colon)
                            && !out.contains(&norm)
                        {
                            out.push(norm);
                        }
                    }
                    None => {
                        let mut expanded = binding.path.clone();
                        expanded.extend(segs.iter().cloned());
                        if let Some(norm) =
                            self.normalize_rel_path(mod_path, &expanded, binding.leading_colon)
                            && !out.contains(&norm)
                        {
                            out.push(norm);
                        }
                    }
                    _ => {}
                }
            }
        }
        out
    }

    fn collect_decl_items<'a>(
        items: &'a [syn::Item],
        mod_path: &[String],
        inherited_cfg: &CfgExpr,
        mod_uses: &mut BTreeMap<Vec<String>, Vec<SynUseBinding>>,
        all_types: &mut Vec<(Vec<String>, String, &'a syn::Type)>,
    ) {
        for item in items {
            let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
                continue;
            };
            match item {
                syn::Item::Type(t) => {
                    all_types.push((mod_path.to_vec(), unraw_ident(&t.ident), t.ty.as_ref()));
                }
                syn::Item::Use(_) => {
                    let bindings = collect_item_use_bindings(std::iter::once(item));
                    mod_uses.entry(mod_path.to_vec()).or_default().extend(bindings);
                }
                syn::Item::Mod(m) => {
                    if let Some((_, mod_items)) = &m.content {
                        let mut child_mod_path = mod_path.to_vec();
                        child_mod_path.push(unraw_ident(&m.ident));
                        Self::collect_decl_items(
                            mod_items,
                            &child_mod_path,
                            &item_cfg,
                            mod_uses,
                            all_types,
                        );
                    }
                }
                _ => {}
            }
        }
    }

    fn from_items(
        items: &[syn::Item],
        base_mod_path: &[String],
        crate_ident: &str,
        type_name: &str,
        inherited_cfg: &CfgExpr,
    ) -> Result<Self, String> {
        let mut table = Self { crate_ident: crate_ident.to_owned(), ..Self::default() };
        let mut all_types = Vec::new();
        Self::collect_decl_items(
            items,
            base_mod_path,
            inherited_cfg,
            &mut table.mod_uses,
            &mut all_types,
        );
        if all_types.is_empty() {
            return Ok(table);
        }
        let max_iters = (all_types.len() + 2).max(8);
        let mut converged = false;
        for _ in 0..max_iters {
            let mut changed = false;
            for (mod_path, alias_name, rhs_ty) in &all_types {
                let mut full_alias = mod_path.clone();
                full_alias.push(alias_name.clone());
                if !table.alias_paths.contains(&full_alias)
                    && type_mentions_self_or_name(rhs_ty, mod_path, type_name, &table)
                {
                    table.alias_paths.insert(full_alias);
                    changed = true;
                }
            }
            if !changed {
                converged = true;
                break;
            }
        }
        if !converged {
            return Err(format!(
                "incomplete return-type alias resolution: fixpoint did not converge within {max_iters} iterations"
            ));
        }
        Ok(table)
    }
}

struct TypeMentionsSelfOrName<'a> {
    mod_path: &'a [String],
    type_name: &'a str,
    self_aliases: &'a SelfAliasTable,
    found: bool,
}

impl<'ast> syn::visit::Visit<'ast> for TypeMentionsSelfOrName<'_> {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        if self.found {
            return;
        }
        if let Some(last) = path.segments.last() {
            let ident = unraw_ident(&last.ident);
            if ident == "Self" || ident == self.type_name {
                self.found = true;
                return;
            }
        }
        for candidate in self.self_aliases.resolve_path_candidates(self.mod_path, path) {
            if self.self_aliases.alias_paths.contains(&candidate)
                || candidate.last().map(String::as_str) == Some(self.type_name)
            {
                self.found = true;
                return;
            }
        }
        syn::visit::visit_path(self, path);
    }
}

fn type_mentions_self_or_name(
    ty: &syn::Type,
    mod_path: &[String],
    type_name: &str,
    self_aliases: &SelfAliasTable,
) -> bool {
    let mut visitor = TypeMentionsSelfOrName { mod_path, type_name, self_aliases, found: false };
    syn::visit::Visit::visit_type(&mut visitor, ty);
    visitor.found
}

fn impl_targets_type_name(
    self_ty: &syn::Type,
    mod_path: &[String],
    type_name: &str,
    self_aliases: &SelfAliasTable,
) -> bool {
    match peel_type_parens_and_groups(self_ty) {
        syn::Type::Path(tp) if tp.qself.is_none() => {
            if tp.path.segments.last().is_some_and(|seg| unraw_ident(&seg.ident) == type_name) {
                return true;
            }
            self_aliases
                .resolve_path_candidates(mod_path, &tp.path)
                .into_iter()
                .any(|cand| self_aliases.alias_paths.contains(&cand))
        }
        _ => false,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "impl associated-API collector threads module path, scope, target type, alias table, cfg, constructor/non-constructor sets, and trait method map"
)]
fn collect_impl_associated_api(
    item_impl: &syn::ItemImpl,
    mod_path: &[String],
    scope: &ImportScope,
    type_name: &str,
    self_aliases: &SelfAliasTable,
    item_cfg: &CfgExpr,
    constructors: &mut BTreeSet<String>,
    non_constructors: &mut BTreeSet<String>,
    trait_non_constructors: &mut BTreeMap<Vec<String>, BTreeSet<String>>,
) -> Result<(), String> {
    let resolved_trait_paths: Vec<Vec<String>> = if let Some((trait_path, _)) = &item_impl.trait_ {
        scope.resolve_path(trait_path, item_cfg)?.into_iter().map(|(p, _)| p).collect()
    } else {
        Vec::new()
    };
    for impl_item in &item_impl.items {
        match impl_item {
            syn::ImplItem::Fn(method) if conjoin_attrs_cfg(item_cfg, &method.attrs).is_some() => {
                let name = unraw_ident(&method.sig.ident);
                let has_receiver =
                    method.sig.inputs.iter().any(|arg| matches!(arg, syn::FnArg::Receiver(_)));
                let returns_self = match &method.sig.output {
                    syn::ReturnType::Default => false,
                    syn::ReturnType::Type(_, ret_ty) => {
                        type_mentions_self_or_name(ret_ty, mod_path, type_name, self_aliases)
                    }
                };
                if !has_receiver && returns_self {
                    constructors.insert(name);
                } else {
                    for tp in &resolved_trait_paths {
                        trait_non_constructors.entry(tp.clone()).or_default().insert(name.clone());
                    }
                    non_constructors.insert(name);
                }
            }
            syn::ImplItem::Const(c) if conjoin_attrs_cfg(item_cfg, &c.attrs).is_some() => {
                let name = unraw_ident(&c.ident);
                if type_mentions_self_or_name(&c.ty, mod_path, type_name, self_aliases) {
                    constructors.insert(name);
                } else {
                    for tp in &resolved_trait_paths {
                        trait_non_constructors.entry(tp.clone()).or_default().insert(name.clone());
                    }
                    non_constructors.insert(name);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "recursive AST pass threads crate ident, module path, scope, target type, alias table, cfg, constructor/non-constructor sets, trait methods, and Default-derive flag"
)]
fn collect_type_associated_api(
    items: &[syn::Item],
    crate_ident: &str,
    mod_path: &[String],
    scope: &ImportScope,
    type_name: &str,
    self_aliases: &SelfAliasTable,
    inherited_cfg: &CfgExpr,
    constructors: &mut BTreeSet<String>,
    non_constructors: &mut BTreeSet<String>,
    trait_non_constructors: &mut BTreeMap<Vec<String>, BTreeSet<String>>,
    derives_default: &mut bool,
) -> Result<(), String> {
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        match item {
            syn::Item::Struct(s) if unraw_ident(&s.ident) == type_name => {
                for attr in &s.attrs {
                    collect_derived_trait_api_from_meta(
                        &attr.meta,
                        &item_cfg,
                        constructors,
                        non_constructors,
                        derives_default,
                    );
                }
            }
            syn::Item::Enum(e) if unraw_ident(&e.ident) == type_name => {
                for attr in &e.attrs {
                    collect_derived_trait_api_from_meta(
                        &attr.meta,
                        &item_cfg,
                        constructors,
                        non_constructors,
                        derives_default,
                    );
                }
            }
            syn::Item::Impl(item_impl)
                if impl_targets_type_name(
                    &item_impl.self_ty,
                    mod_path,
                    type_name,
                    self_aliases,
                ) =>
            {
                collect_impl_associated_api(
                    item_impl,
                    mod_path,
                    scope,
                    type_name,
                    self_aliases,
                    &item_cfg,
                    constructors,
                    non_constructors,
                    trait_non_constructors,
                )?;
            }
            syn::Item::Mod(m) => {
                if let Some((_, mod_items)) = &m.content {
                    let mut child_mod_path = mod_path.to_vec();
                    child_mod_path.push(unraw_ident(&m.ident));
                    let child_scope = ImportScope::from_items(
                        crate_ident,
                        &child_mod_path,
                        Some(scope),
                        false,
                        &item_cfg,
                        mod_items,
                    )?;
                    collect_type_associated_api(
                        mod_items,
                        crate_ident,
                        &child_mod_path,
                        &child_scope,
                        type_name,
                        self_aliases,
                        &item_cfg,
                        constructors,
                        non_constructors,
                        trait_non_constructors,
                        derives_default,
                    )?;
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn items_define_type(items: &[syn::Item], type_name: &str) -> bool {
    for item in items {
        if item_is_cfg_test(item) {
            continue;
        }
        match item {
            syn::Item::Struct(s) if unraw_ident(&s.ident) == type_name => return true,
            syn::Item::Enum(e) if unraw_ident(&e.ident) == type_name => return true,
            syn::Item::Mod(m) => {
                if let Some((_, mod_items)) = &m.content
                    && items_define_type(mod_items, type_name)
                {
                    return true;
                }
            }
            _ => {}
        }
    }
    false
}
