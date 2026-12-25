//! Crate re-export graph and cfg-aware `ImportScope` path resolver shared by
//! port-parity and composition-root checks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use super::cfg_resolver::{CfgExpr, conjoin_attrs_cfg, resolve_include_macro_file_strict};
use super::syn_helpers::{
    SynUseBinding, collect_item_use_bindings, item_attrs, read_and_parse_rust_file, unraw_ident,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExportBinding {
    Local(Vec<String>),
    Opaque,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExportEntry {
    binding: ExportBinding,
    cfg: CfgExpr,
}

#[derive(Debug, Clone)]
struct LocalDefEntry {
    canonical: Vec<String>,
    is_pub_mod: bool,
    cfg: CfgExpr,
}

#[derive(Debug, Clone)]
struct ExplicitUseEntry {
    local_name: String,
    raw_path: Vec<String>,
    leading_colon: bool,
    is_pub: bool,
    cfg: CfgExpr,
}

#[derive(Debug, Clone)]
struct GlobUseEntry {
    raw_path: Vec<String>,
    leading_colon: bool,
    is_pub: bool,
    cfg: CfgExpr,
}

#[derive(Debug, Default)]
struct CrateModuleExportInfo {
    local_defs: BTreeMap<String, Vec<LocalDefEntry>>,
    private_aliases: BTreeMap<String, Vec<(Vec<String>, CfgExpr)>>,
    explicit_uses: Vec<ExplicitUseEntry>,
    glob_uses: Vec<GlobUseEntry>,
}

type ModuleExportMap = BTreeMap<Vec<String>, BTreeMap<String, Vec<ExportEntry>>>;
type CfgPathList = Vec<(Vec<String>, CfgExpr)>;

fn merge_export_entry(entries: &mut Vec<ExportEntry>, binding: ExportBinding, cfg: CfgExpr) {
    if !cfg.is_possibly_satisfiable() {
        return;
    }
    if let Some(existing) = entries.iter_mut().find(|e| e.binding == binding) {
        existing.cfg = CfgExpr::or(existing.cfg.clone(), cfg);
        return;
    }
    entries.push(ExportEntry { binding, cfg });
}

fn merge_glob_export_entry(
    entries: &mut Vec<ExportEntry>,
    binding: ExportBinding,
    mut cfg: CfgExpr,
) {
    if !cfg.is_possibly_satisfiable() {
        return;
    }
    let mut ambiguous_cfg = CfgExpr::False;
    for existing in entries.iter_mut() {
        if existing.binding == binding {
            continue;
        }
        let overlap = CfgExpr::and(existing.cfg.clone(), cfg.clone());
        if overlap.is_possibly_satisfiable() {
            let not_overlap = overlap.clone().negate();
            existing.cfg = CfgExpr::and(existing.cfg.clone(), not_overlap.clone());
            cfg = CfgExpr::and(cfg, not_overlap);
            ambiguous_cfg = CfgExpr::or(ambiguous_cfg, overlap);
        }
    }
    entries.retain(|e| e.cfg.is_possibly_satisfiable());
    merge_export_entry(entries, binding, cfg);
    merge_export_entry(entries, ExportBinding::Opaque, ambiguous_cfg);
}

fn covered_export_cfg(entries: &[ExportEntry]) -> CfgExpr {
    entries.iter().fold(CfgExpr::False, |acc, e| CfgExpr::or(acc, e.cfg.clone()))
}

#[derive(Debug, Default)]
pub(super) struct CrateExportGraph {
    modules: BTreeMap<Vec<String>, CrateModuleExportInfo>,
}

impl CrateExportGraph {
    pub(super) fn record_from_module_items(
        &mut self,
        mod_path: &[String],
        items: &[syn::Item],
        inherited_cfg: &CfgExpr,
    ) {
        let entry = self.modules.entry(mod_path.to_vec()).or_default();
        for item in items {
            let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
                continue;
            };
            if let syn::Item::Type(item_type) = item
                && let syn::Type::Path(tp) = item_type.ty.as_ref()
                && tp.qself.is_none()
            {
                let raw_path: Vec<String> =
                    tp.path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
                let is_pub = matches!(item_type.vis, syn::Visibility::Public(_));
                entry.explicit_uses.push(ExplicitUseEntry {
                    local_name: unraw_ident(&item_type.ident),
                    raw_path,
                    leading_colon: tp.path.leading_colon.is_some(),
                    is_pub,
                    cfg: item_cfg.clone(),
                });
                continue;
            }
            let (local_ident, is_pub_mod) = match item {
                syn::Item::Trait(i) => (Some(&i.ident), false),
                syn::Item::TraitAlias(i) => (Some(&i.ident), false),
                syn::Item::Struct(i) => (Some(&i.ident), false),
                syn::Item::Enum(i) => (Some(&i.ident), false),
                syn::Item::Union(i) => (Some(&i.ident), false),
                syn::Item::Type(i) => (Some(&i.ident), false),
                syn::Item::Mod(i) => (Some(&i.ident), matches!(i.vis, syn::Visibility::Public(_))),
                _ => (None, false),
            };
            if let Some(ident) = local_ident {
                let name = unraw_ident(ident);
                let mut full = mod_path.to_vec();
                full.push(name.clone());
                let slot = entry.local_defs.entry(name).or_default();
                if let Some(existing) = slot.iter_mut().find(|d| d.is_pub_mod == is_pub_mod) {
                    existing.cfg = CfgExpr::or(existing.cfg.clone(), item_cfg.clone());
                } else {
                    slot.push(LocalDefEntry { canonical: full, is_pub_mod, cfg: item_cfg.clone() });
                }
            }
            let is_pub_item = match item {
                syn::Item::Use(u) => matches!(u.vis, syn::Visibility::Public(_)),
                syn::Item::ExternCrate(e) => matches!(e.vis, syn::Visibility::Public(_)),
                _ => false,
            };
            for binding in collect_item_use_bindings(std::iter::once(item)) {
                if binding.path.is_empty() {
                    continue;
                }
                if let Some(local) = binding.local_name {
                    if !is_pub_item && !binding.leading_colon {
                        let slot = entry.private_aliases.entry(local.clone()).or_default();
                        if let Some((_, prev_cfg)) =
                            slot.iter_mut().find(|(p, _)| *p == binding.path)
                        {
                            *prev_cfg = CfgExpr::or(prev_cfg.clone(), item_cfg.clone());
                        } else {
                            slot.push((binding.path.clone(), item_cfg.clone()));
                        }
                    }
                    entry.explicit_uses.push(ExplicitUseEntry {
                        local_name: local,
                        raw_path: binding.path,
                        leading_colon: binding.leading_colon,
                        is_pub: is_pub_item,
                        cfg: item_cfg.clone(),
                    });
                } else if let Some(existing) = entry.glob_uses.iter_mut().find(|g| {
                    g.raw_path == binding.path
                        && g.leading_colon == binding.leading_colon
                        && g.is_pub == is_pub_item
                }) {
                    existing.cfg = CfgExpr::or(existing.cfg.clone(), item_cfg.clone());
                } else {
                    entry.glob_uses.push(GlobUseEntry {
                        raw_path: binding.path,
                        leading_colon: binding.leading_colon,
                        is_pub: is_pub_item,
                        cfg: item_cfg.clone(),
                    });
                }
            }
        }
    }

    fn normalize_single_path(
        mod_path: &[String],
        expanded: &[String],
        mod_info: &CrateModuleExportInfo,
    ) -> Option<Vec<String>> {
        let first = expanded[0].as_str();
        match first {
            "crate" => Some(expanded[1..].to_vec()),
            "self" => {
                let mut out = mod_path.to_vec();
                out.extend(expanded[1..].iter().cloned());
                Some(out)
            }
            "super" => {
                let super_count = expanded.iter().take_while(|seg| seg.as_str() == "super").count();
                if super_count > mod_path.len() {
                    return None;
                }
                let mut out = mod_path[..mod_path.len() - super_count].to_vec();
                out.extend(expanded[super_count..].iter().cloned());
                Some(out)
            }
            _ if mod_path.is_empty() => Some(expanded.to_vec()),
            _ if mod_info.local_defs.contains_key(first) => {
                let mut out = mod_path.to_vec();
                out.extend(expanded.iter().cloned());
                Some(out)
            }
            _ => None,
        }
    }

    fn normalize_use_path_cfg(
        mod_path: &[String],
        raw: &[String],
        leading_colon: bool,
        use_cfg: &CfgExpr,
        mod_info: &CrateModuleExportInfo,
    ) -> Result<(CfgPathList, CfgExpr), String> {
        const MAX_PRIVATE_ALIAS_STEPS: usize = 8;
        if leading_colon {
            return Ok((Vec::new(), use_cfg.clone()));
        }
        let mut work = vec![(raw.to_vec(), use_cfg.clone())];
        let mut converged = false;
        for _ in 0..MAX_PRIVATE_ALIAS_STEPS {
            let mut next_work: Vec<(Vec<String>, CfgExpr)> = Vec::new();
            let mut step_changed = false;
            for (path, cur_cfg) in &work {
                let first = &path[0];
                let Some(reps) = mod_info.private_aliases.get(first) else {
                    push_unique_resolved(&mut next_work, path.clone(), cur_cfg.clone())?;
                    continue;
                };
                let mut covered = CfgExpr::False;
                for (rep, rep_cfg) in reps {
                    if rep.first() == Some(first) {
                        continue;
                    }
                    let combined = CfgExpr::and(cur_cfg.clone(), rep_cfg.clone());
                    if combined.is_possibly_satisfiable() {
                        let mut next = rep.clone();
                        next.extend(path.iter().skip(1).cloned());
                        push_unique_resolved(&mut next_work, next, combined)?;
                        covered = CfgExpr::or(covered, rep_cfg.clone());
                        step_changed = true;
                    }
                }
                let rem = CfgExpr::and(cur_cfg.clone(), covered.negate());
                if rem.is_possibly_satisfiable() {
                    push_unique_resolved(&mut next_work, path.clone(), rem)?;
                }
            }
            work = next_work;
            if !step_changed {
                converged = true;
                break;
            }
        }
        if !converged {
            return Err(format!(
                "incomplete reexport resolution: private alias expansion exceeded iteration limit ({MAX_PRIVATE_ALIAS_STEPS})"
            ));
        }
        let mut normalized = Vec::new();
        let mut unnormalized_cfg = CfgExpr::False;
        for (expanded, cfg) in work {
            if let Some(norm) = Self::normalize_single_path(mod_path, &expanded, mod_info) {
                push_unique_resolved_unbounded(&mut normalized, norm, cfg);
            } else {
                unnormalized_cfg = CfgExpr::or(unnormalized_cfg, cfg);
            }
        }
        Ok((normalized, unnormalized_cfg))
    }

    fn resolve_in_crate_cfg(
        explicit_exports: &ModuleExportMap,
        glob_exports: &ModuleExportMap,
        path: &[String],
        query_cfg: &CfgExpr,
    ) -> Result<(Vec<ExportEntry>, CfgExpr), String> {
        let mut states: Vec<(Vec<String>, CfgExpr)> = vec![(Vec::new(), query_cfg.clone())];
        let mut opaque_cfg = CfgExpr::False;
        let mut unresolved_cfg = CfgExpr::False;

        for seg in path {
            let mut next_states: Vec<(Vec<String>, CfgExpr)> = Vec::new();
            for (cur_mod, cur_cfg) in states {
                let mut covered = CfgExpr::False;
                if let Some(entries) = explicit_exports.get(&cur_mod).and_then(|m| m.get(seg)) {
                    for entry in entries {
                        let combined = CfgExpr::and(cur_cfg.clone(), entry.cfg.clone());
                        if !combined.is_possibly_satisfiable() {
                            continue;
                        }
                        match &entry.binding {
                            ExportBinding::Local(dest) => {
                                push_unique_resolved(&mut next_states, dest.clone(), combined)?;
                            }
                            ExportBinding::Opaque => {
                                opaque_cfg = CfgExpr::or(opaque_cfg, combined);
                            }
                        }
                        covered = CfgExpr::or(covered, entry.cfg.clone());
                    }
                }
                let after_explicit = CfgExpr::and(cur_cfg.clone(), covered.clone().negate());
                if after_explicit.is_possibly_satisfiable()
                    && let Some(entries) = glob_exports.get(&cur_mod).and_then(|m| m.get(seg))
                {
                    for entry in entries {
                        let combined = CfgExpr::and(after_explicit.clone(), entry.cfg.clone());
                        if !combined.is_possibly_satisfiable() {
                            continue;
                        }
                        match &entry.binding {
                            ExportBinding::Local(dest) => {
                                push_unique_resolved(&mut next_states, dest.clone(), combined)?;
                            }
                            ExportBinding::Opaque => {
                                opaque_cfg = CfgExpr::or(opaque_cfg, combined);
                            }
                        }
                        covered = CfgExpr::or(covered, entry.cfg.clone());
                    }
                }
                let rem = CfgExpr::and(cur_cfg, covered.negate());
                if rem.is_possibly_satisfiable() {
                    unresolved_cfg = CfgExpr::or(unresolved_cfg, rem);
                }
            }
            states = next_states;
            if states.is_empty() {
                break;
            }
        }

        let mut out = Vec::new();
        for (dest, cfg) in states {
            merge_export_entry(&mut out, ExportBinding::Local(dest), cfg);
        }
        merge_export_entry(&mut out, ExportBinding::Opaque, opaque_cfg);
        Ok((out, unresolved_cfg))
    }

    fn seed_local_explicit_exports(&self) -> ModuleExportMap {
        let mut explicit_exports: ModuleExportMap = BTreeMap::new();
        for (mod_path, info) in &self.modules {
            let entry = explicit_exports.entry(mod_path.clone()).or_default();
            for (name, defs) in &info.local_defs {
                let slot = entry.entry(name.clone()).or_default();
                for def in defs {
                    merge_export_entry(
                        slot,
                        ExportBinding::Local(def.canonical.clone()),
                        def.cfg.clone(),
                    );
                }
            }
        }
        explicit_exports
    }

    fn compute_next_explicit_exports(
        &self,
        prev_explicit: &ModuleExportMap,
        prev_glob: &ModuleExportMap,
        include_private: bool,
    ) -> Result<ModuleExportMap, String> {
        let mut next_explicit = self.seed_local_explicit_exports();
        for (mod_path, info) in &self.modules {
            let exp_map = next_explicit.entry(mod_path.clone()).or_default();
            for use_entry in &info.explicit_uses {
                if !include_private && !use_entry.is_pub {
                    continue;
                }
                let (norm_paths, unnorm_cfg) = Self::normalize_use_path_cfg(
                    mod_path,
                    &use_entry.raw_path,
                    use_entry.leading_colon,
                    &use_entry.cfg,
                    info,
                )?;
                let slot = exp_map.entry(use_entry.local_name.clone()).or_default();
                merge_export_entry(slot, ExportBinding::Opaque, unnorm_cfg);
                for (p, p_cfg) in norm_paths {
                    let (resolved, unresolved_cfg) =
                        Self::resolve_in_crate_cfg(prev_explicit, prev_glob, &p, &p_cfg)?;
                    for res in resolved {
                        merge_export_entry(slot, res.binding, res.cfg);
                    }
                    merge_export_entry(slot, ExportBinding::Opaque, unresolved_cfg);
                }
            }
        }
        Ok(next_explicit)
    }

    fn compute_next_glob_exports(
        &self,
        explicit_exports: &ModuleExportMap,
        prev_glob: &ModuleExportMap,
        include_private: bool,
    ) -> Result<ModuleExportMap, String> {
        let mut next_glob: ModuleExportMap = BTreeMap::new();
        for (mod_path, info) in &self.modules {
            let g_map = next_glob.entry(mod_path.clone()).or_default();
            for glob_entry in &info.glob_uses {
                if !include_private && !glob_entry.is_pub {
                    continue;
                }
                let (norm_paths, _) = Self::normalize_use_path_cfg(
                    mod_path,
                    &glob_entry.raw_path,
                    glob_entry.leading_colon,
                    &glob_entry.cfg,
                    info,
                )?;
                for (local_path, path_cfg) in norm_paths {
                    let (targets, _) = Self::resolve_in_crate_cfg(
                        explicit_exports,
                        prev_glob,
                        &local_path,
                        &path_cfg,
                    )?;
                    for target in targets {
                        let ExportBinding::Local(target_mod) = target.binding else {
                            continue;
                        };
                        let mut target_items: BTreeMap<String, Vec<ExportEntry>> = BTreeMap::new();
                        if let Some(t_exp) = explicit_exports.get(&target_mod) {
                            for (name, entries) in t_exp {
                                let slot = target_items.entry(name.clone()).or_default();
                                for entry in entries {
                                    merge_export_entry(
                                        slot,
                                        entry.binding.clone(),
                                        entry.cfg.clone(),
                                    );
                                }
                            }
                        }
                        if let Some(t_globs) = prev_glob.get(&target_mod) {
                            for (name, entries) in t_globs {
                                let exp_cov = target_items
                                    .get(name)
                                    .map_or(CfgExpr::False, |v| covered_export_cfg(v));
                                let not_exp = exp_cov.negate();
                                let slot = target_items.entry(name.clone()).or_default();
                                for entry in entries {
                                    let eff = CfgExpr::and(entry.cfg.clone(), not_exp.clone());
                                    merge_export_entry(slot, entry.binding.clone(), eff);
                                }
                            }
                        }
                        for (name, entries) in target_items {
                            let local_exp_cov = explicit_exports
                                .get(mod_path)
                                .and_then(|exp| exp.get(&name))
                                .map_or(CfgExpr::False, |v| covered_export_cfg(v));
                            let not_local_exp = local_exp_cov.negate();
                            let slot = g_map.entry(name).or_default();
                            for entry in entries {
                                let eff = CfgExpr::and(
                                    CfgExpr::and(target.cfg.clone(), entry.cfg),
                                    not_local_exp.clone(),
                                );
                                merge_glob_export_entry(slot, entry.binding, eff);
                            }
                        }
                    }
                }
            }
        }
        Ok(next_glob)
    }

    fn resolve_reexports(
        &self,
        include_private: bool,
    ) -> Result<(ModuleExportMap, ModuleExportMap), String> {
        let mut explicit_exports = self.seed_local_explicit_exports();
        let mut glob_exports: ModuleExportMap =
            self.modules.keys().map(|m| (m.clone(), BTreeMap::new())).collect();

        let max_iters = (self.modules.len() * 2 + 4).max(16);
        let mut converged = false;
        for _ in 0..max_iters {
            let next_explicit = self.compute_next_explicit_exports(
                &explicit_exports,
                &glob_exports,
                include_private,
            )?;
            let next_glob =
                self.compute_next_glob_exports(&next_explicit, &glob_exports, include_private)?;
            if next_explicit == explicit_exports && next_glob == glob_exports {
                converged = true;
                break;
            }
            explicit_exports = next_explicit;
            glob_exports = next_glob;
        }
        if !converged {
            return Err(format!(
                "incomplete reexport resolution: fixpoint did not converge within {max_iters} iterations"
            ));
        }
        Ok((explicit_exports, glob_exports))
    }

    pub(super) fn public_export_paths_for(
        &self,
        crate_ident: &str,
        rel_target: &[String],
    ) -> Result<Vec<(Vec<String>, CfgExpr)>, String> {
        self.export_paths_for(crate_ident, rel_target, false)
    }

    fn pub_edge_cfg(info: &CrateModuleExportInfo, name: &str) -> CfgExpr {
        let mut out = CfgExpr::False;
        for u in &info.explicit_uses {
            if u.is_pub && u.local_name == name {
                out = CfgExpr::or(out, u.cfg.clone());
            }
        }
        if let Some(defs) = info.local_defs.get(name) {
            for def in defs {
                if def.is_pub_mod {
                    out = CfgExpr::or(out, def.cfg.clone());
                }
            }
        }
        out
    }

    pub(super) fn resolve_export_table(
        &self,
        crate_ident: &str,
        include_private: bool,
    ) -> Result<ResolvedExportTable, String> {
        const MAX_EXPORT_PATH_DEPTH: usize = 8;
        let (explicit_exports, glob_exports) = self.resolve_reexports(include_private)?;
        let mut results_by_dest: BTreeMap<Vec<String>, BTreeMap<Vec<String>, CfgExpr>> =
            BTreeMap::new();
        let mut queue: Vec<(Vec<String>, Vec<String>, CfgExpr)> =
            vec![(Vec::new(), Vec::new(), CfgExpr::True)];
        let mut visited: BTreeMap<(Vec<String>, Vec<String>), CfgExpr> = BTreeMap::new();

        while let Some((public_prefix, mod_path, path_cfg)) = queue.pop() {
            let visit_key = (public_prefix.clone(), mod_path.clone());
            let active_cfg = if let Some(prev_cfg) = visited.get(&visit_key) {
                let delta = CfgExpr::and(path_cfg.clone(), prev_cfg.clone().negate());
                if !delta.is_possibly_satisfiable() {
                    continue;
                }
                visited.insert(visit_key, CfgExpr::or(prev_cfg.clone(), delta.clone()));
                delta
            } else {
                visited.insert(visit_key, path_cfg.clone());
                path_cfg
            };
            let Some(mod_info) = self.modules.get(&mod_path) else {
                continue;
            };
            let mut effective: BTreeMap<String, Vec<(ExportBinding, CfgExpr, CfgExpr)>> =
                BTreeMap::new();
            let e_map = &explicit_exports[&mod_path];
            for (name, entries) in e_map {
                let traverse_cfg = if include_private {
                    CfgExpr::True
                } else {
                    Self::pub_edge_cfg(mod_info, name)
                };
                let slot = effective.entry(name.clone()).or_default();
                for entry in entries {
                    let edge_cfg = CfgExpr::and(active_cfg.clone(), entry.cfg.clone());
                    if edge_cfg.is_possibly_satisfiable() {
                        slot.push((entry.binding.clone(), edge_cfg, traverse_cfg.clone()));
                    }
                }
            }
            for (name, entries) in &glob_exports[&mod_path] {
                let exp_cov = e_map.get(name).map_or(CfgExpr::False, |v| covered_export_cfg(v));
                let not_exp = exp_cov.negate();
                let slot = effective.entry(name.clone()).or_default();
                for entry in entries {
                    let edge_cfg = CfgExpr::and(
                        CfgExpr::and(active_cfg.clone(), entry.cfg.clone()),
                        not_exp.clone(),
                    );
                    if edge_cfg.is_possibly_satisfiable() {
                        slot.push((entry.binding.clone(), edge_cfg, CfgExpr::True));
                    }
                }
            }
            for (name, edges) in effective {
                for (binding, edge_cfg, traverse_cfg) in edges {
                    let ExportBinding::Local(dest) = binding else {
                        continue;
                    };
                    let mut full = Vec::with_capacity(2 + public_prefix.len());
                    full.push(crate_ident.to_owned());
                    full.extend(public_prefix.iter().cloned());
                    full.push(name.clone());
                    results_by_dest
                        .entry(dest.clone())
                        .or_default()
                        .entry(full)
                        .and_modify(|prev| *prev = CfgExpr::or(prev.clone(), edge_cfg.clone()))
                        .or_insert_with(|| edge_cfg.clone());
                    let next_cfg = CfgExpr::and(edge_cfg, traverse_cfg);
                    if next_cfg.is_possibly_satisfiable() && self.modules.contains_key(&dest) {
                        if public_prefix.len() >= MAX_EXPORT_PATH_DEPTH {
                            return Err(format!(
                                "incomplete export-path resolution: module path depth exceeded safety limit ({MAX_EXPORT_PATH_DEPTH})"
                            ));
                        }
                        let mut next_prefix = public_prefix.clone();
                        next_prefix.push(name.clone());
                        queue.push((next_prefix, dest, next_cfg));
                    }
                }
            }
        }
        Ok(ResolvedExportTable {
            crate_ident: crate_ident.to_owned(),
            include_private,
            by_dest: results_by_dest,
        })
    }

    pub(super) fn export_paths_for(
        &self,
        crate_ident: &str,
        rel_target: &[String],
        include_private: bool,
    ) -> Result<Vec<(Vec<String>, CfgExpr)>, String> {
        Ok(self.resolve_export_table(crate_ident, include_private)?.paths_for(rel_target))
    }
}

pub(super) struct ResolvedExportTable {
    crate_ident: String,
    include_private: bool,
    by_dest: BTreeMap<Vec<String>, BTreeMap<Vec<String>, CfgExpr>>,
}

impl ResolvedExportTable {
    pub(super) fn paths_for(&self, rel_target: &[String]) -> Vec<(Vec<String>, CfgExpr)> {
        let mut results = self.by_dest.get(rel_target).cloned().unwrap_or_default();
        if self.include_private {
            let mut canonical = Vec::with_capacity(1 + rel_target.len());
            canonical.push(self.crate_ident.clone());
            canonical.extend(rel_target.iter().cloned());
            results.entry(canonical).or_insert(CfgExpr::True);
        }
        results.into_iter().collect()
    }
}

pub(super) fn format_mod_path(pkg_name: &str, mod_path: &[String]) -> String {
    if mod_path.is_empty() {
        pkg_name.to_owned()
    } else {
        format!("{pkg_name}::{}", mod_path.join("::"))
    }
}

const MAX_IMPORT_CANDIDATES: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ImportTarget {
    pub(super) path: Vec<String>,
    pub(super) absolute: bool,
    pub(super) cfg: CfgExpr,
}

pub(super) fn push_unique_resolved_bounded(
    out: &mut Vec<(Vec<String>, CfgExpr)>,
    path: Vec<String>,
    cfg: CfgExpr,
    limit: usize,
) -> Result<(), String> {
    if path.is_empty() || !cfg.is_possibly_satisfiable() {
        return Ok(());
    }
    if let Some((_, existing_cfg)) = out.iter_mut().find(|(p, _)| *p == path) {
        *existing_cfg = CfgExpr::or(existing_cfg.clone(), cfg);
        return Ok(());
    }
    if out.len() >= limit {
        return Err(format!(
            "incomplete import resolution: candidate count exceeded safety limit ({limit})"
        ));
    }
    out.push((path, cfg));
    Ok(())
}

fn push_unique_resolved_unbounded(
    out: &mut Vec<(Vec<String>, CfgExpr)>,
    path: Vec<String>,
    cfg: CfgExpr,
) {
    if let Some((_, existing_cfg)) = out.iter_mut().find(|(p, _)| *p == path) {
        *existing_cfg = CfgExpr::or(existing_cfg.clone(), cfg);
    } else {
        out.push((path, cfg));
    }
}

fn push_unique_resolved(
    out: &mut Vec<(Vec<String>, CfgExpr)>,
    path: Vec<String>,
    cfg: CfgExpr,
) -> Result<(), String> {
    push_unique_resolved_bounded(out, path, cfg, MAX_IMPORT_CANDIDATES)
}

fn push_unique_target_unbounded(out: &mut Vec<ImportTarget>, cand: ImportTarget) {
    if let Some(existing) =
        out.iter_mut().find(|t| t.path == cand.path && t.absolute == cand.absolute)
    {
        existing.cfg = CfgExpr::or(existing.cfg.clone(), cand.cfg);
    } else {
        out.push(cand);
    }
}

pub(super) fn push_unique_target_bounded(
    out: &mut Vec<ImportTarget>,
    cand: ImportTarget,
    limit: usize,
) -> Result<(), String> {
    if cand.path.is_empty() || !cand.cfg.is_possibly_satisfiable() {
        return Ok(());
    }
    if let Some(existing) =
        out.iter_mut().find(|t| t.path == cand.path && t.absolute == cand.absolute)
    {
        existing.cfg = CfgExpr::or(existing.cfg.clone(), cand.cfg);
        return Ok(());
    }
    if out.len() >= limit {
        return Err(format!(
            "incomplete import resolution: target count exceeded safety limit ({limit})"
        ));
    }
    out.push(cand);
    Ok(())
}

fn push_unique_target(out: &mut Vec<ImportTarget>, cand: ImportTarget) -> Result<(), String> {
    push_unique_target_bounded(out, cand, MAX_IMPORT_CANDIDATES)
}

fn restrict_targets_by_not_cfg(targets: &mut Vec<ImportTarget>, shadow_cfg: &CfgExpr) {
    let not_shadow = shadow_cfg.clone().negate();
    let mut kept = Vec::with_capacity(targets.len());
    for mut target in targets.drain(..) {
        target.cfg = CfgExpr::and(target.cfg, not_shadow.clone());
        if target.cfg.is_possibly_satisfiable() {
            kept.push(target);
        }
    }
    *targets = kept;
}

#[derive(Debug, Clone)]
pub(super) struct ImportScope {
    crate_ident: String,
    mod_path: Vec<String>,
    parent: Option<Box<Self>>,
    enclosing_module: Option<Box<Self>>,
    aliases: BTreeMap<String, Vec<ImportTarget>>,
    local_defs: BTreeMap<String, Vec<ImportTarget>>,
    super_glob_aliases: BTreeMap<String, Vec<ImportTarget>>,
    globs: Vec<ImportTarget>,
}

impl ImportScope {
    pub(super) fn from_items(
        crate_ident: &str,
        mod_path: &[String],
        parent: Option<&Self>,
        inherit_all_from_parent: bool,
        inherited_cfg: &CfgExpr,
        items: &[syn::Item],
    ) -> Result<Self, String> {
        let mut scope = if inherit_all_from_parent && let Some(parent_scope) = parent {
            let mut cloned = parent_scope.clone();
            if cloned.enclosing_module.is_none() {
                cloned.enclosing_module = Some(Box::new(parent_scope.clone()));
            }
            cloned
        } else {
            let mod_parent =
                parent.map(|p| p.enclosing_module.clone().unwrap_or_else(|| Box::new(p.clone())));
            Self {
                crate_ident: crate_ident.to_owned(),
                mod_path: mod_path.to_vec(),
                parent: mod_parent,
                enclosing_module: None,
                aliases: BTreeMap::new(),
                local_defs: BTreeMap::new(),
                super_glob_aliases: BTreeMap::new(),
                globs: Vec::new(),
            }
        };
        scope.collect_items(inherited_cfg, items, inherit_all_from_parent)?;
        scope.resolve_chained_aliases()?;
        Ok(scope)
    }

    fn shadow_inherited_name(&mut self, name: &str, shadow_cfg: &CfgExpr) {
        if let Some(entries) = self.aliases.get_mut(name) {
            restrict_targets_by_not_cfg(entries, shadow_cfg);
        }
        if let Some(entries) = self.local_defs.get_mut(name) {
            restrict_targets_by_not_cfg(entries, shadow_cfg);
        }
        if let Some(entries) = self.super_glob_aliases.get_mut(name) {
            restrict_targets_by_not_cfg(entries, shadow_cfg);
        }
    }

    fn inherit_glob_from_scope(
        &mut self,
        source_scope: &Self,
        item_cfg: &CfgExpr,
    ) -> Result<(), String> {
        for map in
            [&source_scope.aliases, &source_scope.local_defs, &source_scope.super_glob_aliases]
        {
            for (k, targets) in map {
                let slot = self.super_glob_aliases.entry(k.clone()).or_default();
                for target in targets {
                    let combined = CfgExpr::and(target.cfg.clone(), item_cfg.clone());
                    push_unique_target(
                        slot,
                        ImportTarget {
                            path: target.path.clone(),
                            absolute: target.absolute,
                            cfg: combined,
                        },
                    )?;
                }
            }
        }
        for g in &source_scope.globs {
            let combined = CfgExpr::and(g.cfg.clone(), item_cfg.clone());
            push_unique_target(
                &mut self.globs,
                ImportTarget { path: g.path.clone(), absolute: g.absolute, cfg: combined },
            )?;
        }
        Ok(())
    }

    fn inherit_super_glob_from(
        &mut self,
        ancestor_levels: usize,
        item_cfg: &CfgExpr,
    ) -> Result<(), String> {
        let mut ancestor = self.parent.as_deref();
        for _ in 1..ancestor_levels {
            ancestor = ancestor.and_then(|s| s.parent.as_deref());
        }
        let Some(ancestor_scope) = ancestor.cloned() else {
            return Ok(());
        };
        self.inherit_glob_from_scope(&ancestor_scope, item_cfg)
    }

    fn collect_items(
        &mut self,
        inherited_cfg: &CfgExpr,
        items: &[syn::Item],
        shadow_inherited: bool,
    ) -> Result<(), String> {
        let mut item_use_entries: Vec<(SynUseBinding, CfgExpr)> = Vec::new();
        for item in items {
            let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
                continue;
            };
            let local_ident = match item {
                syn::Item::Trait(i) => Some(&i.ident),
                syn::Item::TraitAlias(i) => Some(&i.ident),
                syn::Item::Struct(i) => Some(&i.ident),
                syn::Item::Enum(i) => Some(&i.ident),
                syn::Item::Union(i) => Some(&i.ident),
                syn::Item::Mod(i) => Some(&i.ident),
                syn::Item::Type(i) => Some(&i.ident),
                _ => None,
            };
            if let Some(ident) = local_ident {
                let name = unraw_ident(ident);
                if shadow_inherited {
                    self.shadow_inherited_name(&name, &item_cfg);
                }
                let path = if shadow_inherited {
                    vec!["<block-local>".to_owned(), name.clone()]
                } else {
                    let mut p = Vec::with_capacity(2 + self.mod_path.len());
                    p.push(self.crate_ident.clone());
                    p.extend(self.mod_path.iter().cloned());
                    p.push(name.clone());
                    p
                };
                let target = ImportTarget { path, absolute: true, cfg: item_cfg.clone() };
                push_unique_target_unbounded(self.local_defs.entry(name).or_default(), target);
            }
            for binding in collect_item_use_bindings(std::iter::once(item)) {
                item_use_entries.push((binding, item_cfg.clone()));
            }
        }

        for (binding, item_cfg) in &item_use_entries {
            let expanded = {
                let parent = self.parent.as_deref();
                let enclosing_mod = self.enclosing_module.as_deref();
                Self::expand_binding_prefixes(
                    &self.crate_ident,
                    parent,
                    enclosing_mod,
                    binding,
                    item_cfg,
                )?
            };
            match &binding.local_name {
                Some(local) => {
                    if !expanded.is_empty() {
                        if shadow_inherited {
                            self.shadow_inherited_name(local, item_cfg);
                        }
                        let slot = self.aliases.entry(local.clone()).or_default();
                        for target in expanded {
                            push_unique_target(slot, target)?;
                        }
                    }
                }
                None => {
                    if !binding.leading_colon
                        && !binding.path.is_empty()
                        && binding.path.iter().all(|seg| seg == "super")
                    {
                        self.inherit_super_glob_from(binding.path.len(), item_cfg)?;
                    } else if !binding.leading_colon
                        && binding.path.len() == 1
                        && binding.path[0] == "self"
                    {
                        if let Some(mod_scope) = self.enclosing_module.clone() {
                            self.inherit_glob_from_scope(&mod_scope, item_cfg)?;
                        }
                    } else {
                        for prefix in expanded {
                            push_unique_target(&mut self.globs, prefix)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "recursive include absorption threads package, source paths, cfg, shadowing mode, cycle guard, and alias collector"
    )]
    pub(super) fn absorb_included_items(
        &mut self,
        pkg_dir: &Path,
        source_file: &Path,
        file_dir: &Path,
        inherited_cfg: &CfgExpr,
        items: &[syn::Item],
        shadow_inherited: bool,
        active_includes: &mut BTreeSet<PathBuf>,
        extra_type_aliases: Option<&mut Vec<(String, syn::Path, CfgExpr)>>,
    ) -> Result<(), String> {
        self.absorb_included_items_with_cache(
            pkg_dir,
            source_file,
            file_dir,
            inherited_cfg,
            items,
            shadow_inherited,
            active_includes,
            extra_type_aliases,
            None,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "recursive include absorption threads package, source paths, cfg, shadowing mode, cycle guard, alias collector, and optional AST cache"
    )]
    pub(super) fn absorb_included_items_with_cache(
        &mut self,
        pkg_dir: &Path,
        source_file: &Path,
        file_dir: &Path,
        inherited_cfg: &CfgExpr,
        items: &[syn::Item],
        shadow_inherited: bool,
        active_includes: &mut BTreeSet<PathBuf>,
        mut extra_type_aliases: Option<&mut Vec<(String, syn::Path, CfgExpr)>>,
        mut parsed_cache: Option<&mut BTreeMap<PathBuf, syn::File>>,
    ) -> Result<(), String> {
        let mut absorbed_any = false;
        for item in items {
            let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
                continue;
            };
            let syn::Item::Macro(item_macro) = item else {
                continue;
            };
            let Some(inc_file) =
                resolve_include_macro_file_strict(&item_macro.mac, file_dir, pkg_dir, source_file)?
            else {
                continue;
            };
            let canonical = crate::canonical_or_original(&inc_file);
            if !active_includes.insert(canonical.clone()) {
                continue;
            }
            let step_result = (|| {
                let parsed = read_and_parse_rust_file(&inc_file)?;
                let Some(inc_cfg) = conjoin_attrs_cfg(&item_cfg, &parsed.attrs) else {
                    return Ok(());
                };
                self.collect_items(&inc_cfg, &parsed.items, shadow_inherited)?;
                if let Some(aliases_out) = extra_type_aliases.as_deref_mut() {
                    collect_type_alias_paths(&parsed.items, &inc_cfg, aliases_out);
                }
                if let Some(cache) = parsed_cache.as_deref_mut() {
                    cache.insert(canonical.clone(), parsed.clone());
                }
                absorbed_any = true;
                let inc_dir = inc_file.parent().unwrap_or(Path::new(""));
                self.absorb_included_items_with_cache(
                    pkg_dir,
                    &inc_file,
                    inc_dir,
                    &inc_cfg,
                    &parsed.items,
                    shadow_inherited,
                    active_includes,
                    extra_type_aliases.as_deref_mut(),
                    parsed_cache.as_deref_mut(),
                )
            })();
            active_includes.remove(&canonical);
            step_result?;
        }
        if absorbed_any {
            self.resolve_chained_aliases()?;
        }
        Ok(())
    }

    fn apply_replacements(
        target: &ImportTarget,
        skip_prefix: usize,
        disallowed_first: &str,
        replacements: &[ImportTarget],
        covered_cfg: &mut CfgExpr,
        out: &mut Vec<ImportTarget>,
    ) -> Result<(), String> {
        for replacement in replacements {
            if replacement.path.first().map(String::as_str) == Some(disallowed_first) {
                continue;
            }
            let combined_cfg = CfgExpr::and(target.cfg.clone(), replacement.cfg.clone());
            if combined_cfg.is_possibly_satisfiable() {
                let mut rebuilt = replacement.path.clone();
                rebuilt.extend(target.path.iter().skip(skip_prefix).cloned());
                push_unique_target(
                    out,
                    ImportTarget {
                        path: rebuilt,
                        absolute: replacement.absolute,
                        cfg: combined_cfg,
                    },
                )?;
                *covered_cfg = CfgExpr::or(covered_cfg.clone(), replacement.cfg.clone());
            }
        }
        Ok(())
    }

    fn expand_alias_target(
        target: &ImportTarget,
        snapshot: &BTreeMap<String, Vec<ImportTarget>>,
        local_defs: &BTreeMap<String, Vec<ImportTarget>>,
        super_glob_aliases: &BTreeMap<String, Vec<ImportTarget>>,
        globs_snapshot: &[ImportTarget],
        is_glob_entry: bool,
        out: &mut Vec<ImportTarget>,
    ) -> Result<(), String> {
        if target.absolute {
            return push_unique_target(out, target.clone());
        }
        let first = &target.path[0];
        if first == "self" {
            let second = &target.path[1];
            let mut covered = CfgExpr::False;
            if let Some(locals) = local_defs.get(second) {
                Self::apply_replacements(target, 2, "self", locals, &mut covered, out)?;
            }
            if let Some(replacements) = snapshot.get(second) {
                Self::apply_replacements(target, 2, "self", replacements, &mut covered, out)?;
            }
            let after_explicit = CfgExpr::and(target.cfg.clone(), covered.clone().negate());
            if after_explicit.is_possibly_satisfiable()
                && let Some(replacements) = super_glob_aliases.get(second)
            {
                let rem_target = ImportTarget {
                    path: target.path.clone(),
                    absolute: target.absolute,
                    cfg: after_explicit,
                };
                Self::apply_replacements(&rem_target, 2, "self", replacements, &mut covered, out)?;
            }
            let remainder = CfgExpr::and(target.cfg.clone(), covered.negate());
            if remainder.is_possibly_satisfiable() {
                let tail = &target.path[1..];
                for glob in globs_snapshot {
                    if glob.path[0] == "self" {
                        continue;
                    }
                    if is_glob_entry && glob.path.windows(tail.len()).any(|w| w == tail) {
                        continue;
                    }
                    let combined = CfgExpr::and(remainder.clone(), glob.cfg.clone());
                    if combined.is_possibly_satisfiable() {
                        let mut rebuilt = glob.path.clone();
                        rebuilt.extend(tail.iter().cloned());
                        push_unique_target(
                            out,
                            ImportTarget { path: rebuilt, absolute: glob.absolute, cfg: combined },
                        )?;
                    }
                }
                push_unique_target(
                    out,
                    ImportTarget {
                        path: target.path.clone(),
                        absolute: target.absolute,
                        cfg: remainder,
                    },
                )?;
            }
            return Ok(());
        }
        let mut covered = CfgExpr::False;
        if let Some(replacements) = snapshot.get(first) {
            Self::apply_replacements(target, 1, first, replacements, &mut covered, out)?;
        }
        if let Some(locals) = local_defs.get(first) {
            Self::apply_replacements(target, 1, first, locals, &mut covered, out)?;
        }
        let remainder = CfgExpr::and(target.cfg.clone(), covered.negate());
        if remainder.is_possibly_satisfiable() {
            push_unique_target(
                out,
                ImportTarget {
                    path: target.path.clone(),
                    absolute: target.absolute,
                    cfg: remainder,
                },
            )?;
        }
        Ok(())
    }

    pub(super) fn resolve_chained_aliases(&mut self) -> Result<(), String> {
        // Resolve chained module aliases (e.g. `use symbiote_runtime as rt; use rt::ClockPort;`).
        const MAX_CHAINED_ALIAS_ITERS: usize = 8;
        let mut converged = false;
        for _ in 0..MAX_CHAINED_ALIAS_ITERS {
            let snapshot = self.aliases.clone();
            let globs_snapshot = self.globs.clone();
            let mut changed = false;
            for targets in self.aliases.values_mut() {
                let mut rebuilt_all = Vec::new();
                for target in targets.iter() {
                    Self::expand_alias_target(
                        target,
                        &snapshot,
                        &self.local_defs,
                        &self.super_glob_aliases,
                        &globs_snapshot,
                        false,
                        &mut rebuilt_all,
                    )?;
                }
                if *targets != rebuilt_all {
                    *targets = rebuilt_all;
                    changed = true;
                }
            }
            let mut rebuilt_globs = Vec::new();
            for glob in &self.globs {
                Self::expand_alias_target(
                    glob,
                    &snapshot,
                    &self.local_defs,
                    &self.super_glob_aliases,
                    &globs_snapshot,
                    true,
                    &mut rebuilt_globs,
                )?;
            }
            if self.globs != rebuilt_globs {
                self.globs = rebuilt_globs;
                changed = true;
            }
            if !changed {
                converged = true;
                break;
            }
        }
        if !converged {
            return Err(format!(
                "incomplete import resolution: chained alias fixpoint did not converge within {MAX_CHAINED_ALIAS_ITERS} iterations"
            ));
        }
        Ok(())
    }

    fn expand_binding_prefixes(
        crate_ident: &str,
        parent: Option<&Self>,
        enclosing_module: Option<&Self>,
        binding: &SynUseBinding,
        item_cfg: &CfgExpr,
    ) -> Result<Vec<ImportTarget>, String> {
        if binding.path.is_empty() {
            return Ok(Vec::new());
        }
        if binding.leading_colon {
            return Ok(vec![ImportTarget {
                path: binding.path.clone(),
                absolute: true,
                cfg: item_cfg.clone(),
            }]);
        }
        let segs: Vec<&str> = binding.path.iter().map(String::as_str).collect();
        match segs.as_slice() {
            ["crate", rest @ ..] => {
                let mut out = Vec::with_capacity(1 + rest.len());
                out.push(crate_ident.to_owned());
                out.extend(rest.iter().map(|s| (*s).to_owned()));
                Ok(vec![ImportTarget { path: out, absolute: true, cfg: item_cfg.clone() }])
            }
            ["self", rest @ ..] => {
                if rest.is_empty() {
                    Ok(Vec::new())
                } else if let Some(mod_scope) = enclosing_module {
                    let tail: Vec<String> = rest.iter().map(|s| (*s).to_owned()).collect();
                    Ok(mod_scope
                        .resolve_segments_in_scope(&tail, item_cfg, false)?
                        .into_iter()
                        .map(|(path, cfg)| ImportTarget { path, absolute: true, cfg })
                        .collect())
                } else {
                    Ok(vec![ImportTarget {
                        path: binding.path.clone(),
                        absolute: false,
                        cfg: item_cfg.clone(),
                    }])
                }
            }
            ["super", rest @ ..] => {
                if let Some(parent_scope) = parent {
                    let tail: Vec<String> = rest.iter().map(|s| (*s).to_owned()).collect();
                    return Ok(parent_scope
                        .resolve_segments(&tail, item_cfg)?
                        .into_iter()
                        .map(|(path, cfg)| ImportTarget { path, absolute: true, cfg })
                        .collect());
                }
                if rest.is_empty() {
                    Ok(Vec::new())
                } else {
                    Ok(vec![ImportTarget {
                        path: rest.iter().map(|s| (*s).to_owned()).collect(),
                        absolute: false,
                        cfg: item_cfg.clone(),
                    }])
                }
            }
            _ => Ok(vec![ImportTarget {
                path: binding.path.clone(),
                absolute: false,
                cfg: item_cfg.clone(),
            }]),
        }
    }

    pub(super) fn resolve_segments(
        &self,
        segs: &[String],
        query_cfg: &CfgExpr,
    ) -> Result<Vec<(Vec<String>, CfgExpr)>, String> {
        self.resolve_segments_in_scope(segs, query_cfg, true)
    }

    fn resolve_segments_in_scope(
        &self,
        segs: &[String],
        query_cfg: &CfgExpr,
        allow_extern_root: bool,
    ) -> Result<Vec<(Vec<String>, CfgExpr)>, String> {
        if !query_cfg.is_possibly_satisfiable() {
            return Ok(Vec::new());
        }
        let Some((first, tail)) = segs.split_first() else {
            return Ok(Vec::new());
        };
        if first == "crate" {
            let mut out = Vec::with_capacity(segs.len());
            out.push(self.crate_ident.clone());
            out.extend(tail.iter().cloned());
            return Ok(vec![(out, query_cfg.clone())]);
        }
        if first == "self" {
            let target_scope = self.enclosing_module.as_deref().unwrap_or(self);
            return target_scope.resolve_segments_in_scope(tail, query_cfg, false);
        }
        if first == "super" {
            if let Some(parent_scope) = &self.parent {
                return parent_scope.resolve_segments(tail, query_cfg);
            }
            return Ok(if tail.is_empty() {
                Vec::new()
            } else {
                vec![(tail.to_vec(), query_cfg.clone())]
            });
        }
        let mut candidates = Vec::new();
        let mut explicit_covered = CfgExpr::False;
        if let Some(alias_targets) = self.aliases.get(first) {
            for target in alias_targets {
                let combined = CfgExpr::and(query_cfg.clone(), target.cfg.clone());
                if combined.is_possibly_satisfiable() {
                    let mut rebuilt = target.path.clone();
                    rebuilt.extend(tail.iter().cloned());
                    push_unique_resolved_unbounded(&mut candidates, rebuilt, combined);
                    explicit_covered = CfgExpr::or(explicit_covered, target.cfg.clone());
                }
            }
        }
        if let Some(local_targets) = self.local_defs.get(first) {
            for target in local_targets {
                let combined = CfgExpr::and(query_cfg.clone(), target.cfg.clone());
                if combined.is_possibly_satisfiable() {
                    let mut rebuilt = target.path.clone();
                    rebuilt.extend(tail.iter().cloned());
                    push_unique_resolved(&mut candidates, rebuilt, combined)?;
                    explicit_covered = CfgExpr::or(explicit_covered, target.cfg.clone());
                }
            }
        }
        let after_explicit = CfgExpr::and(query_cfg.clone(), explicit_covered.negate());
        if !after_explicit.is_possibly_satisfiable() {
            return Ok(candidates);
        }
        let mut super_covered = CfgExpr::False;
        if let Some(super_targets) = self.super_glob_aliases.get(first) {
            for target in super_targets {
                let combined = CfgExpr::and(after_explicit.clone(), target.cfg.clone());
                if combined.is_possibly_satisfiable() {
                    let mut rebuilt = target.path.clone();
                    rebuilt.extend(tail.iter().cloned());
                    push_unique_resolved(&mut candidates, rebuilt, combined)?;
                    super_covered = CfgExpr::or(super_covered, target.cfg.clone());
                }
            }
        }
        let after_super = CfgExpr::and(after_explicit, super_covered.negate());
        if !after_super.is_possibly_satisfiable() {
            return Ok(candidates);
        }
        if allow_extern_root && segs.len() >= 2 {
            push_unique_resolved(&mut candidates, segs.to_vec(), after_super.clone())?;
        }
        for glob in &self.globs {
            let combined = CfgExpr::and(after_super.clone(), glob.cfg.clone());
            if combined.is_possibly_satisfiable() {
                let mut candidate = glob.path.clone();
                candidate.extend(segs.iter().cloned());
                push_unique_resolved(&mut candidates, candidate, combined)?;
            }
        }
        Ok(candidates)
    }

    pub(super) fn resolve_path(
        &self,
        path: &syn::Path,
        query_cfg: &CfgExpr,
    ) -> Result<Vec<(Vec<String>, CfgExpr)>, String> {
        if !query_cfg.is_possibly_satisfiable() {
            return Ok(Vec::new());
        }
        let segs: Vec<String> = path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        if path.leading_colon.is_some() {
            return Ok(vec![(segs, query_cfg.clone())]);
        }
        self.resolve_segments(&segs, query_cfg)
    }
}

fn collect_type_alias_paths(
    items: &[syn::Item],
    inherited_cfg: &CfgExpr,
    out: &mut Vec<(String, syn::Path, CfgExpr)>,
) {
    for item in items {
        let Some(item_cfg) = conjoin_attrs_cfg(inherited_cfg, item_attrs(item)) else {
            continue;
        };
        if let syn::Item::Type(item_type) = item
            && let syn::Type::Path(type_path) = item_type.ty.as_ref()
            && type_path.qself.is_none()
        {
            out.push((unraw_ident(&item_type.ident), type_path.path.clone(), item_cfg));
        }
    }
}

pub(super) fn extend_scope_with_type_aliases(
    scope: &mut ImportScope,
    items: &[syn::Item],
    extra_aliases: &[(String, syn::Path, CfgExpr)],
    inherited_cfg: &CfgExpr,
) -> Result<(), String> {
    let mut type_aliases: Vec<(String, syn::Path, CfgExpr)> = Vec::new();
    collect_type_alias_paths(items, inherited_cfg, &mut type_aliases);
    type_aliases.extend(extra_aliases.iter().cloned());
    if type_aliases.is_empty() {
        return Ok(());
    }
    let max_iters = (type_aliases.len() + 2).max(8);
    let mut converged = false;
    for _ in 0..max_iters {
        let mut changed = false;
        for (alias, rhs_path, alias_cfg) in &type_aliases {
            let mut candidates = Vec::new();
            for (resolved, effective_cfg) in scope.resolve_path(rhs_path, alias_cfg)? {
                let is_self_local = resolved.len() == 2
                    && resolved[0] == scope.crate_ident
                    && resolved[1] == *alias;
                if !is_self_local {
                    push_unique_target_unbounded(
                        &mut candidates,
                        ImportTarget { path: resolved, absolute: true, cfg: effective_cfg },
                    );
                }
            }
            if !candidates.is_empty() {
                let slot = scope.aliases.entry(alias.clone()).or_default();
                let before = slot.clone();
                for cand in candidates {
                    push_unique_target(slot, cand)?;
                }
                if *slot != before {
                    changed = true;
                }
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    if !converged {
        return Err(format!(
            "incomplete type-alias resolution: fixpoint did not converge within {max_iters} iterations"
        ));
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/import_resolver.rs"]
mod proptests;
