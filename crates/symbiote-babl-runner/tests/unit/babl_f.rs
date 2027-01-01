use core::num::NonZeroU32;
use core::str::FromStr as _;
use std::fs;
use std::sync::atomic::{AtomicU64, Ordering};

use symbiote_adapter_cli::{CliTimeoutSecs, FakeProcessRunner, ProcessExit, ProcessOutput};
use symbiote_babl::{
    AffectedCrates, BurndownMode, CandidateDetectorKind, CandidateSpec, CausalParents, ClaimStatus,
    CrateName, FormatVersion, GitOid, HumanVerdict, LinkedTags, MutationExitCheck,
    ObservationPayload, PreferenceStatus, PreferenceTension, PreventionLayer, RationaleText,
    ReproWitness, RequirementTag, RetirementGateStatus, RuleId, SignalBody, SignalEvent,
    SignalEventParams, SignalLog, SignalSource, SignalSummary, WorkStratum, plan_promotions,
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

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn fresh_temp_dir(prefix: &str) -> std::path::PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
    drop(fs::remove_dir_all(&dir));
    drop(fs::create_dir_all(&dir));
    dir
}

fn sample_oid() -> Option<GitOid> {
    GitOid::try_new("0123456789abcdef0123456789abcdef01234567").ok()
}

fn sample_observation(
    source: SignalSource,
    stratum: WorkStratum,
    summary_raw: &str,
    target_layer: Option<PreventionLayer>,
    witness: Option<ReproWitness>,
) -> Option<SignalEvent> {
    let krate = CrateName::try_new("symbiote-babl".to_owned()).ok()?;
    let tag = RequirementTag::parse("@BABL-13").ok()?;
    SignalEvent::try_new(SignalEventParams {
        format_version: FormatVersion::V1,
        source,
        stratum,
        status: ClaimStatus::Observed,
        commit_oid: sample_oid()?,
        affected_crates: AffectedCrates::try_new(vec![krate]).ok()?,
        linked_tags: LinkedTags::try_new(vec![tag]).ok()?,
        causal_parents: CausalParents::empty(),
        body: SignalBody::Observation(ObservationPayload {
            summary: SignalSummary::try_new(summary_raw.to_owned()).ok()?,
            target_layer,
            witness,
        }),
    })
    .ok()
}

fn sample_jsonl_line(id: EventId, ev: SignalEvent) -> Option<String> {
    let mut log = SignalLog::with_defaults();
    let accepted = log.admit(id, ev).ok()?;
    Some(encode_babl_signal_record(&accepted))
}

mod closed_sets {
    use super::*;

    #[test]
    fn round_trips_babl_f_subcommand_and_record_mode() {
        assert_eq!(
            BablFSubcommand::members(),
            &[
                BablFSubcommand::Report,
                BablFSubcommand::Propose,
                BablFSubcommand::Decide,
                BablFSubcommand::Backtest,
            ]
        );
        for (idx, &sub) in BablFSubcommand::members().iter().enumerate() {
            assert_eq!(sub.index(), idx);
            assert_eq!(*sub.refined_index().as_inner(), idx);
            assert_eq!(BablFSubcommand::verus_from_index(idx), Some(sub));
            assert_eq!(BablFSubcommand::verus_parse_bytes(sub.as_str().as_bytes()), Some(sub));
            assert_eq!(BablFSubcommand::parse(sub.as_str()), Ok(sub));
            assert_eq!(BablFSubcommand::from_str(sub.as_str()), Ok(sub));
            assert_eq!(sub.to_string(), sub.as_str());
        }
        assert_eq!(BablFSubcommand::verus_from_index(4), None);
        assert_eq!(BablFSubcommand::verus_parse_bytes(b"unknown"), None);
        assert!(BablFSubcommand::parse("unknown").is_err());
        assert_eq!(BABLF_BACKTEST_PRODUCER_ID, 15);

        assert_eq!(BablFRecordMode::default(), BablFRecordMode::DryRun);
        assert!(!BablFRecordMode::DryRun.writes_to_log());
        assert!(BablFRecordMode::AppendToLog.writes_to_log());
        for (idx, &mode) in BablFRecordMode::members().iter().enumerate() {
            assert_eq!(mode.index(), idx);
            assert_eq!(BablFRecordMode::verus_from_index(idx), Some(mode));
            assert_eq!(BablFRecordMode::verus_parse_bytes(mode.as_str().as_bytes()), Some(mode));
            assert_eq!(BablFRecordMode::parse(mode.as_str()), Ok(mode));
            assert_eq!(BablFRecordMode::from_str(mode.as_str()), Ok(mode));
            assert_eq!(mode.to_string(), mode.as_str());
        }
        assert_eq!(BablFRecordMode::verus_from_index(2), None);
        assert_eq!(BablFRecordMode::verus_parse_bytes(b"nope"), None);
        assert!(BablFRecordMode::parse("nope").is_err());

        assert_eq!(BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, 12);
        assert_eq!(BABLF_PROPOSAL_PRODUCER_ID, 13);
        assert_eq!(BABLF_HUMAN_RULING_PRODUCER_ID, 14);
    }
}

mod cli_parsers {
    use super::*;

    #[test]
    fn parses_event_id_and_human_verdict_args_fail_closed() {
        assert_eq!(
            parse_event_id_arg(" 10:2 "),
            EventId::try_new(10, 2).map_err(|e| format!("{e:?}"))
        );
        assert!(parse_event_id_arg("10").is_err());
        assert!(parse_event_id_arg("abc:1").is_err());
        assert!(parse_event_id_arg("10:xyz").is_err());
        assert!(parse_event_id_arg("0:1").is_err());
        assert!(parse_event_id_arg("10:0").is_err());

        for (raw, expected) in [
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
        ] {
            assert_eq!(parse_human_verdict_arg(raw), Ok(expected));
        }
        assert!(parse_human_verdict_arg("unknown").is_err());
    }
}

mod parse_human_verdict_arg {
    use super::*;

    #[test]
    fn parses_all_six_verdict_forms_and_rejects_unknown() {
        for (raw, expected) in [
            ("accept", HumanVerdict::Accepted),
            ("accepted", HumanVerdict::Accepted),
            ("  accept  ", HumanVerdict::Accepted),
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
        ] {
            assert_eq!(parse_human_verdict_arg(raw), Ok(expected));
        }
        assert!(parse_human_verdict_arg("ACCEPT").is_err());
        assert!(parse_human_verdict_arg("unknown").is_err());
    }
}

mod preferences_parser {
    use super::*;

    #[test]
    fn parses_valid_markdown_sections_and_rejects_malformed_fields() {
        let md = concat!(
            "# Residual Preferences\n",
            "ignored preamble\n",
            "```markdown\n",
            "- **Fenced bullet ignored**\n",
            "```\n",
            "## L2 Engineering\n",
            "\n",
            "- **Type Safety Rule!**: keep bounds tight\n",
            "  - `stratum`: `L2`.\n",
            "  - `enforcement_owner`: `verin` domain types.\n",
            "  - extra prose note ignored cleanly\n",
            "- **Verus Proof Rule**\n",
            "  - `stratum`: L3\n",
            "  - `enforcement_owner`: Verus proofs\n",
            "* **Clippy Tool Rule**\n",
            "  - `stratum`: L2\n",
            "  - `enforcement_owner`: clippy lint\n",
            "- **Coverage Eval Rule**\n",
            "  - `stratum`: L1\n",
            "  - `enforcement_owner`: coverage tests\n",
            "- **Guidance Prose Rule**\n",
            "  - `stratum`: L4\n",
            "  - `enforcement_owner`: reviewer prose\n",
            "## Explicit Metadata\n",
            "- **!!!** — symbol only title tests fallback slug\n",
            "  - `id`: `local:explicit-id`\n",
            "  - `stratum`: L2\n",
            "  - `layer`: `boundary_proof`\n",
            "  - `topic`: `soft_limit_crossing`\n",
            "  - `supersedes`: `local:old-rule`\n",
            "- ***\n",
            "  - `stratum`: L1\n",
            "  - `enforcement_owner`: manual\n",
            "- ",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n",
            "  - `stratum`: L1\n",
        );
        let parsed = parse_babl_f_preferences_markdown(md);
        assert!(parsed.is_ok(), "unexpected error: {parsed:?}");
        if let Ok(rules) = parsed {
            assert_eq!(rules.len(), 8);
            assert_eq!(rules[0].layer, PreventionLayer::TypeShape);
            assert_eq!(rules[1].layer, PreventionLayer::BoundaryProof);
            assert_eq!(rules[2].layer, PreventionLayer::DeterministicTool);
            assert_eq!(rules[3].layer, PreventionLayer::Evaluation);
            assert_eq!(rules[4].layer, PreventionLayer::Guidance);
            assert_eq!(rules[5].rule_id.as_str(), "local:explicit-id");
            assert_eq!(rules[5].layer, PreventionLayer::BoundaryProof);
            assert_eq!(rules[5].topic.as_str(), "soft_limit_crossing");
            assert_eq!(
                rules[5].supersedes_rule.as_ref().map(RuleId::as_str),
                Some("local:old-rule")
            );
            assert_eq!(rules[6].rule_id.as_str(), "local:rule");
            assert!(rules[7].rule_id.as_str().len() <= 102);

            let mut status_samples = rules[..4].to_vec();
            status_samples[0].status = PreferenceStatus::Active;
            status_samples[1].status = PreferenceStatus::Contested;
            status_samples[2].status = PreferenceStatus::Superseded;
            status_samples[3].status = PreferenceStatus::Retired;
            let counts = BablFPreferenceCounts::from_rules(&status_samples);
            assert_eq!(
                counts,
                BablFPreferenceCounts { active: 1, contested: 1, superseded: 1, retired: 1 }
            );
        }

        assert_eq!(parse_babl_f_preferences_markdown("").ok(), Some(Vec::new()));

        // Error branches: missing stratum, empty stratum, bad layer, bad topic, bad supersedes, bad id, empty title
        for bad_md in [
            "## S\n- **No Stratum**\n  - `enforcement_owner`: clippy\n",
            "## S\n- **Empty Stratum**\n  - `stratum`:   \n",
            "## S\n- **Bad Layer**\n  - `stratum`: L1\n  - `layer`: bogus\n",
            "## S\n- **Bad Topic**\n  - `stratum`: L1\n  - `topic`: ``\n",
            "## S\n- **Bad Supersedes**\n  - `stratum`: L1\n  - `supersedes`: ``\n",
            "## S\n- **Bad Id**\n  - `id`: ``\n  - `stratum`: L1\n",
            "## S\n- \n  - `stratum`: L1\n",
        ] {
            assert!(parse_babl_f_preferences_markdown(bad_md).is_err());
        }
    }
}

mod signal_log_decoding {
    use super::*;

    #[test]
    fn decodes_all_three_jsonl_shapes_and_fails_closed_on_tampering() {
        let checked = (|| -> Option<()> {
            let ev1 = sample_observation(
                SignalSource::SoftLimit,
                WorkStratum::L2,
                "soft limit 1",
                Some(PreventionLayer::Evaluation),
                None,
            )?;
            let ev2 = sample_observation(
                SignalSource::StaticVerify,
                WorkStratum::L2,
                "watch failure 1",
                Some(PreventionLayer::DeterministicTool),
                None,
            )?;
            let ev3 = sample_observation(
                SignalSource::CrossReview,
                WorkStratum::L3,
                "foreign finding 1",
                Some(PreventionLayer::Guidance),
                None,
            )?;
            let line1 = sample_jsonl_line(EventId::try_new(10, 1).ok()?, ev1)?;
            let watch_rec = WatchSignalLogRecord {
                format_version: WatchLogFormatVersion::CURRENT,
                event_id: EventId::try_new(7, 1).ok()?,
                event: ev2,
                seed_window: None,
                coverage_reading: None,
            };
            let line2 = serde_json::to_string(&watch_rec).ok()?;
            let line3 = serde_json::to_string(&ev3).ok()?;

            let combined = format!("\n{line1}\n\n{line2}\n{line3}\n");
            let decoded = decode_babl_f_signal_log_str(&combined);
            assert!(decoded.is_ok(), "unexpected error: {decoded:?}");
            let (log, heads) = decoded.ok()?;
            assert_eq!(log.len(), 3);
            assert_eq!(heads.get(&10).map(|(s, _)| *s), Some(1));
            assert_eq!(heads.get(&7).map(|(s, _)| *s), Some(1));
            assert_eq!(heads.get(&BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID).map(|(s, _)| *s), Some(1));

            // Overlong line fails closed
            let overlong = "x".repeat(symbiote_runtime::MAX_BABL_SIGNAL_LINE_BYTES + 1);
            assert!(decode_babl_f_signal_log_str(&overlong).is_err());

            // Corrupt JSON fails closed
            assert!(decode_babl_f_signal_log_str("{not json}").is_err());

            // Duplicate EventId fails causal admission
            let dup = format!("{line1}\n{line1}\n");
            assert!(decode_babl_f_signal_log_str(&dup).is_err());

            // Tampered depth fails closed
            let rec: BablSignalLogRecord = serde_json::from_str(&line1).ok()?;
            let tampered = serde_json::json!({
                "format_version": 1,
                "event_id": rec.event_id(),
                "depth": 5,
                "event": rec.event(),
            })
            .to_string();
            assert!(decode_babl_f_signal_log_str(&tampered).is_err());

            // Import sequence overflow in decode_signal_line
            let mut overflow_seq = (i64::MAX as u64) + 1;
            assert!(decode_signal_line(&line3, 1, &mut overflow_seq).is_err());

            // Producer head overflow in next_producer_event_id
            let mut full_heads = ProducerHeads::new();
            let max_id = EventId::try_new(13, i64::MAX as u64).ok()?;
            let _ = full_heads.insert(13, (i64::MAX as u64, max_id));
            assert!(next_producer_event_id(&full_heads, 13).is_err());

            // resolve_propose_commit_oid covers explicit, last-event, fallback, and error
            let explicit = sample_oid()?;
            assert_eq!(
                resolve_propose_commit_oid(Some(&explicit), &log, None).ok(),
                Some(explicit.clone())
            );
            assert_eq!(resolve_propose_commit_oid(None, &log, None).ok(), Some(explicit));
            let empty_log = SignalLog::with_defaults();
            assert!(
                resolve_propose_commit_oid(None, &empty_log, Some(FALLBACK_COMMIT_OID_HEX)).is_ok()
            );
            assert!(resolve_propose_commit_oid(None, &empty_log, None).is_err());

            // admit_and_encode_proposal_event covers admission refusal on full capacity-1 log and sequence overflow
            let plan = plan_promotions(&log, &[]);
            assert_ne!(plan.proposals.len(), 0);
            let prop_ev = plan.proposals[0].to_signal_event(sample_oid()?).ok()?;
            let mut tiny_log = SignalLog::new(EventCapacity::MIN, EventCapacity::MIN);
            let mut tiny_heads = ProducerHeads::new();
            assert!(
                admit_and_encode_proposal_event(&mut tiny_log, &mut tiny_heads, prop_ev.clone())
                    .is_err()
            );
            let mut fresh_log = SignalLog::with_defaults();
            assert!(
                admit_and_encode_proposal_event(&mut fresh_log, &mut full_heads, prop_ev).is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod command_execution {
    use super::*;

    fn write_sample_fixture(dir: &std::path::Path) -> Option<(SignalLogPath, PreferencesPath)> {
        let log_file = dir.join("babl.jsonl");
        let pref_file = dir.join("PREFERENCES.md");

        let ev1 = sample_observation(
            SignalSource::SoftLimit,
            WorkStratum::L2,
            "soft limit crossed in symbiote-babl",
            Some(PreventionLayer::Evaluation),
            None,
        )?;
        let ev2 = sample_observation(
            SignalSource::CrossReview,
            WorkStratum::L3,
            "foreign pack orthogonal observation",
            Some(PreventionLayer::Guidance),
            None,
        )?;
        let tension_ev = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::CrossReview,
            stratum: WorkStratum::L2,
            status: ClaimStatus::Contested,
            commit_oid: sample_oid()?,
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::PreferenceTension(
                PreferenceTension::try_new(
                    RuleId::try_new("local:new-rule".to_owned()).ok()?,
                    RuleId::try_new("local:old-rule".to_owned()).ok()?,
                    WorkStratum::L2,
                    RationaleText::try_new("Tension between old and new rule.".to_owned()).ok()?,
                )
                .ok()?,
            ),
        })
        .ok()?;

        let line1 = sample_jsonl_line(EventId::try_new(10, 1).ok()?, ev1)?;
        let line2 = sample_jsonl_line(EventId::try_new(12, 1).ok()?, ev2)?;
        let line3 = sample_jsonl_line(EventId::try_new(12, 2).ok()?, tension_ev)?;
        fs::write(&log_file, format!("{line1}\n{line2}\n{line3}\n")).ok()?;
        fs::write(
            &pref_file,
            concat!(
                "## L2 Rules\n",
                "- **New Rule**\n",
                "  - `id`: `local:new-rule`\n",
                "  - `stratum`: L2\n",
                "  - `layer`: `boundary_proof`\n",
                "  - `topic`: `soft_limit_crossing`\n",
                "- **Old Rule**\n",
                "  - `id`: `local:old-rule`\n",
                "  - `stratum`: L2\n",
                "  - `layer`: `guidance`\n",
                "  - `topic`: `soft_limit_crossing`\n",
            ),
        )
        .ok()?;

        let log_path = SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?;
        let pref_path = PreferencesPath::try_new(pref_file.to_string_lossy().into_owned()).ok()?;
        Some((log_path, pref_path))
    }

    fn report_opts(
        repo: &WatchRepoPath,
        signal_log: Option<SignalLogPath>,
        preferences: Option<PreferencesPath>,
        format: OutputFormat,
    ) -> BablFReportOptions {
        BablFReportOptions { repo_path: repo.clone(), signal_log, preferences, format }
    }

    fn propose_opts(
        repo: &WatchRepoPath,
        signal_log: Option<SignalLogPath>,
        preferences: Option<PreferencesPath>,
        commit_oid: Option<GitOid>,
        record_mode: BablFRecordMode,
        format: OutputFormat,
    ) -> BablFProposeOptions {
        BablFProposeOptions {
            repo_path: repo.clone(),
            signal_log,
            preferences,
            commit_oid,
            record_mode,
            format,
        }
    }

    fn decide_opts(
        repo: &WatchRepoPath,
        signal_log: Option<SignalLogPath>,
        target_event: EventId,
        verdict: HumanVerdict,
        rationale: RationaleText,
        preferences: Option<PreferencesPath>,
    ) -> BablFDecideOptions {
        BablFDecideOptions {
            repo_path: repo.clone(),
            signal_log,
            target_event,
            verdict,
            rationale,
            preferences,
            commit_oid: None,
            supersedes_rule: None,
            trade_off: None,
            retirement_gate: None,
            format: OutputFormat::Text,
        }
    }

    fn build_accept_decide_cmd(
        repo: &WatchRepoPath,
        log_path: SignalLogPath,
        target: EventId,
        pref_path: PreferencesPath,
    ) -> Option<BablFCommand> {
        let mut dec = decide_opts(
            repo,
            Some(log_path),
            target,
            HumanVerdict::Accepted,
            RationaleText::try_new("Promote and retire old guidance.".to_owned()).ok()?,
            Some(pref_path),
        );
        dec.commit_oid = sample_oid();
        dec.supersedes_rule = Some(RuleId::try_new("local:old-rule".to_owned()).ok()?);
        dec.trade_off = Some(BablFTradeOffInput {
            winning_rule: RuleId::try_new("local:new-rule".to_owned()).ok()?,
            yielding_rule: RuleId::try_new("local:old-rule".to_owned()).ok()?,
            why: RationaleText::try_new("Proof beats prose.".to_owned()).ok()?,
            context: RationaleText::try_new("L2 invariant check.".to_owned()).ok()?,
        });
        dec.retirement_gate = Some(MutationExitCheck {
            replacement_layer: PreventionLayer::BoundaryProof,
            retired_layer: PreventionLayer::Guidance,
            mutants_tested: 4,
            mutants_killed: 4,
            witness: None,
        });
        dec.format = OutputFormat::Json;
        Some(BablFCommand::Decide(Box::new(dec)))
    }

    #[test]
    fn executes_report_propose_and_decide_happy_paths() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("symbiote-unit-babl-f-ok");
            let (log_path, pref_path) = write_sample_fixture(&dir)?;
            let log_file = std::path::PathBuf::from(log_path.as_str());
            let r = WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?;
            let (log_opt, pref_opt) = (Some(log_path.clone()), Some(pref_path.clone()));

            let rep_cmd = BablFCommand::Report(report_opts(
                &r,
                log_opt.clone(),
                pref_opt.clone(),
                OutputFormat::Json,
            ));
            assert_eq!(rep_cmd.format(), OutputFormat::Json);
            let clock = ManualClock::new();
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(1)?);
            let mut runner = FakeProcessRunner::new();
            let rep_out =
                execute_babl_f_with_ports(&rep_cmd, &mut runner, &clock, &temp_id).ok()?;
            assert!(matches!(
                rep_out,
                BablFOutput::Report(ref rep)
                    if rep.report.total_events == 3
                        && !rep.report.clusters.is_empty()
                        && !rep.report.orthogonal_challenges.is_empty()
            ));

            let before_bytes = fs::read(&log_file).ok()?;
            let prop_dry = BablFCommand::Propose(propose_opts(
                &r,
                log_opt.clone(),
                pref_opt.clone(),
                None,
                BablFRecordMode::DryRun,
                OutputFormat::Text,
            ));
            assert_eq!(prop_dry.format(), OutputFormat::Text);
            let dry_out =
                execute_babl_f_with_ports(&prop_dry, &mut runner, &clock, &temp_id).ok()?;
            assert!(matches!(
                dry_out,
                BablFOutput::Propose(ref p)
                    if p.recorded_event_ids.is_empty() && !p.plan.proposals.is_empty()
            ));
            assert_eq!(fs::read(&log_file).ok()?, before_bytes);

            let prop_rec = BablFCommand::Propose(propose_opts(
                &r,
                log_opt,
                pref_opt,
                sample_oid(),
                BablFRecordMode::AppendToLog,
                OutputFormat::Json,
            ));
            let recorded_out =
                execute_babl_f_with_ports(&prop_rec, &mut runner, &clock, &temp_id).ok()?;
            let recorded_target = match recorded_out {
                BablFOutput::Propose(ref p) => {
                    assert_ne!(p.recorded_event_ids.len(), 0);
                    p.recorded_event_ids[0]
                }
                _ => return None,
            };
            let rec_again =
                execute_babl_f_with_ports(&prop_rec, &mut runner, &clock, &temp_id).ok()?;
            assert!(matches!(
                rec_again,
                BablFOutput::Propose(ref p) if p.recorded_event_ids.is_empty()
            ));

            let decide_cmd = build_accept_decide_cmd(&r, log_path, recorded_target, pref_path)?;
            assert_eq!(decide_cmd.format(), OutputFormat::Json);
            let dec_out =
                execute_babl_f_with_ports(&decide_cmd, &mut runner, &clock, &temp_id).ok()?;
            assert!(matches!(
                dec_out,
                BablFOutput::Decide(ref d)
                    if d.resulting_status == ClaimStatus::Accepted
                        && d.retirement_gate_status == Some(RetirementGateStatus::Satisfied)
            ));
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn executes_backtest_dispatch_with_ports() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("symbiote-unit-babl-f-bt");
            let clock = ManualClock::new();
            let temp_id = ManualTempIdPort::new(dir.clone(), NonZeroU32::new(2)?);
            let bt_log =
                SignalLogPath::try_new(dir.join("bt.jsonl").to_string_lossy().into_owned()).ok()?;
            let bt_cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                fix_commit: sample_oid()?,
                candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned()).ok()?,
                detector_kind: CandidateDetectorKind::ClippyConfig,
                rule_id: None,
                repo_path: WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).ok()?,
                scratch_dir: Some(
                    WatchScratchDir::try_new(dir.join("sc").to_string_lossy().into_owned()).ok()?,
                ),
                signal_log: Some(bt_log),
                timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                stratum: WorkStratum::L2,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                burndown_mode: BurndownMode::Disabled,
                plan_file: None,
                draft_branch: None,
                autofix_tool: None,
                format: OutputFormat::Json,
            }));
            assert_eq!(bt_cmd.format(), OutputFormat::Json);
            let mut bt_runner = FakeProcessRunner::new();
            bt_runner.push_output(ProcessOutput::new(
                ProcessExit::SUCCESS,
                "1111111111111111111111111111111111111111",
                "",
            ));
            for _ in 0..8 {
                bt_runner.push_output(ProcessOutput::new(ProcessExit::SUCCESS, "", ""));
            }
            let bt_out =
                execute_babl_f_with_ports(&bt_cmd, &mut bt_runner, &clock, &temp_id).ok()?;
            assert!(matches!(bt_out, BablFOutput::Backtest(_)));
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_decide_validation_and_io_errors() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("symbiote-unit-babl-f-err");
            let (log_path, _) = write_sample_fixture(&dir)?;
            let default_repo = WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?;
            let mut runner = FakeProcessRunner::new();

            assert!(
                execute_babl_f_decide(
                    &BablFDecideOptions {
                        repo_path: default_repo.clone(),
                        signal_log: Some(log_path.clone()),
                        target_event: EventId::try_new(99, 99).ok()?,
                        verdict: HumanVerdict::Accepted,
                        rationale: RationaleText::try_new("bad".to_owned()).ok()?,
                        preferences: None,
                        commit_oid: None,
                        supersedes_rule: None,
                        trade_off: None,
                        retirement_gate: None,
                        format: OutputFormat::Text,
                    },
                    &mut runner,
                )
                .is_err()
            );
            assert!(
                execute_babl_f_decide(
                    &BablFDecideOptions {
                        repo_path: default_repo.clone(),
                        signal_log: Some(log_path.clone()),
                        target_event: EventId::try_new(10, 1).ok()?,
                        verdict: HumanVerdict::Accepted,
                        rationale: RationaleText::try_new("same rule".to_owned()).ok()?,
                        preferences: None,
                        commit_oid: None,
                        supersedes_rule: None,
                        trade_off: Some(BablFTradeOffInput {
                            winning_rule: RuleId::try_new("local:same".to_owned()).ok()?,
                            yielding_rule: RuleId::try_new("local:same".to_owned()).ok()?,
                            why: RationaleText::try_new("why".to_owned()).ok()?,
                            context: RationaleText::try_new("ctx".to_owned()).ok()?,
                        }),
                        retirement_gate: None,
                        format: OutputFormat::Text,
                    },
                    &mut runner,
                )
                .is_err()
            );
            assert!(
                execute_babl_f_decide(
                    &BablFDecideOptions {
                        repo_path: default_repo,
                        signal_log: Some(log_path.clone()),
                        target_event: EventId::try_new(10, 1).ok()?,
                        verdict: HumanVerdict::Accepted,
                        rationale: RationaleText::try_new("weak gate".to_owned()).ok()?,
                        preferences: None,
                        commit_oid: None,
                        supersedes_rule: None,
                        trade_off: None,
                        retirement_gate: Some(MutationExitCheck {
                            replacement_layer: PreventionLayer::BoundaryProof,
                            retired_layer: PreventionLayer::Guidance,
                            mutants_tested: 4,
                            mutants_killed: 3,
                            witness: None,
                        }),
                        format: OutputFormat::Text,
                    },
                    &mut runner,
                )
                .is_err()
            );

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_missing_files_and_sync_errors() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("symbiote-unit-babl-f-io");
            let (log_path, _) = write_sample_fixture(&dir)?;
            let default_repo = WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?;
            let mut runner = FakeProcessRunner::new();
            let absent_log =
                SignalLogPath::try_new(dir.join("absent.jsonl").to_string_lossy().into_owned())
                    .ok()?;
            let absent_pref =
                PreferencesPath::try_new(dir.join("absent.md").to_string_lossy().into_owned())
                    .ok()?;
            let txt = OutputFormat::Text;
            let dry = BablFRecordMode::DryRun;
            assert!(
                execute_babl_f_report(
                    &report_opts(&default_repo, Some(absent_log.clone()), None, txt),
                    &mut runner,
                )
                .is_err()
            );
            assert!(
                execute_babl_f_report(
                    &report_opts(
                        &default_repo,
                        Some(log_path.clone()),
                        Some(absent_pref.clone()),
                        txt,
                    ),
                    &mut runner,
                )
                .is_err()
            );
            assert!(
                execute_babl_f_propose(
                    &propose_opts(&default_repo, Some(absent_log.clone()), None, None, dry, txt),
                    &mut runner,
                )
                .is_err()
            );
            assert!(
                execute_babl_f_propose(
                    &propose_opts(
                        &default_repo,
                        Some(log_path.clone()),
                        Some(absent_pref.clone()),
                        None,
                        dry,
                        txt,
                    ),
                    &mut runner,
                )
                .is_err()
            );
            let empty_file = dir.join("empty.jsonl");
            fs::write(&empty_file, "").ok()?;
            let empty_path =
                SignalLogPath::try_new(empty_file.to_string_lossy().into_owned()).ok()?;
            assert!(
                execute_babl_f_propose_with_fallback(
                    &propose_opts(&default_repo, Some(empty_path), None, None, dry, txt),
                    &mut runner,
                    None,
                )
                .is_err()
            );

            // Sync failure during execute_babl_f_propose (--record)
            let sync_fail_prop = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(|_| Err(std::io::Error::other("injected propose sync fail"))),
                || {
                    execute_babl_f_propose(
                        &propose_opts(
                            &default_repo,
                            Some(log_path.clone()),
                            None,
                            None,
                            BablFRecordMode::AppendToLog,
                            txt,
                        ),
                        &mut runner,
                    )
                },
            );
            assert!(sync_fail_prop.is_err());

            let rat = RationaleText::try_new("test rationale".to_owned()).ok()?;
            let target_10 = EventId::try_new(10, 1).ok()?;
            for (sig, pref) in [(absent_log, None), (log_path, Some(absent_pref))] {
                let d_opts = decide_opts(
                    &default_repo,
                    Some(sig),
                    target_10,
                    HumanVerdict::Deferred,
                    rat.clone(),
                    pref,
                );
                assert!(execute_babl_f_decide(&d_opts, &mut runner).is_err());
            }
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn fails_closed_on_sync_and_producer_overflow_errors() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("symbiote-unit-babl-f-ov");
            let (log_path, _) = write_sample_fixture(&dir)?;
            let default_repo = WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?;
            let mut runner = FakeProcessRunner::new();
            let rat = RationaleText::try_new("test rationale".to_owned()).ok()?;
            let target_10_1 = EventId::try_new(10, 1).ok()?;
            let sync_fail_dec = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(|_| Err(std::io::Error::other("injected decide sync fail"))),
                || {
                    execute_babl_f_decide(
                        &BablFDecideOptions {
                            repo_path: default_repo.clone(),
                            signal_log: Some(log_path.clone()),
                            target_event: target_10_1,
                            verdict: HumanVerdict::Deferred,
                            rationale: rat.clone(),
                            preferences: None,
                            commit_oid: None,
                            supersedes_rule: None,
                            trade_off: None,
                            retirement_gate: None,
                            format: OutputFormat::Text,
                        },
                        &mut runner,
                    )
                },
            );
            assert!(sync_fail_dec.is_err());

            // Producer sequence overflow inside execute_babl_f_propose and execute_babl_f_decide
            let ov_file = dir.join("overflow.jsonl");
            let max_obs_13 = sample_jsonl_line(
                EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, i64::MAX as u64).ok()?,
                sample_observation(
                    SignalSource::SoftLimit,
                    WorkStratum::L2,
                    "soft limit max 13",
                    Some(PreventionLayer::Evaluation),
                    None,
                )?,
            )?;
            let max_obs_14 = sample_jsonl_line(
                EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, i64::MAX as u64).ok()?,
                sample_observation(
                    SignalSource::SoftLimit,
                    WorkStratum::L2,
                    "soft limit max 14",
                    Some(PreventionLayer::Evaluation),
                    None,
                )?,
            )?;
            fs::write(&ov_file, format!("{max_obs_13}\n{max_obs_14}\n")).ok()?;
            let ov_path = SignalLogPath::try_new(ov_file.to_string_lossy().into_owned()).ok()?;
            assert!(
                execute_babl_f_propose(
                    &BablFProposeOptions {
                        repo_path: default_repo.clone(),
                        signal_log: Some(ov_path.clone()),
                        preferences: None,
                        commit_oid: None,
                        record_mode: BablFRecordMode::AppendToLog,
                        format: OutputFormat::Text,
                    },
                    &mut runner,
                )
                .is_err()
            );
            assert!(
                execute_babl_f_decide(
                    &BablFDecideOptions {
                        repo_path: default_repo,
                        signal_log: Some(ov_path),
                        target_event: EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, i64::MAX as u64)
                            .ok()?,
                        verdict: HumanVerdict::Deferred,
                        rationale: rat,
                        preferences: None,
                        commit_oid: None,
                        supersedes_rule: None,
                        trade_off: None,
                        retirement_gate: None,
                        format: OutputFormat::Text,
                    },
                    &mut runner,
                )
                .is_err()
            );
            assert!(append_line_durably(&dir, "{}").is_err());
            let fail_log = dir.join("fail-sync.jsonl");
            let fail_res = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(|_| Err(std::io::Error::other("injected sync failure"))),
                || append_line_durably(&fail_log, "{}"),
            );
            assert!(fail_res.is_err());
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn resolves_default_signal_log_and_fails_closed_on_discovery_and_parent_errors() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("symbiote-unit-babl-f-default");
            let (log_path, pref_path) = write_sample_fixture(&dir)?;
            let default_repo = WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?;

            let common_git = dir.join("common-git");
            let durable_log =
                common_git.join(WATCH_SIGNAL_LOG_DIR_NAME).join(WATCH_SIGNAL_LOG_FILE_NAME);
            fs::create_dir_all(durable_log.parent()?).ok()?;
            fs::copy(log_path.as_str(), &durable_log).ok()?;

            let mut ok_runner = FakeProcessRunner::new();
            ok_runner.push_stdout(format!("{}\n", common_git.display()));
            let rep = execute_babl_f_report(
                &BablFReportOptions {
                    repo_path: default_repo.clone(),
                    signal_log: None,
                    preferences: Some(pref_path),
                    format: OutputFormat::Json,
                },
                &mut ok_runner,
            )
            .ok()?;
            assert_eq!(rep.signal_log.as_str(), durable_log.to_string_lossy().as_ref());
            assert_eq!(rep.report.total_events, 3);

            let mut fail_runner = FakeProcessRunner::new();
            assert!(
                execute_babl_f_report(
                    &BablFReportOptions {
                        repo_path: default_repo.clone(),
                        signal_log: None,
                        preferences: None,
                        format: OutputFormat::Text,
                    },
                    &mut fail_runner,
                )
                .is_err()
            );
            assert!(
                execute_babl_f_propose(
                    &BablFProposeOptions {
                        repo_path: default_repo.clone(),
                        signal_log: None,
                        preferences: None,
                        commit_oid: None,
                        record_mode: BablFRecordMode::DryRun,
                        format: OutputFormat::Text,
                    },
                    &mut fail_runner,
                )
                .is_err()
            );
            assert!(
                execute_babl_f_decide(
                    &BablFDecideOptions {
                        repo_path: default_repo,
                        signal_log: None,
                        target_event: EventId::try_new(10, 1).ok()?,
                        verdict: HumanVerdict::Deferred,
                        rationale: RationaleText::try_new("test rationale".to_owned()).ok()?,
                        preferences: None,
                        commit_oid: None,
                        supersedes_rule: None,
                        trade_off: None,
                        retirement_gate: None,
                        format: OutputFormat::Text,
                    },
                    &mut fail_runner,
                )
                .is_err()
            );
            assert!(append_line_durably(std::path::Path::new(""), "{}").is_err());
            let blocker = dir.join("blocker");
            fs::write(&blocker, "x").ok()?;
            assert!(append_line_durably(&blocker.join("child.jsonl"), "{}").is_err());
            let locked_path = dir.join("locked.jsonl");
            let lock_file = fs::OpenOptions::new()
                .create(true)
                .read(true)
                .append(true)
                .open(&locked_path)
                .ok()?;
            let held =
                symbiote_babl_runner::lock_exclusive_file(lock_file, "hold babl_f lock").ok()?;
            assert!(append_line_durably(&locked_path, "{}").is_err());
            drop(held);
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn executes_babl_f_workflows_over_injected_signal_log_store() {
        let checked = (|| -> Option<()> {
            // Injectable SignalLogStore entry points (report, propose dry-run + record, decide + errors).
            let mut store = InMemorySignalLogStore::new();
            let ev1 = sample_observation(
                SignalSource::DstSweep,
                WorkStratum::L2,
                "obs 1",
                Some(PreventionLayer::Evaluation),
                None,
            )?;
            let ev2 = sample_observation(
                SignalSource::DstSweep,
                WorkStratum::L2,
                "obs 2",
                Some(PreventionLayer::Evaluation),
                None,
            )?;
            let acc1 = store.append_next(10, ev1).ok()?;
            drop(store.append_next(10, ev2).ok()?);
            let virtual_path =
                SignalLogPath::try_new("sim://babl_signals.jsonl".to_owned()).ok()?;
            let rep = execute_babl_f_report_with_store(&store, &[], virtual_path.clone());
            assert_eq!(rep.report.total_events, 2);

            let dry = execute_babl_f_propose_with_store(
                &mut store,
                &[],
                virtual_path.clone(),
                None,
                BablFRecordMode::DryRun,
            )
            .ok()?;
            assert_eq!(dry.recorded_event_ids, Vec::<EventId>::new());
            let rec = execute_babl_f_propose_with_store(
                &mut store,
                &[],
                virtual_path.clone(),
                None,
                BablFRecordMode::AppendToLog,
            )
            .ok()?;
            assert_ne!(rec.recorded_event_ids, Vec::<EventId>::new());
            let rec_again = execute_babl_f_propose_with_store(
                &mut store,
                &[],
                virtual_path.clone(),
                None,
                BablFRecordMode::AppendToLog,
            )
            .ok()?;
            assert_eq!(rec_again.recorded_event_ids, Vec::<EventId>::new());

            let prop_id = rec.recorded_event_ids[0];
            let r_win = RuleId::try_new("rule-a".to_owned()).ok()?;
            let r_yield = RuleId::try_new("rule-b".to_owned()).ok()?;
            let why = RationaleText::try_new("a beats b".to_owned()).ok()?;
            let ctx = RationaleText::try_new("context".to_owned()).ok()?;
            let decide_opts = BablFDecideOptions {
                repo_path: WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?,
                signal_log: Some(virtual_path.clone()),
                target_event: prop_id,
                verdict: HumanVerdict::Accepted,
                rationale: RationaleText::try_new("accept in store".to_owned()).ok()?,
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
            let decided = execute_babl_f_decide_with_store(
                &mut store,
                &[],
                &decide_opts,
                virtual_path.clone(),
            )
            .ok()?;
            assert_eq!(decided.resulting_status, ClaimStatus::Accepted);

            assert_injected_store_decide_errors(
                &mut store,
                &decide_opts,
                acc1.id(),
                r_win,
                why,
                ctx,
                virtual_path,
            )
        })();
        assert_eq!(checked, Some(()));
    }

    #[derive(Debug)]
    struct FaultStore {
        inner: InMemorySignalLogStore,
        zero_seq: bool,
        fail_append: bool,
    }
    impl symbiote_runtime::SignalLogStore for FaultStore {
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

    fn assert_injected_store_decide_errors(
        store: &mut InMemorySignalLogStore,
        decide_opts: &BablFDecideOptions,
        obs_id: EventId,
        r_win: RuleId,
        why: RationaleText,
        ctx: RationaleText,
        virtual_path: SignalLogPath,
    ) -> Option<()> {
        let mut bad_target = decide_opts.clone();
        bad_target.target_event = EventId::try_new(99, 99).ok()?;
        assert!(
            execute_babl_f_decide_with_store(store, &[], &bad_target, virtual_path.clone())
                .is_err()
        );
        let mut bad_trade = decide_opts.clone();
        bad_trade.trade_off = Some(BablFTradeOffInput {
            winning_rule: r_win.clone(),
            yielding_rule: r_win,
            why,
            context: ctx,
        });
        assert!(
            execute_babl_f_decide_with_store(store, &[], &bad_trade, virtual_path.clone()).is_err()
        );
        let mut illegal_direct = decide_opts.clone();
        illegal_direct.target_event = obs_id;
        illegal_direct.trade_off = None;
        assert!(
            execute_babl_f_decide_with_store(store, &[], &illegal_direct, virtual_path.clone())
                .is_err()
        );
        let mut cap_store = InMemorySignalLogStore::with_capacity(
            EventCapacity::const_new::<2>(),
            EventCapacity::const_new::<2>(),
        );
        let c_acc = cap_store
            .append_next(
                10,
                sample_observation(
                    SignalSource::DstSweep,
                    WorkStratum::L2,
                    "cap 1",
                    Some(PreventionLayer::Evaluation),
                    None,
                )?,
            )
            .ok()?;
        drop(
            cap_store
                .append_next(
                    10,
                    sample_observation(
                        SignalSource::DstSweep,
                        WorkStratum::L2,
                        "cap 2",
                        Some(PreventionLayer::Evaluation),
                        None,
                    )?,
                )
                .ok()?,
        );
        assert!(
            execute_babl_f_propose_with_store(
                &mut cap_store,
                &[],
                virtual_path.clone(),
                None,
                BablFRecordMode::AppendToLog,
            )
            .is_err()
        );
        let mut cap_decide = illegal_direct;
        cap_decide.target_event = c_acc.id();
        cap_decide.verdict = HumanVerdict::Deferred;
        assert!(
            execute_babl_f_decide_with_store(
                &mut cap_store,
                &[],
                &cap_decide,
                virtual_path.clone()
            )
            .is_err()
        );

        // Empty store with no commit_oid fails closed on propose.
        let mut empty_store = InMemorySignalLogStore::new();
        assert!(
            execute_babl_f_propose_with_store(
                &mut empty_store,
                &[],
                virtual_path.clone(),
                None,
                BablFRecordMode::DryRun,
            )
            .is_err()
        );

        // Store returning invalid seq 0 or failing append_event fails closed on decide.
        assert_fault_store_decide_errors(cap_decide, virtual_path)
    }

    fn assert_fault_store_decide_errors(
        mut f_decide: BablFDecideOptions,
        virtual_path: SignalLogPath,
    ) -> Option<()> {
        let mut fault_store =
            FaultStore { inner: InMemorySignalLogStore::new(), zero_seq: true, fail_append: false };
        let f_acc = fault_store
            .append_next(
                10,
                sample_observation(
                    SignalSource::DstSweep,
                    WorkStratum::L2,
                    "fault 1",
                    Some(PreventionLayer::Evaluation),
                    None,
                )?,
            )
            .ok()?;
        f_decide.target_event = f_acc.id();
        assert!(
            execute_babl_f_decide_with_store(
                &mut fault_store,
                &[],
                &f_decide,
                virtual_path.clone()
            )
            .is_err()
        );
        fault_store.zero_seq = false;
        fault_store.fail_append = true;
        assert!(
            execute_babl_f_decide_with_store(&mut fault_store, &[], &f_decide, virtual_path)
                .is_err()
        );
        Some(())
    }
}

mod execute_babl_f_report_with_store {
    use super::*;

    #[test]
    fn summarizes_store_events_and_preferences_without_mutation() {
        let checked = (|| -> Option<()> {
            let mut store = InMemorySignalLogStore::new();
            let ev1 = sample_observation(
                SignalSource::DstSweep,
                WorkStratum::L2,
                "rti report obs 1",
                Some(PreventionLayer::Evaluation),
                None,
            )?;
            let ev2 = sample_observation(
                SignalSource::DstSweep,
                WorkStratum::L2,
                "rti report obs 2",
                Some(PreventionLayer::Evaluation),
                None,
            )?;
            drop(store.append_next(10, ev1).ok()?);
            drop(store.append_next(10, ev2).ok()?);
            let path = SignalLogPath::try_new("sim://report.jsonl".to_owned()).ok()?;
            let out =
                symbiote_babl_runner::execute_babl_f_report_with_store(&store, &[], path.clone());
            assert_eq!(out.signal_log, path);
            assert_eq!(out.report.total_events, 2);
            assert_eq!(out.preference_counts.active, 0);
            assert_eq!(store.signal_log().len(), 2);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod execute_babl_f_propose_with_store {
    use super::*;

    #[test]
    fn dry_run_leaves_store_unchanged_record_persists_once_and_empty_fails_closed() {
        let checked = (|| -> Option<()> {
            let path = SignalLogPath::try_new("sim://propose.jsonl".to_owned()).ok()?;
            let mut empty = InMemorySignalLogStore::new();
            assert!(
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
            for msg in ["rti prop 1", "rti prop 2"] {
                let ev = sample_observation(
                    SignalSource::DstSweep,
                    WorkStratum::L2,
                    msg,
                    Some(PreventionLayer::Evaluation),
                    None,
                )?;
                drop(store.append_next(10, ev).ok()?);
            }
            let dry = symbiote_babl_runner::execute_babl_f_propose_with_store(
                &mut store,
                &[],
                path.clone(),
                None,
                BablFRecordMode::DryRun,
            )
            .ok()?;
            assert_eq!(dry.record_mode, BablFRecordMode::DryRun);
            assert_eq!(dry.recorded_event_ids, Vec::<EventId>::new());
            assert_eq!(store.signal_log().len(), 2);

            let rec = symbiote_babl_runner::execute_babl_f_propose_with_store(
                &mut store,
                &[],
                path.clone(),
                None,
                BablFRecordMode::AppendToLog,
            )
            .ok()?;
            assert_eq!(rec.record_mode, BablFRecordMode::AppendToLog);
            assert_ne!(rec.recorded_event_ids, Vec::<EventId>::new());
            assert_eq!(store.signal_log().len(), 2 + rec.recorded_event_ids.len());

            let again = symbiote_babl_runner::execute_babl_f_propose_with_store(
                &mut store,
                &[],
                path.clone(),
                None,
                BablFRecordMode::AppendToLog,
            )
            .ok()?;
            assert_eq!(again.recorded_event_ids, Vec::<EventId>::new());

            let mut cap = InMemorySignalLogStore::with_capacity(
                EventCapacity::const_new::<2>(),
                EventCapacity::const_new::<2>(),
            );
            for msg in ["rti cap 1", "rti cap 2"] {
                let ev = sample_observation(
                    SignalSource::DstSweep,
                    WorkStratum::L2,
                    msg,
                    Some(PreventionLayer::Evaluation),
                    None,
                )?;
                drop(cap.append_next(10, ev).ok()?);
            }
            assert!(
                symbiote_babl_runner::execute_babl_f_propose_with_store(
                    &mut cap,
                    &[],
                    path,
                    None,
                    BablFRecordMode::AppendToLog,
                )
                .is_err()
            );
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn records_and_reproposes_backtest_candidates_with_store() {
        let checked = (|| -> Option<()> {
            let path = SignalLogPath::try_new("memory/babl-bt.jsonl".to_owned()).ok()?;
            let mut bt_store = InMemorySignalLogStore::new();
            let r_a = RuleId::try_new("backtest:ast_grep_rule:store-a-1111111111111111".to_owned())
                .ok()?;
            let bt_ev = sample_observation(
                SignalSource::StaticVerify,
                WorkStratum::L2,
                "ToolCandidateBacktested: kind=ast_grep_rule verdict=clean_catch candidate_digest=1111111111111111",
                Some(PreventionLayer::DeterministicTool),
                Some(ReproWitness::HistoricalBacktest {
                    fix_commit: sample_oid()?,
                    pre_fix_caught: true,
                    post_fix_false_positives: 0,
                    detector_rule: r_a.clone(),
                }),
            )?;
            drop(bt_store.append_event(EventId::try_new(15, 1).ok()?, bt_ev.clone()).ok()?);
            let bt_first = symbiote_babl_runner::execute_babl_f_propose_with_store(
                &mut bt_store,
                &[],
                path.clone(),
                sample_oid().as_ref(),
                BablFRecordMode::AppendToLog,
            )
            .ok()?;
            assert_eq!(bt_first.recorded_event_ids.len(), 2);
            let bt_dup = symbiote_babl_runner::execute_babl_f_propose_with_store(
                &mut bt_store,
                &[],
                path.clone(),
                sample_oid().as_ref(),
                BablFRecordMode::AppendToLog,
            )
            .ok()?;
            assert_eq!(bt_dup.recorded_event_ids, Vec::<EventId>::new());
            let prop_a_id = bt_store.signal_log().accepted().iter().find_map(|acc| {
                match acc.payload().body() {
                    SignalBody::Proposal(p) if p.rule_id() == &r_a => Some(acc.id()),
                    _ => None,
                }
            })?;
            let rej_ev = SignalEvent::try_new(SignalEventParams {
                format_version: FormatVersion::V1,
                source: SignalSource::HumanRuling,
                stratum: WorkStratum::L2,
                status: ClaimStatus::Rejected,
                commit_oid: sample_oid()?,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                causal_parents: CausalParents::try_new(vec![prop_a_id]).ok()?,
                body: SignalBody::HumanRuling(symbiote_babl::HumanRulingPayload {
                    target_event: prop_a_id,
                    verdict: HumanVerdict::Rejected,
                    rationale: RationaleText::try_new("reject".to_owned()).ok()?,
                    trade_off: None,
                    rule_transitions: None,
                }),
            })
            .ok()?;
            drop(bt_store.append_event(EventId::try_new(14, 1).ok()?, rej_ev).ok()?);
            assert_eq!(
                symbiote_babl_runner::execute_babl_f_propose_with_store(
                    &mut bt_store,
                    &[],
                    path.clone(),
                    sample_oid().as_ref(),
                    BablFRecordMode::AppendToLog,
                )
                .ok()?
                .recorded_event_ids,
                Vec::<EventId>::new()
            );
            drop(bt_store.append_event(EventId::try_new(15, 2).ok()?, bt_ev).ok()?);
            let bt_reproposed = symbiote_babl_runner::execute_babl_f_propose_with_store(
                &mut bt_store,
                &[],
                path,
                sample_oid().as_ref(),
                BablFRecordMode::AppendToLog,
            )
            .ok()?;
            assert_eq!(bt_reproposed.recorded_event_ids.len(), 1);
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod append_line_durably {
    use core::cell::Cell;
    use core::time::Duration;
    use std::io;
    use std::io::Write as _;
    use std::os::fd::AsRawFd as _;
    use std::path::Path;
    use std::rc::Rc;
    use std::sync::mpsc;
    use std::thread;

    use super::*;
    use symbiote_babl_runner::RunnerError;

    #[test]
    fn appends_rolls_back_on_failed_sync_and_fails_closed_on_rollback_error() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("symbiote-unit-babl-f-append-durably");

            assert!(matches!(
                symbiote_babl_runner::babl_f::append_line_durably(Path::new(""), "{}"),
                Err(RunnerError::Io { operation: "open babl-f signal log for append", .. })
            ));
            assert!(matches!(
                symbiote_babl_runner::babl_f::append_line_durably(&dir, "{}"),
                Err(RunnerError::Io { operation: "open babl-f signal log for append", .. })
            ));

            let blocker = dir.join("blocker");
            fs::write(&blocker, b"x").ok()?;
            assert!(matches!(
                symbiote_babl_runner::babl_f::append_line_durably(
                    &blocker.join("child.jsonl"),
                    "{}"
                ),
                Err(RunnerError::Io { operation: "create babl-f signal log parent directory", .. })
            ));

            let nested = dir.join("sub").join("signals.jsonl");
            symbiote_babl_runner::babl_f::append_line_durably(&nested, "{\"seq\":1}").ok()?;
            let baseline = fs::read(&nested).ok()?;
            assert_eq!(baseline, b"{\"seq\":1}\n");

            let calls = Rc::new(Cell::new(0usize));
            let calls_ref = Rc::clone(&calls);
            let rolled_back = symbiote_runtime::sync_probe::with_sync(
                Rc::new(move |_| {
                    let n = calls_ref.get();
                    calls_ref.set(n + 1);
                    if n == 0 { Err(io::Error::other("append sync fail")) } else { Ok(()) }
                }),
                || symbiote_babl_runner::babl_f::append_line_durably(&nested, "{\"seq\":2}"),
            );
            assert!(matches!(
                rolled_back,
                Err(RunnerError::Io { operation: "sync babl-f signal log", ref detail })
                    if detail.contains("append sync fail")
            ));
            assert_eq!(calls.get(), 2);
            assert_eq!(fs::read(&nested).ok()?, baseline);

            let rollback_fail = symbiote_runtime::sync_probe::with_sync(
                Rc::new(|_| Err(io::Error::other("persistent sync fail"))),
                || symbiote_babl_runner::babl_f::append_line_durably(&nested, "{\"seq\":2}"),
            );
            assert!(matches!(
                rollback_fail,
                Err(RunnerError::Io { operation: "rollback babl-f signal log", ref detail })
                    if detail.contains("persistent sync fail")
                        && detail.contains("rollback to 10 bytes failed")
            ));
            assert_eq!(fs::read(&nested).ok()?, baseline);

            let lf =
                fs::OpenOptions::new().create(true).read(true).append(true).open(&nested).ok()?;
            let held = symbiote_babl_runner::lock_exclusive_file(lf, "hold babl_f lock").ok()?;
            assert!(matches!(
                symbiote_babl_runner::babl_f::append_line_durably(&nested, "{\"seq\":2}"),
                Err(RunnerError::SignalLogLocked { .. })
            ));
            drop(held);

            symbiote_babl_runner::babl_f::append_line_durably(&nested, "{\"seq\":2}").ok()?;
            assert_eq!(fs::read(&nested).ok()?, b"{\"seq\":1}\n{\"seq\":2}\n");

            // Torn trailing line on disk: failing sync during tail truncation fails closed.
            fs::write(&nested, b"{\"seq\":1}\n{\"torn\":true").ok()?;
            let torn_sync_err = symbiote_runtime::sync_probe::with_sync(
                Rc::new(|_| Err(io::Error::other("babl_f tail sync fail"))),
                || symbiote_babl_runner::babl_f::append_line_durably(&nested, "{\"seq\":2}"),
            );
            assert!(matches!(
                torn_sync_err,
                Err(RunnerError::Io {
                    operation: "truncate torn babl-f signal log tail",
                    ref detail,
                }) if detail.contains("babl_f tail sync fail")
            ));

            // Torn trailing line on disk (even complete JSON missing `\n`) is truncated before append.
            fs::write(&nested, b"{\"seq\":1}\n{\"unterminated\":true}").ok()?;
            symbiote_babl_runner::babl_f::append_line_durably(&nested, "{\"seq\":2}").ok()?;
            assert_eq!(fs::read(&nested).ok()?, b"{\"seq\":1}\n{\"seq\":2}\n");

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    /// Rule on the observation `7:<seq>`.
    fn ruling(
        log: &std::path::Path,
        preferences: Option<&std::path::Path>,
        seq: u64,
    ) -> Option<BablFDecideOptions> {
        let text = |path: &std::path::Path| path.to_string_lossy().into_owned();
        Some(BablFDecideOptions {
            repo_path: WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?,
            signal_log: Some(SignalLogPath::try_new(text(log)).ok()?),
            target_event: EventId::try_new(7, seq).ok()?,
            verdict: HumanVerdict::Rejected,
            rationale: RationaleText::try_new("because".to_owned()).ok()?,
            preferences: preferences.and_then(|path| PreferencesPath::try_new(text(path)).ok()),
            commit_oid: None,
            supersedes_rule: None,
            trade_off: None,
            retirement_gate: None,
            format: OutputFormat::Json,
        })
    }

    /// Someone rules while an earlier ruling still reads the preferences under the held writer lock.
    ///
    /// Bound to `spec/features/babl.feature` (`@BABL-28`).
    #[cfg(unix)]
    #[test]
    fn ruling_during_another_one_keeps_the_log_readable() {
        let dir = fresh_temp_dir("babl-two-rulings");
        let log = dir.join("signals.jsonl");
        fs::write(&log, LOG).expect("a log");
        // The first ruling reads its preferences from a pipe, so that this test holds it there
        // while it already holds the exclusive writer lock on the signal log.
        let (reader, mut writer) = std::io::pipe().expect("a pipe");
        let preferences = format!("/dev/fd/{}", reader.as_raw_fd());
        let first = ruling(&log, Some(preferences.as_ref()), 1).expect("options");
        let second = ruling(&log, None, 2).expect("options");
        let (first_res, second_res) = thread::scope(|scope| {
            let h1 = scope.spawn(move || {
                let res = execute_babl_f_decide(&first, &mut FakeProcessRunner::new());
                // Without a reader the write below ends, too.
                drop(reader);
                res
            });
            // This is more than a pipe holds, so that it ends only when the first ruling reads.
            drop(writer.write_all(&vec![b'\n'; 1 << 18]));
            let (done, is_done) = mpsc::channel::<()>();
            let h2 = scope.spawn(move || {
                let res = execute_babl_f_decide(&second, &mut FakeProcessRunner::new());
                drop(done);
                res
            });
            let _ = is_done.recv_timeout(Duration::from_secs(2));
            drop(writer);
            (h1.join().expect("first ruling thread"), h2.join().expect("second ruling thread"))
        });
        assert!(first_res.is_ok(), "first ruling should succeed: {first_res:?}");
        assert!(
            matches!(second_res, Err(RunnerError::SignalLogLocked { .. })),
            "contending ruling should fail closed with SignalLogLocked: {second_res:?}"
        );
        let text = fs::read_to_string(&log).expect("a log");
        drop(fs::remove_dir_all(&dir));
        let read = decode_babl_f_signal_log_str(&text);
        assert!(read.is_ok(), "two rulings spoiled the log: {read:?}");
        if let Ok((decoded, _)) = read {
            assert_eq!(decoded.len(), 3);
        }
    }
}

mod execute_babl_f_propose_with_fallback {
    #[cfg(unix)]
    use core::time::Duration;
    #[cfg(unix)]
    use std::io::Write as _;
    #[cfg(unix)]
    use std::os::fd::AsRawFd as _;
    #[cfg(unix)]
    use std::sync::mpsc;
    #[cfg(unix)]
    use std::thread;

    use super::*;
    use symbiote_babl_runner::RunnerError;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    fn opts(
        log: Option<SignalLogPath>,
        preferences: Option<PreferencesPath>,
        commit_oid: Option<GitOid>,
        record_mode: BablFRecordMode,
    ) -> Option<BablFProposeOptions> {
        Some(BablFProposeOptions {
            repo_path: WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?,
            signal_log: log,
            preferences,
            commit_oid,
            record_mode,
            format: OutputFormat::Json,
        })
    }

    #[test]
    fn covers_dry_run_and_append_resolution_and_lock_contention() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-propose-fb-a");
            let log_file = dir.join("signals.jsonl");
            let pref_file = dir.join("PREFERENCES.md");
            let empty_file = dir.join("empty.jsonl");
            fs::write(&log_file, LOG).ok()?;
            fs::write(&pref_file, "## L2\n- **Rule**\n  - `stratum`: L2\n").ok()?;
            fs::write(&empty_file, "").ok()?;
            let log_path = SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?;
            let pref_path =
                PreferencesPath::try_new(pref_file.to_string_lossy().into_owned()).ok()?;
            let empty_path =
                SignalLogPath::try_new(empty_file.to_string_lossy().into_owned()).ok()?;
            let absent_log =
                SignalLogPath::try_new(dir.join("absent.jsonl").to_string_lossy().into_owned())
                    .ok()?;
            let absent_pref =
                PreferencesPath::try_new(dir.join("absent.md").to_string_lossy().into_owned())
                    .ok()?;
            let mut runner = FakeProcessRunner::new();
            let fb = Some(FALLBACK_COMMIT_OID_HEX);
            let dry = BablFRecordMode::DryRun;
            let rec = BablFRecordMode::AppendToLog;

            for (sig, pref, mode, fallback) in [
                (None, None, dry, fb),
                (Some(absent_log.clone()), None, dry, fb),
                (Some(log_path.clone()), Some(absent_pref.clone()), dry, fb),
                (Some(empty_path.clone()), None, dry, None),
                (Some(absent_log), None, rec, fb),
                (Some(log_path.clone()), Some(absent_pref), rec, fb),
                (Some(empty_path), None, rec, None),
            ] {
                assert!(
                    execute_babl_f_propose_with_fallback(
                        &opts(sig, pref, None, mode)?,
                        &mut runner,
                        fallback,
                    )
                    .is_err()
                );
            }

            let lf = fs::OpenOptions::new().read(true).append(true).open(&log_file).ok()?;
            let held = symbiote_babl_runner::lock_exclusive_file(lf, "hold propose lock").ok()?;
            let dry_while_locked = execute_babl_f_propose_with_fallback(
                &opts(Some(log_path.clone()), Some(pref_path.clone()), None, dry)?,
                &mut runner,
                fb,
            )
            .ok()?;
            assert_eq!(dry_while_locked.recorded_event_ids.len(), 0);
            assert_ne!(dry_while_locked.plan.proposals.len(), 0);
            let rep_while_locked = execute_babl_f_report(
                &BablFReportOptions {
                    repo_path: WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?,
                    signal_log: Some(log_path.clone()),
                    preferences: Some(pref_path),
                    format: OutputFormat::Json,
                },
                &mut runner,
            )
            .ok()?;
            assert_eq!(rep_while_locked.report.total_events, 2);
            assert!(matches!(
                execute_babl_f_propose_with_fallback(
                    &opts(Some(log_path), None, None, rec)?,
                    &mut runner,
                    fb,
                ),
                Err(RunnerError::SignalLogLocked { .. })
            ));
            drop(held);
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_torn_tail_repair_noop_deferral_sync_and_overflow() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-propose-fb-b");
            let log_file = dir.join("signals.jsonl");
            let pref_file = dir.join("PREFERENCES.md");
            fs::write(&log_file, LOG).ok()?;
            fs::write(&pref_file, "## L2\n- **Rule**\n  - `stratum`: L2\n").ok()?;
            let log_path = SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?;
            let pref_path =
                PreferencesPath::try_new(pref_file.to_string_lossy().into_owned()).ok()?;
            let mut runner = FakeProcessRunner::new();

            let mut with_torn = fs::read(&log_file).ok()?;
            with_torn.extend_from_slice(b"{\"torn\":true");
            fs::write(&log_file, &with_torn).ok()?;
            let tail_sync_err = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(|_| Err(std::io::Error::other("propose tail sync fail"))),
                || {
                    execute_babl_f_propose_with_fallback(
                        &opts(
                            Some(log_path.clone()),
                            Some(pref_path.clone()),
                            sample_oid(),
                            BablFRecordMode::AppendToLog,
                        )
                        .expect("opts"),
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    )
                },
            );
            assert!(matches!(
                tail_sync_err,
                Err(RunnerError::Io { operation: "truncate torn babl-f signal log tail", .. })
            ));

            // Re-seed torn tail (previous call truncated before sync failed) and verify clean repair.
            fs::write(&log_file, &with_torn).ok()?;
            let recorded = execute_babl_f_propose_with_fallback(
                &opts(
                    Some(log_path.clone()),
                    Some(pref_path.clone()),
                    sample_oid(),
                    BablFRecordMode::AppendToLog,
                )?,
                &mut runner,
                Some(FALLBACK_COMMIT_OID_HEX),
            )
            .ok()?;
            assert_eq!(recorded.record_mode, BablFRecordMode::AppendToLog);
            assert_ne!(recorded.recorded_event_ids.len(), 0);

            let mut noop_torn = fs::read(&log_file).ok()?;
            noop_torn.extend_from_slice(b"{\"noop_torn\":true");
            fs::write(&log_file, &noop_torn).ok()?;
            let again = execute_babl_f_propose_with_fallback(
                &opts(Some(log_path), Some(pref_path), sample_oid(), BablFRecordMode::AppendToLog)?,
                &mut runner,
                Some(FALLBACK_COMMIT_OID_HEX),
            )
            .ok()?;
            assert_eq!(again.recorded_event_ids.len(), 0);
            assert_eq!(fs::read(&log_file).ok()?, noop_torn);
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_append_sync_overflow_and_corrupt_log_errors() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-propose-fb-c");
            let mut runner = FakeProcessRunner::new();
            let sync_file = dir.join("sync.jsonl");
            fs::write(&sync_file, LOG).ok()?;
            let sync_path =
                SignalLogPath::try_new(sync_file.to_string_lossy().into_owned()).ok()?;
            let append_sync_err = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(|_| Err(std::io::Error::other("propose append sync fail"))),
                || {
                    execute_babl_f_propose_with_fallback(
                        &opts(Some(sync_path), None, None, BablFRecordMode::AppendToLog)
                            .expect("opts"),
                        &mut runner,
                        Some(FALLBACK_COMMIT_OID_HEX),
                    )
                },
            );
            assert!(append_sync_err.is_err());

            let ov_file = dir.join("ov13.jsonl");
            let max_13 = sample_jsonl_line(
                EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, i64::MAX as u64).ok()?,
                sample_observation(
                    SignalSource::SoftLimit,
                    WorkStratum::L2,
                    "max 13",
                    Some(PreventionLayer::Evaluation),
                    None,
                )?,
            )?;
            fs::write(&ov_file, format!("{max_13}\n")).ok()?;
            let ov_path = SignalLogPath::try_new(ov_file.to_string_lossy().into_owned()).ok()?;
            assert!(
                execute_babl_f_propose_with_fallback(
                    &opts(Some(ov_path), None, None, BablFRecordMode::AppendToLog)?,
                    &mut runner,
                    Some(FALLBACK_COMMIT_OID_HEX),
                )
                .is_err()
            );

            let corrupt_file = dir.join("corrupt.jsonl");
            fs::write(&corrupt_file, "{bad}\n").ok()?;
            let corrupt_path =
                SignalLogPath::try_new(corrupt_file.to_string_lossy().into_owned()).ok()?;
            assert!(
                execute_babl_f_propose_with_fallback(
                    &opts(Some(corrupt_path), None, None, BablFRecordMode::AppendToLog)?,
                    &mut runner,
                    Some(FALLBACK_COMMIT_OID_HEX),
                )
                .is_err()
            );

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// Two concurrent recording `propose` commands never assign duplicate proposal `EventId`s,
    /// while read-only `report` and `propose --dry-run` still succeed concurrently.
    ///
    /// Bound to `spec/features/babl.feature` (`@BABL-28`).
    #[cfg(unix)]
    #[test]
    fn proposal_during_another_one_keeps_the_log_readable() {
        let dir = fresh_temp_dir("babl-two-proposals");
        let log = dir.join("signals.jsonl");
        fs::write(&log, LOG).expect("a log");
        let log_path = SignalLogPath::try_new(log.to_string_lossy().into_owned()).expect("log");
        let (reader, mut writer) = std::io::pipe().expect("a pipe");
        let pref_pipe =
            PreferencesPath::try_new(format!("/dev/fd/{}", reader.as_raw_fd())).expect("pipe pref");
        let first =
            opts(Some(log_path.clone()), Some(pref_pipe), None, BablFRecordMode::AppendToLog)
                .expect("first");
        let second =
            opts(Some(log_path.clone()), None, None, BablFRecordMode::AppendToLog).expect("second");
        let dry = opts(Some(log_path.clone()), None, None, BablFRecordMode::DryRun).expect("dry");
        let rep = BablFReportOptions {
            repo_path: WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).expect("repo"),
            signal_log: Some(log_path),
            preferences: None,
            format: OutputFormat::Json,
        };
        let (first_res, second_res, dry_res, rep_res) = thread::scope(|scope| {
            let h1 = scope.spawn(move || {
                let res = execute_babl_f_propose_with_fallback(
                    &first,
                    &mut FakeProcessRunner::new(),
                    Some(FALLBACK_COMMIT_OID_HEX),
                );
                drop(reader);
                res
            });
            drop(writer.write_all(&vec![b'\n'; 1 << 18]));
            let (done, is_done) = mpsc::channel::<()>();
            let h2 = scope.spawn(move || {
                let s = execute_babl_f_propose_with_fallback(
                    &second,
                    &mut FakeProcessRunner::new(),
                    Some(FALLBACK_COMMIT_OID_HEX),
                );
                let d = execute_babl_f_propose_with_fallback(
                    &dry,
                    &mut FakeProcessRunner::new(),
                    Some(FALLBACK_COMMIT_OID_HEX),
                );
                let r = execute_babl_f_report(&rep, &mut FakeProcessRunner::new());
                drop(done);
                (s, d, r)
            });
            let _ = is_done.recv_timeout(Duration::from_secs(2));
            drop(writer);
            let (s, d, r) = h2.join().expect("second proposal thread");
            (h1.join().expect("first proposal thread"), s, d, r)
        });
        assert!(first_res.is_ok(), "first propose should succeed: {first_res:?}");
        assert!(
            matches!(second_res, Err(RunnerError::SignalLogLocked { .. })),
            "contending propose should fail closed with SignalLogLocked: {second_res:?}"
        );
        assert!(dry_res.is_ok(), "dry-run propose should succeed while locked: {dry_res:?}");
        assert!(rep_res.is_ok(), "report should succeed while locked: {rep_res:?}");

        let text = fs::read_to_string(&log).expect("a log");
        drop(fs::remove_dir_all(&dir));
        let decoded = decode_babl_f_signal_log_str(&text);
        assert!(decoded.is_ok(), "two proposals spoiled the log: {decoded:?}");
        if let Ok((sig_log, _)) = decoded {
            assert!(sig_log.len() >= 3);
        }
    }

    fn bt_line(seq: u64, rule: &RuleId, digest: &str) -> Option<String> {
        let obs = sample_observation(
            SignalSource::StaticVerify,
            WorkStratum::L2,
            &format!(
                "ToolCandidateBacktested: kind=ast_grep_rule verdict=clean_catch candidate_digest={digest}"
            ),
            Some(PreventionLayer::DeterministicTool),
            Some(ReproWitness::HistoricalBacktest {
                fix_commit: sample_oid()?,
                pre_fix_caught: true,
                post_fix_false_positives: 0,
                detector_rule: rule.clone(),
            }),
        )?;
        sample_jsonl_line(EventId::try_new(15, seq).ok()?, obs)
    }

    fn record_ruling(
        repo: &WatchRepoPath,
        log_path: &SignalLogPath,
        target_event: EventId,
        verdict: HumanVerdict,
        why: &str,
        runner: &mut FakeProcessRunner,
    ) -> Option<()> {
        drop(
            execute_babl_f_decide(
                &BablFDecideOptions {
                    repo_path: repo.clone(),
                    signal_log: Some(log_path.clone()),
                    target_event,
                    verdict,
                    rationale: RationaleText::try_new(why.to_owned()).ok()?,
                    preferences: None,
                    commit_oid: sample_oid(),
                    supersedes_rule: None,
                    trade_off: None,
                    retirement_gate: None,
                    format: OutputFormat::Json,
                },
                runner,
            )
            .ok()?,
        );
        Some(())
    }

    #[test]
    fn records_distinct_candidates_and_reproposes_after_rejection_and_new_backtest() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("symbiote-unit-babl-f-bt-prop");
            let log_file = dir.join("babl.jsonl");
            let log_path = SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?;
            let repo = WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?;
            let mut runner = FakeProcessRunner::new();

            let r_a = RuleId::try_new("backtest:ast_grep_rule:cand-a-1111111111111111".to_owned())
                .ok()?;
            let r_b = RuleId::try_new("backtest:ast_grep_rule:cand-b-2222222222222222".to_owned())
                .ok()?;

            fs::write(&log_file, format!("{}\n", bt_line(1, &r_a, "1111111111111111")?)).ok()?;
            let prop_opts = BablFProposeOptions {
                repo_path: repo.clone(),
                signal_log: Some(log_path.clone()),
                preferences: None,
                commit_oid: sample_oid(),
                record_mode: BablFRecordMode::AppendToLog,
                format: OutputFormat::Json,
            };
            let first = execute_babl_f_propose_with_fallback(
                &prop_opts,
                &mut runner,
                Some(FALLBACK_COMMIT_OID_HEX),
            )
            .ok()?;
            assert!(first.plan.proposals.iter().any(|p| p.proposal.rule_id() == &r_a));
            assert_eq!(first.recorded_event_ids.len(), 2);

            let dup = execute_babl_f_propose_with_fallback(
                &prop_opts,
                &mut runner,
                Some(FALLBACK_COMMIT_OID_HEX),
            )
            .ok()?;
            assert_eq!(dup.recorded_event_ids, Vec::<EventId>::new());

            let (log_after_first, _) =
                decode_babl_f_signal_log_str(&fs::read_to_string(&log_file).ok()?).ok()?;
            let prop_a_id =
                log_after_first.accepted().iter().find_map(|acc| match acc.payload().body() {
                    SignalBody::Proposal(p) if p.rule_id() == &r_a => Some(acc.id()),
                    _ => None,
                })?;
            record_ruling(
                &repo,
                &log_path,
                prop_a_id,
                HumanVerdict::Rejected,
                "rejected",
                &mut runner,
            )?;
            record_ruling(
                &repo,
                &log_path,
                EventId::try_new(15, 1).ok()?,
                HumanVerdict::Contested,
                "unrelated contest",
                &mut runner,
            )?;

            assert_eq!(
                execute_babl_f_propose_with_fallback(
                    &prop_opts,
                    &mut runner,
                    Some(FALLBACK_COMMIT_OID_HEX),
                )
                .ok()?
                .recorded_event_ids,
                Vec::<EventId>::new()
            );
            append_line_durably(&log_file, &bt_line(2, &r_b, "2222222222222222")?).ok()?;
            append_line_durably(&log_file, &bt_line(3, &r_a, "1111111111111111")?).ok()?;

            let second = execute_babl_f_propose_with_fallback(
                &prop_opts,
                &mut runner,
                Some(FALLBACK_COMMIT_OID_HEX),
            )
            .ok()?;
            assert_eq!(second.recorded_event_ids.len(), 2);
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod execute_babl_f_decide {
    use super::*;
    use symbiote_babl_runner::RunnerError;

    const LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    fn opts(
        log: Option<SignalLogPath>,
        target_event: EventId,
        verdict: HumanVerdict,
        preferences: Option<PreferencesPath>,
    ) -> Option<BablFDecideOptions> {
        Some(BablFDecideOptions {
            repo_path: WatchRepoPath::try_new(DEFAULT_WATCH_REPO.to_owned()).ok()?,
            signal_log: log,
            target_event,
            verdict,
            rationale: RationaleText::try_new("decide rationale".to_owned()).ok()?,
            preferences,
            commit_oid: None,
            supersedes_rule: None,
            trade_off: None,
            retirement_gate: None,
            format: OutputFormat::Json,
        })
    }

    #[test]
    fn covers_locked_contention_and_refused_torn_tail_deferral() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-decide-err");
            let log_file = dir.join("signals.jsonl");
            fs::write(&log_file, LOG).ok()?;
            let log_path = SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?;
            let absent_log =
                SignalLogPath::try_new(dir.join("absent.jsonl").to_string_lossy().into_owned())
                    .ok()?;
            let absent_pref =
                PreferencesPath::try_new(dir.join("absent.md").to_string_lossy().into_owned())
                    .ok()?;
            let target_1 = EventId::try_new(7, 1).ok()?;
            let unknown_target = EventId::try_new(99, 99).ok()?;
            let mut runner = FakeProcessRunner::new();

            assert!(
                execute_babl_f_decide(
                    &opts(None, target_1, HumanVerdict::Deferred, None)?,
                    &mut runner,
                )
                .is_err()
            );
            assert!(
                execute_babl_f_decide(
                    &opts(Some(absent_log), target_1, HumanVerdict::Deferred, None)?,
                    &mut runner,
                )
                .is_err()
            );

            let corrupt_file = dir.join("corrupt.jsonl");
            fs::write(&corrupt_file, "{bad}\n").ok()?;
            let corrupt_path =
                SignalLogPath::try_new(corrupt_file.to_string_lossy().into_owned()).ok()?;
            assert!(
                execute_babl_f_decide(
                    &opts(Some(corrupt_path), target_1, HumanVerdict::Deferred, None)?,
                    &mut runner,
                )
                .is_err()
            );

            let lf = fs::OpenOptions::new().read(true).append(true).open(&log_file).ok()?;
            let held = symbiote_babl_runner::lock_exclusive_file(lf, "hold decide lock").ok()?;
            assert!(matches!(
                execute_babl_f_decide(
                    &opts(Some(log_path.clone()), target_1, HumanVerdict::Deferred, None)?,
                    &mut runner,
                ),
                Err(RunnerError::SignalLogLocked { .. })
            ));
            drop(held);

            let mut torn_bytes = fs::read(&log_file).ok()?;
            torn_bytes.extend_from_slice(b"{\"torn\":true");
            fs::write(&log_file, &torn_bytes).ok()?;

            let mut bad_trade =
                opts(Some(log_path.clone()), target_1, HumanVerdict::Deferred, None)?;
            bad_trade.trade_off = Some(BablFTradeOffInput {
                winning_rule: RuleId::try_new("local:same".to_owned()).ok()?,
                yielding_rule: RuleId::try_new("local:same".to_owned()).ok()?,
                why: RationaleText::try_new("why".to_owned()).ok()?,
                context: RationaleText::try_new("ctx".to_owned()).ok()?,
            });
            for bad in [
                opts(Some(log_path.clone()), target_1, HumanVerdict::Deferred, Some(absent_pref))?,
                opts(Some(log_path.clone()), unknown_target, HumanVerdict::Deferred, None)?,
                bad_trade,
                opts(Some(log_path), target_1, HumanVerdict::Accepted, None)?,
            ] {
                assert!(execute_babl_f_decide(&bad, &mut runner).is_err());
                assert_eq!(fs::read(&log_file).ok()?, torn_bytes);
            }

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn covers_torn_tail_repair_sync_rollback_happy_path_and_overflow() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("rti-decide-ok");
            let log_file = dir.join("signals.jsonl");
            let pref_file = dir.join("PREFERENCES.md");
            let mut with_torn = LOG.as_bytes().to_vec();
            with_torn.extend_from_slice(b"{\"torn\":true");
            fs::write(&log_file, &with_torn).ok()?;
            fs::write(
                &pref_file,
                concat!(
                    "## L2\n",
                    "- **New**\n  - `id`: `local:new`\n  - `stratum`: L2\n  - `layer`: `boundary_proof`\n",
                    "- **Old**\n  - `id`: `local:old`\n  - `stratum`: L2\n  - `layer`: `guidance`\n",
                ),
            )
            .ok()?;
            let log_path = SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?;
            let pref_path =
                PreferencesPath::try_new(pref_file.to_string_lossy().into_owned()).ok()?;
            let target_1 = EventId::try_new(7, 1).ok()?;
            let target_2 = EventId::try_new(7, 2).ok()?;
            let mut runner = FakeProcessRunner::new();

            let tail_err = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(|_| Err(std::io::Error::other("decide tail sync fail"))),
                || {
                    execute_babl_f_decide(
                        &opts(Some(log_path.clone()), target_1, HumanVerdict::Rejected, None)
                            .expect("opts"),
                        &mut runner,
                    )
                },
            );
            assert!(matches!(
                tail_err,
                Err(RunnerError::Io { operation: "truncate torn babl-f signal log tail", .. })
            ));

            // Re-seed torn tail (previous call truncated before sync failed) and verify clean repair.
            fs::write(&log_file, &with_torn).ok()?;
            let mut ok_opts = opts(
                Some(log_path.clone()),
                target_1,
                HumanVerdict::Rejected,
                Some(pref_path.clone()),
            )?;
            ok_opts.commit_oid = sample_oid();
            ok_opts.trade_off = Some(BablFTradeOffInput {
                winning_rule: RuleId::try_new("local:new".to_owned()).ok()?,
                yielding_rule: RuleId::try_new("local:old".to_owned()).ok()?,
                why: RationaleText::try_new("proof beats prose".to_owned()).ok()?,
                context: RationaleText::try_new("L2".to_owned()).ok()?,
            });
            let out1 = execute_babl_f_decide(&ok_opts, &mut runner).ok()?;
            assert_eq!(out1.event_id, EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, 1).ok()?);
            assert_eq!(out1.resulting_status, ClaimStatus::Rejected);

            let sync_err = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(|_| Err(std::io::Error::other("decide sync fail"))),
                || {
                    execute_babl_f_decide(
                        &opts(Some(log_path.clone()), target_2, HumanVerdict::Deferred, None)
                            .expect("opts"),
                        &mut runner,
                    )
                },
            );
            assert!(sync_err.is_err());

            let out2 = execute_babl_f_decide(
                &opts(Some(log_path), target_2, HumanVerdict::Deferred, Some(pref_path))?,
                &mut runner,
            )
            .ok()?;
            assert_eq!(out2.event_id, EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, 2).ok()?);
            let decoded =
                decode_babl_f_signal_log_str(&fs::read_to_string(&log_file).ok()?).ok()?;
            assert_eq!(decoded.0.len(), 4);

            let ov_file = dir.join("ov14.jsonl");
            let max_id = EventId::try_new(BABLF_HUMAN_RULING_PRODUCER_ID, i64::MAX as u64).ok()?;
            let max_14 = sample_jsonl_line(
                max_id,
                sample_observation(
                    SignalSource::SoftLimit,
                    WorkStratum::L2,
                    "max 14",
                    Some(PreventionLayer::Evaluation),
                    None,
                )?,
            )?;
            fs::write(&ov_file, format!("{max_14}\n")).ok()?;
            let ov_path = SignalLogPath::try_new(ov_file.to_string_lossy().into_owned()).ok()?;
            let overflow_opts = opts(Some(ov_path), max_id, HumanVerdict::Deferred, None)?;
            assert!(execute_babl_f_decide(&overflow_opts, &mut runner).is_err());

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    /// A ruling whose texts are each within their limit must not make the log unreadable.
    ///
    /// Known flaw: `T-BUG-DECIDE-WRITES-LINE-TOO-LONG-TO-READ`. Remove `should_panic` with the
    /// fix. The fix may refuse the ruling, or write it so that the log can be read again.
    #[test]
    #[should_panic(expected = "the log must stay readable after a long ruling")]
    fn long_ruling_leaves_the_log_readable() {
        let checked = (|| -> Option<Result<usize, RunnerError>> {
            let dir = fresh_temp_dir("symbiote-unit-decide-long");
            let log_file = dir.join("signals.jsonl");
            fs::write(&log_file, LOG).ok()?;
            let log_path = SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?;
            // JSON writes each of these characters with six bytes.
            let text = || RationaleText::try_new("\u{1b}".repeat(4_096)).ok();
            let target = EventId::try_new(7, 1).ok()?;
            let mut long = opts(Some(log_path), target, HumanVerdict::Deferred, None)?;
            long.rationale = text()?;
            long.trade_off = Some(BablFTradeOffInput {
                winning_rule: RuleId::try_new("local:new-rule".to_owned()).ok()?,
                yielding_rule: RuleId::try_new("local:old-rule".to_owned()).ok()?,
                why: text()?,
                context: text()?,
            });
            let ruled = execute_babl_f_decide(&long, &mut FakeProcessRunner::new());
            let content = fs::read_to_string(&log_file).ok()?;
            if ruled.is_err() {
                assert_eq!(content, LOG, "a refused ruling must not change the log");
                // Only the length may be the reason: the same ruling with short texts is fine.
                let short = RationaleText::try_new("short".to_owned()).ok()?;
                long.rationale = short.clone();
                if let Some(study) = &mut long.trade_off {
                    study.why = short.clone();
                    study.context = short;
                }
                drop(execute_babl_f_decide(&long, &mut FakeProcessRunner::new()).ok()?);
            }
            drop(fs::remove_dir_all(&dir));
            Some(decode_babl_f_signal_log_str(&content).map(|(log, _)| log.len()))
        })();
        assert!(checked.is_some(), "the setup of the long ruling failed");
        assert!(
            matches!(checked, Some(Ok(_))),
            "the log must stay readable after a long ruling: {checked:?}"
        );
    }
}

mod load_babl_f_signal_log_file {
    use std::path::Path;

    use super::*;
    use symbiote_babl_runner::RunnerError;

    const WATCH_LOG: &str =
        include_str!("../../../../apps/symbiote/tests/fixtures/watch_signal_log_v1.jsonl");

    /// Bound to `spec/features/babl.feature` (`@BABL-26`).
    #[test]
    fn enforces_missing_policy_ignores_torn_tail_readonly_and_refuses_damaged_complete_lines() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("symbiote-unit-babl-f-load-file");
            let missing = dir.join("missing.jsonl");

            // Missing file allowed when `allow_missing == true`, refused when `false`.
            let (empty_log, empty_heads) =
                symbiote_babl_runner::load_babl_f_signal_log_file(&missing, true).ok()?;
            assert_eq!(empty_log.len(), 0);
            assert_eq!(empty_heads.len(), 0);
            assert!(matches!(
                symbiote_babl_runner::load_babl_f_signal_log_file(&missing, false),
                Err(RunnerError::Io { operation: "read babl-f signal log", .. })
            ));
            assert!(matches!(
                symbiote_babl_runner::load_babl_f_signal_log_file(&dir, true),
                Err(RunnerError::Io { operation: "read babl-f signal log", .. })
            ));

            // Torn partial line & complete JSON missing `\n` are ignored read-only without mutating disk.
            let log_path = dir.join("signals.jsonl");
            let torn = &WATCH_LOG[..WATCH_LOG.len() - 20];
            fs::write(&log_path, torn).ok()?;
            let (torn_log, torn_heads) =
                symbiote_babl_runner::load_babl_f_signal_log_file(&log_path, false).ok()?;
            assert_eq!(torn_log.len(), 1);
            assert_eq!(torn_heads.len(), 1);
            assert_eq!(fs::read(&log_path).ok()?, torn.as_bytes());

            let no_nl = WATCH_LOG.trim_end();
            fs::write(&log_path, no_nl).ok()?;
            let (no_nl_log, _) =
                symbiote_babl_runner::load_babl_f_signal_log_file(&log_path, true).ok()?;
            assert_eq!(no_nl_log.len(), 1);
            assert_eq!(fs::read(&log_path).ok()?, no_nl.as_bytes());

            // Invalid UTF-8 in committed `\n`-terminated line fails closed.
            fs::write(&log_path, b"\xff\xfe\n").ok()?;
            assert!(matches!(
                symbiote_babl_runner::load_babl_f_signal_log_file(&log_path, false),
                Err(RunnerError::InvalidConfig { field: "signal_log", .. })
            ));

            // Damaged JSON in `\n`-terminated line fails closed.
            let first = WATCH_LOG.lines().next()?;
            fs::write(&log_path, format!("{first}\n{{damaged}}\n")).ok()?;
            assert!(matches!(
                symbiote_babl_runner::load_babl_f_signal_log_file(Path::new(&log_path), false),
                Err(RunnerError::InvalidConfig { field: "signal_log", .. })
            ));

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod decode_signal_line {
    use super::*;

    #[test]
    fn decodes_babl_watch_and_bare_review_lines_and_fails_closed() {
        let checked = (|| -> Option<()> {
            let ev_babl = sample_observation(
                SignalSource::SoftLimit,
                WorkStratum::L2,
                "babl record",
                Some(PreventionLayer::Evaluation),
                None,
            )?;
            let ev_watch = sample_observation(
                SignalSource::StaticVerify,
                WorkStratum::L3,
                "watch record",
                Some(PreventionLayer::DeterministicTool),
                None,
            )?;
            let ev_review = sample_observation(
                SignalSource::CrossReview,
                WorkStratum::L3,
                "bare review event",
                Some(PreventionLayer::Guidance),
                None,
            )?;

            let id_babl = EventId::try_new(10, 1).ok()?;
            let id_watch = EventId::try_new(7, 2).ok()?;
            let line_babl = sample_jsonl_line(id_babl, ev_babl.clone())?;
            let line_watch = serde_json::to_string(&WatchSignalLogRecord {
                format_version: WatchLogFormatVersion::CURRENT,
                event_id: id_watch,
                event: ev_watch.clone(),
                seed_window: None,
                coverage_reading: None,
            })
            .ok()?;
            let line_review = serde_json::to_string(&ev_review).ok()?;

            let mut import_seq = 1u64;
            let decoded_babl = decode_signal_line(&line_babl, 1, &mut import_seq).ok()?;
            assert_eq!(decoded_babl, (id_babl, Some(0), ev_babl));
            assert_eq!(import_seq, 1);

            let decoded_watch = decode_signal_line(&line_watch, 2, &mut import_seq).ok()?;
            assert_eq!(decoded_watch, (id_watch, None, ev_watch));
            assert_eq!(import_seq, 1);

            let decoded_review_1 = decode_signal_line(&line_review, 3, &mut import_seq).ok()?;
            let expected_imp_1 = EventId::try_new(BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, 1).ok()?;
            assert_eq!(decoded_review_1, (expected_imp_1, None, ev_review.clone()));
            assert_eq!(import_seq, 2);

            let decoded_review_2 = decode_signal_line(&line_review, 4, &mut import_seq).ok()?;
            let expected_imp_2 = EventId::try_new(BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, 2).ok()?;
            assert_eq!(decoded_review_2, (expected_imp_2, None, ev_review));
            assert_eq!(import_seq, 3);

            let mut overflow_seq = (i64::MAX as u64) + 1;
            let overflow_err = decode_signal_line(&line_review, 5, &mut overflow_seq).err()?;
            assert!(overflow_err.to_string().contains("line 5"));

            let malformed_err =
                decode_signal_line("{\"unknown\":true}", 6, &mut import_seq).err()?;
            assert!(malformed_err.to_string().contains("line 6"));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod decode_babl_f_signal_log_str {
    use super::*;

    #[test]
    fn replays_all_formats_checks_depth_and_enforces_line_and_causal_bounds() {
        let checked = (|| -> Option<()> {
            let ev_watch = sample_observation(
                SignalSource::StaticVerify,
                WorkStratum::L3,
                "watch obs",
                Some(PreventionLayer::DeterministicTool),
                None,
            )?;
            let ev_babl = sample_observation(
                SignalSource::SoftLimit,
                WorkStratum::L2,
                "babl obs",
                Some(PreventionLayer::Evaluation),
                None,
            )?;
            let ev_review = sample_observation(
                SignalSource::CrossReview,
                WorkStratum::L3,
                "review obs",
                Some(PreventionLayer::Guidance),
                None,
            )?;
            let id_watch = EventId::try_new(7, 1).ok()?;
            let id_babl = EventId::try_new(10, 1).ok()?;
            let line_watch = serde_json::to_string(&WatchSignalLogRecord {
                format_version: WatchLogFormatVersion::CURRENT,
                event_id: id_watch,
                event: ev_watch,
                seed_window: None,
                coverage_reading: None,
            })
            .ok()?;
            let line_babl = sample_jsonl_line(id_babl, ev_babl)?;
            let line_review = serde_json::to_string(&ev_review).ok()?;

            let mut padded_watch = line_watch.clone();
            let pad_needed = symbiote_runtime::MAX_BABL_SIGNAL_LINE_BYTES - padded_watch.len();
            padded_watch.push_str(&" ".repeat(pad_needed));
            assert_eq!(padded_watch.len(), symbiote_runtime::MAX_BABL_SIGNAL_LINE_BYTES);

            let content = format!("\n  \n{padded_watch}\n{line_babl}\n{line_review}\n");
            let (log, heads) = decode_babl_f_signal_log_str(&content).ok()?;
            assert_eq!(log.len(), 3);
            assert_eq!(heads.get(&7), Some(&(1, id_watch)));
            assert_eq!(heads.get(&10), Some(&(1, id_babl)));
            let expected_imp = EventId::try_new(BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID, 1).ok()?;
            assert_eq!(heads.get(&BABLF_CROSS_REVIEW_IMPORT_PRODUCER_ID), Some(&(1, expected_imp)));

            let overlong = format!("{padded_watch} ");
            assert_eq!(overlong.len(), symbiote_runtime::MAX_BABL_SIGNAL_LINE_BYTES + 1);
            let overlong_err = decode_babl_f_signal_log_str(&overlong).err()?;
            assert!(overlong_err.to_string().contains("line 1"));

            let dup_err =
                decode_babl_f_signal_log_str(&format!("{line_babl}\n{line_babl}\n")).err()?;
            assert!(dup_err.to_string().contains("line 2"));

            let rec: BablSignalLogRecord = serde_json::from_str(&line_babl).ok()?;
            let bad_depth = serde_json::json!({
                "format_version": 1,
                "event_id": rec.event_id(),
                "depth": 4,
                "event": rec.event(),
            })
            .to_string();
            let depth_err =
                decode_babl_f_signal_log_str(&format!("{line_watch}\n{bad_depth}\n")).err()?;
            assert!(depth_err.to_string().contains("line 2"));
            assert!(depth_err.to_string().contains("depth mismatch"));

            let bad_json_err =
                decode_babl_f_signal_log_str(&format!("{line_watch}\n{{bad}}\n")).err()?;
            assert!(bad_json_err.to_string().contains("line 2"));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}

mod parse_babl_f_preferences_markdown {
    use symbiote_babl::PreferenceRule;
    use symbiote_babl_runner::RunnerError;

    use super::parse_babl_f_preferences_markdown;

    fn read(entry: &str) -> Result<Vec<PreferenceRule>, RunnerError> {
        parse_babl_f_preferences_markdown(&format!("## Rules\n\n{entry}"))
    }

    /// Known flaw: `T-BUG-BABL-F-MISREADS-WRAPPED-PREFERENCES`. Remove `should_panic` with the
    /// fix.
    #[test]
    #[should_panic(expected = "a line break in the title changes the rule")]
    fn reads_a_title_on_two_lines_as_one_title() {
        let titled = |gap: &str| {
            read(&format!("- **Prefer strict{gap}types:** Use them.\n    - `stratum`: `L2`.\n"))
        };
        let on_one_line = titled(" ");
        assert_eq!(on_one_line.as_ref().map(Vec::len), Ok(1), "the setup is wrong");
        assert_eq!(titled("\n    "), on_one_line, "a line break in the title changes the rule");
    }

    /// Known flaw: `T-BUG-BABL-F-MISREADS-WRAPPED-PREFERENCES`. Remove `should_panic` with the
    /// fix.
    #[test]
    #[should_panic(expected = "a line break in the owner changes the layer")]
    fn reads_an_owner_on_two_lines_as_one_owner() {
        let owned = |gap: &str| {
            read(&format!(
                "- **Docs:** Keep them.\n    - `stratum`: `L4`.\n    \
                 - `enforcement_owner`: `prose/rubric` and{gap}`xtask verify` (`active`).\n"
            ))
        };
        let on_one_line = owned(" ");
        assert_eq!(on_one_line.as_ref().map(Vec::len), Ok(1), "the setup is wrong");
        assert_eq!(owned("\n      "), on_one_line, "a line break in the owner changes the layer");
    }

    /// Known flaw: `T-BUG-BABL-F-MISREADS-WRAPPED-PREFERENCES`. Remove `should_panic` with the
    /// fix.
    #[test]
    #[should_panic(expected = "the kind of fence changes the preferences")]
    fn reads_no_preference_from_a_code_block() {
        let fenced = |fence: &str| {
            read(&format!(
                "- **One:** Use it.\n    - `stratum`: `L1`.\n\n{fence}\n- an example\n{fence}\n"
            ))
        };
        let plain = fenced("```");
        assert_eq!(plain.as_ref().map(Vec::len), Ok(1), "the setup is wrong");
        assert_eq!(fenced("~~~"), plain, "the kind of fence changes the preferences");
    }
}

mod execute_babl_f_with_ports_and_interrupt {
    use core::num::NonZeroU32;
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::collections::VecDeque;
    use std::fs;

    use symbiote_adapter_cli::{
        ChildEnvPolicy, CliTimeoutSecs, CommandSpec, ProcessError, ProcessExit, ProcessFailure,
        ProcessOutput, ProcessRunner,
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
    use symbiote_babl_runner::backtest::{
        BablFBacktestOptions, DEFAULT_BACKTEST_TIMEOUT_SECS, DraftBranchName,
    };
    use symbiote_babl_runner::error::RunnerError;
    use symbiote_babl_runner::review::SignalLogPath;
    use symbiote_babl_runner::types::{OutputFormat, PlanPath};
    use symbiote_babl_runner::watch::{WatchRepoPath, WatchScratchDir};
    use symbiote_event_log::EventId;
    use symbiote_runtime::{ManualClock, ManualTempIdPort, encode_babl_signal_record};

    use super::{fresh_temp_dir, sample_observation, sample_oid};

    enum CancellableStep {
        Output(ProcessOutput),
        Error(ProcessError),
        Cancel,
        SetInterruptAndOutput(ProcessOutput),
        EnvOutput(ProcessOutput),
        EnvCancel,
    }

    struct InterruptRunner {
        steps: VecDeque<CancellableStep>,
        recorded: Vec<CommandSpec>,
        uncancellable_calls: usize,
        interrupt_on_uncancellable_call: Option<(usize, std::sync::Arc<AtomicBool>)>,
    }

    impl InterruptRunner {
        fn new(steps: Vec<CancellableStep>) -> Self {
            Self {
                steps: steps.into(),
                recorded: Vec::new(),
                uncancellable_calls: 0,
                interrupt_on_uncancellable_call: None,
            }
        }
    }

    impl ProcessRunner for InterruptRunner {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.recorded.push(spec.clone());
            self.uncancellable_calls += 1;
            if let Some((target, ref flag)) = self.interrupt_on_uncancellable_call
                && self.uncancellable_calls == target
            {
                flag.store(true, Ordering::Release);
            }
            if spec.args.as_slice().get(2..).is_some_and(|rest| {
                rest.iter().map(symbiote_adapter_cli::CommandArg::as_str).eq([
                    "rev-parse",
                    "--verify",
                    "HEAD",
                ])
            }) {
                return Ok(ProcessOutput::new(
                    ProcessExit::SUCCESS,
                    "cccccccccccccccccccccccccccccccccccccccc\n",
                    "",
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
            spec: &CommandSpec,
            _timeout: CliTimeoutSecs,
            cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            self.recorded.push(spec.clone());
            match self.steps.pop_front() {
                Some(CancellableStep::Output(out)) => Ok(Some(out)),
                Some(CancellableStep::Error(err)) => Err(err),
                Some(CancellableStep::Cancel) => {
                    cancelled.store(true, Ordering::Release);
                    Ok(None)
                }
                Some(CancellableStep::SetInterruptAndOutput(out)) => {
                    cancelled.store(true, Ordering::Release);
                    Ok(Some(out))
                }
                _ => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))),
            }
        }

        fn run_with_env_policy(
            &mut self,
            spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            self.recorded.push(spec.clone());
            match self.steps.pop_front() {
                Some(CancellableStep::EnvOutput(out)) => Ok(Some(out)),
                Some(CancellableStep::EnvCancel) => {
                    if let Some(flag) = cancelled {
                        flag.store(true, Ordering::Release);
                    }
                    Ok(None)
                }
                Some(CancellableStep::SetInterruptAndOutput(out)) => {
                    if let Some(flag) = cancelled {
                        flag.store(true, Ordering::Release);
                    }
                    Ok(Some(out))
                }
                _ => Ok(Some(ProcessOutput::new(ProcessExit::SUCCESS, "", ""))),
            }
        }
    }

    fn ok_out(stdout: &str) -> ProcessOutput {
        ProcessOutput::new(ProcessExit::SUCCESS, stdout, "")
    }

    fn seed_proposal_log(path: &std::path::Path) -> Option<EventId> {
        let obs = sample_observation(
            SignalSource::StaticVerify,
            WorkStratum::L1,
            "recurring issue",
            Some(PreventionLayer::DeterministicTool),
            None,
        )?;
        let id1 = EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, 1).ok()?;
        let mut log = SignalLog::with_defaults();
        let acc = log.admit(id1, obs).ok()?;
        let line = encode_babl_signal_record(&acc);
        fs::write(path, format!("{line}\n")).ok()?;
        Some(id1)
    }

    fn seed_accepted_backtest_rule_log(
        path: &std::path::Path,
        rule_id: &str,
        fix_oid: &GitOid,
    ) -> Option<()> {
        let rid = RuleId::try_new(rule_id.to_owned()).ok()?;
        let payload = ProposalPayload::try_new(
            rid,
            PreventionLayer::DeterministicTool,
            None,
            SignalSummary::try_new("ban unwrap".to_owned()).ok()?,
            RationaleText::try_new("ratify clippy rule".to_owned()).ok()?,
            None,
        )
        .ok()?;
        let prop = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::StaticVerify,
            stratum: WorkStratum::L1,
            status: ClaimStatus::Proposed,
            commit_oid: fix_oid.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::empty(),
            body: SignalBody::Proposal(payload),
        })
        .ok()?;
        let id1 = EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, 1).ok()?;
        let ruling = SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source: SignalSource::HumanRuling,
            stratum: WorkStratum::L1,
            status: ClaimStatus::Accepted,
            commit_oid: fix_oid.clone(),
            affected_crates: AffectedCrates::empty(),
            linked_tags: LinkedTags::empty(),
            causal_parents: CausalParents::try_new(vec![id1]).ok()?,
            body: SignalBody::HumanRuling(HumanRulingPayload {
                target_event: id1,
                verdict: HumanVerdict::Accepted,
                rationale: RationaleText::try_new("accept rule".to_owned()).ok()?,
                trade_off: None,
                rule_transitions: None,
            }),
        })
        .ok()?;
        let id2 = EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, 2).ok()?;
        let mut log = SignalLog::with_defaults();
        let a1 = log.admit(id1, prop).ok()?;
        let a2 = log.admit(id2, ruling).ok()?;
        let l1 = encode_babl_signal_record(&a1);
        let l2 = encode_babl_signal_record(&a2);
        fs::write(path, format!("{l1}\n{l2}\n")).ok()?;
        Some(())
    }

    fn clippy_hit_output() -> ProcessOutput {
        ProcessOutput::new(
            ProcessExit::Exited(symbiote_adapter_cli::ExitCode::from(101)),
            r#"{"reason":"compiler-message","message":{"level":"error","message":"used unwrap","code":{"code":"clippy::unwrap_used"},"rendered":"src/lib.rs:1: error: clippy::unwrap_used\n"}}"#,
            "",
        )
    }

    fn backtest_prefix_steps(parent_oid: &str) -> Vec<CancellableStep> {
        vec![
            CancellableStep::Output(ok_out(parent_oid)),
            CancellableStep::Output(ok_out("")),
            CancellableStep::EnvOutput(clippy_hit_output()),
            CancellableStep::Output(ok_out("")),
            CancellableStep::EnvOutput(ok_out("")),
        ]
    }

    #[test]
    fn pre_set_interrupts_refuse_all_subcommands_without_writing() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("babl-f-interrupt-basic");
            let log_file = dir.join("signals.jsonl");
            let target_id = seed_proposal_log(&log_file)?;
            let before_bytes = fs::read(&log_file).ok()?;
            let log_path = SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?;
            let repo = WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).ok()?;
            let scratch =
                WatchScratchDir::try_new(dir.join("scratch").to_string_lossy().into_owned())
                    .ok()?;
            let fix_oid = sample_oid()?;
            let clock = ManualClock::new();
            let temp_id = ManualTempIdPort::new(&dir, NonZeroU32::MIN);

            let report_cmd = BablFCommand::Report(BablFReportOptions {
                signal_log: Some(log_path.clone()),
                repo_path: repo.clone(),
                preferences: None,
                format: OutputFormat::Json,
            });
            let propose_cmd = BablFCommand::Propose(BablFProposeOptions {
                signal_log: Some(log_path.clone()),
                repo_path: repo.clone(),
                preferences: None,
                record_mode: BablFRecordMode::AppendToLog,
                commit_oid: Some(fix_oid.clone()),
                format: OutputFormat::Json,
            });
            let decide_cmd = BablFCommand::Decide(Box::new(BablFDecideOptions {
                signal_log: Some(log_path.clone()),
                repo_path: repo.clone(),
                preferences: None,
                target_event: target_id,
                verdict: HumanVerdict::Deferred,
                rationale: RationaleText::try_new("wait for review".to_owned()).ok()?,
                commit_oid: Some(fix_oid.clone()),
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
                format: OutputFormat::Json,
            }));
            let backtest_cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                fix_commit: fix_oid,
                detector_kind: CandidateDetectorKind::ClippyConfig,
                candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned()).ok()?,
                repo_path: repo,
                signal_log: Some(log_path),
                scratch_dir: Some(scratch),
                rule_id: None,
                stratum: WorkStratum::L1,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                burndown_mode: BurndownMode::Disabled,
                autofix_tool: None,
                plan_file: None,
                draft_branch: None,
                format: OutputFormat::Json,
            }));

            let pre_set = AtomicBool::new(true);
            for cmd in [&report_cmd, &propose_cmd, &decide_cmd, &backtest_cmd] {
                let mut runner = InterruptRunner::new(Vec::new());
                let res = execute_babl_f_with_ports_and_interrupt(
                    cmd,
                    &mut runner,
                    &clock,
                    &temp_id,
                    &pre_set,
                );
                assert_eq!(res, Err(RunnerError::Interrupted));
                assert_eq!(runner.recorded.len(), 0);
            }
            assert_eq!(fs::read(&log_file).ok()?, before_bytes);

            let clear = AtomicBool::new(false);
            let mut r_ok = InterruptRunner::new(Vec::new());
            let run_ok = |cmd: &BablFCommand, r: &mut InterruptRunner| {
                execute_babl_f_with_ports_and_interrupt(cmd, r, &clock, &temp_id, &clear)
            };
            assert!(matches!(run_ok(&report_cmd, &mut r_ok), Ok(BablFOutput::Report(_))));
            assert!(matches!(run_ok(&propose_cmd, &mut r_ok), Ok(BablFOutput::Propose(_))));
            assert!(matches!(run_ok(&decide_cmd, &mut r_ok), Ok(BablFOutput::Decide(_))));

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn git_discovery_and_late_write_interrupts_stop_report_propose_and_decide() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("babl-f-interrupt-discovery");
            let log_file = dir.join("signals.jsonl");
            let target_id = seed_proposal_log(&log_file)?;
            let repo = WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).ok()?;
            let fix_oid = sample_oid()?;
            let clock = ManualClock::new();
            let temp_id = ManualTempIdPort::new(&dir, NonZeroU32::MIN);

            let auto_report = BablFCommand::Report(BablFReportOptions {
                signal_log: None,
                repo_path: repo.clone(),
                preferences: None,
                format: OutputFormat::Json,
            });
            let flag_cancel = AtomicBool::new(false);
            let mut runner_cancel = InterruptRunner::new(vec![CancellableStep::Cancel]);
            assert_eq!(
                execute_babl_f_with_ports_and_interrupt(
                    &auto_report,
                    &mut runner_cancel,
                    &clock,
                    &temp_id,
                    &flag_cancel,
                ),
                Err(RunnerError::Interrupted)
            );

            let flag_io = AtomicBool::new(false);
            let mut runner_io = InterruptRunner::new(vec![CancellableStep::Error(
                ProcessError::IoFailed("git failed".to_owned()),
            )]);
            assert!(matches!(
                execute_babl_f_with_ports_and_interrupt(
                    &auto_report,
                    &mut runner_io,
                    &clock,
                    &temp_id,
                    &flag_io,
                ),
                Err(RunnerError::Io { .. })
            ));

            let auto_propose = BablFCommand::Propose(BablFProposeOptions {
                signal_log: None,
                repo_path: repo.clone(),
                preferences: None,
                record_mode: BablFRecordMode::AppendToLog,
                commit_oid: Some(fix_oid.clone()),
                format: OutputFormat::Json,
            });
            let flag_propose = AtomicBool::new(false);
            let mut runner_propose =
                InterruptRunner::new(vec![CancellableStep::SetInterruptAndOutput(ok_out(
                    ".git\n",
                ))]);
            assert_eq!(
                execute_babl_f_with_ports_and_interrupt(
                    &auto_propose,
                    &mut runner_propose,
                    &clock,
                    &temp_id,
                    &flag_propose,
                ),
                Err(RunnerError::Interrupted)
            );

            let auto_decide = BablFCommand::Decide(Box::new(BablFDecideOptions {
                signal_log: None,
                repo_path: repo,
                preferences: None,
                target_event: target_id,
                verdict: HumanVerdict::Deferred,
                rationale: RationaleText::try_new("stop before write".to_owned()).ok()?,
                commit_oid: Some(fix_oid),
                trade_off: None,
                supersedes_rule: None,
                retirement_gate: None,
                format: OutputFormat::Json,
            }));
            let flag_decide = AtomicBool::new(false);
            let mut runner_decide =
                InterruptRunner::new(vec![CancellableStep::SetInterruptAndOutput(ok_out(
                    ".git\n",
                ))]);
            assert_eq!(
                execute_babl_f_with_ports_and_interrupt(
                    &auto_decide,
                    &mut runner_decide,
                    &clock,
                    &temp_id,
                    &flag_decide,
                ),
                Err(RunnerError::Interrupted)
            );

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn backtest_interrupt_runs_cleanup_without_writing_log() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("babl-f-interrupt-backtest");
            let repo = WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).ok()?;
            let scratch =
                WatchScratchDir::try_new(dir.join("scratch").to_string_lossy().into_owned())
                    .ok()?;
            let bt_log = dir.join("bt-signals.jsonl");
            let bt_log_path = SignalLogPath::try_new(bt_log.to_string_lossy().into_owned()).ok()?;
            let fix_oid = sample_oid()?;
            let clock = ManualClock::new();
            let temp_id = ManualTempIdPort::new(&dir, NonZeroU32::MIN);
            let parent_oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";

            let bt_cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                fix_commit: fix_oid,
                detector_kind: CandidateDetectorKind::ClippyConfig,
                candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned()).ok()?,
                repo_path: repo,
                signal_log: Some(bt_log_path),
                scratch_dir: Some(scratch),
                rule_id: None,
                stratum: WorkStratum::L1,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                burndown_mode: BurndownMode::Disabled,
                autofix_tool: None,
                plan_file: None,
                draft_branch: None,
                format: OutputFormat::Json,
            }));

            let flag_mid = AtomicBool::new(false);
            let mut runner_mid = InterruptRunner::new(vec![
                CancellableStep::Output(ok_out(parent_oid)),
                CancellableStep::Output(ok_out("")),
                CancellableStep::EnvCancel,
            ]);
            assert_eq!(
                execute_babl_f_with_ports_and_interrupt(
                    &bt_cmd,
                    &mut runner_mid,
                    &clock,
                    &temp_id,
                    &flag_mid,
                ),
                Err(RunnerError::Interrupted)
            );
            assert_eq!(runner_mid.uncancellable_calls, 2);
            assert!(!bt_log.exists());

            let flag_late = AtomicBool::new(false);
            let mut runner_late = InterruptRunner::new(vec![
                CancellableStep::Output(ok_out(parent_oid)),
                CancellableStep::Output(ok_out("")),
                CancellableStep::EnvOutput(clippy_hit_output()),
                CancellableStep::Output(ok_out("")),
                CancellableStep::SetInterruptAndOutput(ok_out("")),
            ]);
            assert_eq!(
                execute_babl_f_with_ports_and_interrupt(
                    &bt_cmd,
                    &mut runner_late,
                    &clock,
                    &temp_id,
                    &flag_late,
                ),
                Err(RunnerError::Interrupted)
            );
            assert!(!bt_log.exists());

            // Interrupt arriving during post-fix cleanup (with no draft branch) skips append.
            let cleanup_flag = std::sync::Arc::new(AtomicBool::new(false));
            let mut runner_post_cleanup = InterruptRunner::new(backtest_prefix_steps(parent_oid));
            runner_post_cleanup.interrupt_on_uncancellable_call =
                Some((4, std::sync::Arc::clone(&cleanup_flag)));
            assert_eq!(
                execute_babl_f_with_ports_and_interrupt(
                    &bt_cmd,
                    &mut runner_post_cleanup,
                    &clock,
                    &temp_id,
                    &cleanup_flag,
                ),
                Err(RunnerError::Interrupted)
            );
            assert!(!bt_log.exists());

            // Uninterrupted backtest succeeds cleanly through the interrupt-aware dispatcher.
            let mut runner_ok = InterruptRunner::new(backtest_prefix_steps(parent_oid));
            assert!(matches!(
                execute_babl_f_with_ports_and_interrupt(
                    &bt_cmd,
                    &mut runner_ok,
                    &clock,
                    &temp_id,
                    &AtomicBool::new(false),
                ),
                Ok(BablFOutput::Backtest(_))
            ));

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn propose_record_interrupt_between_proposals_stops_mid_batch() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("babl-f-interrupt-mid-batch");
            let log_file = dir.join("signals.jsonl");
            let mut log = SignalLog::with_defaults();
            let mut lines = String::new();
            for (seq, (src, summary)) in [
                (1u64, (SignalSource::StaticVerify, "cluster alpha")),
                (2u64, (SignalSource::StaticVerify, "cluster alpha")),
                (3u64, (SignalSource::DstSweep, "cluster beta")),
                (4u64, (SignalSource::DstSweep, "cluster beta")),
            ] {
                let ev = sample_observation(
                    src,
                    WorkStratum::L1,
                    summary,
                    Some(PreventionLayer::DeterministicTool),
                    None,
                )?;
                let id = EventId::try_new(BABLF_PROPOSAL_PRODUCER_ID, seq).ok()?;
                let acc = log.admit(id, ev).ok()?;
                lines.push_str(&encode_babl_signal_record(&acc));
                lines.push('\n');
            }
            let mut torn = lines.clone();
            torn.push_str("{\"torn_proposal_tail\":true");
            fs::write(&log_file, &torn).ok()?;
            let cmd = BablFCommand::Propose(BablFProposeOptions {
                signal_log: Some(
                    SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?,
                ),
                repo_path: WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).ok()?,
                preferences: None,
                record_mode: BablFRecordMode::AppendToLog,
                commit_oid: sample_oid(),
                format: OutputFormat::Json,
            });
            let flag = std::sync::Arc::new(AtomicBool::new(false));
            let hook = std::sync::Arc::clone(&flag);
            let mut runner = InterruptRunner::new(Vec::new());
            let res = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(move |_| {
                    hook.store(true, Ordering::Release);
                    Ok(())
                }),
                || {
                    execute_babl_f_with_ports_and_interrupt(
                        &cmd,
                        &mut runner,
                        &ManualClock::new(),
                        &ManualTempIdPort::new(&dir, NonZeroU32::MIN),
                        &flag,
                    )
                },
            );
            assert_eq!(res, Err(RunnerError::Interrupted));
            assert_eq!(fs::read_to_string(&log_file).ok()?, lines);

            // Interrupt arriving during clean-log append sync preserves the committed Ok outcome.
            let ok_flag = std::sync::Arc::new(AtomicBool::new(false));
            let ok_hook = std::sync::Arc::clone(&ok_flag);
            let mut ok_runner = InterruptRunner::new(Vec::new());
            let ok_res = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(move |_| {
                    ok_hook.store(true, Ordering::Release);
                    Ok(())
                }),
                || {
                    execute_babl_f_with_ports_and_interrupt(
                        &cmd,
                        &mut ok_runner,
                        &ManualClock::new(),
                        &ManualTempIdPort::new(&dir, NonZeroU32::MIN),
                        &ok_flag,
                    )
                },
            );
            assert!(matches!(
                ok_res,
                Ok(BablFOutput::Propose(ref out)) if out.recorded_event_ids.len() == 2
            ));
            assert_eq!(fs::read_to_string(&log_file).ok()?.lines().count(), 6);
            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn queue_plan_task_burndown_interrupt_skips_log_append() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("babl-f-interrupt-queue");
            let repo = WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).ok()?;
            let scratch =
                WatchScratchDir::try_new(dir.join("scratch").to_string_lossy().into_owned())
                    .ok()?;
            let fix_oid = sample_oid()?;
            let clock = ManualClock::new();
            let temp_id = ManualTempIdPort::new(&dir, NonZeroU32::MIN);
            let parent_oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
            let q_log = dir.join("q-signals.jsonl");
            let explicit_rule = "custom-clippy-unwrap";
            seed_accepted_backtest_rule_log(&q_log, explicit_rule, &fix_oid)?;
            let q_before = fs::read(&q_log).ok()?;
            let q_log_path = SignalLogPath::try_new(q_log.to_string_lossy().into_owned()).ok()?;
            let plan_path =
                PlanPath::try_new(dir.join("plan.yaml").to_string_lossy().into_owned()).ok()?;
            let rule_id = RuleId::try_new(explicit_rule.to_owned()).ok()?;

            let q_cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                fix_commit: fix_oid,
                detector_kind: CandidateDetectorKind::ClippyConfig,
                candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned()).ok()?,
                repo_path: repo,
                signal_log: Some(q_log_path),
                scratch_dir: Some(scratch),
                rule_id: Some(rule_id.clone()),
                stratum: WorkStratum::L1,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                burndown_mode: BurndownMode::QueuePlanTask,
                autofix_tool: None,
                plan_file: Some(plan_path),
                draft_branch: None,
                format: OutputFormat::Json,
            }));

            let mut steps_add = backtest_prefix_steps(parent_oid);
            steps_add.push(CancellableStep::Cancel);
            assert_eq!(
                execute_babl_f_with_ports_and_interrupt(
                    &q_cmd,
                    &mut InterruptRunner::new(steps_add),
                    &clock,
                    &temp_id,
                    &AtomicBool::new(false),
                ),
                Err(RunnerError::Interrupted)
            );

            let dup_task_id = symbiote_babl_runner::derive_burndown_task_id(&rule_id);
            let mut steps_show = backtest_prefix_steps(parent_oid);
            steps_show.push(CancellableStep::Output(ProcessOutput::new(
                ProcessExit::Exited(symbiote_adapter_cli::ExitCode::from(1)),
                "",
                format!("Error: task already exists: {dup_task_id}"),
            )));
            steps_show.push(CancellableStep::Cancel);
            assert_eq!(
                execute_babl_f_with_ports_and_interrupt(
                    &q_cmd,
                    &mut InterruptRunner::new(steps_show),
                    &clock,
                    &temp_id,
                    &AtomicBool::new(false),
                ),
                Err(RunnerError::Interrupted)
            );

            let mut steps_err = backtest_prefix_steps(parent_oid);
            steps_err
                .push(CancellableStep::Error(ProcessError::IoFailed("dag-chart err".to_owned())));
            assert!(matches!(
                execute_babl_f_with_ports_and_interrupt(
                    &q_cmd,
                    &mut InterruptRunner::new(steps_err),
                    &clock,
                    &temp_id,
                    &AtomicBool::new(false),
                ),
                Err(RunnerError::Io { .. })
            ));

            let mut steps_late = backtest_prefix_steps(parent_oid);
            steps_late.push(CancellableStep::SetInterruptAndOutput(ok_out("")));
            assert_eq!(
                execute_babl_f_with_ports_and_interrupt(
                    &q_cmd,
                    &mut InterruptRunner::new(steps_late),
                    &clock,
                    &temp_id,
                    &AtomicBool::new(false),
                ),
                Err(RunnerError::Interrupted)
            );
            assert_eq!(fs::read(&q_log).ok()?, q_before);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    fn draft_branch_steps(
        parent_oid: &str,
        commit_step: CancellableStep,
        rev_parse_step: Option<CancellableStep>,
    ) -> Vec<CancellableStep> {
        let mut steps = backtest_prefix_steps(parent_oid);
        steps.push(CancellableStep::Output(ProcessOutput::new(
            ProcessExit::Exited(symbiote_adapter_cli::ExitCode::from(1)),
            "",
            "",
        )));
        steps.push(CancellableStep::Output(ok_out("")));
        steps.push(CancellableStep::EnvOutput(ok_out("")));
        steps.push(CancellableStep::Output(ok_out(" M src/lib.rs\0")));
        steps.push(CancellableStep::Output(ok_out("")));
        steps.push(commit_step);
        if let Some(step) = rev_parse_step {
            steps.push(step);
        }
        steps
    }

    #[test]
    fn draft_branch_burndown_interrupt_preserves_worktree_cleanup() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("babl-f-interrupt-draft");
            let repo = WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).ok()?;
            let scratch =
                WatchScratchDir::try_new(dir.join("scratch").to_string_lossy().into_owned())
                    .ok()?;
            let fix_oid = sample_oid()?;
            let clock = ManualClock::new();
            let temp_id = ManualTempIdPort::new(&dir, NonZeroU32::MIN);
            let parent_oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
            let q_log = dir.join("q-signals.jsonl");
            let explicit_rule = "custom-clippy-unwrap";
            seed_accepted_backtest_rule_log(&q_log, explicit_rule, &fix_oid)?;
            let q_before = fs::read(&q_log).ok()?;
            let q_log_path = SignalLogPath::try_new(q_log.to_string_lossy().into_owned()).ok()?;
            let rule_id = RuleId::try_new(explicit_rule.to_owned()).ok()?;

            let draft_cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                fix_commit: fix_oid,
                detector_kind: CandidateDetectorKind::ClippyConfig,
                candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned()).ok()?,
                repo_path: repo,
                signal_log: Some(q_log_path),
                scratch_dir: Some(scratch),
                rule_id: Some(rule_id),
                stratum: WorkStratum::L1,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                burndown_mode: BurndownMode::DraftBranch,
                autofix_tool: None,
                plan_file: None,
                draft_branch: Some(
                    DraftBranchName::try_new("dkubb/refactor/ratified-unwrap".to_owned()).ok()?,
                ),
                format: OutputFormat::Json,
            }));
            let run_draft = |r: &mut InterruptRunner, flag: &AtomicBool| {
                execute_babl_f_with_ports_and_interrupt(&draft_cmd, r, &clock, &temp_id, flag)
            };
            let mut steps_draft = backtest_prefix_steps(parent_oid);
            steps_draft.push(CancellableStep::Output(ProcessOutput::new(
                ProcessExit::Exited(symbiote_adapter_cli::ExitCode::from(1)),
                "",
                "",
            )));
            steps_draft.push(CancellableStep::Output(ok_out("")));
            steps_draft.push(CancellableStep::EnvCancel);
            let mut runner_draft = InterruptRunner::new(steps_draft);
            assert_eq!(
                run_draft(&mut runner_draft, &AtomicBool::new(false)),
                Err(RunnerError::Interrupted)
            );
            assert_eq!(runner_draft.uncancellable_calls, 6);

            // Interrupt during `git commit` or `git rev-parse` never invokes `git branch` or `git update-ref`.
            for steps in [
                draft_branch_steps(parent_oid, CancellableStep::Cancel, None),
                draft_branch_steps(
                    parent_oid,
                    CancellableStep::Output(ok_out("")),
                    Some(CancellableStep::Cancel),
                ),
            ] {
                let mut r_cancel = InterruptRunner::new(steps);
                assert_eq!(
                    run_draft(&mut r_cancel, &AtomicBool::new(false)),
                    Err(RunnerError::Interrupted)
                );
                assert!(!r_cancel.recorded.iter().any(|spec| {
                    spec.args.as_slice().iter().any(|a| a == "branch" || a == "update-ref")
                }));
            }

            // Interrupt arriving during uncancellable `git branch` or draft cleanup rolls back
            // with `--no-deref` and the exact expected commit OID, writing nothing to the log.
            let cleanup_flag = std::sync::Arc::new(AtomicBool::new(false));
            let mut runner_late_branch = InterruptRunner::new(draft_branch_steps(
                parent_oid,
                CancellableStep::Output(ok_out("")),
                Some(CancellableStep::Output(ok_out("cccccccccccccccccccccccccccccccccccccccc\n"))),
            ));
            runner_late_branch.interrupt_on_uncancellable_call =
                Some((5, std::sync::Arc::clone(&cleanup_flag)));
            assert_eq!(
                run_draft(&mut runner_late_branch, &cleanup_flag),
                Err(RunnerError::Interrupted)
            );
            assert!(runner_late_branch.recorded.iter().any(|spec| {
                spec.args.as_slice().get(2..).is_some_and(|rest| {
                    rest.iter().map(symbiote_adapter_cli::CommandArg::as_str).eq([
                        "update-ref",
                        "--no-deref",
                        "-d",
                        "refs/heads/dkubb/refactor/ratified-unwrap",
                        "cccccccccccccccccccccccccccccccccccccccc",
                    ])
                })
            }));
            assert_eq!(fs::read(&q_log).ok()?, q_before);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    struct LockThenCancelAddRunner {
        sys: symbiote_adapter_cli::StdProcessRunner<symbiote_runtime::SystemClock>,
    }

    impl ProcessRunner for LockThenCancelAddRunner {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            self.sys.run(spec)
        }

        fn run_with_timeout(
            &mut self,
            spec: &CommandSpec,
            timeout: CliTimeoutSecs,
        ) -> Result<ProcessOutput, ProcessError> {
            self.sys.run_with_timeout(spec, timeout)
        }

        fn run_cancellable_with_timeout(
            &mut self,
            spec: &CommandSpec,
            timeout: CliTimeoutSecs,
            cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            let is_wt_add = spec.args.as_slice().iter().any(|a| a.as_str() == "add")
                && spec.args.as_slice().iter().any(|a| a.as_str() == "worktree");
            if is_wt_add {
                drop(self.sys.run_with_timeout(spec, timeout)?);
                if let Some(wt) = spec.args.as_slice().get(spec.args.as_slice().len() - 2) {
                    let mut lock_args =
                        vec!["-C".to_owned(), spec.args.as_slice()[1].as_str().to_owned()];
                    lock_args.extend(
                        ["worktree", "lock", "--reason", "initializing", wt.as_str()]
                            .map(str::to_owned),
                    );
                    if let (Ok(prog), Ok(cargs)) = (
                        symbiote_adapter_cli::ProgramName::try_new("git".to_owned()),
                        symbiote_adapter_cli::CommandArgs::try_new(lock_args),
                    ) {
                        drop(self.sys.run(&CommandSpec {
                            program: prog,
                            args: cargs,
                            stdin: symbiote_adapter_cli::CommandStdin::empty(),
                            working_dir: None,
                        }));
                    }
                }
                cancelled.store(true, Ordering::Release);
                return Ok(None);
            }
            self.sys.run_cancellable_with_timeout(spec, timeout, cancelled)
        }
    }

    #[test]
    fn real_git_locked_worktree_cleanup_removes_registration_after_interrupt() {
        use symbiote_adapter_cli::{CommandArgs, CommandStdin, ProgramName, StdProcessRunner};
        use symbiote_runtime::SystemClock;

        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("babl-f-locked-wt");
            let repo_dir = dir.join("repo");
            let scratch_dir = dir.join("scratch");
            let log_file = dir.join("signals.jsonl");
            fs::create_dir_all(&repo_dir).ok()?;
            let mut sys = StdProcessRunner::with_clock(SystemClock::new());
            let run_git =
                |sys: &mut StdProcessRunner<SystemClock>, args: &[&str]| -> Option<String> {
                    let mut full = vec!["-C".to_owned(), repo_dir.to_string_lossy().into_owned()];
                    full.extend(args.iter().map(|s| (*s).to_owned()));
                    let spec = CommandSpec {
                        program: ProgramName::try_new("git".to_owned()).ok()?,
                        args: CommandArgs::try_new(full).ok()?,
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    let out = sys.run(&spec).ok()?;
                    out.exit.is_success().then_some(out.stdout)
                };
            run_git(&mut sys, &["init", "-q"])?;
            run_git(&mut sys, &["config", "user.name", "Test"])?;
            run_git(&mut sys, &["config", "user.email", "test@example.com"])?;
            fs::write(repo_dir.join("f.txt"), "one\n").ok()?;
            run_git(&mut sys, &["add", "f.txt"])?;
            run_git(&mut sys, &["commit", "-q", "-m", "init"])?;
            fs::write(repo_dir.join("f.txt"), "two\n").ok()?;
            run_git(&mut sys, &["commit", "-q", "-am", "fix"])?;
            let fix_oid =
                GitOid::try_new(run_git(&mut sys, &["rev-parse", "HEAD"])?.trim()).ok()?;

            let mut runner =
                LockThenCancelAddRunner { sys: StdProcessRunner::with_clock(SystemClock::new()) };
            let cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                fix_commit: fix_oid,
                detector_kind: CandidateDetectorKind::ClippyConfig,
                candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned()).ok()?,
                repo_path: WatchRepoPath::try_new(repo_dir.to_string_lossy().into_owned()).ok()?,
                signal_log: Some(
                    SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?,
                ),
                scratch_dir: Some(
                    WatchScratchDir::try_new(scratch_dir.to_string_lossy().into_owned()).ok()?,
                ),
                rule_id: None,
                stratum: WorkStratum::L1,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                burndown_mode: BurndownMode::Disabled,
                autofix_tool: None,
                plan_file: None,
                draft_branch: None,
                format: OutputFormat::Json,
            }));
            let res = execute_babl_f_with_ports_and_interrupt(
                &cmd,
                &mut runner,
                &ManualClock::new(),
                &ManualTempIdPort::new(&dir, NonZeroU32::MIN),
                &AtomicBool::new(false),
            );
            assert_eq!(res, Err(RunnerError::Interrupted));
            let wt_list = run_git(&mut sys, &["worktree", "list", "--porcelain"])?;
            let wt_count = wt_list.lines().filter(|l| l.starts_with("worktree ")).count();
            assert_eq!(wt_count, 1, "locked scratch worktree registration leaked:\n{wt_list}");

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[derive(Clone, Copy)]
    enum RealGitDraftRace {
        PreExistingBeforeBranch,
        MovedBeforeRollback,
        SymbolicRefBeforeRollback,
        UnmovedRollback,
    }

    struct RealGitDraftRaceRunner {
        sys: symbiote_adapter_cli::StdProcessRunner<symbiote_runtime::SystemClock>,
        repo_dir: std::path::PathBuf,
        branch: String,
        parent_oid: String,
        race: RealGitDraftRace,
        interrupt_flag: std::sync::Arc<AtomicBool>,
        setup_ok: bool,
    }

    impl RealGitDraftRaceRunner {
        fn run_real_git(&mut self, args: &[&str]) -> Option<()> {
            use symbiote_adapter_cli::{CommandArgs, CommandStdin, ProgramName};
            let mut full = vec!["-C".to_owned(), self.repo_dir.to_string_lossy().into_owned()];
            full.extend(args.iter().map(|s| (*s).to_owned()));
            let spec = CommandSpec {
                program: ProgramName::try_new("git".to_owned()).ok()?,
                args: CommandArgs::try_new(full).ok()?,
                stdin: CommandStdin::empty(),
                working_dir: None,
            };
            self.sys.run(&spec).ok().filter(|o| o.exit.is_success()).map(|_| ())
        }
    }

    impl ProcessRunner for RealGitDraftRaceRunner {
        fn run(&mut self, spec: &CommandSpec) -> Result<ProcessOutput, ProcessError> {
            let sub = spec.args.as_slice().get(2).map(symbiote_adapter_cli::CommandArg::as_str);
            if matches!(self.race, RealGitDraftRace::PreExistingBeforeBranch)
                && sub == Some("branch")
            {
                let branch = self.branch.clone();
                let parent = self.parent_oid.clone();
                self.setup_ok = self.run_real_git(&["branch", &branch, &parent]).is_some();
                self.interrupt_flag.store(true, Ordering::Release);
            }
            let out = self.sys.run(spec)?;
            if sub == Some("branch") && out.exit.is_success() {
                let ref_name = format!("refs/heads/{}", self.branch);
                if matches!(self.race, RealGitDraftRace::MovedBeforeRollback) {
                    let parent = self.parent_oid.clone();
                    self.setup_ok =
                        self.run_real_git(&["update-ref", &ref_name, &parent]).is_some();
                } else if matches!(self.race, RealGitDraftRace::SymbolicRefBeforeRollback)
                    && let Some(created_oid) = spec.args.as_slice().get(4).cloned()
                {
                    let made = self.run_real_git(&["branch", "keep-sym-target", &created_oid]);
                    let linked = self.run_real_git(&[
                        "symbolic-ref",
                        &ref_name,
                        "refs/heads/keep-sym-target",
                    ]);
                    let verified = self.run_real_git(&["symbolic-ref", "--quiet", &ref_name]);
                    self.setup_ok = made.is_some() && linked.is_some() && verified.is_some();
                } else if matches!(self.race, RealGitDraftRace::UnmovedRollback) {
                    self.setup_ok = true;
                }
                if matches!(
                    self.race,
                    RealGitDraftRace::MovedBeforeRollback
                        | RealGitDraftRace::SymbolicRefBeforeRollback
                        | RealGitDraftRace::UnmovedRollback
                ) {
                    self.interrupt_flag.store(true, Ordering::Release);
                }
            }
            Ok(out)
        }

        fn run_with_timeout(
            &mut self,
            spec: &CommandSpec,
            timeout: CliTimeoutSecs,
        ) -> Result<ProcessOutput, ProcessError> {
            let _ = timeout;
            self.run(spec)
        }

        fn run_cancellable_with_timeout(
            &mut self,
            spec: &CommandSpec,
            timeout: CliTimeoutSecs,
            cancelled: &AtomicBool,
        ) -> Result<Option<ProcessOutput>, ProcessError> {
            self.sys.run_cancellable_with_timeout(spec, timeout, cancelled)
        }

        fn run_with_env_policy(
            &mut self,
            spec: &CommandSpec,
            _env_policy: &ChildEnvPolicy,
            _timeout: Option<CliTimeoutSecs>,
            _budget_ms: Option<u64>,
            _cancelled: Option<&AtomicBool>,
        ) -> Result<Option<ProcessOutput>, ProcessFailure> {
            if let Some(wd) = spec.working_dir.as_ref() {
                let path = std::path::Path::new(wd.as_str()).join("f.txt");
                if spec.args.as_slice().iter().any(|a| a == "--fix") {
                    drop(fs::write(path, "autofixed\n"));
                    return Ok(Some(ok_out("")));
                }
                if fs::read_to_string(path).is_ok_and(|s| s.contains("one")) {
                    return Ok(Some(clippy_hit_output()));
                }
            }
            Ok(Some(ok_out("")))
        }
    }

    fn init_real_git_backtest_repo(
        repo_dir: &std::path::Path,
        sys: &mut symbiote_adapter_cli::StdProcessRunner<symbiote_runtime::SystemClock>,
    ) -> Option<(String, GitOid)> {
        use symbiote_adapter_cli::{CommandArgs, CommandStdin, ProgramName};
        fs::create_dir_all(repo_dir).ok()?;
        let run =
            |sys: &mut symbiote_adapter_cli::StdProcessRunner<symbiote_runtime::SystemClock>,
             args: &[&str]|
             -> Option<String> {
                let mut full = vec!["-C".to_owned(), repo_dir.to_string_lossy().into_owned()];
                full.extend(args.iter().map(|s| (*s).to_owned()));
                let spec = CommandSpec {
                    program: ProgramName::try_new("git".to_owned()).ok()?,
                    args: CommandArgs::try_new(full).ok()?,
                    stdin: CommandStdin::empty(),
                    working_dir: None,
                };
                let out = sys.run(&spec).ok()?;
                out.exit.is_success().then_some(out.stdout)
            };
        run(sys, &["init", "-q"])?;
        run(sys, &["config", "user.name", "Test"])?;
        run(sys, &["config", "user.email", "test@example.com"])?;
        fs::write(repo_dir.join("f.txt"), "one\n").ok()?;
        run(sys, &["add", "f.txt"])?;
        run(sys, &["commit", "-q", "-m", "init"])?;
        let parent_oid = run(sys, &["rev-parse", "HEAD"])?.trim().to_owned();
        fs::write(repo_dir.join("f.txt"), "two\n").ok()?;
        run(sys, &["commit", "-q", "-am", "fix"])?;
        let fix_oid = GitOid::try_new(run(sys, &["rev-parse", "HEAD"])?.trim()).ok()?;
        Some((parent_oid, fix_oid))
    }

    #[test]
    fn real_git_draft_branch_rollback_preserves_preexisting_and_moved_branches() {
        use symbiote_adapter_cli::{CommandArgs, CommandStdin, ProgramName, StdProcessRunner};
        use symbiote_runtime::SystemClock;

        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("babl-f-draft-race");
            let repo_dir = dir.join("repo");
            let scratch_dir = dir.join("scratch");
            let log_file = dir.join("signals.jsonl");
            let mut sys = StdProcessRunner::with_clock(SystemClock::new());
            let (parent_oid, fix_oid) = init_real_git_backtest_repo(&repo_dir, &mut sys)?;
            let run_git =
                |sys: &mut StdProcessRunner<SystemClock>, args: &[&str]| -> Option<String> {
                    let mut full = vec!["-C".to_owned(), repo_dir.to_string_lossy().into_owned()];
                    full.extend(args.iter().map(|s| (*s).to_owned()));
                    let spec = CommandSpec {
                        program: ProgramName::try_new("git".to_owned()).ok()?,
                        args: CommandArgs::try_new(full).ok()?,
                        stdin: CommandStdin::empty(),
                        working_dir: None,
                    };
                    let out = sys.run(&spec).ok()?;
                    out.exit.is_success().then_some(out.stdout)
                };
            seed_accepted_backtest_rule_log(&log_file, "rule:draft-race", &fix_oid)?;
            let log_before = fs::read(&log_file).ok()?;
            let temp_id = ManualTempIdPort::new(&dir, NonZeroU32::MIN);

            for (race, branch, expect_parent_survives) in [
                (RealGitDraftRace::PreExistingBeforeBranch, "draft/preexisting", true),
                (RealGitDraftRace::MovedBeforeRollback, "draft/moved", true),
                (RealGitDraftRace::SymbolicRefBeforeRollback, "draft/symrace", false),
                (RealGitDraftRace::UnmovedRollback, "draft/unmoved", false),
            ] {
                let flag = std::sync::Arc::new(AtomicBool::new(false));
                let mut runner = RealGitDraftRaceRunner {
                    sys: StdProcessRunner::with_clock(SystemClock::new()),
                    repo_dir: repo_dir.clone(),
                    branch: branch.to_owned(),
                    parent_oid: parent_oid.clone(),
                    race,
                    interrupt_flag: std::sync::Arc::clone(&flag),
                    setup_ok: false,
                };
                let cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                    fix_commit: fix_oid.clone(),
                    detector_kind: CandidateDetectorKind::ClippyConfig,
                    candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned()).ok()?,
                    repo_path: WatchRepoPath::try_new(repo_dir.to_string_lossy().into_owned())
                        .ok()?,
                    signal_log: Some(
                        SignalLogPath::try_new(log_file.to_string_lossy().into_owned()).ok()?,
                    ),
                    scratch_dir: Some(
                        WatchScratchDir::try_new(scratch_dir.to_string_lossy().into_owned())
                            .ok()?,
                    ),
                    rule_id: Some(RuleId::try_new("rule:draft-race".to_owned()).ok()?),
                    stratum: WorkStratum::L1,
                    affected_crates: AffectedCrates::empty(),
                    linked_tags: LinkedTags::empty(),
                    timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                    burndown_mode: BurndownMode::DraftBranch,
                    autofix_tool: None,
                    plan_file: None,
                    draft_branch: Some(DraftBranchName::try_new(branch.to_owned()).ok()?),
                    format: OutputFormat::Json,
                }));
                let res = execute_babl_f_with_ports_and_interrupt(
                    &cmd,
                    &mut runner,
                    &ManualClock::new(),
                    &temp_id,
                    &flag,
                );
                assert_eq!(res, Err(RunnerError::Interrupted));
                assert!(runner.setup_ok, "race setup must succeed for {branch}");
                let ref_oid =
                    run_git(&mut sys, &["rev-parse", "--verify", &format!("refs/heads/{branch}")]);
                if expect_parent_survives {
                    assert_eq!(ref_oid.as_deref().map(str::trim), Some(parent_oid.as_str()));
                } else if matches!(race, RealGitDraftRace::SymbolicRefBeforeRollback) {
                    assert!(ref_oid.is_none(), "symbolic draft ref itself must be removed");
                    assert!(
                        run_git(&mut sys, &["rev-parse", "--verify", "refs/heads/keep-sym-target"])
                            .is_some(),
                        "symbolic ref rollback must never delete pointed-to branch"
                    );
                } else {
                    assert!(ref_oid.is_none(), "unmoved draft branch must be rolled back");
                }
                assert_eq!(fs::read(&log_file).ok()?, log_before);
            }

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }

    #[test]
    fn draft_rollback_on_io_error_and_pre_repair_interrupt_keeps_torn_tail() {
        let checked = (|| -> Option<()> {
            let dir = fresh_temp_dir("babl-f-draft-io-torn");
            let repo = WatchRepoPath::try_new(dir.to_string_lossy().into_owned()).ok()?;
            let scratch =
                WatchScratchDir::try_new(dir.join("scratch").to_string_lossy().into_owned())
                    .ok()?;
            let fix_oid = sample_oid()?;
            let clock = ManualClock::new();
            let temp_id = ManualTempIdPort::new(&dir, NonZeroU32::MIN);
            let parent_oid = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n";
            let q_log = dir.join("q-signals.jsonl");
            let explicit_rule = "custom-clippy-unwrap";
            seed_accepted_backtest_rule_log(&q_log, explicit_rule, &fix_oid)?;
            let clean_bytes = fs::read(&q_log).ok()?;
            let q_log_path = SignalLogPath::try_new(q_log.to_string_lossy().into_owned()).ok()?;
            let rule_id = RuleId::try_new(explicit_rule.to_owned()).ok()?;
            let draft_cmd = BablFCommand::Backtest(Box::new(BablFBacktestOptions {
                fix_commit: fix_oid,
                detector_kind: CandidateDetectorKind::ClippyConfig,
                candidate: CandidateSpec::try_new("clippy::unwrap_used".to_owned()).ok()?,
                repo_path: repo,
                signal_log: Some(q_log_path),
                scratch_dir: Some(scratch),
                rule_id: Some(rule_id),
                stratum: WorkStratum::L1,
                affected_crates: AffectedCrates::empty(),
                linked_tags: LinkedTags::empty(),
                timeout_secs: CliTimeoutSecs::const_new::<DEFAULT_BACKTEST_TIMEOUT_SECS>(),
                burndown_mode: BurndownMode::DraftBranch,
                autofix_tool: None,
                plan_file: None,
                draft_branch: Some(
                    DraftBranchName::try_new("dkubb/refactor/io-rollback".to_owned()).ok()?,
                ),
                format: OutputFormat::Json,
            }));
            let make_steps = || {
                draft_branch_steps(
                    parent_oid,
                    CancellableStep::Output(ok_out("")),
                    Some(CancellableStep::Output(ok_out(
                        "cccccccccccccccccccccccccccccccccccccccc\n",
                    ))),
                )
            };

            // 1. Append sync I/O failure rolls back the created draft branch with --no-deref.
            let mut r_io = InterruptRunner::new(make_steps());
            let io_res = symbiote_runtime::sync_probe::with_sync(
                std::rc::Rc::new(|_| Err(std::io::Error::other("append sync fail"))),
                || {
                    execute_babl_f_with_ports_and_interrupt(
                        &draft_cmd,
                        &mut r_io,
                        &clock,
                        &temp_id,
                        &AtomicBool::new(false),
                    )
                },
            );
            assert!(matches!(io_res, Err(RunnerError::Io { .. })));
            assert!(r_io.recorded.iter().any(|spec| {
                spec.args.as_slice().get(2..).is_some_and(|rest| {
                    rest.iter().map(symbiote_adapter_cli::CommandArg::as_str).eq([
                        "update-ref",
                        "--no-deref",
                        "-d",
                        "refs/heads/dkubb/refactor/io-rollback",
                        "cccccccccccccccccccccccccccccccccccccccc",
                    ])
                })
            }));
            assert_eq!(fs::read(&q_log).ok()?, clean_bytes);

            // 2. Interrupt arriving before torn-tail repair leaves the torn tail byte-identical.
            let mut torn_bytes = clean_bytes;
            torn_bytes.extend_from_slice(b"{\"uncommitted_torn\":true");
            fs::write(&q_log, &torn_bytes).ok()?;
            let flag = std::sync::Arc::new(AtomicBool::new(false));
            let mut r_torn = InterruptRunner::new(make_steps());
            r_torn.interrupt_on_uncancellable_call = Some((5, std::sync::Arc::clone(&flag)));
            let torn_res = execute_babl_f_with_ports_and_interrupt(
                &draft_cmd,
                &mut r_torn,
                &clock,
                &temp_id,
                &flag,
            );
            assert_eq!(torn_res, Err(RunnerError::Interrupted));
            assert_eq!(fs::read(&q_log).ok()?, torn_bytes);

            drop(fs::remove_dir_all(&dir));
            Some(())
        })();
        assert_eq!(checked, Some(()));
    }
}
