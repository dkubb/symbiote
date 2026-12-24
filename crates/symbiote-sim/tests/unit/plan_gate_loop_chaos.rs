use core::str::FromStr;
use std::collections::BTreeMap;

use symbiote_plan::{MaxTaskTries, PlanTask, TaskGraph, TaskId, TaskStatus, TaskTitle};

use super::*;
use crate::fault::{FaultProfile, Percent};

fn two_task_chain() -> TaskGraph {
    let t0 = TaskId::from_str("T-00").expect("id");
    let t1 = TaskId::from_str("T-01").expect("id");
    TaskGraph::try_new(vec![
        PlanTask::new(t0.clone(), TaskTitle::from_str("Root").expect("t"), TaskStatus::Pending),
        PlanTask::new(t1, TaskTitle::from_str("Dep").expect("t"), TaskStatus::Pending)
            .with_depends_on(vec![t0]),
    ])
    .expect("valid chain")
}

#[test]
fn gate_loop_chaos_covers_all_modes_clean_and_with_crash_faults() {
    let tries3 = MaxTaskTries::const_new::<3>();
    let pass_rep =
        run_plan_gate_loop_chaos(7, PlanGateLoopMode::RetryThenPass, tries3, FaultProfile::clean())
            .expect("retry-then-pass");
    assert_eq!(pass_rep.outcome, PlanGateLoopOutcome::Completed);
    assert!(pass_rep.final_context_items.is_some());
    assert_eq!(pass_rep.gate_passes_executed, pass_rep.compiled_tasks);

    let not_done_rep = run_plan_gate_loop_chaos(
        11,
        PlanGateLoopMode::NotDoneHaltsEarly,
        tries3,
        FaultProfile::clean(),
    )
    .expect("not-done");
    assert_eq!(not_done_rep.outcome, PlanGateLoopOutcome::HaltedStuck);
    assert!(not_done_rep.final_context_items.is_none());
    assert!(not_done_rep.gate_checks_executed < not_done_rep.work_attempts_executed);

    let exhaust_rep = run_plan_gate_loop_chaos(
        19,
        PlanGateLoopMode::RetriesExhaustedHaltsStuck,
        tries3,
        FaultProfile::clean(),
    )
    .expect("exhaust");
    assert_eq!(exhaust_rep.outcome, PlanGateLoopOutcome::HaltedStuck);
    assert!(exhaust_rep.final_context_items.is_none());
    assert!(exhaust_rep.gate_failures_fed_back >= 2);

    let fault_profile = FaultProfile {
        in_doubt_pct: Percent::const_new::<25>(),
        crash_recover_pct: Percent::const_new::<35>(),
        store_fault_pct: Percent::const_new::<20>(),
        reorder_pct: Percent::const_new::<50>(),
        ..FaultProfile::clean()
    };
    let sweep = run_plan_gate_loop_sweep(100, 8, fault_profile).expect("sweep");
    assert_eq!(sweep.len(), 8);
    assert!(sweep.iter().any(|r| r.crashes_recovered > 0));
    assert!(sweep.iter().any(|r| r.store_faults_recovered > 0));

    // Cover all three RandomizedMixed branches deterministically.
    for seed in 0..12u64 {
        let rep = run_plan_gate_loop_chaos(
            seed,
            PlanGateLoopMode::RandomizedMixed,
            tries3,
            FaultProfile::clean(),
        )
        .expect("randomized mixed");
        assert!(matches!(
            rep.outcome,
            PlanGateLoopOutcome::Completed | PlanGateLoopOutcome::HaltedStuck
        ));
    }

    // Zero-tick budget surfaces deterministic gate_loop_timeout error.
    assert!(
        run_plan_gate_loop_chaos_with_max_ticks(
            7,
            PlanGateLoopMode::RetryThenPass,
            tries3,
            FaultProfile::clean(),
            1,
        )
        .is_err()
    );
}

#[test]
fn independent_gate_loop_oracle_rejects_injected_defects() {
    let graph = two_task_chain();
    let t0 = TaskId::from_str("T-00").expect("id");
    let t1 = TaskId::from_str("T-01").expect("id");
    let max_tries = MaxTaskTries::const_new::<2>();

    // Negative control 1: dependent task illegally runs when root exhausted retries.
    let mut scripts = BTreeMap::new();
    let _ = scripts.insert(t0.clone(), TaskGateScript::ExhaustAllTries);
    let _ = scripts.insert(t1.clone(), TaskGateScript::PassAfterFailures(0));
    let bad_dependent = GateLoopObservedTrace {
        outcome: PlanGateLoopOutcome::HaltedStuck,
        work_attempts: BTreeMap::from([
            (t0.clone(), vec![(1, vec![]), (2, vec!["gate_failed task=T-00 try=1".to_owned()])]),
            (t1.clone(), vec![(1, vec![])]),
        ]),
        gate_attempts: BTreeMap::from([(t0.clone(), vec![1, 2])]),
        gate_passes: BTreeMap::new(),
    };
    assert!(verify_gate_loop_oracle(&graph, max_tries, &scripts, &bad_dependent).is_err());

    // Negative control 2: retry work attempt 2 missing prior gate failure feedback.
    let mut pass_scripts = BTreeMap::new();
    let _ = pass_scripts.insert(t0.clone(), TaskGateScript::PassAfterFailures(1));
    let _ = pass_scripts.insert(t1.clone(), TaskGateScript::PassAfterFailures(0));
    let missing_feedback = GateLoopObservedTrace {
        outcome: PlanGateLoopOutcome::Completed,
        work_attempts: BTreeMap::from([
            (t0.clone(), vec![(1, vec![]), (2, vec!["unrelated".to_owned()])]),
            (t1.clone(), vec![(1, vec![])]),
        ]),
        gate_attempts: BTreeMap::from([(t0.clone(), vec![1, 2]), (t1.clone(), vec![1])]),
        gate_passes: BTreeMap::from([(t0.clone(), vec![2]), (t1.clone(), vec![1])]),
    };
    assert!(verify_gate_loop_oracle(&graph, max_tries, &pass_scripts, &missing_feedback).is_err());

    // Negative control 3: gate ran even after root reported NotDoneOnTry(1).
    let mut not_done_scripts = BTreeMap::new();
    let _ = not_done_scripts.insert(t0.clone(), TaskGateScript::NotDoneOnTry(1));
    let _ = not_done_scripts.insert(t1, TaskGateScript::PassAfterFailures(0));
    let gate_after_not_done = GateLoopObservedTrace {
        outcome: PlanGateLoopOutcome::HaltedStuck,
        work_attempts: BTreeMap::from([(t0.clone(), vec![(1, vec![])])]),
        gate_attempts: BTreeMap::from([(t0, vec![1])]),
        gate_passes: BTreeMap::new(),
    };
    assert!(
        verify_gate_loop_oracle(&graph, max_tries, &not_done_scripts, &gate_after_not_done)
            .is_err()
    );

    assert!(matches!(
        run_plan_gate_loop_sweep_with_max_ticks(17, 1, FaultProfile::clean(), 1),
        Err(SimError::Oracle(OracleError::StateMismatch { field: "gate_loop_timeout" }))
    ));
}
