use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::{OsStr, OsString},
    fs,
    path::{Path, PathBuf},
    sync::{
        RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use rustic_core::{
    ErrorKind, RusticError, RusticResult,
    jiff::Timestamp,
    repofile::{Metadata, Node, NodeType, SnapshotFile},
};

use crate::{
    SparseStage,
    cache::Cache,
    vfs::{ACCESS_W_OK, IndexedRepo, RepoGuard},
};

/// An entry of the virtual `cache` tree.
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

/// Returns the virtual [`Node`] for the `sync` file.
fn sync_node(touched: Option<&Timestamp>, now: bool) -> Node {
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
    Node::new_node(OsStr::new("sync"), NodeType::File, meta)
}

/// Returns the path relative to the `cache` tree if `path` is within it.
fn cache_relative(path: &Path) -> Option<PathBuf> {
    path.strip_prefix("cache").ok().map(Path::to_path_buf)
}

/// The virtual `control` tree of a [`Vfs`](crate::vfs::Vfs).
///
/// All paths passed to its methods are relative to the `control` directory,
/// e.g. `sync` or `cache/dir/sticky:true`.
#[derive(Debug)]
pub struct ControlVfs<'a> {
    cache: &'a Cache,
    staging_area: &'a SparseStage,
    repo: &'a RwLock<Option<IndexedRepo>>,
    snapshot: &'a RwLock<SnapshotFile>,
    /// Timestamps of virtual files which have been touched.
    times: &'a RwLock<BTreeMap<PathBuf, Timestamp>>,
    /// Set when touching `sync` is in progress.
    ///
    /// The kernel sends a `getattr` right after `utimens`; reporting the
    /// current time while the sync is still running lets `touch` return
    /// immediately instead of blocking on the upload.
    sync_touch_in_progress: &'a AtomicBool,
}

impl<'a> ControlVfs<'a> {
    pub(crate) fn new(
        cache: &'a Cache,
        staging_area: &'a SparseStage,
        repo: &'a RwLock<Option<IndexedRepo>>,
        snapshot: &'a RwLock<SnapshotFile>,
        times: &'a RwLock<BTreeMap<PathBuf, Timestamp>>,
        sync_touch_in_progress: &'a AtomicBool,
    ) -> Self {
        Self {
            cache,
            staging_area,
            repo,
            snapshot,
            times,
            sync_touch_in_progress,
        }
    }

    fn repo(&self) -> RepoGuard<'_> {
        RepoGuard(self.repo.read().unwrap())
    }

    /// Records that `sync` was touched, setting its modification time to now.
    pub fn mark_sync_touched(&self) {
        self.times
            .write()
            .unwrap()
            .insert(PathBuf::from("sync"), Timestamp::now());
    }

    /// Sets whether touching `sync` is currently in progress.
    pub fn set_sync_touch_in_progress(&self, in_progress: bool) {
        self.sync_touch_in_progress
            .store(in_progress, Ordering::SeqCst);
    }

    /// Returns the virtual [`Node`] for `path`.
    pub fn node_from_path(&self, path: &Path) -> RusticResult<Node> {
        if path.as_os_str().is_empty() {
            return Ok(Node {
                name: String::new(),
                node_type: NodeType::Dir,
                meta: Metadata::default(),
                content: None,
                subtree: None,
            });
        }
        if path == Path::new("sync") {
            let times = self.times.read().unwrap();
            let now = self.sync_touch_in_progress.load(Ordering::SeqCst);
            return Ok(sync_node(times.get(path), now));
        }
        if let Some(relative) = cache_relative(path) {
            return self.cache_node(&relative).ok_or_else(|| {
                RusticError::new(ErrorKind::Vfs, "Path `{path}` does not exist in `cache`.")
                    .attach_context("path", path.display().to_string())
            });
        }
        Err(
            RusticError::new(ErrorKind::Vfs, "Path `{path}` does not exist in `control`.")
                .attach_context("path", path.display().to_string()),
        )
    }

    /// Returns the metadata and node type for `path`.
    pub fn getattr(&self, path: &Path) -> RusticResult<(Metadata, NodeType)> {
        let node = self.node_from_path(path)?;
        Ok((node.meta, node.node_type))
    }

    /// Returns the entries of the directory `path`.
    pub fn dir_entries(&self, path: &Path) -> RusticResult<Vec<Node>> {
        let mut entries: BTreeMap<OsString, Node> = BTreeMap::new();
        if path.as_os_str().is_empty() {
            let times = self.times.read().unwrap();
            let sync = sync_node(times.get(Path::new("sync")), false);
            entries.insert(sync.name().to_os_string(), sync);
            let cache = Node::new_node(OsStr::new("cache"), NodeType::Dir, Metadata::default());
            entries.insert(cache.name().to_os_string(), cache);
            return Ok(entries.into_values().collect());
        }
        if let Some(relative) = cache_relative(path) {
            let node = self.cache_node(&relative).ok_or_else(|| {
                RusticError::new(ErrorKind::Vfs, "Path `{path}` does not exist in `cache`.")
                    .attach_context("path", path.display().to_string())
            })?;
            if !node.is_dir() {
                return Err(
                    RusticError::new(ErrorKind::Vfs, "Path `{path}` is not a directory.")
                        .attach_context("path", path.display().to_string()),
                );
            }
            self.cache_entries(&relative, &mut entries)?;
            return Ok(entries.into_values().collect());
        }
        Err(
            RusticError::new(ErrorKind::Vfs, "Path `{path}` is not a directory.")
                .attach_context("path", path.display().to_string()),
        )
    }

    /// Handles a timestamp update ("touch") of `path`.
    ///
    /// Touching the root or an existing cache entry is a no-op.
    pub fn touch(&self, path: &Path) -> RusticResult<()> {
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        if let Some(relative) = cache_relative(path) {
            if self.find_cache_entry(&relative).is_some() {
                return Ok(());
            }
            return Err(RusticError::new(
                ErrorKind::Vfs,
                "Path `{path}` does not exist in `cache`.",
            )
            .attach_context("path", path.display().to_string()));
        }
        Err(
            RusticError::new(ErrorKind::Vfs, "Path `{path}` does not exist in `control`.")
                .attach_context("path", path.display().to_string()),
        )
    }

    /// Checks whether `path` can be accessed with the given mode.
    pub fn access(&self, path: &Path, mask: u32) -> RusticResult<()> {
        self.getattr(path)?;
        let writable = cache_relative(path).is_some();
        if mask & ACCESS_W_OK != 0 && !writable {
            return Err(
                RusticError::new(ErrorKind::Unsupported, "Path `{path}` is read-only.")
                    .attach_context("path", path.display().to_string()),
            );
        }
        Ok(())
    }

    /// Removes a file from the cache configuration.
    pub fn unlink(&self, path: &Path) -> RusticResult<()> {
        let Some(relative) = cache_relative(path) else {
            return Err(
                RusticError::new(ErrorKind::Unsupported, "Cannot remove `{path}`.")
                    .attach_context("path", path.display().to_string()),
            );
        };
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
        Err(
            RusticError::new(ErrorKind::Unsupported, "Cannot remove `{path}`.")
                .attach_context("path", path.display().to_string()),
        )
    }

    /// Creates a directory in the cache configuration.
    pub fn mkdir(&self, path: &Path) -> RusticResult<()> {
        let Some(relative) = cache_relative(path) else {
            return Err(
                RusticError::new(ErrorKind::Unsupported, "Cannot create `{path}`.")
                    .attach_context("path", path.display().to_string()),
            );
        };
        if relative.as_os_str().is_empty() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Cannot create the cache config root directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        if self.getattr(path).is_ok() {
            return Err(
                RusticError::new(ErrorKind::InvalidInput, "Path `{path}` already exists.")
                    .attach_context("path", path.display().to_string()),
            );
        }
        let dir = self.cache.config_directory().join(&relative);
        fs::create_dir_all(&dir).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InputOutput,
                "Failed to create cache config directory `{dir}`.",
                err,
            )
            .attach_context("path", dir.display().to_string())
        })
    }

    /// Removes a directory from the cache configuration.
    pub fn rmdir(&self, path: &Path) -> RusticResult<()> {
        let Some(relative) = cache_relative(path) else {
            return Err(
                RusticError::new(ErrorKind::Unsupported, "Cannot remove `{path}`.")
                    .attach_context("path", path.display().to_string()),
            );
        };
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
        fs::remove_dir(&dir).map_err(|err| {
            RusticError::with_source(
                ErrorKind::InvalidInput,
                "Failed to remove cache config directory `{dir}`.",
                err,
            )
            .attach_context("path", dir.display().to_string())
        })
    }

    /// Renames an entry within the cache configuration.
    pub fn rename(&self, path: &Path, new_path: &Path) -> RusticResult<()> {
        let (Some(relative), Some(new_relative)) = (cache_relative(path), cache_relative(new_path))
        else {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "Cannot rename `{path}` to `{new_path}`.",
            )
            .attach_context("path", path.display().to_string())
            .attach_context("new_path", new_path.display().to_string()));
        };
        self.rename_cache_entry(&relative, &new_relative)
    }

    /// Returns the virtual [`Node`] for a path relative to `cache`.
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
        self.staging_area.frozen_directory()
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

    /// Renames an entry within the `cache` tree.
    fn rename_cache_entry(&self, relative: &Path, new_relative: &Path) -> RusticResult<()> {
        let source = self.find_cache_entry(relative).ok_or_else(|| {
            RusticError::new(ErrorKind::Vfs, "Path `cache/{relative}` does not exist.")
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
}
