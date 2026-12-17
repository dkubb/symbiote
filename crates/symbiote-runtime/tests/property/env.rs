use proptest::prelude::*;
use symbiote_event_log::ProducerId;

use super::{DeterministicEnv, RuntimeEnv};

mod deterministic_env {
    use super::*;

    proptest! {
        #[test]
        fn generates_strictly_increasing_ids_per_producer(
            producers in prop::collection::vec(1u16..=8, 1..=32)
        ) {
            let mut env = DeterministicEnv::new();
            let mut last_seq = std::collections::BTreeMap::<ProducerId, u64>::new();
            let mut last_ts = env.diagnostic_timestamp();
            for raw_prod in producers {
                if let Some(prod) = ProducerId::try_from_u16(raw_prod) {
                    let id = env.next_event_id(prod);
                    prop_assert!(id.is_ok());
                    if let Ok(eid) = id {
                        let prev = last_seq.get(&prod).copied().unwrap_or(0);
                        prop_assert_eq!(*eid.seq(), prev + 1);
                        let _ = last_seq.insert(prod, *eid.seq());
                    }
                    let ts = env.diagnostic_timestamp();
                    prop_assert!(ts > last_ts);
                    last_ts = ts;
                }
            }
        }
    }
}
