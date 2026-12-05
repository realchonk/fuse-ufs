# ufs-inspect v0.1

Independent read-only UFS2 metadata characterization for PS5 extended storage.
Python 3.9+, standard library only. Input must be an **offline decrypted UFS2
volume** (image or block device), not the encrypted USB disk or FUSE mountpoint.
No keys, mount operations, or source writes are performed. Ensure no other
process or console can modify the source during acquisition; preferably expose
it through a read-only mapping. A final superblock re-read is not a substitute
for an offline source. Output paths must not already exist.

```sh
sudo python3 ufs-inspect.py snapshot /dev/mapper/YOUR_MAPPING -o S0 --label existing --firmware YOUR_VERSION
python3 ufs-inspect.py verify S0 > S0-verify.json
sudo python3 ufs-inspect.py snapshot /dev/mapper/YOUR_MAPPING -o S1 --label after-native-operation
python3 ufs-inspect.py diff S0 S1 -o S0-S1.jsonl
```

Use `--base 0x...` only when the input contains a prefix before the decrypted
UFS2 volume. All reported device offsets are relative to that base.

Each snapshot contains `manifest.json` (written last), `raw.bin`,
`records.jsonl` (record key, offset, length, SHA-256, decoded fields) and
`verification.json` (candidate invariant discrepancies). Raw bytes include the
primary and alternate superblocks, prefix, cylinder group metadata and maps,
summary area, allocated inode records, referenced indirect blocks, directory
blocks, and referenced extended-attribute blocks. Regular file contents are
not read. Directory names and xattrs may contain private data; inspect before
sharing. Output size depends on metadata volume. `diff` reports additions,
removals, field differences and changed byte ranges (first 32 per record by
 default; use `--ranges` to increase). Raw records retain all bytes.

`verify` checks record hashes and independently recomputes cylinder group
bitmap counts, fragment and cluster summaries, directory counts and summary
accounting from the stored raw records. Capture-time checks also evaluate
candidate FreeBSD CRC32C checksums and inode allocation sizes. Exit codes:
0 no reported discrepancies; 1 findings in verify; 2 acquisition/format/I/O
failure. Snapshot itself completes with 0 even when findings exist so evidence
is preserved. Findings are not necessarily Sony corruption; they are hypotheses
to compare against pristine Sony metadata. Failed acquisitions do not have a
complete manifest. This is not a repair tool or a full fsck.

Limitations: standard UFS2 primary location and conventional cylinder group
geometry only; no encryption, filesystem repair, full cross-inode block
ownership or link graph validation, unknown region discovery beyond captured
metadata/prefix, deleted inode table capture, or journal replay. Checksum
coverage is candidate FreeBSD superblock, cylinder group and inode CRC32C only;
other bits are reported. Clean offline snapshots cannot establish live write
ordering or crash recovery. Actual PS5 and FreeBSD-created image testing are
still pending. The included fixture is synthetic and does not establish native
compatibility. No changes to the Rust driver are required.

Run tests: `python3 test_inspect.py`.

Layout reference: https://github.com/soluwalana/fuse-ufs/blob/main/rufs/src/data.rs
and https://cgit.freebsd.org/src/tree/sys/ufs/ffs/fs.h .

## Expanded acquisition

PS5 differential captures enable expanded coverage by default. For standalone
inspection pass `--expanded`. This records initialized inode blocks (including
free inode records), reserved gaps, selected application metadata files,
and a conventional-UFS2 candidate ownership audit. Unknown allocated extents
and bytes after the filesystem boundary on the decrypted provider are captured
up to 16 MiB per category; omitted ranges are explicitly listed in the coverage
report. Use `--unknown-byte-limit -1` for unlimited acquisition, `0` for
inventory only, or a positive byte count for a per-category cap. Use
`--full-inode-tables` to include uninitialized inode blocks. This can be large.
The audit does not establish exclusive ownership, verify all file contents,
or prove absence of proprietary structures in ordinary file data or free space.
Old snapshots remain readable; their absence of expanded records is not proof
of deletion. Expanded records are included in compressed differential summaries.

### Concurrent PS5 experiments

`ps5-experiments.py capture` and `run` require an explicit `--mountpoint`
when mounting a source for a new capture. Use distinct mount directories and
snapshot labels for parallel captures. Prefer persistent physical device paths
under `/dev/disk/by-id/`. Packaging, listing and reusing already-completed
captures do not require a mountpoint.

### Deduplicated experiment bundles

```sh
python3 scripts/ps5-experiments.py package SB{0..8} --dedup -o /mnt/devdrive/sony-SB.tar.zst
python3 scripts/ps5_dedup.py unpack /mnt/devdrive/sony-SB.tar.zst -o /mnt/devdrive/sony-SB-unpacked
```

Use explicit existing labels. No mountpoint, key, or recapture is required for
packaging. The bundle stores decoded payload bytes in a shared SHA-256-indexed
4 KiB chunk store and compresses once. The unpacker validates payload hashes and
restores analysis-compatible summaries, pointer evidence and experiment manifest
(not the original local raw.bin directories). Recompressed Base64 strings may
vary by zlib version; decoded bytes and other JSON values are preserved. A
`.tar.gz` output works without installing zstd. Existing archive mode is unchanged.

### Application metadata coverage v3

Expanded captures include `app.json`, `app.json.org`, `app.xml`, `app.pbm`,
`app.pbm.backup`, `app.crc`, `disc_info.dat` and the exact root-relative
`/media_event_listener/stamps` file. The previous 1 MiB per-file cutoff is
removed for these explicitly selected names only. Direct and indirect blocks
are captured at logical file length (not slack); sparse hole ranges and
captured byte totals are listed in the coverage manifest. Ordinary package
payloads remain excluded. The unknown extent cap does not apply to selected
metadata files. Existing completed snapshots are not retroactively upgraded;
reacquire missing file contents from retained images when needed.

### Application metadata coverage v4

Capture all root-reachable regular files up to 1 MiB, plus known application,
patch, PFS bitmap, and PDB metadata of any logical size. Never read files
ending in .pkg or .pfs (case-insensitive). Directory traversal is independent
of inode scan order; paths and hardlink names are recorded losslessly as hex
alongside display paths. Unknown larger named files are inventoried, not read.
The hidden inode 3 allocation table remains separately captured. Existing v3
snapshots are not upgraded in place. Use a separate --study-dir for recaptures.
Review metadata for private information before sharing.
