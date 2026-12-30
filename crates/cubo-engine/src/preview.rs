use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};
use tokio::process::Command;
use tokio::sync::{broadcast, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::session::{CreateSessionRequest, Phase, PlaybackSession, SessionManager};
use crate::transcode::TranscodeManager;

pub const PREVIEW_CLIP_SECONDS: f64 = 20.0;
pub const MAX_PREVIEW_FILES: usize = 8;
pub const MAX_PREVIEW_CACHE_BYTES: u64 = 64 * 1024 * 1024;
pub const PREVIEW_BUILD_TIMEOUT: Duration = Duration::from_secs(28);

const MIN_CLIP_BYTES: u64 = 16_384;
const RACE_READY_TIMEOUT: Duration = Duration::from_secs(18);
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(22);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewSourceInput {
    pub magnet: String,
    #[serde(default)]
    pub file_index: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewRequest {
    pub cache_key: String,
    #[serde(default)]
    pub media_key: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub fraction: f64,
    /// Best-effort background warm-up (hover / idle hero): yields if another
    /// preview build or active playback is already running.
    #[serde(default)]
    pub background: bool,
    pub sources: Vec<PreviewSourceInput>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewResponse {
    pub clip_url: String,
    pub cached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
}

pub fn sanitize_key(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > 80 {
        return None;
    }
    if raw
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '-' || character == '_')
    {
        Some(raw.to_owned())
    } else {
        None
    }
}

pub fn clip_start_for(duration: f64, fraction: f64) -> f64 {
    if duration <= 0.0 {
        return 0.0;
    }
    let fraction = fraction.clamp(0.0, 1.0);
    let latest = (duration / 2.0)
        .min(duration - PREVIEW_CLIP_SECONDS - 6.0)
        .max(0.0);
    let earliest = latest.min((duration * 0.1).clamp(90.0, 300.0));
    earliest + fraction * (latest - earliest).min(120.0)
}

pub struct PreviewManager {
    dir: PathBuf,
    clearing: watch::Sender<()>,
    in_flight: Mutex<HashMap<String, broadcast::Sender<Result<PreviewResponse, String>>>>,
}

struct InFlightGuard<'a> {
    in_flight: &'a Mutex<HashMap<String, broadcast::Sender<Result<PreviewResponse, String>>>>,
    key: String,
    sender: broadcast::Sender<Result<PreviewResponse, String>>,
    active: bool,
}

impl InFlightGuard<'_> {
    fn publish(&self, result: Result<PreviewResponse, String>) {
        let mut in_flight = self.in_flight.lock().unwrap();
        in_flight.remove(&self.key);
        let _ = self.sender.send(result);
    }

    fn finish(
        mut self,
        result: Result<PreviewResponse, String>,
    ) -> Result<PreviewResponse, String> {
        self.active = false;
        self.publish(result.clone());
        result
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.publish(Err("preview build was cancelled".into()));
        }
    }
}

impl PreviewManager {
    pub fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            clearing: watch::Sender::new(()),
            in_flight: Mutex::new(HashMap::new()),
        }
    }

    pub fn clip_path(&self, key: &str) -> Option<PathBuf> {
        let clean = sanitize_key(key)?;
        Some(self.dir.join(format!("{clean}.mp4")))
    }

    pub async fn clear(&self) -> Result<(), String> {
        self.clearing.send_replace(());
        match tokio::fs::remove_dir_all(&self.dir).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("Could not clear preview clips: {error}")),
        }
    }

    pub async fn cached(&self, key: &str) -> Option<PreviewResponse> {
        let path = self.clip_path(key)?;
        let file = tokio::fs::File::open(path).await.ok()?;
        let metadata = file.metadata().await.ok()?;
        if !metadata.is_file() || metadata.len() <= MIN_CLIP_BYTES {
            return None;
        }
        // Last access drives pruning. A read-only cache hit is still usable.
        let _ = file.into_std().await.set_modified(SystemTime::now());
        Some(PreviewResponse {
            clip_url: format!("/v1/preview/clips/{key}"),
            cached: true,
            duration_seconds: Some(PREVIEW_CLIP_SECONDS),
        })
    }

    pub async fn get_or_build(
        &self,
        sessions: &Arc<SessionManager>,
        transcode: &Arc<TranscodeManager>,
        request: PreviewRequest,
    ) -> Result<PreviewResponse, String> {
        let key = sanitize_key(&request.cache_key).ok_or("invalid preview cache key")?;
        let mut clearing = self.clearing.subscribe();
        if let Some(hit) = self.cached(&key).await {
            return Ok(hit);
        }
        if request.sources.is_empty() {
            return Err("no preview sources".into());
        }

        let (sender, receiver) = {
            let mut in_flight = self.in_flight.lock().unwrap();
            if let Some(existing) = in_flight.get(&key) {
                (existing.clone(), Some(existing.subscribe()))
            } else if request.background && !in_flight.is_empty() {
                return Err("preview worker busy".into());
            } else {
                let (sender, _) = broadcast::channel(4);
                in_flight.insert(key.clone(), sender.clone());
                (sender, None)
            }
        };

        if let Some(mut receiver) = receiver {
            return receiver
                .recv()
                .await
                .unwrap_or_else(|_| Err("preview build was cancelled".into()));
        }

        let owner = InFlightGuard {
            in_flight: &self.in_flight,
            key: key.clone(),
            sender,
            active: true,
        };
        let result = tokio::select! {
            result = self.build_clip(&key, sessions, transcode, request) => result,
            _ = clearing.changed() => Err("preview cache cleared".into()),
        };
        owner.finish(result)
    }

    async fn build_clip(
        &self,
        key: &str,
        sessions: &Arc<SessionManager>,
        transcode: &Arc<TranscodeManager>,
        request: PreviewRequest,
    ) -> Result<PreviewResponse, String> {
        let ffmpeg = transcode
            .ffmpeg_path()
            .ok_or("ffmpeg is not available")?
            .to_path_buf();
        tokio::fs::create_dir_all(&self.dir)
            .await
            .map_err(|error| format!("could not create preview cache: {error}"))?;

        let deadline = Instant::now() + PREVIEW_BUILD_TIMEOUT;
        let winner = race_sources(sessions, &request, deadline).await?;
        let winner_close = SessionCloseGuard {
            sessions: sessions.clone(),
            id: winner.id.clone(),
            reason: "preview built",
            armed: true,
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let built = if remaining < Duration::from_millis(500) {
            Err("preview build timed out".into())
        } else {
            self.extract_clip(
                key,
                sessions,
                transcode,
                &winner,
                &ffmpeg,
                request.fraction,
                remaining.min(FFMPEG_TIMEOUT),
            )
            .await
        };
        sessions.close(&winner.id, "preview built").await;
        winner_close.disarm();
        built
    }

    async fn extract_clip(
        &self,
        key: &str,
        sessions: &Arc<SessionManager>,
        transcode: &Arc<TranscodeManager>,
        winner: &Arc<PlaybackSession>,
        ffmpeg: &Path,
        fraction: f64,
        timeout_budget: Duration,
    ) -> Result<PreviewResponse, String> {
        let status = sessions.status(winner);
        let duration = status.duration_seconds.unwrap_or(0.0);
        let clip_start = clip_start_for(duration, fraction);
        let stream_url = sessions
            .source_stream_url(winner)
            .ok_or("preview session has no source stream")?;

        let copy_video = match (status.torrent_id, status.file_index) {
            (Some(torrent_id), Some(file_index)) => {
                !status.video_transcode
                    && transcode
                        .cached_probe(&format!("{torrent_id}:{file_index}"))
                        .await
                        .is_some_and(|probe| {
                            probe.video_codec.as_deref() == Some("h264") && !probe.interlaced
                        })
            }
            _ => false,
        };

        // An interrupted extraction must not leave its partial output on
        // disk or delete the next build's file when its guard is dropped.
        let temp_path = self
            .dir
            .join(format!("{key}.{}.mp4.tmp", uuid::Uuid::new_v4()));
        let _cleanup = PartialClip(temp_path.clone());
        let final_path = self.dir.join(format!("{key}.mp4"));

        let mut command = Command::new(ffmpeg);
        command
            .arg("-nostdin")
            .args(["-v", "error"])
            .args([
                "-threads",
                "2",
                "-analyzeduration",
                "2M",
                "-probesize",
                "1M",
            ])
            .arg("-ss")
            .arg(format!("{clip_start:.2}"))
            .arg("-i")
            .arg(&stream_url)
            .arg("-t")
            .arg(format!("{PREVIEW_CLIP_SECONDS:.1}"))
            .args(["-map", "0:v:0", "-map"])
            .arg(
                status
                    .audio_index
                    .map_or_else(|| "0:a:0?".into(), |i| format!("0:{i}?")),
            );
        if copy_video {
            command.args(["-c:v", "copy"]);
        } else {
            command.args(["-vf", "scale='min(1280,iw)':-2,format=yuv420p"]);
            if cfg!(target_os = "macos") {
                command.args([
                    "-c:v",
                    "h264_videotoolbox",
                    "-allow_sw",
                    "1",
                    "-b:v",
                    "2200k",
                ]);
            } else {
                command.args([
                    "-c:v",
                    "libx264",
                    "-threads:v",
                    "3",
                    "-preset",
                    "ultrafast",
                    "-crf",
                    "24",
                    "-maxrate",
                    "2500k",
                    "-bufsize",
                    "5000k",
                ]);
            }
        }
        command
            .args(["-c:a", "aac", "-ac", "2", "-b:a", "128k"])
            .args(["-sn", "-dn"])
            .args(["-movflags", "+faststart", "-fs", "24M"])
            .args(["-f", "mp4"])
            .arg(&temp_path)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let output = tokio::time::timeout(timeout_budget, command.output())
            .await
            .map_err(|_| "preview extraction timed out".to_string())?
            .map_err(|error| format!("could not start ffmpeg: {error}"))?;
        if !output.status.success() {
            return Err(format!("preview extraction failed ({})", output.status));
        }
        let length = tokio::fs::metadata(&temp_path)
            .await
            .map_err(|error| format!("ffmpeg wrote no preview clip: {error}"))?
            .len();
        if length <= MIN_CLIP_BYTES || length > MAX_PREVIEW_CACHE_BYTES {
            return Err("ffmpeg wrote an invalid preview clip".into());
        }
        tokio::fs::rename(&temp_path, &final_path)
            .await
            .map_err(|error| format!("could not cache preview clip: {error}"))?;
        self.enforce_cache_limit(Some(&final_path)).await;

        Ok(PreviewResponse {
            clip_url: format!("/v1/preview/clips/{key}"),
            cached: false,
            duration_seconds: Some(PREVIEW_CLIP_SECONDS),
        })
    }

    pub async fn enforce_cache_limit(&self, keep: Option<&Path>) {
        let mut entries: Vec<(PathBuf, u64, SystemTime)> = Vec::new();
        let mut read_dir = match tokio::fs::read_dir(&self.dir).await {
            Ok(read_dir) => read_dir,
            Err(_) => return,
        };
        while let Ok(Some(entry)) = read_dir.next_entry().await {
            let path = entry.path();
            let Ok(metadata) = entry.metadata().await else {
                continue;
            };
            if !metadata.is_file() {
                continue;
            }
            let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            if path.extension().is_some_and(|ext| ext == "mp4") {
                entries.push((path, metadata.len(), modified));
            } else if path.to_string_lossy().ends_with(".mp4.tmp")
                && modified
                    .elapsed()
                    .is_ok_and(|age| age > PREVIEW_BUILD_TIMEOUT * 2)
            {
                let _ = tokio::fs::remove_file(path).await;
            }
        }

        entries.sort_by(|left, right| left.2.cmp(&right.2).then_with(|| left.0.cmp(&right.0)));
        let mut count = entries.len();
        let mut total_bytes: u64 = entries.iter().map(|(_, len, _)| *len).sum();
        for (path, len, _) in entries {
            if count <= MAX_PREVIEW_FILES && total_bytes <= MAX_PREVIEW_CACHE_BYTES {
                break;
            }
            if Some(path.as_path()) != keep && tokio::fs::remove_file(&path).await.is_ok() {
                count = count.saturating_sub(1);
                total_bytes = total_bytes.saturating_sub(len);
            }
        }
    }
}

struct PartialClip(PathBuf);

impl Drop for PartialClip {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn wait_for_ready(
    sessions: Arc<SessionManager>,
    session: Arc<PlaybackSession>,
    deadline: Instant,
) -> Result<Arc<PlaybackSession>, String> {
    loop {
        let status = sessions.status(&session);
        match status.phase {
            Phase::Ready => return Ok(session),
            Phase::Failed => {
                return Err(status
                    .error
                    .map(|failure| failure.message)
                    .unwrap_or_else(|| "preview source failed".into()))
            }
            Phase::Closed => return Err("preview source closed".into()),
            Phase::Resolving | Phase::Probing => {}
        }
        let now = Instant::now();
        if now >= deadline {
            return Err("preview source did not become ready in time".into());
        }
        tokio::time::sleep(deadline.duration_since(now).min(Duration::from_millis(100))).await;
    }
}

struct SessionCloseGuard {
    sessions: Arc<SessionManager>,
    id: String,
    reason: &'static str,
    armed: bool,
}

impl SessionCloseGuard {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for SessionCloseGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let sessions = self.sessions.clone();
        let id = self.id.clone();
        let reason = self.reason;
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                sessions.close(&id, reason).await;
            });
        }
    }
}

struct RaceCleanup {
    sessions: Arc<SessionManager>,
    created: Vec<Arc<PlaybackSession>>,
    armed: bool,
}

impl RaceCleanup {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for RaceCleanup {
    fn drop(&mut self) {
        if !self.armed || self.created.is_empty() {
            return;
        }
        let sessions = self.sessions.clone();
        let ids: Vec<String> = self
            .created
            .iter()
            .map(|session| session.id.clone())
            .collect();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                for id in ids {
                    sessions.close(&id, "preview race cancelled").await;
                }
            });
        }
    }
}

async fn race_sources(
    sessions: &Arc<SessionManager>,
    request: &PreviewRequest,
    deadline: Instant,
) -> Result<Arc<PlaybackSession>, String> {
    let ready_deadline = (Instant::now() + RACE_READY_TIMEOUT).min(deadline);
    let mut racers: JoinSet<Result<Arc<PlaybackSession>, String>> = JoinSet::new();
    let mut created = Vec::new();
    for source in request.sources.iter().take(2) {
        let session = sessions.create(CreateSessionRequest {
            magnet: source.magnet.clone(),
            media_key: request.media_key.clone(),
            title: request.title.clone(),
            file_index: source.file_index,
            resume_seconds: None,
            next_for_session: None,
            hevc: false,
            audio_language: None,
            original_language: None,
            transcode_video: false,
            native: true,
            skip_index: true,
            peers: vec![],
        });
        created.push(session.clone());
        racers.spawn(wait_for_ready(sessions.clone(), session, ready_deadline));
    }
    let cleanup = RaceCleanup {
        sessions: sessions.clone(),
        created: created.clone(),
        armed: true,
    };

    let mut failures = Vec::new();
    while let Some(joined) = racers.join_next().await {
        match joined {
            Ok(Ok(winner)) => {
                racers.abort_all();
                for candidate in &created {
                    if candidate.id != winner.id {
                        sessions.close(&candidate.id, "preview race lost").await;
                    }
                }
                cleanup.disarm();
                return Ok(winner);
            }
            Ok(Err(error)) => failures.push(error),
            Err(error) => failures.push(format!("preview racer failed: {error}")),
        }
    }

    for candidate in &created {
        sessions.close(&candidate.id, "preview race failed").await;
    }
    cleanup.disarm();
    if failures.is_empty() {
        Err("no preview sources".into())
    } else {
        Err(failures.join("; "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_key_accepts_only_safe_ascii_slugs() {
        assert_eq!(
            sanitize_key("movie-550-2026-12-08"),
            Some("movie-550-2026-12-08".into())
        );
        assert_eq!(sanitize_key("abc_DEF-123"), Some("abc_DEF-123".into()));
        assert!(sanitize_key("../etc").is_none());
        assert!(sanitize_key("a/b").is_none());
        assert!(sanitize_key("a\\b").is_none());
        assert!(sanitize_key(".hidden").is_none());
        assert!(sanitize_key("with space").is_none());
        assert!(sanitize_key("").is_none());
        assert!(sanitize_key(&"a".repeat(81)).is_none());
    }

    #[test]
    fn clip_start_stays_after_opening_and_before_midpoint() {
        assert_eq!(clip_start_for(0.0, 0.5), 0.0);
        assert_eq!(clip_start_for(-10.0, 0.5), 0.0);

        assert_eq!(clip_start_for(7200.0, 0.0), 300.0);
        assert_eq!(clip_start_for(7200.0, 0.5), 360.0);
        assert_eq!(clip_start_for(7200.0, 1.0), 420.0);

        let short = clip_start_for(100.0, 1.0);
        assert!((0.0..=58.0).contains(&short));
        assert_eq!(clip_start_for(20.0, 1.0), 0.0);
    }

    fn write_clip(dir: &Path, name: &str, bytes: u64, age_seconds: u64) {
        let path = dir.join(name);
        let file = std::fs::File::create(path).expect("create clip");
        file.set_len(bytes).expect("size clip");
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(age_seconds))
            .expect("date clip");
    }

    #[tokio::test]
    async fn cache_limit_evicts_oldest_files_over_the_count_cap() {
        let dir = std::env::temp_dir().join(format!("cubo-preview-count-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create preview dir");
        for index in 0..(MAX_PREVIEW_FILES + 2) {
            write_clip(&dir, &format!("clip-{index:02}.mp4"), 1024, index as u64);
        }
        let manager = PreviewManager::new(dir.clone());
        manager.enforce_cache_limit(None).await;
        assert!(!dir.join("clip-00.mp4").exists());
        assert!(!dir.join("clip-01.mp4").exists());
        assert!(dir.join("clip-02.mp4").exists());
        assert_eq!(
            std::fs::read_dir(&dir).expect("read preview dir").count(),
            MAX_PREVIEW_FILES
        );
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }

    #[tokio::test]
    async fn cache_limit_evicts_oldest_files_over_the_byte_cap() {
        let dir = std::env::temp_dir().join(format!("cubo-preview-bytes-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create preview dir");
        for index in 0..5 {
            write_clip(
                &dir,
                &format!("clip-{index:02}.mp4"),
                14 * 1024 * 1024,
                index as u64,
            );
        }
        let manager = PreviewManager::new(dir.clone());
        manager.enforce_cache_limit(None).await;
        assert!(!dir.join("clip-00.mp4").exists());
        assert!(dir.join("clip-01.mp4").exists());
        let remaining: u64 = std::fs::read_dir(&dir)
            .expect("read preview dir")
            .map(|entry| {
                entry
                    .expect("clip entry")
                    .metadata()
                    .expect("clip metadata")
                    .len()
            })
            .sum();
        assert!(remaining <= MAX_PREVIEW_CACHE_BYTES);
        tokio::fs::remove_dir_all(&dir).await.unwrap();
    }
}
