//! Self-hosted repository automation for `symbiote`.

#![forbid(unsafe_code)]

mod ci_fail_fast;
mod ci_telemetry;
mod commit_msg;
mod coverage;
mod domain;
mod dst;
mod dst_canary;
mod dst_cov;
mod dst_mutants;
mod gate;
mod hygiene;
mod merge_line;
mod merge_pr;
mod preferences;
mod primitive_audit;
mod runner;
mod try_reparent;
mod verify_checks;
mod verus_runner;
mod worktree;

use std::env;
use std::fs;
use std::io;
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
    /// Audit linked Git worktrees and duplicate `target/` footprint, with opt-in safe cleanup.
    #[verin(wire = "wt-gc")]
    WtGc,
    /// Create a tracked Git worktree and seed local build/tool config via Copy-on-Write cloning.
    #[verin(wire = "wt-add")]
    WtAdd,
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

    /// Observed relationship between fail-closed canonicalized runtime
    /// `CARGO_MANIFEST_DIR` and the canonicalized compile-time manifest
    /// directory baked into `xtask`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum RuntimeManifestStatus {
        /// Runtime `CARGO_MANIFEST_DIR` is not set in the process environment.
        Unset,
        /// Both manifest directories canonicalize successfully and resolve to
        /// the same directory.
        MatchesCompiled,
        /// Both manifest directories canonicalize successfully and resolve to
        /// different directories.
        DiffersFromCompiled,
    }

    /// Observed checkout location of the process current directory relative to
    /// root markers and the canonical compiled checkout root.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum CurrentDirCheckout {
        /// The current directory holds `.git` or `xtask/Cargo.toml`.
        CheckoutRoot,
        /// The current directory lacks root markers, its canonical path lies
        /// inside the canonical compiled checkout root (which itself holds root
        /// markers), and no intermediate directory below the compiled root is
        /// itself a checkout root.
        InsideCompiledCheckout,
        /// The current directory lacks root markers, and a strict ancestor
        /// (either outside the compiled checkout root or nested inside it)
        /// holds `.git` or `xtask/Cargo.toml`.
        InsideOtherCheckout,
        /// The canonical current directory lacks root markers in both itself
        /// and every ancestor.
        OutsideAnyCheckout,
    }

    /// Fail-closed repository root decision for `xtask`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum RepoRootDecision {
        /// Refuse to run because the binary was compiled from another checkout
        /// than runtime `CARGO_MANIFEST_DIR`.
        RefuseMismatchedCheckout,
        /// Refuse to run because the current directory is inside another or
        /// nested checkout rather than at its root, or because runtime
        /// `CARGO_MANIFEST_DIR` is unset outside any checkout root and outside
        /// the compiled checkout.
        RefuseOutsideCheckout,
        /// Check the caller's current directory checkout root.
        UseCurrentDir,
        /// Use the canonical parent directory of the canonical compile-time
        /// manifest directory.
        UseCompiledManifestParent,
    }

    /// Specification decision for how `xtask` resolves its repository root.
    spec fn spec_decide_repo_root(
        runtime_manifest: RuntimeManifestStatus,
        current_dir: CurrentDirCheckout,
    ) -> RepoRootDecision {
        match runtime_manifest {
            RuntimeManifestStatus::DiffersFromCompiled => {
                RepoRootDecision::RefuseMismatchedCheckout
            }
            RuntimeManifestStatus::Unset => match current_dir {
                CurrentDirCheckout::CheckoutRoot => RepoRootDecision::UseCurrentDir,
                CurrentDirCheckout::InsideCompiledCheckout => {
                    RepoRootDecision::UseCompiledManifestParent
                }
                CurrentDirCheckout::InsideOtherCheckout
                | CurrentDirCheckout::OutsideAnyCheckout => {
                    RepoRootDecision::RefuseOutsideCheckout
                }
            },
            RuntimeManifestStatus::MatchesCompiled => match current_dir {
                CurrentDirCheckout::CheckoutRoot => RepoRootDecision::UseCurrentDir,
                CurrentDirCheckout::InsideOtherCheckout => {
                    RepoRootDecision::RefuseOutsideCheckout
                }
                CurrentDirCheckout::InsideCompiledCheckout
                | CurrentDirCheckout::OutsideAnyCheckout => {
                    RepoRootDecision::UseCompiledManifestParent
                }
            },
        }
    }

    /// Decide how `xtask` resolves its repository root, refusing fail-closed
    /// when runtime `CARGO_MANIFEST_DIR` differs from the compiled checkout,
    /// when the current directory is a subdirectory of another or nested
    /// checkout, or when runtime `CARGO_MANIFEST_DIR` is unset outside any
    /// checkout root and outside the compiled checkout.
    #[inline]
    #[must_use]
    const fn decide_repo_root(
        runtime_manifest: RuntimeManifestStatus,
        current_dir: CurrentDirCheckout,
    ) -> (out: RepoRootDecision)
        ensures
            out == spec_decide_repo_root(runtime_manifest, current_dir),
            (out == RepoRootDecision::RefuseMismatchedCheckout)
                <==> (runtime_manifest == RuntimeManifestStatus::DiffersFromCompiled),
            (out == RepoRootDecision::RefuseOutsideCheckout)
                <==> (runtime_manifest != RuntimeManifestStatus::DiffersFromCompiled
                    && (current_dir == CurrentDirCheckout::InsideOtherCheckout
                        || (runtime_manifest == RuntimeManifestStatus::Unset
                            && current_dir == CurrentDirCheckout::OutsideAnyCheckout))),
            (out == RepoRootDecision::UseCurrentDir)
                <==> (runtime_manifest != RuntimeManifestStatus::DiffersFromCompiled
                    && current_dir == CurrentDirCheckout::CheckoutRoot),
            (out == RepoRootDecision::UseCompiledManifestParent)
                <==> ((runtime_manifest == RuntimeManifestStatus::Unset
                    && current_dir == CurrentDirCheckout::InsideCompiledCheckout)
                    || (runtime_manifest == RuntimeManifestStatus::MatchesCompiled
                        && (current_dir == CurrentDirCheckout::InsideCompiledCheckout
                            || current_dir == CurrentDirCheckout::OutsideAnyCheckout))),
    {
        match runtime_manifest {
            RuntimeManifestStatus::DiffersFromCompiled => {
                RepoRootDecision::RefuseMismatchedCheckout
            }
            RuntimeManifestStatus::Unset => match current_dir {
                CurrentDirCheckout::CheckoutRoot => RepoRootDecision::UseCurrentDir,
                CurrentDirCheckout::InsideCompiledCheckout => {
                    RepoRootDecision::UseCompiledManifestParent
                }
                CurrentDirCheckout::InsideOtherCheckout
                | CurrentDirCheckout::OutsideAnyCheckout => {
                    RepoRootDecision::RefuseOutsideCheckout
                }
            },
            RuntimeManifestStatus::MatchesCompiled => match current_dir {
                CurrentDirCheckout::CheckoutRoot => RepoRootDecision::UseCurrentDir,
                CurrentDirCheckout::InsideOtherCheckout => {
                    RepoRootDecision::RefuseOutsideCheckout
                }
                CurrentDirCheckout::InsideCompiledCheckout
                | CurrentDirCheckout::OutsideAnyCheckout => {
                    RepoRootDecision::UseCompiledManifestParent
                }
            },
        }
    }

    /// Prove that a mismatched runtime `CARGO_MANIFEST_DIR` always refuses to
    /// run regardless of the current working directory.
    proof fn lemma_mismatched_runtime_manifest_always_refuses(
        current_dir: CurrentDirCheckout,
    )
        ensures
            spec_decide_repo_root(RuntimeManifestStatus::DiffersFromCompiled, current_dir)
                == RepoRootDecision::RefuseMismatchedCheckout,
    {
    }

    /// Prove that a subdirectory of another or nested checkout always refuses
    /// fail-closed regardless of runtime `CARGO_MANIFEST_DIR`.
    proof fn lemma_inside_other_checkout_always_refuses(
        runtime_manifest: RuntimeManifestStatus,
    )
        ensures
            !matches!(
                spec_decide_repo_root(runtime_manifest, CurrentDirCheckout::InsideOtherCheckout),
                RepoRootDecision::UseCurrentDir | RepoRootDecision::UseCompiledManifestParent
            ),
    {
    }

    /// Prove that an unset runtime `CARGO_MANIFEST_DIR` outside a checkout root
    /// and outside the compiled checkout refuses fail-closed instead of falling
    /// back to the compiled checkout.
    proof fn lemma_unset_runtime_manifest_outside_compiled_checkout_refuses(
        current_dir: CurrentDirCheckout,
    )
        requires
            matches!(
                current_dir,
                CurrentDirCheckout::InsideOtherCheckout | CurrentDirCheckout::OutsideAnyCheckout
            ),
        ensures
            spec_decide_repo_root(RuntimeManifestStatus::Unset, current_dir)
                == RepoRootDecision::RefuseOutsideCheckout,
    {
    }

    /// Prove that selecting a repository root requires a compatible runtime
    /// manifest, a current directory not inside another checkout, and either an
    /// explicit checkout root, a subdirectory inside the compiled checkout, or
    /// an explicit matching runtime `CARGO_MANIFEST_DIR` outside any checkout.
    proof fn lemma_repo_root_selection_requires_compatible_manifest(
        runtime_manifest: RuntimeManifestStatus,
        current_dir: CurrentDirCheckout,
    )
        ensures
            matches!(
                spec_decide_repo_root(runtime_manifest, current_dir),
                RepoRootDecision::UseCurrentDir | RepoRootDecision::UseCompiledManifestParent
            )
                <==> (runtime_manifest != RuntimeManifestStatus::DiffersFromCompiled
                    && current_dir != CurrentDirCheckout::InsideOtherCheckout
                    && !(runtime_manifest == RuntimeManifestStatus::Unset
                        && current_dir == CurrentDirCheckout::OutsideAnyCheckout)),
    {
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
            eprintln!("  verify [--check <NAME> | --write-ensures]");
        } else if variant == TaskCommand::Coverage {
            eprintln!(
                "  coverage [--floor|--report-only] [--suite <combined|fixed|property|both>|--fixed|--property|--combined|--both]"
            );
        } else if variant == TaskCommand::CommitMsg {
            eprintln!("  commit-msg [<RANGE> | --candidate <RANGE>]");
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
            eprintln!("  merge-pr --show-line [--base <BRANCH>] [--remote <REMOTE>]");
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
        } else if variant == TaskCommand::WtGc {
            eprintln!("  wt-gc [--base <REV>] [--json] [--apply]");
        } else if variant == TaskCommand::WtAdd {
            eprintln!(
                "  wt-add <PATH> (--branch <NEW> | --existing <BRANCH> | --detach) [--base <REV>] [--from <DIR>] [--no-seed]"
            );
        } else {
            eprintln!("  {}", variant.as_str());
        }
    }
}

pub(crate) fn resolve_repo_root() -> Result<PathBuf, String> {
    let runtime_manifest_dir = env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from);
    resolve_repo_root_in(
        env::current_dir().ok().as_deref(),
        runtime_manifest_dir.as_deref(),
        Path::new(env!("CARGO_MANIFEST_DIR")),
    )
}

fn checkout_label(manifest_dir: &Path) -> &Path {
    manifest_dir.parent().unwrap_or(manifest_dir)
}

fn canonicalize_manifest_dir(label: &str, path: &Path) -> Result<PathBuf, String> {
    fs::canonicalize(path).map_err(|err| {
        format!("cannot canonicalize {label} manifest directory `{}`: {err}", path.display())
    })
}

fn check_absent_marker(path: &Path, err: &io::Error) -> Result<(), String> {
    if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory) {
        Ok(())
    } else {
        Err(format!("cannot inspect checkout marker `{}`: {err}", path.display()))
    }
}

fn has_checkout_root_markers(dir: &Path) -> Result<bool, String> {
    let git_path = dir.join(".git");
    match fs::symlink_metadata(&git_path) {
        Ok(_) => return Ok(true),
        Err(err) => check_absent_marker(&git_path, &err)?,
    }
    let manifest_path = dir.join("xtask/Cargo.toml");
    match fs::metadata(&manifest_path) {
        Ok(meta) => Ok(meta.is_file()),
        Err(err) => {
            check_absent_marker(&manifest_path, &err)?;
            Ok(false)
        }
    }
}

fn any_ancestor_has_checkout_root_markers<'a>(
    ancestors: impl Iterator<Item = &'a Path>,
) -> Result<bool, String> {
    for ancestor in ancestors {
        if has_checkout_root_markers(ancestor)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn classify_non_root_current_dir(
    canonical_dir: &Path,
    compiled_root: Option<&Path>,
) -> Result<CurrentDirCheckout, String> {
    let marked_compiled_root = match compiled_root {
        Some(root) if has_checkout_root_markers(root)? => Some(root),
        _ => None,
    };
    let has_other_root = any_ancestor_has_checkout_root_markers(
        canonical_dir
            .ancestors()
            .take_while(|ancestor| marked_compiled_root != Some(*ancestor))
            .skip(1),
    )?;
    if has_other_root {
        Ok(CurrentDirCheckout::InsideOtherCheckout)
    } else if marked_compiled_root.is_some_and(|root| canonical_dir.starts_with(root)) {
        Ok(CurrentDirCheckout::InsideCompiledCheckout)
    } else {
        Ok(CurrentDirCheckout::OutsideAnyCheckout)
    }
}

fn resolve_repo_root_in(
    current_dir: Option<&Path>,
    runtime_manifest_dir: Option<&Path>,
    compiled_manifest_dir: &Path,
) -> Result<PathBuf, String> {
    let current_dir = current_dir.ok_or_else(|| {
        "current directory is unavailable. Change into the target checkout root before invoking `xtask` or `cargo xtask`.".to_owned()
    })?;
    let canonical_current_dir = fs::canonicalize(current_dir).map_err(|err| {
        format!(
            "cannot canonicalize current directory `{}`: {err}. Change into the target checkout root before invoking `xtask` or `cargo xtask`.",
            current_dir.display(),
        )
    })?;
    let current_is_root = has_checkout_root_markers(&canonical_current_dir)?;
    let (compiled_canonical, runtime_status, runtime_canonical) = match runtime_manifest_dir {
        // A trusted-base binary copied out of a temporary worktree can run
        // from another checkout's root even after its build tree is gone.
        None if current_is_root => (PathBuf::new(), RuntimeManifestStatus::Unset, PathBuf::new()),
        None => {
            let compiled = fs::canonicalize(compiled_manifest_dir).map_err(|err| {
                format!(
                    "cannot canonicalize compiled xtask manifest directory `{}`: {err}. The xtask binary may have outlived its build checkout. Change into the target checkout root before running `xtask` directly.",
                    compiled_manifest_dir.display(),
                )
            })?;
            (compiled, RuntimeManifestStatus::Unset, PathBuf::new())
        }
        Some(runtime_dir) => {
            let compiled = fs::canonicalize(compiled_manifest_dir).map_err(|err| {
                format!(
                    "cannot canonicalize compiled xtask manifest directory `{}` while runtime CARGO_MANIFEST_DIR is `{}`: {err}. The xtask binary may have outlived a deleted checkout. Use a separate CARGO_TARGET_DIR per checkout or force a rebuild with `cargo clean --manifest-path xtask/Cargo.toml -p xtask` before running checks.",
                    compiled_manifest_dir.display(),
                    runtime_dir.display(),
                )
            })?;
            let runtime = canonicalize_manifest_dir("runtime CARGO_MANIFEST_DIR", runtime_dir)?;
            let status = if runtime == compiled {
                RuntimeManifestStatus::MatchesCompiled
            } else {
                RuntimeManifestStatus::DiffersFromCompiled
            };
            (compiled, status, runtime)
        }
    };
    let current_checkout_status = if current_is_root {
        CurrentDirCheckout::CheckoutRoot
    } else {
        classify_non_root_current_dir(&canonical_current_dir, compiled_canonical.parent())?
    };

    match decide_repo_root(runtime_status, current_checkout_status) {
        RepoRootDecision::RefuseMismatchedCheckout => Err(format!(
            "xtask binary was built for checkout `{}` (manifest `{}`), not `{}` (manifest `{}`). Use a separate CARGO_TARGET_DIR per checkout or force a rebuild with `cargo clean --manifest-path xtask/Cargo.toml -p xtask` before running checks.",
            checkout_label(&compiled_canonical).display(),
            compiled_canonical.display(),
            checkout_label(&runtime_canonical).display(),
            runtime_canonical.display(),
        )),
        RepoRootDecision::RefuseOutsideCheckout => {
            if current_checkout_status == CurrentDirCheckout::InsideOtherCheckout {
                Err(format!(
                    "xtask binary was built for checkout `{}` (manifest `{}`), and current directory `{}` is inside another checkout rather than at its root. Change into the target checkout root before invoking `xtask` or `cargo xtask`.",
                    checkout_label(&compiled_canonical).display(),
                    compiled_canonical.display(),
                    current_dir.display(),
                ))
            } else {
                Err(format!(
                    "xtask binary was built for checkout `{}` (manifest `{}`), and CARGO_MANIFEST_DIR is unset while current directory `{}` is outside any checkout. Change into the target checkout root before invoking `xtask` or `cargo xtask`.",
                    checkout_label(&compiled_canonical).display(),
                    compiled_canonical.display(),
                    current_dir.display(),
                ))
            }
        }
        RepoRootDecision::UseCurrentDir => Ok(canonical_current_dir),
        RepoRootDecision::UseCompiledManifestParent => resolve_repo_root_from(&compiled_canonical),
    }
}

fn resolve_repo_root_from(manifest_dir: &Path) -> Result<PathBuf, String> {
    manifest_dir
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| "xtask manifest has no parent repository directory".to_owned())
}

struct CommandHandlers {
    gate: fn(&Path, &[String]) -> Result<(), String>,
    check: fn(&Path) -> Result<ExitCode, String>,
    isolated_check: fn(&Path, &mut ci_telemetry::CiTelemetryRecorder) -> Result<(), String>,
    fmt_check: fn(&Path) -> Result<(), String>,
    lint: fn(&Path, &mut ci_telemetry::CiTelemetryRecorder) -> Result<(), String>,
    test: fn(&Path, &mut ci_telemetry::CiTelemetryRecorder) -> Result<(), String>,
    docs: fn(&Path) -> Result<(), String>,
    doc_build: fn(&Path) -> Result<(), String>,
    verify: fn(&Path, &[String]) -> Result<(), String>,
    commit_msg: fn(&Path, &[String]) -> Result<(), String>,
    verus: fn(&Path, &mut ci_telemetry::CiTelemetryRecorder) -> Result<(), String>,
    coverage: fn(&Path, &[String], &mut ci_telemetry::CiTelemetryRecorder) -> Result<(), String>,
    dst: fn(&Path, &[String]) -> Result<(), String>,
    dst_canary: fn(&Path, &[String]) -> Result<(), String>,
    dst_cov: fn(&Path, &[String]) -> Result<(), String>,
    dst_mutants: fn(&Path, &[String]) -> Result<(), String>,
    deny: fn(&Path, &mut ci_telemetry::CiTelemetryRecorder) -> Result<(), String>,
    rti: fn(&Path, bool, &[String]) -> Result<ExitCode, String>,
    primitive_audit: fn(&Path, &[String]) -> Result<(), String>,
    merge_pr: fn(&Path, &[String]) -> Result<(), String>,
    ci_fail_fast: fn(&Path, &[String]) -> Result<ExitCode, String>,
    try_reparent: fn(&Path, &[String]) -> Result<(), String>,
    preferences: fn(&Path, &[String]) -> Result<(), String>,
    wt_gc: fn(&Path, &[String]) -> Result<(), String>,
    wt_add: fn(&Path, &[String]) -> Result<(), String>,
}

const LIVE_COMMAND_HANDLERS: CommandHandlers = CommandHandlers {
    gate: gate::run,
    check: runner::run_check,
    isolated_check: runner::run_isolated_check_recorded,
    fmt_check: runner::run_fmt_check,
    lint: runner::run_lint_recorded,
    test: runner::run_test_recorded,
    docs: runner::run_docs,
    doc_build: runner::run_doc_build,
    verify: run_verify,
    commit_msg: commit_msg::run,
    verus: verus_runner::run_verus_recorded,
    coverage: coverage::run_recorded,
    dst: dst::run,
    dst_canary: dst_canary::run,
    dst_cov: dst_cov::run_dst_coverage,
    dst_mutants: dst_mutants::run,
    deny: runner::run_deny_recorded,
    rti: runner::run_rti,
    primitive_audit: primitive_audit::run,
    merge_pr: merge_pr::run,
    ci_fail_fast: ci_fail_fast::run,
    try_reparent: try_reparent::run,
    preferences: preferences::run,
    wt_gc: worktree::run_gc,
    wt_add: worktree::run_add,
};

fn dispatch(cmd: TaskCommand, repo_root: &Path, extra_args: &[String]) -> Result<ExitCode, String> {
    let telemetry_dir = ci_telemetry::telemetry_dir_from_env();
    dispatch_with_telemetry(
        cmd,
        repo_root,
        extra_args,
        &LIVE_COMMAND_HANDLERS,
        telemetry_dir.as_deref(),
    )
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

#[cfg(test)]
fn dispatch_with(
    cmd: TaskCommand,
    repo_root: &Path,
    extra_args: &[String],
    handlers: &CommandHandlers,
) -> Result<ExitCode, String> {
    dispatch_with_telemetry(cmd, repo_root, extra_args, handlers, None)
}

fn dispatch_with_telemetry(
    cmd: TaskCommand,
    repo_root: &Path,
    extra_args: &[String],
    handlers: &CommandHandlers,
    telemetry_dir: Option<&Path>,
) -> Result<ExitCode, String> {
    if !cmd.accepts_extra_args() {
        reject_unexpected_args(cmd, extra_args)?;
    }
    let unit_res = match cmd {
        TaskCommand::Gate => (handlers.gate)(repo_root, extra_args),
        TaskCommand::Check => return (handlers.check)(repo_root),
        TaskCommand::FmtCheck => (handlers.fmt_check)(repo_root),
        TaskCommand::Lint => {
            (handlers.lint)(repo_root, &mut ci_telemetry::CiTelemetryRecorder::disabled())
        }
        TaskCommand::Test => {
            (handlers.test)(repo_root, &mut ci_telemetry::CiTelemetryRecorder::disabled())
        }
        TaskCommand::Docs => (handlers.docs)(repo_root),
        TaskCommand::DocBuild => (handlers.doc_build)(repo_root),
        TaskCommand::Verify => (handlers.verify)(repo_root, extra_args),
        TaskCommand::CommitMsg => (handlers.commit_msg)(repo_root, extra_args),
        TaskCommand::Verus => {
            (handlers.verus)(repo_root, &mut ci_telemetry::CiTelemetryRecorder::disabled())
        }
        TaskCommand::Coverage => {
            let mut recorder =
                ci_telemetry::CiTelemetryRecorder::start(repo_root, "coverage", telemetry_dir)?;
            let res = (handlers.coverage)(repo_root, extra_args, &mut recorder);
            recorder.finish(res)
        }
        TaskCommand::Dst => (handlers.dst)(repo_root, extra_args),
        TaskCommand::DstCanary => (handlers.dst_canary)(repo_root, extra_args),
        TaskCommand::DstCov => (handlers.dst_cov)(repo_root, extra_args),
        TaskCommand::DstMutants => (handlers.dst_mutants)(repo_root, extra_args),
        TaskCommand::Deny => {
            let mut recorder =
                ci_telemetry::CiTelemetryRecorder::start(repo_root, "deny", telemetry_dir)?;
            let res = (handlers.deny)(repo_root, &mut recorder);
            recorder.finish(res)
        }
        TaskCommand::Rti => return (handlers.rti)(repo_root, false, extra_args),
        TaskCommand::RtiAll => return (handlers.rti)(repo_root, true, extra_args),
        TaskCommand::PrimitiveAudit => (handlers.primitive_audit)(repo_root, extra_args),
        TaskCommand::MergePr => (handlers.merge_pr)(repo_root, extra_args),
        TaskCommand::CiFailFast => return (handlers.ci_fail_fast)(repo_root, extra_args),
        TaskCommand::TryReparent => (handlers.try_reparent)(repo_root, extra_args),
        TaskCommand::Preferences => (handlers.preferences)(repo_root, extra_args),
        TaskCommand::WtGc => (handlers.wt_gc)(repo_root, extra_args),
        TaskCommand::WtAdd => (handlers.wt_add)(repo_root, extra_args),
        TaskCommand::Ci => {
            let mut recorder =
                ci_telemetry::CiTelemetryRecorder::start(repo_root, "ci", telemetry_dir)?;
            let res = (|| {
                recorder
                    .record_step("fmt-check", None, None, |_| (handlers.fmt_check)(repo_root))?;
                recorder.record_step("commit-msg", None, None, |_| {
                    (handlers.commit_msg)(repo_root, &[])
                })?;
                recorder.record_step("docs", None, None, |_| (handlers.docs)(repo_root))?;
                recorder
                    .record_step("verify", None, None, |_| (handlers.verify)(repo_root, &[]))?;
                recorder.record_step("lint", None, None, |rec| (handlers.lint)(repo_root, rec))?;
                recorder.record_step("isolated-check", None, None, |rec| {
                    (handlers.isolated_check)(repo_root, rec)
                })?;
                recorder.record_step("test", None, None, |rec| (handlers.test)(repo_root, rec))?;
                recorder
                    .record_step("doc-build", None, None, |_| (handlers.doc_build)(repo_root))?;
                recorder.record_step("verus", None, None, |rec| (handlers.verus)(repo_root, rec))
            })();
            recorder.finish(res)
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

/// Checks to run for `cargo xtask verify`.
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
            "missing value for `--check`; expected `cargo xtask verify [--check <NAME> | --write-ensures]`; valid checks: {}",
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
            "missing value for `--check`; expected `cargo xtask verify [--check <NAME> | --write-ensures]`; valid checks: {}",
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
                    "unsupported verify argument `{single}`; expected `cargo xtask verify [--check <NAME> | --write-ensures]`; valid checks: {}",
                    valid_verify_check_names(),
                ))
            }
        }
        _ => Err(format!(
            "unsupported verify arguments `{}`; expected `cargo xtask verify [--check <NAME> | --write-ensures]`; valid checks: {}",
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
    if extra_args == ["--write-ensures"] {
        return verify_checks::write_ensures_snapshot(repo_root);
    }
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
