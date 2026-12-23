//! File contents: the buffers of the files file blocks show, where they
//! live, and how windows edit them together.
//!
//! The [`hub`] of the host that owns a file (in its daemon, or in process
//! when a window has none) holds the authoritative buffer, reads, writes
//! and watches the file, sequences every window's changes and journals
//! unsaved work for hot exit ([`journal`]). Each window keeps a replica it
//! edits at once and syncs through [`client::Files`]: typing never waits on
//! the hub, a network or a disk. They speak the [`wire`] messages inside
//! the daemon protocol. [`diff`] turns two texts into one change (a reload
//! from disk, a conflict after a hub lost a buffer). The hub's `git` side
//! reads a file's stored versions (index, `HEAD`) for the inline diff and
//! stages hunks.
//!
//! Directory listings and file-system operations belong to the file tree
//! (`crate::filetree`, `stencil_files`); this module owns file *contents*.

mod archive;
pub mod client;
pub mod diff;
#[cfg(native)]
pub(crate) mod disk;
pub mod format;
#[cfg(native)]
mod git;
#[cfg(native)]
mod hex;
#[cfg(native)]
pub mod hub;
#[cfg(native)]
mod journal;
#[cfg(native)]
pub(crate) mod lsp;
#[cfg(native)]
pub(crate) mod reader;
#[cfg(all(test, native))]
pub(crate) mod tests;
#[cfg(native)]
mod text_pages;
#[cfg(native)]
mod views;
pub mod wire;

/// Whether a viewer can consume the hub's decoded rope rather than the file's
/// original bytes. Some text models, documents, archives and fact cards have
/// both representations.
pub(crate) const fn accepts_text(kind: stencil_code::Kind) -> bool {
	use stencil_code::Kind;
	kind.is_text()
		|| matches!(kind, Kind::Model | Kind::Document | Kind::Archive | Kind::Unsupported)
}

/// Decide on the raw prefix, before a text decoder can change a signature or
/// corrupt a binary that contains no NUL in its first block.
pub(crate) fn requires_bytes(path: &std::path::Path, head: &[u8]) -> bool {
	let head = &head[..head.len().min(stencil_editor::SNIFF_LEN)];
	if stencil_filetype::sniff_binary(head) {
		return true;
	}
	// Even an entirely ASCII container (e.g. Unix ar) has byte offsets
	// that would be invalidated by line-ending normalization.
	let kind = stencil_editor::sniff(path, head);
	kind == stencil_code::Kind::Archive || !accepts_text(kind)
}
