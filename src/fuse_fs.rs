#[cfg(not(windows))]
use std::os::unix::prelude::OsStrExt;
use std::{
    collections::BTreeMap,
    ffi::{CString, OsStr},
    fs,
    path::Path,
    sync::RwLock,
    time::{Duration, SystemTime},
};

use rustic_core::{
    ErrorKind, IndexedFullStatus, Open, Repository, RusticError, RusticResult,
    jiff::{Unit, Zoned},
    repofile::{Node, NodeType, SnapshotFile, SnapshotSummary},
};

use fuse_mt::{
    CallbackResult, DirectoryEntry, FileAttr, FileType, FilesystemMT, RequestInfo, ResultData,
    ResultEmpty, ResultEntry, ResultOpen, ResultReaddir, ResultSlice, ResultWrite, ResultXattr,
    Xattr,
};
use serde::{Deserialize, Serialize};

use crate::{
    SparseStage,
    cache::Cache,
    merge_branches,
    vfs::{FilePolicy, Vfs},
    vfs_file::VFSFile,
};

type IndexedRepo = Repository<IndexedFullStatus>;

/// Metadata persisted in `{staging_directory}/manifest.json`.
#[derive(Debug, Serialize, Deserialize)]
struct Manifest {
    /// Human readable identifier of the staging area.
    id: String,
}

pub struct FuseFS {
    repo: IndexedRepo,
    device_id: String,
    snapshot: RwLock<SnapshotFile>,
    vfs: Vfs,
    cache: Cache,
    /// Staging area for modified files. Not yet used by the read-only paths.
    staging_area: SparseStage,
    open_files: RwLock<BTreeMap<u64, VFSFile>>,
    now: SystemTime,
    file_policy: FilePolicy,
}

impl FuseFS {
    /// The manifest file holding the staging area's metadata.
    const MANIFEST: &'static str = "manifest.json";

    /// Creates a new file system.
    ///
    /// The cache is stored in `{base_dir}/cache` and the staging area in
    /// `{base_dir}/staging`.
    ///
    /// # Errors
    ///
    /// * If the cache or staging area could not be created.
    pub fn new(
        repo: IndexedRepo,
        vfs: Vfs,
        base_dir: impl Into<std::path::PathBuf>,
        file_policy: FilePolicy,
    ) -> RusticResult<Self> {
        let base_dir = base_dir.into();
        let cache = Cache::new(base_dir.join("cache"))?;
        let device_id = Self::load_or_create_id(&base_dir)?;
        let staging_area = SparseStage::new(base_dir.join("staging"), &device_id)?;
        let open_files = RwLock::new(BTreeMap::new());

        let snapshot = Self::base_snapshot(&repo, &device_id)?;

        Ok(Self {
            repo,
            snapshot: RwLock::new(snapshot),
            device_id,
            vfs,
            cache,
            staging_area,
            open_files,
            now: SystemTime::now(),
            file_policy,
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

    fn node_from_path(&self, path: &Path) -> Result<Node, i32> {
        self.vfs
            .node_from_path(&self.repo, path)
            .map_err(|_| libc::ENOENT)
    }

    fn dir_entries_from_path(&self, path: &Path) -> Result<Vec<Node>, i32> {
        self.vfs
            .dir_entries_from_path(&self.repo, path)
            .map_err(|_| libc::ENOENT)
    }
}

fn node_to_filetype(node: &Node) -> FileType {
    match node.node_type {
        NodeType::File => FileType::RegularFile,
        NodeType::Dir => FileType::Directory,
        NodeType::Symlink { .. } => FileType::Symlink,
        NodeType::Chardev { .. } => FileType::CharDevice,
        NodeType::Dev { .. } => FileType::BlockDevice,
        NodeType::Fifo => FileType::NamedPipe,
        NodeType::Socket => FileType::Socket,
    }
}

fn node_type_to_rdev(tpe: &NodeType) -> u32 {
    u32::try_from(match tpe {
        NodeType::Dev { device } | NodeType::Chardev { device } => *device,
        _ => 0,
    })
    .unwrap_or_default()
}

fn node_to_linktarget(node: &Node) -> Option<&OsStr> {
    if node.is_symlink() {
        Some(node.node_type.to_link().as_os_str())
    } else {
        None
    }
}

fn node_to_file_attr(node: &Node, now: SystemTime) -> FileAttr {
    FileAttr {
        // Size in bytes
        size: node.meta.size,
        // Size in blocks
        blocks: 0,
        // Time of last access
        atime: node.meta.atime.map(SystemTime::from).unwrap_or(now),
        // Time of last modification
        mtime: node.meta.mtime.map(SystemTime::from).unwrap_or(now),
        // Time of last metadata change
        ctime: node.meta.ctime.map(SystemTime::from).unwrap_or(now),
        // Time of creation (macOS only)
        crtime: now,
        // Kind of file (directory, file, pipe, etc.)
        kind: node_to_filetype(node),
        // Permissions
        perm: node.meta.mode.unwrap_or(0o755) as u16,
        // Number of hard links
        nlink: node.meta.links.try_into().unwrap_or(1),
        // User ID
        uid: node.meta.uid.unwrap_or(0),
        // Group ID
        gid: node.meta.gid.unwrap_or(0),
        // Device ID (if special file)
        rdev: node_type_to_rdev(&node.node_type),
        // Flags (macOS only; see chflags(2))
        flags: 0,
    }
}

impl FilesystemMT for FuseFS {
    fn getattr(&self, _req: RequestInfo, path: &Path, _fh: Option<u64>) -> ResultEntry {
        let node = self.node_from_path(path)?;
        Ok((Duration::from_secs(1), node_to_file_attr(&node, self.now)))
    }

    #[cfg(not(windows))]
    fn readlink(&self, _req: RequestInfo, path: &Path) -> ResultData {
        let target = node_to_linktarget(&self.node_from_path(path)?)
            .ok_or(libc::ENOSYS)?
            .as_bytes()
            .to_vec();

        Ok(target)
    }

    fn open(&self, _req: RequestInfo, path: &Path, _flags: u32) -> ResultOpen {
        if matches!(self.file_policy, FilePolicy::Forbidden) {
            return Err(libc::ENOTSUP);
        }
        if self.staging_area.is_deleted(path) {
            return Err(libc::ENOENT);
        }
        let node = self.node_from_path(path)?;
        let file = VFSFile::new(&self.repo, path, &node).map_err(|_| libc::ENOSYS)?;
        let fh = {
            let mut open_files = self.open_files.write().unwrap();
            let fh = open_files.last_key_value().map_or(0, |(fh, _)| *fh + 1);
            _ = open_files.insert(fh, file);
            fh
        };
        Ok((fh, 0))
    }

    fn release(
        &self,
        _req: RequestInfo,
        _path: &Path,
        fh: u64,
        _flags: u32,
        _lock_owner: u64,
        _flush: bool,
    ) -> ResultEmpty {
        _ = self.open_files.write().unwrap().remove(&fh);
        Ok(())
    }

    fn read(
        &self,
        _req: RequestInfo,
        _path: &Path,
        fh: u64,
        offset: u64,
        size: u32,
        callback: impl FnOnce(ResultSlice<'_>) -> CallbackResult,
    ) -> CallbackResult {
        if let Ok(offset_usize) = usize::try_from(offset)
            && let Some(file) = self.open_files.read().unwrap().get(&fh)
            && let Ok(data) =
                file.read_file_at(&self.repo, &self.cache, offset_usize, size as usize)
        {
            return callback(Ok(&data));
        }
        callback(Err(libc::ENOSYS))
    }

    fn write(
        &self,
        _req: RequestInfo,
        _path: &Path,
        fh: u64,
        offset: u64,
        data: Vec<u8>,
        _flags: u32,
    ) -> ResultWrite {
        if matches!(self.file_policy, FilePolicy::Forbidden) {
            return Err(libc::ENOTSUP);
        }
        let offset = usize::try_from(offset).map_err(|_| libc::EINVAL)?;
        let open_files = self.open_files.read().unwrap();
        let Some(file) = open_files.get(&fh) else {
            return Err(libc::EBADF);
        };
        let written = file
            .write_file_at(&self.repo, &self.cache, &self.staging_area, offset, &data)
            .map_err(|_| libc::EIO)?;
        u32::try_from(written).map_err(|_| libc::EIO)
    }

    fn opendir(&self, _req: RequestInfo, _path: &Path, _flags: u32) -> ResultOpen {
        Ok((0, 0))
    }

    fn readdir(&self, _req: RequestInfo, path: &Path, _fh: u64) -> ResultReaddir {
        let nodes = self.dir_entries_from_path(path)?;

        let result = nodes
            .into_iter()
            .map(|node| DirectoryEntry {
                name: node.name().to_os_string(),
                kind: node_to_filetype(&node),
            })
            .collect();
        Ok(result)
    }

    fn releasedir(&self, _req: RequestInfo, _path: &Path, _fh: u64, _flags: u32) -> ResultEmpty {
        Ok(())
    }

    fn listxattr(&self, _req: RequestInfo, path: &Path, size: u32) -> ResultXattr {
        let node = self.node_from_path(path)?;
        let xattrs = node
            .meta
            .extended_attributes
            .into_iter()
            // convert into null-terminated [u8]
            .filter_map(|a| CString::new(a.name).ok())
            .flat_map(|c| c.into_bytes_with_nul())
            .collect::<Vec<u8>>();

        if size == 0 {
            let len = u32::try_from(xattrs.len()).unwrap_or(u32::MAX);
            Ok(Xattr::Size(len))
        } else {
            Ok(Xattr::Data(xattrs))
        }
    }

    fn getxattr(&self, _req: RequestInfo, path: &Path, name: &OsStr, size: u32) -> ResultXattr {
        let node = self.node_from_path(path)?;
        match node
            .meta
            .extended_attributes
            .into_iter()
            .find(|a| name == OsStr::new(&a.name))
        {
            None => Err(libc::ENOSYS),
            Some(attr) => {
                let value = attr.value.unwrap_or_default();
                if size == 0 {
                    let len = u32::try_from(value.len()).unwrap_or(u32::MAX);
                    Ok(Xattr::Size(len))
                } else {
                    Ok(Xattr::Data(value))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustic_core::repofile::Metadata;

    #[test]
    fn test_node_type_to_rdev() {
        assert_eq!(node_type_to_rdev(&NodeType::File), 0);
        assert_eq!(node_type_to_rdev(&NodeType::Dir), 0);
        assert_eq!(node_type_to_rdev(&NodeType::Dev { device: 42 }), 42);
        assert_eq!(node_type_to_rdev(&NodeType::Chardev { device: 100 }), 100);

        // Values exceeding u32::MAX should not panic and return 0
        assert_eq!(node_type_to_rdev(&NodeType::Dev { device: u64::MAX }), 0);
        assert_eq!(
            node_type_to_rdev(&NodeType::Chardev {
                device: u64::from(u32::MAX) + 1
            }),
            0
        );
    }

    #[test]
    fn test_node_to_file_attr_overflow_rdev() {
        let node = Node::new_node(
            OsStr::new("test_dev"),
            NodeType::Dev { device: u64::MAX },
            Metadata::default(),
        );
        let attr = node_to_file_attr(&node, SystemTime::now());
        assert_eq!(attr.rdev, 0);
    }

    #[test]
    fn test_xattr_conversion_with_malformed_name() {
        let attr_names = vec!["user.valid".to_string(), "user.corrupt\0name".to_string()];

        let xattrs = attr_names
            .into_iter()
            .filter_map(|name| CString::new(name).ok())
            .flat_map(|c| c.into_bytes_with_nul())
            .collect::<Vec<u8>>();

        assert_eq!(xattrs, b"user.valid\0");
    }
}
