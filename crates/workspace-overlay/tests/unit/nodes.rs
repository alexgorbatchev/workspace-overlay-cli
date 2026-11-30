use super::{Nodes, Version};
use std::path::{Path, PathBuf};

fn path(nodes: &Nodes, ino: u64) -> Option<PathBuf> {
    nodes.path(ino)
}

#[test]
fn the_latest_lookup_names_an_inode_and_forgetting_drops_its_paths() {
    let nodes = Nodes::new();
    assert_eq!(path(&nodes, 1), Some(".".into()));
    nodes.register(Path::new("a"), 2);
    nodes.register(Path::new("b"), 2);
    // A source renamed outside the mount is found under its new name.
    assert_eq!(path(&nodes, 2), Some("b".into()));
    nodes.register(Path::new("a"), 2);
    assert_eq!(path(&nodes, 2), Some("a".into()));
    // Another file took the name.
    nodes.register(Path::new("a"), 3);
    assert_eq!(nodes.at(Path::new("a")), Some(3));
    assert_eq!(path(&nodes, 2), Some("b".into()));
    nodes.forget(2, 2);
    assert_eq!(path(&nodes, 2), Some("b".into()));
    nodes.forget(2, 1);
    assert_eq!(path(&nodes, 2), None);
    assert_eq!(nodes.at(Path::new("b")), None);
    nodes.forget(99, 1);
    nodes.forget(1, u64::MAX);
    assert_eq!(nodes.at(Path::new(".")), Some(1));
}

#[test]
fn moves_carry_descendants_and_replace_what_the_target_named() {
    let nodes = Nodes::new();
    for (name, ino) in [
        ("dir", 2),
        ("dir/a", 3),
        ("dir/sub/b", 4),
        ("dir-sibling", 5),
        ("old", 6),
        ("old/gone", 7),
    ] {
        nodes.register(Path::new(name), ino);
    }
    nodes.moved(Path::new("dir"), Path::new("old"));
    assert_eq!(path(&nodes, 2), Some("old".into()));
    assert_eq!(path(&nodes, 3), Some("old/a".into()));
    assert_eq!(path(&nodes, 4), Some("old/sub/b".into()));
    assert_eq!(path(&nodes, 5), Some("dir-sibling".into()));
    assert_eq!(path(&nodes, 6), None);
    assert_eq!(path(&nodes, 7), None);
    assert_eq!(nodes.at(Path::new("dir/a")), None);
    nodes.removed(Path::new("old/a"));
    assert_eq!(path(&nodes, 3), None);
    nodes.removed(Path::new("never"));
}

#[test]
fn data_is_reused_only_for_the_version_the_kernel_already_has() {
    let nodes = Nodes::new();
    let temp = tempfile::tempdir_in(".tmp").unwrap();
    let file = temp.path().join("file");
    std::fs::write(&file, b"one").unwrap();
    let first = Version::from(&std::fs::metadata(&file).unwrap());
    assert!(!nodes.cache_data(2, first));
    nodes.register(Path::new("file"), 2);
    assert!(!nodes.data_cached(2));
    assert!(!nodes.cache_data(2, first));
    assert!(nodes.cache_data(2, first));
    assert!(nodes.data_cached(2));
    std::fs::write(&file, b"other").unwrap();
    let second = Version::from(&std::fs::metadata(&file).unwrap());
    assert!(!nodes.cache_data(2, second));
    nodes.drop_version(2);
    assert!(!nodes.cache_data(2, second));
    nodes.drop_version(9);
}
