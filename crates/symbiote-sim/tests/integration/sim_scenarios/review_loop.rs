//! `sym review` many times over a branch that others commit to, with one signal log.
//!
//! The repository answers `git` with a diff of commits that are made of labelled lines, so that the
//! findings follow from the labels and not from the text. It quotes names like `git`, and has lines
//! that look like headers. A command can fail, and the last line of a patch can be cut off.
//!
//! Oracles:
//! - a review has a result exactly if no command failed and the patch was whole;
//! - its files, crates, tags and findings are those of the commit, and also what it left out;
//! - each finding names the commit, and a file that has the finding, with the tags of that file;
//! - a result adds its signals to the log, and else the log stays;
//! - every diff describes only the commit that `rev-parse` named.

use std::cell::Cell;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use symbiote_adapter_cli::{
    CliTimeoutSecs, CommandSpec, ExitCode, ProcessError, ProcessExit, ProcessOutput, ProcessRunner,
};
use symbiote_babl::{ClaimStatus, MAX_AFFECTED_CRATES, MAX_LINKED_TAGS, SignalBody, WorkStratum};
use symbiote_babl_runner::review::{
    PACK_MANIFEST_FILE_NAME, PackManifestPath, PreferencesPath, ReviewOptions, ReviewSummary,
    RevisionRange, execute_review_with_runner_and_default_preferences,
};
use symbiote_babl_runner::types::OutputFormat;
use symbiote_babl_runner::watch::SignalLogPath;
use symbiote_runtime::sync_probe::with_sync;
use symbiote_sim::{SimError, SimRng};

use crate::runner_contract::{Scratch, check, fail};

const STEPS: usize = 12;
const BASE: &str = "main";
const HEAD: &str = "work";

const PACK: &str = r#"schema_version: 1
pack_id: dst-pack
version: "2026-12-v1"
authority_order:
  - explicit_owner_intent_and_preferences
hard_constraints:
  - id: no-unsafe
    rule: "Keep the code safe."
    detector: d1
  - id: no-python
    rule: "Keep scripts out."
    detector: d1
  - id: no-self-grading
    rule: "Keep commits separate."
    detector: d1
stratified_rubrics:
  L4:
    label: "L4"
    files:
      - r4.md
  L3:
    label: "L3"
    files:
      - r3.md
  L2:
    label: "L2"
    files:
      - r2.md
  L1:
    label: "L1"
    files:
      - r1.md
detectors:
  - id: d1
    stratum: L1
    tier: fast
    command: cargo lintone
    exit_semantics: fail-closed
  - id: d2
    stratum: L2
    tier: fast
    command: cargo linttwo
    exit_semantics: fail-closed
  - id: d3
    stratum: L3
    tier: fast
    command: cargo lintthree
    exit_semantics: fail-closed
  - id: d4
    stratum: L4
    tier: fast
    command: cargo lintfour
    exit_semantics: fail-closed
cross_review:
  mode: read-only
  isolation: revision-pinned-range
  disallowed_actions:
    - edit-files
  reviewers:
    - id: one
      target_strata: [L4]
      focus:
        - clarity
"#;

/// It is against the detector of `L1`, and against the rubric of `L4`. The one of `L2` about tables
/// does not matter for a review at `L4`.
const PREFERENCES: &str = "# Preferences

## Tools

- **No first lint:** Never run `lintone`.
  - `stratum`: L1
- **No table:** Avoid `tables` in the text.
  - `stratum`: L4
- **No table here:** Never write `tables`.
  - `stratum`: L2
- **Second lint:** Always run `linttwo`.
  - `stratum`: L2
";

/// What a line is, in a file of the kind that it matters for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Unsafe,
    Panic,
    Escape,
    /// Only in a manifest.
    Unpinned,
    Tag(&'static str),
}

const LINES: [(&str, Kind); 24] = [
    ("let x = 1;", Kind::Plain),
    ("", Kind::Plain),
    ("unsafe { go() }", Kind::Unsafe),
    ("let url = \"https://a.example\"; unsafe {}", Kind::Unsafe),
    ("#![forbid(unsafe_code)]", Kind::Plain),
    ("// unsafe { not this }", Kind::Plain),
    ("value.unwrap();", Kind::Panic),
    ("value.unwrap_or(1);", Kind::Plain),
    ("todo!()", Kind::Panic),
    ("assume(x > 1);", Kind::Escape),
    ("proof.admit();", Kind::Plain),
    ("admit();", Kind::Escape),
    ("image: tool:latest", Kind::Unpinned),
    ("# image: tool:latest", Kind::Plain),
    ("runs-on: linux-latest", Kind::Unpinned),
    ("dep = \"*\"", Kind::Unpinned),
    // These look like headers, once they have the sign of an added or a removed line.
    ("++ b/docs/notes.md", Kind::Plain),
    ("-- a/docs/notes.md", Kind::Plain),
    ("diff --git a/x b/x", Kind::Plain),
    ("@@ -1 +1 @@", Kind::Plain),
    ("\\ No newline at end of file", Kind::Plain),
    ("/// Bound to @SIM-12.", Kind::Tag("@SIM-12")),
    ("(@REVIEW-06)", Kind::Tag("@REVIEW-06")),
    ("mail@example-1 and @sim-1", Kind::Plain),
];

const PATHS: [&str; 19] = [
    "crates/one/src/lib.rs",
    "crates/one/src/two words.rs",
    "crates/two/src/\u{e9}t\u{e9}.rs",
    "crates/two/src/a\"b.rs",
    "crates/two/tests/t.rs",
    "crates/one/Cargo.toml",
    "apps/symbiote/src/main.rs",
    "xtask/src/main.rs",
    "Cargo.toml",
    ".github/workflows/ci.yml",
    "spec/features/sim.feature",
    "spec/PREFERENCES.md",
    "skills/one/SKILL.md",
    "docs/architecture.md",
    "docs/notes.md",
    "docs/b/ b/odd.md",
    " b/odd.md",
    "tools/run.py",
    "tools/OLD.PY",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Change {
    Added,
    Modified,
    Deleted,
    Renamed,
    Copied,
    /// A file that is now a link, which has a block for each side.
    TypeChanged,
    /// Only the mode of the file, so that there is no hunk.
    Mode,
    Binary,
}

const CHANGES: [Change; 8] = [
    Change::Added,
    Change::Modified,
    Change::Deleted,
    Change::Renamed,
    Change::Copied,
    Change::TypeChanged,
    Change::Mode,
    Change::Binary,
];

#[derive(Debug, Clone)]
struct File {
    path: String,
    /// The source of a rename or a copy.
    old: Option<String>,
    change: Change,
    /// Each hunk with its removed and its added lines.
    hunks: Vec<(usize, Vec<(String, Kind)>)>,
}

/// Write a name like `git` does with `core.quotePath`.
fn quoted(side: &str, path: &str) -> String {
    let name = format!("{side}{path}");
    if name.bytes().all(|byte| matches!(byte, b' '..=b'~') && byte != b'"' && byte != b'\\') {
        return name;
    }
    let mut told = String::from("\"");
    for byte in name.bytes() {
        match byte {
            b'"' | b'\\' => {
                told.push('\\');
                told.push(char::from(byte));
            }
            b' '..=b'~' => told.push(char::from(byte)),
            _ => drop(write!(told, "\\{byte:03o}")),
        }
    }
    told + "\""
}

impl File {
    fn lines(&self) -> impl Iterator<Item = Kind> {
        self.hunks.iter().flat_map(|(_, added)| added.iter().map(|(_, kind)| *kind))
    }

    fn ends(&self, end: &str) -> bool {
        self.path.to_ascii_lowercase().ends_with(end)
    }

    /// Whether the file has an added line of `kind`, in a file that it matters for.
    fn has(&self, kind: Kind) -> bool {
        let matters = if kind == Kind::Unpinned {
            self.path.ends_with("Cargo.toml") || self.ends(".yml")
        } else {
            self.ends(".rs")
        };
        matters && self.lines().any(|line| line == kind)
    }

    /// The names that the change is about. The source of a copy stays as it was.
    fn names(&self) -> impl Iterator<Item = &str> {
        let old = self.old.as_deref().filter(|_| self.change == Change::Renamed);
        core::iter::once(self.path.as_str()).chain(old)
    }

    fn status(&self) -> String {
        let (word, old) = match self.change {
            Change::Added => ("A", ""),
            Change::Modified | Change::Mode | Change::Binary => ("M", ""),
            Change::Deleted => ("D", ""),
            Change::TypeChanged => ("T", ""),
            Change::Renamed => ("R087", self.old.as_deref().unwrap_or_default()),
            Change::Copied => ("C100", self.old.as_deref().unwrap_or_default()),
        };
        let old = if old.is_empty() { String::new() } else { format!("{old}\0") };
        format!("{word}\0{old}{}\0", self.path)
    }

    /// The name in a `---` or `+++` line, which has a tab after a name with a space.
    fn marked(side: &str, path: &str) -> String {
        let name = quoted(side, path);
        let tab = if name.contains(' ') && !name.starts_with('"') { "\t" } else { "" };
        name + tab
    }

    fn patch(&self) -> String {
        let old = self.old.as_deref().unwrap_or(&self.path);
        let title = format!("diff --git {} {}\n", quoted("a/", old), quoted("b/", &self.path));
        let (from, to) = (Self::marked("a/", old), Self::marked("b/", &self.path));
        let mut told = title.clone();
        let (from, to) = match self.change {
            Change::Added => {
                told += "new file mode 100644\nindex 0000000..1111111\n";
                ("/dev/null", to.as_str())
            }
            Change::Deleted => {
                told += "deleted file mode 100644\nindex 1111111..0000000\n";
                (from.as_str(), "/dev/null")
            }
            Change::Mode => return told + "old mode 100644\nnew mode 100755\n",
            Change::Binary => {
                let names = format!("{} and {}", quoted("a/", old), quoted("b/", &self.path));
                return told
                    + "index 1111111..2222222 100644\nBinary files "
                    + &names
                    + " differ\n";
            }
            Change::TypeChanged => {
                told += "deleted file mode 100644\nindex 1111111..0000000\n";
                let _ = write!(told, "--- {from}\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n");
                told += &title;
                told += "new file mode 120000\nindex 0000000..2222222\n";
                ("/dev/null", to.as_str())
            }
            Change::Renamed | Change::Copied => {
                let word = if self.change == Change::Renamed { "rename" } else { "copy" };
                let (source, target) = (quoted("", old), quoted("", &self.path));
                let _ = write!(
                    told,
                    "similarity index 87%\n{word} from {source}\n{word} to {target}\n"
                );
                (from.as_str(), to.as_str())
            }
            Change::Modified => {
                told += "index 1111111..2222222 100644\n";
                (from.as_str(), to.as_str())
            }
        };
        if self.hunks.is_empty() {
            return told;
        }
        let _ = write!(told, "--- {from}\n+++ {to}\n");
        for (at, (removed, added)) in self.hunks.iter().enumerate() {
            let span = |count: usize| match count {
                1 => format!("{}", 10 * at + 1),
                _ => format!("{},{count}", 10 * at + 1),
            };
            let context = if at == 0 { "" } else { " fn before() {" };
            let _ = writeln!(told, "@@ -{} +{} @@{context}", span(*removed), span(added.len()));
            told += &"--- a/docs/old.md\n".repeat(*removed);
            for (line, _) in added {
                let _ = writeln!(told, "+{line}");
            }
            if at % 2 == 1 {
                told += "\\ No newline at end of file\n";
            }
        }
        told
    }
}

fn a_file(rng: &mut SimRng, path: String) -> File {
    let change = CHANGES[rng.next_usize_below(CHANGES.len())];
    let old = matches!(change, Change::Renamed | Change::Copied)
        .then(|| PATHS[rng.next_usize_below(PATHS.len())].to_owned())
        .filter(|old| *old != path);
    let change = if matches!(change, Change::Renamed | Change::Copied) && old.is_none() {
        Change::Modified
    } else {
        change
    };
    let mut hunks = Vec::new();
    let has_hunks = !matches!(change, Change::Mode | Change::Binary);
    for _ in 0..if has_hunks { 1 + rng.next_usize_below(2) } else { 0 } {
        let mut added = Vec::new();
        if change != Change::Deleted {
            for _ in 0..rng.next_usize_below(4) {
                let (line, kind) = LINES[rng.next_usize_below(LINES.len())];
                added.push((line.to_owned(), kind));
            }
        }
        let removed = if matches!(change, Change::Added | Change::TypeChanged) {
            0
        } else {
            rng.next_usize_below(3)
        };
        if removed + added.len() > 0 {
            hunks.push((removed, added));
        }
    }
    File { path, old, change, hunks }
}

/// The changes from the base to a commit.
#[derive(Debug, Clone)]
struct Commit {
    id: String,
    files: Vec<File>,
    /// More tags than a signal can have, all in the first file.
    tags: usize,
}

fn a_commit(rng: &mut SimRng, number: usize) -> Commit {
    let mut paths: BTreeSet<String> = (0..rng.next_usize_below(6))
        .map(|_| PATHS[rng.next_usize_below(PATHS.len())].to_owned())
        .collect();
    if rng.chance_percent(8) {
        let many = MAX_AFFECTED_CRATES - 2 + rng.next_usize_below(6);
        paths.extend((0..many).map(|at| format!("crates/many{at:03}/src/lib.rs")));
    }
    let mut files: Vec<File> = paths.into_iter().map(|path| a_file(rng, path)).collect();
    let mut tags = 0;
    if rng.chance_percent(8)
        && let Some(file) = files.iter_mut().find(|file| file.change == Change::Modified)
    {
        tags = MAX_LINKED_TAGS - 2 + rng.next_usize_below(6);
        let lines = (0..tags).map(|at| (format!("// @MANY-{at:03}"), Kind::Plain)).collect();
        file.hunks.push((0, lines));
    }
    Commit { id: format!("{number:040x}"), files, tags }
}

/// The tags in `files`, of which at most two are not of the many.
fn tags_of<'a>(files: impl Iterator<Item = &'a File>) -> BTreeSet<String> {
    let mut tags = BTreeSet::new();
    for (line, kind) in files.flat_map(|file| file.hunks.iter().flat_map(|(_, added)| added)) {
        if let Kind::Tag(tag) = kind {
            let _ = tags.insert((*tag).to_owned());
        } else if let Some(tag) = line.strip_prefix("// @MANY-") {
            let _ = tags.insert(format!("@MANY-{tag}"));
        }
    }
    tags
}

fn is_rust(path: &str) -> bool {
    path.rsplit_once('.').is_some_and(|(_, end)| end == "rs")
}

fn crate_of(path: &str) -> Option<&str> {
    match path.split('/').collect::<Vec<_>>().as_slice() {
        ["crates", name, _, ..] => Some(name),
        ["apps", "symbiote", _, ..] => Some("symbiote"),
        ["xtask", _, ..] => Some("xtask"),
        _ => None,
    }
}

/// A signal that a review should have.
struct Finding {
    rule: &'static str,
    status: ClaimStatus,
    text: &'static str,
    /// The files that it can be about, for a finding of one file.
    files: Option<Vec<String>>,
}

impl Commit {
    fn touches(&self, is_it: impl Fn(&str) -> bool) -> bool {
        self.files.iter().any(|file| file.names().any(&is_it))
    }

    fn findings(&self, stratum: WorkStratum) -> Vec<Finding> {
        let mut found = Vec::new();
        let mut in_file = |rule, text, is_it: &dyn Fn(&File) -> bool| {
            let files: Vec<String> = self
                .files
                .iter()
                .filter(|file| is_it(file))
                .map(|file| file.path.clone())
                .collect();
            if !files.is_empty() {
                let status = ClaimStatus::Observed;
                found.push(Finding { rule, status, text, files: Some(files) });
            }
        };
        in_file("no-unsafe", "added unsafe", &|file| file.has(Kind::Unsafe));
        in_file("no-python", "added or modified Python", &|file| {
            file.ends(".py") && file.change != Change::Deleted
        });
        match stratum {
            WorkStratum::L1 => in_file("d1", "added panic", &|file| file.has(Kind::Panic)),
            WorkStratum::L2 => in_file("d2", "added proof", &|file| file.has(Kind::Escape)),
            WorkStratum::L3 => in_file("d3", "added unpinned", &|file| file.has(Kind::Unpinned)),
            WorkStratum::L4 => {}
        }
        let mut in_range = |rule, text, is_found: bool| {
            if is_found {
                found.push(Finding { rule, status: ClaimStatus::Inferred, text, files: None });
            }
        };
        let is_policy = |path: &str| path.starts_with("skills/") || path == "spec/PREFERENCES.md";
        let has_product =
            self.touches(|path| path.starts_with("crates/") || path.starts_with("apps/"));
        let has_process = self.touches(|path| is_policy(path) || path.starts_with("xtask/"));
        in_range("no-self-grading", "revision range mixes product", has_product && has_process);
        match stratum {
            WorkStratum::L1 => {}
            WorkStratum::L2 => {
                let has_code = self.touches(|path| path.contains("/src/") && is_rust(path));
                let has_spec = self.touches(|path| path.starts_with("spec/features/"));
                in_range("d2", "changed Rust source modules without", has_code && !has_spec);
            }
            WorkStratum::L3 => {
                let has_manifest = self.touches(|path| path.ends_with("Cargo.toml"));
                let has_text = self.touches(|path| path == "docs/architecture.md");
                in_range("d3", "changed crate manifest without", has_manifest && !has_text);
            }
            WorkStratum::L4 => in_range("d4", "modified governance", self.touches(is_policy)),
        }
        found
    }
}

/// Counters returned by [`run_review_loop_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReviewLoopReport {
    findings: usize,
    clean: usize,
    tensions: usize,
    faults: usize,
    cut: usize,
    moved: usize,
    many_crates: usize,
    many_tags: usize,
    torn: usize,
    unlogged: usize,
}

struct Repository<'a> {
    rng: &'a mut SimRng,
    report: &'a mut ReviewLoopReport,
    commits: Vec<Commit>,
    /// Someone commits after this many commands.
    moves_after: Option<usize>,
    commands: usize,
    failed: bool,
    /// The commit that the name of the branch was resolved to.
    named: Option<usize>,
    /// The commit that each diff was of.
    described: BTreeSet<usize>,
    broken: Option<&'static str>,
}

impl Repository<'_> {
    /// The commit of a name or an id.
    fn find(&self, name: &str) -> Option<usize> {
        let last = self.commits.len().checked_sub(1);
        if name == HEAD { last } else { self.commits.iter().position(|known| known.id == name) }
    }

    fn answer(&mut self, words: &[&str]) -> Option<String> {
        if let ["rev-parse", "--verify", "--quiet", name] = words {
            let name = name.strip_suffix("^{commit}")?;
            if name == BASE {
                return Some(format!("{}\n", "f".repeat(40)));
            }
            let at = self.find(name)?;
            self.named = Some(at);
            return Some(format!("{}\n", self.commits[at].id));
        }
        let [rest @ .., range, "--"] = words else { return None };
        let (base, head) = range.split_once("..")?;
        if base != BASE && base != "f".repeat(40) {
            return None;
        }
        let at = self.find(head)?;
        let _ = self.described.insert(at);
        // Settings of the user must not change the text of the diff.
        if !["--no-ext-diff", "--no-textconv", "--no-relative"]
            .iter()
            .all(|word| rest.contains(word))
        {
            return None;
        }
        let files = &self.commits[at].files;
        if rest.starts_with(&["diff", "--name-status", "-z"]) {
            return Some(files.iter().map(File::status).collect());
        }
        let needed = ["--unified=0", "--no-color", "--src-prefix=a/", "--dst-prefix=b/"];
        if rest.first() != Some(&"diff") || !needed.iter().all(|word| rest.contains(word)) {
            return None;
        }
        let patch: String = files.iter().map(File::patch).collect();
        let ends_in_hunk = files.last().is_some_and(|file| {
            file.hunks.last().is_some_and(|(_, added)| !added.is_empty() && file.hunks.len() == 1)
        });
        if ends_in_hunk && self.rng.chance_percent(8) {
            self.failed = true;
            self.report.cut += 1;
            let end = patch.trim_end_matches('\n').rfind("\n+").map_or(0, |end| end + 1);
            return Some(patch[..end].to_owned());
        }
        Some(patch)
    }
}

impl ProcessRunner for Repository<'_> {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        if self.failed {
            self.broken = Some("review_goes_on_after_a_failure");
        }
        self.commands += 1;
        if self.rng.chance_percent(4) {
            self.failed = true;
            self.report.faults += 1;
            return match self.rng.next_usize_below(3) {
                0 => Err(ProcessError::IoFailed("made to fail".to_owned())),
                1 => Err(ProcessError::TimedOut { timeout: CliTimeoutSecs::DEFAULT }),
                _ => Ok(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::new(128)),
                    String::new(),
                    "fatal: made to fail".to_owned(),
                )),
            };
        }
        let words: Vec<&str> =
            spec.args.as_slice().iter().map(symbiote_adapter_cli::CommandArg::as_str).collect();
        let answer = if spec.program.as_str() == "git" { self.answer(&words) } else { None };
        if self.moves_after == Some(self.commands) {
            let next = a_commit(self.rng, self.commits.len() + 1);
            self.commits.push(next);
        }
        let Some(text) = answer else {
            self.broken = Some("review_unknown_command");
            return Err(ProcessError::NoScriptedResponse);
        };
        Ok(ProcessOutput::new(ProcessExit::Exited(ExitCode::new(0)), text, String::new()))
    }
}

fn made<T, E>(result: Result<T, E>) -> Result<T, SimError> {
    result.map_err(|_| fail("review_fixture"))
}

/// Whether `told` is what fits of `all`, with the number of what was left out.
fn is_capped(told: &BTreeSet<String>, omitted: usize, all: &BTreeSet<String>, most: usize) -> bool {
    told.is_subset(all) && told.len() == all.len().min(most) && omitted == all.len() - told.len()
}

fn told_tags(event: &symbiote_babl::SignalEvent) -> BTreeSet<String> {
    event.linked_tags().as_slice().iter().map(ToString::to_string).collect()
}

/// Whether [`PREFERENCES`] and [`PACK`] do not agree at `stratum`.
const fn has_tension(stratum: WorkStratum) -> bool {
    matches!(stratum, WorkStratum::L1 | WorkStratum::L4)
}

/// Compare a result with the commit that it describes.
fn check_told(told: &ReviewSummary, named: &str, commit: &Commit) -> Result<(), SimError> {
    check(told.head_commit_oid.as_str() == named, "review_names_another_commit")?;
    let files: BTreeSet<&str> = commit.files.iter().map(|file| file.path.as_str()).collect();
    check(told.changed_files.iter().map(String::as_str).eq(files), "review_files")?;
    let paths = commit.files.iter().flat_map(File::names);
    let crates: BTreeSet<String> = paths.filter_map(crate_of).map(str::to_owned).collect();
    let told_crates: BTreeSet<String> =
        told.affected_crates.as_slice().iter().map(|name| name.as_str().to_owned()).collect();
    let is_right =
        is_capped(&told_crates, told.omitted_affected_crates, &crates, MAX_AFFECTED_CRATES);
    check(is_right, "review_crates")?;
    let range_tags = tags_of(commit.files.iter());

    let expected = commit.findings(told.stratum);
    let (mut seen, mut tensions) = (Vec::new(), 0);
    for event in &told.signals {
        check(event.commit_oid().as_str() == named, "review_signal_of_another_commit")?;
        check(event.affected_crates() == &told.affected_crates, "review_signal_crates")?;
        check(event.stratum() == told.stratum, "review_signal_stratum")?;
        let tags = told_tags(event);
        if let SignalBody::Observation(observed) = event.body() {
            let summary = observed.summary.as_str();
            let at = expected.iter().position(|finding| {
                summary.contains(&format!(" rule={}] {}", finding.rule, finding.text))
            });
            let at = at.ok_or_else(|| fail("review_finding_without_a_reason"))?;
            check(!seen.contains(&at), "review_finding_twice")?;
            seen.push(at);
            let finding = &expected[at];
            check(event.status() == finding.status, "review_finding_status")?;
            let is_of_file = |path: &&String| {
                let name: String =
                    path.chars()
                        .map(|c| {
                            if c.is_ascii() {
                                c.to_string()
                            } else {
                                c.escape_unicode().to_string()
                            }
                        })
                        .collect();
                summary.ends_with(&format!("`{name}`"))
            };
            let own = match &finding.files {
                Some(files) => {
                    let path = files.iter().find(is_of_file);
                    let path = path.ok_or_else(|| fail("review_finding_in_another_file"))?;
                    // The file of a script is not read, so its finding has the tags of all.
                    if finding.rule == "no-python" {
                        range_tags.clone()
                    } else {
                        tags_of(commit.files.iter().filter(|file| file.path == *path))
                    }
                }
                None => range_tags.clone(),
            };
            let omitted = own.len() - own.len().min(MAX_LINKED_TAGS);
            check(is_capped(&tags, omitted, &own, MAX_LINKED_TAGS), "review_finding_tags")?;
        } else {
            tensions += 1;
            check(event.status() == ClaimStatus::Contested, "review_tension_status")?;
        }
    }
    check(seen.len() == expected.len(), "review_finding_missing")?;
    let expected = usize::from(has_tension(told.stratum));
    check(tensions == expected, "review_tensions")?;
    let omitted = range_tags.len().saturating_sub(MAX_LINKED_TAGS);
    check(told.omitted_linked_tags == omitted, "review_omitted_tags")
}

struct Desk {
    _dir: Scratch,
    root: PathBuf,
    log: PathBuf,
    commits: Vec<Commit>,
}

impl Desk {
    fn new(rng: &mut SimRng) -> Result<Self, SimError> {
        let dir = Scratch::new().ok_or_else(|| fail("review_fixture"))?;
        let root = dir.path().to_path_buf();
        made(fs::write(root.join(PACK_MANIFEST_FILE_NAME), PACK))?;
        for (name, text) in [
            ("r1.md", "- Look.\n"),
            ("r2.md", "- Look.\n"),
            ("r3.md", "- Look.\n"),
            ("r4.md", "- Always use `tables`.\n"),
            ("preferences.md", PREFERENCES),
        ] {
            made(fs::write(root.join(name), text))?;
        }
        let log = root.join("signals.jsonl");
        Ok(Self { _dir: dir, root, log, commits: vec![a_commit(rng, 1)] })
    }

    fn options(&self, stratum: WorkStratum, has_log: bool) -> Result<ReviewOptions, SimError> {
        let text = |path: PathBuf| path.to_string_lossy().into_owned();
        let log = has_log.then(|| SignalLogPath::try_new(text(self.log.clone())));
        Ok(ReviewOptions {
            pack: made(PackManifestPath::try_new(text(self.root.clone())))?,
            rev: made(RevisionRange::parse(&format!("{BASE}..{HEAD}")))?,
            stratum,
            output_log: made(log.transpose())?,
            preferences: Some(made(PreferencesPath::try_new(text(
                self.root.join("preferences.md"),
            )))?),
            format: OutputFormat::Json,
        })
    }

    fn review(
        &mut self,
        rng: &mut SimRng,
        report: &mut ReviewLoopReport,
        syncs: &Cell<bool>,
    ) -> Result<(), SimError> {
        if rng.chance_percent(60) {
            self.commits.push(a_commit(rng, self.commits.len() + 1));
        }
        let strata = [WorkStratum::L1, WorkStratum::L2, WorkStratum::L3, WorkStratum::L4];
        let has_log = !rng.chance_percent(15);
        let options = self.options(strata[rng.next_usize_below(4)], has_log)?;
        let before = fs::read(&self.log).unwrap_or_default();
        let is_torn = !before.is_empty() && rng.chance_percent(15);
        if is_torn {
            made(fs::write(&self.log, [before.as_slice(), b"{\"torn"].concat()))?;
        }
        let cannot_sync = has_log && rng.chance_percent(5);
        syncs.set(!cannot_sync);
        let start = self.commits.len();
        let moves_after = rng.chance_percent(15).then(|| 1 + rng.next_usize_below(3));
        let mut git = Repository {
            rng,
            report,
            commits: self.commits.clone(),
            moves_after,
            commands: 0,
            failed: false,
            named: None,
            described: BTreeSet::new(),
            broken: None,
        };
        let told = execute_review_with_runner_and_default_preferences(&options, &mut git, None);
        syncs.set(true);
        if let Some(broken) = git.broken {
            return Err(fail(broken));
        }
        self.commits = git.commits;
        let (failed, named, described) = (git.failed, git.named, git.described);
        report.moved += usize::from(self.commits.len() > start);
        if let Some(named) = named {
            check(described.iter().all(|&at| at == named), "review_describes_another_commit")?;
        }
        if let (false, Some(at)) = (failed, described.first()) {
            let has_signals = has_tension(options.stratum)
                || !self.commits[*at].findings(options.stratum).is_empty();
            check(told.is_ok() != (cannot_sync && has_signals), "review_result")?;
        }
        check(!failed || told.is_err(), "review_result_of_a_failure")?;

        let after = fs::read(&self.log).unwrap_or_default();
        let has_new = has_log && told.as_ref().is_ok_and(|told| !told.signals.is_empty());
        if !has_new {
            // The end of the log can have been repaired, and is so for the next command.
            let kept = after.strip_suffix(b"{\"torn").unwrap_or(&after);
            check(kept == before, "review_log_changed")?;
            made(if is_torn { fs::write(&self.log, &before) } else { Ok(()) })?;
        }
        let Ok(told) = told else { return Ok(()) };
        if let (Some(named), Some(at)) = (named, described.first()) {
            let commit = &self.commits[*at];
            check_told(&told, &self.commits[named].id, commit)?;
            report.many_crates += usize::from(told.omitted_affected_crates > 0);
            report.many_tags += usize::from(commit.tags > MAX_LINKED_TAGS);
        }
        let observed = told.signals.iter().filter(|event| event.status() != ClaimStatus::Contested);
        let observed = observed.count();
        report.findings += observed;
        report.clean += usize::from(observed == 0);
        report.tensions += told.signals.len() - observed;
        report.unlogged += usize::from(!has_log);
        if !has_new {
            return Ok(());
        }
        report.torn += usize::from(is_torn);
        let mut expected = before;
        for event in &told.signals {
            expected.extend(serde_json::json!(event).to_string().into_bytes());
            expected.push(b'\n');
        }
        check(after == expected, "review_log_signals")
    }
}

/// Review a branch that others commit to.
pub(crate) fn run_review_loop_chaos(seed: u64) -> Result<ReviewLoopReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x2f8e_91c3);
    let mut report = ReviewLoopReport::default();
    let mut desk = Desk::new(&mut rng)?;
    let syncs = Rc::new(Cell::new(true));
    let asked = Rc::clone(&syncs);
    let sync = move |_: &fs::File| {
        if asked.get() { Ok(()) } else { Err(std::io::Error::other("made to fail")) }
    };
    with_sync(Rc::new(sync), || {
        for _ in 0..STEPS {
            desk.review(&mut rng, &mut report, &syncs)?;
        }
        Ok(())
    })?;
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-48`).
#[test]
fn a_review_tells_what_the_commits_have() {
    let mut total = [0_usize; 10];
    for seed in 1..=150 {
        let ran = run_review_loop_chaos(seed);
        assert!(ran.is_ok(), "review loop seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        for (sum, count) in total.iter_mut().zip([
            ran.findings,
            ran.clean,
            ran.tensions,
            ran.faults,
            ran.cut,
            ran.moved,
            ran.many_crates,
            ran.many_tags,
            ran.torn,
            ran.unlogged,
        ]) {
            *sum += count;
        }
    }
    assert!(total.iter().all(|count| *count > 0), "{total:?}");
}

fn review_two_shortcuts() -> Result<ReviewSummary, SimError> {
    let desk = Desk::new(&mut SimRng::from_u64(1))?;
    let options = desk.options(WorkStratum::L1, false)?;
    let mut git = symbiote_adapter_cli::FakeProcessRunner::new();
    git.push_stdout("a".repeat(40));
    git.push_stdout("b".repeat(40));
    git.push_stdout("A\0read.rs\0A\0write.rs\0".to_owned());
    git.push_stdout(
        concat!(
            "diff --git a/read.rs b/read.rs\n--- /dev/null\n+++ b/read.rs\n@@ -0,0 +1 @@\n",
            "+fn read() { load().unwrap(); } // @APP-01\n",
            "diff --git a/write.rs b/write.rs\n--- /dev/null\n+++ b/write.rs\n@@ -0,0 +1 @@\n",
            "+fn write() { save().expect(\"save\"); } // @APP-02\n",
        )
        .to_owned(),
    );
    made(execute_review_with_runner_and_default_preferences(&options, &mut git, None))
}

/// Known flaw: `T-BUG-REVIEW-ONLY-FIRST-FILE`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "review lost the second file's panic shortcut")]
fn reports_panic_shortcuts_in_both_files() {
    let result = review_two_shortcuts();
    assert!(result.is_ok(), "{result:?}");
    let Ok(review) = result else { return };
    assert_eq!(review.changed_files, ["read.rs", "write.rs"]);
    let reported = |file: &str, tag: &str| {
        review.signals.iter().any(|event| {
            matches!(event.body(), SignalBody::Observation(obs) if obs.summary.as_str().contains(file))
                && told_tags(event) == BTreeSet::from([tag.to_owned()])
        })
    };
    assert!(reported("read.rs", "@APP-01"));
    assert!(reported("write.rs", "@APP-02"), "review lost the second file's panic shortcut");
}

/// Known flaw: `T-BUG-REVIEW-MISSES-UNWRAP-BY-PATH`. Remove `should_panic` with the fix.
///
/// Bound to `spec/features/review.feature` (`@REVIEW-07`).
#[test]
#[should_panic(expected = "review missed these panic shortcuts")]
fn reports_panic_shortcuts_named_by_path() {
    let reports = |line: &str| -> Result<bool, SimError> {
        let desk = Desk::new(&mut SimRng::from_u64(1))?;
        let options = desk.options(WorkStratum::L1, false)?;
        let mut git = symbiote_adapter_cli::FakeProcessRunner::new();
        git.push_stdout("a".repeat(40));
        git.push_stdout("b".repeat(40));
        git.push_stdout("A\0read.rs\0".to_owned());
        git.push_stdout(format!(
            "diff --git a/read.rs b/read.rs\n--- /dev/null\n+++ b/read.rs\n@@ -0,0 +1 @@\n+{line}\n"
        ));
        let review =
            made(execute_review_with_runner_and_default_preferences(&options, &mut git, None))?;
        Ok(review.signals.iter().any(|event| {
            matches!(event.body(), SignalBody::Observation(seen)
                if seen.summary.as_str().ends_with("added panic-prone shortcut in `read.rs`"))
        }))
    };
    assert_eq!(reports("let a = x.unwrap();"), Ok(true));
    assert_eq!(reports("let a = x.unwrap_or(1);"), Ok(false));
    let forms: [&str; 2] = ["let a = Result::unwrap(x);", "let a = all.map(Option::unwrap);"];
    let missed: Vec<_> = forms.iter().filter(|form| reports(form) != Ok(true)).collect();
    assert!(missed.is_empty(), "review missed these panic shortcuts: {missed:?}");
}
