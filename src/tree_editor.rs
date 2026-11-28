use std::{
    path::{Path, PathBuf},
    vec,
};

use rustic_core::{
    repofile::{Metadata, Node, NodeType, SnapshotSummary, Tree},
    shared_fs::save_trees,
    ErrorKind, IndexedTree, Open, Repository, RusticError, RusticResult, TreeId,
};

#[derive(Clone)]
struct MutatedTree {
    node: Node,
    nodes: Vec<EditTreeNode>,
}

#[derive(Clone)]
enum EditTreeNode {
    Node(Node),
    MutatedTree(MutatedTree),
}

impl EditTreeNode {
    fn node(&self) -> &Node {
        match self {
            Self::Node(node) => node,
            Self::MutatedTree(mutated_tree) => &mutated_tree.node,
        }
    }
}

struct TreeEditor<'a, S: Open + IndexedTree> {
    repo: &'a Repository<S>,
    root: Vec<EditTreeNode>,
}

impl<'a, S: Open + IndexedTree> TreeEditor<'a, S> {
    pub fn new(repo: &'a Repository<S>, root: TreeId) -> RusticResult<Self> {
        let root = repo
            .get_tree(&root)?
            .nodes
            .into_iter()
            .map(EditTreeNode::Node)
            .collect();
        Ok(Self { repo, root })
    }

    pub fn insert(&mut self, path: PathBuf, node: Node) -> RusticResult<()> {
        let Some(file_name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
            return Err(invalid_path(&path));
        };

        let parent_tree = self.get_tree(path.parent())?;
        match parent_tree
            .iter_mut()
            .find(|entry| entry.node().name == file_name)
        {
            Some(existing) => *existing = EditTreeNode::Node(node),
            None => {
                parent_tree.push(EditTreeNode::Node(node));
            }
        }
        Ok(())
    }

    pub fn delete(&mut self, path: PathBuf) -> RusticResult<()> {
        let Some(file_name) = path.file_name().map(|n| n.to_string_lossy().to_string()) else {
            return Err(invalid_path(&path));
        };
        let parent_tree = self.get_tree(path.parent())?;
        if let Some(index) = parent_tree
            .iter()
            .position(|node| node.node().name == file_name)
        {
            parent_tree.remove(index);
        } else {
            return Err(invalid_path(&path));
        }
        Ok(())
    }

    pub fn build(&mut self, summary: &mut SnapshotSummary) -> RusticResult<Tree> {
        let mut edit_nodes = self.root.clone();
        let nodes = self.build_impl(&mut edit_nodes, summary)?;
        Ok(Tree { nodes })
    }

    fn build_impl(
        &mut self,
        nodes: &mut Vec<EditTreeNode>,
        summary: &mut SnapshotSummary,
    ) -> RusticResult<Vec<Node>> {
        let mut result = vec![];
        for node in nodes.iter_mut() {
            match node {
                EditTreeNode::Node(node) => result.push(node.clone()),
                EditTreeNode::MutatedTree(mutated_tree) => {
                    mutated_tree
                        .nodes
                        .sort_by(|a, b| a.node().name().cmp(&b.node().name()));
                    let child_tree = self.build_impl(&mut mutated_tree.nodes, summary)?;
                    let Some(tree_id) =
                        save_trees(self.repo, vec![Tree { nodes: child_tree }], summary)?.pop()
                    else {
                        return Err(RusticError::new(
                            ErrorKind::Internal,
                            "save_trees didn't return the saved tree id",
                        ));
                    };

                    let mut tree_node = mutated_tree.node.clone();
                    tree_node.subtree = Some(tree_id);
                    result.push(tree_node);
                }
            }
        }
        Ok(result)
    }

    /// Returns the (mutable) node list of the directory at `dir_path`, loading
    /// the original trees from the repository and replacing the read-only
    /// [`Node`]s with [`MutatedTree`]s along the way.
    fn get_tree(&mut self, dir_path: Option<&Path>) -> RusticResult<&mut Vec<EditTreeNode>> {
        let Some(dir_path) = dir_path else {
            return Ok(&mut self.root);
        };
        let mut current = &mut self.root;
        for component in dir_path.components() {
            let name = component.as_os_str();
            let index = match current.iter().position(|entry| entry.node().name() == name) {
                Some(index) => index,
                None => {
                    current.push(EditTreeNode::MutatedTree(MutatedTree {
                        node: Node::new_node(name, NodeType::Dir, Metadata::default()),
                        nodes: vec![],
                    }));
                    current.len() - 1
                }
            };

            if matches!(current[index], EditTreeNode::Node(_)) {
                let EditTreeNode::Node(node) = &current[index] else {
                    unreachable!("entry was checked to be a Node");
                };
                let subtree = node.subtree.ok_or_else(|| {
                    RusticError::new(ErrorKind::Internal, "Directory node has no subtree")
                        .attach_context("path", dir_path.display().to_string())
                })?;
                let nodes = self
                    .repo
                    .get_tree(&subtree)?
                    .nodes
                    .into_iter()
                    .map(EditTreeNode::Node)
                    .collect();
                current[index] = EditTreeNode::MutatedTree(MutatedTree {
                    node: if node.is_dir() {
                        node.clone()
                    } else {
                        Node::new_node(name, NodeType::Dir, Metadata::default())
                    },
                    nodes,
                });
            }

            current = match &mut current[index] {
                EditTreeNode::MutatedTree(mutated_tree) => &mut mutated_tree.nodes,
                EditTreeNode::Node(_) => unreachable!("entry was converted to a MutatedTree"),
            };
        }
        Ok(current)
    }
}

fn invalid_path(path: &Path) -> Box<RusticError> {
    RusticError::new(
        ErrorKind::InvalidInput,
        "Virtual tree paths must be relative and contain only normal components",
    )
    .attach_context("path", path.display().to_string())
}
