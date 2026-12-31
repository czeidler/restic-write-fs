use std::{
    ffi::{CString, OsStr},
    path::Path,
    time::{Duration, SystemTime},
};

use rustic_core::{
    RusticResult,
    repofile::{Metadata, Node, NodeType},
};

use fuse_mt::{
    CallbackResult, CreatedEntry, DirectoryEntry, FileAttr, FileType, FilesystemMT, RequestInfo,
    ResultCreate, ResultData, ResultEmpty, ResultEntry, ResultOpen, ResultReaddir, ResultSlice,
    ResultStatfs, ResultWrite, ResultXattr, Xattr,
};

use crate::vfs::{FilePolicy, Vfs};

pub struct FuseFS {
    now: SystemTime,
    file_policy: FilePolicy,
    vfs: Vfs,
}

impl FuseFS {
    /// Creates a new file system.
    ///
    /// The cache is stored in `{base_dir}/cache` and the staging area in
    /// `{base_dir}/staging`.
    ///
    /// # Errors
    ///
    /// * If the cache or staging area could not be created.
    pub fn new(vfs: Vfs, file_policy: FilePolicy) -> RusticResult<Self> {
        Ok(Self {
            vfs,
            now: SystemTime::now(),
            file_policy,
        })
    }

    fn dir_entries_from_path(&self, path: &Path) -> Result<Vec<Node>, i32> {
        self.vfs
            .dir_entries_from_path(path)
            .map_err(|err| log_err("readdir", path, err, libc::ENOENT))
    }
}

fn log_err(op: &str, path: &Path, err: impl std::fmt::Display, code: i32) -> i32 {
    log::error!("{op} failed for `{}`: {err} (errno {code})", path.display());
    code
}

fn not_implemented<T>(op: &str, path: &Path) -> Result<T, i32> {
    log::error!("{op} is not implemented yet (path `{}`)", path.display());
    Err(libc::ENOSYS)
}

fn node_type_to_filetype(node_type: &NodeType) -> FileType {
    match node_type {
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

fn metadata_to_file_attr(meta: &Metadata, node_type: &NodeType, now: SystemTime) -> FileAttr {
    FileAttr {
        // Size in bytes
        size: meta.size,
        // Size in blocks
        blocks: 0,
        // Time of last access
        atime: meta.atime.map(SystemTime::from).unwrap_or(now),
        // Time of last modification
        mtime: meta.mtime.map(SystemTime::from).unwrap_or(now),
        // Time of last metadata change
        ctime: meta.ctime.map(SystemTime::from).unwrap_or(now),
        // Time of creation (macOS only)
        crtime: now,
        // Kind of file (directory, file, pipe, etc.)
        kind: node_type_to_filetype(node_type),
        // Permissions
        perm: meta.mode.unwrap_or(0o755) as u16,
        // Number of hard links
        nlink: meta.links.try_into().unwrap_or(1),
        // User ID
        uid: meta.uid.unwrap_or(0),
        // Group ID
        gid: meta.gid.unwrap_or(0),
        // Device ID (if special file)
        rdev: node_type_to_rdev(node_type),
        // Flags (macOS only; see chflags(2))
        flags: 0,
    }
}

impl FilesystemMT for FuseFS {
    fn init(&self, _req: RequestInfo) -> ResultEmpty {
        Ok(())
    }

    fn destroy(&self) {
        log::info!("destroy called");
    }

    fn getattr(&self, _req: RequestInfo, path: &Path, _fh: Option<u64>) -> ResultEntry {
        let (meta, node_type) = self
            .vfs
            .getattr(path)
            .map_err(|err| log_err("getattr", path, err, libc::ENOENT))?;
        Ok((
            Duration::from_secs(1),
            metadata_to_file_attr(&meta, &node_type, self.now),
        ))
    }

    #[cfg(not(windows))]
    fn readlink(&self, _req: RequestInfo, path: &Path) -> ResultData {
        let target = self
            .vfs
            .readlink(path)
            .map_err(|err| log_err("readlink", path, err, libc::ENOENT))?;
        Ok(target.into_bytes())
    }

    fn chmod(&self, _req: RequestInfo, path: &Path, _fh: Option<u64>, _mode: u32) -> ResultEmpty {
        not_implemented("chmod", path)
    }

    fn chown(
        &self,
        _req: RequestInfo,
        path: &Path,
        _fh: Option<u64>,
        _uid: Option<u32>,
        _gid: Option<u32>,
    ) -> ResultEmpty {
        not_implemented("chown", path)
    }

    fn truncate(&self, _req: RequestInfo, path: &Path, fh: Option<u64>, size: u64) -> ResultEmpty {
        self.vfs
            .truncate(path, fh, size)
            .map_err(|err| log_err("truncate", path, err, libc::EIO))?;
        Ok(())
    }

    fn utimens(
        &self,
        _req: RequestInfo,
        path: &Path,
        _fh: Option<u64>,
        _atime: Option<SystemTime>,
        _mtime: Option<SystemTime>,
    ) -> ResultEmpty {
        self.vfs.touch(path).map_err(|err| {
            let code = if self.vfs.getattr(path).is_ok() {
                libc::EIO
            } else {
                libc::ENOENT
            };
            log_err("utimens", path, err, code)
        })?;
        Ok(())
    }

    fn open(&self, _req: RequestInfo, path: &Path, _flags: u32) -> ResultOpen {
        if matches!(self.file_policy, FilePolicy::Forbidden) {
            return Err(libc::ENOTSUP);
        }
        match self.vfs.open(path) {
            Ok(Some(fh)) => Ok((fh, 0)),
            Ok(None) => {
                log::error!("open failed for `{}`: not found", path.display());
                Err(libc::ENOENT)
            }
            Err(err) => Err(log_err("open", path, err, libc::ENOSYS)),
        }
    }

    fn create(
        &self,
        _req: RequestInfo,
        parent: &Path,
        name: &OsStr,
        _mode: u32,
        flags: u32,
    ) -> ResultCreate {
        if matches!(self.file_policy, FilePolicy::Forbidden) {
            return Err(libc::ENOTSUP);
        }
        let path = parent.join(name);
        let fh = self
            .vfs
            .create(&path)
            .map_err(|err| log_err("create", &path, err, libc::EEXIST))?;
        let (meta, node_type) = self
            .vfs
            .getattr(&path)
            .map_err(|err| log_err("create/getattr", &path, err, libc::ENOENT))?;
        Ok(CreatedEntry {
            ttl: Duration::from_secs(1),
            attr: metadata_to_file_attr(&meta, &node_type, self.now),
            fh,
            flags,
        })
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
        self.vfs.release(fh);
        Ok(())
    }

    fn read(
        &self,
        _req: RequestInfo,
        path: &Path,
        fh: u64,
        offset: u64,
        size: u32,
        callback: impl FnOnce(ResultSlice<'_>) -> CallbackResult,
    ) -> CallbackResult {
        let offset_usize = match usize::try_from(offset) {
            Ok(offset) => offset,
            Err(err) => {
                log::error!(
                    "read failed for `{}` (fh {fh}): invalid offset {offset}: {err}",
                    path.display()
                );
                return callback(Err(libc::EINVAL));
            }
        };
        match self.vfs.read(fh, offset_usize, size as usize) {
            Ok(Some(data)) => callback(Ok(&data)),
            Ok(None) => {
                log::error!(
                    "read failed for `{}` (fh {fh}): bad file handle",
                    path.display()
                );
                callback(Err(libc::EBADF))
            }
            Err(err) => callback(Err(log_err("read", path, err, libc::ENOSYS))),
        }
    }

    fn write(
        &self,
        _req: RequestInfo,
        path: &Path,
        fh: u64,
        offset: u64,
        data: Vec<u8>,
        _flags: u32,
    ) -> ResultWrite {
        if matches!(self.file_policy, FilePolicy::Forbidden) {
            return Err(libc::ENOTSUP);
        }
        let offset = usize::try_from(offset).map_err(|err| {
            log_err(
                "write",
                path,
                format!("invalid offset {offset}: {err}"),
                libc::EINVAL,
            )
        })?;
        match self
            .vfs
            .write(fh, offset, data)
            .map_err(|err| log_err("write", path, err, libc::EIO))?
        {
            Some(written) => Ok(written),
            None => {
                log::error!(
                    "write failed for `{}` (fh {fh}): bad file handle",
                    path.display()
                );
                Err(libc::EIO)
            }
        }
    }

    fn flush(&self, _req: RequestInfo, path: &Path, _fh: u64, _lock_owner: u64) -> ResultEmpty {
        not_implemented("flush", path)
    }

    fn fsync(&self, _req: RequestInfo, path: &Path, _fh: u64, _datasync: bool) -> ResultEmpty {
        not_implemented("fsync", path)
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
                kind: node_type_to_filetype(&node.node_type),
            })
            .collect();
        Ok(result)
    }

    fn releasedir(&self, _req: RequestInfo, _path: &Path, _fh: u64, _flags: u32) -> ResultEmpty {
        Ok(())
    }

    fn fsyncdir(&self, _req: RequestInfo, path: &Path, _fh: u64, _datasync: bool) -> ResultEmpty {
        not_implemented("fsyncdir", path)
    }

    fn statfs(&self, _req: RequestInfo, path: &Path) -> ResultStatfs {
        let stats = self
            .vfs
            .statfs()
            .map_err(|err| log_err("statfs", path, err, libc::EIO))?;
        Ok(fuse_mt::Statfs {
            blocks: stats.blocks,
            bfree: stats.bfree,
            bavail: stats.bavail,
            files: stats.files,
            ffree: stats.ffree,
            bsize: stats.bsize,
            namelen: stats.namelen,
            frsize: stats.frsize,
        })
    }

    fn unlink(&self, _req: RequestInfo, parent: &Path, name: &OsStr) -> ResultEmpty {
        let path = parent.join(name);
        self.vfs
            .unlink(&path)
            .map_err(|err| log_err("unlink", &path, err, libc::ENOENT))?;
        Ok(())
    }

    fn mknod(
        &self,
        _req: RequestInfo,
        parent: &Path,
        name: &OsStr,
        _mode: u32,
        _rdev: u32,
    ) -> ResultEntry {
        not_implemented("mknod", &parent.join(name))
    }

    fn mkdir(&self, _req: RequestInfo, parent: &Path, name: &OsStr, _mode: u32) -> ResultEntry {
        let path = parent.join(name);
        self.vfs
            .mkdir(&path)
            .map_err(|err| log_err("mkdir", &path, err, libc::EEXIST))?;
        let (meta, node_type) = self
            .vfs
            .getattr(&path)
            .map_err(|err| log_err("mkdir/getattr", &path, err, libc::ENOENT))?;
        Ok((
            Duration::from_secs(1),
            metadata_to_file_attr(&meta, &node_type, self.now),
        ))
    }

    fn rmdir(&self, _req: RequestInfo, parent: &Path, name: &OsStr) -> ResultEmpty {
        let path = parent.join(name);
        self.vfs
            .rmdir(&path)
            .map_err(|err| log_err("rmdir", &path, err, libc::ENOENT))?;
        Ok(())
    }

    fn symlink(
        &self,
        _req: RequestInfo,
        parent: &Path,
        name: &OsStr,
        target: &Path,
    ) -> ResultEntry {
        let path = parent.join(name);
        self.vfs
            .symlink(&path, target)
            .map_err(|err| log_err("symlink", &path, err, libc::EEXIST))?;
        let (meta, node_type) = self
            .vfs
            .getattr(&path)
            .map_err(|err| log_err("symlink/getattr", &path, err, libc::ENOENT))?;
        Ok((
            Duration::from_secs(1),
            metadata_to_file_attr(&meta, &node_type, self.now),
        ))
    }

    fn rename(
        &self,
        _req: RequestInfo,
        parent: &Path,
        name: &OsStr,
        newparent: &Path,
        newname: &OsStr,
    ) -> ResultEmpty {
        let path = parent.join(name);
        let new_path = newparent.join(newname);
        log::error!(
            "rename is not implemented yet (`{}` -> `{}`)",
            path.display(),
            new_path.display()
        );
        Err(libc::ENOSYS)
    }

    fn link(
        &self,
        _req: RequestInfo,
        path: &Path,
        newparent: &Path,
        newname: &OsStr,
    ) -> ResultEntry {
        let new_path = newparent.join(newname);
        self.vfs
            .link(path, &new_path)
            .map_err(|err| log_err("link", &new_path, err, libc::EEXIST))?;
        let (meta, node_type) = self
            .vfs
            .getattr(&new_path)
            .map_err(|err| log_err("link/getattr", &new_path, err, libc::ENOENT))?;
        Ok((
            Duration::from_secs(1),
            metadata_to_file_attr(&meta, &node_type, self.now),
        ))
    }

    fn listxattr(&self, _req: RequestInfo, path: &Path, size: u32) -> ResultXattr {
        let names = self
            .vfs
            .listxattr(path)
            .map_err(|err| log_err("listxattr", path, err, libc::ENOENT))?;
        let xattrs = names
            .into_iter()
            // convert into null-terminated [u8]
            .filter_map(|name| CString::new(name).ok())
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
        match self
            .vfs
            .getxattr(path, name)
            .map_err(|err| log_err("getxattr", path, err, libc::ENOENT))?
        {
            None => {
                log::error!(
                    "getxattr failed for `{}`: attribute `{}` not found",
                    path.display(),
                    name.to_string_lossy()
                );
                Err(libc::ENOSYS)
            }
            Some(value) => {
                if size == 0 {
                    let len = u32::try_from(value.len()).unwrap_or(u32::MAX);
                    Ok(Xattr::Size(len))
                } else {
                    Ok(Xattr::Data(value))
                }
            }
        }
    }

    fn removexattr(&self, _req: RequestInfo, path: &Path, _name: &OsStr) -> ResultEmpty {
        not_implemented("removexattr", path)
    }

    fn access(&self, _req: RequestInfo, path: &Path, mask: u32) -> ResultEmpty {
        self.vfs
            .access(path, mask)
            .map_err(|err| log_err("access", path, err, libc::EACCES))?;
        Ok(())
    }

    fn setxattr(
        &self,
        _req: RequestInfo,
        path: &Path,
        name: &OsStr,
        value: &[u8],
        _flags: u32,
        _position: u32,
    ) -> ResultEmpty {
        self.vfs
            .setxattr(path, name, value)
            .map_err(|err| log_err("setxattr", path, err, libc::ENOENT))?;
        Ok(())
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
        let attr = metadata_to_file_attr(&node.meta, &node.node_type, SystemTime::now());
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
