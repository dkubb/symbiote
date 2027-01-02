use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::time::Duration;

use proptest::prelude::*;

use crate::domain::{
    FullGitSha, GitBranchName, GitRemoteName, PrMergeStateStatus, PrMergeableState,
    PrReviewDecision, PrState, PullRequestNumber,
};
use crate::merge_pr::test_runner::{run_and_print, run_with_runner};

use super::{
    AncestorCheckOutcome, AncestorVerificationSummary, CommandOutput, CommandRunner, MergePrArgs,
    MergePrOutcome, ObservedPrePushRefs, PostMergeCleanupReport, PrepareCandidateOutcome,
    PrepareCandidateRequest, PullRequestSnapshot, RemovableMergedWorktree, StatusCheck,
    SystemCommandRunner, build_bound_push_args, encode_branch_path_segment, evaluate_pr_readiness,
    format_bytes_human, format_outcome, inspect_post_merge_cleanup, parse_args,
    parse_commit_sha_lines, parse_fetched_sha, parse_github_repo_slug_from_url,
    parse_merge_parents_lines, parse_merge_tree_conflicts, parse_pr_snapshot,
    parse_pre_push_ls_remote, parse_repo_nwo, parse_required_checks_from_branch_rules,
    prepare_integration_candidate, redact_remote_url, redact_urls_in_text, run, run_checked,
    validate_ancestor_commit_checks, verify_pr_url_matches_repo, verify_remote_matches_gh_repo,
};

#[derive(Clone)]
enum ScriptStep {
    Output(CommandOutput),
    Error(String),
}

struct ScriptedRunner {
    responses: VecDeque<ScriptStep>,
}

impl ScriptedRunner {
    fn from_results(items: Vec<ScriptStep>) -> Self {
        Self { responses: items.into() }
    }
}

impl CommandRunner for ScriptedRunner {
    fn run(&mut self, program: &str, args: &[&str], _cwd: &Path) -> Result<CommandOutput, String> {
        match self.responses.pop_front() {
            Some(ScriptStep::Output(out)) => Ok(out),
            Some(ScriptStep::Error(err)) => Err(err),
            None => Err(format!("unexpected command `{program} {}`", args.join(" "))),
        }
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

fn ok_out(stdout: impl Into<String>) -> ScriptStep {
    ScriptStep::Output(CommandOutput {
        status_code: Some(0),
        stdout: stdout.into(),
        stderr: String::new(),
    })
}

fn exit_out(code: i32, stdout: &str, stderr: &str) -> ScriptStep {
    ScriptStep::Output(CommandOutput {
        status_code: Some(code),
        stdout: stdout.to_owned(),
        stderr: stderr.to_owned(),
    })
}

fn pr_json(number: u32, base: &str, head: &str, head_sha: &str, check_name: &str) -> String {
    pr_json_with_cross_repo(number, base, head, head_sha, check_name, false)
}

fn pr_json_with_cross_repo(
    number: u32,
    base: &str,
    head: &str,
    head_sha: &str,
    check_name: &str,
    is_cross_repository: bool,
) -> String {
    format!(
        "{{\"number\":{number},\"url\":\"https://github.com/org/repo/pull/{number}\",\"state\":\"OPEN\",\"isDraft\":false,\"isCrossRepository\":{is_cross_repository},\"baseRefName\":\"{base}\",\"headRefName\":\"{head}\",\"headRefOid\":\"{head_sha}\",\"mergeable\":\"MERGEABLE\",\"mergeStateStatus\":\"CLEAN\",\"reviewDecision\":\"APPROVED\",\"statusCheckRollup\":[{{\"__typename\":\"CheckRun\",\"name\":\"{check_name}\",\"status\":\"COMPLETED\",\"conclusion\":\"SUCCESS\"}},{{\"__typename\":\"StatusContext\",\"context\":\"ci/lint\",\"state\":\"SUCCESS\"}}]}}"
    )
}

proptest! {
    #[test]
    fn parse_args_round_trips_valid_flag_forms_and_rejects_malformed(
        pr in 1u32..99_999,
        base in "[a-z]{2,8}/[a-z]{2,8}",
        remote in "[a-z]{2,8}",
        dry_run in any::<bool>(),
    ) {
        let mut argv_eq =
            vec![pr.to_string(), format!("--base={base}"), format!("--remote={remote}")];
        let mut argv_sep = vec![
            pr.to_string(),
            "--base".to_owned(),
            base.clone(),
            "--remote".to_owned(),
            remote.clone(),
        ];
        if dry_run {
            argv_eq.push("--dry-run".to_owned());
            argv_sep.push("--dry-run".to_owned());
        }

        let parsed_eq = parse_args(&argv_eq);
        let parsed_sep = parse_args(&argv_sep);
        prop_assert_eq!(&parsed_eq, &parsed_sep);
        prop_assert!(parsed_eq.is_ok());
        if let Ok(MergePrArgs { pr_number, expected_base, remote: r, dry_run: dr }) = parsed_eq {
            prop_assert_eq!(pr_number.as_u32(), pr);
            prop_assert_eq!(expected_base.as_ref().map(GitBranchName::as_str), Some(base.as_str()));
            prop_assert_eq!(r.as_str(), remote.as_str());
            prop_assert_eq!(dr, dry_run);
            if let Some(b) = expected_base {
                prop_assert_eq!(encode_branch_path_segment(&b), base.replace('/', "%2F"));
            }
        }

        // Default remote is `origin`.
        let minimal = parse_args(&[pr.to_string()]);
        prop_assert!(minimal.is_ok());
        if let Ok(args) = minimal {
            prop_assert_eq!(args.remote.as_str(), "origin");
            prop_assert!(!args.dry_run);
            prop_assert!(args.expected_base.is_none());
        }

        // Reject missing PR, missing flag values, duplicate flags, invalid names, extra args, unknown flags.
        for bad_argv in [
            vec![],
            vec!["0".to_owned()],
            vec!["1".to_owned(), "2".to_owned()],
            vec!["1".to_owned(), "--unknown".to_owned()],
            vec!["1".to_owned(), "--base".to_owned()],
            vec!["1".to_owned(), "--base".to_owned(), "bad branch".to_owned()],
            vec!["1".to_owned(), "--base=main".to_owned(), "--base=dev".to_owned()],
            vec!["1".to_owned(), "--base=bad branch".to_owned()],
            vec!["1".to_owned(), "--remote".to_owned()],
            vec!["1".to_owned(), "--remote".to_owned(), "a".to_owned(), "--remote".to_owned(), "b".to_owned()],
            vec!["1".to_owned(), "--remote=a".to_owned(), "--remote=b".to_owned()],
            vec!["1".to_owned(), "--remote=bad remote".to_owned()],
        ] {
            let res = parse_args(&bad_argv);
            prop_assert!(res.is_err());
        }
    }

    #[test]
    fn parse_pr_snapshot_branch_rules_and_sha_helpers_enforce_contracts(
        pr in 1u32..5000,
        sha_a in "[0-9a-f]{40}",
        sha_b in "[0-9a-f]{40}",
        sha_c in "[0-9a-f]{40}",
    ) {
        let valid_json = pr_json(pr, "main", "feat/x", &sha_a.to_ascii_uppercase(), "ci");
        let parsed = parse_pr_snapshot(&valid_json);
        prop_assert!(parsed.is_ok());
        if let Ok(snap) = parsed {
            prop_assert_eq!(snap.number.as_u32(), pr);
            prop_assert_eq!(snap.head_ref_oid.as_str(), sha_a.as_str());
            prop_assert_eq!(snap.status_checks.len(), 2);
            prop_assert_eq!(snap.review_decision, Some(PrReviewDecision::Approved));
        }

        // Empty reviewDecision parses to None.
        let no_review = valid_json.replace("\"APPROVED\"", "\"\"");
        let parsed_nr = parse_pr_snapshot(&no_review);
        prop_assert!(parsed_nr.is_ok());
        if let Ok(snap) = parsed_nr {
            prop_assert_eq!(snap.review_decision, None);
        }

        // Malformed PR JSON variants fail closed.
        for bad_json in [
            "not json".to_owned(),
            valid_json.replace(&format!("\"number\":{pr}"), "\"number\":0"),
            valid_json.replace(
                &format!("\"https://github.com/org/repo/pull/{pr}\""),
                "\"   \"",
            ),
            valid_json.replace("\"OPEN\"", "\"BOGUS\""),
            valid_json.replace("\"main\"", "\"bad branch\""),
            valid_json.replace("\"feat/x\"", "\"bad head\""),
            valid_json.replace(&sha_a.to_ascii_uppercase(), "short"),
            valid_json.replace("\"MERGEABLE\"", "\"BOGUS\""),
            valid_json.replace("\"CLEAN\"", "\"BOGUS\""),
            valid_json.replace("\"APPROVED\"", "\"BOGUS\""),
            valid_json.replace("\"name\":\"ci\"", "\"name\":\"\""),
            valid_json.replace("\"context\":\"ci/lint\"", "\"context\":\"\""),
            valid_json.replace("\"StatusContext\"", "\"OtherType\""),
        ] {
            let res = parse_pr_snapshot(&bad_json);
            prop_assert!(res.is_err());
        }

        // Branch rules parsing (single-page, multi-page, empty, invalid).
        let rules_json = "[{\"type\":\"other\"},{\"type\":\"required_status_checks\",\"parameters\":null},{\"type\":\"required_status_checks\",\"parameters\":{\"required_status_checks\":[{\"context\":\"ci\"},{\"context\":\"  \"}]}}][{\"type\":\"required_status_checks\",\"parameters\":{\"required_status_checks\":[{\"context\":\"cov\"}]}}]";
        let req = parse_required_checks_from_branch_rules(rules_json);
        prop_assert_eq!(req, Ok(["ci".to_owned(), "cov".to_owned()].into_iter().collect()));
        prop_assert!(parse_required_checks_from_branch_rules("").is_err());
        prop_assert!(parse_required_checks_from_branch_rules("bad json").is_err());

        // Byte formatting across all binary units and merge-tree conflict parsing.
        prop_assert!(format_bytes_human(512).ends_with(" B"));
        prop_assert!(format_bytes_human(2048).ends_with(" KiB"));
        prop_assert!(format_bytes_human(2 * 1024 * 1024).ends_with(" MiB"));
        prop_assert!(format_bytes_human(2 * 1024 * 1024 * 1024).ends_with(" GiB"));
        let raw_conflict = format!("{sha_a}\0z.rs\0a.rs\0\0CONFLICT\0");
        prop_assert_eq!(
            parse_merge_tree_conflicts(&raw_conflict),
            Ok(vec!["a.rs".to_owned(), "z.rs".to_owned()])
        );
        prop_assert!(parse_merge_tree_conflicts("").is_err());
        prop_assert!(parse_merge_tree_conflicts("bad\0a.rs\0\0").is_err());
        let empty_conflict = format!("{sha_a}\0\0info");
        prop_assert!(parse_merge_tree_conflicts(&empty_conflict).is_err());

        // Repo slug, SHA, merge parents, commit lines, and ls-remote parsers.
        prop_assert_eq!(parse_repo_nwo("  org/repo \n"), Ok("org/repo".to_owned()));
        for bad_nwo in ["noslash", "/repo", "org/", "a/b/c", "org/re po"] {
            let res = parse_repo_nwo(bad_nwo);
            prop_assert!(res.is_err());
        }

        prop_assert!(parse_fetched_sha(&sha_a, "head").is_ok());
        prop_assert!(parse_fetched_sha("short", "head").is_err());

        let merge_raw = format!("\n{sha_a} {sha_b} {sha_c}\n");
        let merges = parse_merge_parents_lines(&merge_raw);
        prop_assert!(merges.is_ok());
        if let Ok(ms) = merges {
            prop_assert_eq!(ms.len(), 1);
            prop_assert_eq!(ms[0].1.len(), 2);
        }
        let one_parent = format!("{sha_a} {sha_b}\n");
        let bad_parent = format!("{sha_a} badparent");
        prop_assert!(parse_merge_parents_lines(&one_parent).is_err());
        prop_assert!(parse_merge_parents_lines("badsha").is_err());
        prop_assert!(parse_merge_parents_lines(&bad_parent).is_err());

        let commits_raw = format!("\n{sha_a}\n  \n{sha_b}\n");
        prop_assert_eq!(parse_commit_sha_lines(&commits_raw).map(|v| v.len()), Ok(2));
        prop_assert!(parse_commit_sha_lines("not-a-sha\n").is_err());

        // GitHub remote URL slug parsing, redaction, and verification.
        prop_assert_eq!(
            redact_remote_url("https://x-access-token:ghp_secret@github.com/org/repo.git"),
            "https://<redacted>@github.com/org/repo.git"
        );
        prop_assert_eq!(
            redact_remote_url("https://user:abc/ghp_secret@github.com/org/repo.git?tok=secret2#frag"),
            "https://<redacted>@github.com/org/repo.git"
        );
        prop_assert_eq!(
            redact_remote_url("https://github.com/org/repo.git?private_token=ghp_secret"),
            "https://github.com/org/repo.git"
        );
        prop_assert_eq!(
            redact_remote_url(
                "https://github.com/org/repo.git?contact=dev@example.org&token=marker"
            ),
            "https://<redacted>"
        );
        prop_assert_eq!(
            redact_remote_url("https://user:ghp_secret?x@github.com/org/repo.git"),
            "https://<redacted>"
        );
        prop_assert_eq!(
            redact_remote_url("https://user:ghp_secret#x@github.com/org/repo.git"),
            "https://<redacted>"
        );
        prop_assert_eq!(
            redact_remote_url(
                "https://user:ghp_secret@github.com/org/repo.git?contact=dev@example.org&token=marker"
            ),
            "https://<redacted>@github.com/org/repo.git"
        );
        prop_assert_eq!(
            redact_remote_url("https://github.com/org/repo.git"),
            "https://github.com/org/repo.git"
        );
        prop_assert_eq!(
            redact_remote_url("remote.origin.url=https://user:ghp_secret@github.com/org/repo.git?tok=x"),
            "remote.origin.url=https://<redacted>@github.com/org/repo.git"
        );
        prop_assert_eq!(
            redact_urls_in_text(
                "fatal: could not read Password for 'https://github_pat_secret@github.com': disabled"
            ),
            "fatal: could not read Password for 'https://<redacted>@github.com': disabled"
        );
        prop_assert_eq!(
            redact_remote_url("git@github.com:org/repo.git"),
            "git@github.com:org/repo.git"
        );
        let fine_grained_pat_url = format!(
            "https://github_pat_{}@github.com/org/repo.git",
            "A".repeat(82)
        );
        for good_url in [
            "https://github.com/org/repo.git",
            "https://github.com/org/repo",
            "https://github.com/org/repo/",
            "http://github.com/Org/Repo.git",
            "git@github.com:org/repo.git",
            "ssh://git@github.com/org/repo.git",
            "ssh://git@github.com:22/org/repo.git",
            "ssh://git@ssh.github.com:443/org/repo.git",
            "https://x-access-token@github.com/org/repo.git",
            "https://x-access-token:ghp_secret123@github.com/org/repo.git",
            fine_grained_pat_url.as_str(),
        ] {
            prop_assert_eq!(parse_github_repo_slug_from_url(good_url), Ok("org/repo".to_owned()));
        }
        for bad_url in [
            "/tmp/local.git",
            "https://gitlab.com/org/repo.git",
            "https://user:ghp_secret123@gitlab.com/org/repo.git",
            "https://user:abc/ghp_secret123@github.com/org/repo.git",
            "https://evil.example:443?@github.com/org/repo.git",
            "https://evil.example:443#@github.com/org/repo.git",
            "https://ssh.github.com:443/org/repo.git",
            "ssh://git@ssh.github.com:22/org/repo.git",
            "git@gitlab.com:org/repo.git",
            "https://github.com/org/.git",
            "https://github.com/org/repo/extra.git",
            "git://github.com/org/repo.git",
        ] {
            let err = parse_github_repo_slug_from_url(bad_url);
            prop_assert!(err.is_err());
            prop_assert!(err.is_err_and(|m| !m.contains("ghp_secret123")));
        }
        let origin_remote = GitRemoteName::try_new("origin".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let mut r_ok = ScriptedRunner::from_results(vec![
            ok_out("https://github.com/org/repo.git\r\n"),
            ok_out("https://github.com/org/repo.git\n"),
        ]);
        prop_assert!(verify_remote_matches_gh_repo(&mut r_ok, Path::new("."), &origin_remote, "org/repo").is_ok());
        for bad_seq in [
            vec![ok_out(""), ok_out("https://github.com/org/repo.git\n")],
            vec![ok_out(" \n"), ok_out("https://github.com/org/repo.git\n")],
            vec![ok_out("https://github.com/org/repo.git\r\r\n"), ok_out("https://github.com/org/repo.git\n")],
            vec![
                ok_out("https://github.com/org/repo.git\n \n"),
                ok_out("https://github.com/org/repo.git\n"),
            ],
            vec![
                ok_out("https://github.com/org/repo.git\nhttps://github.com/org/repo2.git\n"),
                ok_out("https://github.com/org/repo.git\n"),
            ],
            vec![ok_out("https://github.com/org/repo.git\n"), ok_out("")],
            vec![ok_out("https://github.com/org/repo.git\n"), ok_out(" \n")],
            vec![
                ok_out("https://github.com/org/repo.git\n"),
                ok_out("https://github.com/org/repo.git\n \n"),
            ],
            vec![
                ok_out("https://user:ghp_secret123@github.com/org/repo.git\n"),
                ok_out("https://user:ghp_other456@github.com/other/repo.git\n"),
            ],
            vec![
                ok_out("https://github.com/other/repo.git\n"),
                ok_out("https://github.com/other/repo.git\n"),
            ],
            vec![ok_out("/local/bare.git\n"), ok_out("/local/bare.git\n")],
            vec![exit_out(1, "", "no remote")],
            vec![ok_out("https://github.com/org/repo.git\n"), exit_out(1, "", "no push")],
        ] {
            let mut r_bad = ScriptedRunner::from_results(bad_seq);
            let res =
                verify_remote_matches_gh_repo(&mut r_bad, Path::new("."), &origin_remote, "org/repo");
            prop_assert!(res.is_err());
            prop_assert!(res.is_err_and(|m| !m.contains("ghp_secret123") && !m.contains("ghp_other456")));
        }

        let pr_ref = format!("refs/pull/{pr}/head");
        let branch_ref = "refs/heads/feat/x";
        let long_valid_ref = format!("refs/heads/{}/refs/heads/main", "a".repeat(4300));
        let ls_normal = format!(
            "{sha_a}\trefs/heads/main\r\n{sha_b}\t{pr_ref}\n{sha_c}\t{branch_ref}\n{sha_a}\trefs/heads/topic/refs/heads/main\n{sha_a}\trefs/heads/é/refs/heads/main\n{sha_a}\trefs/heads/x\u{0085}/refs/heads/main\n{sha_a}\t{long_valid_ref}\n{sha_b}\trefs/tags/v1^{{}}\n"
        );
        let ls_reversed = format!(
            "{sha_c}\t{branch_ref}\n{sha_b}\t{pr_ref}\n{sha_a}\trefs/heads/main\n"
        );
        let expected_all = ObservedPrePushRefs {
            base: parse_fetched_sha(&sha_a, "refs/heads/main").ok(),
            pr_head: parse_fetched_sha(&sha_b, &pr_ref).ok(),
            pr_branch: parse_fetched_sha(&sha_c, branch_ref).ok(),
        };
        prop_assert_eq!(
            parse_pre_push_ls_remote(&ls_normal, "refs/heads/main", &pr_ref, Some(branch_ref)),
            Ok(expected_all.clone())
        );
        prop_assert_eq!(
            parse_pre_push_ls_remote(&ls_reversed, "refs/heads/main", &pr_ref, Some(branch_ref)),
            Ok(expected_all)
        );
        prop_assert_eq!(
            parse_pre_push_ls_remote("", "refs/heads/main", &pr_ref, None),
            Ok(ObservedPrePushRefs { base: None, pr_head: None, pr_branch: None })
        );
        prop_assert_eq!(
            parse_pre_push_ls_remote(
                &format!("{sha_a}\trefs/heads/main\n{sha_b}\trefs/heads/other\n"),
                "refs/heads/main",
                &pr_ref,
                None,
            ),
            Ok(ObservedPrePushRefs {
                base: parse_fetched_sha(&sha_a, "refs/heads/main").ok(),
                pr_head: None,
                pr_branch: None,
            })
        );
        prop_assert_eq!(
            parse_pre_push_ls_remote(
                &format!("{sha_b}\t{pr_ref}\n"),
                "refs/heads/main",
                &pr_ref,
                Some(branch_ref),
            ),
            Ok(ObservedPrePushRefs {
                base: None,
                pr_head: parse_fetched_sha(&sha_b, &pr_ref).ok(),
                pr_branch: None,
            })
        );
        for bad_ls in [
            "\n".to_owned(),
            "  \n".to_owned(),
            format!("{sha_a}\n"),
            format!("{sha_a}\t\n"),
            format!("{sha_a} refs/heads/main\n"),
            format!("{sha_a}\t\trefs/heads/main\n"),
            format!(" {sha_a}\trefs/heads/main\n"),
            format!("{sha_a} \trefs/heads/main\n"),
            format!("{sha_a}\t refs/heads/main\n"),
            format!("{sha_a}\trefs/heads/main \n"),
            format!("{sha_a}\trefs/heads/main  \r\n"),
            format!("{sha_a}\trefs/heads/main\textra\n"),
            format!("{sha_a}\t@\n"),
            format!("{sha_a}\t/refs/heads/main\n"),
            format!("{sha_a}\trefs/heads/main/\n"),
            format!("{sha_a}\trefs/heads/main.\n"),
            format!("{sha_a}\trefs/heads//main\n"),
            format!("{sha_a}\trefs/heads/invalid..branch/refs/heads/main\n"),
            format!("{sha_a}\trefs/heads/a@{{0}}\n"),
            format!("{sha_a}\trefs/heads/a\x07b\n"),
            format!("{sha_a}\trefs/heads/a~1\n"),
            format!("{sha_a}\trefs/heads/a^1\n"),
            format!("{sha_a}\trefs/heads/a:b\n"),
            format!("{sha_a}\trefs/heads/a?b\n"),
            format!("{sha_a}\trefs/heads/a*b\n"),
            format!("{sha_a}\trefs/heads/a[b\n"),
            format!("{sha_a}\trefs/heads/a\\b\n"),
            format!("{sha_a}\trefs/heads/.hidden\n"),
            format!("{sha_a}\trefs/heads/main.lock\n"),
            "bad\trefs/heads/main\n".to_owned(),
            format!("{sha_a}\trefs/heads/main\nbad\t{pr_ref}\n"),
            format!("{sha_a}\trefs/heads/main\n{sha_c}\trefs/heads/main\n"),
            format!("{sha_b}\t{pr_ref}\n{sha_c}\t{pr_ref}\n"),
            format!("{sha_b}\t{branch_ref}\n{sha_c}\t{branch_ref}\n"),
        ] {
            let res = parse_pre_push_ls_remote(
                &bad_ls,
                "refs/heads/main",
                &pr_ref,
                Some(branch_ref),
            );
            prop_assert!(res.is_err());
        }
    }

    #[test]
    fn evaluate_pr_readiness_ancestor_checks_and_format_outcome_enforce_every_gate(
        pr in 1u32..5000,
        sha_old in "[0-9a-f]{40}",
        sha_new in "[0-9a-f]{40}",
    ) {
        prop_assume!(sha_old != sha_new);
        let old_sha = FullGitSha::try_new(sha_old).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let new_sha = FullGitSha::try_new(sha_new).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let main_br = GitBranchName::try_new("main".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let dev_br = GitBranchName::try_new("dev".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let remote = GitRemoteName::try_new("origin".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let pr_num = PullRequestNumber::from_u32(pr)
            .ok_or_else(|| TestCaseError::fail("pr must be nonzero"))?;

        let base_snap = PullRequestSnapshot {
            number: pr_num,
            url: format!("https://github.com/org/repo/pull/{pr}"),
            state: PrState::Open,
            is_draft: false,
            is_cross_repository: false,
            base_ref_name: main_br.clone(),
            head_ref_name: dev_br.clone(),
            head_ref_oid: new_sha.clone(),
            mergeable: PrMergeableState::Mergeable,
            merge_state_status: PrMergeStateStatus::Clean,
            review_decision: Some(PrReviewDecision::Approved),
            status_checks: vec![
                StatusCheck::CheckRun {
                    name: "ci".to_owned(),
                    status: "COMPLETED".to_owned(),
                    conclusion: "SUCCESS".to_owned(),
                },
                StatusCheck::StatusContext {
                    context: "lint".to_owned(),
                    state: "SUCCESS".to_owned(),
                },
            ],
        };
        let req: BTreeSet<String> = ["ci".to_owned(), "lint".to_owned()].into_iter().collect();
        prop_assert!(verify_pr_url_matches_repo(&base_snap, "org/repo").is_ok());
        prop_assert!(verify_pr_url_matches_repo(&base_snap, "ORG/REPO").is_ok());
        prop_assert!(verify_pr_url_matches_repo(&base_snap, "other/repo").is_err());
        let mut wrong_host_snap = base_snap.clone();
        wrong_host_snap.url = format!("https://example.com/org/repo/pull/{pr}");
        prop_assert!(verify_pr_url_matches_repo(&wrong_host_snap, "org/repo").is_err());
        prop_assert_eq!(evaluate_pr_readiness(&base_snap, Some(&main_br), &req), Ok(2));

        let mut no_review_snap = base_snap.clone();
        no_review_snap.review_decision = None;
        prop_assert_eq!(evaluate_pr_readiness(&no_review_snap, None, &req), Ok(2));

        // Base mismatch, closed state, draft, conflicting, blocking review, dirty merge state,
        // empty checks, pending check run, failed check run, failed status context, missing required check.
        prop_assert!(evaluate_pr_readiness(&base_snap, Some(&dev_br), &req).is_err());

        let mut s = base_snap.clone();
        s.state = PrState::Closed;
        prop_assert!(evaluate_pr_readiness(&s, None, &req).is_err());

        let mut s = base_snap.clone();
        s.is_draft = true;
        prop_assert!(evaluate_pr_readiness(&s, None, &req).is_err());

        let mut s = base_snap.clone();
        s.head_ref_name = main_br.clone();
        prop_assert!(evaluate_pr_readiness(&s, None, &req).is_err());
        s.is_cross_repository = true;
        prop_assert_eq!(evaluate_pr_readiness(&s, None, &req), Ok(2));

        let mut s = base_snap.clone();
        s.mergeable = PrMergeableState::Conflicting;
        prop_assert!(evaluate_pr_readiness(&s, None, &req).is_err());

        let mut s = base_snap.clone();
        s.review_decision = Some(PrReviewDecision::ChangesRequested);
        prop_assert!(evaluate_pr_readiness(&s, None, &req).is_err());

        let mut s = base_snap.clone();
        s.merge_state_status = PrMergeStateStatus::Dirty;
        prop_assert!(evaluate_pr_readiness(&s, None, &req).is_err());

        let mut s = base_snap.clone();
        s.status_checks.clear();
        prop_assert!(evaluate_pr_readiness(&s, None, &req).is_err());

        let mut s = base_snap.clone();
        s.status_checks = vec![StatusCheck::CheckRun {
            name: "ci".to_owned(),
            status: "IN_PROGRESS".to_owned(),
            conclusion: String::new(),
        }];
        prop_assert!(evaluate_pr_readiness(&s, None, &req).is_err());

        let mut s = base_snap.clone();
        s.status_checks = vec![StatusCheck::CheckRun {
            name: "ci".to_owned(),
            status: "COMPLETED".to_owned(),
            conclusion: "FAILURE".to_owned(),
        }];
        prop_assert!(evaluate_pr_readiness(&s, None, &req).is_err());

        let mut s = base_snap.clone();
        s.status_checks = vec![StatusCheck::StatusContext {
            context: "ci".to_owned(),
            state: "FAILURE".to_owned(),
        }];
        prop_assert!(evaluate_pr_readiness(&s, None, &req).is_err());

        let extra_req: BTreeSet<String> = ["missing-check".to_owned()].into_iter().collect();
        prop_assert!(evaluate_pr_readiness(&base_snap, None, &extra_req).is_err());

        // Skipped fail-fast helpers are ignored on green PRs, rejected when they are the only check,
        // and non-helper SKIPPED checks always fail closed.
        let mut with_helper = base_snap.clone();
        with_helper.status_checks.push(StatusCheck::CheckRun {
            name: "Fail-Fast Cancel (CI Gate)".to_owned(),
            status: "COMPLETED".to_owned(),
            conclusion: "SKIPPED".to_owned(),
        });
        prop_assert_eq!(evaluate_pr_readiness(&with_helper, Some(&main_br), &req), Ok(2));

        let mut only_helper = base_snap.clone();
        only_helper.status_checks = vec![StatusCheck::CheckRun {
            name: "Fail-Fast Cancel (CI Gate)".to_owned(),
            status: "COMPLETED".to_owned(),
            conclusion: "SKIPPED".to_owned(),
        }];
        prop_assert!(evaluate_pr_readiness(&only_helper, None, &BTreeSet::new()).is_err());

        let mut only_passing_helper = base_snap.clone();
        only_passing_helper.status_checks = vec![StatusCheck::CheckRun {
            name: "Fail-Fast Cancel (CI Gate)".to_owned(),
            status: "COMPLETED".to_owned(),
            conclusion: "SUCCESS".to_owned(),
        }];
        prop_assert!(evaluate_pr_readiness(&only_passing_helper, None, &BTreeSet::new()).is_err());

        let mut skipped_merge_conflict = base_snap.clone();
        skipped_merge_conflict.status_checks.push(StatusCheck::CheckRun {
            name: "Merge Conflict Gate".to_owned(),
            status: "COMPLETED".to_owned(),
            conclusion: "SKIPPED".to_owned(),
        });
        prop_assert!(evaluate_pr_readiness(&skipped_merge_conflict, None, &req).is_err());

        // Legacy StatusContext cannot satisfy a COMPLETED/SKIPPED Merge Conflict Gate CheckRun.
        let mut legacy_mc_head = skipped_merge_conflict.clone();
        legacy_mc_head.status_checks.push(StatusCheck::StatusContext {
            context: "Merge Conflict Gate".to_owned(),
            state: "SUCCESS".to_owned(),
        });
        prop_assert!(evaluate_pr_readiness(&legacy_mc_head, None, &req).is_err());

        // Co-occurring Merge Conflict Gate SKIPPED + SUCCESS (collapsed commit) is accepted.
        let mut collapsed_mc = skipped_merge_conflict;
        collapsed_mc.status_checks.push(StatusCheck::CheckRun {
            name: "Merge Conflict Gate".to_owned(),
            status: "COMPLETED".to_owned(),
            conclusion: "SUCCESS".to_owned(),
        });
        let mut req_mc = req.clone();
        req_mc.insert("Merge Conflict Gate".to_owned());
        prop_assert_eq!(evaluate_pr_readiness(&collapsed_mc, Some(&main_br), &req_mc), Ok(3));

        let mut skipped_non_helper = base_snap.clone();
        skipped_non_helper.status_checks.push(StatusCheck::CheckRun {
            name: "Other Gate".to_owned(),
            status: "COMPLETED".to_owned(),
            conclusion: "SKIPPED".to_owned(),
        });
        prop_assert!(evaluate_pr_readiness(&skipped_non_helper, None, &req).is_err());

        // Ancestor validation also covers skipped helpers, same-commit passes,
        // cancelled or failed runs, failed statuses, and invalid responses.
        let ok_runs = "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"success\"},{\"name\":\"Fail-Fast Cancel (CI Gate)\",\"status\":\"completed\",\"conclusion\":\"skipped\"}]}";
        let ok_status = "{\"statuses\":[{\"context\":\"lint\",\"state\":\"success\"}]}";
        let empty_status = "{\"statuses\":[]}";
        let empty_runs = "{\"check_runs\":[]}";
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, empty_runs, ok_status, None),
            Ok(AncestorCheckOutcome::Green)
        );
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, ok_runs, ok_status, None),
            Ok(AncestorCheckOutcome::Green)
        );
        let cooccurring_mc = "{\"check_runs\":[{\"name\":\"Merge Conflict Gate\",\"status\":\"completed\",\"conclusion\":\"skipped\"},{\"name\":\"Merge Conflict Gate\",\"status\":\"completed\",\"conclusion\":\"success\"}]}";
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, cooccurring_mc, ok_status, None),
            Ok(AncestorCheckOutcome::Green)
        );
        let lone_mc = "{\"check_runs\":[{\"name\":\"Merge Conflict Gate\",\"status\":\"completed\",\"conclusion\":\"skipped\"}]}";
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, lone_mc, empty_status, None),
            Ok(AncestorCheckOutcome::NoPassingGate)
        );
        prop_assert!(validate_ancestor_commit_checks(&old_sha, lone_mc, empty_status, Some(&req_mc)).is_err());
        let passing_helper_only = "{\"check_runs\":[{\"name\":\"Fail-Fast Cancel (CI Gate)\",\"status\":\"completed\",\"conclusion\":\"success\"}]}";
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, passing_helper_only, empty_status, None),
            Ok(AncestorCheckOutcome::NoPassingGate)
        );
        let skipped_other = "{\"check_runs\":[{\"name\":\"other\",\"status\":\"completed\",\"conclusion\":\"skipped\"}]}";
        prop_assert!(
            validate_ancestor_commit_checks(&old_sha, skipped_other, ok_status, None).is_err()
        );

        let cancelled_runs = r#"{"check_runs":[{"name":"ci","status":"completed","conclusion":"cancelled"}]}"#;
        for statuses in [empty_status, ok_status] {
            let err = validate_ancestor_commit_checks(&old_sha, cancelled_runs, statuses, None)
                .err().ok_or_else(|| TestCaseError::fail("cancelled ancestor must fail"))?;
            for detail in [old_sha.as_str(), "ci", "cancelled", "gh run rerun", "rebase"] {
                prop_assert!(err.contains(detail), "{}", err);
            }
        }
        let cancelled_helper = cancelled_runs.replace("\"ci\"", "\"Fail-Fast Cancel (CI Gate)\"");
        prop_assert!(validate_ancestor_commit_checks(&old_sha, &cancelled_helper, ok_status, None).is_err());
        let cancelled_with_pass = r#"{"check_runs":[{"name":"ci","status":"completed","conclusion":"cancelled"},{"name":"ci","status":"completed","conclusion":"success"}]}"#;
        prop_assert!(validate_ancestor_commit_checks(&old_sha, cancelled_with_pass, ok_status, None).is_err());
        let fail_runs = "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"failure\"}]}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, fail_runs, ok_status, None).is_err());
        let running_runs = "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"in_progress\",\"conclusion\":null}]}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, running_runs, ok_status, None).is_err());
        let fail_status = "{\"statuses\":[{\"context\":\"lint\",\"state\":\"failure\"}]}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, ok_runs, fail_status, None).is_err());
        prop_assert!(validate_ancestor_commit_checks(&old_sha, "bad", ok_status, None).is_err());
        prop_assert!(validate_ancestor_commit_checks(&old_sha, ok_runs, "bad", None).is_err());
        let empty_obj = "{}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, empty_obj, ok_status, None).is_err());
        prop_assert!(validate_ancestor_commit_checks(&old_sha, ok_runs, empty_obj, None).is_err());
        let trunc = "{\"total_count\":2,\"check_runs\":[{\"id\":7,\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"success\"},{\"name\":\"lint\",\"status\":\"completed\",\"conclusion\":\"success\"}]}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, trunc, ok_status, None).is_err());
        let full = "{\"total_count\":2,\"check_runs\":[{\"id\":7,\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"success\"},{\"id\":8,\"name\":\"lint\",\"status\":\"completed\",\"conclusion\":\"success\"}]}";
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, full, ok_status, None),
            Ok(AncestorCheckOutcome::Green)
        );
        let empty_pending = "{\"state\":\"pending\",\"total_count\":0,\"statuses\":[]}";
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, empty_runs, empty_pending, None),
            Ok(AncestorCheckOutcome::ZeroChecks)
        );
        let ok_agg = "{\"state\":\"success\",\"total_count\":1,\"statuses\":[{\"context\":\"ci/lint\",\"state\":\"success\"}]}";
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, empty_runs, ok_agg, None),
            Ok(AncestorCheckOutcome::Green)
        );
        let fail_agg = "{\"state\":\"failure\",\"total_count\":1,\"statuses\":[{\"context\":\"ci/lint\",\"state\":\"success\"}]}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, empty_runs, fail_agg, None).is_err());
        let pending_nonzero = "{\"state\":\"pending\",\"total_count\":1,\"statuses\":[]}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, empty_runs, pending_nonzero, None).is_err());

        // `build_bound_push_args` and `format_outcome` across same-repo, fork, and all 3 display states.
        let expected_base_lease = format!("--force-with-lease=refs/heads/main:{old_sha}");
        let expected_head_lease = format!("--force-with-lease=refs/heads/dev:{new_sha}");
        let same_repo_args =
            build_bound_push_args(remote.as_str(), &main_br, &old_sha, &dev_br, &new_sha, false);
        prop_assert!(same_repo_args.iter().any(|a| a == "--porcelain"));
        prop_assert!(same_repo_args.iter().any(|a| a == "--atomic"));
        prop_assert!(same_repo_args.iter().any(|a| a == "--no-follow-tags"));
        prop_assert!(same_repo_args.contains(&expected_base_lease));
        prop_assert!(same_repo_args.contains(&expected_head_lease));
        let fork_args =
            build_bound_push_args(remote.as_str(), &main_br, &old_sha, &dev_br, &new_sha, true);
        prop_assert!(fork_args.iter().any(|a| a == "--porcelain"));
        prop_assert!(fork_args.iter().any(|a| a == "--no-follow-tags"));
        prop_assert!(!fork_args.iter().any(|a| a == "--atomic"));
        prop_assert!(fork_args.contains(&expected_base_lease));

        let mut outcome = MergePrOutcome {
            pr_number: pr_num,
            pr_url: base_snap.url,
            remote,
            base_branch: main_br,
            head_branch: dev_br.clone(),
            old_base_sha: old_sha,
            new_head_sha: new_sha,
            passed_checks: 2,
            required_checks: 1,
            resolved_review_threads: 0,
            ancestor_summary: AncestorVerificationSummary {
                checked: 3,
                green: 1,
                no_passing_gate: 1,
                zero_check: 1,
            },
            is_cross_repository: false,
            dry_run: true,
            local_branch_fast_forwarded: false,
            cleanup_report: PostMergeCleanupReport::default(),
        };
        prop_assert!(format_outcome(&outcome).contains("dry-run"));
        prop_assert!(format_outcome(&outcome).contains("3 checked (1 green, 1 without a passing gate, 1 with zero recorded checks)"));
        outcome.is_cross_repository = true;
        prop_assert!(!format_outcome(&outcome).contains("--atomic"));
        outcome.is_cross_repository = false;
        outcome.dry_run = false;
        prop_assert!(format_outcome(&outcome).contains("left local checkout unchanged"));
        outcome.local_branch_fast_forwarded = true;
        outcome.cleanup_report = PostMergeCleanupReport {
            removable_branch: Some(dev_br),
            removable_worktrees: vec![RemovableMergedWorktree {
                path: Path::new("/tmp/wt-merged").to_path_buf(),
                target_bytes: 2048,
            }],
        };
        let rendered = format_outcome(&outcome);
        prop_assert!(rendered.contains("fast-forwarded local"));
        prop_assert!(rendered.contains("is now merged and removable"));
        prop_assert!(rendered.contains("2.0 KiB"));

        // `CommandOutput::success` and `run_checked` stderr vs stdout fallback.
        let out_ok = CommandOutput { status_code: Some(0), stdout: "ok".to_owned(), stderr: String::new() };
        let out_err = CommandOutput { status_code: Some(1), stdout: String::new(), stderr: "err".to_owned() };
        let out_none = CommandOutput { status_code: None, stdout: String::new(), stderr: String::new() };
        prop_assert!(out_ok.success());
        prop_assert!(!out_err.success());
        prop_assert!(!out_none.success());

        let mut r = ScriptedRunner::from_results(vec![
            exit_out(1, "stdout detail", ""),
            exit_out(1, "", "stderr detail"),
            ScriptStep::Error("spawn err".to_owned()),
        ]);
        let e1 = run_checked(&mut r, "git", &["status"], Path::new("."));
        let e2 = run_checked(&mut r, "git", &["status"], Path::new("."));
        let e3 = run_checked(&mut r, "git", &["status"], Path::new("."));
        prop_assert!(e1.is_err_and(|m| m.contains("stdout detail")));
        prop_assert!(e2.is_err_and(|m| m.contains("stderr detail")));
        prop_assert!(e3.is_err_and(|m| m.contains("spawn err")));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn run_with_runner_verifies_topology_ancestors_push_and_local_sync(
        pr in 1u32..500,
        old_sha in "1[0-9a-f]{39}",
        mid_sha in "2[0-9a-f]{39}",
        head_sha in "3[0-9a-f]{39}",
        other_sha in "4[0-9a-f]{39}",
    ) {
        let cwd = Path::new(".");
        let pr_arg = pr.to_string();
        let pr_resp = pr_json(pr, "main", "feat/work", &head_sha, "ci");
        let rules_resp = "[{\"type\":\"required_status_checks\",\"parameters\":{\"required_status_checks\":[{\"context\":\"ci\"}]}}]";
        let empty_runs = "{\"check_runs\":[]}";
        let empty_status = "{\"statuses\":[]}";

        // Public `run` and `run_and_print` fail closed on missing args without touching git/gh;
        // `SystemCommandRunner` executes `git --version` and rejects nonexistent binary.
        prop_assert!(run(cwd, &[]).is_err());
        let mut empty_runner = ScriptedRunner::from_results(Vec::new());
        prop_assert!(run_and_print(cwd, &[], &mut empty_runner).is_err());
        let mut sys = SystemCommandRunner::new(crate::domain::GateKind::NetworkHelper);
        let git_ver = sys.run("git", &["--version"], cwd);
        prop_assert!(git_ver.is_ok_and(|o| o.success()));
        #[cfg(unix)]
        {
            let env_out = sys.run("env", &[], cwd).map_err(TestCaseError::fail)?;
            prop_assert!(env_out.success());
            prop_assert!(
                !env_out.stdout.lines().any(|line| line.starts_with("CARGO_TARGET_DIR="))
            );
        }
        prop_assert!(sys.run("/nonexistent/binary-for-merge-pr", &[], cwd).is_err());

        // Helper building the common prefix up through private-ref fetch/peel (head) + is-ancestor.
        let remote_url = "https://github.com/org/repo.git\n";
        let empty_threads = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":0,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}"#;
        let base_steps = |pr_body: String, fetched_head: &str, is_anc_code: i32| -> Vec<ScriptStep> {
            vec![
                ok_out(pr_body),
                ok_out("org/repo\n"),
                ok_out(remote_url),      // git remote get-url --all
                ok_out(remote_url),      // git remote get-url --push --all
                ok_out(rules_resp),
                ok_out(empty_threads),   // gh api graphql reviewThreads
                ok_out(""),              // git fetch base -> private temp ref
                ok_out(&old_sha),        // rev-parse temp ref (base)
                ok_out(""),              // update-ref -d temp ref (base)
                ok_out(""),              // git fetch pr -> private temp ref
                ok_out(fetched_head),    // rev-parse temp ref (head)
                ok_out(""),              // update-ref -d temp ref (head)
                exit_out(is_anc_code, "", "merge-base err"),
                ok_out("false\n"),       // rev-parse --is-shallow-repository
            ]
        };

        // 1. Mismatched PR number in gh pr view response.
        let mut r = ScriptedRunner::from_results(vec![ok_out(pr_json(pr + 1, "main", "f", &head_sha, "ci"))]);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 2. Head moved between gh pr view and git fetch.
        let mut r = ScriptedRunner::from_results(base_steps(pr_resp.clone(), &other_sha, 0));
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 3. Base already at head SHA.
        let same_pr = pr_json(pr, "main", "feat/work", &old_sha, "ci");
        let mut r = ScriptedRunner::from_results(base_steps(same_pr, &old_sha, 0));
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 4. Not fast-forward (exit 1) and git merge-base error (exit 2).
        let mut r = ScriptedRunner::from_results(base_steps(pr_resp.clone(), &head_sha, 1));
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());
        let mut r = ScriptedRunner::from_results(base_steps(pr_resp.clone(), &head_sha, 2));
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 4b. Shallow repository (true, unexpected output, and command error) is rejected.
        for bad_shallow in [ok_out("true\n"), ok_out("maybe\n"), exit_out(1, "", "shallow err")] {
            let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
            steps.pop(); // replace default "false\n"
            steps.push(bad_shallow);
            let mut r = ScriptedRunner::from_results(steps);
            prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());
        }

        // 5. Redundant merge commit (parent A is ancestor of parent B, and parent B is ancestor of parent A) fails topology check.
        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{head_sha} {old_sha} {mid_sha}\n")));
        steps.push(ok_out(format!("{old_sha}\n"))); // rev-list --first-parent old_sha
        steps.push(ok_out(format!("{head_sha} {old_sha} {mid_sha}\n"))); // rev-list --first-parent --parents range
        steps.push(exit_out(0, "", "")); // parent_0 is ancestor of parent_1 -> redundant!
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{head_sha} {old_sha} {mid_sha}\n")));
        steps.push(ok_out(format!("{old_sha}\n")));
        steps.push(ok_out(format!("{head_sha} {old_sha} {mid_sha}\n")));
        steps.push(exit_out(1, "", ""));
        steps.push(exit_out(0, "", "")); // parent_1 is ancestor of parent_0 -> redundant!
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 5b. 3-parent octopus HEAD ([old_sha, mid_sha, other_sha]) fails immediately.
        let sib_oct = format!("6{}", &other_sha[1..]);
        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{head_sha} {old_sha} {mid_sha} {other_sha}\n")));
        steps.push(ok_out(format!("{old_sha}\n")));
        steps.push(ok_out(format!("{head_sha} {old_sha} {mid_sha} {other_sha}\n")));
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 5c. Buried 3-parent target-base octopus below HEAD fails after pairwise checks.
        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{mid_sha} {old_sha} {other_sha} {sib_oct}\n")));
        steps.push(ok_out(format!("{old_sha}\n")));
        steps.push(ok_out(format!("{head_sha} {mid_sha}\n{mid_sha} {old_sha} {other_sha} {sib_oct}\n")));
        for _ in 0..6 {
            steps.push(exit_out(1, "", ""));
        }
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 6. Direct/indirect foxtrot (`old_sha` absent from first-parent spine) AND interior foxtrot fail.
        let old_parent_sha = format!("7{}", &old_sha[1..]);
        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{head_sha} {mid_sha} {old_sha}\n")));
        steps.push(ok_out(format!("{old_sha}\n")));
        steps.push(ok_out(format!("{head_sha} {mid_sha} {old_sha}\n{mid_sha} {old_parent_sha}\n")));
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{mid_sha} {other_sha} {old_parent_sha}\n")));
        steps.push(ok_out(format!("{old_sha}\n{old_parent_sha}\n")));
        steps.push(ok_out(format!("{head_sha} {old_sha}\n")));
        steps.push(exit_out(1, "", ""));
        steps.push(exit_out(1, "", ""));
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 6b. Unlanded queue merge at HEAD ([mid_sha, other_sha] where mid_sha != old_sha) fails.
        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{head_sha} {mid_sha} {other_sha}\n")));
        steps.push(ok_out(format!("{old_sha}\n")));
        steps.push(ok_out(format!("{head_sha} {mid_sha} {other_sha}\n{mid_sha} {old_sha}\n")));
        steps.push(exit_out(1, "", ""));
        steps.push(exit_out(1, "", ""));
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 6c. Stacked target-base merge, chained queue Q2=[Q1,F2]->HEAD, buried stale merge, and off-spine merge fail.
        for (merges_out, base_fp, head_fp) in [
            (
                format!("{head_sha} {old_sha} {mid_sha}\n{mid_sha} {old_sha} {other_sha}\n"),
                format!("{old_sha}\n"),
                format!("{head_sha} {old_sha} {mid_sha}\n"),
            ),
            (
                format!("{mid_sha} {old_parent_sha} {other_sha}\n"),
                format!("{old_sha}\n{old_parent_sha}\n"),
                format!("{head_sha} {mid_sha}\n{mid_sha} {old_sha}\n"),
            ),
            (
                format!("{other_sha} {mid_sha} {sib_oct}\n{mid_sha} {old_sha} {old_parent_sha}\n"),
                format!("{old_sha}\n"),
                format!("{head_sha} {other_sha}\n{other_sha} {mid_sha} {sib_oct}\n{mid_sha} {old_sha} {old_parent_sha}\n"),
            ),
        ] {
            let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
            let is_two = merges_out.lines().count() == 2;
            steps.push(ok_out(merges_out));
            steps.push(ok_out(base_fp));
            steps.push(ok_out(head_fp));
            for _ in 0..(if is_two { 4 } else { 2 }) {
                steps.push(exit_out(1, "", ""));
            }
            let mut r = ScriptedRunner::from_results(steps);
            prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());
        }

        // 6d. Missing old_sha in rev-list --first-parent OR empty first-parent range fails closed.
        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{head_sha} {old_sha} {mid_sha}\n")));
        steps.push(ok_out(format!("{other_sha}\n")));
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{head_sha} {old_sha} {mid_sha}\n")));
        steps.push(ok_out(format!("{old_sha}\n")));
        steps.push(ok_out(""));
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 7. Dry-run succeeds with valid dag-chart sibling join + canonical HEAD merge, and
        //    rejects a buried target-base merge below HEAD even when its first parent is `old_sha`.
        let sib_sha = format!("5{}", &other_sha[1..]);
        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{mid_sha} {other_sha} {sib_sha}\n{head_sha} {old_sha} {mid_sha}\n")));
        steps.push(ok_out(format!("{old_sha}\n")));
        steps.push(ok_out(format!("{head_sha} {old_sha} {mid_sha}\n")));
        steps.push(exit_out(1, "", "")); // other not anc of sib
        steps.push(exit_out(1, "", "")); // sib not anc of other
        steps.push(exit_out(1, "", "")); // old not anc of mid
        steps.push(exit_out(1, "", "")); // mid not anc of old
        verify_feature_and_earlier_checks(
            steps, &pr_arg, rules_resp, [&head_sha, &mid_sha, &other_sha, &sib_sha],
        )?;

        let mut steps_buried = base_steps(pr_resp.clone(), &head_sha, 0);
        steps_buried.push(ok_out(format!("{mid_sha} {old_sha} {other_sha}\n")));
        steps_buried.push(ok_out(format!("{old_sha}\n")));
        steps_buried.push(ok_out(format!("{head_sha} {mid_sha}\n{mid_sha} {old_sha} {other_sha}\n")));
        steps_buried.push(exit_out(1, "", ""));
        steps_buried.push(exit_out(1, "", ""));
        let mut r_buried = ScriptedRunner::from_results(steps_buried);
        let buried_res = run_and_print(cwd, &[pr_arg.clone(), "--dry-run".to_owned()], &mut r_buried);
        prop_assert!(buried_res.is_err());

        // 8. Pre-push ref check fails closed when remote base, PR head, or same-repo PR branch is missing or moved.
        let pr_ref = format!("refs/pull/{pr}/head");
        let pr_branch_ref = "refs/heads/feat/work";
        let base_pr_label = format!("PR #{pr} base");
        let head_pr_label = format!("PR #{pr} head");
        let branch_pr_label = format!("PR #{pr} branch");
        let retry_hint = format!(
            "When its checks pass, run `cargo xtask pr merge {pr} --base main --remote origin` again."
        );
        for (ls_out, expected_needles) in [
            (
                format!("{head_sha}\t{pr_ref}\n{head_sha}\t{pr_branch_ref}\n"),
                ["no ref", base_pr_label.as_str()],
            ),
            (
                format!(
                    "{other_sha}\trefs/heads/main\n{head_sha}\t{pr_ref}\n{head_sha}\t{pr_branch_ref}\n"
                ),
                ["before you push.", base_pr_label.as_str()],
            ),
            (
                format!("{old_sha}\trefs/heads/main\n{head_sha}\t{pr_branch_ref}\n"),
                ["no ref", head_pr_label.as_str()],
            ),
            (
                format!(
                    "{old_sha}\trefs/heads/main\n{other_sha}\t{pr_ref}\n{head_sha}\t{pr_branch_ref}\n"
                ),
                [retry_hint.as_str(), "has a new head"],
            ),
            (
                format!("{old_sha}\trefs/heads/main\n{head_sha}\t{pr_ref}\n"),
                ["no ref", branch_pr_label.as_str()],
            ),
            (
                format!(
                    "{old_sha}\trefs/heads/main\n{head_sha}\t{pr_ref}\n{other_sha}\t{pr_branch_ref}\n"
                ),
                [retry_hint.as_str(), branch_pr_label.as_str()],
            ),
        ] {
            let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
            steps.push(ok_out("")); // no merges
            steps.push(ok_out(format!("{head_sha}\n"))); // rev-list
            steps.push(ok_out(empty_runs));
            steps.push(ok_out(empty_status));
            steps.push(ok_out(pr_resp.clone())); // refresh readiness before push
            steps.push(ok_out(empty_threads)); // refresh reviewThreads before push
            steps.push(ok_out(ls_out));
            let mut r = ScriptedRunner::from_results(steps);
            let res = run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r);
            prop_assert!(res.is_err_and(|m| expected_needles.iter().all(|n| m.contains(n))));
        }

        // 8b. Cross-repository (fork) live push succeeds without requiring refs/heads/<head_branch>.
        let porcelain_ff = format!(
            "To origin\n \t{head_sha}^{{commit}}:refs/heads/main\t{}..{}\nDone\n",
            &old_sha[..7],
            &head_sha[..7]
        );
        let fork_pr_resp = pr_json_with_cross_repo(pr, "main", "feat/work", &head_sha, "ci", true);
        let mut fork_steps = base_steps(fork_pr_resp.clone(), &head_sha, 0);
        fork_steps.push(ok_out(""));
        fork_steps.push(ok_out(format!("{head_sha}\n")));
        fork_steps.push(ok_out(empty_runs));
        fork_steps.push(ok_out(empty_status));
        fork_steps.push(ok_out(fork_pr_resp)); // refresh readiness before push
        fork_steps.push(ok_out(empty_threads)); // refresh reviewThreads before push
        fork_steps.push(ok_out(format!("{old_sha}\trefs/heads/main\n{head_sha}\t{pr_ref}\n")));
        fork_steps.push(ok_out(&porcelain_ff)); // git push (base-only lease)
        fork_steps.push(ok_out("")); // git fetch base
        fork_steps.push(exit_out(1, "", "")); // detached HEAD
        fork_steps.push(ok_out("")); // git worktree list --porcelain
        let mut r_fork = ScriptedRunner::from_results(fork_steps);
        let fork_out = run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r_fork)
            .map_err(TestCaseError::fail)?;
        prop_assert!(fork_out.is_cross_repository);

        // 9. Live push succeeds across all 4 local-sync outcomes (with both ref orderings):
        //    (a) detached HEAD -> local_branch_fast_forwarded = false
        //    (b) on a different local branch -> local_branch_fast_forwarded = false
        //    (c) on target branch but dirty working tree -> local_branch_fast_forwarded = false
        //    (d) on clean target branch -> git merge --ff-only -> local_branch_fast_forwarded = true
        for (idx, (branch_resp, status_resp, expected_ff)) in [
            (exit_out(1, "", ""), None, false),
            (ok_out("other-branch\n"), None, false),
            (ok_out("main\n"), Some(" M dirty.rs\n"), false),
            (ok_out("main\n"), Some(""), true),
        ]
        .into_iter()
        .enumerate()
        {
            let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
            steps.push(ok_out("")); // rev-list --merges
            steps.push(ok_out(format!("{head_sha}\n"))); // rev-list
            steps.push(ok_out(empty_runs));
            steps.push(ok_out(empty_status));
            steps.push(ok_out(pr_resp.clone())); // refresh readiness before push
            steps.push(ok_out(empty_threads)); // refresh reviewThreads before push
            let ls_all = if idx % 2 == 0 {
                format!(
                    "{old_sha}\trefs/heads/main\n{head_sha}\t{pr_ref}\n{head_sha}\t{pr_branch_ref}\n"
                )
            } else {
                format!(
                    "{head_sha}\t{pr_branch_ref}\n{head_sha}\t{pr_ref}\n{old_sha}\trefs/heads/main\n"
                )
            };
            steps.push(ok_out(ls_all)); // ls-remote unchanged
            steps.push(ok_out(&porcelain_ff)); // git push
            steps.push(ok_out("")); // git fetch --prune
            steps.push(branch_resp); // symbolic-ref
            if let Some(porcelain) = status_resp {
                steps.push(ok_out(porcelain)); // git status --porcelain
                if porcelain.is_empty() {
                    steps.push(ok_out("")); // git merge --ff-only
                }
            }
            steps.push(ok_out(format!("{head_sha}\n"))); // rev-parse head branch (merged)
            steps.push(ok_out(format!(
                "worktree /tmp/primary\nHEAD {old_sha}\nbranch refs/heads/main\n\nworktree /tmp/wt-1\nHEAD {head_sha}\nbranch {pr_branch_ref}\n"
            )));
            steps.push(ok_out("")); // git status --porcelain --untracked-files=normal
            let mut r = ScriptedRunner::from_results(steps);
            let outcome = run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r)
                .map_err(TestCaseError::fail)?;
            prop_assert_eq!(outcome.local_branch_fast_forwarded, expected_ff);
            prop_assert!(!outcome.dry_run);
        }

        // 10. Exhaustive fail-closed error propagation at every single command/parse step in the pipeline.
        let full_live_steps: Vec<ScriptStep> = vec![
            ok_out(pr_resp.clone()),                          // 0: gh pr view
            ok_out("org/repo\n"),                             // 1: gh repo view
            ok_out(remote_url),                               // 2: git remote get-url --all
            ok_out(remote_url),                               // 3: git remote get-url --push --all
            ok_out(rules_resp),                               // 4: gh api rules
            ok_out(empty_threads),                            // 5: gh api graphql reviewThreads
            ok_out(""),                                       // 6: git fetch base -> temp ref
            ok_out(&old_sha),                                 // 7: rev-parse temp ref (base)
            ok_out(""),                                       // 8: update-ref -d temp ref (base, fail-soft)
            ok_out(""),                                       // 9: git fetch pr -> temp ref
            ok_out(&head_sha),                                // 10: rev-parse temp ref (head)
            ok_out(""),                                       // 11: update-ref -d temp ref (head, fail-soft)
            exit_out(0, "", ""),                              // 12: is-ancestor base..head
            ok_out("false\n"),                                // 13: rev-parse --is-shallow-repository
            ok_out(format!("{head_sha} {old_sha} {mid_sha}\n")), // 14: rev-list --merges
            ok_out(format!("{old_sha}\n")),                   // 15: rev-list --first-parent old_sha
            ok_out(format!("{head_sha} {old_sha} {mid_sha}\n")), // 16: rev-list --first-parent --parents range
            exit_out(1, "", ""),                              // 17: is-ancestor p0..p1
            exit_out(1, "", ""),                              // 18: is-ancestor p1..p0
            ok_out(format!("{head_sha}\n{mid_sha}\n")),     // 19: rev-list range
            ok_out(empty_runs),                               // 20: ancestor check-runs
            ok_out(empty_status),                             // 21: ancestor status
            ok_out(r#"{"check_runs":[{"name":"ci","status":"completed","conclusion":"success"}]}"#),                              // 22: feature head check-runs
            ok_out(empty_status),                            // 23: feature head status
            ok_out(pr_resp.clone()),                          // 24: gh pr view refresh before push
            ok_out(empty_threads),                            // 25: gh api graphql reviewThreads refresh before push
            ok_out(format!(
                "{old_sha}\trefs/heads/main\n{head_sha}\t{pr_ref}\n{head_sha}\t{pr_branch_ref}\n"
            )),                                               // 26: ls-remote
            ok_out(&porcelain_ff),                            // 27: git push
            ok_out(""),                                       // 28: git fetch --prune
            ok_out("main\n"),                                 // 29: symbolic-ref
            ok_out(""),                                       // 30: git status --porcelain --untracked-files=normal
            ok_out(""),                                       // 31: git merge --ff-only
            exit_out(1, "", ""),                              // 32: rev-parse head branch (fail-soft)
            ok_out(""),                                       // 33: worktree list (fail-soft)
        ];

        // The unchanged script merges. The base has no recorded checks and needs none.
        let mut complete = ScriptedRunner::from_results(full_live_steps.clone());
        let outcome = run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut complete)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(outcome.ancestor_summary.zero_check, 1);
        prop_assert_eq!(outcome.ancestor_summary.green, 1);

        // Runner error at every fail-closed step index (excluding fail-soft temp ref cleanup 8, 11) fails closed.
        for fail_idx in 0..=31 {
            if matches!(fail_idx, 8 | 11) {
                continue;
            }
            let mut mutated = full_live_steps.clone();
            mutated[fail_idx] = ScriptStep::Error("injected failure".to_owned());
            let mut r = ScriptedRunner::from_results(mutated);
            let res = run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r);
            prop_assert!(res.is_err());
        }

        // Parse/validation errors on valid exit-0 outputs at each payload step fail closed.
        let moved_pr_resp = pr_json(pr, "main", "feat/work", &other_sha, "ci");
        let failed_rerun_pr_resp = pr_json(pr, "main", "feat/work", &head_sha, "other-check");
        let mirror_pr_resp = pr_resp.replace("org/repo", "evil/mirror");
        let status_only_pr_resp = pr_resp.replace(
            "{\"__typename\":\"CheckRun\",\"name\":\"ci\",\"status\":\"COMPLETED\",\"conclusion\":\"SUCCESS\"}",
            "{\"__typename\":\"StatusContext\",\"context\":\"ci\",\"state\":\"SUCCESS\"}",
        );
        let unresolved_threads = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":1,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"PRRT_1","isResolved":false,"isOutdated":false,"path":"src/lib.rs","line":10}]}}}}}"#.to_owned();
        for (idx, bad_payload) in [
            (0usize, "not-json".to_owned()),
            (1, "invalid-slug".to_owned()),
            (1, "other/repo\n".to_owned()),
            (2, "https://github.com/other/repo.git\n".to_owned()),
            (3, "https://github.com/other/repo.git\n".to_owned()),
            (4, "not-json".to_owned()),
            (5, "not-json".to_owned()),
            (5, unresolved_threads.clone()),
            (7, "not-a-sha".to_owned()),
            (10, "not-a-sha".to_owned()),
            (13, "true\n".to_owned()),
            (14, "not-a-sha".to_owned()),
            (15, "not-a-sha".to_owned()),
            (16, "not-a-sha".to_owned()),
            (19, "not-a-sha".to_owned()),
            (20, "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"failure\"}]}".to_owned()),
            (24, "not-json".to_owned()),
            (24, mirror_pr_resp),
            (24, moved_pr_resp),
            (24, failed_rerun_pr_resp),
            (24, status_only_pr_resp),
            (25, unresolved_threads),
            (26, "bad\trefs/heads/main\n".to_owned()),
            (27, format!("To origin\n=\t{head_sha}^{{commit}}:refs/heads/main\t[up to date]\nDone\n")),
        ] {
            let mut mutated = full_live_steps.clone();
            mutated[idx] = ok_out(bad_payload);
            let mut r = ScriptedRunner::from_results(mutated);
            let res = run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r);
            prop_assert!(res.is_err());
        }

        for push_err_step in [
            exit_out(1, "", "rejected"),
            exit_out(1, "!\tref\t[rejected] (stale info)", ""),
            exit_out(1, "!\tref\t[rejected] (stale info)", "atomic push failed"),
        ] {
            let mut mutated = full_live_steps.clone();
            mutated[27] = push_err_step;
            let mut r = ScriptedRunner::from_results(mutated);
            let res = run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r);
            prop_assert!(res.is_err());
        }

        // Readiness failure inside run_with_runner (wrong --base flag) fails closed.
        let mut r = ScriptedRunner::from_results(full_live_steps);
        let base_mismatch = run_with_runner(
            cwd,
            &[pr_arg, "--base=other".to_owned()],
            &mut r,
        );
        prop_assert!(base_mismatch.is_err());
    }
}

fn verify_feature_and_earlier_checks(
    mut steps: Vec<ScriptStep>,
    pr_arg: &str,
    rules_resp: &str,
    commits: [&str; 4],
) -> Result<(), TestCaseError> {
    let cwd = Path::new(".");
    let dry_args = [pr_arg.to_owned(), "--dry-run".to_owned()];
    let empty_runs = r#"{"check_runs":[]}"#;
    let empty_status = r#"{"statuses":[]}"#;
    let passing_ci =
        r#"{"check_runs":[{"name":"ci","status":"completed","conclusion":"success"}]}"#;
    let [head_sha, mid_sha, other_sha, sib_sha] = commits;

    let mut missing_feature = steps.clone();
    missing_feature.push(ok_out(head_sha));
    let mut runner = ScriptedRunner::from_results(missing_feature);
    let err = run_with_runner(cwd, &dry_args, &mut runner)
        .err()
        .ok_or_else(|| TestCaseError::fail("rev-list omitted the feature head"))?;
    prop_assert!(err.contains("did not include feature head") && err.contains(mid_sha), "{}", err);

    steps.push(ok_out(format!("{head_sha}\n{mid_sha}\n{other_sha}\n{sib_sha}\n")));
    let passing_status = r#"{"statuses":[{"context":"ci","state":"success"}]}"#;
    let skipped_helper = r#"{"check_runs":[{"name":"Fail-Fast Cancel (CI Gate)","status":"completed","conclusion":"skipped"}]}"#;
    steps.push(ok_out(passing_ci)); // base check runs
    steps.push(ok_out(empty_status)); // base status

    for (rules, runs, statuses) in [
        (rules_resp, passing_ci, empty_status),
        (rules_resp, empty_runs, passing_status),
        ("[]", passing_ci, empty_status),
    ] {
        let mut responses = steps.clone();
        responses[4] = ok_out(rules);
        responses.extend([
            ok_out(runs),
            ok_out(statuses), // feature head
            ok_out(empty_runs),
            ok_out(empty_status), // first intermediate commit
            ok_out(skipped_helper),
            ok_out(empty_status), // second intermediate commit
        ]);
        let mut runner = ScriptedRunner::from_results(responses.clone());
        let outcome = run_with_runner(cwd, &dry_args, &mut runner).map_err(TestCaseError::fail)?;
        prop_assert_eq!(outcome.ancestor_summary.checked, 4);
        prop_assert_eq!(outcome.ancestor_summary.green, 2);
        prop_assert_eq!(outcome.ancestor_summary.no_passing_gate, 1);
        prop_assert_eq!(outcome.ancestor_summary.zero_check, 1);
        prop_assert!(runner.responses.is_empty());
        let mut printing = ScriptedRunner::from_results(responses);
        prop_assert!(run_and_print(cwd, &dry_args, &mut printing).is_ok());
    }

    let unrelated = passing_ci.replace("\"ci\"", "\"other-check\"");
    let lint_only = passing_ci.replace("\"ci\"", "\"ci/lint\"");
    let two_rules =
        rules_resp.replace(r#"{"context":"ci"}"#, r#"{"context":"ci"},{"context":"ci/lint"}"#);
    let skipped = passing_ci.replace("success", "skipped");
    let running = passing_ci.replace("completed", "in_progress");
    let cancelled = passing_ci.replace("success", "cancelled");
    let failed = passing_ci.replace("success", "failure");
    let helper = passing_ci.replace("\"ci\"", "\"Fail-Fast Cancel (CI Gate)\"");
    let helper_status = passing_status.replace("\"ci\"", "\"Fail-Fast Cancel (CI Gate)\"");
    for (rules, runs, statuses, detail) in [
        (rules_resp, empty_runs, empty_status, "required check(s): `ci`."),
        (rules_resp, unrelated.as_str(), empty_status, "required check(s): `ci`."),
        (two_rules.as_str(), passing_ci, empty_status, "required check(s): `ci/lint`."),
        (two_rules.as_str(), lint_only.as_str(), empty_status, "required check(s): `ci`."),
        (rules_resp, skipped.as_str(), empty_status, "skipped"),
        (rules_resp, running.as_str(), empty_status, "in_progress"),
        (rules_resp, cancelled.as_str(), empty_status, "cancelled"),
        (rules_resp, failed.as_str(), empty_status, "failure"),
        ("[]", empty_runs, empty_status, "no passing checks"),
        ("[]", helper.as_str(), empty_status, "no passing checks"),
        ("[]", empty_runs, helper_status.as_str(), "no passing checks"),
    ] {
        let mut responses = steps.clone();
        responses[4] = ok_out(rules);
        responses.extend([ok_out(runs), ok_out(statuses)]);
        let mut runner = ScriptedRunner::from_results(responses);
        let err = run_with_runner(cwd, &dry_args, &mut runner)
            .err()
            .ok_or_else(|| TestCaseError::fail("feature head lacked a passing check"))?;
        prop_assert!(err.contains(mid_sha) && err.contains(detail), "{}", err);
        prop_assert!(runner.responses.is_empty());
    }

    steps.extend([
        ok_out(passing_ci),
        ok_out(empty_status), // feature head
        ok_out(cancelled),
        ok_out(empty_status), // earlier commit
    ]);
    let mut runner = ScriptedRunner::from_results(steps);
    let err = run_with_runner(cwd, &dry_args, &mut runner)
        .err()
        .ok_or_else(|| TestCaseError::fail("cancelled intermediate check must fail"))?;
    for detail in [other_sha, "ci", "cancelled", "gh run rerun", "rebase"] {
        prop_assert!(err.contains(detail), "{}", err);
    }
    prop_assert!(runner.responses.is_empty());

    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2))]

    #[test]
    fn prepare_candidate_and_cleanup_cover_all_paths(
        x_sha in "1[0-9a-f]{39}",
        f_sha in "2[0-9a-f]{39}",
        c_sha in "3[0-9a-f]{39}",
        x2_sha in "4[0-9a-f]{39}",
    ) {
        let cwd = Path::new(".");
        let x = FullGitSha::try_new(x_sha).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let f = FullGitSha::try_new(f_sha).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let c = FullGitSha::try_new(c_sha).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let x2 = FullGitSha::try_new(x2_sha).map_err(|e| TestCaseError::fail(e.to_string()))?;
        let main_br = GitBranchName::try_new("main".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let feat_br = GitBranchName::try_new("dkubb/add/feat".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let task = crate::domain::TaskId::try_new("T-APP".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;

        // 1. SystemCommandRunner::run_with_env & run_checked_with_timeout work on real `git --version`.
        let mut sys = SystemCommandRunner::new(crate::domain::GateKind::LocalHelper);
        let env_ver = sys.run_with_env("git", &["--version"], cwd, &[("SYMBIOTE_TEST", "1")]);
        prop_assert!(env_ver.is_ok_and(|o| o.success()));
        let to_ver = super::run_checked_with_timeout(
            &mut sys,
            "git",
            &["--version"],
            cwd,
            Duration::from_secs(5),
        );
        prop_assert!(to_ver.is_ok());
        let to_err = super::run_checked_with_timeout(
            &mut sys,
            "/nonexistent/binary-for-merge-pr-prop",
            &[],
            cwd,
            Duration::from_secs(5),
        );
        prop_assert!(to_err.is_err());

        // 1. Inherited `GIT_CONFIG_COUNT` parsing.
        prop_assert_eq!(super::inherited_git_config_count(None), 0);
        prop_assert_eq!(super::inherited_git_config_count(Some("bad")), 0);
        prop_assert_eq!(super::inherited_git_config_count(Some(" 3 ")), 3);

        // 2. Post-merge cleanup inspection (matching branch via ancestor + matching worktree + real dir_size_bytes + fork PR + fail-soft Errs).
        let tmp_wt = std::env::temp_dir().join(format!("sym-prop-cleanup-{}", std::process::id()));
        drop(std::fs::create_dir_all(tmp_wt.join("target")));
        drop(std::fs::write(tmp_wt.join("target/a.bin"), b"abcd"));
        let wt_porcelain = format!(
            "stray-header\nworktree /tmp/primary\nHEAD {x}\nbranch refs/heads/main\n\nworktree {}\nHEAD {f}\nbranch refs/heads/dkubb/add/feat\n\nworktree /tmp/main-linked\nHEAD {c}\nbranch refs/heads/main\n\nworktree /tmp/bare-wt\nbare\n\nworktree /tmp/unmerged-feat\nHEAD {x2}\nbranch refs/heads/dkubb/add/feat\n\nworktree /tmp/unmatched\nHEAD {x2}\ndetached\n",
            tmp_wt.display()
        );
        let mut r_clean = ScriptedRunner::from_results(vec![
            ok_out(format!("{f}\n")),     // rev-parse head branch (not equal to c -> checks ancestor)
            exit_out(0, "", ""),          // is-ancestor(f, c) == true (for removable_branch)
            ok_out(wt_porcelain),         // worktree list --porcelain
            exit_out(0, "", ""),          // is-ancestor(f, c) == true (for tmp_wt)
            ok_out(""),                   // git status --porcelain clean (for tmp_wt)
            exit_out(1, "", ""),          // is-ancestor(x2, c) == false (for /tmp/unmerged-feat -> skipped!)
        ]);
        let report = inspect_post_merge_cleanup(&mut r_clean, cwd, &main_br, &feat_br, false, &c);
        prop_assert_eq!(report.removable_branch, Some(feat_br.clone()));
        prop_assert_eq!(report.removable_worktrees.len(), 1);
        prop_assert_eq!(report.removable_worktrees[0].target_bytes, 4);
        drop(std::fs::remove_dir_all(&tmp_wt));

        // Base-branch linked worktrees MUST NOT be reported; fork PRs never report branch-name matches;
        // detached worktree at `c` IS reported when clean, skipped when dirty or status errors.
        let mut r_fork_clean = ScriptedRunner::from_results(vec![
            ok_out(format!(
                "worktree /tmp/primary\nHEAD {x}\nbranch refs/heads/main\n\nworktree /tmp/base-wt\nHEAD {c}\nbranch refs/heads/main\n\nworktree /tmp/detached-ok\nHEAD {c}\ndetached\n\nworktree /tmp/detached-dirty\nHEAD {c}\ndetached\n\nworktree /tmp/detached-err\nHEAD {c}\ndetached\n\nworktree /tmp/detached-spawn-err\nHEAD {c}\ndetached\n"
            )),
            ok_out(""),
            ok_out("?? dirty.txt\n"),
            exit_out(1, "", "status err"),
            ScriptStep::Error("status spawn err".to_owned()),
        ]);
        let fork_rep =
            inspect_post_merge_cleanup(&mut r_fork_clean, cwd, &main_br, &feat_br, true, &c);
        prop_assert_eq!(fork_rep.removable_branch, None);
        prop_assert_eq!(fork_rep.removable_worktrees.len(), 1);
        prop_assert_eq!(fork_rep.removable_worktrees[0].path.as_path(), Path::new("/tmp/detached-ok"));

        // Non-existent repo_root covers fallback in `normalized_worktree_path`, and matching repo_root is skipped.
        let fake_root = Path::new("/nonexistent-sym-prop-root");
        let mut r_same_root = ScriptedRunner::from_results(vec![ok_out(format!(
            "worktree /tmp/primary\nHEAD {x}\nbranch refs/heads/main\n\nworktree /nonexistent-sym-prop-root\nHEAD {c}\ndetached\n"
        ))]);
        let self_rep =
            inspect_post_merge_cleanup(&mut r_same_root, fake_root, &main_br, &main_br, false, &c);
        prop_assert!(self_rep.removable_worktrees.is_empty());

        let mut r_clean_err = ScriptedRunner::from_results(vec![
            ScriptStep::Error("rp err".to_owned()),
            ScriptStep::Error("wt err".to_owned()),
        ]);
        prop_assert_eq!(
            inspect_post_merge_cleanup(&mut r_clean_err, cwd, &main_br, &feat_br, false, &c),
            PostMergeCleanupReport::default()
        );
        let mut r_clean_bad = ScriptedRunner::from_results(vec![
            ok_out("not-a-sha\n"),
            exit_out(1, "", "wt fail"),
        ]);
        prop_assert_eq!(
            inspect_post_merge_cleanup(&mut r_clean_bad, cwd, &main_br, &feat_br, false, &c),
            PostMergeCleanupReport::default()
        );
        let mut r_clean_missing = ScriptedRunner::from_results(vec![
            exit_out(1, "", ""),
            ok_out(""),
        ]);
        prop_assert_eq!(
            inspect_post_merge_cleanup(&mut r_clean_missing, cwd, &main_br, &feat_br, false, &c),
            PostMergeCleanupReport::default()
        );
        let mut r_clean_not_anc = ScriptedRunner::from_results(vec![
            ok_out(format!("{x2}\n")),
            exit_out(1, "", ""),
            ok_out(""),
        ]);
        prop_assert_eq!(
            inspect_post_merge_cleanup(&mut r_clean_not_anc, cwd, &main_br, &feat_br, false, &c),
            PostMergeCleanupReport::default()
        );

        // 3. `prepare_integration_candidate`: target-contains-feature, already-contains, clean merge with Task trailer, conflict, and error paths.
        let plan_ok = "tasks:\n- id: T-APP\n";
        let req = PrepareCandidateRequest {
            target_sha: x.clone(),
            target_label: "main".to_owned(),
            feature_head_sha: f.clone(),
            head_branch: feat_br.clone(),
            task_id: task.clone(),
        };
        let bad_label_req = PrepareCandidateRequest {
            target_label: "bad label.".to_owned(),
            ..req.clone()
        };
        let mut r_bad_msg = ScriptedRunner::from_results(vec![
            exit_out(1, "", ""),
            exit_out(1, "", ""),
            ok_out(format!("{x}\0")),
            ok_out(plan_ok),
            ok_out(""),
        ]);
        prop_assert!(prepare_integration_candidate(&mut r_bad_msg, cwd, &bad_label_req).is_err());
        let unknown_task_req = PrepareCandidateRequest {
            task_id: crate::domain::TaskId::try_new("T-DELIBERATELY-UNKNOWN-TASK".to_owned())
                .map_err(|e| TestCaseError::fail(e.to_string()))?,
            ..req.clone()
        };
        let mut r_unknown_task = ScriptedRunner::from_results(vec![
            exit_out(1, "", ""),
            exit_out(0, "", ""),
            ok_out(plan_ok),
            ok_out(""),
        ]);
        prop_assert!(prepare_integration_candidate(&mut r_unknown_task, cwd, &unknown_task_req).is_err());
        let mut r_already = ScriptedRunner::from_results(vec![exit_out(0, "", "")]);
        prop_assert_eq!(
            prepare_integration_candidate(&mut r_already, cwd, &req),
            Ok(PrepareCandidateOutcome::TargetAlreadyContainsFeature { target_sha: x.clone() })
        );

        let mut r_ff = ScriptedRunner::from_results(vec![
            exit_out(1, "", ""),
            exit_out(0, "", ""),
            ok_out("tasks: []\n"),
            ok_out("docs/plan-archive.yaml\n"),
            ok_out(plan_ok),
        ]);
        prop_assert_eq!(
            prepare_integration_candidate(&mut r_ff, cwd, &req),
            Ok(PrepareCandidateOutcome::FeatureAlreadyContainsTarget { candidate_sha: f.clone() })
        );

        let mut r_merge = ScriptedRunner::from_results(vec![
            exit_out(1, "", ""),             // is-ancestor(F, X) false
            exit_out(1, "", ""),             // is-ancestor(X, F) false
            ok_out(format!("{x}\0")),        // merge-tree exit 0
            ok_out(plan_ok),                 // show <tree>:plan.yaml
            ok_out(""),                      // ls-tree --name-only <tree> -- docs/plan-archive.yaml absent
            ok_out("1700000000\n\n1700000010\n"), // show -s --format=%ct
            ok_out(format!("{c}\n")),        // commit-tree
        ]);
        prop_assert_eq!(
            prepare_integration_candidate(&mut r_merge, cwd, &req),
            Ok(PrepareCandidateOutcome::MergeCommitCreated { candidate_sha: c.clone() })
        );

        let mut r_conf = ScriptedRunner::from_results(vec![
            exit_out(1, "", ""),
            exit_out(1, "", ""),
            exit_out(1, &format!("{x}\0conflict.rs\0\0CONFLICT\0"), ""),
        ]);
        prop_assert_eq!(
            prepare_integration_candidate(&mut r_conf, cwd, &req),
            Ok(PrepareCandidateOutcome::Conflict { conflicting_files: vec!["conflict.rs".to_owned()] })
        );

        for bad_steps in [
            vec![],
            vec![exit_out(1, "", "")],
            vec![exit_out(1, "", ""), exit_out(0, "", "")],
            vec![exit_out(1, "", ""), exit_out(0, "", ""), ok_out("not: [valid")],
            vec![exit_out(1, "", ""), exit_out(0, "", ""), ok_out(plan_ok)],
            vec![exit_out(1, "", ""), exit_out(0, "", ""), ok_out(plan_ok), exit_out(1, "", "ls-tree err")],
            vec![exit_out(1, "", ""), exit_out(0, "", ""), ok_out(plan_ok), ok_out("docs/plan-archive.yaml\n")],
            vec![exit_out(1, "", ""), exit_out(0, "", ""), ok_out(plan_ok), ok_out("docs/plan-archive.yaml\n"), ok_out("not: [valid")],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), exit_out(128, "", "fatal")],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), ok_out("not-a-sha\0")],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), ok_out(format!("{x}\0"))],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), ok_out(format!("{x}\0")), ok_out(plan_ok), ok_out(""), exit_out(1, "", "show fail")],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), ok_out(format!("{x}\0")), ok_out(plan_ok), ok_out(""), ok_out("not-a-ts\n")],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), ok_out(format!("{x}\0")), ok_out(plan_ok), ok_out(""), ok_out("  \n")],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), ok_out(format!("{x}\0")), ok_out(plan_ok), ok_out(""), ok_out("10\n")],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), ok_out(format!("{x}\0")), ok_out(plan_ok), ok_out(""), ok_out("10\n"), exit_out(1, "", "ct fail")],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), ok_out(format!("{x}\0")), ok_out(plan_ok), ok_out(""), ok_out("10\n"), ok_out("bad-commit\n")],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), exit_out(1, "bad-tree\0a.rs\0\0", "")],
            vec![exit_out(1, "", ""), exit_out(1, "", ""), ScriptStep::Error("spawn".to_owned())],
        ] {
            let mut r_bad = ScriptedRunner::from_results(bad_steps);
            prop_assert!(prepare_integration_candidate(&mut r_bad, cwd, &req).is_err());
        }

        // OS nonce reader failure + distinctness in property suite too.
        prop_assert!(super::read_os_nonce_from(Path::new("/nonexistent/symbiote-nonce")).is_err());
        prop_assert!(super::read_os_nonce_from(Path::new("/dev/null")).is_err());
        let mut empty_r = ScriptedRunner::from_results(vec![]);
        prop_assert!(super::run_with_verified_remote_from(&mut empty_r, cwd, "https://github.com/org/repo.git", &["ls-remote", "__symbiote_verified"], Path::new("/dev/null")).is_err());
        // 6. `--prepare` CLI mode in `run_and_print`: fast-forward, target-contains-feature, merge created, conflict, topology errors, runner error, and invalid flags.
        let mut r_p_err = ScriptedRunner::from_results(vec![]);
        prop_assert!(run_and_print(
            cwd,
            &["--prepare".to_owned(), x.as_str().to_owned(), f.as_str().to_owned(), "dkubb/add/feat".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
            &mut r_p_err,
        ).is_err());
        let mut r_p_ff = ScriptedRunner::from_results(vec![exit_out(1, "", ""), exit_out(0, "", ""), ok_out(plan_ok), ok_out(""), ok_out("false\n"), ok_out("")]);
        prop_assert!(run_and_print(
            cwd,
            &[
                "--prepare".to_owned(),
                x.as_str().to_owned(),
                f.as_str().to_owned(),
                "dkubb/add/feat".to_owned(),
                "--target-label".to_owned(),
                "main".to_owned(),
                "--task".to_owned(),
                "T-APP".to_owned(),
            ],
            &mut r_p_ff,
        ).is_ok());
        let mut r_p_ff_topo_err = ScriptedRunner::from_results(vec![exit_out(1, "", ""), exit_out(0, "", ""), ok_out(plan_ok), ok_out(""), ok_out("true\n")]);
        prop_assert!(run_and_print(
            cwd,
            &["--prepare".to_owned(), x.as_str().to_owned(), f.as_str().to_owned(), "dkubb/add/feat".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
            &mut r_p_ff_topo_err,
        ).is_err());
        let mut r_p_am = ScriptedRunner::from_results(vec![exit_out(0, "", "")]);
        prop_assert!(run_and_print(
            cwd,
            &["--prepare".to_owned(), x.as_str().to_owned(), f.as_str().to_owned(), "dkubb/add/feat".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
            &mut r_p_am,
        ).is_ok());
        let mut r_p_mk = ScriptedRunner::from_results(vec![
            exit_out(1, "", ""),
            exit_out(1, "", ""),
            ok_out(format!("{x}\0")),
            ok_out(plan_ok),
            ok_out(""),
            ok_out("10\n"),
            ok_out(format!("{c}\n")),
            ok_out("false\n"),
            ok_out(""),
        ]);
        prop_assert!(run_and_print(
            cwd,
            &["--prepare".to_owned(), x.as_str().to_owned(), f.as_str().to_owned(), "dkubb/add/feat".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
            &mut r_p_mk,
        ).is_ok());
        let mut r_p_mk_topo_err = ScriptedRunner::from_results(vec![
            exit_out(1, "", ""),
            exit_out(1, "", ""),
            ok_out(format!("{x}\0")),
            ok_out(plan_ok),
            ok_out(""),
            ok_out("10\n"),
            ok_out(format!("{c}\n")),
            ok_out("true\n"),
        ]);
        prop_assert!(run_and_print(
            cwd,
            &["--prepare".to_owned(), x.as_str().to_owned(), f.as_str().to_owned(), "dkubb/add/feat".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
            &mut r_p_mk_topo_err,
        ).is_err());
        let mut r_p_conf = ScriptedRunner::from_results(vec![
            exit_out(1, "", ""),
            exit_out(1, "", ""),
            exit_out(1, &format!("{x}\0a.rs\0\0CONFLICT\0"), ""),
        ]);
        prop_assert!(run_and_print(
            cwd,
            &["--prepare".to_owned(), x.as_str().to_owned(), f.as_str().to_owned(), "dkubb/add/feat".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
            &mut r_p_conf,
        ).is_err());
        for bad_prep in [
            vec!["--prepare".to_owned()],
            vec!["--prepare".to_owned(), x.as_str().to_owned(), f.as_str().to_owned(), "feat".to_owned()],
            vec!["--prepare".to_owned(), "--target-label".to_owned()],
            vec!["--prepare".to_owned(), "--target-label".to_owned(), " ".to_owned(), x.as_str().to_owned(), f.as_str().to_owned(), "feat".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
            vec!["--prepare".to_owned(), "--task".to_owned()],
            vec!["--prepare".to_owned(), "--task".to_owned(), "bad id".to_owned(), x.as_str().to_owned(), f.as_str().to_owned(), "feat".to_owned()],
            vec!["--prepare".to_owned(), "--unknown".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
            vec!["--prepare".to_owned(), "bad".to_owned(), f.as_str().to_owned(), "feat".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
            vec!["--prepare".to_owned(), x.as_str().to_owned(), "bad".to_owned(), "feat".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
            vec!["--prepare".to_owned(), x.as_str().to_owned(), f.as_str().to_owned(), "bad..branch".to_owned(), "--task".to_owned(), "T-APP".to_owned()],
        ] {
            let mut r_bad = ScriptedRunner::from_results(vec![]);
            prop_assert!(run_and_print(cwd, &bad_prep, &mut r_bad).is_err());
        }
    }
}

use super::line_fixture;

fn line_report(script: &mut line_fixture::LineScript) -> Result<String, String> {
    let base = GitBranchName::try_new("main".to_owned()).map_err(|err| err.to_string())?;
    super::show_merge_line(
        &mut crate::merge_pr::test_runner::TestRunner(script),
        Path::new("."),
        &base,
        &super::parse_remote(None)?,
    )
}

fn line_sha(value: u32) -> String {
    format!("{value:040x}")
}

const LINE_FAILURE: &str = r#"{"total_count":1,"check_runs":[{"id":1,"name":"optional","status":"completed","conclusion":"failure"}]}"#;

proptest! {
    #[test]
    fn show_line_stacks_generated_prs_on_the_last_kept_commit(
        first in 1..1000u32, count in 4..10u32, rotate in 0..100usize, reverse in any::<bool>(), queue_case in 0..5u8,
    ) {
        use line_fixture::{GREEN, LineScript, NO_STATUS, OBJECTS, RULES, output, pull};

        let base = line_sha(1000);
        let heads: Vec<_> = (0..count).map(|offset| line_sha(offset + 1100)).collect();
        let features: Vec<_> = (0..count).map(|offset| line_sha(offset + 1200)).collect();
        let mut order: Vec<_> = (0..heads.len()).collect();
        order.rotate_left(rotate % heads.len());
        if reverse {
            order.reverse();
        }
        let numbers: Vec<_> = (first..first + count).collect();
        let rows: Vec<_> = order.iter().map(|&idx| pull(numbers[idx], &heads[idx], false)).collect();
        let mut script = LineScript::new();
        script.scan(&base, &rows, RULES);
        let shas: Vec<_> = std::iter::once(base.as_str()).chain(heads.iter().map(String::as_str)).collect();
        script.fetch(&shas, 0);
        for idx in order {
            let head = &heads[idx];
            if idx < 2 {
                let parent = if idx == 0 { &base } else if matches!(queue_case, 1 | 4) { &heads[0] } else { &heads[2] };
                script.inspect(&base, head, &format!("{parent} {}\0Merge feature-{} onto main\0{}\0T-APP\n",
                    features[idx], numbers[idx], idx + 1));
                script.contains(&base, &features[idx], 1);
                script.checks(
                    &features[idx], GREEN, r#"{"state":"pending","total_count":0,"statuses":[]}"#,
                );
                let build = match (idx, queue_case) {
                    (0, 3) => r#"{"check_runs":[]}"#,
                    (1, 1) => LINE_FAILURE,
                    (1, 4) => r#"{"check_runs":[{"name":"CI Gate","status":"completed","conclusion":"cancelled"}]}"#,
                    _ => GREEN,
                };
                script.checks(head, build, r#"{"state":"success","statuses":[]}"#);
            } else {
                script.inspect(&base, head, "\0Feature\0\0");
                script.checks(head, GREEN, NO_STATUS);
            }
        }
        script.base(&base);
        script.objects(OBJECTS);
        let mut target = heads[0].clone();
        let mut expected = vec![if queue_case == 3 {
            format!("Wait on PR #{first}.")
        } else {
            format!("Fast-forward main to {target} from PR #{first}.")
        }];
        let mut predecessor = first;
        for idx in 1..count {
            let number = first + idx;
            let feature = if idx == 1 { &features[1] } else { &heads[idx as usize] };
            let tree = line_sha(1300 + idx);
            let commit = line_sha(1400 + idx);
            if idx == 1 && queue_case == 1 {
                expected.push(format!("Take PR #{number} out of line because its build failed."));
            } else if idx == 1 && queue_case == 4 {
                expected.push(format!("Take PR #{number} out of line because its build was cancelled or skipped."));
            } else if idx == 1 && queue_case == 2 {
                script.tree(&target, feature, output(1, &format!("{tree}\0file\0\0")));
                expected.push(format!("Take PR #{number} out of line because it does not merge cleanly."));
            } else if idx == 2 {
                // Git names no file when it cannot tell where a directory moved.
                let file = if reverse { "file" } else { "" };
                script.tree(&target, feature, output(1, &format!("{tree}\0{file}\0\0")));
                expected.push(format!("PR #{number} cannot join the line because it does not merge cleanly."));
            } else {
                script.tree(&target, feature, output(0, &format!("{tree}\0")));
                script.commit(&target, feature, &tree, output(0, &commit));
                let action = if idx == 1 { "Restack" } else { "Join" };
                expected.push(format!("{action} PR #{number} on PR #{predecessor}."));
                predecessor = number;
                target = commit;
            }
        }
        let report = line_report(&mut script).map_err(TestCaseError::fail)?;
        prop_assert!(report.contains("\nCannot join yet\n  No other ready PRs.\n\nNext steps\n"));
        let (_, steps) = report.split_once("\nNext steps\n").ok_or_else(|| TestCaseError::fail("missing steps"))?;
        prop_assert_eq!(steps.lines().map(str::trim).collect::<Vec<_>>(), expected);
        prop_assert!(script.scratch.is_some());
        prop_assert!(script.finished());
    }

    #[test]
    fn show_line_filters_generated_rows_and_retries_inconsistent_reads(
        first in 1..1000u32, retries in 0..=3usize, race in 0..4u8,
    ) {
        use line_fixture::{GREEN, LineScript, NO_STATUS, RULES, pull};
        use serde_json::json;

        let base = line_sha(1000);
        let changed = line_sha(1001);
        let head = line_sha(1002);
        let mut script = LineScript::new();
        for _ in 0..retries {
            match race {
                0 => {
                    script.scan(&base, &[], RULES);
                    script.base(&changed);
                }
                1 => {
                    script.scan(&base, &[pull(first, &head, false)], RULES);
                    script.fetch(&[&base, &head], 128);
                }
                _ => {
                    script.scan(&base, &[pull(first, &head, false)], RULES);
                    script.fetch(&[&base, &head], 0);
                    script.inspect(&base, &head, "\0Feature\0\0");
                    if race == 2 {
                        script.checks(&head, r#"{"total_count":1,"check_runs":[]}"#, NO_STATUS);
                    } else {
                        script.checks(&head, GREEN, r#"{"state":"pending","total_count":1,"statuses":[]}"#);
                    }
                }
            }
        }
        if retries == 3 {
            let error = line_report(&mut script).err().ok_or_else(|| TestCaseError::fail("expected exhausted retries"))?;
            prop_assert!(error.contains("after 3 attempts"));
            prop_assert!(script.finished());
            return Ok(());
        }

        let feature = line_sha(1003);
        let draft = line_sha(1004);
        let other = line_sha(1005);
        let landed = line_sha(1006);
        let mut fork = pull(first, "ignored fork", false);
        fork["head"]["repo"]["full_name"] = json!("fork/repo");
        let mut closed = pull(first + 1, &other, false);
        closed["state"] = json!("closed");
        let mut retargeted = pull(first + 2, &other, false);
        retargeted["base"]["ref"] = json!("release");
        script.scan(&base, &[fork, pull(first, &head, true), pull(first, "ignored duplicate", false),
            closed, retargeted, pull(first + 3, &draft, false), pull(first + 4, &landed, true)], RULES);
        script.fetch(&[&base, &head, &other, &draft, &landed], 0);
        script.inspect(&base, &head, &format!("{base} {feature}\0Merge feature-{first} onto main\x001\0T-APP\n"));
        script.contains(&base, &feature, 1);
        script.checks(&feature, GREEN, NO_STATUS);
        script.checks(&head, GREEN, NO_STATUS);
        for _ in 0..2 {
            script.inspect(&base, &other, "\0Feature\0\0");
        }
        let draft_number = first + 3;
        script.inspect(&base, &draft, &format!("{base} {feature}\0Merge feature-{draft_number} onto main\x002\0T-APP"));
        script.contains(&base, &feature, 1);
        script.checks(&feature, LINE_FAILURE, NO_STATUS);
        script.checks(&draft, GREEN, NO_STATUS);
        if race.is_multiple_of(2) {
            script.contains(&base, &landed, 0);
        } else {
            let number = first + 4;
            script.inspect(&base, &landed, &format!("{base} {feature}\0Merge feature-{number} onto main\x003\0T-APP"));
            script.contains(&base, &feature, 0);
        }
        script.base(&base);
        let result = line_report(&mut script).map_err(TestCaseError::fail)?;
        let not_ready = format!("Take PR #{first} out of line because it is not ready.");
        let feature_failed = format!("Take PR #{} out of line because its feature build failed, was cancelled or was skipped.", first + 3);
        prop_assert!(result.contains(&not_ready));
        prop_assert!(result.contains(&feature_failed));
        prop_assert!(script.finished());
    }
}

proptest! {
    #[test]
    fn show_line_rejects_untrustworthy_build_data_and_failed_trials(
        first in 1..1000u32, problem in 0..17u8,
    ) {
        use line_fixture::{GREEN, LineScript, NO_STATUS, OBJECTS, RULES, output, pull};

        let base = line_sha(1000);
        let head = line_sha(1001);
        let tree = line_sha(1002);
        let mut script = LineScript::new();
        if problem == 13 {
            script.scan(&base, &[], RULES);
            script.base(&base);
            let mut args = vec!["--show-line".to_owned()];
            if first.is_multiple_of(2) {
                args.push("--base=main".to_owned());
            }
            run_and_print(Path::new("."), &args, &mut script).map_err(TestCaseError::fail)?;
            prop_assert!(script.finished());
            return Ok(());
        }
        script.scan(&base, &[pull(first, &head, false)], if problem == 0 { "[]" } else { RULES });
        if problem > 0 {
            script.fetch(&[&base, &head], 0);
            script.contains(&base, &head, if problem == 2 { 128 } else { 1 });
            if problem != 2 {
                script.head(&head, if problem == 1 { "bad git output" } else { "\0Feature\0\0" });
            }
        }
        if problem > 2 {
            let runs = if problem == 3 { r#"{"total_count":1,"check_runs":[]}"# } else { GREEN };
            let status = match problem {
                4 => r#"{"total_count":1,"statuses":[]}"#,
                15 => r#"{"state":"pending","total_count":1,"statuses":[{"context":"optional","state":"success"}]}"#,
                16 => r#"{"state":"success","total_count":1,"statuses":[{"context":"optional","state":"success"}]}"#,
                _ => NO_STATUS,
            };
            script.checks(&head, runs, status);
            if matches!(problem, 3 | 4) { script.scan(&base, &[], "[]"); }
        }
        if problem > 4 {
            script.base(&base);
        }
        if problem > 4 && problem != 15 {
            script.objects(match problem {
                5 => "relative",
                6 => "/tmp/first\n/tmp/second",
                _ => OBJECTS,
            });
        }
        if problem == 14 {
            script.common_history(&base, &head, 1);
        } else if problem > 6 && problem != 15 {
            script.tree(&base, &head, match problem {
                7 => output(128, ""),
                8 => output(1, "invalid conflict"),
                9 => output(0, "invalid tree"),
                _ => output(0, &format!("{tree}\0")),
            });
        }
        if matches!(problem, 10..=12 | 16) {
            script.commit(&base, &head, &tree, match problem { 10 => output(128, ""), 11 => output(0, "invalid commit"), _ => output(0, &tree) });
        }
        if matches!(problem, 12 | 14..=16) {
            let text = line_report(&mut script).map_err(TestCaseError::fail)?;
            let expected = match problem {
                14 => format!("PR #{first} cannot join the line because it does not merge cleanly."),
                15 => format!("Cannot join yet\n  PR #{first} — feature {head} (running)\n\nNext steps\n  No steps."),
                _ => format!("Join PR #{first} on main."),
            };
            prop_assert!(text.contains(&expected));
        } else {
            prop_assert!(line_report(&mut script).is_err());
        }
        prop_assert!(script.finished());
    }

    #[test]
    fn show_line_classifies_generated_check_and_status_snapshots(
        (status, conclusion, run_state) in prop::sample::select(vec![
            ("completed", "success", crate::merge_line::BuildState::Passed),
            ("completed", "failure", crate::merge_line::BuildState::Failed),
            ("completed", "cancelled", crate::merge_line::BuildState::Cancelled),
            ("completed", "skipped", crate::merge_line::BuildState::Cancelled),
            ("completed", "neutral", crate::merge_line::BuildState::Failed),
            ("completed", "", crate::merge_line::BuildState::Missing),
            ("queued", "", crate::merge_line::BuildState::Running),
            ("future", "", crate::merge_line::BuildState::Missing),
        ]),
        context_state in prop::sample::select(vec!["success", "failure", "error", "pending", "expected", "unknown"]),
        reverse in any::<bool>(),
        optional in any::<bool>(),
    ) {
        use crate::merge_line::BuildState;
        use serde_json::json;
        use super::LineCommit;

        let run_name = if optional { " optional " } else { " check " };
        let context_name = if optional { " check " } else { " other " };
        let required = BTreeSet::from(["check".to_owned()]);
        let mut rows = [
            json!({"id":1,"name":run_name,"status":status,"conclusion":conclusion}),
            json!({"id":2,"name":"Fail-Fast Cancel (CI Gate)","status":"completed","conclusion":"skipped"}),
        ];
        if reverse {
            rows.reverse();
        }
        let context = json!({"context":context_name,"state":context_state});
        let status_state = match context_state {
            "success" => BuildState::Passed,
            "failure" | "error" => BuildState::Failed,
            "pending" => BuildState::Running,
            _ => BuildState::Missing,
        };
        let has_required = if optional { status_state == BuildState::Passed } else { run_state == BuildState::Passed };
        let coverage_state = if has_required { BuildState::Passed } else { BuildState::Missing };
        let expected = run_state.max(status_state).max(coverage_state);
        let runs: Vec<_> = serde_json::from_value(json!(rows)).map_err(|err| TestCaseError::fail(err.to_string()))?;
        for kind in [LineCommit::FeatureHead, LineCommit::Merge] {
            let statuses: Vec<_> = serde_json::from_value(json!([context])).map_err(|err| TestCaseError::fail(err.to_string()))?;
            prop_assert_eq!(super::summarize_line_build(&required, &runs, &statuses, kind), expected);
        }
    }

    #[test]
    fn passed_line_builds_are_accepted_by_merge_pr(
        number in 1..1000u32,
        name in prop::sample::select(vec!["optional", "Merge Conflict Gate", "Fail-Fast Cancel (CI Gate)"]),
        status in prop::sample::select(vec!["completed", "completed", "completed", "queued", "future"]),
        conclusion in prop::sample::select(vec!["success", "failure", "skipped", "cancelled", "neutral", ""]),
        context_state in prop::sample::select(vec!["success", "pending", "failure", "error", "unknown"]),
        with_later_pass in any::<bool>(),
        required_extra in any::<bool>(),
        reverse in any::<bool>(),
    ) {
        use crate::merge_line::BuildState;
        use serde_json::json;
        use super::LineCommit;

        let sha = line_sha(number);
        let commit = parse_fetched_sha(&sha, "test head").map_err(TestCaseError::fail)?;
        let base = GitBranchName::try_new("main".to_owned()).map_err(|err| TestCaseError::fail(err.to_string()))?;
        let mut required = BTreeSet::from(["ci".to_owned()]);
        if required_extra {
            required.insert(name.to_owned());
        }

        let green = json!({"id":1,"name":"ci","status":"completed","conclusion":"success"});
        let mut extra_runs = vec![green.clone(), json!({"id":2,"name":name,"status":status,"conclusion":conclusion})];
        if with_later_pass {
            extra_runs.push(json!({"id":3,"name":name,"status":"completed","conclusion":"success"}));
        }
        if reverse {
            extra_runs.reverse();
        }
        let extra_status = json!({"context":name,"state":context_state});
        // Vary the check runs and status contexts separately so one rejection
        // cannot hide a regression in how the other is classified.
        for (rows, contexts) in [(extra_runs, vec![]), (vec![green], vec![extra_status])] {
            let runs_json = json!({"check_runs":rows});
            let statuses_json = json!({"statuses":contexts});
            let runs: super::RawCommitCheckRuns = serde_json::from_value(runs_json.clone()).map_err(|err| TestCaseError::fail(err.to_string()))?;
            let statuses: super::RawCommitCombinedStatus = serde_json::from_value(statuses_json.clone()).map_err(|err| TestCaseError::fail(err.to_string()))?;
            let rollup: Vec<_> = runs.check_runs.iter().map(|run| StatusCheck::CheckRun {
                name: run.name.clone(),
                status: run.status.to_ascii_uppercase(),
                conclusion: run.conclusion.as_deref().unwrap_or_default().to_ascii_uppercase(),
            }).chain(statuses.statuses.iter().map(|status| StatusCheck::StatusContext {
                context: status.context.clone(),
                state: status.state.to_ascii_uppercase(),
            })).collect();
            let snapshot = PullRequestSnapshot {
                number: PullRequestNumber::from_u32(number).ok_or_else(|| TestCaseError::fail("zero PR number"))?,
                url: format!("https://github.com/org/repo/pull/{number}"),
                state: PrState::Open,
                is_draft: false,
                is_cross_repository: false,
                base_ref_name: base.clone(),
                head_ref_name: GitBranchName::try_new("feature".to_owned()).map_err(|err| TestCaseError::fail(err.to_string()))?,
                head_ref_oid: commit.clone(),
                mergeable: PrMergeableState::Mergeable,
                merge_state_status: PrMergeStateStatus::Clean,
                review_decision: Some(PrReviewDecision::Approved),
                status_checks: rollup,
            };

            let merge = super::summarize_line_build(
                &required, &runs.check_runs, &statuses.statuses, LineCommit::Merge,
            );
            let feature = super::summarize_line_build(
                &required, &runs.check_runs, &statuses.statuses, LineCommit::FeatureHead,
            );
            if merge == BuildState::Passed {
                let readiness = evaluate_pr_readiness(&snapshot, Some(&base), &required);
                prop_assert!(readiness.is_ok(), "{readiness:?} for {runs_json} and {statuses_json}");
            }
            if feature == BuildState::Passed {
                let readiness = validate_ancestor_commit_checks(&commit, &runs_json.to_string(), &statuses_json.to_string(), Some(&required));
                prop_assert_eq!(readiness, Ok(AncestorCheckOutcome::Green), "for {} and {}", runs_json, statuses_json);
            }
        }
    }
}

proptest! {
    #[test]
    fn prepared_heads_require_a_canonical_subject_and_valid_task_trailers(
        raw in 1..1000u32, trailer_count in 1..6u8, issue in 0..11u8,
    ) {
        let first = line_sha(raw);
        let feature = line_sha(raw + 1000);
        let head = parse_fetched_sha(&line_sha(raw + 2000), "test head").map_err(TestCaseError::fail)?;
        let subject = match issue {
            1 => "Merge feature onto ",
            2 => "Merge feature onto main.",
            3 => "Merge feature onto main release",
            _ => "Merge feature onto main",
        };
        let tasks = match issue {
            4 => String::new(),
            5 => "T-APP\ninvalid task".to_owned(),
            10 => "T-APP\n\n".to_owned(),
            _ => (0..trailer_count).map(|task| format!("T-TASK-{task}")).collect::<Vec<_>>().join("\n"),
        };
        let place = match issue {
            6 => "+7",
            7 => "0",
            8 => "7",
            9 => "7\n\n",
            _ => "",
        };
        let metadata = format!("{first} {feature}\0{subject}\0{place}\0{tasks}");
        let (observed, queued) = super::parse_line_head(&metadata, &head, "feature", "main").map_err(TestCaseError::fail)?;
        prop_assert_eq!(queued.map(|entry| entry.place.as_u32()), (issue == 8).then_some(7));
        prop_assert_eq!(observed.as_str(), if matches!(issue, 0 | 8) { &feature } else { head.as_str() });
    }
}

proptest! {
    #[test]
    fn show_line_propagates_read_errors_at_any_stage(
        number in 1..1000u32, fault in 0..line_fixture::FAULTS.len(),
    ) {
        let mut script = line_fixture::broken_scan(fault, number);
        let args = ["--show-line".to_owned()];
        let outcome = run_and_print(Path::new("."), &args, &mut script);
        let (label, _, _) = line_fixture::FAULTS[fault];
        prop_assert!(outcome.is_err(), "{label} should fail");
        let error = outcome.err().unwrap_or_default();
        prop_assert!(!error.contains("after 3 attempts"), "{label} was tried again: {error}");
        prop_assert!(!label.ends_with("JSON") || error.contains("failed to parse"), "{label}: {error}");
        prop_assert!(script.finished(), "{label} left commands or scratch objects");
    }

    #[test]
    fn show_line_rejects_generated_invalid_arguments(
        bad in prop::sample::select(vec!["--dry-run", "--base", "--remote=-bad", "12"]),
    ) {
        let mut script = line_fixture::LineScript::default();
        let args = ["--show-line", bad].map(str::to_owned);
        prop_assert!(run_and_print(Path::new("."), &args, &mut script).is_err());
        prop_assert!(script.finished());
    }

    #[cfg(unix)]
    #[test]
    fn show_line_propagates_scratch_filesystem_errors(
        number in 1..1000u32, fault in 0..line_fixture::SCRATCH_ERRORS.len(),
    ) {
        let error = line_fixture::scratch_error(fault, number).map_err(TestCaseError::fail)?;
        let expected = line_fixture::SCRATCH_ERRORS[fault];
        prop_assert!(error.contains(expected), "{error}");
    }
}

proptest! {
    #[test]
    fn each_result_of_a_check_run_has_one_state(
        row in prop::sample::select(line_fixture::RUN_STATES.to_vec()), feature_head in any::<bool>(),
    ) {
        let (status, conclusion, expected) = row;
        let kind = if feature_head { super::LineCommit::FeatureHead } else { super::LineCommit::Merge };
        prop_assert_eq!(line_fixture::optional_run_state(status, conclusion, kind), Ok(expected));
    }
}

proptest! {
    #[test]
    fn checks_without_a_name_never_pass(
        name in "[ \t]{0,3}", as_status in any::<bool>(), feature_head in any::<bool>(),
    ) {
        use serde_json::json;
        use crate::merge_line::BuildState;

        let required = BTreeSet::from(["ci".to_owned()]);
        let green = json!({"name":"ci","status":"completed","conclusion":"success"});
        let nameless = json!({"name":name,"status":"completed","conclusion":"success"});
        let (runs, statuses) = if as_status {
            (json!([green]), json!([{"context":name,"state":"success"}]))
        } else {
            (json!([green, nameless]), json!([]))
        };
        let runs: Vec<_> = serde_json::from_value(runs).map_err(|err| TestCaseError::fail(err.to_string()))?;
        let statuses: Vec<_> = serde_json::from_value(statuses).map_err(|err| TestCaseError::fail(err.to_string()))?;
        let kind = if feature_head { super::LineCommit::FeatureHead } else { super::LineCommit::Merge };
        prop_assert_eq!(super::summarize_line_build(&required, &runs, &statuses, kind), BuildState::Missing);
    }

    #[test]
    fn show_line_names_ready_prs_that_cannot_join_yet(
        number in 1..1000u32,
        (status, conclusion, build) in prop::sample::select(vec![
            ("in_progress", "", "running"),
            ("completed", "failure", "failed"),
            ("completed", "cancelled", "cancelled or skipped"),
            ("completed", "future", "no complete result"),
        ]),
    ) {
        use line_fixture::{LineScript, NO_STATUS, RULES, pull};

        let base = line_sha(1000);
        let head = line_sha(number);
        let runs = serde_json::json!({"check_runs":[{"name":"CI Gate","status":status,"conclusion":conclusion}]});
        let mut script = LineScript::new();
        script.scan(&base, &[pull(number, &head, false)], RULES);
        script.fetch(&[&base, &head], 0);
        script.inspect(&base, &head, "\0Feature\0\0");
        script.checks(&head, &runs.to_string(), NO_STATUS);
        script.base(&base);
        let text = line_report(&mut script).map_err(TestCaseError::fail)?;
        let expected = format!("\nCannot join yet\n  PR #{number} — feature {head} ({build})\n");
        prop_assert!(text.contains(&expected), "{text}");
        prop_assert!(script.finished());
    }

    #[test]
    fn review_thread_graphql_gate_paginates_and_fails_closed(
        pr in 1..10_000u32,
        resolved_count in 0usize..4,
        unresolved_count in 0usize..5,
    ) {
        let pr_num = PullRequestNumber::from_u32(pr).ok_or_else(|| TestCaseError::fail("pr"))?;
        let slug = crate::domain::RepoSlug::try_new("org/repo".to_owned())
            .map_err(|err| TestCaseError::fail(err.to_string()))?;
        let cwd = Path::new(".");

        let total = resolved_count + unresolved_count;
        let mut nodes = Vec::new();
        for idx in 0..resolved_count {
            nodes.push(serde_json::json!({"id": format!("R{idx}"), "isResolved": true, "isOutdated": false, "path": "a.rs", "line": 1}));
        }
        for idx in 0..unresolved_count {
            let (path, line, outdated) = match idx % 4 {
                0 => (serde_json::json!("a.rs"), serde_json::json!(10), false),
                1 => (serde_json::json!("b.rs"), serde_json::Value::Null, true),
                2 => (serde_json::json!("c.rs"), serde_json::Value::Null, false),
                _ => (serde_json::Value::Null, serde_json::Value::Null, false),
            };
            nodes.push(serde_json::json!({"id": format!("U{idx}"), "isResolved": false, "isOutdated": outdated, "path": path, "line": line}));
        }
        let body = serde_json::json!({
            "data": {"repository": {"pullRequest": {"reviewThreads": {
                "totalCount": total,
                "pageInfo": {"hasNextPage": false, "endCursor": null},
                "nodes": nodes
            }}}}
        }).to_string();
        let mut runner = ScriptedRunner::from_results(vec![ok_out(body)]);
        let res = super::verify_zero_unresolved_review_threads(&mut runner, cwd, &slug, pr_num);
        if unresolved_count == 0 {
            let witness = res.map_err(TestCaseError::fail)?;
            prop_assert_eq!(witness.pr_number(), pr_num);
            prop_assert_eq!(witness.total_count(), total);
        } else {
            prop_assert!(res.is_err());
        }

        // Two-page resolved pagination succeeds. Drift, loops, and contradictions fail closed.
        let p1 = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":2,"pageInfo":{"hasNextPage":true,"endCursor":"C1"},"nodes":[{"id":"A","isResolved":true}]}}}}}"#;
        let p2_ok = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":2,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"B","isResolved":true}]}}}}}"#;
        let p2_drift = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":3,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"B","isResolved":true}]}}}}}"#;
        let p2_loop = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":2,"pageInfo":{"hasNextPage":true,"endCursor":"C1"},"nodes":[{"id":"B","isResolved":true}]}}}}}"#;
        let p2_contra = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":2,"pageInfo":{"hasNextPage":true,"endCursor":"C2"},"nodes":[{"id":"B","isResolved":true}]}}}}}"#;
        let p2_exceed = r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":2,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"B","isResolved":true},{"id":"C","isResolved":true}]}}}}}"#;
        let mut r_ok = ScriptedRunner::from_results(vec![ok_out(p1), ok_out(p2_ok)]);
        let ok_witness = super::verify_zero_unresolved_review_threads(&mut r_ok, cwd, &slug, pr_num)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(ok_witness.total_count(), 2);
        for second_page in [p2_drift, p2_loop, p2_contra, p2_exceed] {
            let mut r_bad = ScriptedRunner::from_results(vec![ok_out(p1), ok_out(second_page)]);
            prop_assert!(
                super::verify_zero_unresolved_review_threads(&mut r_bad, cwd, &slug, pr_num)
                    .is_err()
            );
        }

        for bad in [
            "not-json",
            r#"{"errors":[{"message":"err"}]}"#,
            r#"{"data":{"repository":null}}"#,
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":1,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[null]}}}}}"#,
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":1,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"","isResolved":true}]}}}}}"#,
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":2,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"X","isResolved":true},{"id":"X","isResolved":true}]}}}}}"#,
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":2,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"X","isResolved":true}]}}}}}"#,
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":1,"pageInfo":{"hasNextPage":true,"endCursor":null},"nodes":[{"id":"X","isResolved":true}]}}}}}"#,
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":1,"pageInfo":{"hasNextPage":true,"endCursor":"C1"},"nodes":[{"id":"X","isResolved":true}]}}}}}"#,
        ] {
            let mut r = ScriptedRunner::from_results(vec![ok_out(bad)]);
            prop_assert!(super::verify_zero_unresolved_review_threads(&mut r, cwd, &slug, pr_num).is_err());
        }

        // Page cap fails closed.
        let cap_steps: Vec<ScriptStep> = (1..=100)
            .map(|i| {
                ok_out(format!(
                    r#"{{"data":{{"repository":{{"pullRequest":{{"reviewThreads":{{"totalCount":200,"pageInfo":{{"hasNextPage":true,"endCursor":"K{i}"}},"nodes":[{{"id":"N{i}","isResolved":true}}]}}}}}}}}}}"#
                ))
            })
            .collect();
        let mut r_cap = ScriptedRunner::from_results(cap_steps);
        prop_assert!(super::verify_zero_unresolved_review_threads(&mut r_cap, cwd, &slug, pr_num).is_err());

        // Cover internal state-machine refusal formatting, missing-entropy fetch error, and
        // mismatched PR witness rejection in pre_push_gate directly.
        let msg = super::review_thread_gate::format_review_thread_refusal(
            pr_num,
            crate::domain::ReviewThreadRefusal::AlreadyTerminated,
            &[],
        );
        prop_assert!(msg.contains("failed closed"));
        prop_assert!(
            super::fetch_verified_ref_sha_from(
                &mut ScriptedRunner::from_results(vec![]),
                cwd,
                "https://github.com/org/repo.git",
                "refs/heads/main",
                "origin/main",
                Path::new("/nonexistent/entropy-device"),
            )
            .is_err()
        );
        let mut del_fail_ok = ScriptedRunner::from_results(vec![
            ok_out(""),
            ok_out("1111111111111111111111111111111111111111"),
            exit_out(1, "", "delete failed"),
        ]);
        prop_assert!(
            super::fetch_verified_ref_sha(
                &mut del_fail_ok,
                cwd,
                "https://github.com/org/repo.git",
                "refs/heads/main",
                "origin/main",
            )
            .is_err()
        );
        let mut del_fail_both = ScriptedRunner::from_results(vec![
            exit_out(1, "", "fetch failed"),
            exit_out(1, "", "delete failed"),
        ]);
        prop_assert!(
            super::fetch_verified_ref_sha(
                &mut del_fail_both,
                cwd,
                "https://github.com/org/repo.git",
                "refs/heads/main",
                "origin/main",
            )
            .is_err()
        );
        let other_pr = PullRequestNumber::from_u32(pr.saturating_add(1))
            .ok_or_else(|| TestCaseError::fail("other pr"))?;
        let mut w_runner = ScriptedRunner::from_results(vec![ok_out(
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":0,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}"#,
        )]);
        let wrong_witness =
            super::verify_zero_unresolved_review_threads(&mut w_runner, cwd, &slug, other_pr)
                .map_err(TestCaseError::fail)?;
        let remote = GitRemoteName::try_new("origin".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let base_br = GitBranchName::try_new("main".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let head_br = GitBranchName::try_new("dkubb/add/x".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let sha_a = FullGitSha::try_new("1111111111111111111111111111111111111111".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let sha_b = FullGitSha::try_new("2222222222222222222222222222222222222222".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        // Unresolved thread on page 1 followed by resolved page 2 fails closed.
        let mut multi_u = ScriptedRunner::from_results(vec![
            ok_out(r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":2,"pageInfo":{"hasNextPage":true,"endCursor":"CUR_U"},"nodes":[{"id":"U1","isResolved":false}]}}}}}"#),
            ok_out(r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":2,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[{"id":"R2","isResolved":true}]}}}}}"#),
        ]);
        prop_assert!(
            super::verify_zero_unresolved_review_threads(&mut multi_u, cwd, &slug, pr_num).is_err()
        );
        let other_slug = crate::domain::RepoSlug::try_new("other/repo".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let mut other_repo_r = ScriptedRunner::from_results(vec![ok_out(
            r#"{"data":{"repository":{"pullRequest":{"reviewThreads":{"totalCount":0,"pageInfo":{"hasNextPage":false,"endCursor":null},"nodes":[]}}}}}"#,
        )]);
        let wrong_repo_witness =
            super::verify_zero_unresolved_review_threads(&mut other_repo_r, cwd, &other_slug, pr_num)
                .map_err(TestCaseError::fail)?;
        let mut ls_r = ScriptedRunner::from_results(vec![ok_out(format!(
            "{sha_a}\trefs/heads/main\n{sha_b}\trefs/pull/{pr_num}/head\n{sha_b}\trefs/heads/dkubb/add/x\n"
        ))]);
        prop_assert!(
            super::pre_push_gate::verify_remote_refs_before_push(
                &mut ls_r,
                cwd,
                &remote,
                &slug,
                "https://github.com/org/repo.git",
                &base_br,
                &head_br,
                false,
                pr_num,
                &sha_a,
                &sha_b,
                wrong_witness,
            )
            .is_err()
        );
        let mut ls_r2 = ScriptedRunner::from_results(vec![ok_out(format!(
            "{sha_a}\trefs/heads/main\n{sha_b}\trefs/pull/{pr_num}/head\n{sha_b}\trefs/heads/dkubb/add/x\n"
        ))]);
        prop_assert!(
            super::pre_push_gate::verify_remote_refs_before_push(
                &mut ls_r2,
                cwd,
                &remote,
                &slug,
                "https://github.com/org/repo.git",
                &base_br,
                &head_br,
                false,
                pr_num,
                &sha_a,
                &sha_b,
                wrong_repo_witness,
            )
            .is_err()
        );
    }
}
