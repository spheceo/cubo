//! Startup benchmark: how long Play takes to show a first frame against a
//! swarm that behaves like a real one — several peers behind real round
//! trips, most of them slow.
//!
//! `just bench-startup` prints one line per scenario. The numbers are for
//! comparing two builds on one machine, not for judging real swarms. Tune
//! with:
//!
//! - `CUBO_BENCH_RTT_MS`     peer round trip (default 90)
//! - `CUBO_BENCH_PEERS_KBPS` per-peer upload, comma separated
//!   (default `120,250,400,900,300,2500`)
//! - `CUBO_BENCH_PIECE_MIB`  torrent piece size (default 4)
//! - `CUBO_BENCH_MBPS`       video bitrate (default 6)
//! - `CUBO_BENCH_RUNS`       repeats of every scenario (default 3)
//! - `CUBO_BENCH_ONLY`       `mkv` or `mp4` alone

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use librqbit::spawn_utils::BlockingSpawner;
use librqbit::{create_torrent, AddTorrent, AddTorrentOptions, CreateTorrentOptions, Session, SessionOptions};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::engine::{spawn_test_core, TestCore};
use crate::test_support::ffmpeg;

fn env_list(name: &str, default: &str) -> Vec<f64> {
    std::env::var(name)
        .unwrap_or_else(|_| default.into())
        .split(',')
        .filter_map(|value| value.trim().parse().ok())
        .collect()
}

fn env_number(name: &str, default: f64) -> f64 {
    env_list(name, &default.to_string()).first().copied().unwrap_or(default)
}

/// A TCP hop with a one-way delay and, towards the client, a rate limit:
/// one seeder behind several of these looks like a swarm of uneven peers.
async fn slow_hop(upstream: SocketAddr, one_way: Duration, bytes_per_second: f64) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((client, _)) = listener.accept().await {
            tokio::spawn(async move {
                // The connection handshake costs a round trip too.
                tokio::time::sleep(one_way * 2).await;
                let Ok(server) = TcpStream::connect(upstream).await else {
                    return;
                };
                let _ = client.set_nodelay(true);
                let _ = server.set_nodelay(true);
                let (client_read, client_write) = client.into_split();
                let (server_read, server_write) = server.into_split();
                tokio::select! {
                    _ = pipe(client_read, server_write, one_way, f64::INFINITY) => {}
                    _ = pipe(server_read, client_write, one_way, bytes_per_second) => {}
                }
            });
        }
    });
    address
}

async fn pipe(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    delay: Duration,
    bytes_per_second: f64,
) {
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<(Instant, Vec<u8>)>(64);
    let writer = async move {
        while let Some((due, bytes)) = receiver.recv().await {
            tokio::time::sleep_until(due.into()).await;
            if to.write_all(&bytes).await.is_err() {
                return;
            }
        }
    };
    let reader = async move {
        let mut buffer = vec![0u8; 16 * 1024];
        let mut free_at = Instant::now();
        loop {
            let Ok(read) = from.read(&mut buffer).await else { return };
            if read == 0 {
                return;
            }
            let start = free_at.max(Instant::now());
            free_at = start + Duration::from_secs_f64(read as f64 / bytes_per_second);
            tokio::time::sleep_until(free_at.into()).await;
            if sender.send((free_at + delay, buffer[..read].to_vec())).await.is_err() {
                return;
            }
        }
    };
    tokio::join!(writer, reader);
}

/// A ten-minute episode at a realistic bitrate: a short noisy clip encoded
/// once, then repeated by stream copy.
fn episode(mbps: f64, container: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("cubo-fixtures");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(format!("bench-{mbps}mbps.{container}"));
    if path.is_file() {
        return path;
    }
    let scratch = |name: &str| dir.join(format!("bench-{}-{name}", uuid::Uuid::new_v4().simple()));
    let clip = scratch("clip.mkv");
    let rate = format!("{}k", (mbps * 1000.0) as u32);
    let audio: &[&str] = if container == "mkv" { &["-c:a", "eac3", "-ac", "6", "-b:a", "384k"] } else { &["-c:a", "aac"] };
    let run = |args: &mut std::process::Command| assert!(args.status().unwrap().success());
    run(std::process::Command::new(ffmpeg().unwrap())
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=1280x720:rate=24000/1001,noise=alls=40:allf=t")
        .args(["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000", "-t", "60"])
        .args(["-c:v", "libx264", "-preset", "superfast", "-bf", "2", "-pix_fmt", "yuv420p"])
        .args(["-b:v", &rate, "-minrate", &rate, "-maxrate", &rate, "-bufsize", &rate])
        .args(["-g", "600", "-force_key_frames", "expr:gte(t,n_forced*4.2)"])
        .args(audio)
        .arg(&clip));
    let list = scratch("list.txt");
    std::fs::write(&list, format!("file '{}'\n", clip.display()).repeat(10)).unwrap();
    let joined = scratch(&format!("joined.{container}"));
    let mut join = std::process::Command::new(ffmpeg().unwrap());
    join.args(["-v", "error", "-y", "-f", "concat", "-safe", "0", "-i"])
        .arg(&list)
        .args(["-c", "copy"]);
    if container == "mp4" {
        join.args(["-movflags", "+faststart"]);
    }
    run(join.arg(&joined));
    std::fs::rename(&joined, &path).unwrap();
    let _ = std::fs::remove_file(&clip);
    let _ = std::fs::remove_file(&list);
    path
}

struct Swarm {
    _seeder: Arc<Session>,
    magnet: String,
    peers: Vec<SocketAddr>,
}

async fn swarm(root: &Path, file: &Path) -> Swarm {
    let content = root.join(file.file_name().unwrap());
    std::fs::create_dir_all(root).unwrap();
    std::fs::copy(file, &content).unwrap();
    let seeder = Session::new_with_opts(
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
    .unwrap();
    let torrent = create_torrent(
        &content,
        CreateTorrentOptions {
            piece_length: Some((env_number("CUBO_BENCH_PIECE_MIB", 4.0) * 1024.0 * 1024.0) as u32),
            ..Default::default()
        },
        &BlockingSpawner::new(2),
    )
    .await
    .unwrap();
    let magnet = format!("magnet:?xt=urn:btih:{}", torrent.info_hash().as_string());
    let handle = seeder
        .add_torrent(
            AddTorrent::from_bytes(torrent.as_bytes().unwrap()),
            Some(AddTorrentOptions {
                overwrite: true,
                output_folder: Some(root.to_string_lossy().into_owned()),
                ..Default::default()
            }),
        )
        .await
        .unwrap()
        .into_handle()
        .unwrap();
    handle.wait_until_completed().await.unwrap();
    let upstream = seeder.listen_addr().unwrap();
    let one_way = Duration::from_secs_f64(env_number("CUBO_BENCH_RTT_MS", 90.0) / 2000.0);
    let mut peers = Vec::new();
    for kbps in env_list("CUBO_BENCH_PEERS_KBPS", "120,250,400,900,300,2500") {
        peers.push(slow_hop(upstream, one_way, kbps * 1024.0).await);
    }
    Swarm { _seeder: seeder, magnet, peers }
}

struct Player {
    http: reqwest::Client,
    base: String,
    token: String,
}

#[derive(Debug)]
struct Start {
    ready: Duration,
    first_media: Duration,
    timeline: Value,
}

impl Player {
    fn new(core: &TestCore) -> Self {
        Self {
            http: reqwest::Client::new(),
            base: core.base_url.clone(),
            token: core.token.clone(),
        }
    }

    async fn json(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Value {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token);
        if let Some(body) = body {
            request = request.json(&body);
        }
        request.send().await.unwrap().json().await.unwrap_or(Value::Null)
    }

    async fn media(&self, session: &str, file: &str) -> bytes::Bytes {
        let response = self
            .http
            .get(format!("{}/v1/sessions/{session}/{file}?token={}", self.base, self.token))
            .send()
            .await
            .unwrap();
        assert!(response.status().is_success(), "{file}: {}", response.status());
        response.bytes().await.unwrap()
    }

    /// Opens a source the way the web player does — poll until ready, then
    /// playlist, init and the segment under the playhead — and stops at the
    /// point the browser could show a frame.
    async fn start(&self, magnet: &str, peers: &[SocketAddr], resume: f64) -> (String, Start) {
        let began = Instant::now();
        let created = self
            .json(
                reqwest::Method::POST,
                "/v1/sessions",
                Some(json!({ "magnet": magnet, "peers": peers, "hevc": true, "resumeSeconds": resume })),
            )
            .await;
        let id = created["id"].as_str().expect("session id").to_string();
        let status = loop {
            let status = self.json(reqwest::Method::GET, &format!("/v1/sessions/{id}"), None).await;
            match status["phase"].as_str() {
                Some("ready") => break status,
                Some("failed") => panic!("{status}"),
                _ => {}
            }
            assert!(began.elapsed() < Duration::from_secs(180), "{status}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let ready = began.elapsed();
        if status["mode"] == "hls" {
            let playlist = self.media(&id, "hls/media.m3u8").await;
            let playlist = String::from_utf8_lossy(&playlist).into_owned();
            self.media(&id, "hls/init.mp4").await;
            let mut at = 0.0;
            let mut index = 0;
            for line in playlist.lines().filter_map(|line| line.strip_prefix("#EXTINF:")) {
                at += line.trim_end_matches(',').parse::<f64>().unwrap();
                if at > resume {
                    break;
                }
                index += 1;
            }
            self.media(&id, &format!("hls/{index}.m4s")).await;
        } else {
            let size = status["torrent"]["totalBytes"].as_u64().unwrap();
            let duration = status["durationSeconds"].as_f64().unwrap();
            for start in [0, (size as f64 * resume / duration) as u64] {
                let response = self
                    .http
                    .get(format!("{}/v1/sessions/{id}/stream?token={}", self.base, self.token))
                    .header("range", format!("bytes={start}-{}", start + 512 * 1024 - 1))
                    .send()
                    .await
                    .unwrap();
                response.bytes().await.unwrap();
            }
        }
        let first_media = began.elapsed();
        let status = self.json(reqwest::Method::GET, &format!("/v1/sessions/{id}"), None).await;
        (id, Start { ready, first_media, timeline: status["timeline"].clone() })
    }

    async fn close(&self, id: &str) {
        self.json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None).await;
    }
}

fn report(scenario: &str, mut starts: Vec<Start>) {
    starts.sort_by_key(|start| start.first_media);
    let middle = &starts[starts.len() / 2];
    let all: Vec<String> = starts.iter().map(|start| format!("{:.2}", start.first_media.as_secs_f64())).collect();
    println!(
        "BENCH {scenario:<28} first frame {:>6.2}s  ready {:>6.2}s  runs [{}]  {}",
        middle.first_media.as_secs_f64(),
        middle.ready.as_secs_f64(),
        all.join(", "),
        middle.timeline
    );
}

/// Cold start, the same title reopened, reopened after a Core restart, and a
/// cold start part-way through on a Core that never saw it.
async fn one_viewer(swarm: &Swarm, data: PathBuf) -> [Start; 4] {
    let from = env_number("CUBO_BENCH_START", 0.0);
    let budget = 20 * 1024 * 1024 * 1024;
    let core = spawn_test_core(&data, budget).await;
    let player = Player::new(&core);
    let (id, cold) = player.start(&swarm.magnet, &swarm.peers, from).await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    player.close(&id).await;
    let (id, again) = player.start(&swarm.magnet, &swarm.peers, from).await;
    player.close(&id).await;
    let core = spawn_test_core(&data, budget).await;
    let player = Player::new(&core);
    let (id, restarted) = player.start(&swarm.magnet, &swarm.peers, from).await;
    player.close(&id).await;
    let core = spawn_test_core(&data.join("other"), budget).await;
    let player = Player::new(&core);
    let (id, resumed) = player.start(&swarm.magnet, &swarm.peers, 300.0).await;
    player.close(&id).await;
    [cold, again, restarted, resumed]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark; run with `just bench-startup`"]
async fn startup_bench() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "error".into()))
        .with_test_writer()
        .try_init();
    let mbps = env_number("CUBO_BENCH_MBPS", 6.0);
    let runs = env_number("CUBO_BENCH_RUNS", 3.0) as usize;
    let root = std::env::temp_dir().join(format!("cubo-bench-{}", uuid::Uuid::new_v4().simple()));
    let only = std::env::var("CUBO_BENCH_ONLY").ok();
    // Every run has its own Core and its own connections (the rate limit is
    // per connection), so runs and containers can go side by side.
    let containers = ["mkv", "mp4"].into_iter().filter(|name| only.as_deref().is_none_or(|only| only == *name));
    futures_util::future::join_all(containers.map(|container| {
        let root = root.clone();
        async move {
            let swarm = swarm(&root.join(format!("seed-{container}")), &episode(mbps, container)).await;
            let starts = futures_util::future::join_all((0..runs).map(|run| {
                one_viewer(&swarm, root.join(format!("core-{container}-{run}")))
            }))
            .await;
            let mut scenarios: [Vec<Start>; 4] = Default::default();
            for run in starts {
                for (scenario, start) in scenarios.iter_mut().zip(run) {
                    scenario.push(start);
                }
            }
            let names = ["cold", "opened again", "after restart", "cold, resume 5:00"];
            for (name, starts) in names.into_iter().zip(scenarios) {
                report(&format!("{container} {name}"), starts);
            }
        }
    }))
    .await;
    let _ = std::fs::remove_dir_all(&root);
}
