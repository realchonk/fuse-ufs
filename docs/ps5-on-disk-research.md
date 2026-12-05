# Sony PS5 USB extended storage: on-disk research reference

**Research checkpoint:** 2026-12-04, after SF0–SF20 and retrospective coverage-v4 captures across three geometries.

This document records reverse-engineered *on-disk observations*, not an official Sony specification. The goal is native-compatible filesystem inspection and reliable backup/restore of legitimately acquired games and their metadata. Game payloads remain opaque. This is not a package authentication or licensing specification.

See [PS5 profile](ps5-profile.md) for implementation status, [SG experimental protocol](ps5-sg-experiments.md) for next experiments, and [ufs-inspect](../scripts/ufs-inspect/README.md) for acquisition.

## 1. Evidence and confidence

| Classification | Meaning |
|---|---|
| Verified (SF) | Recomputed from the supplied SF or SF-v4 archive, using raw payload bytes and hash validation |
| Historical | Recorded in the preceding S/SA/SB/SC/SE research or handoff; not all calculations were independently rerun for this document |
| Candidate | A plausible interpretation that fits some observations, not a supported writer specification |
| Native observation | Console behavior recorded by the operator; internal console state was not acquired |

Evidence inventory:

| Artifact | Scope |
|---|---|
| sony-S0-S9.tar.gz and sony-allocation-evidence.json.gz | Earlier 256 GB training sequence, exact indirect pointer evidence |
| sony-experiments-alpha.tar.gz | SA and SE transitions, shared/restored baselines |
| sony-SB, sony-SC.tar.zst | Stellar Blade and LittleBigPlanet experiments |
| SE-baseline.summary.json.gz | Original 4 TB volume, independent geometry |
| sony-SF.tar.zst | 500 GB SSD, 21 native/restored checkpoints, coverage v3 |
| sony-SF-v4.tar.zst | Retrospective SF0/SF1 capture, coverage v4 |
| sony-historical-v4.tar.zst | 22 retrospective captures across three geometries, coverage v4; see section 3.5 |

The last two original archives were reopened for this document. Their SHA-256 digests are:

    sony-SF.tar.zst
    5c001b1bcfbbc830bd6a4d7e508fea845f064d10dce124a2b2ee11905909a407
    sony-SF-v4.tar.zst
    08444f860a75cc24fb455565ad74b6ff6118cf802ed35e186a098182c85c290c

All 22,037 SF and 2,448 SF-v4 raw payload references (including indirect evidence) reconstructed with the advertised lengths and SHA-256 values. SF logical referenced payload bytes: 1,074,177,350; SF-v4: 122,972,211. These archives are research inputs held separately, not embedded here. No keys, download URLs, raw PDBs or package contents are published by this document.

Every SF checkpoint has zero recorded standard verifier findings, zero candidate claimed-free fragments, and zero bytes classified as unowned or provider tail by the expanded inspector. These are bounded checks, not a full fsck, proof of exclusive ownership, evidence of crash consistency, or certification of writable console compatibility. V3 did not collect many application payloads; absence of a captured PDB is not evidence that the PDB was absent.

## 2. Filesystem geometry and address conventions

All offsets in this document refer to the offline decoded UFS2 volume, unless explicitly relative to a structure. Numbers are little-endian for the Sony samples. Physical encrypted images must be acquired and analyzed through the existing read-only storage workflow.

| Parameter | Observed value |
|---|---:|
| Primary superblock byte offset | 0x10000 |
| UFS2 magic | 0x19540119 at superblock +0x55c |
| Logical sector accounting unit (di_blocks) | 512 bytes |
| Fragment | 8,192 bytes |
| Full filesystem block | 65,536 bytes (8 fragments) |
| Fragments per full CG (fpg) | 425,984 |
| Complete blocks per full CG | 53,248 |
| Inodes per CG (ipg) | 26,624 |
| Inodes per full inode block | 256 |
| Indirect pointers per full block | 8,192 (64-bit) |
| sblkno / cblkno / iblkno / dblkno | 16 / 24 / 32 / 864 fragments |
| csaddr | 864 fragments |
| Full CG span | 3,328 MiB = 3.25 GiB |
| Ordinary Sony allocation region | 2,048 complete blocks = 128 MiB |
| Regions per full CG | 26 (0 through 25) |

| Sample | Raw device bytes | CGs | Inode 3 record bytes |
|---|---:|---:|---:|
| 256 GB Samsung (historical) | 256,641,603,584 | 74 | 3,848 |
| 500 GB SF | 500,107,862,016 | 144 | 7,488 |
| 4 TB original (historical) | 4,000,787,030,016 | 1,147 | 59,644 |

A normal CG layout (not to scale):

    CG base (fragment cg * fpg)
    +-------------------+-----------------------+-------------------+
    | pre-SB space      | alternate SB / CG     | inode table       |
    +-------------------+-----------------------+-------------------+
    0                  16                      32                 864
    |<------ special handling in region zero ---------------------->|
    Region 0 includes reserved structures and ordinary data
    Region 1 ... Region 25: ordinary 2,048-block regions

The CG0 prefix before the alternate superblock is reserved; later CGs can use pre-superblock space for ordinary data. The global summary extent is also reserved. Never assume an entire region zero is physically reserved.

For a full CG, local bitmap byte i describes complete block i: bit j is the free bit for fragment 8*i+j. One means free. 0xff means all fragments free; 0x00 all allocated; other bytes mixed. Compute using cg.ndblk, not bitmap padding, and ignore incomplete final blocks when counting full-block region eligibility.

Historical final CG caveats: the 256 GB sample has 28,936 complete blocks (264 + 14*2,048); the 4 TB sample has 24,957 complete blocks plus three fragments. Some counter fits favor a shortened **first** region, while fixed mask alignment with a shortened **last** region explains many observations. Do not unify these hypotheses without independent tests. Exact-multiple and partial-fragment edge cases remain open.

## 3. Hidden inode 3

This is a proprietary allocation table stored in a structurally ordinary UFS2 regular inode, not a generic UFS2 feature. The PS5 profile must reserve it; normal UFS2 inode 3 remains ordinary.

Verified SF0 inode attributes: mode 0o100000 (regular file, no permission bits), nlink 1, size 65,536, di_blocks 128, direct[0] = 880, all other direct/indirect and external attribute pointers zero. No directory link is expected. The address 880 is an observation, **not a constant**. Resolve the inode, validate the entire extent and its allocation bitmap, and preserve it even if a malformed directory references it.

### 3.1 Table layout

    Inode 3 data (65,536 bytes)
    +--------+--------+--------+------------+------------+-----+----------+
    | word 0 | bytes  | marker | CG0 record | CG1 record | ... | tail     |
    +--------+--------+--------+------------+------------+-----+----------+
    0x0000   0x0004   0x0008   0x000c       0x0040
     u32      u32      u32        52 B          52 B          unspecified

| Offset | Encoding | Meaning / observation |
|---|---|---|
| 0x00 | u32 | 48,136 (0x0000bc08) on observed images; unknown semantics |
| 0x04 | u32 | Record area length = ncg * 52 |
| 0x08 | u32 | Mutation marker; equals low 32 bits at primary superblock +0x290 |
| 0x0c | array | One 52-byte record per CG in CG order |
| 12 + ncg * 52 | bytes to EOF | Uninterpreted trailing region; preserve exactly |

For SF, records end at 7,500 (0x1d4c), leaving 58,036 tail bytes. For 74 CGs records end at 3,860, leaving 61,676 bytes; for 1,147 CGs records end at 59,656, leaving 5,880 bytes.

### 3.2 Coupled superblock fields

Offsets below are relative to the primary superblock, not the disk.

    +0x290    +0x294    +0x298    +0x29c    +0x2a0    +0x2a4
    [marker]  [  0  ]   [  2  ]   [  0  ]   [  3  ]   [0x140000]
       |
       +-------------------- matches inode 3 header +0x08

All six values are observed u32 words. Treat these as raw Sony bytes, even if a stock UFS2 decoder assigns them conventional names. The values 2 and 3 help recognize the extension together with geometry and table validation; inode number alone is insufficient. The upper word 0x140000 is not part of inode number 3. Do not normalize unknown fields or assume alternate superblocks must mirror every primary change.

### 3.3 Per-CG record layout

Record n starts at 12 + 52*n.

    Offset   00    04    08    0c    10    14    18
             [ W0 ][ NB ][ NF ][ H0 ][ H1 ][ H2 ][ H3 ]
    Offset   1c    20    24    28    2c    30
             [ H4 ][ H5 ][ H6 ][ H7 ][ FREE ][ PART ]
             All 13 words are 32-bit little-endian.

| Offset | Name used in research | Interpretation |
|---|---|---|
| 0x00 | W0 | Unknown; zero in studied records |
| 0x04 | NB | Region-zero free full-block count candidate, high bit observed set |
| 0x08 | NF | Region-zero free-fragment count candidate |
| 0x0c | H0 | Histogram slot 0, meaning uncertain; nonzero on historical 4 TB final CG |
| 0x10 | H1 | Free contiguous fragment runs of length 1, candidate |
| 0x14 | H2 | Length 2 |
| 0x18 | H3 | Length 3 |
| 0x1c | H4 | Length 4 |
| 0x20 | H5 | Length 5 |
| 0x24 | H6 | Length 6 |
| 0x28 | H7 | Length 7 |
| 0x2c | FREE | Completely free region advertisement / eligibility mask |
| 0x30 | PART | Partial-region eligibility mask (stateful; not simply every mixed region) |

High bit 31 is observed set on NB, FREE and PART. Its semantics are unknown. Bits 0–25 of FREE and PART index regions; bits 26–30 remain uninterpreted. Do not clear them. Region zero is generally omitted from PART. In a full CG with a fixed coordinate convention, region r covers complete blocks [2048*r, 2048*(r+1)). Keep mask coordinates and counter coordinates separate in candidate models.

The counter interpretations are strong historical candidates, not immutable identities. In particular:

- CG0 summary/root fragment accounting can differ from ordinary counts. Historical 256 GB CG0 had two 0xfe bitmap bytes but Sony counted seven free fragments; historical 4 TB CG0 had 0xf8 and 0xfe, with Sony reporting five free fragments and one length-seven histogram run.
- Historical H3/H6 reached 0xffffffff after earlier zero counts. This suggests stale incremental accounting or a wrong field interpretation; do not intentionally reproduce unsigned underflow.
- Final CG counter and mask coordinates may differ. Historical S7 showed an advertised-free region with occupied blocks in the final CG. SF has no such false positives under the fixed region calculation, but that is not a universal invariant.
- Historical tails include zero, all-0xff, high entropy and increasing integer sequences; they can change independently of the record array. Their purpose is unknown. Preserve them; do not treat them as an operation log or disposable padding.

### 3.4 Tail structure and allocator-workspace hypothesis (SF follow-up)

Reconstructed the inode 3 payload in each of SF0–SF20 directly from the
deduplicated archive and verified its advertised SHA-256 before analysis.
In SF the record array ends at byte 7500 (0x1d4c). The tail is therefore
58,036 bytes, or 14,509 little-endian u32 words. There are eight distinct
tail SHA-256 values. The following digest prefixes identify exact byte
equality, not merely similar visual patterns.

| Tail SHA-256 prefix | Snapshots | Observed layout |
|---|---|---|
| e2d0ca77f39a | SF0 | 3,372 repeating 16-byte tuples (0, 0, 256, 0), then zeros |
| 9e6c1119c6d6 | SF1, SF3, SF7, SF15, SF16 | One zero u32, then 14,508 words of 0xffffffff |
| 2e2d0442f2ef | SF2, SF5, SF11 | Identical high-entropy bytes; 708 leading zero bytes; byte entropy ~7.981 bits |
| 688c0ad29bdb | SF4, SF9, SF10, SF12–14, SF17 | All zero |
| 0e112d3ab907 | SF6 | Zero u32, then 14,508 strictly increasing block-number candidates |
| 3daa3c9b022c | SF8 | Zero u32, 13,079 strictly increasing block-number candidates, then 1,429 words of 0xffffffff |
| 10ffe5ecd134 | SF18 | Structured 16-byte tuples, followed by zeros |
| b3ff2c6fe0d9 | SF19, SF20 | Zero u32, then 14,508 strictly increasing block-number candidates |

Illustrative layouts (all offsets relative to the tail, not the inode
record or the volume):

    SF6 / SF19 / SF20:
    +--------+-------------------------------------------+
    | u32 0  | 14,508 ascending candidate block indices  |
    +--------+-------------------------------------------+

    SF8:
    +--------+-----------------------+-------------------+
    | u32 0  | 13,079 indices        | 1,429 0xffffffff  |
    +--------+-----------------------+-------------------+

    SF0, grouped from tail offset zero:
    +--------+--------+--------+--------+
    | u32 0  | u32 0  | u32 256| u32 0  | x 3,372
    +--------+--------+--------+--------+
    followed by zero bytes

    SF18, first four tuples at tail offset zero:
    (0, 7196, 256, 366)
    (0, 7196, 256, 367)
    (0, 7196, 256, 368)
    (0, 7196, 256, 369)
    ... additional tuples; semantics unknown.

The tuple grouping is a candidate layout, not evidence of a C struct.
The value 256 also happens to equal the observed number of inodes per
inode-table block; no semantic link has been established. In particular,
do not assign descriptor fields solely because their values look familiar.

#### Integer arrays: physical bitmap cross-check

Treat zero and 0xffffffff separately from the candidate block indices.
With 53,248 complete blocks per full CG, a candidate global block number
b maps to CG floor(b / 53248), local block b % 53248, global fragment
8*b, and byte offset 65536*b. Under this interpretation all candidate
indices in each observed array fall within ONE CG, not a random
filesystem-wide distribution.

| Snapshot | Index count | Global inclusive range | CG | Local inclusive range | Missing indices inside span |
|---|---:|---|---:|---|---:|
| SF6 | 14,508 | 0x1ffe34–0x2036f5 | 39 | 20,020–34,549 | 22 |
| SF8 | 13,079 | 0x23f679–0x2429b4 | 44 | 13,945–27,060 | 37 |
| SF19/20 | 14,508 | 0xbf067–0xc2915 | 14 | 36,967–51,477 | 3 |

All listed indices are unique, strictly increasing and point to complete
bitmap-free blocks (0xff) both before and after the corresponding
operation (SF5→SF6, SF7→SF8, SF18→SF19). SF19→SF20 retains the exact
tail. The missing indices within each span are also bitmap-free at both
endpoints. Thus the gaps are NOT explained by occupied blocks in the
captured endpoint bitmaps. The lists cannot simply be a complete scan
of all currently free blocks within their span.

All three lists overlap bitmap-free regions excluded from the Sony FREE
mask; SF8 also overlaps advertised region 6. The candidate CGs' FREE/PART
words and standard rotor/frotor fields are unchanged across the respective
transitions. The standard rotor positions (in fragments) are 16376,
344056, and 425976 for CG39, CG44, and CG14, respectively; none directly
matches the candidate list start. A separate Sony search cursor remains
possible.

#### Competing explanations

| Hypothesis | Supporting observation | What would weaken it |
|---|---|---|
| H-T1: Persisted allocator scratch/workspace or reused temporary buffer (leading candidate) | Multiple incompatible layouts; capacity-filling arrays; sentinel padding; identical high-entropy contents after unrelated operations | A reproducible persistent schema whose entries track live state across operations/restart |
| H-T2: Cached free-block candidates / bounded search worklist | Sorted, nearly consecutive, CG-local free indices; repeated maximum list length; excluded regions represented | Candidate indices routinely outside valid geometry or unrelated to allocator/search state; no stable address interpretation |
| H-T3: Proprietary persistent secondary allocation/index structure | Structured tuples, list persistence across SF19→SF20 | No stable invariants across geometry, lifecycle or relevant mutations; reproducible arbitrary buffer remnants |

H-T1 and H-T2 need not be mutually exclusive: a transient candidate
worklist may be serialized as part of an entire 64 KiB allocation-table
buffer. Identical high-entropy data is not proof of uninitialized memory,
and persistence over a single reconnect is not proof of required durable
state. The endpoint evidence cannot show whether a candidate was used
temporarily or whether a gap reflects a transient allocation, filtering
rule or earlier search history. Do not infer causal direction from
coincidence with eager/deferred release.

The SG protocol defines checks for these hypotheses, including identical
operations repeated from an exact baseline, attach-only/restart controls,
cross-geometry capacity scaling and correlations with the authoritative
bitmap, region masks, standard rotors and newly allocated/freed extents.

**Implementation rule:** retain the complete tail verbatim. No zeroing,
reconstruction, allocation decisions derived from candidate indices, or
tail modification is justified yet.

### 3.5 Cross-geometry evidence: probable uninitialized-buffer persistence

The retrospective coverage-v4 archive (22 states across 256 GB, 500 GB
and 4 TB geometries) materially changes the ranking of H-T1–H-T3.
The preceding analysis validated 29,930 payload references representing
1,540,848,402 logical bytes. SD remains held out.

All offsets below are absolute within the 65,536-byte inode 3 data
payload, not relative to the tail or volume.

#### Unrelated application telemetry in SC1

SC1 (LittleBigPlanet installation, 144 CGs) contains UTF-16LE telemetry
JSON in the area following the allocation records:

| Start offset | Characters | Validation |
|---|---:|---|
| 0x8010 | 527 | Partial JSON |
| 0xc010 | 850 | Complete, parses as JSON |

The complete object contains application/network telemetry configuration
including isBgsSource, config.events, client:ApplicationError,
client:NetworkError and client:SmartPrefetch. The strings begin 16 KiB
apart, each 16 bytes after a 16 KiB boundary. Neither the alignment nor
the contents establish the original memory allocator or privilege level.
Full telemetry strings and any embedded values are intentionally omitted.

This is direct evidence that unrelated application data exists in the
nominal tail, not merely an inference from entropy or numerical patterns.

#### Cross-volume identical suffix

SE0 (4 TB, 1,147 CGs) and SF2 (500 GB, 144 CGs) contain identical
bytes at every absolute inode-relative offset from 0xe90c through
0xffff inclusive: 5,876 of 5,876 bytes match.

The 4 TB record area ends at 0xe908, followed by a zero u32 and that
suffix. The 500 GB record area ends at 0x1d4c. This favors a common
fixed-size buffer or common data source over a volume-specific
allocation structure anchored to the start of the tail. High entropy
does not establish that bytes are cryptographic material.

#### Fixed-offset candidate arrays

| Observation | S1 | SB1 |
|---|---:|---:|
| CG count | 74 | 144 |
| Tail size | 61,676 B | 58,036 B |
| Candidate u32 count | 1,449 | 1,449 |
| Start offset | 0x6e90 | 0x6e90 |
| End offset (exclusive) | 0x8534 | 0x8534 |
| Unique indices | 1,449 | 1,449 |
| Valid, bitmap-free global block candidates | All | All |

The arrays occupy exactly 5,796 bytes at identical absolute offsets
despite different record lengths and tail capacities. This weakens a
universal tail-relative worklist format. It remains possible that some
remnants originate in allocation candidate arrays; their presence
does not establish that they are subsequently consumed by the driver.

    S1:   [header + 74 records] [fill ...] [1,449 u32] [fill ...]
                                 0x0f14    0x6e90     0x8534
    SB1:  [header + 144 records] [fill ..] [1,449 u32] [fill ...]
                                  0x1d4c   0x6e90     0x8534
    SC1:  [header + records] [...] [JSON ...] [...] [JSON ...]
                                    0x8010           0xc010
    SE0:  [header + 1,147 records ........] [0] [identical suffix]
                                             0xe908  0xe90c

#### Other structured remnants

Representative 16-byte tuples, interpreted as four LE u32 values:

| State | Tuple |
|---|---|
| S4 | (895452, 0, 9715, 256) |
| SA0 | (138, 0, 7196, 256) |
| S5 | (0, 0, 0, 256) |
| SB0 | (0, 0, 256, 0) |

S4 includes 3,280 unique candidate block addresses in CG16, all
bitmap-free; the analogous SA0 field includes repeated small values,
some corresponding to occupied blocks. A universal descriptor
interpretation is not established. The S5 and SB0 last nonzero words
are at absolute offset 0xf004, leaving approximately 4 KiB of zeros.
Compare absolute offsets as well as tail-relative offsets.

#### Revised model and possible kernel origin

    64 KiB inode 3 data block
    +-----------------------------------------------+
    | 12-byte header                                |
    +-----------------------------------------------+
    | ncg * 52-byte allocation records              |
    +-----------------------------------------------+
    | Remaining bytes: probable reused buffer       |
    |   candidate arrays / descriptor-like data     |
    |   unrelated telemetry / fill patterns         |
    |   high-entropy bytes                          |
    +-----------------------------------------------+

H-T1 (reused buffer remnants) is strongly supported. H-T2 (allocator
candidate workspace) remains plausible as the origin of some remnants.
H-T3 (the entire tail is a required persistent allocation index) is
substantially weakened, although a smaller meaningful structure within
some tails is not excluded.

The leading architectural hypothesis is incomplete initialization of a
kernel-side filesystem buffer before full-block writeback. Inode 3 is
hidden from the normal directory namespace, stores per-CG allocation
metadata, and carries a mutation marker coupled to the superblock.
These are normally managed by the kernel filesystem implementation,
not ordinary application file writes.

A candidate sequence:

    acquire/reuse a 64 KiB buffer
        -> initialize header and ncg records
        -> leave some remaining bytes unchanged
        -> persist the full block

Application telemetry is compatible with this mechanism: kernel-managed
I/O buffers can contain data supplied by userspace. A privileged
userspace service, shared buffer, deliberate common template, or
incomplete copying from another source cannot be excluded. There is no
native code or runtime memory instrumentation establishing the actual
write path, buffer provenance, or privilege boundary.

#### Confidentiality implications

Persisting unrelated data on removable storage may constitute an
unintended information disclosure, even when the filesystem remains
structurally valid. If the source is recycled privileged memory, the
possible impact could extend beyond telemetry to sensitive state or
internal addresses. Such outcomes are conditional, not observed
findings. No kernel pointer, credential, cryptographic key,
privilege-boundary crossing, or exploitability has been demonstrated.
The volume's encryption and access requirements matter to actual impact.

Keep original evidence access-controlled. Publish structural findings,
offsets, lengths and hashes rather than raw unrelated memory contents.
If evidence establishes a security defect, consider coordinated
disclosure to Sony. Do not claim confirmed kernel-memory leakage or
severity on disk evidence alone.

**Writer implication:** preserve existing tail bytes verbatim for now.
The observations substantially reduce the likelihood that every byte
must be reverse engineered, but do not establish that clearing the tail
is native-compatible. Never serialize uninitialized host memory when
constructing new metadata. Any deliberate tail initialization requires
separate validation on disposable images.

SG should continue checking persistence across attach/restart, equivalent
operations and different geometries, comparing fixed absolute offsets
and classifying rather than publishing unrelated application data.

## 4. Allocation management

### 4.1 Physical truth versus eligibility

Standard UFS2 fragment bitmaps, valid geometry and ownership determine whether a physical block can be reused. Sony masks add a state-dependent allocation index; they are not an authoritative measure of available capacity. A cleared mask bit is not evidence of a live owner. A set bit is not permission to overwrite data.

Observed endpoint state diagram:

    +-------------------------+
    | Bitmap-free / advertised|
    +------------+------------+
                 | allocate
                 v
    +-------------------------+
    | Occupied / not advertised|
    +-------+-----------+-----+
            |           |
     eager  |           | deferred release
     release|           v
            |   +-------------------------+
            |   | Bitmap-free / excluded  |
            |   +-----------+-------------+
            |               | later reuse
            |               +----> occupied
            v
      free / advertised

A partially free region has additional PART state. The diagram deliberately omits unresolved partial eligibility transitions. The excluded-to-occupied edge is verified at snapshot endpoints, **not** a claim that Sony never sets the free bit transiently inside the transaction.

### 4.2 Allocation classes (historical evidence)

PS4 app.pkg and patch.pkg payload inodes often carry flags 0x60000000 and occupy large contiguous runs outside region zero; their indirect tables were observed in region zero. A historical S1 Magicka payload occupied 47,719 contiguous data blocks. S5 LBP payload runs included 51,200-block runs (25 nonzero regions per CG). Unflagged PS5 payloads have been observed in both region zero and nonzero regions. These are allocation patterns, not fully decoded flag semantics.

A candidate PART rule requires at least one complete free block and accounts for previous eligibility / allocation class. Mixed fragments alone do not explain all observations. Do not write a PART reconstruction based only on nonzero free bitmap bytes. Logical pointer order is not a chronological allocation trace.

### 4.3 Eager and deferred release

Two distinct accounting outcomes occur:

| Outcome | Standard bitmap | Sony record / marker |
|---|---|---|
| Eager release | Frees payload blocks | Marker commonly rises near one per full block; availability is restored for many regions |
| Deferred release | Frees payload blocks | Marker increases by only a few or a few dozen; formerly occupied regions can remain excluded |

These names describe observed effects, not confirmed internal function names. Neither PS4/PS5, disc/digital, move/delete, nor title identity alone determines the behavior. Same-title controlled repeats are necessary. The marker is not a reliable operation count: historical PS4 allocation was approximately one increment per block, PS5 allocations often approximately two; SF11 and SF13 depart from simplistic fixed multipliers. A round trip can increment the marker millions of times with almost no net bitmap changes.

### 4.4 SF transition evidence (recomputed)

Counts A and D are complete blocks transitioning from all-free to not-all-free and vice versa, not counts of allocator calls. Excluded regions = all bitmap bytes 0xff in a complete-block region under the fixed 2,048-block alignment, with corresponding FREE bit clear. Count actual blocks for shortened regions.

| State | Operation | A | D | Marker delta | Excluded regions | Reused excluded regions |
|---|---|---:|---:|---:|---:|---:|
| SF0 | Empty | — | — | — | 0 | — |
| SF1 | Seven games to USB, one session | 4,087,310 | 0 | 6,787,204 | 0 | 0 |
| SF2 | CD to console | 0 | 1,308,451 | 1,308,471 | 0 | 0 |
| SF3 | Witcher to console | 0 | 1,114,641 | 29 | 547 | 0 |
| SF4 | BotDW to console | 0 | 713,172 | 59 | 897 | 0 |
| SF5 | Stellar to console | 0 | 499,225 | 499,239 | 897 | 0 |
| SF6 | LBP to console | 0 | 226,477 | 226,503 | 897 | 0 |
| SF7 | Astro to console | 0 | 177,612 | 20 | 897 | 0 |
| SF8 | Magicka to console | 0 | 47,727 | 7 | 921 | 0 |
| SF9 | LBP to USB | 226,479 | 0 | 226,573 | 921 | 0 |
| SF10 | Astro to USB | 177,609 | 0 | 355,151 | 917 | 4 |
| SF11 | Stellar to USB | 499,226 | 0 | 988,898 | 914 | 3 |
| SF12 | BotDW to USB | 713,171 | 0 | 1,426,306 | 914 | 0 |
| SF13 | Witcher to USB | 1,114,639 | 0 | 1,114,869 | 914 | 0 |
| SF14 | CD to USB | 1,308,453 | 0 | 2,615,110 | 794 | 120 |
| SF15 | Delete all, reverse order | 0 | 4,039,576 | 33 | 2,710 | 0 |
| SF16 | Restore SF1 | — | — | reset | 0 | — |
| SF17 | All games to console, one session | 0 | 4,087,302 | 4,087,400 | 0 | 0 |
| SF18 | Four-game round trip, one session | 2 | 2 | 5,832,781 | 595 | 0 |
| SF19 | Magicka round trip | 0 | 3 | 95,516 | 595 | 0 |
| SF20 | Reconnect only | 0 | 0 | 0 | 595 | 0 |

SF15 -> SF16 is NOT a native transition. SF16 restores SF1 and starts a separate branch of the experiment. The marker returns from 15,548,484 to 6,787,216. SF17 is measured from restored SF16.

SF15 excludes 5,548,224 fully free blocks = 338.75 GiB, while the console reports approximately 459.1 GB free (459.2 GB at format). SF14 consumes at least some space in 120 previously excluded regions spanning 15 GiB. This is **not** a measurement of 15 GiB of allocated bytes: occupation of any block changes region state. Across SF9–SF14, 127 regions transition to occupied and none are observed reappearing as advertised fully free at checkpoint boundaries.

SF10/11 reuse shows the fallback is not necessarily gated by global exhaustion. Per-CG exhaustion, allocation class, locality, contiguous run size or an internal search policy may explain the choice. Do not claim a precise threshold. The operator observed slow transfers during SF13–SF18 (~90 MB/s outward, ~140 MB/s returning in SF18 intervals); SSD cache exhaustion/garbage collection and filesystem work are confounded. Internal PS5 allocation behavior is unmeasured.

### 4.5 Earlier experiment constraints (historical)

- S5 -> S6: release of LBP app and patch, about 226,473 fully allocated blocks; marker +15; 111 region exclusions. Subsequent ordinary attach/eject S8 -> S9 did not repair them.
- SA1 -> SA2: Astro deletion, marker +15 despite ~177,610 full blocks released; SA4 -> SA5 later eager release of essentially the same size. Therefore the behavior is not confined to PS4.
- SB1 -> SB2 and SB7 -> SB8: historical Stellar release marker +36; SB3 -> SB4 marker +499,232 for a similar full-block release.
- SC1 -> SC2, SC5 -> SC6 and SC7 -> SC8: historical LBP lazy release; after the last cycle exclusions reportedly accumulated to 222 regions. LBP SF6 was eager.
- SE-baseline -> SE0: historical 4 TB combined move-out released ~676,834 blocks with marker +676,852.
- Historical fitted models and exact scores are not certified here. Evaluate changed fields and residuals, not just whole-record agreement dominated by unchanged CGs. SD remains independent held-out validation.

## 5. Application bookkeeping layout

Filesystem ownership and application registration are distinct layers. The console may reconcile the external filesystem with its own database at attachment. An empty directory or stale task is not automatically an orphaned filesystem extent.

    /
    |-- media_event_listener/
    |   `-- stamps
    |-- user/
    |   |-- app/CUSAxxxxx/                 PS4 base packages + metadata
    |   |-- patch/CUSAxxxxx/               PS4 patches + metadata
    |   |-- bgft/task/100000xx/
    |   |   |-- d0.pdb
    |   |   `-- d1.pdb
    |   `-- playgo/app/<content-id>/00/
    |       |-- d0.pdb
    |       |-- d1.pdb
    |       `-- f0.pdb (sometimes empty)
    |-- system_data/
    |   |-- playgo/CUSAxxxxx/
    |   |   |-- pfs.pbm
    |   |   `-- pfs.pbm.backup
    |   `-- temp/move/                    transfer scratch namespace
    `-- ps5/
        |-- user/app/PPSAxxxxx/           PS5 split packages and metadata
        |   |-- app.json / app.json.org
        |   |-- app.xml / app.crc
        |   |-- app.pbm / app.pbm.backup
        |   |-- d0.pdb / d1.pdb / f0.pdb
        |   `-- app_*.pkg                opaque payload
        |-- user/addcont/PPSAxxxxx/        DLC namespace (historical)
        `-- system_data/priv/appmeta/PPSAxxxxx/disc_info.dat

The tree combines observed and historical paths; not every title has every file. The disc_info.dat file is not a sufficient provenance discriminator. Base source in a BGFT record is stronger evidence; a disc base may coexist with a downloaded patch.

## 6. PDB container format (verified SF-v4)

All 20 nonempty SF1 PDBs parse to their exact end using this layout. The 6 BGFT d0/d1 records have header 0; the 14 PlayGo/PS5 application d0/d1 records have header 1. Five f0.pdb files in this capture are empty and should not be parsed as malformed nonempty containers.

    version 0:
    +-------------+-------------------------------------+
    | u32 version | repeated field records               |
    +-------------+-------------------------------------+

    version 1:
    +-------------+-------------------------------------+---------------+
    | u32 version | repeated field records               | u32 CRC32C    |
    +-------------+-------------------------------------+---------------+

    one record (no alignment padding observed):
    +--------------+------------+------------+------------------+
    | u32 field ID | u32 len A  | u32 len B  | len B raw bytes  |
    +--------------+------------+------------+------------------+
    offset 0       4            8            12

All integers are little-endian. No record-count field was needed. Zero-length records are valid. All observed len A and len B agree; their distinct meanings and behavior for unequal lengths are unknown. Reject or preserve unsupported encodings rather than guessing their lengths. Fields need not be sorted or unique; preserve order, duplicates, unknown IDs, raw payloads, zero-length fields and trailing NUL bytes. A string may contain a NUL terminator; the recorded length counts bytes, not Unicode characters.

Version 1 has a reflected CRC32C (Castagnoli, polynomial 0x82f63b78, initial and final XOR 0xffffffff) stored little-endian. It covers every byte preceding the last four, including the version word. All 14 checksums match. Version 0 consumes the file without a checksum trailer in these samples. An empty file is a separate observed state.

### 6.1 Minimal read-only reference decoder

This parser intentionally supports only the observed equal-length variants.

```python
import struct

def crc32c(data):
    crc = 0xffffffff
    for byte in data:
        crc ^= byte
        for _ in range(8):
            crc = (crc >> 1) ^ (0x82f63b78 if crc & 1 else 0)
    return crc ^ 0xffffffff

def parse_pdb(data):
    if not data:
        return None, []
    if len(data) < 4:
        raise ValueError("truncated version")
    version, = struct.unpack_from("<I", data)
    if version not in (0, 1):
        raise ValueError("unknown version")
    end = len(data)
    if version == 1:
        if end < 8:
            raise ValueError("truncated CRC")
        end -= 4
        expected, = struct.unpack_from("<I", data, end)
        if crc32c(data[:end]) != expected:
            raise ValueError("CRC32C mismatch")
    pos, fields = 4, []
    while pos < end:
        if end - pos < 12:
            raise ValueError("truncated record")
        field, a, b = struct.unpack_from("<III", data, pos)
        pos += 12
        if a != b or b > end - pos:
            raise ValueError("unsupported or truncated record")
        fields.append((field, a, b, data[pos:pos+b]))
        pos += b
    return version, fields
```

CRC32C test vector: crc32c(b"123456789") == 0xe3069283. This is an integrity check, not an authentication or signing algorithm.

### 6.2 Observed field meanings

| Field ID | Type / length observed | Interpretation |
|---|---|---|
| 0x69 | text | Display title |
| 0x74 | 36 bytes | Content ID (including termination) |
| 0x7c | 9 bytes | Title ID (including termination) |
| 0x7a | 8 bytes, LE u64 | Application size plus patch size in the observed d0 records; candidate total-size semantics |
| 0x84 | 5 bytes | Application version text |
| 0x1388 | variable text | Base package source, disc path or download URL; can be empty |
| 0x1390 | bytes | Base application JSON, can be empty |
| 0x13b0 | bytes | Patch JSON |
| 0xf431a | 33 bytes | BGFT task directory path in observed PlayGo records |

The IDs above were verified by inspecting fields and matching metadata; do not extrapolate to every PDB context. Five nonempty embedded JSON values (three base, two patch) are byte-for-byte equal to the associated standalone JSON. Preserve formatting, not just parsed JSON semantics. Source URLs may be private or time-sensitive; they are intentionally not reproduced.

### 6.3 Task identities and the cross-title reference

| Task | Title | d0.pdb bytes | d1.pdb bytes | Observed base source |
|---|---|---:|---:|---|
| 10000001 | CUSA02421 (Magicka 2) | 2,165 | 369 | Download URL |
| 10000002 | CUSA00473 (LittleBigPlanet 3) | 1,898 | 369 | /mnt/disc/ |
| 10000003 | CUSA00527 (The Witcher 3) | 4,612 | 369 | /mnt/disc/ |

SF1 PlayGo field 0xf431a references (dash = field absent):

| Title | d0.pdb | d1.pdb |
|---|---|---|
| Magicka | — | 10000001 |
| LBP | **10000001** | 10000002 |
| Witcher | 10000003 | — |

    Magicka PlayGo d1 ---------------> BGFT task 10000001 (Magicka)
    LBP PlayGo d0 ------------------^
    LBP PlayGo d1 --------------------> BGFT task 10000002 (LBP)
    Witcher PlayGo d0 ----------------> BGFT task 10000003 (Witcher)

The cross-title reference is real, not a conclusion from filenames. It could reflect task reuse, installation history or stale bookkeeping. Whether it is erroneous or causes duplicate detection remains unknown. No tool should automatically delete or rewrite it.

## 7. Other verified consistency relationships

SF1 v4 reconstructed 82 selected files, totaling 12,648,999 logical bytes, and inventoried 17 excluded package files.

| Relationship | SF1 result |
|---|---|
| Nonempty PDB structural parse | 20/20 |
| Version-1 CRC32C | 14/14 |
| SHA-256(app.crc) equals app.json playgoChunkCrcHashValue, case-insensitive hex | 4/4 |
| PBM file equals corresponding .backup byte-for-byte | 12/12 |
| BGFT embedded nonempty base/patch JSON equals standalone JSON | 5/5 |

Note the hash direction: the SHA-256 of app.crc is stored as hexadecimal in app.json, NOT a hash of JSON stored in app.crc. The internal app.crc record layout, PBM bit semantics, package digest calculation, PDB field schema beyond the identified IDs and transaction update ordering are unresolved. Matching checksums does not establish package authenticity, launchability or licensing.

### 7.1 Reserved prefix 0x6020

A changing 32-byte field lies at decoded volume offsets 0x6020 through 0x603f inclusive, before the primary superblock. SF1 and restored SF16 match, as do SF15/SF17 and SF8/SF18. SF19 and SF20 differ despite an identical inode 3 payload and marker. Conversely, SF15 and SF17 have different allocation-table payloads while this field is identical.

This supports a relationship to application or namespace state rather than a simple inode 3 checksum. Algorithm, inputs, ownership and whether the bytes are a digest, identifier or other structure are unknown. Preserve them as opaque data.

### 7.2 Media event stamps

Observed /media_event_listener/stamps is 12 bytes, first four bytes 01 00 fe ca (LE 0xcafe0001). Remaining eight bytes change across native events, including attach/eject. Timestamp/counter interpretation is a candidate only. For example SF19 contains 0100fecaaa13fa1d041b0000 and SF20 contains 0100feca3fe925c0121b0000. These differ while the allocation table remains identical. Do not synthesize values based on wall time.

### 7.3 Inode lifecycle (historical)

Initialized inode-table blocks are distinct from uninitialized regions, which may contain unrelated bytes. Native deleted records can retain timestamps/generation/revision while clearing allocation-relevant fields; reuse changes generation. Do not infer that retained fields imply a live inode. Preserve the distinction between inode number and generation in cross-state ownership analysis.

## 8. Intermittent Magicka duplicate-title defect

Operator reports a duplicate-title prompt on reattachment after an apparent successful move to the console. The SF8 and SF17 endpoints retain the original BGFT task; the second prompt is reported during attachment leading to SF18, not during SF17's transfer. SF18 included resolution selecting deletion of the external copy, not the console copy, and a four-title round trip. Exact ordering inside that checkpoint is not recoverable from the final snapshot alone.

| Snapshot | Magicka payload files | Magicka app directory | BGFT task 10000001 |
|---|---|---|---|
| SF7 | Present | Present | Present |
| SF8 | Absent | Empty | Present |
| SF15 | Absent | Empty | Present |
| SF17 | Absent | Empty | Present |
| SF18 | Absent | Absent | Absent |
| SF19 | Absent | Empty | Absent |
| SF20 | Absent | Absent | Absent |

SF8 and SF17 task directory and d0/d1 inode records have identical hashes. V4 SF1 confirms those task IDs refer to Magicka. V3 lacks later task payload bytes, so identical inode hashes cannot prove that the later PDB bytes remained identical. SF8 uses deferred release; SF17 uses eager release; SF19/SF20 succeeds without a duplicate prompt while 595 excluded regions persist. Thus stale eligibility is neither necessary nor sufficient in this observed set to explain the defect.

SF19 -> SF20: inode 3 SHA identical; marker identical; complete-block bitmap transitions zero; app directory removed; prefix field and stamps change. This is evidence of namespace/application cleanup independently of an inode 3 update, not evidence that every attach performs identical cleanup.

Most promising hypothesis: stale transfer bookkeeping or internal/external application database reconciliation. LBP cross-title reference is a testable lead, not proven causality. The internal PS5 database was not acquired. Never resolve an experimental prompt by deleting the only verified copy of a title.

## 9. Safe implementation boundary

Current implementation on the research branch:

- PS5-profile recognition and structural audit; protect hidden inode 3 and its dynamically located extent. Ordinary UFS2 unchanged.
- Read-only accounting diagnostics for physical free regions versus advertised eligibility. Do not use mask exclusions as physical ENOSPC.
- V4 metadata capture: root-reachable small regular files <= 1 MiB plus explicitly recognized application/PDB/PBM/patch metadata at full logical length; exclude .pkg and .pfs payloads; preserve paths, sparse holes, logical offsets, hash and omission inventory.
- No supported live Sony allocation-record writer or package-registration writer. The current experimental RW profile can still make the extension stale; use disposable clones only.

Future allocator constraints:

1. Standard bitmap/ownership verification always precedes allocation or freeing; never overwrite inode 3 or other reserved structures.
2. Preserve unknown bytes/flag bits and the primary/alternate superblock relationship; no speculative normalization.
3. Treat FREE/PART as an advisory secondary index. Native fallback, region-class placement and exact counter/marker increments are not yet determined.
4. Implement a validated state-transition model before updating records; specify error and crash recovery behavior. Correct standard accounting alone cannot establish Sony compatibility.
5. For a future writer, coordinate table/header marker, CG bitmap/counters, inode and indirect-pointer publication, superblock changes and durable fences; ordering across power loss is not inferable from clean snapshots.
6. Keep package registration, checksum/manifest verification and stale transfer task reconciliation as a separate layer. Do not regenerate opaque metadata merely because a known checksum can be recomputed.

Roadmap: #36 characterize metadata; #37 protect proprietary objects; #38 decode lifecycle; #39 maintain Sony summaries; #40 durability; #41 native round-trip; proposed #42 application registration consistency. #26 native FreeBSD validation remains deferred. Regression tests were added with the preceding branch changes, but their execution and console validation have not been demonstrated in this document.

## 10. Reproducing the analysis

Capture only offline and through the existing read-only mapping. Keep original captures and use a new study directory for upgrades.

```sh
python3 scripts/ps5-experiments.py run SF0 SF1 \
    --study-dir /mnt/devdrive/sony-study-v4 \
    --mountpoint /mnt/ps5-analysis-nvme \
    --unknown-byte-limit -1 --no-diff --dedup \
    -o /mnt/devdrive/sony-SF-v4.tar.zst
python3 scripts/ps5_dedup.py unpack /mnt/devdrive/sony-SF-v4.tar.zst \
    -o /mnt/devdrive/sony-SF-v4-unpacked
```

Use unique mountpoints for concurrent acquisitions. If a mount lifecycle race occurs, stop and inspect managed mount state; do not automatically unmount unknown stacked mounts. Capture and packaging must never modify the source. Unpacking restores compressed summaries and pointer evidence, not original raw snapshot directories.

In a rehydrated schema-1 summary:

```python
import base64, gzip, json, struct, zlib
with gzip.open("SF1.summary.json.gz", "rt") as f:
    s = json.load(f)
def raw(encoded):
    return zlib.decompress(base64.b64decode(encoded))
table = raw(s["sony"]["raw_zlib_b64"])
header = struct.unpack_from("<3I", table)
assert header[1] == 52 * len(s["groups"])
for g in s["groups"]:
    cg, f = g["cg"], g["fields"]
    words = struct.unpack_from("<13I", table, 12 + 52*cg)
    b = raw(g["raw_zlib_b64"])
    bitmap = b[f["freeoff"]:f["freeoff"] + f["ndblk"]//8]
    for first in range(0, len(bitmap), 2048):
        region = first // 2048
        physical_free = all(x == 0xff for x in bitmap[first:first+2048])
        advertised = bool(words[11] & (1 << region))
        if physical_free and not advertised:
            print(cg, region, "excluded")
```

This fixed-alignment classifier reproduces SF exclusions; it is deliberately not a universal counter/mask decoder. To compare states, derive the physical free/occupied status independently, then compare Sony bits, marker and counter residuals. Separate restored images from native transitions.

App-metadata records are keyed by inode and logical block; use coverage.app_files for path and file size, record logical_offset for placement, and hole_ranges for missing logical zero runs. Reconstruct file length exactly; validate each raw record SHA before assembling. Do not concatenate by lexical key order, hash physical slack, or confuse absent records from older coverage with file deletion.

The dedup bundle stores raw_zlib_b64 payloads as descriptors containing length, SHA-256 and offsets in chunks.bin. Each referenced chunk starts with a little-endian u32 length followed by bytes; concatenate in order and verify length/hash. Use the existing unpacker rather than altering evidence.

## 11. Next experiments

See [SG protocol](ps5-sg-experiments.md). Prioritize V4 before/after evidence for failed and successful Magicka transfers, including separate safe-eject and reconnect checkpoints; repeat with LBP present on USB to test the cross-reference.

SG12–SG17 now follow SG11 directly (the former repeated batch-pressure proposal is retired because SF already covered it). Record actual predecessors:

| State | Operation |
|---|---|
| SG12 | Magicka to USB |
| SG13 | LBP to USB |
| SG14 | Magicka to console, leave LBP on USB |
| SG15 | Reconnect and observe |
| SG16 | LBP to console |
| SG17 | Reconnect and observe |

Record exact prompts, actions, console firmware, title/patch version, base provenance, per-direction timing, free-space report and session boundaries. Compare PDB field-level changes, task IDs, embedded manifest bytes, prefix, stamps and inode 3 independently. Reuse SF for allocation-pressure analysis; no repeat batch workload is required. Any future targeted pressure study should be independent of SG and control eligibility, capacity and placement. Optional SG18–SG23 provide attach/restart and small-title tail controls.

Tail-specific measurements and falsification criteria are in the SG protocol; retain the complete tail at every checkpoint, even when the table marker and record array are unchanged.

Research questions still open:

- Exact meaning of header word 0, unknown high bits, histogram slot zero, tail and CG0/final-CG exceptions.
- Trigger and ordering of eager/deferred bookkeeping, partial eligibility, marker deltas and fallback policy.
- Whether the internal PS5 filesystem shares the same reservation mechanisms.
- Prefix field generation and media stamp semantics.
- PDB remaining field IDs, unequal-length semantics, PBM/app.crc internal layouts, task lifecycle and console database reconciliation.
- Crash-consistent update ordering and native PS5 acceptance of driver-written changes.

Do not turn unresolved correlations into writer invariants. Keep the raw experimental evidence, and update this reference when a hypothesis is contradicted or independently verified.
