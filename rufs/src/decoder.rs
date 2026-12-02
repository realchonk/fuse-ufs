use std::io::{Error, ErrorKind, Read, Result, Seek, SeekFrom, Write};

use bincode_next::{
	config::{BigEndian, Configuration, Fixint, LittleEndian, MsbFirst, NoLimit, SkipBitPacking},
	error::DecodeError,
	Decode,
	Encode,
};

#[derive(Clone, Copy)]
pub enum Config {
	Little(Configuration<LittleEndian, Fixint, NoLimit>),
	Big(Configuration<BigEndian, Fixint, NoLimit, SkipBitPacking, MsbFirst>),
}

impl Config {
	pub const fn little() -> Self {
		let cfg = bincode_next::config::standard()
			.with_fixed_int_encoding()
			.with_little_endian();
		Self::Little(cfg)
	}

	pub const fn big() -> Self {
		let cfg = bincode_next::config::standard()
			.with_fixed_int_encoding()
			.with_big_endian();
		Self::Big(cfg)
	}

	fn decode<T: Decode<()>>(&self, rdr: &mut impl Read) -> Result<T> {
		match self {
			Self::Little(cfg) => bincode_next::decode_from_std_read(rdr, *cfg),
			Self::Big(cfg) => bincode_next::decode_from_std_read(rdr, *cfg),
		}
		.map_err(|e| {
			match e {
				DecodeError::Io { inner, .. } => inner,
				_ => Error::new(ErrorKind::InvalidInput, "failed to decode"),
			}
		})
	}

	fn encode(&self, wtr: &mut impl Write, x: &impl Encode) -> Result<()> {
		match self {
			Self::Little(cfg) => bincode_next::encode_into_std_write(x, wtr, *cfg),
			Self::Big(cfg) => bincode_next::encode_into_std_write(x, wtr, *cfg),
		}
		.map(|_| ())
		.map_err(|_| Error::new(ErrorKind::InvalidInput, "failed to encode"))
	}
}

pub struct Decoder<T: Read> {
	inner:  T,
	config: Config,
}

impl<T: Read> Decoder<T> {
	pub fn new(inner: T, config: Config) -> Self {
		Self { inner, config }
	}

	pub fn inner(&self) -> &T {
		&self.inner
	}

	pub(crate) fn inner_mut(&mut self) -> &mut T {
		&mut self.inner
	}

	pub fn decode<X: Decode<()>>(&mut self) -> Result<X> {
		self.config.decode(&mut self.inner)
	}

	pub fn read(&mut self, buf: &mut [u8]) -> Result<()> {
		self.inner.read_exact(buf)
	}

	pub fn config(&self) -> Config {
		self.config
	}
}

impl<T: Read + Write> Decoder<T> {
	pub fn write(&mut self, buf: &[u8]) -> Result<()> {
		self.inner.write_all(buf)
	}

	pub fn encode(&mut self, x: &impl Encode) -> Result<()> {
		self.config.encode(&mut self.inner, x)
	}

	pub fn fill(&mut self, b: u8, num: usize) -> Result<()> {
		let chunk = [b; 4096];
		let mut remaining = num;
		while remaining != 0 {
			let n = remaining.min(chunk.len());
			self.write(&chunk[..n])?;
			remaining -= n;
		}
		Ok(())
	}
}

impl<T: Read + Seek> Decoder<T> {
	pub fn read_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
		self.seek(pos)?;
		self.read(buf)
	}

	pub fn decode_at<X: Decode<()>>(&mut self, pos: u64) -> Result<X> {
		self.seek(pos)?;
		self.decode()
	}

	pub fn seek(&mut self, pos: u64) -> Result<()> {
		self.inner.seek(SeekFrom::Start(pos))?;
		Ok(())
	}

	pub fn pos(&mut self) -> Result<u64> {
		self.inner.stream_position()
	}

	pub fn seek_relative(&mut self, off: i64) -> Result<()> {
		self.inner.seek_relative(off)?;
		Ok(())
	}
}

impl<T: Read + Write + Seek> Decoder<T> {
	pub fn write_at(&mut self, pos: u64, buf: &[u8]) -> Result<()> {
		self.seek(pos)?;
		self.write(buf)
	}

	pub fn encode_at(&mut self, pos: u64, x: &impl Encode) -> Result<()> {
		// Serialize fields before touching the write-through backend.
		let mut bytes = Vec::new();
		self.config.encode(&mut bytes, x)?;
		self.write_at(pos, &bytes)
	}
}

impl<T: crate::Backend> Decoder<crate::BlockReader<T>> {
	// Bypass the page buffer for full aligned data runs, but preserve the
	// ordinary buffered path for partial fragments and unaligned reads.
	pub(crate) fn read_extent_at(&mut self, pos: u64, buf: &mut [u8]) -> Result<()> {
		let bs = self.inner.blksize();
		if pos.is_multiple_of(bs as u64) && buf.len().is_multiple_of(bs) {
			self.inner.read_aligned_at(pos, buf)
		} else {
			self.read_at(pos, buf)
		}
	}

	// Preserve read-modify-write for unaligned metadata and fragments.
	pub fn write_extent_at(&mut self, pos: u64, buf: &[u8]) -> Result<()> {
		let bs = self.inner.blksize();
		if pos.is_multiple_of(bs as u64) && buf.len().is_multiple_of(bs) {
			self.inner.write_aligned_at(pos, buf)
		} else {
			self.write_at(pos, buf)
		}
	}
}

#[cfg(test)]
mod t {
	use super::*;

	struct Failing;

	impl Read for Failing {
		fn read(&mut self, _buf: &mut [u8]) -> Result<usize> {
			Err(Error::other("device failed"))
		}
	}

	#[test]
	fn encode_at_coalesces_fields_and_preserves_neighbors() {
		use std::io::Cursor;

		use crate::BlockReader;
		for config in [Config::little(), Config::big()] {
			let mut image = vec![0xa5; 1024];
			let mut d = Decoder::new(
				BlockReader::new(Cursor::new(&mut image[..]), 512, true),
				config,
			);
			let record = (1u32, 2u64, 3u16, [4u32; 8]);
			d.encode_at(20, &record).unwrap();
			assert_eq!(d.inner().write_epoch(), 1);
			assert_eq!(
				d.decode_at::<(u32, u64, u16, [u32; 8])>(20).unwrap(),
				record
			);
			d.encode_at(500, &record).unwrap();
			assert_eq!(d.inner().write_epoch(), 3);
			assert_eq!(
				d.decode_at::<(u32, u64, u16, [u32; 8])>(500).unwrap(),
				record
			);
			d.seek(100).unwrap();
			d.fill(0, 12).unwrap();
			assert_eq!(d.inner().write_epoch(), 4);
			assert_eq!(image[19], 0xa5);
			assert_eq!(image[66], 0xa5);
			assert_eq!(image[99], 0xa5);
			assert_eq!(&image[100..112], &[0; 12]);
			assert_eq!(image[112], 0xa5);
			assert_eq!(image[499], 0xa5);
			assert_eq!(image[546], 0xa5);
		}
	}

	/// A read error reaches the caller instead of "failed to decode".
	#[test]
	fn decode_passes_io_error() {
		let e = Decoder::new(Failing, Config::little())
			.decode::<u32>()
			.unwrap_err();
		assert_eq!(e.kind(), ErrorKind::Other);
		assert_eq!(e.to_string(), "device failed");
	}
}
