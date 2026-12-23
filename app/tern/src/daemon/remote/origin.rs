//! A remote host's files and `localhost` for this machine's web views: a
//! browser block or inline page of a pane on the host shows `file://` and
//! `http://localhost:N` addresses as written, and its web view loads them
//! from the host ([`PageRoute`], a [`WebRoute`]).
//!
//! The link runs an HTTP server on this machine's loopback for each
//! (`127.0.0.1`, [`Origin`]); the web view loads that instead, on every
//! platform (iOS and Android, whose web views take no proxy, too):
//! - **Files**: `file:///dir/page.html` loads as `http://127.0.0.1:P/<grant>/page.html`,
//!   the grant a random token standing for the page's folder on the host. The
//!   server reads what the page asks for there through the host's file hub, as
//!   file blocks read files ([`FileAsk`]: the window fetches it), with a media
//!   type by extension; pages beside it, their styles, scripts, ES modules and
//!   images resolve by relative address under the same grant. Nothing outside
//!   the folder (and its subfolders) is served: `..` cannot climb out of it,
//!   and a grant no address of the app's named is refused.
//! - **Native media**: a [`MediaUrl`] grants only one file, never a folder.
//!   Each HTTP response asks for the next window only after writing the last.
//! - **`localhost`**: `http://localhost:N/x` (or `127.0.0.1`, `[::1]`) loads as
//!   `http://127.0.0.1:Q/x`, a listener of its own for each host port, whose
//!   connections go over the link to the host's `localhost:N`
//!   ([`super::tunnel`], as the host's access policy forwards and Settings ›
//!   Hosts sends `localhost` there: `Settings::remote_localhost`), byte for
//!   byte, so WebSocket traffic and streamed responses work. Only connections
//!   from a page the app loaded get through: the address the web view loads
//!   first passes the link's secret ([`GATE`]) to the files server, answered
//!   with a cookie holding it and a redirect to the page on its port; a
//!   connection there whose first request carries no cookie is refused, so
//!   another program or user on this machine cannot reach the host's
//!   `localhost` through it. The gate is never the port's own address: a web
//!   view sends a page's next load on a connection the port let through before,
//!   which goes to the host as it is.
//!
//! As the app comes back to the front, every one of these servers listens on
//! its port again ([`Origin::relisten`]): iOS reclaims a suspended app's
//! listening sockets, after which nothing reaches their ports.
//!
//! The web view reports the loopback addresses; the route maps them back
//! ([`WebRoute::shown`]), so the address bar, history and the session keep
//! the host's addresses. A page's own absolute links to `localhost` (written
//! in its HTML or scripts) still go to this machine's, and `https://localhost`
//! loads here as before: its certificate names the host, not a loopback port.

use std::{
	fmt::Write as _,
	io,
	net::{Ipv4Addr, SocketAddr},
	ops::Range,
	sync::{Arc, OnceLock, Weak},
	time::Duration,
};

use parking_lot::Mutex;
use stencil_webview::{WebAddresses, WebRoute};
use tokio::{
	io::{AsyncReadExt as _, AsyncWrite, AsyncWriteExt},
	net::{TcpListener, TcpSocket, TcpStream},
	runtime::Handle,
	sync::watch,
};

use super::{pages::Tunnels, tunnel};
use crate::files::wire;

mod media;
pub use media::MediaUrl;

/// One file-hub chunk outstanding per response. A paused player can fill
/// its socket and this window, but cannot pull the rest of a movie.
const WINDOW: u64 = wire::CHUNK as u64;

/// The path on the files server a forwarded port's first address starts
/// with, then the link's secret and the port here: the page's own address
/// on that port follows.
pub(super) const GATE: &str = "/.tern-gate/";
/// How long a connection may take to send its request's head.
const HEAD_WAIT: Duration = Duration::from_secs(30);

/// A file a page asked the loopback server for: the window reads `range` of
/// the host's `path` through its file hub and hands the pieces back
/// ([`Self::piece`], [`Self::fail`]).
pub struct FileAsk {
	/// The file on the host.
	pub path:          String,
	/// One window of the requested bytes; `0..0` asks for just the size.
	pub range:         Range<u64>,
	/// Also checked when this window reaches the front of the host queue.
	pub(crate) demand: FileDemand,
}

/// Whether a queued read still has an HTTP consumer and a live grant.
#[derive(Clone)]
pub(crate) struct FileDemand {
	live:  Option<watch::Receiver<()>>,
	reply: flume::Sender<Piece>,
}

impl FileDemand {
	pub(crate) fn wanted(&self) -> bool {
		!self.reply.is_disconnected()
			&& self
				.live
				.as_ref()
				.is_none_or(|live| live.has_changed().is_ok())
	}
}

impl FileAsk {
	pub(crate) fn wanted(&self) -> bool {
		self.demand.wanted()
	}

	/// Hands over the next piece of the file: `bytes`, the file's whole
	/// `size`, and whether it is the `last`. Whether the page still reads
	/// it: once it hung up (a video seeking elsewhere, say), the rest of the
	/// file need not cross the link.
	#[must_use]
	pub fn piece(&self, bytes: bytes::Bytes, size: u64, last: bool) -> bool {
		self
			.demand
			.reply
			.try_send(Piece::Bytes { bytes, size, last })
			.is_ok()
	}

	/// The file could not be read.
	pub fn fail(&self, error: wire::Error) {
		let _ = self.demand.reply.try_send(Piece::Failed(error));
	}
}

/// What the window answers a [`FileAsk`] with.
#[derive(Debug)]
enum Piece {
	/// The next bytes, the file's size, whether they are the last.
	Bytes { bytes: bytes::Bytes, size: u64, last: bool },
	/// Why not.
	Failed(wire::Error),
}

/// What a link shares with its pages' routes: the two routes (with and
/// without `localhost`) and the loopback server once a page loads through
/// one.
#[derive(Default)]
pub(super) struct Origins {
	/// The routes, made the first time asked for: with forwarding, without.
	routes:            OnceLock<[WebAddresses; 2]>,
	/// The server, started for the first address mapped.
	pub(super) origin: Mutex<Option<Arc<Origin>>>,
	/// What wakes the window when a page asks for a file.
	pub(super) wake:   OnceLock<stencil_thread::Wake>,
	/// Only the current connection's single-file grants; `None` while down.
	media:             Mutex<Option<Vec<media::MediaGrant>>>,
}

impl Origins {
	/// The route of the link `tunnels` belongs to (`forward`: `localhost`
	/// too). `wake` wakes the window when a page asks for a file.
	pub(super) fn route(
		tunnels: &Arc<Tunnels>,
		forward: bool,
		wake: impl FnOnce() -> stencil_thread::Wake,
	) -> WebAddresses {
		let origins = tunnels.origins();
		let _ = origins.wake.get_or_init(wake);
		let [with, without] = origins.routes.get_or_init(|| {
			let route = |forward| {
				WebAddresses(Arc::new(PageRoute { tunnels: Arc::downgrade(tunnels), forward }))
			};
			[route(true), route(false)]
		});
		if forward {
			with.clone()
		} else {
			without.clone()
		}
	}

	/// The server, if started.
	pub(super) fn started(&self) -> Option<Arc<Origin>> {
		self.origin.lock().clone()
	}

	/// The app came back to the front: the loopback servers listen again
	/// ([`Origin::relisten`]).
	pub(super) fn relisten(&self) {
		if let Some(origin) = self.started() {
			origin.relisten();
		}
	}

	/// The files pages asked for since the last call.
	pub(super) fn asks(&self) -> Vec<FileAsk> {
		self
			.started()
			.map_or_else(Vec::new, |origin| origin.taken.try_iter().filter(FileAsk::wanted).collect())
	}
}

/// A link's [`WebRoute`]: its host's files, and its `localhost` when
/// `forward`.
struct PageRoute {
	/// The link's tunnels.
	tunnels: Weak<Tunnels>,
	/// Whether its `localhost` is the host's: the window's settings say so
	/// ([`RemoteLocalhost::Host`]) and the host's access policy forwards
	/// connections.
	///
	/// [`RemoteLocalhost::Host`]: crate::settings::RemoteLocalhost::Host
	forward: bool,
}

impl WebRoute for PageRoute {
	fn load(&self, shown: &str) -> Option<String> {
		let tunnels = self.tunnels.upgrade()?;
		let origin = tunnels
			.origin()
			.inspect_err(|error| tracing::warn!(error = %error, "cannot start the page origin"))
			.ok()?;
		origin.load(shown, self.forward)
	}

	fn shown(&self, loaded: &str) -> Option<String> {
		self.tunnels.upgrade()?.origins().started()?.shown(loaded)
	}
}

/// A folder of the host a page may read, under its token.
struct Grant {
	/// The token (hex).
	token: String,
	/// The folder, ending in `/`.
	root:  String,
}

/// A port of the host's `localhost` forwarded to a loopback port here.
struct Forwarded {
	/// The name the page wrote (`localhost`, `127.0.0.1`, `::1`).
	name:  String,
	/// The host's port.
	port:  u16,
	/// The loopback port here.
	local: u16,
}

/// The loopback server of a link's pages (see the module docs).
pub(super) struct Origin {
	/// The link's runtime.
	runtime:  Handle,
	/// The link's tunnels, for forwarded ports.
	tunnels:  Weak<Tunnels>,
	/// The files server's port.
	port:     u16,
	/// The secret a forwarded port's pages pass ([`GATE`]), hex.
	secret:   String,
	/// The folders pages may read.
	grants:   Mutex<Vec<Grant>>,
	/// The ports forwarded.
	forwards: Mutex<Vec<Forwarded>>,
	/// Files asked for, for the window.
	asks:     flume::Sender<FileAsk>,
	/// The window's end.
	taken:    flume::Receiver<FileAsk>,
	/// Wakes the window.
	wake:     stencil_thread::Wake,
	/// Counts the asks to listen again, each server watching it
	/// ([`Self::relisten`]).
	relisten: watch::Sender<u64>,
}

impl Origin {
	/// Starts the files server on `runtime`, for the link of `tunnels`.
	///
	/// # Errors
	/// No loopback port or randomness is to be had.
	pub(super) fn start(
		runtime: Handle,
		tunnels: Weak<Tunnels>,
		wake: stencil_thread::Wake,
	) -> io::Result<Arc<Self>> {
		let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
		listener.set_nonblocking(true)?;
		let (asks, taken) = flume::unbounded();
		let origin = Arc::new(Self {
			port: listener.local_addr()?.port(),
			secret: token()?,
			runtime,
			tunnels,
			grants: Mutex::default(),
			forwards: Mutex::default(),
			asks,
			taken,
			wake,
			relisten: watch::Sender::new(0),
		});
		let serving = Arc::clone(&origin);
		origin.runtime.spawn(tracing::Instrument::instrument(
			accept(listener, origin.port, origin.relisten.subscribe(), move |client| {
				serve_file(client, Arc::clone(&serving))
			}),
			tracing::debug_span!("page_files"),
		));
		tracing::debug!(port = origin.port, "page origin listening");
		Ok(origin)
	}

	/// Has each of its loopback servers close its listener and listen on the
	/// same port again, so the web views' addresses stay good: iOS reclaims
	/// a suspended app's listening sockets (Apple's TN2277), and a reclaimed
	/// one takes no more connections, nor says so.
	pub(super) fn relisten(&self) {
		self
			.relisten
			.send_modify(|asks| *asks = asks.wrapping_add(1));
	}

	/// Whether `host:port` is one of its loopback servers.
	pub(super) fn serves(&self, host: &str, port: u16) -> bool {
		matches!(host, "127.0.0.1" | "localhost")
			&& (port == self.port || self.forwards.lock().iter().any(|f| f.local == port))
	}

	/// What a web view loads for `url` (see the module docs): a `file:`
	/// address's loopback one, and with `forward` a `localhost` one's;
	/// `None` for anything else.
	fn load(self: &Arc<Self>, url: &str, forward: bool) -> Option<String> {
		if let Some((root, tail)) = file_target(url) {
			let token = self.grant(root).ok()?;
			return Some(format!("http://127.0.0.1:{}/{token}/{tail}", self.port));
		}
		let (name, port, rest) = loopback_target(url).filter(|_| forward)?;
		if self.serves(&name, port) {
			// Already one of its own.
			return None;
		}
		let local = self
			.forward(name, port)
			.inspect_err(|error| tracing::warn!(error = %error, "cannot forward a port"))
			.ok()?;
		Some(format!("http://127.0.0.1:{}{GATE}{}/{local}{rest}", self.port, self.secret))
	}

	/// The address the app shows for `url`, one of its loopback ones a web
	/// view reported (see [`Self::load`]); `None` for any other.
	fn shown(&self, url: &str) -> Option<String> {
		let rest = strip_ascii_prefix(url, "http://127.0.0.1:")?;
		let at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
		let port: u16 = rest[..at].parse().ok()?;
		let rest = &rest[at..];
		let (port, rest) = if port != self.port {
			(port, rest)
		} else if let Some(opened) = gated(rest, &self.secret) {
			opened
		} else {
			let rest = rest.strip_prefix('/')?;
			let (token, tail) = rest.split_once('/').unwrap_or((rest, ""));
			let grants = self.grants.lock();
			let grant = grants.iter().find(|g| g.token == token)?;
			let lead = if grant.root.starts_with('/') {
				"file://"
			} else {
				"file:///"
			};
			return Some(format!("{lead}{}{tail}", encode_path(&grant.root)));
		};
		let forwards = self.forwards.lock();
		let f = forwards.iter().find(|f| f.local == port)?;
		let name = if f.name.contains(':') {
			format!("[{}]", f.name)
		} else {
			f.name.clone()
		};
		let port = if f.port == 80 {
			String::new()
		} else {
			format!(":{}", f.port)
		};
		let rest = if rest.starts_with('/') {
			rest.to_owned()
		} else {
			format!("/{rest}")
		};
		Some(format!("http://{name}{port}{rest}"))
	}

	/// The token of folder `root` (ending in `/`), made the first time.
	///
	/// # Errors
	/// No randomness is to be had.
	fn grant(&self, root: String) -> io::Result<String> {
		let mut grants = self.grants.lock();
		if let Some(grant) = grants.iter().find(|g| g.root == root) {
			return Ok(grant.token.clone());
		}
		let token = token()?;
		grants.push(Grant { token: token.clone(), root });
		Ok(token)
	}

	/// The folder (ending in `/`) of grant `token`.
	fn root(&self, token: &str) -> Option<String> {
		let grants = self.grants.lock();
		grants
			.iter()
			.find(|g| token_matches(token, &g.token))
			.map(|g| g.root.clone())
	}

	/// The loopback port forwarding the host's `name:port`, started the
	/// first time.
	///
	/// # Errors
	/// No loopback port is to be had.
	fn forward(self: &Arc<Self>, name: String, port: u16) -> io::Result<u16> {
		let mut forwards = self.forwards.lock();
		if let Some(f) = forwards
			.iter()
			.find(|f| f.port == port && f.name.eq_ignore_ascii_case(&name))
		{
			return Ok(f.local);
		}
		let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
		listener.set_nonblocking(true)?;
		let local = listener.local_addr()?.port();
		let origin = Arc::clone(self);
		let target = name.clone();
		self.runtime.spawn(tracing::Instrument::instrument(
			accept(listener, local, self.relisten.subscribe(), move |client| {
				serve_forward(client, Arc::clone(&origin), target.clone(), port)
			}),
			tracing::debug_span!("page_forward", port),
		));
		tracing::debug!(port, local, "forwarding a port of the host's localhost");
		forwards.push(Forwarded { name, port, local });
		Ok(local)
	}

	/// The cookie a forwarded port's pages carry the secret in: the link's
	/// own (cookies are per address, not per port).
	fn cookie(&self) -> String {
		format!("tern-{}", self.port)
	}

	/// The files server's answer to request head `head` when it asks for
	/// the gate address of one of its forwarded ports ([`GATE`]): the cookie
	/// that port lets through, and on to the page there (never to another
	/// site). `None` for any other request.
	fn opened(&self, head: &[u8]) -> Option<String> {
		let head = std::str::from_utf8(head).ok()?;
		let target = head.split("\r\n").next()?.split(' ').nth(1)?;
		let (local, rest) = gated(target, &self.secret)?;
		if !self.forwards.lock().iter().any(|f| f.local == local) {
			return None;
		}
		Some(format!(
			"HTTP/1.1 303 See Other\r\nLocation: http://127.0.0.1:{local}/{}\r\nSet-Cookie: {}={}; \
			 Path=/; HttpOnly; SameSite=Strict\r\nCache-Control: no-store\r\nContent-Length: \
			 0\r\nConnection: close\r\n\r\n",
			rest.trim_start_matches('/'),
			self.cookie(),
			self.secret,
		))
	}
}

/// The port here and the page's address on it (its path, query and
/// fragment, as written) of gate address `target` with secret `secret`
/// (`/.tern-gate/<secret>/<port>/x`, see [`GATE`]); `None` for any other
/// address, or another secret.
fn gated<'a>(target: &'a str, secret: &str) -> Option<(u16, &'a str)> {
	let rest = target.strip_prefix(GATE)?;
	if !token_matches(rest.get(..secret.len())?, secret) {
		return None;
	}
	let rest = rest[secret.len()..].strip_prefix('/')?;
	let at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
	Some((rest[..at].parse().ok()?, &rest[at..]))
}

/// A random token: 16 bytes, hex.
///
/// # Errors
/// No randomness is to be had.
fn token() -> io::Result<String> {
	let mut bytes = [0u8; 16];
	getrandom::fill(&mut bytes).map_err(io::Error::other)?;
	Ok(stencil_encoding::hex::encode(&bytes))
}

/// Whether `given` is `token`, in time independent of where they differ.
fn token_matches(given: &str, token: &str) -> bool {
	given.len() == token.len()
		&& given
			.bytes()
			.zip(token.bytes())
			.fold(0u8, |diff, (a, b)| diff | (a ^ b))
			== 0
}

/// `text` after `prefix`, matched without regard to ASCII case.
fn strip_ascii_prefix<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
	text
		.get(..prefix.len())
		.filter(|head| head.eq_ignore_ascii_case(prefix))
		.map(|_| &text[prefix.len()..])
}

/// The folder (decoded, ending in `/`) of a `file:` address on the host, and
/// what follows it as written (the file's name, query and fragment);
/// `None` for any other address, and a file on another server
/// (`file://server/…`). A Windows drive's path (`file:///C:/x`) is `C:/x`.
fn file_target(url: &str) -> Option<(String, &str)> {
	let rest = strip_ascii_prefix(url, "file://")?;
	let at = rest.find('/')?;
	let (authority, rest) = rest.split_at(at);
	if !(authority.is_empty() || authority.eq_ignore_ascii_case("localhost")) {
		return None;
	}
	let end = rest.find(['?', '#']).unwrap_or(rest.len());
	let slash = rest[..end].rfind('/')?;
	let (folder, tail) = (&rest[..=slash], &rest[slash + 1..]);
	let folder = stencil_encoding::percent::decode_str(folder)?;
	let drive = folder.as_bytes();
	let folder = if drive.len() >= 3 && drive[1].is_ascii_alphabetic() && drive[2] == b':' {
		folder[1..].to_owned()
	} else {
		folder.into_owned()
	};
	Some((folder, tail))
}

/// The name and port of an `http:` address on the loopback (`localhost`,
/// `127.0.0.1`, `[::1]`; port 80 when it names none), and its path, query
/// and fragment (`/` when empty); `None` for any other.
fn loopback_target(url: &str) -> Option<(String, u16, String)> {
	let rest = strip_ascii_prefix(url, "http://")?;
	let at = rest.find(['/', '?', '#']).unwrap_or(rest.len());
	let (authority, path) = rest.split_at(at);
	let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
	let (name, port) = if let Some(v6) = authority.strip_prefix('[') {
		let (name, after) = v6.split_once(']')?;
		(name, after.strip_prefix(':'))
	} else {
		match authority.split_once(':') {
			Some((name, port)) => (name, Some(port)),
			None => (authority, None),
		}
	};
	let name = name.to_ascii_lowercase();
	if !matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1") {
		return None;
	}
	let port = match port {
		Some(port) => port.parse().ok().filter(|&p| p != 0)?,
		None => 80,
	};
	let path = if path.starts_with('/') {
		path.to_owned()
	} else {
		format!("/{path}")
	};
	Some((name, port, path))
}

/// `path` with what an address's path cannot hold as it is
/// percent-encoded.
fn encode_path(path: &str) -> String {
	let mut out = String::with_capacity(path.len());
	for byte in path.bytes() {
		let plain = byte.is_ascii_alphanumeric() || b"/-._~!$&'()*+,;=:@".contains(&byte);
		if plain {
			out.push(char::from(byte));
		} else {
			let _ = write!(out, "%{byte:02X}");
		}
	}
	out
}

/// Why the files server answers no file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
	/// Not a request it serves (400).
	Bad,
	/// Outside what the page may read (403).
	Forbidden,
	/// No such file (404).
	NotFound,
	/// A method other than `GET` and `HEAD` (405).
	Method,
	/// A range past the file's end (416).
	Range(u64),
	/// The window could not read it (500).
	Failed,
}

impl Status {
	/// The response saying so; the connection closes behind it.
	fn response(self) -> String {
		let (line, extra) = match self {
			Self::Bad => ("400 Bad Request", String::new()),
			Self::Forbidden => ("403 Forbidden", String::new()),
			Self::NotFound => ("404 Not Found", String::new()),
			Self::Method => ("405 Method Not Allowed", String::from("Allow: GET, HEAD\r\n")),
			Self::Range(size) => {
				("416 Range Not Satisfiable", format!("Content-Range: bytes */{size}\r\n"))
			},
			Self::Failed => ("500 Internal Server Error", String::new()),
		};
		format!("HTTP/1.1 {line}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n")
	}

	/// The status of a file the hub could not read.
	const fn of(error: &wire::Error) -> Self {
		match error {
			wire::Error::NotFound | wire::Error::Directory | wire::Error::NotFile => Self::NotFound,
			wire::Error::Denied => Self::Forbidden,
			_ => Self::Failed,
		}
	}
}

/// A single HTTP byte range, end exclusive. Suffixes need a size probe.
#[derive(Debug, PartialEq, Eq)]
enum ByteRange {
	From(Range<u64>),
	Suffix(u64),
}

fn window(start: u64, end: u64) -> Range<u64> {
	start..end.min(start.saturating_add(WINDOW))
}

/// A request to the files server.
#[derive(Debug, PartialEq, Eq)]
struct Asked {
	/// `HEAD`: no body.
	head:  bool,
	/// The file on the host.
	path:  String,
	/// The `Range` asked for, if any.
	range: Option<ByteRange>,
	/// A decoder's temporary URL must not leave behind a cached response.
	media: bool,
}

impl Asked {
	/// The first window to ask the hub for, before the size is known.
	fn hub_range(&self) -> Range<u64> {
		match &self.range {
			_ if self.head => 0..0,
			Some(ByteRange::Suffix(_)) => 0..0,
			Some(ByteRange::From(range)) => window(range.start, range.end),
			None => 0..WINDOW,
		}
	}

	/// The complete interval advertised to the player, not the hub window.
	fn body(&self, size: u64) -> Range<u64> {
		match &self.range {
			_ if self.head => 0..0,
			Some(ByteRange::Suffix(len)) => size.saturating_sub(*len)..size,
			Some(ByteRange::From(range)) => range.start..range.end.min(size),
			None => 0..size,
		}
	}

	/// The response head for a file of `size` bytes named `self.path`.
	///
	/// # Errors
	/// The range starts past its end.
	fn head(&self, size: u64) -> Result<String, Status> {
		let kind = content_type(&self.path);
		let cache = if self.media { "no-store" } else { "no-cache" };
		let (status, len, range) = if self.range.is_some() && !self.head {
			let body = self.body(size);
			if body.is_empty() {
				return Err(Status::Range(size));
			}
			let range = format!("Content-Range: bytes {}-{}/{size}\r\n", body.start, body.end - 1);
			("206 Partial Content", body.end - body.start, range)
		} else {
			("200 OK", size, String::new())
		};
		Ok(format!(
			"HTTP/1.1 {status}\r\nContent-Type: {kind}\r\nContent-Length: \
			 {len}\r\n{range}Accept-Ranges: bytes\r\nCache-Control: \
			 {cache}\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n\r\n"
		))
	}
}

/// Parses a request, resolving its target under its file or folder grant.
fn parse(head: &[u8], file: impl FnOnce(&str) -> Result<String, Status>) -> Result<Asked, Status> {
	let head = std::str::from_utf8(head).map_err(|_| Status::Bad)?;
	let mut lines = head.split("\r\n").take_while(|line| !line.is_empty());
	let mut first = lines.next().ok_or(Status::Bad)?.split(' ');
	let (Some(method), Some(target), Some(_), None) =
		(first.next(), first.next(), first.next(), first.next())
	else {
		return Err(Status::Bad);
	};
	let head = match method {
		"GET" => false,
		"HEAD" => true,
		_ => return Err(Status::Method),
	};
	let path = file(target)?;
	let range = lines
		.filter_map(|line| line.split_once(':'))
		.find(|(name, _)| name.trim().eq_ignore_ascii_case("range"))
		.and_then(|(_, value)| byte_range(value.trim()));
	Ok(Asked { head, path, range, media: target.starts_with(media::MEDIA) })
}

/// The file on the host request target `target` (`/<token>/<path>`, any
/// query dropped) names, under the folder `root` gives its token: a folder
/// itself names its `index.html`. A segment climbing out (`..`) or holding
/// a separator once decoded is refused, and so is a token without a folder.
fn resolve(target: &str, root: impl FnOnce(&str) -> Option<String>) -> Result<String, Status> {
	let path = target.split(['?', '#']).next().unwrap_or_default();
	let path = path.strip_prefix('/').ok_or(Status::Bad)?;
	let (token, rest) = path.split_once('/').unwrap_or((path, ""));
	let mut out = root(token).ok_or(Status::Forbidden)?;
	let mut last = "";
	for segment in rest.split('/') {
		last = segment;
		let name = stencil_encoding::percent::decode_str(segment).ok_or(Status::Bad)?;
		match name.as_ref() {
			"" | "." => continue,
			".." => return Err(Status::Forbidden),
			name if name.contains(['/', '\\', '\0']) => return Err(Status::Forbidden),
			_ => {},
		}
		if !out.ends_with('/') {
			out.push('/');
		}
		out.push_str(&name);
	}
	if matches!(last, "" | ".") {
		if !out.ends_with('/') {
			out.push('/');
		}
		out.push_str("index.html");
	}
	Ok(out)
}

/// The single range a `Range` header's `value` asks for (`bytes=a-b`,
/// `bytes=a-`, `bytes=-n`); anything else is answered whole.
fn byte_range(value: &str) -> Option<ByteRange> {
	let spec = strip_ascii_prefix(value, "bytes=")?.trim();
	if spec.contains(',') {
		return None;
	}
	let (first, last) = spec.split_once('-')?;
	if first.trim().is_empty() {
		return Some(ByteRange::Suffix(last.trim().parse().ok()?));
	}
	let first = first.trim().parse().ok()?;
	let end = match last.trim() {
		"" => u64::MAX,
		last => last
			.parse()
			.ok()
			.filter(|&l: &u64| l >= first)?
			.saturating_add(1),
	};
	Some(ByteRange::From(first..end))
}

/// The HTTP type of a file requested from the remote origin.
fn content_type(path: &str) -> &'static str {
	stencil_filetype::http_content_type(path.as_ref())
}

/// Whether request head `head` to a forwarded port carries the secret
/// `secret` in cookie `cookie`: only then does its connection go on to the
/// host.
fn carries(head: &[u8], cookie: &str, secret: &str) -> bool {
	let Ok(head) = std::str::from_utf8(head) else {
		return false;
	};
	head
		.split("\r\n")
		.skip(1)
		.take_while(|line| !line.is_empty())
		.filter_map(|line| line.split_once(':'))
		.filter(|(name, _)| name.trim().eq_ignore_ascii_case("cookie"))
		.flat_map(|(_, value)| value.split(';'))
		.filter_map(|pair| pair.trim().split_once('='))
		.any(|(name, value)| name == cookie && token_matches(value, secret))
}

/// Request head `head` without cookie `cookie`, the gate's own: the page's
/// server never sees the secret. A `Cookie` header left empty goes.
fn uncookied(head: &[u8], cookie: &str) -> Vec<u8> {
	let Ok(text) = std::str::from_utf8(head) else {
		return head.to_vec();
	};
	let mut out = String::with_capacity(text.len());
	let mut lines = text.split("\r\n");
	if let Some(first) = lines.next() {
		out.push_str(first);
		out.push_str("\r\n");
	}
	for line in lines.by_ref() {
		if line.is_empty() {
			break;
		}
		match line.split_once(':') {
			Some((name, value)) if name.trim().eq_ignore_ascii_case("cookie") => {
				let kept: Vec<&str> = value
					.split(';')
					.map(str::trim)
					.filter(|pair| !pair.is_empty())
					.filter(|pair| pair.split_once('=').is_none_or(|(n, _)| n != cookie))
					.collect();
				if !kept.is_empty() {
					out.push_str(name);
					out.push_str(": ");
					out.push_str(&kept.join("; "));
					out.push_str("\r\n");
				}
			},
			_ => {
				out.push_str(line);
				out.push_str("\r\n");
			},
		}
	}
	out.push_str("\r\n");
	out.into_bytes()
}

/// Takes `listener`'s connections (on loopback `port`), each served on a
/// task of its own. Each ask to listen again (`relisten`, see
/// [`Origin::relisten`]) closes the listener and listens on `port` anew; if
/// that fails, the next ask tries again. Ends with the origin.
async fn accept<F, S>(
	listener: std::net::TcpListener,
	port: u16,
	mut relisten: watch::Receiver<u64>,
	serve: S,
) where
	S: Fn(TcpStream) -> F,
	F: Future<Output = ()> + Send + 'static,
{
	let mut listener = TcpListener::from_std(listener)
		.inspect_err(|error| tracing::warn!(port, error = %error, "page origin cannot listen"))
		.ok();
	loop {
		let asked = match &listener {
			Some(live) => tokio::select! {
				accepted = live.accept() => {
					match accepted {
						Ok((client, _)) => {
							let _ = client.set_nodelay(true);
							tokio::spawn(serve(client));
						},
						Err(error) => {
							// Out of descriptors, most likely: wait for some to free up.
							tracing::debug!(kind = ?error.kind(), "page origin cannot accept");
							tokio::time::sleep(Duration::from_millis(100)).await;
						},
					}
					continue;
				},
				asked = relisten.changed() => asked,
			},
			None => relisten.changed().await,
		};
		if asked.is_err() {
			return;
		}
		// Closed first: the port is not shared.
		drop(listener.take());
		listener = listen(port)
			.inspect_err(|error| {
				tracing::warn!(port, error = %error, "page origin cannot listen again");
			})
			.ok();
		tracing::debug!(port, listening = listener.is_some(), "page origin listened again");
	}
}

/// A listener on loopback `port`, which its own connections closed on just
/// now do not keep it from.
///
/// # Errors
/// Another socket holds the port.
fn listen(port: u16) -> io::Result<TcpListener> {
	let socket = TcpSocket::new_v4()?;
	// Not on Windows, where it lets a socket take a port another holds.
	#[cfg(unix)]
	socket.set_reuseaddr(true)?;
	socket.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))?;
	socket.listen(1024)
}

/// Serves one request to the files server: asks the window for the file
/// and streams what it hands back.
async fn serve_file(mut client: TcpStream, origin: Arc<Origin>) {
	let Ok(Ok((head, _))) =
		tokio::time::timeout(HEAD_WAIT, super::pages::read_head(&mut client)).await
	else {
		return;
	};
	if let Some(answer) = origin.opened(&head) {
		let _ = client.write_all(answer.as_bytes()).await;
		return;
	}
	let mut live = None;
	let asked = match parse(&head, |target| {
		if !target.starts_with(media::MEDIA) {
			return resolve(target, |token| origin.root(token));
		}
		let (path, lease) = origin
			.tunnels
			.upgrade()
			.and_then(|tunnels| tunnels.origins().media_file(target))
			.ok_or(Status::Forbidden)?;
		live = Some(lease);
		Ok(path)
	}) {
		Ok(asked) => asked,
		Err(status) => {
			tracing::debug!(?status, "page file refused");
			let _ = client.write_all(status.response().as_bytes()).await;
			return;
		},
	};
	if let Some(mut lease) = live {
		// A seek abandons the old GET even if its hub reply hasn't arrived;
		// dropping the stream also interrupts a blocked socket write.
		let (mut read, mut write) = client.split();
		let mut byte = [0];
		let active = lease.clone();
		tokio::select! {
			biased;
			_ = lease.changed() => {},
			_ = read.read(&mut byte) => {},
			() = stream_file(&mut write, &origin, &asked, Some(&active)) => return,
		}
		// The dropped response has disconnected its channel. Release any
		// registered fetch even if both of the host's slots remain busy.
		origin.wake.wake();
	} else {
		stream_file(&mut client, &origin, &asked, None).await;
	}
}

/// Write a single HTTP response, never asking for the next window until
/// every piece of this one has reached the socket. Errors after the header
/// close the connection short rather than appending another response.
async fn stream_file(
	client: &mut (impl AsyncWrite + Unpin),
	origin: &Origin,
	asked: &Asked,
	live: Option<&watch::Receiver<()>>,
) {
	let mut range = asked.hub_range();
	let mut file_size = None;
	let mut end = 0;
	loop {
		// The hub normally emits exactly one piece; allow a split reply. A
		// stalled client must never make the window wait to deliver a piece.
		let (reply, pieces) = flume::bounded(2);
		let ask = FileAsk {
			path:   asked.path.clone(),
			range:  range.clone(),
			demand: FileDemand { live: live.cloned(), reply },
		};
		if origin.asks.try_send(ask).is_err() {
			return;
		}
		origin.wake.wake();
		let mut at = range.start;
		loop {
			let (bytes, size, last) = match pieces.recv_async().await {
				Ok(Piece::Bytes { bytes, size, last }) => (bytes, size, last),
				Ok(Piece::Failed(error)) if file_size.is_none() => {
					let _ = client
						.write_all(Status::of(&error).response().as_bytes())
						.await;
					return;
				},
				Ok(Piece::Failed(_)) | Err(_) => return,
			};
			if let Some(expected) = file_size {
				if size != expected {
					return;
				}
			} else {
				let head = match asked.head(size) {
					Ok(head) => head,
					Err(status) => {
						let _ = client.write_all(status.response().as_bytes()).await;
						return;
					},
				};
				if client.write_all(head.as_bytes()).await.is_err() || asked.head {
					return;
				}
				file_size = Some(size);
				let body = asked.body(size);
				end = body.end;
				if matches!(asked.range, Some(ByteRange::Suffix(_))) {
					at = body.start;
					break;
				}
			}
			let limit = range.end.min(end);
			if bytes.len() as u64 > limit - at || client.write_all(&bytes).await.is_err() {
				return;
			}
			at += bytes.len() as u64;
			if last {
				if at != limit {
					return;
				}
				break;
			}
		}
		if at == end {
			let _ = client.shutdown().await;
			return;
		}
		range = window(at, end);
	}
}

/// Serves one connection to forwarded port `port` of the host's `name`:
/// its first request carrying the secret ([`carries`]), it goes to the host
/// and carries both ways from then on.
async fn serve_forward(mut client: TcpStream, origin: Arc<Origin>, name: String, port: u16) {
	let Ok(Ok((head, rest))) =
		tokio::time::timeout(HEAD_WAIT, super::pages::read_head(&mut client)).await
	else {
		return;
	};
	if !carries(&head, &origin.cookie(), &origin.secret) {
		tracing::debug!(port, "forwarded connection without the secret refused");
		let _ = client
			.write_all(Status::Forbidden.response().as_bytes())
			.await;
		return;
	}
	let Some(tunnels) = origin.tunnels.upgrade() else {
		return;
	};
	let (mut send, recv) = match tunnels.dial(&name, port).await {
		Ok(stream) => stream,
		Err(error) => {
			tracing::debug!(kind = ?error.kind(), "forwarded port cannot open a tunnel");
			let _ = client
				.write_all(super::pages::bad_gateway(&error.to_string()).as_bytes())
				.await;
			return;
		},
	};
	let head = uncookied(&head, &origin.cookie());
	let opened = async {
		AsyncWriteExt::write_all(&mut send, &head).await?;
		AsyncWriteExt::write_all(&mut send, &rest).await
	};
	if opened.await.is_err() {
		return;
	}
	let _ = tunnel::splice(client, send, recv).await;
}

#[cfg(test)]
mod tests;
