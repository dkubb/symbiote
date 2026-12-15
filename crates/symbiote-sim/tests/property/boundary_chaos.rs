use proptest::prelude::*;
use symbiote_context::MAX_CONTEXT_ITEMS;

use super::{
    BoundaryCompositeOverflowScenario, BoundaryContextJoinScenario,
    BoundaryLoopAndRetryChaosScenario, BoundarySpliceRaceScenario, SpliceCeilingKind,
};
use crate::fault::FaultProfile;
use crate::rng::SimSeed;

mod boundary_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4))]

        #[test]
        fn reproduces_identical_boundary_reports_for_any_seed(seed in any::<u64>()) {
            let s = SimSeed(seed);
            let p = FaultProfile::chaos();

            let a1 = BoundarySpliceRaceScenario::new()
                .with_confluence_trials(2)
                .run(SpliceCeilingKind::MaxPlaces, s, p);
            let a2 = BoundarySpliceRaceScenario::new()
                .with_confluence_trials(2)
                .run(SpliceCeilingKind::MaxPlaces, s, p);
            prop_assert_eq!(&a1, &a2);
            prop_assert!(a1.is_ok());

            let b1 = BoundaryLoopAndRetryChaosScenario::new()
                .with_confluence_trials(2)
                .run(s, p);
            let b2 = BoundaryLoopAndRetryChaosScenario::new()
                .with_confluence_trials(2)
                .run(s, p);
            prop_assert_eq!(&b1, &b2);
            prop_assert!(b1.is_ok());

            let c1 = BoundaryContextJoinScenario::new()
                .with_confluence_trials(2)
                .run(s, p);
            let c2 = BoundaryContextJoinScenario::new()
                .with_confluence_trials(2)
                .run(s, p);
            prop_assert_eq!(&c1, &c2);
            prop_assert_eq!(c1.map(|rep| rep.final_context_len), Ok(MAX_CONTEXT_ITEMS));

            let d1 = BoundaryCompositeOverflowScenario::new()
                .with_confluence_trials(2)
                .run(s, p);
            let d2 = BoundaryCompositeOverflowScenario::new()
                .with_confluence_trials(2)
                .run(s, p);
            prop_assert_eq!(&d1, &d2);
            prop_assert_eq!(d1.map(|rep| rep.composite_entry_rejections), Ok(2));
        }
    }
}
