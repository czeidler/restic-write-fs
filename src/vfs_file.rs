use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};

use bytes::{Bytes, BytesMut};
use rustic_core::{
    BlobId, DataId, ErrorKind, IndexedFull, Repository, RusticError, RusticResult,
    repofile::{BlobType, Node},
};

use crate::{SparseStage, cache::Cache};

#[derive(Debug)]
pub struct VFSFile {
    /// Path of the file within the snapshot.
    path: Arc<RwLock<PathBuf>>,
    /// Whether writes to this file are allowed.
    writable: bool,
    /// Starts as a ReadFile and gets lazyly upgrade to a WriteableFile on the first write
    file: RwLock<VFSOpenFile>,
}

#[derive(Debug)]
enum VFSOpenFile {
    /// Reads data from the cache and falls back to the restic file
    ReadFile(CachedOpenFile),
    /// A writeable file in the staging area
    WriteFile(File),
    /// An immutable copy of a file which is being uploaded to the repository.
    ///
    /// Writes to a frozen file copy the file back into the live staging area
    /// first (copy-on-write), so the in-flight upload keeps a consistent copy.
    Frozen(File),
    /// A frozen copy of a staged file which is not open by any handle.
    ///
    /// Behaves like [`VFSOpenFile::Frozen`], but keeps no file handle open.
    FrozenClosed,
}

impl VFSFile {
    /// Creates a new read-only file backed by the cache and the repository.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to read uncached blobs from
    /// * `path` - The path of the file within the snapshot
    /// * `node` - The node describing the file
    ///
    /// # Errors
    ///
    /// * If the index for the needed data blobs cannot be read.
    pub fn new<S: IndexedFull>(
        repo: &Repository<S>,
        path: impl Into<PathBuf>,
        node: &Node,
    ) -> RusticResult<Self> {
        let open_file = CachedOpenFile::from_node(repo, node)?;
        Ok(Self {
            path: Arc::new(RwLock::new(path.into())),
            writable: true,
            file: RwLock::new(VFSOpenFile::ReadFile(open_file)),
        })
    }

    /// Creates a new file backed by an already staged file handle.
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the file within the snapshot
    /// * `file` - The open handle of the staged file
    pub fn from_staged_file(path: impl Into<PathBuf>, file: File) -> Self {
        Self {
            path: Arc::new(RwLock::new(path.into())),
            writable: true,
            file: RwLock::new(VFSOpenFile::WriteFile(file)),
        }
    }

    /// Creates a handle for a staged file which is not open by any user.
    ///
    /// The file is treated as frozen: it is not moved by [`VFSFile::freeze`],
    /// and [`VFSFile::unfreeze`] removes the frozen copy once the upload
    /// finished.
    pub fn frozen_closed(path: impl Into<PathBuf>) -> Self {
        Self {
            path: Arc::new(RwLock::new(path.into())),
            writable: true,
            file: RwLock::new(VFSOpenFile::FrozenClosed),
        }
    }

    /// Creates a file handle sharing the given path object.
    ///
    /// All handles of the same file share one path object, so renaming the
    /// file updates the path of every open handle atomically.
    pub fn with_path(mut self, path: Arc<RwLock<PathBuf>>) -> Self {
        self.path = path;
        self
    }

    /// Returns the shared path object of this file.
    #[must_use]
    pub fn shared_path(&self) -> Arc<RwLock<PathBuf>> {
        Arc::clone(&self.path)
    }

    /// Sets whether writes to this file are allowed.
    #[must_use]
    pub fn with_writable(mut self, writable: bool) -> Self {
        self.writable = writable;
        self
    }

    /// Whether writes to this file are allowed.
    #[must_use]
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// The path of the file within the snapshot.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.path.read().unwrap().clone()
    }

    /// Reads either from WriteFile/Frozen (staging area) or ReadFile (cache or restic)
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to read uncached blobs from
    /// * `cache` - The cache to read blobs from
    /// * `offset` - The offset to read from
    /// * `length` - The number of bytes to read
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    pub fn read_file_at<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        cache: &Cache,
        frozen_directory: &Path,
        offset: usize,
        length: usize,
    ) -> RusticResult<Bytes> {
        let mut file = self.file.write().unwrap();
        match &mut *file {
            VFSOpenFile::FrozenClosed => {
                let frozen = frozen_directory.join(self.path());
                let mut handle = File::open(&frozen).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to open frozen file `{frozen}`.",
                        err,
                    )
                    .attach_context("frozen", frozen.display().to_string())
                })?;
                read_handle(&mut handle, offset, length)
            }
            VFSOpenFile::WriteFile(file) | VFSOpenFile::Frozen(file) => {
                read_handle(file, offset, length)
            }
            VFSOpenFile::ReadFile(open_file) => open_file.read_at(repo, cache, offset, length),
        }
    }

    /// Writes `data` at `offset` into the file.
    ///
    /// A file starts as a [`VFSOpenFile::ReadFile`]. On the first write it is
    /// upgraded to a [`VFSOpenFile::WriteFile`]: the current contents are fully
    /// retrieved into the cache and copied into the staging area, then the
    /// write is applied to the staged file.
    ///
    /// Writing to a frozen file copies the frozen copy back into the live
    /// staging area first, so an in-flight upload keeps its copy unchanged.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to read uncached blobs from
    /// * `cache` - The cache to read blobs from
    /// * `staging_area` - The staging area holding modified files
    /// * `offset` - The offset to write at
    /// * `data` - The data to write
    ///
    /// # Errors
    ///
    /// * If the file could not be upgraded to a staged file.
    /// * If the data could not be written.
    ///
    /// # Returns
    ///
    /// The number of bytes written.
    pub fn write_file_at<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        cache: &Cache,
        staging_area: &SparseStage,
        frozen_directory: &Path,
        offset: usize,
        data: &[u8],
    ) -> RusticResult<usize> {
        if !self.writable {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "Cannot write to read-only file `{path}`.",
            )
            .attach_context("path", self.path().display().to_string()));
        }
        let mut file = self.file.write().unwrap();
        self.ensure_write_file(repo, cache, staging_area, frozen_directory, &mut file)?;
        let VFSOpenFile::WriteFile(file) = &mut *file else {
            unreachable!("file was upgraded to a WriteFile");
        };
        file.seek(SeekFrom::Start(offset as u64)).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to seek in staged file.",
                err,
            )
        })?;
        file.write_all(data).map_err(|err| {
            RusticError::with_source(ErrorKind::InputOutput, "Failed to write staged file.", err)
        })?;
        Ok(data.len())
    }

    /// Truncates or extends the file to `size` bytes.
    ///
    /// Like [`VFSFile::write_file_at`], the file is upgraded to a staged file
    /// on the first modification.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to read uncached blobs from
    /// * `cache` - The cache to read blobs from
    /// * `staging_area` - The staging area holding modified files
    /// * `frozen_directory` - The directory holding frozen files
    /// * `size` - The new size in bytes
    ///
    /// # Errors
    ///
    /// * If the file could not be upgraded to a staged file.
    /// * If the file could not be truncated.
    pub fn truncate<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        cache: &Cache,
        staging_area: &SparseStage,
        frozen_directory: &Path,
        size: u64,
    ) -> RusticResult<()> {
        if !self.writable {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "Cannot truncate read-only file `{path}`.",
            )
            .attach_context("path", self.path().display().to_string()));
        }
        let mut file = self.file.write().unwrap();
        self.ensure_write_file(repo, cache, staging_area, frozen_directory, &mut file)?;
        let VFSOpenFile::WriteFile(file) = &mut *file else {
            unreachable!("file was upgraded to a WriteFile");
        };
        file.set_len(size).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to truncate staged file.",
                err,
            )
        })?;
        Ok(())
    }

    /// Upgrades the file to a writable staged file.
    ///
    /// A [`VFSOpenFile::ReadFile`] is copied from the repository into the
    /// staging area. A frozen file is copied back into the live staging area
    /// first, so an in-flight upload keeps its copy unchanged.
    fn ensure_write_file<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        cache: &Cache,
        staging_area: &SparseStage,
        frozen_directory: &Path,
        file: &mut VFSOpenFile,
    ) -> RusticResult<()> {
        match &*file {
            VFSOpenFile::ReadFile(open_file) => {
                let staged = Self::stage_file(repo, cache, staging_area, &self.path(), open_file)?;
                *file = VFSOpenFile::WriteFile(staged);
            }
            VFSOpenFile::Frozen(frozen) => {
                let mut staged = staging_area.open_file(self.path())?;
                let mut frozen = frozen.try_clone().map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to clone frozen file handle.",
                        err,
                    )
                })?;
                frozen.seek(SeekFrom::Start(0)).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to seek in frozen file.",
                        err,
                    )
                })?;
                std::io::copy(&mut frozen, &mut staged).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to copy frozen file into staging area.",
                        err,
                    )
                })?;
                *file = VFSOpenFile::WriteFile(staged);
            }
            VFSOpenFile::FrozenClosed => {
                let frozen = frozen_directory.join(self.path());
                let mut frozen = File::open(&frozen).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to open frozen file `{frozen}`.",
                        err,
                    )
                    .attach_context("frozen", frozen.display().to_string())
                })?;
                let mut staged = staging_area.open_file(self.path())?;
                std::io::copy(&mut frozen, &mut staged).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to copy frozen file into staging area.",
                        err,
                    )
                })?;
                *file = VFSOpenFile::WriteFile(staged);
            }
            VFSOpenFile::WriteFile(_) => {}
        }
        Ok(())
    }

    /// Freezes the file for an upload to the repository.
    ///
    /// A [`VFSOpenFile::WriteFile`] is moved to `frozen_directory/<path>` and
    /// replaced by a [`VFSOpenFile::Frozen`] handle. Subsequent writes copy the
    /// frozen file back into the live staging area, so the upload keeps reading
    /// a consistent copy.
    ///
    /// # Arguments
    ///
    /// * `staging_area` - The staging area the live file is moved from
    /// * `frozen_directory` - The directory the staged file is moved to
    ///
    /// # Errors
    ///
    /// * If the staged file could not be moved.
    pub fn freeze(&self, staging_area: &SparseStage, frozen_directory: &Path) -> RusticResult<()> {
        if !matches!(&*self.file.read().unwrap(), VFSOpenFile::WriteFile(_)) {
            return Ok(());
        }
        let live = staging_area.staged_path(self.path())?;
        let frozen = frozen_directory.join(self.path());
        if let Some(parent) = frozen.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create frozen directory `{parent}`.",
                    err,
                )
                .attach_context("path", parent.display().to_string())
            })?;
        }
        // Move the live file out of the way so new writes go to a fresh file.
        fs::rename(&live, &frozen).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to move staged file `{live}` to `{frozen}`.",
                err,
            )
            .attach_context("live", live.display().to_string())
            .attach_context("frozen", frozen.display().to_string())
        })?;
        let handle = File::open(&frozen).map_err(|err| {
            RusticError::with_source(ErrorKind::InputOutput, "Failed to open frozen file.", err)
                .attach_context("frozen", frozen.display().to_string())
        })?;
        *self.file.write().unwrap() = VFSOpenFile::Frozen(handle);
        Ok(())
    }

    /// Whether the file is currently frozen for an upload.
    #[must_use]
    pub fn is_frozen(&self) -> bool {
        matches!(
            &*self.file.read().unwrap(),
            VFSOpenFile::Frozen(_) | VFSOpenFile::FrozenClosed
        )
    }

    /// Resolves a frozen file after its upload.
    ///
    /// If no write happened during the upload, the frozen copy is removed and
    /// the handle falls back to a read-only file whose content is now served
    /// from the cache. Otherwise the copy-on-write file in the live staging
    /// area is kept.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to chunk the frozen file with
    /// * `cache` - The cache to store the split blobs into
    /// * `staging_area` - The staging area holding the live file
    /// * `frozen_directory` - The directory the staged file was moved to
    ///
    /// # Errors
    ///
    /// * If the frozen file could not be read.
    pub fn unfreeze<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        cache: &Cache,
        staging_area: &SparseStage,
        frozen_directory: &Path,
        node: Option<&Node>,
    ) -> RusticResult<()> {
        let mut file = self.file.write().unwrap();
        if !matches!(&*file, VFSOpenFile::Frozen(_) | VFSOpenFile::FrozenClosed) {
            return Ok(());
        }
        let live = staging_area.staged_path(self.path())?;
        let frozen = frozen_directory.join(self.path());
        if live.exists() {
            // A write arrived during the upload; keep the live staged file.
            let handle = File::options()
                .read(true)
                .write(true)
                .open(&live)
                .map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to open staged file.",
                        err,
                    )
                    .attach_context("path", live.display().to_string())
                })?;
            *file = VFSOpenFile::WriteFile(handle);
        } else if let Some(node) = node {
            // The upload succeeded. Store the frozen copy into our own cache,
            // keyed by the blob ids of the uploaded node, so the content stays
            // available even if restic's own cache is cleared.
            let handle = File::open(&frozen).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to open frozen file `{frozen}`.",
                    err,
                )
                .attach_context("frozen", frozen.display().to_string())
            })?;
            let open_file = CachedOpenFile::from_node(repo, node)?;
            let mut handle = handle;
            open_file.store_in_cache(&mut handle, cache)?;
            *file = VFSOpenFile::ReadFile(open_file);
            match fs::remove_file(&frozen) {
                Ok(()) => {}
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to remove frozen file `{frozen}`.",
                        err,
                    )
                    .attach_context("frozen", frozen.display().to_string()));
                }
            }
            crate::sparse_stage::remove_empty_parents(&frozen, frozen_directory);
        } else {
            // No frozen content known; move it back into the live staging area.
            let handle = File::options()
                .read(true)
                .write(true)
                .open(&frozen)
                .map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to open frozen file.",
                        err,
                    )
                    .attach_context("frozen", frozen.display().to_string())
                })?;
            *file = VFSOpenFile::Frozen(handle);
        }
        Ok(())
    }

    /// Copies the contents of `open_file` into the staging area.
    ///
    /// All blobs are first retrieved into the cache, then the file is written
    /// into the staging area.
    pub(crate) fn stage_file<S: IndexedFull>(
        repo: &Repository<S>,
        cache: &Cache,
        staging_area: &SparseStage,
        path: &Path,
        open_file: &CachedOpenFile,
    ) -> RusticResult<File> {
        let mut staged = staging_area.open_file(path)?;
        for id in &open_file.content {
            let data = match cache.read_blob(id)? {
                Some(data) => data,
                None => {
                    let data = repo.get_blob_cached(&BlobId::from(*id), BlobType::Data)?;
                    cache.write_blob(id, &data)?;
                    data
                }
            };
            staged.write_all(&data).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to write staged file.",
                    err,
                )
            })?;
        }
        Ok(staged)
    }
}

// helper struct holding blob startpoints of the content
#[derive(Debug)]
struct ContentStartpoints(Vec<usize>);

/// Reads `length` bytes at `offset` from an open file handle.
fn read_handle(file: &mut File, offset: usize, length: usize) -> RusticResult<Bytes> {
    file.seek(SeekFrom::Start(offset as u64)).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to seek in staged file.",
            err,
        )
    })?;
    let mut buffer = vec![0; length];
    let mut read = 0;
    while read < length {
        match file.read(&mut buffer[read..]) {
            Ok(0) => break,
            Ok(n) => read += n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => {
                return Err(RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read staged file.",
                    err,
                ));
            }
        }
    }
    buffer.truncate(read);
    Ok(buffer.into())
}

impl ContentStartpoints {
    fn from_sizes(sizes: impl IntoIterator<Item = RusticResult<usize>>) -> RusticResult<Self> {
        let mut start = 0;
        let mut offsets: Vec<_> = sizes
            .into_iter()
            .map(|size| -> RusticResult<_> {
                let starts_at = start;
                start += size?;
                Ok(starts_at)
            })
            .collect::<RusticResult<_>>()?;

        if !offsets.is_empty() {
            // offsets is assumed to be partitioned, so we add a starts_at:MAX entry
            offsets.push(usize::MAX);
        }
        Ok(Self(offsets))
    }

    // compute the correct blobid and effective offset from a file offset
    fn compute_start(&self, mut offset: usize) -> (usize, usize) {
        if self.0.is_empty() {
            return (0, 0);
        }
        // find the start of relevant blobs => find the largest index such that self.offsets[i] <= offset, but
        // self.offsets[i+1] > offset  (note that a last dummy element with usize::MAX has been added to ensure we always have two partitions)
        // If offsets is non-empty, then offsets[0] = 0, hence partition_point returns an index >=1.
        let i = self.0.partition_point(|o| o <= &offset) - 1;
        offset -= self.0[i];
        (i, offset)
    }
}

#[derive(Debug)]
pub struct CachedOpenFile {
    // The list of blobs
    content: Vec<DataId>,
    startpoints: ContentStartpoints,
}

impl CachedOpenFile {
    /// Create an `OpenFile` from a file `Node`
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to create the `OpenFile` for
    /// * `node` - The `Node` to create the `OpenFile` for
    ///
    /// # Errors
    /// - If the index for the needed data blobs cannot be read
    ///
    /// # Returns
    ///
    /// The created `OpenFile`
    pub(crate) fn from_node<S: IndexedFull>(
        repo: &Repository<S>,
        node: &Node,
    ) -> RusticResult<Self> {
        let content: Vec<_> = node.content.clone().unwrap_or_default();

        let startpoints = ContentStartpoints::from_sizes(
            content
                .iter()
                .map(|id| Ok(repo.get_index_entry(id)?.data_length() as usize)),
        )?;

        Ok(Self {
            content,
            startpoints,
        })
    }

    /// Stores the contents of `file` into `cache`, splitting it into the blobs
    /// described by the node's content.
    ///
    /// The blob lengths are known from the content ids, so no re-chunking is
    /// needed: the file is read in the exact sizes of the original blobs.
    ///
    /// # Errors
    ///
    /// * If the file could not be read.
    /// * If a blob could not be written to the cache.
    pub fn store_in_cache(&self, file: &mut File, cache: &Cache) -> RusticResult<()> {
        let mut buffer = Vec::new();
        file.seek(SeekFrom::Start(0)).map_err(|err| {
            RusticError::with_source(ErrorKind::InputOutput, "Failed to seek in file.", err)
        })?;
        file.read_to_end(&mut buffer).map_err(|err| {
            RusticError::with_source(ErrorKind::InputOutput, "Failed to read file.", err)
        })?;

        let mut start = 0;
        for (index, id) in self.content.iter().enumerate() {
            let end = match self.startpoints.0.get(index + 1) {
                Some(next) => (*next).min(buffer.len()),
                None => buffer.len(),
            };
            if start >= buffer.len() {
                break;
            }
            cache.write_blob(id, &buffer[start..end])?;
            start = end;
        }
        Ok(())
    }

    /// Read the `OpenFile` at the given `offset` from the `repo`.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to read the `OpenFile` from
    /// * `offset` - The offset to read the `OpenFile` from
    /// * `length` - The length of the content to read from the `OpenFile`
    ///
    /// # Errors
    ///
    /// - if reading the needed blob(s) from the backend fails
    ///
    /// # Returns
    ///
    /// The read bytes from the given offset and length.
    /// If offset is behind the end of the file, an empty `Bytes` is returned.
    /// If length is too large, the result up to the end of the file is returned.
    pub fn read_at<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        cache: &Cache,
        offset: usize,
        mut length: usize,
    ) -> RusticResult<Bytes> {
        let (mut i, mut offset) = self.startpoints.compute_start(offset);

        let mut result = BytesMut::with_capacity(length);

        // The case of empty node.content is also correctly handled here
        while length > 0 && i < self.content.len() {
            let id = &self.content[i];
            let data = match cache.read_blob(id)? {
                Some(data) => data,
                None => {
                    let data = repo.get_blob_cached(&BlobId::from(*id), BlobType::Data)?;
                    cache.write_blob(id, &data)?;
                    data
                }
            };

            if offset > data.len() {
                // we cannot read behind the blob. This only happens if offset is too large to fit in the last blob
                break;
            }

            let to_copy = (data.len() - offset).min(length);
            result.extend_from_slice(&data[offset..offset + to_copy]);
            offset = 0;
            length -= to_copy;
            i += 1;
        }

        Ok(result.into())
    }
}
