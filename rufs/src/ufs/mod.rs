use std::{
	ffi::OsStr,
	fs::File,
	io::{Cursor, Error as IoError, ErrorKind, Read, Result as IoResult, Seek, SeekFrom},
	mem::size_of,
	num::NonZeroU64,
	path::Path,
};

mod acl;
mod balloc;
mod checkhash;
mod dir;
mod ialloc;
mod inode;
mod ps5;
#[cfg(test)]
mod recovery_tests;
mod symlink;
mod xattr;

use crate::{
	blockreader::{Backend, BlockReader},
	data::*,
	decoder::{Config, Decoder},
};

/// (INTERNAL) Constructs an [`std::io::Error`] from an `errno`.
///
/// The value is a libc errno on every target. On non-Unix targets it is not a
/// native error code, so read it with `raw_os_error()`; `kind()` means nothing there.
#[macro_export]
macro_rules! err {
	($name:ident) => {
		IoError::from_raw_os_error(libc::$name)
	};
}

macro_rules! iobail {
	($kind:expr, $($tk:tt)+) => {
		return Err(IoError::new($kind, format!($($tk)+)))
	};
}

/// Summary of filesystem statistics.
#[derive(Debug, Clone)]
#[doc(alias = "Statfs")]
pub struct Info {
	/// Number of blocks.
	pub blocks: u64,

	/// Number of free blocks.
	pub bfree: u64,

	/// Number of inodes (files).
	pub files: u64,

	/// Number of free inodes (files).
	pub ffree: u64,

	/// Block size.
	pub bsize: u32,

	/// Fragment size.
	pub fsize: u32,

	/// Size of the file system in fragments, metadata included (`fs_size`).
	pub frags: u64,

	/// The file system was unmounted cleanly (`fs_clean`).
	pub clean: bool,

	/// Status flags (`fs_flags`), as defined in FreeBSD's `ufs/ffs/fs.h`.
	pub flags: u32,

	/// File system id (`fs_id`).
	pub id: [u32; 2],

	/// Volume name (`fs_volname`), without the trailing NULs.
	pub label: Vec<u8>,

	/// Where the file system was last mounted (`fs_fsmnt`), without the trailing NULs.
	pub fsmnt: Vec<u8>,
}

// FreeBSD fs.h / ffs_mountfs / ffs_unmount.
const FS_UNCLEAN: i32 = 0x01;
const FS_DOSOFTDEP: i32 = 0x02;
const FS_NEEDSFSCK: i32 = 0x04;
const FS_SUJ: i32 = 0x08;
const FS_GJOURNAL: i32 = 0x40;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum WriteSession {
	#[default]
	Idle,
	Active,
	Failed,
}

/// On-disk filesystem dialect. Sony writes are experimental and require
/// explicit selection; eager allocation accounting is experimental.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Profile {
	#[default]
	Ufs2,
	Ps5,
}

/// Berkley Unix (Fast) Filesystem v2
pub struct Ufs<R: Backend> {
	profile:    Profile,
	// Validated full-block extent owned by Sony's hidden inode 3.
	ps5_table_fragment: Option<u64>,
	// Dirty cylinder groups and changed-block event counts since checkpoint.
	ps5_pending: std::collections::BTreeMap<u32, u64>,
	session:    std::cell::Cell<WriteSession>,
	pins:       std::collections::BTreeMap<InodeNum, u64>,
	file:       Decoder<BlockReader<R>>,
	superblock: Superblock,
}

impl Ufs<File> {
	pub fn open(path: &Path, rw: bool) -> IoResult<Self> {
		Self::open_with_profile(path, rw, Profile::Ufs2)
	}

	pub fn open_with_profile(path: &Path, rw: bool, profile: Profile) -> IoResult<Self> {
		let file = BlockReader::open(path, rw)?;
		Self::new_with_profile(file, profile)
	}

	/// Opt into pipelined threshold commits before beginning a write session.
	#[cfg(unix)]
	pub fn enable_async_writeback(&mut self) -> IoResult<()> {
		if self.session.get() != WriteSession::Idle || self.file.inner().writeback_limit() == 0 {
			return Err(err!(EINVAL));
		}
		self.file.inner_mut().enable_async_writeback()
	}

	/// Durably synchronize the entire backing filesystem device.
	/// Ordinary sync must never mark an active filesystem clean.
	pub fn sync_all(&mut self) -> IoResult<()> {
		self.sync_session(false, "fsync")
	}

	/// fdatasync still persists UFS inode and allocation metadata: these
	/// structures are part of the backing file/device's data.
	pub fn sync_data(&mut self) -> IoResult<()> {
		self.sync_session(true, "fdatasync")
	}

	/// FUSE FLUSH is a close notification, not an explicit fsync request.
	/// Preserve close-time durability but avoid a redundant device fence
	/// after an epoch commit or when no backing bytes have changed.
	pub fn flush_pending(&mut self) -> IoResult<()> {
		if self.session.get() == WriteSession::Failed {
			return Err(err!(EIO));
		}
		self.commit_pending_for("close")?;
		if self.file.inner().needs_sync()? {
			self.sync_session(false, "close")
		} else {
			Ok(())
		}
	}

	fn sync_session(&mut self, data_only: bool, reason: &str) -> IoResult<()> {
		if self.session.get() == WriteSession::Failed {
			return Err(err!(EIO));
		}
		self.commit_pending_for(reason)?;
		let result = if data_only {
			self.file.inner().sync_data()
		} else {
			self.file.inner().sync_all()
		};
		if result.is_err() && self.write_enabled() {
			self.fail_write_session();
		}
		result
	}

	/// Mark an initially clean filesystem dirty and durably publish that
	/// marker before a writable mount accepts operations.
	pub fn begin_write_session(&mut self) -> IoResult<()> {
		if !self.write_enabled() {
			return Ok(());
		}
		if self.session.get() != WriteSession::Idle {
			return Err(err!(EBUSY));
		}
		self.check_write_session_features()?;
		self.session.set(WriteSession::Active);
		let result = self
			.update_sb(|sb| {
				sb.clean = 0;
				sb.ronly = 0;
				sb.mtime = std::time::SystemTime::now()
					.duration_since(std::time::SystemTime::UNIX_EPOCH)
					.unwrap_or_default()
					.as_secs() as UfsTime;
			})
			.and_then(|()| self.sync_all());
		if result.is_err() {
			self.session.set(WriteSession::Failed);
		}
		result
	}

	/// Called only on successful FUSE teardown, never in Drop.
	/// A failed or interrupted session must remain dirty for native fsck.
	pub fn finish_write_session(&mut self) -> IoResult<()> {
		match self.session.get() {
			WriteSession::Idle => return Ok(()),
			WriteSession::Failed => return Err(err!(EIO)),
			WriteSession::Active => {}
		}
		let result = self.finish_write_session_inner();
		if result.is_err() {
			self.session.set(WriteSession::Failed);
			// Best effort only: if the clean-marker write or sync failed,
			// restore a dirty marker rather than claim a successful unmount.
			if self.superblock.clean != 0 {
				let _ = self.update_sb(|sb| sb.clean = 0);
				let _ = self.file.inner().sync_all();
			}
		} else {
			self.session.set(WriteSession::Idle);
		}
		result
	}

	fn finish_write_session_inner(&mut self) -> IoResult<()> {
		self.inode_drop_pins()?;
		self.sync_session(false, "unmount")?;
		if self.superblock.flags & (FS_UNCLEAN | FS_NEEDSFSCK) != 0 ||
			self.superblock.pendingblocks != 0 ||
			self.superblock.pendinginodes != 0 ||
			self.superblock.unrefs != 0
		{
			return Err(err!(EIO));
		}
		// Audit standard UFS2 accounting before publishing a clean marker.
		self.check()?;
		if self.profile == Profile::Ps5 {
			if !self.ps5_pending.is_empty() {
				return Err(err!(EIO));
			}
			self.inspect_ps5_extension()?;
			log::warn!("standard accounting and Sony marker audited; eager policy remains experimental");
		}
		self.update_sb(|sb| sb.clean = 1)?;
		self.sync_all()
	}

	fn check_write_session_features(&self) -> IoResult<()> {
		let sb = &self.superblock;
		if sb.clean == 0 ||
			sb.flags & (FS_UNCLEAN | FS_NEEDSFSCK) != 0 ||
			sb.pendingblocks != 0 ||
			sb.pendinginodes != 0 ||
			sb.unrefs != 0
		{
			log::error!(
				"filesystem requires native fsck before writable mount: clean={}, flags={:#x}, pendingblocks={}, pendinginodes={}, unrefs={}",
				sb.clean, sb.flags, sb.pendingblocks, sb.pendinginodes, sb.unrefs
			);
			return Err(err!(EIO));
		}
		// Do not pretend that our write order implements soft dependencies,
		// journal replay, or snapshot copy-on-write.
		let unsupported = FS_SUJ |
			FS_GJOURNAL |
			if self.profile == Profile::Ps5 {
				0
			} else {
				FS_DOSOFTDEP
			};
		if sb.flags & unsupported != 0 || sb.snapinum.iter().any(|&n| n != 0) {
			log::error!(
				"soft updates, journals and snapshots require native write support: flags={:#x}, snapshots={:?}",
				sb.flags, sb.snapinum
			);
			return Err(err!(EOPNOTSUPP));
		}
		Ok(())
	}
}

impl<R: Backend> Ufs<R> {
	pub fn new(file: BlockReader<R>) -> IoResult<Self> {
		Self::new_with_profile(file, Profile::Ufs2)
	}

	pub fn new_with_profile(mut file: BlockReader<R>, profile: Profile) -> IoResult<Self> {
		let pos = SBLOCK_UFS2 as u64 + MAGIC_OFFSET;
		file.seek(SeekFrom::Start(pos))?;
		let mut magic = [0u8; 4];
		file.read_exact(&mut magic)?;

		// magic: 0x19 54 01 19
		let config = match magic {
			[0x19, 0x01, 0x54, 0x19] => Config::little(),
			[0x19, 0x54, 0x01, 0x19] => Config::big(),
			_ => {
				iobail!(
					ErrorKind::InvalidInput,
					"invalid superblock magic number: {magic:?}"
				)
			}
		};
		// FIXME: Choose based on hash of input or so, to excercise BE as well with introducing non-determinism

		let mut file = Decoder::new(file, config);

		let superblock: Superblock = file.decode_at(SBLOCK_UFS2 as u64)?;
		if superblock.magic != FS_UFS2_MAGIC {
			iobail!(
				ErrorKind::InvalidInput,
				"invalid superblock magic number: {}",
				superblock.magic
			);
		}
		let mut s = Self {
			profile,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			file,
			superblock,
			pins: Default::default(),
			session: Default::default(),
		};
		// Keep the generic guard; only an explicit PS5 profile permits
		// experimental writes to a recognized Sony volume.
		if s.write_enabled() && profile == Profile::Ufs2 && s.ps5_extension_marker()?.is_some() {
			log::error!("Sony allocation extension detected; select --profile ps5 explicitly");
			return Err(err!(EOPNOTSUPP));
		}
		s.check()?;
		if profile == Profile::Ps5 {
			s.inspect_ps5_extension()?;
			if s.write_enabled() {
				log::warn!("EXPERIMENTAL Sony writes: eager accounting for touched groups; use disposable clones only");
			}
		}
		Ok(s)
	}

	pub fn write_enabled(&self) -> bool {
		self.file.inner().write_enabled()
	}

	fn assert_rw(&self) -> IoResult<()> {
		if !self.write_enabled() {
			return Err(err!(EROFS));
		}
		if self.session.get() == WriteSession::Failed {
			return Err(err!(EIO));
		}
		if self.file.inner().requires_write_session() && self.session.get() != WriteSession::Active
		{
			return Err(err!(EROFS));
		}
		Ok(())
	}

	// If a mutating operation failed after attempting a physical write,
	// its state may be partly published. Ordinary ENOSPC has explicit
	// rollback paths; all other errors require offline recovery.
	/// Enable the experimental ordered append cache. Zero selects the
	/// existing synchronous path; the ceiling is a soft page-byte limit.
	pub fn set_writeback_limit(&mut self, bytes: usize) -> IoResult<()> {
		if self.session.get() != WriteSession::Idle ||
			bytes > 512 * 1024 * 1024 ||
			(bytes != 0 && !self.write_enabled())
		{
			return Err(err!(EINVAL));
		}
		self.file.inner_mut().set_writeback_limit(bytes);
		Ok(())
	}

	/// Flush a pending append epoch before any potentially conflicting
	/// mutation or explicit durability request.
	pub fn commit_pending(&mut self) -> IoResult<()> {
		self.commit_pending_for("explicit")
	}

	fn commit_pending_for(&mut self, reason: &str) -> IoResult<()> {
		if !self.file.inner().has_staged_writes() && self.ps5_pending.is_empty() {
			return Ok(());
		}
		if self.session.get() == WriteSession::Failed {
			return Err(err!(EIO));
		}
		let result = (|| {
			self.file.inner_mut().wait_inflight(reason)?;
			let bytes = self.file.inner().staged_bytes();
			let limit = self.file.inner().writeback_limit();
			let start = std::time::Instant::now();
			let result = self.file.inner_mut().commit_staged();
			if bytes != 0 {
				log::info!(
					"writeback_commit reason={reason} bytes={bytes} limit={limit} elapsed_ms={} success={}",
					start.elapsed().as_millis(),
					result.is_ok()
				);
			}
			result?;
			self.ps5_flush_accounting()
		})();
		if result.is_err() {
			self.fail_write_session();
		}
		result
	}

	/// Threshold commits alone may run concurrently with preparation.
	/// All other commit reasons remain synchronous drain points.
	fn submit_threshold(&mut self) -> IoResult<()> {
		// Sony checkpoints must include both marker copies. Do not let the
		// asynchronous worker publish a standard-only epoch as completed.
		if self.profile == Profile::Ps5 {
			return self.commit_pending_for("sony-threshold");
		}
		match self.file.inner_mut().submit_staged() {
			Ok(true) => Ok(()),
			Ok(false) => self.commit_pending_for("threshold"),
			Err(e) => {
				self.fail_write_session();
				Err(e)
			}
		}
	}

	fn mutation<T>(
		&mut self,
		reason: &str,
		op: impl FnOnce(&mut Self) -> IoResult<T>,
	) -> IoResult<T> {
		self.commit_pending_for(reason)?;
		self.mutation_unfenced(op)
	}

	fn mutation_unfenced<T>(&mut self, op: impl FnOnce(&mut Self) -> IoResult<T>) -> IoResult<T> {
		let before = self.file.inner().write_epoch();
		let result = op(self);
		if self.file.inner().write_epoch() != before &&
			result
				.as_ref()
				.is_err_and(|e| e.raw_os_error() != Some(libc::ENOSPC))
		{
			self.fail_write_session();
		}
		result
	}

	// A failed fence makes subsequent pointer publication unsafe.
	fn ordering_barrier(&self) -> IoResult<()> {
		let result = self.file.inner().ordering_barrier();
		if result.is_err() {
			self.fail_write_session();
		}
		result
	}

	fn fail_write_session(&self) {
		log::error!("allocation or publication failed; filesystem requires native fsck");
		self.session.set(WriteSession::Failed);
	}

	/// Get filesystem metadata.
	#[doc(alias("statfs", "statvfs"))]
	pub fn info(&self) -> Info {
		let sb = &self.superblock;
		let cst = &sb.cstotal;
		Info {
			blocks: sb.dsize as u64,
			bfree:  cst
				.nbfree
				.saturating_mul(sb.frag as i64)
				.saturating_add(cst.nffree)
				.max(0) as u64,
			files:  sb.ipg as u64 * sb.ncg as u64,
			ffree:  cst.nifree.max(0) as u64,
			bsize:  sb.bsize as u32,
			fsize:  sb.fsize as u32,
			frags:  sb.size as u64,
			clean:  sb.clean != 0,
			flags:  sb.flags as u32,
			id:     [sb.id[0] as u32, sb.id[1] as u32],
			label:  until_nul(&sb.volname),
			fsmnt:  until_nul(&sb.fsmnt),
		}
	}

	fn check(&mut self) -> IoResult<()> {
		let sb = &self.superblock;
		log::debug!("Superblock: {sb:#?}");

		macro_rules! sbassert {
			($e:expr) => {
				if !($e) {
					log::error!("superblock corrupted: {}", stringify!($e));
					return Err(IoError::from_raw_os_error(libc::EIO));
				}
			};
		}

		sbassert!(sb.ncg > 0);
		sbassert!(sb.ipg > 0);
		sbassert!(sb.fpg > 0);
		sbassert!(sb.frag > 0 && sb.frag <= 8);
		// MINBSIZE, MAXBSIZE, DEV_BSIZE
		sbassert!(sb.bsize >= 4096 && sb.bsize <= 65536);
		sbassert!(sb.fsize >= 512);
		sbassert!(sb.fsize == (sb.bsize / sb.frag));
		sbassert!(sb.size > 0 && sb.dsize > 0 && sb.dsize <= sb.size);
		// The last cylinder group may be partial, but not empty.
		sbassert!(sb.size > (sb.ncg as i64 - 1) * sb.fpg as i64);
		sbassert!(sb.size <= sb.ncg as i64 * sb.fpg as i64);
		sbassert!(sb.size.checked_mul(sb.fsize as i64).is_some());
		sbassert!(sb.sblkno >= 0 && sb.sblkno < sb.fpg);
		sbassert!(sb.cblkno >= 0 && sb.cblkno < sb.fpg);
		sbassert!(sb.iblkno >= 0 && sb.iblkno < sb.fpg);
		// TODO: this looks ugly:
		sbassert!(Some(sb.bsize) == 1i32.checked_shl(sb.bshift as u32));
		sbassert!(Some(sb.fsize) == 1i32.checked_shl(sb.fshift as u32));
		sbassert!(Some(sb.frag) == 1i32.checked_shl(sb.fragshift as u32));
		sbassert!(sb.fpg % sb.frag == 0);
		sbassert!(sb.sblkno % sb.frag == 0);
		sbassert!(sb.cblkno % sb.frag == 0);
		sbassert!(sb.iblkno % sb.frag == 0);
		sbassert!(sb.sblkno < sb.cblkno && sb.cblkno < sb.iblkno);
		sbassert!(sb.nindir == sb.bsize / 8);
		sbassert!(u64::from(sb.ipg) * u64::from(sb.ncg) <= u64::from(u32::MAX) + 1);
		sbassert!(sb.bmask == !(sb.bsize - 1));
		sbassert!(sb.fmask == !(sb.fsize - 1));
		// The inode blocks of a cylinder group fit inside it, and its data follows them.
		sbassert!(sb.inopb == sb.bsize as u32 / UFS_INOSZ as u32);
		sbassert!(sb.ipg.is_multiple_of(sb.inopb));
		let inode_frags = (sb.ipg / (sb.inopb >> sb.fragshift)) as i64;
		sbassert!(sb.iblkno as i64 + inode_frags <= sb.fpg as i64);
		sbassert!(sb.dblkno as i64 == sb.iblkno as i64 + inode_frags);
		// sizeof(struct fs)..=SBLOCKSIZE; newfs rounds sbsize up to a fragment.
		sbassert!(sb.sbsize >= 1376 && sb.sbsize <= 8192);
		sbassert!(sb.contigsumsize >= 0 && sb.contigsumsize <= sb.bsize / 4);
		sbassert!(sb.cgsize_struct() <= sb.bsize as usize);
		sbassert!(sb.size - (i64::from(sb.ncg) - 1) * i64::from(sb.fpg) >= i64::from(sb.dblkno));
		sbassert!(
			i64::from(sb.sblkno) * i64::from(sb.fsize) + i64::from(sb.sbsize) <=
				i64::from(sb.cblkno) * i64::from(sb.fsize)
		);

		log::info!("Summary:");
		log::info!("Block Size: {}", sb.bsize);
		log::info!("# Blocks: {}", sb.size);
		log::info!("# Data Blocks: {}", sb.dsize);
		log::info!("Fragment Size: {}", sb.fsize);
		log::info!("Fragments per Block: {}", sb.frag);
		log::info!("# Cylinder Groups: {}", sb.ncg);
		log::info!("CG Size: {}MiB", sb.cgsize() / 1024 / 1024);

		// Validate before using any checksummed metadata. Decode the primary
		// directly to avoid borrowing the in-memory struct across a mutable read.
		let primary: Superblock = self.file.decode_at(SBLOCK_UFS2 as u64)?;
		self.verify_superblock_hash(SBLOCK_UFS2 as u64, &primary)?;
		let sb = &self.superblock;
		if self.write_enabled() &&
			sb.flags & checkhash::FS_METACKHASH != 0 &&
			sb.metackhash & !checkhash::CK_SUPPORTED != 0
		{
			return Err(err!(EOPNOTSUPP));
		}

		// Only the allocator uses the cylinder groups.
		if !self.write_enabled() {
			log::info!("OK (cylinder groups not checked)");
			return Ok(());
		}

		let fpg = sb.fpg as u64;
		let sblkno = sb.sblkno as u64;
		let fs = sb.fsize as u64;

		// check that all superblocks are ok.
		for i in 0..sb.ncg {
			let addr = (i as u64 * fpg + sblkno) * fs;
			let csb: Superblock = self.file.decode_at(addr)?;
			if csb.magic != FS_UFS2_MAGIC {
				log::error!("CG{i} has invalid superblock magic: {:x}", csb.magic);
				return Err(err!(EIO));
			}
			// Alternate superblocks are recovery copies, not live accounting
			// mirrors. Compare invariant geometry only; free counts and times
			// may legitimately be older (FreeBSD ffs_sbupdate / sbwrite).
			if csb.bsize != sb.bsize ||
				csb.fsize != sb.fsize ||
				csb.frag != sb.frag ||
				csb.fpg != sb.fpg ||
				csb.ipg != sb.ipg ||
				csb.sblkno != sb.sblkno ||
				csb.cblkno != sb.cblkno ||
				csb.iblkno != sb.iblkno ||
				csb.dblkno != sb.dblkno
			{
				log::error!("CG{i}: alternate superblock geometry differs from primary");
				return Err(err!(EIO));
			}
		}
		for i in 0..self.superblock.ncg {
			let addr = (u64::from(i) * fpg + sblkno) * fs;
			let csb: Superblock = self.file.decode_at(addr)?;
			self.verify_superblock_hash(addr, &csb)?;
		}

		// The on-disk summary table is separate from the superblock and
		// cylinder group headers. Validate its location before any mutation.
		let summary = self.cg_summary_base()?;
		let mut totals = [0i64; 4];
		// check that all cylgroups are ok.
		for i in 0..self.superblock.ncg {
			let addr = self.cg_addr(i as u64);
			let cg: CylGroup = self.file.decode_at(addr)?;
			if cg.magic != CG_MAGIC {
				log::error!("CG{i} has invalid cg magic: {:x}", cg.magic);
				return Err(err!(EIO));
			}
			self.verify_cg_hash(u64::from(i), &cg)?;
			self.cg_check_fragments(u64::from(i), &cg)?;
			self.cg_check_clusters(u64::from(i), &cg)?;
			if let Some(base) = summary {
				let counts = self.cg_check_inode_summary(u64::from(i), &cg, base)?;
				for (total, count) in totals.iter_mut().zip(counts) {
					*total = total
						.checked_add(i64::from(count))
						.ok_or_else(|| err!(EIO))?;
				}
			}
		}
		if summary.is_some() {
			let cs = &self.superblock.cstotal;
			if totals != [cs.ndir, cs.nbfree, cs.nifree, cs.nffree] {
				log::error!(
					"global allocation summary differs from cylinder groups; native fsck required"
				);
				return Err(err!(EIO));
			}
		}
		log::info!("OK");
		Ok(())
	}

	// Native fsck_ffs pass5 compares the per-group summaries, inode map,
	// and global totals. This inexpensive audit deliberately does not
	// reconstruct ownership or repair a damaged filesystem.
	fn cg_check_inode_summary(
		&mut self,
		idx: u64,
		cg: &CylGroup,
		summary: u64,
	) -> IoResult<[i32; 4]> {
		let ipg = u64::from(self.superblock.ipg);
		let inopb = u64::from(self.superblock.inopb);
		let cgo = self.cg_addr(idx);
		let len = ipg.div_ceil(8);
		let initialized = u64::from(cg.initediblk);
		if u64::from(cg.cgx) != idx ||
			u64::from(cg.niblk) != ipg ||
			inopb == 0 ||
			initialized > ipg ||
			!initialized.is_multiple_of(inopb) ||
			u64::from(cg.iusedoff) < 168 ||
			u64::from(cg.iusedoff) + len > u64::from(cg.freeoff) ||
			u64::from(cg.freeoff) > self.superblock.bsize as u64
		{
			return Err(err!(EIO));
		}
		let mut bitmap = vec![0; len as usize];
		self.file
			.read_at(cgo + u64::from(cg.iusedoff), &mut bitmap)?;
		let mut used = 0i64;
		for n in 0..ipg {
			let allocated = bitmap[(n / 8) as usize] & (1 << (n % 8)) != 0;
			if allocated && n >= initialized || idx == 0 && n < 2 && !allocated {
				return Err(err!(EIO));
			}
			used += i64::from(allocated);
		}
		let cs = &cg.cs;
		let counts = [cs.ndir, cs.nbfree, cs.nifree, cs.nffree];
		let disk: Csum = self.file.decode_at(summary + idx * 16)?;
		if counts.iter().any(|&n| n < 0) ||
			i64::from(cs.nifree) != ipg as i64 - used ||
			i64::from(cs.ndir) > used ||
			counts != [disk.ndir, disk.nbfree, disk.nifree, disk.nffree]
		{
			log::error!("CG{idx}: inconsistent inode bitmap or cylinder group summary; native fsck required");
			return Err(err!(EIO));
		}
		Ok(counts)
	}

	// Native fsck_ffs pass1 reserves [cgbase,cgdmin) in group zero,
	// [cgsblock,cgdmin) in later groups, and the global summary extent.
	// Later groups may legitimately contain data before their superblock.
	fn reserved_ranges(&self, idx: u64) -> [(u64, u64); 2] {
		let sb = &self.superblock;
		let base = idx * sb.fpg as u64;
		let first = if idx == 0 {
			base
		} else {
			base + sb.sblkno as u64
		};
		let summary = sb.csaddr.max(0) as u64;
		let summary_len = (sb.cssize.max(0) as u64).div_ceil(sb.fsize as u64);
		[
			(first, base + sb.dblkno as u64),
			(summary, summary + summary_len),
		]
	}

	// Data extents must fit a single physical block and cylinder group.
	// This is also used for indirect tables and external attribute storage.
	fn check_data_extent(&self, bno: u64, count: u64) -> IoResult<()> {
		self.check_standard_data_extent(bno, count)?;
		if let Some(table) = self.ps5_table_fragment {
			if bno < table + 8 && table < bno + count {
				log::error!("extent {bno}+{count} overlaps protected Sony allocation table");
				return Err(err!(EIO));
			}
		}
		Ok(())
	}

	fn check_standard_data_extent(&self, bno: u64, count: u64) -> IoResult<()> {
		let sb = &self.superblock;
		let size = sb.size as u64;
		let frag = sb.frag as u64;
		let fpg = sb.fpg as u64;
		if bno == 0 ||
			count == 0 ||
			frag == 0 ||
			fpg == 0 ||
			bno >= size ||
			count > size - bno ||
			count > frag - bno % frag ||
			count > fpg - bno % fpg
		{
			return Err(err!(EIO));
		}
		if self
			.reserved_ranges(bno / fpg)
			.iter()
			.any(|&(start, end)| start < end && bno < end && start < bno + count)
		{
			log::error!("data extent {bno}+{count} overlaps reserved UFS metadata");
			return Err(err!(EIO));
		}
		Ok(())
	}

	fn cg_addr(&self, idx: u64) -> u64 {
		let sb = &self.superblock;
		let fpg = sb.fpg as u64;
		let cblkno = sb.cblkno as u64;
		let fs = sb.fsize as u64;

		(idx * fpg + cblkno) * fs
	}

	// fs_csaddr is in fragments, fs_cssize in bytes, and each disk csum
	// is exactly four signed 32-bit integers. Do not use host struct padding.
	fn cg_summary_base(&self) -> IoResult<Option<u64>> {
		let sb = &self.superblock;
		// Small synthetic allocator fixtures predate the summary table.
		if cfg!(test) && sb.cssize == 0 && sb.csaddr == 0 {
			return Ok(None);
		}
		let fs = sb.fsize as u64;
		let size = u64::try_from(sb.cssize).map_err(|_| err!(EIO))?;
		let start = u64::try_from(sb.csaddr).map_err(|_| err!(EIO))?;
		if fs == 0 ||
			size < u64::from(sb.ncg) * 16 ||
			!size.is_multiple_of(fs) ||
			start < sb.dblkno as u64 ||
			start
				.checked_add(size / fs)
				.is_none_or(|end| end > (sb.fpg as u64).min(sb.size as u64))
		{
			log::error!(
				"invalid cylinder group summary area: csaddr={}, cssize={}",
				sb.csaddr,
				sb.cssize
			);
			return Err(err!(EIO));
		}
		Ok(Some(start.checked_mul(fs).ok_or_else(|| err!(EIO))?))
	}

	fn cg_summary_addr(&self, idx: u64) -> IoResult<Option<u64>> {
		if idx >= u64::from(self.superblock.ncg) {
			return Err(err!(EIO));
		}
		self.cg_summary_base()?
			.map(|base| base.checked_add(idx * 16).ok_or_else(|| err!(EIO)))
			.transpose()
	}

	// Update the group header and its corresponding summary record together.
	// The caller updates global totals; crash-safe ordering is a later phase.
	fn write_cg_accounting(&mut self, idx: u64, cg: &CylGroup) -> IoResult<()> {
		let summary = self.cg_summary_addr(idx)?;
		if u64::from(cg.cgx) != idx {
			return Err(err!(EIO));
		}
		self.write_cg_header(idx, cg)?;
		if let Some(addr) = summary {
			self.file.encode_at(addr, &cg.cs)?;
		}
		Ok(())
	}

	fn update_sb(&mut self, f: impl FnOnce(&mut Superblock)) -> IoResult<()> {
		f(&mut self.superblock);
		self.persist_superblock()
	}

	// FreeBSD ffs_sbupdate/ffs_sbput writes the primary on ordinary sync.
	// Alternate copies are refreshed by explicit maintenance tools, not
	// every allocation. Preserve their independent recovery contents.
	fn persist_superblock(&mut self) -> IoResult<()> {
		let hashed = self.checksummed(checkhash::CK_SUPERBLOCK);
		let sb = &mut self.superblock;
		sb.fmod = 0;
		sb.time = std::time::SystemTime::now()
			.duration_since(std::time::SystemTime::UNIX_EPOCH)
			.unwrap_or_default()
			.as_secs() as UfsTime;
		if self.profile == Profile::Ufs2 {
			sb.sblockactualloc = SBLOCK_UFS2 as i64;
			sb.sblockloc = SBLOCK_UFS2 as i64;
		}
		// These are in-core pointers and must not be serialized as such.
		sb.si = 0;
		if hashed {
			let len = usize::try_from(sb.sbsize).map_err(|_| err!(EIO))?;
			if !(1376..=SBLOCKSIZE).contains(&len) {
				return Err(err!(EIO));
			}
			let mut bytes = vec![0; len];
			self.file.read_at(SBLOCK_UFS2 as u64, &mut bytes)?;
			let config = self.file.config();
			Decoder::new(Cursor::new(&mut bytes[..]), config).encode(sb)?;
			sb.ckhash = checkhash::install(&mut bytes, checkhash::SB_HASH_OFFSET, config)?;
			self.file.write_at(SBLOCK_UFS2 as u64, &bytes)?;
		} else {
			self.file.encode_at(SBLOCK_UFS2 as u64, sb)?;
		}
		Ok(())
	}
}

fn check_name_is_legal(name: &[u8], allow_special: bool) -> IoResult<()> {
	if name.len() > UFS_MAXNAMELEN {
		return Err(err!(ENAMETOOLONG));
	}
	let x = name.is_empty() ||
		name.contains(&b'/') ||
		(name == b"." && !allow_special) ||
		(name == b".." && !allow_special) ||
		name.contains(&b'\0');

	if x {
		Err(err!(EINVAL))
	} else {
		Ok(())
	}
}

fn until_nul(b: &[u8]) -> Vec<u8> {
	b.iter()
		.position(|&c| c == 0)
		.map_or(b, |n| &b[..n])
		.to_vec()
}

/// A small file system in memory, for tests.
#[cfg(test)]
mod testfs {
	use super::*;

	/// The whole file system of [`superblock()`].
	const IMGSIZE: usize = 256 * 4096;

	/// A valid superblock: one cylinder group of 256 fragments of 4096 bytes,
	/// laid out as newfs does, with 256 inodes.
	pub(super) fn superblock() -> Superblock {
		let mut sb: Superblock = Decoder::new(Cursor::new([0u8; SBLOCKSIZE]), Config::little())
			.decode()
			.unwrap();
		sb.magic = FS_UFS2_MAGIC;
		sb.ncg = 1;
		sb.bsize = 32768;
		sb.fsize = 4096;
		sb.frag = 8;
		sb.bshift = 15;
		sb.fshift = 12;
		sb.fragshift = 3;
		sb.bmask = !(sb.bsize - 1);
		sb.fmask = !(sb.fsize - 1);
		sb.sbsize = 4096;
		sb.nindir = 4096;
		sb.inopb = 128;
		sb.ipg = 256;
		sb.fpg = 256;
		sb.sblkno = 24;
		sb.cblkno = 32;
		sb.iblkno = 40;
		sb.dblkno = 56;
		sb.size = 256;
		sb.dsize = 192;
		sb
	}

	/// An image with the superblock `sb` and nothing else.
	pub(super) fn image(sb: &Superblock) -> Vec<u8> {
		let mut img = vec![0u8; IMGSIZE];
		Decoder::new(Cursor::new(&mut img[..]), Config::little())
			.encode_at(SBLOCK_UFS2 as u64, sb)
			.unwrap();
		img
	}

	/// Write `ino` as inode `inr` into `img`, an image of [`superblock()`].
	pub(super) fn put_inode(img: &mut [u8], inr: InodeNum, ino: &Inode) {
		let off = superblock().ino_to_fso(inr);
		Decoder::new(Cursor::new(img), Config::little())
			.encode_at(off, ino)
			.unwrap();
	}

	/// Open `img` read-only.
	pub(super) fn open(img: Vec<u8>) -> IoResult<Ufs<Cursor<Vec<u8>>>> {
		// Evaluate the arguments of every log call, as with a logger installed.
		log::set_max_level(log::LevelFilter::Trace);
		Ufs::new(BlockReader::new(Cursor::new(img), 4096, false))
	}
}

#[cfg(test)]
mod t {
	use super::{testfs::*, *};

	/// The errno of opening a file system with the superblock `sb`.
	fn open_errno(sb: &Superblock) -> Option<i32> {
		open(image(sb)).err().and_then(|e| e.raw_os_error())
	}

	#[test]
	fn valid_superblock() {
		let ufs = open(image(&superblock())).unwrap();
		assert_eq!(ufs.info().frags, 256);
	}

	#[test]
	fn primary_superblock_update_preserves_alternate_and_padding() {
		for config in [Config::little(), Config::big()] {
			let sb = superblock();
			let fs = sb.fsize as usize;
			let alt = sb.sblkno as u64 * fs as u64;
			let mut img = image(&sb);
			let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
			d.encode_at(alt, &sb).unwrap();
			d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
			d.write_at(SBLOCK_UFS2 as u64 + MAGIC_OFFSET + 4, &[0xa5; 8])
				.unwrap();
			let mut ufs = Ufs {
				profile:    Profile::Ufs2,
				ps5_table_fragment: None,
				ps5_pending: Default::default(),
				session:    Default::default(),
				file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
				superblock: sb,
				pins:       Default::default(),
			};
			ufs.update_sb(|sb| {
				sb.cstotal.nbfree = 123;
				sb.fmod = 1;
				sb.si = 123;
			})
			.unwrap();
			let primary: Superblock = ufs.file.decode_at(SBLOCK_UFS2 as u64).unwrap();
			let backup: Superblock = ufs.file.decode_at(alt).unwrap();
			assert_eq!(primary.cstotal.nbfree, 123);
			assert_eq!(backup.cstotal.nbfree, 0);
			assert_eq!(primary.sblockactualloc, SBLOCK_UFS2 as i64);
			assert_eq!(primary.sblockloc, SBLOCK_UFS2 as i64);
			assert_eq!(primary.fmod, 0);
			assert_eq!(primary.si, 0);
			assert!(primary.time > 0);
			let mut padding = [0; 8];
			ufs.file
				.read_at(SBLOCK_UFS2 as u64 + MAGIC_OFFSET + 4, &mut padding)
				.unwrap();
			assert_eq!(padding, [0xa5; 8]);
		}
	}

	#[test]
	fn native_metadata_checksums_round_trip() {
		for config in [Config::little(), Config::big()] {
			let mut sb = superblock();
			sb.flags |= checkhash::FS_METACKHASH;
			sb.metackhash = checkhash::CK_SUPPORTED;
			sb.cgsize = sb.fsize;
			let fs = sb.fsize as usize;
			let cga = sb.cblkno as u64 * fs as u64;
			let mut img = image(&sb);
			let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
			d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
			d.write_at(SBLOCK_UFS2 as u64 + MAGIC_OFFSET + 4, &[0x55; 4])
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
			ufs.update_sb(|sb| sb.cstotal.nbfree = 4).unwrap();
			let disk: Superblock = ufs.file.decode_at(SBLOCK_UFS2 as u64).unwrap();
			assert_ne!(disk.ckhash, 0);
			ufs.verify_superblock_hash(SBLOCK_UFS2 as u64, &disk)
				.unwrap();

			let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
				.decode()
				.unwrap();
			cg.magic = CG_MAGIC;
			cg.ndblk = 256;
			cg.freeoff = 1024;
			ufs.file.write_at(cga + 1024, &[0xa5; 32]).unwrap();
			ufs.write_cg_header(0, &cg).unwrap();
			let disk: CylGroup = ufs.file.decode_at(cga).unwrap();
			assert_ne!(disk.ckhash, 0);
			ufs.verify_cg_hash(0, &disk).unwrap();
			ufs.file.write_at(cga + 1024, &[0x55]).unwrap();
			assert!(ufs.verify_cg_hash(0, &disk).is_err());
			ufs.write_cg_header(0, &disk).unwrap();
			let disk: CylGroup = ufs.file.decode_at(cga).unwrap();
			ufs.verify_cg_hash(0, &disk).unwrap();

			let inr = InodeNum::ROOT;
			let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, 32768);
			ino.nlink = 1;
			ufs.write_inode(inr, &ino).unwrap();
			let stored = ufs.read_inode(inr).unwrap();
			assert_ne!(stored.ckhash, 0);
			let off = ufs.superblock.ino_to_fso(inr);
			ufs.file.write_at(off + 248, &[0x55]).unwrap();
			assert!(ufs.read_inode(inr).is_err());
			ufs.write_inode(inr, &ino).unwrap();
			assert!(ufs.read_inode(inr).is_ok());
			let disk: Superblock = ufs.file.decode_at(SBLOCK_UFS2 as u64).unwrap();
			ufs.file
				.write_at(SBLOCK_UFS2 as u64 + MAGIC_OFFSET + 4, &[0x99])
				.unwrap();
			assert!(ufs
				.verify_superblock_hash(SBLOCK_UFS2 as u64, &disk)
				.is_err());
		}
	}

	#[test]
	fn write_session_dirty_marker_and_clean_unmount() {
		use std::io::Write;
		for config in [Config::little(), Config::big()] {
			let mut sb = superblock();
			sb.clean = 1;
			let fs = sb.fsize as usize;
			let cga = sb.cblkno as u64 * fs as u64;
			let alt = sb.sblkno as u64 * fs as u64;
			let mut img = image(&sb);
			let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
			d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
			d.encode_at(alt, &sb).unwrap();
			let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
				.decode()
				.unwrap();
			cg.magic = CG_MAGIC;
			cg.ndblk = sb.fpg as u32;
			cg.freeoff = 1024;
			d.encode_at(cga, &cg).unwrap();
			let mut file = tempfile::tempfile().unwrap();
			file.write_all(&img).unwrap();
			file.rewind().unwrap();
			let mut ufs = Ufs {
				profile:    Profile::Ufs2,
				ps5_table_fragment: None,
				ps5_pending: Default::default(),
				session:    Default::default(),
				pins:       Default::default(),
				file:       Decoder::new(BlockReader::new(file, fs, true), config),
				superblock: sb,
			};
			ufs.begin_write_session().unwrap();
			assert!(!ufs.info().clean);
			ufs.sync_all().unwrap();
			let disk: Superblock = ufs.file.decode_at(SBLOCK_UFS2 as u64).unwrap();
			assert_eq!(disk.clean, 0);
			assert!(disk.mtime > 0);
			ufs.finish_write_session().unwrap();
			let disk: Superblock = ufs.file.decode_at(SBLOCK_UFS2 as u64).unwrap();
			assert_eq!(disk.clean, 1);
			assert!(ufs.info().clean);
			ufs.begin_write_session().unwrap();
			ufs.session.set(WriteSession::Failed);
			assert!(ufs.sync_data().is_err());
			assert!(ufs.sync_all().is_err());
			assert!(ufs.finish_write_session().is_err());
			let disk: Superblock = ufs.file.decode_at(SBLOCK_UFS2 as u64).unwrap();
			assert_eq!(disk.clean, 0);
			ufs.session.set(WriteSession::Idle);
			assert!(ufs.begin_write_session().is_err());
		}
	}

	#[test]
	fn interrupted_accounting_is_detected_across_summary_copies() {
		for config in [Config::little(), Config::big()] {
			let mut sb = superblock();
			sb.csaddr = 56;
			sb.cssize = sb.fsize;
			sb.cstotal.nifree = 253;
			sb.cstotal.ndir = 1;
			let fs = sb.fsize as u64;
			let cgo = sb.cblkno as u64 * fs;
			let summary = sb.csaddr as u64 * fs;
			let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
				.decode()
				.unwrap();
			cg.magic = CG_MAGIC;
			cg.niblk = sb.ipg;
			cg.initediblk = sb.ipg;
			cg.ndblk = sb.fpg as u32;
			cg.iusedoff = 512;
			cg.freeoff = 1024;
			cg.cs.nifree = 253;
			cg.cs.ndir = 1;
			let mut img = image(&sb);
			let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
			d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
			d.encode_at(sb.sblkno as u64 * fs, &sb).unwrap();
			d.encode_at(cgo, &cg).unwrap();
			d.encode_at(cgo + 512, &7u8).unwrap();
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
			ufs.check().unwrap();
			ufs.file.encode_at(summary + 8, &252i32).unwrap();
			assert!(ufs.check().is_err());
			ufs.file.encode_at(summary + 8, &253i32).unwrap();
			ufs.file.encode_at(cgo + 512, &15u8).unwrap();
			assert!(ufs.check().is_err());
			ufs.file.encode_at(cgo + 512, &7u8).unwrap();
			ufs.update_sb(|sb| sb.cstotal.nifree -= 1).unwrap();
			assert!(ufs.check().is_err());
			ufs.update_sb(|sb| sb.cstotal.nifree += 1).unwrap();
			ufs.check().unwrap();
		}
	}

	#[test]
	fn reserved_extents_and_group_boundaries() {
		let mut sb = superblock();
		sb.ncg = 2;
		sb.size = 512;
		sb.csaddr = 56;
		sb.cssize = sb.fsize * 2;
		let mut ufs = open(image(&superblock())).unwrap();
		ufs.superblock = sb;
		for (start, len) in [
			(0, 1),
			(16, 1),
			(24, 8),
			(40, 1),
			(56, 1),
			(57, 2),
			(255, 2),
			(280, 1),
			(311, 2),
			(511, 2),
			(64, 0),
			(65, 8),
		] {
			assert!(ufs.check_data_extent(start, len).is_err(), "{start}+{len}");
		}
		for (start, len) in [
			(58, 6),
			(64, 8),
			(255, 1),
			(256, 8),
			(272, 8),
			(312, 8),
			(511, 1),
		] {
			assert!(ufs.check_data_extent(start, len).is_ok(), "{start}+{len}");
		}
	}

	#[test]
	fn sony_extent_and_hidden_inode_are_protected() {
		let mut ufs = open(image(&superblock())).unwrap();
		let table = unsafe { InodeNum::new(3) };
		assert!(ufs.ps5_check_ordinary_inode(table).is_ok());
		assert!(ufs.check_data_extent(64, 8).is_ok());
		ufs.profile = Profile::Ps5;
		ufs.ps5_table_fragment = Some(64);
		assert_eq!(ufs.ps5_check_ordinary_inode(table).unwrap_err().raw_os_error(), Some(libc::EPERM));
		assert!(ufs.read_inode(table).is_err());
		assert!(ufs.inode_write(table, 0, b"x").is_err());
		for (start, count) in [(64, 8), (64, 1), (71, 1)] {
			assert!(ufs.check_data_extent(start, count).is_err());
		}
		assert!(ufs.check_standard_data_extent(64, 8).is_ok());
		assert!(ufs.check_data_extent(72, 8).is_ok());
	}

	#[test]
	fn negative_fpg() {
		let mut sb = superblock();
		sb.fpg = -1;
		assert_eq!(open_errno(&sb), Some(libc::EIO));
	}

	/// The inode blocks of a cylinder group must fit inside it.
	#[test]
	fn inode_area() {
		let cases: [fn(&mut Superblock); 4] = [
			|sb| sb.inopb = 64,
			|sb| sb.ipg = 200,
			|sb| sb.dblkno = 48,
			|sb| {
				sb.ipg = 4096;
				sb.dblkno = 40 + 256;
			},
		];
		for (i, f) in cases.into_iter().enumerate() {
			let mut sb = superblock();
			f(&mut sb);
			assert_eq!(open_errno(&sb), Some(libc::EIO), "case {i}");
		}
	}
}
