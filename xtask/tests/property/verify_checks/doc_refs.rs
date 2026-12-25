use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    REPO_ROOT_PREFIXES, check_doc_repo_path_references, extract_cited_repo_paths_from_line,
    is_historical_snapshot_allowlisted, normalize_markdown_link_repo_path,
    normalize_repo_path_token, relative_slash_path, strip_optional_line_suffix,
};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, String> {
        let base = std::env::temp_dir();
        let pid = std::process::id();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-docrefs-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => return Err(format!("create_dir failed: {err}")),
            }
        }
        Err("exhausted temp dir attempts".to_owned())
    }

    fn write(&self, rel: &str, bytes: &[u8]) -> Result<(), String> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("create_dir_all failed: {err}"))?;
        }
        fs::write(&target, bytes).map_err(|err| format!("write failed: {err}"))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

proptest! {
    #[test]
    fn normalize_repo_path_token_strips_anchors_and_valid_line_specs(
        prefix_idx in 0usize..REPO_ROOT_PREFIXES.len(),
        stem in "[a-z0-9_]{1,10}",
        ext in prop_oneof![Just("rs"), Just("md"), Just("toml")],
        line_no in 1u32..5000,
        end_line in 1u32..5000,
        anchor in "[a-z0-9_-]{1,8}",
    ) {
        let prefix = REPO_ROOT_PREFIXES[prefix_idx];
        let base = format!("{prefix}{stem}.{ext}");

        prop_assert_eq!(normalize_repo_path_token(&base), Some(base.as_str()));

        let with_anchor = format!("{base}#{anchor}");
        prop_assert_eq!(normalize_repo_path_token(&with_anchor), Some(base.as_str()));

        let with_line = format!("{base}:{line_no}");
        prop_assert_eq!(normalize_repo_path_token(&with_line), Some(base.as_str()));
        prop_assert_eq!(strip_optional_line_suffix(&with_line), base.as_str());

        let with_range = format!("{base}:{line_no}-{end_line}");
        prop_assert_eq!(normalize_repo_path_token(&with_range), Some(base.as_str()));

        let with_non_numeric_suffix = format!("{base}:notaline");
        prop_assert_eq!(
            strip_optional_line_suffix(&with_non_numeric_suffix),
            with_non_numeric_suffix.as_str()
        );

        let non_repo = format!("other/{stem}.{ext}");
        prop_assert_eq!(normalize_repo_path_token(&non_repo), None);
    }

    #[test]
    fn normalize_repo_path_token_rejects_globs_placeholders_and_symbol_paths(
        prefix_idx in 0usize..REPO_ROOT_PREFIXES.len(),
        head in "[a-z]{1,6}",
        tail in "[a-z]{1,6}",
        marker in prop_oneof![
            Just("*"),
            Just("<x>"),
            Just("{y}"),
            Just("..."),
            Just("::"),
        ],
    ) {
        let prefix = REPO_ROOT_PREFIXES[prefix_idx];
        let token = format!("{prefix}{head}{marker}{tail}");
        prop_assert_eq!(normalize_repo_path_token(&token), None);
    }

    #[test]
    fn normalize_markdown_link_handles_angle_brackets_titles_queries_and_externals(
        prefix_idx in 0usize..REPO_ROOT_PREFIXES.len(),
        file in "[a-z]{1,8}\\.rs",
        query in "[a-z]{1,6}=[0-9]{1,4}",
        title in "[a-z]{1,8}",
    ) {
        let prefix = REPO_ROOT_PREFIXES[prefix_idx];
        let expected = format!("{prefix}{file}");

        let plain = format!("  {expected}?{query} \"{title}\"  ");
        prop_assert_eq!(normalize_markdown_link_repo_path(&plain), Some(expected.as_str()));

        let angled = format!("<{expected}?{query}> \"{title}\"");
        prop_assert_eq!(normalize_markdown_link_repo_path(&angled), Some(expected.as_str()));

        let unclosed = format!("<{expected}");
        prop_assert_eq!(normalize_markdown_link_repo_path(&unclosed), None);
        prop_assert_eq!(normalize_markdown_link_repo_path("<>"), None);
        prop_assert_eq!(normalize_markdown_link_repo_path("   "), None);

        let external = format!("https://example.com/{expected}");
        prop_assert_eq!(normalize_markdown_link_repo_path(&external), None);
        prop_assert_eq!(normalize_markdown_link_repo_path("#section"), None);
    }

    #[test]
    fn extract_cited_repo_paths_combines_backtick_spans_and_markdown_links(
        a in "[a-z]{1,6}",
        b in "[a-z]{1,6}",
        c in "[a-z]{1,6}",
    ) {
        let path_a = format!("crates/{a}.rs");
        let path_b = format!("docs/{b}.md");
        let path_c = format!("spec/{c}.md");
        let line = format!(
            "See [link]({path_a}) and `   ` and `{path_b} extra` and `{path_b}` and `nonrepo/x` and [end]({path_c})"
        );
        let extracted = extract_cited_repo_paths_from_line(&line);
        prop_assert_eq!(extracted, vec![path_a.as_str(), path_b.as_str(), path_c.as_str()]);
    }

    #[test]
    fn relative_slash_path_and_allowlist_behave_deterministically(
        seg in "[a-z]{1,8}",
    ) {
        let root = Path::new("/repo");
        let inside = root.join("docs").join(format!("{seg}.md"));
        prop_assert_eq!(relative_slash_path(root, &inside), format!("docs/{seg}.md"));

        let outside = Path::new("/elsewhere").join(format!("{seg}.md"));
        prop_assert_eq!(relative_slash_path(root, &outside), format!("/elsewhere/{seg}.md"));

        prop_assert!(is_historical_snapshot_allowlisted("docs/primitive-obsession-audit.md"));
        let non_allowlisted = format!("docs/{seg}.md");
        prop_assert!(!is_historical_snapshot_allowlisted(&non_allowlisted));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn check_doc_repo_path_references_enforces_existence_respects_fences_and_allowlist(
        target_name in "[a-z]{3,8}",
        missing_name in "[a-z]{3,8}",
        fence_char in prop_oneof![Just("```"), Just("~~~")],
        include_missing in any::<bool>(),
    ) {
        prop_assume!(target_name != missing_name);
        let dir = PropTempDir::new("check").map_err(TestCaseError::fail)?;

        // Empty repo with no docs/spec/skills dirs passes.
        let empty_res = check_doc_repo_path_references(&dir.path);
        prop_assert!(empty_res.is_ok());

        // Populate target file, non-md siblings, subdir under docs, allowlisted snapshot,
        // and markdown files under docs/, spec/, and skills/symbiote-sdlc/.
        let existing_rel = format!("crates/{target_name}.rs");
        let missing_rel = format!("crates/{missing_name}.rs");
        dir.write(&existing_rel, b"pub fn ok() {}\n").map_err(TestCaseError::fail)?;
        dir.write("docs/notes.txt", b"`crates/nonexistent.rs`\n").map_err(TestCaseError::fail)?;
        dir.write("docs/subdir/ignored.md", b"`crates/nonexistent.rs`\n")
            .map_err(TestCaseError::fail)?;
        dir.write("docs/primitive-obsession-audit.md", format!("`{missing_rel}`\n").as_bytes())
            .map_err(TestCaseError::fail)?;
        dir.write(
            "spec/guide.md",
            format!(
                "Valid `{existing_rel}:12` and [link]({existing_rel}#top).\n\
                 {fence_char}text\n\
                 `{missing_rel}` inside fence is ignored\n\
                 {fence_char}\n"
            )
            .as_bytes(),
        )
        .map_err(TestCaseError::fail)?;
        dir.write("skills/symbiote-sdlc/notes.txt", b"`crates/nonexistent.rs`\n")
            .map_err(TestCaseError::fail)?;
        let skill_body = if include_missing {
            format!("Ref `{existing_rel}` and stale `{missing_rel}`.\n")
        } else {
            format!("Ref `{existing_rel}`.\n")
        };
        dir.write("skills/symbiote-sdlc/references/ref.md", skill_body.as_bytes())
            .map_err(TestCaseError::fail)?;

        let res = check_doc_repo_path_references(&dir.path);
        prop_assert_eq!(res.is_ok(), !include_missing);
        if let Err(err) = res {
            let has_missing = err.contains(&missing_rel);
            prop_assert!(has_missing);
        }

        // Invalid UTF-8 markdown file fails closed with read error.
        dir.write("docs/bad.md", &[0xff, 0xfe]).map_err(TestCaseError::fail)?;
        let bad_utf8_res = check_doc_repo_path_references(&dir.path);
        prop_assert!(bad_utf8_res.is_err());
        drop(fs::remove_file(dir.path.join("docs/bad.md")));

        // Unreadable directories fail closed through read_dir_entries and collect_files.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let docs_dir = dir.path.join("docs");
            let orig_docs = fs::metadata(&docs_dir)
                .map_err(|e| TestCaseError::fail(e.to_string()))?
                .permissions();
            fs::set_permissions(&docs_dir, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let unreadable_docs = check_doc_repo_path_references(&dir.path);
            fs::set_permissions(&docs_dir, orig_docs)
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(unreadable_docs.is_err());

            let sdlc_dir = dir.path.join("skills/symbiote-sdlc");
            let orig_sdlc = fs::metadata(&sdlc_dir)
                .map_err(|e| TestCaseError::fail(e.to_string()))?
                .permissions();
            fs::set_permissions(&sdlc_dir, fs::Permissions::from_mode(0o000))
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            let unreadable_sdlc = check_doc_repo_path_references(&dir.path);
            fs::set_permissions(&sdlc_dir, orig_sdlc)
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            prop_assert!(unreadable_sdlc.is_err());
        }
    }
}
