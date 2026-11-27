use std::ops::Range;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;

use tokio::time::Instant;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AttemptId(u64);

impl AttemptId {
    /// Returns this id and advances to the next.
    pub fn take(&mut self) -> Self {
        let id = *self;
        self.0 += 1;
        id
    }
}

/// How far a running request has got, written by the request and read by
/// the [`Schedule`](super::Schedule).
#[derive(Clone, Default)]
pub struct Progress(Arc<Mutex<Snapshot>>);

#[derive(Clone, Copy, Default)]
struct Snapshot {
    received: u64,
    first_byte: Option<Instant>,
}

impl Progress {
    /// The request has received `received` bytes in total by `now()`.
    pub fn record(&self, received: u64, now: impl FnOnce() -> Instant) {
        let mut snapshot = self.0.lock().unwrap();
        snapshot.received = received;
        snapshot.first_byte.get_or_insert_with(now);
    }

    fn snapshot(&self) -> Snapshot {
        *self.0.lock().unwrap()
    }
}

pub struct Attempt {
    pub peer: usize,
    pub chunk: usize,
    pub range: Range<u64>,
    pub started: Instant,
    pub progress: Progress,
    pub trial: Option<Trial>,
}

/// A duplicate on trial, with the original request's state at its start.
pub struct Trial {
    pub ends: Instant,
    pub original_received: u64,
    pub original_rate: f64,
}

impl Attempt {
    pub fn received(&self) -> u64 {
        self.progress.snapshot().received
    }

    pub fn remaining(&self) -> u64 {
        self.range.end - self.range.start - self.received()
    }

    pub fn first_byte(&self) -> Option<Duration> {
        self.progress
            .snapshot()
            .first_byte
            .map(|t| t - self.started)
    }

    /// Bytes per second since the request started.
    pub fn rate(&self, now: Instant) -> f64 {
        let elapsed = (now - self.started).as_secs_f64();
        if elapsed > 0.0 {
            self.received() as f64 / elapsed
        } else {
            0.0
        }
    }

    /// Seconds until the request finishes at its rate so far.
    pub fn eta(&self, now: Instant) -> f64 {
        eta(self.remaining(), self.rate(now))
    }
}

pub fn eta(remaining: u64, rate: f64) -> f64 {
    if rate > 0.0 {
        remaining as f64 / rate
    } else {
        f64::INFINITY
    }
}
