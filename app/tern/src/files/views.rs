//! Host-side, read-only views. Small answers need a single reply. Larger
//! ones (usually an explicitly opened archive member) advance only when the
//! same connection requests the next piece.

use std::{
	io::{self, Read, Seek, SeekFrom},
	path::Path,
	sync::Arc,
	time::{Duration, Instant},
};

use bytes::Bytes;
use prost::Message;
use stencil_hash::HashMap;

use super::{
	disk,
	wire::{CHUNK, Error, Reply},
};
use crate::pb::files::{Waveform, file_view::Op};

/// At most one maximum-size extracted entry's worth of pending answers per
/// connection. Abandoned answers expire even if the link remains open.
pub(super) const MAX_RESULT: u64 = stencil_archive::Limits::DEFAULT.max_entry_size + 16; // Allow the protobuf envelope.
const KEEP: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Answers {
	pending: HashMap<u64, Transfer>,
}

struct Transfer {
	bytes:   Bytes,
	next:    usize,
	expires: Instant,
}

impl Answers {
	pub(super) fn deadline(&self) -> Option<Instant> {
		self.pending.values().map(|t| t.expires).min()
	}

	pub(super) fn expire(&mut self, now: Instant) {
		self.pending.retain(|_, t| t.expires > now);
	}

	pub(super) fn start(&mut self, id: u64, bytes: Bytes) -> Reply {
		let size = bytes.len() as u64;
		if bytes.len() <= CHUNK {
			return Reply::Bytes { id, offset: 0, bytes, size, last: true };
		}
		let held: u64 = self.pending.values().map(|t| t.bytes.len() as u64).sum();
		if size > MAX_RESULT.saturating_sub(held) {
			return Reply::Failed { id, error: Error::TooLarge(size) };
		}
		let first = bytes.slice(..CHUNK);
		self
			.pending
			.insert(id, Transfer { bytes, next: CHUNK, expires: Instant::now() + KEEP });
		Reply::Bytes { id, offset: 0, bytes: first, size, last: false }
	}

	pub(super) fn cancel(&mut self, id: u64) {
		self.pending.remove(&id);
	}

	pub(super) fn next(&mut self, id: u64, offset: u64) -> Reply {
		let Some(item) = self
			.pending
			.get_mut(&id)
			.filter(|item| item.next as u64 == offset)
		else {
			return Reply::Failed {
				id,
				error: Error::Io(String::from("file view expired or out of sequence")),
			};
		};
		let size = item.bytes.len();
		let end = size.min(item.next + CHUNK);
		let bytes = item.bytes.slice(item.next..end);
		let last = end == size;
		if last {
			self.pending.remove(&id);
		} else {
			item.next = end;
			item.expires = Instant::now() + KEEP;
		}
		Reply::Bytes { id, offset, bytes, size: size as u64, last }
	}
}

/// Keep the checked descriptor for the probe; reopening by path after a
/// stat could block on a replacement FIFO.
struct Track(std::fs::File, u64);

impl stencil_av::StreamSource for Track {
	fn len(&self) -> u64 {
		self.1
	}

	fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
		let mut file = &self.0;
		file.seek(SeekFrom::Start(offset))?;
		file.read_exact(buf)?;
		Ok(buf.len())
	}
}

pub(super) fn compute(path: &Path, op: Op) -> io::Result<Bytes> {
	match op {
		Op::Archive(request) => super::archive::serve(path, request),
		Op::Text(request) => super::text_pages::serve(path, request),
		Op::Hex(request) => super::hex::serve(path, request),
		Op::Waveform(bins @ 1..=4096) => {
			let file = disk::open_regular(path)?;
			let len = file.metadata()?.len();
			let ext = path
				.extension()
				.and_then(|e| e.to_str())
				.map(str::to_ascii_lowercase);
			let source = stencil_av::MediaSource::stream(Arc::new(Track(file, len)), ext);
			let peaks =
				stencil_av::extract_waveform(&source, bins as usize).map_err(io::Error::other)?;
			Ok(Waveform { peaks }.encode_to_vec().into())
		},
		Op::Waveform(_) | Op::Next(_) | Op::Cancel(_) => Err(io::ErrorKind::InvalidInput.into()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn member_bytes_are_pulled_in_order_only_by_the_requesting_connection() {
		let mut answers = Answers::default();
		let mut payload = vec![1; CHUNK];
		payload.extend_from_slice(b"last");
		let first = answers.start(4, payload.into());
		assert!(matches!(first,Reply::Bytes{offset:0,last:false,bytes,..} if bytes.len()==CHUNK));
		assert!(matches!(Answers::default().next(4, CHUNK as u64), Reply::Failed { .. }));
		assert!(matches!(answers.next(4, 1), Reply::Failed { .. }));
		assert!(
			matches!(answers.next(4,CHUNK as u64),Reply::Bytes{bytes,last:true,..} if bytes==&b"last"[..])
		);
		assert!(matches!(answers.next(4, CHUNK as u64), Reply::Failed { .. }));
	}

	#[test]
	fn a_stalled_transfer_releases_its_result() {
		let mut answers = Answers::default();
		let _ = answers.start(1, vec![0; CHUNK + 1].into());
		answers.expire(Instant::now() + KEEP);
		assert!(matches!(answers.next(1, CHUNK as u64), Reply::Failed { .. }));
	}
}
