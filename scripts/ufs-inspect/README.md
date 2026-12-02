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
