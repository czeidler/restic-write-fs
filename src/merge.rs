use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

use rustic_core::{
    repofile::{Node, SnapshotFile, SnapshotSummary},
    IndexedFull, LsOptions, ProgressBars, Repository, RusticResult, SnapshotOptions,
};

use crate::virtual_tree::VirtualTree;

/// Merges two snapshots, optionally relative to their common base snapshot.
///
/// Without `base`, performs a two-way merge. With `base`, applies changes made
/// on either side, including one-sided deletions. Conflicts are resolved in
/// favor of the snapshot with the latest timestamp; ties favor `ours`.
///
/// The returned snapshot has been saved to `repo`. The repository's index must
/// include all three snapshots and must not change while the merge is running.
/// Three-way merges construct new tree objects directly, reusing existing
/// file blobs and unchanged subtrees.
pub fn merge<P, S>(
    repo: &Repository<P, S>,
    ours: SnapshotFile,
    theirs: SnapshotFile,
    base: Option<SnapshotFile>,
) -> RusticResult<SnapshotFile>
where
    P: ProgressBars,
    S: IndexedFull,
{
    match base {
        None => {
            let result = result_snapshot(&ours, &theirs)?;
            let snapshots = if ours.time >= theirs.time {
                [theirs, ours]
            } else {
                [ours, theirs]
            };
            repo.merge_snapshots(&snapshots, &|_, _| std::cmp::Ordering::Equal, result)
        }
        Some(base) => merge_three_way(repo, ours, theirs, base),
    }
}

fn merge_three_way<P, S>(
    repo: &Repository<P, S>,
    ours: SnapshotFile,
    theirs: SnapshotFile,
    base: SnapshotFile,
) -> RusticResult<SnapshotFile>
where
    P: ProgressBars,
    S: IndexedFull,
{
    let our_nodes = flatten(repo, &ours)?;
    let their_nodes = flatten(repo, &theirs)?;
    let base_nodes = flatten(repo, &base)?;
    let paths: BTreeSet<_> = our_nodes
        .keys()
        .chain(their_nodes.keys())
        .chain(base_nodes.keys())
        .cloned()
        .collect();

    let ours_wins = ours.time >= theirs.time;
    let mut selected = BTreeMap::new();
    for path in paths {
        let our = our_nodes.get(&path);
        let their = their_nodes.get(&path);
        let base = base_nodes.get(&path);

        let our_changed = !nodes_equal(our, base);
        let their_changed = !nodes_equal(their, base);
        let choice = match (our_changed, their_changed) {
            (true, false) => our,
            (false, true) => their,
            (true, true) | (false, false) if ours_wins => our,
            _ => their,
        };
        if let Some(node) = choice {
            selected.insert(path, node.clone());
        }
    }

    let mut result = result_snapshot(&ours, &theirs)?;
    let tree = VirtualTree::new(selected)?;
    let mut summary = SnapshotSummary::default();
    result.tree = tree.build(repo, &mut summary)?;
    summary.backup_end = chrono::Local::now();
    summary.backup_duration = (summary.backup_end - summary.backup_start)
        .to_std()
        .map_or(0.0, |duration| duration.as_secs_f64());
    summary.total_duration = (summary.backup_end - result.time)
        .to_std()
        .map_or(0.0, |duration| duration.as_secs_f64());
    result.summary = Some(summary);
    repo.save_snapshot(result)
}

fn result_snapshot(ours: &SnapshotFile, theirs: &SnapshotFile) -> RusticResult<SnapshotFile> {
    let mut result = SnapshotOptions::default().to_snapshot()?;
    result.time = ours.time.max(theirs.time);
    result.hostname.clone_from(&ours.hostname);
    result.username.clone_from(&ours.username);
    result.uid = ours.uid;
    result.gid = ours.gid;
    result.paths = ours.paths.clone();
    result.tags = ours.tags.clone();
    result.label = ours.label.clone();
    result.parent = Some(ours.id);
    Ok(result)
}

fn flatten<P, S>(
    repo: &Repository<P, S>,
    snapshot: &SnapshotFile,
) -> RusticResult<BTreeMap<PathBuf, Node>>
where
    P: ProgressBars,
    S: IndexedFull,
{
    let root = repo.node_from_snapshot_and_path(snapshot, "")?;
    let mut nodes = BTreeMap::new();
    for entry in repo.ls(&root, &LsOptions::default())? {
        let (path, node) = entry?;
        // Snapshots may contain different absolute backup roots. Compare the
        // paths below their respective roots instead of those root names.
        let relative = snapshot
            .paths
            .iter()
            .filter_map(|root| {
                path.strip_prefix(root)
                    .or_else(|_| path.strip_prefix(root.trim_start_matches('/')))
                    .ok()
            })
            .min_by_key(|path| path.components().count())
            .unwrap_or(&path)
            .to_path_buf();
        if !relative.as_os_str().is_empty() {
            nodes.insert(relative, node);
        }
    }
    Ok(nodes)
}

/// Compares merge-relevant node state. ctime, atime, and inode are deliberately
/// ignored: copying a snapshot back to disk changes them without changing the
/// file's contents or meaning.
pub(crate) fn nodes_equal(left: Option<&Node>, right: Option<&Node>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            left.name == right.name
                && left.node_type == right.node_type
                && left.content == right.content
                && left.subtree == right.subtree
                && left.meta.size == right.meta.size
                && left.meta.mtime == right.meta.mtime
                && left.meta.mode == right.meta.mode
                && left.meta.uid == right.meta.uid
                && left.meta.gid == right.meta.gid
        }
        _ => false,
    }
}
