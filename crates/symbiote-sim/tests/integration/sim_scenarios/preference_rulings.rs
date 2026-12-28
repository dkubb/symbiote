//! Preference rules that change by evidence and human rulings, replayed from the signal log.
//!
//! Each seed has a few rules and a log. Observations, proposals and tensions come in, and a
//! person rules on them, often on a claim that is gone, already decided, or not there. As the
//! command line does it, the rules are read from the log before each ruling, and the log is
//! written as lines and read back. A small account of the claims and rules, with transition
//! tables of its own, says what must happen.
//!
//! Oracles:
//! - a ruling is recorded or refused as the account says, and a refused one changes nothing;
//! - the rules right after a ruling are the rules that a replay of the log gives;
//! - each observation that is not decided is in one cluster, with its evidence, and no cluster
//!   goes to a weaker layer;
//! - proposals name only active rules, have the score of their evidence, and stand in its order;
//! - each contested, foreign, or disconfirming signal is in the lane for challenges;
//! - each overlap of two active rules is found, and only a replacement that is stronger, tested,
//!   and without a surviving mutant may retire a rule.

use std::collections::{BTreeMap, BTreeSet};

use symbiote_babl::{
    AffectedCrates, CausalParents, ClaimStatus, CrateName, FailureClass, FormatVersion, GitOid,
    HumanVerdict, LinkedTags, MutantSpec, MutationExitCheck, ObservationPayload,
    PreferenceAlignmentKind, PreferenceRule, PreferenceStatus, PreferenceTension, PreventionLayer,
    PromotionPlan, PromotionReport, ProposalPayload, RationaleText, ReproWitness, RequirementTag,
    RetirementGateStatus, RuleId, RulingError, RulingRequest, SignalBody, SignalEvent,
    SignalEventParams, SignalLane, SignalLog, SignalSource, SignalSummary, TradeOffCaseStudy,
    WorkStratum, analyze_signal_log, apply_human_ruling, plan_promotions,
    resolve_preference_states,
};
use symbiote_event_log::EventId;
use symbiote_runtime::{decode_babl_signal_log, encode_babl_signal_record};
use symbiote_sim::{OracleError, SimError, SimRng};

const STEPS: usize = 40;
const MACHINE: u16 = 1;
const PERSON: u16 = 14;
const CRATES: [&str; 4] = ["symbiote-kernel", "symbiote-petri", "symbiote-babl", "xtask"];
const TAGS: [&str; 4] = ["@SIM-30", "@SIM-32", "@BABL-13", "@BABL-14"];
const TOPICS: [&str; 3] = ["topic:a", "boundary_invariant_violation", "static_policy_violation"];

/// How often each case was reached in a seed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PreferenceRulingReport {
    recorded: usize,
    refused: usize,
    superseded: usize,
    retired: usize,
    reactivated: usize,
    gates_open: usize,
    gates_shut: usize,
}

const fn fail(field: &'static str) -> SimError {
    SimError::Oracle(OracleError::StateMismatch { field })
}

fn check(holds: bool, field: &'static str) -> Result<(), SimError> {
    if holds { Ok(()) } else { Err(fail(field)) }
}

fn made<T, E>(result: Result<T, E>) -> Result<T, SimError> {
    result.map_err(|_err| fail("preference_rulings_setup"))
}

fn pick<T: Copy>(rng: &mut SimRng, from: &[T]) -> T {
    from[rng.next_usize_below(from.len())]
}

fn some_of(rng: &mut SimRng, from: &[&'static str]) -> Vec<&'static str> {
    from.iter().copied().filter(|_| rng.chance_percent(30)).collect()
}

fn crates(names: &[&str]) -> Result<AffectedCrates, SimError> {
    let names: Result<_, _> = names.iter().map(|name| CrateName::try_new((*name).into())).collect();
    made(AffectedCrates::try_new(made(names)?))
}

fn tags(names: &[&str]) -> Result<LinkedTags, SimError> {
    let names: Result<_, _> = names.iter().map(|name| RequirementTag::parse(name)).collect();
    made(LinkedTags::try_new(made(names)?))
}

fn rule_id(index: usize) -> Result<RuleId, SimError> {
    made(RuleId::try_new(format!("rule:{index}")))
}

fn text(raw: &str) -> Result<RationaleText, SimError> {
    made(RationaleText::try_new(raw.into()))
}

fn oid() -> Result<GitOid, SimError> {
    made(GitOid::try_new("a".repeat(40)))
}

pub(crate) const fn status_after(verdict: HumanVerdict) -> ClaimStatus {
    match verdict {
        HumanVerdict::Accepted | HumanVerdict::Modified => ClaimStatus::Accepted,
        HumanVerdict::Superseded => ClaimStatus::Superseded,
        HumanVerdict::Rejected => ClaimStatus::Rejected,
        HumanVerdict::Contested => ClaimStatus::Contested,
        HumanVerdict::Deferred => ClaimStatus::Proposed,
    }
}

pub(crate) const fn may_become(from: ClaimStatus, to: ClaimStatus) -> bool {
    use ClaimStatus::{Accepted, Contested, Inferred, Observed, Proposed, Rejected, Superseded};
    match from {
        Observed => matches!(to, Inferred | Proposed | Contested | Rejected),
        Inferred => matches!(to, Proposed | Contested | Superseded | Rejected),
        Proposed => matches!(to, Accepted | Contested | Superseded | Rejected),
        Contested => matches!(to, Proposed | Accepted | Superseded | Rejected),
        Accepted => matches!(to, Contested | Superseded),
        Superseded | Rejected => false,
    }
}

const fn is_over(status: PreferenceStatus) -> bool {
    matches!(status, PreferenceStatus::Superseded | PreferenceStatus::Retired)
}

/// Whether the verdict lets the ruling change preference rules (via trade-off or supersession).
const fn agrees(verdict: HumanVerdict) -> bool {
    matches!(verdict, HumanVerdict::Accepted | HumanVerdict::Modified | HumanVerdict::Superseded)
}

const fn strength(layer: PreventionLayer) -> u8 {
    match layer {
        PreventionLayer::TypeShape => 5,
        PreventionLayer::BoundaryProof => 4,
        PreventionLayer::DeterministicTool => 3,
        PreventionLayer::Evaluation => 2,
        PreventionLayer::Guidance => 1,
    }
}

const fn rank(stratum: WorkStratum) -> u32 {
    match stratum {
        WorkStratum::L4 => 4,
        WorkStratum::L3 => 3,
        WorkStratum::L2 => 2,
        WorkStratum::L1 => 1,
    }
}

/// What the tests of a replacement say about retiring the weaker rule.
const fn gate(stronger: bool, tested: u32, killed: u32) -> RetirementGateStatus {
    if !stronger {
        RetirementGateStatus::ReplacementNotStronger
    } else if killed > tested {
        RetirementGateStatus::InvalidMutationCounts
    } else if tested == 0 {
        RetirementGateStatus::PendingMutationEvidence
    } else if killed < tested {
        RetirementGateStatus::SurvivingMutantsRemain
    } else {
        RetirementGateStatus::Satisfied
    }
}

/// Why a ruling must be refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refusal {
    UnknownTarget,
    Claim,
    Gate,
    Contradiction,
    Rule,
    Admission,
}

const fn refusal(error: &RulingError) -> Refusal {
    match error {
        RulingError::UnknownTargetEvent { .. } => Refusal::UnknownTarget,
        RulingError::InvalidClaimTransition { .. } => Refusal::Claim,
        RulingError::RetirementGateUnsatisfied { .. } => Refusal::Gate,
        RulingError::ContradictoryRuleTransition { .. } => Refusal::Contradiction,
        RulingError::InvalidPreferenceTransition { .. } => Refusal::Rule,
        RulingError::AdmissionRefused { .. } => Refusal::Admission,
    }
}

/// One planned ruling, with rules by their index.
#[derive(Debug, Clone, Copy)]
struct Ruling {
    id: EventId,
    target: EventId,
    verdict: HumanVerdict,
    /// The rule that wins and the rule that yields.
    trade_off: Option<(usize, usize)>,
    supersedes: Option<usize>,
    /// Layers of the replacement and of the retired rule, tested and killed mutants.
    evidence: Option<(PreventionLayer, PreventionLayer, u32, u32)>,
}

impl Ruling {
    fn gate(&self) -> Option<RetirementGateStatus> {
        self.evidence
            .map(|(new, old, tested, killed)| gate(strength(new) > strength(old), tested, killed))
    }
}

/// One session of evidence and rulings, and the account of it.
#[derive(Debug)]
struct World {
    log: SignalLog,
    initial: Vec<PreferenceRule>,
    next_seq: BTreeMap<u16, u64>,
    claims: BTreeMap<EventId, ClaimStatus>,
    rules: Vec<PreferenceStatus>,
    report: PreferenceRulingReport,
}

impl World {
    fn new(rng: &mut SimRng) -> Result<Self, SimError> {
        let count = 3 + rng.next_usize_below(5);
        let mut initial = Vec::with_capacity(count);
        for index in 0..count {
            let other = rng.next_usize_below(count);
            initial.push(PreferenceRule {
                rule_id: rule_id(index)?,
                title: made(SignalSummary::try_new(format!("rule {index}")))?,
                stratum: pick(rng, WorkStratum::members()),
                layer: pick(rng, PreventionLayer::members()),
                status: PreferenceStatus::Active,
                topic: made(RuleId::try_new(pick(rng, &TOPICS).into()))?,
                affected_crates: crates(&some_of(rng, &CRATES))?,
                linked_tags: tags(&some_of(rng, &TAGS))?,
                supersedes_rule: (rng.chance_percent(20) && other != index)
                    .then(|| rule_id(other))
                    .transpose()?,
            });
        }
        Ok(Self {
            log: SignalLog::with_defaults(),
            rules: vec![PreferenceStatus::Active; count],
            initial,
            next_seq: BTreeMap::new(),
            claims: BTreeMap::new(),
            report: PreferenceRulingReport::default(),
        })
    }

    fn next_id(&self, producer: u16) -> Result<EventId, SimError> {
        made(EventId::try_new(producer, self.next_seq.get(&producer).copied().unwrap_or(1)))
    }

    /// Any known event, and sometimes one that does not exist.
    fn some_event(&self, rng: &mut SimRng) -> Result<EventId, SimError> {
        if self.claims.is_empty() || rng.chance_percent(5) {
            return made(EventId::try_new(99, 1));
        }
        let at = rng.next_usize_below(self.claims.len());
        self.claims.keys().nth(at).copied().ok_or_else(|| fail("preference_rulings_setup"))
    }

    fn contest(&mut self, index: usize) {
        if self.rules[index] == PreferenceStatus::Active {
            self.rules[index] = PreferenceStatus::Contested;
        }
    }

    /// Log one signal of a machine.
    fn signal(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let stratum = pick(rng, WorkStratum::members());
        let first = rng.next_usize_below(self.rules.len());
        let second = (first + 1 + rng.next_usize_below(self.rules.len() - 1)) % self.rules.len();
        let mut source = pick(rng, SignalSource::members());
        if source == SignalSource::HumanRuling {
            source = SignalSource::CrossReview;
        }
        let (status, body) = match rng.next_usize_below(10) {
            0..=5 => {
                let status = pick(rng, &[ClaimStatus::Observed, ClaimStatus::Inferred]);
                let summary = pick(
                    rng,
                    &["a soft limit was crossed", "clippy found it", "an unsafe block", "seen"],
                );
                let witness = match rng.next_usize_below(4) {
                    0 => Some(ReproWitness::SurvivingMutant {
                        mutant: made(MutantSpec::try_new("replace + with -".into()))?,
                        target_crate: made(CrateName::try_new(pick(rng, &CRATES).into()))?,
                        artifact_digest: None,
                    }),
                    1 => Some(self.backtest(rng, first)?),
                    _ => None,
                };
                let hint = rng.chance_percent(40).then(|| pick(rng, PreventionLayer::members()));
                (
                    status,
                    SignalBody::Observation(ObservationPayload {
                        summary: made(SignalSummary::try_new(summary.into()))?,
                        target_layer: hint,
                        witness,
                    }),
                )
            }
            6 | 7 => {
                let witness =
                    rng.chance_percent(80).then(|| self.backtest(rng, first)).transpose()?;
                let payload = ProposalPayload::try_new(
                    rule_id(first)?,
                    self.initial[first].layer,
                    None,
                    made(SignalSummary::try_new("a better check".into()))?,
                    text("why")?,
                    witness,
                );
                (ClaimStatus::Proposed, SignalBody::Proposal(made(payload)?))
            }
            _ => {
                let tension = PreferenceTension::try_new(
                    rule_id(first)?,
                    rule_id(second)?,
                    stratum,
                    text("both can't hold")?,
                );
                (ClaimStatus::Contested, SignalBody::PreferenceTension(made(tension)?))
            }
        };
        let is_tension = matches!(body, SignalBody::PreferenceTension(_));
        let event = made(SignalEvent::try_new(SignalEventParams {
            format_version: FormatVersion::V1,
            source,
            stratum,
            status,
            commit_oid: oid()?,
            affected_crates: crates(&some_of(rng, &CRATES))?,
            linked_tags: tags(&some_of(rng, &TAGS))?,
            causal_parents: CausalParents::empty(),
            body,
        }))?;
        let id = self.next_id(MACHINE)?;
        check(self.log.admit(id, event).is_ok(), "preference_rulings_signal_refused")?;
        let _first = self.next_seq.insert(MACHINE, id.seq() + 1);
        let _new = self.claims.insert(id, status);
        if is_tension {
            self.contest(first);
            self.contest(second);
        }
        Ok(())
    }

    fn backtest(&self, rng: &mut SimRng, rule: usize) -> Result<ReproWitness, SimError> {
        Ok(ReproWitness::HistoricalBacktest {
            fix_commit: oid()?,
            pre_fix_caught: rng.chance_percent(75),
            post_fix_false_positives: u32::from(rng.chance_percent(25)),
            detector_rule: self.initial[rule].rule_id.clone(),
        })
    }

    fn plan_ruling(&self, rng: &mut SimRng) -> Result<Ruling, SimError> {
        let count = self.rules.len();
        let first = rng.next_usize_below(count);
        let second = (first + 1 + rng.next_usize_below(count - 1)) % count;
        let used = self
            .log
            .accepted()
            .iter()
            .map(symbiote_event_log::Accepted::id)
            .find(|id| *id.producer() == PERSON && rng.chance_percent(5));
        let trade_off = rng.chance_percent(25).then_some((first, second));
        let evidence = rng.chance_percent(35).then(|| {
            let tested = if rng.chance_percent(80) { 3 } else { 0 };
            let killed = if rng.chance_percent(80) { tested } else { 1 };
            let old = pick(rng, PreventionLayer::members());
            let new = if rng.chance_percent(60) {
                PreventionLayer::TypeShape
            } else {
                pick(rng, PreventionLayer::members())
            };
            (new, old, tested, killed)
        });
        let odds = if evidence.is_some() { 90 } else { 30 };
        let supersedes = rng.chance_percent(odds).then(|| rng.next_usize_below(count));
        Ok(Ruling {
            id: used.map_or_else(|| self.next_id(PERSON), Ok)?,
            target: self.some_event(rng)?,
            verdict: pick(rng, HumanVerdict::members()),
            trade_off,
            supersedes,
            evidence,
        })
    }

    /// What the account says about `ruling`: the changed rules, or why it is refused.
    fn expect(&self, ruling: &Ruling) -> Result<BTreeMap<usize, PreferenceStatus>, Refusal> {
        let status = status_after(ruling.verdict);
        let from = *self.claims.get(&ruling.target).ok_or(Refusal::UnknownTarget)?;
        if !may_become(from, status) {
            return Err(Refusal::Claim);
        }
        let gate = ruling.gate();
        if agrees(ruling.verdict)
            && gate.is_some_and(|gate| gate != RetirementGateStatus::Satisfied)
        {
            return Err(Refusal::Gate);
        }
        if agrees(ruling.verdict)
            && ruling.trade_off.is_some_and(|(wins, _)| ruling.supersedes == Some(wins))
        {
            return Err(Refusal::Contradiction);
        }
        let mut changed = BTreeMap::new();
        if let Some((wins, yields)) = ruling.trade_off.filter(|_| agrees(ruling.verdict)) {
            if is_over(self.rules[yields]) {
                return Err(Refusal::Rule);
            }
            let _new = changed.insert(yields, PreferenceStatus::Superseded);
            if self.rules[wins] == PreferenceStatus::Contested {
                let _new = changed.insert(wins, PreferenceStatus::Active);
            }
        }
        if let Some(old) = ruling.supersedes.filter(|_| agrees(ruling.verdict)) {
            if is_over(self.rules[old]) {
                return Err(Refusal::Rule);
            }
            if changed.get(&old) != Some(&PreferenceStatus::Superseded) {
                let next = if gate.is_some() {
                    PreferenceStatus::Retired
                } else {
                    PreferenceStatus::Superseded
                };
                let _old = changed.insert(old, next);
            }
        }
        if self.claims.contains_key(&ruling.id) {
            return Err(Refusal::Admission);
        }
        Ok(changed)
    }

    fn rule(&mut self, rng: &mut SimRng) -> Result<(), SimError> {
        let ruling = self.plan_ruling(rng)?;
        let expected = self.expect(&ruling);
        let study = |(wins, yields)| {
            made(TradeOffCaseStudy::try_new(
                rule_id(wins)?,
                rule_id(yields)?,
                WorkStratum::L2,
                text("it matters more")?,
                text("here")?,
            ))
        };
        let rationale = match rng.next_usize_below(4) {
            0 => text(&"r".repeat(4096))?,
            1 => text("quotes [retires=rule:0] [supersedes=rule:1] without changing rules")?,
            _ => text("the reason")?,
        };
        let request = RulingRequest {
            event_id: ruling.id,
            target_event: ruling.target,
            verdict: ruling.verdict,
            commit_oid: oid()?,
            rationale,
            trade_off: ruling.trade_off.map(study).transpose()?,
            supersedes_rule: ruling.supersedes.map(rule_id).transpose()?,
            retirement_gate: ruling.evidence.map(|(new, old, tested, killed)| MutationExitCheck {
                replacement_layer: new,
                retired_layer: old,
                mutants_tested: tested,
                mutants_killed: killed,
                witness: None,
            }),
        };
        let before = self.log.clone();
        let resolved = resolve_preference_states(&self.initial, &self.log);
        let mut live = resolved.clone();
        match (apply_human_ruling(&mut self.log, &mut live, request), expected) {
            (Ok(outcome), Ok(changed)) => {
                let _old = self.next_seq.insert(PERSON, ruling.id.seq() + 1);
                let status = status_after(ruling.verdict);
                let prior = self.claims.insert(ruling.target, status);
                let _new = self.claims.insert(ruling.id, status);
                check(
                    Some(outcome.prior_status) == prior
                        && outcome.resulting_status == status
                        && outcome.retirement_gate_status == ruling.gate(),
                    "preference_rulings_outcome",
                )?;
                for (index, next) in &changed {
                    self.rules[*index] = *next;
                    match next {
                        PreferenceStatus::Superseded => self.report.superseded += 1,
                        PreferenceStatus::Retired => self.report.retired += 1,
                        PreferenceStatus::Active | PreferenceStatus::Contested => {
                            self.report.reactivated += 1;
                        }
                    }
                }
                let named: Vec<_> = changed
                    .iter()
                    .map(|(index, next)| (self.initial[*index].rule_id.clone(), *next))
                    .collect();
                check(outcome.transitioned_rules == named, "preference_rulings_named_changes")?;
                check(self.has_rules(&live), "preference_rulings_live_rules")?;
                self.report.recorded += 1;
            }
            (Err(error), Err(want)) => {
                check(refusal(&error) == want, "preference_rulings_refusal_reason")?;
                check(live == resolved, "preference_rulings_refused_changed_rules")?;
                check(
                    self.log.accepted() == before.accepted(),
                    "preference_rulings_refused_changed_log",
                )?;
                self.report.refused += 1;
            }
            (Ok(_), Err(_)) => return Err(fail("preference_rulings_must_be_refused")),
            (Err(_), Ok(_)) => return Err(fail("preference_rulings_must_be_recorded")),
        }
        Ok(())
    }

    /// Whether `rules` are the first ones, each with the status of the account.
    fn has_rules(&self, rules: &[PreferenceRule]) -> bool {
        rules.len() == self.initial.len()
            && self.initial.iter().zip(&self.rules).zip(rules).all(|((first, status), rule)| {
                *rule == PreferenceRule { status: *status, ..first.clone() }
            })
    }

    /// Check the log, the rules, and all that is derived from them.
    fn check_all(&mut self) -> Result<(), SimError> {
        let lines: Vec<_> = self.log.accepted().iter().map(encode_babl_signal_record).collect();
        let read = decode_babl_signal_log(&lines.join("\n"));
        let read = read.map_err(|_err| fail("preference_rulings_log_unreadable"))?;
        check(read.accepted() == self.log.accepted(), "preference_rulings_log_changed")?;
        check(self.log.len() == self.claims.len(), "preference_rulings_events")?;
        for (id, status) in &self.claims {
            check(read.effective_status(*id) == Some(*status), "preference_rulings_claim")?;
        }
        let report = analyze_signal_log(&read, &self.initial);
        check(self.has_rules(&report.preferences), "preference_rulings_replayed_rules")?;
        self.check_clusters(&report)?;
        self.check_challenges(&report)?;
        self.check_findings(&report)?;
        self.check_gates(&report)?;
        let plan = plan_promotions(&read, &self.initial);
        self.check_plan(&report, &plan)
    }

    fn check_clusters(&self, report: &PromotionReport) -> Result<(), SimError> {
        let mut open = BTreeSet::new();
        for event in self.log.accepted() {
            let decided = matches!(
                self.claims.get(&event.id()),
                Some(ClaimStatus::Superseded | ClaimStatus::Rejected)
            );
            if matches!(event.payload().body(), SignalBody::Observation(_)) && !decided {
                let _new = open.insert(event.id());
            }
        }
        let mut seen = BTreeSet::new();
        for cluster in &report.clusters {
            let parents = cluster.causal_parents.as_slice();
            check(
                usize::from(cluster.recurrence_count) == parents.len() && !parents.is_empty(),
                "preference_rulings_recurrence",
            )?;
            check(
                strength(cluster.recommended_layer) >= strength(cluster.current_layer),
                "preference_rulings_weaker_layer",
            )?;
            for id in parents {
                check(seen.insert(*id), "preference_rulings_in_two_clusters")?;
                let event = self.log.get(*id).ok_or_else(|| fail("preference_rulings_parent"))?;
                let event = event.payload();
                let has_crates = event
                    .affected_crates()
                    .as_slice()
                    .iter()
                    .all(|c| cluster.affected_crates.contains(c));
                let has_tags =
                    event.linked_tags().as_slice().iter().all(|t| cluster.linked_tags.contains(t));
                check(
                    has_crates && has_tags && rank(cluster.stratum) >= rank(event.stratum()),
                    "preference_rulings_cluster_evidence",
                )?;
            }
        }
        check(seen == open, "preference_rulings_lost_observation")
    }

    fn check_challenges(&self, report: &PromotionReport) -> Result<(), SimError> {
        let mut want = BTreeSet::new();
        for event in self.log.accepted() {
            let payload = event.payload();
            let (is_tension, survives) = match payload.body() {
                SignalBody::Observation(seen) => {
                    (false, matches!(seen.witness, Some(ReproWitness::SurvivingMutant { .. })))
                }
                SignalBody::PreferenceTension(_) => (true, false),
                SignalBody::Proposal(_) | SignalBody::HumanRuling(_) => (false, false),
            };
            let from_dst = matches!(
                payload.source(),
                SignalSource::DstSweep | SignalSource::DstCov | SignalSource::DstMutants
            );
            if is_tension
                || self.claims.get(&event.id()) == Some(&ClaimStatus::Contested)
                || payload.source() == SignalSource::CrossReview
                || (survives && from_dst)
            {
                let _new = want.insert(event.id());
            }
        }
        let got: BTreeSet<_> = report.orthogonal_challenges.iter().map(|c| c.event_id).collect();
        check(
            got == want && got.len() == report.orthogonal_challenges.len(),
            "preference_rulings_challenges",
        )?;
        check(
            report.orthogonal_challenges.iter().all(|challenge| {
                challenge.lane == SignalLane::OrthogonalChallenge
                    && self.claims.get(&challenge.event_id) == Some(&challenge.effective_status)
            }),
            "preference_rulings_challenge_status",
        )
    }

    /// The active rules that overlap: the stronger one, the weaker one, and whether they differ.
    fn overlaps(&self) -> Vec<(usize, usize, bool)> {
        let mut found = Vec::new();
        for left in 0..self.rules.len() {
            for right in left + 1..self.rules.len() {
                let (one, two) = (&self.initial[left], &self.initial[right]);
                let is_active = self.rules[left] == PreferenceStatus::Active
                    && self.rules[right] == PreferenceStatus::Active;
                let related = one.topic == two.topic
                    || one.supersedes_rule.as_ref() == Some(&two.rule_id)
                    || two.supersedes_rule.as_ref() == Some(&one.rule_id);
                if is_active && related {
                    let (one, two) = (strength(one.layer), strength(two.layer));
                    let pair = if two > one { (right, left) } else { (left, right) };
                    found.push((pair.0, pair.1, one != two));
                }
            }
        }
        found
    }

    fn check_findings(&self, report: &PromotionReport) -> Result<(), SimError> {
        let mut want = Vec::new();
        for (first, second, differ) in self.overlaps() {
            let kind = if differ {
                PreferenceAlignmentKind::SupersededByStrongerLayer
            } else {
                PreferenceAlignmentKind::DuplicateAtSameLayer
            };
            want.push((kind, rule_id(first)?, rule_id(second)?));
        }
        for event in self.log.accepted() {
            let is_open = matches!(
                self.claims.get(&event.id()),
                Some(ClaimStatus::Contested | ClaimStatus::Proposed)
            );
            if let (SignalBody::PreferenceTension(tension), true) =
                (event.payload().body(), is_open)
            {
                let (one, two) = (tension.first_rule().clone(), tension.second_rule().clone());
                want.push((PreferenceAlignmentKind::ActiveTension, one, two));
            }
        }
        want.sort();
        let got: Vec<_> = report
            .alignment_findings
            .iter()
            .map(|f| (f.kind, f.primary_rule.clone(), f.secondary_rule.clone()))
            .collect();
        check(got == want, "preference_rulings_findings")
    }

    fn check_gates(&mut self, report: &PromotionReport) -> Result<(), SimError> {
        let pairs: Vec<_> = self.overlaps().into_iter().filter(|(_, _, differ)| *differ).collect();
        check(report.compaction_proposals.len() == pairs.len(), "preference_rulings_compactions")?;
        for (new, old, _) in pairs {
            let (stronger, weaker) = (&self.initial[new], &self.initial[old]);
            let proposal = report.compaction_proposals.iter().find(|proposal| {
                proposal.superseding_rule == stronger.rule_id
                    && proposal.retiring_rule == weaker.rule_id
            });
            let proposal = proposal.ok_or_else(|| fail("preference_rulings_compactions"))?;
            let (mut tested, mut killed) = (0u32, 0u32);
            for event in self.log.accepted() {
                let payload = event.payload();
                match payload.body() {
                    SignalBody::Proposal(proposed) if *proposed.rule_id() == stronger.rule_id => {
                        if let Some(witness @ ReproWitness::HistoricalBacktest { .. }) =
                            proposed.witness()
                        {
                            tested += 1;
                            killed += u32::from(witness.is_clean_backtest_catch());
                        }
                    }
                    SignalBody::Observation(seen)
                        if matches!(seen.witness, Some(ReproWitness::SurvivingMutant { .. })) =>
                    {
                        let named = payload.affected_crates().as_slice();
                        if weaker.affected_crates.is_empty()
                            || named.iter().any(|name| weaker.affected_crates.contains(name))
                        {
                            tested += 1;
                        }
                    }
                    SignalBody::Observation(_)
                    | SignalBody::Proposal(_)
                    | SignalBody::PreferenceTension(_)
                    | SignalBody::HumanRuling(_) => {}
                }
            }
            let want = if tested == 0 {
                RetirementGateStatus::PendingMutationEvidence
            } else if killed < tested {
                RetirementGateStatus::SurvivingMutantsRemain
            } else {
                RetirementGateStatus::Satisfied
            };
            check(
                proposal.mutation_exit_check.mutants_tested == tested
                    && proposal.mutation_exit_check.mutants_killed == killed
                    && proposal.gate_status == want,
                "preference_rulings_gate",
            )?;
            if want == RetirementGateStatus::Satisfied {
                self.report.gates_open += 1;
            } else {
                self.report.gates_shut += 1;
            }
        }
        Ok(())
    }

    fn expected_backtest_proposal_rules(&self) -> BTreeSet<RuleId> {
        let mut latest_prop: BTreeMap<RuleId, (EventId, usize)> = BTreeMap::new();
        let mut latest_bt: BTreeMap<RuleId, (usize, bool)> = BTreeMap::new();
        for (idx, acc) in self.log.accepted().iter().enumerate() {
            match acc.payload().body() {
                SignalBody::Proposal(prop) => {
                    let _ = latest_prop.insert(prop.rule_id().clone(), (acc.id(), idx));
                }
                SignalBody::HumanRuling(ruling) => {
                    for (prop_id, dec_idx) in latest_prop.values_mut() {
                        if *prop_id == ruling.target_event {
                            *dec_idx = idx;
                        }
                    }
                }
                SignalBody::Observation(obs) => {
                    if let Some(ReproWitness::HistoricalBacktest {
                        pre_fix_caught,
                        post_fix_false_positives,
                        detector_rule,
                        ..
                    }) = &obs.witness
                    {
                        let status = self
                            .claims
                            .get(&acc.id())
                            .copied()
                            .unwrap_or_else(|| acc.payload().status());
                        if !status.is_terminal() {
                            let clean = *pre_fix_caught && *post_fix_false_positives == 0;
                            let _ = latest_bt.insert(detector_rule.clone(), (idx, clean));
                        }
                    }
                }
                SignalBody::PreferenceTension(_) => {}
            }
        }
        latest_bt
            .into_iter()
            .filter_map(|(rule, (bt_idx, is_clean))| {
                if !is_clean {
                    return None;
                }
                let allowed = match latest_prop.get(&rule) {
                    None => true,
                    Some(&(prop_id, dec_idx)) => {
                        let st = self.claims.get(&prop_id).copied();
                        st.is_some_and(ClaimStatus::is_terminal) && bt_idx > dec_idx
                    }
                };
                allowed.then_some(rule)
            })
            .collect()
    }

    fn matched_active_preferences(
        &self,
        failure_class: FailureClass,
        stratum: WorkStratum,
        crates: &AffectedCrates,
        tags: &LinkedTags,
    ) -> Vec<RuleId> {
        let mut matched = Vec::new();
        for (rule, status) in self.initial.iter().zip(&self.rules) {
            let is_by_crate = rule.affected_crates.as_slice().iter().any(|c| crates.contains(c));
            let is_by_tag = rule.linked_tags.as_slice().iter().any(|t| tags.contains(t));
            let everywhere = rule.affected_crates.is_empty() && rule.stratum == stratum;
            let same_class = rule.topic.as_str() == class_name(failure_class);
            if *status == PreferenceStatus::Active
                && (is_by_crate || is_by_tag || same_class || everywhere)
            {
                matched.push(rule.rule_id.clone());
            }
        }
        matched
    }

    fn check_plan(&self, report: &PromotionReport, plan: &PromotionPlan) -> Result<(), SimError> {
        let expected_bt_rules = self.expected_backtest_proposal_rules();
        check(
            plan.proposals.len() == report.clusters.len() + expected_bt_rules.len(),
            "preference_rulings_proposals",
        )?;
        check(
            plan.orthogonal_challenges == report.orthogonal_challenges
                && plan.preferences == report.preferences,
            "preference_rulings_plan_differs",
        )?;
        let mut last = u32::MAX;
        let mut seen_bt_rules: BTreeSet<RuleId> = BTreeSet::new();
        for proposal in &plan.proposals {
            let evidence = &proposal.evidence;
            let (matched, score) = if proposal.cluster_id == *proposal.proposal.rule_id() {
                check(
                    expected_bt_rules.contains(&proposal.cluster_id),
                    "preference_rulings_unexpected_backtest_proposal",
                )?;
                let _ = seen_bt_rules.insert(proposal.cluster_id.clone());
                check(evidence.has_clean_backtest, "preference_rulings_backtest_clean")?;
                let matched = self.matched_active_preferences(
                    proposal.failure_class,
                    proposal.stratum,
                    &proposal.affected_crates,
                    &proposal.linked_tags,
                );
                let score = u32::from(evidence.recurrence_count) * 10
                    + u32::try_from(matched.len()).unwrap_or(u32::MAX) * 25
                    + u32::from(evidence.layer_gain) * 40
                    + rank(proposal.stratum) * 15
                    + 50;
                (matched, score)
            } else {
                let cluster = report.clusters.iter().find(|c| c.cluster_id == proposal.cluster_id);
                let cluster = cluster.ok_or_else(|| fail("preference_rulings_proposals"))?;
                let matched = self.matched_active_preferences(
                    cluster.failure_class,
                    cluster.stratum,
                    &cluster.affected_crates,
                    &cluster.linked_tags,
                );
                let gain = strength(cluster.recommended_layer) - strength(cluster.current_layer);
                let clean = cluster
                    .representative_witness
                    .as_ref()
                    .is_some_and(ReproWitness::is_clean_backtest_catch);
                let score = u32::from(cluster.recurrence_count) * 10
                    + u32::try_from(matched.len()).unwrap_or(u32::MAX) * 25
                    + u32::from(gain) * 40
                    + rank(cluster.stratum) * 15
                    + if clean { 50 } else { 0 };
                (matched, score)
            };
            check(evidence.matched_preference_rules == matched, "preference_rulings_matches")?;
            check(evidence.score == score && score <= last, "preference_rulings_score")?;
            check(proposal.lane == SignalLane::AlignmentRanked, "preference_rulings_lane")?;
            last = score;
        }
        check(seen_bt_rules == expected_bt_rules, "preference_rulings_missing_backtest_proposal")?;
        Ok(())
    }
}

const fn class_name(class: FailureClass) -> &'static str {
    match class {
        FailureClass::InvalidStateRepresentation => "invalid_state_representation",
        FailureClass::BoundaryInvariantViolation => "boundary_invariant_violation",
        FailureClass::StaticPolicyViolation => "static_policy_violation",
        FailureClass::OracleOrCoverageGap => "oracle_or_coverage_gap",
        FailureClass::ProcessGuidanceGap => "process_guidance_gap",
    }
}

/// Run one seed.
pub(crate) fn run_preference_ruling_chaos(seed: u64) -> Result<PreferenceRulingReport, SimError> {
    let mut rng = SimRng::from_u64(seed);
    let mut world = World::new(&mut rng)?;
    for _ in 0..STEPS {
        if rng.chance_percent(55) {
            world.signal(&mut rng)?;
        } else {
            world.rule(&mut rng)?;
        }
        world.check_all()?;
    }
    Ok(world.report)
}

/// Bound to `spec/features/sim.feature` (`@SIM-38`).
#[test]
fn rules_change_only_as_the_rulings_in_the_log_say() -> Result<(), SimError> {
    let mut sum = PreferenceRulingReport::default();
    for seed in 1..=60 {
        let report = run_preference_ruling_chaos(seed)?;
        check(report == run_preference_ruling_chaos(seed)?, "preference_rulings_not_repeatable")?;
        sum.recorded += report.recorded;
        sum.refused += report.refused;
        sum.superseded += report.superseded;
        sum.retired += report.retired;
        sum.reactivated += report.reactivated;
        sum.gates_open += report.gates_open;
        sum.gates_shut += report.gates_shut;
    }
    let reached = [
        sum.recorded,
        sum.refused,
        sum.superseded,
        sum.retired,
        sum.reactivated,
        sum.gates_open,
        sum.gates_shut,
    ];
    check(reached.iter().all(|count| *count >= 10), "preference_rulings_case_not_reached")
}
