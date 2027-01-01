use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::super::{
    CommandOutput, CommandRunner, PrepareCandidateOutcome, PrepareCandidateRequest,
    inspect_post_merge_cleanup, prepare_integration_candidate, verify_minimal_dag_merge_topology,
};
use crate::domain::{FullGitSha, GateKind, GitBranchName, TaskId};
use crate::runner::NullStdinCommand;

static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Result<Self, String> {
        let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-merge-loop-{label}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path)
            .map_err(|err| format!("failed to create temp dir `{}`: {err}", path.display()))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

struct IsolatedGitRunner;

impl IsolatedGitRunner {
    fn run_inner(
        program: &str,
        args: &[&str],
        cwd: &Path,
        timeout: Duration,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        let mut cmd = NullStdinCommand::new(program, GateKind::LocalHelper)
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_NO_REPLACE_OBJECTS", "1")
            .env("GIT_GRAFT_FILE", "/dev/null")
            .env("GIT_AUTHOR_NAME", "Symbiote Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Symbiote Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com");
        for (key, value) in envs {
            cmd = cmd.env(key, value);
        }
        let output =
            cmd.run_output_with_timeout(&format!("failed to spawn `{program}`"), timeout)?;
        Ok(CommandOutput {
            status_code: output.status.code(),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
    }
}

impl CommandRunner for IsolatedGitRunner {
    fn run(&mut self, program: &str, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        Self::run_inner(program, args, cwd, GateKind::LocalHelper.timeout().as_duration(), &[])
    }

    fn run_with_timeout(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        timeout: Duration,
    ) -> Result<CommandOutput, String> {
        Self::run_inner(program, args, cwd, timeout, &[])
    }

    fn run_with_env(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        Self::run_inner(program, args, cwd, GateKind::LocalHelper.timeout().as_duration(), envs)
    }
}

fn git(cwd: &Path, args: &[&str]) -> Result<String, String> {
    git_at(cwd, args, 1_798_675_200)
}

fn git_at(cwd: &Path, args: &[&str], unix_ts: i64) -> Result<String, String> {
    let ts = format!("@{unix_ts} +0000");
    let mut runner = IsolatedGitRunner;
    let out = runner.run_with_env(
        "git",
        args,
        cwd,
        &[("GIT_AUTHOR_DATE", &ts), ("GIT_COMMITTER_DATE", &ts)],
    )?;
    if !out.success() {
        return Err(format!(
            "`git {}` in `{}` failed: {}",
            args.join(" "),
            cwd.display(),
            out.stderr.trim()
        ));
    }
    Ok(out.stdout.trim().to_owned())
}

fn commit_file(
    repo: &Path,
    file: &str,
    body: &str,
    msg: &str,
    ts: i64,
) -> Result<FullGitSha, String> {
    fs::write(repo.join(file), body).map_err(|err| format!("failed to write `{file}`: {err}"))?;
    drop(git_at(repo, &["add", file], ts)?);
    drop(git_at(repo, &["commit", "-m", msg], ts)?);
    let sha = git(repo, &["rev-parse", "HEAD"])?;
    FullGitSha::try_new(sha).map_err(|e| e.to_string())
}

fn rev_sha(repo: &Path, rev: &str) -> Result<FullGitSha, String> {
    let raw = git(repo, &["rev-parse", rev])?;
    FullGitSha::try_new(raw).map_err(|e| e.to_string())
}

struct LocalRepoFixture {
    root: TempDir,
    bare: PathBuf,
    clone: PathBuf,
    x0: FullGitSha,
    x1: FullGitSha,
    f1: FullGitSha,
}

impl LocalRepoFixture {
    fn new(label: &str) -> Result<Self, String> {
        let root = TempDir::new(label)?;
        let bare = root.path().join("remote.git");
        let clone = root.path().join("clone");
        fs::create_dir_all(&bare).map_err(|e| e.to_string())?;
        fs::create_dir_all(&clone).map_err(|e| e.to_string())?;

        drop(git(&bare, &["init", "--bare", "--initial-branch=main"])?);
        drop(git(&clone, &["init", "--initial-branch=main"])?);
        drop(git(&clone, &["remote", "add", "origin", &bare.to_string_lossy()])?);

        fs::write(clone.join("plan.yaml"), "tasks:\n- id: T-HARDEN-GIT-GATES-AND-WORKTREE-GC\n")
            .map_err(|err| format!("failed to write fixture plan.yaml: {err}"))?;
        drop(git_at(&clone, &["add", "plan.yaml"], 1_798_675_190)?);
        let x0 = commit_file(&clone, "base.txt", "v0\n", "Add base v0", 1_798_675_200)?;
        let x1 = commit_file(&clone, "main1.txt", "m1\n", "Add main1", 1_798_675_210)?;
        drop(git(&clone, &["push", "origin", "refs/heads/main:refs/heads/main"])?);

        drop(git(&clone, &["checkout", "-b", "dkubb/add/feature", x0.as_str()])?);
        let f1 = commit_file(&clone, "feature.txt", "f1\n", "Add feature", 1_798_675_220)?;
        drop(git(
            &clone,
            &["push", "origin", "refs/heads/dkubb/add/feature:refs/heads/dkubb/add/feature"],
        )?);
        drop(git(&clone, &["checkout", "main"])?);

        Ok(Self { root, bare, clone, x0, x1, f1 })
    }

    fn advance_main(&self, file: &str, body: &str, ts: i64) -> Result<FullGitSha, String> {
        drop(git(&self.clone, &["checkout", "main"])?);
        let sha = commit_file(&self.clone, file, body, &format!("Add {file}"), ts)?;
        drop(git(&self.clone, &["push", "origin", "refs/heads/main:refs/heads/main"])?);
        Ok(sha)
    }
}

fn test_task_id() -> Result<TaskId, String> {
    TaskId::try_new("T-HARDEN-GIT-GATES-AND-WORKTREE-GC".to_owned()).map_err(|e| e.to_string())
}

#[test]
fn real_git_topology_permits_dag_chart_joins_and_rejects_foxtrot_stacked_and_unlanded_queue()
-> Result<(), String> {
    let fx = LocalRepoFixture::new("topology")?;
    let mut runner = IsolatedGitRunner;
    let head_branch =
        GitBranchName::try_new("dkubb/add/feature".to_owned()).map_err(|e| e.to_string())?;
    let task_id = test_task_id()?;

    // 1. Canonical single [X1, F1] merge passes topology check.
    let PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: c1 } =
        prepare_integration_candidate(
            &mut runner,
            &fx.clone,
            &PrepareCandidateRequest {
                target_sha: fx.x1.clone(),
                target_label: "main".to_owned(),
                feature_head_sha: fx.f1.clone(),
                head_branch: head_branch.clone(),
                task_id: task_id.clone(),
            },
        )?
    else {
        return Err("expected MergeCommitCreated for [X1, F1]".to_owned());
    };
    assert_eq!(
        verify_minimal_dag_merge_topology(&mut runner, &fx.clone, "origin/main", &fx.x1, &c1)?,
        Some(fx.f1.clone())
    );
    let msg = git(&fx.clone, &["show", "-s", "--format=%B", c1.as_str()])?;
    assert!(msg.starts_with("Merge dkubb/add/feature onto main"));
    assert!(msg.contains("Task: T-HARDEN-GIT-GATES-AND-WORKTREE-GC"));
    crate::commit_msg::validate_candidate_commit_message(
        c1.as_str(),
        true,
        &msg,
        &std::collections::BTreeSet::from([task_id.clone()]),
    )?;

    // 1b. A follow-up commit on top of a target integration merge `[X1, F1]` buries the
    //     target-base merge below `HEAD` and MUST be REJECTED even while `main == X1`, per
    //     `spec/PREFERENCES.md:521-535` (at most one target-integration merge at `HEAD`).
    drop(git(&fx.clone, &["checkout", "-b", "followup-on-c1", c1.as_str()])?);
    let f_on_c1 = commit_file(&fx.clone, "followup.txt", "ok\n", "Follow up", 1_798_675_225)?;
    let buried_current_err =
        verify_minimal_dag_merge_topology(&mut runner, &fx.clone, "origin/main", &fx.x1, &f_on_c1)
            .err()
            .ok_or("buried target-base merge [X1, F1] below HEAD must be rejected")?;
    assert!(buried_current_err.contains("below HEAD"), "got: {buried_current_err}");
    drop(git(&fx.clone, &["checkout", "main"])?);

    // 2. Stacked target-base merge [X2, C1] (where C1 = [X1, F1]) is REJECTED,
    //    and buried stale base merge (`f_on_c1` wrapped on `X2`) is also REJECTED.
    let x2 = fx.advance_main("main2.txt", "m2\n", 1_798_675_230)?;
    let PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: stacked } =
        prepare_integration_candidate(
            &mut runner,
            &fx.clone,
            &PrepareCandidateRequest {
                target_sha: x2.clone(),
                target_label: "main".to_owned(),
                feature_head_sha: c1.clone(),
                head_branch: head_branch.clone(),
                task_id: task_id.clone(),
            },
        )?
    else {
        return Err("expected MergeCommitCreated for stacked [X2, C1]".to_owned());
    };
    let stacked_err =
        verify_minimal_dag_merge_topology(&mut runner, &fx.clone, "origin/main", &x2, &stacked)
            .err()
            .ok_or("stacked target-base merge [X2, [X1, F1]] must be rejected")?;
    assert!(stacked_err.contains("target-base merge"), "got: {stacked_err}");

    let PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: buried_stale } =
        prepare_integration_candidate(
            &mut runner,
            &fx.clone,
            &PrepareCandidateRequest {
                target_sha: x2.clone(),
                target_label: "main".to_owned(),
                feature_head_sha: f_on_c1,
                head_branch: head_branch.clone(),
                task_id,
            },
        )?
    else {
        return Err("expected MergeCommitCreated for [X2, f_on_c1]".to_owned());
    };
    let buried_err = verify_minimal_dag_merge_topology(
        &mut runner,
        &fx.clone,
        "origin/main",
        &x2,
        &buried_stale,
    )
    .err()
    .ok_or("buried stale target-base merge [X1, F1] under X2 must be rejected")?;
    assert!(buried_err.contains("target-base merge"), "got: {buried_err}");

    // 3. True target-base foxtrot merge [F1, X2] at HEAD and interior foxtrot [F1, X1] -> F2 are REJECTED.
    assert_foxtrot_rejections(&fx, &mut runner, &head_branch, &x2)?;

    // 4. dag-chart sibling join M = [F1, S1] and speculative merge-queue chaining [Q1, F2].
    assert_dag_chart_joins_and_queue_chaining(&fx, &mut runner, &head_branch, &x2)
}

fn assert_foxtrot_rejections(
    fx: &LocalRepoFixture,
    runner: &mut IsolatedGitRunner,
    head_branch: &GitBranchName,
    x2: &FullGitSha,
) -> Result<(), String> {
    let foxtrot_head_tree =
        git(&fx.clone, &["merge-tree", "--write-tree", fx.f1.as_str(), x2.as_str()])?;
    let foxtrot_head = FullGitSha::try_new(git_at(
        &fx.clone,
        &[
            "commit-tree",
            &foxtrot_head_tree,
            "-p",
            fx.f1.as_str(),
            "-p",
            x2.as_str(),
            "-m",
            "Merge main into dkubb/add/feature",
        ],
        1_798_675_240,
    )?)
    .map_err(|e| e.to_string())?;
    let foxtrot_err =
        verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", x2, &foxtrot_head)
            .err()
            .ok_or("target-base foxtrot HEAD [F1, X2] must be rejected")?;
    assert!(foxtrot_err.contains("target-base foxtrot"), "got: {foxtrot_err}");

    // Indirect foxtrot: B = child(X2), M = [F1, B] -> H. Fast-forward X2 -> H drops X2 from first-parent(main) -> REJECTED!
    drop(git(&fx.clone, &["checkout", "-b", "child-of-x2", x2.as_str()])?);
    let b_child = commit_file(&fx.clone, "b_child.txt", "b\n", "Child of X2", 1_798_675_242)?;
    drop(git(&fx.clone, &["checkout", "-b", "indirect-foxtrot", fx.f1.as_str()])?);
    drop(git_at(
        &fx.clone,
        &["merge", "--no-ff", "-m", "Merge child-of-x2 into F1", b_child.as_str()],
        1_798_675_245,
    )?);
    let indirect_head =
        commit_file(&fx.clone, "after_indirect.txt", "i\n", "After indirect", 1_798_675_248)?;
    let indirect_err =
        verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", x2, &indirect_head)
            .err()
            .ok_or("indirect foxtrot dropping old_base from first-parent(HEAD) must be rejected")?;
    assert!(indirect_err.contains("first-parent chain"), "got: {indirect_err}");

    drop(git(&fx.clone, &["checkout", "-b", "interior-foxtrot", fx.f1.as_str()])?);
    drop(git_at(
        &fx.clone,
        &["merge", "--no-ff", "-m", "Merge X1 into F1", fx.x1.as_str()],
        1_798_675_250,
    )?);
    let f_after_foxtrot = commit_file(&fx.clone, "after.txt", "a\n", "Add after", 1_798_675_260)?;
    let PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: wrapped_foxtrot } =
        prepare_integration_candidate(
            runner,
            &fx.clone,
            &PrepareCandidateRequest {
                target_sha: x2.clone(),
                target_label: "main".to_owned(),
                feature_head_sha: f_after_foxtrot,
                head_branch: head_branch.clone(),
                task_id: test_task_id()?,
            },
        )?
    else {
        return Err("expected MergeCommitCreated wrapping interior foxtrot".to_owned());
    };
    let interior_foxtrot_err =
        verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", x2, &wrapped_foxtrot)
            .err()
            .ok_or("interior target-base foxtrot must be rejected")?;
    assert!(
        interior_foxtrot_err.contains("target-base foxtrot merge"),
        "got: {interior_foxtrot_err}"
    );
    Ok(())
}

fn assert_dag_chart_joins_and_queue_chaining(
    fx: &LocalRepoFixture,
    runner: &mut IsolatedGitRunner,
    head_branch: &GitBranchName,
    x2: &FullGitSha,
) -> Result<(), String> {
    drop(git(&fx.clone, &["checkout", "-b", "sibling", fx.x0.as_str()])?);
    let s1 = commit_file(&fx.clone, "sibling.txt", "s1\n", "Add sibling", 1_798_675_270)?;
    drop(git(&fx.clone, &["checkout", "-b", "dag-join", fx.f1.as_str()])?);
    drop(git_at(
        &fx.clone,
        &["merge", "--no-ff", "-m", "Merge sibling into feature", s1.as_str()],
        1_798_675_280,
    )?);
    let m_join = rev_sha(&fx.clone, "HEAD")?;
    let PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: head_wrapping_join } =
        prepare_integration_candidate(
            runner,
            &fx.clone,
            &PrepareCandidateRequest {
                target_sha: x2.clone(),
                target_label: "main".to_owned(),
                feature_head_sha: m_join.clone(),
                head_branch: head_branch.clone(),
                task_id: test_task_id()?,
            },
        )?
    else {
        return Err("expected MergeCommitCreated for [X2, dag-join]".to_owned());
    };
    verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", x2, &head_wrapping_join)?;

    // Also test dag-chart join directly on top of X2 with a follow-up commit F2 (no HEAD merge needed).
    drop(git(&fx.clone, &["checkout", "-b", "sib-on-x2", x2.as_str()])?);
    let s2 = commit_file(&fx.clone, "sib2.txt", "s2\n", "Add sib2", 1_798_675_285)?;
    drop(git(&fx.clone, &["checkout", "-b", "feat-on-x2", x2.as_str()])?);
    drop(commit_file(&fx.clone, "feat2.txt", "f2\n", "Add feat2", 1_798_675_290)?);
    drop(git_at(
        &fx.clone,
        &["merge", "--no-ff", "-m", "Join sib-on-x2", s2.as_str()],
        1_798_675_295,
    )?);
    let feat_after_join = commit_file(&fx.clone, "use_sib.txt", "u\n", "Use sib2", 1_798_675_300)?;
    verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", x2, &feat_after_join)?;

    // 5. Speculative merge-queue chaining [Q1, F2]: blocked while origin/main == X2, accepted once origin/main == Q1!
    drop(git(&fx.clone, &["checkout", "-b", "pr2", fx.x0.as_str()])?);
    let f2 = commit_file(&fx.clone, "pr2.txt", "pr2\n", "Add pr2", 1_798_675_310)?;
    let q1 = head_wrapping_join; // Q1 = [X2, dag-join]
    let PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: q2 } =
        prepare_integration_candidate(
            runner,
            &fx.clone,
            &PrepareCandidateRequest {
                target_sha: q1.clone(),
                target_label: "queue/pr1".to_owned(),
                feature_head_sha: f2,
                head_branch: GitBranchName::try_new("dkubb/add/pr2".to_owned())
                    .map_err(|e| e.to_string())?,
                task_id: test_task_id()?,
            },
        )?
    else {
        return Err("expected MergeCommitCreated for queue [Q1, F2]".to_owned());
    };
    assert!(
        verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", x2, &q2).is_err(),
        "queue merge [Q1, F2] must be blocked while origin/main is still X2"
    );
    // A follow-up commit on top of chained queue merge Q2 = [Q1, F2] MUST STILL be rejected while origin/main == X2!
    drop(git(&fx.clone, &["checkout", "-b", "queued-followup", q2.as_str()])?);
    let q2_child = commit_file(&fx.clone, "q2_child.txt", "qc\n", "Child of Q2", 1_798_675_315)?;
    let q2_child_err = verify_minimal_dag_merge_topology(
        runner,
        &fx.clone,
        "origin/main",
        x2,
        &q2_child,
    )
    .err()
    .ok_or("follow-up commit on top of chained queue Q2=[Q1,F2] must be rejected while main==X2")?;
    assert!(q2_child_err.contains("target-base merge"), "got: {q2_child_err}");
    verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", &q1, &q2)?;

    assert_octopus_off_spine_and_shallow_rejections(
        fx,
        runner,
        head_branch,
        x2,
        &q1,
        &s1,
        &s2,
        &m_join,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "test helper sharing fixture SHAs across topology rejection checks"
)]
fn assert_octopus_off_spine_and_shallow_rejections(
    fx: &LocalRepoFixture,
    runner: &mut IsolatedGitRunner,
    head_branch: &GitBranchName,
    x2: &FullGitSha,
    q1: &FullGitSha,
    s1: &FullGitSha,
    s2: &FullGitSha,
    m_join: &FullGitSha,
) -> Result<(), String> {
    // 6. 3-parent octopus HEAD [X2, F1, S1] AND octopus below HEAD [X2, F1, S1] -> H MUST be rejected,
    //    and off-spine [X2, F1] buried under a sibling join J = [S2, [X2, F1]] -> H MUST be rejected!
    let octopus_tree = git(&fx.clone, &["rev-parse", &format!("{q1}^{{tree}}")])?;
    let octopus_head = FullGitSha::try_new(git_at(
        &fx.clone,
        &[
            "commit-tree",
            &octopus_tree,
            "-p",
            x2.as_str(),
            "-p",
            fx.f1.as_str(),
            "-p",
            s1.as_str(),
            "-m",
            "Octopus merge",
        ],
        1_798_675_320,
    )?)
    .map_err(|e| e.to_string())?;
    let octo_err =
        verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", x2, &octopus_head)
            .err()
            .ok_or("3-parent octopus HEAD [X2, F1, S1] must be rejected")?;
    assert!(octo_err.contains("has 3 parents"), "got: {octo_err}");

    drop(git(&fx.clone, &["checkout", "-b", "after-octopus", octopus_head.as_str()])?);
    let after_octopus =
        commit_file(&fx.clone, "after_octo.txt", "o\n", "After octopus", 1_798_675_325)?;
    let octo_below_err =
        verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", x2, &after_octopus)
            .err()
            .ok_or("3-parent target-base octopus below HEAD must be rejected")?;
    assert!(octo_below_err.contains("target-base merge"), "got: {octo_below_err}");

    assert_interior_three_parent_join_permitted(fx, runner, x2, s1, m_join)?;

    let PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: x2_f1 } =
        prepare_integration_candidate(
            runner,
            &fx.clone,
            &PrepareCandidateRequest {
                target_sha: x2.clone(),
                target_label: "main".to_owned(),
                feature_head_sha: fx.f1.clone(),
                head_branch: head_branch.clone(),
                task_id: test_task_id()?,
            },
        )?
    else {
        return Err("expected MergeCommitCreated for [X2, F1]".to_owned());
    };
    drop(git(&fx.clone, &["checkout", "-b", "off-spine-join", s2.as_str()])?);
    drop(git_at(
        &fx.clone,
        &["merge", "--no-ff", "-m", "Join off-spine [X2, F1]", x2_f1.as_str()],
        1_798_675_328,
    )?);
    let off_spine_head =
        commit_file(&fx.clone, "off_spine.txt", "os\n", "After off-spine", 1_798_675_329)?;
    let off_spine_err =
        verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", x2, &off_spine_head)
            .err()
            .ok_or("off-spine [X2, F1] below HEAD must be rejected")?;
    assert!(off_spine_err.contains("target-base merge"), "got: {off_spine_err}");

    // 7. If a joined prerequisite S1 already landed on main by fast-forward (so main == S1),
    //    fast-forwarding main to J = [F1, S1] would drop S1 from main's first-parent line -> REJECTED.
    let ff_prereq_err =
        verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", s1, m_join)
            .err()
            .ok_or("prerequisite join J=[F1,S1] after S1 fast-forwarded main must be rejected")?;
    assert!(ff_prereq_err.contains("replay the feature commits"), "got: {ff_prereq_err}");

    // 8. Shallow repository MUST be rejected before verifying topology/ancestors!
    let shallow_dir = fx.root.path().join("shallow-clone");
    let file_url = format!("file://{}", fx.bare.display());
    drop(git(&fx.clone, &["clone", "--depth=1", &file_url, &shallow_dir.to_string_lossy()])?);
    let shallow_err =
        verify_minimal_dag_merge_topology(runner, &shallow_dir, "origin/main", &fx.x1, q1)
            .err()
            .ok_or("shallow repository must be rejected")?;
    assert!(shallow_err.contains("shallow clone"), "got: {shallow_err}");
    Ok(())
}

fn assert_interior_three_parent_join_permitted(
    fx: &LocalRepoFixture,
    runner: &mut IsolatedGitRunner,
    x2: &FullGitSha,
    s1: &FullGitSha,
    m_join: &FullGitSha,
) -> Result<(), String> {
    drop(git(&fx.clone, &["checkout", "-b", "sibling-three", fx.x0.as_str()])?);
    let s3 = commit_file(&fx.clone, "sib3.txt", "s3\n", "Add sibling 3", 1_798_675_325)?;
    let join3_tree = git(&fx.clone, &["rev-parse", &format!("{m_join}^{{tree}}")])?;
    let join3 = FullGitSha::try_new(git_at(
        &fx.clone,
        &[
            "commit-tree",
            &join3_tree,
            "-p",
            fx.f1.as_str(),
            "-p",
            s1.as_str(),
            "-p",
            s3.as_str(),
            "-m",
            "Join F1, S1, and S3",
        ],
        1_798_675_326,
    )?)
    .map_err(|e| e.to_string())?;
    let head_over_join3 = FullGitSha::try_new(git_at(
        &fx.clone,
        &[
            "commit-tree",
            &join3_tree,
            "-p",
            x2.as_str(),
            "-p",
            join3.as_str(),
            "-m",
            "Merge join3 onto main",
        ],
        1_798_675_327,
    )?)
    .map_err(|e| e.to_string())?;
    assert_eq!(
        verify_minimal_dag_merge_topology(runner, &fx.clone, "origin/main", x2, &head_over_join3)?,
        Some(join3)
    );
    Ok(())
}

#[test]
fn real_git_post_merge_cleanup_reports_merged_branch_worktree_and_target_bytes()
-> Result<(), String> {
    let fx = LocalRepoFixture::new("cleanup")?;
    let mut runner = IsolatedGitRunner;
    let base_branch = GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?;
    let head_branch =
        GitBranchName::try_new("dkubb/add/feature".to_owned()).map_err(|e| e.to_string())?;

    // Create a clean linked worktree on `dkubb/add/feature` with real `target/` and `xtask/target/` files.
    let wt_path = fx.root.path().join("wt-feature");
    drop(git(&fx.clone, &["worktree", "add", &wt_path.to_string_lossy(), "dkubb/add/feature"])?);
    fs::create_dir_all(wt_path.join("target/debug")).map_err(|e| e.to_string())?;
    fs::create_dir_all(wt_path.join("xtask/target/debug")).map_err(|e| e.to_string())?;
    fs::write(wt_path.join("target/debug/a.bin"), vec![b'x'; 2048]).map_err(|e| e.to_string())?;
    fs::write(wt_path.join("xtask/target/debug/b.bin"), vec![b'y'; 1024])
        .map_err(|e| e.to_string())?;
    // Ignore `target/` and `xtask/target/` just like a real Rust repo so worktree status is clean.
    fs::write(wt_path.join(".git/info/exclude"), "").ok();
    drop(git(&wt_path, &["config", "core.excludesFile", ""])?);
    let git_common = git(&wt_path, &["rev-parse", "--git-common-dir"])?;
    fs::write(Path::new(&git_common).join("info/exclude"), "target/\nxtask/target/\n")
        .map_err(|e| e.to_string())?;

    // Create a second clean detached linked worktree at `c1` (matches by detached HEAD SHA).
    let PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: c1 } =
        prepare_integration_candidate(
            &mut runner,
            &fx.clone,
            &PrepareCandidateRequest {
                target_sha: fx.x1.clone(),
                target_label: "main".to_owned(),
                feature_head_sha: fx.f1.clone(),
                head_branch: head_branch.clone(),
                task_id: test_task_id()?,
            },
        )?
    else {
        return Err("expected MergeCommitCreated".to_owned());
    };
    let detached_wt = fx.root.path().join("wt-detached");
    drop(git(
        &fx.clone,
        &["worktree", "add", "--detach", &detached_wt.to_string_lossy(), c1.as_str()],
    )?);
    fs::create_dir_all(detached_wt.join("target")).map_err(|e| e.to_string())?;
    fs::write(detached_wt.join("target/c.bin"), vec![b'z'; 512]).map_err(|e| e.to_string())?;

    // Create an unrelated branch worktree sitting at `c1` — MUST NOT be reported as removable!
    let unrelated_wt = fx.root.path().join("wt-unrelated");
    drop(git(
        &fx.clone,
        &["worktree", "add", "-b", "other-work", &unrelated_wt.to_string_lossy(), c1.as_str()],
    )?);

    // Notice `dkubb/add/feature` points to `f1`, which is an ancestor of `c1` (not equal to `c1`),
    // exercising the `is_git_ancestor` branch as well as `wt-detached` matching by `new_head_sha`.
    let report =
        inspect_post_merge_cleanup(&mut runner, &fx.clone, &base_branch, &head_branch, false, &c1);
    assert_eq!(report.removable_branch, Some(head_branch.clone()));
    assert_eq!(report.removable_worktrees.len(), 2);
    let total_bytes: u64 = report.removable_worktrees.iter().map(|w| w.target_bytes).sum();
    assert_eq!(total_bytes, 2048 + 1024 + 512);

    // Fork PR (`is_cross_repository = true`): NEVER report local branch matching fork's head name!
    let fork_report =
        inspect_post_merge_cleanup(&mut runner, &fx.clone, &base_branch, &head_branch, true, &c1);
    assert_eq!(fork_report.removable_branch, None);
    assert_eq!(fork_report.removable_worktrees.len(), 1); // only wt-detached at exact c1

    // If invoked from inside `wt-detached` itself (repo_root == wt-detached), never suggest removing self!
    let from_detached = inspect_post_merge_cleanup(
        &mut runner,
        &detached_wt,
        &base_branch,
        &head_branch,
        false,
        &c1,
    );
    assert_eq!(from_detached.removable_worktrees.len(), 1);

    // Make `wt-feature` dirty with an untracked file even when `status.showUntrackedFiles=no` -> MUST NOT be reported!
    drop(git(&wt_path, &["config", "status.showUntrackedFiles", "no"])?);
    fs::write(wt_path.join("untracked.txt"), "wip\n").map_err(|e| e.to_string())?;
    let dirty_report =
        inspect_post_merge_cleanup(&mut runner, &fx.clone, &base_branch, &head_branch, false, &c1);
    assert_eq!(dirty_report.removable_worktrees.len(), 1);
    fs::remove_file(wt_path.join("untracked.txt")).map_err(|e| e.to_string())?;

    // Advance `dkubb/add/feature` in `wt-feature` to a NEW unmerged commit -> NEITHER branch NOR worktree removable!
    drop(commit_file(&wt_path, "unmerged.txt", "new\n", "Add unmerged work", 1_798_675_350)?);
    let unmerged_report =
        inspect_post_merge_cleanup(&mut runner, &fx.clone, &base_branch, &head_branch, false, &c1);
    assert_eq!(unmerged_report.removable_branch, None);
    assert_eq!(unmerged_report.removable_worktrees.len(), 1); // only wt-detached remains!
    Ok(())
}

#[test]
fn real_git_prepare_integration_candidate_handles_fast_forward_and_conflicts() -> Result<(), String>
{
    let fx = LocalRepoFixture::new("prepare")?;
    let mut runner = IsolatedGitRunner;
    let head_branch =
        GitBranchName::try_new("dkubb/add/feature".to_owned()).map_err(|e| e.to_string())?;

    let task_id = test_task_id()?;
    // 0. Unknown task ID not listed in `plan.yaml` is rejected BEFORE running `git commit-tree`!
    let unknown_task =
        TaskId::try_new("T-DELIBERATELY-UNKNOWN-TASK".to_owned()).map_err(|e| e.to_string())?;
    let unknown_err = prepare_integration_candidate(
        &mut runner,
        &fx.clone,
        &PrepareCandidateRequest {
            target_sha: fx.x1.clone(),
            target_label: "main".to_owned(),
            feature_head_sha: fx.f1.clone(),
            head_branch: head_branch.clone(),
            task_id: unknown_task,
        },
    )
    .err()
    .ok_or("unknown task ID must be rejected against plan.yaml")?;
    assert!(unknown_err.contains("T-DELIBERATELY-UNKNOWN-TASK"), "got: {unknown_err}");

    // 1. When F already contains X, no merge commit is created and F is returned directly,
    //    even if the unused merge subject (`head_branch` + `target_label`) would exceed 72 bytes!
    let long_branch = GitBranchName::try_new("dkubb/add/phoenix-audit-followup-tasks".to_owned())
        .map_err(|e| e.to_string())?;
    let ff = prepare_integration_candidate(
        &mut runner,
        &fx.clone,
        &PrepareCandidateRequest {
            target_sha: fx.x0.clone(),
            target_label: "dkubb/change/sdlc-v13-reverse-spec-completeness".to_owned(),
            feature_head_sha: fx.f1.clone(),
            head_branch: long_branch,
            task_id: task_id.clone(),
        },
    )?;
    assert_eq!(
        ff,
        PrepareCandidateOutcome::FeatureAlreadyContainsTarget { candidate_sha: fx.f1.clone() }
    );

    // 1b. When X already contains F (e.g. already merged), no redundant merge is created.
    let PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: landed } =
        prepare_integration_candidate(
            &mut runner,
            &fx.clone,
            &PrepareCandidateRequest {
                target_sha: fx.x1.clone(),
                target_label: "main".to_owned(),
                feature_head_sha: fx.f1.clone(),
                head_branch: head_branch.clone(),
                task_id: task_id.clone(),
            },
        )?
    else {
        return Err("expected MergeCommitCreated".to_owned());
    };
    let already = prepare_integration_candidate(
        &mut runner,
        &fx.clone,
        &PrepareCandidateRequest {
            target_sha: landed.clone(),
            target_label: "main".to_owned(),
            feature_head_sha: fx.f1.clone(),
            head_branch: head_branch.clone(),
            task_id: task_id.clone(),
        },
    )?;
    assert_eq!(
        already,
        PrepareCandidateOutcome::TargetAlreadyContainsFeature { target_sha: landed }
    );

    // 2. When X and F conflict on two files, stops naming both conflicting files without touching checkout.
    drop(git(&fx.clone, &["checkout", "main"])?);
    fs::write(fx.clone.join("conflict_a.txt"), "main-a\n").map_err(|e| e.to_string())?;
    fs::write(fx.clone.join("conflict_b.txt"), "main-b\n").map_err(|e| e.to_string())?;
    drop(git_at(&fx.clone, &["add", "conflict_a.txt", "conflict_b.txt"], 1_798_675_400)?);
    drop(git_at(&fx.clone, &["commit", "-m", "Add main conflicts"], 1_798_675_400)?);
    let x_conflict = rev_sha(&fx.clone, "HEAD")?;

    drop(git(&fx.clone, &["checkout", "dkubb/add/feature"])?);
    fs::write(fx.clone.join("conflict_a.txt"), "feat-a\n").map_err(|e| e.to_string())?;
    fs::write(fx.clone.join("conflict_b.txt"), "feat-b\n").map_err(|e| e.to_string())?;
    drop(git_at(&fx.clone, &["add", "conflict_a.txt", "conflict_b.txt"], 1_798_675_410)?);
    drop(git_at(&fx.clone, &["commit", "-m", "Add feat conflicts"], 1_798_675_410)?);
    let f_conflict = rev_sha(&fx.clone, "HEAD")?;

    let conflict = prepare_integration_candidate(
        &mut runner,
        &fx.clone,
        &PrepareCandidateRequest {
            target_sha: x_conflict,
            target_label: "main".to_owned(),
            feature_head_sha: f_conflict,
            head_branch,
            task_id,
        },
    )?;
    assert_eq!(
        conflict,
        PrepareCandidateOutcome::Conflict {
            conflicting_files: vec!["conflict_a.txt".to_owned(), "conflict_b.txt".to_owned()],
        }
    );
    assert_eq!(git(&fx.clone, &["status", "--porcelain"])?, "");
    Ok(())
}

#[test]
fn real_git_prepare_validates_candidate_tree_manifest_and_cli_rejects_stacked_merge()
-> Result<(), String> {
    let mut runner = IsolatedGitRunner;
    let fx_tree = LocalRepoFixture::new("prepare-tree-manifest")?;
    let head_br =
        GitBranchName::try_new("dkubb/add/feature".to_owned()).map_err(|e| e.to_string())?;
    let valid_task = TaskId::try_new("T-HARDEN-GIT-GATES-AND-WORKTREE-GC".to_owned())
        .map_err(|e| e.to_string())?;

    // 1. Caller's dirty `plan.yaml` containing `T-CHECKOUT-ONLY` (absent from X1 and F1 trees)
    //    must be rejected; archived task in F1's `docs/plan-archive.yaml` must be accepted.
    fs::write(
        fx_tree.clone.join("plan.yaml"),
        "tasks:\n- id: T-HARDEN-GIT-GATES-AND-WORKTREE-GC\n- id: T-CHECKOUT-ONLY\n",
    )
    .map_err(|e| e.to_string())?;
    let checkout_only = TaskId::try_new("T-CHECKOUT-ONLY".to_owned()).map_err(|e| e.to_string())?;
    let err = prepare_integration_candidate(
        &mut runner,
        &fx_tree.clone,
        &PrepareCandidateRequest {
            target_sha: fx_tree.x1.clone(),
            target_label: "main".to_owned(),
            feature_head_sha: fx_tree.f1.clone(),
            head_branch: head_br.clone(),
            task_id: checkout_only,
        },
    )
    .err()
    .ok_or("checkout-only task absent from candidate tree must be rejected")?;
    assert!(err.contains("T-CHECKOUT-ONLY"), "got: {err}");

    drop(git(&fx_tree.clone, &["checkout", "--", "plan.yaml"])?);
    drop(git(&fx_tree.clone, &["checkout", "dkubb/add/feature"])?);
    fs::create_dir_all(fx_tree.clone.join("docs")).map_err(|e| e.to_string())?;
    let f_arch = commit_file(
        &fx_tree.clone,
        "docs/plan-archive.yaml",
        "tasks:\n- id: T-ARCHIVED-IN-TREE\n",
        "Add archive manifest",
        1_798_676_320,
    )?;
    let arch_id = TaskId::try_new("T-ARCHIVED-IN-TREE".to_owned()).map_err(|e| e.to_string())?;
    let arch_out = prepare_integration_candidate(
        &mut runner,
        &fx_tree.clone,
        &PrepareCandidateRequest {
            target_sha: fx_tree.x1.clone(),
            target_label: "main".to_owned(),
            feature_head_sha: f_arch,
            head_branch: head_br.clone(),
            task_id: arch_id,
        },
    )?;
    assert!(matches!(arch_out, PrepareCandidateOutcome::MergeCommitCreated { .. }));

    // 2. `--prepare` CLI mode rejects stacked `[X2, C1]` merge where `C1 = [X1, F1]`.
    let PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: c1 } =
        prepare_integration_candidate(
            &mut runner,
            &fx_tree.clone,
            &PrepareCandidateRequest {
                target_sha: fx_tree.x1,
                target_label: "main".to_owned(),
                feature_head_sha: fx_tree.f1,
                head_branch: head_br,
                task_id: valid_task,
            },
        )?
    else {
        return Err("expected C1".to_owned());
    };
    drop(git(&fx_tree.clone, &["checkout", "main"])?);
    let x2 = commit_file(&fx_tree.clone, "prep_x2.txt", "x2\n", "Advance main", 1_798_676_330)?;
    let cli_args: Vec<String> = [
        "--prepare",
        x2.as_str(),
        c1.as_str(),
        "dkubb/add/feature",
        "--task",
        "T-HARDEN-GIT-GATES-AND-WORKTREE-GC",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();
    let prep_err = super::super::run_and_print(&fx_tree.clone, &cli_args, &mut runner)
        .err()
        .ok_or("`--prepare` CLI must reject stacked [X2, C1] merge")?;
    assert!(prep_err.contains("target-base merge"), "got: {prep_err}");
    Ok(())
}

#[test]
fn reads_canonical_line_heads_and_trials_real_merges_without_writing_repo_objects()
-> Result<(), String> {
    use crate::merge_line::{BuildState, LineObservation, LineParent, LinePull, LineStep};
    use crate::merge_pr::{read_line_head, trial_line_steps};

    let root = TempDir::new("show-line")?;
    let repo = root.path();
    drop(git(repo, &["init", "-b", "main"])?);
    let base = commit_file(repo, "common", "root\n", "Initial", 1_798_675_200)?;
    let first = commit_file(repo, "first", "first\n", "First branch", 1_798_675_201)?;
    drop(git(repo, &["checkout", "--detach", base.as_str()])?);
    let feature = commit_file(repo, "feature", "feature\n", "Feature branch", 1_798_675_202)?;
    drop(git(repo, &["checkout", "--detach", base.as_str()])?);
    let conflicting = commit_file(repo, "first", "other\n", "Other first", 1_798_675_203)?;
    let tree = git(repo, &["rev-parse", "main^{tree}"])?;
    let make_merge = |second: &FullGitSha, message: &str| -> Result<FullGitSha, String> {
        let sha = git(
            repo,
            &["commit-tree", &tree, "-p", first.as_str(), "-p", second.as_str(), "-m", message],
        )?;
        FullGitSha::try_new(sha).map_err(|err| err.to_string())
    };
    let branch = GitBranchName::try_new("main".to_owned()).map_err(|err| err.to_string())?;
    let mut runner = IsolatedGitRunner;
    for (second, message, recognized, place) in [
        (
            &feature,
            "Merge feature onto main\n\nQueue-Place: 07\nTask: T-APP\nTask: T-OTHER",
            true,
            Some(7),
        ),
        (&feature, "Merge feature onto main\n\nTask: T-APP", true, None),
        (&feature, "Merge feature onto other\n\nQueue-Place: 7\nTask: T-APP", false, None),
        (&feature, "Merge feature onto main\n\nQueue-Place: +7\nTask: T-APP", false, None),
        (&feature, "Merge feature onto main\n\nQueue-Place: 0\nTask: T-APP", false, None),
        (
            &feature,
            "Merge feature onto main\n\nQueue-Place: 7\nQueue-Place:\nTask: T-APP",
            false,
            None,
        ),
        (&feature, "Merge feature onto main\n\nQueue-Place: 7\nTask: invalid task", false, None),
        (&feature, "Merge feature onto main\n\nQueue-Place: 7\nTask: T-APP\nTask:", false, None),
        (&base, "Merge feature onto main\n\nQueue-Place: 7\nTask: T-APP", false, None),
    ] {
        let head = make_merge(second, message)?;
        let (observed, queued) =
            read_line_head(&mut runner, repo, head.clone(), "feature", &branch, &base)?;
        assert_eq!(&observed, if recognized { second } else { &head }, "{message}");
        assert_eq!(queued.as_ref().map(|entry| entry.place.as_u32()), place);
    }

    let unrelated =
        FullGitSha::try_new(git(repo, &["commit-tree", &tree, "-m", "Unrelated root"])?)
            .map_err(|err| err.to_string())?;
    let before = git(repo, &["cat-file", "--batch-all-objects", "--batch-check"])?;
    let before_counts = git(repo, &["count-objects", "-v"])?;
    let numbers = [1, 2, 3, 4].map(crate::domain::PullRequestNumber::from_u32);
    let [Some(one), Some(two), Some(disconnected), Some(conflict)] = numbers else {
        return Err("invalid PR numbers".into());
    };
    let pulls = [(one, first), (two, feature), (disconnected, unrelated), (conflict, conflicting)]
        .map(|(number, feature_head)| LinePull {
            number,
            feature_head,
            feature_build: BuildState::Passed,
            ready: true,
            queued: None,
        });
    let steps = trial_line_steps(
        &mut runner,
        repo,
        &LineObservation { base, pulls: pulls.into() },
        repo,
        Path::new("/dev/urandom"),
    )?;
    assert_eq!(
        steps,
        [
            LineStep::Join { pull: one, on: LineParent::Base },
            LineStep::Join { pull: two, on: LineParent::After(one) },
            LineStep::Blocked { pull: disconnected },
            LineStep::Blocked { pull: conflict },
        ]
    );
    assert_eq!(git(repo, &["cat-file", "--batch-all-objects", "--batch-check"])?, before);
    assert_eq!(git(repo, &["count-objects", "-v"])?, before_counts);
    Ok(())
}
