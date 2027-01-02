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
- lazy, shallow loading of git trees: `open`/`open_rev` read no `tree` object,
  a directory's template is read on its first access and blob sizes and
  symlink target checks on its first materialisation, alongside lazy
  resolution of `/rev/<sha>` subtrees and lazy reads of blob contents from git
  objects (nothing written to a working directory);
- background fetch of remote-tracking branches and in-place `/remotes`
  hot-swap for default mounts (never for `--rev` mounts, §8);
- lifecycle: the volume lives while the server process keeps it mounted;
  `SIGINT` and `SIGTERM` trigger unmount and `SIGHUP` triggers an on-demand
  `/remotes` refresh (see §10 for force-exit and leftover-mount cases).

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
| D3 | Read-only snapshot, versioned generations | A snapshot is immutable within a generation, generations are ordered, and node ids are never reused for different content (data-model rule, §7). Live updates swap only the `/remotes` overlay generation (`refresh_remotes`); `/heads`, `/tags`, `/rev` and `--rev` stay pinned. Within a generation nothing changes; filesystem mutations are refused by the transport (`NFS4ERR_ROFS`) |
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
crates/gitmnt-core/         Vfs contract + Snapshot + caches + invariants; "test-support" feature exposes testing::MemVfs for tests
crates/gitmnt-git/          repository access (gix); "fixture" feature for tests only
docs/architecture.md        this document
```

- `gitmnt-mount` compiles off macOS (stubs return `MountError::Unsupported`), and
  is the only crate that relaxes `unsafe_code = "deny"` (`#[allow(unsafe_code)]`
  in `src/lib.rs` for its FFI module). Everything else builds with `deny`.
- `gitmnt-nfs` and `gitmnt-core` library code is cross-platform. Their tests are
  **Unix-only**: fixture tests enable the `gitmnt-git/fixture` feature, whose
  test-repository builder uses `#[cfg(unix)]` APIs and a
  `#[cfg(not(unix))] compile_error!`. The `testing::MemVfs` test double lives
  behind the `gitmnt-core/test-support` feature, enabled via dev-dependencies.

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
| `parent(node) -> Result<NodeId, Error>` | Default body returns `Err(NotSupported)`. `Snapshot` reads the inline `parent` field: parent of `ROOT` → `NotFound`, unknown `node` → `Stale` |
| `lookup(dir, name) -> Result<NodeId, Error>` | One component only: `""`, `.`, `..` or a name containing `/` → `NotFound`; name longer than `NAME_MAX` bytes → `NameTooLong`; non-directory `dir` (file or symlink — symlinks are never traversed implicitly) → `NotDir`; unknown `dir` → `Stale` |
| `getattr(node) -> Result<Attr, Error>` | Attributes of `node`; unknown `node` → `Stale` |
| `readdir(dir, after: Option<&str>, limit: usize) -> Result<Vec<DirEntry>, Error>` | Names sorted by bytes ascending, no duplicates. With `after = Some(a)` only entries with `name > a` (bytewise) are returned; `after` need not exist or fit `NAME_MAX` and is never an error. At most `limit` entries; `limit == 0` → `Ok([])`; any `usize` (including `usize::MAX`) is valid without preallocating `limit` slots. Non-dir `dir` → `NotDir` |
| `read(node, offset, buf: &mut [u8]) -> Result<usize, Error>` | Regular files only: dir → `IsDir`, symlink → `NotSupported`. Empty `buf` → `Ok(0)`. For readable files, before EOF fills `min(buf.len(), size - offset)` bytes (`0` never returned before EOF with non-empty `buf`); `offset >= size` → `Ok(0)`. In `Snapshot`, a blob over `MAX_BLOB_BYTES` (64 MiB) fails with `NotSupported` before offset bounds are checked (empty `buf` excepted). Unreadable/missing object → `Io` |
| `readlink(node) -> Result<String, Error>` | Symlink target (non-empty, UTF-8, byte length equals `Attr::size`); file/dir → `NotSymlink`; unknown `node` → `Stale` |
| `statfs() -> StatFs` | Never fails; `block_size != 0`, `name_max == NAME_MAX` |
| `dir_version(dir) -> Option<u64>` | Default body returns `None` so existing `Vfs` implementations need not implement it. `Snapshot` returns `Some(node.version)` for directories and `None` for non-directories or unknown `dir` |
| `generation_view() -> Option<Arc<dyn Vfs>>` | Default body returns `None`, telling callers to use the filesystem itself. `Snapshot` returns a `Vfs` view pinned to the generation current at the moment of the call (requires `Snapshot::bind_arc` on the owning `Arc<Snapshot>`) |

Cross-cutting rules:

- Unknown `NodeId`s — including `u64::MAX` and ids never handed out by this
  filesystem — return `Error::Stale` in every method that takes a `NodeId`. An
  earlier materialised `NodeId` also returns `Stale` once its generation and
  every materialised parent holding it are gone, and a superseded `/remotes`
  `NodeId` returns `Stale` for unpinned lookups once overlay compaction prunes
  it (§7); its `NodeId` is still never reused.
- `NodeId`s are unique within one snapshot and never reused for different
  content, within or across generations. `Snapshot` allocates them from one
  monotonic counter shared by all generations of that snapshot, so the same
  build order assigns the same numbers in two identical snapshots, but
  cross-generation node identities are never recycled. Do not pass a `NodeId`
  between snapshots expecting `Stale`.
- Locking: `Snapshot` node-table reads are **lock-free** — readers load the
  current generation (`ArcSwap`) and search its immutable `HashMap` overlays,
  or load an `ArcSwapOption` slot in the materialised-node slab cache. No lock or mutex is
  held across an object-database read, including first-time `/rev/<sha>`
  resolution (`commit`, tree templates and symlink checks are read before any
  short cache-map lock is taken). Each `Snapshot` `Vfs` method loads the current
  generation once and resolves all of its node lookups against that pinned
  generation, so a single call (for example `readdir`) never mixes two
  generations. Multi-operation NFS `COMPOUND` requests go one step further and
  pin one generation for the whole `COMPOUND` via `generation_view` (§9).
  Node-table reads never hold a lock across object database access; object
  reads load the current `Repository` handle from `repo: ArcSwap<Repository>`.

Checker (`gitmnt_core::invariants`): `check_invariants` and `check_invariants_at`
verify root identity, `Stale` on unknown ids, name-limit/error-code rules,
`statfs` non-advisory fields, `readdir` ordering/paging/`lookup` consistency,
`parent` of listed entries vs their listing directory plus `parent(root)`
(`NotFound`) and `parent(unknown)` (`Stale`) when `parent` is supported,
NodeId↔path bijection within one walk, `mode`/`nlink`/`nanos` rules and
`read`/`readlink` behaviour (full file contents compared up to `FULL_READ_LIMIT`
= 64 KiB). Cross-generation rules are checked separately by
`check_generation_invariants(prev, next)` (§7): no `NodeId` listed in `prev`
answering `Stale` in `next`, no `NodeId` reuse across path/kind, unchanged file
attributes behind an unchanged `NodeId` (including old handles), and directory
`change`/`dir_version` changing iff the child set or a child's version changes.
The checker never relaxes that rule, so it is run on pairs whose `next` still
holds every `prev` node (non-compacting swaps, or when no `prev` `/remotes` node
was pruned from `next`); after compaction prunes superseded `/remotes` nodes,
post-compaction checks use `check_invariants` on the new view and
`check_invariants_at` on pinned old subtrees.
The checkers do **not** check lock hold times,
and plain `check_invariants` does not descend into `/rev/<sha>` (pass such a
node explicitly to `check_invariants_at`). Both
`Snapshot` and `testing::MemVfs` are tested against it; NFS test mocks are not.

## 7. Data model

**Snapshot pinning**:

- `Snapshot::open` (default mode) reads refs once and creates thin nodes only
  for the synthetic namespace and for each ref tree's root (referencing its
  `tree_oid`); it reads **no** git `tree` objects and builds no `TreeTemplate`s
  at open time. Moving, creating or deleting refs afterwards does not change
  `/heads`, `/tags` or `/rev`; `/remotes` changes only through
  `Snapshot::refresh_remotes` (§8).
- `Snapshot::open_rev` (`--rev`) exposes the pinned commit's root `tree_oid`
  directly as the filesystem root (`ROOT`); the `/heads`, `/tags`, `/remotes`
  and `/rev` directories do not exist at all, and no tree object is read at open.
- **Lazy directory loading (#1)**: each `TreeDir` node holds its `tree_oid` and
  loads that single shallow `TreeTemplate` (one `repo.tree` read, no recursion)
  from the snapshot's `templates` cache on first `lookup`/`readdir`/`getattr` of
  the directory. Thin children are materialised once per directory instance
  (`OnceLock<TreeChildren>`) into the lock-free node slab cache and the parent's
  `TreeChildren` from that directory's enriched entries. The first
  materialisation of a directory computes its blob facts — file sizes and
  validated symlink target lengths — for **that directory only**, cached once
  per template in `OnceLock<Enriched>` as a size array aligned index-by-index
  with `raw`; no `blob_size` calls at open.
  `TreeDir` `nlink` is computed from the shallow template's child directory
  names and cached in `OnceLock`, so `readdir` and `getattr` always agree — at a
  price: because every `DirEntry.attr` carries the child directory's `nlink`,
  `readdir` of a directory additionally loads the shallow template of **each
  listed child directory** (one `repo.tree` per listed subdirectory, bounded by
  the listing page size `limit`). A full recursive walk does not pay for this,
  because it needs those child templates anyway when it descends; the extra
  reads fall only on a listing that never descends. Exact `nlink` is kept
  deliberately: substituting a placeholder would make `readdir` entry
  attributes differ from `getattr` (the `attr == entry.attr` invariant of
  `check_invariants`), so a child tree that cannot be read fails the whole
  listing with `Error::Io` instead (see the object-availability bullet below).
  Once materialised, a node's attributes and content never change (immutable
  git objects keyed by OID guarantee snapshot consistency).
- `/rev/<sha>` in default mode is resolved **lazily** on first `lookup` and
  cached in `rev_roots`; its root node is a snapshot-global node kept in the
  slab cache and held alive by `rev_roots` (so never reaped), rather than a
  generation `delta` entry. Consequently `lookup` returns a `NodeId` that
  resolves via `getattr` on the same `Vfs` — including a `Vfs` view pinned to
  an older generation — and resolving `/rev` does not publish a generation.
- Snapshot immutability assumes git objects remain readable. An external
  `git gc`/prune after start can remove an object: reading an uncached blob
  whose object is gone fails with `Error::Io`, and `lookup` of an `/rev/<sha>`
  whose commit is gone fails with `Error::NotFound` (failed `/rev` lookups are
  not cached). A missing or damaged `tree` object (pruned by `git gc`, absent
  in a partial clone, broken repository) does not fail `Snapshot::open` or
  `open_rev` either: it surfaces as `Error::Io` from the operation that first
  needs that tree — `lookup`, `readdir` or `getattr` of the directory, and also
  `readdir` of its parent, since every `DirEntry.attr` carries the child
  directory's `nlink`. A failed template read caches nothing, so once the
  object is readable again (for instance after a fetch) a later call can
  succeed.

**Data-model rule** (normative):

- **Immutable by OID** (blob, tree, commit) is shared through `Arc`:
  `Arc<TreeTemplate>` is keyed by `tree_oid` in `templates` and is **shallow**:
  `raw` holds the directory's own entries sorted by name bytes — name, kind,
  mode, version and, as body, the child `tree_oid` (not a child template `Arc`)
  or the backing blob oid. `raw` carries no size: it alone feeds `nlink`
  (`nlink_at`) and serves as the input of enrichment. `enriched`
  (`OnceLock<Enriched>`) holds only the blob facts, aligned index-by-index with
  `raw`: `Some(size)` for an exposed entry (file blob size, validated symlink
  target length, `DIR_SIZE` for a directory) and `None` for an entry the
  directory does not expose. It is computed once per template, on the first
  materialisation of any directory backed by that `tree_oid`, so entry names
  and versions are never duplicated. `lookup` and `readdir` materialise the thin
  children by zipping the two (`TreeTemplate::listed`), which keeps `raw`'s
  name-byte order for binary search and cursor paging.
- **Dependent on path, ref or time** (`NodeId`, `parent`, `mtime`, namespace
  kind) is thin and versioned: `Node { id, parent, mtime, version, body }`.
- **`version` is the single input** for `Attr::change` and for readdir cookie
  verifiers.

**Generations and `NodeId` allocation** (`Snapshot`):

- A generation is `(prev: Option<Arc<Generation>>, delta: HashMap<NodeId, Arc<Node>>)`;
  lookup checks `delta` first and then `prev`. The current generation is kept in
  an `ArcSwap<Generation>`: a swap is an atomic compare-and-swap loop (`rcu`)
  that rebuilds over the winning generation on a lost race, so concurrent
  writers never lose a `delta`, and old generations stay alive through `Arc`
  refcount for pinned views and open handles (no manual ring of generations).
  Overlay chains are bounded to `MAX_GENERATION_DEPTH` = 3 generations and
  compacted by rebuilding a flat `HashMap` that keeps every non-`/remotes` key
  and every live `/remotes` node but drops superseded `/remotes` bucket/leaf
  nodes no longer reachable from the new `/remotes` (adjusting `node_count`
  by the number of dropped ids not held in the slab). Unpinned lookups of
  pruned ids then return `Stale` (NFS `NFS4ERR_STALE`); `PinnedSnapshot` views
  pin their own `Arc<Generation>` chain and keep reading old nodes without
  `Stale`. Overlays power namespace hot-swap (#3) and model tests; resolved
  `/rev` roots are snapshot-global nodes in the slab cache, so resolving `/rev`
  does not install a generation.
- The node table consists of the current generation chain plus a lock-free
  `NodeSlab` cache (`ArcSwapOption` slots in segments published via `ArcSwap`)
  holding materialised thin tree nodes that are also owned by their parent
  directory's `TreeChildren`. A `reap` pass drops slab entries whose node has
  no other strong owner (`Arc::strong_count == 1`), so nodes of generations
  that are no longer referenced — and the child subtrees their `OnceLock`
  held — are freed together. Reaping runs incrementally after generation
  installs and directory materialisation. The slot pointer array itself is
  indexed by monotonic `NodeId`, so empty slots cost a null pointer each; slot
  indices are never reused for another node. Parent links live inline on
  `Node`; no separate parent map is maintained.
- `NodeId` comes from a monotonic counter shared across all generations of the
  snapshot (`1, 2, …`); `ROOT` is fixed at `0` and `u64::MAX` is never handed
  out. The counter saturates on exhaustion instead of wrapping to `ROOT`.
  A `NodeId` is never reused for different content within or across
  generations. Git-backed nodes (files, symlinks, tree directories, ref roots)
  keep their `NodeId` immutable across generations — an updated tree root or
  changed child gets a **new** `NodeId`, while old nodes keep resolving as long
  as their generation (or an `Arc<Generation>` view pinning it) stays alive.
  Once a generation is unreferenced by any live handle, its materialised
  children may be reaped from the slab and then answer `Error::Stale`. Synthetic
  namespace containers on a
  changed path (`ROOT`, `/remotes`, intermediate buckets) may be overlaid in
  `delta` under their existing `NodeId` so `lookup` from `ROOT` reaches the new
  children; their `version` and `change` then change by the rule below.

**Directory `version` and cookie verifiers**:

- File/symlink `version` is a hash of `(blob oid, mode)`; a git tree directory's
  `version` (`tree_version`) is FNV-1a over its `tree_oid` bytes — a git `tree`
  oid already commits to the entire recursive child set, so this needs no tree
  read at open while still changing iff any descendant changes; a synthetic
  namespace directory's `version` is computed bottom-up from its actual
  children (`dir_version`). `Attr::change` of every node equals its `version`, so
  `change` changes iff `version` changes. For a directory `version` — and thus
  `change` — changes exactly when its child name set or a child's version
  changes, including synthetic namespaces under a generation swap.
- NFS `READDIR` takes its `cookieverf` from `Vfs::dir_version` when it returns
  `Some` (`version.to_be_bytes()` for `Snapshot`), and falls back to the
  server-wide epoch-derived verifier when `dir_version` is `None`. A non-zero
  cookie with a non-matching `cookieverf` is rejected with `NFS4ERR_NOT_SAME`
  (RFC 5661 §18.23.3), so paging never resumes on a changed listing. The
  server-side readdir cache is keyed by `(NodeId, cookieverf)` and never serves
  entries from a superseded generation under a new verifier.

**`Attr` values in `Snapshot`**:

- `mtime` — committer time (seconds, `nanos = 0`) of the node's commit for git
  files/symlinks/directories and `/rev/<sha>` roots; for synthetic namespace
  directories (`/`, `/heads`, `/tags`, `/remotes` and intermediate `/`-buckets)
  it is `snapshot_time`: the maximum committer time across all pinned commits,
  or `0` when none were pinned.
- `change` — equals the node's `version` (see the `version` rule above): for
  files/symlinks it is derived from `(blob oid, mode)` so identical files share
  `change`; for git tree directories from `tree_oid` and for synthetic
  namespace directories from child names and child versions, constant within a
  generation. `version` is its single input.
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
  and tag `x` coexist). `/heads` and `/tags` stay pinned for the whole mount;
  `/remotes` is updated in place by generation hot-swap (below).
- **Which refs are read** (`Repository::refs`): refs come from `gix`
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
  their objects exist in the local object database. Local branch and tag refs
  (`refs/heads/*`, `refs/tags/*`) are never updated by background fetch, so
  `/heads` and `/tags` cannot move. Remote-tracking refs (`refs/remotes/*`) and
  the `/remotes` namespace **do** move after a background fetch (below).
- **Background fetch** (default mounts without `--no-fetch` only; `--rev` and
  `--no-fetch` mounts never fetch or start a refresh worker, and `/remotes`
  stays as of mount time):
  - Mount returns from local state immediately; a dedicated single-flight
    worker thread performs fetches. One pass is kicked off right after signal
    handlers are installed (before mounting completes), and `SIGHUP` requests
    additional passes. At most one pass runs at a time and triggers arriving
    during a pass coalesce into at most one follow-up pass.
  - Remote selection: the `origin` remote when configured, otherwise the
    default/only fetch remote. When no named remote exists, no fetch runs (and
    no warning is printed for a repository with no remotes).
  - Fetch is in-process `gix` (`fetch_remote_branches` in `gitmnt-git`) with
    `blocking-network-client` and curl HTTP transport: an in-memory remote
    with the exact refspec `+refs/heads/*:refs/remotes/<name>/*` and
    `Tags::None`, so neither tags nor `refs/heads/*` are written. Pack files
    and ref updates are written by `gix`, not by spawning `git fetch`.
    After a successful fetch, direct tracking refs under `refs/remotes/<name>/`
    that are no longer destinations of the fetch's ref mapping are deleted in
    one `gix` ref transaction (`Change::Delete`); symbolic refs such as
    `refs/remotes/<name>/HEAD`, refs of other remotes and local heads/tags are
    untouched. A failed or interrupted fetch prunes nothing. Pruning is on by
    default (unlike `git fetch`), so `/remotes` reflects server-side branch
    deletions, but an explicit `remote.<name>.prune` (overriding `fetch.prune`)
    or `fetch.prune` set to `false` disables it.
  - Budgets: `DEFAULT_FETCH_BUDGET` = 10 s per pass (a watchdog sets
    `should_interrupt` after the budget and is cancelled on completion).
    Enforcement is transport-dependent. For `git://` DNS resolution is capped
    by the remaining budget on a helper thread and `BudgetTcpStream` caps TCP
    connect attempts (max 5 s each) and sets OS read/write socket timeouts to
    the remaining budget, checking `should_interrupt` before each I/O — so a
    silent or trickling `git://` server is aborted near the budget. For HTTP(S)
    curl `connect_timeout` = min(4 s, budget) (floored at 1 ms) and stall
    limits (1 B/s for max(1 s, min(8 s, floor(budget)))) apply, and
    `should_interrupt` is checked at phase boundaries and during pack receive:
    an HTTP transfer actively trickling above 1 B/s is caught at phase
    boundaries rather than by curl's stall timer. `http::Options` are loaded
    via `repo.transport_options(...)` so git config `http.*` settings (proxy,
    CA bundle, `sslVerify`, extra headers, user agent) and `remote.<name>.proxy`
    are preserved (a transport-options type mismatch fails the pass with an
    error rather than silently dropping config). For `ssh://` and scp-style
    SSH remotes `gix` spawns an external `ssh` process whose blocking pipe I/O
    and prompts the budget cannot interrupt: such passes may run past the
    budget in the background (delaying later passes, since passes are
    single-flight, with new triggers coalescing into one follow-up). No pass
    that ends after budget expiry prunes refs, and shutdown never joins or
    waits on an in-flight pass — an over-budget or stuck pass is abandoned and
    dies with the process, so mount and unmount are never delayed.
  - After a successful fetch the worker opens a fresh `Repository` handle (so
    packs written by the fetch are indexed) and calls
    `Snapshot::refresh_remotes(repo)`. It stores `repo` into `ArcSwap` before
    publishing a new generation via `install_generation`, and only if the
    remote-tracking `(name, commit)` set differs from the last published one;
    otherwise no generation is published. Failures are logged to stderr and
    leave the published snapshot untouched.
- **`/remotes` overlay rule**: `build_remotes_delta` rebuilds `/remotes` and the
  `/remotes` bucket tree plus `ROOT` under their existing `NodeId`s (preserving
  `parent`, `mtime` and namespace kind), recomputing `version`/`change` from
  actual children. Moved/added ref roots get new monotonic leaf `NodeId`s;
  unchanged ref roots (same tree `version` and commit `mtime`) keep their
  existing node. Other paths (`/heads`, `/tags`, `/rev`) keep their exact
  nodes. The chain is bounded to `MAX_GENERATION_DEPTH` = 3 by compaction:
  compaction prunes superseded `/remotes` nodes unreachable from the new
  `/remotes` (bounding generation-map size and `total_files` to a constant for
  an unchanged live ref set), while keeping every non-`/remotes` node id. Before
  compaction, superseded ids still resolve through `prev` links; after
  compaction, unpinned lookups of pruned ids return `Stale` (standard NFS
  filehandle semantics). A `PinnedSnapshot` view always keeps reading its own
  generation's content without `Stale`.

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
| reads | `OPEN` (no `create` → `ROFS` otherwise; write share access → `ROFS`; unsupported claim/open types → `NOTSUPP` or `ISDIR`/`SYMLINK`; issues a stateless `stateid` and moves CFH to the file), `READ` (stateid not validated), `CLOSE` (returns incremented `stateid`, no state stored), `READDIR` (returns `entry4` with `cookie = index + 3` and `name`/`attrs` from the bounded listing cache, `cookieverf` derived from `Vfs::dir_version` when `Some`, else from `epoch`), `READLINK` (non-symlink CFH → `NFS4ERR_WRONG_TYPE`) |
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
`Err(NotFound)` → `NFS4ERR_NOENT`. `Snapshot` stores `parent: Option<NodeId>`
inline on each thin node; `ROOT` has `None`, so `..` at the export root returns
`NOENT` and never leaves the root. A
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
    (modulo rare 32-bit `epoch` collisions). `READDIR`'s `cookieverf` is derived
    from `Vfs::dir_version` (`version`) when `Some`, and from `epoch` otherwise. Non-zero cookies with a mismatched `cookieverf` get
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
  `epoch`). At the start of `handle_compound` the server captures
  `vfs.generation_view()` into `CompoundCtx.pinned_vfs` and every `op_*` reads
  through `vfs_for(ctx)` (the pinned view when present, `self.vfs` otherwise),
  so one `COMPOUND` never mixes two generations. The session table contains
  client records (`owner`, verifier, `confirmed`,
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
  and `time_modify` (53). All three times equal `attr.mtime` because nodes never
  mutate within a generation and there is no separate ctime/atime tracking.
  From `StatFs` only `fsid` and `name_max` are read. Nodes are immutable within
  a generation, and `actimeo=1` (CLI default) bounds kernel attribute cache
  staleness to 1 s so `/remotes` hot-swaps reach the kernel client promptly.
  `actimeo` is mount-wide: it also caps caching for static `/heads`, `/tags` and
  `/rev` (more GETATTR/LOOKUP traffic on cold walks); embedders using
  `MountSpec::builder` directly leave it unset by default.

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
  nfs://127.0.0.1:<port>/?options=vers=4.1?options=proto=tcp?options=port=<port>?options=actimeo=1
  ```

  Why the unusual `?options=...?options=...` form: the macOS NetFS NFS plugin
  splits the query string on `?` and passes each `options=...` token as a
  separate `-o` flag to `/sbin/mount_nfs`, so comma-separated options inside one
  token do not work. `vers=4.1`, `proto=tcp` and `port=` are always passed;
  `actimeo=` is passed only when `MountSpec` sets `actimeo_secs` (CLI default:
  `1` second so `/remotes` swaps propagate quickly; builder default and bench:
  unset). **`nolocks` is deliberately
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
- **Signals**: `SIGINT` is handled by `ctrlc` without its `termination` feature
  (which would also claim `SIGHUP`); `SIGTERM` and `SIGHUP` are handled by a
  `signal-hook` iterator thread. Handlers are installed after TCP bind and
  `Snapshot` build, before `NetFSMountURLSync`. A `SIGINT`/`SIGTERM` arriving
  during mounting is queued and handled right after `mount` returns.
  - First `SIGINT`/`SIGTERM` (shared `SignalTracker` counter) → normal
    clean-unmount path. A **second `SIGINT`/`SIGTERM`** → immediate
    `std::process::exit(130)` without waiting for or running unmount.
  - `SIGHUP` → triggers the background `/remotes` refresh outside
    `SignalTracker`: it never signals the shutdown channel, never unmounts and
    never counts toward `exit(130)`. On `--rev` or `--no-fetch` mounts (and
    when no fetch remote is configured) it is a no-op. On shutdown the
    refresh worker is detached (its sender is dropped and its thread is
    never joined), then unmount and `server.shutdown()` run with signal
    handlers still installed, and the signal thread is closed and joined
    last — so a second SIGINT/SIGTERM during unmount still forces `exit(130)`
    and a stuck ssh fetch never delays unmount.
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
  - *Tree templates*: `templates: RwLock<HashMap<ObjectId, Arc<TreeTemplate>>>`,
    empty at open and populated lazily on first directory access (and reused by
    `/rev` subtrees and generation overlays). Each unique `tree_oid` is parsed
    **shallowly** once (only `repo.tree(tree_oid)` — one tree object's entries,
    no child-tree visits, no `blob_size` or symlink reads). Refs and `/rev`
    commits referencing the same `tree_oid` share one `Arc<TreeTemplate>`.
    Blob facts (file `blob_size`, `DIR_SIZE` for a directory, validated symlink
    target length, or "not exposed" for an unusable symlink) are computed once
    per template on its first directory materialisation and cached in
    `TreeTemplate::enriched` (`OnceLock<Enriched>`): a size array aligned
    index-by-index with `raw`, so the shared entry names are not duplicated.
    Per-directory `nlink` is cached in `TreeDirBody::nlink`.
  - *Generation overlays*: `generation: ArcSwap<Generation>` with immutable
    `delta: HashMap<NodeId, Arc<Node>>` maps (initial namespace plus ref roots,
    overlaid namespace containers on `/remotes` hot-swap, including `ROOT`).
    `lookup` checks `delta` then `prev` up to the bounded chain depth (3,
    compacted by rebuilding a flat map without superseded `/remotes` nodes).
    Older `Arc<Generation>` chains are retained by `PinnedSnapshot` views and
    by `Arc` refcounts, never by a manual ring.
  - *Materialised thin-node slab cache*: `materialized: NodeSlab` — segments of
    `ArcSwapOption<Node>` slots indexed directly by `NodeId` and a segment
    vector in `ArcSwap`; caches materialised thin nodes of `TreeDir` children
    plus `/rev` root nodes. Reads are lock-free; entries not strongly
    referenced by any generation, parent `TreeChildren`, `rev_roots` or caller
    are reaped incrementally (never reusing `NodeId`s).
  - *Resolved `/rev` roots*: `rev_roots: RwLock<HashMap<ObjectId, Arc<Node>>>`
    caches each successfully resolved `/rev/<sha>` root node once built and
    holds its strong `Arc` (so its slab slot and materialised children are
    never reaped); failed `/rev` lookups are **not** cached (no negative-lookup
    cache).
  - *Blob cache*: a whole-blob LRU keyed by blob `ObjectId`, storing the entire
    uncompressed blob behind `Arc` (`Vec<u8>`). Budget: 64 MiB
    (`BLOB_CACHE_BYTES`) charging 96 bytes of entry overhead each
    (`BLOB_ENTRY_OVERHEAD`), and at most `BLOB_CACHE_ENTRIES` = 65,536 entries.
    Entries whose charged size exceeds the byte budget are not cached. It is
    **not a page cache**: reading 4 KiB from an uncached 50 MiB file decompresses
    the whole 50 MiB blob (and files over `MAX_BLOB_BYTES` = 64 MiB are refused
    before fetching).
  - *Temporary build-time maps* (`commits` by commit oid during `open`)
    live only during construction and are dropped.
- **Eviction vs invalidation**: cached blob entries are evicted on capacity/LRU
  pressure (re-reading re-fetches from git). Because content for a given blob
  oid never changes, eviction never requires invalidating correctness — data
  invalidation does not exist.
- **Object access**: `gix` runs in-process (`ThreadSafeRepository` converted to a
  thread-local handle per call). `Snapshot` holds the repository handle in
  `repo: ArcSwap<Repository>` and replaces it after each successful fetch (the
  store happens before publishing the generation that needs the new pack
  files); each ODB read loads the current `Arc<Repository>`. Pack files and
  indexes stay mapped in memory via `mmap` (`gix-pack`), and neither reads nor
  fetches spawn a `git` CLI process (`git` binary invocations in `gitmnt-git`
  exist only in the `fixture` test helper). Blob cache hits do not even touch
  the object database; template and blob caches are never invalidated on swap
  because they are keyed by immutable git object ids.
- **`statfs` values** (`Snapshot::statfs`): `block_size = 4096`,
  `total_bytes = free_bytes = 1 TiB` (`REPORTED_CAPACITY = 1 << 40`), `total_files`
  = number of distinct node ids currently in the node table (generation chain
  plus non-reaped slab cache entries; overlaid existing `NodeId`s do not add to
  it, superseded `/remotes` ids pruned by compaction subtract from it, and reaped
  entries subtract from it), `free_files = 0` ("nothing is free to
  allocate"),
  `name_max = 255`, `fsid = self.epoch` (FNV-1a hash of all pinned refs with field
  lengths mixed in, or the commit-derived value in `open_rev`). Two mounts of the
  same pinned refs get the same `fsid` — `fsid` is stable per content snapshot,
  not unique per mount instance. As noted in §9, the NFS transport only uses
  `fsid` and `name_max` from `StatFs`; the capacity numbers never reach NFS
  clients today.

## 12. Testing

Tests run on Unix (the `fixture` feature is Unix-only; `testing::MemVfs` is
behind the `test-support` feature, enabled through dev-dependencies). Commands:

```sh
cargo test --workspace
GITMNT_LIVE_MOUNT=1 cargo test -p gitmnt --test e2e_live_mount -- --nocapture
```

| Level | Location | What it checks |
|---|---|---|
| Unit tests (`src`) | `gitmnt-core/src/lib.rs`, `gitmnt-nfs/src/*`, `gitmnt/src/run.rs` | `Error` display/`std::error::Error`, `NodeId`/`NAME_MAX` constants, default `parent` = `NotSupported`, struct derives; XDR/RPC/fh/session internals (`NfsServer`, `SignalTracker` signal-count state machine, etc.). No fixture repos here |
| Invariant checker | `gitmnt-core/src/invariants.rs` + `gitmnt-core/tests/invariants.rs` + `snapshot::model_tests` | Executable contract subset (§6) run against `Snapshot` on fixtures, `testing::MemVfs` and adversarial `Vfs` wrappers, plus `check_generation_invariants` across ordered generation pairs (NodeId non-reuse, directory `change`/`dir_version` rule on swaps, compaction, lock-free concurrent reads/swaps) |
| Fixture VFS tests (integration tests of `gitmnt-core`) | `gitmnt-core/tests/snapshot.rs`, `open_rev.rs` | `lookup`/`readdir`/`read`/`readlink` on fixture repos: symlinks, exec bit, empty file, unicode names (`café.txt`), nested branch `fix/ui` (spaces in filenames are tested in `gitmnt-git/tests/repo.rs`, not here), `.git` entries filtered (incl. nested), gitlink/submodule skipping, non-UTF-8 names skipped, size limits, namespace layout, `open_rev` single-commit root, error codes |
| Golden byte tests | `gitmnt-nfs/tests/{xdr_golden,rpc_golden,compound_golden}.rs` | Exact request bytes → exact response bytes: XDR primitives and edge cases, RPC framing/`AUTH_SYS` parsing, COMPOUND ops and error bytes (`ROFS`, `NOENT`, `NOTDIR` and `STALE` via hex literals, `NOTSUPP`, `BADHANDLE`, `OP_ILLEGAL` and precedence such as `BADHANDLE` before `STALE`) |
| NFS over TCP tests | `gitmnt-nfs/tests/tcp_server.rs` | Real loopback TCP server (`TcpServer`): sessions/COMPOUND, `PUTFH`/`READ`/`READDIR`, connection limits, clean shutdown against `Vfs` mocks |
| Git layer tests | `gitmnt-git/tests/` (`fetch.rs` too) | Refs spaces and names, peeling tags, repo handles, object/tree/blob reading via `gix` on fixture repositories; bounded `fetch_remote_branches` against local bare remotes: updates only `refs/remotes/*`, force-refspec works, tags and local heads untouched, non-`origin` single remote chosen, closed `git://` port fails fast and silent/stalled `git://` servers are aborted within the fetch budget leaving refs unchanged |
| `/remotes` hot-swap unit tests | `gitmnt-core/src/snapshot/refresh_tests.rs` | `Snapshot::refresh_remotes` publishes overlays swapping only `/remotes`, moved branches get new leaf `NodeId`s with new content, old handles read old bytes, `/heads`/`/tags`/`/rev` unchanged, `change`/`dir_version` monotonicity and `check_generation_invariants` across non-pruning swaps, compaction depth ≤ 3 with pinned views alive and bounded generation node count (superseded `/remotes` nodes pruned on compaction become `Stale` for unpinned lookups while pinned views still read them), no-op refresh publishes nothing, `--rev` never swaps |
| `/remotes` fetch + NFS e2e | `gitmnt/tests/e2e_remote_refresh.rs` | Real `git-daemon` over `git://` plus real `NfsServer` over TCP: new remote branch appears after fetch+swap without remount, moved branch serves new bytes and a new `cookieverf`, stale non-zero cookie gets `NFS4ERR_NOT_SAME`, old filehandle keeps reading old bytes, `/heads`/`/rev` unchanged, closed-port remote fails fast and a silent TCP server is aborted near the fetch budget leaving S0 and remote refs unchanged |
| `COMPOUND` generation pin unit test | `gitmnt-nfs/src/nfs4/dispatch.rs` tests | `Vfs::generation_view` pins one generation for a whole `COMPOUND` `READDIR` (all listing chunks and `cookieverf` from S0 even when `current` flips to S1 mid-listing; the next `COMPOUND` sees S1) |
| CLI tests (non-mounting paths) | `gitmnt/tests/cli.rs` | Help (including `--no-fetch`)/version/bad-option (including `--no-fetch=true`) exit code 2, `unmount` of an unmounted path exit 1, mounting onto a file fails synchronously with exit 1 (real `NetFSMountURLSync` error path) |
| TCP end-to-end | `gitmnt/tests/e2e_server.rs` (+ `tests/common/`) | In-process `NfsServer` over TCP serving a `Snapshot` of a fixture repo: client walks refs, reads files and links via NFS and compares against git |
| Live NetFS mount (opt-in, macOS) | `gitmnt/tests/e2e_live_mount.rs` (`GITMNT_LIVE_MOUNT=1`) | Spawns `gitmnt` binary on a fixture repo; checks volume presence and read-only/nfs flags in the mount table (`/sbin/mount`), finds its port via `lsof`, verifies full content against git **through a loopback NFS client** (not mount paths, because TCC Network Volumes blocks them), sends `SIGINT` and checks exit (code 0 or 130) and disappearance from the mount table; forces unmount cleanup on failure. Second test mounts against a silent `git://` server that stalls fetches (mount appears immediately without waiting for the ~10 s budget, warning arrives after the budget, `/remotes` still serves S0), then against a live `git-daemon` and verifies `SIGHUP` publishes a newly pushed remote branch without unmounting or exiting, rapid repeated `SIGHUP`s coalesce safely, and `SIGINT` unmounts cleanly |
| Benchmarks (manual example, not a test) | `gitmnt` | One `NfsServer` and **one** `Snapshot` stay alive behind one live NetFS mount for the whole run. A separate raw TCP client measures over loopback (avoiding kernel NFS client cache distortion): NetFS mount time; two full recursive walks from `/` (`READDIR` + `LOOKUP`/`GETFH` + `GETATTR`, pass 1 then pass 2 on the **same** snapshot/server — not a fresh snapshot and not `ls -lR`); `stat` (`LOOKUP`+`GETATTR`) and `READ` (first 4 KiB) latencies at p50/p95/p99; RSS of the combined bench process via `ps` after mount and after walks. Cleanup uses forced unmount |

Signal-lifecycle note: `SignalTracker` counting and `RefreshCoordinator`
single-flight trigger coalescing are unit-tested. Live `SIGINT` and `SIGHUP`
(refresh without unmount, process stays alive) are covered by the opt-in
live-mount tests (which tolerate exit code 0 or 130). Dedicated end-to-end
tests for `SIGTERM` and the second-signal exit-130 path are not currently
present.

## 13. Invariants (for contributors)

Rules that must survive future changes (layering rules are in §4 and are not
repeated here):

1. **Immutability and generation order**: a node is immutable within a
   generation; generations are ordered (new generation `delta` overlays `prev`);
   old generations stay alive through `Arc` refcount while referenced, and
   materialised nodes remain cached only while a live generation or materialised
   parent still owns them. A node's `version` is the single input for its `change`,
   for directories `change` and `dir_version` change iff the child set or a
   child's version changes. Blob-cache evictions are capacity-only.
2. **NodeId discipline**: `ROOT = 0` and `u64::MAX` are never allocated as normal
   nodes; `NodeId`s come from one monotonic counter shared across all
   generations of a snapshot and are never reused for different content within
   or across generations (overlaid synthetic namespace containers keep their
   container identity while their `version`/`change` follows their children).
   Node-table reads stay lock-free and no lock is held across an ODB read.
   Do not add cross-snapshot NodeId assumptions.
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
