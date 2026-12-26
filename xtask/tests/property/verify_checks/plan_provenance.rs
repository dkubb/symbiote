use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;

use super::{
    check_plan_yaml_provenance, check_plan_yaml_provenance_with_git,
    resolve_head_ancestor_oids_batch,
};
use crate::domain::GitOid;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct PropTempDir {
    path: PathBuf,
}

impl PropTempDir {
    fn new(label: &str) -> Result<Self, TestCaseError> {
        let pid = std::process::id();
        let base = std::env::temp_dir();
        for _ in 0..64 {
            let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = base.join(format!("symbiote-prop-plan-prov-{label}-{pid}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(TestCaseError::fail(format!(
                        "failed to create temp dir `{}`: {err}",
                        path.display()
                    )));
                }
            }
        }
        Err(TestCaseError::fail("exhausted temp dir attempts"))
    }

    fn write(&self, rel: &str, content: &str) -> Result<(), TestCaseError> {
        self.write_bytes(rel, content.as_bytes())
    }

    fn write_bytes(&self, rel: &str, content: &[u8]) -> Result<(), TestCaseError> {
        let target = self.path.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|err| TestCaseError::fail(err.to_string()))?;
        }
        fs::write(&target, content).map_err(|err| TestCaseError::fail(err.to_string()))
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn fail_on_err<T, E: fmt::Display>(res: Result<T, E>) -> Result<T, TestCaseError> {
    res.map_err(|err| TestCaseError::fail(err.to_string()))
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, TestCaseError> {
    let output = fail_on_err(Command::new("git").arg("-C").arg(dir).args(args).output())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(TestCaseError::fail(format!(
            "git {args:?} failed with {}: {}",
            output.status,
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn init_temp_git_repo(dir: &Path, commit_msg: &str) -> Result<String, TestCaseError> {
    for args in [
        &["init", "--quiet"][..],
        &["config", "user.email", "test@example.com"][..],
        &["config", "user.name", "Test User"][..],
        &["commit", "--allow-empty", "--quiet", "-m", commit_msg][..],
    ] {
        drop(run_git(dir, args)?);
    }
    run_git(dir, &["rev-parse", "HEAD"])
}

fn build_valid_plan_yaml(tag: &str, head_oid: &str, short_oid: &str, evidence: &str) -> String {
    format!(
        concat!(
            "tasks:\n",
            "- id: T-{tag}-EV\n",
            "  status: completed\n",
            "  git_head_revision: '{head_oid}'\n",
            "  evidence: '{evidence}'\n",
            "- id: T-{tag}-WAIVED\n",
            "  status: completed\n",
            "  git_head_revision: '{short_oid}'\n",
            "  evidence_waived: 'docs-only'\n",
            "- id: T-{tag}-DEC\n",
            "  status: completed\n",
            "  decision:\n",
            "    answer: 'Keep single leaf crate'\n",
            "    decision_maker: 'Owner'\n",
            "    evidence: '{evidence}'\n",
            "- id: T-{tag}-PEND\n",
            "  status: pending\n",
        ),
        tag = tag,
        head_oid = head_oid,
        short_oid = short_oid,
        evidence = evidence,
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn valid_completed_tasks_pass_and_evidence_or_id_violations_are_rejected(
        tag in "[A-Z]{2,6}",
        evidence in "[a-z0-9][a-z0-9 ]{2,15}",
        short_len in 7usize..=12,
    ) {
        let dir = PropTempDir::new("ev-id")?;
        let head_oid = init_temp_git_repo(&dir.path, "Initial commit")?;
        let short_oid = &head_oid[..short_len];
        let broken_oid = "0ff7b1d452f00000000000000000000000000000";

        let valid_yaml = build_valid_plan_yaml(&tag, &head_oid, short_oid, &evidence);
        dir.write("plan.yaml", &valid_yaml)?;
        let ok_res = check_plan_yaml_provenance(&dir.path);
        prop_assert_eq!(ok_res, Ok(()));

        // Non-string, empty, or missing evidence / waiver / decision fields must fail.
        for bad_entry in [
            format!("tasks:\n- id: T-{tag}-BAD\n  status: completed\n  git_head_revision: '{head_oid}'\n"),
            format!("tasks:\n- id: T-{tag}-BAD\n  status: completed\n  git_head_revision: '{head_oid}'\n  evidence: '   '\n"),
            format!("tasks:\n- id: T-{tag}-BAD\n  status: completed\n  git_head_revision: '{head_oid}'\n  evidence: false\n"),
            format!("tasks:\n- id: T-{tag}-BAD\n  status: completed\n  git_head_revision: '{head_oid}'\n  evidence_waived: 1\n"),
            format!("tasks:\n- id: T-{tag}-BAD\n  status: completed\n  decision:\n    answer: 'Yes'\n    decision_maker: 'Owner'\n"),
            format!("tasks:\n- id: T-{tag}-BAD\n  status: completed\n  decision:\n    decision_maker: 'Owner'\n    evidence: 'ok'\n"),
            format!("tasks:\n- id: T-{tag}-BAD\n  status: completed\n  decision:\n    answer: 'Yes'\n"),
            format!("tasks:\n- id: T-{tag}-BAD\n  status: completed\n  decision:\n    answer: 'Yes'\n    decision_maker: 'Owner'\n    evidence: false\n"),
            format!("tasks:\n- id: T-{tag}-BAD\n  status: completed\n  git_head_revision: '{broken_oid}'\n  decision:\n    answer: 'Yes'\n    decision_maker: 'Owner'\n    evidence: 'ok'\n"),
        ] {
            dir.write("plan.yaml", &bad_entry)?;
            let res = check_plan_yaml_provenance(&dir.path);
            let has_task = res.as_ref().is_err_and(|m| m.contains(&format!("T-{tag}-BAD")));
            prop_assert!(has_task);
        }

        // Duplicate task IDs fail closed.
        let dup_yaml = format!(
            "tasks:\n- id: T-{tag}-DUP\n  status: completed\n  git_head_revision: '{head_oid}'\n  evidence: 'ok'\n- id: T-{tag}-DUP\n  status: pending\n"
        );
        dir.write("plan.yaml", &dup_yaml)?;
        let dup_res = check_plan_yaml_provenance(&dir.path);
        let dup_ok = dup_res.as_ref().is_err_and(|m| m.contains("duplicate task `id`"));
        prop_assert!(dup_ok);
    }

    #[test]
    fn head_branch_ancestry_rejects_unmerged_sibling_and_invalid_oids(
        tag in "[A-Z]{2,6}",
        short_len in 7usize..=10,
    ) {
        let dir = PropTempDir::new("ancestry")?;
        let base_oid = init_temp_git_repo(&dir.path, "Base commit")?;
        drop(run_git(&dir.path, &["checkout", "--quiet", "-b", "side-branch"])?);
        drop(run_git(&dir.path, &["commit", "--allow-empty", "--quiet", "-m", "Side commit"])?);
        let side_oid = run_git(&dir.path, &["rev-parse", "HEAD"])?;
        let short_side = &side_oid[..short_len];
        drop(run_git(&dir.path, &["checkout", "--quiet", "-"])?);
        drop(run_git(&dir.path, &["commit", "--allow-empty", "--quiet", "-m", "Main commit"])?);

        // Ancestor commit (with duplicate OIDs in the same plan) succeeds.
        let anc_yaml = format!(
            concat!(
                "tasks:\n",
                "- id: T-{tag}-A1\n",
                "  status: completed\n",
                "  git_head_revision: '{base_oid}'\n",
                "  evidence: 'ok'\n",
                "- id: T-{tag}-A2\n",
                "  status: completed\n",
                "  git_head_revision: '{base_oid}'\n",
                "  evidence: 'ok'\n",
            ),
            tag = tag,
            base_oid = base_oid,
        );
        dir.write("plan.yaml", &anc_yaml)?;
        let ok_res = check_plan_yaml_provenance(&dir.path);
        prop_assert_eq!(ok_res, Ok(()));

        let nonexistent_oid = "0ff7b1d452f00000000000000000000000000000";
        for (yaml, needle) in [
            (
                format!("tasks:\n- id: T-{tag}-NO\n  status: completed\n  evidence: 'ok'\n"),
                "missing `git_head_revision`",
            ),
            (
                format!("tasks:\n- id: T-{tag}-SYN\n  status: completed\n  git_head_revision: main\n  evidence: 'ok'\n"),
                "invalid OID syntax",
            ),
            (
                format!("tasks:\n- id: T-{tag}-NF\n  status: completed\n  git_head_revision: '{nonexistent_oid}'\n  evidence: 'ok'\n"),
                "not an ancestor of `HEAD`",
            ),
            (
                format!("tasks:\n- id: T-{tag}-SF\n  status: completed\n  git_head_revision: '{side_oid}'\n  evidence: 'ok'\n"),
                "not an ancestor of `HEAD`",
            ),
            (
                format!("tasks:\n- id: T-{tag}-SS\n  status: completed\n  git_head_revision: '{short_side}'\n  evidence: 'ok'\n"),
                "not an ancestor of `HEAD`",
            ),
        ] {
            dir.write("plan.yaml", &yaml)?;
            let res = check_plan_yaml_provenance(&dir.path);
            let matched = res.as_ref().is_err_and(|m| m.contains(needle));
            prop_assert!(matched);
        }
    }

    #[test]
    fn optional_archive_enforces_completion_uniqueness_and_no_active_dependents(
        tag in "[A-Z]{2,6}",
    ) {
        let dir = PropTempDir::new("archive")?;
        let head_oid = init_temp_git_repo(&dir.path, "Archive base")?;

        let plan_ok = format!(
            concat!(
                "tasks:\n",
                "- id: T-{tag}-BASE\n",
                "  status: pending\n",
                "- id: T-{tag}-PEND\n",
                "  status: pending\n",
                "  depends_on:\n",
                "  - T-{tag}-BASE\n",
                "- id: T-{tag}-DONE\n",
                "  status: completed\n",
                "  depends_on:\n",
                "  - T-{tag}-ARCH\n",
                "  git_head_revision: '{head_oid}'\n",
                "  evidence: 'ok'\n",
            ),
            tag = tag,
            head_oid = head_oid,
        );
        dir.write("plan.yaml", &plan_ok)?;
        dir.write("docs/plan-archive.yaml", "tasks: []\n")?;
        let empty_arch_ok = check_plan_yaml_provenance(&dir.path);
        prop_assert_eq!(empty_arch_ok, Ok(()));

        let arch_ok = format!(
            "tasks:\n- id: T-{tag}-ARCH\n  status: completed\n  git_head_revision: '{head_oid}'\n  evidence: 'ok'\n"
        );
        dir.write("docs/plan-archive.yaml", &arch_ok)?;
        let valid_arch_ok = check_plan_yaml_provenance(&dir.path);
        prop_assert_eq!(valid_arch_ok, Ok(()));

        // Active dependent pointing to archived task must fail.
        let active_dep_plan = format!(
            "tasks:\n- id: T-{tag}-DEP\n  status: pending\n  depends_on:\n  - T-{tag}-ARCH\n"
        );
        dir.write("plan.yaml", &active_dep_plan)?;
        let dep_err = check_plan_yaml_provenance(&dir.path);
        let is_dep_err = dep_err.as_ref().is_err_and(|m| m.contains("active dependent"));
        prop_assert!(is_dep_err);

        // Duplicate ID across plan.yaml and docs/plan-archive.yaml fails.
        let dup_plan = format!("tasks:\n- id: T-{tag}-ARCH\n  status: pending\n");
        dir.write("plan.yaml", &dup_plan)?;
        let dup_err = check_plan_yaml_provenance(&dir.path);
        let is_dup_err = dup_err.as_ref().is_err_and(|m| m.contains("duplicate task `id`"));
        prop_assert!(is_dup_err);

        // Non-completed task inside archive fails.
        dir.write("plan.yaml", &format!("tasks:\n- id: T-{tag}-OK\n  status: pending\n"))?;
        dir.write(
            "docs/plan-archive.yaml",
            &format!("tasks:\n- id: T-{tag}-PEND\n  status: pending\n"),
        )?;
        let status_err = check_plan_yaml_provenance(&dir.path);
        let is_status_err = status_err.as_ref().is_err_and(|m| m.contains("non-completed status"));
        prop_assert!(is_status_err);
    }

    #[test]
    fn shallow_clone_accepts_non_zero_oid_and_rejects_zero_padded_placeholder(
        tag in "[A-Z]{2,6}",
        prefix in "[1-9a-f]{24}",
    ) {
        let origin = PropTempDir::new("shallow-origin")?;
        let first_oid = init_temp_git_repo(&origin.path, "First")?;
        drop(run_git(&origin.path, &["commit", "--allow-empty", "--quiet", "-m", "Second"])?);

        let shallow_parent = PropTempDir::new("shallow-clone")?;
        let shallow_repo = shallow_parent.path.join("clone");
        let origin_url = format!("file://{}", origin.path.display());
        let status = fail_on_err(
            Command::new("git")
                .args(["clone", "--quiet", "--depth", "1", &origin_url])
                .arg(&shallow_repo)
                .status(),
        )?;
        prop_assert!(status.success());

        fail_on_err(fs::write(
            shallow_repo.join("plan.yaml"),
            format!(
                "tasks:\n- id: T-{tag}-SHALLOW\n  status: completed\n  git_head_revision: '{first_oid}'\n  evidence: 'ok'\n"
            ),
        ))?;
        let ok_res = check_plan_yaml_provenance(&shallow_repo);
        prop_assert_eq!(ok_res, Ok(()));

        let zero_oid = format!("{prefix}0000000000000000");
        fail_on_err(fs::write(
            shallow_repo.join("plan.yaml"),
            format!(
                "tasks:\n- id: T-{tag}-ZERO\n  status: completed\n  git_head_revision: '{zero_oid}'\n  evidence: 'ok'\n"
            ),
        ))?;
        let zero_res = check_plan_yaml_provenance(&shallow_repo);
        let is_zero = zero_res.as_ref().is_err_and(|m| m.contains("zero-padded placeholder OID"));
        prop_assert!(is_zero);

        // Nonexistent git binary fails spawn in both shallow check and batch resolver.
        let spawn_err = check_plan_yaml_provenance_with_git(
            &shallow_repo,
            "symbiote-nonexistent-git-binary-prop",
        );
        let has_spawn_err = spawn_err.as_ref().is_err_and(|m| m.contains("failed to run"));
        prop_assert!(has_spawn_err);

        let oid40 = fail_on_err(GitOid::try_new(first_oid.clone()).map_err(|e| format!("{e:?}")))?;
        let batch_err = resolve_head_ancestor_oids_batch(
            "symbiote-nonexistent-git-binary-prop",
            &origin.path,
            &[&oid40],
        );
        let has_batch_err = batch_err.as_ref().is_err_and(|m| m.contains("failed to run"));
        prop_assert!(has_batch_err);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;

            let helper_dir = PropTempDir::new("self-del-git")?;
            let fake_git = helper_dir.path.join("fake-git.sh");
            fail_on_err(fs::write(
                &fake_git,
                format!(
                    "#!/bin/sh\nif [ \"$3\" = \"rev-list\" ]; then\n  rm -f \"{}\"\n  echo \"{}\"\n  exit 0\nfi\nexit 1\n",
                    fake_git.display(),
                    first_oid
                ),
            ))?;
            fail_on_err(fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)))?;
            let short_oid = fail_on_err(
                GitOid::try_new(first_oid[..8].to_owned()).map_err(|e| format!("{e:?}")),
            )?;
            let short_err = resolve_head_ancestor_oids_batch(
                &fake_git.to_string_lossy(),
                &origin.path,
                &[&short_oid],
            );
            let is_short_err = short_err.as_ref().is_err_and(|m| m.contains("failed to run"));
            prop_assert!(is_short_err);
        }
    }

    #[test]
    fn malformed_manifests_unreadable_files_and_broken_git_fail_closed(
        bad_idx in 0usize..6,
    ) {
        // Missing plan.yaml fails.
        let empty = PropTempDir::new("missing")?;
        let missing_err = check_plan_yaml_provenance(&empty.path);
        prop_assert!(missing_err.is_err());

        // Invalid UTF-8 in plan.yaml and docs/plan-archive.yaml fail.
        let utf8 = PropTempDir::new("utf8")?;
        utf8.write_bytes("plan.yaml", &[0xff])?;
        let bad_plan_utf8 = check_plan_yaml_provenance(&utf8.path);
        prop_assert!(bad_plan_utf8.is_err());

        utf8.write("plan.yaml", "tasks: []\n")?;
        utf8.write_bytes("docs/plan-archive.yaml", &[0xff])?;
        let bad_arch_utf8 = check_plan_yaml_provenance(&utf8.path);
        prop_assert!(bad_arch_utf8.is_err());

        // Malformed YAML variants fail.
        let bad_cases = [
            "tasks: [unclosed",
            "- top_level_list\n",
            "other: []\n",
            "tasks:\n- not_a_mapping\n",
            "tasks:\n- status: pending\n",
            "tasks:\n- id: '   '\n  status: pending\n",
        ];
        let malformed = PropTempDir::new("malformed")?;
        for idx in [bad_idx, (bad_idx + 1) % bad_cases.len(), (bad_idx + 2) % bad_cases.len()] {
            malformed.write("plan.yaml", bad_cases[idx])?;
            let res = check_plan_yaml_provenance(&malformed.path);
            prop_assert!(res.is_err());
        }

        // Non-git directory fails shallow-repository probe.
        malformed.write("plan.yaml", "tasks: []\n")?;
        let non_git_res = check_plan_yaml_provenance(&malformed.path);
        prop_assert!(non_git_res.is_err());

        // Unborn HEAD git repo fails `git rev-list HEAD`.
        let unborn = PropTempDir::new("unborn")?;
        drop(run_git(&unborn.path, &["init", "--quiet"])?);
        unborn.write(
            "plan.yaml",
            "tasks:\n- id: T-UNBORN\n  status: completed\n  git_head_revision: '1111111111111111111111111111111111111111'\n  evidence: 'ok'\n",
        )?;
        let unborn_res = check_plan_yaml_provenance(&unborn.path);
        prop_assert!(unborn_res.is_err());
    }
}
