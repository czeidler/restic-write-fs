use std::{
    fs::File,
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    sync::RwLock,
};

use bytes::{Bytes, BytesMut};
use rustic_core::{
    BlobId, DataId, ErrorKind, IndexedFull, Repository, RusticError, RusticResult,
    repofile::{BlobType, Node},
};

use crate::{SparseStage, cache::Cache};

pub struct VFSFile {
    /// Starts as a ReadFile and gets lazyly upgrade to a WriteableFile on the first write
    file: RwLock<VFSOpenFile>,
}

enum VFSOpenFile {
    /// Reads data from the cache and falls back to the restic file
    ReadFile(CachedOpenFile),
    /// A writeable file in the staging area
    WriteFile(File),
}

impl VFSFile {
    /// Creates a new read-only file backed by the cache and the repository.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to read uncached blobs from
    /// * `node` - The node describing the file
    ///
    /// # Errors
    ///
    /// * If the index for the needed data blobs cannot be read.
    pub fn new<S: IndexedFull>(repo: &Repository<S>, node: &Node) -> RusticResult<Self> {
        let open_file = CachedOpenFile::from_node(repo, node)?;
        Ok(Self {
            file: RwLock::new(VFSOpenFile::ReadFile(open_file)),
        })
    }

    /// Reads either from WriteFile (staging area) of ReadFile (cache or restic)
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to read uncached blobs from
    /// * `cache` - The cache to read blobs from
    /// * `staging_area` - The staging area holding modified files. The staged
    ///   file is already held by the `WriteFile` variant, so this is currently
    ///   unused.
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
        offset: usize,
        length: usize,
    ) -> RusticResult<Bytes> {
        let mut file = self.file.write().unwrap();
        match &mut *file {
            VFSOpenFile::WriteFile(file) => {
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
    /// # Arguments
    ///
    /// * `repo` - The repository to read uncached blobs from
    /// * `cache` - The cache to read blobs from
    /// * `staging_area` - The staging area holding modified files
    /// * `path` - The path of the file within the snapshot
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
        path: &Path,
        offset: usize,
        data: &[u8],
    ) -> RusticResult<usize> {
        let mut file = self.file.write().unwrap();
        if let VFSOpenFile::ReadFile(open_file) = &*file {
            let staged = Self::stage_file(repo, cache, staging_area, path, open_file)?;
            *file = VFSOpenFile::WriteFile(staged);
        }
        let VFSOpenFile::WriteFile(file) = &mut *file else {
            unreachable!("file was upgraded to a WriteFile");
        };
        file.seek(SeekFrom::Start(offset as u64)).map_err(|err| {
            RusticError::with_source(ErrorKind::InputOutput, "Failed to seek in staged file.", err)
        })?;
        file.write_all(data).map_err(|err| {
            RusticError::with_source(ErrorKind::InputOutput, "Failed to write staged file.", err)
        })?;
        Ok(data.len())
    }

    /// Copies the contents of `open_file` into the staging area.
    ///
    /// All blobs are first retrieved into the cache, then the file is written
    /// into the staging area.
    fn stage_file<S: IndexedFull>(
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
