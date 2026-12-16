use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::check_doc_repo_path_references;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);
const MAX_TEMP_DIR_ATTEMPTS: usize = 64;

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..MAX_TEMP_DIR_ATTEMPTS {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-xtask-doc-refs-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(format!("failed to create temp dir `{}`: {err}", path.display()));
                }
            }
        }
        Err(format!(
            "failed to create exclusive temp dir under `{}` after {MAX_TEMP_DIR_ATTEMPTS} attempts",
            base.display()
        ))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("failed to create parent `{}`: {err}", parent.display()))?;
        }
        fs::write(&target, content)
            .map_err(|err| format!("failed to write `{}`: {err}", target.display()))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

#[test]
fn valid_files_directories_line_suffixes_and_links_pass() -> Result<(), String> {
    let dir = TempDir::new("valid-refs")?;
    dir.write("crates/demo/src/lib.rs", "pub fn demo() {}\n")?;
    dir.write("apps/symbiote/src/main.rs", "fn main() {}\n")?;
    dir.write("xtask/src/verify_checks/mod.rs", "// mod\n")?;
    dir.write(".github/workflows/actions.lock", "{}\n")?;
    dir.write("spec/GLOSSARY.md", "# Glossary\n\nSee `crates/demo/src/lib.rs:1`.\n")?;
    dir.write(
        "docs/architecture.md",
        concat!(
            "# Architecture\n\n",
            "Directory: `xtask/src/verify_checks/` and `apps/symbiote`.\n",
            "File with line range: `crates/demo/src/lib.rs:10-20`.\n",
            "File with multi-line list: `crates/demo/src/lib.rs:1,2,3`.\n",
            "File with anchor: `spec/GLOSSARY.md#glossary`.\n",
            "Lockfile: `.github/workflows/actions.lock`.\n",
            "Markdown link: [glossary](spec/GLOSSARY.md#top \"title\") and ",
            "[angle](<docs/architecture.md?raw=1>).\n",
            "External and local links ignored: [web](https://example.com), ",
            "[http](http://example.com), [mail](mailto:dev@example.com), ",
            "[file](file:///tmp/x), [up-https](HTTPS://example.com), ",
            "[up-mail](MAILTO:dev@example.com), [up-file](FILE:///tmp/y), ",
            "[anchor](#section), [empty](), [bad](<unclosed).\n",
            "Link inside inline code ignored: `[ghost](crates/missing/inside_code.rs)`.\n",
            "Multi-word span ignored: `cargo test crates/missing/file.rs`.\n",
            "Unclosed backtick ignored: `crates/missing/unclosed.rs\n",
            "Double-backtick valid path: ``apps/symbiote/src/main.rs:1:1``.\n",
        ),
    )?;
    dir.write(
        "skills/symbiote-sdlc/references/guide.md",
        "# Guide\n\nSee `docs/architecture.md` and `skills/symbiote-sdlc/references/guide.md`.\n",
    )?;

    check_doc_repo_path_references(&dir.path)
}

#[test]
fn deleted_or_nonexistent_backticked_path_fails_with_file_and_line() -> Result<(), String> {
    let dir = TempDir::new("missing-backtick")?;
    dir.write("xtask/src/verify_checks/mod.rs", "// mod\n")?;
    dir.write(
        "docs/architecture.md",
        concat!(
            "# Architecture\n",
            "\n",
            "Line 3 is fine: `xtask/src/verify_checks/`.\n",
            "Line 4 cites deleted `xtask/src/verify_checks.rs`.\n",
        ),
    )?;
    dir.write(
        "spec/PREFERENCES.md",
        "# Preferences\n\nLine 3 cites `crates/nonexistent/src/lib.rs:42`.\n",
    )?;
    dir.write(
        "skills/symbiote-sdlc/SKILL.md",
        "# Skill\n\nLine 3 cites `apps/deleted/src/main.rs#top`.\n",
    )?;

    let err = check_doc_repo_path_references(&dir.path)
        .err()
        .ok_or("expected missing repo-path citations to fail")?;

    assert!(
        err.contains(
            "docs/architecture.md:4: cited repo path 'xtask/src/verify_checks.rs' does not exist"
        ),
        "missing docs diagnostic in: {err}"
    );
    assert!(
        err.contains(
            "spec/PREFERENCES.md:3: cited repo path 'crates/nonexistent/src/lib.rs' does not exist"
        ),
        "missing spec diagnostic in: {err}"
    );
    assert!(
        err.contains("skills/symbiote-sdlc/SKILL.md:3: cited repo path 'apps/deleted/src/main.rs' does not exist"),
        "missing skills diagnostic in: {err}"
    );

    Ok(())
}

#[test]
fn deleted_markdown_link_repo_path_fails_with_diagnostic() -> Result<(), String> {
    let dir = TempDir::new("missing-link")?;
    dir.write("docs/guide.md", "# Guide\n\nRead [missing](xtask/src/verify_checks.rs#L10).\n")?;

    let err = check_doc_repo_path_references(&dir.path)
        .err()
        .ok_or("expected broken repo-path markdown link to fail")?;

    assert!(
        err.contains(
            "docs/guide.md:3: cited repo path 'xtask/src/verify_checks.rs' does not exist"
        ),
        "unexpected error: {err}"
    );

    Ok(())
}

#[test]
fn globs_placeholders_symbol_paths_and_fenced_blocks_are_ignored() -> Result<(), String> {
    let dir = TempDir::new("ignored-patterns")?;
    dir.write(
        "docs/patterns.md",
        concat!(
            "# Patterns\n\n",
            "- Glob: `spec/features/*.feature` and `.github/workflows/*.yml`\n",
            "- Angle placeholder: `crates/<name>/src/lib.rs`\n",
            "- Brace placeholder: `crates/symbiote-{petri,kernel}/src/lib.rs`\n",
            "- Ellipsis placeholder: `xtask/src/...`\n",
            "- Rust symbol path: `xtask/src/verify_checks/glossary.rs::check_glossary_forbidden_synonyms`\n",
            "\n",
            "```markdown\n",
            "Illustrative deleted path in backtick fence: `xtask/src/verify_checks.rs`\n",
            "Illustrative link in fence: [old](crates/deleted/lib.rs)\n",
            "```\n",
            "\n",
            "~~~\n",
            "Illustrative deleted path in tilde fence: `apps/deleted/main.rs`\n",
            "~~~\n",
        ),
    )?;

    check_doc_repo_path_references(&dir.path)
}

#[test]
fn citation_after_closing_fence_is_still_checked() -> Result<(), String> {
    let dir = TempDir::new("after-fence")?;
    dir.write(
        "docs/fenced.md",
        concat!(
            "```bash\n",
            "`xtask/src/ignored_in_fence.rs`\n",
            "```\n",
            "After fence: `xtask/src/still_missing.rs`.\n",
        ),
    )?;

    let err = check_doc_repo_path_references(&dir.path)
        .err()
        .ok_or("expected citation after closing fence to fail")?;

    assert!(
        err.contains(
            "docs/fenced.md:4: cited repo path 'xtask/src/still_missing.rs' does not exist"
        ),
        "unexpected error: {err}"
    );
    assert!(
        !err.contains("ignored_in_fence.rs"),
        "fenced citation should have been ignored: {err}"
    );

    Ok(())
}

#[test]
fn historical_snapshot_allowlist_and_non_line_colons_behave_as_expected() -> Result<(), String> {
    let dir = TempDir::new("allowlist-and-colons")?;
    dir.write(
        "docs/primitive-obsession-audit.md",
        "# Historical Snapshot\n\nHistorical path: `crates/symbiote-adapter-cli/src/envelope.rs:18-44`.\n",
    )?;
    check_doc_repo_path_references(&dir.path)?;

    dir.write(
        "docs/colon.md",
        "Non-line colon suffix: `crates/demo:not_a_line` and empty colon: `crates/demo:`.\n",
    )?;
    let err = check_doc_repo_path_references(&dir.path)
        .err()
        .ok_or("expected non-line colon citations to fail")?;
    assert!(
        err.contains("docs/colon.md:1: cited repo path 'crates/demo:not_a_line' does not exist"),
        "unexpected error: {err}"
    );
    assert!(
        err.contains("docs/colon.md:1: cited repo path 'crates/demo:' does not exist"),
        "unexpected error: {err}"
    );

    Ok(())
}

#[test]
fn live_workspace_doc_repo_path_references_pass() -> Result<(), String> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let repo_root =
        manifest_dir.parent().ok_or("CARGO_MANIFEST_DIR should have workspace parent directory")?;
    check_doc_repo_path_references(repo_root)
}
