use std::collections::HashSet;

use super::*;
use crate::{err, InodeNum};

// A native UFS2 extended attribute record. Keep the original namespace byte
// so rewriting user attributes does not discard unknown native attributes.
#[derive(Debug, PartialEq, Eq)]
struct Attribute {
	namespace: u8,
	name:      Vec<u8>,
	value:     Vec<u8>,
}

fn decode_attributes(area: &[u8], config: Config) -> IoResult<Vec<Attribute>> {
	let mut attrs = Vec::new();
	// Borrow names from the input, so duplicate validation is linear in the
	// number of records without allocating a second copy of every name.
	let mut seen = HashSet::new();
	let mut offset = 0;
	while offset < area.len() {
		let tail = &area[offset..];
		if tail.len() >= 4 && tail[..4] == [0; 4] && tail.iter().all(|&b| b == 0) {
			break;
		}
		if tail.len() < 7 {
			return Err(err!(EIO));
		}
		let hdr: ExtattrHeader = Decoder::new(Cursor::new(tail), config)
			.decode()
			.map_err(|_| err!(EIO))?;
		let len = hdr.len as usize;
		let namesz = hdr.namelen as usize;
		let value_start = (7 + namesz).next_multiple_of(8);
		let pad = hdr.contentpadlen as usize;
		if namesz == 0 ||
			namesz > UFS_EXTATTR_MAXNAMELEN ||
			!len.is_multiple_of(8) ||
			len > tail.len() ||
			pad >= 8 ||
			len < value_start + pad
		{
			return Err(err!(EIO));
		}
		let name = &tail[7..7 + namesz];
		if name.contains(&0) || !seen.insert((hdr.namespace, name)) {
			return Err(err!(EIO));
		}
		attrs.push(Attribute {
			namespace: hdr.namespace,
			name:      name.to_vec(),
			value:     tail[value_start..len - pad].to_vec(),
		});
		offset += len;
	}
	Ok(attrs)
}

fn encode_attributes(attrs: &[Attribute], config: Config, limit: usize) -> IoResult<Vec<u8>> {
	let mut area = Vec::new();
	let mut seen = HashSet::new();
	for a in attrs {
		if a.name.is_empty() ||
			a.name.len() > UFS_EXTATTR_MAXNAMELEN ||
			a.name.contains(&0) ||
			!seen.insert((a.namespace, a.name.as_slice()))
		{
			return Err(err!(EINVAL));
		}
		let header = (7 + a.name.len()).next_multiple_of(8);
		let pad = (8 - a.value.len() % 8) % 8;
		let len = header
			.checked_add(a.value.len())
			.and_then(|n| n.checked_add(pad))
			.ok_or_else(|| err!(E2BIG))?;
		if len > limit.saturating_sub(area.len()) || len > u32::MAX as usize {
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
				len:           ((7 + a.name.len()).next_multiple_of(8) +
					a.value.len().next_multiple_of(8)) as u32,
				namespace:     a.namespace,
				contentpadlen: ((8 - a.value.len() % 8) % 8) as u8,
				namelen:       a.name.len() as u8,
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
		let acl_enabled = self.superblock.flags & 0x10 != 0;
		self.iter_xattr(inr, &ino, |hdr, name, _data| {
			let ns = hdr.namespace()?;
			if acl_enabled && hdr.namespace == 2 {
				match name {
					b"posix1e.acl_access" => {
						data.extend(b"system.posix_acl_access\0");
						return None;
					}
					b"posix1e.acl_default" if ino.kind() == InodeType::Directory => {
						data.extend(b"system.posix_acl_default\0");
						return None;
					}
					_ => {}
				}
			}
			data.extend(ns.with_name(name));
			data.push(0);
			None::<()>
		})?;
		Ok(data)
	}

	/// Get the size of an extended attribute.
	pub fn xattr_len(&mut self, inr: InodeNum, name: &OsStr) -> IoResult<u32> {
		if super::acl::native_acl_name(name.as_encoded_bytes()).is_some() {
			return Ok(self.xattr_read(inr, name)?.len() as u32);
		}
		let ino = self.read_inode(inr)?;
		let len = self.read_xattr(inr, &ino, name.as_encoded_bytes(), |_hdr, data| data.len())?;
		Ok(len as u32)
	}

	/// Read the value of an extended attribute.
	pub fn xattr_read(&mut self, inr: InodeNum, name: &OsStr) -> IoResult<Vec<u8>> {
		let ino = self.read_inode(inr)?;
		if let Some((native, default)) = super::acl::native_acl_name(name.as_encoded_bytes()) {
			if self.superblock.flags & 0x10 == 0 || (default && ino.kind() != InodeType::Directory)
			{
				return Err(IoError::from_raw_os_error(crate::ENOATTR));
			}
			let attrs = self.xattr_records(inr, &ino)?;
			let attr = attrs
				.iter()
				.find(|a| a.namespace == 2 && a.name == native)
				.ok_or_else(|| IoError::from_raw_os_error(crate::ENOATTR))?;
			return super::acl::translate_native_acl(
				&attr.value,
				self.file.config(),
				(!default).then_some(ino.mode),
			);
		}
		let data = self.read_xattr(inr, &ino, name.as_encoded_bytes(), |_hdr, data| data.into())?;
		Ok(data)
	}

	// Validate the external extents before reading or releasing them. UFS2
	// permits a fragment-sized final block in its two direct EA pointers.
	pub(super) fn xattr_extents(&self, inr: InodeNum, ino: &Inode) -> IoResult<Vec<(u64, u64)>> {
		let bs = self.superblock.bsize as u64;
		let fs = self.superblock.fsize as u64;
		let frag = self.superblock.frag as u64;
		let mut remaining = ino.extsize as u64;
		let mut out: Vec<(u64, u64)> = Vec::new();
		if remaining > bs * UFS_NXADDR as u64 || !remaining.is_multiple_of(8) {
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
			// Reject overlaps with this inode's direct data or indirect roots.
			// Device numbers and inline symlinks do not contain data pointers.
			if ino.has_data() {
				if let InodeData::Blocks(blocks) = &ino.data {
					let (full, tail) = ino.size(bs, fs);
					for (i, &data) in blocks.direct.iter().enumerate() {
						let n = if (i as u64) < full {
							frag
						} else if i as u64 == full {
							tail
						} else {
							0
						};
						if data > 0 &&
							n != 0 &&
							bno < data as u64 + n &&
							(data as u64) < bno + count
						{
							return Err(err!(EIO));
						}
					}
					for &root in &blocks.indirect {
						if root > 0 && bno < root as u64 + frag && (root as u64) < bno + count {
							return Err(err!(EIO));
						}
					}
				}
			}
			if out
				.iter()
				.any(|&(start, size)| bno < start + size / fs && start < bno + count)
			{
				return Err(err!(EIO));
			}
			out.push((bno, count * fs));
			remaining -= n;
		}
		if remaining != 0 {
			return Err(err!(EIO));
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
		if offset != area.len() {
			return Err(err!(EIO));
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
		self.ordering_barrier()?;
		self.write_inode(inr, &ino)?;
		if !old.is_empty() {
			self.ordering_barrier()?;
		}
		for (bno, size) in old {
			self.blk_free(bno, size)?;
		}
		Ok(())
	}

	// Return the native default ACL, if defined. FreeBSD may store an
	// empty oldacl for a directory with no default.
	fn default_acl(&mut self, parent: InodeNum) -> IoResult<Option<Vec<u8>>> {
		if self.superblock.flags & 0x10 == 0 {
			return Ok(None);
		}
		let ino = self.read_inode(parent)?;
		ino.assert_dir()?;
		for a in self.xattr_records(parent, &ino)? {
			if a.namespace == 2 && a.name == b"posix1e.acl_default" {
				match super::acl::translate_native_acl(&a.value, self.file.config(), None) {
					Ok(_) => return Ok(Some(a.value)),
					Err(e) if e.raw_os_error() == Some(crate::ENOATTR) => return Ok(None),
					Err(e) => return Err(e),
				}
			}
		}
		Ok(None)
	}

	/// For a raw FUSE creation request, apply umask only when the parent
	/// has no default ACL. The core creation operation then inherits ACLs
	/// using the resulting requested mode.
	pub fn creation_permissions(
		&mut self,
		parent: InodeNum,
		perm: u16,
		umask: u16,
	) -> IoResult<u16> {
		Ok(if self.default_acl(parent)?.is_some() {
			perm
		} else {
			perm & !umask
		})
	}

	// Install inherited ACLs while the inode is still unpublished. Only
	// directories inherit a default ACL; both files and directories may
	// inherit an access ACL. Symlinks do not inherit ACLs.
	pub(super) fn inherit_creation_acl(&mut self, parent: InodeNum, inr: InodeNum) -> IoResult<()> {
		let Some(default) = self.default_acl(parent)? else {
			return Ok(());
		};
		let mut ino = self.read_inode(inr)?;
		if ino.kind() == InodeType::Symlink {
			return Ok(());
		}
		let (access, mode) = super::acl::inherit_acl(&default, self.file.config(), ino.mode)?;
		ino.mode = (ino.mode & !0o777) | mode;
		let mut attrs = vec![Attribute {
			namespace: 2,
			name:      b"posix1e.acl_access".to_vec(),
			value:     access,
		}];
		if ino.kind() == InodeType::Directory {
			attrs.push(Attribute {
				namespace: 2,
				name:      b"posix1e.acl_default".to_vec(),
				value:     default,
			});
		}
		self.xattr_replace(inr, ino, &attrs)
	}

	/// Set a Linux POSIX ACL, translating to native FreeBSD oldacl storage.
	/// The caller must enforce owner/root authorization. For a nonprivileged
	/// caller the adapter can conservatively request setgid clearing.
	pub fn acl_set(
		&mut self,
		inr: InodeNum,
		name: &OsStr,
		value: &[u8],
		create: bool,
		replace: bool,
		clear_sgid: bool,
	) -> IoResult<()> {
		self.mutation("acl_set", |fs| {
			fs.acl_set_inner(inr, name, value, create, replace, clear_sgid)
		})
	}

	fn acl_set_inner(
		&mut self,
		inr: InodeNum,
		name: &OsStr,
		value: &[u8],
		create: bool,
		replace: bool,
		clear_sgid: bool,
	) -> IoResult<()> {
		self.assert_rw()?;
		let (native, default) =
			super::acl::native_acl_name(name.as_encoded_bytes()).ok_or_else(|| err!(EOPNOTSUPP))?;
		if self.superblock.flags & 0x10 == 0 {
			return Err(err!(EOPNOTSUPP));
		}
		if create && replace {
			return Err(err!(EINVAL));
		}
		let mut ino = self.read_inode(inr)?;
		if ino.kind() == InodeType::Symlink || (default && ino.kind() != InodeType::Directory) {
			return Err(err!(EOPNOTSUPP));
		}
		let (data, mode) = super::acl::encode_linux_acl(value, self.file.config())?;
		let mut attrs = self.xattr_records(inr, &ino)?;
		let found = attrs
			.iter()
			.position(|a| a.namespace == 2 && a.name == native);
		match found {
			Some(_) if create => return Err(err!(EEXIST)),
			None if replace => return Err(IoError::from_raw_os_error(crate::ENOATTR)),
			Some(i) => attrs[i].value = data,
			None => {
				attrs.push(Attribute {
					namespace: 2,
					name:      native.to_vec(),
					value:     data,
				})
			}
		}
		if !default {
			ino.mode = (ino.mode & !0o777) | mode;
			if clear_sgid {
				ino.mode &= !0o2000;
			}
		}
		// Mode and EA pointers are committed together in the same inode.
		self.xattr_replace(inr, ino, &attrs)
	}

	/// Set or replace a native user extended attribute or translated POSIX ACL.
	pub fn xattr_set(
		&mut self,
		inr: InodeNum,
		name: &OsStr,
		value: &[u8],
		create: bool,
		replace: bool,
	) -> IoResult<()> {
		if super::acl::native_acl_name(name.as_encoded_bytes()).is_some() {
			return self.acl_set(inr, name, value, create, replace, false);
		}
		self.mutation("xattr_set", |fs| {
			fs.xattr_set_inner(inr, name, value, create, replace)
		})
	}

	fn xattr_set_inner(
		&mut self,
		inr: InodeNum,
		name: &OsStr,
		value: &[u8],
		create: bool,
		replace: bool,
	) -> IoResult<()> {
		self.assert_rw()?;
		let name = user_name(name)?;
		if value.len() > self.superblock.bsize as usize * UFS_NXADDR {
			return Err(err!(E2BIG));
		}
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
			None => {
				attrs.push(Attribute {
					namespace: 1,
					name:      name.to_vec(),
					value:     value.to_vec(),
				})
			}
		}
		self.xattr_replace(inr, ino, &attrs)
	}

	pub fn xattr_remove(&mut self, inr: InodeNum, name: &OsStr) -> IoResult<()> {
		self.mutation("xattr_remove", |fs| fs.xattr_remove_inner(inr, name))
	}

	fn xattr_remove_inner(&mut self, inr: InodeNum, name: &OsStr) -> IoResult<()> {
		self.assert_rw()?;
		if let Some((native, default)) = super::acl::native_acl_name(name.as_encoded_bytes()) {
			if self.superblock.flags & 0x10 == 0 {
				return Err(err!(EOPNOTSUPP));
			}
			let ino = self.read_inode(inr)?;
			if ino.kind() == InodeType::Symlink || (default && ino.kind() != InodeType::Directory) {
				return Err(err!(EOPNOTSUPP));
			}
			let mut attrs = self.xattr_records(inr, &ino)?;
			let i = attrs
				.iter()
				.position(|a| a.namespace == 2 && a.name == native)
				.ok_or_else(|| IoError::from_raw_os_error(crate::ENOATTR))?;
			attrs.remove(i);
			// FreeBSD mode remains authoritative when removing access ACLs.
			return self.xattr_replace(inr, ino, &attrs);
		}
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
				name:      b"foo".to_vec(),
				value:     b"bar".to_vec(),
			},
			Attribute {
				namespace: 2,
				name:      b"native".to_vec(),
				value:     vec![0, 0xff, 1],
			},
			Attribute {
				namespace: 1,
				name:      b"empty".to_vec(),
				value:     vec![],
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
	fn many_native_records_preserve_order_and_reject_duplicates() {
		let mut attrs: Vec<_> = (1..=2297)
			.map(|i| {
				Attribute {
					namespace: 1,
					name:      format!("attr{i}").into_bytes(),
					value:     format!("value{i}").into_bytes(),
				}
			})
			.collect();
		// Identical names in distinct namespaces are valid.
		attrs.push(Attribute {
			namespace: 2,
			name:      b"attr1".to_vec(),
			value:     b"system value".to_vec(),
		});
		for config in [Config::little(), Config::big()] {
			let area = encode_attributes(&attrs, config, 131072).unwrap();
			assert_eq!(decode_attributes(&area, config).unwrap(), attrs);
			let mut duplicate = area;
			duplicate.extend_from_slice(&encode_attributes(&attrs[..1], config, 131072).unwrap());
			assert_eq!(
				decode_attributes(&duplicate, config)
					.unwrap_err()
					.raw_os_error(),
				Some(libc::EIO)
			);
		}
	}

	#[test]
	fn posix_acl_native_storage_and_mode_updates() {
		for config in [Config::little(), Config::big()] {
			let mut sb = superblock();
			sb.flags |= 0x10;
			sb.cstotal.nbfree = 24;
			let fs = sb.fsize as usize;
			let bs = sb.bsize as u32;
			let mut img = image(&sb);
			let parent = InodeNum::ROOT;
			let child = unsafe { InodeNum::new(3) };
			let subdir = unsafe { InodeNum::new(4) };
			let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
				.decode()
				.unwrap();
			cg.magic = CG_MAGIC;
			cg.ndblk = sb.fpg as u32;
			cg.cs.nbfree = 24;
			cg.freeoff = 1024;
			let cgo = sb.cblkno as u64 * fs as u64;
			let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
			d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
			d.encode_at(cgo, &cg).unwrap();
			d.write_at(cgo + 1032, &[0xff; 24]).unwrap();
			for (inr, kind, mode) in [
				(parent, InodeType::Directory, 0o755),
				(child, InodeType::RegularFile, 0o660),
				(subdir, InodeType::Directory, 0o750),
			] {
				let mut ino = Inode::new(kind, mode, 0, 0, bs);
				ino.nlink = 1;
				d.encode_at(sb.ino_to_fso(inr), &ino).unwrap();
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
			let access = OsStr::new("system.posix_acl_access");
			let default = OsStr::new("system.posix_acl_default");
			let mut acl = 2u32.to_le_bytes().to_vec();
			for (tag, id, perm) in [
				(1u16, u32::MAX, 7u16),
				(2, 1234, 7),
				(4, u32::MAX, 5),
				(16, u32::MAX, 7),
				(32, u32::MAX, 0),
			] {
				acl.extend_from_slice(&tag.to_le_bytes());
				acl.extend_from_slice(&perm.to_le_bytes());
				acl.extend_from_slice(&id.to_le_bytes());
			}
			assert_eq!(
				ufs.creation_permissions(parent, 0o666, 0o077).unwrap(),
				0o600
			);
			ufs.xattr_set(parent, default, &acl, true, false).unwrap();
			assert_eq!(ufs.inode_attr(parent).unwrap().perm & 0o777, 0o755);
			assert_eq!(
				ufs.creation_permissions(parent, 0o666, 0o077).unwrap(),
				0o666
			);
			ufs.inherit_creation_acl(parent, child).unwrap();
			ufs.inherit_creation_acl(parent, subdir).unwrap();
			assert_eq!(ufs.inode_attr(child).unwrap().perm & 0o777, 0o660);
			assert_eq!(ufs.inode_attr(subdir).unwrap().perm & 0o777, 0o750);
			assert_eq!(ufs.xattr_read(subdir, default).unwrap(), acl);
			assert_eq!(
				ufs.xattr_read(child, default).unwrap_err().raw_os_error(),
				Some(crate::ENOATTR)
			);

			let expected = {
				let mut copy = acl.clone();
				copy[6] = 6;
				copy[30] = 6;
				copy
			};
			assert_eq!(ufs.xattr_read(child, access).unwrap(), expected);
			// Verify that on-disk bytes are the fixed oldacl layout, not the
			// Linux xattr blob, and honor the filesystem's endianness.
			let raw = ufs
				.xattr_read(child, OsStr::new("system.posix1e.acl_access"))
				.unwrap();
			assert_eq!(raw.len(), 388);
			let mut reader = Decoder::new(Cursor::new(&raw[..]), config);
			assert_eq!(reader.decode::<u32>().unwrap(), 5);
			assert_eq!(reader.decode::<u32>().unwrap(), 1);
			assert_eq!(reader.decode::<u32>().unwrap(), u32::MAX);
			assert_eq!(reader.decode::<u16>().unwrap(), 6);

			ufs.inode_modify(child, |mut attr| {
				attr.perm = 0o640;
				attr
			})
			.unwrap();
			let mut expected = expected;
			expected[30] = 4;
			assert_eq!(ufs.xattr_read(child, access).unwrap(), expected);
			ufs.xattr_set(child, OsStr::new("user.keep"), b"x", false, false)
				.unwrap();
			ufs.xattr_set(child, access, &acl, false, true).unwrap();
			assert_eq!(ufs.inode_attr(child).unwrap().perm & 0o777, 0o770);
			assert_eq!(
				ufs.xattr_read(child, OsStr::new("user.keep")).unwrap(),
				b"x"
			);
			ufs.xattr_remove(child, access).unwrap();
			assert_eq!(ufs.inode_attr(child).unwrap().perm & 0o777, 0o770);
			assert_eq!(
				ufs.xattr_read(child, access).unwrap_err().raw_os_error(),
				Some(crate::ENOATTR)
			);
			ufs.xattr_remove(child, OsStr::new("user.keep")).unwrap();
			ufs.xattr_remove(parent, default).unwrap();
			ufs.xattr_remove(subdir, access).unwrap();
			ufs.xattr_remove(subdir, default).unwrap();
			assert_eq!(ufs.superblock.cstotal.nbfree, 24);
			assert_eq!(ufs.superblock.cstotal.nffree, 0);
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
	#[test]
	fn malformed_native_records_and_extent_aliases() {
		for config in [Config::little(), Config::big()] {
			let attrs = [Attribute {
				namespace: 1,
				name:      b"test".to_vec(),
				value:     vec![1],
			}];
			let valid = encode_attributes(&attrs, config, 4096).unwrap();
			for n in 1..7 {
				assert_eq!(
					decode_attributes(&valid[..n], config)
						.unwrap_err()
						.raw_os_error(),
					Some(libc::EIO)
				);
			}
			let mut malformed = valid.clone();
			malformed[7] = 0;
			assert_eq!(
				decode_attributes(&malformed, config)
					.unwrap_err()
					.raw_os_error(),
				Some(libc::EIO)
			);
			let bad = [Attribute {
				namespace: 1,
				name:      b"a\0b".to_vec(),
				value:     vec![],
			}];
			assert_eq!(
				encode_attributes(&bad, config, 4096)
					.unwrap_err()
					.raw_os_error(),
				Some(libc::EINVAL)
			);

			let sb = superblock();
			let ufs = open(image(&sb)).unwrap();
			let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, sb.bsize as u32);
			ino.extsize = 16;
			ino.extb[0] = 32; // cylinder group metadata
			assert!(ufs.xattr_extents(InodeNum::ROOT, &ino).is_err());
			ino.extb[0] = 64;
			ino.size = 1;
			let InodeData::Blocks(blocks) = &mut ino.data else {
				unreachable!()
			};
			blocks.direct[0] = 64;
			assert!(ufs.xattr_extents(InodeNum::ROOT, &ino).is_err());
			ino.extb[0] = 65;
			assert_eq!(
				ufs.xattr_extents(InodeNum::ROOT, &ino).unwrap(),
				vec![(65, 4096)]
			);
			ino.extsize = 15;
			assert!(ufs.xattr_extents(InodeNum::ROOT, &ino).is_err());
		}
	}
}
