use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;

use proptest::prelude::*;
use symbiote_adapter_cli::{
    ChildEnvPolicy, CliTimeoutSecs, CommandSpec, EnvVarName, ProcessError, ProcessExit,
    ProcessFailure, ProcessOutput, ProcessRunner,
};

use crate::rng::SimSeed;

use super::{run_env_policy_chaos, verify_child_env_with_runner};

struct PropFilteringRunner {
    parent_env: BTreeMap<String, String>,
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
            let mut runner = PropFilteringRunner { parent_env: parent.clone() };
            let res = verify_child_env_with_runner(seed, &mut runner, &parent);
            prop_assert!(res.is_ok());
            if let Ok(rep) = res {
                prop_assert_eq!(rep.seed, SimSeed(seed));
                prop_assert!(rep.child_vars_verified >= 2);
            }
        }
    }
}
