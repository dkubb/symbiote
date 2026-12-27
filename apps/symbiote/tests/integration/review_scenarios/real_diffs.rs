//! `sym review` on the diffs of a real `git` repository.
//!
//! The other scenarios give `sym review` a diff that was written by hand. Here `git` writes it, with
//! the names, lines and settings that real repositories have.

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use symbiote::{
    OutputFormat, PackManifestPath, ReviewOptions, ReviewSummary, RevisionRange,
    execute_review_with_runner_and_default_preferences, format_review_summary,
};
use symbiote_adapter_cli::{
    CommandArgs, CommandSpec, CommandStdin, MAX_PROCESS_OUTPUT_BYTES, ProcessError, ProcessOutput,
    ProcessRunner, ProgramName, StdProcessRunner,
};
use symbiote_babl::{MAX_AFFECTED_CRATES, MAX_LINKED_TAGS, SignalBody, WorkStratum};
use symbiote_runtime::SystemClock;

use super::{FOREIGN_PACK_YAML, fresh_scenario_dir, write_foreign_pack};

/// A repository with one commit, and a pack for the review beside it.
struct Repo {
    dir: PathBuf,
    git: StdProcessRunner<SystemClock>,
    /// What someone else commits to the library after the next command.
    late: Option<&'static str>,
}

/// `sym review` starts `git` in the working directory, so take it to the repository.
impl ProcessRunner for Repo {
    fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        let mut words = vec!["-C".to_owned(), self.dir.join("repo").to_string_lossy().into_owned()];
        words.extend(spec.args.as_slice().iter().cloned());
        let args = CommandArgs::try_new(words).map_err(|_err| ProcessError::NoScriptedResponse)?;
        let told = self.git.run(&CommandSpec { args, ..spec.clone() });
        if let Some(text) = self.late.take() {
            self.write(LIB, text).and_then(|()| self.commit()).map_err(ProcessError::IoFailed)?;
        }
        told
    }
}

impl Repo {
    fn new(label: &str) -> Result<Self, String> {
        let dir = fresh_scenario_dir(label);
        drop(write_foreign_pack(&dir));
        let git = StdProcessRunner::with_clock(SystemClock::new());
        let mut repo = Self { dir, git, late: None };
        repo.write("crates/one/src/lib.rs", "fn one() {}\n")?;
        repo.write("docs/notes.md", "Notes.\n")?;
        repo.git(&["init", "-q"])?;
        repo.commit()?;
        repo.git(&["tag", "base"])?;
        Ok(repo)
    }

    fn write(&self, path: &str, text: &str) -> Result<(), String> {
        let path = self.dir.join("repo").join(path);
        fs::create_dir_all(path.parent().unwrap_or(&self.dir)).map_err(|err| err.to_string())?;
        fs::write(path, text).map_err(|err| err.to_string())
    }

    fn git(&mut self, words: &[&str]) -> Result<(), String> {
        self.ask(words).map(drop)
    }

    /// Run `git`, and return what it told.
    fn ask(&mut self, words: &[&str]) -> Result<String, String> {
        let spec = CommandSpec {
            program: ProgramName::try_new("git").map_err(|err| err.to_string())?,
            args: CommandArgs::try_new(words.iter().map(|word| (*word).to_owned()).collect())
                .map_err(|err| err.to_string())?,
            stdin: CommandStdin::empty(),
            working_dir: None,
        };
        let told = self.run(&spec).map_err(|err| err.to_string())?;
        if told.exit.is_success() { Ok(told.stdout) } else { Err(told.stderr) }
    }

    fn commit(&mut self) -> Result<(), String> {
        self.git(&["add", "-A"])?;
        let person = ["-c", "user.name=t", "-c", "user.email=t@example.invalid"];
        let rest = ["-c", "commit.gpgsign=false", "commit", "-qm", "change"];
        self.git(&[person.as_slice(), rest.as_slice()].concat())
    }

    /// Commit what was written, and review it at `L1`.
    fn review(&mut self) -> Result<ReviewSummary, String> {
        self.review_at(WorkStratum::L1)
    }

    /// The options of a review of all since the first commit.
    fn options(&self, stratum: WorkStratum) -> Result<ReviewOptions, String> {
        let pack = self.dir.to_string_lossy().into_owned();
        Ok(ReviewOptions {
            pack: PackManifestPath::try_new(pack).map_err(|err| err.to_string())?,
            rev: RevisionRange::parse("base..HEAD").map_err(|err| err.to_string())?,
            stratum,
            output_log: None,
            preferences: None,
            format: OutputFormat::Json,
        })
    }

    /// Commit what was written, and review it at `stratum`.
    fn review_at(&mut self, stratum: WorkStratum) -> Result<ReviewSummary, String> {
        self.commit()?;
        let options = self.options(stratum)?;
        let told = execute_review_with_runner_and_default_preferences(&options, self, None);
        told.map_err(|err| err.to_string())
    }
}

impl Drop for Repo {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.dir));
    }
}

/// Whether a review has a finding for `rule`.
fn finds(told: &ReviewSummary, rule: &str) -> bool {
    told.signals.iter().any(|signal| match signal.body() {
        SignalBody::Observation(seen) => seen.summary.as_str().contains(&format!("rule={rule}]")),
        _ => false,
    })
}

/// The library that the changes are in.
const LIB: &str = "crates/one/src/lib.rs";

const UNSAFE_LINE: &str = "fn two() { unsafe { x() } }\n";

/// Without anything special, the review sees the line.
#[test]
fn unsafe_line_in_a_plain_diff_is_found() {
    let mut repo = Repo::new("plain").expect("a repository");
    repo.write("crates/one/src/lib.rs", UNSAFE_LINE).expect("a change");
    let told = repo.review().expect("a review");
    assert!(finds(&told, "no-unsafe"));
}

/// Known flaw: `T-BUG-REVIEW-RANGE-NOT-PINNED`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the review names one commit and describes another")]
fn review_describes_the_commit_that_it_names() {
    let mut repo = Repo::new("pinned").expect("a repository");
    repo.write("docs/notes.md", "More notes.\n").expect("a change");
    repo.commit().expect("a commit");
    repo.late = Some(UNSAFE_LINE);
    let options = repo.options(WorkStratum::L1).expect("options");
    let told = execute_review_with_runner_and_default_preferences(&options, &mut repo, None)
        .expect("a review");
    let named = told.head_commit_oid.as_str();
    let files = repo.ask(&["diff", "--name-only", "base", named]).expect("the files of the commit");
    let files: Vec<&str> = files.lines().collect();
    assert_eq!(told.changed_files, files, "the review names one commit and describes another");
}

/// Bound to `spec/features/review.feature` (`@REVIEW-06`).
#[test]
fn unsafe_line_is_found_whatever_the_diff_looks_like() {
    let lib = "crates/one/src/lib.rs";
    let header = format!("++ b/docs/notes.md\n{UNSAFE_LINE}");
    let cases = [
        ("no prefix", Some(["config", "diff.noprefix", "true"]), lib, UNSAFE_LINE),
        ("another diff tool", Some(["config", "diff.external", "true"]), lib, UNSAFE_LINE),
        ("a quoted path", None, "crates/one/src/\u{e9}.rs", UNSAFE_LINE),
        ("a line like a header", None, lib, header.as_str()),
    ];
    let mut missed = Vec::new();
    for (name, setting, path, text) in cases {
        let mut repo = Repo::new("diff").expect("a repository");
        if let Some(words) = setting {
            repo.git(&words).expect("a setting");
        }
        repo.write(path, text).expect("a change");
        let told = repo.review().expect("a review");
        if !finds(&told, "no-unsafe") {
            missed.push(name);
        }
    }
    assert!(missed.is_empty(), "the review does not see the unsafe line: {missed:?}");
}

/// Real Git diff edge cases (empty file, mode-only change, binary file, pure rename,
/// deleted file, space + non-ASCII path, hostile diff settings, and no-newline-at-EOF markers)
/// are all accounted for.
#[test]
fn real_git_non_text_and_rename_changes_are_accounted_for() {
    let mut repo = Repo::new("edge-cases").expect("a repository");
    repo.git(&["config", "diff.relative", "true"]).expect("diff.relative");
    repo.git(&["config", "diff.mnemonicPrefix", "true"]).expect("diff.mnemonicPrefix");
    repo.git(&["config", "diff.interHunkContext", "100"]).expect("diff.interHunkContext");
    repo.git(&["config", "diff.suppressBlankEmpty", "true"]).expect("diff.suppressBlankEmpty");
    repo.write("empty.rs", "").expect("empty file");
    repo.write("bin.dat", "\0\x01\x02").expect("binary file");
    repo.write("no_nl.rs", "fn no_nl() {}").expect("no newline file");
    repo.git(&["mv", "docs/notes.md", "docs/renamed notes.md"]).expect("rename");
    repo.write("crates/one/src/lib.rs", &format!("fn a() {{}}\n\n{UNSAFE_LINE}"))
        .expect("unsafe line");
    let told = repo.review().expect("a review with non-text and rename entries");
    assert!(finds(&told, "no-unsafe"));
    assert!(told.changed_files.contains(&"empty.rs".to_owned()));
    assert!(told.changed_files.contains(&"bin.dat".to_owned()));
    assert!(told.changed_files.contains(&"no_nl.rs".to_owned()));
    assert!(told.changed_files.contains(&"docs/renamed notes.md".to_owned()));
}

/// Bound to `spec/features/review.feature` (`@REVIEW-07`).
#[test]
fn each_form_of_unsafe_is_found() {
    let forms = [
        "unsafe trait Two {}\n",
        "unsafe extern \"C\" { fn two(); }\n",
        "fn two() { unsafe{ x() } }\n",
        "fn two() { unsafe\n{ x() } }\n",
        "#[unsafe(no_mangle)]\npub extern \"C\" fn two() {}\n",
    ];
    let mut missed = Vec::new();
    for form in forms {
        let mut repo = Repo::new("forms").expect("a repository");
        repo.write("crates/one/src/lib.rs", form).expect("a change");
        let told = repo.review().expect("a review");
        if !finds(&told, "no-unsafe") {
            missed.push(form);
        }
    }
    assert!(missed.is_empty(), "the review does not see an unsafe form: {missed:?}");

    let non_unsafe = [
        "#![forbid(unsafe_code)]\nfn safe() {}\n",
        "fn safe() {} // unsafe { }\n",
        "fn is_unsafe_value() -> bool { false }\n",
    ];
    for safe_case in non_unsafe {
        let mut repo = Repo::new("safe-forms").expect("a repository");
        repo.write("crates/one/src/lib.rs", safe_case).expect("a change");
        let told = repo.review().expect("a review");
        assert!(
            !finds(&told, "no-unsafe"),
            "the review must not flag non-unsafe code: {safe_case:?}"
        );
    }
}

/// Bound to `spec/features/review.feature` (`@REVIEW-07`).
#[test]
fn each_panic_shortcut_and_proof_escape_form_is_found_outside_line_comments() {
    let panic_forms = [
        "fn p() { panic![\"boom\"]; }\n",
        "fn p() { panic!{\"boom\"}; }\n",
        "fn p() { unimplemented!(); }\n",
        "fn p() { unreachable![\"bad\"]; }\n",
        "fn p(x: Option<u8>) { let _ = x.unwrap(); }\n",
    ];
    for form in panic_forms {
        let mut repo = Repo::new("panic-forms").expect("a repository");
        repo.write("crates/one/src/lib.rs", form).expect("a change");
        let told = repo.review_at(WorkStratum::L1).expect("a review");
        assert!(finds(&told, "foreign-l1-lint"), "missed panic shortcut: {form:?}");
    }

    let mut clean_l1 = Repo::new("clean-l1").expect("a repository");
    clean_l1
        .write(
            "crates/one/src/lib.rs",
            "#[expect(dead_code, reason = \"ok\")]\nfn p(todo: u8) -> bool { todo != 0 } // panic!(\"x\")\n",
        )
        .expect("clean l1");
    let clean_l1_told = clean_l1.review_at(WorkStratum::L1).expect("a review");
    assert!(!finds(&clean_l1_told, "foreign-l1-lint"));

    let l2_pack = FOREIGN_PACK_YAML.replace(
        "  - id: foreign-l1-lint\n",
        "  - id: foreign-l2-verus\n    stratum: L2\n    tier: pr\n    command: cargo xtask verus\n    exit_semantics: fail-closed\n  - id: foreign-l1-lint\n",
    );
    let escape_forms = [
        "fn e() { admit(); }\n",
        "fn e() { assume_specification(); }\n",
        "uninterp spec fn e() -> int;\n",
        "#[verifier::external_body]\nfn e() {}\n",
        "#[verifier::external]\nfn e() {}\n",
        "axiom fn e();\n",
    ];
    for form in escape_forms {
        let mut repo = Repo::new("verus-escapes").expect("a repository");
        let manifest: &Path = &repo.dir.join(symbiote::PACK_MANIFEST_FILE_NAME);
        fs::write(manifest, &l2_pack).expect("l2 pack");
        repo.write("crates/one/src/lib.rs", form).expect("a change");
        repo.write("spec/features/one.feature", "Feature: One\n").expect("spec");
        let told = repo.review_at(WorkStratum::L2).expect("a review");
        assert!(finds(&told, "foreign-l2-verus"), "missed Verus escape: {form:?}");
    }

    let mut clean_l2 = Repo::new("clean-l2").expect("a repository");
    let manifest: &Path = &clean_l2.dir.join(symbiote::PACK_MANIFEST_FILE_NAME);
    fs::write(manifest, &l2_pack).expect("l2 pack");
    clean_l2
        .write(
            "crates/one/src/lib.rs",
            "pub fn admit(log: &mut Log) { log.admit(); } // assume(false)\nconst NOTE: &str = \"external gate\";\n",
        )
        .expect("clean l2");
    clean_l2.write("spec/features/one.feature", "Feature: One\n").expect("spec");
    let clean_l2_told = clean_l2.review_at(WorkStratum::L2).expect("a review");
    assert!(!finds(&clean_l2_told, "foreign-l2-verus"));
}

/// Bound to `spec/features/review.feature` (`@REVIEW-09`).
#[test]
fn change_with_many_tags_is_reviewed() {
    let mut repo = Repo::new("tags").expect("a repository");
    let tags: Vec<String> = (1..=80).map(|tag| format!("@TAG-{tag}\n")).collect();
    repo.write("docs/notes.md", &tags.concat()).expect("tags");
    repo.write("crates/one/src/lib.rs", UNSAFE_LINE).expect("a change");
    let told = repo.review().expect("a change with many tags must still be reviewed");
    assert!(finds(&told, "no-unsafe"), "review must emit the no-unsafe finding");
    assert_eq!(told.omitted_linked_tags, 80 - MAX_LINKED_TAGS);
    assert_eq!(told.omitted_affected_crates, 0);

    // The file-specific no-unsafe finding carries only linked tags from crates/one/src/lib.rs
    // (none), not the 80 tags added in docs/notes.md.
    let unsafe_signal = told.signals.iter().find(|signal| match signal.body() {
        SignalBody::Observation(seen) => seen.summary.as_str().contains("rule=no-unsafe]"),
        _ => false,
    });
    assert!(
        unsafe_signal.is_some_and(|sig| sig.linked_tags().is_empty()),
        "file-specific finding must carry only tags from its own file"
    );

    let text = format_review_summary(&told, OutputFormat::Text);
    assert!(text.contains("omitted_linked_tags: 16"), "text summary missing omitted tags:\n{text}");
    assert!(!text.contains("omitted_affected_crates:"), "text summary should stay clean when 0");

    let json: Value =
        serde_json::from_str(&format_review_summary(&told, OutputFormat::Json)).expect("json");
    assert_eq!(json["omitted_linked_tags"], 16);
    assert_eq!(json["omitted_affected_crates"], 0);
}

/// Bound to `spec/features/review.feature` (`@REVIEW-09`).
#[test]
fn change_with_many_crates_and_single_file_tag_overflow_is_reviewed_with_per_file_tags() {
    let mut repo = Repo::new("many-crates-and-file-tags").expect("a repository");
    for idx in 1..=70 {
        repo.write(&format!("crates/crate-{idx:02}/src/lib.rs"), "pub fn ok() {}\n")
            .expect("crate file");
    }
    let file_tags: Vec<String> = (1..=70).map(|tag| format!("// @FILE-{tag:02}\n")).collect();
    let other_tags: Vec<String> = (1..=15).map(|tag| format!("@DOC-{tag:02}\n")).collect();
    repo.write("docs/notes.md", &other_tags.concat()).expect("doc tags");
    repo.write("crates/crate-01/src/lib.rs", &format!("{}{UNSAFE_LINE}", file_tags.concat()))
        .expect("unsafe with 70 tags in same file");

    let told = repo.review().expect("review with >64 crates and >64 tags must succeed");
    assert!(finds(&told, "no-unsafe"));
    assert_eq!(told.affected_crates.len(), MAX_AFFECTED_CRATES);
    assert_eq!(told.omitted_affected_crates, 70 - MAX_AFFECTED_CRATES);
    assert_eq!(told.omitted_linked_tags, 85 - MAX_LINKED_TAGS);

    let unsafe_signal = told
        .signals
        .iter()
        .find(|signal| match signal.body() {
            SignalBody::Observation(seen) => seen.summary.as_str().contains("rule=no-unsafe]"),
            _ => false,
        })
        .expect("no-unsafe signal");
    assert_eq!(unsafe_signal.linked_tags().len(), MAX_LINKED_TAGS);
    assert!(
        unsafe_signal.linked_tags().as_slice().iter().all(|tag| tag.prefix().as_str() == "FILE"),
        "file-specific finding must not inherit @DOC tags from docs/notes.md"
    );

    let text = format_review_summary(&told, OutputFormat::Text);
    assert!(text.contains("omitted_affected_crates: 6"), "text:\n{text}");
    assert!(text.contains("omitted_linked_tags: 21"), "text:\n{text}");
    let json: Value =
        serde_json::from_str(&format_review_summary(&told, OutputFormat::Json)).expect("json");
    assert_eq!(json["omitted_affected_crates"], 6);
    assert_eq!(json["omitted_linked_tags"], 21);
}

/// Bound to `spec/features/review.feature` (`@REVIEW-09`).
#[test]
fn oversized_git_diff_names_smaller_rev_range_option() {
    let mut repo = Repo::new("oversized-diff").expect("a repository");
    let big_line = format!("{}\n", "a".repeat(4095));
    let repeats = (MAX_PROCESS_OUTPUT_BYTES / big_line.len()) + 32;
    repo.write("docs/large.txt", &big_line.repeat(repeats)).expect("large file");
    let err = repo.review().expect_err("diff above 4 MiB must fail closed");
    assert!(
        err.contains(&MAX_PROCESS_OUTPUT_BYTES.to_string()) && err.contains("--rev BASE..HEAD"),
        "oversized diff error must explain limit and smaller --rev range option: {err}"
    );
}

/// Bound to `spec/features/review.feature` (`@REVIEW-08`).
#[test]
fn deleted_python_file_is_no_finding() {
    let mut repo = Repo::new("python").expect("a repository");
    let pack = FOREIGN_PACK_YAML.replace("  - id: no-unsafe\n", "  - id: no-python\n");
    let manifest: &Path = &repo.dir.join(symbiote::PACK_MANIFEST_FILE_NAME);
    fs::write(manifest, pack).expect("a pack");
    repo.write("tool.py", "x = 1\n").expect("a script");
    let added = repo.review().expect("a review");
    assert!(finds(&added, "no-python"));
    repo.git(&["tag", "-f", "base"]).expect("a new base");
    fs::remove_file(repo.dir.join("repo/tool.py")).expect("a script");
    let deleted = repo.review().expect("a review");
    assert!(!finds(&deleted, "no-python"), "the change takes the last script away");
}

/// Bound to `spec/features/review.feature` (`@REVIEW-08`).
#[test]
fn deleted_and_renamed_files_keep_separation_and_crate_attribution_while_scoping_no_python() {
    // 1. Renaming `.py` -> `.txt` leaves no `.py` file behind (no finding);
    //    renaming `.txt` -> `.py` or `.py` -> `.py` still triggers `no-python`.
    let mut repo = Repo::new("python-rename").expect("a repository");
    let pack = FOREIGN_PACK_YAML.replace("  - id: no-unsafe\n", "  - id: no-python\n");
    fs::write(repo.dir.join(symbiote::PACK_MANIFEST_FILE_NAME), pack).expect("a pack");
    repo.write("tool.py", "x = 1\n").expect("seed python");
    repo.commit().expect("seed commit");
    repo.git(&["tag", "-f", "base"]).expect("move base");

    repo.git(&["mv", "tool.py", "tool.txt"]).expect("rename py to txt");
    let renamed_away = repo.review().expect("review py->txt");
    assert!(!finds(&renamed_away, "no-python"));

    repo.git(&["tag", "-f", "base"]).expect("move base");
    repo.git(&["mv", "tool.txt", "script.py"]).expect("rename txt to py");
    let renamed_into = repo.review().expect("review txt->py");
    assert!(finds(&renamed_into, "no-python"));

    repo.git(&["tag", "-f", "base"]).expect("move base");
    repo.git(&["mv", "script.py", "renamed.py"]).expect("rename py to py");
    let renamed_py_to_py = repo.review().expect("review py->py");
    assert!(finds(&renamed_py_to_py, "no-python"));

    // 2. Deleting a product source file alongside an SDLC edit still triggers
    //    `no-self-grading` and attributes the deleted file's crate.
    let mut mixed_repo = Repo::new("delete-mixed").expect("a repository");
    fs::remove_file(mixed_repo.dir.join("repo/crates/one/src/lib.rs")).expect("delete product");
    mixed_repo.write("skills/note.md", "# note\n").expect("add sdlc");
    let mixed = mixed_repo.review().expect("review delete product + sdlc");
    assert!(finds(&mixed, "no-self-grading"));
    let mixed_crates: Vec<&str> =
        mixed.affected_crates.as_slice().iter().map(symbiote_babl::CrateName::as_str).collect();
    assert_eq!(mixed_crates, vec!["one"]);

    // 3. Renaming a source file across crates attributes BOTH old and new crates,
    //    and renaming a product file into `skills/` triggers `no-self-grading`.
    let mut move_repo = Repo::new("rename-crates").expect("a repository");
    fs::create_dir_all(move_repo.dir.join("repo/crates/two/src")).expect("crate two dir");
    move_repo
        .git(&["mv", "crates/one/src/lib.rs", "crates/two/src/lib.rs"])
        .expect("rename across crates");
    let moved = move_repo.review().expect("review cross-crate rename");
    let moved_crates: Vec<&str> =
        moved.affected_crates.as_slice().iter().map(symbiote_babl::CrateName::as_str).collect();
    assert_eq!(moved_crates, vec!["one", "two"]);

    move_repo.git(&["tag", "-f", "base"]).expect("move base");
    fs::create_dir_all(move_repo.dir.join("repo/skills")).expect("skills dir");
    move_repo
        .git(&["mv", "crates/two/src/lib.rs", "skills/moved.rs"])
        .expect("rename product into sdlc");
    let cross_boundary = move_repo.review().expect("review product->sdlc rename");
    assert!(finds(&cross_boundary, "no-self-grading"));
    let cross_crates: Vec<&str> = cross_boundary
        .affected_crates
        .as_slice()
        .iter()
        .map(symbiote_babl::CrateName::as_str)
        .collect();
    assert_eq!(cross_crates, vec!["two"]);
}
