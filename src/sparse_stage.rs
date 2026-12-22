use std::{
    collections::BTreeSet,
    fs::{self, File},
    io,
    path::{Component, Path, PathBuf},
};

use libc::creat;
use rustic_core::{
    DataId, ErrorKind, IndexedFull, IndexedTree, LsOptions, Open, Repository, RusticError,
    RusticResult,
    jiff::{Timestamp, Unit, Zoned},
    repofile::{Metadata, Node, NodeType, SnapshotFile, SnapshotSummary},
    shared_fs::save_blobs,
};
use serde::{Deserialize, Serialize};

use crate::tree_editor::TreeEditor;

/// Allows to edit a snapshot without checking out the whole root tree.
///
/// Instead, only the added/modified and deleted files and directories are
/// tracked. The snapshot itself is never modified; [`SparseStage::commit`]
/// writes the changes into the repository and stores a new snapshot.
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

    /// The restic snapshot this staging is based on.
    snapshot: SnapshotFile,
}

impl SparseStage {
    /// The subdirectory holding added and modified files.
    const FILES: &'static str = "files";

    /// The subdirectory holding deleted files and directories.
    const DELETED: &'static str = "deleted";

    /// The manifest file holding the staging area's metadata.
    const MANIFEST: &'static str = "manifest.json";

    /// Creates a new staging area based on the latest snapshot in `repo`.
    ///
    /// The staging directory is created if it does not exist yet. The staging
    /// area's id is read from `{staging_directory}/manifest.json`; if the
    /// manifest does not exist yet, a new id is generated and stored.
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
    /// * If the manifest could not be read or written.
    /// * If the snapshots could not be read from the repository.
    /// * If the repository contains no snapshot.
    pub fn new<S: Open>(
        staging_directory: impl Into<PathBuf>,
        repo: &Repository<S>,
    ) -> RusticResult<Self> {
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
        let id = Self::load_or_create_id(&staging_directory)?;
        let snapshot = Self::base_snapshot(repo, &id)?;
        Ok(Self {
            id,
            staging_directory,
            snapshot,
        })
    }

    /// Selects the base snapshot for the staging area with the given id.
    ///
    /// The latest snapshot tagged with `device:{id}` is preferred. If there is
    /// none, the latest snapshot in the repository is used.
    fn base_snapshot<S: Open>(repo: &Repository<S>, id: &str) -> RusticResult<SnapshotFile> {
        let tag = format!("device:{id}");
        let tagged = repo.get_matching_snapshots(|snapshot| snapshot.tags.contains(&tag))?;
        let latest = tagged
            .into_iter()
            .max_by_key(|snapshot| snapshot.time.clone());
        let latest = match latest {
            Some(snapshot) => Some(snapshot),
            None => repo
                .get_all_snapshots()?
                .into_iter()
                .max_by_key(|snapshot| snapshot.time.clone()),
        };
        latest.ok_or_else(|| {
            RusticError::new(
                ErrorKind::InvalidInput,
                "Repository contains no snapshot to base the staging area on.",
            )
            .attach_context("staging_id", id.to_string())
        })
    }

    /// Reads the staging area's id from the manifest, creating it if needed.
    fn load_or_create_id(staging_directory: &Path) -> RusticResult<String> {
        let manifest_path = staging_directory.join(Self::MANIFEST);
        if manifest_path.exists() {
            let contents = fs::read_to_string(&manifest_path).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read staging manifest `{manifest_path}`.",
                    err,
                )
                .attach_context("path", manifest_path.display().to_string())
            })?;
            let manifest: Manifest = serde_json::from_str(&contents).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InvalidInput,
                    "Failed to parse staging manifest `{manifest_path}`.",
                    err,
                )
                .attach_context("path", manifest_path.display().to_string())
            })?;
            return Ok(manifest.id);
        }

        let manifest = Manifest {
            id: human_ids::generate(None),
        };
        let contents = serde_json::to_string_pretty(&manifest).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to serialize staging manifest.",
                err,
            )
        })?;
        fs::write(&manifest_path, contents).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to write staging manifest `{manifest_path}`.",
                err,
            )
            .attach_context("path", manifest_path.display().to_string())
        })?;
        Ok(manifest.id)
    }

    /// The human readable identifier of this staging area.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }

    /// The snapshot this staging area is based on.
    #[must_use]
    pub const fn snapshot(&self) -> &SnapshotFile {
        &self.snapshot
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
        File::options()
            .read(true)
            .write(true)
            .create(true)
            .open(&destination)
            .map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to open file `{destination}`.",
                    err,
                )
                .attach_context("path", destination.display().to_string())
            })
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
        let staged = self.files_directory().join(&path);
        if staged.is_dir() {
            fs::remove_dir_all(&staged).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to discard staged directory `{staged}`.",
                    err,
                )
                .attach_context("path", staged.display().to_string())
            })?;
        } else if staged.exists() {
            fs::remove_file(&staged).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to discard staged file `{staged}`.",
                    err,
                )
                .attach_context("path", staged.display().to_string())
            })?;
        }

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

    /// Reads the staged version of `path`.
    ///
    /// If the file was added or modified, the staged contents are returned.
    /// Otherwise the contents are read from the snapshot. Reading a path that
    /// is marked as deleted or does not exist fails.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository containing the base snapshot
    /// * `path` - The path within the snapshot
    ///
    /// # Errors
    ///
    /// * If `path` is not a valid relative snapshot path.
    /// * If the file is marked as deleted or does not exist.
    /// * If the file could not be read.
    pub fn read<S: IndexedFull>(
        &self,
        repo: &Repository<S>,
        path: impl AsRef<Path>,
    ) -> RusticResult<Vec<u8>> {
        let path = relative_path(path.as_ref())?;
        if self.is_deleted(&path) {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "File `{path}` is marked as deleted in the staging area.",
            )
            .attach_context("path", path.display().to_string()));
        }

        let staged = self.files_directory().join(&path);
        if staged.is_file() {
            return fs::read(&staged).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read staged file `{staged}`.",
                    err,
                )
                .attach_context("path", staged.display().to_string())
            });
        }

        let node = self.snapshot_node(repo, &path)?;
        let mut contents = Vec::new();
        repo.dump(&node, &mut contents)?;
        Ok(contents)
    }

    /// Writes all staged changes into the repository and stores a new snapshot.
    ///
    /// Added and modified files are chunked and stored as data blobs, deleted
    /// paths are removed from the tree. Unchanged subtrees are reused, so only
    /// the trees along the changed paths are written.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to write to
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
    ) -> RusticResult<SnapshotFile> {
        self.commit_inner(repo, &self.files_directory(), None)
    }

    /// Writes all staged changes into the repository and stores a new snapshot.
    ///
    /// Like [`SparseStage::commit`], but every chunk written to the repository
    /// is also stored into `cache`. Files which were just uploaded can then be
    /// read from the cache without downloading them again.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to write to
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
    pub fn commit_cached<S: Open + IndexedTree>(
        &self,
        repo: &Repository<S>,
        cache: &crate::cache::Cache,
    ) -> RusticResult<SnapshotFile> {
        self.commit_inner(repo, &self.files_directory(), Some(cache))
    }

    /// Commits the staged files from `files_directory`, reading frozen files
    /// from `frozen_directory` when present there.
    ///
    /// Frozen files take precedence over the live staging directory, so the
    /// frozen point-in-time view is what gets committed.
    pub fn commit_with_frozen<S: Open + IndexedTree>(
        &self,
        repo: &Repository<S>,
        files_directory: &Path,
        frozen_directory: &Path,
        cache: &crate::cache::Cache,
    ) -> RusticResult<SnapshotFile> {
        self.commit_inner_merged(repo, files_directory, Some(frozen_directory), Some(cache))
    }

    fn commit_inner<S: Open + IndexedTree>(
        &self,
        repo: &Repository<S>,
        files_directory: &Path,
        cache: Option<&crate::cache::Cache>,
    ) -> RusticResult<SnapshotFile> {
        self.commit_inner_merged(repo, files_directory, None, cache)
    }

    fn commit_inner_merged<S: Open + IndexedTree>(
        &self,
        repo: &Repository<S>,
        files_directory: &Path,
        frozen_directory: Option<&Path>,
        cache: Option<&crate::cache::Cache>,
    ) -> RusticResult<SnapshotFile> {
        let mut summary = SnapshotSummary::default();
        let mut editor = TreeEditor::new(repo, self.snapshot.tree)?;

        for path in self.deleted_paths()? {
            editor.delete(path)?;
        }

        let mut paths = collect_paths(files_directory)?;
        if let Some(frozen_directory) = frozen_directory {
            paths.extend(collect_paths(frozen_directory)?);
        }
        for path in paths {
            let mut local = files_directory.join(&path);
            if let Some(frozen_directory) = frozen_directory {
                let frozen = frozen_directory.join(&path);
                if frozen.exists() {
                    local = frozen;
                }
            }
            if local.is_dir() {
                let Some(file_name) = path.file_name() else {
                    return Err(RusticError::new(
                        ErrorKind::Internal,
                        "Unexpected missing file name",
                    ));
                };
                let node = Node::new_node(file_name, NodeType::Dir, Metadata::default());
                editor.insert(path, node)?;
            } else {
                let node = match cache {
                    Some(cache) => {
                        self.file_node_cached(repo, cache, &local, &path, &mut summary)?
                    }
                    None => self.file_node(repo, &local, &path, &mut summary)?,
                };
                editor.insert(path, node)?;
            }
        }

        let (_, _tree_id) = editor.build(&mut summary)?;

        let mut snapshot = self.snapshot.clone();
        snapshot.id = Default::default();
        snapshot.original = Some(self.snapshot.id);
        snapshot.parent = Some(self.snapshot.id);
        snapshot.tree = _tree_id;
        snapshot.tags.add(format!("device:{}", self.id));
        snapshot.tags.add(format!("parents:{}", self.snapshot.id));
        // Ensure the new snapshot sorts strictly after the base snapshot, so it
        // is always newer than the snapshot it was derived from.
        let now = Zoned::now();
        let after_base = self
            .snapshot
            .time
            .checked_add(rustic_core::jiff::Span::new().milliseconds(1))
            .unwrap_or_else(|_| self.snapshot.time.clone());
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
        Ok(insert_snapshot)
    }

    /// Strips the snapshot's backup root from an absolute path.
    fn relative_to_root(&self, path: &Path) -> PathBuf {
        self.snapshot
            .paths
            .iter()
            .filter_map(|root| {
                path.strip_prefix(root)
                    .or_else(|_| path.strip_prefix(root.trim_start_matches('/')))
                    .ok()
            })
            .min_by_key(|path| path.components().count())
            .unwrap_or(path)
            .to_path_buf()
    }

    /// Returns the node of `path` from the base snapshot.
    fn snapshot_node<S: IndexedTree>(
        &self,
        repo: &Repository<S>,
        path: &Path,
    ) -> RusticResult<Node> {
        let root = repo.node_from_snapshot_and_path(&self.snapshot, "")?;
        repo.ls(&root, &LsOptions::default())?
            .filter_map(Result::ok)
            .find_map(|(candidate, node)| {
                (self.relative_to_root(&candidate) == path).then_some(node)
            })
            .ok_or_else(|| {
                RusticError::new(
                    ErrorKind::InvalidInput,
                    "File `{path}` not found in snapshot.",
                )
                .attach_context("path", path.display().to_string())
            })
    }

    /// Builds the node for a staged file, storing its contents as data blobs.
    fn file_node<S: IndexedTree>(
        &self,
        repo: &Repository<S>,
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
        let content: Vec<DataId> = save_blobs(repo, file, size, summary)?;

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

        node.content = Some(content);
        Ok(node)
    }

    /// Builds the node for a staged file, storing its contents as data blobs.
    ///
    /// Every chunk written to the repository is also stored into `cache`, so
    /// the just-uploaded data does not need to be downloaded again.
    fn file_node_cached<S: IndexedTree>(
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
        node.content = Some(content);
        Ok(node)
    }

    /// Returns the relative paths of all staged files.
    fn staged_paths(&self) -> RusticResult<BTreeSet<PathBuf>> {
        collect_paths(&self.files_directory())
    }

    /// Returns the relative paths of all deletion markers.
    fn deleted_paths(&self) -> RusticResult<BTreeSet<PathBuf>> {
        collect_paths(&self.deleted_directory())
    }

    /// Returns whether `path` is marked as deleted.
    fn is_deleted(&self, path: &Path) -> bool {
        self.deleted_directory().join(path).exists()
    }

    /// Removes the deletion marker for `path`, if any.
    fn unmark_deleted(&self, path: &Path) -> RusticResult<()> {
        let marker = self.deleted_directory().join(path);
        if marker.exists() {
            fs::remove_file(&marker).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to remove deletion marker `{marker}`.",
                    err,
                )
                .attach_context("path", marker.display().to_string())
            })?;
        }
        Ok(())
    }
}

/// Builds a file [`Node`] for a file on disk at `local`, named after `path`.
///
/// The content ids are not filled in; this is meant for reading the file back
/// through the snapshot after its content has been uploaded.
pub(crate) fn node_from_path(local: &Path, path: &Path) -> RusticResult<Node> {
    let metadata = fs::metadata(local).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to read metadata of `{local}`.",
            err,
        )
        .attach_context("path", local.display().to_string())
    })?;
    let name = path.file_name().ok_or_else(|| {
        RusticError::new(
            ErrorKind::InvalidInput,
            "Staged path `{path}` has no file name.",
        )
        .attach_context("path", path.display().to_string())
    })?;
    let mut node = Node::new_node(name, NodeType::File, Metadata::default());
    node.meta.size = metadata.len();
    Ok(node)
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
            if path.is_dir() {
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

/// Metadata persisted in `{staging_directory}/manifest.json`.
#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    /// Human readable identifier of the staging area.
    id: String,
}
