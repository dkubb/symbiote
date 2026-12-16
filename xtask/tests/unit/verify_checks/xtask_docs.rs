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
