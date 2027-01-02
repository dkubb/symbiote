//! Pull request creation, editing, and namespace dispatch for
//! `cargo xtask pr <create|edit|merge>`.
//!
//! Validates conventional `type(scope): imperative summary` titles, repository
//! branch naming (`<owner>/<verb>/<slug>`), full `commit-msg --candidate`
//! commit admission on the exact fetched remote PR range, standalone
//! `.github/pull_request_template.md` slot parsing and rendering, and
//! fail-closed HTML comment and session-leak hygiene before invoking
//! `gh pr create` or `gh pr edit` against an explicitly bound `--repo`.

use std::fmt::Write as _;
use std::fs;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex_lite::Regex;
use serde::Deserialize;

use crate::commit_msg;
use crate::domain::{
    FullGitSha, GateKind, GitBranchName, GitRemoteName, PrAssignee, PrBodySections, PrCliFlag,
    PrExecutionMode, PrHygieneViolationKind, PrSectionContent, PrState, PrSubcommand, PrTitle,
    PullRequestNumber, RepoBranchName, RepoSlug,
};
use crate::merge_pr::{
    self, CommandRunner, SystemCommandRunner, parse_repo_slug, run_checked,
    verify_pr_url_parts_match_repo,
};

const DEFAULT_BASE: &str = "main";
const DEFAULT_REMOTE: &str = "origin";
const PR_TEMPLATE_REL_PATH: &str = ".github/pull_request_template.md";
const PR_EDIT_VIEW_JSON_FIELDS: &str =
    "number,url,state,isDraft,baseRefName,headRefName,headRefOid,title,body";

const PR_USAGE_HINT: &str = "usage: cargo xtask pr <create|edit|merge> ...";

/// Single-source CLI synopsis for `cargo xtask pr create`.
pub(crate) const CREATE_USAGE_LINE: &str = "pr create --title <TITLE> (--intent <TEXT> | --intent-file <PATH>) (--design <TEXT> | --design-file <PATH>) [--dependencies <TEXT> | --dependencies-file <PATH>] [--acceptance <TEXT> | --acceptance-file <PATH>] [--base <BRANCH>] [--head <BRANCH>] [--remote <REMOTE>] [--assignee <LOGIN>] [--draft] [--dry-run]";

/// Single-source CLI synopsis for `cargo xtask pr edit`.
pub(crate) const EDIT_USAGE_LINE: &str = "pr edit <PR> [--title <TITLE>] [(--intent <TEXT> | --intent-file <PATH>) (--design <TEXT> | --design-file <PATH>) [--dependencies <TEXT> | --dependencies-file <PATH>] [--acceptance <TEXT> | --acceptance-file <PATH>]] [--assignee <LOGIN>] [--remote <REMOTE>] [--dry-run]";

const CREATE_USAGE_HINT: &str = "usage: cargo xtask pr create --title <TITLE> (--intent <TEXT> | --intent-file <PATH>) (--design <TEXT> | --design-file <PATH>) [--dependencies <TEXT> | --dependencies-file <PATH>] [--acceptance <TEXT> | --acceptance-file <PATH>] [--base <BRANCH>] [--head <BRANCH>] [--remote <REMOTE>] [--assignee <LOGIN>] [--draft] [--dry-run]";
const EDIT_USAGE_HINT: &str = "usage: cargo xtask pr edit <PR> [--title <TITLE>] [(--intent <TEXT> | --intent-file <PATH>) (--design <TEXT> | --design-file <PATH>) [--dependencies <TEXT> | --dependencies-file <PATH>] [--acceptance <TEXT> | --acceptance-file <PATH>]] [--assignee <LOGIN>] [--remote <REMOTE>] [--dry-run]";

// Anchored GitHub pull request URL validator (`https://github.com/<owner>/<repo>/pull/<N>`).
static GITHUB_PR_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"^https://github\.com/([A-Za-z0-9-]+/[A-Za-z0-9._-]+)/pull/([1-9][0-9]{0,9})$")
        .expect("GITHUB_PR_URL_RE must compile")
});

// Intentionally unanchored prose scanner for numeric session-leak shorthand
// such as `Choice 1` or `Option 2`.
static SESSION_NUMBER_SHORTHAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"(?i)\b(?:choice|option)[ \t]{1,8}[0-9]{1,3}\b")
        .expect("SESSION_NUMBER_SHORTHAND_RE must compile")
});

// Intentionally unanchored prose scanner for capitalized lettered shorthand
// such as `Choice A` or `Option B` (case-sensitive to avoid false positives on
// natural English such as `an option a caller passes`).
static SESSION_LETTER_SHORTHAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"\b(?:Choice|Option)[ \t]{1,8}[A-Z]\b")
        .expect("SESSION_LETTER_SHORTHAND_RE must compile")
});

// Intentionally unanchored prose scanner for ephemeral chat references such as
// `as discussed`, `per our chat`, or `in this session`.
static SESSION_PHRASE_SHORTHAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(
        r"(?i)\b(?:as[ \t]{1,8}discussed|per[ \t]{1,8}our[ \t]{1,8}(?:discussion|chat|conversation)|in[ \t]{1,8}(?:this|our)[ \t]{1,8}(?:session|chat|conversation))\b",
    )
    .expect("SESSION_PHRASE_SHORTHAND_RE must compile")
});

// Intentionally unanchored prose scanner for third-person owner references.
static THIRD_PERSON_OWNER_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"\bDan(?:['\u{2019}]s|[ \t]{1,8}Kubb)?\b|(?i)\bthe[ \t]{1,8}(?:repo|repository)[ \t]{1,8}owner\b")
        .expect("THIRD_PERSON_OWNER_RE must compile")
});

/// Sealed rendered pull request body guaranteed to be produced from a parsed
/// `.github/pull_request_template.md` with zero remaining HTML comments and
/// zero session-leak shorthand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ValidatedPrBody(String);

impl ValidatedPrBody {
    /// Return the validated Markdown body text.
    #[must_use]
    pub(crate) fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated canonical GitHub pull request URL bound to a [`RepoSlug`] and
/// [`PullRequestNumber`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GitHubPrUrl {
    repo: RepoSlug,
    pr_number: PullRequestNumber,
    url: String,
}

impl GitHubPrUrl {
    /// Parse a canonical `https://github.com/<owner>/<repo>/pull/<N>` URL and
    /// confirm it matches `expected_repo`.
    pub(crate) fn parse_for_repo(raw: &str, expected_repo: &RepoSlug) -> Result<Self, String> {
        let trimmed = raw.trim();
        let Some(caps) = GITHUB_PR_URL_RE.captures(trimmed) else {
            return Err(format!(
                "invalid GitHub pull request URL `{trimmed}` (expected `https://github.com/{expected_repo}/pull/<N>`)"
            ));
        };
        let repo = parse_repo_slug(&caps[1])?;
        let pr_number = caps[2]
            .parse::<PullRequestNumber>()
            .map_err(|err| format!("invalid pull request number in URL `{trimmed}`: {err}"))?;
        verify_pr_url_parts_match_repo(pr_number, trimmed, expected_repo.as_str())?;
        Ok(Self { repo, pr_number, url: trimmed.to_owned() })
    }

    #[must_use]
    pub(crate) fn as_str(&self) -> &str {
        &self.url
    }

    #[must_use]
    pub(crate) const fn pr_number(&self) -> PullRequestNumber {
        self.pr_number
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn repo(&self) -> &RepoSlug {
        &self.repo
    }
}

/// Source of one structured PR body section provided on the CLI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SectionInput {
    /// Literal inline text supplied via `--<section> <TEXT>`.
    Inline(String),
    /// Path to a UTF-8 file supplied via `--<section>-file <PATH>`.
    File(PathBuf),
}

/// Named, complete structured body section inputs required to render
/// `.github/pull_request_template.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrBodyInputs {
    pub(crate) intent: SectionInput,
    pub(crate) design: SectionInput,
    pub(crate) dependencies: Option<SectionInput>,
    pub(crate) acceptance: Option<SectionInput>,
}

/// Collected optional section inputs parsed from `pr create` or `pr edit` flags.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct SectionFlags {
    pub(crate) intent: Option<SectionInput>,
    pub(crate) design: Option<SectionInput>,
    pub(crate) dependencies: Option<SectionInput>,
    pub(crate) acceptance: Option<SectionInput>,
}

impl SectionFlags {
    fn into_create_body(self, usage: &str) -> Result<PrBodyInputs, String> {
        let intent = self.intent.ok_or_else(|| {
            format!("missing required `--intent <TEXT>` or `--intent-file <PATH>` ({usage})")
        })?;
        let design = self.design.ok_or_else(|| {
            format!("missing required `--design <TEXT>` or `--design-file <PATH>` ({usage})")
        })?;
        Ok(PrBodyInputs {
            intent,
            design,
            dependencies: self.dependencies,
            acceptance: self.acceptance,
        })
    }

    fn into_edit_body(self, usage: &str) -> Result<Option<PrBodyInputs>, String> {
        match (self.intent, self.design, self.dependencies, self.acceptance) {
            (None, None, None, None) => Ok(None),
            (Some(intent), Some(design), dependencies, acceptance) => {
                Ok(Some(PrBodyInputs { intent, design, dependencies, acceptance }))
            }
            _ => Err(format!(
                "`pr edit` body updates require both `--intent` and `--design` to re-render `{PR_TEMPLATE_REL_PATH}` ({usage})"
            )),
        }
    }
}

/// Non-empty set of requested mutations for `cargo xtask pr edit`.
///
/// An empty edit is unrepresentable by construction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrEditChanges {
    /// Edit updates the title, plus optional body and assignee updates.
    Title { title: PrTitle, body: Option<PrBodyInputs>, assignee: Option<PrAssignee> },
    /// Edit updates the rendered body (without changing title), plus optional assignee.
    Body { body: PrBodyInputs, assignee: Option<PrAssignee> },
    /// Edit adds an assignee without changing title or body.
    Assignee(PrAssignee),
}

impl PrEditChanges {
    fn try_from_parts(
        title: Option<PrTitle>,
        body: Option<PrBodyInputs>,
        assignee: Option<PrAssignee>,
        usage: &str,
    ) -> Result<Self, String> {
        match (title, body, assignee) {
            (Some(title), body, assignee) => Ok(Self::Title { title, body, assignee }),
            (None, Some(body), assignee) => Ok(Self::Body { body, assignee }),
            (None, None, Some(assignee)) => Ok(Self::Assignee(assignee)),
            (None, None, None) => Err(format!(
                "`pr edit` requires at least one of `--title`, `--intent`/`--design`, or `--assignee` ({usage})"
            )),
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn title(&self) -> Option<&PrTitle> {
        match self {
            Self::Title { title, .. } => Some(title),
            Self::Body { .. } | Self::Assignee(_) => None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn body(&self) -> Option<&PrBodyInputs> {
        match self {
            Self::Title { body, .. } => body.as_ref(),
            Self::Body { body, .. } => Some(body),
            Self::Assignee(_) => None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) const fn assignee(&self) -> Option<&PrAssignee> {
        match self {
            Self::Title { assignee, .. } | Self::Body { assignee, .. } => assignee.as_ref(),
            Self::Assignee(assignee) => Some(assignee),
        }
    }

    fn into_parts(self) -> (Option<PrTitle>, Option<PrBodyInputs>, Option<PrAssignee>) {
        match self {
            Self::Title { title, body, assignee } => (Some(title), body, assignee),
            Self::Body { body, assignee } => (None, Some(body), assignee),
            Self::Assignee(assignee) => (None, None, Some(assignee)),
        }
    }
}

/// Parsed CLI arguments for `cargo xtask pr create`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrCreateArgs {
    pub(crate) title: PrTitle,
    pub(crate) body: PrBodyInputs,
    pub(crate) base: GitBranchName,
    pub(crate) head: Option<RepoBranchName>,
    pub(crate) remote: GitRemoteName,
    pub(crate) assignee: PrAssignee,
    pub(crate) draft: bool,
    pub(crate) mode: PrExecutionMode,
}

/// Parsed CLI arguments for `cargo xtask pr edit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrEditArgs {
    pub(crate) pr_number: PullRequestNumber,
    pub(crate) changes: PrEditChanges,
    pub(crate) remote: GitRemoteName,
    pub(crate) mode: PrExecutionMode,
}

/// Closed disposition of a completed `cargo xtask pr create` invocation.
///
/// Makes `DryRun` with a URL and `Live` without a validated URL unrepresentable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrCreateDisposition {
    /// Preview only; GitHub was not mutated.
    DryRun,
    /// Pull request was opened on GitHub and returned a verified repository-bound URL.
    Opened(GitHubPrUrl),
}

/// Verified outcome of a `cargo xtask pr create` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrCreateOutcome {
    pub(crate) repo: RepoSlug,
    pub(crate) title: PrTitle,
    pub(crate) body: ValidatedPrBody,
    pub(crate) base_branch: GitBranchName,
    pub(crate) head_branch: RepoBranchName,
    pub(crate) assignee: PrAssignee,
    pub(crate) draft: bool,
    pub(crate) verified_commits: NonZeroUsize,
    pub(crate) disposition: PrCreateDisposition,
}

/// Verified outcome of a `cargo xtask pr edit` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrEditOutcome {
    pub(crate) pr_number: PullRequestNumber,
    pub(crate) pr_url: GitHubPrUrl,
    pub(crate) base_branch: GitBranchName,
    pub(crate) head_branch: RepoBranchName,
    pub(crate) is_draft: bool,
    pub(crate) effective_title: PrTitle,
    pub(crate) updated_title: bool,
    pub(crate) rendered_body: Option<ValidatedPrBody>,
    pub(crate) added_assignee: Option<PrAssignee>,
    pub(crate) mode: PrExecutionMode,
    pub(crate) verified_commits: NonZeroUsize,
}

#[derive(Debug, Deserialize)]
struct RawEditablePullRequest {
    number: u32,
    url: String,
    state: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
    #[serde(rename = "baseRefName")]
    base_ref_name: String,
    #[serde(rename = "headRefName")]
    head_ref_name: String,
    #[serde(rename = "headRefOid")]
    head_ref_oid: String,
    title: String,
    body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EditablePullRequestSnapshot {
    number: PullRequestNumber,
    raw_url: String,
    state: PrState,
    is_draft: bool,
    base_ref_name: GitBranchName,
    head_ref_name: RepoBranchName,
    head_ref_oid: FullGitSha,
    title: String,
    body: String,
}

/// Single-source commit-admission seam (`validate_candidate_range`).
pub(crate) type CommitRangeValidator<'a> =
    &'a mut dyn FnMut(&Path, &FullGitSha, &FullGitSha) -> Result<NonZeroUsize, String>;

/// Single-source `pr merge` dispatch seam.
pub(crate) type MergeSubcommandHandler<'a> =
    &'a mut dyn FnMut(&Path, &[String]) -> Result<(), String>;

/// Sealed, parsed `.github/pull_request_template.md` layout containing the five
/// literal slices around the four canonical placeholder slots in fixed order
/// (`Intent`, `Design`, `Dependencies`, `Acceptance`).
///
/// Parsing the template independently before substituting user section text
/// ensures user text can never spoof missing template headings or comments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ParsedPrTemplate {
    before_intent: String,
    between_intent_and_design: String,
    between_design_and_dependencies: String,
    between_dependencies_and_acceptance: String,
    after_acceptance: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TemplateSlot {
    Intent,
    Design,
    Dependencies,
    Acceptance,
}

impl ParsedPrTemplate {
    /// Parse a raw `.github/pull_request_template.md` string into a verified
    /// four-slot layout, failing closed on missing, duplicate, out-of-order,
    /// nested, unclosed, or unrecognized HTML comments.
    pub(crate) fn parse(template: &str) -> Result<Self, String> {
        let normalized = template.replace("\r\n", "\n");
        let mut rest = normalized.as_str();
        let mut segments: Vec<&str> = Vec::with_capacity(5);
        let mut slots: Vec<TemplateSlot> = Vec::with_capacity(4);
        let mut template_prefix = String::with_capacity(normalized.len());

        while let Some(open_idx) = rest.find("<!--") {
            let before = &rest[..open_idx];
            if before.contains("-->") {
                return Err("malformed PR template: unexpected closing `-->` outside HTML comment"
                    .to_owned());
            }
            template_prefix.push_str(before);
            let after_open = &rest[open_idx + 4..];
            let Some(close_idx) = after_open.find("-->") else {
                return Err("malformed PR template: unclosed HTML comment `<!--`".to_owned());
            };
            let comment_body = &after_open[..close_idx];
            if comment_body.contains("<!--") {
                return Err("malformed PR template: nested `<!--` inside HTML comment".to_owned());
            }
            let slot =
                classify_template_comment(&template_prefix, comment_body).ok_or_else(|| {
                    "malformed PR template: unrecognized HTML comment placeholder".to_owned()
                })?;
            segments.push(before);
            slots.push(slot);
            rest = &after_open[close_idx + 3..];
        }

        if rest.contains("-->") {
            return Err(
                "malformed PR template: unexpected closing `-->` outside HTML comment".to_owned()
            );
        }
        segments.push(rest);

        if slots.as_slice()
            != [
                TemplateSlot::Intent,
                TemplateSlot::Design,
                TemplateSlot::Dependencies,
                TemplateSlot::Acceptance,
            ]
        {
            return Err(
                "malformed PR template: expected placeholders in exact canonical order (`Intent`, `Design`, `Dependencies`, `Acceptance`)"
                    .to_owned(),
            );
        }

        Ok(Self {
            before_intent: segments[0].to_owned(),
            between_intent_and_design: segments[1].to_owned(),
            between_design_and_dependencies: segments[2].to_owned(),
            between_dependencies_and_acceptance: segments[3].to_owned(),
            after_acceptance: segments[4].to_owned(),
        })
    }

    /// Render validated [`PrBodySections`] into this parsed template layout,
    /// omitting unused optional sections and verifying final text hygiene.
    pub(crate) fn render(&self, sections: &PrBodySections) -> Result<ValidatedPrBody, String> {
        let mut rendered = String::new();
        rendered.push_str(&self.before_intent);
        rendered.push_str(sections.intent().as_str());
        rendered.push_str(&self.between_intent_and_design);
        rendered.push_str(sections.design().as_str());
        rendered.push_str(&self.between_design_and_dependencies);
        if let Some(deps) = sections.dependencies() {
            let _ = write!(rendered, "## Dependencies\n\n{}", deps.as_str());
        }
        rendered.push_str(&self.between_dependencies_and_acceptance);
        if let Some(acc) = sections.acceptance() {
            let _ = write!(rendered, "## Acceptance\n\n{}", acc.as_str());
        }
        rendered.push_str(&self.after_acceptance);

        let final_body = normalize_rendered_markdown(&rendered);
        validate_pr_text_hygiene("PR body", &final_body)?;
        Ok(ValidatedPrBody(final_body))
    }
}

/// Sealed witness proving that a PR's target repository, fetched remote base
/// commit SHA, fetched remote head commit SHA (matching local head on create or
/// GitHub `headRefOid` on edit), and non-empty `commit-msg --candidate` range
/// have all been verified before mutating GitHub.
mod verified_range {
    use std::num::NonZeroUsize;
    use std::path::Path;

    use crate::domain::{
        FullGitSha, GitBranchName, GitRemoteName, PullRequestNumber, RepoBranchName, RepoSlug,
    };
    use crate::merge_pr::{
        CommandRunner, fetch_verified_ref_sha, parse_fetched_sha, parse_repo_slug, run_checked,
        verify_remote_matches_gh_repo,
    };

    use super::{CommitRangeValidator, GitHubPrUrl};

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct VerifiedPrRange {
        repo: RepoSlug,
        base_sha: FullGitSha,
        head_sha: FullGitSha,
        commits: NonZeroUsize,
    }

    impl VerifiedPrRange {
        #[must_use]
        pub(crate) const fn repo(&self) -> &RepoSlug {
            &self.repo
        }

        #[must_use]
        pub(crate) const fn commits(&self) -> NonZeroUsize {
            self.commits
        }
    }

    pub(crate) fn verify_create_range(
        repo_root: &Path,
        remote: &GitRemoteName,
        base_branch: &GitBranchName,
        head_branch: &RepoBranchName,
        runner: &mut dyn CommandRunner,
        validate_commits: CommitRangeValidator<'_>,
    ) -> Result<VerifiedPrRange, String> {
        let repo = parse_repo_slug(&run_checked(
            runner,
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            repo_root,
        )?)?;
        let verified_url = verify_remote_matches_gh_repo(runner, repo_root, remote, repo.as_str())?;

        let base_refspec = format!("refs/heads/{base_branch}");
        let base_sha = fetch_verified_ref_sha(
            runner,
            repo_root,
            &verified_url,
            &base_refspec,
            &format!("{remote}/{base_branch}"),
        )?;

        let head_str = head_branch.to_string();
        let remote_head_refspec = format!("refs/heads/{head_str}");
        let remote_head_sha = fetch_verified_ref_sha(
            runner,
            repo_root,
            &verified_url,
            &remote_head_refspec,
            &format!("{remote}/{head_str}"),
        )?;

        let local_head_ref = format!("refs/heads/{head_str}^{{commit}}");
        let local_head_sha = parse_fetched_sha(
            &run_checked(
                runner,
                "git",
                &["rev-parse", "--verify", "--quiet", &local_head_ref],
                repo_root,
            )?,
            &head_str,
        )?;
        if local_head_sha != remote_head_sha {
            return Err(format!(
                "local branch `{head_str}` ({local_head_sha}) does not match `{remote}/{head_str}` ({remote_head_sha}); push your branch before running `cargo xtask pr create`"
            ));
        }

        let commits = validate_commits(repo_root, &base_sha, &remote_head_sha)?;
        Ok(VerifiedPrRange { repo, base_sha, head_sha: remote_head_sha, commits })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "verifies repository binding, PR URL match, fetched remote base and PR head SHAs, and candidate commit range"
    )]
    pub(crate) fn verify_edit_range(
        repo_root: &Path,
        remote: &GitRemoteName,
        pr_number: PullRequestNumber,
        raw_pr_url: &str,
        base_branch: &GitBranchName,
        expected_head_sha: &FullGitSha,
        runner: &mut dyn CommandRunner,
        validate_commits: CommitRangeValidator<'_>,
    ) -> Result<(VerifiedPrRange, GitHubPrUrl), String> {
        let repo = parse_repo_slug(&run_checked(
            runner,
            "gh",
            &["repo", "view", "--json", "nameWithOwner", "--jq", ".nameWithOwner"],
            repo_root,
        )?)?;
        let pr_url = GitHubPrUrl::parse_for_repo(raw_pr_url, &repo)?;
        if pr_url.pr_number() != pr_number {
            return Err(format!(
                "PR #{pr_number} URL `{}` points to PR #{}",
                pr_url.as_str(),
                pr_url.pr_number()
            ));
        }
        let verified_url = verify_remote_matches_gh_repo(runner, repo_root, remote, repo.as_str())?;

        let base_refspec = format!("refs/heads/{base_branch}");
        let base_sha = fetch_verified_ref_sha(
            runner,
            repo_root,
            &verified_url,
            &base_refspec,
            &format!("{remote}/{base_branch}"),
        )?;

        let pr_refspec = format!("refs/pull/{pr_number}/head");
        let fetched_head_sha =
            fetch_verified_ref_sha(runner, repo_root, &verified_url, &pr_refspec, &pr_refspec)?;
        if &fetched_head_sha != expected_head_sha {
            return Err(format!(
                "PR #{pr_number} head moved during verification: GitHub reported `{expected_head_sha}`, but `{pr_refspec}` resolved to `{fetched_head_sha}`"
            ));
        }

        let commits = validate_commits(repo_root, &base_sha, &fetched_head_sha)?;
        Ok((VerifiedPrRange { repo, base_sha, head_sha: fetched_head_sha, commits }, pr_url))
    }
}

use verified_range::{VerifiedPrRange, verify_create_range, verify_edit_range};

/// Entrypoint for `cargo xtask pr <create|edit|merge> ...`.
pub(crate) fn run(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let mut runner = SystemCommandRunner::new(GateKind::NetworkHelper);
    let mut validate_commits = commit_msg::validate_candidate_range;
    let mut run_merge = merge_pr::run;
    run_with_runner(repo_root, extra_args, &mut runner, &mut validate_commits, &mut run_merge)
}

/// Dispatch `cargo xtask pr <create|edit|merge>` with injectable command,
/// commit-admission, and merge handlers.
pub(crate) fn run_with_runner(
    repo_root: &Path,
    extra_args: &[String],
    runner: &mut dyn CommandRunner,
    validate_commits: CommitRangeValidator<'_>,
    run_merge: MergeSubcommandHandler<'_>,
) -> Result<(), String> {
    let Some((raw_sub, sub_args)) = extra_args.split_first() else {
        return Err(format!("missing `pr` subcommand ({PR_USAGE_HINT})"));
    };
    let sub = PrSubcommand::parse(raw_sub)
        .map_err(|_| format!("unknown `pr` subcommand `{raw_sub}` ({PR_USAGE_HINT})"))?;
    match sub {
        PrSubcommand::Create => {
            let outcome = run_create_with(repo_root, sub_args, runner, validate_commits)?;
            print!("{}", format_create_outcome(&outcome));
            Ok(())
        }
        PrSubcommand::Edit => {
            let outcome = run_edit_with(repo_root, sub_args, runner, validate_commits)?;
            print!("{}", format_edit_outcome(&outcome));
            Ok(())
        }
        PrSubcommand::Merge => run_merge(repo_root, sub_args),
    }
}

/// Scan `text` for any forbidden PR hygiene violation (remaining HTML comment
/// markers, session-leak shorthand, or third-person owner references).
#[must_use]
pub(crate) fn find_pr_hygiene_violation(text: &str) -> Option<(PrHygieneViolationKind, String)> {
    if text.contains("<!--") {
        return Some((PrHygieneViolationKind::HtmlComment, "<!--".to_owned()));
    }
    if text.contains("-->") {
        return Some((PrHygieneViolationKind::HtmlComment, "-->".to_owned()));
    }
    if let Some(found) = SESSION_NUMBER_SHORTHAND_RE.find(text) {
        return Some((PrHygieneViolationKind::SessionShorthand, found.as_str().to_owned()));
    }
    if let Some(found) = SESSION_LETTER_SHORTHAND_RE.find(text) {
        return Some((PrHygieneViolationKind::SessionShorthand, found.as_str().to_owned()));
    }
    if let Some(found) = SESSION_PHRASE_SHORTHAND_RE.find(text) {
        return Some((PrHygieneViolationKind::SessionShorthand, found.as_str().to_owned()));
    }
    if let Some(found) = THIRD_PERSON_OWNER_RE.find(text) {
        return Some((PrHygieneViolationKind::ThirdPersonOwner, found.as_str().to_owned()));
    }
    None
}

/// Fail closed if `text` contains any forbidden HTML comment marker, session
/// shorthand, or third-person owner reference.
pub(crate) fn validate_pr_text_hygiene(label: &str, text: &str) -> Result<(), String> {
    let Some((kind, matched)) = find_pr_hygiene_violation(text) else {
        return Ok(());
    };
    let detail = match kind {
        PrHygieneViolationKind::HtmlComment => {
            format!("leftover template HTML comment marker `{matched}`")
        }
        PrHygieneViolationKind::SessionShorthand => {
            format!("ephemeral session shorthand `{matched}`")
        }
        PrHygieneViolationKind::ThirdPersonOwner => {
            format!("third-person owner reference `{matched}`")
        }
    };
    Err(format!("{label} failed hygiene check ({}): found {detail}", kind.as_str()))
}

/// Parse and hygiene-check a conventional `type(scope): imperative summary` PR title.
pub(crate) fn parse_validated_pr_title(raw: &str) -> Result<PrTitle, String> {
    let title = PrTitle::parse(raw)?;
    validate_pr_text_hygiene("PR title", title.summary().as_str())?;
    Ok(title)
}

fn last_non_empty_line(text: &str) -> Option<&str> {
    text.lines().rev().map(str::trim).find(|line| !line.is_empty())
}

fn classify_template_comment(preceding_template: &str, comment_body: &str) -> Option<TemplateSlot> {
    let has_dependencies_heading =
        comment_body.lines().any(|line| line.trim() == "## Dependencies");
    let has_acceptance_heading = comment_body.lines().any(|line| line.trim() == "## Acceptance");
    if has_dependencies_heading && !has_acceptance_heading {
        return Some(TemplateSlot::Dependencies);
    }
    if has_acceptance_heading && !has_dependencies_heading {
        return Some(TemplateSlot::Acceptance);
    }
    match last_non_empty_line(preceding_template) {
        Some("## Intent") => Some(TemplateSlot::Intent),
        Some("## Design") => Some(TemplateSlot::Design),
        _ => None,
    }
}

fn normalize_rendered_markdown(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut pending_blank = false;
    for line in raw.lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.is_empty() {
            if !out.is_empty() {
                pending_blank = true;
            }
        } else {
            if !out.is_empty() {
                out.push('\n');
                if pending_blank {
                    out.push('\n');
                }
            }
            out.push_str(trimmed_end);
            pending_blank = false;
        }
    }
    out
}

/// Parse `.github/pull_request_template.md` independently and substitute
/// structured [`PrBodySections`], omitting unused optional sections and failing
/// closed on template drift, leftover HTML comments, or session-leak shorthand.
#[cfg(test)]
pub(crate) fn render_pr_body_from_template(
    template: &str,
    sections: &PrBodySections,
) -> Result<ValidatedPrBody, String> {
    ParsedPrTemplate::parse(template)?.render(sections)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrSwitchFlag {
    Draft,
    DryRun,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrValueFlag {
    Title,
    Intent,
    IntentFile,
    Design,
    DesignFile,
    Dependencies,
    DependenciesFile,
    Acceptance,
    AcceptanceFile,
    Base,
    Head,
    Remote,
    Assignee,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrFlagKind {
    Switch(PrSwitchFlag),
    Value(PrValueFlag),
}

const fn classify_pr_flag(flag: PrCliFlag) -> PrFlagKind {
    match flag {
        PrCliFlag::Draft => PrFlagKind::Switch(PrSwitchFlag::Draft),
        PrCliFlag::DryRun => PrFlagKind::Switch(PrSwitchFlag::DryRun),
        PrCliFlag::Title => PrFlagKind::Value(PrValueFlag::Title),
        PrCliFlag::Intent => PrFlagKind::Value(PrValueFlag::Intent),
        PrCliFlag::IntentFile => PrFlagKind::Value(PrValueFlag::IntentFile),
        PrCliFlag::Design => PrFlagKind::Value(PrValueFlag::Design),
        PrCliFlag::DesignFile => PrFlagKind::Value(PrValueFlag::DesignFile),
        PrCliFlag::Dependencies => PrFlagKind::Value(PrValueFlag::Dependencies),
        PrCliFlag::DependenciesFile => PrFlagKind::Value(PrValueFlag::DependenciesFile),
        PrCliFlag::Acceptance => PrFlagKind::Value(PrValueFlag::Acceptance),
        PrCliFlag::AcceptanceFile => PrFlagKind::Value(PrValueFlag::AcceptanceFile),
        PrCliFlag::Base => PrFlagKind::Value(PrValueFlag::Base),
        PrCliFlag::Head => PrFlagKind::Value(PrValueFlag::Head),
        PrCliFlag::Remote => PrFlagKind::Value(PrValueFlag::Remote),
        PrCliFlag::Assignee => PrFlagKind::Value(PrValueFlag::Assignee),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrCliToken<'a> {
    Switch(PrSwitchFlag),
    Valued(PrValueFlag, PrCliFlag, &'a str),
    Positional(&'a str),
}

fn is_recognized_flag_token(token: &str) -> bool {
    PrCliFlag::parse(token).is_ok()
        || token.split_once('=').is_some_and(|(flag, _)| PrCliFlag::parse(flag).is_ok())
}

fn tokenize_pr_args<'a>(
    extra_args: &'a [String],
    subcommand: &str,
    usage: &str,
) -> Result<Vec<PrCliToken<'a>>, String> {
    let mut tokens = Vec::with_capacity(extra_args.len());
    let mut remaining = extra_args;
    while let Some(arg) = remaining.first() {
        let raw = arg.as_str();
        if let Ok(flag) = PrCliFlag::parse(raw) {
            match classify_pr_flag(flag) {
                PrFlagKind::Switch(switch_flag) => {
                    tokens.push(PrCliToken::Switch(switch_flag));
                    remaining = &remaining[1..];
                }
                PrFlagKind::Value(value_flag) => {
                    let value = remaining
                        .get(1)
                        .map(String::as_str)
                        .ok_or_else(|| format!("`{raw}` requires a value ({usage})"))?;
                    if is_recognized_flag_token(value) {
                        return Err(format!(
                            "`{raw}` requires a value before `{value}`; use `{raw}=<VALUE>` for literal text matching a flag ({usage})"
                        ));
                    }
                    tokens.push(PrCliToken::Valued(value_flag, flag, value));
                    remaining = &remaining[2..];
                }
            }
        } else if let Some((raw_flag, value)) = raw.split_once('=')
            && let Ok(flag) = PrCliFlag::parse(raw_flag)
        {
            match classify_pr_flag(flag) {
                PrFlagKind::Switch(_) => {
                    return Err(format!("switch `{raw_flag}` does not accept a value ({usage})"));
                }
                PrFlagKind::Value(value_flag) => {
                    tokens.push(PrCliToken::Valued(value_flag, flag, value));
                    remaining = &remaining[1..];
                }
            }
        } else if raw.starts_with('-') {
            return Err(format!("unknown `{subcommand}` option `{raw}` ({usage})"));
        } else {
            tokens.push(PrCliToken::Positional(raw));
            remaining = &remaining[1..];
        }
    }
    Ok(tokens)
}

fn set_section_input(
    slot: &mut Option<SectionInput>,
    name: &str,
    input: SectionInput,
    usage: &str,
) -> Result<(), String> {
    if slot.is_some() {
        return Err(format!("duplicate `--{name}` / `--{name}-file` option ({usage})"));
    }
    *slot = Some(input);
    Ok(())
}

fn apply_section_flag(
    flag: PrValueFlag,
    value: &str,
    sections: &mut SectionFlags,
    usage: &str,
) -> Result<bool, String> {
    let (slot, name, input) = match flag {
        PrValueFlag::Intent => {
            (&mut sections.intent, "intent", SectionInput::Inline(value.to_owned()))
        }
        PrValueFlag::IntentFile => {
            (&mut sections.intent, "intent", SectionInput::File(PathBuf::from(value)))
        }
        PrValueFlag::Design => {
            (&mut sections.design, "design", SectionInput::Inline(value.to_owned()))
        }
        PrValueFlag::DesignFile => {
            (&mut sections.design, "design", SectionInput::File(PathBuf::from(value)))
        }
        PrValueFlag::Dependencies => {
            (&mut sections.dependencies, "dependencies", SectionInput::Inline(value.to_owned()))
        }
        PrValueFlag::DependenciesFile => {
            (&mut sections.dependencies, "dependencies", SectionInput::File(PathBuf::from(value)))
        }
        PrValueFlag::Acceptance => {
            (&mut sections.acceptance, "acceptance", SectionInput::Inline(value.to_owned()))
        }
        PrValueFlag::AcceptanceFile => {
            (&mut sections.acceptance, "acceptance", SectionInput::File(PathBuf::from(value)))
        }
        PrValueFlag::Title
        | PrValueFlag::Base
        | PrValueFlag::Head
        | PrValueFlag::Remote
        | PrValueFlag::Assignee => return Ok(false),
    };
    set_section_input(slot, name, input, usage)?;
    Ok(true)
}

fn ensure_flag_absent(already_set: bool, flag: PrCliFlag, usage: &str) -> Result<(), String> {
    if already_set {
        return Err(format!("duplicate `{}` option ({usage})", flag.as_str()));
    }
    Ok(())
}

fn parse_base_branch_opt(raw: Option<&str>) -> Result<GitBranchName, String> {
    let value = raw.unwrap_or(DEFAULT_BASE);
    GitBranchName::try_new(value.to_owned())
        .map_err(|err| format!("invalid `--base` branch `{value}`: {err}"))
}

fn parse_remote_opt(raw: Option<&str>) -> Result<GitRemoteName, String> {
    let value = raw.unwrap_or(DEFAULT_REMOTE);
    GitRemoteName::try_new(value.to_owned())
        .map_err(|err| format!("invalid `--remote` name `{value}`: {err}"))
}

/// Parse CLI arguments for `cargo xtask pr create`.
pub(crate) fn parse_create_args(extra_args: &[String]) -> Result<PrCreateArgs, String> {
    let tokens = tokenize_pr_args(extra_args, "pr create", CREATE_USAGE_HINT)?;
    let mut title: Option<PrTitle> = None;
    let mut sections = SectionFlags::default();
    let mut raw_base: Option<&str> = None;
    let mut head: Option<RepoBranchName> = None;
    let mut raw_remote: Option<&str> = None;
    let mut assignee: Option<PrAssignee> = None;
    let mut draft = false;
    let mut mode = PrExecutionMode::Live;

    for token in tokens {
        match token {
            PrCliToken::Switch(PrSwitchFlag::Draft) => draft = true,
            PrCliToken::Switch(PrSwitchFlag::DryRun) => mode = PrExecutionMode::DryRun,
            PrCliToken::Valued(value_flag, flag, val) => {
                if !apply_section_flag(value_flag, val, &mut sections, CREATE_USAGE_HINT)? {
                    match value_flag {
                        PrValueFlag::Title => {
                            ensure_flag_absent(title.is_some(), flag, CREATE_USAGE_HINT)?;
                            title = Some(parse_validated_pr_title(val)?);
                        }
                        PrValueFlag::Base => {
                            ensure_flag_absent(raw_base.is_some(), flag, CREATE_USAGE_HINT)?;
                            raw_base = Some(val);
                        }
                        PrValueFlag::Head => {
                            ensure_flag_absent(head.is_some(), flag, CREATE_USAGE_HINT)?;
                            head = Some(RepoBranchName::parse(val)?);
                        }
                        PrValueFlag::Remote => {
                            ensure_flag_absent(raw_remote.is_some(), flag, CREATE_USAGE_HINT)?;
                            raw_remote = Some(val);
                        }
                        _ => {
                            ensure_flag_absent(assignee.is_some(), flag, CREATE_USAGE_HINT)?;
                            assignee = Some(PrAssignee::parse(val)?);
                        }
                    }
                }
            }
            PrCliToken::Positional(arg) => {
                return Err(format!("unknown `pr create` argument `{arg}` ({CREATE_USAGE_HINT})"));
            }
        }
    }

    let title =
        title.ok_or_else(|| format!("missing required `--title <TITLE>` ({CREATE_USAGE_HINT})"))?;
    let body = sections.into_create_body(CREATE_USAGE_HINT)?;
    let base = parse_base_branch_opt(raw_base)?;
    let remote = parse_remote_opt(raw_remote)?;

    Ok(PrCreateArgs {
        title,
        body,
        base,
        head,
        remote,
        assignee: assignee.unwrap_or_default(),
        draft,
        mode,
    })
}

/// Parse CLI arguments for `cargo xtask pr edit`.
pub(crate) fn parse_edit_args(extra_args: &[String]) -> Result<PrEditArgs, String> {
    let tokens = tokenize_pr_args(extra_args, "pr edit", EDIT_USAGE_HINT)?;
    let mut pr_number: Option<PullRequestNumber> = None;
    let mut title: Option<PrTitle> = None;
    let mut sections = SectionFlags::default();
    let mut assignee: Option<PrAssignee> = None;
    let mut raw_remote: Option<&str> = None;
    let mut mode = PrExecutionMode::Live;

    for token in tokens {
        match token {
            PrCliToken::Switch(PrSwitchFlag::DryRun) => mode = PrExecutionMode::DryRun,
            PrCliToken::Switch(PrSwitchFlag::Draft) => {
                return Err(format!("`--draft` is not supported by `pr edit` ({EDIT_USAGE_HINT})"));
            }
            PrCliToken::Valued(value_flag, flag, val) => {
                if !apply_section_flag(value_flag, val, &mut sections, EDIT_USAGE_HINT)? {
                    match value_flag {
                        PrValueFlag::Title => {
                            ensure_flag_absent(title.is_some(), flag, EDIT_USAGE_HINT)?;
                            title = Some(parse_validated_pr_title(val)?);
                        }
                        PrValueFlag::Assignee => {
                            ensure_flag_absent(assignee.is_some(), flag, EDIT_USAGE_HINT)?;
                            assignee = Some(PrAssignee::parse(val)?);
                        }
                        PrValueFlag::Remote => {
                            ensure_flag_absent(raw_remote.is_some(), flag, EDIT_USAGE_HINT)?;
                            raw_remote = Some(val);
                        }
                        _ => {
                            return Err(format!(
                                "`{}` is not supported by `pr edit` ({EDIT_USAGE_HINT})",
                                flag.as_str()
                            ));
                        }
                    }
                }
            }
            PrCliToken::Positional(arg) => {
                if pr_number.is_some() {
                    return Err(format!(
                        "unexpected extra argument `{arg}`; specify only one `<PR>` number ({EDIT_USAGE_HINT})"
                    ));
                }
                let parsed = arg.trim().parse::<PullRequestNumber>().map_err(|err| {
                    format!("invalid pull request number `{arg}`: {err} ({EDIT_USAGE_HINT})")
                })?;
                pr_number = Some(parsed);
            }
        }
    }

    let pr_number =
        pr_number.ok_or_else(|| format!("missing required `<PR>` number ({EDIT_USAGE_HINT})"))?;
    let body = sections.into_edit_body(EDIT_USAGE_HINT)?;
    let changes = PrEditChanges::try_from_parts(title, body, assignee, EDIT_USAGE_HINT)?;
    let remote = parse_remote_opt(raw_remote)?;

    Ok(PrEditArgs { pr_number, changes, remote, mode })
}

fn load_section_content(
    repo_root: &Path,
    label: &str,
    input: &SectionInput,
) -> Result<PrSectionContent, String> {
    let raw = match input {
        SectionInput::Inline(text) => text.clone(),
        SectionInput::File(path) => {
            let resolved = if path.is_absolute() { path.clone() } else { repo_root.join(path) };
            fs::read_to_string(&resolved).map_err(|err| {
                format!("failed to read `{label}` file `{}`: {err}", resolved.display())
            })?
        }
    };
    PrSectionContent::parse_multiline(&raw)
        .map_err(|err| format!("invalid `{label}` section: {err}"))
}

fn load_and_render_template(
    repo_root: &Path,
    body: &PrBodyInputs,
) -> Result<ValidatedPrBody, String> {
    let template_path = repo_root.join(PR_TEMPLATE_REL_PATH);
    let template = fs::read_to_string(&template_path).map_err(|err| {
        format!("failed to read PR template `{}`: {err}", template_path.display())
    })?;
    let parsed_template = ParsedPrTemplate::parse(&template)?;
    let intent_val = load_section_content(repo_root, "Intent", &body.intent)?;
    let design_val = load_section_content(repo_root, "Design", &body.design)?;
    let dependencies_val = match &body.dependencies {
        Some(input) => Some(load_section_content(repo_root, "Dependencies", input)?),
        None => None,
    };
    let acceptance_val = match &body.acceptance {
        Some(input) => Some(load_section_content(repo_root, "Acceptance", input)?),
        None => None,
    };
    let sections = PrBodySections::new(intent_val, design_val, dependencies_val, acceptance_val);
    parsed_template.render(&sections)
}

fn resolve_head_branch(
    repo_root: &Path,
    explicit: Option<RepoBranchName>,
    runner: &mut dyn CommandRunner,
) -> Result<RepoBranchName, String> {
    if let Some(branch) = explicit {
        return Ok(branch);
    }
    let raw = run_checked(runner, "git", &["rev-parse", "--abbrev-ref", "HEAD"], repo_root)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "HEAD" {
        return Err(
            "detached HEAD has no branch name; check out a named `<owner>/<verb>/<slug>` branch or pass `--head <BRANCH>`"
                .to_owned(),
        );
    }
    RepoBranchName::parse(trimmed)
}

#[expect(
    clippy::too_many_arguments,
    reason = "invokes gh pr create strictly from a verified range witness and validated metadata"
)]
fn execute_gh_pr_create(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    verified_range: &VerifiedPrRange,
    base_branch: &GitBranchName,
    head_branch: &RepoBranchName,
    title: &PrTitle,
    body: &ValidatedPrBody,
    assignee: &PrAssignee,
    draft: bool,
) -> Result<GitHubPrUrl, String> {
    let head_str = head_branch.to_string();
    let title_str = title.to_string();
    let mut gh_args = vec![
        "pr",
        "create",
        "--repo",
        verified_range.repo().as_str(),
        "--base",
        base_branch.as_str(),
        "--head",
        &head_str,
        "--title",
        &title_str,
        "--body",
        body.as_str(),
        "--assignee",
        assignee.as_str(),
    ];
    if draft {
        gh_args.push("--draft");
    }
    let raw_url = run_checked(runner, "gh", &gh_args, repo_root)?;
    GitHubPrUrl::parse_for_repo(&raw_url, verified_range.repo()).map_err(|err| {
        format!(
            "`gh pr create` exited 0 but returned an unexpected URL ({err}); a pull request may already exist on GitHub, so inspect open pull requests before retrying"
        )
    })
}

/// Execute `cargo xtask pr create` with injected command and commit-admission seams.
pub(crate) fn run_create_with(
    repo_root: &Path,
    extra_args: &[String],
    runner: &mut dyn CommandRunner,
    validate_commits: CommitRangeValidator<'_>,
) -> Result<PrCreateOutcome, String> {
    let args = parse_create_args(extra_args)?;
    let body = load_and_render_template(repo_root, &args.body)?;
    let head_branch = resolve_head_branch(repo_root, args.head, runner)?;
    if head_branch.to_string() == args.base.as_str() {
        return Err(format!(
            "PR head branch `{head_branch}` matches target base branch `{}`",
            args.base
        ));
    }

    let verified_range = verify_create_range(
        repo_root,
        &args.remote,
        &args.base,
        &head_branch,
        runner,
        validate_commits,
    )?;

    let disposition = match args.mode {
        PrExecutionMode::DryRun => PrCreateDisposition::DryRun,
        PrExecutionMode::Live => PrCreateDisposition::Opened(execute_gh_pr_create(
            runner,
            repo_root,
            &verified_range,
            &args.base,
            &head_branch,
            &args.title,
            &body,
            &args.assignee,
            args.draft,
        )?),
    };

    Ok(PrCreateOutcome {
        repo: verified_range.repo().clone(),
        title: args.title,
        body,
        base_branch: args.base,
        head_branch,
        assignee: args.assignee,
        draft: args.draft,
        verified_commits: verified_range.commits(),
        disposition,
    })
}

fn parse_editable_pr_snapshot(raw_json: &str) -> Result<EditablePullRequestSnapshot, String> {
    let raw: RawEditablePullRequest = serde_json::from_str(raw_json)
        .map_err(|err| format!("failed to parse `gh pr view` JSON: {err}"))?;
    let number = PullRequestNumber::from_u32(raw.number).ok_or_else(|| {
        format!("invalid pull request number `{}` in `gh pr view` JSON", raw.number)
    })?;
    let raw_url = raw.url.trim().to_owned();
    if raw_url.is_empty() {
        return Err("`gh pr view` returned an empty pull request `url`".to_owned());
    }
    let state = PrState::parse(raw.state.trim())
        .map_err(|err| format!("unsupported PR `state` `{}`: {err}", raw.state))?;
    let base_ref_name = GitBranchName::try_new(raw.base_ref_name.clone())
        .map_err(|err| format!("invalid PR `baseRefName` `{}`: {err}", raw.base_ref_name))?;
    let head_ref_name = RepoBranchName::parse(&raw.head_ref_name)?;
    let head_ref_oid = FullGitSha::try_new(raw.head_ref_oid.trim().to_ascii_lowercase())
        .map_err(|err| format!("invalid PR `headRefOid` `{}`: {err}", raw.head_ref_oid))?;
    Ok(EditablePullRequestSnapshot {
        number,
        raw_url,
        state,
        is_draft: raw.is_draft,
        base_ref_name,
        head_ref_name,
        head_ref_oid,
        title: raw.title,
        body: raw.body,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "invokes gh pr edit strictly from a verified range witness and validated updates"
)]
fn execute_gh_pr_edit(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    verified_range: &VerifiedPrRange,
    pr_number: PullRequestNumber,
    effective_title: &PrTitle,
    updated_title: bool,
    rendered_body: Option<&ValidatedPrBody>,
    assignee: Option<&PrAssignee>,
) -> Result<(), String> {
    let pr_str = pr_number.to_string();
    let title_str = effective_title.to_string();
    let mut gh_args = vec!["pr", "edit", &pr_str, "--repo", verified_range.repo().as_str()];
    if updated_title {
        gh_args.push("--title");
        gh_args.push(&title_str);
    }
    if let Some(body) = rendered_body {
        gh_args.push("--body");
        gh_args.push(body.as_str());
    }
    if let Some(login) = assignee {
        gh_args.push("--add-assignee");
        gh_args.push(login.as_str());
    }
    drop(run_checked(runner, "gh", &gh_args, repo_root)?);
    Ok(())
}

/// Execute `cargo xtask pr edit` with injected command and commit-admission seams.
pub(crate) fn run_edit_with(
    repo_root: &Path,
    extra_args: &[String],
    runner: &mut dyn CommandRunner,
    validate_commits: CommitRangeValidator<'_>,
) -> Result<PrEditOutcome, String> {
    let args = parse_edit_args(extra_args)?;
    let (new_title, body_inputs, assignee) = args.changes.into_parts();
    let rendered_body = match &body_inputs {
        Some(inputs) => Some(load_and_render_template(repo_root, inputs)?),
        None => None,
    };

    let pr_str = args.pr_number.to_string();
    let pr_json = run_checked(
        runner,
        "gh",
        &["pr", "view", &pr_str, "--json", PR_EDIT_VIEW_JSON_FIELDS],
        repo_root,
    )?;
    let snapshot = parse_editable_pr_snapshot(&pr_json)?;
    if snapshot.number != args.pr_number {
        return Err(format!(
            "`gh pr view {pr_str}` returned mismatched PR number `#{}`",
            snapshot.number,
        ));
    }
    if snapshot.state != PrState::Open {
        return Err(format!(
            "PR #{} is `{}`, not `OPEN`; refusing to edit closed or merged PR",
            args.pr_number,
            snapshot.state.as_str(),
        ));
    }

    let (effective_title, updated_title) = match new_title {
        Some(title) => (title, true),
        None => (parse_validated_pr_title(&snapshot.title)?, false),
    };
    if rendered_body.is_none() {
        validate_pr_text_hygiene("existing PR body", &snapshot.body)?;
    }

    let (verified_range, pr_url) = verify_edit_range(
        repo_root,
        &args.remote,
        args.pr_number,
        &snapshot.raw_url,
        &snapshot.base_ref_name,
        &snapshot.head_ref_oid,
        runner,
        validate_commits,
    )?;

    if args.mode == PrExecutionMode::Live {
        execute_gh_pr_edit(
            runner,
            repo_root,
            &verified_range,
            args.pr_number,
            &effective_title,
            updated_title,
            rendered_body.as_ref(),
            assignee.as_ref(),
        )?;
    }

    Ok(PrEditOutcome {
        pr_number: snapshot.number,
        pr_url,
        base_branch: snapshot.base_ref_name,
        head_branch: snapshot.head_ref_name,
        is_draft: snapshot.is_draft,
        effective_title,
        updated_title,
        rendered_body,
        added_assignee: assignee,
        mode: args.mode,
        verified_commits: verified_range.commits(),
    })
}

/// Format a human-readable summary of a `cargo xtask pr create` outcome.
#[must_use]
pub(crate) fn format_create_outcome(outcome: &PrCreateOutcome) -> String {
    let mode = if outcome.draft { "draft" } else { "ready" };
    match &outcome.disposition {
        PrCreateDisposition::DryRun => format!(
            "pr create (dry-run): validated {mode} PR for {}\n  base: {}\n  head: {}\n  assignee: {}\n  commits: {} verified via commit-msg --candidate\n  title: {}\n\n{}\n",
            outcome.repo,
            outcome.base_branch,
            outcome.head_branch,
            outcome.assignee,
            outcome.verified_commits,
            outcome.title,
            outcome.body.as_str(),
        ),
        PrCreateDisposition::Opened(pr_url) => format!(
            "pr create: opened {mode} PR {}\n  repo: {}\n  base: {}\n  head: {}\n  assignee: {}\n  commits: {} verified via commit-msg --candidate\n  title: {}\n",
            pr_url.as_str(),
            outcome.repo,
            outcome.base_branch,
            outcome.head_branch,
            outcome.assignee,
            outcome.verified_commits,
            outcome.title,
        ),
    }
}

/// Format a human-readable summary of a `cargo xtask pr edit` outcome.
#[must_use]
pub(crate) fn format_edit_outcome(outcome: &PrEditOutcome) -> String {
    let mode = if outcome.is_draft { "draft" } else { "ready" };
    let header = match outcome.mode {
        PrExecutionMode::DryRun => format!(
            "pr edit (dry-run): validated {mode} PR #{} ({})",
            outcome.pr_number,
            outcome.pr_url.as_str()
        ),
        PrExecutionMode::Live => format!(
            "pr edit: updated {mode} PR #{} ({})",
            outcome.pr_number,
            outcome.pr_url.as_str()
        ),
    };
    let mut out = format!(
        "{header}\n  base: {}\n  head: {}\n  commits: {} verified via commit-msg --candidate\n  title: {}{}\n",
        outcome.base_branch,
        outcome.head_branch,
        outcome.verified_commits,
        outcome.effective_title,
        if outcome.updated_title { " (updated)" } else { " (unchanged)" },
    );
    if let Some(assignee) = &outcome.added_assignee {
        let _ = writeln!(out, "  add-assignee: {assignee}");
    }
    if let Some(body) = &outcome.rendered_body {
        let _ = write!(out, "\n{}\n", body.as_str());
    }
    out
}

#[cfg(test)]
#[path = "../tests/unit/pr.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/pr.rs"]
mod proptests;
