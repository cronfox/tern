//! A CSV file on the phone: the file page shows it as a table
//! (`stencil_editor::table`, the file view's Table mode under a finger)
//! instead of the desktop's SQLite block, and a tapped row opens here as a
//! record sheet at the Medium detent: one labelled field per column, the
//! row's first text value as its title, `row 2 of 3` under it, ↑ ↓ in the
//! header's lead stepping through the table's rows as shown (a cross-fade,
//! a selection tap). A field writes its value back as it loses the
//! keyboard, and every field as the sheet steps or closes: one undoable
//! edit of the file's text each, quoted as needed
//! (`stencil_editor::table::set_field`).

use std::{cell::RefCell, rc::Rc};

use stencil_code::Mode;
use stencil_kit::motion::{Keyframe, OUT, timing};
use stencil_ui::{Document, NodeId, RetainedComponent, Tag, anim::Fill, css::Property as P, ui};
use tern_icons::Icon;

use crate::{
	session::Pane,
	view::{
		Tern,
		phone_sheet::{self, Detent, Spec},
		touch::{self, Haptic},
	},
};

/// The cross-fade as ↑ ↓ step rows (ms).
const STEP_MS: f64 = 200.0;

/// Whether this file offers a text table, using the bound document (never
/// a client-side read of a path on another host).
pub(super) fn offers_table(doc: &super::Doc) -> bool {
	if doc.paged_text() {
		return false;
	}
	let Some(format) = stencil_filetype::FileType::from_path(&doc.file.path)
		.filter(|ty| ty.is_text())
		.and_then(stencil_db::format::for_type)
	else {
		return false;
	};
	if !format.requires_content_check() {
		return true;
	}
	doc.text.as_ref().is_some_and(|text| {
		let text = text.borrow();
		let end = text
			.text
			.floor_char(text.text.len().min(stencil_filetype::HEAD_BYTES));
		format.matches_content(text.text.text(0..end).as_bytes())
	})
}

/// Shows file block `id` (a CSV or TSV file) as its table: the phone's
/// Table mode, which its kind does not list (the desktop puts a SQLite
/// block in its place instead).
pub(super) fn table_mode(app: &mut Tern, id: u64) {
	if app.files.doc_of_block(id).is_some_and(offers_table) {
		show_table_mode(app, id);
		app.render();
	}
}

pub(super) fn show_table_mode(app: &mut Tern, id: u64) {
	if let Some(block) = app.session.pane_mut(id).and_then(Pane::file_mut)
		&& block.mode != Mode::Table
	{
		tracing::debug!(id, "file shown as its phone table");
		block.mode = Mode::Table;
	}
}

/// Off the phone no file block shows the phone's table: back to its text
/// (the desktop's Table is the SQLite block, which the mode control
/// offers).
pub(super) fn leave_tables(app: &mut Tern) {
	let ids: Vec<u64> = app.files.blocks.iter().map(|b| b.id).collect();
	for id in ids {
		if let Some(block) = app.session.pane_mut(id).and_then(Pane::file_mut)
			&& block.mode == Mode::Table
		{
			block.mode = Mode::Text;
		}
	}
}

/// Live draft values of the open record sheet (pure data, kept in sync
/// across field edits, step changes, and close teardown).
struct RecordDraft {
	record: usize,
	values: Vec<String>,
}

/// What the sheet reads of record `record` of block `id`'s table: the
/// columns' names, its values, where it shows among the rows and of how
/// many.
struct RecordData {
	/// The columns' names.
	names:  Vec<String>,
	/// Its values, one per column.
	values: Vec<String>,
	/// Its place among the rows shown (0-based), if it shows.
	at:     Option<usize>,
	/// How many rows show.
	of:     usize,
}

/// Reads record `record` of block `id`'s table.
fn record_data(app: &Tern, id: u64, record: usize) -> Option<RecordData> {
	let t = super::file_handle(app, id)?
		.view(&app.ui)?
		.table()?
		.get(&app.ui)?;
	let r = t.record(record)?;
	let names = t.columns();
	let values = (0..names.len()).map(|c| r.value(c).to_owned()).collect();
	Some(RecordData {
		names,
		values,
		at: t.shown().iter().position(|&s| s == record),
		of: t.shown().len(),
	})
}

/// Whether file block `id`'s document is read-only.
fn is_read_only(app: &Tern, id: u64) -> bool {
	app.files
		.doc_of_block(id)
		.and_then(|d| d.text.as_ref())
		.is_none_or(|t| t.borrow().read_only())
}

/// Inputs to [`RecordSteps`].
#[derive(Clone, Copy, PartialEq, Eq)]
struct StepsProps {
	first: bool,
	last:  bool,
}

/// Computed end-of-table flags for [`RecordSteps`].
fn steps_props(at: Option<usize>, of: usize) -> StepsProps {
	StepsProps { first: at.is_none_or(|a| a == 0), last: at.is_none_or(|a| a + 1 >= of) }
}

/// Action emitted by [`RecordSteps`] (`true` = next row, `false` = previous).
#[derive(Clone, Copy)]
struct StepAction(bool);

/// Retained ↑ / ↓ step controls in the record sheet header's lead slot.
struct RecordSteps;

impl RetainedComponent for RecordSteps {
	type Action = std::convert::Infallible;
	type Props<'a> = StepsProps;
	type State = StepsProps;

	fn mount(doc: &mut Document, parent: NodeId, props: StepsProps) -> (NodeId, StepsProps) {
		let root = doc.create(Tag::Span);
		doc.append(parent, root);
		(root, props)
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut StepsProps, props: StepsProps) {
		*state = props;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut StepsProps) {
		let StepsProps { first, last } = *state;
		ui!(patch doc, root =>
			<span class="fo-rec-steps" memo={(first, last)}>
				<button class="fo-rec-step tp-press tp-btn" type="button"
					disabled={first.then_some(true)}
					aria-label={stencil_i18n::tr!("files_carly.file_record.previous_row")}
					on:click={StepAction(false)}><i:chev-up/></button>
				<button class="fo-rec-step tp-press tp-btn" type="button"
					disabled={last.then_some(true)}
					aria-label={stencil_i18n::tr!("files_carly.file_record.next_row")}
					on:click={StepAction(true)}><i:chev/></button>
			</span>
		);
	}
}

/// State and props for [`RecordFields`].
struct FieldsState {
	record:    usize,
	names:     Vec<String>,
	values:    Vec<String>,
	read_only: bool,
}

/// Actions emitted by [`RecordFields`].
#[derive(Clone)]
enum FieldAction {
	Edit(usize, String),
	Commit(usize),
}

/// Retained column field list attached to the record sheet's page.
struct RecordFields;

impl RetainedComponent for RecordFields {
	type Action = FieldAction;
	type Props<'a> = FieldsState;
	type State = FieldsState;

	fn mount(doc: &mut Document, parent: NodeId, props: FieldsState) -> (NodeId, FieldsState) {
		let root = doc.create(Tag::Div);
		doc.append(parent, root);
		(root, props)
	}

	fn patch(_doc: &mut Document, _root: NodeId, state: &mut FieldsState, props: FieldsState) {
		*state = props;
	}

	fn render(doc: &mut Document, root: NodeId, state: &mut FieldsState) {
		let record_key = state.record as u64;
		let read_only = state.read_only;
		ui!(patch doc, root =>
			<div>
				for (c, (name, value)) in state.names.iter().zip(&state.values).enumerate(), key = c {
					<label class="fo-field">
						<span class="fo-field-l">{name.as_str()}</span>
						<textarea class="fo-field-in" rows="1" spellcheck="false"
							readonly={read_only.then_some(true)}
							aria-label={name.clone()}
							value:sync={(record_key, value.as_str())}
							on:input={move |doc, ev| {
								let text = doc.input_value(ev.target).to_owned();
								doc.emit(ev.current, FieldAction::Edit(c, text));
							}}
							on:blur={FieldAction::Commit(c)}/>
					</label>
				}
			</div>
		);
	}

	fn action(
		_doc: &mut Document,
		_root: NodeId,
		state: &mut FieldsState,
		action: &FieldAction,
	) -> bool {
		if let FieldAction::Edit(col, text) = action
			&& let Some(slot) = state.values.get_mut(*col)
		{
			*slot = text.clone();
		}
		false
	}
}

/// The sheet's title for `values`: the first that is text, not a number;
/// else the first value; else `New row`.
fn title(values: &[String]) -> String {
	let filled = || values.iter().map(|v| v.trim()).filter(|v| !v.is_empty());
	filled()
		.find(|v| v.parse::<f64>().is_err())
		.or_else(|| filled().next())
		.map_or_else(
			|| stencil_i18n::tr!("files_carly.file_record.new_row").into_owned(),
			|v| v.lines().next().unwrap_or(v).to_owned(),
		)
}

/// The line under the title.
fn sub(at: Option<usize>, of: usize) -> String {
	at.map_or_else(
		|| stencil_i18n::tr!("files_carly.file_record.of_rows", of = of),
		|at| stencil_i18n::tr!("files_carly.file_record.row_row_of_total", row = at + 1, total = of),
	)
}

/// Opens record `record` of file block `id`'s table as the record sheet
/// (`EditorAction::Record`: a tapped row, or the `+`'s new one).
pub(super) fn open(app: &mut Tern, id: u64, record: usize) {
	let Some(s) = record_data(app, id, record) else {
		return;
	};
	let read_only = is_read_only(app, id);
	touch::haptic(app, Haptic::Light);
	let draft = Rc::new(RefCell::new(RecordDraft { record, values: s.values.clone() }));
	let last = Rc::clone(&draft);
	let spec = Spec::new(title(&s.values))
		.sub(sub(s.at, s.of))
		.at(Detent::Medium)
		.class("fo-rec")
		.skins(&[super::PHONE_TABLE])
		.on_close(move |app: &mut Tern| {
			commit(app, id, &last, None);
			closed(app, id);
		});
	phone_sheet::open(app, spec, move |app, parts| {
		let steps = app
			.ui
			.mount_component::<RecordSteps>(parts.lead, steps_props(s.at, s.of));
		let page = parts.page;
		app.ui.attach_component::<RecordFields>(page, FieldsState {
			record,
			names: s.names,
			values: s.values,
			read_only,
		});
		let draft_act = Rc::clone(&draft);
		app.ui.on_action::<FieldAction>(page, move |doc, action| {
			let action = action.clone();
			let draft_act = Rc::clone(&draft_act);
			crate::view::defer(doc, move |app| match action {
				FieldAction::Edit(col, text) => {
					if let Some(slot) = draft_act.borrow_mut().values.get_mut(col) {
						*slot = text;
					}
				},
				FieldAction::Commit(col) => commit(app, id, &draft_act, Some(col)),
			});
			true
		});
		app.ui
			.on_action::<StepAction>(steps, move |doc, &StepAction(down)| {
				let draft = Rc::clone(&draft);
				crate::view::defer(doc, move |app| {
					step(app, id, &draft, steps, page, down);
				});
				true
			});
	});
}

/// Writes field `col` back (every field for `None`) into the file.
fn commit(app: &mut Tern, id: u64, draft: &Rc<RefCell<RecordDraft>>, col: Option<usize>) {
	let (record, values) = {
		let d = draft.borrow();
		(d.record, d.values.clone())
	};
	if let Some(handle) = super::file_handle(app, id) {
		for (c, value) in values.into_iter().enumerate() {
			if col.is_some_and(|col| col != c) {
				continue;
			}
			stencil_editor::table::set_field(&mut app.ui, handle.root(), record, c, &value);
		}
	}
	// The table reads the edited text.
	app.render();
}

/// ↑ (`down` false) or ↓: the fields write back, then show the row above
/// or below as the table shows them.
fn step(
	app: &mut Tern,
	id: u64,
	draft: &Rc<RefCell<RecordDraft>>,
	steps: NodeId,
	page: NodeId,
	down: bool,
) {
	commit(app, id, draft, None);
	let record = draft.borrow().record;
	let Some(next) = super::file_handle(app, id)
		.and_then(|h| h.view(&app.ui))
		.and_then(|v| v.table())
		.and_then(|t| t.get(&app.ui))
		.and_then(|t| {
			let shown = t.shown();
			let at = shown.iter().position(|&r| r == record)?;
			let to = if down { at + 1 } else { at.checked_sub(1)? };
			shown.get(to).copied()
		})
	else {
		return;
	};
	let Some(s) = record_data(app, id, next) else {
		return;
	};
	tracing::debug!(id, from = record, to = next, "record stepped");
	*draft.borrow_mut() = RecordDraft { record: next, values: s.values.clone() };
	let read_only = is_read_only(app, id);
	app.ui
		.patch_component::<RecordSteps>(steps, steps_props(s.at, s.of));
	app.ui.patch_component::<RecordFields>(page, FieldsState {
		record: next,
		names: s.names,
		values: s.values.clone(),
		read_only,
	});
	phone_sheet::retitle(app, title(&s.values), Some(sub(s.at, s.of)));
	let keys =
		vec![Keyframe::new().set(P::Opacity, 0.0_f32), Keyframe::new().set(P::Opacity, 1.0_f32)];
	app.ui.animate(page, keys, timing(STEP_MS, OUT, Fill::None));
	if let Some(t) = super::file_handle(app, id)
		.and_then(|h| h.view(&app.ui))
		.and_then(|v| v.table())
	{
		t.with(&mut app.ui, |ui, t| t.set_open(ui, Some(next)));
	}
	touch::haptic(app, Haptic::Selection);
}

/// The sheet closed (its fields wrote back): the row's mark goes.
fn closed(app: &mut Tern, id: u64) {
	if let Some(t) = super::file_handle(app, id)
		.and_then(|h| h.view(&app.ui))
		.and_then(|v| v.table())
	{
		t.with(&mut app.ui, |ui, t| t.set_open(ui, None));
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn titles_take_the_first_text_value() {
		let v = |s: &[&str]| s.iter().map(|&x| x.to_owned()).collect::<Vec<_>>();
		assert_eq!(title(&v(&["1", "Ada Lovelace", "London"])), "Ada Lovelace");
		assert_eq!(title(&v(&["1", "2"])), "1");
		assert_eq!(title(&v(&["", ""])), "New row");
		assert_eq!(title(&v(&["Analyst, poet\nand engineer"])), "Analyst, poet");
		assert_eq!(sub(Some(0), 3), "row 1 of 3");
	}
}
