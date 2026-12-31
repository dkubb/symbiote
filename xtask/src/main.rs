//! Self-hosted repository automation for `symbiote`.

#![forbid(unsafe_code)]

mod ci_fail_fast;
mod commit_msg;
mod coverage;
mod domain;
mod dst;
mod dst_canary;
mod dst_cov;
mod dst_mutants;
mod gate;
mod hygiene;
mod merge_pr;
mod preferences;
mod primitive_audit;
mod runner;
mod try_reparent;
mod verify_checks;
mod verus_runner;

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(test)]
use dst_cov::{
    aggregate_dst_coverage_by_crate, is_negative_numeric_value, plan_dst_coverage_run_args,
};
pub(crate) use hygiene::{
    canonical_or_original, collect_files, parse_workspace_dependencies, read_dir_entries,
};
#[cfg(test)]
use hygiene::{
    check_no_python, check_rust_hygiene, check_tcb_manifest, check_tier0_isolation,
    contains_identifier_word, find_forbidden_tier0_manifest_dep, find_rust_hygiene_violations,
    has_python_shebang, is_python_program,
};
#[cfg(test)]
use runner::{
    ISOLATED_LIB_CHECK_FEATURES, UNIFIED_CHECK_FEATURES, collect_isolated_manifest_features,
    collect_manifest_feature_flags, discover_isolated_lib_feature_checks,
    discover_isolated_schemars_test_packages, discover_unified_check_features,
    has_manifest_feature, parse_package_name, plan_lint_invocations, plan_test_invocations,
    rti_env_vars_with, run_deny_with,
};
#[cfg(test)]
use verus_runner::{VerusPackage, discover_verus_packages, discover_xtask_verus_enabled};

/// Supported `cargo xtask` subcommands.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskCommand {
    /// Check a change against a base revision.
    #[verin(wire = "gate")]
    Gate,
    /// Type-check workspace and `xtask`.
    #[verin(wire = "check")]
    Check,
    /// Check formatting across workspace and `xtask`.
    #[verin(wire = "fmt-check")]
    FmtCheck,
    /// Run Clippy across workspace and `xtask`.
    #[verin(wire = "lint")]
    Lint,
    /// Run unit, integration, and doc tests.
    #[verin(wire = "test")]
    Test,
    /// Check Markdown files with `mado`.
    #[verin(wire = "docs")]
    Docs,
    /// Build rustdoc with warnings denied.
    #[verin(wire = "doc-build")]
    DocBuild,
    /// Verify AST hygiene, layer isolation, and TCB manifest.
    #[verin(wire = "verify")]
    Verify,
    /// Validate commit subjects and `Task:` trailers in a git revision range.
    #[verin(wire = "commit-msg")]
    CommitMsg,
    /// Run Verus formal verification on Verus-enabled crates.
    #[verin(wire = "verus")]
    Verus,
    /// Run LLVM-cov coverage gate (`--floor`, `--report-only`, or strict default) across the workspace.
    #[verin(wire = "coverage")]
    Coverage,
    /// Run opt-in DST deep-sweep verification (`symbiote-sim` release + debug/overflow assertions).
    #[verin(wire = "dst")]
    Dst,
    /// Run opt-in end-to-end planted-defect canary check for the DST hunter.
    #[verin(wire = "dst-canary")]
    DstCanary,
    /// Run opt-in DST-only LLVM-cov coverage across production crates.
    #[verin(wire = "dst-cov")]
    DstCov,
    /// Run opt-in diff-scoped DST mutation audit (`cargo mutants --in-diff`) against `symbiote-sim`.
    #[verin(wire = "dst-mutants")]
    DstMutants,
    /// Run `cargo-deny` supply-chain checks.
    #[verin(wire = "deny")]
    Deny,
    /// Run diff-scoped RTI isolated coverage and mutation gate.
    #[verin(wire = "rti")]
    Rti,
    /// Run full-workspace RTI isolated coverage and mutation audit.
    #[verin(wire = "rti-all")]
    RtiAll,
    /// Run `ast-grep` primitive-obsession audit across crates and apps.
    #[verin(wire = "primitive-audit")]
    PrimitiveAudit,
    /// Strictly verify and fast-forward merge a GitHub pull request onto its base branch.
    #[verin(wire = "merge-pr")]
    MergePr,
    /// Cancel active dependent CI runs and sibling jobs after a CI failure.
    #[verin(wire = "ci-fail-fast")]
    CiFailFast,
    /// Speculatively test reparenting a child branch onto a grandparent branch.
    #[verin(wire = "try-reparent")]
    TryReparent,
    /// Print the complete prose union of deterministic tool rules and residual preferences.
    #[verin(wire = "preferences")]
    Preferences,
    /// Run the full PR verification gate.
    #[verin(wire = "ci")]
    Ci,
}

verin::verus! {
    impl TaskCommand {
        /// Specification predicate: `true` when this subcommand parses or forwards trailing arguments.
        spec fn spec_accepts_extra_args(self) -> bool {
            !matches!(
                self,
                TaskCommand::Check
                    | TaskCommand::FmtCheck
                    | TaskCommand::Lint
                    | TaskCommand::Test
                    | TaskCommand::Docs
                    | TaskCommand::DocBuild
                    | TaskCommand::Verus
                    | TaskCommand::Deny
                    | TaskCommand::Ci
            )
        }

        /// Return `true` when this subcommand parses or forwards trailing CLI arguments.
        #[inline]
        #[must_use]
        const fn accepts_extra_args(self) -> (out: bool)
            ensures
                out == self.spec_accepts_extra_args(),
        {
            !matches!(
                self,
                Self::Check
                    | Self::FmtCheck
                    | Self::Lint
                    | Self::Test
                    | Self::Docs
                    | Self::DocBuild
                    | Self::Verus
                    | Self::Deny
                    | Self::Ci
            )
        }
    }
}

pub(crate) fn is_valid_xtask_command(raw: &str) -> bool {
    TaskCommand::parse(raw).is_ok()
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    run_cli(&args, resolve_repo_root(), dispatch)
}

fn run_cli(
    args: &[String],
    repo_root: Result<PathBuf, String>,
    executor: fn(TaskCommand, &Path, &[String]) -> Result<ExitCode, String>,
) -> ExitCode {
    let Some((raw_cmd, extra_args)) = args.split_first() else {
        print_usage();
        return ExitCode::FAILURE;
    };

    let Ok(cmd) = TaskCommand::parse(raw_cmd) else {
        eprintln!("unknown xtask command: `{raw_cmd}`");
        print_usage();
        return ExitCode::FAILURE;
    };

    let repo_root = match repo_root {
        Ok(path) => path,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    match executor(cmd, &repo_root, extra_args) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("xtask `{}` failed: {err}", cmd.as_str());
            ExitCode::FAILURE
        }
    }
}

fn print_usage() {
    eprintln!("Usage: cargo xtask <command>");
    eprintln!("Commands:");
    for &variant in TaskCommand::members() {
        if variant == TaskCommand::Gate {
            eprintln!(
                "  gate [--base <REV>] [--level provisional|publishable|pre-push] [--allow-should-panic]"
            );
        } else if variant == TaskCommand::Verify {
            eprintln!("  verify [--check <NAME>]");
        } else if variant == TaskCommand::Coverage {
            eprintln!(
                "  coverage [--floor|--report-only] [--suite <combined|fixed|property|both>|--fixed|--property|--combined|--both]"
            );
        } else if variant == TaskCommand::CommitMsg {
            eprintln!("  commit-msg [RANGE]");
        } else if variant == TaskCommand::Dst {
            eprintln!(
                "  dst [--profile <bounded|deep|full>] [--start-seed <U64>] [--seeds <COUNT>] [--trials <COUNT>] [--seed-tracks-only|--filter <EXPR>] [--dry-run]"
            );
        } else if variant == TaskCommand::DstCanary {
            eprintln!(
                "  dst-canary [--target <all|kernel|file-store|app>] [--seeds-per-window <1..=16>] [--pass-budget-secs <30..=3600>] [--dry-run]"
            );
        } else if variant == TaskCommand::DstMutants {
            eprintln!(
                "  dst-mutants [--base <REV>] [--file <PATH>]... [--timeout <SECS>] [--list]"
            );
        } else if variant == TaskCommand::MergePr {
            eprintln!("  merge-pr <PR> [--base <BRANCH>] [--remote <REMOTE>] [--dry-run]");
        } else if variant == TaskCommand::CiFailFast {
            eprintln!(
                "  ci-fail-fast --run-id <ID> --sha <SHA> [--repo <OWNER/REPO>] [--workflow <FILE>] [--dry-run]"
            );
        } else if variant == TaskCommand::TryReparent {
            eprintln!(
                "  try-reparent <BRANCH> --onto <GRANDPARENT> [--parent <PARENT>] [--remote <REMOTE>] [--task <TASK_ID> --dep <DEP_ID>] [--push-what-if] [--collapse] [--bisect-parent-prefix]"
            );
        } else if variant == TaskCommand::Preferences {
            eprintln!("  preferences [--stratum <L4|L3|L2|L1>]");
        } else {
            eprintln!("  {}", variant.as_str());
        }
    }
}

fn resolve_repo_root() -> Result<PathBuf, String> {
    resolve_repo_root_in(env::current_dir().ok().as_deref(), Path::new(env!("CARGO_MANIFEST_DIR")))
}

fn resolve_repo_root_in(
    current_dir: Option<&Path>,
    manifest_dir: &Path,
) -> Result<PathBuf, String> {
    // A gate built at the base can run from the root of a different worktree.
    if let Some(root) = current_dir
        && (root.join(".git").exists() || root.join("xtask/Cargo.toml").is_file())
    {
        return Ok(root.to_path_buf());
    }
    resolve_repo_root_from(manifest_dir)
}

fn resolve_repo_root_from(manifest_dir: &Path) -> Result<PathBuf, String> {
    manifest_dir
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())
}

struct CommandHandlers {
    gate: fn(&Path, &[String]) -> Result<(), String>,
    check: fn(&Path) -> Result<(), String>,
    isolated_check: fn(&Path) -> Result<(), String>,
    fmt_check: fn(&Path) -> Result<(), String>,
    lint: fn(&Path) -> Result<(), String>,
    test: fn(&Path) -> Result<(), String>,
    docs: fn(&Path) -> Result<(), String>,
    doc_build: fn(&Path) -> Result<(), String>,
    verify: fn(&Path, &[String]) -> Result<(), String>,
    commit_msg: fn(&Path, &[String]) -> Result<(), String>,
    verus: fn(&Path) -> Result<(), String>,
    coverage: fn(&Path, &[String]) -> Result<(), String>,
    dst: fn(&Path, &[String]) -> Result<(), String>,
    dst_canary: fn(&Path, &[String]) -> Result<(), String>,
    dst_cov: fn(&Path, &[String]) -> Result<(), String>,
    dst_mutants: fn(&Path, &[String]) -> Result<(), String>,
    deny: fn(&Path) -> Result<(), String>,
    rti: fn(&Path, bool, &[String]) -> Result<(), String>,
    primitive_audit: fn(&Path, &[String]) -> Result<(), String>,
    merge_pr: fn(&Path, &[String]) -> Result<(), String>,
    ci_fail_fast: fn(&Path, &[String]) -> Result<ExitCode, String>,
    try_reparent: fn(&Path, &[String]) -> Result<(), String>,
    preferences: fn(&Path, &[String]) -> Result<(), String>,
}

const LIVE_COMMAND_HANDLERS: CommandHandlers = CommandHandlers {
    gate: gate::run,
    check: runner::run_check,
    isolated_check: runner::run_isolated_check,
    fmt_check: runner::run_fmt_check,
    lint: runner::run_lint,
    test: runner::run_test,
    docs: runner::run_docs,
    doc_build: runner::run_doc_build,
    verify: run_verify,
    commit_msg: commit_msg::run,
    verus: verus_runner::run_verus,
    coverage: coverage::run,
    dst: dst::run,
    dst_canary: dst_canary::run,
    dst_cov: dst_cov::run_dst_coverage,
    dst_mutants: dst_mutants::run,
    deny: runner::run_deny,
    rti: runner::run_rti,
    primitive_audit: primitive_audit::run,
    merge_pr: merge_pr::run,
    ci_fail_fast: ci_fail_fast::run,
    try_reparent: try_reparent::run,
    preferences: preferences::run,
};

fn dispatch(cmd: TaskCommand, repo_root: &Path, extra_args: &[String]) -> Result<ExitCode, String> {
    dispatch_with(cmd, repo_root, extra_args, &LIVE_COMMAND_HANDLERS)
}

fn reject_unexpected_args(cmd: TaskCommand, extra_args: &[String]) -> Result<(), String> {
    if !extra_args.is_empty() {
        return Err(format!(
            "`cargo xtask {}` does not accept extra arguments: `{}` (expected `cargo xtask {}`)",
            cmd.as_str(),
            extra_args.join(" "),
            cmd.as_str(),
        ));
    }
    Ok(())
}

fn dispatch_with(
    cmd: TaskCommand,
    repo_root: &Path,
    extra_args: &[String],
    handlers: &CommandHandlers,
) -> Result<ExitCode, String> {
    if !cmd.accepts_extra_args() {
        reject_unexpected_args(cmd, extra_args)?;
    }
    let unit_res = match cmd {
        TaskCommand::Gate => (handlers.gate)(repo_root, extra_args),
        TaskCommand::Check => (handlers.check)(repo_root),
        TaskCommand::FmtCheck => (handlers.fmt_check)(repo_root),
        TaskCommand::Lint => (handlers.lint)(repo_root),
        TaskCommand::Test => (handlers.test)(repo_root),
        TaskCommand::Docs => (handlers.docs)(repo_root),
        TaskCommand::DocBuild => (handlers.doc_build)(repo_root),
        TaskCommand::Verify => (handlers.verify)(repo_root, extra_args),
        TaskCommand::CommitMsg => (handlers.commit_msg)(repo_root, extra_args),
        TaskCommand::Verus => (handlers.verus)(repo_root),
        TaskCommand::Coverage => (handlers.coverage)(repo_root, extra_args),
        TaskCommand::Dst => (handlers.dst)(repo_root, extra_args),
        TaskCommand::DstCanary => (handlers.dst_canary)(repo_root, extra_args),
        TaskCommand::DstCov => (handlers.dst_cov)(repo_root, extra_args),
        TaskCommand::DstMutants => (handlers.dst_mutants)(repo_root, extra_args),
        TaskCommand::Deny => (handlers.deny)(repo_root),
        TaskCommand::Rti => (handlers.rti)(repo_root, false, extra_args),
        TaskCommand::RtiAll => (handlers.rti)(repo_root, true, extra_args),
        TaskCommand::PrimitiveAudit => (handlers.primitive_audit)(repo_root, extra_args),
        TaskCommand::MergePr => (handlers.merge_pr)(repo_root, extra_args),
        TaskCommand::CiFailFast => return (handlers.ci_fail_fast)(repo_root, extra_args),
        TaskCommand::TryReparent => (handlers.try_reparent)(repo_root, extra_args),
        TaskCommand::Preferences => (handlers.preferences)(repo_root, extra_args),
        TaskCommand::Ci => {
            (handlers.fmt_check)(repo_root)?;
            (handlers.commit_msg)(repo_root, &[])?;
            (handlers.docs)(repo_root)?;
            (handlers.verify)(repo_root, &[])?;
            (handlers.lint)(repo_root)?;
            (handlers.isolated_check)(repo_root)?;
            (handlers.test)(repo_root)?;
            (handlers.doc_build)(repo_root)?;
            (handlers.verus)(repo_root)
        }
    };
    unit_res?;
    Ok(ExitCode::SUCCESS)
}

/// Structured constraint provenance for top-level mechanical checks invoked by
/// [`run_verify`].
pub(crate) const TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS: &[verify_checks::VerifyCheckDescriptor] = &[
    verify_checks::VerifyCheckDescriptor {
        name: "check_no_python",
        stratum: domain::WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Keep the repository free of Python files, shebangs, and Python command invocations; write repo automation in Rust (xtask) or strict POSIX/bash.",
        distinction: "Prevents dual-toolchain drift and unverified scripting languages from entering repository automation.",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; hardened in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV, T-VERIFY-GATE-HARDENING-R3, T-VERIFY-GATE-HARDENING-CODEX)",
        enforcement_owner: "xtask verify (xtask/src/hygiene.rs::check_no_python) (active)",
        revisit_when: "an indispensable verification tool exists only in Python with no viable Rust or POSIX/bash equivalent",
    },
    verify_checks::VerifyCheckDescriptor {
        name: "check_tcb_manifest",
        stratum: domain::WorkStratum::L2ContractsAndDataModels,
        rule: "Maintain an honest docs/verification.md Trusted Computing Base manifest with zero unrecorded soundness escapes and exact Verus crate linkage parity.",
        distinction: "Prevents silent trust-base expansion or abstract model proofs from masquerading as direct executable verification.",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; content and linkage audit added in T-VERIFY-GATE-AND-DOC-HONESTY)",
        enforcement_owner: "xtask verify (xtask/src/hygiene.rs::check_tcb_manifest) (active)",
        revisit_when: "docs/verification.md is generated mechanically from Cargo manifests and Verus verification output",
    },
    verify_checks::VerifyCheckDescriptor {
        name: "check_rust_hygiene",
        stratum: domain::WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Enforce #![forbid(unsafe_code)] in every crate and xtask, forbid #[coverage(off)], and reject Verus/Lean proof escape macros (admit, assume, sorry, axiom).",
        distinction: "Guarantees memory safety, honest coverage metrics, and escape-free formal proofs across the entire workspace.",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; migrated to syn AST in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV)",
        enforcement_owner: "xtask verify (xtask/src/hygiene.rs::check_rust_hygiene) (active)",
        revisit_when: "rustc and Verus natively forbid proof-escape macros, #[coverage(off)], and missing #![forbid(unsafe_code)] workspace-wide",
    },
    verify_checks::VerifyCheckDescriptor {
        name: "check_tier0_isolation",
        stratum: domain::WorkStratum::L3ArchitectureAndBoundaries,
        rule: "Keep Tier 0 libraries (symbiote-petri, symbiote-event-log, symbiote-context) mutually independent and free of harness vocabulary (session, job, worker, agent, prompt, etc.).",
        distinction: "Preserves general-purpose, independently reusable mathematical and persistence foundations free of orchestrator coupling.",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; hardened in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV, T-VERIFY-GATE-HARDENING-R3)",
        enforcement_owner: "xtask verify (xtask/src/hygiene.rs::check_tier0_isolation) (active)",
        revisit_when: "Tier 0 crates merge or architectural layer boundaries are formally revised in docs/architecture.md",
    },
];

/// Parsed selection for `cargo xtask verify [--check <NAME>]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VerifySelection {
    /// Run every top-level hygiene check and every SDLC ratchet check.
    All,
    /// Run only the named check.
    Single(domain::VerifyCheck),
}

fn valid_verify_check_names() -> String {
    domain::VerifyCheck::members().iter().map(|check| check.as_str()).collect::<Vec<_>>().join(", ")
}

fn parse_verify_check_name(raw: &str) -> Result<domain::VerifyCheck, String> {
    if raw.is_empty() {
        return Err(format!(
            "missing value for `--check`; expected `cargo xtask verify [--check <NAME>]`; valid checks: {}",
            valid_verify_check_names(),
        ));
    }
    domain::VerifyCheck::parse(raw).map_err(|_| {
        format!("unknown verify check `{raw}`; valid checks: {}", valid_verify_check_names())
    })
}

fn parse_verify_args(extra_args: &[String]) -> Result<VerifySelection, String> {
    match extra_args {
        [] => Ok(VerifySelection::All),
        [flag] if flag == "--check" => Err(format!(
            "missing value for `--check`; expected `cargo xtask verify [--check <NAME>]`; valid checks: {}",
            valid_verify_check_names(),
        )),
        [flag, raw] if flag == "--check" => {
            parse_verify_check_name(raw).map(VerifySelection::Single)
        }
        [single] => {
            if let Some(raw) = single.strip_prefix("--check=") {
                parse_verify_check_name(raw).map(VerifySelection::Single)
            } else {
                Err(format!(
                    "unsupported verify argument `{single}`; expected `cargo xtask verify [--check <NAME>]`; valid checks: {}",
                    valid_verify_check_names(),
                ))
            }
        }
        _ => Err(format!(
            "unsupported verify arguments `{}`; expected `cargo xtask verify [--check <NAME>]`; valid checks: {}",
            extra_args.join(" "),
            valid_verify_check_names(),
        )),
    }
}

fn format_verify_pass_message(selection: VerifySelection) -> String {
    match selection {
        VerifySelection::All => {
            "verify: passed no-Python, TCB manifest (zero-escape policy & crate linkage parity), AST hygiene, Tier 0 isolation, and SDLC ratchets".to_owned()
        }
        VerifySelection::Single(check) => format!("verify: passed {}", check.as_str()),
    }
}

fn run_verify(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let selection = parse_verify_args(extra_args)?;
    let top_filter = match selection {
        VerifySelection::All => None,
        VerifySelection::Single(check) => match check.classify() {
            domain::VerifyCheckKind::TopLevel(top) => Some(top),
            domain::VerifyCheckKind::Ratchet(ratchet) => {
                verify_checks::run_all(repo_root, Some(ratchet))
                    .map_err(|err| format!("verify check `{}` failed: {err}", check.as_str()))?;
                println!("{}", format_verify_pass_message(selection));
                return Ok(());
            }
        },
    };
    for &top in domain::TopLevelVerifyCheck::members() {
        if top_filter.is_some_and(|target| target != top) {
            continue;
        }
        let result = match top {
            domain::TopLevelVerifyCheck::NoPython => hygiene::check_no_python(repo_root),
            domain::TopLevelVerifyCheck::TcbManifest => hygiene::check_tcb_manifest(repo_root),
            domain::TopLevelVerifyCheck::RustHygiene => hygiene::check_rust_hygiene(repo_root),
            domain::TopLevelVerifyCheck::Tier0Isolation => {
                hygiene::check_tier0_isolation(repo_root)
            }
        };
        if let Err(err) = result {
            return Err(match selection {
                VerifySelection::All => err,
                VerifySelection::Single(check) => {
                    format!("verify check `{}` failed: {err}", check.as_str())
                }
            });
        }
    }
    match selection {
        VerifySelection::All => {
            run_verify_tail(repo_root, |root| verify_checks::run_all(root, None))
        }
        VerifySelection::Single(_) => {
            println!("{}", format_verify_pass_message(selection));
            Ok(())
        }
    }
}

fn run_verify_tail(
    repo_root: &Path,
    run_all_checks: fn(&Path) -> Result<(), String>,
) -> Result<(), String> {
    run_all_checks(repo_root)?;
    println!("{}", format_verify_pass_message(VerifySelection::All));
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/main.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/main.rs"]
mod proptests;
