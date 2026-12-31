use std::{
    path::{Path, PathBuf},
    vec,
};

use rustic_core::{
    ErrorKind, IndexedTree, Open, Repository, RusticError, RusticResult, TreeId,
    repofile::{Metadata, Node, NodeType, SnapshotSummary, Tree},
    shared_fs::save_trees,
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

pub(crate) struct TreeEditor<'a, S: Open + IndexedTree> {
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
        let Some(index) = parent_tree
            .iter()
            .position(|entry| entry.node().name == file_name)
        else {
            if node.is_dir() && node.subtree.is_none() {
                parent_tree.push(EditTreeNode::MutatedTree(MutatedTree {
                    node,
                    nodes: vec![],
                }));
            } else {
                parent_tree.push(EditTreeNode::Node(node));
            }
            return Ok(());
        };

        // Replacing a directory must keep its children.
        let mut kept_nodes = match &mut parent_tree[index] {
            EditTreeNode::MutatedTree(mutated) => Some(std::mem::take(&mut mutated.nodes)),
            _ => None,
        };
        let existing_subtree = parent_tree[index].node().subtree;
        let mut kept_subtree = existing_subtree;
        if kept_nodes.is_none() && node.is_dir() && node.subtree.is_none() {
            let subtree = existing_subtree.ok_or_else(|| {
                RusticError::new(ErrorKind::Internal, "Directory node has no subtree")
                    .attach_context("path", path.display().to_string())
            })?;
            let children = self
                .repo
                .get_tree(&subtree)?
                .nodes
                .into_iter()
                .map(EditTreeNode::Node)
                .collect();
            kept_nodes = Some(children);
            kept_subtree = Some(subtree);
        }

        let parent_tree = self.get_tree(path.parent())?;
        let Some(index) = parent_tree
            .iter()
            .position(|entry| entry.node().name == file_name)
        else {
            unreachable!("entry existed before reloading the parent tree");
        };
        if let Some(nodes) = kept_nodes {
            let mut node = node;
            node.subtree = kept_subtree;
            parent_tree[index] = EditTreeNode::MutatedTree(MutatedTree { node, nodes });
        } else {
            parent_tree[index] = EditTreeNode::Node(node);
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

    pub fn build(&mut self, summary: &mut SnapshotSummary) -> RusticResult<(Tree, TreeId)> {
        let mut edit_nodes = self.root.clone();
        let nodes = self.build_impl(&mut edit_nodes, summary)?;
        let tree = Tree { nodes };
        let Some(tree_id) = save_trees(self.repo, vec![tree.clone()], summary)?.pop() else {
            return Err(RusticError::new(
                ErrorKind::Internal,
                "save_trees didn't return the saved tree id",
            ));
        };
        Ok((tree, tree_id))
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
        "TreeEditor: Virtual tree paths must be relative and contain only normal components",
    )
    .attach_context("path", path.display().to_string())
}

#[cfg(test)]
mod tests {
    use std::{
        ffi::OsStr,
        fs,
        io::Cursor,
        path::{Path, PathBuf},
        str::FromStr,
    };

    use rustic_backend::BackendOptions;
    use rustic_core::{
        BackupOptions, ConfigOptions, Credentials, IndexedFullStatus, KeyOptions, LsOptions,
        ParentOptions, PathList, Repository, RepositoryBackends, RepositoryOptions, RusticResult,
        SnapshotOptions,
        jiff::Zoned,
        repofile::{MasterKey, Metadata, Node, NodeType, SnapshotFile, SnapshotSummary},
        shared_fs::save_blobs,
    };
    use tempfile::TempDir;

    use super::TreeEditor;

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
            let repo = Repository::new(&options, &backends)
                .unwrap()
                .init(
                    &credentials,
                    &KeyOptions::default(),
                    &ConfigOptions::default(),
                )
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
                    .parent_opts(ParentOptions::default().force(true))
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

        fn file_node(&self, name: &str, contents: &str) -> RusticResult<Node> {
            let mut summary = SnapshotSummary::default();
            let content = save_blobs(
                &self.repo,
                Cursor::new(contents.as_bytes()),
                contents.len() as u64,
                &mut summary,
            )?;
            let mut node = Node::new_node(name.as_ref(), NodeType::File, Metadata::default());
            node.meta.size = contents.len() as u64;
            node.content = Some(content);
            Ok(node)
        }

        fn node(&self, snapshot: &SnapshotFile, path: &str) -> Option<Node> {
            let root = self.repo.node_from_snapshot_and_path(snapshot, "").unwrap();
            self.repo
                .ls(&root, &LsOptions::default())
                .unwrap()
                .filter_map(Result::ok)
                .find_map(|(candidate, node)| {
                    (candidate.ends_with(Path::new(path))).then_some(node)
                })
        }
    }

    #[test]
    fn replaces_existing_file() -> RusticResult<()> {
        let mut test = TestRepo::new()?;
        test.write("dir/file.txt", "old");
        test.write("other.txt", "other");
        let snapshot = test.snapshot()?;

        let mut editor = TreeEditor::new(&test.repo, snapshot.tree)?;
        editor.insert("dir/file.txt".into(), test.file_node("file.txt", "new")?)?;
        let mut summary = SnapshotSummary::default();
        let (tree, _) = editor.build(&mut summary)?;
        test.refresh()?;

        let nodes = tree.nodes;
        let dir = nodes
            .iter()
            .find(|node| node.name() == OsStr::new("dir"))
            .unwrap();
        let dir_nodes = test.repo.get_tree(&dir.subtree.unwrap())?.nodes;
        let file = dir_nodes
            .iter()
            .find(|node| node.name() == OsStr::new("file.txt"))
            .unwrap();
        let mut contents = Vec::new();
        test.repo.dump(file, &mut contents)?;
        assert_eq!(String::from_utf8(contents).unwrap(), "new");
        Ok(())
    }

    #[test]
    fn inserts_file_into_existing_directory() -> RusticResult<()> {
        let mut test = TestRepo::new()?;
        test.write("dir/existing.txt", "existing");
        let snapshot = test.snapshot()?;

        let mut editor = TreeEditor::new(&test.repo, snapshot.tree)?;
        editor.insert(
            "dir/added.txt".into(),
            test.file_node("added.txt", "added")?,
        )?;
        let mut summary = SnapshotSummary::default();
        let (tree, _) = editor.build(&mut summary)?;
        test.refresh()?;

        let dir = tree
            .nodes
            .iter()
            .find(|node| node.name() == OsStr::new("dir"))
            .unwrap();
        let dir_nodes = test.repo.get_tree(&dir.subtree.unwrap())?.nodes;
        let names: Vec<_> = dir_nodes
            .iter()
            .map(|node| node.name().into_owned())
            .collect();
        assert_eq!(names, [OsStr::new("added.txt"), OsStr::new("existing.txt")]);
        Ok(())
    }

    #[test]
    fn creates_missing_nested_directories() -> RusticResult<()> {
        let mut test = TestRepo::new()?;
        test.write("existing.txt", "existing");
        let snapshot = test.snapshot()?;

        let mut editor = TreeEditor::new(&test.repo, snapshot.tree)?;
        editor.insert(
            "new/nested/deep/file.txt".into(),
            test.file_node("file.txt", "deep")?,
        )?;
        let mut summary = SnapshotSummary::default();
        let (tree, _) = editor.build(&mut summary)?;
        test.refresh()?;

        let new = tree
            .nodes
            .iter()
            .find(|node| node.name() == OsStr::new("new"))
            .expect("new directory was not created");
        assert!(new.is_dir());
        let nested = test.repo.get_tree(&new.subtree.unwrap())?.nodes;
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].name(), OsStr::new("nested"));
        let deep = test.repo.get_tree(&nested[0].subtree.unwrap())?.nodes;
        assert_eq!(deep.len(), 1);
        assert_eq!(deep[0].name(), OsStr::new("deep"));
        let files = test.repo.get_tree(&deep[0].subtree.unwrap())?.nodes;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name(), OsStr::new("file.txt"));
        let mut contents = Vec::new();
        test.repo.dump(&files[0], &mut contents)?;
        assert_eq!(String::from_utf8(contents).unwrap(), "deep");
        Ok(())
    }

    #[test]
    fn creates_missing_directories_below_existing_ones() -> RusticResult<()> {
        let mut test = TestRepo::new()?;
        test.write("dir/existing.txt", "existing");
        let snapshot = test.snapshot()?;

        let mut editor = TreeEditor::new(&test.repo, snapshot.tree)?;
        editor.insert(
            "dir/new/deep/file.txt".into(),
            test.file_node("file.txt", "deep")?,
        )?;
        let mut summary = SnapshotSummary::default();
        let (tree, _) = editor.build(&mut summary)?;
        test.refresh()?;

        let dir = tree
            .nodes
            .iter()
            .find(|node| node.name() == OsStr::new("dir"))
            .unwrap();
        let dir_nodes = test.repo.get_tree(&dir.subtree.unwrap())?.nodes;
        let names: Vec<_> = dir_nodes
            .iter()
            .map(|node| node.name().into_owned())
            .collect();
        assert_eq!(names, [OsStr::new("existing.txt"), OsStr::new("new")]);
        let new = dir_nodes
            .iter()
            .find(|node| node.name() == OsStr::new("new"))
            .unwrap();
        let new_nodes = test.repo.get_tree(&new.subtree.unwrap())?.nodes;
        assert_eq!(new_nodes.len(), 1);
        assert_eq!(new_nodes[0].name(), OsStr::new("deep"));
        Ok(())
    }

    #[test]
    fn deletes_file() -> RusticResult<()> {
        let mut test = TestRepo::new()?;
        test.write("dir/keep.txt", "keep");
        test.write("dir/remove.txt", "remove");
        let snapshot = test.snapshot()?;

        let mut editor = TreeEditor::new(&test.repo, snapshot.tree)?;
        editor.delete("dir/remove.txt".into())?;
        let mut summary = SnapshotSummary::default();
        let (tree, _) = editor.build(&mut summary)?;
        test.refresh()?;

        let dir = tree
            .nodes
            .iter()
            .find(|node| node.name() == OsStr::new("dir"))
            .unwrap();
        let dir_nodes = test.repo.get_tree(&dir.subtree.unwrap())?.nodes;
        let names: Vec<_> = dir_nodes
            .iter()
            .map(|node| node.name().into_owned())
            .collect();
        assert_eq!(names, [OsStr::new("keep.txt")]);
        Ok(())
    }

    #[test]
    fn delete_missing_path_fails() -> RusticResult<()> {
        let mut test = TestRepo::new()?;
        test.write("dir/file.txt", "file");
        let snapshot = test.snapshot()?;

        let mut editor = TreeEditor::new(&test.repo, snapshot.tree)?;
        assert!(editor.delete("dir/missing.txt".into()).is_err());
        assert!(editor.delete("missing/file.txt".into()).is_err());
        Ok(())
    }

    #[test]
    fn build_keeps_unchanged_subtrees() -> RusticResult<()> {
        let mut test = TestRepo::new()?;
        test.write("keep/nested/file.txt", "keep");
        test.write("change/file.txt", "old");
        let snapshot = test.snapshot()?;
        let keep = test.node(&snapshot, "keep").unwrap();

        let mut editor = TreeEditor::new(&test.repo, snapshot.tree)?;
        editor.insert("change/file.txt".into(), test.file_node("file.txt", "new")?)?;
        let mut summary = SnapshotSummary::default();
        let (tree, _) = editor.build(&mut summary)?;
        test.refresh()?;

        let built_keep = tree
            .nodes
            .iter()
            .find(|node| node.name() == OsStr::new("keep"))
            .unwrap();
        assert_eq!(built_keep.subtree, keep.subtree);
        Ok(())
    }

    #[test]
    fn build_round_trips_through_snapshot() -> RusticResult<()> {
        let mut test = TestRepo::new()?;
        test.write("dir/file.txt", "old");
        let snapshot = test.snapshot()?;

        let mut editor = TreeEditor::new(&test.repo, snapshot.tree)?;
        editor.insert("dir/file.txt".into(), test.file_node("file.txt", "new")?)?;
        editor.insert(
            "added/nested/file.txt".into(),
            test.file_node("file.txt", "added")?,
        )?;
        let mut summary = SnapshotSummary::default();
        let (_, tree_id) = editor.build(&mut summary)?;
        test.refresh()?;

        let mut new_snapshot = snapshot.clone();
        new_snapshot.id = Default::default();
        new_snapshot.tree = tree_id;
        new_snapshot.time = Zoned::now();
        test.repo.save_snapshots(vec![new_snapshot])?;
        test.refresh()?;

        test.repo
            .check_with_trees(rustic_core::CheckOptions::default(), vec![tree_id])?;
        Ok(())
    }
}
