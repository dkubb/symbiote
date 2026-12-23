//! Proved stream-completion rule for a model stream that marks completion with `STOP`.

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, int};

use crate::gemini::GeminiPartDto;

verin::verus! {
    /// Summary of one decoded stream chunk for the `STOP` coverage rule.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) struct ChunkEnd {
        /// Whether the chunk carries model output (non-empty text or a function call).
        pub(crate) has_output: bool,
        /// Whether the chunk carries `STOP`, covering everything up to and including it.
        pub(crate) has_stop: bool,
    }

    /// Return whether some `STOP` chunk arrives with or after every chunk carrying model output.
    pub(crate) open spec fn spec_covered(chunks: Seq<ChunkEnd>) -> bool {
        exists|stop: int| #![trigger chunks[stop].has_stop] 0 <= stop < chunks.len()
            && chunks[stop].has_stop && (forall|late: int| #![trigger chunks[late].has_output]
                stop < late < chunks.len() ==> !chunks[late].has_output)
    }

    /// Return whether a stream remains covered by `STOP` after processing `chunk`.
    pub(crate) const fn covered_after(covered: bool, chunk: ChunkEnd) -> (out: bool)
        ensures
            out == (chunk.has_stop || (covered && !chunk.has_output)),
    {
        chunk.has_stop || (covered && !chunk.has_output)
    }

    /// Inductive step proving that folding [`covered_after`] over chunks equals [`spec_covered`].
    proof fn lemma_covered_after_is_the_whole_rule(chunks: Seq<ChunkEnd>, chunk: ChunkEnd)
        ensures
            !spec_covered(Seq::empty()),
            spec_covered(chunks.push(chunk)) == (chunk.has_stop || (spec_covered(chunks)
                && !chunk.has_output)),
    {
        let all = chunks.push(chunk);
        let last = chunks.len() as int;
        assert(all[last] == chunk);
        assert(forall|i: int| #![trigger all[i]] 0 <= i < last ==> all[i] == chunks[i]);
        if chunk.has_stop {
            assert(all[last].has_stop);
        }
        if spec_covered(chunks) && !chunk.has_output {
            let stop = choose|stop: int| #![trigger chunks[stop].has_stop] 0 <= stop < last
                && chunks[stop].has_stop && (forall|late: int| #![trigger chunks[late].has_output]
                    stop < late < last ==> !chunks[late].has_output);
            assert(all[stop].has_stop);
            assert forall|late: int| #![trigger all[late].has_output] stop < late
                < all.len() implies !all[late].has_output by {
                if late < last {
                    assert(!chunks[late].has_output);
                }
            }
        }
        if spec_covered(all) && !chunk.has_stop {
            let stop = choose|stop: int| #![trigger all[stop].has_stop] 0 <= stop < all.len()
                && all[stop].has_stop && (forall|late: int| #![trigger all[late].has_output]
                    stop < late < all.len() ==> !all[late].has_output);
            assert(stop < last);
            assert(!all[last].has_output);
            assert(chunks[stop].has_stop);
            assert forall|late: int| #![trigger chunks[late].has_output] stop < late
                < last implies !chunks[late].has_output by {
                assert(!all[late].has_output);
            }
        }
    }
}

/// Accumulated streamed parts that can be extracted only when `STOP` covers all model output.
#[derive(Debug)]
pub(crate) struct StreamedOutput {
    parts: Vec<GeminiPartDto>,
    covered: bool,
}

impl StreamedOutput {
    /// Start an empty stream (uncovered until a `STOP` chunk arrives).
    pub(crate) const fn new() -> Self {
        Self { parts: Vec::new(), covered: false }
    }

    /// Record the parts of one decoded chunk and update `STOP` coverage.
    pub(crate) fn add_chunk(&mut self, parts: Vec<GeminiPartDto>, has_stop: bool) {
        let has_output = parts.iter().any(GeminiPartDto::is_model_output);
        self.covered = covered_after(self.covered, ChunkEnd { has_output, has_stop });
        self.parts.extend(parts);
    }

    /// Extract the merged parts, or return `None` when no `STOP` covers the final model output.
    pub(crate) fn finish(self) -> Option<Vec<GeminiPartDto>> {
        self.covered.then_some(self.parts)
    }
}

#[cfg(test)]
#[path = "../tests/unit/output_cover.rs"]
mod tests;
