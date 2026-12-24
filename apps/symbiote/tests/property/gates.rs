use proptest::prelude::*;
use symbiote_adapter_cli::{CommandArgs, ExitCode, ProcessExit, ProgramName};
use symbiote_plan::{MaxTaskTries, TaskAttempt, TaskId, TaskTryNumber};

use super::*;

proptest! {
    #[test]
    fn bounded_excerpt_limit_never_exceeds_len_or_cap(len in 0usize..=100_000, cap in 0usize..=100_000) {
        let out = bounded_excerpt_limit(len, cap);
        prop_assert!(out <= len);
        prop_assert!(out <= cap);
        if len <= cap {
            prop_assert_eq!(out, len);
        } else {
            prop_assert_eq!(out, cap);
        }
    }

    #[test]
    fn format_gate_failure_context_always_respects_max_feedback_bytes(
        stdout in ".*",
        stderr in ".*",
        code in 1u8..=255u8,
    ) {
        let tid = TaskId::try_new("T-PROP".to_owned()).expect("valid id");
        let attempt = TaskAttempt::try_new(
            TaskTryNumber::const_new::<1>(),
            MaxTaskTries::const_new::<3>(),
        )
        .expect("valid attempt");
        let cmd = GateCommandSpec {
            program: ProgramName::try_new("cargo".to_owned()).expect("prog"),
            args: CommandArgs::try_new(vec!["test".to_owned()]).expect("args"),
            timeout_secs: None,
        };
        let rendered = format_gate_failure_context(
            &tid,
            attempt,
            &cmd,
            ProcessExit::Exited(ExitCode::new(code)),
            &stdout,
            &stderr,
        );
        prop_assert!(rendered.len() <= MAX_GATE_FEEDBACK_BYTES);
        prop_assert!(rendered.starts_with("gate_failed task=T-PROP try=1/3"));
    }
}
