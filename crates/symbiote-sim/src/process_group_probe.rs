//! Independent Verus-verified simulator model for Linux and macOS `ps` process-table rows.
//!
//! Classifies process-group liveness without calling `symbiote-adapter-cli`
//! process-group policy so the simulator can independently prove production stop
//! confirmation wrong.
//!
//! ## Platform Dialect Scope and `/proc` Visibility Boundary
//!
//! - Uses POSIX-style separate `-o` field flags with the BSD/procps `stat` extension
//!   rather than claiming `stat` is POSIX-standard:
//!   - **macOS / BSD (`PsDialect::BsdTwoColumn`)**: `ps -e -o pgid= -o stat=`.
//!     A row whose leading `stat` byte is `Z` (zombie) or `X` (dead) counts as ended.
//!   - **Linux (`PsDialect::LinuxNlwp`)**: `ps -e -o pgid= -o nlwp= -o stat=`.
//!     On Linux `ps` reports `Zsl` when a process's main thread has exited while
//!     worker threads still run, so a `Z` or `X` process counts as ended **only**
//!     when `nlwp == 1` and counts as live whenever `nlwp > 1`.
//!     A process that vanishes during the scan usually appears as `4294967295 1 X+`.
//!     In a very rare race with `exec` in another thread, that row can belong to a
//!     process that still lives; `ps` output does not tell the two apart.
//! - On Linux systems mounting `/proc` with `hidepid=1` or `hidepid=2`, `ps` can
//!   observe only processes visible to the caller's credentials; groups owned by
//!   other users are outside this probe's visibility boundary.
//! - Both dialects ignore well-formed rows of group `0` (kernel threads) and of
//!   vanished processes: group `-1` on macOS/BSD, group `4294967295` on Linux.
//! - Non-zero exit, spawn/helper failure, timeout, empty output, unterminated
//!   non-empty output, non-ASCII whitespace, any other PGID outside
//!   `1..=2_147_483_647`, or any malformed row fail closed.

use core::num::NonZeroU32;

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, View, int};

use crate::oracle::OracleError;

/// Maximum valid signed POSIX process-group identifier (`i32::MAX as u32`).
pub const MAX_PROBE_PGID: u32 = i32::MAX as u32;

// procps-ng's pr_pgid prints the -1 from Linux's do_task_stat with %u.
const LINUX_VANISHED_PGID: &str = "4294967295";

/// Bounded Unix process-group identifier (`1..=2_147_483_647`) for simulator probes.
///
/// Backed by [`NonZeroU32`] so `0` (which matches kernel threads on Linux and
/// the caller's own group under `kill -0`) and values above `i32::MAX` are
/// unrepresentable.
#[verin::domain(1..=2_147_483_647)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProbePgid(NonZeroU32);

const _: () = assert!(core::mem::size_of::<Option<ProbePgid>>() == core::mem::size_of::<u32>());

impl ProbePgid {
    /// Maximum representable process-group identifier (`2_147_483_647`).
    pub const MAX: Self = Self::const_new::<MAX_PROBE_PGID>();
}

/// Closed result of probing whether any living member of a Unix process group remains.
///
/// Probe execution or parsing failures are returned as `Err` rather than coerced
/// into [`Self::Dead`], preventing broken probes from passing vacuously.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProcessGroupProbeStatus {
    /// At least one member of the process group is still alive (not ended).
    #[verin(wire = "alive")]
    Alive,
    /// No living member of the process group remains (absent or all members ended).
    #[verin(wire = "dead")]
    Dead,
}

/// Closed OS `ps` column dialect inspected by the simulator process-group probe.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PsDialect {
    /// Two-column BSD/macOS format: `ps -e -o pgid= -o stat=`.
    #[verin(wire = "bsd_two_column")]
    BsdTwoColumn,
    /// Three-column Linux format: `ps -e -o pgid= -o nlwp= -o stat=`.
    #[verin(wire = "linux_nlwp")]
    LinuxNlwp,
}

#[cfg(feature = "adapters")]
impl PsDialect {
    /// Return the validated `ps` command-line arguments (with separate `-o` flags) for this dialect.
    #[must_use]
    pub fn command_args(self) -> symbiote_adapter_cli::CommandArgs {
        match self {
            Self::BsdTwoColumn => symbiote_adapter_cli::CommandArgs::from_validated_array([
                symbiote_adapter_cli::static_command_arg!("-e"),
                symbiote_adapter_cli::static_command_arg!("-o"),
                symbiote_adapter_cli::static_command_arg!("pgid="),
                symbiote_adapter_cli::static_command_arg!("-o"),
                symbiote_adapter_cli::static_command_arg!("stat="),
            ]),
            Self::LinuxNlwp => symbiote_adapter_cli::CommandArgs::from_validated_array([
                symbiote_adapter_cli::static_command_arg!("-e"),
                symbiote_adapter_cli::static_command_arg!("-o"),
                symbiote_adapter_cli::static_command_arg!("pgid="),
                symbiote_adapter_cli::static_command_arg!("-o"),
                symbiote_adapter_cli::static_command_arg!("nlwp="),
                symbiote_adapter_cli::static_command_arg!("-o"),
                symbiote_adapter_cli::static_command_arg!("stat="),
            ]),
        }
    }
}

/// Native `ps` dialect for the compiled target operating system.
#[cfg(target_os = "linux")]
pub const HOST_PS_DIALECT: PsDialect = PsDialect::LinuxNlwp;

/// Native `ps` dialect for the compiled target operating system.
#[cfg(not(target_os = "linux"))]
pub const HOST_PS_DIALECT: PsDialect = PsDialect::BsdTwoColumn;

/// Closed liveness classification of one parsed `ps` member state.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PsMemberState {
    /// Member has at least one running or non-ended thread.
    #[verin(wire = "live")]
    Live,
    /// Member has ended (`Z` zombie or `X` dead, with `nlwp == 1` on Linux).
    #[verin(wire = "ended")]
    Ended,
}

/// Closed failure classification when scanning `ps` process-table rows fails closed.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PsScanFailure {
    /// `ps` exited cleanly but emitted zero process rows.
    #[verin(wire = "empty_output")]
    EmptyOutput,
    /// At least one non-empty line in `ps` output was malformed or unterminated.
    #[verin(wire = "malformed_output")]
    MalformedOutput,
}

/// Closed accumulator state for folding parsed `ps` process-table rows.
#[verin::closed_set]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PsRowScanState {
    /// No valid process row has been observed yet.
    #[verin(wire = "empty")]
    Empty,
    /// At least one valid process row was observed and no live member of the target group was seen.
    #[verin(wire = "no_live_members")]
    NoLiveMembers,
    /// At least one live member of the target process group was observed.
    #[verin(wire = "live_member_seen")]
    LiveMemberSeen,
    /// At least one malformed row was observed (absorbing error state).
    #[verin(wire = "malformed")]
    Malformed,
}

verin::verus! {
    /// Classification of one non-empty line from `ps` relative to a target `ProbePgid`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum PsRowObservation {
        /// Valid row belonging to the target process group with classified member state.
        TargetMember(PsMemberState),
        /// Valid row belonging to another process group, kernel thread (`0`), or vanished process.
        OtherRow,
        /// Non-empty row that failed column, PGID, thread-count, or `stat` validation.
        Malformed,
    }

    impl ProbePgid {
        /// Return the validated process-group identifier (`1..=2_147_483_647`).
        #[inline]
        #[must_use]
        pub const fn as_u32(self) -> (out: u32)
            ensures
                out == self@,
                1 <= out && out <= 2_147_483_647,
        {
            self.as_inner().get()
        }

        /// Validate a raw `u32` process-group identifier into `1..=2_147_483_647`.
        #[inline]
        #[must_use]
        pub const fn try_from_u32(raw: u32) -> (out: Option<Self>)
            ensures
                match out {
                    Some(pgid) => pgid@ == raw && 1 <= raw && raw <= 2_147_483_647,
                    None => raw == 0 || raw > 2_147_483_647,
                },
        {
            match NonZeroU32::new(raw) {
                None => None,
                Some(nz) => match Self::try_new(nz) {
                    Ok(pgid) => Some(pgid),
                    Err(_) => None,
                },
            }
        }
    }

    impl ProcessGroupProbeStatus {
        /// Spec predicate for [`Self::is_alive`].
        pub open spec fn spec_is_alive(self) -> bool {
            self == ProcessGroupProbeStatus::Alive
        }

        /// Spec predicate for [`Self::is_dead`].
        pub open spec fn spec_is_dead(self) -> bool {
            self == ProcessGroupProbeStatus::Dead
        }

        /// Return `true` if and only if at least one living member remains.
        #[inline]
        #[must_use]
        pub const fn is_alive(self) -> (out: bool)
            ensures
                out == self.spec_is_alive(),
        {
            matches!(self, Self::Alive)
        }

        /// Return `true` if and only if no living member remains.
        #[inline]
        #[must_use]
        pub const fn is_dead(self) -> (out: bool)
            ensures
                out == self.spec_is_dead(),
        {
            matches!(self, Self::Dead)
        }
    }

    /// Formal proof that [`ProcessGroupProbeStatus::is_alive`] and
    /// [`ProcessGroupProbeStatus::is_dead`] strictly partition all probe statuses.
    pub proof fn lemma_process_group_probe_status_partition(status: ProcessGroupProbeStatus)
        ensures
            status.spec_is_alive() != status.spec_is_dead(),
    {
    }

    /// Spec predicate for valid leading Linux/macOS `ps` `stat` state bytes.
    ///
    /// Covers Linux procps-ng (`D`, `I`, `P`, `R`, `S`, `T`, `t`, `W`, `X`, `Z`, `?`)
    /// and macOS/BSD `ps` (`I`, `R`, `S`, `T`, `U`, `Z`, `?`).
    pub open spec fn spec_is_valid_ps_stat_first_byte(byte: u8) -> bool {
        byte == b'D'
            || byte == b'I'
            || byte == b'P'
            || byte == b'R'
            || byte == b'S'
            || byte == b'T'
            || byte == b't'
            || byte == b'U'
            || byte == b'W'
            || byte == b'X'
            || byte == b'Z'
            || byte == b'?'
    }

    /// Spec predicate for leading `ps` `stat` bytes that mean an ended state (`Z` or `X`).
    pub open spec fn spec_is_ended_ps_stat_first_byte(byte: u8) -> bool {
        byte == b'Z' || byte == b'X'
    }

    /// Spec predicate for valid trailing `ps` `stat` modifier bytes under `dialect`.
    ///
    /// - [`PsDialect::BsdTwoColumn`]: macOS/BSD `ps(1)` modifiers
    ///   (`+`, `<`, `>`, `A`, `E`, `L`, `N`, `S`, `V`, `W`, `X`, `s`).
    /// - [`PsDialect::LinuxNlwp`]: Linux procps-ng `ps(1)` modifiers
    ///   (`+`, `<`, `L`, `N`, `l`, `s`).
    pub open spec fn spec_is_valid_ps_stat_modifier_byte(dialect: PsDialect, byte: u8) -> bool {
        match dialect {
            PsDialect::BsdTwoColumn => {
                byte == b'+'
                    || byte == b'<'
                    || byte == b'>'
                    || byte == b'A'
                    || byte == b'E'
                    || byte == b'L'
                    || byte == b'N'
                    || byte == b'S'
                    || byte == b'V'
                    || byte == b'W'
                    || byte == b'X'
                    || byte == b's'
            }
            PsDialect::LinuxNlwp => {
                byte == b'+'
                    || byte == b'<'
                    || byte == b'L'
                    || byte == b'N'
                    || byte == b'l'
                    || byte == b's'
            }
        }
    }

    /// Spec predicate asserting every trailing modifier byte in `bytes[1..]` is
    /// valid for `dialect`.
    pub open spec fn spec_all_valid_ps_stat_modifiers(
        dialect: PsDialect,
        bytes: Seq<u8>,
    ) -> bool {
        forall|i: int|
            1 <= i < bytes.len()
                ==> spec_is_valid_ps_stat_modifier_byte(dialect, #[trigger] bytes[i])
    }

    /// Spec classifier for the leading byte of a `ps` `stat` field.
    pub open spec fn spec_classify_ps_stat_first_byte(byte: u8) -> Option<PsMemberState> {
        if !spec_is_valid_ps_stat_first_byte(byte) {
            None
        } else if spec_is_ended_ps_stat_first_byte(byte) {
            Some(PsMemberState::Ended)
        } else {
            Some(PsMemberState::Live)
        }
    }

    /// Spec classifier for a full `ps` `stat` token byte sequence under `dialect`.
    pub open spec fn spec_classify_ps_stat_bytes(
        dialect: PsDialect,
        bytes: Seq<u8>,
    ) -> Option<PsMemberState> {
        if bytes.len() == 0 || !spec_all_valid_ps_stat_modifiers(dialect, bytes) {
            None
        } else {
            spec_classify_ps_stat_first_byte(bytes[0])
        }
    }

    /// Spec classifier combining a Linux `ps` `stat` state with the `nlwp` thread count.
    ///
    /// For a process that has not vanished, zero threads is malformed (`None`).
    /// A process with leading `Z` or `X` counts as ended if and only if `nlwp == 1`.
    /// Multi-threaded processes (`nlwp > 1`), such as Linux `Zsl` when only the
    /// main thread exited, remain live.
    pub open spec fn spec_classify_linux_nlwp_member(
        stat_state: PsMemberState,
        nlwp: u32,
    ) -> Option<PsMemberState> {
        if nlwp == 0 {
            None
        } else if stat_state == PsMemberState::Ended && nlwp == 1 {
            Some(PsMemberState::Ended)
        } else {
            Some(PsMemberState::Live)
        }
    }

    /// Classify the leading byte of a `ps` `stat` column token.
    ///
    /// Returns `Some(PsMemberState::Ended)` for `Z` or `X`, `Some(PsMemberState::Live)`
    /// for any other valid Linux/macOS leading state code (`D`, `I`, `P`, `R`, `S`,
    /// `T`, `t`, `U`, `W`, `?`), and `None` for any invalid leading byte.
    #[inline]
    #[must_use]
    pub const fn classify_ps_stat_first_byte(byte: u8) -> (out: Option<PsMemberState>)
        ensures
            out == spec_classify_ps_stat_first_byte(byte),
    {
        if byte == b'Z' || byte == b'X' {
            Some(PsMemberState::Ended)
        } else if byte == b'D'
            || byte == b'I'
            || byte == b'P'
            || byte == b'R'
            || byte == b'S'
            || byte == b'T'
            || byte == b't'
            || byte == b'U'
            || byte == b'W'
            || byte == b'?'
        {
            Some(PsMemberState::Live)
        } else {
            None
        }
    }

    /// Return `true` if `byte` is a recognized `ps` `stat` trailing modifier under `dialect`.
    #[inline]
    #[must_use]
    pub const fn is_valid_ps_stat_modifier_byte(dialect: PsDialect, byte: u8) -> (out: bool)
        ensures
            out == spec_is_valid_ps_stat_modifier_byte(dialect, byte),
    {
        match dialect {
            PsDialect::BsdTwoColumn => {
                byte == b'+'
                    || byte == b'<'
                    || byte == b'>'
                    || byte == b'A'
                    || byte == b'E'
                    || byte == b'L'
                    || byte == b'N'
                    || byte == b'S'
                    || byte == b'V'
                    || byte == b'W'
                    || byte == b'X'
                    || byte == b's'
            }
            PsDialect::LinuxNlwp => {
                byte == b'+'
                    || byte == b'<'
                    || byte == b'L'
                    || byte == b'N'
                    || byte == b'l'
                    || byte == b's'
            }
        }
    }

    /// Combine a Linux `ps` `stat` classification with the `nlwp` thread count of a
    /// process that has not vanished.
    ///
    /// Returns `None` when `nlwp == 0`, `Some(PsMemberState::Ended)` only when
    /// `stat_state == PsMemberState::Ended && nlwp == 1`, and `Some(PsMemberState::Live)`
    /// otherwise (including Linux multi-threaded `Zsl` with `nlwp > 1`).
    #[inline]
    #[must_use]
    pub const fn classify_linux_nlwp_member(
        stat_state: PsMemberState,
        nlwp: u32,
    ) -> (out: Option<PsMemberState>)
        ensures
            out == spec_classify_linux_nlwp_member(stat_state, nlwp),
    {
        if nlwp == 0 {
            None
        } else if matches!(stat_state, PsMemberState::Ended) && nlwp == 1 {
            Some(PsMemberState::Ended)
        } else {
            Some(PsMemberState::Live)
        }
    }

    /// Formal proof that [`classify_ps_stat_first_byte`] classifies `Z` and `X` as
    /// ended, every other valid Linux/macOS state code as live, and rejects all other bytes.
    pub proof fn lemma_ps_stat_first_byte_partition(byte: u8)
        ensures
            spec_classify_ps_stat_first_byte(b'Z') == Some(PsMemberState::Ended),
            spec_classify_ps_stat_first_byte(b'X') == Some(PsMemberState::Ended),
            spec_is_valid_ps_stat_first_byte(byte) <==> spec_classify_ps_stat_first_byte(byte) is Some,
            (spec_classify_ps_stat_first_byte(byte) == Some(PsMemberState::Ended))
                <==> (byte == b'Z' || byte == b'X'),
            (spec_classify_ps_stat_first_byte(byte) == Some(PsMemberState::Live))
                <==> (spec_is_valid_ps_stat_first_byte(byte) && byte != b'Z' && byte != b'X'),
    {
    }

    /// Formal proof that Linux multi-threaded zombie leaders (`nlwp > 1`, e.g. `Zsl`)
    /// count as live, single-threaded `Z`/`X` (`nlwp == 1`) count as ended, and
    /// `nlwp == 0` fails closed for a process that has not vanished.
    pub proof fn lemma_linux_nlwp_multithreaded_zombie_is_live(
        stat_state: PsMemberState,
        nlwp: u32,
    )
        ensures
            spec_classify_linux_nlwp_member(stat_state, 0) is None,
            spec_classify_linux_nlwp_member(PsMemberState::Ended, 1)
                == Some(PsMemberState::Ended),
            nlwp > 1 ==> spec_classify_linux_nlwp_member(PsMemberState::Ended, nlwp)
                == Some(PsMemberState::Live),
            nlwp >= 1 ==> spec_classify_linux_nlwp_member(PsMemberState::Live, nlwp)
                == Some(PsMemberState::Live),
    {
    }

    /// Formal proof that BSD-only modifiers (`>`, `A`, `E`, `S`, `V`, `W`, `X`)
    /// are rejected under [`PsDialect::LinuxNlwp`] and Linux-only modifier `l`
    /// is rejected under [`PsDialect::BsdTwoColumn`], while shared modifiers
    /// (`+`, `<`, `L`, `N`, `s`) are accepted by both dialects.
    pub proof fn lemma_ps_stat_modifier_dialect_isolation(byte: u8)
        ensures
            (byte == b'>'
                || byte == b'A'
                || byte == b'E'
                || byte == b'S'
                || byte == b'V'
                || byte == b'W'
                || byte == b'X')
                ==> (spec_is_valid_ps_stat_modifier_byte(PsDialect::BsdTwoColumn, byte)
                    && !spec_is_valid_ps_stat_modifier_byte(PsDialect::LinuxNlwp, byte)),
            spec_is_valid_ps_stat_modifier_byte(PsDialect::LinuxNlwp, b'l'),
            !spec_is_valid_ps_stat_modifier_byte(PsDialect::BsdTwoColumn, b'l'),
            (byte == b'+' || byte == b'<' || byte == b'L' || byte == b'N' || byte == b's')
                ==> (spec_is_valid_ps_stat_modifier_byte(PsDialect::BsdTwoColumn, byte)
                    && spec_is_valid_ps_stat_modifier_byte(PsDialect::LinuxNlwp, byte)),
    {
    }

    /// Formal proof that any token containing a trailing modifier invalid for
    /// `dialect` is rejected by [`spec_classify_ps_stat_bytes`].
    pub proof fn lemma_ps_stat_bytes_rejects_invalid_modifier(
        dialect: PsDialect,
        bytes: Seq<u8>,
        idx: int,
    )
        requires
            1 <= idx < bytes.len(),
            !spec_is_valid_ps_stat_modifier_byte(dialect, bytes[idx]),
        ensures
            spec_classify_ps_stat_bytes(dialect, bytes) is None,
    {
        assert(!spec_all_valid_ps_stat_modifiers(dialect, bytes));
    }

    /// Validate and classify the bytes of a `ps` `stat` token under `dialect`.
    ///
    /// Requires a recognized leading state byte followed by zero or more
    /// trailing modifier bytes recognized by `dialect` (`+`, `<`, `>`, `A`,
    /// `E`, `L`, `N`, `S`, `V`, `W`, `X`, `s` for [`PsDialect::BsdTwoColumn`];
    /// `+`, `<`, `L`, `N`, `l`, `s` for [`PsDialect::LinuxNlwp`]). Trailing
    /// modifier characters never flip a live leading state into ended, and
    /// cross-dialect or unrecognized tokens such as Linux `ZA` or `Zgarbage`
    /// are rejected as malformed.
    #[must_use]
    pub fn classify_ps_stat_bytes(dialect: PsDialect, bytes: &[u8]) -> (out: Option<PsMemberState>)
        ensures
            out == spec_classify_ps_stat_bytes(dialect, bytes@),
    {
        if bytes.is_empty() {
            return None;
        }
        if let Some(first_state) = classify_ps_stat_first_byte(bytes[0]) {
            let mut idx: usize = 1;
            while idx < bytes.len()
                invariant
                    1 <= idx <= bytes@.len(),
                    forall|k: int|
                        1 <= k < idx
                            ==> spec_is_valid_ps_stat_modifier_byte(dialect, #[trigger] bytes@[k]),
                decreases bytes@.len() - idx,
            {
                if !is_valid_ps_stat_modifier_byte(dialect, bytes[idx]) {
                    proof {
                        assert(!spec_is_valid_ps_stat_modifier_byte(dialect, bytes@[idx as int]));
                        assert(!spec_all_valid_ps_stat_modifiers(dialect, bytes@));
                    }
                    return None;
                }
                idx += 1;
            }
            Some(first_state)
        } else {
            None
        }
    }

    impl PsRowScanState {
        /// Spec transition for folding one parsed `ps` row into the scan state.
        pub open spec fn spec_step(self, row: PsRowObservation) -> PsRowScanState {
            match (self, row) {
                (PsRowScanState::Malformed, _) | (_, PsRowObservation::Malformed) => {
                    PsRowScanState::Malformed
                }
                (PsRowScanState::LiveMemberSeen, _)
                | (_, PsRowObservation::TargetMember(PsMemberState::Live)) => {
                    PsRowScanState::LiveMemberSeen
                }
                (
                    PsRowScanState::Empty | PsRowScanState::NoLiveMembers,
                    PsRowObservation::OtherRow | PsRowObservation::TargetMember(PsMemberState::Ended),
                ) => PsRowScanState::NoLiveMembers,
            }
        }

        /// Spec finalizer mapping the terminal scan state to a probe status or fail-closed error.
        pub open spec fn spec_finish(self) -> Result<ProcessGroupProbeStatus, PsScanFailure> {
            match self {
                PsRowScanState::LiveMemberSeen => Ok(ProcessGroupProbeStatus::Alive),
                PsRowScanState::NoLiveMembers => Ok(ProcessGroupProbeStatus::Dead),
                PsRowScanState::Empty => Err(PsScanFailure::EmptyOutput),
                PsRowScanState::Malformed => Err(PsScanFailure::MalformedOutput),
            }
        }

        /// Advance the process-table scan with one parsed row observation.
        #[inline]
        #[must_use]
        pub const fn step(self, row: PsRowObservation) -> (out: Self)
            ensures
                out == self.spec_step(row),
        {
            match (self, row) {
                (Self::Malformed, _) | (_, PsRowObservation::Malformed) => Self::Malformed,
                (Self::LiveMemberSeen, _)
                | (_, PsRowObservation::TargetMember(PsMemberState::Live)) => Self::LiveMemberSeen,
                (
                    Self::Empty | Self::NoLiveMembers,
                    PsRowObservation::OtherRow
                    | PsRowObservation::TargetMember(PsMemberState::Ended),
                ) => Self::NoLiveMembers,
            }
        }

        /// Finalize the process-table scan into a probe status or fail-closed scan error.
        ///
        /// # Errors
        ///
        /// Returns [`PsScanFailure::EmptyOutput`] when no valid row was observed, or
        /// [`PsScanFailure::MalformedOutput`] when any row was malformed.
        #[inline]
        pub const fn finish(self) -> (out: Result<ProcessGroupProbeStatus, PsScanFailure>)
            ensures
                out == self.spec_finish(),
        {
            match self {
                Self::LiveMemberSeen => Ok(ProcessGroupProbeStatus::Alive),
                Self::NoLiveMembers => Ok(ProcessGroupProbeStatus::Dead),
                Self::Empty => Err(PsScanFailure::EmptyOutput),
                Self::Malformed => Err(PsScanFailure::MalformedOutput),
            }
        }
    }

    /// Formal proof that [`PsRowScanState::Malformed`] is an absorbing error state
    /// that can never be masked by earlier or later rows.
    pub proof fn lemma_ps_row_scan_malformed_is_absorbing(
        state: PsRowScanState,
        row: PsRowObservation,
    )
        ensures
            PsRowScanState::Malformed.spec_step(row) == PsRowScanState::Malformed,
            state.spec_step(PsRowObservation::Malformed) == PsRowScanState::Malformed,
    {
    }

    /// Formal proof that row folding commutes, so permuting `ps` output lines
    /// never alters the probe verdict.
    pub proof fn lemma_ps_row_scan_commutes(
        state: PsRowScanState,
        a: PsRowObservation,
        b: PsRowObservation,
    )
        ensures
            state.spec_step(a).spec_step(b) == state.spec_step(b).spec_step(a),
    {
    }

    /// Formal proof that a group containing both a live member and an ended member
    /// counts as alive in either row order, while ended-only rows count as dead
    /// and empty or malformed scans fail closed.
    pub proof fn lemma_ps_row_scan_liveness_contract()
        ensures
            PsRowScanState::Empty
                .spec_step(PsRowObservation::TargetMember(PsMemberState::Live))
                .spec_step(PsRowObservation::TargetMember(PsMemberState::Ended))
                .spec_finish()
                == Ok(ProcessGroupProbeStatus::Alive),
            PsRowScanState::Empty
                .spec_step(PsRowObservation::TargetMember(PsMemberState::Ended))
                .spec_step(PsRowObservation::TargetMember(PsMemberState::Live))
                .spec_finish()
                == Ok(ProcessGroupProbeStatus::Alive),
            PsRowScanState::Empty
                .spec_step(PsRowObservation::TargetMember(PsMemberState::Ended))
                .spec_finish()
                == Ok(ProcessGroupProbeStatus::Dead),
            PsRowScanState::Empty
                .spec_step(PsRowObservation::OtherRow)
                .spec_finish()
                == Ok(ProcessGroupProbeStatus::Dead),
            PsRowScanState::Empty.spec_finish() == Err(PsScanFailure::EmptyOutput),
            PsRowScanState::Malformed.spec_finish() == Err(PsScanFailure::MalformedOutput),
    {
    }
}

fn parse_ascii_decimal_u32(token: &str) -> Option<u32> {
    if token.bytes().all(|b| b.is_ascii_digit()) { token.parse::<u32>().ok() } else { None }
}

fn parse_ps_row(
    dialect: PsDialect,
    line: &str,
    target_pgid: ProbePgid,
) -> Option<PsRowObservation> {
    let mut fields = line.split([' ', '\t']).filter(|s| !s.is_empty());
    let pgid_token = fields.next()?;
    let member_state = match dialect {
        PsDialect::BsdTwoColumn => {
            let Some(stat_token) = fields.next() else {
                return Some(PsRowObservation::Malformed);
            };
            if fields.next().is_some() {
                return Some(PsRowObservation::Malformed);
            }
            let Some(state) = classify_ps_stat_bytes(dialect, stat_token.as_bytes()) else {
                return Some(PsRowObservation::Malformed);
            };
            if pgid_token == "-1" {
                return Some(PsRowObservation::OtherRow);
            }
            state
        }
        PsDialect::LinuxNlwp => {
            let Some(nlwp_token) = fields.next() else {
                return Some(PsRowObservation::Malformed);
            };
            let Some(stat_token) = fields.next() else {
                return Some(PsRowObservation::Malformed);
            };
            if fields.next().is_some() {
                return Some(PsRowObservation::Malformed);
            }
            let Some(nlwp) = parse_ascii_decimal_u32(nlwp_token) else {
                return Some(PsRowObservation::Malformed);
            };
            let Some(stat_state) = classify_ps_stat_bytes(dialect, stat_token.as_bytes()) else {
                return Some(PsRowObservation::Malformed);
            };
            if pgid_token == LINUX_VANISHED_PGID {
                return Some(PsRowObservation::OtherRow);
            }
            let Some(state) = classify_linux_nlwp_member(stat_state, nlwp) else {
                return Some(PsRowObservation::Malformed);
            };
            state
        }
    };
    let Some(row_pgid) = parse_ascii_decimal_u32(pgid_token) else {
        return Some(PsRowObservation::Malformed);
    };
    if row_pgid > MAX_PROBE_PGID {
        return Some(PsRowObservation::Malformed);
    }
    if row_pgid == target_pgid.as_u32() {
        Some(PsRowObservation::TargetMember(member_state))
    } else {
        Some(PsRowObservation::OtherRow)
    }
}

/// Classify a typed [`symbiote_adapter_cli::ProbeHelperError`] returned by the
/// bounded probe helper into a fail-closed [`OracleError`] diagnostic field.
#[cfg(all(feature = "adapters", unix))]
#[must_use]
pub const fn classify_probe_helper_error(
    err: symbiote_adapter_cli::ProbeHelperError,
) -> OracleError {
    match err {
        symbiote_adapter_cli::ProbeHelperError::TimedOut => {
            OracleError::StateMismatch { field: "process_group_probe_timeout" }
        }
        symbiote_adapter_cli::ProbeHelperError::SpawnFailed => {
            OracleError::StateMismatch { field: "process_group_probe_spawn" }
        }
        symbiote_adapter_cli::ProbeHelperError::OutputLimitExceeded => {
            OracleError::StateMismatch { field: "process_group_probe_output_limit" }
        }
        symbiote_adapter_cli::ProbeHelperError::HelperLimitExceeded => {
            OracleError::StateMismatch { field: "process_group_probe_helper_limit" }
        }
        symbiote_adapter_cli::ProbeHelperError::IoFailed => {
            OracleError::StateMismatch { field: "process_group_probe_io" }
        }
    }
}

/// Classify the exit code and standard output of `ps` under `dialect` for `pgid`.
///
/// Fails closed if `ps` did not exit with code `0`, emitted zero valid process
/// rows, emitted unterminated non-empty output, or emitted any malformed row.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] naming the exact probe failure mode.
pub fn classify_ps_process_group_probe(
    dialect: PsDialect,
    exit_code: Option<i32>,
    stdout: &str,
    pgid: ProbePgid,
) -> Result<ProcessGroupProbeStatus, OracleError> {
    if exit_code != Some(0) {
        return Err(OracleError::StateMismatch { field: "process_group_probe_error" });
    }
    if stdout.is_empty() {
        return Err(OracleError::StateMismatch { field: "process_group_probe_empty_output" });
    }
    let Some(terminated) = stdout.strip_suffix('\n') else {
        return Err(OracleError::StateMismatch { field: "process_group_probe_malformed_output" });
    };
    let mut state = PsRowScanState::Empty;
    for line in terminated.split('\n') {
        if let Some(row) = parse_ps_row(dialect, line, pgid) {
            state = state.step(row);
        }
    }
    state.finish().map_err(|failure| match failure {
        PsScanFailure::EmptyOutput => {
            OracleError::StateMismatch { field: "process_group_probe_empty_output" }
        }
        PsScanFailure::MalformedOutput => {
            OracleError::StateMismatch { field: "process_group_probe_malformed_output" }
        }
    })
}

/// Probe whether any living member of the Unix process group `pgid` remains by
/// reading the OS process table (`ps -e -o pgid= -o stat=` on macOS/BSD or
/// `ps -e -o pgid= -o nlwp= -o stat=` on Linux) with a bounded 5 s deadline.
///
/// A member whose leading `stat` character is `Z` (zombie) or `X` (dead) counts
/// as ended on macOS/BSD, and on Linux counts as ended only when `nlwp == 1`
/// (multi-threaded `Zsl` remains alive). Non-zero exit, spawn failure, output
/// cap, stuck-helper limit, timeout, empty output, unterminated output, or any
/// malformed row fail closed with `Err`.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] if `ps_program` cannot spawn,
/// exceeds the deadline or helper limits, exits non-zero, or emits empty or
/// malformed output.
#[cfg(all(feature = "adapters", unix))]
pub fn probe_process_group_alive(
    ps_program: &symbiote_adapter_cli::ProgramName,
    pgid: ProbePgid,
) -> Result<ProcessGroupProbeStatus, OracleError> {
    probe_process_group_alive_with_timeout(ps_program, pgid, core::time::Duration::from_secs(5))
}

/// Bounded implementation of [`probe_process_group_alive`] with an explicit
/// wall-clock deadline.
///
/// # Errors
///
/// Returns [`OracleError::StateMismatch`] if `ps_program` cannot spawn,
/// exceeds `timeout` or helper limits, exits non-zero, or emits empty or
/// malformed output.
#[cfg(all(feature = "adapters", unix))]
pub fn probe_process_group_alive_with_timeout(
    ps_program: &symbiote_adapter_cli::ProgramName,
    pgid: ProbePgid,
    timeout: core::time::Duration,
) -> Result<ProcessGroupProbeStatus, OracleError> {
    let dialect = HOST_PS_DIALECT;
    let args = dialect.command_args();
    let (exit_code, stdout) = symbiote_adapter_cli::probe_helper_stdout(ps_program, &args, timeout)
        .map_err(classify_probe_helper_error)?;
    classify_ps_process_group_probe(dialect, exit_code, &stdout, pgid)
}

#[cfg(test)]
#[path = "../tests/unit/process_group_probe.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/process_group_probe.rs"]
mod proptests;
