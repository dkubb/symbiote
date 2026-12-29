//! Output of a child process, kept within its byte limit by its type.

#[cfg(verus_keep_ghost)]
use vstd::prelude::{Seq, use_type_invariant};

use super::types::MAX_PROCESS_OUTPUT_BYTES;

verin::verus! {
    /// The limit for one output stream was exceeded.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct OutputLimitExceeded;

    /// Bytes of one output stream, at most [`MAX_PROCESS_OUTPUT_BYTES`].
    #[derive(Debug)]
    pub(super) struct BoundedOutput(Vec<u8>);

    impl BoundedOutput {
        #[verifier::type_invariant]
        closed spec fn inv(self) -> bool {
            self.0@.len() <= MAX_PROCESS_OUTPUT_BYTES
        }

        /// The kept bytes.
        pub closed spec fn spec_bytes(self) -> Seq<u8> {
            self.0@
        }

        /// Keep nothing yet.
        pub(super) const fn new() -> (out: Self)
            ensures
                out.spec_bytes() == Seq::<u8>::empty(),
        {
            Self(Vec::new())
        }

        /// Keep `bytes`, if they are within the limit.
        pub(super) fn try_new(bytes: Vec<u8>) -> (out: Result<Self, OutputLimitExceeded>)
            ensures
                out is Ok <==> bytes@.len() <= MAX_PROCESS_OUTPUT_BYTES,
                out matches Ok(kept) ==> kept.spec_bytes() == bytes@,
        {
            if bytes.len() > MAX_PROCESS_OUTPUT_BYTES {
                return Err(OutputLimitExceeded);
            }
            Ok(Self(bytes))
        }

        /// Add a whole chunk, or return the original buffer so the caller can inspect it.
        pub(super) fn with_chunk(self, chunk: &[u8]) -> (out: Result<Self, Self>)
            ensures
                out is Ok <==> self.spec_bytes().len() + chunk@.len() <= MAX_PROCESS_OUTPUT_BYTES,
                out matches Ok(kept) ==> kept.spec_bytes() == self.spec_bytes() + chunk@,
                out matches Err(original) ==> original.spec_bytes() == self.spec_bytes(),
        {
            proof {
                use_type_invariant(&self);
            }
            if chunk.len() > MAX_PROCESS_OUTPUT_BYTES - self.0.len() {
                return Err(self);
            }
            let mut bytes = self.0;
            bytes.extend_from_slice(chunk);
            Ok(Self(bytes))
        }

        /// Return the number of kept bytes.
        pub(super) const fn len(&self) -> (out: usize)
            ensures
                out == self.spec_bytes().len(),
                out <= MAX_PROCESS_OUTPUT_BYTES,
        {
            proof {
                use_type_invariant(self);
            }
            self.0.len()
        }

        /// Inspect the kept bytes without giving up their bound.
        pub(super) fn as_slice(&self) -> (out: &[u8])
            ensures
                out@ == self.spec_bytes(),
        {
            self.0.as_slice()
        }

        /// Return the kept bytes.
        pub(super) fn into_bytes(self) -> (out: Vec<u8>)
            ensures
                out@ == self.spec_bytes(),
                out@.len() <= MAX_PROCESS_OUTPUT_BYTES,
        {
            proof {
                use_type_invariant(&self);
            }
            self.0
        }
    }
}

impl Default for BoundedOutput {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/bounded_output.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/bounded_output.rs"]
mod proptests;
