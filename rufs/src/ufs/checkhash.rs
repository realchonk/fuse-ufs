// FreeBSD ffs_calc_sbhash, ffs_update_dinode_ckhash, ffs_bufwrite:
// CRC32C over the raw disk bytes with the stored hash treated as zero.
use super::*;
use crate::err;

pub(super) const FS_METACKHASH: i32 = 0x200;
pub(super) const CK_SUPERBLOCK: u32 = 1;
pub(super) const CK_CYLGRP: u32 = 2;
pub(super) const CK_INODE: u32 = 4;
pub(super) const CK_SUPPORTED: u32 = CK_SUPERBLOCK | CK_CYLGRP | CK_INODE;

pub(super) const SB_HASH_OFFSET: usize = 1304;
pub(super) const CG_HASH_OFFSET: usize = 132;
pub(super) const INODE_HASH_OFFSET: usize = 244;

const fn crc32c_table() -> [u32; 256] {
	let mut table = [0; 256];
	let mut i = 0;
	while i < 256 {
		let mut crc = i as u32;
		let mut j = 0;
		while j < 8 {
			crc = (crc >> 1) ^ if crc & 1 != 0 { 0x82f6_3b78 } else { 0 };
			j += 1;
		}
		table[i] = crc;
		i += 1;
	}
	table
}

const TABLE: [u32; 256] = crc32c_table();

fn crc32c(bytes: &[u8], zero: std::ops::Range<usize>) -> u32 {
	// FreeBSD calculate_crc32c(~0, ...) does not complement the result.
	let mut crc = u32::MAX;
	for (i, &byte) in bytes.iter().enumerate() {
		let byte = if zero.contains(&i) { 0 } else { byte };
		crc = (crc >> 8) ^ TABLE[((crc as u8) ^ byte) as usize];
	}
	crc
}

pub(super) fn hash(bytes: &[u8], offset: usize) -> IoResult<u32> {
	if offset.checked_add(4).is_none_or(|end| end > bytes.len()) {
		return Err(err!(EIO));
	}
	Ok(crc32c(bytes, offset..offset + 4))
}

pub(super) fn verify(bytes: &[u8], offset: usize, stored: u32) -> IoResult<()> {
	if hash(bytes, offset)? != stored {
		log::error!("UFS2 metadata checksum mismatch (offset {offset})");
		return Err(err!(EIO));
	}
	Ok(())
}

pub(super) fn install(bytes: &mut [u8], offset: usize, config: Config) -> IoResult<u32> {
	let value = hash(bytes, offset)?;
	let raw = if matches!(config, Config::Little(_)) {
		value.to_le_bytes()
	} else {
		value.to_be_bytes()
	};
	bytes[offset..offset + 4].copy_from_slice(&raw);
	Ok(value)
}

impl<R: Backend> Ufs<R> {
	pub(super) fn checksummed(&self, mask: u32) -> bool {
		self.superblock.flags & FS_METACKHASH != 0 && self.superblock.metackhash & mask != 0
	}

	pub(super) fn verify_superblock_hash(&mut self, addr: u64, sb: &Superblock) -> IoResult<()> {
		if sb.flags & FS_METACKHASH != 0 && sb.metackhash & CK_SUPERBLOCK != 0 {
			let len = usize::try_from(sb.sbsize).map_err(|_| err!(EIO))?;
			if !(1376..=SBLOCKSIZE).contains(&len) {
				return Err(err!(EIO));
			}
			let mut bytes = vec![0; len];
			self.file.read_at(addr, &mut bytes)?;
			verify(&bytes, SB_HASH_OFFSET, sb.ckhash)?;
		}
		Ok(())
	}

	fn cg_hash_len(&self) -> IoResult<usize> {
		let len = usize::try_from(self.superblock.cgsize).map_err(|_| err!(EIO))?;
		if len < CG_HASH_OFFSET + 4 || len > self.superblock.bsize as usize {
			return Err(err!(EIO));
		}
		Ok(len)
	}

	pub(super) fn verify_cg_hash(&mut self, idx: u64, cg: &CylGroup) -> IoResult<()> {
		if self.checksummed(CK_CYLGRP) {
			let mut bytes = vec![0; self.cg_hash_len()?];
			self.file.read_at(self.cg_addr(idx), &mut bytes)?;
			verify(&bytes, CG_HASH_OFFSET, cg.ckhash)?;
		}
		Ok(())
	}

	// CG maps and headers share the same checksum. Call after changing
	// any bitmap/summary bytes, before publishing the new CG header.
	pub(super) fn write_cg_header(&mut self, idx: u64, cg: &CylGroup) -> IoResult<()> {
		let addr = self.cg_addr(idx);
		if !self.checksummed(CK_CYLGRP) {
			return self.file.encode_at(addr, cg);
		}
		let mut bytes = vec![0; self.cg_hash_len()?];
		self.file.read_at(addr, &mut bytes)?;
		let config = self.file.config();
		Decoder::new(Cursor::new(&mut bytes[..]), config).encode(cg)?;
		install(&mut bytes, CG_HASH_OFFSET, config)?;
		self.file.write_at(addr, &bytes)
	}
}

#[cfg(test)]
mod t {
	use super::*;

	#[test]
	fn crc32c_native_seed_and_hash_field() {
		assert_eq!(crc32c(b"123456789", 0..0), 0x1cf9_6d7c);
		for config in [Config::little(), Config::big()] {
			let mut bytes = [0xa5; 64];
			let sum = install(&mut bytes, 8, config).unwrap();
			let stored: u32 = Decoder::new(Cursor::new(&bytes[..]), config)
				.decode_at(8)
				.unwrap();
			assert_eq!(stored, sum);
			verify(&bytes, 8, stored).unwrap();
			bytes[63] ^= 1;
			assert!(verify(&bytes, 8, stored).is_err());
		}
	}
}
