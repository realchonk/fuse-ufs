#!/usr/bin/env python3
"""SH: prepare four independent BGFT metadata restoration controls.

Run as the ordinary user with PS_DRIVE_KEY exported. No physical disk writes.
The SG2 source archive and baseline image are never edited.
"""
import argparse
import base64
import gzip
import hashlib
import json
import os
from pathlib import Path
import shlex
import shutil
import stat
import subprocess
import sys
import tempfile
import zlib

import ps5_dedup as dedup

HERE = Path(__file__).resolve().parent
TASK = '/user/bgft/task'
TARGET = TASK + '/10000001'
TITLE = 'CUSA02421'
CONTENT = 'UP4139-CUSA02421_00-MAMA02GP40000003'
EXPECTED = {
    'd0.pdb': (2165, '72cad893dc1d75c80da1a8f2f123fd7882bc4306c9bacd34b3c36ffc14fc48fe'),
    'd1.pdb': (369, '55ec048bf9caf0be8239245011a30c285ff73253b0f5c0f28199919705d2e6a1'),
}
APP = '/user/app/' + TITLE
VARIANTS = {'SH0': (False, False), 'SH1': (True, False),
            'SH2': (False, True), 'SH3': (True, True)}
ABSENT = (
    APP, '/user/patch/' + TITLE,
    '/user/playgo/app/' + CONTENT, '/system_data/playgo/' + TITLE,
    '/user/appmeta/' + TITLE,
)


def require(ok, message):
    if not ok:
        raise ValueError(message)


def cmd(*args, **kwargs):
    return subprocess.run([str(x) for x in args], check=True, **kwargs)


def sha(raw):
    return hashlib.sha256(raw).hexdigest()


def inode_at(summary, path):
    ino = 2
    for part in path.strip('/').split('/'):
        prefix = f'dir/{ino}/'
        matches = [e['ino'] for k, rec in summary['records'].items()
                   if k.startswith(prefix) for e in rec['fields']['entries']
                   if e['ino'] and bytes.fromhex(e['name_hex']) == part.encode()]
        if not matches:
            return None
        require(len(matches) == 1, f'duplicate directory entry: {path}')
        ino = matches[0]
    return ino


def attributes(summary, path, expected_type):
    ino = inode_at(summary, path)
    require(ino is not None, f'missing source path: {path}')
    f = summary['records'][f'inode/{ino}']['fields']
    require(stat.S_IFMT(f['mode']) == expected_type, f'wrong inode type: {path}')
    require(f['flags'] == 0 and f['extsize'] == 0,
            f'unsupported source flags or extended attributes: {path}')
    return {k: f[k] for k in ('mode', 'uid', 'gid', 'atime', 'atimensec',
                              'mtime', 'mtimensec')}


def payload(summary, name, reader=None):
    path = TARGET + '/' + name
    rows = [f for f in summary['manifest']['coverage']['app_files'] if f['path'] == path]
    require(len(rows) == 1, f'expected one capture for {path}')
    f = rows[0]
    size, digest = EXPECTED[name]
    require(f['size'] == size == f['captured_bytes'] and not f['hole_ranges'],
            f'incomplete or unexpected logical file: {path}')
    require(inode_at(summary, path) == f['inode'], f'path/inode mismatch: {path}')
    prefix = f"app-metadata/{f['inode']}/"
    records = sorted((rec for k, rec in summary['records'].items() if k.startswith(prefix)),
                     key=lambda rec: rec['fields']['logical_offset'])
    raw = bytearray()
    for rec in records:
        require(rec['fields']['logical_offset'] == len(raw), f'gap or overlap: {path}')
        enc = rec['raw_zlib_b64']
        part = (reader.read(enc) if reader is not None else
                zlib.decompress(base64.b64decode(enc, validate=True)))
        require(len(part) == rec['length'] and sha(part) == rec['sha256'],
                f'captured record hash mismatch: {path}')
        raw.extend(part)
    require(len(raw) == size and sha(raw) == digest, f'not the original SG2 payload: {path}')
    return bytes(raw)


def recover(archive):
    # Extract only the fixed SG2 summary and chunk store, not arbitrary paths.
    with tempfile.TemporaryDirectory(prefix='ps5-sh-source-') as tmp:
        root = Path(tmp)
        wanted = {'dedup.json', 'summaries/SG2.json', 'chunks.bin'}
        seen = set()
        with dedup.archive(archive, False) as tar:
            for item in tar:
                if item.name not in wanted:
                    continue
                require(item.isfile() and item.name not in seen, 'invalid archive member')
                seen.add(item.name)
                dest = root / Path(item.name).name
                with tar.extractfile(item) as inp, dest.open('xb') as out:
                    shutil.copyfileobj(inp, out)
                require(dest.stat().st_size == item.size, 'truncated archive member')
        require(seen == wanted, 'SG2 summary or chunk store missing')
        meta = json.loads((root / 'dedup.json').read_text())
        require(meta['schema'] == dedup.SCHEMA and meta['chunk_size'] == dedup.CHUNK
                and 'SG2' in meta['states'], 'unsupported SG archive')
        s = json.loads((root / 'SG2.json').read_text())
        require(s['label'] == 'SG2' and s['manifest']['complete']
                and s['manifest']['coverage']['version'] == 4, 'expected completed SG2 V4')
        with (root / 'chunks.bin').open('rb') as store:
            reader = dedup.Reader(store)
            files = {name: {'data': base64.b64encode(payload(s, name, reader)).decode(),
                            'attrs': attributes(s, TARGET + '/' + name, stat.S_IFREG)}
                     for name in EXPECTED}
        return {'files': files, 'task': attributes(s, TASK, stat.S_IFDIR),
                'target': attributes(s, TARGET, stat.S_IFDIR),
                'app': attributes(s, APP, stat.S_IFDIR),
                'source_archive': str(archive), 'source_state': 'SG2'}


def mount_info(target):
    # Exact mountpoint and mount ID: never fall through to the host directory.
    matches = []
    for line in Path('/proc/self/mountinfo').read_text().splitlines():
        left, right = line.split(' - ', 1)
        fields = left.split()
        import re
        name = re.sub(r'\\([0-7]{3})', lambda m: chr(int(m[1], 8)), fields[4])
        if name == str(target):
            matches.append((fields[0], fields[5].split(','), right.split()[0]))
    require(len(matches) == 1, 'expected one managed mount at the exact mountpoint')
    return matches[0]


def validate_mount(target, mount_id):
    mid, opts, typ = mount_info(target)
    require(mid == str(mount_id) and typ == 'fuse.ufs'
            and 'rw' in opts and 'ro' not in opts, 'not the expected writable UFS mount')


def safe_path(root, relative, missing=False):
    # Reject symlinks, other filesystems and unexpected non-directory ancestors.
    root_dev = root.stat().st_dev
    path = root
    parts = relative.strip('/').split('/')
    for i, part in enumerate(parts):
        require(part not in ('', '.', '..'), 'unsafe path component')
        path = path / part
        try:
            info = path.lstat()
        except FileNotFoundError:
            if missing:
                return None
            raise
        require(not stat.S_ISLNK(info.st_mode) and info.st_dev == root_dev,
                f'unsafe mounted path: {path}')
        if i < len(parts) - 1:
            require(stat.S_ISDIR(info.st_mode), f'not a directory: {path}')
    return path


def set_attrs(path, attrs):
    require(attrs['uid'] == attrs['gid'] == 0 and stat.S_IMODE(attrs['mode']) == 0o770,
            'unexpected SG2 owner or permissions')
    os.chown(path, attrs['uid'], attrs['gid'], follow_symlinks=False)
    os.chmod(path, stat.S_IMODE(attrs['mode']))
    os.utime(path, ns=(attrs['atime'] * 10**9 + attrs['atimensec'],
                      attrs['mtime'] * 10**9 + attrs['mtimensec']), follow_symlinks=False)


def restore_metadata(root, mount_id, recovered, label):
    require(os.geteuid() == 0, 'metadata restoration requires sudo')
    want_task, want_app = VARIANTS[label]
    validate_mount(root, mount_id)
    require(set(recovered['files']) == set(EXPECTED), 'unexpected payload inventory')
    for name, item in recovered['files'].items():
        data = base64.b64decode(item['data'], validate=True)
        require((len(data), sha(data)) == EXPECTED[name], 'unexpected payload bytes')
    for path in ABSENT:
        require(safe_path(root, path, missing=True) is None, f'baseline contains {path}')
    bgft = safe_path(root, '/user/bgft')
    require(bgft.is_dir(), 'baseline must contain native BGFT directory')
    task = safe_path(root, TASK, missing=True)
    if task is not None:
        require(task.is_dir() and not any(task.iterdir()), 'baseline BGFT task root is not empty')
    if want_task:
        created_parent = task is None
        if created_parent:
            task = bgft / 'task'
            task.mkdir(mode=0o770)
        target = task / '10000001'
        target.mkdir(mode=0o770)  # exclusive; never overwrite existing task
        for name, item in recovered['files'].items():
            path = target / name
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o770)
            with os.fdopen(fd, 'wb') as f:
                f.write(base64.b64decode(item['data'], validate=True))
                f.flush()
                set_attrs(path, item['attrs'])
                os.fsync(f.fileno())
            require((path.stat().st_size, sha(path.read_bytes())) == EXPECTED[name],
                    f'write verification failed: {name}')
            info = path.stat()
            require(info.st_uid == info.st_gid == 0 and stat.S_IMODE(info.st_mode) == 0o770,
                    f'owner/mode verification failed: {name}')
        set_attrs(target, recovered['target'])
        if created_parent:
            set_attrs(task, recovered['task'])
    if want_app:
        parent = safe_path(root, '/user/app')
        require(parent.is_dir(), 'native app parent is missing')
        app = parent / TITLE
        app.mkdir(mode=0o770)
        set_attrs(app, recovered['app'])
        require(not any(app.iterdir()), 'application directory not empty')
    validate_mount(root, mount_id)
    cmd('sync', '-f', root)


def summary(study, label):
    with gzip.open(study / (label + dedup.SUFFIX), 'rt') as f:
        return json.load(f)


def check_baseline(s):
    require(not s['verification']['findings'], 'baseline has standard verification findings')
    for path in ABSENT + (TARGET,):
        require(inode_at(s, path) is None, f'baseline contains {path}')
    # An empty task root is allowed. Check all entries, not just the known ID.
    ino = inode_at(s, TASK)
    if ino is not None:
        for k, rec in s['records'].items():
            if k.startswith(f'dir/{ino}/'):
                require(all(not e['ino'] or bytes.fromhex(e['name_hex']) in (b'.', b'..')
                            for e in rec['fields']['entries']), 'baseline has other BGFT tasks')


def children(s, path):
    ino = inode_at(s, path)
    require(ino is not None, f'missing directory: {path}')
    attributes(s, path, stat.S_IFDIR)
    return sorted(bytes.fromhex(e['name_hex']).decode()
                  for k, rec in s['records'].items()
                  if k.startswith(f'dir/{ino}/')
                  for e in rec['fields']['entries']
                  if e['ino'] and bytes.fromhex(e['name_hex']) not in (b'.', b'..'))


def check_candidate(s, label, recovered):
    want_task, want_app = VARIANTS[label]
    require(not s['verification']['findings'], f'{label}: standard verification findings')
    for path in ABSENT:
        if path == APP and want_app:
            require(children(s, APP) == [], f'{label}: nonempty application directory')
            actual = attributes(s, APP, stat.S_IFDIR)
            require(all(actual[k] == recovered['app'][k] for k in ('mode', 'uid', 'gid')),
                    f'{label}: application directory attributes differ')
        else:
            require(inode_at(s, path) is None, f'{label}: unexpected {path}')
    root_ino = inode_at(s, TASK)
    if want_task:
        require(children(s, TASK) == ['10000001'], f'{label}: unexpected BGFT task inventory')
        require(children(s, TARGET) == sorted(EXPECTED), f'{label}: unexpected task files')
        for name in EXPECTED:
            payload(s, name)
            actual = attributes(s, TARGET + '/' + name, stat.S_IFREG)
            require(all(actual[k] == recovered['files'][name]['attrs'][k]
                        for k in ('mode', 'uid', 'gid')), f'{label}: file attributes differ')
        for path, key in ((TASK, 'task'), (TARGET, 'target')):
            actual = attributes(s, path, stat.S_IFDIR)
            require(all(actual[k] == recovered[key][k] for k in ('mode', 'uid', 'gid')),
                    f'{label}: task directory attributes differ')
    else:
        require(root_ino is None or children(s, TASK) == [], f'{label}: unexpected BGFT task')


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument('--baseline', type=Path, required=True, help='clean native image, e.g. sg0-ps5.img')
    p.add_argument('--archive', type=Path, required=True, help='sony-SG-v4.tar.zst containing SG2')
    p.add_argument('--work-dir', type=Path, required=True, help='NEW directory for clone and evidence')
    p.add_argument('--mountpoint', type=Path, required=True)
    p.add_argument('--psstorage', type=Path, default=Path.home()/'other/ps-extended-storage/.venv/bin/psstorage')
    p.add_argument('--fuse', type=Path, default=HERE.parent/'fuse-ufs-bin')
    p.add_argument('--full-copy', action='store_true', help='allow a full sparse copy instead of requiring reflink')
    p.add_argument('--control-only', action='store_true', help='generate only the RW no-op control SH0')
    a = p.parse_args()
    require(os.geteuid() != 0, 'run as ordinary user; the tool invokes sudo')
    require(os.environ.get('PS_DRIVE_KEY'), 'export PS_DRIVE_KEY first')
    baseline = a.baseline.resolve(strict=True)
    archive = a.archive.resolve(strict=True)
    require(baseline.is_file() and archive.is_file(), 'regular image and archive required')
    fuse, psstorage = a.fuse.resolve(strict=True), a.psstorage.resolve(strict=True)
    require(fuse.is_file() and psstorage.is_file(), 'missing tools')
    work = a.work_dir.resolve()
    work.mkdir(parents=True, exist_ok=False, mode=0o700)
    study = work/'captures'
    target = a.mountpoint.resolve()
    recovered = recover(archive)
    # No raw recovered payloads are published. Use stdin for the root helper.
    report = {'baseline': str(baseline), 'source_archive': str(archive),
              'source_state': 'SG2', 'control_only': a.control_only,
              'files': {name: {'length': size, 'sha256': digest}
                        for name, (size, digest) in EXPECTED.items()}}
    print(json.dumps(report, indent=2), flush=True)
    cmd('sudo', '-v')
    require(not cmd('sudo', 'losetup', '-j', baseline, capture_output=True, text=True).stdout.strip(),
            'baseline image already attached; release it before cloning')
    cmd('sudo', 'mkdir', '-p', target)
    # Current psstorage does not explicitly select the PS5 profile. Keep the
    # existing manager and pass an executable wrapper to choose that profile.
    wrapper = work/'fuse-ps5'
    wrapper.write_text('#!/bin/sh\nexec ' + shlex.quote(str(fuse)) + ' --profile ps5 "$@"\n')
    wrapper.chmod(0o700)
    original = work/'original'
    original.mkdir()
    (original/'sh0-ps5.img').symlink_to(baseline)

    def capture(label, image_dir=work, study_dir=study):
        cmd(sys.executable, HERE/'ps5-experiments.py', 'capture', label,
            '--image-dir', image_dir, '--study-dir', study_dir, '--mountpoint', target,
            '--psstorage', psstorage, '--fuse', wrapper,
            '--unknown-byte-limit', '-1', '--no-diff')
        return summary(study_dir, label)

    before = capture('SH0', original, original/'captures')
    check_baseline(before)
    labels = ['SH0'] if a.control_only else list(VARIANTS)
    copy_opts = ('--reflink=never', '--sparse=always') if a.full_copy else (
        '--reflink=always', '--sparse=auto')
    report['standard_findings_before'] = before['verification']['findings']
    report['inode3_before'] = before['sony']['sha256']
    report['variants'] = {}
    report['warning'] = ('Experimental RW profile does not maintain Sony allocation records; '
                         'native acceptance and reconciliation are not established.')
    for label in labels:
        want_task, want_app = VARIANTS[label]
        clone = work/(label.lower() + '-ps5.img')
        require(not clone.exists(), f'clone already exists: {clone}')
        cmd('cp', *copy_opts, '--', baseline, clone)
        clone.chmod(stat.S_IMODE(clone.stat().st_mode) | stat.S_IWUSR)
        require(not os.path.samefile(baseline, clone), 'clone is not independent')
        state = json.loads(cmd('sudo', '--preserve-env=PS_DRIVE_KEY', psstorage,
                               'mount', clone, target, '--rw', '--fuse-bin', wrapper,
                               capture_output=True, text=True).stdout)
        try:
            require(state['read_write'] is True and state['mapped'] is True
                    and Path(state['source']).resolve() == clone.resolve()
                    and Path(state['target']).resolve() == target, 'unexpected RW mapping')
            validate_mount(target, state['mount_id'])
            for dev in ('/dev/mapper/' + state['name'], state['loop']):
                require(dev and cmd('sudo', 'blockdev', '--getro', dev,
                                    capture_output=True, text=True).stdout.strip() == '0',
                        'mapping is not writable')
            cmd('sudo', sys.executable, Path(__file__).resolve(), '_restore', target,
                state['mount_id'], label, input=json.dumps(recovered), text=True)
        finally:
            cmd('sudo', psstorage, 'umount', target)
        after = capture(label)
        check_candidate(after, label, recovered)
        report['variants'][label] = {
            'clone': str(clone), 'bgft_task': want_task, 'empty_app_directory': want_app,
            'standard_findings': after['verification']['findings'],
            'inode3_sha256': after['sony']['sha256'],
            'native_result': None,
        }
        print(f'{label}: verified {clone}', flush=True)
    notes = work/'SH-notes.json'
    notes.write_text(json.dumps(report, indent=2) + '\n')
    cmd(sys.executable, HERE/'ps5-experiments.py', 'package', *labels,
        '--study-dir', study, '--notes', notes, '--dedup', '-o', work/'sony-SH-pre-attach.tar.zst')
    print(f'\nEvidence: {work/"sony-SH-pre-attach.tar.zst"}', flush=True)
    print(report['warning'], flush=True)


if __name__ == '__main__':
    try:
        if len(sys.argv) > 1 and sys.argv[1] == '_restore':
            require(len(sys.argv) == 5 and sys.argv[4] in VARIANTS,
                    'invalid internal arguments')
            restore_metadata(Path(sys.argv[2]), sys.argv[3], json.load(sys.stdin), sys.argv[4])
        else:
            main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.CalledProcessError) as exc:
        sys.exit(f'error: {exc}')
