//! Descriptors of external producers, written by this program and by others.
//!
//! Descriptors that the program makes go through both decoders and a real artifact store.
//! Documents from elsewhere are put together field by field, so that it is known how each one
//! must be answered. Others are canonical documents with a few bytes changed.
//!
//! Oracles:
//! - a descriptor comes back the same from both decoders and from the store, with the exact
//!   bytes of its prompt and instructions;
//! - a document with one bad part is refused, and one from a later version is named as that;
//! - the strict decoder accepts exactly the documents that the other one accepts and that are
//!   written the way this program writes them;
//! - no digest with a label is accepted before format version 2.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_atlas::{ModelName, PatternId, PatternVersion};
use symbiote_kernel::{ArtifactDigest, DigestAlgorithm};
use symbiote_runtime::sync_probe::with_sync;
use symbiote_runtime::{
    ArtifactLookup, ArtifactStatus, ArtifactStore as _, FileArtifactStore, FormatVersion,
    ProducerDescriptor, ProducerDescriptorDecodeError, ProducerDescriptorLookup,
    ProducerPatternRef, ProviderName, RecordedProducer,
};

use symbiote_sim::{OracleError, SimError, SimRng};

const RECORDED: usize = 6;
const DOCUMENTS: usize = 40;
const CHANGED: usize = 40;

const PROVIDER_CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789-_";
const MODEL_CHARS: &[u8] = b"abcXYZ0123456789-_.:/";
const PATTERN_CHARS: &[u8] = b"abcxyz0123456789-_/";

/// Counters returned by [`run_producer_descriptor_chaos`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ProducerDescriptorReport {
    accepted: usize,
    unsupported: usize,
    invalid: usize,
    canonical: usize,
    changed_accepted: usize,
    labels_refused: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn made<E>(_: E) -> SimError {
    fail("producer_descriptor_fixture")
}

static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(0);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, SimError> {
        let pid = std::process::id();
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("symbiote-sim-producer-{pid}-{seq}"));
        drop(fs::remove_dir_all(&dir));
        fs::create_dir(&dir).map_err(made)?;
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        drop(fs::remove_dir_all(&self.0));
    }
}

fn pick<T: Copy>(rng: &mut SimRng, items: &[T]) -> T {
    items[rng.next_usize_below(items.len())]
}

/// Text of 1 to `max` characters, often of exactly `max`.
fn token(rng: &mut SimRng, chars: &[u8], max: usize) -> String {
    let len = if rng.chance_percent(20) { max } else { 1 + rng.next_usize_below(max.min(12)) };
    (0..len).map(|_| char::from(pick(rng, chars))).collect()
}

fn bytes(rng: &mut SimRng, max: usize) -> Vec<u8> {
    (0..rng.next_usize_below(max + 1)).map(|_| rng.next_u64().to_le_bytes()[0]).collect()
}

/// A digest without a label, or with the label of one of the algorithms.
fn digest(form: Option<DigestAlgorithm>, bytes: &[u8]) -> Result<ArtifactDigest, SimError> {
    form.map_or_else(
        || ArtifactDigest::from_bytes(bytes),
        |algorithm| ArtifactDigest::from_bytes_with_algorithm(algorithm, bytes),
    )
    .map_err(made)
}

const FORMS: [Option<DigestAlgorithm>; 4] =
    [None, None, Some(DigestAlgorithm::Fnv1a128), Some(DigestAlgorithm::Sha256)];

fn recorded(rng: &mut SimRng) -> Result<RecordedProducer, SimError> {
    let provider = ProviderName::try_new(token(rng, PROVIDER_CHARS, 64)).map_err(made)?;
    let model = if rng.chance_percent(60) {
        Some(ModelName::try_new(token(rng, MODEL_CHARS, 128)).map_err(made)?)
    } else {
        None
    };
    let instructions = rng.chance_percent(50).then(|| bytes(rng, 200));
    let mut recorded = RecordedProducer::new(provider, model, instructions, bytes(rng, 400));
    if rng.chance_percent(50) {
        let id = PatternId::try_new(token(rng, PATTERN_CHARS, 64)).map_err(made)?;
        let version = PatternVersion::try_from_u16(pick(rng, &[1, 2, 300, u16::MAX]))
            .ok_or_else(|| fail("producer_descriptor_fixture"))?;
        recorded = recorded.with_pattern(ProducerPatternRef::new(id, version));
    }
    Ok(recorded)
}

/// One descriptor of this program in each format version, through both decoders.
fn check_versions(
    recorded: &RecordedProducer,
    form: Option<DigestAlgorithm>,
    report: &mut ProducerDescriptorReport,
) -> Result<(), SimError> {
    let descriptor = match form {
        None => recorded.to_descriptor(),
        Some(algorithm) => recorded.to_descriptor_with_algorithm(algorithm),
    }
    .map_err(made)?;
    let expected = |bytes: Option<&[u8]>| bytes.map(|bytes| digest(form, bytes)).transpose();
    check(
        descriptor.instruction_digest() == expected(recorded.instructions())?.as_ref()
            && descriptor.prompt_digest() == expected(Some(recorded.prompt()))?.as_ref(),
        "producer_descriptor_digests",
    )?;
    for version in
        [FormatVersion::LEGACY_V0, FormatVersion::V1, FormatVersion::V2, FormatVersion::CURRENT]
    {
        let descriptor = descriptor.clone().with_format_version(version);
        let text = descriptor.encode_canonical_json();
        let by_serde = serde_json::to_vec(&descriptor).map_err(made)?;
        check(text == by_serde, "producer_descriptor_encodings_differ")?;
        let decoded = both(&text)?;
        if form.is_some() && version.as_u8() < 2 {
            check(class(&decoded) == Class::Invalid, "producer_descriptor_early_label")?;
            report.labels_refused += 1;
        } else {
            check(decoded.as_ref() == Ok(&descriptor), "producer_descriptor_round_trip")?;
        }
    }
    Ok(())
}

/// The descriptor and the bytes that it names, through the store.
fn check_stored(
    store: &mut FileArtifactStore,
    recorded: &RecordedProducer,
) -> Result<(), SimError> {
    let descriptor = recorded.to_descriptor().map_err(made)?;
    let id = recorded.store_in(store).map_err(made)?;
    check(descriptor.content_digest().as_ref() == Ok(&id), "producer_descriptor_content_digest")?;
    let found = ProducerDescriptorLookup::Available(descriptor.clone());
    check(ProducerDescriptor::load_from(store, &id) == found, "producer_descriptor_load")?;
    check(
        ProducerDescriptor::load_canonical_from(store, &id) == found,
        "producer_descriptor_load_canonical",
    )?;
    let parts = [
        (descriptor.instruction_digest(), recorded.instructions()),
        (descriptor.prompt_digest(), Some(recorded.prompt())),
    ];
    for (digest, bytes) in parts {
        let found = digest.map(|digest| store.get(digest));
        let expected = bytes.map(|bytes| ArtifactLookup::Available(bytes.to_vec()));
        check(found == expected, "producer_descriptor_part")?;
    }
    Ok(())
}

type Decoded = Result<ProducerDescriptor, ProducerDescriptorDecodeError>;

/// Decode with both decoders. The strict one must accept exactly what is written canonically.
fn both(text: &[u8]) -> Result<Decoded, SimError> {
    let decoded = ProducerDescriptor::decode_json(text);
    let strict = ProducerDescriptor::decode_canonical_json(text);
    match (&decoded, &strict) {
        (Ok(any), Ok(strict)) => {
            check(any == strict, "producer_descriptor_decoders_differ")?;
            check(any.encode_canonical_json() == text, "producer_descriptor_strict_accepted")?;
        }
        (Ok(any), Err(_)) => {
            check(any.encode_canonical_json() != text, "producer_descriptor_strict_refused")?;
        }
        (Err(_), Ok(_)) => return Err(fail("producer_descriptor_only_strict_accepted")),
        (Err(_), Err(_)) => {}
    }
    Ok(decoded)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Accepted,
    Unsupported,
    Invalid,
}

const fn class(decoded: &Decoded) -> Class {
    match decoded {
        Ok(_) => Class::Accepted,
        Err(ProducerDescriptorDecodeError::UnsupportedFormatVersion(_)) => Class::Unsupported,
        Err(ProducerDescriptorDecodeError::InvalidPayload(_)) => Class::Invalid,
    }
}

/// High-future and syntactically invalid format versions, paired with their expected class.
const EXTRA_VERSIONS: [(&str, Class); 14] = [
    ("256", Class::Unsupported),
    ("258", Class::Unsupported),
    ("18446744073709551615", Class::Unsupported),
    ("18446744073709551616", Class::Invalid),
    ("-1", Class::Invalid),
    ("02", Class::Invalid),
    ("2.0", Class::Invalid),
    ("2e0", Class::Invalid),
    ("\"2\"", Class::Invalid),
    ("null", Class::Invalid),
    ("true", Class::Invalid),
    ("[2]", Class::Invalid),
    ("{}", Class::Invalid),
    ("", Class::Invalid),
];

fn version_choices(current: u8) -> Vec<(String, Class)> {
    let mut out: Vec<(String, Class)> =
        (0..=current).map(|v| (v.to_string(), Class::Accepted)).collect();
    out.push(((u16::from(current) + 1).to_string(), Class::Unsupported));
    out.extend(EXTRA_VERSIONS.iter().map(|&(raw, cls)| (raw.to_owned(), cls)));
    out
}

/// The value of one field as written, and what it says if it is a good one.
fn value(rng: &mut SimRng, key: &str) -> Result<(String, Option<String>), SimError> {
    let is_good = !rng.chance_percent(6);
    // White space around a name is not part of it.
    let space = if rng.chance_percent(5) { pick(rng, &[" ", "\\n", "\\t "]) } else { "" };
    let quoted = |text: &str| format!("\"{text}\"");
    let padded = |text: &str| format!("\"{space}{text}{space}\"");
    if is_good {
        return Ok(match key {
            "provider" => {
                let name = token(rng, PROVIDER_CHARS, 64);
                (padded(&name), Some(name))
            }
            "model" => {
                let name = token(rng, MODEL_CHARS, 128);
                (padded(&name), Some(name))
            }
            "pattern" => {
                let (id, version) =
                    (token(rng, PATTERN_CHARS, 64), pick(rng, &["1", "300", "65535"]));
                let raw = format!("{{\"id\":\"{id}\",\"version\":{version}}}");
                (raw, Some(format!("{id}@{version}")))
            }
            _ => {
                let form = pick(rng, &FORMS);
                let digest = digest(form, &bytes(rng, 8))?.as_str().to_owned();
                (quoted(&digest), Some(digest))
            }
        });
    }
    let raw = match key {
        "provider" => pick(
            rng,
            &[
                "\"AGY\"",
                "\"\"",
                "\" \"",
                "\"a b\"",
                "\"a.b\"",
                "\"a\\nb\"",
                "\"\u{e9}\"",
                "1",
                "null",
            ],
        )
        .to_owned(),
        "model" => match rng.next_usize_below(4) {
            0 => quoted(&"m".repeat(129)),
            _ => pick(rng, &["\"a b\"", "\"\"", "\"\u{e9}\"", "7", "[]"]).to_owned(),
        },
        "pattern" => pick(
            rng,
            &[
                "{\"id\":\"p\",\"version\":0}",
                "{\"id\":\"p\",\"version\":65536}",
                "{\"id\":\"P\",\"version\":1}",
                "{\"id\":\"\",\"version\":1}",
                "{\"id\":\"p\"}",
                "{\"version\":1}",
                "{\"id\":\"p\",\"version\":1,\"more\":2}",
                "{\"id\":\"p\",\"id\":\"p\",\"version\":1}",
                "\"p@1\"",
            ],
        )
        .to_owned(),
        _ => {
            let hex = "0123456789abcdef".repeat(4);
            let bad = [
                quoted(&hex[..31]),
                quoted(&hex[..33]),
                quoted(&hex),
                quoted(&hex[..32].to_uppercase()),
                quoted(&format!("sha256:{}", &hex[..63])),
                quoted(&format!("md5:{}", &hex[..32])),
                quoted(&format!("fnv1a128_{}", &hex[..32])),
                "7".to_owned(),
            ];
            bad[rng.next_usize_below(bad.len())].clone()
        }
    };
    Ok((raw, None))
}

/// What a descriptor says: the name of each field that it has, with its value.
type Said = BTreeMap<&'static str, String>;

fn said(descriptor: &ProducerDescriptor) -> Said {
    let pattern = |pattern: &ProducerPatternRef| {
        format!("{}@{}", pattern.id().as_str(), pattern.version().as_inner())
    };
    let fields = [
        ("format_version", Some(descriptor.format_version().as_u8().to_string())),
        ("provider", Some(descriptor.provider().as_str().to_owned())),
        ("model", descriptor.model().map(|model| model.as_str().to_owned())),
        ("instruction_digest", descriptor.instruction_digest().map(|id| id.as_str().to_owned())),
        ("prompt_digest", descriptor.prompt_digest().map(|id| id.as_str().to_owned())),
        ("pattern", descriptor.pattern().map(pattern)),
    ];
    fields.into_iter().filter_map(|(key, value)| value.map(|value| (key, value))).collect()
}

/// A document, how it must be answered, and what it says if it is accepted.
struct Document {
    text: String,
    expected: Class,
    said: Said,
}

/// A document that is put together field by field.
fn document(rng: &mut SimRng) -> Result<Document, SimError> {
    let (mut fields, mut good, mut said) = (Vec::new(), true, Said::new());
    for key in ["provider", "model", "instruction_digest", "prompt_digest", "pattern"] {
        let is_needed = key == "provider";
        if rng.chance_percent(if is_needed { 97 } else { 50 }) {
            let (raw, meaning) = value(rng, key)?;
            fields.push((key, raw));
            good &= meaning.is_some();
            if let Some(meaning) = meaning {
                let _new = said.insert(key, meaning);
            }
        } else if is_needed {
            good = false;
        } else if rng.chance_percent(10) {
            // An absent value can be written out.
            fields.push((key, "null".to_owned()));
        }
    }
    if rng.chance_percent(5) {
        fields.push(("more", "1".to_owned()));
        good = false;
    }
    if !fields.is_empty() && rng.chance_percent(5) {
        fields.push(fields[rng.next_usize_below(fields.len())].clone());
        good = false;
    }
    let labeled = ["instruction_digest", "prompt_digest"]
        .iter()
        .any(|key| said.get(key).is_some_and(|id| id.contains(':')));
    let current = FormatVersion::CURRENT.as_u8();
    let versions = version_choices(current);
    let version = if rng.chance_percent(40) {
        (current.to_string(), Class::Accepted)
    } else {
        versions[rng.next_usize_below(versions.len())].clone()
    };
    let is_written = rng.chance_percent(85);
    let (raw, mut expected) = if is_written { version } else { ("0".to_owned(), Class::Accepted) };
    if expected == Class::Accepted && (!good || labeled && !raw.parse::<u8>().is_ok_and(|v| v >= 2))
    {
        expected = Class::Invalid;
    }
    let _new = said.insert("format_version", raw.clone());
    if is_written {
        fields.insert(0, ("format_version", raw));
        if rng.chance_percent(5) {
            let dup_choices = [0u16, 2u16, u16::from(current), u16::from(current) + 1];
            fields.push(("format_version", pick(rng, &dup_choices).to_string()));
            expected = Class::Invalid;
        }
    }
    if rng.chance_percent(30) {
        rng.shuffle(&mut fields);
    }
    let spaces = rng.chance_percent(20);
    let written = fields.iter().map(|(key, raw)| {
        // A letter can be written as its number, in a key and in a value.
        let key =
            if rng.chance_percent(3) { key.replacen('o', "\\u006f", 1) } else { (*key).to_owned() };
        if spaces { format!("\n\t\"{key}\" : {raw} ") } else { format!("\"{key}\":{raw}") }
    });
    let body = written.collect::<Vec<_>>().join(",");
    let whole = format!("{{{body}}}");
    let (text, expected) = match rng.next_usize_below(40) {
        0 => (body, Class::Invalid),
        1 => (format!("[{whole}]"), Class::Invalid),
        2 => (format!("{whole} x"), Class::Invalid),
        3 => (format!("{whole}{whole}"), Class::Invalid),
        4 => (format!("\u{feff}{whole}"), Class::Invalid),
        5 => {
            let end = whole.floor_char_boundary(rng.next_usize_below(whole.len()));
            (whole[..end].to_owned(), Class::Invalid)
        }
        6 => (format!(" {whole}\r\n"), expected),
        _ => (whole, expected),
    };
    Ok(Document { text, expected, said })
}

/// The store gives the same answer for `text` as the decoder.
fn check_loaded(
    store: &mut FileArtifactStore,
    text: &[u8],
    decoded: &Decoded,
) -> Result<(), SimError> {
    let id = store.put(text).map_err(made)?;
    let found = ProducerDescriptor::load_from(store, &id);
    let same = match (&found, decoded) {
        (ProducerDescriptorLookup::Available(found), Ok(decoded)) => found == decoded,
        (
            ProducerDescriptorLookup::UnsupportedFormatVersion(found),
            Err(ProducerDescriptorDecodeError::UnsupportedFormatVersion(error)),
        ) => found == error,
        (
            ProducerDescriptorLookup::InvalidPayload(found),
            Err(ProducerDescriptorDecodeError::InvalidPayload(error)),
        ) => found == error,
        _ => false,
    };
    check(same, "producer_descriptor_document_load")?;
    let is_available = found.status() == ArtifactStatus::Available;
    check(is_available == decoded.is_ok(), "producer_descriptor_document_status")
}

fn check_document(
    store: &mut FileArtifactStore,
    rng: &mut SimRng,
    report: &mut ProducerDescriptorReport,
) -> Result<(), SimError> {
    let Document { text, expected, said: meant } = document(rng)?;
    let decoded = both(text.as_bytes())?;
    check(class(&decoded) == expected, "producer_descriptor_document_class")?;
    match &decoded {
        Ok(descriptor) => {
            report.accepted += 1;
            check(said(descriptor) == meant, "producer_descriptor_misread")?;
            report.canonical += usize::from(descriptor.encode_canonical_json() == text.as_bytes());
            let again = both(&descriptor.encode_canonical_json())?;
            check(again == decoded, "producer_descriptor_encoded_again")?;
        }
        Err(ProducerDescriptorDecodeError::UnsupportedFormatVersion(_)) => report.unsupported += 1,
        Err(ProducerDescriptorDecodeError::InvalidPayload(_)) => report.invalid += 1,
    }
    check_loaded(store, text.as_bytes(), &decoded)
}

/// A canonical document with some bytes changed. Only the decoders can say what it is now.
fn check_changed(
    store: &mut FileArtifactStore,
    rng: &mut SimRng,
    report: &mut ProducerDescriptorReport,
) -> Result<(), SimError> {
    let form = pick(rng, &FORMS);
    let recorded = recorded(rng)?;
    let descriptor = match form {
        None => recorded.to_descriptor(),
        Some(algorithm) => recorded.to_descriptor_with_algorithm(algorithm),
    }
    .map_err(made)?;
    let original = descriptor.encode_canonical_json();
    let mut text = original.clone();
    for _ in 0..=rng.next_usize_below(2) {
        let at = rng.next_usize_below(text.len());
        let new = pick(rng, b"0129az\"\\{}:,_- \n\0\xff");
        match rng.next_usize_below(4) {
            0 => text[at] = new,
            1 => text.insert(at, new),
            2 => drop(text.remove(at)),
            _ => {
                let end = text.len().min(at + 1 + rng.next_usize_below(20));
                let part = text[at..end].to_vec();
                drop(text.splice(at..at, part));
            }
        }
    }
    let decoded = both(&text)?;
    report.changed_accepted += usize::from(decoded.is_ok() && text != original);
    check_loaded(store, &text, &decoded)
}

fn run(seed: u64) -> Result<ProducerDescriptorReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x9e0d_0ce7_de5c_0001);
    let root = Scratch::new()?;
    let mut store = FileArtifactStore::open(root.0.join("artifacts")).map_err(made)?;
    let mut report = ProducerDescriptorReport::default();
    for _ in 0..RECORDED {
        let recorded = recorded(&mut rng)?;
        check_versions(&recorded, pick(&mut rng, &FORMS), &mut report)?;
        check_stored(&mut store, &recorded)?;
    }
    for _ in 0..DOCUMENTS {
        check_document(&mut store, &mut rng, &mut report)?;
    }
    for _ in 0..CHANGED {
        check_changed(&mut store, &mut rng, &mut report)?;
    }
    Ok(report)
}

/// Run one seeded set of descriptors. No power is lost here, so the store does not have to wait
/// for the disk.
pub(crate) fn run_producer_descriptor_chaos(
    seed: u64,
) -> Result<ProducerDescriptorReport, SimError> {
    with_sync(Rc::new(|_: &File| Ok(())), || run(seed))
}

/// Bound to `spec/features/sim.feature` (`@SIM-35`).
#[test]
fn producer_descriptors_are_decoded_exactly_or_refused() {
    let mut total = ProducerDescriptorReport::default();
    for seed in 1u64..=12 {
        let report = run_producer_descriptor_chaos(seed);
        assert!(report.is_ok(), "producer descriptor seed {seed}: {report:?}");
        let report = report.unwrap_or_default();
        total.accepted += report.accepted;
        total.unsupported += report.unsupported;
        total.invalid += report.invalid;
        total.canonical += report.canonical;
        total.changed_accepted += report.changed_accepted;
        total.labels_refused += report.labels_refused;
    }
    let least = [
        total.accepted,
        total.unsupported,
        total.invalid,
        total.canonical,
        total.changed_accepted,
        total.labels_refused,
    ];
    assert!(least.iter().all(|count| *count > 0), "{total:?}");
}
