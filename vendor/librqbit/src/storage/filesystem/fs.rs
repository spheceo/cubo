use std::{
    fs::OpenOptions,
    io::IoSlice,
    path::{Path, PathBuf},
};

use anyhow::Context;
use tracing::warn;

use crate::{
    storage::{StorageFactoryExt, filesystem::opened_file::OurFileExt},
    torrent_state::{ManagedTorrentShared, TorrentMetadata},
};

use crate::storage::{StorageFactory, TorrentStorage};

use super::{opened_file::OpenedFile, window::Window};
use librqbit_core::lengths::ValidPieceIndex;
use std::sync::Arc;

#[derive(Default, Clone, Copy)]
pub struct FilesystemStorageFactory {
    window_bytes: Option<u64>,
}

impl FilesystemStorageFactory {
    /// Keep verified pieces in ordinary sparse files, but fetch only what
    /// readers request. Other users (including seeders) still download in full.
    pub fn for_streaming(window_bytes: u64) -> Self {
        Self {
            window_bytes: Some(window_bytes),
        }
    }
}

impl StorageFactory for FilesystemStorageFactory {
    type Storage = FilesystemStorage;

    fn create(
        &self,
        shared: &ManagedTorrentShared,
        _metadata: &TorrentMetadata,
    ) -> anyhow::Result<FilesystemStorage> {
        Ok(FilesystemStorage {
            output_folder: shared.options.output_folder.clone(),
            opened_files: Default::default(),
            window: None,
            window_bytes: self.window_bytes,
        })
    }

    fn clone_box(&self) -> crate::storage::BoxStorageFactory {
        self.boxed()
    }
}

pub struct FilesystemStorage {
    window: Option<Arc<Window>>,
    window_bytes: Option<u64>,
    pub(crate) output_folder: PathBuf,
    pub(crate) opened_files: Vec<OpenedFile>,
}

impl FilesystemStorage {
    fn read_at(
        &self,
        file_id: usize,
        offset: u64,
        buf: &mut [u8],
        verified: bool,
    ) -> anyhow::Result<()> {
        let source = self
            .opened_files
            .get(file_id)
            .context("no such file")?
            .lock_read()?;
        if let Some(window) = &self.window {
            if window.access(file_id, offset, buf.len(), verified, |file, pos| file.pread_exact(pos, buf))?.is_some() {
                return Ok(());
            }
        }
        source.pread_exact(offset, buf)
    }

    pub(crate) fn take_fs(&self) -> anyhow::Result<Self> {
        Ok(Self {
            window_bytes: self.window_bytes,
            window: self.window.clone(),
            opened_files: self
                .opened_files
                .iter()
                .map(|f| f.take_clone())
                .collect::<anyhow::Result<Vec<_>>>()?,
            output_folder: self.output_folder.clone(),
        })
    }
}

impl TorrentStorage for FilesystemStorage {
    fn streaming_only(&self) -> bool {
        self.window_bytes.is_some()
    }

    fn window_metadata(&self) -> Option<std::fs::Metadata> {
        self.window.as_ref()?.metadata()
    }

    fn try_reserve_piece(&self, piece: ValidPieceIndex, have_bytes: u64) -> anyhow::Result<bool> {
        Ok(self
            .window
            .as_ref()
            .is_none_or(|window| window.reserve(piece, have_bytes)))
    }

    fn release_piece_reservation(&self, piece: ValidPieceIndex) {
        if let Some(window) = &self.window {
            window.release(piece);
        }
    }

    fn on_piece_completed(&self, piece: ValidPieceIndex) -> bool {
        self.window
            .as_ref()
            .is_some_and(|window| window.complete(piece))
    }

    fn take_evicted_pieces(&self) -> Vec<ValidPieceIndex> {
        self.window
            .as_ref()
            .map_or_else(Vec::new, |window| window.evicted())
    }

    fn persist_piece(&self, file: usize, piece: ValidPieceIndex) -> anyhow::Result<bool> {
        let Some(window) = &self.window else { return Ok(false) };
        let target = self.opened_files.get(file).context("no such file")?.lock_read()?;
        window.persist(piece, file, &target)
    }

    fn clear_window(&self) -> anyhow::Result<Vec<ValidPieceIndex>> {
        self.window
            .as_ref()
            .map_or_else(|| Ok(Vec::new()), |window| window.clear())
    }

    fn pread_exact(&self, file_id: usize, offset: u64, buf: &mut [u8]) -> anyhow::Result<()> {
        self.read_at(file_id, offset, buf, false)
    }

    fn pread_exact_verified(
        &self,
        file_id: usize,
        offset: u64,
        buf: &mut [u8],
    ) -> anyhow::Result<()> {
        self.read_at(file_id, offset, buf, true)
    }

    fn pwrite_all(&self, file_id: usize, offset: u64, buf: &[u8]) -> anyhow::Result<()> {
        let of = self.opened_files.get(file_id).context("no such file")?;
        #[cfg(windows)]
        let target = of.try_mark_sparse()?;
        #[cfg(not(windows))]
        let target = of.lock_read()?;
        if let Some(window) = &self.window {
            if let Some(result) = window.access(file_id, offset, buf.len(), false,
                |file, pos| file.pwrite_all(pos, buf))? {
                return Ok(result);
            }
        }
        target.pwrite_all(offset, buf)
    }

    fn pwrite_all_vectored(
        &self,
        file_id: usize,
        offset: u64,
        bufs: [IoSlice<'_>; 2],
    ) -> anyhow::Result<usize> {
        let of = self.opened_files.get(file_id).context("no such file")?;
        #[cfg(windows)]
        let target = of.try_mark_sparse()?;
        #[cfg(not(windows))]
        let target = of.lock_read()?;
        if let Some(window) = &self.window {
            if let Some(result) = window.access(
                file_id,
                offset,
                bufs[0].len() + bufs[1].len(),
                false,
                |file, pos| file.pwrite_all_vectored(pos, bufs),
            )? {
                return Ok(result);
            }
        }
        target.pwrite_all_vectored(offset, bufs)
    }

    fn remove_file(&self, _file_id: usize, filename: &Path) -> anyhow::Result<()> {
        Ok(std::fs::remove_file(self.output_folder.join(filename))?)
    }

    fn ensure_file_length(&self, file_id: usize, len: u64) -> anyhow::Result<()> {
        let f = &self.opened_files.get(file_id).context("no such file")?;
        #[cfg(windows)]
        f.try_mark_sparse()?;
        Ok(f.lock_read()?.set_len(len)?)
    }

    fn take(&self) -> anyhow::Result<Box<dyn TorrentStorage>> {
        Ok(Box::new(self.take_fs()?))
    }

    fn remove_directory_if_empty(&self, path: &Path) -> anyhow::Result<()> {
        let path = self.output_folder.join(path);
        if !path.is_dir() {
            anyhow::bail!("cannot remove dir: {path:?} is not a directory")
        }
        if std::fs::read_dir(&path)?.count() == 0 {
            std::fs::remove_dir(&path).with_context(|| format!("error removing {path:?}"))
        } else {
            warn!("did not remove {path:?} as it was not empty");
            Ok(())
        }
    }

    fn init(
        &mut self,
        shared: &ManagedTorrentShared,
        metadata: &TorrentMetadata,
    ) -> anyhow::Result<()> {
        let mut files = Vec::<OpenedFile>::new();
        for file_details in metadata.file_infos.iter() {
            let mut full_path = self.output_folder.clone();
            let relative_path = &file_details.relative_filename;
            full_path.push(relative_path);

            if file_details.attrs.padding {
                files.push(OpenedFile::new_dummy());
                continue;
            };
            std::fs::create_dir_all(full_path.parent().context("bug: no parent")?)?;
            let f = if shared.options.allow_overwrite {
                OpenOptions::new()
                    .create(true)
                    .truncate(false)
                    .read(true)
                    .write(true)
                    .open(&full_path)
                    .with_context(|| format!("error opening {full_path:?} in read/write mode"))?
            } else {
                // create_new does not seem to work with read(true), so calling this twice.
                OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .open(&full_path)
                    .with_context(|| {
                        format!(
                            "error creating a new file (because allow_overwrite = false) {:?}",
                            full_path
                        )
                    })?;
                OpenOptions::new().read(true).write(true).open(&full_path)?
            };
            files.push(OpenedFile::new(full_path.clone(), f));
        }

        if let Some(budget) = self.window_bytes {
            self.window = Window::new(&self.output_folder, metadata, budget)?.map(Arc::new);
        }
        self.opened_files = files;
        Ok(())
    }
}
