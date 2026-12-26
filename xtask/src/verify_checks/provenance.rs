//! Structured constraint provenance ratchet across `spec/PREFERENCES.md`,
//! `VERIFY_CHECK_DESCRIPTORS`, `TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS`,
//! `ALLOWLIST_PROVENANCE_DESCRIPTORS`, and `PRIMITIVE_AUDIT_EXEMPTION_DESCRIPTORS`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::sync::LazyLock;

use regex_lite::Regex;
use syn::visit::{self, Visit};
use yaml_rust2::{Yaml, YamlLoader};

use crate::collect_files;
use crate::domain::{NonEmptyProvenanceField, ProvenanceKey};

use super::glossary::is_word_or_hyphen_char;
use super::syn_helpers::unraw_ident;
use super::xtask_docs::{is_closing_fence, parse_opening_fence, starts_markdown_list_item};
use super::{
    ALLOWLIST_PROVENANCE_DESCRIPTORS, AllowlistProvenanceDescriptor, VERIFY_CHECK_DESCRIPTORS,
    VerifyCheckDescriptor,
};

// Anchored prefix extractor for `**Title:**` bold preference headings.
static PREFERENCE_BOLD_TITLE_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^[-* ]*\*\*(.+?)\*\*").expect("PREFERENCE_BOLD_TITLE_RE must compile")
});

static PREFERENCE_METADATA_BULLET_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(
        r"^(?:`[ \t]*([^`:]+?)[ \t]*(?::`[ \t]*|`[ \t]*:[ \t]*)|\*\*[ \t]*([^*:]+?)[ \t]*(?::\*\*[ \t]*|\*\*[ \t]*:[ \t]*)|([^*`:][^:]*?)[ \t]*:[ \t]*)(.*)$",
    )
    .expect("PREFERENCE_METADATA_BULLET_RE must compile")
});

// Intentionally unanchored word-bounded matcher for `active` status tokens.
static ACTIVE_STATUS_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"(?i)(?:^|[^A-Za-z0-9_-])active(?:$|[^A-Za-z0-9_-])")
        .expect("ACTIVE_STATUS_RE must compile")
});

// Intentionally unanchored token finder for `planned` status markers; caller
// checks surrounding word/hyphen boundaries so adjacent occurrences cannot hide each other.
static PLANNED_WORD_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"(?i)planned").expect("PLANNED_WORD_RE must compile")
});

// Anchored prefix extractor for the `(<TASK-ID>)` clause immediately following `planned`.
static PLANNED_TASK_PAREN_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^[`* \t]{0,16}\(([^)]{1,128})\)").expect("PLANNED_TASK_PAREN_RE must compile")
});

// Intentionally unanchored token finder for `check_*` function identifiers cited
// in `enforcement_owner`; caller enforces surrounding word/hyphen boundaries.
static CHECK_FN_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"check_[a-z0-9_]{1,96}").expect("CHECK_FN_NAME_RE must compile")
});

// Intentionally unanchored token finder for `T-*` task IDs cited inside
// allowlist `revisit_when` triggers; caller enforces surrounding word/hyphen boundaries.
static REVISIT_TASK_ID_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"T-[A-Z0-9](?:[A-Z0-9-]{0,125}[A-Z0-9])?").expect("REVISIT_TASK_ID_RE must compile")
});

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
    let plan_task_statuses = load_plan_task_statuses(repo_root)?;
    let known_verify_checks: BTreeSet<&str> = verify_descriptors
        .iter()
        .chain(top_level_descriptors.iter())
        .map(|desc| desc.name.trim())
        .filter(|name| !name.is_empty())
        .collect();

    let preferences_path = repo_root.join("spec/PREFERENCES.md");
    let preferences_md = fs::read_to_string(&preferences_path)
        .map_err(|err| format!("failed to read `{}`: {err}", preferences_path.display()))?;
    validate_preferences_provenance(
        &preferences_path,
        &preferences_md,
        &plan_task_statuses,
        &known_verify_checks,
    )?;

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
        &plan_task_statuses,
        allowlist_descriptors,
        primitive_audit_descriptors,
    )
}

fn load_plan_task_statuses(repo_root: &Path) -> Result<BTreeMap<String, String>, String> {
    let plan_path = repo_root.join("plan.yaml");
    if !plan_path.is_file() {
        return Err(format!("missing plan manifest `{}`", plan_path.display()));
    }
    let content = fs::read_to_string(&plan_path)
        .map_err(|err| format!("failed to read `{}`: {err}", plan_path.display()))?;
    let docs = YamlLoader::load_from_str(&content)
        .map_err(|err| format!("failed to parse YAML in `{}`: {err}", plan_path.display()))?;
    let Some(root) = docs.first().and_then(Yaml::as_hash) else {
        return Err(format!("expected top-level YAML mapping in `{}`", plan_path.display()));
    };
    let Some(tasks) = root.get(&Yaml::String("tasks".to_owned())).and_then(Yaml::as_vec) else {
        return Err(format!("missing `tasks:` sequence in `{}`", plan_path.display()));
    };

    let id_key = Yaml::String("id".to_owned());
    let status_key = Yaml::String("status".to_owned());
    let mut statuses = BTreeMap::new();
    for (idx, item) in tasks.iter().enumerate() {
        let Some(map) = item.as_hash() else {
            return Err(format!(
                "task entry #{idx} in `{}` is not a YAML mapping",
                plan_path.display()
            ));
        };
        let Some(id) = map.get(&id_key).and_then(Yaml::as_str).map(str::trim) else {
            return Err(format!(
                "task entry #{idx} in `{}` is missing string `id`",
                plan_path.display()
            ));
        };
        let status = map.get(&status_key).and_then(Yaml::as_str).map_or("", str::trim);
        statuses.insert(id.to_owned(), status.to_owned());
    }
    Ok(statuses)
}

fn validate_preferences_provenance(
    path: &Path,
    content: &str,
    plan_task_statuses: &BTreeMap<String, String>,
    known_verify_checks: &BTreeSet<&str>,
) -> Result<(), String> {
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
        validate_single_preference_entry(
            path,
            start_line,
            &entry_lines,
            plan_task_statuses,
            known_verify_checks,
        )?;
    }
    Ok(())
}

struct ParsedPreferenceEntry {
    title: String,
    origin_task: Option<String>,
    enforcement_owner: Option<String>,
    revisit_when: Option<String>,
    unfenced_prose: String,
}

fn parse_preference_entry(
    path: &Path,
    start_line: usize,
    entry_lines: &[&str],
) -> Result<ParsedPreferenceEntry, String> {
    let title = extract_preference_title(entry_lines.first().copied().unwrap_or_default());
    let mut origin_task: Option<String> = None;
    let mut enforcement_owner: Option<String> = None;
    let mut revisit_when: Option<String> = None;
    let mut active_key: Option<(ProvenanceKey, usize)> = None;
    let mut active_fence: Option<(u8, usize)> = None;
    let mut unfenced_prose: Vec<&str> = Vec::new();
    unfenced_prose.extend(entry_lines.first().map(|line| line.trim()));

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
                unfenced_prose.push(trimmed);
            }
            continue;
        }

        if starts_markdown_list_item(line) {
            active_key = None;
            unfenced_prose.push(trimmed);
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
            let existing = slot.get_or_insert_with(String::new);
            if !existing.is_empty() {
                existing.push(' ');
            }
            existing.push_str(trimmed);
        } else {
            active_key = None;
            unfenced_prose.push(trimmed);
        }
    }

    Ok(ParsedPreferenceEntry {
        title,
        origin_task,
        enforcement_owner,
        revisit_when,
        unfenced_prose: unfenced_prose.join(" "),
    })
}

fn validate_single_preference_entry(
    path: &Path,
    start_line: usize,
    entry_lines: &[&str],
    plan_task_statuses: &BTreeMap<String, String>,
    known_verify_checks: &BTreeSet<&str>,
) -> Result<(), String> {
    let parsed = parse_preference_entry(path, start_line, entry_lines)?;

    drop(validate_non_placeholder_metadata(
        path,
        start_line,
        &parsed.title,
        ProvenanceKey::OriginTask,
        parsed.origin_task.as_deref(),
    )?);
    let owner_val = validate_non_placeholder_metadata(
        path,
        start_line,
        &parsed.title,
        ProvenanceKey::EnforcementOwner,
        parsed.enforcement_owner.as_deref(),
    )?;
    validate_enforcement_owner_status(
        path,
        start_line,
        &parsed.title,
        owner_val.as_str(),
        plan_task_statuses,
        known_verify_checks,
    )?;
    validate_planned_task_ids_in_text(
        path,
        start_line,
        &parsed.title,
        &parsed.unfenced_prose,
        plan_task_statuses,
    )?;
    drop(validate_non_placeholder_metadata(
        path,
        start_line,
        &parsed.title,
        ProvenanceKey::RevisitWhen,
        parsed.revisit_when.as_deref(),
    )?);

    Ok(())
}

fn extract_preference_title(first_line: &str) -> String {
    if let Some(title) = PREFERENCE_BOLD_TITLE_RE.captures(first_line).and_then(|c| c.get(1)) {
        return title.as_str().trim_end_matches(':').trim().to_owned();
    }
    first_line.trim_start_matches(['-', '*', ' ']).trim().chars().take(60).collect()
}

fn parse_preference_metadata_bullet(body: &str) -> Option<(ProvenanceKey, &str)> {
    let caps = PREFERENCE_METADATA_BULLET_RE.captures(body)?;
    let normalized_key = caps
        .get(1)
        .or_else(|| caps.get(2))
        .or_else(|| caps.get(3))
        .map_or("", |m| m.as_str())
        .trim_matches(['`', '*', ' ']);
    let raw_val = caps.get(4).map_or("", |m| m.as_str());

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

fn validate_planned_task_id_pending(
    path: &Path,
    start_line: usize,
    title: &str,
    task_id: &str,
    plan_task_statuses: &BTreeMap<String, String>,
) -> Result<(), String> {
    match plan_task_statuses.get(task_id).map(String::as_str) {
        Some("pending") => Ok(()),
        Some(actual_status) => Err(format!(
            "preference `{title}` at `{}:{start_line}` cites `planned ({task_id})`, but `{task_id}` has `status: {actual_status}` in `plan.yaml` (expected `pending`; promote or update `spec/PREFERENCES.md`)",
            path.display(),
        )),
        None => Err(format!(
            "preference `{title}` at `{}:{start_line}` cites `planned ({task_id})`, which does not exist in `plan.yaml`",
            path.display(),
        )),
    }
}

fn has_word_boundaries(bytes: &[u8], start: usize, end: usize) -> bool {
    let prev_ok = start == 0 || !is_word_or_hyphen_char(bytes[start - 1]);
    let next_ok = end == bytes.len() || !is_word_or_hyphen_char(bytes[end]);
    prev_ok && next_ok
}

fn validate_planned_task_ids_in_text(
    path: &Path,
    start_line: usize,
    title: &str,
    text: &str,
    plan_task_statuses: &BTreeMap<String, String>,
) -> Result<(), String> {
    let bytes = text.as_bytes();
    for m in PLANNED_WORD_RE.find_iter(text) {
        if !has_word_boundaries(bytes, m.start(), m.end()) {
            continue;
        }
        if let Some(task_id) = PLANNED_TASK_PAREN_RE
            .captures(&text[m.end()..])
            .and_then(|caps| caps.get(1))
            .map(|cap| cap.as_str().trim().trim_matches('`').trim())
            .filter(|id| !id.is_empty())
        {
            validate_planned_task_id_pending(path, start_line, title, task_id, plan_task_statuses)?;
        }
    }
    Ok(())
}

fn validate_enforcement_owner_status(
    path: &Path,
    start_line: usize,
    title: &str,
    owner_val: &str,
    plan_task_statuses: &BTreeMap<String, String>,
    known_verify_checks: &BTreeSet<&str>,
) -> Result<(), String> {
    let has_active = ACTIVE_STATUS_RE.is_match(owner_val);
    let bytes = owner_val.as_bytes();
    let mut has_planned = false;

    for m in PLANNED_WORD_RE.find_iter(owner_val) {
        if !has_word_boundaries(bytes, m.start(), m.end()) {
            continue;
        }
        let Some(task_id) = PLANNED_TASK_PAREN_RE
            .captures(&owner_val[m.end()..])
            .and_then(|caps| caps.get(1))
            .map(|cap| cap.as_str().trim().trim_matches('`').trim())
            .filter(|id| !id.is_empty())
        else {
            return Err(format!(
                "preference `{title}` at `{}:{start_line}` uses `planned` without a non-empty `(<TASK-ID>)` in `enforcement_owner`: `{owner_val}`",
                path.display(),
            ));
        };
        validate_planned_task_id_pending(path, start_line, title, task_id, plan_task_statuses)?;
        has_planned = true;
    }

    if !has_active && !has_planned {
        return Err(format!(
            "preference `{title}` at `{}:{start_line}` must tag `enforcement_owner` with explicit `active` or `planned (<TASK-ID>)` status: `{owner_val}`",
            path.display(),
        ));
    }

    for m in CHECK_FN_NAME_RE.find_iter(owner_val) {
        if !has_word_boundaries(bytes, m.start(), m.end()) {
            continue;
        }
        let check_name = m.as_str();
        if !known_verify_checks.contains(check_name) {
            return Err(format!(
                "preference `{title}` at `{}:{start_line}` cites unknown verify check `{check_name}` in `enforcement_owner` (not registered in `VERIFY_CHECK_DESCRIPTORS` or `TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS`)",
                path.display(),
            ));
        }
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
        drop(
            NonEmptyProvenanceField::try_new(descriptor.rule.to_owned()).map_err(|_| {
                format!("`{manifest_name}` entry `{name}` has an empty `rule` field")
            })?,
        );
        drop(NonEmptyProvenanceField::try_new(descriptor.distinction.to_owned()).map_err(
            |_| format!("`{manifest_name}` entry `{name}` has an empty `distinction` field"),
        )?);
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
            if let syn::Expr::Path(expr_path) = node.func.as_ref() {
                self.calls.extend(
                    expr_path
                        .path
                        .segments
                        .last()
                        .map(|last| unraw_ident(&last.ident))
                        .filter(|ident| ident.starts_with("check_")),
                );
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
    plan_task_statuses: &BTreeMap<String, String>,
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
            plan_task_statuses,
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
            plan_task_statuses,
            &mut seen_primitive_exemptions,
        )?);
    }

    Ok(())
}

fn validate_allowlist_descriptor_fields(
    repo_root: &Path,
    manifest_name: &str,
    descriptor: &AllowlistProvenanceDescriptor,
    plan_task_statuses: &BTreeMap<String, String>,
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
    let revisit_when = NonEmptyProvenanceField::try_new(descriptor.revisit_when.to_owned())
        .map_err(|_| {
            format!("`{manifest_name}` entry `{name}` has an empty `revisit_when` field")
        })?;
    validate_revisit_when_not_completed(
        manifest_name,
        name.as_str(),
        revisit_when.as_str(),
        plan_task_statuses,
    )?;
    Ok(name)
}

fn validate_revisit_when_not_completed(
    manifest_name: &str,
    entry_name: &str,
    revisit_when: &str,
    plan_task_statuses: &BTreeMap<String, String>,
) -> Result<(), String> {
    let bytes = revisit_when.as_bytes();
    for m in REVISIT_TASK_ID_RE.find_iter(revisit_when) {
        if !has_word_boundaries(bytes, m.start(), m.end()) {
            continue;
        }
        let task_id = m.as_str();
        if plan_task_statuses.get(task_id).map(String::as_str) == Some("completed") {
            return Err(format!(
                "`{manifest_name}` entry `{entry_name}` cites completed task `{task_id}` in `revisit_when` (`status: completed` in `plan.yaml`); retire the allowlist or update `revisit_when` to a live pending task",
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/property/verify_checks/provenance.rs"]
mod proptests;
