use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use proptest::prelude::*;
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, EnvVarName, ProcessError, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessRunner,
};

use crate::rng::SimSeed;

use super::{run_env_policy_chaos, verify_child_env_with_runner};

enum PropRunnerMode {
    Filter,
    ReturnNone,
    NonZeroExit,
}

struct PropFilteringRunner {
    parent_env: BTreeMap<String, String>,
    mode: PropRunnerMode,
}

impl ProcessRunner for PropFilteringRunner {
    fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
        Err(ProcessError::NoScriptedResponse)
    }

    fn run_with_env_policy(
        &mut self,
        _spec: &CommandSpec,
        env_policy: &ChildEnvPolicy,
        _timeout: Option<CliTimeoutSecs>,
        _budget_ms: Option<u64>,
        _cancelled: Option<&AtomicBool>,
    ) -> Result<Option<ProcessOutput>, ProcessFailure> {
        match self.mode {
            PropRunnerMode::ReturnNone => return Ok(None),
            PropRunnerMode::NonZeroExit => {
                return Ok(Some(ProcessOutput::new(
                    ProcessExit::Exited(symbiote_adapter_cli::ExitCode::const_new::<2>()),
                    String::new(),
                    String::new(),
                )));
            }
            PropRunnerMode::Filter => {}
        }
        let mut out = String::new();
        for (k, v) in &self.parent_env {
            if let Ok(name) = EnvVarName::try_new(k.clone())
                && env_policy.allows_env_var(&name)
            {
                out.push_str(k);
                out.push('=');
                out.push_str(v);
                out.push('\0');
            }
        }
        Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, out, String::new())))
    }
}

mod run_env_policy_chaos {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn satisfies_all_child_env_isolation_invariants_for_any_seed(seed in 1u64..10_000) {
            let res = run_env_policy_chaos(seed);
            prop_assert!(res.is_ok());
            if let Ok(rep) = res {
                prop_assert_eq!(rep.seed, SimSeed(seed));
                prop_assert_eq!(rep.sibling_isolation_checks, 2);
                prop_assert!(rep.policies_verified + rep.over_bound_refusals == 8);
            }
        }
    }
}

mod verify_child_env_with_runner {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn matches_independent_model_for_any_seed(seed in 1u64..10_000) {
            let parent = BTreeMap::from([
                ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
                ("HOME".to_owned(), "/var/empty/symbiote-prop".to_owned()),
                ("HTTPS_PROXY".to_owned(), "http://proxy.invalid:8080".to_owned()),
                ("SSL_CERT_FILE".to_owned(), "/etc/ssl/cert.pem".to_owned()),
                ("CODEX_HOME".to_owned(), "/tmp/codex".to_owned()),
                ("OPENAI_API_KEY".to_owned(), "sk-prop-canary".to_owned()),
                ("UNRELATED_HOST_VAR".to_owned(), "host-only".to_owned()),
            ]);
            let mut runner =
                PropFilteringRunner { parent_env: parent.clone(), mode: PropRunnerMode::Filter };
            let res = verify_child_env_with_runner(seed, &mut runner, &parent);
            prop_assert!(res.is_ok());
            if let Ok(rep) = res {
                prop_assert_eq!(rep.seed, SimSeed(seed));
                prop_assert!(rep.child_vars_verified >= 2);
            }

            // Negative oracle checks on the same runner type: runner failure, non-zero exit,
            // secret leak, unexpected var, value mismatch, missing allowed var, macOS DYLD stripping.
            runner.mode = PropRunnerMode::ReturnNone;
            prop_assert_eq!(
                verify_child_env_with_runner(seed, &mut runner, &parent),
                Err(super::super::state_mismatch("env_real_runner_failed")),
            );
            runner.mode = PropRunnerMode::NonZeroExit;
            prop_assert_eq!(
                verify_child_env_with_runner(seed, &mut runner, &parent),
                Err(super::super::state_mismatch("env_real_non_zero_exit")),
            );

            let model = super::super::ModelPolicy {
                profiles: Vec::new(),
                operational: vec!["DYLD_LIBRARY_PATH".to_owned(), "CUSTOM_OK".to_owned()],
                secrets: vec!["ALLOWED_TOKEN".to_owned()],
            };
            let parent_map = BTreeMap::from([
                ("DYLD_LIBRARY_PATH".to_owned(), "/opt/lib".to_owned()),
                ("CUSTOM_OK".to_owned(), "v1".to_owned()),
                ("ALLOWED_TOKEN".to_owned(), "ok-secret".to_owned()),
                ("OPENAI_API_KEY".to_owned(), "leaked".to_owned()),
                ("UNEXPECTED_HOST".to_owned(), "host".to_owned()),
            ]);
            // Secret leak must fail closed even when secret-like var is not opted-in.
            let leaked_secret = BTreeMap::from([("OPENAI_API_KEY".to_owned(), "leaked".to_owned())]);
            prop_assert_eq!(
                super::super::check_child_env_map(&model, &parent_map, &leaked_secret, true, SimSeed(seed)),
                Err(super::super::state_mismatch("env_real_secret_leak")),
            );
            // Unexpected non-secret var fails closed.
            let unexpected = BTreeMap::from([("UNEXPECTED_HOST".to_owned(), "host".to_owned())]);
            prop_assert_eq!(
                super::super::check_child_env_map(&model, &parent_map, &unexpected, true, SimSeed(seed)),
                Err(super::super::state_mismatch("env_real_unexpected_var")),
            );
            // Mutated value for an allowed var fails closed.
            let tampered = BTreeMap::from([
                ("CUSTOM_OK".to_owned(), "wrong".to_owned()),
                ("ALLOWED_TOKEN".to_owned(), "ok-secret".to_owned()),
            ]);
            prop_assert_eq!(
                super::super::check_child_env_map(&model, &parent_map, &tampered, true, SimSeed(seed)),
                Err(super::super::state_mismatch("env_real_value_mismatch")),
            );
            // DYLD_* omitted is tolerated when `tolerate_macos_dyld = true`, rejected when `false`.
            let dyld_stripped = BTreeMap::from([
                ("CUSTOM_OK".to_owned(), "v1".to_owned()),
                ("ALLOWED_TOKEN".to_owned(), "ok-secret".to_owned()),
            ]);
            let tolerated = super::super::check_child_env_map(
                &model,
                &parent_map,
                &dyld_stripped,
                true,
                SimSeed(seed),
            );
            prop_assert!(tolerated.is_ok_and(|r| r.os_stripped_tolerated == 1));
            prop_assert_eq!(
                super::super::check_child_env_map(
                    &model,
                    &parent_map,
                    &dyld_stripped,
                    false,
                    SimSeed(seed),
                ),
                Err(super::super::state_mismatch("env_real_allowed_var_missing")),
            );
            // First-failure latching and finish_oracle error path.
            let mut latched = None;
            super::super::record_check(&mut latched, false, "first_err");
            super::super::record_check(&mut latched, false, "second_err");
            prop_assert_eq!(
                super::super::finish_oracle(latched),
                Err(super::super::state_mismatch("first_err")),
            );
        }
    }
}
