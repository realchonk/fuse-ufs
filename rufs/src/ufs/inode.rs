use std::ops::{Bound, RangeBounds};

use super::*;
use crate::{err, InodeNum};

impl<R: Backend> Ufs<R> {
	/// Get metadata about an inode.
	#[doc(alias("stat", "getattr"))]
	pub fn inode_attr(&mut self, inr: InodeNum) -> IoResult<InodeAttr> {
		log::trace!("inode_attr({inr});");
		let ino = self.read_inode(inr)?;
		Ok(ino.as_attr(inr))
	}

	/// Read data from an inode.
	pub fn inode_read(&mut self, inr: InodeNum, offset: u64, buffer: &mut [u8]) -> IoResult<usize> {
		self.inode_read_with_access(inr, offset, buffer, None)
	}

	/// FUSE reads can evaluate relatime using the inode already resolved
	/// for the data read. None means noatime; Some(true) is strict atime.
	pub fn inode_read_with_access(
		&mut self,
		inr: InodeNum,
		mut offset: u64,
		buffer: &mut [u8],
		access: Option<bool>,
	) -> IoResult<usize> {
		log::trace!("inode_read({inr}, {offset}, {})", buffer.len());
		let ino = self.read_inode(inr)?;
		if offset >= ino.size || !ino.has_data() {
			return Ok(0);
		}

		let fs = self.superblock.fsize as u64;
		let mut boff = 0usize;
		let len = (buffer.len() as u64).min(ino.size - offset);
		let end = offset + len;
		// Accumulate adjacent physical spans within this request. Resolve
		// every block separately so holes, reserved extents and indirect
		// boundaries retain their existing validation and EOF semantics.
		let mut run: Option<(u64, usize)> = None;
		while offset < end {
			let block = self.inode_find_block(inr, &ino, offset)?;
			let num = (block.size - block.off).min(end - offset);
			let physical = self
				.inode_resolve_block(inr, &ino, block.blkidx)?
				.map(|bno| bno.get() * fs + block.off);
			if let Some((start, out)) = run {
				if physical != start.checked_add((boff - out) as u64) {
					self.file.read_extent_at(start, &mut buffer[out..boff])?;
					run = None;
				}
			}
			if let Some(pos) = physical {
				if run.is_none() {
					run = Some((pos, boff));
				}
			} else {
				buffer[boff..boff + num as usize].fill(0);
			}
			offset += num;
			boff += num as usize;
		}
		if let Some((start, out)) = run {
			self.file.read_extent_at(start, &mut buffer[out..boff])?;
		}
		if let Some(strict) = access.filter(|_| boff != 0 && self.write_enabled()) {
			self.inode_touch_access_loaded(inr, ino, strict)?;
		}
		Ok(boff)
	}

	pub fn inode_write(&mut self, inr: InodeNum, offset: u64, buffer: &[u8]) -> IoResult<usize> {
		self.ps5_check_ordinary_inode(inr)?;
		self.mutation_unfenced(|fs| {
			let mut done = 0;
			if fs.file.inner().writeback_limit() != 0 {
				while done < buffer.len() {
					let pos = offset.checked_add(done as u64).ok_or_else(|| err!(EFBIG))?;
					match fs.try_ordered_append(inr, pos, &buffer[done..]) {
						Ok(Some(n)) => done += n,
						Ok(None) => break,
						Err(e) if done != 0 && e.raw_os_error() == Some(libc::ENOSPC) => {
							return Ok(done)
						}
						Err(e) => return Err(e),
					}
				}
				if done != 0 && done == buffer.len() {
					return Ok(done);
				}
				fs.commit_pending_for("append_fallback")?;
			}
			let pos = offset.checked_add(done as u64).ok_or_else(|| err!(EFBIG))?;
			match fs.inode_write_inner(inr, pos, &buffer[done..]) {
				Ok(n) => Ok(done + n),
				Err(e) if done != 0 && e.raw_os_error() == Some(libc::ENOSPC) => Ok(done),
				Err(e) => Err(e),
			}
		})
	}

	fn inode_write_inner(
		&mut self,
		inr: InodeNum,
		mut offset: u64,
		buffer: &[u8],
	) -> IoResult<usize> {
		log::trace!("inode_write({inr}, {offset}, {})", buffer.len());
		self.assert_rw()?;

		let mut blockbuf = vec![0u8; self.superblock.bsize as usize];
		let mut ino = self.read_inode(inr)?;
		if !ino.has_data() {
			return Err(err!(EINVAL));
		}
		if buffer.is_empty() {
			return Ok(0);
		}
		let end = offset
			.checked_add(buffer.len() as u64)
			.ok_or_else(|| err!(EFBIG))?;
		self.inode_check_size(end)?;
		let old_size = ino.size;
		let old_mtime = ino.mtime();
		let old_ctime = ino.ctime();
		if end > old_size {
			if let Err(e) = self.inode_grow(inr, &mut ino, end) {
				if e.raw_os_error() != Some(libc::ENOSPC) {
					self.fail_write_session();
				}
				return Err(e);
			}
		}

		let mut boff = 0;
		while offset < end {
			let block = self.inode_find_block(inr, &ino, offset)?;
			let num = (block.size - block.off).min(end - offset);

			// Full indirect blocks can share the allocation dependency fence.
			// Bound the batch by the requested bytes and EOF (not padding).
			if block.off == 0 && num == self.superblock.bsize as u64 {
				let n = self.inode_alloc_batch(inr, &mut ino, block.blkidx, &buffer[boff..])?;
				if n != 0 {
					offset += n as u64;
					boff += n;
					continue;
				}
			}

			// A partial write preserves existing bytes, or starts from an
			// all-zero buffer for a hole. A complete overwrite needs no read.
			if block.off != 0 || num != block.size {
				self.inode_read_block(
					inr,
					&ino,
					block.blkidx,
					&mut blockbuf[0..(block.size as usize)],
				)?;
			}

			let off = block.off as usize;
			blockbuf[off..(off + num as usize)]
				.copy_from_slice(&buffer[boff..(boff + num as usize)]);

			if let Err(e) = self.inode_write_block(
				inr,
				&mut ino,
				block.blkidx,
				&blockbuf[0..(block.size as usize)],
			) {
				if e.raw_os_error() != Some(libc::ENOSPC) {
					self.fail_write_session();
					return Err(e);
				}
				// Keep the original EOF or the last successfully written
				// byte, whichever is larger. Detached indirect allocations
				// have already been unwound by inode_alloc_block (#27).
				let retained = if boff == 0 {
					old_size
				} else {
					old_size.max(offset)
				};
				let rollback = (|| -> IoResult<()> {
					if retained < ino.size {
						self.inode_truncate(inr, retained)?;
					}
					let mut disk = self.read_inode(inr)?;
					let now = std::time::SystemTime::now();
					disk.set_mtime(if boff == 0 { old_mtime } else { now });
					disk.set_ctime(if boff == 0 { old_ctime } else { now });
					self.write_inode(inr, &disk)
				})();
				if let Err(rollback) = rollback {
					self.fail_write_session();
					return Err(rollback);
				}
				return if boff == 0 { Err(e) } else { Ok(boff) };
			}

			offset += num;
			boff += num as usize;
		}

		let now = std::time::SystemTime::now();
		ino.set_mtime(now);
		ino.set_ctime(now);
		self.write_inode(inr, &ino)?;
		Ok(boff)
	}

	/// Record an externally visible access, not internal metadata reads.
	/// Default to relatime to avoid rewriting an inode for every read.
	pub fn inode_touch_access(&mut self, inr: InodeNum, strict: bool) -> IoResult<()> {
		if !self.write_enabled() {
			return Ok(());
		}
		let ino = self.read_inode(inr)?;
		self.inode_touch_access_loaded(inr, ino, strict)
	}

	fn inode_touch_access_loaded(
		&mut self,
		inr: InodeNum,
		mut ino: Inode,
		strict: bool,
	) -> IoResult<()> {
		let now = std::time::SystemTime::now();
		let atime = ino.atime();
		if strict ||
			atime <= ino.mtime() ||
			atime <= ino.ctime() ||
			now.duration_since(atime)
				.is_ok_and(|age| age >= std::time::Duration::from_secs(86400))
		{
			// Only a real timestamp change conflicts with staged inode pages.
			ino.set_atime(now);
			self.mutation("atime_update", |fs| fs.write_inode(inr, &ino))?;
		}
		Ok(())
	}

	pub(super) fn inode_touch_change(&mut self, inr: InodeNum) -> IoResult<()> {
		let mut ino = self.read_inode(inr)?;
		ino.set_ctime(std::time::SystemTime::now());
		self.write_inode(inr, &ino)
	}

	/// Copy data within a file.
	pub(super) fn inode_copy_range(
		&mut self,
		inr: InodeNum,
		ino: &Inode,
		from: impl RangeBounds<u64>,
		to: impl RangeBounds<u64>,
	) -> IoResult<u64> {
		fn decode(ino: &Inode, b: impl RangeBounds<u64>) -> (u64, u64, u64) {
			let beg = match b.start_bound() {
				Bound::Unbounded => 0,
				Bound::Included(x) => *x,
				Bound::Excluded(_) => todo!(),
			};
			let end = match b.end_bound() {
				Bound::Unbounded => ino.size,
				Bound::Included(x) => *x - 1,
				Bound::Excluded(x) => *x,
			};
			assert!(beg <= end);
			(beg, end, end - beg)
		}

		self.assert_rw()?;

		let (fbeg, fend, flen) = decode(ino, from);
		let (tbeg, mut tend, mut tlen) = decode(ino, to);

		assert!(tlen >= flen);
		if tlen > flen {
			tend = tbeg + flen;
			tlen = flen;
		}
		assert_eq!(flen, tlen);

		let mut fpos = fbeg;
		let mut tpos = tbeg;
		let mut buf = [0u8; 512];

		while fpos < fend {
			assert!(tpos < tend);
			let n = (fend - fpos).min(buf.len() as u64);
			let nr = self.inode_read(inr, fpos, &mut buf)?;
			assert_eq!(n, nr as u64);

			let nw = self.inode_write(inr, tpos, &buf[..nr])?;
			assert_eq!(n, nw as u64);

			fpos += n;
			tpos += n;
		}

		Ok(flen)
	}

	pub(super) fn read_inode(&mut self, inr: InodeNum) -> IoResult<Inode> {
		self.ps5_check_ordinary_inode(inr)?;
		self.read_inode_raw(inr)
	}

	pub(super) fn read_inode_raw(&mut self, inr: InodeNum) -> IoResult<Inode> {
		log::trace!("read_inode({inr});");
		if inr.get64() >= self.superblock.ipg as u64 * self.superblock.ncg as u64 {
			log::error!("invalid inode number {inr}");
			return Err(err!(EIO));
		}
		let off = self.superblock.ino_to_fso(inr);
		let ino: Inode = if self.checksummed(super::checkhash::CK_INODE) {
			let mut bytes = [0; UFS_INOSZ];
			self.file.read_at(off, &mut bytes)?;
			let ino: Inode = Decoder::new(Cursor::new(&bytes[..]), self.file.config()).decode()?;
			if ino.mode != 0 {
				super::checkhash::verify(&bytes, super::checkhash::INODE_HASH_OFFSET, ino.ckhash)?;
			}
			ino
		} else {
			self.file.decode_at(off)?
		};
		let mode = ino.mode;

		if (mode & S_IFMT) == 0 {
			log::warn!("invalid inode {inr}: Mode {mode:#o}, S_IFMT is 0");
			return Err(err!(EINVAL));
		}
		if !matches!(
			mode & S_IFMT,
			S_IFIFO | S_IFCHR | S_IFDIR | S_IFBLK | S_IFREG | S_IFLNK | S_IFSOCK
		) {
			log::error!("invalid inode {inr}: Mode {mode:#o}, unknown file type");
			return Err(err!(EIO));
		}

		Ok(ino)
	}

	pub(super) fn write_inode(&mut self, inr: InodeNum, ino: &Inode) -> IoResult<()> {
		log::trace!("write_inode({inr});");
		self.ps5_check_ordinary_inode(inr)?;
		self.assert_rw()?;
		let off = self.superblock.ino_to_fso(inr);
		if self.checksummed(super::checkhash::CK_INODE) && ino.mode != 0 {
			let config = self.file.config();
			let mut bytes = [0; UFS_INOSZ];
			Decoder::new(Cursor::new(&mut bytes[..]), config).encode(ino)?;
			super::checkhash::install(&mut bytes, super::checkhash::INODE_HASH_OFFSET, config)?;
			self.file.write_at(off, &bytes)?;
		} else {
			self.file.encode_at(off, &ino)?;
		}
		Ok(())
	}

	pub fn inode_modify(
		&mut self,
		inr: InodeNum,
		f: impl FnOnce(InodeAttr) -> InodeAttr,
	) -> IoResult<InodeAttr> {
		self.mutation("inode_modify", |fs| fs.inode_modify_inner(inr, f))
	}

	fn inode_modify_inner(
		&mut self,
		inr: InodeNum,
		f: impl FnOnce(InodeAttr) -> InodeAttr,
	) -> IoResult<InodeAttr> {
		self.assert_rw()?;
		let mut ino = self.read_inode(inr)?;
		let old = ino.as_attr(inr);
		let attr = f(ino.as_attr(inr));
		let changed = attr.perm != old.perm ||
			attr.uid != old.uid ||
			attr.gid != old.gid ||
			attr.atime != old.atime ||
			attr.mtime != old.mtime ||
			attr.btime != old.btime ||
			attr.flags != old.flags;

		ino.mode = (ino.mode & S_IFMT) | (attr.perm & !S_IFMT);
		ino.uid = attr.uid;
		ino.gid = attr.gid;
		ino.set_atime(attr.atime);
		ino.set_mtime(attr.mtime);
		ino.set_ctime(if changed && attr.ctime == old.ctime {
			std::time::SystemTime::now()
		} else {
			attr.ctime
		});
		ino.set_btime(attr.btime);
		ino.flags = attr.flags;

		self.write_inode(inr, &ino)?;
		Ok(ino.as_attr(inr))
	}

	pub(super) fn inode_read_block(
		&mut self,
		inr: InodeNum,
		ino: &Inode,
		blkidx: u64,
		buf: &mut [u8],
	) -> IoResult<usize> {
		log::trace!("inode_read_block({inr}, {blkidx}, [u8; {}]);", buf.len());
		let fs = self.superblock.fsize as u64;
		let size = self.inode_get_block_size(ino, blkidx)?;
		match self.inode_resolve_block(inr, ino, blkidx)? {
			Some(blkno) => {
				self.file
					.read_extent_at(blkno.get() * fs, &mut buf[0..size])?;
			}
			None => buf.fill(0u8),
		}

		Ok(size)
	}

	pub(super) fn inode_write_block(
		&mut self,
		inr: InodeNum,
		ino: &mut Inode,
		blkidx: u64,
		buf: &[u8],
	) -> IoResult<()> {
		log::trace!("inode_write_block({inr}, {blkidx})");
		let fs = self.superblock.fsize as u64;
		let size = self.inode_get_block_size(ino, blkidx)?;

		match self.inode_resolve_block(inr, ino, blkidx)? {
			Some(blkno) => self.file.write_extent_at(blkno.get() * fs, &buf[..size])?,
			None => {
				self.inode_alloc_block(inr, ino, blkidx, &buf[..size])?;
			}
		}
		Ok(())
	}

	pub(super) fn inode_find_block(
		&mut self,
		inr: InodeNum,
		ino: &Inode,
		offset: u64,
	) -> IoResult<BlockInfo> {
		let bs = self.superblock.bsize as u64;
		let fs = self.superblock.fsize as u64;
		let (blocks, frags) = ino.size(bs, fs);
		log::trace!(
			"inode_find_block({inr}, {offset}): size={}, bs={bs}, blocks={blocks}, fs={fs}, frags={frags}",
			ino.size
		);

		let x = if offset < (bs * blocks) {
			BlockInfo {
				blkidx: offset / bs,
				off:    offset % bs,
				size:   bs,
			}
		} else if frags != 0 && offset - bs * blocks < fs * frags {
			BlockInfo {
				blkidx: blocks,
				off:    offset % bs,
				size:   if blocks >= UFS_NDADDR as u64 {
					bs
				} else {
					frags * fs
				},
			}
		} else {
			log::error!("inode_find_block({inr}, {offset}): out of bounds");
			return Err(err!(EIO));
		};
		log::trace!("inode_find_block({inr}, {offset}) = {x:?}");
		Ok(x)
	}

	pub(super) fn inode_data_zones(&self) -> (u64, u64, u64, u64) {
		let nd = UFS_NDADDR as u64;
		let pbp = self.superblock.bsize as u64 / size_of::<u64>() as u64;

		(
			nd,
			nd + pbp,
			nd + pbp + (pbp * pbp),
			nd + pbp + (pbp * pbp) + (pbp * pbp * pbp),
		)
	}

	// The end of the triple-indirect range is exclusive. Reject growth
	// beyond it before altering the inode or allocator metadata.
	pub(super) fn inode_check_size(&self, size: u64) -> IoResult<()> {
		let (_, _, _, limit) = self.inode_data_zones();
		if size.div_ceil(self.superblock.bsize as u64) > limit ||
			(self.superblock.maxfilesize != 0 && size > self.superblock.maxfilesize)
		{
			return Err(err!(EFBIG));
		}
		Ok(())
	}

	pub(super) fn decode_blkidx(&self, blkidx: u64) -> IoResult<InodeBlock> {
		let bs = self.superblock.bsize as u64;
		let pbp = bs / size_of::<u64>() as u64;
		let (begin_indir1, begin_indir2, begin_indir3, begin_indir4) = self.inode_data_zones();

		if blkidx < begin_indir1 {
			Ok(InodeBlock::Direct(blkidx as usize))
		} else if blkidx < begin_indir2 {
			let x = blkidx - begin_indir1;
			Ok(InodeBlock::Indirect1(x as usize))
		} else if blkidx < begin_indir3 {
			let x = blkidx - begin_indir2;
			let high = x / pbp;
			let low = x % pbp;
			Ok(InodeBlock::Indirect2(high as usize, low as usize))
		} else if blkidx < begin_indir4 {
			let x = blkidx - begin_indir3;
			let high = x / pbp / pbp;
			let mid = x / pbp % pbp;
			let low = x % pbp;
			Ok(InodeBlock::Indirect3(
				high as usize,
				mid as usize,
				low as usize,
			))
		} else {
			Err(err!(EINVAL))
		}
	}

	pub(super) fn inode_resolve_block(
		&mut self,
		inr: InodeNum,
		ino: &Inode,
		blkno: u64,
	) -> IoResult<Option<NonZeroU64>> {
		let sb = &self.superblock;
		let fs = sb.fsize as u64;

		let InodeData::Blocks(InodeBlocks { direct, indirect }) = &ino.data else {
			log::warn!("inode_resolve_block({inr}, {blkno}): inode doesn't have blocks");
			return Err(err!(EIO));
		};

		let bno = match self.decode_blkidx(blkno)? {
			InodeBlock::Direct(off) => NonZeroU64::new(direct[off] as u64),
			InodeBlock::Indirect1(off) => {
				let x1 = indirect[0] as u64;
				if x1 == 0 {
					return Ok(None);
				}

				NonZeroU64::new(self.read_pblock_entry(x1, off)?)
			}
			InodeBlock::Indirect2(high, low) => {
				let x1 = indirect[1] as u64;
				if x1 == 0 {
					return Ok(None);
				}

				let x2 = self.read_pblock_entry(x1, high)?;
				if x2 == 0 {
					return Ok(None);
				}

				NonZeroU64::new(self.read_pblock_entry(x2, low)?)
			}
			InodeBlock::Indirect3(high, mid, low) => {
				let x1 = indirect[2] as u64;
				if x1 == 0 {
					return Ok(None);
				}

				let x2 = self.read_pblock_entry(x1, high)?;
				if x2 == 0 {
					return Ok(None);
				}

				let x3 = self.read_pblock_entry(x2, mid)?;
				if x3 == 0 {
					return Ok(None);
				}

				NonZeroU64::new(self.read_pblock_entry(x3, low)?)
			}
		};

		log::trace!("inode_resolve_block({inr}, {blkno}): bno={bno:?}");

		if let Some(b) = bno {
			let frags = self.inode_get_block_size(ino, blkno)? as u64 / fs;
			self.check_blkno(inr, b.get(), frags)?;
		}
		Ok(bno)
	}

	pub(super) fn check_blkno(&self, inr: InodeNum, bno: u64, frags: u64) -> IoResult<u64> {
		if let Err(e) = self.check_data_extent(bno, frags) {
			log::error!("inode {inr}: invalid physical extent {bno}+{frags}");
			return Err(e);
		}
		Ok(bno)
	}

	pub(super) fn inode_get_block_size(&mut self, ino: &Inode, blkidx: u64) -> IoResult<usize> {
		let bs = self.superblock.bsize as u64;
		let fs = self.superblock.fsize as u64;
		let (blocks, frags) = ino.size(bs, fs);

		let res = if blkidx < blocks {
			bs as usize
		} else if blkidx == blocks && frags != 0 {
			if blkidx >= UFS_NDADDR as u64 {
				bs as usize
			} else {
				(fs * frags) as usize
			}
		} else {
			log::error!("out of bounds: blkidx={blkidx}, blocks={blocks}, frags={frags}");
			return Err(err!(EIO));
		};

		log::trace!(
			"inode_get_block_size(blkidx={blkidx}) = {res}; frags={frags}, blocks={blocks}"
		);
		Ok(res)
	}
}

#[cfg(test)]
mod t {
	use super::*;
	use crate::ufs::testfs::*;

	#[test]
	fn indirect_tail_is_full_block() {
		let sb = superblock();
		let bs = sb.bsize as u64;
		let fs = sb.fsize as u64;
		let mut ufs = open(image(&sb)).unwrap();
		let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
		ino.size = bs + fs + 1;
		assert_eq!(
			ufs.inode_get_block_size(&ino, 1).unwrap(),
			(2 * fs) as usize
		);
		assert!(ufs.inode_get_block_size(&ino, 2).is_err());
		let lbn = UFS_NDADDR as u64;
		ino.size = lbn * bs + 1;
		assert_eq!(ufs.inode_get_block_size(&ino, lbn).unwrap(), bs as usize);
		assert_eq!(
			ufs.inode_find_block(InodeNum::ROOT, &ino, lbn * bs)
				.unwrap()
				.size,
			bs
		);
		assert!(ufs.inode_get_block_size(&ino, lbn + 1).is_err());
	}

	/// The last block of a file of nearly 2^64 bytes is found without an overflow.
	#[test]
	fn huge_file() {
		let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, 32768);
		ino.size = u64::MAX;
		let mut ufs = open(image(&superblock())).unwrap();
		let block = ufs
			.inode_find_block(InodeNum::ROOT, &ino, u64::MAX - 1)
			.unwrap();
		assert_eq!(block.blkidx, u64::MAX / 32768);
	}

	/// A regular file of `size` bytes with the block pointers `blocks`.
	fn file(size: u64, blocks: InodeBlocks) -> Inode {
		let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, 32768);
		ino.size = size;
		ino.data = InodeData::Blocks(blocks);
		ino
	}

	/// Read 16 bytes at `offset` of the file `ino`. Fails with the errno.
	fn read_file(ino: &Inode, offset: u64) -> Result<usize, Option<i32>> {
		let mut img = image(&superblock());
		put_inode(&mut img, InodeNum::ROOT, ino);
		let mut ufs = open(img).unwrap();
		ufs.inode_read(InodeNum::ROOT, offset, &mut [0u8; 16])
			.map_err(|e| e.raw_os_error())
	}

	/// A run of fragments must end within the file system, not just start in it.
	/// The file system of these tests has 256 fragments, 8 per block.
	#[test]
	fn block_runs() {
		let ufs = open(image(&superblock())).unwrap();
		assert!(ufs.check_blkno(InodeNum::ROOT, u64::MAX, 8).is_err());

		let direct = |bno| {
			let mut b = InodeBlocks::default();
			b.direct[0] = bno;
			b
		};
		let eio = Err(Some(libc::EIO));
		// A full block, and a tail of one and of two fragments.
		assert_eq!(read_file(&file(32768, direct(248)), 0), Ok(16));
		assert_eq!(read_file(&file(32768, direct(249)), 0), eio);
		assert_eq!(read_file(&file(100, direct(255)), 0), Ok(16));
		assert_eq!(read_file(&file(4097, direct(255)), 0), eio);

		// A pointer block.
		let indirect = |bno| {
			let mut b = InodeBlocks::default();
			b.indirect[0] = bno;
			b
		};
		let size = 13 * 32768;
		assert_eq!(read_file(&file(size, indirect(248)), size - 16), Ok(16));
		assert_eq!(read_file(&file(size, indirect(249)), size - 16), eio);
	}
}
