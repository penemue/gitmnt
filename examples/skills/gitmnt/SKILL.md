---
name: "gitmnt"
description: "Mount a local Git repository with gitmnt as a read-only filesystem and inspect or compare committed trees directly in the mount. Use when reviewing a merge request, pull request, branch, tag or commit from a local repository without checking out branches, comparing two git revisions as filesystem trees, or when asked to mount a repo snapshot."
---

# Mount Git Revisions Read-Only with gitmnt

Use `gitmnt` to read and compare committed trees without checking out branches or changing the working tree. Use your harness's own shell, background-task and file-reading tools.

**Once a mount is used, its trees are the source of all revision content.** Read files from `$MNT` paths with file-reading tools rather than shell commands, and compare revisions across their mounted trees. Do not take revision content from the working tree, pre-existing copies or patch files on disk, or newly materialized copies — only from `$MNT`.

## Procedure

1. **Preflight**
   - macOS only (`uname -s` = `Darwin`); mounting uses NetFS and `diskutil` with no `sudo`, kext or macFUSE. Off macOS report that mounting is unsupported and offer read-only git fallback.
   - Find binary (first match wins, user path overrides): `command -v gitmnt`; `target/release/gitmnt` or `target/debug/gitmnt` in a `gitmnt` checkout (release first); else `cargo build --release` in that checkout (no `cargo install` without approval). Confirm `"$GITMNT" --help` works.
   - `REPO` is an absolute path to a local SHA-1 git directory (not a URL; a working tree is not required — a bare clone works). A namespace mount without `--no-fetch` runs a background fetch of `refs/heads/*` from `origin` (or the default fetch remote) into `refs/remotes/<remote>/*` — it never fetches MR refs, tags or local heads, and it prunes tracking refs deleted on the remote. If a target commit is missing locally, fetch it into `REPO` first; pass `--no-fetch` (or use `--rev`) when the mount must not write objects or refs into `REPO`. Resolve every target expression to a commit SHA with `git -C "$REPO" rev-parse --verify "${REV}^{commit}"` (`BASE_SHA`, `HEAD_SHA`).

2. **Reuse or start a mount (one mount at a time)**
   - A second concurrent `gitmnt` mount always fails with `NetFSMountURLSync failed with status 17` (`EEXIST`), even for a different repo (export is `127.0.0.1:/`).
   - First check `/sbin/mount` (`127.0.0.1:/ on `) and `pgrep -fl gitmnt`. If a mount of the same `REPO` is running, exposes the needed commits (namespace mount: `/rev/<sha>` or branch/tag paths) and passes step 3's read check, **use it and leave it running at cleanup**. If an existing mount is for a different repo and blocks a new one, tell the user and ask before touching it.
   - Otherwise start a namespace mount (default: root contains `heads/`, `tags/`, `remotes/`, `rev/`) — or `--rev` for one root-mounted commit tree. For revision comparisons prefer `/rev/<sha>` roots and pass `--no-fetch` on a namespace mount unless live `/remotes` is explicitly wanted, so remote refreshes never change what you are comparing. Choose `$MNT` outside `REPO`, space-free, not in `~/Library/...` and not under `/tmp` directly (`/tmp` is a symlink → `ELOOP`; use canonical `/private/tmp/gitmnt-mnt-...` or `$HOME/mnt/...`).
   - Run in background with no short tool timeout that kills it prematurely, storing logs and PID in a `STATE` dir outside `$MNT`. Persist `STATE`, `MNT`, `PID` in state files for later shell calls (env vars do not survive fresh shells). Detached pattern:
     ```bash
     STATE=$(mktemp -d /private/tmp/gitmnt-state.XXXXXX)
     chmod 700 "$STATE"
     # set GITMNT, REPO, MNT, and REV_ARG (commit SHA for --rev, or "" for namespace) first;
     # set NO_FETCH_ARG to "--no-fetch" for a namespace mount that must not fetch
     if [ -n "${REV_ARG:-}" ]; then
       nohup "$GITMNT" --rev "$REV_ARG" -- "$REPO" "$MNT" > "$STATE/gitmnt.log" 2>&1 < /dev/null &
     else
       nohup "$GITMNT" ${NO_FETCH_ARG:-} -- "$REPO" "$MNT" > "$STATE/gitmnt.log" 2>&1 < /dev/null &
     fi
     PID=$!
     printf '%s\n' "$PID" > "$STATE/pid"
     printf '%s\n' "$MNT" > "$STATE/mountpoint"
     for _ in $(seq 1 150); do
       grep -q "mounted git repository" "$STATE/gitmnt.log" 2>/dev/null && break
       kill -0 "$PID" 2>/dev/null || { cat "$STATE/gitmnt.log" >&2; exit 1; }
       sleep 0.1
     done
     grep -q "mounted git repository" "$STATE/gitmnt.log" || { kill -INT "$PID"; exit 1; }
     ```
   - Verify `/sbin/mount` shows `$MNT` as `nfs` and `read-only`. If `gitmnt` exited early, read the log and `rmdir` an unmounted empty mountpoint — do not loop retrying the same failure more than twice.

3. **Verify readability (and handle TCC `EPERM`)**
   - Mount presence is not readability: list a target directory and read a file inside it with the same tools you will use for review (bare `/rev` is always an empty listing, not an error). Writes are refused by NFS (`NFS4ERR_ROFS`) — never probe read-only by writing.
   - Only if file-reading tools actually fail on `$MNT` (TCC context or path scope outside the project root), read those paths through shell instead of leaving the mount. Do not index the mountpoint in the IDE unless asked.
   - On `EPERM` (`Operation not permitted`) while `$MNT` is in `/sbin/mount` and `gitmnt` is running, macOS TCC is blocking the **host application** (the terminal or IDE running this agent, not `gitmnt`):
     - Keep the mount and process alive (a detached `nohup` process survives a host restart). Do not silently switch to non-mount git reads — offer that only if the user explicitly asks to proceed without `gitmnt`.
     - Briefly tell the user in their language, naming the host app, to enable **Network Volumes** under **System Settings → Privacy & Security → Files and Folders → `<host app>`** (check **Network Volumes** in its card; **Full Disk Access** also covers it) and fully quit and reopen the host app (`⌘Q`). On macOS 27 there is no separate "Network Volumes" row in settings search or the list.
     - After the restart confirm the mount is still present (or mount once if `gitmnt` exited) and re-run the read check. Never bypass TCC or claim to have read `EPERM` paths.

4. **Use the mount for revision work**
   - Base and head directories for comparisons are `BASE_DIR="$MNT/rev/$BASE_SHA"` and `HEAD_DIR="$MNT/rev/$HEAD_SHA"` (or `$MNT/heads/<branch>` / `$MNT/tags/<tag>` for pinned refs; in `single` mode `$MNT` is one tree). Read and compare them directly with your file-reading and code-navigation tools on `$MNT` paths. Uncommitted working-tree changes are never in the mount.
   - When reviewing an MR/PR of a local repository, its review API (MCP or REST) provides only metadata — source/target branches, base/head SHAs and discussion threads. Which files changed and their contents are derived from comparing `BASE_DIR` and `HEAD_DIR` in `$MNT`, never requested from that API.
   - One coordinator manages mount lifecycle, never parallel subagents; other readers get `$MNT` paths and must not edit, unmount or signal `gitmnt`.

5. **Cleanup**
   - Unmount mounts you started unless the user asked to keep them mounted; leave mounts that were already running before this task untouched.
   - For a mount you started, after all readers finish:
     1. Stop with a graceful runtime-task stop or **one** `kill -INT "$PID"` (`SIGTERM` also works). The process unmounts the volume itself on exit — do not run `gitmnt unmount` first while it is alive (external unmount first leaves the server running and makes its own later unmount exit 1). Never `kill -9` or send a second shutdown signal (forces exit, code 130, without clean unmount). `SIGHUP` never unmounts or reloads the mount: it only requests a background `/remotes` refresh (a no-op on `--rev` or `--no-fetch` mounts).
     2. Wait up to 15s until `$MNT` is absent from `/sbin/mount` and the process has exited (`Z` zombie state counts as exited).
     3. Only after process exit, if `$MNT` is still mounted, run `"$GITMNT" unmount -- "$MNT"` (`diskutil unmount force` only with user confirmation).
     4. Once absent from `/sbin/mount`, `rmdir "$MNT"` (never `rm -rf`) and delete your state files in `$STATE`. If unmount or exit failed, leave files in place and report paths.
   - If the user explicitly asks you to release a mount that was already running before this task, run the same unmount steps on it and remove only the state directory whose `mountpoint` file names that `$MNT`.
   - If kept mounted (or a previously running mount was reused), report mountpoint, read roots, PID and cleanup command (`kill -INT <PID>`). Otherwise state explicitly whether unmount and process exit completed.

## gitmnt reference

- **`--rev` argument**: branch/tag/remote name (`main`, `origin/main`), qualified (`heads/main`) or full (`refs/heads/main`) refname, full 40-hex commit SHA, or unambiguous case-insensitive 7–40 hex prefix. Precedence: full 40-hex commit SHA, exact ref, short name (`heads` > `tags` > `remotes`), hex prefix. `--rev` does **not** accept `HEAD`, `HEAD~1`, `origin/HEAD`, `rev^` or merge-base expressions — pass the commit SHA resolved in preflight (which peels annotated tags).
- **Namespace paths**:
  - `$MNT/heads/<branch>/...` (`feature/x` → `heads/feature/x`), `$MNT/tags/<tag>/...` (peeled to commit), `$MNT/remotes/<remote>/<branch>/...` (symbolic remote `HEAD` omitted) — remote-tracking refs present at mount start; a bare clone starts with `remotes/` empty unless its configured fetch remote populates `refs/remotes/*` via background fetch. `/heads` and `/tags` never change during a mount; `/remotes` updates in place only on namespace mounts that fetch;
  - `$MNT/rev/<SHA>/...` requires **exactly 40 lowercase hex commit SHA-1 digits** — short/uppercase hex, ref names and annotated-tag object SHAs return `NotFound`.
- **Trees and limits**: `.git` is never exposed; gitlinks and unrepresentable ref names are omitted, and a ref `a` colliding with `a/b` as path prefixes may be skipped in listings (both commits remain readable via `/rev/<sha>`). Symlinks are preserved (do not follow outside the mount). Blobs over 64 MiB are refused on read. `/heads` and `/tags` ref trees are pinned for the whole mount: branch advances need a remount to show in `heads/`, while new commits (including objects fetched by gitmnt's background fetch) are reachable via `/rev/<full-lowercase-sha>` once objects exist locally. Moved or deleted `/remotes` entries get fresh nodes after a refresh; old handles to superseded `/remotes` nodes may eventually fail with a stale-filehandle error, while `/rev/<sha>`, `/heads` and `/tags` handles stay valid.
