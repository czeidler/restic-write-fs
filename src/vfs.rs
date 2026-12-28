use std::{fmt, fs};

use std::sync::RwLock;
use std::{
    collections::BTreeMap,
    ffi::{OsStr, OsString},
    path::{Component, Path, PathBuf},
};

use bytes::Bytes;
use runtime_format::{FormatArgs, FormatKey, FormatKeyError};
use rustic_core::jiff::{Timestamp, Unit, Zoned};
use rustic_core::repofile::{Metadata, Node, NodeType, SnapshotFile, SnapshotSummary};
use rustic_core::{
    ErrorKind, IndexedFull, IndexedFullStatus, Open, Repository, RusticError, RusticResult, TreeId,
};
use serde::{Deserialize, Serialize};
use strum::EnumString;

use crate::cache::Cache;
use crate::vfs_file::{CachedOpenFile, VFSFile};
use crate::{SparseStage, merge_branches};

/// A formatted snapshot.
///
/// To be formatted with [`runtime_format`].
///
/// The following keys are available:
/// * `id`: the snapshot id
/// * `long_id`: the snapshot id as a string
/// * `time`: the snapshot time
/// * `username`: the snapshot username
/// * `hostname`: the snapshot hostname
/// * `label`: the snapshot label
/// * `tags`: the snapshot tags
/// * `backup_start`: the snapshot backup start time
/// * `backup_end`: the snapshot backup end time
#[derive(Debug)]
pub(crate) struct FormattedSnapshot<'a> {
    /// The snapshot file.
    pub(crate) snap: &'a SnapshotFile,
    /// The time format to use.
    pub(crate) time_format: &'a str,
}

impl FormatKey for FormattedSnapshot<'_> {
    fn fmt(&self, key: &str, f: &mut fmt::Formatter<'_>) -> Result<(), FormatKeyError> {
        match key {
            "id" => write!(f, "{}", self.snap.id),
            "long_id" => write!(f, "{:?}", self.snap.id),
            "time" => write!(f, "{}", self.snap.time.strftime(self.time_format)),
            "username" => write!(f, "{}", self.snap.username),
            "hostname" => write!(f, "{}", self.snap.hostname),
            "label" => write!(f, "{}", self.snap.label),
            "tags" => write!(f, "{}", self.snap.tags),
            "backup_start" => {
                if let Some(summary) = &self.snap.summary {
                    write!(f, "{}", summary.backup_start.strftime(self.time_format))
                } else {
                    write!(f, "no_backup_start")
                }
            }
            "backup_end" => {
                if let Some(summary) = &self.snap.summary {
                    write!(f, "{}", summary.backup_end.strftime(self.time_format))
                } else {
                    write!(f, "no_backup_end")
                }
            }

            _ => return Err(FormatKeyError::UnknownKey),
        }
        .map_err(FormatKeyError::Fmt)
    }
}

/// [`VfsErrorKind`] describes the errors that can be returned from the Virtual File System
#[derive(thiserror::Error, Debug, displaydoc::Display)]
pub enum VfsErrorKind {
    /// Directory exists as non-virtual directory
    DirectoryExistsAsNonVirtual,
    /// Only normal paths allowed
    OnlyNormalPathsAreAllowed,
    /// Name `{0:?}` doesn't exist
    NameDoesNotExist(OsString),
}

pub(crate) type VfsResult<T> = Result<T, VfsErrorKind>;

#[derive(Debug, Clone, Copy)]
/// `IdenticalSnapshot` describes how to handle identical snapshots.
pub enum IdenticalSnapshot {
    /// create a link to the previous identical snapshots
    AsLink,
    /// make a dir, i.e. don't add special treatment for identical snapshots
    AsDir,
}

#[derive(Debug, Clone, Copy)]
/// `Latest` describes whether a `latest` entry should be added.
pub enum Latest {
    /// Add `latest` as directory with identical content as the last snapshot by time.
    AsDir,
    /// Add `latest` as symlink
    AsLink,
    /// Don't add a `latest` entry
    No,
}

#[derive(Debug)]
/// A potentially virtual tree in the [`Vfs`]
enum VfsTree {
    /// A symlink to the given link target
    Link(OsString),
    /// A repository tree; id of the tree
    RusticTree(TreeId),
    /// A purely virtual tree containing subtrees
    VirtualTree(BTreeMap<OsString, Self>),
}

#[derive(Debug)]
/// A resolved path within a [`Vfs`]
enum VfsPath<'a> {
    /// Path is the given symlink
    Link(&'a OsString),
    /// Path is within repository, give the tree [`Id`] and remaining path.
    RusticPath(&'a TreeId, PathBuf),
    /// Path is the given virtual tree
    VirtualTree(&'a BTreeMap<OsString, VfsTree>),
}

impl VfsTree {
    /// Create a new [`VfsTree`]
    fn new() -> Self {
        Self::VirtualTree(BTreeMap::new())
    }

    /// Add some tree to this root tree at the given path
    ///
    /// # Arguments
    ///
    /// * `path` - The path to add the tree to
    /// * `new_tree` - The tree to add
    ///
    /// # Errors
    ///
    /// * If the path is not a normal path
    /// * If the path is a directory in the repository
    ///
    /// # Returns
    ///
    /// `Ok(())` if the tree was added successfully
    fn add_tree(&mut self, path: &Path, new_tree: Self) -> VfsResult<()> {
        let mut tree = self;
        let mut components = path.components();
        let Some(Component::Normal(last)) = components.next_back() else {
            return Err(VfsErrorKind::OnlyNormalPathsAreAllowed);
        };

        for comp in components {
            if let Component::Normal(name) = comp {
                match tree {
                    Self::VirtualTree(virtual_tree) => {
                        tree = virtual_tree
                            .entry(name.to_os_string())
                            .or_insert(Self::VirtualTree(BTreeMap::new()));
                    }
                    _ => {
                        return Err(VfsErrorKind::DirectoryExistsAsNonVirtual);
                    }
                }
            }
        }

        let Self::VirtualTree(virtual_tree) = tree else {
            return Err(VfsErrorKind::DirectoryExistsAsNonVirtual);
        };

        _ = virtual_tree.insert(last.to_os_string(), new_tree);
        Ok(())
    }

    /// Get the tree at this given path.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to get the tree for
    ///
    /// # Errors
    ///
    // TODO: Document errors
    ///
    /// # Returns
    ///
    /// If the path is within a real repository tree, this returns the [`VfsTree::RusticTree`] and the remaining path
    fn get_path(&self, path: &Path) -> VfsResult<VfsPath<'_>> {
        let mut tree = self;
        let mut components = path.components();
        loop {
            match tree {
                Self::RusticTree(id) => {
                    let path: PathBuf = components.collect();
                    return Ok(VfsPath::RusticPath(id, path));
                }
                Self::VirtualTree(virtual_tree) => match components.next() {
                    Some(Component::Normal(name)) => {
                        if let Some(new_tree) = virtual_tree.get(name) {
                            tree = new_tree;
                        } else {
                            return Err(VfsErrorKind::NameDoesNotExist(name.to_os_string()));
                        }
                    }
                    None => {
                        return Ok(VfsPath::VirtualTree(virtual_tree));
                    }

                    _ => {}
                },
                Self::Link(target) => return Ok(VfsPath::Link(target)),
            }
        }
    }
}

#[cfg_attr(feature = "clap", derive(clap::ValueEnum))]
#[derive(Debug, Clone, Copy, EnumString, serde::Deserialize, serde::Serialize)]
//#[strum(ascii_case_insensitive)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
/// Policy to describe how to handle access to a file
pub enum FilePolicy {
    /// Don't allow reading the file
    Forbidden,
    /// Read the file
    Read,
}

type IndexedRepo = Repository<IndexedFullStatus>;

#[derive(Debug)]
/// A virtual file system which offers repository contents
pub struct Vfs {
    /// The root tree
    tree: VfsTree,

    repo: IndexedRepo,
    snapshot: RwLock<SnapshotFile>,
    device_id: String,
    cache: Cache,
    /// Staging area for modified files. Not yet used by the read-only paths.
    staging_area: SparseStage,
    open_files: RwLock<BTreeMap<u64, VFSFile>>,
}

/// Metadata persisted in `{staging_directory}/manifest.json`.
#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    /// Human readable identifier of the staging area.
    id: String,
}

impl Vfs {
    /// The manifest file holding the staging area's metadata.
    const MANIFEST: &'static str = "manifest.json";

    /// Create a new [`Vfs`] from a directory [`Node`].
    ///
    /// # Arguments
    ///
    /// * `node` - The directory [`Node`] to create the [`Vfs`] from
    ///
    /// # Panics
    ///
    /// * If the node is not a directory
    #[must_use]
    pub fn from_dir_node(
        repo: IndexedRepo,
        node: &Node,
        base_dir: impl Into<std::path::PathBuf>,
    ) -> RusticResult<Self> {
        let tree = VfsTree::RusticTree(node.subtree.unwrap());

        let base_dir = base_dir.into();
        let cache = Cache::new(base_dir.join("cache"))?;
        let device_id = Self::load_or_create_id(&base_dir)?;
        let staging_area = SparseStage::new(base_dir.join("staging"), &device_id)?;
        let open_files = RwLock::new(BTreeMap::new());

        let snapshot = Self::base_snapshot(&repo, &device_id)?;

        Ok(Self {
            tree,
            repo,
            snapshot: RwLock::new(snapshot),
            device_id,
            cache,
            staging_area,
            open_files,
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

    /// Writes all staged changes to the repository and stores a new snapshot.
    ///
    /// All currently open, staged files are frozen first, so writes which
    /// arrive while the upload is running copy the frozen file back into the
    /// staging area and are picked up by the next snapshot. Uploaded chunks are
    /// stored into the cache, so the just-uploaded files can be read without
    /// downloading them again.
    ///
    /// # Errors
    ///
    /// * If a file could not be frozen or unfrozen.
    /// * If the snapshot could not be created.
    pub fn snapshot(&self) -> RusticResult<rustic_core::repofile::SnapshotFile> {
        let frozen_directory = self.staging_area.staging_directory().join("frozen");

        // Freeze open staged files and remember which paths were frozen.
        {
            let open_files = self.open_files.read().unwrap();
            for file in open_files.values() {
                file.freeze(&self.staging_area, &frozen_directory)?;
            }
        }

        let existing_snapshot = self.snapshot.read().unwrap();
        let snapshot = self.staging_area.commit(
            &self.repo,
            &self.staging_area.files_directory(),
            &frozen_directory,
            &self.cache,
            &*existing_snapshot,
        )?;
        drop(existing_snapshot);

        // Unfreeze the handles. Files without concurrent writes fall back to the
        // freshly committed content, served from the cache.
        let open_files = self.open_files.read().unwrap();
        for file in open_files.values() {
            if !file.is_frozen() {
                continue;
            }
            let node = self
                .repo
                .node_from_snapshot_and_path(&snapshot, &file.path().to_string_lossy())
                .ok();
            file.unfreeze(
                &self.repo,
                &self.cache,
                &self.staging_area,
                &frozen_directory,
                node.as_ref(),
            )?;
        }
        Ok(snapshot)
    }

    pub fn sync(&self, snapshot: bool) -> RusticResult<rustic_core::repofile::SnapshotFile> {
        if snapshot {
            self.snapshot()?;
        }
        let (tree, parents) = merge_branches(&self.repo, &self.device_id)?;
        let mut existing_snapshot = self.snapshot.write().unwrap();
        if existing_snapshot.tree == tree {
            return Ok(existing_snapshot.clone());
        }

        let mut snapshot = existing_snapshot.clone();
        snapshot.id = Default::default();
        snapshot.original = Some(snapshot.id);
        snapshot.parent = Some(snapshot.id);
        snapshot.parents = parents.into_iter().map(|it| it.id).collect();
        snapshot.tree = tree;
        snapshot.tags.add(format!("device:{}", self.device_id));
        // Ensure the new snapshot sorts strictly after the base snapshot, so it
        // is always newer than the snapshot it was derived from.
        let now = Zoned::now();
        let after_base = snapshot
            .time
            .checked_add(rustic_core::jiff::Span::new().milliseconds(1))
            .unwrap_or_else(|_| snapshot.time.clone());
        snapshot.time = now.max(after_base);
        let mut summary = SnapshotSummary::default();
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

        self.repo.save_snapshots(vec![snapshot.clone()])?;
        let insert_snapshot = self
            .repo
            .get_matching_snapshots(|s| s.time == snapshot.time)?
            .first()
            .ok_or(RusticError::new(
                ErrorKind::Internal,
                "Inserted snapshot not found",
            ))?
            .clone();

        *existing_snapshot = insert_snapshot.clone();
        Ok(insert_snapshot)
    }

    /// Create a new [`Vfs`] from a list of snapshots.
    ///
    /// # Arguments
    ///
    /// * `snapshots` - The snapshots to create the [`Vfs`] from
    /// * `path_template` - The template for the path of the snapshots
    /// * `time_template` - The template for the time of the snapshots
    /// * `latest_option` - Whether to add a `latest` entry
    /// * `id_snap_option` - Whether to add a link to identical snapshots
    ///
    /// # Errors
    ///
    /// * If the path is not a normal path
    /// * If the path is a directory in the repository
    /*
        #[allow(clippy::too_many_lines)]
        pub fn from_snapshots(
            mut snapshots: Vec<SnapshotFile>,
            path_template: &str,
            time_template: &str,
            latest_option: Latest,
            id_snap_option: IdenticalSnapshot,
        ) -> RusticResult<Self> {
            snapshots.sort_unstable();
            let mut tree = VfsTree::new();

            // to handle identical trees
            let mut last_parent = None;
            let mut last_name = None;
            let mut last_tree = TreeId::default();

            // to handle "latest" entries
            let mut dirs_for_link = BTreeMap::new();
            let mut dirs_for_snap = BTreeMap::new();

            for snap in snapshots {
                let path = FormatArgs::new(
                    path_template,
                    &FormattedSnapshot {
                        snap: &snap,
                        time_format: time_template,
                    },
                )
                .to_string();
                let path = Path::new(&path);
                let filename = path.file_name().map(OsStr::to_os_string);
                let parent_path = path.parent().map(Path::to_path_buf);

                // Save paths for latest entries, if requested
                if matches!(latest_option, Latest::AsLink) {
                    _ = dirs_for_link.insert(parent_path.clone(), filename.clone());
                }
                if matches!(latest_option, Latest::AsDir) {
                    _ = dirs_for_snap.insert(parent_path.clone(), snap.tree);
                }

                // Create the entry, potentially as symlink if requested
                if last_parent != parent_path || last_name != filename {
                    if matches!(id_snap_option, IdenticalSnapshot::AsLink)
                        && last_parent == parent_path
                        && last_tree == snap.tree
                    {
                        if let Some(name) = last_name {
                            tree.add_tree(path, VfsTree::Link(name.clone()))
                                .map_err(|err| {
                                    RusticError::with_source(
                                        ErrorKind::Vfs,
                                        "Failed to add a link `{name}` to root tree at `{path}`",
                                        err,
                                    )
                                    .attach_context("path", path.display().to_string())
                                    .attach_context("name", name.to_string_lossy())
                                    .ask_report()
                                })?;
                        }
                    } else {
                        tree.add_tree(path, VfsTree::RusticTree(snap.tree))
                            .map_err(|err| {
                                RusticError::with_source(
                                    ErrorKind::Vfs,
                                    "Failed to add repository tree `{tree_id}` to root tree at `{path}`",
                                    err,
                                )
                                .attach_context("path", path.display().to_string())
                                .attach_context("tree_id", snap.tree.to_string())
                                .ask_report()
                            })?;
                    }
                }
                last_parent = parent_path;
                last_name = filename;
                last_tree = snap.tree;
            }

            // Add latest entries if requested
            match latest_option {
                Latest::No => {}
                Latest::AsLink => {
                    for (path, target) in dirs_for_link {
                        if let (Some(mut path), Some(target)) = (path, target) {
                            path.push("latest");
                            tree.add_tree(&path, VfsTree::Link(target.clone()))
                                .map_err(|err| {
                                    RusticError::with_source(
                                        ErrorKind::Vfs,
                                        "Failed to link latest `{target}` entry to root tree at `{path}`",
                                        err,
                                    )
                                    .attach_context("path", path.display().to_string())
                                    .attach_context("target", target.to_string_lossy())
                                    .attach_context("latest", "link")
                                    .ask_report()
                                })?;
                        }
                    }
                }
                Latest::AsDir => {
                    for (path, subtree) in dirs_for_snap {
                        if let Some(mut path) = path {
                            path.push("latest");
                            tree.add_tree(&path, VfsTree::RusticTree(subtree))
                                .map_err(|err| {
                                    RusticError::with_source(
                                        ErrorKind::Vfs,
                                        "Failed to add latest subtree id `{id}` to root tree at `{path}`",
                                        err,
                                    )
                                    .attach_context("path", path.display().to_string())
                                    .attach_context("tree_id", subtree.to_string())
                                    .attach_context("latest", "dir")
                                    .ask_report()
                                })?;
                        }
                    }
                }
            }
            Ok(Self { tree })
        }
    */

    pub fn open(&self, path: &Path) -> RusticResult<Option<u64>> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        if self.staging_area.is_deleted(relative) {
            return Ok(None);
        }
        let file = if let Some(staged) = self.staged_path(path)? {
            let metadata = fs::symlink_metadata(&staged).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read metadata of staged path `{staged}`.",
                    err,
                )
                .attach_context("path", staged.display().to_string())
            })?;
            if !metadata.is_file() {
                return Ok(None);
            }
            let handle = self.staging_area.open_file(relative)?;
            VFSFile::from_staged_file(relative, handle)
        } else {
            let node = self.node_from_path(path)?;
            VFSFile::new(&self.repo, relative, &node)?
        };
        let fh = {
            let mut open_files = self.open_files.write().unwrap();
            let fh = open_files.last_key_value().map_or(0, |(fh, _)| *fh + 1);
            _ = open_files.insert(fh, file);
            fh
        };
        Ok(Some(fh))
    }

    /// Remove a file or directory from the snapshot.
    ///
    /// The removal is staged in the staging area and takes effect on the next
    /// snapshot. Staged additions of the path are discarded.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to remove
    ///
    /// # Errors
    ///
    /// * If the path does not exist or is already marked as deleted.
    /// * If the deletion marker could not be written.
    pub fn unlink(&self, path: &Path) -> RusticResult<()> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        if relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot remove the root directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        // Ensure the path exists and is not already deleted.
        self.getattr(path)?;
        if self.node_from_path(path).is_err() {
            self.staging_area.discard(relative)
        } else {
            self.staging_area.remove(relative)
        }
    }

    /// Create a directory at `path`.
    ///
    /// The directory is staged in the staging area and takes effect on the next
    /// snapshot.
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the new directory
    ///
    /// # Errors
    ///
    /// * If the path is invalid or already exists.
    /// * If the directory could not be created in the staging area.
    pub fn mkdir(&self, path: &Path) -> RusticResult<()> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        if relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot create the root directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if self.getattr(path).is_ok() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Path `{path}` already exists.",
            )
            .attach_context("path", path.display().to_string()));
        }
        self.staging_area.add_directory(relative)
    }

    /// Remove a directory from the snapshot.
    ///
    /// The removal is staged in the staging area and takes effect on the next
    /// snapshot. Staged additions of the path are discarded.
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the directory to remove
    ///
    /// # Errors
    ///
    /// * If the path does not exist, is not a directory, or is already marked
    ///   as deleted.
    /// * If the deletion marker could not be written.
    pub fn rmdir(&self, path: &Path) -> RusticResult<()> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        if relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot remove the root directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        let (_, node_type) = self.getattr(path)?;
        if !matches!(node_type, NodeType::Dir) {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Path `{path}` is not a directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if self.node_from_path(path).is_err() {
            self.staging_area.discard(relative)
        } else {
            self.staging_area.remove(relative)
        }
    }

    /// Create a symbolic link at `path` pointing to `target`.
    ///
    /// The symlink is staged in the staging area and takes effect on the next
    /// snapshot.
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the new symlink
    /// * `target` - The link target
    ///
    /// # Errors
    ///
    /// * If the path is invalid or already exists.
    /// * If the symlink could not be created in the staging area.
    pub fn symlink(&self, path: &Path, target: &Path) -> RusticResult<()> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        if relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot create a symlink at the root directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if self.getattr(path).is_ok() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Path `{path}` already exists.",
            )
            .attach_context("path", path.display().to_string()));
        }
        self.staging_area.symlink(relative, target)
    }

    /// Create a hard link at `new_path` pointing to the existing file `path`.
    ///
    /// The hard link is staged in the staging area and takes effect on the next
    /// snapshot.
    ///
    /// # Arguments
    ///
    /// * `path` - The existing file
    /// * `new_path` - The path of the new hard link
    ///
    /// # Errors
    ///
    /// * If either path is invalid or `new_path` already exists.
    /// * If `path` is not a regular file.
    /// * If the hard link could not be created in the staging area.
    pub fn link(&self, path: &Path, new_path: &Path) -> RusticResult<()> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        let new_relative = new_path.strip_prefix("/").unwrap_or(new_path);
        if new_relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot create a hard link at the root directory.",
            )
            .attach_context("path", new_path.display().to_string()));
        }
        if self.getattr(new_path).is_ok() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Path `{new_path}` already exists.",
            )
            .attach_context("path", new_path.display().to_string()));
        }
        let (_, node_type) = self.getattr(path)?;
        if !matches!(node_type, NodeType::File) {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot create a hard link to non-file path `{path}`.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if self.staged_path(path)?.is_none() {
            self.stage_path(path)?;
        }
        self.staging_area.link(relative, new_relative)
    }

    pub fn release(&self, fh: u64) {
        _ = self.open_files.write().unwrap().remove(&fh);
    }

    pub fn read(&self, fh: u64, offset: usize, size: usize) -> RusticResult<Option<Bytes>> {
        if let Some(file) = self.open_files.read().unwrap().get(&fh) {
            let data = file.read_file_at(&self.repo, &self.cache, offset, size)?;
            return Ok(Some(data));
        } else {
            return Ok(None);
        }
    }

    pub fn write(&self, fh: u64, offset: usize, data: Vec<u8>) -> RusticResult<Option<u32>> {
        let open_files = self.open_files.read().unwrap();
        let Some(file) = open_files.get(&fh) else {
            return Ok(None);
        };
        let written =
            file.write_file_at(&self.repo, &self.cache, &self.staging_area, offset, &data)?;
        Ok(Some(u32::try_from(written).map_err(|err| {
            RusticError::with_source(ErrorKind::Internal, "Failed convert usize to u32`", err)
                .ask_report()
        })?))
    }

    /// Get the metadata and node type for the specified path.
    ///
    /// Staged files and directories take precedence over the repository
    /// contents. If the path is marked as deleted in the staging area, an
    /// error is returned.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to get the attributes for
    ///
    /// # Errors
    ///
    /// * If the path does not exist or is marked as deleted.
    pub fn getattr(&self, path: &Path) -> RusticResult<(Metadata, NodeType)> {
        if let Some(staged) = self.staged_path(path)? {
            let metadata = fs::symlink_metadata(&staged).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read metadata of staged path `{staged}`.",
                    err,
                )
                .attach_context("path", staged.display().to_string())
            })?;
            return staged_metadata(&staged, &metadata);
        }
        let node = self.node_from_path(path)?;
        Ok((node.meta, node.node_type))
    }

    /// List the extended attribute names of the specified path.
    ///
    /// Staged files and directories take precedence over the repository
    /// contents. If the path is marked as deleted in the staging area, an
    /// error is returned.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to list the extended attributes for
    ///
    /// # Errors
    ///
    /// * If the path does not exist or is marked as deleted.
    /// * If the extended attributes of a staged path could not be read.
    pub fn listxattr(&self, path: &Path) -> RusticResult<Vec<String>> {
        if let Some(staged) = self.staged_path(path)? {
            return staged_xattr_names(&staged);
        }
        let node = self.node_from_path(path)?;
        Ok(node
            .meta
            .extended_attributes
            .into_iter()
            .map(|attr| attr.name)
            .collect())
    }

    /// Get the value of an extended attribute of the specified path.
    ///
    /// Staged files and directories take precedence over the repository
    /// contents. If the path is marked as deleted in the staging area, an
    /// error is returned.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to get the extended attribute for
    /// * `name` - The name of the extended attribute
    ///
    /// # Errors
    ///
    /// * If the path does not exist or is marked as deleted.
    /// * If the extended attribute of a staged path could not be read.
    ///
    /// # Returns
    ///
    /// The value of the extended attribute, or `None` if it does not exist.
    pub fn getxattr(&self, path: &Path, name: &OsStr) -> RusticResult<Option<Vec<u8>>> {
        if let Some(staged) = self.staged_path(path)? {
            return staged_xattr_value(&staged, name);
        }
        let node = self.node_from_path(path)?;
        Ok(node
            .meta
            .extended_attributes
            .into_iter()
            .find(|attr| name == OsStr::new(&attr.name))
            .map(|attr| attr.value.unwrap_or_default()))
    }

    /// Set the value of an extended attribute of the specified path.
    ///
    /// If the path is not staged yet, its current contents are copied into the
    /// staging area first, so the attribute is applied to the staged copy.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to set the extended attribute for
    /// * `name` - The name of the extended attribute
    /// * `value` - The value of the extended attribute
    ///
    /// # Errors
    ///
    /// * If the path does not exist or is marked as deleted.
    /// * If the path could not be staged.
    /// * If the extended attribute could not be set.
    pub fn setxattr(&self, path: &Path, name: &OsStr, value: &[u8]) -> RusticResult<()> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        if relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot set extended attributes on the root directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if self.staged_path(path)?.is_none() {
            self.stage_path(path)?;
        }
        self.staging_area.setxattr(relative, name, value)
    }

    /// Copies the repository contents of `path` into the staging area.
    fn stage_path(&self, path: &Path) -> RusticResult<()> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        let node = self.node_from_path(path)?;
        if node.is_dir() {
            self.staging_area.add_directory(relative)?;
        } else if node.is_symlink() {
            let target = node.node_type.to_link();
            self.staging_area.symlink(relative, target)?;
        } else {
            let open_file = CachedOpenFile::from_node(&self.repo, &node)?;
            VFSFile::stage_file(
                &self.repo,
                &self.cache,
                &self.staging_area,
                relative,
                &open_file,
            )?;
        }
        for attr in &node.meta.extended_attributes {
            self.staging_area.setxattr(
                relative,
                OsStr::new(&attr.name),
                attr.value.as_deref().unwrap_or_default(),
            )?;
        }
        Ok(())
    }

    /// Get the link target of a symlink at the specified path.
    ///
    /// Staged files and directories take precedence over the repository
    /// contents. If the path is marked as deleted in the staging area, an
    /// error is returned.
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the symlink
    ///
    /// # Errors
    ///
    /// * If the path does not exist, is marked as deleted, or is not a symlink.
    pub fn readlink(&self, path: &Path) -> RusticResult<String> {
        if let Some(staged) = self.staged_path(path)? {
            let target = fs::read_link(&staged).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read link target of staged path `{staged}`.",
                    err,
                )
                .attach_context("path", staged.display().to_string())
            })?;
            return Ok(target.to_string_lossy().into_owned());
        }
        let node = self.node_from_path(path)?;
        if !node.is_symlink() {
            return Err(
                RusticError::new(ErrorKind::Vfs, "Path `{path}` is not a symlink.")
                    .attach_context("path", path.display().to_string()),
            );
        }
        Ok(node.node_type.to_link().to_string_lossy().into_owned())
    }

    /// Resolves the local path of a staged file or directory.
    ///
    /// Returns `Ok(None)` if the path is not staged. Returns an error if the
    /// path is marked as deleted in the staging area.
    fn staged_path(&self, path: &Path) -> RusticResult<Option<PathBuf>> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        if relative.as_os_str().is_empty() {
            return Ok(None);
        }
        if self.staging_area.is_deleted(relative) {
            return Err(RusticError::new(
                ErrorKind::Vfs,
                "Path `{path}` is marked as deleted in the staging area.",
            )
            .attach_context("path", path.display().to_string()));
        }
        let staged = self.staging_area.staged_path(relative)?;
        match fs::symlink_metadata(&staged) {
            Ok(_) => Ok(Some(staged)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read metadata of staged path `{staged}`.",
                err,
            )
            .attach_context("path", staged.display().to_string())),
        }
    }

    /// Get a [`Node`] from the specified path.
    ///
    /// # Arguments
    ///
    /// * `repo` - The repository to get the [`Node`] from
    /// * `path` - The path to get the [`Tree`] at
    ///
    /// # Errors
    ///
    /// * If the component name doesn't exist
    ///
    /// # Returns
    ///
    /// The [`Node`] at the specified path
    ///
    /// [`Tree`]: crate::repofile::Tree
    pub fn node_from_path(&self, path: &Path) -> RusticResult<Node> {
        let meta = Metadata::default();
        match self.tree.get_path(path).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Vfs,
                "Failed to get tree at given path `{path}`",
                err,
            )
            .attach_context("path", path.display().to_string())
            .ask_report()
        })? {
            VfsPath::RusticPath(tree_id, path) => Ok(self.repo.node_from_path(*tree_id, &path)?),
            VfsPath::VirtualTree(_) => Ok(Node {
                name: String::new(),
                node_type: NodeType::Dir,
                meta,
                content: None,
                subtree: None,
            }),
            VfsPath::Link(target) => Ok(Node {
                name: String::new(),
                node_type: NodeType::from_link(Path::new(target)),
                meta,
                content: None,
                subtree: None,
            }),
        }
    }

    /// Get a list of [`Node`]s from the specified directory path.
    ///
    /// Staged entries take precedence over the repository contents and paths
    /// marked as deleted in the staging area are removed from the result.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to get the directory entries for
    ///
    /// # Errors
    ///
    /// * If the path does not exist
    /// * If the path is marked as deleted in the staging area
    ///
    /// # Returns
    ///
    /// The list of [`Node`]s at the specified path
    pub fn dir_entries_from_path(&self, path: &Path) -> RusticResult<Vec<Node>> {
        let relative = path.strip_prefix("/").unwrap_or(path);
        let staged_dir = if relative.as_os_str().is_empty() {
            Some(self.staging_area.files_directory())
        } else {
            self.staged_path(path)?
        };
        let staged_is_dir = match &staged_dir {
            Some(dir) => fs::symlink_metadata(dir)
                .map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read metadata of staged path `{dir}`.",
                        err,
                    )
                    .attach_context("path", dir.display().to_string())
                })?
                .is_dir(),
            None => false,
        };

        let mut entries: BTreeMap<OsString, Node> = BTreeMap::new();
        let base = (|| -> RusticResult<()> {
            let path = self.tree.get_path(path).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::Vfs,
                    "Failed to get tree at given path `{path}`",
                    err,
                )
                .attach_context("path", path.display().to_string())
                .ask_report()
            })?;
            match path {
                VfsPath::RusticPath(tree_id, path) => {
                    let node = self.repo.node_from_path(*tree_id, &path)?;
                    if node.is_dir() {
                        let tree = self.repo.get_tree(&node.subtree.unwrap())?;
                        for node in tree.nodes {
                            entries.insert(node.name().to_os_string(), node);
                        }
                    }
                    Ok(())
                }
                VfsPath::VirtualTree(virtual_tree) => {
                    for (name, tree) in virtual_tree {
                        let node_type = match tree {
                            VfsTree::Link(target) => NodeType::from_link(Path::new(target)),
                            _ => NodeType::Dir,
                        };
                        entries.insert(
                            name.clone(),
                            Node::new_node(name, node_type, Metadata::default()),
                        );
                    }
                    Ok(())
                }
                VfsPath::Link(str) => Err(RusticError::new(
                    ErrorKind::Vfs,
                    "No directory entries for symlink `{symlink}` found. Is the path valid unicode?",
                )
                .attach_context("symlink", str.to_string_lossy().to_string())),
            }
        })();

        if let Err(err) = base
            && staged_dir.is_none()
        {
            return Err(err);
        }

        let deleted_dir = self.staging_area.deleted_directory().join(relative);
        if let Ok(read_dir) = fs::read_dir(&deleted_dir) {
            for entry in read_dir.flatten() {
                if entry.path().is_file() {
                    entries.remove(&entry.file_name());
                }
            }
        }

        if staged_is_dir
            && let Some(staged_dir) = staged_dir
        {
            let read_dir = fs::read_dir(&staged_dir).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read staged directory `{staged_dir}`.",
                    err,
                )
                .attach_context("path", staged_dir.display().to_string())
            })?;
            for entry in read_dir {
                let entry = entry.map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read entry of staged directory `{staged_dir}`.",
                        err,
                    )
                    .attach_context("path", staged_dir.display().to_string())
                })?;
                let name = entry.file_name();
                let child = entry.path();
                let metadata = fs::symlink_metadata(&child).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read metadata of staged path `{child}`.",
                        err,
                    )
                    .attach_context("path", child.display().to_string())
                })?;
                let (meta, node_type) = staged_metadata(&child, &metadata)?;
                entries.insert(name.clone(), Node::new_node(&name, node_type, meta));
            }
        }

        Ok(entries.into_values().collect())
    }
}

/// Maps local file system metadata of a staged path to [`Metadata`] and [`NodeType`].
fn staged_metadata(path: &Path, metadata: &fs::Metadata) -> RusticResult<(Metadata, NodeType)> {
    let node_type = if metadata.is_dir() {
        NodeType::Dir
    } else if metadata.is_symlink() {
        let target = fs::read_link(path).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read link target of staged path `{path}`.",
                err,
            )
            .attach_context("path", path.display().to_string())
        })?;
        NodeType::from_link(&target)
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::{FileTypeExt, MetadataExt};
            let file_type = metadata.file_type();
            if file_type.is_fifo() {
                NodeType::Fifo
            } else if file_type.is_socket() {
                NodeType::Socket
            } else if file_type.is_char_device() {
                NodeType::Chardev {
                    device: metadata.rdev(),
                }
            } else if file_type.is_block_device() {
                NodeType::Dev {
                    device: metadata.rdev(),
                }
            } else {
                NodeType::File
            }
        }
        #[cfg(not(unix))]
        {
            NodeType::File
        }
    };

    #[cfg(unix)]
    let (mode, uid, gid, inode, device_id, links, ctime) = {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        (
            Some(metadata.permissions().mode() & 0o7777),
            Some(metadata.uid()),
            Some(metadata.gid()),
            metadata.ino(),
            metadata.dev(),
            metadata.nlink(),
            Timestamp::new(metadata.ctime(), metadata.ctime_nsec() as i32).ok(),
        )
    };
    #[cfg(not(unix))]
    let (mode, uid, gid, inode, device_id, links, ctime) = (
        Some(if metadata.is_dir() { 0o755 } else { 0o644 }),
        None,
        None,
        0,
        0,
        1,
        None,
    );

    let meta = Metadata {
        mode,
        mtime: metadata
            .modified()
            .ok()
            .and_then(|time| Timestamp::try_from(time).ok()),
        atime: metadata
            .accessed()
            .ok()
            .and_then(|time| Timestamp::try_from(time).ok()),
        ctime,
        uid,
        gid,
        user: None,
        group: None,
        inode,
        device_id,
        size: if metadata.is_dir() { 0 } else { metadata.len() },
        links,
        extended_attributes: Vec::new(),
    };
    Ok((meta, node_type))
}

/// Lists the extended attribute names of a staged path.
#[cfg(not(any(windows, target_os = "openbsd")))]
fn staged_xattr_names(path: &Path) -> RusticResult<Vec<String>> {
    let names = xattr::list(path).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to list extended attributes of staged path `{path}`.",
            err,
        )
        .attach_context("path", path.display().to_string())
    })?;
    Ok(names
        .map(|name| name.to_string_lossy().into_owned())
        .collect())
}

#[cfg(any(windows, target_os = "openbsd"))]
fn staged_xattr_names(_path: &Path) -> RusticResult<Vec<String>> {
    Ok(Vec::new())
}

/// Reads the value of an extended attribute of a staged path.
#[cfg(not(any(windows, target_os = "openbsd")))]
fn staged_xattr_value(path: &Path, name: &OsStr) -> RusticResult<Option<Vec<u8>>> {
    xattr::get(path, name).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to read extended attribute `{name:?}` of staged path `{path}`.",
            err,
        )
        .attach_context("path", path.display().to_string())
    })
}

#[cfg(any(windows, target_os = "openbsd"))]
fn staged_xattr_value(_path: &Path, _name: &OsStr) -> RusticResult<Option<Vec<u8>>> {
    Ok(None)
}
