use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use symbiote_adapter_cli::{
    ChildEnvPolicy, ChildEnvPolicyError, CliTimeoutSecs, CommandSpec, EnvVarName, ExitCode,
    MAX_OPERATIONAL_ENV_PROFILES, MAX_OPERATIONAL_ENV_VARS, MAX_SECRET_ENV_VARS,
    OperationalEnvProfile, OperationalEnvVarName, ProcessError, ProcessExit, ProcessFailure,
    ProcessOutput, ProcessRunner, SecretEnvVarName,
};

use crate::oracle::OracleError;
use crate::rng::SimSeed;
use crate::scenario::SimError;

use super::{
    EnvPolicyChaosReport, ModelPolicy, check_child_env_map, check_policy_against_model,
    finish_oracle, implies, is_expected_policy_refusal, record_check, run_env_policy_chaos,
    verify_child_env_with_runner, verify_child_env_with_runner_and_dyld_policy,
};

struct PolicyFilteringRunner {
    parent_env: BTreeMap<String, String>,
    inject_extra: Option<(String, String)>,
    corrupt_key: Option<String>,
    drop_key: Option<String>,
    fail_run: bool,
    exit_code: ProcessExit,
}

impl PolicyFilteringRunner {
    fn new(parent_env: BTreeMap<String, String>) -> Self {
        Self {
            parent_env,
            inject_extra: None,
            corrupt_key: None,
            drop_key: None,
            fail_run: false,
            exit_code: ProcessExit::SUCCESS,
        }
    }
}

impl ProcessRunner for PolicyFilteringRunner {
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
        if self.fail_run {
            return Err(ProcessFailure::from_error(ProcessError::NoScriptedResponse));
        }
        let mut out = String::new();
        for (k, v) in &self.parent_env {
            if self.drop_key.as_deref() == Some(k.as_str()) {
                continue;
            }
            if let Ok(name) = EnvVarName::try_new(k.clone())
                && env_policy.allows_env_var(&name)
            {
                let emitted = if self.corrupt_key.as_deref() == Some(k.as_str()) {
                    "CORRUPTED_VALUE"
                } else {
                    v.as_str()
                };
                out.push_str(k);
                out.push('=');
                out.push_str(emitted);
                out.push('\0');
            }
        }
        if let Some((k, v)) = &self.inject_extra {
            out.push_str(k);
            out.push('=');
            out.push_str(v);
            out.push('\0');
        }
        Ok(Some(ProcessOutput::new(self.exit_code, out, String::new())))
    }
}

fn sample_parent_env() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("PATH".to_owned(), "/usr/bin:/bin".to_owned()),
        ("HOME".to_owned(), "/var/empty/symbiote-test".to_owned()),
        ("HTTPS_PROXY".to_owned(), "http://proxy.invalid:8080".to_owned()),
        ("SSL_CERT_FILE".to_owned(), "/etc/ssl/cert.pem".to_owned()),
        ("CODEX_HOME".to_owned(), "/tmp/codex".to_owned()),
        ("OPENAI_API_KEY".to_owned(), "sk-canary-never-leak".to_owned()),
        ("GITHUB_TOKEN".to_owned(), "ghp-canary-never-leak".to_owned()),
        ("UNRELATED_HOST_VAR".to_owned(), "host-only".to_owned()),
    ])
}

mod run_env_policy_chaos {
    use super::*;

    #[test]
    fn verifies_seeded_policies_bounds_isolation_and_worker_handoff() {
        let mut total_policies = 0usize;
        let mut total_refusals = 0usize;
        for seed in 1u64..=16 {
            let result = run_env_policy_chaos(seed);
            assert!(result.is_ok(), "seed {seed} failed: {result:?}");
            if let Ok(rep) = result {
                assert_eq!(rep.seed, SimSeed(seed));
                assert!(rep.decisions_checked > 0);
                assert!(rep.secret_decisions_checked > 0);
                assert_eq!(rep.sibling_isolation_checks, 2);
                total_policies += rep.policies_verified;
                total_refusals += rep.over_bound_refusals;
            }
        }
        assert!(total_policies > 0);
        assert!(total_refusals > 0);

        // Determinism: identical seeds return identical reports.
        assert_eq!(run_env_policy_chaos(42), run_env_policy_chaos(42));
    }

    #[test]
    fn validates_implication_refusal_predicates_and_oracle_accumulator() {
        // Implication truth table (secret-forwarding opt-in guard).
        assert!(implies(false, false));
        assert!(implies(false, true));
        assert!(!implies(true, false));
        assert!(implies(true, true));

        // Expected vs spurious over-bound refusal classification across all three error variants.
        assert!(is_expected_policy_refusal(
            ChildEnvPolicyError::TooManyProfiles { actual: MAX_OPERATIONAL_ENV_PROFILES + 1 },
            MAX_OPERATIONAL_ENV_PROFILES + 1,
            0,
            0,
        ));
        assert!(!is_expected_policy_refusal(
            ChildEnvPolicyError::TooManyProfiles { actual: 1 },
            1,
            0,
            0,
        ));
        assert!(is_expected_policy_refusal(
            ChildEnvPolicyError::TooManyOperationalVars { actual: MAX_OPERATIONAL_ENV_VARS + 1 },
            0,
            MAX_OPERATIONAL_ENV_VARS + 1,
            0,
        ));
        assert!(!is_expected_policy_refusal(
            ChildEnvPolicyError::TooManyOperationalVars { actual: MAX_OPERATIONAL_ENV_VARS + 1 },
            MAX_OPERATIONAL_ENV_PROFILES + 1,
            MAX_OPERATIONAL_ENV_VARS + 1,
            0,
        ));
        assert!(is_expected_policy_refusal(
            ChildEnvPolicyError::TooManySecretVars { actual: MAX_SECRET_ENV_VARS + 1 },
            0,
            0,
            MAX_SECRET_ENV_VARS + 1,
        ));
        assert!(!is_expected_policy_refusal(
            ChildEnvPolicyError::TooManySecretVars { actual: 1 },
            0,
            0,
            1,
        ));

        // Oracle accumulator records the first failure and converts via finish_oracle.
        let mut failure = None;
        record_check(&mut failure, true, "ignored");
        assert_eq!(finish_oracle(failure), Ok(()));
        record_check(&mut failure, false, "first_failure");
        record_check(&mut failure, false, "second_failure");
        assert_eq!(
            finish_oracle(failure),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "first_failure" }))
        );
    }

    #[test]
    fn rejects_secret_and_operational_model_drift() {
        // Negative controls for model parity oracle checks.
        let secret = SecretEnvVarName::try_new("OPENAI_API_KEY");
        let op = OperationalEnvVarName::try_new("CUSTOM_OP_VAR");
        assert!(secret.is_ok());
        assert!(op.is_ok());
        if let (Ok(sec), Ok(op_var)) = (secret, op) {
            let policy_res = ChildEnvPolicy::try_new(
                vec![OperationalEnvProfile::CodexConfig],
                vec![op_var],
                vec![sec],
            );
            assert!(policy_res.is_ok());
            if let Ok(policy) = policy_res {
                let pool = vec![
                    "PATH".to_owned(),
                    "CODEX_HOME".to_owned(),
                    "CUSTOM_OP_VAR".to_owned(),
                    "OPENAI_API_KEY".to_owned(),
                    "INVALID=NAME".to_owned(),
                ];
                let mut report = EnvPolicyChaosReport {
                    seed: SimSeed(99),
                    policies_verified: 0,
                    over_bound_refusals: 0,
                    decisions_checked: 0,
                    secret_decisions_checked: 0,
                    sibling_isolation_checks: 0,
                    worker_handoffs_verified: 0,
                };
                // Missing secret in model triggers secret-without-opt-in mismatch.
                let missing_secret_model = ModelPolicy {
                    profiles: vec![OperationalEnvProfile::CodexConfig],
                    operational: vec!["CUSTOM_OP_VAR".to_owned()],
                    secrets: Vec::new(),
                };
                let mut secret_failure = None;
                check_policy_against_model(
                    &policy,
                    &missing_secret_model,
                    &pool,
                    &mut report,
                    &mut secret_failure,
                );
                assert_eq!(
                    finish_oracle(secret_failure),
                    Err(SimError::Oracle(OracleError::StateMismatch {
                        field: "env_secret_forwarded_without_opt_in"
                    }))
                );
                // Missing operational var in model triggers policy decision mismatch.
                let missing_op_model = ModelPolicy {
                    profiles: vec![OperationalEnvProfile::CodexConfig],
                    operational: Vec::new(),
                    secrets: vec!["OPENAI_API_KEY".to_owned()],
                };
                let mut op_failure = None;
                check_policy_against_model(
                    &policy,
                    &missing_op_model,
                    &pool,
                    &mut report,
                    &mut op_failure,
                );
                assert_eq!(
                    finish_oracle(op_failure),
                    Err(SimError::Oracle(OracleError::StateMismatch {
                        field: "env_policy_decision"
                    }))
                );
            }
        }
    }
}

mod verify_child_env_with_runner {
    use super::*;

    #[test]
    fn verifies_clean_filtered_env_and_rejects_every_injected_oracle_violation() {
        let parent = sample_parent_env();
        let mut clean_runner = PolicyFilteringRunner::new(parent.clone());
        let ok = verify_child_env_with_runner(1, &mut clean_runner, &parent);
        assert!(ok.is_ok(), "clean runner failed: {ok:?}");
        if let Ok(rep) = ok {
            assert_eq!(rep.seed, SimSeed(1));
            assert!(rep.child_vars_verified >= 2);
        }

        // Negative control 1: undeclared secret leak fails closed.
        let mut leak_runner = PolicyFilteringRunner::new(parent.clone());
        leak_runner.inject_extra =
            Some(("AWS_SECRET_ACCESS_KEY".to_owned(), "aws-canary".to_owned()));
        assert_eq!(
            verify_child_env_with_runner(1, &mut leak_runner, &parent),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "env_real_secret_leak" }))
        );

        // Negative control 2: unexpected non-secret var fails closed.
        let mut extra_runner = PolicyFilteringRunner::new(parent.clone());
        extra_runner.inject_extra = Some(("NEVER_ALLOWED_VAR".to_owned(), "val".to_owned()));
        assert_eq!(
            verify_child_env_with_runner(1, &mut extra_runner, &parent),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "env_real_unexpected_var" }))
        );

        // Negative control 3: corrupted forwarded value fails closed.
        let mut corrupt_runner = PolicyFilteringRunner::new(parent.clone());
        corrupt_runner.corrupt_key = Some("PATH".to_owned());
        assert_eq!(
            verify_child_env_with_runner(1, &mut corrupt_runner, &parent),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "env_real_value_mismatch" }))
        );

        // Negative control 4: missing allowed baseline variable fails closed.
        let mut drop_runner = PolicyFilteringRunner::new(parent.clone());
        drop_runner.drop_key = Some("PATH".to_owned());
        assert_eq!(
            verify_child_env_with_runner(1, &mut drop_runner, &parent),
            Err(SimError::Oracle(OracleError::StateMismatch {
                field: "env_real_allowed_var_missing"
            }))
        );

        // Negative control 5: runner error and non-zero exit fail closed.
        let mut err_runner = PolicyFilteringRunner::new(parent.clone());
        err_runner.fail_run = true;
        assert_eq!(
            verify_child_env_with_runner(1, &mut err_runner, &parent),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "env_real_runner_failed" }))
        );

        let mut exit_runner = PolicyFilteringRunner::new(parent.clone());
        exit_runner.exit_code = ProcessExit::Exited(ExitCode::const_new::<2>());
        assert_eq!(
            verify_child_env_with_runner(1, &mut exit_runner, &parent),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "env_real_non_zero_exit" }))
        );
    }

    #[test]
    fn tolerates_macos_sip_stripped_dyld_when_allowed_but_still_rejects_unallowed_dyld_leak() {
        let mut parent = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("DYLD_FALLBACK_LIBRARY_PATH".to_owned(), "/opt/lib".to_owned()),
        ]);
        let child_without_dyld = BTreeMap::from([("PATH".to_owned(), "/usr/bin".to_owned())]);
        let model_allowing_dyld = ModelPolicy {
            profiles: Vec::new(),
            operational: vec!["DYLD_FALLBACK_LIBRARY_PATH".to_owned()],
            secrets: Vec::new(),
        };

        // On macOS, SIP-stripped allowed `DYLD_*` is tolerated and counted.
        let mac_ok = check_child_env_map(
            &model_allowing_dyld,
            &parent,
            &child_without_dyld,
            true,
            SimSeed(7),
        );
        assert!(mac_ok.is_ok());
        if let Ok(rep) = mac_ok {
            assert_eq!(rep.os_stripped_tolerated, 1);
            assert_eq!(rep.child_vars_verified, 1);
        }

        // On non-macOS, missing allowed `DYLD_*` still fails closed.
        assert_eq!(
            check_child_env_map(
                &model_allowing_dyld,
                &parent,
                &child_without_dyld,
                false,
                SimSeed(7),
            ),
            Err(SimError::Oracle(OracleError::StateMismatch {
                field: "env_real_allowed_var_missing"
            }))
        );

        // Even on macOS, an UNALLOWED `DYLD_*` present in child fails closed as unexpected leak.
        let child_with_dyld = parent.clone();
        let model_forbidding_dyld = ModelPolicy::default();
        assert_eq!(
            check_child_env_map(
                &model_forbidding_dyld,
                &parent,
                &child_with_dyld,
                true,
                SimSeed(7),
            ),
            Err(SimError::Oracle(OracleError::StateMismatch { field: "env_real_unexpected_var" }))
        );

        // Exercise explicitly opted-in secret forwarding through check_child_env_map.
        let parent_with_secret = BTreeMap::from([
            ("PATH".to_owned(), "/usr/bin".to_owned()),
            ("OPENAI_API_KEY".to_owned(), "sk-opted-in".to_owned()),
        ]);
        let model_allowing_secret = ModelPolicy {
            profiles: Vec::new(),
            operational: Vec::new(),
            secrets: vec!["OPENAI_API_KEY".to_owned()],
        };
        let secret_ok = check_child_env_map(
            &model_allowing_secret,
            &parent_with_secret,
            &parent_with_secret,
            false,
            SimSeed(9),
        );
        assert!(secret_ok.is_ok());

        // Exercise dyld policy helper directly via runner seam too.
        let mut runner = PolicyFilteringRunner::new(parent.clone());
        let res = verify_child_env_with_runner_and_dyld_policy(3, &mut runner, &parent, true);
        assert!(res.is_ok());
        parent.clear();
    }
}
