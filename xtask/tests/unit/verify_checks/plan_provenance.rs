use std::path::Path;

use super::*;

fn run_git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .map_err(|err| format!("failed to run git {args:?}: {err}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {args:?} failed with {}: {}", output.status, stderr.trim()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn run_git_ok(dir: &Path, args: &[&str]) -> Result<(), String> {
    run_git(dir, args).map(|_| ())
}

fn init_temp_git_repo(dir: &Path) -> Result<String, String> {
    for args in [
        &["init", "--quiet"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test User"][..],
        &["commit", "--allow-empty", "--quiet", "-m", "Initial commit"][..],
    ] {
        run_git_ok(dir, args)?;
    }
    run_git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn plan_yaml_provenance_enforces_evidence_and_duplicate_task_ids() -> Result<(), String> {
    let dir = TempDir::new("plan-provenance-ev")?;
    let head_oid = init_temp_git_repo(&dir.path)?;
    let short_head_oid = &head_oid[..8];
    let broken_oid = "0ff7b1d452f00000000000000000000000000000";

    // Positive fixture: ancestor commit OID (full and short) + string evidence / evidence_waived + decision record.
    dir.write(
        "plan.yaml",
        &format!(
            concat!(
                "tasks:\n",
                "- id: T-OK-EVIDENCE\n",
                "  status: completed\n",
                "  git_head_revision: '{head_oid}'\n",
                "  evidence: 'HEAD {head_oid}: cargo xtask ci PASS'\n",
                "- id: T-OK-WAIVED\n",
                "  status: completed\n",
                "  git_head_revision: '{short_head_oid}'\n",
                "  evidence_waived: 'docs-only migration'\n",
                "- id: T-OK-DECISION\n",
                "  status: completed\n",
                "  decision:\n",
                "    answer: 'Keep single leaf crate'\n",
                "    decision_maker: 'Dan Kubb'\n",
                "    evidence: 'Recorded in triage'\n",
                "- id: T-PENDING\n",
                "  status: pending\n",
            ),
            head_oid = head_oid,
            short_head_oid = short_head_oid,
        ),
    )?;
    assert_eq!(super::check_plan_yaml_provenance(&dir.path), Ok(()));

    // Negative: decision task missing decision.evidence fails.
    dir.write(
        "plan.yaml",
        concat!(
            "tasks:\n",
            "- id: T-BAD-DECISION\n",
            "  status: completed\n",
            "  decision:\n",
            "    answer: 'Keep'\n",
            "    decision_maker: 'Dan Kubb'\n",
        ),
    )?;
    let bad_decision = super::check_plan_yaml_provenance(&dir.path);
    assert!(bad_decision.as_ref().is_err_and(|m| m.contains("T-BAD-DECISION")));

    // Negative: decision task carrying a bogus git_head_revision still fails OID validation.
    dir.write(
        "plan.yaml",
        &format!(
            concat!(
                "tasks:\n",
                "- id: T-BAD-DECISION-OID\n",
                "  status: completed\n",
                "  git_head_revision: {broken_oid}\n",
                "  decision:\n",
                "    answer: 'Keep'\n",
                "    decision_maker: 'Dan Kubb'\n",
                "    evidence: 'Recorded'\n",
            ),
            broken_oid = broken_oid,
        ),
    )?;
    let bad_decision_oid = super::check_plan_yaml_provenance(&dir.path);
    assert!(bad_decision_oid.as_ref().is_err_and(|m| m.contains("T-BAD-DECISION-OID")));

    // Negative: new completed task missing both evidence and evidence_waived fails.
    dir.write(
        "plan.yaml",
        &format!("tasks:\n- id: T-NO-EV\n  status: completed\n  git_head_revision: {head_oid}\n"),
    )?;
    let no_ev = super::check_plan_yaml_provenance(&dir.path);
    assert!(no_ev.as_ref().is_err_and(|m| m.contains("T-NO-EV") && m.contains("evidence:")));

    // Negative: duplicate task ID fails.
    dir.write(
        "plan.yaml",
        &format!(
            "tasks:\n- id: T-DUP\n  status: completed\n  git_head_revision: {head_oid}\n  evidence: 'ok'\n- id: T-DUP\n  status: pending\n"
        ),
    )?;
    let dup = super::check_plan_yaml_provenance(&dir.path);
    assert!(dup.as_ref().is_err_and(|m| m.contains("duplicate task `id` `T-DUP`")));

    Ok(())
}

#[test]
fn plan_yaml_provenance_rejects_non_string_yaml_evidence_values() -> Result<(), String> {
    let dir = TempDir::new("plan-provenance-non-str-ev")?;
    let head_oid = init_temp_git_repo(&dir.path)?;

    for (label, field_line) in [
        ("whitespace evidence", "  evidence: '   '\n"),
        ("boolean false evidence", "  evidence: false\n"),
        ("boolean true evidence", "  evidence: true\n"),
        ("integer zero evidence", "  evidence: 0\n"),
        ("array evidence", "  evidence: ['ok']\n"),
        ("boolean false evidence_waived", "  evidence_waived: false\n"),
        ("boolean true evidence_waived", "  evidence_waived: true\n"),
        ("integer evidence_waived", "  evidence_waived: 1\n"),
    ] {
        dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-BAD-EV\n  status: completed\n  git_head_revision: {head_oid}\n{field_line}"
            ),
        )?;
        let res = super::check_plan_yaml_provenance(&dir.path);
        assert!(
            res.as_ref().is_err_and(|m| m.contains("T-BAD-EV")),
            "expected `{label}` to fail provenance check, got: {res:?}"
        );
    }

    // Negative: non-string boolean inside decision.evidence fails.
    dir.write(
        "plan.yaml",
        concat!(
            "tasks:\n",
            "- id: T-BOOL-DECISION\n",
            "  status: completed\n",
            "  decision:\n",
            "    answer: 'Keep'\n",
            "    decision_maker: 'Dan Kubb'\n",
            "    evidence: false\n",
        ),
    )?;
    let bool_decision = super::check_plan_yaml_provenance(&dir.path);
    assert!(bool_decision.as_ref().is_err_and(|m| m.contains("T-BOOL-DECISION")));

    Ok(())
}

#[test]
fn plan_yaml_provenance_enforces_head_branch_ancestry_with_zero_allowlists() -> Result<(), String> {
    let dir = TempDir::new("plan-provenance-oid")?;
    let base_oid = init_temp_git_repo(&dir.path)?;
    let broken_oid = "0ff7b1d452f00000000000000000000000000000";

    // Create a real commit on an unmerged sibling branch so it exists in `.git/objects`
    // (would pass `git cat-file -e`) but is NOT an ancestor of `HEAD`.
    run_git_ok(&dir.path, &["checkout", "--quiet", "-b", "side-branch"])?;
    run_git_ok(&dir.path, &["commit", "--allow-empty", "--quiet", "-m", "Side commit"])?;
    let side_oid = run_git(&dir.path, &["rev-parse", "HEAD"])?;
    let short_side_oid = &side_oid[..8];
    run_git_ok(&dir.path, &["checkout", "--quiet", "-"])?;
    run_git_ok(&dir.path, &["commit", "--allow-empty", "--quiet", "-m", "Main commit"])?;

    // Negative: missing git_head_revision fails.
    dir.write("plan.yaml", "tasks:\n- id: T-NO-OID\n  status: completed\n  evidence: 'ok'\n")?;
    let no_oid = super::check_plan_yaml_provenance(&dir.path);
    assert!(
        no_oid
            .as_ref()
            .is_err_and(|m| m.contains("T-NO-OID") && m.contains("missing `git_head_revision`"))
    );

    // Negative: non-hex ref name fails.
    dir.write(
        "plan.yaml",
        "tasks:\n- id: T-REF-OID\n  status: completed\n  git_head_revision: main\n  evidence: 'ok'\n",
    )?;
    let ref_oid = super::check_plan_yaml_provenance(&dir.path);
    assert!(
        ref_oid
            .as_ref()
            .is_err_and(|m| m.contains("T-REF-OID") && m.contains("invalid OID syntax"))
    );

    // Negative: nonexistent 40-hex commit OID fails.
    dir.write(
        "plan.yaml",
        &format!(
            "tasks:\n- id: T-BAD-OID\n  status: completed\n  git_head_revision: {broken_oid}\n  evidence: 'ok'\n"
        ),
    )?;
    let bad_oid = super::check_plan_yaml_provenance(&dir.path);
    assert!(
        bad_oid
            .as_ref()
            .is_err_and(|m| m.contains("T-BAD-OID") && m.contains("not an ancestor of `HEAD`"))
    );

    // Negative: real commit on an unmerged sibling branch fails ancestry check (full & short OID).
    for (label, oid) in [
        ("full sibling-branch OID", side_oid.as_str()),
        ("short sibling-branch OID", short_side_oid),
    ] {
        dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-DETACHED\n  status: completed\n  git_head_revision: '{oid}'\n  evidence: 'ok'\n"
            ),
        )?;
        let res = super::check_plan_yaml_provenance(&dir.path);
        assert!(
            res.as_ref()
                .is_err_and(|m| m.contains("T-DETACHED") && m.contains("not an ancestor of `HEAD`")),
            "expected `{label}` to fail ancestry check, got: {res:?}"
        );
    }

    // Positive: ancestor commit (`base_oid`) passes on `HEAD`.
    dir.write(
        "plan.yaml",
        &format!(
            "tasks:\n- id: T-ANCESTOR\n  status: completed\n  git_head_revision: {base_oid}\n  evidence: 'ok'\n"
        ),
    )?;
    assert_eq!(super::check_plan_yaml_provenance(&dir.path), Ok(()));

    Ok(())
}

#[test]
fn plan_yaml_provenance_validates_optional_archive_and_rejects_invalid_archival()
-> Result<(), String> {
    let dir = TempDir::new("plan-provenance-archive")?;
    let head_oid = init_temp_git_repo(&dir.path)?;
    let broken_oid = "0ff7b1d452f00000000000000000000000000000";

    // Positive: empty archive (`tasks: []`) passes alongside plan.yaml.
    dir.write(
        "plan.yaml",
        &format!(
            concat!(
                "tasks:\n",
                "- id: T-ACTIVE\n",
                "  status: pending\n",
                "- id: T-DONE-PLAN\n",
                "  status: completed\n",
                "  depends_on:\n",
                "  - T-ARCHIVED\n",
                "  git_head_revision: {head_oid}\n",
                "  evidence: 'done'\n",
            ),
            head_oid = head_oid,
        ),
    )?;
    dir.write("docs/plan-archive.yaml", "tasks: []\n")?;
    assert_eq!(super::check_plan_yaml_provenance(&dir.path), Ok(()));

    // Positive: archived completed task with valid HEAD ancestor + evidence passes
    // even when a completed task in plan.yaml depends on it.
    dir.write(
        "docs/plan-archive.yaml",
        &format!(
            concat!(
                "tasks:\n",
                "- id: T-ARCHIVED\n",
                "  status: completed\n",
                "  git_head_revision: {head_oid}\n",
                "  evidence: 'archived ok'\n",
            ),
            head_oid = head_oid,
        ),
    )?;
    assert_eq!(super::check_plan_yaml_provenance(&dir.path), Ok(()));

    // Negative: archiving a task still referenced by a non-completed dependent in plan.yaml fails.
    dir.write(
        "plan.yaml",
        concat!(
            "tasks:\n",
            "- id: T-PENDING-DEP\n",
            "  status: pending\n",
            "  depends_on:\n",
            "  - T-ARCHIVED\n",
        ),
    )?;
    let active_dependent_err = super::check_plan_yaml_provenance(&dir.path);
    assert!(
        active_dependent_err.as_ref().is_err_and(|m| m.contains("T-ARCHIVED")
            && m.contains("T-PENDING-DEP")
            && m.contains("active dependent")),
        "got: {active_dependent_err:?}"
    );

    // Negative: duplicate task ID across plan.yaml and docs/plan-archive.yaml fails.
    dir.write("plan.yaml", "tasks:\n- id: T-ARCHIVED\n  status: pending\n")?;
    let duplicate_id_err = super::check_plan_yaml_provenance(&dir.path);
    assert!(
        duplicate_id_err.as_ref().is_err_and(|m| m.contains("duplicate task `id` `T-ARCHIVED`")),
        "got: {duplicate_id_err:?}"
    );

    // Negative: non-completed task in docs/plan-archive.yaml fails.
    dir.write("plan.yaml", "tasks:\n- id: T-ACTIVE\n  status: pending\n")?;
    dir.write("docs/plan-archive.yaml", "tasks:\n- id: T-NOT-DONE\n  status: pending\n")?;
    let status_err = super::check_plan_yaml_provenance(&dir.path);
    assert!(
        status_err
            .as_ref()
            .is_err_and(|m| m.contains("T-NOT-DONE") && m.contains("non-completed status")),
        "got: {status_err:?}"
    );

    // Negative: archived completed task missing evidence fails.
    dir.write(
        "docs/plan-archive.yaml",
        &format!(
            "tasks:\n- id: T-ARCH-NO-EV\n  status: completed\n  git_head_revision: {head_oid}\n"
        ),
    )?;
    let no_ev_err = super::check_plan_yaml_provenance(&dir.path);
    assert!(
        no_ev_err
            .as_ref()
            .is_err_and(|m| m.contains("T-ARCH-NO-EV") && m.contains("plan-archive.yaml")),
        "got: {no_ev_err:?}"
    );

    // Negative: archived completed task with non-ancestor OID fails.
    dir.write(
        "docs/plan-archive.yaml",
        &format!(
            "tasks:\n- id: T-ARCH-BAD-OID\n  status: completed\n  git_head_revision: {broken_oid}\n  evidence: 'ok'\n"
        ),
    )?;
    let oid_err = super::check_plan_yaml_provenance(&dir.path);
    assert!(
        oid_err
            .as_ref()
            .is_err_and(|m| m.contains("T-ARCH-BAD-OID") && m.contains("not an ancestor of `HEAD`")),
        "got: {oid_err:?}"
    );

    Ok(())
}
