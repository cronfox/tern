//! End-to-end multi-format integration tests for `stencil-av`.
//!
//! Uses `ffmpeg` on `PATH` to synthesize tiny 0.5-second audio and video test
//! files in a temporary directory and verifies probing, waveform extraction,
//! audio playback, and video decoding (including zero-copy `IOSurface` frames
//! via Apple `AVFoundation` on macOS and rendered RGBA pixels across all
//! backends). Skips gracefully when `ffmpeg` or `ffprobe` is not installed:
//! the fallback backend runs both.

use std::{
	path::{Path, PathBuf},
	process::{Command, Stdio},
	sync::{
		Arc,
		atomic::{AtomicU64, AtomicUsize, Ordering},
	},
	time::{Duration, Instant},
};

use stencil_av::{
	AudioPlayer, MediaSource, VideoFrame, VideoPlayer, extract_waveform, probe_audio,
};
use stencil_thread::Wake;

/// RAII temporary directory removed automatically on drop.
struct TempDir {
	path: PathBuf,
}

impl TempDir {
	fn new(prefix: &str) -> Self {
		static COUNTER: AtomicU64 = AtomicU64::new(0);
		let id = COUNTER.fetch_add(1, Ordering::Relaxed);
		let pid = std::process::id();
		let path = std::env::temp_dir().join(format!("stencil-av-test-{prefix}-{pid}-{id}"));
		std::fs::create_dir_all(&path).expect("create temp test directory");
		Self { path }
	}

	fn file(&self, name: &str) -> PathBuf {
		self.path.join(name)
	}
}

impl Drop for TempDir {
	fn drop(&mut self) {
		let _ = std::fs::remove_dir_all(&self.path);
	}
}

fn ffmpeg_available() -> bool {
	["ffmpeg", "ffprobe"].into_iter().all(|program| {
		Command::new(program)
			.arg("-version")
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::null())
			.status()
			.is_ok_and(|s| s.success())
	})
}

fn run_ffmpeg(args: &[&str], out: &Path) -> Result<(), String> {
	let output = Command::new("ffmpeg")
		.arg("-hide_banner")
		.arg("-loglevel")
		.arg("error")
		.arg("-y")
		.args(args)
		.arg(out)
		.stdin(Stdio::null())
		.output()
		.map_err(|err| format!("failed to spawn ffmpeg: {err}"))?;
	if output.status.success() {
		Ok(())
	} else {
		Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
	}
}

fn run_ffmpeg_any(variants: &[&[&str]], out: &Path) -> Result<(), String> {
	let mut errors = Vec::new();
	for args in variants {
		match run_ffmpeg(args, out) {
			Ok(()) => return Ok(()),
			Err(err) => errors.push(err),
		}
	}
	Err(errors.join(" | "))
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
	let deadline = Instant::now() + timeout;
	while Instant::now() < deadline {
		if pred() {
			return true;
		}
		std::thread::sleep(Duration::from_millis(10));
	}
	pred()
}

fn assert_audio_format(label: &str, path: &Path) {
	let source = MediaSource::path(path);

	let info = probe_audio(&source)
		.unwrap_or_else(|err| panic!("probe_audio failed for {label} ({}): {err}", path.display()));
	assert!(
		info.sample_rate > 0,
		"{label}: expected positive sample rate, got {}",
		info.sample_rate
	);
	assert!(info.channels >= 1, "{label}: expected at least 1 channel, got {}", info.channels);
	assert!(!info.codec.is_empty(), "{label}: expected non-empty codec label");
	if let Some(dur) = info.duration_secs {
		assert!(dur > 0.2 && dur < 2.0, "{label}: expected ~0.5s duration, got {dur:.3}s");
	}

	let waveform = extract_waveform(&source, 32).unwrap_or_else(|err| {
		panic!("extract_waveform failed for {label} ({}): {err}", path.display())
	});
	assert_eq!(waveform.len(), 32, "{label}: expected 32 waveform bins");
	assert!(
		waveform
			.iter()
			.all(|v| v.is_finite() && (0.0..=1.0).contains(v)),
		"{label}: waveform bins out of [0, 1] range: {waveform:?}"
	);
	let max_bin = waveform.iter().copied().fold(0.0_f32, f32::max);
	assert!(max_bin > 0.5, "{label}: expected audible sine-wave peak > 0.5, got {max_bin}");

	let wakes = Arc::new(AtomicUsize::new(0));
	let wake_count = Arc::clone(&wakes);
	let wake = Wake::new(move || {
		wake_count.fetch_add(1, Ordering::Relaxed);
	});
	let player = AudioPlayer::open(source, true, Some(wake)).unwrap_or_else(|err| {
		panic!("AudioPlayer::open failed for {label} ({}): {err}", path.display())
	});
	let initial = player.state();
	assert!(!initial.playing, "{label}: audio player should start paused");
	assert_eq!(initial.info.sample_rate, info.sample_rate, "{label}: player sample_rate mismatch");

	player.play();
	assert!(
		wait_until(Duration::from_secs(2), || {
			let s = player.state();
			s.position_secs > 0.02 || s.ended
		}),
		"{label}: audio playhead did not advance (state: {:?})",
		player.state()
	);
	player.pause();
	assert!(
		wait_until(Duration::from_secs(1), || !player.state().playing),
		"{label}: audio player did not pause"
	);
	assert!(wakes.load(Ordering::Relaxed) > 0, "{label}: expected Wake callback to fire");
}

fn assert_video_format(
	label: &str,
	path: &Path,
	expected_width: u32,
	expected_height: u32,
	expect_macos_external: bool,
	expected_backend: Option<&str>,
) {
	let source = MediaSource::path(path);
	let wakes = Arc::new(AtomicUsize::new(0));
	let wake_count = Arc::clone(&wakes);
	let wake = Wake::new(move || {
		wake_count.fetch_add(1, Ordering::Relaxed);
	});
	let player = VideoPlayer::open(source, true, Some(wake)).unwrap_or_else(|err| {
		panic!("VideoPlayer::open failed for {label} ({}): {err}", path.display())
	});

	let state = player.state();
	assert!(state.ready, "{label}: video player should report ready after open");
	assert_eq!(state.info.width, expected_width, "{label}: unexpected width");
	assert_eq!(state.info.height, expected_height, "{label}: unexpected height");
	assert!(!state.info.codec.is_empty(), "{label}: expected non-empty video codec");
	if let Some(backend) = expected_backend {
		assert_eq!(state.info.backend, backend, "{label}: unexpected video backend");
	}

	let (initial_seq, frame) = player
		.latest_frame()
		.unwrap_or_else(|| panic!("{label}: latest_frame returned None after open"));
	assert!(initial_seq >= 1, "{label}: expected frame_seq >= 1");
	assert_eq!(frame.width(), expected_width, "{label}: frame width mismatch");
	assert_eq!(frame.height(), expected_height, "{label}: frame height mismatch");

	if expect_macos_external {
		#[cfg(target_os = "macos")]
		assert!(
			matches!(frame, VideoFrame::External { .. }),
			"{label}: expected zero-copy VideoFrame::External (IOSurface) on macOS, got {frame:?}"
		);
	} else {
		assert!(
			matches!(frame, VideoFrame::Rgba { .. }),
			"{label}: expected CPU RGBA VideoFrame::Rgba, got {frame:?}"
		);
	}

	let bitmap = player
		.copy_frame_rgba()
		.unwrap_or_else(|| panic!("{label}: copy_frame_rgba returned None"));
	assert_eq!(bitmap.width, expected_width, "{label}: bitmap width mismatch");
	assert_eq!(bitmap.height, expected_height, "{label}: bitmap height mismatch");
	assert_eq!(
		bitmap.pixels.len(),
		(expected_width * expected_height) as usize,
		"{label}: bitmap pixel count mismatch"
	);

	// The video filter generates vivid green (`#22CC44`, ~R=34, G=204, B=68).
	// Sampling the center pixel verifies real decoded color pixels rather than
	// blank, uninitialized, or channel-swapped output.
	let cx = (expected_width / 2) as usize;
	let cy = (expected_height / 2) as usize;
	let px = bitmap.pixels[cy * expected_width as usize + cx].0;
	let [r, g, b, a] = px;
	assert_eq!(a, 255, "{label}: expected opaque alpha at center pixel, got {px:?}");
	assert!(
		g > 150 && g > r.saturating_add(80) && g > b.saturating_add(60),
		"{label}: expected vivid green (#22CC44) decoded pixel at center, got RGBA {px:?}"
	);

	// Exercise live playback briefly to verify frame delivery advances cleanly.
	player.play();
	assert!(
		wait_until(Duration::from_secs(3), || {
			let s = player.state();
			let advanced = player
				.latest_frame()
				.is_some_and(|(seq, _)| seq > initial_seq);
			advanced || s.ended || s.position_secs > 0.05
		}),
		"{label}: video playback did not advance (state: {:?})",
		player.state()
	);
	player.pause();
	assert!(
		wait_until(Duration::from_secs(1), || !player.state().playing),
		"{label}: video player did not pause"
	);
}

#[test]
fn multi_format_audio_end_to_end() {
	if !ffmpeg_available() {
		return;
	}

	let tmp = TempDir::new("audio");
	let sine_in = ["-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=0.5"];

	let wav = tmp.file("tone.wav");
	run_ffmpeg(
		&[sine_in[0], sine_in[1], sine_in[2], sine_in[3], "-ac", "2", "-c:a", "pcm_s16le"],
		&wav,
	)
	.expect("generate .wav");
	assert_audio_format("WAV (PCM16)", &wav);

	let mp3 = tmp.file("tone.mp3");
	run_ffmpeg(
		&[
			sine_in[0],
			sine_in[1],
			sine_in[2],
			sine_in[3],
			"-ac",
			"2",
			"-c:a",
			"libmp3lame",
			"-b:a",
			"128k",
		],
		&mp3,
	)
	.expect("generate .mp3");
	assert_audio_format("MP3", &mp3);

	let flac = tmp.file("tone.flac");
	run_ffmpeg(&[sine_in[0], sine_in[1], sine_in[2], sine_in[3], "-ac", "2", "-c:a", "flac"], &flac)
		.expect("generate .flac");
	assert_audio_format("FLAC", &flac);

	let ogg = tmp.file("tone.ogg");
	run_ffmpeg_any(
		&[&[sine_in[0], sine_in[1], sine_in[2], sine_in[3], "-ac", "2", "-c:a", "libvorbis"], &[
			sine_in[0], sine_in[1], sine_in[2], sine_in[3], "-ac", "2", "-c:a", "vorbis", "-strict",
			"-2",
		]],
		&ogg,
	)
	.expect("generate .ogg");
	assert_audio_format("Ogg/Vorbis", &ogg);

	let opus = tmp.file("tone.opus");
	run_ffmpeg(
		&[
			sine_in[0], sine_in[1], sine_in[2], sine_in[3], "-ac", "2", "-c:a", "libopus", "-b:a",
			"64k",
		],
		&opus,
	)
	.expect("generate .opus");
	assert_audio_format("Opus", &opus);

	let m4a = tmp.file("tone.m4a");
	run_ffmpeg(
		&[sine_in[0], sine_in[1], sine_in[2], sine_in[3], "-ac", "2", "-c:a", "aac", "-b:a", "128k"],
		&m4a,
	)
	.expect("generate .m4a");
	assert_audio_format("M4A (AAC)", &m4a);
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn stream_http_mp4_decodes_and_seeks_after_caller_releases_source() {
	use std::{
		io::{self, BufRead as _, BufReader, Write as _},
		net::{SocketAddr, TcpListener, TcpStream},
	};

	use stencil_av::StreamSource;
	use stencil_thread::{Builder, Qos};

	if !ffmpeg_available() {
		return;
	}

	// H.264 can't use the portable decoder on desktop. Red then blue
	// distinguishes a real seek from merely advancing the displayed time.
	let tmp = TempDir::new("stream");
	let mp4 = tmp.file("two.mp4");
	run_ffmpeg(
		&[
			"-f",
			"lavfi",
			"-i",
			"color=red:s=32x32:d=1:r=5",
			"-f",
			"lavfi",
			"-i",
			"color=blue:s=32x32:d=1:r=5",
			"-filter_complex",
			"[0:v][1:v]concat=n=2:v=1:a=0",
			"-c:v",
			"libx264",
			"-g",
			"5",
			"-pix_fmt",
			"yuv420p",
		],
		&mp4,
	)
	.unwrap();

	struct Movie {
		addr:  SocketAddr,
		bytes: Arc<[u8]>,
	}
	impl StreamSource for Movie {
		fn len(&self) -> u64 {
			self.bytes.len() as u64
		}

		fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
			io::Read::read(&mut &self.bytes[offset as usize..], buf)
		}

		fn playback_url(&self) -> io::Result<stencil_av::PlaybackUrl> {
			Ok(stencil_av::PlaybackUrl::new(format!("http://{}/private/two.mp4", self.addr), ()))
		}
	}
	impl Drop for Movie {
		fn drop(&mut self) {
			// Wake accept with an empty connection.
			drop(TcpStream::connect(self.addr));
		}
	}

	let bytes: Arc<[u8]> = std::fs::read(mp4).unwrap().into();
	let listener = TcpListener::bind("127.0.0.1:0").unwrap();
	let source = Arc::new(Movie { addr: listener.local_addr().unwrap(), bytes: bytes.clone() });
	let (closed, done) = flume::bounded(1);
	let server = Builder::new("av-test-http", Qos::User)
		.spawn(move || {
			for socket in listener.incoming() {
				let mut socket = socket.unwrap();
				socket
					.set_read_timeout(Some(Duration::from_secs(3)))
					.unwrap();
				let mut lines = BufReader::new(&socket).lines();
				let Some(Ok(request)) = lines.next() else {
					break;
				};
				assert!(request.contains(" /private/two.mp4 "));
				let mut range = None;
				for line in lines
					.map_while(Result::ok)
					.take_while(|line| !line.is_empty())
				{
					if let Some(bounds) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
						let (start, end) = bounds.split_once('-').unwrap();
						range = Some((
							start.parse::<usize>().unwrap(),
							end.parse::<usize>()
								.unwrap_or(bytes.len() - 1)
								.min(bytes.len() - 1),
						));
					}
				}
				let (status, body) = if let Some((start, end)) = range {
					if start > end {
						let _ = write!(
							socket,
							"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes \
							 */{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
							bytes.len()
						);
						continue;
					}
					(
						format!(
							"206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}",
							bytes.len()
						),
						&bytes[start..=end],
					)
				} else {
					("200 OK".to_owned(), &*bytes)
				};
				let _ = write!(
					socket,
					"HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: \
					 video/mp4\r\nAccept-Ranges: bytes\r\nContent-Length: {}\r\n\r\n",
					body.len()
				);
				if request.starts_with("GET ") {
					let _ = socket.write_all(body);
				}
			}
			let _ = closed.send(());
		})
		.unwrap();
	let player =
		VideoPlayer::open(MediaSource::stream(source, Some("mp4".into())), true, None).unwrap();
	assert!(player.copy_frame_rgba().unwrap().pixel(16, 16).0[0] > 200);
	let duration = player.state().duration_secs.expect("stream duration");
	assert!((duration - 2.0).abs() < 0.05, "unexpected stream duration {duration}");
	player.seek(1.2);
	assert!(wait_until(Duration::from_secs(3), || {
		player
			.copy_frame_rgba()
			.is_some_and(|frame| frame.pixel(16, 16).0[2] > 200)
	}));
	drop(player);
	done
		.recv_timeout(Duration::from_secs(3))
		.expect("player retained the HTTP source");
	server.join().unwrap();
}

#[test]
fn multi_format_video_end_to_end() {
	if !ffmpeg_available() {
		return;
	}

	let tmp = TempDir::new("video");

	// H.264 + AAC in MP4: exercises Apple AVFoundation zero-copy IOSurface on
	// macOS.
	let mp4 = tmp.file("clip_h264.mp4");
	run_ffmpeg(
		&[
			"-f",
			"lavfi",
			"-i",
			"color=c=0x22CC44:s=64x64:d=0.5:r=15",
			"-f",
			"lavfi",
			"-i",
			"sine=frequency=440:sample_rate=48000:duration=0.5",
			"-c:v",
			"libx264",
			"-pix_fmt",
			"yuv420p",
			"-movflags",
			"+faststart",
			"-c:a",
			"aac",
			"-shortest",
		],
		&mp4,
	)
	.expect("generate H.264 .mp4");
	assert_video_format(
		"MP4 (H.264)",
		&mp4,
		64,
		64,
		true,
		if cfg!(target_os = "macos") {
			Some("AVFoundation")
		} else {
			None
		},
	);

	// VP9 + Opus in WebM: exercises FFmpeg fallback on macOS/Linux.
	let webm_vp9 = tmp.file("clip_vp9.webm");
	run_ffmpeg(
		&[
			"-f",
			"lavfi",
			"-i",
			"color=c=0x22CC44:s=64x64:d=0.5:r=15",
			"-f",
			"lavfi",
			"-i",
			"sine=frequency=440:sample_rate=48000:duration=0.5",
			"-c:v",
			"libvpx-vp9",
			"-pix_fmt",
			"yuv420p",
			"-b:v",
			"120k",
			"-speed",
			"8",
			"-c:a",
			"libopus",
			"-shortest",
		],
		&webm_vp9,
	)
	.expect("generate VP9 .webm");
	assert_video_format("WebM (VP9)", &webm_vp9, 64, 64, false, None);

	// AV1 + Opus in WebM: exercises the pure-Rust Portable backend (`rav1d` +
	// Symphonia) when an AV1 encoder is available in ffmpeg.
	let webm_av1 = tmp.file("clip_av1.webm");
	if run_ffmpeg(
		&[
			"-f",
			"lavfi",
			"-i",
			"color=c=0x22CC44:s=64x64:d=0.5:r=15",
			"-f",
			"lavfi",
			"-i",
			"sine=frequency=440:sample_rate=48000:duration=0.5",
			"-c:v",
			"libsvtav1",
			"-pix_fmt",
			"yuv420p",
			"-preset",
			"12",
			"-c:a",
			"libopus",
			"-shortest",
		],
		&webm_av1,
	)
	.is_ok()
	{
		assert_video_format("WebM (AV1)", &webm_av1, 64, 64, false, Some("Portable"));
	}
}
