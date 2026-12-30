//! Playback soak harness: a real Core, a real (rate-limited) local swarm and
//! a virtual player that watches several episodes back to back — playing,
//! seeking forward and back, heartbeating, auto-advancing — while measuring
//! every stall.
//!
//! It exists because every previous playback fix was verified by watching
//! one episode by hand, and the failures that matter show up 40 minutes
//! into the second. Run it with `just soak`; tune with:
//!
//! - `CUBO_SOAK_SPEED`            media seconds per wall second (default 12)
//! - `CUBO_SOAK_EPISODE_SECONDS`  episode length (default 1200)
//! - `CUBO_SOAK_BANDWIDTH`        swarm speed as a multiple of the (sped-up)
//!   playback bitrate (default 2.0 — a modest real swarm; below 1.0 the
//!   source is slower than playback and stalls are physics, not bugs)
//!
//! `CUBO_SOAK_SPEED=1 CUBO_SOAK_EPISODE_SECONDS=3600` is a real-time,
//! multi-hour session.

use std::collections::BTreeSet;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use librqbit::limits::LimitsConfig;
use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{create_torrent, AddTorrent, AddTorrentOptions, CreateTorrentOptions, Session, SessionOptions};
use serde_json::{json, Value};
use tokio::sync::watch;

use crate::engine::{spawn_test_core, TestCore};
use crate::remuxer::OUTPUT_TS_OFFSET;
use crate::test_support::{ffmpeg, fixture_long_mkv, fixture_mkv, fixture_mp4, fragment_times, FixtureSpec};

const PIECE_BYTES: u32 = 256 * 1024;
/// Media the virtual player keeps buffered ahead (hls.js-like).
const BUFFER_AHEAD: f64 = 60.0;
const HEARTBEAT_EVERY: Duration = Duration::from_secs(2);

pub(crate) fn env_f64(name: &str, default: f64) -> f64 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

pub(crate) struct Torrent {
    pub(crate) magnet: String,
}

async fn seed(seeder: &Arc<Session>, content: &Path, name: &str, upload_kbps: u32) -> Torrent {
    seed_with_pieces(seeder, content, name, upload_kbps, PIECE_BYTES).await
}

pub(crate) async fn seed_with_pieces(
    seeder: &Arc<Session>,
    content: &Path,
    name: &str,
    upload_kbps: u32,
    piece_bytes: u32,
) -> Torrent {
    let torrent = create_torrent(
        content,
        CreateTorrentOptions {
            name: Some(name),
            piece_length: Some(piece_bytes),
            ..Default::default()
        },
        &BlockingSpawner::new(2),
    )
    .await
    .expect("create torrent");
    let magnet = format!("magnet:?xt=urn:btih:{}", torrent.info_hash().as_string());
    // Multi-file torrents map straight into output_folder; single files sit
    // next to it.
    let output = if content.is_dir() { content } else { content.parent().unwrap() };
    let handle = seeder
        .add_torrent(
            AddTorrent::from_bytes(torrent.as_bytes().unwrap()),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: Some(output.to_string_lossy().into_owned()),
                ratelimits: LimitsConfig {
                    upload_bps: NonZeroU32::new(upload_kbps * 1024),
                    download_bps: None,
                },
                ..Default::default()
            }),
        )
        .await
        .expect("seed torrent")
        .into_handle()
        .expect("seed handle");
    tokio::time::timeout(Duration::from_secs(120), handle.wait_until_completed())
        .await
        .expect("seeder verify timeout")
        .expect("seeder verify");
    Torrent { magnet }
}

#[derive(Clone, Copy, Debug)]
enum Seek {
    /// Jump by this many seconds from the playhead.
    By(f64),
    /// Jump to this fraction of the duration.
    To(f64),
}

struct Episode {
    label: &'static str,
    magnet: String,
    /// `tv:<id>:<season>:<episode>` lets Core pick a pack file by name when
    /// no index is given (Torrentio omits it for some packs).
    media_key: String,
    file_index: Option<usize>,
    expected_file: &'static str,
    /// For direct play: the bytes the player must receive.
    source: PathBuf,
    resume: f64,
    /// Seeks fired when playback passes each fraction of the duration.
    seeks: Vec<(f64, Seek)>,
}

#[derive(Debug, Default, serde::Serialize)]
struct Report {
    label: &'static str,
    mode: String,
    ready_ms: u64,
    first_frame_ms: u64,
    media_seconds: f64,
    stalls: u32,
    stall_seconds: f64,
    max_stall_seconds: f64,
    seek_latencies: Vec<f64>,
    segments: usize,
    fetch_errors: u32,
    remux_restarts: u64,
}

pub(crate) struct Client {
    pub(crate) http: reqwest::Client,
    base: String,
    token: String,
}

impl Client {
    pub(crate) fn new(core: &TestCore) -> Self {
        Self {
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(90))
                .build()
                .unwrap(),
            base: core.base_url.clone(),
            token: core.token.clone(),
        }
    }

    pub(crate) async fn json(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> (u16, Value) {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.expect("core request");
        let status = response.status().as_u16();
        let value = response.json::<Value>().await.unwrap_or(Value::Null);
        (status, value)
    }

    pub(crate) fn media_url(&self, session: &str, file: &str) -> String {
        format!("{}/v1/sessions/{session}/{file}?token={}", self.base, self.token)
    }
}

/// Shared between the playback clock and the fetcher, like a <video>
/// element and hls.js.
struct Buffer {
    playhead: f64,
    /// Segments (HLS) or 1 MB chunks (direct) held by the "media element".
    held: BTreeSet<usize>,
    errors: u32,
    fetched: usize,
    failure: Option<String>,
}

async fn wait_ready(client: &Client, id: &str) -> Value {
    let started = Instant::now();
    loop {
        let (status, body) = client
            .json(reqwest::Method::GET, &format!("/v1/sessions/{id}"), None)
            .await;
        assert_eq!(status, 200, "session status: {body}");
        match body["phase"].as_str() {
            Some("ready") => return body,
            Some("failed") => panic!("session failed: {body}"),
            _ => {}
        }
        assert!(started.elapsed() < Duration::from_secs(120), "session never became ready: {body}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// Plays one episode to the end. `unit_of(time)` maps a media time to the
/// unit (segment or chunk) that must be held to show it; `fetch(unit)`
/// retrieves and validates one unit.
#[allow(clippy::too_many_arguments)]
async fn play<F, Fut>(
    client: &Client,
    session: &str,
    episode: &Episode,
    duration: f64,
    unit_count: usize,
    unit_of: impl Fn(f64) -> usize + Send + Sync + 'static,
    unit_start: impl Fn(usize) -> f64 + Send + Sync + 'static,
    fetch: F,
    report: &mut Report,
    started: Instant,
) where
    F: Fn(usize) -> Fut + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<(), String>> + Send,
{
    let speed = env_f64("CUBO_SOAK_SPEED", 12.0);
    let unit_of = Arc::new(unit_of);
    let unit_start = Arc::new(unit_start);
    let buffer = Arc::new(Mutex::new(Buffer {
        playhead: episode.resume,
        held: BTreeSet::new(),
        errors: 0,
        fetched: 0,
        failure: None,
    }));
    // Bumped on every seek: an in-flight fetch for the old position is
    // abandoned, as hls.js aborts its fragment loader.
    let (seek_tx, seek_rx) = watch::channel(0u64);
    let (stop_tx, stop_rx) = watch::channel(false);
    let fetcher = {
        let buffer = buffer.clone();
        let unit_of = unit_of.clone();
        let unit_start = unit_start.clone();
        let mut seek_rx = seek_rx.clone();
        let stop_rx = stop_rx.clone();
        tokio::spawn(async move {
            loop {
                let stopped = *stop_rx.borrow();
                if stopped {
                    return;
                }
                let next = {
                    let state = buffer.lock().unwrap();
                    let from = unit_of(state.playhead);
                    (from..unit_count)
                        .find(|unit| !state.held.contains(unit))
                        .filter(|unit| unit_start(*unit) - state.playhead < BUFFER_AHEAD)
                };
                let Some(unit) = next else {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    continue;
                };
                seek_rx.borrow_and_update();
                let result = tokio::select! {
                    result = fetch(unit) => Some(result),
                    _ = seek_rx.changed() => None,
                };
                let retry = {
                    let mut state = buffer.lock().unwrap();
                    match result {
                        Some(Ok(())) => {
                            state.held.insert(unit);
                            state.fetched += 1;
                            false
                        }
                        Some(Err(error)) => {
                            eprintln!("  fetch error: {error}");
                            state.errors += 1;
                            if state.errors > 20 {
                                state.failure = Some(error);
                                return;
                            }
                            true
                        }
                        None => false,
                    }
                };
                if retry {
                    tokio::time::sleep(Duration::from_millis(500)).await;
                }
            }
        })
    };

    let mut seeks = episode.seeks.clone();
    let mut last_tick = Instant::now();
    let mut last_heartbeat = Instant::now() - HEARTBEAT_EVERY;
    let mut first_frame = false;
    let mut seek_started: Option<Instant> = None;
    let mut stall_started: Option<Instant> = None;
    let mut seek_generation = 0u64;
    loop {
        tokio::time::sleep(Duration::from_millis(40)).await;
        let now = Instant::now();
        let wall = now.duration_since(last_tick).as_secs_f64();
        last_tick = now;
        let (playhead, covered) = {
            let mut state = buffer.lock().unwrap();
            if let Some(failure) = &state.failure {
                panic!("{}: playback failed: {failure}", episode.label);
            }
            let unit = unit_of(state.playhead);
            let covered = state.held.contains(&unit);
            if covered {
                // Advance, but never past the end of the held range.
                let mut limit = unit;
                while state.held.contains(&(limit + 1)) {
                    limit += 1;
                }
                let held_until = if limit + 1 >= unit_count { duration } else { unit_start(limit + 1) };
                state.playhead = (state.playhead + wall * speed).min(held_until).min(duration);
                // Back buffer, like MSE eviction behind the playhead.
                let behind = unit_of((state.playhead - 90.0).max(0.0));
                state.held.retain(|held| *held >= behind);
            }
            (state.playhead, covered)
        };

        if covered {
            if !first_frame {
                first_frame = true;
                report.first_frame_ms = started.elapsed().as_millis() as u64;
            }
            if let Some(since) = seek_started.take() {
                report.seek_latencies.push(since.elapsed().as_secs_f64());
            }
            if let Some(since) = stall_started.take() {
                let length = since.elapsed().as_secs_f64();
                report.stalls += 1;
                report.stall_seconds += length;
                report.max_stall_seconds = report.max_stall_seconds.max(length);
                eprintln!("  [{}] stall of {length:.2}s at {playhead:.1}s", episode.label);
            }
        } else if first_frame && seek_started.is_none() && stall_started.is_none() && playhead < duration - 0.5 {
            stall_started = Some(now);
        }

        if now.duration_since(last_heartbeat) >= HEARTBEAT_EVERY {
            last_heartbeat = now;
            let (status, body) = client
                .json(
                    reqwest::Method::POST,
                    &format!("/v1/sessions/{session}/heartbeat"),
                    Some(json!({ "positionSeconds": playhead, "playing": covered })),
                )
                .await;
            assert!(status == 204 || status == 200, "heartbeat {status}: {body}");
        }

        if let Some(position) = seeks.iter().position(|(at, _)| playhead >= at * duration) {
            let (_, seek) = seeks.remove(position);
            let target = match seek {
                Seek::By(delta) => playhead + delta,
                Seek::To(fraction) => fraction * duration,
            }
            .clamp(0.0, duration - 5.0);
            eprintln!("  [{}] seek {playhead:.1}s -> {target:.1}s", episode.label);
            buffer.lock().unwrap().playhead = target;
            seek_generation += 1;
            let _ = seek_tx.send(seek_generation);
            stall_started = None;
            seek_started = Some(Instant::now());
        }

        if playhead >= duration - 0.5 {
            break;
        }
    }
    let _ = stop_tx.send(true);
    fetcher.abort();
    let state = buffer.lock().unwrap();
    report.segments = state.fetched;
    report.fetch_errors = state.errors;
    report.media_seconds = duration - episode.resume;
}

pub(crate) fn playlist_starts(text: &str) -> Vec<f64> {
    let mut starts = Vec::new();
    let mut at = 0.0;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("#EXTINF:") {
            starts.push(at);
            at += rest.trim_end_matches(',').parse::<f64>().unwrap();
        }
    }
    starts
}

async fn watch_episode(client: &Client, episode: &Episode, peer: std::net::SocketAddr) -> (Report, Value) {
    let started = Instant::now();
    let (status, created) = client
        .json(
            reqwest::Method::POST,
            "/v1/sessions",
            Some(json!({
                "magnet": episode.magnet,
                "fileIndex": episode.file_index,
                "resumeSeconds": episode.resume,
                "hevc": true,
                "peers": [peer],
                "mediaKey": episode.media_key,
            })),
        )
        .await;
    assert_eq!(status, 201, "create session: {created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let ready = wait_ready(client, &id).await;
    assert_eq!(
        ready["fileName"].as_str(),
        Some(episode.expected_file),
        "{}: Core picked the wrong file",
        episode.label
    );
    let mut report = Report {
        label: episode.label,
        mode: ready["mode"].as_str().unwrap_or("?").to_owned(),
        ready_ms: started.elapsed().as_millis() as u64,
        ..Default::default()
    };
    let duration = ready["durationSeconds"].as_f64().expect("duration");

    if report.mode == "hls" {
        let playlist = client
            .http
            .get(client.media_url(&id, "hls/media.m3u8"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert!(playlist.contains("#EXT-X-ENDLIST"), "playlist is not VOD");
        let starts = Arc::new(playlist_starts(&playlist));
        let init = client
            .http
            .get(client.media_url(&id, "hls/init.mp4"))
            .send()
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let count = starts.len();
        let lookup = starts.clone();
        let unit_start = starts.clone();
        let fetch_starts = starts.clone();
        let http = client.http.clone();
        let base = client.media_url(&id, "hls/");
        let init = Arc::new(init);
        let label = episode.label;
        let fetch = move |unit: usize| {
            let http = http.clone();
            let url = base.replacen("hls/?", &format!("hls/{unit}.m4s?"), 1);
            let init = init.clone();
            let starts = fetch_starts.clone();
            async move {
                let response = http.get(url).send().await.map_err(|error| error.to_string())?;
                if !response.status().is_success() {
                    return Err(format!("segment {unit}: HTTP {}", response.status()));
                }
                let bytes = response.bytes().await.map_err(|error| error.to_string())?;
                let times = fragment_times(&init, &bytes, OUTPUT_TS_OFFSET);
                let planned = starts[unit];
                let first = times.first().map(|time| time.0).unwrap_or(f64::NAN);
                if (first - planned).abs() > 0.25 {
                    panic!("{label}: segment {unit} starts at {first:.3}, playlist says {planned:.3}");
                }
                Ok(())
            }
        };
        play(
            client,
            &id,
            episode,
            duration,
            count,
            move |time| lookup.partition_point(|start| *start <= time).saturating_sub(1),
            move |unit| unit_start[unit],
            fetch,
            &mut report,
            started,
        )
        .await;
    } else {
        let source = Arc::new(std::fs::read(&episode.source).unwrap());
        let chunk = 1024 * 1024usize;
        let count = source.len().div_ceil(chunk);
        let bytes_per_second = source.len() as f64 / duration;
        let http = client.http.clone();
        let url = client.media_url(&id, "stream");
        let fetch = move |unit: usize| {
            let http = http.clone();
            let url = url.clone();
            let source = source.clone();
            async move {
                let start = unit * chunk;
                let end = (start + chunk).min(source.len()) - 1;
                let response = http
                    .get(url)
                    .header("range", format!("bytes={start}-{end}"))
                    .send()
                    .await
                    .map_err(|error| error.to_string())?;
                if response.status().as_u16() != 206 {
                    return Err(format!("range {start}: HTTP {}", response.status()));
                }
                let bytes = response.bytes().await.map_err(|error| error.to_string())?;
                assert_eq!(&bytes[..], &source[start..=end], "direct bytes differ at {start}");
                Ok(())
            }
        };
        play(
            client,
            &id,
            episode,
            duration,
            count,
            move |time| ((time * bytes_per_second) as usize / chunk).min(count - 1),
            move |unit| (unit * chunk) as f64 / bytes_per_second,
            fetch,
            &mut report,
            started,
        )
        .await;
    }

    let (_, status) = client
        .json(reqwest::Method::GET, &format!("/v1/sessions/{id}"), None)
        .await;
    assert_eq!(status["phase"], "ready", "session degraded during playback: {status}");
    report.remux_restarts = status["remux"]["restarts"].as_u64().unwrap_or(0);
    // Auto-advance: leaving the episode closes its session.
    let (code, _) = client
        .json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None)
        .await;
    assert_eq!(code, 204);
    (report, ready)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "long-running soak; run with `just soak`"]
async fn playback_soak() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "session=info,remux=info,warn".into()))
        .with_test_writer()
        .try_init();
    assert!(ffmpeg().is_some(), "the soak needs ffmpeg on PATH");
    let episode_seconds = env_f64("CUBO_SOAK_EPISODE_SECONDS", 1200.0) as u32;

    let root = std::env::temp_dir().join(format!("cubo-soak-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    let pack = seed_root.join("Show.S01.1080p");
    std::fs::create_dir_all(&pack).unwrap();

    // A season pack (two episodes, picked by file index), an HEVC episode,
    // and a direct-play movie.
    let ep1 = fixture_long_mkv(FixtureSpec::default(), episode_seconds).expect("ep1 fixture");
    let ep2 = fixture_long_mkv(
        FixtureSpec { keyframe_every: 5.3, ..FixtureSpec::default() },
        episode_seconds,
    )
    .expect("ep2 fixture");
    let ep3 = fixture_long_mkv(
        FixtureSpec { hevc: true, keyframe_every: 4.1, ..FixtureSpec::default() },
        episode_seconds,
    )
    .expect("ep3 fixture");
    let movie = fixture_mp4(600).expect("movie fixture");
    let pack_ep1 = pack.join("Show.S01E01.mkv");
    let pack_ep2 = pack.join("Show.S01E02.mkv");
    std::fs::copy(&ep1, &pack_ep1).unwrap();
    std::fs::copy(&ep2, &pack_ep2).unwrap();
    let single_ep3 = seed_root.join("Show.S01E03.HEVC.mkv");
    std::fs::copy(&ep3, &single_ep3).unwrap();
    let single_movie = seed_root.join("Movie.2026.mp4");
    std::fs::copy(&movie, &single_movie).unwrap();

    // Throttle relative to the fastest fixture's bitrate at playback speed.
    let bitrate = [&pack_ep1, &pack_ep2, &single_ep3]
        .iter()
        .map(|path| std::fs::metadata(path).unwrap().len() as f64 / f64::from(episode_seconds))
        .chain([std::fs::metadata(&single_movie).unwrap().len() as f64 / 600.0])
        .fold(0.0, f64::max);
    let speed = env_f64("CUBO_SOAK_SPEED", 12.0);
    let upload_kbps = (bitrate * speed * env_f64("CUBO_SOAK_BANDWIDTH", 2.0) / 1024.0).ceil() as u32;
    eprintln!("soak: speed {speed}x, seeder capped at {upload_kbps} KB/s per torrent");
    let seeder = Session::new_with_opts(
        seed_root.clone(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            persistence: None,
            listen: Some(librqbit::ListenerOptions {
                listen_addr: (std::net::Ipv4Addr::LOCALHOST, 0).into(),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let pack_torrent = seed(&seeder, &pack, "Show.S01.1080p", upload_kbps).await;
    let ep3_torrent = seed(&seeder, &single_ep3, "Show.S01E03.HEVC.mkv", upload_kbps).await;
    let movie_torrent = seed(&seeder, &single_movie, "Movie.2026.mp4", upload_kbps).await;
    let peer = seeder.listen_addr().unwrap();

    // Budget smaller than two episodes: closed episodes must make room (cut
    // to their opening, or deleted) while the live one is never touched.
    let episode_bytes = std::fs::metadata(&pack_ep1).unwrap().len();
    let core = spawn_test_core(&root.join("core"), episode_bytes * 3 / 2).await;
    let client = Client::new(&core);

    let mut episodes = vec![
        // Picked by filename (no index), like a pack Torrentio lists without fileIdx.
        Episode {
            label: "S01E01",
            magnet: pack_torrent.magnet.clone(),
            media_key: "tv:1:1:1".into(),
            file_index: None,
            expected_file: "Show.S01E01.mkv",
            source: pack_ep1.clone(),
            resume: 0.0,
            seeks: vec![
                (0.20, Seek::By(8.0)),
                (0.25, Seek::By(420.0)),
                (0.62, Seek::By(-300.0)),
                (0.70, Seek::To(0.93)),
            ],
        },
        // Same pack by explicit index (filled in after E01 reveals the order).
        Episode {
            label: "S01E02",
            magnet: pack_torrent.magnet.clone(),
            media_key: "tv:1:1:2".into(),
            file_index: None,
            expected_file: "Show.S01E02.mkv",
            source: pack_ep2.clone(),
            resume: 180.0,
            seeks: vec![(0.40, Seek::By(-20.0)), (0.55, Seek::To(0.80))],
        },
        Episode {
            label: "S01E03-hevc",
            magnet: ep3_torrent.magnet.clone(),
            media_key: "tv:1:1:3".into(),
            file_index: None,
            expected_file: "Show.S01E03.HEVC.mkv",
            source: single_ep3.clone(),
            resume: 0.0,
            seeks: vec![(0.50, Seek::By(120.0))],
        },
        Episode {
            label: "movie-direct",
            magnet: movie_torrent.magnet.clone(),
            media_key: "movie:1".into(),
            file_index: None,
            expected_file: "Movie.2026.mp4",
            source: single_movie.clone(),
            resume: 60.0,
            seeks: vec![(0.40, Seek::By(90.0)), (0.70, Seek::By(-150.0))],
        },
        // The first episode again: by now only its opening is on disk.
        Episode {
            label: "S01E01-again",
            magnet: pack_torrent.magnet.clone(),
            media_key: "tv:1:1:1".into(),
            file_index: None,
            expected_file: "Show.S01E01.mkv",
            source: pack_ep1.clone(),
            resume: 0.0,
            seeks: vec![(0.15, Seek::To(0.80))],
        },
    ];

    let mut reports = Vec::new();
    let mut pack_hash: Option<String> = None;
    for position in 0..episodes.len() {
        let episode = &episodes[position];
        eprintln!("== {} ==", episode.label);
        let (report, ready) = watch_episode(&client, episode, peer).await;
        eprintln!("{}", serde_json::to_string(&report).unwrap());
        reports.push(report);
        if position == 0 {
            // The pack has two files; E02 is the other index.
            let first = ready["fileIndex"].as_u64().unwrap() as usize;
            episodes[1].file_index = Some(1 - first);
            pack_hash = ready["infoHash"].as_str().map(str::to_owned);
        }
        if position == 2 {
            // While E03 played, the closed pack pushed the cache over budget
            // and must have made room, by shrinking or by going altogether.
            // The live file never does: E03 just played to its end.
            let pack_hash = pack_hash.as_deref().unwrap();
            let mut cache = Value::Null;
            wait_until("the cache fits its budget again", async || {
                cache = client.json(reqwest::Method::GET, "/v1/cache", None).await.1;
                cache["usedBytes"].as_u64().unwrap() <= cache["maxBytes"].as_u64().unwrap()
            })
            .await;
            let cached: Vec<&str> = cache["entries"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|entry| entry["infoHash"].as_str())
                .collect();
            eprintln!("cache after E03: {} used of {} budget, entries {cached:?}", cache["usedBytes"], cache["maxBytes"]);
            let live = std::fs::metadata(&single_ep3).unwrap().len();
            assert!(cache["usedBytes"].as_u64().unwrap() >= live, "the live episode lost pieces");
            if !cfg!(any(target_os = "linux", target_os = "macos")) {
                assert!(!cached.contains(&pack_hash), "closed season pack was not evicted under cache pressure");
            }
        }
    }

    eprintln!("\n=== soak summary ===");
    for report in &reports {
        eprintln!("{}", serde_json::to_string(report).unwrap());
    }
    for report in &reports {
        assert!(report.ready_ms < 30_000, "{}: slow start {} ms", report.label, report.ready_ms);
        assert!(
            report.max_stall_seconds < 5.0,
            "{}: stalled {:.1}s mid-playback",
            report.label,
            report.max_stall_seconds
        );
        assert!(report.stalls <= 3, "{}: {} stalls", report.label, report.stalls);
        for latency in &report.seek_latencies {
            assert!(*latency < 15.0, "{}: seek took {latency:.1}s", report.label);
        }
    }

    drop(core);
    seeder.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}

/// Serves a real Core and a throttled local seeder for manual/browser
/// testing against fixture files, and writes `lab.json` (Core URL, token,
/// seeder address, magnets) next to them.
///
/// `CUBO_LAB_DIR=/path/with/mkvs cargo test -p cubo-engine browser_lab -- --ignored --nocapture`
/// CUBO_LAB_PIECE_KIB is a single size or one per file in filename order.
/// CUBO_LAB_CACHE_MIB defaults to the 1 GiB playback budget.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "interactive: serves fixture sessions for browser testing"]
async fn browser_lab() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "session=info,remux=info,warn".into()))
        .with_test_writer()
        .try_init();
    let dir = PathBuf::from(std::env::var("CUBO_LAB_DIR").expect("CUBO_LAB_DIR"));
    let minutes = env_f64("CUBO_LAB_MINUTES", 30.0);
    let upload_kbps = env_f64("CUBO_LAB_UPLOAD_KBPS", 400.0) as u32;
    let cache_mib = env_f64("CUBO_LAB_CACHE_MIB", 1024.0) as u64;
    let piece_sizes: Vec<u32> = std::env::var("CUBO_LAB_PIECE_KIB")
        .unwrap_or_else(|_| (PIECE_BYTES / 1024).to_string())
        .split(',')
        .map(|size| size.trim().parse::<u32>().expect("piece size in KiB") * 1024)
        .collect();
    let seeder = Session::new_with_opts(
        dir.clone(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            persistence: None,
            listen: Some(librqbit::ListenerOptions {
                listen_addr: (std::net::Ipv4Addr::LOCALHOST, 0).into(),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let mut magnets = serde_json::Map::new();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| matches!(path.extension().and_then(|ext| ext.to_str()), Some("mkv" | "mp4")))
        .collect();
    files.sort();
    assert!(piece_sizes.len() == 1 || piece_sizes.len() == files.len());
    for (i, file) in files.iter().enumerate() {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        let torrent = seed_with_pieces(&seeder, file, &name, upload_kbps, piece_sizes[i % piece_sizes.len()]).await;
        magnets.insert(name, Value::String(torrent.magnet));
    }
    let root = std::env::temp_dir().join(format!("cubo-lab-core-{}", uuid::Uuid::new_v4()));
    let core = spawn_test_core(&root, cache_mib * 1024 * 1024).await;
    let lab = json!({
        "core": core.base_url,
        "token": core.token,
        "peer": seeder.listen_addr().unwrap(),
        "magnets": magnets,
    });
    std::fs::write(dir.join("lab.json"), serde_json::to_vec_pretty(&lab).unwrap()).unwrap();
    eprintln!("LAB {lab}");
    tokio::time::sleep(Duration::from_secs_f64(minutes * 60.0)).await;
}

/// A local seeder on loopback with DHT and trackers off.
pub(crate) async fn loopback_seeder(root: &Path) -> Arc<Session> {
    Session::new_with_opts(
        root.to_path_buf(),
        SessionOptions {
            dht: None,
            disable_trackers: true,
            disable_local_service_discovery: true,
            persistence: None,
            listen: Some(librqbit::ListenerOptions {
                listen_addr: (std::net::Ipv4Addr::LOCALHOST, 0).into(),
                ..Default::default()
            }),
            ..Default::default()
        },
    )
    .await
    .unwrap()
}

pub(crate) async fn open_session(client: &Client, body: Value) -> (Value, Duration) {
    let started = Instant::now();
    let (status, created) = client.json(reqwest::Method::POST, "/v1/sessions", Some(body)).await;
    assert_eq!(status, 201, "create session: {created}");
    let id = created["id"].as_str().unwrap().to_string();
    let ready = wait_ready(client, &id).await;
    (ready, started.elapsed())
}

/// Reopening a source Core already has must never wait on the swarm. With
/// DHT and trackers off and no peers passed, the only way these sessions
/// can start is from what Core kept: the managed torrent, or the saved
/// metadata plus the file on disk after a restart. rqbit resolves magnet
/// metadata from peers before checking what it manages, which used to hang
/// a reopened (already downloaded) source for the full resolve timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reopening_a_downloaded_source_needs_no_swarm() {
    if ffmpeg().is_none() {
        eprintln!("skipping: needs ffmpeg on PATH");
        return;
    }
    let root = std::env::temp_dir().join(format!("cubo-reopen-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    std::fs::create_dir_all(&seed_root).unwrap();
    let movie = seed_root.join("Movie.2026.mp4");
    std::fs::copy(fixture_mp4(30).expect("fixture"), &movie).unwrap();
    let seeder = loopback_seeder(&seed_root).await;
    let torrent = seed(&seeder, &movie, "Movie.2026.mp4", 100_000).await;
    let peer = seeder.listen_addr().unwrap();

    let core_root = root.join("core");
    let core = spawn_test_core(&core_root, 4 * 1024 * 1024 * 1024).await;
    let client = Client::new(&core);
    let (first, _) = open_session(
        &client,
        json!({ "magnet": torrent.magnet, "peers": [peer], "hevc": false }),
    )
    .await;
    let first_id = first["id"].as_str().unwrap();
    // Download the whole file, then close: the torrent stays managed, paused.
    client
        .http
        .get(client.media_url(first_id, "stream"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let started = Instant::now();
    loop {
        let (_, status) = client
            .json(reqwest::Method::GET, &format!("/v1/sessions/{first_id}"), None)
            .await;
        if status["torrent"]["finished"].as_bool() == Some(true) {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(60), "download never finished: {status}");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    client
        .json(reqwest::Method::DELETE, &format!("/v1/sessions/{first_id}"), None)
        .await;

    let hash = torrent.magnet.rsplit(':').next().unwrap();
    let piece_record = core_root.join("piece-state").join(format!("{hash}.bitv"));
    let saved = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(bytes) = std::fs::read(&piece_record) {
                if bytes.iter().any(|byte| *byte != 0) {
                    break true;
                }
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    assert!(matches!(saved, Ok(true)), "piece record was not persisted");

    let (ready, reopened) = open_session(&client, json!({ "magnet": torrent.magnet, "hevc": false })).await;
    assert!(reopened < Duration::from_secs(5), "reopen took {reopened:?}");

    // The whole file is on disk, so the player's download bar is full.
    let id = ready["id"].as_str().unwrap();
    let (status, beat) = client
        .json(
            reqwest::Method::POST,
            &format!("/v1/sessions/{id}/heartbeat"),
            Some(json!({ "positionSeconds": 1.0, "playing": true })),
        )
        .await;
    assert_eq!(status, 200, "heartbeat: {beat}");
    let ranges = beat["availableRanges"].as_array().expect("availableRanges");
    assert_eq!(ranges.len(), 1, "{beat}");
    let duration = ready["durationSeconds"].as_f64().unwrap();
    assert_eq!(ranges[0][0].as_f64(), Some(0.0));
    assert!((ranges[0][1].as_f64().unwrap() - duration).abs() < 0.01, "{beat}");

    // A fresh Core over the same data dir (rqbit forgets torrents on
    // restart) starts from the saved metadata and the file on disk.
    let restarted = spawn_test_core(&core_root, 4 * 1024 * 1024 * 1024).await;
    let restarted_client = Client::new(&restarted);
    let (_, after_restart) =
        open_session(&restarted_client, json!({ "magnet": torrent.magnet, "hevc": false })).await;
    assert!(after_restart < Duration::from_secs(10), "restart reopen took {after_restart:?}");
    let _ = std::fs::remove_dir_all(&root);
}

/// A closed title that has to give up space keeps its opening and its index:
/// it starts again without the swarm, from the very same bytes, and what was
/// dropped comes back when it is needed.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_trimmed_title_starts_from_disk_and_fills_in_again() {
    use std::os::unix::fs::MetadataExt;
    if ffmpeg().is_none() {
        eprintln!("skipping: needs ffmpeg on PATH");
        return;
    }
    const MIB: u64 = 1024 * 1024;
    let root = std::env::temp_dir().join(format!("cubo-trimmed-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    std::fs::create_dir_all(&seed_root).unwrap();
    let movie = seed_root.join("Movie.2026.mkv");
    std::fs::copy(fixture_long_mkv(FixtureSpec::default(), 1200).expect("fixture"), &movie).unwrap();
    let size = std::fs::metadata(&movie).unwrap().len();
    assert!(size > 60 * MIB, "{size}");
    let seeder = loopback_seeder(&seed_root).await;
    let torrent = seed(&seeder, &movie, "Movie.2026.mkv", 200_000).await;
    let peer = seeder.listen_addr().unwrap();
    let core_root = root.join("core");
    // Over budget from the start: the title shrinks as soon as it is closed.
    let core = spawn_test_core(&core_root, 30 * MIB).await;
    let client = Client::new(&core);
    let request = json!({ "magnet": torrent.magnet, "peers": [peer], "hevc": false, "mediaKey": "movie:1" });
    let segment = |id: &str, file: &str| {
        let request = client.http.get(client.media_url(id, file)).send();
        async move { request.await.unwrap().error_for_status().unwrap().bytes().await.unwrap() }
    };

    // Demand-driven downloads no longer fill the movie in the background.
    // A second viewer reads it to the end to create a genuinely complete copy.
    let read_all = || async {
        let mut native = request.clone();
        native["native"] = json!(true);
        let (direct, _) = open_session(&client, native).await;
        let id = direct["id"].as_str().unwrap();
        let mut response = client
            .http
            .get(client.media_url(id, "stream"))
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap();
        let mut received = 0;
        while let Some(chunk) = response.chunk().await.unwrap() {
            received += chunk.len() as u64;
        }
        assert_eq!(received, size);
        client
            .json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None)
            .await;
    };

    let (first, _) = open_session(&client, request.clone()).await;
    let id = first["id"].as_str().unwrap().to_string();
    let opening = segment(&id, "hls/0.m4s").await;
    let middle = segment(&id, "hls/90.m4s").await;
    read_all().await;
    wait_until("the download", async || {
        let (_, status) = client.json(reqwest::Method::GET, &format!("/v1/sessions/{id}"), None).await;
        status["torrent"]["finished"].as_bool() == Some(true)
    })
    .await;
    client.json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None).await;

    let copy = core_root.join("downloads").join("Movie.2026.mkv");
    let taken = || std::fs::metadata(&copy).map_or(0, |meta| meta.blocks() * 512);
    wait_until("the trim", async || taken() < 30 * MIB).await;
    assert!(taken() > 12 * MIB, "kept only {}", taken());
    assert_eq!(std::fs::metadata(&copy).unwrap().len(), size);

    // Nobody to download from: this can only come from disk.
    seeder.pause(&seeder.get(0.into()).unwrap()).await.unwrap();
    let offline = json!({ "magnet": torrent.magnet, "hevc": false, "mediaKey": "movie:1" });
    let (again, reopened) = open_session(&client, offline).await;
    assert!(reopened < Duration::from_secs(5), "reopening took {reopened:?}");
    let id = again["id"].as_str().unwrap().to_string();
    let from_disk = tokio::time::timeout(Duration::from_secs(10), segment(&id, "hls/0.m4s")).await;
    assert!(from_disk.expect("the opening is on disk") == opening, "the opening changed");
    assert_ne!(again["torrent"]["finished"].as_bool(), Some(true));
    client.json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None).await;

    seeder.unpause(&seeder.get(0.into()).unwrap()).await.unwrap();
    let (online, _) = open_session(&client, request.clone()).await;
    let id = online["id"].as_str().unwrap().to_string();
    let refetched = tokio::time::timeout(Duration::from_secs(30), segment(&id, "hls/90.m4s")).await;
    assert!(refetched.expect("the middle comes back") == middle, "the middle changed");

    // This time even the opening and index won't fit. Trimming detaches
    // the torrent from rqbit before eviction removes the same cache entry.
    read_all().await;
    wait_until("the second download", async || {
        let (_, status) = client.json(reqwest::Method::GET, &format!("/v1/sessions/{id}"), None).await;
        status["torrent"]["finished"].as_bool() == Some(true)
    })
    .await;
    std::fs::write(core_root.join("downloads/other.bin"), vec![1; (22 * MIB) as usize]).unwrap();
    client.json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None).await;
    wait_until("full eviction after trimming", async || {
        let (_, cache) = client.json(reqwest::Method::GET, "/v1/cache", None).await;
        !copy.exists() && cache["itemCount"] == 0
    })
    .await;
    let _ = std::fs::remove_dir_all(&root);
}

async fn wait_until(what: &str, mut done: impl AsyncFnMut() -> bool) {
    let started = Instant::now();
    while !done().await {
        assert!(started.elapsed() < Duration::from_secs(60), "{what} never happened");
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// A title visit starts a prefetch and immediately asks for a clip.
/// Only the prefetch knows the seed. A second independent lookup from
/// the preview would fail before the first one returned any metadata.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preview_joins_the_title_page_metadata_lookup() {
    let Some(fixture) = fixture_mp4(31) else {
        eprintln!("skipping: needs ffmpeg on PATH");
        return;
    };
    let root = std::env::temp_dir().join(format!("cubo-preview-race-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    std::fs::create_dir_all(&seed_root).unwrap();
    let movie = seed_root.join("Movie.mp4");
    std::fs::copy(fixture, &movie).unwrap();
    let seeder = loopback_seeder(&seed_root).await;
    let torrent = seed(&seeder, &movie, "Movie.mp4", 10_000).await;
    let core = spawn_test_core(&root.join("core"), 1024 * 1024 * 1024).await;
    let client = Client::new(&core);
    let warm = json!({ "magnet": torrent.magnet, "peers": [seeder.listen_addr().unwrap()] });
    let (status, _) = client
        .json(reqwest::Method::POST, "/v1/prefetch", Some(warm))
        .await;
    assert_eq!(status, 202);
    let preview = json!({ "magnet": torrent.magnet, "skipIndex": true, "native": true });
    let (ready, _) = open_session(&client, preview).await;
    assert_eq!(ready["fileName"], "Movie.mp4");
    let id = ready["id"].as_str().unwrap();
    client
        .json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None)
        .await;
    let _ = std::fs::remove_dir_all(&root);
}

/// A prefetch warms the probe and metadata, then parks the torrent.
/// The following session goes straight to ready.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prefetched_source_starts_without_probing() {
    if ffmpeg().is_none() {
        eprintln!("skipping: needs ffmpeg on PATH");
        return;
    }
    let root = std::env::temp_dir().join(format!("cubo-prefetch-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    std::fs::create_dir_all(&seed_root).unwrap();
    let movie = seed_root.join("Movie.2026.mp4");
    std::fs::copy(fixture_mp4(31).expect("fixture"), &movie).unwrap();
    let seeder = loopback_seeder(&seed_root).await;
    let torrent = seed(&seeder, &movie, "Movie.2026.mp4", 100_000).await;
    let peer = seeder.listen_addr().unwrap();

    let core = spawn_test_core(&root.join("core"), 4 * 1024 * 1024 * 1024).await;
    let client = Client::new(&core);
    let request = json!({ "magnet": torrent.magnet, "peers": [peer], "hevc": false });
    let (status, _) = client
        .json(reqwest::Method::POST, "/v1/prefetch", Some(request.clone()))
        .await;
    assert_eq!(status, 202);
    // Prefetch is fire-and-forget; give it time to warm up.
    tokio::time::sleep(Duration::from_secs(5)).await;

    let (ready, _) = open_session(&client, request).await;
    let timeline = &ready["timeline"];
    let probe_ms = timeline["probedMs"].as_u64().unwrap() - timeline["initializedMs"].as_u64().unwrap();
    assert!(probe_ms < 50, "session re-probed a prefetched source: {timeline}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Prefetching the next episode of a season pack that is playing must not
/// leave the running torrent downloading that whole file: on a nearly full
/// disk a 6 GB 4K episode filled it while the current one played.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prefetch_into_a_playing_pack_does_not_download_the_next_episode() {
    if ffmpeg().is_none() {
        eprintln!("skipping: needs ffmpeg on PATH");
        return;
    }
    let root = std::env::temp_dir().join(format!("cubo-pack-prefetch-{}", uuid::Uuid::new_v4()));
    let pack = root.join("seed").join("Show.S01.1080p");
    std::fs::create_dir_all(&pack).unwrap();
    let ep1 = pack.join("Show.S01E01.mkv");
    std::fs::copy(fixture_mkv(FixtureSpec::default()).expect("fixture"), &ep1).unwrap();
    let ep2 = pack.join("Show.S01E02.mkv");
    std::fs::copy(
        fixture_mkv(FixtureSpec { keyframe_every: 5.3, ..FixtureSpec::default() }).expect("fixture"),
        &ep2,
    )
    .unwrap();
    let seeder = loopback_seeder(&root.join("seed")).await;
    let torrent = seed(&seeder, &pack, "Show.S01.1080p", 100_000).await;
    let peer = seeder.listen_addr().unwrap();

    let core = spawn_test_core(&root.join("core"), 4 * 1024 * 1024 * 1024).await;
    let client = Client::new(&core);
    let (ready, _) = open_session(
        &client,
        json!({ "magnet": torrent.magnet, "peers": [peer], "hevc": false, "mediaKey": "tv:1:1:1" }),
    )
    .await;
    let id = ready["id"].as_str().unwrap().to_string();
    let (status, _) = client
        .json(
            reqwest::Method::POST,
            "/v1/prefetch",
            Some(json!({ "magnet": torrent.magnet, "peers": [peer], "hevc": false, "mediaKey": "tv:1:1:2" })),
        )
        .await;
    assert_eq!(status, 202);

    // The prefetch selects E02 to probe it, then must hand the selection
    // back to E01 (rqbit counts whole pieces, so a little of E02 remains).
    let ep1_bytes = std::fs::metadata(&ep1).unwrap().len();
    let ep2_bytes = std::fs::metadata(&ep2).unwrap().len();
    let mut selected = 0;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        let (_, session) = client
            .json(reqwest::Method::GET, &format!("/v1/sessions/{id}"), None)
            .await;
        selected = session["torrent"]["totalBytes"].as_u64().unwrap_or(0);
    }
    assert!(
        selected < ep1_bytes + ep2_bytes / 2,
        "the next episode stayed selected in the playing pack: {selected} bytes selected, E01 is {ep1_bytes}"
    );
    let _ = std::fs::remove_dir_all(&root);
}

/// Some releases stop the picture before the container's duration while the
/// audio runs on. The playlist must end with the picture: a playlist longer
/// than it lists time no segment can fill, and a seek there loads forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn playlist_ends_where_the_picture_ends() {
    let Some(ffmpeg) = ffmpeg() else {
        eprintln!("skipping: needs ffmpeg on PATH");
        return;
    };
    let root = std::env::temp_dir().join(format!("cubo-short-video-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    std::fs::create_dir_all(&seed_root).unwrap();
    let movie = seed_root.join("Movie.2026.mkv");
    let status = std::process::Command::new(ffmpeg)
        .args(["-v", "error", "-y"])
        .args(["-f", "lavfi", "-i", "testsrc2=size=320x180:rate=24:duration=20"])
        .args(["-f", "lavfi", "-i", "sine=frequency=330:sample_rate=48000:duration=60"])
        .args(["-map", "0:v", "-map", "1:a", "-c:v", "libx264", "-preset", "ultrafast", "-g", "48"])
        .args(["-c:a", "ac3"])
        .arg(&movie)
        .status()
        .unwrap();
    assert!(status.success());

    let seeder = loopback_seeder(&seed_root).await;
    let torrent = seed(&seeder, &movie, "Movie.2026.mkv", 100_000).await;
    let peer = seeder.listen_addr().unwrap();
    let core = spawn_test_core(&root.join("core"), 4 * 1024 * 1024 * 1024).await;
    let client = Client::new(&core);
    let (ready, _) = open_session(
        &client,
        json!({ "magnet": torrent.magnet, "peers": [peer], "hevc": false, "resumeSeconds": 55.0 }),
    )
    .await;
    let duration = ready["durationSeconds"].as_f64().unwrap();
    assert!((duration - 20.0).abs() < 0.5, "playlist should end with the picture: {ready}");

    // The final listed segment really holds picture up to that end.
    let id = ready["id"].as_str().unwrap();
    let playlist = client
        .http
        .get(client.media_url(id, "hls/media.m3u8"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let last = playlist
        .lines()
        .filter(|line| line.contains(".m4s"))
        .last()
        .unwrap()
        .split('?')
        .next()
        .unwrap()
        .to_string();
    let fetch = |file: String| {
        let url = client.media_url(id, &format!("hls/{file}"));
        let http = client.http.clone();
        async move { http.get(url).send().await.unwrap().bytes().await.unwrap() }
    };
    let init = fetch("init.mp4".into()).await;
    let segment = fetch(last).await;
    let times = fragment_times(&init, &segment, OUTPUT_TS_OFFSET);
    let end = times.iter().map(|(_, end)| *end).fold(0.0f64, f64::max);
    assert!((end - duration).abs() < 0.5, "last segment ends at {end}, playlist at {duration}");
    let _ = std::fs::remove_dir_all(&root);
}

/// Readers waiting for pieces must not stop pieces from arriving. rqbit
/// used to hold one of its 8 disk-work permits for a stream's whole life,
/// and writing a received chunk needs one too: with 8 readers waiting (a
/// source race probing three files, plus prefetch and previews) nothing
/// could be written, so nobody's piece ever completed until a probe hit
/// its 15 s timeout and let go.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn many_waiting_readers_do_not_starve_the_download() {
    let Some(movie_fixture) = fixture_mp4(120) else {
        eprintln!("skipping: needs ffmpeg on PATH");
        return;
    };
    const READERS: u64 = 12;
    let root = std::env::temp_dir().join(format!("cubo-readers-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    std::fs::create_dir_all(&seed_root).unwrap();
    let movie = seed_root.join("Movie.2026.mp4");
    // Padding after the movie: enough missing pieces that every reader
    // waits on its own while the seeder is still sending.
    let mut content = std::fs::read(movie_fixture).unwrap();
    let padding: Vec<u8> = (0..24 * 1024 * 1024u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    content.extend_from_slice(&(padding.len() as u32 + 8).to_be_bytes());
    content.extend_from_slice(b"free");
    content.extend_from_slice(&padding);
    std::fs::write(&movie, &content).unwrap();
    let seeder = loopback_seeder(&seed_root).await;
    let torrent = seed(&seeder, &movie, "Movie.2026.mp4", 4096).await;
    let peer = seeder.listen_addr().unwrap();
    let core = spawn_test_core(&root.join("core"), 4 * 1024 * 1024 * 1024).await;
    let client = Client::new(&core);
    let (ready, _) = open_session(
        &client,
        json!({ "magnet": torrent.magnet, "peers": [peer], "hevc": false, "native": true }),
    )
    .await;
    let url = client.media_url(ready["id"].as_str().unwrap(), "stream");

    let started = Instant::now();
    let length = content.len() as u64;
    let readers = (0..READERS).map(|reader| {
        let http = client.http.clone();
        let url = url.clone();
        let start = length - (reader + 1) * 1024 * 1024;
        async move {
            let response = http
                .get(url)
                .header("range", format!("bytes={start}-{}", start + 65_535))
                .send()
                .await
                .expect("stream request");
            assert_eq!(response.status().as_u16(), 206);
            (start, response.bytes().await.expect("stream body"))
        }
    });
    let done = tokio::time::timeout(Duration::from_secs(20), futures_util::future::join_all(readers))
        .await
        .expect("waiting readers starved the download");
    for (start, bytes) in done {
        assert_eq!(&bytes[..], &content[start as usize..start as usize + 65_536]);
    }
    eprintln!("{READERS} waiting readers served in {:?}", started.elapsed());
    let _ = std::fs::remove_dir_all(&root);
}

/// Cross the source window, seek into the retired part, and compare actual
/// HTTP bytes against the seeder. Also verify the piece record a restarted
/// Core will trust. This test uses about 500 MiB of temporary disk.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local large-file storage and byte-integrity test"]
async fn rolling_playback_window() {
    use std::io::{Read, Seek as _, SeekFrom, Write};

    const MIB: u64 = 1024 * 1024;
    const LENGTH: u64 = 272 * MIB;
    let Some(fixture) = fixture_mp4(30) else {
        eprintln!("skipping: needs ffmpeg on PATH");
        return;
    };
    let root = std::env::temp_dir().join(format!("cubo-window-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    std::fs::create_dir_all(&seed_root).unwrap();
    let name = "Window.2026.mp4";
    let movie = seed_root.join(name);
    // A valid trailing 'free' box. Every piece is different, so a reader
    // accidentally served from a recycled slot will fail the comparison.
    let original = std::fs::copy(fixture, &movie).unwrap();
    {
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&movie)
            .unwrap();
        file.write_all(&((LENGTH - original) as u32).to_be_bytes())
            .unwrap();
        file.write_all(b"free").unwrap();
        let mut piece = vec![0u8; PIECE_BYTES as usize];
        let mut at = original + 8;
        while at < LENGTH {
            for (i, word) in piece.as_chunks_mut::<8>().0.iter_mut().enumerate() {
                word.copy_from_slice(&(at + i as u64 * 8).to_le_bytes());
            }
            let count = (LENGTH - at).min(PIECE_BYTES as u64);
            file.write_all(&piece[..count as usize]).unwrap();
            at += count;
        }
    }

    let seeder = loopback_seeder(&seed_root).await;
    let torrent = seed(&seeder, &movie, name, 96 * 1024).await;
    let peer = seeder.listen_addr().unwrap();
    let core_root = root.join("core");
    let core = spawn_test_core(&core_root, 1024 * MIB).await;
    let client = Client::new(&core);
    let used = async || {
        let (status, cache) = client.json(reqwest::Method::GET, "/v1/cache", None).await;
        assert_eq!(status, 200);
        cache["usedBytes"].as_u64().unwrap()
    };
    let request = json!({ "magnet": torrent.magnet, "peers": [peer], "hevc": false });
    assert_eq!(
        client
            .json(reqwest::Method::POST, "/v1/prefetch", Some(request.clone()))
            .await
            .0,
        202
    );
    wait_until("opening was prefetched", async || used().await >= 8 * MIB).await;
    // Stay idle beyond the old established peer timeout. A speculative
    // visit should not fetch the whole film, even on a very fast swarm.
    tokio::time::sleep(Duration::from_secs(11)).await;
    let title = used().await;
    assert!(title <= 24 * MIB, "prefetch grew to {title}");
    let (ready, _) = open_session(&client, request).await;
    let id = ready["id"].as_str().unwrap();
    let check = async |start: u64, end: u64| {
        let mut response = client
            .http
            .get(client.media_url(id, "stream"))
            .header("range", format!("bytes={start}-{}", end - 1))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 206);
        let mut source = std::io::BufReader::new(std::fs::File::open(&movie).unwrap());
        source.seek(SeekFrom::Start(start)).unwrap();
        let mut expected = Vec::new();
        let mut at = start;
        while let Some(bytes) = response.chunk().await.unwrap() {
            expected.resize(bytes.len(), 0);
            source.read_exact(&mut expected).unwrap();
            assert!(expected[..] == bytes[..], "corrupt range at {at}");
            at += bytes.len() as u64;
        }
        assert_eq!(at, end);
    };
    check(0, LENGTH).await;
    let watching = used().await;
    assert!(
        (192 * MIB..=224 * MIB).contains(&watching),
        "after the movie: {watching}"
    );
    let rewind = Instant::now();
    tokio::join!(
        check(32 * MIB + 131, 34 * MIB),
        check(56 * MIB, 58 * MIB + 29),
        check(246 * MIB, 248 * MIB)
    );
    eprintln!(
        "title: {title}, watching: {watching}, concurrent seeks: {:?}",
        rewind.elapsed()
    );
    assert!(used().await <= 224 * MIB);
    client
        .json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None)
        .await;
    wait_until("idle window was released", async || used().await < 32 * MIB).await;

    let hash = torrent.magnet.rsplit(':').next().unwrap();
    let bits = std::fs::read(core_root.join("piece-state").join(format!("{hash}.bitv"))).unwrap();
    let mut source = std::fs::File::open(&movie).unwrap();
    let mut saved = std::fs::File::open(core_root.join("downloads").join(name)).unwrap();
    let mut expected = vec![0u8; PIECE_BYTES as usize];
    let mut actual = expected.clone();
    let mut kept = 0;
    for i in 0..(LENGTH / PIECE_BYTES as u64) as usize {
        if bits[i / 8] & (128 >> (i % 8)) == 0 {
            continue;
        }
        let offset = SeekFrom::Start(i as u64 * PIECE_BYTES as u64);
        source.seek(offset).unwrap();
        saved.seek(offset).unwrap();
        source.read_exact(&mut expected).unwrap();
        saved.read_exact(&mut actual).unwrap();
        assert!(actual == expected, "piece {i} incorrectly marked durable");
        kept += PIECE_BYTES as u64;
    }
    assert!((24 * MIB..=32 * MIB).contains(&kept), "retained {kept}");
    eprintln!("released: {} bytes, verified: {kept}", used().await);
    let _ = std::fs::remove_dir_all(&root);
}

/// A pack can exhaust the budget even when each file is smaller than
/// the window. The odd sizes force pieces shared between two episodes.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local season-pack storage and byte-integrity test"]
async fn rolling_playback_window_across_a_season() {
    const MIB: usize = 1024 * 1024;
    const LEN: usize = 25 * MIB + 12345;
    const COUNT: u8 = 18;
    let Some(fixture) = fixture_mp4(31) else { return };
    let root = std::env::temp_dir().join(format!("cubo-season-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    let pack = seed_root.join("Season");
    std::fs::create_dir_all(&pack).unwrap();
    let mut data = std::fs::read(fixture).unwrap();
    data.extend_from_slice(&((LEN - data.len()) as u32).to_be_bytes());
    data.extend_from_slice(b"free");
    let start = data.len();
    data.resize(LEN, 0);
    for episode in 1..=COUNT {
        data[start..].fill(episode);
        std::fs::write(pack.join(format!("Test.S01E{episode:02}.mp4")), &data).unwrap();
    }
    let seeder = loopback_seeder(&seed_root).await;
    let torrent = seed_with_pieces(&seeder, &pack, "Season", 96 * 1024, 4 * MIB as u32).await;
    let peer = seeder.listen_addr().unwrap();
    let store = root.join("core");
    let check = async |client: &Client, episode: u8| {
        let (ready, _) = open_session(client, json!({
            "magnet": torrent.magnet, "peers": [peer], "hevc": false,
            "mediaKey": format!("tv:123:1:{episode}"),
        })).await;
        let id = ready["id"].as_str().unwrap();
        assert_eq!(ready["fileBytes"], LEN);
        let bytes = client.http.get(client.media_url(id, "stream"))
            .send().await.unwrap().error_for_status().unwrap().bytes().await.unwrap();
        assert_eq!(bytes.len(), LEN);
        assert!(bytes[..start] == data[..start]);
        assert!(bytes[start..].iter().all(|byte| *byte == episode), "wrong bytes in episode {episode}");
        let (_, cache) = client.json(reqwest::Method::GET, "/v1/cache", None).await;
        let used = cache["usedBytes"].as_u64().unwrap();
        // Allow for filesystem allocation rounding at episode boundaries.
        assert!(used <= 385 * MIB as u64, "episode {episode} took {used} bytes");
        client.json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None).await;
        used
    };
    let core = spawn_test_core(&store, 1024 * MIB as u64).await;
    let client = Client::new(&core);
    let mut peak = 0;
    for episode in 1..=COUNT {
        peak = peak.max(check(&client, episode).await);
    }
    assert!(peak >= 380 * MIB as u64, "the test never filled both windows");
    wait_until("season scratch was released", async || {
        let (_, cache) = client.json(reqwest::Method::GET, "/v1/cache", None).await;
        cache["usedBytes"].as_u64().unwrap() <= 193 * MIB as u64
    }).await;
    // Real saved bits, a new torrent handle, and a previously retired
    // episode. A stale bit would hand the player zeros or another episode.
    let restarted = spawn_test_core(&store, 1024 * MIB as u64).await;
    let after = check(&Client::new(&restarted), COUNT - 1).await;
    assert!(after <= 225 * MIB as u64);
    eprintln!("season peak {peak} bytes, after restart and replay {after} bytes");
    let _ = std::fs::remove_dir_all(root);
}

/// Exercise real Matroska packets, selection, authenticated transport and a
/// seek through a session. The first English stream is deliberately forced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn embedded_subtitles_follow_the_playing_file() {
    let Some(ffmpeg) = ffmpeg() else { return };
    let root = std::env::temp_dir().join(format!("cubo-captions-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    std::fs::create_dir_all(&seed_root).unwrap();
    let movie = seed_root.join("Movie.mkv");
    let subtitles = root.join("dialogue.srt");
    std::fs::write(&subtitles, "1\n00:00:01,500 --> 00:00:03,750\nHello, world!\n\n2\n00:00:49,250 --> 00:00:51,500\nAfter a seek.\n").unwrap();
    let status = std::process::Command::new(ffmpeg)
        .args(["-v", "error", "-i"])
        .arg(
            fixture_mkv(FixtureSpec {
                seconds: 60,
                ..FixtureSpec::default()
            })
            .unwrap(),
        )
        .arg("-i")
        .arg(&subtitles)
        .args(["-map", "0", "-map", "1", "-map", "1", "-map", "1"])
        .args([
            "-c",
            "copy",
            "-c:s:2",
            "ass",
            "-metadata:s:s",
            "language=eng",
        ])
        .args([
            "-disposition:s:0",
            "forced+default",
            "-disposition:s:1",
            "hearing_impaired",
        ])
        .args(["-disposition:s:2", "0"])
        .arg(&movie)
        .status()
        .unwrap();
    assert!(status.success());
    let seeder = loopback_seeder(&seed_root).await;
    let torrent = seed(&seeder, &movie, "Movie.mkv", 100_000).await;
    let peer = seeder.listen_addr().unwrap();
    let core = spawn_test_core(&root.join("core"), 1024 * 1024 * 1024).await;
    let client = Client::new(&core);
    let (ready, _) = open_session(
        &client,
        json!({ "magnet": torrent.magnet, "peers": [peer] }),
    )
    .await;
    let id = ready["id"].as_str().unwrap();
    let tracks = ready["embeddedSubtitles"]
        .as_array()
        .expect("embedded subtitles");
    assert_eq!(tracks.len(), 2, "{tracks:?}");
    assert_eq!(tracks[0]["language"], "en");
    assert_eq!(tracks[0]["hearingImpaired"], false);
    assert_eq!(tracks[1]["hearingImpaired"], true);
    let path = format!("/v1/sessions/{id}/subtitles");
    for track in tracks {
        let number = track["number"].as_u64().unwrap();
        for (position, expected_start, expected) in
            [(0, 1.5, "Hello, world!"), (50, 49.25, "After a seek.")]
        {
            let url = format!("{path}/{number}?positionSeconds={position}");
            wait_until("verified subtitle window", async || {
                let (status, window) = client.json(reqwest::Method::GET, &url, None).await;
                assert_eq!(status, 200, "{window}");
                let Some(cue) = window["cues"].get(0) else { return false };
                assert_eq!(cue["text"], expected);
                assert!(
                    (cue["start"].as_f64().unwrap() - expected_start).abs() < 0.05,
                    "{cue}"
                );
                assert!(
                    (cue["end"].as_f64().unwrap() - expected_start - 2.25).abs() < 0.05,
                    "{cue}"
                );
                assert_eq!(window["cues"].as_array().unwrap().len(), 1);
                true
            })
            .await;
        }
    }
    assert_eq!(
        client
            .json(
                reqwest::Method::GET,
                &format!("{path}/99?positionSeconds=0"),
                None
            )
            .await
            .0,
        404
    );
    assert_eq!(
        client
            .json(
                reqwest::Method::GET,
                &format!("{path}/1?positionSeconds=-1"),
                None
            )
            .await
            .0,
        400
    );
    client
        .json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None)
        .await;
    let _ = std::fs::remove_dir_all(root);
}
