//! POSIX/USTAR, GNU, and PAX tar archive reader with resource [`Limits`].
//!
//! Handles plain `.tar` slices zero-copy and decompressed tar streams from
//! `.tar.gz`, `.tar.bz2`, `.tar.xz`, `.tar.zst`, `.tar.Z`, and `.deb`.

use std::{
	borrow::Cow,
	io::{Read, Seek},
};

use crate::{
	Entry, EntryKind, Error, Limits, Method, normalize_path,
	seek::{self, Output, Reader, Source},
	util::{check_entry_count, check_entry_size, check_total_size},
};

/// Size of a tar header/padding block in bytes.
const BLOCK_SIZE: usize = 512;
/// Maximum byte length accepted for a GNU long name/link or PAX header block.
const MAX_META_BLOCK: u64 = 1 << 20;

/// Metadata for a single parsed tar entry.
#[derive(Clone, Debug)]
struct TarRecord {
	/// Normalized path.
	path:   String,
	/// Byte offset of payload inside `TarArchive::data`.
	offset: usize,
	/// Payload byte length.
	size:   u64,
}

/// Parsed tar archive backed by either a borrowed or owned byte buffer.
pub struct TarArchive<'a> {
	data:    Cow<'a, [u8]>,
	records: Vec<TarRecord>,
}

/// PAX extended attributes parsed from a `x` (per-entry) or `g` (global) block.
#[derive(Default, Clone)]
struct PaxAttrs {
	path:     Option<String>,
	linkpath: Option<String>,
	size:     Option<u64>,
	mtime:    Option<i64>,
}

/// Returns whether `bytes` begins with a valid 512-byte tar header.
pub fn sniff(bytes: &[u8]) -> bool {
	if bytes.len() < BLOCK_SIZE {
		return false;
	}
	let block = &bytes[..BLOCK_SIZE];
	if block.iter().all(|&b| b == 0) {
		return false;
	}
	if !verify_checksum(block) {
		return false;
	}
	let magic = &block[257..263];
	if magic == b"ustar\0" || magic == b"ustar " {
		return true;
	}
	// Pre-POSIX V7 tar: non-empty ASCII name, valid octal size, recognized
	// typeflag.
	let typeflag = block[156];
	let valid_type = matches!(typeflag, 0 | b'0'..=b'7' | b'g' | b'x' | b'L' | b'K' | b'V');
	block[0] != 0 && valid_type && parse_tar_number(&block[124..136]).is_some()
}

impl<'a> TarArchive<'a> {
	/// Parses a tar archive from `data`, enforcing `limits`.
	pub(crate) fn open(data: Cow<'a, [u8]>, limits: Limits) -> Result<(Self, Vec<Entry>), Error> {
		let (records, entries) = Self::index(&mut data.as_ref(), limits)?;
		Ok((Self { data, records }, entries))
	}

	fn index(
		bytes: &mut impl Source,
		limits: Limits,
	) -> Result<(Vec<TarRecord>, Vec<Entry>), Error> {
		let mut offset = 0usize;
		let mut metadata_bytes = 0usize;
		let mut entries = Vec::new();
		let mut records: Vec<TarRecord> = Vec::new();
		let mut total_size = 0u64;
		let mut gnu_long_name: Option<String> = None;
		let mut gnu_long_link: Option<String> = None;
		let mut global_pax = PaxAttrs::default();
		let mut next_pax: Option<PaxAttrs> = None;
		let mut saw_header = false;

		while bytes.len().saturating_sub(offset) >= BLOCK_SIZE {
			let header = bytes.at(offset, BLOCK_SIZE)?;
			offset += BLOCK_SIZE;

			if header.iter().all(|&b| b == 0) {
				// Standard tar terminator (one or two zero blocks).
				break;
			}
			if !verify_checksum(header) {
				return Err(Error::Malformed("corrupt tar header checksum".into()));
			}
			saw_header = true;

			let typeflag = header[156];
			let header_size = parse_tar_number(&header[124..136])
				.ok_or_else(|| Error::Malformed("invalid tar entry size".into()))?;
			let header_mtime = parse_tar_signed(&header[136..148]);

			match typeflag {
				b'L' | b'K' => {
					if header_size > MAX_META_BLOCK {
						return Err(Error::TooLarge(
							stencil_i18n::tr!("error.it_exceeds_the_size_limit").into_owned(),
						));
					}
					let len = usize::try_from(header_size)
						.map_err(|_| Error::Malformed("tar long metadata too large".into()))?;
					let payload = bytes.at(offset, len)?;
					let trimmed = strip_trailing_nul(payload);
					let text = String::from_utf8_lossy(trimmed).into_owned();
					if typeflag == b'L' {
						gnu_long_name = Some(text);
					} else {
						gnu_long_link = Some(text);
					}
					offset = advance_blocks(offset, len, bytes.len())?;
					continue;
				},
				b'x' | b'g' => {
					if header_size > MAX_META_BLOCK {
						return Err(Error::TooLarge(
							stencil_i18n::tr!("error.it_exceeds_the_size_limit").into_owned(),
						));
					}
					let len = usize::try_from(header_size)
						.map_err(|_| Error::Malformed("tar PAX header too large".into()))?;
					let payload = bytes.at(offset, len)?;
					if typeflag == b'g' {
						parse_pax_records(payload, &mut global_pax)?;
					} else {
						let mut attrs = global_pax.clone();
						parse_pax_records(payload, &mut attrs)?;
						next_pax = Some(attrs);
					}
					offset = advance_blocks(offset, len, bytes.len())?;
					continue;
				},
				_ => {},
			}

			let pax = next_pax.take().unwrap_or_else(|| global_pax.clone());
			let size = pax.size.unwrap_or(header_size);
			let modified = pax.mtime.or(header_mtime).filter(|&t| t != 0);

			let raw_name = if let Some(long) = gnu_long_name.take() {
				long
			} else if let Some(pax_path) = pax.path {
				pax_path
			} else {
				ustar_name(header)
			};

			let raw_link = if let Some(long_link) = gnu_long_link.take() {
				Some(long_link)
			} else if let Some(pax_link) = pax.linkpath {
				Some(pax_link)
			} else {
				let link_bytes = strip_trailing_nul(&header[157..257]);
				if link_bytes.is_empty() {
					None
				} else {
					Some(String::from_utf8_lossy(link_bytes).into_owned())
				}
			};

			let payload_len = usize::try_from(size).map_err(|_| {
				Error::TooLarge(stencil_i18n::tr!(
					"error.entry_exceeds_size_limit",
					name = raw_name.as_str()
				))
			})?;
			let data_offset = offset;
			let data_end = data_offset.checked_add(payload_len).ok_or_else(truncated)?;
			if data_end > bytes.len() {
				return Err(truncated());
			}
			offset = advance_blocks(data_offset, payload_len, bytes.len())?;

			// Skip non-filesystem meta entries (devices, FIFOs, volume labels).
			if matches!(typeflag, b'3' | b'4' | b'6' | b'V') {
				continue;
			}

			let path = normalize_path(&raw_name);
			if path.is_empty() {
				continue;
			}

			let (kind, entry_offset, entry_size, link_target) = match typeflag {
				b'5' => (EntryKind::Directory, data_offset, 0u64, None),
				b'2' => (EntryKind::Symlink, data_offset, 0u64, raw_link),
				b'1' => {
					// Hard link: resolve to target's data slice if already indexed.
					let target_norm = raw_link.as_deref().map(normalize_path);
					if let Some(target_rec) = target_norm.as_deref().and_then(|target| {
						records.iter().find(|rec| rec.path == target).or_else(|| {
							records
								.iter()
								.find(|rec| rec.path.eq_ignore_ascii_case(target))
						})
					}) {
						(EntryKind::File, target_rec.offset, target_rec.size, None)
					} else {
						(EntryKind::Symlink, data_offset, 0u64, raw_link)
					}
				},
				0 | b'0' => {
					if raw_name.ends_with('/') {
						(EntryKind::Directory, data_offset, 0u64, None)
					} else {
						(EntryKind::File, data_offset, size, None)
					}
				},
				_ => continue,
			};

			// A global PAX path or link can be repeated without repeating its
			// bytes in the archive. Bound the expanded index as well.
			metadata_bytes = metadata_bytes
				.saturating_add(path.len())
				.saturating_add(link_target.as_ref().map_or(0, String::len));
			if metadata_bytes > seek::MAX_INDEX {
				return Err(seek::too_large());
			}
			check_entry_count(entries.len() + 1, limits)?;
			total_size = total_size.saturating_add(entry_size);
			check_total_size(total_size, limits)?;

			let index = records.len();
			records.push(TarRecord { path: path.clone(), offset: entry_offset, size: entry_size });
			entries.push(Entry::new(
				path,
				kind,
				entry_size,
				None,
				Method::Stored,
				false,
				modified,
				link_target,
				index,
			));
		}

		if !saw_header {
			while offset < bytes.len() {
				let len = (bytes.len() - offset).min(64 << 10);
				if bytes.at(offset, len)?.iter().any(|&b| b != 0) {
					return Err(Error::Malformed("not a valid tar archive".into()));
				}
				offset += len;
			}
		}

		Ok((records, entries))
	}

	/// Reads the entry at `index` under `limits`.
	pub(crate) fn read_entry(&self, index: usize, limits: Limits) -> Result<Cow<'a, [u8]>, Error> {
		let rec = self
			.records
			.get(index)
			.ok_or_else(|| Error::Malformed("invalid tar entry index".into()))?;
		check_entry_size(rec.size, limits, &rec.path)?;
		let len = usize::try_from(rec.size).map_err(|_| {
			Error::TooLarge(stencil_i18n::tr!(
				"error.entry_exceeds_size_limit",
				name = rec.path.as_str()
			))
		})?;
		let end = rec.offset.checked_add(len).ok_or_else(truncated)?;
		match &self.data {
			Cow::Borrowed(slice) => {
				let bytes = slice.get(rec.offset..end).ok_or_else(truncated)?;
				Ok(Cow::Borrowed(bytes))
			},
			Cow::Owned(vec) => {
				let bytes = vec.get(rec.offset..end).ok_or_else(truncated)?;
				Ok(Cow::Owned(bytes.to_vec()))
			},
		}
	}
}

/// Index the headers without reading the intervening file payloads.
pub(crate) fn query(
	mut source: Reader<impl Read + Seek>,
	member: Option<&str>,
	limits: Limits,
) -> Result<Output, Error> {
	let (records, entries) = TarArchive::index(&mut source, seek::index_limits(limits))?;
	let Some(path) = member else {
		return Ok(Output::Listing { format: crate::Format::Tar, entries });
	};
	let entry = seek::find(&entries, path)?;
	check_entry_size(entry.size, limits, path)?;
	let len = usize::try_from(entry.size).map_err(|_| seek::too_large())?;
	let offset = records[entry.index()].offset;
	Ok(Output::Member(source.payload(offset, len)?))
}

/// Advances `offset` past `payload_len` bytes rounded up to a 512-byte
/// boundary.
fn advance_blocks(offset: usize, payload_len: usize, total: usize) -> Result<usize, Error> {
	let padded = payload_len
		.checked_add(BLOCK_SIZE - 1)
		.map(|n| (n / BLOCK_SIZE) * BLOCK_SIZE)
		.ok_or_else(truncated)?;
	let next = offset.checked_add(padded).ok_or_else(truncated)?;
	Ok(next.min(total))
}

/// Verifies the 512-byte tar header checksum (accepting both unsigned and
/// legacy signed sums).
fn verify_checksum(header: &[u8]) -> bool {
	let Some(stored) = parse_tar_number(&header[148..156]) else {
		return false;
	};
	let mut unsigned = 0u64;
	let mut signed = 0i64;
	for (i, &b) in header.iter().enumerate() {
		let byte = if (148..156).contains(&i) { b' ' } else { b };
		unsigned += u64::from(byte);
		signed += i64::from(byte as i8);
	}
	stored == unsigned || (signed >= 0 && stored == signed as u64)
}

/// Parses an octal or GNU base-256 unsigned integer field from a tar header.
fn parse_tar_number(field: &[u8]) -> Option<u64> {
	if field.is_empty() {
		return None;
	}
	if field[0] & 0x80 != 0 {
		// GNU base-256 positive integer (MSB bit 7 set).
		let mut value = u64::from(field[0] & 0x7f);
		for &b in &field[1..] {
			value = value.checked_mul(256)?.checked_add(u64::from(b))?;
		}
		return Some(value);
	}
	let trimmed = trim_octal_field(field);
	if trimmed.is_empty() {
		return Some(0);
	}
	let mut value = 0u64;
	for &b in trimmed {
		if !(b'0'..=b'7').contains(&b) {
			return None;
		}
		value = value.checked_mul(8)?.checked_add(u64::from(b - b'0'))?;
	}
	Some(value)
}

/// Parses an octal or GNU base-256 signed integer (used for `mtime`).
fn parse_tar_signed(field: &[u8]) -> Option<i64> {
	if field.is_empty() {
		return None;
	}
	if field[0] & 0x80 != 0 {
		// Base-256: 0x80 positive, 0xff negative (two's complement).
		let negative = field[0] & 0x40 != 0;
		let mut acc: i128 = if negative { -1 } else { 0 };
		let first = if negative {
			i128::from(field[0] | 0x80) - 256
		} else {
			i128::from(field[0] & 0x7f)
		};
		acc = (acc << 7) | (first & 0x7f);
		for &b in &field[1..] {
			acc = acc.checked_mul(256)?.checked_add(i128::from(b))?;
		}
		return i64::try_from(acc).ok();
	}
	parse_tar_number(field).and_then(|v| i64::try_from(v).ok())
}

/// Trims leading spaces/NULs and trailing spaces/NULs from an octal field.
fn trim_octal_field(field: &[u8]) -> &[u8] {
	let mut start = 0;
	while start < field.len() && matches!(field[start], b' ' | 0) {
		start += 1;
	}
	let mut end = start;
	while end < field.len() && !matches!(field[end], b' ' | 0) {
		end += 1;
	}
	&field[start..end]
}

/// Extracts `prefix/name` from a USTAR or V7 header block.
fn ustar_name(header: &[u8]) -> String {
	let name = String::from_utf8_lossy(strip_trailing_nul(&header[0..100]));
	let magic = &header[257..263];
	if magic == b"ustar\0" || magic == b"ustar " {
		let prefix = strip_trailing_nul(&header[345..500]);
		if !prefix.is_empty() {
			let prefix = String::from_utf8_lossy(prefix);
			return format!("{prefix}/{name}");
		}
	}
	name.into_owned()
}

/// Strips from the first NUL byte onward.
fn strip_trailing_nul(bytes: &[u8]) -> &[u8] {
	let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
	&bytes[..end]
}

/// Parses PAX extended header records (`<len> <key>=<value>\n`) into `attrs`.
fn parse_pax_records(mut data: &[u8], attrs: &mut PaxAttrs) -> Result<(), Error> {
	while !data.is_empty() {
		let Some(space) = data.iter().position(|&b| b == b' ') else {
			break;
		};
		let len_str = std::str::from_utf8(&data[..space])
			.map_err(|_| Error::Malformed("invalid PAX record length".into()))?;
		let record_len: usize = len_str
			.parse()
			.map_err(|_| Error::Malformed("invalid PAX record length".into()))?;
		if record_len < space + 2 || record_len > data.len() {
			return Err(Error::Malformed("truncated PAX record".into()));
		}
		let body = &data[space + 1..record_len];
		let body = body.strip_suffix(b"\n").unwrap_or(body);
		if let Some(eq) = body.iter().position(|&b| b == b'=') {
			let key = &body[..eq];
			let val = &body[eq + 1..];
			match key {
				b"path" => {
					attrs.path = Some(String::from_utf8_lossy(val).into_owned());
				},
				b"linkpath" => {
					attrs.linkpath = Some(String::from_utf8_lossy(val).into_owned());
				},
				b"size" => {
					if let Ok(s) = std::str::from_utf8(val)
						&& let Ok(n) = s.parse::<u64>()
					{
						attrs.size = Some(n);
					}
				},
				b"mtime" => {
					if let Ok(s) = std::str::from_utf8(val) {
						let whole = s.split('.').next().unwrap_or(s);
						if let Ok(secs) = whole.parse::<i64>() {
							attrs.mtime = Some(secs);
						}
					}
				},
				_ => {},
			}
		}
		data = &data[record_len..];
	}
	Ok(())
}

/// Returns a malformed truncation error for tar archives.
fn truncated() -> Error {
	Error::Malformed("truncated tar archive".into())
}
