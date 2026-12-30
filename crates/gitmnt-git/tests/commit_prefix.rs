//! Tests for `Repository::commit_by_prefix`.

use gitmnt_git::fixture::{Fixture, MAIN_BRANCH};
use gitmnt_git::{Error, Repository};

#[test]
fn resolves_short_full_and_uppercase_commit_hex() {
    let fixture = Fixture::new();
    let repo = Repository::open(fixture.repo_path()).unwrap();
    let full_hex = fixture.rev_parse(MAIN_BRANCH);
    let expected = fixture.rev_parse(&format!("{MAIN_BRANCH}^{{commit}}"));
    assert_eq!(full_hex, expected);

    for prefix in [&full_hex[..7], &full_hex[..12], full_hex.as_str()] {
        assert_eq!(repo.commit_by_prefix(prefix).unwrap().id.to_hex(), expected);
    }
    assert_eq!(
        repo.commit_by_prefix(&full_hex[..10].to_ascii_uppercase())
            .unwrap()
            .id
            .to_hex(),
        expected
    );
    assert_eq!(
        repo.commit_by_prefix(&full_hex.to_ascii_uppercase())
            .unwrap()
            .id
            .to_hex(),
        expected
    );
}

#[test]
fn commit_by_prefix_rejects_bad_or_unknown_prefixes() {
    let fixture = Fixture::new();
    let repo = Repository::open(fixture.repo_path()).unwrap();
    let full_hex = fixture.rev_parse("HEAD");

    for bad in [
        "",
        "abcd",
        &full_hex[..6],
        "zzzzzzzz",
        "0123456789012345678901234567890123456789012",
    ] {
        assert!(matches!(
            repo.commit_by_prefix(bad).unwrap_err(),
            Error::InvalidObjectId
        ));
    }
    assert!(matches!(
        repo.commit_by_prefix("000000000000000000000000")
            .unwrap_err(),
        Error::NotFound
    ));

    // A blob object prefix is not a commit.
    let commit = repo.commit_by_prefix(&full_hex).unwrap();
    let blob = repo
        .tree(commit.tree)
        .unwrap()
        .into_iter()
        .find(|e| e.kind == gitmnt_git::EntryKind::File)
        .unwrap()
        .id;
    assert!(matches!(
        repo.commit_by_prefix(&blob.to_hex()[..12]).unwrap_err(),
        Error::NotFound
    ));
}
