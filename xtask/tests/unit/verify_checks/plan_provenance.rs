use std::path::Path;

use super::*;

fn init_temp_git_repo(dir: &Path) -> Result<String, String> {
    for args in [
        vec!["init", "--quiet"],
        vec!["config", "user.email", "test@example.com"],
        vec!["config", "user.name", "Test User"],
        vec!["commit", "--allow-empty", "--quiet", "-m", "Initial commit"],
    ] {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(&args)
            .status()
            .map_err(|err| format!("failed to run git {args:?}: {err}"))?;
        if !status.success() {
            return Err(format!("git {args:?} failed with {status}"));
        }
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "HEAD"])
        .output()
        .map_err(|err| format!("failed to resolve HEAD: {err}"))?;
    if !output.status.success() {
        return Err(format!("git rev-parse HEAD failed with {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

#[test]
fn plan_yaml_provenance_enforces_evidence_and_duplicate_task_ids() -> Result<(), String> {
    let dir = TempDir::new("plan-provenance-ev")?;
    let head_oid = init_temp_git_repo(&dir.path)?;
    let broken_oid = "0ff7b1d452f00000000000000000000000000000";

    // Positive fixture: valid commit OID + evidence / evidence_waived + decision record + allowlisted legacy debt.
    dir.write(
        "plan.yaml",
        &format!(
            concat!(
                "tasks:\n",
                "- id: T-OK-EVIDENCE\n",
                "  status: completed\n",
                "  git_head_revision: {head_oid}\n",
                "  evidence: 'HEAD {head_oid}: cargo xtask ci PASS'\n",
                "- id: T-OK-WAIVED\n",
                "  status: completed\n",
                "  git_head_revision: {head_oid}\n",
                "  evidence_waived: 'docs-only migration'\n",
                "- id: T-OK-DECISION\n",
                "  status: completed\n",
                "  decision:\n",
                "    answer: 'Keep single leaf crate'\n",
                "    decision_maker: 'Dan Kubb'\n",
                "    evidence: 'Recorded in triage'\n",
                "- id: T-LEGACY-DEBT\n",
                "  status: completed\n",
                "  git_head_revision: {broken_oid}\n",
                "- id: T-PENDING\n",
                "  status: pending\n",
            ),
            head_oid = head_oid,
            broken_oid = broken_oid,
        ),
    )?;
    assert_eq!(
        super::check_plan_yaml_provenance_with(&dir.path, &["T-LEGACY-DEBT"], &["T-LEGACY-DEBT"],),
        Ok(())
    );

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
    let bad_decision = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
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
    let bad_decision_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(bad_decision_oid.as_ref().is_err_and(|m| m.contains("T-BAD-DECISION-OID")));

    // Negative: new completed task missing both evidence and evidence_waived fails.
    dir.write(
        "plan.yaml",
        &format!("tasks:\n- id: T-NO-EV\n  status: completed\n  git_head_revision: {head_oid}\n"),
    )?;
    let no_ev = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(no_ev.as_ref().is_err_and(|m| m.contains("T-NO-EV") && m.contains("evidence:")));

    // Negative: whitespace-only evidence fails.
    dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-EMPTY-EV\n  status: completed\n  git_head_revision: {head_oid}\n  evidence: '   '\n"
            ),
        )?;
    let empty_ev = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(empty_ev.as_ref().is_err_and(|m| m.contains("T-EMPTY-EV")));

    // Negative: duplicate task ID fails.
    dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-DUP\n  status: completed\n  git_head_revision: {head_oid}\n  evidence: 'ok'\n- id: T-DUP\n  status: pending\n"
            ),
        )?;
    let dup = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(dup.as_ref().is_err_and(|m| m.contains("duplicate task `id` `T-DUP`")));

    Ok(())
}

#[test]
fn plan_yaml_provenance_enforces_oid_resolution_and_shrinking_allowlists() -> Result<(), String> {
    let dir = TempDir::new("plan-provenance-oid")?;
    let head_oid = init_temp_git_repo(&dir.path)?;
    let broken_oid = "0ff7b1d452f00000000000000000000000000000";

    // Negative: missing git_head_revision fails.
    dir.write("plan.yaml", "tasks:\n- id: T-NO-OID\n  status: completed\n  evidence: 'ok'\n")?;
    let no_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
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
    let ref_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(
        ref_oid
            .as_ref()
            .is_err_and(|m| m.contains("T-REF-OID") && m.contains("invalid OID syntax"))
    );

    // Negative: unresolvable 40-hex commit OID not in allowlist fails.
    dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-BAD-OID\n  status: completed\n  git_head_revision: {broken_oid}\n  evidence: 'ok'\n"
            ),
        )?;
    let bad_oid = super::check_plan_yaml_provenance_with(&dir.path, &[], &[]);
    assert!(
        bad_oid
            .as_ref()
            .is_err_and(|m| m.contains("T-BAD-OID") && m.contains("unresolvable commit OID"))
    );

    // Negative: stale broken-OID and missing-evidence allowlist entries fail.
    dir.write(
            "plan.yaml",
            &format!(
                "tasks:\n- id: T-REPAIRED\n  status: completed\n  git_head_revision: {head_oid}\n  evidence: 'ok'\n"
            ),
        )?;
    let stale_oid = super::check_plan_yaml_provenance_with(&dir.path, &["T-REPAIRED"], &[]);
    assert!(stale_oid.as_ref().is_err_and(|m| m.contains("stale PLAN_BROKEN_OID_ALLOWLIST")));

    let stale_ev = super::check_plan_yaml_provenance_with(&dir.path, &[], &["T-REPAIRED"]);
    assert!(stale_ev.as_ref().is_err_and(|m| m.contains("stale PLAN_MISSING_EVIDENCE_ALLOWLIST")));

    Ok(())
}
