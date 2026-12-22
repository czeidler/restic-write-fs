use std::{
    fs,
    path::{Path, PathBuf},
    str::FromStr,
};

use restic_shared_fs::{cache::Cache, SparseStage};
use rustic_backend::BackendOptions;
use rustic_core::{
    repofile::{MasterKey, SnapshotFile},
    BackupOptions, ConfigOptions, Credentials, IndexedFullStatus, KeyOptions, LsOptions, PathList,
    Repository, RepositoryBackends, RepositoryOptions, RusticResult, SnapshotOptions,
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
fn commit_adds_modifies_and_deletes_files() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("keep.txt", "keep");
    test.write("modify.txt", "before");
    test.write("delete.txt", "delete me");
    test.write("dir/nested.txt", "nested");
    let base = test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), &test.repo)?;

    let added = staging.path().join("added.txt");
    fs::write(&added, "added contents").unwrap();
    stage.add("added.txt", &added)?;

    let modified = staging.path().join("modified.txt");
    fs::write(&modified, "after").unwrap();
    stage.add("modify.txt", &modified)?;

    stage.remove("delete.txt")?;
    stage.remove("dir")?;
    stage.add_directory("dir2/subdir")?;

    // Staged contents are readable before committing.
    assert_eq!(stage.read(&test.repo, "added.txt")?, b"added contents");
    assert_eq!(stage.read(&test.repo, "modify.txt")?, b"after");
    assert_eq!(stage.read(&test.repo, "keep.txt")?, b"keep");

    let cache = Cache::new(staging.path().join("cache"))?;
    let frozen = staging.path().join("frozen");
    let committed = stage.commit(&test.repo, &stage.files_directory(), &frozen, &cache)?;
    test.refresh()?;

    assert_eq!(test.contents(&committed, "added.txt")?, "added contents");
    assert_eq!(test.contents(&committed, "modify.txt")?, "after");
    assert_eq!(test.contents(&committed, "keep.txt")?, "keep");
    assert!(test.node(&committed, "delete.txt").is_none());
    assert!(test.node(&committed, "dir").is_none());
    assert!(test.node(&committed, "dir/nested.txt").is_none());
    assert!(test.node(&committed, "dir2/subdir").unwrap().is_dir());

    // The base snapshot is untouched.
    assert_eq!(test.contents(&base, "modify.txt")?, "before");
    assert!(test.node(&base, "delete.txt").is_some());

    // The new snapshot is stored in the repository and passes a check.
    let stored = test
        .repo
        .get_snapshot_from_str(&committed.id.to_string(), |_| true)?;
    assert_eq!(stored.tree, committed.tree);
    test.repo
        .check_with_trees(rustic_core::CheckOptions::default(), vec![committed.tree])?;
    Ok(())
}

#[test]
fn add_after_remove_restores_the_file() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), &test.repo)?;

    stage.remove("file.txt")?;
    let replacement = staging.path().join("replacement.txt");
    fs::write(&replacement, "replacement").unwrap();
    stage.add("file.txt", &replacement)?;

    let cache = Cache::new(staging.path().join("cache"))?;
    let frozen = staging.path().join("frozen");
    let committed = stage.commit(&test.repo, &stage.files_directory(), &frozen, &cache)?;
    test.refresh()?;
    assert_eq!(test.contents(&committed, "file.txt")?, "replacement");
    Ok(())
}

#[test]
fn rejects_absolute_and_parent_paths() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), &test.repo)?;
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
    let stage = SparseStage::new(staging.path(), &test.repo)?;

    stage.add_directory("emptyDir")?;
    stage.add_directory("dir/emptyDir")?;

    let cache = Cache::new(staging.path().join("cache"))?;
    let frozen = staging.path().join("frozen");
    let committed = stage.commit(&test.repo, &stage.files_directory(), &frozen, &cache)?;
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
fn staging_id_is_persisted_in_manifest() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), &test.repo)?;
    let id = stage.id().to_string();
    assert!(!id.is_empty());

    let manifest = staging.path().join("manifest.json");
    assert!(manifest.is_file());
    let contents = fs::read_to_string(&manifest).unwrap();
    assert!(contents.contains(&id));

    // Reopening the staging directory reuses the stored id.
    let reopened = SparseStage::new(staging.path(), &test.repo)?;
    assert_eq!(reopened.id(), id);

    // A different staging directory gets a different id.
    let other = tempfile::tempdir().unwrap();
    let other_stage = SparseStage::new(other.path(), &test.repo)?;
    assert_ne!(other_stage.id(), id);
    Ok(())
}

#[test]
fn commit_tags_snapshot_with_device_and_parents() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    let base = test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), &test.repo)?;
    let id = stage.id().to_string();

    let added = staging.path().join("added.txt");
    fs::write(&added, "added").unwrap();
    stage.add("added.txt", &added)?;

    let cache = Cache::new(staging.path().join("cache"))?;
    let frozen = staging.path().join("frozen");
    let committed = stage.commit(&test.repo, &stage.files_directory(), &frozen, &cache)?;
    test.refresh()?;

    let stored = test
        .repo
        .get_snapshot_from_str(&committed.id.to_string(), |_| true)?;
    assert!(stored.tags.contains(&format!("device:{id}")));
    assert!(stored.tags.contains(&format!("parents:{}", base.id)));
    Ok(())
}

#[test]
fn new_selects_latest_snapshot_tagged_with_staging_id() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    test.snapshot()?;

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), &test.repo)?;
    let id = stage.id().to_string();

    let added = staging.path().join("added.txt");
    fs::write(&added, "added").unwrap();
    stage.add("added.txt", &added)?;
    let cache = Cache::new(staging.path().join("cache"))?;
    let frozen = staging.path().join("frozen");
    let committed = stage.commit(&test.repo, &stage.files_directory(), &frozen, &cache)?;
    test.refresh()?;

    // A newer, untagged snapshot must not be picked over the tagged one.
    test.write("file.txt", "newer");
    let newer = test.snapshot()?;
    assert!(newer.time >= committed.time);

    let reopened = SparseStage::new(staging.path(), &test.repo)?;
    assert_eq!(reopened.id(), id);
    assert_eq!(reopened.snapshot().id, committed.id);
    Ok(())
}

#[test]
fn new_falls_back_to_latest_snapshot_without_matching_tag() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "first");
    let first = test.snapshot()?;
    test.write("file.txt", "second");
    let second = test.snapshot()?;
    assert!(second.time >= first.time);

    let staging = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(staging.path(), &test.repo)?;
    assert_eq!(stage.snapshot().id, second.id);
    Ok(())
}

#[test]
fn commit_prefers_frozen_files_and_fills_cache() -> RusticResult<()> {
    use restic_shared_fs::cache::Cache;

    let mut test = TestRepo::new()?;
    test.write("file.txt", "original");
    let base = test.snapshot()?;

    let dir = tempfile::tempdir().unwrap();
    let stage = SparseStage::new(dir.path().join("staging"), &test.repo)?;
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

    let snapshot = stage.commit(&test.repo, &stage.files_directory(), &frozen, &cache)?;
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
    let stage = SparseStage::new(dir.path().join("staging"), &test.repo)?;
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
    file.write_file_at(&test.repo, &upload_cache, &stage, 0, content.as_bytes())?;
    file.freeze(&stage, &frozen_dir)?;

    // Upload the frozen file, which also fills the cache.
    let snapshot = stage.commit(&test.repo, &stage.files_directory(), &frozen_dir, &upload_cache)?;
    test.refresh()?;

    // Use a *fresh*, empty cache to prove unfreeze fills it from the frozen file.
    let cache = Cache::new(dir.path().join("cache2"))?;
    let committed = test.node(&snapshot, "file.txt").expect("committed node");
    file.unfreeze(&test.repo, &cache, &stage, &frozen_dir, Some(&committed))?;

    assert!(!frozen_dir.join("file.txt").exists());
    let data = file.read_file_at(&test.repo, &cache, 0, content.len())?;
    assert_eq!(&data[..], content.as_bytes());
    Ok(())
}
