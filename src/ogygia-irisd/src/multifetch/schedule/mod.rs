//! The download's decisions, free of I/O and clocks: which source fetches
//! which range, when to duplicate or cancel a request, and how faults rest
//! or remove sources. Events go in with the current time and come back as
//! [`Action`]s for the caller to carry out.

mod attempt;
mod chunk;
mod duplicate;
mod peer;
#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

use bytes::Bytes;
use tokio::time::Instant;

use self::attempt::Attempt;
pub use self::attempt::AttemptId;
pub use self::attempt::Progress;
use self::attempt::Trial;
use self::chunk::Chunk;
use self::chunk::Duplicate;
use self::chunk::Fetching;
use self::chunk::State;
use self::peer::Peer;
use self::peer::PeerState;
pub use self::peer::SourceStats;
use super::Config;
use super::source::Fault;

pub enum Action<S> {
    /// Fetch `range` from `source`, recording into `progress`.
    Launch {
        id: AttemptId,
        source: Arc<S>,
        range: Range<u64>,
        progress: Progress,
    },
    /// Stop a request, whose outcome is then not wanted.
    Cancel(AttemptId),
    Write {
        offset: u64,
        data: Bytes,
    },
}

pub struct Schedule<S> {
    config: Config,
    peer_cap: usize,
    started: Instant,
    chunks: Vec<Chunk>,
    in_order: usize,
    peers: Vec<Peer<S>>,
    attempts: HashMap<AttemptId, Attempt>,
    next_attempt: AttemptId,
    sources_open: bool,
    admit_due: bool,
    admitting: bool,
}

impl<S> Schedule<S> {
    pub fn new(config: Config, file_size: u64, started: Instant) -> Self {
        let chunks = Chunk::split(file_size, config.chunk_size);
        Self {
            peer_cap: config.peer_cap.unwrap_or(chunks.len() + 1),
            config,
            started,
            chunks,
            in_order: 0,
            peers: Vec::new(),
            attempts: HashMap::new(),
            next_attempt: AttemptId::default(),
            sources_open: true,
            admit_due: true,
            admitting: true,
        }
    }

    /// Whether to take another source from the stream now.
    pub fn wants_source(&self, now: Instant) -> bool {
        let active = self.peers.iter().filter(|p| p.is_active()).count();
        self.sources_open
            && (!self.has_live_source()
                || (self.admit_due
                    && self.admitting
                    && active < self.peer_cap
                    && self.has_work(now)))
    }

    /// Whether a newly admitted source would have something to fetch.
    fn has_work(&self, now: Instant) -> bool {
        self.chunks.iter().any(|c| matches!(c.state, State::Free))
            || self.duplicate_candidate(now).is_some()
    }

    fn has_live_source(&self) -> bool {
        self.peers.iter().any(Peer::is_live)
    }

    pub fn sources_ended(&mut self) {
        self.sources_open = false;
    }

    /// Whether the source stream has ended and every source has left.
    pub fn is_stranded(&self) -> bool {
        !self.sources_open && !self.has_live_source()
    }

    /// The next chunk in file order once it is in the store; each is
    /// returned once.
    pub fn next_in_order(&mut self) -> Option<Range<u64>> {
        let chunk = self.chunks.get(self.in_order)?;
        if !matches!(chunk.state, State::Done) {
            return None;
        }
        self.in_order += 1;
        Some(chunk.range.clone())
    }

    /// Whether [`Self::next_in_order`] has returned every chunk.
    pub fn is_complete(&self) -> bool {
        self.in_order == self.chunks.len()
    }

    pub fn admit(&mut self, source: S, now: Instant)
    where
        S: fmt::Display,
    {
        let arrived_after = now - self.started;
        tracing::info!("Source {} arrived after {:?}", source, arrived_after);
        self.peers.push(Peer::new(source, arrived_after));
        self.admit_due = false;
    }

    /// The admission interval has passed.
    pub fn tick(&mut self, now: Instant) -> Vec<Action<S>> {
        self.admit_due = true;
        let mut actions = Vec::new();
        self.judge_trials(now, &mut actions);
        actions
    }

    /// Give every idle source the earliest free chunk, or else a chunk to
    /// duplicate.
    pub fn assign(&mut self, now: Instant) -> Vec<Action<S>> {
        for peer in &mut self.peers {
            peer.wake(now);
        }
        let mut actions = Vec::new();
        for peer in 0..self.peers.len() {
            if self.peers[peer].state != PeerState::Idle {
                continue;
            }
            if let Some(chunk) = self
                .chunks
                .iter()
                .position(|c| matches!(c.state, State::Free))
            {
                let primary = self.launch(peer, chunk, None, now, &mut actions);
                self.chunks[chunk].state = State::Fetching(Fetching {
                    primary,
                    duplicate: Duplicate::Untried,
                });
            } else if let Some(chunk) = self.duplicate_candidate(now) {
                self.duplicate(peer, chunk, now, &mut actions);
            } else {
                break;
            }
        }
        actions
    }

    /// Request `id`, which was not cancelled, ended having received `data`.
    pub fn attempt_done(
        &mut self,
        id: AttemptId,
        data: Bytes,
        result: Result<(), Fault>,
        now: Instant,
    ) -> Vec<Action<S>> {
        let mut actions = Vec::new();
        let attempt = self
            .attempts
            .remove(&id)
            .expect("a finished request is running");
        let peer = &mut self.peers[attempt.peer];
        peer.retire(&attempt, now);
        if let Err(fault) = result {
            self.attempt_faulted(id, &attempt, data, &fault, now, &mut actions);
            return actions;
        }

        let elapsed = now - attempt.started;
        tracing::debug!(
            "Chunk {} from {}: {} bytes in {:?} ({:.0} B/s), first byte after {:?}",
            attempt.chunk,
            peer.stats.source,
            data.len(),
            elapsed,
            data.len() as f64 / elapsed.as_secs_f64(),
            attempt.first_byte(),
        );
        peer.state = PeerState::Idle;
        peer.stats.chunks_won += 1;
        peer.stats.bytes_won += data.len() as u64;

        let chunk = &mut self.chunks[attempt.chunk];
        let Fetching { primary, duplicate } = chunk.fetching_mut();
        let loser = match duplicate {
            _ if *primary != id => Some(*primary),
            Duplicate::Running(duplicate) => Some(*duplicate),
            Duplicate::Untried | Duplicate::Spent => None,
        };
        chunk.state = State::Done;
        if let Some(loser) = loser {
            tracing::info!(
                "Chunk {}: {} beat {}",
                attempt.chunk,
                self.peers[attempt.peer].stats.source,
                self.peers[self.attempts[&loser].peer].stats.source,
            );
            self.cancel(loser, now, &mut actions);
        }
        actions.push(Action::Write {
            offset: attempt.range.start,
            data,
        });
        actions
    }

    fn attempt_faulted(
        &mut self,
        id: AttemptId,
        attempt: &Attempt,
        data: Bytes,
        fault: &Fault,
        now: Instant,
        actions: &mut Vec<Action<S>>,
    ) {
        self.peers[attempt.peer].fault(fault, attempt.chunk, now);
        let chunk = &mut self.chunks[attempt.chunk];
        if let Fault::Transport(_) = fault
            && let Some((offset, data)) = chunk.keep(attempt.range.start, data)
        {
            actions.push(Action::Write { offset, data });
        }

        let Fetching { primary, duplicate } = chunk.fetching_mut();
        match duplicate {
            _ if *primary != id => *duplicate = Duplicate::Spent,
            Duplicate::Running(promoted) => {
                *primary = *promoted;
                *duplicate = Duplicate::Untried;
                self.attempts
                    .get_mut(primary)
                    .expect("a duplicate is running")
                    .trial = None;
            }
            Duplicate::Untried | Duplicate::Spent => chunk.state = State::Free,
        }
    }

    fn launch(
        &mut self,
        peer: usize,
        chunk: usize,
        trial: Option<Trial>,
        now: Instant,
        actions: &mut Vec<Action<S>>,
    ) -> AttemptId {
        let id = self.next_attempt.take();
        let progress = Progress::default();
        let range = self.chunks[chunk].missing();
        actions.push(Action::Launch {
            id,
            source: Arc::clone(&self.peers[peer].source),
            range: range.clone(),
            progress: progress.clone(),
        });
        self.attempts.insert(
            id,
            Attempt {
                peer,
                chunk,
                range,
                started: now,
                progress,
                trial,
            },
        );
        self.peers[peer].state = PeerState::Busy(id);
        id
    }

    /// Stops a request that is not at fault.
    fn cancel(&mut self, id: AttemptId, now: Instant, actions: &mut Vec<Action<S>>) {
        let attempt = self
            .attempts
            .remove(&id)
            .expect("cancelled request is running");
        actions.push(Action::Cancel(id));
        let peer = &mut self.peers[attempt.peer];
        peer.retire(&attempt, now);
        peer.state = PeerState::Idle;
    }

    pub fn into_stats(self) -> Vec<SourceStats> {
        self.peers.into_iter().map(|p| p.stats).collect()
    }
}
