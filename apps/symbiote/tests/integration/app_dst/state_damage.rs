//! `sym status`, `run-plan --resume` and `sym reconcile` over a damaged state directory.
//!
//! A session crashes at a random progress line, or ends. Then one file of its state directory is
//! damaged: it is deleted, emptied or cut, one bit flips, lines are added, lost, doubled or
//! swapped, or a format version comes from the future. The three commands must agree, and none
//! may make it worse:
//! - `sym status` changes nothing;
//! - if `sym status` fails or says corrupt, a resume is refused. If a resume is refused,
//!   `sym status` does not call the session healthy, except for `plan_bindings.json`, because
//!   only a resume can compare it with the plan;
//! - if `sym status` fails or says corrupt, `sym reconcile` is refused too;
//! - some damage must be refused whatever the commands say of it, see [`must_refuse`];
//! - a refused command changes no byte, and a refused resume starts no worker;
//! - each change of an artifact is noticed, because its name is its digest;
//! - a session that is not refused goes on to the context of its plan, after a reconcile if it
//!   asks for one. All tasks of the plan succeed;
//! - without damage, a resume is not refused.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use symbiote::{AppError, StatusDisposition};
use symbiote_sim::SimRng;

use super::resume_settings::{Session, Settings, image_of};
use super::{
    AppDstPorts, AppWorldState, PlanModel, ScratchDir, build_seeded_plan, extract_final_context,
    initial_context_item, run_reconcile_command,
};

/// The kinds of files in a state directory. All others are artifacts.
const NAMED: [&str; 4] =
    ["contexts.jsonl", "event_log.jsonl", "plan_bindings.json", "provenance.jsonl"];

/// Each path of a state directory, with its bytes if it is a file.
type Image = BTreeMap<PathBuf, Option<Vec<u8>>>;

const VERSION: &str = r#""format_version":"#;

const ARTIFACT: &str = "artifact";

/// What the commands made of one damaged state directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Verdict {
    kind: &'static str,
    damage: Damage,
    refused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Damage {
    Nothing,
    Deleted,
    Emptied,
    Cut,
    BitFlipped,
    Garbage,
    LineDoubled,
    LineLost,
    LinesSwapped,
    /// The format version of one line, or of the whole file, is one that does not exist yet.
    FutureVersion,
}

const DAMAGES: [Damage; 10] = [
    Damage::Nothing,
    Damage::Deleted,
    Damage::Emptied,
    Damage::Cut,
    Damage::BitFlipped,
    Damage::Garbage,
    Damage::LineDoubled,
    Damage::LineLost,
    Damage::LinesSwapped,
    Damage::FutureVersion,
];

impl Damage {
    /// The bytes of the file after the damage, or `None` if the file is gone.
    fn apply(self, rng: &mut SimRng, bytes: &[u8]) -> Option<Vec<u8>> {
        let mut lines: Vec<&[u8]> = bytes.split_inclusive(|byte| *byte == b'\n').collect();
        let line = rng.next_usize_below(lines.len().max(1));
        let at = rng.next_usize_below(bytes.len().max(1));
        match self {
            Self::Nothing => {}
            Self::Deleted => return None,
            Self::Emptied => lines.clear(),
            Self::Cut => return Some(bytes.get(..at).unwrap_or_default().to_vec()),
            Self::BitFlipped => {
                let mut bytes = bytes.to_vec();
                if let Some(byte) = bytes.get_mut(at) {
                    *byte ^= 1 << rng.next_usize_below(7);
                }
                return Some(bytes);
            }
            Self::Garbage => lines.push(b"garbage\n"),
            Self::LineDoubled => {
                if let Some(copy) = lines.get(line).copied() {
                    lines.insert(line, copy);
                }
            }
            Self::LineLost => {
                if line < lines.len() {
                    let _line = lines.remove(line);
                }
            }
            Self::LinesSwapped => {
                if line + 1 < lines.len() {
                    lines.swap(line, line + 1);
                }
            }
            Self::FutureVersion => {
                let text = String::from_utf8_lossy(lines.get(line).copied().unwrap_or_default());
                let mut parts = text.splitn(2, VERSION);
                if let (Some(head), Some(tail)) = (parts.next(), parts.next()) {
                    let rest = tail.trim_start_matches(|c: char| c == ' ' || c.is_ascii_digit());
                    let future = format!("{head}{VERSION}99{rest}");
                    lines[line] = future.as_bytes();
                    return Some(lines.concat());
                }
            }
        }
        Some(lines.concat())
    }
}

fn kind_of(path: &Path) -> Option<&'static str> {
    let is_artifact = path.parent().is_some_and(|dir| dir.ends_with("artifacts"));
    if is_artifact {
        return Some(ARTIFACT);
    }
    NAMED.into_iter().find(|name| path.ends_with(name))
}

/// Damage one file. Each kind of file is as likely as the others.
fn damage_one_file(rng: &mut SimRng, state_dir: &Path) -> Result<(&'static str, Damage), String> {
    let files: Vec<(&str, PathBuf, Vec<u8>)> = image_of(state_dir)?
        .into_iter()
        .filter_map(|(path, bytes)| Some((kind_of(&path)?, path, bytes?)))
        .collect();
    let mut kinds: Vec<&'static str> = NAMED.into_iter().chain([ARTIFACT]).collect();
    kinds.retain(|kind| files.iter().any(|(of, _, _)| of == kind));
    let kind = kinds[rng.next_usize_below(kinds.len())];
    let count = files.iter().filter(|(of, _, _)| *of == kind).count();
    let (_, path, bytes) = files
        .iter()
        .filter(|(of, _, _)| *of == kind)
        .nth(rng.next_usize_below(count))
        .ok_or("no file to damage")?;
    let damage = DAMAGES[rng.next_usize_below(DAMAGES.len())];
    let after = damage.apply(rng, bytes);
    if after.as_ref() == Some(bytes) {
        return Ok((kind, Damage::Nothing));
    }
    match after {
        Some(after) => fs::write(path, after).map_err(|e| format!("damage: {e}"))?,
        None => fs::remove_file(path).map_err(|e| format!("damage: {e}"))?,
    }
    Ok((kind, damage))
}

fn image_file_bytes<'a>(image: &'a Image, name: &str) -> Option<&'a [u8]> {
    image.iter().find(|(path, _)| path.ends_with(name)).and_then(|(_, bytes)| bytes.as_deref())
}

/// Whether the damaged bytes of `name` are a non-empty prefix of the original bytes (a crash can
/// lose trailing lines at the end of an append-only log, never an earlier line).
fn is_nonempty_prefix(whole: &Image, damaged: &Image, name: &str) -> bool {
    match (image_file_bytes(whole, name), image_file_bytes(damaged, name)) {
        (Some(old), Some(new)) => !new.is_empty() && old.starts_with(new),
        _ => false,
    }
}

/// Damage that no command may accept, whatever the file held.
///
/// Without its provenance log a session only says less. A log that was cut, or that lost lines at
/// its end, is what a crash can leave; losing a non-final line or swapping lines in a chained V3
/// log (`event_log.jsonl` or `contexts.jsonl`) must always be refused.
fn must_refuse(kind: &str, damage: Damage, whole: &Image, damaged: &Image) -> bool {
    match damage {
        Damage::Garbage | Damage::FutureVersion => true,
        Damage::Deleted | Damage::Emptied | Damage::LineDoubled => kind != "provenance.jsonl",
        Damage::LinesSwapped => matches!(kind, "event_log.jsonl" | "contexts.jsonl"),
        Damage::LineLost => {
            matches!(kind, "event_log.jsonl" | "contexts.jsonl")
                && !is_nonempty_prefix(whole, damaged, kind)
        }
        Damage::Nothing | Damage::Cut | Damage::BitFlipped => false,
    }
}

/// The text around the first changed byte, before and after the damage.
///
/// The files hold the path of the plan, and digests of it. The path differs in each process, so
/// that the seed alone does not tell what was damaged.
fn first_change(whole: &Image, damaged: &Image) -> String {
    let empty = Vec::new();
    for (path, old) in whole {
        let old = old.as_ref().unwrap_or(&empty);
        let new = damaged.get(path).and_then(Option::as_ref).unwrap_or(&empty);
        if old != new {
            let same = old.iter().zip(new).take_while(|(old, new)| old == new).count();
            let around = |bytes: &[u8]| {
                let part = bytes.iter().skip(same.saturating_sub(30)).take(60).copied();
                String::from_utf8_lossy(&part.collect::<Vec<u8>>()).into_owned()
            };
            return format!("at byte {same}: {:?} to {:?}", around(old), around(new));
        }
    }
    "nowhere".to_owned()
}

/// Whether the event log does not name an artifact any more that it named before.
fn forgets_artifact(whole: &Image, damaged: &Image) -> bool {
    let log = |image: &Image| {
        let file = image.iter().find(|(path, _)| path.ends_with("event_log.jsonl"));
        let bytes = file.and_then(|(_, bytes)| bytes.clone()).unwrap_or_default();
        String::from_utf8_lossy(&bytes).into_owned()
    };
    let (old, new) = (log(whole), log(damaged));
    let names = whole.keys().filter(|path| kind_of(path) == Some(ARTIFACT));
    names
        .filter_map(|path| path.file_name()?.to_str())
        .any(|name| old.contains(name) && !new.contains(name))
}

fn copy_of(from: &Path, to: &Path) -> Result<(), String> {
    fs::create_dir(to).map_err(|e| format!("copy state: {e}"))?;
    // A directory comes before what is in it, because the image is sorted by path.
    for (path, bytes) in image_of(from)? {
        let target = to.join(path.strip_prefix(from).map_err(|e| format!("copy state: {e}"))?);
        match bytes {
            Some(bytes) => fs::write(&target, bytes),
            None => fs::create_dir(&target),
        }
        .map_err(|e| format!("copy state: {e}"))?;
    }
    Ok(())
}

fn new_session(scratch: &ScratchDir, model: PlanModel) -> Result<Session, String> {
    let session = Session {
        plan_path: scratch.path().join("plan.yaml"),
        state_dir: scratch.path().join("state"),
        model,
        world: Arc::new(Mutex::new(AppWorldState::default())),
        ports: AppDstPorts::new(scratch.path(), 1_700_000_000_000),
        trace: Vec::new(),
    };
    fs::write(&session.plan_path, session.model.render_yaml())
        .map_err(|e| format!("write plan: {e}"))?;
    Ok(session)
}

/// How a resume ended.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Resume {
    Completed {
        right: bool,
    },
    /// It asks for `sym reconcile`, or a task failed.
    Stopped,
    Refused,
}

fn resume(session: &mut Session, settings: &Settings) -> Result<Resume, String> {
    match session.run(settings, true, usize::MAX)?.ok_or("a run crashed by itself")? {
        Ok(output) => {
            let initial = initial_context_item(&session.plan_path);
            let expected = session.model.expected_ordered_context(&initial);
            Ok(Resume::Completed { right: extract_final_context(&output)? == expected })
        }
        Err(AppError::JobsInDoubt(_) | AppError::SessionHalted(_)) => Ok(Resume::Stopped),
        Err(_) => Ok(Resume::Refused),
    }
}

fn reconcile(session: &Session, state_dir: &Path) -> Result<bool, String> {
    let ports = &session.ports;
    let state = state_dir.to_str().ok_or("non-utf8 state")?;
    let done =
        run_reconcile_command(state, ports.clock.as_ref(), &ports.temp_id, &ports.drain_wait);
    Ok(done.is_ok())
}

fn run_app_state_damage_seed(seed: u64) -> Result<Verdict, String> {
    let mut rng = SimRng::from_u64(seed ^ 0xda3a_9e57);
    let scratch = ScratchDir::new(&format!("damage-{seed}"))?;
    let mut session = new_session(&scratch, build_seeded_plan(seed, false))?;
    let settings: Settings = [("capacity", Some("2"))].into();
    let crash_after = 1 + rng.next_usize_below(24);
    if let Some(Err(error)) = session.run(&settings, false, crash_after)? {
        return Err(format!("seed {seed}: the first run failed: {error}"));
    }
    if session.status()?.0 == StatusDisposition::InDoubt && rng.chance_percent(50) {
        // A reconcile writes the provenance log.
        if !reconcile(&session, &session.state_dir)? {
            return Err(format!("seed {seed}: sym reconcile was refused without damage"));
        }
    }
    let healthy = session.status()?.0;
    let whole = image_of(&session.state_dir)?;
    let (kind, damage) = damage_one_file(&mut rng, &session.state_dir)?;
    let before = image_of(&session.state_dir)?;
    let changed = first_change(&whole, &before);
    let story = format!("seed {seed}: {crash_after} lines, {kind} {damage:?} {changed}");

    let status = session.status().map(|(disposition, _)| disposition);
    let story = format!("{story}, status {status:?}");
    if image_of(&session.state_dir)? != before {
        return Err(format!("{story}: sym status changed the state directory"));
    }

    let copy = scratch.path().join("copy");
    copy_of(&session.state_dir, &copy)?;
    let copied = image_of(&copy)?;
    let reconciled = reconcile(&session, &copy)?;
    let bad = matches!(status, Err(_) | Ok(StatusDisposition::Corrupt));
    if !reconciled && image_of(&copy)? != copied {
        return Err(format!("{story}: a refused sym reconcile changed something"));
    }
    // Known flaw: `T-BUG-RECONCILE-ACCEPTS-DAMAGED-ARTIFACTS`. With the fix, this is always false.
    let artifact_is_lost = status == Ok(StatusDisposition::Corrupt)
        && (kind == ARTIFACT || damage == Damage::BitFlipped && forgets_artifact(&whole, &before));
    let refusal_required = must_refuse(kind, damage, &whole, &before);
    if reconciled && (bad || refusal_required) && !artifact_is_lost {
        return Err(format!("{story}: sym reconcile went on"));
    }

    let starts = session.starts();
    let mut resumed = resume(&mut session, &settings)?;
    let mut story = format!("{story}, resume {resumed:?}");
    let refused = resumed == Resume::Refused;
    let idle = session.starts() == starts && image_of(&session.state_dir)? == before;
    if refused && !idle {
        return Err(format!("{story}: a refused resume did something"));
    }
    let not_started = status == Ok(StatusDisposition::NotStarted);
    let only_resume_can_tell = kind == "plan_bindings.json";
    if bad && !refused || refused && !(bad || not_started || only_resume_can_tell) {
        return Err(format!("{story}: sym status and the resume do not agree"));
    }
    if kind == ARTIFACT && bad != (damage != Damage::Nothing) {
        return Err(format!("{story}: the digest does not tell the truth"));
    }
    if damage == Damage::Nothing && refused {
        return Err(format!("{story}: refused without damage"));
    }
    if refusal_required && !(refused && (bad || not_started)) {
        return Err(format!("{story}: the damage was accepted"));
    }
    let keeps_meaning = kind == "provenance.jsonl" || damage == Damage::LinesSwapped;
    if (damage == Damage::Nothing || keeps_meaning && !bad) && status != Ok(healthy) {
        return Err(format!("{story}: the status was {healthy:?} before the damage"));
    }
    if status == Ok(StatusDisposition::Completed) && resumed == Resume::Stopped {
        return Err(format!("{story}: a completed session stopped"));
    }
    if resumed == Resume::Stopped {
        // It asks for a reconcile. After it, the session goes on to its end.
        if !reconcile(&session, &session.state_dir)? {
            return Err(format!("{story}: sym reconcile did not help"));
        }
        resumed = resume(&mut session, &settings)?;
        let _ =
            std::fmt::Write::write_fmt(&mut story, format_args!(", after a reconcile {resumed:?}"));
    }
    let right = resumed == (Resume::Completed { right: true });
    if !(refused || right) {
        return Err(format!("{story}: did not end with the context of its plan"));
    }
    Ok(Verdict { kind, damage, refused })
}

/// Drop the details of a seed, for the seed window.
pub(super) fn check_seed(seed: u64) -> Result<(), String> {
    run_app_state_damage_seed(seed).map(drop)
}

/// The seeds damage each kind of file, and some damage is refused for each of them.
///
/// Bound to `spec/features/app.feature` (`@APP-46`).
#[test]
fn damage_to_each_kind_of_state_file_is_refused() {
    let mut refused: Vec<&str> = Vec::new();
    let mut healthy = 0;
    for seed in (0..40).chain([204]) {
        let result = run_app_state_damage_seed(seed);
        assert!(result.is_ok(), "{result:?}");
        if let Ok(verdict) = result {
            if verdict.refused {
                refused.push(verdict.kind);
            }
            healthy += usize::from(verdict.damage == Damage::Nothing);
        }
    }
    for kind in NAMED.into_iter().chain([ARTIFACT]) {
        assert!(refused.contains(&kind), "no refusal for {kind}: {refused:?}");
    }
    assert!(healthy >= 3, "too few seeds without damage: {healthy}");
}

/// A changed answer in `contexts.jsonl` is rejected by `sym status` and `run-plan --resume`.
///
/// Bound to `spec/features/app.feature` (`@APP-46`).
#[test]
fn a_changed_answer_in_the_context_log_is_noticed() {
    let result = resume_after_changed_answer();
    assert!(result.is_ok(), "{result:?}");
    let Ok((status, resumed)) = result else {
        return;
    };
    assert!(
        status == StatusDisposition::Corrupt && resumed == Resume::Refused,
        "the changed answer was not noticed: {status:?}, {resumed:?}"
    );
}

/// Change one letter of the first answer that a stopped session has stored, and resume it.
fn resume_after_changed_answer() -> Result<(StatusDisposition, Resume), String> {
    let settings = Settings::new();
    for crash_after in 1..=24 {
        let scratch = ScratchDir::new("changed-answer")?;
        let mut session = new_session(&scratch, build_seeded_plan(1, false))?;
        drop(session.run(&settings, false, crash_after)?);
        let answer = session.model.tasks.first().ok_or("no task")?.answer_delta.clone();
        let contexts = session.state_dir.join("contexts.jsonl");
        let text = fs::read_to_string(&contexts).map_err(|e| format!("read contexts: {e}"))?;
        if text.contains(&answer) && session.status()?.0 == StatusDisposition::Active {
            let changed = text.replace(&answer, &format!("{answer}0"));
            fs::write(&contexts, changed).map_err(|e| format!("change contexts: {e}"))?;
            let status = session.status()?.0;
            return Ok((status, resume(&mut session, &settings)?));
        }
    }
    Err("no session stopped after the first answer".to_owned())
}

/// Dropping a non-final line or swapping two lines in `event_log.jsonl` or `contexts.jsonl` is
/// refused by `sym status`, `run-plan --resume`, and `sym reconcile`.
///
/// Bound to `spec/features/app.feature` (`@APP-46`).
#[test]
fn a_lost_middle_line_or_swapped_lines_in_logs_are_refused() {
    let settings = Settings::new();
    for (file_name, swap_instead_of_drop) in [
        ("event_log.jsonl", false),
        ("event_log.jsonl", true),
        ("contexts.jsonl", false),
        ("contexts.jsonl", true),
    ] {
        let result = (|| -> Result<(), String> {
            let scratch = ScratchDir::new("chain-damage")?;
            let mut session = new_session(&scratch, build_seeded_plan(1, false))?;
            drop(session.run(&settings, false, usize::MAX)?);
            let target = session.state_dir.join(file_name);
            let raw = fs::read(&target).map_err(|e| format!("read {file_name}: {e}"))?;
            let mut lines: Vec<&[u8]> = raw.split_inclusive(|b| *b == b'\n').collect();
            if lines.len() < 3 {
                return Err(format!("{file_name} had only {} lines", lines.len()));
            }
            if swap_instead_of_drop {
                lines.swap(0, 1);
            } else {
                let _ = lines.remove(1);
            }
            fs::write(&target, lines.concat()).map_err(|e| format!("write {file_name}: {e}"))?;
            let status = session.status().map(|(disposition, _)| disposition);
            let bad = matches!(status, Err(_) | Ok(StatusDisposition::Corrupt));
            if !bad {
                return Err(format!(
                    "{file_name} (swap={swap_instead_of_drop}): unexpected status {status:?}"
                ));
            }
            if reconcile(&session, &session.state_dir)? {
                return Err(format!(
                    "{file_name} (swap={swap_instead_of_drop}): sym reconcile accepted damage"
                ));
            }
            let resumed = resume(&mut session, &settings)?;
            if resumed != Resume::Refused {
                return Err(format!(
                    "{file_name} (swap={swap_instead_of_drop}): resume was {resumed:?}"
                ));
            }
            Ok(())
        })();
        assert_eq!(result, Ok(()));
    }
}

/// Known flaw: `T-BUG-RECONCILE-ACCEPTS-DAMAGED-ARTIFACTS`. Remove `should_panic` with the fix, and
/// the exception for artifacts in [`run_app_state_damage_seed`].
///
/// Bound to `spec/features/app.feature` (`@APP-46`).
#[test]
#[should_panic(expected = "sym reconcile accepted a corrupt session")]
fn a_reconcile_refuses_a_session_with_a_damaged_artifact() {
    let result = reconcile_after_damaged_artifact();
    assert!(result.is_ok(), "{result:?}");
    let (reconciled, unchanged) = result.unwrap_or_default();
    assert!(reconciled || unchanged, "a refused sym reconcile changed something");
    assert!(!reconciled, "sym reconcile accepted a corrupt session");
}

/// Damage an artifact of a session with a job in doubt, and reconcile it. The result tells if the
/// reconcile was accepted, and if it left the state directory as it was.
fn reconcile_after_damaged_artifact() -> Result<(bool, bool), String> {
    for crash_after in 1..=24 {
        let scratch = ScratchDir::new("damaged-artifact")?;
        let mut session = new_session(&scratch, build_seeded_plan(1, false))?;
        drop(session.run(&Settings::new(), false, crash_after)?);
        let image = image_of(&session.state_dir)?;
        let artifact = image.keys().find(|path| kind_of(path) == Some(ARTIFACT));
        let (StatusDisposition::InDoubt, Some(artifact)) = (session.status()?.0, artifact) else {
            continue;
        };
        fs::write(artifact, "").map_err(|e| format!("damage: {e}"))?;
        if session.status()?.0 != StatusDisposition::Corrupt {
            continue;
        }
        let before = image_of(&session.state_dir)?;
        let reconciled = reconcile(&session, &session.state_dir)?;
        return Ok((reconciled, image_of(&session.state_dir)? == before));
    }
    Err("no session with a job in doubt has an artifact".to_owned())
}
