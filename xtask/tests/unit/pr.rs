use std::collections::VecDeque;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use super::{
    CREATE_USAGE_LINE, EDIT_USAGE_LINE, GitHubPrUrl, PR_EDIT_VIEW_JSON_FIELDS, ParsedPrTemplate,
    PrCreateDisposition, SectionInput, find_pr_hygiene_violation, format_create_outcome,
    format_edit_outcome, parse_create_args, parse_edit_args, parse_validated_pr_title,
    render_pr_body_from_template, run, run_create_with, run_edit_with, run_with_runner,
    validate_pr_text_hygiene,
};
use crate::commit_msg;
use crate::domain::{
    FullGitSha, PrAssignee, PrBodySections, PrCliFlag, PrExecutionMode, PrHygieneViolationKind,
    PrSectionContent, PullRequestNumber, RepoSlug,
};
use crate::merge_pr::{CommandOutput, CommandRunner};

const BASE_SHA: &str = "2ec9668744b4bf438746a3c399f34a9eb2d31e05";
const HEAD_SHA: &str = "86db1300b8af1ab07b340fb9cff47d4a8563e1d1";
const OTHER_SHA: &str = "1111111111111111111111111111111111111111";
const REMOTE_URL: &str = "https://github.com/dkubb/symbiote.git\n";
const REPO_VIEW_ARGS: &[&str] = &["repo", "view", "--json", "nameWithOwner,url"];
const REPO_VIEW_OK: &str =
    r#"{"nameWithOwner":"dkubb/symbiote","url":"https://github.com/dkubb/symbiote"}"#;
const REPO_VIEW_OTHER: &str =
    r#"{"nameWithOwner":"other/repo","url":"https://github.com/other/repo"}"#;
const REPO_VIEW_GHE: &str =
    r#"{"nameWithOwner":"dkubb/symbiote","url":"https://ghe.example.com/dkubb/symbiote"}"#;
const REPO_VIEW_BAD_SLUG: &str =
    r#"{"nameWithOwner":"invalid","url":"https://github.com/invalid"}"#;
const FETCH_MAIN: &[&str] =
    &["fetch", "--no-tags", "__symbiote_verified", "+refs/heads/main:refs/symbiote-tmp/fetch"];
const FETCH_HEAD_BRANCH: &[&str] = &[
    "fetch",
    "--no-tags",
    "__symbiote_verified",
    "+refs/heads/dkubb/add/xtask-pr-namespace:refs/symbiote-tmp/fetch",
];
const FETCH_HEAD_X: &[&str] = &[
    "fetch",
    "--no-tags",
    "__symbiote_verified",
    "+refs/heads/dkubb/add/x:refs/symbiote-tmp/fetch",
];
const FETCH_PR317: &[&str] =
    &["fetch", "--no-tags", "__symbiote_verified", "+refs/pull/317/head:refs/symbiote-tmp/fetch"];
const REV_PARSE_TEMP_FETCH: &[&str] =
    &["rev-parse", "--verify", "--quiet", "refs/symbiote-tmp/fetch^{commit}"];
const DELETE_TEMP_FETCH: &[&str] = &["update-ref", "-d", "refs/symbiote-tmp/fetch"];

const REAL_TEMPLATE: &str = "## Intent\n\n<!--\nTell one linear story.\n-->\n\n## Design\n\n<!--\nExplain the key choices.\n-->\n\n<!--\nInclude this section only when needed.\n\n## Dependencies\n\n- [x] #123\n-->\n\n<!--\nInclude this section only when needed.\n\n## Acceptance\n\n- [ ] Verify manual behavior.\n-->\n";
const CLEAN_RETAINED_BODY: &str = "## Intent\n\nClean intent.\n\n## Design\n\nClean design.";

fn assert_drained_err<T>(
    result: Result<T, String>,
    runner: &MockRunner,
    expected_needle: &str,
) -> Result<(), String> {
    let err =
        result.err().ok_or_else(|| format!("expected error containing `{expected_needle}`"))?;
    runner.assert_drained();
    assert!(
        err.contains(expected_needle),
        "expected error containing `{expected_needle}`, got: {err}"
    );
    Ok(())
}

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
    NonZeroUsize::new(val).ok_or_else(|| format!("expected non-zero commit count, got {val}"))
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

fn normalize_mock_arg(arg: &str) -> String {
    if arg.starts_with("__symbiote_verified_") {
        return "__symbiote_verified".to_owned();
    }
    if let Some(pos) = arg.find("refs/symbiote-tmp/fetch-") {
        let after_prefix = &arg[pos + "refs/symbiote-tmp/fetch-".len()..];
        let hex_len = after_prefix.bytes().take_while(u8::is_ascii_hexdigit).count();
        return format!("{}refs/symbiote-tmp/fetch{}", &arg[..pos], &after_prefix[hex_len..]);
    }
    arg.to_owned()
}

struct MockRunner {
    steps: VecDeque<(String, Vec<String>, Result<CommandOutput, String>)>,
}

impl MockRunner {
    fn new(steps: Vec<(&str, &[&str], CommandOutput)>) -> Self {
        Self { steps: steps.into_iter().map(|(p, a, o)| (p.to_owned(), s(a), Ok(o))).collect() }
    }

    fn push_spawn_err(&mut self, program: &str, args: &[&str], err: &str) {
        self.steps.push_back((program.to_owned(), s(args), Err(err.to_owned())));
    }

    fn assert_drained(&self) {
        assert!(self.steps.is_empty(), "unconsumed mock steps: {:?}", self.steps);
    }
}

impl CommandRunner for MockRunner {
    fn run(&mut self, program: &str, args: &[&str], _cwd: &Path) -> Result<CommandOutput, String> {
        let norm: Vec<String> = args.iter().map(|arg| normalize_mock_arg(arg)).collect();
        let next = self.steps.pop_front();
        assert!(
            next.is_some(),
            "unexpected command `{program} {}` after mock queue exhausted",
            norm.join(" ")
        );
        let Some((exp_prog, exp_args, result)) = next else {
            return Err("mock queue exhausted".to_owned());
        };
        assert_eq!(program, exp_prog, "unexpected program");
        assert_eq!(norm, exp_args, "unexpected args for `{program}`");
        result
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

struct PrTempDir {
    path: PathBuf,
}

impl PrTempDir {
    fn new(label: &str) -> Result<Self, String> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("symbiote-pr-unit-{label}-{}-{id}", std::process::id()));
        fs::create_dir_all(&path).map_err(|err| format!("create temp dir: {err}"))?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }

    fn write(&self, rel: &str, content: &str) -> Result<PathBuf, String> {
        let full = self.path.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).map_err(|err| format!("mkdir: {err}"))?;
        }
        fs::write(&full, content).map_err(|err| format!("write: {err}"))?;
        Ok(full)
    }
}

impl Drop for PrTempDir {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.path));
    }
}

fn editable_pr_json(
    number: u32,
    state: &str,
    is_draft: bool,
    head_ref: &str,
    head_oid: &str,
    title: &str,
    body: &str,
) -> String {
    serde_json::json!({
        "number": number,
        "url": format!("https://github.com/dkubb/symbiote/pull/{number}"),
        "state": state,
        "isDraft": is_draft,
        "baseRefName": "main",
        "headRefName": head_ref,
        "headRefOid": head_oid,
        "title": title,
        "body": body,
    })
    .to_string()
}

#[expect(
    clippy::disallowed_methods,
    reason = "unit test exercises real git CLI inside an isolated temp repository"
)]
fn run_git_ok(cwd: &Path, args: &[&str]) -> Result<String, String> {
    static TICK: AtomicU64 = AtomicU64::new(1_798_800_000);
    let ts = format!("{} +0000", TICK.fetch_add(1, Ordering::Relaxed));
    let out = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Dan Kubb")
        .env("GIT_AUTHOR_EMAIL", "github@dan.kubb.ca")
        .env("GIT_COMMITTER_NAME", "Dan Kubb")
        .env("GIT_COMMITTER_EMAIL", "github@dan.kubb.ca")
        .env("GIT_AUTHOR_DATE", &ts)
        .env("GIT_COMMITTER_DATE", &ts)
        .output()
        .map_err(|err| format!("git spawn: {err}"))?;
    if !out.status.success() {
        return Err(format!("git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr)));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

#[test]
fn template_parser_substitutes_slots_and_blocks_heading_spoofing() -> Result<(), String> {
    let intent = PrSectionContent::parse_multiline("Replace merge-pr.\nKeep checks strict.")?;
    let design = PrSectionContent::parse_multiline("Keep parsing pure and typed.")?;
    let minimal = PrBodySections::new(intent.clone(), design.clone(), None, None);
    let rendered = render_pr_body_from_template(&format!("\n{REAL_TEMPLATE}"), &minimal)?;
    assert_eq!(
        rendered.as_str(),
        "## Intent\n\nReplace merge-pr.\nKeep checks strict.\n\n## Design\n\nKeep parsing pure and typed."
    );

    let deps = PrSectionContent::parse_multiline("- [x] #314")?;
    let acc = PrSectionContent::parse_multiline("- [ ] Verify dry-run output.")?;
    let full = PrBodySections::new(intent.clone(), design.clone(), Some(deps), Some(acc));
    let full_rendered = render_pr_body_from_template(REAL_TEMPLATE, &full)?;
    assert!(full_rendered.as_str().contains("## Dependencies\n\n- [x] #314"));
    assert!(full_rendered.as_str().contains("## Acceptance\n\n- [ ] Verify dry-run output."));

    // Spoofing attack: malformed template missing `## Design` must fail BEFORE inserting
    // an Intent section ending in `## Design`.
    let missing_design_heading = "## Intent\n\n<!-- a -->\n\n<!-- b -->\n\n<!--\n## Dependencies\n-->\n\n<!--\n## Acceptance\n-->\n";
    let spoof_intent = PrSectionContent::parse_multiline("Normal intent.\n\n## Design")?;
    let spoof_sections = PrBodySections::new(spoof_intent, design, None, None);
    assert!(render_pr_body_from_template(missing_design_heading, &spoof_sections).is_err());

    // Fenced code blocks (` ``` ` and `~~~`) containing `## Intent` or `## Design` are ignored
    // as literal code examples rather than template slots.
    let fenced_template =
        format!("```markdown\n## Intent\n~~~\n```\n\n~~~\n## Design\n~~~\n\n{REAL_TEMPLATE}");
    let fenced_rendered = render_pr_body_from_template(&fenced_template, &minimal)?;
    assert!(fenced_rendered.as_str().contains("## Intent\n\nReplace merge-pr."));

    // Rendered body exceeding GitHub's 65,536-byte limit fails closed via PrBodyText.
    let huge_a = PrSectionContent::parse_multiline(&"a".repeat(32_768))?;
    let huge_b = PrSectionContent::parse_multiline(&"b".repeat(32_768))?;
    let huge_c = PrSectionContent::parse_multiline(&"c".repeat(128))?;
    let huge_sections = PrBodySections::new(huge_a, huge_b, Some(huge_c), None);
    assert!(render_pr_body_from_template(REAL_TEMPLATE, &huge_sections).is_err());

    for bad_template in [
        "stray --> outside\n<!-- x -->",
        "## Intent\ntext <!-- unclosed",
        "<pre>raw html</pre>\n## Intent\n<!-- a -->\n## Design\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
        "```md\n## Intent\n```\n<!-- a -->\n## Design\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
        "## Intent<!-- inline opener -->\n## Design\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
        "## Intent\n<!-- unclosed",
        "## Intent\n<!-- nested <!-- bad -->",
        "## Intent\n<!-- extra --> -->",
        "## Intent\n<!--\nnested <!-- inside\n-->",
        "## Intent\n<!--\nmid --> trailing\n-->",
        "## Intent\n<!--\nextra --> -->",
        "## Intent\n<!-- a --> trailing",
        "## Other\n<!-- unknown -->",
        "## Other\n<!--\nunknown multi\n-->",
        "## Intent\n<!-- open <!-- bad\n-->",
        "## Intent\n<!-- a -->\n<!-- dup -->\n## Design\n<!-- b -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
        "## Design\n<!-- b -->\n## Intent\n<!-- a -->\n<!--\n## Dependencies\n-->\n<!--\n## Acceptance\n-->",
        "## Intent\n<!-- a -->\n--> stray tail",
        "## Intent\n<!-- a -->\n## Design\n<!-- b -->",
    ] {
        assert!(
            ParsedPrTemplate::parse(bad_template).is_err(),
            "expected malformed template failure for `{bad_template}`"
        );
    }
    Ok(())
}

#[test]
fn hygiene_validator_rejects_comments_shorthand_and_third_person_owner() -> Result<(), String> {
    assert_eq!(find_pr_hygiene_violation("Add clean option a caller can pass."), None);
    assert_eq!(find_pr_hygiene_violation("```mermaid\nflowchart LR\n  A --> B\n```"), None);
    assert!(parse_validated_pr_title("feat(xtask): replace merge-pr with pr namespace").is_ok());

    for (text, expected) in [
        ("Keep <!-- todo --> out.", PrHygieneViolationKind::HtmlComment),
        ("Follow Choice 1 here.", PrHygieneViolationKind::SessionShorthand),
        ("Follow Choice         1 here.", PrHygieneViolationKind::SessionShorthand),
        ("Follow Choice **1** here.", PrHygieneViolationKind::SessionShorthand),
        ("Implement option 2 cleanly.", PrHygieneViolationKind::SessionShorthand),
        ("Ship Option B now.", PrHygieneViolationKind::SessionShorthand),
        ("Ship **Option** B now.", PrHygieneViolationKind::SessionShorthand),
        ("Pick option B now.", PrHygieneViolationKind::SessionShorthand),
        ("Pick choice A now.", PrHygieneViolationKind::SessionShorthand),
        ("Update as discussed earlier.", PrHygieneViolationKind::SessionShorthand),
        ("Update as\ndiscussed earlier.", PrHygieneViolationKind::SessionShorthand),
        ("Update as *discussed* earlier.", PrHygieneViolationKind::SessionShorthand),
        ("Adjust per our chat.", PrHygieneViolationKind::SessionShorthand),
        ("Built in this session.", PrHygieneViolationKind::SessionShorthand),
        ("Reviewed by Dan before merge.", PrHygieneViolationKind::ThirdPersonOwner),
        ("Reviewed by **Dan** before merge.", PrHygieneViolationKind::ThirdPersonOwner),
        ("Matches Dan's preference.", PrHygieneViolationKind::ThirdPersonOwner),
        ("Ask Dan Kubb later.", PrHygieneViolationKind::ThirdPersonOwner),
        ("Notify the repository owner.", PrHygieneViolationKind::ThirdPersonOwner),
    ] {
        let found = find_pr_hygiene_violation(text).ok_or_else(|| format!("missed `{text}`"))?;
        assert_eq!(found.0, expected, "wrong violation kind for `{text}`");
        assert!(validate_pr_text_hygiene("PR body", text).is_err());
    }
    assert!(parse_validated_pr_title("feat(xtask): add Option B").is_err());
    assert!(parse_validated_pr_title("feat(xtask): add option B").is_err());
    Ok(())
}

#[test]
fn github_pr_url_validates_repo_and_number_and_usage_lines_cover_all_flags() -> Result<(), String> {
    let repo = RepoSlug::try_new("dkubb/symbiote".to_owned()).map_err(|e| e.to_string())?;
    let parsed =
        GitHubPrUrl::parse_for_repo("https://github.com/dkubb/symbiote/pull/318\n", &repo)?;
    assert_eq!(parsed.as_str(), "https://github.com/dkubb/symbiote/pull/318");
    assert_eq!(parsed.pr_number(), PullRequestNumber::from_u32(318).ok_or("318")?);
    assert_eq!(parsed.repo(), &repo);

    let long_owner_url = format!("https://github.com/{}/repo/pull/318", "a".repeat(40));
    let long_repo_url = format!("https://github.com/dkubb/{}/pull/318", "r".repeat(101));
    for bad in [
        "",
        "not a url",
        "https://example.com/dkubb/symbiote/pull/1",
        "https://github.com/other/repo/pull/318",
        "https://github.com/-bad/repo/pull/318",
        long_owner_url.as_str(),
        long_repo_url.as_str(),
        "https://github.com/dkubb/symbiote/pull/9999999999",
    ] {
        assert!(GitHubPrUrl::parse_for_repo(bad, &repo).is_err(), "expected error for `{bad}`");
    }

    let combined = format!("{CREATE_USAGE_LINE}\n{EDIT_USAGE_LINE}");
    for &flag in PrCliFlag::members() {
        assert!(
            combined.contains(flag.as_str()),
            "missing flag `{}` in usage lines",
            flag.as_str()
        );
    }
    Ok(())
}

#[test]
fn cli_parser_accepts_valid_create_flags_and_blocks_swallowed_flags() -> Result<(), String> {
    let create = parse_create_args(&s(&[
        "--title=feat(xtask): add pr namespace",
        "--intent",
        "- [x] bullet item",
        "--design-file=design.md",
        "--dependencies",
        "- [x] #314",
        "--acceptance-file",
        "acc.md",
        "--base=main",
        "--head",
        "dkubb/add/xtask-pr-namespace",
        "--remote=origin",
        "--assignee",
        "octocat",
        "--draft",
        "--dry-run",
    ]))?;
    assert_eq!(create.title.to_string(), "feat(xtask): add pr namespace");
    assert_eq!(create.body.intent, SectionInput::Inline("- [x] bullet item".to_owned()));
    assert_eq!(create.body.design, SectionInput::File(PathBuf::from("design.md")));
    assert_eq!(create.assignee.as_str(), "octocat");
    assert!(create.draft);
    assert_eq!(create.mode, PrExecutionMode::DryRun);

    // Explicit `--flag=VALUE` escape allows literal flag-shaped text without swallowing `--dry-run`.
    let escaped = parse_create_args(&s(&[
        "--title",
        "fix(xtask): tighten parser",
        "--intent=--dry-run",
        "--design",
        "Keep checks pure.",
        "--dry-run",
    ]))?;
    assert_eq!(escaped.body.intent, SectionInput::Inline("--dry-run".to_owned()));
    assert_eq!(escaped.mode, PrExecutionMode::DryRun);

    // Standalone flag or mistyped `--...` option after a value flag MUST fail closed.
    for swallowed in [
        s(&["--title", "fix(x): fix bug", "--design", "d", "--intent", "--dry-run"]),
        s(&["--title", "fix(x): fix bug", "--design", "d", "--intent", "--dryrun"]),
        s(&["--title", "fix(x): fix bug", "--intent", "i", "--design", "--title=foo"]),
        s(&["--title", "fix(x): fix bug", "--intent", "i", "--design", "d", "--draft=true"]),
        s(&["--title", "fix(x): fix bug", "--intent", "i", "--design", "d", "--dry-run=false"]),
    ] {
        assert!(parse_create_args(&swallowed).is_err(), "expected failure for {swallowed:?}");
    }
    Ok(())
}

#[test]
fn cli_parser_rejects_invalid_create_flag_combinations() {
    for bad in [
        s(&[]),
        s(&["--title"]),
        s(&["--intent"]),
        s(&["--intent-file"]),
        s(&["--base"]),
        s(&["--head"]),
        s(&["--remote"]),
        s(&["--assignee"]),
        s(&["--title", "feat(x): add pr", "--title", "feat(x): fix pr"]),
        s(&["--title", "not conventional", "--intent", "a", "--design", "b"]),
        s(&["--title", "feat(x): add pr", "--intent", "a", "--intent", "b"]),
        s(&["--title", "feat(x): add pr", "--intent", "a", "--intent-file", "b"]),
        s(&[
            "--title",
            "feat(x): add pr",
            "--intent",
            "a",
            "--design",
            "b",
            "--base",
            "main",
            "--base",
            "dev",
        ]),
        s(&[
            "--title",
            "feat(x): add pr",
            "--intent",
            "a",
            "--design",
            "b",
            "--head",
            "dkubb/add/a",
            "--head",
            "dkubb/add/b",
        ]),
        s(&[
            "--title",
            "feat(x): add pr",
            "--intent",
            "a",
            "--design",
            "b",
            "--remote",
            "origin",
            "--remote",
            "up",
        ]),
        s(&[
            "--title",
            "feat(x): add pr",
            "--intent",
            "a",
            "--design",
            "b",
            "--assignee",
            "@me",
            "--assignee",
            "dkubb",
        ]),
        s(&["--title", "feat(x): add pr", "--intent", "a"]),
        s(&["--title", "feat(x): add pr", "--design", "b"]),
        s(&["--title", "feat(x): add pr", "--intent", "a", "--design", "b", "--base", "-bad"]),
        s(&["--title", "feat(x): add pr", "--intent", "a", "--design", "b", "--head", "main"]),
        s(&["--title", "feat(x): add pr", "--intent", "a", "--design", "b", "--remote", "-bad"]),
        s(&["--title", "feat(x): add pr", "--intent", "a", "--design", "b", "--assignee", "-bad"]),
        s(&["--title", "feat(x): add pr", "--intent", "a", "--design", "b", "--unknown"]),
        s(&["--title", "feat(x): add pr", "--intent", "a", "--design", "b", "positional"]),
    ] {
        assert!(parse_create_args(&bad).is_err(), "expected create failure for {bad:?}");
    }
}

#[test]
fn cli_parser_validates_edit_flags_and_non_empty_changes() -> Result<(), String> {
    let edit_all = parse_edit_args(&s(&[
        "42",
        "--title",
        "docs(xtask): clarify pr usage",
        "--intent",
        "Intent text.",
        "--design",
        "Design text.",
        "--dependencies-file",
        "deps.md",
        "--acceptance",
        "- [ ] Check output.",
        "--assignee=@me",
        "--remote",
        "origin",
        "--dry-run",
    ]))?;
    assert_eq!(edit_all.pr_number, PullRequestNumber::from_u32(42).ok_or("42")?);
    assert!(edit_all.changes.title().is_some());
    assert!(edit_all.changes.body().is_some());
    assert_eq!(edit_all.changes.assignee(), Some(&PrAssignee::SelfAssignee));
    assert_eq!(edit_all.mode, PrExecutionMode::DryRun);

    let edit_body = parse_edit_args(&s(&["42", "--intent", "I.", "--design", "D."]))?;
    assert!(edit_body.changes.title().is_none());
    assert!(edit_body.changes.body().is_some());
    assert!(edit_body.changes.assignee().is_none());

    let edit_assignee = parse_edit_args(&s(&["42", "--assignee", "dkubb"]))?;
    assert!(edit_assignee.changes.title().is_none());
    assert!(edit_assignee.changes.body().is_none());
    assert!(edit_assignee.changes.assignee().is_some());

    for bad in [
        s(&[]),
        s(&["42", "--title"]),
        s(&["42", "--intent", "--dry-run"]),
        s(&["42", "--intent", "--dryrun"]),
        s(&["42", "--draft", "--title", "fix(x): fix one"]),
        s(&["42", "--base", "main", "--title", "fix(x): fix one"]),
        s(&["42", "--head", "dkubb/add/a", "--title", "fix(x): fix one"]),
        s(&["42", "--title", "fix(x): fix one", "--title", "fix(x): fix two"]),
        s(&["42", "--title", "not conventional"]),
        s(&["42", "--title", "fix(x): fix one", "--assignee", "@me", "--assignee", "dkubb"]),
        s(&["42", "--title", "fix(x): fix one", "--remote", "origin", "--remote", "up"]),
        s(&["0", "--title", "fix(x): fix bug"]),
        s(&["42", "43", "--title", "fix(x): fix bug"]),
        s(&["42"]),
        s(&["42", "--intent", "only intent"]),
        s(&["42", "--dependencies", "- [x] #1"]),
        s(&["42", "--acceptance", "- [ ] check"]),
        s(&["42", "--title", "fix(x): fix bug", "--unknown"]),
        s(&["42", "--title", "fix(x): fix bug", "--remote", "-bad"]),
        s(&["42", "--title", "fix(x): fix bug", "--assignee", "-bad"]),
    ] {
        assert!(parse_edit_args(&bad).is_err(), "expected edit failure for {bad:?}");
    }
    Ok(())
}

#[test]
fn run_create_with_executes_remote_bound_dry_run_and_live_creation() -> Result<(), String> {
    let tmp = PrTempDir::new("create-ok")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let design_abs = tmp.write("notes/design.md", "Keep validation pure and typed.")?;

    let mut dry_runner = MockRunner::new(vec![
        ("git", &["rev-parse", "--abbrev-ref", "HEAD"], ok_out("dkubb/add/xtask-pr-namespace\n")),
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_HEAD_BRANCH, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "git",
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/heads/dkubb/add/xtask-pr-namespace^{commit}",
            ],
            ok_out(HEAD_SHA),
        ),
    ]);
    let mut seen_pair = None;
    let dry_out = run_create_with(
        tmp.path(),
        &s(&[
            "--title",
            "feat(xtask): add pr namespace",
            "--intent",
            "Replace merge-pr with pr namespace.",
            "--design-file",
            &design_abs.display().to_string(),
            "--draft",
            "--dry-run",
        ]),
        &mut dry_runner,
        &mut |_root, base, head| {
            seen_pair = Some((base.as_str().to_owned(), head.as_str().to_owned()));
            nz(2)
        },
    )?;
    dry_runner.assert_drained();
    assert_eq!(seen_pair, Some((BASE_SHA.to_owned(), HEAD_SHA.to_owned())));
    assert_eq!(dry_out.disposition, PrCreateDisposition::DryRun);
    assert!(format_create_outcome(&dry_out).contains("pr create (dry-run): validated draft PR"));
    Ok(())
}

#[test]
fn run_create_with_executes_remote_bound_live_creation() -> Result<(), String> {
    let tmp = PrTempDir::new("create-live")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    tmp.write("notes/design.md", "Keep validation pure and typed.")?;

    let expected_body = "## Intent\n\nReplace merge-pr with pr namespace.\n\n## Design\n\nKeep validation pure and typed.\n\n## Dependencies\n\n- [x] #314\n\n## Acceptance\n\n- [ ] Run check.";
    let mut live_runner = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_HEAD_BRANCH, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "git",
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                "refs/heads/dkubb/add/xtask-pr-namespace^{commit}",
            ],
            ok_out(HEAD_SHA),
        ),
        (
            "gh",
            &[
                "pr",
                "create",
                "--repo",
                "github.com/dkubb/symbiote",
                "--base",
                "main",
                "--head",
                "dkubb/add/xtask-pr-namespace",
                "--title",
                "feat(xtask): add pr namespace",
                "--body",
                expected_body,
                "--assignee",
                "@me",
            ],
            ok_out("https://github.com/dkubb/symbiote/pull/318\n"),
        ),
    ]);
    let mut ok_commits = ok_commits_fn;
    let live_out = run_create_with(
        tmp.path(),
        &s(&[
            "--title",
            "feat(xtask): add pr namespace",
            "--intent",
            "Replace merge-pr with pr namespace.",
            "--design-file",
            "notes/design.md",
            "--dependencies",
            "- [x] #314",
            "--acceptance",
            "- [ ] Run check.",
            "--head",
            "dkubb/add/xtask-pr-namespace",
        ]),
        &mut live_runner,
        &mut ok_commits,
    )?;
    live_runner.assert_drained();
    assert!(
        format_create_outcome(&live_out)
            .contains("opened ready PR https://github.com/dkubb/symbiote/pull/318")
    );
    Ok(())
}

#[test]
fn run_create_with_fails_closed_on_head_drift_repo_mismatch_and_bad_url() -> Result<(), String> {
    let tmp = PrTempDir::new("create-drift")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let mut ok_commits = ok_commits_fn;

    // 1. Local head != fetched remote head (unpushed rewrite) MUST fail closed before `gh pr create`.
    let mut drift_runner = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_HEAD_X, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(OTHER_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/x^{commit}"],
            ok_out(HEAD_SHA),
        ),
    ]);
    assert_drained_err(
        run_create_with(
            tmp.path(),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x",
            ]),
            &mut drift_runner,
            &mut ok_commits,
        ),
        &drift_runner,
        "Push your branch",
    )?;

    // 2. Mismatched `GH_REPO` vs `--remote` fails closed.
    let mut wrong_repo = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OTHER)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
    ]);
    assert_drained_err(
        run_create_with(
            tmp.path(),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x",
            ]),
            &mut wrong_repo,
            &mut ok_commits,
        ),
        &wrong_repo,
        "does not match GitHub repository",
    )?;

    // 3. `gh pr create` returning invalid or wrong-repo URL emits explicit duplicate-PR warning.
    Ok(())
}

#[test]
fn run_create_with_warns_when_gh_pr_create_returns_mismatched_url() -> Result<(), String> {
    let tmp = PrTempDir::new("create-bad-url")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let mut ok_commits = ok_commits_fn;

    let mut bad_url = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_HEAD_X, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/x^{commit}"],
            ok_out(HEAD_SHA),
        ),
        (
            "gh",
            &[
                "pr",
                "create",
                "--repo",
                "github.com/dkubb/symbiote",
                "--base",
                "main",
                "--head",
                "dkubb/add/x",
                "--title",
                "feat(x): add pr",
                "--body",
                "## Intent\n\nA.\n\n## Design\n\nB.",
                "--assignee",
                "@me",
                "--draft",
            ],
            ok_out("https://github.com/other/repo/pull/9\n"),
        ),
    ]);
    assert_drained_err(
        run_create_with(
            tmp.path(),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x",
                "--draft",
            ]),
            &mut bad_url,
            &mut ok_commits,
        ),
        &bad_url,
        "may already exist",
    )?;
    Ok(())
}

#[test]
fn run_create_with_fails_closed_on_detached_head_sections_and_git_errors() -> Result<(), String> {
    let tmp = PrTempDir::new("create-err-misc")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let mut ok_commits = ok_commits_fn;

    for (head_out, expected_needle) in [
        (ok_out("HEAD\n"), "detached HEAD"),
        (ok_out("\n"), "detached HEAD has no branch name"),
        (ok_out("   \n"), "invalid branch name"),
        (ok_out("dkubb/add/topic\u{00a0}\n"), "invalid branch name"),
        (err_out("rev-parse err"), "rev-parse err"),
    ] {
        let mut r =
            MockRunner::new(vec![("git", &["rev-parse", "--abbrev-ref", "HEAD"], head_out)]);
        assert_drained_err(
            run_create_with(
                tmp.path(),
                &s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B."]),
                &mut r,
                &mut ok_commits,
            ),
            &r,
            expected_needle,
        )?;
    }

    for bad_args in [
        s(&["--title", "feat(x): add pr", "--intent", "  ", "--design", "B."]),
        s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "  "]),
        s(&[
            "--title",
            "feat(x): add pr",
            "--intent",
            "A.",
            "--design",
            "B.",
            "--dependencies",
            " ",
        ]),
        s(&["--title", "feat(x): add pr", "--intent", "A.", "--design", "B.", "--acceptance", " "]),
        s(&["--title", "feat(x): add pr", "--intent-file", "missing.md", "--design", "B."]),
        s(&[
            "--title",
            "feat(x): add pr",
            "--intent",
            "A.",
            "--design",
            "B.",
            "--base",
            "dkubb/add/x",
            "--head",
            "dkubb/add/x",
        ]),
    ] {
        assert!(
            run_create_with(tmp.path(), &bad_args, &mut MockRunner::new(vec![]), &mut ok_commits)
                .is_err()
        );
    }
    assert!(
        run_create_with(
            Path::new("/nonexistent-pr-template-dir"),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x"
            ]),
            &mut MockRunner::new(vec![]),
            &mut ok_commits,
        )
        .is_err()
    );

    // Propagate repo view, fetch base, fetch head, local head rev-parse, commit validation, and gh errors.
    Ok(())
}

#[test]
fn run_create_with_propagates_repo_and_fetch_errors() -> Result<(), String> {
    let tmp = PrTempDir::new("create-err-fetch")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let mut ok_commits = ok_commits_fn;

    let mut bad_repo_view = MockRunner::new(vec![("gh", REPO_VIEW_ARGS, err_out("repo err"))]);
    assert_drained_err(
        run_create_with(
            tmp.path(),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x",
            ]),
            &mut bad_repo_view,
            &mut ok_commits,
        ),
        &bad_repo_view,
        "repo err",
    )?;
    let mut fetch_base_err = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, err_out("fetch base err")),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
    ]);
    let fetch_base_msg = run_create_with(
        tmp.path(),
        &s(&[
            "--title",
            "feat(x): add pr",
            "--intent",
            "A.",
            "--design",
            "B.",
            "--head",
            "dkubb/add/x",
        ]),
        &mut fetch_base_err,
        &mut ok_commits,
    )
    .err()
    .ok_or("fetch base err must fail")?;
    fetch_base_err.assert_drained();
    assert!(fetch_base_msg.contains("fetch base err"), "got: {fetch_base_msg}");
    let mut fetch_head_err = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_HEAD_X, err_out("fetch head err")),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
    ]);
    let fetch_head_msg = run_create_with(
        tmp.path(),
        &s(&[
            "--title",
            "feat(x): add pr",
            "--intent",
            "A.",
            "--design",
            "B.",
            "--head",
            "dkubb/add/x",
        ]),
        &mut fetch_head_err,
        &mut ok_commits,
    )
    .err()
    .ok_or("fetch head err must fail")?;
    fetch_head_err.assert_drained();
    assert!(fetch_head_msg.contains("fetch head err"), "got: {fetch_head_msg}");
    Ok(())
}

#[test]
fn run_create_with_propagates_local_head_and_gh_create_errors() -> Result<(), String> {
    let tmp = PrTempDir::new("create-err-gh")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let mut ok_commits = ok_commits_fn;

    let mut local_err = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_HEAD_X, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/x^{commit}"],
            err_out("no local"),
        ),
    ]);
    assert_drained_err(
        run_create_with(
            tmp.path(),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x",
            ]),
            &mut local_err,
            &mut ok_commits,
        ),
        &local_err,
        "no local",
    )?;
    let mut bad_local_sha = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_HEAD_X, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/x^{commit}"],
            ok_out("not-a-sha"),
        ),
    ]);
    assert_drained_err(
        run_create_with(
            tmp.path(),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x",
            ]),
            &mut bad_local_sha,
            &mut ok_commits,
        ),
        &bad_local_sha,
        "invalid commit SHA resolved",
    )?;
    Ok(())
}

#[test]
fn run_create_with_propagates_commit_and_gh_create_errors() -> Result<(), String> {
    let tmp = PrTempDir::new("create-err-commit-gh")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;

    let mut commit_fail = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_HEAD_X, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/x^{commit}"],
            ok_out(HEAD_SHA),
        ),
    ]);
    let mut fail_commits = fail_commits_fn;
    assert_drained_err(
        run_create_with(
            tmp.path(),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x",
            ]),
            &mut commit_fail,
            &mut fail_commits,
        ),
        &commit_fail,
        "commit-msg failed",
    )?;
    Ok(())
}

#[test]
fn run_create_with_warns_on_gh_create_nonzero_exit_with_and_without_stdout() -> Result<(), String> {
    let tmp = PrTempDir::new("create-err-gh-exit")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let mut ok_commits = ok_commits_fn;
    for (create_step, expect_substr) in [
        (err_out("gh create err"), "may already exist"),
        (
            CommandOutput {
                status_code: Some(1),
                stdout: "https://github.com/dkubb/symbiote/pull/318\n".to_owned(),
                stderr: "partial metadata failure".to_owned(),
            },
            "https://github.com/dkubb/symbiote/pull/318",
        ),
    ] {
        let mut gh_err = MockRunner::new(vec![
            ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
            ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
            ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
            ("git", FETCH_MAIN, ok_out("")),
            ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
            ("git", DELETE_TEMP_FETCH, ok_out("")),
            ("git", FETCH_HEAD_X, ok_out("")),
            ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
            ("git", DELETE_TEMP_FETCH, ok_out("")),
            (
                "git",
                &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/x^{commit}"],
                ok_out(HEAD_SHA),
            ),
            (
                "gh",
                &[
                    "pr",
                    "create",
                    "--repo",
                    "github.com/dkubb/symbiote",
                    "--base",
                    "main",
                    "--head",
                    "dkubb/add/x",
                    "--title",
                    "feat(x): add pr",
                    "--body",
                    "## Intent\n\nA.\n\n## Design\n\nB.",
                    "--assignee",
                    "@me",
                ],
                create_step,
            ),
        ]);
        assert_drained_err(
            run_create_with(
                tmp.path(),
                &s(&[
                    "--title",
                    "feat(x): add pr",
                    "--intent",
                    "A.",
                    "--design",
                    "B.",
                    "--head",
                    "dkubb/add/x",
                ]),
                &mut gh_err,
                &mut ok_commits,
            ),
            &gh_err,
            expect_substr,
        )?;
    }
    Ok(())
}

#[test]
fn run_create_with_warns_when_gh_pr_create_fails_after_launch() -> Result<(), String> {
    let tmp = PrTempDir::new("create-spawn-err")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let mut ok_commits = ok_commits_fn;
    let mut spawn_err = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_HEAD_X, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/x^{commit}"],
            ok_out(HEAD_SHA),
        ),
    ]);
    spawn_err.push_spawn_err(
        "gh",
        &[
            "pr",
            "create",
            "--repo",
            "github.com/dkubb/symbiote",
            "--base",
            "main",
            "--head",
            "dkubb/add/x",
            "--title",
            "feat(x): add pr",
            "--body",
            "## Intent\n\nA.\n\n## Design\n\nB.",
            "--assignee",
            "@me",
        ],
        "gh spawn failed",
    );
    assert_drained_err(
        run_create_with(
            tmp.path(),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x",
            ]),
            &mut spawn_err,
            &mut ok_commits,
        ),
        &spawn_err,
        "may already exist",
    )?;
    Ok(())
}

#[test]
fn real_commit_msg_validate_candidate_range_rejects_wip_and_empty_range() -> Result<(), String> {
    let repo = PrTempDir::new("real-git")?;
    drop(run_git_ok(repo.path(), &["init", "-b", "main"])?);
    repo.write(
        "plan.yaml",
        "tasks:\n  - id: T-TEST-PR\n    title: Test\n    description: Test\n    status: pending\n",
    )?;
    drop(run_git_ok(repo.path(), &["add", "plan.yaml"])?);
    drop(run_git_ok(repo.path(), &["commit", "-m", "Add initial fixture\n\nTask: T-TEST-PR"])?);
    let base_sha = FullGitSha::try_new(run_git_ok(repo.path(), &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;

    // Empty range (base..base) fails closed via NonZeroUsize.
    assert!(commit_msg::validate_candidate_range(repo.path(), &base_sha, &base_sha).is_err());

    // [WIP] commit fails candidate admission (shared by both Draft and Ready PRs).
    drop(run_git_ok(repo.path(), &["checkout", "-b", "dkubb/add/wip-test"])?);
    repo.write("a.txt", "wip\n")?;
    drop(run_git_ok(repo.path(), &["add", "a.txt"])?);
    drop(run_git_ok(
        repo.path(),
        &["commit", "-m", "[WIP] Add work in progress\n\nTask: T-TEST-PR"],
    )?);
    let wip_sha = FullGitSha::try_new(run_git_ok(repo.path(), &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;
    let wip_err = commit_msg::validate_candidate_range(repo.path(), &base_sha, &wip_sha)
        .err()
        .ok_or("[WIP] commit must fail candidate admission")?;
    assert!(wip_err.contains("WIP"), "unexpected wip error: {wip_err}");

    // Clean candidate commit passes and returns NonZeroUsize(1).
    drop(run_git_ok(
        repo.path(),
        &["commit", "--amend", "-m", "Add clean feature file\n\nTask: T-TEST-PR"],
    )?);
    let clean_sha = FullGitSha::try_new(run_git_ok(repo.path(), &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;
    assert_eq!(commit_msg::validate_candidate_range(repo.path(), &base_sha, &clean_sha)?, nz(1)?);

    // Working-tree drift A: commit referencing T-DIRTY-ONLY with T-DIRTY-ONLY only in uncommitted
    // working-tree plan.yaml MUST fail closed because `<head>:plan.yaml` lacks T-DIRTY-ONLY.
    repo.write("dirty.txt", "x\n")?;
    drop(run_git_ok(repo.path(), &["add", "dirty.txt"])?);
    drop(run_git_ok(
        repo.path(),
        &["commit", "-m", "Add dirty task fixture\n\nTask: T-DIRTY-ONLY"],
    )?);
    let dirty_head = FullGitSha::try_new(run_git_ok(repo.path(), &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;
    repo.write(
        "plan.yaml",
        "tasks:\n  - id: T-TEST-PR\n    title: Test\n    description: Test\n    status: pending\n  - id: T-DIRTY-ONLY\n    title: Dirty\n    description: Dirty\n    status: pending\n",
    )?;
    assert!(commit_msg::validate_candidate_range(repo.path(), &base_sha, &dirty_head).is_err());

    // Working-tree drift B: branch commits T-BRANCH-ONLY in `<head>:plan.yaml`, then caller checks
    // out `main` (which lacks T-BRANCH-ONLY). Admission against pinned `<head>` MUST still pass.
    drop(run_git_ok(repo.path(), &["checkout", "--", "plan.yaml"])?);
    drop(run_git_ok(repo.path(), &["reset", "--hard", clean_sha.as_str()])?);
    repo.write(
        "plan.yaml",
        "tasks:\n  - id: T-TEST-PR\n    title: Test\n    description: Test\n    status: pending\n  - id: T-BRANCH-ONLY\n    title: Branch\n    description: Branch\n    status: pending\n",
    )?;
    drop(run_git_ok(repo.path(), &["add", "plan.yaml"])?);
    drop(run_git_ok(
        repo.path(),
        &["commit", "-m", "Add branch task to plan\n\nTask: T-BRANCH-ONLY"],
    )?);
    let branch_head = FullGitSha::try_new(run_git_ok(repo.path(), &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;
    drop(run_git_ok(repo.path(), &["checkout", "main"])?);
    assert_eq!(commit_msg::validate_candidate_range(repo.path(), &base_sha, &branch_head)?, nz(2)?);
    Ok(())
}

#[test]
fn run_edit_with_validates_dry_run_and_live_updates_with_explicit_repo() -> Result<(), String> {
    let tmp = PrTempDir::new("edit-ok")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let view_args = [
        "pr",
        "view",
        "317",
        "--repo",
        "github.com/dkubb/symbiote",
        "--json",
        PR_EDIT_VIEW_JSON_FIELDS,
    ];
    let pr_json = editable_pr_json(
        317,
        "OPEN",
        true,
        "dkubb/add/xtask-pr-namespace",
        HEAD_SHA,
        "feat(xtask): add pr namespace",
        CLEAN_RETAINED_BODY,
    );
    let mut ok_commits = ok_commits_fn;

    let mut dry_runner = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("gh", &view_args, ok_out(&pr_json)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_PR317, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
    ]);
    let dry_out = run_edit_with(
        tmp.path(),
        &s(&["317", "--assignee", "@me", "--dry-run"]),
        &mut dry_runner,
        &mut ok_commits,
    )?;
    dry_runner.assert_drained();
    assert_eq!(dry_out.mode, PrExecutionMode::DryRun);
    let dry_text = format_edit_outcome(&dry_out);
    assert!(dry_text.contains("pr edit (dry-run): validated draft PR #317"));
    assert!(dry_text.contains("(unchanged)"));
    assert!(dry_text.contains("add-assignee: @me"));
    Ok(())
}

#[test]
fn run_edit_with_executes_live_update_with_host_pinned_repo() -> Result<(), String> {
    let tmp = PrTempDir::new("edit-live-ok")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let view_args = [
        "pr",
        "view",
        "317",
        "--repo",
        "github.com/dkubb/symbiote",
        "--json",
        PR_EDIT_VIEW_JSON_FIELDS,
    ];
    let mut ok_commits = ok_commits_fn;

    let ready_json = editable_pr_json(
        317,
        "OPEN",
        false,
        "dkubb/add/xtask-pr-namespace",
        HEAD_SHA,
        "feat(xtask): add old title",
        "old",
    );
    let expected_body = "## Intent\n\nUpdated intent.\n\n## Design\n\nUpdated design.";
    let mut live_runner = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("gh", &view_args, ok_out(&ready_json)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_PR317, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "gh",
            &[
                "pr",
                "edit",
                "317",
                "--repo",
                "github.com/dkubb/symbiote",
                "--title",
                "feat(xtask): update title",
                "--body",
                expected_body,
                "--add-assignee",
                "@me",
            ],
            ok_out(""),
        ),
    ]);
    let live_out = run_edit_with(
        tmp.path(),
        &s(&[
            "317",
            "--title",
            "feat(xtask): update title",
            "--intent",
            "Updated intent.",
            "--design",
            "Updated design.",
            "--assignee",
            "@me",
        ]),
        &mut live_runner,
        &mut ok_commits,
    )?;
    live_runner.assert_drained();
    assert_eq!(live_out.mode, PrExecutionMode::Live);
    let live_text = format_edit_outcome(&live_out);
    assert!(live_text.contains("pr edit: updated ready PR #317"));
    assert!(live_text.contains("(updated)"));
    assert!(live_text.contains("## Intent\n\nUpdated intent."));
    Ok(())
}

#[test]
fn run_edit_with_body_only_live_update_omits_title_and_assignee() -> Result<(), String> {
    let tmp = PrTempDir::new("edit-body-only")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let view_args = [
        "pr",
        "view",
        "317",
        "--repo",
        "github.com/dkubb/symbiote",
        "--json",
        PR_EDIT_VIEW_JSON_FIELDS,
    ];
    let ready_json = editable_pr_json(
        317,
        "OPEN",
        false,
        "dkubb/add/xtask-pr-namespace",
        HEAD_SHA,
        "feat(xtask): add old title",
        "old",
    );
    let expected_body = "## Intent\n\nUpdated intent.\n\n## Design\n\nUpdated design.";
    let mut ok_commits = ok_commits_fn;

    let mut body_only = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("gh", &view_args, ok_out(&ready_json)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_PR317, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "gh",
            &["pr", "edit", "317", "--repo", "github.com/dkubb/symbiote", "--body", expected_body],
            ok_out(""),
        ),
    ]);
    let body_out = run_edit_with(
        tmp.path(),
        &s(&["317", "--intent", "Updated intent.", "--design", "Updated design."]),
        &mut body_only,
        &mut ok_commits,
    )?;
    body_only.assert_drained();
    assert!(!format_edit_outcome(&body_out).contains("add-assignee:"));
    Ok(())
}

#[test]
fn run_edit_with_fails_closed_on_invalid_snapshots_and_hygiene() -> Result<(), String> {
    let tmp = PrTempDir::new("edit-err-view")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let view_args = [
        "pr",
        "view",
        "317",
        "--repo",
        "github.com/dkubb/symbiote",
        "--json",
        PR_EDIT_VIEW_JSON_FIELDS,
    ];
    let mut ok_commits = ok_commits_fn;

    let bad = |n: u32, st: &str, h: &str, o: &str, t: &str, b: &str| {
        ok_out(&editable_pr_json(n, st, false, h, o, t, b))
    };
    let ok_base = editable_pr_json(
        317,
        "OPEN",
        false,
        "dkubb/add/a",
        HEAD_SHA,
        "feat(x): add pr",
        CLEAN_RETAINED_BODY,
    );
    for (bad_view, expected_needle) in [
        (ok_out("not-json"), "failed to parse"),
        (
            bad(0, "OPEN", "dkubb/add/a", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY),
            "invalid pull request number",
        ),
        (
            bad(317, "CLOSED", "dkubb/add/a", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY),
            "refusing to edit closed or merged PR",
        ),
        (
            bad(318, "OPEN", "dkubb/add/a", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY),
            "mismatched PR number",
        ),
        (
            ok_out(&ok_base.replace("https://github.com/dkubb/symbiote/pull/317", "")),
            "empty pull request `url`",
        ),
        (
            bad(317, "UNKNOWN", "dkubb/add/a", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY),
            "unsupported PR `state`",
        ),
        (
            bad(317, "OPEN", "bad-branch", HEAD_SHA, "feat(x): add pr", CLEAN_RETAINED_BODY),
            "expected `<owner>/<verb>/<slug>`",
        ),
        (
            bad(317, "OPEN", "dkubb/add/a", "bad-sha", "feat(x): add pr", CLEAN_RETAINED_BODY),
            "invalid PR `headRefOid`",
        ),
        (ok_out(&ok_base.replace("\"main\"", "\"-bad\"")), "invalid PR `baseRefName`"),
        (
            bad(317, "OPEN", "dkubb/add/a", HEAD_SHA, "bad title", CLEAN_RETAINED_BODY),
            "expected conventional",
        ),
        (
            bad(317, "OPEN", "dkubb/add/a", HEAD_SHA, "feat(x): add pr", "<!-- left -->"),
            "template HTML comment",
        ),
        (err_out("gh failed"), "gh failed"),
    ] {
        let mut r = MockRunner::new(vec![
            ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
            ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
            ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
            ("gh", &view_args, bad_view),
        ]);
        assert_drained_err(
            run_edit_with(
                tmp.path(),
                &s(&["317", "--assignee", "@me", "--dry-run"]),
                &mut r,
                &mut ok_commits,
            ),
            &r,
            expected_needle,
        )?;
    }
    assert!(
        run_edit_with(
            Path::new("/nonexistent-edit-tpl"),
            &s(&["317", "--intent", "A.", "--design", "B."]),
            &mut MockRunner::new(vec![]),
            &mut ok_commits,
        )
        .is_err()
    );
    Ok(())
}

#[test]
fn run_edit_with_fails_closed_on_invalid_retained_body_headings() -> Result<(), String> {
    let tmp = PrTempDir::new("edit-err-retained-body")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let view_args = [
        "pr",
        "view",
        "317",
        "--repo",
        "github.com/dkubb/symbiote",
        "--json",
        PR_EDIT_VIEW_JSON_FIELDS,
    ];
    let mut ok_commits = ok_commits_fn;
    for (body, expected_needle) in [
        ("Clean.", "do not match canonical template headings"),
        (
            "## Intent\n\nA.\n\n## Design\n\nB.\n\n## Extra\n\nC.",
            "do not match canonical template headings",
        ),
        (
            "## Intent\n\n> ## Nested\n\n## Design\n\nB.",
            "top-level `#`/`##` headings must appear at document root",
        ),
        ("## Intent\n\nA.\n\n## Design\n\nB.\n\n<h2>Raw</h2>", "raw HTML `<h1>`/`<h2>` headings"),
    ] {
        let json =
            editable_pr_json(317, "OPEN", false, "dkubb/add/a", HEAD_SHA, "feat(x): add pr", body);
        let mut r = MockRunner::new(vec![
            ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
            ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
            ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
            ("gh", &view_args, ok_out(&json)),
        ]);
        assert_drained_err(
            run_edit_with(
                tmp.path(),
                &s(&["317", "--assignee", "@me", "--dry-run"]),
                &mut r,
                &mut ok_commits,
            ),
            &r,
            expected_needle,
        )?;
    }
    Ok(())
}

#[test]
fn run_edit_with_fails_closed_on_url_repo_fetch_commit_and_gh_errors() -> Result<(), String> {
    let tmp = PrTempDir::new("edit-err-net")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let view_args = [
        "pr",
        "view",
        "317",
        "--repo",
        "github.com/dkubb/symbiote",
        "--json",
        PR_EDIT_VIEW_JSON_FIELDS,
    ];
    let pr_json = editable_pr_json(
        317,
        "OPEN",
        true,
        "dkubb/add/xtask-pr-namespace",
        HEAD_SHA,
        "feat(xtask): add pr namespace",
        CLEAN_RETAINED_BODY,
    );
    let wrong_url_pr_num = pr_json.replace("/pull/317", "/pull/999");
    let other_repo_pr = pr_json.replace("dkubb/symbiote", "other/repo");
    let mut ok_commits = ok_commits_fn;

    for (steps, expected_needle) in [
        (vec![("gh", REPO_VIEW_ARGS, err_out("repo err"))], "repo err"),
        (
            vec![
                ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OTHER)),
                ("git", &["remote", "get-url", "--all", "origin"][..], ok_out(REMOTE_URL)),
                (
                    "git",
                    &["remote", "get-url", "--push", "--all", "origin"][..],
                    ok_out(REMOTE_URL),
                ),
            ],
            "does not match GitHub repository",
        ),
        (
            vec![
                ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
                ("git", &["remote", "get-url", "--all", "origin"][..], err_out("remote err")),
            ],
            "remote err",
        ),
        (
            vec![
                ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
                ("git", &["remote", "get-url", "--all", "origin"][..], ok_out(REMOTE_URL)),
                (
                    "git",
                    &["remote", "get-url", "--push", "--all", "origin"][..],
                    ok_out(REMOTE_URL),
                ),
                ("gh", &view_args[..], ok_out(&other_repo_pr)),
            ],
            "does not match repository",
        ),
        (
            vec![
                ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
                ("git", &["remote", "get-url", "--all", "origin"][..], ok_out(REMOTE_URL)),
                (
                    "git",
                    &["remote", "get-url", "--push", "--all", "origin"][..],
                    ok_out(REMOTE_URL),
                ),
                ("gh", &view_args[..], ok_out(&wrong_url_pr_num)),
            ],
            "points to PR #999",
        ),
    ] {
        let mut r = MockRunner::new(steps);
        assert_drained_err(
            run_edit_with(
                tmp.path(),
                &s(&["317", "--assignee", "@me", "--dry-run"]),
                &mut r,
                &mut ok_commits,
            ),
            &r,
            expected_needle,
        )?;
    }
    Ok(())
}

#[test]
fn run_edit_with_fails_closed_on_remote_fetch_and_sha_mismatch_errors() -> Result<(), String> {
    let tmp = PrTempDir::new("edit-err-fetch")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let view_args = [
        "pr",
        "view",
        "317",
        "--repo",
        "github.com/dkubb/symbiote",
        "--json",
        PR_EDIT_VIEW_JSON_FIELDS,
    ];
    let pr_json = editable_pr_json(
        317,
        "OPEN",
        true,
        "dkubb/add/xtask-pr-namespace",
        HEAD_SHA,
        "feat(xtask): add pr namespace",
        CLEAN_RETAINED_BODY,
    );
    let mut ok_commits = ok_commits_fn;

    for (steps, expected_needle) in [
        (
            vec![
                ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
                ("git", &["remote", "get-url", "--all", "origin"][..], ok_out(REMOTE_URL)),
                (
                    "git",
                    &["remote", "get-url", "--push", "--all", "origin"][..],
                    ok_out(REMOTE_URL),
                ),
                ("gh", &view_args[..], ok_out(&pr_json)),
                ("git", FETCH_MAIN, err_out("fetch base err")),
                ("git", DELETE_TEMP_FETCH, ok_out("")),
            ],
            "fetch base err",
        ),
        (
            vec![
                ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
                ("git", &["remote", "get-url", "--all", "origin"][..], ok_out(REMOTE_URL)),
                (
                    "git",
                    &["remote", "get-url", "--push", "--all", "origin"][..],
                    ok_out(REMOTE_URL),
                ),
                ("gh", &view_args[..], ok_out(&pr_json)),
                ("git", FETCH_MAIN, ok_out("")),
                ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
                ("git", DELETE_TEMP_FETCH, ok_out("")),
                ("git", FETCH_PR317, err_out("fetch pr err")),
                ("git", DELETE_TEMP_FETCH, ok_out("")),
            ],
            "fetch pr err",
        ),
        (
            vec![
                ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
                ("git", &["remote", "get-url", "--all", "origin"][..], ok_out(REMOTE_URL)),
                (
                    "git",
                    &["remote", "get-url", "--push", "--all", "origin"][..],
                    ok_out(REMOTE_URL),
                ),
                ("gh", &view_args[..], ok_out(&pr_json)),
                ("git", FETCH_MAIN, ok_out("")),
                ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
                ("git", DELETE_TEMP_FETCH, ok_out("")),
                ("git", FETCH_PR317, ok_out("")),
                ("git", REV_PARSE_TEMP_FETCH, ok_out(OTHER_SHA)),
                ("git", DELETE_TEMP_FETCH, ok_out("")),
            ],
            "head moved during verification",
        ),
    ] {
        let mut r = MockRunner::new(steps);
        assert_drained_err(
            run_edit_with(
                tmp.path(),
                &s(&["317", "--assignee", "@me", "--dry-run"]),
                &mut r,
                &mut ok_commits,
            ),
            &r,
            expected_needle,
        )?;
    }
    Ok(())
}

#[test]
fn run_edit_with_fails_closed_on_commit_and_gh_edit_errors() -> Result<(), String> {
    let tmp = PrTempDir::new("edit-err-gh")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let view_args = [
        "pr",
        "view",
        "317",
        "--repo",
        "github.com/dkubb/symbiote",
        "--json",
        PR_EDIT_VIEW_JSON_FIELDS,
    ];
    let pr_json = editable_pr_json(
        317,
        "OPEN",
        true,
        "dkubb/add/xtask-pr-namespace",
        HEAD_SHA,
        "feat(xtask): add pr namespace",
        CLEAN_RETAINED_BODY,
    );
    let mut ok_commits = ok_commits_fn;
    let mut fail_commits = fail_commits_fn;

    let mut commit_err_r = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("gh", &view_args, ok_out(&pr_json)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_PR317, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
    ]);
    assert_drained_err(
        run_edit_with(
            tmp.path(),
            &s(&["317", "--assignee", "@me", "--dry-run"]),
            &mut commit_err_r,
            &mut fail_commits,
        ),
        &commit_err_r,
        "commit-msg failed",
    )?;

    let mut gh_edit_err = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("gh", &view_args, ok_out(&pr_json)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_PR317, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "gh",
            &["pr", "edit", "317", "--repo", "github.com/dkubb/symbiote", "--add-assignee", "@me"],
            err_out("gh edit err"),
        ),
    ]);
    assert_drained_err(
        run_edit_with(
            tmp.path(),
            &s(&["317", "--assignee", "@me"]),
            &mut gh_edit_err,
            &mut ok_commits,
        ),
        &gh_edit_err,
        "gh edit err",
    )?;
    Ok(())
}

#[test]
fn pr_namespace_run_with_runner_routes_all_subcommands() -> Result<(), String> {
    let tmp = PrTempDir::new("dispatch")?;
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let view_args = [
        "pr",
        "view",
        "317",
        "--repo",
        "github.com/dkubb/symbiote",
        "--json",
        PR_EDIT_VIEW_JSON_FIELDS,
    ];
    let pr_json = editable_pr_json(
        317,
        "OPEN",
        true,
        "dkubb/add/xtask-pr-namespace",
        HEAD_SHA,
        "feat(xtask): add pr namespace",
        CLEAN_RETAINED_BODY,
    );
    let mut ok_commits = ok_commits_fn;
    let mut ok_merge = |_root: &Path, _args: &[String]| -> Result<(), String> { Ok(()) };

    assert!(run(tmp.path(), &[]).is_err());
    for bad in [vec![], s(&["close"]), s(&["create"]), s(&["edit"])] {
        assert!(
            run_with_runner(
                tmp.path(),
                &bad,
                &mut MockRunner::new(vec![]),
                &mut ok_commits,
                &mut ok_merge
            )
            .is_err()
        );
    }
    run_with_runner(
        tmp.path(),
        &s(&["merge", "12"]),
        &mut MockRunner::new(vec![]),
        &mut ok_commits,
        &mut ok_merge,
    )?;

    let mut create_dispatch = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_HEAD_X, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        (
            "git",
            &["rev-parse", "--verify", "--quiet", "refs/heads/dkubb/add/x^{commit}"],
            ok_out(HEAD_SHA),
        ),
    ]);
    run_with_runner(
        tmp.path(),
        &s(&[
            "create",
            "--title",
            "feat(x): add pr",
            "--intent",
            "A.",
            "--design",
            "B.",
            "--head",
            "dkubb/add/x",
            "--dry-run",
        ]),
        &mut create_dispatch,
        &mut ok_commits,
        &mut ok_merge,
    )?;
    create_dispatch.assert_drained();

    let mut edit_dispatch = MockRunner::new(vec![
        ("gh", REPO_VIEW_ARGS, ok_out(REPO_VIEW_OK)),
        ("git", &["remote", "get-url", "--all", "origin"], ok_out(REMOTE_URL)),
        ("git", &["remote", "get-url", "--push", "--all", "origin"], ok_out(REMOTE_URL)),
        ("gh", &view_args, ok_out(&pr_json)),
        ("git", FETCH_MAIN, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(BASE_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
        ("git", FETCH_PR317, ok_out("")),
        ("git", REV_PARSE_TEMP_FETCH, ok_out(HEAD_SHA)),
        ("git", DELETE_TEMP_FETCH, ok_out("")),
    ]);
    run_with_runner(
        tmp.path(),
        &s(&["edit", "317", "--assignee", "@me", "--dry-run"]),
        &mut edit_dispatch,
        &mut ok_commits,
        &mut ok_merge,
    )?;
    edit_dispatch.assert_drained();
    Ok(())
}

#[test]
fn pr_edge_cases_cover_ambiguous_template_unknown_kv_and_invalid_repo_slug() -> Result<(), String> {
    let tmp = PrTempDir::new("edge-cases")?;
    let mut ok_commits = ok_commits_fn;

    // Ambiguous template comment containing both optional headings fails closed, even when 4 comments exist.
    let both_headings =
        "## Intent\n<!-- i -->\n## Design\n<!-- d -->\n<!--\n## Dependencies\n## Acceptance\n-->\n";
    assert!(ParsedPrTemplate::parse(both_headings).is_err());
    let both_headings_four = "## Intent\n<!-- i -->\n## Design\n<!-- d -->\n<!--\n## Dependencies\n## Acceptance\n-->\n<!--\n## Acceptance\n-->\n";
    assert!(ParsedPrTemplate::parse(both_headings_four).is_err());

    // Blockquoted or list-nested headings/comments in template MUST NOT satisfy top-level slots.
    for nested_tpl in [
        "> ## Intent\n\n<!-- a -->\n\n## Design\n\n<!-- b -->\n\n<!--\n## Dependencies\n-->\n\n<!--\n## Acceptance\n-->\n",
        "- ## Intent\n\n<!-- a -->\n\n## Design\n\n<!-- b -->\n\n<!--\n## Dependencies\n-->\n\n<!--\n## Acceptance\n-->\n",
        "> <!-- nested -->\n\n## Intent\n\n<!-- a -->\n\n## Design\n\n<!-- b -->\n\n<!--\n## Dependencies\n-->\n\n<!--\n## Acceptance\n-->\n",
    ] {
        assert!(
            ParsedPrTemplate::parse(nested_tpl).is_err(),
            "nested template must fail: {nested_tpl}"
        );
    }

    // Invalid template file on disk fails closed during `load_and_render_template`.
    tmp.write(".github/pull_request_template.md", "## Intent\n<!-- unclosed")?;
    assert!(
        run_create_with(
            tmp.path(),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x",
            ]),
            &mut MockRunner::new(vec![]),
            &mut ok_commits,
        )
        .is_err()
    );

    // Valid template with hygiene-violating rendered body fails closed.
    tmp.write(".github/pull_request_template.md", REAL_TEMPLATE)?;
    let intent = PrSectionContent::parse_multiline("Follow Choice 1 here.")?;
    let design = PrSectionContent::parse_multiline("Pure design.")?;
    assert!(
        render_pr_body_from_template(
            REAL_TEMPLATE,
            &PrBodySections::new(intent, design, None, None)
        )
        .is_err()
    );

    // Unknown `--flag=value` and duplicate `--title` / `--intent` in `pr edit` fail closed.
    assert!(parse_create_args(&s(&["--bogus=value"])).is_err());
    assert!(
        parse_edit_args(&s(&["317", "--title", "fix(x): fix one", "--title", "fix(x): fix two"]))
            .is_err()
    );
    assert!(parse_edit_args(&s(&["317", "--intent", "A.", "--intent", "B."])).is_err());

    // `commit_msg::validate_candidate_range` fails closed when `plan.yaml` is missing.
    let base_sha = FullGitSha::try_new(BASE_SHA.to_owned()).map_err(|err| err.to_string())?;
    let head_sha = FullGitSha::try_new(HEAD_SHA.to_owned()).map_err(|err| err.to_string())?;
    assert!(crate::commit_msg::validate_candidate_range(tmp.path(), &base_sha, &head_sha).is_err());

    // Invalid JSON, invalid repo slug, and Enterprise same-slug host mismatch fail closed
    // without issuing any follow-up commands.
    for (bad_repo, expected_needle) in [
        ("not-json", "failed to parse `gh repo view` JSON"),
        (REPO_VIEW_BAD_SLUG, "invalid GitHub repository slug"),
        (REPO_VIEW_GHE, "expected canonical GitHub repository `https://github.com/dkubb/symbiote`"),
    ] {
        let mut bad_create = MockRunner::new(vec![("gh", REPO_VIEW_ARGS, ok_out(bad_repo))]);
        let create_err = run_create_with(
            tmp.path(),
            &s(&[
                "--title",
                "feat(x): add pr",
                "--intent",
                "A.",
                "--design",
                "B.",
                "--head",
                "dkubb/add/x",
            ]),
            &mut bad_create,
            &mut ok_commits,
        )
        .err()
        .ok_or_else(|| format!("expected create error for `{bad_repo}`"))?;
        bad_create.assert_drained();
        assert!(create_err.contains(expected_needle), "got: {create_err}");

        let mut bad_edit = MockRunner::new(vec![("gh", REPO_VIEW_ARGS, ok_out(bad_repo))]);
        let edit_err = run_edit_with(
            tmp.path(),
            &s(&["317", "--assignee", "@me", "--dry-run"]),
            &mut bad_edit,
            &mut ok_commits,
        )
        .err()
        .ok_or_else(|| format!("expected edit error for `{bad_repo}`"))?;
        bad_edit.assert_drained();
        assert!(edit_err.contains(expected_needle), "got: {edit_err}");
    }
    Ok(())
}

#[test]
fn template_and_rendered_body_enforce_commonmark_fences_and_canonical_headings()
-> Result<(), String> {
    let intent = PrSectionContent::parse_multiline(
        "Preserve fenced code and list fences:\n\n````rust\n````rust\nfn a() {}\n\nfn b() {}\n````\n\n- ~~~\n  line 1\n\n  line 2\n  ~~~\n\n`short` backticks.\n```inline``` on one line.\n\n### Subsection",
    )?;
    let design = PrSectionContent::parse_multiline("Keep pure parsing typed.")?;
    let rendered = render_pr_body_from_template(
        REAL_TEMPLATE,
        &PrBodySections::new(intent, design.clone(), None, None),
    )?;
    assert!(rendered.as_str().contains("````rust\n````rust\nfn a() {}\n\nfn b() {}\n````"));
    assert!(rendered.as_str().contains("- ~~~\n  line 1\n\n  line 2\n  ~~~"));
    assert!(rendered.as_str().contains("### Subsection"));

    // Four-backtick outer fence containing a 3-backtick inner line and all four slots MUST fail.
    let four_tick_trap = format!("````markdown\n```\n{REAL_TEMPLATE}\n````\n");
    assert!(ParsedPrTemplate::parse(&four_tick_trap).is_err());

    // Unclosed code fence in template MUST fail.
    assert!(ParsedPrTemplate::parse(&format!("{REAL_TEMPLATE}\n```rust\nfn unclosed()")).is_err());

    // Template with an extra top-level heading or blockquoted heading fails whole-document heading verification on render.
    let extra_tpl = format!("## Extra\n\n{REAL_TEMPLATE}");
    let nested_extra_tpl = format!("> ## Extra\n\n{REAL_TEMPLATE}");
    let ok_intent = PrSectionContent::parse_multiline("Clean intent.")?;
    for bad_tpl in [extra_tpl, nested_extra_tpl] {
        assert!(
            render_pr_body_from_template(
                &bad_tpl,
                &PrBodySections::new(ok_intent.clone(), design.clone(), None, None),
            )
            .is_err()
        );
    }

    // Unclosed code fence, unclosed `<pre>`, or cross-section fence injection MUST fail closed.
    for (i_txt, d_txt) in [
        ("Start:\n```rust\nfn open() {}", "Clean design."),
        ("Start:\n<pre>\nraw html", "Clean design."),
        ("Normal.\n\n## Design\n\n~~~", "Design text.\n~~~"),
        ("Start:\n```rust\nfn open() {}", "```\nRest of design."),
    ] {
        let i_sec = PrSectionContent::parse_multiline(i_txt)?;
        let d_sec = PrSectionContent::parse_multiline(d_txt)?;
        assert!(
            render_pr_body_from_template(
                REAL_TEMPLATE,
                &PrBodySections::new(i_sec, d_sec, None, None),
            )
            .is_err(),
            "expected failure for intent `{i_txt}` + design `{d_txt}`"
        );
    }

    // Spoofed ATX, tab-separated, Setext, or raw HTML top-level headings in any section MUST fail closed.
    for spoof in [
        "Normal.\n\n## Extra",
        "Normal.\n\n##\tExtra",
        "Normal.\n\nDesign\n------",
        "Normal.\n\nTitle\n=====",
        "Normal.\n\n# Top",
        "Normal.\n\n##",
        "Normal.\n\n#",
        "Normal.\n\n<h1>Top</h1>",
        "Normal.\n\n<h2 id=\"x\">Extra</h2>",
        "Inline <h2>heading</h2> text.",
    ] {
        let spoof_sec = PrSectionContent::parse_multiline(spoof)?;
        assert!(
            render_pr_body_from_template(
                REAL_TEMPLATE,
                &PrBodySections::new(spoof_sec.clone(), design.clone(), None, None),
            )
            .is_err(),
            "expected heading rejection for `{spoof}`"
        );
        assert!(
            render_pr_body_from_template(
                REAL_TEMPLATE,
                &PrBodySections::new(ok_intent.clone(), spoof_sec.clone(), None, None),
            )
            .is_err()
        );
        assert!(
            render_pr_body_from_template(
                REAL_TEMPLATE,
                &PrBodySections::new(
                    ok_intent.clone(),
                    design.clone(),
                    Some(spoof_sec.clone()),
                    None
                ),
            )
            .is_err()
        );
        assert!(
            render_pr_body_from_template(
                REAL_TEMPLATE,
                &PrBodySections::new(ok_intent.clone(), design.clone(), None, Some(spoof_sec)),
            )
            .is_err()
        );
    }
    Ok(())
}

#[test]
fn validate_candidate_range_decodes_pinned_manifests_with_strict_utf8() -> Result<(), String> {
    let tmp = PrTempDir::new("strict-utf8-manifest")?;
    run_git_ok(tmp.path(), &["init", "-b", "main"])?;
    tmp.write(
        "plan.yaml",
        "tasks:\n  - id: T-ACTIVE\n    title: A\n    description: A\n    status: pending\n",
    )?;
    tmp.write(
        "docs/plan-archive.yaml",
        "tasks:\n  - id: T-ARCHIVED\n    title: B\n    description: B\n    status: done\n",
    )?;
    run_git_ok(tmp.path(), &["add", "plan.yaml", "docs/plan-archive.yaml"])?;
    run_git_ok(tmp.path(), &["commit", "-m", "Add base manifests\n\nTask: T-ACTIVE"])?;
    let base_sha = FullGitSha::try_new(run_git_ok(tmp.path(), &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;

    // Valid commit referencing an archived task ID in `<head>:docs/plan-archive.yaml` passes.
    tmp.write("a.txt", "ok\n")?;
    run_git_ok(tmp.path(), &["add", "a.txt"])?;
    run_git_ok(tmp.path(), &["commit", "-m", "Add archived task commit\n\nTask: T-ARCHIVED"])?;
    let ok_head = FullGitSha::try_new(run_git_ok(tmp.path(), &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;
    assert_eq!(commit_msg::validate_candidate_range(tmp.path(), &base_sha, &ok_head)?, nz(1)?);

    // Invalid UTF-8 byte in `<head>:docs/plan-archive.yaml` MUST fail closed.
    fs::write(
        tmp.path().join("docs/plan-archive.yaml"),
        b"tasks:\n  - id: T-ARCHIVED\n    title: \xff\n    description: B\n    status: done\n",
    )
    .map_err(|e| e.to_string())?;
    run_git_ok(tmp.path(), &["add", "docs/plan-archive.yaml"])?;
    run_git_ok(tmp.path(), &["commit", "-m", "Change archive bytes\n\nTask: T-ACTIVE"])?;
    let bad_arch_head = FullGitSha::try_new(run_git_ok(tmp.path(), &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;
    assert!(commit_msg::validate_candidate_range(tmp.path(), &base_sha, &bad_arch_head).is_err());

    // Invalid UTF-8 byte in `<head>:plan.yaml` MUST fail closed.
    fs::write(
        tmp.path().join("plan.yaml"),
        b"tasks:\n  - id: T-ACTIVE\n    title: \xff\n    description: A\n    status: pending\n",
    )
    .map_err(|e| e.to_string())?;
    run_git_ok(tmp.path(), &["add", "plan.yaml"])?;
    run_git_ok(tmp.path(), &["commit", "-m", "Change plan bytes\n\nTask: T-ACTIVE"])?;
    let bad_plan_head = FullGitSha::try_new(run_git_ok(tmp.path(), &["rev-parse", "HEAD"])?)
        .map_err(|e| e.to_string())?;
    assert!(commit_msg::validate_candidate_range(tmp.path(), &base_sha, &bad_plan_head).is_err());
    Ok(())
}
