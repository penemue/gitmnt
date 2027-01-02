# <img src="docs/logo.svg" align="left" width="90" alt=""> git<i>mnt</i><br>[![CI](https://github.com/penemue/gitmnt/actions/workflows/ci.yml/badge.svg)](https://github.com/penemue/gitmnt/actions/workflows/ci.yml) [![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT) [![Pure Rust](https://img.shields.io/badge/100%25-rust-orange.svg)](https://www.rust-lang.org)

Mounts a local git repository as a read-only filesystem: branches, tags, remotes and arbitrary commits appear as directories, and file contents are read straight from git objects.

## Prerequisites

- **macOS** (tested on Apple Silicon): mounting uses NetFS and `/usr/sbin/diskutil` — no root, kext, FUSE or macFUSE. Off macOS the binary builds, but mounting is unsupported.
- **Rust with edition 2024 support** (1.85+, via [rustup](https://rustup.rs/)).
- No `git` CLI or `libgit2` needed at runtime.

## Usage

```sh
cargo build --release

./target/release/gitmnt ~/src/proj ~/mnt/proj               # all branches/tags/remotes
./target/release/gitmnt --rev 4f2c1ab ~/src/proj ~/mnt/pr   # a single commit as root
./target/release/gitmnt unmount ~/mnt/proj                  # unmount from another shell
```

Namespace layout:

```text
<mnt>/heads/<branch>/...      local branches (branch fix/123 -> heads/fix/123)
<mnt>/tags/<tag>/...          tags (annotated tags peeled to their commit)
<mnt>/remotes/<remote>/...    remote-tracking branches
<mnt>/rev/<sha>/...           commit by full 40-char lowercase SHA; /rev itself lists nothing
```

`--rev <REV>` accepts a branch, tag or remote name (`main`, `v1.0.0`, `origin/main`), a namespace-qualified or full refname (`heads/main`, `refs/heads/main`), or a commit SHA-1 (40 hex digits or an unambiguous 7–40-digit prefix, case-insensitive). Precedence: full 40-hex commit SHA, then exact ref, then bare name (heads > tags > remotes), then unambiguous hex prefix. `HEAD` and revision expressions such as `HEAD~1` are not resolved.

Only git objects are read, so a working tree is not required: a bare clone (`git clone --bare <url> <dir>`) mounts the same way. A bare clone creates no remote-tracking refs of its own, so `<mnt>/remotes/` starts empty; if it has a configured `origin` (or only/default) fetch remote, the background fetch populates `<mnt>/remotes/<remote>/...`, while a bare repository without a configured remote (such as `git init --bare`) keeps `<mnt>/remotes/` empty.

Without `--rev`, when a fetch remote is configured, the server fetches the `origin` remote (or the only/default remote) in the background on start and updates `<mnt>/remotes` in place when remote branches change; local branches and tags are never fetched or moved. Default background fetch writes git objects and updates `refs/remotes/*`, pruning tracking refs for branches deleted on the remote (`remote.<name>.prune=false` or `fetch.prune=false` disables pruning); pass `--no-fetch` to disable background fetch and `SIGHUP` refresh entirely so the mount never touches repository refs. If no remote is configured, background fetch is skipped entirely (and `SIGHUP` does not fetch). The ~10 s budget bounds `git://` and HTTP(S) connect/stall limits, not external `ssh` (`ssh://`), which may run past it in the background. Fetch failures leave mount and local content unaffected and print a stderr warning; shutdown never waits on a stuck fetch.

The server runs inside the `gitmnt` process and unmounts cleanly on `SIGINT` (`Ctrl-C`) or `SIGTERM`. A second shutdown signal forces exit (code 130) without unmounting; recover a leftover mount with `gitmnt unmount <MOUNTPOINT>` (or `diskutil unmount force <MOUNTPOINT>`). `SIGHUP` refreshes `<mnt>/remotes` on demand without unmounting (a no-op with `--no-fetch`).

## Mount path and macOS privacy (TCC)

1. **Mountpoint location.** NetFS refuses mountpoints in protected folders (`~/Library/Caches`, `EPERM`) or through symlinks (`/tmp`, `ELOOP`). Use `~/mnt/<name>` or a canonical path under `/private/tmp/<name>`.
2. **"Network Volumes" permission.** Local reads of the mount (`ls`, `cat`) return `EPERM` until the **host application** (the terminal or IDE running the shell — not `gitmnt`) is granted access. On macOS 27 this is not a separate settings row: open **System Settings → Privacy & Security → Files and Folders**, click the host application and turn on **Network Volumes** (**Full Disk Access** also covers it). Fully quit and reopen (`⌘Q`) the host application afterwards; a `gitmnt` process detached with `nohup` survives the restart.

## Example agent skill

[`SKILL.md`](examples/skills/gitmnt/SKILL.md) — copy or symlink the `gitmnt` directory into your agent's skills directory, or point the agent at `SKILL.md` directly.

## Status

Implemented on macOS arm64 (tested on macOS 27.3.1); protocol and design details in [`docs/architecture.md`](docs/architecture.md). Verified by unit/golden tests, an in-process NFSv4.1 end-to-end test and an opt-in live NetFS mount test (`GITMNT_LIVE_MOUNT=1`).

## Benchmarks

Measured on macOS 27.3.1 (arm64, release build) against JetBrains [`intellij-community`](https://github.com/JetBrains/intellij-community) commit `19bdd89fdd9dcddd8f0a4db1dcc5dc2953906668` (`--rev master`, commit tree at `/`, 374,316 entries):

```sh
cargo run --release -p gitmnt --example bench -- /path/to/intellij-community --rev master
```

One server and one snapshot stay behind one live NetFS mount for the whole run. Timings are loopback TCP round trips (not kernel-cached mount reads). RSS is the resident set size: the physical memory the process currently occupies, here the server plus the client harness. Without `--rev`, the snapshot uses the ref namespace and the walk starts at `/`. Walks are unbounded by default; `--max-entries N` caps them and reports `truncated=true`.

Trees are loaded lazily: opening a snapshot reads no git tree objects and builds only thin namespace/ref-root nodes. It still reads one commit object per unique pinned commit (the snapshot `mtime` is the newest committer time), so the `open` column below is mostly those commit reads, and its RSS includes the touched pages of the git object database, not only the thin nodes.

| Metric | `open_rev` (pinned commit) | `open` (5,063 refs, walk capped at 50,000 entries) |
|---|---|---|
| Snapshot open | 38.3 ms | 1,252.1 ms |
| NetFS mount (user-space, loopback) | 32.12 ms | 91.46 ms |
| Recursive walk (first / second pass) | 46,940.0 / 48,187.5 ms (full 374,316 entries) | 6,457.8 / 6,527.0 ms (50,000 entries) |
| `stat` latency (p50 / p95 / p99) | 0.056 / 0.069 / 0.106 ms | 0.060 / 0.131 / 0.167 ms |
| `READ` latency (p50 / p95 / p99) | 0.071 / 0.139 / 0.569 ms | 0.075 / 0.252 / 1.615 ms |
| RSS after open / after mount | 52.83 / 58.12 MiB | 240.45 / 240.97 MiB |
| RSS after walks | ~758 MiB (all 374k nodes materialised) | 551–580 MiB |

Before lazy loading, `open_rev` took ~2.0–2.9 s and ~647 MiB RSS after open; full `open` across 5,063 refs took ~58 s and ~3.25 GiB RSS (and OOMed before #4). Full walks materialise every visited node's thin `Node` and directory `TreeChildren`, so post-walk RSS reflects the walked set, not open cost.
