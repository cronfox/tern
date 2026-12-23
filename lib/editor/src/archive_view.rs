//! [`ArchiveView`]: the file view's Archive mode (`Mode::Archive`).
//!
//! Opens an archive container on a background worker
//! (`stencil_archive::Archive` under [`stencil_archive::Limits::DEFAULT`]),
//! builds a collapsible folder tree ([`ArchiveTree`]) with per-entry and total
//! sizes/savings ratios, and extracts any clicked file entry on a worker to
//! open it directly as a file block via [`EditorAction::OpenAttachment`].
//! Encrypted archives and entries surface an inline password prompt that
//! re-opens or re-extracts using the entered password.

use std::sync::Arc;

use stencil_archive::{Archive, Entry, EntryKind, Error, Format, Limits, normalize_path};
use stencil_code::work;
use stencil_hash::HashSet;
use stencil_i18n::tr;
use stencil_icons::{Entry as IconEntry, Icon};
use stencil_thread::Wake;
use stencil_ui::{Document, EventKind, Key, NodeId, ui};

use crate::{EditorAction, host::with_state, human_size};

/// Indentation per nesting level in the archive tree (CSS px).
const INDENT_PX: usize = 16;
/// Base left padding for depth-0 rows in the archive tree (CSS px).
const BASE_PAD_PX: usize = 14;

/// One node (directory, file, or symlink) in an [`ArchiveTree`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveNode {
	/// Single path segment name (e.g. `"main.rs"` or `"src"`).
	pub name:        String,
	/// Full normalized archive-internal path (e.g. `"src/main.rs"` or `"src"`).
	pub path:        String,
	/// Entry kind (`Directory`, `File`, or `Symlink`).
	pub kind:        EntryKind,
	/// Uncompressed size in bytes (for directories, recursive sum of files).
	pub size:        u64,
	/// Compressed size in bytes when tracked per entry (recursive sum for
	/// directories).
	pub compressed:  Option<u64>,
	/// Number of non-directory entries represented (1 for a file/symlink,
	/// recursive count for a directory).
	pub file_count:  usize,
	/// Compression method display label for files (`None` for directories).
	pub method:      Option<String>,
	/// Whether the entry (or any descendant of a directory) is encrypted.
	pub encrypted:   bool,
	/// Symlink target path when [`EntryKind::Symlink`] and known.
	pub link_target: Option<String>,
	/// Child nodes (non-empty only for directories), sorted directories-first
	/// and ASCII case-insensitively by name.
	pub children:    Vec<Self>,
}

/// One flattened visible row produced by [`ArchiveTree::visible_rows`].
#[derive(Clone, Copy, Debug)]
pub struct VisibleRow<'a> {
	/// The tree node at this row.
	pub node:     &'a ArchiveNode,
	/// Nesting depth (`0` for top-level entries).
	pub depth:    usize,
	/// Whether a directory node is currently expanded.
	pub expanded: bool,
}

/// One metadata-only listing row. No backend index or payload crosses the
/// source boundary; an extraction addresses the normalized member path.
pub struct ArchiveMember {
	/// Normalized archive-internal path.
	pub path:        String,
	/// Directory, file or symbolic link.
	pub kind:        EntryKind,
	/// Uncompressed length.
	pub size:        u64,
	/// Compressed length, when tracked.
	pub compressed:  Option<u64>,
	/// Display label of the compression method.
	pub method:      String,
	/// Whether extraction needs a password.
	pub encrypted:   bool,
	/// Symbolic link target, when known.
	pub link_target: Option<String>,
}

/// Hierarchical folder tree and summary statistics for an opened archive.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveTree {
	/// Short display label for the archive format (`"ZIP"`, `"gzip"`, …).
	pub format_label:     String,
	/// Top-level nodes in the archive.
	pub roots:            Vec<ArchiveNode>,
	/// Total number of non-directory entries (files and symlinks).
	pub file_count:       usize,
	/// Total number of directory nodes in the tree.
	pub dir_count:        usize,
	/// Total uncompressed size across all file entries (bytes).
	pub total_size:       u64,
	/// Total compressed size across all file entries when tracked per entry.
	pub total_compressed: Option<u64>,
	/// Raw byte length of the archive file itself.
	pub archive_bytes:    u64,
}

impl ArchiveTree {
	/// Builds a hierarchical [`ArchiveTree`] from `entries` of an archive
	/// labeled `format_label` whose raw container size is `archive_bytes`.
	///
	/// When a single-stream archive (such as gzip without an embedded `FNAME`)
	/// has an empty normalized entry path, `fallback_name` supplies the entry's
	/// displayed file name.
	pub fn build(
		format_label: impl Into<String>,
		entries: &[Entry],
		archive_bytes: u64,
		fallback_name: Option<&str>,
	) -> Self {
		Self::from_members(
			format_label,
			entries.iter().map(|entry| ArchiveMember {
				path:        normalize_path(&entry.path),
				kind:        entry.kind,
				size:        entry.size,
				compressed:  entry.compressed,
				method:      entry.method.label().into_owned(),
				encrypted:   entry.encrypted,
				link_target: entry.link_target.clone(),
			}),
			archive_bytes,
			fallback_name,
		)
	}

	/// Builds the same folder tree from a metadata-only source listing.
	pub fn from_members(
		format_label: impl Into<String>,
		entries: impl ExactSizeIterator<Item = ArchiveMember>,
		archive_bytes: u64,
		fallback_name: Option<&str>,
	) -> Self {
		let mut roots: Vec<ArchiveNode> = Vec::new();
		let single_stream = entries.len() == 1;
		for mut entry in entries {
			let mut norm = std::mem::take(&mut entry.path);
			if norm.is_empty() {
				if single_stream && entry.kind != EntryKind::Directory {
					fallback_name
						.filter(|n| !n.is_empty())
						.unwrap_or("content")
						.clone_into(&mut norm);
				} else {
					continue;
				}
			}
			let segments: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
			if segments.is_empty() {
				continue;
			}
			insert_entry(&mut roots, &segments, 0, &norm, entry);
		}
		sort_and_rollup(&mut roots);
		let mut file_count = 0usize;
		let mut dir_count = 0usize;
		let mut total_size = 0u64;
		let mut compressed_sum = 0u64;
		let mut any_compressed = false;
		for node in &roots {
			collect_totals(
				node,
				&mut file_count,
				&mut dir_count,
				&mut total_size,
				&mut compressed_sum,
				&mut any_compressed,
			);
		}
		Self {
			format_label: format_label.into(),
			roots,
			file_count,
			dir_count,
			total_size,
			total_compressed: any_compressed.then_some(compressed_sum),
			archive_bytes,
		}
	}

	/// Effective compressed byte count used for summary display and savings
	/// ratio: the sum of per-entry compressed sizes when available, otherwise
	/// the container's raw size.
	#[must_use]
	pub fn effective_compressed(&self) -> u64 {
		self.total_compressed.unwrap_or(self.archive_bytes)
	}

	/// Overall space-savings percentage (`0..=100`), or `None` when the archive
	/// has zero uncompressed bytes.
	#[must_use]
	pub fn savings_percent(&self) -> Option<u32> {
		savings_percent(self.total_size, self.effective_compressed())
	}

	/// Initial set of expanded folder paths: auto-expands a lone top-level
	/// directory (common in source tarballs and bundled ZIPs).
	#[must_use]
	pub fn default_expanded(&self) -> HashSet<String> {
		let mut expanded = HashSet::default();
		if self.roots.len() == 1 && self.roots[0].kind == EntryKind::Directory {
			expanded.insert(self.roots[0].path.clone());
		}
		expanded
	}

	/// Produces the visible flattened rows of the tree given the set of
	/// `expanded` directory paths and an optional case-insensitive substring
	/// `filter`.
	///
	/// When `filter` is non-empty, only entries whose path matches (and their
	/// ancestor directories, automatically expanded) are returned.
	#[must_use]
	pub fn visible_rows<'a>(
		&'a self,
		expanded: &HashSet<String>,
		filter: &str,
	) -> Vec<VisibleRow<'a>> {
		let needle = filter.trim().to_ascii_lowercase();
		let mut rows = Vec::new();
		if needle.is_empty() {
			flatten_unfiltered(&self.roots, 0, expanded, &mut rows);
		} else {
			flatten_filtered(&self.roots, 0, &needle, &mut rows);
		}
		rows
	}
}

/// Inserts `entry` (whose normalized path is `full_path`) into `siblings` at
/// `segments[depth]`, synthesizing intermediate directory nodes as needed.
fn insert_entry(
	siblings: &mut Vec<ArchiveNode>,
	segments: &[&str],
	depth: usize,
	full_path: &str,
	entry: ArchiveMember,
) {
	let seg = segments[depth];
	let is_last = depth + 1 == segments.len();
	if !is_last {
		let idx = if let Some(idx) = siblings
			.iter()
			.position(|n| n.kind == EntryKind::Directory && n.name == seg)
		{
			idx
		} else {
			siblings.push(ArchiveNode {
				name:        seg.to_owned(),
				path:        segments[..=depth].join("/"),
				kind:        EntryKind::Directory,
				size:        0,
				compressed:  None,
				file_count:  0,
				method:      None,
				encrypted:   false,
				link_target: None,
				children:    Vec::new(),
			});
			siblings.len() - 1
		};
		insert_entry(&mut siblings[idx].children, segments, depth + 1, full_path, entry);
		return;
	}
	if entry.kind == EntryKind::Directory {
		if let Some(existing) = siblings
			.iter_mut()
			.find(|n| n.kind == EntryKind::Directory && n.name == seg)
		{
			existing.encrypted |= entry.encrypted;
		} else {
			siblings.push(ArchiveNode {
				name:        seg.to_owned(),
				path:        full_path.to_owned(),
				kind:        EntryKind::Directory,
				size:        0,
				compressed:  None,
				file_count:  0,
				method:      None,
				encrypted:   entry.encrypted,
				link_target: None,
				children:    Vec::new(),
			});
		}
		return;
	}
	let node = ArchiveNode {
		name:        seg.to_owned(),
		path:        full_path.to_owned(),
		kind:        entry.kind,
		size:        entry.size,
		compressed:  entry.compressed,
		file_count:  1,
		method:      Some(entry.method),
		encrypted:   entry.encrypted,
		link_target: entry.link_target,
		children:    Vec::new(),
	};
	if let Some(existing) = siblings
		.iter_mut()
		.find(|n| n.kind != EntryKind::Directory && n.name == seg)
	{
		*existing = node;
	} else {
		siblings.push(node);
	}
}

/// Recursively sorts children (directories before files, ASCII
/// case-insensitive) and aggregates directory sizes, counts, and encryption.
fn sort_and_rollup(nodes: &mut [ArchiveNode]) {
	for node in nodes.iter_mut() {
		if node.kind == EntryKind::Directory {
			sort_and_rollup(&mut node.children);
			let mut size = 0u64;
			let mut compressed = 0u64;
			let mut any_compressed = false;
			let mut files = 0usize;
			let mut encrypted = node.encrypted;
			for child in &node.children {
				size = size.saturating_add(child.size);
				if let Some(c) = child.compressed {
					compressed = compressed.saturating_add(c);
					any_compressed = true;
				}
				files = files.saturating_add(child.file_count);
				encrypted |= child.encrypted;
			}
			node.size = size;
			node.compressed = any_compressed.then_some(compressed);
			node.file_count = files;
			node.encrypted = encrypted;
		}
	}
	nodes.sort_by(|a, b| {
		let a_dir = a.kind != EntryKind::Directory;
		let b_dir = b.kind != EntryKind::Directory;
		a_dir
			.cmp(&b_dir)
			.then_with(|| {
				a.name
					.to_ascii_lowercase()
					.cmp(&b.name.to_ascii_lowercase())
			})
			.then_with(|| a.name.cmp(&b.name))
	});
}

/// Accumulates top-level totals across the built tree.
fn collect_totals(
	node: &ArchiveNode,
	file_count: &mut usize,
	dir_count: &mut usize,
	total_size: &mut u64,
	compressed_sum: &mut u64,
	any_compressed: &mut bool,
) {
	if node.kind == EntryKind::Directory {
		*dir_count += 1;
		for child in &node.children {
			collect_totals(child, file_count, dir_count, total_size, compressed_sum, any_compressed);
		}
	} else {
		*file_count += 1;
		*total_size = total_size.saturating_add(node.size);
		if let Some(c) = node.compressed {
			*compressed_sum = compressed_sum.saturating_add(c);
			*any_compressed = true;
		}
	}
}

/// Appends visible rows when no filter is active.
fn flatten_unfiltered<'a>(
	nodes: &'a [ArchiveNode],
	depth: usize,
	expanded: &HashSet<String>,
	out: &mut Vec<VisibleRow<'a>>,
) {
	for node in nodes {
		let is_dir = node.kind == EntryKind::Directory;
		let open = is_dir && expanded.contains(&node.path);
		out.push(VisibleRow { node, depth, expanded: open });
		if open {
			flatten_unfiltered(&node.children, depth + 1, expanded, out);
		}
	}
}

/// Appends visible rows matching `needle` (already lowercased), auto-expanding
/// ancestor directories of matching entries. Returns whether any node in
/// `nodes` matched.
fn flatten_filtered<'a>(
	nodes: &'a [ArchiveNode],
	depth: usize,
	needle: &str,
	out: &mut Vec<VisibleRow<'a>>,
) -> bool {
	let mut matched_any = false;
	for node in nodes {
		let self_match = node.path.to_ascii_lowercase().contains(needle);
		if node.kind == EntryKind::Directory {
			let start = out.len();
			out.push(VisibleRow { node, depth, expanded: true });
			let child_match = flatten_filtered(&node.children, depth + 1, needle, out);
			if self_match || child_match {
				matched_any = true;
			} else {
				out.truncate(start);
			}
		} else if self_match {
			out.push(VisibleRow { node, depth, expanded: false });
			matched_any = true;
		}
	}
	matched_any
}

/// Computes integer space-savings percentage (`0..=100`), or `None` when
/// `uncompressed == 0`.
#[must_use]
pub fn savings_percent(uncompressed: u64, compressed: u64) -> Option<u32> {
	if uncompressed == 0 {
		return None;
	}
	if compressed >= uncompressed {
		return Some(0);
	}
	let saved = uncompressed - compressed;
	let pct = (u128::from(saved) * 100 + u128::from(uncompressed) / 2) / u128::from(uncompressed);
	Some(u32::try_from(pct.min(100)).unwrap_or(100))
}

/// Formats a single file entry's ratio and compression method (e.g.
/// `"64% · Deflate"` or `"Stored"`).
#[must_use]
pub fn format_entry_method(
	uncompressed: u64,
	compressed: Option<u64>,
	method: Option<&str>,
) -> String {
	let ratio = compressed.and_then(|c| savings_percent(uncompressed, c));
	match (ratio, method) {
		(Some(pct), Some(m)) if pct > 0 => format!("{pct}% · {m}"),
		(_, Some(m)) => m.to_owned(),
		(Some(pct), None) if pct > 0 => format!("{pct}%"),
		_ => String::new(),
	}
}

/// Derives a fallback inner filename for single-file compressed streams
/// (e.g. `"notes.txt.gz"` -> `"notes.txt"`).
fn fallback_stream_name(archive_name: &str) -> Option<String> {
	let file = archive_name
		.rsplit(['/', '\\'])
		.next()
		.unwrap_or(archive_name);
	let (stem, ext) = file.rsplit_once('.')?;
	if stem.is_empty() {
		return None;
	}
	let lower = ext.to_ascii_lowercase();
	matches!(lower.as_str(), "gz" | "gzip" | "bz2" | "xz" | "zst" | "z" | "lzma")
		.then(|| stem.to_owned())
}

/// Formats a localized file count string (`"1 file"` / `"{count} files"`).
fn format_file_count(count: usize) -> String {
	if count == 1 {
		tr!("data_archive.file_one").into_owned()
	} else {
		tr!("data_archive.files_count", count = count)
	}
}

/// Why opening an archive or extracting an entry failed.
#[derive(Clone, Debug)]
pub enum ArchiveFailure {
	/// Archive or entry requires a password (with an optional error detail when
	/// a password was already attempted).
	PasswordRequired(Option<String>),
	/// Any other open/extraction failure.
	Error(String),
}

/// On-demand access to one revision of an archive. Both operations can
/// block and run only on the view's listing and extraction workers.
pub trait ArchiveSource: Send + Sync {
	/// List metadata without transferring file payloads.
	fn list(
		&self,
		password: Option<&str>,
		canceled: &dyn Fn() -> bool,
	) -> Result<ArchiveTree, ArchiveFailure>;
	/// Read one member, identified by its path in the tree. Stop pulling
	/// chunks when `canceled` reports that the view no longer needs them.
	fn extract(
		&self,
		path: &str,
		password: Option<&str>,
		canceled: &dyn Fn() -> bool,
	) -> Result<Arc<[u8]>, ArchiveFailure>;
}

#[derive(Clone)]
enum Input {
	Bytes(Arc<[u8]>),
	Source(Arc<dyn ArchiveSource>),
}

/// What the password prompt is currently unlocking.
#[derive(Clone, Debug)]
enum PasswordTarget {
	/// Unlocking the entire archive container (e.g. encrypted central
	/// directory / headers).
	Archive,
	/// Unlocking a specific entry the user clicked to open.
	Entry { path: String, display_name: String },
}

/// State of the inline password prompt bar/card.
#[derive(Clone, Debug)]
struct PasswordPrompt {
	/// What submitting the password will retry.
	target: PasswordTarget,
	/// Error detail from a previous failed unlock attempt, if any.
	error:  Option<String>,
}

/// Result returned by a member extraction worker.
struct ExtractResult {
	/// Archive-internal path requested.
	path:         String,
	/// File name passed to [`EditorAction::OpenAttachment`].
	display_name: String,
	/// Extracted bytes or failure reason.
	outcome:      Result<Arc<[u8]>, ArchiveFailure>,
}

/// A mounted [`ArchiveView`] stored on its `.ed-arch` root node.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ArchiveHandle {
	root: NodeId,
}

impl ArchiveHandle {
	/// Wraps an already-mounted `.ed-arch` root node.
	#[must_use]
	pub const fn from_root(root: NodeId) -> Self {
		Self { root }
	}

	/// `.ed-arch`.
	#[must_use]
	pub const fn root(self) -> NodeId {
		self.root
	}

	/// Returns a read borrow of the archive view, when mounted.
	#[must_use]
	pub fn get(self, doc: &Document) -> Option<&ArchiveView> {
		doc.state::<ArchiveView>(self.root)
	}

	/// Calls `f` with the UI document and archive view.
	pub fn with<R>(
		self,
		doc: &mut Document,
		f: impl FnOnce(&mut Document, &mut ArchiveView) -> R,
	) -> Option<R> {
		with_state(doc, self.root, f)
	}
}

/// Interactive archive explorer shown in [`stencil_code::Mode::Archive`].
pub struct ArchiveView {
	/// `div.ed-arch`: focusable root.
	root:         NodeId,
	/// `.ed-arch-head`: summary bar (format badge, stats, filter input).
	head:         NodeId,
	/// `.ed-arch-fmt`: format badge node.
	fmt_el:       NodeId,
	/// `.ed-arch-stats`: summary stats container.
	stats_el:     NodeId,
	/// `input.ed-arch-filter`: substring filter input.
	filter_in:    NodeId,
	/// Container for the password prompt bar/card.
	pw_host:      NodeId,
	/// Container for extraction error banners.
	banner_host:  NodeId,
	/// Column header row (`.ed-arch-cols`).
	cols:         NodeId,
	/// Scrollable entry tree container (`.ed-arch-tree`).
	tree_el:      NodeId,
	/// Waker handed to background workers.
	waker:        Wake,
	/// Local bytes or a revision-specific archive reader.
	input:        Option<Input>,
	/// Prevents a queued attachment action outliving its source.
	epoch:        u64,
	/// Archive file path/name used for format detection.
	name:         String,
	/// Last password entered by the user for this archive.
	password:     Option<String>,
	/// Active password prompt, when an encrypted archive/entry needs one.
	pw_prompt:    Option<PasswordPrompt>,
	/// Password `<input>` node while [`Self::pw_prompt`] is shown.
	pw_input:     Option<NodeId>,
	/// Parsed archive tree once loaded.
	tree:         Option<ArchiveTree>,
	/// Expanded directory paths.
	expanded:     HashSet<String>,
	/// Active filter substring.
	filter:       String,
	/// Open/list worker in flight.
	reading:      Option<Pending<Result<ArchiveTree, ArchiveFailure>>>,
	/// Entry extraction worker in flight (`(entry_path, handle)`).
	extracting:   Option<(String, Pending<ExtractResult>)>,
	/// Non-password extraction error shown in [`Self::banner_host`].
	banner_error: Option<String>,
}

impl ArchiveView {
	/// Mounts an empty archive view into `parent`.
	pub fn mount(ui: &mut Document, parent: NodeId, waker: Wake) -> ArchiveHandle {
		let (
			mut head,
			mut fmt_el,
			mut stats_el,
			mut filter_in,
			mut pw_host,
			mut banner_host,
			mut cols,
			mut tree_el,
		) = (
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
			NodeId::default(),
		);
		let root = ui!(retain ui, parent =>
			<div class="ed-arch" tabindex="0" role="region" aria-label={tr!("data_archive.region")}>
				<div ref={&mut head} class="ed-arch-head ed-off">
					<span ref={&mut fmt_el} class="ed-arch-fmt"/>
					<div ref={&mut stats_el} class="ed-arch-stats"/>
					<input ref={&mut filter_in} class="ed-arch-filter" type="search" autocomplete="off"
						spellcheck="false"
						placeholder={tr!("data_archive.filter_placeholder")}
						aria-label={tr!("data_archive.filter_label")}/>
				</div>
				<div ref={&mut pw_host} class="ed-off"/>
				<div ref={&mut banner_host} class="ed-off"/>
				<div ref={&mut cols} class="ed-arch-cols ed-off" aria-hidden="true">
					<span class="ed-arch-col-name">{tr!("data_archive.col_name")}</span>
					<span class="ed-arch-col-size">{tr!("data_archive.col_size")}</span>
					<span class="ed-arch-col-packed">{tr!("data_archive.col_packed")}</span>
					<span class="ed-arch-col-method">{tr!("data_archive.col_method")}</span>
				</div>
				<div ref={&mut tree_el} class="ed-arch-tree" role="tree" aria-label={tr!("data_archive.region")}/>
			</div>
		);
		ui.on_event(filter_in, EventKind::Input, move |ui, _| {
			let query = ui.input_value(filter_in).to_owned();
			with_state::<ArchiveView, _>(ui, root, |ui, archive| archive.set_filter(ui, query));
		});
		let view = Self {
			root,
			head,
			fmt_el,
			stats_el,
			filter_in,
			pw_host,
			banner_host,
			cols,
			tree_el,
			waker,
			input: None,
			epoch: 0,
			name: String::new(),
			password: None,
			pw_prompt: None,
			pw_input: None,
			tree: None,
			expanded: HashSet::default(),
			filter: String::new(),
			reading: None,
			extracting: None,
			banner_error: None,
		};
		ui.set_state(root, view);
		ArchiveHandle { root }
	}

	/// `.ed-arch`.
	#[must_use]
	pub const fn root(&self) -> NodeId {
		self.root
	}

	/// Whether no listing or extraction worker is currently running.
	#[must_use]
	pub const fn settled(&self) -> bool {
		self.reading.is_none() && self.extracting.is_none()
	}

	/// Parsed archive tree once loaded.
	#[must_use]
	pub const fn tree(&self) -> Option<&ArchiveTree> {
		self.tree.as_ref()
	}

	/// Whether a password unlock prompt is currently shown.
	#[must_use]
	pub const fn password_prompt_visible(&self) -> bool {
		self.pw_prompt.is_some()
	}

	/// One-line summary for the file toolbar's facts slot.
	#[must_use]
	pub fn summary(&self) -> String {
		let Some(tree) = &self.tree else {
			return String::new();
		};
		let count = format_file_count(tree.file_count);
		let size = human_size(tree.total_size);
		format!("{} · {count} · {size}", tree.format_label)
	}

	/// Loads archive `bytes` named `name` on a background worker. No-op when
	/// the same bytes and name are already shown.
	pub fn show(&mut self, ui: &mut Document, bytes: &Arc<[u8]>, name: &str) {
		if matches!(&self.input, Some(Input::Bytes(b)) if Arc::ptr_eq(b, bytes)) && self.name == name
		{
			return;
		}
		self.clear(ui);
		self.input = Some(Input::Bytes(Arc::clone(bytes)));
		name.clone_into(&mut self.name);
		self.spawn_open(ui);
	}

	/// Shows an on-demand archive. Reuse the same source for a given revision;
	/// replacement cancels older work and forgets its password.
	pub fn show_source(&mut self, ui: &mut Document, source: &Arc<dyn ArchiveSource>, name: &str) {
		if matches!(&self.input, Some(Input::Source(s)) if Arc::ptr_eq(s, source))
			&& self.name == name
		{
			return;
		}
		self.clear(ui);
		self.input = Some(Input::Source(Arc::clone(source)));
		name.clone_into(&mut self.name);
		self.spawn_open(ui);
	}

	/// Stop transfers when the file view changes modes. A settled listing
	/// remains useful; a canceled one needs a fresh `show_source` on return.
	pub(crate) fn hide(&mut self, ui: &mut Document) {
		if !matches!(self.input, Some(Input::Source(_))) {
			return;
		}
		if self.reading.is_some() {
			self.input = None;
			self.clear(ui);
		} else {
			self.epoch = self.epoch.wrapping_add(1);
			if self.extracting.take().is_some() {
				self.render_rows(ui);
			}
		}
	}

	/// Per frame: polls listing and extraction workers and updates the DOM when
	/// results land. Returns whether more frames are needed.
	pub fn tick(&mut self, ui: &mut Document) -> bool {
		let mut busy = false;
		if let Some(reading) = &self.reading {
			let mut out = None;
			let done = reading.drain(|res| out = Some(res));
			match out {
				Some(Ok(tree)) => {
					self.reading = None;
					ui.remove_class(self.root, "loading");
					self.pw_prompt = None;
					self.pw_input = None;
					self.expanded = tree.default_expanded();
					self.tree = Some(tree);
					self.render_all(ui);
				},
				Some(Err(ArchiveFailure::PasswordRequired(detail))) => {
					self.reading = None;
					ui.remove_class(self.root, "loading");
					self.pw_prompt =
						Some(PasswordPrompt { target: PasswordTarget::Archive, error: detail });
					self.render_all(ui);
				},
				Some(Err(ArchiveFailure::Error(message))) => {
					self.reading = None;
					self.fail(ui, &message);
				},
				None if done => {
					self.reading = None;
					self.fail(ui, &tr!("data_archive.read_stopped"));
				},
				None => busy = true,
			}
		}
		if let Some((_, extracting)) = &self.extracting {
			let mut out = None;
			let done = extracting.drain(|res| out = Some(res));
			match out {
				Some(result) => {
					self.extracting = None;
					match result.outcome {
						Ok(bytes) => {
							self.banner_error = None;
							if matches!(
								self.pw_prompt.as_ref().map(|p| &p.target),
								Some(PasswordTarget::Entry { path, .. }) if *path == result.path
							) {
								self.pw_prompt = None;
								self.pw_input = None;
							}
							self.render_pw_prompt(ui);
							self.render_banner(ui);
							self.render_rows(ui);
							let root = self.root;
							let name = result.display_name;
							let epoch = self.epoch;
							ui.after_for(root, 0.0, move |ui| {
								if ui
									.state::<ArchiveView>(root)
									.is_some_and(|view| view.epoch == epoch)
								{
									ui.emit(root, EditorAction::OpenAttachment { name, bytes });
								}
							});
						},
						Err(ArchiveFailure::PasswordRequired(detail)) => {
							self.banner_error = None;
							self.pw_prompt = Some(PasswordPrompt {
								target: PasswordTarget::Entry {
									path:         result.path,
									display_name: result.display_name,
								},
								error:  detail,
							});
							self.render_pw_prompt(ui);
							self.render_banner(ui);
							self.render_rows(ui);
						},
						Err(ArchiveFailure::Error(detail)) => {
							let title =
								tr!("data_archive.extract_failed", name = result.display_name.as_str());
							self.banner_error = Some(format!("{title}: {detail}"));
							self.render_banner(ui);
							self.render_rows(ui);
						},
					}
				},
				None if done => {
					self.extracting = None;
					self.render_rows(ui);
				},
				None => busy = true,
			}
		}
		busy
	}

	/// Toggles expansion of the directory at `path` and re-renders the visible
	/// tree rows.
	pub fn toggle_dir(&mut self, ui: &mut Document, path: &str) {
		if !self.expanded.remove(path) {
			self.expanded.insert(path.to_owned());
		}
		self.render_rows(ui);
	}

	/// Updates the substring filter and re-renders the visible tree rows.
	pub fn set_filter(&mut self, ui: &mut Document, query: String) {
		if self.filter == query {
			return;
		}
		self.filter = query;
		self.render_rows(ui);
	}

	/// Starts extracting the file entry at `path` (display name `display_name`)
	/// on a background worker so [`Self::tick`] can emit
	/// [`EditorAction::OpenAttachment`].
	pub fn open_entry(&mut self, ui: &mut Document, path: &str, display_name: &str) {
		if self.extracting.is_some() {
			return;
		}
		let Some(input) = self.input.clone() else {
			return;
		};
		self.banner_error = None;
		self.render_banner(ui);
		let archive_name = self.name.clone();
		let entry_path = path.to_owned();
		let display_name = display_name.to_owned();
		let password = self.password.clone();
		let handle = input.spawn(self.waker.clone(), move |input, canceled| {
			let outcome = input.extract(&archive_name, &entry_path, password.as_deref(), canceled);
			ExtractResult { path: entry_path, display_name, outcome }
		});
		self.extracting = Some((path.to_owned(), handle));
		self.render_rows(ui);
	}

	/// Stores `password` and retries unlocking the archive or pending entry.
	pub fn submit_password(&mut self, ui: &mut Document, password: String) {
		if password.is_empty() {
			return;
		}
		self.password = Some(password);
		let target = self
			.pw_prompt
			.as_ref()
			.map_or(PasswordTarget::Archive, |p| p.target.clone());
		match target {
			PasswordTarget::Archive => self.spawn_open(ui),
			PasswordTarget::Entry { path, display_name } => {
				self.open_entry(ui, &path, &display_name);
			},
		}
	}

	/// Dismisses any visible extraction error banner.
	fn dismiss_banner(&mut self, ui: &mut Document) {
		self.banner_error = None;
		self.render_banner(ui);
	}

	/// Spawns the archive listing worker with the current input and password.
	fn spawn_open(&mut self, ui: &mut Document) {
		let Some(input) = self.input.clone() else {
			return;
		};
		let name = self.name.clone();
		let password = self.password.clone();
		self.reading = Some(input.spawn(self.waker.clone(), move |input, canceled| {
			input.list(&name, password.as_deref(), canceled)
		}));
		ui.add_class(self.root, "loading");
		ui.remove_class(self.root, "failed");
	}

	/// Resets view state before showing a different archive.
	fn clear(&mut self, ui: &mut Document) {
		self.epoch = self.epoch.wrapping_add(1);
		self.reading = None;
		self.extracting = None;
		self.tree = None;
		self.password = None;
		self.pw_prompt = None;
		self.pw_input = None;
		self.banner_error = None;
		self.expanded.clear();
		self.filter.clear();
		ui.set_input_value(self.filter_in, "");
		self.render_all(ui);
		ui.remove_class(self.root, "loading");
		ui.remove_class(self.root, "failed");
	}

	/// Re-renders header, password prompt, banner, columns, and tree rows.
	fn render_all(&mut self, ui: &mut Document) {
		let has_tree = self.tree.is_some();
		ui.toggle_class(self.head, "ed-off", !has_tree);
		ui.toggle_class(self.cols, "ed-off", !has_tree);
		ui.toggle_class(self.tree_el, "ed-off", !has_tree);
		self.render_header(ui);
		self.render_pw_prompt(ui);
		self.render_banner(ui);
		self.render_rows(ui);
	}

	/// Populates the summary header bar from [`Self::tree`].
	fn render_header(&self, ui: &mut Document) {
		ui!(patch ui, self.fmt_el =>
			<span class="ed-arch-fmt">
				if let Some(tree) = &self.tree {
					<i:box/>{&tree.format_label}
				}
			</span>
		);
		ui!(patch ui, self.stats_el =>
			<div class="ed-arch-stats">
				if let Some(tree) = &self.tree {
					<span class="ed-arch-stat">{format_file_count(tree.file_count)}</span>
					<span class="ed-arch-stat">
						{format!("{} → {}", human_size(tree.total_size), human_size(tree.effective_compressed()))}
					</span>
					if let Some(pct) = tree.savings_percent() {
						<span class="ed-arch-stat ratio">{tr!("data_archive.saved_ratio", pct = pct)}</span>
					}
				}
			</div>
		);
	}

	/// Populates the password prompt card (whole archive) or bar (single entry).
	fn render_pw_prompt(&mut self, ui: &mut Document) {
		let root = self.root;
		let mut input: Option<NodeId> = None;
		ui!(patch ui, self.pw_host =>
			<div class:ed-off={self.pw_prompt.is_none()}>
				if let Some(prompt) = &self.pw_prompt {
					<div class="ed-arch-pw" class:card={self.tree.is_none()} role="dialog" aria-label={tr!("data_archive.password_title")}>
						<span class="ed-arch-pw-ic"><i:lock/></span>
						<div class="ed-arch-pw-copy">
							<div class="ed-arch-pw-t">{tr!("data_archive.password_title")}</div>
							<div class="ed-arch-pw-s">
								{match &prompt.target {
									PasswordTarget::Archive => tr!("data_archive.password_prompt").into_owned(),
									PasswordTarget::Entry { display_name, .. } =>
										tr!("data_archive.password_entry_prompt", name = display_name.as_str()),
								}}
							</div>
							if let Some(error) = &prompt.error {
								<div class="ed-arch-pw-s err" role="alert">{error}</div>
							}
						</div>
						<div class="ed-arch-pw-form">
							<input ref={&mut input} class="ed-arch-pw-in" type="password" autocomplete="off"
								placeholder={tr!("data_archive.password_placeholder")}
								aria-label={tr!("data_archive.password_placeholder")}
								on:keydown={move |ui, ev| {
									if ev.key == Some(Key::Enter) {
										ev.prevent();
										ev.stop();
										submit_password_input(ui, root);
									}
								}}/>
							<button class="btn sm" type="button" on:click={move |ui, _| submit_password_input(ui, root)}>
								{tr!("data_archive.unlock")}
							</button>
						</div>
					</div>
				}
			</div>
		);
		self.pw_input = input;
		if let Some(pw) = input {
			ui.set_input_value(pw, "");
			ui.focus(pw);
		}
	}

	/// Populates the inline extraction-error banner when present.
	fn render_banner(&self, ui: &mut Document) {
		let root = self.root;
		ui!(patch ui, self.banner_host =>
			<div class:ed-off={self.banner_error.is_none()}>
				if let Some(message) = &self.banner_error {
					<div class="ed-arch-banner" role="alert">
						<i:warn/>
						<span class="ed-arch-banner-t">{message}</span>
						<button class="icon-btn" type="button" aria-label={tr!("file_actions.close")}
							on:click={move |ui, _| {
								with_state::<ArchiveView, _>(ui, root, |ui, archive| archive.dismiss_banner(ui));
							}}>
							<i:x/>
						</button>
					</div>
				}
			</div>
		);
	}

	/// Patches the visible rows inside [`Self::tree_el`].
	fn render_rows(&self, ui: &mut Document) {
		self.patch_tree(ui, None);
	}

	fn patch_tree(&self, ui: &mut Document, failure: Option<&str>) {
		let rows = self
			.tree
			.as_ref()
			.map_or_else(Vec::new, |tree| tree.visible_rows(&self.expanded, &self.filter));
		let root = self.root;
		let busy_path = self.extracting.as_ref().map(|(p, _)| p.as_str());
		let entries = rows.iter().map(|row| {
			let node = row.node;
			let is_dir = node.kind == EntryKind::Directory;
			let kind = if is_dir {
				IconEntry::Folder { open: row.expanded }
			} else {
				IconEntry::File { exec: false }
			};
			(
				row,
				node,
				is_dir,
				Icon::for_entry(&node.name, kind),
				node.path.clone(),
				node.name.clone(),
				node.kind == EntryKind::File,
			)
		});
		ui!(patch ui, self.tree_el =>
			<div class="ed-arch-tree">
				if let Some(why) = failure {
					<div class="ed-err" role="status">
						<span class="ed-err-ic"><i:box/></span>
						<div class="ed-err-t">{tr!("data_archive.read_failed")}</div>
						<div class="ed-err-s">{why}</div>
					</div>
				} else if self.tree.is_some() && rows.is_empty() {
					<div class="ed-arch-empty">
						{if self.filter.trim().is_empty() {
							tr!("data_archive.empty")
						} else {
							tr!("data_archive.no_matches")
						}}
					</div>
				}
				for (row, node, is_dir, icon, path, display_name, can_open) in entries, key = (node.path.clone(), node.kind) {
					<button class="ed-arch-row" class:dir={is_dir} class:file={!is_dir}
						class:encrypted={node.encrypted} class:busy={busy_path == Some(node.path.as_str())}
						type="button" role="treeitem" disabled={(node.kind == EntryKind::Symlink).then_some(true)}
						aria-expanded={is_dir.then_some(if row.expanded { "true" } else { "false" })}
						style:padding-left={BASE_PAD_PX + row.depth * INDENT_PX}
						on:click={move |ui, _| {
							with_state::<ArchiveView, _>(ui, root, |ui, archive| {
								if is_dir {
									archive.toggle_dir(ui, &path);
								} else if can_open {
									archive.open_entry(ui, &path, &display_name);
								}
							});
						}}>
						<span class="ed-arch-lead">
							<span class="ed-arch-chev" aria-hidden="true">
								if is_dir {
									<i:{if row.expanded { Icon::Chev } else { Icon::ChevR }}/>
								}
							</span>
							<span class="ed-arch-ic" aria-hidden="true"><i:{icon}/></span>
							<span class="ed-arch-name">{&node.name}</span>
							if let Some(target) = &node.link_target {
								<span class="ed-arch-link">{format!("→ {target}")}</span>
							}
							if node.encrypted {
								<span class="ed-arch-lock" title={tr!("data_archive.encrypted")} aria-label={tr!("data_archive.encrypted")}>
									<i:lock/>
								</span>
							}
						</span>
						<span class="ed-arch-size">{human_size(node.size)}</span>
						<span class="ed-arch-packed">{node.compressed.map_or_else(String::new, human_size)}</span>
						<span class="ed-arch-method">
							{if is_dir {
								format_file_count(node.file_count)
							} else {
								format_entry_method(node.size, node.compressed, node.method.as_deref())
							}}
						</span>
					</button>
				}
			</div>
		);
	}

	/// Shows why the archive could not be opened.
	fn fail(&mut self, ui: &mut Document, why: &str) {
		tracing::warn!(error = why, "cannot open archive");
		ui.remove_class(self.root, "loading");
		ui.add_class(self.root, "failed");
		self.pw_prompt = None;
		self.render_pw_prompt(ui);
		ui.remove_class(self.tree_el, "ed-off");
		self.patch_tree(ui, Some(why));
	}
}

/// Reads the password input of archive view `root` and submits it.
fn submit_password_input(ui: &mut Document, root: NodeId) {
	with_state::<ArchiveView, _>(ui, root, |ui, archive| {
		let Some(input) = archive.pw_input else {
			return;
		};
		let password = ui.input_value(input).to_owned();
		archive.submit_password(ui, password);
	});
}

/// Classifies a `stencil_archive::Error` into password-required vs general
/// failure.
fn classify_error(err: Error, had_password: bool) -> ArchiveFailure {
	match err {
		Error::Encrypted(_) | Error::PasswordRequired => {
			ArchiveFailure::PasswordRequired(had_password.then(|| err.to_string()))
		},
		Error::WrongPassword => ArchiveFailure::PasswordRequired(Some(err.to_string())),
		other => ArchiveFailure::Error(other.to_string()),
	}
}

/// Local parsing uses the code queue. A blocking host query must never
/// occupy one of those workers, even if the host stalls during a read.
enum Pending<T> {
	Local(work::Handle<T>),
	#[cfg(native)]
	Remote(flume::Receiver<T>),
}

impl<T> Pending<T> {
	fn drain(&self, accept: impl FnMut(T)) -> bool {
		match self {
			Self::Local(handle) => handle.drain(accept),
			#[cfg(native)]
			Self::Remote(rx) => match rx.try_recv() {
				Ok(value) => {
					let mut accept = accept;
					accept(value);
					true
				},
				Err(flume::TryRecvError::Empty) => false,
				Err(flume::TryRecvError::Disconnected) => true,
			},
		}
	}
}

struct Local<F>(Option<F>);

impl<F, T> work::Task for Local<F>
where
	F: FnOnce(&dyn Fn() -> bool) -> T + Send + 'static,
	T: Send + 'static,
{
	type Out = T;

	fn run(&mut self, budget: &work::Budget, out: &mut Vec<T>) -> bool {
		if let Some(run) = self.0.take() {
			out.push(run(&|| budget.canceled()));
		}
		true
	}
}

impl Input {
	fn spawn<T: Send + 'static>(
		self,
		wake: Wake,
		job: impl FnOnce(&Self, &dyn Fn() -> bool) -> T + Send + 'static,
	) -> Pending<T> {
		#[cfg(native)]
		let remote = matches!(self, Self::Source(_));
		let locale = stencil_i18n::active_locale();
		let run = move |canceled: &dyn Fn() -> bool| {
			stencil_i18n::with_locale(locale, || job(&self, canceled))
		};
		#[cfg(native)]
		if remote {
			let (tx, rx) = flume::bounded(1);
			let result = stencil_thread::blocking::run_long(
				"archive-query",
				stencil_thread::Qos::User,
				move || {
					// The view owns the sole receiver. Closing, hiding or
					// replacing it cancels both queued and running transfers.
					let canceled = || tx.is_disconnected();
					if !canceled() && tx.send(run(&canceled)).is_ok() {
						wake.wake();
					}
				},
			);
			if let Err(error) = result {
				tracing::warn!(%error, "cannot start archive worker");
			}
			return Pending::Remote(rx);
		}
		Pending::Local(work::spawn(Local(Some(run)), wake))
	}

	fn list(
		&self,
		name: &str,
		password: Option<&str>,
		canceled: &dyn Fn() -> bool,
	) -> Result<ArchiveTree, ArchiveFailure> {
		let bytes = match self {
			Self::Bytes(bytes) => bytes,
			Self::Source(source) => return source.list(password, canceled),
		};
		let archive = local_archive(name, bytes, password)?;
		Ok(ArchiveTree::build(
			archive.format().label(),
			archive.entries(),
			bytes.len() as u64,
			fallback_stream_name(name).as_deref(),
		))
	}

	fn extract(
		&self,
		name: &str,
		path: &str,
		password: Option<&str>,
		canceled: &dyn Fn() -> bool,
	) -> Result<Arc<[u8]>, ArchiveFailure> {
		let bytes = match self {
			Self::Bytes(bytes) => bytes,
			Self::Source(source) => return source.extract(path, password, canceled),
		};
		let archive = local_archive(name, bytes, password)?;
		let entry = archive
			.entries()
			.iter()
			.rev()
			.find(|entry| entry.kind != EntryKind::Directory && entry.path == path)
			.or_else(|| {
				let [only] = archive.entries() else {
					return None;
				};
				(only.path.is_empty()
					&& fallback_stream_name(name).as_deref().unwrap_or("content") == path)
					.then_some(only)
			})
			.filter(|entry| entry.kind == EntryKind::File)
			.ok_or_else(|| ArchiveFailure::Error(Error::NotFound(path.to_owned()).to_string()))?;
		let raw = archive
			.read_entry_with_password(entry, Limits::DEFAULT, password)
			.map_err(|err| classify_error(err, password.is_some()))?;
		Ok(Arc::from(raw.as_ref()))
	}
}

fn local_archive<'a>(
	name: &str,
	bytes: &'a [u8],
	password: Option<&str>,
) -> Result<Archive<'a>, ArchiveFailure> {
	let format = Format::detect(name, bytes)
		.ok_or_else(|| ArchiveFailure::Error(tr!("data_archive.unsupported_format").into_owned()))?;
	Archive::open_with_password(bytes, format, Limits::DEFAULT, password)
		.map_err(|err| classify_error(err, password.is_some()))
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, rc::Rc, time::Duration};

	use stencil_archive::{Method, zip::Builder};
	use stencil_code::{Kind, Mode};
	use stencil_ui::css::{Keyword as K, Property as P};

	use super::*;
	use crate::{EditorAction, FileHandle, FileView, Status};

	struct TestApp {
		doc:         Document,
		file:        FileHandle,
		attachments: Rc<RefCell<Vec<(String, Arc<[u8]>)>>>,
	}

	fn sample_zip() -> Vec<u8> {
		let repeated = b"hello archive world! ".repeat(64);
		Builder::new()
			.stored("z_readme.md", b"# Hello\n")
			.deflated("src/main.rs", &repeated)
			.stored("src/nested/util.rs", b"pub fn answer() -> u32 { 42 }\n")
			.stored("assets/logo.txt", b"LOGO")
			.stored("a_top.txt", b"top")
			.finish(b"")
	}

	fn mount_archive(name: &str, bytes: Vec<u8>) -> TestApp {
		let mut doc = Document::new();
		doc.set_viewport(800.0, 600.0, 1.0);
		let body = doc.body();
		doc.style(body)
			.set(P::Display, K::Flex)
			.set(P::Height, 600.0);
		let source = Rc::new(RefCell::new(None));
		let file = FileView::mount(&mut doc, body, Kind::Archive, Mode::Archive, false, source);
		let attachments = Rc::new(RefCell::new(Vec::new()));
		let att = Rc::clone(&attachments);
		doc.on_action::<EditorAction>(file.root(), move |_, action| {
			if let EditorAction::OpenAttachment { name, bytes } = action {
				att.borrow_mut().push((name.clone(), Arc::clone(bytes)));
				true
			} else {
				false
			}
		});
		let status = Status { path: name.to_owned(), ..Status::default() };
		let bytes = Arc::<[u8]>::from(bytes);
		file.with_view(&mut doc, |ui, v| {
			v.status(ui, &status, 0.0);
			v.show_bytes(ui, &bytes);
		});
		let mut app = TestApp { doc, file, attachments };
		settle(&mut app);
		app
	}

	fn settle(app: &mut TestApp) {
		let base = app.doc.now;
		for step in 0..400 {
			let now = base + f64::from(step) * 16.0;
			app.doc.update(now);
			let busy = app.file.tick(&mut app.doc, now, true);
			app.file
				.with_view(&mut app.doc, |ui, file| file.fit(ui, None));
			app.doc.run_callbacks();
			app.doc.update(now);
			let settled = app
				.file
				.view(&app.doc)
				.is_none_or(|v| v.media_settled(&app.doc));
			if settled && !busy && !app.doc.frame_callbacks_pending() {
				return;
			}
			std::thread::sleep(Duration::from_millis(5));
		}
		panic!("ArchiveView did not settle within timeout");
	}

	#[test]
	fn tree_builder_nests_sorts_dirs_first_computes_totals_and_filters() {
		let bytes = sample_zip();
		let archive = Archive::open_zip(&bytes, Limits::DEFAULT).unwrap();
		let tree =
			ArchiveTree::build(archive.format().label(), archive.entries(), bytes.len() as u64, None);

		assert_eq!(tree.format_label, "ZIP");
		assert_eq!(tree.file_count, 5);
		assert_eq!(tree.dir_count, 3); // assets, src, src/nested

		// Directories are sorted before files, then case-insensitively by name.
		let root_names: Vec<&str> = tree.roots.iter().map(|n| n.name.as_str()).collect();
		assert_eq!(root_names, vec!["assets", "src", "a_top.txt", "z_readme.md"]);
		assert_eq!(tree.roots[0].kind, EntryKind::Directory);
		assert_eq!(tree.roots[1].kind, EntryKind::Directory);
		assert_eq!(tree.roots[2].kind, EntryKind::File);

		// Nested folder inside `src` sorts before `main.rs`.
		let src = &tree.roots[1];
		let src_names: Vec<&str> = src.children.iter().map(|n| n.name.as_str()).collect();
		assert_eq!(src_names, vec!["nested", "main.rs"]);
		assert_eq!(src.file_count, 2);
		assert_eq!(src.children[0].children[0].path, "src/nested/util.rs");

		// Totals and compression savings ratio.
		let expected_uncompressed = 8 + (21 * 64) + 30 + 4 + 3;
		assert_eq!(tree.total_size, expected_uncompressed as u64);
		let compressed = tree.total_compressed.expect("zip tracks compressed size");
		assert!(compressed < tree.total_size);
		let pct = tree.savings_percent().expect("non-zero uncompressed");
		assert!(pct > 50 && pct <= 100, "unexpected savings: {pct}%");

		// Expanding folders reveals children; collapsed folders hide them.
		let mut expanded = HashSet::default();
		let collapsed_rows: Vec<&str> = tree
			.visible_rows(&expanded, "")
			.into_iter()
			.map(|r| r.node.path.as_str())
			.collect();
		assert_eq!(collapsed_rows, vec!["assets", "src", "a_top.txt", "z_readme.md"]);

		expanded.insert(String::from("src"));
		let open_src: Vec<(&str, usize)> = tree
			.visible_rows(&expanded, "")
			.into_iter()
			.map(|r| (r.node.path.as_str(), r.depth))
			.collect();
		assert_eq!(open_src, vec![
			("assets", 0),
			("src", 0),
			("src/nested", 1),
			("src/main.rs", 1),
			("a_top.txt", 0),
			("z_readme.md", 0),
		]);

		// Filtering auto-expands ancestor folders and matches case-insensitively.
		let filtered: Vec<&str> = tree
			.visible_rows(&HashSet::default(), "UTIL")
			.into_iter()
			.map(|r| r.node.path.as_str())
			.collect();
		assert_eq!(filtered, vec!["src", "src/nested", "src/nested/util.rs"]);
	}

	#[test]
	fn savings_and_entry_method_formatting() {
		assert_eq!(savings_percent(0, 0), None);
		assert_eq!(savings_percent(100, 100), Some(0));
		assert_eq!(savings_percent(100, 120), Some(0));
		assert_eq!(savings_percent(1000, 250), Some(75));
		assert_eq!(format_entry_method(1000, Some(250), Some("Deflate")), "75% · Deflate");
		assert_eq!(format_entry_method(100, Some(100), Some("Stored")), "Stored");
		assert_eq!(format_entry_method(0, Some(0), Some("Stored")), "Stored");
	}

	#[test]
	fn opening_entry_extracts_bytes_and_calls_open_attachment() {
		let mut app = mount_archive("bundle.zip", sample_zip());
		let archive_handle = {
			let file = app.file.view(&app.doc).expect("file");
			assert!(file.media_settled(&app.doc));
			let summary = file.summary(&app.doc);
			assert!(summary.contains("ZIP"));
			assert!(summary.contains("5 files"));
			file.archive().expect("archive handle")
		};
		archive_handle.with(&mut app.doc, |ui, archive| {
			archive.open_entry(ui, "src/nested/util.rs", "util.rs");
		});
		settle(&mut app);

		let attachments = app.attachments.borrow();
		assert_eq!(attachments.len(), 1);
		let (name, payload) = &attachments[0];
		assert_eq!(name, "util.rs");
		assert_eq!(payload.as_ref(), b"pub fn answer() -> u32 { 42 }\n");
	}

	#[cfg(native)]
	#[test]
	fn hiding_cancels_inflight_listing_and_member_transfer() {
		struct Paused {
			started: flume::Sender<()>,
			resume:  flume::Receiver<()>,
			stopped: flume::Sender<bool>,
		}
		impl Paused {
			fn transfer(&self, canceled: &dyn Fn() -> bool) {
				self.started.send(()).unwrap();
				self.resume.recv_timeout(Duration::from_secs(3)).unwrap();
				self.stopped.send(canceled()).unwrap();
			}
		}
		impl ArchiveSource for Paused {
			fn list(
				&self,
				_: Option<&str>,
				canceled: &dyn Fn() -> bool,
			) -> Result<ArchiveTree, ArchiveFailure> {
				self.transfer(canceled);
				let bytes = sample_zip();
				let zip = Archive::open_zip(&bytes, Limits::DEFAULT).unwrap();
				Ok(ArchiveTree::build("ZIP", zip.entries(), bytes.len() as u64, None))
			}

			fn extract(
				&self,
				_: &str,
				_: Option<&str>,
				canceled: &dyn Fn() -> bool,
			) -> Result<Arc<[u8]>, ArchiveFailure> {
				self.transfer(canceled);
				Ok(Arc::from(&b"LOGO"[..]))
			}
		}
		let (started, start) = flume::bounded(1);
		let (resume, run) = flume::bounded(1);
		let (stopped, stop) = flume::bounded(1);
		let source: Arc<dyn ArchiveSource> = Arc::new(Paused { started, resume: run, stopped });
		let mut app = mount_archive("local.zip", sample_zip());
		let handle = app.file.view(&app.doc).unwrap().archive().unwrap();
		let timeout = Duration::from_secs(3);
		for cancel in [true, false] {
			handle.with(&mut app.doc, |ui, view| view.show_source(ui, &source, "remote.zip"));
			start.recv_timeout(timeout).unwrap();
			if cancel {
				handle.with(&mut app.doc, |ui, view| view.hide(ui));
			}
			resume.send(()).unwrap();
			assert_eq!(stop.recv_timeout(timeout).unwrap(), cancel);
			settle(&mut app);
		}
		assert_eq!(handle.get(&app.doc).unwrap().tree().unwrap().file_count, 5);
		handle.with(&mut app.doc, |ui, view| view.open_entry(ui, "assets/logo.txt", "logo.txt"));
		start.recv_timeout(timeout).unwrap();
		handle.with(&mut app.doc, |ui, view| view.hide(ui));
		resume.send(()).unwrap();
		assert!(stop.recv_timeout(timeout).unwrap());
		settle(&mut app);
		assert!(app.attachments.borrow().is_empty());
	}

	#[test]
	fn source_switch_discards_pending_member_and_password() {
		struct Protected;
		impl ArchiveSource for Protected {
			fn list(
				&self,
				password: Option<&str>,
				_: &dyn Fn() -> bool,
			) -> Result<ArchiveTree, ArchiveFailure> {
				if password != Some("pass") {
					return Err(ArchiveFailure::PasswordRequired(None));
				}
				let data = sample_zip();
				let archive = Archive::open_zip(&data, Limits::DEFAULT).unwrap();
				Ok(ArchiveTree::build("ZIP", archive.entries(), data.len() as u64, None))
			}

			fn extract(
				&self,
				path: &str,
				password: Option<&str>,
				_: &dyn Fn() -> bool,
			) -> Result<Arc<[u8]>, ArchiveFailure> {
				let data = sample_zip();
				let archive = Archive::open_zip(&data, Limits::DEFAULT).unwrap();
				let bytes = archive
					.read_with_password(path, Limits::DEFAULT, password)
					.map_err(|err| classify_error(err, password.is_some()))?;
				Ok(Arc::from(bytes.as_ref()))
			}
		}

		let mut app = mount_archive("file.zip", sample_zip());
		let handle = app.file.view(&app.doc).unwrap().archive().unwrap();
		let first: Arc<dyn ArchiveSource> = Arc::new(Protected);
		let next: Arc<dyn ArchiveSource> = Arc::new(Protected);
		handle.with(&mut app.doc, |ui, view| view.show_source(ui, &first, "file.zip"));
		settle(&mut app);
		assert!(handle.get(&app.doc).unwrap().password_prompt_visible());
		handle.with(&mut app.doc, |ui, view| view.submit_password(ui, "pass".into()));
		settle(&mut app);
		handle.with(&mut app.doc, |ui, view| {
			view.show_source(ui, &first, "file.zip");
			assert_eq!(view.tree().unwrap().file_count, 5);
			view.open_entry(ui, "assets/logo.txt", "logo.txt");
		});
		settle(&mut app);
		assert_eq!(app.attachments.borrow()[0].1.as_ref(), b"LOGO");
		handle.with(&mut app.doc, |ui, view| {
			view.open_entry(ui, "a_top.txt", "a_top.txt");
			view.show_source(ui, &next, "file.zip");
		});
		settle(&mut app);
		assert_eq!(app.attachments.borrow().len(), 1);
		assert!(handle.get(&app.doc).unwrap().password_prompt_visible());
	}

	#[test]
	fn encrypted_entry_surfaces_password_prompt() {
		let encrypted_zip = Builder::new()
			.entry(b"secret.txt", b"classified", Method::Stored, 1)
			.finish(b"");
		let mut app = mount_archive("locked.zip", encrypted_zip);
		let archive_handle = app
			.file
			.view(&app.doc)
			.expect("file")
			.archive()
			.expect("archive handle");
		archive_handle.with(&mut app.doc, |ui, archive| {
			assert!(!archive.password_prompt_visible());
			archive.open_entry(ui, "secret.txt", "secret.txt");
		});
		settle(&mut app);

		let archive_handle = app
			.file
			.view(&app.doc)
			.expect("file")
			.archive()
			.expect("archive handle");
		let archive = archive_handle.get(&app.doc).expect("archive view");
		assert!(archive.password_prompt_visible());
		assert!(app.attachments.borrow().is_empty());
	}
}
