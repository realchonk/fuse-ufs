#!/usr/bin/env python3
"""Capture and bundle PS5 UFS2 experiment metadata, without changing source images.

Install beside ps5-differential.py, ps5-allocation-evidence.py and ufs-inspect/.
Run as your normal user. Only capture uses sudo, with PS_DRIVE_KEY inherited.
"""
import argparse
import gzip
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import stat
import time
import subprocess
import sys
import tarfile
import tempfile
import ps5_dedup

HERE = Path(__file__).resolve().parent
LABEL = ps5_dedup.LABEL  # One label grammar for discovery, capture, pack and unpack.
SUFFIX = '.summary.json.gz'


def require(ok, message):
    if not ok:
        raise ValueError(message)


def command(args, **kwargs):
    return subprocess.run([str(a) for a in args], check=True, **kwargs)


def label_key(label):
    if label == 'SE-baseline':
        return ('SE', 0, -1)
    match = re.fullmatch(r'(S[A-H]?)(\d+)(?:\.(\d+))?', label)
    if match[3] is not None:
        return (match[1], int(match[2]), int(match[3]))
    return (match[1], 0, int(match[2]))


def series_label(series, group, number):
    return f'{series}{group}.{number}' if group else f'{series}{number}'


def image_path(args, label):
    return args.image_dir / ('ps5.img' if label == 'SE-baseline' else label.lower() + '-ps5.img')


def summary_path(args, label):
    return args.study_dir / (label + SUFFIX)


def load_summary(args, label):
    with gzip.open(summary_path(args, label), 'rt') as stream:
        data = json.load(stream)
    require(data.get('schema') == 1 and data.get('label') == label,
            f'{label}: summary schema or label mismatch')
    require(data['manifest'].get('complete'), f'{label}: incomplete summary')
    return data


def completed(args, label):
    path = summary_path(args, label)
    directory = args.study_dir / label
    table = args.study_dir / (label + '.inode3.bin')
    if path.exists():
        data = load_summary(args, label)
        require(directory.is_dir(), f'{label}: local snapshot missing; cannot export pointers')
        manifest = json.loads((directory / 'manifest.json').read_text())
        require(manifest == data['manifest'], f'{label}: local manifest differs from summary')
        for name in ('raw.bin', 'records.jsonl'):
            require((directory / name).is_file(), f'{label}: missing {name}')
        if table.exists():
            require(hashlib.sha256(table.read_bytes()).hexdigest() == data['sony']['sha256'],
                    f'{label}: inode 3 hash mismatch')
        return True
    require(not (directory.exists() or table.exists()),
            f'{label}: incomplete capture exists; preserve or move it aside before retrying')
    return False


def discover(args, images):
    labels = set()
    for path in args.study_dir.glob('*' + SUFFIX):
        label = path.name[:-len(SUFFIX)]
        if path.is_file() and LABEL.fullmatch(label):
            labels.add(label)
    if images:
        for path in args.image_dir.glob('s*-ps5.img'):
            label = path.name[:-len('-ps5.img')].upper()
            if path.is_file() and LABEL.fullmatch(label):
                labels.add(label)
        if image_path(args, 'SE-baseline').is_file():
            labels.add('SE-baseline')
    return sorted(labels, key=label_key)


def references(label, common_baseline=None):
    series, group, number = label_key(label)
    if label == 'SE-baseline':
        return []
    if label == 'SF16':
        # A restored SF1 image is not a native transition from SF15.
        return [('--baseline', 'SF1')]
    if series in ('SE', 'SF'):
        baseline = 'SE-baseline'
        previous = (('SE-baseline' if series == 'SE' else 'SE1') if number == 0
                    else f'{series}{number - 1}')
    elif number > 0:
        baseline = series_label(series, group, 0)
        if common_baseline and series in ('SA', 'SB', 'SC', 'SD'):
            baseline = common_baseline
        previous = baseline if number == 1 else series_label(series, group, number - 1)
    else:
        return []
    return [('--previous', previous), ('--baseline', baseline)]


def device_info(source):
    # Do not set the underlying disk globally read-only or mount it read/write.
    # Check for mounted children or existing device-mapper holders before opening.
    source = Path(source).resolve(strict=True)
    require(stat.S_ISBLK(source.stat().st_mode), f'{source}: not a block device')
    require(not (Path('/sys/dev/block') / f'{os.major(source.stat().st_rdev)}:{os.minor(source.stat().st_rdev)}' / 'partition').exists(),
            'specify the whole PS5 drive, not a partition')
    def inspect(node, root=False):
        require(not any(node.get('mountpoints') or []), f"{node['name']}: mounted; unmount first")
        if not root:
            require(node['type'] == 'part', f"{node['name']}: active holder; release first")
        for child in node.get('children', []):
            inspect(child)
    result = command(['lsblk','--json','--bytes','--output','NAME,PATH,TYPE,SIZE,LOG-SEC,MOUNTPOINTS,MODEL,TRAN',source],
                     stdout=subprocess.PIPE, text=True)
    nodes = json.loads(result.stdout)['blockdevices']
    require(len(nodes)==1 and nodes[0]['type']=='disk', 'expected one whole physical disk')
    inspect(nodes[0], True)
    return source, nodes[0]


def capture(args, states):
    pending = []
    if args.device:
        require(len(states) == 1, 'direct device capture requires exactly one explicit label')
    for label in states:
        if completed(args, label):
            require(not args.device, f'{label}: capture already exists; choose a new label')
            print(f'{label}: existing capture preserved', flush=True)
        else:
            if not args.device:
                require(image_path(args, label).is_file(), f'missing image: {image_path(args, label)}')
            pending.append(label)
    if not pending:
        return
    require(args.mountpoint is not None, '--mountpoint is required for new captures; use a distinct path for each concurrent capture')
    require(os.environ.get('PS_DRIVE_KEY'), 'export PS_DRIVE_KEY before capture')
    for path in (args.psstorage, args.fuse, args.differential, args.evidence):
        require(path.is_file(), f'missing tool: {path}')
    exporter = load_evidence_module(args.evidence)
    command(['sudo', '-v'])
    command(['sudo', 'mkdir', '-p', args.mountpoint])
    for label in pending:
        start = time.monotonic()
        source = image_path(args, label)
        if args.device:
            source, info = device_info(args.device)
            print(f"{label}: physical device {source} — {info.get('model')}, {info['size']:,} bytes", flush=True)
        print(f'\n{label}: capturing metadata only from {source}', flush=True)
        opts = []
        if not args.no_diff:
            for flag, ref in references(label, args.common_baseline):
                if summary_path(args, ref).is_file():
                    opts += [flag, summary_path(args, ref)]
                elif args.common_baseline and ref == args.common_baseline:
                    raise ValueError(f'missing shared baseline summary: {ref}')
        # The existing CLI verifies the Sony header, derives its own mapping,
        # and owns cleanup on mount failure. No --rw is ever passed.
        result = command(['sudo', '--preserve-env=PS_DRIVE_KEY', args.psstorage,
                          'mount', source, args.mountpoint, '--fuse-bin', args.fuse],
                         stdout=subprocess.PIPE, text=True)
        try:
            state = json.loads(result.stdout)
            require(state.get('read_write') is False and state.get('mapped') is True,
                    'psstorage did not report a read-only mapping')
            require(Path(state['source']).resolve() == source.resolve(), 'mapped source mismatch')
            mapper = '/dev/mapper/' + state['name']
            for dev in [mapper] + ([state['loop']] if state.get('loop') else []):
                ro = command(['sudo', 'blockdev', '--getro', dev],
                             stdout=subprocess.PIPE, text=True).stdout.strip()
                require(ro == '1', f'{dev}: not read-only')
            mount_opts = command(['findmnt','-n','-M',args.mountpoint,'-o','OPTIONS'],
                                 stdout=subprocess.PIPE,text=True).stdout.strip().split(',')
            require('ro' in mount_opts and 'rw' not in mount_opts, 'FUSE mount is not read-only')
            command(['sudo', sys.executable, args.differential, 'capture', mapper,
                     '-o', args.study_dir / label, '--label', label,
                     '--unknown-byte-limit', args.unknown_byte_limit,
                     *(['--full-inode-tables'] if args.full_inode_tables else []), *opts])
            require(completed(args, label), f'{label}: missing capture output')
            # Re-read local metadata only; validates every exported pointer hash.
            exporter.export_state(args.study_dir, label)
        finally:
            command(['sudo', args.psstorage, 'umount', args.mountpoint])
        size = (args.study_dir / label / 'raw.bin').stat().st_size
        print(f'{label}: complete — {size:,} raw metadata bytes, {time.monotonic()-start:.1f}s', flush=True)


def load_evidence_module(path):
    spec = importlib.util.spec_from_file_location('ps5_allocation_evidence', path)
    require(spec is not None and spec.loader is not None, f'cannot load {path}')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def package(args, states):
    for label in states:
        require(completed(args, label), f'{label}: capture is missing')
    destination = args.output or args.study_dir.parent / ('sony-experiments-dedup.tar.zst' if args.dedup else 'sony-experiments.tar.gz')
    require(not destination.exists(), f'archive already exists: {destination}; choose -o a new name')
    destination.parent.mkdir(parents=True, exist_ok=True)
    exporter = load_evidence_module(args.evidence)
    if args.dedup:
        manifest = {'schema': 1, 'states': states,
            'common_baseline': args.common_baseline,
            'predecessors': {s: dict(references(s, args.common_baseline)).get('--previous') for s in states},
            'notes': args.notes.read_text() if args.notes else None}
        ps5_dedup.pack(destination, states, manifest,
                       lambda label: load_summary(args, label),
                       lambda label: exporter.export_state(args.study_dir, label))
        return
    # Reuse the exact verified exporter, bypassing its older S<number>-only CLI.
    with tempfile.TemporaryDirectory(prefix='.ps5-experiments-', dir=destination.parent) as tmp:
        temp = Path(tmp)
        evidence = temp / 'sony-allocation-evidence.json.gz'
        # Stream one state at a time; avoid accumulating large 4 TB captures in RAM.
        with gzip.open(evidence, 'wt', compresslevel=6) as out:
            out.write('{"schema":1,"kind":"ps5-indirect-pointer-evidence","states":[')
            for i, label in enumerate(states):
                if i:
                    out.write(',')
                json.dump(exporter.export_state(args.study_dir, label), out,
                          sort_keys=True, separators=(',', ':'))
            out.write(']}')
        manifest = temp / 'experiments.json'
        manifest.write_text(json.dumps({'schema': 1, 'states': states,
            'common_baseline': args.common_baseline,
            'predecessors': {s: dict(references(s, args.common_baseline)).get('--previous') for s in states},
            'notes': args.notes.read_text() if args.notes else None}, indent=2) + '\n')
        archive = temp / 'archive.tar.gz'
        with tarfile.open(archive, 'w:gz') as tar:
            for label in states:
                tar.add(summary_path(args, label), arcname=label + SUFFIX)
            tar.add(evidence, arcname=evidence.name)
            tar.add(manifest, arcname=manifest.name)
        # Publish exclusively, after successful close; never replace an old bundle.
        os.link(archive, destination)
    print(f'\n{destination} ({destination.stat().st_size:,} bytes) — {len(states)} states', flush=True)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('action', choices=('capture', 'package', 'run', 'list'))
    p.add_argument('states', nargs='*', help='explicit labels, e.g. SA0 SA1 SA2 SE-baseline; default discovers S0–S9, SA–SH and SE-baseline (all valid labels)')
    p.add_argument('--device', type=Path, help='physical PS5 disk; capture one explicit state without a full image')
    p.add_argument('--common-baseline', help='existing exact restored 256 GB baseline label, e.g. S0 or SA0')
    p.add_argument('--image-dir', type=Path, default=Path('/mnt/devdrive'))
    p.add_argument('--study-dir', type=Path, default=Path('/mnt/devdrive/sony-study'))
    p.add_argument('--mountpoint', type=Path, help='explicit mount directory required for new captures; use a unique path per concurrent capture (no default)')
    p.add_argument('--psstorage', type=Path, default=Path.home() / 'other/ps-extended-storage/.venv/bin/psstorage')
    p.add_argument('--fuse', type=Path, default=HERE.parent / 'fuse-ufs-bin')
    p.add_argument('--differential', type=Path, default=HERE / 'ps5-differential.py')
    p.add_argument('--evidence', type=Path, default=HERE / 'ps5-allocation-evidence.py')
    p.add_argument('-o', '--output', type=Path, help='new archive filename')
    p.add_argument('--dedup', action='store_true', help='deduplicate raw payload chunks across states; output .tar.zst (default) or .tar.gz')
    p.add_argument('--notes', type=Path, help='optional operation log to include in archive')
    p.add_argument('--full-inode-tables', action='store_true', help='capture uninitialized inode blocks as well')
    p.add_argument('--unknown-byte-limit', type=int, default=16*1024*1024, help='raw bytes per unknown category (-1 unlimited, 0 inventory only; default 16 MiB)')
    p.add_argument('--no-diff', action='store_true', help='capture independent summaries, without embedded diffs')
    args = p.parse_args()
    require(args.unknown_byte_limit >= -1, 'unknown byte limit must be -1 or nonnegative')
    require(not args.device or (args.action == 'capture' and len(args.states) == 1), '--device requires capture and one explicit state')
    require(not args.common_baseline or LABEL.fullmatch(args.common_baseline), 'invalid shared baseline label')
    args.study_dir.mkdir(parents=True, exist_ok=True)
    states = args.states or discover(args, images=args.action != 'package')
    require(states and all(LABEL.fullmatch(s) for s in states) and len(set(states)) == len(states),
            'no states found, invalid labels, or duplicate states')
    states = sorted(states, key=label_key)
    if args.action == 'list':
        for label in states:
            print(f'{label}: image={image_path(args, label).is_file()} summary={summary_path(args, label).is_file()}')
        return
    if args.action in ('capture', 'run'):
        capture(args, states)
    if args.action in ('package', 'run'):
        package(args, states)


if __name__ == '__main__':
    try:
        main()
    except KeyboardInterrupt:
        sys.exit('interrupted')
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as exc:
        sys.exit(f'error: {exc}')
