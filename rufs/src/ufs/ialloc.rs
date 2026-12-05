use super::*;
use crate::{err, InodeNum};

const STAT_BLKSIZE: u64 = 512;
const INODE_GEN_OFFSET: usize = 80;

impl<R: Backend> Ufs<R> {
	fn inode_setup(&mut self, inr: InodeNum, ino: &mut Inode) -> IoResult<()> {
		log::trace!("inode_setup({inr});");
		let inp = self.superblock.ino_to_fso(inr);
		let old_nlink: u16 = self.file.decode_at(inp + 2)?;
		let old_gen: u32 = self.file.decode_at(inp + INODE_GEN_OFFSET as u64)?;

		if old_nlink != 0 {
			log::error!("inode_setup({inr}): use after free");
			if let Ok(ino) = self.read_inode(inr) {
				log::error!("inode_setup({inr}): ino={ino:#?}");
			}
			return Err(err!(EFAULT));
		}
		assert_eq!(ino.nlink, 0);

		// Generation zero is reserved; wrap safely without repeating the old value.
		ino.gen = old_gen.wrapping_add(1).max(1);
		ino.nlink = 1;
		self.write_inode(inr, ino)?;
		self.file.seek(0)?;
		let _ = self.read_inode(inr)?;
		Ok(())
	}

	// cg_initediblk is an inode count, and advances by fs_inopb each
	// time a complete inode-table block is initialized. Do not interpret
	// uninitialized records as inodes: they can contain arbitrary old data.
	fn inode_init_through(
		&mut self,
		cgi: u64,
		cg: &mut CylGroup,
		bitmap: &[u8],
		local: u64,
	) -> IoResult<()> {
		let sb = &self.superblock;
		let inopb = u64::from(sb.inopb);
		let ipg = u64::from(sb.ipg);
		let bs = sb.bsize as usize;
		let fs = sb.fsize as u64;
		let start = u64::from(cg.initediblk);
		if local < start {
			return Ok(());
		}
		let end = (local + 1).next_multiple_of(inopb);
		if end > ipg || start > end {
			return Err(err!(EIO));
		}

		// Check the entire range before writing anything. A used inode in
		// uninitialized space indicates damaged metadata, not permission
		// to overwrite that inode.
		if bitmap[(start / 8) as usize..(end / 8) as usize]
			.iter()
			.any(|&byte| byte != 0)
		{
			log::error!("cylinder group {cgi}: allocated inode in uninitialized table");
			return Err(err!(EIO));
		}

		let table_start = (cgi * sb.fpg as u64 + sb.iblkno as u64) * fs;
		let config = self.file.config();
		let mut block = vec![0u8; bs];
		for first in (start..end).step_by(inopb as usize) {
			// Every unused record is zero except for its generation seed.
			// Use native byte order and leave existing initialized blocks
			// untouched, including the generations of previously freed inodes.
			for record in block.as_chunks_mut::<UFS_INOSZ>().0 {
				let generation = rand::random_range(1u32..=0x7fff_fffe);
				let raw = if matches!(config, Config::Little(_)) {
					generation.to_le_bytes()
				} else {
					generation.to_be_bytes()
				};
				record[INODE_GEN_OFFSET..INODE_GEN_OFFSET + 4].copy_from_slice(&raw);
			}
			self.file
				.write_at(table_start + first * UFS_INOSZ as u64, &block)?;
		}
		// Publish the initialization watermark only after the table writes.
		self.ordering_barrier()?;
		cg.initediblk = end as u32;
		self.write_cg_header(cgi, cg)?;
		Ok(())
	}

	pub(super) fn inode_alloc(&mut self, ino: &mut Inode) -> IoResult<InodeNum> {
		self.assert_rw()?;
		let ipg = u64::from(self.superblock.ipg);
		let inopb = u64::from(self.superblock.inopb);
		let bs = self.superblock.bsize as u64;
		if ipg == 0 ||
			inopb == 0 ||
			!inopb.is_multiple_of(8) ||
			!ipg.is_multiple_of(inopb) ||
			inopb * UFS_INOSZ as u64 != bs
		{
			return Err(err!(EIO));
		}
		for cgi in 0..u64::from(self.superblock.ncg) {
			let cga = self.cg_addr(cgi);
			let mut cg: CylGroup = self.file.decode_at(cga)?;
			let header_end = self.file.pos()? - cga;
			if cg.magic != CG_MAGIC ||
				u64::from(cg.cgx) != cgi ||
				u64::from(cg.niblk) != ipg ||
				cg.initediblk > cg.niblk ||
				!u64::from(cg.initediblk).is_multiple_of(inopb) ||
				u64::from(cg.iusedoff) < header_end ||
				u64::from(cg.iusedoff) + ipg / 8 > u64::from(cg.freeoff) ||
				u64::from(cg.freeoff) > bs ||
				u64::from(cg.ndblk) < self.superblock.dblkno as u64
			{
				log::error!("cylinder group {cgi}: invalid inode table geometry");
				return Err(err!(EIO));
			}
			if cg.cs.nifree <= 0 {
				continue;
			}

			let off = cga + u64::from(cg.iusedoff);
			let mut bitmap = vec![0u8; (ipg / 8) as usize];
			self.file.read_at(off, &mut bitmap)?;
			for (i, &byte) in bitmap.iter().enumerate() {
				if byte == 0xff {
					continue;
				}
				let j = byte.trailing_ones();
				let local = i as u64 * 8 + u64::from(j);
				let number = u32::try_from(cgi * ipg + local).map_err(|_| err!(EIO))?;
				if number < InodeNum::ROOT.get() {
					return Err(err!(EIO));
				}
				let inr = unsafe { InodeNum::new(number) };
				self.ps5_check_ordinary_inode(inr)?;
				if self.superblock.cstotal.nifree <= 0 {
					return Err(err!(EIO));
				}

				let directory = ino.kind() == InodeType::Directory;
				let (ndir, total_ndir) = self.directory_count_delta(&cg, i32::from(directory))?;
				self.inode_init_through(cgi, &mut cg, &bitmap, local)?;
				log::trace!("inode_alloc(): {inr}");
				self.inode_setup(inr, ino)?;
				self.ordering_barrier()?;
				self.file.encode_at(off + i as u64, &(byte | (1 << j)))?;
				cg.cs.nifree -= 1;
				cg.cs.ndir = ndir;
				self.write_cg_accounting(cgi, &cg)?;
				self.update_sb(|sb| {
					sb.cstotal.nifree -= 1;
					sb.cstotal.ndir = total_ndir;
				})?;
				return Ok(inr);
			}
			// A positive free-inode count with a full bitmap is inconsistent.
			return Err(err!(EIO));
		}
		Err(err!(ENOSPC))
	}

	// Resolving or changing one indirect entry does not require reading or
	// rewriting every other pointer. Validate the whole table extent first.
	fn pblock_entry_offset(&self, bno: u64, slot: usize) -> IoResult<u64> {
		let sb = &self.superblock;
		if slot >= sb.nindir as usize {
			return Err(err!(EIO));
		}
		self.check_data_extent(bno, sb.frag as u64)?;
		Ok(bno * sb.fsize as u64 + slot as u64 * 8)
	}

	pub(super) fn read_pblock_entry(&mut self, bno: u64, slot: usize) -> IoResult<u64> {
		let offset = self.pblock_entry_offset(bno, slot)?;
		let mut bytes = [0; 8];
		self.file.inner_mut().read_pointer_at(offset, &mut bytes)?;
		Ok(match self.file.config() {
			Config::Little(_) => u64::from_le_bytes(bytes),
			Config::Big(_) => u64::from_be_bytes(bytes),
		})
	}

	fn write_pblock_entry(&mut self, bno: u64, slot: usize, value: u64) -> IoResult<()> {
		let offset = self.pblock_entry_offset(bno, slot)?;
		self.file.encode_at(offset, &value)
	}

	pub(super) fn read_pblock(&mut self, bno: u64, block: &mut [u64]) -> IoResult<()> {
		let fs = self.superblock.fsize as u64;
		let bs = self.superblock.bsize as usize;
		let pbp = bs / size_of::<u64>();

		assert_eq!(block.len(), pbp);
		self.check_data_extent(bno, self.superblock.frag as u64)?;

		let little = matches!(self.file.config(), Config::Little(_));
		let mut bytes = vec![0; bs];
		self.file.read_extent_at(bno * fs, &mut bytes)?;
		for (dst, &raw) in block.iter_mut().zip(bytes.as_chunks::<8>().0) {
			*dst = if little {
				u64::from_le_bytes(raw)
			} else {
				u64::from_be_bytes(raw)
			};
		}
		Ok(())
	}

	pub(super) fn write_pblock(&mut self, bno: u64, block: &[u64]) -> IoResult<()> {
		let fs = self.superblock.fsize as u64;
		let bs = self.superblock.bsize as usize;
		let pbp = bs / size_of::<u64>();

		assert_eq!(block.len(), pbp);
		self.check_data_extent(bno, self.superblock.frag as u64)?;

		// Serialize the complete pointer table before writing it. Encoding each
		// u64 separately flushes an entire backend block for every pointer.
		let little = matches!(self.file.config(), Config::Little(_));
		let mut bytes = Vec::with_capacity(bs);
		for &ptr in block {
			let raw = if little {
				ptr.to_le_bytes()
			} else {
				ptr.to_be_bytes()
			};
			bytes.extend_from_slice(&raw);
		}
		self.file.write_extent_at(bno * fs, &bytes)
	}

	/// Increment the reference count of the Inode `inr`.
	pub(super) fn inode_bump(&mut self, inr: InodeNum) -> IoResult<()> {
		self.assert_rw()?;
		let mut ino = self.read_inode(inr)?;
		if ino.nlink == 0 {
			return Err(err!(ENOENT));
		}
		ino.nlink = ino.nlink.checked_add(1).ok_or_else(|| err!(EMLINK))?;
		ino.set_ctime(std::time::SystemTime::now());
		self.write_inode(inr, &ino)?;
		Ok(())
	}

	/// Decrement the reference count of the Inode `inr`.
	/// On final release, reclaim all storage before recycling its inode slot.
	pub(super) fn inode_free(&mut self, inr: InodeNum) -> IoResult<()> {
		self.inode_release(inr, false)
	}

	/// Hold an inode while a low-level FUSE lookup or open reference exists.
	pub fn inode_pin(&mut self, inr: InodeNum, count: u64) {
		if inr != InodeNum::ROOT && count != 0 {
			let refs = self.pins.entry(inr).or_default();
			*refs = refs.saturating_add(count);
		}
	}

	/// Drop references and reclaim an unlinked inode only after the last one.
	pub fn inode_unpin(&mut self, inr: InodeNum, count: u64) -> IoResult<()> {
		// A reference-count change is only in memory unless the last
		// reference to an unlinked inode is being reclaimed.
		if inr == InodeNum::ROOT || count == 0 {
			return Ok(());
		}
		let refs = self.pins.get_mut(&inr).ok_or_else(|| err!(EIO))?;
		*refs = refs.checked_sub(count).ok_or_else(|| err!(EIO))?;
		if *refs == 0 {
			if self.write_enabled() && self.read_inode(inr)?.nlink == 0 {
				self.mutation("reap_unlinked", |fs| fs.inode_release(inr, true))?;
			}
			self.pins.remove(&inr);
		}
		Ok(())
	}

	/// On unmount, the kernel may discard references without sending FORGET.
	pub fn inode_drop_pins(&mut self) -> IoResult<()> {
		self.commit_pending_for("unmount")?;
		let pins = std::mem::take(&mut self.pins);
		if self.write_enabled() {
			for (inr, _) in pins {
				if self.read_inode(inr)?.nlink == 0 {
					self.inode_release(inr, true)?;
				}
			}
		}
		Ok(())
	}

	// Directories are counted by allocated inode, not by namespace links.
	// An unlinked but pinned directory still occupies its inode.
	fn directory_count_delta(&self, cg: &CylGroup, delta: i32) -> IoResult<(i32, i64)> {
		let local = cg
			.cs
			.ndir
			.checked_add(delta)
			.filter(|&n| cg.cs.ndir >= 0 && n >= 0 && n as u32 <= self.superblock.ipg)
			.ok_or_else(|| err!(EIO))?;
		let max = u64::from(self.superblock.ipg) * u64::from(self.superblock.ncg);
		let total = self
			.superblock
			.cstotal
			.ndir
			.checked_add(i64::from(delta))
			.filter(|&n| self.superblock.cstotal.ndir >= 0 && n >= 0 && n as u64 <= max)
			.ok_or_else(|| err!(EIO))?;
		Ok((local, total))
	}

	fn inode_release(&mut self, inr: InodeNum, reap: bool) -> IoResult<()> {
		self.assert_rw()?;
		let mut ino = self.read_inode(inr)?;
		let (cgi, local) = self.superblock.ino_in_cg(inr);
		let cga = self.cg_addr(cgi);
		let cg: CylGroup = self.file.decode_at(cga)?;
		let header_end = self.file.pos()? - cga;
		let ipg = u64::from(self.superblock.ipg);
		if cg.magic != CG_MAGIC ||
			u64::from(cg.cgx) != cgi ||
			u64::from(cg.niblk) != ipg ||
			cg.initediblk > cg.niblk ||
			local >= u64::from(cg.initediblk) ||
			u64::from(cg.iusedoff) < header_end ||
			u64::from(cg.iusedoff) + ipg.div_ceil(8) > u64::from(cg.freeoff) ||
			u64::from(cg.freeoff) > self.superblock.bsize as u64
		{
			log::error!("inode_free({inr}): invalid inode table metadata");
			return Err(err!(EIO));
		}
		let bitmap_off = cga + u64::from(cg.iusedoff) + local / 8;
		let byte: u8 = self.file.decode_at(bitmap_off)?;
		let mask = 1 << (local % 8);
		if byte & mask == 0 || (ino.nlink == 0) != reap {
			log::error!("inode_free({inr}): inode not allocated or already unlinked");
			return Err(err!(EIO));
		}
		if !reap && ino.nlink > 1 {
			ino.nlink -= 1;
			ino.set_ctime(std::time::SystemTime::now());
			return self.write_inode(inr, &ino);
		}
		if inr.get() <= InodeNum::ROOT.get() {
			return Err(err!(EIO));
		}
		if !reap && self.pins.get(&inr).copied().unwrap_or(0) != 0 {
			ino.nlink = 0;
			ino.set_ctime(std::time::SystemTime::now());
			return self.write_inode(inr, &ino);
		}

		// Validate the final inode-count transition before reclaiming data.
		let max_inodes = ipg * u64::from(self.superblock.ncg);
		if cg.cs.nifree < 0 ||
			cg.cs.nifree as u64 >= ipg ||
			self.superblock.cstotal.nifree < 0 ||
			self.superblock.cstotal.nifree as u64 >= max_inodes
		{
			return Err(err!(EIO));
		}
		let nifree = cg.cs.nifree.checked_add(1).ok_or_else(|| err!(EIO))?;
		let total_nifree = self
			.superblock
			.cstotal
			.nifree
			.checked_add(1)
			.ok_or_else(|| err!(EIO))?;

		let (ndir, total_ndir) =
			self.directory_count_delta(&cg, -i32::from(ino.kind() == InodeType::Directory))?;

		// Validate external attribute pointers before changing any data.
		let extents = self.xattr_extents(inr, &ino)?;
		// Device numbers and inline symlink bytes are not disk addresses.
		// Use the same direct/indirect reclamation as truncate-to-zero.
		if ino.has_data() && matches!(ino.data, InodeData::Blocks(_)) {
			if let Err(e) = self.inode_shrink(inr, &mut ino, 0) {
				self.fail_write_session();
				return Err(e);
			}
		}
		let sectors = extents
			.iter()
			.map(|&(_, size)| size / STAT_BLKSIZE)
			.sum::<u64>();
		ino.blocks = ino.blocks.checked_sub(sectors).ok_or_else(|| err!(EIO))?;
		if ino.blocks != 0 {
			log::error!("inode_free({inr}): {} unaccounted sectors", ino.blocks);
			return Err(err!(EIO));
		}

		// Clear the entire record except its generation. The next allocation
		// increments it, so a recycled inode never gets the same generation
		// on consecutive lifetimes.
		let mut record = [0u8; UFS_INOSZ];
		let raw = if matches!(self.file.config(), Config::Little(_)) {
			ino.gen.to_le_bytes()
		} else {
			ino.gen.to_be_bytes()
		};
		record[INODE_GEN_OFFSET..INODE_GEN_OFFSET + 4].copy_from_slice(&raw);
		self.file
			.write_at(self.superblock.ino_to_fso(inr), &record)?;
		// The cleared inode must be durable before releasing its external
		// attributes or allowing another allocation to reuse this slot.
		self.ordering_barrier()?;
		for (bno, size) in extents {
			self.blk_free(bno, size)?;
		}

		// Reclamation may have modified the data bitmap and counters in this
		// very cylinder group. Reload its header, not the stale pre-free copy.
		let mut cg: CylGroup = self.file.decode_at(cga)?;
		cg.cs.nifree = nifree;
		cg.cs.ndir = ndir;
		self.file.encode_at(bitmap_off, &(byte & !mask))?;
		self.write_cg_accounting(cgi, &cg)?;
		self.update_sb(|sb| {
			sb.cstotal.nifree = total_nifree;
			sb.cstotal.ndir = total_ndir;
		})?;
		Ok(())
	}

	// Sanitize the old EOF block before publishing a larger inode size.
	// Only the last direct block can be fragment-sized; holes stay holes.
	pub(super) fn inode_grow(
		&mut self,
		inr: InodeNum,
		ino: &mut Inode,
		new_size: u64,
	) -> IoResult<()> {
		let bs = self.superblock.bsize as u64;
		let fs = self.superblock.fsize as u64;
		self.inode_check_size(new_size)?;
		let old_size = ino.size;
		let lbn = old_size / bs;
		let used = old_size % bs;
		let mut release = None;
		let old_block = if used != 0 && matches!(ino.data, InodeData::Blocks(_)) {
			self.inode_resolve_block(inr, ino, lbn)?
		} else {
			None
		};
		if let Some(block) = old_block {
			let (old_alloc, new_alloc) = if lbn < UFS_NDADDR as u64 {
				(
					used.next_multiple_of(fs),
					(new_size - lbn * bs).min(bs).next_multiple_of(fs),
				)
			} else {
				// Native indirect EOF blocks are full blocks. Their bytes past
				// the previous EOF need not have been initialized by another OS.
				(bs, bs)
			};
			let old_bno = block.get();
			let extra = (new_alloc - old_alloc) / STAT_BLKSIZE;
			let new_blocks = ino.blocks.checked_add(extra).ok_or_else(|| err!(EIO))?;
			if new_alloc == old_alloc || self.blk_expand_fragments(old_bno, old_alloc, new_alloc)? {
				self.file
					.write_at(old_bno * fs + used, &vec![0; (new_alloc - used) as usize])?;
			} else {
				// Copy only the live bytes; never read adjacent fragments.
				let mut data = vec![0; new_alloc as usize];
				self.file
					.read_at(old_bno * fs, &mut data[..used as usize])?;
				let (new_block, _) = self.blk_alloc(new_alloc)?;
				self.file.write_at(new_block.get() * fs, &data)?;
				let InodeData::Blocks(blocks) = &mut ino.data else {
					return Err(err!(EIO));
				};
				blocks.direct[lbn as usize] = new_block.get() as i64;
				release = Some((old_bno, old_alloc));
			}
			ino.blocks = new_blocks;
		}
		ino.size = new_size;
		// Persist the initialized replacement/expanded extent first.
		if old_block.is_some() {
			self.ordering_barrier()?;
		}
		self.write_inode(inr, ino)?;
		// Publish the replacement pointer before making the old run reusable.
		if let Some((bno, size)) = release {
			self.ordering_barrier()?;
			self.blk_free(bno, size)?;
		}
		Ok(())
	}

	// Keep the first `keep` logical blocks covered by this indirect tree.
	// Return the surviving root, or zero if the tree became empty. Missing
	// pointers are holes, never physical block zero.
	fn truncate_indirect(
		&mut self,
		inr: InodeNum,
		ino: &mut Inode,
		bno: u64,
		level: u32,
		keep: u64,
		release: &mut Vec<(u64, u64)>,
	) -> IoResult<u64> {
		if bno == 0 {
			return Ok(0);
		}
		let bs = self.superblock.bsize as u64;
		let frag = self.superblock.frag as u64;
		let n = bs / size_of::<u64>() as u64;
		let span = n.pow(level - 1);
		if keep >= span * n {
			return Ok(bno);
		}
		self.check_blkno(inr, bno, frag)?;
		if !bno.is_multiple_of(frag) {
			return Err(err!(EIO));
		}
		let mut pointers = vec![0u64; n as usize];
		self.read_pblock(bno, &mut pointers)?;
		let mut changed = false;
		for (i, ptr) in pointers.iter_mut().enumerate() {
			if *ptr == 0 {
				continue;
			}
			let retain = keep.saturating_sub(i as u64 * span).min(span);
			if retain == span {
				continue;
			}
			let old = *ptr;
			*ptr = if level == 1 {
				self.plan_free_block(ino, old, bs, release)?;
				0
			} else {
				self.truncate_indirect(inr, ino, old, level - 1, retain, release)?
			};
			changed |= old != *ptr;
		}
		if pointers.iter().all(|&ptr| ptr == 0) {
			self.plan_free_block(ino, bno, bs, release)?;
			Ok(0)
		} else {
			if changed {
				self.write_pblock(bno, &pointers)?;
			}
			Ok(bno)
		}
	}

	fn inode_shrink(&mut self, inr: InodeNum, ino: &mut Inode, new_size: u64) -> IoResult<()> {
		let bs = self.superblock.bsize as u64;
		let fs = self.superblock.fsize as u64;
		let keep = new_size.div_ceil(bs);
		let mut release = Vec::new();
		let (single, double, triple, _) = self.inode_data_zones();
		let InodeData::Blocks(mut iblocks) = ino.data.clone() else {
			return Err(err!(EINVAL));
		};

		// Resolve the retained EOF using the OLD size and pointers. Clear
		// bytes past EOF before they can become visible again on regrowth.
		let used = new_size % bs;
		let lbn = new_size / bs;
		let eof_block = if used != 0 {
			self.inode_resolve_block(inr, ino, lbn)?
		} else {
			None
		};
		if let Some(bno) = eof_block {
			let old_alloc = self.inode_get_block_size(ino, lbn)? as u64;
			let new_alloc = if lbn < UFS_NDADDR as u64 {
				used.next_multiple_of(fs)
			} else {
				bs
			};
			if new_alloc > used {
				self.file.write_at(
					bno.get() * fs + used,
					&vec![0u8; (new_alloc - used) as usize],
				)?;
			}
			if new_alloc < old_alloc {
				self.plan_free_block(
					ino,
					bno.get() + new_alloc / fs,
					old_alloc - new_alloc,
					&mut release,
				)?;
			}
		}

		for (i, start) in [single, double, triple].into_iter().enumerate().rev() {
			iblocks.indirect[i] = self.truncate_indirect(
				inr,
				ino,
				iblocks.indirect[i] as u64,
				i as u32 + 1,
				keep.saturating_sub(start),
				&mut release,
			)? as i64;
		}

		for (i, bno) in iblocks.direct.iter_mut().enumerate() {
			if i as u64 >= keep && *bno != 0 {
				let size = self.inode_get_block_size(ino, i as u64)?;
				self.plan_free_block(ino, *bno as u64, size as u64, &mut release)?;
				*bno = 0;
			}
		}

		ino.data = InodeData::Blocks(iblocks);
		ino.size = new_size;
		// Pointer tables were detached above. Persist the inode and all
		// changed tables before any of their old extents become reusable.
		self.write_inode(inr, ino)?;
		if !release.is_empty() {
			self.ordering_barrier()?;
			for (bno, size) in release {
				self.blk_free(bno, size)?;
			}
		}
		Ok(())
	}

	pub fn inode_truncate(&mut self, inr: InodeNum, new_size: u64) -> IoResult<()> {
		self.mutation("inode_truncate", |fs| {
			fs.inode_truncate_inner(inr, new_size)
		})
	}

	fn inode_truncate_inner(&mut self, inr: InodeNum, new_size: u64) -> IoResult<()> {
		log::trace!("inode_truncate({inr}, {new_size});");
		self.assert_rw()?;

		let mut ino = self.read_inode(inr)?;
		let old_size = ino.size;

		if new_size == old_size {
			return Ok(());
		}
		if new_size > old_size {
			self.inode_grow(inr, &mut ino, new_size)?;
		} else {
			if let Err(e) = self.inode_shrink(inr, &mut ino, new_size) {
				self.fail_write_session();
				return Err(e);
			}
		}
		ino.size = new_size;
		let now = std::time::SystemTime::now();
		ino.set_mtime(now);
		ino.set_ctime(now);
		self.write_inode(inr, &ino)?;

		Ok(())
	}

	// FreeBSD ffs_balloc_ufs2 unwinds newly allocated indirect blocks when
	// allocation fails. Reserve an entire missing path before exposing any
	// pointer, so ENOSPC cannot leave an orphaned or half-built subtree.
	pub(super) fn inode_alloc_block(
		&mut self,
		inr: InodeNum,
		ino: &mut Inode,
		blkidx: u64,
		data: &[u8],
	) -> IoResult<(NonZeroU64, u64)> {
		self.assert_rw()?;
		let bs = self.superblock.bsize as u64;
		let fs = self.superblock.fsize as u64;
		let pbp = bs as usize / size_of::<u64>();
		let size = data.len() as u64;
		let InodeData::Blocks(mut blocks) = ino.data.clone() else {
			return Err(err!(EIO));
		};
		let (direct_slot, root, slots) = match self.decode_blkidx(blkidx)? {
			InodeBlock::Direct(off) => (Some(off), 0, vec![]),
			InodeBlock::Indirect1(off) => (None, 0, vec![off]),
			InodeBlock::Indirect2(high, low) => (None, 1, vec![high, low]),
			InodeBlock::Indirect3(high, mid, low) => (None, 2, vec![high, mid, low]),
		};

		// Read and validate the existing path before allocating anything.
		let mut parent = None;
		let mut existing = 0;
		if let Some(slot) = direct_slot {
			if blocks.direct[slot] != 0 {
				return Err(err!(EIO));
			}
		} else {
			let mut ptr = blocks.indirect[root] as u64;
			for &slot in &slots {
				if ptr == 0 {
					break;
				}
				let child = self.read_pblock_entry(ptr, slot)?;
				parent = Some((ptr, slot));
				existing += 1;
				ptr = child;
			}
			if ptr != 0 {
				return Err(err!(EIO));
			}
		}
		let missing = slots.len() - existing;
		let sectors = size / STAT_BLKSIZE + missing as u64 * (bs / STAT_BLKSIZE);
		let new_blocks = ino.blocks.checked_add(sectors).ok_or_else(|| err!(EIO))?;

		// The reservation vector contains only detached extents. Ordinary
		// ENOSPC is reversible; an unexpected allocator error may have
		// changed metadata, so stop writes rather than guess at ownership.
		let (block, block_size) = match self.blk_alloc(size) {
			Ok(extent) => extent,
			Err(e) => {
				if e.raw_os_error() != Some(libc::ENOSPC) {
					self.fail_write_session();
				}
				return Err(e);
			}
		};
		let mut allocated = vec![(block.get(), block_size)];
		for _ in 0..missing {
			match self.blk_alloc_full() {
				Ok(ptr) => allocated.push((ptr.get(), bs)),
				Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => {
					for &(bno, len) in allocated.iter().rev() {
						if let Err(rollback) = self.blk_free(bno, len) {
							self.fail_write_session();
							return Err(rollback);
						}
					}
					return Err(e);
				}
				Err(e) => {
					self.fail_write_session();
					return Err(e);
				}
			}
		}

		// Initialize the complete new subtree, from data up to its root.
		// Only then publish the root or modify an existing parent table.
		let result = (|| -> IoResult<()> {
			self.file.write_extent_at(block.get() * fs, data)?;
			let mut child = block.get();
			for (&(ptr, _), &slot) in allocated[1..].iter().zip(&slots[existing..]).rev() {
				let mut table = vec![0; pbp];
				table[slot] = child;
				self.write_pblock(ptr, &table)?;
				child = ptr;
			}
			// Allocator metadata and initialized detached blocks must reach
			// stable storage before the pointer that exposes them.
			self.ordering_barrier()?;
			if let Some(slot) = direct_slot {
				blocks.direct[slot] = child as i64;
			} else if let Some((ptr, slot)) = parent {
				self.write_pblock_entry(ptr, slot, child)?;
			} else {
				blocks.indirect[root] = child as i64;
			}
			ino.data = InodeData::Blocks(blocks);
			ino.blocks = new_blocks;
			self.write_inode(inr, ino)
		})();
		if let Err(e) = result {
			// A failed publication may already be visible on disk. Never
			// free blocks that might now be referenced by a live inode.
			self.fail_write_session();
			return Err(e);
		}
		Ok((block, block_size))
	}

	// Fast path for sequential full-block writes into an existing indirect
	// leaf. Reserve and initialize a bounded prefix of holes, persist
	// accounting once, then fence before making any new pointer visible.
	// Never cross a leaf boundary or overwrite an existing pointer.
	pub(super) fn inode_alloc_batch(
		&mut self,
		inr: InodeNum,
		ino: &mut Inode,
		blkidx: u64,
		data: &[u8],
	) -> IoResult<usize> {
		let bs = self.superblock.bsize as usize;
		let fs = self.superblock.fsize as u64;
		let n = self.superblock.nindir as usize;
		let count = (data.len() / bs).min(32);
		if count < 2 {
			return Ok(0);
		}
		let InodeData::Blocks(blocks) = &ino.data else {
			return Ok(0);
		};
		let (leaf, slot) = match self.decode_blkidx(blkidx)? {
			InodeBlock::Direct(_) => return Ok(0),
			InodeBlock::Indirect1(slot) => (blocks.indirect[0] as u64, slot),
			InodeBlock::Indirect2(high, slot) => {
				let root = blocks.indirect[1] as u64;
				if root == 0 {
					return Ok(0);
				}
				(self.read_pblock_entry(root, high)?, slot)
			}
			InodeBlock::Indirect3(high, mid, slot) => {
				let root = blocks.indirect[2] as u64;
				if root == 0 {
					return Ok(0);
				}
				let middle = self.read_pblock_entry(root, high)?;
				if middle == 0 {
					return Ok(0);
				}
				(self.read_pblock_entry(middle, mid)?, slot)
			}
		};
		if leaf == 0 {
			return Ok(0);
		}
		let count = count.min(n - slot);
		if count < 2 {
			return Ok(0);
		}
		let offset = self.pblock_entry_offset(leaf, slot)?;
		let mut old = vec![0; count * 8];
		self.file.read_at(offset, &mut old)?;
		let holes = old
			.as_chunks::<8>()
			.0
			.iter()
			.take_while(|entry| **entry == [0; 8])
			.count();
		if holes < 2 {
			return Ok(0);
		}
		ino.blocks
			.checked_add(holes as u64 * bs as u64 / STAT_BLKSIZE)
			.ok_or_else(|| err!(EIO))?;
		let little = matches!(self.file.config(), Config::Little(_));
		let mut pointers = Vec::with_capacity(holes * 8);
		let result = (|| -> IoResult<usize> {
			let mut done = 0;
			while done < holes {
				let (block, run) = match self.blk_alloc_run(holes - done) {
					Ok((block, run)) => (block.get(), run),
					Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => break,
					Err(e) => return Err(e),
				};
				self.file
					.write_extent_at(block * fs, &data[done * bs..(done + run) * bs])?;
				for n in 0..run {
					let ptr = block + n as u64 * (bs as u64 / fs);
					let raw = if little {
						ptr.to_le_bytes()
					} else {
						ptr.to_be_bytes()
					};
					pointers.extend_from_slice(&raw);
				}
				done += run;
			}
			if pointers.is_empty() {
				return Ok(0);
			}
			let written = pointers.len() / 8 * bs;
			self.persist_superblock()?;
			self.ordering_barrier()?;
			self.file.write_at(offset, &pointers)?;
			ino.blocks += written as u64 / STAT_BLKSIZE;
			self.write_inode(inr, ino)?;
			Ok(written)
		})();
		if result.is_err() {
			// Some allocation metadata or pointers may have reached disk.
			self.fail_write_session();
		}
		result
	}

	// Aligned regular-file EOF appends may initialize detached indirect
	// trees in the prerequisite phase. Never free reachable allocations
	// or move an already allocated data block in this path. Each call
	// handles at most one leaf; inode_write continues across boundaries.
	pub(super) fn try_ordered_append(
		&mut self,
		inr: InodeNum,
		offset: u64,
		data: &[u8],
	) -> IoResult<Option<usize>> {
		self.assert_rw()?;
		let bs = self.superblock.bsize as usize;
		let fs = self.superblock.fsize as u64;
		let n = self.superblock.nindir as usize;
		let count = data.len() / bs;
		if count == 0 ||
			count > 32 ||
			!data.len().is_multiple_of(bs) ||
			!offset.is_multiple_of(bs as u64)
		{
			return Ok(None);
		}
		let mut ino = self.read_inode(inr)?;
		if ino.kind() != InodeType::RegularFile || offset != ino.size {
			return Ok(None);
		}
		let end = offset
			.checked_add(data.len() as u64)
			.ok_or_else(|| err!(EFBIG))?;
		self.inode_check_size(end)?;
		let InodeData::Blocks(mut blocks) = ino.data.clone() else {
			return Ok(None);
		};
		let (root, slots, depth) = match self.decode_blkidx(offset / bs as u64)? {
			InodeBlock::Direct(_) => return Ok(None),
			InodeBlock::Indirect1(slot) => (0, [slot, 0, 0], 1),
			InodeBlock::Indirect2(high, low) => (1, [high, low, 0], 2),
			InodeBlock::Indirect3(high, mid, low) => (2, [high, mid, low], 3),
		};
		let slot = slots[depth - 1];
		let count = count.min(n - slot);
		let mut leaf = blocks.indirect[root] as u64;
		let mut parent = None;
		let mut existing = 0;
		for &index in &slots[..depth - 1] {
			if leaf == 0 {
				break;
			}
			parent = Some((leaf, index));
			leaf = self.read_pblock_entry(leaf, index)?;
			existing += 1;
		}
		let missing = if leaf == 0 { depth - existing } else { 0 };
		if missing != 0 {
			// A detached table must occupy whole backing pages. Otherwise
			// its initialization could share a publication page.
			if !fs.is_multiple_of(self.file.inner().blksize() as u64) {
				return Ok(None);
			}
		} else {
			let pointer_offset = self.pblock_entry_offset(leaf, slot)?;
			let mut old = vec![0; count * 8];
			self.file.read_at(pointer_offset, &mut old)?;
			if old.iter().any(|&byte| byte != 0) {
				return Ok(None);
			}
		}
		ino.blocks
			.checked_add((count + missing) as u64 * bs as u64 / STAT_BLKSIZE)
			.ok_or_else(|| err!(EIO))?;
		let little = matches!(self.file.config(), Config::Little(_));
		self.file.inner_mut().stage_prepare()?;

		// Reserve the missing path before allocating data. Nothing in this
		// vector is reachable yet; on ENOSPC return only these reservations.
		let mut detached = Vec::with_capacity(missing);
		for _ in 0..missing {
			match self.blk_alloc_full_inner(false) {
				Ok(ptr) => detached.push(ptr.get()),
				Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => {
					self.rollback_detached_tables(&detached, bs as u64)?;
					return Err(e);
				}
				Err(e) => return Err(e),
			}
		}

		let mut pointers = Vec::with_capacity(count * 8);
		let mut done = 0;
		while done < count {
			let (block, run) = match self.blk_alloc_run(count - done) {
				Ok((block, run)) => (block.get(), run),
				Err(e) if e.raw_os_error() == Some(libc::ENOSPC) => break,
				Err(e) => return Err(e),
			};
			self.file
				.write_extent_at(block * fs, &data[done * bs..(done + run) * bs])?;
			for k in 0..run {
				let ptr = block + k as u64 * (bs as u64 / fs);
				let raw = if little {
					ptr.to_le_bytes()
				} else {
					ptr.to_be_bytes()
				};
				pointers.extend_from_slice(&raw);
			}
			done += run;
		}
		if pointers.is_empty() {
			self.rollback_detached_tables(&detached, bs as u64)?;
			return Err(err!(ENOSPC));
		}
		let written = done * bs;

		// Initialize all unreachable tables before publishing any external
		// link. Internal links between detached tables are safe in phase one:
		// no existing on-disk parent can reference them before its fence.
		if missing != 0 {
			for (idx, &ptr) in detached.iter().enumerate().rev() {
				let mut table = vec![0; n];
				if let Some(&child) = detached.get(idx + 1) {
					table[slots[existing + idx]] = child;
				}
				self.write_pblock(ptr, &table)?;
				self.file.inner_mut().mark_detached_table(ptr * fs);
			}
			leaf = *detached.last().expect("missing indirect leaf");
		}
		self.persist_superblock()?;

		// Appending to a table created in this epoch must keep that entire
		// table in phase one, including modifications in later requests.
		// A frozen predecessor's table instead belongs to phase two.
		if !self.file.inner().is_detached_table(leaf * fs) {
			self.file.inner_mut().stage_publish();
		}
		let pointer_offset = self.pblock_entry_offset(leaf, slot)?;
		self.file.write_at(pointer_offset, &pointers)?;
		if missing != 0 {
			let child = detached[0];
			if let Some((ptr, index)) = parent {
				// Parent may itself be detached in this same epoch.
				if self.file.inner().is_detached_table(ptr * fs) {
					self.file.inner_mut().stage_prepare()?;
				} else {
					self.file.inner_mut().stage_publish();
				}
				self.write_pblock_entry(ptr, index, child)?;
			} else {
				blocks.indirect[root] = child as i64;
			}
			log::debug!(
				"ordered append initialized {missing} detached indirect tables at offset {offset}"
			);
		}
		self.file.inner_mut().stage_publish();
		ino.data = InodeData::Blocks(blocks);
		ino.size = offset + written as u64;
		ino.blocks += (done + missing) as u64 * bs as u64 / STAT_BLKSIZE;
		let now = std::time::SystemTime::now();
		ino.set_mtime(now);
		ino.set_ctime(now);
		self.write_inode(inr, &ino)?;
		if self.file.inner().staged_bytes() >= self.file.inner().writeback_limit() {
			self.submit_threshold()?;
		}
		Ok(Some(written))
	}

	// ENOSPC before any data allocation must not strand detached tables.
	// Rollback is itself a prerequisite update to the current overlay.
	fn rollback_detached_tables(&mut self, detached: &[u64], bs: u64) -> IoResult<()> {
		for &ptr in detached.iter().rev() {
			if let Err(e) = self.blk_free(ptr, bs) {
				self.fail_write_session();
				return Err(e);
			}
		}
		Ok(())
	}

	fn plan_free_block(
		&self,
		ino: &mut Inode,
		bno: u64,
		size: u64,
		release: &mut Vec<(u64, u64)>,
	) -> IoResult<()> {
		self.check_data_extent(bno, size / self.superblock.fsize as u64)?;
		ino.blocks = ino
			.blocks
			.checked_sub(size / STAT_BLKSIZE)
			.ok_or_else(|| err!(EIO))?;
		release.push((bno, size));
		Ok(())
	}
}

#[cfg(test)]
#[test]
fn pointer_block_bulk_io_preserves_layout() {
	use crate::ufs::testfs::superblock;
	for (config, little) in [(Config::little(), true), (Config::big(), false)] {
		let sb = superblock();
		let bs = sb.bsize as usize;
		let fs = sb.fsize as usize;
		let bno = 64u64;
		let start = bno as usize * fs;
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(
				BlockReader::new(Cursor::new(vec![0xa5; start + bs + fs]), fs, true),
				config,
			),
			superblock: sb,
		};
		let pointers: Vec<u64> = (0..bs / 8)
			.map(|i| 0x0102030405060708u64 + i as u64)
			.collect();
		ufs.write_pblock(bno, &pointers).unwrap();
		let mut actual = vec![0; bs];
		ufs.file.read_at(start as u64, &mut actual).unwrap();
		for (&ptr, raw) in pointers.iter().zip(actual.as_chunks::<8>().0) {
			let expected = if little {
				ptr.to_le_bytes()
			} else {
				ptr.to_be_bytes()
			};
			assert_eq!(raw, &expected);
		}
		let mut decoded = vec![0; pointers.len()];
		ufs.read_pblock(bno, &mut decoded).unwrap();
		assert_eq!(decoded, pointers);
		let mut guard = [0; 8];
		ufs.file.read_at(start as u64 - 8, &mut guard).unwrap();
		assert_eq!(guard, [0xa5; 8]);
		ufs.file.read_at((start + bs) as u64, &mut guard).unwrap();
		assert_eq!(guard, [0xa5; 8]);
	}
}

#[cfg(test)]
#[test]
fn indirect_allocation_accounting_persists() {
	use crate::ufs::testfs::{image, put_inode, superblock};

	let mut sb = superblock();
	let bs = sb.bsize as u64;
	let fs = sb.fsize as usize;
	let sectors = bs / STAT_BLKSIZE;
	let inr = InodeNum::ROOT;
	let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
	ino.nlink = 1;
	sb.cstotal.nbfree = 24;
	let mut img = image(&sb);
	put_inode(&mut img, inr, &ino);
	let cgo = sb.cblkno as usize * fs;
	let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), Config::little())
		.decode()
		.unwrap();
	cg.magic = CG_MAGIC;
	cg.ndblk = sb.fpg as u32;
	cg.cs.nbfree = 24;
	cg.freeoff = 1024;
	let mut d = Decoder::new(Cursor::new(&mut img[..]), Config::little());
	d.encode_at(cgo as u64, &cg).unwrap();
	for bno in (64..256).step_by(8) {
		d.encode_at((cgo + cg.freeoff as usize + bno / 8) as u64, &0xffu8)
			.unwrap();
	}
	let mut ufs = Ufs {
		profile:    Profile::Ufs2,
		ps5_table_fragment: None,
		ps5_pending: Default::default(),
		session:    Default::default(),
		pins:       Default::default(),
		file:       Decoder::new(
			BlockReader::new(Cursor::new(img), fs, true),
			Config::little(),
		),
		superblock: sb,
	};

	let (single, double, triple, _) = ufs.inode_data_zones();
	let n = bs / size_of::<u64>() as u64;
	let data = vec![0x5a; bs as usize];
	let mut allocated = 0;
	// Use sparse offsets to exercise each level without allocating a huge image.
	// Each expected delta includes the data block and newly allocated tables.
	for (lbn, delta) in [
		(0, 1),
		(single, 2),
		(single + 1, 1),
		(double, 3),
		(double + 1, 1),
		(double + n, 2),
		(triple, 4),
		(triple + 1, 1),
		(triple + n, 2),
		(triple + n * n, 3),
	] {
		assert_eq!(ufs.inode_write(inr, lbn * bs, &data).unwrap(), data.len());
		allocated += delta;
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, allocated * sectors);
		assert_eq!(ufs.superblock.cstotal.nbfree, 24 - allocated as i64);
		// Overwriting an existing block must not allocate or charge anything.
		assert_eq!(ufs.inode_write(inr, lbn * bs, &data).unwrap(), data.len());
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, allocated * sectors);
		assert_eq!(ufs.superblock.cstotal.nbfree, 24 - allocated as i64);
	}
	ufs.inode_truncate(inr, 0).unwrap();
	assert_eq!(ufs.read_inode(inr).unwrap().blocks, 0);
	assert_eq!(ufs.superblock.cstotal.nbfree, 24);
	let mut bitmap = [0u8; 32];
	ufs.file
		.read_at((cgo + cg.freeoff as usize) as u64, &mut bitmap)
		.unwrap();
	assert_eq!(&bitmap[..8], &[0; 8]);
	assert_eq!(&bitmap[8..], &[0xff; 24]);
}

#[cfg(test)]
#[test]
fn fragment_growth_relocation_and_reclamation() {
	use crate::ufs::testfs::{image, put_inode, superblock};

	let mut sb = superblock();
	let bs = sb.bsize as u64;
	let fs = sb.fsize as u64;
	let sectors = fs / STAT_BLKSIZE;
	let first = InodeNum::ROOT;
	let second = unsafe { InodeNum::new(3) };
	let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
	ino.nlink = 1;
	sb.cstotal.nbfree = 4;
	let mut img = image(&sb);
	put_inode(&mut img, first, &ino);
	put_inode(&mut img, second, &ino);
	let cgo = sb.cblkno as u64 * fs;
	let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), Config::little())
		.decode()
		.unwrap();
	cg.magic = CG_MAGIC;
	cg.ndblk = sb.fpg as u32;
	cg.cs.nbfree = 4;
	cg.freeoff = 1024;
	let bitmap_off = cgo + u64::from(cg.freeoff);
	let mut d = Decoder::new(Cursor::new(&mut img[..]), Config::little());
	d.encode_at(cgo, &cg).unwrap();
	for bno in [64u64, 72, 80, 88] {
		d.encode_at(bitmap_off + bno / 8, &0xffu8).unwrap();
	}
	// Stale on-disk contents must never become visible when files grow.
	img[(64 * fs) as usize..(96 * fs) as usize].fill(0xa5);
	let mut ufs = Ufs {
		profile:    Profile::Ufs2,
		ps5_table_fragment: None,
		ps5_pending: Default::default(),
		session:    Default::default(),
		pins:       Default::default(),
		file:       Decoder::new(
			BlockReader::new(Cursor::new(img), fs as usize, true),
			Config::little(),
		),
		superblock: sb,
	};

	let check = |ufs: &mut Ufs<Cursor<Vec<u8>>>, inr, blocks, bno| {
		let ino = ufs.read_inode(inr).unwrap();
		assert_eq!(ino.blocks, blocks * sectors);
		assert_eq!(
			ufs.inode_resolve_block(inr, &ino, 0)
				.unwrap()
				.unwrap()
				.get(),
			bno
		);
	};
	ufs.inode_write(first, 0, b"abc").unwrap();
	check(&mut ufs, first, 1, 64);
	assert_eq!(ufs.superblock.cstotal.nbfree, 3);
	assert_eq!(ufs.superblock.cstotal.nffree, 7);
	ufs.inode_write(first, fs, b"d").unwrap();
	check(&mut ufs, first, 2, 64);
	assert_eq!(ufs.superblock.cstotal.nffree, 6);
	ufs.inode_write(second, 0, b"neighbor").unwrap();
	check(&mut ufs, second, 1, 66);
	assert_eq!(ufs.superblock.cstotal.nffree, 5);

	// A neighbor prevents in-place growth, forcing relocation within a block.
	ufs.inode_write(first, 2 * fs, b"e").unwrap();
	check(&mut ufs, first, 3, 67);
	let mut expected = vec![0; (2 * fs + 1) as usize];
	expected[..3].copy_from_slice(b"abc");
	expected[fs as usize] = b'd';
	expected[(2 * fs) as usize] = b'e';
	let mut readback = vec![0; expected.len()];
	ufs.inode_read(first, 0, &mut readback).unwrap();
	assert_eq!(readback, expected);

	// Growth past the EOF block promotes it to an aligned full block.
	ufs.inode_truncate(first, bs + 1).unwrap();
	check(&mut ufs, first, 8, 72);
	let mut readback = vec![0xff; (bs + 1) as usize];
	expected.resize(readback.len(), 0);
	ufs.inode_read(first, 0, &mut readback).unwrap();
	assert_eq!(readback, expected);
	let mut neighbor = [0; 8];
	ufs.inode_read(second, 0, &mut neighbor).unwrap();
	assert_eq!(&neighbor, b"neighbor");

	// Shrinking a full direct block to a fragment releases its suffix.
	ufs.inode_truncate(first, 3).unwrap();
	check(&mut ufs, first, 1, 72);
	ufs.inode_truncate(first, fs).unwrap();
	let mut readback = vec![0xff; fs as usize];
	ufs.inode_read(first, 0, &mut readback).unwrap();
	assert_eq!(&readback[..3], b"abc");
	assert!(readback[3..].iter().all(|&v| v == 0));
	ufs.inode_truncate(first, 0).unwrap();
	ufs.inode_truncate(second, 0).unwrap();
	assert_eq!(ufs.read_inode(first).unwrap().blocks, 0);
	assert_eq!(ufs.read_inode(second).unwrap().blocks, 0);
	assert_eq!(ufs.superblock.cstotal.nbfree, 4);
	assert_eq!(ufs.superblock.cstotal.nffree, 0);
	let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
	assert_eq!(cg.cs.nbfree, 4);
	assert_eq!(cg.cs.nffree, 0);
	assert_eq!(cg.frsum, [0; MAXFRAG]);
	let mut bitmap = [0; 32];
	ufs.file.read_at(bitmap_off, &mut bitmap).unwrap();
	assert_eq!(&bitmap[..8], &[0; 8]);
	assert_eq!(&bitmap[8..12], &[0xff; 4]);
	assert_eq!(&bitmap[12..], &[0; 20]);
}

#[cfg(test)]
#[test]
fn unlink_reclaims_data_and_external_attributes() {
	use crate::ufs::testfs::{image, superblock};

	for config in [Config::little(), Config::big()] {
		let mut sb = superblock();
		let bs = sb.bsize as u64;
		let fs = sb.fsize as u64;
		let inr = unsafe { InodeNum::new(3) };
		let neighbor = unsafe { InodeNum::new(4) };
		let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
		ino.nlink = 1;
		ino.gen = 42;
		sb.cstotal.nbfree = 8;
		let cgo = sb.cblkno as u64 * fs;
		let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
			.decode()
			.unwrap();
		cg.magic = CG_MAGIC;
		cg.ndblk = sb.fpg as u32;
		cg.cs.nbfree = 8;
		cg.niblk = sb.ipg;
		cg.initediblk = sb.ipg;
		cg.iusedoff = 512;
		cg.freeoff = 1024;
		let bitmap_off = cgo + u64::from(cg.freeoff);
		let mut img = image(&sb);
		let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
		d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
		d.encode_at(cgo, &cg).unwrap();
		d.encode_at(cgo + u64::from(cg.iusedoff), &0x1fu8).unwrap();
		d.encode_at(sb.ino_to_fso(inr), &ino).unwrap();
		d.encode_at(sb.ino_to_fso(neighbor), &ino).unwrap();
		for bno in (64u64..128).step_by(8) {
			d.encode_at(bitmap_off + bno / 8, &0xffu8).unwrap();
		}
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(
				BlockReader::new(Cursor::new(img), fs as usize, true),
				config,
			),
			superblock: sb,
		};

		ufs.inode_write(inr, 0, b"first").unwrap();
		ufs.inode_write(neighbor, 0, b"neighbor").unwrap();
		// Promote the first file, then add a single-indirect data block.
		ufs.inode_write(inr, UFS_NDADDR as u64 * bs, b"indirect")
			.unwrap();
		ufs.xattr_set(
			inr,
			std::ffi::OsStr::new("user.test"),
			b"attribute",
			true,
			false,
		)
		.unwrap();

		ufs.inode_bump(inr).unwrap();
		let before = (ufs.superblock.cstotal.nbfree, ufs.superblock.cstotal.nffree);
		ufs.inode_free(inr).unwrap();
		assert_eq!(
			(ufs.superblock.cstotal.nbfree, ufs.superblock.cstotal.nffree),
			before
		);
		ufs.inode_free(inr).unwrap();
		assert_eq!(
			ufs.file
				.decode_at::<u32>(ufs.superblock.ino_to_fso(inr) + INODE_GEN_OFFSET as u64)
				.unwrap(),
			42
		);
		let mut actual = [0; 8];
		assert_eq!(ufs.inode_read(neighbor, 0, &mut actual).unwrap(), 8);
		assert_eq!(&actual, b"neighbor");
		assert_eq!(ufs.superblock.cstotal.nbfree, 7);
		assert_eq!(ufs.superblock.cstotal.nffree, 7);
		ufs.inode_free(neighbor).unwrap();
		assert_eq!(ufs.superblock.cstotal.nbfree, 8);
		assert_eq!(ufs.superblock.cstotal.nffree, 0);
		let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
		assert_eq!(cg.cs.nbfree, 8);
		assert_eq!(cg.cs.nffree, 0);
		assert_eq!(cg.frsum, [0; MAXFRAG]);
		let mut bitmap = [0; 32];
		ufs.file.read_at(bitmap_off, &mut bitmap).unwrap();
		assert_eq!(&bitmap[..8], &[0; 8]);
		assert_eq!(&bitmap[8..16], &[0xff; 8]);
		assert_eq!(&bitmap[16..], &[0; 16]);
	}
}

#[cfg(test)]
#[test]
fn truncate_sparse_indirect_boundaries() {
	use crate::ufs::testfs::{image, superblock};
	for config in [Config::little(), Config::big()] {
		let mut sb = superblock();
		let bs = sb.bsize as u64;
		let fs = sb.fsize as usize;
		let sectors = bs / STAT_BLKSIZE;
		let inr = InodeNum::ROOT;
		let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
		ino.nlink = 1;
		sb.cstotal.nbfree = 24;
		let mut img = image(&sb);

		let cgo = sb.cblkno as usize * fs;
		let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
			.decode()
			.unwrap();
		cg.magic = CG_MAGIC;
		cg.ndblk = sb.fpg as u32;
		cg.cs.nbfree = 24;
		cg.freeoff = 1024;
		let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
		d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
		d.encode_at(sb.ino_to_fso(inr), &ino).unwrap();
		d.encode_at(cgo as u64, &cg).unwrap();
		for bno in (64..256).step_by(8) {
			d.encode_at((cgo + cg.freeoff as usize + bno / 8) as u64, &0xffu8)
				.unwrap();
		}
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
			superblock: sb,
		};

		let (single, double, triple, _) = ufs.inode_data_zones();
		let n = bs / size_of::<u64>() as u64;
		let data = vec![0x5a; bs as usize];
		for lbn in [
			0,
			single,
			single + 1,
			double,
			double + 1,
			double + n,
			triple,
			triple + 1,
			triple + n,
			triple + n * n,
		] {
			ufs.inode_write(inr, lbn * bs, &data).unwrap();
		}
		// Include a cutoff in a missing subtree, exact boundaries, and a
		// partial indirect EOF. Counts include all surviving pointer tables.
		for (size, blocks) in [
			((triple + 2 * n) * bs, 17),
			((triple + n) * bs, 15),
			(triple * bs + 3, 14),
		] {
			ufs.inode_truncate(inr, size).unwrap();
			assert_eq!(ufs.read_inode(inr).unwrap().blocks, blocks * sectors);
			assert_eq!(ufs.superblock.cstotal.nbfree, 24 - blocks as i64);
		}
		ufs.inode_truncate(inr, (triple + 1) * bs).unwrap();
		let mut actual = vec![0xff; bs as usize];
		assert_eq!(
			ufs.inode_read(inr, triple * bs, &mut actual).unwrap(),
			actual.len()
		);
		assert_eq!(&actual[..3], &[0x5a; 3]);
		assert!(actual[3..].iter().all(|&v| v == 0));
		for (lbn, blocks) in [
			(triple, 10),
			(double + n, 8),
			(double + 1, 7),
			(double, 4),
			(single + 1, 3),
			(single, 1),
			(0, 0),
		] {
			ufs.inode_truncate(inr, lbn * bs).unwrap();
			assert_eq!(ufs.read_inode(inr).unwrap().blocks, blocks * sectors);
			assert_eq!(ufs.superblock.cstotal.nbfree, 24 - blocks as i64);
		}
		// A sparse file with only a triple-indirect tree can shrink into
		// an absent double-indirect root without reading physical block 0.
		ufs.inode_write(inr, triple * bs, &data).unwrap();
		ufs.inode_truncate(inr, (double + 1) * bs).unwrap();
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, 0);
		ufs.inode_truncate(inr, 0).unwrap();
		let mut bitmap = [0u8; 32];
		ufs.file
			.read_at((cgo + cg.freeoff as usize) as u64, &mut bitmap)
			.unwrap();
		assert_eq!(&bitmap[..8], &[0; 8]);
		assert_eq!(&bitmap[8..], &[0xff; 24]);
		assert_eq!(ufs.superblock.cstotal.nbfree, 24);
	}
}

#[cfg(test)]
#[test]
fn sparse_growth_and_hole_writes_preserve_zeroes() {
	use crate::ufs::testfs::{image, superblock};
	for config in [Config::little(), Config::big()] {
		let mut sb = superblock();
		let bs = sb.bsize as u64;
		let fs = sb.fsize as usize;
		let sectors = bs / STAT_BLKSIZE;
		let inr = InodeNum::ROOT;
		let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
		ino.nlink = 1;
		sb.cstotal.nbfree = 24;
		let mut img = image(&sb);

		let cgo = sb.cblkno as usize * fs;
		let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
			.decode()
			.unwrap();
		cg.magic = CG_MAGIC;
		cg.ndblk = sb.fpg as u32;
		cg.cs.nbfree = 24;
		cg.freeoff = 1024;
		let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
		d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
		d.encode_at(sb.ino_to_fso(inr), &ino).unwrap();
		d.encode_at(cgo as u64, &cg).unwrap();
		for bno in (64..256).step_by(8) {
			d.encode_at((cgo + cg.freeoff as usize + bno / 8) as u64, &0xffu8)
				.unwrap();
		}
		// Fill free data with nonzero bytes to catch accidental disclosure.
		img[64 * fs..].fill(0xa5);
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
			superblock: sb,
		};

		let (single, double, triple, limit) = ufs.inode_data_zones();

		// Growing an empty file all the way to its addressable limit
		// must allocate no data or pointer blocks.
		let max = limit * bs;
		ufs.inode_truncate(inr, max).unwrap();
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, 0);
		assert_eq!(ufs.superblock.cstotal.nbfree, 24);
		let mut hole = [0xff; 32];
		assert_eq!(ufs.inode_read(inr, max - 32, &mut hole).unwrap(), 32);
		assert_eq!(hole, [0; 32]);
		assert_eq!(
			ufs.inode_write(inr, max, b"x").unwrap_err().raw_os_error(),
			Some(libc::EFBIG)
		);
		assert_eq!(
			ufs.inode_truncate(inr, max + 1).unwrap_err().raw_os_error(),
			Some(libc::EFBIG)
		);
		assert_eq!(
			ufs.inode_write(inr, u64::MAX, b"x")
				.unwrap_err()
				.raw_os_error(),
			Some(libc::EFBIG)
		);
		assert_eq!(ufs.inode_write(inr, u64::MAX, b"").unwrap(), 0);
		assert_eq!(ufs.read_inode(inr).unwrap().size, max);
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, 0);
		ufs.inode_truncate(inr, 0).unwrap();

		// Partial writes into holes on either side of addressing boundaries.
		// Check exact allocations, including any new indirect tables.
		for (lbn, count) in [(0, 1), (single, 3), (double, 6), (triple, 10)] {
			ufs.inode_write(inr, lbn * bs + 11, b"abc").unwrap();
			// Direct EOF initially occupies only one fragment, and becomes
			// a full block on the next sparse write.
			let expected = if lbn == 0 {
				fs as u64 / STAT_BLKSIZE
			} else {
				count * sectors
			};
			assert_eq!(ufs.read_inode(inr).unwrap().blocks, expected);
			let mut actual = [0xff; 14];
			assert_eq!(ufs.inode_read(inr, lbn * bs, &mut actual).unwrap(), 14);
			assert_eq!(&actual[..11], &[0; 11]);
			assert_eq!(&actual[11..], b"abc");
		}
		let ino = ufs.read_inode(inr).unwrap();
		let eof = ufs
			.inode_resolve_block(inr, &ino, triple)
			.unwrap()
			.unwrap()
			.get();
		// Simulate a native image containing stale bytes past an indirect EOF.
		ufs.file
			.write_at(eof * fs as u64 + 14, &vec![0xa5; bs as usize - 14])
			.unwrap();
		ufs.inode_truncate(inr, (triple + 2) * bs).unwrap();
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, 10 * sectors);
		let mut actual = vec![0xff; (2 * bs) as usize];
		assert_eq!(
			ufs.inode_read(inr, triple * bs, &mut actual).unwrap(),
			actual.len()
		);
		assert_eq!(&actual[..11], &[0; 11]);
		assert_eq!(&actual[11..14], b"abc");
		assert!(actual[14..].iter().all(|&v| v == 0));

		// A write spanning a block boundary allocates only the touched blocks.
		ufs.inode_write(inr, 3 * bs - 2, b"abcd").unwrap();
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, 12 * sectors);
		let mut actual = [0xff; 8];
		ufs.inode_read(inr, 3 * bs - 4, &mut actual).unwrap();
		assert_eq!(&actual, b"\0\0abcd\0\0");
		assert_eq!(ufs.superblock.cstotal.nbfree, 12);
		assert_eq!(ufs.superblock.cstotal.nffree, 0);
		ufs.inode_truncate(inr, 0).unwrap();
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, 0);
		assert_eq!(ufs.superblock.cstotal.nbfree, 24);
		assert_eq!(ufs.superblock.cstotal.nffree, 0);
	}
}

#[cfg(test)]
mod lazy_inode_tests {
	use super::*;
	use crate::ufs::testfs::{image, superblock};

	fn fixture(config: Config) -> (Ufs<Cursor<Vec<u8>>>, u64, u64, u64) {
		let mut sb = superblock();
		let fs = sb.fsize as u64;
		let bs = sb.bsize as u64;
		sb.ipg = 384;
		sb.dblkno = 64;
		sb.cstotal.nifree = 256;
		let cgo = sb.cblkno as u64 * fs;
		let table = sb.iblkno as u64 * fs;
		let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
			.decode()
			.unwrap();
		cg.magic = CG_MAGIC;
		cg.ndblk = sb.fpg as u32;
		cg.niblk = sb.ipg;
		cg.initediblk = sb.inopb;
		cg.cs.nifree = 256;
		cg.iusedoff = 512;
		cg.freeoff = 1024;
		let bitmap = cgo + u64::from(cg.iusedoff);
		let mut img = image(&sb);
		// The first table is initialized. Both subsequent tables contain
		// arbitrary nonzero data, and the following data fragment is a guard.
		img[table as usize..(table + bs) as usize].fill(0x5a);
		img[(table + bs) as usize..(table + 3 * bs + 8) as usize].fill(0xa5);
		let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
		d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
		d.encode_at(cgo, &cg).unwrap();
		d.write_at(bitmap, &[0xff; 16]).unwrap();
		(
			Ufs {
				profile:    Profile::Ufs2,
				ps5_table_fragment: None,
				ps5_pending: Default::default(),
				session:    Default::default(),
				pins:       Default::default(),
				file:       Decoder::new(
					BlockReader::new(Cursor::new(img), fs as usize, true),
					config,
				),
				superblock: sb,
			},
			cgo,
			table,
			bitmap,
		)
	}

	#[test]
	fn lazy_initialization_preserves_neighbors_and_advances_watermark() {
		for config in [Config::little(), Config::big()] {
			let (mut ufs, cgo, table, bitmap) = fixture(config);
			let bs = ufs.superblock.bsize as u64;
			for expected in 128..=256 {
				let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
				let inr = ufs.inode_alloc(&mut ino).unwrap();
				assert_eq!(inr.get(), expected);
				let disk = ufs.read_inode(inr).unwrap();
				assert_eq!(disk.nlink, 1);
				assert_ne!(disk.gen, 0);
				let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
				assert_eq!(cg.initediblk, if expected < 256 { 256 } else { 384 });
				assert_eq!(cg.cs.nifree, 383 - expected as i32);
				assert_eq!(ufs.superblock.cstotal.nifree, i64::from(cg.cs.nifree));
				if expected == 128 {
					// Unallocated records in the initialized block have no
					// stale fields, and their generation is nonzero.
					let off = table + bs + UFS_INOSZ as u64;
					let mut record = [0u8; UFS_INOSZ];
					ufs.file.read_at(off, &mut record).unwrap();
					assert_ne!(
						ufs.file
							.decode_at::<u32>(off + INODE_GEN_OFFSET as u64)
							.unwrap(),
						0
					);
					record[INODE_GEN_OFFSET..INODE_GEN_OFFSET + 4].fill(0);
					assert!(record.iter().all(|&b| b == 0));
					let mut guard = [0u8; 8];
					ufs.file.read_at(table + 2 * bs, &mut guard).unwrap();
					assert_eq!(guard, [0xa5; 8]);
				}
			}
			let mut original = vec![0u8; bs as usize];
			ufs.file.read_at(table, &mut original).unwrap();
			assert!(original.iter().all(|&b| b == 0x5a));
			let mut guard = [0u8; 8];
			ufs.file.read_at(table + 3 * bs, &mut guard).unwrap();
			assert_eq!(guard, [0xa5; 8]);
			let mut bits = [0u8; 48];
			ufs.file.read_at(bitmap, &mut bits).unwrap();
			assert_eq!(&bits[..32], &[0xff; 32]);
			assert_eq!(bits[32], 1);
			assert_eq!(&bits[33..], &[0; 15]);
		}
	}

	#[test]
	fn lazy_initialization_rejects_allocated_records_and_invalid_watermark() {
		for config in [Config::little(), Config::big()] {
			let (mut ufs, cgo, table, bitmap) = fixture(config);
			let bs = ufs.superblock.bsize as u64;
			let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
			ufs.file.encode_at(bitmap + 16, &2u8).unwrap();
			assert_eq!(
				ufs.inode_alloc(&mut ino).unwrap_err().raw_os_error(),
				Some(libc::EIO)
			);
			let mut cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
			assert_eq!(cg.initediblk, 128);
			assert_eq!(cg.cs.nifree, 256);
			assert_eq!(ufs.file.decode_at::<u8>(bitmap + 16).unwrap(), 2);
			ufs.file.encode_at(bitmap + 16, &0u8).unwrap();
			cg.initediblk = 129;
			ufs.file.encode_at(cgo, &cg).unwrap();
			assert_eq!(
				ufs.inode_alloc(&mut ino).unwrap_err().raw_os_error(),
				Some(libc::EIO)
			);
			assert_eq!(ufs.superblock.cstotal.nifree, 256);
			assert_eq!(ufs.file.decode_at::<u8>(bitmap + 16).unwrap(), 0);
			let mut data = vec![0u8; bs as usize];
			ufs.file.read_at(table + bs, &mut data).unwrap();
			assert!(data.iter().all(|&b| b == 0xa5));
		}
	}
	#[test]
	fn inode_reuse_preserves_generation_and_clears_record() {
		for config in [Config::little(), Config::big()] {
			let (mut ufs, cgo, table, bitmap) = fixture(config);
			let bs = ufs.superblock.bsize as u64;
			let mut ino = Inode::new(InodeType::RegularFile, 0o644, 17, 23, bs as u32);
			let inr = ufs.inode_alloc(&mut ino).unwrap();
			let first = ino.gen;
			let off = table + bs;
			ufs.inode_bump(inr).unwrap();
			ufs.inode_free(inr).unwrap();
			assert_eq!(ufs.read_inode(inr).unwrap().nlink, 1);
			assert_eq!(ufs.read_inode(inr).unwrap().gen, first);
			assert_eq!(ufs.superblock.cstotal.nifree, 255);
			ufs.inode_free(inr).unwrap();
			let mut record = [0u8; UFS_INOSZ];
			ufs.file.read_at(off, &mut record).unwrap();
			assert_eq!(
				ufs.file
					.decode_at::<u32>(off + INODE_GEN_OFFSET as u64)
					.unwrap(),
				first
			);
			record[INODE_GEN_OFFSET..INODE_GEN_OFFSET + 4].fill(0);
			assert!(record.iter().all(|&b| b == 0));
			assert_eq!(ufs.file.decode_at::<u8>(bitmap + 16).unwrap(), 0);
			assert!(ufs.inode_free(inr).is_err());
			assert_eq!(ufs.superblock.cstotal.nifree, 256);
			let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
			assert_eq!(cg.cs.nifree, 256);
			assert_eq!(cg.initediblk, 256);

			let mut next = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
			assert_eq!(ufs.inode_alloc(&mut next).unwrap(), inr);
			assert_eq!(next.gen, first + 1);
			next.gen = u32::MAX;
			ufs.write_inode(inr, &next).unwrap();
			ufs.inode_free(inr).unwrap();
			let mut wrapped = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
			assert_eq!(ufs.inode_alloc(&mut wrapped).unwrap(), inr);
			assert_eq!(wrapped.gen, 1);
		}
	}

	#[test]
	fn inode_reclaim_rejects_inconsistent_link_or_bitmap_state() {
		for config in [Config::little(), Config::big()] {
			let (mut ufs, cgo, _, bitmap) = fixture(config);
			let bs = ufs.superblock.bsize as u64;
			let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
			let inr = ufs.inode_alloc(&mut ino).unwrap();
			ufs.file.encode_at(bitmap + 16, &0u8).unwrap();
			assert_eq!(
				ufs.inode_free(inr).unwrap_err().raw_os_error(),
				Some(libc::EIO)
			);
			assert_eq!(ufs.read_inode(inr).unwrap().nlink, 1);
			ufs.file.encode_at(bitmap + 16, &1u8).unwrap();
			ino.nlink = 0;
			ufs.write_inode(inr, &ino).unwrap();
			assert_eq!(
				ufs.inode_free(inr).unwrap_err().raw_os_error(),
				Some(libc::EIO)
			);
			assert_eq!(ufs.read_inode(inr).unwrap().nlink, 0);
			assert_eq!(ufs.file.decode_at::<u8>(bitmap + 16).unwrap(), 1);
			assert_eq!(ufs.superblock.cstotal.nifree, 255);
			let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
			assert_eq!(cg.cs.nifree, 255);
		}
	}
	#[test]
	fn unlinked_pinned_inode_survives_until_last_reference() {
		for config in [Config::little(), Config::big()] {
			let (mut ufs, _, _, _) = fixture(config);
			let bs = ufs.superblock.bsize as u32;
			let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs);
			let inr = ufs.inode_alloc(&mut ino).unwrap();
			ufs.inode_pin(inr, 2);
			ufs.inode_free(inr).unwrap();
			assert_eq!(ufs.read_inode(inr).unwrap().nlink, 0);
			assert_eq!(ufs.superblock.cstotal.nifree, 255);
			let mut other = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs);
			assert_ne!(ufs.inode_alloc(&mut other).unwrap(), inr);
			ufs.inode_unpin(inr, 1).unwrap();
			assert_eq!(ufs.read_inode(inr).unwrap().gen, ino.gen);
			ufs.inode_unpin(inr, 1).unwrap();
			assert!(ufs.read_inode(inr).is_err());
			assert_eq!(ufs.superblock.cstotal.nifree, 255);
			let mut reuse = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs);
			assert_eq!(ufs.inode_alloc(&mut reuse).unwrap(), inr);
			assert_ne!(reuse.gen, ino.gen);
		}
	}
}

#[cfg(test)]
#[test]
fn cylinder_group_summary_follows_allocator() {
	use crate::ufs::testfs::{image, superblock};
	for config in [Config::little(), Config::big()] {
		let mut sb = superblock();
		let fs = sb.fsize as u64;
		let bs = sb.bsize as u64;
		sb.csaddr = sb.dblkno as i64;
		sb.cssize = sb.fsize;
		sb.cstotal.nbfree = 4;
		sb.cstotal.nifree = 253;
		let cga = sb.cblkno as u64 * fs;
		let summary = sb.csaddr as u64 * fs;
		let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
			.decode()
			.unwrap();
		cg.magic = CG_MAGIC;
		cg.ndblk = sb.fpg as u32;
		cg.niblk = sb.ipg;
		cg.initediblk = sb.ipg;
		cg.iusedoff = 512;
		cg.freeoff = 1024;
		cg.cs.nbfree = 4;
		cg.cs.nifree = 253;
		let mut img = image(&sb);
		let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
		d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
		d.encode_at(cga, &cg).unwrap();
		d.encode_at(cga + u64::from(cg.iusedoff), &7u8).unwrap();
		for bno in [64u64, 72, 80, 88] {
			d.encode_at(cga + u64::from(cg.freeoff) + bno / 8, &0xffu8)
				.unwrap();
		}
		d.write_at(summary, &vec![0xa5; fs as usize]).unwrap();
		d.encode_at(summary, &cg.cs).unwrap();
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(
				BlockReader::new(Cursor::new(img), fs as usize, true),
				config,
			),
			superblock: sb,
		};
		let check = |ufs: &mut Ufs<Cursor<Vec<u8>>>, blocks, frags, inodes| {
			let cg: CylGroup = ufs.file.decode_at(cga).unwrap();
			let sum: Csum = ufs.file.decode_at(summary).unwrap();
			assert_eq!(
				(sum.nbfree, sum.nffree, sum.nifree),
				(blocks, frags, inodes)
			);
			assert_eq!(
				(cg.cs.nbfree, cg.cs.nffree, cg.cs.nifree),
				(blocks, frags, inodes)
			);
			assert_eq!(ufs.superblock.cstotal.nbfree, i64::from(blocks));
			assert_eq!(ufs.superblock.cstotal.nffree, i64::from(frags));
			assert_eq!(ufs.superblock.cstotal.nifree, i64::from(inodes));
			let mut guard = [0u8; 16];
			ufs.file.read_at(summary + 16, &mut guard).unwrap();
			assert_eq!(guard, [0xa5; 16]);
		};
		let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
		let inr = ufs.inode_alloc(&mut ino).unwrap();
		check(&mut ufs, 4, 0, 252);
		ufs.inode_write(inr, 0, b"x").unwrap();
		check(&mut ufs, 3, 7, 252);
		ufs.inode_write(inr, fs, b"y").unwrap();
		check(&mut ufs, 3, 6, 252);
		ufs.inode_truncate(inr, 1).unwrap();
		check(&mut ufs, 3, 7, 252);
		ufs.inode_free(inr).unwrap();
		check(&mut ufs, 4, 0, 253);
		let check_dirs = |ufs: &mut Ufs<Cursor<Vec<u8>>>, expected: i32| {
			let cg: CylGroup = ufs.file.decode_at(cga).unwrap();
			let sum: Csum = ufs.file.decode_at(summary).unwrap();
			assert_eq!(cg.cs.ndir, expected);
			assert_eq!(sum.ndir, expected);
			assert_eq!(ufs.superblock.cstotal.ndir, i64::from(expected));
			let disk: Superblock = ufs.file.decode_at(SBLOCK_UFS2 as u64).unwrap();
			assert_eq!(disk.cstotal.ndir, i64::from(expected));
		};
		let mut dir = Inode::new(InodeType::Directory, 0o755, 0, 0, bs as u32);
		let dinr = ufs.inode_alloc(&mut dir).unwrap();
		check_dirs(&mut ufs, 1);
		ufs.inode_bump(dinr).unwrap();
		ufs.inode_pin(dinr, 1);
		ufs.inode_free(dinr).unwrap();
		check_dirs(&mut ufs, 1);
		ufs.inode_free(dinr).unwrap();
		check_dirs(&mut ufs, 1);
		ufs.inode_unpin(dinr, 1).unwrap();
		check_dirs(&mut ufs, 0);
		check(&mut ufs, 4, 0, 253);
		let mut dir = Inode::new(InodeType::Directory, 0o755, 0, 0, bs as u32);
		let dinr = ufs.inode_alloc(&mut dir).unwrap();
		check_dirs(&mut ufs, 1);
		// Corrupt the global count: reject reclamation before clearing inode.
		ufs.superblock.cstotal.ndir = 0;
		assert_eq!(
			ufs.inode_free(dinr).unwrap_err().raw_os_error(),
			Some(libc::EIO)
		);
		assert_eq!(ufs.read_inode(dinr).unwrap().nlink, 1);
		ufs.superblock.cstotal.ndir = 1;
		ufs.inode_free(dinr).unwrap();
		check_dirs(&mut ufs, 0);
		assert!(ufs.cg_summary_addr(1).is_err());
		ufs.superblock.cssize = 1;
		assert!(ufs.cg_summary_addr(0).is_err());
	}
}

#[cfg(test)]
#[test]
fn detached_indirect_allocation_rolls_back_on_enospc() {
	use crate::ufs::testfs::{image, superblock};
	for config in [Config::little(), Config::big()] {
		for available in 0..=5i32 {
			let mut sb = superblock();
			let bs = sb.bsize as u64;
			let fs = sb.fsize as usize;
			let n = bs / size_of::<u64>() as u64;
			let triple = UFS_NDADDR as u64 + n + n * n;
			let inr = InodeNum::ROOT;
			let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
			ino.nlink = 1;
			// Presize the sparse file; whole-write EOF rollback belongs to #28.
			ino.size = (triple + n * n + 1) * bs;
			sb.cstotal.nbfree = i64::from(available);
			let mut img = image(&sb);
			let cgo = sb.cblkno as u64 * fs as u64;
			let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
				.decode()
				.unwrap();
			cg.magic = CG_MAGIC;
			cg.ndblk = sb.fpg as u32;
			cg.cs.nbfree = available;
			cg.freeoff = 1024;
			let bitmap_off = cgo + u64::from(cg.freeoff);
			let mut original = [0u8; 32];
			original[8..8 + available as usize].fill(0xff);
			let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
			d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
			d.encode_at(sb.ino_to_fso(inr), &ino).unwrap();
			d.encode_at(cgo, &cg).unwrap();
			d.write_at(bitmap_off, &original).unwrap();
			let mut ufs = Ufs {
				profile:    Profile::Ufs2,
				ps5_table_fragment: None,
				ps5_pending: Default::default(),
				session:    Default::default(),
				pins:       Default::default(),
				file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
				superblock: sb,
			};
			if available < 4 {
				assert_eq!(
					ufs.inode_write(inr, triple * bs, b"x")
						.unwrap_err()
						.raw_os_error(),
					Some(libc::ENOSPC)
				);
				let disk = ufs.read_inode(inr).unwrap();
				assert_eq!(disk.blocks, 0);
				assert!(ufs
					.inode_resolve_block(inr, &disk, triple)
					.unwrap()
					.is_none());
			} else {
				ufs.inode_write(inr, triple * bs, b"x").unwrap();
				let disk = ufs.read_inode(inr).unwrap();
				assert_eq!(disk.blocks, 4 * bs / STAT_BLKSIZE);
				assert_eq!(ufs.superblock.cstotal.nbfree, i64::from(available - 4));
				// A second branch shares the existing root, but requires
				// two new tables plus data. The old branch must survive.
				let other = triple + n * n;
				let mut before = [0u8; 32];
				ufs.file.read_at(bitmap_off, &mut before).unwrap();
				assert_eq!(
					ufs.inode_write(inr, other * bs, b"y")
						.unwrap_err()
						.raw_os_error(),
					Some(libc::ENOSPC)
				);
				let disk = ufs.read_inode(inr).unwrap();
				assert_eq!(disk.blocks, 4 * bs / STAT_BLKSIZE);
				assert!(ufs
					.inode_resolve_block(inr, &disk, other)
					.unwrap()
					.is_none());
				let mut after = [0u8; 32];
				ufs.file.read_at(bitmap_off, &mut after).unwrap();
				assert_eq!(before, after);
				let mut byte = [0];
				ufs.inode_read(inr, triple * bs, &mut byte).unwrap();
				assert_eq!(byte, *b"x");
				ufs.inode_truncate(inr, 0).unwrap();
			}
			let mut bitmap = [0u8; 32];
			ufs.file.read_at(bitmap_off, &mut bitmap).unwrap();
			assert_eq!(bitmap, original);
			assert_eq!(ufs.superblock.cstotal.nbfree, i64::from(available));
			let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
			assert_eq!(cg.cs.nbfree, available);
			assert_eq!(cg.cs.nffree, 0);
			assert_eq!(cg.frsum, [0; MAXFRAG]);
			assert!(ufs.assert_rw().is_ok());
		}
	}
}

#[cfg(test)]
#[test]
fn enospc_preserves_eof_and_reports_completed_prefix() {
	use crate::ufs::testfs::{image, superblock};
	for config in [Config::little(), Config::big()] {
		let mut sb = superblock();
		let bs = sb.bsize as u64;
		let fs = sb.fsize as usize;
		let inr = InodeNum::ROOT;
		let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
		ino.nlink = 1;
		sb.cstotal.nbfree = 1;
		let cgo = sb.cblkno as u64 * fs as u64;
		let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
			.decode()
			.unwrap();
		cg.magic = CG_MAGIC;
		cg.ndblk = sb.fpg as u32;
		cg.cs.nbfree = 1;
		cg.freeoff = 1024;
		let mut img = image(&sb);
		let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
		d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
		d.encode_at(sb.ino_to_fso(inr), &ino).unwrap();
		d.encode_at(cgo, &cg).unwrap();
		d.encode_at(cgo + 1032, &0xffu8).unwrap();
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
			superblock: sb,
		};
		let single = UFS_NDADDR as u64 * bs;
		assert_eq!(
			ufs.inode_write(inr, single, b"x")
				.unwrap_err()
				.raw_os_error(),
			Some(libc::ENOSPC)
		);
		assert_eq!(ufs.read_inode(inr).unwrap().size, 0);
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, 0);
		assert_eq!(ufs.superblock.cstotal.nbfree, 1);
		let data = vec![0x5a; bs as usize * 2];
		assert_eq!(ufs.inode_write(inr, 0, &data).unwrap(), bs as usize);
		assert_eq!(ufs.read_inode(inr).unwrap().size, bs);
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, bs / STAT_BLKSIZE);
		assert_eq!(ufs.superblock.cstotal.nbfree, 0);
		assert_eq!(
			ufs.inode_write(inr, bs * 2, b"x")
				.unwrap_err()
				.raw_os_error(),
			Some(libc::ENOSPC)
		);
		assert_eq!(ufs.read_inode(inr).unwrap().size, bs);
		let mut actual = vec![0; bs as usize];
		ufs.inode_read(inr, 0, &mut actual).unwrap();
		assert_eq!(actual, data[..bs as usize]);
		ufs.inode_truncate(inr, 0).unwrap();
		assert_eq!(ufs.superblock.cstotal.nbfree, 1);
	}
}

#[cfg(test)]
#[test]
fn indirect_entry_update_preserves_table_neighbors() {
	use crate::ufs::testfs::{image, superblock};
	for config in [Config::little(), Config::big()] {
		let sb = superblock();
		let fs = sb.fsize as usize;
		let n = sb.nindir as usize;
		let mut img = image(&sb);
		let bno = 64;
		let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
		d.write_at(bno * fs as u64, &vec![0xa5; sb.bsize as usize])
			.unwrap();
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
			superblock: sb,
		};
		let before = ufs.file.inner().write_epoch();
		let slot = n / 2;
		ufs.write_pblock_entry(bno, slot, 80).unwrap();
		assert_eq!(ufs.file.inner().write_epoch() - before, 1);
		assert_eq!(ufs.read_pblock_entry(bno, slot).unwrap(), 80);
		assert_eq!(
			ufs.read_pblock_entry(bno, slot - 1).unwrap(),
			0xa5a5_a5a5_a5a5_a5a5
		);
		assert_eq!(
			ufs.read_pblock_entry(bno, slot + 1).unwrap(),
			0xa5a5_a5a5_a5a5_a5a5
		);
		assert!(ufs.read_pblock_entry(bno, n).is_err());
		assert!(ufs.write_pblock_entry(0, slot, 80).is_err());
	}
}
