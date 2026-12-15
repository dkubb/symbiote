//! Verus formal verification discovery and execution (`cargo xtask verus`).

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::runner::{
    parse_manifest_table, table_has_feature, table_has_verus_verify, table_package_name,
};

fn find_verus_dir(repo_root: &Path) -> Option<PathBuf> {
    if let Ok(custom) = env::var("VERUS_BIN_DIR") {
        let dir = PathBuf::from(custom);
        if dir.join("cargo-verus").is_file() {
            return Some(fs::canonicalize(&dir).unwrap_or(dir));
        }
    }
    let candidates = [
        repo_root.join(".tools/verus-arm64-macos"),
        repo_root.join("../vs-next/.tools/verus-arm64-macos"),
    ];
    candidates
        .into_iter()
        .find(|p| p.join("cargo-verus").is_file())
        .map(|dir| fs::canonicalize(&dir).unwrap_or(dir))
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct VerusPackage {
    pub(crate) name: String,
    pub(crate) has_serde: bool,
    pub(crate) has_routing: bool,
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
                let has_routing = table_has_feature(&table, "routing");
                packages.push(VerusPackage { name, has_serde, has_routing });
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
    let program = if let Some(dir) = find_verus_dir(repo_root) {
        let existing_path = env::var("PATH").unwrap_or_default();
        envs.push(("PATH", format!("{}:{existing_path}", dir.display())));
        envs.push(("VERUS_Z3_PATH", dir.join("z3").display().to_string()));
        dir.join("cargo-verus").display().to_string()
    } else {
        "cargo-verus".to_owned()
    };

    for pkg in packages {
        run_verus_for_features(repo_root, &program, &envs, &pkg.name, "verus")?;
        if pkg.has_serde {
            run_verus_for_features(repo_root, &program, &envs, &pkg.name, "verus,serde")?;
        }
        if pkg.has_routing {
            run_verus_for_features(repo_root, &program, &envs, &pkg.name, "verus,routing")?;
            if pkg.has_serde {
                run_verus_for_features(
                    repo_root,
                    &program,
                    &envs,
                    &pkg.name,
                    "verus,serde,routing",
                )?;
            }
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
