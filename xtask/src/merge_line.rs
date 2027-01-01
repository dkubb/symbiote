//! Decide the next merge-line steps from one read-only observation.

use std::collections::BTreeMap;

use crate::domain::{FullGitSha, PullRequestNumber, QueuePlace};

use landing::{Extension, LandingChain};

pub(crate) use landing::GreenMerge;

/// The integration commit and stable place of a PR already in line.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct QueuedMerge {
    pub(crate) place: QueuePlace,
    pub(crate) first_parent: FullGitSha,
    pub(crate) merge: FullGitSha,
    pub(crate) build: BuildState,
}

/// A PR's feature build and, when queued, its separate integration build.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct LinePull {
    pub(crate) number: PullRequestNumber,
    pub(crate) feature_head: FullGitSha,
    pub(crate) feature_build: BuildState,
    pub(crate) ready: bool,
    pub(crate) queued: Option<QueuedMerge>,
}

impl LinePull {
    pub(crate) fn can_join(&self) -> bool {
        self.queued.is_none() && self.ready && self.feature_build == BuildState::Passed
    }
}

/// What a PR would be stacked on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LineParent {
    Base,
    After(PullRequestNumber),
}

/// A PR needs repair before joining again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TakeOutReason {
    Failed,
    Cancelled,
    Conflict,
    NotReady,
    FeatureBuild,
}

/// One proposed action. Reobserve the line after moving the base.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum LineStep {
    FastForward(GreenMerge),
    Restack { pull: PullRequestNumber, on: LineParent },
    Join { pull: PullRequestNumber, on: LineParent },
    TakeOut { pull: PullRequestNumber, reason: TakeOutReason },
    Blocked { pull: PullRequestNumber },
    Wait { pull: PullRequestNumber },
}

/// The base and PRs from one scan of the line.
#[derive(Debug)]
pub(crate) struct LineObservation {
    pub(crate) base: FullGitSha,
    pub(crate) pulls: Vec<LinePull>,
}

verin::verus! {
    /// State of the checks on one exact commit, ordered by precedence in a build summary.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
    pub(crate) enum BuildState {
        Passed,
        Missing,
        Cancelled,
        Running,
        Failed,
    }
}

mod landing {
    #[cfg(verus_keep_ghost)]
    use vstd::prelude::*;

    use super::BuildState;
    use crate::domain::{FullGitSha, PullRequestNumber};

    verin::verus! {
        /// A merge commit that may become the base. Only [`LandingChain::extend`] builds one.
        #[derive(Clone, Debug, PartialEq, Eq)]
        pub(crate) struct GreenMerge {
            number: PullRequestNumber,
            merge: FullGitSha,
        }

        impl GreenMerge {
            pub(crate) closed spec fn spec_number(self) -> PullRequestNumber {
                self.number
            }

            pub(crate) closed spec fn spec_merge(self) -> Seq<char> {
                self.merge.spec_chars()
            }

            pub(crate) const fn number(&self) -> (out: PullRequestNumber)
                ensures
                    out == self.spec_number(),
            {
                self.number
            }

            pub(crate) const fn merge(&self) -> (out: &FullGitSha)
                ensures
                    out.spec_chars() == self.spec_merge(),
            {
                &self.merge
            }
        }

        #[derive(Debug)]
        enum Tip<'a> {
            /// Every merge commit from the base up to this commit lands.
            Landing(&'a FullGitSha),
            /// The commits are in order, but one of them has not passed yet.
            Waiting(&'a FullGitSha),
            /// A PR needs a new merge commit, so no later commit can land.
            Restacked,
        }

        /// The merge commits in place order, each on the one before it.
        #[derive(Debug)]
        pub(crate) struct LandingChain<'a> {
            tip: Tip<'a>,
        }

        /// What one more merge commit does to the chain.
        #[derive(Debug, PartialEq, Eq)]
        pub(crate) enum Extension {
            Lands(GreenMerge),
            Waits,
            /// The first parent is not the last commit of the chain.
            OffTip,
        }

        impl<'a> LandingChain<'a> {
            /// The commit that the next merge commit must have as its first parent.
            pub(crate) closed spec fn spec_tip(self) -> Option<Seq<char>> {
                match self.tip {
                    Tip::Landing(sha) | Tip::Waiting(sha) => Some(sha.spec_chars()),
                    Tip::Restacked => None,
                }
            }

            /// Whether every merge commit of the chain lands.
            pub(crate) closed spec fn spec_lands(self) -> bool {
                self.tip is Landing
            }

            pub(crate) const fn new(base: &'a FullGitSha) -> (out: Self)
                ensures
                    out.spec_tip() == Some(base.spec_chars()),
                    out.spec_lands(),
            {
                Self { tip: Tip::Landing(base) }
            }

            pub(crate) fn extend(
                &mut self,
                number: PullRequestNumber,
                merge: &'a FullGitSha,
                feature_build: BuildState,
                merge_build: BuildState,
                first_parent: &FullGitSha,
            ) -> (out: Extension)
                ensures
                    out is OffTip <==> old(self).spec_tip() != Some(first_parent.spec_chars()),
                    out is OffTip ==> final(self).spec_tip() == old(self).spec_tip()
                        && final(self).spec_lands() == old(self).spec_lands(),
                    !(out is OffTip) ==> final(self).spec_tip() == Some(merge.spec_chars())
                        && final(self).spec_lands() == (out is Lands),
                    out is Lands <==> (
                        old(self).spec_lands()
                        && old(self).spec_tip() == Some(first_parent.spec_chars())
                        && feature_build is Passed
                        && merge_build is Passed
                    ),
                    out matches Extension::Lands(green) ==> green.spec_number() == number
                        && green.spec_merge() == merge.spec_chars(),
            {
                let (tip, lands) = match self.tip {
                    Tip::Landing(tip) => (tip, true),
                    Tip::Waiting(tip) => (tip, false),
                    Tip::Restacked => return Extension::OffTip,
                };
                if first_parent.as_str() != tip.as_str() {
                    return Extension::OffTip;
                }
                if lands
                    && matches!(feature_build, BuildState::Passed)
                    && matches!(merge_build, BuildState::Passed)
                {
                    self.tip = Tip::Landing(merge);
                    Extension::Lands(GreenMerge { number, merge: merge.clone() })
                } else {
                    self.tip = Tip::Waiting(merge);
                    Extension::Waits
                }
            }

            /// End the chain at a PR that needs a new merge commit.
            pub(crate) const fn restack(&mut self)
                ensures
                    final(self).spec_tip() is None,
                    !final(self).spec_lands(),
            {
                self.tip = Tip::Restacked;
            }
        }
    }
}

/// Decide in place order, then admit ready PRs in PR-number order.
pub(crate) fn next_steps<E>(
    observation: &LineObservation,
    merges_cleanly: &mut impl FnMut(&[PullRequestNumber], PullRequestNumber) -> Result<bool, E>,
) -> Result<Vec<LineStep>, E> {
    let mut steps = Vec::new();
    let mut line: Vec<_> = observation
        .pulls
        .iter()
        .filter_map(|pull| pull.queued.as_ref().map(|queued| (pull, queued)))
        .collect();
    line.sort_by_key(|(pull, queued)| (queued.place, pull.number));
    // Only unchanged, retained commits can explain a later failure.
    let mut passed_up_to = BTreeMap::from([(&observation.base, true)]);
    let mut kept = Vec::new();
    let parent_of = |kept: &[PullRequestNumber]| {
        kept.last().copied().map_or(LineParent::Base, LineParent::After)
    };
    let mut chain = LandingChain::new(&observation.base);
    for (pull, queued) in line {
        let number = pull.number;
        let reason = if !pull.ready {
            Some(TakeOutReason::NotReady)
        } else if matches!(pull.feature_build, BuildState::Failed | BuildState::Cancelled) {
            Some(TakeOutReason::FeatureBuild)
        } else if matches!(queued.build, BuildState::Failed | BuildState::Cancelled) {
            match passed_up_to.get(&queued.first_parent) {
                Some(true) => Some(if queued.build == BuildState::Failed {
                    TakeOutReason::Failed
                } else {
                    TakeOutReason::Cancelled
                }),
                Some(false) => {
                    steps.push(LineStep::Wait { pull: number });
                    continue;
                }
                None => None,
            }
        } else {
            None
        };
        if let Some(reason) = reason {
            steps.push(LineStep::TakeOut { pull: number, reason });
            continue;
        }

        let extension = chain.extend(
            number,
            &queued.merge,
            pull.feature_build,
            queued.build,
            &queued.first_parent,
        );
        let step = match extension {
            Extension::Lands(green) => {
                passed_up_to.insert(&queued.merge, true);
                LineStep::FastForward(green)
            }
            Extension::Waits => {
                passed_up_to.insert(&queued.merge, false);
                LineStep::Wait { pull: number }
            }
            Extension::OffTip if merges_cleanly(&kept, number)? => {
                chain.restack();
                LineStep::Restack { pull: number, on: parent_of(&kept) }
            }
            Extension::OffTip => {
                let reason = TakeOutReason::Conflict;
                steps.push(LineStep::TakeOut { pull: number, reason });
                continue;
            }
        };
        steps.push(step);
        kept.push(number);
    }

    let mut joining: Vec<_> = observation.pulls.iter().filter(|pull| pull.can_join()).collect();
    joining.sort_unstable();
    for pull in joining {
        let number = pull.number;
        if merges_cleanly(&kept, number)? {
            steps.push(LineStep::Join { pull: number, on: parent_of(&kept) });
            kept.push(number);
        } else {
            steps.push(LineStep::Blocked { pull: number });
        }
    }
    Ok(steps)
}

#[cfg(test)]
#[path = "../tests/unit/merge_line.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/merge_line.rs"]
mod proptests;
