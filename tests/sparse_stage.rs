use std::{
    fs,
    path::{Path, PathBuf},
    str::FromStr,
};

use restic_shared_fs::{SparseStage, cache::Cache};
use rustic_backend::BackendOptions;
use rustic_core::{
    BackupOptions, ConfigOptions, Credentials, IndexedFullStatus, KeyOptions, LsOptions, PathList,
    Repository, RepositoryBackends, RepositoryOptions, RusticResult, SnapshotOptions,
    repofile::{MasterKey, SnapshotFile},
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

    fn snapshot(&mut self) -> RusticResult<SnapshotFile> {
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

    fn node(&self, snapshot: &SnapshotFile, path: &str) -> Option<rustic_core::repofile::Node> {
        let root = self.repo.node_from_snapshot_and_path(snapshot, "").unwrap();

        self.repo
            .ls(&root, &LsOptions::default())
            .unwrap()
            .filter_map(Result::ok)
            .find_map(|(candidate, node)| (candidate.ends_with(Path::new(path))).then_some(node))
    }

    fn contents(&self, snapshot: &SnapshotFile, path: &str) -> RusticResult<String> {
        let node = self
            .node(snapshot, path)
            .expect("file missing from snapshot");
        let mut contents = Vec::new();
        self.repo.dump(&node, &mut contents)?;
        Ok(String::from_utf8(contents).unwrap())
    }
}

#[test]
fn add_after_remove_restores_the_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    let existing = test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), "main")?;

    stage.remove("file.txt")?;
    let replacement = staging.path().join("replacement.txt");
    fs::write(&replacement, "replacement").unwrap();
    stage.add("file.txt", &replacement)?;

    let cache = Cache::new(staging.path().join("cache"))?;
    let frozen = staging.path().join("frozen");
    let committed = stage
        .commit(
            &test.repo,
            &stage.files_directory(),
            &frozen,
            &cache,
            &existing,
            true,
        )?
        .unwrap();
    test.refresh()?;
    assert_eq!(test.contents(&committed, "file.txt")?, "replacement");
    Ok(())
}

#[test]
fn rejects_absolute_and_parent_paths() -> RusticResult<()> {
    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), "main")?;
    let source = staging.path().join("source.txt");
    fs::write(&source, "x").unwrap();

    assert!(stage.add("/absolute.txt", &source).is_err());
    assert!(stage.add("../escape.txt", &source).is_err());
    assert!(stage.remove("a/../../escape.txt").is_err());
    Ok(())
}

#[test]
fn commit_adds_empty_directories() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("keep.txt", "keep");
    let base = test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), "main")?;

    stage.add_directory("emptyDir")?;
    stage.add_directory("dir/emptyDir")?;

    let cache = Cache::new(staging.path().join("cache"))?;
    let frozen = staging.path().join("frozen");
    let committed = stage
        .commit(
            &test.repo,
            &stage.files_directory(),
            &frozen,
            &cache,
            &base,
            true,
        )?
        .unwrap();
    test.refresh()?;

    let root = test
        .repo
        .node_from_snapshot_and_path(&committed, "")
        .unwrap();
    let tree = test.repo.get_tree(&root.subtree.unwrap()).unwrap();
    for n in &tree.nodes {
        eprintln!(
            "RAW {:?} dir={} subtree={:?}",
            n.name,
            n.is_dir(),
            n.subtree
        );
    }
    let empty = test.node(&committed, "emptyDir").expect("emptyDir missing");
    assert!(empty.is_dir());
    let nested = test
        .node(&committed, "dir/emptyDir")
        .expect("dir/emptyDir missing");
    assert!(nested.is_dir());
    let parent = test.node(&committed, "dir").expect("dir missing");
    assert!(parent.is_dir());
    assert_eq!(test.contents(&committed, "keep.txt")?, "keep");

    // The base snapshot is untouched.
    assert!(test.node(&base, "emptyDir").is_none());
    assert!(test.node(&base, "dir").is_none());

    test.repo
        .check_with_trees(rustic_core::CheckOptions::default(), vec![committed.tree])?;
    Ok(())
}

#[test]
fn commit_clears_staged_entries() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    let base = test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), "main")?;

    let added = staging.path().join("added.txt");
    fs::write(&added, "added").unwrap();
    stage.add("added.txt", &added)?;
    stage.add_directory("emptyDir")?;
    stage.remove("file.txt")?;
    stage.freeze_deleted()?;

    let cache = Cache::new(staging.path().join("cache"))?;
    let frozen = staging.path().join("frozen");
    let committed = stage
        .commit(
            &test.repo,
            &stage.files_directory(),
            &frozen,
            &cache,
            &base,
            true,
        )?
        .unwrap();
    test.refresh()?;

    assert_eq!(test.contents(&committed, "added.txt")?, "added");
    assert!(test.node(&committed, "emptyDir").is_some());
    assert!(test.node(&committed, "file.txt").is_none());

    assert!(!stage.files_directory().join("added.txt").exists());
    assert!(!stage.files_directory().join("emptyDir").exists());
    assert!(!stage.frozen_deleted_directory().join("file.txt").exists());
    Ok(())
}

#[test]
fn commit_keeps_deletions_made_during_upload() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.write("other.txt", "other");
    let base = test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), "main")?;

    // A deletion which is part of the snapshot being committed.
    stage.remove("file.txt")?;
    stage.freeze_deleted()?;

    // A deletion arriving while the upload is running.
    stage.remove("other.txt")?;

    let cache = Cache::new(staging.path().join("cache"))?;
    let frozen = staging.path().join("frozen");
    let committed = stage
        .commit(
            &test.repo,
            &stage.files_directory(),
            &frozen,
            &cache,
            &base,
            true,
        )?
        .unwrap();
    test.refresh()?;

    assert!(test.node(&committed, "file.txt").is_none());
    assert!(test.node(&committed, "other.txt").is_some());
    assert!(stage.is_deleted(Path::new("other.txt")));
    assert!(!stage.is_deleted(Path::new("file.txt")));
    Ok(())
}

#[test]
fn commit_keeps_frozen_files() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    let base = test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), "main")?;

    let added = staging.path().join("added.txt");
    fs::write(&added, "added").unwrap();
    stage.add("added.txt", &added)?;
    let frozen = staging.path().join("frozen");
    fs::create_dir_all(&frozen).unwrap();
    fs::rename(
        stage.files_directory().join("added.txt"),
        frozen.join("added.txt"),
    )
    .unwrap();

    let cache = Cache::new(staging.path().join("cache"))?;
    let committed = stage
        .commit(
            &test.repo,
            &stage.files_directory(),
            &frozen,
            &cache,
            &base,
            true,
        )?
        .unwrap();
    test.refresh()?;

    assert_eq!(test.contents(&committed, "added.txt")?, "added");
    assert!(frozen.join("added.txt").exists());
    Ok(())
}

#[test]
fn commit_tags_snapshot_with_device_and_parents() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    let base = test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), "main")?;
    let id = stage.id().to_string();

    let added = staging.path().join("added.txt");
    fs::write(&added, "added").unwrap();
    stage.add("added.txt", &added)?;

    let cache = Cache::new(staging.path().join("cache"))?;
    let frozen = staging.path().join("frozen");
    let committed = stage
        .commit(
            &test.repo,
            &stage.files_directory(),
            &frozen,
            &cache,
            &base,
            true,
        )?
        .unwrap();
    test.refresh()?;

    let stored = test
        .repo
        .get_snapshot_from_str(&committed.id.to_string(), |_| true)?;
    assert!(stored.tags.contains(&format!("device:{id}")));
    assert!(stored.parents.contains(&base.id));
    Ok(())
}

#[test]
fn commit_prefers_frozen_files_and_fills_cache() -> RusticResult<()> {
    use restic_shared_fs::cache::Cache;

    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    let base = test.snapshot()?;

    let dir = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(dir.path().join("staging"), "main")?;
    let cache = Cache::new(dir.path().join("cache"))?;
    let frozen = dir.path().join("frozen");

    // Stage a modified file.
    let source = dir.path().join("new.txt");
    fs::write(&source, "modified contents").unwrap();
    stage.add("file.txt", &source)?;
    let live = stage.files_directory().join("file.txt");

    // Freeze it: move it out of the live directory.
    fs::create_dir_all(&frozen).unwrap();
    fs::rename(&live, frozen.join("file.txt")).unwrap();
    assert!(!live.exists());

    let snapshot = stage
        .commit(
            &test.repo,
            &stage.files_directory(),
            &frozen,
            &cache,
            &base,
            true,
        )?
        .unwrap();
    test.refresh()?;

    assert_eq!(test.contents(&snapshot, "file.txt")?, "modified contents");
    assert_ne!(snapshot.tree, base.tree);

    // The just-uploaded content is now served from the cache.
    let node = test.node(&snapshot, "file.txt").unwrap();
    let content = node.content.expect("file content");
    for id in content {
        assert!(
            cache.read_blob(&id)?.is_some(),
            "uploaded blob {id} missing from cache"
        );
    }
    Ok(())
}

#[test]
fn unfreeze_splits_frozen_file_into_own_cache() -> RusticResult<()> {
    use restic_shared_fs::{cache::Cache, vfs_file::VFSFile};

    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    let base = test.snapshot()?;

    let dir = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(dir.path().join("staging"), "main")?;
    let frozen_dir = dir.path().join("frozen");
    fs::create_dir_all(&frozen_dir).unwrap();
    let upload_cache = Cache::new(dir.path().join("cache"))?;

    // Stage, write and freeze a file, mimicking an upload in progress.
    let content = "freshly uploaded contents";
    let source = dir.path().join("source.txt");
    fs::write(&source, content).unwrap();
    stage.add("file.txt", &source)?;

    let node = test.node(&base, "file.txt").expect("base node");
    let file = VFSFile::new(&test.repo, "file.txt", &node)?;
    file.write_file_at(&test.repo, &upload_cache, &stage, &frozen_dir, 0, content.as_bytes())?;
    file.freeze(&stage, &frozen_dir)?;

    // Upload the frozen file, which also fills the cache.
    let snapshot = stage
        .commit(
            &test.repo,
            &stage.files_directory(),
            &frozen_dir,
            &upload_cache,
            &base,
            true,
        )?
        .unwrap();
    test.refresh()?;

    // Use a *fresh*, empty cache to prove unfreeze fills it from the frozen file.
    let cache = Cache::new(dir.path().join("cache2"))?;
    let committed = test.node(&snapshot, "file.txt").expect("committed node");
    file.unfreeze(&test.repo, &cache, &stage, &frozen_dir, Some(&committed))?;

    assert!(!frozen_dir.join("file.txt").exists());
    let data = file.read_file_at(&test.repo, &cache, &frozen_dir, 0, content.len())?;
    assert_eq!(&data[..], content.as_bytes());
    Ok(())
}

#[test]
fn cache_cleanup_evicts_least_recently_used_blobs() -> RusticResult<()> {
    use restic_shared_fs::cache::Cache;
    use std::time::{Duration, SystemTime};

    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::with_max_size(dir.path().join("cache"), 10)?;

    let ids: Vec<rustic_core::DataId> = (0..3)
        .map(|i| format!("{i:064x}").parse().expect("valid data id"))
        .collect();
    for (i, id) in ids.iter().enumerate() {
        cache.write_blob(id, &[i as u8; 4])?;
    }

    // Make the access order explicit: blob 0 is oldest, blob 2 newest.
    let now = SystemTime::now();
    for (i, id) in ids.iter().enumerate() {
        let blob = cache
            .blobs_directory()
            .join(id.to_hex().as_str()[..2].to_string())
            .join(id.to_hex().as_str());
        let file = fs::File::options().write(true).open(&blob).unwrap();
        file.set_modified(now - Duration::from_secs(100 - i as u64 * 10))
            .unwrap();
    }

    // Reading blob 0 marks it as recently used.
    assert!(cache.read_blob(&ids[0])?.is_some());

    cache.cleanup(&std::collections::BTreeSet::new())?;

    // Total size is 12 bytes, max is 10: the least recently used blob (1) is evicted.
    assert!(cache.read_blob(&ids[0])?.is_some());
    assert!(cache.read_blob(&ids[1])?.is_none());
    assert!(cache.read_blob(&ids[2])?.is_some());
    Ok(())
}

#[test]
fn cache_clean_orphaned_removes_blobs_not_in_snapshot() -> RusticResult<()> {
    use restic_shared_fs::cache::Cache;

    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    let snapshot = test.snapshot()?;

    let dir = tempfile::tempdir().unwrap();
    let cache = Cache::new(dir.path().join("cache"))?;

    let node = test.node(&snapshot, "file.txt").expect("file node");
    let content = node.content.expect("file content");
    for id in &content {
        cache.write_blob(id, b"cached")?;
    }
    let orphan: rustic_core::DataId = format!("{:064x}", 42).parse().unwrap();
    cache.write_blob(&orphan, b"orphan")?;

    let tree = test.repo.get_tree(&snapshot.tree)?;
    cache.clean_orphaned(&test.repo, &tree)?;

    for id in &content {
        assert!(cache.read_blob(id)?.is_some());
    }
    assert!(cache.read_blob(&orphan)?.is_none());
    Ok(())
}
