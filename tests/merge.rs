use std::{
    fs,
    path::{Path, PathBuf},
    str::FromStr,
    time::Duration,
};

use restic_shared_fs::{find_common_ancestor, merge, merge_branches};
use rustic_backend::BackendOptions;
use rustic_core::{
    jiff::Zoned,
    repofile::{MasterKey, SnapshotFile},
    BackupOptions, ConfigOptions, Credentials, IndexedFullStatus, KeyOptions, LocalDestination,
    LsOptions, PathList, Repository, RepositoryBackends, RepositoryOptions, RestoreOptions,
    RusticResult, SnapshotOptions,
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

    fn snapshot_at(&self, source: &Path, time_offset: u64) -> RusticResult<SnapshotFile> {
        let snapshot = SnapshotOptions::default()
            .time(Zoned::now() - Duration::from_hours(1) + Duration::from_secs(time_offset))
            .to_snapshot()?;
        self.repo.backup(
            &BackupOptions::default()
                .parent_opts(rustic_core::ParentOptions::default().force(true))
                .as_path(PathBuf::from_str("/").unwrap()),
            &PathList::from_string(source.to_str().unwrap())?,
            snapshot,
        )
    }

    fn snapshot(&mut self, time_offset: u64) -> RusticResult<SnapshotFile> {
        let snapshot = self.snapshot_at(self.source.path(), time_offset)?;
        self.refresh()?;
        Ok(snapshot)
    }

    fn tagged_snapshot(
        &mut self,
        time_offset: u64,
        tags: &[&str],
    ) -> RusticResult<SnapshotFile> {
        let mut options = SnapshotOptions::default()
            .time(Zoned::now() - Duration::from_hours(1) + Duration::from_secs(time_offset));
        for tag in tags {
            options = options.add_tags(tag)?;
        }
        let snapshot = options.to_snapshot()?;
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

    fn remove(&self, name: &str) {
        let path = self.source.path().join(name);
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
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

    fn main_head(&self, tree: rustic_core::TreeId) -> SnapshotFile {
        self.repo
            .get_matching_snapshots(|snapshot| {
                snapshot.tree == tree && snapshot.tags.contains("device:main")
            })
            .unwrap()
            .into_iter()
            .max_by_key(|snapshot| snapshot.time.clone())
            .expect("merged snapshot missing")
    }

    fn restore(&self, snapshot: &SnapshotFile, destination: &Path) -> RusticResult<()> {
        let root = self.repo.node_from_snapshot_and_path(snapshot, "")?;
        let nodes = self.repo.ls(&root, &LsOptions::default())?;
        let options = RestoreOptions::default().no_ownership(true);
        let destination = LocalDestination::new(destination.to_str().unwrap(), true, false)?;
        let plan = self
            .repo
            .prepare_restore(&options, nodes.clone(), &destination, false)?;
        self.repo.restore(plan, &options, nodes, &destination)
    }
}

#[test]
fn merges_two_snapshots() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("shared.txt", "ours");
    test.write("ours.txt", "added by ours");
    let ours = test.snapshot(1)?;
    test.write("shared.txt", "theirs");
    test.write("theirs.txt", "added by theirs");
    let theirs = test.snapshot(2)?;

    let merged = merge(&test.repo, ours, theirs, None)?;
    test.refresh()?;
    assert_eq!(test.contents(&merged, "shared.txt")?, "theirs");
    assert_eq!(test.contents(&merged, "ours.txt")?, "added by ours");
    assert_eq!(test.contents(&merged, "theirs.txt")?, "added by theirs");
    Ok(())
}

#[test]
fn three_way_merge_covers_additions_deletions_and_updates() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("deleted-by-ours.txt", "base");
    test.write("deleted-by-theirs.txt", "base");
    test.write("updated-by-ours.txt", "base");
    test.write("updated-by-theirs.txt", "base");
    test.write("conflict.txt", "base");
    test.write("unchanged.txt", "base");
    let base = test.snapshot(0)?;

    test.remove("deleted-by-ours.txt");
    test.write("updated-by-ours.txt", "ours update");
    test.write("conflict.txt", "ours conflict");
    test.write("ours-added.txt", "ours addition");
    let ours = test.snapshot(1)?;
    let unchanged = test.node(&ours, "unchanged.txt").unwrap();

    // Create theirs independently so recreating base files does not alter their metadata.
    let their_source = tempfile::tempdir().unwrap();
    test.restore(&base, their_source.path())?;
    let their_root = their_source.path();
    fs::remove_file(their_root.join("deleted-by-theirs.txt")).unwrap();
    fs::write(their_root.join("updated-by-theirs.txt"), "theirs update").unwrap();
    fs::write(their_root.join("conflict.txt"), "theirs conflict").unwrap();
    fs::write(their_root.join("theirs-added.txt"), "theirs addition").unwrap();
    let theirs = test.snapshot_at(&their_root, 2)?;
    test.refresh()?;

    let merged = merge(&test.repo, ours, theirs, Some(base.clone()))?;
    test.refresh()?;
    assert!(test.node(&merged, "deleted-by-ours.txt").is_none());
    assert!(test.node(&merged, "deleted-by-theirs.txt").is_none());
    assert_eq!(
        test.contents(&merged, "updated-by-ours.txt")?,
        "ours update"
    );
    assert_eq!(
        test.contents(&merged, "updated-by-theirs.txt")?,
        "theirs update"
    );
    assert_eq!(test.contents(&merged, "conflict.txt")?, "theirs conflict");
    assert_eq!(test.contents(&merged, "unchanged.txt")?, "base");
    let merged_unchanged = test.node(&merged, "unchanged.txt").unwrap();
    assert_eq!(merged_unchanged.content, unchanged.content);
    assert_eq!(merged_unchanged.meta.mode, unchanged.meta.mode);
    assert_eq!(merged_unchanged.meta.mtime, unchanged.meta.mtime);
    assert_eq!(merged_unchanged.meta.uid, unchanged.meta.uid);
    assert_eq!(merged_unchanged.meta.gid, unchanged.meta.gid);
    assert_eq!(test.contents(&merged, "ours-added.txt")?, "ours addition");
    assert_eq!(
        test.contents(&merged, "theirs-added.txt")?,
        "theirs addition"
    );

    let restored = tempfile::tempdir().unwrap();
    test.restore(&merged, restored.path())?;
    assert!(!restored.path().join("deleted-by-ours.txt").exists());
    assert_eq!(
        fs::read_to_string(restored.path().join("conflict.txt")).unwrap(),
        "theirs conflict"
    );
    Ok(())
}

#[test]
fn three_way_merge_reuses_nested_subtrees_and_symlinks() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("keep/nested/file.txt", "unchanged");
    test.write("remove/file.txt", "deleted");
    test.write("updated.txt", "base");
    #[cfg(unix)]
    std::os::unix::fs::symlink("keep/nested/file.txt", test.source.path().join("link")).unwrap();
    let base = test.snapshot(0)?;
    let kept = test.node(&base, "keep").unwrap();
    let unchanged = test.node(&base, "keep/nested/file.txt").unwrap();

    test.remove("remove");
    test.write("updated.txt", "ours");
    let ours = test.snapshot(1)?;
    let theirs = test.snapshot(2)?;

    let merged = merge(&test.repo, ours, theirs, Some(base))?;
    test.refresh()?;
    assert_eq!(test.node(&merged, "keep").unwrap().subtree, kept.subtree);
    assert_eq!(
        test.node(&merged, "keep/nested/file.txt").unwrap().content,
        unchanged.content
    );
    assert!(test.node(&merged, "remove").is_none());
    assert_eq!(test.contents(&merged, "updated.txt")?, "ours");
    #[cfg(unix)]
    assert!(matches!(
        test.node(&merged, "link").unwrap().node_type,
        rustic_core::repofile::NodeType::Symlink { .. }
    ));
    test.repo
        .check_with_trees(rustic_core::CheckOptions::default(), vec![merged.tree])?;
    Ok(())
}

#[test]
fn finds_common_ancestor_across_devices() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "base");

    let base = test.tagged_snapshot(0, &["device:alpha"])?;
    let ours = test.tagged_snapshot(
        10,
        &["device:alpha", &format!("parents:{}", base.id)],
    )?;
    let theirs = test.tagged_snapshot(
        20,
        &["device:beta", &format!("parents:{}", base.id)],
    )?;

    let ancestor = find_common_ancestor(&test.repo, &ours, &theirs)?;
    assert_eq!(ancestor.map(|snapshot| snapshot.id), Some(base.id));
    Ok(())
}

#[test]
fn common_ancestor_prefers_newest_matching_snapshot() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "base");

    let first = test.tagged_snapshot(0, &["device:alpha"])?;
    let second = test.tagged_snapshot(
        10,
        &["device:alpha", &format!("parents:{}", first.id)],
    )?;
    // `theirs` lists both alpha snapshots as parents; the newest one wins.
    let theirs = test.tagged_snapshot(
        20,
        &[
            "device:beta",
            &format!("parents:{}#{}", first.id, second.id),
        ],
    )?;

    let ancestor = find_common_ancestor(&test.repo, &second, &theirs)?;
    assert_eq!(ancestor.map(|snapshot| snapshot.id), Some(second.id));
    Ok(())
}

#[test]
fn common_ancestor_is_none_without_shared_parent() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "base");

    let ours = test.tagged_snapshot(0, &["device:alpha"])?;
    let theirs = test.tagged_snapshot(10, &["device:beta"])?;

    assert!(find_common_ancestor(&test.repo, &ours, &theirs)?.is_none());
    Ok(())
}

#[test]
fn merge_branches_three_way_merges_other_branches() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("shared.txt", "base");
    let base = test.tagged_snapshot(0, &["device:main"])?;

    test.write("shared.txt", "main change");
    test.write("main.txt", "main");
    let main = test.tagged_snapshot(
        10,
        &["device:main", &format!("parents:{}", base.id)],
    )?;

    test.write("shared.txt", "other change");
    test.write("other.txt", "other");
    let other = test.tagged_snapshot(
        20,
        &["device:other", &format!("parents:{}", base.id)],
    )?;

    let tree = merge_branches(&test.repo, "main")?;
    test.refresh()?;

    let merged = test.main_head(tree);
    assert!(merged.tags.contains("device:main"));
    assert_eq!(test.contents(&merged, "main.txt")?, "main");
    assert_eq!(test.contents(&merged, "other.txt")?, "other");
    // The newer branch wins conflicts.
    assert_eq!(test.contents(&merged, "shared.txt")?, "other change");
    assert_ne!(merged.id, main.id);
    assert_ne!(merged.id, other.id);
    Ok(())
}

#[test]
fn merge_branches_fast_forwards_when_main_is_ancestor() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "base");
    let base = test.tagged_snapshot(0, &["device:main"])?;

    test.write("file.txt", "other");
    let other = test.tagged_snapshot(
        10,
        &["device:other", &format!("parents:{}", base.id)],
    )?;

    let tree = merge_branches(&test.repo, "main")?;
    test.refresh()?;
    assert_eq!(tree, other.tree);

    let head = test.main_head(tree);
    assert!(head.tags.contains("device:main"));
    Ok(())
}

#[test]
fn merge_branches_skips_branches_already_contained() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "base");
    let base = test.tagged_snapshot(0, &["device:other"])?;

    test.write("file.txt", "main");
    let main = test.tagged_snapshot(
        10,
        &["device:main", &format!("parents:{}", base.id)],
    )?;

    let tree = merge_branches(&test.repo, "main")?;
    assert_eq!(tree, main.tree);
    Ok(())
}

#[test]
fn merge_branches_two_way_merges_without_common_ancestor() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("main.txt", "main");
    test.tagged_snapshot(0, &["device:main"])?;

    test.write("other.txt", "other");
    test.tagged_snapshot(10, &["device:other"])?;

    let tree = merge_branches(&test.repo, "main")?;
    test.refresh()?;

    let merged = test.main_head(tree);
    assert!(merged.tags.contains("device:main"));
    assert_eq!(test.contents(&merged, "main.txt")?, "main");
    assert_eq!(test.contents(&merged, "other.txt")?, "other");
    Ok(())
}

#[test]
fn merge_branches_merges_untagged_snapshots_as_virtual_branch() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("main.txt", "main");
    test.tagged_snapshot(0, &["device:main"])?;

    test.write("untagged.txt", "untagged");
    test.snapshot(10)?;

    let tree = merge_branches(&test.repo, "main")?;
    test.refresh()?;

    let merged = test.main_head(tree);
    assert_eq!(test.contents(&merged, "main.txt")?, "main");
    assert_eq!(test.contents(&merged, "untagged.txt")?, "untagged");
    Ok(())
}

#[test]
fn merge_branches_fails_for_unknown_device() -> RusticResult<()> {
    let mut test = TestRepo::new()?;
    test.write("file.txt", "base");
    test.tagged_snapshot(0, &["device:main"])?;

    assert!(merge_branches(&test.repo, "missing").is_err());
    Ok(())
}
