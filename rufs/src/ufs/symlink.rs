use super::*;
use crate::{err, InodeNum};

impl<R: Backend> Ufs<R> {
	/// Read the contents of a symbolic link.
	#[doc(alias = "readlink")]
	pub fn symlink_read(&mut self, inr: InodeNum) -> IoResult<Vec<u8>> {
		let ino = self.read_inode(inr)?;

		if ino.kind() != InodeType::Symlink {
			return Err(err!(EINVAL));
		}

		let len = ino.size as usize;
		match &ino.data {
			InodeData::Shortlink(link) => Ok(link[0..len].to_vec()),
			InodeData::Blocks { .. } => {
				if len > self.superblock.bsize as usize {
					log::error!("symlink {inr}: invalid size {len}");
					return Err(err!(EIO));
				}
				let mut buf = vec![0u8; len];
				if self.inode_read(inr, 0, &mut buf)? != len {
					log::error!("symlink {inr}: short read");
					return Err(err!(EIO));
				}
				Ok(buf)
			}
		}
	}

	pub fn symlink(
		&mut self,
		dinr: InodeNum,
		name: &OsStr,
		link: &OsStr,
		uid: u32,
		gid: u32,
	) -> IoResult<InodeAttr> {
		self.mutation("symlink", |fs| fs.symlink_inner(dinr, name, link, uid, gid))
	}

	fn symlink_inner(
		&mut self,
		dinr: InodeNum,
		name: &OsStr,
		link: &OsStr,
		uid: u32,
		gid: u32,
	) -> IoResult<InodeAttr> {
		self.assert_rw()?;
		self.dir_require_absent(dinr, name)?;
		if link.len() >= UFS_SLLEN {
			// Long symlink creation is not implemented; never expose an
			// empty symlink or panic after creating its directory entry.
			return Err(err!(EOPNOTSUPP));
		}
		let mut ino = Inode::new(
			InodeType::Symlink,
			0o777,
			uid,
			gid,
			self.superblock.bsize as u32,
		);
		let mut data = [0; UFS_SLLEN];
		data[..link.len()].copy_from_slice(link.as_encoded_bytes());
		ino.data = InodeData::Shortlink(data);
		ino.size = link.len() as u64;
		let inr = self.inode_alloc(&mut ino)?;
		if let Err(e) = self.dir_newlink(dinr, inr, name, InodeType::Symlink) {
			return self.rollback_new_inode(inr, 1, e);
		}
		self.inode_attr(inr)
	}
}
