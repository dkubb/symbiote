//! List the entire diff before starting trials, then account for every name.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use super::{Changes, CheckRunner, GateKind, Scope, checked};
use crate::dst_mutants::{TempDiffFile, write_temp_diff_file};
use crate::gate::{diff::GitRunner, transcript};

const LIMIT: usize = 100;

struct Trial {
    patch: TempDiffFile,
    dir: PathBuf,
    names: Vec<String>,
}

impl Drop for Trial {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.dir));
    }
}

fn patch(
    root: &Path,
    changes: &Changes,
    scope: &Scope<'_>,
    git: GitRunner<'_>,
) -> Result<TempDiffFile, String> {
    let relative = if scope.xtask { "--relative=xtask/" } else { "--relative" };
    let mut args = vec![
        "--literal-pathspecs",
        "diff",
        "--no-ext-diff",
        "--no-color",
        "--no-renames",
        "--unified=3",
        relative,
        changes.base.as_str(),
        "--",
    ];
    args.extend(scope.files.iter().copied());
    let mut diff = git(root, &args)?;
    // git diff omits new files until they are staged. Include their entire
    // contents without editing the index.
    let new = git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?;
    for path in new.split_terminator('\0').filter(|path| scope.files.contains(path)) {
        use std::fmt::Write as _;
        let source = fs::read_to_string(root.join(path)).map_err(|e| format!("{path}: {e}"))?;
        let path = path.strip_prefix("xtask/").unwrap_or(path);
        let _ =
            writeln!(diff, "--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@", source.lines().count());
        for line in source.lines() {
            let _ = writeln!(diff, "+{line}");
        }
    }
    write_temp_diff_file(&env::temp_dir(), diff.as_bytes())
}

// xtask's tests read the parent workspace and verify plan entries against
// HEAD. Share the local Git objects, but copy the actual working files.
fn copy_tree(root: &Path, dir: &Path, git: GitRunner<'_>) -> Result<(), String> {
    git(root, &["clone", "--shared", "--no-checkout", ".", &dir.to_string_lossy()])?;
    let files = git(root, &["ls-files", "--cached", "--others", "--exclude-standard", "-z"])?;
    for file in files.split_terminator('\0') {
        let source = root.join(file);
        if source.is_file() {
            let target = dir.join(file);
            fs::create_dir_all(target.parent().unwrap_or(dir))
                .and_then(|()| fs::copy(&source, target))
                .map_err(|err| format!("cannot copy {file}: {err}"))?;
        }
    }
    Ok(())
}

impl Trial {
    fn new(patch: TempDiffFile) -> Result<Self, String> {
        let dir = patch.path().with_extension("trial");
        fs::create_dir(&dir).map_err(|err| format!("cannot create {}: {err}", dir.display()))?;
        Ok(Self { patch, dir, names: Vec::new() })
    }

    fn invoke(
        &self,
        scope: &Scope<'_>,
        list: bool,
        run: CheckRunner<'_>,
    ) -> Result<Output, String> {
        let patch = self.patch.path().to_string_lossy();
        let dir = self.dir.to_string_lossy();
        let xtask = format!("{dir}/xtask");
        let mut args = vec![
            "mutants",
            "--in-diff",
            &patch,
            "--all-features",
            "--test-tool",
            "nextest",
            // A fixed limit also ends the baseline, so slow tests or a busy machine
            // would fail a good change. Derive it from the time of the baseline.
            "--minimum-test-timeout",
            "180",
            "--timeout-multiplier",
            "3",
            "-o",
            &dir,
            "--no-shuffle",
            "--colors",
            "never",
        ];
        args.extend(scope.packages.iter().map(String::as_str));
        if scope.xtask {
            args.extend(["--dir", &xtask, "--in-place"]);
        } else {
            args.extend(["-j", "3"]);
        }
        if list {
            args.push("--list");
        }
        run(GateKind::Mutation, "cargo", &args, &[])
    }
}

pub(super) fn run(
    root: &Path,
    changes: &Changes,
    scopes: &[Scope<'_>],
    run: CheckRunner<'_>,
    git: GitRunner<'_>,
) -> Result<usize, String> {
    let mut trials = Vec::new();
    let mut count = 0;
    for scope in scopes {
        let mut trial = patch(root, changes, scope, git).and_then(Trial::new)?;
        if scope.xtask {
            copy_tree(root, &trial.dir, git)?;
        }
        let list = trial.invoke(scope, true, run)?;
        checked(&list)?;
        trial.names = String::from_utf8_lossy(&list.stdout)
            .lines()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        count += trial.names.len();
        if !trial.names.is_empty() {
            trials.push((scope, trial));
        }
    }
    if count > LIMIT {
        return Err(format!("found {count} mutations, limit {LIMIT}. Split the change."));
    }
    for (scope, trial) in trials {
        let output = trial.invoke(scope, false, run)?;
        if !matches!(output.status.code(), Some(0 | 2 | 3)) {
            return Err(transcript(&output));
        }
        judge(&trial.dir.join("mutants.out"), &trial.names, &output)
            .map_err(|err| format!("{err}\n{}", transcript(&output)))?;
    }
    Ok(count)
}

fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|err| format!("cannot read {}: {err}", path.display()))
}

fn judge(dir: &Path, names: &[String], output: &Output) -> Result<(), String> {
    // outcomes.json links each timeout to its own log, even when multiple
    // mutants share a source location and cargo-mutants suffixes log names.
    let report: serde_json::Value = serde_json::from_str(&read(&dir.join("outcomes.json"))?)
        .map_err(|err| format!("invalid cargo mutants report: {err}"))?;
    let mut remaining = names.to_vec();
    let mut timed_out = false;
    for row in report["outcomes"].as_array().ok_or("missing mutation outcomes")? {
        let scenario = &row["scenario"];
        if scenario == "Baseline" && row["summary"] == "Success" {
            continue;
        }
        let name = scenario["Mutant"]["name"].as_str().ok_or("missing mutation name")?;
        let index = remaining
            .iter()
            .position(|n| n == name)
            .ok_or_else(|| format!("unexpected mutation: {name}"))?;
        remaining.swap_remove(index);
        match row["summary"].as_str() {
            Some("CaughtMutant" | "Unviable") => {}
            Some("MissedMutant") => {
                return Err(format!(
                    "surviving mutant: {name}. Add a test or rewrite the code so this mutation is impossible."
                ));
            }
            Some("Timeout") => {
                timed_out = true;
                let log = row["log_path"].as_str().ok_or("missing timeout log")?;
                if !read(&dir.join(log))?.lines().any(|s| s.trim_start().starts_with("FAIL ")) {
                    return Err(format!("timeout without a failing test: {name}"));
                }
            }
            _ => return Err(format!("incomplete mutation: {name}")),
        }
    }
    if let Some(name) = remaining.first() {
        return Err(format!("missing mutation result: {name}"));
    }
    if output.status.code() != Some(if timed_out { 3 } else { 0 }) {
        return Err("inconsistent cargo mutants exit status".to_owned());
    }
    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/gate/judge.rs"]
pub(in crate::gate) mod judge_cases;
