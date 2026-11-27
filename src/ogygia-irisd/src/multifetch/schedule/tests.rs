use std::ops::Range;
use std::time::Duration;

use bytes::Bytes;
use tokio::time::Instant;

use super::*;

type Name = &'static str;

const CHUNK: u64 = 1000;

fn ms(ms: u64) -> Duration {
    Duration::from_millis(ms)
}

fn config() -> Config {
    Config {
        chunk_size: CHUNK,
        ttfb_limit: ms(10),
        slow_ratio: 0.5,
        trial: Duration::from_secs(1),
        bottleneck_ratio: 0.5,
        ..Default::default()
    }
}

struct Launched {
    id: AttemptId,
    source: Name,
    range: Range<u64>,
    progress: Progress,
}

fn launches(actions: Vec<Action<Name>>) -> Vec<Launched> {
    actions
        .into_iter()
        .map(|action| match action {
            Action::Launch {
                id,
                source,
                range,
                progress,
            } => Launched {
                id,
                source: *source,
                range,
                progress,
            },
            _ => panic!("expected only launches"),
        })
        .collect()
}

fn cancels(actions: &[Action<Name>]) -> Vec<AttemptId> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Cancel(id) => Some(*id),
            _ => None,
        })
        .collect()
}

fn writes(actions: &[Action<Name>]) -> Vec<Range<u64>> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Write { offset, data } => Some(*offset..offset + data.len() as u64),
            _ => None,
        })
        .collect()
}

fn bytes(len: u64) -> Bytes {
    Bytes::from(vec![0; len as usize])
}

/// Sources named `names` each start one chunk of a file with one chunk per
/// source at `t0`.
fn running(config: Config, names: &[Name], t0: Instant) -> (Schedule<Name>, Vec<Launched>) {
    let mut schedule = Schedule::new(config, names.len() as u64 * CHUNK, t0);
    for &name in names {
        schedule.admit(name, t0);
    }
    let launched = launches(schedule.assign(t0));
    (schedule, launched)
}

/// `a` trickles chunk 0 while `b` finishes chunk 1 at 10 ms and then
/// duplicates chunk 0 on trial until 1.01 s.
fn trial(t0: Instant) -> (Schedule<Name>, Launched, Launched) {
    let (mut schedule, mut launched) = running(config(), &["a", "b"], t0);
    let b = launched.pop().unwrap();
    let a = launched.pop().unwrap();
    a.progress.record(10, || t0 + ms(5));
    b.progress.record(CHUNK, || t0 + ms(10));
    let done = schedule.attempt_done(b.id, bytes(CHUNK), Ok(()), t0 + ms(10));
    assert_eq!(writes(&done), vec![CHUNK..2 * CHUNK]);
    let mut duplicate = launches(schedule.assign(t0 + ms(10)));
    assert_eq!(duplicate.len(), 1);
    let duplicate = duplicate.pop().unwrap();
    assert_eq!((duplicate.source, duplicate.range.clone()), ("b", 0..CHUNK));
    (schedule, a, duplicate)
}

#[test]
fn test_faster_duplicate_is_kept_and_a_bottleneck_stops_admission() {
    let t0 = Instant::now();
    let (mut schedule, _, duplicate) = trial(t0);
    duplicate.progress.record(200, || t0 + ms(500));

    let judged = schedule.tick(t0 + ms(1010));
    assert!(cancels(&judged).is_empty());
    assert!(schedule.attempts[&duplicate.id].trial.is_none());
    assert!(!schedule.admitting);
}

#[test]
fn test_slower_duplicate_is_cancelled_and_not_retried() {
    let t0 = Instant::now();
    let (mut schedule, a, duplicate) = trial(t0);
    a.progress.record(510, || t0 + ms(1000));
    duplicate.progress.record(100, || t0 + ms(500));

    let judged = schedule.tick(t0 + ms(1010));
    assert_eq!(cancels(&judged), vec![duplicate.id]);
    assert!(schedule.duplicate_candidate(t0 + ms(1010)).is_none());
    assert!(schedule.assign(t0 + ms(1010)).is_empty());
}

#[test]
fn test_primary_fault_promotes_the_duplicate() {
    let t0 = Instant::now();
    let (mut schedule, a, duplicate) = trial(t0);
    let fault = Fault::Transport(anyhow::anyhow!("reset"));
    let faulted = schedule.attempt_done(a.id, bytes(10), Err(fault), t0 + ms(20));
    assert_eq!(writes(&faulted), vec![0..10]);
    assert!(schedule.assign(t0 + ms(20)).is_empty());

    assert!(schedule.tick(t0 + ms(1010)).is_empty());
    duplicate.progress.record(CHUNK, || t0 + ms(1100));
    let done = schedule.attempt_done(duplicate.id, bytes(CHUNK), Ok(()), t0 + ms(1100));
    assert!(cancels(&done).is_empty());
    assert_eq!(writes(&done), vec![0..CHUNK]);
    assert_eq!(schedule.next_in_order(), Some(0..CHUNK));
    assert_eq!(schedule.next_in_order(), Some(CHUNK..2 * CHUNK));
    assert!(schedule.is_complete());
}

#[test]
fn test_duplicates_the_chunk_finishing_last() {
    let t0 = Instant::now();
    let (mut schedule, launched) = running(config(), &["a", "b", "c"], t0);
    let [a, b, c] = <[Launched; 3]>::try_from(launched).ok().unwrap();
    a.progress.record(50, || t0 + ms(5));
    b.progress.record(10, || t0 + ms(5));
    c.progress.record(CHUNK, || t0 + ms(10));
    schedule.attempt_done(c.id, bytes(CHUNK), Ok(()), t0 + ms(10));

    let duplicate = launches(schedule.assign(t0 + ms(10)));
    assert_eq!(duplicate.len(), 1);
    assert_eq!(duplicate[0].source, "c");
    assert_eq!(duplicate[0].range, b.range);
}

#[test]
fn test_admission_waits_for_the_interval_and_the_cap() {
    let t0 = Instant::now();
    let config = Config {
        peer_cap: Some(1),
        ..config()
    };
    let mut schedule = Schedule::new(config, 2 * CHUNK, t0);
    assert!(schedule.wants_source(t0));
    schedule.admit("a", t0);
    assert!(!schedule.wants_source(t0));
    assert!(schedule.tick(t0).is_empty());
    assert!(!schedule.wants_source(t0));
}

#[test]
fn test_a_fault_keeps_only_bytes_past_the_stored_prefix() {
    let mut chunk = Chunk::split(CHUNK, CHUNK).pop().unwrap();
    assert_eq!(
        chunk.keep(0, bytes(300)).map(|(o, d)| (o, d.len())),
        Some((0, 300))
    );
    assert!(chunk.keep(0, bytes(200)).is_none());
    assert_eq!(
        chunk.keep(100, bytes(400)).map(|(o, d)| (o, d.len())),
        Some((300, 200))
    );
    assert_eq!(chunk.missing(), 500..CHUNK);
}

fn peer(schedule: &Schedule<Name>, name: Name) -> &Peer<Name> {
    schedule
        .peers
        .iter()
        .find(|p| *p.source == name)
        .unwrap_or_else(|| panic!("{name} was not admitted"))
}

fn transport() -> Fault {
    Fault::Transport(anyhow::anyhow!("connection refused"))
}

#[test]
fn test_slow_first_source_is_out_raced_and_kept() {
    let t0 = Instant::now();
    let mut schedule = Schedule::new(config(), CHUNK, t0);
    schedule.admit("slow", t0);
    let slow = launches(schedule.assign(t0)).pop().unwrap();
    assert!(!schedule.wants_source(t0 + ms(10)));
    assert!(schedule.tick(t0 + ms(10)).is_empty());
    assert!(schedule.wants_source(t0 + ms(10)));

    schedule.admit("fast", t0 + ms(10));
    let mut duplicate = launches(schedule.assign(t0 + ms(10)));
    assert_eq!(duplicate.len(), 1);
    let fast = duplicate.pop().unwrap();
    assert_eq!((fast.source, fast.range.clone()), ("fast", 0..CHUNK));
    fast.progress.record(CHUNK, || t0 + ms(12));
    let done = schedule.attempt_done(fast.id, bytes(CHUNK), Ok(()), t0 + ms(12));
    assert_eq!(cancels(&done), vec![slow.id]);

    assert_eq!(peer(&schedule, "fast").stats.arrived_after, ms(10));
    assert_eq!(peer(&schedule, "fast").stats.chunks_won, 1);
    assert_eq!(peer(&schedule, "slow").stats.chunks_won, 0);
    assert_eq!(peer(&schedule, "slow").state, PeerState::Idle);
    assert_eq!(peer(&schedule, "slow").stats.fault, None);
}

/// The single source of a one-chunk file is refused `rests.len()` times in
/// a row, each time when its rest after the previous refusal ends, and
/// rests for `rests` seconds; returns when the last rest ends.
fn refuse(schedule: &mut Schedule<Name>, rests: &[u64], t0: Instant) -> Instant {
    let mut now = t0;
    for &rest in rests {
        let a = launches(schedule.assign(now)).pop().unwrap();
        schedule.attempt_done(a.id, Bytes::new(), Err(transport()), now);
        let until = now + Duration::from_secs(rest);
        assert_eq!(peer(schedule, "a").state, PeerState::Resting(until));
        assert!(schedule.assign(until - ms(1)).is_empty());
        now = until;
    }
    now
}

#[test]
fn test_source_leaves_after_five_transport_faults_without_progress() {
    let t0 = Instant::now();
    let mut schedule = Schedule::new(config(), CHUNK, t0);
    schedule.admit("a", t0);
    let now = refuse(&mut schedule, &[2, 8, 32, 128], t0);

    let a = launches(schedule.assign(now)).pop().unwrap();
    schedule.attempt_done(a.id, Bytes::new(), Err(transport()), now);
    assert_eq!(peer(&schedule, "a").state, PeerState::Gone);
    assert!(peer(&schedule, "a").stats.fault.is_some());
    schedule.sources_ended();
    assert!(schedule.is_stranded());
}

#[test]
fn test_recovering_source_is_kept() {
    let t0 = Instant::now();
    let mut schedule = Schedule::new(config(), CHUNK, t0);
    schedule.admit("a", t0);
    let now = refuse(&mut schedule, &[2, 8, 32, 128], t0);

    let a = launches(schedule.assign(now)).pop().unwrap();
    a.progress.record(CHUNK, || now);
    schedule.attempt_done(a.id, bytes(CHUNK), Ok(()), now);
    assert_eq!(peer(&schedule, "a").state, PeerState::Idle);
    assert_eq!(peer(&schedule, "a").stats.fault, None);
    assert_eq!(schedule.next_in_order(), Some(0..CHUNK));
}

#[test]
fn test_progress_resets_the_fault_count() {
    let t0 = Instant::now();
    let mut schedule = Schedule::new(config(), CHUNK, t0);
    schedule.admit("a", t0);
    let mut now = t0;
    for start in (0..CHUNK).step_by(100).take(6) {
        let a = launches(schedule.assign(now)).pop().unwrap();
        assert_eq!(a.range, start..CHUNK);
        a.progress.record(100, || now);
        schedule.attempt_done(a.id, bytes(100), Err(transport()), now);
        now += Duration::from_secs(2);
        assert_eq!(peer(&schedule, "a").state, PeerState::Resting(now));
    }
    assert_eq!(peer(&schedule, "a").stats.fault, None);
}

#[test]
fn test_integrity_fault_removes_the_source() {
    let t0 = Instant::now();
    let (mut schedule, launched) = running(config(), &["wrong", "honest"], t0);
    let [wrong, honest] = <[Launched; 2]>::try_from(launched).ok().unwrap();
    let fault = Fault::Integrity(anyhow::anyhow!("returned 200"));
    let faulted = schedule.attempt_done(wrong.id, Bytes::new(), Err(fault), t0);
    assert!(writes(&faulted).is_empty());
    assert_eq!(peer(&schedule, "wrong").state, PeerState::Gone);
    assert!(peer(&schedule, "wrong").stats.fault.is_some());

    honest.progress.record(CHUNK, || t0 + ms(5));
    schedule.attempt_done(honest.id, bytes(CHUNK), Ok(()), t0 + ms(5));
    let retry = launches(schedule.assign(t0 + ms(5)));
    assert_eq!(retry.len(), 1);
    assert_eq!(
        (retry[0].source, retry[0].range.clone()),
        ("honest", 0..CHUNK)
    );
    retry[0].progress.record(CHUNK, || t0 + ms(10));
    schedule.attempt_done(retry[0].id, bytes(CHUNK), Ok(()), t0 + ms(10));
    assert_eq!(peer(&schedule, "honest").stats.chunks_won, 2);
}
