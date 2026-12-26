//! Top-level repository hygiene checks (`check_no_python`, `check_tcb_manifest`,
//! `check_rust_hygiene`, `check_tier0_isolation`) and shared workspace file traversal.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::str::FromStr as _;
use std::sync::LazyLock;

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use regex_lite::Regex;

use crate::domain;
use crate::runner::{
    discover_package_dirs, parse_manifest_table, table_has_verus_verify, table_package_name,
};
use crate::verify_checks::{
    self, eval_static_str_tokens, extract_unconditional_mod_path_attrs, module_search_dirs,
    unraw_ident,
};

static PYTHON_PROGRAM_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"(?i)(?:^|[/\\])(?:python|pypy)[0-9.]{0,16}$")
        .expect("PYTHON_PROGRAM_RE must compile")
});

// Intentionally unanchored ASCII identifier-run extractor for Tier 0 vocabulary scans.
static ASCII_IDENT_RUN_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"[A-Za-z0-9_]+").expect("ASCII_IDENT_RUN_RE must compile")
});

pub(crate) fn read_dir_entries(dir: &Path) -> Result<Vec<fs::DirEntry>, String> {
    fs::read_dir(dir)
        .and_then(Iterator::collect::<std::io::Result<Vec<_>>>)
        .map_err(|err| format!("failed to read directory `{}`: {err}", dir.display()))
}

pub(crate) fn canonical_or_original(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub(crate) fn collect_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in read_dir_entries(dir)? {
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(name_str.as_ref(), ".git" | "target" | ".tools" | "mutants.out") {
            continue;
        }
        if path.is_dir() {
            collect_files(&path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

fn is_python_extension(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
        ext.eq_ignore_ascii_case("py")
            || ext.eq_ignore_ascii_case("pyw")
            || ext.eq_ignore_ascii_case("pyi")
            || ext.eq_ignore_ascii_case("pyz")
    })
}

fn tokenize_shebang_args(line: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in line.chars() {
        if escaped {
            escaped = false;
            if in_double {
                current.push(if ch == '_' { ' ' } else { ch });
                in_token = true;
            } else if ch == '_' {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            } else if ch == 'c' {
                break;
            } else {
                current.push(ch);
                in_token = true;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
            }
            '#' if !in_token => break,
            '\'' => {
                in_single = true;
                in_token = true;
            }
            '"' => {
                in_double = true;
                in_token = true;
            }
            c if c.is_whitespace() => {
                if in_token {
                    tokens.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            _ => {
                current.push(ch);
                in_token = true;
            }
        }
    }
    if in_token {
        tokens.push(current);
    }
    tokens
}

pub(crate) fn is_python_program(token: &str) -> bool {
    PYTHON_PROGRAM_RE.is_match(token)
}

fn extract_shebang_command(tokens: &[String]) -> Option<(&str, &[String])> {
    let (first, rest) = tokens.split_first()?;
    let first_base = first.rsplit(['/', '\\']).next().unwrap_or(first);
    if !first_base.eq_ignore_ascii_case("env") {
        return Some((first.as_str(), rest));
    }

    let mut skip_next = false;
    let mut end_of_opts = false;
    for (idx, token) in rest.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        if !end_of_opts {
            if token == "--" {
                end_of_opts = true;
                continue;
            }
            if matches!(
                token.as_str(),
                "-u" | "--unset" | "-C" | "--chdir" | "-a" | "--argv0" | "-P"
            ) {
                skip_next = true;
                continue;
            }
            if let Some(after_s) = token.strip_prefix("-S")
                && !after_s.is_empty()
            {
                if matches!(after_s, "-u" | "--unset" | "-C" | "--chdir" | "-a" | "--argv0" | "-P")
                {
                    skip_next = true;
                    continue;
                }
                if after_s == "--" {
                    end_of_opts = true;
                    continue;
                }
                if !after_s.starts_with('-') && !after_s.contains('=') {
                    return Some((after_s, &rest[idx + 1..]));
                }
                continue;
            }
            if token.starts_with('-') {
                continue;
            }
        }
        if token.contains('=') || token.is_empty() {
            continue;
        }
        return Some((token.as_str(), &rest[idx + 1..]));
    }
    None
}

fn has_uv_run_script_flag(run_args: &[String]) -> bool {
    for arg in run_args {
        if arg == "--" {
            break;
        }
        if arg == "--script" || arg.starts_with("--script=") {
            return true;
        }
        if let Some(short_flags) = arg.strip_prefix('-')
            && !short_flags.starts_with('-')
        {
            for flag in short_flags.chars() {
                if flag == 's' {
                    return true;
                }
                if matches!(flag, 'p' | 'w' | 'm' | 'C') {
                    break;
                }
            }
        }
    }
    false
}

fn is_python_command(cmd: &str, args: &[String]) -> bool {
    if is_python_program(cmd) {
        return true;
    }
    let base = cmd.rsplit(['/', '\\']).next().unwrap_or(cmd).to_ascii_lowercase();
    match base.as_str() {
        "uv" => args
            .iter()
            .position(|arg| arg == "run")
            .is_some_and(|run_idx| has_uv_run_script_flag(&args[run_idx + 1..])),
        "pipx" => args.iter().find(|arg| !arg.starts_with('-')).is_some_and(|sub| sub == "run"),
        _ => false,
    }
}

pub(crate) fn has_python_shebang(prefix: &[u8]) -> bool {
    if !prefix.starts_with(b"#!") || prefix.starts_with(b"#![") {
        return false;
    }
    let first_line_end =
        prefix.iter().position(|&b| b == b'\n' || b == b'\r').unwrap_or(prefix.len());
    let first_line = String::from_utf8_lossy(&prefix[2..first_line_end]);
    let tokens = tokenize_shebang_args(&first_line);
    let Some((cmd, args)) = extract_shebang_command(&tokens) else {
        return false;
    };
    is_python_command(cmd, args)
}

fn file_has_python_shebang(path: &Path) -> Result<bool, String> {
    let mut file = fs::File::open(path)
        .map_err(|err| format!("failed to open `{}`: {err}", path.display()))?;
    let mut buf = [0u8; 256];
    let n =
        file.read(&mut buf).map_err(|err| format!("failed to read `{}`: {err}", path.display()))?;
    Ok(has_python_shebang(&buf[..n]))
}

pub(crate) fn check_no_python(repo_root: &Path) -> Result<(), String> {
    let mut files = Vec::new();
    collect_files(repo_root, &mut files)?;
    for file in files {
        if is_python_extension(&file) {
            return Err(format!("Python script forbidden: `{}`", file.display()));
        }
        if file_has_python_shebang(&file)? {
            return Err(format!("Python shebang script forbidden: `{}`", file.display()));
        }
    }
    Ok(())
}

const REQUIRED_TCB_ZERO_ESCAPE_MARKERS: &[&str] = &[
    "#![forbid(unsafe_code)]",
    "#[coverage(off)]",
    "admit(",
    "assume(",
    "assume_",
    "uninterp",
    "fndecl",
    "verus_verify",
    "exec_spec_unverified",
    "inline_air_stmt",
    "#[verifier::external_body]",
];

fn discover_all_verus_package_names(repo_root: &Path) -> Result<BTreeSet<String>, String> {
    let mut names = BTreeSet::new();
    for pkg_dir in discover_package_dirs(repo_root)? {
        let manifest_path = pkg_dir.join("Cargo.toml");
        if !manifest_path.is_file() {
            continue;
        }
        let content = fs::read_to_string(&manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
        let table = parse_manifest_table(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
        if table_has_verus_verify(&table) {
            let name = table_package_name(&table)
                .ok_or_else(|| format!("missing package name in `{}`", manifest_path.display()))?;
            names.insert(name);
        }
    }
    let xtask_manifest = repo_root.join("xtask/Cargo.toml");
    if xtask_manifest.is_file() {
        let content = fs::read_to_string(&xtask_manifest)
            .map_err(|err| format!("failed to read `{}`: {err}", xtask_manifest.display()))?;
        let table = parse_manifest_table(&content)
            .map_err(|err| format!("failed to parse `{}`: {err}", xtask_manifest.display()))?;
        if table_has_verus_verify(&table) {
            let name = table_package_name(&table)
                .ok_or_else(|| format!("missing package name in `{}`", xtask_manifest.display()))?;
            names.insert(name);
        }
    }
    Ok(names)
}

fn is_markdown_table_separator(cells: &[&str]) -> bool {
    !cells.is_empty() && cells.iter().all(|cell| verify_checks::is_markdown_separator_cell(cell))
}

fn parse_tcb_proof_surface_table(
    manifest_path: &Path,
    content: &str,
) -> Result<BTreeMap<String, String>, String> {
    let mut in_section = false;
    let mut header_cols: Option<(usize, usize)> = None;
    let mut saw_separator = false;
    let mut documented: BTreeMap<String, String> = BTreeMap::new();

    for (line_idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("## ") {
            if in_section {
                break;
            }
            if trimmed.to_ascii_lowercase().contains("verus proof surface") {
                in_section = true;
            }
            continue;
        }
        if !in_section {
            continue;
        }
        if !trimmed.starts_with('|') {
            if header_cols.is_some() && saw_separator {
                break;
            }
            continue;
        }

        let cells: Vec<&str> = trimmed.trim_matches('|').split('|').map(str::trim).collect();
        if let Some((crate_col, linkage_col)) = header_cols {
            if !saw_separator && is_markdown_table_separator(&cells) {
                saw_separator = true;
                continue;
            }
            if cells.len() <= crate_col || cells.len() <= linkage_col {
                return Err(format!(
                    "malformed Verus proof surface row at `{}:{}`",
                    manifest_path.display(),
                    line_idx + 1,
                ));
            }
            let crate_name = cells[crate_col].trim_matches(|ch| ch == '`' || ch == '*').trim();
            if crate_name.is_empty() {
                return Err(format!(
                    "empty crate name in Verus proof surface table at `{}:{}`",
                    manifest_path.display(),
                    line_idx + 1,
                ));
            }
            let linkage = cells[linkage_col];
            if !domain::VerusLinkageTier::members()
                .iter()
                .any(|tier| linkage.contains(tier.as_str()))
            {
                return Err(format!(
                    "TCB manifest `{}:{}` for `{crate_name}` must declare a canonical linkage tier (`exec ensures`, `verified helper call`, or `model + tests/DST`), found `{linkage}`",
                    manifest_path.display(),
                    line_idx + 1,
                ));
            }
            if documented.insert(crate_name.to_owned(), linkage.to_owned()).is_some() {
                return Err(format!(
                    "duplicate crate `{crate_name}` in Verus proof surface table at `{}:{}`",
                    manifest_path.display(),
                    line_idx + 1,
                ));
            }
        } else {
            let crate_col = cells.iter().position(|c| c.eq_ignore_ascii_case("crate"));
            let linkage_col =
                cells.iter().position(|c| c.eq_ignore_ascii_case("bound to executable by"));
            if let (Some(c_idx), Some(l_idx)) = (crate_col, linkage_col) {
                header_cols = Some((c_idx, l_idx));
            }
        }
    }

    if header_cols.is_none() || !saw_separator {
        return Err(format!(
            "TCB manifest `{}` must include a `## 2. Verus Proof Surface by Crate` table with `Crate` and `Bound to executable by` columns",
            manifest_path.display(),
        ));
    }

    Ok(documented)
}

pub(crate) fn check_tcb_manifest(repo_root: &Path) -> Result<(), String> {
    let manifest = repo_root.join("docs/verification.md");
    if !manifest.is_file() {
        return Err(format!("missing TCB manifest `{}`", manifest.display()));
    }
    let content = fs::read_to_string(&manifest)
        .map_err(|err| format!("failed to read TCB manifest `{}`: {err}", manifest.display()))?;

    for marker in REQUIRED_TCB_ZERO_ESCAPE_MARKERS {
        if !content.contains(marker) {
            return Err(format!(
                "TCB manifest `{}` is missing zero-escape policy marker `{marker}`",
                manifest.display(),
            ));
        }
    }

    let documented = parse_tcb_proof_surface_table(&manifest, &content)?;
    let workspace_verus = discover_all_verus_package_names(repo_root)?;

    for pkg in &workspace_verus {
        if !documented.contains_key(pkg) {
            return Err(format!(
                "Verus-verified crate `{pkg}` (`[package.metadata.verus] verify = true`) is missing from TCB manifest `{}`",
                manifest.display(),
            ));
        }
    }

    for pkg in documented.keys() {
        if !workspace_verus.contains(pkg) {
            return Err(format!(
                "stale crate `{pkg}` listed in TCB manifest `{}` does not declare `[package.metadata.verus] verify = true`",
                manifest.display(),
            ));
        }
    }

    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenScope {
    TopLevel,
    TraitBody,
    Attribute,
}

#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForbiddenVerifierDirective {
    #[verin(wire = "external")]
    External,
    #[verin(wire = "external_body")]
    ExternalBody,
    #[verin(wire = "external_derive")]
    ExternalDerive,
    #[verin(wire = "external_fn_specification")]
    ExternalFnSpecification,
    #[verin(wire = "external_type_specification")]
    ExternalTypeSpecification,
    #[verin(wire = "external_trait_specification")]
    ExternalTraitSpecification,
    #[verin(wire = "external_trait_extension")]
    ExternalTraitExtension,
    #[verin(wire = "assume_termination")]
    AssumeTermination,
    #[verin(wire = "exec_allows_no_decreases_clause")]
    ExecAllowsNoDecreasesClause,
    #[verin(wire = "exec_spec_unverified")]
    ExecSpecUnverified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum IncludedSource {
    Include(PathBuf),
    ModPath { path: PathBuf, require_syn_file: bool },
}

fn is_crate_root_source(repo_root: &Path, file: &Path) -> bool {
    let rel = file.strip_prefix(repo_root).unwrap_or(file);
    let parts: Vec<&str> = rel
        .components()
        .filter_map(|comp| match comp {
            std::path::Component::Normal(seg) => seg.to_str(),
            _ => None,
        })
        .collect();
    match parts.as_slice() {
        ["crates" | "apps", _, "src", "lib.rs" | "main.rs"]
        | ["crates" | "apps", _, "src", "bin", _]
        | ["crates" | "apps", _, "src", "bin", _, "main.rs"]
        | ["xtask", "src", "lib.rs" | "main.rs"]
        | ["xtask", "src", "bin", _]
        | ["xtask", "src", "bin", _, "main.rs"] => {
            file.extension().and_then(|e| e.to_str()) == Some("rs")
        }
        _ => false,
    }
}

fn file_has_forbid_unsafe_code(file: &syn::File) -> bool {
    for attr in &file.attrs {
        if !matches!(attr.style, syn::AttrStyle::Inner(_)) {
            continue;
        }
        let syn::Meta::List(list) = &attr.meta else {
            continue;
        };
        let path_segs: Vec<String> =
            list.path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
        if path_segs.as_slice() != ["forbid"] {
            continue;
        }
        let mut found = false;
        drop(list.parse_nested_meta(|meta| {
            let segs: Vec<String> =
                meta.path.segments.iter().map(|seg| unraw_ident(&seg.ident)).collect();
            if segs.as_slice() == ["unsafe_code"] {
                found = true;
            }
            Ok(())
        }));
        if found {
            return true;
        }
    }
    false
}

struct VisitedFileState {
    require_syn_file: bool,
    require_forbid_unsafe: bool,
    namespaces: BTreeSet<String>,
}

#[derive(Clone, Copy)]
struct HygieneScanFlags {
    require_syn_file: bool,
    require_forbid_unsafe: bool,
    is_path_attr_mod: bool,
}

pub(crate) fn check_rust_hygiene(repo_root: &Path) -> Result<(), String> {
    let mut violations = Vec::new();
    let mut visited: BTreeMap<PathBuf, Vec<VisitedFileState>> = BTreeMap::new();
    let empty_namespaces = BTreeSet::new();
    for root in ["crates", "apps", "xtask"] {
        let mut files = Vec::new();
        collect_files(&repo_root.join(root), &mut files)?;
        files.sort();
        for file in files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let flags = HygieneScanFlags {
                require_syn_file: true,
                require_forbid_unsafe: is_crate_root_source(repo_root, &file),
                is_path_attr_mod: false,
            };
            scan_rust_file_hygiene(
                repo_root,
                &file,
                flags,
                &empty_namespaces,
                &mut visited,
                &mut violations,
            )?;
        }
    }
    if !violations.is_empty() {
        return Err(format!("Rust AST hygiene violations:\n  {}", violations.join("\n  ")));
    }
    Ok(())
}

fn find_crate_manifest_dir(file: &Path, repo_root: &Path) -> Option<PathBuf> {
    let abs_root = canonical_or_original(repo_root);
    let abs_file = canonical_or_original(file);
    let mut current = abs_file.parent();
    while let Some(dir) = current {
        if !dir.starts_with(&abs_root) {
            break;
        }
        if dir.join("Cargo.toml").is_file() {
            return Some(dir.to_path_buf());
        }
        if dir == abs_root {
            break;
        }
        current = dir.parent();
    }
    None
}

fn scan_rust_file_hygiene(
    repo_root: &Path,
    file: &Path,
    flags: HygieneScanFlags,
    inherited_namespaces: &BTreeSet<String>,
    visited: &mut BTreeMap<PathBuf, Vec<VisitedFileState>>,
    violations: &mut Vec<String>,
) -> Result<(), String> {
    let canonical = canonical_or_original(file);
    let seen_states = visited.entry(canonical).or_default();
    if seen_states.iter().any(|prev| {
        (!flags.require_syn_file || prev.require_syn_file)
            && (!flags.require_forbid_unsafe || prev.require_forbid_unsafe)
            && inherited_namespaces.is_subset(&prev.namespaces)
    }) {
        return Ok(());
    }
    seen_states.push(VisitedFileState {
        require_syn_file: flags.require_syn_file,
        require_forbid_unsafe: flags.require_forbid_unsafe,
        namespaces: inherited_namespaces.clone(),
    });
    let content = fs::read_to_string(file)
        .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
    let stream = match TokenStream::from_str(&content) {
        Ok(stream) => stream,
        Err(err) => {
            violations.push(format!("{}: failed to lex Rust source: {err}", file.display()));
            return Ok(());
        }
    };
    let (verus_namespaces, file_violations) = match scan_stream_hygiene(
        &stream,
        flags.require_syn_file,
        flags.require_forbid_unsafe,
        inherited_namespaces,
    ) {
        Ok(result) => result,
        Err(err) => {
            violations.push(format!("{}: {err}", file.display()));
            return Ok(());
        }
    };
    for msg in file_violations {
        violations.push(format!("{}: {msg}", file.display()));
    }

    let mut included = Vec::new();
    let parent_dir = file.parent().unwrap_or(Path::new(""));
    let manifest_dir = find_crate_manifest_dir(file, repo_root);
    let (path_attr_dir, submod_dir) = module_search_dirs(file, flags.is_path_attr_mod);
    let ctx = IncludeScanContext {
        file_dir: parent_dir,
        manifest_dir: manifest_dir.as_deref(),
        path_attr_dir: &path_attr_dir,
        submod_dir: &submod_dir,
        in_macro: false,
    };
    collect_included_sources(stream, ctx, &mut included);
    for target in included {
        match target {
            IncludedSource::Include(path) => {
                let child_flags = HygieneScanFlags {
                    require_syn_file: false,
                    require_forbid_unsafe: false,
                    is_path_attr_mod: flags.is_path_attr_mod,
                };
                scan_rust_file_hygiene(
                    repo_root,
                    &path,
                    child_flags,
                    &verus_namespaces,
                    visited,
                    violations,
                )?;
            }
            IncludedSource::ModPath { path, require_syn_file: mod_requires_syn } => {
                let empty = BTreeSet::new();
                let child_flags = HygieneScanFlags {
                    require_syn_file: mod_requires_syn,
                    require_forbid_unsafe: false,
                    is_path_attr_mod: true,
                };
                scan_rust_file_hygiene(repo_root, &path, child_flags, &empty, visited, violations)?;
            }
        }
    }
    Ok(())
}

fn is_include_macro_invocation(before: &[TokenTree], name: &proc_macro2::Ident) -> bool {
    if unraw_ident(name) != "include" {
        return false;
    }
    if !ends_with_double_colon(before) {
        return true;
    }
    let prefix = &before[..before.len() - 2];
    match prefix {
        [.., TokenTree::Ident(ns)] => matches!(unraw_ident(ns).as_str(), "core" | "std"),
        _ => false,
    }
}

#[derive(Clone, Copy)]
struct IncludeScanContext<'a> {
    file_dir: &'a Path,
    manifest_dir: Option<&'a Path>,
    path_attr_dir: &'a Path,
    submod_dir: &'a Path,
    in_macro: bool,
}

fn collect_inline_mod_sources(
    mod_name: &proc_macro2::Ident,
    body: &proc_macro2::Group,
    pending_mod_paths: &mut Vec<String>,
    ctx: IncludeScanContext<'_>,
    out: &mut Vec<IncludedSource>,
) {
    let mod_ident = unraw_ident(mod_name);
    let inner_dir = pending_mod_paths
        .last()
        .map_or_else(|| ctx.submod_dir.join(&mod_ident), |rel| ctx.path_attr_dir.join(rel));
    pending_mod_paths.clear();
    let inner_ctx = IncludeScanContext {
        file_dir: ctx.file_dir,
        manifest_dir: ctx.manifest_dir,
        path_attr_dir: &inner_dir,
        submod_dir: &inner_dir,
        in_macro: ctx.in_macro,
    };
    collect_included_sources(body.stream(), inner_ctx, out);
}

fn collect_included_sources(
    stream: TokenStream,
    ctx: IncludeScanContext<'_>,
    out: &mut Vec<IncludedSource>,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut idx = 0;
    let mut pending_mod_paths: Vec<String> = Vec::new();

    while idx < tokens.len() {
        match &tokens[idx..] {
            [TokenTree::Punct(p), TokenTree::Group(group), ..]
                if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
            {
                if let Ok(meta) = syn::parse2::<syn::Meta>(group.stream()) {
                    extract_unconditional_mod_path_attrs(&meta, &mut pending_mod_paths);
                }
                idx += 2;
                continue;
            }
            [TokenTree::Punct(p), TokenTree::Punct(bang), TokenTree::Group(_), ..]
                if p.as_char() == '#' && bang.as_char() == '!' =>
            {
                idx += 3;
                continue;
            }
            [TokenTree::Ident(name), TokenTree::Punct(bang), TokenTree::Group(group), ..]
                if bang.as_char() == '!' =>
            {
                pending_mod_paths.clear();
                if !matches!(unraw_ident(name).as_str(), "stringify" | "concat") {
                    if is_include_macro_invocation(&tokens[..idx], name) {
                        if let Some(rel) = eval_static_str_tokens(group.stream(), ctx.manifest_dir)
                        {
                            out.push(IncludedSource::Include(ctx.file_dir.join(rel)));
                        }
                    } else {
                        let macro_ctx = IncludeScanContext { in_macro: true, ..ctx };
                        collect_included_sources(group.stream(), macro_ctx, out);
                    }
                }
                idx += 3;
                continue;
            }
            [TokenTree::Ident(kw), TokenTree::Ident(_), TokenTree::Punct(semi), ..]
                if kw == "mod" && semi.as_char() == ';' =>
            {
                for rel in pending_mod_paths.drain(..) {
                    out.push(IncludedSource::ModPath {
                        path: ctx.path_attr_dir.join(&rel),
                        require_syn_file: !ctx.in_macro,
                    });
                }
                idx += 3;
                continue;
            }
            [TokenTree::Ident(kw), TokenTree::Ident(mod_name), TokenTree::Group(body), ..]
                if kw == "mod" && body.delimiter() == Delimiter::Brace =>
            {
                collect_inline_mod_sources(mod_name, body, &mut pending_mod_paths, ctx, out);
                idx += 3;
                continue;
            }
            [TokenTree::Ident(vis), ..]
                if matches!(unraw_ident(vis).as_str(), "pub" | "unsafe") =>
            {
                if vis == "pub"
                    && matches!(
                        tokens.get(idx + 1),
                        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis
                    )
                {
                    idx += 2;
                    continue;
                }
            }
            [TokenTree::Group(group), ..] => {
                pending_mod_paths.clear();
                collect_included_sources(group.stream(), ctx, out);
            }
            _ => {
                pending_mod_paths.clear();
            }
        }
        idx += 1;
    }
}

fn scan_stream_hygiene(
    stream: &TokenStream,
    require_syn_file: bool,
    require_forbid_unsafe: bool,
    inherited_namespaces: &BTreeSet<String>,
) -> Result<(BTreeSet<String>, Vec<String>), String> {
    let mut violations = Vec::new();
    if require_syn_file {
        let parsed = syn::parse2::<syn::File>(stream.clone())
            .map_err(|err| format!("failed to parse Rust AST: {err}"))?;
        if require_forbid_unsafe && !file_has_forbid_unsafe_code(&parsed) {
            violations
                .push("missing crate-root `#![forbid(unsafe_code)]` inner attribute".to_owned());
        }
    }

    let verus_namespaces = collect_verus_namespaces(stream.clone(), inherited_namespaces);
    scan_code_tokens(
        stream.clone(),
        TokenScope::TopLevel,
        false,
        &verus_namespaces,
        &mut violations,
    );
    Ok((verus_namespaces, violations))
}

#[cfg(test)]
pub(crate) fn find_rust_hygiene_violations(source: &str) -> Result<Vec<String>, String> {
    let stream =
        TokenStream::from_str(source).map_err(|err| format!("failed to lex Rust source: {err}"))?;
    let (_, violations) = scan_stream_hygiene(&stream, true, false, &BTreeSet::new())?;
    Ok(violations)
}

fn flatten_use_tree_for_namespaces(
    tree: &syn::UseTree,
    prefix: &[String],
    out: &mut Vec<(Vec<String>, String)>,
) {
    match tree {
        syn::UseTree::Path(node) => {
            let mut next = prefix.to_vec();
            next.push(unraw_ident(&node.ident));
            flatten_use_tree_for_namespaces(&node.tree, &next, out);
        }
        syn::UseTree::Name(node) => {
            let name = unraw_ident(&node.ident);
            let mut full = prefix.to_vec();
            if name != "self" {
                full.push(name.clone());
            }
            if let Some(last) = full.last() {
                let local = if name == "self" { last.clone() } else { name };
                out.push((full, local));
            }
        }
        syn::UseTree::Rename(node) => {
            let alias = unraw_ident(&node.rename);
            if alias == "_" {
                return;
            }
            let name = unraw_ident(&node.ident);
            let mut full = prefix.to_vec();
            if name != "self" {
                full.push(name);
            }
            if !full.is_empty() {
                out.push((full, alias));
            }
        }
        syn::UseTree::Glob(_) => {}
        syn::UseTree::Group(group) => {
            for item in &group.items {
                flatten_use_tree_for_namespaces(item, prefix, out);
            }
        }
    }
}

fn collect_namespace_bindings(stream: TokenStream, out: &mut Vec<(Vec<String>, String)>) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut i = 0;
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Ident(id) if id == "use" => {
                if let Some(semi_rel) = tokens[i + 1..]
                    .iter()
                    .position(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ';'))
                {
                    let end = i + 1 + semi_rel;
                    let stmt_stream: TokenStream = tokens[i..=end].iter().cloned().collect();
                    if let Ok(item_use) = syn::parse2::<syn::ItemUse>(stmt_stream) {
                        flatten_use_tree_for_namespaces(&item_use.tree, &[], out);
                    }
                    i = end + 1;
                    continue;
                }
            }
            TokenTree::Ident(id) if id == "extern" => {
                if let Some(TokenTree::Ident(next)) = tokens.get(i + 1)
                    && next == "crate"
                    && let Some(semi_rel) = tokens[i + 2..]
                        .iter()
                        .position(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ';'))
                {
                    let end = i + 2 + semi_rel;
                    let stmt_stream: TokenStream = tokens[i..=end].iter().cloned().collect();
                    if let Ok(ext) = syn::parse2::<syn::ItemExternCrate>(stmt_stream)
                        && let Some((_, alias_ident)) = &ext.rename
                    {
                        let alias = unraw_ident(alias_ident);
                        if alias != "_" {
                            out.push((vec![unraw_ident(&ext.ident)], alias));
                        }
                    }
                    i = end + 1;
                    continue;
                }
            }
            TokenTree::Group(group) => {
                collect_namespace_bindings(group.stream(), out);
            }
            _ => {}
        }
        i += 1;
    }
}

fn collect_verus_namespaces(
    stream: TokenStream,
    inherited_namespaces: &BTreeSet<String>,
) -> BTreeSet<String> {
    let mut bindings = Vec::new();
    collect_namespace_bindings(stream, &mut bindings);
    let mut namespaces: BTreeSet<String> =
        ["vstd", "verus_builtin", "builtin", "prelude", "pervasive"]
            .into_iter()
            .map(str::to_owned)
            .collect();
    namespaces.extend(inherited_namespaces.iter().cloned());
    loop {
        let prev_len = namespaces.len();
        for (path, alias) in &bindings {
            if path.iter().any(|seg| namespaces.contains(seg)) {
                namespaces.insert(alias.clone());
            }
        }
        if namespaces.len() == prev_len {
            break;
        }
    }
    namespaces
}

fn ends_with_double_colon(tokens: &[TokenTree]) -> bool {
    matches!(
        tokens,
        [.., TokenTree::Punct(p1), TokenTree::Punct(p2)]
            if p1.as_char() == ':' && p2.as_char() == ':'
    )
}

fn is_allowed_admit_position(
    before: &[TokenTree],
    verus_namespaces: &BTreeSet<String>,
    in_macro_arg: bool,
) -> bool {
    match before.last() {
        Some(TokenTree::Punct(p)) if p.as_char() == '.' => return true,
        Some(TokenTree::Ident(prev)) if prev == "fn" => return true,
        Some(TokenTree::Ident(prev)) if prev == "mod" && !in_macro_arg => return true,
        _ => {}
    }

    if !ends_with_double_colon(before) {
        return false;
    }

    let mut cursor = before.len() - 2;
    let mut has_angle_qualifier = false;
    if matches!(before[..cursor].last(), Some(TokenTree::Punct(p)) if p.as_char() == '>') {
        let mut depth: usize = 0;
        let mut found_open = false;
        while cursor > 0 {
            cursor -= 1;
            if let TokenTree::Punct(p) = &before[cursor] {
                if p.as_char() == '>' {
                    depth += 1;
                } else if p.as_char() == '<' {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        found_open = true;
                        break;
                    }
                }
            }
        }
        if !found_open {
            return false;
        }
        has_angle_qualifier = true;
        if ends_with_double_colon(&before[..cursor]) {
            cursor -= 2;
        }
    }

    let mut path_segs = Vec::new();
    while cursor > 0 {
        let Some(TokenTree::Ident(seg)) = before.get(cursor - 1) else {
            break;
        };
        path_segs.push(unraw_ident(seg));
        cursor -= 1;
        if ends_with_double_colon(&before[..cursor]) {
            cursor -= 2;
        } else {
            break;
        }
    }
    path_segs.reverse();

    if path_segs.iter().any(|seg| verus_namespaces.contains(seg)) {
        return false;
    }

    if has_angle_qualifier {
        return true;
    }

    path_segs.last().is_some_and(|seg| seg.as_bytes().first().is_some_and(u8::is_ascii_uppercase))
}

fn is_coverage_mode_group(group: &proc_macro2::Group) -> bool {
    if group.delimiter() != Delimiter::Parenthesis {
        return false;
    }
    let inner: Vec<TokenTree> = group.stream().into_iter().collect();
    matches!(
        inner.as_slice(),
        [TokenTree::Ident(arg)] if matches!(unraw_ident(arg).as_str(), "off" | "on")
    )
}

fn group_contains_colon(group: &proc_macro2::Group) -> bool {
    group.stream().into_iter().any(|tt| matches!(tt, TokenTree::Punct(p) if p.as_char() == ':'))
}

fn check_verifier_directive(
    id: &proc_macro2::Ident,
    before: &[TokenTree],
    after: &[TokenTree],
    in_attribute: bool,
    violations: &mut Vec<String>,
) -> usize {
    if !in_attribute
        && (matches!(before.last(), Some(TokenTree::Punct(p)) if p.as_char() == '.')
            || matches!(before.last(), Some(TokenTree::Ident(prev)) if prev == "fn"))
    {
        return 0;
    }
    let line = id.span().start().line;
    match after {
        [TokenTree::Punct(p1), TokenTree::Punct(p2), TokenTree::Ident(dir), rest @ ..]
            if p1.as_char() == ':' && p2.as_char() == ':' =>
        {
            if !in_attribute
                && matches!(
                    rest.first(),
                    Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis
                )
            {
                return 0;
            }
            let dir_name = unraw_ident(dir);
            if ForbiddenVerifierDirective::parse(&dir_name).is_ok() {
                violations
                    .push(format!("line {line}: forbidden Verus directive `verifier::{dir_name}`"));
            }
            3
        }
        [TokenTree::Group(group), ..] if group.delimiter() == Delimiter::Parenthesis => {
            if !in_attribute && group_contains_colon(group) {
                return 0;
            }
            for inner in group.stream() {
                if let TokenTree::Ident(dir) = inner {
                    let dir_name = unraw_ident(&dir);
                    if ForbiddenVerifierDirective::parse(&dir_name).is_ok() {
                        let dir_line = dir.span().start().line;
                        violations.push(format!(
                            "line {dir_line}: forbidden Verus directive `verifier::{dir_name}`"
                        ));
                    }
                }
            }
            1
        }
        _ => 0,
    }
}

fn split_trait_header_and_body(
    after_trait: &[TokenTree],
) -> Option<(&[TokenTree], &proc_macro2::Group, &[TokenTree])> {
    if !matches!(after_trait.first(), Some(TokenTree::Ident(_))) {
        return None;
    }
    let mut angle_depth: usize = 0;
    let mut prev_dash = false;
    for (idx, tok) in after_trait.iter().enumerate().skip(1) {
        match tok {
            TokenTree::Punct(p) if p.as_char() == '<' => {
                angle_depth += 1;
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == '>' => {
                if !prev_dash {
                    angle_depth = angle_depth.saturating_sub(1);
                }
                prev_dash = false;
            }
            TokenTree::Punct(p) if p.as_char() == ';' => return None,
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace && angle_depth == 0 => {
                return Some((&after_trait[..idx], g, &after_trait[idx + 1..]));
            }
            TokenTree::Punct(p) => prev_dash = p.as_char() == '-',
            _ => prev_dash = false,
        }
    }
    None
}

fn token_continues_spec_decl(next: Option<&TokenTree>) -> bool {
    match next {
        Some(TokenTree::Punct(p)) => matches!(
            p.as_char(),
            ';' | ','
                | ':'
                | '.'
                | '@'
                | '?'
                | '+'
                | '-'
                | '*'
                | '/'
                | '%'
                | '&'
                | '|'
                | '^'
                | '='
                | '!'
                | '<'
                | '>'
        ),
        Some(TokenTree::Group(_)) => true,
        Some(TokenTree::Ident(next_id)) => matches!(
            unraw_ident(next_id).as_str(),
            "recommends"
                | "decreases"
                | "when"
                | "via"
                | "where"
                | "requires"
                | "ensures"
                | "returns"
                | "default_ensures"
                | "opens_invariants"
                | "no_unwind"
                | "else"
                | "is"
                | "matches"
                | "as"
                | "by"
                | "with"
                | "atomic"
        ),
        _ => false,
    }
}

fn has_bodiless_spec_fn(after_spec: &[TokenTree]) -> bool {
    let tail = match after_spec {
        [TokenTree::Ident(next), rest @ ..] if unraw_ident(next) == "fn" => rest,
        [TokenTree::Group(g), TokenTree::Ident(next), rest @ ..]
            if g.delimiter() == Delimiter::Parenthesis && unraw_ident(next) == "fn" =>
        {
            rest
        }
        _ => return false,
    };
    for (idx, tok) in tail.iter().enumerate() {
        match tok {
            TokenTree::Punct(p) if p.as_char() == ';' => return true,
            TokenTree::Group(g)
                if g.delimiter() == Delimiter::Brace
                    && !token_continues_spec_decl(tail.get(idx + 1)) =>
            {
                return false;
            }
            _ => {}
        }
    }
    false
}

fn check_forbidden_ident_token(
    id: &proc_macro2::Ident,
    before: &[TokenTree],
    after: &[TokenTree],
    scope: TokenScope,
    in_macro_arg: bool,
    verus_namespaces: &BTreeSet<String>,
    violations: &mut Vec<String>,
) -> usize {
    let name = unraw_ident(id);
    let line = id.span().start().line;
    match name.as_str() {
        "coverage" if scope == TokenScope::Attribute => {
            if matches!(
                after.first(),
                Some(TokenTree::Group(group)) if group.delimiter() == Delimiter::Parenthesis
            ) {
                violations.push(format!("line {line}: forbidden `coverage(...)` attribute"));
                return 1;
            }
            0
        }
        "coverage" if in_macro_arg => {
            if !matches!(before.last(), Some(TokenTree::Punct(p)) if p.as_char() == '.')
                && !matches!(before.last(), Some(TokenTree::Ident(prev)) if prev == "fn")
                && matches!(after.first(), Some(TokenTree::Group(group)) if is_coverage_mode_group(group))
            {
                violations.push(format!("line {line}: forbidden `coverage(...)` attribute"));
                return 1;
            }
            0
        }
        "verifier" if scope == TokenScope::Attribute || in_macro_arg => {
            check_verifier_directive(id, before, after, scope == TokenScope::Attribute, violations)
        }
        "admit" if !is_allowed_admit_position(before, verus_namespaces, in_macro_arg) => {
            violations.push(format!("line {line}: forbidden Verus soundness escape `admit`"));
            0
        }
        "assume" | "uninterp" | "fndecl" | "inline_air_stmt" => {
            violations.push(format!("line {line}: forbidden Verus soundness escape `{name}`"));
            0
        }
        "verus_verify" => {
            violations
                .push(format!("line {line}: forbidden Verus attribute or import `verus_verify`"));
            0
        }
        "exec_spec_unverified" => {
            violations
                .push(format!("line {line}: forbidden Verus TCB bypass `exec_spec_unverified`"));
            0
        }
        "axiom" => {
            if let Some(TokenTree::Ident(next)) = after.first() {
                let next_name = unraw_ident(next);
                if matches!(next_name.as_str(), "fn" | "proof" | "spec" | "broadcast") {
                    violations.push(format!(
                        "line {line}: forbidden Verus soundness escape `axiom {next_name}`"
                    ));
                }
            }
            0
        }
        "spec" if scope == TokenScope::TopLevel => {
            if has_bodiless_spec_fn(after) {
                violations.push(format!("line {line}: forbidden bodiless non-trait `spec fn`"));
            }
            0
        }
        other if other.starts_with("assume_") => {
            violations.push(format!("line {line}: forbidden Verus soundness escape `{other}`"));
            0
        }
        _ => 0,
    }
}

fn try_scan_attribute_prefix(
    rest: &[TokenTree],
    in_macro_arg: bool,
    verus_namespaces: &BTreeSet<String>,
    violations: &mut Vec<String>,
) -> Option<usize> {
    match rest {
        [TokenTree::Punct(p), TokenTree::Group(group), ..]
            if p.as_char() == '#' && group.delimiter() == Delimiter::Bracket =>
        {
            scan_code_tokens(
                group.stream(),
                TokenScope::Attribute,
                in_macro_arg,
                verus_namespaces,
                violations,
            );
            Some(2)
        }
        [TokenTree::Punct(p), TokenTree::Punct(bang), TokenTree::Group(group), ..]
            if p.as_char() == '#'
                && bang.as_char() == '!'
                && group.delimiter() == Delimiter::Bracket =>
        {
            scan_code_tokens(
                group.stream(),
                TokenScope::Attribute,
                in_macro_arg,
                verus_namespaces,
                violations,
            );
            Some(3)
        }
        _ => None,
    }
}

fn scan_code_tokens(
    stream: TokenStream,
    scope: TokenScope,
    in_macro_arg: bool,
    verus_namespaces: &BTreeSet<String>,
    violations: &mut Vec<String>,
) {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut idx = 0;

    while idx < tokens.len() {
        let rest = &tokens[idx..];
        if let Some(advance) =
            try_scan_attribute_prefix(rest, in_macro_arg, verus_namespaces, violations)
        {
            idx += advance;
            continue;
        }

        let before = &tokens[..idx];
        let after = &tokens[idx + 1..];
        let nested_scope = if scope == TokenScope::Attribute {
            TokenScope::Attribute
        } else {
            TokenScope::TopLevel
        };

        if scope != TokenScope::Attribute
            && let [TokenTree::Ident(mac_name), TokenTree::Punct(bang), TokenTree::Group(group), ..] =
                rest
            && bang.as_char() == '!'
        {
            let _ = check_forbidden_ident_token(
                mac_name,
                before,
                after,
                scope,
                in_macro_arg,
                verus_namespaces,
                violations,
            );
            scan_code_tokens(group.stream(), nested_scope, true, verus_namespaces, violations);
            idx += 3;
            continue;
        }

        match &tokens[idx] {
            TokenTree::Ident(id) => {
                if scope != TokenScope::Attribute
                    && id == "trait"
                    && let Some((header, body, tail)) = split_trait_header_and_body(after)
                {
                    let header_stream: TokenStream = header.iter().cloned().collect();
                    scan_code_tokens(
                        header_stream,
                        TokenScope::TopLevel,
                        in_macro_arg,
                        verus_namespaces,
                        violations,
                    );
                    scan_code_tokens(
                        body.stream(),
                        TokenScope::TraitBody,
                        in_macro_arg,
                        verus_namespaces,
                        violations,
                    );
                    idx = tokens.len() - tail.len();
                    continue;
                }
                let consumed = check_forbidden_ident_token(
                    id,
                    before,
                    after,
                    scope,
                    in_macro_arg,
                    verus_namespaces,
                    violations,
                );
                idx += consumed;
            }
            TokenTree::Group(group) => {
                scan_code_tokens(
                    group.stream(),
                    nested_scope,
                    in_macro_arg,
                    verus_namespaces,
                    violations,
                );
            }
            TokenTree::Punct(_) | TokenTree::Literal(_) => {}
        }
        idx += 1;
    }
}

pub(crate) fn parse_workspace_dependencies(root_cargo_toml: &str) -> Result<toml::Table, String> {
    let parsed: toml::Table = toml::from_str(root_cargo_toml)
        .map_err(|err| format!("failed to parse workspace Cargo.toml: {err}"))?;
    let deps = parsed
        .get("workspace")
        .and_then(toml::Value::as_table)
        .and_then(|ws| ws.get("dependencies"))
        .and_then(toml::Value::as_table)
        .cloned()
        .unwrap_or_default();
    Ok(deps)
}

fn path_targets_symbiote_crate(raw_path: &str) -> bool {
    let normalized = raw_path.replace('\\', "/");
    Path::new(&normalized)
        .components()
        .filter_map(|comp| match comp {
            std::path::Component::Normal(seg) => seg.to_str(),
            _ => None,
        })
        .next_back()
        .is_some_and(|leaf| leaf.starts_with("symbiote-"))
}

fn check_dep_spec_forbidden(
    dep_key: &str,
    dep_val: &toml::Value,
    workspace_deps: &toml::Table,
    allow_workspace_lookup: bool,
) -> Option<String> {
    if dep_key.starts_with("symbiote-") {
        return Some(dep_key.to_owned());
    }
    let spec = dep_val.as_table()?;
    if let Some(pkg) = spec.get("package").and_then(toml::Value::as_str)
        && pkg.starts_with("symbiote-")
    {
        return Some(format!("{dep_key} (package = {pkg})"));
    }
    if let Some(path) = spec.get("path").and_then(toml::Value::as_str)
        && path_targets_symbiote_crate(path)
    {
        return Some(format!("{dep_key} (path = {path})"));
    }
    if allow_workspace_lookup
        && spec.get("workspace").and_then(toml::Value::as_bool) == Some(true)
        && let Some(ws_val) = workspace_deps.get(dep_key)
    {
        return check_dep_spec_forbidden(dep_key, ws_val, workspace_deps, false)
            .map(|reason| format!("{reason} via workspace"));
    }
    None
}

fn check_dep_tables_forbidden(table: &toml::Table, workspace_deps: &toml::Table) -> Option<String> {
    for &section in domain::DepSection::members() {
        let Some(deps) = table.get(section.as_str()).and_then(toml::Value::as_table) else {
            continue;
        };
        for (dep_key, dep_val) in deps {
            if let Some(found) = check_dep_spec_forbidden(dep_key, dep_val, workspace_deps, true) {
                return Some(found);
            }
        }
    }
    None
}

pub(crate) fn find_forbidden_tier0_manifest_dep(
    cargo_toml: &str,
    workspace_deps: &toml::Table,
) -> Result<Option<String>, String> {
    let parsed: toml::Table =
        toml::from_str(cargo_toml).map_err(|err| format!("invalid Cargo.toml: {err}"))?;
    if let Some(found) = check_dep_tables_forbidden(&parsed, workspace_deps) {
        return Ok(Some(found));
    }
    if let Some(targets) = parsed.get("target").and_then(toml::Value::as_table) {
        for target_val in targets.values() {
            if let Some(target_tbl) = target_val.as_table()
                && let Some(found) = check_dep_tables_forbidden(target_tbl, workspace_deps)
            {
                return Ok(Some(found));
            }
        }
    }
    Ok(None)
}

const TIER0_CRATES: &[(&str, &[&str])] = &[
    (
        "symbiote-petri",
        &[
            "session",
            "revision",
            "context",
            "capability",
            "executor",
            "scheduler",
            "coordinator",
            "job",
            "event_log",
            "llm",
            "agent",
            "prompt",
            "provider",
            "worker",
            "adapter",
            "steering",
            "guidance",
            "artifact",
            "reconcile",
            "orphan",
            "cgroup",
            "worktree",
            "atlas",
            "plan",
        ],
    ),
    (
        "symbiote-event-log",
        &[
            "petri",
            "workflow",
            "session",
            "revision",
            "context",
            "capability",
            "executor",
            "scheduler",
            "coordinator",
            "job",
            "llm",
            "agent",
            "prompt",
            "provider",
            "worker",
            "adapter",
            "steering",
            "guidance",
            "artifact",
            "reconcile",
            "orphan",
            "cgroup",
            "worktree",
            "atlas",
            "plan",
        ],
    ),
    (
        "symbiote-context",
        &[
            "petri",
            "workflow",
            "session",
            "revision",
            "executor",
            "scheduler",
            "coordinator",
            "job",
            "event_log",
            "llm",
            "agent",
            "prompt",
            "provider",
            "worker",
            "adapter",
            "steering",
            "guidance",
            "artifact",
            "reconcile",
            "orphan",
            "cgroup",
            "worktree",
            "atlas",
            "plan",
        ],
    ),
];

pub(crate) fn check_tier0_isolation(repo_root: &Path) -> Result<(), String> {
    let root_manifest_path = repo_root.join("Cargo.toml");
    let workspace_deps = if root_manifest_path.is_file() {
        let root_toml = fs::read_to_string(&root_manifest_path)
            .map_err(|err| format!("failed to read `{}`: {err}", root_manifest_path.display()))?;
        parse_workspace_dependencies(&root_toml)?
    } else {
        toml::Table::new()
    };

    for (crate_name, banned_words) in TIER0_CRATES {
        let crate_dir = repo_root.join("crates").join(crate_name);
        if !crate_dir.is_dir() {
            continue;
        }
        let cargo_toml = fs::read_to_string(crate_dir.join("Cargo.toml"))
            .map_err(|err| format!("failed to read Cargo.toml for `{crate_name}`: {err}"))?;
        if let Some(dep) = find_forbidden_tier0_manifest_dep(&cargo_toml, &workspace_deps)
            .map_err(|err| format!("failed to parse Cargo.toml for `{crate_name}`: {err}"))?
        {
            return Err(format!("Tier 0 crate `{crate_name}` must not depend on `{dep}`"));
        }

        let mut src_files = Vec::new();
        collect_files(&crate_dir.join("src"), &mut src_files)?;
        for file in src_files {
            if file.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let content = fs::read_to_string(&file)
                .map_err(|err| format!("failed to read `{}`: {err}", file.display()))?;
            for word in *banned_words {
                if contains_identifier_word(&content, word) {
                    return Err(format!(
                        "Tier 0 vocabulary leak: `{word}` found in `{}`",
                        file.display()
                    ));
                }
            }
        }
    }
    Ok(())
}

fn split_identifier_words(ident: &str, keep_acronym_plural_s: bool) -> Vec<String> {
    let mut words = Vec::new();
    for part in ident.split('_') {
        if part.is_empty() {
            continue;
        }
        let bytes = part.as_bytes();
        let mut start = 0usize;
        for i in 1..bytes.len() {
            let prev = bytes[i - 1];
            let curr = bytes[i];
            let next = bytes.get(i + 1).copied();
            let lower_or_digit_to_upper =
                (prev.is_ascii_lowercase() || prev.is_ascii_digit()) && curr.is_ascii_uppercase();
            let is_acronym_plural_s = keep_acronym_plural_s
                && next == Some(b's')
                && bytes.get(i + 2).is_none_or(|b| !b.is_ascii_lowercase());
            let acronym_end = prev.is_ascii_uppercase()
                && curr.is_ascii_uppercase()
                && next.is_some_and(|n| n.is_ascii_lowercase())
                && !is_acronym_plural_s;
            if lower_or_digit_to_upper || acronym_end {
                words.push(part[start..i].to_ascii_lowercase());
                start = i;
            }
        }
        words.push(part[start..].to_ascii_lowercase());
    }
    words
}

fn words_match_needle(words: &[String], prefix_needles: &[String], last_needle: &str) -> bool {
    let window_len = prefix_needles.len() + 1;
    words.windows(window_len).any(|window| {
        &window[..prefix_needles.len()] == prefix_needles
            && word_matches_stem(&window[prefix_needles.len()], last_needle)
    })
}

fn word_matches_stem(word: &str, stem: &str) -> bool {
    if word == stem {
        return true;
    }
    if let Some(stem_prefix) = stem.strip_suffix('y')
        && stem_prefix
            .bytes()
            .last()
            .is_some_and(|b| !matches!(b, b'a' | b'e' | b'i' | b'o' | b'u'))
        && word.strip_suffix("ies") == Some(stem_prefix)
    {
        return true;
    }
    if (stem.ends_with('s')
        || stem.ends_with('x')
        || stem.ends_with('z')
        || stem.ends_with("ch")
        || stem.ends_with("sh"))
        && word.strip_suffix("es") == Some(stem)
    {
        return true;
    }
    word.strip_suffix('s') == Some(stem)
}

pub(crate) fn contains_identifier_word(haystack: &str, needle: &str) -> bool {
    let needle_words = split_identifier_words(needle, false);
    let Some((last_needle, prefix_needles)) = needle_words.split_last() else {
        return false;
    };
    for m in ASCII_IDENT_RUN_RE.find_iter(haystack) {
        let ident = m.as_str();
        let standard = split_identifier_words(ident, false);
        if words_match_needle(&standard, prefix_needles, last_needle) {
            return true;
        }
        let acronym_plural = split_identifier_words(ident, true);
        if acronym_plural != standard
            && words_match_needle(&acronym_plural, prefix_needles, last_needle)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
#[path = "../tests/unit/hygiene.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/hygiene.rs"]
mod proptests;
