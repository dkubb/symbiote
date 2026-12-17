//! Seeded Deterministic Simulation Testing oracle for child environment isolation.
//!
//! Validates [`ChildEnvPolicy`] construction, canonical ordering, deduplication,
//! collection bounds, streaming JSON deserialization, provider defaults,
//! sibling-provider secret isolation, [`CliWorkerPort`] policy hand-off, and
//! child-process environment filtering against an independent specification
//! model with zero circular reuse of production decision functions.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use symbiote_adapter_cli::{
    ChildEnvPolicy, ChildEnvPolicyError, CliProviderConfig, CliProviderKind, CliWorkerPort,
    CommandArgs, CommandSpec, CommandStdin, EnvVarName, FakeProcessRunner,
    MAX_OPERATIONAL_ENV_PROFILES, MAX_OPERATIONAL_ENV_VARS, MAX_SECRET_ENV_VARS,
    OperationalEnvProfile, OperationalEnvVarName, OperationalEnvVarNameError, ProcessExit,
    ProcessOutput, ProcessRunner, ProgramName, SecretEnvVarName,
};
use symbiote_context::{Context, EffectiveInput};
use symbiote_kernel::{CapabilityId, JobId, ROOT_SCOPE_ID};
use symbiote_petri::TransitionId;
use symbiote_runtime::{DispatchedJob, WorkerPort};

use crate::oracle::OracleError;
use crate::ports::SimClock;
use crate::rng::{SimRng, SimSeed};
use crate::scenario::SimError;
use crate::store::all_true;

/// Deterministic observation metrics returned by [`run_env_policy_chaos`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvPolicyChaosReport {
    /// Seed controlling name generation, policy sampling, and isolation probes.
    pub seed: SimSeed,
    /// Number of valid [`ChildEnvPolicy`] instances checked against the model.
    pub policies_verified: usize,
    /// Number of over-bound policy inputs refused fail-closed.
    pub over_bound_refusals: usize,
    /// Total `(policy, name)` forwarding decisions checked against the model.
    pub decisions_checked: usize,
    /// Total secret-shaped environment variable names evaluated.
    pub secret_decisions_checked: usize,
    /// Total sibling-provider secret isolation checks completed.
    pub sibling_isolation_checks: usize,
    /// Total [`CliWorkerPort`] policy hand-offs verified via [`FakeProcessRunner`].
    pub worker_handoffs_verified: usize,
}

/// Observation metrics returned by [`verify_child_env_with_runner`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RealChildEnvReport {
    /// Seed controlling the generated child environment policy.
    pub seed: SimSeed,
    /// Number of child environment variables verified against the model.
    pub child_vars_verified: usize,
    /// Number of parent environment variables withheld by the policy.
    pub parent_vars_withheld: usize,
    /// Number of macOS SIP-stripped `DYLD_*` variables tolerated when allowed.
    pub os_stripped_tolerated: usize,
}

const fn state_mismatch(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

const fn implies(antecedent: bool, consequent: bool) -> bool {
    !antecedent || consequent
}

fn record_check(failure: &mut Option<&'static str>, ok: bool, field: &'static str) {
    if failure.is_none() {
        *failure = (!ok).then_some(field);
    }
}

const fn finish_oracle(failure: Option<&'static str>) -> Result<(), SimError> {
    match failure {
        None => Ok(()),
        Some(field) => Err(state_mismatch(field)),
    }
}

fn is_expected_policy_refusal(err: ChildEnvPolicyError, np: usize, no: usize, ns: usize) -> bool {
    match err {
        ChildEnvPolicyError::TooManyProfiles { actual } => {
            all_true(&[actual == np, np > MAX_OPERATIONAL_ENV_PROFILES])
        }
        ChildEnvPolicyError::TooManyOperationalVars { actual } => all_true(&[
            actual == no,
            np <= MAX_OPERATIONAL_ENV_PROFILES,
            no > MAX_OPERATIONAL_ENV_VARS,
        ]),
        ChildEnvPolicyError::TooManySecretVars { actual } => all_true(&[
            actual == ns,
            np <= MAX_OPERATIONAL_ENV_PROFILES,
            no <= MAX_OPERATIONAL_ENV_VARS,
            ns > MAX_SECRET_ENV_VARS,
        ]),
    }
}

// ---------------------------------------------------------------------------
// Independent specification model (never calls production decision logic).
// ---------------------------------------------------------------------------

const MODEL_BASELINE: [&str; 18] = [
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "TMPDIR",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "LC_ALL",
    "LC_CTYPE",
    "LC_MESSAGES",
    "XDG_CONFIG_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_RUNTIME_DIR",
];

const MODEL_NETWORK_PROXY: [&str; 8] = [
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

const MODEL_CA_BUNDLE: [&str; 3] = ["SSL_CERT_FILE", "SSL_CERT_DIR", "CURL_CA_BUNDLE"];

const MODEL_CODEX_CONFIG: [&str; 1] = ["CODEX_HOME"];

const MODEL_SECRET_TOKENS: [&str; 11] = [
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

const SECRET_SHAPED_SAMPLES: [&str; 14] = [
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "GITHUB_TOKEN",
    "AWS_SECRET_ACCESS_KEY",
    "SSH_AUTH_SOCK",
    "Cookie_Jar",
    "X_PRIVATE_PEM",
    "monkey",
    "BEARER_X",
    "DB_PASSWD",
    "GPG_PASSPHRASE",
    "gcp_credentials",
    "Npm_Token",
    "AUTHOR",
];

const CUSTOM_NON_SECRET_LIKE_SECRETS: [&str; 3] =
    ["STRIPE_LIVE_VAL", "CUSTOM_BILLING_HANDLE", "INTERNAL_SIGNING_SALT"];

const NEAR_MISS_SAMPLES: [&str; 10] = [
    "PATH_EXTRA",
    "path",
    "Home",
    "HTTP_PROXY_EXTRA",
    "Http_Proxy",
    "CODEX_HOMES",
    "SSL_CERT",
    "LC_NUMERIC",
    "XDG_RUNTIME",
    "TERM_PROGRAM",
];

const INVALID_NAME_SAMPLES: [&str; 8] =
    ["", "1ABC", "A=B", "A B", "A-B", "\u{00E9}T\u{00E9}", "TAB\tX", "NUL\0X"];

fn model_valid_posix_name(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && (bytes[0].is_ascii_alphabetic() || bytes[0] == b'_')
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

fn model_secret_like(raw: &str) -> bool {
    let upper = raw.to_ascii_uppercase();
    MODEL_SECRET_TOKENS.iter().any(|tok| upper.contains(tok))
}

const fn model_profile_vars(profile: OperationalEnvProfile) -> &'static [&'static str] {
    match profile {
        OperationalEnvProfile::NetworkProxy => &MODEL_NETWORK_PROXY,
        OperationalEnvProfile::CaBundle => &MODEL_CA_BUNDLE,
        OperationalEnvProfile::CodexConfig => &MODEL_CODEX_CONFIG,
    }
}

#[derive(Debug, Clone, Default)]
struct ModelPolicy {
    profiles: Vec<OperationalEnvProfile>,
    operational: Vec<String>,
    secrets: Vec<String>,
}

impl ModelPolicy {
    fn allows(&self, name: &str) -> bool {
        MODEL_BASELINE.contains(&name)
            || self.profiles.iter().any(|p| model_profile_vars(*p).contains(&name))
            || self.operational.iter().any(|v| v == name)
            || self.secrets.iter().any(|v| v == name)
    }

    fn canonical_profiles(&self) -> Vec<OperationalEnvProfile> {
        let mut out = Vec::new();
        for &profile in OperationalEnvProfile::members() {
            if self.profiles.contains(&profile) {
                out.push(profile);
            }
        }
        out
    }

    fn canonical_operational(&self) -> Vec<String> {
        let set: BTreeSet<String> = self.operational.iter().cloned().collect();
        set.into_iter().collect()
    }

    fn canonical_secrets(&self) -> Vec<String> {
        let set: BTreeSet<String> = self.secrets.iter().cloned().collect();
        set.into_iter().collect()
    }
}

// ---------------------------------------------------------------------------
// Seeded generators.
// ---------------------------------------------------------------------------

fn generate_random_name(rng: &mut SimRng) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789_";
    let max_len = if rng.chance_percent(10) { 140 } else { 14 };
    let len = 1 + rng.next_usize_below(max_len);
    let mut name: String =
        (0..len).map(|_| char::from(ALPHABET[rng.next_usize_below(ALPHABET.len())])).collect();
    if rng.chance_percent(25) {
        let tok = MODEL_SECRET_TOKENS[rng.next_usize_below(MODEL_SECRET_TOKENS.len())];
        if rng.chance_percent(50) {
            name.push_str(&tok.to_ascii_lowercase());
        } else {
            name.push_str(tok);
        }
    }
    name
}

fn build_name_pool(rng: &mut SimRng, extra_keys: &[String]) -> Vec<String> {
    let mut pool = Vec::new();
    for group in [
        &MODEL_BASELINE[..],
        &MODEL_NETWORK_PROXY[..],
        &MODEL_CA_BUNDLE[..],
        &MODEL_CODEX_CONFIG[..],
        &SECRET_SHAPED_SAMPLES[..],
        &CUSTOM_NON_SECRET_LIKE_SECRETS[..],
        &NEAR_MISS_SAMPLES[..],
        &INVALID_NAME_SAMPLES[..],
    ] {
        pool.extend(group.iter().map(|s| (*s).to_owned()));
    }
    pool.extend(extra_keys.iter().cloned());
    for _ in 0..24 {
        pool.push(generate_random_name(rng));
    }
    pool
}

fn generate_policy_inputs(
    rng: &mut SimRng,
    pool: &[String],
    allow_over_bound: bool,
) -> (Vec<OperationalEnvProfile>, Vec<OperationalEnvVarName>, Vec<SecretEnvVarName>, ModelPolicy) {
    let members = OperationalEnvProfile::members();
    let n_profiles = if allow_over_bound && rng.chance_percent(12) {
        MAX_OPERATIONAL_ENV_PROFILES + 1 + rng.next_usize_below(2)
    } else {
        rng.next_usize_below(MAX_OPERATIONAL_ENV_PROFILES + 1)
    };
    let profiles: Vec<OperationalEnvProfile> =
        (0..n_profiles).map(|_| members[rng.next_usize_below(members.len())]).collect();

    let n_op = if allow_over_bound && rng.chance_percent(12) {
        MAX_OPERATIONAL_ENV_VARS + 1 + rng.next_usize_below(3)
    } else {
        rng.next_usize_below(6)
    };
    let n_sec = if allow_over_bound && rng.chance_percent(12) {
        MAX_SECRET_ENV_VARS + 1 + rng.next_usize_below(3)
    } else {
        rng.next_usize_below(4)
    };

    let mut model =
        ModelPolicy { profiles: profiles.clone(), operational: Vec::new(), secrets: Vec::new() };
    let mut op = Vec::new();
    for _ in 0..400 {
        if op.len() == n_op {
            break;
        }
        let raw = if rng.chance_percent(20) {
            format!("OP_VAR_{}", rng.next_u64() % 256)
        } else {
            pool[rng.next_usize_below(pool.len())].clone()
        };
        if let Ok(var) = OperationalEnvVarName::try_new(raw.clone()) {
            model.operational.push(raw);
            op.push(var);
        }
    }

    let mut sec = Vec::new();
    for _ in 0..400 {
        if sec.len() == n_sec {
            break;
        }
        let raw = if rng.chance_percent(20) {
            format!("SEC_TOKEN_{}", rng.next_u64() % 256)
        } else {
            pool[rng.next_usize_below(pool.len())].clone()
        };
        if let Ok(var) = SecretEnvVarName::try_new(raw.clone()) {
            model.secrets.push(raw);
            sec.push(var);
        }
    }

    (profiles, op, sec, model)
}

// ---------------------------------------------------------------------------
// Oracle checks.
// ---------------------------------------------------------------------------

fn check_name_validation(pool: &[String], failure: &mut Option<&'static str>) {
    for raw in pool {
        let valid = model_valid_posix_name(raw);
        let secret_like = model_secret_like(raw);
        record_check(
            failure,
            EnvVarName::try_new(raw.clone()).is_ok() == valid,
            "env_name_validation",
        );
        record_check(
            failure,
            SecretEnvVarName::try_new(raw.clone()).is_ok() == valid,
            "env_secret_name_validation",
        );
        match OperationalEnvVarName::try_new(raw.clone()) {
            Ok(_) => record_check(
                failure,
                all_true(&[valid, !secret_like]),
                "env_operational_accepts_secret_or_invalid",
            ),
            Err(OperationalEnvVarNameError::SecretLikeName) => record_check(
                failure,
                all_true(&[valid, secret_like]),
                "env_operational_secret_refusal",
            ),
            Err(OperationalEnvVarNameError::InvalidName(_)) => {
                record_check(failure, !valid, "env_operational_invalid_refusal");
            }
        }
        if let Ok(parsed) = EnvVarName::try_new(raw.clone()) {
            record_check(
                failure,
                parsed.is_secret_like() == secret_like,
                "env_secret_like_classification",
            );
        }
    }
}

fn check_provider_defaults(pool: &[String], failure: &mut Option<&'static str>) {
    let codex = CliProviderConfig::codex();
    let agy = CliProviderConfig::agy();
    record_check(
        failure,
        all_true(&[
            codex.env_policy == CliProviderKind::Codex.default_env_policy(),
            agy.env_policy == CliProviderKind::Agy.default_env_policy(),
        ]),
        "env_provider_default_parity",
    );
    record_check(
        failure,
        all_true(&[!codex.env_policy.allows_any_secret(), !agy.env_policy.allows_any_secret()]),
        "env_provider_default_secret",
    );
    record_check(
        failure,
        EnvVarName::try_new("CODEX_HOME").is_ok_and(|codex_home| {
            all_true(&[
                codex.env_policy.allows_env_var(&codex_home),
                !agy.env_policy.allows_env_var(&codex_home),
            ])
        }),
        "env_provider_codex_home_isolation",
    );
    for &key in MODEL_NETWORK_PROXY.iter().chain(MODEL_CA_BUNDLE.iter()) {
        record_check(
            failure,
            EnvVarName::try_new(key).is_ok_and(|name| {
                all_true(&[
                    codex.env_policy.allows_env_var(&name),
                    agy.env_policy.allows_env_var(&name),
                ])
            }),
            "env_provider_default_missing_profile_var",
        );
    }
    for raw in pool {
        if let Ok(name) = EnvVarName::try_new(raw.clone())
            && model_secret_like(raw)
        {
            record_check(
                failure,
                all_true(&[
                    !codex.env_policy.allows_env_var(&name),
                    !agy.env_policy.allows_env_var(&name),
                ]),
                "env_provider_default_forwards_secret",
            );
        }
    }
}

fn check_policy_against_model(
    policy: &ChildEnvPolicy,
    model: &ModelPolicy,
    pool: &[String],
    report: &mut EnvPolicyChaosReport,
    failure: &mut Option<&'static str>,
) {
    let cloned = policy.clone();
    record_check(failure, &cloned == policy, "env_policy_clone_equality");
    for raw in pool {
        let Ok(name) = EnvVarName::try_new(raw.clone()) else { continue };
        report.decisions_checked += 1;
        let actual = policy.allows_env_var(&name);
        let cloned_actual = cloned.allows_env_var(&name);
        let expected = model.allows(raw);
        record_check(failure, actual == cloned_actual, "env_policy_clone_decision");
        if model_secret_like(raw) {
            report.secret_decisions_checked += 1;
            let opted_in = model.secrets.iter().any(|s| s == raw);
            record_check(failure, implies(actual, opted_in), "env_secret_forwarded_without_opt_in");
        }
        record_check(failure, actual == expected, "env_policy_decision");
    }
    record_check(
        failure,
        policy.allows_any_secret() != model.secrets.is_empty(),
        "env_allows_any_secret",
    );
    record_check(
        failure,
        policy.profiles() == model.canonical_profiles(),
        "env_profiles_canonical",
    );
    let actual_op: Vec<String> =
        policy.operational_vars().iter().map(|v| v.as_str().to_owned()).collect();
    record_check(
        failure,
        actual_op == model.canonical_operational(),
        "env_operational_vars_canonical",
    );
    let actual_sec: Vec<String> =
        policy.secret_vars().iter().map(|v| v.as_str().to_owned()).collect();
    record_check(failure, actual_sec == model.canonical_secrets(), "env_secret_vars_canonical");
}

fn check_sibling_provider_isolation(
    rng: &mut SimRng,
    report: &mut EnvPolicyChaosReport,
    failure: &mut Option<&'static str>,
) {
    let secret_like_raw = SECRET_SHAPED_SAMPLES[rng.next_usize_below(SECRET_SHAPED_SAMPLES.len())];
    let custom_raw =
        CUSTOM_NON_SECRET_LIKE_SECRETS[rng.next_usize_below(CUSTOM_NON_SECRET_LIKE_SECRETS.len())];
    let names = SecretEnvVarName::try_new(secret_like_raw)
        .ok()
        .zip(SecretEnvVarName::try_new(custom_raw).ok())
        .zip(EnvVarName::try_new(secret_like_raw).ok())
        .zip(EnvVarName::try_new(custom_raw).ok());
    report.sibling_isolation_checks += 2;
    let isolated = names.is_some_and(|(((sec_like, sec_custom), env_like), env_custom)| {
        let provider_b = ChildEnvPolicy::network_proxy_and_ca();
        ChildEnvPolicy::codex_operational()
            .try_with_secret_var(sec_like)
            .and_then(|p| p.try_with_secret_var(sec_custom))
            .is_ok_and(|provider_a| {
                all_true(&[
                    provider_a.allows_env_var(&env_like),
                    !provider_b.allows_env_var(&env_like),
                    provider_a.allows_env_var(&env_custom),
                    !provider_b.allows_env_var(&env_custom),
                ])
            })
    });
    record_check(failure, isolated, "env_sibling_secret_isolation");
}

fn check_serde_round_trip_and_bounds(
    policy: &ChildEnvPolicy,
    pool: &[String],
    failure: &mut Option<&'static str>,
) {
    let round_trip_ok = serde_json::to_string(policy).is_ok_and(|json| {
        let back_ok = serde_json::from_str::<ChildEnvPolicy>(&json).is_ok_and(|back| {
            let mut decisions_ok = &back == policy;
            for raw in pool {
                if let Ok(name) = EnvVarName::try_new(raw.clone()) {
                    decisions_ok = all_true(&[
                        decisions_ok,
                        back.allows_env_var(&name) == policy.allows_env_var(&name),
                    ]);
                }
            }
            decisions_ok
        });
        let unknown_rejected = json.strip_suffix('}').is_some_and(|prefix| {
            let hostile = format!("{prefix},\"secret_passthrough\":true}}");
            serde_json::from_str::<ChildEnvPolicy>(&hostile).is_err()
        });
        all_true(&[back_ok, unknown_rejected])
    });
    record_check(failure, round_trip_ok, "env_policy_round_trip");
    record_check(
        failure,
        serde_json::from_str::<ChildEnvPolicy>(r#"{"operational_vars":["OPENAI_API_KEY"]}"#)
            .is_err(),
        "env_policy_json_secret_in_operational_accepted",
    );
    // Streaming bound check: excess element at `max + 1` is rejected before element decoding.
    record_check(
        failure,
        serde_json::from_str::<ChildEnvPolicy>(
            r#"{"profiles":["network-proxy","ca-bundle","codex-config",123]}"#,
        )
        .is_err(),
        "env_policy_json_profile_bound_not_enforced",
    );
}

fn make_dispatched_job(id: u64) -> DispatchedJob<String> {
    DispatchedJob {
        job_id: JobId::try_from_u64(id).unwrap_or(JobId::const_new::<1>()),
        scope: ROOT_SCOPE_ID,
        transition: TransitionId::const_new::<1>(),
        input: EffectiveInput::new(
            CapabilityId::const_new::<701>(),
            Context::try_new(vec!["env".to_owned()]).unwrap_or_default(),
        ),
        deadline_epoch_ms: None,
    }
}

fn check_worker_policy_handoff(
    policy: &ChildEnvPolicy,
    provider: CliProviderKind,
    failure: &mut Option<&'static str>,
) {
    let config = CliProviderConfig::new(provider).with_env_policy(policy.clone());
    let clock = Arc::new(SimClock::new());
    let mut runner = FakeProcessRunner::new();
    runner.push_output(ProcessOutput::new(
        ProcessExit::SUCCESS,
        r#"{"outcome":1,"context_delta":["ok"]}"#,
        String::new(),
    ));
    let mut worker = CliWorkerPort::with_clock(config, runner, clock, Vec::new());
    record_check(failure, worker.dispatch(make_dispatched_job(1)).is_ok(), "env_worker_dispatch");
    for _ in 0..8 {
        if let Some(report) = worker.poll_report() {
            worker.acknowledge_report(report.job_id());
        }
    }
    let recorded = worker.runner().recorded_env_policies();
    record_check(
        failure,
        all_true(&[recorded.len() == 1, recorded.first() == Some(policy)]),
        "env_worker_policy_handoff",
    );
}

fn parse_nul_delimited_env(stdout: &str) -> BTreeMap<String, String> {
    let mut child = BTreeMap::new();
    for entry in stdout.split('\0').filter(|e| !e.is_empty()) {
        let (key, value) = entry.split_once('=').unwrap_or((entry, ""));
        drop(child.insert(key.to_owned(), value.to_owned()));
    }
    child
}

fn check_child_env_map(
    model: &ModelPolicy,
    parent_env: &BTreeMap<String, String>,
    child_env: &BTreeMap<String, String>,
    tolerate_macos_dyld: bool,
    seed: SimSeed,
) -> Result<RealChildEnvReport, SimError> {
    let mut report = RealChildEnvReport {
        seed,
        child_vars_verified: 0,
        parent_vars_withheld: 0,
        os_stripped_tolerated: 0,
    };

    for (key, value) in child_env {
        report.child_vars_verified += 1;
        if model_secret_like(key) && !model.secrets.iter().any(|s| s == key) {
            return Err(state_mismatch("env_real_secret_leak"));
        }
        if !model.allows(key) {
            return Err(state_mismatch("env_real_unexpected_var"));
        }
        if parent_env.get(key) != Some(value) {
            return Err(state_mismatch("env_real_value_mismatch"));
        }
    }

    for key in parent_env.keys() {
        let os_stripped = tolerate_macos_dyld && key.starts_with("DYLD_");
        if model.allows(key) {
            if !child_env.contains_key(key) {
                if os_stripped {
                    report.os_stripped_tolerated += 1;
                } else {
                    return Err(state_mismatch("env_real_allowed_var_missing"));
                }
            }
        } else {
            report.parent_vars_withheld += 1;
        }
    }

    Ok(report)
}

/// Run the seeded child-environment isolation DST oracle for one `seed`.
///
/// Pure and deterministic (zero OS process spawning or host-environment reads):
/// checks name validation, secret classification, provider defaults, bounded
/// policy construction, canonical sorting/deduplication, `Clone` fidelity,
/// sibling-provider secret isolation (secret-shaped and custom names), JSON
/// round trips with streaming bounds, and [`CliWorkerPort`] policy hand-off.
///
/// # Errors
///
/// Returns [`SimError`] when any decision, bound, canonicalization, round trip,
/// isolation check, or worker policy hand-off disagrees with the independent
/// specification model.
pub fn run_env_policy_chaos(seed: u64) -> Result<EnvPolicyChaosReport, SimError> {
    run_env_policy_chaos_inner(seed)
}

fn run_env_policy_chaos_inner(seed: u64) -> Result<EnvPolicyChaosReport, SimError> {
    let mut report = EnvPolicyChaosReport {
        seed: SimSeed(seed),
        policies_verified: 0,
        over_bound_refusals: 0,
        decisions_checked: 0,
        secret_decisions_checked: 0,
        sibling_isolation_checks: 0,
        worker_handoffs_verified: 0,
    };
    let mut rng = SimRng::from_u64(seed ^ 0xE4F0_11C7);
    let pool = build_name_pool(&mut rng, &[]);
    let mut failure = None;

    check_name_validation(&pool, &mut failure);
    check_provider_defaults(&pool, &mut failure);
    check_sibling_provider_isolation(&mut rng, &mut report, &mut failure);

    for idx in 0..8 {
        let (profiles, op, sec, model) = generate_policy_inputs(&mut rng, &pool, true);
        let (np, no, ns) = (profiles.len(), op.len(), sec.len());
        match ChildEnvPolicy::try_new(profiles, op, sec) {
            Ok(policy) => {
                record_check(
                    &mut failure,
                    all_true(&[
                        np <= MAX_OPERATIONAL_ENV_PROFILES,
                        no <= MAX_OPERATIONAL_ENV_VARS,
                        ns <= MAX_SECRET_ENV_VARS,
                    ]),
                    "env_policy_bound_not_enforced",
                );
                report.policies_verified += 1;
                check_policy_against_model(&policy, &model, &pool, &mut report, &mut failure);
                check_serde_round_trip_and_bounds(&policy, &pool, &mut failure);
                if idx < 2 {
                    let provider =
                        if idx == 0 { CliProviderKind::Codex } else { CliProviderKind::Agy };
                    check_worker_policy_handoff(&policy, provider, &mut failure);
                    report.worker_handoffs_verified += 1;
                }
            }
            Err(err) => {
                report.over_bound_refusals += 1;
                record_check(
                    &mut failure,
                    is_expected_policy_refusal(err, np, no, ns),
                    "env_policy_spurious_refusal",
                );
            }
        }
    }

    finish_oracle(failure).map(|()| report)
}

/// Execute `/usr/bin/env -0` through an injectable [`ProcessRunner`] under a
/// seeded [`ChildEnvPolicy`] and verify the observed child environment against
/// `parent_env` and the independent specification model.
///
/// Tolerates macOS SIP `DYLD_*` stripping of allowed variables when running on
/// macOS while still failing closed on any unallowed `DYLD_*` or secret leak.
///
/// # Errors
///
/// Returns [`SimError`] if the runner fails, emits a secret without opt-in,
/// emits an unexpected variable, alters a forwarded value, or omits an allowed
/// variable.
pub fn verify_child_env_with_runner<R: ProcessRunner>(
    seed: u64,
    runner: &mut R,
    parent_env: &BTreeMap<String, String>,
) -> Result<RealChildEnvReport, SimError> {
    verify_child_env_with_runner_and_dyld_policy(
        seed,
        runner,
        parent_env,
        cfg!(target_os = "macos"),
    )
}

fn verify_child_env_with_runner_and_dyld_policy<R: ProcessRunner>(
    seed: u64,
    runner: &mut R,
    parent_env: &BTreeMap<String, String>,
    tolerate_macos_dyld: bool,
) -> Result<RealChildEnvReport, SimError> {
    let mut rng = SimRng::from_u64(seed ^ 0x91A4_5C3D);
    let parent_keys: Vec<String> = parent_env.keys().cloned().collect();
    let pool = build_name_pool(&mut rng, &parent_keys);
    let (profiles, op, sec, model) = generate_policy_inputs(&mut rng, &pool, false);
    let output = ChildEnvPolicy::try_new(profiles, op, sec)
        .ok()
        .zip(ProgramName::try_new("/usr/bin/env").ok())
        .zip(CommandArgs::try_new(vec!["-0".to_owned()]).ok())
        .ok_or(state_mismatch("env_real_command_spec"))
        .and_then(|((policy, program), args)| {
            let command =
                CommandSpec { program, args, stdin: CommandStdin::empty(), working_dir: None };
            let Ok(Some(output)) = runner.run_with_env_policy(&command, &policy, None, None, None)
            else {
                return Err(state_mismatch("env_real_runner_failed"));
            };
            Ok(output)
        })?;
    if output.exit != ProcessExit::SUCCESS {
        return Err(state_mismatch("env_real_non_zero_exit"));
    }
    let child_env = parse_nul_delimited_env(&output.stdout);
    check_child_env_map(&model, parent_env, &child_env, tolerate_macos_dyld, SimSeed(seed))
}

#[cfg(test)]
#[path = "../tests/unit/env_policy_chaos.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/env_policy_chaos.rs"]
mod proptests;
