use alloc::vec;
use alloc::vec::Vec;
use proptest::prelude::*;
use symbiote_petri::PortKind;

use super::{
    CompiledBudget, CompiledBudgetError, PETRI_MAX_INPUT_PORTS, PETRI_MAX_OUTPUT_PLACES,
    PETRI_MAX_PLACES, PETRI_MAX_TRANSITIONS, PlanTopology, classify_dependency_ports,
    compiled_net_budget, task_capability_raw,
};

mod compiled_budget {
    use super::*;

    mod try_new {
        use super::*;

        fn expected_counts_ok(places: usize, transitions: usize, fork: usize, join: usize) -> bool {
            if fork == 0 && join == 0 {
                transitions >= 1
                    && places > transitions
                    && places <= 2 + transitions * (transitions - 1) / 2
            } else if fork <= 1 && join <= 1 && transitions >= 4 && places >= transitions + 2 {
                let max_places = if fork == 1 && join == 1 {
                    let tasks = transitions - 2;
                    if tasks <= 3 { 2 + 2 * tasks } else { 4 + tasks * (tasks - 1) / 2 }
                } else {
                    let tasks = transitions - 1;
                    3 + tasks * (tasks - 1) / 2
                };
                places <= max_places
            } else {
                false
            }
        }

        proptest! {
            #[test]
            fn matches_bounds_and_requires_task_transition(
                places in prop_oneof![0usize..=16, (PETRI_MAX_PLACES - 8)..=(PETRI_MAX_PLACES + 4)],
                transitions in prop_oneof![0usize..=8, (PETRI_MAX_TRANSITIONS - 8)..=(PETRI_MAX_TRANSITIONS + 4)],
                fork in 0usize..=3,
                join in 0usize..=3,
            ) {
                let fields_ok = (2..=PETRI_MAX_PLACES).contains(&places)
                    && (1..=PETRI_MAX_TRANSITIONS).contains(&transitions)
                    && fork <= 1
                    && join <= 1;
                let has_task = fork + join < transitions;
                let counts_ok = expected_counts_ok(places, transitions, fork, join);
                let expected_ok = fields_ok && has_task && counts_ok;
                let res = CompiledBudget::try_new(places, transitions, fork, join);
                prop_assert_eq!(res.is_ok(), expected_ok);
                if fields_ok && !has_task {
                    prop_assert_eq!(res, Err(CompiledBudgetError::MissingTask));
                } else if fields_ok && !counts_ok {
                    prop_assert_eq!(res, Err(CompiledBudgetError::InconsistentCounts));
                }
            }

            #[test]
            fn enforces_missing_task_boundary_around_fork_plus_join(
                places in 2usize..=PETRI_MAX_PLACES,
                fork in 0usize..=1,
                join in 0usize..=1,
                delta in 0usize..=6,
            ) {
                let transitions = (fork + join + delta).max(1);
                let res = CompiledBudget::try_new(places, transitions, fork, join);
                let counts_ok = expected_counts_ok(places, transitions, fork, join);
                if transitions <= fork + join {
                    prop_assert_eq!(res, Err(CompiledBudgetError::MissingTask));
                } else if !counts_ok {
                    prop_assert_eq!(res, Err(CompiledBudgetError::InconsistentCounts));
                } else {
                    prop_assert!(res.is_ok());
                    if let Ok(budget) = res {
                        prop_assert_eq!(*budget.places(), places);
                        prop_assert_eq!(*budget.transitions(), transitions);
                        prop_assert_eq!(*budget.fork_transitions(), fork);
                        prop_assert_eq!(*budget.join_transitions(), join);
                        prop_assert_eq!(budget.has_fork(), fork == 1);
                        prop_assert_eq!(budget.has_join(), join == 1);
                    }
                }
            }
        }
    }
}

proptest! {
    #[test]
    fn budget_never_exceeds_petri_limits(
        tasks in prop_oneof![0usize..=64, (PETRI_MAX_TRANSITIONS - 16)..=PETRI_MAX_TRANSITIONS],
        edges in prop_oneof![0usize..=64, (PETRI_MAX_PLACES - 16)..=(PETRI_MAX_PLACES + 16)],
        roots in 0usize..=70,
        leaves in 0usize..=70,
        max_in in 0usize..=70,
        max_out in 0usize..=70,
    ) {
        if let Ok(topo) = PlanTopology::try_new(tasks, edges, roots, leaves, max_in, max_out) {
            if tasks == 0 {
                prop_assert_eq!(edges, 0);
                prop_assert_eq!(roots, 0);
                prop_assert_eq!(leaves, 0);
            } else if edges == 0 {
                prop_assert_eq!(roots, tasks);
                prop_assert_eq!(leaves, tasks);
            } else {
                prop_assert!(roots >= 1 && roots < tasks);
                prop_assert!(leaves >= 1 && leaves < tasks);
                prop_assert!(edges <= tasks * (tasks - 1) / 2);
            }
            if let Some(budget) = compiled_net_budget(topo) {
                prop_assert!(*budget.places() >= 2);
                prop_assert!(*budget.places() <= PETRI_MAX_PLACES);
                prop_assert!(*budget.transitions() >= 1);
                prop_assert!(*budget.transitions() <= PETRI_MAX_TRANSITIONS);
                prop_assert!(max_in <= PETRI_MAX_INPUT_PORTS);
                prop_assert!(max_out <= PETRI_MAX_OUTPUT_PLACES);
            }
        }
    }

    #[test]
    fn capability_mapping_is_strictly_increasing(
        i in 0usize..(PETRI_MAX_TRANSITIONS - 1),
        delta in 1usize..=PETRI_MAX_TRANSITIONS,
    ) {
        let j = i + delta;
        if j < PETRI_MAX_TRANSITIONS {
            let ci = task_capability_raw(i);
            let cj = task_capability_raw(j);
            prop_assert!(ci.is_some() && cj.is_some());
            prop_assert!(ci < cj);
        } else {
            prop_assert_eq!(task_capability_raw(j), None);
        }
    }
}

mod classify_dependency_ports {
    use super::*;

    fn reachability_matrix(n: usize, edges: &[(usize, usize)]) -> Vec<Vec<bool>> {
        let mut reach = vec![vec![false; n]; n];
        for &(u, v) in edges {
            reach[u][v] = true;
        }
        for mid in 0..n {
            for u in 0..mid {
                if reach[u][mid] {
                    for v in (mid + 1)..n {
                        if reach[mid][v] {
                            reach[u][v] = true;
                        }
                    }
                }
            }
        }
        reach
    }

    proptest! {
        #[test]
        fn preserves_reachability_and_retains_dependency_port_for_every_non_root(
            n in 1usize..=12,
            edge_mask in prop::collection::vec(any::<bool>(), 0..=66),
        ) {
            let mut edges = Vec::new();
            let mut bit = 0usize;
            for u in 0..n {
                for v in (u + 1)..n {
                    if bit < edge_mask.len() && edge_mask[bit] {
                        edges.push((u, v));
                    }
                    bit += 1;
                }
            }
            let classified = classify_dependency_ports(n, &edges);
            prop_assert!(classified.is_some());
            if let Some(ports) = classified {
                prop_assert_eq!(ports.len(), edges.len());
                let full_reach = reachability_matrix(n, &edges);
                let reduced_edges: Vec<(usize, usize)> = edges
                    .iter()
                    .copied()
                    .zip(ports.iter().copied())
                    .filter(|&(_, kind)| kind == PortKind::Dependency)
                    .map(|(edge, _)| edge)
                    .collect();
                let reduced_reach = reachability_matrix(n, &reduced_edges);
                prop_assert_eq!(reduced_reach, full_reach);

                for v in 0..n {
                    let has_incoming = edges.iter().any(|&(_, dst)| dst == v);
                    let has_dep = reduced_edges.iter().any(|&(_, dst)| dst == v);
                    prop_assert_eq!(has_dep, has_incoming);
                }
            }
        }

        #[test]
        fn rejects_out_of_bounds_node_count_and_non_topological_edges(
            extra in 1usize..=64,
            n in 1usize..=16,
            u in 0usize..20,
            v in 0usize..20,
        ) {
            prop_assert_eq!(
                classify_dependency_ports(PETRI_MAX_TRANSITIONS + extra, &[]),
                None
            );
            let valid = u < v && v < n;
            prop_assert_eq!(classify_dependency_ports(n, &[(u, v)]).is_some(), valid);
        }
    }
}

#[cfg(feature = "serde")]
mod model_serde {
    use super::*;

    struct CompactSer {
        fail_at: Option<usize>,
    }

    #[derive(Debug)]
    struct CompactSerErr;

    impl core::fmt::Display for CompactSerErr {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.write_str("compact ser error")
        }
    }

    impl core::error::Error for CompactSerErr {}

    impl serde::ser::Error for CompactSerErr {
        fn custom<T: core::fmt::Display>(_msg: T) -> Self {
            Self
        }
    }

    struct CompactSeq {
        fail_at: Option<usize>,
        count: usize,
    }

    impl serde::ser::SerializeSeq for CompactSeq {
        type Ok = usize;
        type Error = CompactSerErr;
        fn serialize_element<T: ?Sized + serde::Serialize>(
            &mut self,
            _v: &T,
        ) -> Result<(), Self::Error> {
            let idx = self.count;
            self.count += 1;
            if self.fail_at == Some(idx) { Err(CompactSerErr) } else { Ok(()) }
        }
        fn end(self) -> Result<Self::Ok, Self::Error> {
            if self.fail_at == Some(usize::MAX) { Err(CompactSerErr) } else { Ok(self.count) }
        }
    }

    impl serde::ser::SerializeTuple for CompactSeq {
        type Ok = usize;
        type Error = CompactSerErr;
        fn serialize_element<T: ?Sized + serde::Serialize>(
            &mut self,
            v: &T,
        ) -> Result<(), Self::Error> {
            serde::ser::SerializeSeq::serialize_element(self, v)
        }
        fn end(self) -> Result<Self::Ok, Self::Error> {
            serde::ser::SerializeSeq::end(self)
        }
    }

    impl serde::ser::SerializeTupleStruct for CompactSeq {
        type Ok = usize;
        type Error = CompactSerErr;
        fn serialize_field<T: ?Sized + serde::Serialize>(
            &mut self,
            v: &T,
        ) -> Result<(), Self::Error> {
            serde::ser::SerializeSeq::serialize_element(self, v)
        }
        fn end(self) -> Result<Self::Ok, Self::Error> {
            serde::ser::SerializeSeq::end(self)
        }
    }

    impl serde::ser::SerializeStruct for CompactSeq {
        type Ok = usize;
        type Error = CompactSerErr;
        fn serialize_field<T: ?Sized + serde::Serialize>(
            &mut self,
            _k: &'static str,
            v: &T,
        ) -> Result<(), Self::Error> {
            serde::ser::SerializeSeq::serialize_element(self, v)
        }
        fn end(self) -> Result<Self::Ok, Self::Error> {
            serde::ser::SerializeSeq::end(self)
        }
    }

    impl serde::ser::Serializer for CompactSer {
        type Ok = usize;
        type Error = CompactSerErr;
        type SerializeSeq = CompactSeq;
        type SerializeTuple = CompactSeq;
        type SerializeTupleStruct = CompactSeq;
        type SerializeTupleVariant = serde::ser::Impossible<usize, CompactSerErr>;
        type SerializeMap = serde::ser::Impossible<usize, CompactSerErr>;
        type SerializeStruct = CompactSeq;
        type SerializeStructVariant = serde::ser::Impossible<usize, CompactSerErr>;
        fn is_human_readable(&self) -> bool {
            false
        }
        fn serialize_bool(self, _: bool) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_i8(self, _: i8) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_i16(self, _: i16) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_i32(self, _: i32) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_i64(self, _: i64) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_u8(self, _: u8) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_u16(self, _: u16) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_u32(self, _: u32) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_u64(self, _: u64) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_f32(self, _: f32) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_f64(self, _: f64) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_char(self, _: char) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_str(self, _: &str) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_bytes(self, _: &[u8]) -> Result<usize, CompactSerErr> {
            Ok(1)
        }
        fn serialize_none(self) -> Result<usize, CompactSerErr> {
            Ok(0)
        }
        fn serialize_some<T: ?Sized + serde::Serialize>(
            self,
            v: &T,
        ) -> Result<usize, CompactSerErr> {
            v.serialize(self)
        }
        fn serialize_unit(self) -> Result<usize, CompactSerErr> {
            Ok(0)
        }
        fn serialize_unit_struct(self, _: &'static str) -> Result<usize, CompactSerErr> {
            Ok(0)
        }
        fn serialize_unit_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
        ) -> Result<usize, CompactSerErr> {
            Ok(0)
        }
        fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(
            self,
            _: &'static str,
            v: &T,
        ) -> Result<usize, CompactSerErr> {
            v.serialize(self)
        }
        fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: &T,
        ) -> Result<usize, CompactSerErr> {
            Err(CompactSerErr)
        }
        fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, CompactSerErr> {
            Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
        }
        fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, CompactSerErr> {
            Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
        }
        fn serialize_tuple_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleStruct, CompactSerErr> {
            Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
        }
        fn serialize_tuple_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeTupleVariant, CompactSerErr> {
            Err(CompactSerErr)
        }
        fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, CompactSerErr> {
            Err(CompactSerErr)
        }
        fn serialize_struct(
            self,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStruct, CompactSerErr> {
            if self.fail_at == Some(999) {
                Err(CompactSerErr)
            } else {
                Ok(CompactSeq { fail_at: self.fail_at, count: 0 })
            }
        }
        fn serialize_struct_variant(
            self,
            _: &'static str,
            _: u32,
            _: &'static str,
            _: usize,
        ) -> Result<Self::SerializeStructVariant, CompactSerErr> {
            Err(CompactSerErr)
        }
    }

    proptest! {
        #[test]
        fn plan_topology_and_compiled_budget_round_trip_and_reject_invalid_json(
            tasks in 1usize..=8,
            edges in 0usize..=12,
        ) {
            // Build a valid edgeless topology (roots == leaves == tasks).
            let topo = PlanTopology::try_new(tasks, 0, tasks, tasks, 0, 0);
            prop_assert!(topo.is_ok());
            if let Ok(topo) = topo {
                let encoded = serde_json::to_string(&topo);
                prop_assert!(encoded.is_ok());
                if let Ok(json) = encoded {
                    let decoded = serde_json::from_str::<PlanTopology>(&json).ok();
                    prop_assert_eq!(decoded, Some(topo));
                }
                let t_c = serde::Serialize::serialize(&topo, CompactSer { fail_at: None }).ok();
                prop_assert_eq!(t_c, Some(6));
                for fail in [0, 1, 2, 3, 4, 5, 999, usize::MAX] {
                    let err = serde::Serialize::serialize(&topo, CompactSer { fail_at: Some(fail) });
                    prop_assert!(err.is_err());
                }
                let budget = compiled_net_budget(topo);
                prop_assert_eq!(budget.is_some(), (1..=64).contains(&tasks));
                if let Some(budget) = budget {
                    let b_enc = serde_json::to_string(&budget);
                    prop_assert!(b_enc.is_ok());
                    if let Ok(b_json) = b_enc {
                        let b_dec = serde_json::from_str::<CompiledBudget>(&b_json).ok();
                        prop_assert_eq!(b_dec, Some(budget));
                    }
                    let b_c = serde::Serialize::serialize(&budget, CompactSer { fail_at: None }).ok();
                    prop_assert_eq!(b_c, Some(4));
                    for fail in [0, 1, 2, 3, 999, usize::MAX] {
                        let err = serde::Serialize::serialize(
                            &budget,
                            CompactSer { fail_at: Some(fail) },
                        );
                        prop_assert!(err.is_err());
                    }
                    let ticks = budget.worst_case_clean_ticks();
                    prop_assert!(ticks <= crate::proofs::MAX_COMPILED_PLAN_TICKS);
                }
            }
            let bad_topo = alloc::format!(
                "{{\"tasks\":0,\"edges\":{},\"roots\":0,\"leaves\":0,\"max_in_degree\":0,\"max_out_degree\":0}}",
                edges.max(1)
            );
            prop_assert!(serde_json::from_str::<PlanTopology>(&bad_topo).is_err());
            let bad_budget = "{\"places\":2,\"transitions\":1,\"fork_transitions\":1,\"join_transitions\":0}";
            prop_assert!(serde_json::from_str::<CompiledBudget>(bad_budget).is_err());
        }
    }
}

mod gate_loop_and_topology_bounds {
    use super::*;

    proptest! {
        #[test]
        fn gate_loop_helpers_and_topology_bounds_agree_with_spec(
            idx in 0usize..=1025,
            tag_raw in 1u16..=4,
        ) {
            prop_assert_eq!(
                crate::proofs::gate_capability_raw(idx).is_some(),
                idx < PETRI_MAX_TRANSITIONS
            );
            prop_assert_eq!(
                crate::proofs::gate_pass_capability_raw(idx).is_some(),
                idx < PETRI_MAX_TRANSITIONS
            );
            prop_assert_eq!(crate::proofs::gate_capability_raw(PETRI_MAX_TRANSITIONS), None);
            prop_assert_eq!(crate::proofs::gate_pass_capability_raw(PETRI_MAX_TRANSITIONS), None);

            let Some(tag) = symbiote_petri::GuardTag::try_from_u16(tag_raw) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid guard tag"));
            };
            let Ok(att) = crate::domain::TaskAttempt::try_new(
                crate::domain::TaskTryNumber::FIRST,
                crate::domain::MaxTaskTries::DEFAULT,
            ) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid default attempt"));
            };
            let Ok(final_att) = crate::domain::TaskAttempt::try_new(
                crate::domain::TaskTryNumber::FIRST,
                crate::domain::MaxTaskTries::ONE,
            ) else {
                return Err(proptest::test_runner::TestCaseError::fail("valid final attempt"));
            };
            let expected_work = if tag_raw == crate::proofs::PLAN_WORK_DONE_GUARD_RAW {
                crate::proofs::WorkOutcomeDecision::RouteToGate
            } else {
                crate::proofs::WorkOutcomeDecision::HaltWithoutGate
            };
            prop_assert_eq!(crate::proofs::classify_work_transition_outcome(tag), expected_work);
            let expected_gate = if tag_raw == crate::proofs::PLAN_GATE_PASS_GUARD_RAW {
                crate::proofs::GateRouteDecision::AdvanceToTaskExit
            } else if tag_raw == crate::proofs::PLAN_GATE_FAIL_GUARD_RAW {
                crate::proofs::GateRouteDecision::RetryNextAttempt(
                    crate::domain::TaskTryNumber::const_new::<2>(),
                )
            } else {
                crate::proofs::GateRouteDecision::HaltUnmatched
            };
            prop_assert_eq!(
                crate::proofs::classify_gate_transition_outcome(att, tag),
                expected_gate
            );
            let expected_final_gate = if tag_raw == crate::proofs::PLAN_GATE_PASS_GUARD_RAW {
                crate::proofs::GateRouteDecision::AdvanceToTaskExit
            } else if tag_raw == crate::proofs::PLAN_GATE_FAIL_GUARD_RAW {
                crate::proofs::GateRouteDecision::HaltExhausted
            } else {
                crate::proofs::GateRouteDecision::HaltUnmatched
            };
            prop_assert_eq!(
                crate::proofs::classify_gate_transition_outcome(final_att, tag),
                expected_final_gate
            );
            for (t, e, r, l, mi, mo) in [
                (0, 1, 0, 0, 0, 0),
                (0, 0, 1, 0, 0, 0),
                (0, 0, 0, 1, 0, 0),
                (0, 0, 0, 0, 1, 0),
                (0, 0, 0, 0, 0, 1),
                (2, 0, 1, 2, 0, 0),
                (2, 0, 2, 1, 0, 0),
                (2, 0, 2, 2, 1, 0),
                (2, 0, 2, 2, 0, 1),
                (3, 2, 1, 1, 0, 1),
                (3, 2, 1, 1, 3, 1),
                (4, 1, 1, 1, 2, 1),
                (3, 2, 1, 1, 1, 3),
                (4, 1, 1, 1, 1, 2),
                (4, 2, 1, 1, 1, 1),
                (4, 3, 1, 2, 2, 1),
                (4, 3, 2, 1, 1, 2),
                (4, 3, 1, 1, 2, 3),
                (4, 3, 1, 1, 3, 2),
                (5, 2, 3, 1, 1, 1),
                (5, 4, 2, 2, 2, 1),
            ] {
                prop_assert!(PlanTopology::try_new(t, e, r, l, mi, mo).is_err());
            }
            let high_in = PlanTopology::try_new(66, 65, 65, 1, 65, 1);
            prop_assert!(high_in.is_ok());
            if let Ok(high_in) = high_in {
                prop_assert_eq!(compiled_net_budget(high_in), None);
            }
            let high_out = PlanTopology::try_new(66, 65, 1, 65, 1, 65);
            prop_assert!(high_out.is_ok());
            if let Ok(high_out) = high_out {
                prop_assert_eq!(compiled_net_budget(high_out), None);
            }
            prop_assert!(!crate::is_topologically_ordered(&[0, 1], &[(2, 1)]));
            prop_assert!(!crate::is_topologically_ordered(&[0, 1], &[(0, 2)]));
            prop_assert!(!crate::is_topologically_ordered(&[1, 0, 2], &[(0, 1), (1, 2)]));
            prop_assert!(
                crate::net_size::GateLoopNetSize::try_new(
                    10,
                    0,
                    65,
                    1,
                    crate::domain::MaxTaskTries::ONE
                )
                .is_err()
            );
            prop_assert!(
                crate::net_size::GateLoopNetSize::try_new(
                    10,
                    0,
                    1,
                    65,
                    crate::domain::MaxTaskTries::ONE
                )
                .is_err()
            );
            prop_assert!(
                crate::net_size::GateLoopNetSize::try_new(
                    100,
                    900,
                    1,
                    1,
                    crate::domain::MaxTaskTries::ONE
                )
                .is_err()
            );
        }
    }
}

mod test_support {
    pub(super) fn oracle_is_safe_unicode_scalar(ch: char) -> bool {
        !ch.is_control()
            && !matches!(
                ch,
                '\u{061C}'
                    | '\u{200E}'
                    | '\u{200F}'
                    | '\u{2028}'..='\u{202E}'
                    | '\u{2066}'..='\u{2069}'
            )
    }

    pub(super) fn oracle_is_safe_unicode_line_bytes(bytes: &[u8]) -> bool {
        core::str::from_utf8(bytes).is_ok_and(|s| s.chars().all(oracle_is_safe_unicode_scalar))
    }
}

use test_support::{oracle_is_safe_unicode_line_bytes, oracle_is_safe_unicode_scalar};

mod is_safe_unicode_line_bytes {
    use super::*;
    use crate::proofs::is_safe_unicode_line_bytes;

    proptest! {
        #[test]
        fn matches_utf8_and_scalar_oracle_on_arbitrary_bytes_and_boundaries(
            raw in prop::collection::vec(any::<u8>(), 0..=16),
            unicode in any::<alloc::string::String>(),
            boundary_idx in 0usize..64,
        ) {
            prop_assert_eq!(
                is_safe_unicode_line_bytes(&raw),
                oracle_is_safe_unicode_line_bytes(&raw)
            );
            prop_assert_eq!(
                is_safe_unicode_line_bytes(unicode.as_bytes()),
                oracle_is_safe_unicode_line_bytes(unicode.as_bytes())
            );
            let boundaries: &[&[u8]] = &[
                b"",
                b" ",
                b"~",
                &[0x00],
                &[0x1F],
                &[0x7F],
                &[0x0A, 0x80],
                &[0x7F, 0x80],
                &[0x80],
                &[0xC0, 0xAF],
                &[0xC1, 0xBF],
                &[0xC2],
                &[b'a', 0xC3],
                &[0xC3, 0x7F],
                &[0xC3, 0xC0],
                &[0xC2, 0x80],
                &[0xC2, 0x85],
                &[0xC2, 0x9F],
                &[0xC2, 0xA0],
                &[0xC3, 0x80],
                &[0xC3, 0x9C],
                &[0xC3, 0xBF],
                &[0xD8, 0x9B],
                &[0xD8, 0x9C],
                &[0xD8, 0x9D],
                &[0xDF, 0xBF],
                &[0xE0],
                &[0xE0, 0xA0],
                &[b'a', 0xE2, 0x80],
                &[0xE1, 0x7F, 0x80],
                &[0xE1, 0xC0, 0x80],
                &[0xE1, 0x80, 0x7F],
                &[0xE1, 0x80, 0xC0],
                &[0xE0, 0x9F, 0xBF],
                &[0xE0, 0xA0, 0x80],
                &[0xE1, 0x80, 0x80],
                &[0xE2, 0x80, 0x8D],
                &[0xE2, 0x80, 0x8E],
                &[0xE2, 0x80, 0x8F],
                &[0xE2, 0x80, 0x90],
                &[0xE2, 0x80, 0xA7],
                &[0xE2, 0x80, 0xA8],
                &[0xE2, 0x80, 0xAE],
                &[0xE2, 0x80, 0xAF],
                &[0xE2, 0x81, 0xA5],
                &[0xE2, 0x81, 0xA6],
                &[0xE2, 0x81, 0xA9],
                &[0xE2, 0x81, 0xAA],
                &[0xE2, 0x82, 0x8E],
                &[0xE2, 0x82, 0xA6],
                &[0xE3, 0x80, 0x8E],
                &[0xE3, 0x81, 0xA6],
                &[0xEC, 0xA0, 0x80],
                &[0xED, 0x9F, 0xBF],
                &[0xED, 0xA0, 0x80],
                &[0xED, 0xBF, 0xBF],
                &[0xEE, 0x80, 0x80],
                &[0xEF, 0xBF, 0xBF],
                &[0xF0],
                &[0xF0, 0x90],
                &[0xF0, 0x90, 0x80],
                &[b'a', 0xF0, 0x90, 0x80],
                &[0xF0, 0x7F, 0x80, 0x80],
                &[0xF0, 0x90, 0x7F, 0x80],
                &[0xF0, 0x90, 0x80, 0x7F],
                &[0xF0, 0x90, 0x80, 0xC0],
                &[0xF0, 0x8F, 0xBF, 0xBF],
                &[0xF0, 0x90, 0x80, 0x80],
                &[0xF1, 0x80, 0x80, 0x80],
                &[0xF3, 0x90, 0x80, 0x80],
                &[0xF4, 0x8F, 0xBF, 0xBF],
                &[0xF4, 0x90, 0x80, 0x80],
                &[0xF5, 0x80, 0x80, 0x80],
                &[0xF8],
            ];
            for sample in boundaries {
                prop_assert_eq!(
                    is_safe_unicode_line_bytes(sample),
                    oracle_is_safe_unicode_line_bytes(sample)
                );
            }
            let pick = boundaries[boundary_idx % boundaries.len()];
            prop_assert_eq!(
                is_safe_unicode_line_bytes(pick),
                oracle_is_safe_unicode_line_bytes(pick)
            );
        }
    }
}

mod is_safe_unicode_line {
    use super::*;
    use crate::proofs::is_safe_unicode_line;

    proptest! {
        #[test]
        fn matches_char_oracle_on_arbitrary_strings_and_all_unsafe_classes(
            s in any::<alloc::string::String>(),
            ch in any::<char>(),
        ) {
            prop_assert_eq!(is_safe_unicode_line(&s), s.chars().all(oracle_is_safe_unicode_scalar));
            let single = alloc::format!("{ch}");
            prop_assert_eq!(is_safe_unicode_line(&single), oracle_is_safe_unicode_scalar(ch));
            for forbidden in [
                '\0', '\t', '\n', '\r', '\x1f', '\x7f', '\u{0080}', '\u{0085}', '\u{009f}',
                '\u{061c}', '\u{200e}', '\u{200f}', '\u{2028}', '\u{2029}', '\u{202a}', '\u{202e}',
                '\u{2066}', '\u{2069}',
            ] {
                let bad = alloc::format!("a{forbidden}b");
                prop_assert!(!is_safe_unicode_line(&bad));
            }
            prop_assert!(is_safe_unicode_line("Größe prüfen — 日本語 😀"));
        }
    }
}
