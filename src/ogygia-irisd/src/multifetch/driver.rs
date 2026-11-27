use std::collections::HashMap;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use futures::Stream;
use futures::StreamExt;
use futures::future::AbortHandle;
use futures::future::Aborted;
use futures::future::BoxFuture;
use futures::future::abortable;
use futures::stream::FuturesUnordered;
use tokio::sync::watch;
use tokio::time::Instant;
use tokio::time::MissedTickBehavior;

use super::Config;
use super::Error;
use super::fetch::Fetched;
use super::fetch::fetch;
use super::schedule::Action;
use super::schedule::AttemptId;
use super::schedule::Schedule;
use super::source::RangeSource;
use super::store::ChunkStore;
use super::verify::Verifier;

type Running = BoxFuture<'static, (AttemptId, Result<Fetched, Aborted>)>;

/// Carries out a [`Schedule`]'s actions and feeds it the events they cause.
pub struct Driver<S, C> {
    schedule: Schedule<S>,
    file_size: u64,
    started: Instant,
    /// How long after the start the first bytes were released to the reader.
    first_byte: Option<Duration>,
    admission_interval: Duration,
    stall_timeout: Duration,
    store: Arc<C>,
    watermark: watch::Sender<u64>,
    running: FuturesUnordered<Running>,
    aborts: HashMap<AttemptId, AbortHandle>,
}

impl<S: RangeSource, C: ChunkStore> Driver<S, C> {
    pub fn new(
        config: Config,
        file_size: u64,
        store: Arc<C>,
        watermark: watch::Sender<u64>,
    ) -> Self {
        let started = Instant::now();
        Self {
            file_size,
            started,
            first_byte: None,
            admission_interval: config.admission_interval,
            stall_timeout: config.stall_timeout,
            schedule: Schedule::new(config, file_size, started),
            store,
            watermark,
            running: FuturesUnordered::new(),
            aborts: HashMap::new(),
        }
    }

    pub async fn run<St, V>(mut self, sources: St, verifier: V) -> Result<(), Error>
    where
        St: Stream<Item = S> + Send + 'static,
        V: Verifier,
    {
        let result = self.drive(sources, verifier).await;
        match &result {
            Ok(()) => tracing::info!(
                "Downloaded {} bytes in {:?}, first byte after {:?}",
                self.file_size,
                self.started.elapsed(),
                self.first_byte,
            ),
            Err(e) => tracing::warn!(
                "Download failed after {:?}, first byte after {:?}: {}",
                self.started.elapsed(),
                self.first_byte,
                e
            ),
        }
        for stats in self.schedule.into_stats() {
            tracing::info!(
                "Source {}: arrived after {:?}, first byte after {:?}, won {} chunks ({} bytes), fault: {}",
                stats.source,
                stats.arrived_after,
                stats.first_byte,
                stats.chunks_won,
                stats.bytes_won,
                stats.fault.as_deref().unwrap_or("none"),
            );
        }
        result
    }

    async fn drive<St, V>(&mut self, sources: St, mut verifier: V) -> Result<(), Error>
    where
        St: Stream<Item = S> + Send + 'static,
        V: Verifier,
    {
        let mut sources = pin!(sources);
        let interval = self.admission_interval;
        let mut tick = tokio::time::interval_at(self.started + interval, interval);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

        loop {
            while let Some(range) = self.schedule.next_in_order() {
                let data = self
                    .store
                    .read_at(range.start, (range.end - range.start) as usize)
                    .await?;
                verifier.update(&data).await.map_err(Error::Verify)?;
                self.watermark.send_modify(|w| *w = range.end);
                self.first_byte
                    .get_or_insert_with(|| self.started.elapsed());
            }
            if self.schedule.is_complete() {
                return verifier.finalize().await.map_err(Error::Verify);
            }
            if self.schedule.is_stranded() {
                return Err(Error::NoSources);
            }
            let want_source = self.schedule.wants_source(Instant::now());

            tokio::select! {
                biased;

                Some((id, outcome)) = self.running.next() => {
                    self.aborts.remove(&id);
                    if let Ok((data, result)) = outcome {
                        let actions = self.schedule.attempt_done(id, data, result, Instant::now());
                        self.apply(actions).await?;
                    }
                }

                source = sources.next(), if want_source => match source {
                    Some(source) => self.schedule.admit(source, Instant::now()),
                    None => self.schedule.sources_ended(),
                },

                _ = tick.tick() => {
                    let actions = self.schedule.tick(Instant::now());
                    self.apply(actions).await?;
                }
            }

            let actions = self.schedule.assign(Instant::now());
            self.apply(actions).await?;
        }
    }

    async fn apply(&mut self, actions: Vec<Action<S>>) -> Result<(), Error> {
        for action in actions {
            match action {
                Action::Launch {
                    id,
                    source,
                    range,
                    progress,
                } => {
                    let (request, abort) =
                        abortable(fetch(source, range, self.stall_timeout, progress));
                    self.running.push(request.map(move |r| (id, r)).boxed());
                    self.aborts.insert(id, abort);
                }
                Action::Cancel(id) => self
                    .aborts
                    .remove(&id)
                    .expect("cancelled request is running")
                    .abort(),
                Action::Write { offset, data } => self.store.write_at(offset, &data).await?,
            }
        }
        Ok(())
    }
}
