# Symbiote Repository Skills

This directory holds repository-local agent skills for `symbiote-2026-dec`.

## Naming Convention

Every skill in this directory must use the `symbiote-` prefix:

- Directory path: `skills/symbiote-<name>/SKILL.md`
- Frontmatter name: `name: symbiote-<name>`

Keep names lowercase and hyphenated.

## Available Skills

| Skill | Purpose | Entry Point |
| --- | --- | --- |
| `symbiote-sdlc` | Standard operating procedure for developing Symbiote alongside its recursive self-improving SDLC. Coordinates `dag-chart` tasks, `vs-next` baseline conventions, exact trigger-to-gate verification and RTI feedback loops, lockstep Glossary/Gherkin-first/Verin-Verus/Rust specs, recorded preferences, and Clippy/`xtask verify`/`ast-grep` ratcheting. | [`symbiote-sdlc/SKILL.md`](symbiote-sdlc/SKILL.md) |

## Authoring Rules

- Compose existing focused skills (`dag-chart`, `daas`, `data-modelling`,
  `state-space-minimization`, `state-space-minimization-formal`, `asd-ste100`,
  `atomic-changes`, `git-review`, `trailblazer`, `surface-hardening`,
  `read-back`) rather than duplicating their rules.
- Keep each `SKILL.md` short and move detailed rules into `references/`.
- Follow `asd-ste100` **Strict** mode for instructions and `.mado.toml`
  formatting rules (`1.` ordered lists, 4-space nested list indent, 80-character
  lines outside tables and code blocks).
- Keep the repository free of Python scripts. Put any deterministic skill
  helpers in `xtask` (Rust) or minimal strict POSIX/bash wrappers.
- Bump `metadata.version` whenever a skill's governing meaning, ranking, or
  assurance bar changes, and validate the revision with `read-back`.
