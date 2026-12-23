//! Vim modal editing integration for [`CodeView`].
//!
//! Hooks [`stencil_vim::VimState`] into `CodeView`, intercepts key events
//! before default editing commands when Vim mode is enabled, drives a slim
//! floating bottom glass command bar (`:` / `/` / `?`) inside the view,
//! switches the caret shape per Vim mode (block / bar / underline), and
//! exposes live mode/pending/macro status in [`CodeView::facts`].

use stencil_kit::caret::CaretShape;
use stencil_textbuf::{EditKind, Transaction, search::Query};
use stencil_ui::{Key, KeyPress, Keymap, NodeId, Tag, ui};
use stencil_vim::{
	CaretKind, CommentTokens, ExCommand, HostAction, KeyStroke, PageMotion, ScrollCmd, SearchDir,
	VimContext, VimKey, VimMode, VimMods, VimOption, VimState, VimStatus, motion,
};

use crate::{
	CodeAction, CodePolicy, CodeView, Document, WrapMode, comments, eol_str, host,
	paged::{Landing, PageTarget},
	settings::LineNumberMode,
};

/// Floating bottom glass command bar (`:` / `/` / `?` and status messages).
struct VimBar {
	root:   NodeId,
	prompt: NodeId,
	text:   NodeId,
	msg:    NodeId,
}

/// A motion awaiting a host result. Only original-file coordinates survive a
/// window replacement; Vim's ordinary marks and selections use local bytes.
struct VimPage {
	motion: PageMotion,
	anchor: Option<u64>,
}

/// Per-view Vim controller stored on [`CodeView`].
pub(crate) struct VimController {
	/// Whether Vim modal editing is active on this view.
	pub(crate) enabled: bool,
	/// Pure Vim state machine.
	pub(crate) state:   VimState,
	/// Slim bottom glass command bar, mounted lazily when Vim is enabled.
	bar:                Option<VimBar>,
	page:               Option<VimPage>,
}

impl Default for VimController {
	fn default() -> Self {
		Self { enabled: false, state: VimState::new(), bar: None, page: None }
	}
}

impl CodeView {
	/// Enables or disables Vim modal editing on this view.
	pub fn set_vim_mode(&mut self, ui: &mut stencil_ui::Document, on: bool) {
		if self.vim.enabled == on {
			return;
		}
		self.vim.enabled = on;
		self.vim.state.reset_to_normal();
		self.cancel_vim_page();
		if on {
			self.ensure_vim_bar(ui);
		} else {
			self.vim.state.set_relative_numbers(false);
			if let Some(bar) = &self.vim.bar {
				ui.remove_class(bar.root, "on");
			}
		}
		self.sync_vim_chrome(ui);
	}

	/// Whether Vim modal editing is enabled.
	#[must_use]
	pub const fn vim_mode(&self) -> bool {
		self.vim.enabled
	}

	/// Current Vim status snapshot, or `None` when Vim mode is off.
	#[must_use]
	pub fn vim_status(&self) -> Option<VimStatus> {
		self.vim.enabled.then(|| self.vim.state.status())
	}

	/// Whether normal text insertion (`BeforeInput`) should flow to the buffer.
	///
	/// True when Vim mode is off, or when Vim is in `Insert` or `Replace` mode.
	#[must_use]
	pub const fn vim_allows_text_input(&self) -> bool {
		!self.vim.enabled || matches!(self.vim.state.mode(), VimMode::Insert | VimMode::Replace)
	}

	/// Effective caret shape: Vim mode overrides the host shape when active
	/// (block in Normal/Visual, bar in Insert, underline in
	/// Replace/OperatorPending).
	#[must_use]
	pub const fn effective_cursor_shape(&self) -> Option<CaretShape> {
		if self.vim.enabled {
			Some(match self.vim.state.caret_kind() {
				CaretKind::Block => CaretShape::Block,
				CaretKind::Bar => CaretShape::Bar,
				CaretKind::Underline => CaretShape::Underline,
			})
		} else {
			self.carets.cursor.shape
		}
	}

	/// Mounts the slim bottom glass command bar inside the view if not mounted
	/// yet.
	fn ensure_vim_bar(&mut self, ui: &mut stencil_ui::Document) {
		if self.vim.bar.is_some() {
			return;
		}
		let (mut prompt, mut text, mut msg) =
			(NodeId::default(), NodeId::default(), NodeId::default());
		let bar_root = ui.create(Tag::Div);
		ui.append(self.nodes.root, bar_root);
		ui!(patch ui, bar_root =>
			<div class="ed-vimbar" role="status" aria-live="polite">
				<span ref={&mut prompt} class="ed-vim-prompt"/>
				<span ref={&mut text} class="ed-vim-text"/>
				<span ref={&mut msg} class="ed-vim-msg"/>
			</div>
		);
		self.vim.bar = Some(VimBar { root: bar_root, prompt, text, msg });
	}

	/// The line-number mode the gutter shows: Vim's `relativenumber` overlays
	/// [`LineNumberMode::Hybrid`] while Vim mode is enabled, else the view's
	/// configured [`LineNumberMode`].
	pub(crate) const fn effective_line_numbers(&self) -> LineNumberMode {
		if self.vim.enabled && self.vim.state.relative_numbers() {
			LineNumberMode::Hybrid
		} else {
			self.text.line_numbers
		}
	}

	/// Syncs caret shape, overwrite mode, relative line numbers, and the command
	/// bar.
	pub(crate) fn sync_vim_chrome(&mut self, ui: &mut stencil_ui::Document) {
		let shape = self.effective_cursor_shape();
		let mode = self.effective_line_numbers();
		self.carets.overwrite = self.vim.enabled && self.vim.state.mode() == VimMode::Replace;
		{
			let mut frame = self.rows.frame.borrow_mut();
			let changed = frame.shape != shape || frame.line_numbers != mode;
			frame.shape = shape;
			frame.line_numbers = mode;
			if changed {
				ui.mark_paint(self.nodes.text);
			}
		}
		if self.vim.enabled {
			self.ensure_vim_bar(ui);
			if let Some(bar) = &self.vim.bar {
				let status = self.vim.state.status();
				if let Some((prompt, input)) = status.cmdline {
					ui.add_class(bar.root, "on");
					ui.remove_class(bar.root, "err");
					ui.set_text(bar.prompt, &prompt.prefix().to_string());
					ui.set_text(bar.text, &input);
					ui.set_text(bar.msg, "");
				} else if let Some(msg) = status.message {
					ui.add_class(bar.root, "on");
					ui.toggle_class(bar.root, "err", status.is_error);
					ui.set_text(bar.prompt, "");
					ui.set_text(bar.text, "");
					ui.set_text(bar.msg, &msg);
				} else if let Some(rec) = status.recording {
					ui.add_class(bar.root, "on");
					ui.remove_class(bar.root, "err");
					ui.set_text(bar.prompt, "");
					ui.set_text(bar.text, "");
					ui.set_text(bar.msg, &format!("recording @{rec}"));
				} else {
					ui.remove_class(bar.root, "on");
					ui.remove_class(bar.root, "err");
					ui.set_text(bar.prompt, "");
					ui.set_text(bar.text, "");
					ui.set_text(bar.msg, "");
				}
			}
		}
		let now = ui.now;
		ui.wake_at(now);
	}

	/// Builds a [`VimContext`] snapshot from the view and document.
	pub(crate) fn vim_context(&self, doc: &Document, clipboard: Option<String>) -> VimContext {
		let grammar = doc.meta.grammar();
		let (line_cmt, block_cmt) = comments(&grammar);
		let comments = CommentTokens {
			line:  line_cmt.map(str::to_owned),
			block: block_cmt.map(|(a, b)| (a.to_owned(), b.to_owned())),
		};
		let row_h = self.row_h().max(1.0);
		let visible_lines = (f64::from(self.text.size[1]) / row_h).floor().max(1.0) as usize;
		VimContext {
			indent_unit: crate::document::indent_unit(doc.meta.indent).to_owned(),
			eol: eol_str(doc.meta.stored.newline).to_owned(),
			comments,
			first_line: self.scroll.anchor.line,
			visible_lines,
			clipboard,
			paged: self.pages.is_some(),
		}
	}

	fn request_vim_page(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		motion: PageMotion,
		repeat: bool,
	) {
		// A burst of `n` keys on a slow link advances from each result,
		// rather than restarting every search at the original cursor.
		if repeat
			&& let PageMotion::Search { dir, count } = motion
			&& let Some(VimPage { motion: PageMotion::Search { dir: pending, count: left }, .. }) =
				&mut self.vim.page
			&& *pending == dir
		{
			*left = left.saturating_add(count);
			return;
		}
		let visual = self.vim.state.visual_span();
		let anchor = visual.map(|(a, _)| self.absolute_byte(doc, a));
		self.vim.page = Some(VimPage { motion, anchor });
		match motion {
			PageMotion::Line(line) => {
				self.pages.as_mut().expect("paged document").target = Some(match line {
					None => PageTarget::LastLine,
					Some(1) => PageTarget::Jump(0),
					Some(n) => PageTarget::Goto((n - 1) as u64, 0),
				});
			},
			PageMotion::Search { dir, .. } => {
				let at = visual.map_or(self.primary_head(), |(_, head)| head);
				self.request_vim_match(ui, doc, dir, at);
			},
		}
	}

	fn request_vim_match(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		dir: SearchDir,
		at: usize,
	) {
		let search = self.vim.state.search();
		let query = Query {
			pattern: search.pattern.clone(),
			case:    true,
			word:    search.whole_word,
			regex:   !search.whole_word,
			within:  None,
		};
		if !self.paged_find(ui, doc, query, dir == SearchDir::Backward, at) {
			self.vim_page_not_found(ui);
		}
	}

	/// Ordinary Find and Go To requests supersede any unfinished Vim motion.
	pub(crate) fn cancel_vim_page(&mut self) {
		self.vim.page = None;
	}

	pub(crate) fn vim_page_not_found(&mut self, ui: &mut stencil_ui::Document) {
		if let Some(VimPage { motion: PageMotion::Search { .. }, .. }) = self.vim.page.take() {
			self.vim.state.search_not_found();
			self.sync_vim_chrome(ui);
		}
	}

	/// Vim lands on a line's first non-blank or the start of a match, not
	/// on the raw EOF byte or the ordinary Find bar's selected range.
	pub(crate) fn vim_page_landed(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		landing: Landing,
		at: usize,
	) {
		if landing == Landing::Scroll {
			return;
		}
		let Some(mut page) = self.vim.page.take() else {
			return;
		};
		let head = match (landing, &mut page.motion) {
			(Landing::Jump, PageMotion::Line(None)) => at,
			(Landing::Jump, PageMotion::Line(Some(_))) => {
				motion::first_non_blank(&doc.text, doc.text.byte_to_line(at))
			},
			(Landing::Find, PageMotion::Search { dir, count }) => {
				if *count > 1 {
					*count -= 1;
					let dir = *dir;
					self.vim.page = Some(page);
					self.request_vim_match(ui, doc, dir, at);
					return;
				}
				at
			},
			_ => return,
		};
		let anchor = page.anchor.map(|a| self.local_byte(doc, a));
		let sels = self.vim.state.land_motion(&doc.text, head, anchor);
		self.set_selections(ui, doc, sels);
	}

	/// Applies a Vim viewport scroll directive (`zz`, `zt`, `zb`, `⌃D`, `⌃U`,
	/// `⌃F`, `⌃B`).
	pub(crate) fn apply_vim_scroll(
		&mut self,
		ui: &mut stencil_ui::Document,
		doc: &Document,
		cmd: ScrollCmd,
	) {
		let head = self.sels.primary().head;
		let (_, row, _) = self.text.map.point(&doc.text, head);
		let h = self.row_h();
		let view_h = f64::from(self.text.size[1]);
		let target = match cmd {
			ScrollCmd::Center => (row as f64 + 0.5).mul_add(h, -view_h * 0.5),
			ScrollCmd::Top => (row as f64) * h,
			ScrollCmd::Bottom => ((row + 1) as f64).mul_add(h, -view_h),
			ScrollCmd::Lines(delta) => f64::from(delta).mul_add(h, self.offset()),
		};
		self.clear_wheel();
		self.set_offset(target);
		self.layout(ui, doc);
	}
}

/// Converts a `stencil-ui` [`KeyPress`] into a [`KeyStroke`] for `stencil-vim`.
///
/// Returns `None` for host-level Command/Super chords so app shortcuts (`⌘S`,
/// `⌘P`, `⌘C`, `⌘V`, `⌘W`, ...) pass straight through to the host.
#[must_use]
pub const fn key_press_to_vim(press: &KeyPress) -> Option<KeyStroke> {
	// Ignore Command on Apple and Super/Win on PC.
	let (ctrl, super_held) = match Keymap::HOST {
		Keymap::Apple => (press.mods.secondary, press.mods.primary),
		Keymap::Pc => (press.mods.primary, press.mods.secondary),
	};
	if super_held {
		return None;
	}
	let mods = VimMods { ctrl, alt: press.mods.alt, shift: press.mods.shift };
	let key = match press.key {
		// Window key events fold ASCII letters for shortcut matching. Vim
		// distinguishes e.g. `i` from `I`; punctuation is already shifted.
		Key::Char(c) if mods.shift => VimKey::Char(c.to_ascii_uppercase()),
		Key::Char(c) => VimKey::Char(c),
		Key::Space => VimKey::Char(' '),
		Key::Enter => VimKey::Enter,
		Key::Escape => VimKey::Escape,
		Key::Backspace => VimKey::Backspace,
		Key::Delete => VimKey::Delete,
		Key::Tab => {
			if press.mods.shift {
				VimKey::BackTab
			} else {
				VimKey::Tab
			}
		},
		Key::Left => VimKey::Left,
		Key::Right => VimKey::Right,
		Key::Up => VimKey::Up,
		Key::Down => VimKey::Down,
		Key::Home => VimKey::Home,
		Key::End => VimKey::End,
		Key::PageUp => VimKey::PageUp,
		Key::PageDown => VimKey::PageDown,
		Key::F(_) | Key::Other(_) => return None,
	};
	Some(KeyStroke { key, mods })
}

/// Whether the code view at `root` is in a Vim mode that has no command for
/// `press` and would only keep it from the text ([`VimState::swallows`]), so
/// the app may run its own ([`CodePolicy::keeps`]).
#[must_use]
pub fn swallows(ui: &stencil_ui::Document, root: NodeId, press: &KeyPress) -> bool {
	key_press_to_vim(press).is_some_and(|stroke| {
		ui.state::<host::CodeNode>(root)
			.is_some_and(|node| node.view.vim.enabled && node.view.vim.state.swallows(stroke))
	})
}

/// Handles a `KeyDown` event through Vim when Vim mode is enabled on the code
/// view.
///
/// Returns `true` if Vim consumed the key event (preventing default
/// chords/typing).
pub(crate) fn handle_keydown(
	ui: &mut stencil_ui::Document,
	root: NodeId,
	press: &KeyPress,
) -> bool {
	let Some(stroke) = key_press_to_vim(press) else {
		return false;
	};
	let clipboard = ui
		.context::<CodePolicy>(root)
		.and_then(|p| p.clipboard_text.as_ref())
		.and_then(|f| f(ui, root));

	enum Post {
		None,
		Moved,
		Edited(Transaction),
		Refused,
		Undo(usize),
		Redo(usize),
		JumpBack,
		JumpForward,
	}

	let mut ex_cmd: Option<ExCommand> = None;
	let mut jump_from: Option<usize> = None;
	let mut post = Post::None;
	let mut handled = false;

	host::lend(ui, root, |ui, view, doc| {
		if !view.vim.enabled {
			return;
		}
		// While in Insert/Replace mode, let non-cancel keys flow to BeforeInput,
		// recording special keys (Enter, Backspace, Tab) for dot-repeat & macros.
		if matches!(view.vim.state.mode(), VimMode::Insert | VimMode::Replace) && !stroke.is_cancel()
		{
			if matches!(stroke.key, VimKey::Backspace | VimKey::Enter | VimKey::Tab) {
				view.vim.state.record_insert_special(stroke.key);
			}
			return;
		}

		view.catch_up(doc);
		if stroke.is_cancel()
			&& matches!(view.vim.page, Some(VimPage { motion: PageMotion::Search { .. }, .. }))
		{
			view.cancel_vim_page();
			view.pages.as_mut().expect("paged document").target = Some(PageTarget::Cancel);
		}
		let ctx = view.vim_context(doc, clipboard);
		let before_sels = view.sels.clone();
		let out = view
			.vim
			.state
			.handle_key(stroke, &doc.text, &before_sels, &ctx);
		handled = out.handled;
		if !handled {
			return;
		}

		if let Some(clip) = out.clipboard {
			ui.copy(clip);
		}
		jump_from = out.jump_from;

		if out.needs_edit && doc.read_only() {
			post = Post::Refused;
		} else if let Some(changes) = out.changes {
			let after = out.sels.unwrap_or_else(|| before_sels.mapped(&changes));
			let tx = Transaction {
				changes,
				before: before_sels,
				after,
				kind: EditKind::Other,
				at_ms: ui.now,
			};
			view.apply(ui, doc, &tx);
			post = Post::Edited(tx);
		} else if let Some(sels) = out.sels {
			view.set_selections(ui, doc, sels);
			post = Post::Moved;
		}

		if let Some(scroll) = out.scroll {
			view.apply_vim_scroll(ui, doc, scroll);
		}

		if let Some(ex) = out.ex {
			match ex {
				ExCommand::SetOption(VimOption::Wrap(on)) => {
					view.set_wrap(
						ui,
						doc,
						if on {
							WrapMode::Whitespace
						} else {
							WrapMode::Never
						},
					);
				},
				ExCommand::SetOption(VimOption::Number(on)) => {
					view.set_line_numbers(ui, on);
				},
				ExCommand::SetOption(VimOption::RelativeNumber(_)) => {},
				ExCommand::NoHlSearch => {
					if view.pages.is_some() {
						view.mark_matches(ui, doc, None, None);
					}
					ui.mark_paint(view.nodes.text);
				},
				other => {
					ex_cmd = Some(other);
				},
			}
		}

		if let Some(act) = out.action {
			post = match act {
				HostAction::Undo(n) => Post::Undo(n),
				HostAction::Redo(n) => Post::Redo(n),
				HostAction::JumpBack => Post::JumpBack,
				HostAction::JumpForward => Post::JumpForward,
				HostAction::Page(motion) => {
					view.request_vim_page(
						ui,
						doc,
						motion,
						matches!(stroke.plain_char(), Some('n' | 'N')),
					);
					Post::None
				},
			};
		}

		view.sync_vim_chrome(ui);
	});

	if !handled {
		return false;
	}

	if let Some(from) = jump_from {
		ui.emit(root, CodeAction::JumpRecord(from));
	}
	match post {
		Post::None | Post::Moved => {
			// Mode badge, pending keys, or selection may have changed.
			ui.emit(root, CodeAction::SelectionChanged);
		},
		Post::Edited(tx) => {
			ui.emit(root, CodeAction::Edited(tx));
			ui.emit(root, CodeAction::SelectionChanged);
		},
		Post::Refused => {
			ui.emit(root, CodeAction::Refused);
		},
		Post::Undo(n) => {
			for _ in 0..n {
				crate::input::run_chord(ui, root, crate::keys::Chord::Undo);
			}
		},
		Post::Redo(n) => {
			for _ in 0..n {
				crate::input::run_chord(ui, root, crate::keys::Chord::Redo);
			}
		},
		Post::JumpBack => {
			if let Some(jump_nav) = ui
				.context::<CodePolicy>(root)
				.and_then(|p| p.jump_nav.clone())
			{
				jump_nav(ui, root, false);
			}
		},
		Post::JumpForward => {
			if let Some(jump_nav) = ui
				.context::<CodePolicy>(root)
				.and_then(|p| p.jump_nav.clone())
			{
				jump_nav(ui, root, true);
			}
		},
	}
	if let Some(cmd) = ex_cmd {
		ui.emit(root, CodeAction::VimEx(cmd));
	}
	true
}

#[cfg(test)]
mod tests {
	use std::{cell::RefCell, rc::Rc};

	use stencil_textbuf::Rope;
	use stencil_thread::Wake;
	use stencil_ui::{Document as Ui, Key, KeyPress, Modifiers};

	use crate::{
		CodeHandle, Document, FileMeta, Kind, Layout,
		paged::{Landing, PageTarget, TextPage},
	};

	fn page(offset: u64, text: &str, focus: std::ops::Range<usize>) -> TextPage {
		TextPage {
			offset,
			size: 1_000_000,
			text: Rope::from(text),
			first_line: None,
			first_column: 0,
			utf16: false,
			focus,
		}
	}

	fn mounted() -> (Ui, CodeHandle) {
		let mut ui = Ui::new();
		stencil_kit::install(&mut ui, &[&stencil_theme_geist::GEIST]);
		stencil_kit::add_sheets(&mut ui, &[stencil_highlight::SHEET, crate::SHEET]);
		<stencil_highlight::Highlight as stencil_ui::Plugin>::register();
		ui.set_viewport(400.0, 200.0, 1.0);
		let mut meta = FileMeta::new("log", Kind::Code, 1_000_000, Default::default(), false);
		meta.read_only = Some("log".into());
		let doc = Document::new(Rope::default(), meta, &Wake::new(|| {}));
		let body = ui.body();
		let code = CodeHandle::mount(&mut ui, body, Rc::new(RefCell::new(doc)), Layout::Block);
		ui.update(0.0);
		code.tick(&mut ui, 0.0, true);
		code.with(&mut ui, |ui, view, doc| {
			view.set_vim_mode(ui, true);
			view.begin_pages(ui, 1_000_000);
			view.install_page(ui, doc, Landing::Jump, page(90_000, "βeta\nhere\n", 0..0));
		});
		(ui, code)
	}

	fn keys(ui: &mut Ui, code: CodeHandle, keys: &str) -> PageTarget {
		for c in keys.chars() {
			let key = if c == '\n' { Key::Enter } else { Key::Char(c) };
			let press = KeyPress::new(key, Modifiers::default());
			assert!(super::handle_keydown(ui, code.root(), &press));
		}
		code
			.with(ui, |_, view, _| view.take_page_target())
			.flatten()
			.expect("global destination")
	}

	#[test]
	fn paged_vim_reveals_the_requested_line_and_restores_visual_mode() {
		let (mut ui, code) = mounted();
		assert!(matches!(keys(&mut ui, code, "G"), PageTarget::LastLine));
		code.with(&mut ui, |ui, view, doc| {
			view.install_page(ui, doc, Landing::Jump, page(999_992, "x\n  tail", 4..4));
			assert_eq!(view.primary_head(), 4);
		});
		assert!(matches!(keys(&mut ui, code, "310000gg"), PageTarget::Goto(309_999, 0)));
		assert!(matches!(keys(&mut ui, code, "vgg"), PageTarget::Jump(0)));
		code.with(&mut ui, |ui, view, doc| {
			view.install_page(ui, doc, Landing::Jump, page(0, "  top\nmore", 0..0));
			assert_eq!(view.selections().primary().range(), 2..10);
		});
	}

	#[test]
	fn paged_vim_g_lands_on_the_resolved_last_record_even_before_the_tail_window() {
		let (mut ui, code) = mounted();
		assert!(matches!(keys(&mut ui, code, "G"), PageTarget::LastLine));
		code.with(&mut ui, |ui, view, doc| {
			view.install_page(ui, doc, Landing::Jump, page(0, "   beginning", 3..3));
			assert_eq!(view.absolute_byte(doc, view.primary_head()), 3);
		});
	}
	#[test]
	fn paged_vim_queues_repeats_during_a_read_and_esc_cancels_them() {
		let (mut ui, code) = mounted();
		assert!(matches!(keys(&mut ui, code, "?word\nnn"), PageTarget::Find { back: true, .. }));
		code.with(&mut ui, |ui, view, doc| {
			view.install_page(ui, doc, Landing::Find, page(76_000, "a word", 2..6));
			assert!(matches!(
				view.take_page_target(),
				Some(PageTarget::Find { from: 76_002, back: true, .. })
			));
		});
		let esc = KeyPress::new(Key::Escape, Modifiers::default());
		assert!(super::handle_keydown(&mut ui, code.root(), &esc));
		code.with(&mut ui, |ui, view, doc| {
			assert!(matches!(view.take_page_target(), Some(PageTarget::Cancel)));
			view.page_not_found(ui, doc);
			assert!(!view.vim_status().unwrap().is_error);
		});
	}

	#[test]
	fn paged_vim_repeats_from_the_remote_match_and_reports_only_real_misses() {
		let (mut ui, code) = mounted();
		let PageTarget::Find { query, from, back } = keys(&mut ui, code, "/ERR.1\n") else {
			panic!("expected find");
		};
		assert_eq!(from, 90_002);
		assert!(!back);
		assert_eq!(query.pattern, "ERR.1");
		assert!(query.regex && query.case && !query.word && query.within.is_none());
		code.with(&mut ui, |ui, view, doc| {
			view.install_page(ui, doc, Landing::Find, page(800_000, "x ERR01", 2..7));
			assert_eq!(view.primary_head(), 2);
		});
		assert!(matches!(keys(&mut ui, code, "2N"), PageTarget::Find {
			from: 800_002,
			back: true,
			..
		}));
		code.with(&mut ui, |ui, view, doc| {
			view.install_page(ui, doc, Landing::Find, page(540_000, "ERR91", 0..5));
			assert!(matches!(
				view.take_page_target(),
				Some(PageTarget::Find { from: 540_000, back: true, .. })
			));
			view.install_page(ui, doc, Landing::Find, page(190_000, " ERR31", 1..6));
			assert_eq!(view.primary_head(), 1);
		});
		assert!(matches!(keys(&mut ui, code, "n"), PageTarget::Find {
			from: 190_002,
			back: false,
			..
		}));
		code.with(&mut ui, |ui, view, doc| {
			assert!(!view.vim_status().unwrap().is_error);
			view.page_not_found(ui, doc);
			let status = view.vim_status().unwrap();
			assert!(status.is_error);
			assert!(status.message.unwrap().contains("ERR.1"));
		});
	}
}
