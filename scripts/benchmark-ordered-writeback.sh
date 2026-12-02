#!/usr/bin/env bash
# Run as root on Linux. Default mode copies the input image.
# --clones mode intentionally modifies two explicitly supplied disposable clones.
set -euo pipefail
CLONES=0
SINGLE=0
if [[ ${1:-} == --single ]]; then
    SINGLE=1
    shift
    [[ $# == 3 ]] || { echo "Usage: sudo $0 --single BINARY CLONE WORK_DIRECTORY" >&2; exit 2; }
fi
if [[ ${1:-} == --clones ]]; then CLONES=1; shift; fi
if (( SINGLE )); then
    :
elif (( CLONES )); then
    [[ $# == 5 ]] || { echo "Usage: sudo $0 --clones BASELINE_BIN CANDIDATE_BIN BASELINE_CLONE CANDIDATE_CLONE WORK_DIRECTORY" >&2; exit 2; }
else
    [[ $# == 4 ]] || { echo "Usage: sudo $0 BASELINE_BIN CANDIDATE_BIN CLEAN_UFS2_IMAGE WORK_DIRECTORY" >&2; exit 2; }
fi
[[ $EUID == 0 ]] || { echo 'Run via sudo.' >&2; exit 2; }
if (( SINGLE )); then
    BASE=$(realpath "$1"); CANDIDATE=$BASE
    CANDIDATE_IMAGE=$(realpath "$2"); WORK=$(realpath "$3")
    [[ -f $CANDIDATE_IMAGE || -b $CANDIDATE_IMAGE ]]
    if findmnt -rn -S "$CANDIDATE_IMAGE" >/dev/null; then echo "Already mounted: $CANDIDATE_IMAGE" >&2; exit 2; fi
else
    BASE=$(realpath "$1"); CANDIDATE=$(realpath "$2")
fi
if (( SINGLE )); then
    :
elif (( CLONES )); then
    BASE_IMAGE=$(realpath "$3"); CANDIDATE_IMAGE=$(realpath "$4"); WORK=$(realpath "$5")
    [[ $BASE_IMAGE != "$CANDIDATE_IMAGE" && ! $BASE_IMAGE -ef $CANDIDATE_IMAGE ]]
    for image in "$BASE_IMAGE" "$CANDIDATE_IMAGE"; do
        [[ -f $image || -b $image ]]
        if findmnt -rn -S "$image" >/dev/null; then echo "Already mounted: $image" >&2; exit 2; fi
    done
else
    IMAGE=$(realpath "$3"); WORK=$(realpath "$4")
    [[ -f $IMAGE ]]
fi
[[ -x $BASE && -x $CANDIDATE && -d $WORK ]]
PROFILE=${PROFILE:-ufs2}
[[ $PROFILE == ufs2 || $PROFILE == ps5 ]]
MIB=${MIB:-2048}
REPEATS=${REPEATS:-1}
TRACE=${TRACE:-0}
WRITEBACK_MIB=${WRITEBACK_MIB:-32}
[[ $WRITEBACK_MIB =~ ^[0-9]+$ ]] && (( WRITEBACK_MIB <= 128 ))
[[ $MIB =~ ^[1-9][0-9]*$ && $REPEATS =~ ^[1-9][0-9]*$ && $TRACE =~ ^[01]$ ]]
if (( CLONES || SINGLE )) && [[ $REPEATS != 1 ]]; then echo "Use fresh clones for every repeat." >&2; exit 2; fi
for cmd in dd sha256sum findmnt mountpoint umount python3; do command -v "$cmd" >/dev/null; done
if [[ $TRACE == 1 ]]; then command -v strace >/dev/null; fi
OUT=$(mktemp -d "$WORK/ufs-bench.XXXXXX")
MP=$(mktemp -d /tmp/ufs-bench-mount.XXXXXX)
PID= RUNNER= IO_PID=
cleanup() {
    local rc=$?
    trap - EXIT
    if mountpoint -q "$MP"; then umount "$MP" || true; fi
    if [[ -n $RUNNER ]]; then kill "$RUNNER" 2>/dev/null || true; wait "$RUNNER" 2>/dev/null || true; fi
    if [[ -n $IO_PID ]]; then kill "$IO_PID" 2>/dev/null || true; wait "$IO_PID" 2>/dev/null || true; fi
    rmdir "$MP" 2>/dev/null || true
    echo "Results retained: $OUT" >&2
    exit "$rc"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
printf 'Output: %s\n' "$OUT"
{ date -Is; uname -a; sha256sum "$BASE" "$CANDIDATE"; if (( SINGLE )); then printf "Clone: %s\nWriteback MiB: %s\n" "$CANDIDATE_IMAGE" "$WRITEBACK_MIB"; elif (( CLONES )); then printf "Clone A: %s\nClone B: %s\n" "$BASE_IMAGE" "$CANDIDATE_IMAGE"; else findmnt -T "$IMAGE"; fi; findmnt -T "$OUT"; lsblk -o NAME,TYPE,SIZE,ROTA,MOUNTPOINTS; } > "$OUT/system.txt"
# Incompressible data; source is prepared before timing. Use a source directory
# on another physical device if desired, e.g. PAYLOAD_DIR=/mnt/nvme.
if [[ -n ${PAYLOAD_DIR:-} ]]; then
    PAYLOAD=$(mktemp "$PAYLOAD_DIR/ufs-bench-source.XXXXXX")
else
    PAYLOAD="$OUT/source.bin"
fi
dd if=/dev/urandom of="$PAYLOAD" bs=1M count="$MIB" status=progress conv=fsync
EXPECTED=$(sha256sum "$PAYLOAD" | cut -d' ' -f1)
printf '%s  %s\n' "$EXPECTED" "$PAYLOAD" > "$OUT/source.sha256"
BYTES=$(stat -c %s "$PAYLOAD")
printf 'run\tphase\tseconds\tbytes\tMB_per_s\trchar\twchar\tsyscr\tsyscw\tread_bytes\twrite_bytes\tcancelled_write_bytes\n' > "$OUT/results.tsv"
if command -v iostat >/dev/null; then iostat -dxm 1 > "$OUT/iostat.txt" & IO_PID=$!; fi

# A foreground daemon permits exact PID accounting. In the traced repeat,
# capture syscall totals separately; never compare its elapsed time to the
# ordinary run (ptrace overhead distorts the benchmark).
mount_daemon() {
    local binary=$1 image=$2 mode=$3 prefix=$4 traced=$5
    local -a command=("$binary" --profile "$PROFILE")
    if (( SINGLE )) && [[ $mode == rw ]]; then command+=(--writeback-mib "$WRITEBACK_MIB" -v); fi
    command+=(-f -o "$mode,noatime" "$image" "$MP")
    local pidfile="$prefix.pid"
    if [[ $traced == 1 ]]; then
        strace -f -c -e trace=read,write,pread64,pwrite64,readv,writev,lseek,fsync,fdatasync \
            -o "$prefix.syscalls.txt" -- bash -c 'echo $$ > "$1"; shift; exec "$@"' _ "$pidfile" "${command[@]}" > "$prefix.log" 2>&1 &
    else
        bash -c 'echo $$ > "$1"; shift; exec "$@"' _ "$pidfile" "${command[@]}" > "$prefix.log" 2>&1 &
    fi
    RUNNER=$!
    for ((i=0; i<600; i++)); do
        if ! kill -0 "$RUNNER" 2>/dev/null; then cat "$prefix.log" >&2; return 1; fi
        if [[ -s $pidfile ]] && mountpoint -q "$MP" && stat -f "$MP" >/dev/null 2>&1; then
            PID=$(cat "$pidfile"); return 0
        fi
        sleep 0.1
    done
    echo "Mount timeout: $prefix" >&2; cat "$prefix.log" >&2; return 1
}
unmount_daemon() {
    umount "$MP"
    wait "$RUNNER"
    RUNNER= PID=
}
phase() {
    local label=$1 name=$2 bytes=$3; shift 3
    local prefix="$OUT/$label.$name" start end
    cat "/proc/$PID/io" > "$prefix.before.io"
    printf '[%s] %s %s started\n' "$(date -Is)" "$label" "$name"
    start=$(date +%s%N)
    "$@" > "$prefix.stdout" 2> >(tee "$prefix.stderr" >&2)
    end=$(date +%s%N)
    cat "/proc/$PID/io" > "$prefix.after.io"
    python3 - "$label" "$name" "$bytes" "$start" "$end" "$prefix" <<'PY' | tee -a "$OUT/results.tsv"
import sys
label, phase, size, start, end, prefix = sys.argv[1:]
def io(path):
    return {k.rstrip(':'): int(v) for k, v in (l.split() for l in open(path))}
a,b = io(prefix+'.before.io'),io(prefix+'.after.io')
sec = (int(end)-int(start))/1e9
keys = ['rchar','wchar','syscr','syscw','read_bytes','write_bytes','cancelled_write_bytes']
print('\t'.join(map(str,[label,phase,f'{sec:.6f}',size,f'{int(size)/1e6/sec:.3f}',*[b[k]-a[k] for k in keys]])))
PY
}
verify() { local got; got=$(sha256sum "$1"); [[ ${got%% *} == "$EXPECTED" ]]; }
run_one() {
    local binary=$1 label=$2 traced=$3 image="$OUT/$2.img"
    if (( SINGLE )); then
        image=$CANDIDATE_IMAGE
    elif (( CLONES )); then
        if [[ $label == baseline-* ]]; then image=$BASE_IMAGE; else image=$CANDIDATE_IMAGE; fi
    else
        cp --reflink=auto --sparse=always "$IMAGE" "$image"
        chmod u+rw "$image"
        # Finish image copying before timing. No global cache eviction.
        sync "$image"
    fi
    mount_daemon "$binary" "$image" rw "$OUT/$label.rw" "$traced"
    df -B1 "$MP" > "$OUT/$label.initial.df"
    local target="$MP/.ufs-benchmark-$label.bin"
    [[ ! -e $target && ! -L $target ]]
    # Phase includes explicit file fsync, not merely return from write().
    phase "$label" allocate "$BYTES" dd if="$PAYLOAD" of="$target" bs=1M conv=fsync status=progress
    phase "$label" verify_rw "$BYTES" verify "$target"
    phase "$label" overwrite "$BYTES" dd if="$PAYLOAD" of="$target" bs=1M conv=notrunc,fsync status=progress
    phase "$label" verify_overwrite "$BYTES" verify "$target"
    unmount_daemon
    mount_daemon "$binary" "$image" ro "$OUT/$label.ro" "$traced"
    phase "$label" verify_ro "$BYTES" verify "$target"
    unmount_daemon
    mount_daemon "$binary" "$image" rw "$OUT/$label.reclaim" "$traced"
    phase "$label" delete 0 rm -- "$target"
    unmount_daemon
    # Final read-only remount verifies deletion and records free-space stats.
    mount_daemon "$binary" "$image" ro "$OUT/$label.final" "$traced"
    [[ ! -e $target && ! -L $target ]]
    df -B1 "$MP" > "$OUT/$label.final.df"
    unmount_daemon
    awk 'NR==2 {print $2,$3,$4}' "$OUT/$label.initial.df" > "$OUT/$label.initial.space"
    awk 'NR==2 {print $2,$3,$4}' "$OUT/$label.final.df" > "$OUT/$label.final.space"
    if ! cmp -s "$OUT/$label.initial.space" "$OUT/$label.final.space"; then
        echo "Free-space difference after delete (inspect initial/final df)" >&2
    fi
    echo "$label: all hashes and remount checks passed"
}
if (( SINGLE )); then
    run_one "$CANDIDATE" writeback-1 "$TRACE"
elif [[ $TRACE == 1 ]]; then
    # Traced timing is not comparable to untraced timing. Use fresh clones.
    run_one "$BASE" baseline-traced 1
    run_one "$CANDIDATE" candidate-traced 1
else
    for ((r=1;r<=REPEATS;r++)); do
        # Alternate order to mitigate cache/order effects across repeats.
        if ((r%2)); then run_one "$BASE" "baseline-$r" 0; run_one "$CANDIDATE" "candidate-$r" 0
        else run_one "$CANDIDATE" "candidate-$r" 0; run_one "$BASE" "baseline-$r" 0; fi
    done
fi
printf 'PASS\n' > "$OUT/status.txt"
printf 'Results: %s/results.tsv\n' "$OUT"
