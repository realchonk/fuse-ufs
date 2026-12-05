"""Optional read-only metadata coverage for the UFS2 inspector.

Ownership is a candidate under conventional UFS2 geometry, not a repair
decision. Unknown bytes are limited independently for orphan and trailing
ranges. No ordinary large-file payload is read.
"""
import collections
import struct

VERSION = 4
SMALL_FILE_LIMIT = 1024 * 1024
PAYLOAD_SUFFIXES = (b'.pkg', b'.pfs')
CHUNK = 1024 * 1024
APP_NAMES = frozenset((b'app.json', b'app.json.org', b'app.xml', b'app.pbm',
                       b'app.crc', b'disc_info.dat', b'app.pbm.backup',
                       b'patch.json', b'patch.pbm', b'patch.pbm.backup', b'patch.xml',
                       b'pfs.pbm', b'pfs.pbm.backup'))


def ceil(n, d):
    return (n+d-1)//d


def set_range(bits, start, end):
    """Set the half-open range of little-endian fragment bits."""
    if not 0 <= start <= end <= len(bits)*8:
        raise ValueError('ownership range outside bitmap')
    while start < end and start % 8:
        bits[start//8] |= 1 << (start%8)
        start += 1
    whole = (end-start)//8
    if whole:
        bits[start//8:start//8+whole] = b'\xff'*whole
        start += whole*8
    while start < end:
        bits[start//8] |= 1 << (start%8)
        start += 1


def runs(bits):
    """Yield contiguous runs of set bits, as (start, count)."""
    while bits:
        start = (bits & -bits).bit_length()-1
        shifted = bits >> start
        count = (shifted ^ (shifted+1)).bit_length()-1
        yield start, count
        bits = shifted >> count << (start+count)


class Coverage:
    def __init__(self, src, writer, g, args):
        self.src, self.w, self.g = src, writer, g
        self.f, self.b = g['fsize'], g['bsize']
        self.full = args.full_inode_tables
        self.limit = args.unknown_byte_limit
        self.owners = bytearray(ceil(g['size'],8))
        self.maps = {}
        self.regular = {}
        self.entries = collections.defaultdict(set)
        self.directories = {2}
        self.report = dict(version=VERSION, inode_tables='all' if self.full else 'initialized',
                           unknown_byte_limit=self.limit, source_bytes=src.size,
                           filesystem_bytes=src.limit, initialized_inode_blocks=0,
                           captured_inode_blocks=0, total_inode_blocks=0,
                           skipped_inode_groups=[], app_files=[], unknown={})

    def record_range(self, key, kind, start, end):
        if end < start:
            raise ValueError('reversed metadata range: '+key)
        for pos in range(start, end, CHUNK):
            n = min(CHUNK,end-pos)
            self.w.record(f'{key}/{pos-start}',kind,pos,self.src.read(pos,n))

    def claim(self, ptr, length):
        if ptr < 0 or length < 0 or ptr+ceil(length,self.f)>self.g['size']:
            raise ValueError('ownership extent outside filesystem')
        set_range(self.owners, ptr, ptr+ceil(length,self.f))

    def initial(self):
        g,f = self.g,self.f
        # CG0 reserves the initial boot/superblock area; the later groups may
        # use space BEFORE their alternate superblock as ordinary data.
        self.claim(0,g['dblkno']*f)
        self.claim(g['csaddr'],g['cssize'])
        end = g['sblkno']*f
        if end > 65536+8192:
            self.record_range('padding/primary','reserved-padding',65536+8192,end)
        summary_end = g['csaddr']*f+g['cssize']
        self.record_range('padding/summary','reserved-padding',summary_end,
                          ceil(summary_end,f)*f)

    def group(self, cg, c, raw, selected):
        g,f,b = self.g,self.f,self.b
        start = cg*g['fpg']
        self.claim(start+g['sblkno'],(g['dblkno']-g['sblkno'])*f)
        off = start*f
        # Capture the complete space between known structures.
        self.record_range(f'padding/sb/{cg}','reserved-padding',
                          off+g['sblkno']*f+8192,off+g['cblkno']*f)
        self.record_range(f'padding/cg/{cg}','reserved-padding',
                          off+g['cblkno']*f+g['cgsize'],off+g['iblkno']*f)
        total = g['ipg']//g['inopb']
        initialized = c['initediblk']
        if not 0 <= initialized <= g['ipg']:
            raise ValueError(f'CG {cg}: invalid initialized inode count')
        blocks = ceil(initialized,g['inopb'])
        # Preserve blocks containing allocated records even if the declared
        # initialized watermark is inconsistent (record the discrepancy).
        if any(i>=blocks for i in selected):
            self.report['skipped_inode_groups'].append(
                {'cg':cg,'initialized_inodes':initialized,
                 'allocated_beyond_watermark':sorted(i for i in selected if i>=blocks)})
        indices = range(total) if self.full else sorted(set(range(blocks)) | set(selected))
        self.report['initialized_inode_blocks'] += blocks
        self.report['captured_inode_blocks'] += len(indices)
        self.report['total_inode_blocks'] += total
        # Stable keys use inode block offsets, even across allocation changes.
        for idx in indices:
            pos = off+g['iblkno']*f+idx*b
            self.w.record(f'inode-table/{cg}/{idx}','inode-table',pos,self.src.read(pos,b))
        self.record_range(f'padding/inodes/{cg}','reserved-padding',
                          off+g['iblkno']*f+total*b,off+g['dblkno']*f)
        n = c['ndblk']
        self.maps[cg] = (n,raw[c['freeoff']:c['freeoff']+ceil(n,8)])

    def data(self, ino, typ, size, ptr, lbn, logical, allocated):
        self.claim(ptr,allocated)

    def inode(self, ino, typ, d):
        if typ == 0o040000:
            self.directories.add(ino)
        if typ == 0o100000:
            # Retain only roots, not millions of game-data block pointers.
            self.regular[ino] = (d['size'],tuple(d['db']),tuple(d['ib']))

    def directory(self, parent, entries):
        for entry in entries:
            ino = entry['ino']
            if not ino:
                continue
            name = bytes.fromhex(entry['name_hex'])
            if name not in (b'.', b'..'):
                self.entries[parent].add((ino,name))

    def file_paths(self):
        """Resolve root-relative paths after the unordered inode scan.

        Traverse directories once (even malformed cycles). Retain all direct
        hardlink names for regular files; never follow symlinks.
        """
        result = collections.defaultdict(set)
        pending = collections.deque([(2,b'')])
        seen = {2}
        while pending:
            parent,prefix = pending.popleft()
            for ino,name in sorted(self.entries[parent]):
                path = prefix+b'/'+name
                if ino in self.directories and ino not in seen:
                    seen.add(ino)
                    pending.append((ino,path))
                elif ino in self.regular:
                    result[ino].add(path)
        return result

    @staticmethod
    def metadata_reason(path, size):
        name = path.rsplit(b'/',1)[-1].lower()
        if name.endswith(PAYLOAD_SUFFIXES):
            return None
        if (name in APP_NAMES or name.endswith(b'.pdb') or
                path == b'/media_event_listener/stamps'):
            return 'explicit'
        if size <= SMALL_FILE_LIMIT:
            return 'small-file'
        return None

    def metadata_blocks(self, size, direct, indirect):
        """Walk only selected metadata files; preserve holes without reading them."""
        b,f = self.b,self.f
        total = ceil(size,b)
        nindir = b//8
        seen = set()
        def valid(ptr, n):
            if ptr <= 0 or ptr*f+n > self.src.limit:
                raise ValueError('metadata file pointer outside filesystem')
        def data(ptr, lbn):
            if ptr:
                if lbn >= total:
                    raise ValueError('metadata file pointer beyond EOF')
                n = min(b,size-lbn*b)
                valid(ptr,n)
                yield lbn,ptr,n
        def walk(ptr,level,start):
            if not ptr:
                return
            if ptr in seen or start >= total:
                raise ValueError('invalid metadata indirect pointer')
            seen.add(ptr)
            valid(ptr,b)
            raw = self.src.read(ptr*f,b)
            stride = nindir**(level-1)
            for i,(child,) in enumerate(struct.iter_unpack(self.g['_endian']+'q',raw)):
                if child:
                    lbn = start+i*stride
                    if level == 1:
                        yield from data(child,lbn)
                    else:
                        yield from walk(child,level-1,lbn)
        for i,ptr in enumerate(direct):
            yield from data(ptr,i)
        start = len(direct)
        for level,ptr in enumerate(indirect,1):
            yield from walk(ptr,level,start)
            start += nindir**level

    def unknown_range(self, category, start, length):
        stat = self.report['unknown'].setdefault(category,dict(bytes=0,captured_bytes=0,omitted_ranges=[]))
        stat['bytes'] += length
        take = length if self.limit == -1 else min(length,max(0,self.limit-stat['captured_bytes']))
        if take:
            self.record_range(f'{category}/{start}','unknown-'+category,start,start+take)
            stat['captured_bytes'] += take
        if take<length:
            stat['omitted_ranges'].append([start+take,length-take])

    def finish(self, findings):
        g,f = self.g,self.f
        paths = self.file_paths()
        self.report['small_file_limit'] = SMALL_FILE_LIMIT
        self.report['omitted_regular_files'] = []
        for ino,roots in sorted(self.regular.items()):
            size,direct,indirect = roots
            aliases = sorted(paths.get(ino,()))
            # Hidden inode 3 is captured separately by the Sony inspector.
            # No guesswork about unnamed files or their data contents.
            if not aliases:
                continue
            reasons = {self.metadata_reason(path,size) for path in aliases}
            names = sorted({p.rsplit(b'/',1)[-1].hex() for p in aliases})
            row = dict(inode=ino,names_hex=names,
                       paths_hex=[p.hex() for p in aliases],
                       paths=[p.decode('utf-8','backslashreplace') for p in aliases],
                       size=size)
            row['path'] = row['paths'][0]
            if (any(p.lower().endswith(PAYLOAD_SUFFIXES) for p in aliases) or
                    not (reasons - {None})):
                self.report['omitted_regular_files'].append(dict(row,reason='payload-or-over-limit'))
                continue
            row.update(selection='explicit' if 'explicit' in reasons else 'small-file',
                       status='captured-logical-blocks',captured_bytes=0,hole_ranges=[])
            cursor = 0
            for lbn,ptr,n in self.metadata_blocks(size,direct,indirect):
                offset = lbn*self.b
                if offset > cursor:
                    row['hole_ranges'].append([cursor,offset-cursor])
                fields = {'logical_block':lbn,'logical_offset':offset,'names_hex':names,
                          'path':row['path'],'paths_hex':row['paths_hex']}
                self.w.record(f'app-metadata/{ino}/{lbn}','app-metadata',ptr*f,
                              self.src.read(ptr*f,n),fields)
                row['captured_bytes'] += n
                cursor = offset+n
            if cursor < size:
                row['hole_ranges'].append([cursor,size-cursor])
            self.report['app_files'].append(row)
        self.report['ownership_candidate_complete'] = (len(self.maps)==g['ncg'] and not findings)
        self.report['ownership_groups_scanned'] = len(self.maps)
        self.report['claimed_free_fragments'] = 0
        self.report['unknown']['unowned'] = dict(bytes=0,captured_bytes=0,omitted_ranges=[])
        for cg,(n,free_raw) in sorted(self.maps.items()):
            start = cg*g['fpg']
            mask = (1<<n)-1
            # Handle geometries whose cylinder group starts aren't byte aligned.
            lo,hi = start//8,ceil(start+n,8)
            owned = (int.from_bytes(self.owners[lo:hi],'little') >> (start%8)) & mask
            free = int.from_bytes(free_raw,'little') & mask
            self.report['claimed_free_fragments'] += (owned & free).bit_count() if hasattr(int,'bit_count') else bin(owned & free).count('1')
            for first,count in runs(mask & ~(free|owned)):
                self.unknown_range('unowned',(start+first)*f,count*f)
        # This is the decrypted provider's tail, not necessarily the physical
        # disk's tail. Capture all bytes or a bounded prefix; disclose omissions.
        old_limit = self.src.limit
        self.report['unknown']['tail'] = dict(bytes=0,captured_bytes=0,omitted_ranges=[])
        try:
            self.src.limit = self.src.size
            if self.src.size>old_limit:
                self.unknown_range('tail',old_limit,self.src.size-old_limit)
        finally:
            self.src.limit = old_limit
        return self.report
