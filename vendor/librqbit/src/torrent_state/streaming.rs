use std::{
    collections::VecDeque,
    io::SeekFrom,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    task::{Poll, Waker},
    time::Instant,
};

use anyhow::Context;
use dashmap::DashMap;

use librqbit_core::lengths::{CurrentPiece, Lengths, ValidPieceIndex};
use tokio::io::{AsyncRead, AsyncSeek};
use tracing::{debug, trace};

use crate::{ManagedTorrent, file_info::FileInfo, storage::{TorrentStorage, is_piece_not_available}};

use super::{ManagedTorrentHandle, TorrentMetadata};

type StreamId = usize;

// Keep a second window in flight while all peers finish the urgent one.
const PER_STREAM_BUF_DEFAULT: u64 = 16 * 1024 * 1024;

// The part of the lookahead that all peers fetch together, block by block and
// in order, because a reader is waiting for it or will be soon. Never less than
// two pieces, so there is always a next one to move on to.
const PER_STREAM_URGENT: u64 = 8 * 1024 * 1024;

struct StreamState {
    file_id: usize,
    file_len: u64,
    file_abs_offset: u64,
    position: u64,
    /// File-relative bounds supplied by the playing session. These only
    /// extend background piece selection. Never move the urgent window.
    reserve: std::ops::Range<u64>,
    waker: Option<Waker>,
}

impl StreamState {
    fn current_piece(&self, lengths: &Lengths) -> Option<CurrentPiece> {
        lengths.compute_current_piece(self.position, self.file_abs_offset)
    }

    fn urgent(&self, lengths: &Lengths) -> std::ops::Range<u32> {
        let piece_length = lengths.default_piece_length() as u64;
        let start = self.file_abs_offset + self.position;
        let first = start / piece_length;
        let last_byte = (self.file_abs_offset + self.file_len).saturating_sub(1);
        let last = ((start + PER_STREAM_URGENT) / piece_length)
            .max(first + 1)
            .min(last_byte / piece_length);
        #[allow(clippy::cast_possible_truncation)]
        let window = first as u32..last as u32 + 1;
        if self.position >= self.file_len { 0..0 } else { window }
    }

    fn ahead(&self, lengths: &Lengths) -> std::ops::Range<u32> {
        let piece_length = lengths.default_piece_length() as u64;
        let start = (self.file_abs_offset + self.position) / piece_length;
        let end = (self.file_abs_offset + self.file_len).div_ceil(piece_length);
        #[allow(clippy::cast_possible_truncation)]
        let range = start as u32..end as u32;
        range
    }

    fn queue<'a>(&self, lengths: &'a Lengths, exclusive: bool) -> impl Iterator<Item = ValidPieceIndex> + use<'a> {
        let start = self.file_abs_offset + self.position;
        let mut end = self.position.saturating_add(PER_STREAM_BUF_DEFAULT);
        if exclusive && self.reserve.contains(&self.position) {
            end = end.max(self.reserve.end);
        }
        let end = self.file_abs_offset + end.min(self.file_len);
        let dpl = lengths.default_piece_length();
        let start_id = (start / dpl as u64).try_into().unwrap();
        let end_id = if self.position >= self.file_len {
            start_id
        } else {
            end.div_ceil(dpl as u64).try_into().unwrap()
        };
        (start_id..end_id).filter_map(|i| lengths.validate_piece_index(i))
    }
}

#[derive(Default)]
pub(crate) struct TorrentStreams {
    next_stream_id: AtomicUsize,
    streams: DashMap<StreamId, StreamState>,
}

impl TorrentStreams {
    fn next_id(&self) -> usize {
        self.next_stream_id.fetch_add(1, Ordering::Relaxed)
    }

    fn register_waker(&self, stream_id: StreamId, waker: Waker) {
        if let Some(mut s) = self.streams.get_mut(&stream_id) {
            let vm = s.value_mut();
            vm.waker = Some(waker);
        }
    }

    // Interleave each active stream's bounded queue. A second reader
    // immediately suspends reserve demand, even between heartbeats.
    pub(crate) fn iter_next_pieces<'a>(
        &'a self,
        lengths: &'a Lengths,
    ) -> impl Iterator<Item = ValidPieceIndex> + 'a {
        struct Interleave<I> {
            all: VecDeque<I>,
        }

        impl<I: Iterator<Item = ValidPieceIndex>> Iterator for Interleave<I> {
            type Item = ValidPieceIndex;

            fn next(&mut self) -> Option<Self::Item> {
                while let Some(mut it) = self.all.pop_front() {
                    if let Some(piece) = it.next() {
                        self.all.push_back(it);
                        return Some(piece);
                    }
                }
                None
            }
        }

        let exclusive = self.streams.len() == 1;
        let mut all: Vec<_> = self.streams.iter().map(|s| s.queue(lengths, exclusive)).collect();

        // Shuffle to decrease determinism and make queueing fairer.
        use rand::seq::SliceRandom;
        all.shuffle(&mut rand::rng());

        Interleave { all: all.into() }
    }

    /// The pieces each open stream reads next, in shuffled stream order so
    /// that concurrent readers share the swarm evenly.
    pub(crate) fn urgent_windows(&self, lengths: &Lengths) -> Vec<std::ops::Range<u32>> {
        use rand::seq::SliceRandom;
        let mut windows: Vec<_> = self.streams.iter().map(|s| s.urgent(lengths)).collect();
        windows.shuffle(&mut rand::rng());
        windows
    }

    /// Everything from each open stream's position to the end of its file.
    pub(crate) fn ahead(&self, lengths: &Lengths) -> Vec<std::ops::Range<u32>> {
        self.streams.iter().map(|s| s.ahead(lengths)).collect()
    }

    pub(crate) fn wake_streams_on_piece_completed(
        &self,
        piece_id: ValidPieceIndex,
        lengths: &Lengths,
    ) {
        for mut w in self.streams.iter_mut() {
            if w.value().current_piece(lengths).map(|p| p.id) == Some(piece_id)
                && let Some(waker) = w.value_mut().waker.take()
            {
                debug!(
                    stream_id = *w.key(),
                    piece_id = piece_id.get(),
                    "waking stream"
                );
                waker.wake();
            }
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.streams.is_empty()
    }

    fn drop_stream(&self, stream_id: StreamId) -> Option<StreamState> {
        debug!(stream_id, "dropping stream");
        self.streams.remove(&stream_id).map(|s| s.1)
    }

    pub(crate) fn streamed_file_ids(&self) -> impl Iterator<Item = usize> + '_ {
        self.streams.iter().map(|s| s.value().file_id)
    }
}

#[test]
fn reserve_only_extends_background_demand_within_one_active_reader() {
    const MIB: u64 = 1024 * 1024;
    let lengths = Lengths::new(800 * MIB, (4 * MIB) as u32).unwrap();
    let mut stream = StreamState {
        file_id: 1,
        file_abs_offset: 100 * MIB,
        file_len: 400 * MIB,
        position: 40 * MIB,
        reserve: 16 * MIB..160 * MIB,
        waker: None,
    };
    let pieces = |s: &StreamState, exclusive| s.queue(&lengths, exclusive)
        .map(|p| p.get()).collect::<Vec<_>>();
    assert_eq!(stream.urgent(&lengths), 35..38);
    assert_eq!(pieces(&stream, true), (35..65).collect::<Vec<_>>());
    assert_eq!(pieces(&stream, false), (35..39).collect::<Vec<_>>());
    stream.position = 0; // a seek outside the reserve
    assert_eq!(pieces(&stream, true), (25..29).collect::<Vec<_>>());
    stream.file_len = 44 * MIB; // a short ranged request
    stream.position = 40 * MIB;
    assert_eq!(pieces(&stream, true), vec![35]);
    stream.position = stream.file_len;
    assert!(pieces(&stream, true).is_empty());
}

pub struct FileStream {
    torrent: ManagedTorrentHandle,
    metadata: Arc<TorrentMetadata>,
    streams: Arc<TorrentStreams>,
    stream_id: usize,
    file_id: usize,
    position: u64,

    // file params
    file_len: u64,
    file_torrent_abs_offset: u64,
}

macro_rules! map_io_err {
    ($e:expr) => {
        $e.map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))
    };
}

macro_rules! poll_try_io {
    ($e:expr) => {{
        let e = map_io_err!($e);
        match e {
            Ok(r) => r,
            Err(e) => {
                debug!("stream error {e:#}");
                return Poll::Ready(Err(e));
            }
        }
    }};
}

impl AsyncRead for FileStream {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        tbuf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        // if the file is over, return 0
        if self.position == self.file_len {
            debug!(
                stream_id = self.stream_id,
                file_id = self.file_id,
                "stream completed, EOF"
            );
            return Poll::Ready(Ok(()));
        }

        let current = poll_try_io!(
            self.metadata
                .lengths()
                .compute_current_piece(self.position, self.file_torrent_abs_offset)
                .context("invalid position")
        );

        // if the piece is not there, register to wake when it is
        // check if we have the piece for real
        let have = poll_try_io!(self.torrent.with_chunk_tracker(|ct| {
            let have = ct.get_have_pieces().as_slice()[current.id.get() as usize];
            if !have {
                self.streams
                    .register_waker(self.stream_id, cx.waker().clone());
            }
            have
        }));
        if !have {
            debug!(stream_id = self.stream_id, file_id = self.file_id, piece_id = %current.id, "poll pending, not have");
            return Poll::Pending;
        }

        // actually stream the piece
        let buf = tbuf.initialize_unfilled();
        let file_remaining = self.file_len - self.position;
        let bytes_to_read: usize = poll_try_io!(
            (buf.len() as u64)
                .min(current.piece_remaining as u64)
                .min(file_remaining)
                .try_into()
        );

        let buf = &mut buf[..bytes_to_read];

        let start = Instant::now();
        let read_result = self.torrent.shared.spawner.block_in_place(
            || {
                self.torrent.with_storage_and_file(
                    self.file_id,
                    |files, _fi| {
                        files.pread_exact_verified(self.file_id, self.position, buf)?;
                        Ok::<_, anyhow::Error>(())
                    },
                    &self.metadata,
                )
            }
        );
        let read_result: anyhow::Result<()> = match read_result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(error),
            Err(error) => Err(error),
        };
        match read_result {
            Ok(()) => {}
            Err(error) if is_piece_not_available(&error) => {
                // A slot was recycled between checking 'have' and pread.
                // The scheduler already retired it under the tracker lock.
                // Re-poll to register on the right generation: a replacement
                // could even have completed during this read.
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            Err(error) => return Poll::Ready(Err(std::io::Error::other(error.to_string()))),
        }

        trace!(
            buflen = buf.len(),
            stream_id = self.stream_id,
            file_id = self.file_id,
            read_time = ?start.elapsed(),
            "will write bytes"
        );

        self.as_mut().advance(bytes_to_read as u64);
        tbuf.advance(bytes_to_read);

        Poll::Ready(Ok(()))
    }
}

impl AsyncSeek for FileStream {
    fn start_seek(
        mut self: std::pin::Pin<&mut Self>,
        position: std::io::SeekFrom,
    ) -> std::io::Result<()> {
        let end_i64 = map_io_err!(TryInto::<i64>::try_into(self.file_len))?;
        let new_pos: i64 = match position {
            SeekFrom::Start(s) => map_io_err!(s.try_into())?,
            SeekFrom::End(e) => map_io_err!(TryInto::<i64>::try_into(self.file_len))? + e,
            SeekFrom::Current(o) => map_io_err!(TryInto::<i64>::try_into(self.position))? + o,
        };

        if new_pos < 0 || new_pos > end_i64 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                anyhow::anyhow!("invalid seek"),
            ));
        }

        self.as_mut().set_position(map_io_err!(new_pos.try_into())?);
        debug!(stream_id = self.stream_id, position = self.position, "seek");
        Ok(())
    }

    fn poll_complete(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> Poll<std::io::Result<u64>> {
        Poll::Ready(Ok(self.position))
    }
}

impl Drop for FileStream {
    fn drop(&mut self) {
        self.streams.drop_stream(self.stream_id);
    }
}

impl ManagedTorrent {
    /// Allow one advancing playback reader to fill spare slots during
    /// bursts. This neither creates a reader nor starts a transfer by
    /// itself. When a pack has competing readers, use normal demand.
    pub fn set_stream_reserve(&self, file_id: usize, reserve: std::ops::Range<u64>) {
        let Ok(streams) = self.streams() else { return };
        let exclusive = streams.streams.len() == 1;
        for mut reader in streams.streams.iter_mut().filter(|s| s.file_id == file_id) {
            reader.reserve = if exclusive { reserve.clone() } else { 0..0 };
        }
    }

    /// Read only locally verified bytes up to the next piece boundary.
    /// A miss never activates a stream, wakes peers or changes priorities.
    /// Call on a blocking worker. A recycled slot is a miss as well.
    pub fn read_verified(
        &self,
        file_id: usize,
        offset: u64,
        buf: &mut [u8],
    ) -> anyhow::Result<usize> {
        let metadata = self.metadata.load_full().context("no metadata")?;
        let file = metadata.file_infos.get(file_id).context("invalid file")?;
        if offset >= file.len || buf.is_empty() {
            return Ok(0);
        }
        let piece = metadata
            .lengths()
            .compute_current_piece(offset, file.offset_in_torrent)
            .context("invalid offset")?;
        if !self.with_chunk_tracker(|ct| ct.get_have_pieces().as_slice()[piece.id.get_usize()])? {
            return Ok(0);
        }
        let len = (buf.len() as u64).min(file.len - offset).min(u64::from(piece.piece_remaining)) as usize;
        self.with_storage_and_file(file_id, |files, _| {
            match files.pread_exact_verified(file_id, offset, &mut buf[..len]) {
                Ok(()) => Ok(len),
                Err(error) if is_piece_not_available(&error) => Ok(0),
                Err(error) => Err(error),
            }
        }, &metadata)?
    }

    /// Save the verified part of a resume window. This performs disk I/O
    /// and must be called from a blocking worker. Never fetch missing data.
    pub fn persist_stream_range(
        &self,
        file_id: usize,
        range: std::ops::Range<u64>,
    ) -> anyhow::Result<()> {
        let metadata = self.metadata.load_full().context("no metadata")?;
        let file = metadata.file_infos.get(file_id).context("invalid file")?;
        let end = range.end.min(file.len);
        if range.start >= end {
            return Ok(());
        }
        let lengths = metadata.lengths();
        let len = u64::from(lengths.default_piece_length());
        let mut saved = false;
        for id in (file.offset_in_torrent + range.start) / len
            ..(file.offset_in_torrent + end).div_ceil(len)
        {
            let piece = lengths
                .validate_piece_index(id.try_into()?)
                .context("invalid piece")?;
            if self.with_storage_and_file(
                file_id,
                |files, _| files.persist_piece(file_id, piece),
                &metadata,
            )?? {
                self.with_chunk_tracker_mut(|chunks| {
                    chunks
                        .get_have_pieces_mut()
                        .set_temporary(piece.get_usize(), false);
                })?;
                saved = true;
            }
        }
        if saved {
            self.with_chunk_tracker_mut(|chunks| chunks.get_have_pieces_mut().flush(true))??;
        }
        Ok(())
    }

    pub fn stream_window_metadata(&self) -> Option<std::fs::Metadata> {
        self.with_state(|state| match state {
            crate::ManagedTorrentState::Paused(p) => p.files.window_metadata(),
            crate::ManagedTorrentState::Live(l) => l.files.window_metadata(),
            _ => None,
        })
    }

    /// No active reader can see this transition. Durable source files and
    /// the on-disk piece record need no edits when a window goes away.
    pub fn release_stream_window(&self) -> anyhow::Result<()> {
        self.with_state_mut(|state| {
            if let crate::ManagedTorrentState::Paused(paused) = state {
                if paused.streams.is_empty() {
                    for piece in paused.files.clear_window()? {
                        paused
                            .chunk_tracker
                            .forget_verified(piece, &paused.metadata.file_infos);
                    }
                }
            }
            Ok(())
        })
    }

    fn with_storage_and_file<F, R>(
        &self,
        file_id: usize,
        f: F,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<R>
    where
        F: FnOnce(&dyn TorrentStorage, &FileInfo) -> R,
    {
        self.with_state(|s| {
            let files = match s {
                crate::ManagedTorrentState::Paused(p) => &*p.files,
                crate::ManagedTorrentState::Live(l) => &*l.files,
                s => anyhow::bail!("with_storage_and_file: invalid state: {}", s.name()),
            };
            let fi = metadata.file_infos.get(file_id).context("invalid file")?;
            Ok(f(files, fi))
        })
    }

    fn streams(&self) -> anyhow::Result<Arc<TorrentStreams>> {
        self.with_state(|s| match s {
            crate::ManagedTorrentState::Paused(p) => Ok(p.streams.clone()),
            crate::ManagedTorrentState::Live(l) => Ok(l.streams.clone()),
            s => anyhow::bail!("streams: invalid state {}", s.name()),
        })
    }

    fn maybe_reconnect_needed_peers_for_file(&self, file_id: usize) -> bool {
        // If we have the full file, don't bother.
        if self.is_file_finished(file_id) {
            return false;
        }
        self.with_state(|state| {
            if let crate::ManagedTorrentState::Live(l) = &state {
                l.reconnect_all_not_needed_peers();
            }
        });
        true
    }

    fn is_file_finished(&self, file_id: usize) -> bool {
        let metadata = self.metadata.load();
        let metadata = match metadata.as_ref() {
            Some(r) => r,
            None => return false,
        };
        // TODO: would be nice to remove locking
        self.with_chunk_tracker(|ct| ct.is_file_finished(&metadata.file_infos[file_id]))
            .unwrap_or(false)
    }

    pub async fn stream(self: Arc<Self>, file_id: usize) -> anyhow::Result<FileStream> {
        let metadata = self
            .metadata
            .load_full()
            .context("torrent metadata is not resolved")?;
        let (fd_len, fd_offset) = self.with_storage_and_file(
            file_id,
            |_fd, fi| (fi.len, fi.offset_in_torrent),
            &metadata,
        )?;
        let streams = self.streams()?;
        // Cubo: no blocking permit is held here. Upstream keeps one for the
        // stream's whole life, but writing received chunks needs the same
        // permits: enough streams waiting for pieces stopped every piece
        // from being written, in every torrent.
        let s = FileStream {
            stream_id: streams.next_id(),
            streams: streams.clone(),
            file_id,
            position: 0,

            file_len: fd_len,
            file_torrent_abs_offset: fd_offset,
            torrent: self,
            metadata,
        };
        s.torrent.maybe_reconnect_needed_peers_for_file(file_id);
        streams.streams.insert(
            s.stream_id,
            StreamState {
                file_id,
                position: 0,
                reserve: 0..0,
                waker: None,
                file_len: fd_len,
                file_abs_offset: fd_offset,
            },
        );

        s.torrent.notify_new_pieces();
        debug!(stream_id = s.stream_id, file_id, "started stream");

        Ok(s)
    }
}

impl FileStream {
    /// Bounds read-ahead for a short HTTP range. The stream's reported file
    /// length is unchanged (the response still needs the full Content-Range).
    pub(crate) fn set_read_limit(&self, end: u64) {
        if let Some(mut reader) = self.streams.streams.get_mut(&self.stream_id) {
            reader.file_len = end.min(self.file_len);
        }
    }

    pub fn position(&self) -> u64 {
        self.position
    }

    fn advance(&mut self, diff: u64) {
        self.set_position(self.position + diff)
    }

    fn set_position(&mut self, new_pos: u64) {
        self.position = new_pos;
        self.streams
            .streams
            .get_mut(&self.stream_id)
            .unwrap()
            .value_mut()
            .position = new_pos;
    }

    pub fn len(&self) -> u64 {
        self.file_len
    }
}
