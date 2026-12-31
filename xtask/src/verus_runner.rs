//! Verus formal verification discovery, obligation floors, and execution
//! (`cargo xtask verus`).

use std::collections::BTreeMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use proc_macro2::{Delimiter, Spacing, TokenTree};
use regex_lite::Regex;
use yaml_rust2::YamlLoader;

use crate::ci_telemetry::CiTelemetryRecorder;
use crate::domain::GateKind;
use crate::runner::{
    NullStdinCommand, discover_package_dirs, parse_manifest_table, table_has_feature,
    table_has_verus_verify, table_package_name,
};

// Intentionally unanchored extractor for the pinned Verus release download URL
// in `.github/workflows/ci.yml`.
static CI_VERUS_PIN_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(
        r"verus-lang/verus/releases/download/release/([0-9A-Za-z._]{1,64})/verus-([0-9A-Za-z._]{1,64})-",
    )
    .expect("CI_VERUS_PIN_RE must compile")
});

// Anchored line matcher for `verus --version` output (`  Version: <ver>`).
static VERUS_CLI_VERSION_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"(?m)^[ \t]*Version:[ \t]*([0-9A-Za-z._-]{1,64})[ \t]*$")
        .expect("VERUS_CLI_VERSION_RE must compile")
});

// Anchored line matcher for Verus verification summaries
// (`verification results:: <verified> verified, <errors> errors`).
static VERUS_RESULTS_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(
        r"(?m)^[ \t]*verification results::[ \t]*([0-9]{1,9})[ \t]+verified,[ \t]*([0-9]{1,9})[ \t]+errors[ \t]*$",
    )
    .expect("VERUS_RESULTS_RE must compile")
});

/// Per-package Verus verified-obligation minimum floor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct VerusObligationFloor {
    /// Cargo package name (`[package].name`).
    pub(crate) package: &'static str,
    /// Minimum verified obligation count required under base `verus` features.
    pub(crate) min_verified: usize,
    /// Optional higher floor when the non-default `routing` feature is enabled.
    pub(crate) routing_min_verified: Option<usize>,
}

/// Checked-in per-package Verus verified-obligation minimum floors across all
/// 16 verified packages (`crates/*`, `apps/symbiote`, and `xtask`).
///
/// Enforced as `verified >= floor` so parallel additions pass cleanly while
/// proof deletions or regressions fail `cargo xtask verus` closed.
pub(crate) const VERUS_OBLIGATION_FLOORS: &[VerusObligationFloor] = &[
    VerusObligationFloor { package: "symbiote", min_verified: 583, routing_min_verified: None },
    VerusObligationFloor {
        package: "symbiote-adapter-cli",
        min_verified: 706,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-adapter-llm",
        min_verified: 298,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-atlas",
        min_verified: 59,
        routing_min_verified: Some(223),
    },
    VerusObligationFloor {
        package: "symbiote-babl",
        min_verified: 589,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-babl-runner",
        min_verified: 818,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-context",
        min_verified: 103,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-event-log",
        min_verified: 107,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-kernel",
        min_verified: 711,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-petri",
        min_verified: 169,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-plan",
        min_verified: 341,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-provider-contract",
        min_verified: 24,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-runtime",
        min_verified: 670,
        routing_min_verified: None,
    },
    VerusObligationFloor {
        package: "symbiote-scheduler",
        min_verified: 167,
        routing_min_verified: None,
    },
    VerusObligationFloor { package: "symbiote-sim", min_verified: 154, routing_min_verified: None },
    VerusObligationFloor { package: "xtask", min_verified: 1030, routing_min_verified: None },
];

/// Reviewed snapshot entry for an exported verified helper's `ensures` clause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExportedHelperEnsures {
    /// Repository-relative path to the Rust source file.
    pub(crate) rel_path: &'static str,
    /// Exported (`pub` or `pub(crate)`) verified exec function identifier.
    pub(crate) fn_name: &'static str,
    /// Canonicalized `ensures` token stream snapshot.
    pub(crate) ensures: &'static str,
}

pub(crate) fn required_verus_obligation_floor(pkg: &str, features: &str) -> Result<usize, String> {
    let entry = VERUS_OBLIGATION_FLOORS.iter().find(|entry| entry.package == pkg).ok_or_else(
        || {
            format!(
                "no checked-in Verus verified-obligation floor for package `{pkg}`; add an entry to `VERUS_OBLIGATION_FLOORS`"
            )
        },
    )?;
    let has_routing = features.split(',').any(|feat| feat.trim() == "routing");
    Ok(if has_routing {
        entry.routing_min_verified.unwrap_or(entry.min_verified)
    } else {
        entry.min_verified
    })
}

fn parse_ascii_digits(raw: &str) -> usize {
    let mut acc = 0usize;
    for b in raw.bytes() {
        acc = acc.saturating_mul(10).saturating_add(usize::from(b.saturating_sub(b'0')));
    }
    acc
}

pub(crate) fn parse_verus_verified_count(
    stdout: &str,
    pkg: &str,
    features: &str,
) -> Result<usize, String> {
    let mut matched = false;
    let mut total_verified = 0usize;
    for caps in VERUS_RESULTS_RE.captures_iter(stdout) {
        let verified = parse_ascii_digits(&caps[1]);
        let errors = parse_ascii_digits(&caps[2]);
        if errors != 0 {
            return Err(format!(
                "Verus reported {errors} verification error(s) for `{pkg}` (`{features}`)"
            ));
        }
        total_verified = total_verified.saturating_add(verified);
        matched = true;
    }
    if !matched {
        return Err(format!(
            "missing Verus `verification results:: <N> verified, 0 errors` output for `{pkg}` (`{features}`)"
        ));
    }
    Ok(total_verified)
}

pub(crate) fn check_verus_obligation_floor(
    pkg: &str,
    features: &str,
    stdout: &str,
) -> Result<(usize, usize), String> {
    let floor = required_verus_obligation_floor(pkg, features)?;
    let verified = parse_verus_verified_count(stdout, pkg, features)?;
    if verified < floor {
        return Err(format!(
            "Verus verified-obligation regression for `{pkg}` (`{features}`): verified {verified} < floor {floor}"
        ));
    }
    Ok((verified, floor))
}

fn is_ident(tt: &TokenTree, expected: &str) -> bool {
    matches!(tt, TokenTree::Ident(id) if id == expected)
}

fn push_canonical_tokens(tokens: &[TokenTree], out: &mut String) {
    let mut needs_space = false;
    for tt in tokens {
        if needs_space {
            out.push(' ');
        }
        match tt {
            TokenTree::Group(group) => {
                let (open, close) = match group.delimiter() {
                    Delimiter::Parenthesis => ('(', ')'),
                    Delimiter::Brace => ('{', '}'),
                    Delimiter::Bracket | Delimiter::None => ('[', ']'),
                };
                out.push(open);
                let inner: Vec<TokenTree> = group.stream().into_iter().collect();
                push_canonical_tokens(&inner, out);
                out.push(close);
                needs_space = true;
            }
            TokenTree::Punct(punct) => {
                out.push(punct.as_char());
                needs_space = punct.spacing() == Spacing::Alone;
            }
            TokenTree::Ident(ident) => {
                out.push_str(&ident.to_string());
                needs_space = true;
            }
            TokenTree::Literal(lit) => {
                out.push_str(&lit.to_string());
                needs_space = true;
            }
        }
    }
}

/// Find an impl body by parsing the Rust header with an empty replacement body.
/// Also returns the tokens from the body on.
/// Earlier braces may be const arguments and the real body may contain Verus syntax.
fn impl_body(tokens: &[TokenTree]) -> Option<(syn::ItemImpl, &proc_macro2::Group, &[TokenTree])> {
    for (offset, token) in tokens.iter().enumerate() {
        if matches!(token, TokenTree::Punct(p) if p.as_char() == ';') {
            return None;
        }
        let TokenTree::Group(body) = token else {
            continue;
        };
        if body.delimiter() != Delimiter::Brace {
            continue;
        }
        let empty_body = TokenTree::Group(proc_macro2::Group::new(
            Delimiter::Brace,
            proc_macro2::TokenStream::new(),
        ));
        let header = tokens[..offset].iter().cloned().chain([empty_body]).collect();
        if let Ok(item) = syn::parse2(header) {
            return Some((item, body, &tokens[offset..]));
        }
    }
    None
}

fn collect_exported_fn_ensures(
    mut tokens: &[TokenTree],
    owner: Option<&syn::Ident>,
    out: &mut BTreeMap<String, String>,
) -> Result<(), String> {
    let mut i = 0;
    while i < tokens.len() {
        if is_ident(&tokens[i], "impl")
            && let Some((item, body, rest)) = impl_body(&tokens[i..])
        {
            // Trait methods are not exported inherent helpers.
            if item.trait_.is_none()
                && let syn::Type::Path(path) = *item.self_ty
            {
                let ty = path.path.segments.last().map(|segment| &segment.ident);
                let methods: Vec<TokenTree> = body.stream().into_iter().collect();
                collect_exported_fn_ensures(&methods, ty, out)?;
            }
            tokens = rest;
            i = 0;
            continue;
        }
        if !is_ident(&tokens[i], "pub") {
            i += 1;
            continue;
        }
        let mut cursor = i + 1;
        if tokens.get(cursor).is_some_and(
            |tt| matches!(tt, TokenTree::Group(g) if g.delimiter() == Delimiter::Parenthesis),
        ) {
            cursor += 1;
        }
        if tokens.get(cursor).is_some_and(|tt| is_ident(tt, "const")) {
            cursor += 1;
        }
        if !tokens.get(cursor).is_some_and(|tt| is_ident(tt, "fn")) {
            i += 1;
            continue;
        }
        cursor += 1;
        let Some(TokenTree::Ident(fn_ident)) = tokens.get(cursor) else {
            i = cursor;
            continue;
        };
        let fn_name = match owner {
            Some(ty) => format!("{ty}::{fn_ident}"),
            None => fn_ident.to_string(),
        };
        cursor += 1;

        let mut ensures_tokens = Vec::new();
        let mut in_ensures = false;
        let mut expecting_expr_brace = false;
        while cursor < tokens.len() {
            let tt = &tokens[cursor];
            if matches!(tt, TokenTree::Group(g) if g.delimiter() == Delimiter::Brace) {
                if in_ensures && expecting_expr_brace {
                    ensures_tokens.push(tt.clone());
                    expecting_expr_brace = false;
                    cursor += 1;
                    continue;
                }
                cursor += 1;
                break;
            }
            if is_ident(tt, "ensures") {
                in_ensures = true;
                expecting_expr_brace = false;
            } else if is_ident(tt, "decreases") || is_ident(tt, "opens_invariants") {
                in_ensures = false;
                expecting_expr_brace = false;
            } else if in_ensures {
                if is_ident(tt, "match") || is_ident(tt, "if") || is_ident(tt, "else") {
                    expecting_expr_brace = true;
                } else if matches!(tt, TokenTree::Punct(p) if p.as_char() == ',') {
                    expecting_expr_brace = false;
                }
                ensures_tokens.push(tt.clone());
            }
            cursor += 1;
        }

        let mut canonical = String::new();
        push_canonical_tokens(&ensures_tokens, &mut canonical);
        let trimmed = canonical.trim().trim_end_matches(',').trim().to_owned();
        if out.contains_key(&fn_name) {
            return Err(format!("two exported helpers have the name `{fn_name}`"));
        }
        out.insert(fn_name, trimmed);
        i = cursor;
    }
    Ok(())
}

pub(crate) fn extract_exported_helper_ensures(
    source: &str,
) -> Result<BTreeMap<String, String>, String> {
    let file =
        syn::parse_file(source).map_err(|err| format!("failed to parse Rust source: {err}"))?;
    let mut out = BTreeMap::new();
    for item in file.items {
        let syn::Item::Macro(item_macro) = item else {
            continue;
        };
        if item_macro.mac.path.segments.last().is_none_or(|seg| seg.ident != "verus") {
            continue;
        }
        let tokens: Vec<TokenTree> = item_macro.mac.tokens.into_iter().collect();
        collect_exported_fn_ensures(&tokens, None, &mut out)?;
    }
    Ok(out)
}

pub(crate) fn verify_exported_helper_ensures(
    repo_root: &Path,
    expected: &[ExportedHelperEnsures],
) -> Result<(), String> {
    let mut parsed_files: BTreeMap<&str, BTreeMap<String, String>> = BTreeMap::new();
    for entry in expected {
        if !parsed_files.contains_key(entry.rel_path) {
            let path = repo_root.join(entry.rel_path);
            let source = fs::read_to_string(&path)
                .map_err(|err| format!("failed to read `{}`: {err}", path.display()))?;
            let extracted = extract_exported_helper_ensures(&source)
                .map_err(|err| format!("in `{}`: {err}", path.display()))?;
            parsed_files.insert(entry.rel_path, extracted);
        }
        let Some(actual) = parsed_files.get(entry.rel_path).and_then(|m| m.get(entry.fn_name))
        else {
            return Err(format!(
                "missing exported verified helper `{}` in `{}`",
                entry.fn_name, entry.rel_path,
            ));
        };
        if actual != entry.ensures {
            return Err(format!(
                "weakened or modified `ensures` clause for `{}` in `{}`:\n  expected: {}\n  actual:   {}",
                entry.fn_name, entry.rel_path, entry.ensures, actual,
            ));
        }
    }
    Ok(())
}

fn extract_ci_verus_pin(ci_yml: &str) -> Result<String, String> {
    let mut pinned: Option<String> = None;
    for caps in CI_VERUS_PIN_RE.captures_iter(ci_yml) {
        let tag = &caps[1];
        let archive = &caps[2];
        if tag != archive {
            return Err(format!(
                "inconsistent Verus pin in `.github/workflows/ci.yml`: release tag `{tag}` does not match archive version `{archive}`"
            ));
        }
        if let Some(prev) = &pinned {
            if prev != tag {
                return Err(format!(
                    "conflicting Verus pins in `.github/workflows/ci.yml`: `{prev}` vs `{tag}`"
                ));
            }
        } else {
            pinned = Some(tag.to_owned());
        }
    }
    pinned.ok_or_else(|| {
        "missing pinned Verus release download URL (`verus-lang/verus/releases/download/release/<ver>/verus-<ver>-`) in `.github/workflows/ci.yml`"
            .to_owned()
    })
}

fn load_ci_verus_pin(repo_root: &Path) -> Result<String, String> {
    let ci_path = repo_root.join(".github/workflows/ci.yml");
    let content = fs::read_to_string(&ci_path).map_err(|err| {
        format!("failed to read CI Verus pin manifest `{}`: {err}", ci_path.display())
    })?;
    extract_ci_verus_pin(&content)
}

fn parse_verus_cli_version(stdout: &str) -> Option<String> {
    VERUS_CLI_VERSION_RE
        .captures(stdout)
        .and_then(|caps| caps.get(1))
        .map(|m| m.as_str().to_owned())
}

fn read_local_verus_version(dir: &Path) -> Result<String, String> {
    let version_json = dir.join("version.json");
    if version_json.is_file() {
        let raw = fs::read_to_string(&version_json)
            .map_err(|err| format!("failed to read `{}`: {err}", version_json.display()))?;
        let docs = YamlLoader::load_from_str(&raw)
            .map_err(|err| format!("failed to parse `{}`: {err}", version_json.display()))?;
        let version = docs
            .first()
            .and_then(|doc| doc["verus"]["version"].as_str())
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| {
                format!("missing non-empty `verus.version` field in `{}`", version_json.display())
            })?;
        return Ok(version.to_owned());
    }

    let verus_bin = dir.join("verus");
    if verus_bin.is_file() {
        let output = NullStdinCommand::new(&verus_bin, GateKind::LocalHelper)
            .arg("--version")
            .run_output(&format!("failed to run `{} --version`", verus_bin.display()))?;
        if !output.status.success() {
            return Err(format!(
                "`{} --version` exited with {}",
                verus_bin.display(),
                output.status
            ));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        return parse_verus_cli_version(&stdout).ok_or_else(|| {
            format!(
                "could not parse `Version:` line from `{} --version` output",
                verus_bin.display()
            )
        });
    }

    Err(format!(
        "cannot verify Verus version in `{}`: neither `version.json` nor `verus` binary found",
        dir.display()
    ))
}

fn validate_verus_dir_version(dir: &Path, pinned_version: &str) -> Result<PathBuf, String> {
    let canonical = crate::canonical_or_original(dir);
    let local_version = read_local_verus_version(&canonical)?;
    if local_version != pinned_version {
        return Err(format!(
            "local Verus version mismatch in `{}`: found `{local_version}`, but `.github/workflows/ci.yml` pins `{pinned_version}` (install Verus `{pinned_version}` under `.tools/` or point `VERUS_BIN_DIR` to a matching binary)",
            canonical.display(),
        ));
    }
    Ok(canonical)
}

fn local_verus_dir(root: &Path) -> Option<PathBuf> {
    ["verus-arm64-macos", "verus-x86-linux"]
        .map(|name| root.join(".tools").join(name))
        .into_iter()
        .find(|dir| dir.join("cargo-verus").is_file())
}

/// Find Verus in this checkout. A linked worktree without tools of its own
/// uses those of the main checkout.
pub(crate) fn checkout_verus_dir(root: &Path) -> Option<PathBuf> {
    local_verus_dir(root).or_else(|| {
        // In a linked worktree `.git` is a file that names its directory below
        // the main checkout. Everywhere else there is no such file to read.
        let link = fs::read_to_string(root.join(".git")).ok()?;
        let (main, _) = link.strip_prefix("gitdir: ")?.rsplit_once("/.git/worktrees/")?;
        // Git can write a relative path.
        local_verus_dir(&root.join(main).canonicalize().ok()?)
    })
}

fn find_verus_dir_with(
    repo_root: &Path,
    verus_bin_dir_override: Option<&Path>,
) -> Result<Option<PathBuf>, String> {
    let pinned_version = load_ci_verus_pin(repo_root)?;

    if let Some(custom_dir) = verus_bin_dir_override {
        if !custom_dir.join("cargo-verus").is_file() {
            return Err(format!(
                "`VERUS_BIN_DIR` (`{}`) does not contain `cargo-verus`",
                custom_dir.display()
            ));
        }
        return validate_verus_dir_version(custom_dir, &pinned_version).map(Some);
    }

    checkout_verus_dir(repo_root)
        .or_else(|| local_verus_dir(&repo_root.join("../vs-next")))
        .map(|dir| validate_verus_dir_version(&dir, &pinned_version))
        .transpose()
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct VerusPackage {
    pub(crate) name: String,
    pub(crate) has_serde: bool,
    pub(crate) has_schemars: bool,
    pub(crate) has_routing: bool,
}

/// Plan the single largest Verus feature combination for `pkg`.
///
/// Optional crate features (`serde`, `schemars`, `routing`) are strictly
/// additive under `verus` (no crate gates proofs or `verus_keep_ghost` items
/// behind `not(feature = ...)`), and `cargo xtask ci` already type-checks each
/// optional feature individually via isolated library checks. Running only the
/// largest declared combination verifies an equal or strictly larger set of
/// obligations per crate in one pass (16 Verus packages, one pass each).
pub(crate) fn plan_verus_feature_sets(pkg: &VerusPackage) -> Vec<&'static str> {
    let features = match (pkg.has_serde, pkg.has_schemars, pkg.has_routing) {
        (false, false, false) => "verus",
        (true, false, false) => "verus,serde",
        (false, true, false) => "verus,schemars",
        (true, true, false) => "verus,serde,schemars",
        (false, false, true) => "verus,routing",
        (true, false, true) => "verus,serde,routing",
        (false, true, true) => "verus,schemars,routing",
        (true, true, true) => "verus,serde,schemars,routing",
    };
    vec![features]
}

pub(crate) fn discover_verus_packages(repo_root: &Path) -> Result<Vec<VerusPackage>, String> {
    let mut packages = Vec::new();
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
            let has_serde = table_has_feature(&table, "serde");
            let has_schemars = table_has_feature(&table, "schemars");
            let has_routing = table_has_feature(&table, "routing");
            packages.push(VerusPackage { name, has_serde, has_schemars, has_routing });
        }
    }
    packages.sort();
    Ok(packages)
}

pub(crate) fn discover_xtask_verus_enabled(repo_root: &Path) -> Result<bool, String> {
    let manifest_path = repo_root.join("xtask/Cargo.toml");
    if !manifest_path.is_file() {
        return Ok(false);
    }
    let content = fs::read_to_string(&manifest_path)
        .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
    let table = parse_manifest_table(&content)
        .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
    Ok(table_has_verus_verify(&table))
}

fn parse_verus_bin_dir_override(raw: Option<String>) -> Option<PathBuf> {
    raw.filter(|v| !v.trim().is_empty()).map(PathBuf::from)
}

fn verus_partial_target_dir_with(
    repo_root: &Path,
    manifest_path: Option<&str>,
    cargo_target_dir: Option<&OsStr>,
) -> PathBuf {
    let base = match (cargo_target_dir, manifest_path) {
        (Some(dir), _) => PathBuf::from(dir),
        (None, Some(mp)) => repo_root.join(mp).parent().unwrap_or(repo_root).join("target"),
        (None, None) => repo_root.join("target"),
    };
    base.join("verus-partial")
}

#[cfg(test)]
fn clean_verus_partial_package(
    repo_root: &Path,
    manifest_path: Option<&str>,
    pkg: &str,
) -> Result<(), String> {
    // Keep cleanup inside the fixture even when the test runner sets CARGO_TARGET_DIR.
    clean_verus_partial_package_with(repo_root, manifest_path, pkg, OsStr::new("cargo"), None)
}

fn clean_verus_partial_package_with(
    repo_root: &Path,
    manifest_path: Option<&str>,
    pkg: &str,
    cargo_program: &OsStr,
    cargo_target_dir: Option<&OsStr>,
) -> Result<(), String> {
    let target_dir = verus_partial_target_dir_with(repo_root, manifest_path, cargo_target_dir);
    if !target_dir.is_dir() {
        return Ok(());
    }
    let mut cmd = NullStdinCommand::new(cargo_program, GateKind::LocalHelper)
        .current_dir(repo_root)
        .arg("clean");
    if let Some(mp) = manifest_path {
        cmd = cmd.args(["--manifest-path", mp]);
    }
    let output = cmd
        .arg("--target-dir")
        .arg(&target_dir)
        .args(["-p", pkg])
        .run_output(&format!("failed to run `cargo clean -p {pkg}` for verus-partial"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "`cargo clean -p {pkg}` failed in `{}`: {}",
            target_dir.display(),
            stderr.trim()
        ));
    }
    Ok(())
}

/// Reviewed snapshot of exported verified helper `ensures` clauses across the
/// five core crates (`symbiote-petri`, `symbiote-event-log`, `symbiote-context`,
/// `symbiote-kernel`, `symbiote-scheduler`).
///
/// Deleting or weakening any snapshotted `ensures` clause fails both
/// `cargo nextest run --manifest-path xtask/Cargo.toml` and `cargo xtask verus`.
pub(crate) const CORE_HELPER_ENSURES_MANIFEST: &[ExportedHelperEnsures] = &[
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-petri/src/proofs.rs",
        fn_name: "allocate_fresh_place_ids",
        ensures: "out @. len () <= count , out @. len () == (if spec_fresh_count_in_range (existing_raw @, 1 , 4096) <= count as nat {spec_fresh_count_in_range (existing_raw @, 1 , 4096)} else {count as nat}) , existing_raw @. len () + count <= 4096 ==> out @. len () == count , forall | a : int , b : int | 0 <= a < b < out @. len () ==> (# [trigger] out @ [a]) @ < (# [trigger] out @ [b]) @, forall | k : int , e : int | 0 <= k < out @. len () && 0 <= e < existing_raw @. len () ==> (# [trigger] out @ [k]) @ != (# [trigger] existing_raw @ [e])",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-petri/src/proofs.rs",
        fn_name: "allocate_fresh_transition_ids",
        ensures: "out @. len () <= count , out @. len () == (if spec_fresh_count_in_range (existing_raw @, 1 , 4096) <= count as nat {spec_fresh_count_in_range (existing_raw @, 1 , 4096)} else {count as nat}) , existing_raw @. len () + count <= 4096 ==> out @. len () == count , forall | a : int , b : int | 0 <= a < b < out @. len () ==> (# [trigger] out @ [a]) @ < (# [trigger] out @ [b]) @, forall | k : int , e : int | 0 <= k < out @. len () && 0 <= e < existing_raw @. len () ==> (# [trigger] out @ [k]) @ != (# [trigger] existing_raw @ [e])",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-petri/src/proofs.rs",
        fn_name: "allocate_fresh_u16_ids",
        ensures: "out @. len () == (if spec_fresh_count_in_range (existing @, 1 , max_id as int) <= count as nat {spec_fresh_count_in_range (existing @, 1 , max_id as int)} else {count as nat}) , out @. len () <= count , existing @. len () + count <= max_id as int ==> out @. len () == count , spec_fresh_ids (out @, existing @, max_id)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-petri/src/proofs.rs",
        fn_name: "count_place_occurrences",
        ensures: "out as nat == spec_count_in_seq (places @, target)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-petri/src/proofs.rs",
        fn_name: "find_conflict_arc_pair",
        ensures: "out . is_none () <==> spec_arcs_conflict_resolved (arcs @) , out matches Some ((i , j)) ==> (i < arcs @. len () && j < arcs @. len () && i < j && spec_pair_has_conflict (arcs @ [i as int] , arcs @ [j as int]))",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-petri/src/proofs.rs",
        fn_name: "used_ids",
        ensures: "used @. len () == max_id as int + 1 , forall | id : int | 0 <= id <= max_id ==> ((# [trigger] used @ [id]) <==> (exists | i : int | 0 <= i < existing @. len () && (# [trigger] existing @ [i]) as int == id))",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-event-log/src/log.rs",
        fn_name: "can_record_rejected",
        ensures: "out <==> (rejected_len < max_rejected)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-event-log/src/log.rs",
        fn_name: "compute_next_depth",
        ensures: "cause_depths @. len () == 0 ==> (out matches Some (d) && d @ == 0) , cause_depths @. len () > 0 ==> match out {Some (d) => (forall | i : int | 0 <= i < cause_depths @. len () ==> (# [trigger] cause_depths @ [i]) @ < d @) && (exists | i : int | 0 <= i < cause_depths @. len () && d @ == (# [trigger] cause_depths @ [i]) @ + 1) , None => exists | i : int | 0 <= i < cause_depths @. len () && (# [trigger] cause_depths @ [i]) @ == 65_535 ,}",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-context/src/lib.rs",
        fn_name: "check_store_capacity",
        ensures: "out matches Ok (next_len) ==> (current_len < MAX_CONTEXT_STORE_ENTRIES && next_len == current_len + 1 && next_len <= MAX_CONTEXT_STORE_ENTRIES) , out matches Err (err) ==> (err == ContextError :: StoreCapacityExceeded && current_len >= MAX_CONTEXT_STORE_ENTRIES)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-context/src/lib.rs",
        fn_name: "checked_add_payload_bytes",
        ensures: "out matches Ok (next) ==> (next as nat == total as nat + item_bytes as nat && next <= MAX_CONTEXT_TOTAL_BYTES) , out matches Err (err) ==> (err == ContextError :: ByteLimitExceeded && total as nat + item_bytes as nat > MAX_CONTEXT_TOTAL_BYTES)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-context/src/verus_proofs.rs",
        fn_name: "context_id_next_raw",
        ensures: "2 <= out && out <= 9_223_372_036_854_775_808 , out == id @ + 1",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-context/src/lib.rs",
        fn_name: "common_prefix_len",
        ensures: "inputs @. len () == 0 ==> out == 0 , inputs @. len () > 0 ==> (forall | k : int | 0 <= k && k < inputs @. len () ==> out <= (# [trigger] inputs @ [k]) @. len ()) , (inputs @. len () > 0 && obeys_concrete_eq ::< Item > ()) ==> (out as int == spec_common_prefix_len (spec_slice_views (inputs @)) && spec_is_common_prefix (spec_slice_views (inputs @) , out as int) && spec_is_maximal_common_prefix (spec_slice_views (inputs @) , out as int))",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/path_text.rs",
        fn_name: "PathText::as_str",
        ensures: "out @ == self @, 1 <= vstd :: utf8 :: encode_utf8 (out @) . len () <= MAX_BYTES , spec_chars_safe_unicode_line (out @) , ! out @. contains ('\\u{fffd}') , ! is_ascii_whitespace (out @ [0]) , ! is_ascii_whitespace (out @ [out @. len () - 1])",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/path_text.rs",
        fn_name: "PathText::try_from_trimmed",
        ensures: "match out {Ok (path) => {path @ == raw @ && 1 <= vstd :: utf8 :: encode_utf8 (raw @) . len () <= MAX_BYTES && spec_chars_safe_unicode_line (raw @) && ! raw @. contains ('\\u{fffd}')} Err (PathTextError :: ByteLen {actual , max}) => {actual == vstd :: utf8 :: encode_utf8 (raw @) . len () && max == MAX_BYTES && (actual == 0 || actual > MAX_BYTES)} Err (PathTextError :: UnsafeCharacter {byte_offset , ch}) => {1 <= vstd :: utf8 :: encode_utf8 (raw @) . len () <= MAX_BYTES && (! spec_chars_safe_unicode_line (raw @) || raw @. contains ('\\u{fffd}')) && spec_first_disallowed_unicode_line_char (raw @, '\\u{fffd}' , byte_offset , ch)}}",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/path_text.rs",
        fn_name: "PathText::try_new",
        ensures: "match out {Ok (path) => {path @ =~= spec_trim_ascii_chars (raw @) && 1 <= vstd :: utf8 :: encode_utf8 (path @) . len () <= MAX_BYTES && spec_chars_safe_unicode_line (path @) && ! path @. contains ('\\u{fffd}') && ! is_ascii_whitespace (path @ [0]) && ! is_ascii_whitespace (path @ [path @. len () - 1])} Err (PathTextError :: ByteLen {actual , max}) => {actual == vstd :: utf8 :: encode_utf8 (spec_trim_ascii_chars (raw @)) . len () && max == MAX_BYTES && (actual == 0 || actual > MAX_BYTES)} Err (PathTextError :: UnsafeCharacter {byte_offset , ch}) => {1 <= vstd :: utf8 :: encode_utf8 (spec_trim_ascii_chars (raw @)) . len () <= MAX_BYTES && spec_first_disallowed_unicode_line_char (spec_trim_ascii_chars (raw @) , '\\u{fffd}' , byte_offset , ch ,)}}",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "check_cancel_observed_deadline_expired",
        ensures: "out == spec_cancel_observed_deadline_expired (lifecycle , now)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "check_composite_entry_outcome",
        ensures: "out == spec_composite_entry_outcome_from_first (first_consumed_tag , default_outcome) , first_consumed_tag matches Some (tag) ==> out == tag , first_consumed_tag is None ==> out == default_outcome",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "check_expansion_resolution",
        ensures: "out == spec_valid_expansion_resolution (state , structural_admissibility , highest_revision , action ,) , state . spec_is_resolved () ==> out is None , (action == ExpansionAction :: Admit && (! structural_admissibility . spec_is_admissible () || ! highest_revision . spec_has_next ())) ==> out is None , (action == ExpansionAction :: Reject && structural_admissibility . spec_is_admissible () && highest_revision . spec_has_next ()) ==> out is None , out matches Some (next) ==> (state == ExpansionState :: Pending && next . spec_is_resolved ())",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "check_late_notification_allowed",
        ensures: "spec_valid_late_notification (phase , recorded_count) <==> out is Some , out matches Some (next) ==> (spec_accepts_late_notification_phase (phase) && next @ == recorded_count @ + 1 && next @ <= 64) , ! spec_accepts_late_notification_phase (phase) ==> out is None , ! recorded_count . spec_can_record () ==> out is None",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "check_phase_transition",
        ensures: "out == spec_valid_transition (lifecycle , has_retry_evidence , action) , out matches Some (res) ==> (res . emits_data_tokens ==> action == LifecycleAction :: Succeed) , (lifecycle . spec_phase () == JobPhase :: CancelObserved && action == LifecycleAction :: Succeed) ==> out is None , (lifecycle . spec_phase () == JobPhase :: CancelObserved && action matches LifecycleAction :: MarkInDoubt (_)) ==> out is None , (action == LifecycleAction :: Retry && ! has_retry_evidence) ==> out is None , (action == LifecycleAction :: Retry && lifecycle . spec_is_cancel_requested ()) ==> out is None , out matches Some (res) ==> (res . next_lifecycle . spec_phase () == JobPhase :: Running ==> (lifecycle . spec_phase () == JobPhase :: Submitted || lifecycle . spec_phase () == JobPhase :: InDoubt || (lifecycle . spec_phase () == JobPhase :: Running && action matches LifecycleAction :: RequestCancel (_)))) , out matches Some (res) ==> (spec_admitted_weight (res . next_lifecycle . spec_phase ()) - spec_admitted_weight (lifecycle . spec_phase ()) == res . admission_delta as int)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "check_retry_evidence_allowed",
        ensures: "spec_valid_retry_evidence (lifecycle , recorded_count) <==> out is Some , out matches Some (next) ==> (lifecycle . spec_can_retry () && next @ == recorded_count @ + 1 && next @ <= 16) , ! lifecycle . spec_can_retry () ==> out is None , ! recorded_count . spec_can_record () ==> out is None",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "check_revision_strictly_increasing",
        ensures: "out <==> proposed @ > current @",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "check_scope_action",
        ensures: "out == spec_valid_scope_action (output_state , role , action) , (action == ScopeAction :: ExitComposite && role == ScopeRole :: Root) ==> out is None , (action == ScopeAction :: ExitComposite && role == ScopeRole :: Child) ==> out == Some (ScopeOutputState :: Returned) , (action != ScopeAction :: ExitComposite) ==> out == Some (output_state)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "check_session_late_notification_allowed",
        ensures: "spec_valid_session_late_notification (phase , job_count , session_count) <==> out is Some , out matches Some ((next_job , next_session)) ==> (spec_accepts_late_notification_phase (phase) && next_job @ == job_count @ + 1 && next_job @ <= 64 && next_session @ == session_count @ + 1 && next_session @ <= 512) , ! spec_accepts_late_notification_phase (phase) ==> out is None , ! job_count . spec_can_record () ==> out is None , ! session_count . spec_can_record () ==> out is None",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "check_splice_admissibility",
        ensures: "out . spec_is_admissible () <==> (structural_admissibility . spec_is_admissible () && highest_revision . spec_has_next ())",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "checked_provenance_join_len",
        ensures: "out matches Some (total) ==> (total as int == spec_sum (delta_lens @) && total <= KERNEL_MAX_CONTEXT_ITEMS) , out is None ==> spec_sum (delta_lens @) > KERNEL_MAX_CONTEXT_ITEMS",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/proofs.rs",
        fn_name: "event_ids_match",
        ensures: "out == spec_event_ids_match (a , b)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/safe_line.rs",
        fn_name: "is_safe_unicode_line",
        ensures: "out <==> spec_chars_safe_unicode_line (s @)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-kernel/src/safe_line.rs",
        fn_name: "is_safe_unicode_line_bytes",
        ensures: "out <==> spec_bytes_safe_unicode_line (bytes @)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-scheduler/src/proofs.rs",
        fn_name: "classify_disposition",
        ensures: "out == spec_classify_disposition (created_queue , available_capacity @ as int , admitted @ as int , unmatched_tokens , ready_work ,) , (created_queue == CreatedQueueState :: NonEmpty && available_capacity @ > 0) <==> (out == DispositionKind :: Selected) , (! (created_queue == CreatedQueueState :: NonEmpty && available_capacity @ > 0) && (created_queue == CreatedQueueState :: NonEmpty || admitted @ > 0)) <==> (out == DispositionKind :: Blocked) , (created_queue == CreatedQueueState :: Empty && admitted @ == 0 && unmatched_tokens == UnmatchedTokenState :: Present && ready_work == ReadyWorkState :: None) <==> (out == DispositionKind :: Stuck) , (created_queue == CreatedQueueState :: Empty && admitted @ == 0 && (unmatched_tokens == UnmatchedTokenState :: None || ready_work == ReadyWorkState :: Available)) <==> (out == DispositionKind :: Waiting)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-scheduler/src/proofs.rs",
        fn_name: "compare_tie_break",
        ensures: "out == spec_tie_break_lt (lhs , rhs)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-scheduler/src/proofs.rs",
        fn_name: "remaining_capacity",
        ensures: "out == spec_remaining_capacity (capacity @ as int , admitted @ as int) , admitted @ <= capacity @ ==> out == capacity @ - admitted @, admitted @ >= capacity @ ==> out == 0 , out <= capacity @, out <= 1024",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-scheduler/src/proofs.rs",
        fn_name: "selected_batch_limit",
        ensures: "out . is_some () <==> (created @ > 0 && spec_remaining_capacity (capacity @ as int , admitted @ as int) > 0) , out matches Some (limit) ==> (limit @ == spec_selected_count (capacity @ as int , admitted @ as int , created @ as int ,) && 1 <= limit @ && limit @ <= 1024 && limit @ <= created @)",
    },
    ExportedHelperEnsures {
        rel_path: "crates/symbiote-scheduler/src/proofs.rs",
        fn_name: "selected_count",
        ensures: "out == spec_selected_count (capacity @ as int , admitted @ as int , created @ as int ,) , out <= spec_remaining_capacity (capacity @ as int , admitted @ as int) , out <= created @, out <= capacity @, out <= 1024 , admitted @ <= capacity @ ==> out + admitted @ <= capacity @",
    },
];

#[cfg(test)]
pub(crate) fn verify_core_helper_ensures_manifest(repo_root: &Path) -> Result<(), String> {
    verify_exported_helper_ensures(repo_root, CORE_HELPER_ENSURES_MANIFEST)
}

#[cfg(test)]
pub(crate) fn run_verus(repo_root: &Path) -> Result<(), String> {
    run_verus_recorded(repo_root, &mut CiTelemetryRecorder::disabled())
}

pub(crate) fn run_verus_recorded(
    repo_root: &Path,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    let verus_override = parse_verus_bin_dir_override(env::var("VERUS_BIN_DIR").ok());
    let cargo_target_dir = env::var_os("CARGO_TARGET_DIR");
    run_verus_with_telemetry(
        repo_root,
        CORE_HELPER_ENSURES_MANIFEST,
        verus_override.as_deref(),
        "cargo-verus",
        OsStr::new("cargo"),
        cargo_target_dir.as_deref(),
        telemetry,
    )
}

#[cfg(test)]
fn run_verus_with(
    repo_root: &Path,
    expected_helpers: &[ExportedHelperEnsures],
    verus_bin_dir_override: Option<&Path>,
    fallback_program: &str,
    cargo_program: &OsStr,
    cargo_target_dir: Option<&OsStr>,
) -> Result<(), String> {
    run_verus_with_telemetry(
        repo_root,
        expected_helpers,
        verus_bin_dir_override,
        fallback_program,
        cargo_program,
        cargo_target_dir,
        &mut CiTelemetryRecorder::disabled(),
    )
}

fn run_verus_with_telemetry(
    repo_root: &Path,
    expected_helpers: &[ExportedHelperEnsures],
    verus_bin_dir_override: Option<&Path>,
    fallback_program: &str,
    cargo_program: &OsStr,
    cargo_target_dir: Option<&OsStr>,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    verify_exported_helper_ensures(repo_root, expected_helpers)?;
    let packages = discover_verus_packages(repo_root)?;
    let xtask_verus_enabled = discover_xtask_verus_enabled(repo_root)?;
    if packages.is_empty() && !xtask_verus_enabled {
        println!("verus: no crates with `[package.metadata.verus] verify = true` yet");
        return Ok(());
    }

    let mut envs = Vec::new();
    let program = if let Some(dir) = find_verus_dir_with(repo_root, verus_bin_dir_override)? {
        let existing_path = env::var("PATH").unwrap_or_default();
        envs.push(("PATH", format!("{}:{existing_path}", dir.display())));
        envs.push(("VERUS_Z3_PATH", dir.join("z3").display().to_string()));
        dir.join("cargo-verus").display().to_string()
    } else {
        fallback_program.to_owned()
    };

    for pkg in packages {
        clean_verus_partial_package_with(
            repo_root,
            None,
            &pkg.name,
            cargo_program,
            cargo_target_dir,
        )?;
        for features in plan_verus_feature_sets(&pkg) {
            let step_name = format!("verus:{}:{features}", pkg.name);
            telemetry.record_step(step_name, Some("verus"), Some(&pkg.name), |_| {
                run_verus_for_features(repo_root, &program, &envs, &pkg.name, features)
            })?;
        }
    }
    if xtask_verus_enabled {
        clean_verus_partial_package_with(
            repo_root,
            Some("xtask/Cargo.toml"),
            "xtask",
            cargo_program,
            cargo_target_dir,
        )?;
        telemetry.record_step("verus:xtask:verus", Some("verus"), Some("xtask"), |_| {
            run_verus_for_manifest(repo_root, &program, &envs, "xtask/Cargo.toml", "xtask", "verus")
        })?;
    }
    Ok(())
}

fn run_verus_for_features(
    repo_root: &Path,
    program: &str,
    envs: &[(&str, String)],
    pkg: &str,
    features: &str,
) -> Result<(), String> {
    let args = ["focus", "--features", features, "--no-default-features", "--package", pkg];
    run_verus_command(repo_root, program, envs, &args, pkg, features)
}

fn run_verus_for_manifest(
    repo_root: &Path,
    program: &str,
    envs: &[(&str, String)],
    manifest_path: &str,
    pkg: &str,
    features: &str,
) -> Result<(), String> {
    let args = [
        "focus",
        "--manifest-path",
        manifest_path,
        "--features",
        features,
        "--no-default-features",
    ];
    run_verus_command(repo_root, program, envs, &args, pkg, features)
}

fn run_verus_command(
    repo_root: &Path,
    program: &str,
    envs: &[(&str, String)],
    args: &[&str],
    pkg: &str,
    features: &str,
) -> Result<(), String> {
    let mut command =
        NullStdinCommand::new(program, GateKind::Verus).current_dir(repo_root).args(args);
    for (k, v) in envs {
        command = command.env(k, v);
    }
    let output =
        command.run_output(&format!("failed to run `{program}` for `{pkg}` ({features})"))?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    print!("{stdout}");
    eprint!("{stderr}");
    if !output.status.success() {
        return Err(format!("cargo-verus failed for `{pkg}` with `--features {features}`"));
    }
    if stdout.contains("automatically chose triggers")
        || stderr.contains("automatically chose triggers")
    {
        return Err(format!(
            "`{pkg}` emitted Verus auto-chosen trigger notes with `--features {features}`"
        ));
    }
    let (verified, floor) = check_verus_obligation_floor(pkg, features, &stdout)?;
    println!("verus floor: `{pkg}` (`{features}`) verified {verified} >= floor {floor}");
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests spawn local /bin/sh helper scripts to write executable fixtures"
)]
#[path = "../tests/unit/verus_runner.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/verus_runner.rs"]
mod proptests;
