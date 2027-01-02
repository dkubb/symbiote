//! POSIX process-group signaling, zombie probing, and exit status helpers.

use core::num::NonZeroU32;
#[cfg(unix)]
use std::io;
use std::process::ExitStatus;

#[cfg(verus_keep_ghost)]
use vstd::prelude::View;

#[cfg(all(unix, any(target_os = "linux", target_os = "macos", test)))]
use super::helper::Answer;
#[cfg(unix)]
use super::helper::{Reads, ask};
#[cfg(unix)]
use super::types::{CommandArg, CommandArgs, ProgramName, ShortCommandArg};
use super::types::{ExitCode, ProcessExit};
#[cfg(unix)]
use crate::{short_command_arg, static_command_arg};

/// Maximum valid signed POSIX process or process-group identifier (`i32::MAX as u32`).
pub const MAX_POSIX_PID: u32 = i32::MAX as u32;

/// Bounded POSIX process or process-group identifier (`1..=i32::MAX`).
///
/// Backed by [`NonZeroU32`] so `0` (which targets the caller's process group in
/// `kill(2)`) and values above `i32::MAX` (which truncate to signed `pid_t`
/// values such as `1` or `-1` under Linux `procps` `kill`) are unrepresentable.
#[verin::domain(1..=2_147_483_647)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PosixPid(NonZeroU32);

const _: () = assert!(core::mem::size_of::<Option<PosixPid>>() == core::mem::size_of::<u32>());

impl PosixPid {
    /// Maximum representable POSIX process identifier (`2_147_483_647`).
    pub const MAX: Self = Self::const_new::<MAX_POSIX_PID>();
}

/// Closed outcome of sending a termination signal to a child's process group.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GroupKillOutcome {
    /// Termination signal was delivered to the managed process group.
    #[verin(wire = "signaled")]
    Signaled,
    /// The original process group no longer existed (`ESRCH`); the direct child
    /// leader must still be signaled in case it moved to another process group.
    #[verin(wire = "no_such_process_group")]
    NoSuchProcessGroup,
    /// Signaling the process group returned permission denied (`EPERM`).
    /// Check for zombies before proceeding to stop confirmation.
    #[verin(wire = "permission_denied")]
    PermissionDenied,
}

/// Closed outcome of probing whether live members remain in a managed process group.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum GroupProbeStatus {
    /// Zero live non-zombie members remain in the managed process group.
    #[verin(wire = "no_live_members")]
    NoLiveMembers,
    /// At least one live member still exists in the managed process group.
    #[verin(wire = "live_members_remain")]
    LiveMembersRemain,
    /// Host process visibility is restricted (for example `/proc` with
    /// `hidepid`), so callers must reap the leader after signaling and confirm
    /// group absence separately.
    #[verin(wire = "restricted_visibility")]
    RestrictedVisibility,
}

/// Closed outcome of inspecting a Linux `/proc/<pid>/status` file for waitable
/// zombie state.
///
/// Separates a process reaped between `open` and `read` (where Linux
/// `fs/proc/array.c` prints `Threads: 0`) from live processes, waitable
/// single-thread zombies, and malformed `/proc` text.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProcStatusZombieProbe {
    /// Process still has at least one live thread or is not in a zombie/dead state.
    #[verin(wire = "alive")]
    Alive,
    /// Process is a single-thread `Z` (zombie) or `X` (dead) process ready to be reaped.
    #[verin(wire = "waitable_zombie")]
    WaitableZombie,
    /// Process was reaped between `open` and `read` (`Threads: 0`).
    #[verin(wire = "gone")]
    Gone,
    /// `/proc/<pid>/status` text was missing required fields or malformed.
    #[verin(wire = "malformed")]
    Malformed,
}

/// Non-destructive leader process poll state reported by [`super::ManagedChildPort::poll_leader_state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LeaderPollStatus {
    /// Direct child leader is still executing.
    Running,
    /// Direct child leader has exited as a zombie and has not yet been reaped.
    ExitedUnreaped,
    /// Direct child leader was already reaped with its captured [`ProcessExit`].
    Reaped(ProcessExit),
}

verin::verus! {
    impl PosixPid {
        /// Return the validated POSIX process identifier (`1..=2_147_483_647`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 2_147_483_647,
        {
            self.as_inner().get()
        }

        /// Validate a raw `u32` process identifier into `1..=2_147_483_647`.
        #[inline]
        #[must_use]
        pub const fn try_from_u32(raw: u32) -> (out: Option<Self>)
            ensures
                match out {
                    Some(pid) => pid@ == raw && 1 <= raw && raw <= 2_147_483_647,
                    None => raw == 0 || raw > 2_147_483_647,
                },
        {
            match NonZeroU32::new(raw) {
                None => None,
                Some(nz) => match Self::try_new(nz) {
                    Ok(pid) => Some(pid),
                    Err(_) => None,
                },
            }
        }
    }

    impl GroupKillOutcome {
        /// Spec predicate for [`Self::requires_direct_child_kill`].
        pub open spec fn spec_requires_direct_child_kill(self) -> bool {
            self == GroupKillOutcome::Signaled || self == GroupKillOutcome::NoSuchProcessGroup
        }

        /// Spec predicate for [`Self::requires_zombie_probe`].
        pub open spec fn spec_requires_zombie_probe(self) -> bool {
            self == GroupKillOutcome::PermissionDenied
        }

        /// Return `true` when the direct child leader must also be signaled after
        /// this process-group kill outcome.
        #[inline]
        #[must_use]
        pub const fn requires_direct_child_kill(self) -> (out: bool)
            ensures
                out == self.spec_requires_direct_child_kill(),
        {
            matches!(self, Self::Signaled | Self::NoSuchProcessGroup)
        }

        /// Return `true` when the caller must check for zombies after a refused signal.
        #[inline]
        #[must_use]
        pub const fn requires_zombie_probe(self) -> (out: bool)
            ensures
                out == self.spec_requires_zombie_probe(),
        {
            matches!(self, Self::PermissionDenied)
        }
    }

    /// Formal proof that [`GroupKillOutcome::requires_direct_child_kill`] and
    /// [`GroupKillOutcome::requires_zombie_probe`] cleanly partition all
    /// process-group kill outcomes.
    pub proof fn lemma_group_kill_outcome_partition(outcome: GroupKillOutcome)
        ensures
            outcome.spec_requires_direct_child_kill() != outcome.spec_requires_zombie_probe(),
    {
    }

    impl GroupProbeStatus {
        /// Spec predicate for [`Self::confirms_no_live_members`].
        pub open spec fn spec_confirms_no_live_members(self) -> bool {
            self == GroupProbeStatus::NoLiveMembers
        }

        /// Spec predicate for [`Self::requires_post_reap_absence_probe`].
        pub open spec fn spec_requires_post_reap_absence_probe(self) -> bool {
            self == GroupProbeStatus::RestrictedVisibility
        }

        /// Return `true` if and only if the probe proved zero live members remain.
        #[inline]
        #[must_use]
        pub const fn confirms_no_live_members(self) -> (out: bool)
            ensures
                out == self.spec_confirms_no_live_members(),
        {
            matches!(self, Self::NoLiveMembers)
        }

        /// Return `true` when restricted process visibility requires reaping the
        /// leader and running a post-reap group-absence probe.
        #[inline]
        #[must_use]
        pub const fn requires_post_reap_absence_probe(self) -> (out: bool)
            ensures
                out == self.spec_requires_post_reap_absence_probe(),
        {
            matches!(self, Self::RestrictedVisibility)
        }
    }

    /// Formal proof that direct confirmation and restricted-visibility fallback
    /// are mutually exclusive states of [`GroupProbeStatus`].
    pub proof fn lemma_group_probe_status_disjoint(status: GroupProbeStatus)
        ensures
            !(status.spec_confirms_no_live_members()
                && status.spec_requires_post_reap_absence_probe()),
    {
    }

    /// Closed outcome of reading a process group identifier from Linux `/proc/<pid>/stat`.
    ///
    /// Separates a process reaped between `open` and `read` (where Linux
    /// `fs/proc/array.c` prints `pgid = -1`) from malformed `/proc` text so group
    /// scans pass over ended processes while still failing closed on corrupt files.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum ProcStatPgid {
        /// Parsed non-negative process group identifier (`0` for kernel threads,
        /// positive for user processes).
        Group(u32),
        /// Process was reaped between `open` and `read` (`pgid == -1`).
        Gone,
        /// `/proc/<pid>/stat` text was malformed or truncated.
        Malformed,
    }

    impl ProcStatPgid {
        /// Spec predicate for [`Self::belongs_to_group`].
        pub open spec fn spec_belongs_to_group(self, pgid: PosixPid) -> bool {
            match self {
                ProcStatPgid::Group(raw) => raw == pgid@,
                ProcStatPgid::Gone | ProcStatPgid::Malformed => false,
            }
        }

        /// Spec predicate for [`Self::can_skip_in_group_scan`].
        pub open spec fn spec_can_skip_in_group_scan(self, pgid: PosixPid) -> bool {
            match self {
                ProcStatPgid::Group(raw) => raw != pgid@,
                ProcStatPgid::Gone => true,
                ProcStatPgid::Malformed => false,
            }
        }

        /// Spec predicate for [`Self::is_malformed`].
        pub open spec fn spec_is_malformed(self) -> bool {
            self is Malformed
        }

        /// Return `true` if and only if the parsed process belongs to `pgid`.
        #[inline]
        #[must_use]
        pub const fn belongs_to_group(self, pgid: PosixPid) -> (out: bool)
            ensures
                out == self.spec_belongs_to_group(pgid),
        {
            match self {
                Self::Group(raw) => raw == pgid.as_u32(),
                Self::Gone | Self::Malformed => false,
            }
        }

        /// Return `true` when a process-group scan for `pgid` can pass over
        /// this entry (another group, kernel thread `0`, or a reaped `-1`
        /// process).
        #[inline]
        #[must_use]
        pub const fn can_skip_in_group_scan(self, pgid: PosixPid) -> (out: bool)
            ensures
                out == self.spec_can_skip_in_group_scan(pgid),
        {
            match self {
                Self::Group(raw) => raw != pgid.as_u32(),
                Self::Gone => true,
                Self::Malformed => false,
            }
        }

        /// Return `true` if and only if `/proc/<pid>/stat` text was malformed.
        #[inline]
        #[must_use]
        pub const fn is_malformed(self) -> (out: bool)
            ensures
                out == self.spec_is_malformed(),
        {
            matches!(self, Self::Malformed)
        }
    }

    /// Formal proof that every [`ProcStatPgid`] outcome for a valid [`PosixPid`]
    /// falls into exactly one group-scan disposition, that reaped (`Gone`) and
    /// kernel-thread (`Group(0)`) entries are safely skipped, and that `Gone`
    /// is never classified as malformed.
    pub proof fn lemma_proc_stat_pgid_partition(outcome: ProcStatPgid, tracked pgid: PosixPid)
        ensures
            (outcome.spec_belongs_to_group(pgid)
                || outcome.spec_can_skip_in_group_scan(pgid)
                || outcome.spec_is_malformed()),
            !(outcome.spec_belongs_to_group(pgid) && outcome.spec_can_skip_in_group_scan(pgid)),
            !(outcome.spec_belongs_to_group(pgid) && outcome.spec_is_malformed()),
            !(outcome.spec_can_skip_in_group_scan(pgid) && outcome.spec_is_malformed()),
            ProcStatPgid::Gone.spec_can_skip_in_group_scan(pgid),
            !ProcStatPgid::Gone.spec_is_malformed(),
            !ProcStatPgid::Group(0).spec_belongs_to_group(pgid),
            ProcStatPgid::Group(0).spec_can_skip_in_group_scan(pgid),
    {
        vstd::prelude::use_type_invariant(&pgid);
    }

    impl ProcStatusZombieProbe {
        /// Spec predicate for [`Self::allows_group_scan_continue`].
        pub open spec fn spec_allows_group_scan_continue(self) -> bool {
            self == ProcStatusZombieProbe::WaitableZombie || self == ProcStatusZombieProbe::Gone
        }

        /// Spec predicate for [`Self::has_live_member`].
        pub open spec fn spec_has_live_member(self) -> bool {
            self == ProcStatusZombieProbe::Alive
        }

        /// Spec predicate for [`Self::is_malformed`].
        pub open spec fn spec_is_malformed(self) -> bool {
            self == ProcStatusZombieProbe::Malformed
        }

        /// Return `true` when a process-group stop scan can pass over this
        /// entry (a waitable single-thread zombie or a process reaped with
        /// `Threads: 0`).
        #[inline]
        #[must_use]
        pub const fn allows_group_scan_continue(self) -> (out: bool)
            ensures
                out == self.spec_allows_group_scan_continue(),
        {
            matches!(self, Self::WaitableZombie | Self::Gone)
        }

        /// Return `true` if and only if the status indicates a live process.
        #[inline]
        #[must_use]
        pub const fn has_live_member(self) -> (out: bool)
            ensures
                out == self.spec_has_live_member(),
        {
            matches!(self, Self::Alive)
        }

        /// Return `true` if and only if `/proc/<pid>/status` text was malformed.
        #[inline]
        #[must_use]
        pub const fn is_malformed(self) -> (out: bool)
            ensures
                out == self.spec_is_malformed(),
        {
            matches!(self, Self::Malformed)
        }
    }

    /// Formal proof that every [`ProcStatusZombieProbe`] outcome falls into
    /// exactly one group-scan disposition: continue (`WaitableZombie` or
    /// `Gone`), report a live member (`Alive`), or fail closed (`Malformed`).
    pub proof fn lemma_proc_status_zombie_probe_partition(probe: ProcStatusZombieProbe)
        ensures
            (probe.spec_allows_group_scan_continue()
                || probe.spec_has_live_member()
                || probe.spec_is_malformed()),
            !(probe.spec_allows_group_scan_continue() && probe.spec_has_live_member()),
            !(probe.spec_allows_group_scan_continue() && probe.spec_is_malformed()),
            !(probe.spec_has_live_member() && probe.spec_is_malformed()),
            ProcStatusZombieProbe::Gone.spec_allows_group_scan_continue(),
            !ProcStatusZombieProbe::Gone.spec_is_malformed(),
    {
    }
}

#[cfg(unix)]
pub(super) fn classify_kill_output(success: bool, stderr: &str) -> io::Result<GroupKillOutcome> {
    if success {
        return Ok(GroupKillOutcome::Signaled);
    }
    if stderr.contains("No such process") {
        return Ok(GroupKillOutcome::NoSuchProcessGroup);
    }
    if stderr.contains("Operation not permitted") {
        return Ok(GroupKillOutcome::PermissionDenied);
    }
    Err(io::Error::other("process group kill exited unsuccessfully"))
}

#[cfg(unix)]
pub(super) fn kill_process_group(pgid: PosixPid) -> io::Result<GroupKillOutcome> {
    let args = CommandArgs::from_validated_array([
        static_command_arg!("-s"),
        static_command_arg!("KILL"),
        static_command_arg!("--"),
        CommandArg::concat_short([short_command_arg!("-"), ShortCommandArg::from(pgid.as_u32())]),
    ]);
    ask(&ProgramName::KILL, &args, Reads::Stderr)
        .and_then(|output| classify_kill_output(output.succeeded, &output.text))
}

/// Tell whether no member of the group can be signaled any more, its leader among them.
///
/// Such a member is a zombie, or it is about to become one. `ps` marks the second kind with `E`,
/// mostly as `?E`. It runs no more code of its program, and a signal to it is answered with
/// `EPERM`, as for a zombie. It may stay so for long, for example until the system has written
/// its output to a terminal. So this says nothing about whether the stop is confirmed.
#[cfg(any(target_os = "macos", test))]
pub(super) fn parse_ps_group_has_only_zombies(stdout: &str, leader_pid: u32) -> Option<bool> {
    let mut saw_leader_zombie = false;
    let mut saw_any_row = false;
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        let member_pid = first.parse::<u32>().ok()?;
        let group_id = parts.next()?.parse::<u32>().ok()?;
        let stat = parts.next()?;
        if parts.next().is_some() || group_id != leader_pid {
            return None;
        }
        saw_any_row = true;
        if !stat.starts_with('Z') && !stat.contains('E') {
            return Some(false);
        }
        if member_pid == leader_pid {
            saw_leader_zombie = true;
        }
    }
    Some(saw_any_row && saw_leader_zombie)
}

#[cfg(any(target_os = "macos", test))]
pub(super) fn parse_ps_group_stop_state(stdout: &str, pgid: u32) -> Option<GroupProbeStatus> {
    let mut saw_any_row = false;
    for line in stdout.lines() {
        let mut parts = line.split_whitespace();
        let Some(first) = parts.next() else {
            continue;
        };
        let _member_pid = first.parse::<u32>().ok()?;
        let group_id = parts.next()?.parse::<u32>().ok()?;
        let stat = parts.next()?;
        if parts.next().is_some() || group_id != pgid {
            return None;
        }
        saw_any_row = true;
        if !stat.starts_with('Z') {
            return Some(GroupProbeStatus::LiveMembersRemain);
        }
    }
    saw_any_row.then_some(GroupProbeStatus::NoLiveMembers)
}

#[cfg(unix)]
pub(super) fn classify_kill_zero_output(success: bool, stderr: &str) -> io::Result<bool> {
    if success {
        return Ok(false);
    }
    if stderr.contains("No such process") {
        return Ok(true);
    }
    if stderr.contains("Operation not permitted") {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Err(io::Error::other("inconclusive process group existence check"))
}

#[cfg(unix)]
pub(super) fn process_group_is_absent_via_kill_zero(pgid: PosixPid) -> io::Result<bool> {
    let args = CommandArgs::from_validated_array([
        static_command_arg!("-0"),
        static_command_arg!("--"),
        CommandArg::concat_short([short_command_arg!("-"), ShortCommandArg::from(pgid.as_u32())]),
    ]);
    ask(&ProgramName::KILL, &args, Reads::Stderr)
        .and_then(|output| classify_kill_zero_output(output.succeeded, &output.text))
}

#[cfg(target_os = "macos")]
fn ask_about_group(pgid: PosixPid) -> io::Result<Answer> {
    // Only ps distinguishes a member still exiting or awaiting reap by another parent
    // from a live member we cannot signal. All three can give EPERM to signal 0.
    let args = CommandArgs::from_validated_array([
        static_command_arg!("-o"),
        static_command_arg!("pid=,pgid=,stat="),
        static_command_arg!("-g"),
        CommandArg::from(pgid.as_u32()),
    ]);
    ask(&ProgramName::PS, &args, Reads::Stdout)
}

#[cfg(target_os = "macos")]
pub(super) fn process_group_has_only_zombies(leader_pid: PosixPid) -> io::Result<bool> {
    resolve_macos_group_kill(ask_about_group(leader_pid), leader_pid, probe_leader_is_zombie)
}

#[cfg(target_os = "macos")]
pub(super) fn resolve_macos_group_kill(
    ps: io::Result<Answer>,
    leader_pid: PosixPid,
    probe_leader: fn(PosixPid) -> io::Result<bool>,
) -> io::Result<bool> {
    if let Ok(Answer { succeeded: true, text }) = ps {
        return Ok(parse_ps_group_has_only_zombies(&text, leader_pid.as_u32()).unwrap_or(false));
    }
    match probe_leader(leader_pid) {
        Err(err) if err.raw_os_error() == Some(rustix::io::Errno::CHILD.raw_os_error()) => {
            Ok(false)
        }
        result => result,
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_proc_stat_pgid(stat: &[u8]) -> ProcStatPgid {
    let Some(close_paren) = stat.iter().rposition(|&byte| byte == b')') else {
        return ProcStatPgid::Malformed;
    };
    let (_, after_comm_bytes) = stat.split_at(close_paren + 1);
    let Ok(after_comm) = core::str::from_utf8(after_comm_bytes) else {
        return ProcStatPgid::Malformed;
    };
    let mut fields = after_comm.split_whitespace();
    let Some(_state) = fields.next() else {
        return ProcStatPgid::Malformed;
    };
    let Some(_ppid) = fields.next() else {
        return ProcStatPgid::Malformed;
    };
    let Some(raw_pgid) = fields.next() else {
        return ProcStatPgid::Malformed;
    };
    if raw_pgid == "-1" {
        return ProcStatPgid::Gone;
    }
    match raw_pgid.parse::<u32>() {
        Ok(pgid) => ProcStatPgid::Group(pgid),
        Err(_) => ProcStatPgid::Malformed,
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn proc_mountinfo_has_unrestricted_visibility(mountinfo: &str) -> bool {
    let mut mounts: std::collections::BTreeMap<u64, (u64, bool)> =
        std::collections::BTreeMap::new();
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let mut left_fields = left.split_whitespace();
        let Some(mount_id_raw) = left_fields.next() else {
            continue;
        };
        let Some(parent_id_raw) = left_fields.next() else {
            continue;
        };
        let _major_minor = left_fields.next();
        let _root = left_fields.next();
        let Some(mount_point) = left_fields.next() else {
            continue;
        };
        if mount_point != "/proc" {
            continue;
        }
        let Ok(mount_id) = mount_id_raw.parse::<u64>() else {
            return false;
        };
        let Ok(parent_id) = parent_id_raw.parse::<u64>() else {
            return false;
        };
        let Some(mount_opts) = left_fields.next() else {
            return false;
        };
        let mut right_fields = right.split_whitespace();
        let Some(fstype) = right_fields.next() else {
            return false;
        };
        let _source = right_fields.next();
        let unrestricted = fstype == "proc"
            && right_fields.next().is_some_and(|super_opts| {
                mount_opts
                    .split(',')
                    .chain(super_opts.split(','))
                    .filter_map(|opt| opt.strip_prefix("hidepid="))
                    .all(|value| matches!(value, "0" | "off"))
            });
        if mounts.insert(mount_id, (parent_id, unrestricted)).is_some() {
            return false;
        }
    }
    if mounts.is_empty() {
        return false;
    }

    let parent_ids: std::collections::BTreeSet<u64> =
        mounts.values().map(|&(parent_id, _)| parent_id).collect();
    let mut active: Option<(u64, bool)> = None;
    for (&mount_id, &(parent_id, unrestricted)) in &mounts {
        if !parent_ids.contains(&mount_id) {
            if active.is_some() {
                return false;
            }
            active = Some((parent_id, unrestricted));
        }
    }
    let Some((mut cursor, active_unrestricted)) = active else {
        return false;
    };

    let mut visited = 1usize;
    while let Some(&(next_parent, _)) = mounts.get(&cursor) {
        visited += 1;
        if visited > mounts.len() {
            return false;
        }
        cursor = next_parent;
    }
    visited == mounts.len() && active_unrestricted
}

#[cfg(all(unix, any(target_os = "macos", test)))]
pub(super) fn resolve_macos_group_probe(
    ps: io::Result<Answer>,
    raw_pgid: u32,
    check_group_absent: impl FnOnce() -> io::Result<bool>,
) -> io::Result<GroupProbeStatus> {
    if let Ok(Answer { succeeded: true, text }) = ps {
        return parse_ps_group_stop_state(&text, raw_pgid)
            .ok_or_else(|| io::Error::other("inconclusive process group inspection"));
    }
    match check_group_absent() {
        Ok(true) => Ok(GroupProbeStatus::NoLiveMembers),
        Ok(false) => Ok(GroupProbeStatus::LiveMembersRemain),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            Ok(GroupProbeStatus::RestrictedVisibility)
        }
        Err(err) => Err(err),
    }
}

#[cfg(all(unix, any(target_os = "linux", test)))]
pub(super) fn is_proc_vanished_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3)
}

#[cfg(all(unix, any(target_os = "linux", test)))]
pub(super) fn read_proc_dir_entries(
    proc_root: &std::path::Path,
) -> io::Result<Vec<io::Result<std::ffi::OsString>>> {
    Ok(std::fs::read_dir(proc_root)?
        .map(|entry| entry.map(|dir_entry| dir_entry.file_name()))
        .collect())
}

#[cfg(all(unix, any(target_os = "linux", test)))]
pub(super) fn probe_linux_process_group_stopped_in(
    proc_root: &std::path::Path,
    pgid: PosixPid,
    is_absent: &mut dyn FnMut() -> io::Result<bool>,
    read_entries: &mut dyn FnMut(
        &std::path::Path,
    ) -> io::Result<Vec<io::Result<std::ffi::OsString>>>,
) -> io::Result<GroupProbeStatus> {
    if is_absent()? {
        return Ok(GroupProbeStatus::NoLiveMembers);
    }
    let mountinfo = std::fs::read_to_string(proc_root.join("self/mountinfo"))?;
    if !proc_mountinfo_has_unrestricted_visibility(&mountinfo) {
        return Ok(GroupProbeStatus::RestrictedVisibility);
    }
    for entry in read_entries(proc_root)? {
        let name = entry?;
        let Some(pid_str) = name.to_str() else {
            continue;
        };
        let Ok(member_pid) = pid_str.parse::<u32>() else {
            continue;
        };
        let pid_dir = proc_root.join(member_pid.to_string());
        let stat = match std::fs::read(pid_dir.join("stat")) {
            Ok(content) => content,
            Err(err) if is_proc_vanished_error(&err) => continue,
            Err(err) => return Err(err),
        };
        let stat_pgid = parse_proc_stat_pgid(&stat);
        if stat_pgid.is_malformed() {
            return Err(io::Error::other("malformed /proc stat during group inspection"));
        }
        if stat_pgid.can_skip_in_group_scan(pgid) {
            continue;
        }
        let status_bytes = match std::fs::read(pid_dir.join("status")) {
            Ok(content) => content,
            Err(err) if is_proc_vanished_error(&err) => continue,
            Err(err) => return Err(err),
        };
        let status = String::from_utf8_lossy(&status_bytes);
        let probe = parse_proc_status_is_waitable_zombie(&status);
        if probe.allows_group_scan_continue() {
            continue;
        }
        if probe.has_live_member() {
            return Ok(GroupProbeStatus::LiveMembersRemain);
        }
        return Err(io::Error::other("malformed /proc status during group inspection"));
    }
    Ok(GroupProbeStatus::NoLiveMembers)
}

#[cfg(unix)]
pub(super) fn probe_process_group_stopped(pgid: PosixPid) -> io::Result<GroupProbeStatus> {
    #[cfg(target_os = "macos")]
    {
        resolve_macos_group_probe(ask_about_group(pgid), pgid.as_u32(), || {
            process_group_is_absent_via_kill_zero(pgid)
        })
    }
    #[cfg(target_os = "linux")]
    {
        probe_linux_process_group_stopped_in(
            std::path::Path::new("/proc"),
            pgid,
            &mut || process_group_is_absent_via_kill_zero(pgid),
            &mut read_proc_dir_entries,
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        if process_group_is_absent_via_kill_zero(pgid)? {
            Ok(GroupProbeStatus::NoLiveMembers)
        } else {
            Err(io::Error::other("inconclusive process group inspection"))
        }
    }
}

#[cfg(any(all(unix, not(any(target_os = "linux", target_os = "macos"))), test))]
pub(super) fn parse_ps_leader_is_zombie(stdout: &str) -> Option<bool> {
    let mut lines = stdout.lines().map(str::trim).filter(|line| !line.is_empty());
    let stat = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    Some(stat.starts_with('Z'))
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_proc_status_is_waitable_zombie(status: &str) -> ProcStatusZombieProbe {
    let mut state_char: Option<char> = None;
    let mut thread_count: Option<u32> = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("State:") {
            state_char = rest.trim().chars().next();
        } else if let Some(rest) = line.strip_prefix("Threads:") {
            thread_count = rest.trim().parse::<u32>().ok();
        }
    }
    let (Some(state), Some(threads)) = (state_char, thread_count) else {
        return ProcStatusZombieProbe::Malformed;
    };
    if threads == 0 {
        return ProcStatusZombieProbe::Gone;
    }
    if (state == 'Z' || state == 'X') && threads == 1 {
        ProcStatusZombieProbe::WaitableZombie
    } else {
        ProcStatusZombieProbe::Alive
    }
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_ps_linux_is_waitable_zombie(stdout: &str) -> Option<bool> {
    let mut rows = stdout.lines().filter_map(|line| {
        let mut parts = line.split_whitespace();
        let stat = parts.next()?;
        Some((stat, parts))
    });
    let (stat, mut parts) = rows.next()?;
    if rows.next().is_some() {
        return None;
    }
    let nlwp = parts.next()?.parse::<u32>().ok().filter(|&count| count > 0)?;
    if parts.next().is_some() {
        return None;
    }
    Some(stat.starts_with('Z') && nlwp == 1)
}

#[cfg(all(unix, any(target_os = "linux", test)))]
pub(super) fn probe_linux_leader_is_zombie_in(
    proc_root: &std::path::Path,
    pid: PosixPid,
    ask_ps: &mut dyn FnMut(&str) -> io::Result<Answer>,
) -> io::Result<bool> {
    let raw_pid = pid.as_u32();
    if let Ok(status_bytes) = std::fs::read(proc_root.join(raw_pid.to_string()).join("status")) {
        let status = String::from_utf8_lossy(&status_bytes);
        return match parse_proc_status_is_waitable_zombie(&status) {
            ProcStatusZombieProbe::WaitableZombie => Ok(true),
            ProcStatusZombieProbe::Alive => Ok(false),
            ProcStatusZombieProbe::Gone => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "child process vanished while reading /proc status",
            )),
            ProcStatusZombieProbe::Malformed => {
                Err(io::Error::other("failed to parse /proc child process status"))
            }
        };
    }
    let pid_arg = raw_pid.to_string();
    let output = ask_ps(&pid_arg)?;
    if !output.succeeded {
        return Err(io::Error::other("failed to inspect child process state"));
    }
    parse_ps_linux_is_waitable_zombie(&output.text)
        .ok_or_else(|| io::Error::other("malformed ps output while probing child state"))
}

#[cfg(unix)]
pub(super) fn probe_leader_is_zombie(pid: PosixPid) -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        use rustix::io::{Errno, retry_on_intr};
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};

        // Keep the leader waitable until the runner has checked its process group.
        let options = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        Pid::from_raw(pid.as_u32().cast_signed())
            .ok_or(Errno::INVAL)
            .and_then(|pid| retry_on_intr(|| waitid(WaitId::Pid(pid), options)))
            .map(|status| status.is_some())
            .map_err(|error| io::Error::from_raw_os_error(error.raw_os_error()))
    }
    #[cfg(target_os = "linux")]
    {
        probe_linux_leader_is_zombie_in(std::path::Path::new("/proc"), pid, &mut |_pid_arg| {
            let args = CommandArgs::from_validated_array([
                static_command_arg!("-o"),
                static_command_arg!("stat=,nlwp="),
                static_command_arg!("-p"),
                CommandArg::from(pid.as_u32()),
            ]);
            ask(&ProgramName::PS, &args, Reads::Stdout)
        })
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let args = CommandArgs::from_validated_array([
            static_command_arg!("-o"),
            static_command_arg!("stat="),
            static_command_arg!("-p"),
            CommandArg::from(pid.as_u32()),
        ]);
        ask(&ProgramName::PS, &args, Reads::Stdout).and_then(|output| {
            if output.succeeded {
                Ok(parse_ps_leader_is_zombie(&output.text).unwrap_or(false))
            } else {
                Err(io::Error::other("failed to inspect child process state"))
            }
        })
    }
}

pub(super) fn status_to_process_exit(status: ExitStatus) -> ProcessExit {
    status
        .code()
        .and_then(|raw| u8::try_from(raw).ok())
        .map_or(ProcessExit::Signaled, |byte| ProcessExit::Exited(ExitCode::new(byte)))
}
