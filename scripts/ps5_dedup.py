#!/usr/bin/env python3
"""Lossless payload deduplication for existing PS5 experiment summaries.

Schema 1 stores ordinary JSON with raw_zlib_b64 values replaced by references
to a single chunk store. Rehydrate to the existing analysis format. No source
device access. Python 3.9+, external zstd only for .tar.zst archives.
"""
import argparse
import base64
from contextlib import contextmanager
import gzip
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import tarfile
import tempfile
import zlib

CHUNK = 4096
SCHEMA = 1
LABEL = re.compile(r'S(?:[A-H]?\d+|[A-D]1\.[0-4]|E-baseline)\Z')
SUFFIX = '.summary.json.gz'
U32 = struct.Struct('<I')


def require(ok, message):
    if not ok:
        raise ValueError(message)


def digest(data):
    return hashlib.sha256(data).hexdigest()


def dump(path, obj):
    with path.open('x', encoding='utf-8') as f:
        json.dump(obj, f, sort_keys=True, separators=(',', ':'))


def read_json(path):
    with path.open(encoding='utf-8') as f:
        return json.load(f)


def write_gzip(path, obj):
    with path.open('xb') as raw, gzip.GzipFile(fileobj=raw, mode='wb', mtime=0) as gz:
        gz.write(json.dumps(obj, sort_keys=True, separators=(',', ':')).encode())


class Store:
    def __init__(self, f):
        self.f = f
        self.index = {}
        self.logical = 0
        self.unique = 0
        self.references = 0

    def add(self, raw):
        refs = []
        self.logical += len(raw)
        for i in range(0, len(raw), CHUNK):
            chunk = raw[i:i+CHUNK]
            key = hashlib.sha256(chunk).digest()
            offset = self.index.get(key)
            if offset is None:
                offset = self.f.tell()
                self.index[key] = offset
                self.f.write(U32.pack(len(chunk)))
                self.f.write(chunk)
                self.unique += len(chunk)
            refs.append(offset)
        self.references += len(refs)
        return {'length':len(raw),'sha256':digest(raw),'offsets':refs}


class Reader:
    def __init__(self, f):
        self.f = f
        self.size = os.fstat(f.fileno()).st_size

    def read(self, ref):
        n = ref['length']
        offsets = ref['offsets']
        require(type(n) is int and n >= 0 and isinstance(offsets,list)
                and len(offsets)==(n+CHUNK-1)//CHUNK, 'invalid chunk reference')
        raw = bytearray()
        for i, off in enumerate(offsets):
            expected = min(CHUNK,n-i*CHUNK)
            require(type(off) is int and 0 <= off <= self.size-4-expected,
                    'chunk offset outside store')
            self.f.seek(off)
            header = self.f.read(4)
            require(len(header)==4 and U32.unpack(header)[0]==expected,
                    'invalid chunk length')
            data = self.f.read(expected)
            require(len(data)==expected,'truncated chunk')
            raw.extend(data)
        require(digest(raw)==ref['sha256'],'reconstructed payload hash mismatch')
        return raw


def transform(obj, store=None, reader=None):
    """Replace only payload values, preserving all other fields and keys."""
    if isinstance(obj,list):
        for x in obj:
            transform(x,store,reader)
    elif isinstance(obj,dict):
        for key, value in obj.items():
            if key != 'raw_zlib_b64':
                transform(value,store,reader)
                continue
            expected = obj.get('raw_sha256',obj.get('sha256'))
            if store is not None:
                raw = zlib.decompress(base64.b64decode(value,validate=True))
                require(expected is not None and digest(raw)==expected,'source payload hash mismatch')
                if 'length' in obj:
                    require(len(raw)==obj['length'],'source payload length mismatch')
                obj[key] = store.add(raw)
            else:
                raw = reader.read(value)
                require(expected is not None and digest(raw)==expected,'source payload hash mismatch')
                if 'length' in obj:
                    require(len(raw)==obj['length'],'reconstructed length mismatch')
                obj[key] = base64.b64encode(zlib.compress(raw,6)).decode('ascii')
    return obj


@contextmanager
def archive(path, writing):
    """Stream zstd via CLI, or use stdlib gzip; no nested compression."""
    name = str(path)
    if name.endswith('.tar.gz'):
        with tarfile.open(path,'w:gz' if writing else 'r:gz',
                          **({'compresslevel':6} if writing else {})) as tar:
            yield tar
        return
    require(name.endswith('.tar.zst'),'dedup archive must end in .tar.zst or .tar.gz')
    require(shutil.which('zstd'),'zstd is not installed; use .tar.gz or install zstd')
    if writing:
        with path.open('xb') as output:
            proc = subprocess.Popen(['zstd','-q','-T0','-10','-c'],stdin=subprocess.PIPE,stdout=output)
            try:
                with tarfile.open(fileobj=proc.stdin,mode='w|') as tar:
                    yield tar
                proc.stdin.close()
                require(proc.wait()==0,'zstd compression failed')
            finally:
                if proc.poll() is None:
                    proc.kill()
                proc.stdin.close()
                proc.wait()
    else:
        proc = subprocess.Popen(['zstd','-q','-d','-c','--',str(path)],stdout=subprocess.PIPE)
        try:
            with tarfile.open(fileobj=proc.stdout,mode='r|') as tar:
                yield tar
            # Tar EOF can precede the compression stream footer.
            while proc.stdout.read(1024*1024):
                pass
            require(proc.wait()==0,'zstd decompression failed')
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.stdout.close()
            proc.wait()


def pack(destination, states, manifest, load_summary, export_state):
    """Callbacks load a summary / export pointer evidence for one label."""
    require(states and len(states)==len(set(states)) and all(LABEL.fullmatch(s) for s in states),
            'invalid or duplicate labels')
    require(not destination.exists(),'archive already exists')
    destination.parent.mkdir(parents=True,exist_ok=True)
    require(destination.name.endswith(('.tar.zst','.tar.gz')),'use .tar.zst or .tar.gz')
    with tempfile.TemporaryDirectory(prefix='.ps5-dedup-',dir=destination.parent) as tmp:
        root = Path(tmp)
        (root/'summaries').mkdir()
        (root/'evidence').mkdir()
        with (root/'chunks.bin').open('xb') as f:
            store = Store(f)
            for label in states:
                summary = load_summary(label)
                require(summary['label']==label,'summary label mismatch')
                dump(root/'summaries'/f'{label}.json',transform(summary,store=store))
                del summary
                evidence = export_state(label)
                require(evidence['label']==label,'evidence label mismatch')
                dump(root/'evidence'/f'{label}.json',transform(evidence,store=store))
                del evidence
                print(f'{label}: {store.logical:,} logical payload bytes; {store.unique:,} unique bytes so far',flush=True)
            stats = dict(logical_payload_bytes=store.logical,unique_payload_bytes=store.unique,
                         unique_chunks=len(store.index),chunk_references=store.references)
        dump(root/'dedup.json',dict(schema=SCHEMA,kind='ps5-deduplicated-evidence',
                                    chunk_size=CHUNK,states=states,**stats))
        dump(root/'experiments.json',manifest)
        result = root/destination.name
        with archive(result,True) as tar:
            for name in ('dedup.json','experiments.json','chunks.bin'):
                tar.add(root/name,arcname=name)
            for label in states:
                for prefix in ('summaries','evidence'):
                    name=f'{prefix}/{label}.json'
                    tar.add(root/name,arcname=name)
        os.link(result,destination)
    print(f'{destination}: {destination.stat().st_size:,} archive bytes; '
          f'{stats["logical_payload_bytes"]:,} logical -> {stats["unique_payload_bytes"]:,} unique payload bytes',flush=True)
    return stats


def unpack(source, destination):
    """Verify referenced payloads and restore legacy analysis files."""
    require(not destination.exists(),'unpack output already exists')
    destination.parent.mkdir(parents=True,exist_ok=True)
    with tempfile.TemporaryDirectory(prefix='.ps5-unpack-',dir=destination.parent) as tmp:
        root = Path(tmp)
        files = set()
        with archive(source,False) as tar:
            for item in tar:
                name = item.name
                valid = name in ('dedup.json','experiments.json','chunks.bin')
                if not valid:
                    match = re.fullmatch(r'(summaries|evidence)/([^/]+)\.json',name)
                    valid = bool(match and LABEL.fullmatch(match[2]))
                require(valid and item.isfile() and name not in files,'unexpected archive member: '+name)
                files.add(name)
                path = root/name
                path.parent.mkdir(parents=True,exist_ok=True)
                with tar.extractfile(item) as src, path.open('xb') as out:
                    shutil.copyfileobj(src,out,1024*1024)
                require(path.stat().st_size==item.size,'truncated archive member')
        meta = read_json(root/'dedup.json')
        states = meta['states']
        require(meta['schema']==SCHEMA and meta['kind']=='ps5-deduplicated-evidence'
                and meta['chunk_size']==CHUNK,'unsupported dedup schema')
        require(states and len(states)==len(set(states)) and all(LABEL.fullmatch(s) for s in states),'invalid states')
        expected = {'dedup.json','experiments.json','chunks.bin'} | {
            f'{prefix}/{label}.json' for prefix in ('summaries','evidence') for label in states}
        require(files==expected,'archive inventory mismatch')
        manifest = read_json(root/'experiments.json')
        require(manifest['states']==states,'experiment manifest mismatch')
        destination.mkdir(exist_ok=False)
        try:
            with (root/'chunks.bin').open('rb') as f:
                reader = Reader(f)
                with gzip.open(destination/'sony-allocation-evidence.json.gz','wt',compresslevel=6) as out:
                    out.write('{"schema":1,"kind":"ps5-indirect-pointer-evidence","states":[')
                    for i,label in enumerate(states):
                        summary = read_json(root/'summaries'/f'{label}.json')
                        require(summary['label']==label,'summary label mismatch')
                        write_gzip(destination/(label+SUFFIX),transform(summary,reader=reader))
                        del summary
                        evidence = read_json(root/'evidence'/f'{label}.json')
                        require(evidence['label']==label,'evidence label mismatch')
                        if i:
                            out.write(',')
                        json.dump(transform(evidence,reader=reader),out,sort_keys=True,separators=(',',':'))
                        del evidence
                    out.write(']}')
            dump(destination/'experiments.json',manifest)
        except BaseException:
            shutil.rmtree(destination)
            raise
    print(f'{destination}: verified and restored {len(states)} summaries and pointer evidence',flush=True)


def main():
    p=argparse.ArgumentParser(description=__doc__)
    p.add_argument('action',choices=('unpack',))
    p.add_argument('archive',type=Path)
    p.add_argument('-o','--output',type=Path,required=True)
    a=p.parse_args()
    try:
        unpack(a.archive,a.output)
    except (OSError,ValueError,KeyError,TypeError,tarfile.TarError,zlib.error) as e:
        p.exit(1,f'error: {e}\n')


if __name__=='__main__':
    main()
