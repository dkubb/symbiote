#[cfg(feature = "schemars")]
use alloc::borrow::Cow;
#[cfg(feature = "serde")]
use alloc::borrow::ToOwned;
#[cfg(any(feature = "serde", feature = "schemars"))]
use alloc::string::String;
use alloc::vec;
use proptest::prelude::*;
#[cfg(feature = "schemars")]
use schemars::JsonSchema;

use symbiote_petri::{
    GuardTag, InputPort, PetriNet, PlaceId, Transition, TransitionId, WorkflowNet, WorkflowNetError,
};

mod workflow_net {
    mod try_new {
        use super::super::*;

        proptest! {
                    #[test]
                    fn workflow_net_enforces_endpoints_terminals_reachability_equality_and_depth(
                label_a in "[a-z]{1,8}",
                label_b in "[a-z]{1,8}",
            ) {
                let p1 = PlaceId::const_new::<1>();
                let p2 = PlaceId::const_new::<2>();
                let p3 = PlaceId::const_new::<3>();
                let p4 = PlaceId::const_new::<4>();
                let p5 = PlaceId::const_new::<5>();
                let t1 = TransitionId::const_new::<1>();
                let t2 = TransitionId::const_new::<2>();
                let t3 = TransitionId::const_new::<3>();
                let g1 = GuardTag::const_new::<1>();
                let g2 = GuardTag::const_new::<2>();

                // Valid base net with terminal p3 and diamond/cycle reachability.
                if let (Ok(tr1), Ok(tr2), Ok(tr3)) = (
                    Transition::try_atomic(
                        t1,
                        vec![InputPort::dependency(p1, Some(g1))],
                        vec![p2, p3],
                        label_a.clone(),
                    ),
                    Transition::try_atomic(
                        t2,
                        vec![InputPort::dependency(p2, Some(g1))],
                        vec![p4],
                        label_b.clone(),
                    ),
                    Transition::try_atomic(
                        t3,
                        vec![InputPort::dependency(p2, Some(g2))],
                        vec![p2, p4],
                        label_a.clone(),
                    ),
                ) && let Ok(net) = PetriNet::try_new(vec![p1, p2, p3, p4], vec![tr1, tr2, tr3])
                {
                    let wf = WorkflowNet::try_new(net.clone(), p1, p4, vec![p3]);
                    prop_assert!(wf.is_ok());
                    if let Ok(wf) = wf {
                        prop_assert_eq!(wf.composite_depth(), 0);
                        prop_assert!(wf.is_terminal(p3));
                        prop_assert!(!wf.is_terminal(p4));
                        let dbg = alloc::format!("{wf:?}");
                        prop_assert!(!dbg.is_empty());
                        let init = wf.initial_marking(42u64);
                        prop_assert_eq!(init.tokens_at(p1), &[42u64]);

                        // PartialEq branches: same, diff terminals, diff net, diff endpoints.
                        prop_assert_eq!(&wf, &wf.clone());
                        if let Ok(tr_simple) = Transition::try_atomic(
                            t1,
                            vec![InputPort::dependency(p1, None)],
                            vec![p4],
                            label_a.clone(),
                        ) && let Ok(net_simple) = PetriNet::try_new(vec![p1, p4], vec![tr_simple])
                            && let Ok(wf_simple) = WorkflowNet::try_new(net_simple, p1, p4, vec![])
                        {
                            prop_assert_ne!(&wf, &wf_simple);
                            // Diff endpoints with same net shape (p1->p2 vs p2->p1).
                            if let (Ok(tr_rev), Ok(tr_same_net)) = (
                                Transition::try_atomic(
                                    t1,
                                    vec![InputPort::dependency(p4, None)],
                                    vec![p1],
                                    label_a.clone(),
                                ),
                                Transition::try_atomic(
                                    t1,
                                    vec![InputPort::dependency(p1, None)],
                                    vec![p4],
                                    label_a.clone(),
                                ),
                            ) && let (Ok(net_rev), Ok(net_same)) = (
                                PetriNet::try_new(vec![p1, p4], vec![tr_rev]),
                                PetriNet::try_new(vec![p1, p4], vec![tr_same_net]),
                            ) && let (Ok(wf_rev), Ok(wf_same)) = (
                                WorkflowNet::try_new(net_rev, p4, p1, vec![]),
                                WorkflowNet::try_new(net_same, p1, p4, vec![]),
                            ) {
                                prop_assert_eq!(&wf_simple, &wf_same);
                                prop_assert_ne!(&wf_simple, &wf_rev);
                            }
                            // Same net, diff endpoints (empty transitions with 2 places? no, unreachable).
                            // Same net, diff terminals (p3 as terminal vs not? p3 has no outgoing so must be terminal).
                            // Composite depth >= 1.
                            if let Ok(comp_tr) = Transition::try_composite(
                                t1,
                                vec![InputPort::dependency(p1, None)],
                                vec![p2],
                                wf_simple,
                            ) && let Ok(comp_net) = PetriNet::try_new(vec![p1, p2], vec![comp_tr])
                                && let Ok(comp_wf) = WorkflowNet::try_new(comp_net, p1, p2, vec![])
                            {
                                prop_assert_eq!(comp_wf.composite_depth(), 1);
                            }
                        }
                    }

                    // Same PetriNet with swapped exit/terminal roles and reordered terminal lists
                    // distinguish WorkflowNet equality on endpoints and terminals independently of net.
                    if let Ok(tr_fork) = Transition::try_atomic(
                        t1,
                        vec![InputPort::<GuardTag>::dependency(p1, None)],
                        vec![p2, p3, p4],
                        label_a.clone(),
                    ) && let Ok(net_fork) = PetriNet::try_new(vec![p1, p2, p3, p4], vec![tr_fork])
                        && let (Ok(wf_a), Ok(wf_swapped_exit), Ok(wf_reordered_terms)) = (
                            WorkflowNet::try_new(net_fork.clone(), p1, p2, vec![p3, p4]),
                            WorkflowNet::try_new(net_fork.clone(), p1, p3, vec![p2, p4]),
                            WorkflowNet::try_new(net_fork, p1, p2, vec![p4, p3]),
                        )
                    {
                        prop_assert_ne!(&wf_a, &wf_swapped_exit);
                        prop_assert_ne!(&wf_a, &wf_reordered_terms);
                    }

                    // Fork-join diamond visits the join transition from two distinct input places.
                    if let (Ok(tr_split), Ok(tr_join)) = (
                        Transition::try_atomic(
                            t1,
                            vec![InputPort::<GuardTag>::dependency(p1, None)],
                            vec![p2, p3],
                            label_a.clone(),
                        ),
                        Transition::try_atomic(
                            t2,
                            vec![
                                InputPort::<GuardTag>::dependency(p2, None),
                                InputPort::<GuardTag>::dependency(p3, None),
                            ],
                            vec![p4],
                            label_b.clone(),
                        ),
                    ) && let Ok(net_diamond) =
                        PetriNet::try_new(vec![p1, p2, p3, p4], vec![tr_split, tr_join])
                    {
                        prop_assert!(WorkflowNet::try_new(net_diamond, p1, p4, vec![]).is_ok());
                    }

                    // SameEntryAndExit.
                    prop_assert_eq!(
                        WorkflowNet::try_new(net.clone(), p1, p1, vec![]),
                        Err(WorkflowNetError::SameEntryAndExit(p1))
                    );
                    // UnknownEntryPlace.
                    prop_assert_eq!(
                        WorkflowNet::try_new(net.clone(), p5, p4, vec![]),
                        Err(WorkflowNetError::UnknownEntryPlace(p5))
                    );
                    // UnknownExitPlace.
                    prop_assert_eq!(
                        WorkflowNet::try_new(net.clone(), p1, p5, vec![]),
                        Err(WorkflowNetError::UnknownExitPlace(p5))
                    );
                    // EntryHasIncomingArc (p2 is written by t1).
                    prop_assert_eq!(
                        WorkflowNet::try_new(net.clone(), p2, p4, vec![]),
                        Err(WorkflowNetError::EntryHasIncomingArc { transition: t1 })
                    );
                    // ExitHasOutgoingArc (p2 is read by t2).
                    prop_assert_eq!(
                        WorkflowNet::try_new(net.clone(), p1, p2, vec![]),
                        Err(WorkflowNetError::ExitHasOutgoingArc { transition: t2 })
                    );
                    // DuplicateTerminal.
                    prop_assert_eq!(
                        WorkflowNet::try_new(net.clone(), p1, p4, vec![p3, p3]),
                        Err(WorkflowNetError::DuplicateTerminal(p3))
                    );
                    // UnknownTerminalPlace.
                    prop_assert_eq!(
                        WorkflowNet::try_new(net.clone(), p1, p4, vec![p5]),
                        Err(WorkflowNetError::UnknownTerminalPlace(p5))
                    );
                    // TerminalConflictsWithEndpoint (entry and exit).
                    prop_assert_eq!(
                        WorkflowNet::try_new(net.clone(), p1, p4, vec![p1]),
                        Err(WorkflowNetError::TerminalConflictsWithEndpoint(p1))
                    );
                    prop_assert_eq!(
                        WorkflowNet::try_new(net.clone(), p1, p4, vec![p4]),
                        Err(WorkflowNetError::TerminalConflictsWithEndpoint(p4))
                    );
                    // TerminalHasOutgoingArc (p2 is read by t2).
                    prop_assert_eq!(
                        WorkflowNet::try_new(net, p1, p4, vec![p2]),
                        Err(WorkflowNetError::TerminalHasOutgoingArc { place: p2, transition: t2 })
                    );
                }

                // TerminalInvalidInDegree (0 and 2).
                if let (Ok(tr1), Ok(tr2)) = (
                    Transition::try_atomic(t1, vec![InputPort::dependency(p1, Some(g1))], vec![p2, p3], label_a.clone()),
                    Transition::try_atomic(t2, vec![InputPort::dependency(p1, Some(g2))], vec![p2, p3], label_b.clone()),
                ) && let Ok(net_deg2) = PetriNet::try_new(vec![p1, p2, p3, p4], vec![tr1, tr2])
                {
                    prop_assert_eq!(
                        WorkflowNet::try_new(net_deg2.clone(), p1, p2, vec![p3]),
                        Err(WorkflowNetError::TerminalInvalidInDegree { place: p3, in_degree: 2 })
                    );
                    prop_assert_eq!(
                        WorkflowNet::try_new(net_deg2, p1, p2, vec![p4]),
                        Err(WorkflowNetError::TerminalInvalidInDegree { place: p4, in_degree: 0 })
                    );
                }

                // TerminalInvalidInDegree with zero transitions exercises empty occurrence count.
                let net_empty_trs =
                    PetriNet::<String, GuardTag>::try_new(vec![p1, p2, p3], vec![]).expect("valid net");
                prop_assert_eq!(
                    WorkflowNet::try_new(net_empty_trs, p1, p2, vec![p3]),
                    Err(WorkflowNetError::TerminalInvalidInDegree { place: p3, in_degree: 0 })
                );

                // UnreachablePlaceFromEntry.
                if let Ok(tr1) = Transition::try_atomic(
                    t1,
                    vec![InputPort::<GuardTag>::dependency(p1, None)],
                    vec![p2],
                    label_a.clone(),
                ) && let Ok(net_unreach) = PetriNet::try_new(vec![p1, p2, p3], vec![tr1])
                {
                    prop_assert_eq!(
                        WorkflowNet::try_new(net_unreach, p1, p2, vec![]),
                        Err(WorkflowNetError::UnreachablePlaceFromEntry(p3))
                    );
                }

                // PlaceCannotReachExitOrTerminal (dead-end place p3 without terminal declaration).
                if let Ok(tr1) = Transition::try_atomic(
                    t1,
                    vec![InputPort::<GuardTag>::dependency(p1, None)],
                    vec![p2, p3],
                    label_a.clone(),
                ) && let Ok(net_dead_place) = PetriNet::try_new(vec![p1, p2, p3], vec![tr1])
                {
                    prop_assert_eq!(
                        WorkflowNet::try_new(net_dead_place, p1, p2, vec![]),
                        Err(WorkflowNetError::PlaceCannotReachExitOrTerminal(p3))
                    );
                }

                // TransitionCannotReachExitOrTerminal (transition t2 reads p1, writes nothing).
                if let (Ok(tr1), Ok(tr2)) = (
                    Transition::try_atomic(t1, vec![InputPort::dependency(p1, Some(g1))], vec![p2], label_a),
                    Transition::try_atomic(t2, vec![InputPort::dependency(p1, Some(g2))], vec![], label_b),
                ) && let Ok(net_dead_tr) = PetriNet::try_new(vec![p1, p2], vec![tr1, tr2])
                {
                    prop_assert_eq!(
                        WorkflowNet::try_new(net_dead_tr, p1, p2, vec![]),
                        Err(WorkflowNetError::TransitionCannotReachExitOrTerminal(t2))
                    );
                }
            }
        }
    }

    #[cfg(feature = "schemars")]
    mod json_schema {
        use super::super::*;

        proptest! {
            #[test]
            fn exports_schema_with_expected_name(_dummy in 0u8..1) {
                prop_assert_eq!(
                    <WorkflowNet<String, GuardTag> as JsonSchema>::schema_name(),
                    "WorkflowNet"
                );
                let schema = schemars::schema_for!(WorkflowNet<String, GuardTag>).to_value();
                prop_assert!(schema.is_object());
            }
        }

        mod schema_id {
            use super::super::super::*;

            proptest! {
                #[test]
                fn injective_across_parameter_pairs(
                    a1 in 0u8..4,
                    g1 in 0u8..4,
                    a2 in 0u8..4,
                    g2 in 0u8..4,
                ) {
                    let id1 = pick_workflow_net_id(a1, g1);
                    let id2 = pick_workflow_net_id(a2, g2);
                    prop_assert_eq!(id1 == id2, (a1, g1) == (a2, g2));
                    prop_assert!(id1.starts_with("symbiote_petri::workflow::WorkflowNet<"));
                    prop_assert!(id1.contains(", "));
                    prop_assert!(id1.ends_with('>'));
                }
            }
        }
    }
}

#[cfg(feature = "serde")]
proptest! {
    #[test]
    fn workflow_net_serde_round_trips_and_rejects_malformed_wire_forms(
        label in "[a-z]{1,8}",
    ) {
        let net_json = alloc::format!(
            r#"{{"places":[1,2],"transitions":[{{"id":1,"inputs":[{{"place":1,"kind":"dependency"}}],"outputs":[2],"body":{{"Atomic":"{label}"}}}}]}}"#
        );
        let valid = alloc::format!(r#"{{"net":{net_json},"entry":1,"exit":2,"terminals":[]}}"#);
        let parsed = serde_json::from_str::<WorkflowNet<String, GuardTag>>(&valid);
        prop_assert!(parsed.is_ok());
        if let Ok(wf) = parsed {
            // PartialEq with distinct terminals / endpoints via WorkflowNet::from_spliced_parts isn't public,
            // verify round-trip equality directly.
            if let Ok(wire) = serde_json::to_string(&wf) {
                prop_assert_eq!(serde_json::from_str::<WorkflowNet<String, GuardTag>>(&wire).ok(), Some(wf));
            }
        }

        let invalid = [
            alloc::format!("[{net_json},1,2,[]]"),
            "{1: 2}".to_owned(),
            alloc::format!(r#"{{"net":{net_json},"net":{net_json},"entry":1,"exit":2,"terminals":[]}}"#),
            alloc::format!(r#"{{"net":{net_json},"entry":1,"entry":1,"exit":2,"terminals":[]}}"#),
            alloc::format!(r#"{{"net":{net_json},"entry":1,"exit":2,"exit":2,"terminals":[]}}"#),
            alloc::format!(r#"{{"net":{net_json},"entry":1,"exit":2,"terminals":[],"terminals":[]}}"#),
            alloc::format!(r#"{{"net":{net_json},"entry":1,"exit":2,"terminals":[],"extra":1}}"#),
            r#"{"entry":1,"exit":2,"terminals":[]}"#.to_owned(),
            alloc::format!(r#"{{"net":{net_json},"exit":2,"terminals":[]}}"#),
            alloc::format!(r#"{{"net":{net_json},"entry":1,"terminals":[]}}"#),
            alloc::format!(r#"{{"net":{net_json},"entry":1,"exit":2}}"#),
            r#"{"net":"bad","entry":1,"exit":2,"terminals":[]}"#.to_owned(),
            alloc::format!(r#"{{"net":{net_json},"entry":"bad","exit":2,"terminals":[]}}"#),
            alloc::format!(r#"{{"net":{net_json},"entry":1,"exit":"bad","terminals":[]}}"#),
            alloc::format!(r#"{{"net":{net_json},"entry":1,"exit":2,"terminals":"bad"}}"#),
            alloc::format!(r#"{{"net":{net_json},"entry":1,"exit":1,"terminals":[]}}"#),
        ];
        for bad in invalid {
            prop_assert!(serde_json::from_str::<WorkflowNet<String, GuardTag>>(&bad).is_err());
        }
    }
}

#[cfg(feature = "schemars")]
struct CommaAction;
#[cfg(feature = "schemars")]
impl JsonSchema for CommaAction {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("CommaAction")
    }
    fn schema_id() -> Cow<'static, str> {
        Cow::Borrowed("A, B")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

#[cfg(feature = "schemars")]
struct CommaGuard;
#[cfg(feature = "schemars")]
impl JsonSchema for CommaGuard {
    fn schema_name() -> Cow<'static, str> {
        Cow::Borrowed("CommaGuard")
    }
    fn schema_id() -> Cow<'static, str> {
        Cow::Borrowed("B, C")
    }
    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        u16::json_schema(generator)
    }
}

#[cfg(feature = "schemars")]
fn pick_workflow_net_id(action: u8, guard: u8) -> Cow<'static, str> {
    match (action % 4, guard % 4) {
        (0, 0) => <WorkflowNet<String, GuardTag> as JsonSchema>::schema_id(),
        (0, 1) => <WorkflowNet<String, u16> as JsonSchema>::schema_id(),
        (0, 2) => <WorkflowNet<String, bool> as JsonSchema>::schema_id(),
        (0, _) => <WorkflowNet<String, CommaGuard> as JsonSchema>::schema_id(),
        (1, 0) => <WorkflowNet<u16, GuardTag> as JsonSchema>::schema_id(),
        (1, 1) => <WorkflowNet<u16, u16> as JsonSchema>::schema_id(),
        (1, 2) => <WorkflowNet<u16, bool> as JsonSchema>::schema_id(),
        (1, _) => <WorkflowNet<u16, CommaGuard> as JsonSchema>::schema_id(),
        (2, 0) => <WorkflowNet<bool, GuardTag> as JsonSchema>::schema_id(),
        (2, 1) => <WorkflowNet<bool, u16> as JsonSchema>::schema_id(),
        (2, 2) => <WorkflowNet<bool, bool> as JsonSchema>::schema_id(),
        (2, _) => <WorkflowNet<bool, CommaGuard> as JsonSchema>::schema_id(),
        (_, 0) => <WorkflowNet<CommaAction, GuardTag> as JsonSchema>::schema_id(),
        (_, 1) => <WorkflowNet<CommaAction, u16> as JsonSchema>::schema_id(),
        (_, 2) => <WorkflowNet<CommaAction, bool> as JsonSchema>::schema_id(),
        (_, _) => <WorkflowNet<CommaAction, CommaGuard> as JsonSchema>::schema_id(),
    }
}
