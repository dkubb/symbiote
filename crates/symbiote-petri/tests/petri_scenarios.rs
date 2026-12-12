//! Behavioral scenario tests bound 1:1 to `spec/features/petri.feature`.

#![forbid(unsafe_code)]

use std::error::Error;

use symbiote_petri::{
    GuardTag, InputPort, MAX_INPUT_PORTS, MAX_OUTPUT_PLACES, MAX_PLACES, MAX_TRANSITIONS, PetriNet,
    PetriNetError, PlaceId, PortKind, Transition, TransitionBody, TransitionError, TransitionId,
    WorkflowNet, WorkflowNetError,
};

type TestResult = Result<(), Box<dyn Error>>;

fn p(raw: u16) -> PlaceId {
    PlaceId::try_new(raw).ok().unwrap_or(PlaceId::const_new::<1>())
}

fn t(raw: u16) -> TransitionId {
    TransitionId::try_new(raw).ok().unwrap_or(TransitionId::const_new::<1>())
}

fn g(raw: u16) -> GuardTag {
    GuardTag::try_new(raw).ok().unwrap_or(GuardTag::const_new::<1>())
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
        (1..=u16::try_from(MAX_PLACES + 1).unwrap_or(257)).map(p).collect();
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
        .unwrap_or(257))
        .filter_map(|i| {
            Transition::try_atomic(
                t(i),
                vec![InputPort::dependency(p(1), Some(g(i)))],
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
