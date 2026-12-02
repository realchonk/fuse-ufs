# PS5 UFS2 extension (experimental profile)

Use an already mapped, decoded, disposable UFS2 clone:

```sh
fuse-ufs --profile ps5 -f -oro /dev/mapper/PS5_CLONE /mnt/ps5
fuse-ufs --profile ps5 -f -orw,noatime /dev/mapper/PS5_CLONE /mnt/ps5
```

The standard profile remains the default and refuses recognized Sony
volumes for write. Explicit PS5 selection permits experimental writable
mounts. All standard allocation, geometry, checksum and dirty-state checks
remain active. For this profile only, non-journaled FS_DOSOFTDEP is permitted
without clearing the flag; journal, snapshot and dirty-image restrictions
remain. Native soft updates are not implemented. Preserve the captured
Sony superblock location fields. The clean marker reflects only the
standard UFS2 audit, NOT Sony compatibility.

**Inode 3 allocation summaries are not maintained by this implementation.**
Use writable mounts only on disposable clones. Never infer PS5 console
compatibility from a successful FUSE remount. Restore the original clone
before each experiment. The profile audits the table at mount and reports
differences, but does not attempt to repair them.

Observed layout on the 4 TB S0 sample:

- 64 KiB blocks, 8 KiB fragments, 425984 fragments per full group.
- Inode 3 is a hidden, allocated 64 KiB regular file; its first direct
  fragment is 880 on that image (not hardcoded).
- Superblock raw little-endian words at 0x290, 0x298, and the low 32
  bits at 0x2a0 are a nonzero marker, 2, 3. The upper half at 0x2a4
  contains additional Sony data and must be preserved.
- Table header: 3 little-endian u32 values. Word 0 remains unexplained;
  word 1 is the record area length, word 2 matches the superblock marker.
- One 52-byte record per cylinder group; offsets 0x2c and 0x30 are
  region bitmaps. Each low bit represents 2048 full UFS2 blocks.
  The audit excludes incomplete filesystem blocks, allows a shortened
  final region, and excludes region zero from the partial map.
  The high bit is observed set, but its meaning is unknown.
- Offsets 0x00..0x2b include unidentified words and specialized counts.

Before supported writable operation: decode remaining fields, reserve inode
3 and its extents explicitly, maintain the extension with durability
ordering, and establish console round-trip validation. Do not use an
unmodified FreeBSD repair utility on a Sony image.
