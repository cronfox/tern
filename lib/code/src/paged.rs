//! The code view over a moving window of a read-only file. The rope, layout
//! and selection are UTF-8 and window-local. Only source positions cross the
//! reader boundary, in original bytes (including any BOM).

use std::ops::Range;

use stencil_textbuf::{Rope, Selection, Selections, search::Query};
use stencil_ui::Document as Ui;

use crate::{CodeView, Document, cells, find};

/// A byte destination; `Jump(u64::MAX)` seeks EOF at read time.
#[derive(Clone, Debug)]
pub enum PageTarget {
	/// Reveal the requested byte.
	Jump(u64),
	/// Recenter the window without moving the visible content.
	Scroll(u64),
	/// Zero-based line and character column.
	Goto(u64, u32),
	/// Vim G: the first non-blank of the actual final record, not EOF.
	LastLine,
	/// Find in the whole file, wrapping once.
	Find {
		/// Pattern, flags and optional absolute selection scope.
		query: Query,
		/// Byte to start from.
		from:  u64,
		/// Search backwards.
		back:  bool,
	},
	/// The query was cleared or dismissed.
	Cancel,
}

/// How a returned page should be placed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Landing {
	/// Reveal the requested byte.
	Jump,
	/// Keep the same text in the same screen position.
	Scroll,
	/// Select the match and avoid covering it with the find bar.
	Find,
}

/// A bounded display window returned by the reader.
#[derive(Default)]
pub struct TextPage {
	/// File byte offset of the first displayed character.
	pub offset:       u64,
	/// File length at read time, including the BOM.
	pub size:         u64,
	/// Original file uses two bytes per UTF-16 unit.
	pub utf16:        bool,
	/// Zero-based number of the first line when already known.
	pub first_line:   Option<u64>,
	/// Display cells preceding this fragment of its first line.
	pub first_column: u64,
	/// The requested caret or match in decoded, window-local bytes.
	pub focus:        Range<usize>,
	/// Only this window's text.
	pub text:         Rope,
}

/// Coordinate conversion needs no per-character table: the rope already
/// indexes UTF-16. An odd final byte occupies one replacement character.
#[derive(Clone, Copy, Default)]
struct Span {
	offset: u64,
	size:   u64,
	utf16:  bool,
}

impl Span {
	fn raw(self, text: &Rope, at: usize) -> u64 {
		let n = if self.utf16 {
			text.byte_to_utf16(at) * 2
		} else {
			at
		};
		self.offset.saturating_add(n as u64).min(self.size)
	}

	fn local(self, text: &Rope, at: u64) -> usize {
		let n = at.saturating_sub(self.offset) as usize;
		if self.utf16 {
			if at >= self.size {
				text.len()
			} else {
				text.utf16_to_byte(n / 2)
			}
		} else {
			text.floor_char(n.min(text.len()))
		}
	}

	fn end(self, text: &Rope) -> u64 {
		self.raw(text, text.len())
	}

	fn first(self) -> bool {
		self.offset <= 3
	}
}

impl TextPage {
	fn span(&self) -> Span {
		Span { offset: self.offset, size: self.size, utf16: self.utf16 }
	}

	/// The displayed range in original bytes.
	pub fn bytes(&self) -> Range<u64> {
		self.offset..self.span().end(&self.text)
	}

	/// Clamped position in the decoded text.
	pub fn local(&self, at: u64) -> usize {
		self.span().local(&self.text, at)
	}
}

/// One window, never an index proportional to the size of the file.
#[derive(Default)]
pub(crate) struct Window {
	span:                Span,
	pub(crate) line:     Option<u64>,
	column:              u64,
	/// Local display column immediately before the first tab. After that
	/// tab, local and physical columns advance by the same amounts.
	first_tab:           Option<u32>,
	pub(crate) target:   Option<PageTarget>,
	pub(crate) query:    Option<Query>,
	pub(crate) relative: Option<(String, usize)>,
	/// Physical line and display width of the widest row of this window.
	pub(crate) widest:   (usize, u32),
	last_top:            Option<usize>,
	/// Travel that could not move the local scroll position (for example,
	/// only sixteen 4 KiB records in a forty-row viewport).
	edge:                Option<bool>,
	/// Absolute anchor while extending a selection outside this window.
	extend:              Option<u64>,
	selection:           Option<(Selection, u64)>,
	copy:                Option<Range<u64>>,
}

impl Window {
	/// A new target supersedes movement still waiting for a page.
	pub(crate) fn clear_motion(&mut self) {
		self.relative = None;
		self.extend = None;
		self.edge = None;
	}

	pub(crate) fn measure(&mut self, text: &Rope, tab: u32) {
		self.first_tab = None;
		self.widest = text
			.lines_at(0)
			.enumerate()
			.map(|(i, (_, s))| {
				if i == 0
					&& let Some(at) = s.find('\t')
				{
					self.first_tab = Some(cells::col_from(&s, (0, 0), at, tab));
				}
				let width = if s.is_ascii() && !s.as_bytes().contains(&b'\t') {
					s.len() as u32
				} else {
					cells::col_from(&s, (0, 0), s.len(), tab)
				};
				(i, width)
			})
			.max_by_key(|&(_, width)| width)
			.unwrap_or_default();
	}

	pub(crate) fn size(&self) -> u64 {
		self.span.size
	}
}

impl CodeView {
	/// Route subsequent navigation through the owner's page reader.
	pub fn begin_pages(&mut self, ui: &mut Ui, size: u64) {
		self.pages = Some(Box::new(Window {
			span: Span { size, ..Default::default() },
			line: Some(0),
			..Default::default()
		}));
		self.search.find.read_only(ui);
	}

	/// A command queued in the code view but not yet handed to its reader.
	pub fn page_pending(&self) -> bool {
		self
			.pages
			.as_ref()
			.is_some_and(|p| p.target.is_some() || p.copy.is_some() || p.relative.is_some())
	}

	/// Last explicit destination since the last frame.
	pub fn take_page_target(&mut self) -> Option<PageTarget> {
		self.pages.as_mut()?.target.take()
	}

	pub(crate) fn absolute_byte(&self, doc: &Document, at: usize) -> u64 {
		self
			.pages
			.as_ref()
			.map_or(at as u64, |p| p.span.raw(&doc.text, at))
	}

	pub(crate) fn local_byte(&self, doc: &Document, at: u64) -> usize {
		self
			.pages
			.as_ref()
			.map_or(at as usize, |p| p.span.local(&doc.text, at))
	}

	pub(crate) fn absolute_line(&self, local: usize) -> usize {
		self
			.pages
			.as_ref()
			.and_then(|p| p.line)
			.map_or(local, |line| local.saturating_add(line as usize))
	}

	pub(crate) fn absolute_column(&self, line: usize, col: u32) -> u32 {
		if line != 0 {
			return col;
		}
		let Some(page) = &self.pages else {
			return col;
		};
		// The first tab aligns the fragment to the physical line's next
		// stop. It can be shorter or longer than the local rope's first tab.
		let mut origin = page.column;
		if let Some(before) = page.first_tab.filter(|&before| col > before) {
			let tab = u64::from(self.tab_width());
			let before = u64::from(before);
			origin = ((origin + before) / tab - before / tab) * tab;
		}
		origin
			.saturating_add(u64::from(col))
			.min(u64::from(u32::MAX)) as u32
	}

	/// An ordinary explicit request supersedes any deferred relative or Vim
	/// jump.
	pub fn page_navigation(&mut self) {
		self.cancel_vim_page();
		if let Some(page) = &mut self.pages {
			page.clear_motion();
		}
	}

	/// The document edges are local motions whenever the destination is
	/// present, preserving the normal Shift-extend and multi-caret semantics.
	pub(crate) fn document_edge(&mut self, doc: &Document, end: bool, extend: bool) -> bool {
		let Some(page) = &self.pages else {
			return false;
		};
		let local = if end {
			page.span.end(&doc.text) == page.span.size
		} else {
			page.span.first()
		};
		let anchor = self.page_selection(doc).anchor as u64;
		self.page_navigation();
		if local {
			return false;
		}
		let page = self.pages.as_mut().unwrap();
		page.extend = extend.then_some(anchor);
		page.target = Some(PageTarget::Jump(if end { u64::MAX } else { 0 }));
		true
	}

	/// Absolute selection including any hidden anchor beyond the window.
	pub fn page_selection(&self, doc: &Document) -> Selection {
		let sel = self.sels.primary();
		let anchor = self
			.pages
			.as_ref()
			.and_then(|p| p.selection)
			.filter(|(local, _)| local.anchor == sel.anchor && !sel.is_empty())
			.map_or_else(|| self.absolute_byte(doc, sel.anchor), |(_, raw)| raw);
		Selection { anchor: anchor as usize, head: self.absolute_byte(doc, sel.head) as usize, ..sel }
	}

	pub(crate) fn defer_page_copy(&mut self, doc: &Document) -> bool {
		let Some(page) = &self.pages else {
			return false;
		};
		let range = self.page_selection(doc).range();
		if range.is_empty()
			|| (range.start as u64 >= page.span.offset && range.end as u64 <= page.span.end(&doc.text))
		{
			return false;
		}
		self.pages.as_mut().unwrap().copy = Some(range.start as u64..range.end as u64);
		true
	}

	/// A selection spanning more than the displayed window needs a reader.
	pub fn take_page_copy(&mut self) -> Option<Range<u64>> {
		self.pages.as_mut()?.copy.take()
	}

	/// A byte at the viewport's left edge and its row's y. Horizontal travel
	/// into a huge record uses that row instead of a short header.
	fn page_anchor(&mut self, doc: &Document) -> (usize, f32) {
		let mut row = self.anchor_row();
		if self.scroll.x > 0.0
			&& let Some(page) = &self.pages
		{
			let long = self.text.map.row_of(page.widest.0);
			if long >= row && ((long - row) as f64) * self.row_h() < f64::from(self.text.size[1]) {
				row = long;
			}
		}
		let col = self
			.font
			.metrics
			.map_or(0.0, |m| self.scroll.x / f64::from(m.w));
		let y = (row as f64).mul_add(self.row_h(), -self.offset());
		(self.text.map.hit(&doc.text, row, col), y as f32)
	}

	/// The position to preserve while reading a replacement window.
	pub fn viewport_byte(&mut self, doc: &Document) -> u64 {
		let (at, _) = self.page_anchor(doc);
		self.absolute_byte(doc, at)
	}

	/// An explicit push past a page edge may advance beyond the old top.
	/// But if the reader scrolled back, never clamp that new position away.
	pub fn accept_scroll(&mut self, doc: &Document, requested_at: u64, next: &TextPage) -> bool {
		// A pending relative jump is tied to this exact window's origin.
		// Discard even an overlapping refill rather than rebase the input
		// against a different line while the old count is still in flight.
		if self.waiting_for_origin() {
			return false;
		}
		let current = self.viewport_byte(doc);
		current == requested_at || next.bytes().contains(&current)
	}

	/// A reader at the tail follows a growing log. Seek to the *current*
	/// EOF, not the byte count at the time the watch event was published.
	pub fn refresh_target(&mut self, doc: &Document, size: u64) -> PageTarget {
		let at = self.viewport_byte(doc);
		let span = self.pages.as_ref().unwrap().span;
		let end = span.end(&doc.text);
		let tail = end == span.size
			&& self.sels.primary().is_empty()
			&& self.offset() + f64::from(self.text.size[1])
				>= self.text.map.rows() as f64 * self.row_h() - 1.0
			&& (doc.text.len_lines() > 1 || self.scroll.x + 1.0 >= self.max_x(doc));
		if at >= size || (tail && size > span.size) {
			PageTarget::Jump(u64::MAX)
		} else {
			// Refresh the same window. Centering on its top visible byte
			// drops the lower half when a single record fills the first
			// half, clamping a visible caret or match to the wrong line.
			PageTarget::Scroll(span.offset.midpoint(end))
		}
	}

	pub(crate) fn page_travel(&mut self, dy: f64) {
		if self.pages.is_none() || dy == 0.0 {
			return;
		}
		let at_edge = if dy > 0.0 {
			self.offset() >= self.max_offset() - 0.1
		} else {
			self.offset() <= 0.1
		};
		self.pages.as_mut().unwrap().edge = at_edge.then_some(dy > 0.0);
	}

	pub(crate) fn page_motion(&mut self, doc: &Document, down: bool) {
		if self.pages.is_none() {
			return;
		}
		let (_, row, _) = self.caret_point(doc);
		if (down && row + 1 >= self.text.map.rows()) || (!down && row == 0) {
			self.pages.as_mut().unwrap().edge = Some(down);
		}
	}

	/// Refill from visible edges and travel, even if the entire window fits
	/// and the local offset cannot move. Keep overlap around a moving top.
	pub fn refill_target(&mut self, doc: &Document) -> Option<PageTarget> {
		let span = self.pages.as_ref()?.span;
		if doc.text.is_empty() || !self.laid_out() {
			return None;
		}
		let end = span.end(&doc.text);
		let (at, _) = self.page_anchor(doc);
		let top = span.raw(&doc.text, at);
		let bottom = self.offset() + f64::from(self.text.size[1]);
		let near_end = bottom + self.row_h() * 2.0 >= self.text.map.rows() as f64 * self.row_h();
		let page = self.pages.as_mut()?;
		let last = page.last_top.replace(at);
		let edge = page.edge.take();
		if edge == Some(true) && end < span.size {
			return Some(PageTarget::Scroll(end));
		}
		if edge == Some(false) && !span.first() {
			return Some(PageTarget::Scroll(span.offset));
		}
		let previous = last?;
		let quarter = (end - span.offset) / 4;
		if (at < previous && !span.first() && top - span.offset < quarter)
			|| (at > previous
				&& end < span.size
				&& (end - top < quarter || (near_end && top - span.offset > quarter * 2)))
		{
			return Some(PageTarget::Scroll(top));
		}
		None
	}

	/// Reuse an already indexed position only within a single immutable
	/// source generation. Infer origins from complete overlap, not file size.
	pub fn overlapping_origin(&mut self, doc: &Document, next: &TextPage) -> Option<(u64, u64)> {
		let previous = self.pages.as_ref()?;
		let first = previous.line?;
		if doc.text.is_empty() || next.utf16 != previous.span.utf16 {
			return None;
		}
		if next.offset >= previous.span.offset {
			if next.offset > previous.span.end(&doc.text) {
				return None;
			}
			let local = previous.span.local(&doc.text, next.offset);
			let line = doc.text.byte_to_line(local);
			let col = self
				.text
				.map
				.col(&doc.text, line, local - doc.text.line_to_byte(line));
			Some((first + line as u64, u64::from(self.absolute_column(line, col))))
		} else if next.bytes().contains(&previous.span.offset) {
			let local = next.local(previous.span.offset);
			let lines = next.text.byte_to_line(local);
			if next.first_column == 0 {
				return Some((first.checked_sub(lines as u64)?, 0));
			}
			// If both begin inside a giant line the previous prefix minus
			// this overlap gives the clipped column. Otherwise only the host
			// knows whether our first line began before this window.
			if lines != 0 {
				return None;
			}
			let prefix = next.text.text(0..local);
			// A preceding tab destroys the phase needed to invert its width.
			if prefix.contains('\t') {
				return None;
			}
			let cells = cells::col_from(&prefix, (0, 0), local, self.tab_width());
			Some((first, previous.column.checked_sub(u64::from(cells))?))
		} else {
			None
		}
	}

	/// A relative jump must resolve against the position that was shown,
	/// even if a watch delivered a new generation in the meantime.
	pub fn waiting_for_origin(&self) -> bool {
		self.pages.as_ref().is_some_and(|p| p.relative.is_some())
	}

	/// The host indexed a distant origin. Resume any relative goto against
	/// the absolute line the command was entered on.
	pub fn set_page_origin(&mut self, ui: &mut Ui, origin: Option<(u64, u64)>) {
		let page = self.pages.as_mut().unwrap();
		page.line = origin.map(|p| p.0);
		page.column = origin.map_or(0, |p| p.1);
		if let Some((line, _)) = origin
			&& let Some((input, local)) = page.relative.take()
			&& let Some((target, col)) =
				find::parse_goto(&input, (line as usize).saturating_add(local).saturating_add(1))
		{
			page.target = Some(PageTarget::Goto(
				target.saturating_sub(1) as u64,
				col.unwrap_or(1).saturating_sub(1),
			));
		}
		self.set_first_number(ui, origin.map(|(n, _)| (n as usize).saturating_add(1)));
	}

	/// Replace only the read-only window; rebase selections and the viewport
	/// from their current positions, not their positions when I/O started.
	pub fn install_page(
		&mut self,
		ui: &mut Ui,
		doc: &mut Document,
		landing: Landing,
		next: TextPage,
	) {
		let old = self.pages.as_ref().unwrap().span;
		let (anchor, y) = self.page_anchor(doc);
		let top = next.local(old.raw(&doc.text, anchor));
		let absolute = self.page_selection(doc);
		if landing == Landing::Scroll {
			let map = |i| next.local(old.raw(&doc.text, i));
			let rebase = |s: Selection| Selection { head: map(s.head), anchor: map(s.anchor), ..s };
			self.sels.transform(rebase);
			if let Some(drag) = &mut self.input.drag {
				drag.origin = rebase(drag.origin);
			}
		}
		let tab = self.tab_width();
		let page = self.pages.as_mut().unwrap();
		page.span = next.span();
		page.measure(&next.text, tab);
		page.edge = None;
		let extend = page.extend.take();
		page.selection = (landing == Landing::Scroll && !absolute.is_empty())
			.then(|| (self.sels.primary(), absolute.anchor as u64));
		self.set_page_origin(ui, next.first_line.map(|line| (line, next.first_column)));
		let focus = next.focus;
		let at = focus.start;
		doc.meta.size = next.size;
		doc.reset(next.text);
		self.catch_up(doc);
		self.rebase_page_find(doc, (landing == Landing::Find).then_some(focus.clone()));
		match landing {
			Landing::Scroll => {
				let (_, _, col) = self.text.map.point(&doc.text, top);
				if let Some(m) = self.font.metrics {
					self.scroll.x = f64::from(col) * f64::from(m.w);
				}
				self.place(ui, doc, top, y);
			},
			Landing::Find => {
				self.set_selections(ui, doc, Selections::single(Selection::new(at, focus.end)));
				self.avoid_bar(ui, doc);
			},
			Landing::Jump => {
				if let Some(raw) = extend {
					let sel = Selection::new(self.local_byte(doc, raw), at);
					self.set_selections(ui, doc, Selections::single(sel));
					self.pages.as_mut().unwrap().selection = Some((sel, raw));
				} else {
					self.goto_byte(ui, doc, at);
				}
			},
		}
		self.vim_page_landed(ui, doc, landing, at);
		let (at, _) = self.page_anchor(doc);
		self.pages.as_mut().unwrap().last_top = Some(at);
	}

	/// No hit in either search interval.
	pub fn page_not_found(&mut self, ui: &mut Ui, doc: &Document) {
		self.search.find.not_found();
		self.vim_page_not_found(ui);
		self.layout(ui, doc);
	}

	/// Estimate vertical density from the current window for the global rail.
	pub(crate) fn rail_extent(&self, doc: &Document) -> (f64, f64) {
		let Some(page) = &self.pages else {
			return (self.total(), self.offset());
		};
		let span = page.span;
		let n = span.end(&doc.text) - span.offset;
		if n == 0 || (span.first() && span.end(&doc.text) == span.size) {
			return (self.total(), self.offset());
		}
		let view = f64::from(self.text.size[1]);
		let total = self.total().max(view) * span.size as f64 / n as f64;
		let local = self.offset() / self.max_offset().max(1.0);
		let progress = (span.offset as f64 + n as f64 * local) / span.size as f64;
		(total, (total - view) * progress)
	}
}
