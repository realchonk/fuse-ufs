#!/usr/bin/env python3
"""Capture and compare offline PS5 UFS2 metadata; never write to the source.

Install in fuse-ufs/scripts beside ufs-inspect/. Python 3.9+, stdlib only.
The output .summary.json.gz is self-contained for Sony allocation analysis.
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
import subprocess
import sys
import zlib


def require(ok, message):
    if not ok:
        raise ValueError(message)


def packed(data):
    return base64.b64encode(zlib.compress(data, 6)).decode('ascii')


def sha(data):
    return hashlib.sha256(data).hexdigest()


def pread_exact(fd, offset, length):
    result = bytearray()
    while len(result) < length:
        chunk = os.pread(fd, length-len(result), offset+len(result))
        require(chunk, f'short read at {offset+len(result):#x}')
        result.extend(chunk)
    return bytes(result)


def load_snapshot(path):
    manifest = json.loads((path/'manifest.json').read_text())
    require(manifest.get('complete') and manifest.get('schema') == 1,
            'incomplete or unsupported ufs-inspect snapshot')
    rows = {}
    with (path/'records.jsonl').open() as f:
        for line in f:
            row = json.loads(line)
            require(row['key'] not in rows, 'duplicate snapshot key')
            rows[row['key']] = row
    require(len(rows) == manifest['record_count'], 'record count mismatch')
    return manifest, rows


def raw_record(f, row):
    f.seek(row['raw_offset'])
    data = f.read(row['length'])
    require(len(data) == row['length'] and sha(data) == row['sha256'],
            f"invalid snapshot record {row['key']}")
    return data


def read_sony_table(source, base, snapshot):
    manifest, rows = load_snapshot(snapshot)
    g = manifest['geometry']
    ino = rows['inode/3']['fields']
    bs, fs = g['bsize'], g['fsize']
    require((ino['mode'] & 0xf000) == 0x8000 and ino['size'] == bs and ino['nlink'] > 0,
            'inode 3 is not the expected hidden single-block regular file')
    ptr = ino['db'][0]
    require(ptr > 0 and ptr % g['frag'] == 0 and ptr+g['frag'] <= g['size']
            and not any(ino['db'][1:]) and not any(ino['ib']), 'invalid inode 3 extent')
    fd = os.open(source, os.O_RDONLY)
    try:
        table = pread_exact(fd, base+ptr*fs, bs)
        # Detect source changes across the inspector acquisition. Offline source
        # is still mandatory; these two checks cannot detect all live changes.
        for key in ('inode/3', 'sb/primary'):
            row = rows[key]
            current = pread_exact(fd, base+row['volume_offset'], row['length'])
            require(sha(current) == row['sha256'], f'{key} changed during capture')
        return table
    finally:
        os.close(fd)


def region_stats(bitmap, ndblk):
    # PS5 geometry: one bitmap byte describes one 64 KiB block.
    # A region is 2048 complete blocks; retain exact raw bitmap separately.
    result = []
    for start in range(0, ndblk//8, 2048):
        segment = bitmap[start:min(start+2048, ndblk//8)]
        full = segment.count(255)
        used = segment.count(0)
        result.append([len(segment), full, len(segment)-full-used, used,
                       sum(bin(b).count('1') for b in segment if b not in (0,255))+8*full])
    return result


def region_masks(regions):
    free = partial = 0
    for i, (total, full, mixed, used, _) in enumerate(regions):
        if full == total:
            free |= 1 << i
        elif i and (full or mixed):
            partial |= 1 << i
    return free, partial


def summarize(snapshot, table, label=None):
    manifest, rows = load_snapshot(snapshot)
    g = manifest['geometry']
    require((g['_endian'], g['bsize'], g['fsize'], g['frag']) == ('<',65536,8192,8),
            'unsupported PS5 geometry; retain raw snapshot for investigation')
    ncg = g['ncg']
    require(0 < g['fpg'] <= 26*2048*8, 'unsupported cylinder group region count')
    require(len(table) == g['bsize'] and 12+52*ncg <= len(table), 'unexpected table size')
    header = list(struct.unpack_from('<3I', table))
    require(header[1] == 52*ncg, 'unexpected Sony record-area length')
    result = dict(schema=1, label=label or manifest.get('label'), manifest=manifest,
                  verification=json.loads((snapshot/'verification.json').read_text()),
                  sony=dict(header_words=header, sha256=sha(table), raw_zlib_b64=packed(table)),
                  groups=[], records={}, region_columns=['complete_blocks','fully_free_blocks',
                  'mixed_blocks','fully_allocated_blocks','free_fragments'])
    with (snapshot/'raw.bin').open('rb') as f:
        sb = raw_record(f, rows['sb/primary'])
        result['sony']['superblock_words_0x290_0x2a7'] = list(struct.unpack_from('<6I',sb,0x290))
        result['sony']['marker_matches_low32'] = header[2] == struct.unpack_from('<I',sb,0x290)[0]
        summary = raw_record(f, rows['summary'])
        require(len(summary) >= 16*ncg, 'short UFS summary area')
        for i in range(ncg):
            row = rows[f'cg/{i}']
            c = row['fields']
            data = raw_record(f,row)
            n = c['ndblk']
            off = c['freeoff']
            require(c['cgx'] == i and 0 < n <= g['fpg'] and
                    0 <= off <= len(data)-(n+7)//8, f'invalid CG {i} bitmap geometry')
            bits = data[off:off+(n+7)//8]
            regions = region_stats(bits,n)
            masks = region_masks(regions)
            words = list(struct.unpack_from('<13I',table,12+52*i))
            result['groups'].append(dict(cg=i, sony_words=words, fields=c,
                  raw_sha256=row['sha256'], raw_zlib_b64=packed(data),
                  summary_words=list(struct.unpack_from('<4i',summary,16*i)),
                  regions=regions, candidate_masks=list(masks),
                  mask_match=[(words[11]&0x03ffffff)==masks[0],(words[12]&0x03ffffff)==masks[1]]))
        for key,row in rows.items():
            if row['kind'] == 'cg':
                continue
            entry = {k:v for k,v in row.items() if k != 'raw_offset'}
            # Full raw primary/alternate superblocks, inodes, directories,
            # xattrs, summary and prefix. For indirect tables keep location,
            # hash, pointer-level fields; the local snapshot retains raw data.
            if row['kind'] != 'indirect':
                entry['raw_zlib_b64'] = packed(raw_record(f,row))
            result['records'][key] = entry
    result['sony']['mask_match_totals'] = [sum(x['mask_match'][i] for x in result['groups']) for i in range(2)]
    return result


def load_summary(path):
    with gzip.open(path,'rt') as f:
        s = json.load(f)
    require(s.get('schema') == 1, 'unsupported differential summary')
    return s


def field_delta(a,b):
    return {k:[a.get(k),b.get(k)] for k in sorted(a.keys()|b.keys()) if a.get(k)!=b.get(k)}


def compare(a,b):
    ga,gb = a['manifest']['geometry'],b['manifest']['geometry']
    identity = ('id0','id1','size','ncg','fpg','ipg','bsize','fsize','frag')
    require(all(ga[k]==gb[k] for k in identity),'different filesystem identities/geometries; do not compare across formats')
    out = dict(before=a['label'], after=b['label'], header_before=a['sony']['header_words'],
               header_after=b['sony']['header_words'], superblock=field_delta(ga,gb),
               changed_groups=[], changed_record_counts={}, added_records=[], removed_records=[], changed_records=[])
    for x,y in zip(a['groups'],b['groups']):
        require(x['cg']==y['cg'],'CG order mismatch')
        if (x['sony_words']==y['sony_words'] and x['raw_sha256']==y['raw_sha256']
                and x['summary_words']==y['summary_words']):
            continue
        out['changed_groups'].append(dict(cg=x['cg'], words=[{'offset':f'0x{i*4:02x}','before':p,'after':q,'delta':q-p,'xor':p^q}
             for i,(p,q) in enumerate(zip(x['sony_words'],y['sony_words'])) if p!=q],
             fields=field_delta(x['fields'],y['fields']), regions=[{'region':i,'before':p,'after':q}
             for i,(p,q) in enumerate(zip(x['regions'],y['regions'])) if p!=q],
             summary_before=x['summary_words'],summary_after=y['summary_words']))
    ar,br=a['records'],b['records']
    out['coverage_comparable'] = a['manifest'].get('coverage',{}).get('version',0) == b['manifest'].get('coverage',{}).get('version',0)
    out['added_records']=sorted(br.keys()-ar.keys())
    out['removed_records']=sorted(ar.keys()-br.keys())
    if not out['coverage_comparable']:
        extra = lambda row: row['kind'] in ('inode-table','reserved-padding','app-metadata','unknown-unowned','unknown-tail')
        out['coverage_only_records'] = sorted([k for k in out['added_records'] if extra(br[k])] + [k for k in out['removed_records'] if extra(ar[k])])
        out['added_records'] = [k for k in out['added_records'] if not extra(br[k])]
        out['removed_records'] = [k for k in out['removed_records'] if not extra(ar[k])]
    out['changed_records']=sorted(k for k in ar.keys()&br.keys() if ar[k]['sha256']!=br[k]['sha256'] or ar[k]['volume_offset']!=br[k]['volume_offset'])
    out['changed_record_counts']=dict(collections.Counter((br[k] if k in br else ar[k])['kind'] for k in out['added_records']+out['removed_records']+out['changed_records']))
    out['sony_word_change_counts']={f'0x{i*4:02x}':sum(x['sony_words'][i]!=y['sony_words'][i] for x,y in zip(a['groups'],b['groups'])) for i in range(13)}
    return out


def save(path, result):
    # Exclusive creation: never silently replace an experimental state.
    with path.open('xb') as raw:
        try:
            with gzip.GzipFile(fileobj=raw,mode='wb',mtime=0) as f:
                f.write(json.dumps(result,sort_keys=True,separators=(',',':')).encode())
        except Exception:
            raw.close(); path.unlink(); raise


def main():
    p=argparse.ArgumentParser(description=__doc__)
    sub=p.add_subparsers(dest='cmd',required=True)
    c=sub.add_parser('capture',help='run ufs-inspect and capture inode 3 from an offline decrypted source')
    c.add_argument('source'); c.add_argument('-o','--output',type=Path,required=True)
    c.add_argument('--base',type=lambda n:int(n,0),default=0); c.add_argument('--firmware')
    c.add_argument('--full-inode-tables',action='store_true'); c.add_argument('--unknown-byte-limit',type=int,default=16*1024*1024,help='raw bytes per unknown category (-1 unlimited, 0 inventory only; default 16 MiB)')
    c.add_argument('--inspector',type=Path,default=Path(__file__).resolve().parent/'ufs-inspect'/'ufs-inspect.py')
    s=sub.add_parser('summarize',help='summarize an existing snapshot plus separately dumped inode 3')
    s.add_argument('snapshot',type=Path); s.add_argument('--inode3',type=Path,required=True); s.add_argument('-o','--output',type=Path,required=True)
    for cmd in (c,s):
        cmd.add_argument('--label'); cmd.add_argument('--previous',type=Path); cmd.add_argument('--baseline',type=Path)
    d=sub.add_parser('diff',help='compare two compressed summaries without source disks'); d.add_argument('before',type=Path); d.add_argument('after',type=Path)
    args=p.parse_args()
    if args.cmd=='diff':
        print(json.dumps(compare(load_summary(args.before),load_summary(args.after)),indent=2)); return
    if args.cmd=='capture':
        snapshot=args.output
        out=snapshot.with_name(snapshot.name+'.summary.json.gz')
        table_path=snapshot.with_name(snapshot.name+'.inode3.bin')
        require(not any(x.exists() for x in (snapshot,out,table_path)),'output already exists')
        require(args.base>=0,'negative base')
        cmd=[sys.executable,str(args.inspector),'snapshot',args.source,'-o',str(snapshot),'--base',str(args.base),'--label',args.label or snapshot.name]
        cmd += ['--expanded','--unknown-byte-limit',str(args.unknown_byte_limit)]
        if args.full_inode_tables: cmd += ['--full-inode-tables']
        if args.firmware: cmd += ['--firmware',args.firmware]
        subprocess.run(cmd,check=True)
        table=read_sony_table(args.source,args.base,snapshot)
        with table_path.open('xb') as f: f.write(table)
    else:
        snapshot=args.snapshot; out=args.output; table=args.inode3.read_bytes()
    result=summarize(snapshot,table,args.label)
    if args.previous: result['previous_diff']=compare(load_summary(args.previous),result)
    if args.baseline: result['baseline_diff']=compare(load_summary(args.baseline),result)
    save(out,result)
    print(f'{out}: {out.stat().st_size:,} bytes; CGs={len(result["groups"])}; region mask matches={result["sony"]["mask_match_totals"]}')
    if args.previous: print(f'Changed CGs: {len(result["previous_diff"]["changed_groups"])}; word changes: {result["previous_diff"]["sony_word_change_counts"]}')


if __name__=='__main__':
    try: main()
    except (OSError,ValueError,KeyError,struct.error,subprocess.CalledProcessError) as exc:
        sys.exit(f'error: {exc}')
