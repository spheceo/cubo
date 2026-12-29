//! Click-to-picture benchmark: a real Core against a swarm shaped like a real
//! one (a handful of peers, each slow, 180 ms away, 4 MiB pieces), driven the
//! way the web app drives it: home-page prefetches, a two-source race, then
//! the init segment and the first media segment.
//!
//! `just bench-source-race`; tune with `CUBO_BENCH_RUNS` (default 3),
//! `CUBO_BENCH_RTT_MS` (default 180) and `CUBO_BENCH_PEER_KBPS` (a comma
//! list, one peer each).

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::engine::spawn_test_core;
use crate::soak_tests::{env_f64, loopback_seeder, playlist_starts, seed_with_pieces, Client};
use crate::test_support::ffmpeg;

const MOVIE_SECONDS: u32 = 600;
const RESUME_AT: f64 = 480.0;

/// One remote peer: forwards to the seeder with a fixed one-way delay and a
/// bandwidth cap on what it sends us.
async fn remote_peer(seeder: SocketAddr, one_way: Duration, bytes_per_second: f64) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((inbound, _)) = listener.accept().await {
            let Ok(outbound) = TcpStream::connect(seeder).await else { continue };
            let _ = inbound.set_nodelay(true);
            let _ = outbound.set_nodelay(true);
            let (client_read, client_write) = inbound.into_split();
            let (seed_read, seed_write) = outbound.into_split();
            tokio::spawn(pipe(client_read, seed_write, one_way, f64::INFINITY));
            tokio::spawn(pipe(seed_read, client_write, one_way, bytes_per_second));
        }
    });
    addr
}

async fn pipe(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    delay: Duration,
    bytes_per_second: f64,
) {
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(Instant, Vec<u8>)>(64);
    tokio::spawn(async move {
        let mut line_free = Instant::now();
        loop {
            let mut buffer = vec![0u8; 16 * 1024];
            let Ok(read) = from.read(&mut buffer).await else { return };
            if read == 0 {
                return;
            }
            buffer.truncate(read);
            line_free = line_free.max(Instant::now()) + Duration::from_secs_f64(read as f64 / bytes_per_second);
            tokio::time::sleep_until(line_free.into()).await;
            if tx.send((line_free + delay, buffer)).await.is_err() {
                return;
            }
        }
    });
    while let Some((due, bytes)) = rx.recv().await {
        tokio::time::sleep_until(due.into()).await;
        if to.write_all(&bytes).await.is_err() {
            return;
        }
    }
}

/// A 720p MKV at a WEB-DL bitrate (about 6 Mbps) with E-AC3 audio.
fn bench_movie() -> Option<PathBuf> {
    let dir = std::env::temp_dir().join("cubo-fixtures");
    std::fs::create_dir_all(&dir).ok()?;
    let path = dir.join(format!("bench-{MOVIE_SECONDS}.mkv"));
    if path.is_file() {
        return Some(path);
    }
    let base = dir.join("bench-base.mkv");
    let run = |args: &[&str], out: &Path| {
        Command::new(ffmpeg().unwrap()).args(["-v", "error", "-y"]).args(args).arg(out).status().unwrap().success()
    };
    let encoded = run(
        &[
            "-f", "lavfi", "-i", "testsrc2=size=1280x720:rate=24,noise=alls=30:allf=t",
            "-f", "lavfi", "-i", "sine=frequency=330:sample_rate=48000",
            "-t", "60", "-c:v", "libx264", "-preset", "ultrafast", "-b:v", "6M", "-maxrate", "6M", "-bufsize", "12M",
            "-force_key_frames", "expr:gte(t,n_forced*3.7)", "-c:a", "eac3", "-ac", "6",
        ],
        &base,
    );
    if !encoded {
        return None;
    }
    let list = dir.join("bench-list.txt");
    std::fs::write(&list, format!("file '{}'\n", base.display()).repeat(MOVIE_SECONDS as usize / 60)).ok()?;
    let joined = run(&["-f", "concat", "-safe", "0", "-i", list.to_str()?, "-c", "copy"], &path);
    joined.then_some(path)
}

/// A Core on its own runtime, so stopping it really ends its peers, streams
/// and ffmpeg jobs, as quitting the process would.
struct BenchCore {
    client: Client,
    /// Deleted with the Core, so runs do not pile up on disk.
    scratch: Option<PathBuf>,
    runtime: Option<tokio::runtime::Runtime>,
}

impl BenchCore {
    async fn start(root: PathBuf, keep: bool) -> Self {
        let scratch = (!keep).then(|| root.clone());
        let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(8).enable_all().build().unwrap();
        let core = runtime.spawn(async move { spawn_test_core(&root, 40 << 30).await }).await.unwrap();
        Self { client: Client::new(&core), scratch, runtime: Some(runtime) }
    }
}

impl Drop for BenchCore {
    fn drop(&mut self) {
        self.runtime.take().unwrap().shutdown_background();
        if let Some(scratch) = &self.scratch {
            let _ = std::fs::remove_dir_all(scratch);
        }
    }
}

fn session_body(magnet: &str, peers: &[SocketAddr], resume: f64) -> Value {
    json!({ "magnet": magnet, "peers": peers, "hevc": true, "resumeSeconds": resume })
}

struct Click {
    id: String,
    ready_ms: u128,
    first_media_ms: u128,
    timeline: Value,
}

/// Opens every source at once, keeps the first that is ready (closing the
/// rest) and fetches what the player needs to show a picture.
async fn click(client: &Client, sources: &[&str], peers: &[SocketAddr], resume: f64) -> Click {
    let started = Instant::now();
    let mut ids = Vec::new();
    for magnet in sources {
        let (status, created) = client
            .json(reqwest::Method::POST, "/v1/sessions", Some(session_body(magnet, peers, resume)))
            .await;
        assert_eq!(status, 201, "{created}");
        ids.push(created["id"].as_str().unwrap().to_owned());
    }
    let (winner, ready) = 'race: loop {
        for id in &ids {
            let (_, body) = client.json(reqwest::Method::GET, &format!("/v1/sessions/{id}"), None).await;
            match body["phase"].as_str() {
                Some("ready") => break 'race (id.clone(), body),
                Some("failed") => panic!("session failed: {body}"),
                _ => {}
            }
        }
        assert!(started.elapsed() < Duration::from_secs(180), "nothing became ready");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    let ready_ms = started.elapsed().as_millis();
    for id in ids.iter().filter(|id| **id != winner) {
        client.json(reqwest::Method::DELETE, &format!("/v1/sessions/{id}"), None).await;
    }
    let get = |file: String| {
        let url = client.media_url(&winner, &file);
        let http = client.http.clone();
        async move { http.get(url).send().await.unwrap().error_for_status().unwrap().bytes().await.unwrap() }
    };
    let playlist = String::from_utf8(get("hls/media.m3u8".into()).await.to_vec()).unwrap();
    let segment = playlist_starts(&playlist).partition_point(|start| *start <= resume).saturating_sub(1);
    let (init, media) = tokio::join!(get("hls/init.mp4".into()), get(format!("hls/{segment}.m4s")));
    assert!(!init.is_empty() && !media.is_empty());
    Click { id: winner, ready_ms, first_media_ms: started.elapsed().as_millis(), timeline: ready["timeline"].clone() }
}

async fn watch(client: &Client, id: &str, from: f64, seconds: u64) {
    for second in 0..seconds {
        client
            .json(
                reqwest::Method::POST,
                &format!("/v1/sessions/{id}/heartbeat"),
                Some(json!({ "positionSeconds": from + second as f64, "playing": true })),
            )
            .await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "benchmark; run with `just bench-source-race`"]
async fn source_race_bench() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(std::env::var("RUST_LOG").unwrap_or_else(|_| "error".into()))
        .with_test_writer()
        .try_init();
    let runs = env_f64("CUBO_BENCH_RUNS", 3.0) as usize;
    let one_way = Duration::from_secs_f64(env_f64("CUBO_BENCH_RTT_MS", 180.0) / 2000.0);
    let rates: Vec<f64> = std::env::var("CUBO_BENCH_PEER_KBPS")
        .unwrap_or_else(|_| "300,400,500,600,800,1000,1200,2000".into())
        .split(',')
        .map(|rate| rate.trim().parse::<f64>().unwrap() * 1024.0)
        .collect();
    let movie = bench_movie().expect("bench fixture");
    let root = std::env::temp_dir().join(format!("cubo-bench-{}", uuid::Uuid::new_v4()));
    let seed_root = root.join("seed");
    std::fs::create_dir_all(&seed_root).unwrap();
    let seeder = loopback_seeder(&seed_root).await;
    let mut magnets = Vec::new();
    for index in 0..5 {
        let name = format!("Movie.{index}.mkv");
        std::fs::hard_link(&movie, seed_root.join(&name)).unwrap();
        magnets.push(seed_with_pieces(&seeder, &seed_root.join(&name), &name, 1_000_000, 4 * 1024 * 1024).await.magnet);
    }
    let seed_addr = seeder.listen_addr().unwrap();
    let mut peers = Vec::new();
    for rate in &rates {
        peers.push(remote_peer(seed_addr, one_way, *rate).await);
    }
    let race = [magnets[0].as_str(), magnets[1].as_str()];
    let report = |scenario: &str, run: usize, click: &Click| {
        println!(
            "BENCH {}",
            json!({
                "scenario": scenario, "run": run, "readyMs": click.ready_ms as u64,
                "firstMediaMs": click.first_media_ms as u64, "timeline": click.timeline,
            })
        );
    };

    for run in 0..runs {
        // Fresh title, nothing warmed.
        let core = BenchCore::start(root.join(format!("fresh-{run}")), false).await;
        let client = &core.client;
        let first = click(client, &race, &peers, 0.0).await;
        report("fresh", run, &first);
        drop(core);

        if std::env::var("CUBO_BENCH_ONLY").as_deref() == Ok("fresh") {
            continue;
        }

        // Fresh title clicked while the home page is still warming three others.
        let core = BenchCore::start(root.join(format!("busy-{run}")), false).await;
        let client = &core.client;
        for magnet in &magnets[2..5] {
            client.json(reqwest::Method::POST, "/v1/prefetch", Some(session_body(magnet, &peers, 0.0))).await;
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let first = click(client, &race, &peers, 0.0).await;
        report("fresh-while-home-warms", run, &first);
        drop(core);

        // Continue Watching: the home page warmed the card, then a click. The
        // part being resumed was never downloaded here.
        let core = BenchCore::start(root.join(format!("resume-{run}")), true).await;
        let client = &core.client;
        client
            .json(reqwest::Method::POST, "/v1/prefetch", Some(session_body(&magnets[0], &peers, RESUME_AT)))
            .await;
        tokio::time::sleep(Duration::from_secs(25)).await;
        let resumed = click(client, &race[..1], &peers, RESUME_AT).await;
        report("continue-watching", run, &resumed);

        // Watch a little, leave, come back a minute later.
        watch(client, &resumed.id, RESUME_AT, 20).await;
        client.json(reqwest::Method::DELETE, &format!("/v1/sessions/{}", resumed.id), None).await;
        tokio::time::sleep(Duration::from_secs(20)).await;
        let again = click(client, &race[..1], &peers, RESUME_AT + 20.0).await;
        report("back-after-leaving", run, &again);
        drop(core);

        // Core restarted since (an update, a reboot): only the disk is left.
        let core = BenchCore::start(root.join(format!("resume-{run}")), false).await;
        let client = &core.client;
        let restarted = click(client, &race[..1], &peers, RESUME_AT + 20.0).await;
        report("after-core-restart", run, &restarted);
    }
    seeder.stop().await;
    let _ = std::fs::remove_dir_all(&root);
}
