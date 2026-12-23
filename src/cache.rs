use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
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
}

impl Cache {
    /// The subdirectory holding the blobs, named by their hash.
    const BLOBS: &'static str = "blobs";

    /// The subdirectory holding links to the blobs, named by their path.
    const PATHS: &'static str = "paths";

    /// Creates a new cache in `dir`, creating the directory structure if needed.
    ///
    /// # Errors
    ///
    /// * If the cache directories could not be created.
    pub fn new(dir: impl Into<PathBuf>) -> RusticResult<Self> {
        let dir = dir.into();
        for subdirectory in [Self::BLOBS, Self::PATHS] {
            let path = dir.join(subdirectory);
            fs::create_dir_all(&path).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create cache directory `{path}`.",
                    err,
                )
                .attach_context("path", path.display().to_string())
            })?;
        }
        Ok(Self { dir })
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
        Ok(Some(data.into()))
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
