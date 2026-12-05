//! Sony UFS2 allocation extension, observed on a PS5 extended-storage image.
//! Explicit experimental PS5 mounts eagerly reconstruct accounting for
//! mutated groups at durability checkpoints. The PS5 profile
//! protects the hidden inode and its validated extent. Standard UFS2 is unchanged.

use super::*;
use crate::err;

const TABLE_INODE: u32 = 3;
const HEADER_SIZE: usize = 12;
const RECORD_SIZE: usize = 52;
const REGION_BLOCKS: usize = 2048;
const REGION_COUNT: usize = 26;
const REGION_MASK: u32 = (1 << REGION_COUNT) - 1;

fn word(bytes: &[u8], offset: usize) -> u32 {
	u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

// Observed geometry: one bitmap byte per 64 KiB block. Ignore the
// incomplete final block. The last region can be shorter than 2048 blocks.
// Region zero is omitted from the partial map in the examined image.
// Unknown upper bits are deliberately not interpreted.
fn region_maps(bitmap: &[u8]) -> (u32, u32) {
	let mut free = 0;
	let mut partial = 0;
	for (region, blocks) in bitmap.chunks(REGION_BLOCKS).enumerate() {
		if blocks.iter().all(|&b| b == 0xff) {
			free |= 1 << region;
		} else if region != 0 && blocks.iter().any(|&b| b != 0) {
			partial |= 1 << region;
		}
	}
	(free, partial)
}

fn table_records(bytes: &[u8], ncg: u32, marker: u64) -> IoResult<&[u8]> {
	let len = (ncg as usize)
		.checked_mul(RECORD_SIZE)
		.ok_or_else(|| err!(EIO))?;
	let end = HEADER_SIZE.checked_add(len).ok_or_else(|| err!(EIO))?;
	if bytes.len() < end || word(bytes, 4) as usize != len || u64::from(word(bytes, 8)) != marker {
		return Err(err!(EIO));
	}
	Ok(&bytes[HEADER_SIZE..end])
}

// Eager policy: recompute affected groups, not the native deferred index.
// Preserve unknown fields and flag bits. The final CG's counter window
// uses the short first-region candidate; masks retain fixed coordinates.
// Region zero counts physical free space, including CG0's root/summary
// fragments (native initialization can leave a residual there).
fn eager_record(record: &mut [u8], bitmap: &[u8], ndblk: u32) -> IoResult<()> {
	let full = (ndblk / 8) as usize;
	let remainder = (ndblk % 8) as usize;
	if record.len() != RECORD_SIZE ||
		bitmap.len() != full + usize::from(remainder != 0) ||
		full > REGION_BLOCKS * REGION_COUNT
	{
		return Err(err!(EIO));
	}
	let first = if full == 0 { 0 } else {
		let short = full % REGION_BLOCKS;
		if short == 0 { REGION_BLOCKS } else { short }
	};
	let mut nb = 0u32;
	let mut nf = 0u32;
	let mut hist = [0u32; 8];
	for &bits in &bitmap[..first] {
		if bits == 0xff {
			nb += 1;
		} else {
			nf += bits.count_ones();
			let mut run = 0usize;
			for bit in 0..=8 {
				if bit < 8 && bits & (1 << bit) != 0 {
					run += 1;
				} else if run != 0 {
					hist[run] += 1;
					run = 0;
				}
			}
		}
	}
	// The final incomplete block cannot be advertised as a full block.
	// Native captures place its free fragments in NF; H0 is still opaque.
	if remainder != 0 {
		let valid = ((1u16 << remainder) - 1) as u8;
		nf += (bitmap[full] & valid).count_ones();
	}
	let (free, partial) = region_maps(&bitmap[..full]);
	// NB needs 12 bits to encode 2048; preserve all other captured bits.
	let nb_flags = word(record, 4) & !0xfff;
	let free_flags = word(record, 0x2c) & !REGION_MASK;
	let part_flags = word(record, 0x30) & !REGION_MASK;
	let mut put = |offset: usize, value: u32| {
		record[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
	};
	put(4, nb_flags | nb);
	put(8, nf);
	// H0 and W0 have not been decoded: retain them verbatim.
	for (n, &value) in hist.iter().enumerate().skip(1) {
		put(0x0c + n * 4, value);
	}
	put(0x2c, free_flags | free);
	put(0x30, part_flags | partial);
	Ok(())
}

// Native rollover is unknown; avoid zero, which is rejected by the
// observed extension signature. This is an explicit experimental policy.
fn advance_marker(marker: u32, events: u64) -> u32 {
	let cycle = u64::from(u32::MAX);
	((u64::from(marker) - 1 + events % cycle) % cycle + 1) as u32
}

impl<R: Backend> Ufs<R> {
	/// Exactly one event per changed physical bitmap block (including
	/// fragments and allocator rollback); bulk allocation supplies a count.
	/// Call only after successful bitmap/CG accounting writes.
	pub(super) fn ps5_note_bitmap(&mut self, group: u64, events: u64) -> IoResult<()> {
		if self.profile != Profile::Ps5 {
			return Ok(());
		}
		if self.ps5_table_fragment.is_none() ||
			group >= u64::from(self.superblock.ncg) || events == 0
		{
			self.fail_write_session();
			return Err(err!(EIO));
		}
		let pending = self.ps5_pending.entry(group as u32).or_default();
		*pending = pending.checked_add(events).ok_or_else(|| err!(EIO))?;
		Ok(())
	}

	/// Commit only after the ordinary ordered epoch is drained. The mount
	/// remains dirty throughout: the standard bitmap, table and primary SB
	/// cannot be made atomic by a fence. Any failed checkpoint poisons the
	/// write session and prevents a clean marker.
	pub(super) fn ps5_flush_accounting(&mut self) -> IoResult<()> {
		if self.ps5_pending.is_empty() {
			return Ok(());
		}
		let result = self.ps5_flush_accounting_inner();
		if result.is_err() {
			self.fail_write_session();
		} else {
			self.ps5_pending.clear();
		}
		result
	}

	fn ps5_flush_accounting_inner(&mut self) -> IoResult<()> {
		self.assert_rw()?;
		let fragment = self.ps5_table_fragment.ok_or_else(|| err!(EIO))?;
		let offset = fragment.checked_mul(self.superblock.fsize as u64)
			.ok_or_else(|| err!(EIO))?;
		let marker = self.ps5_extension_marker()?.ok_or_else(|| err!(EIO))?;
		let mut table = vec![0u8; 65536];
		self.file.read_at(offset, &mut table)?;
		table_records(&table, self.superblock.ncg, marker)?;
		let mut events = 0u64;
		let groups: Vec<_> = self.ps5_pending.iter().map(|(&i, &n)| (i, n)).collect();
		for &(idx, n) in &groups {
			events = events.checked_add(n).ok_or_else(|| err!(EIO))?;
			let cgo = self.cg_addr(u64::from(idx));
			let cg: CylGroup = self.file.decode_at(cgo)?;
			let nfrags = u64::from(cg.ndblk);
			let fpg = self.superblock.fpg as u64;
			let len = nfrags.div_ceil(8);
			if cg.magic != CG_MAGIC || cg.cgx != idx || nfrags > fpg ||
				nfrags > (self.superblock.size as u64).saturating_sub(u64::from(idx) * fpg) ||
				u64::from(cg.freeoff) + len > self.superblock.bsize as u64
			{
				return Err(err!(EIO));
			}
			let mut bitmap = vec![0; len as usize];
			self.file.read_at(cgo + u64::from(cg.freeoff), &mut bitmap)?;
			if u64::from(idx) == fragment / fpg &&
				bitmap.get(((fragment % fpg) / 8) as usize).copied() != Some(0)
			{
				return Err(err!(EIO));
			}
			let start = HEADER_SIZE + idx as usize * RECORD_SIZE;
			eager_record(&mut table[start..start + RECORD_SIZE], &bitmap, cg.ndblk)?;
		}
		let next = advance_marker(marker as u32, events);
		table[8..12].copy_from_slice(&next.to_le_bytes());

		// Encode the in-memory superblock, patch only the raw marker bytes,
		// and decode them back so subsequent normal SB writes cannot restore
		// the old marker. No assumption about FreeBSD field names is needed.
		let config = self.file.config();
		let mut sb_bytes = [0u8; 1376];
		Decoder::new(Cursor::new(&mut sb_bytes[..]), config).encode(&self.superblock)?;
		if word(&sb_bytes, 0x290) != marker as u32 ||
			word(&sb_bytes, 0x294) != 0 || word(&sb_bytes, 0x298) != 2 ||
			word(&sb_bytes, 0x29c) != 0 || word(&sb_bytes, 0x2a0) != 3
		{
			return Err(err!(EIO));
		}
		sb_bytes[0x290..0x294].copy_from_slice(&next.to_le_bytes());
		let new_sb: Superblock = Decoder::new(Cursor::new(&sb_bytes[..]), config).decode()?;

		// Standard metadata and pointers first, then the derived table,
		// then its matching primary marker (with the ordinary SB checksum).
		// An interrupted checkpoint is detectable by fs_clean or a mismatch.
		self.ordering_barrier()?;
		self.file.write_extent_at(offset, &table)?;
		self.ordering_barrier()?;
		self.superblock = new_sb;
		self.persist_superblock()?;
		self.ordering_barrier()?;
		let mut readback = vec![0; table.len()];
		self.file.read_at(offset, &mut readback)?;
		if readback != table || self.ps5_extension_marker()? != Some(u64::from(next)) {
			return Err(err!(EIO));
		}
		log::debug!("Sony eager checkpoint: {} CGs, {events} events, marker {marker}->{next}", groups.len());
		Ok(())
	}


	pub(super) fn ps5_check_ordinary_inode(&self, inr: InodeNum) -> IoResult<()> {
		if self.profile == Profile::Ps5 && inr.get() == TABLE_INODE {
			return Err(err!(EPERM));
		}
		Ok(())
	}

	// Recognize the observed Sony marker combination, not inode number
	// alone. These are raw little-endian superblock fields, not FreeBSD
	// semantic fields. Do not normalize or overwrite them.
	pub(super) fn ps5_extension_marker(&mut self) -> IoResult<Option<u64>> {
		let sb = &self.superblock;
		if !matches!(self.file.config(), Config::Little(_)) ||
			sb.bsize != 65536 ||
			sb.fsize != 8192 ||
			sb.frag != 8 ||
			sb.fpg != (REGION_COUNT * REGION_BLOCKS * 8) as i32
		{
			return Ok(None);
		}
		let off = SBLOCK_UFS2 as u64;
		let marker: u64 = self.file.decode_at(off + 0x290)?;
		let second: u64 = self.file.decode_at(off + 0x298)?;
		// The upper half contains additional Sony metadata (0x00140000
		// in the S0 capture), not part of the inode-number marker.
		let third: u32 = self.file.decode_at(off + 0x2a0)?;
		Ok(
			(marker != 0 && marker <= u64::from(u32::MAX) && second == 2 && third == 3)
				.then_some(marker),
		)
	}

	/// Inspect the observed Sony allocation table without changing disk data.
	/// A successful inspection is not a certification of writable compatibility.
	pub fn inspect_ps5_extension(&mut self) -> IoResult<()> {
		let marker = self.ps5_extension_marker()?.ok_or_else(|| {
			log::error!("unrecognized PS5 UFS2 extension signature or geometry");
			err!(EOPNOTSUPP)
		})?;
		// SAFETY: the observed extension uses inode number 3.
		let inr = unsafe { InodeNum::new(TABLE_INODE) };
		let ino = self.read_inode_raw(inr)?;
		let InodeData::Blocks(blocks) = &ino.data else {
			return Err(err!(EIO));
		};
		if ino.kind() != InodeType::RegularFile ||
			ino.mode & 0o777 != 0 ||
			ino.nlink != 1 ||
			ino.size != 65536 ||
			blocks.direct[0] <= 0 ||
			blocks.direct[1..].iter().any(|&n| n != 0) ||
			blocks.indirect.iter().any(|&n| n != 0)
		{
			log::error!("PS5 inode 3 does not match the observed allocation table layout");
			return Err(err!(EIO));
		}
		let table_bno = blocks.direct[0] as u64;
		if !table_bno.is_multiple_of(8) {
			return Err(err!(EIO));
		}
		self.check_standard_data_extent(table_bno, 8)?;
		let mut table = vec![0; ino.size as usize];
		self.file.read_at(table_bno * self.superblock.fsize as u64, &mut table)?;
		let records = table_records(&table, self.superblock.ncg, marker)?;
		let trailing = HEADER_SIZE + records.len();
		log::warn!("PS5 allocation table: inode 3, fragment {table_bno}, {} records; header word0={}, marker={marker}, padding={} bytes (nonzero={})",
			self.superblock.ncg, word(&table, 0), table.len() - trailing,
			table[trailing..].iter().filter(|&&b| b != 0).count());
		let mut free_matches = 0usize;
		let mut partial_matches = 0usize;
		let mut unknown_upper = 0usize;
		let mut excluded_free = 0u64;
		let mut excluded_blocks = 0u64;
		let mut impossible_free = 0u64;
		let fpg = self.superblock.fpg as u64;
		let table_group = table_bno / fpg;
		let local_table = (table_bno % fpg) / 8;
		for (idx, record) in records.chunks(RECORD_SIZE).enumerate() {
			let cgo = self.cg_addr(idx as u64);
			let cg: CylGroup = self.file.decode_at(cgo)?;
			let ndblk = u64::from(cg.ndblk);
			if cg.magic != CG_MAGIC ||
				cg.cgx as usize != idx ||
				ndblk > fpg ||
				ndblk > (self.superblock.size as u64).saturating_sub(idx as u64 * fpg) ||
				u64::from(cg.freeoff) + ndblk.div_ceil(8) > self.superblock.bsize as u64
			{
				return Err(err!(EIO));
			}
			let mut bitmap = vec![0; (ndblk / 8) as usize];
			self.file
				.read_at(cgo + u64::from(cg.freeoff), &mut bitmap)?;
			if idx == 0 {
				let mut inode_byte = [0];
				if cg.iusedoff >= cg.freeoff {
					return Err(err!(EIO));
				}
				self.file
					.read_at(cgo + u64::from(cg.iusedoff), &mut inode_byte)?;
				if inode_byte[0] & (1 << TABLE_INODE) == 0 {
					return Err(err!(EIO));
				}
			}
			if idx as u64 == table_group && bitmap.get(local_table as usize).copied() != Some(0) {
				log::error!("PS5 allocation table block is not fully allocated");
				return Err(err!(EIO));
			}
			let (free, partial) = region_maps(&bitmap);
			let disk_free = word(record, 0x2c);
			let disk_partial = word(record, 0x30);
			let excluded = free & !disk_free & REGION_MASK;
			excluded_free += u64::from(excluded.count_ones());
			for (region, blocks) in bitmap.chunks(REGION_BLOCKS).enumerate() {
				if excluded & (1 << region) != 0 {
					excluded_blocks += blocks.len() as u64;
				}
			}
			impossible_free += u64::from((disk_free & REGION_MASK & !free).count_ones());
			free_matches += usize::from(free == disk_free & REGION_MASK);
			partial_matches += usize::from(partial == disk_partial & REGION_MASK);
			unknown_upper += usize::from(
				disk_free & !REGION_MASK != 0x8000_0000 ||
					disk_partial & !REGION_MASK != 0x8000_0000,
			);
			if free != disk_free & REGION_MASK || partial != disk_partial & REGION_MASK {
				log::warn!("PS5 CG{idx}: region maps differ: stored {disk_free:#010x}/{disk_partial:#010x}, reconstructed {free:#010x}/{partial:#010x}");
			}
		}
		log::warn!("PS5 allocation audit: free map {free_matches}/{}, partial map {partial_matches}/{}, unexpected upper bits in {unknown_upper} groups; unknown fields preserved; inspection only",
			self.superblock.ncg, self.superblock.ncg);
		log::warn!("PS5 allocation eligibility: {excluded_free} bitmap-free regions excluded ({excluded_blocks} full blocks), {impossible_free} advertised-free regions not bitmap-free; mask is advisory");
		// Install only after the inode, table header and allocated bitmap bits
		// have all been validated. Never infer this extent from a fixed address.
		if self.profile == Profile::Ps5 {
			self.ps5_table_fragment = Some(table_bno);
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	// Minimal synthetic image for integration of the actual allocator and
	// accounting checkpoint. This deliberately bypasses mount inspection;
	// mount-time recognition/protection is covered separately.
	fn checkpoint_fixture() -> (Ufs<Cursor<Vec<u8>>>, u64) {
		let mut sb = super::super::testfs::superblock();
		sb.bsize = 65536;
		sb.fsize = 8192;
		sb.fpg = (REGION_COUNT * REGION_BLOCKS * 8) as i32;
		sb.size = 2048;
		sb.cstotal.nbfree = 1;
		let config = Config::little();
		let mut bytes = [0u8; 1376];
		Decoder::new(Cursor::new(&mut bytes[..]), config).encode(&sb).unwrap();
		bytes[0x290..0x294].copy_from_slice(&100u32.to_le_bytes());
		bytes[0x298..0x29c].copy_from_slice(&2u32.to_le_bytes());
		bytes[0x2a0..0x2a4].copy_from_slice(&3u32.to_le_bytes());
		bytes[0x2a4..0x2a8].copy_from_slice(&0x140000u32.to_le_bytes());
		let sb: Superblock = Decoder::new(Cursor::new(&bytes[..]), config).decode().unwrap();
		let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config).decode().unwrap();
		cg.magic = CG_MAGIC;
		cg.ndblk = 2048;
		cg.freeoff = 1024;
		cg.cs.nbfree = 1;
		cg.rotor = 1024;
		let cgo = sb.cblkno as u64 * sb.fsize as u64;
		let table = 880 * sb.fsize as u64;
		let mut image = vec![0u8; sb.size as usize * sb.fsize as usize];
		let mut d = Decoder::new(Cursor::new(&mut image[..]), config);
		d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
		d.encode_at(cgo, &cg).unwrap();
		d.encode_at(cgo + u64::from(cg.freeoff) + 128, &0xffu8).unwrap();
		let mut raw = vec![0x5a; 65536];
		raw[4..8].copy_from_slice(&(RECORD_SIZE as u32).to_le_bytes());
		raw[8..12].copy_from_slice(&100u32.to_le_bytes());
		raw[HEADER_SIZE + 4..HEADER_SIZE + 8].copy_from_slice(&0x80000001u32.to_le_bytes());
		d.write_at(table, &raw).unwrap();
		(Ufs {
			profile: Profile::Ps5,
			ps5_table_fragment: Some(880),
			ps5_pending: Default::default(),
			session: Default::default(),
			pins: Default::default(),
			file: Decoder::new(BlockReader::new(Cursor::new(image), 8192, true), config),
			superblock: sb,
		}, table)
	}

	#[test]
	fn allocator_checkpoint_synchronizes_markers_and_preserves_tail() {
		let (mut fs, offset) = checkpoint_fixture();
		let mut original = vec![0; 65536];
		fs.file.read_at(offset, &mut original).unwrap();
		let block = fs.blk_alloc_full().unwrap();
		assert_eq!(block.get(), 1024);
		assert_eq!(fs.ps5_pending.get(&0), Some(&1));
		assert_eq!(fs.ps5_extension_marker().unwrap(), Some(100));
		fs.commit_pending().unwrap();
		let mut allocated = vec![0; 65536];
		fs.file.read_at(offset, &mut allocated).unwrap();
		assert_eq!(word(&allocated, 8), 101);
		assert_eq!(fs.ps5_extension_marker().unwrap(), Some(101));
		assert_eq!(word(&allocated, HEADER_SIZE + 4), 0x80000000);
		assert_eq!(&allocated[..8], &original[..8]);
		assert_eq!(&allocated[HEADER_SIZE..HEADER_SIZE + 4], &original[HEADER_SIZE..HEADER_SIZE + 4]);
		assert_eq!(&allocated[HEADER_SIZE + 12..HEADER_SIZE + 16], &original[HEADER_SIZE + 12..HEADER_SIZE + 16]);
		assert_eq!(&allocated[HEADER_SIZE + RECORD_SIZE..], &original[HEADER_SIZE + RECORD_SIZE..]);
		assert!(fs.ps5_pending.is_empty());
		fs.blk_free(block.get(), 65536).unwrap();
		fs.commit_pending().unwrap();
		let mut released = vec![0; 65536];
		fs.file.read_at(offset, &mut released).unwrap();
		assert_eq!(word(&released, 8), 102);
		assert_eq!(fs.ps5_extension_marker().unwrap(), Some(102));
		assert_eq!(word(&released, HEADER_SIZE + 4), 0x80000001);
		assert_eq!(&released[HEADER_SIZE + RECORD_SIZE..], &original[HEADER_SIZE + RECORD_SIZE..]);
		fs.commit_pending().unwrap();
		assert_eq!(fs.ps5_extension_marker().unwrap(), Some(102));
		let companion: u32 = fs.file.decode_at(SBLOCK_UFS2 as u64 + 0x2a4).unwrap();
		assert_eq!(companion, 0x140000);
	}

	#[test]
	fn marker_mismatch_poisoned_before_checkpoint_write() {
		let (mut fs, offset) = checkpoint_fixture();
		fs.blk_alloc_full().unwrap();
		fs.file.encode_at(offset + 8, &99u32).unwrap();
		assert!(fs.commit_pending().is_err());
		assert_eq!(fs.session.get(), WriteSession::Failed);
		assert_eq!(fs.ps5_pending.get(&0), Some(&1));
		assert!(fs.commit_pending().is_err());
	}

	#[test]
	fn eager_record_preserves_unknowns_and_reclaims_regions() {
		let mut rec = [0u8; RECORD_SIZE];
		rec[0..4].copy_from_slice(&0x12345678u32.to_le_bytes());
		rec[4..8].copy_from_slice(&0x90000000u32.to_le_bytes());
		rec[12..16].copy_from_slice(&0x11223344u32.to_le_bytes());
		rec[0x2c..0x30].copy_from_slice(&0xc0000000u32.to_le_bytes());
		rec[0x30..0x34].copy_from_slice(&0x84000000u32.to_le_bytes());
		let mut map = vec![0xff; REGION_BLOCKS * 3];
		map[0] = 0;
		map[1] = 0b01101100;
		map[REGION_BLOCKS + 5] = 0;
		eager_record(&mut rec, &map, (map.len()*8) as u32).unwrap();
		assert_eq!(word(&rec, 0), 0x12345678);
		assert_eq!(word(&rec, 4), 0x900007fe);
		assert_eq!(word(&rec, 8), 4);
		assert_eq!(word(&rec, 12), 0x11223344);
		assert_eq!(word(&rec, 0x14), 2);
		assert_eq!(word(&rec, 0x2c), 0xc0000004);
		assert_eq!(word(&rec, 0x30), 0x84000002);
		map[REGION_BLOCKS + 5] = 0xff;
		eager_record(&mut rec, &map, (map.len()*8) as u32).unwrap();
		assert_eq!(word(&rec, 0x2c), 0xc0000006);
		assert_eq!(word(&rec, 0x30), 0x84000000);
	}

	#[test]
	fn eager_short_first_counter_and_fixed_masks() {
		let mut rec = [0u8; RECORD_SIZE];
		rec[12..16].copy_from_slice(&1u32.to_le_bytes());
		let mut map = vec![0xff; REGION_BLOCKS + 192 + 1];
		map[..106].fill(0);
		// Only 3 trailing bits are valid; upper padding must not count.
		map[REGION_BLOCKS + 192] = 0xf7;
		let ndblk = ((map.len()-1)*8+3) as u32;
		eager_record(&mut rec, &map, ndblk).unwrap();
		assert_eq!(word(&rec, 4), 86);
		assert_eq!(word(&rec, 8), 3);
		assert_eq!(word(&rec, 12), 1);
		assert_eq!(word(&rec, 0x2c), 2);
		assert_eq!(word(&rec, 0x30), 0);
	}

	#[test]
	fn eager_exact_multiple_and_nonzero_wrap() {
		let mut rec = [0u8; RECORD_SIZE];
		let map = vec![0xff; REGION_BLOCKS];
		eager_record(&mut rec, &map, (map.len()*8) as u32).unwrap();
		assert_eq!(word(&rec, 4), 2048);
		assert_eq!(word(&rec, 0x2c), 1);
		assert_eq!(advance_marker(123, 0), 123);
		assert_eq!(advance_marker(u32::MAX, 1), 1);
		assert_eq!(advance_marker(u32::MAX-1, 3), 2);
	}


	#[test]
	fn ps5_region_maps_ignore_reserved_partial_region_zero() {
		let mut bitmap = vec![0; REGION_BLOCKS * 4 + 20];
		bitmap[5] = 0xff;
		bitmap[REGION_BLOCKS..2 * REGION_BLOCKS].fill(0xff);
		bitmap[2 * REGION_BLOCKS + 5] = 0x01;
		bitmap[4 * REGION_BLOCKS..].fill(0xff);
		assert_eq!(region_maps(&bitmap), (0b10010, 0b00100));
	}

	#[test]
	fn ps5_table_header_validates_size_and_marker() {
		let mut bytes = vec![0; 65536];
		bytes[4..8].copy_from_slice(&(1147u32 * 52).to_le_bytes());
		bytes[8..12].copy_from_slice(&23547003u32.to_le_bytes());
		assert_eq!(table_records(&bytes, 1147, 23547003).unwrap().len(), 59644);
		assert!(table_records(&bytes, 1146, 23547003).is_err());
		assert!(table_records(&bytes, 1147, 1).is_err());
		assert!(table_records(&bytes[..12], 1147, 23547003).is_err());
	}
}
