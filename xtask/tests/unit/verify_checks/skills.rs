use super::*;

#[test]
fn skills_frontmatter_and_link_extractors_handle_block_scalars_and_code_blocks()
-> Result<(), String> {
    let valid_md = "\
---
name: symbiote-demo
description: >-
  Demo skill for testing
  folded descriptions.
---

See [guide](references/guide.md#section) and [web](https://example.com).
Ignore `[fake](missing.md)`.

```markdown
[fenced](also-missing.md)
```
";
    let fm = parse_skill_frontmatter(valid_md)?;
    assert_eq!(fm.name, "symbiote-demo");
    assert_eq!(fm.description, "Demo skill for testing folded descriptions.");
    assert_eq!(
        extract_relative_markdown_links(valid_md),
        vec![(8, "references/guide.md".to_owned())]
    );

    assert!(parse_skill_frontmatter("# No frontmatter").is_err());
    assert!(parse_skill_frontmatter("---\nname: symbiote-demo\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\ndescription: missing name\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\nname: symbiote-demo\ndescription: ok\n").is_err());
    assert!(parse_skill_frontmatter("---\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\n- not-a-mapping\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\nname: [unclosed\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\nname: 123\ndescription: ok\n---\n").is_err());
    assert!(parse_skill_frontmatter("---\nname: \"   \"\ndescription: ok\n---\n").is_err());

    let quoted_and_literal = "\
---
name: \"symbiote-quoted\"
description: |
  Line one
  Line two
---

See [first](a.md?raw=1 \"title\") and [second](<b.md#frag>) and [mail](mailto:a@b.c) and [file](file:///tmp/x) and [hash](#top) and [up-http](HTTP://example.com) and [up-https](HTTPS://example.com) and [up-mail](MAILTO:dev@example.com) and [up-file](FILE:///tmp/y).
Ignore unclosed `[still-code](ignored.md)
";
    let fm_quoted = parse_skill_frontmatter(quoted_and_literal)?;
    assert_eq!(fm_quoted.name, "symbiote-quoted");
    assert_eq!(fm_quoted.description, "Line one\nLine two");
    assert_eq!(
        extract_relative_markdown_links(quoted_and_literal),
        vec![(8, "a.md".to_owned()), (8, "b.md".to_owned())]
    );
    Ok(())
}

#[test]
fn skills_artifact_check_enforces_naming_frontmatter_readme_and_links() -> Result<(), String> {
    let dir = TempDir::new("skills-ok")?;
    dir.write("skills/README.md", "| `symbiote-demo` | [entry](symbiote-demo/SKILL.md) |\n")?;
    dir.write(
        "skills/symbiote-demo/SKILL.md",
        "---\nname: symbiote-demo\ndescription: Demo skill.\n---\nSee [ref](references/a.md).\n",
    )?;
    dir.write("skills/symbiote-demo/references/a.md", "# A\n")?;
    assert_eq!(check_skills_artifacts(&dir.path), Ok(()));

    // Broken relative link must fail.
    dir.write("skills/symbiote-demo/references/a.md", "Broken [missing](does-not-exist.md).\n")?;
    assert!(check_skills_artifacts(&dir.path).is_err());

    // Restore valid link, break frontmatter name parity.
    dir.write("skills/symbiote-demo/references/a.md", "# A\n")?;
    dir.write(
        "skills/symbiote-demo/SKILL.md",
        "---\nname: symbiote-other\ndescription: Demo skill.\n---\n",
    )?;
    assert!(check_skills_artifacts(&dir.path).is_err());

    // Directory without `symbiote-` prefix must fail.
    let bad_prefix = TempDir::new("skills-prefix")?;
    bad_prefix.write(
        "skills/custom-skill/SKILL.md",
        "---\nname: custom-skill\ndescription: Bad prefix.\n---\n",
    )?;
    assert!(check_skills_artifacts(&bad_prefix.path).is_err());

    // Skill omitted from `skills/README.md` must fail.
    let missing_readme_ref = TempDir::new("skills-readme")?;
    missing_readme_ref.write("skills/README.md", "# Skills\n")?;
    missing_readme_ref.write(
        "skills/symbiote-demo/SKILL.md",
        "---\nname: symbiote-demo\ndescription: Demo.\n---\n",
    )?;
    assert!(check_skills_artifacts(&missing_readme_ref.path).is_err());

    Ok(())
}

#[test]
fn skills_artifact_check_covers_missing_dir_optional_readme_non_md_and_link_edges()
-> Result<(), String> {
    // Missing skills directory fails closed.
    let empty = TempDir::new("skills-missing-dir")?;
    assert!(check_skills_artifacts(&empty.path).is_err());

    // Valid skill without skills/README.md and with a non-markdown helper file passes.
    let no_readme = TempDir::new("skills-no-readme")?;
    no_readme.write(
        "skills/symbiote-demo/SKILL.md",
        "---\nname: symbiote-demo\ndescription: Demo.\n---\nSee [empty](), [angle](<>), [query](?x=1).\n",
    )?;
    no_readme.write("skills/symbiote-demo/helper.txt", "ignored non-md\n")?;
    assert_eq!(check_skills_artifacts(&no_readme.path), Ok(()));

    // Missing SKILL.md inside a symbiote-* directory fails closed.
    let missing_skill_md = TempDir::new("skills-missing-md")?;
    missing_skill_md.write("skills/symbiote-empty/notes.txt", "no skill md\n")?;
    assert!(check_skills_artifacts(&missing_skill_md.path).is_err());

    // Invalid frontmatter fails closed via check_skills_artifacts.
    let bad_fm = TempDir::new("skills-bad-fm")?;
    bad_fm.write("skills/symbiote-bad/SKILL.md", "# missing frontmatter\n")?;
    assert!(check_skills_artifacts(&bad_fm.path).is_err());

    // Invalid UTF-8 in README.md, SKILL.md, and secondary .md files fail closed.
    let bad_readme = TempDir::new("skills-utf8-readme")?;
    bad_readme.write_bytes("skills/README.md", &[0xff])?;
    assert!(check_skills_artifacts(&bad_readme.path).is_err());

    let bad_skill_md = TempDir::new("skills-utf8-skill")?;
    bad_skill_md.write_bytes("skills/symbiote-demo/SKILL.md", &[0xff])?;
    assert!(check_skills_artifacts(&bad_skill_md.path).is_err());

    let bad_ref_md = TempDir::new("skills-utf8-ref")?;
    bad_ref_md.write(
        "skills/symbiote-demo/SKILL.md",
        "---\nname: symbiote-demo\ndescription: Demo.\n---\n",
    )?;
    bad_ref_md.write_bytes("skills/symbiote-demo/references/bad.md", &[0xff])?;
    assert!(check_skills_artifacts(&bad_ref_md.path).is_err());

    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::Path;

        // Non-UTF-8 skill directory name fails closed.
        let non_utf8_path = Path::new(OsStr::from_bytes(b"skills/\xff"));
        assert!(super::super::skills::skill_dir_name(non_utf8_path).is_err());
        assert!(
            super::super::skills::validate_skill_subdir(
                non_utf8_path,
                Path::new("skills/README.md"),
                None,
            )
            .is_err()
        );

        // Unreadable skills/ directory hits fs::read_dir error branch.
        let locked_skills = TempDir::new("skills-locked")?;
        let sdir = locked_skills.path.join("skills");
        fs::create_dir_all(&sdir).map_err(|err| err.to_string())?;
        fs::set_permissions(&sdir, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_skills_artifacts(&locked_skills.path);
        fs::set_permissions(&sdir, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());

        // Unreadable subdirectory inside skills/ hits collect_files error branch.
        let locked_sub = TempDir::new("skills-locked-sub")?;
        locked_sub.write(
            "skills/symbiote-demo/SKILL.md",
            "---\nname: symbiote-demo\ndescription: Demo.\n---\n",
        )?;
        let sub = locked_sub.path.join("skills/symbiote-demo/locked");
        fs::create_dir_all(&sub).map_err(|err| err.to_string())?;
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o000))
            .map_err(|err| err.to_string())?;
        let res = check_skills_artifacts(&locked_sub.path);
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        assert!(res.is_err());
    }

    Ok(())
}
