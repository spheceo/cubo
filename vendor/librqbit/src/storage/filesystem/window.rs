//! A bounded scratch file for a large stream or season pack. Only *new*
//! writes go here. Existing verified bytes stay in the normal files.
//! Openings, indexes and resume points share a durable allowance. A slot becomes
//! recyclable only after verification. A read holds the slot until its
//! positioned I/O has finished, so a concurrent seek cannot splice bytes
//! from another piece into the response.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::File,
    ops::Range,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use bitvec::vec::BitVec;
use librqbit_core::lengths::{Lengths, ValidPieceIndex};
use parking_lot::RwLock;

use super::OurFileExt;
use crate::{TorrentMetadata, storage::PieceNotAvailable};

const MIB: u64 = 1024 * 1024;
const OPENING: u64 = 16 * MIB;
const TAIL: u64 = 8 * MIB;

pub(super) struct Window {
    lengths: Lengths,
    budget: u64,
    offsets: Vec<u64>,
    interiors: Vec<Range<u64>>,
    file: File,
    slots: RwLock<Slots>,
}

struct Slots {
    dirty: bool,
    // At the first reservation all verified data is durable. Charge
    // subsequent writes up front, including pieces still in flight.
    durable_left: Option<u64>,
    // Keep partial writes in the same backing file across retries.
    durable_writes: HashSet<ValidPieceIndex>,
    free: Vec<u64>,
    occupied: HashMap<ValidPieceIndex, Slot>,
    // The normal file is sparse here. Never fall through to it on a read
    // that raced a slot being retired.
    missing: BitVec,
    ready: VecDeque<ValidPieceIndex>,
    evicted: Vec<ValidPieceIndex>,
}

struct Slot {
    offset: u64,
    verified: bool,
}

impl Window {
    pub fn new(root: &Path, metadata: &TorrentMetadata, budget: u64) -> Result<Option<Self>> {
        let lengths = *metadata.lengths();
        let piece_len = u64::from(lengths.default_piece_length());
        // Extremely large pieces cannot provide enough independent slots
        // for simultaneous reads and verification. Keep normal storage.
        if budget / piece_len < 8 || lengths.total_length() <= budget {
            return Ok(None);
        }
        let interiors: Vec<_> = metadata
            .file_infos
            .iter()
            .filter(|f| !f.attrs.padding && f.len > budget)
            .map(|f| f.offset_in_torrent + OPENING..f.offset_in_torrent + f.len - TAIL)
            .collect();
        let offsets = metadata
            .file_infos
            .iter()
            .map(|f| f.offset_in_torrent)
            .collect();
        // An anonymous file is reclaimed even if Core is killed mid-playback.
        let file = tempfile::tempfile_in(root)?;
        Ok(Some(Self {
            lengths,
            budget,
            offsets,
            interiors,
            file,
            slots: RwLock::new(Slots {
                dirty: false,
                durable_left: None,
                durable_writes: HashSet::new(),
                free: (0..budget / piece_len)
                    .rev()
                    .map(|n| n * piece_len)
                    .collect(),
                occupied: HashMap::new(),
                missing: BitVec::repeat(false, lengths.total_pieces() as usize),
                ready: VecDeque::new(),
                evicted: Vec::new(),
            }),
        }))
    }

    pub fn metadata(&self) -> Option<std::fs::Metadata> {
        self.file.metadata().ok()
    }

    pub fn reserve(&self, piece: ValidPieceIndex, have_bytes: u64) -> bool {
        let start = self.lengths.piece_offset(piece);
        let len = u64::from(self.lengths.piece_length(piece));
        let i = self.interiors.partition_point(|r| r.end <= start);
        let interior = self
            .interiors
            .get(i)
            .is_some_and(|r| r.start <= start && r.end >= start + len);
        let mut slots = self.slots.write();
        if slots.occupied.contains_key(&piece) || slots.durable_writes.contains(&piece) {
            return true;
        }
        // Otherwise the opening and tail of *every* episode in a pack
        // stay on disk until the entire torrent becomes idle. Once full,
        // even a piece spanning files can use one ordinary scratch slot.
        let left = slots.durable_left.get_or_insert_with(|| self.budget.saturating_sub(have_bytes));
        if !interior && *left >= len {
            *left -= len;
            slots.durable_writes.insert(piece);
            return true;
        }
        let offset = if let Some(offset) = slots.free.pop() {
            offset
        } else if let Some(old) = slots.ready.pop_front() {
            let previous = slots.occupied.remove(&old).expect("queued slot");
            debug_assert!(previous.verified);
            slots.missing.set(old.get_usize(), true);
            slots.evicted.push(old);
            previous.offset
        } else {
            // All slots have writers. The next completion wakes the peers.
            return false;
        };
        slots.missing.set(piece.get_usize(), false);
        slots.dirty = true;
        slots.occupied.insert(
            piece,
            Slot {
                offset,
                verified: false,
            },
        );
        true
    }

    pub fn release(&self, piece: ValidPieceIndex) {
        let mut slots = self.slots.write();
        if slots
            .occupied
            .get(&piece)
            .is_some_and(|slot| !slot.verified)
        {
            let slot = slots.occupied.remove(&piece).unwrap();
            slots.free.push(slot.offset);
            slots.missing.set(piece.get_usize(), true);
        }
    }

    pub fn complete(&self, piece: ValidPieceIndex) -> bool {
        let mut slots = self.slots.write();
        let Some(slot) = slots.occupied.get_mut(&piece) else {
            return false;
        };
        if !slot.verified {
            slot.verified = true;
            slots.ready.push_back(piece);
        }
        true
    }

    pub fn evicted(&self) -> Vec<ValidPieceIndex> {
        std::mem::take(&mut self.slots.write().evicted)
    }

    /// None delegates to the normal file. Hashing must be able to read a
    /// piece before it is verified, whereas streaming and upload must not.
    pub fn access<T>(
        &self,
        file: usize,
        offset: u64,
        len: usize,
        verified: bool,
        op: impl FnOnce(&File, u64) -> Result<T>,
    ) -> Result<Option<T>> {
        if len == 0 {
            return Ok(None);
        }
        let base = *self.offsets.get(file).context("bad file index")?;
        let current = self
            .lengths
            .compute_current_piece(offset, base)
            .context("bad piece offset")?;
        let slots = self.slots.read();
        let Some(slot) = slots.occupied.get(&current.id) else {
            if slots.missing[current.id.get_usize()] {
                return Err(PieceNotAvailable.into());
            }
            return Ok(None);
        };
        if verified && !slot.verified {
            return Err(PieceNotAvailable.into());
        }
        ensure!(
            len <= current.piece_remaining as usize,
            "cross-piece scratch I/O"
        );
        let relative = base + offset - self.lengths.piece_offset(current.id);
        op(&self.file, slot.offset + relative).map(Some)
    }

    /// Copy one verified piece at the resume point back through the same
    /// open file that the torrent writes. A crash before the next bitfield
    /// flush can only leave extra data that will be fetched again.
    pub fn persist(&self, piece: ValidPieceIndex, file: usize, target: &File) -> Result<bool> {
        let start = self.lengths.piece_offset(piece);
        let mut remaining = u64::from(self.lengths.piece_length(piece));
        let base = *self.offsets.get(file).context("bad file index")?;
        // Pin just this piece by removing it from the recyclable queue.
        // No slot lock during disk I/O. Other streams can still progress.
        // The torrent state read lock excludes pause/clear while saving.
        let offset = {
            let mut slots = self.slots.write();
            let Some(index) = slots.ready.iter().position(|id| *id == piece) else {
                return Ok(false);
            };
            // A spilled boundary may span two files. It can only be
            // copied back as a whole, so leave it in scratch.
            if start < base || self.offsets.get(file + 1).is_some_and(|end| start + remaining > *end) {
                return Ok(false);
            }
            let Some(left) = slots.durable_left.as_mut() else { return Ok(false) };
            if *left < remaining {
                return Ok(false);
            }
            *left -= remaining;
            slots.ready.remove(index);
            slots.occupied[&piece].offset
        };
        let mut copy = || -> Result<()> {
            let mut buffer = vec![0; (64 * 1024).min(remaining as usize)];
            let mut done = 0;
            while remaining != 0 {
                let count = buffer.len().min(remaining as usize);
                self.file.pread_exact(offset + done, &mut buffer[..count])?;
                target.pwrite_all(start - base + done, &buffer[..count])?;
                remaining -= count as u64;
                done += count as u64;
            }
            Ok(())
        };
        let result = copy();
        let mut slots = self.slots.write();
        if let Err(error) = result {
            slots.ready.push_front(piece);
            return Err(error);
        }
        let saved = slots.occupied.remove(&piece).expect("pinned piece");
        slots.free.push(saved.offset);
        Ok(true)
    }

    /// Called with the torrent paused and no active readers.
    pub fn clear(&self) -> Result<Vec<ValidPieceIndex>> {
        let mut slots = self.slots.write();
        if slots.dirty {
            self.file.set_len(0)?;
            slots.dirty = false;
            for (piece, slot) in std::mem::take(&mut slots.occupied) {
                slots.free.push(slot.offset);
                slots.missing.set(piece.get_usize(), true);
                if slot.verified {
                    slots.evicted.push(piece);
                }
            }
            slots.ready.clear();
        }
        Ok(std::mem::take(&mut slots.evicted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::is_piece_not_available;
    const LEN: u64 = 16_384;

    // A two-slot ring with the first and last pieces in normal storage.
    fn window() -> Window {
        Window {
            lengths: Lengths::new(8 * LEN, LEN as u32).unwrap(),
            budget: 2 * LEN,
            offsets: vec![0],
            interiors: vec![LEN..7 * LEN],
            file: tempfile::tempfile().unwrap(),
            slots: RwLock::new(Slots {
                dirty: false,
                durable_left: None,
                durable_writes: HashSet::new(),
                free: vec![LEN, 0],
                occupied: HashMap::new(),
                missing: BitVec::repeat(false, 8),
                ready: VecDeque::new(),
                evicted: Vec::new(),
            }),
        }
    }

    fn put(window: &Window, id: u32, byte: u8) -> ValidPieceIndex {
        let piece = window.lengths.validate_piece_index(id).unwrap();
        assert!(window.reserve(piece, 0));
        window
            .access(
                0,
                u64::from(id) * LEN,
                LEN as usize,
                false,
                |file, offset| file.pwrite_all(offset, &vec![byte; LEN as usize]),
            )
            .unwrap()
            .expect("scratch storage");
        piece
    }

    fn get(window: &Window, id: u32) -> Result<Option<u8>> {
        window.access(0, u64::from(id) * LEN + 17, 1, true, |file, offset| {
            let mut byte = [0];
            file.pread_exact(offset, &mut byte)?;
            Ok(byte[0])
        })
    }

    #[test]
    fn only_verified_slots_are_read_or_recycled() {
        let w = window();
        assert_eq!(get(&w, 0).unwrap(), None);
        assert_eq!(get(&w, 7).unwrap(), None);
        let first = put(&w, 1, 1);
        let second = put(&w, 2, 2);
        let third = w.lengths.validate_piece_index(3).unwrap();
        assert!(!w.reserve(third, 0));
        assert!(is_piece_not_available(&get(&w, 1).unwrap_err()));
        assert!(w.complete(first));
        assert_eq!(get(&w, 1).unwrap(), Some(1));
        put(&w, 3, 3);
        assert_eq!(w.evicted(), [first]);
        assert!(is_piece_not_available(&get(&w, 1).unwrap_err()));
        assert!(w.complete(third));
        assert_eq!(get(&w, 3).unwrap(), Some(3));
        w.release(second);
        assert!(is_piece_not_available(&get(&w, 2).unwrap_err()));
        assert_eq!(put(&w, 1, 4), first);
        assert!(w.complete(first));
        assert_eq!(get(&w, 1).unwrap(), Some(4));
        assert_eq!(w.metadata().unwrap().len(), 2 * LEN);
        let cleared = w.clear().unwrap();
        assert_eq!(cleared.len(), 2);
        assert!(cleared.contains(&third) && cleared.contains(&first));
        assert_eq!(w.metadata().unwrap().len(), 0);
        assert!(is_piece_not_available(&get(&w, 3).unwrap_err()));
        assert!(w.clear().unwrap().is_empty());
    }

    #[test]
    fn pack_edges_and_resumes_share_the_remaining_durable_space() {
        let w = window();
        let first = w.lengths.validate_piece_index(0).unwrap();
        // A verified piece pre-dates this handle. One more fits.
        assert!(w.reserve(first, LEN));
        assert!(w.reserve(first, LEN)); // retry
        assert_eq!(get(&w, 0).unwrap(), None);
        let last = put(&w, 7, 42);
        assert!(w.complete(last));
        assert_eq!(get(&w, 7).unwrap(), Some(42));
        let middle = put(&w, 3, 5);
        assert!(w.complete(middle));
        let target = tempfile::tempfile().unwrap();
        assert!(!w.persist(middle, 0, &target).unwrap());
        assert_eq!(target.metadata().unwrap().len(), 0);
        assert_eq!(w.clear().unwrap().len(), 2);
        // Releasing temporary data must not reset the durable allowance.
        assert!(w.reserve(first, 0));
        assert_eq!(get(&w, 0).unwrap(), None);
        put(&w, 7, 17);
    }

    #[test]
    fn a_spilled_piece_spanning_two_episodes_stays_whole() {
        let mut w = window();
        w.offsets = vec![0, LEN / 2];
        let first = w.lengths.validate_piece_index(0).unwrap();
        assert!(w.reserve(first, 2 * LEN));
        for file in 0..2 {
            w.access(file, 0, LEN as usize / 2, false, |f, offset| {
                f.pwrite_all(offset, &vec![file as u8 + 8; LEN as usize / 2])
            }).unwrap().unwrap();
        }
        assert!(w.complete(first));
        let target = tempfile::tempfile().unwrap();
        for file in 0..2 {
            let mut byte = [0];
            w.access(file, 0, 1, true, |f, offset| f.pread_exact(offset, &mut byte))
                .unwrap().unwrap();
            assert_eq!(byte[0], file as u8 + 8);
            assert!(!w.persist(first, file, &target).unwrap());
        }
        assert_eq!(w.clear().unwrap(), [first]);
        assert!(is_piece_not_available(&get(&w, 0).unwrap_err()));
    }

    #[test]
    fn resume_survives_slot_reuse_and_release() {
        let w = window();
        let durable = tempfile::tempfile().unwrap();
        let first = put(&w, 3, 17);
        assert!(!w.persist(first, 0, &durable).unwrap());
        w.complete(first);
        assert!(w.persist(first, 0, &durable).unwrap());
        assert_eq!(get(&w, 3).unwrap(), None);
        let other = put(&w, 5, 22);
        w.release(other);
        assert!(w.clear().unwrap().is_empty());
        assert_eq!(w.metadata().unwrap().len(), 0);
        let mut bytes = vec![0; LEN as usize];
        durable.pread_exact(3 * LEN, &mut bytes).unwrap();
        assert!(bytes.iter().all(|&byte| byte == 17));
    }
}
