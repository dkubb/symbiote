//! Verus formal verification discovery and execution (`cargo xtask verus`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::LazyLock;

use regex_lite::Regex;
use yaml_rust2::YamlLoader;

use crate::runner::{
    parse_manifest_table, table_has_feature, table_has_verus_verify, table_package_name,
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

fn extract_ci_verus_pin(ci_yml: &str) -> Result<String, String> {
    let mut pinned: Option<String> = None;
    for caps in CI_VERUS_PIN_RE.captures_iter(ci_yml) {
        let Some(tag_match) = caps.get(1) else {
            continue;
        };
        let Some(archive_match) = caps.get(2) else {
            continue;
        };
        let tag = tag_match.as_str();
        let archive = archive_match.as_str();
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
        let output = Command::new(&verus_bin)
            .arg("--version")
            .output()
            .map_err(|err| format!("failed to run `{} --version`: {err}", verus_bin.display()))?;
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
    let canonical = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let local_version = read_local_verus_version(&canonical)?;
    if local_version != pinned_version {
        return Err(format!(
            "local Verus version mismatch in `{}`: found `{local_version}`, but `.github/workflows/ci.yml` pins `{pinned_version}` (install Verus `{pinned_version}` under `.tools/` or point `VERUS_BIN_DIR` to a matching binary)",
            canonical.display(),
        ));
    }
    Ok(canonical)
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

    let candidates = [
        repo_root.join(".tools/verus-arm64-macos"),
        repo_root.join(".tools/verus-x86-linux"),
        repo_root.join("../vs-next/.tools/verus-arm64-macos"),
        repo_root.join("../vs-next/.tools/verus-x86-linux"),
    ];
    for candidate in candidates {
        if candidate.join("cargo-verus").is_file() {
            return validate_verus_dir_version(&candidate, &pinned_version).map(Some);
        }
    }
    Ok(None)
}

fn find_verus_dir(repo_root: &Path) -> Result<Option<PathBuf>, String> {
    let override_dir =
        env::var("VERUS_BIN_DIR").ok().filter(|v| !v.trim().is_empty()).map(PathBuf::from);
    find_verus_dir_with(repo_root, override_dir.as_deref())
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct VerusPackage {
    pub(crate) name: String,
    pub(crate) has_serde: bool,
    pub(crate) has_schemars: bool,
    pub(crate) has_routing: bool,
}

pub(crate) fn plan_verus_feature_sets(pkg: &VerusPackage) -> Vec<&'static str> {
    let mut sets = vec!["verus"];
    if pkg.has_serde {
        sets.push("verus,serde");
    }
    if pkg.has_schemars {
        sets.push("verus,schemars");
        if pkg.has_serde {
            sets.push("verus,serde,schemars");
        }
    }
    if pkg.has_routing {
        sets.push("verus,routing");
        if pkg.has_serde {
            sets.push("verus,serde,routing");
        }
        if pkg.has_schemars {
            sets.push("verus,schemars,routing");
            if pkg.has_serde {
                sets.push("verus,serde,schemars,routing");
            }
        }
    }
    sets
}

pub(crate) fn discover_verus_packages(repo_root: &Path) -> Result<Vec<VerusPackage>, String> {
    let mut packages = Vec::new();
    for root in ["crates", "apps"] {
        let dir = repo_root.join(root);
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(&dir)
            .map_err(|err| format!("failed to read `{}`: {err}", dir.display()))?;
        for entry in entries {
            let entry = entry.map_err(|err| format!("failed to read crate entry: {err}"))?;
            let manifest_path = entry.path().join("Cargo.toml");
            if !manifest_path.is_file() {
                continue;
            }
            let content = fs::read_to_string(&manifest_path)
                .map_err(|err| format!("failed to read `{}`: {err}", manifest_path.display()))?;
            let table = parse_manifest_table(&content)
                .map_err(|err| format!("failed to parse `{}`: {err}", manifest_path.display()))?;
            if table_has_verus_verify(&table) {
                let name = table_package_name(&table).ok_or_else(|| {
                    format!("missing package name in `{}`", manifest_path.display())
                })?;
                let has_serde = table_has_feature(&table, "serde");
                let has_schemars = table_has_feature(&table, "schemars");
                let has_routing = table_has_feature(&table, "routing");
                packages.push(VerusPackage { name, has_serde, has_schemars, has_routing });
            }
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

pub(crate) fn run_verus(repo_root: &Path) -> Result<(), String> {
    let packages = discover_verus_packages(repo_root)?;
    let xtask_verus_enabled = discover_xtask_verus_enabled(repo_root)?;
    if packages.is_empty() && !xtask_verus_enabled {
        println!("verus: no crates with `[package.metadata.verus] verify = true` yet");
        return Ok(());
    }

    let mut envs = Vec::new();
    let program = if let Some(dir) = find_verus_dir(repo_root)? {
        let existing_path = env::var("PATH").unwrap_or_default();
        envs.push(("PATH", format!("{}:{existing_path}", dir.display())));
        envs.push(("VERUS_Z3_PATH", dir.join("z3").display().to_string()));
        dir.join("cargo-verus").display().to_string()
    } else {
        "cargo-verus".to_owned()
    };

    for pkg in packages {
        for features in plan_verus_feature_sets(&pkg) {
            run_verus_for_features(repo_root, &program, &envs, &pkg.name, features)?;
        }
    }
    if xtask_verus_enabled {
        run_verus_for_manifest(repo_root, &program, &envs, "xtask/Cargo.toml", "xtask", "verus")?;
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
    let args = ["verify", "--features", features, "--no-default-features", "--package", pkg];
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
        "verify",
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
    let mut command = Command::new(program);
    command.current_dir(repo_root).args(args);
    for (k, v) in envs {
        command.env(k, v);
    }
    let output = command
        .output()
        .map_err(|err| format!("failed to run `{program}` for `{pkg}` ({features}): {err}"))?;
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
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/verus_runner.rs"]
mod tests;
