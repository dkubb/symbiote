use std::time::Duration;

use super::{
    BASE_CHECK_RUNS_API, BASE_SHA, BASE_STATUS_API, CommandOutput, CommandRunner,
    EMPTY_REVIEW_THREADS_JSON, GH_REVIEW_THREADS_PR12, HEAD_SHA, MockRunner, OTHER_SHA,
    PASSING_CHECK_RUNS_JSON, PASSING_STATUS_JSON, Path, RANGE_BASE_HEAD, merge_ff_prefix, ok_out,
    run_with_runner, s, valid_pr_json,
};

struct MovingHead {
    script: MockRunner,
    head: &'static str,
    pushed: bool,
}

impl CommandRunner for MovingHead {
    fn run(&mut self, program: &str, args: &[&str], cwd: &Path) -> Result<CommandOutput, String> {
        match (program, args) {
            ("gh", ["api", "--paginate", "--hostname", "github.com", BASE_STATUS_API]) => {
                self.head = OTHER_SHA;
            }
            (
                "git",
                [
                    "ls-remote",
                    remote,
                    "refs/heads/main",
                    "refs/pull/12/head",
                    "refs/heads/dkubb/add/feature",
                ],
            ) if remote.starts_with("__symbiote_verified_") => {
                return Ok(ok_out(&format!(
                    "{BASE_SHA}\trefs/heads/main\n{}\trefs/pull/12/head\n{}\trefs/heads/dkubb/add/feature\n",
                    self.head, self.head
                )));
            }
            ("git", args) if args.contains(&"push") => self.pushed = true,
            _ => {}
        }
        self.script.run(program, args, cwd)
    }

    fn run_with_timeout(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        _timeout: Duration,
    ) -> Result<CommandOutput, String> {
        self.run(program, args, cwd)
    }

    fn run_with_env(
        &mut self,
        program: &str,
        args: &[&str],
        cwd: &Path,
        _envs: &[(&str, &str)],
    ) -> Result<CommandOutput, String> {
        self.run(program, args, cwd)
    }
}

#[test]
fn refuses_to_push_a_head_replaced_during_ancestor_checks() -> Result<(), String> {
    let pr = valid_pr_json(12, "main", "dkubb/add/feature", HEAD_SHA, "");
    let view = ["pr", "view", "12", "--json", super::super::PR_VIEW_JSON_FIELDS];
    let mut steps = merge_ff_prefix(&pr, &view);
    let tail: Vec<super::MockStep<'_>> = vec![
        (
            "git",
            &["--no-replace-objects", "rev-list", "--merges", "--parents", RANGE_BASE_HEAD],
            ok_out(""),
        ),
        ("git", &["--no-replace-objects", "rev-list", RANGE_BASE_HEAD], ok_out(HEAD_SHA)),
        (
            "gh",
            &["api", "--paginate", "--hostname", "github.com", BASE_CHECK_RUNS_API],
            ok_out(PASSING_CHECK_RUNS_JSON),
        ),
        (
            "gh",
            &["api", "--paginate", "--hostname", "github.com", BASE_STATUS_API],
            ok_out(PASSING_STATUS_JSON),
        ),
        ("gh", &view, ok_out(&pr)),
        ("gh", GH_REVIEW_THREADS_PR12, ok_out(EMPTY_REVIEW_THREADS_JSON)),
    ];
    steps.extend(tail);
    let mut runner = MovingHead { script: MockRunner::new(steps), head: HEAD_SHA, pushed: false };
    let err = run_with_runner(Path::new("."), &s(&["12"]), &mut runner)
        .err()
        .ok_or("replaced PR head must be rejected before push")?;
    runner.script.assert_drained();
    assert_eq!(runner.head, OTHER_SHA);
    assert!(!runner.pushed, "pushed the old PR head after the contributor replaced it");
    assert!(err.contains("PR #12 has a new head"), "unexpected error: {err}");
    assert!(err.contains(OTHER_SHA), "unexpected error: {err}");
    assert!(err.contains(HEAD_SHA), "unexpected error: {err}");
    assert!(
        err.contains(
            "When its checks pass, run `cargo xtask pr merge 12 --base main --remote origin` again."
        ),
        "unexpected error: {err}"
    );
    Ok(())
}

/// Runs a merge that passes each check, and returns the arguments of its `git push`.
fn arguments_of_push() -> Vec<String> {
    struct RecordPush(MovingHead, Vec<String>);

    impl CommandRunner for RecordPush {
        fn run(
            &mut self,
            program: &str,
            args: &[&str],
            cwd: &Path,
        ) -> Result<CommandOutput, String> {
            if program == "git" && args.contains(&"push") {
                self.1 = args.iter().map(|&arg| arg.to_owned()).collect();
                return Err("recorded".to_owned());
            }
            let output = self.0.run(program, args, cwd);
            self.0.head = HEAD_SHA;
            output
        }

        fn run_with_timeout(
            &mut self,
            program: &str,
            args: &[&str],
            cwd: &Path,
            _timeout: Duration,
        ) -> Result<CommandOutput, String> {
            self.run(program, args, cwd)
        }

        fn run_with_env(
            &mut self,
            program: &str,
            args: &[&str],
            cwd: &Path,
            _envs: &[(&str, &str)],
        ) -> Result<CommandOutput, String> {
            self.run(program, args, cwd)
        }
    }

    let pr = valid_pr_json(12, "main", "dkubb/add/feature", HEAD_SHA, "");
    let view = ["pr", "view", "12", "--json", super::super::PR_VIEW_JSON_FIELDS];
    let mut steps = merge_ff_prefix(&pr, &view);
    steps.push((
        "git",
        &["--no-replace-objects", "rev-list", "--merges", "--parents", RANGE_BASE_HEAD],
        ok_out(""),
    ));
    steps.push(("git", &["--no-replace-objects", "rev-list", RANGE_BASE_HEAD], ok_out(HEAD_SHA)));
    steps.push((
        "gh",
        &["api", "--paginate", "--hostname", "github.com", BASE_CHECK_RUNS_API],
        ok_out(PASSING_CHECK_RUNS_JSON),
    ));
    steps.push((
        "gh",
        &["api", "--paginate", "--hostname", "github.com", BASE_STATUS_API],
        ok_out(PASSING_STATUS_JSON),
    ));
    steps.push(("gh", &view, ok_out(&pr)));
    steps.push(("gh", GH_REVIEW_THREADS_PR12, ok_out(EMPTY_REVIEW_THREADS_JSON)));
    let script = MovingHead { script: MockRunner::new(steps), head: HEAD_SHA, pushed: false };
    let mut runner = RecordPush(script, Vec::new());
    drop(run_with_runner(Path::new("."), &s(&["12"]), &mut runner));
    runner.1
}

/// The push binds both the verified base commit and (for same-repository PRs)
/// the verified PR branch commit atomically using `--force-with-lease` and
/// `<SHA>^{commit}` source refspecs.
#[test]
fn the_push_names_the_base_that_was_checked() {
    let push = arguments_of_push();
    assert!(!push.is_empty(), "setup: no push");
    assert!(push.iter().any(|arg| arg == "--porcelain"), "expected --porcelain in {push:?}");
    assert!(push.iter().any(|arg| arg == "--atomic"), "expected --atomic in {push:?}");
    assert!(
        push.iter().any(|arg| arg == "--no-follow-tags"),
        "expected --no-follow-tags in {push:?}"
    );
    let base_lease = format!("--force-with-lease=refs/heads/main:{BASE_SHA}");
    let head_lease = format!("--force-with-lease=refs/heads/dkubb/add/feature:{HEAD_SHA}");
    let base_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/main");
    let head_refspec = format!("{HEAD_SHA}^{{commit}}:refs/heads/dkubb/add/feature");
    assert!(
        push.contains(&base_lease),
        "the push does not name the base that was checked: {push:?}"
    );
    assert!(
        push.contains(&head_lease),
        "the push does not name the PR branch that was checked: {push:?}"
    );
    assert!(push.contains(&base_refspec), "expected peel-to-commit base refspec: {push:?}");
    assert!(push.contains(&head_refspec), "expected peel-to-commit PR branch refspec: {push:?}");
    assert!(
        push.iter().any(|arg| arg.starts_with("__symbiote_verified_")),
        "expected bound verified remote alias in {push:?}"
    );
}

mod real_git_cases {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::super::super::pre_push_gate::verify_remote_refs_before_push;
    use super::super::super::{
        ZeroUnresolvedReviewThreads, fetch_verified_ref_sha, verify_zero_unresolved_review_threads,
    };
    use crate::domain::RepoSlug;

    struct SingleResponseRunner(Option<String>);

    impl CommandRunner for SingleResponseRunner {
        fn run(
            &mut self,
            _program: &str,
            _args: &[&str],
            _cwd: &Path,
        ) -> Result<CommandOutput, String> {
            let stdout = self.0.take().ok_or_else(|| "unexpected extra command".to_owned())?;
            Ok(CommandOutput { status_code: Some(0), stdout, stderr: String::new() })
        }

        fn run_with_timeout(
            &mut self,
            p: &str,
            a: &[&str],
            c: &Path,
            _: Duration,
        ) -> Result<CommandOutput, String> {
            self.run(p, a, c)
        }

        fn run_with_env(
            &mut self,
            p: &str,
            a: &[&str],
            c: &Path,
            _: &[(&str, &str)],
        ) -> Result<CommandOutput, String> {
            self.run(p, a, c)
        }
    }

    fn test_repo_slug() -> Result<RepoSlug, String> {
        RepoSlug::try_new("dkubb/symbiote".to_owned()).map_err(|e| e.to_string())
    }

    fn zero_threads_witness_for(
        slug: &RepoSlug,
        pr: PullRequestNumber,
    ) -> Result<ZeroUnresolvedReviewThreads, String> {
        let mut runner = SingleResponseRunner(Some(
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":0,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}"#.to_owned(),
        ));
        verify_zero_unresolved_review_threads(&mut runner, Path::new("."), slug, pr)
    }

    fn zero_threads_witness(pr: PullRequestNumber) -> Result<ZeroUnresolvedReviewThreads, String> {
        let slug = test_repo_slug()?;
        zero_threads_witness_for(&slug, pr)
    }
    use super::super::super::{SystemCommandRunner, verify_fast_forward_ancestry};
    use super::super::{CommandOutput, CommandRunner, verify_remote_matches_gh_repo};
    use crate::domain::{FullGitSha, GateKind, GitBranchName, GitRemoteName, PullRequestNumber};
    use crate::runner::NullStdinCommand;

    /// Real subprocess runner isolated from the developer's global and system
    /// Git configuration (`push.gpgSign`, `url.*.pushInsteadOf`, etc.).
    struct IsolatedGitRunner;

    impl CommandRunner for IsolatedGitRunner {
        fn run(
            &mut self,
            program: &str,
            args: &[&str],
            cwd: &Path,
        ) -> Result<CommandOutput, String> {
            self.run_with_timeout(program, args, cwd, GateKind::LocalHelper.timeout().as_duration())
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
                .env("GIT_GRAFT_FILE", "/dev/null");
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

    static NEXT_DIR_ID: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Result<Self, String> {
            let seq = NEXT_DIR_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("symbiote-merge-pr-{label}-{}-{seq}", std::process::id()));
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

    fn run_git(cwd: &Path, args: &[&str]) -> Result<String, String> {
        let output = NullStdinCommand::new("git", GateKind::LocalHelper)
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Symbiote Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Symbiote Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .env("GIT_AUTHOR_DATE", "2026-12-30T00:00:00Z")
            .env("GIT_COMMITTER_DATE", "2026-12-30T00:00:00Z")
            .run_output(&format!("failed to spawn git {args:?}"))?;
        if !output.status.success() {
            return Err(format!(
                "`git {}` in `{}` failed: {}",
                args.join(" "),
                cwd.display(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    }

    fn write_and_commit(
        repo: &Path,
        file: &str,
        contents: &str,
        message: &str,
    ) -> Result<FullGitSha, String> {
        fs::write(repo.join(file), contents)
            .map_err(|err| format!("failed to write `{file}`: {err}"))?;
        drop(run_git(repo, &["add", file])?);
        drop(run_git(repo, &["commit", "-m", message])?);
        let raw_sha = run_git(repo, &["rev-parse", "HEAD"])?;
        FullGitSha::try_new(raw_sha).map_err(|err| err.to_string())
    }

    struct RealGitFixture {
        root: TempDir,
        bare: PathBuf,
        clone: PathBuf,
        base_sha: FullGitSha,
        mid_sha: FullGitSha,
        head_sha: FullGitSha,
        other_sha: FullGitSha,
    }

    impl RealGitFixture {
        fn new(label: &str) -> Result<Self, String> {
            let root = TempDir::new(label)?;
            let bare = root.path().join("remote.git");
            let clone = root.path().join("clone");
            fs::create_dir_all(&bare).map_err(|err| err.to_string())?;
            fs::create_dir_all(&clone).map_err(|err| err.to_string())?;

            drop(run_git(&bare, &["init", "--bare", "--initial-branch=main"])?);
            drop(run_git(&bare, &["config", "receive.denyNonFastForwards", "true"])?);
            drop(run_git(&clone, &["init", "--initial-branch=main"])?);
            drop(run_git(&clone, &["remote", "add", "origin", &bare.to_string_lossy()])?);

            let base_sha = write_and_commit(&clone, "base.txt", "base\n", "base commit")?;
            drop(run_git(&clone, &["push", "origin", "refs/heads/main:refs/heads/main"])?);

            drop(run_git(&clone, &["checkout", "-b", "dkubb/add/feature"])?);
            let mid_sha = write_and_commit(&clone, "mid.txt", "mid\n", "mid commit")?;
            let head_sha = write_and_commit(&clone, "head.txt", "head\n", "head commit")?;
            drop(run_git(
                &clone,
                &["push", "origin", "refs/heads/dkubb/add/feature:refs/heads/dkubb/add/feature"],
            )?);
            drop(run_git(&bare, &["update-ref", "refs/pull/12/head", head_sha.as_str()])?);

            drop(run_git(&clone, &["checkout", "-b", "other-work", base_sha.as_str()])?);
            let other_sha = write_and_commit(&clone, "other.txt", "other\n", "other commit")?;
            drop(run_git(
                &clone,
                &["push", "origin", "refs/heads/other-work:refs/heads/other-work"],
            )?);
            drop(run_git(&clone, &["checkout", "main"])?);

            Ok(Self { root, bare, clone, base_sha, mid_sha, head_sha, other_sha })
        }
    }

    #[test]
    fn real_git_case_1a_mismatched_review_thread_witness_is_refused() -> Result<(), String> {
        let fx = RealGitFixture::new("case1a")?;
        let remote = GitRemoteName::try_new("origin".to_owned()).map_err(|e| e.to_string())?;
        let base_br = GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?;
        let head_br =
            GitBranchName::try_new("dkubb/add/feature".to_owned()).map_err(|e| e.to_string())?;
        let pr = PullRequestNumber::from_u32(12).ok_or("PR 12")?;
        let wrong_pr = PullRequestNumber::from_u32(99).ok_or("PR 99")?;
        let repo = test_repo_slug()?;
        let other_repo = RepoSlug::try_new("other/repo".to_owned()).map_err(|e| e.to_string())?;
        let mut runner = IsolatedGitRunner;
        let bare_target = fx.bare.to_string_lossy().into_owned();
        let err = verify_remote_refs_before_push(
            &mut runner,
            &fx.clone,
            &remote,
            &repo,
            &bare_target,
            &base_br,
            &head_br,
            false,
            pr,
            &fx.base_sha,
            &fx.head_sha,
            zero_threads_witness(wrong_pr)?,
        )
        .err()
        .ok_or("mismatched review-thread PR witness must be rejected")?;
        assert!(err.contains("PR #99"), "unexpected wrong-witness error: {err}");
        let repo_err = verify_remote_refs_before_push(
            &mut runner,
            &fx.clone,
            &remote,
            &repo,
            &bare_target,
            &base_br,
            &head_br,
            false,
            pr,
            &fx.base_sha,
            &fx.head_sha,
            zero_threads_witness_for(&other_repo, pr)?,
        )
        .err()
        .ok_or("mismatched review-thread repo witness must be rejected")?;
        assert!(repo_err.contains("other/repo"), "unexpected wrong-repo error: {repo_err}");
        Ok(())
    }

    #[test]
    fn real_git_case_1_base_lease_rejects_base_moved_to_pr_interior_commit() -> Result<(), String> {
        let fx = RealGitFixture::new("case1")?;
        let remote = GitRemoteName::try_new("origin".to_owned()).map_err(|e| e.to_string())?;
        let base_br = GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?;
        let head_br =
            GitBranchName::try_new("dkubb/add/feature".to_owned()).map_err(|e| e.to_string())?;
        let pr = PullRequestNumber::from_u32(12).ok_or("PR 12")?;
        let mut runner = IsolatedGitRunner;

        // Pass ls-remote while remote main is still at base_sha.
        let bare_target = fx.bare.to_string_lossy().into_owned();
        let verified = verify_remote_refs_before_push(
            &mut runner,
            &fx.clone,
            &remote,
            &test_repo_slug()?,
            &bare_target,
            &base_br,
            &head_br,
            false,
            pr,
            &fx.base_sha,
            &fx.head_sha,
            zero_threads_witness(pr)?,
        )?;

        // Race A: remote main advances to mid_sha (already an ancestor of head_sha!).
        drop(run_git(&fx.bare, &["update-ref", "refs/heads/main", fx.mid_sha.as_str()])?);

        // Even though mid_sha -> head_sha is a fast-forward, the lease rejects it as stale.
        let err = verified
            .push(&mut runner)
            .err()
            .ok_or("push must be rejected when base moved to an interior PR commit")?;
        assert!(err.contains("stale"), "expected stale lease rejection, got: {err}");
        assert_eq!(run_git(&fx.bare, &["rev-parse", "refs/heads/main"])?, fx.mid_sha.as_str());

        // Race B: remote main advances all the way to head_sha after ls-remote; Git exits 0 with
        // `[up to date]`, which `--porcelain` verification refuses instead of claiming a fast-forward.
        drop(run_git(&fx.bare, &["update-ref", "refs/heads/main", fx.base_sha.as_str()])?);
        let verified_for_noop = verify_remote_refs_before_push(
            &mut runner,
            &fx.clone,
            &remote,
            &test_repo_slug()?,
            &bare_target,
            &base_br,
            &head_br,
            false,
            pr,
            &fx.base_sha,
            &fx.head_sha,
            zero_threads_witness(pr)?,
        )?;
        drop(run_git(&fx.bare, &["update-ref", "refs/heads/main", fx.head_sha.as_str()])?);
        let noop_err = verified_for_noop
            .push(&mut runner)
            .err()
            .ok_or("up-to-date race must be rejected via --porcelain verification")?;
        assert!(
            noop_err.contains("did not fast-forward"),
            "expected porcelain fast-forward error, got: {noop_err}"
        );

        // Graft defense: neither `git replace --graft` nor `.git/info/grafts` may fool ancestry checks
        // via the production `SystemCommandRunner`, even without server-side `receive.denyNonFastForwards`.
        drop(run_git(&fx.bare, &["config", "receive.denyNonFastForwards", "false"])?);
        drop(run_git(
            &fx.clone,
            &["replace", "--graft", fx.other_sha.as_str(), fx.mid_sha.as_str()],
        )?);
        let mut prod_runner = SystemCommandRunner::new(GateKind::LocalHelper);
        let replace_err = verify_fast_forward_ancestry(
            &mut prod_runner,
            &fx.clone,
            pr,
            &remote,
            &base_br,
            &fx.mid_sha,
            &fx.other_sha,
        )
        .err()
        .ok_or("git replace --graft must not fool fast-forward ancestry check")?;
        assert!(replace_err.contains("not a fast-forward descendant"), "unexpected: {replace_err}");

        fs::write(fx.clone.join(".git/info/grafts"), format!("{} {}\n", fx.other_sha, fx.mid_sha))
            .map_err(|err| format!("failed to write .git/info/grafts: {err}"))?;
        let graft_file_err = verify_fast_forward_ancestry(
            &mut prod_runner,
            &fx.clone,
            pr,
            &remote,
            &base_br,
            &fx.mid_sha,
            &fx.other_sha,
        )
        .err()
        .ok_or(".git/info/grafts must not fool fast-forward ancestry check")?;
        assert!(
            graft_file_err.contains("not a fast-forward descendant"),
            "unexpected: {graft_file_err}"
        );
        Ok(())
    }

    #[test]
    fn real_git_case_2_peeled_commit_refspec_ignores_40_hex_local_branch_spoof()
    -> Result<(), String> {
        let fx = RealGitFixture::new("case2")?;
        let remote = GitRemoteName::try_new("origin".to_owned()).map_err(|e| e.to_string())?;
        let base_br = GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?;
        let head_br =
            GitBranchName::try_new("dkubb/add/feature".to_owned()).map_err(|e| e.to_string())?;
        let pr = PullRequestNumber::from_u32(12).ok_or("PR 12")?;
        let mut runner = IsolatedGitRunner;

        // Create a local branch literally named with the 40-hex head SHA pointing at an unchecked commit,
        // plus an annotated local tag with `push.followTags=true` to prove `--no-follow-tags` blocks it.
        drop(run_git(&fx.clone, &["branch", fx.head_sha.as_str(), fx.other_sha.as_str()])?);
        drop(run_git(&fx.clone, &["config", "push.followTags", "true"])?);
        drop(run_git(
            &fx.clone,
            &["tag", "-a", "v-unchecked", "-m", "unchecked tag", fx.head_sha.as_str()],
        )?);

        let bare_target = fx.bare.to_string_lossy().into_owned();
        let verified = verify_remote_refs_before_push(
            &mut runner,
            &fx.clone,
            &remote,
            &test_repo_slug()?,
            &bare_target,
            &base_br,
            &head_br,
            false,
            pr,
            &fx.base_sha,
            &fx.head_sha,
            zero_threads_witness(pr)?,
        )?;
        verified.push(&mut runner)?;

        assert_eq!(run_git(&fx.bare, &["rev-parse", "refs/heads/main"])?, fx.head_sha.as_str());
        assert_eq!(
            run_git(&fx.bare, &["rev-parse", "refs/heads/dkubb/add/feature"])?,
            fx.head_sha.as_str()
        );
        assert!(
            run_git(&fx.bare, &["rev-parse", "--verify", "refs/tags/v-unchecked"]).is_err(),
            "unchecked annotated tag must not be published when push.followTags=true"
        );
        Ok(())
    }

    #[test]
    fn real_git_case_3_remote_url_and_pushurl_mismatches_are_refused() -> Result<(), String> {
        let root = TempDir::new("case3")?;
        let repo = root.path().join("repo");
        fs::create_dir_all(&repo).map_err(|err| err.to_string())?;
        drop(run_git(&repo, &["init", "--initial-branch=main"])?);
        drop(run_git(
            &repo,
            &["remote", "add", "origin", "https://github.com/dkubb/symbiote.git"],
        )?);
        drop(run_git(&repo, &["remote", "add", "other", "https://github.com/other/symbiote.git"])?);

        let origin = GitRemoteName::try_new("origin".to_owned()).map_err(|e| e.to_string())?;
        let other = GitRemoteName::try_new("other".to_owned()).map_err(|e| e.to_string())?;
        let mut runner = IsolatedGitRunner;

        verify_remote_matches_gh_repo(&mut runner, &repo, &origin, "dkubb/symbiote")?;

        let wrong_repo_err =
            verify_remote_matches_gh_repo(&mut runner, &repo, &other, "dkubb/symbiote")
                .err()
                .ok_or("remote pointing to another repository must be refused")?;
        assert!(wrong_repo_err.contains("does not match GitHub repository"));

        drop(run_git(
            &repo,
            &["remote", "set-url", "--push", "origin", "https://github.com/other/symbiote.git"],
        )?);
        let pushurl_err =
            verify_remote_matches_gh_repo(&mut runner, &repo, &origin, "dkubb/symbiote")
                .err()
                .ok_or("mismatched remote pushurl must be refused")?;
        assert!(pushurl_err.contains("differs from push URL"));

        // `url.<evil>.pushInsteadOf` without an explicit matching `pushurl` makes
        // `remote get-url --push` diverge from `remote get-url` and fails closed.
        drop(run_git(&repo, &["remote", "set-url", "--delete", "--push", "origin", ".*"])?);
        drop(run_git(
            &repo,
            &["config", "url.https://evil.example/.pushInsteadOf", "https://github.com/"],
        )?);
        let push_instead_of_err =
            verify_remote_matches_gh_repo(&mut runner, &repo, &origin, "dkubb/symbiote")
                .err()
                .ok_or("url.*.pushInsteadOf divergence must be refused")?;
        assert!(
            push_instead_of_err.contains("differs from push URL"),
            "unexpected: {push_instead_of_err}"
        );

        // When an explicit matching `pushurl` IS configured, Git suppresses `pushInsteadOf`
        // for `origin`, so both `get-url` and `push origin` resolve to the verified GitHub URL.
        drop(run_git(
            &repo,
            &["remote", "set-url", "--push", "origin", "https://github.com/dkubb/symbiote.git"],
        )?);
        verify_remote_matches_gh_repo(&mut runner, &repo, &origin, "dkubb/symbiote")?;
        Ok(())
    }

    #[test]
    fn real_git_case_5_explicit_matching_pushurl_ignores_pushinsteadof_on_live_push()
    -> Result<(), String> {
        let fx = RealGitFixture::new("case5")?;
        let evil_bare = fx.root.path().join("evil.git");
        fs::create_dir_all(&evil_bare).map_err(|err| err.to_string())?;
        drop(run_git(&evil_bare, &["init", "--bare", "--initial-branch=main"])?);

        let bare_target = fx.bare.to_string_lossy().into_owned();
        let evil_target = evil_bare.to_string_lossy().into_owned();
        let remote = GitRemoteName::try_new("origin".to_owned()).map_err(|e| e.to_string())?;
        let base_br = GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?;
        let head_br =
            GitBranchName::try_new("dkubb/add/feature".to_owned()).map_err(|e| e.to_string())?;
        let pr = PullRequestNumber::from_u32(12).ok_or("PR 12")?;
        let mut runner = IsolatedGitRunner;

        let mirror_bare = fx.root.path().join("mirror.git");
        drop(run_git(
            &fx.clone,
            &["clone", "--bare", &bare_target, &mirror_bare.to_string_lossy()],
        )?);
        let mirror_target = mirror_bare.to_string_lossy().into_owned();

        // With explicit matching `remote.origin.pushurl == remote.origin.url` and an active
        // `url.<evil>.pushInsteadOf = <good>`, pushing via the single-rewrite verified remote
        // alias suppresses BOTH `pushInsteadOf` AND any later `insteadOf` or `remote set-url`
        // mutation to a mirror repository between `ls-remote` and `push`.
        drop(run_git(
            &fx.clone,
            &["config", &format!("url.{evil_target}.pushInsteadOf"), &bare_target],
        )?);
        drop(run_git(&fx.clone, &["remote", "set-url", "--push", "origin", &bare_target])?);
        let verified = verify_remote_refs_before_push(
            &mut runner,
            &fx.clone,
            &remote,
            &test_repo_slug()?,
            &bare_target,
            &base_br,
            &head_br,
            false,
            pr,
            &fx.base_sha,
            &fx.head_sha,
            zero_threads_witness(pr)?,
        )?;
        // Add a separately tracked local ref under `refs/remotes/origin/` (absent from BOTH A and B)
        // to prove post-push sync fetches ONLY `refs/heads/main` from verified A and never prunes
        // unrelated tracking refs on custom-refspec remotes.
        drop(run_git(
            &fx.clone,
            &["update-ref", "refs/remotes/origin/custom-pr-ref", fx.base_sha.as_str()],
        )?);
        // Mutate `origin` to an identical mirror AND add chained `insteadOf` after `ls-remote`!
        drop(run_git(&fx.clone, &["remote", "set-url", "origin", &mirror_target])?);
        drop(run_git(&fx.clone, &["remote", "set-url", "--push", "origin", &mirror_target])?);
        drop(run_git(
            &fx.clone,
            &["config", &format!("url.{mirror_target}.insteadOf"), &bare_target],
        )?);
        verified.push(&mut runner)?;
        assert_eq!(run_git(&fx.bare, &["rev-parse", "refs/heads/main"])?, fx.head_sha.as_str());
        assert_eq!(
            run_git(&mirror_bare, &["rev-parse", "refs/heads/main"])?,
            fx.base_sha.as_str(),
            "mirror repo must remain untouched after post-ls-remote origin mutation"
        );
        assert!(
            run_git(&evil_bare, &["rev-parse", "--verify", "refs/heads/main"]).is_err(),
            "evil bare repo must remain untouched when pushing through verified remote binding"
        );
        // Post-push sync MUST fetch only the verified base ref from A, updating
        // `refs/remotes/origin/main` to `head_sha` while preserving custom tracking refs!
        drop(run_git(&fx.clone, &["checkout", "main"])?);
        let synced = crate::merge_pr::sync_local_checkout_if_on_clean_base(
            &mut runner,
            &fx.clone,
            &remote,
            &bare_target,
            &base_br,
            &fx.head_sha,
        )?;
        assert!(synced);
        assert_eq!(run_git(&fx.clone, &["rev-parse", "HEAD"])?, fx.head_sha.as_str());
        assert_eq!(
            run_git(&fx.clone, &["rev-parse", "refs/remotes/origin/main"])?,
            fx.head_sha.as_str(),
            "post-push fetch must update refs/remotes/origin/main from verified A, not mutated mirror B"
        );
        assert_eq!(
            run_git(&fx.clone, &["rev-parse", "refs/remotes/origin/custom-pr-ref"])?,
            fx.base_sha.as_str(),
            "post-push fetch must not prune unrelated tracking refs outside the verified base ref"
        );
        Ok(())
    }

    #[test]
    fn real_git_case_4_suffix_ref_atomic_pr_branch_lease_and_fork_behavior() -> Result<(), String> {
        let fx = RealGitFixture::new("case4")?;
        let remote = GitRemoteName::try_new("origin".to_owned()).map_err(|e| e.to_string())?;
        let base_br = GitBranchName::try_new("main".to_owned()).map_err(|e| e.to_string())?;
        let head_br =
            GitBranchName::try_new("dkubb/add/feature".to_owned()).map_err(|e| e.to_string())?;
        let pr = PullRequestNumber::from_u32(12).ok_or("PR 12")?;
        let mut runner = IsolatedGitRunner;

        // Add ASCII, UTF-8, and C1-UTF-8 (U+0085) suffix-matching branches that `git ls-remote`
        // returns alongside `refs/heads/main`.
        drop(run_git(
            &fx.bare,
            &["update-ref", "refs/heads/topic/refs/heads/main", fx.other_sha.as_str()],
        )?);
        drop(run_git(
            &fx.bare,
            &["update-ref", "refs/heads/é/refs/heads/main", fx.other_sha.as_str()],
        )?);
        drop(run_git(
            &fx.bare,
            &["update-ref", "refs/heads/x\u{0085}/refs/heads/main", fx.other_sha.as_str()],
        )?);

        let bare_target = fx.bare.to_string_lossy().into_owned();
        // 1. Atomic PR-branch lease: if PR branch moves after ls-remote, push fails atomically leaving main untouched.
        let verified_before_pr_move = verify_remote_refs_before_push(
            &mut runner,
            &fx.clone,
            &remote,
            &test_repo_slug()?,
            &bare_target,
            &base_br,
            &head_br,
            false,
            pr,
            &fx.base_sha,
            &fx.head_sha,
            zero_threads_witness(pr)?,
        )?;
        drop(run_git(
            &fx.bare,
            &["update-ref", "refs/heads/dkubb/add/feature", fx.other_sha.as_str()],
        )?);
        let stale_err = verified_before_pr_move
            .push(&mut runner)
            .err()
            .ok_or("moved PR branch must abort atomic push")?;
        assert!(
            stale_err.contains("stale"),
            "expected stale PR branch rejection, got: {stale_err}"
        );
        assert_eq!(run_git(&fx.bare, &["rev-parse", "refs/heads/main"])?, fx.base_sha.as_str());

        // 2. Restore PR branch: ls-remote skips all suffix refs and atomic push lands cleanly under denyNonFastForwards.
        drop(run_git(
            &fx.bare,
            &["update-ref", "refs/heads/dkubb/add/feature", fx.head_sha.as_str()],
        )?);
        let verified_ok = verify_remote_refs_before_push(
            &mut runner,
            &fx.clone,
            &remote,
            &test_repo_slug()?,
            &bare_target,
            &base_br,
            &head_br,
            false,
            pr,
            &fx.base_sha,
            &fx.head_sha,
            zero_threads_witness(pr)?,
        )?;
        verified_ok.push(&mut runner)?;
        assert_eq!(run_git(&fx.bare, &["rev-parse", "refs/heads/main"])?, fx.head_sha.as_str());

        // 3. Fork PR (is_cross_repository = true): base-only lease succeeds without any PR branch on origin.
        drop(run_git(&fx.bare, &["update-ref", "refs/heads/main", fx.base_sha.as_str()])?);
        drop(run_git(&fx.bare, &["update-ref", "-d", "refs/heads/dkubb/add/feature"])?);
        let verified_fork = verify_remote_refs_before_push(
            &mut runner,
            &fx.clone,
            &remote,
            &test_repo_slug()?,
            &bare_target,
            &base_br,
            &head_br,
            true,
            pr,
            &fx.base_sha,
            &fx.head_sha,
            zero_threads_witness(pr)?,
        )?;
        verified_fork.push(&mut runner)?;
        assert_eq!(run_git(&fx.bare, &["rev-parse", "refs/heads/main"])?, fx.head_sha.as_str());
        assert!(
            run_git(&fx.bare, &["rev-parse", "--verify", "refs/heads/dkubb/add/feature"]).is_err()
        );
        Ok(())
    }

    struct FetchHeadClobberRunner {
        poison_sha: String,
    }

    impl CommandRunner for FetchHeadClobberRunner {
        fn run(
            &mut self,
            program: &str,
            args: &[&str],
            cwd: &Path,
        ) -> Result<CommandOutput, String> {
            IsolatedGitRunner.run(program, args, cwd)
        }

        fn run_with_timeout(
            &mut self,
            program: &str,
            args: &[&str],
            cwd: &Path,
            timeout: Duration,
        ) -> Result<CommandOutput, String> {
            IsolatedGitRunner.run_with_timeout(program, args, cwd, timeout)
        }

        fn run_with_env(
            &mut self,
            program: &str,
            args: &[&str],
            cwd: &Path,
            envs: &[(&str, &str)],
        ) -> Result<CommandOutput, String> {
            let out = IsolatedGitRunner.run_with_env(program, args, cwd, envs)?;
            if program == "git" && args.first().copied() == Some("fetch") {
                std::fs::write(
                    cwd.join(".git/FETCH_HEAD"),
                    format!("{}\t\tbranch 'other-work' of origin\n", self.poison_sha),
                )
                .map_err(|err| format!("failed to poison FETCH_HEAD: {err}"))?;
            }
            Ok(out)
        }
    }

    #[test]
    fn real_git_case_5_fetch_verified_ref_sha_is_isolated_from_fetch_head_overwrite()
    -> Result<(), String> {
        let fx = RealGitFixture::new("case5-fetch-iso")?;
        let bare_target = fx.bare.to_string_lossy().into_owned();
        let mut runner = FetchHeadClobberRunner { poison_sha: fx.other_sha.as_str().to_owned() };

        let fetched = fetch_verified_ref_sha(
            &mut runner,
            &fx.clone,
            &bare_target,
            "refs/heads/main",
            "origin/main",
        )?;
        assert_eq!(fetched, fx.base_sha);

        // Temporary invocation ref must be cleaned up after peeling.
        let leftover = run_git(&fx.clone, &["for-each-ref", "refs/symbiote-tmp/"])?;
        assert!(leftover.trim().is_empty(), "expected cleaned temp refs, found `{leftover}`");
        Ok(())
    }
}
