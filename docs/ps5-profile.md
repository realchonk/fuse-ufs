# PS5 UFS2 extension (experimental profile)

For byte layouts, experiment results and reverse-engineered allocation and
application bookkeeping semantics, see [Sony on-disk research reference](ps5-on-disk-research.md).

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

**Inode 3 allocation summaries are maintained experimentally for mutated cylinder groups.**
Use writable mounts only on disposable clones. Never infer PS5 console
compatibility from a successful FUSE remount. Restore the original clone
before each experiment. The profile audits the table at mount and reports
differences, including bitmap-free regions excluded from the Sony free mask.
It protects inode 3 and its dynamically validated full-block extent from
ordinary inode operations, allocation, freeing and pointer traversal. The
standard UFS2 profile does not reserve inode 3. The read-only audit does
not repair Sony records.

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

## Experimental eager writer

Full-block allocation, bulk runs, fragment claims, releases and rollback
record changed physical bitmap-block events. Inode-only changes do not
count. At existing commit/flush boundaries, the writer reconstructs
touched CG records from authoritative bitmap bytes, batches the complete
64 KiB table write, and advances the nonzero 32-bit marker once per event.
The standard allocator does not consult Sony masks for allocation.

NB/NF and H1–H7 count free full blocks, partial free fragments and maximal
fragment runs in region zero. SG0 and SF1 match these calculations in
142/144 groups. CG0 has a known root/summary accounting residual; this
policy uses physical counts instead of reproducing it. For the final
group use the short-first counter window (192 blocks on the 500 GB
sample) and include valid free bits of the incomplete final block in NF.
Masks retain fixed 2048-block coordinates, excluding incomplete blocks,
and PART omits region zero. Preserve W0, H0, unknown NB upper bits,
mask upper bits, header word 0, untouched records and the complete tail.
Native H0 semantics, final-CG coordinates and counter residuals are not
fully decoded. This is a candidate eager policy, not a verified native
algorithm; untouched native deferred exclusions are not repaired.

Drain the existing ordered standard epoch, fence standard metadata,
write and fence inode 3, update the matching primary superblock marker
through normal serialization/checksum handling, and fence again.
Verify matching markers and table readback. The mount remains dirty
throughout; these fences are not atomic crash recovery. An accounting
failure poisons the write session and prevents clean unmount. Sony
threshold commits are synchronous to avoid publishing a standard-only
async epoch; standard UFS2 behavior is unchanged. No alternate
superblock is rewritten merely to mirror the primary.

Native console validation is still required, especially CG0/final CG,
marker rollover, excluded region reuse, and clean/dirty interruption.
Do not use an unmodified FreeBSD repair utility on a Sony image.
