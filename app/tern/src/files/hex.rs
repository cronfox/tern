//! A remote hex view pages and copies the original bytes, but sends a
//! find to the host one bounded stride at a time. Only match offsets come
//! back, even when the next match is gigabytes away.

use std::{
	io::{self, Read as _, Seek, SeekFrom},
	ops::Range,
	path::Path,
};

use bytes::Bytes;
use prost::Message;
use stencil_code::limits;
use stencil_editor::{ByteSource, hex::Pattern};

use super::{disk, reader::Reader};
use crate::pb::files::{HexMatches, HexRequest, file_view::Op};

/// Bound the extra overlap a request can ask the host to read.
const MAX_NEEDLE: usize = limits::HEX_PAGE;

impl ByteSource for Reader {
	fn len(&self) -> u64 {
		Reader::len(self)
	}

	fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
		Reader::read_at(self, offset, buf)
	}

	fn search(
		&self,
		pattern: &Pattern,
		starts: Range<usize>,
		limit: usize,
	) -> io::Result<Option<Vec<usize>>> {
		if !self.supports_queries() {
			return Ok(None);
		}
		let query = request(pattern, starts.clone(), limit)?;
		let bytes = self.query(Op::Hex(query))?;
		decode(bytes, starts, limit).map(Some)
	}
}

/// Send the parsed pattern, not the query text: hex bytes never fold.
fn request(pattern: &Pattern, starts: Range<usize>, limit: usize) -> io::Result<HexRequest> {
	if pattern.bytes.len() > MAX_NEEDLE {
		return Err(io::Error::new(io::ErrorKind::InvalidInput, "hex search pattern too long"));
	}
	Ok(HexRequest {
		offset: starts.start as u64,
		starts: starts.len() as u32,
		needle: Bytes::copy_from_slice(&pattern.bytes),
		fold:   pattern.fold,
		limit:  limit as u32,
	})
}

/// Reject invalid offsets before they reach selection and rail arithmetic.
fn decode(bytes: Bytes, starts: Range<usize>, limit: usize) -> io::Result<Vec<usize>> {
	// A relative offset fits in three varint bytes. Bound the repeated field
	// before prost allocates a vector for it.
	if bytes.len() > 4 * limit + 8 {
		return Err(io::ErrorKind::InvalidData.into());
	}
	let HexMatches { offsets } =
		HexMatches::decode(bytes).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
	if offsets.len() > limit
		|| offsets.last().is_some_and(|&i| i as usize >= starts.len())
		|| !offsets.windows(2).all(|pair| pair[0] < pair[1])
	{
		return Err(io::ErrorKind::InvalidData.into());
	}
	Ok(offsets
		.into_iter()
		.map(|i| starts.start + i as usize)
		.collect())
}

/// Searches one stride, including enough lookahead for the last possible start.
pub(super) fn serve(path: &Path, request: HexRequest) -> io::Result<Bytes> {
	let starts = request.starts as usize;
	let limit = request.limit as usize;
	if !(1..=limits::HEX_SCAN).contains(&starts)
		|| !(1..=limits::FIND_CAP).contains(&limit)
		|| !(1..=MAX_NEEDLE).contains(&request.needle.len())
	{
		return Err(io::ErrorKind::InvalidInput.into());
	}
	let mut file = disk::open_regular(path)?;
	let len = starts + request.needle.len() - 1;
	if file.metadata()?.len().saturating_sub(request.offset) < len as u64 {
		return Err(io::ErrorKind::UnexpectedEof.into());
	}
	file.seek(SeekFrom::Start(request.offset))?;
	let mut buf = vec![0; len];
	file.read_exact(&mut buf)?;
	// Fold the scratch space once rather than comparing a potentially long
	// common prefix at every candidate in a case-insensitive search.
	let mut pattern = Pattern { bytes: request.needle.into(), fold: false };
	if request.fold {
		buf.make_ascii_lowercase();
		pattern.bytes.make_ascii_lowercase();
	}
	let offsets = pattern
		.offsets(&buf)
		.take(limit)
		.map(|i| i as u32)
		.collect();
	Ok(HexMatches { offsets }.encode_to_vec().into())
}

#[cfg(test)]
mod tests {
	use std::io::Write as _;

	use tempfile::NamedTempFile;

	use super::*;

	#[test]
	fn host_finds_cross_stride_and_distant_matches_without_file_bytes() {
		let mut file = NamedTempFile::new().unwrap();
		let boundary = limits::HEX_SCAN;
		let distant = 5 * boundary + 17;
		file.seek(SeekFrom::Start((boundary - 2) as u64)).unwrap();
		file.write_all(b"MaGic").unwrap();
		file.seek(SeekFrom::Start(distant as u64)).unwrap();
		file.write_all(b"magic").unwrap();
		let scan = |range: Range<usize>, fold: bool| {
			let pattern = Pattern::parse("magic", !fold).unwrap();
			let request = request(&pattern, range.clone(), 10).unwrap();
			let reply = serve(file.path(), request).unwrap();
			assert!(reply.len() < 16, "one match should only send its offset");
			decode(reply, range, 10).unwrap()
		};
		assert_eq!(scan(0..boundary, true), [boundary - 2]);
		assert!(scan(0..boundary, false).is_empty());
		assert!(scan(boundary..2 * boundary, true).is_empty());
		assert_eq!(scan(5 * boundary..distant + 1, false), [distant]);
	}

	#[test]
	fn host_limits_overlapping_binary_matches_and_rejects_unbounded_scans() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(&[0xff; 10]).unwrap();
		let pattern = Pattern::parse("ff ff", false).unwrap();
		let query = request(&pattern, 1..9, 3).unwrap();
		let reply = serve(file.path(), query.clone()).unwrap();
		assert_eq!(decode(reply, 1..9, 3).unwrap(), [1, 2, 3]);
		for invalid in [
			HexRequest { starts: u32::MAX, ..query.clone() },
			HexRequest { limit: u32::MAX, ..query.clone() },
			HexRequest { needle: Bytes::new(), ..query.clone() },
			HexRequest { needle: vec![0; MAX_NEEDLE + 1].into(), ..query.clone() },
		] {
			assert_eq!(serve(file.path(), invalid).unwrap_err().kind(), io::ErrorKind::InvalidInput);
		}
		assert!(serve(file.path().parent().unwrap(), query).is_err());
	}

	#[test]
	fn invalid_reply_cannot_select_outside_the_search_window() {
		for offsets in [vec![1, 0], vec![2, 2], vec![4], vec![0, 1, 2, 3]] {
			let bytes = HexMatches { offsets }.encode_to_vec().into();
			assert_eq!(decode(bytes, 20..24, 3).unwrap_err().kind(), io::ErrorKind::InvalidData);
		}
	}
}
