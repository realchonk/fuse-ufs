#!/usr/bin/env python3
import base64
import gzip
import json
from pathlib import Path
import shutil
import tempfile
import unittest
import zlib

import ps5_dedup as d


def payload(raw):
    return {'sha256':d.digest(raw),'length':len(raw),
            'raw_zlib_b64':base64.b64encode(zlib.compress(raw,6)).decode()}


class Tests(unittest.TestCase):
    def test_roundtrip(self):
        for extension in ('.tar.gz','.tar.zst'):
            if extension=='.tar.zst' and not shutil.which('zstd'):
                continue
            with self.subTest(extension=extension), tempfile.TemporaryDirectory() as t:
                root=Path(t)
                states=['S0','SB0','SB1','SE-baseline','SG32','SH1']
                a=b'a'*4096
                b=b'b'*4096
                c=b'c'*23
                summaries={s:{'schema':1,'label':s,'records':{'x':payload(a+b+c if s=='SB0' else a+a+c)}} for s in states}
                evidence={s:{'label':s,'indirect':{'x':payload(a+b)}} for s in states}
                manifest={'schema':1,'states':states}
                # Callbacks mimic reading fresh JSON from disk.
                clone=lambda x:json.loads(json.dumps(x))
                file=root/('bundle'+extension)
                stats=d.pack(file,states,manifest,lambda s:clone(summaries[s]),lambda s:clone(evidence[s]))
                self.assertEqual(stats['unique_chunks'],3)
                self.assertEqual(stats['unique_payload_bytes'],8215)
                self.assertGreater(stats['logical_payload_bytes'],stats['unique_payload_bytes'])
                out=root/'out'
                d.unpack(file,out)
                for s in states:
                    with gzip.open(out/(s+d.SUFFIX),'rt') as f:
                        self.assertEqual(json.load(f),summaries[s])
                with gzip.open(out/'sony-allocation-evidence.json.gz','rt') as f:
                    self.assertEqual(json.load(f)['states'],[evidence[s] for s in states])
                self.assertEqual(d.read_json(out/'experiments.json'),manifest)
                with self.assertRaises(ValueError):
                    d.unpack(file,out)

    def test_corruption(self):
        with tempfile.TemporaryFile() as f:
            store=d.Store(f)
            ref=store.add(b'a'*4096)
            f.seek(4); f.write(b'b'); f.flush()
            with self.assertRaisesRegex(ValueError,'hash mismatch'):
                d.Reader(f).read(ref)

    def test_bad_source_hash(self):
        with tempfile.TemporaryFile() as f:
            entry=payload(b'a')
            entry['sha256']='0'*64
            with self.assertRaisesRegex(ValueError,'source payload hash mismatch'):
                d.transform(entry,store=d.Store(f))


if __name__=='__main__':
    unittest.main()
