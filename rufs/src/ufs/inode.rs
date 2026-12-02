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
	pub fn inode_read(
		&mut self,
		inr: InodeNum,
		mut offset: u64,
		buffer: &mut [u8],
	) -> IoResult<usize> {
		log::trace!("inode_read({inr}, {offset}, {})", buffer.len());
		let mut blockbuf = vec![0u8; self.superblock.bsize as usize];
		let ino = self.read_inode(inr)?;
		if offset >= ino.size || !ino.has_data() {
			return Ok(0);
		}

		let mut boff = 0;
		let len = (buffer.len() as u64).min(ino.size - offset);
		let end = offset + len;

		while offset < end {
			let block = self.inode_find_block(inr, &ino, offset)?;
			let num = (block.size - block.off).min(end - offset);

			self.inode_read_block(
				inr,
				&ino,
				block.blkidx,
				&mut blockbuf[0..(block.size as usize)],
			)?;
			let off = block.off as usize;
			buffer[boff..(boff + num as usize)]
				.copy_from_slice(&blockbuf[off..(off + num as usize)]);

			offset += num;
			boff += num as usize;
		}

		Ok(boff)
	}

	pub fn inode_write(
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
		ino.size = ino.size.max(offset + buffer.len() as u64);
		self.write_inode(inr, &ino)?;

		let mut boff = 0;
		let len = (buffer.len() as u64).min(ino.size - offset);
		let end = offset + len;

		while offset < end {
			let block = self.inode_find_block(inr, &ino, offset)?;
			let num = (block.size - block.off).min(end - offset);

			// TODO: remove this read, if writing a full block
			self.inode_read_block(
				inr,
				&ino,
				block.blkidx,
				&mut blockbuf[0..(block.size as usize)],
			)?;

			let off = block.off as usize;
			blockbuf[off..(off + num as usize)]
				.copy_from_slice(&buffer[boff..(boff + num as usize)]);

			self.inode_write_block(
				inr,
				&mut ino,
				block.blkidx,
				&blockbuf[0..(block.size as usize)],
			)?;

			offset += num;
			boff += num as usize;
		}

		Ok(boff)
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
		log::trace!("read_inode({inr});");
		if inr.get64() >= self.superblock.ipg as u64 * self.superblock.ncg as u64 {
			log::error!("invalid inode number {inr}");
			return Err(err!(EIO));
		}
		let off = self.superblock.ino_to_fso(inr);
		let ino: Inode = self.file.decode_at(off)?;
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
		self.assert_rw()?;
		let off = self.superblock.ino_to_fso(inr);
		self.file.encode_at(off, &ino)?;
		Ok(())
	}

	pub fn inode_modify(
		&mut self,
		inr: InodeNum,
		f: impl FnOnce(InodeAttr) -> InodeAttr,
	) -> IoResult<InodeAttr> {
		self.assert_rw()?;
		let mut ino = self.read_inode(inr)?;
		let attr = f(ino.as_attr(inr));

		ino.mode = (ino.mode & S_IFMT) | (attr.perm & !S_IFMT);
		ino.uid = attr.uid;
		ino.gid = attr.gid;
		ino.set_atime(attr.atime);
		ino.set_mtime(attr.mtime);
		ino.set_ctime(attr.ctime);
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
				self.file.read_at(blkno.get() * fs, &mut buf[0..size])?;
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

		let blkno = match self.inode_resolve_block(inr, ino, blkidx)? {
			Some(blkno) => blkno,
			None => self.inode_alloc_block(inr, ino, blkidx, size as u64)?.0,
		};

		self.file.write_at(blkno.get() * fs, &buf[0..size])?;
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
				off: offset % bs,
				size: bs,
			}
		} else if frags != 0 && offset - bs * blocks < fs * frags {
			BlockInfo {
				blkidx: blocks,
				off: offset % bs,
				size: if blocks >= UFS_NDADDR as u64 {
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
		let bs = sb.bsize as u64;
		let fs = sb.fsize as u64;
		let frag = sb.frag as u64;
		let su64 = size_of::<UfsDaddr>() as u64;
		let pbp = bs / su64;

		let InodeData::Blocks(InodeBlocks { direct, indirect }) = &ino.data else {
			log::warn!("inode_resolve_block({inr}, {blkno}): inode doesn't have blocks");
			return Err(err!(EIO));
		};

		let mut data = vec![0u64; pbp as usize];
		let bno = match self.decode_blkidx(blkno)? {
			InodeBlock::Direct(off) => NonZeroU64::new(direct[off] as u64),
			InodeBlock::Indirect1(off) => {
				let x1 = indirect[0] as u64;
				if x1 == 0 {
					return Ok(None);
				}

				self.read_pblock(self.check_blkno(inr, x1, frag)?, &mut data)?;
				NonZeroU64::new(data[off])
			}
			InodeBlock::Indirect2(high, low) => {
				let x1 = indirect[1] as u64;
				if x1 == 0 {
					return Ok(None);
				}

				self.read_pblock(self.check_blkno(inr, x1, frag)?, &mut data)?;
				let x2 = data[high];
				if x2 == 0 {
					return Ok(None);
				}

				self.read_pblock(self.check_blkno(inr, x2, frag)?, &mut data)?;
				NonZeroU64::new(data[low])
			}
			InodeBlock::Indirect3(high, mid, low) => {
				let x1 = indirect[2] as u64;
				if x1 == 0 {
					return Ok(None);
				}

				self.read_pblock(self.check_blkno(inr, x1, frag)?, &mut data)?;
				let x2 = data[high];
				if x2 == 0 {
					return Ok(None);
				}

				self.read_pblock(self.check_blkno(inr, x2, frag)?, &mut data)?;
				let x3 = data[mid];
				if x3 == 0 {
					return Ok(None);
				}

				self.read_pblock(self.check_blkno(inr, x3, frag)?, &mut data)?;
				NonZeroU64::new(data[low])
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
		let size = self.superblock.size as u64;
		if bno < size && frags <= size - bno {
			Ok(bno)
		} else {
			log::error!(
				"inode {inr}: {frags} fragments at block {bno} are outside the file system \
				 ({size} fragments)"
			);
			Err(err!(EIO))
		}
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
