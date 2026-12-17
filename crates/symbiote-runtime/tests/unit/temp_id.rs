use core::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::Arc;

use super::{ManualTempIdPort, OsTempIdPort, TempIdPort, nonzero_owner_id};

mod nonzero_owner_id {
    use super::*;

    #[test]
    fn clamps_zero_to_one_and_preserves_positive_values() {
        assert_eq!(nonzero_owner_id(0), NonZeroU32::MIN);
        assert_eq!(nonzero_owner_id(1), NonZeroU32::MIN);
        assert_eq!(nonzero_owner_id(42).get(), 42);
        assert_eq!(nonzero_owner_id(u32::MAX).get(), u32::MAX);
    }
}

mod temp_id_port {
    use super::*;

    #[test]
    fn reference_and_arc_forwarding_delegate_all_methods() {
        let port = Arc::new(
            ManualTempIdPort::new(PathBuf::from("sim-tmp"), NonZeroU32::MIN.saturating_add(6))
                .with_initial_seq(10)
                .with_nonce_base(0x1000),
        );
        let port_ref: &ManualTempIdPort = &port;

        assert_eq!(TempIdPort::temp_dir(&port_ref), PathBuf::from("sim-tmp"));
        assert_eq!(TempIdPort::owner_id(&port_ref).get(), 7);
        assert_eq!(TempIdPort::next_seq(&port_ref), 10);
        assert_eq!(TempIdPort::next_nonce(&port_ref, 3), 0x1003);

        assert_eq!(TempIdPort::temp_dir(&port), PathBuf::from("sim-tmp"));
        assert_eq!(TempIdPort::owner_id(&port).get(), 7);
        assert_eq!(TempIdPort::next_seq(&port), 11);
        assert_eq!(TempIdPort::next_nonce(&port, 4), 0x1004);
    }
}

mod os_temp_id_port {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn returns_os_temp_dir_current_pid_monotonic_seq_and_nonces() {
            let port = OsTempIdPort::new();
            assert_eq!(port.temp_dir(), std::env::temp_dir());
            assert_eq!(port.owner_id().get(), std::process::id().max(1));

            let first = port.next_seq();
            let second = port.next_seq();
            assert!(second > first);

            let baseline_a = port.next_nonce(0);
            let baseline_b = port.next_nonce(0);
            assert_eq!(baseline_a, baseline_b);
            let _retry = port.next_nonce(1);
        }
    }
}

mod manual_temp_id_port {
    use super::*;

    mod new {
        use super::*;

        #[test]
        fn starts_at_seq_one_and_zero_nonce_base() {
            let port = ManualTempIdPort::new("deterministic-tmp", NonZeroU32::MIN);
            assert_eq!(port.temp_dir(), PathBuf::from("deterministic-tmp"));
            assert_eq!(port.owner_id(), NonZeroU32::MIN);
            assert_eq!(port.peek_next_seq(), 1);
            assert_eq!(port.next_seq(), 1);
            assert_eq!(port.next_seq(), 2);
            assert_eq!(port.peek_next_seq(), 3);
            assert_eq!(port.next_nonce(0), 0);
            assert_eq!(port.next_nonce(5), 5);
        }
    }

    mod with_initial_seq {
        use super::*;

        #[test]
        fn starts_sequence_at_configured_offset() {
            let port = ManualTempIdPort::new("tmp", NonZeroU32::MIN).with_initial_seq(99);
            assert_eq!(port.peek_next_seq(), 99);
            assert_eq!(port.next_seq(), 99);
            assert_eq!(port.next_seq(), 100);
        }
    }

    mod with_nonce_base {
        use super::*;

        #[test]
        fn derives_wrapping_deterministic_nonces() {
            let port = ManualTempIdPort::new("tmp", NonZeroU32::MIN).with_nonce_base(u64::MAX);
            assert_eq!(port.next_nonce(0), u64::MAX);
            assert_eq!(port.next_nonce(1), 0);
        }
    }
}
