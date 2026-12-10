use std::{
    collections::{BTreeMap, HashSet},
    ffi::OsStr,
};

use rustic_core::{
    jiff::{Unit, Zoned},
    repofile::{Metadata, Node, NodeType, SnapshotFile, SnapshotSummary, Tree},
    shared_fs::save_trees,
    ErrorKind, IndexedTree, Open, Repository, RusticError, RusticResult, SnapshotOptions, TreeId,
};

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
pub fn merge<S: IndexedTree>(
    repo: &Repository<S>,
    ours: SnapshotFile,
    theirs: SnapshotFile,
    base: Option<SnapshotFile>,
) -> RusticResult<SnapshotFile> {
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
        Some(base) => three_way_merge(repo, ours, theirs, base),
    }
}

/// Tag prefix identifying the device (staging area) a snapshot belongs to.
const DEVICE_TAG_PREFIX: &str = "device:";

/// Tag prefix listing the parents of a snapshot.
const PARENTS_TAG_PREFIX: &str = "parents:";

/// Finds the common ancestor of two snapshots.
///
/// Snapshots are grouped by their `device:{id}` tag and ordered by time. The
/// ancestor is the newest snapshot of `ours`' device that is also listed as a
/// parent of `theirs`, or the newest snapshot of `theirs`' device that is
/// listed as a parent of `ours`; the newer of the two wins.
///
/// The parent chain is not followed, so snapshots may be deleted without
/// breaking the lookup. Returns `None` if no common ancestor is found.
///
/// # Arguments
///
/// * `repo` - The repository containing the snapshots
/// * `ours` - One of the snapshots to compare
/// * `theirs` - The other snapshot to compare
///
/// # Errors
///
/// * If the snapshots could not be read from the repository.
pub fn find_common_ancestor<S: Open>(
    repo: &Repository<S>,
    ours: &SnapshotFile,
    theirs: &SnapshotFile,
) -> RusticResult<Option<SnapshotFile>> {
    let snapshots = repo.get_all_snapshots()?;
    Ok(common_ancestor(&snapshots, ours, theirs))
}

/// Finds the common ancestor of `ours` and `theirs` within `snapshots`.
fn common_ancestor(
    snapshots: &[SnapshotFile],
    ours: &SnapshotFile,
    theirs: &SnapshotFile,
) -> Option<SnapshotFile> {
    let mut by_device: BTreeMap<&str, Vec<&SnapshotFile>> = BTreeMap::new();
    for snapshot in snapshots {
        if let Some(device) = device_id(snapshot) {
            by_device.entry(device).or_default().push(snapshot);
        }
    }
    for group in by_device.values_mut() {
        group.sort_by(|a, b| a.time.cmp(&b.time));
    }

    let our_parents = parent_ids(ours);
    let their_parents = parent_ids(theirs);

    let from_ours = device_id(ours)
        .and_then(|device| by_device.get(device))
        .and_then(|group| {
            group
                .iter()
                .rev()
                .find(|candidate| their_parents.contains(&candidate.id.to_string()))
        });
    let from_theirs = device_id(theirs)
        .and_then(|device| by_device.get(device))
        .and_then(|group| {
            group
                .iter()
                .rev()
                .find(|candidate| our_parents.contains(&candidate.id.to_string()))
        });

    match (from_ours, from_theirs) {
        (Some(ours), Some(theirs)) => Some(if ours.time >= theirs.time {
            (*ours).clone()
        } else {
            (*theirs).clone()
        }),
        (Some(snapshot), None) | (None, Some(snapshot)) => Some((*snapshot).clone()),
        (None, None) => None,
    }
}

/// Returns the device id of a snapshot, if it is tagged with one.
fn device_id(snapshot: &SnapshotFile) -> Option<&str> {
    snapshot
        .tags
        .iter()
        .find_map(|tag| tag.strip_prefix(DEVICE_TAG_PREFIX))
}

/// Returns the ids listed in the `parents:` tags of a snapshot.
fn parent_ids(snapshot: &SnapshotFile) -> HashSet<String> {
    snapshot
        .tags
        .iter()
        .filter_map(|tag| tag.strip_prefix(PARENTS_TAG_PREFIX))
        .flat_map(|parents| parents.split('#'))
        .filter(|parent| !parent.is_empty())
        .map(ToString::to_string)
        .collect()
}

fn three_way_merge<S: IndexedTree>(
    repo: &Repository<S>,
    ours: SnapshotFile,
    theirs: SnapshotFile,
    base: SnapshotFile,
) -> RusticResult<SnapshotFile> {
    let mut summary = SnapshotSummary::default();

    let tree_id = three_way_merge_trees(
        repo,
        &ours.tree,
        &theirs.tree,
        &base.tree,
        ours.time >= theirs.time,
        &mut summary,
    )?;

    let mut result = result_snapshot(&ours, &theirs)?;
    result.tree = tree_id;
    summary.backup_end = Zoned::now();
    summary.backup_duration = summary
        .backup_end
        .since(&summary.backup_start)
        .and_then(|span| span.total(Unit::Second))
        .unwrap_or_default();
    summary.total_duration = (summary.backup_end.since(&result.time))
        .and_then(|span| span.total(Unit::Second))
        .unwrap_or_default();
    result.summary = Some(summary);
    repo.save_snapshots(vec![result.clone()])?;
    Ok(result)
}

pub fn three_way_merge_trees<S: IndexedTree>(
    repo: &Repository<S>,
    ours: &TreeId,
    theirs: &TreeId,
    base: &TreeId,
    prefer_ours: bool,
    summary: &mut SnapshotSummary,
) -> RusticResult<TreeId> {
    let ours_tree = repo.get_tree(ours)?;
    let theirs_tree = repo.get_tree(theirs)?;
    let base_tree = repo.get_tree(base)?;

    let all_keys: Vec<String> = ours_tree
        .nodes
        .iter()
        .map(|node| node.name.clone())
        .chain(theirs_tree.nodes.iter().map(|node| node.name.clone()))
        .fold(HashSet::<String>::new(), |mut set, value| {
            set.insert(value);
            set
        })
        .into_iter()
        .collect();
    let mut result = Tree { nodes: vec![] };
    for key in all_keys {
        let merged = three_way_merge_node(
            repo,
            &OsStr::new(&key),
            ours_tree.nodes.iter().find(|n| n.name == key),
            theirs_tree.nodes.iter().find(|n| n.name == key),
            base_tree.nodes.iter().find(|n| n.name == key),
            prefer_ours,
            summary,
        )?;
        merged.map(|v| result.nodes.push(v));
    }
    result.nodes.sort_by(|a, b| a.name().cmp(&b.name()));
    let Some(tree_id) = save_trees(repo, vec![result], summary)?.pop() else {
        return Err(RusticError::new(
            ErrorKind::Internal,
            "save_trees didn't return the saved tree id",
        ));
    };
    Ok(tree_id)
}

fn three_way_merge_node<S: IndexedTree>(
    repo: &Repository<S>,
    name: &OsStr,
    ours: Option<&Node>,
    theirs: Option<&Node>,
    base: Option<&Node>,
    prefer_ours: bool,
    summary: &mut SnapshotSummary,
) -> RusticResult<Option<Node>> {
    let result = match (ours, theirs, base) {
        (Some(our), Some(their), Some(base)) => {
            if our.is_dir() && their.is_dir() && base.is_dir() {
                if our.subtree == their.subtree {
                    return Ok(Some(if prefer_ours {
                        our.clone()
                    } else {
                        their.clone()
                    }));
                }
                let tree_id = three_way_merge_trees(
                    repo,
                    &our.subtree.unwrap(),
                    &their.subtree.unwrap(),
                    &base.subtree.unwrap(),
                    prefer_ours,
                    summary,
                )?;
                let mut new_tree_node = Node::new_node(name, NodeType::Dir, Metadata::default());
                new_tree_node.subtree = Some(tree_id);
                Some(new_tree_node)
            } else {
                if nodes_equal(our, their) {
                    Some(our.clone())
                } else if nodes_equal(our, base) {
                    Some(their.clone())
                } else if nodes_equal(their, base) {
                    Some(our.clone())
                } else if prefer_ours {
                    Some(our.clone())
                } else {
                    Some(their.clone())
                }
            }
        }
        (Some(our), Some(their), None) => {
            let merged =
                two_way_merge_node(repo, name, Some(our), Some(their), prefer_ours, summary)?;
            Some(merged)
        }
        (Some(_), None, Some(_)) => {
            // removed in theirs
            None
        }
        (None, Some(_), Some(_)) => {
            // removed in ours
            None
        }
        (Some(our), None, None) => {
            // added in our's
            Some(our.clone())
        }
        (None, Some(their), None) => {
            // Added in their's
            Some(their.clone())
        }
        (None, None, Some(_)) => {
            // nothing to do
            None
        }
        (None, None, None) => {
            // should not happen
            None
        }
    };
    Ok(result)
}

fn two_way_merge_trees<S: IndexedTree>(
    repo: &Repository<S>,
    ours: &TreeId,
    theirs: &TreeId,
    prefer_ours: bool,
    summary: &mut SnapshotSummary,
) -> RusticResult<TreeId> {
    let ours_tree = repo.get_tree(ours)?;
    let theirs_tree = repo.get_tree(theirs)?;

    let all_keys: Vec<String> = ours_tree
        .nodes
        .iter()
        .map(|node| node.name.clone())
        .chain(theirs_tree.nodes.iter().map(|node| node.name.clone()))
        .fold(HashSet::<String>::new(), |mut set, value| {
            set.insert(value);
            set
        })
        .into_iter()
        .collect();
    let mut result = Tree { nodes: vec![] };
    for key in all_keys {
        let merged = two_way_merge_node(
            repo,
            &OsStr::new(&key),
            ours_tree.nodes.iter().find(|n| n.name == key),
            theirs_tree.nodes.iter().find(|n| n.name == key),
            prefer_ours,
            summary,
        )?;
        result.nodes.push(merged);
    }

    result.nodes.sort_by(|a, b| a.name().cmp(&b.name()));
    let Some(tree_id) = save_trees(repo, vec![result], summary)?.pop() else {
        return Err(RusticError::new(
            ErrorKind::Internal,
            "save_trees didn't return the saved tree id",
        ));
    };
    Ok(tree_id)
}

fn two_way_merge_node<S: IndexedTree>(
    repo: &Repository<S>,
    name: &OsStr,
    ours: Option<&Node>,
    theirs: Option<&Node>,
    prefer_ours: bool,
    summary: &mut SnapshotSummary,
) -> RusticResult<Node> {
    match (ours, theirs) {
        (Some(our), Some(their)) => {
            if our.is_dir() && their.is_dir() {
                if our.subtree == their.subtree {
                    return Ok(if prefer_ours {
                        our.clone()
                    } else {
                        their.clone()
                    });
                }
                let tree_id = two_way_merge_trees(
                    repo,
                    &our.subtree.unwrap(),
                    &their.subtree.unwrap(),
                    prefer_ours,
                    summary,
                )?;
                let mut new_tree_node = Node::new_node(name, NodeType::Dir, Metadata::default());
                new_tree_node.subtree = Some(tree_id);
                Ok(new_tree_node)
            } else if prefer_ours {
                Ok(our.clone())
            } else {
                Ok(their.clone())
            }
        }

        (Some(our), None) => Ok(our.clone()),
        (None, Some(their)) => Ok(their.clone()),
        (None, None) => unreachable!("Ours and theirs shouldn't be both None"),
    }
}

fn result_snapshot(ours: &SnapshotFile, theirs: &SnapshotFile) -> RusticResult<SnapshotFile> {
    let mut result = SnapshotOptions::default().to_snapshot()?;
    result.time = ours.time.clone().max(theirs.time.clone());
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

/// Compares merge-relevant node state. ctime, atime, and inode are deliberately
/// ignored: copying a snapshot back to disk changes them without changing the
/// file's contents or meaning.
pub(crate) fn nodes_equal(left: &Node, right: &Node) -> bool {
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
