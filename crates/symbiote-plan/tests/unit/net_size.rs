use alloc::vec::Vec;

use super::{NetSize, NetSizeError};

mod try_new {
    use super::*;

    #[test]
    fn counts_synthetic_steps_only_for_more_than_one_end() {
        for (tasks, edges, roots, leaves, expected) in [
            (1, 0, 1, 1, (2, 1, false, false)),
            (4, 4, 1, 1, (6, 4, false, false)),
            (3, 2, 2, 1, (6, 4, true, false)),
            (3, 2, 1, 2, (6, 4, false, true)),
            (64, 0, 64, 64, (130, 66, true, true)),
            (1022, 1018, 2, 2, (1024, 1024, true, true)),
        ] {
            assert_eq!(
                NetSize::try_new(tasks, edges, roots, leaves).map(|size| (
                    size.places(),
                    size.transitions(),
                    size.has_fork(),
                    size.has_join(),
                )),
                Ok(expected)
            );
        }
    }

    #[test]
    fn reports_the_first_exceeded_limit_for_any_counts() {
        let max = usize::MAX;
        for (tasks, edges, roots, leaves, expected) in [
            (max, max, 65, max, NetSizeError::ForkOutputs(65)),
            (max, max, 64, 65, NetSizeError::JoinInputs(65)),
            (1023, max, 2, 2, NetSizeError::Transitions(1025)),
            (max, max, 2, 2, NetSizeError::Transitions(max)),
            (1024, 1023, 1, 1, NetSizeError::Places(1025)),
            (1022, 1019, 2, 2, NetSizeError::Places(1025)),
            (1024, max, 1, 1, NetSizeError::Places(max)),
        ] {
            assert_eq!(NetSize::try_new(tasks, edges, roots, leaves), Err(expected));
        }
    }
}

mod task_capabilities {
    use symbiote_kernel::CapabilityId;

    use super::*;

    #[test]
    fn numbers_every_task_from_1001_without_gaps() {
        for tasks in [0u16, 1, 2, 1024] {
            let caps =
                NetSize::try_new(usize::from(tasks), 0, 1, 1).map(NetSize::task_capabilities);
            let raws =
                caps.map(|caps| caps.into_iter().map(CapabilityId::as_u16).collect::<Vec<_>>());
            assert_eq!(raws, Ok((1001..1001 + tasks).collect()));
        }
    }
}

mod gate_loop_net_size {
    use crate::domain::MaxTaskTries;
    use crate::net_size::GateLoopNetSize;

    use super::*;

    #[test]
    fn sizes_gate_loop_nets_and_rejects_limit_overflows() {
        let tries3 = MaxTaskTries::DEFAULT;
        assert_eq!(
            GateLoopNetSize::try_new(1, 0, 1, 1, tries3).map(|s| (
                s.places(),
                s.transitions(),
                s.has_fork(),
                s.has_join()
            )),
            Ok((8, 9, false, false))
        );
        assert_eq!(
            GateLoopNetSize::try_new(2, 0, 2, 2, MaxTaskTries::ONE).map(|s| (
                s.places(),
                s.transitions(),
                s.has_fork(),
                s.has_join()
            )),
            Ok((10, 8, true, true))
        );
        assert_eq!(
            GateLoopNetSize::try_new(10, 0, 65, 1, MaxTaskTries::ONE),
            Err(NetSizeError::ForkOutputs(65))
        );
        assert_eq!(
            GateLoopNetSize::try_new(10, 0, 1, 65, MaxTaskTries::ONE),
            Err(NetSizeError::JoinInputs(65))
        );
        assert_eq!(
            GateLoopNetSize::try_new(200, 0, 1, 1, tries3),
            Err(NetSizeError::Transitions(1800))
        );
        assert_eq!(
            GateLoopNetSize::try_new(100, 900, 1, 1, MaxTaskTries::ONE),
            Err(NetSizeError::Places(1102))
        );
    }

    #[test]
    fn allocates_disjoint_work_gate_and_gate_pass_capabilities() {
        if let Ok(size) = GateLoopNetSize::try_new(2, 1, 1, 1, MaxTaskTries::DEFAULT) {
            let caps = size.attempt_capabilities();
            assert_eq!(caps.len(), 6);
            for (idx, (work, gate, pass)) in caps.into_iter().enumerate() {
                assert_eq!(usize::from(work.as_u16()), 1001 + idx);
                assert_eq!(usize::from(gate.as_u16()), 2025 + idx);
                assert_eq!(usize::from(pass.as_u16()), 3049 + idx);
            }
        }
    }
}
