// FreeBSD sys/sys/acl.h: on-disk POSIX.1e oldacl has 32 fixed
// 12-byte entries, a 4-byte count, and 16-bit permissions plus padding.
// Linux's ACL xattr instead has a little-endian version and 8-byte entries.
use super::*;
use crate::err;

const USER_OBJ: u16 = 1;
const USER: u16 = 2;
const GROUP_OBJ: u16 = 4;
const GROUP: u16 = 8;
const MASK: u16 = 16;
const OTHER: u16 = 32;
const UNDEFINED_ID: u32 = u32::MAX;
const OLDACL_SIZE: usize = 4 + 32 * 12;

pub(super) fn native_acl_name(name: &[u8]) -> Option<(&'static [u8], bool)> {
	match name {
		b"system.posix_acl_access" => Some((b"posix1e.acl_access", false)),
		b"system.posix_acl_default" => Some((b"posix1e.acl_default", true)),
		_ => None,
	}
}

// A canonical Linux ACL; the inode's mode is authoritative for the owner,
// mask (or owning group if no mask), and other entries of an access ACL.
pub(super) fn translate_native_acl(
	value: &[u8],
	config: Config,
	mode: Option<u16>,
) -> IoResult<Vec<u8>> {
	if value.len() != OLDACL_SIZE {
		return Err(err!(EIO));
	}
	let mut d = Decoder::new(Cursor::new(value), config);
	let count: u32 = d.decode()?;
	if count == 0 && mode.is_none() {
		return Err(IoError::from_raw_os_error(crate::ENOATTR));
	}
	if !(3..=32).contains(&count) {
		return Err(err!(EIO));
	}
	let mut entries = Vec::with_capacity(count as usize);
	for _ in 0..count {
		let tag: u32 = d.decode()?;
		let id: u32 = d.decode()?;
		let perm: u16 = d.decode()?;
		let _: u16 = d.decode()?; // native alignment padding
		let tag = u16::try_from(tag).map_err(|_| err!(EIO))?;
		if !matches!(tag, USER_OBJ | USER | GROUP_OBJ | GROUP | MASK | OTHER) ||
			perm > 7 ||
			(matches!(tag, USER | GROUP) == (id == UNDEFINED_ID))
		{
			return Err(err!(EIO));
		}
		entries.push((tag, id, perm));
	}
	entries.sort_unstable_by_key(|&(tag, id, _)| (tag, id));
	if entries
		.windows(2)
		.any(|w| (w[0].0, w[0].1) == (w[1].0, w[1].1)) ||
		[USER_OBJ, GROUP_OBJ, OTHER]
			.iter()
			.any(|&tag| !entries.iter().any(|e| e.0 == tag))
	{
		return Err(err!(EIO));
	}
	let mask = entries.iter().any(|e| e.0 == MASK);
	if !mask && entries.iter().any(|e| matches!(e.0, USER | GROUP)) {
		return Err(err!(EIO));
	}
	let mut out = Vec::with_capacity(4 + entries.len() * 8);
	out.extend_from_slice(&2u32.to_le_bytes());
	for (tag, id, mut perm) in entries {
		if let Some(mode) = mode {
			perm = match tag {
				USER_OBJ => (mode >> 6) & 7,
				MASK => (mode >> 3) & 7,
				GROUP_OBJ if !mask => (mode >> 3) & 7,
				OTHER => mode & 7,
				_ => perm,
			};
		}
		out.extend_from_slice(&tag.to_le_bytes());
		out.extend_from_slice(&perm.to_le_bytes());
		out.extend_from_slice(&id.to_le_bytes());
	}
	Ok(out)
}

// Linux canonical order is tag order, then increasing ID within named
// users/groups. The fixed native oldacl limits the number of entries.
type Entry = (u16, u32, u16);

fn linux_entries(value: &[u8]) -> IoResult<Vec<Entry>> {
	if value.len() < 4 ||
		value[..4] != 2u32.to_le_bytes() ||
		!(value.len() - 4).is_multiple_of(8) ||
		!(3..=32).contains(&((value.len() - 4) / 8))
	{
		return Err(err!(EINVAL));
	}
	let mut entries = Vec::new();
	for entry in value[4..].as_chunks::<8>().0 {
		let tag = u16::from_le_bytes([entry[0], entry[1]]);
		let perm = u16::from_le_bytes([entry[2], entry[3]]);
		let id = u32::from_le_bytes(entry[4..8].try_into().unwrap());
		if !matches!(tag, USER_OBJ | USER | GROUP_OBJ | GROUP | MASK | OTHER) ||
			perm > 7 ||
			(matches!(tag, USER | GROUP) == (id == UNDEFINED_ID))
		{
			return Err(err!(EINVAL));
		}
		entries.push((tag, id, perm));
	}
	if entries
		.windows(2)
		.any(|w| (w[0].0, w[0].1) >= (w[1].0, w[1].1)) ||
		[USER_OBJ, GROUP_OBJ, OTHER]
			.iter()
			.any(|tag| !entries.iter().any(|e| e.0 == *tag)) ||
		(entries.iter().any(|e| matches!(e.0, USER | GROUP)) &&
			!entries.iter().any(|e| e.0 == MASK))
	{
		return Err(err!(EINVAL));
	}
	Ok(entries)
}

fn encode_native(entries: &[Entry], config: Config) -> IoResult<Vec<u8>> {
	let mut value = vec![0; OLDACL_SIZE];
	let mut d = Decoder::new(Cursor::new(&mut value[..]), config);
	d.encode(&(entries.len() as u32))?;
	for &(tag, id, perm) in entries {
		d.encode(&u32::from(tag))?;
		d.encode(&id)?;
		d.encode(&perm)?;
		d.encode(&0u16)?;
	}
	Ok(value)
}

fn acl_mode(entries: &[Entry]) -> u16 {
	let get = |tag| entries.iter().find(|e| e.0 == tag).map(|e| e.2);
	(get(USER_OBJ).unwrap() << 6) |
		(get(MASK).or_else(|| get(GROUP_OBJ)).unwrap() << 3) |
		get(OTHER).unwrap()
}

// FreeBSD ufs_sync_inode_from_acl: the mask overrides group mode bits.
pub(super) fn encode_linux_acl(value: &[u8], config: Config) -> IoResult<(Vec<u8>, u16)> {
	let entries = linux_entries(value)?;
	Ok((encode_native(&entries, config)?, acl_mode(&entries)))
}

// FreeBSD acl_posix1e_newfilemode and ufs_sync_acl_from_inode.
// Named entries remain intact; the group class is bounded by the mask.
pub(super) fn inherit_acl(value: &[u8], config: Config, mode: u16) -> IoResult<(Vec<u8>, u16)> {
	let linux = translate_native_acl(value, config, None)?;
	let mut entries = linux_entries(&linux).map_err(|_| err!(EIO))?;
	let has_mask = entries.iter().any(|e| e.0 == MASK);
	for (tag, _, perm) in &mut entries {
		*perm &= match *tag {
			USER_OBJ => (mode >> 6) & 7,
			MASK => (mode >> 3) & 7,
			GROUP_OBJ if !has_mask => (mode >> 3) & 7,
			OTHER => mode & 7,
			_ => 7,
		};
	}
	Ok((encode_native(&entries, config)?, acl_mode(&entries)))
}

#[cfg(test)]
mod t {
	use super::*;

	fn native(config: Config, entries: &[(u16, u32, u16)]) -> Vec<u8> {
		let mut value = vec![0u8; OLDACL_SIZE];
		let mut d = Decoder::new(Cursor::new(&mut value[..]), config);
		d.encode(&(entries.len() as u32)).unwrap();
		for &(tag, id, perm) in entries {
			d.encode(&u32::from(tag)).unwrap();
			d.encode(&id).unwrap();
			d.encode(&perm).unwrap();
			d.encode(&0u16).unwrap();
		}
		value
	}

	#[test]
	fn linux_acl_encoding_and_inheritance() {
		for config in [Config::little(), Config::big()] {
			let entries = [
				(USER_OBJ, UNDEFINED_ID, 7),
				(USER, 1234, 7),
				(GROUP_OBJ, UNDEFINED_ID, 5),
				(MASK, UNDEFINED_ID, 7),
				(OTHER, UNDEFINED_ID, 7),
			];
			let raw = native(config, &entries);
			let linux = translate_native_acl(&raw, config, None).unwrap();
			let (encoded, mode) = encode_linux_acl(&linux, config).unwrap();
			assert_eq!(encoded, raw);
			assert_eq!(mode, 0o777);
			let (inherited, mode) = inherit_acl(&encoded, config, 0o640).unwrap();
			assert_eq!(mode, 0o640);
			assert_eq!(
				translate_native_acl(&inherited, config, None).unwrap(),
				translate_native_acl(&raw, config, Some(0o640)).unwrap()
			);
			let mut malformed = linux.clone();
			malformed[4] = 2;
			assert!(encode_linux_acl(&malformed, config).is_err());
			let mut malformed = linux.clone();
			malformed[14] = 8;
			assert!(encode_linux_acl(&malformed, config).is_err());
			assert!(encode_linux_acl(&linux[..linux.len() - 1], config).is_err());
		}
	}

	#[test]
	fn native_acl_translation_and_mode_projection() {
		for config in [Config::little(), Config::big()] {
			let entries = [
				(USER_OBJ, UNDEFINED_ID, 7),
				(USER, 1234, 7),
				(GROUP_OBJ, UNDEFINED_ID, 5),
				(MASK, UNDEFINED_ID, 7),
				(OTHER, UNDEFINED_ID, 7),
			];
			let data = native(config, &entries);
			let linux = translate_native_acl(&data, config, Some(0o640)).unwrap();
			assert_eq!(linux.len(), 44);
			assert_eq!(&linux[..4], &2u32.to_le_bytes());
			assert_eq!(&linux[4..12], &[1, 0, 6, 0, 255, 255, 255, 255]);
			assert_eq!(&linux[12..20], &[2, 0, 7, 0, 210, 4, 0, 0]);
			assert_eq!(&linux[20..28], &[4, 0, 5, 0, 255, 255, 255, 255]);
			assert_eq!(&linux[28..36], &[16, 0, 4, 0, 255, 255, 255, 255]);
			assert_eq!(&linux[36..44], &[32, 0, 0, 0, 255, 255, 255, 255]);
			let default = translate_native_acl(&data, config, None).unwrap();
			assert_eq!(default[6], 7);
			assert_eq!(default[30], 7);
			assert_eq!(default[38], 7);
			assert!(translate_native_acl(&data[..data.len() - 1], config, None).is_err());
			assert!(translate_native_acl(
				&native(config, &[entries[0], entries[1], entries[2], entries[4]]),
				config,
				None
			)
			.is_err());
			assert!(translate_native_acl(
				&native(config, &[entries[0], entries[0], entries[2], entries[4]]),
				config,
				None
			)
			.is_err());
		}
	}
}
