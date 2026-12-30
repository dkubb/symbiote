//! Independent evidence for a publishable change RTI could not judge.

mod mutants;

#[cfg(test)]
pub(super) use mutants::judge_cases;

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::path::Path;

use serde::Deserialize;

use super::{Changes, CheckRunner, checked, failure, package_dir, rust_path};
use crate::coverage::{self, CoverageSuite, LlvmCovFileDto};
use crate::domain::GateKind;
use crate::{runner, verify_checks};

struct Scope<'a> {
    xtask: bool,
    files: BTreeSet<&'a str>,
    packages: Vec<String>,
    property_binary: bool,
}

fn scopes<'a>(root: &Path, changes: &'a Changes) -> Result<Vec<Scope<'a>>, String> {
    let mut scopes = Vec::new();
    for xtask in [false, true] {
        let mut files = BTreeSet::new();
        let mut dirs = BTreeSet::new();
        for path in changes.paths.iter().filter(|p| rust_path(p)) {
            let file = Path::new(path);
            let dir = package_dir(file);
            if file.starts_with("xtask") == xtask
                && file.starts_with(dir.join("src"))
                && root.join(file).is_file()
            {
                files.insert(path.as_str());
                dirs.insert(dir);
            }
        }
        if files.is_empty() {
            continue;
        }
        let mut packages = Vec::new();
        let mut property_binary = false;
        for dir in dirs {
            let manifest = root.join(dir).join("Cargo.toml");
            let table = verify_checks::read_manifest_table(&manifest)?;
            let name = runner::table_package_name(&table)
                .ok_or_else(|| format!("missing package name in {}", manifest.display()))?;
            packages.extend(["-p".to_owned(), name]);
            property_binary |= coverage::table_declares_property_test_binary(&table);
        }
        scopes.push(Scope { xtask, files, packages, property_binary });
    }
    Ok(scopes)
}

pub(super) fn run(
    root: &Path,
    changes: &Changes,
    run: CheckRunner<'_>,
    toolchain: Option<&OsStr>,
) -> Result<String, String> {
    let setup_failed = |err: String| failure("coverage setup", &err);
    let scopes = scopes(root, changes).map_err(setup_failed)?;
    if scopes.is_empty() {
        return Ok("rti incomplete: no changed source files to cover or mutate".into());
    }
    let toolchain = coverage::resolve_coverage_toolchain(toolchain).map_err(setup_failed)?;
    for scope in &scopes {
        for suite in [CoverageSuite::Fixed, CoverageSuite::Property] {
            let failed = |err: String| failure(&format!("{} coverage", suite.as_str()), &err);
            let mut report = Vec::new();
            for spec in coverage::gate_commands(
                &toolchain,
                suite,
                scope.xtask,
                &scope.packages,
                scope.property_binary,
            ) {
                let args: Vec<_> = spec.args.iter().map(|s| s.to_string_lossy()).collect();
                let args: Vec<_> = args.iter().map(AsRef::as_ref).collect();
                let output = run(GateKind::Coverage, "cargo", &args, &spec.envs)
                    .and_then(|out| checked(&out).map(|()| out))
                    .map_err(failed)?;
                report = output.stdout;
            }
            check_coverage(root, &scope.files, &report).map_err(failed)?;
        }
    }
    let count = mutants::run(root, changes, &scopes, run, &mut super::diff::git)
        .map_err(|err| failure("cargo mutants", &err))?;
    let result =
        if count == 0 { "no mutations".into() } else { format!("{count} mutations passed") };
    Ok(format!("rti incomplete: fixed and property coverage passed, cargo mutants: {result}"))
}

#[derive(Deserialize)]
struct Report {
    data: Vec<Records>,
}

#[derive(Deserialize)]
struct Records {
    files: Vec<LlvmCovFileDto>,
    functions: Vec<Function>,
}

#[derive(Deserialize)]
struct Function {
    filenames: Vec<String>,
    regions: Vec<[u64; 8]>,
    branches: Vec<[u64; 9]>,
}

// LLVM merges segments across test programs, but scores the best copy of
// each function. Group copies by source position, including generic instances.
fn gap_lines(functions: &[Function], path: &str) -> BTreeSet<u64> {
    let mut best = BTreeMap::new();
    for function in functions {
        if let Some(start) = function.regions.first()
            && function.filenames.first().is_some_and(|name| name == path)
        {
            let misses: Vec<_> = function
                .regions
                .iter()
                .filter(|r| r[4] == 0)
                .map(|r| r[0])
                .chain(function.branches.iter().filter(|b| b[4] == 0 || b[5] == 0).map(|b| b[0]))
                .collect();
            let entry = best.entry((start[0], start[1])).or_insert_with(|| misses.clone());
            if misses.len() < entry.len() {
                *entry = misses;
            }
        }
    }
    best.into_values().flatten().collect()
}

fn check_coverage(root: &Path, files: &BTreeSet<&str>, json: &[u8]) -> Result<(), String> {
    let report: Report =
        serde_json::from_slice(json).map_err(|err| format!("invalid llvm-cov report: {err}"))?;
    let mut measured = false;
    for data in report.data {
        for file in data.files {
            let path = Path::new(&file.filename);
            let relative = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
            if !files.contains(relative.as_ref()) {
                continue;
            }
            measured = true;
            let [regions, functions, lines, branches] = file.misses();
            if file.misses() != [0; 4] {
                let locations = gap_lines(&data.functions, &file.filename)
                    .into_iter()
                    .map(|line| format!("{relative}:{line}"))
                    .collect::<Vec<_>>();
                return Err(format!(
                    "uncovered {} (regions={regions}, functions={functions}, lines={lines}, branches={branches})",
                    locations.join(", ")
                ));
            }
        }
    }
    if !measured {
        return Err(format!(
            "no llvm-cov data for {}:1",
            files.first().copied().unwrap_or_default()
        ));
    }
    Ok(())
}
