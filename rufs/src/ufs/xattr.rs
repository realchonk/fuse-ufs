use super::*;
use crate::{err, InodeNum};

// A native UFS2 extended attribute record. Keep the original namespace byte
// so rewriting user attributes does not discard unknown native attributes.
#[derive(Debug, PartialEq, Eq)]
struct Attribute {
	namespace: u8,
	name: Vec<u8>,
	value: Vec<u8>,
}

fn decode_attributes(area: &[u8], config: Config) -> IoResult<Vec<Attribute>> {
	let mut attrs = Vec::new();
	let mut offset = 0;
	while offset < area.len() {
		let tail = &area[offset..];
		if tail.len() >= 4 && tail[..4] == [0; 4] && tail.iter().all(|&b| b == 0) {
			break;
		}
		let hdr: ExtattrHeader = Decoder::new(Cursor::new(tail), config).decode()?;
		let len = hdr.len as usize;
		let namesz = hdr.namelen as usize;
		let value_start = (7 + namesz).next_multiple_of(8);
		let pad = hdr.contentpadlen as usize;
		if namesz == 0
			|| namesz > UFS_EXTATTR_MAXNAMELEN
			|| len % 8 != 0
			|| len > tail.len()
			|| pad >= 8
			|| len < value_start + pad
		{
			return Err(err!(EIO));
		}
		let name = tail[7..7 + namesz].to_vec();
		if name.contains(&0)
			|| attrs
				.iter()
				.any(|a: &Attribute| a.namespace == hdr.namespace && a.name == name)
		{
			return Err(err!(EIO));
		}
		attrs.push(Attribute {
			namespace: hdr.namespace,
			name,
			value: tail[value_start..len - pad].to_vec(),
		});
		offset += len;
	}
	Ok(attrs)
}

fn encode_attributes(attrs: &[Attribute], config: Config, limit: usize) -> IoResult<Vec<u8>> {
	let mut area = Vec::new();
	for a in attrs {
		let header = (7 + a.name.len()).next_multiple_of(8);
		let pad = (8 - a.value.len() % 8) % 8;
		let len = header
			.checked_add(a.value.len())
			.and_then(|n| n.checked_add(pad))
			.ok_or_else(|| err!(E2BIG))?;
		if len > limit - area.len() || a.name.is_empty() || a.name.len() > UFS_EXTATTR_MAXNAMELEN {
			return Err(err!(E2BIG));
		}
		let mut record = vec![0u8; len];
		let mut d = Decoder::new(Cursor::new(&mut record[..]), config);
		d.encode(&(len as u32))?;
		d.write(&[a.namespace, pad as u8, a.name.len() as u8])?;
		d.write(&a.name)?;
		record[header..header + a.value.len()].copy_from_slice(&a.value);
		area.extend_from_slice(&record);
	}
	Ok(area)
}

fn user_name(name: &OsStr) -> IoResult<&[u8]> {
	let name = name
		.as_encoded_bytes()
		.strip_prefix(b"user.")
		.ok_or_else(|| err!(EOPNOTSUPP))?;
	if name.is_empty() || name.len() > UFS_EXTATTR_MAXNAMELEN || name.contains(&0) {
		return Err(err!(EINVAL));
	}
	Ok(name)
}

impl<R: Backend> Ufs<R> {
	fn iter_xattr<T>(
		&mut self,
		inr: InodeNum,
		ino: &Inode,
		mut f: impl FnMut(&ExtattrHeader, &[u8], &[u8]) -> Option<T>,
	) -> IoResult<Option<T>> {
		for a in self.xattr_records(inr, ino)? {
			let hdr = ExtattrHeader {
				len: ((7 + a.name.len()).next_multiple_of(8) + a.value.len().next_multiple_of(8))
					as u32,
				namespace: a.namespace,
				contentpadlen: ((8 - a.value.len() % 8) % 8) as u8,
				namelen: a.name.len() as u8,
			};
			if let Some(x) = f(&hdr, &a.name, &a.value) {
				return Ok(Some(x));
			}
		}
		Ok(None)
	}

	fn read_xattr<T>(
		&mut self,
		inr: InodeNum,
		ino: &Inode,
		xname: &[u8],
		mut f: impl FnMut(&ExtattrHeader, &[u8]) -> T,
	) -> IoResult<T> {
		self.iter_xattr(inr, ino, |hdr, n, data| {
			let ns = hdr.namespace()?;
			if xname == ns.with_name(n) {
				Some(f(hdr, data))
			} else {
				None
			}
		})
		.and_then(|r| r.ok_or(IoError::from_raw_os_error(crate::ENOATTR)))
	}

	/// Get the byte length of the NUL-separated extended attribute name list.
	pub fn xattr_list_len(&mut self, inr: InodeNum) -> IoResult<u32> {
		Ok(self.xattr_list(inr)?.len() as u32)
	}

	/// Get the list of extended attribyte names.
	/// Each entry follows the following format:
	/// `"namespace.name\0"`
	pub fn xattr_list(&mut self, inr: InodeNum) -> IoResult<Vec<u8>> {
		let ino = self.read_inode(inr)?;
		let mut data = Vec::new();
		self.iter_xattr(inr, &ino, |hdr, name, _data| {
			let ns = hdr.namespace()?;
			data.extend(ns.with_name(name));
			data.push(0);
			None::<()>
		})?;
		Ok(data)
	}

	/// Get the size of an extended attribute.
	pub fn xattr_len(&mut self, inr: InodeNum, name: &OsStr) -> IoResult<u32> {
		let ino = self.read_inode(inr)?;
		let len = self.read_xattr(inr, &ino, name.as_encoded_bytes(), |_hdr, data| data.len())?;
		Ok(len as u32)
	}

	/// Read the value of an extended attribute.
	pub fn xattr_read(&mut self, inr: InodeNum, name: &OsStr) -> IoResult<Vec<u8>> {
		let ino = self.read_inode(inr)?;
		let data = self.read_xattr(inr, &ino, name.as_encoded_bytes(), |_hdr, data| data.into())?;
		Ok(data)
	}

	// Validate the external extents before reading or releasing them. UFS2
	// permits a fragment-sized final block in its two direct EA pointers.
	fn xattr_extents(&self, inr: InodeNum, ino: &Inode) -> IoResult<Vec<(u64, u64)>> {
		let bs = self.superblock.bsize as u64;
		let fs = self.superblock.fsize as u64;
		let frag = self.superblock.frag as u64;
		let mut remaining = ino.extsize as u64;
		let mut out: Vec<(u64, u64)> = Vec::new();
		if remaining > bs * UFS_NXADDR as u64 {
			return Err(err!(EIO));
		}
		for &ptr in &ino.extb {
			if remaining == 0 {
				if ptr != 0 {
					return Err(err!(EIO));
				}
				continue;
			}
			let n = remaining.min(bs);
			let count = n.div_ceil(fs);
			if ptr <= 0 || ptr as u64 % frag + count > frag {
				return Err(err!(EIO));
			}
			let bno = self.check_blkno(inr, ptr as u64, count)?;
			if out
				.iter()
				.any(|&(start, size)| bno < start + size / fs && start < bno + count)
			{
				return Err(err!(EIO));
			}
			out.push((bno, count * fs));
			remaining -= n;
		}
		Ok(out)
	}

	fn xattr_records(&mut self, inr: InodeNum, ino: &Inode) -> IoResult<Vec<Attribute>> {
		let fs = self.superblock.fsize as u64;
		let extents = self.xattr_extents(inr, ino)?;
		let mut area = vec![0u8; ino.extsize as usize];
		let mut offset = 0;
		for (bno, size) in extents {
			let n = (size as usize).min(area.len() - offset);
			self.file.read_at(bno * fs, &mut area[offset..offset + n])?;
			offset += n;
		}
		decode_attributes(&area, self.file.config())
	}

	// Allocate new storage before switching the inode to it. Retain existing
	// native attributes. Never write a length-prefixed serialized Vec to disk.
	fn xattr_replace(
		&mut self,
		inr: InodeNum,
		mut ino: Inode,
		attrs: &[Attribute],
	) -> IoResult<()> {
		let bs = self.superblock.bsize as usize;
		let fs = self.superblock.fsize as u64;
		let area = encode_attributes(attrs, self.file.config(), UFS_NXADDR * bs)?;
		let old = self.xattr_extents(inr, &ino)?;
		let old_sectors = old.iter().map(|&(_, n)| n / 512).sum::<u64>();
		let new_sectors = (area.len() as u64).div_ceil(fs) * fs / 512;
		let blocks = ino
			.blocks
			.checked_sub(old_sectors)
			.and_then(|n| n.checked_add(new_sectors))
			.ok_or_else(|| err!(EIO))?;
		let mut allocated = Vec::new();
		for chunk in area.chunks(bs) {
			let size = (chunk.len() as u64).div_ceil(fs) * fs;
			let bno = match self.blk_alloc_extent(size) {
				Ok(bno) => bno.get(),
				Err(e) => {
					// The inode still points at the old area. Undo completed allocations.
					if e.raw_os_error() == Some(libc::ENOSPC) {
						for (b, n) in allocated {
							self.blk_free(b, n)?;
						}
					}
					return Err(e);
				}
			};
			allocated.push((bno, size));
			let mut data = vec![0u8; size as usize];
			data[..chunk.len()].copy_from_slice(chunk);
			self.file.write_at(bno * fs, &data)?;
		}
		ino.extsize = area.len() as u32;
		ino.extb = [0; UFS_NXADDR];
		for (i, &(bno, _)) in allocated.iter().enumerate() {
			ino.extb[i] = bno as i64;
		}
		ino.blocks = blocks;
		ino.set_ctime(std::time::SystemTime::now());
		self.write_inode(inr, &ino)?;
		for (bno, size) in old {
			self.blk_free(bno, size)?;
		}
		Ok(())
	}

	/// Set or replace a native user extended attribute. Linux ACL/system
	/// namespaces require separate policy and format translation.
	pub fn xattr_set(
		&mut self,
		inr: InodeNum,
		name: &OsStr,
		value: &[u8],
		create: bool,
		replace: bool,
	) -> IoResult<()> {
		self.assert_rw()?;
		let name = user_name(name)?;
		if create && replace {
			return Err(err!(EINVAL));
		}
		let ino = self.read_inode(inr)?;
		if !matches!(ino.kind(), InodeType::RegularFile | InodeType::Directory) {
			return Err(err!(EOPNOTSUPP));
		}
		let mut attrs = self.xattr_records(inr, &ino)?;
		let found = attrs
			.iter()
			.position(|a| a.namespace == 1 && a.name == name);
		match found {
			Some(_) if create => return Err(err!(EEXIST)),
			None if replace => return Err(IoError::from_raw_os_error(crate::ENOATTR)),
			Some(i) => attrs[i].value = value.to_vec(),
			None => attrs.push(Attribute {
				namespace: 1,
				name: name.to_vec(),
				value: value.to_vec(),
			}),
		}
		self.xattr_replace(inr, ino, &attrs)
	}

	pub fn xattr_remove(&mut self, inr: InodeNum, name: &OsStr) -> IoResult<()> {
		self.assert_rw()?;
		let name = user_name(name)?;
		let ino = self.read_inode(inr)?;
		if !matches!(ino.kind(), InodeType::RegularFile | InodeType::Directory) {
			return Err(err!(EOPNOTSUPP));
		}
		let mut attrs = self.xattr_records(inr, &ino)?;
		let i = attrs
			.iter()
			.position(|a| a.namespace == 1 && a.name == name)
			.ok_or_else(|| IoError::from_raw_os_error(crate::ENOATTR))?;
		attrs.remove(i);
		self.xattr_replace(inr, ino, &attrs)
	}

	pub(super) fn xattr_free_extents(&mut self, inr: InodeNum, ino: &Inode) -> IoResult<()> {
		for (bno, size) in self.xattr_extents(inr, ino)? {
			self.blk_free(bno, size)?;
		}
		Ok(())
	}
}

#[cfg(test)]
mod t {
	use super::*;
	use crate::ufs::testfs::*;

	/// List the extended attributes of a file whose 8192-byte extattr area
	/// starts at fragment `bno`. Fails with the errno.
	fn list(bno: UfsDaddr) -> Result<Vec<u8>, Option<i32>> {
		let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, 32768);
		ino.extsize = 8192;
		ino.extb[0] = bno;
		let mut img = image(&superblock());
		put_inode(&mut img, InodeNum::ROOT, &ino);
		let mut ufs = open(img).unwrap();
		ufs.xattr_list(InodeNum::ROOT).map_err(|e| e.raw_os_error())
	}

	#[test]
	fn native_records_round_trip() {
		let attrs = vec![
			Attribute {
				namespace: 1,
				name: b"foo".to_vec(),
				value: b"bar".to_vec(),
			},
			Attribute {
				namespace: 2,
				name: b"native".to_vec(),
				value: vec![0, 0xff, 1],
			},
			Attribute {
				namespace: 1,
				name: b"empty".to_vec(),
				value: vec![],
			},
		];
		for config in [Config::little(), Config::big()] {
			let area = encode_attributes(&attrs, config, 4096).unwrap();
			assert_eq!(area.len() % 8, 0);
			assert_eq!(&area[4..10], &[1, 5, 3, b'f', b'o', b'o']);
			assert_eq!(&area[16..19], b"bar");
			assert_eq!(decode_attributes(&area, config).unwrap(), attrs);
			assert!(decode_attributes(&area[..area.len() - 1], config).is_err());
			assert!(encode_attributes(&attrs, config, 8).is_err());
		}
	}

	#[test]
	fn user_xattr_mutation_round_trip() {
		let mut sb = superblock();
		let bs = sb.bsize as usize;
		let fs = sb.fsize as usize;
		sb.cstotal.nbfree = 3;
		let mut img = image(&sb);
		let ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, bs as u32);
		put_inode(&mut img, InodeNum::ROOT, &ino);
		let cgo = sb.cblkno as usize * fs;
		let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), Config::little())
			.decode()
			.unwrap();
		cg.magic = CG_MAGIC;
		cg.ndblk = sb.fpg as u32;
		cg.cs.nbfree = 3;
		cg.freeoff = 1024;
		let mut d = Decoder::new(Cursor::new(&mut img[..]), Config::little());
		d.encode_at(cgo as u64, &cg).unwrap();
		for bno in [64, 72, 80] {
			d.encode_at((cgo + cg.freeoff as usize + bno / 8) as u64, &0xffu8)
				.unwrap();
		}
		let mut ufs = Ufs {
			file: Decoder::new(
				BlockReader::new(Cursor::new(img), fs, true),
				Config::little(),
			),
			superblock: sb,
		};
		let inr = InodeNum::ROOT;
		let name = OsStr::new("user.foo");
		ufs.xattr_set(inr, name, b"bar", true, false).unwrap();
		assert_eq!(ufs.xattr_read(inr, name).unwrap(), b"bar");
		assert_eq!(ufs.xattr_list_len(inr).unwrap(), 9);
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, fs as u64 / 512);
		assert_eq!(
			ufs.xattr_set(inr, name, b"x", true, false)
				.unwrap_err()
				.raw_os_error(),
			Some(libc::EEXIST)
		);
		let large = vec![0x5a; bs + 1];
		ufs.xattr_set(inr, name, &large, false, true).unwrap();
		assert_eq!(ufs.xattr_read(inr, name).unwrap(), large);
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, (bs + fs) as u64 / 512);
		ufs.xattr_remove(inr, name).unwrap();
		assert_eq!(ufs.xattr_list_len(inr).unwrap(), 0);
		assert_eq!(ufs.read_inode(inr).unwrap().blocks, 0);
		assert_eq!(ufs.superblock.cstotal.nbfree, 3);
		assert_eq!(ufs.superblock.cstotal.nffree, 0);
	}

	/// The extattr area must end within the file system (256 fragments of 4096 bytes).
	#[test]
	fn area_past_the_end() {
		assert_eq!(list(254), Ok(Vec::new()));
		assert_eq!(list(255), Err(Some(libc::EIO)));
	}
}
