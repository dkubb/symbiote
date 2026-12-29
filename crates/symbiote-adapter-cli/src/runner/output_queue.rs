//! Queue at most 256 KiB per pipe. The poller drains the queue before measuring what
//! still fits in the pipe. It never joins the reader. Dropping the receiver on error
//! or cancellation wakes a blocked send, including one of the leader's final output.

use std::sync::mpsc;

use super::streams::StreamChunk;

pub(super) const QUEUED_READS: usize = 32;

/// Real pipes use a bounded queue. Scripted readers can finish before the test polls.
pub(super) trait ChunkSender {
    fn send(&self, chunk: StreamChunk) -> Result<(), mpsc::SendError<StreamChunk>>;
}

impl ChunkSender for mpsc::SyncSender<StreamChunk> {
    fn send(&self, chunk: StreamChunk) -> Result<(), mpsc::SendError<StreamChunk>> {
        self.send(chunk)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/output_queue.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/property/output_queue.rs"]
mod proptests;
