use core::str::FromStr;

use super::{
    BASE_ALLOWED_CHILD_ENV_EXACT, CA_BUNDLE_ENV_VARS, CODEX_CONFIG_ENV_VARS, ChildEnvPolicy,
    ChildEnvPolicyError, EnvVarName, EnvVarNameError, MAX_ENV_VAR_NAME_BYTES,
    MAX_OPERATIONAL_ENV_PROFILES, MAX_OPERATIONAL_ENV_VARS, MAX_SECRET_ENV_VARS,
    NETWORK_PROXY_ENV_VARS, OperationalEnvProfile, OperationalEnvVarName,
    OperationalEnvVarNameError, SecretEnvVarName,
};

mod child_env_policy_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                #[test]
                fn displays_every_bound_variant_with_counts() {
                    let profiles = ChildEnvPolicyError::TooManyProfiles { actual: 4 };
                    assert!(profiles.to_string().contains('4'));
                    assert!(profiles.to_string().contains('3'));

                    let op = ChildEnvPolicyError::TooManyOperationalVars { actual: 33 };
                    assert!(op.to_string().contains("33"));
                    assert!(op.to_string().contains("32"));

                    let secret = ChildEnvPolicyError::TooManySecretVars { actual: 17 };
                    assert!(secret.to_string().contains("17"));
                    assert!(secret.to_string().contains("16"));

                    for err in [profiles, op, secret] {
                        let dyn_err: &dyn core::error::Error = &err;
                        assert_eq!(dyn_err.to_string(), err.to_string());
                    }
                }
            }
        }
    }
}

mod child_env_policy {
    use super::*;

    fn op_vars(raws: &[&str]) -> Vec<OperationalEnvVarName> {
        let parsed: Vec<OperationalEnvVarName> =
            raws.iter().filter_map(|&raw| OperationalEnvVarName::try_new(raw).ok()).collect();
        assert_eq!(parsed.len(), raws.len());
        parsed
    }

    fn sec_vars(raws: &[&str]) -> Vec<SecretEnvVarName> {
        let parsed: Vec<SecretEnvVarName> =
            raws.iter().filter_map(|&raw| SecretEnvVarName::try_new(raw).ok()).collect();
        assert_eq!(parsed.len(), raws.len());
        parsed
    }

    mod default {
        use super::*;

        #[test]
        fn defaults_to_minimal_zero_secret_policy() {
            let policy = ChildEnvPolicy::default();
            assert_eq!(policy, ChildEnvPolicy::minimal());
            assert_eq!(policy.profiles(), Vec::<OperationalEnvProfile>::new());
            assert_eq!(policy.operational_vars(), &[]);
            assert_eq!(policy.secret_vars(), &[]);
            assert!(!policy.allows_any_secret());
        }
    }

    mod clone {
        use super::*;

        #[test]
        fn clones_preserving_profiles_operational_and_secret_vars() {
            let policy = ChildEnvPolicy::try_new(
                vec![OperationalEnvProfile::NetworkProxy, OperationalEnvProfile::CaBundle],
                op_vars(&["CUSTOM_DIR"]),
                sec_vars(&["OPENAI_API_KEY"]),
            );
            assert!(policy.is_ok());
            if let Ok(original) = policy {
                let cloned = original.clone();
                assert_eq!(cloned, original);
                assert_eq!(
                    cloned.profiles(),
                    vec![OperationalEnvProfile::NetworkProxy, OperationalEnvProfile::CaBundle]
                );
                assert_eq!(
                    cloned
                        .operational_vars()
                        .iter()
                        .map(OperationalEnvVarName::as_str)
                        .collect::<Vec<_>>(),
                    vec!["CUSTOM_DIR"]
                );
                assert_eq!(
                    cloned.secret_vars().iter().map(SecretEnvVarName::as_str).collect::<Vec<_>>(),
                    vec!["OPENAI_API_KEY"]
                );
                assert!(cloned.allows_any_secret());
                if let Ok(key) = EnvVarName::try_new("OPENAI_API_KEY") {
                    assert!(cloned.allows_env_var(&key));
                }
            }
        }
    }

    mod try_new {
        use super::*;

        #[test]
        fn canonicalizes_deduplicates_and_enforces_raw_bounds() {
            let policy = ChildEnvPolicy::try_new(
                vec![
                    OperationalEnvProfile::CodexConfig,
                    OperationalEnvProfile::NetworkProxy,
                    OperationalEnvProfile::NetworkProxy,
                ],
                op_vars(&["ZZ_DIR", "AA_DIR", "MM_DIR", "AA_DIR", "A", "AA"]),
                sec_vars(&["Z_KEY", "A_KEY", "M_KEY", "A_KEY", "B", "BB"]),
            );
            assert_eq!(
                policy.as_ref().map(ChildEnvPolicy::profiles),
                Ok(vec![OperationalEnvProfile::NetworkProxy, OperationalEnvProfile::CodexConfig,])
            );
            assert_eq!(
                policy.as_ref().map(|p| {
                    p.operational_vars()
                        .iter()
                        .map(OperationalEnvVarName::as_str)
                        .collect::<Vec<_>>()
                }),
                Ok(vec!["A", "AA", "AA_DIR", "MM_DIR", "ZZ_DIR"])
            );
            assert_eq!(
                policy.as_ref().map(|p| {
                    p.secret_vars().iter().map(SecretEnvVarName::as_str).collect::<Vec<_>>()
                }),
                Ok(vec!["A_KEY", "B", "BB", "M_KEY", "Z_KEY"])
            );
            assert_eq!(policy.as_ref().map(ChildEnvPolicy::allows_any_secret), Ok(true));

            let proxy_ca = ChildEnvPolicy::network_proxy_and_ca();
            assert_eq!(
                proxy_ca.profiles(),
                vec![OperationalEnvProfile::NetworkProxy, OperationalEnvProfile::CaBundle]
            );
            assert!(!proxy_ca.allows_any_secret());

            let codex = ChildEnvPolicy::codex_operational();
            assert_eq!(
                codex.profiles(),
                vec![
                    OperationalEnvProfile::NetworkProxy,
                    OperationalEnvProfile::CaBundle,
                    OperationalEnvProfile::CodexConfig,
                ]
            );
            assert_eq!(proxy_ca.with_profile(OperationalEnvProfile::CodexConfig), codex);
            assert!(!codex.allows_any_secret());

            assert_eq!(
                ChildEnvPolicy::try_new(
                    vec![OperationalEnvProfile::NetworkProxy; MAX_OPERATIONAL_ENV_PROFILES + 1],
                    Vec::new(),
                    Vec::new(),
                ),
                Err(ChildEnvPolicyError::TooManyProfiles {
                    actual: MAX_OPERATIONAL_ENV_PROFILES + 1
                })
            );
            let overflow_ops = OperationalEnvVarName::try_new("CUSTOM_DIR").map(|single_op| {
                ChildEnvPolicy::try_new(
                    Vec::new(),
                    vec![single_op; MAX_OPERATIONAL_ENV_VARS + 1],
                    Vec::new(),
                )
            });
            assert_eq!(
                overflow_ops,
                Ok(Err(ChildEnvPolicyError::TooManyOperationalVars {
                    actual: MAX_OPERATIONAL_ENV_VARS + 1
                }))
            );
            let overflow_secs = SecretEnvVarName::try_new("OPENAI_API_KEY").map(|single_sec| {
                ChildEnvPolicy::try_new(
                    Vec::new(),
                    Vec::new(),
                    vec![single_sec; MAX_SECRET_ENV_VARS + 1],
                )
            });
            assert_eq!(
                overflow_secs,
                Ok(Err(ChildEnvPolicyError::TooManySecretVars { actual: MAX_SECRET_ENV_VARS + 1 }))
            );
        }
    }

    mod try_with_operational_var {
        use super::*;

        #[test]
        fn inserts_in_order_deduplicates_when_full_and_rejects_overflow() {
            let names: Vec<String> =
                (0..MAX_OPERATIONAL_ENV_VARS).rev().map(|idx| format!("OP_VAR_{idx:02}")).collect();
            let filled = names.iter().try_fold(ChildEnvPolicy::minimal(), |acc, name| {
                OperationalEnvVarName::try_new(name.as_str())
                    .ok()
                    .and_then(|var| acc.try_with_operational_var(var).ok())
            });
            let expected_sorted: Vec<String> =
                (0..MAX_OPERATIONAL_ENV_VARS).map(|idx| format!("OP_VAR_{idx:02}")).collect();
            assert_eq!(
                filled.as_ref().map(|p| {
                    p.operational_vars().iter().map(|v| v.as_str().to_owned()).collect::<Vec<_>>()
                }),
                Some(expected_sorted)
            );

            let dup = filled.clone().zip(OperationalEnvVarName::try_new("OP_VAR_15").ok()).map(
                |(p, existing)| {
                    let expected = p.clone();
                    (p.try_with_operational_var(existing), Ok(expected))
                },
            );
            assert_eq!(dup.as_ref().map(|(a, b)| a == b), Some(true));

            let overflow_end = filled
                .clone()
                .zip(OperationalEnvVarName::try_new("ZZ_OVERFLOW").ok())
                .map(|(p, var)| p.try_with_operational_var(var));
            assert_eq!(
                overflow_end,
                Some(Err(ChildEnvPolicyError::TooManyOperationalVars {
                    actual: MAX_OPERATIONAL_ENV_VARS + 1
                }))
            );

            let overflow_mid = filled
                .zip(OperationalEnvVarName::try_new("AA_OVERFLOW").ok())
                .map(|(p, var)| p.try_with_operational_var(var));
            assert_eq!(
                overflow_mid,
                Some(Err(ChildEnvPolicyError::TooManyOperationalVars {
                    actual: MAX_OPERATIONAL_ENV_VARS + 1
                }))
            );

            let appended = OperationalEnvVarName::try_new("AA_FIRST")
                .ok()
                .zip(OperationalEnvVarName::try_new("ZZ_SECOND").ok())
                .and_then(|(first, second)| {
                    ChildEnvPolicy::minimal()
                        .try_with_operational_var(first)
                        .and_then(|p| p.try_with_operational_var(second))
                        .ok()
                });
            assert_eq!(
                appended.as_ref().map(|p| {
                    p.operational_vars()
                        .iter()
                        .map(OperationalEnvVarName::as_str)
                        .collect::<Vec<_>>()
                }),
                Some(vec!["AA_FIRST", "ZZ_SECOND"])
            );
        }
    }

    mod try_with_secret_var {
        use super::*;

        #[test]
        fn inserts_in_order_deduplicates_when_full_and_rejects_overflow() {
            let names: Vec<String> =
                (0..MAX_SECRET_ENV_VARS).rev().map(|idx| format!("SEC_KEY_{idx:02}")).collect();
            let filled = names.iter().try_fold(ChildEnvPolicy::minimal(), |acc, name| {
                SecretEnvVarName::try_new(name.as_str())
                    .ok()
                    .and_then(|var| acc.try_with_secret_var(var).ok())
            });
            let expected_sorted: Vec<String> =
                (0..MAX_SECRET_ENV_VARS).map(|idx| format!("SEC_KEY_{idx:02}")).collect();
            assert_eq!(
                filled.as_ref().map(|p| {
                    p.secret_vars().iter().map(|v| v.as_str().to_owned()).collect::<Vec<_>>()
                }),
                Some(expected_sorted)
            );
            assert_eq!(filled.as_ref().map(ChildEnvPolicy::allows_any_secret), Some(true));

            let dup = filled.clone().zip(SecretEnvVarName::try_new("SEC_KEY_07").ok()).map(
                |(p, existing)| {
                    let expected = p.clone();
                    (p.try_with_secret_var(existing), Ok(expected))
                },
            );
            assert_eq!(dup.as_ref().map(|(a, b)| a == b), Some(true));

            let overflow_end = filled
                .clone()
                .zip(SecretEnvVarName::try_new("ZZ_API_KEY").ok())
                .map(|(p, var)| p.try_with_secret_var(var));
            assert_eq!(
                overflow_end,
                Some(Err(ChildEnvPolicyError::TooManySecretVars {
                    actual: MAX_SECRET_ENV_VARS + 1
                }))
            );

            let overflow_mid = filled
                .zip(SecretEnvVarName::try_new("AA_API_KEY").ok())
                .map(|(p, var)| p.try_with_secret_var(var));
            assert_eq!(
                overflow_mid,
                Some(Err(ChildEnvPolicyError::TooManySecretVars {
                    actual: MAX_SECRET_ENV_VARS + 1
                }))
            );

            let appended = SecretEnvVarName::try_new("AA_API_KEY")
                .ok()
                .zip(SecretEnvVarName::try_new("ZZ_API_KEY").ok())
                .and_then(|(first, second)| {
                    ChildEnvPolicy::minimal()
                        .try_with_secret_var(first)
                        .and_then(|p| p.try_with_secret_var(second))
                        .ok()
                });
            assert_eq!(
                appended.as_ref().map(|p| {
                    p.secret_vars().iter().map(SecretEnvVarName::as_str).collect::<Vec<_>>()
                }),
                Some(vec!["AA_API_KEY", "ZZ_API_KEY"])
            );
        }
    }

    mod profiles {
        use super::*;

        #[test]
        fn lists_enabled_profiles_in_canonical_order() {
            let policy = ChildEnvPolicy::minimal()
                .with_profile(OperationalEnvProfile::CodexConfig)
                .with_profile(OperationalEnvProfile::NetworkProxy);
            assert_eq!(
                policy.profiles(),
                vec![OperationalEnvProfile::NetworkProxy, OperationalEnvProfile::CodexConfig,]
            );
            assert!(policy.has_profile(OperationalEnvProfile::NetworkProxy));
            assert!(!policy.has_profile(OperationalEnvProfile::CaBundle));
            assert!(policy.has_profile(OperationalEnvProfile::CodexConfig));
        }
    }

    mod allows_env_var {
        use super::*;

        fn check_allows(policy: &ChildEnvPolicy, raw: &str, expected: bool) {
            let parsed = EnvVarName::try_new(raw);
            assert_eq!(parsed.as_ref().map(|n| policy.allows_env_var(n)), Ok(expected));
        }

        #[test]
        fn enforces_minimal_operational_and_isolated_secret_boundaries() {
            let minimal = ChildEnvPolicy::minimal();
            for &key in BASE_ALLOWED_CHILD_ENV_EXACT {
                check_allows(&minimal, key, true);
            }
            check_allows(&minimal, "HTTPS_PROXY", false);
            check_allows(&minimal, "SSL_CERT_FILE", false);
            check_allows(&minimal, "CODEX_HOME", false);
            check_allows(&minimal, "OPENAI_API_KEY", false);

            let proxy_ca = ChildEnvPolicy::network_proxy_and_ca();
            for &key in NETWORK_PROXY_ENV_VARS {
                check_allows(&proxy_ca, key, true);
            }
            for &key in CA_BUNDLE_ENV_VARS {
                check_allows(&proxy_ca, key, true);
            }
            check_allows(&proxy_ca, "CODEX_HOME", false);
            check_allows(&proxy_ca, "OPENAI_API_KEY", false);

            let isolated = OperationalEnvVarName::try_new("NODE_EXTRA_CA_CERTS")
                .ok()
                .zip(SecretEnvVarName::try_new("OPENAI_API_KEY").ok())
                .zip(SecretEnvVarName::try_new("STRIPE_LIVE_VAL").ok())
                .zip(SecretEnvVarName::try_new("GEMINI_API_KEY").ok())
                .and_then(|(((op, sec_a), custom_sec_a), sec_b)| {
                    let a = ChildEnvPolicy::codex_operational()
                        .try_with_operational_var(op)
                        .and_then(|p| p.try_with_secret_var(sec_a))
                        .and_then(|p| p.try_with_secret_var(custom_sec_a))
                        .ok();
                    let b = ChildEnvPolicy::network_proxy_and_ca().try_with_secret_var(sec_b).ok();
                    a.zip(b)
                });
            assert_eq!(
                isolated.as_ref().map(|(a, b)| {
                    check_allows(a, "CODEX_HOME", true);
                    check_allows(a, "NODE_EXTRA_CA_CERTS", true);
                    check_allows(a, "OPENAI_API_KEY", true);
                    check_allows(a, "STRIPE_LIVE_VAL", true);
                    check_allows(a, "GEMINI_API_KEY", false);
                    check_allows(a, "AWS_SECRET_ACCESS_KEY", false);
                    check_allows(a, "UNDECLARED_VAR", false);

                    check_allows(b, "GEMINI_API_KEY", true);
                    check_allows(b, "OPENAI_API_KEY", false);
                    check_allows(b, "STRIPE_LIVE_VAL", false);
                    check_allows(b, "CODEX_HOME", false);
                    check_allows(b, "NODE_EXTRA_CA_CERTS", false);
                }),
                Some(())
            );
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            #[test]
            fn serializes_profiles_and_canonical_var_lists() {
                let encoded = OperationalEnvVarName::try_new("NODE_EXTRA_CA_CERTS")
                    .ok()
                    .zip(SecretEnvVarName::try_new("OPENAI_API_KEY").ok())
                    .and_then(|(op, sec)| {
                        ChildEnvPolicy::network_proxy_and_ca()
                            .try_with_operational_var(op)
                            .and_then(|p| p.try_with_secret_var(sec))
                            .ok()
                    })
                    .and_then(|policy| serde_json::to_string(&policy).ok());
                assert_eq!(
                    encoded.as_deref(),
                    Some(
                        r#"{"profiles":["network-proxy","ca-bundle"],"operational_vars":["NODE_EXTRA_CA_CERTS"],"secret_vars":["OPENAI_API_KEY"]}"#
                    )
                );
            }
        }

        mod deserialize {
            use super::*;

            #[test]
            fn deserializes_valid_canonicalizes_and_rejects_violations() {
                let empty = serde_json::from_str::<ChildEnvPolicy>("{}");
                assert_eq!(empty.ok(), Some(ChildEnvPolicy::minimal()));

                let json = r#"{"profiles":["ca-bundle","network-proxy"],"operational_vars":["Z_DIR","A_DIR","A_DIR"],"secret_vars":["OPENAI_API_KEY"]}"#;
                let parsed = serde_json::from_str::<ChildEnvPolicy>(json).ok();
                assert_eq!(
                    parsed.as_ref().map(ChildEnvPolicy::profiles),
                    Some(vec![
                        OperationalEnvProfile::NetworkProxy,
                        OperationalEnvProfile::CaBundle,
                    ])
                );
                assert_eq!(
                    parsed.as_ref().map(|p| {
                        p.operational_vars()
                            .iter()
                            .map(OperationalEnvVarName::as_str)
                            .collect::<Vec<_>>()
                    }),
                    Some(vec!["A_DIR", "Z_DIR"])
                );
                assert_eq!(
                    parsed.as_ref().map(|p| {
                        p.secret_vars().iter().map(SecretEnvVarName::as_str).collect::<Vec<_>>()
                    }),
                    Some(vec!["OPENAI_API_KEY"])
                );

                // Exact-limit arrays succeed cleanly for all three bounded collections.
                let exact_ops: Vec<String> =
                    (0..MAX_OPERATIONAL_ENV_VARS).map(|i| format!("OP_VAR_{i:02}")).collect();
                let exact_secs: Vec<String> =
                    (0..MAX_SECRET_ENV_VARS).map(|i| format!("SEC_KEY_{i:02}")).collect();
                let exact_json = serde_json::json!({
                    "profiles": ["network-proxy", "ca-bundle", "codex-config"],
                    "operational_vars": exact_ops,
                    "secret_vars": exact_secs,
                })
                .to_string();
                let exact_parsed = serde_json::from_str::<ChildEnvPolicy>(&exact_json).ok();
                assert_eq!(exact_parsed.as_ref().map(|p| p.profiles().len()), Some(3));
                assert_eq!(
                    exact_parsed.as_ref().map(|p| p.operational_vars().len()),
                    Some(MAX_OPERATIONAL_ENV_VARS)
                );
                assert_eq!(
                    exact_parsed.as_ref().map(|p| p.secret_vars().len()),
                    Some(MAX_SECRET_ENV_VARS)
                );

                // Streaming bounds fail immediately on element `max + 1` before
                // deserializing the excess element's value (even if malformed).
                let excess_profiles = serde_json::from_str::<ChildEnvPolicy>(
                    r#"{"profiles":["network-proxy","ca-bundle","codex-config",123]}"#,
                );
                assert!(
                    excess_profiles
                        .as_ref()
                        .is_err_and(|e| e.to_string().contains("exceeds maximum 3"))
                );

                let mut over_ops: Vec<serde_json::Value> = (0..MAX_OPERATIONAL_ENV_VARS)
                    .map(|i| serde_json::Value::String(format!("OP_VAR_{i:02}")))
                    .collect();
                over_ops.push(serde_json::json!(999));
                let excess_ops = serde_json::from_str::<ChildEnvPolicy>(
                    &serde_json::json!({ "operational_vars": over_ops }).to_string(),
                );
                assert!(
                    excess_ops
                        .as_ref()
                        .is_err_and(|e| e.to_string().contains("exceeds maximum 32"))
                );

                let mut over_secs: Vec<serde_json::Value> = (0..MAX_SECRET_ENV_VARS)
                    .map(|i| serde_json::Value::String(format!("SEC_KEY_{i:02}")))
                    .collect();
                over_secs.push(serde_json::json!(999));
                let excess_secs = serde_json::from_str::<ChildEnvPolicy>(
                    &serde_json::json!({ "secret_vars": over_secs }).to_string(),
                );
                assert!(
                    excess_secs
                        .as_ref()
                        .is_err_and(|e| e.to_string().contains("exceeds maximum 16"))
                );

                // Non-sequence field values hit Visitor::expecting for each bounded field.
                for (bad_field_json, expected_substr) in [
                    (r#"{"profiles":123}"#, "operational environment profiles"),
                    (r#"{"operational_vars":123}"#, "operational environment variables"),
                    (r#"{"secret_vars":123}"#, "secret environment variables"),
                ] {
                    let err = serde_json::from_str::<ChildEnvPolicy>(bad_field_json);
                    assert!(
                        err.as_ref().is_err_and(|e| e.to_string().contains(expected_substr)),
                        "expected `{expected_substr}` in error for `{bad_field_json}`"
                    );
                }

                let extra_err = serde_json::from_str::<ChildEnvPolicy>(r#"{"extra":true}"#);
                assert!(extra_err.as_ref().is_err_and(|e| e.to_string().contains("unknown field")));
                let secret_op_err = serde_json::from_str::<ChildEnvPolicy>(
                    r#"{"operational_vars":["OPENAI_API_KEY"]}"#,
                );
                assert!(secret_op_err.as_ref().is_err_and(|e| e.to_string().contains("secret")));
                let bad_type_err = serde_json::from_str::<ChildEnvPolicy>("123");
                assert!(bad_type_err.is_err());
            }
        }
    }
}

mod secret_env_var_name {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn accepts_valid_secret_and_general_names_and_rejects_invalid() {
            let openai = SecretEnvVarName::try_new("OPENAI_API_KEY");
            assert_eq!(openai.as_ref().map(SecretEnvVarName::as_str), Ok("OPENAI_API_KEY"));
            assert_eq!(openai.as_ref().map(|v| v.as_env_var_name().as_str()), Ok("OPENAI_API_KEY"));

            let gemini = SecretEnvVarName::try_new("GEMINI_API_KEY");
            assert_eq!(gemini.as_ref().map(SecretEnvVarName::as_str), Ok("GEMINI_API_KEY"));

            assert_eq!(SecretEnvVarName::try_new(""), Err(EnvVarNameError::ByteLen { actual: 0 }));
            assert_eq!(SecretEnvVarName::try_new("9BAD"), Err(EnvVarNameError::LeadingDigit));
            assert_eq!(SecretEnvVarName::try_new("BAD=VAL"), Err(EnvVarNameError::InvalidChar));
        }
    }

    mod clone {
        use super::*;

        #[test]
        fn clones_preserving_exact_secret_name() {
            let parsed = SecretEnvVarName::try_new("OPENAI_API_KEY");
            assert!(parsed.is_ok());
            if let Ok(name) = parsed {
                let cloned = name.clone();
                assert_eq!(cloned, name);
                assert_eq!(cloned.as_str(), "OPENAI_API_KEY");
            }
        }
    }

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                #[test]
                fn formats_inner_secret_name() {
                    let name = SecretEnvVarName::try_new("GEMINI_API_KEY").ok();
                    assert_eq!(
                        name.as_ref().map(ToString::to_string).as_deref(),
                        Some("GEMINI_API_KEY")
                    );
                }
            }
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn parses_valid_and_rejects_invalid_names() {
            assert_eq!(
                SecretEnvVarName::from_str("OPENAI_API_KEY").as_ref().map(SecretEnvVarName::as_str),
                Ok("OPENAI_API_KEY")
            );
            assert_eq!(SecretEnvVarName::from_str("1KEY"), Err(EnvVarNameError::LeadingDigit));
        }
    }

    mod try_from {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn converts_str_and_rejects_invalid_names() {
                assert_eq!(
                    SecretEnvVarName::try_from("ANTHROPIC_API_KEY")
                        .as_ref()
                        .map(SecretEnvVarName::as_str),
                    Ok("ANTHROPIC_API_KEY")
                );
                assert_eq!(
                    SecretEnvVarName::try_from("BAD=KEY"),
                    Err(EnvVarNameError::InvalidChar)
                );
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            #[test]
            fn serializes_as_json_string() {
                let name = SecretEnvVarName::try_new("OPENAI_API_KEY").ok();
                let encoded = name.as_ref().and_then(|v| serde_json::to_string(v).ok());
                assert_eq!(encoded.as_deref(), Some("\"OPENAI_API_KEY\""));
            }
        }

        mod deserialize {
            use super::*;

            #[test]
            fn deserializes_valid_and_rejects_invalid_json() {
                let parsed = serde_json::from_str::<SecretEnvVarName>("\"OPENAI_API_KEY\"");
                assert_eq!(
                    parsed.as_ref().map(SecretEnvVarName::as_str).ok(),
                    Some("OPENAI_API_KEY")
                );
                assert!(serde_json::from_str::<SecretEnvVarName>("\"1BAD\"").is_err());
                assert!(serde_json::from_str::<SecretEnvVarName>("123").is_err());
            }
        }
    }
}

mod operational_env_var_name_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                #[test]
                fn displays_both_invalid_name_and_secret_like_variants() {
                    let invalid =
                        OperationalEnvVarNameError::InvalidName(EnvVarNameError::LeadingDigit);
                    assert!(invalid.to_string().contains("digit"));

                    let secret = OperationalEnvVarNameError::SecretLikeName;
                    assert!(secret.to_string().contains("secret"));

                    for err in [invalid, secret] {
                        let dyn_err: &dyn core::error::Error = &err;
                        assert_eq!(dyn_err.to_string(), err.to_string());
                    }
                }
            }
        }
    }
}

mod operational_env_var_name {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn accepts_operational_names_and_rejects_invalid_or_secret_names() {
            let codex = OperationalEnvVarName::try_new("CODEX_HOME");
            assert_eq!(codex.as_ref().map(OperationalEnvVarName::as_str), Ok("CODEX_HOME"));
            assert_eq!(codex.as_ref().map(|v| v.as_env_var_name().as_str()), Ok("CODEX_HOME"));

            assert_eq!(
                OperationalEnvVarName::try_new("9BAD"),
                Err(OperationalEnvVarNameError::InvalidName(EnvVarNameError::LeadingDigit))
            );
            assert_eq!(
                OperationalEnvVarName::try_new("OPENAI_API_KEY"),
                Err(OperationalEnvVarNameError::SecretLikeName)
            );
            assert_eq!(
                OperationalEnvVarName::try_new("aws_secret_access_key"),
                Err(OperationalEnvVarNameError::SecretLikeName)
            );
            assert_eq!(
                OperationalEnvVarName::try_new("GITHUB_TOKEN"),
                Err(OperationalEnvVarNameError::SecretLikeName)
            );
        }
    }

    mod clone {
        use super::*;

        #[test]
        fn clones_preserving_exact_operational_name() {
            let parsed = OperationalEnvVarName::try_new("NODE_EXTRA_CA_CERTS");
            assert!(parsed.is_ok());
            if let Ok(name) = parsed {
                let cloned = name.clone();
                assert_eq!(cloned, name);
                assert_eq!(cloned.as_str(), "NODE_EXTRA_CA_CERTS");
            }
        }
    }

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                #[test]
                fn formats_inner_operational_name() {
                    let name = OperationalEnvVarName::try_new("CODEX_HOME").ok();
                    assert_eq!(
                        name.as_ref().map(ToString::to_string).as_deref(),
                        Some("CODEX_HOME")
                    );
                }
            }
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn parses_operational_and_rejects_secret_names() {
            assert_eq!(
                OperationalEnvVarName::from_str("CODEX_HOME")
                    .as_ref()
                    .map(OperationalEnvVarName::as_str),
                Ok("CODEX_HOME")
            );
            assert_eq!(
                OperationalEnvVarName::from_str("GEMINI_API_KEY"),
                Err(OperationalEnvVarNameError::SecretLikeName)
            );
        }
    }

    mod try_from {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn converts_str_and_rejects_secret_names() {
                assert_eq!(
                    OperationalEnvVarName::try_from("SSL_CERT_FILE")
                        .as_ref()
                        .map(OperationalEnvVarName::as_str),
                    Ok("SSL_CERT_FILE")
                );
                assert_eq!(
                    OperationalEnvVarName::try_from("DB_PASSWORD"),
                    Err(OperationalEnvVarNameError::SecretLikeName)
                );
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            #[test]
            fn serializes_as_json_string() {
                let name = OperationalEnvVarName::try_new("CODEX_HOME").ok();
                let encoded = name.as_ref().and_then(|v| serde_json::to_string(v).ok());
                assert_eq!(encoded.as_deref(), Some("\"CODEX_HOME\""));
            }
        }

        mod deserialize {
            use super::*;

            #[test]
            fn deserializes_operational_and_rejects_secret_or_invalid_json() {
                let parsed = serde_json::from_str::<OperationalEnvVarName>("\"CODEX_HOME\"");
                assert_eq!(
                    parsed.as_ref().map(OperationalEnvVarName::as_str).ok(),
                    Some("CODEX_HOME")
                );
                assert!(
                    serde_json::from_str::<OperationalEnvVarName>("\"OPENAI_API_KEY\"").is_err()
                );
                assert!(serde_json::from_str::<OperationalEnvVarName>("\"1BAD\"").is_err());
                assert!(serde_json::from_str::<OperationalEnvVarName>("123").is_err());
            }
        }
    }
}

mod operational_env_profile {
    use super::*;

    mod env_vars {
        use super::*;

        #[test]
        fn maps_every_closed_profile_to_valid_non_secret_names_and_round_trips_wire() {
            assert_eq!(OperationalEnvProfile::members().len(), 3);
            assert_eq!(OperationalEnvProfile::NetworkProxy.env_vars(), NETWORK_PROXY_ENV_VARS);
            assert_eq!(OperationalEnvProfile::CaBundle.env_vars(), CA_BUNDLE_ENV_VARS);
            assert_eq!(OperationalEnvProfile::CodexConfig.env_vars(), CODEX_CONFIG_ENV_VARS);

            for &key in BASE_ALLOWED_CHILD_ENV_EXACT {
                assert_eq!(
                    EnvVarName::try_new(key).as_ref().map(EnvVarName::is_secret_like),
                    Ok(false),
                    "baseline key `{key}` must be valid and non-secret"
                );
            }

            for (idx, &profile) in OperationalEnvProfile::members().iter().enumerate() {
                let wire = profile.as_str();
                assert_eq!(profile.to_string(), wire);
                assert_eq!(OperationalEnvProfile::verus_from_index(idx), Some(profile));
                assert_eq!(
                    OperationalEnvProfile::verus_parse_bytes(wire.as_bytes()),
                    Some(profile)
                );
                assert_eq!(OperationalEnvProfile::parse(wire), Ok(profile));
                assert_eq!(OperationalEnvProfile::from_str(wire), Ok(profile));
                let encoded = serde_json::to_string(&profile).ok();
                assert_eq!(
                    encoded
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<OperationalEnvProfile>(s).ok()),
                    Some(profile)
                );
                for &key in profile.env_vars() {
                    assert_eq!(
                        EnvVarName::try_new(key).as_ref().map(EnvVarName::is_secret_like),
                        Ok(false),
                        "profile key `{key}` must be valid and non-secret"
                    );
                }
            }
            assert_eq!(OperationalEnvProfile::verus_from_index(3), None);
            assert_eq!(OperationalEnvProfile::verus_parse_bytes(b"unknown"), None);
            assert!(OperationalEnvProfile::parse("unknown").is_err());
            assert!(OperationalEnvProfile::from_str("unknown").is_err());
            assert!(serde_json::from_str::<OperationalEnvProfile>("\"unknown\"").is_err());
            assert!(serde_json::from_str::<OperationalEnvProfile>("123").is_err());
            assert!(schemars::schema_for!(OperationalEnvProfile).as_object().is_some());
        }
    }
}

mod env_var_name_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                #[test]
                fn displays_every_variant_with_detail() {
                    let byte_len = EnvVarNameError::ByteLen { actual: 0 };
                    assert!(byte_len.to_string().contains('0'));
                    assert!(byte_len.to_string().contains("128"));

                    let invalid = EnvVarNameError::InvalidChar;
                    assert!(invalid.to_string().contains("ASCII"));

                    let leading = EnvVarNameError::LeadingDigit;
                    assert!(leading.to_string().contains("digit"));

                    for err in [byte_len, invalid, leading] {
                        let dyn_err: &dyn core::error::Error = &err;
                        assert_eq!(dyn_err.to_string(), err.to_string());
                    }
                }
            }
        }
    }
}

mod env_var_name {
    use super::*;

    mod try_new {
        use super::*;

        #[test]
        fn accepts_valid_posix_names_and_rejects_invalid_inputs() {
            let upper = EnvVarName::try_new("OPENAI_API_KEY");
            assert_eq!(upper.as_ref().map(EnvVarName::as_str), Ok("OPENAI_API_KEY"));

            let lower = EnvVarName::try_new("https_proxy");
            assert_eq!(lower.as_ref().map(EnvVarName::as_str), Ok("https_proxy"));

            let underscore = EnvVarName::try_new("_PRIVATE_09_z");
            assert_eq!(underscore.as_ref().map(EnvVarName::as_str), Ok("_PRIVATE_09_z"));

            let max_len = "A".repeat(MAX_ENV_VAR_NAME_BYTES);
            assert_eq!(
                EnvVarName::try_new(max_len.clone()).as_ref().map(EnvVarName::as_str),
                Ok(max_len.as_str())
            );

            assert_eq!(EnvVarName::try_new(""), Err(EnvVarNameError::ByteLen { actual: 0 }));
            assert_eq!(
                EnvVarName::try_new("A".repeat(MAX_ENV_VAR_NAME_BYTES + 1)),
                Err(EnvVarNameError::ByteLen { actual: MAX_ENV_VAR_NAME_BYTES + 1 })
            );

            for leading_digit in ["0", "0ABC", "5_VAR", "9Z"] {
                assert_eq!(EnvVarName::try_new(leading_digit), Err(EnvVarNameError::LeadingDigit));
            }

            for invalid in [
                "FOO=BAR", "FOO BAR", " FOO", "FOO ", "FOO\0BAR", "FOO\nBAR", "FOO-BAR", "FOO.BAR",
                "CAFÉ",
            ] {
                assert_eq!(EnvVarName::try_new(invalid), Err(EnvVarNameError::InvalidChar));
            }
        }

        #[test]
        fn classifies_secret_tokens_case_insensitively_and_allows_operational_names() {
            for secret in [
                "KEY",
                "api_key",
                "OPENAI_API_KEY",
                "MY_SECRET_VAL",
                "secret",
                "GH_TOKEN",
                "token_a",
                "DB_PASSWORD",
                "password",
                "HTTP_PASSWD",
                "passwd",
                "GOOGLE_APPLICATION_CREDENTIALS",
                "credential",
                "PROXY_AUTH",
                "auth",
                "SESSION_COOKIE",
                "cookie",
                "RSA_PRIVATE_PEM",
                "private",
                "SSH_PASSPHRASE",
                "passphrase",
                "OPENRESPONSES_BEARER",
                "bearer",
                "a_z_key_0",
            ] {
                let parsed = EnvVarName::try_new(secret).ok();
                assert_eq!(
                    parsed.as_ref().map(EnvVarName::is_secret_like),
                    Some(true),
                    "expected secret-like classification for `{secret}`"
                );
            }

            for non_secret in [
                "A",
                "PATH",
                "HOME",
                "HTTP_PROXY",
                "https_proxy",
                "ALL_PROXY",
                "NO_PROXY",
                "SSL_CERT_FILE",
                "SSL_CERT_DIR",
                "CURL_CA_BUNDLE",
                "CODEX_HOME",
                "XDG_CONFIG_HOME",
                "Z_09_a",
                "KE",
                "PAS",
            ] {
                let parsed = EnvVarName::try_new(non_secret).ok();
                assert_eq!(
                    parsed.as_ref().map(EnvVarName::is_secret_like),
                    Some(false),
                    "expected non-secret classification for `{non_secret}`"
                );
            }
        }
    }

    mod clone {
        use super::*;

        #[test]
        fn clones_preserving_exact_name() {
            let parsed = EnvVarName::try_new("CODEX_HOME");
            assert!(parsed.is_ok());
            if let Ok(name) = parsed {
                let cloned = name.clone();
                assert_eq!(cloned, name);
                assert_eq!(cloned.as_str(), "CODEX_HOME");
            }
        }
    }

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                #[test]
                fn formats_inner_name() {
                    let name = EnvVarName::try_new("SSL_CERT_FILE").ok();
                    assert_eq!(
                        name.as_ref().map(ToString::to_string).as_deref(),
                        Some("SSL_CERT_FILE")
                    );
                }
            }
        }
    }

    mod from_str {
        use super::*;

        #[test]
        fn parses_valid_and_rejects_invalid() {
            assert_eq!(
                EnvVarName::from_str("CODEX_HOME").as_ref().map(EnvVarName::as_str),
                Ok("CODEX_HOME")
            );
            assert_eq!(EnvVarName::from_str("9BAD"), Err(EnvVarNameError::LeadingDigit));
        }
    }

    mod try_from {
        use super::*;

        mod str {
            use super::*;

            #[test]
            fn converts_str_and_rejects_invalid() {
                assert_eq!(
                    EnvVarName::try_from("SSL_CERT_FILE").as_ref().map(EnvVarName::as_str),
                    Ok("SSL_CERT_FILE")
                );
                assert_eq!(EnvVarName::try_from("BAD=1"), Err(EnvVarNameError::InvalidChar));
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            #[test]
            fn serializes_as_json_string() {
                let name = EnvVarName::try_new("OPENAI_API_KEY").ok();
                let encoded = name.as_ref().and_then(|v| serde_json::to_string(v).ok());
                assert_eq!(encoded.as_deref(), Some("\"OPENAI_API_KEY\""));
            }
        }

        mod deserialize {
            use super::*;

            #[test]
            fn deserializes_valid_and_rejects_invalid_json() {
                let parsed = serde_json::from_str::<EnvVarName>("\"OPENAI_API_KEY\"");
                assert_eq!(parsed.as_ref().map(EnvVarName::as_str).ok(), Some("OPENAI_API_KEY"));
                assert!(serde_json::from_str::<EnvVarName>("\"1BAD\"").is_err());
                assert!(serde_json::from_str::<EnvVarName>("\"BAD=1\"").is_err());
                assert!(serde_json::from_str::<EnvVarName>("123").is_err());
            }
        }
    }
}

mod shared_build_cache_mode {
    use super::super::{
        ChildEnvPolicy, OperationalEnvVarName, SecretEnvVarName, SharedBuildCacheMode,
        SharedBuildCacheModeError,
    };
    use super::*;
    use crate::runner::WorkingDir;

    #[test]
    fn covers_modes_env_injection_parsing_display_and_serde() {
        let disabled = SharedBuildCacheMode::default();
        assert!(disabled.is_disabled());
        assert!(!disabled.is_enabled());
        assert_eq!(disabled.mode_name(), "disabled");
        assert_eq!(disabled.injected_env_var(), None);
        assert_eq!(disabled.to_string(), "disabled");
        assert_eq!(
            SharedBuildCacheMode::from_str(" disabled "),
            Ok(SharedBuildCacheMode::Disabled)
        );

        let sccache = SharedBuildCacheMode::Sccache;
        assert!(!sccache.is_disabled());
        assert!(sccache.is_enabled());
        assert_eq!(sccache.mode_name(), "sccache");
        assert_eq!(sccache.injected_env_var(), Some(("RUSTC_WRAPPER", "sccache")));
        assert_eq!(sccache.to_string(), "sccache");
        assert_eq!(SharedBuildCacheMode::from_str("sccache"), Ok(sccache.clone()));

        let dir = WorkingDir::try_new("/tmp/shared-target".to_owned()).ok();
        let target = dir.clone().map(SharedBuildCacheMode::SharedTargetDir);
        assert_eq!(target.as_ref().map(SharedBuildCacheMode::mode_name), Some("target-dir"));
        assert_eq!(target.as_ref().map(SharedBuildCacheMode::is_enabled), Some(true));
        assert_eq!(
            target.as_ref().and_then(SharedBuildCacheMode::injected_env_var),
            Some(("CARGO_TARGET_DIR", "/tmp/shared-target"))
        );
        assert_eq!(
            target.as_ref().map(ToString::to_string).as_deref(),
            Some("target-dir:/tmp/shared-target")
        );
        assert_eq!(SharedBuildCacheMode::from_str("target-dir:/tmp/shared-target").ok(), target);

        let err_unknown = SharedBuildCacheMode::from_str("bogus");
        assert!(matches!(err_unknown, Err(SharedBuildCacheModeError::UnknownMode(_))));
        assert!(err_unknown.err().is_some_and(|e| e.to_string().contains("bogus")));

        let err_dir = SharedBuildCacheMode::from_str("target-dir:");
        assert!(matches!(err_dir, Err(SharedBuildCacheModeError::InvalidTargetDir(_))));
        assert!(err_dir.err().is_some_and(|e| e.to_string().contains("invalid shared target")));

        // Policy round-trip with build_cache enabled and omitted when disabled.
        let base_json = serde_json::to_string(&ChildEnvPolicy::minimal()).ok();
        assert!(base_json.as_ref().is_some_and(|j| !j.contains("build_cache")));
        let with_cache = ChildEnvPolicy::minimal().with_build_cache(sccache.clone());
        assert_eq!(with_cache.build_cache(), &sccache);
        let cache_json = serde_json::to_string(&with_cache).ok();
        assert_eq!(
            cache_json.as_deref().and_then(|j| serde_json::from_str::<ChildEnvPolicy>(j).ok()),
            Some(with_cache.clone())
        );
        assert!(serde_json::from_str::<SharedBuildCacheMode>("\"unknown\"").is_err());
        assert!(serde_json::from_str::<SharedBuildCacheMode>("123").is_err());

        // Preserved across operational and secret additions (including duplicate idempotency).
        let op = OperationalEnvVarName::try_new("RUST_LOG").ok();
        let sec = SecretEnvVarName::try_new("MY_API_KEY").ok();
        if let (Some(op), Some(sec)) = (op, sec) {
            let p1 = with_cache.clone().try_with_operational_var(op.clone()).ok();
            let p2 = p1.and_then(|p| p.try_with_operational_var(op).ok());
            let p3 = p2.and_then(|p| p.try_with_secret_var(sec.clone()).ok());
            let p4 = p3.and_then(|p| p.try_with_secret_var(sec).ok());
            assert_eq!(p4.as_ref().map(ChildEnvPolicy::build_cache), Some(&sccache));
        }
    }
}
