use std::sync::Weak;

use super::*;

/// A current-thread runtime.
fn runtime() -> tokio::runtime::Runtime {
	tokio::runtime::Builder::new_current_thread()
		.enable_all()
		.build()
		.expect("runtime")
}

/// The grant token in loopback address `loaded` of `origin`'s files.
fn token_of<'a>(origin: &Origin, loaded: &'a str) -> &'a str {
	let prefix = format!("http://127.0.0.1:{}/", origin.port);
	let rest = loaded.strip_prefix(&prefix).expect("the files server");
	rest.split('/').next().expect("a token")
}

/// A `file:` address loads from the files server under its folder's grant,
/// query and fragment kept; what the page reports there (itself, a page
/// beside it, one in a subfolder) maps back to the host's `file:` address,
/// and the same folder keeps its grant. A Windows drive keeps its letter;
/// anything else, a file on another server and (without forwarding)
/// `localhost` load as written.
#[test]
fn file_addresses_load_from_the_files_server_and_map_back() {
	let rt = runtime();
	let origin =
		Origin::start(rt.handle().clone(), Weak::new(), stencil_thread::Wake::Noop).expect("starts");
	let page = "file:///Users/me/My%20Report/index.html?tab=2#top";
	let loaded = origin.load(page, false).expect("mapped");
	let token = token_of(&origin, &loaded).to_owned();
	assert_eq!(loaded, format!("http://127.0.0.1:{}/{token}/index.html?tab=2#top", origin.port));
	assert_eq!(origin.shown(&loaded).as_deref(), Some(page));
	let beside = format!("http://127.0.0.1:{}/{token}/css/app.css", origin.port);
	assert_eq!(origin.shown(&beside).as_deref(), Some("file:///Users/me/My%20Report/css/app.css"));
	let again = origin
		.load("file://localhost/Users/me/My%20Report/other.html", false)
		.expect("mapped");
	assert_eq!(token_of(&origin, &again), token, "one grant per folder");
	let elsewhere = origin.load("file:///tmp/test.html", false).expect("mapped");
	assert_ne!(token_of(&origin, &elsewhere), token, "another folder, another grant");

	let windows = origin
		.load("file:///C:/Users/me/r.html", false)
		.expect("mapped");
	assert_eq!(origin.root(token_of(&origin, &windows)).as_deref(), Some("C:/Users/me/"));
	assert_eq!(origin.shown(&windows).as_deref(), Some("file:///C:/Users/me/r.html"));

	assert!(origin.serves("127.0.0.1", origin.port), "the page proxy reaches it here");
	assert!(!origin.serves("10.0.0.2", origin.port), "another machine's");

	assert_eq!(origin.load("file://server/share/x.html", false), None);
	assert_eq!(origin.load("https://example.com/", false), None);
	assert_eq!(origin.load("http://localhost:3000/", false), None, "not forwarding");
	assert_eq!(origin.shown("http://127.0.0.1:1/x"), None, "not its own");
	let unknown = format!("http://127.0.0.1:{}/0000/x.html", origin.port);
	assert_eq!(origin.shown(&unknown), None, "no such grant");
}

/// Only `http:` addresses on the loopback are forwarded, port 80 by
/// default and the path at least `/`.
#[test]
fn loopback_addresses_name_the_hosts_port() {
	let target = |url: &str| loopback_target(url);
	let named = |name: &str, port: u16, path: &str| Some((name.to_owned(), port, path.to_owned()));
	assert_eq!(target("http://localhost:8765/a?b"), named("localhost", 8765, "/a?b"));
	assert_eq!(target("http://127.0.0.1"), named("127.0.0.1", 80, "/"));
	assert_eq!(target("HTTP://[::1]:3000#x"), named("::1", 3000, "/#x"));
	assert_eq!(target("https://localhost:8443/"), None, "its certificate names the host");
	assert_eq!(target("http://example.com/"), None);
	assert_eq!(target("http://localhost:0/"), None);
}

/// The grant's folder, as [`Origin::root`] answers for `"tok"`.
fn root(token: &str) -> Option<String> {
	(token == "tok").then(|| String::from("/srv/site/"))
}

/// A request `line`, with `headers`, read as the files server reads it.
fn asked(line: &str, headers: &[&str]) -> Result<Asked, Status> {
	let mut head = format!("{line}\r\nHost: 127.0.0.1\r\n");
	for header in headers {
		head.push_str(header);
		head.push_str("\r\n");
	}
	head.push_str("\r\n");
	parse(head.as_bytes(), |target| resolve(target, root))
}

/// A request names a file under its grant's folder: a folder its
/// `index.html`, escapes decoded, the query dropped; nothing climbs out of
/// the folder, an unknown grant reads nothing and only `GET` and `HEAD` are
/// served.
#[test]
fn requests_resolve_under_their_grants_folder_alone() {
	let path = |line| asked(line, &[]).map(|a| a.path);
	assert_eq!(path("GET /tok/index.html HTTP/1.1"), Ok("/srv/site/index.html".into()));
	assert_eq!(path("GET /tok/ HTTP/1.1"), Ok("/srv/site/index.html".into()));
	assert_eq!(path("GET /tok HTTP/1.1"), Ok("/srv/site/index.html".into()));
	assert_eq!(path("GET /tok/js/app.mjs?v=2 HTTP/1.1"), Ok("/srv/site/js/app.mjs".into()));
	assert_eq!(path("GET /tok/docs/ HTTP/1.1"), Ok("/srv/site/docs/index.html".into()));
	assert_eq!(path("GET /tok/my%20file.css HTTP/1.1"), Ok("/srv/site/my file.css".into()));
	assert_eq!(path("GET /tok/./a//b.png HTTP/1.1"), Ok("/srv/site/a/b.png".into()));
	assert_eq!(path("GET /tok/../secret HTTP/1.1"), Err(Status::Forbidden));
	assert_eq!(path("GET /tok/a/%2e%2e/%2E%2E/secret HTTP/1.1"), Err(Status::Forbidden));
	assert_eq!(path("GET /tok/..%2Fsecret HTTP/1.1"), Err(Status::Forbidden));
	assert_eq!(path("GET /tok/a%5C..%5Csecret HTTP/1.1"), Err(Status::Forbidden));
	assert_eq!(path("GET /other/index.html HTTP/1.1"), Err(Status::Forbidden));
	assert_eq!(path("POST /tok/index.html HTTP/1.1"), Err(Status::Method));
	assert_eq!(path("GET tok/index.html HTTP/1.1"), Err(Status::Bad));
}

/// A file answers with its media type by extension and its length; a
/// range asked for answers that part (`206`), a range past the end `416`,
/// and `HEAD` the whole file's head.
#[test]
fn responses_carry_the_files_type_length_and_range() {
	let module = asked("GET /tok/app.mjs HTTP/1.1", &[]).expect("asked");
	assert_eq!(module.hub_range().start, 0);
	assert!(module.hub_range().end <= 4 << 20);
	let head = module.head(1234).expect("a head");
	assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
	assert!(head.contains("Content-Type: text/javascript; charset=utf-8\r\n"), "{head}");
	assert!(head.contains("Content-Length: 1234\r\n"), "{head}");
	assert_eq!(content_type("/srv/site/index.HTML"), "text/html; charset=utf-8");
	assert_eq!(content_type("/srv/site/style.css"), "text/css; charset=utf-8");
	assert_eq!(content_type("/srv/site/model.wasm"), "application/wasm");
	assert_eq!(content_type("/srv/site/.hidden/README"), "application/octet-stream");

	let part = asked("GET /tok/v.mp4 HTTP/1.1", &["Range: bytes=10-19"]).expect("asked");
	assert_eq!(part.hub_range(), 10..20);
	let head = part.head(1234).expect("a head");
	assert!(head.starts_with("HTTP/1.1 206 Partial Content\r\n"), "{head}");
	assert!(head.contains("Content-Range: bytes 10-19/1234\r\n"), "{head}");
	assert!(head.contains("Content-Length: 10\r\n"), "{head}");
	let open = asked("GET /tok/v.mp4 HTTP/1.1", &["range: bytes=1000-"]).expect("asked");
	let head = open.head(1234).expect("a head");
	assert!(head.contains("Content-Range: bytes 1000-1233/1234\r\n"), "{head}");
	assert_eq!(open.head(10), Err(Status::Range(10)));
	assert_eq!(part.head(0), Err(Status::Range(0)));
	let suffix = asked("GET /tok/v.mp4 HTTP/1.1", &["Range: bytes=-9"]).expect("asked");
	assert_eq!(suffix.hub_range(), 0..0, "learn the size first");
	assert!(
		suffix
			.head(7)
			.unwrap()
			.contains("Content-Range: bytes 0-6/7\r\n")
	);
	let several = asked("GET /tok/v.mp4 HTTP/1.1", &["Range: bytes=0-1,5-6"]).expect("asked");
	assert_eq!(several.range, None, "answered whole");

	let peek = asked("HEAD /tok/v.mp4 HTTP/1.1", &["Range: bytes=10-19"]).expect("asked");
	assert_eq!(peek.hub_range(), 0..0, "no bytes but the size");
	let head = peek.head(1234).expect("a head");
	assert!(head.contains("Content-Length: 1234\r\n"), "{head}");
}

/// A forwarded port lets through a connection whose first request carries
/// the secret's cookie; one with another secret, or none, is refused, and
/// so is the gate address there: only the files server opens it.
#[test]
fn forwarded_ports_let_through_only_what_carries_the_secret() {
	let head = |line: &str, cookie: Option<&str>| {
		let cookie = cookie.map_or_else(String::new, |c| format!("Cookie: a=1; {c}\r\n"));
		format!("{line}\r\nHost: 127.0.0.1:9\r\n{cookie}\r\n").into_bytes()
	};
	let carries = |head: &[u8]| carries(head, "tern-7", "s3cret");
	assert!(carries(&head("GET /api HTTP/1.1", Some("tern-7=s3cret"))));
	assert!(!carries(&head("GET /api HTTP/1.1", Some("tern-7=guess1"))));
	assert!(!carries(&head("GET /api HTTP/1.1", Some("tern-8=s3cret"))));
	assert!(!carries(&head("GET /api HTTP/1.1", None)));
	assert!(!carries(&head("GET /.tern-gate/s3cret/9/app HTTP/1.1", None)));
}

/// The page's server never sees the gate's cookie: it leaves the request,
/// the page's own cookies stay, and a `Cookie` header holding only it goes.
#[test]
fn forwarded_requests_drop_the_gate_cookie() {
	let mixed = b"GET / HTTP/1.1\r\nHost: 127.0.0.1:9\r\nCookie: a=1; tern-7=s3cret; b=2\r\n\r\n";
	assert_eq!(
		uncookied(mixed, "tern-7"),
		b"GET / HTTP/1.1\r\nHost: 127.0.0.1:9\r\nCookie: a=1; b=2\r\n\r\n".to_vec()
	);
	let alone = b"GET / HTTP/1.1\r\ncookie: tern-7=s3cret\r\nAccept: */*\r\n\r\n";
	assert_eq!(uncookied(alone, "tern-7"), b"GET / HTTP/1.1\r\nAccept: */*\r\n\r\n".to_vec());
}

/// A `localhost` address loads through the gate on the files server, never
/// on its forwarded port, where a web view sends a page's next load on a
/// connection already let through to the host; the gate sets the cookie
/// and sends the page on to its port (never to another site), and what the
/// web view reports at either maps back to the host's address. A gate
/// address with another secret, or of a port not forwarded, opens nothing.
#[test]
fn localhost_addresses_open_through_the_files_server() {
	let rt = runtime();
	let origin =
		Origin::start(rt.handle().clone(), Weak::new(), stencil_thread::Wake::Noop).expect("starts");
	let page = "http://localhost:8054/app?x=1#top";
	let loaded = origin.load(page, true).expect("forwarded");
	let local = origin.forwards.lock()[0].local;
	let secret = origin.secret.clone();
	assert_eq!(
		loaded,
		format!("http://127.0.0.1:{}{GATE}{secret}/{local}/app?x=1#top", origin.port)
	);
	assert_eq!(origin.load(page, true), Some(loaded.clone()), "one port per host port");
	assert_eq!(origin.shown(&loaded).as_deref(), Some(page));
	let there = format!("http://127.0.0.1:{local}/app?x=1#top");
	assert_eq!(origin.shown(&there).as_deref(), Some(page));

	let head =
		|target: &str| format!("GET {target} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").into_bytes();
	let answer = origin
		.opened(&head(&format!("{GATE}{secret}/{local}//evil.example/?x=1")))
		.expect("opened");
	assert!(answer.starts_with("HTTP/1.1 303 See Other\r\n"), "{answer}");
	let location = format!("Location: http://127.0.0.1:{local}/evil.example/?x=1\r\n");
	assert!(answer.contains(&location), "{answer}");
	let cookie = format!("Set-Cookie: {}={secret}; Path=/;", origin.cookie());
	assert!(answer.contains(&cookie), "{answer}");
	let root = origin
		.opened(&head(&format!("{GATE}{secret}/{local}")))
		.expect("opened");
	assert!(root.contains(&format!("Location: http://127.0.0.1:{local}/\r\n")), "{root}");
	let other = "0".repeat(secret.len());
	assert_eq!(origin.opened(&head(&format!("{GATE}{other}/{local}/app"))), None);
	assert_eq!(origin.opened(&head(&format!("{GATE}{secret}/1/app"))), None);
	assert_eq!(origin.opened(&head("/app")), None);
}

/// Reads `stream` to its end.
async fn answer(stream: &mut TcpStream) -> String {
	let mut read = Vec::new();
	stream.read_to_end(&mut read).await.expect("an answer");
	String::from_utf8(read).expect("text")
}

/// A page's request reaches the window as the file to read on the host and
/// the range; what the window hands back, piece by piece, is the response's
/// body, typed by extension. A file the hub cannot find is `404`, and a
/// file outside the grant is refused without asking the window.
#[test]
fn the_files_server_streams_what_the_window_reads_from_the_host() {
	let rt = runtime();
	rt.block_on(async {
		let origin =
			Origin::start(tokio::runtime::Handle::current(), Weak::new(), stencil_thread::Wake::Noop)
				.expect("starts");
		let loaded = origin
			.load("file:///home/me/report/index.html", false)
			.expect("mapped");
		let token = token_of(&origin, &loaded).to_owned();
		let port = origin.port;
		let request = move |path: &str| {
			let path = path.to_owned();
			async move {
				let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))
					.await
					.expect("connects");
				let head = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n");
				stream.write_all(head.as_bytes()).await.expect("asks");
				answer(&mut stream).await
			}
		};
		let window = async {
			let ask = origin.taken.recv_async().await.expect("an ask");
			assert_eq!(ask.path, "/home/me/report/app.js");
			assert_eq!(ask.range.start, 0);
			assert!(ask.range.end >= 19 && ask.range.end <= 4 << 20);
			assert!(
				ask.piece(bytes::Bytes::from_static(b"export const a "), 19, false),
				"the page reads"
			);
			assert!(ask.piece(bytes::Bytes::from_static(b"= 1;"), 19, true), "the page reads");
		};
		let missing = async {
			let ask = origin.taken.recv_async().await.expect("an ask");
			assert_eq!(ask.path, "/home/me/report/gone.png");
			ask.fail(wire::Error::NotFound);
		};
		let (script, ()) = tokio::join!(request(&format!("/{token}/app.js")), window);
		let (head, body) = script.split_once("\r\n\r\n").expect("a head");
		assert!(head.starts_with("HTTP/1.1 200 OK"), "{head}");
		assert!(head.contains("Content-Type: text/javascript; charset=utf-8"), "{head}");
		assert!(head.contains("Content-Length: 19"), "{head}");
		assert_eq!(body, "export const a = 1;");
		let (gone, ()) = tokio::join!(request(&format!("/{token}/gone.png")), missing);
		assert!(gone.starts_with("HTTP/1.1 404 "), "{gone}");
		let outside = request(&format!("/{token}/../../.ssh/id_ed25519")).await;
		assert!(outside.starts_with("HTTP/1.1 403 "), "{outside}");
		assert!(origin.taken.is_empty(), "nothing asked of the window");
	});
}

/// Make the first grant outside any runtime, without ever creating a page
/// route.
fn player(rt: &tokio::runtime::Runtime) -> (Arc<Tunnels>, Arc<Origin>, MediaUrl) {
	let tunnels = Arc::new(Tunnels::default());
	tunnels.runs_on(rt.handle().clone());
	tunnels.origins().set_connected(true);
	let url = Origins::media_url(&tunnels, "/private/cut ?#1.MP4", stencil_thread::Wake::default)
		.expect("media URL");
	let origin = tunnels.origin().expect("origin");
	(tunnels, origin, url)
}

async fn request(origin: &Origin, method: &str, target: &str, headers: &str) -> TcpStream {
	let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, origin.port))
		.await
		.unwrap();
	let head =
		format!("{method} {target} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{headers}\r\n", origin.port);
	stream.write_all(head.as_bytes()).await.unwrap();
	stream
}

fn target<'a>(origin: &Origin, url: &'a MediaUrl) -> &'a str {
	url.as_str()
		.strip_prefix(&format!("http://127.0.0.1:{}", origin.port))
		.unwrap()
}

fn run(rt: &tokio::runtime::Runtime, test: impl Future<Output = ()>) {
	rt.block_on(async {
		tokio::time::timeout(Duration::from_secs(5), test)
			.await
			.unwrap()
	});
}

#[test]
fn media_grants_are_opaque_exact_and_revoked_on_drop_or_reconnect() {
	let rt = runtime();
	let (tunnels, origin, url) = player(&rt);
	let first = target(&origin, &url).to_owned();
	let again =
		Origins::media_url(&tunnels, "/private/cut ?#1.MP4", stencil_thread::Wake::default).unwrap();
	let second = target(&origin, &again);
	assert_ne!(first, second);
	assert!(!first.contains("private") && !first.contains("cut"));
	assert!(first.ends_with(".mp4"));
	assert_eq!(origin.shown(url.as_str()), None);
	assert!(!format!("{url:?}").contains(&first));
	run(&rt, async {
		for invalid in
			[format!("{first}/sibling"), format!("{first}?sibling"), format!("{first}/../x")]
		{
			let mut stream = request(&origin, "GET", &invalid, "").await;
			assert!(answer(&mut stream).await.starts_with("HTTP/1.1 403 "));
		}
		drop(url);
		let mut expired = request(&origin, "GET", &first, "").await;
		assert!(answer(&mut expired).await.starts_with("HTTP/1.1 403 "));
		assert!(origin.taken.is_empty());

		let mut active = request(&origin, "GET", second, "").await;
		let pending = origin.taken.recv_async().await.unwrap();
		tunnels.origins().set_connected(false);
		assert!(Origins::media_url(&tunnels, "/private/x", stencil_thread::Wake::default).is_err());
		tunnels.origins().set_connected(true);
		assert!(answer(&mut active).await.is_empty());
		assert!(!pending.piece(bytes::Bytes::from_static(b"old data"), 8, true));
		let mut stale = request(&origin, "GET", second, "").await;
		assert!(answer(&mut stale).await.starts_with("HTTP/1.1 403 "));
	});
}

#[test]
fn first_media_request_wakes_the_window_and_revoked_asks_are_discarded() {
	let rt = runtime();
	let tunnels = Arc::new(Tunnels::default());
	tunnels.runs_on(rt.handle().clone());
	tunnels.origins().set_connected(true);
	let (send, woken) = flume::bounded(1);
	let url = Origins::media_url(&tunnels, "/music/theme.flac", || {
		stencil_thread::Wake::new(move || {
			let _ = send.try_send(());
		})
	})
	.unwrap();
	let origin = tunnels.origin().unwrap();
	run(&rt, async {
		let mut stream = request(&origin, "GET", target(&origin, &url), "").await;
		woken.recv_async().await.unwrap();
		drop(url);
		assert!(tunnels.origins().asks().is_empty());
		assert!(answer(&mut stream).await.is_empty());
	});
}

/// A seek or close after the window registered the fetch but before there
/// was room on the link must not cause another disk read.
#[cfg(desktop)]
#[test]
fn revoked_and_abandoned_media_windows_leave_the_host_queue_without_dispatch() {
	use crate::{
		daemon::{client::recording, wire as daemon},
		files::client::{FileEvent, Files},
		session::{file::FileRef, hosts::LOCAL},
	};

	let rt = runtime();
	let (_tunnels, origin, url) = player(&rt);
	let (client, sent) = recording(daemon::VERSION, None);
	let mut files = Files::new();
	files.connect(LOCAL, &client);
	let file = FileRef::local("busy.bin");
	let first = files.bytes(&file, 0..1);
	let second = files.bytes(&file, 1..2);
	run(&rt, async {
		let abandoned = request(&origin, "GET", target(&origin, &url), "").await;
		let abandoned_ask = origin.taken.recv_async().await.unwrap();
		let seek = files.page_bytes(LOCAL, &abandoned_ask);
		drop(abandoned);
		while abandoned_ask.wanted() {
			tokio::task::yield_now().await;
		}
		let _stream = request(&origin, "GET", target(&origin, &url), "").await;
		let revoked_ask = origin.taken.recv_async().await.unwrap();
		let closed = files.page_bytes(LOCAL, &revoked_ask);
		let ordinary = files.bytes(&file, 2..3);
		drop(url);

		client.replay(daemon::Reply::File(wire::Reply::Bytes {
			id:     first,
			offset: 0,
			bytes:  bytes::Bytes::from_static(b"a"),
			size:   3,
			last:   true,
		}));
		let failed: Vec<_> = files
			.poll()
			.filter_map(|event| match event {
				FileEvent::Failed { ticket, .. } => Some(ticket),
				_ => None,
			})
			.collect();
		assert_eq!(failed, [seek, closed]);
		let issued: Vec<_> = sent
			.lock()
			.iter()
			.filter_map(|request| match request {
				daemon::Request::File(wire::Request::Bytes { id, .. }) => Some(*id),
				_ => None,
			})
			.collect();
		assert_eq!(issued, [first, second, ordinary]);
	});
}

#[test]
fn media_head_and_seeks_read_only_the_requested_bytes() {
	let rt = runtime();
	let (_tunnels, origin, url) = player(&rt);
	let path = target(&origin, &url);
	run(&rt, async {
		let mut probe = request(&origin, "HEAD", path, "").await;
		let ask = origin.taken.recv_async().await.unwrap();
		assert_eq!(ask.path, "/private/cut ?#1.MP4");
		assert_eq!(ask.range, 0..0);
		assert!(ask.piece(bytes::Bytes::new(), 100, true));
		let head = answer(&mut probe).await;
		assert!(head.contains("Content-Length: 100\r\n"));
		assert!(head.contains("Content-Type: video/mp4\r\n"));
		assert!(head.ends_with("\r\n\r\n"));
		for (range, wanted, body) in
			[("17-20", 17..21, "abcd"), ("97-", 97..100, "xyz"), ("-3", 97..100, "xyz")]
		{
			let mut stream = request(&origin, "GET", path, &format!("Range: bytes={range}\r\n")).await;
			if range.starts_with('-') {
				let probe = origin.taken.recv_async().await.unwrap();
				assert_eq!(probe.range, 0..0);
				assert!(probe.piece(bytes::Bytes::new(), 100, true));
			}
			let ask = origin.taken.recv_async().await.unwrap();
			assert_eq!(ask.range.start, wanted.start);
			assert_eq!(ask.range.end.min(100), wanted.end);
			assert!(ask.piece(bytes::Bytes::from_static(body.as_bytes()), 100, true));
			let response = answer(&mut stream).await;
			let (head, bytes) = response.split_once("\r\n\r\n").unwrap();
			assert!(head.starts_with("HTTP/1.1 206 "));
			assert!(head.contains(&format!(
				"Content-Range: bytes {}-{}/100",
				wanted.start,
				wanted.end - 1
			)));
			assert_eq!(bytes, body);
		}
	});
}

#[test]
fn media_hangup_and_revocation_stop_pending_reads() {
	let rt = runtime();
	let (tunnels, origin, url) = player(&rt);
	run(&rt, async {
		let stream = request(&origin, "GET", target(&origin, &url), "").await;
		let pending = origin.taken.recv_async().await.unwrap();
		drop(stream);
		while pending.wanted() {
			tokio::task::yield_now().await;
		}
		assert!(!pending.piece(bytes::Bytes::from_static(b"unwanted"), 1 << 32, false));
		let mut stream = request(&origin, "GET", target(&origin, &url), "").await;
		let pending = origin.taken.recv_async().await.unwrap();
		drop(url);
		assert!(answer(&mut stream).await.is_empty());
		assert!(!pending.piece(bytes::Bytes::from_static(b"unwanted"), 1 << 32, false));
		assert!(tunnels.origins().asks().is_empty());
	});
}

#[test]
fn open_ended_get_waits_for_the_player_before_pulling_the_next_window() {
	let rt = runtime();
	let (_tunnels, origin, _url) = player(&rt);
	run(&rt, async {
		let asked = asked("GET /tok/v.mp4 HTTP/1.1", &["Range: bytes=5-"]).unwrap();
		let (mut player, mut writer) = tokio::io::duplex(512);
		let work = async {
			stream_file(&mut writer, &origin, &asked, None).await;
			drop(writer);
		};
		let slow = async {
			let ask = origin.taken.recv_async().await.unwrap();
			assert_eq!(ask.range.start, 5);
			assert!(ask.range.end <= 5 + (4 << 20));
			let size = ask.range.end + 3;
			let len = usize::try_from(ask.range.end - 5).unwrap();
			assert!(ask.piece(bytes::Bytes::from(vec![b'x'; len]), size, true));
			let mut first = [0; 512];
			player.read_exact(&mut first).await.unwrap();
			assert!(origin.taken.is_empty(), "paused player must not queue more host reads");
			let first = std::str::from_utf8(&first).unwrap();
			let (head, body) = first.split_once("\r\n\r\n").unwrap();
			assert!(head.contains(&format!("Content-Length: {}", size - 5)));
			let mut rest = vec![0; len - body.len()];
			player.read_exact(&mut rest).await.unwrap();
			assert!(rest.iter().all(|&b| b == b'x'));
			let next = origin.taken.recv_async().await.unwrap();
			assert_eq!(next.range, ask.range.end..size);
			assert!(next.piece(bytes::Bytes::from_static(b"end"), size, true));
			let mut tail = Vec::new();
			player.read_to_end(&mut tail).await.unwrap();
			assert_eq!(tail, b"end");
			assert!(origin.taken.is_empty());
		};
		tokio::join!(work, slow);
	});
}
