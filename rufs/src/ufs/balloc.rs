use super::*;
use crate::err;

// Scan complete blocks, starting at the allocation hint and wrapping once.
// Incomplete blocks at the end of a cylinder group are never candidates.
fn find_free_block(bitmap: &[u8], ndblk: u64, frag: u64, rotor: u64) -> Option<u64> {
	let nblocks = ndblk / frag;
	if nblocks == 0 {
		return None;
	}
	let start = (rotor / frag) % nblocks;
	for idx in (start..nblocks).chain(0..start) {
		let bno = idx * frag;
		let mask = (((1u16 << frag) - 1) << (bno % 8)) as u8;
		if bitmap[(bno / 8) as usize] & mask == mask {
			return Some(bno);
		}
	}
	None
}

#[cfg(test)]
#[test]
fn full_block_bitmap_wraparound() {
	for frag in [1u64, 2, 4, 8] {
		let mut bitmap = [0u8; 4];
		let mask = ((1u16 << frag) - 1) as u8;
		bitmap[0] = mask;
		bitmap[2] = mask;
		assert_eq!(find_free_block(&bitmap, 32, frag, 8), Some(16));
		assert_eq!(find_free_block(&bitmap, 32, frag, 24), Some(0));
		assert_eq!(find_free_block(&bitmap, 16 + frag - 1, frag, 8), Some(0));
		bitmap[0] = 0;
		assert_eq!(find_free_block(&bitmap, 16 + frag - 1, frag, 8), None);
	}
}

// Block addresses are in fragments, not bytes.
fn valid_free_extent(bno: u64, size: u64, fsize: u64, bsize: u64, frag: u64) -> bool {
	fsize != 0
		&& frag != 0
		&& size != 0
		&& size <= bsize
		&& size.is_multiple_of(fsize)
		&& bno % frag + size / fsize <= frag
}

// Histogram of maximal free runs in a partially free block; a completely
// free block is accounted for in nbfree, not frsum.
fn fragment_runs(bits: u8, width: usize) -> [u32; MAXFRAG] {
	let mut out = [0u32; MAXFRAG];
	let mut run = 0;
	for i in 0..=width {
		if i < width && bits & (1 << i) != 0 {
			run += 1;
		} else if run != 0 {
			if run < width {
				out[run] += 1;
			}
			run = 0;
		}
	}
	out
}

#[cfg(test)]
#[test]
fn partial_fragment_runs() {
	let a = fragment_runs(0b11111010, 8);
	assert_eq!(a[1], 1);
	assert_eq!(a[5], 1);
	assert_eq!(fragment_runs(0xff, 8), [0; MAXFRAG]);
}

#[cfg(test)]
#[test]
fn fragment_address_alignment() {
	// PS5 geometry: 64 KiB blocks, 8 KiB fragments.
	for bno in [8, 8192, 16384, 65528, 425984 + 8192] {
		assert!(valid_free_extent(bno, 65536, 8192, 65536, 8));
		assert!(!valid_free_extent(bno + 1, 65536, 8192, 65536, 8));
	}
	assert!(valid_free_extent(8195, 40960, 8192, 65536, 8));
	assert!(!valid_free_extent(8195, 49152, 8192, 65536, 8));
	assert!(!valid_free_extent(8192, 0, 8192, 65536, 8));
}

impl<R: Backend> Ufs<R> {
	/// See /sys/ufs/ffs/ffs_subr.c: ffs_isblock()
	fn cg_isfreeblock(&mut self, cgo: u64, cg: &CylGroup, bno: u64) -> IoResult<bool> {
		let sb = &self.superblock;
		let frag = sb.frag as u64;
		let freeoff = cg.freeoff as u64;
		let h = bno / frag;

		assert!(bno < cg.ndblk as u64);

		let mut cp = |h| self.file.decode_at::<u8>(cgo + freeoff + h);

		let st = match frag {
			8 => cp(h)? == 0xff,
			4 => {
				let mask = 0x0f << ((h & 0x01) << 2);
				cp(h >> 1)? & mask == mask
			}
			2 => {
				let mask = 0x03 << ((h & 0x03) << 1);
				cp(h >> 2)? & mask == mask
			}
			1 => {
				let mask = 0x01 << (h & 0x07);
				cp(h >> 3)? & mask == mask
			}
			_ => unreachable!("invalid fragment size: {frag}"),
		};

		Ok(st)
	}

	fn cg_isfreefrag(&mut self, cgo: u64, cg: &CylGroup, bno: u64) -> IoResult<bool> {
		let freeoff = cg.freeoff as u64;
		let off = cgo + freeoff + bno / 8;
		let mask = 1 << (bno % 8);
		let b: u8 = self.file.decode_at(off)?;

		Ok(b & mask == mask)
	}

	/// See /sys/ufs/ffs/ffs_subr.c: ffs_setblock() and ffs_clrblock()
	fn cg_setblock(&mut self, cgo: u64, cg: &CylGroup, bno: u64, free: bool) -> IoResult<()> {
		let sb = &self.superblock;
		let frag = sb.frag as u64;
		let freeoff = cg.freeoff as u64;
		let h = bno / frag;

		assert!(bno < cg.ndblk as u64);

		let mut cp = |h, x: u8| {
			let old = self.file.decode_at::<u8>(cgo + freeoff + h)?;
			let new = if free { old | x } else { old & !x };
			self.file.encode_at(cgo + freeoff + h, &new)
		};

		match frag {
			8 => cp(h, 0xff),
			4 => cp(h >> 1, 0x0f << ((h & 0x01) << 2)),
			2 => cp(h >> 2, 0x03 << ((h & 0x03) << 1)),
			1 => cp(h >> 3, 0x01 << (h & 0x07)),
			_ => unreachable!("invalid fragment size: {frag}"),
		}
	}

	fn cg_setfrag(&mut self, cgo: u64, cg: &CylGroup, bno: u64, free: bool) -> IoResult<()> {
		let freeoff = cg.freeoff as u64;
		let off = cgo + freeoff + bno / 8;
		let mut b = self.file.decode_at::<u8>(off)?;
		let mask = 1 << (bno % 8);

		if free {
			b |= mask;
		} else {
			b &= !mask;
		}

		self.file.encode_at(off, &b)?;

		Ok(())
	}

	/// See /sys/ufs/ffs/ffs_subr.c: ffs_isfreeblock()
	fn cg_isfullblock(&mut self, cgo: u64, cg: &CylGroup, bno: u64) -> IoResult<bool> {
		let sb = &self.superblock;
		let frag = sb.frag as u64;
		let freeoff = cg.freeoff as u64;
		let h = bno / frag;

		let mut cp = |h| self.file.decode_at::<u8>(cgo + freeoff + h);

		let st = match frag {
			8 => cp(h)? == 0,
			4 => (cp(h >> 1)? & (0x0f << ((h & 0x01) << 2))) == 0,
			2 => (cp(h >> 2)? & (0x03 << ((h & 0x03) << 1))) == 0,
			1 => (cp(h >> 3)? & (0x01 << (h & 0x07))) == 0,
			_ => unreachable!("invalid fragment size: {frag}"),
		};

		Ok(st)
	}

	/// See: /sys/ufs/ffs/ffs_alloc.c: ffs_blkfree()
	pub(super) fn blk_free(&mut self, bno: u64, size: u64) -> IoResult<()> {
		log::trace!("blk_free(bno={bno}, size={size});");
		self.assert_rw()?;

		if bno == 0 {
			return Ok(());
		}

		let sb = &self.superblock;
		let fsize = sb.fsize as u64;
		let bsize = sb.bsize as u64;
		let nfrag = size / fsize;
		let fpg = sb.fpg as u64;
		let frag = sb.frag;

		if !valid_free_extent(bno, size, fsize, bsize, frag as u64) {
			log::error!("invalid free extent: bno={bno}, size={size}");
			return Err(err!(EIO));
		}

		let cgi = bno / fpg;
		if cgi >= sb.ncg as u64 {
			log::error!("free extent outside filesystem: bno={bno}");
			return Err(err!(EIO));
		}
		let cgo = self.cg_addr(cgi);
		let mut cg: CylGroup = self.file.decode_at(cgo)?;

		let bno = bno % fpg;
		if cg.magic != CG_MAGIC || bno + nfrag > cg.ndblk as u64 {
			log::error!("invalid cylinder group or free extent: cgi={cgi}, bno={bno}");
			return Err(err!(EIO));
		}

		if size == bsize {
			if !self.cg_isfullblock(cgo, &cg, bno)? {
				log::error!("freeing free block: cgi={cgi}, bno={bno}");
				return Err(err!(EIO));
			}

			self.cg_setblock(cgo, &cg, bno, true)?;

			cg.cs.nbfree += 1;
			self.update_sb(|sb| sb.cstotal.nbfree += 1)?;
		} else {
			// Update the fragment-run histogram from the old and new bitmaps.
			let width = frag as u64;
			let start = bno / width * width;
			let mut before = 0u8;
			for i in 0..width {
				if start + i < cg.ndblk as u64 && self.cg_isfreefrag(cgo, &cg, start + i)? {
					before |= 1 << i;
				}
			}
			let mask = (((1u16 << nfrag) - 1) << (bno % width)) as u8;
			if before & mask != 0 {
				return Err(err!(EIO));
			}
			let after = before | mask;
			let old_runs = fragment_runs(before, width as usize);
			let new_runs = fragment_runs(after, width as usize);
			for i in 1..width as usize {
				cg.frsum[i] = cg.frsum[i]
					.checked_sub(old_runs[i])
					.and_then(|n| n.checked_add(new_runs[i]))
					.ok_or_else(|| err!(EIO))?;
			}
			for i in 0..nfrag {
				self.cg_setfrag(cgo, &cg, bno + i, true)?;
			}

			cg.cs.nffree += nfrag as i32;
			self.update_sb(|sb| sb.cstotal.nffree += nfrag as i64)?;

			// if a complete block has been reassembled, account for it
			if self.cg_isfreeblock(cgo, &cg, bno)? {
				cg.cs.nffree -= frag;
				cg.cs.nbfree += 1;
				self.update_sb(|sb| {
					sb.cstotal.nffree -= frag as i64;
					sb.cstotal.nbfree += 1;
				})?;
			}
		}

		self.file.encode_at(cgo, &cg)?;

		Ok(())
	}

	pub(super) fn blk_alloc_full(&mut self) -> IoResult<NonZeroU64> {
		self.assert_rw()?;
		let sb = &self.superblock;
		let frag = sb.frag as u64;
		let fpg = sb.fpg as u64;
		let ncg = sb.ncg as u64;
		let bsize = sb.bsize as u64;
		let size = sb.size as u64;
		let start = if sb.cgrotor >= 0 && (sb.cgrotor as u64) < ncg {
			sb.cgrotor as u64
		} else {
			0
		};

		for i in (start..ncg).chain(0..start) {
			let cgo = self.cg_addr(i);
			let mut cg: CylGroup = self.file.decode_at(cgo)?;
			if cg.magic != CG_MAGIC || cg.ndblk as u64 > fpg {
				return Err(err!(EIO));
			}
			if cg.cs.nbfree <= 0 {
				continue;
			}

			let ndblk = cg.ndblk as u64;
			let bitmap_len = ndblk.div_ceil(8);
			if u64::from(cg.freeoff) + bitmap_len > bsize {
				return Err(err!(EIO));
			}
			// Read the bitmap once, instead of seeking/refilling for each bit.
			let mut bitmap = vec![0; bitmap_len as usize];
			self.file
				.read_at(cgo + u64::from(cg.freeoff), &mut bitmap)?;
			if let Some(bno) = find_free_block(&bitmap, ndblk, frag, u64::from(cg.rotor)) {
				let global = i * fpg + bno;
				let blkno = NonZeroU64::new(global).ok_or_else(|| err!(EIO))?;
				if global >= size || frag > size - global {
					return Err(err!(EIO));
				}
				self.cg_setblock(cgo, &cg, bno, false)?;
				cg.cs.nbfree -= 1;
				cg.rotor = bno as u32;
				self.file.encode_at(cgo, &cg)?;
				self.update_sb(|sb| {
					sb.cstotal.nbfree -= 1;
					sb.cgrotor = i as i32;
				})?;
				log::trace!("blk_alloc_full(): {blkno}");
				return Ok(blkno);
			}
		}

		Err(err!(ENOSPC))
	}

	/// Allocate an exact fragment-rounded extent from a full free block.
	/// Used by external attributes, whose final block may be a fragment.
	pub(super) fn blk_alloc_extent(&mut self, size: u64) -> IoResult<NonZeroU64> {
		self.assert_rw()?;
		let bs = self.superblock.bsize as u64;
		let fs = self.superblock.fsize as u64;
		if size == 0 || size > bs || !size.is_multiple_of(fs) {
			return Err(err!(EINVAL));
		}
		let bno = self.blk_alloc_full()?;
		if size < bs {
			self.blk_free(bno.get() + size / fs, bs - size)?;
		}
		Ok(bno)
	}

	pub(super) fn blk_alloc(&mut self, size: u64) -> IoResult<(NonZeroU64, u64)> {
		self.assert_rw()?;

		let sb = &self.superblock;
		let fsize = sb.fsize as u64;
		let bsize = sb.bsize as u64;

		assert!(size > 0);
		assert!(size <= bsize);
		assert!(size.is_multiple_of(fsize));

		// for now only allocate full blocks
		let blk = self.blk_alloc_full()?;
		Ok((blk, bsize))
	}

	pub(super) fn blk_alloc_full_zeroed(&mut self) -> IoResult<NonZeroU64> {
		let bs = self.superblock.bsize as usize;
		let fs = self.superblock.fsize as u64;
		let blkno = self.blk_alloc_full()?;
		let data = vec![0u8; bs];
		// Indirect blocks contain raw pointers, not a length-prefixed vector.
		self.file.write_at(blkno.get() * fs, &data)?;
		Ok(blkno)
	}
}

#[cfg(test)]
#[test]
fn zeroed_indirect_block_has_no_length_prefix() {
	use crate::ufs::testfs::{image, superblock};

	let mut sb = superblock();
	let bs = sb.bsize as usize;
	let fs = sb.fsize as usize;
	let bno = 64usize;
	let start = bno * fs;
	let end = start + bs;
	sb.cstotal.nbfree = 1;
	let mut img = image(&sb);
	// Put one free block in the cylinder group's bitmap. Everything else
	// is marked allocated, including the blocks neighboring this extent.
	let cgo = sb.cblkno as usize * fs;
	let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), Config::little())
		.decode()
		.unwrap();
	cg.magic = CG_MAGIC;
	cg.ndblk = sb.fpg as u32;
	cg.cs.nbfree = 1;
	cg.freeoff = 1024;
	let mut decoder = Decoder::new(Cursor::new(&mut img[..]), Config::little());
	decoder.encode_at(cgo as u64, &cg).unwrap();
	decoder
		.encode_at((cgo + cg.freeoff as usize + bno / 8) as u64, &0xffu8)
		.unwrap();
	img[start - 8..end + 8].fill(0xa5);

	// Exercise the allocator itself on a small in-memory fixture. Skip
	// mount-time checks, which require unrelated cylinder-group metadata.
	let mut ufs = Ufs {
		file: Decoder::new(
			BlockReader::new(Cursor::new(img), fs, true),
			Config::little(),
		),
		superblock: sb,
	};
	assert_eq!(ufs.blk_alloc_full_zeroed().unwrap().get(), bno as u64);
	let mut pointers = vec![u64::MAX; bs / size_of::<u64>()];
	ufs.read_pblock(bno as u64, &mut pointers).unwrap();
	assert!(pointers.iter().all(|&p| p == 0));
	let mut guard = [0u8; 8];
	ufs.file.read_at((start - 8) as u64, &mut guard).unwrap();
	assert_eq!(guard, [0xa5; 8]);
	ufs.file.read_at(end as u64, &mut guard).unwrap();
	assert_eq!(guard, [0xa5; 8]);
}
