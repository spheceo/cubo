use std::{
    sync::{
        Arc,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use backon::{BackoffBuilder, ExponentialBackoff, ExponentialBuilder};

#[derive(Default, Debug)]
pub(crate) struct PeerCountersAtomic {
    pub fetched_bytes: AtomicU64,
    pub uploaded_bytes: AtomicU64,
    pub total_time_connecting_ms: AtomicU64,
    pub incoming_connections: AtomicU32,
    pub outgoing_connection_attempts: AtomicU32,
    pub outgoing_connections: AtomicU32,
    pub errors: AtomicU32,
    pub fetched_chunks: AtomicU32,
    pub downloaded_and_checked_pieces: AtomicU32,
    pub downloaded_and_checked_bytes: AtomicU64,
    pub total_piece_download_ms: AtomicU64,
    pub times_stolen_from_me: AtomicU32,
    pub times_i_stole: AtomicU32,
}

impl PeerCountersAtomic {
    pub(crate) fn on_piece_completed(&self, piece_len: u64, elapsed: Duration) {
        #[allow(clippy::cast_possible_truncation)]
        let elapsed = elapsed.as_millis() as u64;
        self.total_piece_download_ms
            .fetch_add(elapsed, Ordering::Release);
        self.downloaded_and_checked_pieces
            .fetch_add(1, Ordering::Release);
        self.downloaded_and_checked_bytes
            .fetch_add(piece_len, Ordering::Relaxed);
    }

    pub(crate) fn average_piece_download_time(&self) -> Option<Duration> {
        let downloaded_pieces = self.downloaded_and_checked_pieces.load(Ordering::Acquire);
        let total_download_time = self.total_piece_download_ms.load(Ordering::Acquire);
        if total_download_time == 0 || downloaded_pieces == 0 {
            return None;
        }
        Some(Duration::from_millis(
            total_download_time / downloaded_pieces as u64,
        ))
    }
}

fn backoff() -> ExponentialBackoff {
    ExponentialBuilder::new()
        .with_min_delay(Duration::from_secs(10))
        .with_factor(6.)
        .with_jitter()
        .with_max_delay(Duration::from_secs(3600))
        .with_total_delay(Some(Duration::from_secs(86400)))
        .without_max_times()
        .build()
}

#[derive(Debug)]
pub(crate) struct PeerStats {
    pub counters: Arc<PeerCountersAtomic>,
    backoff: ExponentialBackoff,
    stream_retry_until: Option<Instant>,
}

impl Default for PeerStats {
    fn default() -> Self {
        Self {
            counters: Arc::new(Default::default()),
            backoff: backoff(),
            stream_retry_until: None,
        }
    }
}

impl PeerStats {
    pub fn reset_backoff(&mut self) {
        self.backoff = backoff();
        // Called only for contributors to a successfully verified piece.
        // Bound the grace to one playback reserve, including time spent
        // waiting on connections. Failed retries never extend it.
        self.stream_retry_until = Some(Instant::now() + Duration::from_secs(270));
    }

    pub fn next_retry(&mut self, isolated_stream: bool) -> Option<Duration> {
        if isolated_stream && self.stream_retry_until.is_some_and(|until| Instant::now() < until) {
            // Keep the initial jittered delay. The normal 10s, 60s,
            // 360s progression can outlast the entire playback reserve.
            return backoff().next();
        }
        self.backoff.next()
    }
}

#[test]
fn short_retries_require_a_verified_contributor_and_an_isolated_reader() {
    let mut stats = PeerStats::default();
    let short = |delay: Option<Duration>| delay.unwrap() < Duration::from_secs(60);
    assert!(short(stats.next_retry(true)));
    assert!(!short(stats.next_retry(true)), "an unproven peer backs off");
    stats.reset_backoff();
    assert!(short(stats.next_retry(false)));
    assert!(!short(stats.next_retry(false)), "normal swarms still back off");
    stats.reset_backoff();
    let deadline = stats.stream_retry_until;
    for _ in 0..10 {
        assert!(short(stats.next_retry(true)));
        assert_eq!(stats.stream_retry_until, deadline);
    }
    stats.stream_retry_until = Some(Instant::now());
    assert!(short(stats.next_retry(true)));
    assert!(!short(stats.next_retry(true)), "retries are bounded");
}
