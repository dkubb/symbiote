//! JSONL wire schemas, bounded line readers, nesting-depth guards, and log replay parsers.

use core::hash::Hash;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, Read};
use std::path::Path;

use symbiote_atlas::{PatternId, PatternVersion};
use symbiote_context::{
    Context, ContextId, ContextItemBytes, ContextStore, MAX_CONTEXT_TOTAL_BYTES,
};
use symbiote_event_log::{Accepted, CausalDepth, EventCapacity, EventId, EventLog};
use symbiote_kernel::{Fact, JobId};
use symbiote_petri::GuardTag;

use crate::domain::{
    FormatVersion, JobReportCursor, LogTailHealth, PersistedArtifactKind, WorkerReportDigest,
};
use crate::event_store::{
    AcceptedReportMetadata, ExpansionProposalIdentity, StoreError, advance_cursor,
    check_rejected_bounds, validate_accepted_report_metadata, validate_rejected_cursor,
};
use crate::format_version::{FormatVersionProbeError, probe_json_format_version};

use super::MAX_JSON_NESTING_DEPTH;
use super::locking::io_backend_error;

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
    context_label: &str,
) -> Result<FormatVersion, StoreError> {
    probe_json_format_version(bytes, artifact).map_err(|err| match err {
        FormatVersionProbeError::Unsupported(unsupported) => {
            StoreError::UnsupportedFormatVersion(unsupported)
        }
        FormatVersionProbeError::InvalidField(msg)
        | FormatVersionProbeError::MalformedJson(msg) => {
            StoreError::Backend(format!("corrupt {context_label}: {msg}"))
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
    pub(super) causal_log: EventLog<Fact>,
    pub(super) rejected: Vec<(EventId, String)>,
    pub(super) rejected_reason_bytes: usize,
    pub(super) report_cursor_records: usize,
    pub(super) accepted_metadata: BTreeMap<EventId, AcceptedReportMetadata>,
    pub(super) job_report_cursors: BTreeMap<JobId, JobReportCursor>,
    pub(super) committed_len: u64,
    pub(super) tail_health: LogTailHealth,
}

impl ReplayedLog {
    pub(super) const fn empty() -> Self {
        Self::with_rejected_capacity(EventCapacity::MAX)
    }

    pub(super) const fn with_rejected_capacity(max_rejected: EventCapacity) -> Self {
        Self {
            causal_log: EventLog::with_limits(EventCapacity::MAX, max_rejected),
            rejected: Vec::new(),
            rejected_reason_bytes: 0,
            report_cursor_records: 0,
            accepted_metadata: BTreeMap::new(),
            job_report_cursors: BTreeMap::new(),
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

pub(super) fn read_bounded_line(
    reader: &mut dyn BufRead,
    path: &Path,
    max_line_bytes: usize,
    line_num: usize,
    trailing_policy: TrailingLinePolicy,
) -> Result<BoundedLine, StoreError> {
    let limit = u64::try_from(max_line_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut buf = Vec::new();
    let read = reader
        .take(limit)
        .read_until(b'\n', &mut buf)
        .map_err(|err| io_backend_error("read event log", path, &err))?;
    if read == 0 {
        return Ok(BoundedLine::Eof);
    }
    if buf.len() > max_line_bytes {
        return Err(StoreError::Backend(format!(
            "event log `{}` line {line_num} exceeds {max_line_bytes} bytes",
            path.display()
        )));
    }
    if !buf.ends_with(b"\n") {
        return match trailing_policy {
            TrailingLinePolicy::IgnoreIncomplete => Ok(BoundedLine::IncompleteTrailing),
            #[cfg(test)]
            TrailingLinePolicy::FailClosed => Err(StoreError::Backend(format!(
                "event log `{}` line {line_num} is truncated without trailing newline",
                path.display()
            ))),
        };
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
    path: &Path,
    limits: EventLogReplayLimits,
    trailing_policy: TrailingLinePolicy,
) -> Result<ReplayedLog, StoreError> {
    let mut replayed = ReplayedLog::with_rejected_capacity(limits.rejected_events);
    let mut line_num = 0usize;

    loop {
        let line = match read_bounded_line(
            reader,
            path,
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
        let _format_version = probe_store_format_version(
            &line,
            PersistedArtifactKind::EventLog,
            &format!("event log `{}` line {line_num}", path.display()),
        )?;
        let parsed: EventLogLine = serde_json::from_slice(&line).map_err(|err| {
            StoreError::Backend(format!(
                "corrupt event log `{}` line {line_num}: {err}",
                path.display()
            ))
        })?;
        apply_replayed_event_log_line(&mut replayed, parsed, path, line_num, limits)?;
    }

    Ok(replayed)
}

fn apply_replayed_accepted_line(
    replayed: &mut ReplayedLog,
    event: AcceptedFactWire,
    metadata: AcceptedReportMetadata,
    path: &Path,
    line_num: usize,
) -> Result<(), StoreError> {
    if replayed.causal_log.contains_accepted(event.id)
        || replayed.causal_log.contains_rejected(event.id)
    {
        return Err(StoreError::Backend(format!(
            "duplicate event id {} in `{}` line {line_num}",
            event.id,
            path.display()
        )));
    }
    let restored =
        replayed.causal_log.restore_accepted(event.id, event.payload).map_err(|refusal| {
            StoreError::Backend(format!(
                "invalid causal event {} in `{}` line {line_num}: {refusal}",
                event.id,
                path.display()
            ))
        })?;
    if restored.depth() != event.depth {
        return Err(StoreError::Backend(format!(
            "causal depth mismatch for {} in `{}` line {line_num}: expected {}, got {}",
            event.id,
            path.display(),
            restored.depth(),
            event.depth
        )));
    }
    validate_accepted_report_metadata(&restored, &metadata).map_err(|msg| {
        StoreError::Backend(format!(
            "invalid event log `{}` line {line_num}: {msg}",
            path.display()
        ))
    })?;
    let cursor = metadata.job_report_cursor;
    if !metadata.is_empty() {
        drop(replayed.accepted_metadata.insert(event.id, metadata));
    }
    if let Some((job, next_expected)) = cursor {
        advance_cursor(&mut replayed.job_report_cursors, job, next_expected);
    }
    Ok(())
}

pub(super) fn apply_replayed_event_log_line(
    replayed: &mut ReplayedLog,
    parsed: EventLogLine,
    path: &Path,
    line_num: usize,
    limits: EventLogReplayLimits,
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
            apply_replayed_accepted_line(replayed, *event, metadata, path, line_num)?;
        }
        EventLogLine::Rejected { format_version, id, reason, job_report_cursor } => {
            let _ = format_version;
            validate_rejected_cursor(id, job_report_cursor).map_err(|msg| {
                StoreError::Backend(format!(
                    "invalid event log `{}` line {line_num}: {msg}",
                    path.display()
                ))
            })?;
            if replayed.causal_log.contains_accepted(id)
                || replayed.causal_log.contains_rejected(id)
            {
                return Err(StoreError::Backend(format!(
                    "duplicate rejected event id {id} in `{}` line {line_num}",
                    path.display()
                )));
            }
            replayed.rejected_reason_bytes = check_rejected_bounds(
                replayed.rejected.len(),
                replayed.rejected_reason_bytes,
                reason.len(),
                limits.rejected_events,
                limits.rejected_reason_bytes,
            )?;
            let _ = replayed.causal_log.record_rejected(id);
            replayed.rejected.push((id, reason));
            if let Some((job, next_expected)) = job_report_cursor {
                advance_cursor(&mut replayed.job_report_cursors, job, next_expected);
            }
        }
        EventLogLine::ReportCursor { format_version, job, next_expected } => {
            let _ = format_version;
            if replayed.report_cursor_records >= limits.report_cursor_records {
                return Err(StoreError::Backend(format!(
                    "event log `{}` line {line_num}: standalone report cursor record count exceeds maximum {}",
                    path.display(),
                    limits.report_cursor_records
                )));
            }
            replayed.report_cursor_records = replayed.report_cursor_records.saturating_add(1);
            advance_cursor(&mut replayed.job_report_cursors, job, next_expected);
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
        return Err(StoreError::InvalidRecord(format!(
            "serialized JSON nesting depth {depth} exceeds maximum {max_depth}"
        )));
    }
    Ok(())
}

fn finalize_jsonl_line(
    encoded: Result<Vec<u8>, serde_json::Error>,
    max_line_bytes: usize,
) -> Result<Vec<u8>, StoreError> {
    let mut bytes = encoded.map_err(|err| {
        StoreError::InvalidRecord(format!("failed to serialize event log line: {err}"))
    })?;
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
    match encode_jsonl_line(
        &EventLogLineRef::Rejected {
            format_version: FormatVersion::CURRENT,
            id,
            reason,
            job_report_cursor,
        },
        max_line_bytes,
    ) {
        Ok(line) => Ok((reason.to_owned(), line)),
        Err(StoreError::RecordTooLarge { .. }) if !reason.is_empty() => {
            let empty_line = encode_jsonl_line(
                &EventLogLineRef::Rejected {
                    format_version: FormatVersion::CURRENT,
                    id,
                    reason: "",
                    job_report_cursor,
                },
                max_line_bytes,
            )?;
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
                match encode_jsonl_line(
                    &EventLogLineRef::Rejected {
                        format_version: FormatVersion::CURRENT,
                        id,
                        reason: &reason[..cut],
                        job_report_cursor,
                    },
                    max_line_bytes,
                ) {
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

impl<'de, Item: serde::Deserialize<'de>> serde::Deserialize<'de> for ContextLogLine<Item> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct LineVisitor<Item>(core::marker::PhantomData<Item>);

        impl<'de, Item: serde::Deserialize<'de>> serde::de::Visitor<'de> for LineVisitor<Item> {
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
    path: &Path,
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
        let line =
            match read_bounded_line(reader, path, max_line_bytes, line_num + 1, trailing_policy)? {
                BoundedLine::Eof => break,
                BoundedLine::IncompleteTrailing => {
                    tail_health = LogTailHealth::TornTrailingLine;
                    break;
                }
                BoundedLine::Complete(line) => line,
            };
        if line_num >= max_lines {
            return Err(StoreError::Backend(format!(
                "context log `{}` line count exceeds maximum {max_lines}",
                path.display()
            )));
        }
        line_num += 1;
        let raw_line_len = u64::try_from(line.len()).unwrap_or(u64::MAX).saturating_add(1);
        committed_len = committed_len.saturating_add(raw_line_len);
        let _format_version = probe_store_format_version(
            &line,
            PersistedArtifactKind::ContextLog,
            &format!("context log `{}` line {line_num}", path.display()),
        )?;
        let parsed: ContextLogLine<Item> = serde_json::from_slice(&line).map_err(|err| {
            StoreError::Backend(format!(
                "corrupt context log `{}` line {line_num}: {err}",
                path.display()
            ))
        })?;
        match parsed {
            ContextLogLine::Entry { format_version, id, context } => {
                let _ = format_version;
                if entries.len() >= max_entries {
                    return Err(StoreError::Backend(format!(
                        "context log `{}` entry count exceeds maximum {max_entries}",
                        path.display()
                    )));
                }
                if context.check_byte_limit().is_err() {
                    let err = symbiote_context::ContextStoreError::ByteLimitExceeded {
                        id,
                        actual: context.total_payload_bytes(),
                        max: MAX_CONTEXT_TOTAL_BYTES,
                    };
                    return Err(StoreError::Backend(format!(
                        "invalid context log `{}` line {line_num}: {err}",
                        path.display()
                    )));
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
    .map_err(|err| {
        StoreError::Backend(format!("invalid context log `{}`: {err}", path.display()))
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
