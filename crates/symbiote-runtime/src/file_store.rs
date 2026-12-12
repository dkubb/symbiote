//! Durable on-disk persistence implementations for `Session` crash recovery.

use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use symbiote_event_log::{Accepted, CausalDepth, EventId, EventLog};
use symbiote_kernel::Fact;

use crate::event_store::{EventLogSnapshot, EventLogStore, StoreError};

/// File name of the append-only JSONL `EventLog` inside a `Session` directory.
pub const EVENT_LOG_FILE_NAME: &str = "event_log.jsonl";

/// Maximum permitted serialized line length (in bytes, including `\n`) in `event_log.jsonl`.
pub const MAX_EVENT_LOG_LINE_BYTES: usize = 4 * 1024 * 1024;

#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum EventLogLineRef<'a> {
    Accepted { event: &'a Accepted<Fact> },
    Rejected { id: EventId, reason: &'a str },
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct AcceptedFactWire {
    id: EventId,
    payload: Fact,
    depth: CausalDepth,
}

#[derive(serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum EventLogLine {
    Accepted { event: AcceptedFactWire },
    Rejected { id: EventId, reason: String },
}

struct ReplayedLog {
    accepted: Vec<Accepted<Fact>>,
    accepted_ids: BTreeSet<EventId>,
    rejected: Vec<(EventId, String)>,
    rejected_ids: BTreeSet<EventId>,
}

impl ReplayedLog {
    const fn empty() -> Self {
        Self {
            accepted: Vec::new(),
            accepted_ids: BTreeSet::new(),
            rejected: Vec::new(),
            rejected_ids: BTreeSet::new(),
        }
    }
}

/// Durable append-only JSONL [`EventLogStore`] backed by `<session_dir>/event_log.jsonl`.
///
/// Every persisted [`Accepted`] [`Fact`] or rejected [`EventId`] is written as a
/// single newline-terminated tagged JSON line and flushed via [`File::sync_data`]
/// before the validated in-memory mirror updates.
#[derive(Debug)]
pub struct FileEventLogStore {
    dir: PathBuf,
    path: PathBuf,
    file: File,
    max_line_bytes: usize,
    accepted: Vec<Accepted<Fact>>,
    accepted_ids: BTreeSet<EventId>,
    rejected: Vec<(EventId, String)>,
    rejected_ids: BTreeSet<EventId>,
}

impl FileEventLogStore {
    /// Open or initialize a durable [`FileEventLogStore`] inside `dir`.
    ///
    /// Creates `dir` when absent, replays and validates any existing
    /// `event_log.jsonl` lines (failing closed on malformed JSON, unknown fields,
    /// truncated trailing lines, duplicate [`EventId`]s, broken causality, or
    /// mismatched [`CausalDepth`]), and opens the file in append mode.
    ///
    /// # Errors
    ///
    /// Returns [`StoreError::Backend`] when `dir` is invalid, I/O fails, or
    /// existing log content fails validation.
    pub fn open(dir: impl AsRef<Path>) -> Result<Self, StoreError> {
        let dir = dir.as_ref().to_path_buf();
        ensure_session_dir(&dir)?;
        let path = dir.join(EVENT_LOG_FILE_NAME);
        let replayed = replay_event_log_file(&path)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .map_err(|err| io_backend_error("open event log for append", &path, &err))?;

        Ok(Self {
            dir,
            path,
            file,
            max_line_bytes: MAX_EVENT_LOG_LINE_BYTES,
            accepted: replayed.accepted,
            accepted_ids: replayed.accepted_ids,
            rejected: replayed.rejected,
            rejected_ids: replayed.rejected_ids,
        })
    }

    fn persist_line(&mut self, value: &EventLogLineRef<'_>) -> Result<(), StoreError> {
        let line = encode_jsonl_line(value, self.max_line_bytes)?;
        append_and_sync(&mut self.file, &line, &self.path)
    }

    /// Borrow the owning `Session` directory path.
    #[inline]
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Borrow the full path to `event_log.jsonl`.
    #[inline]
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Borrow all durably persisted [`Accepted`] [`Fact`]s in append order.
    #[inline]
    #[must_use]
    pub fn accepted(&self) -> &[Accepted<Fact>] {
        &self.accepted
    }

    /// Borrow all durably persisted `(EventId, reason)` refusal pairs in append order.
    #[inline]
    #[must_use]
    pub fn rejected_reasons(&self) -> &[(EventId, String)] {
        &self.rejected
    }

    /// Return `true` when zero accepted or rejected events have been persisted.
    #[inline]
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.accepted.is_empty() && self.rejected.is_empty()
    }
}

impl EventLogStore for FileEventLogStore {
    fn load_snapshot(&self) -> Result<EventLogSnapshot, StoreError> {
        Ok(EventLogSnapshot {
            accepted: self.accepted.clone(),
            rejected: self.rejected.iter().map(|(id, _)| *id).collect(),
        })
    }

    fn persist_accepted(&mut self, event: &Accepted<Fact>) -> Result<(), StoreError> {
        let id = event.id();
        if self.accepted_ids.contains(&id) || self.rejected_ids.contains(&id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        self.persist_line(&EventLogLineRef::Accepted { event })?;
        let _ = self.accepted_ids.insert(id);
        self.accepted.push(event.clone());
        Ok(())
    }

    fn persist_rejected(&mut self, id: EventId, reason: &str) -> Result<(), StoreError> {
        if self.accepted_ids.contains(&id) {
            return Err(StoreError::DuplicateEvent(id));
        }
        if self.rejected_ids.contains(&id) {
            return Ok(());
        }
        self.persist_line(&EventLogLineRef::Rejected { id, reason })?;
        let _ = self.rejected_ids.insert(id);
        self.rejected.push((id, reason.to_owned()));
        Ok(())
    }
}

fn io_backend_error(operation: &str, path: &Path, err: &io::Error) -> StoreError {
    StoreError::Backend(format!("failed to {operation} `{}`: {err}", path.display()))
}

fn ensure_session_dir(dir: &Path) -> Result<(), StoreError> {
    if dir.as_os_str().is_empty() {
        return Err(StoreError::Backend("session directory path must not be empty".to_owned()));
    }
    fs::create_dir_all(dir).map_err(|err| io_backend_error("create session directory", dir, &err))
}

fn replay_event_log_file(path: &Path) -> Result<ReplayedLog, StoreError> {
    match File::open(path) {
        Ok(file) => parse_event_log_reader(BufReader::new(file), path, MAX_EVENT_LOG_LINE_BYTES),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(ReplayedLog::empty()),
        Err(err) => Err(io_backend_error("open event log", path, &err)),
    }
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    path: &Path,
    max_line_bytes: usize,
    line_num: usize,
) -> Result<Option<Vec<u8>>, StoreError> {
    let limit = u64::try_from(max_line_bytes).unwrap_or(u64::MAX).saturating_add(1);
    let mut buf = Vec::new();
    let read = reader
        .take(limit)
        .read_until(b'\n', &mut buf)
        .map_err(|err| io_backend_error("read event log", path, &err))?;
    if read == 0 {
        return Ok(None);
    }
    if buf.len() > max_line_bytes {
        return Err(StoreError::Backend(format!(
            "event log `{}` line {line_num} exceeds {max_line_bytes} bytes",
            path.display()
        )));
    }
    if !buf.ends_with(b"\n") {
        return Err(StoreError::Backend(format!(
            "event log `{}` line {line_num} is truncated without trailing newline",
            path.display()
        )));
    }
    let _ = buf.pop();
    Ok(Some(buf))
}

fn parse_event_log_reader<R: BufRead>(
    mut reader: R,
    path: &Path,
    max_line_bytes: usize,
) -> Result<ReplayedLog, StoreError> {
    let mut replayed = ReplayedLog::empty();
    let mut causal_log: EventLog<Fact> = EventLog::new();
    let mut line_num = 0usize;

    while let Some(line) = read_bounded_line(&mut reader, path, max_line_bytes, line_num + 1)? {
        line_num += 1;
        let parsed: EventLogLine = serde_json::from_slice(&line).map_err(|err| {
            StoreError::Backend(format!(
                "corrupt event log `{}` line {line_num}: {err}",
                path.display()
            ))
        })?;
        match parsed {
            EventLogLine::Accepted { event } => {
                if replayed.accepted_ids.contains(&event.id)
                    || replayed.rejected_ids.contains(&event.id)
                {
                    return Err(StoreError::Backend(format!(
                        "duplicate event id {} in `{}` line {line_num}",
                        event.id,
                        path.display()
                    )));
                }
                let restored =
                    causal_log.restore_accepted(event.id, event.payload).map_err(|refusal| {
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
                let _ = replayed.accepted_ids.insert(event.id);
                replayed.accepted.push(restored);
            }
            EventLogLine::Rejected { id, reason } => {
                if replayed.accepted_ids.contains(&id) || replayed.rejected_ids.contains(&id) {
                    return Err(StoreError::Backend(format!(
                        "duplicate rejected event id {id} in `{}` line {line_num}",
                        path.display()
                    )));
                }
                let _ = causal_log.record_rejected(id);
                let _ = replayed.rejected_ids.insert(id);
                replayed.rejected.push((id, reason));
            }
        }
    }

    Ok(replayed)
}

fn encode_jsonl_line<T: serde::Serialize>(
    value: &T,
    max_line_bytes: usize,
) -> Result<Vec<u8>, StoreError> {
    let mut bytes = serde_json::to_vec(value)
        .map_err(|err| StoreError::Backend(format!("failed to serialize event log line: {err}")))?;
    bytes.push(b'\n');
    if bytes.len() > max_line_bytes {
        return Err(StoreError::Backend(format!(
            "serialized event log line exceeds {max_line_bytes} bytes"
        )));
    }
    Ok(bytes)
}

fn append_and_sync(file: &mut File, bytes: &[u8], path: &Path) -> Result<(), StoreError> {
    file.write_all(bytes)
        .and_then(|()| file.sync_data())
        .map_err(|err| io_backend_error("persist event log", path, &err))
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::io::Cursor;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use symbiote_context::ContextId;
    use symbiote_event_log::{Accepted, EventId, Proposal};
    use symbiote_kernel::{
        CapabilityId, Command, ExecutionState, Fact, JobId, ROOT_SCOPE_ID, SessionId,
    };
    use symbiote_petri::{
        GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet,
    };

    use super::{
        EVENT_LOG_FILE_NAME, FileEventLogStore, append_and_sync, encode_jsonl_line,
        parse_event_log_reader, replay_event_log_file,
    };
    use crate::event_store::{EventLogSnapshot, EventLogStore, StoreError};

    static TEMP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TempSessionDir {
        path: PathBuf,
    }

    impl TempSessionDir {
        fn new(label: &str) -> Self {
            let seq = TEMP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("symbiote-runtime-{label}-{}-{seq}", std::process::id()));
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempSessionDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.path));
        }
    }

    fn sample_two_accepted() -> Option<(Accepted<Fact>, Accepted<Fact>)> {
        let p1 = PlaceId::const_new::<1>();
        let p2 = PlaceId::const_new::<2>();
        let t1 = TransitionId::const_new::<1>();
        let tr = Transition::try_atomic(
            t1,
            vec![InputPort::dependency(p1, None)],
            vec![p2],
            CapabilityId::const_new::<1>(),
        )
        .ok()?;
        let net = PetriNet::try_new(vec![p1, p2], vec![tr]).ok()?;
        let workflow = WorkflowNet::try_new(net, p1, p2, Vec::new()).ok()?;
        let e1 = EventId::try_new(1, 1).ok()?;
        let e2 = EventId::try_new(1, 2).ok()?;
        let mut state = ExecutionState::new();
        let a1 = state
            .apply(Proposal::new(
                e1,
                Command::StartSession {
                    session: SessionId::const_new::<1>(),
                    workflow,
                    initial_context_id: ContextId::const_new::<1>(),
                    entry_outcome: GuardTag::const_new::<1>(),
                },
            ))
            .ok()?;
        let a2 = state
            .apply(Proposal::new(
                e2,
                Command::CreateJob {
                    scope: ROOT_SCOPE_ID,
                    job: JobId::const_new::<1>(),
                    transition: t1,
                    selected_indices: vec![0],
                },
            ))
            .ok()?;
        Some((a1, a2))
    }

    struct FailingSerialize;

    impl serde::Serialize for FailingSerialize {
        fn serialize<S: serde::Serializer>(&self, _serializer: S) -> Result<S::Ok, S::Error> {
            Err(serde::ser::Error::custom("cannot serialize"))
        }
    }

    mod file_event_log_store {
        use super::*;

        #[test]
        fn opens_creates_persists_detects_duplicates_and_replays_across_reopen() {
            let dir = TempSessionDir::new("event-log-roundtrip");
            let checked = (|| -> Option<()> {
                let (ev1, ev2) = sample_two_accepted()?;
                let rej_id = EventId::try_new(2, 1).ok()?;

                let mut store = FileEventLogStore::open(dir.path()).ok()?;
                assert_ne!(format!("{store:?}"), "");
                assert_eq!(store.dir(), dir.path());
                assert_eq!(store.path(), dir.path().join(EVENT_LOG_FILE_NAME));
                assert!(store.is_empty());
                assert_eq!(store.accepted(), []);
                assert_eq!(store.rejected_reasons(), []);
                assert_eq!(store.load_snapshot(), Ok(EventLogSnapshot::new()));

                // Persist accepted and rejected events, enforcing duplicate/disjoint rules.
                assert_eq!(store.persist_accepted(&ev1), Ok(()));
                assert!(!store.is_empty());
                assert_eq!(store.persist_accepted(&ev1), Err(StoreError::DuplicateEvent(ev1.id())));
                assert_eq!(
                    store.persist_rejected(ev1.id(), "conflict"),
                    Err(StoreError::DuplicateEvent(ev1.id()))
                );

                assert_eq!(store.persist_rejected(rej_id, "stale worker report"), Ok(()));
                // Idempotent duplicate rejection does not append a duplicate line.
                assert_eq!(store.persist_rejected(rej_id, "ignored duplicate"), Ok(()));
                assert_eq!(store.rejected_reasons(), &[(rej_id, "stale worker report".to_owned())]);

                assert_eq!(store.persist_accepted(&ev2), Ok(()));
                assert_eq!(store.accepted(), &[ev1.clone(), ev2.clone()]);

                let expected_snapshot = EventLogSnapshot {
                    accepted: vec![ev1.clone(), ev2.clone()],
                    rejected: vec![rej_id],
                };
                assert_eq!(store.load_snapshot(), Ok(expected_snapshot.clone()));
                drop(store);

                // Re-open fresh instance from disk and confirm exact snapshot parity.
                let mut reopened = FileEventLogStore::open(dir.path()).ok()?;
                assert_eq!(reopened.load_snapshot(), Ok(expected_snapshot));
                assert_eq!(reopened.accepted(), &[ev1, ev2]);
                assert_eq!(
                    reopened.rejected_reasons(),
                    &[(rej_id, "stale worker report".to_owned())]
                );

                // Rejecting an already-rejected ID on a separate store rejects subsequent accepted ID.
                let dir2 = TempSessionDir::new("event-log-rej-first");
                let mut conflict_store = FileEventLogStore::open(dir2.path()).ok()?;
                let ev_conflict = sample_two_accepted()?.0;
                assert_eq!(
                    conflict_store.persist_rejected(ev_conflict.id(), "rejected first"),
                    Ok(())
                );
                assert!(!conflict_store.is_empty());
                assert_eq!(
                    conflict_store.persist_accepted(&ev_conflict),
                    Err(StoreError::DuplicateEvent(ev_conflict.id()))
                );
                // Reopened store retains the rejected-before-accepted conflict guard.
                assert_eq!(
                    reopened.persist_accepted(&ev_conflict),
                    Err(StoreError::DuplicateEvent(ev_conflict.id()))
                );
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fails_closed_on_invalid_paths_and_io_errors() {
            let checked = (|| -> Option<()> {
                // Empty directory path fails closed.
                assert!(matches!(FileEventLogStore::open(""), Err(StoreError::Backend(_))));

                // Non-directory session path fails closed.
                let file_as_dir = TempSessionDir::new("file-as-dir");
                fs::create_dir_all(file_as_dir.path()).ok()?;
                let blocker = file_as_dir.path().join("not_a_dir");
                fs::write(&blocker, b"file").ok()?;
                assert!(matches!(FileEventLogStore::open(&blocker), Err(StoreError::Backend(_))));

                // Directory in place of event_log.jsonl fails open/read.
                let dir_as_log = TempSessionDir::new("dir-as-log");
                fs::create_dir_all(dir_as_log.path().join(EVENT_LOG_FILE_NAME)).ok()?;
                assert!(matches!(
                    FileEventLogStore::open(dir_as_log.path()),
                    Err(StoreError::Backend(_))
                ));

                // Open error other than NotFound (path with null byte fails File::open).
                let bad_path = Path::new("bad\0path");
                assert!(matches!(replay_event_log_file(bad_path), Err(StoreError::Backend(_))));

                // Encoder errors (failing Serialize + size cap) and append_and_sync write error.
                assert!(matches!(
                    encode_jsonl_line(&FailingSerialize, 1024),
                    Err(StoreError::Backend(_))
                ));
                assert!(matches!(encode_jsonl_line(&"0123456789", 4), Err(StoreError::Backend(_))));

                let ro_dir = TempSessionDir::new("ro-append");
                fs::create_dir_all(ro_dir.path()).ok()?;
                let ro_path = ro_dir.path().join(EVENT_LOG_FILE_NAME);
                fs::write(&ro_path, b"").ok()?;
                let mut ro_file = File::open(&ro_path).ok()?;
                assert!(matches!(
                    append_and_sync(&mut ro_file, b"line\n", &ro_path),
                    Err(StoreError::Backend(_))
                ));

                // Read-only event_log.jsonl passes replay but fails append open.
                let orig_perms = fs::metadata(&ro_path).ok()?.permissions();
                let mut perms = orig_perms.clone();
                perms.set_readonly(true);
                fs::set_permissions(&ro_path, perms).ok()?;
                let open_res = FileEventLogStore::open(ro_dir.path());
                fs::set_permissions(&ro_path, orig_perms).ok()?;
                assert!(matches!(open_res, Err(StoreError::Backend(_))));

                // Write/size failure leaves in-memory mirror unchanged (fsync before mirror update).
                let (ev1, _) = sample_two_accepted()?;
                let rej_id = EventId::try_new(2, 9).ok()?;
                let mut fail_store = FileEventLogStore::open(ro_dir.path()).ok()?;
                fail_store.max_line_bytes = 8;
                assert!(matches!(
                    fail_store.persist_rejected(rej_id, "too-long-for-cap"),
                    Err(StoreError::Backend(_))
                ));
                assert_eq!(fail_store.rejected_reasons(), []);
                fail_store.max_line_bytes = super::super::MAX_EVENT_LOG_LINE_BYTES;
                fail_store.file = File::open(&ro_path).ok()?;
                assert!(matches!(fail_store.persist_accepted(&ev1), Err(StoreError::Backend(_))));
                assert_eq!(fail_store.accepted(), []);
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }

        #[test]
        fn fails_closed_on_corrupt_truncated_duplicate_and_causal_mismatch_lines() {
            let checked = (|| -> Option<()> {
                let (ev1, ev2) = sample_two_accepted()?;
                let rej_id = EventId::try_new(2, 1).ok()?;

                // Corrupt JSON, unknown fields, truncated trailing line, and oversized line.
                let p = Path::new("event_log.jsonl");
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(b"{not-json\n"), p, 1024),
                    Err(StoreError::Backend(_))
                ));
                assert!(matches!(
                    parse_event_log_reader(
                        Cursor::new(
                            br#"{"kind":"rejected","id":{"producer":1,"seq":1},"reason":"x","extra":1}
"#
                        ),
                        p,
                        1024,
                    ),
                    Err(StoreError::Backend(_))
                ));
                assert!(matches!(
                    parse_event_log_reader(
                        Cursor::new(
                            br#"{"kind":"rejected","id":{"producer":1,"seq":1},"reason":"x"}"#
                        ),
                        p,
                        1024,
                    ),
                    Err(StoreError::Backend(_))
                ));
                assert!(matches!(
                    parse_event_log_reader(
                        Cursor::new(
                            br#"{"kind":"rejected","id":{"producer":1,"seq":1},"reason":"too-long"}
"#
                        ),
                        p,
                        16,
                    ),
                    Err(StoreError::Backend(_))
                ));

                // Duplicate accepted ID, duplicate rejected ID, accepted-vs-rejected conflict.
                let ev1_line = encode_jsonl_line(
                    &super::super::EventLogLineRef::Accepted { event: &ev1 },
                    1024 * 1024,
                )
                .ok()?;
                let ev2_line = encode_jsonl_line(
                    &super::super::EventLogLineRef::Accepted { event: &ev2 },
                    1024 * 1024,
                )
                .ok()?;
                let rej_line = encode_jsonl_line(
                    &super::super::EventLogLineRef::Rejected { id: rej_id, reason: "bad" },
                    1024,
                )
                .ok()?;
                let rej_ev1_line = encode_jsonl_line(
                    &super::super::EventLogLineRef::Rejected { id: ev1.id(), reason: "dup" },
                    1024,
                )
                .ok()?;

                let mut dup_acc = ev1_line.clone();
                dup_acc.extend_from_slice(&ev1_line);
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(dup_acc), p, 1024 * 1024),
                    Err(StoreError::Backend(_))
                ));

                let mut dup_rej = rej_line.clone();
                dup_rej.extend_from_slice(&rej_line);
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(dup_rej), p, 1024 * 1024),
                    Err(StoreError::Backend(_))
                ));

                let mut acc_then_rej = ev1_line.clone();
                acc_then_rej.extend_from_slice(&rej_ev1_line);
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(acc_then_rej), p, 1024 * 1024),
                    Err(StoreError::Backend(_))
                ));

                let mut rej_then_acc = rej_ev1_line;
                rej_then_acc.extend_from_slice(&ev1_line);
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(rej_then_acc), p, 1024 * 1024),
                    Err(StoreError::Backend(_))
                ));

                // Missing causal ancestor (ev2 without ev1) fails closed.
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(ev2_line), p, 1024 * 1024),
                    Err(StoreError::Backend(_))
                ));

                // Tampered causal depth fails closed.
                let ev1_str = String::from_utf8(ev1_line).ok()?;
                let tampered = ev1_str.replacen(r#""depth":0"#, r#""depth":1"#, 1);
                assert_ne!(tampered, ev1_str);
                assert!(matches!(
                    parse_event_log_reader(Cursor::new(tampered.into_bytes()), p, 1024 * 1024),
                    Err(StoreError::Backend(_))
                ));
                Some(())
            })();
            assert_eq!(checked, Some(()));
        }
    }
}

#[cfg(test)]
mod proptests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use proptest::prelude::*;
    use symbiote_event_log::EventId;

    use super::FileEventLogStore;
    use crate::event_store::EventLogStore;

    static PROP_DIR_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct PropTempDir(PathBuf);

    impl PropTempDir {
        fn new() -> Self {
            let seq = PROP_DIR_COUNTER.fetch_add(1, Ordering::Relaxed);
            Self(
                std::env::temp_dir()
                    .join(format!("symbiote-file-store-prop-{}-{seq}", std::process::id())),
            )
        }
    }

    impl Drop for PropTempDir {
        fn drop(&mut self) {
            drop(fs::remove_dir_all(&self.0));
        }
    }

    mod file_event_log_store {
        use super::*;

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(16))]

            #[test]
            fn persists_distinct_rejected_ids_and_reopens_with_exact_order(
                seqs in prop::collection::vec(1u64..=32, 0..=16)
            ) {
                let dir = PropTempDir::new();
                let opened = FileEventLogStore::open(&dir.0);
                prop_assert!(opened.is_ok());
                if let Ok(mut store) = opened {
                    let mut expected = Vec::new();
                    for seq in seqs {
                        if let Ok(id) = EventId::try_new(2, seq) {
                            prop_assert_eq!(store.persist_rejected(id, "refused"), Ok(()));
                            if !expected.contains(&id) {
                                expected.push(id);
                            }
                        }
                    }
                    drop(store);

                    let reopened = FileEventLogStore::open(&dir.0);
                    prop_assert!(reopened.is_ok());
                    if let Ok(after) = reopened {
                        let snap = after.load_snapshot();
                        prop_assert!(snap.is_ok());
                        if let Ok(snapshot) = snap {
                            prop_assert_eq!(snapshot.rejected, expected);
                            prop_assert!(snapshot.accepted.is_empty());
                        }
                    }
                }
            }
        }
    }
}
