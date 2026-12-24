//! Hostile-filesystem and hostile-`Item` serde probes for durable stores.
//!
//! Exercises directories where files are expected, unreadable files, read-only
//! directories, parent-is-a-file, root path targets, oversized event-log lines,
//! malformed `contexts.jsonl` decoder records, hostile `Item` serde codecs
//! (failing serialize, lossy round-trip, failing deserialize, deeply nested JSON),
//! and `DurableContextStore` lifecycle/usability after refusals.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_context::{Context, ContextId, ContextItemBytes, ContextStore};
use symbiote_runtime::{
    ContextStoreSink, DurableContextStore, FileContextLog, FileEventLogStore,
    MAX_EVENT_LOG_LINE_BYTES, SessionPersistence, StoreError, load_context_store,
    save_context_store,
};
use symbiote_sim::{OracleError, SimError};

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Result<Self, SimError> {
        let pid = std::process::id();
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("symbiote-sim-fshostile-{tag}-{pid}-{seq}"));
        fs::create_dir_all(&dir).or(Err(violated("scratch")))?;
        Ok(Self(dir))
    }

    fn sub(&self, name: &str) -> PathBuf {
        let p = self.0.join(name);
        drop(fs::create_dir_all(&p));
        p
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        fn relax(p: &Path) {
            drop(fs::set_permissions(p, fs::Permissions::from_mode(0o755)));
            if let Ok(rd) = fs::read_dir(p) {
                for entry in rd.flatten() {
                    let path = entry.path();
                    drop(fs::set_permissions(&path, fs::Permissions::from_mode(0o755)));
                    if path.is_dir() {
                        relax(&path);
                    }
                }
            }
        }
        relax(&self.0);
        drop(fs::remove_dir_all(&self.0));
    }
}

const fn violated(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

#[allow(
    clippy::needless_pass_by_value,
    reason = "takes the probed call's Result by value so call sites stay `expect_err(call, ..)`"
)]
fn expect_err<T>(
    r: Result<T, StoreError>,
    field: &'static str,
    hits: &mut usize,
) -> Result<(), SimError> {
    if r.is_ok() {
        return Err(violated(field));
    }
    *hits += 1;
    Ok(())
}

fn ctx(items: &[&str]) -> Context<String> {
    Context::try_new(items.iter().map(|s| (*s).to_owned()).collect()).unwrap_or_default()
}

/// Item whose `Serialize` always fails.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct FailingSer(u8);

impl serde::Serialize for FailingSer {
    fn serialize<S: serde::Serializer>(&self, _s: S) -> Result<S::Ok, S::Error> {
        Err(serde::ser::Error::custom("hostile item refuses to serialize"))
    }
}

impl<'de> serde::Deserialize<'de> for FailingSer {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        u8::deserialize(d).map(Self)
    }
}

/// Item that serializes to a constant so round-trip decode never equals the original.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct Lossy(u8);

impl serde::Serialize for Lossy {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u8(0)
    }
}

impl<'de> serde::Deserialize<'de> for Lossy {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        u8::deserialize(d).map(Self)
    }
}

/// Item that serializes cleanly but whose `Deserialize` always fails.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct WriteOnly(u8);

impl serde::Serialize for WriteOnly {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u8(self.0)
    }
}

impl<'de> serde::Deserialize<'de> for WriteOnly {
    fn deserialize<D: serde::Deserializer<'de>>(_d: D) -> Result<Self, D::Error> {
        Err(serde::de::Error::custom("hostile item refuses to deserialize"))
    }
}

/// Transparent JSON item wrapper implementing `ContextItemBytes`.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
struct JsonItem(serde_json::Value);

impl serde::Serialize for JsonItem {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> serde::Deserialize<'de> for JsonItem {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        serde_json::Value::deserialize(d).map(Self)
    }
}

impl ContextItemBytes for JsonItem {
    fn context_item_bytes(&self) -> usize {
        self.0.to_string().len()
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        ContextItemBytes::feed_canonical_bytes(self.0.to_string().as_str(), sink);
    }
}

impl ContextItemBytes for FailingSer {
    fn context_item_bytes(&self) -> usize {
        1
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        sink(&[self.0]);
    }
}

impl ContextItemBytes for Lossy {
    fn context_item_bytes(&self) -> usize {
        1
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        sink(&[self.0]);
    }
}

impl ContextItemBytes for WriteOnly {
    fn context_item_bytes(&self) -> usize {
        1
    }

    fn feed_canonical_bytes(&self, sink: &mut dyn FnMut(&[u8])) {
        sink(&[self.0]);
    }
}

fn nested_value(depth: usize) -> JsonItem {
    let mut v = serde_json::Value::String("leaf\\\"[{".to_owned());
    for _ in 0..depth {
        v = serde_json::Value::Array(vec![v]);
    }
    JsonItem(v)
}

fn image(dir: &Path) -> std::io::Result<BTreeMap<PathBuf, Option<Vec<u8>>>> {
    let mut found = BTreeMap::new();
    let mut left = vec![dir.to_path_buf()];
    while let Some(cur) = left.pop() {
        for entry in fs::read_dir(cur)? {
            let path = entry?.path();
            let bytes = if path.is_dir() { None } else { Some(fs::read(&path)?) };
            if bytes.is_none() {
                left.push(path.clone());
            }
            let _prev = found.insert(path, bytes);
        }
    }
    Ok(found)
}

fn expect_refused<T>(
    dir: &Path,
    op: impl FnOnce() -> Result<T, StoreError>,
    field: &'static str,
    hits: &mut usize,
) -> Result<(), SimError> {
    let before = image(dir).or(Err(violated("image")))?;
    expect_err(op(), field, hits)?;
    if image(dir).or(Err(violated("image")))? != before {
        return Err(violated("refused_write_changed_the_directory"));
    }
    Ok(())
}

fn probe_hostile_items(s: &Scratch, hits: &mut usize) -> Result<(), SimError> {
    const FIRST: ContextId = ContextId::const_new::<1>();
    let dir = s.sub("failser");
    let (mut log, _) =
        FileContextLog::<FailingSer>::open(&dir).or(Err(violated("failser_open")))?;
    let c = Context::try_new(vec![FailingSer(1)]).or(Err(violated("ctx")))?;
    expect_refused(&dir, || log.persist_context(FIRST, &c), "failser_persisted", hits)?;
    let mut store = ContextStore::new();
    let _id = store.intern(c);
    let dir = s.sub("failser-snap");
    let save = || save_context_store(dir.join("contexts.json"), &store);
    expect_refused(&dir, save, "failser_snapshot_saved", hits)?;

    let dir = s.sub("lossy");
    let (mut log, _) = FileContextLog::<Lossy>::open(&dir).or(Err(violated("lossy_open")))?;
    let c = Context::try_new(vec![Lossy(7)]).or(Err(violated("ctx")))?;
    expect_refused(&dir, || log.persist_context(FIRST, &c), "lossy_persisted", hits)?;

    let dir = s.sub("wo");
    let (mut log, _) = FileContextLog::<WriteOnly>::open(&dir).or(Err(violated("wo_open")))?;
    let c = Context::try_new(vec![WriteOnly(7)]).or(Err(violated("ctx")))?;
    expect_refused(&dir, || log.persist_context(FIRST, &c), "writeonly_persisted", hits)?;
    if !log.is_empty() {
        return Err(violated("refused_entry_left_line"));
    }

    let dir = s.sub("nest");
    let (mut log, _) = FileContextLog::<JsonItem>::open(&dir).or(Err(violated("nest_open")))?;
    let deep = Context::try_new(vec![nested_value(150)]).or(Err(violated("ctx")))?;
    expect_refused(&dir, || log.persist_context(FIRST, &deep), "deep_nesting_persisted", hits)?;
    let shallow = Context::try_new(vec![
        nested_value(20),
        JsonItem(serde_json::Value::String("\\\\\"]]]}}}".to_owned())),
    ])
    .or(Err(violated("ctx")))?;
    log.persist_context(FIRST, &shallow).or(Err(violated("escaped_shallow_refused")))?;
    drop(log);
    let reloaded =
        FileContextLog::<JsonItem>::load_readonly(&dir).or(Err(violated("escaped_reload")))?;
    if reloaded.get(FIRST) != Some(&shallow) {
        return Err(violated("escaped_reload_mismatch"));
    }
    let mut store = ContextStore::new();
    let _id = store.intern(deep);
    let dir = s.sub("deep-snap");
    let save = || save_context_store(dir.join("contexts.json"), &store);
    expect_refused(&dir, save, "deep_snapshot_saved", hits)
}

fn probe_context_log_lines(s: &Scratch, hits: &mut usize) -> Result<(), SimError> {
    let bad_lines: &[&str] = &[
        "[]",
        "\"entry\"",
        "{\"kind\":5,\"id\":1,\"context\":[\"a\"]}",
        "{\"kind\":\"bogus\",\"id\":1,\"context\":[\"a\"]}",
        "{\"kind\":\"entry\",\"kind\":\"entry\",\"id\":1,\"context\":[\"a\"]}",
        "{\"kind\":\"entry\",\"id\":1,\"id\":1,\"context\":[\"a\"]}",
        "{\"kind\":\"entry\",\"id\":1,\"context\":[\"a\"],\"context\":[\"a\"]}",
        "{\"kind\":\"watermark\",\"next_id\":2,\"next_id\":2}",
        "{\"kind\":\"entry\",\"id\":1,\"context\":[\"a\"],\"next_id\":2}",
        "{\"kind\":\"watermark\",\"next_id\":2,\"id\":1}",
        "{\"kind\":\"watermark\",\"next_id\":2,\"context\":[\"a\"]}",
        "{\"id\":1,\"context\":[\"a\"]}",
        "{\"kind\":\"entry\",\"context\":[\"a\"]}",
        "{\"kind\":\"entry\",\"id\":1}",
        "{\"kind\":\"watermark\"}",
        "{\"kind\":\"entry\",\"id\":1,\"context\":[\"a\"],\"extra\":0}",
    ];
    for (i, line) in bad_lines.iter().enumerate() {
        let dir = s.sub(&format!("ctxline-{i}"));
        fs::write(dir.join("contexts.jsonl"), format!("{line}\n")).or(Err(violated("write")))?;
        if FileContextLog::<String>::open(&dir).is_ok() {
            return Err(violated("hostile_context_line_accepted"));
        }
        *hits += 1;
    }
    let dir = s.sub("ctxline-good");
    fs::write(
        dir.join("contexts.jsonl"),
        "{\"kind\":\"entry\",\"id\":1,\"context\":[\"a\"]}\n{\"kind\":\"watermark\",\"next_id\":2}\n",
    )
    .or(Err(violated("write")))?;
    let (log, store) =
        FileContextLog::<String>::open(&dir).or(Err(violated("good_context_line_refused")))?;
    if store.len() != 1 || log.len() != 1 {
        return Err(violated("good_context_line_shape"));
    }
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<(), SimError> {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).or(Err(violated("set_mode")))
}

fn probe_modes(
    s: &Scratch,
    store: &ContextStore<String>,
    hits: &mut usize,
    unbound: &mut usize,
) -> Result<(), SimError> {
    let file = s.sub("unreadable").join("contexts.json");
    save_context_store(&file, store).or(Err(violated("save_contexts")))?;
    set_mode(&file, 0o000)?;
    if fs::read(&file).is_ok() {
        *unbound += 1;
    } else {
        expect_err(load_context_store::<String>(&file), "unreadable_contexts_loaded", hits)?;
    }
    set_mode(&file, 0o644)?;
    let dir = s.sub("readonly");
    set_mode(&dir, 0o555)?;
    if fs::write(dir.join("probe"), b"x").is_ok() {
        *unbound += 1;
    } else {
        let saved = save_context_store(dir.join("contexts.json"), store);
        expect_err(saved, "save_into_readonly_dir", hits)?;
    }
    set_mode(&dir, 0o755)
}

fn probe_fs_shapes(s: &Scratch, hits: &mut usize, unbound: &mut usize) -> Result<(), SimError> {
    let d = s.sub("dirs");
    for name in ["event_log.jsonl", "contexts.jsonl", "contexts.json"] {
        drop(fs::create_dir_all(d.join(name).join("x")));
    }
    expect_err(FileEventLogStore::open(&d), "event_log_dir_opened", hits)?;
    expect_err(
        FileEventLogStore::load_snapshot_readonly(&d),
        "event_log_dir_readonly_loaded",
        hits,
    )?;
    expect_err(FileContextLog::<String>::open(&d), "context_log_dir_opened", hits)?;
    expect_err(
        FileContextLog::<String>::load_readonly(&d),
        "context_log_dir_readonly_loaded",
        hits,
    )?;
    expect_err(
        load_context_store::<String>(&d.join("contexts.json")),
        "contexts_json_dir_loaded",
        hits,
    )?;
    let mut store = ContextStore::new();
    let _id = store.intern(ctx(&["u"]));
    probe_modes(s, &store, hits, unbound)?;

    let d = s.sub("parentfile");
    fs::write(d.join("blocker"), b"x").or(Err(violated("write")))?;
    expect_err(
        save_context_store(d.join("blocker").join("contexts.json"), &store),
        "save_under_file_parent",
        hits,
    )?;
    expect_err(save_context_store(Path::new("/"), &store), "save_to_root", hits)?;

    let d = s.sub("hugeline");
    let mut huge = vec![b'x'; MAX_EVENT_LOG_LINE_BYTES + 16];
    huge.push(b'\n');
    fs::write(d.join("event_log.jsonl"), &huge).or(Err(violated("write")))?;
    expect_err(FileEventLogStore::open(&d), "huge_event_line_opened", hits)?;

    let d = s.sub("fallback");
    let persistence = SessionPersistence::open(&d).or(Err(violated("persist_open")))?;
    persistence.save_contexts(&store).or(Err(violated("save_contexts")))?;
    let loaded =
        persistence.load_readonly_contexts::<String>().or(Err(violated("fallback_load")))?;
    if loaded.len() != 1 {
        return Err(violated("fallback_snapshot_len"));
    }
    Ok(())
}

#[allow(
    clippy::len_zero,
    reason = "oracle cross-checks `is_empty()` against `len()` independently"
)]
fn probe_durable_store_and_sink(s: &Scratch, hits: &mut usize) -> Result<(), SimError> {
    let d = s.sub("durable");
    let mut durable = DurableContextStore::<String>::open(&d).or(Err(violated("durable_open")))?;
    if !durable.is_empty() || durable.len() != 0 {
        return Err(violated("durable_fresh_nonempty"));
    }
    let a = ctx(&["a"]);
    let id = durable
        .intern(a.clone())
        .or(Err(violated("durable_intern_store")))?
        .or(Err(violated("durable_intern_ctx")))?;
    let again = durable
        .intern(a.clone())
        .or(Err(violated("durable_reintern_store")))?
        .or(Err(violated("durable_reintern_ctx")))?;
    if again != id
        || durable.find_id(&a) != Some(id)
        || durable.get(id) != Some(&a)
        || durable.len() != 1
    {
        return Err(violated("durable_intern_idempotence"));
    }
    if durable.next_id().is_none() || durable.contexts().len() != durable.log().len() {
        return Err(violated("durable_accessors"));
    }
    let (mut log, store) = durable.into_parts();
    if store.len() != 1 {
        return Err(violated("durable_into_parts"));
    }
    log.ensure_persisted(id, &a).or(Err(violated("ensure_persisted_match")))?;
    expect_err(log.ensure_persisted(id, &ctx(&["other"])), "ensure_persisted_conflict", hits)?;
    expect_err(
        log.ensure_persisted(ContextId::const_new::<99>(), &a),
        "ensure_persisted_missing",
        hits,
    )?;
    log.persist_context(ContextId::const_new::<77>(), &ctx(&["b"]))
        .or(Err(violated("log_unusable_after_refusal")))?;
    drop(log);
    let reopened = DurableContextStore::<String>::open(&d).or(Err(violated("durable_reopen")))?;
    if reopened.len() != 2 {
        return Err(violated("durable_reopen_len"));
    }
    Ok(())
}

#[test]
fn hostile_filesystem_and_item_serde_probes_fail_closed_without_mutating_state() {
    let s = Scratch::new("matrix");
    assert!(s.is_ok(), "scratch creation failed: {s:?}");
    if let Ok(scratch) = s {
        let (mut hits, mut unbound) = (0usize, 0usize);
        assert_eq!(probe_hostile_items(&scratch, &mut hits), Ok(()));
        assert_eq!(probe_context_log_lines(&scratch, &mut hits), Ok(()));
        assert_eq!(probe_fs_shapes(&scratch, &mut hits, &mut unbound), Ok(()));
        assert_eq!(probe_durable_store_and_sink(&scratch, &mut hits), Ok(()));
        assert!(
            hits + unbound >= 32,
            "expected >=32 hostile probes (got hits={hits} unbound={unbound})"
        );
    }
}
