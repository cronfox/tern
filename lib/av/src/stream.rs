//! Seekable media input for files whose bytes must be requested by range.

use std::{
	io::{self, Read, Seek, SeekFrom},
	sync::{Arc, Weak},
};

use parking_lot::Mutex;

// The guard owns the origin's grant. Dropping the sender interrupts
// decoder startup, including a process waiting for network input.
struct Grant {
	_guard: Box<dyn Send>,
	_live:  flume::Sender<()>,
}

/// A private loopback capability for one playback attempt. No `Debug` or
/// `Display`: the address must never appear in diagnostics.
pub struct PlaybackUrl {
	pub(crate) address: String,
	pub(crate) revoked: flume::Receiver<()>,
	grant:              Arc<Mutex<Option<Grant>>>,
}

impl PlaybackUrl {
	/// Holds `guard` until this decoder closes or its view revokes access.
	pub fn new(address: String, guard: impl Send + 'static) -> Self {
		let (live, revoked) = flume::bounded(0);
		let grant = Grant { _guard: Box::new(guard), _live: live };
		Self { address, revoked, grant: Arc::new(Mutex::new(Some(grant))) }
	}
}

/// Revokes a single player's URL on drop, even while the decoder is
/// opening. A failed decoder does not keep its grant alive through this
/// scope, and other players of the same source have independent scopes.
#[derive(Default)]
pub struct PlaybackScope {
	active: Mutex<Weak<Mutex<Option<Grant>>>>,
}

impl PlaybackScope {
	/// Binds the next backend's capability to this view.
	pub fn bind(&self, url: &PlaybackUrl) {
		let previous = std::mem::replace(&mut *self.active.lock(), Arc::downgrade(&url.grant));
		if let Some(previous) = previous.upgrade() {
			previous.lock().take();
		}
	}
}

impl Drop for PlaybackScope {
	fn drop(&mut self) {
		if let Some(active) = self.active.get_mut().upgrade() {
			active.lock().take();
		}
	}
}

/// Original container bytes, shared by independent decoder cursors.
/// The length belongs to this version of the file. Reads may block and must
/// run off the UI thread.
pub trait StreamSource: Send + Sync + 'static {
	/// Total file size in bytes.
	fn len(&self) -> u64;

	/// Whether this version of the file is empty.
	fn is_empty(&self) -> bool {
		self.len() == 0
	}

	/// Reads up to `buf.len()` bytes at `offset`.
	///
	/// # Errors
	/// Returns the source error if the requested bytes are unavailable.
	fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize>;

	/// A private, range-capable URL for players that cannot read a cursor.
	/// Mint a separate capability per call. Never log the URL.
	///
	/// # Errors
	/// Returns `Unsupported` when only direct reads are available.
	fn playback_url(&self) -> io::Result<PlaybackUrl> {
		Err(io::ErrorKind::Unsupported.into())
	}

	/// Computes waveform peaks where the file lives, without transferring
	/// the track just to draw the timeline.
	///
	/// # Errors
	/// Returns `Unsupported` when the source cannot produce a waveform.
	fn waveform(&self, _bins: usize) -> io::Result<Vec<f32>> {
		Err(io::ErrorKind::Unsupported.into())
	}
}

/// One decoder's cursor. Tiny packet reads share a bounded window. A seek
/// never performs I/O, even when probing the index at the end of a movie.
pub struct StreamReader {
	source: Arc<dyn StreamSource>,
	pos:    u64,
	start:  u64,
	window: Vec<u8>,
}

impl StreamReader {
	/// Starts at the beginning without fetching any bytes.
	pub fn new(source: Arc<dyn StreamSource>) -> Self {
		Self { source, pos: 0, start: 0, window: Vec::new() }
	}

	/// The size advertised by the source.
	pub fn len(&self) -> u64 {
		self.source.len()
	}

	/// Whether there are no media bytes.
	pub fn is_empty(&self) -> bool {
		self.source.is_empty()
	}
}

impl Read for StreamReader {
	fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
		const WINDOW: u64 = 256 << 10;
		let left = self.len().saturating_sub(self.pos);
		if out.is_empty() || left == 0 {
			return Ok(0);
		}
		if !(self.start..self.start + self.window.len() as u64).contains(&self.pos) {
			self.window.resize(left.min(WINDOW) as usize, 0);
			match self.source.read_at(self.pos, &mut self.window) {
				Ok(n) => self.window.truncate(n),
				Err(err) => {
					self.window.clear();
					return Err(err);
				},
			}
			self.start = self.pos;
		}
		let at = (self.pos - self.start) as usize;
		let n = out.len().min(self.window.len() - at);
		out[..n].copy_from_slice(&self.window[at..at + n]);
		self.pos += n as u64;
		Ok(n)
	}
}

impl Seek for StreamReader {
	fn seek(&mut self, from: SeekFrom) -> io::Result<u64> {
		self.pos = match from {
			SeekFrom::Start(pos) => Some(pos),
			SeekFrom::Current(delta) => self.pos.checked_add_signed(delta),
			SeekFrom::End(delta) => self.len().checked_add_signed(delta),
		}
		.ok_or(io::ErrorKind::InvalidInput)?;
		Ok(self.pos)
	}
}

#[cfg(test)]
mod tests {
	use std::sync::atomic::{AtomicU64, Ordering};

	use super::*;

	/// A sparse stream whose first and last words are the only parts available.
	#[derive(Default)]
	struct Sparse {
		transferred: AtomicU64,
	}

	impl StreamSource for Sparse {
		fn len(&self) -> u64 {
			(5 << 30) + 4
		}

		fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
			let end = offset + buf.len() as u64;
			if end > self.len() || (offset < self.len() - 4 && end > 1 << 20) {
				buf.fill(0xff);
				return Err(io::ErrorKind::InvalidInput.into());
			}
			self
				.transferred
				.fetch_add(buf.len() as u64, Ordering::Relaxed);
			buf.fill(0);
			if offset == 0 {
				buf[..4].copy_from_slice(b"ftyp");
			} else if offset == self.len() - 4 {
				buf.copy_from_slice(b"moov");
			}
			Ok(buf.len())
		}
	}

	#[test]
	fn closing_one_scope_revokes_only_its_in_flight_player() {
		let (guard, closed) = flume::bounded::<()>(0);
		let (other_guard, other_closed) = flume::bounded::<()>(0);
		let first = PlaybackUrl::new("http://127.0.0.1:1234/one".into(), guard);
		let second = PlaybackUrl::new("http://127.0.0.1:1234/two".into(), other_guard);
		let view = PlaybackScope::default();
		let handoff = PlaybackScope::default();
		view.bind(&first);
		handoff.bind(&second);

		drop(view);
		assert!(closed.is_disconnected() && first.revoked.is_disconnected());
		assert!(!other_closed.is_disconnected() && !second.revoked.is_disconnected());

		// A backend that declines a file should not keep its grant alive
		// merely because the view is still trying other backends.
		drop(second);
		assert!(other_closed.is_disconnected());
	}

	#[test]
	fn a_tail_probe_skips_the_body_and_reads_only_to_eof() {
		let source = Arc::new(Sparse::default());
		let mut reader = StreamReader::new(source.clone());
		let mut word = [0; 4];
		reader.read_exact(&mut word).unwrap();
		assert_eq!(&word, b"ftyp");
		let head = source.transferred.load(Ordering::Relaxed);
		reader.seek(SeekFrom::Current(-4)).unwrap();
		reader.read_exact(&mut word).unwrap();
		assert_eq!(&word, b"ftyp");
		assert_eq!(reader.seek(SeekFrom::End(-4)).unwrap(), 5 << 30);
		reader.read_exact(&mut word).unwrap();
		assert_eq!(&word, b"moov");
		assert_eq!(reader.read(&mut word).unwrap(), 0);
		assert_eq!(source.transferred.load(Ordering::Relaxed), head + 4);
	}

	#[test]
	fn failed_seeks_and_reads_never_relabel_stale_bytes() {
		let mut reader = StreamReader::new(Arc::new(Sparse::default()));
		let mut word = [0; 4];
		reader.read_exact(&mut word).unwrap();
		assert!(reader.seek(SeekFrom::Current(-5)).is_err());
		assert_eq!(reader.stream_position().unwrap(), 4);
		reader.seek(SeekFrom::Start(1 << 30)).unwrap();
		assert_eq!(reader.read(&mut word).unwrap_err().kind(), io::ErrorKind::InvalidInput);
		reader.rewind().unwrap();
		reader.read_exact(&mut word).unwrap();
		assert_eq!(&word, b"ftyp");
	}
}
