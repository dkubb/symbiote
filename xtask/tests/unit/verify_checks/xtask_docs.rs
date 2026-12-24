use super::*;

#[test]
fn xtask_command_doc_parity_validates_commands_and_planned_annotations() -> Result<(), String> {
    let dir = TempDir::new("xtask-cmd-doc-parity")?;

    // Valid commands, placeholders, bare router mentions, flags, and planned annotations pass.
    dir.write(
            "AGENTS.md",
            concat!(
                "Run `cargo xtask <cmd>` or `cargo xtask` directly.\n",
                "- Active: `cargo xtask check`, `cargo xtask verify`, `cargo xtask primitive-audit --strict`.\n",
                "- Planned: `cargo xtask dst-mutants` — planned (`T-DST-DIFF-MUTANTS`); ",
                "`cargo xtask dst` — planned (`T-DST-GEN-AND-ORACLE-HARDENING`).\n",
            ),
        )?;
    dir.write(
        "docs/guide.md",
        concat!(
            "Run `cargo xtask coverage --report-only` or wrapped planned\n",
            "`cargo xtask future-sweep`\n",
            "(planned (`T-FUTURE`)).\n",
            "```bash\n",
            "cargo xtask rti\n",
            "```\n",
        ),
    )?;
    dir.write("spec/PREFERENCES.md", "Check with `cargo xtask verus`.\n")?;
    dir.write("skills/symbiote-test/SKILL.md", "Run `cargo xtask ci`.\n")?;
    assert_eq!(super::check_xtask_command_doc_parity(&dir.path), Ok(()));

    // Unannotated unimplemented command in AGENTS.md fails.
    dir.write("AGENTS.md", "Run `cargo xtask mutants` locally.\n")?;
    let agents_err = super::check_xtask_command_doc_parity(&dir.path);
    assert!(
        agents_err
            .as_ref()
            .is_err_and(|m| m.contains("cargo xtask mutants") && m.contains("AGENTS.md")),
        "expected AGENTS.md rejection, got: {agents_err:?}"
    );
    dir.write("AGENTS.md", "Run `cargo xtask check`.\n")?;

    // Separate sentence with planned() does NOT excuse an unannotated second sentence.
    dir.write(
        "docs/guide.md",
        "Use `cargo xtask dst` (planned (`T-DST`)). Also run `cargo xtask bogus`.\n",
    )?;
    let sentence_err = super::check_xtask_command_doc_parity(&dir.path);
    assert!(
        sentence_err
            .as_ref()
            .is_err_and(|m| m.contains("cargo xtask bogus") && m.contains("guide.md")),
        "expected separate-sentence rejection, got: {sentence_err:?}"
    );

    // Empty planned () does NOT excuse an unimplemented command.
    dir.write("docs/guide.md", "Use `cargo xtask bogus` (planned ()).\n")?;
    let empty_planned = super::check_xtask_command_doc_parity(&dir.path);
    assert!(
        empty_planned.as_ref().is_err_and(|m| m.contains("cargo xtask bogus")),
        "expected empty planned() rejection, got: {empty_planned:?}"
    );

    // Unknown command inside fenced code block fails.
    dir.write("docs/guide.md", "```bash\ncargo xtask fuzz\n```\n")?;
    let fence_err = super::check_xtask_command_doc_parity(&dir.path);
    assert!(
        fence_err.as_ref().is_err_and(|m| m.contains("cargo xtask fuzz") && m.contains("fenced")),
        "expected fenced block rejection, got: {fence_err:?}"
    );
    dir.write("docs/guide.md", "Run `cargo xtask verify`.\n")?;

    // Unknown command in spec/ and skills/ fails.
    dir.write("spec/PREFERENCES.md", "Enforce via `cargo xtask ghost-check`.\n")?;
    let spec_err = super::check_xtask_command_doc_parity(&dir.path);
    assert!(spec_err.as_ref().is_err_and(|m| m.contains("cargo xtask ghost-check")));
    dir.write("spec/PREFERENCES.md", "Enforce via `cargo xtask verify`.\n")?;

    dir.write("skills/symbiote-test/SKILL.md", "Run `cargo xtask phantom`.\n")?;
    let skill_err = super::check_xtask_command_doc_parity(&dir.path);
    assert!(skill_err.as_ref().is_err_and(|m| m.contains("cargo xtask phantom")));

    Ok(())
}

#[test]
fn markdown_separator_cell_requires_at_least_one_hyphen_and_valid_alignment_colons() {
    for valid in ["-", "---", ":---", "---:", ":---:", "  :---:  ", "\t-\t"] {
        assert!(
            super::is_markdown_separator_cell(valid),
            "expected valid separator cell `{valid}`"
        );
    }

    for invalid in ["", "   ", "\t", ":", "::", ":::", " : ", "::---", "---::", "--:-", "abc"] {
        assert!(
            !super::is_markdown_separator_cell(invalid),
            "expected invalid separator cell `{invalid}` to be rejected"
        );
    }
}

#[test]
fn xtask_command_doc_parity_covers_fences_tables_wrapping_and_io_errors() -> Result<(), String> {
    let dir = TempDir::new("xtask-cmd-doc-edges")?;
    dir.write("docs/ignore.txt", "Run `cargo xtask not-a-cmd`.\n")?;
    dir.write(
        "docs/edges.md",
        concat!(
            "Flags `cargo xtask --help`, empty `cargo xtask .`, double ``foo ` bar`` trailing `\n",
            "Unclosed backtick `cargo xtask verify\n",
            "```bash\n",
            "# cargo xtask commented-out\n",
            "cargo xtask future-fenced # planned (T-FUTURE)\n",
            "```\n",
            "Prefix sentence. planned (T-PREV)\n",
            "`cargo xtask from-prev-cut`.\n",
            "- planned (T-LIST)\n",
            "  `cargo xtask from-list-prev`.\n",
            "Multi-line forward\n",
            "`cargo xtask from-multi-next`\n",
            "continues without punctuation\n",
            "and ends with planned (T-NEXT). Trailing clause.\n",
            "| `cargo xtask in-table` planned (T-TBL) | ok |\n",
            "## Heading\n",
            "`cargo xtask after-heading` planned (T-H)\n",
            "\n",
            "```text\n",
            "fence\n",
            "```\n",
            "| tbl |\n",
            "`cargo xtask after-table` planned (T-T)\n",
            "Sentence ended.\n",
            "`cargo xtask after-period` planned (T-P).\n",
            "`cargo xtask before-list` planned (T-L)\n",
            "- next list item\n",
            "Final line `cargo xtask at-eof` planned (T-EOF)",
        ),
    )?;
    assert_eq!(check_xtask_command_doc_parity(&dir.path), Ok(()));

    // Unclosed angle placeholder `<broken` is treated as unknown command and rejected.
    let bad_angle = TempDir::new("xtask-cmd-bad-angle")?;
    bad_angle.write("docs/bad.md", "Run `cargo xtask <unclosed`.\n")?;
    assert!(check_xtask_command_doc_parity(&bad_angle.path).is_err());

    // Table cell boundary prevents planned() in next cell or next line from excusing previous cell.
    let bad_table = TempDir::new("xtask-cmd-bad-table")?;
    bad_table.write("docs/bad.md", "| `cargo xtask bogus` | planned (T-1) |\n")?;
    assert!(check_xtask_command_doc_parity(&bad_table.path).is_err());
    bad_table.write("docs/bad.md", "| `cargo xtask bogus`\nplanned (T-1)\n")?;
    assert!(check_xtask_command_doc_parity(&bad_table.path).is_err());

    // Block breaks stop backward/forward sentence search (heading, blank, table, fence, list).
    for (label, md) in [
        ("blank before", "planned (T-1)\n\n`cargo xtask bogus`\n"),
        ("heading before", "# planned (T-1)\n`cargo xtask bogus`\n"),
        ("table before", "| planned (T-1) |\n`cargo xtask bogus`\n"),
        ("fence before", "```\nplanned (T-1)\n```\n`cargo xtask bogus`\n"),
        ("period before", "planned (T-1).\n`cargo xtask bogus`\n"),
        ("blank after", "`cargo xtask bogus`\n\nplanned (T-1)\n"),
        ("list after", "`cargo xtask bogus`\n- planned (T-1)\n"),
        ("list self", "- `cargo xtask bogus`\n"),
        ("eof without planned", "`cargo xtask bogus`"),
    ] {
        let case_dir = TempDir::new("xtask-cmd-break")?;
        case_dir.write("docs/case.md", md)?;
        assert!(
            check_xtask_command_doc_parity(&case_dir.path).is_err(),
            "expected `{label}` to reject unannotated command"
        );
    }

    // Non-directory docs path triggers collect_files error; invalid UTF-8 triggers read error.
    let file_docs = TempDir::new("xtask-cmd-file-docs")?;
    file_docs.write("docs", "not a dir")?;
    assert!(check_xtask_command_doc_parity(&file_docs.path).is_err());

    let bad_utf8 = TempDir::new("xtask-cmd-utf8")?;
    bad_utf8.write_bytes("docs/bad.md", &[0xff, 0xfe])?;
    assert!(check_xtask_command_doc_parity(&bad_utf8.path).is_err());

    Ok(())
}
