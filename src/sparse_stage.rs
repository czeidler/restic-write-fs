use std::{
    collections::BTreeSet,
    ffi::OsStr,
    fs::{self, File},
    io,
    path::{Component, Path, PathBuf},
};

use crate::tree_editor::TreeEditor;
use rustic_core::{
    DataId, ErrorKind, IndexedTree, Open, Repository, RusticError, RusticResult,
    jiff::{Timestamp, Unit, Zoned},
    repofile::{ExtendedAttribute, Metadata, Node, NodeType, SnapshotFile, SnapshotSummary},
};

/// Allows to edit a snapshot without checking out the whole root tree.
///
/// Instead, only the added/modified and deleted files and directories are
/// tracked. The snapshot itself is never modified; [`SparseStage::commit`]
/// writes the changes into the repository and stores a new snapshot.
#[derive(Debug)]
pub struct SparseStage {
    /// Human readable identifier of this staging area.
    ///
    /// It is persisted in `{staging_directory}/manifest.json` and reused when
    /// the staging directory is opened again.
    id: String,

    /// Base directory where files are stored.
    ///
    /// `{staging_directory}/files` contains the added or updated files, their
    /// paths are preserved using subfolders, e.g.
    /// `{staging_directory}/files/path/to/file`.
    ///
    /// `{staging_directory}/deleted` contains the deleted files and
    /// directories, again preserving their paths.
    staging_directory: PathBuf,
}

impl SparseStage {
    /// The subdirectory holding added and modified files.
    const FILES: &'static str = "files";

    /// The subdirectory holding deleted files and directories.
    const DELETED: &'static str = "deleted";

    /// The subdirectory holding frozen files.
    const FROZEN: &'static str = "frozen";

    /// The subdirectory holding frozen deletion markers.
    const FROZEN_DELETED: &'static str = "frozen_deleted";

    /// Creates a new staging area based on the latest snapshot in `repo`.
    ///
    /// The base snapshot is the latest snapshot tagged with `device:{id}`.
    /// If no such snapshot exists, the latest snapshot in the repository is
    /// used instead.
    ///
    /// # Arguments
    ///
    /// * `staging_directory` - The directory used to store staged changes
    /// * `repo` - The repository containing the snapshots
    ///
    /// # Errors
    ///
    /// * If the staging directory could not be created.
    /// * If the snapshots could not be read from the repository.
    /// * If the repository contains no snapshot.
    pub fn new(staging_directory: impl Into<PathBuf>, id: &str) -> RusticResult<Self> {
        let staging_directory = staging_directory.into();
        for subdirectory in [Self::FILES, Self::DELETED] {
            let path = staging_directory.join(subdirectory);
            fs::create_dir_all(&path).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create staging directory `{path}`.",
                    err,
                )
                .attach_context("path", path.display().to_string())
            })?;
        }

        Ok(Self {
            id: id.to_string(),
            staging_directory,
        })
    }

    /// The human readable identifier of this staging area.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The directory holding added and modified files.
    #[must_use]
    pub fn files_directory(&self) -> PathBuf {
        self.staging_directory.join(Self::FILES)
    }

    /// The directory holding deleted files and directories.
    #[must_use]
    pub fn deleted_directory(&self) -> PathBuf {
        self.staging_directory.join(Self::DELETED)
    }

    /// The base directory of the staging area.
    ///
    /// `{staging_directory}/files` and `{staging_directory}/deleted` live below
    /// this directory.
    #[must_use]
    pub fn staging_directory(&self) -> &Path {
        &self.staging_directory
    }

    /// Returns the local path where the staged version of `path` is stored.
    ///
    /// The file does not need to exist.
    ///
    /// # Errors
    ///
    /// * If `path` is not a valid relative snapshot path.
    pub fn staged_path(&self, path: impl AsRef<Path>) -> RusticResult<PathBuf> {
        Ok(self.files_directory().join(relative_path(path.as_ref())?))
    }

    /// Returns the relative paths of all staged files.
    ///
    /// Directories, symlinks and other non-file entries are not included.
    pub fn staged_files(&self) -> RusticResult<BTreeSet<PathBuf>> {
        let mut files = BTreeSet::new();
        for path in collect_paths(&self.files_directory())? {
            let local = self.files_directory().join(&path);
            if fs::symlink_metadata(&local).is_ok_and(|metadata| metadata.is_file()) {
                files.insert(path);
            }
        }
        Ok(files)
    }

    /// Creates a file in the stage in write mode
    /// It creates all parent dirs
    pub fn open_file(&self, path: impl AsRef<Path>) -> RusticResult<File> {
        let path = relative_path(path.as_ref())?;
        let destination = self.files_directory().join(&path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create staging directory `{parent}`.",
                    err,
                )
                .attach_context("path", parent.display().to_string())
            })?;
        }
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&destination)
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to open file `{destination}`.",
                    err,
                )
                .attach_context("path", destination.display().to_string())
            })?;
        self.unmark_deleted(&path)?;
        Ok(file)
    }

    /// Creates a new empty file in the stage and returns its handle.
    ///
    /// An existing staged file is truncated and a pending deletion marker is
    /// removed.
    pub fn create_file(&self, path: impl AsRef<Path>) -> RusticResult<File> {
        let path = relative_path(path.as_ref())?;
        let destination = self.files_directory().join(&path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create staging directory `{parent}`.",
                    err,
                )
                .attach_context("path", parent.display().to_string())
            })?;
        }
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&destination)
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create staged file `{destination}`.",
                    err,
                )
                .attach_context("path", destination.display().to_string())
            })?;
        self.unmark_deleted(&path)?;
        Ok(file)
    }

    pub fn try_open_file(&self, path: impl AsRef<Path>) -> RusticResult<Option<File>> {
        let path = relative_path(path.as_ref())?;
        let destination = self.files_directory().join(&path);
        match File::options().write(true).open(&destination) {
            Ok(f) => Ok(Some(f)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to open file `{destination}`.",
                err,
            )
            .attach_context("path", destination.display().to_string())),
        }
    }

    /// Stages the local file `source` as `path` in the snapshot.
    ///
    /// The file is copied into the staging directory, so `source` may be
    /// removed afterwards. Staging a path that was previously marked as
    /// deleted removes the deletion marker.
    ///
    /// # Arguments
    ///
    /// * `path` - The path within the snapshot
    /// * `source` - The local file to add or update
    ///
    /// # Errors
    ///
    /// * If `path` is not a valid relative snapshot path.
    /// * If the file could not be copied into the staging directory.
    pub fn add(&self, path: impl AsRef<Path>, source: impl AsRef<Path>) -> RusticResult<()> {
        let path = relative_path(path.as_ref())?;
        let destination = self.files_directory().join(&path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create staging directory `{parent}`.",
                    err,
                )
                .attach_context("path", parent.display().to_string())
            })?;
        }
        fs::copy(source.as_ref(), &destination).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to copy `{source}` into the staging directory.",
                err,
            )
            .attach_context("source", source.as_ref().display().to_string())
            .attach_context("destination", destination.display().to_string())
        })?;
        self.unmark_deleted(&path)
    }

    /// Stages an empty directory as `path` in the snapshot.
    ///
    /// Missing parent directories are created as well, so
    /// `add_directory("dir/emptyDir")` adds both `dir` and `dir/emptyDir`.
    /// Staging a path that was previously marked as deleted removes the
    /// deletion marker.
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the directory within the snapshot
    ///
    /// # Errors
    ///
    /// * If `path` is not a valid relative snapshot path.
    /// * If the directory could not be created in the staging directory.
    pub fn add_directory(&self, path: impl AsRef<Path>) -> RusticResult<()> {
        let path = relative_path(path.as_ref())?;
        let destination = self.files_directory().join(&path);
        fs::create_dir_all(&destination).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to create staged directory `{destination}`.",
                err,
            )
            .attach_context("path", destination.display().to_string())
        })?;
        self.unmark_deleted(&path)
    }

    /// Stages a symbolic link at `path` pointing to `target`.
    ///
    /// Missing parent directories are created as well. Staging a path that was
    /// previously marked as deleted removes the deletion marker.
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the symlink within the snapshot
    /// * `target` - The link target
    ///
    /// # Errors
    ///
    /// * If `path` is not a valid relative snapshot path.
    /// * If the symlink could not be created in the staging directory.
    pub fn symlink(&self, path: impl AsRef<Path>, target: &Path) -> RusticResult<()> {
        let path = relative_path(path.as_ref())?;
        let destination = self.files_directory().join(&path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create staging directory `{parent}`.",
                    err,
                )
                .attach_context("path", parent.display().to_string())
            })?;
        }
        staged_symlink(target, &destination)?;
        self.unmark_deleted(&path)
    }

    /// Stages a hard link at `new_path` pointing to the staged file `path`.
    ///
    /// The source path must already be staged. Missing parent directories of
    /// `new_path` are created as well. Staging a path that was previously
    /// marked as deleted removes the deletion marker.
    ///
    /// # Arguments
    ///
    /// * `path` - The existing staged path within the snapshot
    /// * `new_path` - The path of the new hard link within the snapshot
    ///
    /// # Errors
    ///
    /// * If either path is not a valid relative snapshot path.
    /// * If the source path is not staged.
    /// * If the hard link could not be created in the staging directory.
    pub fn link(&self, path: impl AsRef<Path>, new_path: impl AsRef<Path>) -> RusticResult<()> {
        let path = relative_path(path.as_ref())?;
        let new_path = relative_path(new_path.as_ref())?;
        let source = self.files_directory().join(&path);
        if fs::symlink_metadata(&source).is_err() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot link unstaged path `{path}`.",
            )
            .attach_context("path", path.display().to_string()));
        }
        let destination = self.files_directory().join(&new_path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create staging directory `{parent}`.",
                    err,
                )
                .attach_context("path", parent.display().to_string())
            })?;
        }
        fs::hard_link(&source, &destination).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to create hard link `{destination}` to `{source}`.",
                err,
            )
            .attach_context("source", source.display().to_string())
            .attach_context("destination", destination.display().to_string())
        })?;
        self.unmark_deleted(&new_path)
    }

    /// Sets an extended attribute on a staged file or directory.
    ///
    /// The path must already be staged; use [`SparseStage::add`] or
    /// [`SparseStage::add_directory`] to stage it first.
    ///
    /// # Arguments
    ///
    /// * `path` - The path within the snapshot
    /// * `name` - The name of the extended attribute
    /// * `value` - The value of the extended attribute
    ///
    /// # Errors
    ///
    /// * If `path` is not a valid relative snapshot path.
    /// * If `path` is not staged.
    /// * If the extended attribute could not be set.
    pub fn setxattr(&self, path: impl AsRef<Path>, name: &OsStr, value: &[u8]) -> RusticResult<()> {
        let path = relative_path(path.as_ref())?;
        let staged = self.files_directory().join(&path);
        if fs::symlink_metadata(&staged).is_err() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot set extended attribute on unstaged path `{path}`.",
            )
            .attach_context("path", path.display().to_string()));
        }
        staged_set_xattr(&staged, name, value)
    }

    /// Stages the deletion of `path` from the snapshot.
    ///
    /// If `path` is a directory, the whole directory is deleted. A previously
    /// staged addition of `path` is discarded.
    ///
    /// # Arguments
    ///
    /// * `path` - The path within the snapshot to delete
    ///
    /// # Errors
    ///
    /// * If `path` is not a valid relative snapshot path.
    /// * If the deletion marker could not be written.
    pub fn remove(&self, path: impl AsRef<Path>) -> RusticResult<()> {
        let path = relative_path(path.as_ref())?;
        self.discard(&path)?;

        let marker = self.deleted_directory().join(&path);
        if let Some(parent) = marker.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create staging directory `{parent}`.",
                    err,
                )
                .attach_context("path", parent.display().to_string())
            })?;
        }
        fs::write(&marker, b"").map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to write deletion marker `{marker}`.",
                err,
            )
            .attach_context("path", marker.display().to_string())
        })
    }

    /// Discards a staged file or directory without marking it as deleted.
    ///
    /// This is used for paths that only exist in the staging area and are not
    /// part of the base snapshot.
    ///
    /// # Arguments
    ///
    /// * `path` - The path within the snapshot to discard
    ///
    /// # Errors
    ///
    /// * If `path` is not a valid relative snapshot path.
    /// * If the staged entry could not be removed.
    pub fn discard(&self, path: impl AsRef<Path>) -> RusticResult<()> {
        let path = relative_path(path.as_ref())?;
        self.discard_frozen(&path)?;
        let staged = self.files_directory().join(&path);
        match fs::symlink_metadata(&staged) {
            Ok(metadata) if metadata.is_dir() => {
                fs::remove_dir_all(&staged).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to discard staged directory `{staged}`.",
                        err,
                    )
                    .attach_context("path", staged.display().to_string())
                })?;
            }
            Ok(_) => {
                fs::remove_file(&staged).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to discard staged file `{staged}`.",
                        err,
                    )
                    .attach_context("path", staged.display().to_string())
                })?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read metadata of staged path `{staged}`.",
                    err,
                )
                .attach_context("path", staged.display().to_string()));
            }
        }
        Ok(())
    }

    /// Discards a frozen file or directory without marking it as deleted.
    fn discard_frozen(&self, path: &Path) -> RusticResult<()> {
        let frozen = self.frozen_directory().join(path);
        match fs::symlink_metadata(&frozen) {
            Ok(metadata) if metadata.is_dir() => {
                fs::remove_dir_all(&frozen).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to discard frozen directory `{frozen}`.",
                        err,
                    )
                    .attach_context("path", frozen.display().to_string())
                })?;
            }
            Ok(_) => {
                fs::remove_file(&frozen).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to discard frozen file `{frozen}`.",
                        err,
                    )
                    .attach_context("path", frozen.display().to_string())
                })?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read metadata of frozen path `{frozen}`.",
                    err,
                )
                .attach_context("path", frozen.display().to_string()));
            }
        }
        Ok(())
    }

    /// Moves a staged file, symlink or directory from `path` to `new_path`.
    ///
    /// The staged entry is renamed in place, so open file handles of `path`
    /// stay valid. Missing parent directories of `new_path` are created.
    ///
    /// # Arguments
    ///
    /// * `path` - The existing staged path
    /// * `new_path` - The new path
    ///
    /// # Errors
    ///
    /// * If either path is not a valid relative snapshot path.
    /// * If `path` is not staged.
    /// * If the staged entry could not be moved.
    pub fn rename(&self, path: impl AsRef<Path>, new_path: impl AsRef<Path>) -> RusticResult<()> {
        let path = relative_path(path.as_ref())?;
        let new_path = relative_path(new_path.as_ref())?;
        let source = self.files_directory().join(&path);
        if fs::symlink_metadata(&source).is_err() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot rename unstaged path `{path}`.",
            )
            .attach_context("path", path.display().to_string()));
        }
        let destination = self.files_directory().join(&new_path);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create staging directory `{parent}`.",
                    err,
                )
                .attach_context("path", parent.display().to_string())
            })?;
        }
        fs::rename(&source, &destination).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to move staged path `{source}` to `{destination}`.",
                err,
            )
            .attach_context("source", source.display().to_string())
            .attach_context("destination", destination.display().to_string())
        })?;
        remove_empty_parents(&source, &self.files_directory());
        self.unmark_deleted(&new_path)
    }

    /// The directory holding frozen deletion markers.
    #[must_use]
    pub fn frozen_deleted_directory(&self) -> PathBuf {
        self.staging_directory.join(Self::FROZEN_DELETED)
    }

    /// The directory holding frozen files.
    #[must_use]
    pub fn frozen_directory(&self) -> PathBuf {
        self.staging_directory.join(Self::FROZEN)
    }

    /// Moves frozen files which are not owned by any handle back into the live
    /// staging area.
    ///
    /// Frozen files are normally removed when they are unfrozen at the end of a
    /// snapshot. Files left behind (for example by an aborted snapshot) are
    /// reclaimed here so they are committed and cleaned up by the next
    /// snapshot.
    ///
    /// # Arguments
    ///
    /// * `owned` - Paths of frozen files which are still owned by open handles
    ///
    /// # Errors
    ///
    /// * If a frozen file could not be moved back into the staging area.
    pub fn reclaim_orphaned_frozen(&self, owned: &BTreeSet<PathBuf>) -> RusticResult<()> {
        let frozen_directory = self.frozen_directory();
        for path in collect_paths(&frozen_directory)? {
            if owned.contains(&path) {
                continue;
            }
            let frozen = frozen_directory.join(&path);
            let live = self.files_directory().join(&path);
            let metadata = fs::symlink_metadata(&frozen).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read metadata of frozen path `{frozen}`.",
                    err,
                )
                .attach_context("path", frozen.display().to_string())
            })?;
            if metadata.is_dir() {
                continue;
            }
            if live.exists() {
                // A newer live version exists; the frozen copy is stale.
                fs::remove_file(&frozen).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to remove orphaned frozen file `{frozen}`.",
                        err,
                    )
                    .attach_context("path", frozen.display().to_string())
                })?;
            } else {
                if let Some(parent) = live.parent() {
                    fs::create_dir_all(parent).map_err(|err| {
                        RusticError::with_source(
                            ErrorKind::InputOutput,
                            "Failed to create staging directory `{parent}`.",
                            err,
                        )
                        .attach_context("path", parent.display().to_string())
                    })?;
                }
                fs::rename(&frozen, &live).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to restore frozen file `{frozen}` to `{live}`.",
                        err,
                    )
                    .attach_context("frozen", frozen.display().to_string())
                    .attach_context("live", live.display().to_string())
                })?;
            }
            remove_empty_parents(&frozen, &frozen_directory);
        }
        Ok(())
    }

    /// Removes the frozen directories when they are empty.
    ///
    /// Called at the end of a snapshot, once all frozen files have been
    /// unfrozen.
    ///
    /// # Errors
    ///
    /// * If a frozen directory could not be removed.
    pub fn cleanup_frozen(&self) -> RusticResult<()> {
        for directory in [self.frozen_directory(), self.frozen_deleted_directory()] {
            match fs::remove_dir(&directory) {
                Ok(()) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(err) => {
                    return Err(RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to remove frozen directory `{}`.",
                        err,
                    )
                    .attach_context("path", directory.display().to_string()));
                }
            }
        }
        Ok(())
    }

    /// Moves all deletion markers into the frozen deleted directory.
    ///
    /// Deletions which arrive while a snapshot is being committed are written
    /// to the live deleted directory and are picked up by the next snapshot.
    ///
    /// # Errors
    ///
    /// * If a deletion marker could not be moved.
    pub fn freeze_deleted(&self) -> RusticResult<()> {
        let frozen = self.frozen_deleted_directory();
        for path in self.deleted_paths()? {
            let live = self.deleted_directory().join(&path);
            let target = frozen.join(&path);
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to create frozen deleted directory `{parent}`.",
                        err,
                    )
                    .attach_context("path", parent.display().to_string())
                })?;
            }
            fs::rename(&live, &target).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to move deletion marker `{live}` to `{target}`.",
                    err,
                )
                .attach_context("live", live.display().to_string())
                .attach_context("frozen", target.display().to_string())
            })?;
            remove_empty_parents(&live, &self.deleted_directory());
        }
        Ok(())
    }

    /// Writes all staged changes into the repository and stores a new snapshot.
    ///
    /// Added and modified files are read from `files_directory`, with files in
    /// `frozen_directory` taking precedence. This gives a consistent
    /// point-in-time view while writes continue in the live staging directory.
    ///
    /// Every chunk written to the repository is also stored into `cache`, so
    /// just-uploaded files can be read back without downloading them again.
    ///
    /// Deleted paths are removed from the tree. Unchanged subtrees are reused,
    /// so only the trees along the changed paths are written.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to write to
    /// * `files_directory` - The live staging directory holding added/modified files
    /// * `frozen_directory` - The directory holding frozen files being uploaded
    /// * `cache` - The cache to fill with the uploaded blobs
    ///
    /// # Errors
    ///
    /// * If a staged file could not be read or written to the repository.
    /// * If the new snapshot could not be saved.
    ///
    /// # Returns
    ///
    /// The newly saved snapshot.
    pub fn commit<S: Open + IndexedTree>(
        &self,
        repo: &Repository<S>,
        files_directory: &Path,
        frozen_directory: &Path,
        cache: &crate::cache::Cache,
        parent: &SnapshotFile,
        skip_unmodified: bool,
    ) -> RusticResult<Option<SnapshotFile>> {
        let mut summary = SnapshotSummary::default();
        let mut editor = TreeEditor::new(repo, parent.tree)?;

        let deleted_paths = collect_paths(&self.frozen_deleted_directory())?;
        for path in &deleted_paths {
            editor.delete(path.clone())?;
        }

        let mut paths = collect_paths(files_directory)?;
        paths.extend(collect_paths(frozen_directory)?);
        // Insert parent directories before their children.
        let mut ordered: Vec<&PathBuf> = paths.iter().collect();
        ordered.sort_by_key(|path| path.components().count());
        for path in ordered {
            let mut local = files_directory.join(path);
            let frozen = frozen_directory.join(path);
            if fs::symlink_metadata(&frozen).is_ok() {
                local = frozen;
            }
            let metadata = fs::symlink_metadata(&local).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read metadata of staged path `{local}`.",
                    err,
                )
                .attach_context("path", local.display().to_string())
            })?;
            if metadata.is_dir() {
                let Some(file_name) = path.file_name() else {
                    return Err(RusticError::new(
                        ErrorKind::Internal,
                        "Unexpected missing file name",
                    ));
                };
                let mut node = Node::new_node(file_name, NodeType::Dir, Metadata::default());
                set_staged_xattrs(&mut node.meta, &local)?;
                editor.insert(path.clone(), node)?;
            } else if metadata.is_symlink() {
                let Some(file_name) = path.file_name() else {
                    return Err(RusticError::new(
                        ErrorKind::Internal,
                        "Unexpected missing file name",
                    ));
                };
                let target = fs::read_link(&local).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read link target of staged path `{local}`.",
                        err,
                    )
                    .attach_context("path", local.display().to_string())
                })?;
                let mut node =
                    Node::new_node(file_name, NodeType::from_link(&target), Metadata::default());
                set_staged_xattrs(&mut node.meta, &local)?;
                editor.insert(path.clone(), node)?;
            } else {
                let node = self.file_node(repo, cache, &local, path, &mut summary)?;
                editor.insert(path.clone(), node)?;
            }
        }

        let (_, tree_id) = editor.build(&mut summary)?;
        if skip_unmodified && tree_id == parent.tree {
            self.clear_committed(files_directory, frozen_directory, &paths, &deleted_paths)?;
            return Ok(None);
        }

        let mut snapshot = parent.clone();
        snapshot.id = Default::default();
        snapshot.original = Some(parent.id);
        snapshot.parent = Some(parent.id);
        snapshot.parents = vec![parent.id];
        snapshot.tree = tree_id;
        snapshot.tags.add(format!("device:{}", self.id));
        // Ensure the new snapshot sorts strictly after the base snapshot, so it
        // is always newer than the snapshot it was derived from.
        let now = Zoned::now();
        let after_base = parent
            .time
            .checked_add(rustic_core::jiff::Span::new().milliseconds(1))
            .unwrap_or_else(|_| parent.time.clone());
        snapshot.time = now.max(after_base);
        summary.backup_end = Zoned::now();
        summary.backup_duration = summary
            .backup_end
            .since(&summary.backup_start)
            .and_then(|span| span.total(Unit::Second))
            .unwrap_or_default();
        summary.total_duration = summary
            .backup_end
            .since(&snapshot.time)
            .and_then(|span| span.total(Unit::Second))
            .unwrap_or_default();
        snapshot.summary = Some(summary);

        repo.save_snapshots(vec![snapshot.clone()])?;
        let insert_snapshot = repo
            .get_matching_snapshots(|s| s.time == snapshot.time)?
            .first()
            .ok_or(RusticError::new(
                ErrorKind::Internal,
                "Inserted snapshot not found",
            ))?
            .clone();
        self.clear_committed(files_directory, frozen_directory, &paths, &deleted_paths)?;
        Ok(Some(insert_snapshot))
    }

    /// Removes staged entries which have been committed.
    ///
    /// Frozen files are left in place: they are owned by open file handles and
    /// removed when the handle is unfrozen. Live files which were written
    /// concurrently during the upload are kept as well.
    fn clear_committed(
        &self,
        files_directory: &Path,
        frozen_directory: &Path,
        paths: &BTreeSet<PathBuf>,
        deleted_paths: &BTreeSet<PathBuf>,
    ) -> RusticResult<()> {
        for path in paths {
            if fs::symlink_metadata(frozen_directory.join(path)).is_ok() {
                continue;
            }
            let live = files_directory.join(path);
            let metadata = match fs::symlink_metadata(&live) {
                Ok(metadata) => metadata,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read metadata of staged path `{live}`.",
                        err,
                    )
                    .attach_context("path", live.display().to_string()));
                }
            };
            if metadata.is_dir() {
                // Only remove the directory if no concurrent write added
                // entries to it.
                match fs::remove_dir(&live) {
                    Ok(()) => {}
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
                        ) => {}
                    Err(err) => {
                        return Err(RusticError::with_source(
                            ErrorKind::InputOutput,
                            "Failed to remove staged directory `{live}`.",
                            err,
                        )
                        .attach_context("path", live.display().to_string()));
                    }
                }
            } else {
                fs::remove_file(&live).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to remove staged file `{live}`.",
                        err,
                    )
                    .attach_context("path", live.display().to_string())
                })?;
            }
            remove_empty_parents(&live, files_directory);
        }

        for path in deleted_paths {
            let marker = self.frozen_deleted_directory().join(path);
            match fs::remove_file(&marker) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to remove deletion marker `{marker}`.",
                        err,
                    )
                    .attach_context("path", marker.display().to_string()));
                }
            }
            remove_empty_parents(&marker, &self.frozen_deleted_directory());
        }
        Ok(())
    }

    /// Builds the node for a staged file, storing its contents as data blobs.
    /// Builds the node for a staged file, storing its contents as data blobs.
    ///
    /// Every chunk written to the repository is also stored into `cache`, so
    /// the just-uploaded data does not need to be downloaded again.
    fn file_node<S: IndexedTree>(
        &self,
        repo: &Repository<S>,
        cache: &crate::cache::Cache,
        local: &Path,
        path: &Path,
        summary: &mut SnapshotSummary,
    ) -> RusticResult<Node> {
        let metadata = fs::metadata(local).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read metadata of staged file `{local}`.",
                err,
            )
            .attach_context("path", local.display().to_string())
        })?;
        let file = fs::File::open(local).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to open staged file `{local}`.",
                err,
            )
            .attach_context("path", local.display().to_string())
        })?;
        let size = metadata.len();
        let content: Vec<DataId> =
            rustic_core::shared_fs::save_blobs_with(repo, file, size, summary, |id, data| {
                cache.write_blob(id, data)
            })?;

        let name = path.file_name().ok_or_else(|| {
            RusticError::new(
                ErrorKind::InvalidInput,
                "Staged path `{path}` has no file name.",
            )
            .attach_context("path", path.display().to_string())
        })?;
        let mut node = Node::new_node(name, NodeType::File, Metadata::default());
        node.meta.size = size;
        node.meta.mtime = metadata
            .modified()
            .ok()
            .map(|time| Timestamp::try_from(time).ok())
            .flatten();
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            node.meta.links = metadata.nlink();
            node.meta.inode = metadata.ino();
            node.meta.device_id = metadata.dev();
        }
        set_staged_xattrs(&mut node.meta, local)?;
        node.content = Some(content);
        Ok(node)
    }

    /// Returns the relative paths of all deletion markers.
    fn deleted_paths(&self) -> RusticResult<BTreeSet<PathBuf>> {
        collect_paths(&self.deleted_directory())
    }

    /// Returns whether `path` is marked as deleted.
    pub fn is_deleted(&self, path: &Path) -> bool {
        let Ok(path) = relative_path(path) else {
            return false;
        };
        self.deleted_directory().join(&path).is_file()
            || self.frozen_deleted_directory().join(&path).is_file()
    }

    /// Removes the deletion marker for `path`, if any.
    fn unmark_deleted(&self, path: &Path) -> RusticResult<()> {
        for directory in [self.deleted_directory(), self.frozen_deleted_directory()] {
            let marker = directory.join(path);
            if marker.exists() {
                fs::remove_file(&marker).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to remove deletion marker `{marker}`.",
                        err,
                    )
                    .attach_context("path", marker.display().to_string())
                })?;
                remove_empty_parents(&marker, &directory);
            }
        }
        Ok(())
    }
}

/// Validates and normalizes a relative snapshot path.
fn relative_path(path: &Path) -> RusticResult<PathBuf> {
    if path.as_os_str().is_empty()
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(RusticError::new(
            ErrorKind::InvalidInput,
            "Staged paths must be relative and contain only normal components.",
        )
        .attach_context("path", path.display().to_string()));
    }
    Ok(path.to_path_buf())
}

/// Sets an extended attribute on a local staged path.
#[cfg(not(any(windows, target_os = "openbsd")))]
fn staged_set_xattr(path: &Path, name: &OsStr, value: &[u8]) -> RusticResult<()> {
    xattr::set(path, name, value).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to set extended attribute `{name:?}` on staged path `{path}`.",
            err,
        )
        .attach_context("path", path.display().to_string())
    })
}

#[cfg(any(windows, target_os = "openbsd"))]
fn staged_set_xattr(_path: &Path, _name: &OsStr, _value: &[u8]) -> RusticResult<()> {
    Err(RusticError::new(
        ErrorKind::Unsupported,
        "Extended attributes are not supported on this platform.",
    ))
}

/// Reads all extended attributes of a local staged path into `meta`.
#[cfg(not(any(windows, target_os = "openbsd")))]
fn set_staged_xattrs(meta: &mut Metadata, path: &Path) -> RusticResult<()> {
    let names = xattr::list(path).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to list extended attributes of staged path `{path}`.",
            err,
        )
        .attach_context("path", path.display().to_string())
    })?;
    meta.extended_attributes = names
        .map(|name| {
            let value = xattr::get(path, &name).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read extended attribute `{name:?}` of staged path `{path}`.",
                    err,
                )
                .attach_context("path", path.display().to_string())
            })?;
            Ok(ExtendedAttribute {
                name: name.to_string_lossy().into_owned(),
                value,
            })
        })
        .collect::<RusticResult<Vec<_>>>()?;
    Ok(())
}

#[cfg(any(windows, target_os = "openbsd"))]
fn set_staged_xattrs(_meta: &mut Metadata, _path: &Path) -> RusticResult<()> {
    Ok(())
}

/// Creates a symlink at `link` pointing to `target`.
#[cfg(unix)]
fn staged_symlink(target: &Path, link: &Path) -> RusticResult<()> {
    std::os::unix::fs::symlink(target, link).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to create staged symlink `{link}`.",
            err,
        )
        .attach_context("path", link.display().to_string())
    })
}

#[cfg(not(unix))]
fn staged_symlink(_target: &Path, _link: &Path) -> RusticResult<()> {
    Err(RusticError::new(
        ErrorKind::Unsupported,
        "Symlinks are not supported on this platform.",
    ))
}

/// Removes empty parent directories of `path` up to, but not including, `base`.
pub(crate) fn remove_empty_parents(path: &Path, base: &Path) {
    let mut current = path.parent();
    while let Some(parent) = current {
        if parent == base || !parent.starts_with(base) {
            break;
        }
        if fs::remove_dir(parent).is_err() {
            break;
        }
        current = parent.parent();
    }
}

/// Collects all files below `directory` as paths relative to it.
fn collect_paths(directory: &Path) -> RusticResult<BTreeSet<PathBuf>> {
    let mut paths = BTreeSet::new();
    if !directory.exists() {
        return Ok(paths);
    }
    let mut stack = vec![directory.to_path_buf()];
    while let Some(current) = stack.pop() {
        let entries: fs::ReadDir = fs::read_dir(&current).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read staging directory `{current}`.",
                err,
            )
            .attach_context("path", current.display().to_string())
        })?;
        let mut entry_count = 0;
        for entry in entries {
            entry_count = entry_count + 1;
            let entry = entry.map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read entry of staging directory `{current}`.",
                    err,
                )
                .attach_context("path", current.display().to_string())
            })?;
            let path = entry.path();
            let is_dir = fs::symlink_metadata(&path)
                .map(|metadata| metadata.is_dir())
                .unwrap_or(false);
            if is_dir {
                if let Ok(relative) = path.strip_prefix(directory) {
                    paths.insert(relative.to_path_buf());
                }
                stack.push(path);
            } else if let Ok(relative) = path.strip_prefix(directory) {
                paths.insert(relative.to_path_buf());
            }
        }
        let relative = current.strip_prefix(directory).unwrap().to_path_buf();
        // Add empty directory
        if entry_count == 0 && !relative.is_empty() {
            paths.insert(relative);
        }
    }
    Ok(paths)
}
