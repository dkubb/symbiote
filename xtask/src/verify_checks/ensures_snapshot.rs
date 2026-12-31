//! Compare the reviewed Verus postconditions with the current source.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use crate::read_dir_entries;
use crate::verus_runner::extract_exported_helper_ensures;

const SNAPSHOT_PATH: &str = "xtask/ensures-snapshot.txt";
const REVIEW_GUIDANCE: &str = "Run `cargo xtask verify --write-ensures` and review the diff. A weaker or removed clause removes a guarantee.";
const SOURCE_ROOTS: &[&str] = &[
    "crates/symbiote-context/src",
    "crates/symbiote-event-log/src",
    "crates/symbiote-kernel/src",
    "crates/symbiote-petri/src",
    "crates/symbiote-scheduler/src",
];

/// Entries are keyed by repository-relative path and qualified helper name.
type Snapshot = BTreeMap<(String, String), String>;

fn collect_snapshot(repo_root: &Path) -> Result<Snapshot, String> {
    let mut directories: Vec<_> = SOURCE_ROOTS
        .iter()
        .map(std::path::PathBuf::from)
        .filter(|path| repo_root.join(path).exists())
        .collect();
    let mut snapshot = Snapshot::new();
    while let Some(directory) = directories.pop() {
        for entry in read_dir_entries(&repo_root.join(&directory))? {
            let path = entry.path();
            let relative = directory.join(entry.file_name());
            if path.is_dir() {
                // Directory symlinks can point back to an ancestor.
                if !path.is_symlink() {
                    directories.push(relative);
                }
                continue;
            }
            if relative.extension() != Some(OsStr::new("rs")) {
                continue;
            }
            let relative = relative.display().to_string();
            let source = fs::read_to_string(path)
                .map_err(|err| format!("failed to read `{relative}`: {err}"))?;
            let helpers = extract_exported_helper_ensures(&source)
                .map_err(|err| format!("in `{relative}`: {err}"))?;
            for (name, clause) in helpers {
                // Encode literal line breaks without changing ordinary canonical clauses.
                let clause =
                    if clause.contains(['\n', '\r']) { format!("\\{clause:?}") } else { clause };
                snapshot.insert((relative.clone(), name), clause);
            }
        }
    }
    Ok(snapshot)
}

fn format_snapshot(snapshot: &Snapshot) -> String {
    let mut text = String::new();
    for ((path, name), clause) in snapshot {
        let _ = writeln!(text, "{path} {name}\n  {clause}");
    }
    text
}

fn parse_snapshot(text: &str) -> Result<Snapshot, String> {
    let lines: Vec<_> = text.lines().collect();
    let mut snapshot = Snapshot::new();
    for (index, entry) in lines.chunks(2).enumerate() {
        let line = index * 2 + 1;
        let invalid = || format!("invalid entry at line {line} of `{SNAPSHOT_PATH}`");
        let [header, clause] = entry else {
            return Err(invalid());
        };
        let (path, name) = header
            .rsplit_once(' ')
            .filter(|(path, name)| {
                Path::new(path).extension() == Some(OsStr::new("rs")) && !name.is_empty()
            })
            .ok_or_else(invalid)?;
        let clause =
            clause.strip_prefix("  ").filter(|clause| !clause.is_empty()).ok_or_else(invalid)?;
        if snapshot.insert((path.to_owned(), name.to_owned()), clause.to_owned()).is_some() {
            return Err(format!(
                "duplicate entry for `{name}` in `{path}` at line {line} of `{SNAPSHOT_PATH}`"
            ));
        }
    }
    Ok(snapshot)
}

pub(crate) fn write_ensures_snapshot(repo_root: &Path) -> Result<(), String> {
    let snapshot = collect_snapshot(repo_root)?;
    fs::write(repo_root.join(SNAPSHOT_PATH), format_snapshot(&snapshot))
        .map_err(|err| format!("failed to write `{SNAPSHOT_PATH}`: {err}"))
}

pub(crate) fn check_ensures_clauses(repo_root: &Path) -> Result<(), String> {
    let text = fs::read_to_string(repo_root.join(SNAPSHOT_PATH))
        .map_err(|err| format!("failed to read `{SNAPSHOT_PATH}`: {err}\n{REVIEW_GUIDANCE}"))?;
    let expected = parse_snapshot(&text).map_err(|err| format!("{err}\n{REVIEW_GUIDANCE}"))?;
    let actual = collect_snapshot(repo_root)?;

    let mut differences = String::new();
    for (helper, expected_clause) in &expected {
        let (path, name) = helper;
        match actual.get(helper) {
            None => {
                let _ = writeln!(differences, "removed postconditions for `{name}` in `{path}`");
            }
            Some(actual_clause) if actual_clause != expected_clause => {
                let _ = writeln!(
                    differences,
                    "changed postconditions for `{name}` in `{path}`:\n  expected: {expected_clause}\n  actual:   {actual_clause}"
                );
            }
            Some(_) => {}
        }
    }
    for (path, name) in actual.keys().filter(|helper| !expected.contains_key(*helper)) {
        let _ = writeln!(differences, "new postconditions for `{name}` in `{path}`");
    }
    if !differences.is_empty() {
        return Err(format!(
            "`{SNAPSHOT_PATH}` differs from source:\n{differences}{REVIEW_GUIDANCE}"
        ));
    }
    if text != format_snapshot(&actual) {
        return Err(format!(
            "`{SNAPSHOT_PATH}` is not in generated order or format\n{REVIEW_GUIDANCE}"
        ));
    }
    Ok(())
}
