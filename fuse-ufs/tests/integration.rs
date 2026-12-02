#[cfg(target_os = "freebsd")]
use std::{ffi::CStr, os::fd::AsRawFd};
use std::{
	ffi::{OsStr, OsString},
	fmt,
	fs::{self, File},
	io::{Error, ErrorKind, Read, Seek, SeekFrom, Write},
	os::unix::{ffi::OsStringExt, fs::MetadataExt},
	path::{Path, PathBuf},
	process::{Child, Command, Output, Stdio},
	sync::LazyLock,
	thread::sleep,
	time::{Duration, Instant},
};

#[allow(unused_imports)]
use assert_cmd::cargo::CommandCargoExt;
use cfg_if::cfg_if;
use nix::{
	fcntl::OFlag,
	sys::{stat::Mode, statvfs::FsFlags},
};
use rand::{distr::Alphanumeric, Rng};
use rstest::rstest;
use rstest_reuse::{apply, template};
use tempfile::{tempdir, TempDir};
#[allow(unused_imports)]
use xattr::FileExt;

cfg_if! {
	if #[cfg(any(target_os = "openbsd", all(target_os = "linux", target_env = "musl")))] {
		const SUDO: &str = "doas";
	} else {
		const SUDO: &str = "sudo";
	}
}

fn sudo(cmd: &str) -> Command {
	if unsafe { libc::geteuid() } == 0 {
		return Command::new(cmd);
	}

	let sudo = std::env::var("SUDO")
		.ok()
		.unwrap_or_else(|| SUDO.to_string());

	let mut c = Command::new(sudo);
	// Never let parallel tests prompt for credentials on the shared terminal.
	c.arg("-n").arg(cmd);
	c
}

#[allow(dead_code)]
fn errno() -> i32 {
	nix::errno::Errno::last_raw()
}

fn prepare_image(filename: &str) -> PathBuf {
	let mut zimg = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
	zimg.push("../resources");
	zimg.push(filename);
	zimg.set_extension("img.zst");

	let mut img = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
	img.push(filename);

	// If the golden image doesn't exist, or is out of date, rebuild it
	// Note: we can't accurately compare the two timestamps with less than 1
	// second granularity due to a zstd bug.
	// https://github.com/facebook/zstd/issues/3748
	let zmtime = fs::metadata(&zimg).unwrap().modified().unwrap();
	let mtime = fs::metadata(&img);
	if mtime.is_err() || (mtime.unwrap().modified().unwrap() + Duration::from_secs(1)) < zmtime {
		Command::new("unzstd")
			.arg("-f")
			.arg("-o")
			.arg(&img)
			.arg(&zimg)
			.output()
			.expect("Uncompressing golden image failed");
	}
	img
}

// TODO: GOLDEN_BIG and other configs, like 64K/8K, 4K/4k, etc.
pub static GOLDEN_LE: LazyLock<PathBuf> = LazyLock::new(|| prepare_image("ufs-little.img"));
pub static GOLDEN_BE: LazyLock<PathBuf> = LazyLock::new(|| prepare_image("ufs-big.img"));

#[derive(Clone, Copy, Debug)]
pub struct WaitForError;

impl fmt::Display for WaitForError {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		write!(f, "timeout waiting for condition")
	}
}

impl std::error::Error for WaitForError {}

/// Wait for a limited amount of time for the given condition to be true.
pub fn waitfor<C>(timeout: Duration, condition: C) -> Result<(), WaitForError>
where
	C: Fn() -> bool,
{
	let start = Instant::now();
	loop {
		if condition() {
			break Ok(());
		}
		if start.elapsed() > timeout {
			break Err(WaitForError);
		}
		sleep(Duration::from_millis(50));
	}
}

struct Harness {
	d:      TempDir,
	child:  Child,
	log:    File,
	img:    PathBuf,
	delete: bool,
}

fn harness(img: &Path, delete: bool) -> Harness {
	let d = tempdir().unwrap();
	let mut cmd;

	cfg_if! {
		if #[cfg(target_os = "openbsd")] {
			cmd = sudo("../target/debug/fuse-ufs")
		} else {
			cmd = Command::cargo_bin("fuse-ufs").unwrap();
		}
	}

	cmd.arg("-oallow_other");

	if delete {
		cmd.arg("-orw");
	}

	// Child processes bypass libtest's output capture. Give each mount its
	// own log and no terminal input, rather than sharing the test runner's TTY.
	let mut log = tempfile::tempfile().unwrap();
	let mut child = cmd
		.arg("-f")
		.arg(img)
		.arg(d.path())
		.stdin(Stdio::null())
		.stdout(log.try_clone().unwrap())
		.stderr(log.try_clone().unwrap())
		.spawn()
		.unwrap();

	// A rejected FUSE INIT can leave a disconnected mount temporarily
	// visible. Capture the daemon's error instead of panicking in statfs.
	let deadline = Instant::now() + Duration::from_secs(5);
	let startup_error = loop {
		match child.try_wait() {
			Ok(Some(status)) => break format!("daemon exited during startup: {status}"),
			Err(e) => break format!("could not check daemon status: {e}"),
			Ok(None) => {}
		}
		let probe = nix::sys::statfs::statfs(d.path());
		match probe {
			Ok(s) => {
				cfg_if! {
					if #[cfg(any(target_os = "freebsd", target_os = "macos"))] {
						let mounted = s.filesystem_type_name() == "fusefs.ufs";
					} else if #[cfg(target_os = "linux")] {
						let mounted = s.filesystem_type() == nix::sys::statfs::FUSE_SUPER_MAGIC;
					} else if #[cfg(target_os = "openbsd")] {
						let mounted = s.filesystem_type_name() == "fuse";
					}
				}
				if mounted {
					break String::new();
				}
			}
			Err(e) => break format!("mount statfs failed: {e}"),
		}
		if Instant::now() >= deadline {
			break "timeout waiting for FUSE mount".to_string();
		}
		sleep(Duration::from_millis(50));
	};
	if !startup_error.is_empty() {
		let _ = child.kill();
		let status = child.wait();
		let _ = umount(d.path());
		let mut output = Vec::new();
		log.rewind().unwrap();
		log.read_to_end(&mut output).unwrap();
		if delete {
			let _ = fs::remove_file(img);
		}
		panic!(
			"failed to mount fuse-ufs: {startup_error} ({status:?}):\n{}",
			String::from_utf8_lossy(&output)
		);
	}

	Harness {
		d,
		child,
		log,
		img: img.into(),
		delete,
	}
}

fn rand_str(n: usize) -> String {
	rand::rng()
		.sample_iter(&Alphanumeric)
		.map(char::from)
		.take(n)
		.collect()
}

// The golden images were created with non-journaled soft updates enabled.
// The driver intentionally refuses that feature until #32. Change only the
// primary superblock of each disposable writable copy, as tunefs -n disable
// would, leaving the original images and their alternate superblocks intact.
fn disable_fixture_soft_updates(img: &Path) {
	prepare_fixture_flags(img, false);
}

fn prepare_fixture_flags(img: &Path, acl: bool) {
	const SBLOCK: u64 = 65536;
	const SB_SIZE: usize = 104;
	const SB_HASH: usize = 1304;
	const SB_METACKHASH: usize = 1308;
	const SB_FLAGS: usize = 1312;
	const SB_MAGIC: usize = 1372;
	const FS_DOSOFTDEP: u32 = 0x02;
	const FS_SUJ: u32 = 0x08;
	const FS_METACKHASH: u32 = 0x200;
	const CK_SUPERBLOCK: u32 = 1;

	// Independent bitwise CRC32C reference (FreeBSD seed, no final XOR).
	fn checksum(bytes: &[u8]) -> u32 {
		let mut crc = u32::MAX;
		for (i, &byte) in bytes.iter().enumerate() {
			let byte = if (SB_HASH..SB_HASH + 4).contains(&i) {
				0
			} else {
				byte
			};
			crc ^= u32::from(byte);
			for _ in 0..8 {
				crc = (crc >> 1) ^ if crc & 1 != 0 { 0x82f6_3b78 } else { 0 };
			}
		}
		crc
	}

	let mut file = File::options().read(true).write(true).open(img).unwrap();
	let mut sb = [0u8; 8192];
	file.seek(SeekFrom::Start(SBLOCK)).unwrap();
	file.read_exact(&mut sb).unwrap();
	let little = match &sb[SB_MAGIC..SB_MAGIC + 4] {
		[0x19, 0x01, 0x54, 0x19] => true,
		[0x19, 0x54, 0x01, 0x19] => false,
		_ => panic!("invalid fixture UFS2 magic"),
	};
	let read = |off: usize| {
		let raw: [u8; 4] = sb[off..off + 4].try_into().unwrap();
		if little {
			u32::from_le_bytes(raw)
		} else {
			u32::from_be_bytes(raw)
		}
	};
	let encode = |value: u32| {
		if little {
			value.to_le_bytes()
		} else {
			value.to_be_bytes()
		}
	};
	let len = read(SB_SIZE) as usize;
	assert!((1376..=sb.len()).contains(&len));
	let flags = read(SB_FLAGS);
	let new_flags = (flags & !FS_DOSOFTDEP) | if acl { 0x10 } else { 0 };
	if new_flags == flags {
		return;
	}
	assert_eq!(
		flags & FS_SUJ,
		0,
		"cannot disable an active journal this way"
	);
	let hashed = flags & FS_METACKHASH != 0 && read(SB_METACKHASH) & CK_SUPERBLOCK != 0;
	if hashed {
		assert_eq!(
			read(SB_HASH),
			checksum(&sb[..len]),
			"invalid original fixture checksum"
		);
	}
	// The production mount guard must accept the image as initially clean,
	// with no pending allocations, before any test may write data.
	sb[SB_FLAGS..SB_FLAGS + 4].copy_from_slice(&encode(new_flags));
	if hashed {
		let hash = checksum(&sb[..len]);
		sb[SB_HASH..SB_HASH + 4].copy_from_slice(&encode(hash));
	}
	file.seek(SeekFrom::Start(SBLOCK)).unwrap();
	file.write_all(&sb[..len]).unwrap();
	file.sync_all().unwrap();
}

#[test]
fn soft_updates_guard_and_fixture_preparation() {
	for img in [GOLDEN_LE.as_path(), GOLDEN_BE.as_path()] {
		let copy = tempfile::NamedTempFile::new().unwrap();
		fs::copy(img, copy.path()).unwrap();
		let mut ufs = rufs::Ufs::open(copy.path(), true).unwrap();
		let flags = ufs.info().flags;
		assert!(ufs.info().clean);
		assert_ne!(flags & 0x02, 0);
		assert_eq!(
			ufs.begin_write_session().unwrap_err().raw_os_error(),
			Some(libc::EOPNOTSUPP)
		);
		assert!(ufs.info().clean);
		drop(ufs);
		disable_fixture_soft_updates(copy.path());
		let ufs = rufs::Ufs::open(copy.path(), false).unwrap();
		assert!(ufs.info().clean);
		assert_eq!(ufs.info().flags, flags & !0x02);
		let golden = rufs::Ufs::open(img, false).unwrap();
		assert_eq!(golden.info().flags, flags);
	}
}

// Run the actual FreeBSD checker, not the driver's own consistency checks.
// A vnode md device avoids fsck_ffs rejecting ordinary files under -n.
// Read-only GEOM attachment is a second safeguard against modifications.
#[cfg(target_os = "freebsd")]
fn native_fsck(img: &Path, stage: &str) -> Result<(), String> {
	if std::env::var_os("RUFS_NATIVE_FSCK").is_none() {
		return Ok(());
	}
	let mut file = File::open(img).map_err(|e| e.to_string())?;
	file.seek(SeekFrom::Start(65536 + 1372))
		.map_err(|e| e.to_string())?;
	let mut magic = [0; 4];
	file.read_exact(&mut magic).map_err(|e| e.to_string())?;
	// FreeBSD fsck_ffs interprets native structures, not byte-swapped ones.
	if i32::from_ne_bytes(magic) != 0x19540119 {
		eprintln!(
			"native fsck skipped for opposite-endian image: {}",
			img.display()
		);
		return Ok(());
	}
	let attach = sudo("mdconfig")
		.args(["-a", "-t", "vnode", "-o", "readonly", "-f"])
		.arg(img)
		.stdin(Stdio::null())
		.output()
		.map_err(|e| e.to_string())?;
	if !attach.status.success() {
		return Err(format!(
			"mdconfig attach: {}",
			String::from_utf8_lossy(&attach.stderr)
		));
	}
	let unit = String::from_utf8_lossy(&attach.stdout).trim().to_owned();
	let Some(number) = unit
		.strip_prefix("md")
		.filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
	else {
		return Err(format!("unexpected mdconfig output: {unit:?}"));
	};
	let check = sudo("fsck_ffs")
		.args(["-f", "-n"])
		.arg(format!("/dev/{unit}"))
		.env("LC_ALL", "C")
		.stdin(Stdio::null())
		.output();
	// Always detach, even if the checker exits unsuccessfully.
	let detach = sudo("mdconfig")
		.args(["-d", "-u", number])
		.stdin(Stdio::null())
		.output()
		.map_err(|e| e.to_string())?;
	if !detach.status.success() {
		return Err(format!(
			"mdconfig detach: {}",
			String::from_utf8_lossy(&detach.stderr)
		));
	}
	let check = check.map_err(|e| e.to_string())?;
	let report = format!(
		"{}\n{}",
		String::from_utf8_lossy(&check.stdout),
		String::from_utf8_lossy(&check.stderr)
	);
	if !check.status.success() ||
		!report.contains("** Phase 5") ||
		report.contains("UNEXPECTED INCONSISTENCY") ||
		report.contains("FILE SYSTEM STILL DIRTY") ||
		report.contains("PLEASE RERUN FSCK") ||
		report.lines().any(|line| line.trim_end().ends_with("? no"))
	{
		return Err(format!(
			"{stage}: native fsck failed on {} ({}):\n{report}",
			img.display(),
			check.status
		));
	}
	eprintln!("{stage}: native fsck passed on {}", img.display());
	Ok(())
}

#[cfg(not(target_os = "freebsd"))]
fn native_fsck(_img: &Path, _stage: &str) -> Result<(), String> {
	if std::env::var_os("RUFS_NATIVE_FSCK").is_some() {
		return Err(
			"native validation requires FreeBSD; Linux fsck wrappers are not equivalent".to_owned(),
		);
	}
	Ok(())
}

#[cfg(feature = "fuse3")]
fn harness_rw(img: &Path) -> Harness {
	harness_rw_flags(img, false)
}

#[cfg(feature = "fuse3")]
fn harness_rw_flags(img: &Path, acl: bool) -> Harness {
	let stem = img.file_stem().unwrap().to_string_lossy();
	let suffix = rand_str(6);
	let img_copy = img.with_file_name(format!("{stem}-{suffix}.img"));

	std::fs::copy(img, &img_copy).unwrap();
	native_fsck(&img_copy, "baseline").unwrap_or_else(|e| panic!("{e}"));
	prepare_fixture_flags(&img_copy, acl);
	let h = harness(&img_copy, true);

	let uid = unsafe { libc::getuid() };
	if uid != 0 {
		let output = sudo("chown")
			.arg("-R")
			.arg(uid.to_string())
			.arg(h.d.path())
			.stdin(Stdio::null())
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"test image chown failed ({}); configure noninteractive sudo/doas: {}",
			output.status,
			String::from_utf8_lossy(&output.stderr)
		);
	}

	h
}

fn umount(path: &Path) -> Result<Output, Error> {
	cfg_if! {
		if #[cfg(target_os = "openbsd")] {
			let mut cmd = sudo("umount");
		} else if #[cfg(all(target_os = "linux", target_env = "musl"))] {
			let mut cmd = Command::new("fusermount3");
			cmd.arg("-u");
		} else {
			let mut cmd = Command::new("umount");
		}
	}
	cmd.env("LC_ALL", "C").arg(path).output()
}

fn unmount_is_busy(message: &str) -> bool {
	let message = message.to_ascii_lowercase();
	message.contains("device busy") ||
		message.contains("target is busy") ||
		message.contains("device or resource busy") ||
		message.contains("resource busy")
}

#[test]
fn unmount_busy_diagnostics() {
	for message in [
		"umount: /tmp/test: target is busy.",
		"fusermount3: failed to unmount /tmp/test: Device or resource busy",
		"umount: /tmp/test: Device busy",
		"umount: /tmp/test: Resource busy",
	] {
		assert!(unmount_is_busy(message));
	}
	assert!(!unmount_is_busy(
		"umount: /tmp/test: Operation not permitted"
	));
	assert!(!unmount_is_busy("umount: /tmp/test: not mounted"));
}

impl Drop for Harness {
	#[allow(clippy::if_same_then_else)]
	fn drop(&mut self) {
		let deadline = Instant::now() + Duration::from_secs(5);
		loop {
			match umount(self.d.path()) {
				Err(e) => {
					eprintln!("Executing umount failed: {e}");
					if std::thread::panicking() {
						// Can't double panic
						return;
					}
					panic!("Executing umount failed");
				}
				Ok(output) => {
					let errmsg = OsString::from_vec(output.stderr).into_string().unwrap();
					if output.status.success() {
						break;
					} else if errmsg.contains("not a file system root directory") {
						// The daemon probably crashed.
						break;
					} else if unmount_is_busy(&errmsg) && Instant::now() < deadline {
						// A recently closed file or concurrent kernel request may
						// temporarily keep the mount busy. Retry a normal unmount.
					} else {
						if std::thread::panicking() {
							// Can't double panic
							println!("{errmsg}");
							return;
						}
						panic!("{errmsg}");
					}
				}
			}
			sleep(Duration::from_millis(50));
		}
		let status = self.child.wait();
		if std::thread::panicking() || !status.as_ref().is_ok_and(|s| s.success()) {
			let mut output = Vec::new();
			if self.log.rewind().is_ok() && self.log.read_to_end(&mut output).is_ok() {
				eprintln!(
					"fuse-ufs exit {status:?}:\n{}",
					String::from_utf8_lossy(&output)
				);
			}
		}

		if !std::thread::panicking() {
			assert!(
				status.as_ref().is_ok_and(|s| s.success()),
				"fuse-ufs failed during shutdown; image retained at {}",
				self.img.display()
			);
			if self.delete {
				#[cfg(feature = "fuse3")]
				{
					let disk = rufs::Ufs::open(&self.img, false).unwrap();
					assert!(
						disk.info().clean,
						"unclean unmount; image retained at {}",
						self.img.display()
					);
				}
				if let Err(e) = native_fsck(&self.img, "after writable unmount") {
					panic!("{e}");
				}
			}
		}
		if self.delete && !std::thread::panicking() {
			let _ = std::fs::remove_file(&self.img);
		}
	}
}

#[template]
#[rstest]
#[case::le(harness(GOLDEN_LE.as_path(), false))]
#[case::be(harness(GOLDEN_BE.as_path(), false))]
fn all_images(harness: Harness) {}

#[cfg(feature = "fuse3")]
#[template]
#[rstest]
#[case::le(harness_rw(GOLDEN_LE.as_path()))]
#[case::be(harness_rw(GOLDEN_BE.as_path()))]
fn all_images_rw(harness: Harness) {}

/// Mount and unmount the golden image
#[apply(all_images)]
fn mount(#[case] harness: Harness) {
	drop(harness);
}

// TODO: find all files recursively
#[apply(all_images)]
fn contents(#[case] harness: Harness) {
	let d = &harness.d;
	let mut dir = nix::dir::Dir::open(
		d.path(),
		OFlag::O_DIRECTORY | OFlag::O_RDONLY,
		Mode::empty(),
	)
	.unwrap();

	let mut entries = dir
		.iter()
		.map(|x| x.unwrap())
		.map(|e| String::from_utf8(e.file_name().to_bytes().to_vec()).unwrap())
		.collect::<Vec<_>>();

	entries.sort();

	let mut expected = [
		".",
		"..",
		".snap",
		"dir1",
		"file1",
		"file3",
		"link1",
		"xattrs",
		"sparse",
		"sparse2",
		"sparse3",
		"xattrs2",
		"xattrs3",
		"long-link",
	];

	expected.sort();

	assert_eq!(entries, expected);
}

#[apply(all_images)]
fn read_direct(#[case] harness: Harness) {
	let d = &harness.d;

	let file = std::fs::read_to_string(d.path().join("file1")).unwrap();
	assert_eq!(&file, "This is a simple file.\n");
}

#[apply(all_images)]
fn read_indir1(#[case] harness: Harness) {
	let d = &harness.d;

	let file = std::fs::read_to_string(d.path().join("file3")).unwrap();
	file.lines().enumerate().for_each(|(i, l)| {
		let l = &l[0..15];
		assert_eq!(l, format!("{i:015x}"));
	});
}

// TODO: read_indir{2,3} pending #29

#[apply(all_images)]
fn readlink_short(#[case] harness: Harness) {
	let d = &harness.d;

	let link = std::fs::read_link(d.path().join("link1")).unwrap();
	assert_eq!(&link, Path::new("dir1/dir2/dir3/file2"));
}

#[apply(all_images)]
fn readlink_long(#[case] harness: Harness) {
	let d = &harness.d;

	let link = std::fs::read_link(d.path().join("long-link")).unwrap();
	let expected = (0..508).map(|_| "./").fold(String::new(), |a, x| a + x) + "//file1";

	assert_eq!(link, Path::new(&expected));
}

#[apply(all_images)]
fn statfs(#[case] harness: Harness) {
	let d = &harness.d;
	let sfs = nix::sys::statfs::statfs(d.path()).unwrap();

	assert_eq!(sfs.blocks(), 871);
	assert_eq!(sfs.blocks_free(), 430);
	assert_eq!(sfs.blocks_available(), 430);
	assert_eq!(sfs.files(), 1024);
	assert_eq!(sfs.files_free(), 1006);
	#[cfg(not(any(target_os = "openbsd", target_os = "macos")))]
	assert_eq!(sfs.maximum_name_length(), 255);

	#[cfg(target_os = "freebsd")]
	assert_eq!(sfs.block_size(), 4096);
}

#[apply(all_images)]
fn statvfs(#[case] harness: Harness) {
	let d = &harness.d;
	let svfs = nix::sys::statvfs::statvfs(d.path()).unwrap();

	assert_eq!(svfs.fragment_size(), 4096);
	assert_eq!(svfs.blocks(), 871);
	assert_eq!(svfs.files(), 1024);
	assert_eq!(svfs.files_free(), 1006);
	assert!(svfs.flags().contains(FsFlags::ST_RDONLY));
}

#[apply(all_images)]
fn non_existent(#[case] harness: Harness) {
	let d = &harness.d;

	let path = d.path().join("non-existent");

	assert_eq!(
		std::fs::metadata(path).unwrap_err().kind(),
		ErrorKind::NotFound
	);
}

// This tests both sparse files and 2nd level indirect block addressing
#[apply(all_images)]
fn sparse(#[case] harness: Harness) {
	let d = &harness.d;

	let mut file = File::open(d.path().join("sparse")).unwrap();
	let st = file.metadata().unwrap();

	assert_eq!(st.blocks(), 320);
	assert_eq!(st.size(), 134643712);

	file.seek(SeekFrom::Start((12 + 4096) * 32768)).unwrap();
	let mut buf = [0u8; 32768];
	file.read_exact(&mut buf).unwrap();
	let expected = [b'x'; 32768];
	assert_eq!(buf, expected);
}

#[apply(all_images)]
fn sparse_hole(#[case] harness: Harness) {
	let d = &harness.d;

	let mut file = File::open(d.path().join("sparse")).unwrap();
	file.seek(SeekFrom::Start((12 + 5) * 32768)).unwrap();
	let mut buf = [0u8; 32768];
	file.read_exact(&mut buf).unwrap();
	let expected = [0; 32768];
	assert_eq!(buf, expected);
}

// A sparse file with only a single fragment of data at the end
#[apply(all_images)]
fn sparse2(#[case] harness: Harness) {
	let d = &harness.d;

	let mut file = File::open(d.path().join("sparse2")).unwrap();
	let st = file.metadata().unwrap();

	assert_eq!(st.blocks(), 320);
	assert_eq!(st.size(), 134615040);

	file.seek(SeekFrom::Start((12 + 4096) * 32768)).unwrap();
	let mut buf = [0u8; 4096];
	file.read_exact(&mut buf).unwrap();
	let expected = [b'x'; 4096];
	assert_eq!(buf, expected);
}

// A sparse so large, it needs third level indirect block addressing.
#[apply(all_images)]
fn sparse3(#[case] harness: Harness) {
	let d = &harness.d;

	let mut file = File::open(d.path().join("sparse3")).unwrap();
	let st = file.metadata().unwrap();

	assert_eq!(st.blocks(), 448);
	assert_eq!(st.size(), 549890457600);

	file.seek(SeekFrom::Start((12 + 4096 + 4096 * 4096) * 32768))
		.unwrap();
	let mut buf = [0u8; 32768];
	file.read_exact(&mut buf).unwrap();
	let expected = [b'x'; 32768];
	assert_eq!(buf, expected);
}

// This checks, that issue #54 doesn't happen.
#[apply(all_images)]
fn sparse3_issue54(#[case] harness: Harness) {
	let d = &harness.d;

	let mut file = File::open(d.path().join("sparse3")).unwrap();
	file.seek(SeekFrom::Start(549883084800)).unwrap();
	let mut buf = [0u8; 128 * 1024];
	file.read_exact(&mut buf).unwrap();
	let expected = [0; 128 * 1024];
	assert_eq!(buf, expected);
}

#[cfg(not(target_os = "openbsd"))]
#[apply(all_images)]
fn listxattr(#[case] harness: Harness) {
	let d = &harness.d;

	let file = File::open(d.path().join("xattrs")).unwrap();
	let xattrs = file.list_xattr().unwrap().collect::<Vec<_>>();
	let expected = [OsStr::new("user.test")];
	assert_eq!(xattrs, expected);
}

#[cfg(target_os = "freebsd")]
#[apply(all_images)]
fn listxattr_size(#[case] harness: Harness) {
	let d = &harness.d;

	let file = File::open(d.path().join("xattrs")).unwrap();
	let num = unsafe {
		libc::extattr_list_fd(
			file.as_raw_fd(),
			libc::EXTATTR_NAMESPACE_USER,
			std::ptr::null_mut(),
			0,
		)
	};
	assert_eq!(num, 5); // strlen("test\0")
}

#[cfg(not(target_os = "openbsd"))]
#[apply(all_images)]
fn getxattr(#[case] harness: Harness) {
	let d = &harness.d;

	let file = File::open(d.path().join("xattrs")).unwrap();
	let data = file.get_xattr("user.test").unwrap().unwrap();
	let expected = b"testvalue";
	assert_eq!(data, expected);
}

#[cfg(target_os = "freebsd")]
#[apply(all_images)]
fn getxattr_size(#[case] harness: Harness) {
	let d = &harness.d;

	let file = File::open(d.path().join("xattrs")).unwrap();
	let expected = b"testvalue";

	// Can't use c"test" syntax, because the apply macro doesn't like it
	let name = CStr::from_bytes_until_nul(b"test\0").unwrap();
	let num = unsafe {
		libc::extattr_get_fd(
			file.as_raw_fd(),
			libc::EXTATTR_NAMESPACE_USER,
			name.as_ptr(),
			std::ptr::null_mut(),
			0,
		)
	};
	assert_eq!(num, expected.len() as isize);
}

#[cfg(not(target_os = "openbsd"))]
#[apply(all_images)]
fn noxattrs(#[case] harness: Harness) {
	let d = &harness.d;

	let file = File::open(d.path().join("file1")).unwrap();
	let xattrs = file.list_xattr().unwrap().collect::<Vec<_>>();
	assert_eq!(xattrs.len(), 0);
}

#[cfg(target_os = "freebsd")]
#[apply(all_images)]
fn noxattrs_list(#[case] harness: Harness) {
	let d = &harness.d;

	let file = File::open(d.path().join("file1")).unwrap();
	let num = unsafe {
		libc::extattr_list_fd(
			file.as_raw_fd(),
			libc::EXTATTR_NAMESPACE_USER,
			std::ptr::null_mut(),
			0,
		)
	};
	assert_eq!(num, 0);
}

#[cfg(target_os = "freebsd")]
#[apply(all_images)]
fn noxattrs_get(#[case] harness: Harness) {
	let d = &harness.d;

	let file = File::open(d.path().join("file1")).unwrap();
	let name = CStr::from_bytes_until_nul(b"test\0").unwrap();
	let num = unsafe {
		libc::extattr_get_fd(
			file.as_raw_fd(),
			libc::EXTATTR_NAMESPACE_USER,
			name.as_ptr(),
			std::ptr::null_mut(),
			0,
		)
	};
	assert_eq!(num, -1);
	assert_eq!(errno(), libc::ENOATTR);
}

#[cfg(not(target_os = "openbsd"))]
#[apply(all_images)]
fn many_xattrs(#[case] harness: Harness) {
	let d = &harness.d;
	let max = 2297;

	let file = File::open(d.path().join("xattrs2")).unwrap();
	let xattrs = file.list_xattr().unwrap().collect::<Vec<_>>();
	let expected = (1..=max)
		.map(|i| OsString::from(format!("user.attr{i}")))
		.collect::<Vec<_>>();
	assert_eq!(xattrs, expected);

	for i in 1..=max {
		let name = format!("user.attr{i}");
		let data = file.get_xattr(name).unwrap().unwrap();
		let expected = format!("value{i}");
		assert_eq!(data, expected.as_bytes());
	}
}

#[cfg(not(target_os = "openbsd"))]
#[apply(all_images)]
fn big_xattr(#[case] harness: Harness) {
	use std::io::Write;
	let d = &harness.d;

	let file = File::open(d.path().join("xattrs3")).unwrap();
	let data = file.get_xattr("user.big").unwrap().unwrap();
	let mut expected = (0..4000).fold(Vec::new(), |mut s, i| {
		writeln!(&mut s, "{i:015x}").unwrap();
		s
	});
	expected.pop(); // remove the trailing '\n'

	// first check for the size, to avoid spamming the output
	assert_eq!(data.len(), expected.len());
	assert_eq!(data, expected);
}

fn mkfile(path: &Path) -> File {
	File::options()
		.read(true)
		.write(true)
		.truncate(true)
		.create_new(true)
		.open(path)
		.unwrap()
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn new_file(#[case] harness: Harness) {
	let d = &harness.d;

	let path = d.path().join("new-file");
	mkfile(&path).write_all(b"Hello World").unwrap();
	assert_eq!(std::fs::read_to_string(path).unwrap(), "Hello World");
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn short_read_eof(#[case] harness: Harness) {
	let path = harness.d.path().join("short-read");
	let mut file = mkfile(&path);
	file.write_all(b"abc").unwrap();
	file.seek(SeekFrom::Start(1)).unwrap();
	let mut buf = [0xa5; 32];
	assert_eq!(file.read(&mut buf).unwrap(), 2);
	assert_eq!(&buf[..2], b"bc");
	assert!(buf[2..].iter().all(|&v| v == 0xa5));
	assert_eq!(file.read(&mut buf).unwrap(), 0);
	file.seek(SeekFrom::Start(100)).unwrap();
	assert_eq!(file.read(&mut buf).unwrap(), 0);
	file.set_len(32769).unwrap();
	file.seek(SeekFrom::Start(32767)).unwrap();
	assert_eq!(file.read(&mut buf).unwrap(), 2);
	assert_eq!(&buf[..2], &[0; 2]);
	assert_eq!(file.read(&mut buf).unwrap(), 0);
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn unlink_open_file(#[case] harness: Harness) {
	let path = harness.d.path().join("open-unlinked");
	let mut file = mkfile(&path);
	file.write_all(b"original").unwrap();
	let ino = file.metadata().unwrap().ino();
	fs::remove_file(&path).unwrap();
	assert!(!path.exists());
	assert_eq!(file.metadata().unwrap().nlink(), 0);
	let mut replacement = mkfile(&path);
	replacement.write_all(b"replacement").unwrap();
	assert_ne!(replacement.metadata().unwrap().ino(), ino);
	file.seek(SeekFrom::Start(0)).unwrap();
	let mut data = Vec::new();
	file.read_to_end(&mut data).unwrap();
	assert_eq!(data, b"original");
	file.write_all(b"!").unwrap();
	file.seek(SeekFrom::Start(0)).unwrap();
	data.clear();
	file.read_to_end(&mut data).unwrap();
	assert_eq!(data, b"original!");
	drop(file);
	assert_eq!(fs::read(&path).unwrap(), b"replacement");
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn rename_directory_and_replace(#[case] harness: Harness) {
	let root = harness.d.path();
	let left = root.join("rename-left");
	let right = root.join("rename-right");
	fs::create_dir(&left).unwrap();
	fs::create_dir(&right).unwrap();
	let source = left.join("source");
	let dest = right.join("dest");
	fs::create_dir(&source).unwrap();
	mkfile(&source.join("child"))
		.write_all(b"contents")
		.unwrap();
	let left_links = fs::metadata(&left).unwrap().nlink();
	let right_links = fs::metadata(&right).unwrap().nlink();
	fs::rename(&source, &dest).unwrap();
	assert!(!source.exists());
	assert_eq!(fs::read(dest.join("child")).unwrap(), b"contents");
	assert_eq!(
		fs::metadata(dest.join("..")).unwrap().ino(),
		fs::metadata(&right).unwrap().ino()
	);
	assert_eq!(fs::metadata(&left).unwrap().nlink(), left_links - 1);
	assert_eq!(fs::metadata(&right).unwrap().nlink(), right_links + 1);
	assert!(fs::rename(&right, dest.join("cycle")).is_err());
	fs::rename(&dest, &dest).unwrap();

	let nonempty = left.join("nonempty");
	fs::create_dir(&nonempty).unwrap();
	mkfile(&nonempty.join("guard")).write_all(b"guard").unwrap();
	assert!(fs::rename(&dest, &nonempty).is_err());
	assert_eq!(fs::read(nonempty.join("guard")).unwrap(), b"guard");
	assert_eq!(fs::read(dest.join("child")).unwrap(), b"contents");

	let empty = left.join("empty");
	fs::create_dir(&empty).unwrap();
	let left_links = fs::metadata(&left).unwrap().nlink();
	fs::rename(&dest, &empty).unwrap();
	assert_eq!(fs::metadata(&left).unwrap().nlink(), left_links);
	assert_eq!(fs::read(empty.join("child")).unwrap(), b"contents");
	assert_eq!(
		fs::metadata(empty.join("..")).unwrap().ino(),
		fs::metadata(&left).unwrap().ino()
	);

	let old = root.join("rename-old");
	let new = root.join("rename-new");
	mkfile(&old).write_all(b"source").unwrap();
	let mut held = mkfile(&new);
	held.write_all(b"destination").unwrap();
	fs::rename(&old, &new).unwrap();
	assert_eq!(fs::read(&new).unwrap(), b"source");
	held.seek(SeekFrom::Start(0)).unwrap();
	let mut contents = Vec::new();
	held.read_to_end(&mut contents).unwrap();
	assert_eq!(contents, b"destination");
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn hard_links_and_directory_counts(#[case] harness: Harness) {
	let root = harness.d.path();
	let original = root.join("hard-original");
	let alias = root.join("hard-alias");
	let mut file = mkfile(&original);
	file.write_all(b"first").unwrap();
	fs::hard_link(&original, &alias).unwrap();
	assert_eq!(
		fs::metadata(&alias).unwrap().ino(),
		file.metadata().unwrap().ino()
	);
	assert_eq!(file.metadata().unwrap().nlink(), 2);
	assert!(fs::hard_link(&original, &alias).is_err());
	assert_eq!(file.metadata().unwrap().nlink(), 2);
	fs::rename(&original, &alias).unwrap();
	assert!(original.exists());
	fs::remove_file(&original).unwrap();
	assert_eq!(file.metadata().unwrap().nlink(), 1);
	file.write_all(b"!").unwrap();
	assert_eq!(fs::read(&alias).unwrap(), b"first!");
	fs::remove_file(&alias).unwrap();
	assert_eq!(file.metadata().unwrap().nlink(), 0);
	drop(file);

	let before = fs::metadata(root).unwrap().nlink();
	let dir = root.join("hard-dir");
	fs::create_dir(&dir).unwrap();
	assert_eq!(fs::metadata(root).unwrap().nlink(), before + 1);
	assert_eq!(fs::metadata(&dir).unwrap().nlink(), 2);
	assert!(fs::hard_link(&dir, root.join("dir-alias")).is_err());
	assert!(fs::create_dir(&dir).is_err());
	assert_eq!(fs::metadata(root).unwrap().nlink(), before + 1);
	fs::remove_dir(&dir).unwrap();
	assert_eq!(fs::metadata(root).unwrap().nlink(), before);
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn cache_coherence(#[case] harness: Harness) {
	let path = harness.d.path().join("cache-coherence");
	let alias = harness.d.path().join("cache-alias");
	let mut writer = mkfile(&path);
	writer.write_all(b"abcdef").unwrap();
	fs::hard_link(&path, &alias).unwrap();
	let mut reader = File::open(&alias).unwrap();
	let mut data = [0; 6];
	reader.read_exact(&mut data).unwrap();
	assert_eq!(&data, b"abcdef");
	writer.seek(SeekFrom::Start(1)).unwrap();
	writer.write_all(b"XYZ").unwrap();
	reader.seek(SeekFrom::Start(0)).unwrap();
	reader.read_exact(&mut data).unwrap();
	assert_eq!(&data, b"aXYZef");
	writer.set_len(2).unwrap();
	assert_eq!(reader.metadata().unwrap().len(), 2);
	reader.seek(SeekFrom::Start(0)).unwrap();
	assert_eq!(reader.read(&mut data).unwrap(), 2);
	assert_eq!(&data[..2], b"aX");
	writer.set_len(6).unwrap();
	reader.seek(SeekFrom::Start(0)).unwrap();
	reader.read_exact(&mut data).unwrap();
	assert_eq!(&data, b"aX\0\0\0\0");
	fs::remove_file(&path).unwrap();
	assert_eq!(reader.metadata().unwrap().nlink(), 1);
	assert!(!path.exists());
	assert_eq!(fs::read(&alias).unwrap(), b"aX\0\0\0\0");
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn mutation_timestamps(#[case] harness: Harness) {
	let path = harness.d.path().join("timestamp-file");
	let mut file = mkfile(&path);
	let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
	file.set_times(fs::FileTimes::new().set_accessed(old).set_modified(old))
		.unwrap();
	assert_eq!(file.metadata().unwrap().modified().unwrap(), old);
	file.write_all(b"abc").unwrap();
	let written = file.metadata().unwrap();
	assert!(written.modified().unwrap() > old);
	assert!(written.ctime() > 1000);
	file.set_times(fs::FileTimes::new().set_modified(old))
		.unwrap();
	file.set_len(1).unwrap();
	assert!(file.metadata().unwrap().modified().unwrap() > old);

	file.set_times(fs::FileTimes::new().set_accessed(old))
		.unwrap();
	drop(file);
	let mut file = File::open(&path).unwrap();
	let mut data = [0; 1];
	file.read_exact(&mut data).unwrap();
	assert_eq!(&data, b"a");
	assert!(file.metadata().unwrap().accessed().unwrap() > old);
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn durable_sync_and_clean_shutdown(#[case] harness: Harness) {
	let path = harness.d.path().join("sync-file");
	let mut file = mkfile(&path);
	file.write_all(b"first").unwrap();
	file.sync_data().unwrap();
	{
		let mut disk = rufs::Ufs::open(&harness.img, false).unwrap();
		assert!(!disk.info().clean);
		let inr = disk
			.dir_lookup(rufs::InodeNum::ROOT, OsStr::new("sync-file"))
			.unwrap();
		let mut data = [0; 5];
		assert_eq!(disk.inode_read(inr, 0, &mut data).unwrap(), 5);
		assert_eq!(&data, b"first");
	}
	file.write_all(b"-second").unwrap();
	file.sync_all().unwrap();
	File::open(harness.d.path()).unwrap().sync_all().unwrap();
	let mut disk = rufs::Ufs::open(&harness.img, false).unwrap();
	let inr = disk
		.dir_lookup(rufs::InodeNum::ROOT, OsStr::new("sync-file"))
		.unwrap();
	let mut data = [0; 12];
	assert_eq!(disk.inode_read(inr, 0, &mut data).unwrap(), 12);
	assert_eq!(&data, b"first-second");
	assert!(!disk.info().clean);
	drop(file);
	drop(disk);
	// The harness additionally verifies a clean flag after daemon exit.
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn fragment_growth(#[case] harness: Harness) {
	let d = &harness.d;
	let path = d.path().join("fragment-first");
	let neighbor = d.path().join("fragment-neighbor");
	let fs = nix::sys::statvfs::statvfs(d.path())
		.unwrap()
		.fragment_size() as usize;
	let mut first = mkfile(&path);
	first.write_all(b"abc").unwrap();
	mkfile(&neighbor).write_all(b"neighbor").unwrap();

	// Write across a fragment boundary, leaving a zero-filled gap.
	first.seek(SeekFrom::Start(fs as u64)).unwrap();
	first.write_all(b"d").unwrap();
	let mut expected = vec![0; fs + 1];
	expected[..3].copy_from_slice(b"abc");
	expected[fs] = b'd';
	assert_eq!(fs::read(&path).unwrap(), expected);

	// Truncate and regrow inside the same block without exposing old bytes.
	first.set_len(3).unwrap();
	first.set_len((fs + 1) as u64).unwrap();
	expected[fs] = 0;
	assert_eq!(fs::read(&path).unwrap(), expected);
	assert_eq!(fs::read(&neighbor).unwrap(), b"neighbor");
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn sparse_write_and_growth(#[case] harness: Harness) {
	let path = harness.d.path().join("sparse-growth");
	let mut file = mkfile(&path);
	let bs = 32768u64; // Golden image geometry, both byte orders.
	file.set_len(14 * bs).unwrap();
	assert_eq!(file.metadata().unwrap().blocks(), 0);
	file.seek(SeekFrom::Start(12 * bs + 7)).unwrap();
	file.write_all(b"abc").unwrap();
	// One full indirect data block and its pointer table.
	assert_eq!(file.metadata().unwrap().blocks(), 2 * bs / 512);
	file.seek(SeekFrom::Start(11 * bs + 1)).unwrap();
	let mut data = vec![0xff; (2 * bs - 1) as usize];
	file.read_exact(&mut data).unwrap();
	assert!(data[..bs as usize + 6].iter().all(|&v| v == 0));
	assert_eq!(&data[bs as usize + 6..bs as usize + 9], b"abc");
	assert!(data[bs as usize + 9..].iter().all(|&v| v == 0));
	file.set_len(12 * bs + 8).unwrap();
	file.set_len(14 * bs).unwrap();
	file.seek(SeekFrom::Start(12 * bs + 7)).unwrap();
	let mut tail = [0xff; 8];
	file.read_exact(&mut tail).unwrap();
	assert_eq!(&tail, b"a\0\0\0\0\0\0\0");
	file.set_len(0).unwrap();
	assert_eq!(file.metadata().unwrap().blocks(), 0);
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn new_dir(#[case] harness: Harness) {
	let d = &harness.d;
	let path = d
		.path()
		.join("newdir1")
		.join("newdir2")
		.join("newdir3")
		.join("newdir4")
		.join("newdir5");
	std::fs::create_dir_all(path).unwrap();
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn fatdir(#[case] harness: Harness) {
	let d = &harness.d;

	let dir = d.path().join("newdir");
	std::fs::create_dir(&dir).unwrap();
	// TODO: increase image sizes, then increase 32 to 1024 (or more)
	for _ in 0..512 {
		let name = rand_str(12);
		let path = dir.join(name);
		mkfile(&path);
	}
}

/// rm -rf mp/*
#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn rm_rf_everything(#[case] harness: Harness) {
	let d = &harness.d;

	for ent in std::fs::read_dir(d).unwrap() {
		let ent = ent.unwrap();

		if ent.file_type().unwrap().is_dir() {
			std::fs::remove_dir_all(ent.path()).unwrap();
		} else {
			std::fs::remove_file(ent.path()).unwrap();
		}
	}
}

#[cfg(feature = "fuse3")]
#[apply(all_images_rw)]
fn symlink(#[case] harness: Harness) {
	let d = &harness.d;

	let path = d.path().join("link123");
	let target = Path::new("file1");
	std::os::unix::fs::symlink(target, &path).unwrap();

	assert_eq!(std::fs::read_link(path).unwrap(), target);
}

#[cfg(all(target_os = "linux", feature = "fuse3"))]
#[test]
fn posix_acl_mutation_inheritance_and_chmod() {
	use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

	// Linux ACL xattr encoding is little-endian regardless of UFS byte order.
	let make_acl = |owner: u16, group: u16, mask: u16, other: u16| {
		let mut value = 2u32.to_le_bytes().to_vec();
		for (tag, perm, id) in [
			(1u16, owner, u32::MAX),
			(2, 7, 12345),
			(4, group, u32::MAX),
			(16, mask, u32::MAX),
			(32, other, u32::MAX),
		] {
			value.extend_from_slice(&tag.to_le_bytes());
			value.extend_from_slice(&perm.to_le_bytes());
			value.extend_from_slice(&id.to_le_bytes());
		}
		value
	};
	let access = "system.posix_acl_access";
	let default = "system.posix_acl_default";
	for img in [GOLDEN_LE.as_path(), GOLDEN_BE.as_path()] {
		let h = harness_rw_flags(img, true);
		let dir = h.d.path().join("acl-parent");
		fs::create_dir(&dir).unwrap();
		fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
		let acl = make_acl(7, 5, 7, 0);
		xattr::set(&dir, default, &acl).unwrap();
		assert_eq!(xattr::get(&dir, default).unwrap().unwrap(), acl);
		let path = dir.join("child");
		let file = File::options()
			.create_new(true)
			.write(true)
			.mode(0o660)
			.open(&path)
			.unwrap();
		assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o660);
		assert_eq!(
			xattr::get(&path, access).unwrap().unwrap(),
			make_acl(6, 5, 6, 0)
		);
		assert_eq!(xattr::get(&path, default).unwrap(), None);
		fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
		assert_eq!(
			xattr::get(&path, access).unwrap().unwrap(),
			make_acl(6, 5, 4, 0)
		);
		xattr::set(&path, "user.keep", b"value").unwrap();
		xattr::set(&path, access, &make_acl(4, 5, 4, 0)).unwrap();
		assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o440);
		assert_eq!(xattr::get(&path, "user.keep").unwrap().unwrap(), b"value");
		xattr::remove(&path, access).unwrap();
		assert_eq!(xattr::get(&path, access).unwrap(), None);
		assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o440);
		let sub = dir.join("sub");
		fs::create_dir(&sub).unwrap();
		assert_eq!(xattr::get(&sub, default).unwrap().unwrap(), acl);
		xattr::remove(&dir, default).unwrap();
		assert_eq!(xattr::get(&dir, default).unwrap(), None);
		drop(file);
		drop(h);
	}
}
