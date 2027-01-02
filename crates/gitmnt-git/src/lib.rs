//! Git object access for `gitmnt`.
//!
//! This crate is the bottom layer of `gitmnt`: it opens a git repository for
//! reading and exposes exactly what the filesystem above needs — refs, commits,
//! trees and blob contents — with no knowledge of the VFS contract, of NFS or
//! of any platform.
//!
//! The public types are `gitmnt`'s own; the `gix` dependency is an
//! implementation detail and never appears in a signature.
//!
//! ```
//! # use gitmnt_git::fixture::Fixture;
//! # let fixture = Fixture::new();
//! # let path = fixture.repo_path();
//! let repo = gitmnt_git::Repository::open(&path).expect("open");
//! let refs = repo.refs().expect("refs");
//! assert!(!refs.is_empty());
//! ```

#![doc(test(attr(deny(warnings))))]

mod error;
mod fetch;
mod oid;
mod repo;

#[cfg(feature = "fixture")]
pub mod fixture;

pub use error::Error;
pub use fetch::{DEFAULT_FETCH_BUDGET, default_fetch_remote_name, fetch_remote_branches};
pub use oid::{OID_MAX_BYTES, ObjectId};
pub use repo::{Blob, Commit, EntryKind, RefEntry, RefSpace, Repository, TreeEntry};
