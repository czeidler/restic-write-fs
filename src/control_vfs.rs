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
    repofile::{Metadata, Node, NodeType, SnapshotFile, Tree},
};

use crate::{
    SparseStage,
    cache::Cache,
    vfs::{ACCESS_W_OK, Vfs},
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
    virtual_file_node_with_size(name, 0)
}

/// Returns the virtual [`Node`] for a file with the given size.
fn virtual_file_node_with_size(name: &OsStr, size: u64) -> Node {
    let meta = Metadata {
        mode: Some(0o644),
        size,
        ..Metadata::default()
    };
    Node::new_node(name, NodeType::File, meta)
}

/// Returns the virtual [`Node`] for a directory with the given size.
fn virtual_dir_node_with_size(name: &OsStr, size: u64) -> Node {
    let meta = Metadata {
        size,
        ..Metadata::default()
    };
    Node::new_node(name, NodeType::Dir, meta)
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

/// Name of the virtual directory listing the cached files of the snapshot.
const CACHE_FILES: &str = "files";

/// Name of the virtual directory listing orphaned cached blobs.
const CACHE_ORPHAN: &str = "orphan";

/// Name of the virtual directory exposing the cache configuration.
const CACHE_CONFIG: &str = "config";

/// Maximum length of the virtual file names shown below `cache/files`.
const MAX_CACHE_FILE_NAME_LEN: usize = 256;

/// Prefix prepended to file names which are only partially cached.
const PARTIAL_PREFIX: &str = "[Partial] ";

/// Returns the path relative to the `cache` tree if `path` is within it.
fn cache_relative(path: &Path) -> Option<PathBuf> {
    path.strip_prefix("cache").ok().map(Path::to_path_buf)
}

/// Returns the path relative to `cache/files` if `path` is within it.
fn files_relative(path: &Path) -> Option<PathBuf> {
    cache_relative(path)?
        .strip_prefix(CACHE_FILES)
        .ok()
        .map(Path::to_path_buf)
}

/// Returns the path relative to `cache/orphan` if `path` is within it.
fn orphan_relative(path: &Path) -> Option<PathBuf> {
    cache_relative(path)?
        .strip_prefix(CACHE_ORPHAN)
        .ok()
        .map(Path::to_path_buf)
}

/// Returns the path relative to `cache/config` if `path` is within it.
fn config_relative(path: &Path) -> Option<PathBuf> {
    cache_relative(path)?
        .strip_prefix(CACHE_CONFIG)
        .ok()
        .map(Path::to_path_buf)
}

/// Returns the two-character prefix directory of a blob hash.
fn blob_prefix(hash: &str) -> &str {
    &hash[..hash.len().min(2)]
}

/// Returns the virtual name of a cached file.
///
/// Partially cached files are prefixed with `[Partial] `. If the name would be
/// longer than [`MAX_CACHE_FILE_NAME_LEN`], the front is replaced by `...`
/// keeping the end of the name.
fn cache_file_name(name: &OsStr, partial: bool) -> OsString {
    let name = name.to_string_lossy();
    let prefix = if partial { PARTIAL_PREFIX } else { "" };
    if prefix.len() + name.len() <= MAX_CACHE_FILE_NAME_LEN {
        return OsString::from(format!("{prefix}{name}"));
    }
    let marker = "...";
    let available = MAX_CACHE_FILE_NAME_LEN.saturating_sub(prefix.len() + marker.len());
    let mut start = name.len().saturating_sub(available);
    while start < name.len() && !name.is_char_boundary(start) {
        start += 1;
    }
    OsString::from(format!("{prefix}{marker}{}", &name[start..]))
}

/// A file of the current snapshot which is (partially) present in the cache.
struct CachedFile {
    /// Path of the file within the snapshot.
    path: PathBuf,
    /// Whether only some of the file's blobs are cached.
    partial: bool,
    /// Total size of the cached blobs of the file.
    size: u64,
}

/// The virtual `control` tree of a [`Vfs`](crate::vfs::Vfs).
///
/// All paths passed to its methods are relative to the `control` directory,
/// e.g. `sync` or `cache/dir/sticky:true`.
#[derive(Debug)]
pub struct ControlVfs<'a> {
    vfs: &'a Vfs,
}

impl<'a> ControlVfs<'a> {
    pub(crate) fn new(vfs: &'a Vfs) -> Self {
        Self { vfs }
    }

    fn cache(&self) -> &Cache {
        self.vfs.cache()
    }

    fn staging_area(&self) -> &SparseStage {
        self.vfs.staging_area()
    }

    fn snapshot(&self) -> &RwLock<SnapshotFile> {
        self.vfs.snapshot_file()
    }

    fn times(&self) -> &RwLock<BTreeMap<PathBuf, Timestamp>> {
        self.vfs.control_times()
    }

    fn sync_touch_in_progress(&self) -> &AtomicBool {
        self.vfs.sync_touch_in_progress()
    }

    /// Records that `sync` was touched, setting its modification time to now.
    pub fn mark_sync_touched(&self) {
        self.times()
            .write()
            .unwrap()
            .insert(PathBuf::from("sync"), Timestamp::now());
    }

    /// Sets whether touching `sync` is currently in progress.
    pub fn set_sync_touch_in_progress(&self, in_progress: bool) {
        self.sync_touch_in_progress()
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
            let times = self.times().read().unwrap();
            let now = self.sync_touch_in_progress().load(Ordering::SeqCst);
            return Ok(sync_node(times.get(path), now));
        }
        if let Some(relative) = files_relative(path) {
            return self.files_node(&relative, path);
        }
        if let Some(relative) = orphan_relative(path) {
            return self.orphan_node(&relative, path);
        }
        if let Some(relative) = config_relative(path) {
            return self.config_node(&relative, path);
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
            let times = self.times().read().unwrap();
            let sync = sync_node(times.get(Path::new("sync")), false);
            entries.insert(sync.name().to_os_string(), sync);
            let cache = Node::new_node(OsStr::new("cache"), NodeType::Dir, Metadata::default());
            entries.insert(cache.name().to_os_string(), cache);
            return Ok(entries.into_values().collect());
        }
        if let Some(relative) = files_relative(path) {
            return self.files_entries(&relative, path);
        }
        if let Some(relative) = orphan_relative(path) {
            return self.orphan_entries(&relative, path);
        }
        if let Some(relative) = config_relative(path) {
            let node = self.config_node(&relative, path)?;
            if !node.is_dir() {
                return Err(
                    RusticError::new(ErrorKind::Vfs, "Path `{path}` is not a directory.")
                        .attach_context("path", path.display().to_string()),
                );
            }
            self.config_entries(&relative, &mut entries)?;
            return Ok(entries.into_values().collect());
        }
        if let Some(relative) = cache_relative(path) {
            if !relative.as_os_str().is_empty() {
                return Err(
                    RusticError::new(ErrorKind::Vfs, "Path `{path}` is not a directory.")
                        .attach_context("path", path.display().to_string()),
                );
            }
            self.cache_entries(&mut entries);
            return Ok(entries.into_values().collect());
        }
        Err(
            RusticError::new(ErrorKind::Vfs, "Path `{path}` is not a directory.")
                .attach_context("path", path.display().to_string()),
        )
    }

    /// Handles a timestamp update ("touch") of `path`.
    ///
    /// Touching `sync` triggers `sync` and records the current time as its
    /// modification time. Touching the root or an existing cache entry is a
    /// no-op.
    pub fn touch(&self, path: &Path) -> RusticResult<()> {
        if path.as_os_str().is_empty() {
            return Ok(());
        }
        if path == Path::new("sync") {
            // Report the current time while the sync runs, so `touch` does not
            // block on the upload.
            self.set_sync_touch_in_progress(true);
            let result = self.vfs.sync(true);
            self.mark_sync_touched();
            self.set_sync_touch_in_progress(false);
            return result.map(|_| ());
        }
        if let Some(relative) = files_relative(path) {
            self.files_node(&relative, path)?;
            return Ok(());
        }
        if let Some(relative) = orphan_relative(path) {
            self.orphan_node(&relative, path)?;
            return Ok(());
        }
        if let Some(relative) = config_relative(path) {
            if self.find_cache_entry(&relative).is_some() {
                return Ok(());
            }
            return Err(RusticError::new(
                ErrorKind::Vfs,
                "Path `{path}` does not exist in `cache`.",
            )
            .attach_context("path", path.display().to_string()));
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
        if let Some(relative) = files_relative(path) {
            if relative.as_os_str().is_empty() {
                return Err(
                    RusticError::new(ErrorKind::Unsupported, "Cannot remove `{path}`.")
                        .attach_context("path", path.display().to_string()),
                );
            }
            return self.remove_cached_file(&relative);
        }
        if let Some(relative) = orphan_relative(path) {
            if relative.as_os_str().is_empty() {
                return Err(
                    RusticError::new(ErrorKind::Unsupported, "Cannot remove `{path}`.")
                        .attach_context("path", path.display().to_string()),
                );
            }
            return self.remove_orphan_entry(&relative, path);
        }
        let Some(relative) = config_relative(path) else {
            return Err(
                RusticError::new(ErrorKind::Unsupported, "Cannot remove `{path}`.")
                    .attach_context("path", path.display().to_string()),
            );
        };
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        if matches!(
            self.find_cache_entry(&relative),
            Some(CacheEntry::StickyFile)
        ) && self.cache().is_sticky_dir(parent)
        {
            let marker = self.cache().config_directory().join(&relative);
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
        if files_relative(path).is_some() || orphan_relative(path).is_some() {
            return Err(
                RusticError::new(ErrorKind::Unsupported, "Cannot create `{path}`.")
                    .attach_context("path", path.display().to_string()),
            );
        }
        let Some(relative) = config_relative(path) else {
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
        let dir = self.cache().config_directory().join(&relative);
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
        if let Some(relative) = files_relative(path) {
            if relative.as_os_str().is_empty() {
                return Err(
                    RusticError::new(ErrorKind::InvalidInput, "Cannot remove `{path}`.")
                        .attach_context("path", path.display().to_string()),
                );
            }
            return self.remove_cached_dir(&relative, path);
        }
        if let Some(relative) = orphan_relative(path) {
            if relative.as_os_str().is_empty() {
                return Err(
                    RusticError::new(ErrorKind::InvalidInput, "Cannot remove `{path}`.")
                        .attach_context("path", path.display().to_string()),
                );
            }
            return self.remove_orphan_dir(&relative, path);
        }
        let Some(relative) = config_relative(path) else {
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
        let dir = self.cache().config_directory().join(&relative);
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
        if files_relative(path).is_some()
            || files_relative(new_path).is_some()
            || orphan_relative(path).is_some()
            || orphan_relative(new_path).is_some()
        {
            return Err(RusticError::new(
                ErrorKind::Unsupported,
                "Cannot rename `{path}` to `{new_path}`.",
            )
            .attach_context("path", path.display().to_string())
            .attach_context("new_path", new_path.display().to_string()));
        }
        let (Some(relative), Some(new_relative)) =
            (config_relative(path), config_relative(new_path))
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

    /// Returns all files of the current snapshot which have at least one blob
    /// in the cache.
    fn cached_files(&self) -> RusticResult<Vec<CachedFile>> {
        let tree_id = self.snapshot().read().unwrap().tree;
        let tree = self.vfs.repo().get_tree(&tree_id)?;
        let mut files = Vec::new();
        self.collect_cached_files(&tree, Path::new(""), &mut files)?;
        Ok(files)
    }

    fn collect_cached_files(
        &self,
        tree: &Tree,
        prefix: &Path,
        files: &mut Vec<CachedFile>,
    ) -> RusticResult<()> {
        for node in &tree.nodes {
            let path = prefix.join(node.name());
            if node.is_dir() {
                if let Some(subtree) = node.subtree {
                    let subtree = self.vfs.repo().get_tree(&subtree)?;
                    self.collect_cached_files(&subtree, &path, files)?;
                }
            } else if node.is_file()
                && let Some(content) = &node.content
                && !content.is_empty()
            {
                let mut cached = 0usize;
                let mut size = 0u64;
                for id in content {
                    if let Some(blob_size) = self.cache().cached_blob_size(id.to_hex().as_str()) {
                        cached += 1;
                        size += blob_size;
                    }
                }
                if cached == 0 {
                    continue;
                }
                files.push(CachedFile {
                    path,
                    partial: cached < content.len(),
                    size,
                });
            }
        }
        Ok(())
    }

    /// Returns the virtual [`Node`] for a path relative to `cache/files`.
    fn files_node(&self, relative: &Path, path: &Path) -> RusticResult<Node> {
        let files = self.cached_files()?;
        if relative.as_os_str().is_empty() {
            let size = files.iter().map(|file| file.size).sum();
            return Ok(virtual_dir_node_with_size(OsStr::new(CACHE_FILES), size));
        }
        let is_dir = files
            .iter()
            .any(|file| file.path != relative && file.path.starts_with(relative));
        if is_dir {
            let name = relative.file_name().ok_or_else(|| {
                RusticError::new(ErrorKind::Vfs, "Path `{path}` does not exist in `cache`.")
                    .attach_context("path", path.display().to_string())
            })?;
            let size = files
                .iter()
                .filter(|file| file.path.starts_with(relative))
                .map(|file| file.size)
                .sum();
            return Ok(virtual_dir_node_with_size(name, size));
        }
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        let name = relative.file_name().ok_or_else(|| {
            RusticError::new(ErrorKind::Vfs, "Path `{path}` does not exist in `cache`.")
                .attach_context("path", path.display().to_string())
        })?;
        for file in &files {
            if file.path.parent().unwrap_or_else(|| Path::new("")) == parent
                && let Some(file_name) = file.path.file_name()
                && cache_file_name(file_name, file.partial) == name
            {
                return Ok(virtual_file_node_with_size(name, file.size));
            }
        }
        Err(
            RusticError::new(ErrorKind::Vfs, "Path `{path}` does not exist in `cache`.")
                .attach_context("path", path.display().to_string()),
        )
    }

    /// Returns the entries of a directory relative to `cache/files`.
    fn files_entries(&self, relative: &Path, path: &Path) -> RusticResult<Vec<Node>> {
        let node = self.files_node(relative, path)?;
        if !node.is_dir() {
            return Err(
                RusticError::new(ErrorKind::Vfs, "Path `{path}` is not a directory.")
                    .attach_context("path", path.display().to_string()),
            );
        }
        let files = self.cached_files()?;
        let mut entries: BTreeMap<OsString, Node> = BTreeMap::new();
        for file in files {
            let rest = if relative.as_os_str().is_empty() {
                file.path.as_path()
            } else {
                match file.path.strip_prefix(relative) {
                    Ok(rest) => rest,
                    Err(_) => continue,
                }
            };
            let mut components = rest.components();
            let Some(std::path::Component::Normal(name)) = components.next() else {
                continue;
            };
            if components.next().is_some() {
                entries
                    .entry(name.to_os_string())
                    .and_modify(|node| node.meta.size += file.size)
                    .or_insert_with(|| virtual_dir_node_with_size(name, file.size));
            } else {
                let display = cache_file_name(name, file.partial);
                entries.insert(
                    display.clone(),
                    virtual_file_node_with_size(&display, file.size),
                );
            }
        }
        Ok(entries.into_values().collect())
    }

    /// Returns the hashes of all blobs referenced by the current snapshot.
    fn snapshot_blobs(&self) -> RusticResult<BTreeSet<String>> {
        let tree_id = self.snapshot().read().unwrap().tree;
        let tree = self.vfs.repo().get_tree(&tree_id)?;
        self.cache().tree_blobs(&self.vfs.repo(), &tree)
    }

    /// Returns the hashes of the orphaned blobs in the cache.
    fn orphan_blobs(&self) -> RusticResult<BTreeSet<String>> {
        let blobs = self.cache().cached_blobs()?;
        let used = self.snapshot_blobs()?;
        Ok(blobs.difference(&used).cloned().collect())
    }

    /// Returns the virtual [`Node`] for a path relative to `cache/orphan`.
    fn orphan_node(&self, relative: &Path, path: &Path) -> RusticResult<Node> {
        let blobs = self.orphan_blobs()?;
        if relative.as_os_str().is_empty() {
            let size = blobs
                .iter()
                .filter_map(|hash| self.cache().cached_blob_size(hash))
                .sum();
            return Ok(virtual_dir_node_with_size(OsStr::new(CACHE_ORPHAN), size));
        }
        let mut components = relative.components();
        let Some(std::path::Component::Normal(first)) = components.next() else {
            return Err(RusticError::new(
                ErrorKind::Vfs,
                "Path `{path}` does not exist in `cache`.",
            )
            .attach_context("path", path.display().to_string()));
        };
        let first = first.to_string_lossy();
        match components.next() {
            None => {
                let matching: Vec<_> = blobs
                    .iter()
                    .filter(|hash| blob_prefix(hash) == first.as_ref())
                    .collect();
                if matching.is_empty() {
                    Err(RusticError::new(
                        ErrorKind::Vfs,
                        "Path `{path}` does not exist in `cache`.",
                    )
                    .attach_context("path", path.display().to_string()))
                } else {
                    let size = matching
                        .iter()
                        .filter_map(|hash| self.cache().cached_blob_size(hash))
                        .sum();
                    Ok(virtual_dir_node_with_size(OsStr::new(first.as_ref()), size))
                }
            }
            Some(std::path::Component::Normal(name)) if components.next().is_none() => {
                let name = name.to_string_lossy();
                if blob_prefix(&name) == first.as_ref() && blobs.contains(name.as_ref()) {
                    let size = self
                        .cache()
                        .cached_blob_size(name.as_ref())
                        .unwrap_or_default();
                    Ok(virtual_file_node_with_size(OsStr::new(name.as_ref()), size))
                } else {
                    Err(RusticError::new(
                        ErrorKind::Vfs,
                        "Path `{path}` does not exist in `cache`.",
                    )
                    .attach_context("path", path.display().to_string()))
                }
            }
            _ => Err(
                RusticError::new(ErrorKind::Vfs, "Path `{path}` does not exist in `cache`.")
                    .attach_context("path", path.display().to_string()),
            ),
        }
    }

    /// Returns the entries of a directory relative to `cache/orphan`.
    fn orphan_entries(&self, relative: &Path, path: &Path) -> RusticResult<Vec<Node>> {
        let node = self.orphan_node(relative, path)?;
        if !node.is_dir() {
            return Err(
                RusticError::new(ErrorKind::Vfs, "Path `{path}` is not a directory.")
                    .attach_context("path", path.display().to_string()),
            );
        }
        let blobs = self.orphan_blobs()?;
        let filter = relative.to_string_lossy();
        let mut entries: BTreeMap<OsString, Node> = BTreeMap::new();
        for hash in blobs {
            if !filter.is_empty() && !hash.starts_with(filter.as_ref()) {
                continue;
            }
            let prefix = blob_prefix(&hash);
            let size = self.cache().cached_blob_size(&hash).unwrap_or_default();
            if relative.as_os_str().is_empty() {
                entries
                    .entry(OsString::from(prefix))
                    .and_modify(|node| node.meta.size += size)
                    .or_insert_with(|| virtual_dir_node_with_size(OsStr::new(prefix), size));
            } else {
                entries.insert(
                    OsString::from(&hash),
                    virtual_file_node_with_size(OsStr::new(&hash), size),
                );
            }
        }
        Ok(entries.into_values().collect())
    }

    /// Returns the snapshot path of a virtual file below `cache/files`.
    fn cached_file_path(&self, relative: &Path) -> RusticResult<Option<PathBuf>> {
        let parent = relative.parent().unwrap_or_else(|| Path::new(""));
        let Some(name) = relative.file_name() else {
            return Ok(None);
        };
        for file in self.cached_files()? {
            if file.path.parent().unwrap_or_else(|| Path::new("")) == parent
                && let Some(file_name) = file.path.file_name()
                && cache_file_name(file_name, file.partial) == name
            {
                return Ok(Some(file.path));
            }
        }
        Ok(None)
    }

    /// Removes all cached blobs of the file `relative` below `cache/files`.
    fn remove_cached_file(&self, relative: &Path) -> RusticResult<()> {
        let Some(snapshot_path) = self.cached_file_path(relative)? else {
            return Err(RusticError::new(
                ErrorKind::Vfs,
                "Path `cache/files/{relative}` does not exist.",
            )
            .attach_context("path", relative.display().to_string()));
        };
        let tree_id = self.snapshot().read().unwrap().tree;
        let node = self.vfs.repo().node_from_path(tree_id, &snapshot_path)?;
        if let Some(content) = node.content {
            for id in content {
                self.cache().remove_blob(id.to_hex().as_str())?;
            }
        }
        Ok(())
    }

    /// Removes all cached blobs of the files in the directory `relative` below
    /// `cache/files`.
    fn remove_cached_dir(&self, relative: &Path, path: &Path) -> RusticResult<()> {
        let node = self.files_node(relative, path)?;
        if !node.is_dir() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Path `{path}` is not a directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        let prefix = relative;
        let tree_id = self.snapshot().read().unwrap().tree;
        let tree = self.vfs.repo().get_tree(&tree_id)?;
        let mut blobs = Vec::new();
        self.collect_dir_blobs(&tree, Path::new(""), prefix, &mut blobs)?;
        for id in blobs {
            self.cache().remove_blob(id.to_hex().as_str())?;
        }
        Ok(())
    }

    /// Collects the blob hashes of all files below `prefix` in `tree`.
    fn collect_dir_blobs(
        &self,
        tree: &Tree,
        current: &Path,
        prefix: &Path,
        blobs: &mut Vec<rustic_core::DataId>,
    ) -> RusticResult<()> {
        for node in &tree.nodes {
            let path = current.join(node.name());
            if node.is_dir() {
                if let Some(subtree) = node.subtree {
                    let subtree = self.vfs.repo().get_tree(&subtree)?;
                    self.collect_dir_blobs(&subtree, &path, prefix, blobs)?;
                }
            } else if node.is_file()
                && path.starts_with(prefix)
                && let Some(content) = &node.content
            {
                blobs.extend(content.iter().copied());
            }
        }
        Ok(())
    }

    /// Removes the orphaned blob at `relative` below `cache/orphan`.
    fn remove_orphan_entry(&self, relative: &Path, path: &Path) -> RusticResult<()> {
        let node = self.orphan_node(relative, path)?;
        if node.is_dir() {
            return Err(
                RusticError::new(ErrorKind::InvalidInput, "Path `{path}` is a directory.")
                    .attach_context("path", path.display().to_string()),
            );
        }
        let hash = relative
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or_else(|| {
                RusticError::new(ErrorKind::InvalidInput, "Invalid blob path.")
                    .attach_context("path", path.display().to_string())
            })?;
        self.cache().remove_blob(hash)
    }

    /// Removes all orphaned blobs in the directory `relative` below
    /// `cache/orphan`.
    fn remove_orphan_dir(&self, relative: &Path, path: &Path) -> RusticResult<()> {
        let node = self.orphan_node(relative, path)?;
        if !node.is_dir() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Path `{path}` is not a directory.",
            )
            .attach_context("path", path.display().to_string()));
        }
        let filter = relative.to_string_lossy();
        for hash in self.orphan_blobs()? {
            if filter.is_empty() || hash.starts_with(filter.as_ref()) {
                self.cache().remove_blob(&hash)?;
            }
        }
        Ok(())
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
        if let Some(name) = [CACHE_FILES, CACHE_ORPHAN, CACHE_CONFIG]
            .into_iter()
            .find(|name| relative == Path::new(name))
        {
            return Some(Node::new_node(
                OsStr::new(name),
                NodeType::Dir,
                Metadata::default(),
            ));
        }
        None
    }

    /// Returns the virtual [`Node`] for a path relative to `cache/config`.
    fn config_node(&self, relative: &Path, path: &Path) -> RusticResult<Node> {
        if relative.as_os_str().is_empty() {
            return Ok(Node::new_node(
                OsStr::new(CACHE_CONFIG),
                NodeType::Dir,
                Metadata::default(),
            ));
        }
        let entry = self.find_cache_entry(relative).ok_or_else(|| {
            RusticError::new(ErrorKind::Vfs, "Path `{path}` does not exist in `cache`.")
                .attach_context("path", path.display().to_string())
        })?;
        let name = relative.file_name().ok_or_else(|| {
            RusticError::new(ErrorKind::Vfs, "Path `{path}` does not exist in `cache`.")
                .attach_context("path", path.display().to_string())
        })?;
        Ok(match entry {
            CacheEntry::Dir => Node::new_node(name, NodeType::Dir, Metadata::default()),
            CacheEntry::StickyFile => virtual_file_node(name),
        })
    }

    /// Whether `relative` is a directory known to the cache configuration.
    ///
    /// Directories of the current snapshot, staged directories and directories
    /// configured in `cache/config` are all known.
    fn cache_dir_exists(&self, relative: &Path) -> bool {
        if relative.as_os_str().is_empty() {
            return true;
        }
        if self.cache().config_directory().join(relative).is_dir() {
            return true;
        }
        let staged = self.staging_area().files_directory().join(relative);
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
        self.staging_area().frozen_directory()
    }

    /// Returns the child directories of `relative` in the current snapshot, or
    /// `None` if `relative` is not a directory in the snapshot.
    fn snapshot_child_dirs(&self, relative: &Path) -> Option<Vec<OsString>> {
        let tree_id = self.snapshot().read().unwrap().tree;
        let node = self.vfs.repo().node_from_path(tree_id, relative).ok()?;
        if !node.is_dir() {
            return None;
        }
        let subtree = node.subtree?;
        let tree = self.vfs.repo().get_tree(&subtree).ok()?;
        Some(
            tree.nodes
                .into_iter()
                .filter(|node| node.is_dir())
                .map(|node| node.name().into_owned())
                .collect(),
        )
    }

    /// Returns the names of all child directories of `relative`, merging the
    /// current snapshot, the staging area and `cache/config`.
    fn cache_child_dirs(&self, relative: &Path) -> RusticResult<BTreeSet<OsString>> {
        let mut names = BTreeSet::new();
        if let Some(children) = self.snapshot_child_dirs(relative) {
            names.extend(children);
        }
        for dir in [
            self.staging_area().files_directory().join(relative),
            self.cache_frozen_path().join(relative),
            self.cache().config_directory().join(relative),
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

    /// Adds the entries of the `cache` root directory to `entries`.
    fn cache_entries(&self, entries: &mut BTreeMap<OsString, Node>) {
        for name in [CACHE_CONFIG, CACHE_FILES, CACHE_ORPHAN] {
            entries.insert(
                OsString::from(name),
                Node::new_node(OsStr::new(name), NodeType::Dir, Metadata::default()),
            );
        }
    }

    /// Adds the entries of the cache-configured directory `relative` to `entries`.
    fn config_entries(
        &self,
        relative: &Path,
        entries: &mut BTreeMap<OsString, Node>,
    ) -> RusticResult<()> {
        for name in self.cache_child_dirs(relative)? {
            if self.staging_area().is_deleted(&relative.join(&name)) {
                continue;
            }
            entries.insert(
                name.clone(),
                Node::new_node(&name, NodeType::Dir, Metadata::default()),
            );
        }
        if self.cache_dir_exists(relative) {
            let name = if self.cache().is_sticky_dir(relative) {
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
        let sticky = self.cache().is_sticky_dir(parent);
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
                let directory = self.cache().config_directory().join(parent);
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
                let source = self.cache().config_directory().join(relative);
                if !source.is_dir() {
                    return Err(RusticError::new(
                        ErrorKind::InvalidInput,
                        "Directory `{relative}` is not configured in the cache config.",
                    )
                    .attach_context("path", relative.display().to_string()));
                }
                let destination = self.cache().config_directory().join(new_relative);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_file_name_prefixes_partial_files() {
        assert_eq!(
            cache_file_name(OsStr::new("file.txt"), false),
            OsString::from("file.txt")
        );
        assert_eq!(
            cache_file_name(OsStr::new("file.txt"), true),
            OsString::from("[Partial] file.txt")
        );
    }

    #[test]
    fn cache_file_name_truncates_long_names() {
        let name = format!("{}{}", "a".repeat(300), "remaining.txt");
        let full = cache_file_name(OsStr::new(&name), false);
        assert_eq!(full.len(), 256);
        assert_eq!(
            full,
            OsString::from(format!("...{}", &name[name.len() - 253..]))
        );

        let partial = cache_file_name(OsStr::new(&name), true);
        assert_eq!(partial.len(), 256);
        let partial = partial.to_string_lossy();
        assert!(partial.starts_with("[Partial] ..."));
        assert!(partial.ends_with("remaining.txt"));
    }
}
