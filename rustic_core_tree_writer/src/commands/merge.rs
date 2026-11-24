//! `merge` subcommand

use std::cmp::Ordering;
use std::io::Read;

use chrono::Local;
use rustic_cdc::Rabin64;

use crate::{
    backend::{decrypt::DecryptWriteBackend, node::Node},
    blob::{
        packer::Packer,
        tree::{self, Tree, TreeId},
        BlobId, BlobType, DataId,
    },
    chunker::ChunkIter,
    crypto::hasher::hash,
    error::{ErrorKind, RusticError, RusticResult},
    index::{indexer::Indexer, ReadIndex},
    progress::{Progress, ProgressBars},
    repofile::{PathList, SnapshotFile, SnapshotSummary},
    repository::{IndexedTree, Repository},
};

/// Merges the given snapshots into a new snapshot.
///
/// # Arguments
///
/// * `repo` - The repository to merge into
/// * `snapshots` - The snapshots to merge
/// * `cmp` - The comparison function for the trees
/// * `snap` - The snapshot to merge into
///
/// # Returns
///
/// The merged snapshot
pub(crate) fn merge_snapshots<P: ProgressBars, S: IndexedTree>(
    repo: &Repository<P, S>,
    snapshots: &[SnapshotFile],
    cmp: &impl Fn(&Node, &Node) -> Ordering,
    mut snap: SnapshotFile,
) -> RusticResult<SnapshotFile> {
    let now = Local::now();

    let paths = snapshots
        .iter()
        .flat_map(|snap| snap.paths.iter())
        .collect::<PathList>()
        .merge();

    snap.paths.set_paths(&paths.paths()).map_err(|err| {
        RusticError::with_source(
            ErrorKind::Internal,
            "Failed to set paths `{paths}` in snapshot.",
            err,
        )
        .attach_context("paths", paths.to_string())
    })?;

    // set snapshot time to time of latest snapshot to be merged
    snap.time = snapshots
        .iter()
        .max_by_key(|sn| sn.time)
        .map_or(now, |sn| sn.time);

    let mut summary = snap.summary.take().unwrap_or_default();
    summary.backup_start = Local::now();

    let trees: Vec<TreeId> = snapshots.iter().map(|sn| sn.tree).collect();
    snap.tree = merge_trees(repo, &trees, cmp, &mut summary)?;

    summary.finalize(now).map_err(|err| {
        RusticError::with_source(ErrorKind::Internal, "Failed to finalize summary.", err)
    })?;
    snap.summary = Some(summary);

    snap.id = repo.dbe().save_file(&snap)?.into();
    Ok(snap)
}

/// Saves virtual trees bottom-up, returning their IDs in input order.
pub fn save_trees<P: ProgressBars, S: IndexedTree>(
    repo: &Repository<P, S>,
    trees: impl IntoIterator<Item = Tree>,
    summary: &mut SnapshotSummary,
) -> RusticResult<Vec<TreeId>> {
    let serialized = trees
        .into_iter()
        .map(|tree| {
            let (chunk, id) = tree.serialize().map_err(|err| {
                RusticError::with_source(ErrorKind::Internal, "Failed to serialize tree.", err)
            })?;
            Ok((chunk, id))
        })
        .collect::<RusticResult<Vec<_>>>()?;
    let indexer = Indexer::new(repo.dbe().clone()).into_shared();
    let packer = Packer::new(
        repo.dbe().clone(),
        BlobType::Tree,
        indexer.clone(),
        repo.config(),
        repo.index().total_size(BlobType::Tree),
    )?;
    let mut ids = Vec::new();
    for (chunk, id) in serialized {
        let size = u64::try_from(chunk.len()).map_err(|err| {
            RusticError::with_source(ErrorKind::Internal, "Tree size exceeds u64.", err)
        })?;
        if !repo.index().has_tree(&id) {
            packer.add(chunk.into(), BlobId::from(*id))?;
        }
        summary.total_dirs_processed += 1;
        summary.total_dirsize_processed += size;
        ids.push(id);
    }
    let stats = packer.finalize()?;
    indexer.write().unwrap().finalize()?;
    stats.apply(summary, BlobType::Tree);
    Ok(ids)
}

/// Saves the given data as chunked data blobs, returning the content ids.
///
/// The data is chunked using the repository's chunker polynomial, identical to
/// how the archiver stores file contents. Blobs already contained in the index
/// are not written again.
pub fn save_blobs<P: ProgressBars, S: IndexedTree>(
    repo: &Repository<P, S>,
    data: impl Read + Send,
    size: u64,
    summary: &mut SnapshotSummary,
) -> RusticResult<Vec<DataId>> {
    let rabin = Rabin64::new_with_polynom(6, &repo.config().poly()?);
    let size_hint = usize::try_from(size).map_err(|err| {
        RusticError::with_source(
            ErrorKind::Internal,
            "Failed to convert data size `{size}` to usize.",
            err,
        )
        .attach_context("size", size.to_string())
    })?;

    let indexer = Indexer::new(repo.dbe().clone()).into_shared();
    let packer = Packer::new(
        repo.dbe().clone(),
        BlobType::Data,
        indexer.clone(),
        repo.config(),
        repo.index().total_size(BlobType::Data),
    )?;

    let mut content = Vec::new();
    for chunk in ChunkIter::new(data, size_hint, rabin) {
        let chunk = chunk?;
        let id = DataId::from(hash(&chunk));
        if !repo.index().has_data(&id) {
            packer.add(chunk.into(), BlobId::from(*id))?;
        }
        content.push(id);
    }

    let stats = packer.finalize()?;
    indexer.write().unwrap().finalize()?;
    stats.apply(summary, BlobType::Data);
    Ok(content)
}

/// Merges the given trees into a new tree.
///
/// # Type Parameters
///
/// * `P` - The progress bar type.
/// * `S` - The type of the indexed tree.
///
/// # Arguments
///
/// * `repo` - The repository to merge into
/// * `trees` - The trees to merge
/// * `cmp` - The comparison function for the trees
/// * `summary` - The summary to update
///
/// # Errors
///
/// * If the size of the tree is too large
///
/// # Returns
///
/// The merged tree
pub(crate) fn merge_trees<P: ProgressBars, S: IndexedTree>(
    repo: &Repository<P, S>,
    trees: &[TreeId],
    cmp: &impl Fn(&Node, &Node) -> Ordering,
    summary: &mut SnapshotSummary,
) -> RusticResult<TreeId> {
    let be = repo.dbe();
    let index = repo.index();
    let indexer = Indexer::new(repo.dbe().clone()).into_shared();
    let packer = Packer::new(
        repo.dbe().clone(),
        BlobType::Tree,
        indexer.clone(),
        repo.config(),
        index.total_size(BlobType::Tree),
    )?;

    let save = |tree: Tree| -> RusticResult<_> {
        let (chunk, new_id) = tree.serialize().map_err(|err| {
            RusticError::with_source(ErrorKind::Internal, "Failed to serialize tree.", err)
        })?;

        let size = u64::try_from(chunk.len()).map_err(|err| {
            RusticError::with_source(
                ErrorKind::Internal,
                "Failed to convert chunk length `{length}` to u64.",
                err,
            )
            .attach_context("length", chunk.len().to_string())
        })?;

        if !index.has_tree(&new_id) {
            packer.add(chunk.into(), BlobId::from(*new_id))?;
        }

        Ok((new_id, size))
    };

    let p = repo.pb.progress_spinner("merging snapshots...");
    let tree_merged = tree::merge_trees(be, index, trees, cmp, &save, summary)?;
    let stats = packer.finalize()?;
    indexer.write().unwrap().finalize()?;
    p.finish();

    stats.apply(summary, BlobType::Tree);

    Ok(tree_merged)
}
