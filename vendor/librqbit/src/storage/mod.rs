//! Storage engine for torrent data.
//!
//! This is deliberately sync, not async by design, for several reasons.
//!
//! Reason 1. Performance: avoiding copying.
//!
//! Torrent files are large so memcpy costs can compound. Tokio FS does all file writes in a thread
//! pool. To do those writes it has a buffer per file. When you call e.g. "write", your request is first
//! memcpy'ed to that buffer, and only then written to the file.
//!
//! On the write path (download), we write straight from the peer's socket buffer into the file.
//! On the read path (upload), we read straight into the peer's socket buffer also.
//!
//! Reason 2. Memory use: memory bloat would be a problem if tokio::fs was used.
//!
//! The said buffers above default to 2MB. We have a lot of files open, so this can compound into a pretty large
//! memory use.
//!
//! Reason 3. Performance: advanced FS APIs.
//!
//! We use positioned vectored writes (pwritev). Tokio doesn't support that.
//! Positioned so that writing can be done to files in parallel without locks.
//! Vectored so that we issue 1 write call for a potentially non-contiguous chunk.

pub mod filesystem;

#[cfg(feature = "storage_examples")]
pub mod examples;

#[cfg(feature = "storage_middleware")]
pub mod middleware;

use std::{
    any::{Any, TypeId},
    io::IoSlice,
    path::Path,
};

use librqbit_core::lengths::ValidPieceIndex;

use crate::torrent_state::{ManagedTorrentShared, TorrentMetadata};

#[derive(Debug, thiserror::Error)]
#[error("librqbit piece is not available in bounded storage")]
pub struct PieceNotAvailable;

pub const PIECE_NOT_AVAILABLE: &str = "librqbit piece is not available in bounded storage";

pub fn is_piece_not_available(error: &anyhow::Error) -> bool {
    error.downcast_ref::<PieceNotAvailable>().is_some()
        || error.chain().any(|cause| cause.to_string() == PIECE_NOT_AVAILABLE)
}

pub trait StorageFactory: Send + Sync + Any {
    type Storage: TorrentStorage;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<Self::Storage>;
    fn create_and_init(
        &self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<Self::Storage> {
        let mut storage = self.create(shared, metadata)?;
        storage.init(shared, metadata)?;
        Ok(storage)
    }

    fn is_type_id(&self, type_id: TypeId) -> bool {
        Self::type_id(self) == type_id
    }
    fn clone_box(&self) -> BoxStorageFactory;
}

pub type BoxStorageFactory = Box<dyn StorageFactory<Storage = Box<dyn TorrentStorage>>>;

pub trait StorageFactoryExt {
    fn boxed(self) -> BoxStorageFactory;
}

impl<SF: StorageFactory> StorageFactoryExt for SF {
    fn boxed(self) -> BoxStorageFactory {
        struct Wrapper<SF> {
            sf: SF,
        }

        impl<SF: StorageFactory> StorageFactory for Wrapper<SF> {
            type Storage = Box<dyn TorrentStorage>;

            fn create(
                &self,
                shared: &ManagedTorrentShared,
                metadata: &TorrentMetadata,
            ) -> anyhow::Result<Self::Storage> {
                let s = self.sf.create(shared, metadata)?;
                Ok(Box::new(s))
            }

            fn is_type_id(&self, type_id: TypeId) -> bool {
                self.sf.type_id() == type_id
            }

            fn clone_box(&self) -> BoxStorageFactory {
                self.sf.clone_box()
            }
        }

        Box::new(Wrapper { sf: self })
    }
}

impl<U: StorageFactory + ?Sized> StorageFactory for Box<U> {
    type Storage = U::Storage;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<U::Storage> {
        (**self).create(shared, metadata)
    }

    fn clone_box(&self) -> BoxStorageFactory {
        (**self).clone_box()
    }
}

pub trait TorrentStorage: Send + Sync {
    /// When true, only pieces requested by an active stream are scheduled;
    /// selected-file completion must not make the downloader fill the rest.
    fn streaming_only(&self) -> bool {
        false
    }

    /// Account for anonymous scratch storage outside the directory tree.
    fn window_metadata(&self) -> Option<std::fs::Metadata> {
        None
    }

    /// Reserve physical space before the first bytes of a piece are written.
    /// Returning false asks the torrent to requeue the piece without failing.
    fn try_reserve_piece(&self, _piece_index: ValidPieceIndex, _have_bytes: u64) -> anyhow::Result<bool> {
        Ok(true)
    }

    /// Releases a reservation for a piece that failed validation.
    fn release_piece_reservation(&self, _piece_index: ValidPieceIndex) {}

    /// Completed pieces evicted by a bounded storage backend. The torrent
    /// invalidates these under its piece-tracker lock before scheduling more.
    fn take_evicted_pieces(&self) -> Vec<ValidPieceIndex> {
        Vec::new()
    }

    // Create/open files etc.
    fn init(
        &mut self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()>;

    /// Given a file_id (which you can get more info from in init_storage() through torrent info)
    /// read buf.len() bytes into buf at offset.
    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()>;

    /// Read bytes while allowing bounded storage to report an evicted piece
    /// distinctly from ordinary I/O failure.
    fn pread_exact_verified(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        self.pread_exact(file_id, offset, buf)
    }

    /// Given a file_id (which you can get more info from in init_storage() through torrent info)
    /// write buf.len() bytes into the file at offset.
    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()>;

    fn pwrite_all_vectored(
        &self,
        file_id: usize,
        offset: u64,
        bufs: [IoSlice<'_>; 2],
    ) -> anyhow::Result<usize> {
        let mut offset = offset;
        let mut size = 0;

        for ioslice in bufs {
            self.pwrite_all(file_id, offset, &ioslice)?;
            offset += ioslice.len() as u64;
            size += ioslice.len();
        }

        Ok(size)
    }

    /// Remove a file from the storage. If not supported, or it doesn't matter, just return Ok(())
    fn remove_file(&self, file_id: usize, filename: &Path) -> anyhow::Result<()>;

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()>;

    /// E.g. for filesystem backend ensure that the file has a certain length, and grow/shrink as needed.
    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()>;

    /// Replace the current storage with a dummy, and return a new one that should be used instead.
    /// This is used to make the underlying object useless when e.g. pausing the torrent.
    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>>;

    /// Called after verification with the tracker locked. Return true for
    /// temporary bytes which must never appear in a restart snapshot.
    fn on_piece_completed(&self, _piece: ValidPieceIndex) -> bool {
        false
    }

    /// Retain a verified scratch piece in the normal file for resume.
    fn persist_piece(&self, _file: usize, _piece: ValidPieceIndex) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// Release the temporary playback window of an idle, paused torrent.
    fn clear_window(&self) -> anyhow::Result<Vec<ValidPieceIndex>> {
        Ok(Vec::new())
    }
}

impl<U: TorrentStorage + ?Sized> TorrentStorage for Box<U> {
    fn streaming_only(&self) -> bool {
        (**self).streaming_only()
    }

    fn window_metadata(&self) -> Option<std::fs::Metadata> {
        (**self).window_metadata()
    }

    fn try_reserve_piece(&self, piece_index: ValidPieceIndex, have_bytes: u64) -> anyhow::Result<bool> {
        (**self).try_reserve_piece(piece_index, have_bytes)
    }

    fn take_evicted_pieces(&self) -> Vec<ValidPieceIndex> {
        (**self).take_evicted_pieces()
    }

    fn release_piece_reservation(&self, piece_index: ValidPieceIndex) {
        (**self).release_piece_reservation(piece_index)
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        (**self).pread_exact(file_id, offset, buf)
    }

    fn pread_exact_verified(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        (**self).pread_exact_verified(file_id, offset, buf)
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        (**self).pwrite_all(file_id, offset, buf)
    }

    fn remove_file(&self, file_id: usize, filename: &Path) -> anyhow::Result<()> {
        (**self).remove_file(file_id, filename)
    }

    fn ensure_file_length(&self, file_id: usize, length: u64) -> anyhow::Result<()> {
        (**self).ensure_file_length(file_id, length)
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        (**self).take()
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        (**self).remove_directory_if_empty(path)
    }

    fn init(
        &mut self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        (**self).init(shared, metadata)
    }

    fn on_piece_completed(&self, piece: ValidPieceIndex) -> bool {
        (**self).on_piece_completed(piece)
    }
    fn persist_piece(&self, file: usize, piece: ValidPieceIndex) -> anyhow::Result<bool> {
        (**self).persist_piece(file, piece)
    }
    fn clear_window(&self) -> anyhow::Result<Vec<ValidPieceIndex>> {
        (**self).clear_window()
    }
}
