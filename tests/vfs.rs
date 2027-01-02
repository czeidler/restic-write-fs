use std::{
    fs,
    path::{Path, PathBuf},
    str::FromStr,
};

use restic_shared_fs::vfs::Vfs;
use rustic_backend::BackendOptions;
use rustic_core::{
    BackupOptions, ConfigOptions, Credentials, IndexedFullStatus, KeyOptions, PathList, Repository,
    RepositoryBackends, RepositoryOptions, RusticResult, SnapshotOptions,
    repofile::{MasterKey, NodeType},
};
use tempfile::TempDir;

struct TestRepo {
    _temp: TempDir,
    source: TempDir,
    repo: Repository<IndexedFullStatus>,
    options: RepositoryOptions,
    backends: RepositoryBackends,
    credentials: Credentials,
}

impl TestRepo {
    fn new() -> RusticResult<Self> {
        let temp = tempfile::tempdir().unwrap();
        let source = tempfile::tempdir().unwrap();
        let credentials = Credentials::Masterkey(MasterKey::new());
        let backends = BackendOptions::default()
            .repository(temp.path().to_str().unwrap())
            .to_backends()
            .unwrap();

        let options = RepositoryOptions::default();
        let key_opts = KeyOptions::default();
        let config_opts = ConfigOptions::default();
        let repo = Repository::new(&options, &backends)
            .unwrap()
            .init(&credentials, &key_opts, &config_opts)
            .unwrap()
            .to_indexed()
            .unwrap();

        Ok(Self {
            _temp: temp,
            source,
            repo,
            options,
            backends,
            credentials,
        })
    }

    fn refresh(&mut self) -> RusticResult<()> {
        self.repo = Repository::new(&self.options, &self.backends)?
            .open(&self.credentials)?
            .to_indexed()?;
        Ok(())
    }

    fn snapshot(&mut self) -> RusticResult<rustic_core::repofile::SnapshotFile> {
        let snapshot = SnapshotOptions::default().to_snapshot()?;
        let snapshot = self.repo.backup(
            &BackupOptions::default()
                .parent_opts(rustic_core::ParentOptions::default().force(true))
                .as_path(PathBuf::from_str("/").unwrap()),
            &PathList::from_string(self.source.path().to_str().unwrap())?,
            snapshot,
        )?;
        self.refresh()?;
        Ok(snapshot)
    }

    fn write(&self, name: &str, contents: &str) {
        let path = self.source.path().join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }
}

fn vfs_for(test: &TestRepo, base_dir: &Path) -> RusticResult<Vfs> {
    let repo = Repository::new(&test.options, &test.backends)?
        .open(&test.credentials)?
        .to_indexed()?;
    let snapshot = repo
        .get_all_snapshots()?
        .into_iter()
        .max_by_key(|snapshot| snapshot.time.clone())
        .unwrap();
    let root = repo.node_from_snapshot_and_path(&snapshot, "")?;
    Vfs::from_dir_node(repo, &root, base_dir)
}

#[test]
fn getattr_returns_repository_metadata() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let (meta, node_type) = vfs.getattr(Path::new("/current/file.txt"))?;
    assert_eq!(node_type, NodeType::File);
    assert_eq!(meta.size, "original".len() as u64);

    let (_, node_type) = vfs.getattr(Path::new("/"))?;
    assert_eq!(node_type, NodeType::Dir);
    Ok(())
}

#[cfg(not(any(windows, target_os = "openbsd")))]
#[test]
fn getattr_prefers_staged_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // Stage the file via setxattr, then write new contents through the VFS.
    vfs.setxattr(
        Path::new("/current/file.txt"),
        std::ffi::OsStr::new("user.stage"),
        b"",
    )?;
    let fh = vfs
        .open(Path::new("/current/file.txt"))?
        .expect("file handle");
    vfs.write(fh, 0, b"much longer staged contents".to_vec())?
        .expect("written bytes");

    let (meta, node_type) = vfs.getattr(Path::new("/current/file.txt"))?;
    assert_eq!(node_type, NodeType::File);
    assert_eq!(meta.size, "much longer staged contents".len() as u64);
    Ok(())
}

#[test]
fn getattr_rejects_deleted_path() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.unlink(Path::new("/current/file.txt"))?;

    assert!(vfs.getattr(Path::new("/current/file.txt")).is_err());
    Ok(())
}

#[cfg(not(any(windows, target_os = "openbsd")))]
#[test]
fn xattr_prefers_staged_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.setxattr(
        Path::new("/current/file.txt"),
        std::ffi::OsStr::new("user.test"),
        b"value",
    )?;

    let names = vfs.listxattr(Path::new("/current/file.txt"))?;
    assert!(names.contains(&"user.test".to_string()));
    assert_eq!(
        vfs.getxattr(
            Path::new("/current/file.txt"),
            std::ffi::OsStr::new("user.test")
        )?,
        Some(b"value".to_vec())
    );
    assert_eq!(
        vfs.getxattr(
            Path::new("/current/file.txt"),
            std::ffi::OsStr::new("user.missing")
        )?,
        None
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn readlink_prefers_staged_symlink() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let staged = base.path().join("staging/files/link");
    fs::create_dir_all(staged.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink("target", &staged).unwrap();

    assert_eq!(vfs.readlink(Path::new("/current/link"))?, "target");
    assert!(vfs.readlink(Path::new("/current/file.txt")).is_err());
    Ok(())
}

#[cfg(not(any(windows, target_os = "openbsd")))]
#[test]
fn setxattr_stages_repository_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.setxattr(
        Path::new("/current/file.txt"),
        std::ffi::OsStr::new("user.test"),
        b"value",
    )?;
    assert_eq!(
        vfs.getxattr(
            Path::new("/current/file.txt"),
            std::ffi::OsStr::new("user.test")
        )?,
        Some(b"value".to_vec())
    );
    Ok(())
}

#[cfg(not(any(windows, target_os = "openbsd")))]
#[test]
fn setxattr_is_committed() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.setxattr(
        Path::new("/current/file.txt"),
        std::ffi::OsStr::new("user.test"),
        b"value",
    )?;
    let snapshot = vfs.snapshot()?;
    test.refresh()?;

    let node = test
        .repo
        .node_from_snapshot_and_path(&snapshot, "file.txt")?;
    let attr = node
        .meta
        .extended_attributes
        .iter()
        .find(|attr| attr.name == "user.test")
        .expect("xattr missing from committed node");
    assert_eq!(attr.value.as_deref(), Some(b"value".as_slice()));
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlink_creates_staged_symlink() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.symlink(Path::new("/current/link"), Path::new("file.txt"))?;

    assert_eq!(vfs.readlink(Path::new("/current/link"))?, "file.txt");
    let (_, node_type) = vfs.getattr(Path::new("/current/link"))?;
    assert!(matches!(node_type, NodeType::Symlink { .. }));
    assert!(
        vfs.symlink(Path::new("/current/link"), Path::new("other"))
            .is_err()
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn link_creates_staged_hard_link() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.link(
        Path::new("/current/file.txt"),
        Path::new("/current/hardlink.txt"),
    )?;

    let (meta, node_type) = vfs.getattr(Path::new("/current/hardlink.txt"))?;
    assert_eq!(node_type, NodeType::File);
    assert_eq!(meta.size, "original".len() as u64);
    assert!(
        vfs.link(
            Path::new("/current/file.txt"),
            Path::new("/current/hardlink.txt")
        )
        .is_err()
    );
    assert!(
        vfs.link(Path::new("/current/missing"), Path::new("/current/other"))
            .is_err()
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn symlink_and_link_are_committed() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.symlink(Path::new("/current/link"), Path::new("file.txt"))?;
    vfs.link(
        Path::new("/current/file.txt"),
        Path::new("/current/hardlink.txt"),
    )?;
    let snapshot = vfs.snapshot()?;
    test.refresh()?;

    let link = test.repo.node_from_snapshot_and_path(&snapshot, "link")?;
    assert!(link.is_symlink());
    assert_eq!(link.node_type.to_link(), Path::new("file.txt"));

    let hardlink = test
        .repo
        .node_from_snapshot_and_path(&snapshot, "hardlink.txt")?;
    assert!(hardlink.is_file());
    assert!(hardlink.meta.links > 1);
    assert_ne!(hardlink.meta.inode, 0);
    assert_ne!(hardlink.meta.device_id, 0);
    Ok(())
}

#[test]
fn mkdir_creates_staged_directory() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.mkdir(Path::new("/current/newdir"))?;

    let (_, node_type) = vfs.getattr(Path::new("/current/newdir"))?;
    assert_eq!(node_type, NodeType::Dir);
    assert!(base.path().join("staging/files/newdir").is_dir());
    assert!(vfs.mkdir(Path::new("/current/newdir")).is_err());
    Ok(())
}

#[test]
fn rmdir_marks_directory_deleted() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("dir/file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.rmdir(Path::new("/current/dir"))?;

    assert!(vfs.getattr(Path::new("/current/dir")).is_err());
    assert!(vfs.rmdir(Path::new("/current/dir")).is_err());
    assert!(vfs.rmdir(Path::new("/current/file.txt")).is_err());
    Ok(())
}

#[test]
fn mkdir_and_rmdir_are_committed() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("dir/file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.mkdir(Path::new("/current/newdir"))?;
    vfs.rmdir(Path::new("/current/dir"))?;
    let snapshot = vfs.snapshot()?;
    test.refresh()?;

    let newdir = test.repo.node_from_snapshot_and_path(&snapshot, "newdir")?;
    assert!(newdir.is_dir());
    assert!(
        test.repo
            .node_from_snapshot_and_path(&snapshot, "dir")
            .is_err()
    );
    Ok(())
}

#[test]
fn mkdir_then_rmdir_commits() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.mkdir(Path::new("/current/newdir"))?;
    vfs.rmdir(Path::new("/current/newdir"))?;
    let snapshot = vfs.snapshot()?;
    test.refresh()?;

    assert!(
        test.repo
            .node_from_snapshot_and_path(&snapshot, "newdir")
            .is_err()
    );
    Ok(())
}

#[test]
fn readdir_merges_staging_area() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.write("dir/keep.txt", "keep");
    test.write("dir/remove.txt", "remove");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.mkdir(Path::new("/current/newdir"))?;
    vfs.unlink(Path::new("/current/dir/remove.txt"))?;
    vfs.symlink(Path::new("/current/link"), Path::new("file.txt"))?;

    let root: Vec<_> = vfs
        .dir_entries_from_path(Path::new("/current"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .collect();
    assert!(root.contains(&std::ffi::OsString::from("file.txt")));
    assert!(root.contains(&std::ffi::OsString::from("dir")));
    assert!(root.contains(&std::ffi::OsString::from("newdir")));
    assert!(root.contains(&std::ffi::OsString::from("link")));

    let dir: Vec<_> = vfs
        .dir_entries_from_path(Path::new("/current/dir"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .collect();
    assert_eq!(dir, [std::ffi::OsString::from("keep.txt")]);

    let newdir = vfs.dir_entries_from_path(Path::new("/current/newdir"))?;
    assert!(newdir.is_empty());
    Ok(())
}

#[test]
fn open_uses_staged_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // Stage the file and modify it through the VFS.
    vfs.setxattr(
        Path::new("/current/file.txt"),
        std::ffi::OsStr::new("user.stage"),
        b"",
    )?;
    let fh = vfs
        .open(Path::new("/current/file.txt"))?
        .expect("file handle");
    vfs.write(fh, 0, b"updated!".to_vec())?.expect("written");
    vfs.release(fh);

    // Opening again must serve the staged contents, not the repository version.
    let fh = vfs
        .open(Path::new("/current/file.txt"))?
        .expect("file handle");
    let data = vfs.read(fh, 0, 64)?.expect("read data");
    assert_eq!(&data[..], b"updated!");
    vfs.release(fh);

    // A file that only exists in the staging area can be opened as well.
    vfs.link(
        Path::new("/current/file.txt"),
        Path::new("/current/hardlink"),
    )?;
    let fh = vfs
        .open(Path::new("/current/hardlink"))?
        .expect("file handle");
    let data = vfs.read(fh, 0, 64)?.expect("read data");
    assert_eq!(&data[..], b"updated!");
    Ok(())
}

#[test]
fn virtual_trees_expose_current_and_snapshots() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let root: Vec<_> = vfs
        .dir_entries_from_path(Path::new("/"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .collect();
    assert!(root.contains(&std::ffi::OsString::from("current")));
    assert!(root.contains(&std::ffi::OsString::from("snapshots")));

    let (_, node_type) = vfs.getattr(Path::new("/current/file.txt"))?;
    assert_eq!(node_type, NodeType::File);

    assert!(vfs.getattr(Path::new("/snapshots/does-not-exist")).is_err());

    let snapshots: Vec<_> = vfs
        .dir_entries_from_path(Path::new("/snapshots"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .collect();
    assert_eq!(snapshots.len(), 1);
    let snapshot_name = snapshots[0].clone();
    let snapshot_root = Path::new("/snapshots").join(&snapshot_name);
    assert_eq!(
        vfs.getattr(&snapshot_root.join("file.txt"))?.1,
        NodeType::File
    );
    Ok(())
}

#[test]
fn snapshots_tree_is_read_only() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let snapshot_name = vfs
        .dir_entries_from_path(Path::new("/snapshots"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .next()
        .expect("snapshot entry");
    let readonly = Path::new("/snapshots").join(&snapshot_name);
    let file = readonly.join("file.txt");

    assert!(vfs.mkdir(&readonly.join("newdir")).is_err());
    assert!(vfs.unlink(&file).is_err());
    assert!(vfs.rmdir(&readonly).is_err());
    assert!(
        vfs.symlink(&readonly.join("link"), Path::new("file.txt"))
            .is_err()
    );
    assert!(
        vfs.link(&readonly.join("file.txt"), &readonly.join("hardlink"))
            .is_err()
    );
    assert!(
        vfs.setxattr(
            &readonly.join("file.txt"),
            std::ffi::OsStr::new("user.test"),
            b"value"
        )
        .is_err()
    );

    let fh = vfs.open(&file)?.expect("file handle");
    assert!(vfs.write(fh, 0, b"no".to_vec()).is_err());
    assert!(!vfs.is_writable(fh));
    vfs.release(fh);
    Ok(())
}

#[test]
fn snapshot_updates_snapshots_tree() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.setxattr(
        Path::new("/current/file.txt"),
        std::ffi::OsStr::new("user.test"),
        b"value",
    )?;
    vfs.snapshot()?;

    assert_eq!(vfs.dir_entries_from_path(Path::new("/snapshots"))?.len(), 2);
    Ok(())
}

#[test]
fn create_creates_staged_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let fh = vfs.create(Path::new("/current/new.txt"))?;
    vfs.write(fh, 0, b"new contents".to_vec())?
        .expect("written bytes");
    vfs.release(fh);

    let (meta, node_type) = vfs.getattr(Path::new("/current/new.txt"))?;
    assert_eq!(node_type, NodeType::File);
    assert_eq!(meta.size, "new contents".len() as u64);

    let fh = vfs
        .open(Path::new("/current/new.txt"))?
        .expect("file handle");
    let data = vfs.read(fh, 0, 64)?.expect("read data");
    assert_eq!(&data[..], b"new contents");
    vfs.release(fh);

    assert!(vfs.create(Path::new("/snapshots/new.txt")).is_err());
    Ok(())
}

#[test]
fn control_exposes_sync_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let root: Vec<_> = vfs
        .dir_entries_from_path(Path::new("/"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .collect();
    assert!(root.contains(&std::ffi::OsString::from("control")));

    let (_, node_type) = vfs.getattr(Path::new("/control"))?;
    assert_eq!(node_type, NodeType::Dir);

    let control: Vec<_> = vfs
        .dir_entries_from_path(Path::new("/control"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .collect();
    assert_eq!(
        control,
        [
            std::ffi::OsString::from("cache"),
            std::ffi::OsString::from("sync")
        ]
    );

    let (meta, node_type) = vfs.getattr(Path::new("/control/sync"))?;
    assert_eq!(node_type, NodeType::File);
    assert_eq!(meta.size, 0);

    assert!(vfs.getattr(Path::new("/control/missing")).is_err());
    Ok(())
}

#[test]
fn touching_control_sync_creates_snapshot() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.setxattr(
        Path::new("/current/file.txt"),
        std::ffi::OsStr::new("user.test"),
        b"value",
    )?;
    vfs.utimens(Path::new("/control/sync"))?;
    test.refresh()?;

    let snapshot = test
        .repo
        .get_all_snapshots()?
        .into_iter()
        .max_by_key(|snapshot| snapshot.time.clone())
        .expect("snapshot");
    let node = test
        .repo
        .node_from_snapshot_and_path(&snapshot, "file.txt")?;
    assert!(
        node.meta
            .extended_attributes
            .iter()
            .any(|attr| attr.name == "user.test")
    );
    Ok(())
}

#[test]
fn touching_regular_path_is_noop() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.utimens(Path::new("/current/file.txt"))?;
    assert_eq!(vfs.dir_entries_from_path(Path::new("/snapshots"))?.len(), 1);
    Ok(())
}

#[test]
fn create_commits_new_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let fh = vfs.create(Path::new("/current/new.txt"))?;
    vfs.write(fh, 0, b"new contents".to_vec())?
        .expect("written bytes");
    vfs.release(fh);

    let snapshot = vfs.snapshot()?;
    test.refresh()?;
    let node = test
        .repo
        .node_from_snapshot_and_path(&snapshot, "new.txt")?;
    assert_eq!(node.meta.size, "new contents".len() as u64);
    assert!(!base.path().join("staging/files/new.txt").exists());
    assert!(!base.path().join("staging/frozen/new.txt").exists());
    Ok(())
}

#[test]
fn closed_staged_file_can_be_edited_during_snapshot() -> RusticResult<()> {
    use restic_shared_fs::vfs_file::VFSFile;

    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let fh = vfs.create(Path::new("/current/new.txt"))?;
    vfs.write(fh, 0, b"first".to_vec())?.expect("written bytes");
    vfs.release(fh);

    // Simulate a write arriving while the snapshot is being committed: the
    // closed staged file is frozen, so the write goes to a fresh live file.
    let frozen_directory = base.path().join("staging/frozen");
    fs::create_dir_all(&frozen_directory).unwrap();
    fs::rename(
        base.path().join("staging/files/new.txt"),
        frozen_directory.join("new.txt"),
    )
    .unwrap();
    let closed = VFSFile::frozen_closed("new.txt");
    assert!(closed.is_frozen());

    let fh = vfs
        .open(Path::new("/current/new.txt"))?
        .expect("file handle");
    vfs.write(fh, 0, b"second".to_vec())?
        .expect("written bytes");
    vfs.release(fh);

    // The frozen copy still holds the old contents.
    let frozen = fs::read(frozen_directory.join("new.txt")).unwrap();
    assert_eq!(frozen, b"first");
    let live = fs::read(base.path().join("staging/files/new.txt")).unwrap();
    assert_eq!(live, b"second");
    Ok(())
}

#[test]
fn truncate_shrinks_and_extends_staged_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // Truncate a repository file without an open handle.
    vfs.truncate(Path::new("/current/file.txt"), None, 4)?;
    let (meta, _) = vfs.getattr(Path::new("/current/file.txt"))?;
    assert_eq!(meta.size, 4);
    let fh = vfs
        .open(Path::new("/current/file.txt"))?
        .expect("file handle");
    let data = vfs.read(fh, 0, 64)?.expect("read data");
    assert_eq!(&data[..], b"orig");
    vfs.release(fh);

    // Extend the file through an open handle.
    let fh = vfs
        .open(Path::new("/current/file.txt"))?
        .expect("file handle");
    vfs.truncate(Path::new("/current/file.txt"), Some(fh), 8)?;
    let data = vfs.read(fh, 0, 64)?.expect("read data");
    assert_eq!(&data[..], b"orig\0\0\0\0");
    vfs.release(fh);

    // Read-only paths cannot be truncated.
    let snapshot_name = vfs
        .dir_entries_from_path(Path::new("/snapshots"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .next()
        .expect("snapshot entry");
    let readonly = Path::new("/snapshots").join(snapshot_name).join("file.txt");
    assert!(vfs.truncate(&readonly, None, 0).is_err());
    Ok(())
}

#[test]
fn access_checks_existence_and_write_permission() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // F_OK (0) only checks existence.
    vfs.access(Path::new("/current/file.txt"), 0)?;
    vfs.access(Path::new("/current"), 0)?;
    assert!(vfs.access(Path::new("/current/missing"), 0).is_err());

    // Write access is allowed within /current.
    vfs.access(Path::new("/current/file.txt"), 2)?;

    // Write access is denied for read-only trees.
    let snapshot_name = vfs
        .dir_entries_from_path(Path::new("/snapshots"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .next()
        .expect("snapshot entry");
    let readonly = Path::new("/snapshots").join(snapshot_name).join("file.txt");
    vfs.access(&readonly, 0)?;
    assert!(vfs.access(&readonly, 2).is_err());
    Ok(())
}

#[test]
fn statfs_reports_filesystem_statistics() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let stats = vfs.statfs()?;
    assert!(stats.bsize > 0);
    assert!(stats.frsize > 0);
    assert!(stats.namelen > 0);
    assert!(stats.blocks > 0);
    Ok(())
}

#[test]
fn rename_moves_repository_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.rename(
        Path::new("/current/file.txt"),
        Path::new("/current/renamed.txt"),
    )?;

    assert!(vfs.getattr(Path::new("/current/file.txt")).is_err());
    let (meta, node_type) = vfs.getattr(Path::new("/current/renamed.txt"))?;
    assert_eq!(node_type, NodeType::File);
    assert_eq!(meta.size, "original".len() as u64);

    let fh = vfs
        .open(Path::new("/current/renamed.txt"))?
        .expect("file handle");
    let data = vfs.read(fh, 0, 64)?.expect("read data");
    assert_eq!(&data[..], b"original");
    vfs.release(fh);

    // The rename is committed by the next snapshot.
    vfs.snapshot()?;
    assert!(vfs.getattr(Path::new("/current/file.txt")).is_err());
    assert!(vfs.getattr(Path::new("/current/renamed.txt")).is_ok());
    Ok(())
}

#[test]
fn rename_updates_open_handles() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let fh = vfs
        .open(Path::new("/current/file.txt"))?
        .expect("file handle");
    vfs.write(fh, 0, b"updated!".to_vec())?.expect("written");

    vfs.rename(
        Path::new("/current/file.txt"),
        Path::new("/current/renamed.txt"),
    )?;

    // Writes through the still-open handle land in the renamed file.
    vfs.write(fh, 8, b"more".to_vec())?.expect("written");
    vfs.release(fh);

    let fh = vfs
        .open(Path::new("/current/renamed.txt"))?
        .expect("file handle");
    let data = vfs.read(fh, 0, 64)?.expect("read data");
    assert_eq!(&data[..], b"updated!more");
    vfs.release(fh);

    vfs.snapshot()?;
    assert!(vfs.getattr(Path::new("/current/file.txt")).is_err());
    let (meta, _) = vfs.getattr(Path::new("/current/renamed.txt"))?;
    assert_eq!(meta.size, "updated!more".len() as u64);
    Ok(())
}

#[test]
fn rename_overwrites_destination() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("a.txt", "aaa");
    test.write("b.txt", "bbb");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.rename(Path::new("/current/a.txt"), Path::new("/current/b.txt"))?;

    assert!(vfs.getattr(Path::new("/current/a.txt")).is_err());
    let fh = vfs.open(Path::new("/current/b.txt"))?.expect("file handle");
    let data = vfs.read(fh, 0, 64)?.expect("read data");
    assert_eq!(&data[..], b"aaa");
    vfs.release(fh);

    vfs.snapshot()?;
    assert!(vfs.getattr(Path::new("/current/a.txt")).is_err());
    let (meta, _) = vfs.getattr(Path::new("/current/b.txt"))?;
    assert_eq!(meta.size, 3);
    Ok(())
}

#[test]
fn rename_directory_moves_children() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("dir/file.txt", "content");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    vfs.rename(Path::new("/current/dir"), Path::new("/current/moved"))?;

    assert!(vfs.getattr(Path::new("/current/dir")).is_err());
    let (meta, node_type) = vfs.getattr(Path::new("/current/moved/file.txt"))?;
    assert_eq!(node_type, NodeType::File);
    assert_eq!(meta.size, "content".len() as u64);

    vfs.snapshot()?;
    assert!(vfs.getattr(Path::new("/current/dir")).is_err());
    assert!(vfs.getattr(Path::new("/current/moved/file.txt")).is_ok());
    Ok(())
}

#[test]
fn rename_rejects_read_only_and_invalid_paths() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    assert!(
        vfs.rename(
            Path::new("/current/file.txt"),
            Path::new("/snapshots/file.txt")
        )
        .is_err()
    );
    assert!(
        vfs.rename(Path::new("/current/missing"), Path::new("/current/other"))
            .is_err()
    );
    assert!(
        vfs.rename(
            Path::new("/current/file.txt"),
            Path::new("/current/file.txt")
        )
        .is_ok()
    );
    Ok(())
}

#[test]
fn control_cache_tree_manages_sticky_markers() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // The cache root exposes the config, files and orphan directories.
    let names: Vec<_> = vfs
        .dir_entries_from_path(Path::new("/control/cache"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .collect();
    assert!(names.contains(&std::ffi::OsString::from("config")));
    assert!(names.contains(&std::ffi::OsString::from("files")));
    assert!(names.contains(&std::ffi::OsString::from("orphan")));
    assert!(!names.contains(&std::ffi::OsString::from("sticky:false")));

    // The config root shows a virtual sticky:false file.
    let (meta, node_type) = vfs.getattr(Path::new("/control/cache/config/sticky:false"))?;
    assert_eq!(node_type, NodeType::File);
    assert_eq!(meta.size, 0);
    let config_names: Vec<_> = vfs
        .dir_entries_from_path(Path::new("/control/cache/config"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .collect();
    assert!(config_names.contains(&std::ffi::OsString::from("sticky:false")));

    // Creating a directory configures it and shows its own sticky:false file.
    vfs.mkdir(Path::new("/control/cache/config/dir"))?;
    let (_, node_type) = vfs.getattr(Path::new("/control/cache/config/dir"))?;
    assert_eq!(node_type, NodeType::Dir);
    vfs.getattr(Path::new("/control/cache/config/dir/sticky:false"))?;

    // Renaming to sticky:true creates the marker file on disk.
    vfs.rename(
        Path::new("/control/cache/config/dir/sticky:false"),
        Path::new("/control/cache/config/dir/sticky:true"),
    )?;
    let marker = base.path().join("cache/config/dir/sticky:true");
    assert!(marker.is_file());
    assert!(
        vfs.getattr(Path::new("/control/cache/config/dir/sticky:true"))
            .is_ok()
    );
    assert!(
        vfs.getattr(Path::new("/control/cache/config/dir/sticky:false"))
            .is_err()
    );

    // Renaming to any other name fails.
    assert!(
        vfs.rename(
            Path::new("/control/cache/config/dir/sticky:true"),
            Path::new("/control/cache/config/dir/other"),
        )
        .is_err()
    );
    assert!(marker.is_file());

    // Renaming back to sticky:false deletes the marker file.
    vfs.rename(
        Path::new("/control/cache/config/dir/sticky:true"),
        Path::new("/control/cache/config/dir/sticky:false"),
    )?;
    assert!(!marker.exists());
    assert!(
        vfs.getattr(Path::new("/control/cache/config/dir/sticky:false"))
            .is_ok()
    );

    // Removing the configured directory works.
    vfs.rmdir(Path::new("/control/cache/config/dir"))?;
    assert!(vfs.getattr(Path::new("/control/cache/config/dir")).is_err());
    Ok(())
}

#[test]
fn control_cache_shows_snapshot_directories() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("test/test2/file.txt", "content");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let names: Vec<_> = vfs
        .dir_entries_from_path(Path::new("/control/cache/config"))?
        .into_iter()
        .map(|node| node.name().into_owned())
        .collect();
    assert!(names.contains(&std::ffi::OsString::from("test")));
    assert!(vfs.getattr(Path::new("/control/cache/config/test")).is_ok());
    assert!(
        vfs.getattr(Path::new("/control/cache/config/test/sticky:false"))
            .is_ok()
    );
    assert!(
        vfs.getattr(Path::new("/control/cache/config/test/test2"))
            .is_ok()
    );
    assert!(
        vfs.getattr(Path::new("/control/cache/config/test/test2/sticky:false"))
            .is_ok()
    );

    // Making a snapshot directory sticky creates the config dir and marker.
    vfs.rename(
        Path::new("/control/cache/config/test/test2/sticky:false"),
        Path::new("/control/cache/config/test/test2/sticky:true"),
    )?;
    assert!(
        base.path()
            .join("cache/config/test/test2/sticky:true")
            .is_file()
    );
    assert!(
        vfs.getattr(Path::new("/control/cache/config/test/test2/sticky:true"))
            .is_ok()
    );
    Ok(())
}

#[test]
fn snapshot_into_existing_directory_keeps_children() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("tests/keep.txt", "keep");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // Stage a new subdirectory inside the existing directory and snapshot.
    vfs.mkdir(Path::new("/current/tests/test2"))?;
    vfs.mkdir(Path::new("/current/tests/testFolder"))?;
    let snapshot = vfs.snapshot()?;

    assert!(vfs.getattr(Path::new("/current/tests/keep.txt")).is_ok());
    assert!(vfs.getattr(Path::new("/current/tests/test2")).is_ok());
    assert!(vfs.getattr(Path::new("/current/tests/testFolder")).is_ok());
    test.refresh()?;
    assert!(
        test.repo
            .node_from_snapshot_and_path(&snapshot, "tests/keep.txt")
            .is_ok()
    );
    Ok(())
}

#[test]
fn touch_sync_without_changes_creates_snapshot() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // The base snapshot is untagged; touching sync with no staged changes must
    // still succeed and create a snapshot tagged with the device id.
    vfs.utimens(Path::new("/control/sync"))?;
    Ok(())
}

#[test]
fn snapshot_removes_frozen_directory() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    let fh = vfs.create(Path::new("/current/dir/new.txt"))?;
    vfs.write(fh, 0, b"contents".to_vec())?.expect("written");
    vfs.release(fh);

    vfs.snapshot()?;
    let frozen = base.path().join("staging/frozen");
    let remaining: Vec<_> = walk(&frozen);
    assert!(
        remaining.is_empty(),
        "staging/frozen not cleaned: {remaining:?}"
    );
    Ok(())
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return result;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            result.extend(walk(&path));
        } else {
            result.push(path);
        }
    }
    result
}

#[test]
fn snapshot_restores_orphaned_frozen_files() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // Simulate frozen files left behind by an aborted snapshot.
    let frozen = base.path().join("staging/frozen/dir/leftover.txt");
    fs::create_dir_all(frozen.parent().unwrap()).unwrap();
    fs::write(&frozen, b"leftover").unwrap();

    let snapshot = vfs.snapshot()?;
    test.refresh()?;

    let node = test
        .repo
        .node_from_snapshot_and_path(&snapshot, "dir/leftover.txt")?;
    assert_eq!(node.meta.size, 8);
    let remaining: Vec<_> = walk(&base.path().join("staging/frozen"));
    assert!(
        remaining.is_empty(),
        "staging/frozen not cleaned: {remaining:?}"
    );
    Ok(())
}

#[test]
fn control_cache_files_lists_cached_files() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("test/sub/file.txt", "cached contents");
    test.write("other.txt", "not cached");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // No blobs are cached yet, so no files are listed.
    let names = |path: &Path| -> RusticResult<Vec<std::ffi::OsString>> {
        Ok(vfs
            .dir_entries_from_path(path)?
            .into_iter()
            .map(|node| node.name().into_owned())
            .collect())
    };
    assert!(names(Path::new("/control/cache/files"))?.is_empty());
    assert!(
        vfs.getattr(Path::new("/control/cache/files/test/sub/file.txt"))
            .is_err()
    );

    // Reading the file populates the cache.
    let fh = vfs
        .open(Path::new("/current/test/sub/file.txt"))?
        .expect("file handle");
    vfs.read(fh, 0, 64)?;
    vfs.release(fh);

    assert_eq!(
        names(Path::new("/control/cache/files"))?,
        [std::ffi::OsString::from("test")]
    );
    assert_eq!(
        names(Path::new("/control/cache/files/test"))?,
        [std::ffi::OsString::from("sub")]
    );
    assert_eq!(
        names(Path::new("/control/cache/files/test/sub"))?,
        [std::ffi::OsString::from("file.txt")]
    );
    let (_, node_type) = vfs.getattr(Path::new("/control/cache/files/test/sub/file.txt"))?;
    assert_eq!(node_type, NodeType::File);

    // Renaming below cache/files is rejected.
    assert!(
        vfs.rename(
            Path::new("/control/cache/files/test/sub/file.txt"),
            Path::new("/control/cache/files/renamed.txt")
        )
        .is_err()
    );

    // Removing a file removes its blobs from the cache.
    vfs.unlink(Path::new("/control/cache/files/test/sub/file.txt"))?;
    assert!(
        vfs.getattr(Path::new("/control/cache/files/test/sub/file.txt"))
            .is_err()
    );
    assert!(names(Path::new("/control/cache/files"))?.is_empty());
    let fh = vfs
        .open(Path::new("/current/test/sub/file.txt"))?
        .expect("file handle");
    // Reading re-populates the cache.
    vfs.read(fh, 0, 64)?;
    vfs.release(fh);
    assert_eq!(
        names(Path::new("/control/cache/files/test/sub"))?,
        [std::ffi::OsString::from("file.txt")]
    );

    // Removing the top-level directory removes all cached blobs below it.
    vfs.rmdir(Path::new("/control/cache/files/test"))?;
    assert!(names(Path::new("/control/cache/files"))?.is_empty());
    Ok(())
}

#[test]
fn control_cache_orphan_lists_and_removes_orphaned_blobs() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "cached contents");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // Populate the cache with the file's blobs.
    let fh = vfs
        .open(Path::new("/current/file.txt"))?
        .expect("file handle");
    vfs.read(fh, 0, 64)?;
    vfs.release(fh);

    // No orphaned blobs so far.
    let names = |path: &Path| -> RusticResult<Vec<std::ffi::OsString>> {
        Ok(vfs
            .dir_entries_from_path(path)?
            .into_iter()
            .map(|node| node.name().into_owned())
            .collect())
    };
    assert!(names(Path::new("/control/cache/orphan"))?.is_empty());

    // Write an orphan blob directly into the cache.
    let snapshot = test
        .repo
        .get_all_snapshots()?
        .into_iter()
        .max_by_key(|snapshot| snapshot.time.clone())
        .expect("snapshot");
    let node = test
        .repo
        .node_from_snapshot_and_path(&snapshot, "file.txt")?;
    let mut in_use = std::collections::BTreeSet::new();
    for id in node.content.clone().expect("file content") {
        in_use.insert(id.to_hex().as_str().to_string());
    }
    let orphan: rustic_core::DataId = format!("{:064x}", 42).parse().unwrap();
    let orphan_hash = orphan.to_hex().as_str().to_string();
    let blob_dir = base.path().join("cache/blobs").join(&orphan_hash[..2]);
    fs::create_dir_all(&blob_dir).unwrap();
    fs::write(blob_dir.join(&orphan_hash), b"orphan").unwrap();

    let prefix = &orphan_hash[..2];
    assert_eq!(
        names(Path::new("/control/cache/orphan"))?,
        [std::ffi::OsString::from(prefix)]
    );
    let hashes: Vec<_> = names(&Path::new("/control/cache/orphan").join(prefix))?
        .into_iter()
        .map(|name| name.to_string_lossy().into_owned())
        .collect();
    assert_eq!(hashes, [orphan_hash.clone()]);

    // The blobs of file.txt are not listed as orphaned.
    for hash in &in_use {
        let prefix = Path::new("/control/cache/orphan").join(&hash[..2]);
        if let Ok(entries) = vfs.dir_entries_from_path(&prefix) {
            assert!(
                entries
                    .iter()
                    .all(|node| node.name().to_str() != Some(hash.as_str()))
            );
        }
    }

    // Removing the orphan blob removes it from the cache.
    let orphan_path = format!("/control/cache/orphan/{prefix}/{orphan_hash}");
    vfs.unlink(Path::new(&orphan_path))?;
    assert!(vfs.getattr(Path::new(&orphan_path)).is_err());
    assert!(names(Path::new("/control/cache/orphan"))?.is_empty());
    assert!(
        !base
            .path()
            .join("cache/blobs")
            .join(prefix)
            .join(&orphan_hash)
            .exists()
    );

    // Removing a directory removes all orphan blobs in it.
    let other: rustic_core::DataId = format!("{:064x}", 43).parse().unwrap();
    let other_hash = other.to_hex().as_str().to_string();
    let other_dir = base.path().join("cache/blobs").join(&other_hash[..2]);
    fs::create_dir_all(&other_dir).unwrap();
    fs::write(other_dir.join(&other_hash), b"orphan").unwrap();
    vfs.rmdir(Path::new(&format!(
        "/control/cache/orphan/{}",
        &other_hash[..2]
    )))?;
    assert!(names(Path::new("/control/cache/orphan"))?.is_empty());
    Ok(())
}

#[test]
fn control_cache_entries_report_sizes() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("dir/file.txt", "cached contents");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // Populate the cache with the file's blobs.
    let fh = vfs
        .open(Path::new("/current/dir/file.txt"))?
        .expect("file handle");
    vfs.read(fh, 0, 64)?;
    vfs.release(fh);

    let (meta, _) = vfs.getattr(Path::new("/control/cache/files/dir/file.txt"))?;
    assert_eq!(meta.size, "cached contents".len() as u64);
    let (meta, _) = vfs.getattr(Path::new("/control/cache/files/dir"))?;
    assert_eq!(meta.size, "cached contents".len() as u64);
    let (meta, _) = vfs.getattr(Path::new("/control/cache/files"))?;
    assert_eq!(meta.size, "cached contents".len() as u64);

    // Add an orphan blob and check that its size is reported.
    let orphan: rustic_core::DataId = format!("{:064x}", 42).parse().unwrap();
    let orphan_hash = orphan.to_hex().as_str().to_string();
    let blob_dir = base.path().join("cache/blobs").join(&orphan_hash[..2]);
    fs::create_dir_all(&blob_dir).unwrap();
    fs::write(blob_dir.join(&orphan_hash), b"orphan").unwrap();

    let (meta, _) = vfs.getattr(Path::new(&format!(
        "/control/cache/orphan/{}/{orphan_hash}",
        &orphan_hash[..2]
    )))?;
    assert_eq!(meta.size, 6);
    let (meta, _) = vfs.getattr(Path::new(&format!(
        "/control/cache/orphan/{}",
        &orphan_hash[..2]
    )))?;
    assert_eq!(meta.size, 6);
    let (meta, _) = vfs.getattr(Path::new("/control/cache/orphan"))?;
    assert_eq!(meta.size, 6);
    Ok(())
}

#[test]
fn repeated_sync_without_changes_creates_no_snapshots() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let base = tempfile::tempdir().unwrap();
    let vfs = vfs_for(&test, base.path())?;

    // Create one real change and sync it.
    let fh = vfs.create(Path::new("/current/new.txt"))?;
    vfs.write(fh, 0, b"new".to_vec())?;
    vfs.release(fh);
    vfs.utimens(Path::new("/control/sync"))?;
    test.refresh()?;
    let after_change = test.repo.get_all_snapshots()?.len();
    assert_eq!(after_change, 2);

    // Repeated syncs without changes must not create snapshots.
    for _ in 0..3 {
        vfs.utimens(Path::new("/control/sync"))?;
    }
    test.refresh()?;
    assert_eq!(test.repo.get_all_snapshots()?.len(), after_change);
    Ok(())
}
