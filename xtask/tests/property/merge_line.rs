use std::collections::BTreeSet;

use proptest::prelude::*;

use super::tests::scripted_steps;
use super::*;

fn sha(value: u32) -> Result<FullGitSha, TestCaseError> {
    FullGitSha::try_new(format!("{value:040x}")).map_err(|err| TestCaseError::fail(err.to_string()))
}

fn number(value: u32) -> Result<PullRequestNumber, TestCaseError> {
    PullRequestNumber::from_u32(value).ok_or_else(|| TestCaseError::fail("invalid PR number"))
}

fn place(value: u32) -> Result<QueuePlace, TestCaseError> {
    QueuePlace::from_u32(value).ok_or_else(|| TestCaseError::fail("invalid place"))
}

/// Check each step of one call against the state that it was decided from.
fn check_steps(
    seen: &LineObservation,
    steps: &[LineStep],
    conflicts: &BTreeSet<PullRequestNumber>,
) -> Result<(), TestCaseError> {
    let landing: Vec<_> = steps
        .iter()
        .filter_map(|step| match step {
            LineStep::FastForward(green) => Some(green),
            _ => None,
        })
        .collect();
    // The base only moves along merges that were built on each other.
    let mut reached = vec![&seen.base];
    for green in &landing {
        let queued = seen
            .pulls
            .iter()
            .find(|pull| pull.number == green.number())
            .and_then(|pull| pull.queued.as_ref())
            .ok_or_else(|| TestCaseError::fail("landing a PR outside the line"))?;
        prop_assert_eq!(Some(&&queued.first_parent), reached.last());
        prop_assert_eq!(&queued.merge, green.merge());
        for ahead in &seen.pulls {
            if ahead.queued.as_ref().is_some_and(|other| other.place < queued.place) {
                let left = steps.iter().any(
                    |step| matches!(step, LineStep::TakeOut { pull, .. } if *pull == ahead.number),
                );
                let landed = landing.iter().any(|other| other.number() == ahead.number);
                prop_assert!(left || landed, "PR #{} was overtaken", ahead.number);
            }
        }
        reached.push(green.merge());
    }
    let mut joining = Vec::new();
    for pull in &seen.pulls {
        let number = pull.number;
        let taken = |reason| steps.contains(&LineStep::TakeOut { pull: number, reason });
        let failed = |build| matches!(build, BuildState::Failed | BuildState::Cancelled);
        let Some(queued) = &pull.queued else {
            if pull.ready && pull.feature_build == BuildState::Passed {
                joining.push(number);
            }
            prop_assert_eq!(
                steps.contains(&LineStep::Blocked { pull: number }),
                conflicts.contains(&number)
            );
            continue;
        };
        prop_assert_eq!(taken(TakeOutReason::NotReady), !pull.ready);
        prop_assert_eq!(
            taken(TakeOutReason::FeatureBuild),
            pull.ready && failed(pull.feature_build)
        );
        prop_assert_eq!(taken(TakeOutReason::Conflict), conflicts.contains(&number));
        // A failure counts only if everything below the commit passed.
        let blamed = pull.ready
            && !failed(pull.feature_build)
            && reached.iter().any(|commit| **commit == queued.first_parent);
        prop_assert_eq!(taken(TakeOutReason::Failed), blamed && queued.build == BuildState::Failed);
        prop_assert_eq!(
            taken(TakeOutReason::Cancelled),
            blamed && queued.build == BuildState::Cancelled
        );
    }
    // Each PR joins behind the one that joined before it.
    let mut last_joined = None;
    for step in steps {
        if let LineStep::Join { pull, on } = step {
            prop_assert!(last_joined.is_none_or(|last| *on == LineParent::After(last)));
            last_joined = Some(*pull);
        }
    }
    joining.sort_unstable();
    let joined: Vec<_> = steps
        .iter()
        .filter_map(|step| match step {
            LineStep::Join { pull, .. } | LineStep::Blocked { pull } => Some(*pull),
            _ => None,
        })
        .collect();
    prop_assert_eq!(joined, joining);
    Ok(())
}

struct Simulation {
    seen: LineObservation,
    next_place: u32,
    next_commit: u32,
    repair: PullRequestNumber,
    repair_pending: bool,
    repaired: bool,
    applied_place: u32,
    landed: BTreeSet<PullRequestNumber>,
}

impl Simulation {
    fn new(count: u32, repair: u32) -> Result<Self, TestCaseError> {
        let pulls = (1..=count)
            .rev()
            .map(|raw| {
                Ok(LinePull {
                    number: number(raw)?,
                    feature_head: sha(raw)?,
                    feature_build: BuildState::Running,
                    ready: true,
                    queued: None,
                })
            })
            .collect::<Result<_, TestCaseError>>()?;
        let mut simulation = Self {
            seen: LineObservation { base: sha(100)?, pulls },
            next_place: 1,
            next_commit: 200,
            repair: number(repair)?,
            repair_pending: false,
            repaired: false,
            applied_place: 0,
            landed: BTreeSet::new(),
        };
        simulation.stack(simulation.repair, LineParent::Base)?;
        let follower = number(repair + 1)?;
        let last = number(repair + 2)?;
        simulation.stack(follower, LineParent::After(simulation.repair))?;
        simulation.stack(last, LineParent::After(follower))?;
        for number in [follower, last] {
            simulation.queued_mut(number)?.build = BuildState::Failed;
        }
        Ok(simulation)
    }

    fn queued_mut(&mut self, number: PullRequestNumber) -> Result<&mut QueuedMerge, TestCaseError> {
        self.seen
            .pulls
            .iter_mut()
            .find(|pull| pull.number == number)
            .and_then(|pull| pull.queued.as_mut())
            .ok_or_else(|| TestCaseError::fail(format!("missing queued PR #{number}")))
    }

    fn stack(&mut self, number: PullRequestNumber, on: LineParent) -> Result<(), TestCaseError> {
        let first_parent = match on {
            LineParent::Base => &self.seen.base,
            LineParent::After(parent) => {
                &self
                    .seen
                    .pulls
                    .iter()
                    .find(|pull| pull.number == parent)
                    .and_then(|pull| pull.queued.as_ref())
                    .ok_or_else(|| {
                        TestCaseError::fail(format!("missing stack parent PR #{parent}"))
                    })?
                    .merge
            }
        }
        .clone();
        let pull = self
            .seen
            .pulls
            .iter_mut()
            .find(|pull| pull.number == number)
            .ok_or_else(|| TestCaseError::fail(format!("missing PR #{number}")))?;
        let place = if let Some(queued) = &pull.queued {
            queued.place
        } else {
            let place = place(self.next_place)?;
            self.next_place += 1;
            place
        };
        self.next_commit += 1;
        pull.queued = Some(QueuedMerge {
            place,
            first_parent,
            merge: sha(self.next_commit)?,
            build: BuildState::Running,
        });
        Ok(())
    }

    fn apply(&mut self, step: LineStep) -> Result<(), TestCaseError> {
        match step {
            LineStep::FastForward(green) => {
                let pull = self
                    .seen
                    .pulls
                    .iter()
                    .find(|pull| pull.number == green.number())
                    .ok_or_else(|| TestCaseError::fail("landing a missing PR"))?;
                let queued = pull
                    .queued
                    .as_ref()
                    .ok_or_else(|| TestCaseError::fail("landing an unqueued PR"))?;
                prop_assert_eq!(&queued.first_parent, &self.seen.base);
                prop_assert_eq!(&queued.merge, green.merge());
                prop_assert_eq!(queued.build, BuildState::Passed);
                prop_assert_eq!(pull.feature_build, BuildState::Passed);
                prop_assert!(queued.place.as_u32() > self.applied_place);
                prop_assert!(self.landed.insert(green.number()));
                self.applied_place = queued.place.as_u32();
                self.seen.base = green.merge().clone();
                self.seen.pulls.retain(|pull| pull.number != green.number());
            }
            LineStep::Join { pull, on } | LineStep::Restack { pull, on } => self.stack(pull, on)?,
            LineStep::TakeOut { pull, reason } => {
                let owner_must_repair = pull == self.repair
                    && matches!(reason, TakeOutReason::Failed | TakeOutReason::Cancelled);
                if owner_must_repair {
                    prop_assert_eq!(pull, self.repair);
                    prop_assert!(!self.repaired && !self.repair_pending);
                    self.repair_pending = true;
                }
                let entry = self
                    .seen
                    .pulls
                    .iter_mut()
                    .find(|entry| entry.number == pull)
                    .ok_or_else(|| TestCaseError::fail("removing a missing PR"))?;
                if owner_must_repair {
                    entry.ready = false;
                }
                entry.queued = None;
            }
            LineStep::Blocked { .. } | LineStep::Wait { .. } => {}
        }
        Ok(())
    }

    fn receive_build_events(&mut self, tick: u32, seed: u32) -> Result<(), TestCaseError> {
        if tick == 3 {
            // An unrelated movement of the base invalidates older first-parent paths.
            self.seen.base = sha(120)?;
        }
        for pull in &mut self.seen.pulls {
            let event = seed.rotate_left(tick).wrapping_add(pull.number.as_u32());
            if tick < 2 && pull.number == self.repair {
                if let Some(queued) = &mut pull.queued {
                    queued.build = if tick == 0 {
                        BuildState::Running
                    } else if seed.is_multiple_of(2) {
                        BuildState::Cancelled
                    } else {
                        BuildState::Failed
                    };
                }
                continue;
            }
            if tick < 2
                && (1..=2).contains(&pull.number.as_u32().wrapping_sub(self.repair.as_u32()))
            {
                continue;
            }
            if (4..8).contains(&tick) && pull.number != self.repair {
                pull.ready = event % 5 != 0;
                if event % 7 == 0 {
                    pull.feature_build = if event.is_multiple_of(2) {
                        BuildState::Failed
                    } else {
                        BuildState::Cancelled
                    };
                    continue;
                }
            } else if tick >= 8 {
                pull.ready = true;
            }
            if pull.number == self.repair && self.repair_pending {
                pull.feature_head = sha(150)?;
                pull.feature_build = BuildState::Running;
                pull.ready = true;
                self.repair_pending = false;
                self.repaired = true;
            } else if tick >= 6 || event % 4 < 2 {
                pull.feature_build = BuildState::Passed;
            }
            if let Some(queued) = &mut pull.queued
                && matches!(queued.build, BuildState::Running | BuildState::Missing)
            {
                // Checks can disappear or cancel before a build returns a result.
                if tick < 12 && event % 5 == 0 && pull.number != self.repair {
                    queued.build = BuildState::Cancelled;
                } else if tick < 12 && event % 7 == 0 {
                    queued.build = BuildState::Missing;
                } else if tick >= 12 || event % 3 == 0 {
                    queued.build = if pull.number == self.repair && !self.repaired {
                        BuildState::Failed
                    } else {
                        BuildState::Passed
                    };
                }
            }
        }
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1024))]

    #[test]
    fn merge_line_converges_after_delays_restack_and_repair(
        seed in any::<u32>(), count in 4u32..9, repair_selector in any::<u32>(),
    ) {
        let repair = 1 + repair_selector % (count - 3);
        let closed = number(count)?;
        let mut simulation = Simulation::new(count, repair)?;
        for tick in 0..100 {
            if tick == 1 {
                simulation.seen.pulls.retain(|pull| pull.number != closed);
            }
            simulation.receive_build_events(tick, seed)?;
            let mut conflicts = BTreeSet::new();
            let mut merges_cleanly = |kept: &[PullRequestNumber], pull: PullRequestNumber| {
                let transient_conflict = (3..9).contains(&tick)
                    && pull != simulation.repair
                    && (kept.len() as u64 + u64::from(pull.as_u32() + seed % 13)).is_multiple_of(5);
                if transient_conflict {
                    conflicts.insert(pull);
                }
                Ok::<_, TestCaseError>(!transient_conflict)
            };
            let steps = scripted_steps(&simulation.seen, &mut merges_cleanly)?;
            if tick == 0 {
                // The earlier build has no result yet. This failure cannot be attributed
                // to the healthy PR until the earlier build is known to pass.
                prop_assert!(steps.contains(&LineStep::Wait { pull: number(repair + 1)? }), "healthy PR should wait");
                prop_assert!(steps.contains(&LineStep::Restack {
                    pull: number(repair + 2)?, on: LineParent::After(number(repair)?),
                }), "the second failed follower should restack on the unchanged merge");
            }
            if tick == 1 {
                let healthy = number(repair + 1)?;
                prop_assert!(steps.iter().any(|step| matches!(step,
                    LineStep::Restack { pull, .. } if *pull == healthy)), "healthy PR should restack");
            }
            // Reopening the observation and permuting the incoming PR list changes no step.
            simulation.seen.pulls.reverse();
            prop_assert_eq!(scripted_steps(&simulation.seen, &mut merges_cleanly)?, steps.clone());
            check_steps(&simulation.seen, &steps, &conflicts)?;
            for step in steps {
                let base_moves = matches!(step, LineStep::FastForward(_));
                simulation.apply(step)?;
                if base_moves {
                    // Later steps describe the old observation. Re-read the line
                    // after advancing the base, as an interrupted caller would.
                    break;
                }
            }
            if simulation.seen.pulls.is_empty() {
                break;
            }
        }

        prop_assert!(simulation.seen.pulls.is_empty(), "stuck with {:?}", simulation.seen.pulls);
        prop_assert!(simulation.repaired);
        prop_assert_eq!(simulation.landed.len(), (count - 1) as usize);
        prop_assert!(!simulation.landed.contains(&closed));
    }
}

proptest! {
    #[test]
    fn cyclic_failure_evidence_is_rebuilt_and_trial_errors_are_forwarded(raw in 1..100u32) {
        let pr = number(raw)?;
        let base = sha(100)?;
        let merge = sha(101)?;
        let mut pull = LinePull {
            number: pr,
            feature_head: sha(raw)?,
            feature_build: BuildState::Passed,
            ready: true,
            queued: Some(QueuedMerge {
                place: place(1)?,
                first_parent: merge.clone(),
                merge: merge.clone(),
                build: BuildState::Failed,
            }),
        };
        let mut seen = LineObservation { base: base.clone(), pulls: vec![pull.clone()] };
        prop_assert_eq!(scripted_steps(&seen, &mut |_, _| Ok::<_, TestCaseError>(true))?,
            vec![LineStep::Restack { pull: pr, on: LineParent::Base }]);
        let trial_error = format!("trial failed for PR #{raw}");
        let mut fail = |_: &[PullRequestNumber], _| Err(TestCaseError::fail(trial_error.clone()));
        prop_assert!(scripted_steps(&seen, &mut fail)
            .is_err_and(|err| matches!(err, TestCaseError::Fail(reason) if reason.message() == trial_error)));
        if let Some(queued) = &mut pull.queued {
            queued.first_parent = sha(999)?;
        }
        seen.pulls = vec![pull.clone()];
        prop_assert_eq!(scripted_steps(&seen, &mut |_, _| Ok::<_, TestCaseError>(true))?,
            vec![LineStep::Restack { pull: pr, on: LineParent::Base }]);
        pull.queued = None;
        seen.pulls = vec![pull];
        prop_assert!(scripted_steps(&seen, &mut fail)
            .is_err_and(|err| matches!(err, TestCaseError::Fail(reason) if reason.message() == trial_error)));
    }
}

proptest! {
    #[test]
    fn middle_failure_leaves_after_predecessor_passes_and_replaced_feature_rejoins(
        first in 1..20u32, hang_ticks in 1..10u32,
    ) {
        let mut line = Simulation::new(first + 2, first)?;
        let owner = number(first)?;
        let middle = number(first + 1)?;
        let replacing = number(first + 2)?;
        line.seen.pulls.retain(|pull| pull.number >= owner);
        for pull in &mut line.seen.pulls {
            pull.feature_build = BuildState::Passed;
        }
        let mut clean = |_: &[PullRequestNumber], _| Ok::<_, TestCaseError>(true);
        for _ in 0..hang_ticks {
            let steps = scripted_steps(&line.seen, &mut clean)?;
            prop_assert_eq!(&steps[0], &LineStep::Wait { pull: owner });
            prop_assert_eq!(&steps[1], &LineStep::Wait { pull: middle });
        }
        line.queued_mut(owner)?.build = BuildState::Passed;
        let steps = scripted_steps(&line.seen, &mut clean)?;
        prop_assert!(matches!(&steps[0], LineStep::FastForward(green) if green.number() == owner));
        line.apply(steps[0].clone())?;
        let steps = scripted_steps(&line.seen, &mut clean)?;
        prop_assert_eq!(&steps[0], &LineStep::TakeOut { pull: middle, reason: TakeOutReason::Failed });
        // The owner pushes a new feature head in place of the old queued commit.
        let changed = line.seen.pulls.iter_mut().find(|pull| pull.number == replacing)
            .ok_or_else(|| TestCaseError::fail("missing changed PR"))?;
        prop_assert!(changed.queued.take().is_some());
        changed.feature_head = sha(150 + first)?;
        changed.feature_build = BuildState::Running;
        let steps = scripted_steps(&line.seen, &mut clean)?;
        prop_assert_eq!(steps, vec![LineStep::TakeOut { pull: middle, reason: TakeOutReason::Failed }]);
        line.seen.pulls.retain(|pull| pull.number != middle);
        line.seen.pulls[0].feature_build = BuildState::Passed;
        let steps = scripted_steps(&line.seen, &mut clean)?;
        prop_assert_eq!(steps, vec![LineStep::Join { pull: replacing, on: LineParent::Base }]);
    }
}

proptest! {
    #[test]
    fn equal_places_follow_pr_numbers_in_any_input_order(
        first in 1..40u32, second in 41..90u32, reverse in any::<bool>(),
    ) {
        let mut pulls = Vec::new();
        for (raw, parent, merge) in [(first, 100, 101), (second, 101, 102)] {
            pulls.push(LinePull {
                number: number(raw)?,
                feature_head: sha(raw)?,
                feature_build: BuildState::Passed,
                ready: true,
                queued: Some(QueuedMerge {
                    place: place(1)?,
                    first_parent: sha(parent)?,
                    merge: sha(merge)?,
                    build: BuildState::Passed,
                }),
            });
        }
        if reverse {
            pulls.reverse();
        }
        let steps = scripted_steps(
            &LineObservation { base: sha(100)?, pulls },
            &mut |_, _| Err(TestCaseError::fail("no PR needs a trial merge")),
        )?;
        let landing: Vec<_> = steps.iter().filter_map(|step| match step {
            LineStep::FastForward(green) => Some(green.number()),
            _ => None,
        }).collect();
        prop_assert_eq!(landing, vec![number(first)?, number(second)?]);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2048))]

    #[test]
    fn steps_follow_the_rules_for_any_line(
        entries in prop::collection::vec(
            (0..8u8, 0..9u8, 0..12u8, 0..10u8, any::<bool>()), 1..8,
        ),
        waiting in prop::collection::vec((any::<bool>(), any::<bool>()), 0..4),
        reverse in any::<bool>(),
    ) {
        let state = |raw: u8| match raw {
            0 => BuildState::Failed,
            1 => BuildState::Cancelled,
            2 => BuildState::Running,
            3 => BuildState::Missing,
            _ => BuildState::Passed,
        };
        let mut seen = LineObservation { base: sha(100)?, pulls: Vec::new() };
        let mut conflicting = BTreeSet::new();
        let mut previous = seen.base.clone();
        for (raw, (parent, build, feature, draft, conflict)) in (1..).zip(entries) {
            let merge = sha(200 + raw)?;
            seen.pulls.push(LinePull {
                number: number(raw)?,
                feature_head: sha(raw)?,
                feature_build: state(feature),
                ready: draft != 0,
                queued: Some(QueuedMerge {
                    place: place(raw)?,
                    first_parent: match parent {
                        0 => sha(99)?,
                        1 => seen.base.clone(),
                        _ => previous,
                    },
                    merge: merge.clone(),
                    build: state(build),
                }),
            });
            if conflict {
                conflicting.insert(number(raw)?);
            }
            previous = merge;
        }
        for (raw, (ready, conflict)) in (50..).zip(waiting) {
            seen.pulls.push(LinePull {
                number: number(raw)?,
                feature_head: sha(raw)?,
                feature_build: BuildState::Passed,
                ready,
                queued: None,
            });
            if conflict {
                conflicting.insert(number(raw)?);
            }
        }
        if reverse {
            seen.pulls.reverse();
        }
        let mut conflicts = BTreeSet::new();
        let steps = scripted_steps(&seen, &mut |_, pull| {
            let conflict = conflicting.contains(&pull);
            if conflict {
                conflicts.insert(pull);
            }
            Ok::<_, TestCaseError>(!conflict)
        })?;
        check_steps(&seen, &steps, &conflicts)?;
    }
}

proptest! {
    #[test]
    fn chain_lands_only_while_every_earlier_merge_lands(
        links in prop::collection::vec((0..8u8, 0..8u8, 0..8u8, 0..8u8), 1..8),
    ) {
        let state = |raw: u8| match raw {
            0 => BuildState::Failed,
            1 => BuildState::Cancelled,
            2 => BuildState::Running,
            3 => BuildState::Missing,
            _ => BuildState::Passed,
        };
        let base = sha(100)?;
        let merges = (1..).zip(&links).map(|(raw, _)| sha(200 + raw)).collect::<Result<Vec<_>, _>>()?;
        let stale = sha(99)?;
        let mut chain = LandingChain::new(&base);
        let mut tip = Some(&base);
        let mut lands = true;
        for ((raw, merge), (feature, build, parent, restack)) in (1..).zip(&merges).zip(links) {
            let first_parent = if parent == 0 { &stale } else { tip.unwrap_or(&base) };
            let out = chain.extend(number(raw)?, merge, state(feature), state(build), first_parent);
            if tip == Some(first_parent) {
                lands = lands
                    && state(feature) == BuildState::Passed
                    && state(build) == BuildState::Passed;
                tip = Some(merge);
                match out {
                    Extension::Lands(green) => {
                        prop_assert!(lands);
                        prop_assert_eq!(green.number(), number(raw)?);
                        prop_assert_eq!(green.merge(), merge);
                    }
                    Extension::Waits => prop_assert!(!lands),
                    Extension::OffTip => prop_assert!(false, "the parent is the tip"),
                }
            } else {
                prop_assert_eq!(out, Extension::OffTip);
            }
            if restack == 0 {
                chain.restack();
                tip = None;
            }
        }
    }
}
