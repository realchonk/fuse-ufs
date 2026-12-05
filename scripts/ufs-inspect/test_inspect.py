#!/usr/bin/env python3
import importlib.util
import pathlib
import json
import struct
import subprocess
import sys
import tempfile
import unittest

TOOL=pathlib.Path(__file__).with_name('ufs-inspect.py')
spec=importlib.util.spec_from_file_location('inspect_ufs',TOOL)
u=importlib.util.module_from_spec(spec); spec.loader.exec_module(u)

def fixture(path,endian='<', corrupt=False, extra=False):
    # 1 MiB, 32 KiB blocks, 4 KiB fragments, one group, 256 inodes.
    buf=bytearray(256*4096); sb=bytearray(8192); cg=bytearray(4096)
    def put(buf,off,fmt,*v): struct.pack_into(endian+fmt,buf,off,*v)
    fields={'sblkno':24,'cblkno':32,'iblkno':40,'dblkno':56,'ncg':1,'bsize':32768,'fsize':4096,'frag':8,'sbsize':4096,'nindir':4096,'inopb':128,'ipg':256,'fpg':256,'cssize':4096,'cgsize':4096,'size':256,'dsize':192,'csaddr':56,'maxsymlinklen':120,'magic':u.MAGIC,'clean':1,'sblockloc':65536,'flags':0,'metackhash':7}
    # reserve fragments 0..56 inclusive, root at 57, optional regular file at 58.
    free=bytearray(32)
    for n in range(58+int(extra),256): free[n//8]|=1<<(n%8)
    ib=bytearray(32); ib[0]=0b1111 if extra else 0b111
    vals=[1,24,252 if extra else 253,5 if extra else 6]
    fields.update(dict(zip(u.COUNTS,vals)))
    for name,off,fmt in u.SB_SPEC:
        if name in fields: put(sb,off,fmt,fields[name])
    put(sb,1304,'I',u.crc32c_raw(sb[:4096]))
    buf[65536:65536+8192]=sb; buf[24*4096:24*4096+8192]=sb
    for name,off,fmt in u.CG_SPEC:
        values={'magic':u.CG_MAGIC,'cgx':0,'ndblk':256,'iusedoff':168,'freeoff':200,'nextfreeoff':232,'niblk':256,'initediblk':256,**dict(zip(u.COUNTS,vals))}
        if name in values: put(cg,off,fmt,values[name])
    if corrupt: put(cg,28,'i',999)
    put(cg,52+(5 if extra else 6)*4,'I',1)
    cg[168:200]=ib; cg[200:232]=free
    put(cg,132,'I',u.crc32c_raw(cg)); buf[32*4096:33*4096]=cg
    put(buf,56*4096,'4i',*vals)
    for ino,mode,links,size,ptr in [(2,0o40755,2,512,57)]+([(3,0o100644,1,3,58)] if extra else []):
        raw=bytearray(256); put(raw,0,'HH',mode,links); put(raw,16,'QQ',size,8); put(raw,112,'q',ptr); put(raw,244,'I',u.crc32c_raw(raw)); off=40*4096+ino*256; buf[off:off+256]=raw
    off=57*4096
    put(buf,off,'IHBB',2,12,4,1); buf[off+8:off+9]=b'.'
    put(buf,off+12,'IHBB',2,12 if extra else 500,4,2); buf[off+20:off+22]=b'..'
    if extra:
        put(buf,off+24,'IHBB',3,488,8,1); buf[off+32:off+33]=b'f'; buf[58*4096:58*4096+3]=b'abc'
    path.write_bytes(buf)

class Tests(unittest.TestCase):
    def command(self,*args,status=0):
        p=subprocess.run([sys.executable,str(TOOL),*map(str,args)],capture_output=True,text=True)
        self.assertEqual(p.returncode,status,p.stdout+'\n'+p.stderr); return p
    def test_end_to_end(self):
        for e in ('<','>'):
            with self.subTest(endian=e), tempfile.TemporaryDirectory() as t:
                d=pathlib.Path(t); a=d/'a.img'; b=d/'b.img'; fixture(a,e); fixture(b,e,extra=True); h=u.sha(a.read_bytes())
                self.command('snapshot',a,'-o',d/'S0'); self.command('snapshot',b,'-o',d/'S1')
                self.command('verify',d/'S0'); self.command('verify',d/'S1'); self.assertEqual(u.sha(a.read_bytes()),h)
                self.command('diff',d/'S0',d/'S1','-o',d/'diff.jsonl'); self.assertIn('inode/3',(d/'diff.jsonl').read_text())
    def test_corrupt_accounting(self):
        with tempfile.TemporaryDirectory() as t:
            d=pathlib.Path(t); fixture(d/'a',corrupt=True); self.command('snapshot',d/'a','-o',d/'S0'); p=self.command('verify',d/'S0',status=1); self.assertIn('nbfree',p.stdout)
    def test_crc(self): self.assertEqual(u.crc32c_raw(b'123456789'),0x1cf96d7c)
    def test_bad_magic(self):
        with tempfile.TemporaryDirectory() as t:
            d=pathlib.Path(t); (d/'a').write_bytes(bytes(1024*1024)); self.command('snapshot',d/'a','-o',d/'S0',status=2); self.assertFalse((d/'S0').exists())
    def test_corrupt_bundle(self):
        with tempfile.TemporaryDirectory() as t:
            d=pathlib.Path(t); fixture(d/'a'); self.command('snapshot',d/'a','-o',d/'S0'); p=d/'S0'/'raw.bin'; data=bytearray(p.read_bytes()); data[0]^=1; p.write_bytes(data); self.command('verify',d/'S0',status=2)

    def test_expanded_capture(self):
        for endian in ('<','>'):
            with self.subTest(endian=endian), tempfile.TemporaryDirectory() as t:
                d=pathlib.Path(t); image=d/'a'; fixture(image,endian,extra=True)
                original=image.read_bytes()+b'X'*4096
                image.write_bytes(original)
                self.command('snapshot',image,'-o',d/'S0','--expanded','--unknown-byte-limit','1024')
                m=json.loads((d/'S0'/'manifest.json').read_text())
                cov=m['coverage']
                self.assertEqual(cov['captured_inode_blocks'],2)
                self.assertEqual(cov['unknown']['tail']['bytes'],4096)
                self.assertEqual(cov['unknown']['tail']['captured_bytes'],1024)
                self.assertEqual(cov['unknown']['tail']['omitted_ranges'],[[1049600,3072]])
                self.assertEqual(cov['unknown']['unowned']['bytes'],0)
                rows={r['key']:r for r in map(json.loads,(d/'S0'/'records.jsonl').read_text().splitlines())}
                self.assertIn('inode-table/0/0',rows)
                self.assertIn('padding/cg/0/0',rows)
                self.command('verify',d/'S0')
                self.assertEqual(image.read_bytes(),original)

    def test_unknown_byte_limit_modes(self):
        with tempfile.TemporaryDirectory() as t:
            d=pathlib.Path(t); image=d/'a'; fixture(image)
            image.write_bytes(image.read_bytes()+b'X'*4096)
            for limit,captured,omitted in ((-1,4096,[]),(0,0,[[1048576,4096]])):
                with self.subTest(limit=limit):
                    out=d/f'S{limit}'
                    self.command('snapshot',image,'-o',out,'--expanded','--unknown-byte-limit',str(limit))
                    cov=json.loads((out/'manifest.json').read_text())['coverage']
                    self.assertEqual(cov['unknown_byte_limit'],limit)
                    self.assertEqual(cov['unknown']['tail']['bytes'],4096)
                    self.assertEqual(cov['unknown']['tail']['captured_bytes'],captured)
                    self.assertEqual(cov['unknown']['tail']['omitted_ranges'],omitted)
                    self.command('verify',out)
            self.command('snapshot',image,'-o',d/'invalid','--expanded','--unknown-byte-limit','-2',status=2)
            self.assertFalse((d/'invalid').exists())

if __name__=='__main__': unittest.main()
