//! Structured constraint provenance ratchet across `spec/PREFERENCES.md`,
//! `VERIFY_CHECK_DESCRIPTORS`, `TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS`,
//! `ALLOWLIST_PROVENANCE_DESCRIPTORS`, and `PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use syn::visit::{self, Visit};

use crate::collect_files;
use crate::domain::{NonEmptyProvenanceField, ProvenanceKey};

use super::glossary::is_word_or_hyphen_char;
use super::syn_helpers::unraw_ident;
use super::xtask_docs::{is_closing_fence, parse_opening_fence, starts_markdown_list_item};
use super::{
    ALLOWLIST_PROVENANCE_DESCRIPTORS, AllowlistProvenanceDescriptor, VERIFY_CHECK_DESCRIPTORS,
    VerifyCheckDescriptor,
};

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

pub(super) fn check_constraint_provenance_with(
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
                        key.as_str(),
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

    drop(validate_non_placeholder_metadata(
        path,
        start_line,
        &title,
        ProvenanceKey::OriginTask,
        origin_task.as_deref(),
    )?);
    let owner_val = validate_non_placeholder_metadata(
        path,
        start_line,
        &title,
        ProvenanceKey::EnforcementOwner,
        enforcement_owner.as_deref(),
    )?;
    validate_enforcement_owner_status(path, start_line, &title, owner_val.as_str())?;
    drop(validate_non_placeholder_metadata(
        path,
        start_line,
        &title,
        ProvenanceKey::RevisitWhen,
        revisit_when.as_deref(),
    )?);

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

fn validate_non_placeholder_metadata(
    path: &Path,
    start_line: usize,
    title: &str,
    key: ProvenanceKey,
    value: Option<&str>,
) -> Result<NonEmptyProvenanceField, String> {
    let Some(raw) = value else {
        return Err(format!(
            "preference `{title}` at `{}:{start_line}` is missing `{}` provenance metadata",
            path.display(),
            key.as_str(),
        ));
    };
    let field = NonEmptyProvenanceField::try_new(raw.to_owned()).map_err(|_| {
        format!(
            "preference `{title}` at `{}:{start_line}` has empty or placeholder `{}` value `{}`",
            path.display(),
            key.as_str(),
            raw.trim(),
        )
    })?;
    if field.is_placeholder() {
        return Err(format!(
            "preference `{title}` at `{}:{start_line}` has empty or placeholder `{}` value `{field}`",
            path.display(),
            key.as_str(),
        ));
    }
    Ok(field)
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
        let name = NonEmptyProvenanceField::try_new(descriptor.name.to_owned())
            .map_err(|_| format!("`{manifest_name}` contains a descriptor with an empty `name`"))?;
        if !seen_names.insert(name.clone()) {
            return Err(format!("duplicate `{manifest_name}` entry `{name}`"));
        }
        drop(NonEmptyProvenanceField::try_new(descriptor.origin_task.to_owned()).map_err(
            |_| format!("`{manifest_name}` entry `{name}` has an empty `origin_task` field"),
        )?);
        drop(NonEmptyProvenanceField::try_new(descriptor.enforcement_owner.to_owned()).map_err(
            |_| format!("`{manifest_name}` entry `{name}` has an empty `enforcement_owner` field"),
        )?);
        drop(NonEmptyProvenanceField::try_new(descriptor.revisit_when.to_owned()).map_err(
            |_| format!("`{manifest_name}` entry `{name}` has an empty `revisit_when` field"),
        )?);
    }

    for check_name in &invoked {
        let found = seen_names.iter().any(|desc_name| desc_name.as_str() == check_name.as_str());
        if !found {
            return Err(format!(
                "missing `{manifest_name}` provenance descriptor for `{check_name}` invoked by `fn {fn_name}` in `{}`",
                source_path.display(),
            ));
        }
    }

    for desc_name in &seen_names {
        if !invoked.contains(desc_name.as_str()) {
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
                        "CONTEXT_SENSITIVE_SYNONYMS"
                            | "ALLOWED_INTRA_TIER_DESIGN_EDGES"
                            | "EXEMPT_PORT_IMPLEMENTATIONS"
                    )
                {
                    discovered.insert(name, rel_path.to_owned());
                }
            }
        }
    }

    let mut seen_allowlists = BTreeSet::new();
    for descriptor in allowlist_descriptors {
        let name = validate_allowlist_descriptor_fields(
            repo_root,
            "ALLOWLIST_PROVENANCE_DESCRIPTORS",
            descriptor,
            &mut seen_allowlists,
        )?;
        let Some(actual_file) = discovered.get(name.as_str()) else {
            return Err(format!(
                "stale `ALLOWLIST_PROVENANCE_DESCRIPTORS` entry `{name}` has no matching allowlist constant in `xtask/src/`",
            ));
        };
        if actual_file != descriptor.source_file.trim() {
            return Err(format!(
                "`ALLOWLIST_PROVENANCE_DESCRIPTORS` entry `{name}` declares `source_file = \"{}\"` but constant lives in `{actual_file}`",
                descriptor.source_file.trim(),
            ));
        }
    }

    for (const_name, rel_path) in &discovered {
        if !seen_allowlists.iter().any(|seen| seen.as_str() == const_name.as_str()) {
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
        drop(validate_allowlist_descriptor_fields(
            repo_root,
            "PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS",
            descriptor,
            &mut seen_primitive_exemptions,
        )?);
    }

    Ok(())
}

fn validate_allowlist_descriptor_fields(
    repo_root: &Path,
    manifest_name: &str,
    descriptor: &AllowlistProvenanceDescriptor,
    seen: &mut BTreeSet<NonEmptyProvenanceField>,
) -> Result<NonEmptyProvenanceField, String> {
    let name = NonEmptyProvenanceField::try_new(descriptor.name.to_owned())
        .map_err(|_| format!("`{manifest_name}` contains a descriptor with an empty `name`"))?;
    if !seen.insert(name.clone()) {
        return Err(format!("duplicate `{manifest_name}` entry `{name}`"));
    }
    let source_file =
        NonEmptyProvenanceField::try_new(descriptor.source_file.to_owned()).map_err(|_| {
            format!("`{manifest_name}` entry `{name}` has an empty `source_file` field")
        })?;
    if !repo_root.join(source_file.as_str()).is_file() {
        return Err(format!(
            "`{manifest_name}` entry `{name}` references missing `source_file` `{source_file}`"
        ));
    }
    drop(NonEmptyProvenanceField::try_new(descriptor.origin_task.to_owned()).map_err(|_| {
        format!("`{manifest_name}` entry `{name}` has an empty `origin_task` field")
    })?);
    drop(NonEmptyProvenanceField::try_new(descriptor.enforcement_owner.to_owned()).map_err(
        |_| format!("`{manifest_name}` entry `{name}` has an empty `enforcement_owner` field"),
    )?);
    drop(NonEmptyProvenanceField::try_new(descriptor.revisit_when.to_owned()).map_err(|_| {
        format!("`{manifest_name}` entry `{name}` has an empty `revisit_when` field")
    })?);
    Ok(name)
}
