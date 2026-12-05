use super::*;
use crate::err;

// Scan complete blocks, starting at the allocation hint and wrapping once.
// Incomplete blocks at the end of a cylinder group are never candidates.
#[cfg(test)]
fn find_free_block(bitmap: &[u8], ndblk: u64, frag: u64, rotor: u64) -> Option<u64> {
	let nblocks = ndblk / frag;
	if nblocks == 0 {
		return None;
	}
	let start = (rotor / frag) % nblocks;
	for idx in (start..nblocks).chain(0..start) {
		let bno = idx * frag;
		let mask = (((1u16 << frag) - 1) << (bno % 8)) as u8;
		if bitmap[(bno / 8) as usize] & mask == mask {
			return Some(bno);
		}
	}
	None
}

// Read only the bitmap windows actually needed by the rotor scan.
// Preserve candidate order, including a wrap in the middle of a byte.
fn find_free_block_windowed(
	ndblk: u64,
	frag: u64,
	rotor: u64,
	window: usize,
	mut read: impl FnMut(u64, &mut [u8]) -> IoResult<()>,
) -> IoResult<Option<u64>> {
	if !matches!(frag, 1 | 2 | 4 | 8) || window == 0 {
		return Err(err!(EIO));
	}
	let nblocks = ndblk / frag;
	if nblocks == 0 {
		return Ok(None);
	}
	let start = (rotor / frag) % nblocks;
	let mut bitmap = vec![0; window];
	for (mut idx, end) in [(start, nblocks), (0, start)] {
		while idx < end {
			let first_byte = idx * frag / 8;
			let len = window.min(((end * frag).div_ceil(8) - first_byte) as usize);
			read(first_byte, &mut bitmap[..len])?;
			let stop = end.min((first_byte + len as u64) * 8 / frag);
			while idx < stop {
				let bno = idx * frag;
				let mask = (((1u16 << frag) - 1) << (bno % 8)) as u8;
				if bitmap[(bno / 8 - first_byte) as usize] & mask == mask {
					return Ok(Some(bno));
				}
				idx += 1;
			}
		}
	}
	Ok(None)
}

// Search from the rotor in bounded windows; never join runs across
// the end of a cylinder group. Carry a run across window boundaries.
fn find_free_run_windowed(
	nblocks: u64,
	width: u64,
	rotor: u64,
	wanted: usize,
	window: usize,
	mut read: impl FnMut(u64, &mut [u8]) -> IoResult<()>,
) -> IoResult<Option<(u64, usize)>> {
	if !matches!(width, 1 | 2 | 4 | 8) || wanted == 0 || window == 0 {
		return Err(err!(EINVAL));
	}
	if nblocks == 0 {
		return Ok(None);
	}
	let start = rotor % nblocks;
	let mut buf = vec![0; window];
	for (mut idx, end) in [(start, nblocks), (0, start)] {
		let mut best = None;
		let mut run = 0usize;
		while idx < end {
			let byte = idx * width / 8;
			let len = window.min(((end * width).div_ceil(8) - byte) as usize);
			read(byte, &mut buf[..len])?;
			let stop = end.min((byte + len as u64) * 8 / width);
			while idx < stop {
				let bit = idx * width;
				let mask = (((1u16 << width) - 1) << (bit % 8)) as u8;
				if buf[(bit / 8 - byte) as usize] & mask == mask {
					run += 1;
					if best.is_none_or(|(_, n)| run > n) {
						best = Some((idx + 1 - run as u64, run));
					}
					if run == wanted {
						return Ok(best);
					}
				} else {
					run = 0;
				}
				idx += 1;
			}
			// Avoid scanning a whole fragmented CG to satisfy a small
			// write request. Extend a candidate that crosses the window.
			if best.is_some() && run == 0 {
				return Ok(best);
			}
		}
		if best.is_some() {
			return Ok(best);
		}
	}
	Ok(None)
}

// Removing a contiguous run splits one old free cluster into at most
// two remaining clusters. Capped distances suffice for the histogram.
fn cluster_remove_run(
	map: &mut [u8],
	total: usize,
	cap: usize,
	first: usize,
	count: usize,
) -> IoResult<Vec<i32>> {
	if cap == 0 || count == 0 || first >= total || count > total - first {
		return Err(err!(EIO));
	}
	let end = first + count;
	let bit = |i: usize| map[i / 8] & (1 << (i % 8)) != 0;
	if !(first..end).all(&bit) {
		return Err(err!(EIO));
	}
	let left = (0..first).rev().take(cap).take_while(|&i| bit(i)).count();
	let right = (end..total).take(cap).take_while(|&i| bit(i)).count();
	let mut delta = vec![0; cap + 1];
	delta[(left + count + right).min(cap)] -= 1;
	if left != 0 {
		delta[left] += 1;
	}
	if right != 0 {
		delta[right] += 1;
	}
	for i in first..end {
		map[i / 8] &= !(1 << (i % 8));
	}
	Ok(delta)
}

#[cfg(test)]
#[test]
fn contiguous_run_search_prefers_extent_and_handles_wrap() {
	for width in [1u64, 2, 4, 8] {
		let mut bits = [0u8; 32];
		for block in [1u64, 4, 5, 6, 7, 8, 15] {
			let bit = block * width;
			bits[(bit / 8) as usize] |= (((1u16 << width) - 1) << (bit % 8)) as u8;
		}
		let search = |rotor, wanted, window| {
			find_free_run_windowed(16, width, rotor, wanted, window, |off, out| {
				out.copy_from_slice(&bits[off as usize..off as usize + out.len()]);
				Ok(())
			})
			.unwrap()
		};
		assert_eq!(search(0, 5, 32), Some((4, 5)));
		assert_eq!(search(4, 5, 1), Some((4, 5)));
		assert_eq!(search(14, 5, 32), Some((15, 1)));
		assert_eq!(search(9, 5, 32), Some((15, 1)));
	}
	let bits = [0b0000_1111u8];
	assert_eq!(
		find_free_run_windowed(8, 1, 5, 4, 1, |_, out| {
			out.copy_from_slice(&bits);
			Ok(())
		})
		.unwrap(),
		Some((0, 4))
	);
}

#[cfg(test)]
#[test]
fn bulk_cluster_removal_matches_recomputed_histogram() {
	for raw in 0..=255u8 {
		for cap in 1..=8 {
			for first in 0..8 {
				for count in 1..=8 - first {
					let mut map = [raw];
					let before = cluster_runs(&map, 8, cap);
					let expected_valid = (first..first + count).all(|i| raw & (1 << i) != 0);
					let result = cluster_remove_run(&mut map, 8, cap, first, count);
					if expected_valid {
						let delta = result.unwrap();
						let after = cluster_runs(&map, 8, cap);
						for n in 1..=cap {
							assert_eq!(
								i64::from(before[n]) + i64::from(delta[n]),
								i64::from(after[n])
							);
						}
					} else {
						assert!(result.is_err());
						assert_eq!(map, [raw]);
					}
				}
			}
		}
	}
}

#[cfg(test)]
#[test]
fn windowed_bitmap_search_matches_reference() {
	for frag in [1, 2, 4, 8] {
		for ndblk in 1..=32 {
			for rotor in 0..40 {
				for bitmap in [
					[0, 0, 0, 0],
					[0x19, 0xff, 0x81, 0x70],
					[0xff, 0, 0, 0xff],
					[0xff; 4],
				] {
					let actual = find_free_block_windowed(ndblk, frag, rotor, 2, |off, out| {
						out.copy_from_slice(&bitmap[off as usize..off as usize + out.len()]);
						Ok(())
					})
					.unwrap();
					assert_eq!(actual, find_free_block(&bitmap, ndblk, frag, rotor));
				}
			}
		}
	}
	let mut reads = 0;
	let found = find_free_block_windowed(425984, 8, 4096, 4096, |_, out| {
		reads += 1;
		out.fill(0xff);
		Ok(())
	})
	.unwrap();
	assert_eq!(found, Some(4096));
	assert_eq!(reads, 1);
}

#[cfg(test)]
#[test]
fn full_block_bitmap_wraparound() {
	for frag in [1u64, 2, 4, 8] {
		let mut bitmap = [0u8; 4];
		let mask = ((1u16 << frag) - 1) as u8;
		bitmap[0] = mask;
		bitmap[2] = mask;
		assert_eq!(find_free_block(&bitmap, 32, frag, 8), Some(16));
		assert_eq!(find_free_block(&bitmap, 32, frag, 24), Some(0));
		assert_eq!(find_free_block(&bitmap, 16 + frag - 1, frag, 8), Some(0));
		bitmap[0] = 0;
		assert_eq!(find_free_block(&bitmap, 16 + frag - 1, frag, 8), None);
	}
}

// Block addresses are in fragments, not bytes.
fn valid_free_extent(bno: u64, size: u64, fsize: u64, bsize: u64, frag: u64) -> bool {
	fsize != 0 &&
		frag != 0 &&
		size != 0 &&
		size <= bsize &&
		size.is_multiple_of(fsize) &&
		bno % frag + size / fsize <= frag
}

// Histogram of maximal free runs in a partially free block; a completely
// free block is accounted for in nbfree, not frsum.
fn fragment_runs(bits: u8, width: usize) -> [u32; MAXFRAG] {
	let mut out = [0u32; MAXFRAG];
	let mut run = 0;
	for i in 0..=width {
		if i < width && bits & (1 << i) != 0 {
			run += 1;
		} else if run != 0 {
			if run < width {
				out[run] += 1;
			}
			run = 0;
		}
	}
	out
}

// Recompute independently from the fragment bitmap, masking padding in
// a short final physical block. Full free blocks contribute only nbfree.
fn fragment_summary(bitmap: &[u8], ndblk: u64, frag: u64) -> (i64, i64, [u32; MAXFRAG]) {
	let mut nbfree = 0;
	let mut nffree = 0;
	let mut frsum = [0u32; MAXFRAG];
	for start in (0..ndblk).step_by(frag as usize) {
		let width = frag.min(ndblk - start);
		let bits = (bitmap[(start / 8) as usize] >> (start % 8)) & ((1u16 << width) - 1) as u8;
		if width == frag && bits == ((1u16 << frag) - 1) as u8 {
			nbfree += 1;
		} else {
			nffree += i64::from(bits.count_ones());
			for (sum, count) in frsum.iter_mut().zip(fragment_runs(bits, frag as usize)) {
				*sum += count;
			}
		}
	}
	(nbfree, nffree, frsum)
}

// Validate the whole histogram delta in memory before publishing a bitmap
// change. Native frsum records maximal runs, not overlapping sub-runs.
fn apply_fragment_delta(cg: &mut CylGroup, before: u8, after: u8, frag: u64) -> IoResult<()> {
	let old = fragment_runs(before, frag as usize);
	let new = fragment_runs(after, frag as usize);
	let mut next = cg.frsum;
	for n in 1..frag as usize {
		next[n] = next[n]
			.checked_sub(old[n])
			.and_then(|v| v.checked_add(new[n]))
			.ok_or_else(|| err!(EIO))?;
	}
	cg.frsum = next;
	Ok(())
}

#[cfg(test)]
#[test]
fn partial_fragment_runs() {
	let a = fragment_runs(0b11111010, 8);
	assert_eq!(a[1], 1);
	assert_eq!(a[5], 1);
	assert_eq!(fragment_runs(0xff, 8), [0; MAXFRAG]);
}

#[cfg(test)]
#[test]
fn fragment_address_alignment() {
	// PS5 geometry: 64 KiB blocks, 8 KiB fragments.
	for bno in [8, 8192, 16384, 65528, 425984 + 8192] {
		assert!(valid_free_extent(bno, 65536, 8192, 65536, 8));
		assert!(!valid_free_extent(bno + 1, 65536, 8192, 65536, 8));
	}
	assert!(valid_free_extent(8195, 40960, 8192, 65536, 8));
	assert!(!valid_free_extent(8195, 49152, 8192, 65536, 8));
	assert!(!valid_free_extent(8192, 0, 8192, 65536, 8));
}

// Find a run in an already fragmented block, leaving intact full blocks alone.
fn find_free_fragments(bitmap: &[u8], ndblk: u64, frag: u64, count: u64) -> Option<u64> {
	let full = ((1u16 << frag) - 1) as u8;
	for start in (0..ndblk).step_by(frag as usize) {
		let width = (ndblk - start).min(frag);
		if width < count {
			continue;
		}
		let bits = (bitmap[(start / 8) as usize] >> (start % 8)) & (((1u16 << width) - 1) as u8);
		if bits == full {
			continue;
		}
		for off in 0..=width - count {
			let mask = (((1u16 << count) - 1) << off) as u8;
			if bits & mask == mask {
				return Some(start + off);
			}
		}
	}
	None
}

#[cfg(test)]
#[test]
fn fragment_runs_do_not_cross_block_boundaries() {
	assert_eq!(find_free_fragments(&[0xff, 0b11110000], 16, 8, 3), Some(12));
	assert_eq!(
		find_free_fragments(&[0b11110000, 0b00001111], 16, 8, 5),
		None
	);
	assert_eq!(find_free_fragments(&[0b11111100], 5, 8, 4), None);
	assert_eq!(find_free_fragments(&[0b11111100], 5, 8, 3), Some(2));
	assert_eq!(find_free_fragments(&[0b11000010], 8, 4, 2), Some(6));
	assert_eq!(find_free_fragments(&[0b00000011], 8, 2, 1), None);
}

// The final histogram bucket includes every run at least as long as cap.
fn cluster_runs(map: &[u8], count: usize, cap: usize) -> Vec<u32> {
	let mut sums = vec![0; cap + 1];
	let mut run = 0;
	for i in 0..count {
		if map[i / 8] & (1 << (i % 8)) != 0 {
			run += 1;
		} else if run != 0 {
			sums[run.min(cap)] += 1;
			run = 0;
		}
	}
	if run != 0 {
		sums[run.min(cap)] += 1;
	}
	sums
}

// Native ffs_clusteracct merges or splits neighboring free runs. Only
// distances up to cap matter, even for very long runs.
fn cluster_delta(
	map: &[u8],
	count: usize,
	cap: usize,
	block: usize,
	free: bool,
) -> IoResult<Vec<i32>> {
	let bit = |i: usize| map[i / 8] & (1 << (i % 8)) != 0;
	if block >= count || bit(block) == free {
		return Err(err!(EIO));
	}
	let left = (0..block).rev().take(cap).take_while(|&i| bit(i)).count();
	let right = (block + 1..count).take(cap).take_while(|&i| bit(i)).count();
	let mut delta = vec![0; cap + 1];
	let sign = if free { 1 } else { -1 };
	delta[(left + right + 1).min(cap)] += sign;
	if left != 0 {
		delta[left] -= sign;
	}
	if right != 0 {
		delta[right] -= sign;
	}
	Ok(delta)
}

impl<R: Backend> Ufs<R> {
	// Summary slot zero may overlap the fragment bitmap on native UFS.
	// Only slots 1..=cap are meaningful and may ever be written.
	fn cluster_layout(&self, cg: &CylGroup) -> IoResult<Option<(usize, usize, u64, u64)>> {
		let sb = &self.superblock;
		if sb.contigsumsize == 0 {
			return Ok(None);
		}
		let cap = usize::try_from(sb.contigsumsize).map_err(|_| err!(EIO))?;
		let count = cg.nclusterblks as usize;
		let sum = u64::from(cg.clustersumoff);
		let map = u64::from(cg.clusteroff);
		let free_end = u64::from(cg.freeoff) + (sb.fpg as u64).div_ceil(8);
		let limit = u64::try_from(sb.cgsize).map_err(|_| err!(EIO))?;
		if sb.frag <= 0 ||
			count != cg.ndblk as usize / sb.frag as usize ||
			!sum.is_multiple_of(4) ||
			sum + 4 < free_end ||
			map != sum + (cap as u64 + 1) * 4 ||
			map + (count as u64).div_ceil(8) > u64::from(cg.nextfreeoff) ||
			u64::from(cg.nextfreeoff) > limit ||
			limit > sb.bsize as u64
		{
			return Err(err!(EIO));
		}
		Ok(Some((cap, count, sum, map)))
	}

	pub(super) fn cg_check_clusters(&mut self, idx: u64, cg: &CylGroup) -> IoResult<()> {
		let Some((cap, count, sum, map)) = self.cluster_layout(cg)? else {
			return Ok(());
		};
		let cgo = self.cg_addr(idx);
		let frag = self.superblock.frag as usize;
		let mut bitmap = vec![0u8; (cg.ndblk as usize).div_ceil(8)];
		self.file
			.read_at(cgo + u64::from(cg.freeoff), &mut bitmap)?;
		let mut clusters = vec![0u8; count.div_ceil(8)];
		self.file.read_at(cgo + map, &mut clusters)?;
		let full = ((1u16 << frag) - 1) as u8;
		for block in 0..count {
			let start = block * frag;
			let free = (bitmap[start / 8] >> (start % 8)) & full == full;
			if free != (clusters[block / 8] & (1 << (block % 8)) != 0) {
				log::error!("CG{idx}: cluster bitmap differs from fragment bitmap");
				return Err(err!(EIO));
			}
		}
		let expected = cluster_runs(&clusters, count, cap);
		for (i, &n) in expected.iter().enumerate().skip(1) {
			if self.file.decode_at::<u32>(cgo + sum + i as u64 * 4)? != n {
				log::error!("CG{idx}: invalid cluster run summary");
				return Err(err!(EIO));
			}
		}
		Ok(())
	}

	fn cg_update_cluster(
		&mut self,
		cgo: u64,
		cg: &CylGroup,
		local: u64,
		free: bool,
	) -> IoResult<()> {
		let Some((cap, count, sum, map)) = self.cluster_layout(cg)? else {
			return Ok(());
		};
		let block = (local / self.superblock.frag as u64) as usize;
		if block >= count {
			return Err(err!(EIO));
		}
		// Read only the bounded window needed to find adjacent runs.
		let first = block.saturating_sub(cap) / 8;
		let last = (block + cap + 1).min(count).div_ceil(8);
		let mut bitmap = vec![0u8; last - first];
		self.file.read_at(cgo + map + first as u64, &mut bitmap)?;
		let local = block - first * 8;
		let n = (count - first * 8).min(bitmap.len() * 8);
		let delta = cluster_delta(&bitmap, n, cap, local, free)?;
		let mut changes = Vec::new();
		for (i, &change) in delta.iter().enumerate().skip(1) {
			if change == 0 {
				continue;
			}
			let addr = cgo + sum + i as u64 * 4;
			let old: u32 = self.file.decode_at(addr)?;
			let next = old.checked_add_signed(change).ok_or_else(|| err!(EIO))?;
			changes.push((addr, next));
		}
		let mask = 1u8 << (local % 8);
		let byte = &mut bitmap[local / 8];
		*byte = if free { *byte | mask } else { *byte & !mask };
		self.file.encode_at(cgo + map + block as u64 / 8, byte)?;
		for (addr, next) in changes {
			self.file.encode_at(addr, &next)?;
		}
		Ok(())
	}

	// Audit rather than silently repair pre-existing inconsistencies.
	// This is called once at writable mount, not on every allocation.
	pub(super) fn cg_check_fragments(&mut self, idx: u64, cg: &CylGroup) -> IoResult<()> {
		let frag = self.superblock.frag as u64;
		let ndblk = u64::from(cg.ndblk);
		let fpg = self.superblock.fpg as u64;
		let size = self.superblock.size as u64;
		let len = ndblk.div_ceil(8);
		if !matches!(frag, 1 | 2 | 4 | 8) ||
			!fpg.is_multiple_of(frag) ||
			ndblk > fpg ||
			ndblk > size.saturating_sub(idx * fpg) ||
			u64::from(cg.freeoff) + len > self.superblock.bsize as u64
		{
			return Err(err!(EIO));
		}
		let mut bitmap = vec![0; len as usize];
		self.file
			.read_at(self.cg_addr(idx) + u64::from(cg.freeoff), &mut bitmap)?;
		let base = idx * fpg;
		for (start, end) in self.reserved_ranges(idx) {
			for bno in start.max(base)..end.min(base + ndblk) {
				let local = (bno - base) as usize;
				if bitmap[local / 8] & (1 << (local % 8)) != 0 {
					log::error!("CG{idx}: reserved fragment {bno} marked free");
					return Err(err!(EIO));
				}
			}
		}
		let (blocks, frags, runs) = fragment_summary(&bitmap, ndblk, frag);
		if blocks != i64::from(cg.cs.nbfree) ||
			frags != i64::from(cg.cs.nffree) ||
			runs[1..frag as usize] != cg.frsum[1..frag as usize]
		{
			log::error!("CG{idx}: fragment accounting differs from bitmap; native fsck required");
			return Err(err!(EIO));
		}
		Ok(())
	}

	fn cg_isfreefrag(&mut self, cgo: u64, cg: &CylGroup, bno: u64) -> IoResult<bool> {
		let freeoff = cg.freeoff as u64;
		let off = cgo + freeoff + bno / 8;
		let mask = 1 << (bno % 8);
		let b: u8 = self.file.decode_at(off)?;

		Ok(b & mask == mask)
	}

	/// See /sys/ufs/ffs/ffs_subr.c: ffs_setblock() and ffs_clrblock()
	fn cg_setblock(&mut self, cgo: u64, cg: &CylGroup, bno: u64, free: bool) -> IoResult<()> {
		let sb = &self.superblock;
		let frag = sb.frag as u64;
		let freeoff = cg.freeoff as u64;
		let h = bno / frag;

		assert!(bno < cg.ndblk as u64);

		let mut cp = |h, x: u8| {
			let old = self.file.decode_at::<u8>(cgo + freeoff + h)?;
			let new = if free { old | x } else { old & !x };
			self.file.encode_at(cgo + freeoff + h, &new)
		};

		match frag {
			8 => cp(h, 0xff),
			4 => cp(h >> 1, 0x0f << ((h & 0x01) << 2)),
			2 => cp(h >> 2, 0x03 << ((h & 0x03) << 1)),
			1 => cp(h >> 3, 0x01 << (h & 0x07)),
			_ => unreachable!("invalid fragment size: {frag}"),
		}
	}

	fn cg_setfrag(&mut self, cgo: u64, cg: &CylGroup, bno: u64, free: bool) -> IoResult<()> {
		let freeoff = cg.freeoff as u64;
		let off = cgo + freeoff + bno / 8;
		let mut b = self.file.decode_at::<u8>(off)?;
		let mask = 1 << (bno % 8);

		if free {
			b |= mask;
		} else {
			b &= !mask;
		}

		self.file.encode_at(off, &b)?;

		Ok(())
	}

	/// See: /sys/ufs/ffs/ffs_alloc.c: ffs_blkfree()
	pub(super) fn blk_free(&mut self, bno: u64, size: u64) -> IoResult<()> {
		log::trace!("blk_free(bno={bno}, size={size});");
		self.assert_rw()?;
		if bno == 0 {
			return Ok(());
		}

		let sb = &self.superblock;
		let fs = sb.fsize as u64;
		let bs = sb.bsize as u64;
		let frag = sb.frag as u64;
		let fpg = sb.fpg as u64;
		let fs_size = sb.size as u64;
		if !matches!(frag, 1 | 2 | 4 | 8) ||
			fpg == 0 ||
			!fpg.is_multiple_of(frag) ||
			!valid_free_extent(bno, size, fs, bs, frag)
		{
			return Err(err!(EIO));
		}
		let count = size / fs;
		self.check_data_extent(bno, count)?;
		if bno >= fs_size || count > fs_size - bno {
			return Err(err!(EIO));
		}
		let cgi = bno / fpg;
		if cgi >= sb.ncg as u64 {
			return Err(err!(EIO));
		}

		let cgo = self.cg_addr(cgi);
		let mut cg: CylGroup = self.file.decode_at(cgo)?;
		let local = bno % fpg;
		let ndblk = cg.ndblk as u64;
		if cg.magic != CG_MAGIC ||
			ndblk > fpg ||
			ndblk > fs_size - cgi * fpg ||
			local + count > ndblk ||
			u64::from(cg.freeoff) + ndblk.div_ceil(8) > bs
		{
			return Err(err!(EIO));
		}

		// Every supported fragment ratio divides a bitmap byte. Read and
		// update only the bits of this physical block, preserving its neighbors
		// and ignoring padding past the end of a short cylinder group.
		let start = local / frag * frag;
		let shift = start % 8;
		let width = frag.min(ndblk - start);
		let valid = ((1u16 << width) - 1) as u8;
		let off = cgo + u64::from(cg.freeoff) + start / 8;
		let byte: u8 = self.file.decode_at(off)?;
		let before = (byte >> shift) & valid;
		let mask = (((1u16 << count) - 1) << (local - start)) as u8;
		if before & mask != 0 {
			log::error!("attempt to free already free fragments: bno={bno}, size={size}");
			return Err(err!(EIO));
		}
		let after = before | mask;
		apply_fragment_delta(&mut cg, before, after, frag)?;

		// A full block contributes one nbfree and no nffree. A short
		// final block can never be promoted, even if all valid bits are free.
		let (db, df) = if width == frag && after == valid {
			(1i32, -(before.count_ones() as i32))
		} else {
			(0, count as i32)
		};
		let add32 = |old: i32, delta: i32| {
			old.checked_add(delta)
				.filter(|&v| old >= 0 && v >= 0)
				.ok_or_else(|| err!(EIO))
		};
		let add64 = |old: i64, delta: i32| {
			old.checked_add(i64::from(delta))
				.filter(|&v| old >= 0 && v >= 0)
				.ok_or_else(|| err!(EIO))
		};
		cg.cs.nbfree = add32(cg.cs.nbfree, db)?;
		cg.cs.nffree = add32(cg.cs.nffree, df)?;
		let nbfree = add64(self.superblock.cstotal.nbfree, db)?;
		let nffree = add64(self.superblock.cstotal.nffree, df)?;

		// No on-disk changes until the entire transition has been validated.
		// I/O failure rollback and durable ordering are separate roadmap items.
		if db == 1 {
			self.cg_update_cluster(cgo, &cg, start, true)?;
		}
		self.file.encode_at(off, &(byte | (mask << shift)))?;
		self.write_cg_accounting(cgi, &cg)?;
		self.ps5_note_bitmap(cgi, 1)?;
		self.update_sb(|sb| {
			sb.cstotal.nbfree = nbfree;
			sb.cstotal.nffree = nffree;
		})?;
		Ok(())
	}

	pub(super) fn blk_alloc_full(&mut self) -> IoResult<NonZeroU64> {
		self.blk_alloc_full_inner(true)
	}

	// Only used while reserving a detached batch. The caller must persist
	// the accumulated superblock counts before any pointers are published.
	pub(super) fn blk_alloc_full_inner(&mut self, persist: bool) -> IoResult<NonZeroU64> {
		self.assert_rw()?;
		let sb = &self.superblock;
		let frag = sb.frag as u64;
		let fpg = sb.fpg as u64;
		let ncg = sb.ncg as u64;
		let bsize = sb.bsize as u64;
		let size = sb.size as u64;
		let start = if sb.cgrotor >= 0 && (sb.cgrotor as u64) < ncg {
			sb.cgrotor as u64
		} else {
			0
		};

		for i in (start..ncg).chain(0..start) {
			let cgo = self.cg_addr(i);
			let mut cg: CylGroup = self.file.decode_at(cgo)?;
			if cg.magic != CG_MAGIC || cg.ndblk as u64 > fpg {
				return Err(err!(EIO));
			}
			if cg.cs.nbfree <= 0 {
				continue;
			}

			let ndblk = cg.ndblk as u64;
			let bitmap_len = ndblk.div_ceil(8);
			if u64::from(cg.freeoff) + bitmap_len > bsize {
				return Err(err!(EIO));
			}
			// Sequential allocation usually finds a free block close to
			// the rotor. Do not read the entire CG bitmap for each block.
			let bitmap_off = cgo + u64::from(cg.freeoff);
			let window = self.file.inner().blksize().min(bitmap_len as usize);
			if let Some(bno) = find_free_block_windowed(
				ndblk,
				frag,
				u64::from(cg.rotor),
				window.max(1),
				|off, out| self.file.read_at(bitmap_off + off, out),
			)? {
				let global = i * fpg + bno;
				let blkno = NonZeroU64::new(global).ok_or_else(|| err!(EIO))?;
				if global >= size || frag > size - global {
					return Err(err!(EIO));
				}
				self.check_data_extent(global, frag)?;
				if self.superblock.cstotal.nbfree <= 0 {
					return Err(err!(EIO));
				}
				self.cg_update_cluster(cgo, &cg, bno, false)?;
				self.cg_setblock(cgo, &cg, bno, false)?;
				cg.cs.nbfree -= 1;
				cg.rotor = bno as u32;
				self.write_cg_accounting(i, &cg)?;
				self.ps5_note_bitmap(i, 1)?;
				self.superblock.cstotal.nbfree -= 1;
				self.superblock.cgrotor = i as i32;
				if persist {
					self.persist_superblock()?;
				}
				log::trace!("blk_alloc_full(): {blkno}");
				return Ok(blkno);
			}
		}

		Err(err!(ENOSPC))
	}

	/// Reserve a nearby contiguous run, up to wanted blocks. Prefer a
	/// complete run within the local search window; otherwise consume the
	/// best partial run and let the caller continue. No pointer is published
	/// and the caller must persist the accumulated superblock counts.
	pub(super) fn blk_alloc_run(&mut self, wanted: usize) -> IoResult<(NonZeroU64, usize)> {
		self.assert_rw()?;
		let sb = &self.superblock;
		let frag = sb.frag as u64;
		let fpg = sb.fpg as u64;
		let ncg = sb.ncg as u64;
		let bsize = sb.bsize as u64;
		if wanted == 0 || wanted > 32 || !matches!(frag, 1 | 2 | 4 | 8) {
			return Err(err!(EINVAL));
		}
		let start = if sb.cgrotor >= 0 && (sb.cgrotor as u64) < ncg {
			sb.cgrotor as u64
		} else {
			0
		};
		for i in (start..ncg).chain(0..start) {
			let cgo = self.cg_addr(i);
			let mut cg: CylGroup = self.file.decode_at(cgo)?;
			let ndblk = u64::from(cg.ndblk);
			let bitmap_len = ndblk.div_ceil(8);
			if cg.magic != CG_MAGIC || ndblk > fpg || u64::from(cg.freeoff) + bitmap_len > bsize {
				return Err(err!(EIO));
			}
			if cg.cs.nbfree <= 0 {
				continue;
			}
			let nblocks = ndblk / frag;
			let layout = self.cluster_layout(&cg)?;
			// Cluster bits describe full blocks directly; otherwise use the
			// authoritative fragment map with frag bits per candidate.
			let (map, width) = match layout {
				Some((_, _, _, map)) => (map, 1),
				None => (u64::from(cg.freeoff), frag),
			};
			let rotor = u64::from(cg.rotor) / frag;
			let Some((first, count)) =
				find_free_run_windowed(nblocks, width, rotor, wanted, 512, |off, bytes| {
					self.file.read_at(cgo + map + off, bytes)
				})?
			else {
				// A positive full-block count with no matching bitmap bit
				// indicates inconsistent metadata, not ordinary ENOSPC.
				return Err(err!(EIO));
			};
			let local = first * frag;
			let global = i * fpg + local;
			let result = NonZeroU64::new(global).ok_or_else(|| err!(EIO))?;
			if i64::from(cg.cs.nbfree) < count as i64 ||
				self.superblock.cstotal.nbfree < count as i64
			{
				return Err(err!(EIO));
			}
			// check_data_extent deliberately accepts at most one block.
			for n in 0..count {
				self.check_data_extent(global + n as u64 * frag, frag)?;
			}
			// Validate the authoritative fragment bitmap before mutation,
			// even when the cluster map selected the run.
			let first_byte = local / 8;
			let last_byte = (local + count as u64 * frag).div_ceil(8);
			let bitmap_off = cgo + u64::from(cg.freeoff) + first_byte;
			let mut bytes = vec![0; (last_byte - first_byte) as usize];
			self.file.read_at(bitmap_off, &mut bytes)?;
			for n in 0..count {
				let bit = local + n as u64 * frag - first_byte * 8;
				let mask = (((1u16 << frag) - 1) << (bit % 8)) as u8;
				let byte = &mut bytes[(bit / 8) as usize];
				if *byte & mask != mask {
					return Err(err!(EIO));
				}
				*byte &= !mask;
			}
			// One cluster-run split, one bitmap write and one CG header /
			// summary update instead of repeating them for every block.
			if let Some((cap, total, sum, map)) = layout {
				let block = first as usize;
				let begin = block.saturating_sub(cap) / 8;
				let end = (block + count + cap).min(total).div_ceil(8);
				let mut bits = vec![0; end - begin];
				self.file.read_at(cgo + map + begin as u64, &mut bits)?;
				let off = block - begin * 8;
				let valid = (total - begin * 8).min(bits.len() * 8);
				let delta = cluster_remove_run(&mut bits, valid, cap, off, count)?;
				let mut changes = Vec::new();
				for (len, change) in delta.into_iter().enumerate().skip(1) {
					if change != 0 {
						let addr = cgo + sum + len as u64 * 4;
						let old: u32 = self.file.decode_at(addr)?;
						changes.push((
							addr,
							old.checked_add_signed(change).ok_or_else(|| err!(EIO))?,
						));
					}
				}
				let lo = off / 8;
				let hi = (off + count).div_ceil(8);
				self.file
					.write_at(cgo + map + (begin + lo) as u64, &bits[lo..hi])?;
				for (addr, value) in changes {
					self.file.encode_at(addr, &value)?;
				}
			}
			self.file.write_at(bitmap_off, &bytes)?;
			cg.cs.nbfree -= count as i32;
			cg.rotor = (local + (count as u64 - 1) * frag) as u32;
			self.write_cg_accounting(i, &cg)?;
			self.ps5_note_bitmap(i, count as u64)?;
			self.superblock.cstotal.nbfree -= count as i64;
			self.superblock.cgrotor = i as i32;
			log::trace!("blk_alloc_run: CG{i} fragment {global}, {count} blocks");
			return Ok((result, count));
		}
		Err(err!(ENOSPC))
	}

	/// Allocate an exact fragment-rounded extent from a full free block.
	/// Used by external attributes, whose final block may be a fragment.
	pub(super) fn blk_alloc_extent(&mut self, size: u64) -> IoResult<NonZeroU64> {
		self.assert_rw()?;
		let bs = self.superblock.bsize as u64;
		let fs = self.superblock.fsize as u64;
		if size == 0 || size > bs || !size.is_multiple_of(fs) {
			return Err(err!(EINVAL));
		}
		let bno = self.blk_alloc_full()?;
		if size < bs {
			self.blk_free(bno.get() + size / fs, bs - size)?;
		}
		Ok(bno)
	}

	// Claim free fragments within an already partially allocated block.
	// No bitmap or count changes are made if the requested run is occupied.
	fn blk_claim_fragments(&mut self, bno: u64, count: u64) -> IoResult<bool> {
		self.assert_rw()?;
		let frag = self.superblock.frag as u64;
		let fpg = self.superblock.fpg as u64;
		let size = self.superblock.size as u64;
		if bno == 0 ||
			count == 0 ||
			count >= frag ||
			bno >= size ||
			count > size - bno ||
			bno % frag + count > frag
		{
			return Err(err!(EIO));
		}
		self.check_data_extent(bno, count)?;
		let cgi = bno / fpg;
		if cgi >= self.superblock.ncg as u64 {
			return Err(err!(EIO));
		}
		let cgo = self.cg_addr(cgi);
		let mut cg: CylGroup = self.file.decode_at(cgo)?;
		let local = bno % fpg;
		let start = local / frag * frag;
		let ndblk = cg.ndblk as u64;
		if cg.magic != CG_MAGIC ||
			ndblk > fpg ||
			local + count > ndblk ||
			u64::from(cg.freeoff) + ndblk.div_ceil(8) > self.superblock.bsize as u64
		{
			return Err(err!(EIO));
		}
		let mut before = 0u8;
		for off in 0..frag.min(ndblk - start) {
			if self.cg_isfreefrag(cgo, &cg, start + off)? {
				before |= 1 << off;
			}
		}
		let mask = (((1u16 << count) - 1) << (local % frag)) as u8;
		if before & mask != mask || before == ((1u16 << frag) - 1) as u8 {
			return Ok(false);
		}
		let after = before & !mask;
		apply_fragment_delta(&mut cg, before, after, frag)?;
		if cg.cs.nffree < count as i32 || self.superblock.cstotal.nffree < count as i64 {
			return Err(err!(EIO));
		}
		for off in 0..count {
			self.cg_setfrag(cgo, &cg, local + off, false)?;
		}
		cg.cs.nffree -= count as i32;
		self.write_cg_accounting(cgi, &cg)?;
		self.ps5_note_bitmap(cgi, 1)?;
		self.update_sb(|sb| sb.cstotal.nffree -= count as i64)?;
		Ok(true)
	}

	// Try extending a direct fragment run without moving the file data.
	pub(super) fn blk_expand_fragments(
		&mut self,
		bno: u64,
		old_size: u64,
		new_size: u64,
	) -> IoResult<bool> {
		let fs = self.superblock.fsize as u64;
		let bs = self.superblock.bsize as u64;
		let frag = self.superblock.frag as u64;
		if new_size <= old_size || !valid_free_extent(bno, old_size, fs, bs, frag) {
			return Err(err!(EINVAL));
		}
		if !valid_free_extent(bno, new_size, fs, bs, frag) {
			return Ok(false);
		}
		self.blk_claim_fragments(bno + old_size / fs, (new_size - old_size) / fs)
	}

	pub(super) fn blk_alloc(&mut self, size: u64) -> IoResult<(NonZeroU64, u64)> {
		self.assert_rw()?;
		let fs = self.superblock.fsize as u64;
		let bs = self.superblock.bsize as u64;
		let frag = self.superblock.frag as u64;
		let fpg = self.superblock.fpg as u64;
		let ncg = self.superblock.ncg as u64;
		if size == 0 || size > bs || !size.is_multiple_of(fs) {
			return Err(err!(EINVAL));
		}

		if size < bs {
			let count = size / fs;
			for cgi in 0..ncg {
				let cgo = self.cg_addr(cgi);
				let cg: CylGroup = self.file.decode_at(cgo)?;
				let ndblk = cg.ndblk as u64;
				if cg.magic != CG_MAGIC ||
					ndblk > fpg ||
					u64::from(cg.freeoff) + ndblk.div_ceil(8) > bs
				{
					return Err(err!(EIO));
				}
				if cg.cs.nffree < count as i32 {
					continue;
				}
				let mut bitmap = vec![0; ndblk.div_ceil(8) as usize];
				self.file
					.read_at(cgo + u64::from(cg.freeoff), &mut bitmap)?;
				if let Some(local) = find_free_fragments(&bitmap, ndblk, frag, count) {
					let bno = cgi * fpg + local;
					let block = NonZeroU64::new(bno).ok_or_else(|| err!(EIO))?;
					if !self.blk_claim_fragments(bno, count)? {
						return Err(err!(EIO));
					}
					return Ok((block, size));
				}
			}
		}

		// If no partial run fits, split a full block (or keep it whole).
		Ok((self.blk_alloc_extent(size)?, size))
	}
}

#[cfg(test)]
#[test]
fn zeroed_indirect_block_has_no_length_prefix() {
	use crate::ufs::testfs::{image, superblock};

	let mut sb = superblock();
	let bs = sb.bsize as usize;
	let fs = sb.fsize as usize;
	let bno = 64usize;
	let start = bno * fs;
	let end = start + bs;
	sb.cstotal.nbfree = 1;
	let mut img = image(&sb);
	// Put one free block in the cylinder group's bitmap. Everything else
	// is marked allocated, including the blocks neighboring this extent.
	let cgo = sb.cblkno as usize * fs;
	let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), Config::little())
		.decode()
		.unwrap();
	cg.magic = CG_MAGIC;
	cg.ndblk = sb.fpg as u32;
	cg.cs.nbfree = 1;
	cg.freeoff = 1024;
	let mut decoder = Decoder::new(Cursor::new(&mut img[..]), Config::little());
	decoder.encode_at(cgo as u64, &cg).unwrap();
	decoder
		.encode_at((cgo + cg.freeoff as usize + bno / 8) as u64, &0xffu8)
		.unwrap();
	img[start - 8..end + 8].fill(0xa5);

	// Exercise the allocator itself on a small in-memory fixture. Skip
	// mount-time checks, which require unrelated cylinder-group metadata.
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
	assert_eq!(ufs.blk_alloc_full().unwrap().get(), bno as u64);
	ufs.write_pblock(bno as u64, &vec![0; bs / size_of::<u64>()])
		.unwrap();
	let mut pointers = vec![u64::MAX; bs / size_of::<u64>()];
	ufs.read_pblock(bno as u64, &mut pointers).unwrap();
	assert!(pointers.iter().all(|&p| p == 0));
	let mut guard = [0u8; 8];
	ufs.file.read_at((start - 8) as u64, &mut guard).unwrap();
	assert_eq!(guard, [0xa5; 8]);
	ufs.file.read_at(end as u64, &mut guard).unwrap();
	assert_eq!(guard, [0xa5; 8]);
}

#[cfg(test)]
mod reclamation_tests {
	use super::*;
	use crate::ufs::testfs::{image, superblock};

	// A single cylinder group with allocated data except for the given bitmap
	// byte at fragments 248..256. Padding bits deliberately remain unmasked.
	fn fixture(config: Config, frag: u64, end: u64, byte: u8) -> (Ufs<Cursor<Vec<u8>>>, u64, u64) {
		let mut sb = superblock();
		sb.frag = frag as i32;
		sb.bsize = sb.fsize * sb.frag;
		sb.size = end as i64;
		let fs = sb.fsize as u64;
		let cgo = sb.cblkno as u64 * fs;
		let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
			.decode()
			.unwrap();
		cg.magic = CG_MAGIC;
		cg.ndblk = end as u32;
		cg.freeoff = 1024;
		let valid = (1u16 << (end - 248)) - 1;
		let bits = byte & valid as u8;
		let full = ((1u16 << frag) - 1) as u8;
		for start in (0..end - 248).step_by(frag as usize) {
			let part = (bits >> start) & full;
			if part == full {
				cg.cs.nbfree += 1;
			} else {
				cg.cs.nffree += part.count_ones() as i32;
				let runs = fragment_runs(part, frag as usize);
				for (n, count) in cg.frsum.iter_mut().zip(runs) {
					*n += count;
				}
			}
		}
		sb.cstotal.nbfree = i64::from(cg.cs.nbfree);
		sb.cstotal.nffree = i64::from(cg.cs.nffree);
		let mut img = image(&sb);
		let off = cgo + u64::from(cg.freeoff) + 31;
		let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
		d.encode_at(SBLOCK_UFS2 as u64, &sb).unwrap();
		d.encode_at(cgo, &cg).unwrap();
		d.encode_at(off, &byte).unwrap();
		(
			Ufs {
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
			},
			cgo,
			off,
		)
	}

	#[test]
	fn release_fragments_reassembles_only_the_owned_block() {
		for config in [Config::little(), Config::big()] {
			for frag in [1u64, 2, 4, 8] {
				let (mut ufs, cgo, off) = fixture(config, frag, 256, 0);
				let fs = ufs.superblock.fsize as u64;
				for n in 0..frag {
					ufs.blk_free(248 + n, fs).unwrap();
					let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
					let expected = ((1u16 << (n + 1)) - 1) as u8;
					assert_eq!(ufs.file.decode_at::<u8>(off).unwrap(), expected);
					let complete = n + 1 == frag;
					assert_eq!(cg.cs.nbfree, i32::from(complete));
					assert_eq!(cg.cs.nffree, if complete { 0 } else { (n + 1) as i32 });
					assert_eq!(cg.frsum, fragment_runs(expected, frag as usize));
					assert_eq!(ufs.superblock.cstotal.nbfree, i64::from(cg.cs.nbfree));
					assert_eq!(ufs.superblock.cstotal.nffree, i64::from(cg.cs.nffree));
				}
				assert_eq!(
					ufs.blk_free(248, fs).unwrap_err().raw_os_error(),
					Some(libc::EIO)
				);
				// Full-block release must preserve other blocks in the same byte.
				if frag < 8 {
					ufs.blk_free(248 + frag, frag * fs).unwrap();
					assert_eq!(ufs.superblock.cstotal.nbfree, 2);
					assert_eq!(
						ufs.file.decode_at::<u8>(off).unwrap(),
						((1u16 << (2 * frag)) - 1) as u8
					);
				}
			}
		}
	}

	#[test]
	fn short_final_block_padding_is_not_free_space() {
		for config in [Config::little(), Config::big()] {
			let (mut ufs, cgo, off) = fixture(config, 8, 253, 0xe0);
			let fs = ufs.superblock.fsize as u64;
			ufs.blk_free(248, 5 * fs).unwrap();
			assert_eq!(ufs.file.decode_at::<u8>(off).unwrap(), 0xff);
			let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
			assert_eq!(cg.cs.nbfree, 0);
			assert_eq!(cg.cs.nffree, 5);
			assert_eq!(cg.frsum[5], 1);
			assert_eq!(ufs.superblock.cstotal.nbfree, 0);
			assert_eq!(ufs.superblock.cstotal.nffree, 5);
			for (bno, size) in [(253, fs), (252, 2 * fs), (248, 8 * fs), (248, fs)] {
				assert_eq!(
					ufs.blk_free(bno, size).unwrap_err().raw_os_error(),
					Some(libc::EIO)
				);
			}
			assert_eq!(ufs.file.decode_at::<u8>(off).unwrap(), 0xff);
			assert_eq!(ufs.superblock.cstotal.nffree, 5);
		}
	}

	#[test]
	fn invalid_reclamation_does_not_change_bitmap_or_counts() {
		let (mut ufs, cgo, off) = fixture(Config::little(), 8, 256, 0xfe);
		let fs = ufs.superblock.fsize as u64;
		// Cannot free a full block when some of its fragments are already free.
		assert_eq!(
			ufs.blk_free(248, 8 * fs).unwrap_err().raw_os_error(),
			Some(libc::EIO)
		);
		// An inconsistent total must be caught before changing the bitmap.
		ufs.superblock.cstotal.nffree = 0;
		assert_eq!(
			ufs.blk_free(248, fs).unwrap_err().raw_os_error(),
			Some(libc::EIO)
		);
		let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
		assert_eq!(ufs.file.decode_at::<u8>(off).unwrap(), 0xfe);
		assert_eq!(cg.cs.nbfree, 0);
		assert_eq!(cg.cs.nffree, 7);
		assert_eq!(cg.frsum[7], 1);
		assert_eq!(ufs.superblock.cstotal.nbfree, 0);
		assert_eq!(ufs.superblock.cstotal.nffree, 0);
	}
}

#[cfg(test)]
#[test]
fn exhaustive_fragment_histogram_transitions() {
	let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), Config::little())
		.decode()
		.unwrap();
	for frag in [1u64, 2, 4, 8] {
		let full = ((1u16 << frag) - 1) as u8;
		for width in 1..=frag {
			let valid = ((1u16 << width) - 1) as u8;
			for before in 0..=valid {
				for after in 0..=valid {
					cg.frsum = fragment_runs(before, frag as usize);
					apply_fragment_delta(&mut cg, before, after, frag).unwrap();
					let (blocks, frags, summary) = fragment_summary(&[after | !valid], width, frag);
					assert_eq!(cg.frsum, summary);
					let complete = width == frag && after == full;
					assert_eq!(blocks, i64::from(complete));
					assert_eq!(
						frags,
						if complete {
							0
						} else {
							i64::from(after.count_ones())
						}
					);
					assert_eq!(
						summary
							.iter()
							.enumerate()
							.map(|(i, &n)| i as i64 * i64::from(n))
							.sum::<i64>(),
						frags
					);
				}
			}
		}
	}
}

#[cfg(test)]
#[test]
fn exhaustive_cluster_split_and_merge() {
	for count in 1..=8usize {
		for cap in 1..=8 {
			for bits in 0..(1u16 << count) {
				let map = [bits as u8];
				let before = cluster_runs(&map, count, cap);
				for block in 0..count {
					let free = bits & (1 << block) == 0;
					let delta = cluster_delta(&map, count, cap, block, free).unwrap();
					let after = cluster_runs(&[(bits ^ (1 << block)) as u8], count, cap);
					for i in 1..=cap {
						assert_eq!(before[i].checked_add_signed(delta[i]), Some(after[i]));
					}
				}
			}
		}
	}
}

#[cfg(test)]
#[test]
fn cluster_metadata_tracks_full_block_transitions() {
	use crate::ufs::testfs::{image, superblock};
	for config in [Config::little(), Config::big()] {
		let mut sb = superblock();
		let fs = sb.fsize as u64;
		let bs = sb.bsize as u64;
		sb.cgsize = sb.fsize;
		sb.contigsumsize = 4;
		sb.cstotal.nbfree = 3;
		let cgo = sb.cblkno as u64 * fs;
		let mut cg: CylGroup = Decoder::new(Cursor::new([0u8; 4096]), config)
			.decode()
			.unwrap();
		cg.magic = CG_MAGIC;
		cg.ndblk = 256;
		cg.freeoff = 1024;
		cg.clustersumoff = 1052; // slot zero aliases the end of free map
		cg.clusteroff = 1072;
		cg.nextfreeoff = 1076;
		cg.nclusterblks = 32;
		cg.cs.nbfree = 3;
		let sum = cgo + u64::from(cg.clustersumoff);
		let map = cgo + u64::from(cg.clusteroff);
		let mut img = image(&sb);
		let mut d = Decoder::new(Cursor::new(&mut img[..]), config);
		d.encode_at(cgo, &cg).unwrap();
		d.write_at(cgo + 1024 + 8, &[0xff; 3]).unwrap();
		d.write_at(map + 1, &[7]).unwrap();
		d.encode_at(sum + 12, &1u32).unwrap();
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
		let check = |ufs: &mut Ufs<Cursor<Vec<u8>>>, blocks| {
			let cg: CylGroup = ufs.file.decode_at(cgo).unwrap();
			assert_eq!(cg.cs.nbfree, blocks);
			ufs.cg_check_fragments(0, &cg).unwrap();
			ufs.cg_check_clusters(0, &cg).unwrap();
		};
		check(&mut ufs, 3);
		let first = ufs.blk_alloc_full().unwrap().get();
		assert_eq!(first, 64);
		check(&mut ufs, 2);
		ufs.blk_free(first + 1, bs - fs).unwrap();
		check(&mut ufs, 2);
		ufs.blk_free(first, fs).unwrap();
		check(&mut ufs, 3);
		assert_eq!(ufs.file.decode_at::<u8>(map + 1).unwrap(), 7);
		assert_eq!(ufs.file.decode_at::<u32>(sum + 12).unwrap(), 1);
		let (start, count) = ufs.blk_alloc_run(4).unwrap();
		assert_eq!((start.get(), count), (64, 3));
		ufs.persist_superblock().unwrap();
		check(&mut ufs, 0);
		assert_eq!(ufs.superblock.cstotal.nbfree, 0);
		for n in 0..count {
			ufs.blk_free(start.get() + n as u64 * (bs / fs), bs)
				.unwrap();
		}
		check(&mut ufs, 3);
	}
}
