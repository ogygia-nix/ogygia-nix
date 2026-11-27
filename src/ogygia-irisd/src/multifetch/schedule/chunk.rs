use std::ops::Range;

use bytes::Bytes;

use super::attempt::AttemptId;

pub struct Chunk {
    pub range: Range<u64>,
    stored_len: u64,
    pub state: State,
}

pub enum State {
    Free,
    Fetching(Fetching),
    Done,
}

pub struct Fetching {
    pub primary: AttemptId,
    pub duplicate: Duplicate,
}

/// Each primary request is trialled against at most one duplicate.
pub enum Duplicate {
    Untried,
    Running(AttemptId),
    Spent,
}

impl Chunk {
    pub fn split(file_size: u64, chunk_size: u64) -> Vec<Self> {
        (0..file_size.div_ceil(chunk_size))
            .map(|i| {
                let start = i * chunk_size;
                Self {
                    range: start..(start + chunk_size).min(file_size),
                    stored_len: 0,
                    state: State::Free,
                }
            })
            .collect()
    }

    pub fn missing(&self) -> Range<u64> {
        self.range.start + self.stored_len..self.range.end
    }

    /// Takes the part of `data`, received from `offset`, that extends the
    /// stored prefix, returning where to write it.
    pub fn keep(&mut self, offset: u64, data: Bytes) -> Option<(u64, Bytes)> {
        let stored_end = self.missing().start;
        if offset + data.len() as u64 <= stored_end {
            return None;
        }
        let new = data.slice((stored_end - offset) as usize..);
        self.stored_len += new.len() as u64;
        Some((stored_end, new))
    }

    pub fn primary(&self) -> AttemptId {
        match self.state {
            State::Fetching(Fetching { primary, .. }) => primary,
            _ => unreachable!("a running request's chunk is being fetched"),
        }
    }

    pub fn fetching_mut(&mut self) -> &mut Fetching {
        match &mut self.state {
            State::Fetching(fetching) => fetching,
            _ => unreachable!("a running request's chunk is being fetched"),
        }
    }
}
