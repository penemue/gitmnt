//! NFSv4.1 `COMPOUND` dispatcher (RFC 5661).
//!
//! The entry point is [`NfsServer`], which adapts a `gitmnt_core::Vfs`
//! snapshot to NFSv4.1 operations. It is read-only: operations that would
//! modify data, metadata or namespace fail with `NFS4ERR_ROFS`, and known
//! non-write operations outside the supported set fail with `NFS4ERR_NOTSUPP`.

mod attr;
mod dispatch;
mod fh;
mod ops;
mod readdir;
mod session;

pub use dispatch::{CompoundGarbage, NfsServer};

// Operation numbers from RFC 5661 `enum nfs_opnum4` (Chapter 3 XDR).

/// `OP_ACCESS`: check file access permissions.
pub const OP_ACCESS: u32 = 3;
/// `OP_CLOSE`: close a file.
pub const OP_CLOSE: u32 = 4;
/// `OP_COMMIT`: commit written data to stable storage.
pub const OP_COMMIT: u32 = 5;
/// `OP_CREATE`: create a non-regular object or named directory.
pub const OP_CREATE: u32 = 6;
/// `OP_DELEGPURGE`: purge delegations for a client.
pub const OP_DELEGPURGE: u32 = 7;
/// `OP_DELEGRETURN`: return a delegation.
pub const OP_DELEGRETURN: u32 = 8;
/// `OP_GETATTR`: read file attributes.
pub const OP_GETATTR: u32 = 9;
/// `OP_GETFH`: read the current filehandle.
pub const OP_GETFH: u32 = 10;
/// `OP_LINK`: create a hard link.
pub const OP_LINK: u32 = 11;
/// `OP_LOCK`: acquire a byte-range lock.
pub const OP_LOCK: u32 = 12;
/// `OP_LOCKT`: test for a byte-range lock.
pub const OP_LOCKT: u32 = 13;
/// `OP_LOCKU`: release a byte-range lock.
pub const OP_LOCKU: u32 = 14;
/// `OP_LOOKUP`: look up a name in the current directory and move CFH.
pub const OP_LOOKUP: u32 = 15;
/// `OP_LOOKUPP`: look up the parent of the current filehandle.
pub const OP_LOOKUPP: u32 = 16;
/// `OP_NVERIFY`: verify attribute difference.
pub const OP_NVERIFY: u32 = 17;
/// `OP_OPEN`: open a file.
pub const OP_OPEN: u32 = 18;
/// `OP_OPENATTR`: open a named attribute directory.
pub const OP_OPENATTR: u32 = 19;
/// `OP_OPEN_CONFIRM`: confirm an open (not for NFSv4.1 clients).
pub const OP_OPEN_CONFIRM: u32 = 20;
/// `OP_OPEN_DOWNGRADE`: downgrade open share access.
pub const OP_OPEN_DOWNGRADE: u32 = 21;
/// `OP_PUTFH`: set the current filehandle from an opaque handle.
pub const OP_PUTFH: u32 = 22;
/// `OP_PUTPUBFH`: set the current filehandle to the public handle.
pub const OP_PUTPUBFH: u32 = 23;
/// `OP_PUTROOTFH`: set the current filehandle to the root of the export.
pub const OP_PUTROOTFH: u32 = 24;
/// `OP_READ`: read data from a file.
pub const OP_READ: u32 = 25;
/// `OP_READDIR`: read directory entries and their attributes.
pub const OP_READDIR: u32 = 26;
/// `OP_READLINK`: read a symbolic link target.
pub const OP_READLINK: u32 = 27;
/// `OP_REMOVE`: remove a directory entry.
pub const OP_REMOVE: u32 = 28;
/// `OP_RENAME`: rename a directory entry.
pub const OP_RENAME: u32 = 29;
/// `OP_RENEW`: renew a lease (not for NFSv4.1).
pub const OP_RENEW: u32 = 30;
/// `OP_RESTOREFH`: restore the saved filehandle to CFH.
pub const OP_RESTOREFH: u32 = 31;
/// `OP_SAVEFH`: save CFH to SAVEDFH.
pub const OP_SAVEFH: u32 = 32;
/// `OP_SECINFO`: query security flavors for a child name.
pub const OP_SECINFO: u32 = 33;
/// `OP_SETATTR`: set file attributes.
pub const OP_SETATTR: u32 = 34;
/// `OP_SETCLIENTID`: NFSv4.0 client registration (not for NFSv4.1).
pub const OP_SETCLIENTID: u32 = 35;
/// `OP_SETCLIENTID_CONFIRM`: NFSv4.0 client confirmation.
pub const OP_SETCLIENTID_CONFIRM: u32 = 36;
/// `OP_VERIFY`: verify attribute equality.
pub const OP_VERIFY: u32 = 37;
/// `OP_WRITE`: write data to a file.
pub const OP_WRITE: u32 = 38;
/// `OP_RELEASE_LOCKOWNER`: release lock owner state.
pub const OP_RELEASE_LOCKOWNER: u32 = 39;
/// `OP_BACKCHANNEL_CTL`: configure backchannel parameters.
pub const OP_BACKCHANNEL_CTL: u32 = 40;
/// `OP_BIND_CONN_TO_SESSION`: bind a transport connection to a session.
pub const OP_BIND_CONN_TO_SESSION: u32 = 41;
/// `OP_EXCHANGE_ID`: exchange client/server identifiers.
pub const OP_EXCHANGE_ID: u32 = 42;
/// `OP_CREATE_SESSION`: create a session for a client id.
pub const OP_CREATE_SESSION: u32 = 43;
/// `OP_DESTROY_SESSION`: destroy a session.
pub const OP_DESTROY_SESSION: u32 = 44;
/// `OP_FREE_STATEID`: free a state id.
pub const OP_FREE_STATEID: u32 = 45;
/// `OP_GET_DIR_DELEGATION`: obtain a directory delegation.
pub const OP_GET_DIR_DELEGATION: u32 = 46;
/// `OP_GETDEVICEINFO`: query pNFS device info.
pub const OP_GETDEVICEINFO: u32 = 47;
/// `OP_GETDEVICELIST`: query pNFS device list.
pub const OP_GETDEVICELIST: u32 = 48;
/// `OP_LAYOUTCOMMIT`: commit a pNFS layout.
pub const OP_LAYOUTCOMMIT: u32 = 49;
/// `OP_LAYOUTGET`: get a pNFS layout.
pub const OP_LAYOUTGET: u32 = 50;
/// `OP_LAYOUTRETURN`: return a pNFS layout.
pub const OP_LAYOUTRETURN: u32 = 51;
/// `OP_SECINFO_NO_NAME`: query security flavors for the current handle.
pub const OP_SECINFO_NO_NAME: u32 = 52;
/// `OP_SEQUENCE`: session sequence and slot management.
pub const OP_SEQUENCE: u32 = 53;
/// `OP_SET_SSV`: set the SSV for a session.
pub const OP_SET_SSV: u32 = 54;
/// `OP_TEST_STATEID`: test state ids for validity.
pub const OP_TEST_STATEID: u32 = 55;
/// `OP_WANT_DELEGATION`: request a delegation.
pub const OP_WANT_DELEGATION: u32 = 56;
/// `OP_DESTROY_CLIENTID`: destroy a client id.
pub const OP_DESTROY_CLIENTID: u32 = 57;
/// `OP_RECLAIM_COMPLETE`: signal completion of state reclaim.
pub const OP_RECLAIM_COMPLETE: u32 = 58;
/// `OP_ILLEGAL`: sentinel result operation for illegal requests.
pub const OP_ILLEGAL: u32 = 10_044;

// Status codes from RFC 5661 `nfsstat4` constants.

/// `NFS4_OK`: success.
pub const NFS4_OK: u32 = 0;
/// `NFS4ERR_PERM`: not permitted.
pub const NFS4ERR_PERM: u32 = 1;
/// `NFS4ERR_NOENT`: no such file or directory entry.
pub const NFS4ERR_NOENT: u32 = 2;
/// `NFS4ERR_IO`: I/O error.
pub const NFS4ERR_IO: u32 = 5;
/// `NFS4ERR_ACCESS`: permission denied.
pub const NFS4ERR_ACCESS: u32 = 13;
/// `NFS4ERR_NOTDIR`: not a directory.
pub const NFS4ERR_NOTDIR: u32 = 20;
/// `NFS4ERR_ISDIR`: is a directory.
pub const NFS4ERR_ISDIR: u32 = 21;
/// `NFS4ERR_INVAL`: invalid argument.
pub const NFS4ERR_INVAL: u32 = 22;
/// `NFS4ERR_ROFS`: read-only filesystem.
pub const NFS4ERR_ROFS: u32 = 30;
/// `NFS4ERR_NAMETOOLONG`: file name too long.
pub const NFS4ERR_NAMETOOLONG: u32 = 63;
/// `NFS4ERR_STALE`: stale filehandle.
pub const NFS4ERR_STALE: u32 = 70;
/// `NFS4ERR_BADTYPE`: inappropriate object type requested in `CREATE`.
pub const NFS4ERR_BADTYPE: u32 = 10_007;
/// `NFS4ERR_WRONG_TYPE`: current/saved filehandle type invalid for the operation.
pub const NFS4ERR_WRONG_TYPE: u32 = 10_083;
/// `NFS4ERR_TOOSMALL`: single entry or reply cannot fit budget.
pub const NFS4ERR_TOOSMALL: u32 = 10_005;
/// `NFS4ERR_REP_TOO_BIG`: reply exceeds negotiated `ca_maxresponsesize`.
pub const NFS4ERR_REP_TOO_BIG: u32 = 10_066;
/// `NFS4ERR_REP_TOO_BIG_TO_CACHE`: reply too large to cache when caching was requested.
pub const NFS4ERR_REP_TOO_BIG_TO_CACHE: u32 = 10_067;
/// `NFS4ERR_NOT_ONLY_OP`: operation must be sole op or properly prefixed.
pub const NFS4ERR_NOT_ONLY_OP: u32 = 10_081;
/// `NFS4ERR_CLIENTID_BUSY`: client id still has active sessions/state.
pub const NFS4ERR_CLIENTID_BUSY: u32 = 10_074;
/// `NFS4ERR_RETRY_UNCACHED_REP`: retransmission whose reply was not cached.
pub const NFS4ERR_RETRY_UNCACHED_REP: u32 = 10_068;
/// `NFS4ERR_SEQUENCE_POS`: SEQUENCE not first in COMPOUND.
pub const NFS4ERR_SEQUENCE_POS: u32 = 10_064;
/// `NFS4ERR_BADHANDLE`: malformed filehandle.
pub const NFS4ERR_BADHANDLE: u32 = 10_001;
/// `NFS4ERR_BAD_COOKIE`: invalid directory cookie.
pub const NFS4ERR_BAD_COOKIE: u32 = 10_003;
/// `NFS4ERR_NOTSUPP`: operation or feature not supported.
pub const NFS4ERR_NOTSUPP: u32 = 10_004;
/// `NFS4ERR_BADXDR`: malformed XDR encoding in arguments.
pub const NFS4ERR_BADXDR: u32 = 10_036;
/// `NFS4ERR_ATTRNOTSUPP`: unsupported attribute requested.
pub const NFS4ERR_ATTRNOTSUPP: u32 = 10_032;
/// `NFS4ERR_NOT_SAME`: attributes differ (`VERIFY` mismatch).
pub const NFS4ERR_NOT_SAME: u32 = 10_027;
/// `NFS4ERR_SAME`: attributes are equal (`NVERIFY` match).
pub const NFS4ERR_SAME: u32 = 10_009;
/// `NFS4ERR_MINOR_VERS_MISMATCH`: unsupported COMPOUND minorversion.
pub const NFS4ERR_MINOR_VERS_MISMATCH: u32 = 10_021;
/// `NFS4ERR_NOFILEHANDLE`: operation requires a current filehandle.
pub const NFS4ERR_NOFILEHANDLE: u32 = 10_020;
/// `NFS4ERR_SYMLINK`: symbolic link where non-link expected.
pub const NFS4ERR_SYMLINK: u32 = 10_029;
/// `NFS4ERR_RESTOREFH`: `RESTOREFH` with empty SAVEDFH.
pub const NFS4ERR_RESTOREFH: u32 = 10_030;
/// `NFS4ERR_STALE_CLIENTID`: client id unknown to this server instance.
pub const NFS4ERR_STALE_CLIENTID: u32 = 10_022;
/// `NFS4ERR_OP_ILLEGAL`: illegal or unknown operation number.
pub const NFS4ERR_OP_ILLEGAL: u32 = 10_044;
/// `NFS4ERR_BADSESSION`: unknown session id.
pub const NFS4ERR_BADSESSION: u32 = 10_052;
/// `NFS4ERR_BADSLOT`: invalid sequence slot id.
pub const NFS4ERR_BADSLOT: u32 = 10_053;
/// `NFS4ERR_SEQ_MISORDERED`: unexpected sequence id in slot.
pub const NFS4ERR_SEQ_MISORDERED: u32 = 10_063;
/// `NFS4ERR_BAD_HIGH_SLOT`: `sa_highest_slotid` exceeds server highest slotid.
pub const NFS4ERR_BAD_HIGH_SLOT: u32 = 10_077;
/// `NFS4ERR_DELAY`: operation delayed (e.g. in-flight duplicate SEQUENCE).
pub const NFS4ERR_DELAY: u32 = 10_008;
/// `NFS4ERR_TOO_MANY_OPS`: COMPOUND exceeds negotiated `ca_maxoperations`.
pub const NFS4ERR_TOO_MANY_OPS: u32 = 10_070;

// Attribute numbers from RFC 5661 section 5.8 tables.
// (RFC 5661 calls these attribute numbers; XDR bitmaps carry them as bits.)

/// Attribute `supported_attrs` (0): bitmap of supported attributes.
pub const FATTR_SUPPORTED_ATTRS: u32 = 0;
/// Attribute `type` (1): `nfs_ftype4` value.
pub const FATTR_TYPE: u32 = 1;
/// Attribute `change` (3): 64-bit change id.
pub const FATTR_CHANGE: u32 = 3;
/// Attribute `size` (4): 64-bit byte size.
pub const FATTR_SIZE: u32 = 4;
/// Attribute `fsid` (8): filesystem identifier `{ major, minor }`.
pub const FATTR_FSID: u32 = 8;
pub const FATTR_FILEHANDLE: u32 = 19;
/// Attribute `fileid` (20): file identifier.
pub const FATTR_FILEID: u32 = 20;
/// Attribute `maxname` (29): maximum component name length.
pub const FATTR_MAXNAME: u32 = 29;
/// Attribute `mode` (33): POSIX permission bits.
pub const FATTR_MODE: u32 = 33;
/// Attribute `numlinks` (35): hard link count.
pub const FATTR_NUMLINKS: u32 = 35;
/// Attribute `space_used` (45): disk space used in bytes.
pub const FATTR_SPACE_USED: u32 = 45;
/// Attribute `time_access` (47): access time (`nfstime4`).
pub const FATTR_TIME_ACCESS: u32 = 47;
/// Attribute `time_metadata` (52): metadata change time (`nfstime4`).
pub const FATTR_TIME_METADATA: u32 = 52;
/// Attribute `time_modify` (53): data modification time (`nfstime4`).
pub const FATTR_TIME_MODIFY: u32 = 53;
