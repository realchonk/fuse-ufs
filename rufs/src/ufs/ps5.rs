//! Sony UFS2 allocation extension, observed on a PS5 extended-storage image.
//! Inspection is read-only; explicit experimental PS5 mounts may write
//! standard UFS2 metadata without updating the Sony table. Standard UFS2
//! inode 3 is not reserved.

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

impl<R: Backend> Ufs<R> {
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
		let ino = self.read_inode(inr)?;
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
		self.check_data_extent(table_bno, 8)?;
		let mut table = vec![0; ino.size as usize];
		if self.inode_read(inr, 0, &mut table)? != table.len() {
			return Err(err!(EIO));
		}
		let records = table_records(&table, self.superblock.ncg, marker)?;
		let trailing = HEADER_SIZE + records.len();
		log::warn!("PS5 allocation table: inode 3, fragment {table_bno}, {} records; header word0={}, marker={marker}, padding={} bytes (nonzero={})",
			self.superblock.ncg, word(&table, 0), table.len() - trailing,
			table[trailing..].iter().filter(|&&b| b != 0).count());
		let mut free_matches = 0usize;
		let mut partial_matches = 0usize;
		let mut unknown_upper = 0usize;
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
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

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
