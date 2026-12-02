# Experimental ordered append writeback (#29)

This is a restricted prototype, not full FreeBSD soft updates or a
journal. Asynchronous writable CLI mounts default to a 128 MiB ordered
append cache. Read-only and synchronous mounts default to zero. Use only
a disposable image:

```sh
fuse-ufs --profile ps5 --writeback-mib 128 -f -orw,noatime /dev/mapper/PS5_CLONE /mnt/ps5
```

Aligned regular-file EOF appends into an existing indirect leaf enter an
in-memory epoch spanning multiple write requests. The overlay provides
read-your-writes for data, inodes, indirect pointers and allocation maps.
Pages in the prerequisite and publication sets must be disjoint.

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

The page-byte threshold is soft (one request of at most 32 filesystem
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
writes, direct blocks, creation of indirect trees, and all deallocation
retain the existing ordered path. Those operations are not yet optimized.

Initial tests exercise phase ordering, overlay visibility, fence failure,
multi-request append and truncate. Real-device power-loss behavior and
native fsck validation remain outstanding. Use a fresh disposable clone
for each benchmark.

For profiling, run the daemon with `-v` (INFO). Each nonempty ordered
commit logs `writeback_commit reason=... bytes=... limit=... elapsed_ms=...
 success=...` (bytes include both prerequisite and publication pages).
The reasons distinguish threshold, append fallback, namespace/inode
mutation, atime update, unlinked inode reclamation, close, explicit sync
and unmount. This does not count every synchronous fallback barrier.
