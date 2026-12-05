# SH — controlled BGFT metadata restoration

All four candidates are independent copies of SG0 and undergo identical RW mount/unmount and read-only verification, including the negative control. The untouched baseline is captured separately under original/captures.

| Candidate | Original SG2 BGFT task | Empty Magicka app directory |
|---|---|---|
| SH0 | Absent | Absent |
| SH1 | Present | Absent |
| SH2 | Absent | Present |
| SH3 | Present | Present |

The tool restores the exact SG2 task bytes and attributes and, when selected, creates the empty /user/app/CUSA02421 directory with its recorded attributes. No game packages, PlayGo metadata or direct inode edits are introduced.

```sh
python3 scripts/ps5-bgft-injection.py \
    --baseline /mnt/devdrive/sg0-ps5.img \
    --archive /mnt/devdrive/sony-SG-v4.tar.zst \
    --work-dir /mnt/devdrive/sony-sh-matrix \
    --mountpoint /mnt/ps5-analysis-nvme
```

Use a new work directory. --control-only generates SH0 only. --full-copy explicitly permits a full sparse copy. No physical device is written by the tool.

Outputs: sh0-ps5.img through sh3-ps5.img, captures/, SH-notes.json and sony-SH-pre-attach.tar.zst. These are independent branches, not sequential mutations; the default numbered predecessor fields are not chronological for SH. SH-notes.json records the common baseline. Keep original images unchanged. Record prompts, repairs and reconciliation separately for each candidate; keep the verified console copy of Magicka and restore equivalent observable console state before each trial. An unmodified SG0 attachment is an additional native control.

The experimental writer does not maintain Sony allocation records. A failed mount or repair is a writer confound, not a negative result. Standard verification cannot certify native compatibility. No raw SG2 payloads are committed.
