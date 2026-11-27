use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::attempt::Attempt;
use super::attempt::AttemptId;
use crate::multifetch::source::Fault;

/// Transport faults in a row, with no byte received in between, after
/// which a source leaves the download.
const TRANSPORT_FAULT_LIMIT: u32 = 5;
/// The rest after a source's first transport fault in a row; each further
/// one rests four times as long, so a source that never gets through
/// leaves after 170 s of rests plus its failed requests.
const FIRST_REST: Duration = Duration::from_secs(2);

pub struct SourceStats {
    pub source: String,
    /// When the source stream yielded it, from the start of the download.
    pub arrived_after: Duration,
    /// Time to first byte of its first request that delivered one.
    pub first_byte: Option<Duration>,
    pub chunks_won: usize,
    pub bytes_won: u64,
    /// Why it left the download, if it did.
    pub fault: Option<String>,
}

#[derive(Debug, PartialEq)]
pub enum PeerState {
    Idle,
    Busy(AttemptId),
    Resting(Instant),
    Gone,
}

pub struct Peer<S> {
    pub source: Arc<S>,
    pub state: PeerState,
    pub stats: SourceStats,
    finished_bytes: u64,
    finished_time: Duration,
    faults_without_progress: u32,
}

impl<S> Peer<S> {
    pub fn new(source: S, arrived_after: Duration) -> Self
    where
        S: fmt::Display,
    {
        Self {
            stats: SourceStats {
                source: source.to_string(),
                arrived_after,
                first_byte: None,
                chunks_won: 0,
                bytes_won: 0,
                fault: None,
            },
            source: Arc::new(source),
            state: PeerState::Idle,
            finished_bytes: 0,
            finished_time: Duration::ZERO,
            faults_without_progress: 0,
        }
    }

    pub fn is_live(&self) -> bool {
        self.state != PeerState::Gone
    }

    pub fn is_active(&self) -> bool {
        matches!(self.state, PeerState::Idle | PeerState::Busy(_))
    }

    pub fn wake(&mut self, now: Instant) {
        if let PeerState::Resting(until) = self.state
            && until <= now
        {
            self.state = PeerState::Idle;
        }
    }

    /// Folds an attempt that has ended into the totals.
    pub fn retire(&mut self, attempt: &Attempt, now: Instant) {
        let received = attempt.received();
        self.finished_bytes += received;
        self.finished_time += now - attempt.started;
        if received > 0 {
            self.faults_without_progress = 0;
        }
        if self.stats.first_byte.is_none() {
            self.stats.first_byte = attempt.first_byte();
        }
    }

    /// Rests or removes the peer after `fault` on `chunk`.
    pub fn fault(&mut self, fault: &Fault, chunk: usize, now: Instant) {
        let gone = match fault {
            Fault::Integrity(_) => true,
            Fault::Transport(_) => {
                self.faults_without_progress += 1;
                self.faults_without_progress >= TRANSPORT_FAULT_LIMIT
            }
        };
        if gone {
            tracing::warn!(
                "Source {} left after a fault on chunk {}: {}",
                self.stats.source,
                chunk,
                fault
            );
            self.state = PeerState::Gone;
            self.stats.fault = Some(fault.to_string());
        } else {
            let rest = FIRST_REST * 4u32.pow(self.faults_without_progress - 1);
            tracing::warn!(
                "Source {} rests for {:?} after a fault on chunk {}: {}",
                self.stats.source,
                rest,
                chunk,
                fault
            );
            self.state = PeerState::Resting(now + rest);
        }
    }

    /// Bytes per second over its requests, including `current` if it is
    /// running one.
    pub fn rate(&self, current: Option<&Attempt>, now: Instant) -> Option<f64> {
        let (mut bytes, mut time) = (self.finished_bytes, self.finished_time);
        if let Some(attempt) = current {
            bytes += attempt.received();
            time += now - attempt.started;
        }
        (bytes > 0 && !time.is_zero()).then(|| bytes as f64 / time.as_secs_f64())
    }
}
