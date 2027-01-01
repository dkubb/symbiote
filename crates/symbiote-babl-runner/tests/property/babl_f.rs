use core::num::NonZeroU32;
use core::str::FromStr as _;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use proptest::prelude::*;
use symbiote_adapter_cli::{CliTimeoutSecs, FakeProcessRunner, ProcessExit, ProcessOutput};
use symbiote_babl::{
    AffectedCrates, BurndownMode, CandidateDetectorKind, CandidateSpec, CausalParents, ClaimStatus,
    CrateName, FormatVersion, GitOid, HumanVerdict, LinkedTags, MutationExitCheck,
    ObservationPayload, PreferenceStatus, PreferenceTension, PreventionLayer, RationaleText,
    RequirementTag, RetirementGateStatus, RuleId, SignalBody, SignalEvent, SignalEventParams,
    SignalLog, SignalSource, SignalSummary, WorkStratum, plan_promotions,
};
use symbiote_event_log::{EventCapacity, EventId};
use symbiote_runtime::{
    BablSignalLogRecord, FALLBACK_COMMIT_OID_HEX, InMemorySignalLogStore, ManualClock,
    ManualTempIdPort, SignalLogStore as _, encode_babl_signal_record,
};
use verin::ClosedSet as _;

use symbiote_babl_runner::babl_f::{
    BABLF_BACKTEST_PRODUCER_ID, BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID,
    BABLF_HUMAN_RULING_PRODUCER_ID, BABLF_PROPOSAL_PRODUCER_ID, BablFCommand, BablFDecideOptions,
    BablFOutput, BablFPreferenceCounts, BablFProposeOptions, BablFRecordMode, BablFReportOptions,
    BablFSubcommand, BablFTradeOffInput, ProducerHeads, admit_and_encode_proposal_event,
    append_line_durably, decode_babl_f_signal_log_str, decode_signal_line, execute_babl_f_decide,
    execute_babl_f_decide_with_store, execute_babl_f_propose, execute_babl_f_propose_with_fallback,
    execute_babl_f_propose_with_store, execute_babl_f_report, execute_babl_f_report_with_store,
    execute_babl_f_with_ports, next_producer_event_id, parse_babl_f_preferences_markdown,
    parse_event_id_arg, parse_human_verdict_arg, resolve_propose_commit_oid,
};
use symbiote_babl_runner::backtest::{BablFBacktestOptions, DEFAULT_BACKTEST_TIMEOUT_SECS};
use symbiote_babl_runner::review::{PreferencesPath, SignalLogPath};
use symbiote_babl_runner::types::OutputFormat;
use symbiote_babl_runner::watch::{
    DEFAULT_WATCH_REPO, SignalLogRecord as WatchSignalLogRecord, WATCH_SIGNAL_LOG_DIR_NAME,
    WATCH_SIGNAL_LOG_FILE_NAME, WatchLogFormatVersion, WatchRepoPath, WatchScratchDir,
};

static PROP_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_prop_dir(prefix: &str) -> std::path::PathBuf {
    let seq = PROP_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    drop(fs::create_dir_all(&dir));
    dir
}

#[derive(Debug)]
struct PropFaultStore {
    inner: InMemorySignalLogStore,
    zero_seq: bool,
    fail_append: bool,
}

impl symbiote_runtime::SignalLogStore for PropFaultStore {
    fn signal_log(&self) -> &SignalLog {
        self.inner.signal_log()
    }
    fn next_seq_for(&self, producer: u16) -> u64 {
        if self.zero_seq { 0 } else { self.inner.next_seq_for(producer) }
    }
    fn last_event_for(&self, producer: u16) -> Option<EventId> {
        self.inner.last_event_for(producer)
    }
    fn tail_health(&self) -> symbiote_runtime::LogTailHealth {
        self.inner.tail_health()
    }
    fn append_event(
        &mut self,
        id: EventId,
        event: SignalEvent,
    ) -> Result<symbiote_event_log::Accepted<SignalEvent>, symbiote_runtime::BablSignalLogError>
    {
        if self.fail_append {
            Err(symbiote_runtime::BablSignalLogError::LockHeld)
        } else {
            self.inner.append_event(id, event)
        }
    }
    fn append_next(
        &mut self,
        producer: u16,
        event: SignalEvent,
    ) -> Result<symbiote_event_log::Accepted<SignalEvent>, symbiote_runtime::BablSignalLogError>
    {
        self.inner.append_next(producer, event)
    }
}

fn prop_oid() -> Option<GitOid> {
    GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()
}

fn prop_obs(
    source: SignalSource,
    stratum: WorkStratum,
    summary_raw: &str,
    layer: Option<PreventionLayer>,
) -> Option<SignalEvent> {
    let krate = CrateName::try_new("symbiote-babl".to_owned()).ok()?;
    let tag = RequirementTag::parse("@BABL-13").ok()?;
    SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source,
        stratum,
        status: ClaimStatus::Observed,
        commit_oid: prop_oid()?,
        affected_crates: AffectedCrates::try_new(vec![krate]).ok()?,
        linked_tags: LinkedTags::try_new(vec![tag]).ok()?,
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: SignalSummary::try_new(summary_raw.to_owned()).ok()?,
            target_layer: layer,
            witness: None,
        }),
    })
    .ok()
}

fn prop_jsonl_line(id: EventId, ev: SignalEvent) -> Option<String> {
    let mut log = SignalLog::with_defaults();
    let acc = log.admit(id, ev).ok()?;
    Some(encode_babl_signal_record(&acc))
}

mod babl_f_props {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn covers_closed_sets_parsers_decoding_and_full_cli_pipeline(
            producer in 1u16..=64,
            seq in 1u64..=64,
            use_json in any::<bool>(),
            verdict_idx in 0usize..12,
        ) {
            let format = if use_json { OutputFormat::Json } else { OutputFormat::Text };

            // 1. Closed sets and producer constants
            for (idx, &sub) in BablFSubcommand::members().iter().enumerate() {
                prop_assert_eq!(sub.index(), idx);
                prop_assert_eq!(*sub.refined_index().as_inner(), idx);
                prop_assert_eq!(BablFSubcommand::verus_from_index(idx), Some(sub));
                prop_assert_eq!(BablFSubcommand::verus_parse_bytes(sub.as_str().as_bytes()), Some(sub));
                prop_assert_eq!(BablFSubcommand::parse(sub.as_str()), Ok(sub));
                prop_assert_eq!(BablFSubcommand::from_str(sub.as_str()), Ok(sub));
                prop_assert_eq!(sub.to_string(), sub.as_str());
            }
            prop_assert_eq!(BablFSubcommand::verus_from_index(4), None);
            prop_assert_eq!(BablFSubcommand::verus_parse_bytes(b"bad"), None);
            prop_assert!(BablFSubcommand::parse("bad").is_err());
            prop_assert_eq!(BABLF_BACKTEST_PRODUCER_ID, 15);

            prop_assert_eq!(BablFRecordMode::default(), BablFRecordMode::DryRun);
            prop_assert!(!BablFRecordMode::DryRun.writes_to_log());
            prop_assert!(BablFRecordMode::AppendToLog.writes_to_log());
            for (idx, &mode) in BablFRecordMode::members().iter().enumerate() {
                prop_assert_eq!(mode.index(), idx);
                prop_assert_eq!(BablFRecordMode::verus_from_index(idx), Some(mode));
                prop_assert_eq!(BablFRecordMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
                prop_assert_eq!(BablFRecordMode::parse(mode.as_str()), Ok(mode));
                prop_assert_eq!(BablFRecordMode::from_str(mode.as_str()), Ok(mode));
                prop_assert_eq!(mode.to_string(), mode.as_str());
            }
            prop_assert_eq!(BablFRecordMode::verus_from_index(2), None);
            prop_assert_eq!(BablFRecordMode::verus_parse_bytes(b"bad"), None);
            prop_assert!(BablFRecordMode::parse("bad").is_err());
            prop_assert_eq!(BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, 12);
            prop_assert_eq!(BABLF_PROPOSAL_PRODUCER_ID, 13);
            prop_assert_eq!(BABLF_HUMAN_RULING_PRODUCER_ID, 14);

            // 2. EventId and HumanVerdict CLI parsers
            let raw_id = format!("{producer}:{seq}");
            let parsed_id = parse_event_id_arg(&raw_id);
            prop_assert!(parsed_id.is_ok());
            prop_assert!(parse_event_id_arg("nosep").is_err());
            prop_assert!(parse_event_id_arg("bad:1").is_err());
            prop_assert!(parse_event_id_arg("1:bad").is_err());
            prop_assert!(parse_event_id_arg("0:1").is_err());

            let verdict_pairs = [
                ("accept", HumanVerdict::Accepted),
                ("accepted", HumanVerdict::Accepted),
                ("modify", HumanVerdict::Modified),
                ("modified", HumanVerdict::Modified),
                ("supersede", HumanVerdict::Superseded),
                ("superseded", HumanVerdict::Superseded),
                ("reject", HumanVerdict::Rejected),
                ("rejected", HumanVerdict::Rejected),
                ("contest", HumanVerdict::Contested),
                ("contested", HumanVerdict::Contested),
                ("defer", HumanVerdict::Deferred),
                ("deferred", HumanVerdict::Deferred),
            ];
            let (raw_v, exp_v) = verdict_pairs[verdict_idx];
            prop_assert_eq!(parse_human_verdict_arg(raw_v), Ok(exp_v));
            for (v_str, v_val) in verdict_pairs {
                prop_assert_eq!(parse_human_verdict_arg(v_str), Ok(v_val));
            }
            prop_assert!(parse_human_verdict_arg("unknown").is_err());

            // 3. Preferences markdown parser (all inference branches + errors)
            let md = concat!(
                "# Header\n",
                "preamble\n",
                "```\n",
                "- **fenced**\n",
                "```\n",
                "## S1\n",
                "\n",
                "- **Type Rule!**\n",
                "  - `stratum`: `L2`\n",
                "  - `enforcement_owner`: verin types\n",
                "  - extra note ignored\n",
                "- **Proof Rule**\n",
                "  - `stratum`: L3\n",
                "  - `enforcement_owner`: verus proof\n",
                "* **Tool Rule**\n",
                "  - `stratum`: L2\n",
                "  - `enforcement_owner`: clippy\n",
                "- **Eval Rule**\n",
                "  - `stratum`: L1\n",
                "  - `enforcement_owner`: dst coverage\n",
                "- **Guide Rule**\n",
                "  - `stratum`: L4\n",
                "  - `enforcement_owner`: manual\n",
                "## S2\n",
                "- **New Rule**\n",
                "  - `id`: `local:new-rule`\n",
                "  - `stratum`: L2\n",
                "  - `layer`: `boundary_proof`\n",
                "  - `topic`: `soft_limit_crossing`\n",
                "  - `supersedes`: `local:old-rule`\n",
                "- **Old Rule**\n",
                "  - `id`: `local:old-rule`\n",
                "  - `stratum`: L2\n",
                "  - `layer`: `guidance`\n",
                "  - `topic`: `soft_limit_crossing`\n",
                "- **!!!**\n",
                "  - `stratum`: L1\n",
                "- ",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
                "  - `stratum`: L1\n",
            );
            let parsed_prefs = parse_babl_f_preferences_markdown(md);
            prop_assert!(parsed_prefs.is_ok());
            if let Ok(mut rules) = parsed_prefs {
                rules[0].status = PreferenceStatus::Active;
                rules[1].status = PreferenceStatus::Contested;
                rules[2].status = PreferenceStatus::Superseded;
                rules[3].status = PreferenceStatus::Retired;
                let counts = BablFPreferenceCounts::from_rules(&rules[..4]);
                prop_assert_eq!(counts.active, 1);
                prop_assert_eq!(counts.contested, 1);
                prop_assert_eq!(counts.superseded, 1);
                prop_assert_eq!(counts.retired, 1);
            }
            prop_assert_eq!(parse_babl_f_preferences_markdown("").ok(), Some(Vec::new()));
            for bad_md in [
                "## S\n- **No Stratum**\n",
                "## S\n- **Empty Stratum**\n  - `stratum`:   \n",
                "## S\n- **Bad Layer**\n  - `stratum`: L1\n  - `layer`: nope\n",
                "## S\n- **Bad Topic**\n  - `stratum`: L1\n  - `topic`: ``\n",
                "## S\n- **Bad Sup**\n  - `stratum`: L1\n  - `supersedes`: ``\n",
                "## S\n- **Bad Id**\n  - `id`: ``\n  - `stratum`: L1\n",
                "## S\n- \n  - `stratum`: L1\n",
            ] {
                prop_assert!(parse_babl_f_preferences_markdown(bad_md).is_err());
            }

            // 4. Multi-shape JSONL decoding & error paths
            if let (Some(ev1), Some(ev2), Some(ev3), Some(oid)) = (
                prop_obs(
                    SignalSource::SoftLimit,
                    WorkStratum::L2,
                    "soft limit crossed",
                    Some(PreventionLayer::Evaluation),
                ),
                prop_obs(
                    SignalSource::StaticVerify,
                    WorkStratum::L2,
                    "watch failure",
                    Some(PreventionLayer::DeterministicTool),
                ),
                prop_obs(
                    SignalSource::CrossReview,
                    WorkStratum::L3,
                    "foreign pack finding",
                    Some(PreventionLayer::Guidance),
                ),
                prop_oid(),
            ) && let (Ok(id10), Ok(id7), Ok(id12_2), Ok(r_new), Ok(r_old), Ok(t_rat)) = (
                EventId::try_new(10, 1),
                EventId::try_new(7, 1),
                EventId::try_new(12, 2),
                RuleId::try_new("local:new-rule".to_owned()),
                RuleId::try_new("local:old-rule".to_owned()),
                RationaleText::try_new("Preference tension.".to_owned()),
            ) && let Some(line1) = prop_jsonl_line(id10, ev1)
                && let Ok(line2) = serde_json::to_string(&WatchSignalLogRecord {
                    format_version: WatchLogFormatVersion::CURRENT,
                    event_id: id7,
                    event: ev2,
                    seed_window: None,
                    coverage_reading: None,
                })
                && let Ok(line3) = serde_json::to_string(&ev3)
            {
                let combined = format!("\n{line1}\n{line2}\n{line3}\n");
                let decoded = decode_babl_f_signal_log_str(&combined);
                prop_assert!(decoded.is_ok());

                let overlong = "a".repeat(symbiote_runtime::MAX_BABL_SIGNAL_LINE_BYTES + 1);
                prop_assert!(decode_babl_f_signal_log_str(&overlong).is_err());
                prop_assert!(decode_babl_f_signal_log_str("not-json").is_err());
                let dup_lines = format!("{line1}\n{line1}\n");
                let dup_is_err = decode_babl_f_signal_log_str(&dup_lines).is_err();
                prop_assert!(dup_is_err);
                if let Ok(rec) = serde_json::from_str::<BablSignalLogRecord>(&line1) {
                    let tampered = serde_json::json!({
                        "format_version": 1,
                        "event_id": rec.event_id(),
                        "depth": 9,
                        "event": rec.event(),
                    })
                    .to_string();
                    prop_assert!(decode_babl_f_signal_log_str(&tampered).is_err());
                }
                let mut overflow_seq = (i64::MAX as u64) + 1;
                prop_assert!(decode_signal_line(&line3, 1, &mut overflow_seq).is_err());

                let mut full_heads = ProducerHeads::new();
                if let Ok(max_id) = EventId::try_new(13, i64::MAX as u64) {
                    let _ = full_heads.insert(13, (i64::MAX as u64, max_id));
                    prop_assert!(next_producer_event_id(&full_heads, 13).is_err());
                }

                if let Ok((log, _)) = decoded {
                    prop_assert!(resolve_propose_commit_oid(Some(&oid), &log, None).is_ok());
                    prop_assert!(resolve_propose_commit_oid(None, &log, None).is_ok());
                    let empty_log = SignalLog::with_defaults();
                    prop_assert!(
                        resolve_propose_commit_oid(None, &empty_log, Some(FALLBACK_COMMIT_OID_HEX))
                            .is_ok()
                    );
                    prop_assert!(resolve_propose_commit_oid(None, &empty_log, None).is_err());

                    let plan = plan_promotions(&log, &[]);
                    if let Some(first_prop) = plan.proposals.first()
                        && let Ok(prop_ev) = first_prop.to_signal_event(oid.clone())
                    {
                        let mut tiny = SignalLog::new(EventCapacity::MIN, EventCapacity::MIN);
                        let mut th = ProducerHeads::new();
                        prop_assert!(
                            admit_and_encode_proposal_event(&mut tiny, &mut th, prop_ev.clone())
                                .is_err()
                        );
                        let mut fresh = SignalLog::with_defaults();
                        prop_assert!(
                            admit_and_encode_proposal_event(&mut fresh, &mut full_heads, prop_ev)
                                .is_err()
                        );
                    }
                }

                // 5. End-to-end execute_babl_f (report, propose dry/record/dup, decide ok/err, I/O errors)
                let dir = fresh_prop_dir("symbiote-prop-babl-f");
                let log_file = dir.join("babl.jsonl");
                let pref_file = dir.join("PREFERENCES.md");
                if let Ok(tension_payload) =
                    PreferenceTension::try_new(r_new.clone(), r_old.clone(), WorkStratum::L2, t_rat)
                    && let Ok(tension_ev) = SignalEvent::try_new(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::CrossReview,
                        stratum: WorkStratum::L2,
                        status: ClaimStatus::Contested,
                        commit_oid: oid.clone(),
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: CausalParents::empty(),
                        body: SignalBody::PreferenceTension(tension_payload),
                    })
                    && let Some(line_t) = prop_jsonl_line(id12_2, tension_ev)
                    && fs::write(&log_file, format!("{line1}\n{line2}\n{line3}\n{line_t}\n")).is_ok()
                    && fs::write(&pref_file, md).is_ok()
                    && let (Ok(log_path), Ok(pref_path)) = (
                        SignalLogPath::try_new(log_file.to_string_lossy().into_owned()),
                        PreferencesPath::try_new(pref_file.to_string_lossy().into_owned()),
                    )
                {
                    let clock = ManualClock::new();
                    let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::MIN);
                    let mut runner = FakeProcessRunner::new();
                    let Ok(default_repo) = WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned())
                    else {
                        prop_assert!(false);
                        return Ok(());
                    };
                    let rep_cmd = BablFCommand::Report(BablFReportOptions {
                        repo_path: default_repo.clone(),
                        signal_log: Some(log_path.clone()),
                        preferences: Some(pref_path.clone()),
                        format,
                    });
                    prop_assert_eq!(rep_cmd.format(), format);
                    let rep_ok = matches!(
                        execute_babl_f_with_ports(&rep_cmd, &mut runner, &clock, &temp_id),
                        Ok(BablFOutput::Report(_))
                    );
                    prop_assert!(rep_ok);

                    // Default signal-log resolution via common Git dir (ok + fail-closed)
                    let common_git = dir.join("common-git");
                    let durable_log = common_git
                        .join(WATCH_SIGNAL_LOG_DIR_NAME)
                        .join(WATCH_SIGNAL_LOG_FILE_NAME);
                    if let Some(p) = durable_log.parent() {
                        drop(fs::create_dir_all(p));
                    }
                    drop(fs::copy(&log_file, &durable_log));
                    let mut def_runner = FakeProcessRunner::new();
                    def_runner.push_stdout(format!("{}\n", common_git.display()));
                    let def_rep_ok = execute_babl_f_report(
                        &BablFReportOptions {
                            repo_path: default_repo.clone(),
                            signal_log: None,
                            preferences: None,
                            format,
                        },
                        &mut def_runner,
                    )
                    .is_ok();
                    prop_assert!(def_rep_ok);
                    let def_rep_err = execute_babl_f_report(
                        &BablFReportOptions {
                            repo_path: default_repo.clone(),
                            signal_log: None,
                            preferences: None,
                            format,
                        },
                        &mut runner,
                    )
                    .is_err();
                    prop_assert!(def_rep_err);
                    let def_prop_err = execute_babl_f_propose(
                        &BablFProposeOptions {
                            repo_path: default_repo.clone(),
                            signal_log: None,
                            preferences: None,
                            commit_oid: None,
                            record_mode: BablFRecordMode::DryRun,
                            format,
                        },
                        &mut runner,
                    )
                    .is_err();
                    prop_assert!(def_prop_err);
                    if let Ok(d_rat) = RationaleText::try_new("def rat".to_owned()) {
                        let def_dec_err = execute_babl_f_decide(
                            &BablFDecideOptions {
                                repo_path: default_repo.clone(),
                                signal_log: None,
                                target_event: id10,
                                verdict: HumanVerdict::Deferred,
                                rationale: d_rat,
                                preferences: None,
                                commit_oid: None,
                                supersedes_rule: None,
                                trade_off: None,
                                retirement_gate: None,
                                format,
                            },
                            &mut runner,
                        )
                        .is_err();
                        prop_assert!(def_dec_err);
                    }

                    let dry_cmd = BablFCommand::Propose(BablFProposeOptions {
                        repo_path: default_repo.clone(),
                        signal_log: Some(log_path.clone()),
                        preferences: Some(pref_path.clone()),
                        commit_oid: None,
                        record_mode: BablFRecordMode::DryRun,
                        format,
                    });
                    prop_assert_eq!(dry_cmd.format(), format);
                    let dry_ok = matches!(
                        execute_babl_f_with_ports(&dry_cmd, &mut runner, &clock, &temp_id),
                        Ok(BablFOutput::Propose(_))
                    );
                    prop_assert!(dry_ok);

                    let rec_cmd = BablFCommand::Propose(BablFProposeOptions {
                        repo_path: default_repo.clone(),
                        signal_log: Some(log_path.clone()),
                        preferences: Some(pref_path.clone()),
                        commit_oid: Some(oid.clone()),
                        record_mode: BablFRecordMode::AppendToLog,
                        format,
                    });
                    let rec_res = execute_babl_f_with_ports(&rec_cmd, &mut runner, &clock, &temp_id);
                    prop_assert!(rec_res.is_ok());
                    // Second call skips already-recorded proposals
                    let rec_dup = execute_babl_f_with_ports(&rec_cmd, &mut runner, &clock, &temp_id);
                    prop_assert!(rec_dup.is_ok());

                    if let (Ok(bt_sig), Ok(bt_cand), Ok(bt_repo), Ok(bt_sc)) = (
                        SignalLogPath::try_new(dir.join("bt.jsonl").to_string_lossy().into_owned()),
                        CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
                        WatchRepoPath::try_new(dir.to_string_lossy().into_owned()),
                        WatchScratchDir::try_new(dir.join("sc").to_string_lossy().into_owned()),
                    ) {
                        let bt_cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                            fix_commit: oid.clone(),
                            candidate: bt_cand,
                            detector_kind: CandidateDetectorKind::ClippyConfig,
                            rule_id: None,
                            repo_path: bt_repo,
                            scratch_dir: Some(bt_sc),
                            signal_log: Some(bt_sig),
                            timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                            stratum: WorkStratum::L2,
                            affected_crates: AffectedCrates::empty(),
                            linked_tags: LinkedTags::empty(),
                            burndown_mode: BurndownMode::Disabled,
                            plan_file: None,
                            draft_branch: None,
                            autofix_tool: None,
                            format,
                        }));
                        prop_assert_eq!(bt_cmd.format(), format);
                        let mut bt_runner = FakeProcessRunner::new();
                        bt_runner.push_output(ProcessOutput::new(
                            ProcessExit::SUCCESS,
                            "1111111111111111111111111111111111111111",
                            "",
                        ));
                        for _ in 0..8 {
                            bt_runner.push_output(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
                        }
                        let bt_ok = matches!(
                            execute_babl_f_with_ports(&bt_cmd, &mut bt_runner, &clock, &temp_id),
                            Ok(BablFOutput::Backtest(_))
                        );
                        prop_assert!(bt_ok);
                    }

                    if let Ok(BablFOutput::Propose(p_out)) = rec_res
                        && let Some(&target_id) = p_out.recorded_event_ids.first()
                        && let (Ok(rat), Ok(why), Ok(ctx)) = (
                            RationaleText::try_new("Accepted ruling.".to_owned()),
                            RationaleText::try_new("Proof wins.".to_owned()),
                            RationaleText::try_new("L2 check.".to_owned()),
                        )
                    {
                        let dec_cmd = BablFCommand::Decide(Box::new(BablFDecideOptions {
                            repo_path: default_repo.clone(),
                            signal_log: Some(log_path.clone()),
                            target_event: target_id,
                            verdict: HumanVerdict::Accepted,
                            rationale: rat.clone(),
                            preferences: Some(pref_path.clone()),
                            commit_oid: Some(oid),
                            supersedes_rule: Some(r_old.clone()),
                            trade_off: Some(BablFTradeOffInput {
                                winning_rule: r_new.clone(),
                                yielding_rule: r_old.clone(),
                                why: why.clone(),
                                context: ctx.clone(),
                            }),
                            retirement_gate: Some(MutationExitCheck {
                                replacement_layer: PreventionLayer::BoundaryProof,
                                retired_layer: PreventionLayer::Guidance,
                                mutants_tested: 2,
                                mutants_killed: 2,
                                witness: None,
                            }),
                            format,
                        }));
                        prop_assert_eq!(dec_cmd.format(), format);
                        let dec_ok = matches!(
                            execute_babl_f_with_ports(&dec_cmd, &mut runner, &clock, &temp_id),
                            Ok(BablFOutput::Decide(ref d))
                                if d.retirement_gate_status == Some(RetirementGateStatus::Satisfied)
                        );
                        prop_assert!(dec_ok);

                        // Error paths for decide
                        if let Ok(bad_target) = EventId::try_new(99, 99) {
                            let bad_target_err = execute_babl_f_decide(
                                &BablFDecideOptions {
                                    repo_path: default_repo.clone(),
                                    signal_log: Some(log_path.clone()),
                                    target_event: bad_target,
                                    verdict: HumanVerdict::Accepted,
                                    rationale: rat.clone(),
                                    preferences: None,
                                    commit_oid: None,
                                    supersedes_rule: None,
                                    trade_off: None,
                                    retirement_gate: None,
                                    format,
                                },
                                &mut runner,
                            )
                            .is_err();
                            prop_assert!(bad_target_err);
                        }
                        let same_rule_err = execute_babl_f_decide(
                            &BablFDecideOptions {
                                repo_path: default_repo.clone(),
                                signal_log: Some(log_path.clone()),
                                target_event: id10,
                                verdict: HumanVerdict::Accepted,
                                rationale: rat.clone(),
                                preferences: None,
                                commit_oid: None,
                                supersedes_rule: None,
                                trade_off: Some(BablFTradeOffInput {
                                    winning_rule: r_new.clone(),
                                    yielding_rule: r_new,
                                    why,
                                    context: ctx,
                                }),
                                retirement_gate: None,
                                format,
                            },
                            &mut runner,
                        )
                        .is_err();
                        prop_assert!(same_rule_err);
                        let weak_gate_err = execute_babl_f_decide(
                            &BablFDecideOptions {
                                repo_path: default_repo.clone(),
                                signal_log: Some(log_path.clone()),
                                target_event: id10,
                                verdict: HumanVerdict::Accepted,
                                rationale: rat,
                                preferences: None,
                                commit_oid: None,
                                supersedes_rule: None,
                                trade_off: None,
                                retirement_gate: Some(MutationExitCheck {
                                    replacement_layer: PreventionLayer::BoundaryProof,
                                    retired_layer: PreventionLayer::Guidance,
                                    mutants_tested: 3,
                                    mutants_killed: 1,
                                    witness: None,
                                }),
                                format,
                            },
                            &mut runner,
                        )
                        .is_err();
                        prop_assert!(weak_gate_err);
                    }

                    // File I/O and sync error branches
                    if let (Ok(abs_log), Ok(abs_pref)) = (
                        SignalLogPath::try_new(dir.join("absent.jsonl").to_string_lossy().into_owned()),
                        PreferencesPath::try_new(dir.join("absent.md").to_string_lossy().into_owned()),
                    ) {
                        let abs_log_err = execute_babl_f_report(
                            &BablFReportOptions {
                                repo_path: default_repo.clone(),
                                signal_log: Some(abs_log.clone()),
                                preferences: None,
                                format,
                            },
                            &mut runner,
                        )
                        .is_err();
                        prop_assert!(abs_log_err);
                        let abs_pref_err = execute_babl_f_report(
                            &BablFReportOptions {
                                repo_path: default_repo.clone(),
                                signal_log: Some(log_path.clone()),
                                preferences: Some(abs_pref.clone()),
                                format,
                            },
                            &mut runner,
                        )
                        .is_err();
                        prop_assert!(abs_pref_err);
                        let abs_prop_err = execute_babl_f_propose(
                            &BablFProposeOptions {
                                repo_path: default_repo.clone(),
                                signal_log: Some(abs_log.clone()),
                                preferences: None,
                                commit_oid: None,
                                record_mode: BablFRecordMode::DryRun,
                                format,
                            },
                            &mut runner,
                        )
                        .is_err();
                        prop_assert!(abs_prop_err);
                        let abs_prop_pref_err = execute_babl_f_propose(
                            &BablFProposeOptions {
                                repo_path: default_repo.clone(),
                                signal_log: Some(log_path.clone()),
                                preferences: Some(abs_pref.clone()),
                                commit_oid: None,
                                record_mode: BablFRecordMode::DryRun,
                                format,
                            },
                            &mut runner,
                        )
                        .is_err();
                        prop_assert!(abs_prop_pref_err);
                        let empty_file = dir.join("empty.jsonl");
                        drop(fs::write(&empty_file, ""));
                        if let Ok(empty_path) = SignalLogPath::try_new(
                            empty_file.to_string_lossy().into_owned(),
                        ) {
                            let no_fb_err = execute_babl_f_propose_with_fallback(
                                &BablFProposeOptions {
                                    repo_path: default_repo.clone(),
                                    signal_log: Some(empty_path),
                                    preferences: None,
                                    commit_oid: None,
                                    record_mode: BablFRecordMode::DryRun,
                                    format,
                                },
                                &mut runner,
                                None,
                            )
                            .is_err();
                            prop_assert!(no_fb_err);
                        }
                        if let Ok(p_rat) = RationaleText::try_new("prop rat".to_owned()) {
                            let abs_dec_log_err = execute_babl_f_decide(
                                &BablFDecideOptions {
                                    repo_path: default_repo.clone(),
                                    signal_log: Some(abs_log),
                                    target_event: id10,
                                    verdict: HumanVerdict::Deferred,
                                    rationale: p_rat.clone(),
                                    preferences: None,
                                    commit_oid: None,
                                    supersedes_rule: None,
                                    trade_off: None,
                                    retirement_gate: None,
                                    format,
                                },
                                &mut runner,
                            )
                            .is_err();
                            prop_assert!(abs_dec_log_err);
                            let abs_dec_pref_err = execute_babl_f_decide(
                                &BablFDecideOptions {
                                    repo_path: default_repo.clone(),
                                    signal_log: Some(log_path.clone()),
                                    target_event: id10,
                                    verdict: HumanVerdict::Deferred,
                                    rationale: p_rat.clone(),
                                    preferences: Some(abs_pref),
                                    commit_oid: None,
                                    supersedes_rule: None,
                                    trade_off: None,
                                    retirement_gate: None,
                                    format,
                                },
                                &mut runner,
                            )
                            .is_err();
                            prop_assert!(abs_dec_pref_err);
                            let dec_sync_err = symbiote_runtime::sync_probe::with_sync(
                                std::rc::Rc::new(|_| {
                                    Err(std::io::Error::other("injected decide sync fail"))
                                }),
                                || {
                                    execute_babl_f_decide(
                                        &BablFDecideOptions {
                                            repo_path: default_repo.clone(),
                                            signal_log: Some(log_path.clone()),
                                            target_event: id10,
                                            verdict: HumanVerdict::Deferred,
                                            rationale: p_rat.clone(),
                                            preferences: None,
                                            commit_oid: None,
                                            supersedes_rule: None,
                                            trade_off: None,
                                            retirement_gate: None,
                                            format,
                                        },
                                        &mut runner,
                                    )
                                },
                            )
                            .is_err();
                            prop_assert!(dec_sync_err);

                            // Overflow producer 13 and 14 inside propose and decide
                            let ov_file = dir.join("ov.jsonl");
                            if let (Ok(id13m), Ok(id14m), Some(o13), Some(o14)) = (
                                EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, i64::MAX as u64),
                                EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, i64::MAX as u64),
                                prop_obs(
                                    SignalSource::SoftLimit,
                                    WorkStratum::L2,
                                    "max 13",
                                    Some(PreventionLayer::Evaluation),
                                ),
                                prop_obs(
                                    SignalSource::SoftLimit,
                                    WorkStratum::L2,
                                    "max 14",
                                    Some(PreventionLayer::Evaluation),
                                ),
                            ) && let (Some(l13), Some(l14)) =
                                (prop_jsonl_line(id13m, o13), prop_jsonl_line(id14m, o14))
                                && fs::write(&ov_file, format!("{l13}\n{l14}\n")).is_ok()
                                && let Ok(ov_path) = SignalLogPath::try_new(
                                    ov_file.to_string_lossy().into_owned(),
                                )
                            {
                                let ov_prop_err = execute_babl_f_propose(
                                    &BablFProposeOptions {
                                        repo_path: default_repo.clone(),
                                        signal_log: Some(ov_path.clone()),
                                        preferences: None,
                                        commit_oid: None,
                                        record_mode: BablFRecordMode::AppendToLog,
                                        format,
                                    },
                                    &mut runner,
                                )
                                .is_err();
                                prop_assert!(ov_prop_err);
                                let ov_dec_err = execute_babl_f_decide(
                                    &BablFDecideOptions {
                                        repo_path: default_repo.clone(),
                                        signal_log: Some(ov_path),
                                        target_event: id13m,
                                        verdict: HumanVerdict::Deferred,
                                        rationale: p_rat,
                                        preferences: None,
                                        commit_oid: None,
                                        supersedes_rule: None,
                                        trade_off: None,
                                        retirement_gate: None,
                                        format,
                                    },
                                    &mut runner,
                                )
                                .is_err();
                                prop_assert!(ov_dec_err);
                            }
                        }
                        let fresh_rec_file = dir.join("fresh-rec.jsonl");
                        drop(fs::write(&fresh_rec_file, format!("{line1}\n")));
                        if let Ok(fresh_rec_path) = SignalLogPath::try_new(
                            fresh_rec_file.to_string_lossy().into_owned(),
                        ) {
                            let prop_sync_err = symbiote_runtime::sync_probe::with_sync(
                                std::rc::Rc::new(|_| {
                                    Err(std::io::Error::other("injected propose sync fail"))
                                }),
                                || {
                                    execute_babl_f_propose(
                                        &BablFProposeOptions {
                                            repo_path: default_repo.clone(),
                                            signal_log: Some(fresh_rec_path),
                                            preferences: None,
                                            commit_oid: None,
                                            record_mode: BablFRecordMode::AppendToLog,
                                            format,
                                        },
                                        &mut runner,
                                    )
                                },
                            )
                            .is_err();
                            prop_assert!(prop_sync_err);
                        }
                    }
                    let empty_append_err = append_line_durably(std::path::Path::new(""), "{}").is_err();
                    prop_assert!(empty_append_err);
                    let locked_p = dir.join("locked.jsonl");
                    if let Ok(lf) = fs::OpenOptions::new()
                        .create(true)
                        .read(true)
                        .append(true)
                        .open(&locked_p)
                        && let Ok(held) =
                            symbiote_babl_runner::lock_exclusive_file(lf, "hold prop babl_f lock")
                    {
                        let locked_err = append_line_durably(&locked_p, "{}").is_err();
                        prop_assert!(locked_err);
                        drop(held);
                    }
                    let blocker = dir.join("blocker");
                    drop(fs::write(&blocker, "x"));
                    let child_append_err = append_line_durably(&blocker.join("child.jsonl"), "{}").is_err();
                    prop_assert!(child_append_err);
                    let dir_append_err = append_line_durably(&dir, "{}").is_err();
                    prop_assert!(dir_append_err);
                    let fail_sync = symbiote_runtime::sync_probe::with_sync(
                        std::rc::Rc::new(|_| Err(std::io::Error::other("injected sync failure"))),
                        || append_line_durably(&dir.join("sync-fail.jsonl"), "{}"),
                    );
                    prop_assert!(fail_sync.is_err());
                }
                drop(fs::remove_dir_all(&dir));

                // Exercise SignalLogStore-injected babl-f entry points cleanly in property suite.
                if let (
                    Some(ev1),
                    Some(ev2),
                    Ok(vpath),
                    Ok(repo_p),
                    Ok(rat),
                    Ok(r_win),
                    Ok(r_yield),
                    Ok(why),
                    Ok(ctx),
                ) = (
                    prop_obs(
                        SignalSource::DstSweep,
                        WorkStratum::L2,
                        "prop store obs 1",
                        Some(PreventionLayer::Evaluation),
                    ),
                    prop_obs(
                        SignalSource::DstSweep,
                        WorkStratum::L2,
                        "prop store obs 2",
                        Some(PreventionLayer::Evaluation),
                    ),
                    SignalLogPath::try_new("sim://prop_babl.jsonl".to_owned()),
                    WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()),
                    RationaleText::try_new("prop accept".to_owned()),
                    RuleId::try_new("rule-a".to_owned()),
                    RuleId::try_new("rule-b".to_owned()),
                    RationaleText::try_new("why".to_owned()),
                    RationaleText::try_new("ctx".to_owned()),
                ) {
                    let mut store = InMemorySignalLogStore::new();
                    if let Ok(acc1) = store.append_next(10, ev1.clone()) {
                        drop(store.append_next(10, ev2.clone()));
                        let rep = execute_babl_f_report_with_store(&store, &[], vpath.clone());
                        prop_assert_eq!(rep.report.total_events, 2);
                        prop_assert!(
                            execute_babl_f_propose_with_store(
                                &mut store,
                                &[],
                                vpath.clone(),
                                None,
                                BablFRecordMode::DryRun,
                            )
                            .is_ok()
                        );
                        if let Ok(rec) = execute_babl_f_propose_with_store(
                            &mut store,
                            &[],
                            vpath.clone(),
                            None,
                            BablFRecordMode::AppendToLog,
                        ) && let Some(&prop_id) = rec.recorded_event_ids.first()
                        {
                            prop_assert!(
                                execute_babl_f_propose_with_store(
                                    &mut store,
                                    &[],
                                    vpath.clone(),
                                    None,
                                    BablFRecordMode::AppendToLog,
                                )
                                .is_ok()
                            );
                            let mut opts = BablFDecideOptions {
                                repo_path: repo_p,
                                signal_log: Some(vpath.clone()),
                                target_event: prop_id,
                                verdict: HumanVerdict::Accepted,
                                rationale: rat,
                                preferences: None,
                                commit_oid: None,
                                supersedes_rule: None,
                                trade_off: Some(BablFTradeOffInput {
                                    winning_rule: r_win.clone(),
                                    yielding_rule: r_yield,
                                    why: why.clone(),
                                    context: ctx.clone(),
                                }),
                                retirement_gate: None,
                                format: OutputFormat::Json,
                            };
                            prop_assert!(
                                execute_babl_f_decide_with_store(
                                    &mut store,
                                    &[],
                                    &opts,
                                    vpath.clone(),
                                )
                                .is_ok()
                            );
                            if let Ok(unknown_id) = EventId::try_new(99, 99) {
                                opts.target_event = unknown_id;
                                prop_assert!(
                                    execute_babl_f_decide_with_store(
                                        &mut store,
                                        &[],
                                        &opts,
                                        vpath.clone(),
                                    )
                                    .is_err()
                                );
                            }
                            opts.target_event = prop_id;
                            opts.trade_off = Some(BablFTradeOffInput {
                                winning_rule: r_win.clone(),
                                yielding_rule: r_win,
                                why,
                                context: ctx,
                            });
                            prop_assert!(
                                execute_babl_f_decide_with_store(
                                    &mut store,
                                    &[],
                                    &opts,
                                    vpath.clone(),
                                )
                                .is_err()
                            );
                            opts.target_event = acc1.id();
                            opts.trade_off = None;
                            prop_assert!(
                                execute_babl_f_decide_with_store(
                                    &mut store,
                                    &[],
                                    &opts,
                                    vpath.clone(),
                                )
                                .is_err()
                            );
                            let mut cap_store = InMemorySignalLogStore::with_capacity(
                                EventCapacity::const_new::<2>(),
                                EventCapacity::const_new::<2>(),
                            );
                            if let Ok(ca) = cap_store.append_next(10, ev1) {
                                drop(cap_store.append_next(10, ev2));
                                prop_assert!(
                                    execute_babl_f_propose_with_store(
                                        &mut cap_store,
                                        &[],
                                        vpath.clone(),
                                        None,
                                        BablFRecordMode::AppendToLog,
                                    )
                                    .is_err()
                                );
                                opts.target_event = ca.id();
                                opts.verdict = HumanVerdict::Deferred;
                                prop_assert!(
                                    execute_babl_f_decide_with_store(
                                        &mut cap_store,
                                        &[],
                                        &opts,
                                        vpath.clone(),
                                    )
                                    .is_err()
                                );
                                let mut empty_s = InMemorySignalLogStore::new();
                                prop_assert!(
                                    execute_babl_f_propose_with_store(
                                        &mut empty_s,
                                        &[],
                                        vpath.clone(),
                                        None,
                                        BablFRecordMode::DryRun,
                                    )
                                    .is_err()
                                );
                                if let Some(fev) = prop_obs(
                                    SignalSource::DstSweep,
                                    WorkStratum::L2,
                                    "prop fault",
                                    Some(PreventionLayer::Evaluation),
                                ) {
                                    let mut fs_store = PropFaultStore {
                                        inner: InMemorySignalLogStore::new(),
                                        zero_seq: true,
                                        fail_append: false,
                                    };
                                    if let Ok(fa) = fs_store.append_next(10, fev) {
                                        opts.target_event = fa.id();
                                        prop_assert!(
                                            execute_babl_f_decide_with_store(
                                                &mut fs_store,
                                                &[],
                                                &opts,
                                                vpath.clone(),
                                            )
                                            .is_err()
                                        );
                                        fs_store.zero_seq = false;
                                        fs_store.fail_append = true;
                                        prop_assert!(
                                            execute_babl_f_decide_with_store(
                                                &mut fs_store,
                                                &[],
                                                &opts,
                                                vpath,
                                            )
                                            .is_err()
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

mod parse_human_verdict_arg {
    use super::*;

    proptest! {
        #[test]
        fn parses_trimmed_verdicts_and_rejects_unknown(
            verdict_idx in 0usize..12,
            pad_whitespace in any::<bool>(),
            invalid in "[a-z]{1,12}",
        ) {
            let pairs = [
                ("accept", HumanVerdict::Accepted),
                ("accepted", HumanVerdict::Accepted),
                ("modify", HumanVerdict::Modified),
                ("modified", HumanVerdict::Modified),
                ("supersede", HumanVerdict::Superseded),
                ("superseded", HumanVerdict::Superseded),
                ("reject", HumanVerdict::Rejected),
                ("rejected", HumanVerdict::Rejected),
                ("contest", HumanVerdict::Contested),
                ("contested", HumanVerdict::Contested),
                ("defer", HumanVerdict::Deferred),
                ("deferred", HumanVerdict::Deferred),
            ];
            let (raw, expected) = pairs[verdict_idx];
            let formatted = if pad_whitespace {
                format!("  {raw}  ")
            } else {
                raw.to_owned()
            };
            prop_assert_eq!(parse_human_verdict_arg(&formatted), Ok(expected));
            prop_assert!(parse_human_verdict_arg(&raw.to_ascii_uppercase()).is_err());
            if !pairs.iter().any(|&(k, _)| k == invalid) {
                prop_assert!(parse_human_verdict_arg(&invalid).is_err());
            }
        }
    }
}

mod execute_babl_f_report_with_store {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn reports_exact_event_count_without_mutating_store(count in 0usize..=4) {
            if let Ok(path) = SignalLogPath::try_new("sim://prop-report.jsonl".to_owned()) {
                let mut store = InMemorySignalLogStore::new();
                for i in 0..count {
                    if let Some(ev) = prop_obs(
                        SignalSource::DstSweep,
                        WorkStratum::L2,
                        &format!("prop report {i}"),
                        Some(PreventionLayer::Evaluation),
                    ) {
                        drop(store.append_next(10, ev));
                    }
                }
                let out = symbiote_babl_runner::execute_babl_f_report_with_store(
                    &store,
                    &[],
                    path.clone(),
                );
                prop_assert_eq!(out.signal_log, path);
                prop_assert_eq!(out.report.total_events, count);
                prop_assert_eq!(store.signal_log().len(), count);
            }
        }
    }
}

mod execute_babl_f_propose_with_store {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn dry_run_and_record_are_idempotent_and_fail_closed_on_overflow(extra in 0usize..=1) {
            if let Ok(path) = SignalLogPath::try_new("sim://prop-propose.jsonl".to_owned()) {
                let mut empty = InMemorySignalLogStore::new();
                prop_assert!(
                    symbiote_babl_runner::execute_babl_f_propose_with_store(
                        &mut empty,
                        &[],
                        path.clone(),
                        None,
                        BablFRecordMode::DryRun,
                    )
                    .is_err()
                );

                let mut store = InMemorySignalLogStore::new();
                let mut cap = InMemorySignalLogStore::with_capacity(
                    EventCapacity::const_new::<2>(),
                    EventCapacity::const_new::<2>(),
                );
                for i in 0..(2 + extra) {
                    if let Some(ev) = prop_obs(
                        SignalSource::DstSweep,
                        WorkStratum::L2,
                        &format!("prop propose {i}"),
                        Some(PreventionLayer::Evaluation),
                    ) {
                        drop(store.append_next(10, ev.clone()));
                        if i < 2 {
                            drop(cap.append_next(10, ev));
                        }
                    }
                }
                if let Ok(dry) = symbiote_babl_runner::execute_babl_f_propose_with_store(
                    &mut store,
                    &[],
                    path.clone(),
                    None,
                    BablFRecordMode::DryRun,
                ) {
                    prop_assert_eq!(dry.record_mode, BablFRecordMode::DryRun);
                    prop_assert_eq!(dry.recorded_event_ids, Vec::<EventId>::new());
                }
                if let Ok(rec) = symbiote_babl_runner::execute_babl_f_propose_with_store(
                    &mut store,
                    &[],
                    path.clone(),
                    None,
                    BablFRecordMode::AppendToLog,
                ) {
                    prop_assert_eq!(rec.record_mode, BablFRecordMode::AppendToLog);
                    prop_assert!(!rec.recorded_event_ids.is_empty());
                    if let Ok(again) = symbiote_babl_runner::execute_babl_f_propose_with_store(
                        &mut store,
                        &[],
                        path.clone(),
                        None,
                        BablFRecordMode::AppendToLog,
                    ) {
                        prop_assert_eq!(again.recorded_event_ids, Vec::<EventId>::new());
                    }
                }
                prop_assert!(
                    symbiote_babl_runner::execute_babl_f_propose_with_store(
                        &mut cap,
                        &[],
                        path.clone(),
                        None,
                        BablFRecordMode::AppendToLog,
                    )
                    .is_err()
                );

                // Backtest candidate recording & re-proposal after rejection + new clean backtest.
                if let (Some(oid), Ok(r_a), Ok(id_bt1), Ok(id_bt2), Ok(id_rej), Ok(sum), Ok(rat)) = (
                    prop_oid(),
                    RuleId::try_new("backtest:ast_grep_rule:store-prop-1111111111111111".to_owned()),
                    EventId::try_new(15, 1),
                    EventId::try_new(15, 2),
                    EventId::try_new(14, 1),
                    SignalSummary::try_new(
                        "ToolCandidateBacktested: kind=ast_grep_rule verdict=clean_catch candidate_digest=1111111111111111".to_owned(),
                    ),
                    RationaleText::try_new("reject".to_owned()),
                ) && let Ok(bt_ev) = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::StaticVerify,
                    stratum: WorkStratum::L2,
                    status: ClaimStatus::Observed,
                    commit_oid: oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: SignalBody::Observation(ObservationPayload {
                        summary: sum,
                        target_layer: Some(PreventionLayer::DeterministicTool),
                        witness: Some(symbiote_babl::ReproWitness::HistoricalBacktest {
                            fix_commit: oid.clone(),
                            pre_fix_caught: true,
                            post_fix_false_positives: 0,
                            detector_rule: r_a.clone(),
                        }),
                    }),
                }) {
                    let mut bt_store = InMemorySignalLogStore::new();
                    drop(bt_store.append_event(id_bt1, bt_ev.clone()));
                    if let Ok(first) = symbiote_babl_runner::execute_babl_f_propose_with_store(
                        &mut bt_store,
                        &[],
                        path.clone(),
                        Some(&oid),
                        BablFRecordMode::AppendToLog,
                    ) {
                        prop_assert_eq!(first.recorded_event_ids.len(), 2);
                    }
                    if let Some(prop_id) = bt_store.signal_log().accepted().iter().find_map(|acc| {
                        match acc.payload().body() {
                            SignalBody::Proposal(p) if p.rule_id() == &r_a => Some(acc.id()),
                            _ => None,
                        }
                    }) && let Ok(parents) = CausalParents::try_new(vec![prop_id])
                        && let Ok(rej_ev) = SignalEvent::try_new(SignalEventParams {
                            format_version: FormatVersion::V1,
                            source: SignalSource::HumanRuling,
                            stratum: WorkStratum::L2,
                            status: ClaimStatus::Rejected,
                            commit_oid: oid.clone(),
                            affected_crates: AffectedCrates::empty(),
                            linked_tags: LinkedTags::empty(),
                            causal_parents: parents,
                            body: SignalBody::HumanRuling(symbiote_babl::HumanRulingPayload {
                                target_event: prop_id,
                                verdict: HumanVerdict::Rejected,
                                rationale: rat,
                                trade_off: None,
                                rule_transitions: None,
                            }),
                        })
                    {
                        drop(bt_store.append_event(id_rej, rej_ev));
                        if let Ok(after_rej) =
                            symbiote_babl_runner::execute_babl_f_propose_with_store(
                                &mut bt_store,
                                &[],
                                path.clone(),
                                Some(&oid),
                                BablFRecordMode::AppendToLog,
                            )
                        {
                            prop_assert!(after_rej.recorded_event_ids.is_empty());
                        }
                        drop(bt_store.append_event(id_bt2, bt_ev));
                        if let Ok(after_new) =
                            symbiote_babl_runner::execute_babl_f_propose_with_store(
                                &mut bt_store,
                                &[],
                                path,
                                Some(&oid),
                                BablFRecordMode::AppendToLog,
                            )
                        {
                            prop_assert_eq!(after_new.recorded_event_ids.len(), 1);
                        }
                    }
                }
            }
        }
    }
}

mod append_line_durably {
    use core::cell::Cell;
    use std::collections::BTreeSet;
    use std::io;
    use std::path::Path;
    use std::rc::Rc;

    use super::*;
    use symbiote_babl_runner::RunnerError;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(12))]

        #[test]
        fn mixed_appends_and_sync_failures_preserve_exact_committed_lines(
            ops in prop::collection::vec(0u8..3, 1..6),
            case_id in 0u32..10_000,
        ) {
            let dir = std::env::temp_dir().join(format!(
                "symbiote-prop-babl-f-append-durably-{}-{case_id}",
                std::process::id()
            ));
            drop(fs::remove_dir_all(&dir));
            drop(fs::create_dir_all(&dir));

            let is_open_err = matches!(
                symbiote_babl_runner::babl_f::append_line_durably(Path::new(""), "{}"),
                Err(RunnerError::Io { operation: "open babl-f signal log for append", .. })
            );
            prop_assert!(is_open_err);
            let blocker = dir.join("blocker");
            drop(fs::write(&blocker, b"x"));
            let is_parent_err = matches!(
                symbiote_babl_runner::babl_f::append_line_durably(&blocker.join("c.jsonl"), "{}"),
                Err(RunnerError::Io { operation: "create babl-f signal log parent directory", .. })
            );
            prop_assert!(is_parent_err);

            let log_file = dir.join("sub").join("log.jsonl");
            let mut expected = String::new();
            for (idx, op) in ops.into_iter().enumerate() {
                let line = format!("{{\"i\":{idx}}}");
                match op {
                    0 => {
                        prop_assert!(
                            symbiote_babl_runner::babl_f::append_line_durably(&log_file, &line)
                                .is_ok()
                        );
                        expected.push_str(&line);
                        expected.push('\n');
                    }
                    1 => {
                        let calls = Rc::new(Cell::new(0usize));
                        let calls_ref = Rc::clone(&calls);
                        let res = symbiote_runtime::sync_probe::with_sync(
                            Rc::new(move |_| {
                                let n = calls_ref.get();
                                calls_ref.set(n + 1);
                                if n == 0 {
                                    Err(io::Error::other("prop babl_f sync fail"))
                                } else {
                                    Ok(())
                                }
                            }),
                            || symbiote_babl_runner::babl_f::append_line_durably(&log_file, &line),
                        );
                        let is_sync_err = matches!(
                            res,
                            Err(RunnerError::Io { operation: "sync babl-f signal log", .. })
                        );
                        prop_assert!(is_sync_err);
                        prop_assert_eq!(calls.get(), 2);
                    }
                    _ => {
                        let res = symbiote_runtime::sync_probe::with_sync(
                            Rc::new(|_| Err(io::Error::other("prop babl_f rollback fail"))),
                            || symbiote_babl_runner::babl_f::append_line_durably(&log_file, &line),
                        );
                        let is_rb_err = matches!(
                            res,
                            Err(RunnerError::Io {
                                operation: "rollback babl-f signal log",
                                ref detail,
                            }) if detail.contains("prop babl_f rollback fail")
                                && detail.contains("rollback to ")
                        );
                        prop_assert!(is_rb_err);
                    }
                }
                let actual = fs::read_to_string(&log_file).unwrap_or_default();
                prop_assert_eq!(actual, expected.clone());
            }

            if let Ok(lf) = fs::OpenOptions::new().create(true).read(true).append(true).open(&log_file)
                && let Ok(held) = symbiote_babl_runner::lock_exclusive_file(lf, "prop hold")
            {
                let is_lock_err = matches!(
                    symbiote_babl_runner::babl_f::append_line_durably(&log_file, "{}"),
                    Err(RunnerError::SignalLogLocked { .. })
                );
                prop_assert!(is_lock_err);
                drop(held);
            }

            // Torn trailing line on disk: sync failure fails closed; clean sync truncates before append.
            let torn_payload = format!("{expected}{{\"torn\":true");
            if fs::write(&log_file, torn_payload.as_bytes()).is_ok() {
                let tail_err = symbiote_runtime::sync_probe::with_sync(
                    Rc::new(|_| Err(io::Error::other("prop babl_f tail sync fail"))),
                    || symbiote_babl_runner::babl_f::append_line_durably(&log_file, "{\"after\":1}"),
                );
                let is_tail_err = matches!(
                    tail_err,
                    Err(RunnerError::Io {
                        operation: "truncate torn babl-f signal log tail",
                        ..
                    })
                );
                prop_assert!(is_tail_err);
            }
            if fs::write(&log_file, torn_payload.as_bytes()).is_ok() {
                let after_line = "{\"after\":1}";
                let ok = symbiote_babl_runner::babl_f::append_line_durably(&log_file, after_line)
                    .is_ok();
                prop_assert!(ok);
                expected.push_str(after_line);
                expected.push('\n');
                prop_assert_eq!(fs::read_to_string(&log_file).unwrap_or_default(), expected);
            }
            drop(fs::remove_dir_all(&dir));
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        /// Rulings one after the other get numbers of their own, and each one ends its claim, so
        /// that a second ruling on it is refused and writes nothing.
        #[test]
        fn rulings_one_after_the_other_keep_the_log_readable(
            targets in prop::collection::vec(1_u64..=4, 1..8),
        ) {
            let dir = fresh_prop_dir("babl-rulings");
            let log = dir.join("signals.jsonl");
            let mut text = String::new();
            for seq in 1..=4 {
                let line = EventId::try_new(7, seq).ok().zip(prop_obs(
                    SignalSource::DstSweep,
                    WorkStratum::L2,
                    "seen",
                    None,
                ));
                let line = line.and_then(|(id, event)| prop_jsonl_line(id, event));
                prop_assert!(line.is_some());
                text.push_str(&line.unwrap_or_default());
                text.push('\n');
            }
            prop_assert!(fs::write(&log, &text).is_ok());
            let options = |seq: u64| {
                Some(BablFDecideOptions {
                    repo_path: WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?,
                    signal_log: SignalLogPath::try_new(log.to_string_lossy().into_owned()).ok(),
                    target_event: EventId::try_new(7, seq).ok()?,
                    verdict: HumanVerdict::Rejected,
                    rationale: RationaleText::try_new("because".to_owned()).ok()?,
                    preferences: None,
                    commit_oid: None,
                    supersedes_rule: None,
                    trade_off: None,
                    retirement_gate: None,
                    format: OutputFormat::Json,
                })
            };
            let mut decided = BTreeSet::new();
            for seq in targets {
                let before = fs::read(&log).unwrap_or_default();
                let options = options(seq);
                prop_assert!(options.is_some());
                let told = options.and_then(|options| {
                    execute_babl_f_decide(&options, &mut FakeProcessRunner::new()).ok()
                });
                let is_new = decided.insert(seq);
                prop_assert_eq!(told.is_some(), is_new);
                let next = u64::try_from(decided.len()).unwrap_or(0);
                if let Some(told) = told {
                    prop_assert_eq!(Some(told.event_id), EventId::try_new(14, next).ok());
                } else {
                    prop_assert_eq!(fs::read(&log).unwrap_or_default(), before);
                }
            }
            let text = fs::read_to_string(&log).unwrap_or_default();
            drop(fs::remove_dir_all(&dir));
            let read = decode_babl_f_signal_log_str(&text);
            prop_assert!(read.is_ok());
            let count = read.map_or(0, |(log, _)| log.accepted().len());
            prop_assert_eq!(count, 4 + decided.len());
        }
    }
}

mod load_babl_f_signal_log_file {
    use super::*;
    use symbiote_babl_runner::RunnerError;

    const WATCH_LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn honors_missing_policy_ignores_uncommitted_tails_and_refuses_damaged_complete_lines(
            cut_offset in 0usize..80,
            case_id in 0u32..10_000,
        ) {
            let dir = std::env::temp_dir().join(format!(
                "symbiote-prop-babl-f-load-file-{}-{case_id}",
                std::process::id()
            ));
            drop(fs::remove_dir_all(&dir));
            drop(fs::create_dir_all(&dir));

            let missing = dir.join("missing.jsonl");
            let allow_res = symbiote_babl_runner::load_babl_f_signal_log_file(&missing, true);
            prop_assert!(allow_res.is_ok());
            if let Ok((log, heads)) = allow_res {
                prop_assert_eq!(log.len(), 0);
                prop_assert_eq!(heads.len(), 0);
            }
            let disallow_err = matches!(
                symbiote_babl_runner::load_babl_f_signal_log_file(&missing, false),
                Err(RunnerError::Io { operation: "read babl-f signal log", .. })
            );
            prop_assert!(disallow_err);
            let dir_err = matches!(
                symbiote_babl_runner::load_babl_f_signal_log_file(&dir, true),
                Err(RunnerError::Io { operation: "read babl-f signal log", .. })
            );
            prop_assert!(dir_err);

            let first = WATCH_LOG.lines().next().unwrap_or("");
            let second = WATCH_LOG.lines().nth(1).unwrap_or("");
            let cut = cut_offset.min(second.len());
            let torn = format!("{first}\n{}", &second[..cut]);
            let log_path = dir.join("signals.jsonl");
            if fs::write(&log_path, torn.as_bytes()).is_ok() {
                let loaded = symbiote_babl_runner::load_babl_f_signal_log_file(&log_path, false);
                prop_assert!(loaded.is_ok());
                if let Ok((log, heads)) = loaded {
                    prop_assert_eq!(log.len(), 1);
                    prop_assert_eq!(heads.len(), 1);
                }
                prop_assert_eq!(fs::read(&log_path).ok(), Some(torn.into_bytes()));
            }

            if fs::write(&log_path, b"\xff\xfe\n").is_ok() {
                let utf8_err = matches!(
                    symbiote_babl_runner::load_babl_f_signal_log_file(&log_path, false),
                    Err(RunnerError::InvalidConfig { field: "signal_log", .. })
                );
                prop_assert!(utf8_err);
            }

            if fs::write(&log_path, format!("{first}\n{{bad}}\n")).is_ok() {
                let bad_err = matches!(
                    symbiote_babl_runner::load_babl_f_signal_log_file(&log_path, false),
                    Err(RunnerError::InvalidConfig { field: "signal_log", .. })
                );
                prop_assert!(bad_err);
            }

            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod decode_signal_line {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn decodes_all_three_formats_and_rejects_malformed_or_overflow_lines(
            seq_babl in 1u64..1000,
            seq_watch in 1u64..1000,
            start_import in 1u64..1000,
            line_no in 1usize..50,
        ) {
            if let (Some(ev_babl), Some(ev_watch), Some(ev_review)) = (
                prop_obs(
                    SignalSource::SoftLimit,
                    WorkStratum::L2,
                    "prop babl",
                    Some(PreventionLayer::Evaluation),
                ),
                prop_obs(
                    SignalSource::StaticVerify,
                    WorkStratum::L3,
                    "prop watch",
                    Some(PreventionLayer::DeterministicTool),
                ),
                prop_obs(
                    SignalSource::CrossReview,
                    WorkStratum::L3,
                    "prop review",
                    Some(PreventionLayer::Guidance),
                ),
            ) && let (Ok(id_babl), Ok(id_watch)) =
                (EventId::try_new(10, seq_babl), EventId::try_new(7, seq_watch))
                && let Some(line_babl) = prop_jsonl_line(id_babl, ev_babl.clone())
                && let Ok(line_watch) = serde_json::to_string(&WatchSignalLogRecord {
                    format_version: WatchLogFormatVersion::CURRENT,
                    event_id: id_watch,
                    event: ev_watch.clone(),
                    seed_window: None,
                    coverage_reading: None,
                })
                && let Ok(line_review) = serde_json::to_string(&ev_review)
            {
                let mut import_seq = start_import;
                prop_assert_eq!(
                    decode_signal_line(&line_babl, line_no, &mut import_seq).ok(),
                    Some((id_babl, Some(0), ev_babl))
                );
                prop_assert_eq!(import_seq, start_import);

                prop_assert_eq!(
                    decode_signal_line(&line_watch, line_no, &mut import_seq).ok(),
                    Some((id_watch, None, ev_watch))
                );
                prop_assert_eq!(import_seq, start_import);

                let expected_imp = EventId::try_new(
                    BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID,
                    start_import,
                )
                .ok();
                prop_assert_eq!(
                    decode_signal_line(&line_review, line_no, &mut import_seq).ok(),
                    expected_imp.map(|id| (id, None, ev_review))
                );
                prop_assert_eq!(import_seq, start_import + 1);

                let expected_line_tag = format!("line {line_no}");
                let mut overflow = (i64::MAX as u64) + 1;
                let overflow_err = decode_signal_line(&line_review, line_no, &mut overflow);
                prop_assert!(overflow_err.is_err());
                if let Err(err) = overflow_err {
                    prop_assert!(err.to_string().contains(&expected_line_tag));
                }

                let bad_err = decode_signal_line("{\"bad\":1}", line_no, &mut import_seq);
                prop_assert!(bad_err.is_err());
                if let Err(err) = bad_err {
                    prop_assert!(err.to_string().contains(&expected_line_tag));
                }
            }
        }
    }
}

mod decode_babl_f_signal_log_str {
    use super::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(16))]

        #[test]
        fn replays_mixed_shared_logs_and_enforces_depth_bounds_and_uniqueness(
            seq_babl in 1u64..500,
            seq_watch in 1u64..500,
            bad_depth in 2u16..20,
        ) {
            if let (Some(ev_babl), Some(ev_watch), Some(ev_review)) = (
                prop_obs(
                    SignalSource::SoftLimit,
                    WorkStratum::L2,
                    "prop babl",
                    Some(PreventionLayer::Evaluation),
                ),
                prop_obs(
                    SignalSource::StaticVerify,
                    WorkStratum::L3,
                    "prop watch",
                    Some(PreventionLayer::DeterministicTool),
                ),
                prop_obs(
                    SignalSource::CrossReview,
                    WorkStratum::L3,
                    "prop review",
                    Some(PreventionLayer::Guidance),
                ),
            ) && let (Ok(id_babl), Ok(id_watch), Ok(id_imp)) = (
                EventId::try_new(10, seq_babl),
                EventId::try_new(7, seq_watch),
                EventId::try_new(BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, 1),
            ) && let Some(line_babl) = prop_jsonl_line(id_babl, ev_babl)
                && let Ok(line_watch) = serde_json::to_string(&WatchSignalLogRecord {
                    format_version: WatchLogFormatVersion::CURRENT,
                    event_id: id_watch,
                    event: ev_watch,
                    seed_window: None,
                    coverage_reading: None,
                })
                && let Ok(line_review) = serde_json::to_string(&ev_review)
            {
                let mut exact_max = line_watch.clone();
                exact_max.push_str(
                    &" ".repeat(symbiote_runtime::MAX_BABL_SIGNAL_LINE_BYTES - exact_max.len()),
                );
                let combined = format!("\n{exact_max}\n{line_babl}\n{line_review}\n");
                let decoded = decode_babl_f_signal_log_str(&combined);
                prop_assert!(decoded.is_ok());
                if let Ok((log, heads)) = decoded {
                    prop_assert_eq!(log.len(), 3);
                    prop_assert_eq!(heads.get(&7), Some(&(seq_watch, id_watch)));
                    prop_assert_eq!(heads.get(&10), Some(&(seq_babl, id_babl)));
                    prop_assert_eq!(
                        heads.get(&BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID),
                        Some(&(1, id_imp))
                    );
                }

                let too_long = format!("{exact_max} ");
                let err_long = decode_babl_f_signal_log_str(&too_long);
                prop_assert!(err_long.is_err());

                let err_dup = decode_babl_f_signal_log_str(&format!("{line_babl}\n{line_babl}\n"));
                prop_assert!(err_dup.is_err());
                if let Err(err) = err_dup {
                    prop_assert!(err.to_string().contains("line 2"));
                }

                if let Ok(rec) = serde_json::from_str::<BablSignalLogRecord>(&line_babl) {
                    let tampered = serde_json::json!({
                        "format_version": 1,
                        "event_id": rec.event_id(),
                        "depth": bad_depth,
                        "event": rec.event(),
                    })
                    .to_string();
                    let err_depth =
                        decode_babl_f_signal_log_str(&format!("{line_watch}\n{tampered}\n"));
                    prop_assert!(err_depth.is_err());
                    if let Err(err) = err_depth {
                        prop_assert!(err.to_string().contains("line 2"));
                    }
                }

                let err_bad = decode_babl_f_signal_log_str(&format!("{line_watch}\n{{bad}}\n"));
                prop_assert!(err_bad.is_err());
                if let Err(err) = err_bad {
                    prop_assert!(err.to_string().contains("line 2"));
                }
            }
        }
    }
}

mod execute_babl_f_propose_with_fallback {
    use super::*;
    use symbiote_babl_runner::RunnerError;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn covers_dry_run_recording_lock_contention_torn_tail_and_errors(
            use_json in any::<bool>(),
            explicit_oid in any::<bool>(),
            case_id in 0u32..10_000,
        ) {
            let dir = std::env::temp_dir().join(format!(
                "symbiote-prop-babl-f-propose-{}-{case_id}",
                std::process::id()
            ));
            drop(fs::remove_dir_all(&dir));
            drop(fs::create_dir_all(&dir));
            let format = if use_json { OutputFormat::Json } else { OutputFormat::Text };
            let log_file = dir.join("signals.jsonl");
            let pref_file = dir.join("PREFERENCES.md");
            let empty_file = dir.join("empty.jsonl");
            let sync_file = dir.join("sync.jsonl");
            let ov_file = dir.join("ov13.jsonl");
            drop(fs::write(&log_file, LOG));
            drop(fs::write(&pref_file, "## L2\n- **Rule**\n  - `stratum`: L2\n"));
            drop(fs::write(&empty_file, ""));
            drop(fs::write(&sync_file, LOG));

            if let (
                Ok(repo_path),
                Ok(log_path),
                Ok(pref_path),
                Ok(empty_path),
                Ok(sync_path),
                Ok(absent_log),
                Ok(absent_pref),
            ) = (
                WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()),
                SignalLogPath::try_new(log_file.to_string_lossy().into_owned()),
                PreferencesPath::try_new(pref_file.to_string_lossy().into_owned()),
                SignalLogPath::try_new(empty_file.to_string_lossy().into_owned()),
                SignalLogPath::try_new(sync_file.to_string_lossy().into_owned()),
                SignalLogPath::try_new(dir.join("absent.jsonl").to_string_lossy().into_owned()),
                PreferencesPath::try_new(dir.join("absent.md").to_string_lossy().into_owned()),
            ) {
                let mut runner = FakeProcessRunner::new();
                let make_opts = |sig, pref, oid, mode| BablFProposeOptions {
                    repo_path: repo_path.clone(),
                    signal_log: sig,
                    preferences: pref,
                    commit_oid: oid,
                    record_mode: mode,
                    format,
                };
                let oid_opt = if explicit_oid { prop_oid() } else { None };

                prop_assert!(
                    execute_babl_f_propose_with_fallback(
                        &make_opts(None, None, None, BablFRecordMode::DryRun),
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    )
                    .is_err()
                );
                prop_assert!(
                    execute_babl_f_propose_with_fallback(
                        &make_opts(Some(absent_log.clone()), None, None, BablFRecordMode::DryRun),
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    )
                    .is_err()
                );
                prop_assert!(
                    execute_babl_f_propose_with_fallback(
                        &make_opts(
                            Some(log_path.clone()),
                            Some(absent_pref.clone()),
                            None,
                            BablFRecordMode::DryRun,
                        ),
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    )
                    .is_err()
                );
                prop_assert!(
                    execute_babl_f_propose_with_fallback(
                        &make_opts(Some(empty_path.clone()), None, None, BablFRecordMode::DryRun),
                        &mut runner,
                        None,
                    )
                    .is_err()
                );
                prop_assert!(
                    execute_babl_f_propose_with_fallback(
                        &make_opts(Some(absent_log), None, None, BablFRecordMode::AppendToLog),
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    )
                    .is_err()
                );

                let corrupt_file = dir.join("corrupt.jsonl");
                drop(fs::write(&corrupt_file, "{bad}\n"));
                if let Ok(corrupt_path) =
                    SignalLogPath::try_new(corrupt_file.to_string_lossy().into_owned())
                {
                    prop_assert!(
                        execute_babl_f_propose_with_fallback(
                            &make_opts(Some(corrupt_path), None, None, BablFRecordMode::AppendToLog),
                            &mut runner,
                            Some(FALLBACK_COMMIT_OID_HEX),
                        )
                        .is_err()
                    );
                }

                // Held lock: DryRun succeeds read-only; AppendToLog fails with SignalLogLocked.
                if let Ok(lf) = fs::OpenOptions::new().read(true).append(true).open(&log_file)
                    && let Ok(held) = symbiote_babl_runner::lock_exclusive_file(lf, "prop hold")
                {
                    let dry_ok = execute_babl_f_propose_with_fallback(
                        &make_opts(
                            Some(log_path.clone()),
                            Some(pref_path.clone()),
                            oid_opt.clone(),
                            BablFRecordMode::DryRun,
                        ),
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    );
                    prop_assert!(dry_ok.is_ok());
                    if let Ok(out) = dry_ok {
                        prop_assert!(out.recorded_event_ids.is_empty());
                    }
                    let rec_locked = matches!(
                        execute_babl_f_propose_with_fallback(
                            &make_opts(
                                Some(log_path.clone()),
                                None,
                                oid_opt.clone(),
                                BablFRecordMode::AppendToLog,
                            ),
                            &mut runner,
                            Some(FALLBACK_COMMIT_OID_HEX),
                        ),
                        Err(RunnerError::SignalLogLocked { .. })
                    );
                    prop_assert!(rec_locked);
                    drop(held);
                }

                prop_assert!(
                    execute_babl_f_propose_with_fallback(
                        &make_opts(
                            Some(log_path.clone()),
                            Some(absent_pref),
                            None,
                            BablFRecordMode::AppendToLog,
                        ),
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    )
                    .is_err()
                );
                prop_assert!(
                    execute_babl_f_propose_with_fallback(
                        &make_opts(Some(empty_path), None, None, BablFRecordMode::AppendToLog),
                        &mut runner,
                        None,
                    )
                    .is_err()
                );

                let mut with_torn = fs::read(&log_file).unwrap_or_default();
                with_torn.extend_from_slice(b"{\"torn\":true");
                drop(fs::write(&log_file, &with_torn));
                let tail_err = symbiote_runtime::sync_probe::with_sync(
                    std::rc::Rc::new(|_| Err(std::io::Error::other("prop tail sync fail"))),
                    || {
                        execute_babl_f_propose_with_fallback(
                            &make_opts(
                                Some(log_path.clone()),
                                Some(pref_path.clone()),
                                oid_opt.clone(),
                                BablFRecordMode::AppendToLog,
                            ),
                            &mut runner,
                            Some(FALLBACK_COMMIT_OID_HEX),
                        )
                    },
                );
                prop_assert!(tail_err.is_err());

                drop(fs::write(&log_file, &with_torn));
                let rec = execute_babl_f_propose_with_fallback(
                    &make_opts(
                        Some(log_path.clone()),
                        Some(pref_path.clone()),
                        oid_opt.clone(),
                        BablFRecordMode::AppendToLog,
                    ),
                    &mut runner,
                    Some(FALLBACK_COMMIT_OID_HEX),
                );
                prop_assert!(rec.is_ok());
                if let Ok(out) = rec {
                    prop_assert!(!out.recorded_event_ids.is_empty());
                }

                // No-op recording preserves any torn tail without writing.
                let mut noop_torn = fs::read(&log_file).unwrap_or_default();
                noop_torn.extend_from_slice(b"{\"noop\":true");
                drop(fs::write(&log_file, &noop_torn));
                let again = execute_babl_f_propose_with_fallback(
                    &make_opts(
                        Some(log_path),
                        Some(pref_path),
                        oid_opt,
                        BablFRecordMode::AppendToLog,
                    ),
                    &mut runner,
                    Some(FALLBACK_COMMIT_OID_HEX),
                );
                prop_assert!(again.is_ok());
                if let Ok(out) = again {
                    prop_assert!(out.recorded_event_ids.is_empty());
                }
                prop_assert_eq!(fs::read(&log_file).ok(), Some(noop_torn));

                let sync_err = symbiote_runtime::sync_probe::with_sync(
                    std::rc::Rc::new(|_| Err(std::io::Error::other("prop sync fail"))),
                    || {
                        execute_babl_f_propose_with_fallback(
                            &make_opts(Some(sync_path), None, None, BablFRecordMode::AppendToLog),
                            &mut runner,
                            Some(FALLBACK_COMMIT_OID_HEX),
                        )
                    },
                );
                prop_assert!(sync_err.is_err());

                if let (Ok(id13m), Some(o13)) = (
                    EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, i64::MAX as u64),
                    prop_obs(
                        SignalSource::SoftLimit,
                        WorkStratum::L2,
                        "max 13",
                        Some(PreventionLayer::Evaluation),
                    ),
                ) && let Some(line) = prop_jsonl_line(id13m, o13)
                    && fs::write(&ov_file, format!("{line}\n")).is_ok()
                    && let Ok(ov_path) =
                        SignalLogPath::try_new(ov_file.to_string_lossy().into_owned())
                {
                    prop_assert!(
                        execute_babl_f_propose_with_fallback(
                            &make_opts(Some(ov_path), None, None, BablFRecordMode::AppendToLog),
                            &mut runner,
                            Some(FALLBACK_COMMIT_OID_HEX),
                        )
                        .is_err()
                    );
                }
            }
            drop(fs::remove_dir_all(&dir));
        }

        #[test]
        fn records_distinct_candidates_and_reproposes_only_after_new_evidence(
            add_second_candidate in any::<bool>(),
            retest_after_reject in any::<bool>(),
        ) {
            let dir = fresh_prop_dir("symbiote-prop-bt-rec");
            let log_file = dir.join("babl.jsonl");
            if let (Some(oid), Ok(repo), Ok(log_path), Ok(r_a), Ok(r_b), Ok(krate), Ok(tag)) = (
                prop_oid(),
                WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()),
                SignalLogPath::try_new(log_file.to_string_lossy().into_owned()),
                RuleId::try_new("backtest:ast_grep_rule:pa-1111111111111111".to_owned()),
                RuleId::try_new("backtest:ast_grep_rule:pb-2222222222222222".to_owned()),
                CrateName::try_new("symbiote-babl".to_owned()),
                RequirementTag::parse("@BABL-22"),
            ) {
                let make_bt = |rule: &RuleId, sum_txt: &str| {
                    SignalEvent::try_new(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::StaticVerify,
                        stratum: WorkStratum::L2,
                        status: ClaimStatus::Observed,
                        commit_oid: oid.clone(),
                        affected_crates: AffectedCrates::try_new(vec![krate.clone()]).unwrap_or_default(),
                        linked_tags: LinkedTags::try_new(vec![tag.clone()]).unwrap_or_default(),
                        causal_parents: CausalParents::empty(),
                        body: SignalBody::Observation(ObservationPayload {
                            summary: SignalSummary::try_new(sum_txt.to_owned()).ok()?,
                            target_layer: Some(PreventionLayer::DeterministicTool),
                            witness: Some(symbiote_babl::ReproWitness::HistoricalBacktest {
                                fix_commit: oid.clone(),
                                pre_fix_caught: true,
                                post_fix_false_positives: 0,
                                detector_rule: rule.clone(),
                            }),
                        }),
                    })
                    .ok()
                };
                if let (Ok(id1), Some(ev1)) = (
                    EventId::try_new(15, 1),
                    make_bt(
                        &r_a,
                        "ToolCandidateBacktested: kind=ast_grep_rule verdict=clean_catch candidate_digest=1111111111111111",
                    ),
                ) && let Some(line1) = prop_jsonl_line(id1, ev1)
                    && fs::write(&log_file, format!("{line1}\n")).is_ok()
                {
                    let mut runner = FakeProcessRunner::new();
                    let opts = BablFProposeOptions {
                        repo_path: repo.clone(),
                        signal_log: Some(log_path.clone()),
                        preferences: None,
                        commit_oid: Some(oid.clone()),
                        record_mode: BablFRecordMode::AppendToLog,
                        format: OutputFormat::Json,
                    };
                    let first = execute_babl_f_propose_with_fallback(
                        &opts,
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    );
                    prop_assert!(first.is_ok());
                    let dup = execute_babl_f_propose_with_fallback(
                        &opts,
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    );
                    prop_assert!(dup.is_ok());
                    if let Ok(d) = dup {
                        prop_assert!(d.recorded_event_ids.is_empty());
                    }

                    if let Ok(raw) = fs::read_to_string(&log_file)
                        && let Ok((decoded, _)) = decode_babl_f_signal_log_str(&raw)
                        && let Some(prop_a_id) = decoded.accepted().iter().find_map(|acc| {
                            match acc.payload().body() {
                                SignalBody::Proposal(p) if p.rule_id() == &r_a => Some(acc.id()),
                                _ => None,
                            }
                        })
                        && let Ok(rat) = RationaleText::try_new("rejected".to_owned())
                    {
                        drop(execute_babl_f_decide(
                            &BablFDecideOptions {
                                repo_path: repo.clone(),
                                signal_log: Some(log_path.clone()),
                                target_event: prop_a_id,
                                verdict: HumanVerdict::Rejected,
                                rationale: rat.clone(),
                                preferences: None,
                                commit_oid: Some(oid.clone()),
                                supersedes_rule: None,
                                trade_off: None,
                                retirement_gate: None,
                                format: OutputFormat::Json,
                            },
                            &mut runner,
                        ));
                        drop(execute_babl_f_decide(
                            &BablFDecideOptions {
                                repo_path: repo,
                                signal_log: Some(log_path.clone()),
                                target_event: id1,
                                verdict: HumanVerdict::Contested,
                                rationale: rat,
                                preferences: None,
                                commit_oid: Some(oid.clone()),
                                supersedes_rule: None,
                                trade_off: None,
                                retirement_gate: None,
                                format: OutputFormat::Json,
                            },
                            &mut runner,
                        ));
                    }

                    let mut expected_new = 0usize;
                    if add_second_candidate
                        && let (Ok(id2), Some(ev2)) = (
                            EventId::try_new(15, 2),
                            make_bt(
                                &r_b,
                                "ToolCandidateBacktested: kind=ast_grep_rule verdict=clean_catch candidate_digest=2222222222222222",
                            ),
                        )
                        && let Some(line2) = prop_jsonl_line(id2, ev2)
                    {
                        drop(append_line_durably(&log_file, &line2));
                        expected_new += 1;
                    }
                    if retest_after_reject
                        && let (Ok(id3), Some(ev3)) = (
                            EventId::try_new(15, 3),
                            make_bt(
                                &r_a,
                                "ToolCandidateBacktested: kind=ast_grep_rule verdict=clean_catch candidate_digest=1111111111111111",
                            ),
                        )
                        && let Some(line3) = prop_jsonl_line(id3, ev3)
                    {
                        drop(append_line_durably(&log_file, &line3));
                        expected_new += 1;
                    }

                    let second = execute_babl_f_propose_with_fallback(
                        &opts,
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    );
                    prop_assert!(second.is_ok());
                    if let Ok(s) = second {
                        prop_assert_eq!(s.recorded_event_ids.len(), expected_new);
                    }
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod execute_babl_f_decide {
    use super::*;
    use symbiote_babl_runner::RunnerError;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(8))]

        #[test]
        fn covers_locked_read_validation_torn_tail_deferral_and_monotonic_ruling_ids(
            use_json in any::<bool>(),
            explicit_oid in any::<bool>(),
            case_id in 0u32..10_000,
        ) {
            let dir = std::env::temp_dir().join(format!(
                "symbiote-prop-babl-f-decide-{}-{case_id}",
                std::process::id()
            ));
            drop(fs::remove_dir_all(&dir));
            drop(fs::create_dir_all(&dir));
            let format = if use_json { OutputFormat::Json } else { OutputFormat::Text };
            let log_file = dir.join("signals.jsonl");
            let pref_file = dir.join("PREFERENCES.md");
            let ov_file = dir.join("ov14.jsonl");
            drop(fs::write(&log_file, LOG));
            drop(fs::write(
                &pref_file,
                concat!(
                    "## L2\n",
                    "- **New**\n  - `id`: `local:new`\n  - `stratum`: L2\n  - `layer`: `boundary_proof`\n",
                    "- **Old**\n  - `id`: `local:old`\n  - `stratum`: L2\n  - `layer`: `guidance`\n",
                ),
            ));

            if let (
                Ok(repo_path),
                Ok(log_path),
                Ok(pref_path),
                Ok(absent_log),
                Ok(absent_pref),
                Ok(t1),
                Ok(t2),
                Ok(t_missing),
                Ok(rat),
                Ok(r_new),
                Ok(r_old),
                Ok(why),
                Ok(ctx),
            ) = (
                WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()),
                SignalLogPath::try_new(log_file.to_string_lossy().into_owned()),
                PreferencesPath::try_new(pref_file.to_string_lossy().into_owned()),
                SignalLogPath::try_new(dir.join("absent.jsonl").to_string_lossy().into_owned()),
                PreferencesPath::try_new(dir.join("absent.md").to_string_lossy().into_owned()),
                EventId::try_new(7, 1),
                EventId::try_new(7, 2),
                EventId::try_new(99, 99),
                RationaleText::try_new("prop decide".to_owned()),
                RuleId::try_new("local:new".to_owned()),
                RuleId::try_new("local:old".to_owned()),
                RationaleText::try_new("why".to_owned()),
                RationaleText::try_new("ctx".to_owned()),
            ) {
                let mut runner = FakeProcessRunner::new();
                let make_opts = |sig, target, verdict, pref| BablFDecideOptions {
                    repo_path: repo_path.clone(),
                    signal_log: sig,
                    target_event: target,
                    verdict,
                    rationale: rat.clone(),
                    preferences: pref,
                    commit_oid: if explicit_oid { prop_oid() } else { None },
                    supersedes_rule: None,
                    trade_off: None,
                    retirement_gate: None,
                    format,
                };

                prop_assert!(
                    execute_babl_f_decide(
                        &make_opts(None, t1, HumanVerdict::Deferred, None),
                        &mut runner,
                    )
                    .is_err()
                );
                prop_assert!(
                    execute_babl_f_decide(
                        &make_opts(Some(absent_log), t1, HumanVerdict::Deferred, None),
                        &mut runner,
                    )
                    .is_err()
                );

                let corrupt_file = dir.join("corrupt.jsonl");
                drop(fs::write(&corrupt_file, "{bad}\n"));
                if let Ok(corrupt_path) =
                    SignalLogPath::try_new(corrupt_file.to_string_lossy().into_owned())
                {
                    prop_assert!(
                        execute_babl_f_decide(
                            &make_opts(Some(corrupt_path), t1, HumanVerdict::Deferred, None),
                            &mut runner,
                        )
                        .is_err()
                    );
                }

                // Contended lock fails closed with SignalLogLocked.
                if let Ok(lf) = fs::OpenOptions::new().read(true).append(true).open(&log_file)
                    && let Ok(held) = symbiote_babl_runner::lock_exclusive_file(lf, "prop hold")
                {
                    let is_locked = matches!(
                        execute_babl_f_decide(
                            &make_opts(Some(log_path.clone()), t1, HumanVerdict::Deferred, None),
                            &mut runner,
                        ),
                        Err(RunnerError::SignalLogLocked { .. })
                    );
                    prop_assert!(is_locked);
                    drop(held);
                }

                // Append torn tail and verify refused rulings never mutate disk.
                let mut torn = fs::read(&log_file).unwrap_or_default();
                torn.extend_from_slice(b"{\"torn\":true");
                drop(fs::write(&log_file, &torn));

                prop_assert!(
                    execute_babl_f_decide(
                        &make_opts(
                            Some(log_path.clone()),
                            t1,
                            HumanVerdict::Deferred,
                            Some(absent_pref),
                        ),
                        &mut runner,
                    )
                    .is_err()
                );
                prop_assert!(
                    execute_babl_f_decide(
                        &make_opts(Some(log_path.clone()), t_missing, HumanVerdict::Deferred, None),
                        &mut runner,
                    )
                    .is_err()
                );
                let mut bad_trade =
                    make_opts(Some(log_path.clone()), t1, HumanVerdict::Deferred, None);
                bad_trade.trade_off = Some(BablFTradeOffInput {
                    winning_rule: r_new.clone(),
                    yielding_rule: r_new.clone(),
                    why: why.clone(),
                    context: ctx.clone(),
                });
                prop_assert!(execute_babl_f_decide(&bad_trade, &mut runner).is_err());
                prop_assert!(
                    execute_babl_f_decide(
                        &make_opts(Some(log_path.clone()), t1, HumanVerdict::Accepted, None),
                        &mut runner,
                    )
                    .is_err()
                );
                prop_assert_eq!(fs::read(&log_file).ok(), Some(torn.clone()));

                let tail_err = symbiote_runtime::sync_probe::with_sync(
                    std::rc::Rc::new(|_| Err(std::io::Error::other("prop decide tail fail"))),
                    || {
                        execute_babl_f_decide(
                            &make_opts(Some(log_path.clone()), t1, HumanVerdict::Rejected, None),
                            &mut runner,
                        )
                    },
                );
                prop_assert!(tail_err.is_err());

                drop(fs::write(&log_file, &torn));
                let mut ok1 = make_opts(
                    Some(log_path.clone()),
                    t1,
                    HumanVerdict::Rejected,
                    Some(pref_path.clone()),
                );
                ok1.trade_off = Some(BablFTradeOffInput {
                    winning_rule: r_new,
                    yielding_rule: r_old,
                    why,
                    context: ctx,
                });
                let r1 = execute_babl_f_decide(&ok1, &mut runner);
                prop_assert!(r1.is_ok());
                if let Ok(out1) = r1 {
                    prop_assert_eq!(
                        Some(out1.event_id),
                        EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, 1).ok()
                    );
                }

                let sync_err = symbiote_runtime::sync_probe::with_sync(
                    std::rc::Rc::new(|_| Err(std::io::Error::other("prop decide sync fail"))),
                    || {
                        execute_babl_f_decide(
                            &make_opts(Some(log_path.clone()), t2, HumanVerdict::Deferred, None),
                            &mut runner,
                        )
                    },
                );
                prop_assert!(sync_err.is_err());

                let r2 = execute_babl_f_decide(
                    &make_opts(Some(log_path), t2, HumanVerdict::Deferred, Some(pref_path)),
                    &mut runner,
                );
                prop_assert!(r2.is_ok());
                if let Ok(out2) = r2 {
                    prop_assert_eq!(
                        Some(out2.event_id),
                        EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, 2).ok()
                    );
                }
                let decoded =
                    decode_babl_f_signal_log_str(&fs::read_to_string(&log_file).unwrap_or_default());
                prop_assert!(decoded.is_ok());

                if let (Ok(id14m), Some(o14)) = (
                    EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, i64::MAX as u64),
                    prop_obs(
                        SignalSource::SoftLimit,
                        WorkStratum::L2,
                        "max 14",
                        Some(PreventionLayer::Evaluation),
                    ),
                ) && let Some(line) = prop_jsonl_line(id14m, o14)
                    && fs::write(&ov_file, format!("{line}\n")).is_ok()
                    && let Ok(ov_path) =
                        SignalLogPath::try_new(ov_file.to_string_lossy().into_owned())
                {
                    prop_assert!(
                        execute_babl_f_decide(
                            &make_opts(Some(ov_path), id14m, HumanVerdict::Deferred, None),
                            &mut runner,
                        )
                        .is_err()
                    );
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}

mod execute_babl_f_with_ports_and_interrupt {
    use core::num::NonZeroU32;
    use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::collections::VecDeque;
    use std::fs;

    use proptest::prelude::*;
    use symbiote_adapter_cli::{
        ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ExitCode, ProcessError, ProcessExit,
        ProcessFailure, ProcessOutput, ProcessRunner,
    };
    use symbiote_babl::{
        AffectedCrates, BurndownMode, CandidateDetectorKind, CandidateSpec, CausalParents,
        ClaimStatus, FormatVersion, GitOid, HumanRulingPayload, HumanVerdict, LinkedTags,
        PreventionLayer, ProposalPayload, RationaleText, RuleId, SignalBody, SignalEvent,
        SignalEventParams, SignalLog, SignalSource, SignalSummary, WorkStratum,
    };
    use symbiote_babl_runner::babl_f::{
        BABLF_PROPOSAL_PRODUCER_ID, BablFCommand, BablFDecideOptions, BablFOutput,
        BablFProposeOptions, BablFRecordMode, BablFReportOptions,
        execute_babl_f_with_ports_and_interrupt,
    };
    use symbiote_babl_runner::backtest::{BablFBacktestOptions, DEFAULT_BACKTEST_TIMEOUT_SECS};
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::SignalLogPath;
    use symbiote_babl_runner::types::{OutputFormat, PlanPath};
    use symbiote_babl_runner::watch::{WatchRepoPath, WatchScratchDir};
    use symbiote_event_log::EventId;
    use symbiote_runtime::{ManualClock, ManualTempIdPort, encode_babl_signal_record};

    static PROP_INT_SEQ: AtomicU64 = AtomicU64::new(0);

    #[derive(Clone)]
    enum PropStep {
        Output(ProcessOutput),
        Error(ProcessError),
        Cancel,
        SetInterruptAndOutput(ProcessOutput),
        EnvOutput(ProcessOutput),
        EnvCancel,
    }

    struct PropInterruptRunner {
        steps: VecDeque<PropStep>,
        calls: usize,
        uncancellable: usize,
        interrupt_on_uncancellable: Option<(usize, std::sync::Arc<AtomicBool>)>,
        fail_on_uncancellable: Option<usize>,
    }

    impl PropInterruptRunner {
        fn new(steps: Vec<PropStep>) -> Self {
            Self {
                steps: steps.into(),
                calls: 0,
                uncancellable: 0,
                interrupt_on_uncancellable: None,
                fail_on_uncancellable: None,
            }
        }
    }

    impl ProcessRunner for PropInterruptRunner {
        fn run(&mut self, _spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.calls += 1;
            self.uncancellable += 1;
            if let Some((target, ref flag)) = self.interrupt_on_uncancellable
                && self.uncancellable == target
            {
                flag.store(true, Ordering::Release);
            }
            if self.fail_on_uncancellable == Some(self.uncancellable) {
                return Ok(ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::from(128)),
                    "",
                    "branch exists",
                ));
            }
            Ok(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))
        }

        fn run_with_timeout(
            &mut self,
            spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
        ) -> Result<ProcessOutput, ProcessError> {
            self.run(spec)
        }

        fn run_cancellable_with_timeout(
            &mut self,
            _spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            self.calls += 1;
            match self.steps.pop_front() {
                Some(PropStep::Output(out)) => Ok(Some(out)),
                Some(PropStep::Error(err)) => Err(err),
                Some(PropStep::Cancel) => {
                    cancelled.store(true, Ordering::Release);
                    Ok(None)
                }
                Some(PropStep::SetInterruptAndOutput(out)) => {
                    cancelled.store(true, Ordering::Release);
                    Ok(Some(out))
                }
                _ => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))),
            }
        }

        fn run_with_env_policy(
            &mut self,
            _spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            self.calls += 1;
            match self.steps.pop_front() {
                Some(PropStep::EnvOutput(out)) => Ok(Some(out)),
                Some(PropStep::EnvCancel) => {
                    if let Some(flag) = cancelled {
                        flag.store(true, Ordering::Release);
                    }
                    Ok(None)
                }
                Some(PropStep::SetInterruptAndOutput(out)) => {
                    if let Some(flag) = cancelled {
                        flag.store(true, Ordering::Release);
                    }
                    Ok(Some(out))
                }
                _ => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))),
            }
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(48))]

        #[test]
        fn dispatches_and_interrupts_every_babl_f_subcommand(case_kind in 0u8..=17) {
            let seq = PROP_INT_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir()
                .join(format!("symbiote-prop-babl-int-{}-{seq}", std::process::id()));
            drop(fs::remove_dir_all(&dir));
            if fs::create_dir_all(&dir).is_ok()
                && let (Ok(fix_oid), Ok(repo), Ok(scratch), Ok(candidate), Ok(rationale), Ok(rid)) = (
                    GitOid::try_new("0123456789abcdef0123456789abcdef01234567"),
                    WatchRepoPath::try_new(dir.to_string_lossy().into_owned()),
                    WatchScratchDir::try_new(dir.join("scratch").to_string_lossy().into_owned()),
                    CandidateSpec::try_new("clippy::unwrap_used".to_owned()),
                    RationaleText::try_new("prop interrupt check".to_owned()),
                    RuleId::try_new("prop-clippy-unwrap".to_owned()),
                )
            {
                let clock = ManualClock::new();
                let temp_id = ManualTempIdPort::new(&dir, NonZeroU32::MIN);
                let log_file = dir.join("signals.jsonl");
                let ok_out = |s: &str| ProcessOutput::new(ProcessExit::SUCCESS, s, "");
                let parent_oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
                let clippy_hit = ProcessOutput::new(
                    ProcessExit::Exited(ExitCode::from(101)),
                    r#"{"reason":"compiler-message","message":{"level":"error","message":"used unwrap","code":{"code":"clippy::unwrap_used"},"rendered":"src/lib.rs:1: error: clippy::unwrap_used\n"}}"#,
                    "",
                );

                if let (Ok(id1), Ok(id2), Ok(summary)) = (
                    EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, 1),
                    EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, 2),
                    SignalSummary::try_new("ban unwrap".to_owned()),
                ) && let Ok(payload) = ProposalPayload::try_new(
                    rid.clone(),
                    PreventionLayer::DeterministicTool,
                    None,
                    summary,
                    rationale.clone(),
                    None,
                ) && let Ok(prop_ev) = SignalEvent::try_new(SignalEventParams {
                    format_version: FormatVersion::V1,
                    source: SignalSource::StaticVerify,
                    stratum: WorkStratum::L1,
                    status: ClaimStatus::Proposed,
                    commit_oid: fix_oid.clone(),
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    causal_parents: CausalParents::empty(),
                    body: SignalBody::Proposal(payload),
                }) && let Ok(parents) = CausalParents::try_new(vec![id1])
                    && let Ok(ruling_ev) = SignalEvent::try_new(SignalEventParams {
                        format_version: FormatVersion::V1,
                        source: SignalSource::HumanRuling,
                        stratum: WorkStratum::L1,
                        status: ClaimStatus::Accepted,
                        commit_oid: fix_oid.clone(),
                        affected_crates: AffectedCrates::empty(),
                        linked_tags: LinkedTags::empty(),
                        causal_parents: parents,
                        body: SignalBody::HumanRuling(HumanRulingPayload {
                            target_event: id1,
                            verdict: HumanVerdict::Accepted,
                            rationale: rationale.clone(),
                            trade_off: None,
                            rule_transitions: None,
                        }),
                    })
                {
                    let mut log = SignalLog::with_defaults();
                    if let Ok(a1) = log.admit(id1, prop_ev)
                        && let Ok(a2) = log.admit(id2, ruling_ev)
                        && fs::write(
                            &log_file,
                            format!(
                                "{}\n{}\n",
                                encode_babl_signal_record(&a1),
                                encode_babl_signal_record(&a2),
                            ),
                        )
                        .is_ok()
                        && let (Ok(log_path), Ok(plan_path)) = (
                            SignalLogPath::try_new(log_file.to_string_lossy().into_owned()),
                            PlanPath::try_new(dir.join("plan.yaml").to_string_lossy().into_owned()),
                        )
                    {
                        let bt_prefix = || {
                            vec![
                                PropStep::Output(ok_out(parent_oid)),
                                PropStep::Output(ok_out("")),
                                PropStep::EnvOutput(clippy_hit.clone()),
                                PropStep::Output(ok_out("")),
                                PropStep::EnvOutput(ok_out("")),
                            ]
                        };
                        match case_kind {
                            0 => {
                                let flag = AtomicBool::new(true);
                                let cmds = [
                                    BablFCommand::Report(BablFReportOptions {
                                        signal_log: Some(log_path.clone()),
                                        repo_path: repo.clone(),
                                        preferences: None,
                                        format: OutputFormat::Json,
                                    }),
                                    BablFCommand::Propose(BablFProposeOptions {
                                        signal_log: Some(log_path.clone()),
                                        repo_path: repo.clone(),
                                        preferences: None,
                                        record_mode: BablFRecordMode::AppendToLog,
                                        commit_oid: Some(fix_oid.clone()),
                                        format: OutputFormat::Json,
                                    }),
                                    BablFCommand::Decide(Box::new(BablFDecideOptions {
                                        signal_log: Some(log_path.clone()),
                                        repo_path: repo.clone(),
                                        preferences: None,
                                        target_event: id1,
                                        verdict: HumanVerdict::Deferred,
                                        rationale,
                                        commit_oid: Some(fix_oid.clone()),
                                        trade_off: None,
                                        supersedes_rule: None,
                                        retirement_gate: None,
                                        format: OutputFormat::Json,
                                    })),
                                    BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                                        fix_commit: fix_oid,
                                        detector_kind: CandidateDetectorKind::ClippyConfig,
                                        candidate,
                                        repo_path: repo,
                                        signal_log: Some(log_path),
                                        scratch_dir: Some(scratch),
                                        rule_id: Some(rid),
                                        stratum: WorkStratum::L1,
                                        affected_crates: AffectedCrates::empty(),
                                        linked_tags: LinkedTags::empty(),
                                        timeout_secs: CliTimeoutSecs::const_new::<
                                            DEFAULT_BACKTEST_TIMEOUT_SECS,
                                        >(),
                                        burndown_mode: BurndownMode::Disabled,
                                        autofix_tool: None,
                                        plan_file: None,
                                        draft_branch: None,
                                        format: OutputFormat::Json,
                                    })),
                                ];
                                for cmd in &cmds {
                                    let mut r = PropInterruptRunner::new(Vec::new());
                                    prop_assert_eq!(
                                        execute_babl_f_with_ports_and_interrupt(
                                            cmd, &mut r, &clock, &temp_id, &flag,
                                        ),
                                        Err(RunnerError::Interrupted)
                                    );
                                }
                            }
                            1 => {
                                let flag = AtomicBool::new(false);
                                let mut r = PropInterruptRunner::new(Vec::new());
                                let cmd = BablFCommand::Report(BablFReportOptions {
                                    signal_log: Some(log_path),
                                    repo_path: repo,
                                    preferences: None,
                                    format: OutputFormat::Json,
                                });
                                prop_assert!(matches!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Ok(BablFOutput::Report(_))
                                ));
                            }
                            2 => {
                                let flag = AtomicBool::new(false);
                                let mut r = PropInterruptRunner::new(vec![PropStep::Cancel]);
                                let cmd = BablFCommand::Report(BablFReportOptions {
                                    signal_log: None,
                                    repo_path: repo,
                                    preferences: None,
                                    format: OutputFormat::Json,
                                });
                                prop_assert_eq!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Err(RunnerError::Interrupted)
                                );
                            }
                            3 => {
                                let flag = AtomicBool::new(false);
                                let mut r = PropInterruptRunner::new(vec![PropStep::Error(
                                    ProcessError::IoFailed("prop git io".to_owned()),
                                )]);
                                let cmd = BablFCommand::Report(BablFReportOptions {
                                    signal_log: None,
                                    repo_path: repo,
                                    preferences: None,
                                    format: OutputFormat::Json,
                                });
                                let res = execute_babl_f_with_ports_and_interrupt(
                                    &cmd, &mut r, &clock, &temp_id, &flag,
                                );
                                let is_io = matches!(res, Err(RunnerError::Io { .. }));
                                prop_assert!(is_io);
                            }
                            4 => {
                                let flag = AtomicBool::new(false);
                                let mut r = PropInterruptRunner::new(Vec::new());
                                let cmd = BablFCommand::Propose(BablFProposeOptions {
                                    signal_log: Some(log_path),
                                    repo_path: repo,
                                    preferences: None,
                                    record_mode: BablFRecordMode::AppendToLog,
                                    commit_oid: Some(fix_oid),
                                    format: OutputFormat::Json,
                                });
                                prop_assert!(matches!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Ok(BablFOutput::Propose(_))
                                ));
                            }
                            5 => {
                                let flag = AtomicBool::new(false);
                                let mut r = PropInterruptRunner::new(vec![
                                    PropStep::SetInterruptAndOutput(ok_out(".git\n")),
                                ]);
                                let cmd = BablFCommand::Propose(BablFProposeOptions {
                                    signal_log: None,
                                    repo_path: repo,
                                    preferences: None,
                                    record_mode: BablFRecordMode::AppendToLog,
                                    commit_oid: Some(fix_oid),
                                    format: OutputFormat::Json,
                                });
                                prop_assert_eq!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Err(RunnerError::Interrupted)
                                );
                            }
                            6 => {
                                let flag = AtomicBool::new(false);
                                let mut r = PropInterruptRunner::new(vec![
                                    PropStep::SetInterruptAndOutput(ok_out(".git\n")),
                                ]);
                                let cmd = BablFCommand::Decide(Box::new(BablFDecideOptions {
                                    signal_log: None,
                                    repo_path: repo,
                                    preferences: None,
                                    target_event: id1,
                                    verdict: HumanVerdict::Deferred,
                                    rationale,
                                    commit_oid: Some(fix_oid),
                                    trade_off: None,
                                    supersedes_rule: None,
                                    retirement_gate: None,
                                    format: OutputFormat::Json,
                                }));
                                prop_assert_eq!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Err(RunnerError::Interrupted)
                                );
                            }
                            7 => {
                                let flag = AtomicBool::new(false);
                                let mut r = PropInterruptRunner::new(Vec::new());
                                let cmd = BablFCommand::Decide(Box::new(BablFDecideOptions {
                                    signal_log: Some(log_path),
                                    repo_path: repo,
                                    preferences: None,
                                    target_event: id1,
                                    verdict: HumanVerdict::Rejected,
                                    rationale,
                                    commit_oid: Some(fix_oid),
                                    trade_off: None,
                                    supersedes_rule: None,
                                    retirement_gate: None,
                                    format: OutputFormat::Json,
                                }));
                                let res = execute_babl_f_with_ports_and_interrupt(
                                    &cmd, &mut r, &clock, &temp_id, &flag,
                                );
                                let is_invalid =
                                    matches!(res, Err(RunnerError::InvalidConfig { .. }));
                                prop_assert!(is_invalid);
                            }
                            8 => {
                                let flag = AtomicBool::new(false);
                                let mut r = PropInterruptRunner::new(vec![
                                    PropStep::Output(ok_out(parent_oid)),
                                    PropStep::Output(ok_out("")),
                                    PropStep::EnvCancel,
                                ]);
                                let cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                                    fix_commit: fix_oid,
                                    detector_kind: CandidateDetectorKind::ClippyConfig,
                                    candidate,
                                    repo_path: repo,
                                    signal_log: Some(log_path),
                                    scratch_dir: Some(scratch),
                                    rule_id: Some(rid),
                                    stratum: WorkStratum::L1,
                                    affected_crates: AffectedCrates::empty(),
                                    linked_tags: LinkedTags::empty(),
                                    timeout_secs: CliTimeoutSecs::const_new::<
                                        DEFAULT_BACKTEST_TIMEOUT_SECS,
                                    >(),
                                    burndown_mode: BurndownMode::Disabled,
                                    autofix_tool: None,
                                    plan_file: None,
                                    draft_branch: None,
                                    format: OutputFormat::Json,
                                }));
                                prop_assert_eq!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Err(RunnerError::Interrupted)
                                );
                                prop_assert_eq!(r.uncancellable, 2);
                            }
                            9 => {
                                let flag = AtomicBool::new(false);
                                let mut steps = bt_prefix();
                                steps.push(PropStep::Cancel);
                                let mut r = PropInterruptRunner::new(steps);
                                let cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                                    fix_commit: fix_oid,
                                    detector_kind: CandidateDetectorKind::ClippyConfig,
                                    candidate,
                                    repo_path: repo,
                                    signal_log: Some(log_path),
                                    scratch_dir: Some(scratch),
                                    rule_id: Some(rid),
                                    stratum: WorkStratum::L1,
                                    affected_crates: AffectedCrates::empty(),
                                    linked_tags: LinkedTags::empty(),
                                    timeout_secs: CliTimeoutSecs::const_new::<
                                        DEFAULT_BACKTEST_TIMEOUT_SECS,
                                    >(),
                                    burndown_mode: BurndownMode::QueuePlanTask,
                                    autofix_tool: None,
                                    plan_file: Some(plan_path),
                                    draft_branch: None,
                                    format: OutputFormat::Json,
                                }));
                                prop_assert_eq!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Err(RunnerError::Interrupted)
                                );
                            }
                            10 => {
                                let flag = AtomicBool::new(false);
                                let mut steps = bt_prefix();
                                let dup_task_id =
                                    symbiote_babl_runner::derive_burndown_task_id(&rid);
                                steps.push(PropStep::Output(ProcessOutput::new(
                                    ProcessExit::Exited(ExitCode::from(1)),
                                    "",
                                    format!("Error: task already exists: {dup_task_id}"),
                                )));
                                steps.push(PropStep::Cancel);
                                let mut r = PropInterruptRunner::new(steps);
                                let cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                                    fix_commit: fix_oid,
                                    detector_kind: CandidateDetectorKind::ClippyConfig,
                                    candidate,
                                    repo_path: repo,
                                    signal_log: Some(log_path),
                                    scratch_dir: Some(scratch),
                                    rule_id: Some(rid),
                                    stratum: WorkStratum::L1,
                                    affected_crates: AffectedCrates::empty(),
                                    linked_tags: LinkedTags::empty(),
                                    timeout_secs: CliTimeoutSecs::const_new::<
                                        DEFAULT_BACKTEST_TIMEOUT_SECS,
                                    >(),
                                    burndown_mode: BurndownMode::QueuePlanTask,
                                    autofix_tool: None,
                                    plan_file: Some(plan_path),
                                    draft_branch: None,
                                    format: OutputFormat::Json,
                                }));
                                prop_assert_eq!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Err(RunnerError::Interrupted)
                                );
                            }
                            11 => {
                                let flag = AtomicBool::new(false);
                                let mut steps = bt_prefix();
                                steps.push(PropStep::Error(ProcessError::IoFailed(
                                    "dag-chart io".to_owned(),
                                )));
                                let mut r = PropInterruptRunner::new(steps);
                                let cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                                    fix_commit: fix_oid,
                                    detector_kind: CandidateDetectorKind::ClippyConfig,
                                    candidate,
                                    repo_path: repo,
                                    signal_log: Some(log_path),
                                    scratch_dir: Some(scratch),
                                    rule_id: Some(rid),
                                    stratum: WorkStratum::L1,
                                    affected_crates: AffectedCrates::empty(),
                                    linked_tags: LinkedTags::empty(),
                                    timeout_secs: CliTimeoutSecs::const_new::<
                                        DEFAULT_BACKTEST_TIMEOUT_SECS,
                                    >(),
                                    burndown_mode: BurndownMode::QueuePlanTask,
                                    autofix_tool: None,
                                    plan_file: Some(plan_path),
                                    draft_branch: None,
                                    format: OutputFormat::Json,
                                }));
                                let res = execute_babl_f_with_ports_and_interrupt(
                                    &cmd, &mut r, &clock, &temp_id, &flag,
                                );
                                let is_io = matches!(res, Err(RunnerError::Io { .. }));
                                prop_assert!(is_io);
                            }
                            12 => {
                                let flag = AtomicBool::new(false);
                                let mut r = PropInterruptRunner::new(bt_prefix());
                                let cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                                    fix_commit: fix_oid,
                                    detector_kind: CandidateDetectorKind::ClippyConfig,
                                    candidate,
                                    repo_path: repo,
                                    signal_log: Some(log_path),
                                    scratch_dir: Some(scratch),
                                    rule_id: Some(rid),
                                    stratum: WorkStratum::L1,
                                    affected_crates: AffectedCrates::empty(),
                                    linked_tags: LinkedTags::empty(),
                                    timeout_secs: CliTimeoutSecs::const_new::<
                                        DEFAULT_BACKTEST_TIMEOUT_SECS,
                                    >(),
                                    burndown_mode: BurndownMode::Disabled,
                                    autofix_tool: None,
                                    plan_file: None,
                                    draft_branch: None,
                                    format: OutputFormat::Json,
                                }));
                                prop_assert!(matches!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Ok(BablFOutput::Backtest(_))
                                ));
                            }
                            13 => {
                                let flag = AtomicBool::new(false);
                                let mut r = PropInterruptRunner::new(vec![
                                    PropStep::SetInterruptAndOutput(ProcessOutput::new(
                                        ProcessExit::Exited(ExitCode::from(1)),
                                        "",
                                        "failed",
                                    )),
                                ]);
                                let cmd = BablFCommand::Report(BablFReportOptions {
                                    signal_log: None,
                                    repo_path: repo,
                                    preferences: None,
                                    format: OutputFormat::Json,
                                });
                                prop_assert_eq!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Err(RunnerError::Interrupted)
                                );
                            }
                            14 => {
                                if let Ok(draft_name) =
                                    symbiote_babl_runner::DraftBranchName::try_new(
                                        "dkubb/refactor/prop-unwrap".to_owned(),
                                    )
                                {
                                    let flag = AtomicBool::new(false);
                                    let mut steps = bt_prefix();
                                    steps.push(PropStep::Output(ProcessOutput::new(
                                        ProcessExit::Exited(ExitCode::from(1)),
                                        "",
                                        "",
                                    )));
                                    steps.push(PropStep::Output(ok_out("")));
                                    steps.push(PropStep::EnvOutput(ok_out("")));
                                    steps.push(PropStep::Output(ok_out(" M src/lib.rs\0")));
                                    steps.push(PropStep::Output(ok_out("")));
                                    steps.push(PropStep::SetInterruptAndOutput(ok_out("")));
                                    let mut r = PropInterruptRunner::new(steps);
                                    let cmd =
                                        BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                                            fix_commit: fix_oid,
                                            detector_kind: CandidateDetectorKind::ClippyConfig,
                                            candidate,
                                            repo_path: repo,
                                            signal_log: Some(log_path),
                                            scratch_dir: Some(scratch),
                                            rule_id: Some(rid),
                                            stratum: WorkStratum::L1,
                                            affected_crates: AffectedCrates::empty(),
                                            linked_tags: LinkedTags::empty(),
                                            timeout_secs: CliTimeoutSecs::const_new::<
                                                DEFAULT_BACKTEST_TIMEOUT_SECS,
                                            >(),
                                            burndown_mode: BurndownMode::DraftBranch,
                                            autofix_tool: None,
                                            plan_file: None,
                                            draft_branch: Some(draft_name),
                                            format: OutputFormat::Json,
                                        }));
                                    prop_assert_eq!(
                                        execute_babl_f_with_ports_and_interrupt(
                                            &cmd, &mut r, &clock, &temp_id, &flag,
                                        ),
                                        Err(RunnerError::Interrupted)
                                    );
                                }
                            }
                            15 => {
                                let flag = std::sync::Arc::new(AtomicBool::new(false));
                                let mut r = PropInterruptRunner::new(bt_prefix());
                                r.interrupt_on_uncancellable =
                                    Some((4, std::sync::Arc::clone(&flag)));
                                let cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                                    fix_commit: fix_oid,
                                    detector_kind: CandidateDetectorKind::ClippyConfig,
                                    candidate,
                                    repo_path: repo,
                                    signal_log: Some(log_path),
                                    scratch_dir: Some(scratch),
                                    rule_id: Some(rid),
                                    stratum: WorkStratum::L1,
                                    affected_crates: AffectedCrates::empty(),
                                    linked_tags: LinkedTags::empty(),
                                    timeout_secs: CliTimeoutSecs::const_new::<
                                        DEFAULT_BACKTEST_TIMEOUT_SECS,
                                    >(),
                                    burndown_mode: BurndownMode::Disabled,
                                    autofix_tool: None,
                                    plan_file: None,
                                    draft_branch: None,
                                    format: OutputFormat::Json,
                                }));
                                prop_assert_eq!(
                                    execute_babl_f_with_ports_and_interrupt(
                                        &cmd, &mut r, &clock, &temp_id, &flag,
                                    ),
                                    Err(RunnerError::Interrupted)
                                );
                            }
                            16 => {
                                let batch_log = dir.join("batch.jsonl");
                                let mut blog = SignalLog::with_defaults();
                                let mut raw = String::new();
                                let mut built = true;
                                for (seq, (src, sum)) in [
                                    (1u64, (SignalSource::StaticVerify, "prop alpha")),
                                    (2u64, (SignalSource::StaticVerify, "prop alpha")),
                                    (3u64, (SignalSource::DstSweep, "prop beta")),
                                    (4u64, (SignalSource::DstSweep, "prop beta")),
                                ] {
                                    if let (Ok(id), Ok(summary)) = (
                                        EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, seq),
                                        SignalSummary::try_new(sum.to_owned()),
                                    ) && let Ok(ev) = SignalEvent::try_new(SignalEventParams {
                                        format_version: FormatVersion::V1,
                                        source: src,
                                        stratum: WorkStratum::L1,
                                        status: ClaimStatus::Observed,
                                        commit_oid: fix_oid.clone(),
                                        affected_crates: AffectedCrates::empty(),
                                        linked_tags: LinkedTags::empty(),
                                        causal_parents: CausalParents::empty(),
                                        body: SignalBody::Observation(
                                            symbiote_babl::ObservationPayload {
                                                summary,
                                                target_layer: Some(
                                                    PreventionLayer::DeterministicTool,
                                                ),
                                                witness: None,
                                            },
                                        ),
                                    }) && let Ok(acc) = blog.admit(id, ev)
                                    {
                                        raw.push_str(&encode_babl_signal_record(&acc));
                                        raw.push('\n');
                                    } else {
                                        built = false;
                                    }
                                }
                                let torn_raw = format!("{raw}{{\"torn_prop\":true");
                                if built
                                    && fs::write(&batch_log, &torn_raw).is_ok()
                                    && let Ok(batch_path) = SignalLogPath::try_new(
                                        batch_log.to_string_lossy().into_owned(),
                                    )
                                {
                                    let flag = std::sync::Arc::new(AtomicBool::new(false));
                                    let hook = std::sync::Arc::clone(&flag);
                                    let mut r = PropInterruptRunner::new(Vec::new());
                                    let cmd = BablFCommand::Propose(BablFProposeOptions {
                                        signal_log: Some(batch_path),
                                        repo_path: repo,
                                        preferences: None,
                                        record_mode: BablFRecordMode::AppendToLog,
                                        commit_oid: Some(fix_oid),
                                        format: OutputFormat::Json,
                                    });
                                    let res = symbiote_runtime::sync_probe::with_sync(
                                        std::rc::Rc::new(move |_| {
                                            hook.store(true, Ordering::Release);
                                            Ok(())
                                        }),
                                        || {
                                            execute_babl_f_with_ports_and_interrupt(
                                                &cmd, &mut r, &clock, &temp_id, &flag,
                                            )
                                        },
                                    );
                                    prop_assert_eq!(res, Err(RunnerError::Interrupted));
                                    let after = fs::read_to_string(&batch_log).ok();
                                    prop_assert_eq!(after.as_deref(), Some(raw.as_str()));

                                    let ok_flag = std::sync::Arc::new(AtomicBool::new(false));
                                    let ok_hook = std::sync::Arc::clone(&ok_flag);
                                    let mut r_ok = PropInterruptRunner::new(Vec::new());
                                    let ok_res = symbiote_runtime::sync_probe::with_sync(
                                        std::rc::Rc::new(move |_| {
                                            ok_hook.store(true, Ordering::Release);
                                            Ok(())
                                        }),
                                        || {
                                            execute_babl_f_with_ports_and_interrupt(
                                                &cmd, &mut r_ok, &clock, &temp_id, &ok_flag,
                                            )
                                        },
                                    );
                                    prop_assert!(ok_res.is_ok());
                                }
                            }
                            _ => {
                                if let Ok(draft_name) =
                                    symbiote_babl_runner::DraftBranchName::try_new(
                                        "dkubb/refactor/prop-unwrap-cleanup".to_owned(),
                                    )
                                {
                                    let flag = std::sync::Arc::new(AtomicBool::new(false));
                                    let mut steps = bt_prefix();
                                    steps.push(PropStep::Output(ProcessOutput::new(
                                        ProcessExit::Exited(ExitCode::from(1)),
                                        "",
                                        "",
                                    )));
                                    steps.push(PropStep::Output(ok_out("")));
                                    steps.push(PropStep::EnvOutput(ok_out("")));
                                    steps.push(PropStep::Output(ok_out(" M src/lib.rs\0")));
                                    steps.push(PropStep::Output(ok_out("")));
                                    steps.push(PropStep::Output(ok_out("")));
                                    steps.push(PropStep::Output(ok_out(
                                        "cccccccccccccccccccccccccccccccccccccccc\n",
                                    )));
                                    let mut r = PropInterruptRunner::new(steps.clone());
                                    r.interrupt_on_uncancellable =
                                        Some((5, std::sync::Arc::clone(&flag)));
                                    let cmd =
                                        BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                                            fix_commit: fix_oid,
                                            detector_kind: CandidateDetectorKind::ClippyConfig,
                                            candidate,
                                            repo_path: repo,
                                            signal_log: Some(log_path),
                                            scratch_dir: Some(scratch),
                                            rule_id: Some(rid),
                                            stratum: WorkStratum::L1,
                                            affected_crates: AffectedCrates::empty(),
                                            linked_tags: LinkedTags::empty(),
                                            timeout_secs: CliTimeoutSecs::const_new::<
                                                DEFAULT_BACKTEST_TIMEOUT_SECS,
                                            >(),
                                            burndown_mode: BurndownMode::DraftBranch,
                                            autofix_tool: None,
                                            plan_file: None,
                                            draft_branch: Some(draft_name),
                                            format: OutputFormat::Json,
                                        }));
                                    prop_assert_eq!(
                                        execute_babl_f_with_ports_and_interrupt(
                                            &cmd, &mut r, &clock, &temp_id, &flag,
                                        ),
                                        Err(RunnerError::Interrupted)
                                    );
                                    let race_flag = std::sync::Arc::new(AtomicBool::new(false));
                                    let mut r_race = PropInterruptRunner::new(steps);
                                    r_race.interrupt_on_uncancellable =
                                        Some((5, std::sync::Arc::clone(&race_flag)));
                                    r_race.fail_on_uncancellable = Some(5);
                                    prop_assert_eq!(
                                        execute_babl_f_with_ports_and_interrupt(
                                            &cmd, &mut r_race, &clock, &temp_id, &race_flag,
                                        ),
                                        Err(RunnerError::Interrupted)
                                    );
                                }
                            }
                        }
                    }
                }
            }
            drop(fs::remove_dir_all(&dir));
        }
    }
}
