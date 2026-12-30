//! Playback sessions: one object per viewing that owns the source torrent,
//! the chosen file, how it plays (direct or remuxed HLS), and the viewer's
//! position.
//!
//! Every playback decision in Core reads from here instead of inferring
//! "what is the viewer doing" from request timing. Open sessions protect
//! their source from eviction. Readers share a rolling window of verified
//! pieces and refetch any missing data when the viewer seeks.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use librqbit::api::TorrentIdOrHash;
use librqbit::storage::filesystem::FilesystemStorageFactory;
use librqbit::storage::StorageFactoryExt;
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, ManagedTorrent};
use librqbit_core::hash_id::Id20;
use librqbit_core::magnet::Magnet;
use serde::{Deserialize, Serialize};
use tokio::sync::RwLock;

use crate::mkv_index::{self, ByteSource, MkvIndex};
use crate::mkv_index::subtitles::{CaptionIndex, TextTrack, Window as CaptionWindow};
use crate::mp4_index::{self, ByteMap};
use crate::remuxer::{RemuxInput, RemuxStatus, Remuxer, VideoTranscode};
use crate::segment_plan::{GRID_SECONDS, SegmentPlan};
use crate::source_memory::{SourceMemory, MAX_PEERS};
use crate::store::{CacheEntry, CoreStore};
use crate::transcode::{AudioTrack, MediaProbe, TranscodeManager};
use crate::trim::{Need, Trim};

type ManagedTorrentHandle = Arc<ManagedTorrent>;

/// Magnet metadata can take a while on a cold swarm; past this the source
/// is treated as dead. Clients race backup sources long before this, so it
/// only bounds how long a hopeless source holds a slot.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(45);
/// Probe results and keyframe indexes kept per source file. A prefetch
/// fills them so the real session skips straight to ready.
const MEDIA_CACHE_ENTRIES: usize = 64;
/// Paused torrents retain file descriptors for every file in their pack.
const MAX_IDLE_TORRENTS: usize = 6;
/// Shared by every reader of a torrent, including episodes in a pack.
const PLAYBACK_WINDOW: u64 = 192 * 1024 * 1024;
/// Leave at least 32 MiB and two pieces for alignment, rewinds and
/// in-flight writes. The converter still keeps its own smaller lead.
const RESERVE_BYTES: u64 = PLAYBACK_WINDOW - 32 * 1024 * 1024;
const RESERVE_SECONDS: f64 = 270.0;
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(60);
/// A session nobody has heard from in this long is closed. The client
/// heartbeats every few seconds even while paused, so this only fires
/// after the tab is gone.
const IDLE_TIMEOUT: Duration = Duration::from_secs(300);
/// Give a stalled viewer this long to recover. Time spent watching
/// previously converted video does not count as a stall.
const STALL_FAILURE: Duration = Duration::from_secs(120);
/// How long a closed session's torrent keeps its peers before pausing, in
/// case the client opens a replacement session on the same source.
const PAUSE_GRACE: Duration = Duration::from_secs(15);
/// The next episode of a playing session gets its opening pulled
/// onto disk, not just its header: the player skips the recap on entry
/// (often 60–110 s in), and that seek used to land on pieces nobody had
/// fetched, stalling the episode seconds after auto-next.
const PREFETCH_OPENING_SECONDS: f64 = 180.0;
/// Leave at least half of a pack's rolling window for the current episode.
const PREFETCH_OPENING_MAX_BYTES: u64 = PLAYBACK_WINDOW / 2;
const NEXT_EPISODE_GRACE: Duration = Duration::from_secs(5 * 60);
const PREFETCH_OPENING_TIMEOUT: Duration = Duration::from_secs(90);
const PREFETCH_PREVIEW_WARM_BYTES: u64 = 8 * 1024 * 1024;
/// How much of the movie playback needs to get going, and at most.
const OPENING_SECONDS: f64 = 6.0;
const OPENING_MAX_BYTES: u64 = 24 * 1024 * 1024;
/// Preserve enough already verified footage for peers to reconnect after
/// reopening a title. Never use this larger budget for network warm-ups.
const RESUME_SECONDS: f64 = 30.0;
const RESUME_MAX_BYTES: u64 = 64 * 1024 * 1024;
const PREFETCH_PAUSE_GRACE: Duration = Duration::from_secs(20);
/// End of an MKV fetched along with its header: room for the keyframe index
/// of a long film.
const MKV_TAIL_BYTES: u64 = 256 * 1024;
/// Raced against the swarm, so it can take its time.
const CACHED_TORRENT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often a playing session's peers are written down.
const REMEMBER_PEERS_EVERY: Duration = Duration::from_secs(120);
const MAX_CACHED_TORRENT_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSessionRequest {
    pub magnet: String,
    #[serde(default)]
    pub media_key: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub file_index: Option<usize>,
    #[serde(default)]
    pub resume_seconds: Option<f64>,
    /// On prefetch only, the still-playing episode this one follows.
    #[serde(default)]
    pub next_for_session: Option<String>,
    /// Whether the browser can decode HEVC through MSE.
    #[serde(default)]
    pub hevc: bool,
    /// The viewer's audio language (ISO 639-1): the title's original
    /// language, or "en" for an English dub. Absent keeps the probe's pick.
    #[serde(default)]
    pub audio_language: Option<String>,
    /// Prefer the original dialogue over a third language if a dub is absent.
    #[serde(default)]
    pub original_language: Option<String>,
    /// Re-encode the video instead of copying it. The client asks for this
    /// after the browser failed to decode the source's own bitstream (some
    /// releases carry frames Apple's hardware decoder rejects mid-stream).
    #[serde(default)]
    pub transcode_video: bool,
    /// The client is Cubo Player, which demuxes and decodes every format
    /// itself: always serve the file as it is (`Direct`), never remux or
    /// re-encode it.
    #[serde(default)]
    pub native: bool,
    /// Skip MKV Cues indexing (used by preview clip extraction, which never
    /// builds a full-movie HLS segment plan and should not wait on tail cues).
    #[serde(default)]
    pub skip_index: bool,
    /// Extra peers to connect to immediately (tests, local seeds).
    #[serde(default)]
    pub peers: Vec<SocketAddr>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Resolving,
    Probing,
    Ready,
    Failed,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Direct,
    Hls,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Failure {
    /// `metadata_timeout`, `no_file`, `unsupported`, `probe_failed`,
    /// `stalled`, `disk_full`, `internal`.
    pub code: &'static str,
    pub message: String,
}

impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

#[derive(Clone)]
struct Source {
    torrent_id: usize,
    info_hash: String,
    handle: ManagedTorrentHandle,
    file_index: usize,
    file_name: String,
    file_len: u64,
}

impl Source {
    fn piece_bytes(&self) -> Option<u32> {
        self.handle.with_metadata(|m| m.lengths().default_piece_length()).ok()
    }

    fn file_complete(&self) -> bool {
        self.handle
            .stats()
            .file_progress
            .get(self.file_index)
            .is_some_and(|have| *have >= self.file_len)
    }
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Timeline {
    pub resolved_ms: Option<u64>,
    pub initialized_ms: Option<u64>,
    pub probed_ms: Option<u64>,
    pub ready_ms: Option<u64>,
    pub first_media_ms: Option<u64>,
    /// When the swarm first gave us a connected peer / the first new bytes
    /// (none when the file needed nothing from the network).
    pub first_peer_ms: Option<u64>,
    pub first_bytes_ms: Option<u64>,
    /// ffprobe and the MKV index read, each on its own (they run side by
    /// side), or `media_cached` when a prefetch already had both.
    pub probe_ms: Option<u64>,
    pub index_ms: Option<u64>,
    pub media_cached: Option<bool>,
    /// Swarm state when the session became ready.
    pub peers_at_ready: Option<u32>,
    pub downloaded_bytes_at_ready: Option<u64>,
}

/// How the probe step went, for the startup timeline.
#[derive(Debug, Clone, Copy, Default)]
struct MediaTimings {
    probe_ms: u64,
    index_ms: Option<u64>,
    cached: bool,
}

struct Inner {
    phase: Phase,
    failure: Option<Failure>,
    source: Option<Source>,
    mode: Option<Mode>,
    duration: Option<f64>,
    remuxer: Option<Arc<Remuxer>>,
    captions: Option<Arc<CaptionIndex>>,
    audio_tracks: Vec<AudioTrack>,
    audio_index: Option<u32>,
    video_fps: Option<f64>,
    video_transcode: bool,
    timeline: Timeline,
    last_seen: Instant,
    /// None before the first media response. Heartbeats keep a session
    /// alive even while the picture is stopped, so last_seen cannot tell.
    last_progress: Option<Instant>,
    position: f64,
    playing: bool,
    next_torrent: Option<(usize, Instant)>,
}

pub struct PlaybackSession {
    pub id: String,
    media_key: Option<String>,
    title: Option<String>,
    resume_seconds: f64,
    created: Instant,
    /// The torrent and file the request names, known before resolving: a
    /// session still resolving already wants that torrent, so neither a
    /// closing session's delayed pause nor maintenance may stop it.
    requested_hash: Option<Id20>,
    requested_file: Option<usize>,
    inner: Mutex<Inner>,
    startup: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TorrentProgress {
    pub progress_bytes: u64,
    pub total_bytes: u64,
    /// The unit that must finish downloading before new media is readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub piece_bytes: Option<u32>,
    pub download_mbps: f64,
    pub peers: u32,
    pub finished: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionStatus {
    pub id: String,
    pub phase: Phase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<Mode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub torrent_id: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub info_hash: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    /// The selected file only. The torrent can cover several seasons.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub torrent: Option<TorrentProgress>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remux: Option<RemuxStatus>,
    /// The file's audio tracks and the one playing, once ready.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub audio_tracks: Vec<AudioTrack>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub embedded_subtitles: Vec<TextTrack>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_index: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_fps: Option<f64>,
    /// The video is re-encoded rather than copied (interlaced source, or
    /// the client asked after a decode failure).
    pub video_transcode: bool,
    pub timeline: Timeline,
}

impl PlaybackSession {
    fn elapsed_ms(&self) -> u64 {
        self.created.elapsed().as_millis() as u64
    }

    fn update<R>(&self, f: impl FnOnce(&mut Inner) -> R) -> R {
        f(&mut self.inner.lock().unwrap())
    }

    fn fail(&self, failure: Failure) {
        tracing::warn!(
            target: "session",
            session = %self.id,
            code = failure.code,
            error = %failure.message,
            "playback session failed"
        );
        self.update(|inner| {
            if matches!(inner.phase, Phase::Closed) {
                return;
            }
            inner.phase = Phase::Failed;
            inner.failure = Some(failure);
            if let Some(remuxer) = inner.remuxer.take() {
                remuxer.close();
            }
        });
    }

    pub fn touch(&self) {
        self.update(|inner| inner.last_seen = Instant::now());
    }

    pub fn is_live(&self) -> bool {
        self.update(|inner| !matches!(inner.phase, Phase::Failed | Phase::Closed))
    }

    /// A speculative probe can occupy both the header and index readers
    /// for a minute on a slow swarm. Let the current episode go first.
    pub fn can_warm_next(&self) -> bool {
        let Some((source, duration, position, remuxer)) = self.update(|inner| {
            if inner.phase != Phase::Ready || !inner.playing || inner.timeline.first_media_ms.is_none() {
                return None;
            }
            Some((inner.source.clone()?, inner.duration, inner.position, inner.remuxer.clone()))
        }) else { return false };
        let stats = source.handle.stats();
        if stats.finished {
            return true;
        }
        let rate = stats.live.map_or(0.0, |live| live.download_speed.mbps);
        let duration = duration.unwrap_or_default();
        let needed = if duration > 0.0 {
            source.file_len as f64 / duration / (1024.0 * 1024.0)
        } else {
            0.0
        };
        let lead = remuxer.map(|r| {
            let status = r.status();
            (status.ready_ahead_seconds, status.starved_seconds)
        });
        spare_bandwidth(rate, needed, duration - position, lead)
    }

    /// Every byte of the playing file is on disk, so playing it writes
    /// nothing more.
    fn file_complete(&self) -> bool {
        self.update(|inner| inner.source.as_ref().is_some_and(Source::file_complete))
    }

    pub fn info_hash(&self) -> Option<String> {
        self.update(|inner| inner.source.as_ref().map(|source| source.info_hash.clone()))
    }

    pub fn torrent_id(&self) -> Option<usize> {
        self.update(|inner| inner.source.as_ref().map(|source| source.torrent_id))
    }

    /// The torrent this session plays, or, while it is still resolving,
    /// the one its magnet names.
    fn wanted_info_hash(&self) -> Option<String> {
        self.info_hash()
            .or_else(|| self.requested_hash.map(|hash| hash.as_string()))
    }

    /// Whether this live session plays (or is about to play) the file.
    fn wants_file(&self, info_hash: &str, file_index: usize) -> bool {
        if !self.is_live() {
            return false;
        }
        self.update(|inner| match inner.source.as_ref() {
            Some(source) => source.info_hash == info_hash && source.file_index == file_index,
            None => {
                self.requested_hash.map(|hash| hash.as_string()).as_deref() == Some(info_hash)
                    && self.requested_file == Some(file_index)
            }
        })
    }

    pub fn mode(&self) -> Option<Mode> {
        self.update(|inner| inner.mode)
    }

    /// Called on a blocking worker. Keep the session mutex out of disk I/O.
    pub fn subtitle_window(&self, number: u32, position: f64) -> Option<CaptionWindow> {
        let (source, index) = self.update(|inner| {
            Some((inner.source.clone()?, inner.captions.clone()?))
        })?;
        let track = index.tracks.iter().find(|track| track.number == number)?;
        Some(
            index.window(track, position, source.file_len, |offset, buf| {
                source
                    .handle
                    .read_verified(source.file_index, offset, buf)
                    .unwrap_or(0)
            }),
        )
    }

    pub fn audio_index(&self) -> Option<u32> {
        self.update(|inner| inner.audio_index)
    }

    pub fn file_index(&self) -> Option<usize> {
        self.update(|inner| inner.source.as_ref().map(|source| source.file_index))
    }

    pub fn remuxer(&self) -> Option<Arc<Remuxer>> {
        self.update(|inner| inner.remuxer.clone())
    }

    /// The first media bytes the player actually received.
    pub fn note_media_served(&self) {
        let elapsed = self.elapsed_ms();
        let first = self.update(|inner| {
            inner.last_seen = Instant::now();
            if inner.timeline.first_media_ms.is_none() {
                inner.timeline.first_media_ms = Some(elapsed);
                inner.last_progress = Some(inner.last_seen);
                true
            } else {
                false
            }
        });
        if first {
            let timeline = self.update(|inner| inner.timeline.clone());
            tracing::info!(
                target: "session",
                session = %self.id,
                media_key = self.media_key.as_deref().unwrap_or("-"),
                resolved_ms = timeline.resolved_ms.unwrap_or(0),
                initialized_ms = timeline.initialized_ms.unwrap_or(0),
                probed_ms = timeline.probed_ms.unwrap_or(0),
                ready_ms = timeline.ready_ms.unwrap_or(0),
                first_media_ms = elapsed,
                first_peer_ms = ?timeline.first_peer_ms,
                first_bytes_ms = ?timeline.first_bytes_ms,
                probe_ms = ?timeline.probe_ms,
                index_ms = ?timeline.index_ms,
                media_cached = ?timeline.media_cached,
                peers_at_ready = ?timeline.peers_at_ready,
                downloaded_bytes_at_ready = ?timeline.downloaded_bytes_at_ready,
                "session startup timeline"
            );
        }
    }
}

/// Keep another reader from re-opening the torrent until the associated
/// files, piece record and any unclaimed siblings have all been removed.
pub(crate) struct Eviction {
    _lock: Option<std::fs::File>,
    pub needs_rqbit_delete: bool,
}

pub struct SessionManager {
    rqbit: Arc<librqbit::Session>,
    rqbit_port: u16,
    http: reqwest::Client,
    transcode: Arc<TranscodeManager>,
    store: CoreStore,
    download_dir: Arc<RwLock<PathBuf>>,
    sessions_dir: PathBuf,
    /// `<info hash>.torrent` files, so reopening a source never waits on the
    /// swarm for metadata Core already had (rqbit forgets torrents on
    /// restart, and even a managed torrent re-fetches it from peers when
    /// re-added by magnet).
    metadata_dir: PathBuf,
    /// Probes, keyframe indexes and good peers from earlier runs.
    memory: SourceMemory,
    /// When each playing source's peers were last written down.
    peers_saved: Mutex<HashMap<String, Instant>>,
    /// rqbit's saved have-pieces records (`<info hash>.bitv`), which let a
    /// torrent re-added after a restart skip hashing files already on disk.
    piece_state_dir: PathBuf,
    sessions: Mutex<HashMap<String, Arc<PlaybackSession>>>,
    /// Probe + keyframe index per `info_hash:file_index`.
    media_cache: Mutex<HashMap<String, (MediaProbe, Option<MkvIndex>)>>,
    /// The hash coordinates preview metadata with a title prefetch.
    /// A separate hash:file key shares the probe for that specific file.
    media_locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Keyframe `(seconds, byte offset)` points per `info_hash:file_index`,
    /// for mapping downloaded pieces to movie time.
    byte_maps: Mutex<HashMap<String, Arc<ByteMap>>>,
    /// Prefetches in flight, by `info_hash:file_index` (or magnet while the
    /// hash is unknown). Their torrents count as live so maintenance does not
    /// pause them mid-warm-up.
    prefetching: Mutex<HashMap<String, Option<usize>>>,
    /// Torrents a finished prefetch parked: kept paused (not downloaded in
    /// the background) until a session actually plays them.
    parked: Mutex<HashSet<usize>>,
    /// Torrents kept alive briefly after an info-page prefetch so clicking
    /// Play within seconds reuses live peers instead of reconnecting.
    warm_grace: Mutex<HashMap<usize, Instant>>,
    /// Shared locks on the saved `.torrent` of every source rqbit manages
    /// here. A released Core and a dev Core can share one data folder; the
    /// lock keeps either from trimming pieces the other believes it has.
    claims: Mutex<HashMap<String, std::fs::File>>,
    /// Whether the download folder can be trimmed, once it has been tried.
    trimmable: Mutex<Option<(PathBuf, bool)>>,
}

impl SessionManager {
    pub fn new(
        rqbit: Arc<librqbit::Session>,
        rqbit_port: u16,
        transcode: Arc<TranscodeManager>,
        store: CoreStore,
        download_dir: Arc<RwLock<PathBuf>>,
        sessions_dir: PathBuf,
    ) -> Arc<Self> {
        let _ = std::fs::remove_dir_all(&sessions_dir);
        let metadata_dir = sessions_dir.with_file_name("torrent-meta");
        let piece_state_dir = sessions_dir.with_file_name("piece-state");
        let manager = Arc::new(Self {
            rqbit,
            rqbit_port,
            http: reqwest::Client::new(),
            transcode,
            store,
            download_dir,
            sessions_dir,
            memory: SourceMemory::new(metadata_dir.clone()),
            peers_saved: Mutex::new(HashMap::new()),
            metadata_dir,
            piece_state_dir,
            sessions: Mutex::new(HashMap::new()),
            media_cache: Mutex::new(HashMap::new()),
            media_locks: Mutex::new(HashMap::new()),
            byte_maps: Mutex::new(HashMap::new()),
            prefetching: Mutex::new(HashMap::new()),
            parked: Mutex::new(HashSet::new()),
            warm_grace: Mutex::new(HashMap::new()),
            claims: Mutex::new(HashMap::new()),
            trimmable: Mutex::new(None),
        });
        manager.memory.prune();
        let sweeper = Arc::downgrade(&manager);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let Some(manager) = sweeper.upgrade() else {
                    return;
                };
                manager.sweep().await;
            }
        });
        manager
    }

    /// A manager over an offline rqbit session, for tests of other routes.
    #[cfg(test)]
    pub async fn for_tests(root: &std::path::Path, transcode: Arc<TranscodeManager>, store: CoreStore) -> Arc<Self> {
        let rqbit = librqbit::Session::new_with_opts(
            root.join("rqbit"),
            librqbit::SessionOptions {
                dht: None,
                disable_trackers: true,
                disable_local_service_discovery: true,
                persistence: None,
                listen: None,
                ..Default::default()
            },
        )
        .await
        .expect("offline rqbit session");
        Self::new(
            rqbit,
            1,
            transcode,
            store,
            Arc::new(RwLock::new(root.join("downloads"))),
            root.join("sessions"),
        )
    }

    pub fn get(&self, id: &str) -> Option<Arc<PlaybackSession>> {
        self.sessions.lock().unwrap().get(id).cloned()
    }

    /// Info hashes of every session not yet closed, failed ones included:
    /// the player recovers a failed session on the same source, so cache
    /// eviction must leave its file alone until the session is gone.
    pub fn open_info_hashes(&self) -> HashSet<String> {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter(|session| session.update(|inner| !matches!(inner.phase, Phase::Closed)))
            .filter_map(|session| session.wanted_info_hash())
            .collect()
    }

    /// Info hashes of every session still playing or starting, including
    /// sessions still resolving the torrent their magnet names. Cache
    /// maintenance never pauses these.
    pub fn live_info_hashes(&self) -> HashSet<String> {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .filter(|session| session.is_live())
            .filter_map(|session| session.wanted_info_hash())
            .collect()
    }

    /// rqbit torrent ids (as the HTTP API spells them) of live sessions and
    /// prefetches still warming up. A session still resolving a torrent
    /// rqbit already manages counts too: pausing it there drops every peer
    /// just before the session needs them.
    pub fn live_torrent_ids(&self) -> HashSet<String> {
        let (mut ids, requested): (HashSet<usize>, Vec<Id20>) = {
            let sessions = self.sessions.lock().unwrap();
            let mut ids = HashSet::new();
            let mut requested = Vec::new();
            for session in sessions.values().filter(|session| session.is_live()) {
                if let Some((next, _)) = session
                    .update(|inner| inner.next_torrent)
                    .filter(|(_, until)| *until > Instant::now())
                {
                    ids.insert(next);
                }
                match (session.torrent_id(), session.requested_hash) {
                    (Some(id), _) => {
                        ids.insert(id);
                    }
                    (None, Some(hash)) => requested.push(hash),
                    (None, None) => {}
                }
            }
            (ids, requested)
        };
        ids.extend(
            requested
                .into_iter()
                .filter_map(|hash| self.rqbit.get(TorrentIdOrHash::Hash(hash)))
                .map(|handle| handle.id()),
        );
        let mut ids: HashSet<String> = ids.into_iter().map(|id| id.to_string()).collect();
        ids.extend(
            self.prefetching
                .lock()
                .unwrap()
                .values()
                .flatten()
                .map(|id| id.to_string()),
        );
        let now = Instant::now();
        {
            let mut grace = self.warm_grace.lock().unwrap();
            grace.retain(|_, deadline| *deadline > now);
            ids.extend(grace.keys().map(|id| id.to_string()));
        }
        ids
    }

    pub fn managed_torrents(&self) -> Vec<ManagedTorrentHandle> {
        self.rqbit
            .with_torrents(|all| all.map(|(_, handle)| handle.clone()).collect())
    }

    /// The engine already owns these handles. Avoid an HTTP round trip and
    /// a redundant pause/start every five seconds for every parked torrent.
    pub async fn apply_download_window(&self, critical: bool) {
        let live = self.live_torrent_ids();
        for handle in self.managed_torrents() {
            let wanted = !critical
                && (live.contains(&handle.id().to_string())
                    || self.is_prefetching_hash(&handle.info_hash().as_string()));
            if wanted && handle.is_paused() {
                let _ = self.rqbit.unpause(&handle).await;
            } else if !wanted && !handle.is_paused() {
                let _ = self.rqbit.pause(&handle).await;
            }
        }
    }

    fn is_prefetching_hash(&self, info_hash: &str) -> bool {
        self.prefetching
            .lock()
            .unwrap()
            .keys()
            .any(|key| key.split(':').next() == Some(info_hash))
    }

    /// Whether a live session plays (or is resolving to play) this file.
    fn file_wanted(&self, info_hash: &str, file_index: usize) -> bool {
        let sessions: Vec<Arc<PlaybackSession>> =
            self.sessions.lock().unwrap().values().cloned().collect();
        sessions
            .iter()
            .any(|session| session.wants_file(info_hash, file_index))
    }

    /// Torrents a prefetch warmed and parked. Maintenance keeps them paused
    /// so a guess about what the viewer might watch never downloads a whole
    /// file in the background.
    pub fn parked_torrent_ids(&self) -> HashSet<String> {
        self.parked.lock().unwrap().iter().map(|id| id.to_string()).collect()
    }

    /// Forgets saved torrent metadata, piece records and media probes
    /// (cache clear).
    pub fn clear_metadata(&self) {
        self.media_cache.lock().unwrap().clear();
        self.byte_maps.lock().unwrap().clear();
        self.parked.lock().unwrap().clear();
        self.peers_saved.lock().unwrap().clear();
        self.warm_grace.lock().unwrap().clear();
        self.claims.lock().unwrap().clear();
        let _ = std::fs::remove_dir_all(&self.metadata_dir);
        let _ = std::fs::remove_dir_all(&self.piece_state_dir);
    }

    /// A torrent's files were deleted: its saved piece record would now
    /// claim pieces that are gone.
    pub fn forget_pieces(&self, info_hash: &str) {
        // Eviction also ends our claim on this source. Otherwise a long-lived
        // Core keeps an open file and a shared lock for every evicted title.
        self.claims.lock().unwrap().remove(info_hash);
        self.peers_saved.lock().unwrap().remove(info_hash);
        self.release_indexes(info_hash);
        let managed: HashSet<_> = self
            .managed_torrents()
            .iter()
            .map(|handle| handle.id())
            .collect();
        self.parked
            .lock()
            .unwrap()
            .retain(|id| managed.contains(id));
        let _ = std::fs::remove_file(self.piece_state_dir.join(format!("{info_hash}.bitv")));
    }

    fn release_indexes(&self, info_hash: &str) {
        let prefix = format!("{info_hash}:");
        self.media_cache
            .lock()
            .unwrap()
            .retain(|key, _| !key.starts_with(&prefix));
        self.byte_maps
            .lock()
            .unwrap()
            .retain(|key, _| !key.starts_with(&prefix));
    }

    /// Whether a session, a prefetch or a warm torrent uses this source.
    fn in_use(&self, info_hash: &str) -> bool {
        self.open_info_hashes().contains(info_hash)
            || self.is_prefetching_hash(info_hash)
            || self
                .managed(info_hash)
                .is_some_and(|handle| self.live_torrent_ids().contains(&handle.id().to_string()))
    }

    fn managed(&self, info_hash: &str) -> Option<ManagedTorrentHandle> {
        let hash = info_hash.parse::<Id20>().ok()?;
        self.rqbit.get(TorrentIdOrHash::Hash(hash))
    }

    /// Tells other Cores on this data folder that this one uses the source.
    /// Waits out a trim, which takes a moment at most.
    async fn claim(&self, info_hash: &str) {
        if !cfg!(unix) || self.claims.lock().unwrap().contains_key(info_hash) {
            return;
        }
        let path = self.metadata_path(info_hash);
        let locked = tokio::task::spawn_blocking(move || {
            let file = std::fs::File::open(path).ok()?;
            file.lock_shared().ok()?;
            Some(file)
        });
        if let Ok(Some(file)) = locked.await {
            self.claims.lock().unwrap().insert(info_hash.to_owned(), file);
        }
    }

    /// Drop old download handles just as on restart, retaining their files,
    /// verified piece maps and probes. The live set includes source races,
    /// title warm-ups and the pending episode, irrespective of recency.
    pub(crate) async fn release_idle_handles(&self, entries: &[CacheEntry]) {
        if !cfg!(unix) || entries.len() <= MAX_IDLE_TORRENTS {
            return;
        }
        let mut idle: Vec<_> = entries
            .iter()
            .filter(|entry| entry.torrent_id.is_some())
            .filter(|entry| self.managed(&entry.info_hash).is_some_and(|handle| handle.is_paused()))
            .filter(|entry| !self.in_use(&entry.info_hash))
            .collect();
        idle.sort_unstable_by_key(|entry| std::cmp::Reverse(entry.last_accessed_at));
        for entry in idle.into_iter().skip(MAX_IDLE_TORRENTS) {
            if self.detach_idle(&entry.info_hash).await.is_some() {
                self.release_indexes(&entry.info_hash);
            }
        }
    }

    async fn lock_idle(&self, info_hash: &str) -> Option<std::fs::File> {
        // From here on a session opening this source waits in `claim`. One
        // that got past it is already in the list `in_use` looks at.
        let lock = std::fs::File::open(self.metadata_path(info_hash)).ok()?;
        let ours = self.claims.lock().unwrap().remove(info_hash).is_some();
        if lock.try_lock().is_err() || self.in_use(info_hash) {
            drop(lock);
            if ours {
                self.claim(info_hash).await;
            }
            return None;
        }
        Some(lock)
    }

    pub(crate) async fn reserve_eviction(&self, info_hash: &str) -> Option<Eviction> {
        if self.in_use(info_hash) {
            return None;
        }
        // Older cache entries can lack saved metadata. Only skip the
        // fallback delete when we hold the lock and know rqbit detached it.
        let lock = if cfg!(unix) && self.metadata_path(info_hash).try_exists().ok()? {
            Some(self.lock_idle(info_hash).await?)
        } else {
            None
        };
        Some(Eviction {
            needs_rqbit_delete: lock.is_none() || self.managed(info_hash).is_some(),
            _lock: lock,
        })
    }

    pub(crate) async fn cancel_eviction(&self, guard: Eviction, info_hash: &str) {
        drop(guard);
        if self.managed(info_hash).is_some() {
            self.claim(info_hash).await;
        }
    }

    /// Return the exclusive metadata lock to the caller. No source files
    /// are removed, even when a trim immediately follows this operation.
    async fn detach_idle(&self, info_hash: &str) -> Option<std::fs::File> {
        let lock = self.lock_idle(info_hash).await?;
        if let Some(handle) = self.managed(info_hash) {
            // rqbit holds its own copy of the piece record. The next session
            // adds the torrent again from the saved one, as after a restart.
            if let Err(error) = self
                .rqbit
                .delete(TorrentIdOrHash::Id(handle.id()), false)
                .await
            {
                tracing::warn!(target: "engine", info_hash, %error, "could not release an idle source");
                drop(lock);
                self.claim(info_hash).await;
                return None;
            }
            self.parked.lock().unwrap().remove(&handle.id());
            self.peers_saved.lock().unwrap().remove(info_hash);
            if let Err(error) = self.store.forget_torrent_id(info_hash).await {
                tracing::warn!(target: "engine", info_hash, %error, "could not update the cache index");
            }
        }
        Some(lock)
    }

    /// Shrinks an idle source to what `need` says the viewer still wants of
    /// each file (see `trim`), and returns the bytes given back. Does nothing
    /// to a source in use, here or in another Core.
    pub async fn trim(
        &self,
        info_hash: &str,
        files: &[String],
        need: impl Fn(&Path, bool) -> Option<Need> + Send + Sync,
    ) -> u64 {
        if self.in_use(info_hash) {
            return 0;
        }
        let download_dir = self.download_dir.read().await.clone();
        let path = self.metadata_path(info_hash);
        let record = self.piece_state_dir.join(format!("{info_hash}.bitv"));
        let plan = || {
            let torrent = std::fs::read(&path).ok()?;
            Trim::plan(&torrent, &record, &download_dir, files, |index, file, only| {
                let need = need(file, only)?;
                let index = self.memory.load_media(info_hash, index).and_then(|(_, index)| index);
                Some((need, index.map(|index| index.byte_map).unwrap_or_default()))
            })
        };
        if plan().is_none() || !self.can_trim(&download_dir) {
            return 0;
        }

        let Some(lock) = self.detach_idle(info_hash).await else {
            return 0;
        };
        // The record may have moved on since, so look again.
        let Some(trim) = plan() else {
            return 0;
        };
        let trimmed = tokio::task::spawn_blocking(move || {
            let _until_done = lock;
            trim.apply()
        });
        match trimmed.await.unwrap_or_else(|error| Err(std::io::Error::other(error))) {
            Ok(freed) => {
                tracing::info!(target: "engine", info_hash, freed_bytes = freed, "trimmed a source");
                freed
            }
            Err(error) => {
                tracing::warn!(target: "engine", info_hash, %error, "could not trim a source");
                0
            }
        }
    }

    fn can_trim(&self, download_dir: &Path) -> bool {
        let mut known = self.trimmable.lock().unwrap();
        if let Some((_, supported)) = known.as_ref().filter(|(dir, _)| dir == download_dir) {
            return *supported;
        }
        let supported = crate::trim::is_supported(download_dir);
        *known = Some((download_dir.to_path_buf(), supported));
        supported
    }

    /// Fails every live session that still needs to download, e.g. when
    /// the disk fills up. A session whose file is already complete writes
    /// nothing and plays on (from a paused torrent if need be).
    pub fn fail_downloading(&self, code: &'static str, message: &str) {
        let sessions: Vec<Arc<PlaybackSession>> =
            self.sessions.lock().unwrap().values().cloned().collect();
        for session in sessions
            .into_iter()
            .filter(|session| session.is_live() && !session.file_complete())
        {
            session.fail(Failure::new(code, message));
        }
    }

    pub async fn close_all(self: &Arc<Self>) {
        let sessions: Vec<Arc<PlaybackSession>> =
            self.sessions.lock().unwrap().drain().map(|(_, session)| session).collect();
        for session in sessions {
            self.shut_down(&session, "cache emptied").await;
        }
    }

    /// Closes sessions playing a torrent (by rqbit id or info hash) that the
    /// viewer is deleting from the cache.
    pub async fn close_torrent(self: &Arc<Self>, id_or_hash: &str) {
        let matching: Vec<String> = self
            .sessions
            .lock()
            .unwrap()
            .values()
            .filter(|session| {
                session.torrent_id().map(|id| id.to_string()).as_deref() == Some(id_or_hash)
                    || session.info_hash().as_deref() == Some(id_or_hash)
            })
            .map(|session| session.id.clone())
            .collect();
        for id in matching {
            self.close(&id, "source deleted").await;
        }
    }

    pub fn has_live_sessions(&self) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .values()
            .any(|session| session.is_live())
    }

    pub fn create(self: &Arc<Self>, request: CreateSessionRequest) -> Arc<PlaybackSession> {
        let id = uuid::Uuid::new_v4().simple().to_string();
        let session = Arc::new(PlaybackSession {
            id: id.clone(),
            media_key: request.media_key.clone(),
            title: request.title.clone(),
            resume_seconds: request.resume_seconds.unwrap_or(0.0).max(0.0),
            created: Instant::now(),
            requested_hash: Magnet::parse(&request.magnet)
                .ok()
                .and_then(|magnet| magnet.as_id20()),
            requested_file: request.file_index,
            inner: Mutex::new(Inner {
                phase: Phase::Resolving,
                failure: None,
                source: None,
                mode: None,
                duration: None,
                remuxer: None,
                captions: None,
                audio_tracks: Vec::new(),
                audio_index: None,
                video_fps: None,
                video_transcode: false,
                timeline: Timeline::default(),
                last_seen: Instant::now(),
                last_progress: None,
                position: request.resume_seconds.unwrap_or(0.0).max(0.0),
                playing: false,
                next_torrent: None,
            }),
            startup: Mutex::new(None),
        });
        self.sessions.lock().unwrap().insert(id, session.clone());
        tracing::info!(
            target: "session",
            session = %session.id,
            media_key = session.media_key.as_deref().unwrap_or("-"),
            file_index = request.file_index.map(|index| index as i64).unwrap_or(-1),
            resume_seconds = session.resume_seconds,
            "playback session created"
        );
        let manager = self.clone();
        let task_session = session.clone();
        let task = tokio::spawn(async move {
            if let Err(failure) = manager.start(&task_session, request).await {
                task_session.fail(failure);
            }
        });
        *session.startup.lock().unwrap() = Some(task);
        session
    }

    /// `reason` is for the log: why playback ended matters when a player
    /// later finds its session gone.
    pub async fn close(self: &Arc<Self>, id: &str, reason: &str) -> bool {
        let Some(session) = self.sessions.lock().unwrap().remove(id) else {
            return false;
        };
        self.shut_down(&session, reason).await;
        true
    }

    async fn shut_down(self: &Arc<Self>, session: &PlaybackSession, reason: &str) {
        if let Some(task) = session.startup.lock().unwrap().take() {
            task.abort();
        }
        let (remuxer, source, served) = session.update(|inner| {
            inner.phase = Phase::Closed;
            (
                inner.remuxer.take(),
                inner.source.clone(),
                inner.timeline.first_media_ms.is_some(),
            )
        });
        let grid = remuxer.as_ref().is_some_and(|r| !r.plan().is_exact());
        if let Some(remuxer) = remuxer {
            remuxer.close();
        }
        if let Some((next, _)) = session
            .update(|inner| inner.next_torrent.take())
            .filter(|(_, until)| *until > Instant::now())
        {
            self.warm_grace
                .lock()
                .unwrap()
                .entry(next)
                .and_modify(|until| *until = (*until).max(Instant::now() + PAUSE_GRACE))
                .or_insert_with(|| Instant::now() + PAUSE_GRACE);
        }
        // The file stays on disk as ordinary cache. Stop spending bandwidth on
        // it unless another live session is watching the same torrent. A
        // source that never played (it lost a startup race, or the viewer
        // backed out at once) stays parked rather than downloading in full
        // once nothing is playing. Pausing drops every peer, and the client
        // replaces a session on the same source when it recovers from a
        // player error or switches audio, so wait to see whether one
        // follows before pausing. A follower still resolving counts (a
        // title page preview closes when Play opens the full player on the
        // same torrent), and so does a prefetch still warming it.
        if let Some(source) = source {
            self.remember_peers(&source);
            let (position, duration) = session.update(|inner| (inner.position, inner.duration));
            // Maintenance also respects the handoff grace while a new
            // session attaches or the old one saves its resume pieces.
            let deadline = Instant::now() + PAUSE_GRACE;
            self.warm_grace
                .lock()
                .unwrap()
                .entry(source.torrent_id)
                .and_modify(|until| *until = (*until).max(deadline))
                .or_insert(deadline);
            // The player restarts a title within three seconds of the
            // end. Keep that space for the next episode's resume.
            if served && position > 0.0 && duration.is_none_or(|end| position + 3.0 < end) {
                self.keep_resume(&source, position, grid).await;
            }
            let manager = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(PAUSE_GRACE).await;
                if manager
                    .live_torrent_ids()
                    .contains(&source.torrent_id.to_string())
                    || manager.is_prefetching_hash(&source.info_hash)
                {
                    return;
                }
                if !served {
                    manager.parked.lock().unwrap().insert(source.torrent_id);
                }
                let _ = manager.rqbit.pause(&source.handle).await;
            });
        }
        tracing::info!(target: "session", session = %session.id, reason, "playback session closed");
    }

    async fn sweep(self: &Arc<Self>) {
        self.media_locks
            .lock()
            .unwrap()
            .retain(|_, lock| Arc::strong_count(lock) > 1);
        // Only the private scratch file is released. Never truncate or
        // punch holes in a source that an open session might still read.
        let open = self.open_info_hashes();
        let live = self.live_torrent_ids();
        let idle: Vec<_> = self
            .managed_torrents()
            .into_iter()
            .filter(|handle| {
                handle.is_paused()
                    && !live.contains(&handle.id().to_string())
                    && !open.contains(&handle.info_hash().as_string())
                    && !self.is_prefetching_hash(&handle.info_hash().as_string())
            })
            .collect();
        if !idle.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                for handle in idle {
                    if let Err(error) = handle.release_stream_window() {
                        tracing::warn!(target: "session", %error, "could not release playback window");
                    }
                }
            }).await;
        }
        let sessions: Vec<Arc<PlaybackSession>> =
            self.sessions.lock().unwrap().values().cloned().collect();
        for session in sessions {
            let (idle, phase, remuxer, source) = session.update(|inner| {
                (
                    inner.last_seen.elapsed(),
                    inner.phase,
                    inner.remuxer.clone(),
                    inner.source.clone(),
                )
            });
            if let Some(source) = source.filter(|_| matches!(phase, Phase::Ready)) {
                let due = self
                    .peers_saved
                    .lock()
                    .unwrap()
                    .get(&source.info_hash)
                    .is_none_or(|at| at.elapsed() >= REMEMBER_PEERS_EVERY);
                if due {
                    self.remember_peers(&source);
                }
            }
            if idle > IDLE_TIMEOUT {
                self.close(&session.id, "no heartbeat").await;
                continue;
            }
            if matches!(phase, Phase::Failed) && idle > Duration::from_secs(60) {
                self.close(&session.id, "failed").await;
                continue;
            }
            if let Some(remuxer) = remuxer {
                let status = remuxer.status();
                if session.update(|inner| stall_expired(
                    status.starved_seconds,
                    status.ready_ahead_seconds,
                    inner.playing,
                    inner.last_progress.map(|at| at.elapsed()),
                )) {
                    session.fail(Failure::new(
                        "stalled",
                        "The source stopped sending data.",
                    ));
                }
            }
        }
    }

    fn stream_url(&self, torrent_id: usize, file_index: usize) -> String {
        format!(
            "http://127.0.0.1:{}/torrents/{torrent_id}/stream/{file_index}",
            self.rqbit_port
        )
    }

    pub fn source_stream_url(&self, session: &PlaybackSession) -> Option<String> {
        session.update(|inner| {
            inner
                .source
                .as_ref()
                .map(|source| self.stream_url(source.torrent_id, source.file_index))
        })
    }

    pub fn status(&self, session: &PlaybackSession) -> SessionStatus {
        let (phase, failure, source, mode, duration, remuxer, audio_tracks, embedded_subtitles, audio_index, video_fps, video_transcode, timeline) =
            session.update(|inner| {
                (
                    inner.phase,
                    inner.failure.clone(),
                    inner.source.clone(),
                    inner.mode,
                    inner.duration,
                    inner.remuxer.clone(),
                    inner.audio_tracks.clone(),
                    inner.captions.as_ref().map(|captions| captions.tracks.clone()).unwrap_or_default(),
                    inner.audio_index,
                    inner.video_fps,
                    inner.video_transcode,
                    inner.timeline.clone(),
                )
            });
        let torrent = source.as_ref().map(|source| {
            let stats = source.handle.stats();
            let (download_mbps, peers) = stats
                .live
                .as_ref()
                .map(|live| (live.download_speed.mbps, live.snapshot.peer_stats.live))
                .unwrap_or((0.0, 0));
            TorrentProgress {
                progress_bytes: stats.progress_bytes,
                total_bytes: stats.total_bytes,
                piece_bytes: source.piece_bytes(),
                download_mbps,
                peers,
                finished: stats.finished,
            }
        });
        SessionStatus {
            id: session.id.clone(),
            phase,
            error: failure,
            mode,
            duration_seconds: duration,
            torrent_id: source.as_ref().map(|source| source.torrent_id),
            info_hash: source.as_ref().map(|source| source.info_hash.clone()),
            file_index: source.as_ref().map(|source| source.file_index),
            file_name: source.as_ref().map(|source| source.file_name.clone()),
            file_bytes: source.as_ref().map(|source| source.file_len),
            torrent,
            remux: remuxer.map(|remuxer| remuxer.status()),
            audio_tracks,
            embedded_subtitles,
            audio_index,
            video_fps,
            video_transcode,
            timeline,
        }
    }

    async fn start(
        self: &Arc<Self>,
        session: &Arc<PlaybackSession>,
        request: CreateSessionRequest,
    ) -> Result<(), Failure> {
        // A preview can arrive while the title page is still resolving
        // the very same magnet. Join just that lookup. A Play request
        // never queues behind a background metadata lookup.
        if request.skip_index {
            if let Some(hash) = session.requested_hash {
                if self.rqbit.get(TorrentIdOrHash::Hash(hash)).is_none() {
                    let _resolved = self.media_lock(hash.as_string()).lock_owned().await;
                }
            }
        }
        let source = self
            .resolve(
                &request,
                session.media_key.clone(),
                session.title.clone(),
                &session.id,
            )
            .await?;
        // The active session now owns a previously prefetched source.
        self.parked.lock().unwrap().remove(&source.torrent_id);
        let resolved = session.elapsed_ms();
        session.update(|inner| {
            inner.source = Some(source.clone());
            inner.phase = Phase::Probing;
            inner.timeline.resolved_ms = Some(resolved);
        });

        tokio::time::timeout(INITIALIZE_TIMEOUT, source.handle.wait_until_initialized())
            .await
            .map_err(|_| Failure::new("metadata_timeout", "The torrent did not start in time."))?
            .map_err(|error| Failure::new("internal", format!("The torrent failed to start: {error:#}")))?;
        let initialized = session.elapsed_ms();
        session.update(|inner| inner.timeline.initialized_ms = Some(initialized));

        // Swarm milestones, sampled until the session is ready: separates
        // "waiting for peers" from "waiting for bytes" in the timeline.
        let watcher = {
            let session = session.clone();
            let handle = source.handle.clone();
            let start_bytes = handle.stats().progress_bytes;
            tokio::spawn(async move {
                loop {
                    let stats = handle.stats();
                    let peers = stats.live.as_ref().map(|live| live.snapshot.peer_stats.live).unwrap_or(0);
                    let elapsed = session.elapsed_ms();
                    let done = session.update(|inner| {
                        if peers > 0 && inner.timeline.first_peer_ms.is_none() {
                            inner.timeline.first_peer_ms = Some(elapsed);
                        }
                        if stats.progress_bytes > start_bytes && inner.timeline.first_bytes_ms.is_none() {
                            inner.timeline.first_bytes_ms = Some(elapsed);
                        }
                        inner.timeline.ready_ms.is_some()
                            || matches!(inner.phase, Phase::Failed | Phase::Closed)
                    });
                    if done {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            })
        };
        let url = self.stream_url(source.torrent_id, source.file_index);
        let media = self.media_info(&source, request.skip_index).await;
        let (probe, index, timings) = match media {
            Ok(media) => media,
            Err(failure) => {
                watcher.abort();
                return Err(failure);
            }
        };
        session.update(|inner| {
            inner.timeline.probe_ms = Some(timings.probe_ms);
            inner.timeline.index_ms = timings.index_ms;
            inner.timeline.media_cached = Some(timings.cached);
        });
        // The skip-segments endpoint reads chapters from this cache entry.
        self.transcode
            .remember_probe(&format!("{}:{}", source.torrent_id, source.file_index), probe.clone())
            .await;
        let probed = session.elapsed_ms();
        session.update(|inner| inner.timeline.probed_ms = Some(probed));
        let probe = probe.with_audio_language(
            request.audio_language.as_deref(),
            request.original_language.as_deref(),
        );

        let video_transcode = !request.native && (request.transcode_video || probe.interlaced);
        let mode = if request.native {
            Mode::Direct
        } else if video_transcode {
            Mode::Hls
        } else {
            choose_mode(&probe, &source.file_name, request.hevc)?
        };
        let container_duration = index
            .as_ref()
            .and_then(|index| index.duration_seconds)
            .or(probe.duration_seconds);
        // The playlist ends with the picture. A release whose audio runs on
        // past the last frame would otherwise list minutes that no segment
        // can fill, and a seek there waits forever.
        let video_end = index.as_ref().and_then(|index| index.video_end);
        let duration = match (container_duration, video_end) {
            (Some(container), Some(end)) if end > 0.0 && end < container - 1.0 => {
                tracing::info!(
                    target: "session",
                    session = %session.id,
                    container_seconds = container,
                    video_end_seconds = end,
                    "picture ends before the container; trimming the playlist"
                );
                Some(end)
            }
            (container, _) => container,
        };
        let remuxer = match mode {
            Mode::Direct => None,
            Mode::Hls => {
                let ffmpeg = self
                    .transcode
                    .ffmpeg_path()
                    .ok_or_else(|| Failure::new("unsupported", "ffmpeg is not available on this Core."))?
                    .to_path_buf();
                let duration = duration
                    .ok_or_else(|| Failure::new("probe_failed", "The source does not report its length."))?;
                let opening = session.update(|inner| inner.position);
                let (plan, origin) = plan_for(index.as_ref(), duration, opening);
                tracing::info!(
                    target: "session",
                    session = %session.id,
                    segments = plan.len(),
                    exact = plan.is_exact(),
                    duration,
                    origin,
                    "segment plan ready"
                );
                let remuxer = Remuxer::new(
                    RemuxInput {
                        ffmpeg,
                        url,
                        audio_stream_index: probe.audio_stream_index,
                        audio_copy: probe.audio_copyable(),
                        hevc: probe.video_codec.as_deref() == Some("hevc"),
                        transcode: video_transcode.then(|| VideoTranscode {
                            deinterlace: probe.interlaced,
                            height: probe.video_height,
                            source_bits_per_second: (duration > 0.0)
                                .then(|| (source.file_len as f64 * 8.0 / duration) as u64),
                        }),
                        origin,
                    },
                    plan,
                    self.sessions_dir.join(&session.id),
                );
                remuxer.warm(session.update(|inner| inner.position));
                Some(remuxer)
            }
        };

        let captions = index.filter(|index| !index.subtitle_tracks.is_empty() && !index.byte_map.is_empty())
            .map(|index| Arc::new(CaptionIndex {
                origin: index.timeline_origin(),
                tracks: index.subtitle_tracks,
                positions: index.byte_map,
                scale: index.timestamp_scale,
            }));
        let ready = session.elapsed_ms();
        let stats = source.handle.stats();
        let peers_at_ready = stats.live.as_ref().map(|live| live.snapshot.peer_stats.live).unwrap_or(0);
        let closed = session.update(|inner| {
            inner.timeline.peers_at_ready = Some(peers_at_ready);
            inner.timeline.downloaded_bytes_at_ready = Some(stats.progress_bytes);
            if matches!(inner.phase, Phase::Closed) {
                return true;
            }
            inner.mode = Some(mode);
            inner.duration = duration;
            inner.remuxer = remuxer.clone();
            inner.captions = captions;
            inner.audio_tracks = probe.audio_tracks.clone();
            inner.audio_index = probe.audio_stream_index;
            inner.video_fps = probe.video_fps;
            inner.video_transcode = video_transcode;
            inner.phase = Phase::Ready;
            inner.timeline.ready_ms = Some(ready);
            false
        });
        if closed {
            if let Some(remuxer) = remuxer {
                remuxer.close();
            }
            return Ok(());
        }
        tracing::info!(
            target: "session",
            session = %session.id,
            mode = ?mode,
            file = %source.file_name,
            video = probe.video_codec.as_deref().unwrap_or("-"),
            audio = probe.audio_codec.as_deref().unwrap_or("-"),
            audio_index = probe.audio_stream_index.map(i64::from).unwrap_or(-1),
            audio_language = request.audio_language.as_deref().unwrap_or("-"),
            video_transcode,
            ready_ms = ready,
            "playback session ready"
        );
        Ok(())
    }

    /// Probe and keyframe index for a source file, from the cache when a
    /// prefetch (or an earlier session) already read them.
    async fn media_info(
        self: &Arc<Self>,
        source: &Source,
        skip_index: bool,
    ) -> Result<(MediaProbe, Option<MkvIndex>, MediaTimings), Failure> {
        let key = format!("{}:{}", source.info_hash, source.file_index);
        let lock = self.media_lock(key.clone());
        let waited = Instant::now();
        let _probing = lock.lock().await;
        if let Some((probe, index)) = self.media_cache.lock().unwrap().get(&key).cloned() {
            // Either warm already, or we waited on a prefetch's probe.
            let timings = MediaTimings {
                probe_ms: waited.elapsed().as_millis() as u64,
                index_ms: None,
                cached: true,
            };
            return Ok((probe, index, timings));
        }
        let url = self.stream_url(source.torrent_id, source.file_index);
        let is_mkv = source.file_name.to_ascii_lowercase().ends_with(".mkv");
        let index_source = HttpSource {
            client: self.http.clone(),
            url: url.clone(),
            len: source.file_len,
        };
        if let Some((probe, index)) = self.memory.load_media(&source.info_hash, source.file_index) {
            self.cache_media(key.clone(), &probe, index.as_ref());
            if !is_mkv {
                self.map_mp4(key, index_source);
            }
            let timings = MediaTimings {
                probe_ms: waited.elapsed().as_millis() as u64,
                index_ms: None,
                cached: true,
            };
            return Ok((probe, index, timings));
        }
        let started = Instant::now();
        let ((probe, probe_ms), index) = tokio::join!(
            async {
                let probe = self.transcode.probe(&url).await;
                (probe, started.elapsed().as_millis() as u64)
            },
            async {
                if is_mkv && !skip_index {
                    // The keyframe index sits at the end of nearly every MKV,
                    // but only the header says so for certain. Ask for the end
                    // right away, so that both arrive together.
                    let tail = index_source.len.min(MKV_TAIL_BYTES);
                    let index = tokio::select! {
                        biased;
                        index = mkv_index::read_index(&index_source) => index,
                        () = async {
                            let _ = index_source.read_at(index_source.len - tail, tail).await;
                            std::future::pending().await
                        } => unreachable!(),
                    };
                    Some((index, started.elapsed().as_millis() as u64))
                } else {
                    None
                }
            }
        );
        let probe = probe.map_err(|error| Failure::new("probe_failed", error))?;
        let timings = MediaTimings {
            probe_ms,
            index_ms: index.as_ref().map(|(_, ms)| *ms),
            cached: false,
        };
        let index = match index.map(|(index, _)| index) {
            Some(Ok(index)) => Some(index),
            Some(Err(error)) => {
                tracing::info!(target: "session", file = %source.file_name, %error, "no keyframe index; using a time grid");
                None
            }
            None => None,
        };
        if !skip_index {
            self.cache_media(key.clone(), &probe, index.as_ref());
            // A missing MKV index may only mean the read failed this time.
            if !is_mkv || index.is_some() {
                self.memory
                    .save_media(&source.info_hash, source.file_index, &probe, index.as_ref());
            }
        } else if let Some(index) = index.as_ref() {
            self.cache_byte_map(&key, index);
        }
        if !is_mkv {
            self.map_mp4(key, index_source);
        }
        Ok((probe, index, timings))
    }

    /// MP4 sample tables sit in `moov`, which the probe pulled onto disk. Reads
    /// them beside playback, never in its way.
    fn map_mp4(self: &Arc<Self>, key: String, source: HttpSource) {
        let manager = self.clone();
        tokio::spawn(async move {
            match mp4_index::read_byte_map(&source).await {
                Ok(map) if map.len() >= 2 => {
                    manager.byte_maps.lock().unwrap().insert(key, Arc::new(map));
                }
                Ok(_) => {}
                Err(error) => {
                    tracing::info!(target: "session", %error, "no MP4 sample index; download bar is approximate");
                }
            }
        });
    }

    fn cache_media(&self, key: String, probe: &MediaProbe, index: Option<&MkvIndex>) {
        let mut cache = self.media_cache.lock().unwrap();
        if cache.len() >= MEDIA_CACHE_ENTRIES {
            cache.clear();
            self.byte_maps.lock().unwrap().clear();
        }
        if let Some(index) = index {
            self.cache_byte_map(&key, index);
        }
        cache.insert(key, (probe.clone(), index.cloned()));
    }

    fn cache_byte_map(&self, key: &str, index: &MkvIndex) {
        if index.byte_map.len() >= 2 {
            self.byte_maps
                .lock()
                .unwrap()
                .insert(key.to_owned(), Arc::new(index.byte_map.clone()));
        }
    }

    /// Only extend background demand once frames have reached the viewer
    /// and their playhead is advancing. The first heartbeat also fires
    /// during startup, when a viewer may still be waiting for media.
    /// Return the predicted point of exhaustion only when a playing
    /// session is running out of converted video and has lost its input.
    pub fn heartbeat(&self, session: &PlaybackSession, position: f64, playing: bool) -> Option<f64> {
        let (remuxer, source, advancing) = session.update(|inner| {
            inner.last_seen = Instant::now();
            let advancing = playing && inner.playing && inner.timeline.first_media_ms.is_some()
                && (0.25..=15.0).contains(&(position - inner.position));
            if position.is_finite() && position >= 0.0 {
                if inner.last_progress.is_some()
                    && (!inner.playing || (position - inner.position).abs() >= 0.25)
                {
                    inner.last_progress = Some(inner.last_seen);
                }
                inner.position = position;
            }
            inner.playing = playing;
            (inner.remuxer.clone(), inner.source.clone(), advancing)
        });
        if let Some(remuxer) = &remuxer {
            remuxer.set_playhead(position);
        }
        let source = source?;
        if source.file_len > PLAYBACK_WINDOW {
            let reserve = if advancing {
                let key = format!("{}:{}", source.info_hash, source.file_index);
                let map = self.byte_maps.lock().unwrap().get(&key).cloned();
                match (map, source.piece_bytes()) {
                    (Some(map), Some(piece)) => playback_reserve(&map, position, source.file_len, piece),
                    _ => 0..0,
                }
            } else {
                0..0
            };
            source.handle.set_stream_reserve(source.file_index, reserve);
        }
        if !advancing {
            return None;
        }
        let remuxer = remuxer?;
        let status = remuxer.status();
        let end = position + status.ready_ahead_seconds;
        if status.starved_seconds? < 20.0 || !(1.0..=20.0).contains(&status.ready_ahead_seconds)
            || end + 5.0 >= remuxer.plan().duration()
        {
            return None;
        }
        // Warming another source must not compete with a slow but active
        // transfer. Recheck at the player before actually switching.
        let stats = source.handle.stats();
        (!stats.finished && stats.live.is_none_or(|s| s.download_speed.mbps == 0.0))
            .then_some(end)
    }

    /// Stretches of the session's file already on disk, in movie seconds.
    /// Downloaded pieces are mapped through the file's keyframe index, so
    /// the player's bar shows what is really fetched ahead — browsers only
    /// know bytes and assume a constant bitrate.
    pub fn available_ranges(&self, session: &PlaybackSession) -> Vec<(f64, f64)> {
        let (source, duration) = session.update(|inner| (inner.source.clone(), inner.duration));
        let (Some(source), Some(duration)) = (source, duration) else {
            return Vec::new();
        };
        let Ok(have) = source.handle.have_pieces() else {
            return Vec::new();
        };
        let Ok((file_offset, piece_len)) = source.handle.with_metadata(|metadata| {
            (
                metadata
                    .file_infos
                    .get(source.file_index)
                    .map(|file| file.offset_in_torrent)
                    .unwrap_or(0),
                metadata.lengths().default_piece_length() as u64,
            )
        }) else {
            return Vec::new();
        };
        let key = format!("{}:{}", source.info_hash, source.file_index);
        let map = self.byte_maps.lock().unwrap().get(&key).cloned();
        available_from_pieces(&have, file_offset, piece_len, source.file_len, duration, map.as_deref())
    }

    /// Writes down which peers delivered, for the next time this source is
    /// opened.
    fn remember_peers(&self, source: &Source) {
        let peers = source.handle.known_peers(MAX_PEERS);
        if peers.is_empty() {
            return;
        }
        self.memory.save_peers(&source.info_hash, &peers);
        self.peers_saved
            .lock()
            .unwrap()
            .insert(source.info_hash.clone(), Instant::now());
    }

    fn metadata_path(&self, info_hash: &str) -> PathBuf {
        self.metadata_dir.join(format!("{info_hash}.torrent"))
    }

    fn save_metadata(&self, info_hash: &str, handle: &ManagedTorrentHandle) {
        let path = self.metadata_path(info_hash);
        if path.exists() {
            return;
        }
        let Ok(bytes) = handle.with_metadata(|metadata| metadata.torrent_bytes.clone()) else {
            return;
        };
        if bytes.is_empty() {
            return;
        }
        let _ = std::fs::create_dir_all(&self.metadata_dir);
        let temp = path.with_extension("tmp");
        if std::fs::write(&temp, &bytes).is_ok() {
            let _ = std::fs::rename(&temp, &path);
        }
    }

    /// The source's `.torrent` from a public cache, checked against the info
    /// hash. Runs beside the swarm lookup; `hit` is set if it had the file.
    fn fetch_cached_torrent(&self, info_hash: Id20, hit: Arc<AtomicBool>) -> librqbit::TorrentFileFuture {
        let http = self.http.clone();
        let fetch = async move {
            let upper = info_hash.as_string().to_ascii_uppercase();
            let url = format!("https://itorrents.org/torrent/{upper}.torrent");
            let mut response = http.get(&url).send().await.ok()?;
            if !response.status().is_success()
                || response
                    .content_length()
                    .is_some_and(|length| length > MAX_CACHED_TORRENT_BYTES)
            {
                return None;
            }
            let mut bytes = Vec::new();
            while let Some(chunk) = response.chunk().await.ok()? {
                if bytes.len() as u64 + chunk.len() as u64 > MAX_CACHED_TORRENT_BYTES {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
            let parsed = librqbit_core::torrent_metainfo::torrent_from_bytes(&bytes).ok()?;
            if parsed.info_hash != info_hash {
                return None;
            }
            hit.store(true, Ordering::Relaxed);
            Some(bytes::Bytes::from(bytes))
        };
        Box::pin(async move {
            tokio::time::timeout(CACHED_TORRENT_TIMEOUT, fetch)
                .await
                .ok()
                .flatten()
        })
    }

    /// Adds (or reuses) the torrent and selects the file to play.
    ///
    /// Order matters for speed: a torrent rqbit already manages is used as
    /// is, saved metadata is added from disk, and only an unknown source
    /// goes to the swarm. rqbit resolves a magnet's metadata from peers
    /// *before* noticing it already has the torrent, so re-adding by magnet
    /// could hang for the full timeout on a file that was already
    /// downloaded.
    async fn resolve(
        &self,
        request: &CreateSessionRequest,
        media_key: Option<String>,
        title: Option<String>,
        log_id: &str,
    ) -> Result<Source, Failure> {
        let started = Instant::now();
        let download_dir = self.download_dir.read().await.clone();
        let mut options = AddTorrentOptions {
            overwrite: true,
            output_folder: Some(download_dir.to_string_lossy().into_owned()),
            only_files: request.file_index.map(|index| vec![index]),
            only_files_regex: if request.file_index.is_none() {
                episode_file_regex(media_key.as_deref())
            } else {
                None
            },
            // A live swarm is not permission to fill a movie or season pack.
            // Read-ahead follows the actual probe, warm-up and player streams.
            storage_factory: Some(FilesystemStorageFactory::for_streaming(PLAYBACK_WINDOW).boxed()),
            ..Default::default()
        };

        let magnet = Magnet::parse(&request.magnet).ok();
        let magnet_hash = magnet.as_ref().and_then(|magnet| magnet.as_id20());
        if let Some(hash) = magnet_hash {
            self.claim(&hash.as_string()).await;
        }
        let managed = magnet_hash.and_then(|hash| self.rqbit.get(TorrentIdOrHash::Hash(hash)));
        let cached_torrent_hit = Arc::new(AtomicBool::new(false));

        let (torrent_id, handle, existing) = if let Some(handle) = managed {
            (handle.id(), handle, true)
        } else {
            let saved = magnet_hash
                .map(|hash| self.metadata_path(&hash.as_string()))
                .and_then(|path| std::fs::read(path).ok());
            let mut peers = request.peers.clone();
            if let Some(hash) = magnet_hash {
                peers.extend(self.memory.load_peers(&hash.as_string()));
            }
            options.initial_peers = (!peers.is_empty()).then_some(peers);
            let add = match saved {
                Some(bytes) => {
                    // A `.torrent` only names its own trackers, which are often
                    // long gone; the magnet's are what found peers before.
                    options.trackers = magnet.map(|magnet| magnet.trackers);
                    AddTorrent::from_bytes(bytes)
                }
                None => {
                    // The metadata comes from a public cache or from peers,
                    // whichever answers first. Peers found meanwhile are kept.
                    if request.peers.is_empty() {
                        options.torrent_file =
                            magnet_hash.map(|hash| self.fetch_cached_torrent(hash, cached_torrent_hit.clone()));
                    }
                    AddTorrent::from_url(request.magnet.clone())
                }
            };
            let response = tokio::time::timeout(RESOLVE_TIMEOUT, self.rqbit.add_torrent(add, Some(options)))
                .await
                .map_err(|_| Failure::new("metadata_timeout", "Could not find peers for this source in time."))?
                .map_err(|error| Failure::new("metadata_timeout", format!("The source could not be opened: {error:#}")))?;
            match response {
                AddTorrentResponse::Added(id, handle) => (id, handle, false),
                AddTorrentResponse::AlreadyManaged(id, handle) => (id, handle, true),
                AddTorrentResponse::ListOnly(_) => {
                    return Err(Failure::new("internal", "The torrent was only listed."));
                }
            }
        };
        let info_hash = handle.info_hash().as_string();
        self.save_metadata(&info_hash, &handle);
        self.claim(&info_hash).await;
        // Per-step timings: a reused torrent should resolve in milliseconds.
        let lookup_ms = started.elapsed().as_millis() as u64;

        let file_index = match request.file_index {
            Some(index) => Some(index),
            // A reused season pack has other episodes selected too; the
            // regex finds this episode among them.
            None if existing => episode_file_index(&handle, media_key.as_deref()),
            None => None,
        };
        let (file_index, relative, file_len) = pick_file(&handle, file_index)?;
        if existing {
            // A season pack reopened for a different episode must add that file.
            let mut wanted: HashSet<usize> = handle.only_files().unwrap_or_default().into_iter().collect();
            if !wanted.contains(&file_index) && handle.only_files().is_some() {
                wanted.insert(file_index);
                self.rqbit
                    .update_only_files(&handle, &wanted)
                    .await
                    .map_err(|error| Failure::new("internal", format!("Could not select the episode file: {error:#}")))?;
            }
            if handle.is_paused() {
                self.rqbit
                    .unpause(&handle)
                    .await
                    .map_err(|error| Failure::new("internal", format!("Could not resume the torrent: {error:#}")))?;
            }
        }

        let select_ms = started.elapsed().as_millis() as u64 - lookup_ms;
        let absolute = handle.output_folder().join(&relative);
        if let Err(error) = self
            .store
            .touch_cache(
                Some(torrent_id as u64),
                info_hash.clone(),
                media_key,
                title,
                vec![absolute.to_string_lossy().into_owned()],
            )
            .await
        {
            tracing::warn!(target: "session", %error, "could not record the session in the cache index");
        }
        let file_name = relative
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| relative.to_string_lossy().into_owned());
        tracing::info!(
            target: "session",
            session = %log_id,
            torrent_id,
            info_hash = %info_hash,
            file_index,
            file = %file_name,
            file_bytes = file_len,
            reused = existing,
            cached_torrent_hit = cached_torrent_hit.load(Ordering::Relaxed),
            lookup_ms,
            select_ms,
            record_ms = started.elapsed().as_millis() as u64 - lookup_ms - select_ms,
            "session source resolved"
        );
        Ok(Source {
            torrent_id,
            info_hash,
            handle,
            file_index,
            file_name,
            file_len,
        })
    }

    fn media_lock(&self, key: String) -> Arc<tokio::sync::Mutex<()>> {
        self.media_locks
            .lock()
            .unwrap()
            .entry(key)
            .or_default()
            .clone()
    }

    /// Warms a source the viewer is likely to play next: metadata, file
    /// selection, probe and keyframe index (which pulls the header pieces
    /// onto disk). The torrent is then parked so the guess costs a few
    /// megabytes, not a whole file. A later session on the same source
    /// skips straight to ready. Fire-and-forget; duplicates are ignored.
    pub fn prefetch(self: &Arc<Self>, request: CreateSessionRequest) {
        let hash = Magnet::parse(&request.magnet)
            .ok()
            .and_then(|magnet| magnet.as_id20());
        let key = hash
            .map(|hash| {
                // Two episodes from one pack can both omit the file index.
                let file = request
                    .file_index
                    .map(|i| i.to_string())
                    .or_else(|| request.media_key.clone())
                    .unwrap_or_default();
                format!(
                    "{}:{file}:{}",
                    hash.as_string(),
                    request.next_for_session.is_some()
                )
            })
            .unwrap_or_else(|| request.magnet.clone());
        {
            let mut prefetching = self.prefetching.lock().unwrap();
            if prefetching.contains_key(&key) {
                return;
            }
            prefetching.insert(key.clone(), None);
        }
        // Register synchronously, before acknowledging the prefetch. A
        // preview can then reuse the handle as soon as resolution finishes.
        let resolving = hash.and_then(|id| self.media_lock(id.as_string()).try_lock_owned().ok());
        let manager = self.clone();
        tokio::spawn(async move {
            let started = Instant::now();
            let result = manager.run_prefetch(&key, &request, resolving).await;
            match result {
                Ok((source, duration, grid)) => {
                    manager.remember_peers(&source);
                    let playing = manager.live_info_hashes().contains(&source.info_hash);
                    let previous = request
                        .next_for_session
                        .as_deref()
                        .and_then(|id| manager.get(id))
                        .filter(|session| session.is_live());
                    if manager.file_wanted(&source.info_hash, source.file_index) {
                        // The prefetched file is the one being played (the
                        // title page warmed what Play then opened). Its
                        // session drives the download; a second stream over
                        // the opening only splits a slow swarm.
                        manager.prefetching.lock().unwrap().remove(&key);
                    } else if playing || previous.is_some() {
                        // Keep at most one next episode per live viewer. This
                        // also covers releases split across separate torrents.
                        if let Some(session) = &previous {
                            session.update(|inner| {
                                inner.next_torrent =
                                    Some((source.torrent_id, Instant::now() + NEXT_EPISODE_GRACE));
                            });
                        }
                        let end = duration.filter(|seconds| *seconds > PREFETCH_OPENING_SECONDS)
                            .map(|seconds| ((source.file_len as f64 * PREFETCH_OPENING_SECONDS / seconds) as u64)
                                .min(PREFETCH_OPENING_MAX_BYTES))
                            .unwrap_or(PREFETCH_PREVIEW_WARM_BYTES);
                        manager
                            .warm_range(
                                &source,
                                0..end,
                                PREFETCH_OPENING_TIMEOUT,
                                previous.as_deref(),
                            )
                            .await;
                        if playing {
                            manager.deselect_prefetched(&source).await;
                        }
                        manager.prefetching.lock().unwrap().remove(&key);
                    } else {
                        // Keep `prefetching` active while warming the opening
                        // prefix so the 5 s maintenance loop does not pause
                        // the torrent mid-warm-up.
                        // A title left part-way is warmed where it goes on.
                        let range = match request.resume_seconds.filter(|seconds| *seconds > 0.0) {
                            Some(seconds) => manager.opening_range(&source, seconds, grid).await,
                            None => None,
                        };
                        manager
                            .warm_range(
                                &source,
                                range.unwrap_or(0..PREFETCH_PREVIEW_WARM_BYTES),
                                Duration::from_secs(8),
                                None,
                            )
                            .await;
                        if let Some(position) =
                            request.resume_seconds.filter(|seconds| *seconds > 0.0)
                        {
                            manager.keep_resume(&source, position, grid).await;
                        }
                        let deadline = Instant::now() + PREFETCH_PAUSE_GRACE;
                        manager
                            .warm_grace
                            .lock()
                            .unwrap()
                            .insert(source.torrent_id, deadline);
                        manager.prefetching.lock().unwrap().remove(&key);
                        let pauser = manager.clone();
                        let source = source.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(PREFETCH_PAUSE_GRACE).await;
                            {
                                let mut grace = pauser.warm_grace.lock().unwrap();
                                if grace
                                    .get(&source.torrent_id)
                                    .is_some_and(|saved| *saved <= deadline)
                                {
                                    grace.remove(&source.torrent_id);
                                }
                            }
                            if pauser.live_info_hashes().contains(&source.info_hash)
                                || pauser.is_prefetching_hash(&source.info_hash)
                                || pauser
                                    .live_torrent_ids()
                                    .contains(&source.torrent_id.to_string())
                            {
                                return;
                            }
                            pauser.parked.lock().unwrap().insert(source.torrent_id);
                            let _ = pauser.rqbit.pause(&source.handle).await;
                        });
                    }
                    tracing::info!(
                        target: "session",
                        media_key = request.media_key.as_deref().unwrap_or("-"),
                        file = %source.file_name,
                        warm_ms = started.elapsed().as_millis() as u64,
                        "source prefetched"
                    );
                }
                Err(failure) => {
                    let torrent_id = manager.prefetching.lock().unwrap().remove(&key).flatten();
                    if let Some(id) = torrent_id {
                        if !manager.live_torrent_ids().contains(&id.to_string()) {
                            if let Some(handle) = manager.rqbit.get(TorrentIdOrHash::Id(id)) {
                                manager.parked.lock().unwrap().insert(id);
                                let _ = manager.rqbit.pause(&handle).await;
                            }
                        }
                    }
                    tracing::info!(
                        target: "session",
                        media_key = request.media_key.as_deref().unwrap_or("-"),
                        code = failure.code,
                        error = %failure.message,
                        "source prefetch gave up"
                    );
                }
            }
        });
    }

    /// A prefetch into a torrent that is playing (the next episode of a
    /// season pack) cannot park it, and the running torrent would download
    /// the guessed file whole: 6 GB of 4K filled a nearly full disk while
    /// the current episode played. Drop the file from the selection
    /// instead. Its header pieces stay on disk, and a session for it
    /// selects it again.
    async fn deselect_prefetched(&self, source: &Source) {
        if self.file_wanted(&source.info_hash, source.file_index) {
            return;
        }
        let selected: HashSet<usize> = match source.handle.only_files() {
            Some(files) => files.into_iter().collect(),
            None => match source.handle.with_metadata(|metadata| (0..metadata.file_infos.len()).collect()) {
                Ok(all) => all,
                Err(_) => return,
            },
        };
        let wanted: HashSet<usize> = selected.into_iter().filter(|index| *index != source.file_index).collect();
        if wanted.is_empty() {
            return;
        }
        if let Err(error) = self.rqbit.update_only_files(&source.handle, &wanted).await {
            tracing::warn!(target: "session", file = %source.file_name, error = %format!("{error:#}"), "could not deselect a prefetched file");
        }
    }

    /// What playback at `seconds` reads first. An MP4's map is read beside
    /// everything else, so it may take a moment to appear.
    async fn opening_range(&self, source: &Source, seconds: f64, grid: bool) -> Option<std::ops::Range<u64>> {
        let key = format!("{}:{}", source.info_hash, source.file_index);
        for _ in 0..30 {
            let map = self.byte_maps.lock().unwrap().get(&key).cloned();
            if let Some(map) = map {
                return opening_bytes(&map, seconds, grid);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        None
    }

    /// Save just enough verified data around the playhead for a warm
    /// restart. A missing piece is never a reason to block closing or to
    /// start a download. Small files are already in regular storage.
    async fn keep_resume(&self, source: &Source, seconds: f64, grid: bool) {
        if source.file_len <= PLAYBACK_WINDOW {
            return;
        }
        let key = format!("{}:{}", source.info_hash, source.file_index);
        let map = self.byte_maps.lock().unwrap().get(&key).cloned();
        let Some(map) = map else { return };
        let Some(range) = resume_bytes(&map, seconds, grid, source.file_len) else { return };
        let handle = source.handle.clone();
        let file = source.file_index;
        if let Ok(Err(error)) = tokio::task::spawn_blocking(move || {
            handle.persist_stream_range(file, range)
        }).await {
            tracing::debug!(target: "session", %error, "could not retain resume pieces");
        }
    }

    async fn warm_range(
        &self,
        source: &Source,
        range: std::ops::Range<u64>,
        timeout: Duration,
        previous: Option<&PlaybackSession>,
    ) {
        let end = range.end.min(source.file_len);
        if end <= range.start {
            return;
        }
        let max_bytes = end - range.start;
        let url = self.stream_url(source.torrent_id, source.file_index);
        let started = Instant::now();
        let read = async {
            let mut response = self
                .http
                .get(&url)
                .header(reqwest::header::RANGE, format!("bytes={}-{}", range.start, end - 1))
                .send()
                .await?
                .error_for_status()?;
            let mut bytes = 0u64;
            while bytes < max_bytes {
                let Some(chunk) = response.chunk().await? else {
                    break;
                };
                bytes += chunk.len() as u64;
            }
            Ok::<u64, reqwest::Error>(bytes)
        };
        let abort = async {
            loop {
                if self.file_wanted(&source.info_hash, source.file_index)
                    || previous.is_some_and(|session| !session.is_live() || session.remuxer().is_some_and(|remuxer| {
                        let status = remuxer.status();
                        status.ready_ahead_seconds < 5.0 && status.starved_seconds.is_some_and(|s| s > 3.0)
                    }))
                {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        let outcome = tokio::time::timeout(timeout, async {
            tokio::pin!(read);
            tokio::pin!(abort);
            tokio::select! {
                result = &mut read => Some(result),
                _ = &mut abort => None,
            }
        })
        .await;
        match outcome {
            Ok(Some(Ok(bytes))) if bytes >= max_bytes => tracing::info!(
                target: "session",
                file = %source.file_name,
                bytes,
                warm_ms = started.elapsed().as_millis() as u64,
                "prefetch warmed the start"
            ),
            Ok(Some(Ok(bytes))) => tracing::info!(
                target: "session",
                file = %source.file_name,
                bytes,
                warm_ms = started.elapsed().as_millis() as u64,
                "prefetch warm-up stream ended"
            ),
            Ok(Some(Err(error))) => tracing::info!(target: "session", file = %source.file_name, %error, "prefetch could not warm the start"),
            Ok(None) => tracing::info!(target: "session", file = %source.file_name, "prefetch warm-up stopped for playback"),
            Err(_) => tracing::info!(target: "session", file = %source.file_name, "prefetch warm-up timed out"),
        }
    }

    async fn run_prefetch(
        self: &Arc<Self>,
        key: &str,
        request: &CreateSessionRequest,
        resolving: Option<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<(Source, Option<f64>, bool), Failure> {
        let source = self
            .resolve(request, request.media_key.clone(), request.title.clone(), "prefetch")
            .await?;
        if let Some(slot) = self.prefetching.lock().unwrap().get_mut(key) {
            *slot = Some(source.torrent_id);
        }
        drop(resolving);
        tokio::time::timeout(INITIALIZE_TIMEOUT, source.handle.wait_until_initialized())
            .await
            .map_err(|_| Failure::new("metadata_timeout", "The torrent did not start in time."))?
            .map_err(|error| Failure::new("internal", format!("The torrent failed to start: {error:#}")))?;
        let (probe, index, timings) = self.media_info(&source, false).await?;
        tracing::info!(
            target: "session",
            file = %source.file_name,
            probe_ms = timings.probe_ms,
            index_ms = ?timings.index_ms,
            cached = timings.cached,
            "prefetch probe timing"
        );
        let duration = index
            .as_ref()
            .and_then(|index| index.duration_seconds)
            .or(probe.duration_seconds);
        let grid = index.is_none() && !request.native
            && (probe.interlaced || request.transcode_video
                || matches!(choose_mode(&probe, &source.file_name, request.hevc), Ok(Mode::Hls)));
        Ok((source, duration, grid))
    }
}

/// A blocked read can start minutes before playback stops. Allow the
/// last peer to reconnect after the reserve is consumed. Before first
/// media there is no progress clock and the converter timeout suffices.
fn stall_expired(starved: Option<f64>, ready: f64, playing: bool, since_progress: Option<Duration>) -> bool {
    ready < 1.0
        && starved.is_some_and(|seconds| seconds > STALL_FAILURE.as_secs_f64())
        && since_progress.is_none_or(|elapsed| playing && elapsed > STALL_FAILURE)
}

/// A second reader can take half the bandwidth of a shared swarm. A
/// source that only just keeps up needs the whole link until its ending
/// is converted. An idle converter already holding its lead can share.
fn spare_bandwidth(rate: f64, needed: f64, remaining: f64, lead: Option<(f64, Option<f64>)>) -> bool {
    if let Some((ready, starved)) = lead {
        if remaining > 0.0 && ready + 0.1 >= remaining {
            return true;
        }
        if ready < 5.0 || starved.is_some_and(|s| s > 3.0) {
            return false;
        }
        if rate == 0.0 {
            return starved.is_none();
        }
    }
    rate == 0.0 || rate >= 2.0 * needed
}

/// Budget raw bytes relative to the playhead, not the reader: the
/// converter and the HTTP stack can already be minutes ahead of it.
fn playback_reserve(map: &[(f64, u64)], seconds: f64, file_len: u64, piece_bytes: u32) -> std::ops::Range<u64> {
    let piece = u64::from(piece_bytes);
    // The streaming storage falls back to ordinary files below eight slots.
    if piece == 0 || PLAYBACK_WINDOW / piece < 8 {
        return 0..0;
    }
    let Some(first) = map.partition_point(|(time, _)| *time <= seconds).checked_sub(1) else {
        return 0..0;
    };
    let start = map[first].1;
    let end = map.partition_point(|(time, _)| *time < seconds + RESERVE_SECONDS);
    let end = map.get(end).map_or(file_len, |(_, offset)| *offset);
    let budget = RESERVE_BYTES.min(PLAYBACK_WINDOW - 2 * piece);
    let end = end.min(file_len).min(start.saturating_add(budget));
    if start < end { start..end } else { 0..0 }
}

/// A grid remux seeks to the keyframe *before the cell*, even if the
/// playhead has crossed another keyframe since then. It needs the next
/// boundary too, to finish the first segment. Direct and indexed sources
/// can start at the keyframe immediately before the requested position.
fn opening_bytes(map: &[(f64, u64)], seconds: f64, grid: bool) -> Option<std::ops::Range<u64>> {
    let mut seek = seconds;
    let mut until = seconds + OPENING_SECONDS;
    if grid {
        seek = (seconds / GRID_SECONDS).floor() * GRID_SECONDS;
        until = until.max(seek + GRID_SECONDS);
    }
    let from = map.partition_point(|(time, _)| *time <= seek).checked_sub(1)?;
    let start = map[from].1;
    let limit = start.saturating_add(OPENING_MAX_BYTES);
    let end = map[from..]
        .iter()
        .find(|(time, _)| *time >= until)
        .map_or(limit, |(_, offset)| *offset);
    (end > start).then(|| start..end.min(limit))
}

/// Persist only what is already verified. For a grid, the converter
/// publishes a cell when it sees the following fragment, which requires
/// input through one more keyframe. Include the audio interleave margins.
fn resume_bytes(map: &[(f64, u64)], seconds: f64, grid: bool, file_len: u64) -> Option<std::ops::Range<u64>> {
    let opening = opening_bytes(map, seconds, grid)?;
    let start = opening.start.saturating_sub(4 * 1024 * 1024);
    let after = map.partition_point(|(time, _)| *time < seconds + RESUME_SECONDS);
    let end = map.get(after + usize::from(grid)).map_or(file_len, |(_, offset)| *offset);
    let end = end.max(opening.end).saturating_add(8 * 1024 * 1024)
        .min(file_len).min(start.saturating_add(RESUME_MAX_BYTES));
    (end > start).then_some(start..end)
}

/// Which movie-time stretches are on disk, given the torrent's piece bitmap.
/// `map` is `(seconds, file offset)` per keyframe; without one, bytes are
/// spread evenly over the duration (what a browser would guess).
fn available_from_pieces(
    have: &[bool],
    file_offset: u64,
    piece_len: u64,
    file_len: u64,
    duration: f64,
    map: Option<&ByteMap>,
) -> Vec<(f64, f64)> {
    if piece_len == 0 || file_len == 0 || duration <= 0.0 {
        return Vec::new();
    }
    let present = |start: u64, end: u64| -> bool {
        if end <= start {
            return true;
        }
        let first = (file_offset + start) / piece_len;
        let last = (file_offset + end - 1) / piece_len;
        (first..=last).all(|piece| have.get(piece as usize).copied().unwrap_or(false))
    };
    const GRID: u64 = 400;
    let grid: ByteMap;
    let points: &[(f64, u64)] = match map {
        Some(map) if map.len() >= 2 => map,
        _ => {
            grid = (0..GRID)
                .map(|step| (duration * step as f64 / GRID as f64, file_len * step / GRID))
                .collect();
            &grid
        }
    };
    let mut ranges: Vec<(f64, f64)> = Vec::new();
    for (index, &(start_time, start_offset)) in points.iter().enumerate() {
        let (end_time, end_offset) = points.get(index + 1).copied().unwrap_or((duration, file_len));
        // Before the first keyframe: the header and whatever precedes it.
        let (start_time, start_offset) = if index == 0 { (0.0, 0) } else { (start_time, start_offset) };
        let (low, high) = (start_offset.min(end_offset), start_offset.max(end_offset));
        if end_time <= start_time || !present(low, high.min(file_len)) {
            continue;
        }
        match ranges.last_mut() {
            Some(last) if (start_time - last.1).abs() < 0.001 => last.1 = end_time.min(duration),
            _ => ranges.push((start_time, end_time.min(duration))),
        }
    }
    ranges
}

/// With no explicit index, the file matching this episode's SxxEyy among
/// the torrent's files (for a season pack Core already manages).
fn episode_file_index(handle: &ManagedTorrentHandle, media_key: Option<&str>) -> Option<usize> {
    let pattern = regex::Regex::new(&episode_file_regex(media_key)?).ok()?;
    handle
        .with_metadata(|metadata| {
            metadata
                .file_infos
                .iter()
                .enumerate()
                .filter(|(_, file)| pattern.is_match(&file.relative_filename.to_string_lossy()))
                .max_by_key(|(_, file)| file.len)
                .map(|(index, _)| index)
        })
        .ok()
        .flatten()
}

fn pick_file(
    handle: &ManagedTorrentHandle,
    wanted: Option<usize>,
) -> Result<(usize, PathBuf, u64), Failure> {
    let selected: Option<HashSet<usize>> = handle.only_files().map(|files| files.into_iter().collect());
    handle
        .with_metadata(|metadata| {
            let files = &metadata.file_infos;
            if let Some(index) = wanted {
                return files
                    .get(index)
                    .map(|file| (index, file.relative_filename.clone(), file.len));
            }
            files
                .iter()
                .enumerate()
                .filter(|(index, _)| selected.as_ref().is_none_or(|set| set.contains(index)))
                .max_by_key(|(_, file)| file.len)
                .map(|(index, file)| (index, file.relative_filename.clone(), file.len))
        })
        .map_err(|error| Failure::new("internal", format!("{error:#}")))?
        .ok_or_else(|| Failure::new("no_file", "The source does not contain the requested file."))
}

/// Direct play needs a container and codecs every browser decodes. HEVC
/// always goes through the remux: sources often carry the `hev1` tag, which
/// browsers refuse, and the remux rewrites it to `hvc1`.
fn choose_mode(probe: &MediaProbe, file_name: &str, hevc_capable: bool) -> Result<Mode, Failure> {
    let name = file_name.to_ascii_lowercase();
    let format = probe.format_name.as_deref().unwrap_or("");
    let is_mp4 = format.contains("mp4") || format.contains("mov");
    let is_webm = name.ends_with(".webm");
    let video = probe.video_codec.as_deref().unwrap_or("");
    let audio = probe.audio_codec.as_deref();
    let direct_video = match video {
        "h264" => is_mp4,
        "vp8" | "vp9" | "av1" => is_webm,
        _ => false,
    };
    // Browsers can honour the container default over the first track.
    // If the two disagree, explicitly map the selected one in the remux.
    let direct_audio = matches!(audio, None | Some("aac" | "mp3" | "opus" | "vorbis"))
        && probe.audio_is_first()
        && !probe.audio_tracks.iter().skip(1).any(|track| track.default);
    if direct_video && direct_audio {
        return Ok(Mode::Direct);
    }
    match video {
        "h264" => Ok(Mode::Hls),
        "hevc" if hevc_capable => Ok(Mode::Hls),
        "hevc" => Err(Failure::new("unsupported", "This browser cannot play HEVC video.")),
        "" => Err(Failure::new("unsupported", "The source has no video.")),
        other => Err(Failure::new(
            "unsupported",
            format!("Video codec {other} cannot play in the browser."),
        )),
    }
}

/// Builds the segment layout for a session that opens at `opening`, and the
/// source time that becomes playlist zero.
fn plan_for(index: Option<&MkvIndex>, duration: f64, opening: f64) -> (SegmentPlan, f64) {
    match index {
        Some(index) if index.keyframes.len() >= 2 => {
            let origin = index.timeline_origin();
            let keyframes: Vec<f64> = index.keyframes.iter().map(|time| time - origin).collect();
            (SegmentPlan::from_keyframes(&keyframes, duration - origin, opening), origin)
        }
        _ => (SegmentPlan::grid(duration), 0.0),
    }
}

/// `tv:236235:2:1` → filename regex for S02E01 / 2x01. Movies and
/// incomplete keys (`tv:123:-:-`) produce nothing.
pub fn episode_file_regex(media_key: Option<&str>) -> Option<String> {
    let key = media_key?;
    let mut parts = key.split(':');
    let kind = parts.next()?;
    if !kind.eq_ignore_ascii_case("tv") {
        return None;
    }
    let _id = parts.next()?;
    let season: u32 = parts.next()?.parse().ok()?;
    let episode: u32 = parts.next()?.parse().ok()?;
    if season == 0 || episode == 0 {
        return None;
    }
    Some(format!(
        r"(?i)(?:s0*{season}[ ._\-]?e0*{episode}|{season}x0*{episode})(?:\D|$)"
    ))
}

/// Ranged reads through rqbit's stream endpoint (which prioritizes the
/// requested pieces on a cold torrent).
struct HttpSource {
    client: reqwest::Client,
    url: String,
    len: u64,
}

impl ByteSource for HttpSource {
    fn len(&self) -> u64 {
        self.len
    }

    async fn read_at(&self, offset: u64, length: u64) -> Result<Vec<u8>, String> {
        if length == 0 {
            return Ok(Vec::new());
        }
        let end = (offset + length).min(self.len) - 1;
        let response = self
            .client
            .get(&self.url)
            .header(reqwest::header::RANGE, format!("bytes={offset}-{end}"))
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|error| error.to_string())?;
        if !response.status().is_success() {
            return Err(format!("source read failed ({})", response.status()));
        }
        let bytes = response.bytes().await.map_err(|error| error.to_string())?;
        Ok(bytes.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn probe(video: &str, audio: &str, format: &str) -> MediaProbe {
        MediaProbe {
            video_codec: Some(video.into()),
            interlaced: false,
            video_height: Some(1080),
            video_fps: Some(23.976),
            audio_codec: Some(audio.into()),
            audio_stream_index: Some(1),
            audio_tracks: vec![],
            duration_seconds: Some(100.0),
            format_name: Some(format.into()),
            chapters: vec![],
        }
    }

    #[test]
    fn next_episode_yields_to_a_slow_swarm_until_the_current_one_recovers() {
        assert!(!spare_bandwidth(0.09, 0.59, 179.0, Some((91.0, None))));
        assert!(!spare_bandwidth(0.0, 0.59, 120.0, Some((55.0, Some(40.0)))));
        assert!(!spare_bandwidth(0.0, 0.59, 120.0, Some((24.0, Some(0.5)))));
        assert!(!spare_bandwidth(2.0, 0.59, 90.0, Some((2.0, Some(0.0)))));
        assert!(!spare_bandwidth(0.64, 0.59, 166.0, Some((30.0, Some(0.0)))));
        assert!(spare_bandwidth(3.46, 0.59, 109.0, Some((99.7, Some(0.0)))));
        assert!(spare_bandwidth(0.0, 0.59, 160.0, Some((95.0, None))));
        assert!(spare_bandwidth(0.09, 0.59, 50.0, Some((50.0, None))));
        assert!(!spare_bandwidth(0.09, 0.59, 120.0, None));
        assert!(spare_bandwidth(1.2, 0.59, 120.0, None));
    }

    #[test]
    fn grid_resume_includes_the_converter_seek_and_closing_keyframe() {
        const MIB: u64 = 1024 * 1024;
        // A seek to 38:08 starts cell 228 at 38:00. The first keyframe
        // *after* the boundary is already too late for the input seek.
        let map = vec![
            (2278.0, MIB),
            (2282.0, 5 * MIB),
            (2286.0, 9 * MIB),
            (2290.0, 13 * MIB),
            (2294.0, 17 * MIB),
        ];
        assert_eq!(opening_bytes(&map, 2287.976, true), Some(MIB..17 * MIB));
        assert_eq!(opening_bytes(&map, 2280.1, true), Some(MIB..13 * MIB));
        assert_eq!(opening_bytes(&map, 2287.976, false), Some(9 * MIB..17 * MIB));
        assert_eq!(opening_bytes(&map, 2277.0, true), None);
        assert_eq!(opening_bytes(&map, 2299.0, true), Some(13 * MIB..13 * MIB + OPENING_MAX_BYTES));
    }

    #[test]
    fn saving_a_resume_has_room_for_reconnection_but_never_grows_the_title_warm_up() {
        const MIB: u64 = 1024 * 1024;
        let map: ByteMap = (0..=26).map(|i| (i as f64 * 10.0 + 0.1, i * 10 * MIB)).collect();
        // Just two seconds left in the first grid cell. Retaining only
        // that cell makes a fast first frame followed by another wait.
        let saved = resume_bytes(&map, 128.0, true, 270 * MIB).unwrap();
        assert_eq!(saved.start, 106 * MIB);
        assert_eq!(saved.end - saved.start, RESUME_MAX_BYTES);
        assert_eq!(opening_bytes(&map, 128.0, true), Some(110 * MIB..134 * MIB));
        assert_eq!(resume_bytes(&map, 250.0, true, 270 * MIB).unwrap().end, 270 * MIB);
        assert_eq!(resume_bytes(&map, 250.0, true, 210 * MIB), None);
    }

    #[test]
    fn an_early_blocked_read_does_not_spend_the_viewers_reconnect_time() {
        let recent = Some(Duration::from_secs(30));
        let stopped = Some(Duration::from_secs(121));
        assert!(!stall_expired(Some(240.0), 0.13, true, recent));
        assert!(!stall_expired(Some(240.0), 0.13, false, stopped));
        assert!(!stall_expired(Some(240.0), 16.0, true, stopped));
        assert!(!stall_expired(None, 0.0, true, stopped));
        assert!(!stall_expired(Some(5.0), 0.0, true, stopped));
        assert!(stall_expired(Some(240.0), 0.13, true, stopped));
        assert!(stall_expired(Some(121.0), 0.0, false, None));
    }

    #[test]
    fn playback_reserve_respects_time_bytes_and_end_of_file() {
        const MIB: u64 = 1024 * 1024;
        const PIECE: u32 = 16 * 1024 * 1024;
        let map: ByteMap = (0..=200).map(|i| (i as f64 * 5.0, i * 2 * MIB)).collect();
        assert_eq!(playback_reserve(&map, 20.0, 400 * MIB, PIECE), 8 * MIB..116 * MIB);
        assert_eq!(playback_reserve(&map, 998.0, 400 * MIB, PIECE), 398 * MIB..400 * MIB);
        let high_rate: ByteMap = (0..=200).map(|i| (i as f64, i * 3 * MIB)).collect();
        assert_eq!(playback_reserve(&high_rate, 11.5, 600 * MIB, PIECE), 33 * MIB..193 * MIB);
        assert_eq!(playback_reserve(&high_rate, 0.0, 600 * MIB, 24 << 20), 0..144 * MIB);
        assert!(playback_reserve(&high_rate, 0.0, 600 * MIB, 32 << 20).is_empty());
        assert!(playback_reserve(&map, 998.0, 200 * MIB, PIECE).is_empty());
        assert!(playback_reserve(&[], 0.0, 300 * MIB, PIECE).is_empty());
    }

    #[test]
    fn episode_regex_matches_tv_keys_only() {
        assert!(episode_file_regex(None).is_none());
        assert!(episode_file_regex(Some("movie:550:-:-")).is_none());
        assert!(episode_file_regex(Some("tv:236235:-:-")).is_none());
        let regex = episode_file_regex(Some("tv:236235:2:1")).expect("tv episode");
        assert!(regex.contains("s0*2"));
        assert!(regex.contains("e0*1"));
        assert!(regex.contains("2x0*1"));
    }

    #[test]
    fn mp4_with_browser_codecs_plays_directly() {
        let mode = choose_mode(&probe("h264", "aac", "mov,mp4,m4a,3gp,3g2,mj2"), "a.mp4", false).unwrap();
        assert_eq!(mode, Mode::Direct);
    }

    #[test]
    fn mp4_playing_its_second_audio_track_is_remuxed() {
        let mut dual = probe("h264", "aac", "mov,mp4,m4a,3gp,3g2,mj2");
        dual.audio_tracks = vec![
            AudioTrack {
                index: 1,
                codec: Some("aac".into()),
                language: Some("de".into()),
                default: true,
                auxiliary: false,
            },
            AudioTrack {
                index: 2,
                codec: Some("aac".into()),
                language: Some("en".into()),
                default: false,
                auxiliary: false,
            },
        ];
        let original = dual.clone().with_audio_language(Some("de"), None);
        assert_eq!(choose_mode(&original, "a.mp4", false).unwrap(), Mode::Direct);
        dual.audio_tracks[0].default = false;
        dual.audio_tracks[1].default = true;
        let original = dual.clone().with_audio_language(Some("de"), None);
        assert_eq!(choose_mode(&original, "a.mp4", false).unwrap(), Mode::Hls);
        let dub = dual.with_audio_language(Some("en"), None);
        assert_eq!(choose_mode(&dub, "a.mp4", false).unwrap(), Mode::Hls);
    }

    #[test]
    fn mp4_with_dolby_audio_is_remuxed() {
        let mode = choose_mode(&probe("h264", "eac3", "mov,mp4,m4a,3gp,3g2,mj2"), "a.mp4", false).unwrap();
        assert_eq!(mode, Mode::Hls);
    }

    #[test]
    fn hevc_needs_browser_support() {
        assert_eq!(choose_mode(&probe("hevc", "aac", "matroska,webm"), "a.mkv", true).unwrap(), Mode::Hls);
        assert!(choose_mode(&probe("hevc", "aac", "matroska,webm"), "a.mkv", false).is_err());
        assert!(choose_mode(&probe("av1", "aac", "matroska,webm"), "a.mkv", true).is_err());
    }

    #[test]
    fn download_bar_follows_the_file_index_not_a_constant_bitrate() {
        // 4 pieces of 100 bytes; the first half of the movie is dense
        // (bytes 0..300) and the second half sparse (300..400).
        let map: ByteMap = vec![(0.0, 0), (25.0, 150), (50.0, 300), (75.0, 350)];
        // Only the last piece is on disk: the final half of the movie.
        let have = [false, false, false, true];
        let ranges = available_from_pieces(&have, 0, 100, 400, 100.0, Some(&map));
        assert_eq!(ranges, vec![(50.0, 100.0)]);
        // A constant-bitrate guess would call that the last quarter.
        let guessed = available_from_pieces(&have, 0, 100, 400, 100.0, None);
        assert_eq!(guessed.first().map(|range| range.0), Some(75.0));
    }

    #[test]
    fn a_file_inside_a_pack_uses_its_own_pieces() {
        let map: ByteMap = vec![(0.0, 0), (50.0, 100)];
        // The file starts at torrent offset 200: pieces 2 and 3.
        let have = [false, false, true, false];
        let ranges = available_from_pieces(&have, 200, 100, 200, 100.0, Some(&map));
        assert_eq!(ranges, vec![(0.0, 50.0)]);
    }

    #[test]
    fn late_starting_sources_are_rebased() {
        let index = MkvIndex {
            duration_seconds: Some(100.0),
            video_codec_id: None,
            keyframes: vec![10.0, 16.0, 22.5, 30.0],
            byte_map: vec![],
            video_end: None,
            subtitle_tracks: Vec::new(),
            timestamp_scale: 0.001,
        };
        let (plan, origin) = plan_for(Some(&index), 110.0, 0.0);
        assert_eq!(origin, 10.0);
        assert_eq!(plan.start(1), 6.0);
    }

    /// Play on a title page closes its preview, and the preview's delayed
    /// pause fired while the full player's session on the same torrent was
    /// still resolving: every peer dropped and startup took 80 s
    /// (It Happened One Night, 2026-11-04). A resolving session already
    /// wants the torrent its magnet names.
    #[tokio::test]
    async fn a_resolving_session_keeps_its_torrent_live() {
        let root = std::env::temp_dir().join(format!("cubo-resolving-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let store = CoreStore::load(root.join("state.json")).await.unwrap();
        let manager = SessionManager::for_tests(&root, Arc::new(TranscodeManager::new()), store).await;
        let hash = "dd6623eaab97e1a784ea43095a922057a89e7439";
        // The current-thread test runtime does not run the startup task
        // until this test yields, so the session is still resolving below.
        let session = manager.create(CreateSessionRequest {
            magnet: format!("magnet:?xt=urn:btih:{hash}"),
            media_key: Some("movie:3078:-:-".into()),
            title: None,
            file_index: Some(0),
            resume_seconds: None,
            next_for_session: None,
            hevc: false,
            audio_language: None,
            original_language: None,
            transcode_video: false,
            native: false,
            peers: Vec::new(),
            skip_index: false,
        });
        assert!(session.is_live());
        assert!(session.info_hash().is_none());
        assert!(manager.live_info_hashes().contains(hash));
        assert!(manager.open_info_hashes().contains(hash));
        assert!(manager.file_wanted(hash, 0));
        assert!(!manager.file_wanted(hash, 1));

        manager.close(&session.id, "test").await;
        assert!(!manager.live_info_hashes().contains(hash));
        assert!(!manager.file_wanted(hash, 0));
        let _ = std::fs::remove_dir_all(&root);
    }
}
