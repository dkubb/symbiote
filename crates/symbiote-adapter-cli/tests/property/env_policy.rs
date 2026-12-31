use core::str::FromStr;

use proptest::prelude::*;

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

                proptest! {
                    #[test]
                    fn displays_actual_and_limit_for_every_variant(actual in 1usize..=128) {
                        let p = ChildEnvPolicyError::TooManyProfiles { actual };
                        prop_assert!(p.to_string().contains(&actual.to_string()));
                        let o = ChildEnvPolicyError::TooManyOperationalVars { actual };
                        prop_assert!(o.to_string().contains(&actual.to_string()));
                        let s = ChildEnvPolicyError::TooManySecretVars { actual };
                        prop_assert!(s.to_string().contains(&actual.to_string()));
                    }
                }
            }
        }
    }
}

mod child_env_policy {
    use super::*;

    mod default {
        use super::*;

        proptest! {
            #[test]
            fn never_allows_any_secret_name(
                prefix in "[A-Za-z_][A-Za-z0-9_]{0,6}",
                token_idx in 0usize..5,
            ) {
                const TOKENS: [&str; 5] = ["KEY", "SECRET", "TOKEN", "PASSWORD", "AUTH"];
                let policy = ChildEnvPolicy::default();
                let name = format!("{prefix}_{}", TOKENS[token_idx]);
                let parsed = EnvVarName::try_new(name);
                prop_assert_eq!(parsed.as_ref().map(|p| policy.allows_env_var(p)), Ok(false));
                prop_assert!(!policy.allows_any_secret());
                prop_assert_eq!(policy.profiles(), Vec::<OperationalEnvProfile>::new());
                prop_assert!(policy.operational_vars().is_empty());
                prop_assert!(policy.secret_vars().is_empty());
            }
        }
    }

    mod clone {
        use super::*;

        proptest! {
            #[test]
            fn clone_equals_original(profile_idx in 0usize..3, op_idx in 0u8..8, sec_idx in 0u8..8) {
                let profile = OperationalEnvProfile::members()[profile_idx];
                let op = OperationalEnvVarName::try_new(format!("CUSTOM_OP_{op_idx:02}"));
                let sec = SecretEnvVarName::try_new(format!("CUSTOM_KEY_{sec_idx:02}"));
                prop_assert!(op.is_ok());
                prop_assert!(sec.is_ok());
                if let (Ok(op), Ok(sec)) = (op, sec) {
                    let built = ChildEnvPolicy::minimal()
                        .with_profile(profile)
                        .try_with_operational_var(op)
                        .and_then(|p| p.try_with_secret_var(sec));
                    prop_assert!(built.is_ok());
                    if let Ok(policy) = built {
                        let cloned = policy.clone();
                        prop_assert_eq!(cloned.clone(), policy.clone());
                        prop_assert_eq!(cloned.profiles(), policy.profiles());
                        prop_assert_eq!(cloned.operational_vars(), policy.operational_vars());
                        prop_assert_eq!(cloned.secret_vars(), policy.secret_vars());
                        prop_assert!(cloned.allows_any_secret());
                    }
                }
            }
        }
    }

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn canonicalizes_order_and_rejects_oversized_raw_inputs(
                stem in "CUSTOM_[0-9]{1,8}",
                suffix in "[0-9]{1,4}",
                extra_profiles in 1usize..=4,
                extra_ops in 1usize..=4,
                extra_secs in 1usize..=4,
            ) {
                let longer = format!("{stem}_{suffix}");
                let higher = format!("ZZ_{suffix}");
                let names = [&longer, &stem, &higher, &stem];
                let ops = names
                    .map(|name| OperationalEnvVarName::try_new(name.as_str()))
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let secs = names
                    .map(|name| SecretEnvVarName::try_new(name.as_str()))
                    .into_iter()
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(|err| TestCaseError::fail(err.to_string()))?;
                let p1 = ChildEnvPolicy::try_new(
                    vec![
                        OperationalEnvProfile::CodexConfig,
                        OperationalEnvProfile::NetworkProxy,
                    ],
                    ops.clone(),
                    secs.clone(),
                );
                let p2 = ChildEnvPolicy::try_new(
                    vec![
                        OperationalEnvProfile::NetworkProxy,
                        OperationalEnvProfile::CodexConfig,
                    ],
                    ops.into_iter().rev().collect(),
                    secs.into_iter().rev().collect(),
                );
                prop_assert_eq!(&p1, &p2);
                let p1 = p1.map_err(|err| TestCaseError::fail(err.to_string()))?;
                let expected = [stem.as_str(), longer.as_str(), higher.as_str()];
                prop_assert_eq!(
                    p1.operational_vars().iter().map(OperationalEnvVarName::as_str).collect::<Vec<_>>(),
                    expected
                );
                prop_assert_eq!(
                    p1.secret_vars().iter().map(SecretEnvVarName::as_str).collect::<Vec<_>>(),
                    expected
                );

                prop_assert_eq!(
                    ChildEnvPolicy::try_new(
                        vec![
                            OperationalEnvProfile::NetworkProxy;
                            MAX_OPERATIONAL_ENV_PROFILES + extra_profiles
                        ],
                        Vec::new(),
                        Vec::new(),
                    ),
                    Err(ChildEnvPolicyError::TooManyProfiles {
                        actual: MAX_OPERATIONAL_ENV_PROFILES + extra_profiles
                    })
                );

                let op = OperationalEnvVarName::try_new("CUSTOM_DIR");
                prop_assert!(op.is_ok());
                if let Ok(op) = op {
                    prop_assert_eq!(
                        ChildEnvPolicy::try_new(
                            Vec::new(),
                            vec![op; MAX_OPERATIONAL_ENV_VARS + extra_ops],
                            Vec::new(),
                        ),
                        Err(ChildEnvPolicyError::TooManyOperationalVars {
                            actual: MAX_OPERATIONAL_ENV_VARS + extra_ops
                        })
                    );
                }

                let sec = SecretEnvVarName::try_new("OPENAI_API_KEY");
                prop_assert!(sec.is_ok());
                if let Ok(sec) = sec {
                    prop_assert_eq!(
                        ChildEnvPolicy::try_new(
                            Vec::new(),
                            Vec::new(),
                            vec![sec; MAX_SECRET_ENV_VARS + extra_secs],
                        ),
                        Err(ChildEnvPolicyError::TooManySecretVars {
                            actual: MAX_SECRET_ENV_VARS + extra_secs
                        })
                    );
                }
            }
        }
    }

    mod try_with_operational_var {
        use super::*;

        proptest! {
            #[test]
            fn insertion_is_idempotent_and_order_independent(a in 0u8..16, b in 0u8..16) {
                let name_a = format!("CUSTOM_DIR_{a:02}");
                let name_b = format!("CUSTOM_DIR_{b:02}");
                let va = OperationalEnvVarName::try_new(name_a.clone());
                let vb = OperationalEnvVarName::try_new(name_b.clone());
                prop_assert!(va.is_ok());
                prop_assert!(vb.is_ok());
                if let (Ok(va), Ok(vb)) = (va, vb) {
                    let p1 = ChildEnvPolicy::minimal()
                        .try_with_operational_var(va.clone())
                        .and_then(|p| p.try_with_operational_var(vb.clone()));
                    let p2 = ChildEnvPolicy::minimal()
                        .try_with_operational_var(vb)
                        .and_then(|p| p.try_with_operational_var(va));
                    prop_assert!(p1.is_ok());
                    prop_assert_eq!(p1.clone(), p2);
                    if let Ok(policy) = p1 {
                        let mut expected = vec![name_a, name_b];
                        expected.sort();
                        expected.dedup();
                        let actual: Vec<String> = policy
                            .operational_vars()
                            .iter()
                            .map(|v| v.as_str().to_owned())
                            .collect();
                        prop_assert_eq!(actual, expected);
                    }
                }
            }
        }
    }

    mod try_with_secret_var {
        use super::*;

        proptest! {
            #[test]
            fn insertion_is_idempotent_and_order_independent(a in 0u8..16, b in 0u8..16) {
                let name_a = format!("PROVIDER_{a:02}_API_KEY");
                let name_b = format!("PROVIDER_{b:02}_API_KEY");
                let va = SecretEnvVarName::try_new(name_a.clone());
                let vb = SecretEnvVarName::try_new(name_b.clone());
                prop_assert!(va.is_ok());
                prop_assert!(vb.is_ok());
                if let (Ok(va), Ok(vb)) = (va, vb) {
                    let p1 = ChildEnvPolicy::minimal()
                        .try_with_secret_var(va.clone())
                        .and_then(|p| p.try_with_secret_var(vb.clone()));
                    let p2 = ChildEnvPolicy::minimal()
                        .try_with_secret_var(vb)
                        .and_then(|p| p.try_with_secret_var(va));
                    prop_assert!(p1.is_ok());
                    prop_assert_eq!(p1.clone(), p2);
                    if let Ok(policy) = p1 {
                        let mut expected = vec![name_a, name_b];
                        expected.sort();
                        expected.dedup();
                        let actual: Vec<String> = policy
                            .secret_vars()
                            .iter()
                            .map(|v| v.as_str().to_owned())
                            .collect();
                        prop_assert_eq!(actual, expected);
                    }
                }
            }
        }
    }

    mod profiles {
        use super::*;

        proptest! {
            #[test]
            fn matches_has_profile_for_every_member(mask in 0u8..8) {
                let mut policy = ChildEnvPolicy::minimal();
                for (idx, &profile) in OperationalEnvProfile::members().iter().enumerate() {
                    if (mask & (1u8 << idx)) != 0 {
                        policy = policy.with_profile(profile);
                    }
                }
                let listed = policy.profiles();
                for &profile in OperationalEnvProfile::members() {
                    prop_assert_eq!(listed.contains(&profile), policy.has_profile(profile));
                }
            }
        }
    }

    mod allows_env_var {
        use super::*;

        proptest! {
            #[test]
            fn isolates_provider_a_secret_from_provider_b(
                mask in 0u8..8,
                id_a in 0u8..8,
                id_b in 8u8..16,
            ) {
                let mut policy_a = ChildEnvPolicy::minimal();
                for (idx, &profile) in OperationalEnvProfile::members().iter().enumerate() {
                    if (mask & (1u8 << idx)) != 0 {
                        policy_a = policy_a.with_profile(profile);
                    }
                }
                let op_a_raw = format!("CUSTOM_DIR_{id_a:02}");
                let key_a = format!("PROVIDER_{id_a:02}_API_KEY");
                let custom_sec_a = format!("STRIPE_LIVE_{id_a:02}");
                let key_b = format!("PROVIDER_{id_b:02}_API_KEY");

                let op_a = OperationalEnvVarName::try_new(op_a_raw.clone());
                let sa = SecretEnvVarName::try_new(key_a.clone());
                let csa = SecretEnvVarName::try_new(custom_sec_a.clone());
                let sb = SecretEnvVarName::try_new(key_b.clone());
                let ea = EnvVarName::try_new(key_a);
                let eca = EnvVarName::try_new(custom_sec_a);
                let eb = EnvVarName::try_new(key_b);
                let eop = EnvVarName::try_new(op_a_raw);
                let e_unlisted = EnvVarName::try_new("UNLISTED_EXTRA_VAR");
                prop_assert!(op_a.is_ok());
                prop_assert!(sa.is_ok());
                prop_assert!(csa.is_ok());
                prop_assert!(sb.is_ok());
                prop_assert!(ea.is_ok());
                prop_assert!(eca.is_ok());
                prop_assert!(eb.is_ok());
                prop_assert!(eop.is_ok());
                prop_assert!(e_unlisted.is_ok());

                if let (
                    Ok(op_a),
                    Ok(sa),
                    Ok(csa),
                    Ok(sb),
                    Ok(ea),
                    Ok(eca),
                    Ok(eb),
                    Ok(eop),
                    Ok(e_unlisted),
                ) = (op_a, sa, csa, sb, ea, eca, eb, eop, e_unlisted)
                {
                    let pa_res = policy_a
                        .try_with_operational_var(op_a)
                        .and_then(|p| p.try_with_secret_var(sa))
                        .and_then(|p| p.try_with_secret_var(csa));
                    let pb_res = ChildEnvPolicy::network_proxy_and_ca().try_with_secret_var(sb);
                    prop_assert!(pa_res.is_ok());
                    prop_assert!(pb_res.is_ok());
                    if let (Ok(pa), Ok(pb)) = (pa_res, pb_res) {
                        for &base in BASE_ALLOWED_CHILD_ENV_EXACT {
                            let parsed = EnvVarName::try_new(base);
                            prop_assert_eq!(parsed.as_ref().map(|n| pa.allows_env_var(n)), Ok(true));
                        }
                        for &profile in OperationalEnvProfile::members() {
                            let expected = pa.has_profile(profile);
                            for &var in profile.env_vars() {
                                let parsed = EnvVarName::try_new(var);
                                prop_assert_eq!(
                                    parsed.as_ref().map(|n| pa.allows_env_var(n)),
                                    Ok(expected)
                                );
                            }
                        }
                        prop_assert!(pa.allows_env_var(&eop));
                        prop_assert!(pa.allows_env_var(&ea));
                        prop_assert!(pa.allows_env_var(&eca));
                        prop_assert!(!pa.allows_env_var(&eb));
                        prop_assert!(!pa.allows_env_var(&e_unlisted));

                        prop_assert!(pb.allows_env_var(&eb));
                        prop_assert!(!pb.allows_env_var(&ea));
                        prop_assert!(!pb.allows_env_var(&eca));
                        prop_assert!(!pb.allows_env_var(&eop));
                    }
                }
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            proptest! {
                #[test]
                fn serializes_cleanly_for_any_profile_subset(mask in 0u8..8) {
                    let mut policy = ChildEnvPolicy::minimal();
                    let mut expected_profiles = Vec::new();
                    for (idx, &profile) in OperationalEnvProfile::members().iter().enumerate() {
                        if (mask & (1u8 << idx)) != 0 {
                            policy = policy.with_profile(profile);
                            expected_profiles.push(profile.as_str());
                        }
                    }
                    let encoded = serde_json::to_string(&policy);
                    let profiles_json = serde_json::to_string(&expected_profiles);
                    prop_assert!(encoded.is_ok());
                    prop_assert!(profiles_json.is_ok());
                    if let (Ok(json), Ok(profiles_arr)) = (encoded, profiles_json) {
                        let expected = format!(
                            r#"{{"profiles":{profiles_arr},"operational_vars":[],"secret_vars":[]}}"#
                        );
                        prop_assert_eq!(json, expected);
                    }
                }
            }
        }

        mod deserialize {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_any_profile_subset_and_enforces_streaming_bounds(
                    mask in 0u8..8,
                    extra_profiles in 1usize..=4,
                    extra_ops in 1usize..=4,
                    extra_secs in 1usize..=4,
                ) {
                    let mut policy = ChildEnvPolicy::minimal();
                    for (idx, &profile) in OperationalEnvProfile::members().iter().enumerate() {
                        if (mask & (1u8 << idx)) != 0 {
                            policy = policy.with_profile(profile);
                        }
                    }
                    let json = serde_json::to_string(&policy);
                    prop_assert!(json.is_ok());
                    if let Ok(encoded) = json {
                        prop_assert_eq!(
                            serde_json::from_str::<ChildEnvPolicy>(&encoded).ok(),
                            Some(policy)
                        );
                    }

                    let mut over_profiles: Vec<serde_json::Value> =
                        vec![serde_json::json!("network-proxy"); MAX_OPERATIONAL_ENV_PROFILES];
                    over_profiles.extend(vec![serde_json::json!(123); extra_profiles]);
                    let prof_err = serde_json::from_str::<ChildEnvPolicy>(
                        &serde_json::json!({ "profiles": over_profiles }).to_string(),
                    );
                    prop_assert!(
                        prof_err.as_ref().is_err_and(|e| e.to_string().contains("exceeds maximum 3"))
                    );

                    let mut over_ops: Vec<serde_json::Value> = (0..MAX_OPERATIONAL_ENV_VARS)
                        .map(|i| serde_json::Value::String(format!("OP_VAR_{i:02}")))
                        .collect();
                    over_ops.extend(vec![serde_json::json!(123); extra_ops]);
                    let op_err = serde_json::from_str::<ChildEnvPolicy>(
                        &serde_json::json!({ "operational_vars": over_ops }).to_string(),
                    );
                    prop_assert!(
                        op_err.as_ref().is_err_and(|e| e.to_string().contains("exceeds maximum 32"))
                    );

                    let mut over_secs: Vec<serde_json::Value> = (0..MAX_SECRET_ENV_VARS)
                        .map(|i| serde_json::Value::String(format!("SEC_KEY_{i:02}")))
                        .collect();
                    over_secs.extend(vec![serde_json::json!(123); extra_secs]);
                    let sec_err = serde_json::from_str::<ChildEnvPolicy>(
                        &serde_json::json!({ "secret_vars": over_secs }).to_string(),
                    );
                    prop_assert!(
                        sec_err.as_ref().is_err_and(|e| e.to_string().contains("exceeds maximum 16"))
                    );

                    let bad_profiles = serde_json::from_str::<ChildEnvPolicy>(r#"{"profiles":123}"#);
                    prop_assert!(
                        bad_profiles
                            .as_ref()
                            .is_err_and(|e| e.to_string().contains("operational environment profiles"))
                    );
                    let bad_ops =
                        serde_json::from_str::<ChildEnvPolicy>(r#"{"operational_vars":123}"#);
                    prop_assert!(
                        bad_ops
                            .as_ref()
                            .is_err_and(|e| e.to_string().contains("operational environment variables"))
                    );
                    let bad_secs = serde_json::from_str::<ChildEnvPolicy>(r#"{"secret_vars":123}"#);
                    prop_assert!(
                        bad_secs
                            .as_ref()
                            .is_err_and(|e| e.to_string().contains("secret environment variables"))
                    );
                }
            }
        }
    }
}

mod secret_env_var_name {
    use super::*;

    mod try_new {
        use super::*;

        proptest! {
            #[test]
            fn accepts_valid_posix_names_and_rejects_leading_digits(
                valid in valid_posix_env_strategy(),
                digit in b'0'..=b'9',
            ) {
                let ok = SecretEnvVarName::try_new(valid.clone());
                prop_assert_eq!(ok.as_ref().map(SecretEnvVarName::as_str), Ok(valid.as_str()));
                prop_assert_eq!(
                    ok.as_ref().map(|v| v.as_env_var_name().as_str()),
                    Ok(valid.as_str())
                );

                let bad = format!("{}KEY", char::from(digit));
                prop_assert_eq!(
                    SecretEnvVarName::try_new(bad),
                    Err(EnvVarNameError::LeadingDigit)
                );
            }
        }
    }

    mod clone {
        use super::*;

        proptest! {
            #[test]
            fn clone_equals_original(valid in valid_posix_env_strategy()) {
                let parsed = SecretEnvVarName::try_new(valid.clone());
                prop_assert!(parsed.is_ok());
                if let Ok(secret) = parsed {
                    let cloned = secret.clone();
                    prop_assert_eq!(cloned.as_str(), valid.as_str());
                    prop_assert_eq!(cloned, secret);
                }
            }
        }
    }

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                proptest! {
                    #[test]
                    fn display_matches_as_str(valid in valid_posix_env_strategy()) {
                        let parsed = SecretEnvVarName::try_new(valid.clone());
                        prop_assert_eq!(parsed.as_ref().map(ToString::to_string), Ok(valid));
                    }
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_try_new(valid in valid_posix_env_strategy(), digit in b'0'..=b'9') {
                prop_assert_eq!(SecretEnvVarName::from_str(&valid), SecretEnvVarName::try_new(valid));
                let bad = format!("{}X", char::from(digit));
                prop_assert_eq!(SecretEnvVarName::from_str(&bad), Err(EnvVarNameError::LeadingDigit));
            }
        }
    }

    mod try_from {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn agrees_with_from_str(valid in valid_posix_env_strategy(), digit in b'0'..=b'9') {
                    prop_assert_eq!(
                        SecretEnvVarName::try_from(valid.as_str()),
                        SecretEnvVarName::from_str(&valid)
                    );
                    let bad = format!("{}Y", char::from(digit));
                    prop_assert_eq!(
                        SecretEnvVarName::try_from(bad.as_str()),
                        Err(EnvVarNameError::LeadingDigit)
                    );
                }
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            proptest! {
                #[test]
                fn serializes_to_exact_json_string(valid in valid_posix_env_strategy()) {
                    let parsed = SecretEnvVarName::try_new(valid.clone());
                    prop_assert!(parsed.is_ok());
                    if let Ok(secret) = parsed {
                        prop_assert_eq!(
                            serde_json::to_string(&secret).ok(),
                            Some(format!("\"{valid}\""))
                        );
                    }
                }
            }
        }

        mod deserialize {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_valid_and_rejects_invalid(
                    valid in valid_posix_env_strategy(),
                    digit in b'0'..=b'9',
                ) {
                    let json = format!("\"{valid}\"");
                    let decoded = serde_json::from_str::<SecretEnvVarName>(&json).ok();
                    prop_assert_eq!(
                        decoded.as_ref().map(SecretEnvVarName::as_str),
                        Some(valid.as_str())
                    );
                    let bad = format!("\"{}Z\"", char::from(digit));
                    prop_assert!(serde_json::from_str::<SecretEnvVarName>(&bad).is_err());
                }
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

                proptest! {
                    #[test]
                    fn formats_both_variants_non_empty(actual in 0usize..=256) {
                        let inv = OperationalEnvVarNameError::InvalidName(
                            EnvVarNameError::ByteLen { actual },
                        );
                        prop_assert!(inv.to_string().contains(&actual.to_string()));
                        prop_assert!(
                            OperationalEnvVarNameError::SecretLikeName
                                .to_string()
                                .contains("secret")
                        );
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

        proptest! {
            #[test]
            fn accepts_clean_names_and_rejects_secret_or_invalid_names(
                clean_idx in 0usize..6,
                token_idx in 0usize..5,
                digit in b'0'..=b'9',
            ) {
                const CLEAN: [&str; 6] = [
                    "CODEX_HOME",
                    "HTTP_PROXY",
                    "SSL_CERT_FILE",
                    "CURL_CA_BUNDLE",
                    "NODE_EXTRA_CA_CERTS",
                    "CUSTOM_DIR_1",
                ];
                const SECRETS: [&str; 5] = [
                    "OPENAI_API_KEY",
                    "AWS_SECRET_ACCESS_KEY",
                    "GITHUB_TOKEN",
                    "DB_PASSWORD",
                    "PROXY_AUTH",
                ];

                let ok = OperationalEnvVarName::try_new(CLEAN[clean_idx]);
                prop_assert_eq!(ok.as_ref().map(OperationalEnvVarName::as_str), Ok(CLEAN[clean_idx]));
                prop_assert_eq!(
                    ok.as_ref().map(|v| v.as_env_var_name().as_str()),
                    Ok(CLEAN[clean_idx])
                );

                prop_assert_eq!(
                    OperationalEnvVarName::try_new(SECRETS[token_idx]),
                    Err(OperationalEnvVarNameError::SecretLikeName)
                );
                let bad = format!("{}X", char::from(digit));
                prop_assert_eq!(
                    OperationalEnvVarName::try_new(bad),
                    Err(OperationalEnvVarNameError::InvalidName(EnvVarNameError::LeadingDigit))
                );
            }
        }
    }

    mod clone {
        use super::*;

        proptest! {
            #[test]
            fn clone_equals_original(idx in 0usize..4) {
                const CLEAN: [&str; 4] = ["CODEX_HOME", "HTTP_PROXY", "SSL_CERT_FILE", "CUSTOM_DIR"];
                let parsed = OperationalEnvVarName::try_new(CLEAN[idx]);
                prop_assert!(parsed.is_ok());
                if let Ok(op) = parsed {
                    let cloned = op.clone();
                    prop_assert_eq!(cloned.as_str(), CLEAN[idx]);
                    prop_assert_eq!(cloned, op);
                }
            }
        }
    }

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                proptest! {
                    #[test]
                    fn display_matches_as_str(idx in 0usize..4) {
                        const CLEAN: [&str; 4] = ["CODEX_HOME", "HTTP_PROXY", "SSL_CERT_FILE", "CUSTOM_DIR"];
                        let parsed = OperationalEnvVarName::try_new(CLEAN[idx]);
                        let rendered = parsed.as_ref().map(ToString::to_string);
                        prop_assert_eq!(rendered.as_deref(), Ok(CLEAN[idx]));
                    }
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_try_new(idx in 0usize..4) {
                const CLEAN: [&str; 4] = ["CODEX_HOME", "HTTP_PROXY", "SSL_CERT_FILE", "CUSTOM_DIR"];
                prop_assert_eq!(
                    OperationalEnvVarName::from_str(CLEAN[idx]),
                    OperationalEnvVarName::try_new(CLEAN[idx])
                );
                prop_assert_eq!(
                    OperationalEnvVarName::from_str("API_KEY"),
                    Err(OperationalEnvVarNameError::SecretLikeName)
                );
            }
        }
    }

    mod try_from {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn agrees_with_from_str(idx in 0usize..4) {
                    const CLEAN: [&str; 4] = ["CODEX_HOME", "HTTP_PROXY", "SSL_CERT_FILE", "CUSTOM_DIR"];
                    prop_assert_eq!(
                        OperationalEnvVarName::try_from(CLEAN[idx]),
                        OperationalEnvVarName::from_str(CLEAN[idx])
                    );
                    prop_assert_eq!(
                        OperationalEnvVarName::try_from("SECRET_VAL"),
                        Err(OperationalEnvVarNameError::SecretLikeName)
                    );
                }
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            proptest! {
                #[test]
                fn serializes_to_exact_json_string(idx in 0usize..4) {
                    const CLEAN: [&str; 4] = ["CODEX_HOME", "HTTP_PROXY", "SSL_CERT_FILE", "CUSTOM_DIR"];
                    let parsed = OperationalEnvVarName::try_new(CLEAN[idx]);
                    prop_assert!(parsed.is_ok());
                    if let Ok(op) = parsed {
                        prop_assert_eq!(
                            serde_json::to_string(&op).ok(),
                            Some(format!("\"{}\"", CLEAN[idx]))
                        );
                    }
                }
            }
        }

        mod deserialize {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_clean_and_rejects_secret_names(idx in 0usize..4) {
                    const CLEAN: [&str; 4] = ["CODEX_HOME", "HTTP_PROXY", "SSL_CERT_FILE", "CUSTOM_DIR"];
                    let json = format!("\"{}\"", CLEAN[idx]);
                    let decoded = serde_json::from_str::<OperationalEnvVarName>(&json).ok();
                    prop_assert_eq!(
                        decoded.as_ref().map(OperationalEnvVarName::as_str),
                        Some(CLEAN[idx])
                    );
                    prop_assert!(
                        serde_json::from_str::<OperationalEnvVarName>("\"OPENAI_API_KEY\"")
                            .is_err()
                    );
                }
            }
        }
    }
}

mod operational_env_profile {
    use super::*;

    mod env_vars {
        use super::*;

        proptest! {
            #[test]
            fn returns_expected_non_secret_slice_and_round_trips_wire(idx in 0usize..3) {
                let profile = OperationalEnvProfile::members()[idx];
                let expected = match profile {
                    OperationalEnvProfile::NetworkProxy => NETWORK_PROXY_ENV_VARS,
                    OperationalEnvProfile::CaBundle => CA_BUNDLE_ENV_VARS,
                    OperationalEnvProfile::CodexConfig => CODEX_CONFIG_ENV_VARS,
                };
                prop_assert_eq!(profile.env_vars(), expected);
                prop_assert_eq!(OperationalEnvProfile::parse(profile.as_str()), Ok(profile));
                for &key in profile.env_vars() {
                    let parsed = EnvVarName::try_new(key);
                    prop_assert_eq!(parsed.as_ref().map(EnvVarName::is_secret_like), Ok(false));
                }
            }
        }
    }
}

fn valid_posix_env_strategy() -> impl Strategy<Value = String> {
    "[A-Za-z_][A-Za-z0-9_]{0,63}"
}

mod env_var_name_error {
    use super::*;

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                proptest! {
                    #[test]
                    fn displays_non_empty_reason_for_every_variant(actual in 0usize..=256) {
                        let byte_len = EnvVarNameError::ByteLen { actual };
                        prop_assert!(byte_len.to_string().contains(&actual.to_string()));
                        prop_assert!(EnvVarNameError::InvalidChar.to_string().contains("ASCII"));
                        prop_assert!(EnvVarNameError::LeadingDigit.to_string().contains("digit"));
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

        proptest! {
            #[test]
            fn validates_posix_grammar(
                valid in valid_posix_env_strategy(),
                digit in b'0'..=b'9',
                suffix in "[A-Za-z0-9_]{0,16}",
                bad_char in prop_oneof![Just('='), Just(' '), Just('-'), Just('.'), Just('\n'), Just('\0')],
                extra_len in 1usize..=16,
            ) {
                let parsed = EnvVarName::try_new(valid.clone());
                prop_assert_eq!(parsed.as_ref().map(EnvVarName::as_str), Ok(valid.as_str()));

                let leading_digit = format!("{}{}", char::from(digit), suffix);
                prop_assert_eq!(
                    EnvVarName::try_new(leading_digit),
                    Err(EnvVarNameError::LeadingDigit)
                );

                let invalid_char = format!("A{bad_char}B");
                prop_assert_eq!(
                    EnvVarName::try_new(invalid_char),
                    Err(EnvVarNameError::InvalidChar)
                );

                prop_assert_eq!(
                    EnvVarName::try_new(""),
                    Err(EnvVarNameError::ByteLen { actual: 0 })
                );
                let too_long = "A".repeat(MAX_ENV_VAR_NAME_BYTES + extra_len);
                prop_assert_eq!(
                    EnvVarName::try_new(too_long),
                    Err(EnvVarNameError::ByteLen { actual: MAX_ENV_VAR_NAME_BYTES + extra_len })
                );
            }

            #[test]
            fn detects_every_secret_token_case_insensitively_and_rejects_clean_names(
                prefix in "[A-Za-z_][A-Za-z0-9_]{0,6}",
                suffix in "[A-Za-z0-9_]{0,6}",
                token_idx in 0usize..11,
                lowercase in any::<bool>(),
                clean_idx in 0usize..10,
            ) {
                const TOKENS: [&str; 11] = [
                    "KEY",
                    "SECRET",
                    "TOKEN",
                    "PASSWORD",
                    "PASSWD",
                    "CREDENTIAL",
                    "AUTH",
                    "COOKIE",
                    "PRIVATE",
                    "PASSPHRASE",
                    "BEARER",
                ];
                const CLEAN: [&str; 10] = [
                    "A",
                    "PATH",
                    "HOME",
                    "HTTP_PROXY",
                    "https_proxy",
                    "NO_PROXY",
                    "SSL_CERT_FILE",
                    "SSL_CERT_DIR",
                    "CURL_CA_BUNDLE",
                    "CODEX_HOME",
                ];

                let tok = if lowercase {
                    TOKENS[token_idx].to_ascii_lowercase()
                } else {
                    TOKENS[token_idx].to_owned()
                };
                let with_tok = format!("{prefix}_{tok}_{suffix}");
                let parsed_secret = EnvVarName::try_new(with_tok);
                prop_assert_eq!(parsed_secret.as_ref().map(EnvVarName::is_secret_like), Ok(true));

                let parsed_clean = EnvVarName::try_new(CLEAN[clean_idx]);
                prop_assert_eq!(parsed_clean.as_ref().map(EnvVarName::is_secret_like), Ok(false));
            }
        }
    }

    mod clone {
        use super::*;

        proptest! {
            #[test]
            fn clone_equals_original(valid in valid_posix_env_strategy()) {
                let parsed = EnvVarName::try_new(valid.clone());
                prop_assert!(parsed.is_ok());
                if let Ok(name) = parsed {
                    let cloned = name.clone();
                    prop_assert_eq!(cloned.as_str(), valid.as_str());
                    prop_assert_eq!(cloned, name);
                }
            }
        }
    }

    mod fmt {
        use super::*;

        mod display {
            use super::*;

            mod fmt {
                use super::*;

                proptest! {
                    #[test]
                    fn display_matches_as_str(valid in valid_posix_env_strategy()) {
                        let parsed = EnvVarName::try_new(valid.clone());
                        prop_assert_eq!(parsed.as_ref().map(ToString::to_string), Ok(valid));
                    }
                }
            }
        }
    }

    mod from_str {
        use super::*;

        proptest! {
            #[test]
            fn agrees_with_try_new(valid in valid_posix_env_strategy(), digit in b'0'..=b'9') {
                prop_assert_eq!(EnvVarName::from_str(&valid), EnvVarName::try_new(valid));
                let bad = format!("{}X", char::from(digit));
                prop_assert_eq!(EnvVarName::from_str(&bad), Err(EnvVarNameError::LeadingDigit));
            }
        }
    }

    mod try_from {
        use super::*;

        mod str {
            use super::*;

            proptest! {
                #[test]
                fn agrees_with_from_str(valid in valid_posix_env_strategy(), digit in b'0'..=b'9') {
                    prop_assert_eq!(EnvVarName::try_from(valid.as_str()), EnvVarName::from_str(&valid));
                    let bad = format!("{}Y", char::from(digit));
                    prop_assert_eq!(EnvVarName::try_from(bad.as_str()), Err(EnvVarNameError::LeadingDigit));
                }
            }
        }
    }

    mod serde {
        use super::*;

        mod serialize {
            use super::*;

            proptest! {
                #[test]
                fn serializes_to_exact_json_string(valid in valid_posix_env_strategy()) {
                    let parsed = EnvVarName::try_new(valid.clone());
                    prop_assert!(parsed.is_ok());
                    if let Ok(name) = parsed {
                        let encoded = serde_json::to_string(&name).ok();
                        prop_assert_eq!(encoded, Some(format!("\"{valid}\"")));
                    }
                }
            }
        }

        mod deserialize {
            use super::*;

            proptest! {
                #[test]
                fn round_trips_valid_and_rejects_leading_digit(
                    valid in valid_posix_env_strategy(),
                    digit in b'0'..=b'9',
                ) {
                    let json = format!("\"{valid}\"");
                    let decoded = serde_json::from_str::<EnvVarName>(&json).ok();
                    prop_assert_eq!(decoded.as_ref().map(EnvVarName::as_str), Some(valid.as_str()));

                    let bad = format!("\"{}Z\"", char::from(digit));
                    prop_assert!(serde_json::from_str::<EnvVarName>(&bad).is_err());
                }
            }
        }
    }
}

mod shared_build_cache_mode {
    use super::super::{ChildEnvPolicy, SharedBuildCacheMode};
    use super::*;
    use crate::runner::WorkingDir;

    proptest! {
        #[test]
        fn round_trips_target_dir_and_preserves_secret_isolation(
            seg in "[a-zA-Z0-9_-]{1,24}",
        ) {
            let path = format!("/tmp/cache-{seg}");
            let Ok(dir) = WorkingDir::try_new(path.clone()) else {
                return Err(TestCaseError::fail("valid path rejected"));
            };
            let mode = SharedBuildCacheMode::SharedTargetDir(dir);
            prop_assert_eq!(mode.mode_name(), "target-dir");
            let formatted = mode.to_string();
            prop_assert_eq!(SharedBuildCacheMode::from_str(&formatted), Ok(mode.clone()));
            prop_assert_eq!(mode.injected_env_var(), Some(("CARGO_TARGET_DIR", path.as_str())));

            let policy = ChildEnvPolicy::minimal().with_build_cache(mode);
            prop_assert!(!policy.allows_any_secret());
            prop_assert!(!policy.allows_raw_name("OPENAI_API_KEY"));

            // Exercise Disabled, Sccache, error paths, and strict deserialization limits!
            let disabled = SharedBuildCacheMode::default();
            prop_assert!(disabled.is_disabled());
            prop_assert!(!disabled.is_enabled());
            prop_assert_eq!(disabled.mode_name(), "disabled");
            prop_assert_eq!(disabled.injected_env_var(), None);
            prop_assert_eq!(disabled.to_string(), "disabled");
            prop_assert_eq!(SharedBuildCacheMode::from_str("disabled"), Ok(disabled));

            let sccache = SharedBuildCacheMode::Sccache;
            prop_assert!(!sccache.is_disabled());
            prop_assert!(sccache.is_enabled());
            prop_assert_eq!(sccache.mode_name(), "sccache");
            prop_assert_eq!(sccache.injected_env_var(), Some(("RUSTC_WRAPPER", "sccache")));
            prop_assert_eq!(sccache.to_string(), "sccache");
            prop_assert_eq!(SharedBuildCacheMode::from_str("sccache"), Ok(sccache));
            prop_assert!(SharedBuildCacheMode::from_str("target-dir:").is_err());
            prop_assert!(SharedBuildCacheMode::from_str("unknown-mode").is_err());
            let bad_mode_json = serde_json::from_str::<SharedBuildCacheMode>("\"unknown\"");
            prop_assert!(bad_mode_json.is_err());
            let bad_mode_type = serde_json::from_str::<SharedBuildCacheMode>("123");
            prop_assert!(bad_mode_type.is_err());

            // EnvVarName, OperationalEnvVarName, and ChildEnvPolicy Deserialize error paths (including bounded seq overflow).
            prop_assert!(serde_json::from_str::<EnvVarName>("\"1INVALID\"").is_err());
            prop_assert!(serde_json::from_str::<EnvVarName>("123").is_err());
            prop_assert!(serde_json::from_str::<OperationalEnvVarName>("\"OPENAI_API_KEY\"").is_err());
            prop_assert!(serde_json::from_str::<OperationalEnvVarName>("123").is_err());
            let exact_profiles = r#"{"profiles":["network-proxy","ca-bundle","codex-config"]}"#;
            prop_assert!(serde_json::from_str::<ChildEnvPolicy>(exact_profiles).is_ok());
            let over_profiles = r#"{"profiles":["network-proxy","ca-bundle","codex-config","network-proxy"]}"#;
            prop_assert!(serde_json::from_str::<ChildEnvPolicy>(over_profiles).is_err());
            let bad_profile_elem = r#"{"profiles":[123]}"#;
            prop_assert!(serde_json::from_str::<ChildEnvPolicy>(bad_profile_elem).is_err());
        }
    }
}
