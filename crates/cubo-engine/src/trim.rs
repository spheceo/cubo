//! Shrinks a video on disk to the part the viewer still needs.
//!
//! A finished film used to keep all its gigabytes until the budget ran out,
//! and then vanish completely. Neither is useful: nobody needs the middle of
//! a film they have seen, and a few megabytes are enough to start it again at
//! once. So Cubo gives back the pieces in between and keeps:
//! - the opening and the end of the file (where the index lives): with these,
//!   opening the title again starts from disk while the swarm connects;
//! - for a title left part-way, everything from shortly before that point.
//!
//! The file keeps its length; the dropped pieces become holes that take no
//! space. The torrent's piece record is rewritten *before* anything is
//! dropped, so a crash in between can only lose space, never leave Cubo
//! believing in pieces that are gone.
//!
//! Only idle sources are trimmed (`SessionManager::trim` sees to that).

use std::collections::HashSet;
use std::ops::Range;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

use crate::store::LibraryItem;

const MIB: u64 = 1024 * 1024;

/// A title counts as settled this long after it was last watched. Until then
/// it stays whole: people go back to check a scene, or finish it for someone.
pub const SETTLED_MS: u64 = 12 * 60 * 60 * 1000;
/// Opening kept for a quick start: this much video, within these bounds.
const OPENING_SECONDS: f64 = 30.0;
const OPENING_BYTES: Range<u64> = 8 * MIB..48 * MIB;
/// End of the file, where MKV and many MP4 files keep their index.
const END_BYTES: u64 = 8 * MIB;
/// Kept before the point where the viewer left off.
const BEFORE_SECONDS: f64 = 120.0;
/// Kept after it when they have not come back for a month.
const ABANDONED_SECONDS: f64 = 300.0;
/// Without a keyframe index, byte positions are a guess. Its margin of error.
const GUESS_MARGIN: f64 = 0.03;
/// Trimming less than this is not worth reopening the torrent for.
const WORTHWHILE_BYTES: u64 = 4 * MIB;
/// Holes start and end on multiples of this, whatever the filesystem's block.
const HOLE_ALIGN: u64 = 16 * 1024;

/// Which part of a file the viewer still needs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Need {
    /// Enough to start it from the beginning.
    Opening,
    /// Everything from here (in seconds) on, of a title this long.
    From { seconds: f64, duration: f64 },
    /// Enough to go on from here.
    Around { seconds: f64, duration: f64 },
}

/// What the library says is still needed of a watched title.
pub fn need_of(item: &LibraryItem, unfinished: &HashSet<String>) -> Need {
    let (seconds, duration) = (item.position_seconds, item.duration_seconds);
    if unfinished.contains(&item.key) {
        Need::From { seconds, duration }
    } else if !item.completed && seconds > 0.0 && item.progress < crate::cache::IN_PROGRESS_DONE {
        Need::Around { seconds, duration }
    } else {
        Need::Opening
    }
}

/// The library entry for one file of a source. A season pack holds many
/// episodes but remembers only the last one opened, so its files are matched
/// by the season and episode in their names.
pub fn item_for_file<'a>(
    history: &'a [LibraryItem],
    media_key: &str,
    only_file: bool,
    file: &Path,
) -> Option<&'a LibraryItem> {
    if only_file {
        return history.iter().find(|item| item.key == media_key);
    }
    let show = media_key.strip_prefix("tv:")?.split(':').next()?;
    let show = format!("tv:{show}:");
    let name = file.file_name()?.to_string_lossy();
    let named = |item: &&LibraryItem| item.episode.is_some_and(|episode| name.contains(&episode.to_string()));
    history.iter().filter(|item| item.key.starts_with(&show)).filter(named).find(|item| {
        crate::session::episode_file_regex(Some(&item.key))
            .and_then(|pattern| regex::Regex::new(&pattern).ok())
            .is_some_and(|pattern| pattern.is_match(&name))
    })
}

/// Byte ranges of the file to keep. `map` is `(seconds, offset)` per keyframe,
/// if the file has an index.
fn needed_bytes(need: Need, len: u64, map: &[(f64, u64)]) -> Vec<Range<u64>> {
    let duration = match need {
        Need::From { duration, .. } | Need::Around { duration, .. } => duration,
        Need::Opening => map.last().map_or(0.0, |(time, _)| *time),
    };
    let per_second = if duration > 0.0 { len as f64 / duration } else { 0.0 };
    let offset = |seconds: f64, margin: f64| {
        if seconds <= 0.0 {
            return 0;
        }
        if map.len() >= 2 {
            let next = map.partition_point(|(time, _)| *time <= seconds);
            // Rounded outwards, to whole keyframe intervals.
            let index = if margin < 0.0 { next.checked_sub(1) } else { Some(next) };
            return index.map_or(0, |index| map.get(index).map_or(len, |(_, offset)| *offset));
        }
        if per_second == 0.0 {
            return if margin < 0.0 { 0 } else { len };
        }
        (seconds * per_second + margin * len as f64).clamp(0.0, len as f64) as u64
    };
    let opening = ((OPENING_SECONDS * per_second) as u64).clamp(OPENING_BYTES.start, OPENING_BYTES.end);
    let mut kept = vec![0..opening.min(len), len.saturating_sub(END_BYTES)..len];
    match need {
        Need::Opening => {}
        Need::From { seconds, .. } => kept.push(offset(seconds - BEFORE_SECONDS, -GUESS_MARGIN)..len),
        Need::Around { seconds, .. } => {
            kept.push(offset(seconds - BEFORE_SECONDS, -GUESS_MARGIN)..offset(seconds + ABANDONED_SECONDS, GUESS_MARGIN));
        }
    }
    kept
}

/// A file of the torrent that may shrink.
#[derive(Debug, Clone)]
struct TrimFile {
    path: PathBuf,
    #[cfg(unix)]
    identity: (u64, u64),
    /// Where it sits in the torrent.
    bytes: Range<u64>,
}

/// What a trim would do.
#[derive(Debug)]
pub struct Trim {
    record: PathBuf,
    piece_length: u64,
    /// Which pieces stay, had or not.
    kept: Vec<bool>,
    /// The piece record without the dropped pieces.
    bits: Vec<u8>,
    files: Vec<TrimFile>,
}

fn has(bits: &[u8], piece: usize) -> bool {
    bits[piece / 8] & (0x80 >> (piece % 8)) != 0
}

impl Trim {
    /// Plans a trim, or returns `None` when there is too little to gain or
    /// too little known. `need` answers for each file by its index in the
    /// torrent, its path, and whether it is the only one downloaded; `None`
    /// leaves that file alone.
    pub fn plan(
        torrent: &[u8],
        record: &Path,
        download_dir: &Path,
        recorded: &[String],
        need: impl Fn(usize, &Path, bool) -> Option<(Need, Vec<(f64, u64)>)>,
    ) -> Option<Self> {
        let meta = librqbit::torrent_from_bytes(torrent).ok()?;
        let info = meta.info.data.validate().ok()?;
        let lengths = *info.lengths();
        let piece_length = u64::from(lengths.default_piece_length());
        let pieces = lengths.total_pieces() as usize;
        let mut bits = std::fs::read(record).ok()?;
        if bits.len() != pieces.div_ceil(8) {
            return None;
        }

        let root = download_dir.canonicalize().ok()?;
        let recorded: Vec<PathBuf> = recorded
            .iter()
            .map(PathBuf::from)
            // The names come from the torrent: never step outside the cache.
            .filter(|path| {
                path.starts_with(download_dir) && !path.components().any(|part| part == Component::ParentDir)
            })
            .collect();
        let mut kept = vec![false; pieces];
        let mut files = Vec::new();
        for (index, file) in info.iter_file_details_ext().enumerate() {
            if file.details.len == 0 {
                continue;
            }
            let bytes = file.offset..file.offset + file.details.len;
            let relative = file.details.filename.to_pathbuf();
            let path = recorded.iter().find(|path| {
                path.ends_with(&relative) && path.metadata().is_ok_and(|meta| meta.len() == file.details.len)
            });
            let wanted = path.and_then(|path| Some((path, need(index, path, recorded.len() == 1)?)));
            let ranges = match wanted {
                Some((path, (need, map))) => {
                    // A hole changes the underlying file for every name it
                    // has. Don't follow links or trim another copy's bytes.
                    let relative = path.strip_prefix(download_dir).ok()?;
                    if path.canonicalize().ok()? != root.join(relative) {
                        return None;
                    }
                    let metadata = path.symlink_metadata().ok()?;
                    if !metadata.is_file() || map.iter().any(|(_, offset)| *offset > file.details.len) {
                        return None;
                    }
                    #[cfg(unix)]
                    if metadata.nlink() != 1 {
                        return None;
                    }
                    files.push(TrimFile {
                        path: path.clone(),
                        #[cfg(unix)]
                        identity: (metadata.dev(), metadata.ino()),
                        bytes: bytes.clone(),
                    });
                    needed_bytes(need, file.details.len, &map)
                }
                None => vec![0..file.details.len],
            };
            for range in ranges.into_iter().filter(|range| !range.is_empty()) {
                let first = (bytes.start + range.start) / piece_length;
                let last = (bytes.start + range.end - 1) / piece_length;
                kept[first as usize..=last as usize].fill(true);
            }
        }
        // Two files of the same torrent claiming one path: not something to
        // sort out here.
        let paths: HashSet<&PathBuf> = files.iter().map(|file| &file.path).collect();
        if files.is_empty() || paths.len() != files.len() {
            return None;
        }

        for piece in (0..pieces).filter(|piece| !kept[*piece]) {
            bits[piece / 8] &= !(0x80 >> (piece % 8));
        }
        let trim = Self {
            record: record.to_path_buf(),
            piece_length,
            kept,
            bits,
            files,
        };
        (trim.gain() >= WORTHWHILE_BYTES).then_some(trim)
    }

    fn piece_bytes(&self, piece: usize, file: &TrimFile) -> u64 {
        let start = piece as u64 * self.piece_length;
        let end = start + self.piece_length;
        end.min(file.bytes.end).saturating_sub(start.max(file.bytes.start))
    }

    /// Space taken by anything but the pieces that stay.
    fn gain(&self) -> u64 {
        let on_disk: u64 = self.files.iter().map(|file| allocated(&file.path)).sum();
        let staying: u64 = self
            .files
            .iter()
            .map(|file| {
                (0..self.kept.len())
                    .filter(|piece| has(&self.bits, *piece))
                    .map(|piece| self.piece_bytes(piece, file))
                    .sum::<u64>()
            })
            .sum();
        on_disk.saturating_sub(staying)
    }

    /// Carries it out and returns the bytes given back.
    pub fn apply(&self) -> std::io::Result<u64> {
        let on_disk = || self.files.iter().map(|file| allocated(&file.path)).sum::<u64>();
        let before = on_disk();
        // A new file, not an edit of the old one: rqbit may still flush the
        // previous record through the handle it had open.
        let temp = self.record.with_extension(format!("bitv.trim.{}.tmp", std::process::id()));
        std::fs::write(&temp, &self.bits)?;
        std::fs::File::open(&temp)?.sync_all()?;
        std::fs::rename(&temp, &self.record)?;
        if let Some(dir) = self.record.parent() {
            let _ = std::fs::File::open(dir).and_then(|dir| dir.sync_all());
        }

        for file in &self.files {
            let mut options = std::fs::OpenOptions::new();
            #[cfg(unix)]
            options.custom_flags(libc::O_NOFOLLOW);
            let handle = options.write(true).open(&file.path)?;
            #[cfg(unix)]
            {
                let metadata = handle.metadata()?;
                if metadata.nlink() != 1 || (metadata.dev(), metadata.ino()) != file.identity {
                    return Err(std::io::Error::other("cache file changed during trim"));
                }
            }
            let mut piece = 0;
            while piece < self.kept.len() {
                let first = piece;
                while piece < self.kept.len() && !self.kept[piece] {
                    piece += 1;
                }
                let dropped = first as u64 * self.piece_length..piece as u64 * self.piece_length;
                let start = dropped.start.max(file.bytes.start);
                let end = dropped.end.min(file.bytes.end);
                if start < end {
                    let start = (start - file.bytes.start).next_multiple_of(HOLE_ALIGN);
                    let end = (end - file.bytes.start) / HOLE_ALIGN * HOLE_ALIGN;
                    if start < end {
                        punch_hole(&handle, start, end - start)?;
                    }
                }
                piece += 1;
            }
            handle.sync_all()?;
        }
        Ok(before.saturating_sub(on_disk()))
    }
}

#[cfg(unix)]
fn allocated(path: &Path) -> u64 {
    path.metadata().map_or(0, |meta| meta.blocks().saturating_mul(512))
}

#[cfg(not(unix))]
fn allocated(_path: &Path) -> u64 {
    0
}

/// Gives a stretch of the file back to the filesystem. It then reads as zeros
/// and takes no space.
#[cfg(target_os = "linux")]
fn punch_hole(file: &std::fs::File, offset: u64, length: u64) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let mode = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
    // SAFETY: a plain system call on a file descriptor that stays open.
    match unsafe { libc::fallocate(file.as_raw_fd(), mode, offset as libc::off_t, length as libc::off_t) } {
        0 => Ok(()),
        _ => Err(std::io::Error::last_os_error()),
    }
}

#[cfg(target_os = "macos")]
fn punch_hole(file: &std::fs::File, offset: u64, length: u64) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    let hole = libc::fpunchhole_t {
        fp_flags: 0,
        reserved: 0,
        fp_offset: offset as libc::off_t,
        fp_length: length as libc::off_t,
    };
    // SAFETY: `hole` outlives the call, which only reads it.
    match unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &hole) } {
        -1 => Err(std::io::Error::last_os_error()),
        _ => Ok(()),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn punch_hole(_file: &std::fs::File, _offset: u64, _length: u64) -> std::io::Result<()> {
    Err(std::io::ErrorKind::Unsupported.into())
}

/// Whether files in this folder can have holes punched in them (external
/// drives often cannot). Tried on a scratch file, so that no piece is given up
/// for space that would not come back.
pub fn is_supported(dir: &Path) -> bool {
    use std::io::Write;
    let path = dir.join(format!(".cubo-hole-{}", uuid::Uuid::new_v4()));
    let Ok(file) = std::fs::File::create_new(&path) else {
        return false;
    };
    let attempt = || -> std::io::Result<bool> {
        const SIZE: u64 = 1024 * 1024;
        (&file).write_all(&vec![1u8; SIZE as usize])?;
        file.sync_all()?;
        let before = allocated(&path);
        punch_hole(&file, SIZE / 4, SIZE / 2)?;
        file.sync_all()?;
        let bytes = std::fs::read(&path)?;
        let hole = (SIZE / 4) as usize..(SIZE / 4 * 3) as usize;
        Ok(bytes.len() as u64 == SIZE
            && bytes.iter().enumerate().all(|(at, byte)| (*byte == 0) == hole.contains(&at))
            && allocated(&path) < before)
    };
    let supported = attempt().unwrap_or(false);
    drop(file);
    let _ = std::fs::remove_file(&path);
    supported
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(key: &str, position: f64, duration: f64) -> LibraryItem {
        serde_json::from_value(serde_json::json!({
            "key": key, "mediaId": 1, "season": 1, "episode": key.rsplit(':').next().unwrap().parse::<u32>().unwrap(), "mediaType": "tv", "title": "Show",
            "positionSeconds": position, "durationSeconds": duration,
            "progress": position / duration, "completed": false, "lastWatchedAt": 1,
            "watchHref": "", "detailHref": "",
        }))
        .unwrap()
    }

    #[test]
    fn the_library_says_what_is_still_needed() {
        let part_way = item("tv:1:1:1", 600.0, 3000.0);
        let unfinished = HashSet::from(["tv:1:1:1".to_string()]);
        assert_eq!(need_of(&part_way, &unfinished), Need::From { seconds: 600.0, duration: 3000.0 });
        assert_eq!(need_of(&part_way, &HashSet::new()), Need::Around { seconds: 600.0, duration: 3000.0 });
        assert_eq!(need_of(&item("tv:1:1:1", 2950.0, 3000.0), &HashSet::new()), Need::Opening);
        let completed = LibraryItem { completed: true, ..part_way };
        assert_eq!(need_of(&completed, &HashSet::new()), Need::Opening);
    }

    #[test]
    fn pack_files_are_matched_by_episode() {
        let history = [item("tv:1:1:2", 1.0, 2.0), item("tv:2:1:3", 1.0, 2.0), item("tv:1:1:3", 1.0, 2.0)];
        let find = |only, name: &str| item_for_file(&history, "tv:1:1:2", only, Path::new(name)).map(|item| item.key.as_str());
        assert_eq!(find(false, "Show.S01E03.mkv"), Some("tv:1:1:3"));
        assert_eq!(find(false, "Show.S01E04.mkv"), None);
        // Some names say nothing; a lone file is what was opened.
        assert_eq!(find(true, "whatever.mkv"), Some("tv:1:1:2"));
        assert!(item_for_file(&history, "movie:7", false, Path::new("Film.mkv")).is_none());
    }

    #[test]
    fn needed_bytes_follow_the_index_or_a_careful_guess() {
        let len = 1000 * MIB;
        let map: Vec<(f64, u64)> = (0..100).map(|n| (n as f64 * 10.0, n * 10 * MIB)).collect();
        let need = Need::From { seconds: 505.0, duration: 1000.0 };
        assert_eq!(needed_bytes(need, len, &map)[2], 380 * MIB..len);
        let guessed = needed_bytes(need, len, &[])[2].clone();
        assert!(guessed.start > 350 * MIB && guessed.start < 360 * MIB, "{guessed:?}");
        let around = Need::Around { seconds: 505.0, duration: 1000.0 };
        assert_eq!(needed_bytes(around, len, &map)[2], 380 * MIB..810 * MIB);
        // Near the start there is nothing to drop before the viewer.
        assert_eq!(needed_bytes(Need::From { seconds: 60.0, duration: 1000.0 }, len, &map)[2], 0..len);
        // A tiny file is all opening and end.
        assert_eq!(needed_bytes(Need::Opening, MIB, &[]), [0..MIB, 0..MIB]);
        // Unknown length: keep it all.
        assert_eq!(needed_bytes(Need::From { seconds: 500.0, duration: 0.0 }, len, &[])[2], 0..len);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    mod on_disk {
        use super::*;
        use std::os::unix::fs::FileExt;

        const PIECE: u64 = MIB;

        struct Fixture {
            root: PathBuf,
            torrent: Vec<u8>,
            files: Vec<String>,
            record: PathBuf,
        }

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.root);
            }
        }

        async fn torrent_of(pack: &Path) -> Vec<u8> {
            librqbit::create_torrent(
                pack,
                librqbit::CreateTorrentOptions { piece_length: Some(PIECE as u32), ..Default::default() },
                &librqbit::spawn_utils::BlockingSpawner::new(1),
            )
            .await
            .unwrap()
            .as_bytes()
            .unwrap()
            .to_vec()
        }

        /// A finished download: every byte of piece `n` is `n % 250 + 1`.
        async fn downloaded(sizes_mib: &[f64]) -> Fixture {
            let root = std::env::temp_dir().join(format!("cubo-trim-{}", uuid::Uuid::new_v4().simple()));
            let pack = root.join("downloads").join("Pack");
            std::fs::create_dir_all(&pack).unwrap();
            for index in 0..sizes_mib.len() {
                std::fs::write(pack.join(format!("Show.S01E0{}.mkv", index + 1)), [1]).unwrap();
            }
            // A torrent lists files in directory order, which is any order.
            let torrent = torrent_of(&pack).await;
            let info = librqbit::torrent_from_bytes(&torrent).unwrap().info.data.validate().unwrap();
            let order: Vec<PathBuf> = info.iter_file_details().map(|file| file.filename.to_pathbuf()).collect();
            let mut files = Vec::new();
            let mut offset = 0u64;
            for (name, size) in order.iter().zip(sizes_mib) {
                let len = (size * MIB as f64) as u64;
                let bytes: Vec<u8> = (offset..offset + len).map(|at| (at / PIECE % 250) as u8 + 1).collect();
                offset += len;
                std::fs::write(pack.join(name), bytes).unwrap();
                files.push(pack.join(name).to_string_lossy().into_owned());
            }
            let torrent = torrent_of(&pack).await;
            let pieces = offset.div_ceil(PIECE) as usize;
            let mut bits = vec![0u8; pieces.div_ceil(8)];
            (0..pieces).for_each(|piece| bits[piece / 8] |= 0x80 >> (piece % 8));
            let record = root.join("record.bitv");
            std::fs::write(&record, bits).unwrap();
            Fixture { root, torrent, files, record }
        }

        impl Fixture {
            fn plan(&self, need: impl Fn(usize) -> Option<Need>) -> Option<Trim> {
                Trim::plan(&self.torrent, &self.record, &self.root.join("downloads"), &self.files, |index, _, _| {
                    Some((need(index)?, Vec::new()))
                })
            }

            fn had(&self) -> Vec<usize> {
                let bits = std::fs::read(&self.record).unwrap();
                (0..bits.len() * 8).filter(|piece| has(&bits, *piece)).collect()
            }

            /// Every piece still on record must be on disk, byte for byte.
            fn assert_record_is_true(&self) {
                let mut offset = 0;
                let had = self.had();
                for path in &self.files {
                    let file = std::fs::File::open(path).unwrap();
                    let len = file.metadata().unwrap().len();
                    let mut bytes = vec![0; len as usize];
                    file.read_exact_at(&mut bytes, 0).unwrap();
                    for (at, byte) in bytes.iter().enumerate() {
                        let piece = (offset + at as u64) / PIECE;
                        if had.contains(&(piece as usize)) {
                            assert_eq!(*byte, (piece % 250) as u8 + 1, "piece {piece} at {at} in {path}");
                        }
                    }
                    offset += len;
                }
            }
        }

        #[tokio::test]
        async fn a_finished_title_keeps_its_opening_and_end() {
            let source = downloaded(&[60.5]).await;
            assert!(is_supported(&source.root));
            let trim = source.plan(|_| Some(Need::Opening)).expect("worth trimming");
            let freed = trim.apply().unwrap();
            assert_eq!(source.had(), (0..8).chain(52..61).collect::<Vec<_>>());
            assert!(freed >= 43 * MIB, "{freed}");
            assert_eq!(std::fs::metadata(&source.files[0]).unwrap().len(), (60.5 * MIB as f64) as u64);
            source.assert_record_is_true();
            // Nothing left to gain.
            assert!(source.plan(|_| Some(Need::Opening)).is_none());
        }

        #[tokio::test]
        async fn a_title_left_part_way_keeps_the_rest() {
            let source = downloaded(&[60.0]).await;
            let need = Need::From { seconds: 1920.0, duration: 3600.0 };
            source.plan(|_| Some(need)).unwrap().apply().unwrap();
            // 1800 s in is half of 60 MiB, less 3% for the guess.
            assert_eq!(source.had(), (0..8).chain(28..60).collect::<Vec<_>>());
            source.assert_record_is_true();
        }

        #[tokio::test]
        async fn other_episodes_of_a_pack_are_left_alone() {
            // The files share pieces 30 and 60.
            let source = downloaded(&[30.5, 30.0, 30.0]).await;
            source.plan(|index| (index == 1).then_some(Need::Opening)).unwrap().apply().unwrap();
            let dropped: Vec<usize> = (0..91).filter(|piece| !source.had().contains(piece)).collect();
            assert_eq!(dropped, (39..52).collect::<Vec<_>>());
            source.assert_record_is_true();
        }

        #[tokio::test]
        async fn a_crash_before_the_holes_is_made_good_next_time() {
            let source = downloaded(&[60.0]).await;
            let trim = source.plan(|_| Some(Need::Opening)).unwrap();
            std::fs::write(&source.record, &trim.bits).unwrap();
            let again = source.plan(|_| Some(Need::Opening)).expect("the space is still taken");
            assert!(again.apply().unwrap() >= 43 * MIB);
            source.assert_record_is_true();
        }

        #[tokio::test]
        async fn a_trim_never_modifies_a_linked_or_replaced_file() {
            let source = downloaded(&[30.0]).await;
            let path = Path::new(&source.files[0]);
            let outside = source.root.join("other.mkv");
            let trim = source.plan(|_| Some(Need::Opening)).unwrap();
            std::fs::hard_link(path, &outside).unwrap();
            assert!(source.plan(|_| Some(Need::Opening)).is_none());
            std::fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink(&outside, path).unwrap();
            assert!(source.plan(|_| Some(Need::Opening)).is_none());
            std::fs::remove_file(path).unwrap();
            std::fs::copy(&outside, path).unwrap();
            assert!(trim.apply().is_err());
            assert_eq!(std::fs::read(path).unwrap(), std::fs::read(outside).unwrap());
        }

        #[tokio::test]
        async fn doubtful_sources_are_not_touched() {
            let mut source = downloaded(&[60.0]).await;
            assert!(source.plan(|_| None).is_none(), "nothing known about the file");
            let record = std::fs::read(&source.record).unwrap();
            std::fs::write(&source.record, &record[1..]).unwrap();
            assert!(source.plan(|_| Some(Need::Opening)).is_none(), "record of the wrong size");
            std::fs::remove_file(&source.record).unwrap();
            assert!(source.plan(|_| Some(Need::Opening)).is_none(), "no record");
            std::fs::write(&source.record, &record).unwrap();
            source.files = vec![source.files[0].replace("/Pack/", "/Pack/../Pack/")];
            assert!(source.plan(|_| Some(Need::Opening)).is_none(), "a path with ..");
            source.files = vec!["/etc/Pack/Show.S01E01.mkv".into()];
            assert!(source.plan(|_| Some(Need::Opening)).is_none(), "outside the cache");
        }
    }
}
