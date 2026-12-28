//! The manifest of a review pack, which tells `sym review` its rules, files and detectors.
//!
//! Each seed makes a manifest, and writes it as YAML in forms of its own choice: block and flow
//! lists and mappings, plain and quoted texts, fields in any order, and comments. The texts have
//! the characters that matter to YAML. Then one thing in the manifest is made wrong.
//!
//! Oracles:
//! - each field of the manifest is read as it was written, in order;
//! - a manifest with one wrong thing is refused, with the kind of error and the field of that thing.

use core::fmt::Write as _;
use std::collections::BTreeMap;

use symbiote_babl::{RuleId, SignalSummary, WorkStratum};
use symbiote_babl_runner::review::{
    CrossReviewProfile, CrossReviewReviewer, DetectorTier, ExitSemantics, HardConstraint,
    MAX_AUTHORITY_ORDER_ENTRIES, MAX_PACK_DETECTORS, MAX_PACK_HARD_CONSTRAINTS,
    MAX_PACK_MANIFEST_BYTES, MAX_PACK_REVIEWERS, MAX_PACK_RUBRIC_FILES, PackDetector, PackId,
    PackManifest, PackSchemaVersion, PackValidationError, PackVersion, ReviewIsolation, ReviewMode,
    RubricFileRef, StratumRubric, parse_pack_manifest,
};
use symbiote_sim::{OracleError, SimError, SimRng};

/// Rules and labels have only printable ASCII characters.
const PARTS: [&str; 27] = [
    "a", "word", " ", ": ", ":", " #", "#", "- ", "'", "''", "\"", "\\", "\\n", "|", ">", "[", "]",
    "{", "}", ", ", "&", "*", "!", "%", "`", "null", "12",
];
const STRATA: [WorkStratum; 4] =
    [WorkStratum::L1, WorkStratum::L2, WorkStratum::L3, WorkStratum::L4];
const FILES: [&str; 8] = [
    "a.md",
    "./a.md",
    "docs/b c.md",
    "docs/é.md",
    "a.md#part",
    "docs/x.md#1-a-b",
    "..a/b..md",
    "a.md#b#c",
];

/// The fields that must be there, by the part of the manifest that has them.
const REQUIRED: [(&str, &str); 24] = [
    ("", "schema_version"),
    ("", "pack_id"),
    ("", "version"),
    ("", "authority_order"),
    ("", "hard_constraints"),
    ("", "stratified_rubrics"),
    ("", "detectors"),
    ("", "cross_review"),
    ("hard_constraints", "id"),
    ("hard_constraints", "rule"),
    ("hard_constraints", "detector"),
    ("stratified_rubrics", "label"),
    ("stratified_rubrics", "files"),
    ("detectors", "id"),
    ("detectors", "stratum"),
    ("detectors", "tier"),
    ("detectors", "command"),
    ("detectors", "exit_semantics"),
    ("cross_review", "mode"),
    ("cross_review", "isolation"),
    ("cross_review", "disallowed_actions"),
    ("cross_review.reviewers", "id"),
    ("cross_review.reviewers", "target_strata"),
    ("cross_review.reviewers", "focus"),
];
const BAD_TEXTS: [(&str, &str, &str); 15] = [
    ("", "pack_id", "Pack"),
    ("", "pack_id", "1pack"),
    ("", "version", "latest"),
    ("", "version", "-1"),
    ("hard_constraints", "id", "a b"),
    ("hard_constraints", "rule", "a\u{1b}b"),
    ("hard_constraints", "detector", ""),
    ("stratified_rubrics", "label", " "),
    ("detectors", "stratum", "L5"),
    ("detectors", "tier", "slow"),
    ("detectors", "command", "a\nb"),
    ("detectors", "exit_semantics", "fail-open"),
    ("cross_review", "mode", "read-write"),
    ("cross_review", "isolation", "none"),
    ("cross_review.reviewers", "triage_route", ""),
];

/// How often each case was reached in a seed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct ReviewPackReport {
    flows: usize,
    quoted: usize,
    detectors: usize,
    refused: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn made<T, E>(result: Result<T, E>) -> Result<T, SimError> {
    result.map_err(|_err| fail("review_pack_setup"))
}

fn pick<T: Copy>(rng: &mut SimRng, from: &[T]) -> T {
    from[rng.next_usize_below(from.len())]
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    Text(String),
    /// Written as it is.
    Raw(&'static str),
    List(Vec<Self>),
    Map(Map),
}

type Map = Vec<(String, Node)>;

/// The error that a wrong manifest must give.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Wrong {
    Yaml,
    Missing(String),
    Invalid(String),
    Twice(&'static str),
    Path,
    Other,
}

fn wrong_of(err: &PackValidationError) -> Wrong {
    match err {
        PackValidationError::InvalidYaml(_) => Wrong::Yaml,
        PackValidationError::MissingField(field) => Wrong::Missing((*field).to_owned()),
        PackValidationError::InvalidField { field, .. } => Wrong::Invalid((*field).to_owned()),
        PackValidationError::DuplicateId { kind, .. } => Wrong::Twice(kind),
        PackValidationError::RubricPathEscape { .. } => Wrong::Path,
        PackValidationError::MissingRubricFile { .. } => Wrong::Other,
    }
}

fn text(value: &str) -> Node {
    Node::Text(value.to_owned())
}

fn texts(values: &[&str]) -> Node {
    Node::List(values.iter().map(|value| text(value)).collect())
}

fn map(fields: Vec<(&str, Node)>) -> Map {
    fields.into_iter().map(|(key, value)| (key.to_owned(), value)).collect()
}

fn set(map: &mut Map, key: &str, value: Node) {
    map.retain(|field| field.0 != key);
    map.push((key.to_owned(), value));
}

fn line(rng: &mut SimRng) -> String {
    loop {
        let parts = 1 + rng.next_usize_below(6);
        let out: String = (0..parts).map(|_| pick(rng, &PARTS)).collect();
        let out = out.trim_ascii();
        if !out.is_empty() {
            return out.to_owned();
        }
    }
}

fn name(rng: &mut SimRng, at: usize) -> String {
    let base = pick(rng, &["rule", "No-x", "a.b/c", "true", "x:y", "7"]);
    format!("{base}{}{at}", pick(rng, &["-", "_", "."]))
}

/// A count from `least`, and at times the limit.
fn count(rng: &mut SimRng, least: usize, limit: usize) -> usize {
    if rng.chance_percent(2) { limit } else { least + rng.next_usize_below(3) }
}

struct Writer<'a> {
    out: String,
    rng: &'a mut SimRng,
    report: &'a mut ReviewPackReport,
}

impl Writer<'_> {
    fn end_line(&mut self) {
        if self.rng.chance_percent(10) {
            self.out.push_str("  # end: \"of' line");
        }
        self.out.push('\n');
    }

    fn indent(&mut self, depth: usize) {
        while self.rng.chance_percent(5) {
            self.out.push_str("# note: [\n");
        }
        let _ = write!(self.out, "{:depth$}", "");
    }

    fn scalar(&mut self, value: &str) {
        let is_word = !matches!(value, "true" | "false" | "null")
            && value.starts_with(|ch: char| ch.is_ascii_alphabetic())
            && value.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '/'));
        let is_printable = !value.contains(char::is_control);
        if is_word && self.rng.chance_percent(60) {
            self.out.push_str(value);
        } else if is_printable && self.rng.chance_percent(50) {
            self.report.quoted += 1;
            let _ = write!(self.out, "'{}'", value.replace('\'', "''"));
        } else {
            self.report.quoted += 1;
            self.out.push('"');
            for ch in value.chars() {
                if ch.is_control() || (ch.is_alphabetic() && self.rng.chance_percent(5)) {
                    let _ = write!(self.out, "\\U{:08X}", u32::from(ch));
                } else {
                    if matches!(ch, '"' | '\\') {
                        self.out.push('\\');
                    }
                    self.out.push(ch);
                }
            }
            self.out.push('"');
        }
    }

    fn flow(&mut self, node: &Node) {
        match node {
            Node::Text(value) => self.scalar(value),
            Node::Raw(raw) => self.out.push_str(raw),
            Node::List(items) => {
                self.out.push('[');
                for (at, item) in items.iter().enumerate() {
                    if at > 0 {
                        self.out.push_str(", ");
                    }
                    self.flow(item);
                }
                self.out.push(']');
            }
            Node::Map(fields) => {
                self.out.push('{');
                for (at, (key, value)) in fields.iter().enumerate() {
                    if at > 0 {
                        self.out.push_str(", ");
                    }
                    let _ = write!(self.out, "{key}: ");
                    self.flow(value);
                }
                self.out.push('}');
            }
        }
    }

    /// Writes `node` after `key:` or `-` on a line with `depth`.
    fn value(&mut self, node: &Node, depth: usize) {
        let is_block = match node {
            Node::Text(_) | Node::Raw(_) => false,
            Node::List(items) => !items.is_empty() && self.rng.chance_percent(70),
            Node::Map(fields) => !fields.is_empty() && self.rng.chance_percent(80),
        };
        if !is_block {
            self.report.flows += usize::from(matches!(node, Node::List(_) | Node::Map(_)));
            self.out.push(' ');
            self.flow(node);
            self.end_line();
            return;
        }
        self.end_line();
        let deeper = depth + 1 + self.rng.next_usize_below(4);
        match node {
            Node::Text(_) | Node::Raw(_) => {}
            Node::List(items) => {
                for item in items {
                    self.indent(deeper);
                    self.out.push('-');
                    if let Node::Map(fields) = item
                        && !fields.is_empty()
                        && self.rng.chance_percent(80)
                    {
                        self.out.push(' ');
                        self.fields(fields, deeper + 2, true);
                    } else {
                        self.value(item, deeper);
                    }
                }
            }
            Node::Map(fields) => self.fields(fields, deeper, false),
        }
    }

    fn fields(&mut self, fields: &Map, depth: usize, is_on_line: bool) {
        for (at, (key, value)) in fields.iter().enumerate() {
            if at > 0 || !is_on_line {
                self.indent(depth);
            }
            let quote = pick(self.rng, &["", "", "", "'", "\""]);
            let _ = write!(self.out, "{quote}{key}{quote}:");
            self.value(value, depth);
        }
    }
}

fn write(rng: &mut SimRng, report: &mut ReviewPackReport, root: &Map) -> String {
    let mut writer = Writer { out: String::new(), rng, report };
    if writer.rng.chance_percent(20) {
        writer.out.push_str("---\n");
    }
    writer.fields(root, 0, false);
    writer.out
}

fn rubrics(rng: &mut SimRng) -> Result<(BTreeMap<WorkStratum, StratumRubric>, Node), SimError> {
    let mut strata = STRATA;
    rng.shuffle(&mut strata);
    let mut read = BTreeMap::new();
    let mut written = Vec::new();
    for stratum in &strata[..=rng.next_usize_below(STRATA.len())] {
        let label = line(rng);
        let files: Vec<&str> =
            (0..count(rng, 1, MAX_PACK_RUBRIC_FILES)).map(|_| pick(rng, &FILES)).collect();
        let refs = files.iter().map(|file| {
            let (path, part) =
                file.split_once('#').map_or((*file, None), |(path, part)| (path, Some(part)));
            RubricFileRef { rel_path: path.to_owned(), fragment: part.map(str::to_owned) }
        });
        let rubric = StratumRubric {
            stratum: *stratum,
            label: made(SignalSummary::try_new(label.clone()))?,
            files: refs.collect(),
        };
        drop(read.insert(*stratum, rubric));
        let fields = map(vec![("label", text(&label)), ("files", texts(&files))]);
        written.push((stratum.as_str().to_owned(), Node::Map(fields)));
    }
    Ok((read, Node::Map(written)))
}

fn detectors(rng: &mut SimRng) -> Result<(Vec<PackDetector>, Node), SimError> {
    let tiers = [
        (DetectorTier::Fast, "fast"),
        (DetectorTier::PublishableCommit, "publishable-commit"),
        (DetectorTier::Pr, "pr"),
        (DetectorTier::DeepOptIn, "deep-opt-in"),
    ];
    let exits = [
        (ExitSemantics::FailClosed, "fail-closed"),
        (ExitSemantics::AdvisoryOrStrict, "advisory-or-strict"),
    ];
    let mut read = Vec::new();
    let mut written = Vec::new();
    for at in 0..count(rng, 1, MAX_PACK_DETECTORS) {
        let (id, command) = (name(rng, at), line(rng));
        let stratum = pick(rng, &STRATA);
        let (tier, tier_text) = pick(rng, &tiers);
        let (exit_semantics, exit_text) = pick(rng, &exits);
        let autofix = rng.chance_percent(40).then(|| line(rng));
        let mut fields = map(vec![
            ("id", text(&id)),
            ("stratum", text(stratum.as_str())),
            ("tier", text(tier_text)),
            ("command", text(&command)),
            ("exit_semantics", text(exit_text)),
        ]);
        if let Some(autofix) = &autofix {
            set(&mut fields, "autofix_command", text(autofix));
        }
        rng.shuffle(&mut fields);
        read.push(PackDetector {
            id: made(RuleId::try_new(id))?,
            stratum,
            tier,
            command: made(SignalSummary::try_new(command))?,
            autofix_command: made(autofix.map(SignalSummary::try_new).transpose())?,
            exit_semantics,
        });
        written.push(Node::Map(fields));
    }
    Ok((read, Node::List(written)))
}

fn cross_review(rng: &mut SimRng) -> Result<(CrossReviewProfile, Node), SimError> {
    let mut actions = vec!["edit-files", "push", "run"];
    rng.shuffle(&mut actions);
    if rng.chance_percent(50) {
        actions.retain(|action| *action != "run");
    }
    let mut reviewers = Vec::new();
    let mut written = Vec::new();
    for at in 0..count(rng, 1, MAX_PACK_REVIEWERS) {
        let id = name(rng, at);
        let target_strata: Vec<_> =
            (0..=rng.next_usize_below(3)).map(|_| pick(rng, &STRATA)).collect();
        let focus: Vec<_> = (0..rng.next_usize_below(3)).map(|at| name(rng, at)).collect();
        let route = rng.chance_percent(50).then(|| line(rng));
        let strata: Vec<_> = target_strata.iter().map(|stratum| stratum.as_str()).collect();
        let mut fields = map(vec![
            ("id", text(&id)),
            ("target_strata", texts(&strata)),
            ("focus", Node::List(focus.iter().map(|name| text(name)).collect())),
        ]);
        if let Some(route) = &route {
            set(&mut fields, "triage_route", text(route));
        }
        rng.shuffle(&mut fields);
        let focus: Result<Vec<_>, _> = focus.into_iter().map(RuleId::try_new).collect();
        reviewers.push(CrossReviewReviewer {
            id: made(RuleId::try_new(id))?,
            target_strata,
            focus: made(focus)?,
            triage_route: made(route.map(SignalSummary::try_new).transpose())?,
        });
        written.push(Node::Map(fields));
    }
    let mut fields = map(vec![
        ("mode", text("read-only")),
        ("isolation", text("revision-pinned-range")),
        ("disallowed_actions", texts(&actions)),
        ("reviewers", Node::List(written)),
    ]);
    rng.shuffle(&mut fields);
    let actions: Result<Vec<_>, _> =
        actions.iter().map(|action| RuleId::try_new((*action).to_owned())).collect();
    let profile = CrossReviewProfile {
        mode: ReviewMode::ReadOnly,
        isolation: ReviewIsolation::RevisionPinnedRange,
        disallowed_actions: made(actions)?,
        reviewers,
    };
    Ok((profile, Node::Map(fields)))
}

/// A manifest, and the fields that say the same.
fn manifest(rng: &mut SimRng) -> Result<(PackManifest, Map), SimError> {
    let pack_id = pick(rng, &["a", "pack", "my_pack-2"]);
    let version = pick(rng, &["1", "1.0", "2026-12-v4", "v1_2"]);
    let order: Vec<_> =
        (0..count(rng, 1, MAX_AUTHORITY_ORDER_ENTRIES)).map(|at| name(rng, at)).collect();
    let mut hard_constraints = Vec::new();
    let mut constraints = Vec::new();
    for at in 0..count(rng, 1, MAX_PACK_HARD_CONSTRAINTS) {
        let (id, rule, detector) = (name(rng, at), line(rng), name(rng, 0));
        let mut fields =
            map(vec![("id", text(&id)), ("rule", text(&rule)), ("detector", text(&detector))]);
        rng.shuffle(&mut fields);
        constraints.push(Node::Map(fields));
        hard_constraints.push(HardConstraint {
            id: made(RuleId::try_new(id))?,
            rule: made(SignalSummary::try_new(rule))?,
            detector: made(RuleId::try_new(detector))?,
        });
    }
    let (stratified_rubrics, rubrics) = rubrics(rng)?;
    let (detectors, written_detectors) = detectors(rng)?;
    let (cross_review, review) = cross_review(rng)?;
    let mut root = map(vec![
        ("schema_version", Node::Raw("1")),
        ("pack_id", text(pack_id)),
        ("version", text(version)),
        ("authority_order", Node::List(order.iter().map(|name| text(name)).collect())),
        ("hard_constraints", Node::List(constraints)),
        ("stratified_rubrics", rubrics),
        ("detectors", written_detectors),
        ("cross_review", review),
    ]);
    if rng.chance_percent(30) {
        root.push(("principles".to_owned(), Node::Map(map(vec![("file", text("a: b"))]))));
    }
    if rng.chance_percent(30) {
        root.push(("exploration_amplifiers".to_owned(), texts(&["x"])));
    }
    rng.shuffle(&mut root);
    let order: Result<Vec<_>, _> = order.into_iter().map(RuleId::try_new).collect();
    let manifest = PackManifest {
        schema_version: PackSchemaVersion::V1,
        pack_id: made(PackId::try_new(pack_id.to_owned()))?,
        pack_version: made(PackVersion::try_new(version.to_owned()))?,
        authority_order: made(order)?,
        hard_constraints,
        stratified_rubrics,
        detectors,
        cross_review,
    };
    Ok((manifest, root))
}

fn child<'a>(map: &'a mut Map, key: &str) -> Result<&'a mut Node, SimError> {
    let found = map.iter_mut().find(|field| field.0 == key);
    found.map(|field| &mut field.1).ok_or_else(|| fail("review_pack_setup"))
}

fn list<'a>(map: &'a mut Map, key: &str) -> Result<&'a mut Vec<Node>, SimError> {
    match child(map, key)? {
        Node::List(items) => Ok(items),
        Node::Text(_) | Node::Raw(_) | Node::Map(_) => Err(fail("review_pack_setup")),
    }
}

/// The fields of a part of the manifest, or of one entry in it.
fn part<'a>(rng: &mut SimRng, root: &'a mut Map, path: &str) -> Result<&'a mut Map, SimError> {
    let mut at = root;
    for key in path.split('.').filter(|key| !key.is_empty()) {
        let mut node = child(at, key)?;
        if let Node::List(items) = node {
            let index = rng.next_usize_below(items.len());
            node = &mut items[index];
        }
        let Node::Map(fields) = node else {
            return Err(fail("review_pack_setup"));
        };
        at = fields;
        if key == "stratified_rubrics" {
            let index = rng.next_usize_below(at.len());
            let Node::Map(fields) = &mut at[index].1 else {
                return Err(fail("review_pack_setup"));
            };
            at = fields;
        }
    }
    Ok(at)
}

fn path_of(part: &str, key: &str) -> String {
    if part.is_empty() { key.to_owned() } else { format!("{part}.{key}") }
}

/// Makes a list or an entry in it wrong.
fn spoil_list(rng: &mut SimRng, root: &mut Map) -> Result<Wrong, SimError> {
    let lists = [
        ("", "authority_order", MAX_AUTHORITY_ORDER_ENTRIES, "authority_order"),
        ("", "hard_constraints", MAX_PACK_HARD_CONSTRAINTS, "hard_constraint"),
        ("", "detectors", MAX_PACK_DETECTORS, "detector"),
        ("cross_review", "reviewers", MAX_PACK_REVIEWERS, "reviewer"),
        ("stratified_rubrics", "files", MAX_PACK_RUBRIC_FILES, ""),
    ];
    let (part_of, key, limit, kind) = pick(rng, &lists);
    let field = path_of(part_of, key);
    let case = rng.next_usize_below(4);
    let place = rng.next_usize_below(3);
    let items = list(part(rng, root, part_of)?, key)?;
    let first = items[0].clone();
    match case {
        // One more than the limit.
        0 => {
            items.resize(limit + 1, first);
            Ok(Wrong::Invalid(field))
        }
        1 if !matches!(kind, "detector" | "reviewer") => {
            items.clear();
            Ok(Wrong::Invalid(field))
        }
        2 if !kind.is_empty() && items.len() < limit => {
            items.push(first);
            Ok(Wrong::Twice(kind))
        }
        _ => {
            items.insert(place.min(items.len()), Node::Raw(pick(rng, &["12", "~", "[]"])));
            if items.len() > limit {
                drop(items.pop());
            }
            Ok(Wrong::Invalid(field))
        }
    }
}

/// Makes one thing in the manifest wrong, and says which error it must give.
fn spoil(rng: &mut SimRng, root: &mut Map) -> Result<Wrong, SimError> {
    match rng.next_usize_below(10) {
        0 => {
            let (of, key) = pick(rng, &REQUIRED);
            part(rng, root, of)?.retain(|field| field.0 != key);
            Ok(Wrong::Missing(path_of(of, key)))
        }
        1 => {
            let (of, key) = pick(rng, &REQUIRED);
            let raw = pick(rng, &["~", "12.5", "true"]);
            set(part(rng, root, of)?, key, Node::Raw(raw));
            Ok(Wrong::Invalid(path_of(of, key)))
        }
        2 => {
            let (of, key, bad) = pick(rng, &BAD_TEXTS);
            set(part(rng, root, of)?, key, text(bad));
            Ok(Wrong::Invalid(path_of(of, key)))
        }
        3 => {
            let raw = pick(rng, &["0", "2", "-1", "257", "'1'"]);
            set(root, "schema_version", Node::Raw(raw));
            Ok(Wrong::Invalid("schema_version".to_owned()))
        }
        4 => spoil_list(rng, root),
        5 => {
            let escapes = ["/a.md", "../a.md", "a/../../b.md", "a/..", "a\\b.md", "#part", ""];
            let no_part = ["a.md#", "a.md# "];
            let is_escape = rng.chance_percent(80);
            let bad = if is_escape { pick(rng, &escapes) } else { pick(rng, &no_part) };
            let files = list(part(rng, root, "stratified_rubrics")?, "files")?;
            let at = rng.next_usize_below(files.len());
            files[at] = text(bad);
            let field = "stratified_rubrics.files".to_owned();
            Ok(if is_escape { Wrong::Path } else { Wrong::Invalid(field) })
        }
        6 => {
            let (key, value, field) = match rng.next_usize_below(5) {
                0 => ("detector", text("a"), "manifest"),
                1 => ("Version", text("a"), "manifest"),
                2 => ("principles", texts(&["a"]), "principles"),
                3 => ("exploration_amplifiers", text("a"), "exploration_amplifiers"),
                _ => ("stratified_rubrics", Node::Map(Vec::new()), "stratified_rubrics"),
            };
            set(root, key, value);
            Ok(Wrong::Invalid(field.to_owned()))
        }
        7 => {
            let Node::Map(strata) = child(root, "stratified_rubrics")? else {
                return Err(fail("review_pack_setup"));
            };
            let entry = strata[0].1.clone();
            strata.push((pick(rng, &["L5", "l", "all"]).to_owned(), entry));
            Ok(Wrong::Invalid("stratified_rubrics".to_owned()))
        }
        8 => {
            let (of, key, raw) = pick(
                rng,
                &[
                    ("cross_review", "reviewers", "~"),
                    ("cross_review", "reviewers", "{}"),
                    ("cross_review.reviewers", "target_strata", "[]"),
                    ("cross_review.reviewers", "triage_route", "~"),
                    ("detectors", "autofix_command", "~"),
                ],
            );
            set(part(rng, root, of)?, key, Node::Raw(raw));
            Ok(Wrong::Invalid(path_of(of, key)))
        }
        _ => {
            let review = part(rng, root, "cross_review")?;
            let actions = list(review, "disallowed_actions")?;
            actions.retain(|action| *action != text("edit-files"));
            Ok(Wrong::Invalid("cross_review.disallowed_actions".to_owned()))
        }
    }
}

/// A file that is not one YAML mapping.
fn break_file(rng: &mut SimRng, yaml: &str) -> String {
    match rng.next_usize_below(5) {
        0 => format!("{yaml}---\na: b\n"),
        1 => format!("{yaml}pack_id: again\n"),
        2 => format!("{yaml}'open\n"),
        3 => "- a\n- b\n".to_owned(),
        _ => format!("{yaml}#{}", " ".repeat(MAX_PACK_MANIFEST_BYTES)),
    }
}

/// Reads a manifest in several forms, and with one wrong thing.
pub(crate) fn run_review_pack_chaos(seed: u64) -> Result<ReviewPackReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x9d2b_6e41_70fa_c385);
    let mut report = ReviewPackReport::default();
    let (wanted, root) = manifest(&mut rng)?;
    report.detectors += wanted.detectors.len();
    for _ in 0..2 {
        let yaml = write(&mut rng, &mut report, &root);
        let read = parse_pack_manifest(&yaml).map_err(|_err| fail("review_pack_refused"))?;
        check(read == wanted, "review_pack_changed")?;

        let broken = break_file(&mut rng, &yaml);
        let refused = parse_pack_manifest(&broken).map_err(|err| wrong_of(&err));
        check(refused == Err(Wrong::Yaml), "review_pack_broken_file")?;

        for _ in 0..3 {
            let mut spoiled = root.clone();
            let wrong = spoil(&mut rng, &mut spoiled)?;
            let yaml = write(&mut rng, &mut report, &spoiled);
            let Err(err) = parse_pack_manifest(&yaml) else {
                return Err(fail("review_pack_wrong_manifest_accepted"));
            };
            check(wrong_of(&err) == wrong, "review_pack_wrong_reason")?;
            report.refused += 1;
        }
    }
    Ok(report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-52`).
#[test]
fn each_field_of_a_pack_is_read_or_refused() {
    let mut total = ReviewPackReport::default();
    for seed in 1..=100 {
        let ran = run_review_pack_chaos(seed);
        assert!(ran.is_ok(), "review pack seed {seed}: {ran:?}");
        let ran = ran.unwrap_or_default();
        total.flows += ran.flows;
        total.quoted += ran.quoted;
        total.detectors += ran.detectors;
        total.refused += ran.refused;
    }
    assert!(total.flows > 0 && total.quoted > 0, "{total:?}");
    assert!(total.detectors > 0 && total.refused > 0, "{total:?}");
}
