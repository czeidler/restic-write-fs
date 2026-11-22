use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use rustic_core::{
    repofile::{Node, NodeType, SnapshotSummary, Tree},
    ErrorKind, IndexedFull, ProgressBars, Repository, RusticError, RusticResult, TreeId,
};

/// A virtual directory whose children refer to existing repository blobs.
pub(crate) struct VirtualTree {
    directories: BTreeMap<PathBuf, Directory>,
}

struct Directory {
    original: Option<TreeId>,
    children: BTreeMap<PathBuf, Node>,
}

impl VirtualTree {
    pub(crate) fn new(nodes: BTreeMap<PathBuf, Node>) -> RusticResult<Self> {
        let mut result = Self {
            directories: BTreeMap::from([(
                PathBuf::new(),
                Directory {
                    original: None,
                    children: BTreeMap::new(),
                },
            )]),
        };
        for (path, node) in nodes {
            result.insert(path, node)?;
        }
        Ok(result)
    }

    fn insert(&mut self, path: PathBuf, mut node: Node) -> RusticResult<()> {
        if path.as_os_str().is_empty()
            || !path
                .components()
                .all(|component| matches!(component, std::path::Component::Normal(_)))
        {
            return Err(invalid_path(&path));
        }

        if node.is_dir() {
            if let std::collections::btree_map::Entry::Vacant(entry) =
                self.directories.entry(path.clone())
            {
                entry.insert(Directory {
                    original: node.subtree.take(),
                    children: BTreeMap::new(),
                });
            }
        }

        let parent = path.parent().unwrap_or_else(|| Path::new(""));
        if !self.directories.contains_key(parent) {
            let name = parent.file_name().ok_or_else(|| invalid_path(&path))?;
            let synthetic = Node::new_node(
                name,
                NodeType::Dir,
                rustic_core::repofile::Metadata::default(),
            );
            self.insert(parent.to_path_buf(), synthetic)?;
        }
        let children = &mut self
            .directories
            .get_mut(parent)
            .expect("parent directory was inserted")
            .children;
        if children.insert(path.clone(), node).is_some() {
            return Err(invalid_path(&path));
        }
        Ok(())
    }

    pub(crate) fn build<P, S>(
        self,
        repo: &Repository<P, S>,
        summary: &mut SnapshotSummary,
    ) -> RusticResult<TreeId>
    where
        P: ProgressBars,
        S: IndexedFull,
    {
        let mut paths: Vec<_> = self.directories.keys().cloned().collect();
        paths.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        let mut subtree_ids = BTreeMap::new();
        let mut changed_paths = Vec::new();
        let mut changed_trees = Vec::new();

        for path in paths {
            let directory = &self.directories[&path];
            let mut nodes: Vec<_> = directory
                .children
                .iter()
                .map(|(path, node)| {
                    let mut node = node.clone();
                    if node.is_dir() {
                        node.subtree = subtree_ids.get(path).copied();
                    }
                    node
                })
                .collect();
            nodes.sort_by_key(Node::name);

            let unchanged = match directory.original {
                Some(id) => {
                    let original = repo.get_tree(&id)?.nodes;
                    original.len() == nodes.len()
                        && original
                            .into_iter()
                            .zip(nodes.iter())
                            .all(|(original, new)| {
                                crate::merge::nodes_equal(Some(&original), Some(new))
                            })
                }
                None => false,
            };
            if unchanged {
                subtree_ids.insert(path, directory.original.expect("unchanged tree has an ID"));
            } else {
                changed_paths.push(path);
                changed_trees.push(Tree { nodes });
            }
        }

        let saved = repo.save_trees(changed_trees, summary)?;
        for (path, id) in changed_paths.into_iter().zip(saved) {
            subtree_ids.insert(path, id);
        }
        subtree_ids.get(Path::new("")).copied().ok_or_else(|| {
            RusticError::new(ErrorKind::Internal, "Virtual tree has no root directory")
        })
    }
}

fn invalid_path(path: &Path) -> Box<RusticError> {
    RusticError::new(
        ErrorKind::InvalidInput,
        "Virtual tree paths must be relative and contain only normal components",
    )
    .attach_context("path", path.display().to_string())
}
