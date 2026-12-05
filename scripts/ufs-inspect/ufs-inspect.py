#!/usr/bin/env python3
"""Read-only UFS2 metadata acquisition; independent of rufs. Python 3.9+."""
import argparse
import collections
import datetime
import hashlib
import metadata_coverage
import json
import os
import stat
import struct
import sys
from pathlib import Path

VERSION = 1
MAGIC = 0x19540119
CG_MAGIC = 0x090255
SB_OFF, SB_LEN, INO_LEN = 65536, 8192, 256
COUNTS = ('ndir', 'nbfree', 'nifree', 'nffree')
# On-disk offsets checked against rufs/src/data.rs (FreeBSD struct fs, 1376 bytes).
SB_HEAD = '''firstfield unused_1 sblkno cblkno iblkno dblkno old_cgoffset old_cgmask old_time old_size old_dsize ncg bsize fsize frag minfree old_rotdelay old_rps bmask fmask bshift fshift maxcontig maxbpg fragshift fsbtodb sbsize spare1a spare1b nindir inopb old_nspf optim old_npsect old_interleave old_trackskew id0 id1 old_csaddr cssize cgsize spare2 old_nsect old_spc old_ncyl old_cpg ipg fpg old_ndir old_nbfree old_nifree old_nffree'''.split()
SB_SPEC = [(n, i*4, 'I' if n in ('ncg','ipg','inopb','id0','id1') else 'i') for i,n in enumerate(SB_HEAD)] + [
    ('fmod',208,'B'),('clean',209,'B'),('ronly',210,'B'),('old_flags',211,'B'),
    ('fsmnt',212,'468s'),('volname',680,'32s'),('swuid',712,'Q'),('pad',720,'i'),
    ('cgrotor',724,'i'),('ocsp',728,'15Q'),('si',848,'Q'),('old_cpc',856,'i'),
    ('maxbsize',860,'i'),('unrefs',864,'q'),('providersize',872,'q'),('metaspace',880,'q'),
    ('sparecon64',888,'13q'),('sblockactualloc',992,'q'),('sblockloc',1000,'q'),
    *[(n,1008+i*8,'q') for i,n in enumerate(COUNTS+('numclusters',))],('cstotal_spare',1048,'3q'),
    ('time',1072,'q'),('size',1080,'q'),('dsize',1088,'q'),('csaddr',1096,'q'),
    ('pendingblocks',1104,'q'),('pendinginodes',1112,'I'),('snapinum',1116,'20I'),
    ('avgfilesize',1196,'I'),('avgfpdir',1200,'I'),('save_cgsize',1204,'i'),('mtime',1208,'q'),
    ('sujfree',1216,'i'),('sparecon32',1220,'21i'),('ckhash',1304,'I'),('metackhash',1308,'I'),
    ('flags',1312,'I'),('contigsumsize',1316,'i'),('maxsymlinklen',1320,'i'),('old_inodefmt',1324,'i'),
    ('maxfilesize',1328,'Q'),('qbmask',1336,'q'),('qfmask',1344,'q'),('state',1352,'i'),
    ('old_postblformat',1356,'i'),('old_nrpos',1360,'i'),('spare5',1364,'2i'),('magic',1372,'I')]
CG_SPEC = [('firstfield',0,'i'),('magic',4,'I'),('old_time',8,'i'),('cgx',12,'I'),('old_ncyl',16,'h'),('old_niblk',18,'h'),('ndblk',20,'I'),
    *[(n,24+i*4,'i') for i,n in enumerate(COUNTS)],('rotor',40,'I'),('frotor',44,'I'),('irotor',48,'I'),('frsum',52,'8I'),
    *[(n,84+i*4,'I') for i,n in enumerate('old_btotoff old_boff iusedoff freeoff nextfreeoff clustersumoff clusteroff nclusterblks niblk initediblk unrefs sparecon32 ckhash'.split())],('time',136,'q'),('sparecon64',144,'3q')]
IN_SPEC = [('mode',0,'H'),('nlink',2,'H'),('uid',4,'I'),('gid',8,'I'),('blksize',12,'I'),('size',16,'Q'),('blocks',24,'Q'),
    *[(n,32+i*8,'q') for i,n in enumerate(('atime','mtime','ctime','birthtime'))],
    *[(n,64+i*4,'I') for i,n in enumerate(('mtimensec','atimensec','ctimensec','birthnsec','gen','kernflags','flags','extsize'))],
    ('extb',96,'2q'),('db',112,'12q'),('ib',208,'3q'),('modrev',232,'Q'),('ignored',240,'I'),('ckhash',244,'I'),('spare',248,'2I')]

def decode(raw, spec, endian):
    out = {}
    for name, off, fmt in spec:
        v = struct.unpack_from(endian+fmt,raw,off)
        out[name] = list(v) if len(v)>1 else v[0].hex() if isinstance(v[0],bytes) else v[0]
    return out

def sha(raw): return hashlib.sha256(raw).hexdigest()
def ceil(n,d): return (n+d-1)//d

def dump(obj): return json.dumps(obj,sort_keys=True,ensure_ascii=True,separators=(',',':'))
def save_json(path,obj): path.write_text(json.dumps(obj,indent=2,sort_keys=True)+'\n')
def load_json(path): return json.loads(path.read_text())
def bitcount(n): return n.bit_count() if hasattr(n,'bit_count') else bin(n).count('1')

def bitmap(raw,offset,n):
    length=ceil(n,8)
    if offset<0 or length<0 or offset+length>len(raw): raise ValueError('bitmap outside record')
    return raw[offset:offset+length]

def allocated_bits(buf,n):
    for i,b in enumerate(buf):
        while b:
            low=b & -b; k=i*8+low.bit_length()-1; b ^= low
            if k<n: yield k

def crc_table():
    table=[]
    for x in range(256):
        for _ in range(8): x=(x>>1) ^ (0x82f63b78 if x&1 else 0)
        table.append(x)
    return table
CRC=crc_table()

def crc32c_raw(raw):
    # FreeBSD calculate_crc32c(~0, bytes): no final XOR.
    c=0xffffffff
    for b in raw: c=(c>>8)^CRC[(c^b)&255]
    return c

def ckhash(raw,offset,endian):
    stored=struct.unpack_from(endian+'I',raw,offset)[0]
    computed=crc32c_raw(raw[:offset]+b'\0'*4+raw[offset+4:])
    return {'stored':stored,'computed_freebsd':computed,'match':stored==computed}

class Reader:
    def __init__(self,path,base):
        self.fd=os.open(path,os.O_RDONLY); self.base=base
        s=os.fstat(self.fd)
        if not (stat.S_ISREG(s.st_mode) or stat.S_ISBLK(s.st_mode)):
            os.close(self.fd); raise ValueError('input must be an image or block device')
        self.size=os.lseek(self.fd,0,os.SEEK_END)-base
        if self.size<=0: raise ValueError('empty device or invalid base')
        self.limit=self.size
    def read(self,off,n):
        if off<0 or n<0 or off+n>self.limit: raise ValueError(f'read outside volume: {off:#x}+{n:#x}')
        data=bytearray()
        while len(data)<n:
            b=os.pread(self.fd,n-len(data),self.base+off+len(data))
            if not b: raise OSError(f'short read at {off:#x}')
            data.extend(b)
        return bytes(data)
    def close(self): os.close(self.fd)

class Writer:
    def __init__(self,path):
        path.mkdir(parents=True,exist_ok=False); self.path=path
        self.raw=(path/'raw.bin').open('wb'); self.index=(path/'records.jsonl').open('w'); self.n=0
    def record(self,key,kind,off,raw,fields=None):
        row={'key':key,'kind':kind,'volume_offset':off,'length':len(raw),'raw_offset':self.raw.tell(),'sha256':sha(raw)}
        if fields is not None: row['fields']=fields
        self.raw.write(raw); self.index.write(dump(row)+'\n'); self.n+=1
    def close(self): self.raw.close(); self.index.close()

def geometry(s,available):
    b,f,r=s['bsize'],s['fsize'],s['frag']
    if not (4096<=b<=65536 and b&(b-1)==0 and f>=512 and f&(f-1)==0 and r in (1,2,4,8) and b==f*r): raise ValueError('invalid geometry')
    if not (s['ncg']>0 and s['ipg']>0 and s['fpg']>0 and (s['ncg']-1)*s['fpg']<s['size']<=s['ncg']*s['fpg'] and s['size']*f<=available): raise ValueError('invalid filesystem size/groups')
    if not (s['nindir']==b//8 and s['inopb']==b//256 and 1376<=s['sbsize']<=8192 and 168<=s['cgsize']<=b and s['ipg']%s['inopb']==0 and s['fpg']%r==0): raise ValueError('invalid metadata geometry')
    if not (0<=s['sblkno']<s['cblkno']<s['iblkno']<s['dblkno']<=s['fpg'] and s['iblkno']*f+s['ipg']*256<=s['dblkno']*f and s['cssize']>=16*s['ncg'] and s['csaddr']>=0 and s['csaddr']*f+s['cssize']<=s['size']*f): raise ValueError('invalid metadata offsets')
    if s['contigsumsize']<0 or s['contigsumsize']>b//4: raise ValueError('unsupported cluster summary size')
    return s

def reconstruct(raw,c,s):
    n=c['ndblk']; frag=s['frag']; ipg=s['ipg']
    if not 0<n<=s['fpg']: raise ValueError('invalid cg_ndblk')
    ib=bitmap(raw,c['iusedoff'],ipg); fb=bitmap(raw,c['freeoff'],n)
    if c['iusedoff']<168 or c['freeoff']<c['iusedoff']+len(ib): raise ValueError('overlapping cylinder group bitmaps')
    ni=int.from_bytes(ib,'little') & ((1<<ipg)-1)
    # Histogram of free fragment bit patterns, O(bytes), not O(fragments).
    full=n//frag; tail=n%frag; mask=(1<<frag)-1
    if frag==8: hist=collections.Counter(fb[:full])
    else:
        hist=collections.Counter((x>>j)&mask for x in fb[:full*frag//8] for j in range(0,8,frag))
        for k in range((full*frag//8)*8//frag,full): hist[(fb[k*frag//8]>>(k*frag%8))&mask]+=1
    nb=hist[mask]; nf=0; runs=[0]*8
    def add_pattern(p,count):
        nonlocal nf
        nf+=bitcount(p)*count
        for run in bin(p)[2:].split('0'):
            if run: runs[len(run)]+=count
    for p,count in hist.items():
        if p!=mask: add_pattern(p,count)
    if tail: add_pattern((fb[full*frag//8]>>(full*frag%8))&((1<<tail)-1),1)
    result={'nbfree':nb,'nffree':nf,'nifree':ipg-bitcount(ni),'frsum':runs}
    if s['contigsumsize']>0:
        count=c['nclusterblks']; lim=s['contigsumsize']
        if count>full: raise ValueError('invalid cluster count')
        cb=bitmap(raw,c['clusteroff'],count)
        # Translate each cluster bit to the corresponding complete-free-block bit.
        # Use a lookup on each byte for 8-fragment blocks, common on PS5.
        if frag==8:
            expected=bytes(sum((fb[k+j]==255)<<j for j in range(min(8,count-k))) for k in range(0,count,8))
        else:
            expected=bytes(sum((((fb[(k+j)*frag//8]>>((k+j)*frag%8))&mask)==mask)<<j for j in range(min(8,count-k))) for k in range(0,count,8))
        last=(1<<(count%8))-1 if count%8 else 255
        match=all(a==b for a,b in zip(cb[:-1],expected[:-1])) and (not cb or (cb[-1]&last)==expected[-1])
        # Bit order is immaterial for run lengths within the complete reversed stream.
        bits=bin((int.from_bytes(cb,'little') & ((1<<count)-1)))[2:] if count else ''
        cr=[0]*(lim+1)
        for run in bits.split('0'):
            if run: cr[min(len(run),lim)]+=1
        stored=list(struct.unpack_from(s['_endian']+str(lim+1)+'i',raw,c['clustersumoff']))
        result['cluster_bitmap_matches_free_blocks']=match
        result['cluster_histogram_matches']=stored[1:]==cr[1:]
        result['cluster_histogram_stored']=stored; result['cluster_histogram_computed']=cr
    return result,ib

def snapshot(args):
    src=Reader(args.source,args.base); out=Path(args.output); w=None
    try:
        primary=src.read(SB_OFF,SB_LEN); magic=primary[1372:1376]
        endian='<' if magic==struct.pack('<I',MAGIC) else '>' if magic==struct.pack('>I',MAGIC) else None
        if endian is None: raise ValueError('UFS2 magic not found at 65536+1372; pass decrypted volume and correct --base')
        s=geometry(decode(primary,SB_SPEC,endian),src.size); s['_endian']=endian
        f,b,r=s['fsize'],s['bsize'],s['frag']; src.limit=s['size']*f
        w=Writer(out); issues=[]; counts=collections.Counter(); feature=s['metackhash']
        coverage = metadata_coverage.Coverage(src, w, s, args) if args.expanded else None
        def issue(key,msg):
            counts['findings']+=1
            issues.append({'key':key,'message':msg}) if len(issues)<10000 else None
        def record_sb(key,off,raw):
            d=decode(raw,SB_SPEC,endian)
            if d['magic']!=MAGIC: issue(key,'invalid superblock magic')
            if d['metackhash']&1 and 1376<=d['sbsize']<=len(raw):
                d['checksum_candidate']=ckhash(raw[:d['sbsize']],1304,endian)
                if not d['checksum_candidate']['match']: issue(key,'FreeBSD superblock checksum candidate mismatch')
            w.record(key,'superblock',off,raw,d)
        record_sb('sb/primary',SB_OFF,primary)
        w.record('reserved/prefix','reserved',0,src.read(0,SB_OFF))
        summary=src.read(s['csaddr']*f,s['cssize']); w.record('summary','summary',s['csaddr']*f,summary)
        if coverage: coverage.initial()
        aggregate=[0]*4
        def inode_metadata(ino,off,raw):
            d=decode(raw,IN_SPEC,endian); key=f'inode/{ino}'; typ=d['mode']&0o170000
            if feature&4 and d['mode']:
                d['checksum_candidate']=ckhash(raw,244,endian)
                if not d['checksum_candidate']['match']: issue(key,'FreeBSD inode checksum candidate mismatch')
            # Inline symlinks and device inodes do not contain data block pointers.
            if typ==0o120000 and d['size']<s['maxsymlinklen'] and d['blocks']==0:
                d['inline_symlink_hex']=raw[112:112+min(d['size'],120)].hex()
            w.record(key,'inode',off,raw,d); counts['inodes']+=1
            if not d['mode'] or ino<2: return typ
            if coverage: coverage.inode(ino,typ,d)
            if typ not in (0o100000,0o040000,0o120000): return typ
            seen=set(); data_count=0; storage=0; logical_blocks=ceil(d['size'],b)
            def valid_ptr(ptr,nbytes):
                if ptr<=0 or ptr*f+nbytes>src.limit: raise ValueError(f'out-of-range pointer {ptr}')
            def data(ptr,lbn):
                nonlocal data_count,storage
                if not ptr: return
                if lbn>=logical_blocks: issue(key,f'nonzero data pointer beyond EOF at lbn {lbn}'); return
                logical=min(b,d['size']-lbn*b)
                # Traditional UFS2 fragments occur in direct blocks only.
                allocated=ceil(logical,f)*f if lbn<12 else b
                valid_ptr(ptr,allocated); storage+=allocated; data_count+=1
                if coverage: coverage.data(ino, typ, d['size'], ptr, lbn, logical, allocated)
                if typ==0o040000:
                    content=src.read(ptr*f,allocated); entries=[]; pos=0
                    while pos<logical:
                        if pos+8>logical: issue(key,'truncated directory header'); break
                        num,reclen,dt,namelen=struct.unpack_from(endian+'IHBB',content,pos)
                        if reclen<8 or reclen%4 or pos+reclen>logical or pos//512!=(pos+reclen-1)//512 or (num and namelen>reclen-8):
                            issue(key,f'invalid directory record at {lbn*b+pos}'); break
                        entries.append({'offset':lbn*b+pos,'ino':num,'reclen':reclen,'type':dt,'name_hex':content[pos+8:pos+8+namelen].hex() if num else ''}); pos+=reclen
                    if coverage: coverage.directory(ino,entries)
                    w.record(f'dir/{ino}/{lbn}','directory',ptr*f,content,{'entries':entries})
            def indirect(ptr,level,start):
                nonlocal storage
                if not ptr: return
                if ptr in seen: raise ValueError(f'repeated/cyclic indirect block {ptr}')
                valid_ptr(ptr,b); seen.add(ptr); storage+=b
                if coverage: coverage.claim(ptr,b)
                content=src.read(ptr*f,b)
                w.record(f'indirect/{ino}/{level}/{start}','indirect',ptr*f,content,{'level':level,'logical_start':start})
                stride=s['nindir']**(level-1)
                for i,(p,) in enumerate(struct.iter_unpack(endian+'q',content)):
                    if p:
                        lbn=start+i*stride
                        if level==1: data(p,lbn)
                        else: indirect(p,level-1,lbn)
            try:
                if typ!=0o120000 or 'inline_symlink_hex' not in d:
                    for i,p in enumerate(d['db']): data(p,i)
                    start=12
                    for level,p in enumerate(d['ib'],1):
                        indirect(p,level,start); start+=s['nindir']**level
                if d['extsize']:
                    if d['extsize']>2*b: raise ValueError('extended attribute size exceeds 2 blocks')
                    for i,p in enumerate(d['extb']):
                        remaining=max(0,d['extsize']-i*b)
                        if not remaining: continue
                        if not p: raise ValueError('missing extended attribute block')
                        n=ceil(min(remaining,b),f)*f; valid_ptr(p,n); storage+=n
                        if coverage: coverage.claim(p,n)
                        w.record(f'xattr/{ino}/{i}','xattr',p*f,src.read(p*f,n))
                if storage//512!=d['blocks']: issue(key,f'di_blocks candidate mismatch: stored={d["blocks"]}, reconstructed={storage//512}')
                counts['data_pointers']+=data_count
            except (ValueError,struct.error) as e: issue(key,str(e))
            return typ
        for cg in range(s['ncg']):
            start=cg*s['fpg']*f; key=f'cg/{cg}'
            alt=start+s['sblkno']*f
            record_sb(f'sb/{cg}',alt,src.read(alt,SB_LEN))
            off=start+s['cblkno']*f; raw=src.read(off,s['cgsize']); c=decode(raw,CG_SPEC,endian)
            if c['magic']!=CG_MAGIC or c['cgx']!=cg:
                issue(key,'invalid cylinder group magic/index'); w.record(key,'cg',off,raw,c); continue
            if c['ndblk']!=min(s['fpg'],s['size']-cg*s['fpg']): issue(key,'unexpected cylinder group fragment count')
            if feature&2:
                c['checksum_candidate']=ckhash(raw,132,endian)
                if not c['checksum_candidate']['match']: issue(key,'FreeBSD cylinder group checksum candidate mismatch')
            try:
                calc,ib=reconstruct(raw,c,s); c['reconstructed']=calc
                for field in ('nbfree','nffree','nifree'):
                    if c[field]!=calc[field]: issue(key,f'{field}: stored={c[field]}, bitmap={calc[field]}')
                if c['frsum'][1:r]!=calc['frsum'][1:r]: issue(key,'fragment histogram mismatch')
                for k in ('cluster_bitmap_matches_free_blocks','cluster_histogram_matches'):
                    if k in calc and not calc[k]: issue(key,k+' is false')
            except (ValueError,struct.error) as e:
                issue(key,str(e)); w.record(key,'cg',off,raw,c); continue
            values=list(struct.unpack_from(endian+'4i',summary,cg*16)); c['summary']=dict(zip(COUNTS,values))
            for j,n in enumerate(COUNTS):
                aggregate[j]+=c[n]
                if c[n]!=values[j]: issue(key,f'{n}: cg={c[n]}, summary={values[j]}')
            ndir=0
            # Read only inode blocks containing allocated inodes; avoid multi-TB payload reads.
            selected=collections.defaultdict(list)
            for idx in allocated_bits(ib,s['ipg']): selected[idx//s['inopb']].append(idx)
            if coverage: coverage.group(cg,c,raw,selected)
            for blk,indices in selected.items():
                io=start+s['iblkno']*f+blk*b; ir=src.read(io,b)
                for idx in indices:
                    p=(idx%s['inopb'])*256; ino=cg*s['ipg']+idx
                    if inode_metadata(ino,io+p,ir[p:p+256])==0o040000: ndir+=1
            c['reconstructed']['ndir']=ndir
            if c['ndir']!=ndir: issue(key,f'ndir: stored={c["ndir"]}, allocated inode modes={ndir}')
            w.record(key,'cg',off,raw,c); counts['groups_scanned']+=1
            if cg%32==0 or cg+1==s['ncg']: print(f'CG {cg+1}/{s["ncg"]}: {counts["inodes"]} allocated inodes, {counts["findings"]} findings',file=sys.stderr)
        for i,n in enumerate(COUNTS):
            if aggregate[i]!=s[n]: issue('sb/primary',f'{n}: superblock={s[n]}, aggregate CG={aggregate[i]}')
        if feature&~7: issue('sb/primary',f'checksum feature bits not evaluated: {feature&~7:#x}')
        if coverage:
            coverage_report = coverage.finish(counts['findings'])
        if src.read(SB_OFF,SB_LEN)!=primary: issue('acquisition','primary superblock changed during capture; snapshot may be inconsistent')
        report={'counts':dict(counts),'aggregate_cg':dict(zip(COUNTS,aggregate)),'findings':issues,'findings_truncated':counts['findings']>len(issues)}
        if coverage: report['coverage']=coverage_report
        save_json(out/'verification.json',report)
        w.close(); n=w.n; w=None
        save_json(out/'manifest.json',{'schema':VERSION,'complete':True,'source':str(args.source),'base':args.base,'utc':datetime.datetime.now(datetime.timezone.utc).isoformat(),'label':args.label,'firmware':args.firmware,'geometry':s,'record_count':n,'verification':dict(counts), **({'coverage':coverage_report} if coverage else {})})
        print(f'{out}: {n} records, {counts["findings"]} findings (not necessarily corruption)')
    finally:
        if w: w.close()
        src.close()

def records(path):
    manifest=load_json(path/'manifest.json')
    if manifest.get('schema')!=VERSION or not manifest.get('complete'): raise ValueError('unsupported or incomplete snapshot')
    result={}
    with (path/'records.jsonl').open() as fd:
        for line in fd:
            row=json.loads(line); key=row['key']
            if key in result: raise ValueError('duplicate record '+key)
            result[key]=row
    if len(result)!=manifest['record_count']: raise ValueError('record count mismatch')
    return manifest,result

def read_record(fd,row):
    fd.seek(row['raw_offset']); raw=fd.read(row['length'])
    if len(raw)!=row['length'] or sha(raw)!=row['sha256']: raise ValueError('corrupt snapshot record '+row['key'])
    return raw

def verify(args):
    path=Path(args.snapshot); manifest,rows=records(path); checked=0
    offline=[]; totals=[0]*4; dirs=collections.Counter(); groups={}
    def finding(key,msg): offline.append({'key':key,'message':msg})
    with (path/'raw.bin').open('rb') as fd:
        primary=read_record(fd,rows['sb/primary']); endian=manifest['geometry']['_endian']
        s=decode(primary,SB_SPEC,endian); s['_endian']=endian
        if s!=manifest['geometry']: raise ValueError('manifest geometry differs from raw superblock')
        summary=read_record(fd,rows['summary'])
        for row in rows.values():
            raw=read_record(fd,row); checked+=1; key=row['key']
            if row['kind']=='inode':
                d=decode(raw,IN_SPEC,endian)
                if d['mode']&0o170000==0o040000: dirs[int(key.split('/')[1])//s['ipg']]+=1
            elif row['kind']=='cg':
                c=decode(raw,CG_SPEC,endian); idx=int(key.split('/')[1]); groups[idx]=c
                try:
                    if c['magic']!=CG_MAGIC or c['cgx']!=idx: raise ValueError('invalid cylinder group magic/index')
                    calc,_=reconstruct(raw,c,s)
                    for n in ('nbfree','nffree','nifree'):
                        if c[n]!=calc[n]: finding(key,f'{n}: stored={c[n]}, bitmap={calc[n]}')
                    if c['frsum'][1:s['frag']]!=calc['frsum'][1:s['frag']]: finding(key,'fragment histogram mismatch')
                    for n in ('cluster_bitmap_matches_free_blocks','cluster_histogram_matches'):
                        if n in calc and not calc[n]: finding(key,n+' is false')
                    vals=struct.unpack_from(endian+'4i',summary,idx*16)
                    for j,n in enumerate(COUNTS):
                        totals[j]+=c[n]
                        if vals[j]!=c[n]: finding(key,f'{n}: cg={c[n]}, summary={vals[j]}')
                except (ValueError,struct.error) as e: finding(key,str(e))
        if len(groups)!=s['ncg']: finding('acquisition','missing cylinder group records')
        for idx,c in groups.items():
            if c['ndir']!=dirs[idx]: finding(f'cg/{idx}',f'ndir: stored={c["ndir"]}, allocated inode modes={dirs[idx]}')
        for j,n in enumerate(COUNTS):
            if totals[j]!=s[n]: finding('sb/primary',f'{n}: superblock={s[n]}, aggregate CG={totals[j]}')
    report=load_json(path/'verification.json')
    print(json.dumps({'snapshot':str(path),'raw_records_verified':checked,'offline_accounting_findings':offline,**report},indent=2))
    return 1 if offline or report['counts'].get('findings',0) else 0

def changes(a,b,limit):
    spans=[]; start=None; n=min(len(a),len(b))
    for i in range(n):
        if a[i]!=b[i] and start is None: start=i
        if a[i]==b[i] and start is not None:
            spans.append((start,i)); start=None
            if len(spans)>=limit: break
    else:
        if start is not None or len(a)!=len(b): spans.append((start if start is not None else n,max(len(a),len(b))))
    return [{'offset':x,'length':y-x,'before_hex':a[x:min(y,x+32)].hex(),'after_hex':b[x:min(y,x+32)].hex()} for x,y in spans[:limit]]

def diff(args):
    p,q=Path(args.before),Path(args.after); ma,a=records(p); mb,b=records(q)
    counts=collections.Counter(); fdout=open(args.output,'x') if args.output else None
    def emit(obj):
        if fdout: fdout.write(dump(obj)+'\n')
        elif args.json: print(dump(obj))
        elif counts['changed']+counts['added']+counts['removed']<=args.limit: print(dump(obj))
    try:
        with (p/'raw.bin').open('rb') as fa,(q/'raw.bin').open('rb') as fb:
            for k in sorted(a.keys()|b.keys()):
                x,y=a.get(k),b.get(k)
                if x is None or y is None:
                    status='added' if x is None else 'removed'; counts[status]+=1
                    emit({'key':k,'status':status,'record':y or x}); continue
                if x['sha256']==y['sha256'] and x['volume_offset']==y['volume_offset']: counts['unchanged']+=1; continue
                counts['changed']+=1; u,v=x.get('fields',{}),y.get('fields',{})
                fields={n:[u.get(n),v.get(n)] for n in sorted(u.keys()|v.keys()) if u.get(n)!=v.get(n)}
                aa,bb=read_record(fa,x),read_record(fb,y)
                emit({'key':k,'status':'changed','before_offset':x['volume_offset'],'after_offset':y['volume_offset'],'fields':fields,'byte_ranges':changes(aa,bb,args.ranges),'byte_ranges_limit':args.ranges})
        summary={'before':str(p),'after':str(q),'counts':dict(counts),'geometry_changed':{k:[ma['geometry'].get(k),mb['geometry'].get(k)] for k in ('bsize','fsize','frag','size','ncg','ipg','fpg','flags','metackhash') if ma['geometry'].get(k)!=mb['geometry'].get(k)}}
        print(json.dumps(summary,indent=2),file=sys.stderr if args.json else sys.stdout)
    finally:
        if fdout: fdout.close()

def main():
    p=argparse.ArgumentParser(description=__doc__); sp=p.add_subparsers(dest='cmd',required=True)
    s=sp.add_parser('snapshot',help='capture metadata from offline decrypted UFS2'); s.add_argument('source'); s.add_argument('--output','-o',required=True); s.add_argument('--base',type=lambda n:int(n,0),default=0); s.add_argument('--label'); s.add_argument('--firmware'); s.add_argument('--expanded',action='store_true',help='capture reserved gaps, initialized inode tables, and candidate unexplained extents'); s.add_argument('--full-inode-tables',action='store_true',help='include all inode blocks, including uninitialized blocks'); s.add_argument('--unknown-byte-limit',type=int,default=16*1024*1024,help='raw bytes per unknown category (-1 unlimited, 0 inventory only; default 16 MiB)'); s.set_defaults(fn=snapshot)
    d=sp.add_parser('diff'); d.add_argument('before'); d.add_argument('after'); d.add_argument('--output','-o',help='write complete JSONL diff to a new file'); d.add_argument('--json',action='store_true',help='stream complete JSONL to stdout'); d.add_argument('--limit',type=int,default=20); d.add_argument('--ranges',type=int,default=32); d.set_defaults(fn=diff)
    v=sp.add_parser('verify'); v.add_argument('snapshot'); v.set_defaults(fn=verify)
    a=p.parse_args()
    if getattr(a,'base',0)<0 or getattr(a,'ranges',1)<1 or getattr(a,'unknown_byte_limit',0)<-1: p.error('invalid offset or range limit')
    if getattr(a,'full_inode_tables',False): a.expanded=True
    try: return a.fn(a) or 0
    except (OSError,ValueError,KeyError,struct.error) as e:
        print(f'ufs-inspect: {e}',file=sys.stderr); return 2

if __name__=='__main__': sys.exit(main())
