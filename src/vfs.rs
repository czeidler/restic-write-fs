use std::fs;

use std::sync::{Arc, Mutex, RwLock};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    path::{Component, Path, PathBuf},
};

use bytes::Bytes;
use rustic_core::jiff::{Timestamp, Unit, Zoned};
use rustic_core::repofile::{Metadata, Node, NodeType, SnapshotFile, SnapshotSummary};
use rustic_core::{
    ErrorKind, IndexedFullStatus, Open, Repository, RusticError, RusticResult, TreeId,
};
use serde::{Deserialize, Serialize};
use strum::EnumString;

use crate::cache::Cache;
use crate::vfs_file::{CachedOpenFile, VFSFile};
use crate::weak_arc_map::WeakArcMap;
use crate::{SparseStage, merge_branches};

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

/// An entry of the virtual `/control/cache` tree.
enum CacheEntry {
    /// A configured directory.
    Dir,
    /// The virtual sticky marker file of a directory.
    StickyFile,
}

/// Returns the virtual [`Node`] for a sticky marker file.
fn virtual_file_node(name: &OsStr) -> Node {
    let meta = Metadata {
        mode: Some(0o644),
        size: 0,
        ..Metadata::default()
    };
    Node::new_node(name, NodeType::File, meta)
}

/// Result of resolving an absolute FUSE path against the virtual tree.
enum Resolved {
    /// The path is within `/current`, carrying the path relative to the writable snapshot.
    Current(PathBuf),
    /// The path is a repository tree under `/snapshots`.
    Rustic(TreeId, PathBuf),
    /// The path is a virtual directory.
    Virtual,
    /// The path is within `/control`, carrying the path relative to `/control`.
    Control(PathBuf),
    /// The path is within `/control/cache`, carrying the path relative to it.
    Cache(PathBuf),
    /// The path is a virtual symlink.
    Link(OsString),
}

impl Vfs {
    /// Resolves an absolute FUSE path against the virtual tree.
    fn resolve(&self, path: &Path) -> RusticResult<Resolved> {
        let normalized = normalize_path(path);
        if let Ok(relative) = normalized.strip_prefix("current") {
            return Ok(Resolved::Current(relative.to_path_buf()));
        }
        if let Ok(relative) = normalized.strip_prefix("control") {
            if let Ok(cache_relative) = relative.strip_prefix("cache") {
                return Ok(Resolved::Cache(cache_relative.to_path_buf()));
            }
            return Ok(Resolved::Control(relative.to_path_buf()));
        }
        let tree = self.tree.read().unwrap();
        match tree.get_path(&normalized) {
            Ok(VfsPath::RusticPath(tree_id, path)) => {
                Ok(Resolved::Rustic(*tree_id, path.to_path_buf()))
            }
            Ok(VfsPath::VirtualTree(_)) => Ok(Resolved::Virtual),
            Ok(VfsPath::Link(target)) => Ok(Resolved::Link(target.clone())),
            Err(err) => Err(RusticError::with_source(
                ErrorKind::Vfs,
                "Failed to get tree at given path `{path}`",
                err,
            )
            .attach_context("path", path.display().to_string())
            .ask_report()),
        }
    }

    /// Returns whether `path` is within the writable `/current` tree.
    fn current_relative(&self, path: &Path) -> Option<PathBuf> {
        let normalized = normalize_path(path);
        normalized
            .strip_prefix("current")
            .ok()
            .map(Path::to_path_buf)
    }

    /// Returns the path relative to `/current`, or an error if `path` is read-only.
    fn writable_relative(&self, path: &Path) -> RusticResult<PathBuf> {
        self.current_relative(path).ok_or_else(|| {
            RusticError::new(
                ErrorKind::Unsupported,
                "Path `{path}` is read-only; only `/current` can be modified.",
            )
            .attach_context("path", path.display().to_string())
        })
    }
}

/// Normalizes an absolute path, stripping leading slashes.
fn normalize_path(path: &Path) -> PathBuf {
    path.components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect()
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

/// POSIX `W_OK` access mode bit.
const ACCESS_W_OK: u32 = 2;

/// Filesystem statistics returned by [`Vfs::statfs`].
#[derive(Debug, Clone, Copy, Default)]
pub struct VfsStatfs {
    /// Total data blocks in the filesystem.
    pub blocks: u64,
    /// Free blocks in the filesystem.
    pub bfree: u64,
    /// Free blocks available to unprivileged users.
    pub bavail: u64,
    /// Total file nodes in the filesystem.
    pub files: u64,
    /// Free file nodes in the filesystem.
    pub ffree: u64,
    /// Optimal transfer block size.
    pub bsize: u32,
    /// Maximum length of filenames.
    pub namelen: u32,
    /// Fragment size.
    pub frsize: u32,
}

/// Reads filesystem statistics for the filesystem containing `path`.
#[cfg(unix)]
fn statfs_of(path: &Path) -> RusticResult<VfsStatfs> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let c_path = CString::new(path.as_os_str().as_bytes()).map_err(|err| {
        RusticError::with_source(
            ErrorKind::InvalidInput,
            "Path `{path}` contains a null byte.",
            err,
        )
        .attach_context("path", path.display().to_string())
    })?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: `c_path` is a valid null-terminated string and `stats` is a
    // valid pointer to uninitialized memory of the correct type.
    let result = unsafe { libc::statvfs(c_path.as_ptr(), stats.as_mut_ptr()) };
    if result != 0 {
        return Err(RusticError::with_source(
            ErrorKind::InputOutput,
            "Failed to read filesystem statistics of `{path}`.",
            std::io::Error::last_os_error(),
        )
        .attach_context("path", path.display().to_string()));
    }
    // SAFETY: `statvfs` succeeded and initialized `stats`.
    let stats = unsafe { stats.assume_init() };
    Ok(VfsStatfs {
        blocks: stats.f_blocks,
        bfree: stats.f_bfree,
        bavail: stats.f_bavail,
        files: stats.f_files,
        ffree: stats.f_ffree,
        bsize: u32::try_from(stats.f_bsize).unwrap_or(u32::MAX),
        namelen: u32::try_from(stats.f_namemax).unwrap_or(u32::MAX),
        frsize: u32::try_from(stats.f_frsize).unwrap_or(u32::MAX),
    })
}

#[cfg(not(unix))]
fn statfs_of(_path: &Path) -> RusticResult<VfsStatfs> {
    Ok(VfsStatfs {
        bsize: 4096,
        namelen: 255,
        frsize: 4096,
        ..VfsStatfs::default()
    })
}

#[derive(Debug)]
/// A virtual file system which offers repository contents
pub struct Vfs {
    /// The root virtual tree containing `/current` and `/snapshots`
    tree: RwLock<VfsTree>,

    repo: RwLock<Option<IndexedRepo>>,
    snapshot: RwLock<SnapshotFile>,
    device_id: String,
    cache: Cache,
    /// Staging area for modified files. Not yet used by the read-only paths.
    staging_area: SparseStage,
    open_files: RwLock<BTreeMap<u64, VFSFile>>,
    /// For all open files stores a Arc<RwLock<PathBuf>> path object which is shared between all open files.
    /// This is needed for renaming a file (path is needed when freezing a file to keep track where the file should be
    /// stored)
    paths: RwLock<WeakArcMap<RwLock<PathBuf>>>,

    /// Serialize operations like snapshot and sync
    ops_lock: Mutex<()>,

    /// Timestamps of virtual `/control` files which have been touched.
    control_times: RwLock<BTreeMap<PathBuf, Timestamp>>,
    /// Set when `touch("/control/sync")` is in progress.
    ///
    /// The kernel sends a `getattr` right after `utimens`; reporting the
    /// current time while the sync is still running lets `touch` return
    /// immediately instead of blocking on the upload.
    sync_touch_in_progress: std::sync::atomic::AtomicBool,
}

/// Metadata persisted in `{staging_directory}/manifest.json`.
#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    /// Human readable identifier of the staging area.
    id: String,
}

/// Read guard which dereferences to the repository handle.
struct RepoGuard<'a>(std::sync::RwLockReadGuard<'a, Option<IndexedRepo>>);

impl std::ops::Deref for RepoGuard<'_> {
    type Target = IndexedRepo;

    fn deref(&self) -> &Self::Target {
        self.0
            .as_ref()
            .expect("repository handle is always available")
    }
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
    /// # Errors
    ///
    /// * If the node is not a directory
    /// * If the cache or staging area could not be created
    /// * If the repository contains no snapshot
    #[must_use]
    pub fn from_dir_node(
        repo: IndexedRepo,
        node: &Node,
        base_dir: impl Into<std::path::PathBuf>,
    ) -> RusticResult<Self> {
        if !node.is_dir() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Node must be a directory.",
            ));
        }

        let base_dir = base_dir.into();
        let cache = Cache::new(base_dir.join("cache"))?;
        let device_id = Self::load_or_create_id(&base_dir)?;
        let staging_area = SparseStage::new(base_dir.join("staging"), &device_id)?;
        let open_files = RwLock::new(BTreeMap::new());

        let snapshot = Self::base_snapshot(&repo, &device_id)?;
        let tree = Self::build_tree(&repo, &snapshot)?;

        // Remove blobs which are no longer part of the current snapshot, then
        // evict the least recently used blobs if the cache is too large.
        let snapshot_tree = repo.get_tree(&snapshot.tree)?;
        cache.clean_orphaned(&repo, &snapshot_tree)?;
        let sticky = cache.sticky_blobs(&repo, &snapshot_tree)?;
        cache.cleanup(&sticky)?;

        Ok(Self {
            tree: RwLock::new(tree),
            repo: RwLock::new(Some(repo)),
            snapshot: RwLock::new(snapshot),
            device_id,
            cache,
            staging_area,
            open_files,
            paths: RwLock::new(WeakArcMap::new()),
            ops_lock: Mutex::new(()),
            control_times: RwLock::new(BTreeMap::new()),
            sync_touch_in_progress: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Builds the virtual root tree with `/current` and `/snapshots`.
    fn build_tree(repo: &IndexedRepo, snapshot: &SnapshotFile) -> RusticResult<VfsTree> {
        let mut tree = VfsTree::new();
        tree.add_tree(Path::new("current"), VfsTree::RusticTree(snapshot.tree))
            .map_err(|err| {
                RusticError::with_source(ErrorKind::Vfs, "Failed to add `/current` tree.", err)
                    .ask_report()
            })?;

        let mut snapshots = repo.get_all_snapshots()?;
        if !snapshots.iter().any(|s| s.id == snapshot.id) {
            snapshots.push(snapshot.clone());
        }
        let snapshots_tree = Self::snapshots_tree(&snapshots)?;
        tree.add_tree(Path::new("snapshots"), snapshots_tree)
            .map_err(|err| {
                RusticError::with_source(ErrorKind::Vfs, "Failed to add `/snapshots` tree.", err)
                    .ask_report()
            })?;
        tree.add_tree(Path::new("control"), VfsTree::VirtualTree(BTreeMap::new()))
            .map_err(|err| {
                RusticError::with_source(ErrorKind::Vfs, "Failed to add `/control` tree.", err)
                    .ask_report()
            })?;
        Ok(tree)
    }

    /// Builds the `/snapshots` subtree containing all given snapshots.
    fn snapshots_tree(snapshots: &[SnapshotFile]) -> RusticResult<VfsTree> {
        let mut tree = VfsTree::new();
        let mut names = BTreeSet::new();
        let mut sorted = snapshots.to_vec();
        sorted.sort_by(|a, b| a.time.cmp(&b.time));
        for snapshot in sorted {
            let mut name = snapshot_folder_name(&snapshot.time);
            if !names.insert(name.clone()) {
                name = format!("{name}-{}", snapshot.id);
                if !names.insert(name.clone()) {
                    return Err(RusticError::new(
                        ErrorKind::InvalidInput,
                        "Snapshot paths are not unique: `{name}` is used by multiple snapshots.",
                    )
                    .attach_context("name", name));
                }
            }
            tree.add_tree(Path::new(&name), VfsTree::RusticTree(snapshot.tree))
                .map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::Vfs,
                        "Failed to add snapshot `{name}` to `/snapshots`.",
                        err,
                    )
                    .attach_context("name", name)
                    .ask_report()
                })?;
        }
        Ok(tree)
    }

    /// Returns a read guard to the repository handle.
    fn repo(&self) -> RepoGuard<'_> {
        RepoGuard(self.repo.read().unwrap())
    }

    /// Reloads the repository index from the backend.
    ///
    /// Writing trees or data blobs only updates the index files in the
    /// backend; the in-memory index of this repository handle stays stale
    /// until it is reloaded.
    fn refresh_repo(&self) -> RusticResult<()> {
        let mut guard = self.repo.write().unwrap();
        let repo = guard.take().ok_or_else(|| {
            RusticError::new(ErrorKind::Internal, "Repository handle is not available.")
        })?;
        *guard = Some(repo.to_indexed()?);
        Ok(())
    }

    /// Updates the `/current` and `/snapshots` subtrees after the snapshot changed.
    fn refresh_snapshots(&self, current: &SnapshotFile) -> RusticResult<()> {
        let mut snapshots = self.repo().get_all_snapshots()?;
        if !snapshots.iter().any(|s| s.id == current.id) {
            snapshots.push(current.clone());
        }
        let snapshots_tree = Self::snapshots_tree(&snapshots)?;
        let mut tree = self.tree.write().unwrap();
        tree.add_tree(Path::new("current"), VfsTree::RusticTree(current.tree))
            .map_err(|err| {
                RusticError::with_source(ErrorKind::Vfs, "Failed to update `/current` tree.", err)
                    .ask_report()
            })?;
        tree.add_tree(Path::new("snapshots"), snapshots_tree)
            .map_err(|err| {
                RusticError::with_source(ErrorKind::Vfs, "Failed to update `/snapshots` tree.", err)
                    .ask_report()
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
        let _ops_guard = self.ops_lock.lock().unwrap();
        self.snapshot_internal()
    }

    fn snapshot_internal(&self) -> RusticResult<rustic_core::repofile::SnapshotFile> {
        let frozen_directory = self.staging_area.staging_directory().join("frozen");

        // Restore frozen files which are no longer owned by any open handle
        // (for example left over from an aborted snapshot).
        let owned_frozen: BTreeSet<PathBuf> = self
            .open_files
            .read()
            .unwrap()
            .values()
            .filter(|file| file.is_frozen())
            .map(|file| file.path())
            .collect();
        self.staging_area.reclaim_orphaned_frozen(&owned_frozen)?;

        // Freeze open staged files and remember which paths were frozen.
        {
            let open_files = self.open_files.read().unwrap();
            for file in open_files.values() {
                file.freeze(&self.staging_area, &frozen_directory)?;
            }
        }

        // Also freeze staged files which are not open by any handle, so they
        // can be edited while the upload is running.
        let closed_files = self.freeze_closed_files(&frozen_directory)?;

        // Freeze the deletion markers, so deletions arriving during the upload
        // are applied by the next snapshot instead of this one.
        self.staging_area.freeze_deleted()?;

        let existing_snapshot = self.snapshot.read().unwrap().clone();
        let snapshot = self.staging_area.commit(
            &self.repo(),
            &self.staging_area.files_directory(),
            &frozen_directory,
            &self.cache,
            &existing_snapshot,
            true,
        )?;
        self.refresh_repo()?;

        if let Some(snapshot) = snapshot.clone() {
            let mut self_snapshot = self.snapshot.write().unwrap();
            self.refresh_snapshots(&snapshot)?;
            *self_snapshot = snapshot;
        }
        let snapshot = snapshot.unwrap_or(existing_snapshot);

        // Unfreeze the handles. Files without concurrent writes fall back to the
        // freshly committed content, served from the cache.
        let open_files = self.open_files.read().unwrap();
        for file in open_files.values() {
            if !file.is_frozen() {
                continue;
            }
            if !frozen_directory.join(file.path()).exists() {
                continue;
            }
            let node = self
                .repo()
                .node_from_snapshot_and_path(&snapshot, &file.path().to_string_lossy())
                .ok();
            file.unfreeze(
                &self.repo(),
                &self.cache,
                &self.staging_area,
                &frozen_directory,
                node.as_ref(),
            )?;
        }
        drop(open_files);

        // Unfreeze the closed files, which removes their frozen copies.
        let mut open_files = self.open_files.write().unwrap();
        for fh in closed_files {
            if let Some(file) = open_files.get(&fh) {
                let node = self
                    .repo()
                    .node_from_snapshot_and_path(&snapshot, &file.path().to_string_lossy())
                    .ok();
                file.unfreeze(
                    &self.repo(),
                    &self.cache,
                    &self.staging_area,
                    &frozen_directory,
                    node.as_ref(),
                )?;
            }
            _ = open_files.remove(&fh);
        }
        drop(open_files);
        self.staging_area.cleanup_frozen()?;
        Ok(snapshot)
    }

    /// Moves all staged files which are not open by any handle into
    /// `frozen_directory` and registers them as closed frozen files.
    ///
    /// Returns the handles of the registered files.
    fn freeze_closed_files(&self, frozen_directory: &Path) -> RusticResult<Vec<u64>> {
        let open_paths: BTreeSet<PathBuf> = self
            .open_files
            .read()
            .unwrap()
            .values()
            .map(|file| file.path().to_path_buf())
            .collect();
        let mut handles = Vec::new();
        for path in self.staging_area.staged_files()? {
            if open_paths.contains(&path) {
                continue;
            }
            let live = self.staging_area.staged_path(&path)?;
            let frozen = frozen_directory.join(&path);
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
            fs::rename(&live, &frozen).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to move staged file `{live}` to `{frozen}`.",
                    err,
                )
                .attach_context("live", live.display().to_string())
                .attach_context("frozen", frozen.display().to_string())
            })?;
            handles.push(self.insert_open_file(VFSFile::frozen_closed(path)));
        }
        Ok(handles)
    }

    pub fn sync(&self, snapshot: bool) -> RusticResult<rustic_core::repofile::SnapshotFile> {
        let _ops_guard = self.ops_lock.lock().unwrap();

        if snapshot {
            self.snapshot_internal()?;
        }
        let (tree, parents) = if self
            .repo()
            .get_matching_snapshots(|s| s.tags.contains(&format!("device:{}", self.device_id)))?
            .is_empty()
        {
            // The staging area is based on an untagged snapshot; adopt its tree
            // as the main branch.
            let tree = self.snapshot.read().unwrap().tree;
            (tree, vec![])
        } else {
            merge_branches(&self.repo(), &self.device_id)?
        };
        self.refresh_repo()?;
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

        self.repo().save_snapshots(vec![snapshot.clone()])?;
        let insert_snapshot = self
            .repo()
            .get_matching_snapshots(|s| s.time == snapshot.time)?
            .first()
            .ok_or(RusticError::new(
                ErrorKind::Internal,
                "Inserted snapshot not found",
            ))?
            .clone();

        *existing_snapshot = insert_snapshot.clone();
        drop(existing_snapshot);
        self.refresh_snapshots(&insert_snapshot)?;
        Ok(insert_snapshot)
    }

    /// Handles a timestamp update ("touch") of `path`.
    ///
    /// Touching `/control/sync` triggers a sync which also creates a snapshot.
    /// Touching any other existing path is a no-op.
    ///
    /// # Arguments
    ///
    /// * `path` - The path which was touched
    ///
    /// # Errors
    ///
    /// * If the path does not exist.
    /// * If the sync failed.
    pub fn touch(&self, path: &Path) -> RusticResult<()> {
        match self.resolve(path)? {
            Resolved::Control(relative) if relative == Path::new("sync") => {
                // Report the current time while the sync runs, so `touch`
                // does not block on the upload.
                self.sync_touch_in_progress
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                let result = self.sync(true);
                let now = Timestamp::now();
                self.control_times
                    .write()
                    .unwrap()
                    .insert(PathBuf::from("sync"), now);
                self.sync_touch_in_progress
                    .store(false, std::sync::atomic::Ordering::SeqCst);
                result.map(|_| ())
            }
            Resolved::Control(relative) if relative.as_os_str().is_empty() => Ok(()),
            Resolved::Cache(relative) if self.find_cache_entry(&relative).is_some() => Ok(()),
            Resolved::Cache(_) => Err(RusticError::new(
                ErrorKind::Vfs,
                "Path `{path}` does not exist in `/control/cache`.",
            )
            .attach_context("path", path.display().to_string())),
            Resolved::Control(_) => Err(RusticError::new(
                ErrorKind::Vfs,
                "Path `{path}` does not exist in `/control`.",
            )
            .attach_context("path", path.display().to_string())),
            _ => {
                self.getattr(path)?;
                Ok(())
            }
        }
    }

    pub fn open(&self, path: &Path) -> RusticResult<Option<u64>> {
        let normalized = normalize_path(path);
        let current = self.current_relative(path);
        let file = if let Some(relative) = current {
            if self.staging_area.is_deleted(&relative) {
                return Ok(None);
            }
            if let Some(staged) = self.staged_path(path)? {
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
                let handle = self.staging_area.open_file(&relative)?;
                VFSFile::from_staged_file(relative.clone(), handle)
                    .with_path(self.shared_path(&relative))
            } else {
                let node = self.node_from_path(path)?;
                if !node.is_file() {
                    return Ok(None);
                }
                VFSFile::new(&self.repo(), relative.clone(), &node)?
                    .with_path(self.shared_path(&relative))
            }
        } else {
            let node = self.node_from_path(path)?;
            if !node.is_file() {
                return Ok(None);
            }
            VFSFile::new(&self.repo(), &normalized, &node)?.with_writable(false)
        };
        Ok(Some(self.insert_open_file(file)))
    }

    /// Create a new empty file at `path` and open it for writing.
    ///
    /// The file is staged in the staging area and takes effect on the next
    /// snapshot.
    pub fn create(&self, path: &Path) -> RusticResult<u64> {
        let relative = self.writable_relative(path)?;
        if relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot create a file at the root directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if let Ok((_, node_type)) = self.getattr(path) {
            if !matches!(node_type, NodeType::File) {
                return Err(RusticError::new(
                    ErrorKind::InvalidInput,
                    "Path `{path}` already exists and is not a file.",
                )
                .attach_context("path", path.display().to_string()));
            }
        }
        let handle = self.staging_area.create_file(&relative)?;
        Ok(self.insert_open_file(
            VFSFile::from_staged_file(relative.clone(), handle)
                .with_path(self.shared_path(&relative)),
        ))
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
    /// * If the path is not within `/current`, does not exist, or is already
    ///   marked as deleted.
    /// * If the deletion marker could not be written.
    pub fn unlink(&self, path: &Path) -> RusticResult<()> {
        if let Resolved::Cache(relative) = self.resolve(path)? {
            let parent = relative.parent().unwrap_or_else(|| Path::new(""));
            if matches!(
                self.find_cache_entry(&relative),
                Some(CacheEntry::StickyFile)
            ) && self.cache.is_sticky_dir(parent)
            {
                let marker = self.cache.config_directory().join(&relative);
                return match fs::remove_file(&marker) {
                    Ok(()) => Ok(()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(err) => Err(RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to remove sticky marker `{marker}`.",
                        err,
                    )
                    .attach_context("path", marker.display().to_string())),
                };
            }
            return Err(
                RusticError::new(ErrorKind::Unsupported, "Cannot remove `{path}`.")
                    .attach_context("path", path.display().to_string()),
            );
        }
        let relative = self.writable_relative(path)?;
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
    /// * If the path is not within `/current`, is invalid, or already exists.
    /// * If the directory could not be created in the staging area.
    pub fn mkdir(&self, path: &Path) -> RusticResult<()> {
        if let Resolved::Cache(relative) = self.resolve(path)? {
            if relative.as_os_str().is_empty() {
                return Err(RusticError::new(
                    ErrorKind::InvalidInput,
                    "Cannot create the cache config root directory.",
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
            let dir = self.cache.config_directory().join(&relative);
            return fs::create_dir_all(&dir).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to create cache config directory `{dir}`.",
                    err,
                )
                .attach_context("path", dir.display().to_string())
            });
        }
        let relative = self.writable_relative(path)?;
        if relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot create the root directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if self.getattr(path).is_ok() {
            return Err(
                RusticError::new(ErrorKind::InvalidInput, "Path `{path}` already exists.")
                    .attach_context("path", path.display().to_string()),
            );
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
    /// * If the path is not within `/current`, does not exist, is not a
    ///   directory, or is already marked as deleted.
    /// * If the deletion marker could not be written.
    pub fn rmdir(&self, path: &Path) -> RusticResult<()> {
        if let Resolved::Cache(relative) = self.resolve(path)? {
            if relative.as_os_str().is_empty() {
                return Err(RusticError::new(
                    ErrorKind::InvalidInput,
                    "Cannot remove the cache config root directory.",
                )
                .attach_context("path", path.display().to_string()));
            }
            if !matches!(self.find_cache_entry(&relative), Some(CacheEntry::Dir)) {
                return Err(RusticError::new(
                    ErrorKind::InvalidInput,
                    "Path `{path}` is not a cache config directory.",
                )
                .attach_context("path", path.display().to_string()));
            }
            let dir = self.cache.config_directory().join(&relative);
            return fs::remove_dir(&dir).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InvalidInput,
                    "Failed to remove cache config directory `{dir}`.",
                    err,
                )
                .attach_context("path", dir.display().to_string())
            });
        }
        let relative = self.writable_relative(path)?;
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
    /// * If the path is not within `/current`, is invalid, or already exists.
    /// * If the symlink could not be created in the staging area.
    pub fn symlink(&self, path: &Path, target: &Path) -> RusticResult<()> {
        let relative = self.writable_relative(path)?;
        if relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot create a symlink at the root directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if self.getattr(path).is_ok() {
            return Err(
                RusticError::new(ErrorKind::InvalidInput, "Path `{path}` already exists.")
                    .attach_context("path", path.display().to_string()),
            );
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
    /// * If either path is not within `/current` or invalid, or `new_path`
    ///   already exists.
    /// * If `path` is not a regular file.
    /// * If the hard link could not be created in the staging area.
    pub fn link(&self, path: &Path, new_path: &Path) -> RusticResult<()> {
        let relative = self.writable_relative(path)?;
        let new_relative = self.writable_relative(new_path)?;
        if relative.as_os_str().is_empty() || new_relative.as_os_str().is_empty() {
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
        self.paths.write().unwrap().cleanup();
    }

    /// Renames a file, symlink or directory within `/current`.
    ///
    /// The source is copied into the staging area at `new_path` and the old
    /// path is marked as deleted. Open handles of the renamed file keep working
    /// and follow the new path.
    ///
    /// # Arguments
    ///
    /// * `path` - The existing path to rename
    /// * `new_path` - The new path
    ///
    /// # Errors
    ///
    /// * If either path is not within `/current` or invalid.
    /// * If `path` does not exist or `new_path` is a non-empty directory.
    /// * If the source could not be copied into the staging area.
    pub fn rename(&self, path: &Path, new_path: &Path) -> RusticResult<()> {
        if let (Resolved::Cache(relative), Resolved::Cache(new_relative)) =
            (self.resolve(path)?, self.resolve(new_path)?)
        {
            return self.rename_cache_entry(&relative, &new_relative);
        }
        let relative = self.writable_relative(path)?;
        let new_relative = self.writable_relative(new_path)?;
        if relative.as_os_str().is_empty() || new_relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot rename the root directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if relative == new_relative {
            return Ok(());
        }
        if new_relative.starts_with(&relative) {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot move a directory into itself.",
            )
            .attach_context("path", new_path.display().to_string()));
        }
        let (_, node_type) = self.getattr(path)?;

        // Replace an existing destination.
        if let Ok((_, dest_type)) = self.getattr(new_path) {
            if matches!(dest_type, NodeType::Dir) {
                if !matches!(node_type, NodeType::Dir) {
                    return Err(RusticError::new(
                        ErrorKind::InvalidInput,
                        "Cannot overwrite directory `{new_path}` with a non-directory.",
                    )
                    .attach_context("path", new_path.display().to_string()));
                }
                if !self.dir_entries_from_path(new_path)?.is_empty() {
                    return Err(RusticError::new(
                        ErrorKind::InvalidInput,
                        "Cannot overwrite non-empty directory `{new_path}`.",
                    )
                    .attach_context("path", new_path.display().to_string()));
                }
            } else if matches!(node_type, NodeType::Dir) {
                return Err(RusticError::new(
                    ErrorKind::InvalidInput,
                    "Cannot overwrite non-directory `{new_path}` with a directory.",
                )
                .attach_context("path", new_path.display().to_string()));
            }
            if self.node_from_path(new_path).is_err() {
                self.staging_area.discard(&new_relative)?;
            } else {
                self.staging_area.remove(&new_relative)?;
            }
        }

        let staged = self.staged_path(path)?.is_some();
        if staged {
            // Move the staged entry in place, so open handles stay valid.
            self.staging_area.rename(&relative, &new_relative)?;
        } else {
            self.copy_to_staging(&relative, &new_relative)?;
        }
        if self.node_from_path(path).is_err() {
            self.staging_area.discard(&relative)?;
        } else {
            self.staging_area.remove(&relative)?;
        }

        self.update_open_paths(&relative, &new_relative)?;
        Ok(())
    }

    /// Copies a staged or repository entry to `new_relative` in the staging
    /// area.
    fn copy_to_staging(&self, relative: &Path, new_relative: &Path) -> RusticResult<()> {
        let source = self.staged_path(&Path::new("/current").join(relative))?;
        let Some(source) = source else {
            return self.stage_path_to(relative, new_relative);
        };
        let metadata = fs::symlink_metadata(&source).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read metadata of staged path `{source}`.",
                err,
            )
            .attach_context("path", source.display().to_string())
        })?;
        if metadata.is_dir() {
            self.staging_area.add_directory(new_relative)?;
            for entry in fs::read_dir(&source).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read staged directory `{source}`.",
                    err,
                )
                .attach_context("path", source.display().to_string())
            })? {
                let entry = entry.map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read entry of staged directory `{source}`.",
                        err,
                    )
                    .attach_context("path", source.display().to_string())
                })?;
                let name = entry.file_name();
                self.copy_to_staging(&relative.join(&name), &new_relative.join(&name))?;
            }
        } else if metadata.is_symlink() {
            let target = fs::read_link(&source).map_err(|err| {
                RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read link target of staged path `{source}`.",
                    err,
                )
                .attach_context("path", source.display().to_string())
            })?;
            self.staging_area.symlink(new_relative, &target)?;
        } else {
            self.staging_area.add(new_relative, &source)?;
        }
        for name in staged_xattr_names(&source)? {
            if let Some(value) = staged_xattr_value(&source, OsStr::new(&name))? {
                self.staging_area
                    .setxattr(new_relative, OsStr::new(&name), &value)?;
            }
        }
        Ok(())
    }

    /// Updates the paths of all open handles below `old_relative` to
    /// `new_relative`.
    fn update_open_paths(&self, old_relative: &Path, new_relative: &Path) -> RusticResult<()> {
        let old_key = old_relative.to_string_lossy().into_owned();
        let new_key = new_relative.to_string_lossy().into_owned();
        let moved = self.paths.write().unwrap().take_prefix(&old_key);
        for (key, shared) in moved {
            let suffix = key.strip_prefix(&old_key).unwrap_or_default().to_string();
            let new_path = PathBuf::from(format!("{new_key}{suffix}"));
            *shared.write().unwrap() = new_path.clone();
            self.paths
                .write()
                .unwrap()
                .insert(new_path.to_string_lossy().into_owned(), &shared);
        }
        Ok(())
    }

    /// Returns the shared path object for `relative`, creating it if needed.
    ///
    /// All open handles of the same file share one path object, so a rename
    /// updates the path of every open handle atomically.
    fn shared_path(&self, relative: &Path) -> Arc<RwLock<PathBuf>> {
        let key = relative.to_string_lossy().into_owned();
        self.paths
            .write()
            .unwrap()
            .get_or_insert_with(key, || Arc::new(RwLock::new(relative.to_path_buf())))
    }

    /// Registers an open file and returns its handle.
    fn insert_open_file(&self, file: VFSFile) -> u64 {
        let mut open_files = self.open_files.write().unwrap();
        let fh = open_files.last_key_value().map_or(0, |(fh, _)| *fh + 1);
        _ = open_files.insert(fh, file);
        fh
    }

    /// Whether the open file handle can be written to.
    #[must_use]
    pub fn is_writable(&self, fh: u64) -> bool {
        self.open_files
            .read()
            .unwrap()
            .get(&fh)
            .is_some_and(VFSFile::is_writable)
    }

    pub fn read(&self, fh: u64, offset: usize, size: usize) -> RusticResult<Option<Bytes>> {
        let frozen_directory = self.staging_area.staging_directory().join("frozen");
        if let Some(file) = self.open_files.read().unwrap().get(&fh) {
            let data =
                file.read_file_at(&self.repo(), &self.cache, &frozen_directory, offset, size)?;
            return Ok(Some(data));
        } else {
            return Ok(None);
        }
    }

    pub fn write(&self, fh: u64, offset: usize, data: Vec<u8>) -> RusticResult<Option<u32>> {
        let frozen_directory = self.staging_area.staging_directory().join("frozen");
        let open_files = self.open_files.read().unwrap();
        let Some(file) = open_files.get(&fh) else {
            return Ok(None);
        };
        let written = file.write_file_at(
            &self.repo(),
            &self.cache,
            &self.staging_area,
            &frozen_directory,
            offset,
            &data,
        )?;
        Ok(Some(u32::try_from(written).map_err(|err| {
            RusticError::with_source(ErrorKind::Internal, "Failed convert usize to u32`", err)
                .ask_report()
        })?))
    }

    /// Truncates or extends the file at `path` to `size` bytes.
    ///
    /// If `fh` refers to an open file handle, that handle is truncated.
    /// Otherwise the file is opened, truncated and closed again.
    ///
    /// # Arguments
    ///
    /// * `path` - The path of the file to truncate
    /// * `fh` - An optional open file handle for the file
    /// * `size` - The new size in bytes
    ///
    /// # Errors
    ///
    /// * If the path is not within `/current`, does not exist, or is not a file.
    /// * If the file could not be truncated.
    pub fn truncate(&self, path: &Path, fh: Option<u64>, size: u64) -> RusticResult<()> {
        let _relative = self.writable_relative(path)?;
        let frozen_directory = self.staging_area.staging_directory().join("frozen");
        if let Some(fh) = fh {
            let open_files = self.open_files.read().unwrap();
            if let Some(file) = open_files.get(&fh) {
                return file.truncate(
                    &self.repo(),
                    &self.cache,
                    &self.staging_area,
                    &frozen_directory,
                    size,
                );
            }
        }
        let fh = self.open(path)?.ok_or_else(|| {
            RusticError::new(ErrorKind::Vfs, "Path `{path}` is not a file.")
                .attach_context("path", path.display().to_string())
        })?;
        let result = {
            let open_files = self.open_files.read().unwrap();
            open_files
                .get(&fh)
                .expect("opened file handle is registered")
                .truncate(
                    &self.repo(),
                    &self.cache,
                    &self.staging_area,
                    &frozen_directory,
                    size,
                )
        };
        self.release(fh);
        result
    }

    /// Checks whether `path` can be accessed with the given mode.
    ///
    /// `mask` uses the POSIX `R_OK`, `W_OK`, `X_OK` and `F_OK` bits. Write
    /// access is only granted within `/current`.
    ///
    /// # Arguments
    ///
    /// * `path` - The path to check
    /// * `mask` - The access mode bits to check
    ///
    /// # Errors
    ///
    /// * If the path does not exist.
    /// * If write access is requested for a read-only path.
    pub fn access(&self, path: &Path, mask: u32) -> RusticResult<()> {
        self.getattr(path)?;
        let read_only = self.current_relative(path).is_none()
            && !matches!(self.resolve(path)?, Resolved::Cache(_));
        if mask & ACCESS_W_OK != 0 && read_only {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "Path `{path}` is read-only; only `/current` can be modified.",
            )
            .attach_context("path", path.display().to_string()));
        }
        Ok(())
    }

    /// Returns statistics of the filesystem backing the staging area.
    ///
    /// # Errors
    ///
    /// * If the filesystem statistics could not be read.
    pub fn statfs(&self) -> RusticResult<VfsStatfs> {
        statfs_of(self.staging_area.staging_directory())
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
        let relative = self.writable_relative(path)?;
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
        self.staging_area.setxattr(&relative, name, value)
    }

    /// Copies the repository contents of `path` into the staging area.
    fn stage_path(&self, path: &Path) -> RusticResult<()> {
        let relative = self.writable_relative(path)?;
        self.stage_path_to(&relative, &relative)
    }

    /// Copies the repository contents of `relative` into the staging area at
    /// `target`.
    fn stage_path_to(&self, relative: &Path, target: &Path) -> RusticResult<()> {
        let node = self.node_from_path(&Path::new("/current").join(relative))?;
        if node.is_dir() {
            self.staging_area.add_directory(target)?;
            let tree_id = node.subtree.ok_or_else(|| {
                RusticError::new(ErrorKind::Internal, "Directory node without subtree.")
            })?;
            let tree = self.repo().get_tree(&tree_id)?;
            for child in tree.nodes {
                let name = child.name().into_owned();
                self.stage_path_to(&relative.join(&name), &target.join(&name))?;
            }
        } else if node.is_symlink() {
            let link = node.node_type.to_link();
            self.staging_area.symlink(target, link)?;
        } else {
            let open_file = CachedOpenFile::from_node(&self.repo(), &node)?;
            VFSFile::stage_file(
                &self.repo(),
                &self.cache,
                &self.staging_area,
                target,
                &open_file,
            )?;
        }
        for attr in &node.meta.extended_attributes {
            self.staging_area.setxattr(
                target,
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
        let Some(relative) = self.current_relative(path) else {
            return Ok(None);
        };
        if relative.as_os_str().is_empty() {
            return Ok(None);
        }
        if self.staging_area.is_deleted(&relative) {
            return Err(RusticError::new(
                ErrorKind::Vfs,
                "Path `{path}` is marked as deleted in the staging area.",
            )
            .attach_context("path", path.display().to_string()));
        }
        let staged = self.staging_area.staged_path(&relative)?;
        match fs::symlink_metadata(&staged) {
            Ok(_) => return Ok(Some(staged)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(RusticError::with_source(
                    ErrorKind::InputOutput,
                    "Failed to read metadata of staged path `{staged}`.",
                    err,
                )
                .attach_context("path", staged.display().to_string()));
            }
        }
        // A staged file may currently be frozen for an upload.
        let frozen = self
            .staging_area
            .staging_directory()
            .join("frozen")
            .join(&relative);
        match fs::symlink_metadata(&frozen) {
            Ok(_) => Ok(Some(frozen)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to read metadata of frozen path `{frozen}`.",
                err,
            )
            .attach_context("path", frozen.display().to_string())),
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
        match self.resolve(path)? {
            Resolved::Current(relative) => {
                let tree_id = self.snapshot.read().unwrap().tree;
                Ok(self.repo().node_from_path(tree_id, &relative)?)
            }
            Resolved::Rustic(tree_id, path) => Ok(self.repo().node_from_path(tree_id, &path)?),
            Resolved::Virtual => Ok(Node {
                name: String::new(),
                node_type: NodeType::Dir,
                meta,
                content: None,
                subtree: None,
            }),
            Resolved::Control(relative) => {
                let times = self.control_times.read().unwrap();
                let now = relative == Path::new("sync")
                    && self
                        .sync_touch_in_progress
                        .load(std::sync::atomic::Ordering::SeqCst);
                control_node_with(&relative, times.get(&relative), now).ok_or_else(|| {
                    RusticError::new(
                        ErrorKind::Vfs,
                        "Path `{path}` does not exist in `/control`.",
                    )
                    .attach_context("path", path.display().to_string())
                })
            }
            Resolved::Cache(relative) => self.cache_node(&relative).ok_or_else(|| {
                RusticError::new(
                    ErrorKind::Vfs,
                    "Path `{path}` does not exist in `/control/cache`.",
                )
                .attach_context("path", path.display().to_string())
            }),
            Resolved::Link(target) => Ok(Node {
                name: String::new(),
                node_type: NodeType::from_link(Path::new(&target)),
                meta,
                content: None,
                subtree: None,
            }),
        }
    }

    /// Returns the virtual [`Node`] for a path relative to `/control/cache`.
    fn cache_node(&self, relative: &Path) -> Option<Node> {
        if relative.as_os_str().is_empty() {
            return Some(Node {
                name: String::new(),
                node_type: NodeType::Dir,
                meta: Metadata::default(),
                content: None,
                subtree: None,
            });
        }
        let entry = self.find_cache_entry(relative)?;
        let name = relative.file_name()?;
        Some(match entry {
            CacheEntry::Dir => Node::new_node(name, NodeType::Dir, Metadata::default()),
            CacheEntry::StickyFile => virtual_file_node(name),
        })
    }

    /// Whether `relative` is a directory known to the cache configuration.
    ///
    /// Directories of the current snapshot, staged directories and directories
    /// configured in `cache-config` are all known.
    fn cache_dir_exists(&self, relative: &Path) -> bool {
        if relative.as_os_str().is_empty() {
            return true;
        }
        if self.cache.config_directory().join(relative).is_dir() {
            return true;
        }
        let staged = self.staging_area.files_directory().join(relative);
        if fs::symlink_metadata(&staged).is_ok_and(|metadata| metadata.is_dir()) {
            return true;
        }
        let frozen = self.cache_frozen_path().join(relative);
        if fs::symlink_metadata(&frozen).is_ok_and(|metadata| metadata.is_dir()) {
            return true;
        }
        self.snapshot_child_dirs(relative).is_some()
    }

    /// Returns the frozen directory of the staging area.
    fn cache_frozen_path(&self) -> PathBuf {
        self.staging_area.staging_directory().join("frozen")
    }

    /// Returns the child directories of `relative` in the current snapshot, or
    /// `None` if `relative` is not a directory in the snapshot.
    fn snapshot_child_dirs(&self, relative: &Path) -> Option<Vec<OsString>> {
        let tree_id = self.snapshot.read().unwrap().tree;
        let node = self.repo().node_from_path(tree_id, relative).ok()?;
        if !node.is_dir() {
            return None;
        }
        let subtree = node.subtree?;
        let tree = self.repo().get_tree(&subtree).ok()?;
        Some(
            tree.nodes
                .into_iter()
                .filter(|node| node.is_dir())
                .map(|node| node.name().into_owned())
                .collect(),
        )
    }

    /// Returns the names of all child directories of `relative`, merging the
    /// current snapshot, the staging area and `cache-config`.
    fn cache_child_dirs(&self, relative: &Path) -> RusticResult<BTreeSet<OsString>> {
        let mut names = BTreeSet::new();
        if let Some(children) = self.snapshot_child_dirs(relative) {
            names.extend(children);
        }
        for dir in [
            self.staging_area.files_directory().join(relative),
            self.cache_frozen_path().join(relative),
            self.cache.config_directory().join(relative),
        ] {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read cache config directory `{dir}`.",
                        err,
                    )
                    .attach_context("path", dir.display().to_string()));
                }
            };
            for entry in entries {
                let entry = entry.map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to read entry of cache config directory `{dir}`.",
                        err,
                    )
                    .attach_context("path", dir.display().to_string())
                })?;
                if entry.path().is_dir() {
                    names.insert(entry.file_name());
                }
            }
        }
        Ok(names)
    }

    /// Adds the entries of the cache-configured directory `relative` to `entries`.
    fn cache_entries(
        &self,
        relative: &Path,
        entries: &mut BTreeMap<OsString, Node>,
    ) -> RusticResult<()> {
        for name in self.cache_child_dirs(relative)? {
            if self.staging_area.is_deleted(&relative.join(&name)) {
                continue;
            }
            entries.insert(
                name.clone(),
                Node::new_node(&name, NodeType::Dir, Metadata::default()),
            );
        }
        if self.cache_dir_exists(relative) {
            let name = if self.cache.is_sticky_dir(relative) {
                Cache::STICKY_TRUE
            } else {
                Cache::STICKY_FALSE
            };
            entries.insert(OsString::from(name), virtual_file_node(OsStr::new(name)));
        }
        Ok(())
    }

    /// Finds the cache configuration entry at `relative`.
    fn find_cache_entry(&self, relative: &Path) -> Option<CacheEntry> {
        if relative.as_os_str().is_empty() {
            return Some(CacheEntry::Dir);
        }
        if self.cache_dir_exists(relative) {
            return Some(CacheEntry::Dir);
        }
        let name = relative.file_name()?.to_str()?;
        if name != Cache::STICKY_TRUE && name != Cache::STICKY_FALSE {
            return None;
        }
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        if !self.cache_dir_exists(parent) {
            return None;
        }
        let sticky = self.cache.is_sticky_dir(parent);
        if (name == Cache::STICKY_TRUE) == sticky {
            Some(CacheEntry::StickyFile)
        } else {
            None
        }
    }

    /// Renames an entry within `/control/cache`.
    fn rename_cache_entry(&self, relative: &Path, new_relative: &Path) -> RusticResult<()> {
        let source = self.find_cache_entry(relative).ok_or_else(|| {
            RusticError::new(
                ErrorKind::Vfs,
                "Path `/control/cache/{relative}` does not exist.",
            )
            .attach_context("path", relative.display().to_string())
        })?;
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        let new_parent = new_relative.parent().unwrap_or_else(|| Path::new(""));
        match source {
            CacheEntry::StickyFile => {
                if parent != new_parent {
                    return Err(RusticError::new(
                        ErrorKind::InvalidInput,
                        "Cannot move the sticky marker to another directory.",
                    )
                    .attach_context("path", new_relative.display().to_string()));
                }
                let Some(name) = new_relative.file_name().and_then(OsStr::to_str) else {
                    return Err(RusticError::new(
                        ErrorKind::InvalidInput,
                        "Invalid sticky marker name.",
                    )
                    .attach_context("path", new_relative.display().to_string()));
                };
                let directory = self.cache.config_directory().join(parent);
                let marker = directory.join(name);
                match name {
                    Cache::STICKY_TRUE => {
                        fs::create_dir_all(&directory).map_err(|err| {
                            RusticError::with_source(
                                ErrorKind::InputOutput,
                                "Failed to create cache config directory `{directory}`.",
                                err,
                            )
                            .attach_context("path", directory.display().to_string())
                        })?;
                        fs::write(&marker, b"").map_err(|err| {
                            RusticError::with_source(
                                ErrorKind::InputOutput,
                                "Failed to create sticky marker `{marker}`.",
                                err,
                            )
                            .attach_context("path", marker.display().to_string())
                        })?;
                        Ok(())
                    }
                    Cache::STICKY_FALSE => {
                        // Remove the marker of the sticky directory, if any.
                        let old_marker = directory.join(Cache::STICKY_TRUE);
                        match fs::remove_file(&old_marker) {
                            Ok(()) => {}
                            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                            Err(err) => {
                                return Err(RusticError::with_source(
                                    ErrorKind::InputOutput,
                                    "Failed to remove sticky marker `{old_marker}`.",
                                    err,
                                )
                                .attach_context("path", old_marker.display().to_string()));
                            }
                        }
                        Ok(())
                    }
                    _ => Err(RusticError::new(
                        ErrorKind::InvalidInput,
                        "Can only rename `{}` to `{}` or `{}`.",
                    )
                    .attach_context("name", name)
                    .attach_context("path", new_relative.display().to_string())),
                }
            }
            CacheEntry::Dir => {
                let source = self.cache.config_directory().join(relative);
                if !source.is_dir() {
                    return Err(RusticError::new(
                        ErrorKind::InvalidInput,
                        "Directory `{relative}` is not configured in the cache config.",
                    )
                    .attach_context("path", relative.display().to_string()));
                }
                let destination = self.cache.config_directory().join(new_relative);
                if let Some(dir) = destination.parent() {
                    fs::create_dir_all(dir).map_err(|err| {
                        RusticError::with_source(
                            ErrorKind::InputOutput,
                            "Failed to create cache config directory `{dir}`.",
                            err,
                        )
                        .attach_context("path", dir.display().to_string())
                    })?;
                }
                fs::rename(&source, &destination).map_err(|err| {
                    RusticError::with_source(
                        ErrorKind::InputOutput,
                        "Failed to move cache config directory `{source}`.",
                        err,
                    )
                    .attach_context("source", source.display().to_string())
                    .attach_context("destination", destination.display().to_string())
                })
            }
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
        let relative = self.current_relative(path);
        let staged_dir = if let Some(relative) = &relative {
            if relative.as_os_str().is_empty() {
                Some(self.staging_area.files_directory())
            } else {
                self.staged_path(path)?
            }
        } else {
            None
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
            let resolved = self.resolve(path)?;
            match resolved {
                Resolved::Current(relative) => {
                    let tree_id = self.snapshot.read().unwrap().tree;
                    let node = self.repo().node_from_path(tree_id, &relative)?;
                    if node.is_dir() {
                        let tree = self.repo().get_tree(&node.subtree.unwrap())?;
                        for node in tree.nodes {
                            entries.insert(node.name().to_os_string(), node);
                        }
                    }
                    Ok(())
                }
                Resolved::Rustic(tree_id, path) => {
                    let node = self.repo().node_from_path(tree_id, &path)?;
                    if node.is_dir() {
                        let tree = self.repo().get_tree(&node.subtree.unwrap())?;
                        for node in tree.nodes {
                            entries.insert(node.name().to_os_string(), node);
                        }
                    }
                    Ok(())
                }
                Resolved::Virtual => {
                    let tree = self.tree.read().unwrap();
                    let normalized = normalize_path(path);
                    if let Ok(VfsPath::VirtualTree(virtual_tree)) = tree.get_path(&normalized) {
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
                    }
                    Ok(())
                }
                Resolved::Control(relative) => {
                    if relative.as_os_str().is_empty() {
                        let times = self.control_times.read().unwrap();
                        let sync = control_node_with_time(Path::new("sync"), times.get(Path::new("sync")))
                            .expect("control sync node");
                        entries.insert(sync.name().to_os_string(), sync);
                        let cache = Node::new_node(
                            OsStr::new("cache"),
                            NodeType::Dir,
                            Metadata::default(),
                        );
                        entries.insert(cache.name().to_os_string(), cache);
                        Ok(())
                    } else {
                        Err(RusticError::new(
                            ErrorKind::Vfs,
                            "Path `{path}` is not a directory.",
                        )
                        .attach_context("path", path.display().to_string()))
                    }
                }
                Resolved::Cache(relative) => {
                    let node = self.cache_node(&relative).ok_or_else(|| {
                        RusticError::new(
                            ErrorKind::Vfs,
                            "Path `{path}` does not exist in `/control/cache`.",
                        )
                        .attach_context("path", path.display().to_string())
                    })?;
                    if !node.is_dir() {
                        return Err(RusticError::new(
                            ErrorKind::Vfs,
                            "Path `{path}` is not a directory.",
                        )
                        .attach_context("path", path.display().to_string()));
                    }
                    self.cache_entries(&relative, &mut entries)?;
                    Ok(())
                }
                Resolved::Link(target) => Err(RusticError::new(
                    ErrorKind::Vfs,
                    "No directory entries for symlink `{symlink}` found. Is the path valid unicode?",
                )
                .attach_context("symlink", target.to_string_lossy().to_string())),
            }
        })();

        if let Err(err) = base
            && staged_dir.is_none()
        {
            return Err(err);
        }

        if let Some(relative) = &relative {
            for deleted_directory in [
                self.staging_area.deleted_directory(),
                self.staging_area.frozen_deleted_directory(),
            ] {
                let deleted_dir = deleted_directory.join(relative);
                if let Ok(read_dir) = fs::read_dir(&deleted_dir) {
                    for entry in read_dir.flatten() {
                        if entry.path().is_file() {
                            entries.remove(&entry.file_name());
                        }
                    }
                }
            }
        }

        if staged_is_dir && let Some(staged_dir) = staged_dir {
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

/// Formats the snapshot time into a folder name below `/snapshots`.
fn snapshot_folder_name(time: &Zoned) -> String {
    time.strftime("%Y-%m-%d_%H-%M-%S").to_string()
}

/// Returns the virtual [`Node`] for a path relative to `/control`.
fn control_node(relative: &Path) -> Option<Node> {
    control_node_with_time(relative, None)
}

/// Returns the virtual [`Node`] for a path relative to `/control`, with the
/// given timestamp set as its modification time.
fn control_node_with_time(relative: &Path, touched: Option<&Timestamp>) -> Option<Node> {
    control_node_with(relative, touched, false)
}

/// Returns the virtual [`Node`] for a path relative to `/control`.
///
/// If `now` is set, the current time is used as the modification time.
fn control_node_with(relative: &Path, touched: Option<&Timestamp>, now: bool) -> Option<Node> {
    if relative.as_os_str().is_empty() {
        return Some(Node {
            name: String::new(),
            node_type: NodeType::Dir,
            meta: Metadata::default(),
            content: None,
            subtree: None,
        });
    }
    if relative == Path::new("sync") {
        let time = if now {
            Some(Timestamp::now())
        } else {
            touched.cloned()
        };
        let meta = Metadata {
            mode: Some(0o644),
            size: 0,
            mtime: time,
            atime: time,
            ctime: time,
            ..Metadata::default()
        };
        return Some(Node::new_node(OsStr::new("sync"), NodeType::File, meta));
    }
    None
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
