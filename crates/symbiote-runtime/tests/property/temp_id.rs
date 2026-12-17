use std::path::PathBuf;
use std::sync::Arc;

use proptest::prelude::*;

use super::{ManualTempIdPort, TempIdPort, nonzero_owner_id};

mod nonzero_owner_id {
    use super::*;

    proptest! {
        #[test]
        fn maps_zero_to_one_and_preserves_nonzero_u32(raw in any::<u32>()) {
            let out = nonzero_owner_id(raw);
            let expected = if raw == 0 { 1 } else { raw };
            prop_assert_eq!(out.get(), expected);
        }
    }
}

mod manual_temp_id_port {
    use super::*;

    mod temp_id_port {
        use super::*;

        proptest! {
            #[test]
            fn yields_consecutive_sequences_and_wrapping_nonces(
                owner_raw in 1u32..=u32::MAX,
                initial_seq in any::<u64>(),
                nonce_base in any::<u64>(),
                count in 1usize..=16,
                attempt in any::<u64>(),
            ) {
                let owner = nonzero_owner_id(owner_raw);
                let port = Arc::new(
                    ManualTempIdPort::new(PathBuf::from("sim-root"), owner)
                        .with_initial_seq(initial_seq)
                        .with_nonce_base(nonce_base),
                );
                let port_ref: &ManualTempIdPort = &port;

                prop_assert_eq!(TempIdPort::temp_dir(&port_ref), PathBuf::from("sim-root"));
                prop_assert_eq!(TempIdPort::owner_id(&port_ref), owner);
                prop_assert_eq!(
                    TempIdPort::next_nonce(&port_ref, attempt),
                    nonce_base.wrapping_add(attempt)
                );

                for offset in 0..count {
                    let expected = initial_seq.wrapping_add(offset as u64);
                    prop_assert_eq!(TempIdPort::next_seq(&port), expected);
                }
                prop_assert_eq!(
                    port.peek_next_seq(),
                    initial_seq.wrapping_add(count as u64)
                );
            }
        }
    }
}
