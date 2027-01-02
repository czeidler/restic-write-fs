use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

use bytes::Bytes;
use rustic_core::{
    BlobId, DataId, ErrorKind, IndexedFull, Repository, RusticError, RusticResult,
    repofile::{BlobType, Node, Tree},
};

/// Stores files content under using their hashes as keys, e.g. blobs/a1/abcdef123456890
/// Futhermore, it stores paths of the cached blobs in "paths" directory as links to the blobs.
/// E.g. paths/path/to/file/0 -> blobs/a1/abcdef123456890
#[derive(Debug)]
pub struct Cache {
    dir: PathBuf,
    /// Maximum total size of the cached blobs in bytes.
    max_size: u64,
    /// Directory holding the per-directory cache configuration.
    config_dir: PathBuf,
}

impl Cache {
    /// The subdirectory holding the blobs, named by their hash.
    const BLOBS: &'static str = "blobs";

    /// The subdirectory holding links to the blobs, named by their path.
    const PATHS: &'static str = "paths";

    /// The subdirectory of the writefs directory holding the cache configuration.
    const CONFIG: &'static str = "cache-config";

    /// Name of the marker file marking a directory as sticky.
    pub const STICKY_TRUE: &'static str = "sticky:true";

    /// Name of the virtual marker file shown for directories which are not sticky.
    pub const STICKY_FALSE: &'static str = "sticky:false";

    /// Default maximum total size of the cached blobs (100 MiB).
    pub const DEFAULT_MAX_SIZE: u64 = 100 * 1024 * 1024;

    /// Creates a new cache in `dir`, creating the directory structure if needed.
    ///
    /// # Errors
    ///
    /// * If the cache directories could not be created.
    pub fn new(dir: impl Into<PathBuf>) -> RusticResult<Self> {
        Self::with_max_size(dir, Self::DEFAULT_MAX_SIZE)
    }

    /// Creates a new cache in `dir` with the given maximum total size of the
    /// cached blobs in bytes.
    ///
    /// # Errors
    ///
    /// * If the cache directories could not be created.
    pub fn with_max_size(dir: impl Into<PathBuf>, max_size: u64) -> RusticResult<Self> {
        let dir = dir.into();
        let config_dir = dir
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map_or_else(
                || dir.join(Self::CONFIG),
                |parent| parent.join(Self::CONFIG),
            );
        for path in [
            dir.join(Self::BLOBS),
            dir.join(Self::PATHS),
            config_dir.clone(),
        ] {
            fs::create_dir_all(&path).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create cache directory `{path}`.",
                    err,
                )
                .attach_context("path", path.display().to_string())
            })?;
        }
        Ok(Self {
            dir,
            max_size,
            config_dir,
        })
    }

    /// The directory holding the cache configuration.
    #[must_use]
    pub fn config_directory(&self) -> &Path {
        &self.config_dir
    }

    /// Whether the directory `relative` is configured as sticky.
    #[must_use]
    pub fn is_sticky_dir(&self, relative: &Path) -> bool {
        self.config_dir
            .join(relative)
            .join(Self::STICKY_TRUE)
            .is_file()
    }

    /// Returns the hashes of all blobs belonging to sticky directories.
    ///
    /// A sticky directory protects all files in it and its subdirectories from
    /// being evicted by [`Cache::cleanup`], and their blobs do not count
    /// towards [`Cache::max_size`].
    ///
    /// # Errors
    ///
    /// * If the tree could not be read.
    pub fn sticky_blobs<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        tree: &Tree,
    ) -> RusticResult<BTreeSet<String>> {
        let mut blobs = BTreeSet::new();
        self.collect_sticky_blobs(repo, tree, Path::new(""), &mut blobs)?;
        Ok(blobs)
    }

    fn collect_sticky_blobs<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        tree: &Tree,
        prefix: &Path,
        blobs: &mut BTreeSet<String>,
    ) -> RusticResult<()> {
        if self.is_sticky_dir(prefix) {
            self.collect_all_blobs(repo, tree, blobs)?;
            return Ok(());
        }
        for node in &tree.nodes {
            if node.is_dir()
                && let Some(subtree) = node.subtree
            {
                let subtree = repo.get_tree(&subtree)?;
                self.collect_sticky_blobs(repo, &subtree, &prefix.join(node.name()), blobs)?;
            }
        }
        Ok(())
    }

    fn collect_all_blobs<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        tree: &Tree,
        blobs: &mut BTreeSet<String>,
    ) -> RusticResult<()> {
        for node in &tree.nodes {
            if node.is_dir() {
                if let Some(subtree) = node.subtree {
                    let subtree = repo.get_tree(&subtree)?;
                    self.collect_all_blobs(repo, &subtree, blobs)?;
                }
            } else if node.is_file()
                && let Some(content) = &node.content
            {
                for id in content {
                    blobs.insert(id.to_hex().as_str().to_string());
                }
            }
        }
        Ok(())
    }

    /// The maximum total size of the cached blobs in bytes.
    #[must_use]
    pub fn max_size(&self) -> u64 {
        self.max_size
    }

    /// The directory holding the blobs.
    #[must_use]
    pub fn blobs_directory(&self) -> PathBuf {
        self.dir.join(Self::BLOBS)
    }

    /// The directory holding the links to the blobs.
    #[must_use]
    pub fn paths_directory(&self) -> PathBuf {
        self.dir.join(Self::PATHS)
    }

    /// Returns the local path of the blob with the given hash.
    fn blob_path(&self, hash: &str) -> PathBuf {
        let (prefix, _) = hash.split_at(hash.len().min(2));
        self.blobs_directory().join(prefix).join(hash)
    }

    /// Returns whether the blob with the given id is stored in the cache.
    #[must_use]
    pub fn contains_blob(&self, id: &DataId) -> bool {
        self.blob_path(id.to_hex().as_str()).is_file()
    }

    /// Returns the size in bytes of the cached blob with the given hash.
    ///
    /// Returns `None` if the blob is not cached.
    #[must_use]
    pub fn cached_blob_size(&self, hash: &str) -> Option<u64> {
        fs::metadata(self.blob_path(hash))
            .ok()
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
    }

    /// Reads the blob with the given id from the cache.
    ///
    /// Returns `None` if the blob is not cached.
    ///
    /// # Errors
    ///
    /// * If the cached blob could not be read.
    pub fn read_blob(&self, id: &DataId) -> RusticResult<Option<Bytes>> {
        let blob = self.blob_path(id.to_hex().as_str());
        if !blob.is_file() {
            return Ok(None);
        }
        let data = fs::read(&blob).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read cached blob `{blob}`.",
                err,
            )
            .attach_context("path", blob.display().to_string())
        })?;
        self.touch_blob(&blob);
        Ok(Some(data.into()))
    }

    /// Updates the modification time of `blob` to mark it as recently used.
    ///
    /// The modification time is used by [`Cache::cleanup`] to evict the least
    /// recently used blobs first. Failing to update the time is not fatal, so
    /// errors are only logged.
    fn touch_blob(&self, blob: &Path) {
        let result = fs::File::options()
            .write(true)
            .open(blob)
            .and_then(|file| file.set_modified(SystemTime::now()));
        if let Err(err) = result {
            log::warn!(
                "Failed to update access time of cached blob `{}`: {err}",
                blob.display()
            );
        }
    }

    /// Returns the hashes of all blobs stored in the cache.
    ///
    /// # Errors
    ///
    /// * If the cache directory could not be read.
    pub fn cached_blobs(&self) -> RusticResult<BTreeSet<String>> {
        let blobs_dir = self.blobs_directory();
        let mut blobs = BTreeSet::new();
        let entries = fs::read_dir(&blobs_dir).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read cache blobs directory `{blobs_dir}`.",
                err,
            )
            .attach_context("path", blobs_dir.display().to_string())
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read entry of cache blobs directory `{blobs_dir}`.",
                    err,
                )
                .attach_context("path", blobs_dir.display().to_string())
            })?;
            let prefix = entry.path();
            if !prefix.is_dir() {
                continue;
            }
            let files = fs::read_dir(&prefix).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read cache blob directory `{prefix}`.",
                    err,
                )
                .attach_context("path", prefix.display().to_string())
            })?;
            for file in files {
                let file = file.map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read entry of cache blob directory `{prefix}`.",
                        err,
                    )
                    .attach_context("path", prefix.display().to_string())
                })?;
                if file.path().is_file() {
                    blobs.insert(file.file_name().to_string_lossy().to_string());
                }
            }
        }
        Ok(blobs)
    }

    /// Returns the hashes of all blobs referenced by `tree`.
    ///
    /// # Errors
    ///
    /// * If the tree could not be read.
    pub fn tree_blobs<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        tree: &Tree,
    ) -> RusticResult<BTreeSet<String>> {
        let mut blobs = BTreeSet::new();
        self.collect_tree_blobs(repo, tree, &mut blobs)?;
        Ok(blobs)
    }

    /// Removes the blob with the given hash from the cache.
    ///
    /// Missing blobs are ignored.
    ///
    /// # Errors
    ///
    /// * If the cached blob could not be removed.
    pub fn remove_blob(&self, hash: &str) -> RusticResult<()> {
        let path = self.blob_path(hash);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to remove cached blob `{path}`.",
                    err,
                )
                .attach_context("path", path.display().to_string()));
            }
        }
        if let Some(parent) = path.parent() {
            // Remove the now empty prefix directory.
            _ = fs::remove_dir(parent);
        }
        Ok(())
    }

    /// Removes all cached blobs which are not part of `tree`.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to read the trees from
    /// * `tree` - The tree whose blobs should be kept
    ///
    /// # Errors
    ///
    /// * If the cache directory could not be read.
    /// * If the tree could not be read.
    /// * If an orphaned blob could not be removed.
    pub fn clean_orphaned<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        tree: &Tree,
    ) -> RusticResult<()> {
        let used = self.tree_blobs(repo, tree)?;
        self.remove_unused_blobs(&used)
    }

    /// Collects the hashes of all blobs referenced by `tree`.
    fn collect_tree_blobs<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        tree: &Tree,
        used: &mut BTreeSet<String>,
    ) -> RusticResult<()> {
        for node in &tree.nodes {
            if node.is_dir() {
                if let Some(subtree) = node.subtree {
                    let subtree = repo.get_tree(&subtree)?;
                    self.collect_tree_blobs(repo, &subtree, used)?;
                }
            } else if node.is_file()
                && let Some(content) = &node.content
            {
                for id in content {
                    used.insert(id.to_hex().as_str().to_string());
                }
            }
        }
        Ok(())
    }

    /// Deletes the least recently used blobs until the cache is at most
    /// [`Cache::max_size`] bytes.
    ///
    /// The modification time of a blob is updated whenever it is read, so the
    /// blobs which have not been accessed for the longest time are removed
    /// first.
    ///
    /// Blobs whose hashes are contained in `sticky` are neither evicted nor
    /// counted towards [`Cache::max_size`].
    ///
    /// # Arguments
    ///
    /// * `sticky` - Hashes of blobs belonging to sticky directories
    ///
    /// # Errors
    ///
    /// * If the cache directory could not be read.
    /// * If a cached blob could not be removed.
    pub fn cleanup(&self, sticky: &BTreeSet<String>) -> RusticResult<()> {
        let mut blobs = Vec::new();
        let mut total_size = 0u64;
        let blobs_dir = self.blobs_directory();
        let entries = fs::read_dir(&blobs_dir).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read cache blobs directory `{blobs_dir}`.",
                err,
            )
            .attach_context("path", blobs_dir.display().to_string())
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read entry of cache blobs directory `{blobs_dir}`.",
                    err,
                )
                .attach_context("path", blobs_dir.display().to_string())
            })?;
            let prefix = entry.path();
            if !prefix.is_dir() {
                continue;
            }
            let files = fs::read_dir(&prefix).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read cache blob directory `{prefix}`.",
                    err,
                )
                .attach_context("path", prefix.display().to_string())
            })?;
            for file in files {
                let file = file.map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read entry of cache blob directory `{prefix}`.",
                        err,
                    )
                    .attach_context("path", prefix.display().to_string())
                })?;
                let path = file.path();
                let metadata = fs::metadata(&path).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read metadata of cached blob `{path}`.",
                        err,
                    )
                    .attach_context("path", path.display().to_string())
                })?;
                if !metadata.is_file() {
                    continue;
                }
                let hash = file.file_name().to_string_lossy().to_string();
                let is_sticky = sticky.contains(&hash);
                let size = metadata.len();
                if !is_sticky {
                    total_size += size;
                }
                let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                blobs.push((modified, path, size, is_sticky));
            }
        }

        if total_size <= self.max_size {
            return Ok(());
        }

        // Evict the least recently used non-sticky blobs first.
        blobs.sort_by_key(|(modified, _, _, _)| *modified);
        for (_, path, size, is_sticky) in blobs {
            if total_size <= self.max_size {
                break;
            }
            if is_sticky {
                continue;
            }
            fs::remove_file(&path).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to remove cached blob `{path}`.",
                    err,
                )
                .attach_context("path", path.display().to_string())
            })?;
            total_size = total_size.saturating_sub(size);
            if let Some(parent) = path.parent() {
                // Remove the now empty prefix directory.
                _ = fs::remove_dir(parent);
            }
        }
        Ok(())
    }

    /// Writes the blob with the given id into the cache.
    ///
    /// # Errors
    ///
    /// * If the blob could not be written.
    pub fn write_blob(&self, id: &DataId, data: &[u8]) -> RusticResult<()> {
        let blob = self.blob_path(id.to_hex().as_str());
        if let Some(parent) = blob.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create cache blob directory `{parent}`.",
                    err,
                )
                .attach_context("path", parent.display().to_string())
            })?;
        }
        fs::write(&blob, data).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to write cached blob `{blob}`.",
                err,
            )
            .attach_context("path", blob.display().to_string())
        })
    }

    /// Clears the current paths directory, then recursively iterates through the tree and
    /// linkes files that are currently in the blob store.
    /// It keep track of which blobs are not used and deletes them if clear_blobs is true.
    ///
    /// # Errors
    ///
    /// * If the paths directory could not be cleared.
    /// * If the tree could not be read.
    /// * If a link could not be created.
    /// * If unused blobs could not be deleted.
    pub fn populate_paths<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        tree: Tree,
        clear_blobs: bool,
    ) -> RusticResult<()> {
        let paths = self.paths_directory();
        if paths.exists() {
            fs::remove_dir_all(&paths).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to clear cache paths directory `{paths}`.",
                    err,
                )
                .attach_context("path", paths.display().to_string())
            })?;
        }
        fs::create_dir_all(&paths).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to create cache paths directory `{paths}`.",
                err,
            )
            .attach_context("path", paths.display().to_string())
        })?;

        let mut used = BTreeSet::new();
        self.link_tree(repo, &tree, Path::new(""), &mut used)?;

        if clear_blobs {
            self.remove_unused_blobs(&used)?;
        }
        Ok(())
    }

    /// Recursively links all files of `tree` that are present in the blob store.
    fn link_tree<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        tree: &Tree,
        prefix: &Path,
        used: &mut BTreeSet<String>,
    ) -> RusticResult<()> {
        for node in &tree.nodes {
            let path = prefix.join(node.name());
            if node.is_dir() {
                if let Some(subtree) = node.subtree {
                    let subtree = repo.get_tree(&subtree)?;
                    self.link_tree(repo, &subtree, &path, used)?;
                }
            } else if node.is_file() {
                self.link_file(&path, node, used)?;
            }
        }
        Ok(())
    }

    /// Links all blobs of a file that are cached.
    ///
    /// The `n`-th blob of the file is linked at `paths/<path>/<n>`.
    fn link_file(&self, path: &Path, node: &Node, used: &mut BTreeSet<String>) -> RusticResult<()> {
        let Some(content) = &node.content else {
            return Ok(());
        };
        for (index, id) in content.iter().enumerate() {
            let hash = id.to_hex().as_str().to_string();
            let blob = self.blob_path(&hash);
            if !blob.is_file() {
                continue;
            }
            used.insert(hash);
            self.link_blob(&blob, &path.join(index.to_string()))?;
        }
        Ok(())
    }

    /// Hard-links `blob` to `link`, replacing an existing link.
    fn link_blob(&self, blob: &Path, link: &Path) -> RusticResult<()> {
        if let Some(parent) = link.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create cache directory `{parent}`.",
                    err,
                )
                .attach_context("path", parent.display().to_string())
            })?;
        }
        if link.exists() {
            fs::remove_file(link).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to replace cache link `{link}`.",
                    err,
                )
                .attach_context("path", link.display().to_string())
            })?;
        }
        fs::hard_link(blob, link).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to link cached blob `{blob}` to `{link}`.",
                err,
            )
            .attach_context("blob", blob.display().to_string())
            .attach_context("link", link.display().to_string())
        })
    }

    /// Deletes all blobs that are not contained in `used`.
    fn remove_unused_blobs(&self, used: &BTreeSet<String>) -> RusticResult<()> {
        let blobs = self.blobs_directory();
        let entries = fs::read_dir(&blobs).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read cache blobs directory `{blobs}`.",
                err,
            )
            .attach_context("path", blobs.display().to_string())
        })?;
        for entry in entries {
            let entry = entry.map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read entry of cache blobs directory `{blobs}`.",
                    err,
                )
                .attach_context("path", blobs.display().to_string())
            })?;
            let prefix = entry.path();
            if !prefix.is_dir() {
                continue;
            }
            let files = fs::read_dir(&prefix).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read cache blob directory `{prefix}`.",
                    err,
                )
                .attach_context("path", prefix.display().to_string())
            })?;
            for file in files {
                let file = file.map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read entry of cache blob directory `{prefix}`.",
                        err,
                    )
                    .attach_context("path", prefix.display().to_string())
                })?;
                let hash = file.file_name().to_string_lossy().to_string();
                if !used.contains(&hash) {
                    fs::remove_file(file.path()).map_err(|err| {
                        RusticError::with_source(
                            ErrorKind::InputOutput,
                            "Failed to remove unused cached blob `{blob}`.",
                            err,
                        )
                        .attach_context("blob", file.path().display().to_string())
                    })?;
                }
            }
        }
        Ok(())
    }

    /// Reads the blobs of a file from the repository, stores them into the blob store and
    /// links them into the paths directory.
    ///
    /// The `n`-th blob of the file is linked at `paths/<path>/<n>`.
    ///
    /// # Errors
    ///
    /// * If a blob could not be read from the repository.
    /// * If a blob could not be written.
    /// * If a link could not be created.
    pub fn add_file_blobs<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        file_content: Vec<DataId>,
        path: PathBuf,
    ) -> RusticResult<()> {
        for (index, id) in file_content.iter().enumerate() {
            let data = repo.get_blob_cached(&BlobId::from(**id), BlobType::Data)?;
            self.write_blob(id, &data)?;
            let blob = self.blob_path(id.to_hex().as_str());
            self.link_blob(&blob, &path.join(index.to_string()))?;
        }
        Ok(())
    }
}
