use symbiote_adapter_cli::{
    CgroupProcsState, ContainmentTier, SessionEscapeStatus, TerminationProofBasis,
};

use crate::fault::FaultProfile;

use super::{
    EXPECTED_PROCESS_CONTROL_CONTEXT, build_process_control_workflow, run_process_control_chaos,
    run_setsid_containment_chaos,
};

mod build_process_control_workflow {
    use super::*;

    #[test]
    fn constructs_valid_workflow_with_four_terminal_side_branches() {
        let wf = build_process_control_workflow();
        assert!(wf.is_some());
        if let Some(wf) = wf {
            assert_eq!(wf.terminals().len(), 4);
            assert_eq!(wf.net().transitions().len(), 8);
        }
    }
}

mod run_process_control_chaos {
    use super::*;

    const REAP_CHECK_MIN: usize = 50;

    #[test]
    fn exercises_all_six_process_control_fault_classes_deterministically() {
        let expected: Vec<String> =
            EXPECTED_PROCESS_CONTROL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();
        let report = run_process_control_chaos(1, FaultProfile::clean());
        assert!(report.is_ok(), "unexpected error: {report:?}");
        if let Ok(rep) = report {
            assert_eq!(rep.final_context_items, expected);
            assert_eq!(rep.spawn_count, 8);
            assert!(rep.group_kill_calls >= 10);
            assert!(rep.direct_kill_calls >= 5);
            assert!(rep.zombie_probe_calls >= 2);
            assert!(rep.group_probe_calls >= REAP_CHECK_MIN);
            assert!(rep.reaped_absent_probe_calls >= 2);
            assert_eq!(rep.cancelled_jobs, 2);
            assert_eq!(rep.failed_jobs, 2);
            assert!(rep.abort_exhaustion_verified);
            assert!(rep.init_cleanup_verified);
            assert_eq!(rep.confluence_trials_passed, 8);
        }
    }
}

mod run_setsid_containment_chaos {
    use super::*;

    #[test]
    fn verifies_full_containment_and_process_group_only_setsid_boundaries() {
        let expected: Vec<String> =
            EXPECTED_PROCESS_CONTROL_CONTEXT.iter().map(|s| (*s).to_owned()).collect();

        let full = run_setsid_containment_chaos(
            1,
            ContainmentTier::FullContainment,
            FaultProfile::clean(),
        );
        assert!(full.is_ok(), "unexpected full-containment error: {full:?}");
        if let Ok(rep) = full {
            assert_eq!(rep.containment_tier, ContainmentTier::FullContainment);
            assert_eq!(rep.final_context_items, expected);
            assert_eq!(rep.spawn_count, 8);
            assert_eq!(rep.full_containment_kills, 4);
            assert_eq!(rep.surviving_escaped_descendants, 0);
            assert_eq!(rep.cancelled_jobs, 2);
            assert_eq!(rep.failed_jobs, 2);
            assert_eq!(rep.escapee_witness_basis, TerminationProofBasis::CgroupV2Empty);
            assert_eq!(rep.escapee_witness_tier, ContainmentTier::FullContainment);
            assert_eq!(rep.escapee_witness_status, SessionEscapeStatus::Contained);
            assert_eq!(rep.same_group_witness_status, SessionEscapeStatus::Contained);
            assert_eq!(rep.completed_output_tier, ContainmentTier::FullContainment);
            assert_eq!(rep.cgroup_kill_writes, 1);
            assert_eq!(rep.cgroup_procs_after_kill, Some(CgroupProcsState::Empty));
            assert_eq!(rep.cgroup_live_pids_after_kill, 0);
            assert_eq!(rep.cgroup_leaf_count_after_cleanup, 0);
            assert_eq!(rep.confluence_trials_passed, 8);
        }

        let pg = run_setsid_containment_chaos(
            1,
            ContainmentTier::ProcessGroupOnly,
            FaultProfile::clean(),
        );
        assert!(pg.is_ok(), "unexpected process-group-only error: {pg:?}");
        if let Ok(rep) = pg {
            assert_eq!(rep.containment_tier, ContainmentTier::ProcessGroupOnly);
            assert_eq!(rep.final_context_items, expected);
            assert_eq!(rep.spawn_count, 8);
            assert_eq!(rep.full_containment_kills, 0);
            assert_eq!(rep.surviving_escaped_descendants, 4);
            assert_eq!(rep.cancelled_jobs, 2);
            assert_eq!(rep.failed_jobs, 2);
            assert_eq!(rep.escapee_witness_basis, TerminationProofBasis::LeaderAndGroupReaped);
            assert_eq!(rep.escapee_witness_tier, ContainmentTier::ProcessGroupOnly);
            assert_eq!(rep.escapee_witness_status, SessionEscapeStatus::EscapeDetected);
            assert_eq!(
                rep.same_group_witness_status,
                SessionEscapeStatus::UnverifiedProcessGroupOnly
            );
            assert_eq!(rep.completed_output_tier, ContainmentTier::ProcessGroupOnly);
            assert_eq!(rep.cgroup_kill_writes, 0);
            assert_eq!(rep.cgroup_procs_after_kill, None);
            assert_eq!(rep.cgroup_live_pids_after_kill, 0);
            assert_eq!(rep.cgroup_leaf_count_after_cleanup, 0);
            assert_eq!(rep.confluence_trials_passed, 8);
        }
    }
}
