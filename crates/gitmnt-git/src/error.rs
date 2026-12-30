//! The error type of the git access layer.

use std::error::Error as StdError;
use std::fmt;

/// Something that went wrong while reading a repository.
#[derive(Debug)]
#[non_exhaustive]
pub enum Error {
    /// No repository, reference or object with the requested name exists.
    NotFound,
    /// The object exists but is not a commit.
    NotACommit,
    /// The object exists but is not a tree.
    NotATree,
    /// The object exists but is not a blob.
    NotABlob,
    /// The object is a commit whose tree header or committer line cannot be
    /// parsed.
    MalformedCommit,
    /// The object is a tree whose entry has a mode no git tree may contain.
    ///
    /// The string is the offending mode in octal.
    MalformedTree(String),
    /// The string is not a full lower-case hexadecimal SHA-1 object id.
    InvalidObjectId,
    /// The repository uses an object hash other than SHA-1.
    UnsupportedHash,
    /// The git backend failed in a way that has no dedicated variant.
    Backend(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => f.write_str("not found"),
            Self::NotACommit => f.write_str("not a commit"),
            Self::NotATree => f.write_str("not a tree"),
            Self::NotABlob => f.write_str("not a blob"),
            Self::MalformedCommit => f.write_str("malformed commit"),
            Self::MalformedTree(mode) => write!(f, "malformed tree: mode {mode}"),
            Self::InvalidObjectId => f.write_str("invalid object id"),
            Self::UnsupportedHash => f.write_str("unsupported object hash"),
            Self::Backend(message) => write!(f, "git backend error: {message}"),
        }
    }
}

impl StdError for Error {}
