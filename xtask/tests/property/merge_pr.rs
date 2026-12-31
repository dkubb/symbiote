use std::collections::{BTreeSet, VecDeque};
use std::path::Path;
use std::time::Duration;

use proptest::prelude::*;

use crate::domain::{
    FullGitSha, GitBranchName, GitRemoteName, PrMergeStateStatus, PrMergeableState,
    PrReviewDecision, PrState, PullRequestNumber,
};

use super::{
    CommandOutput, CommandRunner, MergePrArgs, MergePrOutcome, ObservedPrePushRefs,
    PullRequestSnapshot, StatusCheck, SystemCommandRunner, build_bound_push_args,
    encode_branch_path_segment, evaluate_pr_readiness, format_outcome, parse_args,
    parse_commit_sha_lines, parse_fetched_sha, parse_github_repo_slug_from_url,
    parse_merge_parents_lines, parse_pr_snapshot, parse_pre_push_ls_remote, parse_repo_nwo,
    parse_required_checks_from_branch_rules, redact_remote_url, redact_urls_in_text, run,
    run_and_print, run_checked, run_with_runner, validate_ancestor_commit_checks,
    verify_pr_url_matches_repo, verify_remote_matches_gh_repo,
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
        use_eq in any::<bool>(),
        dry_run in any::<bool>(),
    ) {
        let mut argv = vec![pr.to_string()];
        if use_eq {
            argv.push(format!("--base={base}"));
            argv.push(format!("--remote={remote}"));
        } else {
            argv.push("--base".to_owned());
            argv.push(base.clone());
            argv.push("--remote".to_owned());
            argv.push(remote.clone());
        }
        if dry_run {
            argv.push("--dry-run".to_owned());
        }

        let parsed = parse_args(&argv);
        prop_assert!(parsed.is_ok());
        if let Ok(MergePrArgs { pr_number, expected_base, remote: r, dry_run: dr }) = parsed {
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

        // Branch rules parsing.
        let rules_json = "[{\"type\":\"other\"},{\"type\":\"required_status_checks\",\"parameters\":null},{\"type\":\"required_status_checks\",\"parameters\":{\"required_status_checks\":[{\"context\":\"ci\"},{\"context\":\"  \"}]}}]";
        let req = parse_required_checks_from_branch_rules(rules_json);
        prop_assert_eq!(req, Ok(["ci".to_owned()].into_iter().collect()));
        prop_assert!(parse_required_checks_from_branch_rules("bad json").is_err());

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

        // Ancestor commit check validation: passing, skipped helper, co-occurring or superseded
        // Merge Conflict Gate skipped, lone Merge Conflict Gate skipped, non-helper skipped,
        // superseded cancelled, non-superseded cancelled, failed run, failed status, invalid JSONs.
        let ok_runs = "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"success\"},{\"name\":\"Fail-Fast Cancel (CI Gate)\",\"status\":\"completed\",\"conclusion\":\"skipped\"}]}";
        let ok_status = "{\"statuses\":[{\"context\":\"lint\",\"state\":\"success\"}]}";
        prop_assert_eq!(validate_ancestor_commit_checks(&old_sha, ok_runs, ok_status, None), Ok(3));
        let cooccurring_mc = "{\"check_runs\":[{\"name\":\"Merge Conflict Gate\",\"status\":\"completed\",\"conclusion\":\"skipped\"},{\"name\":\"Merge Conflict Gate\",\"status\":\"completed\",\"conclusion\":\"success\"}]}";
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, cooccurring_mc, ok_status, None),
            Ok(3)
        );
        let lone_mc = "{\"check_runs\":[{\"name\":\"Merge Conflict Gate\",\"status\":\"completed\",\"conclusion\":\"skipped\"}]}";
        let legacy_mc_status = "{\"statuses\":[{\"context\":\"Merge Conflict Gate\",\"state\":\"success\"}]}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, lone_mc, legacy_mc_status, None).is_err());
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, lone_mc, ok_status, Some(&req_mc)),
            Ok(2)
        );
        let skipped_other = "{\"check_runs\":[{\"name\":\"other\",\"status\":\"completed\",\"conclusion\":\"skipped\"}]}";
        prop_assert!(
            validate_ancestor_commit_checks(&old_sha, skipped_other, ok_status, Some(&req)).is_err()
        );

        let cancelled_runs = "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"cancelled\"}]}";
        prop_assert_eq!(
            validate_ancestor_commit_checks(&old_sha, cancelled_runs, ok_status, Some(&req)),
            Ok(2)
        );
        prop_assert!(validate_ancestor_commit_checks(&old_sha, cancelled_runs, ok_status, None).is_err());
        prop_assert!(
            validate_ancestor_commit_checks(&old_sha, cancelled_runs, ok_status, Some(&extra_req))
                .is_err()
        );
        let fail_runs = "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"failure\"}]}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, fail_runs, ok_status, Some(&req)).is_err());
        let running_runs = "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"in_progress\",\"conclusion\":null}]}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, running_runs, ok_status, Some(&req)).is_err());
        let fail_status = "{\"statuses\":[{\"context\":\"lint\",\"state\":\"failure\"}]}";
        prop_assert!(validate_ancestor_commit_checks(&old_sha, ok_runs, fail_status, None).is_err());
        prop_assert!(validate_ancestor_commit_checks(&old_sha, "bad", ok_status, None).is_err());
        prop_assert!(validate_ancestor_commit_checks(&old_sha, ok_runs, "bad", None).is_err());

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
            head_branch: dev_br,
            old_base_sha: old_sha,
            new_head_sha: new_sha,
            passed_checks: 2,
            required_checks: 1,
            is_cross_repository: false,
            dry_run: true,
            local_branch_fast_forwarded: false,
        };
        prop_assert!(format_outcome(&outcome).contains("dry-run"));
        outcome.is_cross_repository = true;
        prop_assert!(!format_outcome(&outcome).contains("--atomic"));
        outcome.is_cross_repository = false;
        outcome.dry_run = false;
        prop_assert!(format_outcome(&outcome).contains("left local checkout unchanged"));
        outcome.local_branch_fast_forwarded = true;
        prop_assert!(format_outcome(&outcome).contains("fast-forwarded local"));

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

        // Helper building the common prefix up through `rev-parse FETCH_HEAD` (head) + is-ancestor.
        let remote_url = "https://github.com/org/repo.git\n";
        let base_steps = |pr_body: String, fetched_head: &str, is_anc_code: i32| -> Vec<ScriptStep> {
            vec![
                ok_out(pr_body),
                ok_out("org/repo\n"),
                ok_out(remote_url),      // git remote get-url --all
                ok_out(remote_url),      // git remote get-url --push --all
                ok_out(rules_resp),
                ok_out(""),              // git fetch base
                ok_out(&old_sha),        // rev-parse FETCH_HEAD (base)
                ok_out(""),              // git fetch pr
                ok_out(fetched_head),    // rev-parse FETCH_HEAD (head)
                exit_out(is_anc_code, "", "merge-base err"),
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

        // 5. Redundant merge commit (parent A is ancestor of parent B) fails topology check.
        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{head_sha} {old_sha} {mid_sha}\n")));
        steps.push(exit_out(0, "", "")); // parent_a is ancestor of parent_b -> redundant!
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 6. Foxtrot merge (head merge first parent != old_base_sha) fails topology check.
        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{head_sha} {mid_sha} {old_sha}\n")));
        steps.push(exit_out(1, "", "")); // mid not anc of old
        steps.push(exit_out(1, "", "")); // old not anc of mid
        let mut r = ScriptedRunner::from_results(steps);
        prop_assert!(run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r).is_err());

        // 7. Dry-run succeeds with valid merge topology (both non-HEAD and HEAD merges) and intermediate ancestor commit.
        let mut steps = base_steps(pr_resp.clone(), &head_sha, 0);
        steps.push(ok_out(format!("{mid_sha} {old_sha} {other_sha}\n{head_sha} {old_sha} {mid_sha}\n")));
        steps.push(exit_out(1, "", "")); // old not anc of other
        steps.push(exit_out(1, "", "")); // other not anc of old
        steps.push(exit_out(1, "", "")); // old not anc of mid
        steps.push(exit_out(1, "", "")); // mid not anc of old
        steps.push(ok_out(format!("{head_sha}\n{mid_sha}\n"))); // rev-list range
        steps.push(ok_out(empty_runs));   // old_sha check-runs
        steps.push(ok_out(empty_status)); // old_sha status
        steps.push(ok_out(empty_runs));   // mid_sha check-runs
        steps.push(ok_out(empty_status)); // mid_sha status
        let mut r = ScriptedRunner::from_results(steps);
        let dry_res = run_and_print(cwd, &[pr_arg.clone(), "--dry-run".to_owned()], &mut r);
        prop_assert!(dry_res.is_ok());

        // 8. Pre-push ref check fails closed when remote base, PR head, or same-repo PR branch is missing or moved.
        let pr_ref = format!("refs/pull/{pr}/head");
        let pr_branch_ref = "refs/heads/feat/work";
        let base_pr_label = format!("PR #{pr} base");
        let head_pr_label = format!("PR #{pr} head");
        let branch_pr_label = format!("PR #{pr} branch");
        let retry_hint = format!(
            "When its checks pass, run `cargo xtask merge-pr {pr} --base main --remote origin` again."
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
        let mut fork_steps = base_steps(fork_pr_resp, &head_sha, 0);
        fork_steps.push(ok_out(""));
        fork_steps.push(ok_out(format!("{head_sha}\n")));
        fork_steps.push(ok_out(empty_runs));
        fork_steps.push(ok_out(empty_status));
        fork_steps.push(ok_out(format!("{old_sha}\trefs/heads/main\n{head_sha}\t{pr_ref}\n")));
        fork_steps.push(ok_out(&porcelain_ff)); // git push (base-only lease)
        fork_steps.push(ok_out("")); // git fetch --prune
        fork_steps.push(exit_out(1, "", "")); // detached HEAD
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
            ok_out(""),                                       // 5: git fetch base
            ok_out(&old_sha),                                 // 6: rev-parse base
            ok_out(""),                                       // 7: git fetch pr
            ok_out(&head_sha),                                // 8: rev-parse head
            exit_out(0, "", ""),                              // 9: is-ancestor base..head
            ok_out(format!("{head_sha} {old_sha} {mid_sha}\n")), // 10: rev-list --merges
            exit_out(1, "", ""),                              // 11: is-ancestor p0..p1
            exit_out(1, "", ""),                              // 12: is-ancestor p1..p0
            ok_out(format!("{head_sha}\n")),                  // 13: rev-list range
            ok_out(empty_runs),                               // 14: ancestor check-runs
            ok_out(empty_status),                             // 15: ancestor status
            ok_out(format!(
                "{old_sha}\trefs/heads/main\n{head_sha}\t{pr_ref}\n{head_sha}\t{pr_branch_ref}\n"
            )),                                               // 16: ls-remote
            ok_out(&porcelain_ff),                            // 17: git push
            ok_out(""),                                       // 18: git fetch --prune
            ok_out("main\n"),                                 // 19: symbolic-ref
            ok_out(""),                                       // 20: git status --porcelain
            ok_out(""),                                       // 21: git merge --ff-only
        ];

        // Runner error at every step index fails closed.
        for fail_idx in 0..full_live_steps.len() {
            let mut mutated = full_live_steps.clone();
            mutated[fail_idx] = ScriptStep::Error("injected failure".to_owned());
            let mut r = ScriptedRunner::from_results(mutated);
            let res = run_with_runner(cwd, std::slice::from_ref(&pr_arg), &mut r);
            prop_assert!(res.is_err());
        }

        // Parse/validation errors on valid exit-0 outputs at each payload step fail closed.
        for (idx, bad_payload) in [
            (0usize, "not-json".to_owned()),
            (1, "invalid-slug".to_owned()),
            (1, "other/repo\n".to_owned()),
            (2, "https://github.com/other/repo.git\n".to_owned()),
            (3, "https://github.com/other/repo.git\n".to_owned()),
            (4, "not-json".to_owned()),
            (6, "not-a-sha".to_owned()),
            (8, "not-a-sha".to_owned()),
            (10, "not-a-sha".to_owned()),
            (13, "not-a-sha".to_owned()),
            (14, "{\"check_runs\":[{\"name\":\"ci\",\"status\":\"completed\",\"conclusion\":\"failure\"}]}".to_owned()),
            (16, "bad\trefs/heads/main\n".to_owned()),
            (17, format!("To origin\n=\t{head_sha}^{{commit}}:refs/heads/main\t[up to date]\nDone\n")),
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
            mutated[17] = push_err_step;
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
