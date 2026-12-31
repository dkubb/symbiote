//! Verus formal verification discovery, obligation floors, and execution
//! (`cargo xtask verus`).

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use quote::ToTokens;
use regex_lite::Regex;
use verus_syn::spanned::Spanned;
use verus_syn::{Ensures, File, ImplItem, Item, ItemImpl, Signature, TraitItem, Type, Visibility};
use yaml_rust2::YamlLoader;

use crate::ci_telemetry::CiTelemetryRecorder;
use crate::domain::GateKind;
use crate::runner::{
    NullStdinCommand, discover_package_dirs, parse_manifest_table, table_has_feature,
    table_has_verus_verify, table_package_name,
};
use crate::verify_checks::check_ensures_clauses;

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

fn canonical_clause(clause: &impl ToTokens) -> String {
    clause.to_token_stream().to_string().trim_end_matches(',').trim_end().to_owned()
}

fn canonical_ensures(ensures: &Ensures) -> String {
    // The parser hoists group attributes, which Ensures::to_tokens omits.
    let mut tokens = ensures.token.to_token_stream();
    for attribute in &ensures.attrs {
        attribute.to_tokens(&mut tokens);
    }
    ensures.exprs.to_tokens(&mut tokens);
    canonical_clause(&tokens)
}

fn record_postconditions(
    helpers: &mut BTreeMap<String, String>,
    name: String,
    signature: &Signature,
) -> Result<(), String> {
    let spec = &signature.spec;
    let mut clauses = Vec::new();
    if let Some(ensures) = spec.atomic_spec.as_ref().and_then(|atomic| atomic.ensures.as_ref()) {
        clauses.push(format!("atomically {{ {} }}", canonical_ensures(ensures)));
    }
    if let Some(ensures) = &spec.ensures {
        clauses.push(canonical_ensures(ensures));
    }
    if let Some(ensures) = &spec.default_ensures {
        clauses.push(canonical_clause(ensures));
    }
    if let Some(returns) = &spec.returns {
        clauses.push(canonical_clause(returns));
    }
    if clauses.is_empty() {
        return Ok(());
    }
    match helpers.entry(name) {
        Entry::Vacant(entry) => {
            entry.insert(clauses.join(" "));
            Ok(())
        }
        Entry::Occupied(entry) => {
            let line = signature.ident.span().start().line;
            Err(format!(
                "duplicate postconditions for `{}` at line {line}: the snapshot needs one entry per name",
                entry.key(),
            ))
        }
    }
}

fn impl_owner(item: &ItemImpl) -> String {
    fn compact_name(tokens: &impl ToTokens) -> String {
        tokens.to_token_stream().to_string().split_whitespace().collect()
    }

    let ty = match item.self_ty.as_ref() {
        Type::Path(ty) => ty.path.segments.last().map(|segment| segment.ident.to_string()),
        _ => None,
    }
    .unwrap_or_else(|| compact_name(item.self_ty.as_ref()));
    match &item.trait_ {
        Some((_, path, _)) => format!("<{ty}:{}>", compact_name(path)),
        None => ty,
    }
}

pub(crate) fn extract_exported_helper_ensures(
    source: &str,
) -> Result<BTreeMap<String, String>, String> {
    let file = verus_syn::parse_file(source)
        .map_err(|err| format!("failed to parse Rust source: {err}"))?;
    let mut helpers = BTreeMap::new();
    let mut pending = vec![(String::new(), file.items.into_iter())];
    while let Some((module, items)) = pending.last_mut() {
        // Finish each nested scope before visiting later items in the file.
        let Some(item) = items.next() else {
            pending.pop();
            continue;
        };
        match item {
            Item::Mod(item) => {
                if let Some((_, items)) = item.content {
                    let module = format!("{module}{}::", item.ident);
                    pending.push((module, items.into_iter()));
                }
            }
            Item::Macro(item) => {
                let name = item.mac.path.segments.last().map(|segment| &segment.ident);
                if let Some(name) = name.filter(|name| *name == "verus" || *name == "verus_") {
                    let contents: File = verus_syn::parse2(verus_syn::rejoin_tokens(
                        item.mac.tokens,
                    ))
                    .map_err(|err| {
                        // At the end of the macro's token stream, the parser uses the
                        // call-site span at line 1. In that case use the macro's line.
                        let line = err.span().start().line.max(item.mac.path.span().start().line);
                        format!("failed to parse `{name}!` at line {line}: {err}")
                    })?;
                    let module = module.clone();
                    pending.push((module, contents.items.into_iter()));
                }
            }
            Item::Fn(item) if !matches!(item.vis, Visibility::Inherited) => {
                let name = format!("{module}{}", item.sig.ident);
                record_postconditions(&mut helpers, name, &item.sig)?;
            }
            Item::Impl(item) => {
                let owner = impl_owner(&item);
                for member in item.items {
                    if let ImplItem::Fn(method) = member
                        && (item.trait_.is_some() || !matches!(method.vis, Visibility::Inherited))
                    {
                        let name = format!("{module}{owner}::{}", method.sig.ident);
                        record_postconditions(&mut helpers, name, &method.sig)?;
                    }
                }
            }
            Item::Trait(item) => {
                for member in item.items {
                    if let TraitItem::Fn(method) = member {
                        let name = format!("{module}{}::{}", item.ident, method.sig.ident);
                        record_postconditions(&mut helpers, name, &method.sig)?;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(helpers)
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
    verus_bin_dir_override: Option<&Path>,
    fallback_program: &str,
    cargo_program: &OsStr,
    cargo_target_dir: Option<&OsStr>,
) -> Result<(), String> {
    run_verus_with_telemetry(
        repo_root,
        verus_bin_dir_override,
        fallback_program,
        cargo_program,
        cargo_target_dir,
        &mut CiTelemetryRecorder::disabled(),
    )
}

fn run_verus_with_telemetry(
    repo_root: &Path,
    verus_bin_dir_override: Option<&Path>,
    fallback_program: &str,
    cargo_program: &OsStr,
    cargo_target_dir: Option<&OsStr>,
    telemetry: &mut CiTelemetryRecorder,
) -> Result<(), String> {
    check_ensures_clauses(repo_root)?;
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
