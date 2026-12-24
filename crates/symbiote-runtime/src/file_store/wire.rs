//! JSONL wire schemas, bounded line readers, nesting-depth guards, and log replay parsers.

use core::hash::Hash;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, Read};
use std::path::Path;

use symbiote_atlas::{PatternId, PatternVersion};
use symbiote_context::{Context, ContextId, ContextItemBytes, ContextStore};
use symbiote_event_log::{Accepted, CausalDepth, EventCapacity, EventId};
use symbiote_kernel::{Fact, JobId};
use symbiote_petri::GuardTag;

use crate::domain::{
    CorruptLogReason, FormatVersion, InvalidRecordReason, JobReportCursor, LogTailHealth,
    PersistedArtifactKind, StoreCapacityResource, StoreIoOp, WorkerReportDigest,
};
use crate::event_ledger::{AdmitMode, EventLedger, RejectedEntry};
use crate::event_store::{
    AcceptedReportMetadata, ExpansionProposalIdentity, MAX_REJECTED_REASON_TOTAL_BYTES,
    MAX_REPORT_CURSOR_RECORDS, StoreError, validate_accepted_report_metadata,
    validate_rejected_cursor,
};
use crate::format_version::{FormatVersionProbeError, probe_json_format_version};
use crate::report_cursors::ReportCursors;

use super::MAX_JSON_NESTING_DEPTH;
use super::locking::io_store_error;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerReportDigestWire {
    high: u64,
    low: u64,
}

impl From<WorkerReportDigest> for WorkerReportDigestWire {
    fn from(digest: WorkerReportDigest) -> Self {
        Self { high: digest.high(), low: digest.low() }
    }
}

impl From<WorkerReportDigestWire> for WorkerReportDigest {
    fn from(wire: WorkerReportDigestWire) -> Self {
        Self::from_parts(wire.high, wire.low)
    }
}

pub(super) fn probe_store_format_version(
    bytes: &[u8],
    artifact: PersistedArtifactKind,
    line: Option<usize>,
) -> Result<FormatVersion, StoreError> {
    probe_json_format_version(bytes, artifact).map_err(|err| match err {
        FormatVersionProbeError::Unsupported(unsupported) => {
            StoreError::UnsupportedFormatVersion(unsupported)
        }
        FormatVersionProbeError::InvalidField(_) => StoreError::CorruptLog {
            artifact,
            reason: CorruptLogReason::InvalidFormatVersionField,
            line,
        },
        FormatVersionProbeError::MalformedJson(_) => {
            StoreError::CorruptLog { artifact, reason: CorruptLogReason::MalformedJson, line }
        }
    })
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum EventLogLineRef<'a> {
    Accepted {
        format_version: FormatVersion,
        event: &'a Accepted<Fact>,
        #[serde(skip_serializing_if = "Option::is_none")]
        report_digest: Option<WorkerReportDigestWire>,
        #[serde(skip_serializing_if = "Option::is_none")]
        expansion_identity: Option<&'a ExpansionProposalIdentity>,
        #[serde(skip_serializing_if = "Option::is_none")]
        resolved_pattern: Option<&'a (PatternId, PatternVersion)>,
        #[serde(skip_serializing_if = "Option::is_none")]
        succeeded_outcome: Option<GuardTag>,
        #[serde(skip_serializing_if = "Option::is_none")]
        job_report_cursor: Option<(JobId, JobReportCursor)>,
    },
    Rejected {
        format_version: FormatVersion,
        id: EventId,
        reason: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        job_report_cursor: Option<(JobId, JobReportCursor)>,
    },
    ReportCursor {
        format_version: FormatVersion,
        job: JobId,
        next_expected: JobReportCursor,
    },
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct AcceptedFactWire {
    id: EventId,
    payload: Fact,
    depth: CausalDepth,
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum EventLogLine {
    Accepted {
        #[serde(default = "FormatVersion::legacy_v0")]
        format_version: FormatVersion,
        event: Box<AcceptedFactWire>,
        #[serde(default)]
        report_digest: Option<WorkerReportDigestWire>,
        #[serde(default)]
        expansion_identity: Option<ExpansionProposalIdentity>,
        #[serde(default)]
        resolved_pattern: Option<(PatternId, PatternVersion)>,
        #[serde(default)]
        succeeded_outcome: Option<GuardTag>,
        #[serde(default)]
        job_report_cursor: Option<(JobId, JobReportCursor)>,
    },
    Rejected {
        #[serde(default = "FormatVersion::legacy_v0")]
        format_version: FormatVersion,
        id: EventId,
        reason: String,
        #[serde(default)]
        job_report_cursor: Option<(JobId, JobReportCursor)>,
    },
    ReportCursor {
        #[serde(default = "FormatVersion::legacy_v0")]
        format_version: FormatVersion,
        job: JobId,
        next_expected: JobReportCursor,
    },
}

pub(super) struct ReplayedLog {
    pub(super) events: EventLedger,
    pub(super) accepted_metadata: BTreeMap<EventId, AcceptedReportMetadata>,
    pub(super) report_cursors: ReportCursors,
    pub(super) committed_len: u64,
    pub(super) tail_health: LogTailHealth,
}

impl ReplayedLog {
    pub(super) const fn empty() -> Self {
        Self::with_limits(
            EventCapacity::MAX,
            MAX_REJECTED_REASON_TOTAL_BYTES,
            MAX_REPORT_CURSOR_RECORDS,
        )
    }

    const fn with_limits(
        max_rejected: EventCapacity,
        max_reason_bytes: usize,
        max_cursor_records: usize,
    ) -> Self {
        Self {
            events: EventLedger::with_limits(max_rejected, max_reason_bytes),
            accepted_metadata: BTreeMap::new(),
            report_cursors: ReportCursors::with_max_records(max_cursor_records),
            committed_len: 0,
            tail_health: LogTailHealth::Clean,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum TrailingLinePolicy {
    #[cfg(test)]
    FailClosed,
    IgnoreIncomplete,
}

pub(super) enum BoundedLine {
    Eof,
    Complete(Vec<u8>),
    IncompleteTrailing,
}

#[cfg(not(test))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches cfg(test) sibling that returns Err for TrailingLinePolicy::FailClosed"
)]
const fn handle_incomplete_trailing(
    policy: TrailingLinePolicy,
    _artifact: PersistedArtifactKind,
    _line_num: usize,
) -> Result<BoundedLine, StoreError> {
    let TrailingLinePolicy::IgnoreIncomplete = policy;
    Ok(BoundedLine::IncompleteTrailing)
}

#[cfg(test)]
const fn handle_incomplete_trailing(
    policy: TrailingLinePolicy,
    artifact: PersistedArtifactKind,
    line_num: usize,
) -> Result<BoundedLine, StoreError> {
    match policy {
        TrailingLinePolicy::IgnoreIncomplete => Ok(BoundedLine::IncompleteTrailing),
        TrailingLinePolicy::FailClosed => Err(StoreError::CorruptLog {
            artifact,
            reason: CorruptLogReason::TruncatedLine,
            line: Some(line_num),
        }),
    }
}

pub(super) fn read_bounded_line(
    reader: &mut dyn BufRead,
    artifact: PersistedArtifactKind,
    max_line_bytes: usize,
    line_num: usize,
    trailing_policy: TrailingLinePolicy,
) -> Result<BoundedLine, StoreError> {
    let limit = u64::try_from(max_line_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut buf = Vec::new();
    let read = reader
        .take(limit)
        .read_until(b'\n', &mut buf)
        .map_err(|err| io_store_error(StoreIoOp::ReadFile, &err))?;
    if read == 0 {
        return Ok(BoundedLine::Eof);
    }
    if buf.len() > max_line_bytes {
        return Err(StoreError::CorruptLog {
            artifact,
            reason: CorruptLogReason::LineTooLarge,
            line: Some(line_num),
        });
    }
    if !buf.ends_with(b"\n") {
        return handle_incomplete_trailing(trailing_policy, artifact, line_num);
    }
    let _ = buf.pop();
    Ok(BoundedLine::Complete(buf))
}

#[derive(Clone, Copy)]
pub(super) struct EventLogReplayLimits {
    pub(super) line_bytes: usize,
    pub(super) rejected_events: EventCapacity,
    pub(super) rejected_reason_bytes: usize,
    pub(super) report_cursor_records: usize,
}

#[cfg(test)]
pub(super) fn parse_event_log_reader<R: BufRead>(
    mut reader: R,
    path: &Path,
    limits: EventLogReplayLimits,
) -> Result<ReplayedLog, StoreError> {
    parse_event_log_reader_with_policy_dyn(
        &mut reader,
        path,
        limits,
        TrailingLinePolicy::FailClosed,
    )
}

pub(super) fn parse_event_log_reader_with_policy<R: BufRead>(
    mut reader: R,
    path: &Path,
    limits: EventLogReplayLimits,
    trailing_policy: TrailingLinePolicy,
) -> Result<ReplayedLog, StoreError> {
    parse_event_log_reader_with_policy_dyn(&mut reader, path, limits, trailing_policy)
}

fn parse_event_log_reader_with_policy_dyn(
    reader: &mut dyn BufRead,
    _path: &Path,
    limits: EventLogReplayLimits,
    trailing_policy: TrailingLinePolicy,
) -> Result<ReplayedLog, StoreError> {
    let mut replayed = ReplayedLog::with_limits(
        limits.rejected_events,
        limits.rejected_reason_bytes,
        limits.report_cursor_records,
    );
    let mut line_num = 0usize;

    loop {
        let line = match read_bounded_line(
            reader,
            PersistedArtifactKind::EventLog,
            limits.line_bytes,
            line_num + 1,
            trailing_policy,
        )? {
            BoundedLine::Eof => break,
            BoundedLine::IncompleteTrailing => {
                replayed.tail_health = LogTailHealth::TornTrailingLine;
                break;
            }
            BoundedLine::Complete(line) => line,
        };
        line_num += 1;
        let raw_line_len = u64::try_from(line.len()).unwrap_or(u64::MAX).saturating_add(1);
        replayed.committed_len = replayed.committed_len.saturating_add(raw_line_len);
        let _format_version =
            probe_store_format_version(&line, PersistedArtifactKind::EventLog, Some(line_num))?;
        let parsed: EventLogLine =
            serde_json::from_slice(&line).map_err(|_| StoreError::CorruptLog {
                artifact: PersistedArtifactKind::EventLog,
                reason: CorruptLogReason::MalformedJson,
                line: Some(line_num),
            })?;
        apply_replayed_event_log_line(&mut replayed, parsed, line_num)?;
    }

    Ok(replayed)
}

fn apply_replayed_accepted_line(
    replayed: &mut ReplayedLog,
    event: AcceptedFactWire,
    metadata: AcceptedReportMetadata,
    line_num: usize,
) -> Result<(), StoreError> {
    if replayed.events.contains(event.id) {
        return Err(StoreError::CorruptLog {
            artifact: PersistedArtifactKind::EventLog,
            reason: CorruptLogReason::DuplicateEventId,
            line: Some(line_num),
        });
    }
    let restored = replayed.events.admit(
        event.id,
        event.payload,
        event.depth,
        AdmitMode::Replay { line: line_num },
        &mut || Ok(()),
    )?;
    validate_accepted_report_metadata(&restored, &metadata).map_err(|_| {
        StoreError::CorruptLog {
            artifact: PersistedArtifactKind::EventLog,
            reason: CorruptLogReason::InvalidMetadata,
            line: Some(line_num),
        }
    })?;
    let cursor = metadata.job_report_cursor;
    if !metadata.is_empty() {
        drop(replayed.accepted_metadata.insert(event.id, metadata));
    }
    if let Some((job, next_expected)) = cursor {
        replayed.report_cursors.advance(job, next_expected);
    }
    Ok(())
}

pub(super) fn apply_replayed_event_log_line(
    replayed: &mut ReplayedLog,
    parsed: EventLogLine,
    line_num: usize,
) -> Result<(), StoreError> {
    match parsed {
        EventLogLine::Accepted {
            format_version,
            event,
            report_digest,
            expansion_identity,
            resolved_pattern,
            succeeded_outcome,
            job_report_cursor,
        } => {
            let _ = format_version;
            let metadata = AcceptedReportMetadata {
                report_digest: report_digest.map(WorkerReportDigest::from),
                expansion_identity,
                resolved_pattern,
                succeeded_outcome,
                job_report_cursor,
            };
            apply_replayed_accepted_line(replayed, *event, metadata, line_num)?;
        }
        EventLogLine::Rejected { format_version, id, reason, job_report_cursor } => {
            let _ = format_version;
            validate_rejected_cursor(id, job_report_cursor).map_err(|_| {
                StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::EventLog,
                    reason: CorruptLogReason::InvalidMetadata,
                    line: Some(line_num),
                }
            })?;
            let RejectedEntry::Fresh(fresh) = replayed.events.rejected_entry(id)? else {
                return Err(StoreError::CorruptLog {
                    artifact: PersistedArtifactKind::EventLog,
                    reason: CorruptLogReason::DuplicateRejectedEventId,
                    line: Some(line_num),
                });
            };
            fresh.reserve(reason)?.commit();
            if let Some((job, next_expected)) = job_report_cursor {
                replayed.report_cursors.advance(job, next_expected);
            }
        }
        EventLogLine::ReportCursor { format_version, job, next_expected } => {
            let _ = format_version;
            replayed
                .report_cursors
                .reserve_record(job, next_expected)
                .map_err(|limit| StoreError::CapacityExceeded {
                    resource: StoreCapacityResource::ReportCursorRecords,
                    limit,
                })?
                .commit();
        }
    }
    Ok(())
}

pub(super) fn json_nesting_depth(bytes: &[u8]) -> usize {
    let mut in_string = false;
    let mut escaped = false;
    let mut depth = 0usize;
    let mut max_depth = 0usize;
    for &byte in bytes {
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                in_string = false;
            }
        } else {
            match byte {
                b'"' => in_string = true,
                b'{' | b'[' => {
                    depth += 1;
                    max_depth = max_depth.max(depth);
                }
                b'}' | b']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
    }
    max_depth
}

pub(super) fn check_json_nesting_depth(bytes: &[u8], max_depth: usize) -> Result<(), StoreError> {
    let depth = json_nesting_depth(bytes);
    if depth > max_depth {
        return Err(StoreError::InvalidRecord(InvalidRecordReason::JsonNestingDepthExceeded));
    }
    Ok(())
}

fn finalize_jsonl_line(
    encoded: Result<Vec<u8>, serde_json::Error>,
    max_line_bytes: usize,
) -> Result<Vec<u8>, StoreError> {
    let mut bytes =
        encoded.map_err(|_| StoreError::InvalidRecord(InvalidRecordReason::SerializationFailed))?;
    bytes.push(b'\n');
    if bytes.len() > max_line_bytes {
        return Err(StoreError::RecordTooLarge { actual: bytes.len(), limit: max_line_bytes });
    }
    check_json_nesting_depth(&bytes, MAX_JSON_NESTING_DEPTH)?;
    Ok(bytes)
}

pub(super) fn encode_jsonl_line<T: serde::Serialize>(
    value: &T,
    max_line_bytes: usize,
) -> Result<Vec<u8>, StoreError> {
    finalize_jsonl_line(serde_json::to_vec(value), max_line_bytes)
}

pub(super) fn encode_rejected_line_bounded(
    id: EventId,
    reason: &str,
    job_report_cursor: Option<(JobId, JobReportCursor)>,
    max_line_bytes: usize,
) -> Result<(String, Vec<u8>), StoreError> {
    encode_rejected_line_bounded_with(reason, &mut |slice| {
        encode_jsonl_line(
            &EventLogLineRef::Rejected {
                format_version: FormatVersion::CURRENT,
                id,
                reason: slice,
                job_report_cursor,
            },
            max_line_bytes,
        )
    })
}

pub(super) fn encode_rejected_line_bounded_with(
    reason: &str,
    encode: &mut dyn FnMut(&str) -> Result<Vec<u8>, StoreError>,
) -> Result<(String, Vec<u8>), StoreError> {
    match encode(reason) {
        Ok(line) => Ok((reason.to_owned(), line)),
        Err(StoreError::RecordTooLarge { .. }) if !reason.is_empty() => {
            let empty_line = encode("")?;
            let mut low = 0usize;
            let mut high = reason.len();
            let mut best_end = 0usize;
            let mut best_line = empty_line;
            while low < high {
                let mid = low + (high - low).div_ceil(2);
                let cut = reason.floor_char_boundary(mid);
                if cut == low {
                    break;
                }
                match encode(&reason[..cut]) {
                    Ok(line) => {
                        best_end = cut;
                        best_line = line;
                        low = cut;
                    }
                    Err(StoreError::RecordTooLarge { .. }) => {
                        high = cut.saturating_sub(1);
                    }
                    Err(other) => return Err(other),
                }
            }
            Ok((reason[..best_end].to_owned(), best_line))
        }
        Err(err) => Err(err),
    }
}

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum ContextLogLineRef<'a, Item> {
    Entry { format_version: FormatVersion, id: ContextId, context: &'a Context<Item> },
    Watermark { format_version: FormatVersion, next_id: Option<ContextId> },
}

pub(super) enum ContextLogLine<Item> {
    Entry { format_version: FormatVersion, id: ContextId, context: Context<Item> },
    Watermark { format_version: FormatVersion, next_id: Option<ContextId> },
}

#[derive(Clone, Copy)]
pub(super) enum ContextLogKind {
    Entry,
    Watermark,
}

impl<'de> serde::Deserialize<'de> for ContextLogKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct KindVisitor;

        impl serde::de::Visitor<'_> for KindVisitor {
            type Value = ContextLogKind;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("`entry` or `watermark`")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                match value {
                    "entry" => Ok(ContextLogKind::Entry),
                    "watermark" => Ok(ContextLogKind::Watermark),
                    other => Err(E::unknown_variant(other, &["entry", "watermark"])),
                }
            }
        }

        deserializer.deserialize_str(KindVisitor)
    }
}

impl<'de, Item: serde::Deserialize<'de> + ContextItemBytes> serde::Deserialize<'de>
    for ContextLogLine<Item>
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct LineVisitor<Item>(core::marker::PhantomData<Item>);

        impl<'de, Item: serde::Deserialize<'de> + ContextItemBytes> serde::de::Visitor<'de>
            for LineVisitor<Item>
        {
            type Value = ContextLogLine<Item>;

            fn expecting(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                f.write_str("a context log JSON object")
            }

            fn visit_map<M>(self, mut map: M) -> Result<Self::Value, M::Error>
            where
                M: serde::de::MapAccess<'de>,
            {
                let mut format_version: Option<FormatVersion> = None;
                let mut kind: Option<ContextLogKind> = None;
                let mut id: Option<ContextId> = None;
                let mut context: Option<Context<Item>> = None;
                let mut next_id: Option<Option<ContextId>> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "format_version" => {
                            if format_version.is_some() {
                                return Err(serde::de::Error::duplicate_field("format_version"));
                            }
                            format_version = Some(map.next_value()?);
                        }
                        "kind" => {
                            if kind.is_some() {
                                return Err(serde::de::Error::duplicate_field("kind"));
                            }
                            kind = Some(map.next_value()?);
                        }
                        "id" => {
                            if id.is_some() {
                                return Err(serde::de::Error::duplicate_field("id"));
                            }
                            id = Some(map.next_value()?);
                        }
                        "context" => {
                            if context.is_some() {
                                return Err(serde::de::Error::duplicate_field("context"));
                            }
                            context = Some(map.next_value()?);
                        }
                        "next_id" => {
                            if next_id.is_some() {
                                return Err(serde::de::Error::duplicate_field("next_id"));
                            }
                            next_id = Some(map.next_value()?);
                        }
                        other => {
                            return Err(serde::de::Error::unknown_field(
                                other,
                                &["format_version", "kind", "id", "context", "next_id"],
                            ));
                        }
                    }
                }

                let format_version = format_version.unwrap_or(FormatVersion::LEGACY_V0);
                match kind.ok_or_else(|| serde::de::Error::missing_field("kind"))? {
                    ContextLogKind::Entry => {
                        if next_id.is_some() {
                            return Err(serde::de::Error::unknown_field(
                                "next_id",
                                &["format_version", "kind", "id", "context"],
                            ));
                        }
                        let id = id.ok_or_else(|| serde::de::Error::missing_field("id"))?;
                        let context =
                            context.ok_or_else(|| serde::de::Error::missing_field("context"))?;
                        Ok(ContextLogLine::Entry { format_version, id, context })
                    }
                    ContextLogKind::Watermark => {
                        if id.is_some() {
                            return Err(serde::de::Error::unknown_field(
                                "id",
                                &["format_version", "kind", "next_id"],
                            ));
                        }
                        if context.is_some() {
                            return Err(serde::de::Error::unknown_field(
                                "context",
                                &["format_version", "kind", "next_id"],
                            ));
                        }
                        let next_id =
                            next_id.ok_or_else(|| serde::de::Error::missing_field("next_id"))?;
                        Ok(ContextLogLine::Watermark { format_version, next_id })
                    }
                }
            }
        }

        deserializer.deserialize_map(LineVisitor(core::marker::PhantomData))
    }
}

pub(super) struct ReplayedContextLog<Item> {
    pub(super) store: ContextStore<Item>,
    pub(super) persisted_entries: HashMap<ContextId, Context<Item>>,
    pub(super) committed_len: u64,
    pub(super) line_count: usize,
    pub(super) tail_health: LogTailHealth,
}

impl<Item> ReplayedContextLog<Item> {
    pub(super) fn empty() -> Self {
        Self {
            store: ContextStore::new(),
            persisted_entries: HashMap::new(),
            committed_len: 0,
            line_count: 0,
            tail_health: LogTailHealth::Clean,
        }
    }
}

#[cfg(test)]
pub(super) fn parse_context_log_reader<
    R: BufRead,
    Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
>(
    reader: R,
    path: &Path,
    max_line_bytes: usize,
    max_entries: usize,
    max_lines: usize,
) -> Result<ReplayedContextLog<Item>, StoreError> {
    parse_context_log_reader_with_policy(
        reader,
        path,
        max_line_bytes,
        max_entries,
        max_lines,
        TrailingLinePolicy::FailClosed,
    )
}

pub(super) fn parse_context_log_reader_with_policy<
    R: BufRead,
    Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
>(
    mut reader: R,
    path: &Path,
    max_line_bytes: usize,
    max_entries: usize,
    max_lines: usize,
    trailing_policy: TrailingLinePolicy,
) -> Result<ReplayedContextLog<Item>, StoreError> {
    parse_context_log_reader_with_policy_dyn(
        &mut reader,
        path,
        max_line_bytes,
        max_entries,
        max_lines,
        trailing_policy,
    )
}

fn parse_context_log_reader_with_policy_dyn<
    Item: Clone + Eq + Hash + ContextItemBytes + serde::de::DeserializeOwned,
>(
    reader: &mut dyn BufRead,
    _path: &Path,
    max_line_bytes: usize,
    max_entries: usize,
    max_lines: usize,
    trailing_policy: TrailingLinePolicy,
) -> Result<ReplayedContextLog<Item>, StoreError> {
    let mut entries = Vec::new();
    let mut watermark: Option<Option<ContextId>> = None;
    let mut committed_len = 0u64;
    let mut line_num = 0usize;
    let mut tail_health = LogTailHealth::Clean;

    loop {
        let line = match read_bounded_line(
            reader,
            PersistedArtifactKind::ContextLog,
            max_line_bytes,
            line_num + 1,
            trailing_policy,
        )? {
            BoundedLine::Eof => break,
            BoundedLine::IncompleteTrailing => {
                tail_health = LogTailHealth::TornTrailingLine;
                break;
            }
            BoundedLine::Complete(line) => line,
        };
        if line_num >= max_lines {
            return Err(StoreError::CapacityExceeded {
                resource: StoreCapacityResource::ContextLogLines,
                limit: max_lines,
            });
        }
        line_num += 1;
        let raw_line_len = u64::try_from(line.len()).unwrap_or(u64::MAX).saturating_add(1);
        committed_len = committed_len.saturating_add(raw_line_len);
        let _format_version =
            probe_store_format_version(&line, PersistedArtifactKind::ContextLog, Some(line_num))?;
        let parsed: ContextLogLine<Item> =
            serde_json::from_slice(&line).map_err(|_| StoreError::CorruptLog {
                artifact: PersistedArtifactKind::ContextLog,
                reason: CorruptLogReason::MalformedJson,
                line: Some(line_num),
            })?;
        match parsed {
            ContextLogLine::Entry { format_version, id, context } => {
                let _ = format_version;
                if entries.len() >= max_entries {
                    return Err(StoreError::CapacityExceeded {
                        resource: StoreCapacityResource::ContextLogEntries,
                        limit: max_entries,
                    });
                }
                entries.push((id, context));
            }
            ContextLogLine::Watermark { format_version, next_id } => {
                let _ = format_version;
                watermark = Some(next_id);
            }
        }
    }

    let max_id = entries.iter().map(|(id, _)| *id).max();
    let store = match watermark {
        Some(explicit_next_id) => {
            let effective_next = match (max_id, explicit_next_id) {
                (Some(hi), Some(w)) if w <= hi => ContextId::try_from_u64(hi.as_u64() + 1),
                (_, w) => w,
            };
            ContextStore::from_entries_with_next_id(entries, effective_next)
        }
        None => ContextStore::from_entries(entries),
    }
    .map_err(|_| StoreError::CorruptLog {
        artifact: PersistedArtifactKind::ContextLog,
        reason: CorruptLogReason::InvalidContextStore,
        line: None,
    })?;

    let persisted_entries: HashMap<ContextId, Context<Item>> =
        store.entries().into_iter().collect();

    Ok(ReplayedContextLog {
        store,
        persisted_entries,
        committed_len,
        line_count: line_num,
        tail_health,
    })
}
