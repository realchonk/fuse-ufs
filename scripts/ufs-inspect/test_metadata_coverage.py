#!/usr/bin/env python3
"""Coverage v4 tests with synthetic metadata extents, no devices."""
import struct
from types import SimpleNamespace
import unittest
from metadata_coverage import Coverage


class Source:
    def __init__(self):
        self.size = self.limit = 4*1024*1024
        self.reads = []
        self.blocks = {}
    def read(self, off, n):
        self.reads.append((off,n))
        return self.blocks.get(off,b'x'*n)[:n]


class Writer:
    def __init__(self):
        self.rows = {}
    def record(self,key,kind,offset,raw,fields=None):
        self.rows[key] = (kind,offset,raw,fields)


class Tests(unittest.TestCase):
    def test_selected_metadata(self):
        src,w = Source(),Writer()
        b,f = 65536,8192
        g = dict(size=src.size//f,bsize=b,fsize=f,ncg=1,fpg=512,_endian='<')
        c = Coverage(src,w,g,SimpleNamespace(full_inode_tables=False,unknown_byte_limit=0))
        def inode(n,size,db,ib=(0,0,0)):
            c.inode(n,0o100000,dict(size=size,db=tuple(db)+(0,)*(12-len(db)),ib=ib))
        def ent(n,name):
            return dict(ino=n,name_hex=name.encode().hex())
        # Directory entries can be encountered before or after their inode.
        c.directory(20,[ent(21,'stamps')])
        c.directory(30,[ent(31,'stamps')])
        c.directory(2,[ent(20,'media_event_listener'),ent(30,'other'),ent(40,'app'),ent(50,'bgft')])
        for n in (20,30,40,50):
            c.inode(n,0o040000,{})
        c.directory(50,[ent(51,'d0.pdb'),ent(52,'other.dat'),ent(53,'small.pkg'),ent(53,'alias.dat'),ent(54,'large.bin')])
        inode(51,21,[56]); inode(52,8,[57]); inode(53,10,[58]); inode(54,2*1024*1024,[])
        c.directory(40,[ent(41,'app.pbm.backup'),ent(42,'app.crc'),ent(43,'app_01.pkg')])
        inode(21,12,[10]); inode(31,12,[11]); inode(41,3,[12])
        # A CRC file larger than the old 1 MiB cap; indirect final block,
        # sparse holes and a partial logical tail.
        size=17*b+7
        inode(42,size,[16],(24,0,0))
        table=bytearray(b)
        struct.pack_into('<q',table,5*8,32)
        src.blocks[24*f]=bytes(table)
        inode(43,2*b,[40,48])
        report=c.finish(0)
        rows={r['inode']:r for r in report['app_files']}
        self.assertEqual(set(rows),{21,31,41,42,51,52})
        self.assertEqual(rows[21]['path'],'/media_event_listener/stamps')
        self.assertEqual(rows[42]['captured_bytes'],b+7)
        self.assertEqual(rows[42]['hole_ranges'],[[b,16*b]])
        self.assertEqual(w.rows['app-metadata/42/17'][2],b'x'*7)
        self.assertIn((11*f,12),src.reads)
        self.assertEqual(rows[51]['path'],'/bgft/d0.pdb')
        self.assertEqual(rows[51]['selection'],'explicit')
        self.assertEqual(rows[52]['selection'],'small-file')
        self.assertEqual({r['inode'] for r in report['omitted_regular_files']},{43,53,54})
        self.assertNotIn((58*f,10),src.reads)
        self.assertNotIn((40*f,b),src.reads)
        self.assertEqual(report['version'],4)

    def test_invalid_metadata_pointer(self):
        src=Source()
        c=Coverage(src,Writer(),dict(size=512,bsize=65536,fsize=8192,ncg=1,fpg=512,_endian='<'),
                   SimpleNamespace(full_inode_tables=False,unknown_byte_limit=0))
        with self.assertRaisesRegex(ValueError,'outside filesystem'):
            list(c.metadata_blocks(12,[512],(0,0,0)))


if __name__=='__main__':
    unittest.main()
