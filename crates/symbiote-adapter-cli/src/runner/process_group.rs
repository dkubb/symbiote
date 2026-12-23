//! POSIX process-group signaling, zombie probing, and exit status helpers.

use core::num::NonZeroU32;
#[cfg(unix)]
use std::io;
use std::process::ExitStatus;
#[cfg(unix)]
use std::process::{Command, Stdio};

#[cfg(verus_keep_ghost)]
use vstd::prelude::View;

use super::types::{ExitCode, ProcessExit};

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
    /// Signaling the process group returned permission denied (`EPERM`); callers
    /// must verify whether every remaining member is a zombie before treating
    /// the signal as satisfied.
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

        /// Return `true` when a zombie-only group inspection is required before
        /// accepting this outcome.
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
    let target = format!("-{}", pgid.as_u32());
    let output = Command::new("/bin/kill")
        .env_clear()
        .args(["-s", "KILL", "--", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    classify_kill_output(output.status.success(), &stderr)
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
    Err(io::Error::other("inconclusive process group existence check"))
}

#[cfg(unix)]
pub(super) fn process_group_is_absent_via_kill_zero(pgid: PosixPid) -> io::Result<bool> {
    let target = format!("-{}", pgid.as_u32());
    let output = Command::new("/bin/kill")
        .env_clear()
        .args(["-0", "--", &target])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    classify_kill_zero_output(output.status.success(), &stderr)
}

#[cfg(target_os = "macos")]
pub(super) fn process_group_has_only_zombies(leader_pid: PosixPid) -> io::Result<bool> {
    let raw_pid = leader_pid.as_u32();
    let pgid_arg = raw_pid.to_string();
    let output = Command::new("/bin/ps")
        .env_clear()
        .args(["-o", "pid=,pgid=,stat=", "-g", &pgid_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Ok(false);
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_ps_group_has_only_zombies(&stdout, raw_pid).unwrap_or(false))
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_proc_stat_pgid(stat: &[u8]) -> Option<u32> {
    let close_paren = stat.iter().rposition(|&byte| byte == b')')?;
    let (_, after_comm_bytes) = stat.split_at(close_paren + 1);
    let after_comm = core::str::from_utf8(after_comm_bytes).ok()?;
    let mut fields = after_comm.split_whitespace();
    let _state = fields.next()?;
    let _ppid = fields.next()?;
    fields.next()?.parse::<u32>().ok()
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
        let unrestricted = if fstype == "proc" {
            right_fields.next().is_some_and(|super_opts| {
                mount_opts
                    .split(',')
                    .chain(super_opts.split(','))
                    .filter_map(|opt| opt.strip_prefix("hidepid="))
                    .all(|value| matches!(value, "0" | "off"))
            })
        } else {
            false
        };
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
    ps_success: bool,
    ps_stdout: &str,
    raw_pgid: u32,
    check_group_absent: &mut dyn FnMut() -> io::Result<bool>,
) -> io::Result<GroupProbeStatus> {
    if ps_success {
        return parse_ps_group_stop_state(ps_stdout, raw_pgid)
            .ok_or_else(|| io::Error::other("inconclusive process group inspection"));
    }
    if check_group_absent()? {
        return Ok(GroupProbeStatus::NoLiveMembers);
    }
    Err(io::Error::other("inconclusive process group inspection"))
}

#[cfg(unix)]
pub(super) fn probe_process_group_stopped(pgid: PosixPid) -> io::Result<GroupProbeStatus> {
    #[cfg(target_os = "macos")]
    {
        let raw_pgid = pgid.as_u32();
        let pgid_arg = raw_pgid.to_string();
        let output = Command::new("/bin/ps")
            .env_clear()
            .args(["-o", "pid=,pgid=,stat=", "-g", &pgid_arg])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        resolve_macos_group_probe(output.status.success(), &stdout, raw_pgid, &mut || {
            process_group_is_absent_via_kill_zero(pgid)
        })
    }
    #[cfg(target_os = "linux")]
    {
        let raw_pgid = pgid.as_u32();
        if process_group_is_absent_via_kill_zero(pgid)? {
            return Ok(GroupProbeStatus::NoLiveMembers);
        }
        let mountinfo = std::fs::read_to_string("/proc/self/mountinfo")?;
        if !proc_mountinfo_has_unrestricted_visibility(&mountinfo) {
            return Ok(GroupProbeStatus::RestrictedVisibility);
        }
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(pid_str) = name.to_str() else {
                continue;
            };
            let Ok(member_pid) = pid_str.parse::<u32>() else {
                continue;
            };
            let stat = match std::fs::read(format!("/proc/{member_pid}/stat")) {
                Ok(content) => content,
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };
            let Some(group_id) = parse_proc_stat_pgid(&stat) else {
                return Err(io::Error::other("malformed /proc stat during group inspection"));
            };
            if group_id != raw_pgid {
                continue;
            }
            let status_bytes = match std::fs::read(format!("/proc/{member_pid}/status")) {
                Ok(content) => content,
                Err(err)
                    if err.kind() == io::ErrorKind::NotFound || err.raw_os_error() == Some(3) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            };
            let status = String::from_utf8_lossy(&status_bytes);
            match parse_proc_status_is_waitable_zombie(&status) {
                Some(true) => {}
                Some(false) => return Ok(GroupProbeStatus::LiveMembersRemain),
                None => {
                    return Err(io::Error::other("malformed /proc status during group inspection"));
                }
            }
        }
        Ok(GroupProbeStatus::NoLiveMembers)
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

#[cfg(any(all(unix, not(target_os = "linux")), test))]
pub(super) fn parse_ps_leader_is_zombie(stdout: &str) -> Option<bool> {
    let mut lines = stdout.lines().map(str::trim).filter(|line| !line.is_empty());
    let stat = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    Some(stat.starts_with('Z'))
}

#[cfg(any(target_os = "linux", test))]
pub(super) fn parse_proc_status_is_waitable_zombie(status: &str) -> Option<bool> {
    let mut state_char: Option<char> = None;
    let mut thread_count: Option<u32> = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("State:") {
            state_char = rest.trim().chars().next();
        } else if let Some(rest) = line.strip_prefix("Threads:") {
            thread_count = rest.trim().parse::<u32>().ok().filter(|&count| count > 0);
        }
    }
    let state = state_char?;
    let threads = thread_count?;
    Some((state == 'Z' || state == 'X') && threads == 1)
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

#[cfg(unix)]
pub(super) fn probe_leader_is_zombie(pid: PosixPid) -> io::Result<bool> {
    let raw_pid = pid.as_u32();
    #[cfg(target_os = "linux")]
    {
        if let Ok(status_bytes) = std::fs::read(format!("/proc/{raw_pid}/status")) {
            let status = String::from_utf8_lossy(&status_bytes);
            return parse_proc_status_is_waitable_zombie(&status)
                .ok_or_else(|| io::Error::other("failed to parse /proc child process status"));
        }
        let pid_arg = raw_pid.to_string();
        let output = Command::new("/bin/ps")
            .env_clear()
            .args(["-o", "stat=,nlwp=", "-p", &pid_arg])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other("failed to inspect child process state"));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_ps_linux_is_waitable_zombie(&stdout)
            .ok_or_else(|| io::Error::other("malformed ps output while probing child state"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let pid_arg = raw_pid.to_string();
        let output = Command::new("/bin/ps")
            .env_clear()
            .args(["-o", "stat=", "-p", &pid_arg])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other("failed to inspect child process state"));
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        Ok(parse_ps_leader_is_zombie(&stdout).unwrap_or(false))
    }
}

pub(super) fn status_to_process_exit(status: ExitStatus) -> ProcessExit {
    status
        .code()
        .and_then(|raw| u8::try_from(raw).ok())
        .map_or(ProcessExit::Signaled, |byte| ProcessExit::Exited(ExitCode::new(byte)))
}
