use std::{
	collections::{BTreeMap, BTreeSet, VecDeque},
	fs::File,
	io::{self, BufRead, Read, Result as IoResult, Seek, SeekFrom, Write},
	path::Path,
	sync::{
		atomic::{AtomicBool, Ordering},
		Arc,
	},
	thread::JoinHandle,
	time::Instant,
};

pub trait Backend: Read + Write + Seek {}

impl<T: Read + Write + Seek> Backend for T {}

/// Wrap an error of the backend. The caller keeps its kind and cause, but its errno
/// (such as ENODATA for a medium error on Linux) is not taken for one of ours.
fn backend_err(e: io::Error) -> io::Error {
	io::Error::new(e.kind(), e)
}

// One append-only transaction. Pages in the two phases must be disjoint;
// a publication page must never be sent to the backend in phase one.
#[derive(Default)]
struct WriteEpoch {
	pos:             u64,
	publishing:      bool,
	prepare:         BTreeMap<u64, Vec<u8>>,
	publish:         BTreeMap<u64, Vec<u8>>,
	// Newly allocated indirect tables cannot be reached from the backing
	// image until this epoch publishes its existing-parent/inode links.
	detached_tables: BTreeSet<u64>,
}

// Exactly one immutable epoch may be in flight. Keeping its pages until
// join lets foreground reads see committed-in-memory data even while the
// worker is partway through a physical write. The worker owns no cursor
// or mutable filesystem state.
struct InFlight {
	epoch:      Arc<WriteEpoch>,
	generation: u64,
	success:    Arc<AtomicBool>,
	handle:     Option<JoinHandle<IoResult<()>>>,
}

impl InFlight {
	fn failed(&self) -> bool {
		self.handle.as_ref().is_some_and(|h| h.is_finished()) &&
			!self.success.load(Ordering::Acquire)
	}

	fn join(&mut self) -> IoResult<()> {
		self.handle
			.take()
			.expect("in-flight worker already joined")
			.join()
			.map_err(|_| io::Error::other("ordered writeback worker panicked"))?
	}
}

impl Drop for InFlight {
	fn drop(&mut self) {
		// Never detach a device writer, including on an aborted mount.
		// An uncommitted foreground epoch is discarded, not published.
		if let Some(handle) = self.handle.take() {
			let _ = handle.join();
		}
	}
}

#[cfg(unix)]
fn write_epoch_file(file: &File, epoch: &WriteEpoch) -> IoResult<()> {
	use std::os::unix::fs::FileExt;

	fn write_pages(file: &File, pages: &BTreeMap<u64, Vec<u8>>) -> IoResult<()> {
		let mut run = Vec::with_capacity(1024 * 1024);
		let mut start = 0;
		for (&pos, page) in pages {
			if !run.is_empty() && (pos != start + run.len() as u64 || run.len() >= 1024 * 1024) {
				file.write_all_at(&run, start).map_err(backend_err)?;
				run.clear();
			}
			if run.is_empty() {
				start = pos;
			}
			run.extend_from_slice(page);
		}
		if !run.is_empty() {
			file.write_all_at(&run, start).map_err(backend_err)?;
		}
		Ok(())
	}

	// Positioned writes on the cloned descriptor never move the foreground
	// seek cursor. The two fences are deliberately not combined.
	write_pages(file, &epoch.prepare)?;
	file.sync_data().map_err(backend_err)?;
	write_pages(file, &epoch.publish)?;
	file.sync_data().map_err(backend_err)
}

/// Block-level Abstraction Layer.
///
/// `BlockReader` maps random access reads and writes onto block operations.
pub struct BlockReader<T: Backend> {
	inner:           T,
	block:           Vec<u8>,
	idx:             usize,
	// Absolute start of a successfully filled, explicitly sought block.
	cached_start:    Option<u64>,
	// Small LRU of indirect-pointer pages, separate from streaming data.
	pointer_cache:   VecDeque<(u64, Vec<u8>)>,
	dirty:           bool,
	rw:              bool,
	// After a failed backend write its cursor and on-disk contents are uncertain.
	write_failed:    bool,
	write_epoch:     u64,
	// Only a successful durability fence advances this generation.
	durable_epoch:   std::cell::Cell<u64>,
	staged:          Option<WriteEpoch>,
	// The active overlay remains present (possibly empty) until the
	// worker is joined, so no write-through path can bypass it.
	inflight:        Option<InFlight>,
	#[cfg(unix)]
	async_file:      Option<Arc<File>>,
	writeback_limit: usize,
	// File-backed images require a real durability fence; memory fixtures
	// have no volatile device cache.
	fence:           Option<fn(&T) -> IoResult<()>>,
}

impl BlockReader<File> {
	pub fn open(path: &Path, rw: bool) -> IoResult<Self> {
		let file = File::options().read(true).write(rw).open(path)?;
		#[cfg(unix)]
		let bs = {
			use std::os::unix::fs::MetadataExt;
			file.metadata()?.blksize() as usize
		};
		// No st_blksize here; 4096 is the common page and sector size.
		#[cfg(not(unix))]
		let bs = 4096;
		let mut reader = BlockReader::new(file, bs, rw);
		reader.fence = Some(File::sync_data);
		Ok(reader)
	}

	/// Enable the experimental positional-I/O writer for file-backed images.
	/// Only Unix has the cursor-independent FileExt contract used here.
	#[cfg(unix)]
	pub(crate) fn enable_async_writeback(&mut self) -> IoResult<()> {
		if !self.rw || self.staged.is_some() || self.inflight.is_some() {
			return Err(io::Error::from_raw_os_error(libc::EINVAL));
		}
		self.async_file = Some(Arc::new(self.inner.try_clone().map_err(backend_err)?));
		Ok(())
	}

	/// Flush the underlying device, not just the userspace block buffer.
	pub fn sync_all(&self) -> IoResult<()> {
		self.sync_file(false)
	}

	/// Data and all filesystem metadata are bytes of the backing file.
	pub fn sync_data(&self) -> IoResult<()> {
		self.sync_file(true)
	}

	fn sync_file(&self, data_only: bool) -> IoResult<()> {
		self.check_write_state()?;
		if self.staged.is_some() || self.inflight.is_some() {
			return Err(io::Error::other("uncommitted allocation epoch"));
		}
		if self.dirty {
			return Err(io::Error::other("unsaved filesystem block"));
		}
		if self.rw {
			if data_only {
				self.inner.sync_data().map_err(backend_err)?;
			} else {
				self.inner.sync_all().map_err(backend_err)?;
			}
			self.durable_epoch.set(self.write_epoch);
		}
		Ok(())
	}
}

impl<T: Backend> BlockReader<T> {
	pub fn new(inner: T, bs: usize, rw: bool) -> Self {
		let block = vec![0u8; bs];
		Self {
			inner,
			block,
			idx: bs,
			cached_start: None,
			pointer_cache: VecDeque::new(),
			dirty: false,
			rw,
			write_failed: false,
			write_epoch: 0,
			durable_epoch: std::cell::Cell::new(0),
			staged: None,
			inflight: None,
			#[cfg(unix)]
			async_file: None,
			writeback_limit: 0,
			fence: None,
		}
	}

	fn check_write_state(&self) -> IoResult<()> {
		if self.write_failed || self.inflight.as_ref().is_some_and(InFlight::failed) {
			return Err(io::Error::other(
				"filesystem backend write failed; remount required",
			));
		}
		Ok(())
	}

	/// Make previous write-through operations durable before publishing
	/// dependent metadata. No pending userspace writes may exist here.
	pub(crate) fn ordering_barrier(&self) -> IoResult<()> {
		self.check_write_state()?;
		if self.staged.is_some() || self.inflight.is_some() {
			return Err(io::Error::other(
				"ordering barrier inside an allocation epoch",
			));
		}
		if self.dirty {
			return Err(io::Error::other("unsaved filesystem block"));
		}
		if self.rw {
			if let Some(fence) = self.fence {
				fence(&self.inner).map_err(backend_err)?;
			}
			self.durable_epoch.set(self.write_epoch);
		}
		Ok(())
	}

	/// Configure the soft memory ceiling for the opt-in append fast path.
	pub(crate) fn set_writeback_limit(&mut self, bytes: usize) {
		assert!(self.staged.is_none() && self.inflight.is_none());
		self.writeback_limit = bytes;
	}

	pub(crate) fn writeback_limit(&self) -> usize {
		self.writeback_limit
	}

	pub(crate) fn has_staged_writes(&self) -> bool {
		self.staged.is_some() || self.inflight.is_some()
	}

	pub(crate) fn staged_bytes(&self) -> usize {
		self.staged.as_ref().map_or(0, |epoch| {
			(epoch.prepare.len() + epoch.publish.len()) * self.block.len()
		})
	}

	// All calls in an epoch operate against the same coherent overlay.
	// Re-entering phase one is safe only for the restricted append path,
	// which never modifies a page holding an already published pointer.
	pub(crate) fn stage_prepare(&mut self) -> IoResult<()> {
		self.check_write_state()?;
		if !self.rw {
			return Err(io::Error::from_raw_os_error(libc::EROFS));
		}
		if let Some(epoch) = self.staged.as_mut() {
			epoch.publishing = false;
			return Ok(());
		}
		self.flush()?;
		let pos = self
			.inner
			.stream_position()
			.map_err(backend_err)?
			.checked_sub(self.buffered() as u64)
			.ok_or_else(|| io::Error::other("invalid backing cursor"))?;
		self.cached_start = None;
		self.idx = self.block.len();
		self.staged = Some(WriteEpoch {
			pos,
			..Default::default()
		});
		Ok(())
	}

	pub(crate) fn stage_publish(&mut self) {
		self.staged
			.as_mut()
			.expect("no allocation epoch")
			.publishing = true;
	}

	/// Register a new, fully initialized indirect table in this epoch.
	/// Only the allocator of an unreachable table may call this method.
	pub(crate) fn mark_detached_table(&mut self, pos: u64) {
		let epoch = self.staged.as_mut().expect("no allocation epoch");
		assert!(!epoch.publishing);
		assert!(epoch.detached_tables.insert(pos));
	}

	/// True only for a table created by the active epoch, never a frozen
	/// predecessor. All predecessor publications finish before our I/O.
	pub(crate) fn is_detached_table(&self, pos: u64) -> bool {
		self.staged
			.as_ref()
			.is_some_and(|epoch| epoch.detached_tables.contains(&pos))
	}

	fn load_staged_page(&mut self, start: u64) -> IoResult<()> {
		if self.cached_start == Some(start) {
			return Ok(());
		}
		self.cached_start = None;
		let epoch = self.staged.as_ref().expect("no allocation epoch");
		if let Some(page) = epoch
			.publish
			.get(&start)
			.or_else(|| epoch.prepare.get(&start))
			.or_else(|| {
				self.inflight.as_ref().and_then(|flight| {
					flight
						.epoch
						.publish
						.get(&start)
						.or_else(|| flight.epoch.prepare.get(&start))
				})
			}) {
			self.block.copy_from_slice(page);
		} else {
			self.inner
				.seek(SeekFrom::Start(start))
				.map_err(backend_err)?;
			// Never manufacture missing metadata while preparing a commit.
			self.inner
				.read_exact(&mut self.block)
				.map_err(backend_err)?;
		}
		self.cached_start = Some(start);
		Ok(())
	}

	fn write_staged(&mut self, buf: &[u8]) -> IoResult<usize> {
		self.check_write_state()?;
		let epoch = self.staged.as_ref().expect("no allocation epoch");
		let pos = epoch.pos;
		let bs = self.block.len() as u64;
		let start = pos / bs * bs;
		let off = (pos - start) as usize;
		let n = buf.len().min(self.block.len() - off);
		if n == 0 {
			return Ok(0);
		}
		// Reject cross-phase page aliasing before modifying the overlay.
		let conflict = if epoch.publishing {
			epoch.prepare.contains_key(&start)
		} else {
			epoch.publish.contains_key(&start)
		};
		if conflict {
			return Err(io::Error::other("allocation epoch phase page overlap"));
		}
		if off != 0 || n != self.block.len() {
			self.load_staged_page(start)?;
		}
		self.invalidate_pointer_cache(start, self.block.len());
		self.block[off..off + n].copy_from_slice(&buf[..n]);
		self.cached_start = Some(start);
		let epoch = self.staged.as_mut().expect("no allocation epoch");
		let pages = if epoch.publishing {
			&mut epoch.publish
		} else {
			&mut epoch.prepare
		};
		pages.insert(start, self.block.clone());
		epoch.pos = pos
			.checked_add(n as u64)
			.ok_or_else(|| io::Error::other("cursor overflow"))?;
		self.write_epoch = self.write_epoch.wrapping_add(1);
		Ok(n)
	}

	// Sorted, bounded contiguous runs reduce seeks and writes. These are
	// full backing pages, so no read-modify-write is needed.
	fn write_staged_pages(&mut self, pages: BTreeMap<u64, Vec<u8>>) -> IoResult<()> {
		let mut run = Vec::new();
		let mut start = 0;
		for (pos, page) in pages {
			if !run.is_empty() && (pos != start + run.len() as u64 || run.len() >= 1024 * 1024) {
				self.write_aligned_at(start, &run)?;
				run.clear();
			}
			if run.is_empty() {
				start = pos;
			}
			run.extend_from_slice(&page);
		}
		if !run.is_empty() {
			self.write_aligned_at(start, &run)?;
		}
		Ok(())
	}

	/// Join the preceding epoch before issuing another physical writer or
	/// a conflicting synchronous operation. Never credit the active epoch
	/// as durable: it may have advanced the generation while I/O ran.
	pub(crate) fn wait_inflight(&mut self, reason: &str) -> IoResult<()> {
		let Some(mut flight) = self.inflight.take() else {
			return self.check_write_state();
		};
		let start = Instant::now();
		let result = flight.join();
		log::info!(
			"writeback_wait reason={reason} elapsed_ms={} success={}",
			start.elapsed().as_millis(),
			result.is_ok()
		);
		if result.is_ok() {
			self.durable_epoch.set(flight.generation);
		} else {
			self.write_failed = true;
		}
		result?;
		self.check_write_state()
	}

	/// Start a threshold commit, or report that this backend uses the
	/// synchronous path. At most one frozen and one active epoch exist.
	pub(crate) fn submit_staged(&mut self) -> IoResult<bool> {
		#[cfg(unix)]
		if let Some(file) = self.async_file.clone() {
			self.start_async_commit(move |epoch| write_epoch_file(&file, epoch))?;
			return Ok(true);
		}
		Ok(false)
	}

	#[cfg(unix)]
	fn start_async_commit(
		&mut self,
		write: impl FnOnce(&WriteEpoch) -> IoResult<()> + Send + 'static,
	) -> IoResult<()> {
		// Backpressure: never let a third epoch accumulate or allow
		// publication from epoch N+1 before both fences of epoch N.
		self.wait_inflight("threshold")?;
		self.check_write_state()?;
		if self.dirty {
			return Err(io::Error::other(
				"unsaved filesystem block at async submission",
			));
		}
		let bytes = self.staged_bytes();
		if bytes == 0 {
			return Ok(());
		}
		let epoch = self.staged.take().expect("nonempty allocation epoch");
		let pos = epoch.pos;
		let epoch = Arc::new(epoch);
		let worker_epoch = Arc::clone(&epoch);
		let success = Arc::new(AtomicBool::new(false));
		let worker_success = Arc::clone(&success);
		let limit = self.writeback_limit;
		let handle = std::thread::Builder::new()
			.name("ufs-writeback".into())
			.spawn(move || {
				let start = Instant::now();
				let result = write(&worker_epoch);
				worker_success.store(result.is_ok(), Ordering::Release);
				log::info!(
					"writeback_commit reason=threshold bytes={bytes} limit={limit} elapsed_ms={} success={}",
					start.elapsed().as_millis(), result.is_ok()
				);
				result
			});
		let handle = match handle {
			Ok(handle) => handle,
			Err(e) => {
				// No retry or publication after a failed submission.
				self.write_failed = true;
				return Err(e);
			}
		};
		self.inflight = Some(InFlight {
			epoch,
			generation: self.write_epoch,
			success,
			handle: Some(handle),
		});
		// Preserve the logical cursor but reset the phase maps. Reads and
		// partial-page writes now prefer active > frozen > backing.
		self.staged = Some(WriteEpoch {
			pos,
			..Default::default()
		});
		self.cached_start = None;
		self.idx = self.block.len();
		Ok(())
	}

	/// Durably commit prerequisites first, then references. A failure
	/// permanently poisons this backend; no later retry may publish pages.
	pub(crate) fn commit_staged(&mut self) -> IoResult<()> {
		self.wait_inflight("drain")?;
		self.check_write_state()?;
		let Some(epoch) = self.staged.take() else {
			return Ok(());
		};
		self.cached_start = None;
		self.idx = self.block.len();
		let prepared = epoch.prepare.len();
		let published = epoch.publish.len();
		let result = (|| {
			if prepared != 0 || published != 0 {
				self.write_staged_pages(epoch.prepare)?;
				self.ordering_barrier()?;
				self.write_staged_pages(epoch.publish)?;
				self.ordering_barrier()?;
				log::debug!("ordered append commit: {prepared} prerequisite pages, {published} publication pages");
			}
			self.seek(SeekFrom::Start(epoch.pos))?;
			Ok(())
		})();
		if result.is_err() {
			self.write_failed = true;
		}
		result
	}

	/// A close-time flush can be skipped only if no writes have occurred
	/// since a successful fence and there is no pending overlay.
	pub(crate) fn needs_sync(&self) -> IoResult<bool> {
		self.check_write_state()?;
		Ok(self.rw &&
			(self.dirty ||
				self.staged.is_some() ||
				self.inflight.is_some() ||
				self.write_epoch != self.durable_epoch.get()))
	}

	pub(crate) fn write_epoch(&self) -> u64 {
		self.write_epoch
	}

	pub(crate) fn requires_write_session(&self) -> bool {
		self.fence.is_some()
	}

	pub fn write_enabled(&self) -> bool {
		self.rw
	}

	fn refill(&mut self) -> IoResult<()> {
		if self.dirty {
			panic!("Cannot refill dirty BlockReader");
		}
		// Nothing is buffered until the read succeeds. Sequential refills
		// and failed reads invalidate the explicit seek cache.
		self.cached_start = None;
		self.idx = self.block.len();
		self.block.fill(0u8);
		let mut num = 0;
		while num < self.block.len() {
			match self
				.inner
				.read(&mut self.block[num..])
				.map_err(backend_err)?
			{
				0 => break,
				n => num += n,
			}
		}
		if num < self.block.len() {
			log::error!("BlockReader::refill(): num={num}, eof?");
		}
		self.idx = 0;
		Ok(())
	}

	fn buffered(&self) -> usize {
		self.block.len() - self.idx
	}

	fn refill_if_empty(&mut self) -> IoResult<()> {
		self.check_write_state()?;
		if self.buffered() == 0 {
			self.refill()?;
		}
		Ok(())
	}

	// Every backing write (including a staged one) invalidates only the
	// pointer pages it overlaps. This also covers freed/reused extents and
	// writes through paths that do not know a block once held pointers.
	fn invalidate_pointer_cache(&mut self, pos: u64, len: usize) {
		let bs = self.block.len() as u64;
		let end = pos.saturating_add(len as u64);
		self.pointer_cache
			.retain(|(start, _)| *start >= end || start.saturating_add(bs) <= pos);
	}

	/// Bulk aligned read without the per-page seek/refill path. When an
	/// allocation epoch exists, read through its coherent overlay instead.
	pub(crate) fn read_aligned_at(&mut self, pos: u64, data: &mut [u8]) -> IoResult<()> {
		self.check_write_state()?;
		assert!(pos.is_multiple_of(self.blksize() as u64));
		assert!(data.len().is_multiple_of(self.blksize()));
		if data.is_empty() {
			return Ok(());
		}
		if self.staged.is_some() {
			self.seek(SeekFrom::Start(pos))?;
			return self.read_exact(data);
		}
		self.flush()?;
		self.cached_start = None;
		self.idx = self.block.len();
		self.inner.seek(SeekFrom::Start(pos)).map_err(backend_err)?;
		self.inner.read_exact(data).map_err(backend_err)
	}

	/// Read an indirect pointer using a bounded LRU of backing pages.
	/// This is an absolute lookup; callers must not depend on the cursor
	/// after it. Cache only the requested page, not an entire large table.
	pub(crate) fn read_pointer_at(&mut self, pos: u64, data: &mut [u8; 8]) -> IoResult<()> {
		self.check_write_state()?;
		let bs = self.blksize();
		let start = pos / bs as u64 * bs as u64;
		let off = (pos - start) as usize;
		if bs - off < data.len() {
			self.seek(SeekFrom::Start(pos))?;
			return self.read_exact(data);
		}
		if let Some(index) = self
			.pointer_cache
			.iter()
			.position(|(addr, _)| *addr == start)
		{
			let page = self.pointer_cache.remove(index).expect("valid cache index");
			data.copy_from_slice(&page.1[off..off + 8]);
			self.pointer_cache.push_back(page);
		} else {
			let mut page = vec![0; bs];
			self.read_aligned_at(start, &mut page)?;
			data.copy_from_slice(&page[off..off + 8]);
			if self.pointer_cache.len() == 16 {
				self.pointer_cache.pop_front();
			}
			self.pointer_cache.push_back((start, page));
		}
		Ok(())
	}

	// A complete, aligned overwrite needs no read-modify-write. Keep the
	// write-through contract and poison the backend on an uncertain write.
	pub(crate) fn write_aligned_at(&mut self, pos: u64, data: &[u8]) -> IoResult<()> {
		self.check_write_state()?;
		if !self.rw {
			return Err(io::Error::from_raw_os_error(libc::EROFS));
		}
		assert!(pos.is_multiple_of(self.blksize() as u64));
		assert!(data.len().is_multiple_of(self.blksize()));
		if data.is_empty() {
			return Ok(());
		}
		if self.staged.is_some() {
			self.seek(SeekFrom::Start(pos))?;
			return self.write_all(data);
		}
		self.flush()?;
		self.invalidate_pointer_cache(pos, data.len());
		self.cached_start = None;
		self.idx = self.block.len();
		self.write_epoch = self.write_epoch.wrapping_add(1);
		let result = (|| {
			self.inner.seek(SeekFrom::Start(pos)).map_err(backend_err)?;
			self.inner.write_all(data).map_err(backend_err)
		})();
		if let Err(e) = result {
			self.write_failed = true;
			log::error!("aligned backend write failed: {e}");
			return Err(e);
		}
		Ok(())
	}

	/// Get the underlying block size.
	pub fn blksize(&self) -> usize {
		self.block.len()
	}
}

impl<T: Backend> Read for BlockReader<T> {
	fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
		if self.staged.is_some() {
			let page = self.fill_buf()?;
			let n = buf.len().min(page.len());
			buf[..n].copy_from_slice(&page[..n]);
			self.consume(n);
			return Ok(n);
		}
		self.refill_if_empty()?;
		let num = buf.len().min(self.buffered());
		let buf = &mut buf[0..num];
		buf.copy_from_slice(&self.block[self.idx..(self.idx + num)]);
		self.idx += num;
		Ok(num)
	}
}

impl<T: Backend> Write for BlockReader<T> {
	fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
		if !self.rw {
			panic!(
				"BUG: BlockReader::write() should never be called when the medium is not writable"
			);
		}
		if self.staged.is_some() {
			return self.write_staged(buf);
		}
		self.refill_if_empty()?;
		let num = buf.len().min(self.buffered());
		self.block[self.idx..(self.idx + num)].copy_from_slice(&buf[0..num]);
		self.idx += num;
		self.dirty = true;
		self.flush()?;
		Ok(num)
	}

	fn flush(&mut self) -> IoResult<()> {
		self.check_write_state()?;
		if !self.dirty {
			return Ok(());
		}

		self.write_epoch = self.write_epoch.wrapping_add(1);
		let result = (|| -> IoResult<()> {
			let start = self
				.inner
				.seek(SeekFrom::Current(-(self.block.len() as i64)))
				.map_err(backend_err)?;
			self.invalidate_pointer_cache(start, self.block.len());
			// write_all detects zero-progress/short writes and retries EINTR.
			self.inner.write_all(&self.block).map_err(backend_err)
		})();
		if let Err(e) = result {
			// Do not retry using a cursor that may have advanced partway through
			// a block. Stop all subsequent backend operations on this mount.
			self.write_failed = true;
			log::error!("filesystem backend write failed: {e}");
			return Err(e);
		}
		self.dirty = false;
		Ok(())
	}
}

impl<T: Backend> BufRead for BlockReader<T> {
	fn fill_buf(&mut self) -> IoResult<&[u8]> {
		self.check_write_state()?;
		if let Some(epoch) = self.staged.as_ref() {
			let pos = epoch.pos;
			let bs = self.block.len() as u64;
			let start = pos / bs * bs;
			self.load_staged_page(start)?;
			return Ok(&self.block[(pos - start) as usize..]);
		}
		self.refill_if_empty()?;
		Ok(&self.block[self.idx..])
	}

	fn consume(&mut self, amt: usize) {
		if let Some(epoch) = self.staged.as_mut() {
			assert!(amt as u64 <= self.block.len() as u64 - epoch.pos % self.block.len() as u64);
			epoch.pos += amt as u64;
			return;
		}
		assert!(amt <= self.buffered());
		self.idx += amt;
	}
}

impl<T: Backend> Seek for BlockReader<T> {
	fn seek(&mut self, pos: SeekFrom) -> IoResult<u64> {
		self.check_write_state()?;
		if let Some(epoch) = self.staged.as_mut() {
			let next = match pos {
				SeekFrom::Start(pos) => Some(pos),
				SeekFrom::Current(delta) => epoch.pos.checked_add_signed(delta),
				SeekFrom::End(_) => None,
			}
			.ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
			epoch.pos = next;
			return Ok(next);
		}
		let bs = self.blksize() as u64;
		match pos {
			SeekFrom::Start(pos) => {
				self.flush()?;
				let aligned = pos / bs * bs;
				if self.cached_start == Some(aligned) {
					self.idx = (pos - aligned) as usize;
					return Ok(pos);
				}
				self.cached_start = None;
				self.idx = self.block.len();
				let real = self
					.inner
					.seek(SeekFrom::Start(aligned))
					.map_err(backend_err)?;
				let rem = pos - real;
				assert!(rem < bs);

				self.refill()?;
				self.cached_start = Some(real);
				self.idx = rem as usize;

				Ok(real + rem)
			}
			SeekFrom::Current(offset) => {
				let real = self.inner.stream_position().map_err(backend_err)?;
				let cur = real
					.checked_sub(self.buffered() as u64)
					.ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
				let target = cur
					.checked_add_signed(offset)
					.ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
				if self.idx < self.blksize() {
					let start = cur - self.idx as u64;
					if target >= start && target < real {
						self.idx = (target - start) as usize;
						return Ok(target);
					}
				}
				// A direct transfer leaves no valid buffered page, even
				// when seeking backwards into the preceding block.
				if offset == 0 {
					Ok(cur)
				} else {
					self.seek(SeekFrom::Start(target))
				}
			}
			SeekFrom::End(_) => todo!("SeekFrom::End()"),
		}
	}
}

#[cfg(test)]
mod t {
	use super::*;

	const FSIZE: u64 = 8 << 20;

	fn harness(rw: bool) -> BlockReader<File> {
		let f = tempfile::NamedTempFile::new().unwrap();
		f.as_file().set_len(FSIZE).unwrap();
		let br = BlockReader::open(f.path(), rw).unwrap();
		let bs = br.blksize();
		assert!(
			FSIZE > 2 * bs as u64,
			"(FSIZE < 2 * bs) failed; FISZE = {FSIZE}, bs = {bs}"
		);
		br
	}

	mod write {
		use super::*;

		#[test]
		fn simple_write() {
			let mut br = harness(true);
			let bs = br.blksize();
			let pos = bs + (bs >> 2);
			let mut buf = vec![0x55u8; bs];
			br.seek(SeekFrom::Start(pos as u64)).unwrap();
			br.write_all(&buf).unwrap();
			buf.fill(0);
			br.seek(SeekFrom::Start(pos as u64)).unwrap();
			br.read_exact(&mut buf).unwrap();
			assert_eq!(buf, vec![0x55u8; bs]);
		}
	}

	mod seek {
		use super::*;

		/// Seeking to SeekFrom::Current(0) should refill the internal buffer but otherwise be a
		/// no-op.
		#[test]
		#[allow(clippy::seek_from_current)] // That's the whole point of the test
		fn current_0() {
			let mut br = harness(false);
			let bs = br.blksize();
			let pos = bs + (bs >> 2);
			br.seek(SeekFrom::Start(pos as u64)).unwrap();
			let idx = br.idx;
			let real_pos = br.inner.stream_position().unwrap();

			br.seek_relative(0).unwrap();
			assert_eq!(real_pos, br.inner.stream_position().unwrap());
			assert_eq!(idx, br.idx);
		}

		/// Seek to a negative offset from current
		#[test]
		fn current_neg() {
			let mut br = harness(false);
			let bs = br.blksize();
			let initial = bs + (bs >> 2);
			br.seek(SeekFrom::Start(initial as u64)).unwrap();
			let idx = br.idx as u64;
			let real_pos = br.inner.stream_position().unwrap();

			br.seek_relative(-1).unwrap();
			assert_eq!(
				real_pos + idx - 1,
				br.inner.stream_position().unwrap() + br.idx as u64
			);
		}

		/// Seek to a negative absolute offset using SeekFrom::Current
		#[test]
		fn current_neg_neg() {
			let mut br = harness(false);
			let bs = br.blksize();
			let initial = bs + (bs >> 2);
			br.seek(SeekFrom::Start(initial as u64)).unwrap();

			let e = br.seek_relative(-2 * initial as i64).unwrap_err();
			assert_eq!(libc::EINVAL, e.raw_os_error().unwrap());
		}

		/// Seek to a small positive offset from current, within the current block
		#[test]
		fn current_pos_incr() {
			let mut br = harness(false);
			let bs = br.blksize();
			let initial = bs + (bs >> 2);
			br.seek(SeekFrom::Start(initial as u64)).unwrap();
			let idx = br.idx as u64;
			let real_pos = br.inner.stream_position().unwrap();

			br.seek_relative(1).unwrap();
			assert_eq!(
				real_pos + idx + 1,
				br.inner.stream_position().unwrap() + br.idx as u64
			);
		}

		/// Seek to a large positive offset from current
		#[test]
		fn current_pos_large() {
			let mut br = harness(false);
			let bs = br.blksize();
			let initial = bs + (bs >> 2);
			br.seek(SeekFrom::Start(initial as u64)).unwrap();
			let idx = br.idx as u64;
			let real_pos = br.inner.stream_position().unwrap();

			br.seek_relative(bs as i64).unwrap();
			assert_eq!(
				real_pos + idx + bs as u64,
				br.inner.stream_position().unwrap() + br.idx as u64
			);
		}
	}

	struct Failing;

	impl Read for Failing {
		fn read(&mut self, _buf: &mut [u8]) -> IoResult<usize> {
			Err(io::Error::from_raw_os_error(61))
		}
	}

	impl Write for Failing {
		fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
			Ok(buf.len())
		}

		fn flush(&mut self) -> IoResult<()> {
			Ok(())
		}
	}

	impl Seek for Failing {
		fn seek(&mut self, _pos: SeekFrom) -> IoResult<u64> {
			Ok(0)
		}
	}

	struct ShortWriter {
		data:      io::Cursor<Vec<u8>>,
		remaining: usize,
	}

	impl Read for ShortWriter {
		fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
			self.data.read(buf)
		}
	}

	impl Write for ShortWriter {
		fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
			let n = self.remaining.min(buf.len());
			let n = self.data.write(&buf[..n])?;
			self.remaining -= n;
			Ok(n)
		}

		fn flush(&mut self) -> IoResult<()> {
			Ok(())
		}
	}

	impl Seek for ShortWriter {
		fn seek(&mut self, pos: SeekFrom) -> IoResult<u64> {
			self.data.seek(pos)
		}
	}

	#[test]
	fn partial_backend_write_is_fatal() {
		let mut br = BlockReader::new(
			ShortWriter {
				data:      io::Cursor::new(vec![0; 1024]),
				remaining: 128,
			},
			512,
			true,
		);
		assert_eq!(
			br.write(&[7; 512]).unwrap_err().kind(),
			io::ErrorKind::WriteZero
		);
		assert!(br.dirty);
		assert!(br.write_failed);
		assert!(br.flush().is_err());
		assert!(br.seek(SeekFrom::Start(512)).is_err());
		assert!(br.write(&[1]).is_err());
		assert!(br.read(&mut [0; 1]).is_err());
	}

	#[test]
	fn aligned_overwrite_needs_no_read_and_invalidates_cache() {
		let mut br = BlockReader::new(
			Flaky {
				data: io::Cursor::new(vec![0xa5; 2048]),
				fail: false,
			},
			512,
			true,
		);
		br.seek(SeekFrom::Start(512)).unwrap();
		br.inner.fail = true;
		br.write_aligned_at(512, &[0x55; 1024]).unwrap();
		assert_eq!(br.write_epoch(), 1);
		br.inner.fail = false;
		br.seek(SeekFrom::Start(512)).unwrap();
		let mut data = [0; 1024];
		br.read_exact(&mut data).unwrap();
		assert_eq!(data, [0x55; 1024]);
		assert_eq!(&br.inner.data.get_ref()[..512], &[0xa5; 512]);
		assert_eq!(&br.inner.data.get_ref()[1536..], &[0xa5; 512]);

		let mut br = BlockReader::new(
			ShortWriter {
				data:      io::Cursor::new(vec![0; 1024]),
				remaining: 128,
			},
			512,
			true,
		);
		assert!(br.write_aligned_at(0, &[7; 512]).is_err());
		assert!(br.write_failed);
		assert!(br.seek(SeekFrom::Start(0)).is_err());
	}

	#[test]
	fn staged_pages_are_coherent_and_never_publish_before_fence() {
		use std::cell::RefCell;
		struct Disk {
			data:   io::Cursor<Vec<u8>>,
			events: RefCell<Vec<u64>>,
		}
		impl Read for Disk {
			fn read(&mut self, out: &mut [u8]) -> IoResult<usize> {
				self.data.read(out)
			}
		}
		impl Write for Disk {
			fn write(&mut self, data: &[u8]) -> IoResult<usize> {
				self.events.borrow_mut().push(self.data.position());
				self.data.write(data)
			}

			fn flush(&mut self) -> IoResult<()> {
				Ok(())
			}
		}
		impl Seek for Disk {
			fn seek(&mut self, pos: SeekFrom) -> IoResult<u64> {
				self.data.seek(pos)
			}
		}
		let mut br = BlockReader::new(
			Disk {
				data:   io::Cursor::new(vec![0xa5; 4096]),
				events: RefCell::new(Vec::new()),
			},
			512,
			true,
		);
		br.fence = Some(|d| {
			d.events.borrow_mut().push(u64::MAX);
			Ok(())
		});
		br.stage_prepare().unwrap();
		br.write_aligned_at(1024, &[7; 1024]).unwrap();
		br.stage_publish();
		br.seek(SeekFrom::Start(12)).unwrap();
		br.write_all(&[1; 8]).unwrap();
		br.stage_prepare().unwrap();
		br.seek(SeekFrom::Start(1024 + 3)).unwrap();
		br.write_all(&[9]).unwrap();
		br.seek(SeekFrom::Start(13)).unwrap();
		assert!(br.write_all(&[0]).is_err());
		let mut data = [0; 8];
		br.seek(SeekFrom::Start(12)).unwrap();
		br.read_exact(&mut data).unwrap();
		assert_eq!(data, [1; 8]);
		assert!(br.inner.events.borrow().is_empty());
		assert_eq!(br.inner.data.get_ref()[12], 0xa5);
		assert_eq!(br.staged_bytes(), 1536);
		assert!(br.ordering_barrier().is_err());
		br.commit_staged().unwrap();
		assert_eq!(*br.inner.events.borrow(), [1024, u64::MAX, 0, u64::MAX]);
		assert_eq!(&br.inner.data.get_ref()[12..20], &[1; 8]);
		assert_eq!(br.inner.data.get_ref()[1027], 9);
		assert_eq!(br.inner.data.get_ref()[11], 0xa5);
		assert!(!br.has_staged_writes());
	}

	#[cfg(unix)]
	#[test]
	fn async_epochs_overlay_and_preserve_cursor_and_generation() {
		let mut br = harness(true);
		let bs = br.blksize();
		br.set_writeback_limit(bs * 2);
		br.enable_async_writeback().unwrap();
		br.stage_prepare().unwrap();
		br.write_aligned_at(bs as u64, &vec![1; bs]).unwrap();
		br.stage_publish();
		br.seek(SeekFrom::Start(0)).unwrap();
		br.write_all(&[2; 8]).unwrap();
		let generation = br.write_epoch();
		let file = br.inner.try_clone().unwrap();
		let (release, gate) = std::sync::mpsc::channel();
		// The gate makes the overlap deterministic; no timing assumptions.
		br.start_async_commit(move |epoch| {
			gate.recv().map_err(io::Error::other)?;
			write_epoch_file(&file, epoch)
		})
		.unwrap();
		assert!(br.inflight.is_some());
		assert_eq!(br.staged_bytes(), 0);
		assert_eq!(br.stream_position().unwrap(), 8);
		let mut out = vec![0; bs];
		br.read_aligned_at(bs as u64, &mut out).unwrap();
		assert_eq!(out, vec![1; bs]);
		let mut pointer = [0; 8];
		br.read_pointer_at(0, &mut pointer).unwrap();
		assert_eq!(pointer, [2; 8]);
		br.stage_prepare().unwrap();
		br.write_aligned_at(2 * bs as u64, &vec![3; bs]).unwrap();
		br.stage_publish();
		// Partial page update must start from the frozen publication page.
		br.seek(SeekFrom::Start(8)).unwrap();
		br.write_all(&[4; 8]).unwrap();
		br.read_pointer_at(0, &mut pointer).unwrap();
		assert_eq!(pointer, [2; 8]);
		br.read_pointer_at(8, &mut pointer).unwrap();
		assert_eq!(pointer, [4; 8]);
		release.send(()).unwrap();
		br.wait_inflight("test").unwrap();
		assert_eq!(br.durable_epoch.get(), generation);
		assert!(br.needs_sync().unwrap());
		br.submit_staged().unwrap();
		br.commit_staged().unwrap();
		assert!(!br.needs_sync().unwrap());
		assert!(!br.has_staged_writes());
		br.read_aligned_at(0, &mut out).unwrap();
		assert_eq!(
			&out[..16],
			&[2, 2, 2, 2, 2, 2, 2, 2, 4, 4, 4, 4, 4, 4, 4, 4]
		);
		br.read_aligned_at(2 * bs as u64, &mut out).unwrap();
		assert_eq!(out, vec![3; bs]);
	}

	#[cfg(unix)]
	#[test]
	fn async_failure_never_publishes_successor() {
		use std::os::unix::fs::FileExt;
		let mut br = harness(true);
		let bs = br.blksize();
		br.enable_async_writeback().unwrap();
		br.stage_prepare().unwrap();
		br.write_aligned_at(bs as u64, &vec![1; bs]).unwrap();
		br.stage_publish();
		br.seek(SeekFrom::Start(0)).unwrap();
		br.write_all(&[2; 8]).unwrap();
		let (release, gate) = std::sync::mpsc::channel();
		br.start_async_commit(move |_| {
			gate.recv().map_err(io::Error::other)?;
			Err(io::Error::other(
				"injected worker failure before publication",
			))
		})
		.unwrap();
		br.stage_prepare().unwrap();
		br.write_aligned_at(2 * bs as u64, &vec![3; bs]).unwrap();
		br.stage_publish();
		br.seek(SeekFrom::Start(8)).unwrap();
		br.write_all(&[4; 8]).unwrap();
		release.send(()).unwrap();
		assert!(br.submit_staged().is_err());
		assert!(br.commit_staged().is_err());
		assert!(br.needs_sync().is_err());
		let mut out = vec![9; 3 * bs];
		br.inner.read_exact_at(&mut out, 0).unwrap();
		assert!(out.iter().all(|&v| v == 0));
	}

	#[test]
	fn durability_generation_tracks_writes_and_successful_fences() {
		let mut br = BlockReader::new(io::Cursor::new(vec![0; 4096]), 512, true);
		assert!(!br.needs_sync().unwrap());
		br.write_aligned_at(512, &[1; 512]).unwrap();
		assert!(br.needs_sync().unwrap());
		br.ordering_barrier().unwrap();
		assert!(!br.needs_sync().unwrap());
		br.stage_prepare().unwrap();
		br.write_aligned_at(1024, &[2; 512]).unwrap();
		br.stage_publish();
		br.seek(SeekFrom::Start(0)).unwrap();
		br.write_all(&[3; 8]).unwrap();
		assert!(br.needs_sync().unwrap());
		br.commit_staged().unwrap();
		assert!(!br.needs_sync().unwrap());
		br.seek(SeekFrom::Start(8)).unwrap();
		br.write_all(&[4; 8]).unwrap();
		br.fence = Some(|_| Err(io::Error::other("injected fence failure")));
		assert!(br.ordering_barrier().is_err());
		assert!(br.needs_sync().unwrap());
	}

	#[test]
	fn failed_prerequisite_fence_never_publishes() {
		let mut br = BlockReader::new(io::Cursor::new(vec![0xa5; 2048]), 512, true);
		br.fence = Some(|_| Err(io::Error::other("injected fence failure")));
		br.stage_prepare().unwrap();
		br.write_aligned_at(512, &[7; 512]).unwrap();
		br.stage_publish();
		br.seek(SeekFrom::Start(0)).unwrap();
		br.write_all(&[1; 8]).unwrap();
		assert!(br.commit_staged().is_err());
		assert_eq!(br.inner.get_ref()[0], 0xa5);
		assert_eq!(br.inner.get_ref()[512], 7);
		assert!(br.write_failed);
		assert!(br.commit_staged().is_err());
	}

	#[test]
	fn publication_fence_failure_poisoned_after_prepare() {
		use std::cell::Cell;
		struct Disk {
			data:   io::Cursor<Vec<u8>>,
			fences: Cell<usize>,
		}
		impl Read for Disk {
			fn read(&mut self, out: &mut [u8]) -> IoResult<usize> {
				self.data.read(out)
			}
		}
		impl Write for Disk {
			fn write(&mut self, data: &[u8]) -> IoResult<usize> {
				self.data.write(data)
			}

			fn flush(&mut self) -> IoResult<()> {
				Ok(())
			}
		}
		impl Seek for Disk {
			fn seek(&mut self, pos: SeekFrom) -> IoResult<u64> {
				self.data.seek(pos)
			}
		}
		let mut br = BlockReader::new(
			Disk {
				data:   io::Cursor::new(vec![0xa5; 2048]),
				fences: Cell::new(0),
			},
			512,
			true,
		);
		br.fence = Some(|d| {
			let n = d.fences.get() + 1;
			d.fences.set(n);
			if n == 2 {
				Err(io::Error::other("publication fence failed"))
			} else {
				Ok(())
			}
		});
		br.stage_prepare().unwrap();
		br.write_aligned_at(512, &[7; 512]).unwrap();
		br.stage_publish();
		br.seek(SeekFrom::Start(0)).unwrap();
		br.write_all(&[1; 8]).unwrap();
		assert!(br.commit_staged().is_err());
		assert_eq!(br.inner.fences.get(), 2);
		assert!(br.write_failed);
		assert!(br.write_aligned_at(1024, &[9; 512]).is_err());
	}

	#[test]
	fn bulk_read_and_pointer_cache_follow_every_write_path() {
		let mut br = BlockReader::new(
			Flaky {
				data: io::Cursor::new(vec![0xa5; 4096]),
				fail: false,
			},
			512,
			true,
		);
		let mut pointer = [0; 8];
		br.read_pointer_at(8, &mut pointer).unwrap();
		assert_eq!(pointer, [0xa5; 8]);
		br.inner.fail = true;
		// A streaming write elsewhere does not evict this pointer page.
		br.write_aligned_at(1024, &[0x77; 1024]).unwrap();
		br.read_pointer_at(16, &mut pointer).unwrap();
		assert_eq!(pointer, [0xa5; 8]);
		br.inner.fail = false;
		br.read_aligned_at(1024, &mut [0; 1024]).unwrap();
		assert_eq!(br.stream_position().unwrap(), 2048);
		br.seek_relative(-512).unwrap();
		br.read_exact(&mut pointer).unwrap();
		assert_eq!(pointer, [0x77; 8]);
		br.seek(SeekFrom::Start(8)).unwrap();
		br.write_all(&[0x33; 8]).unwrap();
		br.read_pointer_at(8, &mut pointer).unwrap();
		assert_eq!(pointer, [0x33; 8]);
		br.stage_prepare().unwrap();
		br.write_aligned_at(512, &[0x44; 1024]).unwrap();
		br.stage_publish();
		br.seek(SeekFrom::Start(8)).unwrap();
		br.write_all(&[0x55; 8]).unwrap();
		br.read_pointer_at(8, &mut pointer).unwrap();
		assert_eq!(pointer, [0x55; 8]);
		let mut data = [0; 1536];
		br.read_aligned_at(0, &mut data).unwrap();
		assert_eq!(&data[8..16], &[0x55; 8]);
		assert_eq!(&data[512..], &[0x44; 1024]);
		br.commit_staged().unwrap();
		br.read_pointer_at(8, &mut pointer).unwrap();
		assert_eq!(pointer, [0x55; 8]);
		br.write_aligned_at(0, &[0x66; 512]).unwrap();
		br.read_pointer_at(8, &mut pointer).unwrap();
		assert_eq!(pointer, [0x66; 8]);
		assert_eq!(
			br.read_aligned_at(4096, &mut [0; 512]).unwrap_err().kind(),
			io::ErrorKind::UnexpectedEof
		);
	}

	/// A backend error keeps its kind and cause, but not its errno.
	#[test]
	fn backend_error_is_wrapped() {
		let mut br = BlockReader::new(Failing, 512, false);
		let e = br.read(&mut [0u8; 4]).unwrap_err();
		let cause = io::Error::from_raw_os_error(61);
		assert_eq!(e.raw_os_error(), None);
		assert_eq!(e.kind(), cause.kind());
		assert_eq!(e.get_ref().unwrap().to_string(), cause.to_string());
	}

	/// A backend whose reads fail while `fail` is set.
	struct Flaky {
		data: io::Cursor<Vec<u8>>,
		fail: bool,
	}

	impl Read for Flaky {
		fn read(&mut self, buf: &mut [u8]) -> IoResult<usize> {
			if self.fail {
				Err(io::Error::from_raw_os_error(61))
			} else {
				self.data.read(buf)
			}
		}
	}

	impl Write for Flaky {
		fn write(&mut self, buf: &[u8]) -> IoResult<usize> {
			self.data.write(buf)
		}

		fn flush(&mut self) -> IoResult<()> {
			Ok(())
		}
	}

	impl Seek for Flaky {
		fn seek(&mut self, pos: SeekFrom) -> IoResult<u64> {
			self.data.seek(pos)
		}
	}

	#[test]
	fn repeated_absolute_seeks_reuse_current_block() {
		let flaky = Flaky {
			data: io::Cursor::new(vec![0xa5; 2048]),
			fail: false,
		};
		let mut br = BlockReader::new(flaky, 512, true);
		br.seek(SeekFrom::Start(528)).unwrap();
		br.write_all(&[0x55; 4]).unwrap();
		br.inner.fail = true;
		br.seek(SeekFrom::Start(528)).unwrap();
		let mut buf = [0; 4];
		br.read_exact(&mut buf).unwrap();
		assert_eq!(buf, [0x55; 4]);
		assert!(br.seek(SeekFrom::Start(1024)).is_err());
		assert!(br.seek(SeekFrom::Start(528)).is_err());
		br.inner.fail = false;
		br.seek(SeekFrom::Start(528)).unwrap();
		br.read_exact(&mut buf).unwrap();
		assert_eq!(buf, [0x55; 4]);
	}

	/// After a failed refill the next read goes to the backend again.
	#[test]
	fn failed_refill() {
		// Block n holds the byte n + 1.
		let data = (0..2048).map(|i| (i / 512 + 1) as u8).collect();
		let flaky = Flaky {
			data: io::Cursor::new(data),
			fail: false,
		};
		let mut br = BlockReader::new(flaky, 512, false);
		let mut buf = [0u8; 4];
		br.read_exact(&mut buf).unwrap();
		assert_eq!(buf, [1; 4]);

		br.inner.fail = true;
		assert!(br.seek(SeekFrom::Start(1024)).is_err());
		assert!(br.read(&mut buf).is_err());

		br.inner.fail = false;
		br.read_exact(&mut buf).unwrap();
		assert_eq!(buf, [3; 4]);
	}
}
