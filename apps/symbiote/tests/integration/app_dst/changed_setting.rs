//! `run-plan --resume` with other gates, over the same plan.
//!
//! The error must name the setting that is different. If it blames the plan, the user looks for a
//! change in a file that has none.

use symbiote::{AppError, execute_plan_with_ports};
use symbiote_sim::{run_until_simulated_crash, simulate_crash};

use super::resume_settings::Session;
use super::state_damage::new_session;
use super::{AppDstSpawner, ScratchDir, build_seeded_plan, parse_run_plan_opts};

const GATE: [&str; 2] = ["--gate-cmd", "/bin/sh"];

/// Run or resume the plan with `extra` arguments, and stop it at its first progress line.
fn run(session: &Session, extra: &[&str]) -> Result<Result<(), AppError>, String> {
    let plan = session.plan_path.to_str().ok_or("non-utf8 plan")?;
    let state = session.state_dir.to_str().ok_or("non-utf8 state")?;
    let args = [&["run-plan", plan, "--state-dir", state], extra].concat();
    let opts = parse_run_plan_opts(&args)?;
    let ports = &session.ports;
    let ended = run_until_simulated_crash(|| {
        execute_plan_with_ports(
            &opts,
            AppDstSpawner {
                model: session.model.clone(),
                world: session.world.clone(),
                clock: ports.clock.clone(),
            },
            ports.clock.as_ref(),
            &ports.temp_id,
            &ports.drain_wait,
            &ports.interrupt,
            |_| simulate_crash(),
        )
    });
    // A progress line means that the arguments were accepted.
    Ok(ended.map_or(Ok(()), |result| result.map(drop)))
}

/// The field that the error of a resume names, or `None` if the resume was accepted.
fn refused_by(first: &[&str], then: &[&str]) -> Result<Option<&'static str>, String> {
    let scratch = ScratchDir::new("changed-setting")?;
    let session = new_session(&scratch, build_seeded_plan(1, false))?;
    run(&session, first)?.map_err(|error| format!("first run: {error}"))?;
    match run(&session, &[&["--resume"], then].concat())? {
        Ok(()) => Ok(None),
        Err(AppError::InvalidConfig { field, .. }) => Ok(Some(field)),
        Err(error) => Err(format!("resume: {error}")),
    }
}

/// Known flaw: `T-BUG-RESUME-BLAMES-PLAN-FOR-CHANGED-GATES`. Remove `should_panic` with the fix.
#[test]
#[should_panic(expected = "the error blames the plan, which did not change")]
fn a_resume_names_the_gates_if_they_changed() {
    let gates = GATE.as_slice();
    let cases = [
        ("the same gates", gates, gates.to_vec()),
        ("no gates", gates, Vec::new()),
        ("new gates", &[], gates.to_vec()),
        ("other tries", gates, [gates, &["--max-task-tries", "2"]].concat()),
    ];
    let named = cases.map(|(case, first, then)| (case, refused_by(first, &then)));
    assert_eq!(named[0], ("the same gates", Ok(None)), "equal settings");
    let others = &named[1..];
    assert!(others.iter().all(|(_, field)| matches!(field, Ok(Some(_)))), "accepted: {named:?}");
    let blames_plan = others.iter().any(|(_, field)| *field == Ok(Some("plan_path")));
    assert!(!blames_plan, "the error blames the plan, which did not change: {named:?}");
}
