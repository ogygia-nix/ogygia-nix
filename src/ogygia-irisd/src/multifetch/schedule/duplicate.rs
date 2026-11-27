use tokio::time::Instant;

use super::Action;
use super::Schedule;
use super::attempt::Attempt;
use super::attempt::AttemptId;
use super::attempt::Trial;
use super::attempt::eta;
use super::chunk::Duplicate;
use super::chunk::Fetching;
use super::chunk::State;
use super::peer::Peer;
use super::peer::PeerState;

impl<S> Schedule<S> {
    /// Of the chunks whose request looks broken, the one that will finish
    /// last.
    pub(super) fn duplicate_candidate(&self, now: Instant) -> Option<usize> {
        self.chunks
            .iter()
            .enumerate()
            .filter_map(|(chunk, c)| match &c.state {
                State::Fetching(Fetching {
                    primary,
                    duplicate: Duplicate::Untried,
                }) => Some((chunk, &self.attempts[primary])),
                _ => None,
            })
            .filter(|(_, attempt)| self.looks_broken(attempt, now))
            .map(|(chunk, attempt)| (chunk, attempt.eta(now)))
            .reduce(|best, next| if next.1 > best.1 { next } else { best })
            .map(|(chunk, _)| chunk)
    }

    fn looks_broken(&self, attempt: &Attempt, now: Instant) -> bool {
        if now - attempt.started < self.config.ttfb_limit {
            return false;
        }
        if attempt.first_byte().is_none() {
            return true;
        }
        let mut others: Vec<f64> = self
            .peers
            .iter()
            .enumerate()
            .filter(|&(p, peer)| p != attempt.peer && peer.is_live())
            .filter_map(|(_, peer)| peer.rate(self.current(peer), now))
            .collect();
        if others.is_empty() {
            return false;
        }
        others.sort_by(f64::total_cmp);
        let median = others[others.len() / 2];
        attempt.rate(now) < self.config.slow_ratio * median
    }

    fn current(&self, peer: &Peer<S>) -> Option<&Attempt> {
        match peer.state {
            PeerState::Busy(id) => Some(&self.attempts[&id]),
            _ => None,
        }
    }

    pub(super) fn duplicate(
        &mut self,
        peer: usize,
        chunk: usize,
        now: Instant,
        actions: &mut Vec<Action<S>>,
    ) {
        let original = &self.attempts[&self.chunks[chunk].primary()];
        tracing::info!(
            "Chunk {}: duplicating {} on {}",
            chunk,
            self.peers[original.peer].stats.source,
            self.peers[peer].stats.source,
        );
        let trial = Trial {
            ends: now + self.config.trial,
            original_received: original.received(),
            original_rate: original.rate(now),
        };
        let id = self.launch(peer, chunk, Some(trial), now, actions);
        self.chunks[chunk].fetching_mut().duplicate = Duplicate::Running(id);
    }

    /// Keep each duplicate whose trial is over if it would finish first;
    /// otherwise cancel it.
    pub(super) fn judge_trials(&mut self, now: Instant, actions: &mut Vec<Action<S>>) {
        let due: Vec<AttemptId> = self
            .attempts
            .iter()
            .filter(|(_, a)| a.trial.as_ref().is_some_and(|t| now >= t.ends))
            .map(|(&id, _)| id)
            .collect();
        for id in due {
            let duplicate = &self.attempts[&id];
            let chunk = duplicate.chunk;
            let trial = duplicate.trial.as_ref().expect("filtered on trial");
            let original = &self.attempts[&self.chunks[chunk].primary()];
            let duplicate_rate = duplicate.rate(now);
            let original_rate = (original.received() - trial.original_received) as f64
                / (now - duplicate.started).as_secs_f64();
            let duplicate_eta = eta(duplicate.remaining(), duplicate_rate);
            let original_eta = eta(original.remaining(), original_rate);

            if trial.original_rate > 0.0
                && duplicate_rate > 0.0
                && trial.original_rate - original_rate
                    >= self.config.bottleneck_ratio * duplicate_rate
            {
                tracing::info!(
                    "Chunk {}: the duplicate slowed the original from {:.0} to {:.0} B/s; admitting no more sources",
                    chunk,
                    trial.original_rate,
                    original_rate,
                );
                self.admitting = false;
            }

            let keep = duplicate_eta < original_eta;
            tracing::info!(
                "Chunk {}: {} duplicate on {} (done in {:.1}s, original in {:.1}s)",
                chunk,
                if keep { "keeping" } else { "cancelling" },
                self.peers[duplicate.peer].stats.source,
                duplicate_eta,
                original_eta,
            );
            if keep {
                self.attempts
                    .get_mut(&id)
                    .expect("judged request is running")
                    .trial = None;
            } else {
                self.cancel(id, now, actions);
                self.chunks[chunk].fetching_mut().duplicate = Duplicate::Spent;
            }
        }
    }
}
