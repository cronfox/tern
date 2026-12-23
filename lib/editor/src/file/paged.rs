//! The host owns the full text. Only the current read-only window enters a
//! code document, never the app's editable replica. Dropping a receiver
//! invalidates any outstanding result and cancels subsequent scan slices.

use std::{cell::RefCell, io, ops::Range, rc::Rc, sync::Arc};

pub use stencil_code::paged::{PageTarget, TextPage};
use stencil_code::{FileMeta, paged::Landing};

use super::{chrome::CardContent, *};

/// Blocking operations on a single immutable reader generation. The editor
/// calls `read` and `line` only on workers, never on the window thread.
pub trait TextSource: Send + Sync + 'static {
	/// File length known from the open or watch event (no I/O).
	fn size(&self) -> u64;

	/// Locate and read one window. No result means the search had no hit.
	///
	/// # Errors
	/// The reader failed, or `canceled` stopped a multi-part scan.
	fn read(
		&self,
		target: &PageTarget,
		tab: u32,
		canceled: &dyn Fn() -> bool,
	) -> io::Result<Option<TextPage>>;

	/// Absolute line and display column at the original byte `offset`,
	/// computed independently after a distant window has painted.
	///
	/// # Errors
	/// The reader failed or was canceled.
	fn line(&self, offset: u64, tab: u32, canceled: &dyn Fn() -> bool) -> io::Result<(u64, u64)>;
}

type Job<T> = flume::Receiver<io::Result<T>>;

fn background<T: Send + 'static>(
	wake: Wake,
	run: impl FnOnce(&dyn Fn() -> bool) -> io::Result<T> + Send + 'static,
) -> io::Result<Job<T>> {
	#[cfg(native)]
	{
		let (tx, rx) = flume::bounded(1);
		stencil_thread::blocking::run(stencil_thread::Qos::User, move || {
			if !tx.is_disconnected() {
				let result = run(&|| tx.is_disconnected());
				if tx.send(result).is_ok() {
					wake.wake();
				}
			}
		})?;
		Ok(rx)
	}
	#[cfg(wasm)]
	{
		let _ = (wake, run);
		Err(io::ErrorKind::Unsupported.into())
	}
}

struct Read {
	/// An append while a user jump is pending must not turn the jump into
	/// a tail-follow request just because the destination is near EOF.
	explicit: bool,
	tab:      u32,
	source:   Arc<dyn TextSource>,
	landing:  Landing,
	viewport: Option<u64>,
	job:      Job<Option<TextPage>>,
}

pub(super) struct Paged {
	/// A watch updates only `source`. It cannot displace an in-flight user
	/// destination. Once installed, `shown` differing from `source` schedules
	/// one refresh around the newly visible text.
	source:         Arc<dyn TextSource>,
	shown:          Option<Arc<dyn TextSource>>,
	pub(super) doc: Rc<RefCell<Document>>,
	/// Width used for remote column calculations and the origin to
	/// recompute if the user changes tab stops while a line is clipped.
	tab:            u32,
	origin:         Option<u64>,
	read:           Option<Read>,
	line:           Option<Job<(u64, u64)>>,
	copy:           Option<Job<String>>,
	failed:         bool,
}

/// Copy a selection spanning windows without growing the document. Share
/// the same maximum explicit transfer as the paged hex clipboard.
fn copy(
	source: &dyn TextSource,
	range: Range<u64>,
	tab: u32,
	stop: &dyn Fn() -> bool,
) -> io::Result<String> {
	if range.end - range.start > stencil_code::limits::HEX_COPY as u64 {
		return Err(io::ErrorKind::FileTooLarge.into());
	}
	let mut out = String::new();
	let mut at = range.start;
	while at < range.end {
		let page = source
			.read(&PageTarget::Jump(at), tab, stop)?
			.ok_or(io::ErrorKind::UnexpectedEof)?;
		if !page.bytes().contains(&at) {
			return Err(io::ErrorKind::UnexpectedEof.into());
		}
		let end = page.bytes().end.min(range.end);
		out.extend(page.text.chunks_in(page.local(at)..page.local(end)));
		at = end;
	}
	Ok(out)
}

impl Paged {
	fn new(source: &Arc<dyn TextSource>, doc: Rc<RefCell<Document>>, tab: u32) -> Self {
		Self {
			tab,
			origin: None,
			source: Arc::clone(source),
			shown: None,
			doc,
			read: None,
			line: None,
			copy: None,
			failed: false,
		}
	}

	fn start(&mut self, target: PageTarget, viewport: Option<u64>, wake: &Wake) -> io::Result<()> {
		let explicit =
			matches!(target, PageTarget::Goto(..) | PageTarget::Find { .. } | PageTarget::LastLine);
		let landing = match &target {
			PageTarget::Cancel => {
				if self
					.read
					.as_ref()
					.is_some_and(|r| r.landing == Landing::Find)
				{
					self.read = None;
				}
				return Ok(());
			},
			PageTarget::Jump(_) | PageTarget::Goto(..) | PageTarget::LastLine => Landing::Jump,
			PageTarget::Scroll(_) => Landing::Scroll,
			PageTarget::Find { .. } => Landing::Find,
		};
		self.read = None;
		let source = Arc::clone(&self.source);
		let tab = self.tab;
		let job = background(wake.clone(), move |stop| source.read(&target, tab, stop))?;
		self.read =
			Some(Read { source: Arc::clone(&self.source), landing, viewport, job, explicit, tab });
		Ok(())
	}

	fn poll(
		&mut self,
		ui: &mut UiDocument,
		view: &mut CodeView,
		doc: &mut Document,
		wake: &Wake,
	) -> io::Result<bool> {
		let tab = view.tab_width();
		if let (Some(offset), Some(shown)) = (self.origin, &self.shown)
			&& (tab != self.tab || (view.waiting_for_origin() && self.line.is_none()))
		{
			let source = Arc::clone(shown);
			view.set_page_origin(ui, None);
			self.line = Some(background(wake.clone(), move |stop| source.line(offset, tab, stop))?);
		}
		self.tab = tab;
		if let Some(range) = view.take_page_copy() {
			let source = Arc::clone(&self.source);
			self.copy = Some(background(wake.clone(), move |stop| copy(&*source, range, tab, stop))?);
		}
		if let Some(result) = self.copy.as_ref().and_then(|job| job.try_recv().ok()) {
			self.copy = None;
			ui.copy(result?);
		}
		if let Some(result) = self.line.as_ref().and_then(|job| job.try_recv().ok()) {
			self.line = None;
			match result {
				Ok(origin) => {
					view.set_page_origin(ui, Some(origin));
					view.show(ui, doc);
				},
				Err(error) if view.waiting_for_origin() => {
					view.page_navigation();
					return Err(error);
				},
				Err(error) => tracing::warn!(%error, "could not count preceding log lines"),
			}
		}
		if let Some(target) = view.take_page_target() {
			let canceled = matches!(target, PageTarget::Cancel);
			self.start(target, None, wake)?;
			if !canceled {
				return Ok(false);
			}
		}
		if let Some(read) = &self.read {
			let Ok(result) = read.job.try_recv() else {
				return Ok(false);
			};
			let read = self.read.take().unwrap();
			if let Some(mut page) = result? {
				if let Some(at) = read.viewport
					&& !view.accept_scroll(doc, at, &page)
				{
					return Ok(true);
				}
				self.line = None;
				if read.tab != tab && page.first_column != 0 {
					page.first_line = None;
				}
				if page.first_line.is_none()
					&& self
						.shown
						.as_ref()
						.is_some_and(|shown| Arc::ptr_eq(shown, &read.source))
					&& let Some((line, column)) = view.overlapping_origin(doc, &page)
				{
					page.first_line = Some(line);
					page.first_column = column;
				}
				let offset = page.offset;
				self.origin = (page.first_line.is_none() || page.first_column != 0).then_some(offset);
				let current = Arc::ptr_eq(&read.source, &self.source);
				let count = page.first_line.is_none() && current;
				self.shown = Some(read.source);
				view.install_page(ui, doc, read.landing, page);
				if read.explicit && !current {
					let at = view.viewport_byte(doc);
					let selected = view.page_selection(doc).head as u64;
					self.start(PageTarget::Scroll(selected), Some(at), wake)?;
				}
				if count {
					let source = Arc::clone(&self.source);
					self.line =
						Some(background(wake.clone(), move |stop| source.line(offset, tab, stop))?);
				}
				return Ok(true);
			}
			view.page_not_found(ui, doc);
		}
		if self.failed || (self.line.is_some() && view.waiting_for_origin()) {
			return Ok(false);
		}
		// A cleared or unsuccessful search may have displaced the very
		// first page. Establish that page before waiting for scroll input.
		if self.shown.is_none() {
			self.start(PageTarget::Jump(0), None, wake)?;
		} else if self
			.shown
			.as_ref()
			.is_some_and(|shown| !Arc::ptr_eq(shown, &self.source))
		{
			let target = view.refresh_target(doc, self.source.size());
			self.start(target, Some(view.viewport_byte(doc)), wake)?;
		} else if let Some(target) = view.refill_target(doc) {
			self.start(target, Some(view.viewport_byte(doc)), wake)?;
		}
		Ok(false)
	}
}

impl FileView {
	pub(super) fn pages_settled(&self, ui: &UiDocument) -> bool {
		let Some(pages) = &self.fed.paged else {
			return true;
		};
		pages.failed
			|| (pages.read.is_none()
				&& pages.line.is_none()
				&& pages.copy.is_none()
				&& pages
					.shown
					.as_ref()
					.is_some_and(|s| Arc::ptr_eq(s, &pages.source))
				&& self
					.views
					.code
					.and_then(|code| code.view(ui))
					.is_none_or(|v| !v.page_pending()))
	}

	/// Show a paged read-only source. `goto`, when set, is a one-shot
	/// zero-based line/column. A new source denotes a fresh watch generation.
	pub fn show_text_pages(
		&mut self,
		ui: &mut UiDocument,
		source: &Arc<dyn TextSource>,
		goto: Option<(u32, u32)>,
	) {
		self.apply_chrome(ui);
		self.sync_views(ui);
		if !matches!(self.mode, Mode::Text | Mode::Source) {
			return;
		}
		let code = self.ensure_code(ui);
		let mut target = goto.map(|(line, col)| PageTarget::Goto(u64::from(line), col));
		if let Some(pages) = &mut self.fed.paged {
			if !Arc::ptr_eq(&pages.source, source) {
				pages.source = Arc::clone(source);
				if !code.view(ui).is_some_and(CodeView::waiting_for_origin) {
					pages.line = None;
				}
				pages.copy = None;
				pages.failed = false;
			}
		} else {
			let size = source.size();
			let mut meta =
				FileMeta::new(self.shown_path(), self.kind, size, Default::default(), false);
			meta.read_only = Some(
				self
					.disk
					.shown
					.as_ref()
					.and_then(|s| s.read_only.clone())
					.unwrap_or_default(),
			);
			let doc = Rc::new(RefCell::new(Document::new(Rope::default(), meta, &self.waker)));
			code.set_source(ui, doc.clone());
			code.with(ui, |ui, view, doc| {
				if let Some(prefs) = &self.prefs {
					apply_prefs(ui, view, doc, prefs, self.kind);
				}
				view.begin_pages(ui, size);
				view.show(ui, doc);
			});
			let tab = code.view(ui).expect("mounted code view").tab_width();
			self.fed.paged = Some(Paged::new(source, doc, tab));
			target.get_or_insert(PageTarget::Jump(0));
		}
		if goto.is_some() {
			code.with_view(ui, |_, view| view.page_navigation());
		}
		if let Some(target) = target
			&& let Some(pages) = &mut self.fed.paged
			&& let Err(error) = pages.start(target, None, &self.waker)
		{
			self.page_error(ui, error);
		}
	}

	fn page_error(&mut self, ui: &mut UiDocument, error: io::Error) {
		if let Some(pages) = &mut self.fed.paged {
			pages.failed = true;
		}
		let failure = Failure {
			kind:   match error.kind() {
				io::ErrorKind::NotFound => FailureKind::NotFound,
				io::ErrorKind::PermissionDenied => FailureKind::Denied,
				io::ErrorKind::NotConnected => FailureKind::Disconnected,
				_ => FailureKind::Other,
			},
			detail: error.to_string(),
		};
		self.render_card(ui, CardContent::Failed(&failure, &self.shown_path()));
	}

	pub(super) fn tick_text_pages(&mut self, ui: &mut UiDocument, now: f64, window: bool) -> bool {
		let (Some(code), Some(pages)) = (self.views.code, self.fed.paged.as_mut()) else {
			return false;
		};
		let mut more = false;
		let result = code.with(ui, |ui, view, doc| {
			more = view.tick(ui, doc, now, window);
			pages.poll(ui, view, doc, &self.waker)
		});
		match result {
			Some(Err(error)) => self.page_error(ui, error),
			Some(Ok(true)) => {
				if std::mem::take(&mut pages.failed) {
					self.render_card(ui, CardContent::Empty);
				}
				let root = self.root;
				ui.after_for(root, 0.0, move |ui| {
					ui.emit(root, EditorAction::SelectionChanged);
				});
				more = true;
			},
			_ => {},
		}
		more
	}
}

#[cfg(all(test, native))]
mod tests {
	use std::time::Duration;

	use super::*;

	/// Tiny complete log used as a source generation. Page reads exercise
	/// the real worker, landing, selection and refresh paths.
	struct Log(&'static str);

	impl TextSource for Log {
		fn size(&self) -> u64 {
			self.0.len() as u64
		}

		fn read(
			&self,
			target: &PageTarget,
			_: u32,
			_: &dyn Fn() -> bool,
		) -> io::Result<Option<TextPage>> {
			let focus = match target {
				PageTarget::Find { query, .. } => {
					let Some(i) = self.0.find(&query.pattern) else {
						return Ok(None);
					};
					i..i + query.pattern.len()
				},
				PageTarget::Goto(_, column) => *column as usize..*column as usize,
				PageTarget::Jump(u64::MAX) => self.0.len()..self.0.len(),
				_ => 0..0,
			};
			Ok(Some(TextPage {
				text: Rope::from(self.0),
				focus,
				size: self.size(),
				first_line: Some(0),
				..Default::default()
			}))
		}

		fn line(&self, _: u64, _: u32, _: &dyn Fn() -> bool) -> io::Result<(u64, u64)> {
			Ok((0, 0))
		}
	}

	#[test]
	fn append_during_search_preserves_the_destination() {
		let original: Arc<dyn TextSource> = Arc::new(Log("one two"));
		let mut ui = UiDocument::new();
		let body = ui.body();
		let mut view = CodeView::mount(&mut ui, body, CodeLayout::Block);
		let data = Rc::new(RefCell::new(Document::new(
			Rope::new(),
			FileMeta::new("log", Kind::Code, 7, Default::default(), false),
			&Wake::Noop,
		)));
		let mut pages = Paged::new(&original, data.clone(), view.tab_width());
		let mut doc = data.borrow_mut();
		view.begin_pages(&mut ui, 7);
		let (tx, rx) = flume::unbounded();
		let wake = Wake::new(move || {
			let _ = tx.send(());
		});
		view.search(&mut ui, &doc, "two", true, false);
		pages.poll(&mut ui, &mut view, &mut doc, &wake).unwrap();
		pages.source = Arc::new(Log("one two three"));
		rx.recv_timeout(Duration::from_secs(2)).unwrap();
		pages.poll(&mut ui, &mut view, &mut doc, &wake).unwrap();
		assert_eq!(doc.text.text(view.selections().primary().range()), "two");
		pages.poll(&mut ui, &mut view, &mut doc, &wake).unwrap();
		rx.recv_timeout(Duration::from_secs(2)).unwrap();
		pages.poll(&mut ui, &mut view, &mut doc, &wake).unwrap();
		assert_eq!(doc.text.to_string(), "one two three");
		assert_eq!(doc.text.text(view.selections().primary().range()), "two");
	}

	#[test]
	fn early_missed_search_still_loads_the_first_screen() {
		let original: Arc<dyn TextSource> = Arc::new(Log("head\n"));
		let mut ui = UiDocument::new();
		let body = ui.body();
		let mut view = CodeView::mount(&mut ui, body, CodeLayout::Block);
		let data = Rc::new(RefCell::new(Document::new(
			Rope::new(),
			FileMeta::new("log", Kind::Code, 5, Default::default(), false),
			&Wake::Noop,
		)));
		let mut pages = Paged::new(&original, data.clone(), view.tab_width());
		let mut doc = data.borrow_mut();
		view.begin_pages(&mut ui, 5);
		let (tx, rx) = flume::unbounded();
		let wake = Wake::new(move || {
			let _ = tx.send(());
		});
		view.search(&mut ui, &doc, "absent", true, false);
		pages.poll(&mut ui, &mut view, &mut doc, &wake).unwrap();
		for _ in 0..2 {
			rx.recv_timeout(Duration::from_secs(2)).unwrap();
			pages.poll(&mut ui, &mut view, &mut doc, &wake).unwrap();
		}
		assert_eq!(doc.text.to_string(), "head\n");
	}
	#[test]
	fn cross_page_copy_bounds_each_read_and_returns_only_the_selected_bytes() {
		struct Segments;
		impl TextSource for Segments {
			fn size(&self) -> u64 {
				14
			}

			fn read(
				&self,
				target: &PageTarget,
				_: u32,
				_: &dyn Fn() -> bool,
			) -> io::Result<Option<TextPage>> {
				let PageTarget::Jump(at) = target else {
					return Err(io::ErrorKind::InvalidInput.into());
				};
				let (offset, text) = if *at < 8 {
					(0, "one two ")
				} else {
					(4, "two three!")
				};
				Ok(Some(TextPage {
					offset,
					text: Rope::from(text),
					size: self.size(),
					..Default::default()
				}))
			}

			fn line(&self, _: u64, _: u32, _: &dyn Fn() -> bool) -> io::Result<(u64, u64)> {
				Ok((0, 0))
			}
		}
		assert_eq!(copy(&Segments, 4..13, 4, &|| false).unwrap(), "two three");
	}
	#[test]
	fn replacing_a_blocked_read_cancels_before_the_next_scan_slice() {
		let (started, ready) = flume::bounded(1);
		let (resume, wait) = flume::bounded(1);
		let (send, result) = flume::bounded(1);
		let deadline = Duration::from_secs(2);
		let old = background(Wake::Noop, move |cancel| {
			started.send(std::thread::current().id()).unwrap();
			wait.recv_timeout(deadline).unwrap();
			send.send(cancel()).unwrap();
			Ok(())
		})
		.unwrap();
		assert_ne!(ready.recv_timeout(deadline).unwrap(), std::thread::current().id());
		drop(old);
		resume.send(()).unwrap();
		assert!(result.recv_timeout(deadline).unwrap());
	}
}
