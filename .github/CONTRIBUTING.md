# Contributing

## Writing Style

Apply these rules across pull request titles, pull request descriptions, commit
messages, and review comments:

- **Tell one linear story:** Write top to bottom for human reading
    comprehension first and agents second. Move in order from the situation
    before, to what changes, to the key trade-offs and limits.
- **Stay self-contained:** Never leak ephemeral session context. Avoid
    shorthand such as `Choice 1`, `Option B`, or "as discussed", third-person
    references to the repository owner, and references to unpushed draft
    prototypes. Write from the perspective of the publishing account and
    attribute evidence accurately.
- **Keep a single source of truth:** Do not copy raw `plan.yaml` evidence
    dumps, `cargo xtask` gate checklists, or commit lists already tracked in
    `plan.yaml`, the GitHub Commits tab, or the GitHub Checks tab. Include
    concise context, specific numbers, test names, or introducing commit SHAs
    when they directly help a human understand the change.
- **Prefer direct prose:** Use concise, clear sentences without `What`, `Why`,
    or `How` boilerplate labels.

## Pull Requests

Keep every pull request brief, reviewable, and specific to the branch.

- **Title:** Use conventional commit syntax (`type(scope): imperative summary`),
    starting the summary with a recognized lowercase imperative verb from the
    closed `PrTitleVerb` vocabulary (`add`, `align`, `allow`, `audit`, `bind`,
    `change`, `clarify`, `codify`, `disable`, `document`, `downgrade`, `enable`,
    `enforce`, `extract`, `fix`, `harden`, `inline`, `merge`, `migrate`, `move`,
    `pin`, `prevent`, `refactor`, `remove`, `rename`, `replace`, `simplify`,
    `split`, `tighten`, `update`, `upgrade`, `verify`) and omitting any trailing
    period.
- **Description:** Follow
    [`.github/pull_request_template.md`](pull_request_template.md), which
    structures every pull request with `## Intent` and `## Design`, plus
    optional `## Dependencies` and `## Acceptance` sections omitted when
    unused. Replace or remove every HTML comment reminder (`<!-- ... -->`)
    before publishing, and keep paragraphs unwrapped so GitHub does not render
    ragged line breaks.
- **CLI enforcement:** Use `cargo xtask pr create` and `cargo xtask pr edit`
    (with `--dry-run` to preview rendered output) to populate the template,
    default `--assignee @me` on creation, and validate titles, branch names,
    fetched remote candidate commit ranges, and hygiene rules before mutating
    GitHub. Both Draft and Ready pull requests enforce full
    `cargo xtask commit-msg --candidate` admission (reserving `[WIP]` and
    `fixup!` strictly for unpushed local checkpoints because
    `.github/workflows/ci.yml` has no Draft-PR exemption).

## Commit Messages

Follow the
[git-review skill](https://github.com/dkubb/skills/blob/main/skills/git-review/SKILL.md)
and
[atomic-changes skill](https://github.com/dkubb/skills/blob/main/skills/atomic-changes/SKILL.md)
for commits intended for publication (`[WIP]` checkpoints remain allowed on
unshared task branches per [`AGENTS.md`](../AGENTS.md)). Treat
`cargo xtask commit-msg --candidate <base>..HEAD` as the authoritative check:

- Wrap subject and body lines to 72 bytes, separate the subject from the body
    with one blank line, and omit trailing whitespace. Trailers in the final
    paragraph are exempt from the 72-byte limit.
- Omit trailing periods on all subjects. Start non-merge subjects with a closed
    `atomic-changes` verb and avoid case-insensitive `and` or `or` tokens. Use
    `Merge <source> onto|into <target>` for merge commits.
- End every commit with a trailer-only final paragraph containing at least one
    `Task: <TASK-ID>` trailer, with every `Task:` ID resolving to `plan.yaml`
    or `docs/plan-archive.yaml`.
- Write every dash or asterisk bullet in a commit body as a single action line
    (`- <Verb> <reason>.`) of at most 72 bytes, starting with a closed
    `atomic-changes` verb and ending with a period. Use prose for anything else.
- Explain why the change exists and what it does in prose. Include how it works
    only when the implementation is novel or technically important, without
    `What`, `Why`, or `How` labels.

## Review Comments and Summaries

Write review feedback for humans first while preserving the exact symbols,
locations, inputs, and consequences needed to act on each finding.

- **Inline comments:** Use this repository's bold `gh-review` variant of
    [Conventional Comments](https://conventionalcomments.org/) on inline
    comments so blocking status stays unambiguous:
    - `__suggestion:__` marks a judged blocking correction.
    - `__suggestion: (nitpick)__`, `__comment:__`, and `__question:__` mark
        nonblocking improvements, observations, and questions.
- **Review summaries:** Keep review summaries uniform and free of clutter:
    - Use uniform `Round N` headers (`Round 1`, `Round 2`, and so on) across
        review passes on a pull request.
    - Do not repeat Conventional Comments prefix markers (such as
        `(__suggestion:__)` or `(__comment:__)`) inside review summary bodies
        when inline comments already carry those prefixes.
