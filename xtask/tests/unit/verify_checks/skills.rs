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
