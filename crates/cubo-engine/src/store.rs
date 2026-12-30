use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;

const DEFAULT_CACHE_BYTES: u64 = 1024 * 1024 * 1024;

/// Playback progress ticks arrive every few seconds; the state file is
/// rewritten at most this often, with a trailing flush for the final tick.
const PERSIST_MIN_INTERVAL_MS: u64 = 3_000;
/// Seconds an earlier episode must actually play in one sitting before it
/// takes a show back from the later episode the viewer is on.
const EPISODE_TAKEOVER_SECONDS: f64 = 60.0;

#[derive(Clone)]
pub struct CoreStore {
    path: PathBuf,
    data: std::sync::Arc<Mutex<CoreData>>,
    /// Set when in-memory changes have not reached disk yet.
    dirty: std::sync::Arc<AtomicBool>,
    last_persist_ms: std::sync::Arc<AtomicU64>,
    flush_scheduled: std::sync::Arc<AtomicBool>,
    /// Serializes state-file writes so concurrent flushes cannot interleave.
    persist_lock: std::sync::Arc<Mutex<()>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LibraryItem {
    pub key: String,
    pub media_id: u64,
    pub media_type: String,
    pub imdb_id: Option<String>,
    pub title: String,
    pub subtitle: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    #[serde(default)]
    pub logo_path: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub position_seconds: f64,
    pub duration_seconds: f64,
    pub progress: f64,
    pub completed: bool,
    pub last_watched_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_updated_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_device_id: Option<String>,
    pub watch_href: String,
    pub detail_href: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchLaterItem {
    pub key: String,
    pub media_id: u64,
    pub media_type: String,
    pub imdb_id: Option<String>,
    pub title: String,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub watch_href: String,
    pub detail_href: String,
    pub saved_at: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchAnalytics {
    pub total_watch_seconds: f64,
    pub play_sessions: u64,
    pub titles_started: u64,
    pub titles_completed: u64,
    pub last_watched_at: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CachePreferences {
    pub max_bytes: u64,
    /// Absolute path of the torrent download folder. `None` means the
    /// process default (next to this state file, `downloads/`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
}

impl Default for CachePreferences {
    fn default() -> Self {
        Self {
            max_bytes: DEFAULT_CACHE_BYTES,
            directory: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CacheEntry {
    pub torrent_id: Option<u64>,
    pub info_hash: String,
    pub media_key: Option<String>,
    pub title: Option<String>,
    /// Absolute paths of the downloaded files. The torrent engine forgets its
    /// torrents on restart, so deletion must be able to work straight against
    /// the filesystem.
    #[serde(default)]
    pub files: Vec<String>,
    pub last_accessed_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleSyncRecord {
    pub track_id: String,
    pub offset_seconds: f64,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreData {
    #[serde(default = "state_version")]
    pub version: u32,
    #[serde(default)]
    pub history: Vec<LibraryItem>,
    /// Type + TMDB id, never an episode key. Hiding a card is independent
    /// of watch progress, the schedule, and the recommendation history.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub hidden_continue_watching: BTreeSet<String>,
    #[serde(default)]
    pub watch_later: Vec<WatchLaterItem>,
    #[serde(default)]
    pub analytics: WatchAnalytics,
    #[serde(default)]
    pub cache: CachePreferences,
    #[serde(default)]
    pub cache_entries: Vec<CacheEntry>,
    #[serde(default)]
    pub subtitle_syncs: std::collections::HashMap<String, SubtitleSyncRecord>,
}

impl Default for CoreData {
    fn default() -> Self {
        Self {
            version: state_version(),
            history: Vec::new(),
            hidden_continue_watching: BTreeSet::new(),
            watch_later: Vec::new(),
            analytics: WatchAnalytics::default(),
            cache: CachePreferences::default(),
            cache_entries: Vec::new(),
            subtitle_syncs: std::collections::HashMap::new(),
        }
    }
}

/// Cache maintenance never needs to clone watch history or saved titles.
pub struct CacheSnapshot {
    pub cache: CachePreferences,
    pub cache_entries: Vec<CacheEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaybackUpdate {
    pub key: String,
    pub media_id: u64,
    pub media_type: String,
    pub imdb_id: Option<String>,
    pub title: String,
    pub subtitle: Option<String>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    #[serde(default)]
    pub logo_path: Option<String>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub position_seconds: f64,
    pub duration_seconds: f64,
    #[serde(default)]
    pub watched_delta_seconds: f64,
    /// Seconds played since the client opened this episode. Absent from
    /// legacy clients, whose updates always count as the show's progress.
    #[serde(default)]
    pub session_watch_seconds: Option<f64>,
    #[serde(default)]
    pub progress_updated_at: Option<u64>,
    #[serde(default)]
    pub progress_device_id: Option<String>,
    #[serde(default)]
    pub session_started: bool,
    pub watch_href: String,
    pub detail_href: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchLaterUpdate {
    pub saved: bool,
    pub item: WatchLaterItem,
}

impl CoreStore {
    pub async fn load(path: PathBuf) -> Result<Self, String> {
        let data = match tokio::fs::read(&path).await {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|error| format!("invalid Cubo state file: {error}"))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => CoreData::default(),
            Err(error) => return Err(format!("could not read Cubo state: {error}")),
        };

        Ok(Self {
            path,
            data: std::sync::Arc::new(Mutex::new(data)),
            dirty: std::sync::Arc::new(AtomicBool::new(false)),
            last_persist_ms: std::sync::Arc::new(AtomicU64::new(0)),
            flush_scheduled: std::sync::Arc::new(AtomicBool::new(false)),
            persist_lock: std::sync::Arc::new(Mutex::new(())),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn snapshot(&self) -> CoreData {
        self.data.lock().await.clone()
    }

    pub async fn cache_snapshot(&self) -> CacheSnapshot {
        let data = self.data.lock().await;
        CacheSnapshot {
            cache: data.cache.clone(),
            cache_entries: data.cache_entries.clone(),
        }
    }

    pub async fn save_subtitle_sync(
        &self,
        key: String,
        track_id: String,
        offset_seconds: f64,
    ) -> Result<(), String> {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        data.subtitle_syncs.insert(
            key,
            SubtitleSyncRecord {
                track_id,
                offset_seconds,
                updated_at: now_millis(),
            },
        );
        if data.subtitle_syncs.len() > 200 {
            let excess = data.subtitle_syncs.len() - 200;
            let mut oldest: Vec<(u64, String)> = data
                .subtitle_syncs
                .iter()
                .map(|(key, record)| (record.updated_at, key.clone()))
                .collect();
            oldest.sort_by_key(|(updated_at, _)| *updated_at);
            for (_, key) in oldest.into_iter().take(excess) {
                data.subtitle_syncs.remove(&key);
            }
        }
        self.persist_locked(data).await
    }

    pub async fn get_subtitle_sync(&self, key: &str) -> Option<SubtitleSyncRecord> {
        self.data.lock().await.subtitle_syncs.get(key).cloned()
    }

    /// Progress ticks arrive every ~10 s during playback, so this stays
    /// lean: one pass over history and no snapshot in the response.
    pub async fn record_playback(&self, update: PlaybackUpdate) -> Result<(), String> {
        let mut data = self.data.lock().await;
        let now = now_millis();
        // HTTP arrival order is not playback order: an old tab's keepalive
        // POST may arrive after a refresh or a newer backward seek. Only
        // compare observation clocks from the same browser/device.
        if let Some(incoming) = update.progress_updated_at {
            if data
                .history
                .iter()
                .find(|entry| {
                    entry.key == update.key && entry.progress_device_id == update.progress_device_id
                })
                .and_then(|entry| entry.progress_updated_at)
                .is_some_and(|saved| incoming < saved)
            {
                return Ok(());
            }
        }
        let progress = if update.duration_seconds > 0.0 {
            (update.position_seconds / update.duration_seconds).clamp(0.0, 1.0)
        } else {
            0.0
        };
        // Keep genuinely unfinished titles available, including long endings.
        let completed =
            progress >= 0.98 && update.duration_seconds - update.position_seconds <= 60.0;
        let last_watched_at = held_back_recency(&data.history, &update).unwrap_or(now);
        // A new playback session brings a hidden card back. Late progress
        // ticks from an already-open player must not undo a dismissal.
        if update.session_started {
            data.hidden_continue_watching
                .remove(&format!("{}:{}", update.media_type, update.media_id));
        }

        let item = LibraryItem {
            key: update.key.clone(),
            media_id: update.media_id,
            media_type: update.media_type,
            imdb_id: update.imdb_id,
            title: update.title,
            subtitle: update.subtitle,
            poster_path: update.poster_path,
            backdrop_path: update.backdrop_path,
            logo_path: update.logo_path,
            season: update.season,
            episode: update.episode,
            position_seconds: update.position_seconds.max(0.0),
            duration_seconds: update.duration_seconds.max(0.0),
            progress,
            completed,
            last_watched_at,
            progress_updated_at: update.progress_updated_at,
            progress_device_id: update.progress_device_id,
            watch_href: update.watch_href,
            detail_href: update.detail_href,
        };

        let existing = data
            .history
            .iter_mut()
            .find(|entry| entry.key == update.key);
        let new_title = existing.is_none();
        let was_completed = existing.as_ref().is_some_and(|entry| entry.completed);
        match existing {
            Some(entry) => *entry = item,
            None => data.history.push(item),
        }
        data.history
            .sort_by_key(|entry| std::cmp::Reverse(entry.last_watched_at));

        data.analytics.total_watch_seconds += update.watched_delta_seconds.clamp(0.0, 120.0);
        if update.session_started {
            data.analytics.play_sessions += 1;
        }
        if new_title {
            data.analytics.titles_started += 1;
        }
        if completed && !was_completed {
            data.analytics.titles_completed += 1;
        }
        data.analytics.last_watched_at = Some(now);

        drop(data);
        self.persist_throttled().await
    }

    pub async fn set_continue_watching(&self, key: &str, visible: bool) -> Result<CoreData, String> {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        let title = data
            .history
            .iter()
            .find(|item| item.key == key)
            .map(|item| format!("{}:{}", item.media_type, item.media_id));
        let Some(title) = title else {
            return Ok(data.clone());
        };
        // Keep a failed save invisible to subsequent library reads. This
        // infrequent change commits just the flags after the rename.
        let mut snapshot = data.clone();
        let changed = if visible {
            snapshot.hidden_continue_watching.remove(&title)
        } else {
            snapshot.hidden_continue_watching.insert(title)
        };
        if changed {
            let bytes = serde_json::to_vec(&snapshot)
                .map_err(|error| format!("could not encode Cubo state: {error}"))?;
            self.write_state(bytes).await?;
            data.hidden_continue_watching.clone_from(&snapshot.hidden_continue_watching);
        }
        Ok(snapshot)
    }

    pub async fn update_watch_later(&self, update: WatchLaterUpdate) -> Result<CoreData, String> {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        data.watch_later.retain(|item| item.key != update.item.key);
        if update.saved {
            let mut item = update.item;
            item.saved_at = now_millis();
            data.watch_later.insert(0, item);
        }
        let snapshot = data.clone();
        self.persist_locked(data).await?;
        Ok(snapshot)
    }

    pub async fn update_cache_limit(&self, max_bytes: u64) -> Result<CoreData, String> {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        data.cache.max_bytes = max_bytes.clamp(1024 * 1024 * 1024, 1024 * 1024 * 1024 * 1024);
        let snapshot = data.clone();
        self.persist_locked(data).await?;
        Ok(snapshot)
    }

    /// Sets a budget below the UI minimum so tests can create cache pressure
    /// with small fixtures.
    #[cfg(test)]
    pub async fn set_cache_limit_unclamped(&self, max_bytes: u64) {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        data.cache.max_bytes = max_bytes;
        let _ = self.persist_locked(data).await;
    }

    pub async fn update_cache_directory(&self, directory: PathBuf) -> Result<CoreData, String> {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        data.cache.directory = Some(directory.to_string_lossy().into_owned());
        let snapshot = data.clone();
        self.persist_locked(data).await?;
        Ok(snapshot)
    }

    pub async fn reset_cache_directory(&self) -> Result<CoreData, String> {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        data.cache.directory = None;
        let snapshot = data.clone();
        self.persist_locked(data).await?;
        Ok(snapshot)
    }

    pub async fn touch_cache(
        &self,
        torrent_id: Option<u64>,
        info_hash: String,
        media_key: Option<String>,
        title: Option<String>,
        files: Vec<String>,
    ) -> Result<(), String> {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        let now = now_millis();
        if let Some(entry) = data
            .cache_entries
            .iter_mut()
            .find(|entry| entry.info_hash == info_hash)
        {
            entry.torrent_id = torrent_id.or(entry.torrent_id);
            entry.media_key = media_key.or_else(|| entry.media_key.clone());
            entry.title = title.or_else(|| entry.title.clone());
            // A season pack reopened for another episode adds that file;
            // eviction must still remove every episode it downloaded.
            for file in files {
                if !entry.files.contains(&file) {
                    entry.files.push(file);
                }
            }
            entry.last_accessed_at = now;
        } else {
            data.cache_entries.push(CacheEntry {
                torrent_id,
                info_hash,
                media_key,
                title,
                files,
                last_accessed_at: now,
            });
        }
        self.persist_locked(data).await
    }

    pub async fn remove_cache_entry(&self, id_or_hash: &str) -> Result<(), String> {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        data.cache_entries.retain(|entry| {
            entry.info_hash != id_or_hash
                && entry.torrent_id.map(|id| id.to_string()).as_deref() != Some(id_or_hash)
        });
        self.persist_locked(data).await
    }

    /// The torrent engine no longer manages this source; its files stay.
    pub async fn forget_torrent_id(&self, info_hash: &str) -> Result<(), String> {
        {
            let mut data = self.data.lock().await;
            for entry in data
                .cache_entries
                .iter_mut()
                .filter(|entry| entry.info_hash == info_hash)
            {
                entry.torrent_id = None;
            }
        }
        // IDs are process-local and cleared on every restart. Releasing
        // many idle torrents needs only one trailing state-file write.
        self.persist_throttled().await
    }

    /// After a restart: torrent ids belonged to the previous process, so
    /// entries fall back to their info hash; entries whose files are all
    /// gone are dropped.
    pub async fn reconcile_cache_entries_after_restart(&self) -> Result<(), String> {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        data.cache_entries.retain(|entry| {
            entry
                .files
                .iter()
                .any(|file| std::path::Path::new(file).exists())
        });
        for entry in data.cache_entries.iter_mut() {
            entry.torrent_id = None;
        }
        self.persist_locked(data).await
    }

    pub async fn clear_cache_entries(&self) -> Result<(), String> {
        let _writer = self.persist_lock.lock().await;
        let mut data = self.data.lock().await;
        data.cache_entries.clear();
        self.persist_locked(data).await
    }

    /// Persists at most once per [`PERSIST_MIN_INTERVAL_MS`]; ticks in between
    /// only mark the state dirty and schedule one trailing flush, so a burst
    /// of progress updates costs a single write.
    async fn persist_throttled(&self) -> Result<(), String> {
        let now = now_millis();
        let last = self.last_persist_ms.load(Ordering::Relaxed);
        if now.saturating_sub(last) >= PERSIST_MIN_INTERVAL_MS
            && self
                .last_persist_ms
                .compare_exchange(last, now, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        {
            return self.persist_now().await;
        }

        self.dirty.store(true, Ordering::Release);
        if self.flush_scheduled.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let store = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(PERSIST_MIN_INTERVAL_MS)).await;
            store.flush_scheduled.store(false, Ordering::Release);
            if !store.dirty.swap(false, Ordering::AcqRel) {
                return;
            }
            store.last_persist_ms.store(now_millis(), Ordering::Release);
            if let Err(error) = store.persist_now().await {
                eprintln!("Cubo could not save state: {error}");
            }
        });
        Ok(())
    }

    async fn persist_now(&self) -> Result<(), String> {
        let _guard = self.persist_lock.lock().await;
        let data = self.data.lock().await;
        self.persist_locked(data).await
    }

    async fn persist_locked(
        &self,
        data: tokio::sync::MutexGuard<'_, CoreData>,
    ) -> Result<(), String> {
        let bytes = serde_json::to_vec(&*data)
            .map_err(|error| format!("could not encode Cubo state: {error}"))?;
        // Callers hold persist_lock through the rename, but readers need not
        // wait for disk I/O once the state has been serialized.
        drop(data);
        self.write_state(bytes).await
    }

    async fn write_state(&self, bytes: Vec<u8>) -> Result<(), String> {
        let temporary = self.path.with_extension("json.tmp");
        tokio::fs::write(&temporary, bytes)
            .await
            .map_err(|error| format!("could not write Cubo state: {error}"))?;
        tokio::fs::rename(&temporary, &self.path)
            .await
            .map_err(|error| format!("could not save Cubo state: {error}"))
    }
}

fn state_version() -> u32 {
    1
}

pub(crate) fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// The show's current episode is its most recently watched row. Briefly
/// reopening an earlier one (a stale tab on another device, a refresh, an
/// immediate back) saves that episode's playhead but must not take the show
/// over from the later episode being watched. Returns the recency to keep
/// instead of now, until the earlier episode has really been played.
fn held_back_recency(history: &[LibraryItem], update: &PlaybackUpdate) -> Option<u64> {
    if update.session_watch_seconds? >= EPISODE_TAKEOVER_SECONDS {
        return None;
    }
    let opened = (update.season?, update.episode?);
    let current = history
        .iter()
        .filter(|entry| entry.media_type == update.media_type && entry.media_id == update.media_id)
        .max_by_key(|entry| entry.last_watched_at)?;
    if current.key == update.key || (current.season?, current.episode?) <= opened {
        return None;
    }
    Some(
        history
            .iter()
            .find(|entry| entry.key == update.key)
            .map(|entry| entry.last_watched_at)
            .unwrap_or_else(|| current.last_watched_at.saturating_sub(1)),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_store() -> (CoreStore, PathBuf) {
        let directory = std::env::temp_dir().join(format!("cubo-store-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&directory).await.unwrap();
        let store = CoreStore::load(directory.join("state.json")).await.unwrap();
        (store, directory)
    }

    fn playback(position: f64, observed: u64) -> PlaybackUpdate {
        serde_json::from_value(serde_json::json!({
            "key": "movie:42", "mediaId": 42, "mediaType": "movie",
            "title": "Movie", "positionSeconds": position, "durationSeconds": 3600,
            "progressUpdatedAt": observed, "watchedDeltaSeconds": 5,
            "watchHref": "/watch/movie/42", "detailHref": "/movie/42"
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn completion_keeps_long_endings_available_and_accepts_legacy_credits() {
        let (store, directory) = test_store().await;
        store.record_playback(playback(3240.0, 100)).await.unwrap();
        assert!(!store.snapshot().await.history[0].completed);
        store.record_playback(playback(3530.0, 200)).await.unwrap();
        assert!(!store.snapshot().await.history[0].completed);
        let update = serde_json::from_value(serde_json::json!({
            "key": "movie:42", "mediaId": 42, "mediaType": "movie",
            "title": "Movie", "positionSeconds": 3550, "durationSeconds": 3600,
            "progressUpdatedAt": 300, "creditsStartSeconds": 3240,
            "watchHref": "/watch/movie/42", "detailHref": "/movie/42"
        }))
        .unwrap();
        store.record_playback(update).await.unwrap();
        let snapshot = store.snapshot().await;
        assert!(snapshot.history[0].completed);
        assert!(serde_json::to_value(&snapshot.history[0])
            .unwrap()
            .get("creditsStartSeconds")
            .is_none());
        // An intentional rewind makes the title resumable again.
        store.record_playback(playback(120.0, 400)).await.unwrap();
        assert!(!store.snapshot().await.history[0].completed);
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn delayed_progress_cannot_undo_a_newer_backward_seek() {
        let (store, directory) = test_store().await;
        store.record_playback(playback(1800.0, 100)).await.unwrap();
        store.record_playback(playback(600.0, 300)).await.unwrap();
        // Old page's final request arrives last, after the user sought back.
        store.record_playback(playback(1810.0, 200)).await.unwrap();
        store.persist_now().await.unwrap();
        let loaded = CoreStore::load(store.path.clone()).await.unwrap();
        let snapshot = loaded.snapshot().await;
        assert_eq!(snapshot.history[0].position_seconds, 600.0);
        assert_eq!(snapshot.history[0].progress_updated_at, Some(300));
        assert_eq!(snapshot.analytics.total_watch_seconds, 10.0);
        // Newer progress is accepted even when it moves further backwards.
        loaded.record_playback(playback(120.0, 400)).await.unwrap();
        assert_eq!(loaded.snapshot().await.history[0].position_seconds, 120.0);
        // The runtime cancels pending throttled tasks when this test ends.
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn different_device_clocks_do_not_block_progress() {
        let (store, directory) = test_store().await;
        let mut first = playback(1800.0, 9000);
        first.progress_device_id = Some("laptop".into());
        store.record_playback(first).await.unwrap();
        let mut second = playback(600.0, 1000);
        second.progress_device_id = Some("phone".into());
        store.record_playback(second).await.unwrap();
        assert_eq!(store.snapshot().await.history[0].position_seconds, 600.0);
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    fn episode(episode: u32, position: f64, session_watch_seconds: Option<f64>) -> PlaybackUpdate {
        serde_json::from_value(serde_json::json!({
            "key": format!("tv:7:1:{episode}"), "mediaId": 7, "mediaType": "tv",
            "title": "Show", "season": 1, "episode": episode,
            "positionSeconds": position, "durationSeconds": 3600,
            "sessionWatchSeconds": session_watch_seconds,
            "watchHref": "/watch/tv/7", "detailHref": "/tv/7"
        }))
        .unwrap()
    }

    fn current_episode(snapshot: &CoreData) -> Option<u32> {
        snapshot
            .history
            .iter()
            .filter(|entry| entry.media_id == 7)
            .max_by_key(|entry| entry.last_watched_at)
            .and_then(|entry| entry.episode)
    }

    #[tokio::test]
    async fn hiding_a_show_only_changes_its_visibility_and_undo_survives_restart() {
        let (store, directory) = test_store().await;
        store.record_playback(episode(1, 3600.0, Some(3600.0))).await.unwrap();
        store.record_playback(episode(2, 700.0, Some(700.0))).await.unwrap();
        let mut movie = playback(90.0, 100);
        movie.media_id = 7;
        movie.key = "movie:7:-:-".into();
        store.record_playback(movie).await.unwrap();
        let before = serde_json::to_value(store.snapshot().await).unwrap();
        assert!(before.get("hiddenContinueWatching").is_none());
        store.set_continue_watching("tv:7:1:2", false).await.unwrap();
        let loaded = CoreStore::load(store.path.clone()).await.unwrap();
        let mut hidden = serde_json::to_value(loaded.snapshot().await).unwrap();
        assert_eq!(hidden.as_object_mut().unwrap().remove("hiddenContinueWatching"), Some(serde_json::json!(["tv:7"])));
        assert_eq!(hidden, before);
        loaded.set_continue_watching("tv:7:1:1", true).await.unwrap();
        let restored = CoreStore::load(store.path.clone()).await.unwrap();
        assert_eq!(serde_json::to_value(restored.snapshot().await).unwrap(), before);
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_hide_preserves_the_card_and_can_be_retried() {
        let (store, directory) = test_store().await;
        store.record_playback(playback(120.0, 1)).await.unwrap();
        let temporary = store.path.with_extension("json.tmp");
        tokio::fs::create_dir(&temporary).await.unwrap();
        assert!(store.set_continue_watching("movie:42", false).await.is_err());
        assert!(store.snapshot().await.hidden_continue_watching.is_empty());
        tokio::fs::remove_dir(temporary).await.unwrap();
        let saved = store.set_continue_watching("movie:42", false).await.unwrap();
        assert!(saved.hidden_continue_watching.contains("movie:42"));
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn recording_later_episodes_preserves_the_entire_hidden_history() {
        let (store, directory) = test_store().await;
        store.record_playback(playback(120.0, 1)).await.unwrap();
        store.set_continue_watching("movie:42", false).await.unwrap();
        for number in 1..=501 {
            store.record_playback(episode(number, 3599.0, None)).await.unwrap();
        }
        let snapshot = store.set_continue_watching("movie:42", true).await.unwrap();
        assert_eq!(snapshot.history.len(), 502);
        let loaded = CoreStore::load(store.path.clone()).await.unwrap();
        assert_eq!(loaded.snapshot().await.history.len(), 502);
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn hidden_titles_return_only_on_a_new_accepted_playback_session() {
        let (store, directory) = test_store().await;
        store.record_playback(playback(100.0, 100)).await.unwrap();
        store.set_continue_watching("movie:42", false).await.unwrap();
        store.record_playback(playback(110.0, 110)).await.unwrap();
        let mut stale = playback(10.0, 90);
        stale.session_started = true;
        store.record_playback(stale).await.unwrap();
        assert!(store.snapshot().await.hidden_continue_watching.contains("movie:42"));
        let mut resume = playback(115.0, 120);
        resume.session_started = true;
        store.record_playback(resume).await.unwrap();
        assert!(store.snapshot().await.hidden_continue_watching.is_empty());
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn briefly_reopening_an_earlier_episode_keeps_the_show_on_the_later_one() {
        let (store, directory) = test_store().await;
        store.record_playback(episode(3, 3300.0, Some(900.0))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        store.record_playback(episode(4, 1000.0, Some(900.0))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;

        // Another device opens episode 3 and backs out after two seconds;
        // a never-watched episode 1 is opened just as briefly.
        store.record_playback(episode(3, 3302.0, Some(2.0))).await.unwrap();
        store.record_playback(episode(1, 2.0, Some(2.0))).await.unwrap();
        let snapshot = store.snapshot().await;
        assert_eq!(current_episode(&snapshot), Some(4));
        let reopened = snapshot.history.iter().find(|entry| entry.key == "tv:7:1:3").unwrap();
        assert_eq!(reopened.position_seconds, 3302.0);

        // Watching it for real makes it the show's episode again.
        tokio::time::sleep(Duration::from_millis(5)).await;
        store.record_playback(episode(3, 3400.0, Some(90.0))).await.unwrap();
        assert_eq!(current_episode(&store.snapshot().await), Some(3));
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn later_episodes_and_legacy_clients_take_over_immediately() {
        let (store, directory) = test_store().await;
        store.record_playback(episode(4, 1000.0, Some(900.0))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(5)).await;
        store.record_playback(episode(5, 3.0, Some(2.0))).await.unwrap();
        assert_eq!(current_episode(&store.snapshot().await), Some(5));
        tokio::time::sleep(Duration::from_millis(5)).await;
        store.record_playback(episode(2, 10.0, None)).await.unwrap();
        assert_eq!(current_episode(&store.snapshot().await), Some(2));
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn immediate_mutations_wait_for_the_shared_writer_lock() {
        let (store, directory) = test_store().await;
        let writer = store.persist_lock.lock().await;
        // A progress flush owns this same lock. An immediate mutation must
        // not start another write to state.json.tmp while it is held.
        assert!(tokio::time::timeout(
            Duration::from_millis(30),
            store.update_cache_limit(2 * 1024 * 1024 * 1024),
        )
        .await
        .is_err());
        assert_eq!(store.snapshot().await.cache.max_bytes, DEFAULT_CACHE_BYTES);
        drop(writer);
        store
            .update_cache_limit(2 * 1024 * 1024 * 1024)
            .await
            .unwrap();
        let loaded = CoreStore::load(store.path.clone()).await.unwrap();
        assert_eq!(
            loaded.snapshot().await.cache.max_bytes,
            2 * 1024 * 1024 * 1024
        );
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_flushes_and_mutations_preserve_all_entries() {
        let (store, directory) = test_store().await;
        let mut tasks = tokio::task::JoinSet::new();
        for id in 0..32 {
            let store = store.clone();
            tasks.spawn(async move {
                store
                    .touch_cache(Some(id), format!("hash-{id}"), None, None, vec![])
                    .await?;
                store.persist_now().await
            });
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap().unwrap();
        }
        let loaded = CoreStore::load(store.path.clone()).await.unwrap();
        let snapshot = loaded.cache_snapshot().await;
        assert_eq!(snapshot.cache_entries.len(), 32);
        for id in 0..32 {
            assert!(snapshot
                .cache_entries
                .iter()
                .any(|entry| entry.torrent_id == Some(id)));
        }
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }

    #[tokio::test]
    async fn subtitle_syncs_persist_and_cap_at_200_entries() {
        let (store, directory) = test_store().await;
        store
            .save_subtitle_sync("hash:1".into(), "track-a".into(), 2.5)
            .await
            .unwrap();
        let loaded = CoreStore::load(store.path.clone()).await.unwrap();
        let record = loaded.get_subtitle_sync("hash:1").await.unwrap();
        assert_eq!(record.track_id, "track-a");
        assert_eq!(record.offset_seconds, 2.5);

        {
            let mut data = store.data.lock().await;
            for index in 0..199 {
                data.subtitle_syncs.insert(
                    format!("sync-{index}"),
                    SubtitleSyncRecord {
                        track_id: format!("track-{index}"),
                        offset_seconds: index as f64,
                        updated_at: index,
                    },
                );
            }
        }
        store
            .save_subtitle_sync("newest".into(), "track-new".into(), -1.0)
            .await
            .unwrap();
        let snapshot = store.snapshot().await;
        assert_eq!(snapshot.subtitle_syncs.len(), 200);
        assert!(!snapshot.subtitle_syncs.contains_key("sync-0"));
        assert!(snapshot.subtitle_syncs.contains_key("newest"));
        tokio::fs::remove_dir_all(directory).await.unwrap();
    }
}
