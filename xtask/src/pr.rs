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
    self, CommandRunner, SystemCommandRunner, check_command_output, parse_repo_slug, run_checked,
    verify_pr_url_parts_match_repo,
};

const DEFAULT_BASE: &str = "main";
const DEFAULT_REMOTE: &str = "origin";
const PR_TEMPLATE_REL_PATH: &str = ".github/pull_request_template.md";
const PR_EDIT_VIEW_JSON_FIELDS: &str =
    "number,url,state,isDraft,baseRefName,headRefName,headRefOid,title,body";

const PR_USAGE_HINT: &str = "usage: cargo xtask pr <create|edit|merge> ...";

macro_rules! pr_create_usage_spec {
    () => {
        "pr create --title <TITLE> (--intent <TEXT> | --intent-file <PATH>) (--design <TEXT> | --design-file <PATH>) [--dependencies <TEXT> | --dependencies-file <PATH>] [--acceptance <TEXT> | --acceptance-file <PATH>] [--base <BRANCH>] [--head <BRANCH>] [--remote <REMOTE>] [--assignee <LOGIN>] [--draft] [--dry-run]"
    };
}

macro_rules! pr_edit_usage_spec {
    () => {
        "pr edit <PR> [--title <TITLE>] [(--intent <TEXT> | --intent-file <PATH>) (--design <TEXT> | --design-file <PATH>) [--dependencies <TEXT> | --dependencies-file <PATH>] [--acceptance <TEXT> | --acceptance-file <PATH>]] [--assignee <LOGIN>] [--remote <REMOTE>] [--dry-run]"
    };
}

/// Single-source CLI synopsis for `cargo xtask pr create`.
pub(crate) const CREATE_USAGE_LINE: &str = pr_create_usage_spec!();

/// Single-source CLI synopsis for `cargo xtask pr edit`.
pub(crate) const EDIT_USAGE_LINE: &str = pr_edit_usage_spec!();

const CREATE_USAGE_HINT: &str = concat!("usage: cargo xtask ", pr_create_usage_spec!());
const EDIT_USAGE_HINT: &str = concat!("usage: cargo xtask ", pr_edit_usage_spec!());

// Anchored GitHub pull request URL validator (`https://github.com/<owner>/<repo>/pull/<N>`)
// with explicit bounded owner (`1..=39`) and repository (`1..=100`) quantifiers.
static GITHUB_PR_URL_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(
        r"^https://github\.com/([A-Za-z0-9-]{1,39}/[A-Za-z0-9._-]{1,100})/pull/([1-9][0-9]{0,9})$",
    )
    .expect("GITHUB_PR_URL_RE must compile")
});

// Intentionally unanchored prose scanner for numeric session-leak shorthand
// such as `Choice 1` or `Option 2` on whitespace-collapsed text.
static SESSION_NUMBER_SHORTHAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"(?i)\b(?:choice|option) [0-9]{1,3}\b")
        .expect("SESSION_NUMBER_SHORTHAND_RE must compile")
});

// Intentionally unanchored prose scanner for lettered shorthand such as
// `Choice A`, `choice A`, `Option B`, or `option B` (keyword case-insensitive,
// uppercase letter preserved to avoid false positives on natural English such
// as `an option a caller passes`).
static SESSION_LETTER_SHORTHAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"\b(?:[Cc][Hh][Oo][Ii][Cc][Ee]|[Oo][Pp][Tt][Ii][Oo][Nn]) [A-Z]\b")
        .expect("SESSION_LETTER_SHORTHAND_RE must compile")
});

// Intentionally unanchored prose scanner for ephemeral chat references such as
// `as discussed`, `per our chat`, or `in this session` on whitespace-collapsed text.
static SESSION_PHRASE_SHORTHAND_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(
        r"(?i)\b(?:as discussed|per our (?:discussion|chat|conversation)|in (?:this|our) (?:session|chat|conversation))\b",
    )
    .expect("SESSION_PHRASE_SHORTHAND_RE must compile")
});

// Intentionally unanchored prose scanner for third-person owner references on
// whitespace-collapsed text.
static THIRD_PERSON_OWNER_RE: LazyLock<Regex> = LazyLock::new(|| {
    #[expect(
        clippy::expect_used,
        reason = "compile-time static regex literal verified by unit tests"
    )]
    Regex::new(r"\bDan(?:['\u{2019}]s| Kubb)?\b|(?i)\bthe (?:repo|repository) owner\b")
        .expect("THIRD_PERSON_OWNER_RE must compile")
});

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
    /// Preview only without mutating GitHub.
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

/// Sealed template parser, CommonMark block validator (`pulldown-cmark`),
/// renderer, and final rendered-body witness.
///
/// Keeping [`ParsedPrTemplate`] and [`ValidatedPrBody`] inside a private module
/// ensures no code outside this module can construct either witness without
/// passing CommonMark template parsing, independent per-section CommonMark
/// validation, whole-document canonical heading verification, size bounds, and
/// hygiene checks.
mod pr_template {
    use std::ops::Range;
    use std::sync::LazyLock;

    use pulldown_cmark::{Event, HeadingLevel, Options, Parser, Tag, TagEnd};
    use regex_lite::Regex;

    use crate::domain::{PrBodySections, PrBodyText};

    use super::validate_pr_text_hygiene;

    // Intentionally unanchored HTML scanner detecting raw top-level `<h1>`/`<h2>`
    // tags emitted as live CommonMark HTML (fenced code blocks emit `Event::Text`).
    static RAW_HTML_TOP_HEADING_RE: LazyLock<Regex> = LazyLock::new(|| {
        #[expect(
            clippy::expect_used,
            reason = "compile-time static regex literal verified by unit tests"
        )]
        Regex::new(r"(?i)<h[12](?:[ \t\r\n/>]|$)").expect("RAW_HTML_TOP_HEADING_RE must compile")
    });

    /// Sentinel level-two heading appended during CommonMark parse checks so any
    /// unclosed code fence, list-indented fence, or raw HTML block (`<pre>`,
    /// `<script>`, `<style>`, `<!--`) swallows the sentinel and fails closed.
    const SENTINEL_HEADING: &str = "SYMBIOTE-COMMONMARK-SENTINEL-9F4A2C";

    /// Sealed rendered pull request body guaranteed to be produced from a parsed
    /// `.github/pull_request_template.md`, bounded to GitHub's 65,536-byte body
    /// limit via [`PrBodyText`], with independently balanced CommonMark
    /// sections, exact canonical top-level headings, zero remaining HTML
    /// comments, and zero session-leak shorthand.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct ValidatedPrBody(PrBodyText);

    impl ValidatedPrBody {
        /// Return the validated Markdown body text.
        #[must_use]
        pub(crate) fn as_str(&self) -> &str {
            self.0.as_str()
        }
    }

    /// Sealed, parsed `.github/pull_request_template.md` layout containing the
    /// five literal slices around the four canonical placeholder slots in fixed
    /// order (`Intent`, `Design`, `Dependencies`, `Acceptance`).
    ///
    /// Parsing the template with CommonMark before substituting user section
    /// text ensures user text can never spoof missing template headings or
    /// comments.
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

    fn classify_template_comment(
        last_h2_heading: Option<&str>,
        comment_body: &str,
    ) -> Option<TemplateSlot> {
        let has_dependencies_heading =
            comment_body.lines().any(|line| line.trim() == "## Dependencies");
        let has_acceptance_heading =
            comment_body.lines().any(|line| line.trim() == "## Acceptance");
        match (has_dependencies_heading, has_acceptance_heading) {
            (true, true) => None,
            (true, false) => Some(TemplateSlot::Dependencies),
            (false, true) => Some(TemplateSlot::Acceptance),
            (false, false) => match last_h2_heading {
                Some("Intent") => Some(TemplateSlot::Intent),
                Some("Design") => Some(TemplateSlot::Design),
                _ => None,
            },
        }
    }

    fn is_container_tag_start(tag: &Tag<'_>) -> bool {
        matches!(tag, Tag::BlockQuote(_) | Tag::List(_) | Tag::Item)
    }

    fn is_container_tag_end(tag: TagEnd) -> bool {
        matches!(tag, TagEnd::BlockQuote(_) | TagEnd::List(_) | TagEnd::Item)
    }

    fn reject_raw_html_top_heading(label: &str, html: &str) -> Result<(), String> {
        if RAW_HTML_TOP_HEADING_RE.is_match(html) {
            return Err(format!(
                "invalid `{label}`: raw HTML `<h1>`/`<h2>` headings are reserved for template sections"
            ));
        }
        Ok(())
    }

    fn parse_standalone_comment_body(raw_html: &str) -> Result<&str, String> {
        let trimmed = raw_html.trim();
        let Some(after_open) = trimmed.strip_prefix("<!--") else {
            return Err("malformed PR template: unexpected raw HTML block".to_owned());
        };
        let Some(inner) = after_open.strip_suffix("-->") else {
            return Err("malformed PR template: unclosed HTML comment `<!--`".to_owned());
        };
        if inner.contains("<!--") {
            return Err("malformed PR template: nested `<!--` inside HTML comment".to_owned());
        }
        if inner.contains("-->") {
            return Err(
                "malformed PR template: unexpected closing `-->` inside HTML comment".to_owned()
            );
        }
        Ok(inner)
    }

    fn validate_user_section_markdown(label: &str, text: &str) -> Result<(), String> {
        let with_sentinel = format!("{text}\n\n## {SENTINEL_HEADING}\n");
        let text_len = text.len();
        let mut in_sentinel = false;
        let mut sentinel_buf = String::new();

        for (event, range) in Parser::new_ext(&with_sentinel, Options::empty()).into_offset_iter() {
            match event {
                Event::Start(Tag::Heading {
                    level: HeadingLevel::H1 | HeadingLevel::H2, ..
                }) => {
                    if range.start >= text_len {
                        in_sentinel = true;
                    } else {
                        return Err(format!(
                            "invalid `{label}` section: top-level `#` or `##` headings are reserved for template sections (use `###` for subsections)"
                        ));
                    }
                }
                Event::Html(html) | Event::InlineHtml(html) => {
                    reject_raw_html_top_heading(label, &html)?;
                }
                Event::Text(chunk) if in_sentinel => sentinel_buf.push_str(&chunk),
                Event::End(TagEnd::Heading(HeadingLevel::H2)) => {
                    in_sentinel = false;
                }
                _ => {}
            }
        }

        if sentinel_buf.trim() != SENTINEL_HEADING {
            return Err(format!(
                "invalid `{label}` section: unclosed Markdown code fence or raw HTML block swallows subsequent template sections"
            ));
        }
        Ok(())
    }

    fn collect_root_top_headings(
        label: &str,
        markdown: &str,
    ) -> Result<Vec<(HeadingLevel, String)>, String> {
        let mut observed: Vec<(HeadingLevel, String)> = Vec::new();
        let mut container_depth = 0usize;
        let mut in_top_heading = false;
        let mut heading_buf = String::new();
        for event in Parser::new_ext(markdown, Options::empty()) {
            match event {
                Event::Start(tag) if is_container_tag_start(&tag) => container_depth += 1,
                Event::End(tag) if is_container_tag_end(tag) => {
                    container_depth = container_depth.saturating_sub(1);
                }
                Event::Html(html) | Event::InlineHtml(html) => {
                    reject_raw_html_top_heading(label, &html)?;
                }
                Event::Start(Tag::Heading {
                    level: HeadingLevel::H1 | HeadingLevel::H2, ..
                }) => {
                    if container_depth != 0 {
                        return Err(format!(
                            "invalid `{label}`: top-level `#`/`##` headings must appear at document root"
                        ));
                    }
                    in_top_heading = true;
                    heading_buf.clear();
                }
                Event::Text(chunk) | Event::Code(chunk) if in_top_heading => {
                    heading_buf.push_str(&chunk);
                }
                Event::End(TagEnd::Heading(level @ (HeadingLevel::H1 | HeadingLevel::H2))) => {
                    in_top_heading = false;
                    observed.push((level, heading_buf.trim().to_owned()));
                }
                _ => {}
            }
        }
        Ok(observed)
    }

    fn verify_rendered_headings(rendered: &str, sections: &PrBodySections) -> Result<(), String> {
        let mut expected: Vec<(HeadingLevel, &str)> =
            vec![(HeadingLevel::H2, "Intent"), (HeadingLevel::H2, "Design")];
        if sections.dependencies().is_some() {
            expected.push((HeadingLevel::H2, "Dependencies"));
        }
        if sections.acceptance().is_some() {
            expected.push((HeadingLevel::H2, "Acceptance"));
        }

        let observed = collect_root_top_headings("PR body", rendered)?;
        let observed_pairs: Vec<(HeadingLevel, &str)> =
            observed.iter().map(|(lvl, text)| (*lvl, text.as_str())).collect();
        if observed_pairs != expected {
            let observed_names: Vec<&str> = observed_pairs.iter().map(|(_, s)| *s).collect();
            let expected_names: Vec<&str> = expected.iter().map(|(_, s)| *s).collect();
            return Err(format!(
                "rendered PR body top-level headings `{}` do not match expected canonical headings `{}`",
                observed_names.join(", "),
                expected_names.join(", "),
            ));
        }
        Ok(())
    }

    /// Validate a retained PR body during title-only or assignee-only `pr edit`
    /// so it satisfies hygiene checks and canonical document-root template
    /// headings (`## Intent`, `## Design`, and optional `## Dependencies` /
    /// `## Acceptance` in canonical order).
    pub(crate) fn verify_retained_pr_body(body: &str) -> Result<(), String> {
        validate_pr_text_hygiene("existing PR body", body)?;
        let observed = collect_root_top_headings("existing PR body", body)?;
        let pairs: Vec<(HeadingLevel, &str)> =
            observed.iter().map(|(lvl, text)| (*lvl, text.as_str())).collect();
        let valid = matches!(
            pairs.as_slice(),
            [(HeadingLevel::H2, "Intent"), (HeadingLevel::H2, "Design")]
                | [
                    (HeadingLevel::H2, "Intent"),
                    (HeadingLevel::H2, "Design"),
                    (HeadingLevel::H2, "Dependencies" | "Acceptance"),
                ]
                | [
                    (HeadingLevel::H2, "Intent"),
                    (HeadingLevel::H2, "Design"),
                    (HeadingLevel::H2, "Dependencies"),
                    (HeadingLevel::H2, "Acceptance"),
                ]
        );
        if !valid {
            let names: Vec<&str> = pairs.iter().map(|(_, s)| *s).collect();
            return Err(format!(
                "existing PR body top-level headings `{}` do not match canonical template headings (`Intent`, `Design`, optional `Dependencies`, optional `Acceptance`). Pass `--intent` and `--design` to re-render the body",
                names.join(", "),
            ));
        }
        Ok(())
    }

    fn push_trimmed_segment(parts: &mut Vec<String>, segment: &str) {
        let trimmed = segment.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
    }

    fn extract_template_placeholders(
        normalized: &str,
    ) -> Result<Vec<(Range<usize>, TemplateSlot)>, String> {
        let norm_len = normalized.len();
        let with_sentinel = format!("{normalized}\n\n## {SENTINEL_HEADING}\n");

        let mut placeholders: Vec<(Range<usize>, TemplateSlot)> = Vec::with_capacity(4);
        let mut container_depth = 0usize;
        let mut in_code_block = false;
        let mut in_h2 = false;
        let mut h2_is_sentinel = false;
        let mut h2_buf = String::new();
        let mut last_h2: Option<String> = None;
        let mut sentinel_text = String::new();
        let mut non_code_text = String::new();

        for (event, range) in Parser::new_ext(&with_sentinel, Options::empty()).into_offset_iter() {
            match event {
                Event::Start(tag) if is_container_tag_start(&tag) => container_depth += 1,
                Event::End(tag) if is_container_tag_end(tag) => {
                    container_depth = container_depth.saturating_sub(1);
                }
                Event::Start(Tag::CodeBlock(_)) => in_code_block = true,
                Event::End(TagEnd::CodeBlock) => in_code_block = false,
                Event::Start(Tag::Heading { level: HeadingLevel::H2, .. })
                    if container_depth == 0 =>
                {
                    in_h2 = true;
                    h2_is_sentinel = range.start >= norm_len;
                    h2_buf.clear();
                }
                Event::End(TagEnd::Heading(HeadingLevel::H2)) if in_h2 => {
                    in_h2 = false;
                    let heading_text = h2_buf.trim().to_owned();
                    if h2_is_sentinel {
                        sentinel_text = heading_text;
                    } else {
                        last_h2 = Some(heading_text);
                    }
                }
                Event::Start(Tag::HtmlBlock) => {
                    if container_depth != 0 {
                        return Err(
                            "malformed PR template: HTML comment placeholder must appear at document root"
                                .to_owned(),
                        );
                    }
                    let block_range = range.start..range.end.min(norm_len);
                    let raw_html = &normalized[block_range.clone()];
                    let comment_body = parse_standalone_comment_body(raw_html)?;
                    let slot = classify_template_comment(last_h2.as_deref(), comment_body)
                        .ok_or_else(|| {
                            "malformed PR template: unrecognized HTML comment placeholder"
                                .to_owned()
                        })?;
                    placeholders.push((block_range, slot));
                }
                Event::InlineHtml(_) => {
                    return Err(
                        "malformed PR template: HTML comment must appear as a standalone block"
                            .to_owned(),
                    );
                }
                Event::Text(chunk) | Event::Code(chunk) => {
                    if in_h2 {
                        h2_buf.push_str(&chunk);
                    }
                    if !in_code_block {
                        non_code_text.push_str(&chunk);
                    }
                }
                _ => {}
            }
        }

        if non_code_text.contains("<!--") || non_code_text.contains("-->") {
            return Err(
                "malformed PR template: unexpected HTML comment delimiter outside standalone comment block"
                    .to_owned(),
            );
        }

        if sentinel_text != SENTINEL_HEADING {
            return Err(
                "malformed PR template: unclosed fenced code block or raw HTML block".to_owned()
            );
        }
        Ok(placeholders)
    }

    impl ParsedPrTemplate {
        /// Parse a raw `.github/pull_request_template.md` string into a verified
        /// four-slot layout using `pulldown-cmark`, ignoring fenced/indented
        /// code blocks and failing closed on inline HTML comments, unclosed
        /// fences or HTML blocks, or missing, duplicate, out-of-order, nested,
        /// unclosed, or unrecognized HTML comments.
        pub(crate) fn parse(template: &str) -> Result<Self, String> {
            let normalized = template.replace("\r\n", "\n");
            let placeholders = extract_template_placeholders(&normalized)?;
            let slots: Vec<TemplateSlot> = placeholders.iter().map(|(_, slot)| *slot).collect();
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

            let r0 = &placeholders[0].0;
            let r1 = &placeholders[1].0;
            let r2 = &placeholders[2].0;
            let r3 = &placeholders[3].0;
            Ok(Self {
                before_intent: normalized[..r0.start].to_owned(),
                between_intent_and_design: normalized[r0.end..r1.start].to_owned(),
                between_design_and_dependencies: normalized[r1.end..r2.start].to_owned(),
                between_dependencies_and_acceptance: normalized[r2.end..r3.start].to_owned(),
                after_acceptance: normalized[r3.end..].to_owned(),
            })
        }

        /// Validate each user section independently with `pulldown-cmark`,
        /// render validated [`PrBodySections`] verbatim into this parsed
        /// template layout (omitting unused optional sections), bound total
        /// length via [`PrBodyText`], verify whole-document CommonMark
        /// canonical headings, and enforce text hygiene.
        pub(crate) fn render(&self, sections: &PrBodySections) -> Result<ValidatedPrBody, String> {
            validate_user_section_markdown("Intent", sections.intent().as_str())?;
            validate_user_section_markdown("Design", sections.design().as_str())?;
            if let Some(deps) = sections.dependencies() {
                validate_user_section_markdown("Dependencies", deps.as_str())?;
            }
            if let Some(acc) = sections.acceptance() {
                validate_user_section_markdown("Acceptance", acc.as_str())?;
            }

            let mut parts: Vec<String> = Vec::with_capacity(9);
            push_trimmed_segment(&mut parts, &self.before_intent);
            parts.push(sections.intent().as_str().to_owned());
            push_trimmed_segment(&mut parts, &self.between_intent_and_design);
            parts.push(sections.design().as_str().to_owned());
            push_trimmed_segment(&mut parts, &self.between_design_and_dependencies);
            if let Some(deps) = sections.dependencies() {
                parts.push(format!("## Dependencies\n\n{}", deps.as_str()));
            }
            push_trimmed_segment(&mut parts, &self.between_dependencies_and_acceptance);
            if let Some(acc) = sections.acceptance() {
                parts.push(format!("## Acceptance\n\n{}", acc.as_str()));
            }
            push_trimmed_segment(&mut parts, &self.after_acceptance);

            let final_body = parts.join("\n\n");
            let bounded = PrBodyText::try_new(final_body)
                .map_err(|err| format!("rendered PR body exceeds repository limits: {err}"))?;
            verify_rendered_headings(bounded.as_str(), sections)?;
            validate_pr_text_hygiene("PR body", bounded.as_str())?;
            Ok(ValidatedPrBody(bounded))
        }
    }
}

pub(crate) use pr_template::{ParsedPrTemplate, ValidatedPrBody, verify_retained_pr_body};

/// Sealed witnesses proving that a PR's target repository, branches or PR
/// number, fetched remote base/head SHAs, and non-empty `commit-msg --candidate`
/// range have all been verified before mutating GitHub.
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

    /// Verified GitHub repository + validated local remote URL binding.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct VerifiedRepoRemote {
        repo: RepoSlug,
        remote_url: String,
    }

    impl VerifiedRepoRemote {
        #[must_use]
        pub(crate) const fn repo(&self) -> &RepoSlug {
            &self.repo
        }
    }

    #[derive(Debug, serde::Deserialize)]
    struct RawGhRepoView {
        #[serde(rename = "nameWithOwner")]
        name_with_owner: String,
        url: String,
    }

    pub(crate) fn verify_repo_and_remote(
        repo_root: &Path,
        remote: &GitRemoteName,
        runner: &mut dyn CommandRunner,
    ) -> Result<VerifiedRepoRemote, String> {
        let raw_json =
            run_checked(runner, "gh", &["repo", "view", "--json", "nameWithOwner,url"], repo_root)?;
        let viewed: RawGhRepoView = serde_json::from_str(&raw_json)
            .map_err(|err| format!("failed to parse `gh repo view` JSON: {err}"))?;
        let repo = parse_repo_slug(&viewed.name_with_owner)?;
        let expected_url = format!("https://github.com/{repo}");
        let actual_url = viewed.url.trim().trim_end_matches('/');
        if !actual_url.eq_ignore_ascii_case(&expected_url) {
            return Err(format!(
                "`gh repo view` resolved to `{actual_url}`, expected canonical GitHub repository `{expected_url}`"
            ));
        }
        let remote_url = verify_remote_matches_gh_repo(runner, repo_root, remote, repo.as_str())?;
        Ok(VerifiedRepoRemote { repo, remote_url })
    }

    /// Sealed witness owning every verified target coordinate for `gh pr create`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct VerifiedCreateRange {
        repo: RepoSlug,
        base_branch: GitBranchName,
        head_branch: RepoBranchName,
        commits: NonZeroUsize,
    }

    impl VerifiedCreateRange {
        #[must_use]
        pub(crate) const fn repo(&self) -> &RepoSlug {
            &self.repo
        }

        #[must_use]
        pub(crate) const fn base_branch(&self) -> &GitBranchName {
            &self.base_branch
        }

        #[must_use]
        pub(crate) const fn head_branch(&self) -> &RepoBranchName {
            &self.head_branch
        }

        #[must_use]
        pub(crate) const fn commits(&self) -> NonZeroUsize {
            self.commits
        }
    }

    /// Sealed witness owning every verified target coordinate for `gh pr edit`.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(crate) struct VerifiedEditRange {
        repo: RepoSlug,
        pr_number: PullRequestNumber,
        pr_url: GitHubPrUrl,
        commits: NonZeroUsize,
    }

    impl VerifiedEditRange {
        #[must_use]
        pub(crate) const fn repo(&self) -> &RepoSlug {
            &self.repo
        }

        #[must_use]
        pub(crate) const fn pr_number(&self) -> PullRequestNumber {
            self.pr_number
        }

        #[must_use]
        pub(crate) const fn pr_url(&self) -> &GitHubPrUrl {
            &self.pr_url
        }

        #[must_use]
        pub(crate) const fn commits(&self) -> NonZeroUsize {
            self.commits
        }
    }

    pub(crate) fn verify_create_range(
        repo_root: &Path,
        remote: &GitRemoteName,
        base_branch: GitBranchName,
        head_branch: RepoBranchName,
        runner: &mut dyn CommandRunner,
        validate_commits: CommitRangeValidator<'_>,
    ) -> Result<VerifiedCreateRange, String> {
        let verified_repo = verify_repo_and_remote(repo_root, remote, runner)?;

        let base_refspec = format!("refs/heads/{base_branch}");
        let base_sha = fetch_verified_ref_sha(
            runner,
            repo_root,
            &verified_repo.remote_url,
            &base_refspec,
            &format!("{remote}/{base_branch}"),
        )?;

        let head_str = head_branch.to_string();
        let remote_head_refspec = format!("refs/heads/{head_str}");
        let remote_head_sha = fetch_verified_ref_sha(
            runner,
            repo_root,
            &verified_repo.remote_url,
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
                "local branch `{head_str}` ({local_head_sha}) does not match `{remote}/{head_str}` ({remote_head_sha}). Push your branch before running `cargo xtask pr create`"
            ));
        }

        let commits = validate_commits(repo_root, &base_sha, &remote_head_sha)?;
        Ok(VerifiedCreateRange { repo: verified_repo.repo, base_branch, head_branch, commits })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "verifies repository binding, PR URL match, fetched remote base and PR head SHAs, and candidate commit range"
    )]
    pub(crate) fn verify_edit_range(
        repo_root: &Path,
        remote: &GitRemoteName,
        verified_repo: VerifiedRepoRemote,
        pr_number: PullRequestNumber,
        raw_pr_url: &str,
        base_branch: &GitBranchName,
        expected_head_sha: &FullGitSha,
        runner: &mut dyn CommandRunner,
        validate_commits: CommitRangeValidator<'_>,
    ) -> Result<VerifiedEditRange, String> {
        let pr_url = GitHubPrUrl::parse_for_repo(raw_pr_url, &verified_repo.repo)?;
        if pr_url.pr_number() != pr_number {
            return Err(format!(
                "PR #{pr_number} URL `{}` points to PR #{}",
                pr_url.as_str(),
                pr_url.pr_number()
            ));
        }

        let base_refspec = format!("refs/heads/{base_branch}");
        let base_sha = fetch_verified_ref_sha(
            runner,
            repo_root,
            &verified_repo.remote_url,
            &base_refspec,
            &format!("{remote}/{base_branch}"),
        )?;

        let pr_refspec = format!("refs/pull/{pr_number}/head");
        let fetched_head_sha = fetch_verified_ref_sha(
            runner,
            repo_root,
            &verified_repo.remote_url,
            &pr_refspec,
            &pr_refspec,
        )?;
        if &fetched_head_sha != expected_head_sha {
            return Err(format!(
                "PR #{pr_number} head moved during verification: GitHub reported `{expected_head_sha}`, but `{pr_refspec}` resolved to `{fetched_head_sha}`"
            ));
        }

        let commits = validate_commits(repo_root, &base_sha, &fetched_head_sha)?;
        Ok(VerifiedEditRange { repo: verified_repo.repo, pr_number, pr_url, commits })
    }
}

use verified_range::{
    VerifiedCreateRange, VerifiedEditRange, verify_create_range, verify_edit_range,
    verify_repo_and_remote,
};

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

fn collapse_whitespace_for_hygiene(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut in_ws = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !in_ws {
                out.push(' ');
                in_ws = true;
            }
        } else {
            out.push(ch);
            in_ws = false;
        }
    }
    out
}

fn extract_visible_markdown_prose(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for event in pulldown_cmark::Parser::new_ext(text, pulldown_cmark::Options::empty()) {
        match event {
            pulldown_cmark::Event::Text(chunk) | pulldown_cmark::Event::Code(chunk) => {
                out.push_str(&chunk);
            }
            pulldown_cmark::Event::SoftBreak | pulldown_cmark::Event::HardBreak => {
                out.push(' ');
            }
            pulldown_cmark::Event::End(
                pulldown_cmark::TagEnd::Paragraph
                | pulldown_cmark::TagEnd::Heading(_)
                | pulldown_cmark::TagEnd::BlockQuote(_)
                | pulldown_cmark::TagEnd::CodeBlock
                | pulldown_cmark::TagEnd::List(_)
                | pulldown_cmark::TagEnd::Item
                | pulldown_cmark::TagEnd::HtmlBlock,
            ) => {
                out.push('\n');
            }
            _ => {}
        }
    }
    out
}

fn find_hygiene_in_collapsed(collapsed: &str) -> Option<(PrHygieneViolationKind, String)> {
    if let Some(found) = SESSION_NUMBER_SHORTHAND_RE.find(collapsed) {
        return Some((PrHygieneViolationKind::SessionShorthand, found.as_str().to_owned()));
    }
    if let Some(found) = SESSION_LETTER_SHORTHAND_RE.find(collapsed) {
        return Some((PrHygieneViolationKind::SessionShorthand, found.as_str().to_owned()));
    }
    if let Some(found) = SESSION_PHRASE_SHORTHAND_RE.find(collapsed) {
        return Some((PrHygieneViolationKind::SessionShorthand, found.as_str().to_owned()));
    }
    if let Some(found) = THIRD_PERSON_OWNER_RE.find(collapsed) {
        return Some((PrHygieneViolationKind::ThirdPersonOwner, found.as_str().to_owned()));
    }
    None
}

/// Scan `text` for any forbidden PR hygiene violation (remaining HTML comment
/// opener `<!--`, session-leak shorthand, or third-person owner references)
/// across both raw Markdown source and visible CommonMark prose extracted via
/// `pulldown-cmark`.
///
/// Collapses contiguous Unicode whitespace runs to single ASCII spaces before
/// matching so wrapped lines (`as\ndiscussed`), wide spacing
/// (`Choice         1`), and formatted spans (`Choice **1**`, `**Option** B`,
/// `as *discussed*`) cannot evade detection. Bare `-->` is permitted in
/// rendered bodies so Mermaid diagrams (`A --> B`) are not rejected.
#[must_use]
pub(crate) fn find_pr_hygiene_violation(text: &str) -> Option<(PrHygieneViolationKind, String)> {
    if text.contains("<!--") {
        return Some((PrHygieneViolationKind::HtmlComment, "<!--".to_owned()));
    }
    if let Some(found) = find_hygiene_in_collapsed(&collapse_whitespace_for_hygiene(text)) {
        return Some(found);
    }
    find_hygiene_in_collapsed(&collapse_whitespace_for_hygiene(&extract_visible_markdown_prose(
        text,
    )))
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
    validate_pr_text_hygiene("PR title", &title.summary().to_string())?;
    Ok(title)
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
enum PrSectionFlag {
    Intent,
    IntentFile,
    Design,
    DesignFile,
    Dependencies,
    DependenciesFile,
    Acceptance,
    AcceptanceFile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrMetaFlag {
    Title,
    Base,
    Head,
    Remote,
    Assignee,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrFlagKind {
    Switch(PrSwitchFlag),
    Section(PrSectionFlag),
    Meta(PrMetaFlag),
}

const fn classify_pr_flag(flag: PrCliFlag) -> PrFlagKind {
    match flag {
        PrCliFlag::Draft => PrFlagKind::Switch(PrSwitchFlag::Draft),
        PrCliFlag::DryRun => PrFlagKind::Switch(PrSwitchFlag::DryRun),
        PrCliFlag::Intent => PrFlagKind::Section(PrSectionFlag::Intent),
        PrCliFlag::IntentFile => PrFlagKind::Section(PrSectionFlag::IntentFile),
        PrCliFlag::Design => PrFlagKind::Section(PrSectionFlag::Design),
        PrCliFlag::DesignFile => PrFlagKind::Section(PrSectionFlag::DesignFile),
        PrCliFlag::Dependencies => PrFlagKind::Section(PrSectionFlag::Dependencies),
        PrCliFlag::DependenciesFile => PrFlagKind::Section(PrSectionFlag::DependenciesFile),
        PrCliFlag::Acceptance => PrFlagKind::Section(PrSectionFlag::Acceptance),
        PrCliFlag::AcceptanceFile => PrFlagKind::Section(PrSectionFlag::AcceptanceFile),
        PrCliFlag::Title => PrFlagKind::Meta(PrMetaFlag::Title),
        PrCliFlag::Base => PrFlagKind::Meta(PrMetaFlag::Base),
        PrCliFlag::Head => PrFlagKind::Meta(PrMetaFlag::Head),
        PrCliFlag::Remote => PrFlagKind::Meta(PrMetaFlag::Remote),
        PrCliFlag::Assignee => PrFlagKind::Meta(PrMetaFlag::Assignee),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrCliToken<'a> {
    Switch(PrSwitchFlag),
    Section(PrSectionFlag, &'a str),
    Meta(PrMetaFlag, PrCliFlag, &'a str),
    Positional(&'a str),
}

fn is_recognized_flag_token(token: &str) -> bool {
    PrCliFlag::parse(token).is_ok()
        || token.split_once('=').is_some_and(|(flag, _)| PrCliFlag::parse(flag).is_ok())
}

fn take_flag_value<'a>(raw: &str, remaining: &'a [String], usage: &str) -> Result<&'a str, String> {
    let value = remaining
        .get(1)
        .map(String::as_str)
        .ok_or_else(|| format!("`{raw}` requires a value ({usage})"))?;
    if is_recognized_flag_token(value) || value.starts_with("--") {
        return Err(format!(
            "`{raw}` requires a value before option-like token `{value}`. Use `{raw}=<VALUE>` for literal text starting with `--` ({usage})"
        ));
    }
    Ok(value)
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
                PrFlagKind::Section(section_flag) => {
                    let value = take_flag_value(raw, remaining, usage)?;
                    tokens.push(PrCliToken::Section(section_flag, value));
                    remaining = &remaining[2..];
                }
                PrFlagKind::Meta(meta_flag) => {
                    let value = take_flag_value(raw, remaining, usage)?;
                    tokens.push(PrCliToken::Meta(meta_flag, flag, value));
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
                PrFlagKind::Section(section_flag) => {
                    tokens.push(PrCliToken::Section(section_flag, value));
                    remaining = &remaining[1..];
                }
                PrFlagKind::Meta(meta_flag) => {
                    tokens.push(PrCliToken::Meta(meta_flag, flag, value));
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
    flag: PrSectionFlag,
    value: &str,
    sections: &mut SectionFlags,
    usage: &str,
) -> Result<(), String> {
    let (slot, name, input) = match flag {
        PrSectionFlag::Intent => {
            (&mut sections.intent, "intent", SectionInput::Inline(value.to_owned()))
        }
        PrSectionFlag::IntentFile => {
            (&mut sections.intent, "intent", SectionInput::File(PathBuf::from(value)))
        }
        PrSectionFlag::Design => {
            (&mut sections.design, "design", SectionInput::Inline(value.to_owned()))
        }
        PrSectionFlag::DesignFile => {
            (&mut sections.design, "design", SectionInput::File(PathBuf::from(value)))
        }
        PrSectionFlag::Dependencies => {
            (&mut sections.dependencies, "dependencies", SectionInput::Inline(value.to_owned()))
        }
        PrSectionFlag::DependenciesFile => {
            (&mut sections.dependencies, "dependencies", SectionInput::File(PathBuf::from(value)))
        }
        PrSectionFlag::Acceptance => {
            (&mut sections.acceptance, "acceptance", SectionInput::Inline(value.to_owned()))
        }
        PrSectionFlag::AcceptanceFile => {
            (&mut sections.acceptance, "acceptance", SectionInput::File(PathBuf::from(value)))
        }
    };
    set_section_input(slot, name, input, usage)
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
            PrCliToken::Section(section_flag, val) => {
                apply_section_flag(section_flag, val, &mut sections, CREATE_USAGE_HINT)?;
            }
            PrCliToken::Meta(meta_flag, flag, val) => match meta_flag {
                PrMetaFlag::Title => {
                    ensure_flag_absent(title.is_some(), flag, CREATE_USAGE_HINT)?;
                    title = Some(parse_validated_pr_title(val)?);
                }
                PrMetaFlag::Base => {
                    ensure_flag_absent(raw_base.is_some(), flag, CREATE_USAGE_HINT)?;
                    raw_base = Some(val);
                }
                PrMetaFlag::Head => {
                    ensure_flag_absent(head.is_some(), flag, CREATE_USAGE_HINT)?;
                    head = Some(RepoBranchName::parse(val)?);
                }
                PrMetaFlag::Remote => {
                    ensure_flag_absent(raw_remote.is_some(), flag, CREATE_USAGE_HINT)?;
                    raw_remote = Some(val);
                }
                PrMetaFlag::Assignee => {
                    ensure_flag_absent(assignee.is_some(), flag, CREATE_USAGE_HINT)?;
                    assignee = Some(PrAssignee::parse(val)?);
                }
            },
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
            PrCliToken::Section(section_flag, val) => {
                apply_section_flag(section_flag, val, &mut sections, EDIT_USAGE_HINT)?;
            }
            PrCliToken::Meta(meta_flag, flag, val) => match meta_flag {
                PrMetaFlag::Title => {
                    ensure_flag_absent(title.is_some(), flag, EDIT_USAGE_HINT)?;
                    title = Some(parse_validated_pr_title(val)?);
                }
                PrMetaFlag::Assignee => {
                    ensure_flag_absent(assignee.is_some(), flag, EDIT_USAGE_HINT)?;
                    assignee = Some(PrAssignee::parse(val)?);
                }
                PrMetaFlag::Remote => {
                    ensure_flag_absent(raw_remote.is_some(), flag, EDIT_USAGE_HINT)?;
                    raw_remote = Some(val);
                }
                PrMetaFlag::Base | PrMetaFlag::Head => {
                    return Err(format!(
                        "`{}` is not supported by `pr edit` ({EDIT_USAGE_HINT})",
                        flag.as_str()
                    ));
                }
            },
            PrCliToken::Positional(arg) => {
                if pr_number.is_some() {
                    return Err(format!(
                        "unexpected extra argument `{arg}`: specify only one `<PR>` number ({EDIT_USAGE_HINT})"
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
    let branch = raw.strip_suffix("\r\n").or_else(|| raw.strip_suffix('\n')).unwrap_or(&raw);
    if branch.is_empty() || branch == "HEAD" {
        return Err(
            "detached HEAD has no branch name. Check out a named `<owner>/<verb>/<slug>` branch or pass `--head <BRANCH>`"
                .to_owned(),
        );
    }
    RepoBranchName::parse(branch)
}

fn execute_gh_pr_create(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    verified_range: &VerifiedCreateRange,
    title: &PrTitle,
    body: &ValidatedPrBody,
    assignee: &PrAssignee,
    draft: bool,
) -> Result<GitHubPrUrl, String> {
    let repo_arg = verified_range.repo().github_host_qualified();
    let head_str = verified_range.head_branch().to_string();
    let title_str = title.to_string();
    let mut gh_args = vec![
        "pr",
        "create",
        "--repo",
        &repo_arg,
        "--base",
        verified_range.base_branch().as_str(),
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
    let output = runner.run("gh", &gh_args, repo_root).map_err(|err| {
        format!(
            "`gh pr create` failed after launch ({err}). A pull request may already exist on GitHub, so inspect open pull requests before retrying"
        )
    })?;
    let stdout_trimmed = output.stdout.trim().to_owned();
    let raw_url = check_command_output("gh", &gh_args, output).map_err(|err| {
        if stdout_trimmed.is_empty() {
            format!(
                "{err}. A pull request may already exist on GitHub, so inspect open pull requests before retrying"
            )
        } else {
            format!(
                "{err} (stdout: `{stdout_trimmed}`). A pull request may already exist on GitHub, so inspect open pull requests before retrying"
            )
        }
    })?;
    GitHubPrUrl::parse_for_repo(&raw_url, verified_range.repo()).map_err(|err| {
        format!(
            "`gh pr create` exited 0 but returned an unexpected URL ({err}). A pull request may already exist on GitHub, so inspect open pull requests before retrying"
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
        args.base,
        head_branch,
        runner,
        validate_commits,
    )?;

    let disposition = match args.mode {
        PrExecutionMode::DryRun => PrCreateDisposition::DryRun,
        PrExecutionMode::Live => PrCreateDisposition::Opened(execute_gh_pr_create(
            runner,
            repo_root,
            &verified_range,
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
        base_branch: verified_range.base_branch().clone(),
        head_branch: verified_range.head_branch().clone(),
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

fn execute_gh_pr_edit(
    runner: &mut dyn CommandRunner,
    repo_root: &Path,
    verified_range: &VerifiedEditRange,
    effective_title: &PrTitle,
    updated_title: bool,
    rendered_body: Option<&ValidatedPrBody>,
    assignee: Option<&PrAssignee>,
) -> Result<(), String> {
    let pr_str = verified_range.pr_number().to_string();
    let repo_arg = verified_range.repo().github_host_qualified();
    let title_str = effective_title.to_string();
    let mut gh_args = vec!["pr", "edit", &pr_str, "--repo", &repo_arg];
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

    let verified_repo = verify_repo_and_remote(repo_root, &args.remote, runner)?;
    let repo_arg = verified_repo.repo().github_host_qualified();
    let pr_str = args.pr_number.to_string();
    let pr_json = run_checked(
        runner,
        "gh",
        &["pr", "view", &pr_str, "--repo", &repo_arg, "--json", PR_EDIT_VIEW_JSON_FIELDS],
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
            "PR #{} is `{}`, not `OPEN`: refusing to edit closed or merged PR",
            args.pr_number,
            snapshot.state.as_str(),
        ));
    }

    let (effective_title, updated_title) = match new_title {
        Some(title) => (title, true),
        None => (parse_validated_pr_title(&snapshot.title)?, false),
    };
    if rendered_body.is_none() {
        verify_retained_pr_body(&snapshot.body)?;
    }

    let verified_range = verify_edit_range(
        repo_root,
        &args.remote,
        verified_repo,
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
            &effective_title,
            updated_title,
            rendered_body.as_ref(),
            assignee.as_ref(),
        )?;
    }

    Ok(PrEditOutcome {
        pr_number: verified_range.pr_number(),
        pr_url: verified_range.pr_url().clone(),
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
