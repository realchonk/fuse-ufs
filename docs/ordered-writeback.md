# Experimental ordered append writeback (#29)

This is a restricted prototype, not full FreeBSD soft updates or a
journal. Asynchronous writable CLI mounts default to a 128 MiB ordered
append cache. Read-only and synchronous mounts default to zero. Use only
a disposable image:

```sh
fuse-ufs --profile ps5 --writeback-mib 128 -f -orw,noatime /dev/mapper/PS5_CLONE /mnt/ps5
```

Aligned regular-file EOF appends into indirect leaves enter an in-memory
epoch spanning multiple write requests, including leaf transitions and
detached indirect-tree construction. The overlay provides
read-your-writes for data, inodes, indirect pointers and allocation maps.
Pages in the prerequisite and publication sets must be disjoint.

Experimental indirect growth initializes new, unreachable pointer tables
in the prerequisite set. Links from reachable parent tables and inode
roots remain in the publication set. Subsequent appends to a table
created in the active epoch continue to modify prerequisite pages; after
submission to the worker, that table is treated as reachable by the
successor epoch. The existing inter-epoch fence order guarantees that
the predecessor is fully committed before successor I/O starts. New
tables must be aligned to backing-page boundaries; other geometries
fall back to the original path. Writes crossing a leaf boundary are
split into bounded prefixes inside the same write request. On ENOSPC
before allocating any data, detached reservations are returned; after a
successful prefix, the actual written byte count is returned.

Both full-block batch paths prefer nearby contiguous runs, using the
cluster bitmap when present and the fragment bitmap otherwise. Every
candidate is validated against the fragment bitmap and reserved ranges.
Each run updates CG counts and cluster summaries once. Short runs are
accepted when space is fragmented; no physical contiguity on a CoW
backing filesystem is assumed. Run selection is bounded to 32 blocks per
request and a local rotor-directed bitmap search, not a global optimizer.

Commit writes allocation maps, CG and superblock summaries and data in
sorted/coalesced runs; fences them; then writes indirect pointers and
inode records; fences again. There is no publication before the first
fence. A failed commit poisons the session and leaves the filesystem
dirty. A crash during publication can still cause leaks or accounting
discrepancies requiring native recovery. No transactional atomicity or
Sony allocation-table updates are claimed.

On Unix, the CLI now defaults to pipelined threshold commits. A single
background writer owns an immutable epoch and uses positioned writes on
a cloned file descriptor; the foreground prepares the next epoch.
Reads resolve active pages first, then frozen pages, then backing storage.
No write-through mutation is permitted until both epochs are drained.
The preceding worker must finish both fences before a successor is
submitted. If the worker fails, panics, or cannot start, publication of
later epochs stops and the filesystem remains dirty. Dropping the
backend joins the writer rather than detaching it. This is asynchronous
preparation/commit overlap, not parallel disk commits or a journal.

Use `--sync-writeback` with the same `--writeback-mib` for a controlled
comparison to the previous synchronous epoch implementation. Library
callers retain synchronous commits unless they call
`enable_async_writeback()` before starting the write session.
At most two epochs are resident (approximately 256 MiB total at the
default, plus bounded overshoot, page maps and a coalescing buffer).
Explicit limits up to 512 MiB per epoch are supported (approximately
1 GiB of buffered pages at the maximum). The default remains 128 MiB.
The byte limit includes metadata, and indirect-leaf transitions still
force a drain, so a 512 MiB limit need not contain 512 MiB of file data.

The per-epoch page-byte threshold is soft (one request of at most 32 filesystem
blocks plus associated metadata may overshoot; the coalescing buffer is
bounded to approximately 1 MiB). Other mutations and fallback writes
commit first. Sync, close/flush, synchronous writes and clean unmount
commit outstanding work. Read-only/no-op relatime checks and non-final
reference drops do not commit. A close avoids a redundant fence if the
last successful fence already covers all backing writes. Explicit fsync
and fdatasync still issue their requested synchronization. FUSE writable
attribute/entry TTL is one second; automatic data invalidation and
open-time data invalidation are retained. No background timer. Mount options sync and
dirsync disable the default; explicitly enabling writeback with those
options is rejected. Use --writeback-mib 0 to select the old path. Partial/unaligned
writes, direct blocks, non-EOF writes and all deallocation retain the
existing ordered path. Those operations are not yet optimized.

Initial tests exercise phase ordering, overlay visibility, fence failure,
multi-request append and truncate. Real-device power-loss behavior and
native fsck validation remain outstanding. Use a fresh disposable clone
for each benchmark.

For profiling, run the daemon with `-v` (INFO). Each nonempty ordered
commit logs `writeback_commit reason=... bytes=... limit=... elapsed_ms=...
 success=...` (bytes include both prerequisite and publication pages).
The reasons distinguish threshold, append fallback, namespace/inode
mutation, atime update, unlinked inode reclamation, close, explicit sync
and unmount. Threshold commit times measure worker execution, not
foreground stall. Separate `writeback_wait reason=... elapsed_ms=...
success=...` entries measure time spent joining a worker at backpressure
and drain points. The two timings can overlap; do not add them as serial
phase durations. This does not count every synchronous fallback barrier.
