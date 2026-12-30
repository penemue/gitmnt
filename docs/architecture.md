# gitmnt — Architecture

Status: settled and implemented on macOS arm64. Usage, TCC notes and measured
benchmarks live in `README.md`; normative wording for the `Vfs` contract lives in
the rustdoc of `gitmnt-core` (`src/lib.rs`), summarised here in §6.

## 1. What it is

`gitmnt` is a CLI that mounts a git repository as a **read-only filesystem**:
branches, tags, remotes and arbitrary commits appear as directories, and file
contents are read from git objects in-process, without materialising a working
tree on disk.

The transport is an **NFSv4.1 server built into the binary**, serving TCP on
loopback only. Mounting is done as the user via macOS NetFS (`NetFSMountURLSync`),
with no root, no kext, no FUSE and nothing installed into the system. Reading the
mounted paths from local processes additionally requires the macOS "Network
Volumes" privacy grant (see `README.md`).

The external model is the read-only part of a POSIX tree: names, file/dir/symlink
kinds, permission bits, `mtime`, sizes and `nlink`. On the wire these travel as
NFSv4.1 attributes and `nfsstat4` status codes; the client's kernel maps them to
`errno` locally.

## 2. Scope

In scope:

- a read-only tree of refs: `/heads`, `/tags`, `/remotes`, plus `/rev` commit
  lookup (or a single commit as the root with `--rev`);
- the `Vfs` contract: `root`, `parent`, `lookup`, `getattr`, `readdir`, `read`,
  `readlink`, `statfs` (§6), mapped onto the NFSv4.1 operations of §9;
- lazy resolution of `/rev/<sha>` subtrees and lazy reads of blobs from git
  objects (nothing written to a working directory);
- lifecycle: the volume lives while the server process keeps it mounted;
  `SIGINT`, `SIGTERM` or `SIGHUP` trigger unmount (see §10 for force-exit and
  leftover-mount cases).

Out of scope (deliberately):

- filesystem writes, commits and `git status` inside the mount; `.git` entries
  are filtered out (§7, D4);
- hard links for files — git stores none, so files always have `nlink = 1`
  (directories report `nlink = 2 + subdirectory count`);
- xattr/ACL — git stores none;
- build artifacts (`target/`, `node_modules/`) — they belong to a working copy,
  not to a commit tree, so they appear only if committed.

Limitations to know about:

- repositories must hash objects with **SHA-1**; opening a non-SHA-1 repository
  fails with `Error::NotSupported`;
- files larger than **64 MiB** (`MAX_BLOB_BYTES`) are listed with their real size
  but refuse `read` with `Error::NotSupported` (`NFS4ERR_NOTSUPP` on NFS).

## 3. Decisions

| # | Decision | Why |
|---|---|---|
| D1 | Own NFSv4.1 server mounted via NetFS, not FUSE | Mounts as the user through the system NetFS (`NetAuthSysAgent` and non-setuid `mount_nfs`): no kext, no package install, no root. NFSv4.1 needs one TCP port (no portmapper/mountd) and `SEQUENCE` sessions for retransmit handling. Avoids TCC driver approval, though reading the mount still needs the "Network Volumes" grant |
| D2 | Rust + `gix` | Safe byte/path handling and a single self-contained binary (dynamically linked to system frameworks such as NetFS and libSystem, not a statically linked binary). `gix` gives in-process object access without spawning `git` |
| D3 | Read-only snapshot | The ref-to-commit mapping and every created node's content are fixed → no cache invalidation on data change; filesystem mutations are refused by the transport (`NFS4ERR_ROFS`) |
| D4 | `.git` is not exposed | This is a tree viewer, not a working copy. `Snapshot` filters the name `.git` explicitly at every depth, so even a tree that contains a `.git` entry does not show it (`.gitignore` and `.github` are untouched) |
| D5 | Core, transport and platform are separate | `gitmnt-core` knows nothing about NFS; `gitmnt-nfs` knows nothing about git refs/oids; OS mounting lives in `gitmnt-mount`. The core crate itself only has a small `#[cfg(unix)]` metadata helper for repo-owner `uid`/`gid` with a non-Unix fallback |
| D6 | Dependencies point downwards only | The dependency graph is a DAG (§4); a transport change does not touch `gitmnt-core`, and a new transport is a new crate over `Vfs` |

## 4. Layers

Arrows mean Cargo dependencies between workspace crates (plus `gitmnt-git` on
external `gix`):

```text
gitmnt (bin)  ──> gitmnt-mount   platform: macOS NetFS mount, diskutil unmount
         ├───> gitmnt-nfs        transport: ONC-RPC/XDR, COMPOUND, sessions, FH
         ├───> gitmnt-core       core: Vfs contract, Snapshot, caches, invariants
         └───> gitmnt-git        git access: refs, commits, trees, blobs (gix)

gitmnt-nfs    ──> gitmnt-core
gitmnt-core   ──> gitmnt-git
gitmnt-mount  ──> (no other workspace crates)
```

`gitmnt-mount` is a sibling of `gitmnt-nfs`, not a layer above it: the binary
wires the two together (starts `NfsServer` on loopback, then calls NetFS mount
for its port, and reverses the order on shutdown).

Rules:

- `gitmnt-core` depends only on `gitmnt-git` and std: no `gitmnt-nfs` or
  `gitmnt-mount` imports and no `NFS4ERR_*` constants. It carries no file-handle,
  cookie, generation or session types;
- `gitmnt-nfs` depends only on `gitmnt-core` (and no dev-dependency on
  `gitmnt-git`): it sees `Arc<dyn Vfs>` and `gitmnt_core` types, never git refs
  or object ids;
- core errors are the single enum `gitmnt_core::Error`; the exhaustive mapping to
  `nfsstat4` lives in the adapter (`vfs_status` in `gitmnt-nfs/src/nfs4/attr.rs`);
- OS mounting specifics live in `gitmnt-mount` (NetFS `unsafe` FFI and
  `diskutil`); protocol specifics live in `gitmnt-nfs`.

## 5. Crates

```text
Cargo.toml                  workspace (lints: unsafe_code = "deny", clippy all)
crates/gitmnt/              bin: CLI (cli.rs), lifecycle (run.rs), wiring of server + mount
crates/gitmnt-mount/        macOS: NetFSMountURLSync + diskutil unmount; non-macOS stubs
crates/gitmnt-nfs/          NFSv4.1 server: XDR, RPC, COMPOUND, sessions, TCP loopback
crates/gitmnt-core/         Vfs contract + Snapshot + caches + invariants + testing::MemVfs
crates/gitmnt-git/          repository access (gix); "fixture" feature for tests only
docs/architecture.md        this document
```

- `gitmnt-mount` compiles off macOS (stubs return `MountError::Unsupported`), and
  is the only crate that relaxes `unsafe_code = "deny"` (`#[allow(unsafe_code)]`
  in `src/lib.rs` for its FFI module). Everything else builds with `deny`.
- `gitmnt-nfs` and `gitmnt-core` library code is cross-platform. Their tests are
  **Unix-only**: fixture tests enable the `gitmnt-git/fixture` feature, whose
  test-repository builder uses `#[cfg(unix)]` APIs and a
  `#[cfg(not(unix))] compile_error!`.

## 6. The Vfs contract

Authoritative wording: the rustdoc on `Vfs` and its types in
`gitmnt-core`. This section summarises it accurately;
`gitmnt_core::invariants` checks the executable subset (see below).

Identifiers and constants:

- `pub type NodeId = u64`; `ROOT: NodeId = 0`; `u64::MAX` is reserved and never
  allocated; `NAME_MAX: usize = 255` (bytes per component).

Types (`Attr`, `DirEntry`, `Timestamp`, `StatFs`, `NodeKind`, `Error`):

- `NodeKind`: `File | Dir | Symlink`.
- `Attr { kind, size: u64, mode: u32, nlink: u32, uid: u32, gid: u32, mtime: Timestamp, change: u64 }`
  — `mode` includes POSIX file-type bits; `size` is file length, symlink-target
  byte length, or `4096` for directories in `Snapshot`; `Timestamp { secs: i64, nanos: u32 }`
  is an instant (`0 <= nanos < 1_000_000_000`).
- `DirEntry { name: String, id: NodeId, attr: Attr }` — `name` is one component
  (never empty, `.`, `..` or containing `/`), `attr` equals `getattr(id)`.
- `StatFs { block_size, total_bytes, free_bytes, total_files, free_files, name_max, fsid }`
  (all `u32`/`u64` per rustdoc): `block_size` and `name_max` are **not** advisory
  (`block_size != 0`, `name_max == NAME_MAX`); the other five are advisory. The
  NFS adapter only serialises `fsid` and `name_max` (§9).
- `Error`: `NotFound`, `NotDir`, `IsDir`, `NotSymlink`, `NameTooLong`, `ReadOnly`,
  `Stale`, `NotSupported`, `Io` (9 variants). `Vfs` has no mutating methods, so
  `Snapshot` never returns `ReadOnly` — it is produced by transports.

Methods of `pub trait Vfs: Send + Sync` (all take `&self`):

| Method | Contract |
|---|---|
| `root() -> NodeId` | Always `ROOT` (`0`) |
| `parent(node) -> Result<NodeId, Error>` | Default body returns `Err(NotSupported)`. `Snapshot` uses its `parents` table: parent of `ROOT` → `NotFound`, unknown `node` → `Stale` |
| `lookup(dir, name) -> Result<NodeId, Error>` | One component only: `""`, `.`, `..` or a name containing `/` → `NotFound`; name longer than `NAME_MAX` bytes → `NameTooLong`; non-directory `dir` (file or symlink — symlinks are never traversed implicitly) → `NotDir`; unknown `dir` → `Stale` |
| `getattr(node) -> Result<Attr, Error>` | Attributes of `node`; unknown `node` → `Stale` |
| `readdir(dir, after: Option<&str>, limit: usize) -> Result<Vec<DirEntry>, Error>` | Names sorted by bytes ascending, no duplicates. With `after = Some(a)` only entries with `name > a` (bytewise) are returned; `after` need not exist or fit `NAME_MAX` and is never an error. At most `limit` entries; `limit == 0` → `Ok([])`; any `usize` (including `usize::MAX`) is valid without preallocating `limit` slots. Non-dir `dir` → `NotDir` |
| `read(node, offset, buf: &mut [u8]) -> Result<usize, Error>` | Regular files only: dir → `IsDir`, symlink → `NotSupported`. Empty `buf` → `Ok(0)`. For readable files, before EOF fills `min(buf.len(), size - offset)` bytes (`0` never returned before EOF with non-empty `buf`); `offset >= size` → `Ok(0)`. In `Snapshot`, a blob over `MAX_BLOB_BYTES` (64 MiB) fails with `NotSupported` before offset bounds are checked (empty `buf` excepted). Unreadable/missing object → `Io` |
| `readlink(node) -> Result<String, Error>` | Symlink target (non-empty, UTF-8, byte length equals `Attr::size`); file/dir → `NotSymlink`; unknown `node` → `Stale` |
| `statfs() -> StatFs` | Never fails; `block_size != 0`, `name_max == NAME_MAX` |

Cross-cutting rules:

- Unknown `NodeId`s — including `u64::MAX` and ids never handed out by this
  filesystem — return `Error::Stale` in every method that takes a `NodeId`.
- `NodeId`s are unique within one snapshot and never reused for another node
  there. Because `Snapshot` derives them from path hashes without a
  per-snapshot salt, two different snapshots may assign the same number to the
  same path — do not pass a `NodeId` between snapshots expecting `Stale`.
- Locking: `Snapshot` synchronises its lookup tables only for table access; a
  normal `lookup`/`read` does not hold a table lock across reading git objects.
  Exception: building a `/rev/<sha>` subtree for the first time serialises on
  the dedicated `rev` mutex while reading that tree from git.

Checker (`gitmnt_core::invariants`): `check_invariants` and `check_invariants_at`
verify root identity, `Stale` on unknown ids, name-limit/error-code rules,
`statfs` non-advisory fields, `readdir` ordering/paging/`lookup` consistency,
`parent` of listed entries vs their listing directory plus `parent(root)`
(`NotFound`) and `parent(unknown)` (`Stale`) when `parent` is supported,
NodeId↔path bijection within one walk, `mode`/`nlink`/`nanos` rules and
`read`/`readlink` behaviour (full file contents compared up to `FULL_READ_LIMIT`
= 64 KiB). The checker does **not** check the `change` formula, `NodeId`
determinism or lock hold times, and plain `check_invariants` does not descend
into `/rev/<sha>` (pass such a node explicitly to `check_invariants_at`). Both
`Snapshot` and `testing::MemVfs` are tested against it; NFS test mocks are not.

## 7. Data model

**Snapshot pinning**:

- `Snapshot::open` (default mode) reads refs once and builds git trees for every
  pinned ref commit at start. Moving, creating or deleting refs afterwards does
  not change `/heads`, `/tags` or `/remotes`. Only commit OIDs and committer
  times are needed to pin; trees and nodes are expanded once into node tables.
- `Snapshot::open_rev` (`--rev`) makes the pinned commit's tree the filesystem
  root (`ROOT`); the `/heads`, `/tags`, `/remotes` and `/rev` directories do not
  exist at all.
- `/rev/<sha>` in default mode is resolved **lazily** on first `lookup` and
  cached in `rev_roots`; its nodes and parent links are then added to the node
  table and stay there. Existing node contents and attributes never change, but
  the set of nodes grows lazily and `statfs().total_files` reflects it.
- Snapshot immutability assumes git objects remain readable. An external
  `git gc`/prune after start can remove an object: reading an uncached blob
  whose object is gone fails with `Error::Io`, and `lookup` of an `/rev/<sha>`
  whose commit is gone fails with `Error::NotFound` (failed `/rev` lookups are
  not cached).

**NodeId allocation** (`Snapshot`):

- Allocated per path via FNV-1a-64 of the path bytes. `ROOT` and `u64::MAX` are
  never produced by `alloc`; collisions with already reserved/allocated ids
  increment a salt and rehash. `/rev` subtrees additionally try hash domains
  `1..=8` on collision with the existing node table, rebuilding the candidate
  subtree per attempt.
- Consequence: the same path always maps to its already assigned `NodeId`, and
  identical content at two different paths gets different `NodeId`s — but under
  hash collisions (or depending on the order of `/rev` resolutions) values can
  differ across snapshots. Rely on stability within a snapshot, not across it.

**`Attr` values in `Snapshot`**:

- `mtime` — committer time (seconds, `nanos = 0`) of the node's commit for git
  files/symlinks/directories and `/rev/<sha>` roots; for synthetic namespace
  directories (`/`, `/heads`, `/tags`, `/remotes` and intermediate `/`-buckets)
  it is `snapshot_time`: the maximum committer time across all pinned commits,
  or `0` when none were pinned.
- `change` — for git-backed nodes FNV-1a-64 of the git object id bytes
  (`oid_change`: blob oid for files/symlinks, tree oid for git directories). For
  namespace directories there is no git oid: `change` is hashed from child names
  and their `change` values at `open`. A node's `change` is constant within the
  snapshot; identical content at different paths shares `change`.
- `mode` — file type plus fixed permissions from the tree entry's kind and exec
  bit (git's rwx bits beyond exec are not stored): regular non-exec `0o100644`,
  regular exec `0o100755`, symlink `0o120777`, directory `0o040755`.
- `nlink` — `1` for files and symlinks; `2 + subdirectory count` for directories.
- `uid` / `gid` — owner user/group id of the repository directory from
  `fs::metadata` (`owner_ids`), or `(0, 0)` if metadata cannot be read or off
  Unix. Not the server process uid and not the RPC caller's credentials.

**Names, filtering and size limits** (applied when building trees, `build_tree`):

A component is usable iff it is non-empty, is not `.` or `..`, contains no `/`
or NUL and is at most `NAME_MAX` (255) bytes. A tree path is also capped at
`MAX_PATH_BYTES` = 1024 bytes (a deeper subtree is not descended into). Entries
are **omitted from the snapshot entirely** (absent from `readdir`; `Vfs::lookup`
by name fails with `NotFound`):

- names that are not valid UTF-8 or are not usable components;
- entries named `.git` at any depth (explicit filter);
- submodules (gitlink entries) — skipped completely, no placeholder directory;
- symlinks whose target is empty, not valid UTF-8, or whose target blob exceeds
  64 MiB;
- entries whose full namespace path would exceed `MAX_PATH_BYTES` (1024 bytes).

Note the protocol boundary: `Vfs::lookup` takes `&str`, so non-UTF-8 names cannot
be passed to it in Rust. An NFS client sending non-UTF-8 bytes (or `.`, `..`,
NUL) in `LOOKUP` is rejected in the NFS adapter before `Vfs` is called (§9).
Files larger than 64 MiB are *not* omitted from the namespace, but every `read`
on them fails with `NotSupported` (§6).

## 8. Namespace

Default mount root contains four directories:

```text
/heads/<branch>/…        local branches (branch fix/123 -> heads/fix/123)
/tags/<tag>/…            tags, peeled to commits
/remotes/<remote>/…      remote-tracking branches
/rev/<sha>/…             commits by full SHA-1; /rev itself does not list
```

- **`/heads`, `/tags`, `/remotes`** mirror the ref spaces below `refs/`. Putting
  the three spaces in separate roots avoids cross-kind collisions (branch `x`
  and tag `x` coexist).
- **Which refs are pinned** (`Repository::refs`): refs come from `gix`
  references sorted by `(space, name bytes)`. Skipped before `Snapshot` sees
  them: non-object/symbolic refs such as `refs/remotes/origin/HEAD`, ref names
  with unusable components (leading `.` or > 255 bytes), and tags that cannot be
  peeled to a commit within 10 hops (e.g. tags pointing at a blob or tree, or
  deeper tag chains). Tags that peel to a commit appear under `/tags` with that
  commit's tree. Further skipped by `Snapshot`: non-UTF-8 ref names and ref paths
  longer than `MAX_PATH_BYTES`.
- **Slashes in ref names**: a `/` in a branch or tag name creates intermediate
  namespace "bucket" directories, and the ref's commit tree sits at the leaf.
  A ref tree cannot double as a bucket: if one ref name is a prefix of another
  (`heads/a` and `heads/a/b`), the first in byte order (here the shorter name
  `a`) keeps `heads/a` and the other ref is **silently skipped** rather than
  merged into the tree. Both remain reachable via `/rev/<sha>`.
- **`/rev` and `<sha>` syntax**: `/rev` itself returns an empty `readdir` and
  resolves names via `lookup`. `/rev/<sha>` is an ordinary commit tree — it both
  lists and resolves. `<sha>` must be **exactly 40 lowercase hex digits of a
  commit SHA-1**: short SHA prefixes (unlike CLI `--rev`), uppercase hex, ref
  names and annotated-tag object SHAs (not peeled by `resolve_rev`) all fail with
  `NotFound`. A 64-hex SHA-256 name fails `ObjectId::from_hex` with
  `Error::NotSupported` (at Vfs level; SHA-256 repositories never open anyway).
- **New commits after mount**: commits made after start are invisible under
  `/heads/...`, but are reachable through `/rev/<full-commit-sha>` as long as
  their objects exist in the object database.

## 9. The NFSv4.1 adapter

- **Transport**: ONC-RPC over XDR on TCP on `127.0.0.1` only, ephemeral port,
  one port for everything (`bind` rejects non-loopback addresses). RPC program
  and procedure checks: non-NFS program → `ACCEPT_PROG_UNAVAIL`, procedures other
  than `NULL` and `COMPOUND` → `ACCEPT_PROC_UNAVAIL`; `COMPOUND` with
  `minorversion != 1` → `NFS4ERR_MINOR_VERS_MISMATCH`.
- **Modules**: `xdr.rs` (XDR primitives) and `rpc.rs` (RPC framing, record
  markers, `opaque_auth`) contain no filesystem logic. In `nfs4/`, `ops.rs`
  holds XDR argument decoders; `handle_compound` handles the leading `SEQUENCE`
  and the per-op loop, and `NfsServer::exec_op` dispatches on `opnum` with an
  explicit `match` (`dispatch.rs`). There is no separate data-driven operation
  table — the `match` arms are the dispatch definition.

Supported operations (can return `NFS4_OK`):

| Group | Operations and notable rules |
|---|---|
| sessions | `EXCHANGE_ID` (only `SP4_NONE` protection → `NOTSUPP` otherwise), `CREATE_SESSION` (callback sec flavors only `AUTH_NONE`/`AUTH_SYS`, else `NOTSUPP`), `DESTROY_SESSION`, `DESTROY_CLIENTID`, `BIND_CONN_TO_SESSION`, `RECLAIM_COMPLETE`, `SEQUENCE` — only valid as the **first** op in COMPOUND (a second `SEQUENCE` in the same COMPOUND gets `NFS4ERR_SEQUENCE_POS`); session setup enforces `ca_maxoperations` (`MAX_SERVER_OPERATIONS = 32`) |
| navigation | `PUTFH`, `PUTPUBFH`, `PUTROOTFH` (both set CFH to `Vfs::root()`), `GETFH` (`filehandle` attr too; mounts the root on macOS), `LOOKUP`, `LOOKUPP`, `SAVEFH`, `RESTOREFH` |
| reads | `OPEN` (no `create` → `ROFS` otherwise; write share access → `ROFS`; unsupported claim/open types → `NOTSUPP` or `ISDIR`/`SYMLINK`; issues a stateless `stateid` and moves CFH to the file), `READ` (stateid not validated), `CLOSE` (returns incremented `stateid`, no state stored), `READDIR` (returns `entry4` with `cookie = index + 3` and `name`/`attrs` from the bounded listing cache, `cookieverf` derived from `epoch`), `READLINK` (non-symlink CFH → `NFS4ERR_WRONG_TYPE`) |
| metadata | `GETATTR`, `ACCESS` (supports only `READ\|LOOKUP\|EXECUTE` = `0x23`; returns `supported & requested`), `SECINFO` and `SECINFO_NO_NAME` (return exactly one flavor, `AUTH_SYS`; `SECINFO` with a name resolves it via `Vfs::lookup` without following symlinks and maps failures like `LOOKUP` — missing child → `NOENT`, file CFH → `NOTDIR`, overlong name → `NAMETOOLONG`; CFH is cleared only on success), `VERIFY` and `NVERIFY` (unknown attributes in mask → `NFS4ERR_ATTRNOTSUPP`) |

Name validation at the NFS boundary (`check_component`, used by `LOOKUP` and
`SECINFO` before calling `Vfs`): name byte length > `maxname` → `NFS4ERR_NAMETOOLONG`;
non-UTF-8 bytes, empty name, `.`, `..`, `/` or NUL → `NFS4ERR_INVAL`. For `SECINFO`
with a name, `check_component` is followed by `Vfs::lookup` on the directory CFH:
a missing name returns `NFS4ERR_NOENT` without consuming CFH; on success CFH is
cleared per RFC. `Vfs::lookup` itself never resolves `.` or `..`; clients resolve
`..` via `LOOKUPP`.

Rejected operations:

- **Filesystem writes have explicit match arms** (not bare non-registration):
  `SETATTR`, `WRITE`, `CREATE`, `COMMIT`, `LINK`, `REMOVE`, `RENAME`,
  `LAYOUTCOMMIT` — plus `OPEN` with create/write. For write ops, the common
  `op_write_args_guard` checks **in order**: XDR argument decoding (`NFS4ERR_BADXDR`
  on malformed bytes) → CFH presence (`NFS4ERR_NOFILEHANDLE`) → **`NFS4ERR_ROFS`**.
- **Known but unsupported non-write operations** (22 ops: `LOCK`, `LOCKT`,
  `LOCKU`, `OPENATTR`, `OPEN_CONFIRM`, `OPEN_DOWNGRADE`, `DELEGPURGE`,
  `DELEGRETURN`, `RENEW`, `SETCLIENTID`, `SETCLIENTID_CONFIRM`,
  `RELEASE_LOCKOWNER`, `FREE_STATEID`, `GET_DIR_DELEGATION`, `GETDEVICEINFO`,
  `GETDEVICELIST`, `LAYOUTGET`, `LAYOUTRETURN`, `SET_SSV`, `TEST_STATEID`,
  `WANT_DELEGATION`, plus `BACKCHANNEL_CTL` in its own arm) return
  **`NFS4ERR_NOTSUPP`** without decoding their arguments.
- **Unknown / unhandled `opnum`** hits the fallback arm and returns result op
  `OP_ILLEGAL` with status **`NFS4ERR_OP_ILLEGAL` (`10044`)** — not `NOTSUPP`.
- A COMPOUND batch **stops at the first failed operation** and reports its
  status as the overall status.

So: the set of operations that can succeed is allow-listed in `exec_op`, while
refusals are explicit `match` arms returning `ROFS`/`NOTSUPP`/`OP_ILLEGAL` as
appropriate (plus `BADXDR`/`NOFILEHANDLE` precedence on writes). Only filesystem
mutations map to `ROFS`; session operations such as `DESTROY_SESSION` succeed.

`nfs_opnum4` names that do **not** exist in NFSv4.1: `READDIRPLUS`, `FSINFO`,
`FSSTAT`, `PATHCONF`, `GETROOTFH` are NFSv3 concepts and are not operations here.
Instead:

- `READDIR` already carries attributes per entry in `entry4.attrs` (the core
  method's `DirEntry.attr` is used, which is why it resembles v3 `readdirplus`
  without using that protocol name);
- size/FSINFO/FSSTAT/PATHCONF-like data is served via `GETATTR` attributes:
  `size`, `maxname` (`StatFs.name_max`), `numlinks`, `space_used` (reported as
  `Attr.size`), `fsid` (`{major = StatFs.fsid, minor = 0}`), etc. Note that
  `StatFs` capacity fields (`free_bytes`, `total_bytes`) are **not** exposed via
  `space_avail`/`space_total` — those attributes are not supported.

Error mapping (`gitmnt_core::Error` → `nfsstat4`, exhaustive `vfs_status`):

| `Error` | NFS status | `Error` | NFS status |
|---|---|---|---|
| `NotFound` | `NFS4ERR_NOENT` | `NameTooLong` | `NFS4ERR_NAMETOOLONG` |
| `NotDir` | `NFS4ERR_NOTDIR` | `ReadOnly` | `NFS4ERR_ROFS` |
| `IsDir` | `NFS4ERR_ISDIR` | `Stale` | `NFS4ERR_STALE` |
| `NotSymlink` | `NFS4ERR_WRONG_TYPE` (`10083`) | `NotSupported` | `NFS4ERR_NOTSUPP` |
| `Io` | `NFS4ERR_IO` | | |

`LOOKUPP` details: no CFH → `NFS4ERR_NOFILEHANDLE`; CFH not a directory →
`NFS4ERR_NOTDIR`. Otherwise it calls `Vfs::parent`: `Ok(p)` moves CFH to `p`,
`Err(NotFound)` → `NFS4ERR_NOENT`. `Snapshot` keeps a `parents` map
(`HashMap<NodeId, NodeId>`) built over directory children; `ROOT` has no parent
entry, so `..` at the export root returns `NOENT` and never leaves the root. A
different `Vfs` using the default `parent()` would get `NotSupported` → `NOTSUPP`.

- **File handle (`nfs_fh4` body, `nfs4/fh.rs`)**: exactly `FH_LEN = 16` bytes on
  the wire inside XDR `opaque<>` (so preceded by a 4-byte XDR length):
  bytes `0..4` `epoch: u32` (big-endian), bytes `4..12` `NodeId: u64`
  (big-endian), bytes `12..16` `reserved: u32 = 0` (four zero bytes). Handles
  are opaque to the client and there is no file-handle table on the server.
  - `PUTFH` checks in order: length is 16 and `reserved == 0` → else
    `NFS4ERR_BADHANDLE` (this check beats staleness); then `epoch` equality →
    mismatch gives `NFS4ERR_STALE`; then `vfs.getattr(node)` so an unknown
    `NodeId` also gives `NFS4ERR_STALE`.
  - `epoch` is computed once per `NfsServer` instance from system time
    (`as_secs() ^ subsec_nanos()`, minimum `1`). In the CLI each process run
    creates one `NfsServer` and mounts once (no in-process remount). The encoding
    is a pure function of `(epoch, NodeId)`, but the `epoch` value changes across
    process runs, so handles from a previous process run are rejected as stale
    (modulo rare 32-bit `epoch` collisions). `READDIR`'s `cookieverf` is also
    derived from `epoch`. Non-zero cookies with a mismatched `cookieverf` get
    `NFS4ERR_NOT_SAME`; reserved cookies `1` and `2` get `NFS4ERR_BAD_COOKIE`
    (checked before `cookieverf`).
- **READDIR pagination and listing cache**: `NfsServer` keeps a bounded LRU
  `readdir_cache: Mutex<ReaddirCache>` keyed by `(NodeId, cookieverf)` of complete
  directory listings (`Vec<DirEntry>`). On the first request for a directory it is
  read once in `Vfs::readdir(..., 64)` chunks (the cache lock is **never** held
  across `Vfs` calls); retained cache budget is `READDIR_CACHE_MAX_BYTES` = 32 MiB
  (charged from `size_of::<DirEntry>()`, `String::capacity()` and fixed per-entry
  overhead) and at most `READDIR_CACHE_MAX_LISTINGS` = 64 listings. In-flight
  readers hold an `Arc` to a listing that may concurrently be evicted from the
  map, so it lives until that page finishes encoding. Follow-up pages slice the
  cached vector at index `cookie - 2` in O(page size) with zero `Vfs` calls, and
  emit monotonic cookies `index + 3` (`0` start, `1`/`2` never emitted). There is
  no 65 536-cookie scan limit; cookies at or past EOF return `NFS4_OK`, an empty
  list and `eof = true`. `dircount`/`maxcount` hints/limits and `NFS4ERR_TOOSMALL`
  (when even one entry does not fit) apply as before. A directory whose listing
  exceeds 32 MiB is **not** retained: it falls back to a streaming chunk cursor
  with the same cookie formula and no cookie cap (memory bounded by one chunk).
- **COMPOUND reply size budgets** (`dispatch.rs`, RFC 5661 §2.10.6.4, §18.36):
  `ca_maxresponsesize` and `ca_maxresponsesize_cached` include the 24-byte
  accepted RPC reply header (`xid`, `msg_type`, `reply_stat`, verifier flavor +
  length, `accept_stat`) and exclude the 4-byte TCP record marker (the server
  negotiates `ca_headerpadsize = 0`). The internal `COMPOUND_REPLY_BUDGET` = 1 MiB
  also bounds the **total RPC reply payload including those 24 bytes** (so the
  record-marker-prefixed record is at most 1 MiB + 4 bytes, far below
  `MAX_RECORD_SIZE` = 2 MiB). Effective COMPOUND body cap is
  `min(1 MiB - 24, ca_maxresponsesize - 24)` (or just `1 MiB - 24` outside a
  session). `READ` and `READDIR` size their data against the remaining wire body
  budget while reserving 8 bytes for a trailing void error item (so they
  return short reads/pages instead of failing unnecessarily). Every successful
  `OpOutcome` is additionally checked centrally before being appended: if the
  resulting COMPOUND body would exceed the wire cap, that operation's result is
  replaced with a void-body `NFS4ERR_REP_TOO_BIG` (10066), overall status becomes
  10066 and the batch stops at that operation (previous OK results are kept).
  When `sa_cachethis = true` and the body fits the wire cap but exceeds
  `ca_maxresponsesize_cached` (`max_response_cached`), the offending operation
  and overall status become `NFS4ERR_REP_TOO_BIG_TO_CACHE` (10067); this compact
  error reply is force-cached in the `SEQUENCE` slot so slot retries replay it
  verbatim instead of returning `RETRY_UNCACHED_REP`.
- **Sessions and mutable server state**: besides `readdir_cache`, `NfsServer`
  holds `sessions: Mutex<SessionTable>` (and `vfs: Arc<dyn Vfs>`, immutable
  `epoch`). The session table contains client records (`owner`, verifier, `confirmed`,
  cached `CREATE_SESSION` reply, session list), session records (`clientid`,
  `sessionid`, negotiated channel attrs, up to `NUM_SLOTS` = 64 `SEQUENCE` slots
  with `last_seqid`, `initialized`, `in_flight` and cached reply bytes), and a shared cache
  budget of `MAX_TOTAL_CACHED_BYTES` = 32 MiB for replayed COMPOUND replies. A fresh
  slot starts at `last_seqid = 0`, `initialized = false`, so initial `seqid = 0` is
  `NFS4ERR_SEQ_MISORDERED` without changing slot state, while the first real request
  uses `seqid = 1`; after wraparound `u32::MAX -> 0` (`initialized = true`) a retry
  with `seqid = 0` is a normal retry (`Replay`/`Uncached`, or `DELAY` in flight).
  Bounds: `MAX_CLIENTS` = 1024 (counts individual client records, so one owner
  temporarily holding a confirmed and a pending-unconfirmed record uses two),
  `MAX_SESSIONS` = 1024, `MAX_SESSIONS_PER_CLIENT` = 16.
  `EXCHANGE_ID` record matching follows RFC 5661 §18.35.4 (`SessionTable::by_owner`
  maps an owner to `OwnerIndex { confirmed, unconfirmed }`):
  - Without `EXCHGID4_FLAG_UPD_CONFIRMED_REC_A`, a confirmed record with the same
    verifier returns the existing confirmed client unchanged. A repeated
    non-update `EXCHANGE_ID` while an unconfirmed record exists removes that
    unconfirmed record first (item 4 / item 5's reprocess strategy): if it was the
    only record a fresh unconfirmed `clientid` is issued; if a confirmed record
    also existed, the request is reprocessed against that confirmed one.
  - The server does not distinguish RPC principals (`SP4_NONE` on loopback), so
    a new verifier on a confirmed owner is treated as scenario 5 (client restart)
    rather than scenario 3 (collision, `CLID_INUSE` 10017). A new unconfirmed
    client is created with `replaces = old_clientid`, while the old confirmed
    record and all of its sessions keep serving `SEQUENCE`/`CREATE_SESSION`.
    Only the first successful `CREATE_SESSION` of the new client (never its
    `cs_cache` replay or a failed `CREATE_SESSION`) atomically confirms the new
    record, clears `replaces` and calls `evict_client(old_clientid)` under the
    same `SessionTable` mutex — old sessions then fail with `BADSESSION`, and the
    retired client ID with `STALE_CLIENTID`. Capacity eviction (`MAX_CLIENTS`)
    removes owner-index slots and clears any `replaces` links pointing to the
    retired client ID so no dangling mappings remain.
  - With `EXCHGID4_FLAG_UPD_CONFIRMED_REC_A` (`0x4000_0000`): a confirmed record
    with the matching verifier is left intact and returned confirmed (item 6);
    a confirmed record with a different verifier returns `NFS4ERR_NOT_SAME`
    (`10027`) without touching the record or its sessions (item 8); an owner
    with no confirmed record (including unknown owners and owners that only
    have an unconfirmed record) returns `NFS4ERR_NOENT` (`2`) and leaves any
    unconfirmed record intact (item 7). All of this happens inside the single
    `sessions` mutex critical section of `EXCHANGE_ID` / `CREATE_SESSION`.
  Per-COMPOUND context (`cfh`, `savedfh`, `seq_prefix_sid`) lives only for
  the duration of one request. File handles and `stateid` are **stateless**: `stateid` is
  constructed on `OPEN` from `epoch` and node info and echoed (with bumped seqid)
  by `CLOSE`; `READ`/`CLOSE` never look it up in a table.
- **Authentication**: `SECINFO`/`SECINFO_NO_NAME` advertise `AUTH_SYS`. On RPC
  calls the server accepts **any** `opaque_auth` flavor (`AUTH_SYS`, `AUTH_NONE`,
  or others) and checks only its XDR wrapper (flavor word, body up to 400 bytes,
  verifier length). `uid`/`gid`/groups/machine name in an `AUTH_SYS` body are
  never parsed or enforced (`Credentials::decode` is used only in tests).
  Rationale: a loopback-only read-only snapshot; access control comes from the
  mount itself (plus macOS TCC on the client side). The `uid`/`gid` reported in
  `Attr` come from the snapshot (§7), not from RPC credentials.
- **Attributes and client caching**: `GETATTR` and `READDIR` encode attributes in
  the intersection of the requested bitmap and `supported_attrs()`: `supported_attrs`
  (0), `type` (1), `change` (3), `size` (4), `fsid` (8, `minor = 0`), `filehandle`
  (19), `fileid` (20, `NodeId`), `maxname` (29, `StatFs.name_max`), `mode` (33,
  `Attr.mode & 0o7777` — type bits stripped per RFC), `numlinks` (35),
  `space_used` (45, equals `Attr.size`), `time_access` (47), `time_metadata` (52)
  and `time_modify` (53). All three times equal `attr.mtime` because the
  snapshot is immutable and has no separate ctime/atime tracking. From `StatFs`
  only `fsid` and `name_max` are read. Because nodes never change within a
  snapshot, the client's attribute cache can be held long: CLI mounts with
  `actimeo=60` by default.

## 10. Mount (macOS)

- **Mechanism**: `NetFSMountURLSync` (NetFS.framework) called from `gitmnt-mount`
  (`ffi.rs` is the single `unsafe` module). Mounting runs as the user via the
  system `NetAuthSysAgent`; `/sbin/mount_nfs` and `NetAuthSysAgent` are not
  setuid. `NetFSMountURLSync` receives the URL, mountpoint path, NULL arguments,
  `open_options` and `mount_options` CF dictionaries, and an out array of mount
  points (`MountedVolume` tracks the returned mount path).
- **Mount URL** (built in `gitmnt-mount`): path is the root `/` (there is no
  `<export>` path segment); options are URL query tokens separated by `?`:

  ```text
  nfs://127.0.0.1:<port>/?options=vers=4.1?options=proto=tcp?options=port=<port>?options=actimeo=60
  ```

  Why the unusual `?options=...?options=...` form: the macOS NetFS NFS plugin
  splits the query string on `?` and passes each `options=...` token as a
  separate `-o` flag to `/sbin/mount_nfs`, so comma-separated options inside one
  token do not work. `vers=4.1`, `proto=tcp` and `port=` are always passed;
  `actimeo=` is passed only when `MountSpec` sets `actimeo_secs` (CLI default:
  `60` seconds; builder default and bench: unset). **`nolocks` is deliberately
  not passed** — `mount_nfs` rejects `nolocks` for NFSv4 with `EINVAL` — and
  `rsize`/`wsize` are left at client defaults.
- **NetFS option dictionaries** (`MountSpec`): open options include
  `AllowLoopback`, `ForceNewSession`, `NoUserPreferences`, `AlternatePort` and
  `UIOption = "NoUI"`; mount options include `MountFlags = 0x19` (read-only,
  nosuid, nodev), `SoftMount = false` (hard mount) and `MountAtMountDir = true`.
- **Unmount** (`unmount_path` / `unmount_path_with_force`): runs a subprocess
  **`/usr/sbin/diskutil unmount <path>`** (with `force` → `diskutil unmount force
  <path>`), not `unmount(2)` and not a NetFS unmount call. On clean shutdown the
  binary unmounts **first** (while the NFS server is still alive to serve the
  client's final requests), then stops the TCP server (`server.shutdown()`), then
  exits with code 0. `MountedVolume::Drop` also calls non-force `unmount_path` if
  not already marked unmounted.
- **Signals** (`ctrlc` with feature `termination` in `gitmnt`):
  - Handlers for `SIGINT`, `SIGTERM` and `SIGHUP` are installed after TCP bind
    and `Snapshot` build, before `NetFSMountURLSync`. A signal arriving during
    mounting is queued and handled right after `mount` returns.
  - First signal → normal clean-unmount path. A **second signal of any of those
    three types** → immediate `std::process::exit(130)` without waiting for or
    running unmount.
- **Leftover mounts exist**: contrary to "process dies → volume is gone", a
  leftover mount with a dead server is possible when:
  1. the process gets `SIGKILL`;
  2. a second signal forces `exit(130)` before unmount finishes;
  3. `diskutil unmount` fails on shutdown: `MountedVolume` sets `unmounted = true`
     before running `diskutil` (so `Drop` does not retry), the process still
     shuts down the server and exits with code 1 — leaving a hard, read-only
     mount with no live server.
  Recovery from another shell: `gitmnt unmount <MOUNTPOINT>` (runs non-force
  `diskutil unmount`; no `--force` flag on the CLI subcommand) or
  `diskutil unmount force <MOUNTPOINT>`. Because the mount is hard
  (`SoftMount = false`), local processes touching an orphaned mount may hang or
  block in kernel RPCs until it is unmounted.
- **Mount path restrictions**: NetFS refuses mountpoints inside TCC-protected
  directories (`EPERM`) and symlinked paths such as `/tmp` (`ELOOP`); use a real
  path like `~/mnt/<name>`. Local `ls`/`cat` also need "Network Volumes" TCC
  permission (`README.md`).

## 11. Caches and performance

- **What is cached and what is not** (exact state in `Snapshot`):
  - *Expanded node tables* (built eagerly for pinned ref trees, lazily per
    `/rev/<sha>`): `nodes: HashMap<NodeId, Node>` (where `Node` holds `Attr` and
    a body), and for directories `children: BTreeMap<String, NodeId>` (component
    name → `NodeId` within that parent). There is **no** separate "path →
    NodeId" lookup map and no parsed-tree cache by git oid: `lookup` walks
    component by component through `children` maps, and two refs sharing a git
    tree materialise separate per-path nodes.
  - *Parent map*: `parents: HashMap<NodeId, NodeId>` for `parent()`/`LOOKUPP`.
  - *Resolved `/rev` roots*: `rev_roots: HashMap<ObjectId, NodeId>` caches each
    successfully resolved `/rev/<sha>` root once built; failed `/rev` lookups
    are **not** cached (each retry calls `repo.commit(oid)` again — no
    negative-lookup cache anywhere).
  - *Blob cache*: a whole-blob LRU keyed by blob `ObjectId`, storing the entire
    uncompressed blob behind `Arc` (`Vec<u8>`). Budget: 64 MiB
    (`BLOB_CACHE_BYTES`) charging 96 bytes of entry overhead each
    (`BLOB_ENTRY_OVERHEAD`), and at most `BLOB_CACHE_ENTRIES` = 65,536 entries.
    Entries whose charged size exceeds the byte budget are not cached. It is
    **not a page cache**: reading 4 KiB from an uncached 50 MiB file decompresses
    the whole 50 MiB blob (and files over `MAX_BLOB_BYTES` = 64 MiB are refused
    before fetching).
  - *Temporary build-time maps* (pinned `commits` by commit oid and `blob_size`
    memoization during `open`) live only during construction and are dropped.
- **Eviction vs invalidation**: cached blob entries are evicted on capacity/LRU
  pressure (re-reading re-fetches from git). Because content for a given blob
  oid never changes, eviction never requires invalidating correctness — data
  invalidation does not exist.
- **Object access**: `gix` runs in-process (`ThreadSafeRepository` converted to a
  thread-local handle per call). Pack files and indexes stay mapped in memory via
  `mmap` (`gix-pack`), and reads never spawn a `git` process (the only
  `git` binary invocation in `gitmnt-git` is the `fixture` test helper). Cache
  hits do not even touch the object database.
- **`statfs` values** (`Snapshot::statfs`): `block_size = 4096`,
  `total_bytes = free_bytes = 1 TiB` (`REPORTED_CAPACITY = 1 << 40`), `total_files`
  = current node count, `free_files = 0` ("nothing is free to allocate"),
  `name_max = 255`, `fsid = self.epoch` (FNV-1a hash of all pinned refs with field
  lengths mixed in, or the commit-derived value in `open_rev`). Two mounts of the
  same pinned refs get the same `fsid` — `fsid` is stable per content snapshot,
  not unique per mount instance. As noted in §9, the NFS transport only uses
  `fsid` and `name_max` from `StatFs`; the capacity numbers never reach NFS
  clients today.

## 12. Testing

Tests run on Unix (the `fixture` feature is Unix-only). Commands:

```sh
cargo test --workspace
GITMNT_LIVE_MOUNT=1 cargo test -p gitmnt --test e2e_live_mount -- --nocapture
```

| Level | Location | What it checks |
|---|---|---|
| Unit tests (`src`) | `gitmnt-core/src/lib.rs`, `gitmnt-nfs/src/*`, `gitmnt/src/run.rs` | `Error` display/`std::error::Error`, `NodeId`/`NAME_MAX` constants, default `parent` = `NotSupported`, struct derives; XDR/RPC/fh/session internals (`NfsServer`, `SignalTracker` signal-count state machine, etc.). No fixture repos here |
| Invariant checker | `gitmnt-core/src/invariants.rs` + `gitmnt-core/tests/invariants.rs` | Executable contract subset (§6) run against `Snapshot` on fixtures, `testing::MemVfs` and adversarial `Vfs` wrappers (e.g. ignoring staleness, name limit edge cases) |
| Fixture VFS tests (integration tests of `gitmnt-core`) | `gitmnt-core/tests/snapshot.rs`, `open_rev.rs` | `lookup`/`readdir`/`read`/`readlink` on fixture repos: symlinks, exec bit, empty file, unicode names (`café.txt`), nested branch `fix/ui` (spaces in filenames are tested in `gitmnt-git/tests/repo.rs`, not here), `.git` entries filtered (incl. nested), gitlink/submodule skipping, non-UTF-8 names skipped, size limits, namespace layout, `open_rev` single-commit root, error codes |
| Golden byte tests | `gitmnt-nfs/tests/{xdr_golden,rpc_golden,compound_golden}.rs` | Exact request bytes → exact response bytes: XDR primitives and edge cases, RPC framing/`AUTH_SYS` parsing, COMPOUND ops and error bytes (`ROFS`, `NOENT`, `NOTDIR` and `STALE` via hex literals, `NOTSUPP`, `BADHANDLE`, `OP_ILLEGAL` and precedence such as `BADHANDLE` before `STALE`) |
| NFS over TCP tests | `gitmnt-nfs/tests/tcp_server.rs` | Real loopback TCP server (`TcpServer`): sessions/COMPOUND, `PUTFH`/`READ`/`READDIR`, connection limits, clean shutdown against `Vfs` mocks |
| Git layer tests | `gitmnt-git/tests/` | Refs spaces and names, peeling tags, repo handles, object/tree/blob reading via `gix` on fixture repositories |
| CLI tests (non-mounting paths) | `gitmnt/tests/cli.rs` | Help/version/bad-option exit code 2, `unmount` of an unmounted path exit 1, mounting onto a file fails synchronously with exit 1 (real `NetFSMountURLSync` error path) |
| TCP end-to-end | `gitmnt/tests/e2e_server.rs` (+ `tests/common/`) | In-process `NfsServer` over TCP serving a `Snapshot` of a fixture repo: client walks refs, reads files and links via NFS and compares against git |
| Live NetFS mount (opt-in, macOS) | `gitmnt/tests/e2e_live_mount.rs` (`GITMNT_LIVE_MOUNT=1`) | Spawns `gitmnt` binary on a fixture repo; checks volume presence and read-only/nfs flags in the mount table (`/sbin/mount`), finds its port via `lsof`, verifies full content against git **through a loopback NFS client** (not mount paths, because TCC Network Volumes blocks them), sends `SIGINT` and checks exit (code 0 or 130) and disappearance from the mount table; forces unmount cleanup on failure |
| Benchmarks (manual example, not a test) | `gitmnt` | One `NfsServer` and **one** `Snapshot` stay alive behind one live NetFS mount for the whole run. A separate raw TCP client measures over loopback (avoiding kernel NFS client cache distortion): NetFS mount time; two full recursive walks from `/` (`READDIR` + `LOOKUP`/`GETFH` + `GETATTR`, pass 1 then pass 2 on the **same** snapshot/server — not a fresh snapshot and not `ls -lR`); `stat` (`LOOKUP`+`GETATTR`) and `READ` (first 4 KiB) latencies at p50/p95/p99; RSS of the combined bench process via `ps` after mount and after walks. Cleanup uses forced unmount |

Signal-lifecycle note: `SignalTracker` counting is unit-tested, and live `SIGINT`
is covered by the opt-in live-mount test (which tolerates exit code 0 or 130).
Dedicated automated tests for `SIGTERM`, `SIGHUP` or a second-signal exit-130
path are not currently present.

## 13. Invariants (for contributors)

Rules that must survive future changes (layering rules are in §4 and are not
repeated here):

1. **Immutability of created content**: a created node's attributes and content
   never change for the life of a snapshot. Only `/rev/<sha>` resolution may
   append new nodes/parent links (`rev_roots`), once per commit oid. Blob-cache
   evictions are capacity-only.
2. **NodeId discipline**: `ROOT = 0` and `u64::MAX` are never allocated as normal
   nodes; a NodeId handed out by a snapshot is never reassigned to another node
   of that snapshot. Do not add cross-snapshot NodeId assumptions without
   mixing snapshot identity into `NodeId`.
3. **Read-only at both layers**: `Vfs` stays free of mutating methods (so
   `Snapshot` never emits `Error::ReadOnly`); `gitmnt-nfs` refuses filesystem
   mutations with `NFS4ERR_ROFS` (after `BADXDR`/`NOFILEHANDLE` checks on write
   ops), refuses listed unsupported ops with `NFS4ERR_NOTSUPP` and unknown ops
   with `NFS4ERR_OP_ILLEGAL` — the `exec_op` match remains exhaustive over
   supported behavior.
4. **Bounds at untrusted boundaries**: component names ≤ `NAME_MAX` (255) bytes
   and paths ≤ `MAX_PATH_BYTES` (1024) in the core; blobs materialised for
   `read` capped at `MAX_BLOB_BYTES` (64 MiB); RPC opaque_auth bodies capped at
   400 bytes; `bitmap4` capped at 8 words (256 bits) in `gitmnt-nfs`. Never
   preallocate from an untrusted client-supplied `limit` or `count` without a
   bound.
5. **Unsafe code**: `unsafe_code = "deny"` stays workspace-wide; the only
   exemption is the `gitmnt-mount` FFI module (`NetFSMountURLSync` bindings).
6. **Contract changes travel together**: changing `Vfs` behavior requires
   updating its rustdoc (`gitmnt-core/src/lib.rs`), the §6 summary here, the
   checker `gitmnt_core::invariants` (where executable) and this document's
   affected sections. When referencing this document from rustdoc, use its
   section numbers (§6 = Vfs contract, §8 = Namespace, §9 = NFS adapter).
