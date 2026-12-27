use proptest::prelude::*;

use super::{SeedDimension, SimRng, SimSeed, SimulationSeedTriple};

mod simulation_seed_triple {
    use super::*;

    proptest! {
        #[test]
        fn single_seed_derivation_and_dimension_updates_preserve_isolation(
            raw in any::<u64>(),
            w in any::<u64>(),
            s in any::<u64>(),
            f in any::<u64>(),
            replacement in any::<u64>(),
        ) {
            let derived = SimulationSeedTriple::from_single_seed(raw);
            prop_assert_eq!(derived, SimulationSeedTriple::from(SimSeed(raw)));

            let triple = SimulationSeedTriple::new(w, s, f);
            for &dim in SeedDimension::members() {
                let updated = triple.with_dimension(dim, replacement);
                prop_assert_eq!(updated.dimension_value(dim), replacement);
                for &other in SeedDimension::members() {
                    if other != dim {
                        prop_assert_eq!(updated.dimension_value(other), triple.dimension_value(other));
                    }
                }
                if let Some(next) = triple.shrink_step(dim) {
                    prop_assert!(triple.dimension_value(dim) > 0);
                    prop_assert!(next.strictly_dominates_smaller(triple));
                } else {
                    prop_assert_eq!(triple.dimension_value(dim), 0);
                }
            }
            for cand in triple.shrink_candidates() {
                prop_assert!(cand.strictly_dominates_smaller(triple));
            }
            // Zero-dimension triple yields no shrink candidates; Display formats all 3 streams;
            // workflow_rng/schedule_rng/fault_rng and advance match component seeds.
            prop_assert_eq!(
                SimulationSeedTriple::new(0, 0, 0).shrink_step(SeedDimension::Workflow),
                None
            );
            let base = SimulationSeedTriple::new(10, 1, 7);
            prop_assert!(!base.strictly_dominates_smaller(base));
            prop_assert!(!SimulationSeedTriple::new(11, 0, 0).strictly_dominates_smaller(base));
            prop_assert!(!SimulationSeedTriple::new(10, 2, 0).strictly_dominates_smaller(base));
            prop_assert!(!SimulationSeedTriple::new(10, 1, 8).strictly_dominates_smaller(base));
            prop_assert!(SimulationSeedTriple::new(0, 0, 0).shrink_candidates().is_empty());
            prop_assert_eq!(
                SimulationSeedTriple::new(1, 0, 0).shrink_candidates(),
                vec![SimulationSeedTriple::new(0, 0, 0)],
            );
            prop_assert_eq!(triple.to_string(), format!("(workflow={w}, schedule={s}, fault={f})"));
            prop_assert_eq!(triple.workflow_rng().state(), SimRng::from_u64(w).state());
            prop_assert_eq!(triple.schedule_rng().state(), SimRng::from_u64(s).state());
            prop_assert_eq!(triple.fault_rng().state(), SimRng::from_u64(f).state());
            let adv = triple.advance(1);
            prop_assert_eq!(*adv.workflow_seed(), w.wrapping_add(1));
            prop_assert_eq!(*adv.schedule_seed(), s.wrapping_add(1));
            prop_assert_eq!(*adv.fault_seed(), f.wrapping_add(1));

            // JSON + compact Serialize coverage for #[verin::model] SimulationSeedTriple.
            let json = serde_json::to_string(&triple);
            prop_assert!(json.is_ok());
            if let Ok(json_str) = json {
                prop_assert_eq!(serde_json::from_str::<SimulationSeedTriple>(&json_str).ok(), Some(triple));
            }
            {
                struct CompactTripleSer {
                    fail_at: Option<usize>,
                    step: usize,
                }
                impl serde::ser::SerializeTupleStruct for &mut CompactTripleSer {
                    type Ok = ();
                    type Error = serde::de::value::Error;
                    fn serialize_field<T: ?Sized + serde::Serialize>(&mut self, _v: &T) -> Result<(), Self::Error> {
                        if self.fail_at == Some(self.step) {
                            return Err(serde::ser::Error::custom("fail"));
                        }
                        self.step += 1;
                        Ok(())
                    }
                    fn end(self) -> Result<(), Self::Error> {
                        if self.fail_at == Some(usize::MAX) {
                            return Err(serde::ser::Error::custom("end"));
                        }
                        Ok(())
                    }
                }
                impl serde::ser::SerializeStruct for &mut CompactTripleSer {
                    type Ok = ();
                    type Error = serde::de::value::Error;
                    fn serialize_field<T: ?Sized + serde::Serialize>(&mut self, _k: &'static str, _v: &T) -> Result<(), Self::Error> {
                        if self.fail_at == Some(self.step) {
                            return Err(serde::ser::Error::custom("fail"));
                        }
                        self.step += 1;
                        Ok(())
                    }
                    fn end(self) -> Result<(), Self::Error> {
                        if self.fail_at == Some(usize::MAX) {
                            return Err(serde::ser::Error::custom("end"));
                        }
                        Ok(())
                    }
                }
                impl serde::Serializer for &mut CompactTripleSer {
                    type Ok = ();
                    type Error = serde::de::value::Error;
                    type SerializeSeq = serde::ser::Impossible<(), Self::Error>;
                    type SerializeTuple = serde::ser::Impossible<(), Self::Error>;
                    type SerializeTupleStruct = Self;
                    type SerializeTupleVariant = serde::ser::Impossible<(), Self::Error>;
                    type SerializeMap = serde::ser::Impossible<(), Self::Error>;
                    type SerializeStruct = Self;
                    type SerializeStructVariant = serde::ser::Impossible<(), Self::Error>;
                    fn is_human_readable(&self) -> bool { false }
                    fn serialize_bool(self, _: bool) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_i8(self, _: i8) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_i16(self, _: i16) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_i32(self, _: i32) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_i64(self, _: i64) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_u8(self, _: u8) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_u16(self, _: u16) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_u32(self, _: u32) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_u64(self, _: u64) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_f32(self, _: f32) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_f64(self, _: f64) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_char(self, _: char) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_str(self, _: &str) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_bytes(self, _: &[u8]) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_none(self) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_some<T: ?Sized + serde::Serialize>(self, _: &T) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_unit(self) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_unit_struct(self, _: &'static str) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_unit_variant(self, _: &'static str, _: u32, _: &'static str) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_newtype_struct<T: ?Sized + serde::Serialize>(self, _: &'static str, _: &T) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_newtype_variant<T: ?Sized + serde::Serialize>(self, _: &'static str, _: u32, _: &'static str, _: &T) -> Result<(), Self::Error> { Ok(()) }
                    fn serialize_seq(self, _: Option<usize>) -> Result<Self::SerializeSeq, Self::Error> { Err(serde::ser::Error::custom("n/a")) }
                    fn serialize_tuple(self, _: usize) -> Result<Self::SerializeTuple, Self::Error> { Err(serde::ser::Error::custom("n/a")) }
                    fn serialize_tuple_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeTupleStruct, Self::Error> {
                        if self.fail_at == Some(999) {
                            return Err(serde::ser::Error::custom("begin"));
                        }
                        Ok(self)
                    }
                    fn serialize_tuple_variant(self, _: &'static str, _: u32, _: &'static str, _: usize) -> Result<Self::SerializeTupleVariant, Self::Error> { Err(serde::ser::Error::custom("n/a")) }
                    fn serialize_map(self, _: Option<usize>) -> Result<Self::SerializeMap, Self::Error> { Err(serde::ser::Error::custom("n/a")) }
                    fn serialize_struct(self, _: &'static str, _: usize) -> Result<Self::SerializeStruct, Self::Error> {
                        if self.fail_at == Some(999) {
                            return Err(serde::ser::Error::custom("begin"));
                        }
                        Ok(self)
                    }
                    fn serialize_struct_variant(self, _: &'static str, _: u32, _: &'static str, _: usize) -> Result<Self::SerializeStructVariant, Self::Error> { Err(serde::ser::Error::custom("n/a")) }
                }
                let mut ok_ser = CompactTripleSer { fail_at: None, step: 0 };
                prop_assert!(serde::Serialize::serialize(&triple, &mut ok_ser).is_ok());
                for fail_at in [0usize, 1, 2, 999, usize::MAX] {
                    let mut err_ser = CompactTripleSer { fail_at: Some(fail_at), step: 0 };
                    prop_assert!(serde::Serialize::serialize(&triple, &mut err_ser).is_err());
                }
            }
        }

        #[test]
        fn shrink_failing_converges_to_exact_thresholds(
            tw in 0u64..=128,
            ts in 0u64..=128,
            tf in 0u64..=128,
            dw in 0u64..=256,
            ds in 0u64..=256,
            df in 0u64..=256,
        ) {
            let start = SimulationSeedTriple::new(tw + dw, ts + ds, tf + df);
            let shrunk = start.shrink_failing(|t| {
                *t.workflow_seed() >= tw && *t.schedule_seed() >= ts && *t.fault_seed() >= tf
            });
            prop_assert_eq!(shrunk, SimulationSeedTriple::new(tw, ts, tf));
            // Already-zero triple shrinks immediately to itself, and shrink_same_failure on passing input returns None.
            prop_assert_eq!(
                SimulationSeedTriple::new(0, 0, 0).shrink_failing(|_| true),
                SimulationSeedTriple::new(0, 0, 0),
            );
            prop_assert_eq!(start.shrink_same_failure(|_| None), None);
        }

        #[test]
        fn shrink_same_failure_never_substitutes_different_error_class(
            tw in 1u64..=64,
            tf in 1u64..=64,
            dw in 0u64..=64,
            df in 0u64..=64,
        ) {
            let start = SimulationSeedTriple::new(tw + dw, 10, tf + df);
            let res = start.shrink_same_failure(|t| {
                if *t.workflow_seed() >= tw && *t.fault_seed() >= tf {
                    Some(format!(
                        "OracleMismatch {{ job: JobId({}) }} expected 1, got 2",
                        t.workflow_seed() + t.fault_seed()
                    ))
                } else {
                    Some("OracleMismatch { job: JobId(1) } expected 2, got 1".to_owned())
                }
            });
            prop_assert_eq!(
                res.map(|(triple, _)| triple),
                Some(SimulationSeedTriple::new(tw, 0, tf))
            );
        }
    }
}

mod normalize_failure_signature {
    use super::super::normalize_failure_signature;
    use super::*;

    proptest! {
        #[test]
        fn normalizes_job_id_and_preserves_distinct_error_codes(
            id_a in 1u64..=10_000,
            id_b in 1u64..=10_000,
            code_a in 1u16..=500,
            code_b in 1u16..=500,
        ) {
            let fa = format!("JobId({id_a}) failed with code {code_a}");
            let fb = format!("JobId({id_b}) failed with code {code_b}");
            prop_assert_eq!(
                normalize_failure_signature(&fa) == normalize_failure_signature(&fb),
                code_a == code_b
            );
        }
    }
}

mod sim_seed {
    use super::*;

    proptest! {
        #[test]
        fn round_trips_any_u64_seed(raw in any::<u64>()) {
            let seed = SimSeed::new(raw);
            prop_assert_eq!(seed.as_u64(), raw);
            prop_assert_eq!(SimSeed::from(raw), seed);
            prop_assert_eq!(seed.to_string(), raw.to_string());
        }
    }
}

mod sim_rng {
    use super::*;

    mod next_u64 {
        use super::*;

        proptest! {
            #[test]
            fn produces_identical_sequence_for_identical_seed(seed in any::<u64>()) {
                let mut a = SimRng::new(SimSeed(seed));
                let mut b = SimRng::from_u64(seed);
                for _ in 0..16 {
                    prop_assert_eq!(a.next_u64(), b.next_u64());
                }
                prop_assert_eq!(a.state(), b.state());
            }
        }
    }

    mod next_usize_below {
        use super::*;

        proptest! {
            #[test]
            fn always_stays_strictly_below_positive_bound(
                seed in any::<u64>(),
                bound in 0usize..=1024,
            ) {
                let mut rng = SimRng::from_u64(seed);
                let value = rng.next_usize_below(bound);
                if bound <= 1 {
                    prop_assert_eq!(value, 0);
                } else {
                    prop_assert!(value < bound);
                }
            }
        }
    }

    mod chance_percent {
        use super::*;

        proptest! {
            #[test]
            fn respects_exact_zero_and_saturated_bounds(
                seed in any::<u64>(),
                pct in any::<u8>(),
            ) {
                let mut a = SimRng::from_u64(seed);
                let mut b = SimRng::from_u64(seed);
                let res_a = a.chance_percent(pct);
                let res_b = b.chance_percent(pct);
                prop_assert_eq!(res_a, res_b);
                if pct == 0 {
                    prop_assert!(!res_a);
                } else if pct >= 100 {
                    prop_assert!(res_a);
                }
            }
        }
    }

    mod shuffle {
        use super::*;

        proptest! {
            #[test]
            fn preserves_multiset_and_is_deterministic(
                seed in any::<u64>(),
                items in prop::collection::vec(any::<i32>(), 0..=32),
            ) {
                let mut a = items.clone();
                let mut b = items.clone();
                SimRng::from_u64(seed).shuffle(&mut a);
                SimRng::from_u64(seed).shuffle(&mut b);
                prop_assert_eq!(&a, &b);
                let mut expected = items;
                expected.sort_unstable();
                a.sort_unstable();
                prop_assert_eq!(a, expected);
            }
        }
    }
}
