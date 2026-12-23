//! Worker-side input for a remote viewer. Decoder and pager threads read
//! ranges through the existing file connection. Its reader thread hands the
//! reply directly to the waiting worker, without making progress depend on a
//! window tick (or a second connection to the daemon).

use std::{
	io,
	sync::{
		Arc,
		atomic::{AtomicU64, Ordering},
	},
	time::Duration,
};

use bytes::Bytes;
use parking_lot::{Condvar, Mutex};
use prost::Message as _;

use super::{
	client::Inbound,
	hub::Hub,
	wire::{CHUNK, Reply, Request},
};
use crate::{
	daemon::{client::Client, wire::FILE_VIEW_LEVEL},
	pb::files::{Waveform, file_view::Op},
};

/// Window tickets count up from 1. Worker tickets start in the high half.
const WORKER: u64 = 1 << 63;
/// The normal file client may already have two 4 MiB windows in flight.
/// Leave space in the 16 MiB connection budget for other replies as well.
const MAX_READS: usize = 4;
const TIMEOUT: Duration = Duration::from_secs(60);

struct Piece {
	offset: u64,
	bytes:  Bytes,
	size:   u64,
	last:   bool,
}

#[derive(Default)]
struct Queue {
	down:    bool,
	next:    u64,
	waiting: Vec<(u64, flume::Sender<io::Result<Piece>>)>,
}

/// A connection's outstanding worker reads, separate from window tickets.
#[derive(Default)]
pub(super) struct Port {
	generation: AtomicU64,
	queue:      Mutex<Queue>,
	room:       Condvar,
}

impl Port {
	pub(super) fn down(&self) {
		let mut queue = self.queue.lock();
		queue.down = true;
		self.generation.fetch_add(1, Ordering::Release);
		queue.waiting.clear();
		self.room.notify_all();
	}

	/// Consume only replies addressed to worker tickets. Link changes must
	/// also reach the window so it can resume its watches and text replicas.
	pub(super) fn accepts(&self, inbound: &Inbound) -> bool {
		match inbound {
			Inbound::Down | Inbound::Lost => self.down(),
			Inbound::Up => self.queue.lock().down = false,
			Inbound::Reply(Reply::Bytes { id, offset, bytes, size, last }) if *id >= WORKER => {
				self.answer(
					*id,
					Ok(Piece { offset: *offset, bytes: bytes.clone(), size: *size, last: *last }),
				);
				return true;
			},
			Inbound::Reply(Reply::Failed { id, error }) if *id >= WORKER => {
				self.answer(*id, Err(io::Error::other(error.clone())));
				return true;
			},
			Inbound::Reply(_) => {},
		}
		false
	}

	fn take(&self, id: u64) -> Option<flume::Sender<io::Result<Piece>>> {
		let mut queue = self.queue.lock();
		let at = queue.waiting.iter().position(|(ticket, _)| *ticket == id)?;
		let (_, reply) = queue.waiting.swap_remove(at);
		self.room.notify_one();
		Some(reply)
	}

	fn answer(&self, id: u64, result: io::Result<Piece>) {
		if let Some(reply) = self.take(id) {
			let _ = reply.try_send(result);
		}
	}
}

pub(super) enum Target {
	Daemon(Client),
	Hub(Arc<Hub>, u64),
}

/// Immutable identity of one opened file. A watch notification or link
/// replacement gives its views a fresh source rather than mixing pages.
pub(crate) struct Reader {
	port:       Arc<Port>,
	target:     Target,
	generation: u64,
	path:       String,
	size:       u64,
	head:       Arc<[u8]>,
	/// Generation used by the transport writer to discard frames that
	/// would otherwise be replayed on a new connection.
	link:       u64,
}

impl Reader {
	pub(super) fn new(
		port: &Arc<Port>,
		target: Target,
		path: String,
		size: u64,
		head: Arc<[u8]>,
	) -> Option<Arc<Self>> {
		let link = match &target {
			Target::Daemon(client) => client.view_generation(),
			Target::Hub(..) => 0,
		};
		let queue = port.queue.lock();
		if queue.down {
			return None;
		}
		Some(Arc::new(Self {
			port: Arc::clone(port),
			target,
			generation: port.generation.load(Ordering::Acquire),
			path,
			size,
			head,
			link,
		}))
	}

	pub(crate) fn stale(&self) -> bool {
		self.port.generation.load(Ordering::Acquire) != self.generation
	}

	pub(crate) fn supports_queries(&self) -> bool {
		match &self.target {
			Target::Daemon(client) => client.level() >= FILE_VIEW_LEVEL,
			Target::Hub(..) => true,
		}
	}

	pub(crate) const fn len(&self) -> u64 {
		self.size
	}

	fn send(&self, request: Request) {
		match &self.target {
			Target::Daemon(client) => client.file_for_view(request, self.link),
			Target::Hub(hub, conn) => hub.request(*conn, request),
		}
	}

	/// Waits on a worker, never holding a lock across a call into the link.
	fn request(
		&self,
		ticket: Option<u64>,
		canceled: &dyn Fn() -> bool,
		make: impl FnOnce(u64) -> Request,
	) -> io::Result<(u64, Piece)> {
		let (tx, rx) = flume::bounded(1);
		let id = {
			let mut queue = self.port.queue.lock();
			while queue.waiting.len() >= MAX_READS && !self.stale() {
				if self.port.room.wait_for(&mut queue, TIMEOUT).timed_out() {
					return Err(io::ErrorKind::TimedOut.into());
				}
			}
			if self.stale() {
				return Err(io::ErrorKind::NotConnected.into());
			}
			if canceled() {
				return Err(io::ErrorKind::Interrupted.into());
			}
			let id = ticket.unwrap_or_else(|| {
				queue.next += 1;
				WORKER | queue.next
			});
			queue.waiting.push((id, tx));
			id
		};
		self.send(make(id));
		match rx.recv_timeout(TIMEOUT) {
			Ok(reply) => reply.map(|piece| (id, piece)),
			Err(flume::RecvTimeoutError::Disconnected) => Err(io::ErrorKind::NotConnected.into()),
			Err(flume::RecvTimeoutError::Timeout) => {
				self.port.take(id);
				Err(io::ErrorKind::TimedOut.into())
			},
		}
	}

	pub(crate) fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
		let n = buf
			.len()
			.min(usize::try_from(self.size.saturating_sub(offset)).unwrap_or(usize::MAX));
		let mut done = 0;
		if offset < self.head.len() as u64 {
			let prefix = &self.head[offset as usize..];
			done = n.min(prefix.len());
			buf[..done].copy_from_slice(&prefix[..done]);
		}
		while done < n {
			let at = offset + done as u64;
			let want = (n - done).min(CHUNK);
			let (_, piece) = self.request(None, &|| false, |id| Request::Bytes {
				id,
				path: self.path.clone(),
				offset: at,
				len: want as u64,
			})?;
			if !piece.last
				|| piece.offset != at
				|| piece.bytes.len() != want
				|| piece.size < at + want as u64
			{
				return Err(io::ErrorKind::UnexpectedEof.into());
			}
			buf[done..done + want].copy_from_slice(&piece.bytes);
			done += want;
		}
		Ok(done)
	}

	/// Pull one chunk per round trip, even when an explicitly opened member
	/// of an archive is larger than the whole connection budget.
	pub(crate) fn query(&self, op: Op) -> io::Result<Bytes> {
		self.query_cancelable(op, &|| false)
	}

	pub(crate) fn query_cancelable(&self, op: Op, canceled: &dyn Fn() -> bool) -> io::Result<Bytes> {
		if !self.supports_queries() {
			return Err(io::ErrorKind::Unsupported.into());
		}
		let limit = match &op {
			Op::Archive(request) if request.member.is_some() => super::views::MAX_RESULT,
			Op::Archive(_) => 16 << 20,
			Op::Waveform(_) | Op::Text(_) | Op::Hex(_) => CHUNK as u64,
			Op::Next(_) | Op::Cancel(_) => return Err(io::ErrorKind::InvalidInput.into()),
		};
		let (id, mut piece) =
			self.request(None, canceled, |id| Request::View { id, path: self.path.clone(), op })?;
		let size = piece.size;
		if size > limit {
			return Err(io::ErrorKind::InvalidData.into());
		}
		let mut output = Vec::new();
		loop {
			let offset = output.len() as u64;
			let end = offset + piece.bytes.len() as u64;
			if piece.size != size
				|| piece.offset != offset
				|| end > size
				|| piece.last != (end == size)
				|| piece.bytes.len() > CHUNK
				|| (!piece.last && piece.bytes.len() != CHUNK)
			{
				return Err(io::ErrorKind::InvalidData.into());
			}
			if canceled() {
				if !piece.last {
					self.send(Request::View { id, path: String::new(), op: Op::Cancel(true) });
				}
				return Err(io::ErrorKind::Interrupted.into());
			}
			if piece.last && offset == 0 {
				return Ok(piece.bytes);
			}
			if offset == 0 {
				output
					.try_reserve_exact(size as usize)
					.map_err(io::Error::other)?;
			}
			output.extend_from_slice(&piece.bytes);
			if piece.last {
				return Ok(output.into());
			}
			let next = self.request(Some(id), canceled, |id| Request::View {
				id,
				path: String::new(),
				op: Op::Next(end),
			});
			match next {
				Ok((_, reply)) => piece = reply,
				Err(err) => {
					self.send(Request::View { id, path: String::new(), op: Op::Cancel(true) });
					return Err(err);
				},
			}
		}
	}
}

impl stencil_av::StreamSource for Reader {
	fn len(&self) -> u64 {
		self.size
	}

	fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
		self.read_at(offset, buf)
	}

	fn playback_url(&self) -> io::Result<stencil_av::PlaybackUrl> {
		let Target::Daemon(client) = &self.target else {
			return Err(io::ErrorKind::Unsupported.into());
		};
		if self.stale() {
			return Err(io::ErrorKind::NotConnected.into());
		}
		let grant = client.media_url(&self.path)?;
		Ok(stencil_av::PlaybackUrl::new(grant.as_str().to_owned(), grant))
	}

	fn waveform(&self, bins: usize) -> io::Result<Vec<f32>> {
		let count = u32::try_from(bins).map_err(|_| io::ErrorKind::InvalidInput)?;
		let waveform = Waveform::decode(self.query(Op::Waveform(count))?)?;
		if waveform.peaks.len() != bins || waveform.peaks.iter().any(|v| !v.is_finite()) {
			return Err(io::ErrorKind::InvalidData.into());
		}
		Ok(waveform.peaks)
	}
}
