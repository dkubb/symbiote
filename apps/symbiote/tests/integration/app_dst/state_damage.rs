//! `sym status`, `run-plan --resume` and `sym reconcile` over a damaged state directory.
//!
//! A session crashes at a random progress line, or ends. Then one file of its state directory is
//! damaged: it is deleted, emptied or cut, one bit flips, or lines are added, lost, doubled or
//! swapped. The three commands must agree, and none may make it worse:
//! - `sym status` changes nothing;
//! - if `sym status` fails or says corrupt, a resume is refused. If a resume is refused,
//!   `sym status` does not call the session healthy, except for `plan_bindings.json`, because
//!   only a resume can compare it with the plan;
//! - if `sym status` fails, `sym reconcile` is refused too;
//! - a refused command changes no byte, and a refused resume starts no worker;
//! - each change of an artifact is noticed, because its name is its digest;
//! - a session that completes has the context of its plan;
//! - without damage, no command is refused.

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
}

const DAMAGES: [Damage; 9] = [
    Damage::Nothing,
    Damage::Deleted,
    Damage::Emptied,
    Damage::Cut,
    Damage::BitFlipped,
    Damage::Garbage,
    Damage::LineDoubled,
    Damage::LineLost,
    Damage::LinesSwapped,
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
        let _done = reconcile(&session, &session.state_dir)?;
    }
    let (kind, damage) = damage_one_file(&mut rng, &session.state_dir)?;
    let story = format!("seed {seed}: {crash_after} lines, {kind} {damage:?}");

    let before = image_of(&session.state_dir)?;
    let status = session.status().map(|(disposition, _)| disposition);
    let story = format!("{story}, status {status:?}");
    if image_of(&session.state_dir)? != before {
        return Err(format!("{story}: sym status changed the state directory"));
    }

    let copy = scratch.path().join("copy");
    copy_of(&session.state_dir, &copy)?;
    let copied = image_of(&copy)?;
    let reconciled = reconcile(&session, &copy)?;
    if status.is_err() && (reconciled || image_of(&copy)? != copied) {
        return Err(format!("{story}: sym reconcile went on, or changed something"));
    }

    let starts = session.starts();
    let resumed = resume(&mut session, &settings)?;
    let story = format!("{story}, resume {resumed:?}");
    let refused = resumed == Resume::Refused;
    let idle = session.starts() == starts && image_of(&session.state_dir)? == before;
    if refused && !idle {
        return Err(format!("{story}: a refused resume did something"));
    }
    let bad = matches!(status, Err(_) | Ok(StatusDisposition::Corrupt));
    let not_started = status == Ok(StatusDisposition::NotStarted);
    // Known flaw: `T-BUG-LOGS-ACCEPT-CHANGED-TEXT`. With the fix, this is always false.
    let unnoticed =
        damage == Damage::BitFlipped && ["contexts.jsonl", "event_log.jsonl"].contains(&kind);
    let only_resume_can_tell = kind == "plan_bindings.json" || unnoticed;
    if bad && !refused || refused && !(bad || not_started || only_resume_can_tell) {
        return Err(format!("{story}: sym status and the resume do not agree"));
    }
    if kind == ARTIFACT && bad != (damage != Damage::Nothing) {
        return Err(format!("{story}: the digest does not tell the truth"));
    }
    if damage == Damage::Nothing && refused {
        return Err(format!("{story}: refused without damage"));
    }
    if resumed == (Resume::Completed { right: false }) && !unnoticed {
        return Err(format!("{story}: completed with a wrong context"));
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
    for seed in (0..40).chain([434]) {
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

/// Known flaw: `T-BUG-LOGS-ACCEPT-CHANGED-TEXT`. Remove `should_panic` with the fix, and the
/// exception for an unnoticed bit in [`run_app_state_damage_seed`].
///
/// Bound to `spec/features/app.feature` (`@APP-46`).
#[test]
#[should_panic(expected = "the changed answer was not noticed")]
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
