use std::{
	cell::{Cell, RefCell},
	io::Write,
	rc::Rc,
};

use rand::{rngs::StdRng, Rng, SeedableRng};

use super::{testfs::*, *};

fn fixture(config: Config) -> (Superblock, Vec<u8>, u64) {
	let mut sb = superblock();
	sb.clean = 1;
	sb.cstotal.nbfree = 24;
	let fs = sb.fsize as u64;
	let cgo = sb.cblkno as u64 * fs;
	let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
		.decode()
		.unwrap();
	cg.magic = CG_MAGIC;
	cg.ndblk = sb.fpg as u32;
	cg.cs.nbfree = 24;
	cg.freeoff = 1024;
	let mut ino = Inode::new(InodeType::RegularFile, 0o644, 0, 0, sb.bsize as u32);
	ino.nlink = 1;
	let mut img = image(&sb);
	let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
	d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
	d.encode_at(sb.sblkno as u64 * fs, &sb).unwrap();
	d.encode_at(cgo, &cg).unwrap();
	d.encode_at(sb.ino_to_fso(InodeNum::ROOT), &ino).unwrap();
	d.write_at(cgo + 1032, &[0xff; 24]).unwrap();
	(sb, img, cgo)
}

#[test]
fn interrupted_file_session_cannot_resume_writes_without_repair() {
	for config in [Config::little(), Config::big()] {
		let (_, img, _) = fixture(config);
		let mut file = tempfile::NamedTempFile::new().unwrap();
		file.write_all(&img).unwrap();
		file.as_file().sync_all().unwrap();
		{
			let mut ufs = Ufs::open(file.path(), true).unwrap();
			assert_eq!(
				ufs.inode_write(InodeNum::ROOT, 0, b"x")
					.unwrap_err()
					.raw_os_error(),
				Some(libc::EROFS)
			);
			ufs.begin_write_session().unwrap();
			ufs.inode_write(InodeNum::ROOT, 0, b"persisted").unwrap();
			ufs.sync_all().unwrap();
			// Drop without finish_write_session: simulate loss of the daemon.
		}
		let mut ro = Ufs::open(file.path(), false).unwrap();
		assert!(!ro.info().clean);
		let mut data = [0; 9];
		assert_eq!(ro.inode_read(InodeNum::ROOT, 0, &mut data).unwrap(), 9);
		assert_eq!(&data, b"persisted");
		let mut rw = Ufs::open(file.path(), true).unwrap();
		assert_eq!(
			rw.begin_write_session().unwrap_err().raw_os_error(),
			Some(libc::EIO)
		);
		assert!(rw.inode_write(InodeNum::ROOT, 0, b"bad").is_err());
	}
}

#[test]
fn seeded_sparse_mutations_match_byte_model() {
	for config in [Config::little(), Config::big()] {
		for seed in [17, 8191, 65537] {
			let (sb, img, cgo) = fixture(config);
			let fs = sb.fsize as usize;
			let bs = sb.bsize as usize;
			let frag = sb.frag as i64;
			let inr = InodeNum::ROOT;
			let mut ufs = Ufs {
				profile:    Profile::Ufs2,
				ps5_table_fragment: None,
				ps5_pending: Default::default(),
				session:    Default::default(),
				pins:       Default::default(),
				file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
				superblock: sb,
			};
			let mut rng = StdRng::seed_from_u64(seed);
			let mut model = Vec::new();
			for step in 0..96 {
				let off = rng.random_range(0..15 * bs);
				if rng.random_range(0..4) == 0 {
					ufs.inode_truncate(inr, off as u64).unwrap();
					model.resize(off, 0);
				} else {
					let len = rng.random_range(1..=2 * fs);
					let bytes = vec![rng.random::<u8>(); len];
					assert_eq!(ufs.inode_write(inr, off as u64, &bytes).unwrap(), len);
					if model.len() < off + len {
						model.resize(off + len, 0);
					}
					model[off..off + len].copy_from_slice(&bytes);
				}
				let ino = ufs.read_inode(inr).unwrap();
				assert_eq!(ino.size, model.len() as u64, "seed {seed}, step {step}");
				let mut actual = vec![0xa5; model.len()];
				assert_eq!(ufs.inode_read(inr, 0, &mut actual).unwrap(), model.len());
				assert_eq!(actual, model, "seed {seed}, step {step}");
				let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
				ufs.cg_check_fragments(0, &cg).unwrap();
				let free = i64::from(cg.cs.nbfree) * frag + i64::from(cg.cs.nffree);
				assert_eq!(ino.blocks, ((24 * frag - free) as u64) * fs as u64 / 512);
			}
			ufs.inode_truncate(inr, 0).unwrap();
			assert_eq!(ufs.superblock.cstotal.nbfree, 24);
			assert_eq!(ufs.superblock.cstotal.nffree, 0);
		}
	}
}

// A deterministic backend that fails before a chosen physical write.
// Shared storage lets the test inspect the resulting image independently,
// including after the driver has poisoned its own backend.
struct FaultDisk {
	bytes:  Rc<RefCell<Vec<u8>>>,
	pos:    u64,
	writes: Rc<Cell<usize>>,
	limit:  usize,
}

impl Read for FaultDisk {
	fn read(&mut self, out: &mut [u8]) -> IoResult<usize> {
		let data = self.bytes.borrow();
		let mut cursor = Cursor::new(data.as_slice());
		cursor.set_position(self.pos);
		let n = cursor.read(out)?;
		self.pos = cursor.position();
		Ok(n)
	}
}

impl Write for FaultDisk {
	fn write(&mut self, input: &[u8]) -> IoResult<usize> {
		let count = self.writes.get();
		if count >= self.limit {
			return Err(IoError::other("injected backend failure"));
		}
		self.writes.set(count + 1);
		let mut data = self.bytes.borrow_mut();
		let mut cursor = Cursor::new(data.as_mut_slice());
		cursor.set_position(self.pos);
		let n = cursor.write(input)?;
		self.pos = cursor.position();
		Ok(n)
	}

	fn flush(&mut self) -> IoResult<()> {
		Ok(())
	}
}

impl Seek for FaultDisk {
	fn seek(&mut self, pos: SeekFrom) -> IoResult<u64> {
		let data = self.bytes.borrow();
		let mut cursor = Cursor::new(data.as_slice());
		cursor.set_position(self.pos);
		self.pos = cursor.seek(pos)?;
		Ok(self.pos)
	}
}

#[test]
fn injected_write_failures_poison_session_and_preserve_dirty_marker() {
	for config in [Config::little(), Config::big()] {
		let (mut sb, mut img, _) = fixture(config);
		sb.clean = 0;
		Decoder::new(Cursor::new(&mut img[..]), config)
			.encode_at(SBLOCK_UFS2 as u64, &sb)
			.unwrap();
		let fs = sb.fsize as usize;
		let bs = sb.bsize as u64;
		// Start in a dirty session. The marker is already durable in this
		// model; this test covers write failures, not device cache reordering.
		let run = |limit| {
			let bytes = Rc::new(RefCell::new(img.clone()));
			let writes = Rc::new(Cell::new(0));
			let disk = FaultDisk {
				bytes: bytes.clone(),
				pos: 0,
				writes: writes.clone(),
				limit,
			};
			let disk_sb: Superblock = Decoder::new(Cursor::new(&img[..]), config)
				.decode_at(SBLOCK_UFS2 as u64)
				.unwrap();
			let mut ufs = Ufs {
				profile:    Profile::Ufs2,
				ps5_table_fragment: None,
				ps5_pending: Default::default(),
				session:    Cell::new(WriteSession::Active),
				pins:       Default::default(),
				file:       Decoder::new(BlockReader::new(disk, fs, true), config),
				superblock: disk_sb,
			};
			let result = ufs.inode_write(InodeNum::ROOT, UFS_NDADDR as u64 * bs, b"x");
			match result {
				Err(_) => {
					assert_eq!(ufs.session.get(), WriteSession::Failed, "cut {limit}");
					assert!(ufs.inode_write(InodeNum::ROOT, 0, b"bad").is_err());
				}
				Ok(n) => assert_eq!(n, 1),
			}
			let data = bytes.borrow();
			let disk: Superblock = Decoder::new(Cursor::new(data.as_slice()), config)
				.decode_at(SBLOCK_UFS2 as u64)
				.unwrap();
			assert_eq!(disk.clean, 0, "cut {limit}");
			writes.get()
		};
		let total = run(usize::MAX);
		assert!(total > 0);
		for cut in 0..total {
			assert_eq!(run(cut), cut);
		}
	}
}

#[test]
fn batched_indirect_writes_preserve_data_and_enospc_prefix() {
	for config in [Config::little(), Config::big()] {
		let (sb, img, cgo) = fixture(config);
		let bs = sb.bsize as usize;
		let fs = sb.fsize as usize;
		let inr = InodeNum::ROOT;
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
			superblock: sb,
		};
		let offset = UFS_NDADDR as u64 * bs as u64;
		// One indirect table leaves space for 23 full data blocks.
		let input: Vec<u8> = (0..25 * bs).map(|i| (i / bs) as u8).collect();
		assert_eq!(ufs.inode_write(inr, offset, &input).unwrap(), 23 * bs);
		let ino = ufs.read_inode(inr).unwrap();
		assert_eq!(ino.size, offset + 23 * bs as u64);
		assert_eq!(ino.blocks, 24 * bs as u64 / 512);
		let mut out = vec![0; 23 * bs];
		assert_eq!(ufs.inode_read(inr, offset, &mut out).unwrap(), out.len());
		assert_eq!(out, input[..23 * bs]);
		let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
		ufs.cg_check_fragments(0, &cg).unwrap();
		assert_eq!(ufs.superblock.cstotal.nbfree, 0);
		ufs.inode_truncate(inr, 0).unwrap();
		assert_eq!(ufs.superblock.cstotal.nbfree, 24);
	}
}

#[test]
fn ordered_append_spans_requests_and_is_visible_before_commit() {
	for config in [Config::little(), Config::big()] {
		let (sb, img, cgo) = fixture(config);
		let fs = sb.fsize as usize;
		let bs = sb.bsize as usize;
		let inr = InodeNum::ROOT;
		let bytes = Rc::new(RefCell::new(img));
		let writes = Rc::new(Cell::new(0));
		let disk = FaultDisk {
			bytes:  bytes.clone(),
			pos:    0,
			writes: writes.clone(),
			limit:  usize::MAX,
		};
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(BlockReader::new(disk, fs, true), config),
			superblock: sb,
		};
		ufs.set_writeback_limit(32 * 1024 * 1024).unwrap();
		let offset = UFS_NDADDR as u64 * bs as u64;
		// First append creates the indirect leaf synchronously.
		ufs.inode_write(inr, offset, &vec![1; bs]).unwrap();
		let before = writes.get();
		let snapshot = bytes.borrow().clone();
		for n in 2..=5u8 {
			let off = offset + u64::from(n - 1) * bs as u64;
			assert_eq!(ufs.inode_write(inr, off, &vec![n; bs]).unwrap(), bs);
		}
		assert_eq!(writes.get(), before);
		assert_eq!(*bytes.borrow(), snapshot);
		// No-op reference drops must not commit an unrelated append epoch.
		let other = unsafe { InodeNum::new(3) };
		ufs.inode_pin(other, 2);
		ufs.inode_unpin(other, 1).unwrap();
		ufs.inode_unpin(inr, 1).unwrap(); // root is never pinned
		assert!(ufs.file.inner().has_staged_writes());
		assert_eq!(writes.get(), before);
		assert_eq!(ufs.inode_attr(inr).unwrap().size, offset + 5 * bs as u64);
		let mut data = vec![0; 5 * bs];
		assert_eq!(ufs.inode_read(inr, offset, &mut data).unwrap(), data.len());
		for (idx, chunk) in data.chunks(bs).enumerate() {
			assert!(chunk.iter().all(|&v| v == (idx + 1) as u8));
		}
		ufs.commit_pending().unwrap();
		assert!(writes.get() > before);
		assert!(!ufs.file.inner().has_staged_writes());
		let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
		ufs.cg_check_fragments(0, &cg).unwrap();
		assert_eq!(ufs.superblock.cstotal.nbfree, 18);
		assert_eq!(ufs.inode_read(inr, offset, &mut data).unwrap(), data.len());
		for (idx, chunk) in data.chunks(bs).enumerate() {
			assert!(chunk.iter().all(|&v| v == (idx + 1) as u8));
		}
		// A conflicting truncate commits any pending allocations first.
		ufs.inode_write(inr, offset + 5 * bs as u64, &vec![6; bs])
			.unwrap();
		assert!(ufs.file.inner().has_staged_writes());
		ufs.inode_truncate(inr, 0).unwrap();
		assert!(!ufs.file.inner().has_staged_writes());
		assert_eq!(ufs.superblock.cstotal.nbfree, 24);
	}
}

#[test]
fn ordered_append_threshold_and_explicit_sync() {
	for config in [Config::little(), Config::big()] {
		let (sb, img, _) = fixture(config);
		let bs = sb.bsize as usize;
		let offset = UFS_NDADDR as u64 * bs as u64;
		let inr = InodeNum::ROOT;
		let mut file = tempfile::NamedTempFile::new().unwrap();
		file.write_all(&img).unwrap();
		file.as_file().sync_all().unwrap();
		let mut ufs = Ufs::open(file.path(), true).unwrap();
		ufs.set_writeback_limit(2 * bs).unwrap();
		ufs.begin_write_session().unwrap();
		ufs.inode_write(inr, offset, &vec![1; bs]).unwrap();
		ufs.inode_write(inr, offset + bs as u64, &vec![2; bs])
			.unwrap();
		assert!(ufs.file.inner().has_staged_writes());
		ufs.inode_write(inr, offset + 2 * bs as u64, &vec![3; bs])
			.unwrap();
		assert!(!ufs.file.inner().has_staged_writes());
		ufs.inode_write(inr, offset + 3 * bs as u64, &vec![4; bs])
			.unwrap();
		assert!(ufs.file.inner().has_staged_writes());
		ufs.sync_data().unwrap();
		assert!(!ufs.file.inner().has_staged_writes());
		let mut ro = Ufs::open(file.path(), false).unwrap();
		let mut data = vec![0; 4 * bs];
		assert_eq!(ro.inode_read(inr, offset, &mut data).unwrap(), data.len());
		for (idx, chunk) in data.chunks(bs).enumerate() {
			assert!(chunk.iter().all(|&v| v == (idx + 1) as u8));
		}
		assert!(!ro.info().clean);
		drop(ro);
		ufs.finish_write_session().unwrap();
		assert!(Ufs::open(file.path(), false).unwrap().info().clean);
	}
}

#[test]
fn contiguous_allocator_prefers_run_over_isolated_block() {
	for config in [Config::little(), Config::big()] {
		let (mut sb, mut img, cgo) = fixture(config);
		let fs = sb.fsize as usize;
		let bs = sb.bsize as u64;
		let frag = sb.frag as u64;
		let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
		let mut cg: CylGroup = d.decode_at(cgo).unwrap();
		cg.cs.nbfree = 4;
		sb.cstotal.nbfree = 4;
		d.encode_at(cgo, &cg).unwrap();
		d.write_at(cgo + 1032, &[0; 24]).unwrap();
		d.write_at(cgo + 1032, &[0xff, 0, 0xff, 0xff, 0xff])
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
		let (start, count) = ufs.blk_alloc_run(3).unwrap();
		assert_eq!((start.get(), count), (80, 3));
		assert_eq!(ufs.superblock.cstotal.nbfree, 1);
		let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
		ufs.cg_check_fragments(0, &cg).unwrap();
		let (last, count) = ufs.blk_alloc_run(3).unwrap();
		assert_eq!((last.get(), count), (64, 1));
		assert_eq!(ufs.superblock.cstotal.nbfree, 0);
		assert_eq!(
			ufs.blk_alloc_run(1).unwrap_err().raw_os_error(),
			Some(libc::ENOSPC)
		);
		for n in 0..3 {
			ufs.blk_free(start.get() + n * frag, bs).unwrap();
		}
		ufs.blk_free(last.get(), bs).unwrap();
		assert_eq!(ufs.superblock.cstotal.nbfree, 4);
		let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
		ufs.cg_check_fragments(0, &cg).unwrap();
	}
}

#[test]
fn coalesced_reads_preserve_holes_partial_eof_and_indirect_boundaries() {
	for config in [Config::little(), Config::big()] {
		let (sb, img, _) = fixture(config);
		let fs = sb.fsize as usize;
		let bs = sb.bsize as usize;
		let inr = InodeNum::ROOT;
		let direct_end = UFS_NDADDR * bs;
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
			superblock: sb,
		};
		ufs.set_writeback_limit(128 * 1024 * 1024).unwrap();
		let start = direct_end - bs;
		let first = vec![0x31; 3 * bs];
		assert_eq!(
			ufs.inode_write(inr, start as u64, &first).unwrap(),
			first.len()
		);
		let append = vec![0x72; 2 * bs];
		let end = start + first.len();
		assert_eq!(
			ufs.inode_write(inr, end as u64, &append).unwrap(),
			append.len()
		);
		assert!(ufs.file.inner().has_staged_writes());
		let mut expected = vec![0; end + append.len()];
		expected[start..end].copy_from_slice(&first);
		expected[end..].copy_from_slice(&append);
		let mut out = vec![0xff; expected.len() + 13];
		assert_eq!(ufs.inode_read(inr, 0, &mut out).unwrap(), expected.len());
		assert_eq!(&out[..expected.len()], expected.as_slice());
		assert_eq!(&out[expected.len()..], &[0xff; 13]);
		ufs.commit_pending().unwrap();
		let tail = expected.len() + bs;
		ufs.inode_write(inr, tail as u64, b"partial").unwrap();
		expected.resize(tail, 0);
		expected.extend_from_slice(b"partial");
		let off = start - 7;
		let mut out = vec![0xff; expected.len() - off + 13];
		assert_eq!(
			ufs.inode_read(inr, off as u64, &mut out).unwrap(),
			expected.len() - off
		);
		assert_eq!(&out[..expected.len() - off], &expected[off..]);
		assert_eq!(&out[expected.len() - off..], &[0xff; 13]);
		// Read through cached pointers, then truncate and reuse extents.
		ufs.inode_truncate(inr, direct_end as u64).unwrap();
		let replacement = vec![0x91; 2 * bs];
		ufs.inode_write(inr, direct_end as u64, &replacement)
			.unwrap();
		let mut out = vec![0; replacement.len()];
		assert_eq!(
			ufs.inode_read(inr, direct_end as u64, &mut out).unwrap(),
			replacement.len()
		);
		assert_eq!(out, replacement);
	}
}

#[test]
fn relatime_noop_read_does_not_commit_unrelated_append() {
	for config in [Config::little(), Config::big()] {
		let (sb, img, _) = fixture(config);
		let fs = sb.fsize as usize;
		let bs = sb.bsize as usize;
		let inr = InodeNum::ROOT;
		let mut ufs = Ufs {
			profile:    Profile::Ufs2,
			ps5_table_fragment: None,
			ps5_pending: Default::default(),
			session:    Default::default(),
			pins:       Default::default(),
			file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
			superblock: sb,
		};
		ufs.set_writeback_limit(128 * 1024 * 1024).unwrap();
		let offset = UFS_NDADDR as u64 * bs as u64;
		ufs.inode_write(inr, offset, &vec![1; bs]).unwrap();
		// Ensure the next access is a relatime no-op even after append.
		let mut ino = ufs.read_inode(inr).unwrap();
		ino.set_atime(std::time::SystemTime::now() + std::time::Duration::from_secs(60));
		ufs.write_inode(inr, &ino).unwrap();
		ufs.inode_write(inr, offset + bs as u64, &vec![2; bs])
			.unwrap();
		assert!(ufs.file.inner().has_staged_writes());
		let generation = ufs.file.inner().write_epoch();
		let mut out = vec![0; 2 * bs];
		assert_eq!(
			ufs.inode_read_with_access(inr, offset, &mut out, Some(false))
				.unwrap(),
			out.len()
		);
		assert_eq!(&out[..bs], vec![1; bs].as_slice());
		assert_eq!(&out[bs..], vec![2; bs].as_slice());
		ufs.inode_touch_access(inr, false).unwrap();
		assert_eq!(ufs.file.inner().write_epoch(), generation);
		assert!(ufs.file.inner().has_staged_writes());
		ufs.inode_read_with_access(inr, offset, &mut out, Some(true))
			.unwrap();
		assert!(!ufs.file.inner().has_staged_writes());
		assert_ne!(ufs.file.inner().write_epoch(), generation);
	}
}

#[cfg(unix)]
#[test]
fn async_threshold_pipeline_drains_on_sync_and_conflicting_truncate() {
	for config in [Config::little(), Config::big()] {
		let (sb, img, _) = fixture(config);
		let bs = sb.bsize as usize;
		let offset = UFS_NDADDR as u64 * bs as u64;
		let inr = InodeNum::ROOT;
		let mut file = tempfile::NamedTempFile::new().unwrap();
		file.write_all(&img).unwrap();
		file.as_file().sync_all().unwrap();
		let mut ufs = Ufs::open(file.path(), true).unwrap();
		ufs.set_writeback_limit(2 * bs).unwrap();
		ufs.enable_async_writeback().unwrap();
		ufs.begin_write_session().unwrap();
		for n in 1..=7u8 {
			let off = offset + u64::from(n - 1) * bs as u64;
			assert_eq!(ufs.inode_write(inr, off, &vec![n; bs]).unwrap(), bs);
			// Read after every write, including across frozen and active epochs.
			let mut data = vec![0; usize::from(n) * bs];
			assert_eq!(ufs.inode_read(inr, offset, &mut data).unwrap(), data.len());
			for (idx, chunk) in data.chunks(bs).enumerate() {
				assert!(chunk.iter().all(|&v| v == (idx + 1) as u8));
			}
		}
		assert!(ufs.file.inner().has_staged_writes());
		ufs.sync_all().unwrap();
		assert!(!ufs.file.inner().has_staged_writes());
		let mut ro = Ufs::open(file.path(), false).unwrap();
		let mut data = vec![0; 7 * bs];
		assert_eq!(ro.inode_read(inr, offset, &mut data).unwrap(), data.len());
		for (idx, chunk) in data.chunks(bs).enumerate() {
			assert!(chunk.iter().all(|&v| v == (idx + 1) as u8));
		}
		drop(ro);
		for n in 8..=10u8 {
			let off = offset + u64::from(n - 1) * bs as u64;
			ufs.inode_write(inr, off, &vec![n; bs]).unwrap();
		}
		assert!(ufs.file.inner().has_staged_writes());
		ufs.inode_truncate(inr, 0).unwrap();
		assert!(!ufs.file.inner().has_staged_writes());
		assert_eq!(ufs.superblock.cstotal.nbfree, 24);
		ufs.finish_write_session().unwrap();
		assert!(Ufs::open(file.path(), false).unwrap().info().clean);
	}
}

#[test]
fn ordered_indirect_growth_crosses_leaf_and_root_boundaries_without_draining() {
	for config in [Config::little(), Config::big()] {
		let (sb, _, _) = fixture(config);
		let fs = sb.fsize as usize;
		let bs = sb.bsize as usize;
		let n = sb.nindir as u64;
		let inr = InodeNum::ROOT;
		// Use sparse EOFs to exercise all three levels on a tiny image.
		for boundary in [
			UFS_NDADDR as u64 + n,
			UFS_NDADDR as u64 + 2 * n,
			UFS_NDADDR as u64 + n + n * n,
		] {
			let (sb, img, cgo) = fixture(config);
			let bytes = Rc::new(RefCell::new(img));
			let writes = Rc::new(Cell::new(0));
			let disk = FaultDisk {
				bytes:  bytes.clone(),
				pos:    0,
				writes: writes.clone(),
				limit:  usize::MAX,
			};
			let mut ufs = Ufs {
				profile:    Profile::Ufs2,
				ps5_table_fragment: None,
				ps5_pending: Default::default(),
				session:    Default::default(),
				pins:       Default::default(),
				file:       Decoder::new(BlockReader::new(disk, fs, true), config),
				superblock: sb,
			};
			ufs.set_writeback_limit(128 * 1024 * 1024).unwrap();
			let offset = (boundary - 1) * bs as u64;
			ufs.inode_truncate(inr, offset).unwrap();
			let snapshot = bytes.borrow().clone();
			let before = writes.get();
			let mut payload = vec![1; 3 * bs];
			payload[bs..2 * bs].fill(2);
			payload[2 * bs..].fill(3);
			assert_eq!(
				ufs.inode_write(inr, offset, &payload).unwrap(),
				payload.len()
			);
			// Update the newly detached leaf in a later request as well.
			let tail = vec![4; bs];
			assert_eq!(
				ufs.inode_write(inr, offset + payload.len() as u64, &tail)
					.unwrap(),
				bs
			);
			payload.extend_from_slice(&tail);
			assert_eq!(writes.get(), before);
			assert_eq!(*bytes.borrow(), snapshot);
			assert!(ufs.file.inner().has_staged_writes());
			let mut out = vec![0; payload.len()];
			assert_eq!(ufs.inode_read(inr, offset, &mut out).unwrap(), out.len());
			assert_eq!(out, payload);
			let ino = ufs.read_inode(inr).unwrap();
			let allocated = 24 - ufs.superblock.cstotal.nbfree;
			assert_eq!(ino.blocks, allocated as u64 * bs as u64 / 512);
			ufs.commit_pending().unwrap();
			let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
			ufs.cg_check_fragments(0, &cg).unwrap();
			assert_eq!(ufs.inode_read(inr, offset, &mut out).unwrap(), out.len());
			assert_eq!(out, payload);
			ufs.inode_truncate(inr, 0).unwrap();
			assert_eq!(ufs.superblock.cstotal.nbfree, 24);
		}
	}
}

#[test]
fn ordered_indirect_growth_enospc_rolls_back_unreachable_tables() {
	for config in [Config::little(), Config::big()] {
		for free in [1, 2, 3] {
			let (mut sb, mut img, cgo) = fixture(config);
			let fs = sb.fsize as usize;
			let bs = sb.bsize as usize;
			let n = sb.nindir as u64;
			let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
			let mut cg: CylGroup = d.decode_at(cgo).unwrap();
			cg.cs.nbfree = free;
			sb.cstotal.nbfree = i64::from(free);
			d.encode_at(cgo, &cg).unwrap();
			d.write_at(cgo + 1032, &[0; 24]).unwrap();
			d.write_at(cgo + 1032, &vec![0xff; free as usize]).unwrap();
			let mut ufs = Ufs {
				profile:    Profile::Ufs2,
				ps5_table_fragment: None,
				ps5_pending: Default::default(),
				session:    Default::default(),
				pins:       Default::default(),
				file:       Decoder::new(BlockReader::new(Cursor::new(img), fs, true), config),
				superblock: sb,
			};
			ufs.set_writeback_limit(128 * 1024 * 1024).unwrap();
			let inr = InodeNum::ROOT;
			let offset = (UFS_NDADDR as u64 + n + n * n) * bs as u64;
			ufs.inode_truncate(inr, offset).unwrap();
			// A new triple-indirect path needs three tables and one data
			// block. Fail both during reservation and after all tables.
			assert_eq!(
				ufs.inode_write(inr, offset, &vec![1; bs])
					.unwrap_err()
					.raw_os_error(),
				Some(libc::ENOSPC)
			);
			assert_eq!(ufs.superblock.cstotal.nbfree, i64::from(free));
			let ino = ufs.read_inode(inr).unwrap();
			assert_eq!(ino.size, offset);
			assert_eq!(ino.blocks, 0);
			ufs.commit_pending().unwrap();
			let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
			ufs.cg_check_fragments(0, &cg).unwrap();
		}
	}
}

#[cfg(unix)]
#[test]
fn detached_indirect_growth_across_async_epochs_is_readable_after_sync() {
	for config in [Config::little(), Config::big()] {
		let (sb, img, _) = fixture(config);
		let bs = sb.bsize as usize;
		let n = sb.nindir as u64;
		let offset = (UFS_NDADDR as u64 + n - 1) * bs as u64;
		let inr = InodeNum::ROOT;
		let mut file = tempfile::NamedTempFile::new().unwrap();
		file.write_all(&img).unwrap();
		file.as_file().sync_all().unwrap();
		let mut ufs = Ufs::open(file.path(), true).unwrap();
		ufs.set_writeback_limit(2 * bs).unwrap();
		ufs.enable_async_writeback().unwrap();
		ufs.begin_write_session().unwrap();
		ufs.inode_truncate(inr, offset).unwrap();
		let mut expected = Vec::new();
		for k in 1..=8u8 {
			let data = vec![k; bs];
			ufs.inode_write(inr, offset + expected.len() as u64, &data)
				.unwrap();
			expected.extend_from_slice(&data);
			let mut out = vec![0; expected.len()];
			assert_eq!(ufs.inode_read(inr, offset, &mut out).unwrap(), out.len());
			assert_eq!(out, expected);
		}
		ufs.sync_all().unwrap();
		let mut ro = Ufs::open(file.path(), false).unwrap();
		let mut out = vec![0; expected.len()];
		assert_eq!(ro.inode_read(inr, offset, &mut out).unwrap(), out.len());
		assert_eq!(out, expected);
		drop(ro);
		ufs.inode_truncate(inr, 0).unwrap();
		assert_eq!(ufs.superblock.cstotal.nbfree, 24);
		ufs.finish_write_session().unwrap();
		assert!(Ufs::open(file.path(), false).unwrap().info().clean);
	}
}
