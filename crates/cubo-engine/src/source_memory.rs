//! What Core remembers about a source between runs, so that a title opened
//! before starts without asking the swarm for things it already knew.
//!
//! Kept next to the saved `.torrent` files (`<data>/torrent-meta`), and
//! cleared with them:
//! - `<hash>.<file>.media`: the ffprobe result and the MKV keyframe index.
//!   A torrent's contents never change, so these never go stale.
//! - `<hash>.peers`: peers that delivered data last time. Dialing them at
//!   once beats waiting for trackers and the DHT to name some.

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::mkv_index::MkvIndex;
use crate::transcode::MediaProbe;

/// Raise this when the probe or the index starts to mean something else.
/// Track titles now distinguish dub captions and identify untagged audio.
const MEDIA_VERSION: u32 = 3;
/// Media files kept; each is a few dozen KB at most.
const MAX_MEDIA_FILES: usize = 500;
pub const MAX_PEERS: usize = 40;
/// Larger than any real index, small enough to never hurt.
const MAX_MEDIA_JSON: u64 = 32 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Media {
    version: u32,
    probe: MediaProbe,
    index: Option<MkvIndex>,
}

pub struct SourceMemory {
    dir: PathBuf,
}

impl SourceMemory {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn media_path(&self, info_hash: &str, file_index: usize) -> PathBuf {
        self.dir.join(format!("{info_hash}.{file_index}.media"))
    }

    fn peers_path(&self, info_hash: &str) -> PathBuf {
        self.dir.join(format!("{info_hash}.peers"))
    }

    pub fn load_media(&self, info_hash: &str, file_index: usize) -> Option<(MediaProbe, Option<MkvIndex>)> {
        let file = std::fs::File::open(self.media_path(info_hash, file_index)).ok()?;
        let mut json = Vec::new();
        flate2::read::GzDecoder::new(file)
            .take(MAX_MEDIA_JSON)
            .read_to_end(&mut json)
            .ok()?;
        let media: Media = serde_json::from_slice(&json).ok()?;
        (media.version == MEDIA_VERSION).then_some((media.probe, media.index))
    }

    pub fn save_media(&self, info_hash: &str, file_index: usize, probe: &MediaProbe, index: Option<&MkvIndex>) {
        let media = Media {
            version: MEDIA_VERSION,
            probe: probe.clone(),
            index: index.cloned(),
        };
        let Ok(json) = serde_json::to_vec(&media) else {
            return;
        };
        let mut packed = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        if packed.write_all(&json).is_err() {
            return;
        }
        if let Ok(bytes) = packed.finish() {
            replace_file(&self.media_path(info_hash, file_index), &bytes);
        }
    }

    pub fn load_peers(&self, info_hash: &str) -> Vec<SocketAddr> {
        std::fs::read_to_string(self.peers_path(info_hash))
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.parse().ok())
            .take(MAX_PEERS)
            .collect()
    }

    pub fn save_peers(&self, info_hash: &str, peers: &[SocketAddr]) {
        if peers.is_empty() {
            return;
        }
        let lines: Vec<String> = peers.iter().take(MAX_PEERS).map(ToString::to_string).collect();
        replace_file(&self.peers_path(info_hash), lines.join("\n").as_bytes());
    }

    /// Drops the least recently written media files past the cap.
    pub fn prune(&self) {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let mut files: Vec<(SystemTime, PathBuf)> = entries
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "media"))
            .filter_map(|path| Some((path.metadata().ok()?.modified().ok()?, path)))
            .collect();
        files.sort_unstable();
        let excess = files.len().saturating_sub(MAX_MEDIA_FILES);
        for (_, path) in files.into_iter().take(excess) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Writes through a temporary file, so a crash never leaves half of one.
fn replace_file(path: &Path, bytes: &[u8]) {
    let Some(dir) = path.parent() else {
        return;
    };
    let temp = dir.join(format!(".{}.tmp", uuid::Uuid::new_v4().simple()));
    let written = std::fs::create_dir_all(dir)
        .and_then(|()| std::fs::write(&temp, bytes))
        .and_then(|()| std::fs::rename(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";

    fn memory() -> (SourceMemory, PathBuf) {
        let dir = std::env::temp_dir().join(format!("cubo-memory-{}", uuid::Uuid::new_v4()));
        (SourceMemory::new(dir.clone()), dir)
    }

    fn probe() -> MediaProbe {
        MediaProbe {
            video_codec: Some("h264".into()),
            interlaced: false,
            video_height: Some(1080),
            video_fps: Some(23.976),
            audio_codec: Some("eac3".into()),
            audio_stream_index: Some(1),
            audio_tracks: Vec::new(),
            duration_seconds: Some(5400.0),
            format_name: Some("matroska,webm".into()),
            chapters: Vec::new(),
        }
    }

    #[test]
    fn media_survives_a_restart() {
        let (memory, dir) = memory();
        let index = MkvIndex {
            duration_seconds: Some(5400.0),
            video_codec_id: Some("V_MPEG4/ISO/AVC".into()),
            keyframes: vec![0.0, 4.171, 8.342],
            byte_map: vec![(0.0, 4096), (4.171, 3_000_000)],
            video_end: None,
            subtitle_tracks: Vec::new(),
            timestamp_scale: 0.001,
        };
        memory.save_media(HASH, 2, &probe(), Some(&index));
        let (loaded, loaded_index) = SourceMemory::new(dir.clone()).load_media(HASH, 2).unwrap();
        assert_eq!(loaded.video_codec.as_deref(), Some("h264"));
        assert_eq!(loaded.video_fps, Some(23.976));
        assert_eq!(loaded_index, Some(index));
        assert!(memory.load_media(HASH, 3).is_none());

        std::fs::write(memory.media_path(HASH, 3), b"not gzip").unwrap();
        assert!(memory.load_media(HASH, 3).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn peers_round_trip_and_ignore_garbage() {
        let (memory, dir) = memory();
        let peers: Vec<SocketAddr> = vec!["203.0.113.7:6881".parse().unwrap(), "[2001:db8::1]:51413".parse().unwrap()];
        memory.save_peers(HASH, &peers);
        assert_eq!(memory.load_peers(HASH), peers);
        std::fs::write(memory.peers_path(HASH), "nonsense\n203.0.113.7:6881\n").unwrap();
        assert_eq!(memory.load_peers(HASH), peers[..1]);
        // Nothing learned this time: keep what was known.
        memory.save_peers(HASH, &[]);
        assert_eq!(memory.load_peers(HASH), peers[..1]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
