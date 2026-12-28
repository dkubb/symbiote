//! What `sym review` reads from the two `git diff` outputs of a range.
//!
//! Each seed makes a set of changed files, and writes for it what `git` writes: the list of names
//! with NUL characters, and the patch without context lines. The files are added, changed, deleted,
//! renamed, copied, or get another mode or type, and some are binary. The names have spaces,
//! quotes, control characters, and parts that look like a header. The lines of the files look like
//! headers too. Then one thing in the output is made wrong, as if it was cut or changed.
//!
//! Oracles:
//! - each changed file is there once, with its status and old name;
//! - each added line belongs to its file, in order, and no line of a file is taken for a header;
//! - the crates and tags are those of the changed files and their added lines;
//! - an output with one wrong thing is refused.

use core::fmt::Write as _;
use std::collections::BTreeSet;

use symbiote_babl::CrateName;
use symbiote_babl_runner::review::{
    DiffFileChange, DiffFileStatus, check_patch_accounts_for_changed_files, derive_affected_crates,
    extract_linked_tags_for_file, parse_diff_name_status, parse_diff_patch,
};
use symbiote_sim::{OracleError, SimError, SimRng};

const PARTS: [&str; 26] = [
    "a",
    "b",
    " ",
    " b",
    "b ",
    "\t",
    "\"",
    "\\",
    "é",
    "日",
    "\n",
    "\r",
    "\u{1b}",
    "\u{7f}",
    "\u{7}",
    "=>",
    "{",
    "'",
    "+++ b",
    "#",
    ".rs",
    "~",
    "-",
    "@@",
    "\\303",
    "diff --git a",
];
const FOLDERS: [&str; 9] =
    ["", "", "a b/", "x b/y/", "é/", "crates/one/", "crates/two/src/", "xtask/", "apps/symbiote/"];
const LINES: [&str; 22] = [
    "x",
    "",
    " ",
    "\t",
    "+++ b/q",
    "++ b/q",
    "--- a/q",
    "-- a/q",
    "diff --git a/q b/q",
    "@@ -1 +1 @@",
    "@@ -0,0 +1,9 @@",
    "\\ No newline at end of file",
    "rename to q",
    "copy to q",
    "+",
    "-",
    "cr\rin",
    "end\r",
    "\u{2028}",
    "see @SIM-01, @SIM-12",
    "é (@APP-01)",
    "Binary files a/q and b/q differ",
];
const TAGS: [(&str, &[&str]); 2] =
    [("see @SIM-01, @SIM-12", &["@SIM-01", "@SIM-12"]), ("é (@APP-01)", &["@APP-01"])];

/// How often each case was reached in a seed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReviewDiffReport {
    files: usize,
    renames: usize,
    quoted: usize,
    added: usize,
    crates: usize,
    tags: usize,
    refused: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn pick<T: Copy>(rng: &mut SimRng, from: &[T]) -> T {
    from[rng.next_usize_below(from.len())]
}

/// Lines that go out and lines that come in at one place.
#[derive(Debug, Clone)]
struct Hunk {
    old: Vec<&'static str>,
    new: Vec<&'static str>,
}

#[derive(Debug, Clone)]
struct Change {
    status: DiffFileStatus,
    old: Option<String>,
    path: String,
    hunks: Vec<Hunk>,
    is_binary: bool,
}

/// One thing that is wrong in the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Wrong {
    Nothing,
    LineLost,
    LineMore,
    FileNotInPatch,
    FileNotInNames,
    NamesCut,
    Status,
    Quote,
    Escape,
    Prefix,
    Hunk,
}

fn name(rng: &mut SimRng) -> String {
    let mut out = pick(rng, &FOLDERS).to_owned();
    for _ in 0..=rng.next_usize_below(4) {
        out.push_str(pick(rng, &PARTS));
    }
    out
}

fn lines(rng: &mut SimRng, most: usize) -> Vec<&'static str> {
    (0..rng.next_usize_below(most + 1)).map(|_| pick(rng, &LINES)).collect()
}

fn hunk(rng: &mut SimRng, has_old: bool, has_new: bool) -> Hunk {
    let old = if has_old { lines(rng, 3) } else { Vec::new() };
    let mut new = if has_new { lines(rng, 4) } else { Vec::new() };
    let mut old = old;
    if old.is_empty() && new.is_empty() {
        if has_new { &mut new } else { &mut old }.push("x");
    }
    Hunk { old, new }
}

fn change(rng: &mut SimRng, path: String, old: String) -> Change {
    let status = pick(
        rng,
        &[
            DiffFileStatus::Added,
            DiffFileStatus::Modified,
            DiffFileStatus::Modified,
            DiffFileStatus::Deleted,
            DiffFileStatus::Renamed,
            DiffFileStatus::Copied,
            DiffFileStatus::TypeChanged,
        ],
    );
    let is_binary = rng.chance_percent(15);
    let is_added = status == DiffFileStatus::Added;
    let is_deleted = status == DiffFileStatus::Deleted;
    // A file that is new or gone has one hunk, and none if it is empty.
    let most = if is_added || is_deleted { 1 } else { 3 };
    let count = if is_binary { 0 } else { rng.next_usize_below(most + 1) };
    let hunks = (0..count).map(|_| hunk(rng, !is_added, !is_deleted)).collect();
    let old = status.has_source_path().then_some(old);
    Change { status, old, path, hunks, is_binary }
}

/// Writes the output of `git` for the changes.
struct Writer<'a> {
    patch: String,
    rng: &'a mut SimRng,
    report: &'a mut ReviewDiffReport,
    /// `core.quotePath`: characters that are not ASCII are written as octal numbers.
    quotes_all: bool,
    wrong: Wrong,
}

impl Writer<'_> {
    /// Whether this is the place for the wrong thing. It is used once.
    fn spoils(&mut self, wrong: Wrong) -> bool {
        let is_here = self.wrong == wrong;
        if is_here {
            self.wrong = Wrong::Nothing;
        }
        is_here
    }

    fn quoted(&mut self, prefix: &str, path: &str) -> String {
        let is_special = |ch: char| {
            ch.is_ascii_control() || matches!(ch, '"' | '\\') || (self.quotes_all && !ch.is_ascii())
        };
        if !path.chars().any(is_special) {
            return format!("{prefix}{path}");
        }
        self.report.quoted += 1;
        let mut out = format!("\"{prefix}");
        for ch in path.chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\u{7}' => out.push_str("\\a"),
                '\t' => out.push_str("\\t"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                ch if is_special(ch) => {
                    for byte in ch.encode_utf8(&mut [0; 4]).bytes() {
                        let _ = write!(out, "\\{byte:03o}");
                    }
                }
                ch => out.push(ch),
            }
        }
        if self.spoils(Wrong::Escape) {
            out.push_str("\\q");
        }
        if !self.spoils(Wrong::Quote) {
            out.push('"');
        }
        out
    }

    fn side(&mut self, sign: &str, prefix: &str, path: &str, is_there: bool) {
        if is_there {
            let prefix = if sign == "+++" && self.spoils(Wrong::Prefix) { "c/" } else { prefix };
            let name = self.quoted(prefix, path);
            let end = if path.contains(' ') { "\t" } else { "" };
            let _ = writeln!(self.patch, "{sign} {name}{end}");
        } else {
            let _ = writeln!(self.patch, "{sign} /dev/null");
        }
    }

    fn hunks(&mut self, hunks: &[Hunk]) {
        for (at, hunk) in hunks.iter().enumerate() {
            let is_last = at + 1 == hunks.len();
            let span = |count: usize| {
                let start = at * 10 + usize::from(count > 0);
                if count == 1 { format!("{start}") } else { format!("{start},{count}") }
            };
            let around = pick(self.rng, &["", " fn a()", " @@ b", " +++ b/q"]);
            let end = if self.spoils(Wrong::Hunk) { "" } else { " @@" };
            let around = if end.is_empty() { "" } else { around };
            let (old, new) = (span(hunk.old.len()), span(hunk.new.len()));
            let _ = writeln!(self.patch, "@@ -{old} +{new}{end}{around}");
            for (sign, lines) in [('-', &hunk.old), ('+', &hunk.new)] {
                let is_short = !lines.is_empty() && self.spoils(Wrong::LineLost);
                for line in lines.iter().skip(usize::from(is_short)) {
                    let _ = writeln!(self.patch, "{sign}{line}");
                }
                if is_last && !lines.is_empty() && self.rng.chance_percent(20) {
                    self.patch.push_str("\\ No newline at end of file\n");
                }
            }
        }
    }

    /// One file from one side to the other. A changed type is written as two of these.
    fn file(&mut self, change: &Change, hunks: &[Hunk], has_old: bool, has_new: bool) {
        let from = change.old.as_ref().unwrap_or(&change.path);
        let (a, b) = (self.quoted("a/", from), self.quoted("b/", &change.path));
        let _ = writeln!(self.patch, "diff --git {a} {b}");
        if !has_old {
            self.patch.push_str("new file mode 100644\n");
        } else if !has_new {
            self.patch.push_str("deleted file mode 100644\n");
        } else if hunks.is_empty() && change.old.is_none() && !change.is_binary {
            self.patch.push_str("old mode 100644\nnew mode 100755\n");
        }
        if let Some(old) = &change.old {
            let verb = if change.status == DiffFileStatus::Renamed { "rename" } else { "copy" };
            let (from, to) = (self.quoted("", old), self.quoted("", &change.path));
            let _ =
                writeln!(self.patch, "similarity index 90%\n{verb} from {from}\n{verb} to {to}");
        }
        if change.is_binary {
            let _ = writeln!(self.patch, "index 1..2 100644\nBinary files {a} and {b} differ");
        } else if !hunks.is_empty() {
            self.patch.push_str("index 1111111..2222222 100644\n");
            self.side("---", "a/", from, has_old);
            self.side("+++", "b/", &change.path, has_new);
            self.hunks(hunks);
        }
    }

    fn change(&mut self, change: &Change) {
        match change.status {
            DiffFileStatus::Added => self.file(change, &change.hunks, false, true),
            DiffFileStatus::Deleted => self.file(change, &change.hunks, true, false),
            DiffFileStatus::TypeChanged => {
                self.file(change, &[], true, false);
                let new: Vec<_> = change.hunks.iter().flat_map(|hunk| hunk.new.clone()).collect();
                let new = Hunk { old: Vec::new(), new };
                let hunks = if new.new.is_empty() { Vec::new() } else { vec![new] };
                self.file(change, &hunks, false, true);
            }
            DiffFileStatus::Modified
            | DiffFileStatus::Renamed
            | DiffFileStatus::Copied
            | DiffFileStatus::Unmerged
            | DiffFileStatus::Unknown
            | DiffFileStatus::Broken => self.file(change, &change.hunks, true, true),
        }
    }
}

fn write(
    rng: &mut SimRng,
    report: &mut ReviewDiffReport,
    changes: &[Change],
    wrong: Wrong,
) -> (String, String, bool) {
    let mut names = String::new();
    for (at, change) in changes.iter().enumerate() {
        if wrong == Wrong::FileNotInNames && at == 0 {
            continue;
        }
        names.push_str(if wrong == Wrong::Status && at == 0 { "Q" } else { "" });
        names.push_str(change.status.as_str());
        if let Some(old) = &change.old {
            let score = 50 + rng.next_usize_below(51);
            let _ = write!(names, "{score:03}\0{old}");
        }
        let _ = write!(names, "\0{}\0", change.path);
    }
    if wrong == Wrong::NamesCut {
        let _ = names.pop();
    }
    let quotes_all = rng.chance_percent(60);
    let mut writer = Writer { patch: String::new(), rng, report, quotes_all, wrong };
    for (at, change) in changes.iter().enumerate() {
        if wrong != Wrong::FileNotInPatch || at > 0 {
            writer.change(change);
        }
    }
    if writer.spoils(Wrong::LineMore) {
        // A hunk whose lines are one more than it says, and are not the start of a header.
        writer.patch.push_str("--- /dev/null\n+++ b/q\n@@ -0,0 +1,2 @@\n+a\n");
    }
    // The writer uses up a wrong thing that has a place in the patch.
    let is_done = writer.wrong == Wrong::Nothing
        || matches!(
            wrong,
            Wrong::FileNotInPatch | Wrong::FileNotInNames | Wrong::NamesCut | Wrong::Status
        );
    (names, writer.patch, is_done)
}

type Added = Vec<(String, String)>;

fn read(names: &str, patch: &str) -> Option<(Vec<DiffFileChange>, Added)> {
    let changes = parse_diff_name_status(names).ok()?;
    let patch = parse_diff_patch(patch).ok()?;
    check_patch_accounts_for_changed_files(&changes, &patch).ok()?;
    Some((changes, patch.added_lines))
}

fn crate_of(path: &str) -> Option<&'static str> {
    [
        ("crates/one/", "one"),
        ("crates/two/", "two"),
        ("xtask/", "xtask"),
        ("apps/symbiote/", "symbiote"),
    ]
    .into_iter()
    .find_map(|(folder, name)| path.starts_with(folder).then_some(name))
}

/// Writes the output of `git` for a set of changes, and reads it as `sym review` does.
pub(crate) fn run_review_diff_chaos(seed: u64) -> Result<ReviewDiffReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x2b7d_90e4_c1f6_835a);
    let mut report = ReviewDiffReport::default();
    let mut paths = BTreeSet::new();
    let mut changes = Vec::new();
    for _ in 0..rng.next_usize_below(6) {
        let path = name(&mut rng);
        let old = name(&mut rng);
        // T-BUG-REVIEW-REFUSES-RENAME-FROM-SPACE-B is about old names that start like this. No
        // folder here has the name, so that each old name can be read.
        if path != old && paths.insert(path.clone()) {
            changes.push(change(&mut rng, path, old));
        }
    }

    let (names, patch, _) = write(&mut rng, &mut report, &changes, Wrong::Nothing);
    let (read_changes, added) = read(&names, &patch).ok_or(fail("review_diff_refused"))?;
    let mut wanted: Vec<_> = changes
        .iter()
        .map(|change| (change.path.as_str(), change.status, change.old.as_deref()))
        .collect();
    let mut found: Vec<_> = read_changes
        .iter()
        .map(|change| (change.path(), change.status(), change.old_path()))
        .collect();
    wanted.sort_unstable();
    found.sort_unstable();
    check(found == wanted, "review_diff_files")?;

    let wanted: Added = changes
        .iter()
        .flat_map(|change| {
            change.hunks.iter().flat_map(|hunk| &hunk.new).map(|line| {
                (change.path.clone(), line.strip_suffix('\r').unwrap_or(line).to_owned())
            })
        })
        .collect();
    check(added == wanted, "review_diff_added_lines")?;

    let mut crates = BTreeSet::new();
    for change in &changes {
        crates.extend(crate_of(&change.path));
        if change.status == DiffFileStatus::Renamed {
            crates.extend(change.old.as_deref().and_then(crate_of));
        }
        let mut tags = BTreeSet::<String>::new();
        for line in change.hunks.iter().flat_map(|hunk| &hunk.new) {
            let of_line = TAGS.iter().filter(|(of, _)| of == line).flat_map(|(_, tags)| *tags);
            tags.extend(of_line.map(|tag| (*tag).to_owned()));
        }
        let read = extract_linked_tags_for_file(&added, &change.path);
        let read: BTreeSet<_> = read.tags.as_slice().iter().map(ToString::to_string).collect();
        check(read == tags, "review_diff_tags")?;
        report.tags += tags.len();
        report.renames += usize::from(change.old.is_some());
    }
    let read = derive_affected_crates(&read_changes);
    let read: BTreeSet<_> = read.crates.as_slice().iter().map(CrateName::as_str).collect();
    check(read == crates, "review_diff_crates")?;
    report.files = changes.len();
    report.added = added.len();
    report.crates = crates.len();

    if !changes.is_empty() {
        for wrong in [
            Wrong::LineLost,
            Wrong::LineMore,
            Wrong::FileNotInPatch,
            Wrong::FileNotInNames,
            Wrong::NamesCut,
            Wrong::Status,
            Wrong::Quote,
            Wrong::Escape,
            Wrong::Prefix,
            Wrong::Hunk,
        ] {
            let (names, patch, is_done) = write(&mut rng, &mut report, &changes, wrong);
            if is_done {
                check(read_is_refused(&names, &patch), "review_diff_wrong_output_accepted")?;
                report.refused += 1;
            }
        }
    }
    Ok(report)
}

fn read_is_refused(names: &str, patch: &str) -> bool {
    read(names, patch).is_none()
}

/// Bound to `spec/features/sim.feature` (`@SIM-51`).
#[test]
fn each_changed_file_and_added_line_is_read() {
    let mut total = [0_usize; 7];
    for seed in 1..=200 {
        let ran = run_review_diff_chaos(seed);
        assert!(ran.is_ok(), "review diff seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        for (sum, count) in total.iter_mut().zip([
            ran.files,
            ran.renames,
            ran.quoted,
            ran.added,
            ran.crates,
            ran.tags,
            ran.refused,
        ]) {
            *sum += count;
        }
    }
    assert!(total.iter().all(|count| *count > 0), "{total:?}");
}
