//! The scrollbar (kit's rail): its thumb, its marks (git changes, find
//! matches, occurrences), jumps to them and its fade.

use std::rc::Rc;

use stencil_kit::rail::{self, Mark, Tone};
use stencil_ui::gfx::Vec2;

use crate::{BAR_HOLD_MS, CodeView, Document, Jump, Layout, MarksKey, TICKS, git};

impl CodeView {
	/// Sizes the rail's thumb (px), and re-marks it when what its marks
	/// depend on moved ([`MarksKey`]); a scroll frame only moves the thumb.
	pub(crate) fn sync_bar(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		if self.layout == Layout::Inline {
			return;
		}
		let (total, position) = self.rail_extent(doc);
		let view = f64::from(self.text.size[1]);
		ui.toggle_class(self.nodes.bar, "has", total > view);
		// The view scrolls by itself: its root (`.ed-code`) reports its position
		// to scroll timelines as a scroll container's offset would (a phone top
		// bar's edge fades in as code scrolls under it).
		let max = (total - view).max(0.0) as f32;
		let offset = (position as f32).clamp(0.0, max);
		ui.set_timeline_scroll(self.nodes.root, Some((Vec2::new(0.0, offset), Vec2::new(0.0, max))));
		rail::set_view(ui, self.nodes.bar, view, total, position);
		if self.rail.marks_key != Some(self.marks_now(doc)) {
			self.sync_marks(ui, doc);
		}
	}

	/// What the rail's marks depend on now, besides the counts.
	fn marks_now(&self, doc: &Document) -> MarksKey {
		let line = doc
			.text
			.byte_to_line(self.sels.primary().head.min(doc.text.len()));
		MarksKey {
			version: doc.version,
			rows:    self.text.map.rows(),
			row_h:   self.row_h().to_bits(),
			change:  git::find(self.git.changes.hunks(), line),
			current: self.search.find.current().map(|r| r.start),
			diags:   self.diags.list.len(),
		}
	}

	/// Marks the rail (px): the git changes as bands, the caret's lit; then
	/// the find matches, the current one lit, else the selection's counted
	/// occurrences, as points sampled evenly to [`TICKS`].
	pub(crate) fn sync_marks(&mut self, ui: &mut stencil_ui::Document, doc: &Document) {
		if self.layout == Layout::Inline {
			return;
		}
		let key = self.marks_now(doc);
		let h = self.row_h();
		let hunks = self.git.changes.hunks();
		let n = hunks.len();
		if self.rail.change_labels.len() != n {
			self.rail.change_labels.clear();
			self.rail.change_labels.extend(
				(1..=n)
					.map(|k| Rc::from(stencil_i18n::tr!("changes.position", current = k, total = n))),
			);
		}
		self.rail.jumps.clear();
		self.rail.jumps.extend((0..n).map(Jump::Change));
		self
			.rail
			.jumps
			.extend(self.search.find.tick_starts(TICKS).map(Jump::Found));
		if self.rail.jumps.len() > n {
			// Sampling may skip the current match; it shows regardless.
			if let Some(c) = key.current
				&& !self.rail.jumps[n..].contains(&Jump::Found(c))
			{
				self.rail.jumps.push(Jump::Found(c));
			}
		} else {
			self
				.rail
				.jumps
				.extend(self.search.occur.tick_starts(TICKS).map(Jump::Occurrence));
		}
		for (i, d) in self.diags.list.iter().enumerate() {
			if matches!(d.severity, crate::Severity::Error | crate::Severity::Warning) {
				self.rail.jumps.push(Jump::Diagnostic(i));
			}
		}
		let (text, map, labels) = (&doc.text, &self.text.map, &self.rail.change_labels);
		let y = |row: u64| row as f64 * h;
		let at = |b: usize| y(map.row_of(text.byte_to_line(b.min(text.len()))));
		let marks = self.rail.jumps.iter().map(|&jump| match jump {
			Jump::Change(k) => {
				let hunk = &hunks[k];
				let top = map.row_of(hunk.new.start);
				// Through the last line's rows (a folded one: its header's
				// row); a deletion is the row it sits on.
				let end = if hunk.new.is_empty() {
					top + 1
				} else {
					let last = hunk.new.end - 1;
					let rows = if map.header_of(last).is_some() {
						1
					} else {
						map.line_rows(last)
					};
					map.row_of(last) + u64::from(rows)
				};
				let tone = match hunk.kind {
					git::Kind::Added => Tone::Added,
					git::Kind::Modified => Tone::Changed,
					git::Kind::Deleted => Tone::Deleted,
				};
				Mark::new(y(top), y(end.saturating_sub(top).max(1)), tone)
					.lit(key.change == Some(k))
					.label(Rc::clone(&labels[k]))
			},
			Jump::Found(b) => Mark::new(at(b), 0.0, Tone::Found).lit(key.current == Some(b)),
			Jump::Occurrence(b) => Mark::new(at(b), 0.0, Tone::Occurrence),
			Jump::Diagnostic(k) => {
				let d = &self.diags.list[k];
				let tone = match d.severity {
					crate::Severity::Error => Tone::Error,
					_ => Tone::Warning,
				};
				Mark::new(at(d.range.start), 0.0, tone).label(Rc::from(d.message.as_str()))
			},
		});
		rail::set_marks(ui, self.nodes.bar, marks);
		self.rail.marks_key = Some(key);
	}

	/// Glides where rail mark `i` points: a change takes the caret, centered
	/// with the goto flash as [`Self::step_change`] does; a find match or an
	/// occurrence is centered, the caret staying. True when the caret moved.
	pub(crate) fn jump(&mut self, ui: &mut stencil_ui::Document, doc: &Document, i: usize) -> bool {
		match self.rail.jumps.get(i).copied() {
			Some(Jump::Change(k)) => self.goto_change(ui, doc, k),
			Some(Jump::Found(at) | Jump::Occurrence(at)) => {
				let from = self.offset();
				self.reveal(ui, doc, at, true);
				self.glide_from(ui, doc, from, at);
				false
			},
			Some(Jump::Diagnostic(k)) => self
				.diags
				.list
				.get(k)
				.map(|d| d.range.start)
				.is_some_and(|at| self.goto_diagnostic(ui, doc, at)),
			None => false,
		}
	}

	/// Shows the scrollbar for a moment.
	pub(crate) fn show_bar(&mut self, ui: &mut stencil_ui::Document) {
		self.rail.until = ui.now + BAR_HOLD_MS;
		ui.add_class(self.nodes.bar, "on");
	}
}
