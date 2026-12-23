//! The shared read policy for Quick Look and the Files block's embedded
//! preview.

use super::*;

pub(in crate::view) const TEXT_BYTES: u64 = 1 << 20;
const HEX_BYTES: u64 = 64 << 10;

/// Decode a text preview, dropping a partial last line in its *stored*
/// encoding.
pub(in crate::view) fn preview_text(
	kind: Kind,
	bytes: &[u8],
	cut: bool,
) -> Option<stencil_textbuf::encoding::Decoded> {
	use stencil_textbuf::encoding;
	if !kind.is_text() || kind == Kind::Markup && stencil_filetype::sniff_binary(bytes) {
		return None;
	}
	let end = if !cut {
		bytes.len()
	} else if bytes.starts_with(b"\xff\xfe") || bytes.starts_with(b"\xfe\xff") {
		let little = bytes[0] == 0xff;
		bytes
			.chunks_exact(2)
			.rposition(|word| {
				let [a, b] = [word[0], word[1]];
				let code = if little {
					u16::from_le_bytes([a, b])
				} else {
					u16::from_be_bytes([a, b])
				};
				matches!(code, 10 | 13)
			})
			.map_or(bytes.len() & !1, |i| (i + 1) * 2)
	} else {
		bytes
			.iter()
			.rposition(|b| matches!(b, b'\n' | b'\r'))
			.map_or(bytes.len(), |i| i + 1)
	};
	Some(encoding::decode(&bytes[..end]))
}

pub(in crate::view) enum PreviewData {
	/// A native player reads a file on this machine.
	Player,
	/// Remote previews use the same seekable sources as a full file block.
	#[cfg(native)]
	Remote(Arc<crate::files::reader::Reader>),
	/// The platform opens the file; another host's path is never passed to it.
	External,
	TooLarge,
	Bytes(Vec<u8>),
}

/// Inspects the head before choosing a renderer or a read limit. `begin` can
/// decline a stale read or use a held text document. `finish` guards its own
/// late answers (the selected file may have changed during the body read).
pub(in crate::view) fn preview_file(
	app: &mut Tern,
	id: u64,
	target: &FileRef,
	begin: impl FnOnce(&mut Tern, Kind, u64) -> bool + 'static,
	finish: impl FnOnce(&mut Tern, Result<(Kind, u64, PreviewData), Failure>) + 'static,
) {
	let file = target.clone();
	let owner = ReadOwner::Viewer(id);
	cancel_reads(app, owner);
	inspect(app, owner, target, move |app, read| {
		let (head, size) = match read {
			Ok(read) => read,
			Err(err) => return finish(app, Err(failure(&err))),
		};
		let source = ReadFrom::here(file.host, false);
		let kind = source.sniff(&file.path, &head);
		if !begin(app, kind, size) {
			return;
		}
		if source == ReadFrom::Nowhere && matches!(kind, Kind::Audio | Kind::Video) {
			return finish(app, Err(browser_player_failure()));
		}
		let done = move |app: &mut Tern, data: Result<PreviewData, wire::Error>| {
			finish(app, data.map(|data| (kind, size, data)).map_err(|e| failure(&e)));
		};
		#[cfg(native)]
		if source == ReadFrom::Remote
			&& (matches!(kind, Kind::Audio | Kind::Video | Kind::Hex | Kind::Unsupported)
				|| kind == Kind::Archive && app.files.client.supports_views(file.host))
		{
			let data = app
				.files
				.remote_reader(&file, size, head.into())
				.map(PreviewData::Remote);
			return done(app, data);
		}
		if kind == Kind::External {
			done(app, Ok(PreviewData::External));
		} else if matches!(kind, Kind::Audio | Kind::Video) && source == ReadFrom::Disk {
			done(app, Ok(PreviewData::Player));
		} else if !kind.is_text() && kind != Kind::Hex && size > stencil_code::limits::FULL {
			done(app, Ok(PreviewData::TooLarge));
		} else {
			let end = size.min(if kind == Kind::Hex {
				HEX_BYTES
			} else if kind.is_text() {
				TEXT_BYTES
			} else {
				size
			});
			if head.len() as u64 >= end {
				done(app, Ok(PreviewData::Bytes(head)));
			} else {
				read_through(app, owner, &file, head, end, move |app, read| {
					done(app, read.map(|(bytes, _)| PreviewData::Bytes(bytes)));
				});
			}
		}
	});
}
