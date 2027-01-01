pub mod cache;
pub mod control_vfs;
pub mod fuse_fs;
pub mod vfs;
pub mod vfs_file;

mod merge;
mod sparse_stage;
mod tree_editor;
mod weak_arc_map;

pub use fuse_fs::FuseFS;
pub use merge::{find_common_ancestor, merge, merge_branches};
pub use sparse_stage::SparseStage;
