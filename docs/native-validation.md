# Native UFS2 validation (roadmap #26)

The Rust regression suite verifies driver invariants; native `fsck_ffs`
provides an independent oracle. Run on a FreeBSD host or VM with FUSE
available, the repository's normal test dependencies, and noninteractive
privileges for mdconfig/fsck_ffs/chown.

```sh
sudo -v
make test-native
```

For every writable integration fixture of native byte order, this checks a
disposable copy before mutation and again after a successful FUSE unmount.
The harness attaches it as a **read-only** vnode md device and invokes
`fsck_ffs -f -n`, detaching it afterward. It requires successful exit and
evidence that phase 5 ran, and rejects common unresolved/declined repair
diagnostics. Inspect the full transcript on failure. Opposite-endian images
are still tested by Rust/FUSE, but explicitly skipped by native fsck;
use an appropriate native-endian FreeBSD environment to independently
validate those images.

Baseline failures must be investigated separately: do not ascribe an
existing fixture problem to the driver. A failed post-write image is
retained at the reported path for diagnosis. No repair is performed.

The opt-in native checker is not run by the ordinary Linux `make test`
target. This workflow is infrastructure, not evidence that the current
implementation passes native fsck. PS5 validation must separately start
with an untouched Sony-formatted image and establish its native baseline.

## Interrupted sessions and ordering policy

An interrupted or failed writable session must remain dirty. Do not clear
`fs_clean` manually or bypass checksums. Preserve the original and work on a
copy; run native `fsck_ffs -f -n` on the unmounted copy first, then perform
native repair on that copy if necessary. Run the non-modifying checker again
before attempting a writable mount. The driver detects several classes of
interrupted accounting, but does not reconstruct block ownership, replay a
journal, or repair directory connectivity.

The conservative synchronous dependency fences are not FreeBSD's full soft
updates implementation. Non-journaled soft updates must be disabled with
native tunefs on an already clean, unmounted filesystem before writable use.
Journaled soft updates, snapshots and dirty images are still rejected. File
backed writes require an active dirty-marked write session; FUSE2 mounts are
read-only until lifecycle parity is implemented. Arbitrary I/O failures after
mutation fail the session rather than claiming a successful clean unmount.

## Fault injection and randomized mutation coverage

The core test suite includes seeded sparse write/truncate sequences checked
against a byte-vector reference model, simulated loss of a file-backed write
session, and injected backend write failures at selected physical-write
boundaries. These tests do not model arbitrary sector tearing, disk-cache
reordering, or successful recovery by native fsck; those require independent
native and device-level testing.
