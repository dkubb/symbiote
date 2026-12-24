use super::*;

#[test]
fn doc_refs_handles_non_md_skill_files_empty_backticks_and_read_errors() -> Result<(), String> {
    let dir = TempDir::new("doc-refs-edges")?;
    dir.write("crates/demo/src/lib.rs", "pub fn ok() {}\n")?;
    dir.write("docs/guide.md", "Empty backtick ` ` and valid `crates/demo/src/lib.rs`.\n")?;
    dir.write("skills/symbiote-sdlc/SKILL.md", "See `crates/demo/src/lib.rs`.\n")?;
    dir.write("skills/symbiote-sdlc/notes.txt", "Not markdown: `crates/missing/lib.rs`\n")?;
    assert_eq!(check_doc_repo_path_references(&dir.path), Ok(()));

    // Invalid UTF-8 markdown file fails closed.
    let bad_utf8 = TempDir::new("doc-refs-utf8")?;
    bad_utf8.write_bytes("docs/bad.md", &[0xff, 0xfe])?;
    assert!(check_doc_repo_path_references(&bad_utf8.path).is_err());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        // Unreadable top-level docs/ dir hits fs::read_dir error branch.
        let unreadable_docs = TempDir::new("doc-refs-unreadable-docs")?;
        let docs_dir = unreadable_docs.path.join("docs");
        fs::create_dir_all(&docs_dir).map_err(|err| err.to_string())?;
        fs::set_permissions(&docs_dir, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_doc_repo_path_references(&unreadable_docs.path);
        fs::set_permissions(&docs_dir, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());

        // Unreadable subdir under skills/symbiote-sdlc hits collect_files error propagation.
        let unreadable_skill = TempDir::new("doc-refs-unreadable-skill")?;
        let sub_dir = unreadable_skill.path.join("skills/symbiote-sdlc/locked");
        fs::create_dir_all(&sub_dir).map_err(|err| err.to_string())?;
        fs::set_permissions(&sub_dir, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_doc_repo_path_references(&unreadable_skill.path);
        fs::set_permissions(&sub_dir, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());
    }

    Ok(())
}
