//! Coordinates piece download state by wrapping ChunkTracker with inflight piece tracking.
//!
//! This module provides the [`PieceTracker`] type which encapsulates the relationship between
//! queued pieces (in ChunkTracker) and in-flight pieces (being downloaded by a peer).
//!
//! The key invariant maintained is: a piece is in exactly one state at any time:
//! - HAVE (completed)
//! - QUEUED (available to download)
//! - IN_FLIGHT (currently being downloaded)
//! - NOT_NEEDED (not selected for download)

use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

use buffers::ByteBuf;
use librqbit_core::lengths::ValidPieceIndex;
use peer_binary_protocol::Piece;

use crate::{
    chunk_tracker::{ChunkMarkingResult, ChunkTracker},
    file_info::FileInfo,
    type_aliases::{FileInfos, FilePriorities, PeerHandle},
};

/// Where one block (16 KiB) of an in-flight piece stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    Free,
    Asked {
        peer: PeerHandle,
        /// How many peers have been asked for this block so far.
        copies: u8,
    },
    Received {
        from: PeerHandle,
    },
}

/// Tracks a piece currently being downloaded.
///
/// Usually one peer downloads the whole piece. A piece a stream needs next is
/// shared instead: every peer that has it takes the next free block, so it
/// arrives at the speed of the swarm rather than of whichever peer happened to
/// get it.
#[derive(Debug, Clone)]
pub struct InflightPiece {
    /// The peer that reserved (or last stole) the piece.
    pub peer: PeerHandle,
    pub started: Instant,
    /// Other peers that were asked for blocks of this piece.
    helpers: Vec<PeerHandle>,
    blocks: Vec<Block>,
    free: usize,
    /// No peer is committed to finishing this piece: whoever is free may take
    /// its remaining blocks.
    open: bool,
    /// Downloaded by one peer only, so a bad hash names the culprit.
    solo: bool,
    /// No use looking for late blocks before this.
    late_check_after: Instant,
}

impl InflightPiece {
    fn new(peer: PeerHandle, blocks: usize, open: bool, solo: bool) -> Self {
        let now = Instant::now();
        Self {
            peer,
            started: now,
            late_check_after: now,
            helpers: Vec::new(),
            blocks: vec![Block::Free; blocks],
            free: blocks,
            open,
            solo,
        }
    }

    fn includes(&self, peer: PeerHandle) -> bool {
        self.peer == peer || self.helpers.contains(&peer)
    }

    fn admit(&mut self, peer: PeerHandle) {
        if !self.includes(peer) {
            self.helpers.push(peer);
        }
    }

    fn take_free(&mut self, peer: PeerHandle) -> Option<u32> {
        if self.free == 0 {
            return None;
        }
        let index = self.blocks.iter().position(|b| *b == Block::Free)?;
        self.blocks[index] = Block::Asked { peer, copies: 1 };
        self.free -= 1;
        self.admit(peer);
        u32::try_from(index).ok()
    }

    /// Returns blocks for which `drop_block` holds to the free pool.
    fn free_blocks(&mut self, drop_block: impl Fn(PeerHandle) -> bool) -> usize {
        let mut freed = 0;
        for block in &mut self.blocks {
            if matches!(block, Block::Asked { peer, .. } if drop_block(*peer)) {
                *block = Block::Free;
                freed += 1;
            }
        }
        self.free += freed;
        freed
    }
}

/// A piece whose blocks have all arrived, about to be hash checked.
#[derive(Debug)]
pub struct CompletedPiece {
    /// How long the whole piece would have taken the peer that finished it,
    /// going by its share of the blocks.
    pub peer_time: Duration,
    /// Every peer that delivered a block of it.
    pub contributors: Vec<PeerHandle>,
}

/// A block to request next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlockPick {
    pub piece: ValidPieceIndex,
    pub block: u32,
    /// The piece was not in flight before this pick.
    pub reserved: bool,
}

/// Asking more peers than this for one block only wastes bandwidth.
const MAX_BLOCK_COPIES: u8 = 3;
/// How long a block is assumed to take a peer that has not shown its speed.
const UNPROVEN_PEER_LATENCY: Duration = Duration::from_millis(1500);
/// A duplicate request has to win by at least this much.
const DUPLICATE_MARGIN: Duration = Duration::from_millis(100);
/// After finding no late block in a piece, how long before looking again.
const LATE_CHECK_PAUSE: Duration = Duration::from_millis(50);

/// What a peer owes us and how quickly it has been answering, to estimate when
/// a given block will arrive.
#[derive(Debug, Default)]
struct PeerPace {
    /// Blocks requested and not received, oldest first. Peers answer in order.
    owed: VecDeque<(ValidPieceIndex, u32, Instant)>,
    /// Recent arrivals since the peer last had nothing to do, oldest first.
    arrivals: VecDeque<Instant>,
    /// Time per block the last time the peer ran out of requests.
    settled: Option<Duration>,
    round_trip: Option<Duration>,
}

impl PeerPace {
    const ARRIVALS: usize = 32;

    fn asked(&mut self, piece: ValidPieceIndex, block: u32, now: Instant) {
        if self.owed.is_empty() {
            if let Some(last) = self.arrivals.back().copied() {
                self.settled = self.time_per_block(last);
            }
            self.arrivals.clear();
        }
        self.owed.push_back((piece, block, now));
    }

    fn received(&mut self, piece: ValidPieceIndex, block: u32, now: Instant) {
        let Some(index) = self
            .owed
            .iter()
            .position(|(p, b, _)| *p == piece && *b == block)
        else {
            return;
        };
        let took = now.saturating_duration_since(self.owed[index].2);
        self.round_trip = Some(self.round_trip.map_or(took, |known| known.min(took)));
        // Anything asked for earlier was cancelled, or skipped by the peer.
        self.owed.drain(..=index);
        if self.arrivals.len() >= Self::ARRIVALS {
            self.arrivals.pop_front();
        }
        self.arrivals.push_back(now);
    }

    fn time_per_block(&self, now: Instant) -> Option<Duration> {
        let first = *self.arrivals.front()?;
        let gaps = u32::try_from(self.arrivals.len() - 1).ok()?;
        if gaps == 0 {
            return self.settled;
        }
        Some(now.saturating_duration_since(first) / gaps)
    }

    /// How many blocks to keep requested: enough to cover the round trip twice
    /// plus a little under half a second. More only builds a queue at the peer
    /// that everything a reader needs next has to wait behind.
    fn window(&self, now: Instant) -> Option<usize> {
        const SLACK: Duration = Duration::from_millis(400);
        const LEAST: usize = 4;
        let per_block = self.time_per_block(now)?.as_secs_f64().max(0.000_001);
        let covered = (self.round_trip? * 2 + SLACK).as_secs_f64();
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        Some(((covered / per_block).ceil() as usize).max(LEAST))
    }

    /// Time until the block at this place in the queue arrives; None if the
    /// peer has not shown its speed yet.
    fn expected(&self, place: usize, now: Instant) -> Option<Duration> {
        let queued = self.time_per_block(now)? * u32::try_from(place + 1).ok()?;
        let asked = self.owed.get(place).map_or(now, |(_, _, at)| *at);
        let travel = self
            .round_trip?
            .saturating_sub(now.saturating_duration_since(asked));
        Some(queued.max(travel))
    }
}

/// Result of attempting to acquire a piece.
#[derive(Debug)]
pub enum AcquireResult {
    /// A new piece was reserved from the queue.
    Reserved(ValidPieceIndex),
    /// A piece was stolen from a slower peer.
    Stolen {
        piece: ValidPieceIndex,
        from_peer: PeerHandle,
        /// Peers that were helping with it; their requests need cancelling too.
        helpers: Vec<PeerHandle>,
    },
    /// No pieces are available for this peer.
    NoneAvailable,
}

/// Parameters for acquiring a piece.
pub struct AcquireRequest<'a, I, P, S>
where
    I: Iterator<Item = ValidPieceIndex>,
    P: Fn(ValidPieceIndex) -> bool,
    S: Fn(ValidPieceIndex) -> bool,
{
    /// The peer requesting a piece.
    pub peer: PeerHandle,
    /// The peer's average piece download time (for steal calculations).
    pub peer_avg_time: Option<Duration>,
    /// Priority pieces to check first (e.g., for streaming).
    pub priority_pieces: I,
    /// What the open streams still have ahead of them. Queued pieces in here
    /// come before the rest: a movie resumed half-way needs its second half,
    /// and may never need the first again.
    pub ahead: &'a [std::ops::Range<u32>],
    /// File download priority ordering.
    pub file_priorities: &'a FilePriorities,
    /// File metadata for iterating pieces.
    pub file_infos: &'a FileInfos,
    /// Returns true if the peer has the given piece.
    pub peer_has_piece: P,
    /// Returns true if the piece can be stolen (e.g., not locked for writing).
    pub can_steal: S,
}

/// Coordinates piece download state.
///
/// Wraps a [`ChunkTracker`] with tracking of which pieces are currently being downloaded
/// (in-flight) and by which peer. This ensures that:
///
/// - A piece is assigned to one peer (unless stolen), except the pieces a
///   stream needs next, which every peer helps with
/// - Pieces are properly requeued when a peer dies
/// - State transitions maintain invariants
pub struct PieceTracker {
    chunks: ChunkTracker,
    inflight: HashMap<ValidPieceIndex, InflightPiece>,
    /// Pieces whose blocks have all arrived and whose hash is being checked.
    /// They are neither in flight nor downloaded, and must not be fetched again.
    checking: HashSet<ValidPieceIndex>,
    paces: HashMap<PeerHandle, PeerPace>,
    /// Peers that contributed to a shared piece with a bad hash. One of them
    /// sent bad data, so each downloads alone until a piece of its own checks
    /// out; the bad one is found (and dropped) that way.
    suspects: HashSet<PeerHandle>,
}

impl PieceTracker {
    // === CONSTRUCTION ===

    /// Create a new PieceTracker wrapping the given ChunkTracker.
    pub fn new(chunks: ChunkTracker) -> Self {
        Self {
            chunks,
            inflight: HashMap::new(),
            checking: HashSet::new(),
            paces: HashMap::new(),
            suspects: HashSet::new(),
        }
    }

    /// Read-only access to the underlying ChunkTracker.
    pub fn chunks(&self) -> &ChunkTracker {
        &self.chunks
    }

    pub(crate) fn chunks_mut(&mut self) -> &mut ChunkTracker {
        &mut self.chunks
    }

    /// Pieces currently being downloaded (owned by some peer).
    ///
    /// Callers releasing the tracker (e.g. on pause) can return their storage
    /// reservations instead of leaking them for the lifetime of the pause.
    pub fn inflight_pieces(&self) -> impl Iterator<Item = ValidPieceIndex> + '_ {
        self.inflight.keys().chain(self.checking.iter()).copied()
    }

    /// Consume the PieceTracker, requeuing any in-flight pieces.
    ///
    /// This is used when pausing a torrent - any pieces that were being downloaded
    /// need to be put back in the queue so they can be re-downloaded on resume.
    pub fn into_chunks(mut self) -> ChunkTracker {
        // Requeue all in-flight pieces so they'll be re-downloaded on resume
        for piece in self.inflight.into_keys().chain(self.checking) {
            self.chunks.mark_piece_broken_if_not_have(piece);
        }
        self.chunks
    }

    // === PIECE ACQUISITION ===

    /// Attempt to acquire a piece for the requesting peer.
    ///
    /// The acquisition strategy is:
    /// 1. Try to steal a piece from a peer that's 10x slower
    /// 2. Try to reserve a piece from the queue (priority pieces first)
    /// 3. Try to steal a piece from a peer that's 3x slower
    ///
    /// If `Stolen` is returned, the caller MUST call `peers.on_steal()` to notify
    /// the old peer and update counters.
    pub fn acquire_piece<I, P, S>(&mut self, mut req: AcquireRequest<I, P, S>) -> AcquireResult
    where
        I: Iterator<Item = ValidPieceIndex>,
        P: Fn(ValidPieceIndex) -> bool,
        S: Fn(ValidPieceIndex) -> bool,
    {
        // 1. Try steal with 10x threshold (very slow peer)
        if let Some(result) = self.try_steal(&req, 10.0) {
            return result;
        }

        // 2. Try reserve from priority_pieces then queued pieces
        // First check priority pieces that aren't already downloaded or in-flight
        for piece in &mut req.priority_pieces {
            if !self.chunks.is_piece_have(piece)
                && !self.inflight.contains_key(&piece)
                && !self.checking.contains(&piece)
                && (req.peer_has_piece)(piece)
            {
                return self.reserve_piece(piece, req.peer);
            }
        }

        // Then check naturally ordered queued pieces
        // Note: iter_queued_pieces only returns pieces in queue_pieces (not in-flight)
        let queued: Vec<_> = self
            .chunks
            .iter_queued_pieces(req.file_priorities, req.file_infos)
            .collect();

        let is_ahead =
            |piece: &ValidPieceIndex| req.ahead.iter().any(|range| range.contains(&piece.get()));
        let next = queued
            .iter()
            .filter(|piece| is_ahead(piece))
            .chain(&queued)
            .find(|piece| (req.peer_has_piece)(**piece));
        if let Some(piece) = next {
            return self.reserve_piece(*piece, req.peer);
        }

        // 3. Try steal with 3x threshold (moderately slow peer)
        if let Some(result) = self.try_steal(&req, 3.0) {
            return result;
        }

        AcquireResult::NoneAvailable
    }

    /// Reserve a piece: remove from queue, add to inflight.
    fn reserve_piece(&mut self, piece: ValidPieceIndex, peer: PeerHandle) -> AcquireResult {
        self.insert_inflight(piece, peer, false);
        AcquireResult::Reserved(piece)
    }

    fn insert_inflight(
        &mut self,
        piece: ValidPieceIndex,
        peer: PeerHandle,
        open: bool,
    ) -> &mut InflightPiece {
        self.chunks.reserve_needed_piece(piece);
        let blocks = self.chunks.get_lengths().chunks_per_piece(piece) as usize;
        let solo = self.suspects.contains(&peer);
        let entry = InflightPiece::new(peer, blocks, open, solo);
        self.inflight.insert(piece, entry);
        self.inflight.get_mut(&piece).expect("just inserted")
    }

    /// The next block this peer should fetch for a waiting reader.
    ///
    /// Each window is the range of pieces one stream reads next. All peers work
    /// on the first missing piece of every window, then the second, and so on.
    /// When nothing is left to ask for in a first missing piece, but a slower
    /// peer still owes a block this peer would deliver sooner, the block is
    /// requested again.
    pub fn pick_urgent_block(
        &mut self,
        peer: PeerHandle,
        windows: &[std::ops::Range<u32>],
        peer_has_piece: impl Fn(ValidPieceIndex) -> bool,
        now: Instant,
    ) -> Option<BlockPick> {
        if self.suspects.contains(&peer) {
            return None;
        }
        let lengths = *self.chunks.get_lengths();
        let missing: Vec<Vec<ValidPieceIndex>> = windows
            .iter()
            .map(|window| {
                window
                    .clone()
                    .filter_map(|index| lengths.validate_piece_index(index))
                    .filter(|piece| {
                        !self.chunks.is_piece_have(*piece) && !self.checking.contains(piece)
                    })
                    .collect()
            })
            .collect();
        let depth = missing.iter().map(Vec::len).max().unwrap_or(0);
        for depth in 0..depth {
            for piece in missing.iter().filter_map(|pieces| pieces.get(depth)) {
                if !peer_has_piece(*piece) {
                    continue;
                }
                let (reserved, entry) = match self.inflight.contains_key(piece) {
                    true => (false, self.inflight.get_mut(piece)?),
                    false => (true, self.insert_inflight(*piece, peer, true)),
                };
                if entry.solo && entry.peer != peer {
                    continue;
                }
                if let Some(block) = entry.take_free(peer) {
                    self.paces
                        .entry(peer)
                        .or_default()
                        .asked(*piece, block, now);
                    return Some(BlockPick {
                        piece: *piece,
                        block,
                        reserved,
                    });
                }
            }
            if depth == 0 {
                for piece in missing.iter().filter_map(|pieces| pieces.first()) {
                    if peer_has_piece(*piece)
                        && let Some(block) = self.take_late_block(*piece, peer, now)
                    {
                        return Some(BlockPick {
                            piece: *piece,
                            block,
                            reserved: false,
                        });
                    }
                }
            }
        }
        None
    }

    /// A block someone else was asked for that `peer` would still deliver
    /// sooner, going by how fast each of them has been answering.
    fn take_late_block(
        &mut self,
        piece: ValidPieceIndex,
        peer: PeerHandle,
        now: Instant,
    ) -> Option<u32> {
        let entry = self.inflight.get_mut(&piece)?;
        if entry.solo || now < entry.late_check_after {
            return None;
        }
        // Only a peer that has shown its speed can promise to be faster.
        let own = self.paces.get(&peer)?;
        let mine = own.expected(own.owed.len(), now)?;
        let paces = &self.paces;
        let latest = std::iter::once(&entry.peer)
            .chain(&entry.helpers)
            .filter(|other| **other != peer)
            .filter_map(|other| {
                let pace = paces.get(other)?;
                // The last block of this piece in that peer's queue.
                let (place, (_, block, at)) =
                    pace.owed.iter().enumerate().rev().find(|(_, (p, b, _))| {
                        *p == piece
                            && matches!(
                                entry.blocks.get(*b as usize),
                                Some(Block::Asked { peer: asked, copies, .. })
                                    if asked == other && *copies < MAX_BLOCK_COPIES
                            )
                    })?;
                let left = pace.expected(place, now).unwrap_or_else(|| {
                    // Overdue: the longer the silence, the longer it is
                    // likely to last.
                    let age = now.saturating_duration_since(*at);
                    UNPROVEN_PEER_LATENCY.checked_sub(age).unwrap_or(age / 2)
                });
                Some((*block, left))
            })
            .max_by_key(|(_, left)| *left)
            .filter(|(_, left)| *left > mine + (mine / 2).max(DUPLICATE_MARGIN));
        let Some((block, _)) = latest else {
            entry.late_check_after = now + LATE_CHECK_PAUSE;
            return None;
        };
        let slot = entry.blocks.get_mut(block as usize)?;
        let copies = match slot {
            Block::Asked { copies, .. } => *copies + 1,
            _ => return None,
        };
        *slot = Block::Asked { peer, copies };
        entry.admit(peer);
        self.paces.entry(peer).or_default().asked(piece, block, now);
        Some(block)
    }

    /// The next block of a piece this peer is already working through.
    pub fn next_block(
        &mut self,
        piece: ValidPieceIndex,
        peer: PeerHandle,
        now: Instant,
    ) -> Option<u32> {
        let entry = self.inflight.get_mut(&piece)?;
        if !entry.includes(peer) {
            return None;
        }
        let block = entry.take_free(peer)?;
        self.paces.entry(peer).or_default().asked(piece, block, now);
        Some(block)
    }

    /// Joins an in-flight piece that nobody is committed to finishing: a
    /// stream moved away from it, or a peer dropped its share.
    pub fn join_open_piece(
        &mut self,
        peer: PeerHandle,
        peer_has_piece: impl Fn(ValidPieceIndex) -> bool,
    ) -> Option<ValidPieceIndex> {
        let suspect = self.suspects.contains(&peer);
        let (piece, entry) = self.inflight.iter_mut().find(|(piece, entry)| {
            entry.open
                && entry.free > 0
                && (entry.peer == peer || !(entry.solo || suspect))
                && peer_has_piece(**piece)
        })?;
        entry.admit(peer);
        Some(*piece)
    }

    /// Try to steal a piece from a slower peer.
    fn try_steal<I, P, S>(
        &mut self,
        req: &AcquireRequest<I, P, S>,
        threshold: f64,
    ) -> Option<AcquireResult>
    where
        I: Iterator<Item = ValidPieceIndex>,
        P: Fn(ValidPieceIndex) -> bool,
        S: Fn(ValidPieceIndex) -> bool,
    {
        let my_avg = req.peer_avg_time?;
        let min_elapsed = Duration::from_secs_f64(my_avg.as_secs_f64() * threshold);

        // Find the slowest piece from another peer that exceeds threshold
        // and that the stealing peer actually has (can download)
        let (piece, old_peer, _) = self
            .inflight
            .iter()
            .filter(|(_, info)| info.peer != req.peer)
            .filter(|(p, _)| (req.peer_has_piece)(**p))
            .map(|(p, info)| (*p, info.peer, info.started.elapsed()))
            .filter(|(_, _, elapsed)| *elapsed >= min_elapsed)
            .max_by_key(|(_, _, elapsed)| *elapsed)?;

        // Check can_steal (e.g., per_piece_lock)
        if !(req.can_steal)(piece) {
            return None;
        }

        // Update ownership (piece stays in inflight, just changes owner)
        let solo = self.suspects.contains(&req.peer);
        let info = self.inflight.get_mut(&piece)?;
        info.peer = req.peer;
        info.started = Instant::now();
        info.open = false;
        info.solo = solo;
        info.free_blocks(|asked| asked != req.peer);
        let mut helpers = std::mem::take(&mut info.helpers);
        helpers.retain(|helper| *helper != req.peer && *helper != old_peer);

        Some(AcquireResult::Stolen {
            piece,
            from_peer: old_peer,
            helpers,
        })
    }

    // === PIECE COMPLETION ===

    /// Remove piece from inflight tracking (e.g., after all chunks received).
    ///
    /// Returns download duration if piece was in-flight.
    /// Note: Does NOT mark the piece as downloaded - caller should do hash check
    /// and then call `mark_piece_hash_ok` or `mark_piece_hash_failed`.
    pub fn take_inflight(&mut self, piece: ValidPieceIndex) -> Option<Duration> {
        let inflight = self.inflight.remove(&piece)?;
        Some(inflight.started.elapsed())
    }

    /// Whether a block arriving from this peer is still wanted.
    pub fn wants_block(&self, piece: ValidPieceIndex, block: u32, peer: PeerHandle) -> bool {
        self.inflight.get(&piece).is_some_and(|entry| {
            entry.includes(peer)
                && entry
                    .blocks
                    .get(block as usize)
                    .is_some_and(|block| !matches!(block, Block::Received { .. }))
        })
    }

    /// Keeps track of how fast a peer answers, whether or not the block it sent
    /// is still wanted.
    pub fn note_arrival(
        &mut self,
        piece: ValidPieceIndex,
        block: u32,
        peer: PeerHandle,
        now: Instant,
    ) {
        if let Some(pace) = self.paces.get_mut(&peer) {
            pace.received(piece, block, now);
        }
    }

    /// How many requests to keep in flight with this peer; None until it has
    /// shown its speed.
    pub fn request_window(&self, peer: PeerHandle, now: Instant) -> Option<usize> {
        self.paces.get(&peer)?.window(now)
    }

    /// Records a block that was written to disk. Returns the other peers still
    /// being asked for it, whose requests should be cancelled.
    pub fn block_received(
        &mut self,
        piece: ValidPieceIndex,
        block: u32,
        peer: PeerHandle,
        now: Instant,
    ) -> Vec<PeerHandle> {
        self.note_arrival(piece, block, peer, now);
        let Some(entry) = self.inflight.get_mut(&piece) else {
            return Vec::new();
        };
        let Some(slot) = entry.blocks.get_mut(block as usize) else {
            return Vec::new();
        };
        let previous = std::mem::replace(slot, Block::Received { from: peer });
        match previous {
            Block::Received { .. } => {
                *slot = previous;
                Vec::new()
            }
            Block::Free => {
                entry.free -= 1;
                Vec::new()
            }
            Block::Asked { copies, .. } => {
                if copies < 2 {
                    return Vec::new();
                }
                std::iter::once(entry.peer)
                    .chain(entry.helpers.iter().copied())
                    .filter(|other| *other != peer)
                    .collect()
            }
        }
    }

    /// Takes a piece whose blocks have all arrived out of flight.
    pub fn complete_inflight(
        &mut self,
        piece: ValidPieceIndex,
        peer: PeerHandle,
    ) -> Option<CompletedPiece> {
        let entry = self.inflight.remove(&piece)?;
        self.checking.insert(piece);
        let mut contributors: Vec<PeerHandle> = Vec::new();
        let mut delivered = 0u32;
        for block in &entry.blocks {
            if let Block::Received { from } = block {
                delivered += u32::from(*from == peer);
                if !contributors.contains(from) {
                    contributors.push(*from);
                }
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        let share = entry.blocks.len() as u32 / delivered.max(1);
        Some(CompletedPiece {
            peer_time: entry.started.elapsed() * share.max(1),
            contributors,
        })
    }

    /// The piece checked out: a peer that delivered all of it is trustworthy.
    pub fn trust(&mut self, contributors: &[PeerHandle]) {
        if let [peer] = contributors {
            self.suspects.remove(peer);
        }
    }

    /// The piece had a bad hash. Returns true when one peer sent all of it and
    /// is therefore to blame; otherwise all of them become suspects.
    pub fn blame(&mut self, contributors: &[PeerHandle]) -> bool {
        if contributors.len() < 2 {
            return true;
        }
        self.suspects.extend(contributors.iter().copied());
        false
    }

    /// The peer choked us, which drops every request it had not answered.
    /// Returns true if blocks became free for others to request.
    pub fn requests_dropped(&mut self, peer: PeerHandle) -> bool {
        if let Some(pace) = self.paces.get_mut(&peer) {
            pace.owed.clear();
        }
        let mut any = false;
        for entry in self.inflight.values_mut() {
            if entry.includes(peer) && entry.free_blocks(|asked| asked == peer) > 0 {
                entry.open = true;
                any = true;
            }
        }
        any
    }

    /// Mark piece as downloaded after successful hash verification.
    pub fn mark_piece_hash_ok(&mut self, piece: ValidPieceIndex) {
        self.checking.remove(&piece);
        self.chunks.mark_piece_downloaded(piece);
    }

    /// Mark piece as failed after hash verification failure - requeues the piece.
    pub fn mark_piece_hash_failed(&mut self, piece: ValidPieceIndex) {
        self.checking.remove(&piece);
        self.chunks.mark_piece_broken_if_not_have(piece);
    }

    /// Release all pieces owned by a peer (on peer death).
    ///
    /// Moves all pieces owned by the peer from IN_FLIGHT back to QUEUED.
    /// Returns the number of pieces released.
    #[allow(dead_code)]
    pub fn release_pieces_owned_by(&mut self, peer: PeerHandle) -> usize {
        self.release_pieces_owned_by_list(peer).len()
    }

    pub fn release_pieces_owned_by_list(&mut self, peer: PeerHandle) -> Vec<ValidPieceIndex> {
        self.paces.remove(&peer);
        self.suspects.remove(&peer);
        // Collect pieces to release (can't modify while iterating). A piece
        // other peers are helping with stays in flight with them.
        let mut pieces_to_release = Vec::new();
        for (piece, info) in &mut self.inflight {
            if !info.includes(peer) {
                continue;
            }
            info.helpers.retain(|helper| *helper != peer);
            if info.peer == peer {
                if info.helpers.is_empty() {
                    pieces_to_release.push(*piece);
                    continue;
                }
                info.peer = info.helpers.remove(0);
                info.open = true;
            }
            if info.free_blocks(|asked| asked == peer) > 0 {
                info.open = true;
            }
        }

        for piece in &pieces_to_release {
            self.inflight.remove(piece);
            self.chunks.mark_piece_broken_if_not_have(*piece);
        }
        pieces_to_release
    }

    // === QUERIES ===

    /// Get the inflight info for a piece, if it's currently being downloaded.
    #[allow(dead_code)]
    pub fn get_inflight(&self, piece: ValidPieceIndex) -> Option<&InflightPiece> {
        self.inflight.get(&piece)
    }

    /// Check if a piece is currently in-flight.
    #[allow(dead_code)]
    pub fn is_inflight(&self, piece: ValidPieceIndex) -> bool {
        self.inflight.contains_key(&piece)
    }

    /// Get the number of pieces currently in-flight.
    #[allow(dead_code)]
    pub fn inflight_count(&self) -> usize {
        self.inflight.len()
    }

    // === PASS-THROUGH METHODS ===

    /// Mark a chunk as downloaded. Returns the result indicating if the piece is complete.
    pub fn mark_chunk_downloaded(
        &mut self,
        piece: &Piece<ByteBuf<'_>>,
    ) -> Option<ChunkMarkingResult> {
        self.chunks.mark_chunk_downloaded(piece)
    }

    /// Update which files are selected for download.
    pub fn update_only_files(
        &mut self,
        file_infos: &FileInfos,
        new_only_files: &HashSet<usize>,
    ) -> anyhow::Result<crate::chunk_tracker::HaveNeededSelected> {
        let totals = self.chunks.update_only_files(file_infos, new_only_files)?;
        // A next-episode warm-up can release its selection just before
        // Play takes it over. The same reserved blocks and verifications
        // still own those pieces while file selection changes.
        for piece in self.inflight.keys().chain(&self.checking) {
            self.chunks.reserve_needed_piece(*piece);
        }
        Ok(totals)
    }

    /// Update per-file have bytes when a piece completes. Returns remaining bytes for the file.
    pub fn update_file_have_on_piece_completed(
        &mut self,
        piece_id: ValidPieceIndex,
        file_id: usize,
        file_info: &FileInfo,
    ) -> u64 {
        self.chunks
            .update_file_have_on_piece_completed(piece_id, file_id, file_info)
    }

    /// Flush the have pieces bitfield to disk.
    pub fn flush_have_pieces(&mut self, flush_async: bool) -> anyhow::Result<()> {
        self.chunks.get_have_pieces_mut().flush(flush_async)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bitv::BitV as BitVTrait, type_aliases::BF};
    use librqbit_core::lengths::Lengths;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn peer(id: u8) -> PeerHandle {
        SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, id)), 6881)
    }

    /// Create a simple ChunkTracker for testing.
    /// Creates a torrent with the specified number of pieces, all selected.
    fn make_test_chunk_tracker(num_pieces: u32) -> ChunkTracker {
        // Create a simple single-file torrent
        let piece_length = 16384u32; // 16KB pieces
        let total_length = piece_length as u64 * num_pieces as u64;

        let lengths = Lengths::new(total_length, piece_length).unwrap();

        let bf_len = lengths.piece_bitfield_bytes();

        // No pieces downloaded yet (empty have)
        let have = BF::from_boxed_slice(vec![0u8; bf_len].into_boxed_slice());

        // All pieces selected
        let mut selected = BF::from_boxed_slice(vec![0u8; bf_len].into_boxed_slice());
        for i in 0..num_pieces as usize {
            selected.set(i, true);
        }

        // Single file spanning all pieces
        let file_infos = vec![crate::file_info::FileInfo {
            relative_filename: "test.dat".into(),
            offset_in_torrent: 0,
            len: total_length,
            piece_range: 0..num_pieces,
            attrs: Default::default(),
        }];

        ChunkTracker::new(have.into_dyn(), selected, lengths, &file_infos).unwrap()
    }

    fn make_test_file_infos(num_pieces: u32) -> FileInfos {
        let piece_length = 16384u64;
        vec![crate::file_info::FileInfo {
            relative_filename: "test.dat".into(),
            offset_in_torrent: 0,
            len: piece_length * num_pieces as u64,
            piece_range: 0..num_pieces,
            attrs: Default::default(),
        }]
    }

    fn make_default_file_priorities(file_infos: &FileInfos) -> FilePriorities {
        (0..file_infos.len()).collect()
    }

    #[test]
    fn test_new_piece_tracker() {
        let chunks = make_test_chunk_tracker(10);
        let tracker = PieceTracker::new(chunks);
        assert_eq!(tracker.inflight_count(), 0);
    }

    #[test]
    fn reselecting_a_prefetched_episode_preserves_an_unfinished_piece() {
        let mut files = make_test_file_infos(1);
        files[0].len = 32_768;
        let lengths = Lengths::new(32_768, 32_768).unwrap();
        let have = BF::from_boxed_slice(vec![0u8].into_boxed_slice());
        let mut selected = have.clone();
        selected.set(0, true);
        let chunks = ChunkTracker::new(have.into_dyn(), selected, lengths, &files).unwrap();
        let mut tracker = PieceTracker::new(chunks);
        let piece = lengths.validate_piece_index(0).unwrap();
        let data = [1; 16_384];
        let now = Instant::now();
        tracker.reserve_piece(piece, peer(1));
        assert_eq!(tracker.next_block(piece, peer(1), now), Some(0));
        assert!(matches!(
            tracker.mark_chunk_downloaded(&Piece::from_data(0, 0, &data)),
            Some(ChunkMarkingResult::NotCompleted)
        ));
        tracker.block_received(piece, 0, peer(1), now);
        // The warm-up ends and the player opens the same episode.
        tracker.update_only_files(&files, &HashSet::new()).unwrap();
        tracker.update_only_files(&files, &HashSet::from([0])).unwrap();
        assert_eq!(tracker.next_block(piece, peer(1), now), Some(1));
        assert!(matches!(
            tracker.mark_chunk_downloaded(&Piece::from_data(0, 16_384, &data)),
            Some(ChunkMarkingResult::Completed)
        ));
        tracker.block_received(piece, 1, peer(1), now);
        let priority = make_default_file_priorities(&files);
        assert!(tracker.chunks().iter_queued_pieces(&priority, &files).next().is_none());
        tracker.complete_inflight(piece, peer(1)).unwrap();
        tracker.update_only_files(&files, &HashSet::new()).unwrap();
        tracker.update_only_files(&files, &HashSet::from([0])).unwrap();
        assert!(tracker.chunks().iter_queued_pieces(&priority, &files).next().is_none());
        assert!(!tracker.chunks().is_piece_have(piece));
        tracker.mark_piece_hash_ok(piece);
        assert!(tracker.chunks().is_piece_have(piece));
    }

    #[test]
    fn evicted_piece_is_requeued_and_progress_counters_are_reversed() {
        let mut chunks = make_test_chunk_tracker(2);
        let piece = chunks.get_lengths().validate_piece_index(0).unwrap();
        chunks.mark_piece_downloaded(piece);
        assert!(chunks.is_piece_have(piece));
        assert_eq!(chunks.get_hns().have_bytes, 16_384);
        assert_eq!(chunks.get_hns().needed_bytes, 16_384);

        chunks.invalidate_piece(piece);

        assert!(!chunks.is_piece_have(piece));
        assert_eq!(chunks.get_hns().have_bytes, 0);
        assert_eq!(chunks.get_hns().needed_bytes, 32_768);
        let file_infos = make_test_file_infos(2);
        let priorities = make_default_file_priorities(&file_infos);
        assert!(
            chunks
                .iter_queued_pieces(&priorities, &file_infos)
                .any(|queued| queued == piece)
        );
    }

    #[test]
    fn test_reserve_piece_from_queue() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true, // Peer has all pieces
            can_steal: |_| true,
        });

        // Should reserve piece 0 (first in queue)
        match result {
            AcquireResult::Reserved(piece) => {
                assert_eq!(piece.get(), 0);
                assert!(tracker.is_inflight(piece));
                assert_eq!(tracker.inflight_count(), 1);
            }
            _ => panic!("Expected Reserved, got {:?}", result),
        }
    }

    #[test]
    fn test_reserve_filters_by_peer_has_piece() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Peer only has piece 2 and later
        // Note: iter_queued_pieces iterates in order: first, last, middle
        // So for 0..5: 0, 4, 1, 2, 3
        // With filter >= 2, we get 4 first (skips 0, takes 4)
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |p| p.get() >= 2,
            can_steal: |_| true,
        });

        match result {
            AcquireResult::Reserved(piece) => {
                // Got piece 4 (first one peer has in iteration order)
                assert!(piece.get() >= 2, "Should have gotten a piece >= 2");
            }
            _ => panic!("Expected Reserved, got {:?}", result),
        }
    }

    #[test]
    fn test_complete_piece() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Reserve a piece first
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        let piece = match result {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        // Complete the piece (take_inflight + hash check + mark_piece_hash_ok)
        let duration = tracker.take_inflight(piece);
        assert!(duration.is_some());
        assert!(!tracker.is_inflight(piece));
        // Simulate successful hash check
        tracker.mark_piece_hash_ok(piece);
        assert!(tracker.chunks().is_piece_have(piece));
    }

    #[test]
    fn test_fail_piece_requeues() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Reserve piece 0
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        let piece = match result {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        assert!(tracker.is_inflight(piece));

        // Fail the piece (take_inflight + hash check fails + mark_piece_hash_failed)
        let duration = tracker.take_inflight(piece);
        assert!(duration.is_some());
        // Simulate failed hash check
        tracker.mark_piece_hash_failed(piece);

        // Should no longer be in-flight
        assert!(!tracker.is_inflight(piece));
        // Should not be in have
        assert!(!tracker.chunks().is_piece_have(piece));
        // Should be back in queue - verify by trying to reserve it again
        let result2 = tracker.acquire_piece(AcquireRequest {
            peer: peer(2),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |p| p == piece, // Only has the failed piece
            can_steal: |_| true,
        });

        match result2 {
            AcquireResult::Reserved(p) => assert_eq!(p, piece),
            _ => panic!("Expected piece to be re-reservable after fail"),
        }
    }

    #[test]
    fn test_release_pieces_owned_by_peer() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        let peer_a = peer(1);
        let peer_b = peer(2);

        // Peer A reserves first two pieces (order: 0, 4, 1, 2, 3)
        // So peer A gets pieces 0 and 4
        let piece_a1 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };
        let piece_a2 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        // Peer B reserves next piece
        let piece_b = match tracker.acquire_piece(AcquireRequest {
            peer: peer_b,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => p,
            _ => panic!("Expected Reserved"),
        };

        assert_eq!(tracker.inflight_count(), 3);
        assert!(tracker.is_inflight(piece_a1));
        assert!(tracker.is_inflight(piece_a2));
        assert!(tracker.is_inflight(piece_b));

        // Peer A dies
        let released = tracker.release_pieces_owned_by(peer_a);
        assert_eq!(released, 2);
        assert_eq!(tracker.inflight_count(), 1); // Only peer B's piece remains

        // Verify peer B's piece is still in-flight
        assert!(tracker.is_inflight(piece_b));
        // Verify peer A's pieces are no longer in-flight
        assert!(!tracker.is_inflight(piece_a1));
        assert!(!tracker.is_inflight(piece_a2));
    }

    #[test]
    fn test_into_chunks_requeues_inflight() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Reserve pieces 0 and 1
        tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });
        tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        assert_eq!(tracker.inflight_count(), 2);

        // Convert back to chunks (simulates pause)
        let chunks = tracker.into_chunks();

        // Create a new tracker and verify pieces are back in queue
        let mut new_tracker = PieceTracker::new(chunks);
        let result = new_tracker.acquire_piece(AcquireRequest {
            peer: peer(2),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        // Should get piece 0 again (was requeued)
        match result {
            AcquireResult::Reserved(p) => assert_eq!(p.get(), 0),
            _ => panic!("Expected to reserve piece 0 after into_chunks"),
        }
    }

    #[test]
    fn test_priority_pieces_checked_first() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Priority pieces: piece 3, then piece 2
        let piece3 = tracker
            .chunks()
            .get_lengths()
            .validate_piece_index(3)
            .unwrap();
        let piece2 = tracker
            .chunks()
            .get_lengths()
            .validate_piece_index(2)
            .unwrap();
        let priority = vec![piece3, piece2];

        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: priority.into_iter(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        });

        // Should get piece 3 (first priority piece)
        match result {
            AcquireResult::Reserved(p) => assert_eq!(p.get(), 3),
            _ => panic!("Expected Reserved(3), got {:?}", result),
        }
    }

    #[test]
    fn test_none_available_when_no_pieces() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        // Peer has no pieces
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer(1),
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| false, // Peer has nothing
            can_steal: |_| true,
        });

        match result {
            AcquireResult::NoneAvailable => {}
            _ => panic!("Expected NoneAvailable, got {:?}", result),
        }
    }

    #[test]
    fn test_take_inflight_nonexistent_piece_returns_none() {
        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);
        let piece = tracker
            .chunks()
            .get_lengths()
            .validate_piece_index(0)
            .unwrap();

        // Try to take a piece that's not in-flight
        let result = tracker.take_inflight(piece);
        assert!(result.is_none());
    }

    #[test]
    fn test_steal_only_pieces_peer_has() {
        // This test verifies the fix for a bug where try_steal didn't check
        // if the stealing peer actually has the piece in their bitfield.
        // Without this check, a peer could "steal" a piece they can't download,
        // leaving it stuck in inflight forever.

        let chunks = make_test_chunk_tracker(5);
        let mut tracker = PieceTracker::new(chunks);

        let file_infos = make_test_file_infos(5);
        let file_priorities = make_default_file_priorities(&file_infos);

        let peer_a = peer(1);
        let peer_b = peer(2);

        // Peer A reserves pieces 0 and 4 (first two in iteration order)
        let piece_0 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => {
                assert_eq!(p.get(), 0);
                p
            }
            _ => panic!("Expected Reserved"),
        };

        let piece_4 = match tracker.acquire_piece(AcquireRequest {
            peer: peer_a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |_| true,
            can_steal: |_| true,
        }) {
            AcquireResult::Reserved(p) => {
                assert_eq!(p.get(), 4);
                p
            }
            _ => panic!("Expected Reserved"),
        };

        // Sleep briefly so pieces become stealable
        std::thread::sleep(Duration::from_millis(5));

        // Peer B tries to acquire with:
        // - Very short avg_time (1ms) so 3x threshold = 3ms < 5ms elapsed
        // - peer_has_piece returns true ONLY for piece 4, NOT piece 0
        let result = tracker.acquire_piece(AcquireRequest {
            peer: peer_b,
            peer_avg_time: Some(Duration::from_millis(1)),
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &file_priorities,
            file_infos: &file_infos,
            peer_has_piece: |p| p.get() == 4, // Peer B only has piece 4
            can_steal: |_| true,
        });

        // Should steal piece 4 (which peer B has), NOT piece 0 (which peer B doesn't have)
        match result {
            AcquireResult::Stolen {
                piece, from_peer, ..
            } => {
                assert_eq!(piece, piece_4, "Should steal piece 4 (the one peer B has)");
                assert_eq!(from_peer, peer_a);
                // Verify piece 0 is still owned by peer A (wasn't stolen)
                assert_eq!(tracker.get_inflight(piece_0).unwrap().peer, peer_a);
            }
            _ => panic!("Expected Stolen, got {:?}", result),
        }
    }

    const BLOCKS: u32 = 4;

    /// Three pieces of four blocks each, so blocks can be shared.
    fn shared_tracker() -> PieceTracker {
        let piece_length = 16384 * BLOCKS;
        let total = u64::from(piece_length) * 3;
        let lengths = Lengths::new(total, piece_length).unwrap();
        let empty = || BF::from_boxed_slice(vec![0u8; lengths.piece_bitfield_bytes()].into());
        let mut selected = empty();
        for piece in 0..3 {
            selected.set(piece, true);
        }
        let file_infos = vec![crate::file_info::FileInfo {
            relative_filename: "test.dat".into(),
            offset_in_torrent: 0,
            len: total,
            piece_range: 0..3,
            attrs: Default::default(),
        }];
        PieceTracker::new(
            ChunkTracker::new(empty().into_dyn(), selected, lengths, &file_infos).unwrap(),
        )
    }

    fn pick(tracker: &mut PieceTracker, peer: PeerHandle, now: Instant) -> Option<(u32, u32)> {
        tracker
            .pick_urgent_block(peer, std::slice::from_ref(&(0..2)), |_| true, now)
            .map(|pick| (pick.piece.get(), pick.block))
    }

    fn piece(tracker: &PieceTracker, index: u32) -> ValidPieceIndex {
        tracker
            .chunks()
            .get_lengths()
            .validate_piece_index(index)
            .unwrap()
    }

    #[test]
    fn peers_share_an_urgent_piece_in_order() {
        let mut tracker = shared_tracker();
        let now = Instant::now();
        let picks: Vec<_> = (0..9u8)
            .map(|i| pick(&mut tracker, peer(1 + i % 2), now))
            .collect();
        let expected: Vec<_> = (0..8).map(|i| Some((i / BLOCKS, i % BLOCKS))).collect();
        assert_eq!(picks[..8], expected);
        assert_eq!(picks[8], None, "the window is fully requested");

        let first = piece(&tracker, 0);
        for block in 0..BLOCKS {
            let from = peer(1 + (block % 2) as u8);
            assert!(tracker.wants_block(first, block, from));
            assert!(tracker.block_received(first, block, from, now).is_empty());
            assert!(!tracker.wants_block(first, block, from));
        }
        let done = tracker.complete_inflight(first, peer(2)).unwrap();
        assert_eq!(done.contributors, [peer(1), peer(2)]);
    }

    #[test]
    fn a_piece_being_checked_is_not_fetched_again() {
        let mut tracker = shared_tracker();
        let now = Instant::now();
        for block in 0..BLOCKS {
            assert_eq!(pick(&mut tracker, peer(1), now), Some((0, block)));
        }
        let first = piece(&tracker, 0);
        for block in 0..BLOCKS {
            tracker.block_received(first, block, peer(1), now);
        }
        tracker.complete_inflight(first, peer(1)).unwrap();
        assert_eq!(pick(&mut tracker, peer(2), now), Some((1, 0)));

        // Pausing in the middle of the check must not lose the piece.
        let chunks = tracker.into_chunks();
        assert!(!chunks.is_piece_have(first));
        let mut tracker = PieceTracker::new(chunks);
        assert_eq!(pick(&mut tracker, peer(1), now), Some((0, 0)));
    }

    #[test]
    fn a_late_block_is_asked_from_a_faster_peer() {
        let mut tracker = shared_tracker();
        let (slow, fast) = (peer(1), peer(2));
        let start = Instant::now();
        assert_eq!(pick(&mut tracker, slow, start), Some((0, 0)));
        let picked: Vec<_> = (0..7).map(|_| pick(&mut tracker, fast, start)).collect();
        assert!(picked.iter().all(Option::is_some));
        // The fast peer delivers a block every 10 ms; the slow one nothing.
        let mut now = start;
        for (piece_index, block) in picked.into_iter().flatten() {
            now += Duration::from_millis(10);
            let piece = piece(&tracker, piece_index);
            assert!(tracker.block_received(piece, block, fast, now).is_empty());
        }
        assert_eq!(pick(&mut tracker, fast, now), Some((0, 0)));
        // One duplicate is enough while it is on its way.
        assert_eq!(pick(&mut tracker, fast, now), None);
        // Whoever is first wins; the other request is cancelled.
        let first = piece(&tracker, 0);
        now += Duration::from_millis(10);
        assert_eq!(tracker.block_received(first, 0, fast, now), [slow]);
        assert!(!tracker.wants_block(first, 0, slow));
    }

    #[test]
    fn a_choke_frees_the_blocks_it_dropped() {
        let mut tracker = shared_tracker();
        let now = Instant::now();
        assert_eq!(pick(&mut tracker, peer(1), now), Some((0, 0)));
        assert_eq!(pick(&mut tracker, peer(2), now), Some((0, 1)));
        assert!(tracker.requests_dropped(peer(1)));
        assert!(!tracker.requests_dropped(peer(1)));
        assert_eq!(pick(&mut tracker, peer(2), now), Some((0, 0)));
    }

    #[test]
    fn helpers_carry_on_when_the_owner_leaves() {
        let mut tracker = shared_tracker();
        let now = Instant::now();
        let first = piece(&tracker, 0);
        assert_eq!(pick(&mut tracker, peer(1), now), Some((0, 0)));
        assert_eq!(pick(&mut tracker, peer(1), now), Some((0, 1)));
        assert_eq!(pick(&mut tracker, peer(2), now), Some((0, 2)));
        tracker.block_received(first, 0, peer(1), now);
        assert!(tracker.release_pieces_owned_by_list(peer(1)).is_empty());
        assert_eq!(tracker.get_inflight(first).unwrap().peer, peer(2));
        // The delivered block stays; only the one still owed is asked again.
        assert_eq!(pick(&mut tracker, peer(2), now), Some((0, 1)));
        assert_eq!(pick(&mut tracker, peer(2), now), Some((0, 3)));
        // With nobody left the piece goes back to the queue.
        assert_eq!(tracker.release_pieces_owned_by_list(peer(2)), [first]);
        assert!(!tracker.is_inflight(first));
        assert_eq!(pick(&mut tracker, peer(3), now), Some((0, 0)));
    }

    #[test]
    fn a_bad_shared_piece_makes_its_peers_prove_themselves() {
        let mut tracker = shared_tracker();
        let now = Instant::now();
        let (a, b, honest) = (peer(1), peer(2), peer(3));
        assert!(tracker.blame(&[a]), "a sole contributor is to blame");
        assert!(!tracker.blame(&[a, b]));
        assert_eq!(pick(&mut tracker, a, now), None);
        assert_eq!(pick(&mut tracker, honest, now), Some((0, 0)));
        // A suspect gets a piece of its own, which others leave alone.
        let file_infos = make_test_file_infos(3);
        let priorities = make_default_file_priorities(&file_infos);
        let own = tracker.acquire_piece(AcquireRequest {
            peer: a,
            peer_avg_time: None,
            priority_pieces: std::iter::empty(),
            ahead: &[],
            file_priorities: &priorities,
            file_infos: &file_infos,
            peer_has_piece: |piece| piece.get() == 1,
            can_steal: |_| true,
        });
        assert!(matches!(own, AcquireResult::Reserved(piece) if piece.get() == 1));
        for block in 1..BLOCKS {
            assert_eq!(pick(&mut tracker, honest, now), Some((0, block)));
        }
        assert_eq!(pick(&mut tracker, honest, now), None);
        tracker.trust(&[a]);
        tracker.trust(&[b, honest]);
        assert!(!tracker.suspects.contains(&a));
        assert!(tracker.suspects.contains(&b));
    }

    #[test]
    fn what_is_ahead_of_the_viewer_comes_first() {
        let mut tracker = PieceTracker::new(make_test_chunk_tracker(10));
        let file_infos = make_test_file_infos(10);
        let priorities = make_default_file_priorities(&file_infos);
        let order: Vec<u32> = (0..10)
            .map(|_| {
                match tracker.acquire_piece(AcquireRequest {
                    peer: peer(1),
                    peer_avg_time: None,
                    priority_pieces: std::iter::empty(),
                    ahead: &[6..10],
                    file_priorities: &priorities,
                    file_infos: &file_infos,
                    peer_has_piece: |_| true,
                    can_steal: |_| true,
                }) {
                    AcquireResult::Reserved(piece) => piece.get(),
                    _ => panic!("nothing to fetch"),
                }
            })
            .collect();
        assert_eq!(order, [9, 6, 7, 8, 0, 1, 2, 3, 4, 5]);
    }
}
