//! Behavioral scenario tests bound 1:1 to `spec/features/petri.feature`.

#![forbid(unsafe_code)]

use std::error::Error;

use proptest::prelude::*;
use symbiote_petri::{
    ColoredToken, ExitOutputFanout, FireError, GuardTag, InputPort, MAX_COMPOSITE_DEPTH,
    MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, Marking, PetriNet,
    PetriNetError, PlaceId, PortKind, SpliceError, SpliceReservation, Transition, TransitionBody,
    TransitionError, TransitionId, WorkflowNet, WorkflowNetError,
};

type TestResult = Result<(), Box<dyn Error>>;

fn p(raw: u16) -> PlaceId {
    let res = PlaceId::try_from_u16(raw);
    assert!(res.is_some(), "invalid test PlaceId({raw})");
    res.unwrap_or(PlaceId::const_new::<1>())
}

fn t(raw: u16) -> TransitionId {
    let res = TransitionId::try_from_u16(raw);
    assert!(res.is_some(), "invalid test TransitionId({raw})");
    res.unwrap_or(TransitionId::const_new::<1>())
}

fn g(raw: u16) -> GuardTag {
    let res = GuardTag::try_from_u16(raw);
    assert!(res.is_some(), "invalid test GuardTag({raw})");
    res.unwrap_or(GuardTag::const_new::<1>())
}

fn dep_un(place: PlaceId) -> InputPort<GuardTag> {
    InputPort::dependency(place, None)
}

/// Scenario `@PETRI-01`: Valid `PetriNet` accepts declared places and guarded conflicting transitions.
#[test]
fn petri_01_valid_petri_net_with_guarded_conflict() -> TestResult {
    let t1 = Transition::try_atomic(
        t(1),
        vec![InputPort::dependency(p(1), Some(g(1)))],
        vec![p(2)],
        "branch_a",
    )?;
    let t2 = Transition::try_atomic(
        t(2),
        vec![InputPort::control(p(1), Some(g(2)))],
        vec![p(3)],
        "branch_b",
    )?;

    assert!(t1.is_atomic());
    assert!(!t1.is_composite());
    assert_eq!(t1.dependency_inputs().count(), 1);
    assert_eq!(t1.control_inputs().count(), 0);
    assert_eq!(t2.dependency_inputs().count(), 0);
    assert_eq!(t2.control_inputs().count(), 1);
    assert_eq!(t1.body(), &TransitionBody::Atomic("branch_a"));

    let net = PetriNet::try_new(vec![p(1), p(2), p(3)], vec![t1, t2])?;

    assert_eq!(net.places(), &[p(1), p(2), p(3)]);
    assert_eq!(net.transitions().len(), 2);
    assert!(net.has_place(p(1)));
    assert!(!net.has_place(p(99)));
    assert!(net.transition(t(1)).is_some());
    assert!(net.transition(t(99)).is_none());

    let readers: Vec<TransitionId> = net.transitions_reading(p(1)).map(Transition::id).collect();
    assert_eq!(readers, vec![t(1), t(2)]);

    let writers: Vec<TransitionId> = net.transitions_writing(p(2)).map(Transition::id).collect();
    assert_eq!(writers, vec![t(1)]);
    Ok(())
}

/// Scenario `@PETRI-02`: `PetriNet` rejects conflicting transitions when an input arc has no guard.
#[test]
fn petri_02_rejects_unguarded_conflict() -> TestResult {
    let t1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "a")?;
    let t2 = Transition::try_atomic(
        t(2),
        vec![InputPort::dependency(p(1), Some(g(2)))],
        vec![p(3)],
        "b",
    )?;

    let err = PetriNet::try_new(vec![p(1), p(2), p(3)], vec![t1, t2]);
    assert_eq!(
        err,
        Err(PetriNetError::UnguardedConflict { place: p(1), first: t(1), second: t(2) })
    );
    if let Err(e) = err {
        assert!(e.to_string().contains("without guards"));
    }

    // Exercise conflict detection across larger nets (left/right/cross divide-and-conquer branches).
    let r1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "a")?;
    let r2 = Transition::try_atomic(t(2), vec![dep_un(p(2))], vec![p(3)], "b")?;
    let r3 = Transition::try_atomic(t(3), vec![dep_un(p(3))], vec![p(4)], "c")?;
    let r4 = Transition::try_atomic(t(4), vec![dep_un(p(3))], vec![p(4)], "d")?;
    let err2 = PetriNet::try_new(vec![p(1), p(2), p(3), p(4)], vec![r1, r2, r3, r4]);
    assert_eq!(
        err2,
        Err(PetriNetError::UnguardedConflict { place: p(3), first: t(3), second: t(4) })
    );

    // Conflict in left half before right half.
    let l1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "e")?;
    let l2 = Transition::try_atomic(t(2), vec![dep_un(p(1))], vec![p(2)], "f")?;
    let l3 = Transition::try_atomic(t(3), vec![dep_un(p(2))], vec![p(3)], "h")?;
    let l4 = Transition::try_atomic(t(4), vec![dep_un(p(3))], vec![p(4)], "k")?;
    let err3 = PetriNet::try_new(vec![p(1), p(2), p(3), p(4)], vec![l1, l2, l3, l4]);
    assert_eq!(
        err3,
        Err(PetriNetError::UnguardedConflict { place: p(1), first: t(1), second: t(2) })
    );

    // Cross-half conflict where first half has 2 arcs and second half has 3 arcs.
    let c1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "1")?;
    let c2 = Transition::try_atomic(t(2), vec![dep_un(p(2))], vec![p(3)], "2")?;
    let c3 = Transition::try_atomic(t(3), vec![dep_un(p(3))], vec![p(4)], "3")?;
    let c4 = Transition::try_atomic(t(4), vec![dep_un(p(4))], vec![p(5)], "4")?;
    let c5 = Transition::try_atomic(t(5), vec![dep_un(p(1))], vec![p(5)], "5")?;
    let err4 = PetriNet::try_new(vec![p(1), p(2), p(3), p(4), p(5)], vec![c1, c2, c3, c4, c5]);
    assert_eq!(
        err4,
        Err(PetriNetError::UnguardedConflict { place: p(1), first: t(1), second: t(5) })
    );

    // Cross-half conflict hitting first recursive half of `find_conflict_between` (a_len >= b_len and a_len < b_len).
    let d1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "1")?;
    let d2 = Transition::try_atomic(t(2), vec![dep_un(p(2))], vec![p(3)], "2")?;
    let d3 = Transition::try_atomic(t(3), vec![dep_un(p(1))], vec![p(4)], "3")?;
    let d4 = Transition::try_atomic(t(4), vec![dep_un(p(4))], vec![p(5)], "4")?;
    let err5 = PetriNet::try_new(vec![p(1), p(2), p(3), p(4), p(5)], vec![d1, d2, d3, d4]);
    assert_eq!(
        err5,
        Err(PetriNetError::UnguardedConflict { place: p(1), first: t(1), second: t(3) })
    );
    Ok(())
}

/// Scenario `@PETRI-03`: `PetriNet` rejects conflicting transitions with identical guards.
#[test]
fn petri_03_rejects_duplicate_conflict_guard() -> TestResult {
    let t1 = Transition::try_atomic(
        t(1),
        vec![InputPort::dependency(p(1), Some(g(1)))],
        vec![p(2)],
        "a",
    )?;
    let t2 = Transition::try_atomic(
        t(2),
        vec![InputPort::dependency(p(1), Some(g(1)))],
        vec![p(3)],
        "b",
    )?;

    let err = PetriNet::try_new(vec![p(1), p(2), p(3)], vec![t1, t2]);
    assert_eq!(
        err,
        Err(PetriNetError::DuplicateConflictGuard { place: p(1), first: t(1), second: t(2) })
    );
    if let Err(e) = err {
        assert!(e.to_string().contains("identical guards"));
    }
    Ok(())
}

/// Scenario `@PETRI-04`: `Transition` and `PetriNet` reject bounds, duplicates, and undeclared places.
#[test]
fn petri_04_rejects_structural_bounds_and_declarations() -> TestResult {
    let empty_inputs: Result<Transition<&str>, TransitionError> =
        Transition::try_atomic(t(1), vec![], vec![p(2)], "a");
    assert_eq!(empty_inputs, Err(TransitionError::EmptyInputs));
    assert!(TransitionError::EmptyInputs.to_string().contains("at least one input"));

    let many_inputs: Vec<InputPort> = (0..=MAX_INPUT_PORTS).map(|_| dep_un(p(1))).collect();
    let too_many_in = Transition::try_atomic(t(1), many_inputs, vec![p(2)], "a");
    assert_eq!(
        too_many_in,
        Err(TransitionError::TooManyInputs { count: MAX_INPUT_PORTS + 1, max: MAX_INPUT_PORTS })
    );
    if let Err(e) = too_many_in {
        assert!(e.to_string().contains("input port count"));
    }

    let many_outputs: Vec<PlaceId> = (0..=MAX_OUTPUT_PLACES).map(|_| p(2)).collect();
    let too_many_out = Transition::try_atomic(t(1), vec![dep_un(p(1))], many_outputs, "a");
    assert_eq!(
        too_many_out,
        Err(TransitionError::TooManyOutputs {
            count: MAX_OUTPUT_PLACES + 1,
            max: MAX_OUTPUT_PLACES,
        })
    );
    if let Err(e) = too_many_out {
        assert!(e.to_string().contains("output place count"));
    }

    let empty_net: Result<PetriNet<&str>, PetriNetError> = PetriNet::try_new(vec![], vec![]);
    assert_eq!(empty_net, Err(PetriNetError::EmptyPlaces));
    assert!(PetriNetError::EmptyPlaces.to_string().contains("at least one place"));

    let too_many_places_vec: Vec<PlaceId> =
        (1..=u16::try_from(MAX_PLACES + 1).unwrap_or(u16::MAX)).map(p).collect();
    let too_many_places: Result<PetriNet<&str>, PetriNetError> =
        PetriNet::try_new(too_many_places_vec, vec![]);
    assert_eq!(
        too_many_places,
        Err(PetriNetError::TooManyPlaces { count: MAX_PLACES + 1, max: MAX_PLACES })
    );
    if let Err(e) = too_many_places {
        assert!(e.to_string().contains("place count"));
    }

    let too_many_transitions_vec: Vec<Transition<&str>> = (1..=u16::try_from(MAX_TRANSITIONS + 1)
        .unwrap_or(u16::MAX))
        .filter_map(|i| {
            Transition::try_atomic(
                t(i),
                vec![InputPort::dependency(p(1), Some(g(((i - 1) % 1024) + 1)))],
                vec![p(2)],
                "x",
            )
            .ok()
        })
        .collect();
    let too_many_trans = PetriNet::try_new(vec![p(1), p(2)], too_many_transitions_vec);
    assert_eq!(
        too_many_trans,
        Err(PetriNetError::TooManyTransitions { count: MAX_TRANSITIONS + 1, max: MAX_TRANSITIONS })
    );
    if let Err(e) = too_many_trans {
        assert!(e.to_string().contains("transition count"));
    }

    let dup_place: Result<PetriNet<&str>, PetriNetError> =
        PetriNet::try_new(vec![p(1), p(1)], vec![]);
    assert_eq!(dup_place, Err(PetriNetError::DuplicatePlace(p(1))));
    assert!(PetriNetError::DuplicatePlace(p(1)).to_string().contains("duplicate place"));

    let tr1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "a")?;
    let tr1_dup = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "b")?;
    let dup_trans = PetriNet::try_new(vec![p(1), p(2)], vec![tr1, tr1_dup]);
    assert_eq!(dup_trans, Err(PetriNetError::DuplicateTransition(t(1))));
    assert!(PetriNetError::DuplicateTransition(t(1)).to_string().contains("duplicate transition"));

    let bad_in = Transition::try_atomic(t(1), vec![dep_un(p(9))], vec![p(2)], "a")?;
    let err_in = PetriNet::try_new(vec![p(1), p(2)], vec![bad_in]);
    assert_eq!(err_in, Err(PetriNetError::UnknownInputPlace { transition: t(1), place: p(9) }));
    if let Err(e) = err_in {
        assert!(e.to_string().contains("input references undeclared place"));
    }

    let bad_out = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(9)], "a")?;
    let err_out = PetriNet::try_new(vec![p(1), p(2)], vec![bad_out]);
    assert_eq!(err_out, Err(PetriNetError::UnknownOutputPlace { transition: t(1), place: p(9) }));
    if let Err(e) = err_out {
        assert!(e.to_string().contains("output references undeclared place"));
    }
    Ok(())
}

/// Scenario `@PETRI-05`: Valid `WorkflowNet` with entry, exit, and single-predecessor `Terminal`.
#[test]
fn petri_05_valid_workflow_net_with_terminal() -> TestResult {
    let t1 = Transition::try_atomic(
        t(1),
        vec![InputPort::dependency(p(1), Some(g(1)))],
        vec![p(2)],
        "ok",
    )?;
    let t2 = Transition::try_atomic(
        t(2),
        vec![InputPort::control(p(1), Some(g(2)))],
        vec![p(3)],
        "abort",
    )?;
    let net = PetriNet::try_new(vec![p(1), p(2), p(3)], vec![t1, t2])?;
    let wf = WorkflowNet::try_new(net, p(1), p(2), vec![p(3)])?;

    assert_eq!(wf.entry(), p(1));
    assert_eq!(wf.exit(), p(2));
    assert_eq!(*wf.endpoints().entry(), p(1));
    assert_eq!(*wf.endpoints().exit(), p(2));
    assert_eq!(wf.terminals(), &[p(3)]);
    assert!(wf.is_terminal(p(3)));
    assert!(!wf.is_terminal(p(2)));
    assert_eq!(wf.net().places().len(), 3);

    let initial = wf.initial_marking(42u32);
    assert_eq!(initial.tokens_at(p(1)), &[42u32]);
    assert_eq!(initial.total_tokens(), 1);

    // Guarded branch converging into the shared exit place.
    let b1 = Transition::try_atomic(
        t(1),
        vec![InputPort::dependency(p(1), Some(g(1)))],
        vec![p(2)],
        "a",
    )?;
    let b2 = Transition::try_atomic(
        t(2),
        vec![InputPort::dependency(p(1), Some(g(2)))],
        vec![p(2)],
        "b",
    )?;
    let merge_net = PetriNet::try_new(vec![p(1), p(2)], vec![b1, b2])?;
    let merge_wf = WorkflowNet::try_new(merge_net, p(1), p(2), vec![])?;
    assert_eq!(merge_wf.exit(), p(2));
    Ok(())
}

/// Scenario `@PETRI-06`: `WorkflowNet` rejects invalid endpoint, `Terminal`, and reachability structures.
#[test]
fn petri_06_rejects_invalid_workflow_nets() -> TestResult {
    let simple_net = || -> Result<PetriNet<&'static str>, Box<dyn Error>> {
        let t1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "a")?;
        Ok(PetriNet::try_new(vec![p(1), p(2)], vec![t1])?)
    };

    assert_eq!(
        WorkflowNet::try_new(simple_net()?, p(1), p(1), vec![]),
        Err(WorkflowNetError::SameEntryAndExit(p(1)))
    );
    assert!(WorkflowNetError::SameEntryAndExit(p(1)).to_string().contains("must differ"));

    assert_eq!(
        WorkflowNet::try_new(simple_net()?, p(9), p(2), vec![]),
        Err(WorkflowNetError::UnknownEntryPlace(p(9)))
    );
    assert!(WorkflowNetError::UnknownEntryPlace(p(9)).to_string().contains("entry place"));

    assert_eq!(
        WorkflowNet::try_new(simple_net()?, p(1), p(9), vec![]),
        Err(WorkflowNetError::UnknownExitPlace(p(9)))
    );
    assert!(WorkflowNetError::UnknownExitPlace(p(9)).to_string().contains("exit place"));

    // Entry has incoming arc
    let tr_entry = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(1), p(2)], "a")?;
    let net_entry = PetriNet::try_new(vec![p(1), p(2)], vec![tr_entry])?;
    assert_eq!(
        WorkflowNet::try_new(net_entry, p(1), p(2), vec![]),
        Err(WorkflowNetError::EntryHasIncomingArc { transition: t(1) })
    );
    assert!(
        WorkflowNetError::EntryHasIncomingArc { transition: t(1) }
            .to_string()
            .contains("unwritten")
    );

    // Exit has outgoing arc
    let t1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "a")?;
    let t2 = Transition::try_atomic(t(2), vec![dep_un(p(2))], vec![p(2)], "b")?;
    let net_exit = PetriNet::try_new(vec![p(1), p(2)], vec![t1, t2])?;
    assert_eq!(
        WorkflowNet::try_new(net_exit, p(1), p(2), vec![]),
        Err(WorkflowNetError::ExitHasOutgoingArc { transition: t(2) })
    );
    assert!(
        WorkflowNetError::ExitHasOutgoingArc { transition: t(2) }.to_string().contains("unread")
    );

    // Duplicate terminal, unknown terminal, terminal == entry/exit
    let t_dup_term = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2), p(3)], "a")?;
    let net_dup_term = PetriNet::try_new(vec![p(1), p(2), p(3)], vec![t_dup_term])?;
    assert_eq!(
        WorkflowNet::try_new(net_dup_term, p(1), p(2), vec![p(3), p(3)]),
        Err(WorkflowNetError::DuplicateTerminal(p(3)))
    );
    assert!(WorkflowNetError::DuplicateTerminal(p(3)).to_string().contains("duplicate terminal"));

    assert_eq!(
        WorkflowNet::try_new(simple_net()?, p(1), p(2), vec![p(9)]),
        Err(WorkflowNetError::UnknownTerminalPlace(p(9)))
    );
    assert!(WorkflowNetError::UnknownTerminalPlace(p(9)).to_string().contains("terminal place"));

    assert_eq!(
        WorkflowNet::try_new(simple_net()?, p(1), p(2), vec![p(1)]),
        Err(WorkflowNetError::TerminalConflictsWithEndpoint(p(1)))
    );
    assert!(
        WorkflowNetError::TerminalConflictsWithEndpoint(p(1))
            .to_string()
            .contains("differ from entry")
    );
    assert_eq!(
        WorkflowNet::try_new(simple_net()?, p(1), p(2), vec![p(2)]),
        Err(WorkflowNetError::TerminalConflictsWithEndpoint(p(2)))
    );

    // Terminal with zero outputs in entire net (exercises empty output slice in `count_place_occurrences`)
    let net_zero_out = PetriNet::<&str>::try_new(vec![p(1), p(2), p(3)], vec![])?;
    assert_eq!(
        WorkflowNet::try_new(net_zero_out, p(1), p(2), vec![p(3)]),
        Err(WorkflowNetError::TerminalInvalidInDegree { place: p(3), in_degree: 0 })
    );

    Ok(())
}

/// Scenario `@PETRI-06` (part 2): `WorkflowNet` rejects invalid `Terminal` arcs and broken reachability.
#[test]
fn petri_06_rejects_invalid_terminals_and_reachability() -> TestResult {
    // Terminal has outgoing arc
    let t1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2), p(3)], "a")?;
    let t2 = Transition::try_atomic(t(2), vec![dep_un(p(3))], vec![p(2)], "b")?;
    let net_term_out = PetriNet::try_new(vec![p(1), p(2), p(3)], vec![t1, t2])?;
    assert_eq!(
        WorkflowNet::try_new(net_term_out, p(1), p(2), vec![p(3)]),
        Err(WorkflowNetError::TerminalHasOutgoingArc { place: p(3), transition: t(2) })
    );
    assert!(
        WorkflowNetError::TerminalHasOutgoingArc { place: p(3), transition: t(2) }
            .to_string()
            .contains("remain unread")
    );

    // Terminal invalid in-degree (2 writers)
    let t1 = Transition::try_atomic(
        t(1),
        vec![InputPort::dependency(p(1), Some(g(1)))],
        vec![p(2), p(3)],
        "a",
    )?;
    let t2 = Transition::try_atomic(
        t(2),
        vec![InputPort::dependency(p(1), Some(g(2)))],
        vec![p(3)],
        "b",
    )?;
    let net_term_deg = PetriNet::try_new(vec![p(1), p(2), p(3)], vec![t1, t2])?;
    assert_eq!(
        WorkflowNet::try_new(net_term_deg, p(1), p(2), vec![p(3)]),
        Err(WorkflowNetError::TerminalInvalidInDegree { place: p(3), in_degree: 2 })
    );
    assert!(
        WorkflowNetError::TerminalInvalidInDegree { place: p(3), in_degree: 2 }
            .to_string()
            .contains("in-degree 1")
    );

    // Unreachable place from entry
    let t1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "a")?;
    let net_orphan = PetriNet::try_new(vec![p(1), p(2), p(4)], vec![t1])?;
    assert_eq!(
        WorkflowNet::try_new(net_orphan, p(1), p(2), vec![]),
        Err(WorkflowNetError::UnreachablePlaceFromEntry(p(4)))
    );
    assert!(
        WorkflowNetError::UnreachablePlaceFromEntry(p(4))
            .to_string()
            .contains("unreachable from workflow entry")
    );

    // Place cannot reach exit or terminal (undeclared sink place)
    let t1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2), p(4)], "a")?;
    let net_sink_p = PetriNet::try_new(vec![p(1), p(2), p(4)], vec![t1])?;
    assert_eq!(
        WorkflowNet::try_new(net_sink_p, p(1), p(2), vec![]),
        Err(WorkflowNetError::PlaceCannotReachExitOrTerminal(p(4)))
    );
    assert!(
        WorkflowNetError::PlaceCannotReachExitOrTerminal(p(4))
            .to_string()
            .contains("cannot reach workflow exit")
    );

    // Transition cannot reach exit or terminal (zero-output sink transition)
    let t1 = Transition::try_atomic(
        t(1),
        vec![InputPort::dependency(p(1), Some(g(1)))],
        vec![p(2)],
        "a",
    )?;
    let t2 = Transition::try_atomic(
        t(2),
        vec![InputPort::dependency(p(1), Some(g(2)))],
        vec![],
        "sink",
    )?;
    let net_sink_t = PetriNet::try_new(vec![p(1), p(2)], vec![t1, t2])?;
    assert_eq!(
        WorkflowNet::try_new(net_sink_t, p(1), p(2), vec![]),
        Err(WorkflowNetError::TransitionCannotReachExitOrTerminal(t(2)))
    );
    assert!(
        WorkflowNetError::TransitionCannotReachExitOrTerminal(t(2))
            .to_string()
            .contains("cannot reach workflow exit")
    );

    // Multi-input diamond WorkflowNet (exercises re-visiting already-queued places/transitions in BFS)
    let f1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2), p(3)], "fork")?;
    let f2 = Transition::try_atomic(t(2), vec![dep_un(p(2)), dep_un(p(3))], vec![p(4)], "join")?;
    let diamond = PetriNet::try_new(vec![p(1), p(2), p(3), p(4)], vec![f1, f2])?;
    let diamond_wf = WorkflowNet::try_new(diamond, p(1), p(4), vec![])?;
    assert_eq!(diamond_wf.entry(), p(1));
    assert_eq!(diamond_wf.exit(), p(4));
    Ok(())
}

/// Scenario `@PETRI-07`: Composite `Transition` nests a validated child `WorkflowNet`.
#[test]
fn petri_07_composite_transition_nests_child_workflow_net() -> TestResult {
    let child_tr = Transition::try_atomic(
        t(1),
        vec![InputPort::<GuardTag>::new(p(1), PortKind::Dependency, None)],
        vec![p(2)],
        "leaf",
    )?;
    let child_net = PetriNet::try_new(vec![p(1), p(2)], vec![child_tr])?;
    let child_wf = WorkflowNet::try_new(child_net, p(1), p(2), vec![])?;

    let parent_tr =
        Transition::try_composite(t(10), vec![dep_un(p(10))], vec![p(20)], child_wf.clone())?;
    assert!(parent_tr.is_composite());
    assert!(!parent_tr.is_atomic());
    assert_eq!(parent_tr.body(), &TransitionBody::Composite(Box::new(child_wf)));

    let parent_net = PetriNet::try_new(vec![p(10), p(20)], vec![parent_tr])?;
    let parent_wf = WorkflowNet::try_new(parent_net, p(10), p(20), vec![])?;
    assert_eq!(parent_wf.entry(), p(10));
    assert_eq!(parent_wf.exit(), p(20));
    Ok(())
}

/// Scenario `@PETRI-08`: Non-FIFO colored firing preserves declared input-port order and emits outputs.
#[test]
fn petri_08_non_fifo_colored_fire_preserves_port_order_and_emits_outputs() -> TestResult {
    let t_split = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2), p(3)], "split")?;
    let t_join = Transition::try_atomic(
        t(2),
        vec![
            InputPort::dependency(p(3), Some(g(1))),
            InputPort::control(p(2), Some(g(2))),
            InputPort::dependency(p(2), Some(g(3))),
        ],
        vec![p(4), p(5)],
        "join",
    )?;
    let net = PetriNet::try_new(vec![p(1), p(2), p(3), p(4), p(5)], vec![t_split, t_join])?;
    let wf = WorkflowNet::try_new(net, p(1), p(4), vec![p(5)])?;

    let tok_p2_a = ColoredToken::new(1u32, 10u32, g(3));
    let tok_p2_keep = ColoredToken::new(2u32, 20u32, g(9));
    let tok_p2_b = ColoredToken::new(3u32, 30u32, g(2));
    let tok_p3_keep = ColoredToken::new(4u32, 40u32, g(9));
    let tok_p3_match = ColoredToken::new(5u32, 50u32, g(1));
    let produced = ColoredToken::new(6u32, 60u32, g(4));

    let mut marking = Marking::empty();
    marking.push(p(2), tok_p2_a);
    marking.push(p(2), tok_p2_keep);
    marking.push(p(2), tok_p2_b);
    marking.push(p(3), tok_p3_keep);
    marking.push(p(3), tok_p3_match);

    // Select non-FIFO indices: port 0 -> P3[1], port 1 -> P2[2], port 2 -> P2[0].
    assert!(wf.is_enabled(&marking, t(2), &[1, 2, 0]));
    let outcome = wf.fire(&marking, t(2), &[1, 2, 0], &produced)?;
    assert_eq!(outcome.consumed(), &[tok_p3_match, tok_p2_b, tok_p2_a]);
    assert_eq!(outcome.marking().tokens_at(p(2)), &[tok_p2_keep]);
    assert_eq!(outcome.marking().tokens_at(p(3)), &[tok_p3_keep]);
    assert_eq!(outcome.marking().tokens_at(p(4)), &[produced]);
    assert_eq!(outcome.marking().tokens_at(p(5)), &[produced]);

    let (post, consumed) = outcome.into_parts();
    assert_eq!(consumed, vec![tok_p3_match, tok_p2_b, tok_p2_a]);
    assert_eq!(post.total_tokens(), 4);
    Ok(())
}

/// Scenario `@PETRI-09`: `is_enabled` and `fire` reject all invalid firing selections.
#[test]
fn petri_09_fire_rejects_invalid_selections() -> TestResult {
    let tr = Transition::try_atomic(
        t(1),
        vec![InputPort::dependency(p(1), Some(g(1))), InputPort::control(p(1), Some(g(2)))],
        vec![p(2)],
        "dual",
    )?;
    let net = PetriNet::try_new(vec![p(1), p(2)], vec![tr])?;

    let tok_g1 = ColoredToken::new(1u32, 1u32, g(1));
    let tok_g9 = ColoredToken::new(2u32, 2u32, g(9));
    let produced = ColoredToken::new(3u32, 3u32, g(3));

    let mut marking = Marking::empty();
    marking.push(p(1), tok_g1);
    marking.push(p(1), tok_g9);

    assert!(!net.is_enabled(&marking, t(99), &[0, 1]));
    let err_unknown = net.fire(&marking, t(99), &[0, 1], &produced);
    assert_eq!(err_unknown, Err(FireError::UnknownTransition(t(99))));
    assert!(FireError::UnknownTransition(t(99)).to_string().contains("not declared"));

    assert!(!net.is_enabled(&marking, t(1), &[0]));
    let err_arity = net.fire(&marking, t(1), &[0], &produced);
    assert_eq!(err_arity, Err(FireError::InputArityMismatch { expected: 2, actual: 1 }));
    assert!(
        FireError::InputArityMismatch { expected: 2, actual: 1 }.to_string().contains("expected 2")
    );

    assert!(!net.is_enabled(&marking, t(1), &[0, 5]));
    let err_oob = net.fire(&marking, t(1), &[0, 5], &produced);
    assert_eq!(
        err_oob,
        Err(FireError::TokenIndexOutOfBounds { place: p(1), index: 5, available: 2 })
    );
    assert!(
        FireError::TokenIndexOutOfBounds { place: p(1), index: 5, available: 2 }
            .to_string()
            .contains("out of bounds")
    );

    assert!(!net.is_enabled(&marking, t(1), &[0, 0]));
    let err_dup = net.fire(&marking, t(1), &[0, 0], &produced);
    assert_eq!(err_dup, Err(FireError::DuplicateTokenSelection { place: p(1), index: 0 }));
    assert!(
        FireError::DuplicateTokenSelection { place: p(1), index: 0 }
            .to_string()
            .contains("selected twice")
    );

    assert!(!net.is_enabled(&marking, t(1), &[0, 1]));
    let err_guard = net.fire(&marking, t(1), &[0, 1], &produced);
    assert_eq!(err_guard, Err(FireError::GuardMismatch { place: p(1), port_index: 1 }));
    assert!(
        FireError::GuardMismatch { place: p(1), port_index: 1 }
            .to_string()
            .contains("failed guard")
    );
    Ok(())
}

/// Scenario `@PETRI-10`: Independent transitions commute with fixed indices, while
/// cross-writing input-disjoint transitions commute on multiset counts and by token value.
#[test]
fn petri_10_input_disjoint_transitions_commute() -> TestResult {
    // Independent pair: (inputs(T1) U outputs(T1)) ∩ inputs(T2) == ∅ and symmetrically.
    let t1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(3)], "left")?;
    let t2 = Transition::try_atomic(t(2), vec![dep_un(p(2))], vec![p(3), p(4)], "right")?;
    let net = PetriNet::try_new(vec![p(1), p(2), p(3), p(4)], vec![t1, t2])?;

    let mut m0 = Marking::empty();
    m0.push(p(1), ColoredToken::new(1u32, 1u32, g(1)));
    m0.push(p(2), ColoredToken::new(2u32, 2u32, g(1)));
    let out_a = ColoredToken::new(10u32, 10u32, g(1));
    let out_b = ColoredToken::new(20u32, 20u32, g(1));

    let ab = net.fire(net.fire(&m0, t(1), &[0], &out_a)?.marking(), t(2), &[0], &out_b)?;
    let ba = net.fire(net.fire(&m0, t(2), &[0], &out_b)?.marking(), t(1), &[0], &out_a)?;

    assert_eq!(ab.marking(), ba.marking());
    for place in [p(1), p(2), p(3), p(4)] {
        assert_eq!(ab.marking().count_at(place), ba.marking().count_at(place));
    }

    // Cross-writing input-disjoint pair: A reads P1 and writes 10 to P2; B reads P2 (holding 20).
    let t_a = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "write_p2")?;
    let t_b = Transition::try_atomic(t(2), vec![dep_un(p(2))], vec![p(3)], "read_p2")?;
    let cross_net = PetriNet::try_new(vec![p(1), p(2), p(3)], vec![t_a, t_b])?;

    let input_a = ColoredToken::new(1u32, 1u32, g(1));
    let existing_b = ColoredToken::new(20u32, 20u32, g(1));
    let emitted_a = ColoredToken::new(10u32, 10u32, g(1));
    let emitted_b = ColoredToken::new(30u32, 30u32, g(1));

    let mut cross_m0 = Marking::empty();
    cross_m0.push(p(1), input_a);
    cross_m0.push(p(2), existing_b);

    // Fixed saved index [0] diverges on token identity because canonical insertion shifts 20 -> index 1.
    let fixed_ab = cross_net.fire(
        cross_net.fire(&cross_m0, t(1), &[0], &emitted_a)?.marking(),
        t(2),
        &[0],
        &emitted_b,
    )?;
    let fixed_ba = cross_net.fire(
        cross_net.fire(&cross_m0, t(2), &[0], &emitted_b)?.marking(),
        t(1),
        &[0],
        &emitted_a,
    )?;
    assert_eq!(fixed_ab.marking().tokens_at(p(2)), &[existing_b]);
    assert_eq!(fixed_ba.marking().tokens_at(p(2)), &[emitted_a]);
    assert_ne!(fixed_ab.marking(), fixed_ba.marking());
    for place in [p(1), p(2), p(3)] {
        assert_eq!(fixed_ab.marking().count_at(place), fixed_ba.marking().count_at(place));
    }

    // Re-selecting existing_b by value commutes to identical canonical Markings in both orders.
    let after_a = cross_net.fire(&cross_m0, t(1), &[0], &emitted_a)?;
    let idx_b_after_a = after_a
        .marking()
        .tokens_at(p(2))
        .iter()
        .position(|tok| *tok == existing_b)
        .ok_or("existing_b missing after firing A")?;
    let val_ab = cross_net.fire(after_a.marking(), t(2), &[idx_b_after_a], &emitted_b)?;

    let idx_b_initial = cross_m0
        .tokens_at(p(2))
        .iter()
        .position(|tok| *tok == existing_b)
        .ok_or("existing_b missing in initial marking")?;
    let after_b = cross_net.fire(&cross_m0, t(2), &[idx_b_initial], &emitted_b)?;
    let val_ba = cross_net.fire(after_b.marking(), t(1), &[0], &emitted_a)?;

    assert_eq!(val_ab.marking(), val_ba.marking());
    assert_eq!(val_ab.consumed(), &[existing_b]);
    assert_eq!(after_b.consumed(), &[existing_b]);

    // Guarded cross-write: writing a smaller token with a different guard breaks index-0 matching,
    // while value-selected firing and multiset counts still commute identically.
    let guarded_net = PetriNet::try_new(
        vec![p(1), p(2), p(3)],
        vec![
            Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "write_p2")?,
            Transition::try_atomic(
                t(2),
                vec![InputPort::dependency(p(2), Some(g(1)))],
                vec![p(3)],
                "read_p2_g1",
            )?,
        ],
    )?;
    let smaller_g2 = ColoredToken::new(10u32, 10u32, g(2));
    let after_g_a = guarded_net.fire(&cross_m0, t(1), &[0], &smaller_g2)?;
    assert_eq!(
        guarded_net.fire(after_g_a.marking(), t(2), &[0], &emitted_b),
        Err(FireError::GuardMismatch { place: p(2), port_index: 0 })
    );
    let idx_g_b = after_g_a
        .marking()
        .tokens_at(p(2))
        .iter()
        .position(|tok| *tok == existing_b)
        .ok_or("existing_b missing after guarded cross-write")?;
    let g_ab = guarded_net.fire(after_g_a.marking(), t(2), &[idx_g_b], &emitted_b)?;
    let g_ba = guarded_net.fire(
        guarded_net.fire(&cross_m0, t(2), &[0], &emitted_b)?.marking(),
        t(1),
        &[0],
        &smaller_g2,
    )?;
    assert_eq!(g_ab.marking(), g_ba.marking());
    Ok(())
}

mod fire {
    mod proptests {
        use super::super::*;

        proptest! {
                    #[test]
                    fn prop_fire_preserves_multiset_counts_and_disjoint_commutation(
                n1 in 1usize..=5,
                n2 in 1usize..=5,
                n3 in 0usize..=4,
                idx1_raw in 0usize..=10,
                idx2_raw in 0usize..=10,
            ) {
                let t1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(3)], "a");
                let t2 = Transition::try_atomic(t(2), vec![dep_un(p(2))], vec![p(3), p(4)], "b");
                prop_assert!(t1.is_ok() && t2.is_ok());
                if let (Ok(t1), Ok(t2)) = (t1, t2)
                    && let Ok(net) = PetriNet::try_new(vec![p(1), p(2), p(3), p(4)], vec![t1, t2])
                {
                    let mut m = Marking::empty();
                    for k in 0..n1 {
                        m.push(p(1), ColoredToken::new(k, 1u8, g(1)));
                    }
                    for k in 0..n2 {
                        m.push(p(2), ColoredToken::new(k, 2u8, g(1)));
                    }
                    for k in 0..n3 {
                        m.push(p(3), ColoredToken::new(k, 3u8, g(1)));
                    }
                    let i1 = idx1_raw % n1;
                    let i2 = idx2_raw % n2;
                    let prod_a = ColoredToken::new(100usize, 10u8, g(1));
                    let prod_b = ColoredToken::new(200usize, 20u8, g(1));

                    let m_a = net.fire(&m, t(1), &[i1], &prod_a);
                    prop_assert!(m_a.is_ok());
                    let m_b = net.fire(&m, t(2), &[i2], &prod_b);
                    prop_assert!(m_b.is_ok());
                    if let (Ok(fa), Ok(fb)) = (m_a, m_b) {
                        prop_assert_eq!(fa.marking().count_at(p(1)), n1 - 1);
                        prop_assert_eq!(fa.marking().count_at(p(3)), n3 + 1);
                        let fab = net.fire(fa.marking(), t(2), &[i2], &prod_b);
                        let fba = net.fire(fb.marking(), t(1), &[i1], &prod_a);
                        prop_assert!(fab.is_ok() && fba.is_ok());
                        if let (Ok(ab), Ok(ba)) = (fab, fba) {
                            prop_assert_eq!(ab.marking(), ba.marking());
                            for place in [p(1), p(2), p(3), p(4)] {
                                prop_assert_eq!(ab.marking().count_at(place), ba.marking().count_at(place));
                            }
                        }
                    }
                }
            }

            #[test]
            fn prop_fire_value_selected_commutes_under_cross_write(
                p1_vals in prop::collection::vec(1u32..=100, 1..=5),
                p2_vals in prop::collection::vec(1u32..=100, 1..=5),
                a_out_val in 1u32..=100,
                b_out_val in 1u32..=100,
                pick_a_raw in 0usize..=10,
                pick_b_raw in 0usize..=10,
            ) {
                let t_a = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "write_p2");
                let t_b = Transition::try_atomic(t(2), vec![dep_un(p(2))], vec![p(3)], "read_p2");
                if let (Ok(t_a), Ok(t_b)) = (t_a, t_b)
                    && let Ok(net) = PetriNet::try_new(vec![p(1), p(2), p(3)], vec![t_a, t_b])
                {
                    let mut m = Marking::empty();
                    for &v in &p1_vals {
                        m.push(p(1), ColoredToken::new(v, v, g(1)));
                    }
                    for &v in &p2_vals {
                        m.push(p(2), ColoredToken::new(v, v, g(1)));
                    }
                    let target_a = m.tokens_at(p(1))[pick_a_raw % m.count_at(p(1))];
                    let target_b = m.tokens_at(p(2))[pick_b_raw % m.count_at(p(2))];
                    let prod_a = ColoredToken::new(a_out_val, a_out_val, g(1));
                    let prod_b = ColoredToken::new(b_out_val, b_out_val, g(1));

                    let idx_a0 = m.tokens_at(p(1)).iter().position(|tok| *tok == target_a);
                    let idx_b0 = m.tokens_at(p(2)).iter().position(|tok| *tok == target_b);
                    if let (Some(ia0), Some(ib0)) = (idx_a0, idx_b0)
                        && let (Ok(fa), Ok(fb)) =
                            (net.fire(&m, t(1), &[ia0], &prod_a), net.fire(&m, t(2), &[ib0], &prod_b))
                    {
                        let ib1 = fa.marking().tokens_at(p(2)).iter().position(|tok| *tok == target_b);
                        let ia1 = fb.marking().tokens_at(p(1)).iter().position(|tok| *tok == target_a);
                        prop_assert!(ib1.is_some() && ia1.is_some());
                        if let (Some(ib1), Some(ia1)) = (ib1, ia1) {
                            let ab = net.fire(fa.marking(), t(2), &[ib1], &prod_b);
                            let ba = net.fire(fb.marking(), t(1), &[ia1], &prod_a);
                            prop_assert!(ab.is_ok() && ba.is_ok());
                            if let (Ok(ab), Ok(ba)) = (ab, ba) {
                                prop_assert_eq!(ab.marking(), ba.marking());
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Scenario `@PETRI-11`: `Splice` installs a child `WorkflowNet` with fresh IDs and preserves invariants.
#[test]
fn petri_11_splice_installs_child_workflow_and_preserves_invariants() -> TestResult {
    // Parent: P1 --T1(g1)--> P2 --T3--> P3 (exit); P1 --T2(g2)--> P4 (terminal).
    let pt1 = Transition::try_atomic(
        t(1),
        vec![InputPort::dependency(p(1), Some(g(1)))],
        vec![p(2)],
        "p1",
    )?;
    let pt2 =
        Transition::try_atomic(t(2), vec![InputPort::control(p(1), Some(g(2)))], vec![p(4)], "p2")?;
    let pt3 = Transition::try_atomic(t(3), vec![dep_un(p(2))], vec![p(3)], "p3")?;
    let parent_net = PetriNet::try_new(vec![p(1), p(2), p(3), p(4)], vec![pt1, pt2.clone(), pt3])?;
    let parent = WorkflowNet::try_new(parent_net, p(1), p(3), vec![p(4)])?;

    // Child (intentionally reusing PlaceId 1..=4 and TransitionId 1..=3 to prove collision-free remapping!):
    // P1 --T1--> P2; P2 --T2(g1)--> P3 (exit); P2 --T3(g2)--> P4 (child terminal).
    let ct1 = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "c1")?;
    let ct2 = Transition::try_atomic(
        t(2),
        vec![InputPort::dependency(p(2), Some(g(1)))],
        vec![p(3)],
        "c2",
    )?;
    let ct3 =
        Transition::try_atomic(t(3), vec![InputPort::control(p(2), Some(g(2)))], vec![p(4)], "c3")?;
    let child_net = PetriNet::try_new(vec![p(1), p(2), p(3), p(4)], vec![ct1, ct2, ct3])?;
    let child = WorkflowNet::try_new(child_net, p(1), p(3), vec![p(4)])?;

    let spliced = parent.splice(t(1), &child)?;
    let spliced_entry = spliced.spliced_entry();
    assert_eq!(spliced.place_map().get(&p(1)), Some(&spliced_entry));
    assert_eq!(spliced.place_map().len(), 3);
    assert_eq!(spliced.transition_map().len(), 3);

    // Every allocated fresh place and transition ID is disjoint from parent IDs.
    for &fresh_p in spliced.place_map().values() {
        assert!(!parent.net().has_place(fresh_p));
    }
    for &fresh_t in spliced.transition_map().values() {
        assert!(parent.net().transition(fresh_t).is_none());
    }

    let wf = spliced.workflow();
    // Target T1 now writes to spliced_entry; sibling T2 is untouched.
    assert_eq!(wf.net().transition(t(1)).map(Transition::outputs), Some(&[spliced_entry][..]));
    assert_eq!(wf.net().transition(t(2)), Some(&pt2));

    // Re-validate independently through `PetriNet::try_new` + `WorkflowNet::try_new`!
    let re_net = PetriNet::try_new(wf.net().places().to_vec(), wf.net().transitions().to_vec())?;
    let re_wf = WorkflowNet::try_new(re_net, wf.entry(), wf.exit(), wf.terminals().to_vec())?;
    assert_eq!(&re_wf, wf);

    // Execute end-to-end firing through T1 -> spliced child -> T3 -> exit!
    let tok_g1 = ColoredToken::new(1u32, 1u32, g(1));
    let m0 = wf.initial_marking(tok_g1);
    let m1 = wf.fire(&m0, t(1), &[0], &tok_g1)?.into_parts().0;
    assert_eq!(m1.count_at(spliced_entry), 1);

    let mapped_ct1 = spliced.transition_map().get(&t(1)).copied().unwrap_or(t(1));
    let mapped_ct2 = spliced.transition_map().get(&t(2)).copied().unwrap_or(t(2));
    let m2 = wf.fire(&m1, mapped_ct1, &[0], &tok_g1)?.into_parts().0;
    let m3 = wf.fire(&m2, mapped_ct2, &[0], &tok_g1)?.into_parts().0;
    assert_eq!(m3.count_at(p(2)), 1);
    let m4 = wf.fire(&m3, t(3), &[0], &tok_g1)?.into_parts().0;
    assert_eq!(m4.count_at(wf.exit()), 1);

    // Verify `into_parts` and `into_workflow` accessors.
    let wf_clone = spliced.clone().into_workflow();
    let (wf_parts, se, pm, tm) = spliced.into_parts();
    assert_eq!(wf_parts, wf_clone);
    assert_eq!(se, spliced_entry);
    assert_eq!(pm.len(), 3);
    assert_eq!(tm.len(), 3);
    Ok(())
}

/// Scenario `@PETRI-12`: `Splice` rejects unknown targets, bound overflows, and `Terminal` in-degree violations.
#[test]
fn petri_12_splice_rejects_invalid_cases() -> TestResult {
    let simple_wf = || -> Result<WorkflowNet<&'static str>, Box<dyn Error>> {
        let tr = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "x")?;
        let net = PetriNet::try_new(vec![p(1), p(2)], vec![tr])?;
        Ok(WorkflowNet::try_new(net, p(1), p(2), vec![])?)
    };

    // UnknownTargetTransition
    let err_unknown = simple_wf()?.splice(t(99), &simple_wf()?);
    assert_eq!(err_unknown, Err(SpliceError::UnknownTargetTransition(t(99))));
    assert!(SpliceError::UnknownTargetTransition(t(99)).to_string().contains("not declared"));

    // TerminalInDegreeExceeded: parent T2 writes to Terminal P3; child has 2 writers to child.exit.
    let pt1 = Transition::try_atomic(
        t(1),
        vec![InputPort::dependency(p(1), Some(g(1)))],
        vec![p(2)],
        "ok",
    )?;
    let pt2 = Transition::try_atomic(
        t(2),
        vec![InputPort::control(p(1), Some(g(2)))],
        vec![p(3)],
        "term",
    )?;
    let p_net = PetriNet::try_new(vec![p(1), p(2), p(3)], vec![pt1, pt2])?;
    let p_wf = WorkflowNet::try_new(p_net, p(1), p(2), vec![p(3)])?;

    let ct1 = Transition::try_atomic(
        t(1),
        vec![InputPort::dependency(p(1), Some(g(1)))],
        vec![p(2)],
        "c1",
    )?;
    let ct2 = Transition::try_atomic(
        t(2),
        vec![InputPort::dependency(p(1), Some(g(2)))],
        vec![p(2)],
        "c2",
    )?;
    let c_net = PetriNet::try_new(vec![p(1), p(2)], vec![ct1, ct2])?;
    let c_wf = WorkflowNet::try_new(c_net, p(1), p(2), vec![])?;

    let err_term = p_wf.splice(t(2), &c_wf);
    assert_eq!(err_term, Err(SpliceError::TerminalInDegreeExceeded { place: p(3), in_degree: 2 }));
    assert!(
        SpliceError::TerminalInDegreeExceeded { place: p(3), in_degree: 2 }
            .to_string()
            .contains("in-degree 2")
    );

    // Splicing onto a parent Terminal SUCCEEDS when child.exit has exact in-degree 1.
    let ok_term = p_wf.splice(t(2), &simple_wf()?)?;
    assert!(ok_term.workflow().is_terminal(p(3)));
    Ok(())
}

/// Scenario `@PETRI-12` (part 2): `Splice` rejects place, transition, and output bound overflows.
#[test]
fn petri_12_splice_rejects_bound_overflows() -> TestResult {
    let simple_wf = || -> Result<WorkflowNet<&'static str>, Box<dyn Error>> {
        let tr = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "x")?;
        let net = PetriNet::try_new(vec![p(1), p(2)], vec![tr])?;
        Ok(WorkflowNet::try_new(net, p(1), p(2), vec![])?)
    };

    // OutputPortLimitExceeded: parent T1 has 40 outputs, child T1 writes child.exit twice -> 80 > 64.
    let big_outs: Vec<PlaceId> = (2..=41).map(p).collect();
    let mut big_places = vec![p(1)];
    big_places.extend_from_slice(&big_outs);
    let mut big_transitions =
        vec![Transition::try_atomic(t(1), vec![dep_un(p(1))], big_outs, "fan")?];
    let join_inputs: Vec<InputPort> = (2..=41).map(|i| dep_un(p(i))).collect();
    big_places.push(p(42));
    big_transitions.push(Transition::try_atomic(t(2), join_inputs, vec![p(42)], "join")?);
    let big_parent =
        WorkflowNet::try_new(PetriNet::try_new(big_places, big_transitions)?, p(1), p(42), vec![])?;

    let double_exit_child_tr =
        Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2), p(2)], "dup_exit")?;
    let double_exit_child = WorkflowNet::try_new(
        PetriNet::try_new(vec![p(1), p(2)], vec![double_exit_child_tr])?,
        p(1),
        p(2),
        vec![],
    )?;
    let err_out = big_parent.splice(t(1), &double_exit_child);
    assert_eq!(
        err_out,
        Err(SpliceError::OutputPortLimitExceeded {
            transition: t(1),
            count: 80,
            max: MAX_OUTPUT_PLACES,
        })
    );
    assert!(
        SpliceError::OutputPortLimitExceeded {
            transition: t(1),
            count: 80,
            max: MAX_OUTPUT_PLACES,
        }
        .to_string()
        .contains("output count 80")
    );

    // PlaceLimitExceeded: build a chain with MAX_PLACES places and splice a 2-place child.
    let chain_places: Vec<PlaceId> =
        (1..=u16::try_from(MAX_PLACES).unwrap_or(u16::MAX)).map(p).collect();
    let chain_transitions: Vec<Transition<&str>> = (1..u16::try_from(MAX_PLACES)
        .unwrap_or(u16::MAX))
        .filter_map(|i| Transition::try_atomic(t(i), vec![dep_un(p(i))], vec![p(i + 1)], "s").ok())
        .collect();
    let max_place_wf = WorkflowNet::try_new(
        PetriNet::try_new(chain_places, chain_transitions)?,
        p(1),
        p(u16::try_from(MAX_PLACES)?),
        vec![],
    )?;
    let err_places = max_place_wf.splice(t(1), &simple_wf()?);
    assert_eq!(
        err_places,
        Err(SpliceError::PlaceLimitExceeded { total: MAX_PLACES + 1, max: MAX_PLACES })
    );
    assert!(
        SpliceError::PlaceLimitExceeded { total: MAX_PLACES + 1, max: MAX_PLACES }
            .to_string()
            .contains("spliced place count")
    );

    // TransitionLimitExceeded: 2 places with MAX_TRANSITIONS guarded branches, splice 1-transition child.
    let many_tr: Vec<Transition<&str>> = (1..=u16::try_from(MAX_TRANSITIONS).unwrap_or(u16::MAX))
        .filter_map(|i| {
            Transition::try_atomic(
                t(i),
                vec![InputPort::dependency(p(1), Some(g(i)))],
                vec![p(2)],
                "b",
            )
            .ok()
        })
        .collect();
    let max_tr_wf =
        WorkflowNet::try_new(PetriNet::try_new(vec![p(1), p(2)], many_tr)?, p(1), p(2), vec![])?;
    let err_tr = max_tr_wf.splice(t(1), &simple_wf()?);
    assert_eq!(
        err_tr,
        Err(SpliceError::TransitionLimitExceeded {
            total: MAX_TRANSITIONS + 1,
            max: MAX_TRANSITIONS,
        })
    );
    assert!(
        SpliceError::TransitionLimitExceeded { total: MAX_TRANSITIONS + 1, max: MAX_TRANSITIONS }
            .to_string()
            .contains("spliced transition count")
    );
    Ok(())
}

#[test]
fn transition_enforces_max_composite_depth() -> TestResult {
    let mut current: WorkflowNet<u16> = {
        let tr = Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], 1_u16)?;
        WorkflowNet::try_new(PetriNet::try_new(vec![p(1), p(2)], vec![tr])?, p(1), p(2), vec![])?
    };
    assert_eq!(current.composite_depth(), 0);

    for expected_depth in 1..=MAX_COMPOSITE_DEPTH {
        let tr = Transition::try_composite(t(1), vec![dep_un(p(1))], vec![p(2)], current)?;
        current = WorkflowNet::try_new(
            PetriNet::try_new(vec![p(1), p(2)], vec![tr])?,
            p(1),
            p(2),
            vec![],
        )?;
        assert_eq!(current.composite_depth(), expected_depth);
    }

    // Wrapping one level deeper fails closed with CompositeDepthExceeded.
    let too_deep = Transition::try_composite(t(1), vec![dep_un(p(1))], vec![p(2)], current);
    assert_eq!(
        too_deep,
        Err(TransitionError::CompositeDepthExceeded {
            depth: MAX_COMPOSITE_DEPTH + 1,
            max: MAX_COMPOSITE_DEPTH,
        })
    );
    if let Err(err) = too_deep {
        assert!(err.to_string().contains("composite workflow nesting depth"));
    }
    Ok(())
}

/// Bound to `spec/features/petri.feature` (`@PETRI-13`).
#[test]
fn petri_13_splice_isolated_preserves_target_outputs_and_isolates_repeated_splices() -> TestResult {
    let parent_net = PetriNet::try_new(
        vec![p(1), p(2), p(3)],
        vec![
            Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "target".to_owned())?,
            Transition::try_atomic(t(2), vec![dep_un(p(2))], vec![p(3)], "downstream".to_owned())?,
        ],
    )?;
    let parent = WorkflowNet::try_new(parent_net, p(1), p(3), vec![])?;

    let c1 = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "c1".to_owned())?],
        )?,
        p(1),
        p(2),
        vec![],
    )?;
    let c2 = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "c2".to_owned())?],
        )?,
        p(1),
        p(2),
        vec![],
    )?;

    let first = parent.splice_isolated(t(1), &c1)?;
    assert_eq!(parent.net().transition(t(1)).map(Transition::outputs), Some(&[p(2)][..]));
    assert_eq!(first.target_outputs(), &[p(2)]);
    let c1_tr = first.transition_map()[&t(1)];
    assert_eq!(
        first.workflow().net().transition(c1_tr).map(Transition::outputs),
        Some(&[first.spliced_exit()][..])
    );
    assert_ne!(first.spliced_entry(), p(2));
    assert_workflow_valid_and_terminal_in_degree_one(&parent)?;
    assert_workflow_valid_and_terminal_in_degree_one(first.workflow())?;
    #[cfg(feature = "serde")]
    {
        assert_workflow_serde_roundtrip(&parent)?;
        assert_workflow_serde_roundtrip(first.workflow())?;
    }

    let second_reservation = SpliceReservation::for_siblings([first.workflow()]);
    let second =
        parent.splice_isolated_with_reservation(t(1), &c2, &[p(2)], &second_reservation)?;
    assert_eq!(parent.net().transition(t(1)).map(Transition::outputs), Some(&[p(2)][..]));
    assert_eq!(second.target_outputs(), &[p(2)]);
    let c2_tr = second.transition_map()[&t(1)];
    assert_ne!(c1_tr, c2_tr);
    assert_ne!(first.spliced_entry(), second.spliced_entry());
    assert_ne!(first.spliced_exit(), second.spliced_exit());
    assert!(!first.workflow().net().has_place(second.spliced_entry()));
    assert!(!first.workflow().net().has_place(second.spliced_exit()));
    assert_workflow_valid_and_terminal_in_degree_one(second.workflow())?;
    #[cfg(feature = "serde")]
    assert_workflow_serde_roundtrip(second.workflow())?;

    // Check `into_workflow` and `into_parts` accessors on `IsolatedSplice`.
    let expected_wf = first.workflow().clone();
    let expected_map = first.place_map().clone();
    let (wf_parts, outs_parts, pmap_parts, tmap_parts) = first.clone().into_parts();
    assert_eq!(wf_parts, expected_wf);
    assert_eq!(outs_parts, vec![p(2)]);
    assert_eq!(pmap_parts, expected_map);
    assert_eq!(tmap_parts[&t(1)], c1_tr);
    assert_eq!(first.into_workflow(), expected_wf);

    assert_terminal_target_isolated_splices_valid(&c1, &c2)?;

    // An invalid target still fails closed with a matching SpliceError.
    assert_eq!(
        parent.splice_isolated(t(99), &c1),
        Err(SpliceError::UnknownTargetTransition(t(99)))
    );
    assert_eq!(
        parent.splice_isolated_with_reservation(t(99), &c1, &[p(2)], &SpliceReservation::empty()),
        Err(SpliceError::UnknownTargetTransition(t(99)))
    );
    Ok(())
}

fn assert_invalid_isolated_target_outputs_rejected(
    term_parent: &WorkflowNet<String, GuardTag>,
    c1: &WorkflowNet<String, GuardTag>,
) {
    assert_eq!(
        term_parent.splice_isolated_with_reservation(
            t(2),
            c1,
            &[p(3), p(3)],
            &SpliceReservation::empty()
        ),
        Err(SpliceError::TerminalInDegreeExceeded { place: p(3), in_degree: 2 })
    );
    assert_eq!(
        term_parent.splice_isolated_with_reservation(t(2), c1, &[], &SpliceReservation::empty()),
        Err(SpliceError::EmptyTargetOutputs)
    );
    assert!(SpliceError::EmptyTargetOutputs.to_string().contains("at least one place"));
    assert_eq!(
        term_parent.splice_isolated_with_reservation(
            t(2),
            c1,
            &[p(99)],
            &SpliceReservation::empty()
        ),
        Err(SpliceError::UnknownTargetOutputPlace(p(99)))
    );
    assert!(SpliceError::UnknownTargetOutputPlace(p(99)).to_string().contains("99"));
    assert_eq!(
        term_parent.splice_isolated_with_reservation(
            t(2),
            c1,
            &[p(1)],
            &SpliceReservation::empty()
        ),
        Err(SpliceError::TargetOutputTargetsEntry(p(1)))
    );
    assert!(SpliceError::TargetOutputTargetsEntry(p(1)).to_string().contains("entry"));
}

fn assert_terminal_target_isolated_splices_valid(
    c1: &WorkflowNet<String, GuardTag>,
    c2: &WorkflowNet<String, GuardTag>,
) -> TestResult {
    let term_parent = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2), p(3)],
            vec![
                Transition::try_atomic(
                    t(1),
                    vec![InputPort::dependency(p(1), Some(g(1)))],
                    vec![p(2)],
                    "main".to_owned(),
                )?,
                Transition::try_atomic(
                    t(2),
                    vec![InputPort::dependency(p(1), Some(g(2)))],
                    vec![p(3)],
                    "side".to_owned(),
                )?,
            ],
        )?,
        p(1),
        p(2),
        vec![p(3)],
    )?;
    let two_writer_child = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![
                Transition::try_atomic(
                    t(1),
                    vec![InputPort::dependency(p(1), Some(g(1)))],
                    vec![p(2)],
                    "a".to_owned(),
                )?,
                Transition::try_atomic(
                    t(2),
                    vec![InputPort::dependency(p(1), Some(g(2)))],
                    vec![p(2)],
                    "b".to_owned(),
                )?,
            ],
        )?,
        p(1),
        p(2),
        vec![],
    )?;
    assert_eq!(
        term_parent.splice_isolated(t(2), &two_writer_child),
        Err(SpliceError::TerminalInDegreeExceeded { place: p(3), in_degree: 2 })
    );
    assert_invalid_isolated_target_outputs_rejected(&term_parent, c1);
    let term_iso_1 = term_parent.splice_isolated(t(2), c1)?;
    let term_res = SpliceReservation::for_siblings([term_iso_1.workflow()]);
    let term_iso_2 = term_parent.splice_isolated_with_reservation(t(2), c2, &[p(3)], &term_res)?;
    assert_eq!(term_iso_1.target_outputs(), &[p(3)]);
    assert_eq!(term_iso_2.target_outputs(), &[p(3)]);
    assert_workflow_valid_and_terminal_in_degree_one(&term_parent)?;
    assert_workflow_valid_and_terminal_in_degree_one(term_iso_1.workflow())?;
    assert_workflow_valid_and_terminal_in_degree_one(term_iso_2.workflow())?;
    #[cfg(feature = "serde")]
    {
        assert_workflow_serde_roundtrip(&term_parent)?;
        assert_workflow_serde_roundtrip(term_iso_1.workflow())?;
        assert_workflow_serde_roundtrip(term_iso_2.workflow())?;
    }
    Ok(())
}

mod splice {
    mod proptests {
        use super::super::*;

        proptest! {
                    #[test]
                    fn prop_splice_preserves_validity_and_disjoint_ids(
                parent_base in 1u16..=500,
                child_base in 1u16..=500,
                target_is_terminal in any::<bool>(),
            ) {
                let p_in = p(parent_base);
                let p_mid = p(parent_base + 1);
                let p_out = p(parent_base + 2);
                let p_term = p(parent_base + 3);
                let c_in = p(child_base);
                let c_mid = p(child_base + 1);
                let c_out = p(child_base + 2);
                let c_term = p(child_base + 3);

                let ct1 = Transition::try_atomic(
                    t(child_base),
                    vec![dep_un(c_in)],
                    vec![c_mid, c_term],
                    "c1".to_owned(),
                );
                let ct2 = Transition::try_atomic(
                    t(child_base + 1),
                    vec![dep_un(c_mid)],
                    vec![c_out],
                    "c2".to_owned(),
                );
                let parent_wf = if target_is_terminal {
                    let pt1 = Transition::try_atomic(
                        t(parent_base),
                        vec![InputPort::dependency(p_in, Some(g(1)))],
                        vec![p_out],
                        "a".to_owned(),
                    );
                    let pt2 = Transition::try_atomic(
                        t(parent_base + 1),
                        vec![InputPort::dependency(p_in, Some(g(2)))],
                        vec![p_term],
                        "term".to_owned(),
                    );
                    pt1.ok()
                        .zip(pt2.ok())
                        .and_then(|(t1, t2)| PetriNet::try_new(vec![p_in, p_out, p_term], vec![t1, t2]).ok())
                        .and_then(|net| WorkflowNet::try_new(net, p_in, p_out, vec![p_term]).ok())
                } else {
                    let pt1 = Transition::try_atomic(
                        t(parent_base),
                        vec![dep_un(p_in)],
                        vec![p_mid],
                        "a".to_owned(),
                    );
                    let pt2 = Transition::try_atomic(
                        t(parent_base + 1),
                        vec![dep_un(p_mid)],
                        vec![p_out],
                        "b".to_owned(),
                    );
                    pt1.ok()
                        .zip(pt2.ok())
                        .and_then(|(t1, t2)| PetriNet::try_new(vec![p_in, p_mid, p_out], vec![t1, t2]).ok())
                        .and_then(|net| WorkflowNet::try_new(net, p_in, p_out, vec![]).ok())
                };
                let target_id = if target_is_terminal { t(parent_base + 1) } else { t(parent_base) };

                if let (Some(pwf), Ok(ct1), Ok(ct2)) = (parent_wf, ct1, ct2)
                    && let Ok(cnet) = PetriNet::try_new(vec![c_in, c_mid, c_out, c_term], vec![ct1, ct2])
                    && let Ok(cwf) = WorkflowNet::try_new(cnet, c_in, c_out, vec![c_term])
                {
                    let res = pwf.splice(target_id, &cwf);
                    prop_assert!(res.is_ok());
                    if let Ok(spliced) = res {
                        let wf = spliced.workflow();
                        for &fp in spliced.place_map().values() {
                            prop_assert!(!pwf.net().has_place(fp));
                        }
                        for &ft in spliced.transition_map().values() {
                            prop_assert!(pwf.net().transition(ft).is_none());
                        }
                        prop_assert!(assert_workflow_valid_and_terminal_in_degree_one(wf).is_ok());
                        #[cfg(feature = "serde")]
                        prop_assert!(assert_workflow_serde_roundtrip(wf).is_ok());
                    }
                }
            }

            #[test]
            fn prop_splice_isolated_preserves_target_outputs_and_disjoint_ids(
                parent_base in 1u16..=500,
                child_base in 1u16..=500,
                target_is_terminal in any::<bool>(),
            ) {
                let p_in = p(parent_base);
                let p_mid = p(parent_base + 1);
                let p_out = p(parent_base + 2);
                let p_term = p(parent_base + 3);
                let c_in = p(child_base);
                let c_out = p(child_base + 1);
                let c_term = p(child_base + 2);
                let ct1 = Transition::try_atomic(
                    t(child_base),
                    vec![dep_un(c_in)],
                    vec![c_out, c_term],
                    "c1".to_owned(),
                );
                let parent_wf = if target_is_terminal {
                    let pt1 = Transition::try_atomic(
                        t(parent_base),
                        vec![InputPort::dependency(p_in, Some(g(1)))],
                        vec![p_out],
                        "a".to_owned(),
                    );
                    let pt2 = Transition::try_atomic(
                        t(parent_base + 1),
                        vec![InputPort::dependency(p_in, Some(g(2)))],
                        vec![p_term],
                        "term".to_owned(),
                    );
                    pt1.ok()
                        .zip(pt2.ok())
                        .and_then(|(t1, t2)| PetriNet::try_new(vec![p_in, p_out, p_term], vec![t1, t2]).ok())
                        .and_then(|net| WorkflowNet::try_new(net, p_in, p_out, vec![p_term]).ok())
                } else {
                    let pt1 = Transition::try_atomic(
                        t(parent_base),
                        vec![dep_un(p_in)],
                        vec![p_mid],
                        "a".to_owned(),
                    );
                    let pt2 = Transition::try_atomic(
                        t(parent_base + 1),
                        vec![dep_un(p_mid)],
                        vec![p_out],
                        "b".to_owned(),
                    );
                    pt1.ok()
                        .zip(pt2.ok())
                        .and_then(|(t1, t2)| PetriNet::try_new(vec![p_in, p_mid, p_out], vec![t1, t2]).ok())
                        .and_then(|net| WorkflowNet::try_new(net, p_in, p_out, vec![]).ok())
                };
                let target_id = if target_is_terminal { t(parent_base + 1) } else { t(parent_base) };
                let expected_out = if target_is_terminal { p_term } else { p_mid };

                if let (Some(pwf), Ok(ct1)) = (parent_wf, ct1)
                    && let Ok(cnet) = PetriNet::try_new(vec![c_in, c_out, c_term], vec![ct1])
                    && let Ok(cwf) = WorkflowNet::try_new(cnet, c_in, c_out, vec![c_term])
                {
                    let first = pwf.splice_isolated(target_id, &cwf);
                    prop_assert!(first.is_ok());
                    if let Ok(s1) = first {
                        let res = SpliceReservation::for_siblings([s1.workflow()]);
                        let second = pwf.splice_isolated_with_reservation(
                            target_id,
                            &cwf,
                            &[expected_out],
                            &res,
                        );
                        prop_assert!(second.is_ok());
                        if let Ok(s2) = second {
                            prop_assert_eq!(s1.target_outputs(), &[expected_out]);
                            prop_assert_eq!(s2.target_outputs(), &[expected_out]);
                            prop_assert_ne!(s1.spliced_entry(), s2.spliced_entry());
                            prop_assert_ne!(s1.spliced_exit(), s2.spliced_exit());
                            let c1_tr = s1.transition_map()[&t(child_base)];
                            let c2_tr = s2.transition_map()[&t(child_base)];
                            prop_assert_ne!(c1_tr, c2_tr);
                            prop_assert!(assert_workflow_valid_and_terminal_in_degree_one(&pwf).is_ok());
                            prop_assert!(assert_workflow_valid_and_terminal_in_degree_one(s1.workflow()).is_ok());
                            prop_assert!(assert_workflow_valid_and_terminal_in_degree_one(s2.workflow()).is_ok());
                            #[cfg(feature = "serde")]
                            {
                                prop_assert!(assert_workflow_serde_roundtrip(&pwf).is_ok());
                                prop_assert!(assert_workflow_serde_roundtrip(s1.workflow()).is_ok());
                                prop_assert!(assert_workflow_serde_roundtrip(s2.workflow()).is_ok());
                            }
                        }
                    }
                }
            }
        }
    }
}

#[cfg(feature = "serde")]
#[test]
fn petri_serde_decoders_reject_positional_arrays_duplicates_and_unknown_fields() {
    // Positional JSON arrays must fail closed on every Petri struct type.
    assert!(serde_json::from_str::<InputPort<GuardTag>>(r#"[1,"dependency",1]"#).is_err());
    assert!(serde_json::from_str::<InputPort<Option<u8>>>(r#"[1,"dependency",null]"#).is_err());
    assert!(serde_json::from_str::<ColoredToken<u64, String, GuardTag>>(r#"[1,"ctx",1]"#).is_err());
    assert!(
        serde_json::from_str::<Transition<String, GuardTag>>(
            r#"[1,[{"place":1,"kind":"dependency"}],[2],{"Atomic":"work"}]"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<PetriNet<String, GuardTag>>(
            r#"[[1,2],[{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":"work"}}]]"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<WorkflowNet<String, GuardTag>>(
            r#"[{"places":[1,2],"transitions":[{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":"work"}}]},1,2,[]]"#
        )
        .is_err()
    );

    // Duplicate and unknown fields must fail closed on every Petri struct type.
    assert!(
        serde_json::from_str::<InputPort<GuardTag>>(r#"{"place":1,"place":1,"kind":"dependency"}"#)
            .is_err()
    );
    assert!(
        serde_json::from_str::<InputPort<GuardTag>>(
            r#"{"place":1,"kind":"dependency","guard":1,"guard":1}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<InputPort<GuardTag>>(r#"{"place":1,"kind":"dependency","extra":1}"#)
            .is_err()
    );
    assert!(
        serde_json::from_str::<ColoredToken<u64, String, GuardTag>>(
            r#"{"origin":1,"origin":1,"data":"x","tag":1}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<ColoredToken<u64, String, GuardTag>>(
            r#"{"origin":1,"data":"x","tag":1,"extra":true}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<Transition<String, GuardTag>>(
            r#"{"id":1,"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":"a"}}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<PetriNet<String, GuardTag>>(
            r#"{"places":[1,2],"places":[1,2],"transitions":[]}"#
        )
        .is_err()
    );
    assert!(
        serde_json::from_str::<WorkflowNet<String, GuardTag>>(
            r#"{"net":{"places":[1,2],"transitions":[{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":"a"}}]},"entry":1,"entry":1,"exit":2,"terminals":[]}"#
        )
        .is_err()
    );

    // Valid object wire form round-trips cleanly.
    let valid_wf = r#"{"net":{"places":[1,2],"transitions":[{"id":1,"inputs":[{"place":1,"kind":"dependency"}],"outputs":[2],"body":{"Atomic":"a"}}]},"entry":1,"exit":2,"terminals":[]}"#;
    assert!(serde_json::from_str::<WorkflowNet<String, GuardTag>>(valid_wf).is_ok());
}

fn assert_workflow_valid_and_terminal_in_degree_one<A: Clone + Eq + core::fmt::Debug>(
    wf: &WorkflowNet<A, GuardTag>,
) -> TestResult {
    let re_net = PetriNet::try_new(wf.net().places().to_vec(), wf.net().transitions().to_vec())?;
    let re_wf = WorkflowNet::try_new(re_net, wf.entry(), wf.exit(), wf.terminals().to_vec())?;
    assert_eq!(re_wf, *wf);
    for &term in wf.terminals() {
        let in_degree = wf
            .net()
            .transitions()
            .iter()
            .flat_map(|tr| tr.outputs().iter())
            .filter(|&&out| out == term)
            .count();
        assert_eq!(in_degree, 1, "terminal {} must have exact in-degree 1", term.as_inner());
    }
    Ok(())
}

#[cfg(feature = "serde")]
fn assert_workflow_serde_roundtrip(wf: &WorkflowNet<String, GuardTag>) -> TestResult {
    let json = serde_json::to_string(wf)?;
    let decoded: WorkflowNet<String, GuardTag> = serde_json::from_str(&json)?;
    assert_eq!(decoded, *wf);
    Ok(())
}

/// Linear net over places `first..first + places` and transitions `first_tr..`.
fn linear_workflow(
    first: u16,
    places: u16,
    first_tr: u16,
) -> Result<WorkflowNet<String, GuardTag>, Box<dyn std::error::Error>> {
    let ids: Vec<PlaceId> = (first..first + places).map(p).collect();
    let trs = ids
        .windows(2)
        .zip(first_tr..)
        .map(|(pair, tr)| {
            Transition::try_atomic(t(tr), vec![dep_un(pair[0])], vec![pair[1]], "s".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(WorkflowNet::try_new(PetriNet::try_new(ids, trs)?, p(first), p(first + places - 1), vec![])?)
}

#[test]
fn petri_splice_with_reservation_respects_reserved_ids_budgets_and_ancestor_terminals() -> TestResult
{
    let parent = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "p".to_owned())?],
        )?,
        p(1),
        p(2),
        vec![],
    )?;
    let child = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "c".to_owned())?],
        )?,
        p(1),
        p(2),
        vec![],
    )?;

    let sibling = linear_workflow(3, 2, 2)?;
    let reservation = SpliceReservation::for_siblings([&sibling]);
    assert_eq!(reservation.extra_terminal_targets(), &[]);

    let spliced = parent.splice_with_reservation(t(1), &child, &reservation)?;
    assert!(!sibling.net().has_place(spliced.spliced_entry()));
    assert!(sibling.net().transition(spliced.transition_map()[&t(1)]).is_none());
    assert_workflow_valid_and_terminal_in_degree_one(spliced.workflow())?;
    #[cfg(feature = "serde")]
    assert_workflow_serde_roundtrip(spliced.workflow())?;

    // Sibling places and transitions count toward MAX_PLACES and MAX_TRANSITIONS.
    let wide = linear_workflow(3, 1023, 2)?;
    let place_full = SpliceReservation::for_siblings([&wide]);
    assert_eq!(
        parent.splice_with_reservation(t(1), &child, &place_full),
        Err(SpliceError::PlaceLimitExceeded { total: MAX_PLACES + 1, max: MAX_PLACES })
    );
    let alternatives = (1u16..=1023)
        .map(|raw| {
            Transition::try_atomic(
                t(raw + 1),
                vec![InputPort::dependency(p(3), Some(g(raw)))],
                vec![p(4)],
                "s".to_owned(),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    let busy = WorkflowNet::try_new(
        PetriNet::try_new(vec![p(3), p(4)], alternatives)?,
        p(3),
        p(4),
        vec![],
    )?;
    let trans_full = SpliceReservation::for_siblings([&busy]);
    assert_eq!(
        parent.splice_with_reservation(t(1), &child, &trans_full),
        Err(SpliceError::TransitionLimitExceeded {
            total: MAX_TRANSITIONS + 1,
            max: MAX_TRANSITIONS,
        })
    );

    // Ancestor terminal target rejects child with exit in-degree != 1 when target writes parent.exit().
    let two_writer_child = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![
                Transition::try_atomic(
                    t(1),
                    vec![InputPort::dependency(p(1), Some(g(1)))],
                    vec![p(2)],
                    "c1".to_owned(),
                )?,
                Transition::try_atomic(
                    t(2),
                    vec![InputPort::dependency(p(1), Some(g(2)))],
                    vec![p(2)],
                    "c2".to_owned(),
                )?,
            ],
        )?,
        p(1),
        p(2),
        vec![],
    )?;
    let ancestor_term = [p(99)];
    let with_ancestor_term = SpliceReservation::empty().with_extra_terminal_targets(&ancestor_term);
    assert_eq!(with_ancestor_term.extra_terminal_targets(), &ancestor_term);
    assert_eq!(
        parent.splice_with_reservation(t(1), &two_writer_child, &with_ancestor_term),
        Err(SpliceError::TerminalInDegreeExceeded { place: p(99), in_degree: 2 })
    );
    let ok_ancestor = parent.splice_with_reservation(t(1), &child, &with_ancestor_term)?;
    assert_workflow_valid_and_terminal_in_degree_one(ok_ancestor.workflow())?;
    #[cfg(feature = "serde")]
    assert_workflow_serde_roundtrip(ok_ancestor.workflow())?;
    Ok(())
}

#[test]
fn petri_splice_with_reservation_enforces_transitive_fanout_and_exit_refs() -> TestResult {
    let parent = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "p".to_owned())?],
        )?,
        p(1),
        p(2),
        vec![],
    )?;
    let child = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![Transition::try_atomic(t(1), vec![dep_un(p(1))], vec![p(2)], "c".to_owned())?],
        )?,
        p(1),
        p(2),
        vec![],
    )?;

    // Transitive exit fan-out enforces MAX_OUTPUT_PLACES across nested continuations.
    assert_eq!(SpliceReservation::default().exit_output_fanout(), ExitOutputFanout::ONE);
    let double_exit_child = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![Transition::try_atomic(
                t(1),
                vec![dep_un(p(1))],
                vec![p(2), p(2)],
                "dup".to_owned(),
            )?],
        )?,
        p(1),
        p(2),
        vec![],
    )?;
    let fanout_40 =
        SpliceReservation::empty().with_exit_output_fanout(ExitOutputFanout::const_new::<40>());
    assert_eq!(fanout_40.exit_output_fanout(), ExitOutputFanout::const_new::<40>());
    assert_eq!(
        parent.splice_with_reservation(t(1), &double_exit_child, &fanout_40),
        Err(SpliceError::OutputPortLimitExceeded {
            transition: t(1),
            count: 80,
            max: MAX_OUTPUT_PLACES,
        })
    );

    // Repeated parent exit (2) * repeated child exit (33) = 66 > 64 must always be rejected
    // with minimum bounded ExitOutputFanout::ONE (zero fan-out is unrepresentable).
    let thirty_three_exit_child = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![Transition::try_atomic(
                t(1),
                vec![dep_un(p(1))],
                vec![p(2); 33],
                "many".to_owned(),
            )?],
        )?,
        p(1),
        p(2),
        vec![],
    )?;
    let double_exit_parent = WorkflowNet::try_new(
        PetriNet::try_new(
            vec![p(1), p(2)],
            vec![Transition::try_atomic(
                t(1),
                vec![dep_un(p(1))],
                vec![p(2), p(2)],
                "p2".to_owned(),
            )?],
        )?,
        p(1),
        p(2),
        vec![],
    )?;
    assert_eq!(
        double_exit_parent.splice_with_reservation(
            t(1),
            &thirty_three_exit_child,
            &SpliceReservation::empty(),
        ),
        Err(SpliceError::OutputPortLimitExceeded {
            transition: t(1),
            count: 66,
            max: MAX_OUTPUT_PLACES,
        })
    );

    // Multiple parent.exit() references on target also violate ancestor Terminal in-degree 1.
    let ancestor_term = [p(99)];
    let with_ancestor_term = SpliceReservation::empty().with_extra_terminal_targets(&ancestor_term);
    assert_eq!(
        double_exit_parent.splice_with_reservation(t(1), &child, &with_ancestor_term),
        Err(SpliceError::TerminalInDegreeExceeded { place: p(99), in_degree: 2 })
    );
    Ok(())
}
