use super::*;
use gitmnt_git::fixture::Fixture;

#[test]
fn snapshot_parent_resolves_dirs_files_and_errors() {
    let fixture = Fixture::new();
    let snap = Snapshot::open(fixture.repo_path()).expect("open snapshot");
    let root = snap.root();
    assert_eq!(snap.parent(root), Err(Error::NotFound));

    let heads = snap.lookup(root, "heads").expect("heads dir");
    assert_eq!(snap.parent(heads), Ok(root));

    let entries = snap.readdir(heads, None, 16).expect("list heads");
    let branch = entries
        .iter()
        .find(|e| e.attr.kind == NodeKind::Dir)
        .map(|e| e.id)
        .expect("a branch directory");
    assert_eq!(snap.parent(branch), Ok(heads));
    let children = snap.readdir(branch, None, 16).expect("list branch");
    if let Some(first) = children.first() {
        assert_eq!(snap.parent(first.id), Ok(branch));
    }

    assert_eq!(snap.parent(u64::MAX), Err(Error::Stale));
    assert_eq!(snap.parent(123_456_789_987_654), Err(Error::Stale));
}
