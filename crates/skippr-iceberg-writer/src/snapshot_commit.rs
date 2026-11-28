//! Bounded snapshot Iceberg commit accumulator.
//!
//! Concurrent Snapshot-phase sessions park uploaded DataFiles per table until
//! [`MAX_SNAPSHOT_COMMIT_FILES`] or the current upload wave ends
//! (`in_flight == 0`). Wave-end flush batches every overlapping session
//! (host `sink_sessions`) without holding WAL acks for a later wave.
//! LiveCdc [`SnapshotTableQueue::force_flush`] drains leftovers. Acks stay
//! with the waiter until the batched commit returns.

pub const MAX_SNAPSHOT_COMMIT_FILES: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotParkDecision {
    Wait,
    Flush,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotTableQueue {
    in_flight: usize,
    parked_files: usize,
    parked_writes: usize,
}

impl SnapshotTableQueue {
    pub fn new() -> Self {
        Self {
            in_flight: 0,
            parked_files: 0,
            parked_writes: 0,
        }
    }

    pub fn begin_upload(&mut self) {
        self.in_flight = self.in_flight.saturating_add(1);
    }

    /// Upload failed or the write left the snapshot path. May flush waiters
    /// when this was the last in-flight upload.
    pub fn abort_upload(&mut self) -> SnapshotParkDecision {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.flush_decision()
    }

    pub fn park_files(&mut self, file_count: usize) -> SnapshotParkDecision {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.parked_files = self.parked_files.saturating_add(file_count);
        self.parked_writes = self.parked_writes.saturating_add(1);
        self.flush_decision()
    }

    pub fn force_flush(&mut self) -> bool {
        self.parked_writes > 0
    }

    pub fn take_flush(&mut self) -> (usize, usize) {
        let files = self.parked_files;
        let writes = self.parked_writes;
        self.parked_files = 0;
        self.parked_writes = 0;
        (files, writes)
    }

    pub fn parked_files(&self) -> usize {
        self.parked_files
    }

    pub fn in_flight(&self) -> usize {
        self.in_flight
    }

    fn flush_decision(&self) -> SnapshotParkDecision {
        if self.parked_writes == 0 {
            SnapshotParkDecision::Wait
        } else if self.parked_files >= MAX_SNAPSHOT_COMMIT_FILES || self.in_flight == 0 {
            SnapshotParkDecision::Flush
        } else {
            SnapshotParkDecision::Wait
        }
    }
}

impl Default for SnapshotTableQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_accumulator_drains_at_64_files() {
        let mut queue = SnapshotTableQueue::new();
        for _ in 0..MAX_SNAPSHOT_COMMIT_FILES {
            queue.begin_upload();
        }
        for _ in 0..(MAX_SNAPSHOT_COMMIT_FILES - 1) {
            assert_eq!(queue.park_files(1), SnapshotParkDecision::Wait);
        }
        assert_eq!(queue.in_flight(), 1);
        assert_eq!(queue.park_files(1), SnapshotParkDecision::Flush);
        let (files, writes) = queue.take_flush();
        assert_eq!(files, MAX_SNAPSHOT_COMMIT_FILES);
        assert_eq!(writes, MAX_SNAPSHOT_COMMIT_FILES);
        assert_eq!(queue.parked_files(), 0);
    }

    #[test]
    fn snapshot_wave_end_flushes_overlapping_uploads() {
        let mut queue = SnapshotTableQueue::new();
        queue.begin_upload();
        queue.begin_upload();
        queue.begin_upload();
        queue.begin_upload();
        queue.begin_upload();
        queue.begin_upload();
        queue.begin_upload();
        queue.begin_upload();
        for _ in 0..7 {
            assert_eq!(queue.park_files(1), SnapshotParkDecision::Wait);
        }
        assert_eq!(queue.park_files(1), SnapshotParkDecision::Flush);
        let (files, writes) = queue.take_flush();
        assert_eq!(files, 8);
        assert_eq!(writes, 8);
    }

    #[test]
    fn live_cdc_force_flush_drains_parked_snapshot_files() {
        let mut queue = SnapshotTableQueue::new();
        queue.begin_upload();
        queue.begin_upload();
        assert_eq!(queue.park_files(3), SnapshotParkDecision::Wait);
        assert!(queue.force_flush());
        let (files, writes) = queue.take_flush();
        assert_eq!(files, 3);
        assert_eq!(writes, 1);
        queue.abort_upload();
        assert!(!queue.force_flush());
    }

    #[test]
    fn abort_last_in_flight_flushes_waiters() {
        let mut queue = SnapshotTableQueue::new();
        queue.begin_upload();
        queue.begin_upload();
        assert_eq!(queue.park_files(2), SnapshotParkDecision::Wait);
        assert_eq!(queue.abort_upload(), SnapshotParkDecision::Flush);
        let (files, writes) = queue.take_flush();
        assert_eq!(files, 2);
        assert_eq!(writes, 1);
    }

    #[test]
    fn empty_queue_does_not_flush() {
        let mut queue = SnapshotTableQueue::new();
        queue.begin_upload();
        assert_eq!(queue.abort_upload(), SnapshotParkDecision::Wait);
        assert!(!queue.force_flush());
    }

    #[tokio::test]
    async fn snapshot_acks_fire_only_after_flush() {
        let mut queue = SnapshotTableQueue::new();
        queue.begin_upload();
        queue.begin_upload();
        let (tx, mut rx) = tokio::sync::oneshot::channel::<&'static str>();
        assert_eq!(queue.park_files(1), SnapshotParkDecision::Wait);
        assert!(
            rx.try_recv().is_err(),
            "ack must stay pending until the batched commit"
        );
        assert_eq!(queue.park_files(1), SnapshotParkDecision::Flush);
        tx.send("committed").unwrap();
        assert_eq!(rx.await.unwrap(), "committed");
    }
}
