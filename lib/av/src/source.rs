//! Media input sources shared by audio and video decoders and players.

use std::{fmt, path::PathBuf, sync::Arc};

use crate::StreamSource;

/// Where an audio or video stream is read from.
///
/// Files on disk (`Path`) and range-readable media (`Stream`) need no
/// in-memory copy. Clipboard drops can supply their existing buffer (`Bytes`).
#[derive(Clone)]
pub enum MediaSource {
	/// A local file path on disk.
	Path(PathBuf),
	/// An in-memory byte buffer with an optional lowercase file extension hint
	/// (e.g. `"mp3"`, `"wav"`, `"mp4"`, `"webm"`).
	Bytes {
		/// Raw container bytes.
		data:     Arc<[u8]>,
		/// Optional extension hint without a leading dot.
		hint_ext: Option<String>,
	},
	/// A seekable source shared by the player and its decoder cursors.
	Stream {
		/// Range reader and provider of private playback capabilities.
		source:   Arc<dyn StreamSource>,
		/// Optional extension hint without a leading dot.
		hint_ext: Option<String>,
	},
}

impl fmt::Debug for MediaSource {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		match self {
			Self::Path(path) => f.debug_tuple("Path").field(path).finish(),
			Self::Bytes { data, hint_ext } => f
				.debug_struct("Bytes")
				.field("len", &data.len())
				.field("hint_ext", hint_ext)
				.finish(),
			Self::Stream { .. } => f.debug_struct("Stream").finish_non_exhaustive(),
		}
	}
}

impl MediaSource {
	/// Constructs a source backed by a local file path.
	pub fn path(path: impl Into<PathBuf>) -> Self {
		Self::Path(path.into())
	}

	/// Constructs a source backed by an in-memory buffer and optional extension
	/// hint.
	pub fn bytes(data: impl Into<Arc<[u8]>>, hint_ext: Option<String>) -> Self {
		Self::Bytes { data: data.into(), hint_ext }
	}

	/// Constructs a seekable source without opening a decoder or reading data.
	pub fn stream(source: Arc<dyn StreamSource>, hint_ext: Option<String>) -> Self {
		Self::Stream { source, hint_ext }
	}

	/// Returns the lowercase extension hint (from the path or explicit hint), if
	/// any.
	pub fn extension(&self) -> Option<String> {
		match self {
			Self::Path(p) => p.extension()?.to_str().map(str::to_ascii_lowercase),
			Self::Bytes { hint_ext, .. } | Self::Stream { hint_ext, .. } => {
				hint_ext.as_deref().map(str::to_ascii_lowercase)
			},
		}
	}

	/// Returns the local path if this source is disk-backed.
	pub fn as_path(&self) -> Option<&std::path::Path> {
		match self {
			Self::Path(p) => Some(p.as_path()),
			Self::Bytes { .. } | Self::Stream { .. } => None,
		}
	}
}
