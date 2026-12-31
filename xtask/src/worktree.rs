//! Safe worktree garbage-collection reporting/cleanup (`cargo xtask wt-gc`) and
//! Copy-on-Write worktree creation/seeding (`cargo xtask wt-add`).

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use crate::domain::GateKind;
use crate::hygiene::canonical_or_original;
use crate::runner::NullStdinCommand;

/// Monotonic counter for unique atomic staging names during Copy-on-Write seeding.
static SEED_STAGE_COUNTER: AtomicUsize = AtomicUsize::new(0);

/// Default base revision used by `cargo xtask wt-gc` to detect merged worktrees.
const DEFAULT_WT_GC_BASE: &str = "origin/main";

/// Generous timeout (30 min) for removing or CoW-copying large worktree `target/` trees.
const HEAVY_FS_OP_TIMEOUT: Duration = Duration::from_mins(30);

/// Ephemeral subdirectories inside `target/` and `xtask/target/` excluded when
/// seeding a new worktree via Copy-on-Write cloning.
const EXCLUDED_TARGET_SEED_ENTRIES: &[&str] = &["llvm-cov-target", "nextest", "tmp"];

/// Git state paths inside a worktree's gitdir that indicate an active rebase,
/// merge, cherry-pick, revert, bisect, or sequencer operation.
const ACTIVE_GIT_OP_PATHS: &[&str] = &[
    "rebase-merge",
    "rebase-apply",
    "MERGE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
    "sequencer",
];

verin::verus! {
    /// Whether a registered worktree is the primary checkout or a linked worktree.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum WorktreeRole {
        /// Primary repository checkout (first entry in `git worktree list`).
        Primary,
        /// Linked worktree created via `git worktree add`.
        Linked,
    }

    /// Whether Git marks a worktree as locked.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum WorktreeLockState {
        /// Unlocked worktree.
        Unlocked,
        /// Locked worktree (`git worktree lock`).
        Locked,
    }

    /// Physical presence, prunable status, and nesting relationship of a worktree path.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum WorktreePresence {
        /// Worktree path exists on disk, Git metadata is intact, and no other worktree is nested inside it.
        PresentHealthy,
        /// Another registered worktree lies strictly inside this worktree's path; blocked from removal.
        HasNestedWorktree,
        /// Worktree path exists on disk, but Git marks it prunable (e.g., missing `.git`).
        PresentPrunable,
        /// Worktree path is confirmed missing (`NotFound`) on disk.
        MissingOnDisk,
    }

    /// Result of probing live processes whose working directory lies inside a worktree.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum LiveProcessGuard {
        /// Probe succeeded and found no live process inside the worktree.
        NoneFound,
        /// At least one live process (including the current process) holds a CWD inside the worktree.
        ActiveInWorktree,
        /// Process probe failed; callers must fail closed and refuse deletion.
        ProbeFailed,
    }

    /// Cleanliness status of a linked worktree from active-op, index-flag, and `git status` checks.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum WorktreeCleanliness {
        /// No active git ops, no hidden index-flag edits, no dirty/untracked files, only reproducible ignored paths.
        Clean,
        /// Active git op, hidden index flags, uncommitted/untracked files, or non-reproducible ignored files.
        Dirty,
        /// Cleanliness probe failed; callers must fail closed and refuse deletion.
        StatusFailed,
    }

    /// Ancestry and local commit-history status of a worktree `HEAD` against the target base commit.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum WorktreeMergeStatus {
        /// Worktree has distinct local `HEAD` reflog history and its `HEAD` is an ancestor of base.
        MergedIntoBase,
        /// Worktree `HEAD` has never moved from creation (or reflog unavailable); newly created / unstarted.
        Unstarted,
        /// Worktree `HEAD` contains commits not yet merged into base.
        Unmerged,
        /// Worktree has no resolvable `HEAD` or ancestry check failed.
        Unknown,
    }

    /// Safety classification for one registered Git worktree.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum WorktreeDisposition {
        /// Main/primary repository checkout; never removable.
        Primary,
        /// Linked worktree is locked by Git; blocked from removal.
        UnsafeLocked,
        /// Another registered worktree is nested inside this worktree; blocked from removal.
        UnsafeNestedWorktree,
        /// Git marks the worktree prunable (e.g., missing `.git`), but files still exist on disk; blocked from removal.
        UnsafePrunablePresent,
        /// Linked worktree directory is missing on disk and its HEAD is merged into base; report for manual `git worktree prune`.
        PrunableMissing,
        /// A live process has a working directory inside this worktree; blocked from removal.
        UnsafeLiveProcess,
        /// Live-process probe failed; blocked fail-closed from removal.
        UnsafeProcessCheckFailed,
        /// Worktree has uncommitted/untracked/non-reproducible/index-hidden files, active git op, or status failure.
        UnsafeDirty,
        /// Brand-new or unstarted worktree whose `HEAD` has never advanced from creation; kept.
        ActiveUnstarted,
        /// Worktree `HEAD` is unmerged or unknown relative to base; kept as active work.
        ActiveUnmerged,
        /// Linked, unlocked, healthy, non-nested, clean, zero live processes, worked on, and merged into base.
        RemovableMerged,
    }

    impl WorktreeDisposition {
        /// Specification predicate: whether `--apply` may remove this worktree with targeted `git worktree remove`.
        pub(crate) open spec fn spec_is_removable(self) -> bool {
            matches!(self, WorktreeDisposition::RemovableMerged)
        }

        /// Return `true` only when `--apply` is permitted to remove this worktree.
        #[inline]
        #[must_use]
        pub(crate) const fn is_removable(self) -> (out: bool)
            ensures
                out == self.spec_is_removable(),
        {
            matches!(self, Self::RemovableMerged)
        }
    }

    /// Specification safety classifier for a single Git worktree.
    pub(crate) open spec fn spec_classify_worktree(
        role: WorktreeRole,
        lock: WorktreeLockState,
        presence: WorktreePresence,
        process_guard: LiveProcessGuard,
        cleanliness: WorktreeCleanliness,
        merge_status: WorktreeMergeStatus,
    ) -> WorktreeDisposition {
        match role {
            WorktreeRole::Primary => WorktreeDisposition::Primary,
            WorktreeRole::Linked => match lock {
                WorktreeLockState::Locked => WorktreeDisposition::UnsafeLocked,
                WorktreeLockState::Unlocked => match presence {
                    WorktreePresence::MissingOnDisk => match merge_status {
                        WorktreeMergeStatus::MergedIntoBase => WorktreeDisposition::PrunableMissing,
                        WorktreeMergeStatus::Unstarted => WorktreeDisposition::ActiveUnstarted,
                        WorktreeMergeStatus::Unmerged | WorktreeMergeStatus::Unknown => {
                            WorktreeDisposition::ActiveUnmerged
                        }
                    },
                    WorktreePresence::HasNestedWorktree => {
                        WorktreeDisposition::UnsafeNestedWorktree
                    }
                    WorktreePresence::PresentPrunable => WorktreeDisposition::UnsafePrunablePresent,
                    WorktreePresence::PresentHealthy => match process_guard {
                        LiveProcessGuard::ActiveInWorktree => {
                            WorktreeDisposition::UnsafeLiveProcess
                        }
                        LiveProcessGuard::ProbeFailed => {
                            WorktreeDisposition::UnsafeProcessCheckFailed
                        }
                        LiveProcessGuard::NoneFound => match cleanliness {
                            WorktreeCleanliness::Dirty | WorktreeCleanliness::StatusFailed => {
                                WorktreeDisposition::UnsafeDirty
                            }
                            WorktreeCleanliness::Clean => match merge_status {
                                WorktreeMergeStatus::MergedIntoBase => {
                                    WorktreeDisposition::RemovableMerged
                                }
                                WorktreeMergeStatus::Unstarted => {
                                    WorktreeDisposition::ActiveUnstarted
                                }
                                WorktreeMergeStatus::Unmerged | WorktreeMergeStatus::Unknown => {
                                    WorktreeDisposition::ActiveUnmerged
                                }
                            },
                        },
                    },
                },
            },
        }
    }

    /// Classify a worktree fail-closed against all safety guards before reporting or `--apply`.
    #[inline]
    #[must_use]
    pub(crate) const fn classify_worktree(
        role: WorktreeRole,
        lock: WorktreeLockState,
        presence: WorktreePresence,
        process_guard: LiveProcessGuard,
        cleanliness: WorktreeCleanliness,
        merge_status: WorktreeMergeStatus,
    ) -> (out: WorktreeDisposition)
        ensures
            out == spec_classify_worktree(
                role,
                lock,
                presence,
                process_guard,
                cleanliness,
                merge_status,
            ),
            (role == WorktreeRole::Primary) ==> !out.spec_is_removable(),
            (lock == WorktreeLockState::Locked) ==> !out.spec_is_removable(),
            (presence != WorktreePresence::PresentHealthy) ==> !out.spec_is_removable(),
            (process_guard != LiveProcessGuard::NoneFound) ==> !out.spec_is_removable(),
            (cleanliness != WorktreeCleanliness::Clean) ==> !out.spec_is_removable(),
            (merge_status != WorktreeMergeStatus::MergedIntoBase) ==> !out.spec_is_removable(),
            out.spec_is_removable()
                <==> (role == WorktreeRole::Linked
                    && lock == WorktreeLockState::Unlocked
                    && presence == WorktreePresence::PresentHealthy
                    && process_guard == LiveProcessGuard::NoneFound
                    && cleanliness == WorktreeCleanliness::Clean
                    && merge_status == WorktreeMergeStatus::MergedIntoBase),
    {
        match role {
            WorktreeRole::Primary => WorktreeDisposition::Primary,
            WorktreeRole::Linked => match lock {
                WorktreeLockState::Locked => WorktreeDisposition::UnsafeLocked,
                WorktreeLockState::Unlocked => match presence {
                    WorktreePresence::MissingOnDisk => match merge_status {
                        WorktreeMergeStatus::MergedIntoBase => WorktreeDisposition::PrunableMissing,
                        WorktreeMergeStatus::Unstarted => WorktreeDisposition::ActiveUnstarted,
                        WorktreeMergeStatus::Unmerged | WorktreeMergeStatus::Unknown => {
                            WorktreeDisposition::ActiveUnmerged
                        }
                    },
                    WorktreePresence::HasNestedWorktree => {
                        WorktreeDisposition::UnsafeNestedWorktree
                    }
                    WorktreePresence::PresentPrunable => WorktreeDisposition::UnsafePrunablePresent,
                    WorktreePresence::PresentHealthy => match process_guard {
                        LiveProcessGuard::ActiveInWorktree => {
                            WorktreeDisposition::UnsafeLiveProcess
                        }
                        LiveProcessGuard::ProbeFailed => {
                            WorktreeDisposition::UnsafeProcessCheckFailed
                        }
                        LiveProcessGuard::NoneFound => match cleanliness {
                            WorktreeCleanliness::Dirty | WorktreeCleanliness::StatusFailed => {
                                WorktreeDisposition::UnsafeDirty
                            }
                            WorktreeCleanliness::Clean => match merge_status {
                                WorktreeMergeStatus::MergedIntoBase => {
                                    WorktreeDisposition::RemovableMerged
                                }
                                WorktreeMergeStatus::Unstarted => {
                                    WorktreeDisposition::ActiveUnstarted
                                }
                                WorktreeMergeStatus::Unmerged | WorktreeMergeStatus::Unknown => {
                                    WorktreeDisposition::ActiveUnmerged
                                }
                            },
                        },
                    },
                },
            },
        }
    }

    /// Prove that primary, locked, nested, prunable, or missing worktrees are never removable.
    proof fn lemma_protected_or_nested_worktree_is_never_removable(
        role: WorktreeRole,
        lock: WorktreeLockState,
        presence: WorktreePresence,
        process_guard: LiveProcessGuard,
        cleanliness: WorktreeCleanliness,
        merge_status: WorktreeMergeStatus,
    )
        requires
            role == WorktreeRole::Primary
                || lock == WorktreeLockState::Locked
                || presence != WorktreePresence::PresentHealthy,
        ensures
            !spec_classify_worktree(role, lock, presence, process_guard, cleanliness, merge_status)
                .spec_is_removable(),
    {
    }

    /// Prove that live-process, failed-probe, dirty, unstarted, or unmerged worktrees are never removable.
    proof fn lemma_unsafe_unstarted_or_unmerged_worktree_is_never_removable(
        role: WorktreeRole,
        lock: WorktreeLockState,
        presence: WorktreePresence,
        process_guard: LiveProcessGuard,
        cleanliness: WorktreeCleanliness,
        merge_status: WorktreeMergeStatus,
    )
        requires
            process_guard != LiveProcessGuard::NoneFound
                || cleanliness != WorktreeCleanliness::Clean
                || merge_status != WorktreeMergeStatus::MergedIntoBase,
        ensures
            !spec_classify_worktree(role, lock, presence, process_guard, cleanliness, merge_status)
                .spec_is_removable(),
    {
    }
}

impl WorktreeDisposition {
    #[must_use]
    const fn wire_name(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::UnsafeLocked => "unsafe_locked",
            Self::UnsafeNestedWorktree => "unsafe_nested_worktree",
            Self::UnsafePrunablePresent => "unsafe_prunable_present",
            Self::PrunableMissing => "prunable_missing",
            Self::UnsafeLiveProcess => "unsafe_live_process",
            Self::UnsafeProcessCheckFailed => "unsafe_process_check_failed",
            Self::UnsafeDirty => "unsafe_dirty",
            Self::ActiveUnstarted => "active_unstarted",
            Self::ActiveUnmerged => "active_unmerged",
            Self::RemovableMerged => "removable_merged",
        }
    }

    #[must_use]
    const fn reason(self) -> &'static str {
        match self {
            Self::Primary => "primary repository checkout",
            Self::UnsafeLocked => "worktree is locked",
            Self::UnsafeNestedWorktree => "another registered worktree is nested inside this path",
            Self::UnsafePrunablePresent => {
                "git metadata broken/prunable while directory still exists"
            }
            Self::PrunableMissing => {
                "directory missing on disk and merged (remove individually with `git worktree remove <path>` after verifying detached reflogs)"
            }
            Self::UnsafeLiveProcess => "live process CWD is inside worktree",
            Self::UnsafeProcessCheckFailed => "live-process safety check failed",
            Self::UnsafeDirty => {
                "dirty, untracked, non-reproducible ignored, index-flagged, or active git op"
            }
            Self::ActiveUnstarted => "no work-creating commit in worktree HEAD reflog",
            Self::ActiveUnmerged => "HEAD or detached reflog commit not merged into base",
            Self::RemovableMerged => {
                "clean, unlocked, no live processes, worked on, merged into base"
            }
        }
    }
}

/// Parsed options for `cargo xtask wt-gc`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WtGcConfig {
    base_rev: String,
    json: bool,
    apply: bool,
}

/// Target branch or detached-HEAD mode for `cargo xtask wt-add`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WtAddMode {
    NewBranch { branch: String, base: Option<String> },
    ExistingBranch { branch: String },
    Detach { base: Option<String> },
}

/// Parsed options for `cargo xtask wt-add`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WtAddConfig {
    dest_path: PathBuf,
    mode: WtAddMode,
    seed_from: Option<PathBuf>,
    no_seed: bool,
}

/// One parsed entry from `git worktree list --porcelain -z`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeListEntry {
    path: PathBuf,
    head_sha: Option<String>,
    branch: Option<String>,
    is_locked: bool,
    is_prunable: bool,
}

/// Inspected status and footprint of a single worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorktreeAuditEntry {
    path: PathBuf,
    head_sha: Option<String>,
    branch: Option<String>,
    disposition: WorktreeDisposition,
    target_bytes: u64,
}

/// Complete audit report produced by `cargo xtask wt-gc`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WtGcReport {
    base_rev: String,
    base_sha: String,
    live_process_probe_error: Option<String>,
    entries: Vec<WorktreeAuditEntry>,
    linked_count: usize,
    removable_count: usize,
    prunable_missing_count: usize,
    linked_target_bytes: u64,
    reclaimable_target_bytes: u64,
    applied: bool,
    removed_paths: Vec<PathBuf>,
    skipped_changed_paths: Vec<PathBuf>,
    apply_errors: Vec<String>,
}

/// Result summary for `cargo xtask wt-add` Copy-on-Write seeding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SeedOutcome {
    seeded: Vec<String>,
    warnings: Vec<String>,
}

fn git_command(repo_root: &Path, git_program: &OsStr) -> NullStdinCommand {
    NullStdinCommand::new(git_program, GateKind::LocalHelper)
        .arg("-C")
        .arg(repo_root)
        .args(["-c", "advice.graftFileDeprecated=false"])
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
}

fn take_flag_value<'a>(args: &'a [String], idx: usize, flag: &str) -> Result<&'a str, String> {
    let Some(raw) = args.get(idx + 1) else {
        return Err(format!("`{flag}` requires a value"));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err(format!("invalid value `{raw}` for `{flag}`"));
    }
    Ok(trimmed)
}

fn parse_wt_gc_args(extra_args: &[String]) -> Result<WtGcConfig, String> {
    let mut base_rev: Option<String> = None;
    let mut json = false;
    let mut apply = false;
    let mut idx = 0usize;
    while idx < extra_args.len() {
        match extra_args[idx].as_str() {
            "--base" => {
                if base_rev.is_some() {
                    return Err("duplicate `--base` argument".to_owned());
                }
                base_rev = Some(take_flag_value(extra_args, idx, "--base")?.to_owned());
                idx += 2;
            }
            "--json" => {
                json = true;
                idx += 1;
            }
            "--apply" => {
                apply = true;
                idx += 1;
            }
            other => {
                return Err(format!(
                    "unsupported wt-gc argument `{other}`; expected `[--base <REV>] [--json] [--apply]`"
                ));
            }
        }
    }
    Ok(WtGcConfig {
        base_rev: base_rev.unwrap_or_else(|| DEFAULT_WT_GC_BASE.to_owned()),
        json,
        apply,
    })
}

fn parse_wt_add_args(extra_args: &[String]) -> Result<WtAddConfig, String> {
    let mut dest_path: Option<PathBuf> = None;
    let mut new_branch: Option<String> = None;
    let mut existing_branch: Option<String> = None;
    let mut detach = false;
    let mut base: Option<String> = None;
    let mut seed_from: Option<PathBuf> = None;
    let mut no_seed = false;

    let mut idx = 0usize;
    while idx < extra_args.len() {
        let arg = extra_args[idx].as_str();
        match arg {
            "--branch" => {
                if new_branch.is_some() {
                    return Err("duplicate `--branch` argument".to_owned());
                }
                new_branch = Some(take_flag_value(extra_args, idx, "--branch")?.to_owned());
                idx += 2;
            }
            "--existing" => {
                if existing_branch.is_some() {
                    return Err("duplicate `--existing` argument".to_owned());
                }
                existing_branch = Some(take_flag_value(extra_args, idx, "--existing")?.to_owned());
                idx += 2;
            }
            "--detach" => {
                detach = true;
                idx += 1;
            }
            "--base" => {
                if base.is_some() {
                    return Err("duplicate `--base` argument".to_owned());
                }
                base = Some(take_flag_value(extra_args, idx, "--base")?.to_owned());
                idx += 2;
            }
            "--from" => {
                if seed_from.is_some() {
                    return Err("duplicate `--from` argument".to_owned());
                }
                seed_from = Some(PathBuf::from(take_flag_value(extra_args, idx, "--from")?));
                idx += 2;
            }
            "--no-seed" => {
                no_seed = true;
                idx += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!(
                    "unsupported wt-add argument `{other}`; expected `<PATH> (--branch <NEW> | --existing <BRANCH> | --detach) [--base <REV>] [--from <DIR>] [--no-seed]`"
                ));
            }
            positional => {
                let trimmed = positional.trim();
                if trimmed.is_empty() || dest_path.is_some() {
                    return Err(format!("unexpected positional argument `{positional}`"));
                }
                dest_path = Some(PathBuf::from(trimmed));
                idx += 1;
            }
        }
    }

    let Some(dest_path) = dest_path else {
        return Err("wt-add requires a destination `<PATH>`".to_owned());
    };
    let mode_count = usize::from(new_branch.is_some())
        + usize::from(existing_branch.is_some())
        + usize::from(detach);
    if mode_count != 1 {
        return Err(
            "wt-add requires exactly one of `--branch <NEW>`, `--existing <BRANCH>`, or `--detach`"
                .to_owned(),
        );
    }
    let mode = if let Some(branch) = new_branch {
        WtAddMode::NewBranch { branch, base }
    } else if let Some(branch) = existing_branch {
        if base.is_some() {
            return Err("`--base` cannot be combined with `--existing`".to_owned());
        }
        WtAddMode::ExistingBranch { branch }
    } else {
        WtAddMode::Detach { base }
    };

    Ok(WtAddConfig { dest_path, mode, seed_from, no_seed })
}

fn finish_worktree_stanza(
    entries: &mut Vec<WorktreeListEntry>,
    current: &mut Option<WorktreeListEntry>,
) {
    if let Some(entry) = current.take() {
        entries.push(entry);
    }
}

fn parse_worktree_list_porcelain_z(raw_stdout: &[u8]) -> Result<Vec<WorktreeListEntry>, String> {
    let stdout = std::str::from_utf8(raw_stdout)
        .map_err(|err| format!("`git worktree list --porcelain -z` was not valid UTF-8: {err}"))?;
    let mut entries = Vec::new();
    let mut current: Option<WorktreeListEntry> = None;

    for token in stdout.split('\0') {
        if token.is_empty() {
            finish_worktree_stanza(&mut entries, &mut current);
            continue;
        }
        if let Some(path_str) = token.strip_prefix("worktree ") {
            finish_worktree_stanza(&mut entries, &mut current);
            current = Some(WorktreeListEntry {
                path: PathBuf::from(path_str),
                head_sha: None,
                branch: None,
                is_locked: false,
                is_prunable: false,
            });
            continue;
        }
        let Some(entry) = current.as_mut() else {
            return Err(format!(
                "malformed `git worktree list --porcelain -z` token `{token}` before `worktree <path>`"
            ));
        };
        if let Some(sha) = token.strip_prefix("HEAD ") {
            entry.head_sha = Some(sha.to_owned());
        } else if let Some(branch) = token.strip_prefix("branch ") {
            entry.branch = Some(branch.strip_prefix("refs/heads/").unwrap_or(branch).to_owned());
        } else if token == "locked" || token.starts_with("locked ") {
            entry.is_locked = true;
        } else if token == "prunable" || token.starts_with("prunable ") {
            entry.is_prunable = true;
        }
    }
    finish_worktree_stanza(&mut entries, &mut current);
    Ok(entries)
}

fn list_worktrees_with(
    repo_root: &Path,
    git_program: &OsStr,
) -> Result<Vec<WorktreeListEntry>, String> {
    let output = git_command(repo_root, git_program)
        .args(["worktree", "list", "--porcelain", "-z"])
        .run_output("failed to run `git worktree list --porcelain -z`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git worktree list` failed: {}", stderr.trim()));
    }
    parse_worktree_list_porcelain_z(&output.stdout)
}

fn resolve_base_commit_with(
    repo_root: &Path,
    base_rev: &str,
    git_program: &OsStr,
) -> Result<String, String> {
    let target = format!("{base_rev}^{{commit}}");
    let output = git_command(repo_root, git_program)
        .args(["rev-parse", "--verify", "--quiet", &target])
        .run_output(&format!("failed to resolve base revision `{base_rev}`"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("base revision `{base_rev}` could not be resolved: {}", stderr.trim()));
    }
    let sha = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if sha.is_empty() {
        return Err(format!("base revision `{base_rev}` resolved to empty SHA"));
    }
    Ok(sha)
}

fn worktree_path_exists(path: &Path) -> bool {
    !matches!(fs::symlink_metadata(path), Err(err) if err.kind() == io::ErrorKind::NotFound)
}

fn worktree_contains_nested_worktree(candidate: &Path, all_canonical: &[PathBuf]) -> bool {
    let self_canon = canonical_or_original(candidate);
    all_canonical.iter().any(|other| other != &self_canon && other.starts_with(&self_canon))
}

fn regular_files_have_identical_bytes(a: &Path, b: &Path) -> bool {
    let Ok(meta_a) = fs::symlink_metadata(a) else {
        return false;
    };
    let Ok(meta_b) = fs::symlink_metadata(b) else {
        return false;
    };
    if !meta_a.is_file() || !meta_b.is_file() || meta_a.len() != meta_b.len() {
        return false;
    }
    matches!((fs::read(a), fs::read(b)), (Ok(bytes_a), Ok(bytes_b)) if bytes_a == bytes_b)
}

fn inspect_dir_entries_for_git_marker(
    entries: &mut dyn Iterator<Item = io::Result<(std::ffi::OsString, PathBuf)>>,
    stack: &mut Vec<PathBuf>,
) -> bool {
    let mut has_head = false;
    let mut has_objects = false;
    let mut has_refs = false;
    for entry in entries {
        let Ok((file_name, path)) = entry else {
            return true;
        };
        if file_name == OsStr::new(".git") {
            return true;
        }
        let Ok(entry_meta) = fs::symlink_metadata(&path) else {
            return true;
        };
        // Bare repositories using `core.preferSymlinkRefs` store `HEAD` as a symlink.
        if (entry_meta.is_file() || entry_meta.file_type().is_symlink())
            && file_name == OsStr::new("HEAD")
        {
            has_head = true;
        } else if entry_meta.is_dir() {
            if file_name == OsStr::new("objects") {
                has_objects = true;
            } else if file_name == OsStr::new("refs") {
                has_refs = true;
            }
            stack.push(path);
        }
    }
    has_head && has_objects && has_refs
}

fn dir_contains_git_marker(root: &Path) -> bool {
    match fs::symlink_metadata(root) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return false,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return false,
        Err(_) => return true,
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            return true;
        };
        let mut mapped = read_dir.map(|res| res.map(|entry| (entry.file_name(), entry.path())));
        if inspect_dir_entries_for_git_marker(&mut mapped, &mut stack) {
            return true;
        }
    }
    false
}

fn is_reproducible_ignored_path(rel_path: &str, primary_root: &Path, wt_root: &Path) -> bool {
    let trimmed = rel_path.trim_end_matches('/');
    if matches!(trimmed, "target" | "xtask/target" | ".tools")
        || trimmed.starts_with("target/")
        || trimmed.starts_with("xtask/target/")
        || trimmed.starts_with(".tools/")
    {
        return !dir_contains_git_marker(&wt_root.join(trimmed));
    }
    if matches!(trimmed, ".env" | ".env.local") {
        return regular_files_have_identical_bytes(
            &primary_root.join(trimmed),
            &wt_root.join(trimmed),
        );
    }
    false
}

fn classify_git_status_porcelain_z(
    raw_stdout: &[u8],
    primary_root: &Path,
    wt_root: &Path,
) -> WorktreeCleanliness {
    let Ok(stdout) = std::str::from_utf8(raw_stdout) else {
        return WorktreeCleanliness::StatusFailed;
    };
    for record in stdout.split('\0') {
        if record.is_empty() {
            continue;
        }
        let Some(ignored_path) = record.strip_prefix("!! ") else {
            return WorktreeCleanliness::Dirty;
        };
        if !is_reproducible_ignored_path(ignored_path, primary_root, wt_root) {
            return WorktreeCleanliness::Dirty;
        }
    }
    WorktreeCleanliness::Clean
}

fn classify_ls_files_v_z(raw_stdout: &[u8], wt_root: &Path) -> WorktreeCleanliness {
    let Ok(stdout) = std::str::from_utf8(raw_stdout) else {
        return WorktreeCleanliness::StatusFailed;
    };
    for record in stdout.split('\0') {
        if record.is_empty() {
            continue;
        }
        let Some((tag, rel_path)) = record.split_once(' ') else {
            return WorktreeCleanliness::StatusFailed;
        };
        let Some(&tag_byte) = tag.as_bytes().first() else {
            return WorktreeCleanliness::StatusFailed;
        };
        // Lowercase tag marks `--assume-unchanged`; `S` marks `--skip-worktree`.
        if tag_byte.is_ascii_lowercase()
            || (tag_byte == b'S' && worktree_path_exists(&wt_root.join(rel_path)))
        {
            return WorktreeCleanliness::Dirty;
        }
    }
    WorktreeCleanliness::Clean
}

fn check_active_git_operations_with(wt_path: &Path, git_program: &OsStr) -> WorktreeCleanliness {
    let mut cmd = git_command(wt_path, git_program).arg("rev-parse");
    for state_name in ACTIVE_GIT_OP_PATHS {
        cmd = cmd.args(["--git-path", state_name]);
    }
    let Ok(output) = cmd.run_output("failed to run `git rev-parse --git-path`") else {
        return WorktreeCleanliness::StatusFailed;
    };
    if !output.status.success() {
        return WorktreeCleanliness::StatusFailed;
    }
    let Ok(stdout) = std::str::from_utf8(&output.stdout) else {
        return WorktreeCleanliness::StatusFailed;
    };
    let paths: Vec<&str> = stdout.lines().filter(|line| !line.is_empty()).collect();
    if paths.len() != ACTIVE_GIT_OP_PATHS.len() {
        return WorktreeCleanliness::StatusFailed;
    }
    for raw_path in paths {
        let candidate = Path::new(raw_path);
        let full =
            if candidate.is_absolute() { candidate.to_path_buf() } else { wt_path.join(candidate) };
        if worktree_path_exists(&full) {
            return WorktreeCleanliness::Dirty;
        }
    }
    WorktreeCleanliness::Clean
}

fn check_hidden_index_flags_with(wt_path: &Path, git_program: &OsStr) -> WorktreeCleanliness {
    let Ok(output) = git_command(wt_path, git_program)
        .args(["--no-optional-locks", "ls-files", "-v", "-z"])
        .run_output("failed to run `git ls-files -v -z`")
    else {
        return WorktreeCleanliness::StatusFailed;
    };
    if !output.status.success() {
        return WorktreeCleanliness::StatusFailed;
    }
    classify_ls_files_v_z(&output.stdout, wt_path)
}

fn check_git_status_cleanliness_with(
    primary_root: &Path,
    wt_path: &Path,
    git_program: &OsStr,
) -> WorktreeCleanliness {
    let Ok(output) = git_command(wt_path, git_program)
        .args([
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
            "--ignored=matching",
        ])
        .run_output("failed to run `git status --porcelain=v1`")
    else {
        return WorktreeCleanliness::StatusFailed;
    };
    if !output.status.success() {
        return WorktreeCleanliness::StatusFailed;
    }
    classify_git_status_porcelain_z(&output.stdout, primary_root, wt_path)
}

fn check_worktree_cleanliness_with(
    primary_root: &Path,
    wt_path: &Path,
    git_program: &OsStr,
) -> WorktreeCleanliness {
    let op_state = check_active_git_operations_with(wt_path, git_program);
    if op_state != WorktreeCleanliness::Clean {
        return op_state;
    }
    let index_state = check_hidden_index_flags_with(wt_path, git_program);
    if index_state != WorktreeCleanliness::Clean {
        return index_state;
    }
    check_git_status_cleanliness_with(primary_root, wt_path, git_program)
}

/// Git reflog subject prefixes that indicate real work was created in the
/// worktree (rather than merely resetting, fast-forwarding, or rebasing an
/// unstarted checkout onto a newer base).
const WORK_CREATING_REFLOG_PREFIXES: &[&str] = &[
    "commit:",
    "commit (",
    "cherry-pick:",
    "revert:",
    "rebase (pick):",
    "rebase (squash):",
    "rebase (fixup):",
    "rebase (reword):",
];

fn is_full_hex_oid(raw: &str) -> bool {
    raw.len() == 40 && raw.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_work_creating_reflog_subject(subject: &str) -> bool {
    let trimmed = subject.trim();
    if trimmed.to_ascii_lowercase().ends_with(": fast-forward") {
        return false;
    }
    if WORK_CREATING_REFLOG_PREFIXES.iter().any(|prefix| trimmed.starts_with(prefix)) {
        return true;
    }
    trimmed.starts_with("merge ")
}

fn parse_head_reflog_z(raw_stdout: &[u8]) -> Result<Vec<(String, String)>, ()> {
    let stdout = std::str::from_utf8(raw_stdout).map_err(|_| ())?;
    let mut entries = Vec::new();
    for record in stdout.split('\0') {
        if record.is_empty() {
            continue;
        }
        let Some((oid_raw, subject)) = record.split_once('\x1f') else {
            return Err(());
        };
        let oid = oid_raw.trim();
        if !is_full_hex_oid(oid) {
            return Err(());
        }
        entries.push((oid.to_ascii_lowercase(), subject.to_owned()));
    }
    if entries.is_empty() {
        return Err(());
    }
    Ok(entries)
}

fn read_branch_reflog_oids_with(
    repo_root: &Path,
    branch: &str,
    git_program: &OsStr,
) -> BTreeSet<String> {
    let full_ref = format!("refs/heads/{branch}");
    let Ok(output) = git_command(repo_root, git_program)
        .args(["--no-optional-locks", "log", "-g", "--no-show-signature", "--format=%H"])
        .arg(&full_ref)
        .arg("--")
        .run_output("failed to read branch reflog")
    else {
        return BTreeSet::new();
    };
    if !output.status.success() {
        return BTreeSet::new();
    }
    let Ok(stdout) = std::str::from_utf8(&output.stdout) else {
        return BTreeSet::new();
    };
    stdout
        .lines()
        .map(str::trim)
        .filter(|line| is_full_hex_oid(line))
        .map(str::to_ascii_lowercase)
        .collect()
}

fn is_commit_ancestor_with(
    repo_root: &Path,
    ancestor: &str,
    descendant: &str,
    git_program: &OsStr,
) -> Option<bool> {
    let output = git_command(repo_root, git_program)
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .run_output("failed to run `git merge-base --is-ancestor`")
        .ok()?;
    match output.status.code() {
        Some(0) => Some(true),
        Some(1) => Some(false),
        _ => None,
    }
}

fn is_commit_reachable_from_shared_ref_with(
    repo_root: &Path,
    oid: &str,
    git_program: &OsStr,
) -> Result<bool, ()> {
    let output = git_command(repo_root, git_program)
        .args([
            "--no-optional-locks",
            "for-each-ref",
            "--count=1",
            "--contains",
            oid,
            "refs/heads",
            "refs/tags",
            "refs/remotes",
        ])
        .run_output("failed to run `git for-each-ref --contains`")
        .map_err(|_| ())?;
    if !output.status.success() {
        return Err(());
    }
    Ok(!output.stdout.iter().all(u8::is_ascii_whitespace))
}

fn read_worktree_head_reflog_bytes_with(wt_path: &Path, git_program: &OsStr) -> Option<Vec<u8>> {
    let output = git_command(wt_path, git_program)
        .args([
            "--no-optional-locks",
            "log",
            "-g",
            "--no-show-signature",
            "-z",
            "--format=%H%x1f%gs",
            "HEAD",
        ])
        .run_output("failed to read worktree HEAD reflog")
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(output.stdout)
}

fn verify_worktree_head_reflog_with(
    repo_root: &Path,
    wt_path: &Path,
    head_sha: &str,
    branch: Option<&str>,
    base_sha: &str,
    base_is_durable: bool,
    git_program: &OsStr,
) -> WorktreeMergeStatus {
    let Some(raw_reflog) = read_worktree_head_reflog_bytes_with(wt_path, git_program) else {
        return WorktreeMergeStatus::Unknown;
    };
    let Ok(entries) = parse_head_reflog_z(&raw_reflog) else {
        return WorktreeMergeStatus::Unknown;
    };

    let branch_oids =
        branch.map_or_default(|name| read_branch_reflog_oids_with(repo_root, name, git_program));
    let unique_oids: BTreeSet<&str> = entries.iter().map(|(oid, _)| oid.as_str()).collect();
    for oid in unique_oids {
        if branch_oids.contains(oid) {
            continue;
        }
        if base_is_durable {
            if oid == head_sha {
                continue;
            }
            match is_commit_ancestor_with(repo_root, oid, base_sha, git_program) {
                Some(true) => continue,
                Some(false) => {}
                None => return WorktreeMergeStatus::Unknown,
            }
        }
        match is_commit_reachable_from_shared_ref_with(repo_root, oid, git_program) {
            Ok(true) => {}
            Ok(false) => return WorktreeMergeStatus::Unmerged,
            Err(()) => return WorktreeMergeStatus::Unknown,
        }
    }

    if entries.iter().any(|(_, subject)| is_work_creating_reflog_subject(subject)) {
        WorktreeMergeStatus::MergedIntoBase
    } else {
        WorktreeMergeStatus::Unstarted
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper carries worktree git identity, base durability, and test git program seam"
)]
fn check_worktree_merged_with(
    repo_root: &Path,
    wt_path: &Path,
    path_exists: bool,
    head_sha: Option<&str>,
    branch: Option<&str>,
    base_sha: &str,
    base_is_durable: bool,
    git_program: &OsStr,
) -> WorktreeMergeStatus {
    let Some(head_sha) = head_sha else {
        return WorktreeMergeStatus::Unknown;
    };
    match is_commit_ancestor_with(repo_root, head_sha, base_sha, git_program) {
        Some(true) => {
            if path_exists {
                verify_worktree_head_reflog_with(
                    repo_root,
                    wt_path,
                    head_sha,
                    branch,
                    base_sha,
                    base_is_durable,
                    git_program,
                )
            } else if base_is_durable
                || is_commit_reachable_from_shared_ref_with(repo_root, head_sha, git_program)
                    .unwrap_or(false)
            {
                WorktreeMergeStatus::MergedIntoBase
            } else {
                WorktreeMergeStatus::Unmerged
            }
        }
        Some(false) => WorktreeMergeStatus::Unmerged,
        None => WorktreeMergeStatus::Unknown,
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), cfg(test))]
fn decode_hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), cfg(test))]
fn decode_lsof_path_bytes(raw: &[u8]) -> Result<PathBuf, String> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt as _;

    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while i < raw.len() {
        if raw[i] != b'\\' {
            out.push(raw[i]);
            i += 1;
            continue;
        }
        let next = raw.get(i + 1).copied();
        if next == Some(b'\\') {
            out.push(b'\\');
            i += 2;
        } else if next == Some(b'x')
            && let Some(&hi) = raw.get(i + 2)
            && let Some(&lo) = raw.get(i + 3)
            && let Some(hi_val) = decode_hex_nibble(hi)
            && let Some(lo_val) = decode_hex_nibble(lo)
        {
            out.push((hi_val << 4) | lo_val);
            i += 4;
        } else {
            return Err(format!(
                "`lsof` emitted unsupported escaped path `{}`",
                String::from_utf8_lossy(raw)
            ));
        }
    }
    Ok(PathBuf::from(OsString::from_vec(out)))
}

#[cfg(unix)]
#[cfg_attr(not(target_os = "macos"), cfg(test))]
fn parse_lsof_cwd_output(raw: &[u8]) -> Result<Vec<PathBuf>, String> {
    let mut paths = Vec::new();
    for line in raw.split(|&b| b == b'\n') {
        let trimmed = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(rest) = trimmed.strip_prefix(b"n")
            && !rest.is_empty()
        {
            paths.push(decode_lsof_path_bytes(rest)?);
        }
    }
    Ok(paths)
}

#[cfg_attr(not(target_os = "linux"), cfg(test))]
fn collect_proc_cwd_paths_in(proc_root: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = fs::read_dir(proc_root)
        .map_err(|err| format!("failed to read `{}`: {err}", proc_root.display()))?;
    let mut cwds = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
            continue;
        }
        let pid_dir = entry.path();
        match fs::read_link(pid_dir.join("cwd")) {
            Ok(target) => cwds.push(target),
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                ) => {}
            Err(err) => {
                return Err(format!(
                    "failed to read live process cwd `{}`: {err}",
                    pid_dir.display()
                ));
            }
        }
    }
    if cwds.is_empty() {
        return Err(format!(
            "live-process CWD probe found no readable process CWDs in `{}`",
            proc_root.display()
        ));
    }
    Ok(cwds)
}

#[cfg(target_os = "macos")]
fn probe_live_process_cwds_macos_with(lsof_program: &OsStr) -> Result<Vec<PathBuf>, String> {
    let output = NullStdinCommand::new(lsof_program, GateKind::LocalHelper)
        .env("LC_ALL", "UTF-8")
        .args(["-w", "-a", "-d", "cwd", "-F", "n"])
        .run_output("failed to run `lsof` for live-process CWD safety check")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`lsof` live-process check failed: {}", stderr.trim()));
    }
    parse_lsof_cwd_output(&output.stdout)
}

#[cfg(target_os = "macos")]
fn probe_live_process_cwds_os() -> Result<Vec<PathBuf>, String> {
    probe_live_process_cwds_macos_with(OsStr::new("lsof"))
}

#[cfg(target_os = "linux")]
fn probe_live_process_cwds_os() -> Result<Vec<PathBuf>, String> {
    collect_proc_cwd_paths_in(Path::new("/proc"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn probe_live_process_cwds_os() -> Result<Vec<PathBuf>, String> {
    Err("live-process CWD safety probe is unsupported on this platform".to_owned())
}

fn collect_canonical_live_cwds(
    current_dir: Option<&Path>,
    active_root: Option<&Path>,
    probe: &dyn Fn() -> Result<Vec<PathBuf>, String>,
) -> Result<Vec<PathBuf>, String> {
    let mut raw = probe()?;
    if let Some(dir) = current_dir {
        raw.push(dir.to_path_buf());
    }
    if let Some(root) = active_root {
        raw.push(root.to_path_buf());
    }
    Ok(raw.into_iter().map(|path| canonical_or_original(&path)).collect())
}

fn worktree_has_live_process(worktree_path: &Path, live_cwds: &[PathBuf]) -> bool {
    let canonical_wt = canonical_or_original(worktree_path);
    live_cwds.iter().any(|cwd| cwd.starts_with(&canonical_wt))
}

fn dir_size_bytes(root: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(root) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            let path = entry.path();
            let size = fs::symlink_metadata(&path).map_or(0, |entry_meta| {
                if entry_meta.is_file() {
                    entry_meta.len()
                } else {
                    if entry_meta.is_dir() {
                        stack.push(path);
                    }
                    0
                }
            });
            total = total.saturating_add(size);
        }
    }
    total
}

fn measure_worktree_target_bytes(wt_path: &Path) -> u64 {
    dir_size_bytes(&wt_path.join("target"))
        .saturating_add(dir_size_bytes(&wt_path.join("xtask/target")))
}

fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
    const GIB: u64 = 1024 * MIB;
    #[expect(clippy::cast_precision_loss, reason = "human-readable MiB/GiB display formatting")]
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else if bytes >= KIB {
        format!("{:.1} KiB", bytes as f64 / KIB as f64)
    } else {
        format!("{bytes} B")
    }
}

struct AuditContext<'a> {
    repo_root: &'a Path,
    primary_root: &'a Path,
    base_sha: &'a str,
    base_is_durable: bool,
    git_program: &'a OsStr,
    remove_timeout: Duration,
}

fn inspect_worktree_entry_with(
    ctx: &AuditContext<'_>,
    is_primary: bool,
    wt: &WorktreeListEntry,
    all_canonical_paths: &[PathBuf],
    live_cwds_provider: &dyn Fn() -> Option<Vec<PathBuf>>,
    measure_target: bool,
) -> WorktreeAuditEntry {
    let path_exists = worktree_path_exists(&wt.path);
    let has_nested =
        path_exists && worktree_contains_nested_worktree(&wt.path, all_canonical_paths);
    let target_bytes =
        if measure_target && path_exists { measure_worktree_target_bytes(&wt.path) } else { 0 };
    let presence = if !path_exists {
        WorktreePresence::MissingOnDisk
    } else if has_nested {
        WorktreePresence::HasNestedWorktree
    } else if wt.is_prunable {
        WorktreePresence::PresentPrunable
    } else {
        WorktreePresence::PresentHealthy
    };
    // Run potentially lengthy history/reflog checks first, then cleanliness, and
    // probe live process CWDs last so re-verification minimizes the race window
    // right before `git worktree remove`.
    let merge_status = if is_primary
        || wt.is_locked
        || matches!(
            presence,
            WorktreePresence::PresentPrunable | WorktreePresence::HasNestedWorktree
        ) {
        WorktreeMergeStatus::Unmerged
    } else {
        check_worktree_merged_with(
            ctx.repo_root,
            &wt.path,
            path_exists,
            wt.head_sha.as_deref(),
            wt.branch.as_deref(),
            ctx.base_sha,
            ctx.base_is_durable,
            ctx.git_program,
        )
    };
    let cleanliness = if is_primary || wt.is_locked || presence != WorktreePresence::PresentHealthy
    {
        WorktreeCleanliness::Clean
    } else {
        check_worktree_cleanliness_with(ctx.primary_root, &wt.path, ctx.git_program)
    };
    let process_guard = match live_cwds_provider() {
        None => LiveProcessGuard::ProbeFailed,
        Some(cwds) if path_exists && worktree_has_live_process(&wt.path, &cwds) => {
            LiveProcessGuard::ActiveInWorktree
        }
        Some(_) => LiveProcessGuard::NoneFound,
    };
    let role = if is_primary { WorktreeRole::Primary } else { WorktreeRole::Linked };
    let lock = if wt.is_locked { WorktreeLockState::Locked } else { WorktreeLockState::Unlocked };
    let disposition =
        classify_worktree(role, lock, presence, process_guard, cleanliness, merge_status);
    WorktreeAuditEntry {
        path: wt.path.clone(),
        head_sha: wt.head_sha.clone(),
        branch: wt.branch.clone(),
        disposition,
        target_bytes,
    }
}

fn env_files_match_primary_if_present(primary_root: &Path, wt_root: &Path) -> bool {
    for rel in [".env", ".env.local"] {
        let wt_file = wt_root.join(rel);
        if worktree_path_exists(&wt_file)
            && !regular_files_have_identical_bytes(&primary_root.join(rel), &wt_file)
        {
            return false;
        }
    }
    true
}

fn post_probe_state_unchanged(
    expected_head: Option<&str>,
    head_after: Option<&str>,
    reflog_before: &[u8],
    reflog_after: Option<&[u8]>,
    base_before: bool,
    base_after: bool,
    env_matches: bool,
) -> bool {
    head_after == expected_head
        && reflog_after == Some(reflog_before)
        && base_after == base_before
        && env_matches
}

fn reverify_worktree_still_removable_with(
    ctx: &AuditContext<'_>,
    candidate: &WorktreeAuditEntry,
    current_dir: Option<&Path>,
    process_probe: &dyn Fn() -> Result<Vec<PathBuf>, String>,
) -> Result<bool, String> {
    let fresh_list = list_worktrees_with(ctx.repo_root, ctx.git_program)?;
    let all_canonical: Vec<PathBuf> =
        fresh_list.iter().map(|item| canonical_or_original(&item.path)).collect();
    let target_canon = canonical_or_original(&candidate.path);
    let Some((idx, fresh_wt)) = fresh_list
        .iter()
        .enumerate()
        .find(|(_, item)| canonical_or_original(&item.path) == target_canon)
    else {
        return Ok(false);
    };
    if fresh_wt.head_sha != candidate.head_sha {
        return Ok(false);
    }
    let Some(reflog_before) = read_worktree_head_reflog_bytes_with(&fresh_wt.path, ctx.git_program)
    else {
        return Ok(false);
    };
    // Bind the reflog tip strictly to `fresh_wt.head_sha` so a commit created between
    // `worktree list` and `log -g` cannot pass ancestry using the stale SHA.
    let reflog_tip = parse_head_reflog_z(&reflog_before)
        .ok()
        .and_then(|entries| entries.into_iter().next().map(|(oid, _)| oid));
    if reflog_tip != fresh_wt.head_sha {
        return Ok(false);
    }
    let fresh_base_durable =
        is_commit_reachable_from_shared_ref_with(ctx.repo_root, ctx.base_sha, ctx.git_program)
            .unwrap_or(false);
    let fresh_ctx = AuditContext { base_is_durable: fresh_base_durable, ..*ctx };
    let fresh_probe =
        || collect_canonical_live_cwds(current_dir, Some(ctx.repo_root), process_probe).ok();
    let fresh_audit = inspect_worktree_entry_with(
        &fresh_ctx,
        idx == 0,
        fresh_wt,
        &all_canonical,
        &fresh_probe,
        false,
    );
    if fresh_audit.disposition != WorktreeDisposition::RemovableMerged {
        return Ok(false);
    }
    // Fast post-probe confirmation: HEAD, HEAD reflog, base durability, and ignored `.env` files
    // must all still agree immediately before `git worktree remove`.
    let head_after = resolve_base_commit_with(&fresh_wt.path, "HEAD", ctx.git_program).ok();
    let reflog_after = read_worktree_head_reflog_bytes_with(&fresh_wt.path, ctx.git_program);
    let base_still_durable =
        is_commit_reachable_from_shared_ref_with(ctx.repo_root, ctx.base_sha, ctx.git_program)
            .unwrap_or(false);
    Ok(post_probe_state_unchanged(
        fresh_wt.head_sha.as_deref(),
        head_after.as_deref(),
        &reflog_before,
        reflog_after.as_deref(),
        fresh_base_durable,
        base_still_durable,
        env_files_match_primary_if_present(ctx.primary_root, &fresh_wt.path),
    ))
}

fn remove_single_worktree_with(ctx: &AuditContext<'_>, path: &Path) -> Result<(), String> {
    let output = git_command(ctx.primary_root, ctx.git_program)
        .args(["worktree", "remove"])
        .arg(path)
        .run_output_with_timeout(
            &format!(
                "failed to remove merged worktree `{}` (if timed out, inspect and recover with `git worktree remove --force {}`)",
                path.display(),
                path.display()
            ),
            ctx.remove_timeout,
        )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git worktree remove {}` failed: {}", path.display(), stderr.trim()));
    }
    Ok(())
}

fn apply_worktree_gc_with(
    ctx: &AuditContext<'_>,
    entries: &[WorktreeAuditEntry],
    current_dir: Option<&Path>,
    process_probe: &dyn Fn() -> Result<Vec<PathBuf>, String>,
) -> (Vec<PathBuf>, Vec<PathBuf>, Vec<String>) {
    let mut removed_paths = Vec::new();
    let mut skipped_changed_paths = Vec::new();
    let mut apply_errors = Vec::new();

    for entry in entries {
        if entry.disposition != WorktreeDisposition::RemovableMerged {
            continue;
        }
        match reverify_worktree_still_removable_with(ctx, entry, current_dir, process_probe) {
            Ok(true) => {}
            Ok(false) => {
                skipped_changed_paths.push(entry.path.clone());
                continue;
            }
            Err(err) => {
                apply_errors
                    .push(format!("re-verification failed for `{}`: {err}", entry.path.display()));
                continue;
            }
        }
        match remove_single_worktree_with(ctx, &entry.path) {
            Ok(()) => removed_paths.push(entry.path.clone()),
            Err(err) => apply_errors.push(err),
        }
    }

    (removed_paths, skipped_changed_paths, apply_errors)
}

fn audit_worktrees_with(
    repo_root: &Path,
    config: &WtGcConfig,
    git_program: &OsStr,
    current_dir: Option<&Path>,
    process_probe: &dyn Fn() -> Result<Vec<PathBuf>, String>,
) -> Result<WtGcReport, String> {
    let base_sha = resolve_base_commit_with(repo_root, &config.base_rev, git_program)?;
    let raw_worktrees = list_worktrees_with(repo_root, git_program)?;
    let Some(primary_entry) = raw_worktrees.first() else {
        return Err("`git worktree list` returned no worktrees".to_owned());
    };
    let primary_root = primary_entry.path.clone();
    let all_canonical: Vec<PathBuf> =
        raw_worktrees.iter().map(|item| canonical_or_original(&item.path)).collect();
    let base_is_durable =
        is_commit_reachable_from_shared_ref_with(repo_root, &base_sha, git_program)
            .unwrap_or(false);
    let ctx = AuditContext {
        repo_root,
        primary_root: &primary_root,
        base_sha: &base_sha,
        base_is_durable,
        git_program,
        remove_timeout: HEAVY_FS_OP_TIMEOUT,
    };
    let (live_cwds, probe_err) =
        match collect_canonical_live_cwds(current_dir, Some(repo_root), process_probe) {
            Ok(cwds) => (Some(cwds), None),
            Err(err) => (None, Some(err)),
        };
    let cached_cwds_provider = || live_cwds.clone();

    let mut entries = Vec::with_capacity(raw_worktrees.len());
    let mut linked_count = 0usize;
    let mut removable_count = 0usize;
    let mut prunable_missing_count = 0usize;
    let mut linked_target_bytes = 0u64;
    let mut reclaimable_target_bytes = 0u64;

    for (idx, wt) in raw_worktrees.iter().enumerate() {
        let is_primary = idx == 0;
        let audit = inspect_worktree_entry_with(
            &ctx,
            is_primary,
            wt,
            &all_canonical,
            &cached_cwds_provider,
            true,
        );
        if !is_primary {
            linked_count += 1;
            linked_target_bytes = linked_target_bytes.saturating_add(audit.target_bytes);
        }
        if audit.disposition.is_removable() {
            removable_count += 1;
            reclaimable_target_bytes = reclaimable_target_bytes.saturating_add(audit.target_bytes);
        } else if audit.disposition == WorktreeDisposition::PrunableMissing {
            prunable_missing_count += 1;
        }
        entries.push(audit);
    }

    let (removed_paths, skipped_changed_paths, apply_errors) = if config.apply {
        apply_worktree_gc_with(&ctx, &entries, current_dir, process_probe)
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };

    Ok(WtGcReport {
        base_rev: config.base_rev.clone(),
        base_sha,
        live_process_probe_error: probe_err,
        entries,
        linked_count,
        removable_count,
        prunable_missing_count,
        linked_target_bytes,
        reclaimable_target_bytes,
        applied: config.apply,
        removed_paths,
        skipped_changed_paths,
        apply_errors,
    })
}

fn render_wt_gc_json(report: &WtGcReport) -> String {
    let entries_json: Vec<serde_json::Value> = report
        .entries
        .iter()
        .map(|entry| {
            serde_json::json!({
                "path": entry.path.display().to_string(),
                "head_sha": entry.head_sha,
                "branch": entry.branch,
                "disposition": entry.disposition.wire_name(),
                "removable": entry.disposition.is_removable(),
                "reason": entry.disposition.reason(),
                "target_bytes": entry.target_bytes,
            })
        })
        .collect();
    let removed_json: Vec<String> =
        report.removed_paths.iter().map(|p| p.display().to_string()).collect();
    let skipped_json: Vec<String> =
        report.skipped_changed_paths.iter().map(|p| p.display().to_string()).collect();
    let payload = serde_json::json!({
        "format_version": 1,
        "base_rev": report.base_rev,
        "base_sha": report.base_sha,
        "applied": report.applied,
        "live_process_probe_error": report.live_process_probe_error,
        "linked_count": report.linked_count,
        "removable_count": report.removable_count,
        "prunable_missing_count": report.prunable_missing_count,
        "linked_target_bytes": report.linked_target_bytes,
        "reclaimable_target_bytes": report.reclaimable_target_bytes,
        "removed_paths": removed_json,
        "skipped_changed_paths": skipped_json,
        "apply_errors": report.apply_errors,
        "worktrees": entries_json,
    });
    format!("{payload:#}")
}

fn shell_quote_single(raw: &str) -> String {
    format!("'{}'", raw.replace('\'', "'\\''"))
}

fn render_wt_gc_text(report: &WtGcReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let mode = if report.applied { "apply" } else { "dry-run" };
    let short_base = report.base_sha.get(..8).unwrap_or(&report.base_sha);
    let _ = writeln!(
        out,
        "wt-gc ({mode}): base={} ({short_base}), linked={}, removable={}, prunable_missing={}, linked_target={}, reclaimable={}",
        report.base_rev,
        report.linked_count,
        report.removable_count,
        report.prunable_missing_count,
        format_bytes(report.linked_target_bytes),
        format_bytes(report.reclaimable_target_bytes),
    );
    if let Some(err) = &report.live_process_probe_error {
        let _ = writeln!(out, "  warning: live-process probe failed (fail-closed): {err}");
    }
    for entry in &report.entries {
        let branch = entry.branch.as_deref().unwrap_or("(detached)");
        let _ = writeln!(
            out,
            "  [{:26}] {:>9}  {:40}  {} ({})",
            entry.disposition.wire_name(),
            format_bytes(entry.target_bytes),
            branch,
            entry.path.display(),
            entry.disposition.reason(),
        );
    }
    if report.applied {
        let _ = writeln!(
            out,
            "wt-gc: removed {} merged worktree(s), skipped {} changed, {} error(s)",
            report.removed_paths.len(),
            report.skipped_changed_paths.len(),
            report.apply_errors.len(),
        );
        for err in &report.apply_errors {
            let _ = writeln!(out, "  error: {err}");
        }
    } else if report.removable_count > 0 {
        let _ = writeln!(out, "wt-gc: dry-run only; re-run with `--apply` to remove safe entries");
    }
    if report.prunable_missing_count > 0 {
        let _ = writeln!(
            out,
            "wt-gc: {} missing merged worktree(s) can be removed individually (inspect detached reflogs first):",
            report.prunable_missing_count,
        );
        for entry in &report.entries {
            if entry.disposition == WorktreeDisposition::PrunableMissing {
                let quoted = shell_quote_single(&entry.path.display().to_string());
                let _ = writeln!(out, "  git worktree remove {quoted}");
            }
        }
    }
    out
}

/// Run `cargo xtask wt-gc [--base <REV>] [--json] [--apply]` against `repo_root`.
pub(crate) fn run_gc(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let cwd = std::env::current_dir().ok();
    run_gc_with(
        repo_root,
        extra_args,
        OsStr::new("git"),
        cwd.as_deref(),
        &probe_live_process_cwds_os,
    )
}

fn run_gc_with(
    repo_root: &Path,
    extra_args: &[String],
    git_program: &OsStr,
    current_dir: Option<&Path>,
    process_probe: &dyn Fn() -> Result<Vec<PathBuf>, String>,
) -> Result<(), String> {
    let config = parse_wt_gc_args(extra_args)?;
    let report = audit_worktrees_with(repo_root, &config, git_program, current_dir, process_probe)?;
    if config.json {
        println!("{}", render_wt_gc_json(&report));
    } else {
        print!("{}", render_wt_gc_text(&report));
    }
    if !report.apply_errors.is_empty() {
        return Err(format!(
            "wt-gc apply completed with {} error(s): {}",
            report.apply_errors.len(),
            report.apply_errors.join("; ")
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
const fn cow_copy_args() -> &'static [&'static str] {
    &["-c", "-R", "-p"]
}

#[cfg(not(target_os = "macos"))]
const fn cow_copy_args() -> &'static [&'static str] {
    &["--reflink=auto", "-R", "--preserve=mode,timestamps"]
}

fn remove_partial_path(path: &Path) -> Result<(), String> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(());
    };
    let res = if meta.is_dir() { fs::remove_dir_all(path) } else { fs::remove_file(path) };
    res.map_err(|err| format!("failed to remove partial destination `{}`: {err}", path.display()))
}

fn create_exclusive_staging_dir(stage_parent: &Path) -> Result<PathBuf, String> {
    let pid = std::process::id();
    let seq = SEED_STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let stage_dir = stage_parent.join(format!(".symbiote-seed-{pid}-{seq}"));
    fs::create_dir(&stage_dir).map_err(|err| {
        format!("failed to create exclusive staging dir `{}`: {err}", stage_dir.display())
    })?;
    Ok(stage_dir)
}

fn cleanup_note_for(path: &Path) -> String {
    match remove_partial_path(path) {
        Ok(()) => String::new(),
        Err(cleanup_err) => format!(" (cleanup failed: {cleanup_err})"),
    }
}

fn cow_copy_with_timeout(
    cp_program: &OsStr,
    src: &Path,
    dst: &Path,
    stage_parent: &Path,
    timeout: Duration,
) -> Result<(), String> {
    let stage_dir = create_exclusive_staging_dir(stage_parent)?;
    let payload = stage_dir.join("payload");
    let result = NullStdinCommand::new(cp_program, GateKind::LocalHelper)
        .args(cow_copy_args())
        .arg(src)
        .arg(&payload)
        .run_output_with_timeout(
            &format!("failed to CoW-copy `{}` to `{}`", src.display(), dst.display()),
            timeout,
        );
    let succeeded = matches!(&result, Ok(output) if output.status.success());
    if !succeeded {
        let cleanup_note = cleanup_note_for(&stage_dir);
        return match result {
            Ok(output) => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(format!(
                    "CoW copy `{}` -> `{}` failed: {}{cleanup_note}",
                    src.display(),
                    dst.display(),
                    stderr.trim()
                ))
            }
            Err(err) => Err(format!("{err}{cleanup_note}")),
        };
    }
    let publish_res = if fs::symlink_metadata(&payload).is_ok_and(|meta| meta.is_file()) {
        // Atomic no-replace file publication (`link(2)` fails with `AlreadyExists` if `dst` appeared).
        fs::hard_link(&payload, dst)
            .map_err(|err| format!("failed to publish staged file `{}`: {err}", dst.display()))
    } else if fs::symlink_metadata(dst).is_ok() {
        Err(format!(
            "destination `{}` appeared concurrently during CoW copy; left untouched",
            dst.display()
        ))
    } else {
        fs::rename(&payload, dst).map_err(|err| {
            format!("failed to move staged CoW copy into `{}`: {err}", dst.display())
        })
    };
    let cleanup_note = cleanup_note_for(&stage_dir);
    publish_res.map_err(|err| format!("{err}{cleanup_note}"))
}

fn ensure_no_symlink_components(dest_root: &Path, components: &[&str]) -> Result<(), String> {
    let mut current = dest_root.to_path_buf();
    for component in components {
        current.push(component);
        if let Ok(meta) = fs::symlink_metadata(&current)
            && meta.file_type().is_symlink()
        {
            return Err(format!(
                "refusing to seed through symlink destination component `{}`",
                current.display()
            ));
        }
    }
    Ok(())
}

fn dest_path_is_gitignored_with(dest_root: &Path, rel_path: &str, git_program: &OsStr) -> bool {
    git_command(dest_root, git_program)
        .args(["--no-optional-locks", "check-ignore", "-q", "--", rel_path])
        .run_output("failed to run `git check-ignore`")
        .is_ok_and(|output| output.status.success())
}

fn path_overlaps_other_worktree(
    candidate: &Path,
    source_canon: &Path,
    dest_canon: &Path,
    registered_worktrees: &[PathBuf],
) -> bool {
    let cand_canon = canonical_or_original(candidate);
    if dest_canon.starts_with(&cand_canon) || cand_canon.starts_with(dest_canon) {
        return true;
    }
    registered_worktrees.iter().any(|wt| {
        if wt == source_canon {
            return false;
        }
        // Ignore an ancestor worktree containing `source_canon` when testing whether `candidate`
        // lies inside `wt`, so seeding from a nested worktree still works.
        wt.starts_with(&cand_canon) || (!source_canon.starts_with(wt) && cand_canon.starts_with(wt))
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper carries source/dest roots, path components, git/cp seams, and registered worktrees"
)]
fn seed_target_dir_cow_with(
    source_root: &Path,
    dest_root: &Path,
    components: &[&str],
    label: &str,
    registered_worktrees: &[PathBuf],
    git_program: &OsStr,
    cp_program: &OsStr,
    outcome: &mut SeedOutcome,
) {
    let mut source_target = source_root.to_path_buf();
    let mut dest_target = dest_root.to_path_buf();
    for component in components {
        source_target.push(component);
        dest_target.push(component);
    }
    if !fs::symlink_metadata(&source_target).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    let source_canon = canonical_or_original(source_root);
    let dest_canon = canonical_or_original(dest_root);
    if let Err(err) = ensure_no_symlink_components(dest_root, components) {
        outcome.warnings.push(err);
        return;
    }
    let ignore_probe = format!("{label}/.symbiote-seed");
    if !dest_path_is_gitignored_with(dest_root, &ignore_probe, git_program) {
        outcome.warnings.push(format!(
            "skipped seeding `{label}/` because destination revision does not confirm it is gitignored"
        ));
        return;
    }
    let entries_iter = match fs::read_dir(&source_target) {
        Ok(iter) => iter,
        Err(err) => {
            outcome.warnings.push(format!("failed to read `{}`: {err}", source_target.display()));
            return;
        }
    };
    let mut candidates: Vec<(PathBuf, String)> = Vec::new();
    for entry in entries_iter.flatten() {
        let src_entry = entry.path();
        let name_str = entry.file_name().to_string_lossy().into_owned();
        if EXCLUDED_TARGET_SEED_ENTRIES.contains(&name_str.as_str())
            || name_str.starts_with(".symbiote-seed-")
        {
            continue;
        }
        if fs::symlink_metadata(&src_entry).is_ok_and(|m| m.file_type().is_symlink()) {
            continue;
        }
        if path_overlaps_other_worktree(
            &src_entry,
            &source_canon,
            &dest_canon,
            registered_worktrees,
        ) {
            continue;
        }
        if fs::symlink_metadata(dest_target.join(&name_str)).is_ok() {
            continue;
        }
        candidates.push((src_entry, name_str));
    }
    candidates.sort_by(|a, b| a.1.cmp(&b.1));
    if candidates.is_empty() {
        return;
    }
    if let Err(err) = fs::create_dir_all(&dest_target) {
        outcome.warnings.push(format!("failed to create `{}`: {err}", dest_target.display()));
        return;
    }
    for (src_entry, name_str) in candidates {
        let dst_entry = dest_target.join(&name_str);
        match cow_copy_with_timeout(
            cp_program,
            &src_entry,
            &dst_entry,
            &dest_target,
            HEAVY_FS_OP_TIMEOUT,
        ) {
            Ok(()) => outcome.seeded.push(format!("{label}/{name_str}")),
            Err(err) => outcome.warnings.push(err),
        }
    }
}

fn prepare_ignored_env_stage_dir(dest_root: &Path, git_program: &OsStr) -> Result<PathBuf, String> {
    ensure_no_symlink_components(dest_root, &["target"])?;
    // Probe a child path under `target/` so directory-only `.gitignore` rules (`target/`) match
    // even before `target/` exists on disk in a freshly created worktree.
    if !dest_path_is_gitignored_with(dest_root, "target/.symbiote-seed", git_program) {
        return Err(
            "destination revision does not confirm `target/` is gitignored for secret staging"
                .to_owned(),
        );
    }
    let stage_parent = dest_root.join("target");
    fs::create_dir_all(&stage_parent)
        .map_err(|err| format!("failed to prepare `{}`: {err}", stage_parent.display()))?;
    Ok(stage_parent)
}

fn seed_worktree_cow_with(
    source_root: &Path,
    dest_root: &Path,
    registered_worktrees: &[PathBuf],
    git_program: &OsStr,
    cp_program: &OsStr,
) -> SeedOutcome {
    let mut outcome = SeedOutcome::default();
    let mut env_stage_parent: Option<Result<PathBuf, String>> = None;
    for rel_file in [".env", ".env.local"] {
        let src = source_root.join(rel_file);
        let dst = dest_root.join(rel_file);
        if fs::symlink_metadata(&src).is_ok_and(|meta| meta.is_file())
            && fs::symlink_metadata(&dst).is_err()
        {
            if !dest_path_is_gitignored_with(dest_root, rel_file, git_program) {
                outcome.warnings.push(format!(
                    "skipped seeding `{rel_file}` because destination revision does not confirm it is gitignored"
                ));
                continue;
            }
            let stage_parent = match env_stage_parent
                .get_or_insert_with(|| prepare_ignored_env_stage_dir(dest_root, git_program))
            {
                Ok(path) => path,
                Err(err) => {
                    outcome.warnings.push(format!("skipped seeding `{rel_file}`: {err}"));
                    continue;
                }
            };
            match cow_copy_with_timeout(cp_program, &src, &dst, stage_parent, HEAVY_FS_OP_TIMEOUT) {
                Ok(()) => outcome.seeded.push(rel_file.to_owned()),
                Err(err) => outcome.warnings.push(err),
            }
        }
    }
    seed_target_dir_cow_with(
        source_root,
        dest_root,
        &[".tools"],
        ".tools",
        registered_worktrees,
        git_program,
        cp_program,
        &mut outcome,
    );
    seed_target_dir_cow_with(
        source_root,
        dest_root,
        &["target"],
        "target",
        registered_worktrees,
        git_program,
        cp_program,
        &mut outcome,
    );
    seed_target_dir_cow_with(
        source_root,
        dest_root,
        &["xtask", "target"],
        "xtask/target",
        registered_worktrees,
        git_program,
        cp_program,
        &mut outcome,
    );
    outcome
}

fn resolve_path_against_cwd(cwd: Option<&Path>, repo_root: &Path, raw: &Path) -> PathBuf {
    if raw.is_absolute() { raw.to_path_buf() } else { cwd.unwrap_or(repo_root).join(raw) }
}

/// Run `cargo xtask wt-add <PATH> (--branch <NEW> | --existing <BRANCH> | --detach) [--base <REV>] [--from <DIR>] [--no-seed]`.
pub(crate) fn run_add(repo_root: &Path, extra_args: &[String]) -> Result<(), String> {
    let cwd = std::env::current_dir().ok();
    run_add_with(repo_root, cwd.as_deref(), extra_args, OsStr::new("git"), OsStr::new("cp"))
}

fn run_add_with(
    repo_root: &Path,
    cwd: Option<&Path>,
    extra_args: &[String],
    git_program: &OsStr,
    cp_program: &OsStr,
) -> Result<(), String> {
    let config = parse_wt_add_args(extra_args)?;
    let dest_path = resolve_path_against_cwd(cwd, repo_root, &config.dest_path);
    if fs::symlink_metadata(&dest_path).is_ok() {
        return Err(format!("destination worktree path `{}` already exists", dest_path.display()));
    }
    let seed_source = config.seed_from.as_deref().map_or_else(
        || repo_root.to_path_buf(),
        |raw| resolve_path_against_cwd(cwd, repo_root, raw),
    );
    if !config.no_seed && !seed_source.is_dir() {
        return Err(format!("seed source `{}` is not a directory", seed_source.display()));
    }

    let mut cmd = git_command(repo_root, git_program).args(["worktree", "add"]);
    match &config.mode {
        WtAddMode::NewBranch { branch, base } => {
            cmd = cmd.args(["-b", branch.as_str()]).arg(&dest_path);
            if let Some(base_rev) = base {
                cmd = cmd.arg(base_rev);
            }
        }
        WtAddMode::ExistingBranch { branch } => {
            let full_ref = format!("refs/heads/{branch}");
            let verified = git_command(repo_root, git_program)
                .args(["--no-optional-locks", "show-ref", "--verify", "--quiet", "--"])
                .arg(&full_ref)
                .run_output("failed to verify existing branch ref")?;
            if !verified.status.success() {
                return Err(format!(
                    "`--existing` branch `{branch}` does not exist as a local branch (`{full_ref}`)"
                ));
            }
            cmd = cmd.arg(&dest_path).arg(branch);
        }
        WtAddMode::Detach { base } => {
            cmd = cmd.arg("--detach").arg(&dest_path);
            if let Some(base_rev) = base {
                cmd = cmd.arg(base_rev);
            }
        }
    }
    let output = cmd.run_output("failed to run `git worktree add`")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("`git worktree add` failed: {}", stderr.trim()));
    }

    let outcome = if config.no_seed {
        SeedOutcome::default()
    } else {
        match list_worktrees_with(repo_root, git_program) {
            Ok(list) => {
                let registered: Vec<PathBuf> =
                    list.into_iter().map(|wt| canonical_or_original(&wt.path)).collect();
                seed_worktree_cow_with(
                    &seed_source,
                    &dest_path,
                    &registered,
                    git_program,
                    cp_program,
                )
            }
            Err(err) => SeedOutcome {
                seeded: Vec::new(),
                warnings: vec![format!(
                    "skipped seeding because `git worktree list` failed: {err}"
                )],
            },
        }
    };
    println!(
        "wt-add: created `{}` (seeded {} item(s){})",
        dest_path.display(),
        outcome.seeded.len(),
        if outcome.seeded.is_empty() {
            String::new()
        } else {
            format!(": {}", outcome.seeded.join(", "))
        },
    );
    for warning in &outcome.warnings {
        eprintln!("wt-add: warning: {warning}");
    }
    Ok(())
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "unit tests initialize disposable local git repositories and process fixtures"
)]
#[path = "../tests/unit/worktree.rs"]
mod tests;

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "property tests initialize disposable local git repositories and process fixtures"
)]
#[path = "../tests/property/worktree.rs"]
mod proptests;
