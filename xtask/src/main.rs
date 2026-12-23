//! Self-hosted repository automation for `symbiote`.

#![forbid(unsafe_code)]

mod commit_msg;
mod coverage;
mod domain;
mod dst;
mod dst_cov;
mod dst_mutants;
mod hygiene;
mod merge_pr;
mod primitive_audit;
mod runner;
mod verify_checks;
mod verus_runner;

use std::env;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[cfg(test)]
use dst_cov::{
    aggregate_dst_coverage_by_crate, is_negative_numeric_value, plan_dst_coverage_run_args,
};
#[cfg(test)]
use hygiene::{
    check_no_python, check_rust_hygiene, check_tcb_manifest, check_tier0_isolation,
    contains_identifier_word, find_forbidden_tier0_manifest_dep, find_rust_hygiene_violations,
    has_python_shebang, is_python_program,
};
pub(crate) use hygiene::{collect_files, parse_workspace_dependencies};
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
    /// Run the full PR verification gate.
    #[verin(wire = "ci")]
    Ci,
}

pub(crate) fn is_valid_xtask_command(raw: &str) -> bool {
    TaskCommand::parse(raw).is_ok()
}

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let Some(raw_cmd) = args.next() else {
        print_usage();
        return ExitCode::FAILURE;
    };
    let extra_args: Vec<String> = args.collect();

    let Ok(cmd) = TaskCommand::parse(&raw_cmd) else {
        eprintln!("unknown xtask command: `{raw_cmd}`");
        print_usage();
        return ExitCode::FAILURE;
    };

    let repo_root = match resolve_repo_root() {
        Ok(path) => path,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::FAILURE;
        }
    };

    match dispatch(cmd, &repo_root, &extra_args) {
        Ok(()) => ExitCode::SUCCESS,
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
        if variant == TaskCommand::Coverage {
            eprintln!("  coverage [--floor|--report-only]");
        } else if variant == TaskCommand::CommitMsg {
            eprintln!("  commit-msg [RANGE]");
        } else if variant == TaskCommand::Dst {
            eprintln!(
                "  dst [--profile <bounded|deep|full>] [--start-seed <U64>] [--seeds <COUNT>] [--trials <COUNT>] [--filter <EXPR>] [--dry-run]"
            );
        } else if variant == TaskCommand::DstMutants {
            eprintln!(
                "  dst-mutants [--base <REV>] [--file <PATH>]... [--timeout <SECS>] [--list]"
            );
        } else if variant == TaskCommand::MergePr {
            eprintln!("  merge-pr <PR> [--base <BRANCH>] [--remote <REMOTE>] [--dry-run]");
        } else {
            eprintln!("  {}", variant.as_str());
        }
    }
}

fn resolve_repo_root() -> Result<PathBuf, String> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())
}

fn dispatch(cmd: TaskCommand, repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    match cmd {
        TaskCommand::Check => runner::run_check(repo_root),
        TaskCommand::FmtCheck => runner::run_fmt_check(repo_root),
        TaskCommand::Lint => runner::run_lint(repo_root),
        TaskCommand::Test => runner::run_test(repo_root),
        TaskCommand::Docs => runner::run_docs(repo_root),
        TaskCommand::DocBuild => runner::run_doc_build(repo_root),
        TaskCommand::Verify => run_verify(repo_root),
        TaskCommand::CommitMsg => commit_msg::run(repo_root, extra_args),
        TaskCommand::Verus => verus_runner::run_verus(repo_root),
        TaskCommand::Coverage => coverage::run(repo_root, extra_args),
        TaskCommand::Dst => dst::run(repo_root, extra_args),
        TaskCommand::DstCov => dst_cov::run_dst_coverage(repo_root, extra_args),
        TaskCommand::DstMutants => dst_mutants::run(repo_root, extra_args),
        TaskCommand::Deny => runner::run_deny(repo_root),
        TaskCommand::Rti => runner::run_rti(repo_root, false, extra_args),
        TaskCommand::RtiAll => runner::run_rti(repo_root, true, extra_args),
        TaskCommand::PrimitiveAudit => primitive_audit::run(repo_root, extra_args),
        TaskCommand::MergePr => merge_pr::run(repo_root, extra_args),
        TaskCommand::Ci => {
            runner::run_fmt_check(repo_root)?;
            runner::run_check(repo_root)?;
            runner::run_lint(repo_root)?;
            runner::run_test(repo_root)?;
            runner::run_docs(repo_root)?;
            runner::run_doc_build(repo_root)?;
            run_verify(repo_root)?;
            commit_msg::run(repo_root, &[])?;
            verus_runner::run_verus(repo_root)
        }
    }
}

/// Structured constraint provenance for top-level mechanical checks invoked by
/// [`run_verify`].
pub(crate) const TOP_LEVEL_VERIFY_CHECK_DESCRIPTORS: &[verify_checks::VerifyCheckDescriptor] = &[
    verify_checks::VerifyCheckDescriptor {
        name: "check_no_python",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; hardened in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV, T-VERIFY-GATE-HARDENING-R3, T-VERIFY-GATE-HARDENING-CODEX)",
        enforcement_owner: "xtask verify (xtask/src/hygiene.rs::check_no_python) (active)",
        revisit_when: "an indispensable verification tool exists only in Python with no viable Rust or POSIX/bash equivalent",
    },
    verify_checks::VerifyCheckDescriptor {
        name: "check_tcb_manifest",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; content and linkage audit added in T-VERIFY-GATE-AND-DOC-HONESTY)",
        enforcement_owner: "xtask verify (xtask/src/hygiene.rs::check_tcb_manifest) (active)",
        revisit_when: "docs/verification.md is generated mechanically from Cargo manifests and Verus verification output",
    },
    verify_checks::VerifyCheckDescriptor {
        name: "check_rust_hygiene",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; migrated to syn AST in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV)",
        enforcement_owner: "xtask verify (xtask/src/hygiene.rs::check_rust_hygiene) (active)",
        revisit_when: "rustc and Verus natively forbid proof-escape macros, #[coverage(off)], and missing #![forbid(unsafe_code)] workspace-wide",
    },
    verify_checks::VerifyCheckDescriptor {
        name: "check_tier0_isolation",
        origin_task: "T-PETRI (bootstrap commit f132ec9d; hardened in T-VERIFY-SYN-ESCAPES-AND-BRANCH-COV, T-VERIFY-GATE-HARDENING-R3)",
        enforcement_owner: "xtask verify (xtask/src/hygiene.rs::check_tier0_isolation) (active)",
        revisit_when: "Tier 0 crates merge or architectural layer boundaries are formally revised in docs/architecture.md",
    },
];

fn run_verify(repo_root: &Path) -> Result<(), String> {
    hygiene::check_no_python(repo_root)?;
    hygiene::check_tcb_manifest(repo_root)?;
    hygiene::check_rust_hygiene(repo_root)?;
    hygiene::check_tier0_isolation(repo_root)?;
    verify_checks::run_all(repo_root)?;
    println!(
        "verify: passed no-Python, TCB manifest (zero-escape policy & crate linkage parity), AST hygiene, Tier 0 isolation, and SDLC ratchets"
    );
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/main.rs"]
mod tests;
