use std::collections::VecDeque;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use proptest::prelude::*;

use super::{
    CREATE_USAGE_LINE, EDIT_USAGE_LINE, GitHubPrUrl, PR_EDIT_VIEW_JSON_FIELDS, ParsedPrTemplate,
    PrCreateDisposition, find_pr_hygiene_violation, format_create_outcome, format_edit_outcome,
    parse_create_args, parse_edit_args, parse_validated_pr_title, render_pr_body_from_template,
    run, run_create_with, run_edit_with, run_with_runner, validate_pr_text_hygiene,
};
use crate::domain::{
    FullGitSha, PrBodySections, PrCliFlag, PrExecutionMode, PrHygieneViolationKind,
    PrSectionContent, RepoSlug,
};
use crate::merge_pr::{CommandOutput, CommandRunner};

const REAL_TEMPLATE: &str = "## Intent\n\n<!--\nTell one linear story.\n-->\n\n## Design\n\n<!--\nExplain key choices.\n-->\n\n<!--\nOptional.\n\n## Dependencies\n\n- [x] #123\n-->\n\n<!--\nOptional.\n\n## Acceptance\n\n- [ ] Verify.\n-->\n";
const CLEAN_RETAINED_BODY: &str = "## Intent\n\nClean intent.\n\n## Design\n\nClean design.";
const BASE_SHA: &str = "2ec9668744b4bf438746a3c399f34a9eb2d31e05";
const HEAD_SHA: &str = "86db1300b8af1ab07b340fb9cff47d4a8563e1d1";
const OTHER_SHA: &str = "1111111111111111111111111111111111111111";
const REMOTE_URL: &str = "https://github.com/dkubb/symbiote.git\n";
const REPO_VIEW_OK: &str =
    r#"{"nameWithOwner":"dkubb/symbiote","url":"https://github.com/dkubb/symbiote"}"#;
const REPO_VIEW_OTHER: &str =
    r#"{"nameWithOwner":"other/repo","url":"https://github.com/other/repo"}"#;
const REPO_VIEW_GHE: &str =
    r#"{"nameWithOwner":"dkubb/symbiote","url":"https://ghe.example.com/dkubb/symbiote"}"#;
const REPO_VIEW_BAD_SLUG: &str =
    r#"{"nameWithOwner":"invalid","url":"https://github.com/invalid"}"#;

fn s(raw: &[&str]) -> Vec<String> {
    raw.iter().map(|item| (*item).to_owned()).collect()
}

fn ok_out(stdout: &str) -> CommandOutput {
    CommandOutput { status_code: Some(0), stdout: stdout.to_owned(), stderr: String::new() }
}

fn err_out(stderr: &str) -> CommandOutput {
    CommandOutput { status_code: Some(1), stdout: String::new(), stderr: stderr.to_owned() }
}

fn nz(val: usize) -> Result<NonZeroUsize, String> {
    NonZeroUsize::new(val).ok_or_else(|| format!("expected non-zero, got {val}"))
}

fn ok_commits_fn(
    _root: &Path,
    _base: &FullGitSha,
    _head: &FullGitSha,
) -> Result<NonZeroUsize, String> {
    nz(2)
}

fn fail_commits_fn(
    _root: &Path,
    _base: &FullGitSha,
    _head: &FullGitSha,
) -> Result<NonZeroUsize, String> {
    Err("commit-msg failed".to_owned())
}

struct ScriptRunner(VecDeque<CommandOutput>);

impl ScriptRunner {
    fn new(steps: Vec<CommandOutput>) -> Self {
        Self(steps.into())
    }
}

impl CommandRunner for ScriptRunner {
    fn run(
        &mut self,
        _program: &str,
        _args: &[&str],
        _cwd: &Path,
    ) -> Result<CommandOutput, String> {
        self.0.pop_front().ok_or_else(|| "script exhausted".to_owned())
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

struct PropTempDir(PathBuf);

impl PropTempDir {
    fn new(label: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-pr-prop-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).map_err(|err| format!("mkdir: {err}"))?;
        Ok(Self(path))
    }

    fn write(&self, rel: &str, content: &str) -> Result<PathBuf, String> {
        let full = self.0.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("mkdir: {err}"))?;
        }
        fs::write(&full, content).map_err(|err| format!("write: {err}"))?;
        Ok(full)
    }
}

impl Drop for PropTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

fn edit_json(
    number: u32,
    state: &str,
    is_draft: bool,
    head: &str,
    oid: &str,
    title: &str,
    body: &str,
) -> String {
    serde_json::json!({
        "number": number,
        "url": format!("https://github.com/dkubb/symbiote/pull/{number}"),
        "state": state,
        "isDraft": is_draft,
        "baseRefName": "main",
        "headRefName": head,
        "headRefOid": oid,
        "title": title,
        "body": body,
    })
    .to_string()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(4))]

    #[test]
    fn template_hygiene_and_flag_tokenization_invariants_hold(
        scope in "[a-z][a-z0-9_-]{1,8}[a-z0-9]",
        verb in proptest::sample::select(crate::domain::PrTitleVerb::members()),
        include_deps in any::<bool>(),
        include_acc in any::<bool>(),
        insert_pos in 0usize..=6,
    ) {
        let intent = PrSectionContent::parse_multiline(&format!(
            "Ship {} command.\n\n````rust\n````rust\nfn a() {{}}\n\nfn b() {{}}\n````\n\n```html\n<h2>Fenced ok</h2>\n```\n\n<details><summary>Info</summary></details>\n\n- ~~~\n  line 1\n\n  line 2\n  ~~~\n\n`short` ticks.\n```inline``` span.\n\n### Details",
            verb.as_str()
        ))
        .map_err(TestCaseError::fail)?;
        let design = PrSectionContent::parse_multiline("Keep pure parsing typed.")
            .map_err(TestCaseError::fail)?;
        let deps = include_deps
            .then(|| PrSectionContent::parse_multiline("- [x] #314"))
            .transpose()
            .map_err(TestCaseError::fail)?;
        let acc = include_acc
            .then(|| PrSectionContent::parse_multiline("- [ ] Verify dry-run."))
            .transpose()
            .map_err(TestCaseError::fail)?;
        let sections = PrBodySections::new(intent, design.clone(), deps, acc);
        let body = render_pr_body_from_template(&format!("\n{REAL_TEMPLATE}"), &sections)
            .map_err(TestCaseError::fail)?;
        prop_assert!(!body.as_str().contains("<!--"));
        prop_assert!(!body.as_str().contains("-->"));
        let has_preserved_blank =
            body.as_str().contains("````rust\n````rust\nfn a() {}\n\nfn b() {}\n````");
        prop_assert!(has_preserved_blank);
        let has_list_fence = body.as_str().contains("- ~~~\n  line 1\n\n  line 2\n  ~~~");
        prop_assert!(has_list_fence);
        prop_assert_eq!(body.as_str().contains("## Dependencies"), include_deps);
        prop_assert_eq!(body.as_str().contains("## Acceptance"), include_acc);

        // CommonMark 4-backtick outer fence containing a 3-backtick inner line & all slots MUST fail,
        // and unclosed user/template fences, raw HTML `<pre>`, Setext/tab headings, or cross-section
        // fence injection MUST fail closed.
        let four_tick_trap = format!("````md\n```\n{REAL_TEMPLATE}\n````\n");
        prop_assert!(ParsedPrTemplate::parse(&four_tick_trap).is_err());
        let unclosed_tpl = format!("{REAL_TEMPLATE}\n```rust\nfn open()");
        prop_assert!(ParsedPrTemplate::parse(&unclosed_tpl).is_err());
        let extra_tpl = format!("## Extra\n\n{REAL_TEMPLATE}");
        let ok_i = PrSectionContent::parse_multiline("Clean intent.").map_err(TestCaseError::fail)?;
        prop_assert!(
            render_pr_body_from_template(
                &extra_tpl,
                &PrBodySections::new(ok_i.clone(), design.clone(), None, None),
            )
            .is_err()
        );
        for (i_txt, d_txt) in [
            ("Start:\n```rust\nfn open() {}", "Clean design."),
            ("Start:\n<pre>\nraw", "Clean design."),
            ("Start:\n<h2>Design</h2>", "Clean design."),
            ("Inline <h2>Design</h2>.", "Clean design."),
            ("Normal.\n\n## Design\n\n~~~", "Design.\n~~~"),
            ("Start:\n```rust\nfn open() {}", "```\nRest."),
        ] {
            let ui = PrSectionContent::parse_multiline(i_txt).map_err(TestCaseError::fail)?;
            let ud = PrSectionContent::parse_multiline(d_txt).map_err(TestCaseError::fail)?;
            prop_assert!(
                render_pr_body_from_template(
                    REAL_TEMPLATE,
                    &PrBodySections::new(ui, ud, None, None),
                )
                .is_err()
            );
        }
        for spoof in [
            "Text.\n\n## Extra",
            "Text.\n\n##\tExtra",
            "Text.\n\nDesign\n------",
            "Text.\n\n# Top",
        ] {
            let spoof_s = PrSectionContent::parse_multiline(spoof).map_err(TestCaseError::fail)?;
            prop_assert!(
                render_pr_body_from_template(
                    REAL_TEMPLATE,
                    &PrBodySections::new(spoof_s.clone(), design.clone(), None, None),
                )
                .is_err()
            );
            prop_assert!(
                render_pr_body_from_template(
                    REAL_TEMPLATE,
                    &PrBodySections::new(ok_i.clone(), spoof_s.clone(), None, None),
                )
                .is_err()
            );
            prop_assert!(
                render_pr_body_from_template(
                    REAL_TEMPLATE,
                    &PrBodySections::new(ok_i.clone(), design.clone(), Some(spoof_s.clone()), None),
                )
                .is_err()
            );
            prop_assert!(
                render_pr_body_from_template(
                    REAL_TEMPLATE,
                    &PrBodySections::new(ok_i.clone(), design.clone(), None, Some(spoof_s)),
                )
                .is_err()
            );
        }

        // Fenced code blocks (` ``` ` and `~~~`) are ignored as code examples.
        let fenced = format!(
            "```md\n## Intent\n~~~\n```\n~~~\n## Design\n~~~\n{REAL_TEMPLATE}"
        );
        prop_assert!(render_pr_body_from_template(&fenced, &sections).is_ok());
        prop_assert!(
            ParsedPrTemplate::parse(
                "```md\n## Intent\n```\n<!-- a -->\n## Design\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
            )
            .is_err()
        );

        // Oversized body (> 65,536 bytes) fails closed via PrBodyText.
        let huge_a = PrSectionContent::parse_multiline(&"a".repeat(32_768))
            .map_err(TestCaseError::fail)?;
        let huge_b = PrSectionContent::parse_multiline(&"b".repeat(32_768))
            .map_err(TestCaseError::fail)?;
        let huge_c = PrSectionContent::parse_multiline(&"c".repeat(128))
            .map_err(TestCaseError::fail)?;
        prop_assert!(
            render_pr_body_from_template(
                REAL_TEMPLATE,
                &PrBodySections::new(huge_a, huge_b, Some(huge_c), None),
            )
            .is_err()
        );

        // Template heading spoofing fails closed before user content is inserted.
        let bad_tpl = "## Intent\n<!-- a -->\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->";
        let spoof = PrSectionContent::parse_multiline("Text.\n\n## Design")
            .map_err(TestCaseError::fail)?;
        prop_assert!(
            render_pr_body_from_template(bad_tpl, &PrBodySections::new(spoof, design, None, None))
                .is_err()
        );
        for bad in [
            "stray --> outside\n<!-- a -->",
            "## Intent\ntext <!-- unclosed",
            "> ## Intent\n<!-- a -->\n## Design\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
            "- ## Intent\n<!-- a -->\n## Design\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
            "## Intent\n<!-- a -->\n## Design\n<!--\n## Dependencies\n## Acceptance\n-->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
            "<pre>raw</pre>\n## Intent\n<!-- a -->\n## Design\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
            "## Intent<!-- inline -->\n## Design\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
            "## Intent\n<!-- unclosed",
            "## Intent\n<!-- a <!-- b -->",
            "## Intent\n<!-- a --> -->",
            "## Intent\n<!--\na <!-- b\n-->",
            "## Intent\n<!--\na --> b\n-->",
            "## Intent\n<!--\na --> -->",
            "## Intent\n<!-- a --> trailing",
            "## Other\n<!-- unknown -->",
            "## Other\n<!--\nunknown multi\n-->",
            "## Intent\n<!-- open <!-- bad\n-->",
            "## Intent\n<!-- a -->\n--> tail",
            "## Intent\n<!-- a -->\n## Design\n<!-- b -->",
            "> <!-- nested -->\n\n## Intent\n<!-- a -->\n## Design\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
        ] {
            prop_assert!(ParsedPrTemplate::parse(bad).is_err());
        }

        // Hygiene violation classification covers all three kinds while allowing Mermaid arrows.
        prop_assert_eq!(find_pr_hygiene_violation("Clean text with option a user sets."), None);
        prop_assert_eq!(find_pr_hygiene_violation("flowchart LR\n  A --> B"), None);
        for (txt, kind) in [
            ("<!-- x -->", PrHygieneViolationKind::HtmlComment),
            ("Choice         1", PrHygieneViolationKind::SessionShorthand),
            ("Choice **1**", PrHygieneViolationKind::SessionShorthand),
            ("option B", PrHygieneViolationKind::SessionShorthand),
            ("Use **Option** B.", PrHygieneViolationKind::SessionShorthand),
            ("choice A", PrHygieneViolationKind::SessionShorthand),
            ("as\ndiscussed", PrHygieneViolationKind::SessionShorthand),
            ("as *discussed*", PrHygieneViolationKind::SessionShorthand),
            ("Dan Kubb", PrHygieneViolationKind::ThirdPersonOwner),
        ] {
            prop_assert_eq!(find_pr_hygiene_violation(txt).map(|(k, _)| k), Some(kind));
            prop_assert!(validate_pr_text_hygiene("PR body", txt).is_err());
        }
        let valid_title = format!("feat({scope}): {} pr namespace", verb.as_str());
        let bad_title = format!("feat({scope}): add Choice 1");
        prop_assert!(parse_validated_pr_title(&valid_title).is_ok());
        prop_assert!(parse_validated_pr_title(&bad_title).is_err());

        // Standalone `--dry-run` in ANY position MUST yield DryRun or parse error, never Live!
        let mut argv = s(&["--title", &valid_title, "--intent", "A.", "--design", "B."]);
        let idx = insert_pos.min(argv.len());
        argv.insert(idx, "--dry-run".to_owned());
        if let Ok(parsed) = parse_create_args(&argv) {
            prop_assert_eq!(parsed.mode, PrExecutionMode::DryRun);
        }
        let mut edit_argv = s(&["42", "--title", &valid_title, "--intent", "A.", "--design", "B."]);
        let eidx = insert_pos.min(edit_argv.len());
        edit_argv.insert(eidx, "--dry-run".to_owned());
        if let Ok(parsed) = parse_edit_args(&edit_argv) {
            prop_assert_eq!(parsed.mode, PrExecutionMode::DryRun);
        }

        // Single-source usage lines include every closed PrCliFlag.
        let combined = format!("{CREATE_USAGE_LINE}\n{EDIT_USAGE_LINE}");
        for &flag in PrCliFlag::members() {
            prop_assert!(combined.contains(flag.as_str()));
        }
        let repo = RepoSlug::try_new("dkubb/symbiote".to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let pr_url = GitHubPrUrl::parse_for_repo("https://github.com/dkubb/symbiote/pull/318", &repo)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(pr_url.repo(), &repo);
        prop_assert!(GitHubPrUrl::parse_for_repo("https://github.com/other/repo/pull/318", &repo).is_err());
        prop_assert!(GitHubPrUrl::parse_for_repo("https://github.com/-bad/repo/pull/318", &repo).is_err());
        prop_assert!(GitHubPrUrl::parse_for_repo("https://github.com/dkubb/symbiote/pull/9999999999", &repo).is_err());
        prop_assert!(GitHubPrUrl::parse_for_repo("invalid", &repo).is_err());
    }

    #[test]
    fn pr_cli_parsers_create_edit_and_namespace_dispatch_hold_contracts(
        pr in 1..9000u32,
        draft in any::<bool>(),
    ) {
        let pr_str = pr.to_string();
        let tmp = PropTempDir::new("e2e").map_err(TestCaseError::fail)?;
        tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)
            .map_err(TestCaseError::fail)?;
        let abs_design = tmp.write("d.md", "Pure design.").map_err(TestCaseError::fail)?;
        let abs_design_s = abs_design.display().to_string();

        // Exercise CLI parser valid/error paths on create and edit.
        let create_parsed = parse_create_args(&s(&[
            "--title=feat(xtask): add pr",
            "--intent=--dry-run",
            "--design-file=d.md",
            "--dependencies",
            "- [x] #1",
            "--acceptance-file",
            "d.md",
            "--base=main",
            "--head",
            "dkubb/add/x",
            "--remote=origin",
            "--assignee",
            "octocat",
            "--draft",
            "--dry-run",
        ]))
        .map_err(TestCaseError::fail)?;
        prop_assert_eq!(create_parsed.mode, PrExecutionMode::DryRun);
        for bad in [
            s(&[]),
            s(&["--title"]),
            s(&["--intent", "--dry-run"]),
            s(&["--intent", "--dryrun"]),
            s(&["--draft=true"]),
            s(&["--title", "feat(x): add pr", "--title", "feat(x): fix pr"]),
            s(&["--title", "feat(x): add pr", "--intent", "i", "--intent-file", "f"]),
            s(&["--title", "feat(x): add pr", "--intent", "i", "--design", "d", "--base", "main", "--base", "dev"]),
            s(&["--title", "feat(x): add pr", "--intent", "i", "--design", "d", "--head", "dkubb/add/a", "--head", "dkubb/add/b"]),
            s(&["--title", "feat(x): add pr", "--intent", "i", "--design", "d", "--remote", "origin", "--remote", "up"]),
            s(&["--title", "feat(x): add pr", "--intent", "i", "--design", "d", "--assignee", "@me", "--assignee", "dkubb"]),
            s(&["--title", "feat(x): add pr", "--intent", "i"]),
            s(&["--title", "feat(x): add pr", "--design", "d"]),
            s(&["--title", "feat(x): add pr", "--intent", "i", "--design", "d", "--base", "-bad"]),
            s(&["--title", "feat(x): add pr", "--intent", "i", "--design", "d", "--remote", "-bad"]),
            s(&["--title", "feat(x): add pr", "--intent", "i", "--design", "d", "--unknown"]),
            s(&["--title", "feat(x): add pr", "--intent", "i", "--design", "d", "pos"]),
        ] {
            prop_assert!(parse_create_args(&bad).is_err());
        }

        let edit_parsed = parse_edit_args(&s(&[
            &pr_str,
            "--title",
            "docs(x): update pr docs",
            "--intent-file",
            "d.md",
            "--design",
            "D.",
            "--dependencies-file",
            "d.md",
            "--acceptance",
            "A.",
            "--assignee",
            "@me",
            "--remote",
            "origin",
            "--dry-run",
        ]))
        .map_err(TestCaseError::fail)?;
        prop_assert!(edit_parsed.changes.title().is_some());
        prop_assert!(edit_parsed.changes.body().is_some());
        prop_assert!(edit_parsed.changes.assignee().is_some());
        let edit_body_only = parse_edit_args(&s(&[&pr_str, "--intent", "I.", "--design", "D."]))
            .map_err(TestCaseError::fail)?;
        prop_assert!(edit_body_only.changes.title().is_none());
        prop_assert!(edit_body_only.changes.body().is_some());
        prop_assert!(edit_body_only.changes.assignee().is_none());
        let edit_assignee_only = parse_edit_args(&s(&[&pr_str, "--assignee", "@me"]))
            .map_err(TestCaseError::fail)?;
        prop_assert!(edit_assignee_only.changes.title().is_none());
        prop_assert!(edit_assignee_only.changes.body().is_none());
        prop_assert!(edit_assignee_only.changes.assignee().is_some());
        for bad in [
            s(&[]),
            s(&[&pr_str]),
            s(&["0", "--title", "fix(x): fix pr"]),
            s(&[&pr_str, "99", "--title", "fix(x): fix pr"]),
            s(&[&pr_str, "--draft", "--title", "fix(x): fix pr"]),
            s(&[&pr_str, "--base", "main", "--title", "fix(x): fix pr"]),
            s(&[&pr_str, "--intent", "only"]),
            s(&[&pr_str, "--title", "fix(x): fix pr", "--unknown"]),
        ] {
            prop_assert!(parse_edit_args(&bad).is_err());
        }

        // Create dry-run + live + error paths.
        let mut ok_commits = ok_commits_fn;
        let mut fail_commits = fail_commits_fn;
        let mut ok_merge = |_root: &Path, _args: &[String]| -> Result<(), String> { Ok(()) };

        let mut dry_r = ScriptRunner::new(vec![
            ok_out("dkubb/add/x\n"),
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
            ok_out(HEAD_SHA),
        ]);
        let mut dry_args = s(&[
            "--title",
            "feat(xtask): add pr",
            "--intent",
            "Replace merge-pr.",
            "--design-file",
            &abs_design_s,
            "--dry-run",
        ]);
        if draft {
            dry_args.push("--draft".to_owned());
        }
        let dry_out = run_create_with(&tmp.0, &dry_args, &mut dry_r, &mut ok_commits)
            .map_err(TestCaseError::fail)?;
        prop_assert_eq!(&dry_out.disposition, &PrCreateDisposition::DryRun);
        prop_assert!(format_create_outcome(&dry_out).contains("pr create (dry-run)"));

        let mut live_r = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(&format!("https://github.com/dkubb/symbiote/pull/{pr}\n")),
        ]);
        let mut live_args = s(&[
            "--title",
            "feat(xtask): add pr",
            "--intent",
            "Replace merge-pr.",
            "--design-file",
            "d.md",
            "--dependencies",
            "- [x] #1",
            "--acceptance",
            "- [ ] ok",
            "--head",
            "dkubb/add/x",
        ]);
        if draft {
            live_args.push("--draft".to_owned());
        }
        let live_out = run_create_with(&tmp.0, &live_args, &mut live_r, &mut ok_commits)
            .map_err(TestCaseError::fail)?;
        prop_assert!(format_create_outcome(&live_out).contains("opened"));

        // Detached HEAD, same base, drift, missing file, bad create URL, commit error.
        let mut det = ScriptRunner::new(vec![ok_out("HEAD\n")]);
        prop_assert!(
            run_create_with(
                &tmp.0,
                &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B."]),
                &mut det,
                &mut ok_commits,
            )
            .is_err()
        );
        prop_assert!(
            run_create_with(
                &tmp.0,
                &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--base", "dkubb/add/x", "--head", "dkubb/add/x"]),
                &mut ScriptRunner::new(vec![]),
                &mut ok_commits,
            )
            .is_err()
        );
        prop_assert!(
            run_create_with(
                &tmp.0,
                &s(&["--title", "feat(x): add pr", "--intent-file", "missing.md", "--design", "B.", "--head", "dkubb/add/x"]),
                &mut ScriptRunner::new(vec![]),
                &mut ok_commits,
            )
            .is_err()
        );
        let mut drift_r = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(OTHER_SHA),
            ok_out(""),
            ok_out(HEAD_SHA),
        ]);
        prop_assert!(
            run_create_with(
                &tmp.0,
                &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--head", "dkubb/add/x"]),
                &mut drift_r,
                &mut ok_commits,
            )
            .is_err()
        );
        let mut bad_url_r = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out("bad-url\n"),
        ]);
        prop_assert!(
            run_create_with(
                &tmp.0,
                &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--head", "dkubb/add/x"]),
                &mut bad_url_r,
                &mut ok_commits,
            )
            .is_err()
        );
        // Exercise template-missing, blank section, bad local SHA, and commit-validator error paths.
        prop_assert!(
            run_create_with(
                Path::new("/nonexistent-prop-tpl"),
                &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--head", "dkubb/add/x"]),
                &mut ScriptRunner::new(vec![]),
                &mut ok_commits,
            )
            .is_err()
        );
        for blank in [
            s(&["--title", "feat(x): add pr", "--intent", " ", "--design", "B.", "--head", "dkubb/add/x"]),
            s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", " ", "--head", "dkubb/add/x"]),
            s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--dependencies", " ", "--head", "dkubb/add/x"]),
            s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--acceptance", " ", "--head", "dkubb/add/x"]),
        ] {
            prop_assert!(
                run_create_with(&tmp.0, &blank, &mut ScriptRunner::new(vec![]), &mut ok_commits)
                    .is_err()
            );
        }
        let mut bad_local_r = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
            ok_out("not-a-sha"),
        ]);
        prop_assert!(
            run_create_with(
                &tmp.0,
                &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--head", "dkubb/add/x"]),
                &mut bad_local_r,
                &mut ok_commits,
            )
            .is_err()
        );
        let mut create_commit_err = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
            ok_out(HEAD_SHA),
        ]);
        prop_assert!(
            run_create_with(
                &tmp.0,
                &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--head", "dkubb/add/x"]),
                &mut create_commit_err,
                &mut fail_commits,
            )
            .is_err()
        );
        // Exercise `commit_msg::validate_candidate_range` directly in property suite.
        let sha_base = FullGitSha::try_new(BASE_SHA.to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        let sha_head = FullGitSha::try_new(HEAD_SHA.to_owned())
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(crate::commit_msg::validate_candidate_range(&tmp.0, &sha_base, &sha_head).is_err());

        // Edit dry-run, live (all fields + body-only without title/assignee), and error paths.
        let pr_j = edit_json(pr, "OPEN", draft, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY);
        let mut edit_dry = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(&pr_j),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
        ]);
        let edit_dry_out = run_edit_with(
            &tmp.0,
            &s(&[&pr_str, "--assignee", "@me", "--dry-run"]),
            &mut edit_dry,
            &mut ok_commits,
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(format_edit_outcome(&edit_dry_out).contains("(dry-run)"));

        let mut edit_live = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(&pr_j),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
            ok_out(""),
        ]);
        let edit_live_out = run_edit_with(
            &tmp.0,
            &s(&[&pr_str, "--title", "feat(x): add new title", "--intent", "I.", "--design", "D.", "--assignee", "@me"]),
            &mut edit_live,
            &mut ok_commits,
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(format_edit_outcome(&edit_live_out).contains("updated"));

        let mut edit_body_live = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(&pr_j),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
            ok_out(""),
        ]);
        let edit_body_out = run_edit_with(
            &tmp.0,
            &s(&[&pr_str, "--intent", "I.", "--design", "D."]),
            &mut edit_body_live,
            &mut ok_commits,
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(!format_edit_outcome(&edit_body_out).contains("add-assignee:"));

        for bad_snapshot in [
            ok_out("bad-json"),
            ok_out(&edit_json(0, "OPEN", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY)),
            ok_out(&edit_json(pr, "CLOSED", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY)),
            ok_out(&edit_json(pr + 1, "OPEN", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY)),
            ok_out(&edit_json(pr, "OPEN", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY).replace(&format!("https://github.com/dkubb/symbiote/pull/{pr}"), "")),
            ok_out(&edit_json(pr, "BAD", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY)),
            ok_out(&edit_json(pr, "OPEN", false, "bad", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY)),
            ok_out(&edit_json(pr, "OPEN", false, "dkubb/add/x", "bad", "feat(x): add pr", CLEAN_RETAINED_BODY)),
            ok_out(&edit_json(pr, "OPEN", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY).replace("\"main\"", "\"-bad\"")),
            ok_out(&edit_json(pr, "OPEN", false, "dkubb/add/x", HEAD_SHA, "bad title", CLEAN_RETAINED_BODY)),
            ok_out(&edit_json(pr, "OPEN", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", "<!-- x -->")),
            ok_out(&edit_json(pr, "OPEN", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", "Clean.")),
            ok_out(&edit_json(pr, "OPEN", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", "> ## Intent\n\nA.\n\n## Design\n\nB.")),
            ok_out(&edit_json(pr, "OPEN", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", "## Intent\n\n<h2>Design</h2>\n\n## Design\n\nB.")),
            err_out("gh err"),
        ] {
            let mut r = ScriptRunner::new(vec![
                ok_out(REPO_VIEW_OK),
                ok_out(REMOTE_URL),
                ok_out(REMOTE_URL),
                bad_snapshot,
            ]);
            prop_assert!(
                run_edit_with(&tmp.0, &s(&[&pr_str, "--assignee", "@me", "--dry-run"]), &mut r, &mut ok_commits)
                    .is_err()
            );
        }

        let wrong_url_pr = pr_j.replace(&format!("/pull/{pr}"), &format!("/pull/{}", pr + 1));
        let mut wrong_url_r = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(&wrong_url_pr),
        ]);
        prop_assert!(
            run_edit_with(&tmp.0, &s(&[&pr_str, "--assignee", "@me", "--dry-run"]), &mut wrong_url_r, &mut ok_commits)
                .is_err()
        );
        let mut moved_r = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(&pr_j),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(OTHER_SHA),
            ok_out(""),
        ]);
        prop_assert!(
            run_edit_with(&tmp.0, &s(&[&pr_str, "--assignee", "@me", "--dry-run"]), &mut moved_r, &mut ok_commits)
                .is_err()
        );
        let mut fail_c_r = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(&pr_j),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
        ]);
        prop_assert!(
            run_edit_with(&tmp.0, &s(&[&pr_str, "--assignee", "@me", "--dry-run"]), &mut fail_c_r, &mut fail_commits)
                .is_err()
        );

        // Namespace routing + `PR_EDIT_VIEW_JSON_FIELDS` usage.
        prop_assert!(PR_EDIT_VIEW_JSON_FIELDS.contains("headRefOid"));
        prop_assert!(run(&tmp.0, &[]).is_err());
        prop_assert!(
            run_with_runner(&tmp.0, &[], &mut ScriptRunner::new(vec![]), &mut ok_commits, &mut ok_merge)
                .is_err()
        );
        prop_assert!(
            run_with_runner(&tmp.0, &s(&["bogus"]), &mut ScriptRunner::new(vec![]), &mut ok_commits, &mut ok_merge)
                .is_err()
        );
        prop_assert!(
            run_with_runner(&tmp.0, &s(&["merge", &pr_str]), &mut ScriptRunner::new(vec![]), &mut ok_commits, &mut ok_merge)
                .is_ok()
        );
        let mut c_disp = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
            ok_out(HEAD_SHA),
        ]);
        prop_assert!(
            run_with_runner(
                &tmp.0,
                &s(&["create", "--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--head", "dkubb/add/x", "--dry-run"]),
                &mut c_disp,
                &mut ok_commits,
                &mut ok_merge,
            )
            .is_ok()
        );
        let mut e_disp = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(&pr_j),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
        ]);
        prop_assert!(
            run_with_runner(
                &tmp.0,
                &s(&["edit", &pr_str, "--assignee", "@me", "--dry-run"]),
                &mut e_disp,
                &mut ok_commits,
                &mut ok_merge,
            )
            .is_ok()
        );
    }

    #[test]
    fn pr_error_paths_and_partial_live_edit_hold_fail_closed_invariants(pr in 1..9000u32) {
        let pr_str = pr.to_string();
        let tmp = PropTempDir::new("errs").map_err(TestCaseError::fail)?;
        let mut ok_commits = ok_commits_fn;
        let mut ok_merge = |_root: &Path, _args: &[String]| -> Result<(), String> { Ok(()) };

        // Ambiguous optional comment + invalid template on disk + body hygiene failure.
        let both_opt = "## Intent\n<!-- i -->\n## Design\n<!-- d -->\n<!--\n## Dependencies\n## Acceptance\n-->\n";
        prop_assert!(ParsedPrTemplate::parse(both_opt).is_err());
        let nested_tpl = format!("> ## Extra\n\n{REAL_TEMPLATE}");
        let ok_i = PrSectionContent::parse_multiline("Clean intent.").map_err(TestCaseError::fail)?;
        let ok_d = PrSectionContent::parse_multiline("Clean design.").map_err(TestCaseError::fail)?;
        prop_assert!(
            render_pr_body_from_template(&nested_tpl, &PrBodySections::new(ok_i, ok_d, None, None))
                .is_err()
        );
        let bad_retained = edit_json(
            pr,
            "OPEN",
            false,
            "dkubb/add/a",
            HEAD_SHA,
            "feat(x): add pr",
            "## Intent\n\nA.\n\n## Design\n\nB.\n\n## Extra\n\nC.",
        );
        let mut bad_ret_r = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(&bad_retained),
        ]);
        prop_assert!(
            run_edit_with(
                &tmp.0,
                &s(&[&pr_str, "--assignee", "@me", "--dry-run"]),
                &mut bad_ret_r,
                &mut ok_commits,
            )
            .is_err()
        );
        tmp.write(".github/pull_request_template.md", "## Intent\n<!-- unclosed")
            .map_err(TestCaseError::fail)?;
        prop_assert!(
            run_create_with(
                &tmp.0,
                &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--head", "dkubb/add/x"]),
                &mut ScriptRunner::new(vec![]),
                &mut ok_commits,
            )
            .is_err()
        );
        prop_assert!(
            run_edit_with(
                &tmp.0,
                &s(&[&pr_str, "--intent", "A.", "--design", "B."]),
                &mut ScriptRunner::new(vec![]),
                &mut ok_commits,
            )
            .is_err()
        );
        tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)
            .map_err(TestCaseError::fail)?;
        let bad_intent = PrSectionContent::parse_multiline("Pick Choice 1.")
            .map_err(TestCaseError::fail)?;
        let design = PrSectionContent::parse_multiline("Pure design.")
            .map_err(TestCaseError::fail)?;
        prop_assert!(
            render_pr_body_from_template(
                REAL_TEMPLATE,
                &PrBodySections::new(bad_intent, design, None, None),
            )
            .is_err()
        );

        // Tokenizer `=` value detection, unknown `--k=v`, invalid/duplicate create & edit flags.
        for bad in [
            s(&["--intent", "--title=foo"]),
            s(&["--bogus=val"]),
            s(&["--title", "bad", "--intent", "A.", "--design", "B."]),
            s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--head", "bad"]),
            s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--assignee", "-bad"]),
        ] {
            prop_assert!(parse_create_args(&bad).is_err());
        }
        for bad in [
            s(&[&pr_str, "--title", "fix(x): fix pr", "--title", "fix(x): add pr"]),
            s(&[&pr_str, "--intent", "A.", "--intent", "B."]),
            s(&[&pr_str, "--title", "bad"]),
            s(&[&pr_str, "--assignee", "@me", "--assignee", "octocat"]),
            s(&[&pr_str, "--assignee", "-bad"]),
            s(&[&pr_str, "--remote", "origin", "--remote", "up", "--assignee", "@me"]),
            s(&[&pr_str, "--remote", "-bad", "--assignee", "@me"]),
        ] {
            prop_assert!(parse_edit_args(&bad).is_err());
        }
        prop_assert!(run_create_with(&tmp.0, &[], &mut ScriptRunner::new(vec![]), &mut ok_commits).is_err());
        prop_assert!(run_edit_with(&tmp.0, &[], &mut ScriptRunner::new(vec![]), &mut ok_commits).is_err());
        prop_assert!(run_with_runner(&tmp.0, &s(&["create"]), &mut ScriptRunner::new(vec![]), &mut ok_commits, &mut ok_merge).is_err());
        prop_assert!(run_with_runner(&tmp.0, &s(&["edit"]), &mut ScriptRunner::new(vec![]), &mut ok_commits, &mut ok_merge).is_err());

        // `resolve_head_branch` empty/padded stdout & command error + `verify_create_range` / `execute_gh_pr_create` errors.
        for head_step in [ok_out("\n"), ok_out("   \n"), ok_out("dkubb/add/x\u{00a0}\n"), err_out("git err")] {
            prop_assert!(
                run_create_with(
                    &tmp.0,
                    &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B."]),
                    &mut ScriptRunner::new(vec![head_step]),
                    &mut ok_commits,
                )
                .is_err()
            );
        }
        for steps in [
            vec![err_out("gh err")],
            vec![ok_out("not-json")],
            vec![ok_out(REPO_VIEW_BAD_SLUG)],
            vec![ok_out(REPO_VIEW_GHE)],
            vec![ok_out(REPO_VIEW_OTHER), ok_out(REMOTE_URL), ok_out(REMOTE_URL)],
            vec![ok_out(REPO_VIEW_OK), ok_out(REMOTE_URL), ok_out(REMOTE_URL), err_out("base"), ok_out("")],
            vec![ok_out(REPO_VIEW_OK), ok_out(REMOTE_URL), ok_out(REMOTE_URL), ok_out(""), ok_out(BASE_SHA), ok_out(""), err_out("head"), ok_out("")],
            vec![ok_out(REPO_VIEW_OK), ok_out(REMOTE_URL), ok_out(REMOTE_URL), ok_out(""), ok_out(BASE_SHA), ok_out(""), ok_out(""), ok_out(HEAD_SHA), ok_out(""), err_out("rev")],
            vec![ok_out(REPO_VIEW_OK), ok_out(REMOTE_URL), ok_out(REMOTE_URL), ok_out(""), ok_out(BASE_SHA), ok_out(""), ok_out(""), ok_out(HEAD_SHA), ok_out(""), ok_out(HEAD_SHA)],
            vec![ok_out(REPO_VIEW_OK), ok_out(REMOTE_URL), ok_out(REMOTE_URL), ok_out(""), ok_out(BASE_SHA), ok_out(""), ok_out(""), ok_out(HEAD_SHA), ok_out(""), ok_out(HEAD_SHA), err_out("gh create")],
            vec![
                ok_out(REPO_VIEW_OK),
                ok_out(REMOTE_URL),
                ok_out(REMOTE_URL),
                ok_out(""),
                ok_out(BASE_SHA),
                ok_out(""),
                ok_out(""),
                ok_out(HEAD_SHA),
                ok_out(""),
                ok_out(HEAD_SHA),
                CommandOutput {
                    status_code: Some(1),
                    stdout: format!("https://github.com/dkubb/symbiote/pull/{pr}\n"),
                    stderr: "partial".to_owned(),
                },
            ],
        ] {
            prop_assert!(
                run_create_with(
                    &tmp.0,
                    &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--head", "dkubb/add/x"]),
                    &mut ScriptRunner::new(steps),
                    &mut ok_commits,
                )
                .is_err()
            );
        }

        // `verify_edit_range` errors + live edit without `--body` (title-only) + `gh pr edit` failure.
        let pr_j = edit_json(pr, "OPEN", false, "dkubb/add/x", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY);
        let other_repo_pr = pr_j.replace("dkubb/symbiote", "other/repo");
        for steps in [
            vec![err_out("repo")],
            vec![ok_out("not-json")],
            vec![ok_out(REPO_VIEW_BAD_SLUG)],
            vec![ok_out(REPO_VIEW_GHE)],
            vec![ok_out(REPO_VIEW_OTHER), ok_out(REMOTE_URL), ok_out(REMOTE_URL)],
            vec![ok_out(REPO_VIEW_OK), ok_out(REMOTE_URL), ok_out(REMOTE_URL), ok_out(&other_repo_pr)],
            vec![ok_out(REPO_VIEW_OK), ok_out(REMOTE_URL), ok_out(REMOTE_URL), ok_out(&pr_j), err_out("base"), ok_out("")],
            vec![ok_out(REPO_VIEW_OK), ok_out(REMOTE_URL), ok_out(REMOTE_URL), ok_out(&pr_j), ok_out(""), ok_out(BASE_SHA), ok_out(""), err_out("head"), ok_out("")],
            vec![ok_out(REPO_VIEW_OK), ok_out(REMOTE_URL), ok_out(REMOTE_URL), ok_out(&pr_j), ok_out(""), ok_out(BASE_SHA), ok_out(""), ok_out(""), ok_out(HEAD_SHA), ok_out(""), err_out("gh edit")],
        ] {
            prop_assert!(
                run_edit_with(&tmp.0, &s(&[&pr_str, "--title", "fix(x): update title"]), &mut ScriptRunner::new(steps), &mut ok_commits)
                    .is_err()
            );
        }
        let mut live_title_only = ScriptRunner::new(vec![
            ok_out(REPO_VIEW_OK),
            ok_out(REMOTE_URL),
            ok_out(REMOTE_URL),
            ok_out(&pr_j),
            ok_out(""),
            ok_out(BASE_SHA),
            ok_out(""),
            ok_out(""),
            ok_out(HEAD_SHA),
            ok_out(""),
            ok_out(""),
        ]);
        let title_only_out = run_edit_with(
            &tmp.0,
            &s(&[&pr_str, "--title", "fix(x): update title only"]),
            &mut live_title_only,
            &mut ok_commits,
        )
        .map_err(TestCaseError::fail)?;
        prop_assert!(title_only_out.rendered_body.is_none());

        // Exercise `commit_msg::validate_candidate_range` on a real Git repo in property suite
        // (including pinned-head `plan.yaml`, `docs/plan-archive.yaml`, and strict UTF-8 rejection).
        let git_bin = |args: &[&str]| -> Result<String, TestCaseError> {
            static PROP_TICK: AtomicU64 = AtomicU64::new(1_798_810_000);
            let ts = format!("{} +0000", PROP_TICK.fetch_add(1, Ordering::Relaxed));
            #[expect(clippy::disallowed_methods, reason = "real-Git property test for validate_candidate_range")]
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&tmp.0)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_AUTHOR_NAME", "Dan Kubb")
                .env("GIT_AUTHOR_EMAIL", "github@dan.kubb.ca")
                .env("GIT_COMMITTER_NAME", "Dan Kubb")
                .env("GIT_COMMITTER_EMAIL", "github@dan.kubb.ca")
                .env("GIT_AUTHOR_DATE", &ts)
                .env("GIT_COMMITTER_DATE", &ts)
                .output()
                .map_err(|e| TestCaseError::fail(e.to_string()))?;
            if !out.status.success() {
                return Err(TestCaseError::fail(String::from_utf8_lossy(&out.stderr).into_owned()));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
        };
        drop(git_bin(&["init", "-b", "main"])?);
        tmp.write("plan.yaml", "tasks:\n  - id: T-PROP-PR\n    title: P\n    description: P\n    status: pending\n")
            .map_err(TestCaseError::fail)?;
        drop(git_bin(&["add", "plan.yaml"])?);
        drop(git_bin(&["commit", "-m", "Add prop base\n\nTask: T-PROP-PR"])?);
        let base_s = FullGitSha::try_new(git_bin(&["rev-parse", "HEAD"])?)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        tmp.write("p0.txt", "no-archive\n").map_err(TestCaseError::fail)?;
        drop(git_bin(&["add", "p0.txt"])?);
        drop(git_bin(&["commit", "-m", "Add commit without archive\n\nTask: T-PROP-PR"])?);
        let no_arch_head = FullGitSha::try_new(git_bin(&["rev-parse", "HEAD"])?)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(
            crate::commit_msg::validate_candidate_range(&tmp.0, &base_s, &no_arch_head)
                .map_err(TestCaseError::fail)?,
            nz(1).map_err(TestCaseError::fail)?
        );
        tmp.write("docs/plan-archive.yaml", "tasks:\n  - id: T-PROP-ARCH\n    title: A\n    description: A\n    status: done\n")
            .map_err(TestCaseError::fail)?;
        drop(git_bin(&["add", "docs/plan-archive.yaml"])?);
        drop(git_bin(&["commit", "-m", "Add prop archive\n\nTask: T-PROP-ARCH"])?);
        let head_s = FullGitSha::try_new(git_bin(&["rev-parse", "HEAD"])?)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(
            crate::commit_msg::validate_candidate_range(&tmp.0, &no_arch_head, &head_s)
                .map_err(TestCaseError::fail)?,
            nz(1).map_err(TestCaseError::fail)?
        );
        fs::write(tmp.0.join("docs/plan-archive.yaml"), b"tasks: [broken\n")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        drop(git_bin(&["add", "docs/plan-archive.yaml"])?);
        drop(git_bin(&["commit", "-m", "Change archive yaml\n\nTask: T-PROP-PR"])?);
        let bad_arch_yaml = FullGitSha::try_new(git_bin(&["rev-parse", "HEAD"])?)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(crate::commit_msg::validate_candidate_range(&tmp.0, &base_s, &bad_arch_yaml).is_err());
        fs::write(tmp.0.join("docs/plan-archive.yaml"), b"tasks:\n  - id: T-PROP-ARCH\n    title: \xff\n")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        drop(git_bin(&["add", "docs/plan-archive.yaml"])?);
        drop(git_bin(&["commit", "-m", "Change archive bytes\n\nTask: T-PROP-PR"])?);
        let bad_arch = FullGitSha::try_new(git_bin(&["rev-parse", "HEAD"])?)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(crate::commit_msg::validate_candidate_range(&tmp.0, &base_s, &bad_arch).is_err());
        fs::write(tmp.0.join("plan.yaml"), b"tasks: [broken\n")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        drop(git_bin(&["add", "plan.yaml"])?);
        drop(git_bin(&["commit", "-m", "Change plan yaml\n\nTask: T-PROP-PR"])?);
        let bad_plan_yaml = FullGitSha::try_new(git_bin(&["rev-parse", "HEAD"])?)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(crate::commit_msg::validate_candidate_range(&tmp.0, &base_s, &bad_plan_yaml).is_err());
        fs::write(tmp.0.join("plan.yaml"), b"tasks:\n  - id: T-PROP-PR\n    title: \xff\n")
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        drop(git_bin(&["add", "plan.yaml"])?);
        drop(git_bin(&["commit", "-m", "Change plan bytes\n\nTask: T-PROP-PR"])?);
        let bad_plan = FullGitSha::try_new(git_bin(&["rev-parse", "HEAD"])?)
            .map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert!(crate::commit_msg::validate_candidate_range(&tmp.0, &base_s, &bad_plan).is_err());
    }
}
