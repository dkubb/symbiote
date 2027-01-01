set shell := ["bash", "--noprofile", "--norc", "-o", "errexit", "-o", "errtrace", "-o", "nounset", "-o", "pipefail", "-c"]

default:
    just --list

# Check the change since a base revision
[positional-arguments]
gate *args:
    cargo xtask gate "$@"

# Fast type-check across workspace and xtask
check:
    cargo xtask check

# Check rustfmt formatting across workspace and xtask
fmt-check:
    cargo xtask fmt-check

# Run clippy across workspace and xtask
lint:
    cargo xtask lint

# Run unit, integration, and doc tests across workspace and xtask
test:
    cargo xtask test

# Check markdown formatting with mado
docs:
    cargo xtask docs

# Verify rustdoc builds cleanly without warnings
doc-build:
    cargo xtask doc-build

# Run AST hygiene, layer isolation, and TCB manifest verifier
verify:
    cargo xtask verify

# Validate atomic commit subjects and Task: trailers in a Git revision range
[positional-arguments]
commit-msg *args:
    cargo xtask commit-msg "$@"

# Print the complete prose union of deterministic tool rules and residual preferences
[positional-arguments]
preferences *args:
    cargo xtask preferences "$@"

# Run Verus formal verification on all Verus-enabled workspace crates
verus:
    cargo xtask verus

# Run workspace LLVM-cov coverage report (pass e.g. `--fixed`, `--property`, or `--report-only`)
[positional-arguments]
coverage *args:
    cargo xtask coverage "$@"

# Run opt-in DST deep-sweep verification (never in ci)
[positional-arguments]
dst *args:
    cargo xtask dst "$@"

# Run opt-in end-to-end planted-defect DST hunter canary check (never in ci)
[positional-arguments]
dst-canary *args:
    cargo xtask dst-canary "$@"

# Run opt-in DST-only LLVM-cov coverage across production crates
[positional-arguments]
dst-cov *args:
    cargo xtask dst-cov "$@"

# Run opt-in diff-scoped DST mutation audit against symbiote-sim (never in ci)
[positional-arguments]
dst-mutants *args:
    cargo xtask dst-mutants "$@"

# Run cargo-deny supply-chain check
deny:
    cargo xtask deny

# Run diff-scoped RTI isolated coverage and mutation gate (opt-in)
[positional-arguments]
rti *args:
    cargo xtask rti "$@"

# Run full-workspace RTI isolated coverage and mutation audit (opt-in)
[positional-arguments]
rti-all *args:
    cargo xtask rti-all "$@"

# Run ast-grep primitive-obsession audit across crates and apps
[positional-arguments]
primitive-audit *args:
    cargo xtask primitive-audit "$@"

# Strictly verify and fast-forward merge a GitHub PR onto its base branch
[positional-arguments]
merge-pr *args:
    cargo xtask merge-pr "$@"

# Speculatively reparent a stacked branch onto a grandparent base (--onto, --parent, --bisect-parent-prefix, --push-what-if, --collapse, --task, --dep)
[positional-arguments]
try-reparent *args:
    cargo xtask try-reparent "$@"

# Run the full local PR verification gate
ci:
    cargo xtask ci
