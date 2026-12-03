#!/usr/bin/env python3
"""Export omitted UFS2 indirect pointer tables from existing ufs-inspect snapshots.

Read-only: no disk device, mount, key, or package payload is accessed.
Usage: python3 ps5-allocation-evidence.py /mnt/devdrive/sony-study -o evidence.json.gz
"""
import argparse
import base64
import collections
import gzip
import hashlib
import json
import os
from pathlib import Path
import struct
import sys
import tempfile
import zlib


def fail(msg):
    raise ValueError(msg)


def read_record(f, row):
    offset, length = row['raw_offset'], row['length']
    if not isinstance(offset, int) or not isinstance(length, int) or offset < 0 or length <= 0:
        fail('invalid record range: ' + row['key'])
    f.seek(offset)
    b = f.read(length)
    if len(b) != length or hashlib.sha256(b).hexdigest() != row['sha256']:
        fail('record verification failed: ' + row['key'])
    return b


def export_state(root, label):
    directory = root / label
    manifest = json.loads((directory / 'manifest.json').read_text())
    if manifest.get('schema') != 1 or not manifest.get('complete'):
        fail(f'{label}: incomplete or unsupported manifest')
    geometry = manifest['geometry']
    bs, fs, endian = geometry['bsize'], geometry['fsize'], geometry['_endian']
    if (bs, fs, endian) != (65536, 8192, '<'):
        fail(f'{label}: unexpected geometry')
    summary_path = root / (label + '.summary.json.gz')
    with gzip.open(summary_path, 'rt') as f:
        summary = json.load(f)
    if summary['manifest']['geometry'] != geometry:
        fail(f'{label}: summary geometry differs from local snapshot')
    expected = {k:v for k,v in summary['records'].items() if v['kind'] == 'indirect'}
    seen = set()
    counts = collections.Counter()
    tables = {}
    with (directory / 'raw.bin').open('rb') as raw, (directory / 'records.jsonl').open() as index:
        for line in index:
            row = json.loads(line)
            k = row['key']
            if k in seen:
                fail(f'{label}: duplicate record {k}')
            seen.add(k)
            counts[row['kind']] += 1
            if row['kind'] != 'indirect':
                continue
            if k not in expected or any(row[a] != expected[k][a] for a in ('sha256','volume_offset','length','fields')):
                fail(f'{label}: pointer table differs from original summary: {k}')
            if row['length'] != bs or row['volume_offset'] % bs:
                fail(f'{label}: unaligned or incomplete pointer table: {k}')
            b = read_record(raw, row)
            # Store exact bytes, including null pointers and unused slots.
            tables[k] = {a:row[a] for a in ('volume_offset','length','sha256','fields')}
            tables[k]['raw_zlib_b64'] = base64.b64encode(zlib.compress(b, 6)).decode('ascii')
            tables[k]['nonzero_pointers'] = sum(p[0] != 0 for p in struct.iter_unpack('<q', b))
    if len(seen) != manifest['record_count'] or set(tables) != set(expected):
        fail(f'{label}: record inventory mismatch')
    print(f'{label}: {len(tables)} verified indirect tables, {len(tables)*bs:,} raw bytes', file=sys.stderr)
    return {'label':label, 'geometry':geometry, 'sony_sha256':summary['sony']['sha256'],
            'record_counts':dict(counts), 'indirect':tables}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('root', type=Path, help='directory containing S0/, S1/, ... and summaries')
    parser.add_argument('-o','--output', required=True, type=Path)
    parser.add_argument('--states', nargs='+', default=[f'S{i}' for i in range(10)])
    args = parser.parse_args()
    if args.output.exists(): fail(f'output already exists: {args.output}')
    if len(set(args.states)) != len(args.states) or any(not s.startswith('S') or not s[1:].isdigit() for s in args.states):
        fail('states must be distinct S<number> labels')
    result = {'schema':1,'kind':'ps5-indirect-pointer-evidence','states':[]}
    for state in args.states:
        result['states'].append(export_state(args.root,state))
    # Write to a temporary file; publish without replacing an existing output.
    with tempfile.NamedTemporaryFile(dir=args.output.parent, prefix='.allocation-evidence-', delete=False) as temp:
        path = Path(temp.name)
        try:
            with gzip.GzipFile(fileobj=temp, mode='wb', mtime=0) as g:
                g.write(json.dumps(result,separators=(',',':'),sort_keys=True).encode())
            temp.flush()
            os.link(path, args.output)
        finally:
            path.unlink(missing_ok=True)
    print(f'{args.output}: {args.output.stat().st_size:,} bytes')


if __name__ == '__main__':
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError) as exc:
        sys.exit(f'error: {exc}')
