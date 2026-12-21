//! A pull request's Files changed tab: a bar (how many files and lines,
//! how many viewed, the file tree's toggle, unified or side by side), the
//! changed files as a tree beside the diff, and the diff file by file.
//!
//! The file list comes with the pull request (`pull.files`), so the tree
//! and each file's header show at once; the diff (`gh pr diff`) is split at
//! its `diff --git` headers once per answer ([`split`]) and each file's
//! hunks draw through the Markdown view's native diff ([`Patch`]). Only
//! open files mount their diff: generated files, files with more than
//! [`LARGE`] changed lines, and files past the first [`BUDGET`] drawn lines
//! start held behind a Load diff button, and a file marked Viewed folds. Inline
//! review comments count on their file's header and show as threads after
//! its diff.

use std::{collections::BTreeMap, convert::Infallible, ops::Range, rc::Rc, sync::Arc};

use stencil_hash::{HashMap, HashSet};
use stencil_i18n::tr;
use stencil_kit::{CheckAction, Checkbox};
use stencil_markdown_view::{MarkdownHandle, MarkdownView};
use stencil_ui::{Document, Event, NodeId, RetainedComponent, ScrollBlock, ui};
use tern_icons::Icon;

use super::{
	Tern,
	parts::{self, Prose, ProseProps},
};
use crate::{
	github::{Data, Fail, Query, Repo, model},
	view::git::{avatar::AuthorAvatar, fmt},
};

/// A file with more changed lines than this starts held.
const LARGE: u32 = 800;
/// Diff lines (context included) the tab draws before it holds the rest.
const BUDGET: u32 = 3_000;

/// The Files changed tab's own state.
#[derive(Default)]
pub(super) struct State {
	/// The diff as last split.
	parsed:    Option<Parsed>,
	/// The files marked viewed, by path.
	viewed:    HashSet<String>,
	/// Files folded (`true`) or opened (`false`) by hand, by path.
	folds:     HashMap<String, bool>,
	/// The tree's folded directories, by path.
	shut_dirs: HashSet<String>,
	/// The tree shows where it would hide by default (in a narrow block),
	/// or hides where it would show.
	tree_flip: bool,
	/// Side by side where it fits, else unified.
	split:     bool,
	/// The file last picked in the tree.
	picked:    Option<String>,
}

/// A diff answer split into its files.
struct Parsed {
	/// The answer.
	data:    Arc<Data>,
	/// Its files.
	parts:   Rc<[Part]>,
	/// Each file's index in `parts`, by path.
	by_path: Rc<HashMap<String, usize>>,
}

/// How a pull request changes a file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
enum Change {
	/// A new file.
	Added,
	/// Changed in place.
	#[default]
	Modified,
	/// Removed.
	Deleted,
	/// Moved (and maybe changed).
	Renamed,
	/// Copied from another file.
	Copied,
}

impl Change {
	/// The change from GitHub's `changeType`.
	fn of(change_type: &str) -> Self {
		match change_type {
			"ADDED" => Self::Added,
			"DELETED" => Self::Deleted,
			"RENAMED" => Self::Renamed,
			"COPIED" => Self::Copied,
			_ => Self::Modified,
		}
	}

	/// Its chip's letter.
	const fn letter(self) -> &'static str {
		match self {
			Self::Added => "A",
			Self::Modified => "M",
			Self::Deleted => "D",
			Self::Renamed => "R",
			Self::Copied => "C",
		}
	}

	/// Its chip's tone class.
	const fn tone(self) -> &'static str {
		match self {
			Self::Added => "add",
			Self::Modified => "mod",
			Self::Deleted => "del",
			Self::Renamed | Self::Copied => "ren",
		}
	}

	/// Its word, the chip's tooltip.
	fn word(self) -> String {
		match self {
			Self::Added => tr!("github_tabs.files.added"),
			Self::Modified => tr!("github_tabs.files.modified"),
			Self::Deleted => tr!("github_tabs.files.deleted"),
			Self::Renamed => tr!("github_tabs.files.renamed"),
			Self::Copied => tr!("github_tabs.files.copied"),
		}
		.into_owned()
	}
}

/// One file's part of a unified diff.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Part {
	/// Its path (the new one when moved).
	path:   String,
	/// The path it was moved or copied from.
	from:   Option<String>,
	/// How it changes.
	change: Change,
	/// A binary file's (`Binary files … differ`): no lines to show.
	binary: bool,
	/// Its mode's change (`100644`, `100755`).
	modes:  Option<(String, String)>,
	/// Its hunks' bytes in the diff (empty without hunks).
	hunks:  Range<usize>,
	/// Lines added.
	adds:   u32,
	/// Lines removed.
	dels:   u32,
	/// Its hunks' lines, context included: what drawing it costs.
	rows:   u32,
	/// A hash of its hunks, which tells a drawn diff whether it changed.
	sum:    u64,
}

/// Splits unified diff `diff` (`git diff` / `gh pr diff`) at its
/// `diff --git` headers: each file's path, how it changes, and where its
/// hunks are.
fn split(diff: &str) -> Vec<Part> {
	let mut parts: Vec<Part> = Vec::new();
	let mut in_hunks = false;
	let mut at = 0;
	for line in diff.split_inclusive('\n') {
		let start = at;
		at += line.len();
		let l = line.trim_end_matches(['\n', '\r']);
		if let Some(rest) = l.strip_prefix("diff --git ") {
			let (a, b) = git_paths(rest);
			let from = (a != b).then_some(a);
			parts.push(Part { path: b, from, ..Part::default() });
			in_hunks = false;
			continue;
		}
		let Some(part) = parts.last_mut() else {
			continue;
		};
		if l.starts_with("@@") {
			if !in_hunks {
				part.hunks = start..start;
			}
			in_hunks = true;
		} else if in_hunks {
			part.rows += 1;
			match l.as_bytes().first() {
				Some(b'+') => part.adds += 1,
				Some(b'-') => part.dels += 1,
				_ => {},
			}
		} else if l.starts_with("new file mode") {
			part.change = Change::Added;
		} else if l.starts_with("deleted file mode") {
			part.change = Change::Deleted;
		} else if let Some(from) = l.strip_prefix("rename from ") {
			part.change = Change::Renamed;
			part.from = Some(unquote(from).to_owned());
		} else if let Some(to) = l.strip_prefix("rename to ") {
			unquote(to).clone_into(&mut part.path);
		} else if let Some(from) = l.strip_prefix("copy from ") {
			part.change = Change::Copied;
			part.from = Some(unquote(from).to_owned());
		} else if let Some(to) = l.strip_prefix("copy to ") {
			unquote(to).clone_into(&mut part.path);
		} else if let Some(mode) = l.strip_prefix("old mode ") {
			part.modes = Some((mode.to_owned(), String::new()));
		} else if let Some(mode) = l.strip_prefix("new mode ") {
			let old = part.modes.take().map_or_default(|(old, _)| old);
			part.modes = Some((old, mode.to_owned()));
		} else if l.starts_with("Binary files ") || l == "GIT binary patch" {
			part.binary = true;
		} else if let Some(path) = l.strip_prefix("+++ ")
			&& path != "/dev/null"
		{
			let path = unquote(path);
			path
				.strip_prefix("b/")
				.unwrap_or(path)
				.clone_into(&mut part.path);
		}
		if in_hunks {
			part.hunks.end = at;
		}
	}
	for part in &mut parts {
		if part.change == Change::Modified && part.from.is_some() {
			part.change = Change::Renamed;
		}
		part.sum = stencil_hash::hash(&diff[part.hunks.clone()]);
	}
	parts
}

/// The two paths of a `diff --git a/… b/…` line's rest: equal halves when
/// the file stays put, else split at ` b/` (a move's own lines name it
/// again).
fn git_paths(rest: &str) -> (String, String) {
	if let Some(quoted) = rest.strip_prefix('"')
		&& let Some((a, b)) = quoted.split_once("\" ")
	{
		let a = a.strip_prefix("a/").unwrap_or(a);
		let b = unquote(b);
		return (a.to_owned(), b.strip_prefix("b/").unwrap_or(b).to_owned());
	}
	let half = rest.len().saturating_sub(5) / 2;
	if rest.len() == 2 * half + 5
		&& rest.is_char_boundary(2 + half)
		&& let (Some(a), Some(b)) = (rest.get(2..2 + half), rest.get(5 + half..))
		&& a == b
	{
		return (a.to_owned(), b.to_owned());
	}
	match rest.rfind(" b/") {
		Some(at) => {
			let a = &rest[..at];
			(a.strip_prefix("a/").unwrap_or(a).to_owned(), rest[at + 3..].to_owned())
		},
		None => (rest.to_owned(), rest.to_owned()),
	}
}

/// `path` without git's quotes (paths with spaces or odd bytes).
fn unquote(path: &str) -> &str {
	path
		.strip_prefix('"')
		.and_then(|p| p.strip_suffix('"'))
		.unwrap_or(path)
}

/// Why a file's diff starts held behind Load diff.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Held {
	/// A lock file or minified bundle.
	Generated,
	/// More than [`LARGE`] changed lines.
	Large,
	/// Past the first [`BUDGET`] drawn lines of the pull request.
	Many,
}

/// Whether `path` is a generated file GitHub does not render by default.
fn generated(path: &str) -> bool {
	let name = fmt::split_path(path).1;
	std::path::Path::new(name)
		.extension()
		.is_some_and(|e| e.eq_ignore_ascii_case("lock"))
		|| name.ends_with(".min.js")
		|| name.ends_with(".min.css")
		|| matches!(name, "package-lock.json" | "pnpm-lock.yaml" | "npm-shrinkwrap.json")
}

/// Which files (`(path, changed lines, drawn lines)`, in order) start
/// held, and why: generated ones, ones with more than [`LARGE`] changed
/// lines, and every file once the open ones reach [`BUDGET`] drawn lines.
fn holds<'a>(files: impl Iterator<Item = (&'a str, u32, u32)>) -> Vec<Option<Held>> {
	let mut shown = 0u32;
	files
		.map(|(path, changed, rows)| {
			if generated(path) {
				Some(Held::Generated)
			} else if changed > LARGE {
				Some(Held::Large)
			} else if shown > 0 && shown + rows > BUDGET {
				Some(Held::Many)
			} else {
				shown += rows;
				None
			}
		})
		.collect()
}

/// How a file's section shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Show {
	/// Folded: its header alone.
	Shut,
	/// Its diff held behind Load diff.
	Held(Held),
	/// Its diff.
	Open,
}

/// How a file shows: as folded or opened by hand, else folded once
/// viewed, else held when `held`, else open.
const fn show(fold: Option<bool>, viewed: bool, held: Option<Held>) -> Show {
	match (fold, held) {
		(Some(true), _) => Show::Shut,
		(Some(false), _) => Show::Open,
		(None, _) if viewed => Show::Shut,
		(None, Some(held)) => Show::Held(held),
		(None, None) => Show::Open,
	}
}

/// A row of the file tree.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TreeRow {
	/// Its key: the directory's path, or the file's.
	key:   String,
	/// How deep it sits.
	depth: u16,
	/// Its name: a directory's folded chain (`src/view`), a file's name.
	name:  String,
	/// The file's index in the list; `None` for a directory.
	file:  Option<usize>,
	/// A directory's children show.
	open:  bool,
}

/// A directory of the file tree as it is built.
#[derive(Default)]
struct Dir {
	/// Its directories, by name.
	dirs:  BTreeMap<String, Self>,
	/// Its files: their indexes in the list, with their names.
	files: Vec<(usize, String)>,
}

/// The file tree of `paths` as rows: directories first, each chain of
/// directories that hold one directory and no file folded into one row
/// (`app/tern/src`), the children of directories in `shut` left out.
fn tree<'a>(paths: impl Iterator<Item = &'a str>, shut: &HashSet<String>) -> Vec<TreeRow> {
	let mut root = Dir::default();
	for (i, path) in paths.enumerate() {
		let (dir, name) = fmt::split_path(path);
		let mut at = &mut root;
		for seg in dir.split('/').filter(|s| !s.is_empty()) {
			at = at.dirs.entry(seg.to_owned()).or_default();
		}
		at.files.push((i, name.to_owned()));
	}
	let mut rows = Vec::new();
	flatten(&root, "", 0, shut, &mut rows);
	rows
}

/// Appends `dir`'s rows (at `prefix`, `depth` deep) to `rows`.
fn flatten(dir: &Dir, prefix: &str, depth: u16, shut: &HashSet<String>, rows: &mut Vec<TreeRow>) {
	for (name, mut sub) in &dir.dirs {
		let mut name = name.clone();
		while sub.files.is_empty()
			&& sub.dirs.len() == 1
			&& let Some((next, inner)) = sub.dirs.iter().next()
		{
			name = format!("{name}/{next}");
			sub = inner;
		}
		let key = format!("{prefix}{name}/");
		let open = !shut.contains(&key);
		rows.push(TreeRow { key: key.clone(), depth, name, file: None, open });
		if open {
			flatten(sub, &key, depth + 1, shut, rows);
		}
	}
	for (i, name) in &dir.files {
		rows.push(TreeRow {
			key: format!("{prefix}{name}"),
			depth,
			name: name.clone(),
			file: Some(*i),
			open: false,
		});
	}
}

/// A file as the tab lists it.
struct Entry {
	/// Its path.
	path:   String,
	/// Where it was moved or copied from.
	from:   Option<String>,
	/// How it changes.
	change: Change,
	/// Lines added.
	adds:   u32,
	/// Lines removed.
	dels:   u32,
	/// Lines its diff draws (its changed lines until the diff is in).
	rows:   u32,
	/// Its part of the diff, once the diff is in.
	part:   Option<usize>,
}

/// A review comment as a thread shows it.
struct Note {
	/// Its id.
	id:     u64,
	/// Its author's login.
	login:  String,
	/// Its author's avatar.
	avatar: AuthorAvatar,
	/// Its Markdown.
	body:   String,
	/// `2 hours ago`.
	when:   String,
	/// The date and time, for the tooltip.
	date:   String,
}

/// A review thread on a file: where it sits and its comments.
struct Thread {
	/// `path:12`.
	place:    String,
	/// Its lines are gone from the diff.
	outdated: bool,
	/// Its permalink.
	url:      String,
	/// Its comments, first the one that opened it.
	notes:    Vec<Note>,
}

/// `comments` as threads by path: each opening comment with its replies.
fn threads(app: &Tern, comments: &[model::ReviewComment]) -> HashMap<String, Vec<Thread>> {
	let mut out: HashMap<String, Vec<Thread>> = HashMap::default();
	let mut root_of: HashMap<u64, (String, usize)> = HashMap::default();
	for c in comments {
		let login = c.user.as_ref().map_or_default(|u| u.login.clone());
		let note = Note {
			id: c.id,
			avatar: parts::avatar(app, &login, "sm"),
			login,
			body: c.body.clone(),
			when: parts::ago(&c.created_at),
			date: parts::date(&c.created_at),
		};
		let parent = c.in_reply_to_id.and_then(|r| root_of.get(&r).cloned());
		if let Some((path, at)) = parent {
			root_of.insert(c.id, (path.clone(), at));
			if let Some(thread) = out.get_mut(&path).and_then(|t| t.get_mut(at)) {
				thread.notes.push(note);
			}
			continue;
		}
		let list = out.entry(c.path.clone()).or_default();
		root_of.insert(c.id, (c.path.clone(), list.len()));
		list.push(Thread {
			place:    c.place(),
			outdated: c.outdated(),
			url:      c.html_url.clone(),
			notes:    vec![note],
		});
	}
	out
}

/// A file's diff drawn natively: its hunks as a ```` ```diff ```` fence
/// through the Markdown view (line numbers, changed words, side by side
/// where it fits).
struct Patch;

/// What a [`Patch`] draws.
#[derive(Clone, Copy)]
struct PatchProps<'a> {
	/// The file's hunks.
	hunks: &'a str,
	/// Their hash: a new one draws them again.
	sum:   u64,
}

/// A mounted [`Patch`].
struct PatchState {
	/// The Markdown view.
	handle: MarkdownHandle,
	/// The hash of the hunks it shows.
	sum:    u64,
}

impl RetainedComponent for Patch {
	type Action = Infallible;
	type Props<'a> = PatchProps<'a>;
	type State = PatchState;

	fn mount(doc: &mut Document, parent: NodeId, props: PatchProps<'_>) -> (NodeId, PatchState) {
		let handle = MarkdownView::default()
			.source(fence(props.hunks))
			.mount(doc, parent);
		doc.add_class(handle.root, "ghf-patch");
		let root = handle.root;
		(root, PatchState { handle, sum: props.sum })
	}

	fn patch(doc: &mut Document, _: NodeId, state: &mut PatchState, props: PatchProps<'_>) {
		if state.sum != props.sum {
			state.sum = props.sum;
			state.handle.set_source(doc, &fence(props.hunks));
		}
	}
}

/// `hunks` as a Markdown diff fence, its backticks outnumbering any run in
/// the diff so no line of it closes the fence.
fn fence(hunks: &str) -> String {
	let mut longest = 0;
	let mut run = 0;
	for b in hunks.bytes() {
		run = if b == b'`' { run + 1 } else { 0 };
		longest = longest.max(run);
	}
	let ticks = "`".repeat((longest + 1).max(3));
	let end = if hunks.ends_with('\n') { "" } else { "\n" };
	format!("{ticks}diff\n{hunks}{end}{ticks}\n")
}

/// A file's section as the tab draws it.
struct Section {
	/// Its index in the list.
	i:        usize,
	/// Its path.
	path:     String,
	/// Its directory (`app/tern/src/`).
	dir:      String,
	/// Its name.
	name:     String,
	/// Where it was moved from.
	from:     String,
	/// How it changes.
	change:   Change,
	/// `+12`.
	adds:     String,
	/// `−3`.
	dels:     String,
	/// How it shows.
	show:     Show,
	/// Marked viewed.
	viewed:   bool,
	/// What its body shows when open.
	body:     Body,
	/// The line an open body without hunks shows (`Binary file not shown`).
	quiet:    Option<String>,
	/// Its page on GitHub at the pull request's head.
	url:      String,
	/// Its review threads.
	threads:  Vec<Thread>,
	/// How many review comments it has.
	comments: usize,
	/// What its drawing depends on, beyond its own fields.
	memo:     u64,
}

/// What an open file's body shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Body {
	/// Skeleton rows: the diff is loading.
	Loading,
	/// Nothing: the diff failed (the bar says why).
	Failed,
	/// Its hunks (`Part` index).
	Hunks(usize),
	/// A binary file.
	Binary,
	/// Only its mode changed (`Part` index).
	Mode(usize),
	/// Moved without changes.
	Moved,
	/// No lines (an empty file, or a file the diff leaves out).
	Empty,
}

/// Draws pull request `pull`'s Files changed tab into `host` for GitHub
/// block `id` (the pull request page calls it for its Files changed tab).
pub(super) fn sync(app: &mut Tern, id: u64, host: NodeId, repo: &Repo, pull: &model::Pull) {
	let now = app.ui.now;
	let diff_q = Query::Diff(repo.clone(), pull.number);
	let notes_q = Query::ReviewComments(repo.clone(), pull.number);
	app.github.want(&diff_q, now, super::FRESH_PAGE);
	app.github.want(&notes_q, now, super::FRESH_PAGE);
	let diff_slot = app.github.slot(&diff_q).cloned().unwrap_or_default();
	let notes_slot = app.github.slot(&notes_q).cloned().unwrap_or_default();
	let images = app.notebooks.images.clone();
	let comments = match notes_slot.data.as_deref() {
		Some(Data::ReviewComments(list)) => threads(app, list),
		_ => HashMap::default(),
	};
	let Some(view) = app.stage.registered_mut::<super::GitHubView>(id) else {
		return;
	};
	let st = &mut view.files;
	if let Some(data) = &diff_slot.data
		&& let Data::Diff(text) = &**data
	{
		let same = st.parsed.as_ref().is_some_and(|p| match &*p.data {
			Data::Diff(old) => Arc::ptr_eq(&p.data, data) || old == text,
			_ => false,
		});
		match &mut st.parsed {
			Some(parsed) if same => parsed.data = Arc::clone(data),
			_ => {
				let parts: Rc<[Part]> = split(text).into();
				let by_path = parts
					.iter()
					.enumerate()
					.map(|(i, p)| (p.path.clone(), i))
					.collect();
				st.parsed = Some(Parsed { data: Arc::clone(data), parts, by_path: Rc::new(by_path) });
			},
		}
	}
	let parsed = st
		.parsed
		.as_ref()
		.map(|p| (Arc::clone(&p.data), Rc::clone(&p.parts), Rc::clone(&p.by_path)));
	let entries: Vec<Entry> = match &parsed {
		Some((_, parts, _)) => parts
			.iter()
			.enumerate()
			.map(|(i, p)| Entry {
				path:   p.path.clone(),
				from:   p.from.clone(),
				change: p.change,
				adds:   p.adds,
				dels:   p.dels,
				rows:   p.rows,
				part:   Some(i),
			})
			.collect(),
		None => pull
			.files
			.iter()
			.map(|f| Entry {
				path:   f.path.clone(),
				from:   None,
				change: Change::of(&f.change_type),
				adds:   f.additions,
				dels:   f.deletions,
				rows:   f.additions + f.deletions,
				part:   None,
			})
			.collect(),
	};
	let text = parsed.as_ref().and_then(|(data, ..)| match &**data {
		Data::Diff(text) => Some(text.as_str()),
		_ => None,
	});
	let held = holds(
		entries
			.iter()
			.map(|e| (e.path.as_str(), e.adds + e.dels, e.rows)),
	);
	let failed = diff_slot.fail.filter(|_| parsed.is_none());
	let viewed_n = entries
		.iter()
		.filter(|e| st.viewed.contains(&e.path))
		.count();
	let (tree_flip, split, picked) = (st.tree_flip, st.split, st.picked.clone());
	let rows = tree(entries.iter().map(|e| e.path.as_str()), &st.shut_dirs);
	let tree_memo = stencil_hash::hash((&rows, &picked, viewed_n, parsed.is_some()));
	let mut comments = comments;
	let sections: Vec<Section> = entries
		.iter()
		.zip(&held)
		.enumerate()
		.map(|(i, (e, held))| {
			let viewed = st.viewed.contains(&e.path);
			let show = show(st.folds.get(&e.path).copied(), viewed, *held);
			let body = match (
				e.part
					.and_then(|p| parsed.as_ref().map(|(_, parts, _)| (p, &parts[p]))),
				&failed,
			) {
				(Some((i, p)), _) if !p.hunks.is_empty() => Body::Hunks(i),
				(Some((_, p)), _) if p.binary => Body::Binary,
				(Some((i, p)), _) if p.modes.is_some() => Body::Mode(i),
				(Some((_, p)), _) if p.from.is_some() => Body::Moved,
				(Some(_), _) => Body::Empty,
				(None, Some(_)) => Body::Failed,
				(None, None) => Body::Loading,
			};
			let threads = comments.remove(&e.path).unwrap_or_default();
			let count = threads.iter().map(|t| t.notes.len()).sum();
			let sum = match body {
				Body::Hunks(p) => parsed.as_ref().map_or(0, |(_, parts, _)| parts[p].sum),
				_ => 0,
			};
			let note_ids: Vec<u64> = threads
				.iter()
				.flat_map(|t| t.notes.iter().map(|n| n.id))
				.collect();
			let quiet = match body {
				Body::Binary => Some(tr!("github_tabs.files.binary").into_owned()),
				Body::Mode(p) => Some(mode_word(parsed.as_ref().map(|(_, parts, _)| &parts[p]))),
				Body::Moved => Some(tr!("github_tabs.files.moved").into_owned()),
				Body::Empty => Some(tr!("github_tabs.files.empty").into_owned()),
				Body::Loading | Body::Failed | Body::Hunks(_) => None,
			};
			let (dir, name) = fmt::split_path(&e.path);
			Section {
				i,
				path: e.path.clone(),
				dir: dir.to_owned(),
				name: name.to_owned(),
				from: e.from.clone().unwrap_or_default(),
				change: e.change,
				adds: format!("+{}", e.adds),
				dels: format!("\u{2212}{}", e.dels),
				show,
				viewed,
				body,
				quiet,
				url: format!("https://github.com/{repo}/blob/{}/{}", pull.head_ref_oid, e.path),
				threads,
				comments: count,
				memo: stencil_hash::hash((
					i,
					show,
					viewed,
					body,
					sum,
					note_ids,
					images.revision(),
					e.adds,
					e.dels,
				)),
			}
		})
		.collect();
	let entries_n = entries.len();
	let (adds, dels) = entries
		.iter()
		.fold((0u32, 0u32), |(a, d), e| (a + e.adds, d + e.dels));
	let fail_text = failed.as_ref().map(|f| match f {
		Fail::Gh(why) => why.trim().to_owned(),
		other => super::failure(other).0.into_owned(),
	});
	let notes_fail = notes_slot.fail.is_some() && notes_slot.data.is_none();
	let view_h = app
		.ui
		.closest(host, ".gh-pv-scroll")
		.or_else(|| app.ui.closest(host, ".gh-page"))
		.map(|n| app.ui.client_size(n).h)
		.filter(|h| *h > 0.0)
		.map(|h| format!("{h}px"));
	let diff_q2 = diff_q.clone();
	ui!(retain &mut app.ui, host =>
		<div class="ghf" class:flip={tree_flip} class:unified={!split} style:--ghf-view-h={view_h.as_deref()}>
			<div class="ghf-bar">
				<button class="icon-btn ghf-tree-b" type="button"
					aria-label={tr!("github_tabs.files.tree")} title={tr!("github_tabs.files.tree")}
					on:click={move |doc: &mut Document, _: &mut Event| {
						crate::view::defer(doc, move |app| edit(app, id, |st| st.tree_flip = !st.tree_flip));
					}}><i:sidebar/></button>
				<span class="ghf-sum">
					<span class="ghf-sum-n">{tr!("github_tabs.files.changed", count = entries_n)}</span>
					<span class="ghf-n gh-num">
						<span class="add">{format!("+{adds}")}</span>
						<span class="del">{format!("\u{2212}{dels}")}</span>
					</span>
				</span>
				<span class="ghf-sp"/>
				<span class="ghf-note-fail" class:gone={!notes_fail}>
					<span>{tr!("github_tabs.files.comments_failed")}</span>
					<button class="btn sm quiet" type="button"
						on:click={move |doc: &mut Document, _: &mut Event| {
							let q = notes_q.clone();
							crate::view::defer(doc, move |app| {
								app.github.reload(&q);
								app.render();
							});
						}}>{tr!("github_tabs.files.retry")}</button>
				</span>
				<span class="ghf-viewed-n gh-num">
					{tr!("github_tabs.files.viewed_of", viewed = viewed_n, count = entries_n)}</span>
				<span class="ghf-lay" role="radiogroup" aria-label={tr!("github_tabs.files.layout")}>
					<button class="icon-btn" class:on={!split} type="button" role="radio"
						aria-checked={if split { "false" } else { "true" }}
						aria-label={tr!("github_tabs.files.unified")} title={tr!("github_tabs.files.unified")}
						on:click={move |doc: &mut Document, _: &mut Event| {
							crate::view::defer(doc, move |app| edit(app, id, |st| st.split = false));
						}}><i:unified/></button>
					<button class="icon-btn" class:on={split} type="button" role="radio"
						aria-checked={if split { "true" } else { "false" }}
						aria-label={tr!("github_tabs.files.split")} title={tr!("github_tabs.files.split")}
						on:click={move |doc: &mut Document, _: &mut Event| {
							crate::view::defer(doc, move |app| edit(app, id, |st| st.split = true));
						}}><i:split/></button>
				</span>
			</div>
			<div class="ghf-fail" class:gone={fail_text.is_none()} role="alert">
				<div class="ghf-fail-t">
					<i:warn/>
					<span>{tr!("github_tabs.files.diff_failed")}</span>
					<button class="btn sm" type="button"
						on:click={move |doc: &mut Document, _: &mut Event| {
							let q = diff_q2.clone();
							crate::view::defer(doc, move |app| {
								app.github.reload(&q);
								app.render();
							});
						}}>{tr!("github_tabs.files.retry")}</button>
				</div>
				<pre class="ghf-fail-err">{fail_text.unwrap_or_default()}</pre>
			</div>
			<div class="ghf-cols">
				<nav class="ghf-tree" role="tree" aria-label={tr!("github_tabs.files.tree")} memo={tree_memo}>
					for row in rows, key = row.key.clone() {
						<div class="ghf-node" class:dir={row.file.is_none()}
							class:shut={row.file.is_none() && !row.open}
							class:picked={row.file.is_some() && picked.as_deref() == Some(row.key.as_str())}
							class:viewed={row.file.is_some_and(|i| sections.get(i).is_some_and(|s| s.viewed))}
							role="treeitem" tabindex="-1"
							aria-expanded={row.file.is_none().then_some(if row.open { "true" } else { "false" })}
							style:--d={row.depth.to_string().as_str()}
							data-key={row.key.clone()}
							data-file={row.file.map(|i| i.to_string())}
							on:click={move |doc: &mut Document, ev: &mut Event| pick(doc, ev.current, id)}>
							for g in 0..row.depth, key = g {
								<i class="ghf-g" aria-hidden="true" style:--g={g.to_string().as_str()}/>
							}
							if row.file.is_none() {
								<span class="ghf-node-chev" aria-hidden="true"><i:chev/></span>
								<span class="ghf-node-ico" aria-hidden="true"><i:folder/></span>
								<span class="ghf-node-nm">{row.name.clone()}</span>
							}
							if let Some(s) = row.file.and_then(|i| sections.get(i)) {
								<span class={format!("ghf-chg {}", s.change.tone())} title={s.change.word()}>
									{s.change.letter()}</span>
								<span class="ghf-node-nm">{row.name.clone()}</span>
								<span class="ghf-n gh-num" class:gone={s.adds == "+0" && s.dels == "\u{2212}0"}>
									<span class="add" class:zero={s.adds == "+0"}>{s.adds.clone()}</span>
									<span class="del" class:zero={s.dels == "\u{2212}0"}>{s.dels.clone()}</span>
								</span>
							}
						</div>
					}
				</nav>
				<div class="ghf-files">
					for s in sections, key = s.path.clone() {
						<section class="ghf-file" class:shut={s.show == Show::Shut}
							class:bare={s.show == Show::Open && s.body == Body::Failed && s.threads.is_empty()} data-i={s.i.to_string()}
							data-path={s.path.clone()} memo={s.memo}>
							<i class="ghf-anchor" aria-hidden="true"/>
							<header class="ghf-fh">
								<button class="icon-btn ghf-fold" type="button"
									aria-expanded={if s.show == Show::Shut { "false" } else { "true" }}
									aria-label={tr!("github_tabs.files.fold")}
									on:click={move |doc: &mut Document, ev: &mut Event| {
										if let Some(path) = file_path(doc, ev.current) {
											crate::view::defer(doc, move |app| fold(app, id, path));
										}
									}}><i:chev/></button>
								<span class="ghf-path" title={s.path.clone()}>
									<span class="ghf-from" class:gone={s.from.is_empty()}>{s.from.clone()}</span>
									<span class="ghf-arrow" class:gone={s.from.is_empty()} aria-hidden="true">"→"</span>
									<span class="ghf-dir" class:gone={s.dir.is_empty()}>{s.dir.clone()}</span>
									<span class="ghf-leaf">{s.name.clone()}</span>
								</span>
								<span class={format!("ghf-chg {}", s.change.tone())} title={s.change.word()}>
									{s.change.letter()}</span>
								<span class="ghf-n gh-num" class:gone={s.adds == "+0" && s.dels == "\u{2212}0"}>
									<span class="add" class:zero={s.adds == "+0"}>{s.adds.clone()}</span>
									<span class="del" class:zero={s.dels == "\u{2212}0"}>{s.dels.clone()}</span>
								</span>
								<span class="ghf-cmt gh-num" class:gone={s.comments == 0}
									title={tr!("github_tabs.files.comments", count = s.comments)}>
									<i:message/><span>{s.comments.to_string()}</span>
								</span>
								<span class="ghf-sp"/>
								<span class="ghf-viewed">
									<Checkbox props={Checkbox::<()>::default()
										.label(tr!("github_tabs.files.viewed"))
										.checked(s.viewed)}
										on:action={{
											let path = s.path.clone();
											move |doc: &mut Document, _: NodeId, act: &CheckAction| {
												let CheckAction::Changed(on) = *act;
												let path = path.clone();
												crate::view::defer(doc, move |app| set_viewed(app, id, path, on));
												true
											}
										}}/>
								</span>
								<button class="icon-btn ghf-act" type="button"
									aria-label={tr!("github_tabs.files.copy_path")}
									title={tr!("github_tabs.files.copy_path")}
									data-copy={s.path.clone()}
									on:click={|doc: &mut Document, ev: &mut Event| super::commits::copied(doc, ev.current)}>
									<i:copy/><i:check/></button>
								<button class="icon-btn ghf-act" type="button" data-href={s.url.clone()}
									aria-label={tr!("github_tabs.files.open")}
									title={tr!("github_tabs.files.open")}><i:open/></button>
							</header>
							<div class="ghf-body" class:gone={s.show == Show::Shut}>
								if let Show::Held(why) = s.show {
										<div class="ghf-held">
											<span class="ghf-held-t">{held_word(why)}</span>
											<button class="btn sm" type="button"
												on:click={move |doc: &mut Document, ev: &mut Event| {
													if let Some(path) = file_path(doc, ev.current) {
														crate::view::defer(doc, move |app| edit(app, id, |st| {
															st.folds.insert(path, false);
														}));
													}
												}}>{tr!("github_tabs.files.load")}</button>
										</div>
								}
								if let (Show::Open, Body::Hunks(p)) = (s.show, s.body) {
									<Patch props={PatchProps {
										hunks: patch_text(text, parsed.as_ref().map(|(_, parts, _)| &parts[p])),
										sum: parsed.as_ref().map_or(0, |(_, parts, _)| parts[p].sum),
									}}/>
								}
								if s.show == Show::Open && s.body == Body::Loading {
									<div class="ghf-skel" aria-busy="true">
										for w in SKELETON, key = w {
											<span class="gh-skel-bar" style:--w={w}/>
										}
									</div>
								}
								if let (Show::Open, Some(quiet)) = (s.show, s.quiet.clone()) {
									<div class="ghf-quiet">{quiet}</div>
								}
								<div class="ghf-threads" class:gone={s.threads.is_empty() || s.show != Show::Open}>
									for t in s.threads, key = t.url.clone() {
										<div class="ghf-thread">
											<a class="ghf-thread-h" data-href={t.url.clone()}>
												<i:message/>
												<span class="ghf-place">{t.place.clone()}</span>
												<span class="ghf-outdated" class:gone={!t.outdated}>
													{tr!("github_tabs.files.outdated")}</span>
											</a>
											for n in t.notes, key = n.id {
												<div class="ghf-note">
													<div class="ghf-note-h">
														<AuthorAvatar props={n.avatar}/>
														<span class="ghf-who">{n.login}</span>
														<span class="ghf-when" title={n.date}>{n.when}</span>
													</div>
													<Prose props={ProseProps { source: &n.body, repo, block: id, images: &images }}/>
												</div>
											}
										</div>
									}
								</div>
							</div>
						</section>
					}
				</div>
			</div>
		</div>
	);
}

/// Part `part`'s hunks in diff `text`.
fn patch_text<'a>(text: Option<&'a str>, part: Option<&Part>) -> &'a str {
	text
		.zip(part)
		.and_then(|(t, p)| t.get(p.hunks.clone()))
		.unwrap_or_default()
}

/// The skeleton rows' widths while the diff loads.
const SKELETON: [&str; 4] = ["64%", "48%", "71%", "39%"];

/// Why a held file's diff does not show yet.
fn held_word(held: Held) -> String {
	match held {
		Held::Generated => tr!("github_tabs.files.held_generated"),
		Held::Large => tr!("github_tabs.files.held_large"),
		Held::Many => tr!("github_tabs.files.held_many"),
	}
	.into_owned()
}

/// `File mode changed from 100644 to 100755`.
fn mode_word(part: Option<&Part>) -> String {
	let (old, new) = part.and_then(|p| p.modes.clone()).unwrap_or_default();
	tr!("github_tabs.files.mode", old = old, new = new)
}

/// Changes GitHub block `id`'s Files changed state with `f`, then draws.
fn edit(app: &mut Tern, id: u64, f: impl FnOnce(&mut State)) {
	if let Some(v) = app.stage.registered_mut::<super::GitHubView>(id) {
		f(&mut v.files);
	}
	app.render();
}

/// Folds the file at `path`, or opens it when folded.
fn fold(app: &mut Tern, id: u64, path: String) {
	edit(app, id, |st| {
		let folded = match st.folds.get(&path) {
			Some(&folded) => folded,
			None => st.viewed.contains(&path),
		};
		st.folds.insert(path, !folded);
	});
}

/// Marks the file at `path` viewed (which folds it) or not.
fn set_viewed(app: &mut Tern, id: u64, path: String, viewed: bool) {
	edit(app, id, |st| {
		st.folds.remove(&path);
		if viewed {
			st.viewed.insert(path);
		} else {
			st.viewed.remove(&path);
		}
	});
}

/// The path of the file whose section holds `node`.
fn file_path(doc: &Document, node: NodeId) -> Option<String> {
	super::commits::data(doc, doc.closest(node, ".ghf-file")?, "data-path")
}

/// Tree row `row` picked: a directory folds or opens; a file's section
/// scrolls to the top of the tab and the row stays marked.
fn pick(doc: &mut Document, row: NodeId, id: u64) {
	let Some(key) = super::commits::data(doc, row, "data-key") else {
		return;
	};
	let file = super::commits::data(doc, row, "data-file").and_then(|i| i.parse::<usize>().ok());
	let Some(i) = file else {
		crate::view::defer(doc, move |app| {
			edit(app, id, |st| {
				if !st.shut_dirs.remove(&key) {
					st.shut_dirs.insert(key);
				}
			});
		});
		return;
	};
	// In a narrow block the tree is a drawer over the files: a pick closes it.
	let drawer = doc
		.closest(row, ".ghf-tree")
		.zip(doc.closest(row, ".ghf"))
		.is_some_and(|(tree, tab)| doc.client_size(tree).w > doc.client_size(tab).w * 0.6);
	let anchor = doc
		.closest(row, ".ghf")
		.and_then(|root| {
			doc.query_all_in(root, &format!(".ghf-file[data-i=\"{i}\"] > .ghf-anchor"))
				.ok()
		})
		.and_then(|found| found.first().copied());
	if let Some(anchor) = anchor
		&& !drawer
	{
		doc.scroll_into_view(anchor, ScrollBlock::Start);
	}
	crate::view::defer(doc, move |app| {
		edit(app, id, |st| {
			st.picked = Some(key);
			if drawer {
				st.tree_flip = false;
			}
		});
		// The drawer's room leaves the page once it closes: scroll after.
		if let Some(anchor) = anchor.filter(|_| drawer) {
			app.ui
				.after_for(anchor, 0.0, move |doc| doc.scroll_into_view(anchor, ScrollBlock::Start));
		}
	});
}

#[cfg(test)]
mod tests {
	use stencil_hash::HashSet;

	use super::{Change, Held, Show, holds, show, split, tree};

	const DIFF: &str = "\
diff --git a/Cargo.lock b/Cargo.lock
index ca853b9..89e4267 100644
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,3 +1,4 @@
 [[package]]
+name = \"x\"
-version = \"1\"
+version = \"2\"
diff --git a/img/badge.png b/img/badge.png
new file mode 100644
index 0000000..3f2a9c1
Binary files /dev/null and b/img/badge.png differ
diff --git a/src/glyphs.rs b/src/icons.rs
similarity index 91%
rename from src/glyphs.rs
rename to src/icons.rs
index 1c7a358..11e9006 100644
--- a/src/glyphs.rs
+++ b/src/icons.rs
@@ -2,2 +2,2 @@ fn a() {
--- old
+++ new
diff --git a/tools/check.sh b/tools/check.sh
old mode 100644
new mode 100755
diff --git a/lib/nerd.rs b/lib/nerd.rs
deleted file mode 100644
index 5b1e0c2..0000000
--- a/lib/nerd.rs
+++ /dev/null
@@ -1,2 +0,0 @@
-a
-b
";

	#[test]
	fn a_diff_splits_into_its_files() {
		let parts = split(DIFF);
		let shape: Vec<_> = parts
			.iter()
			.map(|p| (p.path.as_str(), p.from.as_deref(), p.change, p.binary, p.adds, p.dels))
			.collect();
		assert_eq!(shape, [
			("Cargo.lock", None, Change::Modified, false, 2, 1),
			("img/badge.png", None, Change::Added, true, 0, 0),
			("src/icons.rs", Some("src/glyphs.rs"), Change::Renamed, false, 1, 1),
			("tools/check.sh", None, Change::Modified, false, 0, 0),
			("lib/nerd.rs", None, Change::Deleted, false, 0, 2),
		]);
		assert_eq!(&DIFF[parts[2].hunks.clone()], "@@ -2,2 +2,2 @@ fn a() {\n--- old\n+++ new\n");
		assert!(parts[1].hunks.is_empty() && parts[3].hunks.is_empty());
		assert_eq!(parts[3].modes, Some(("100644".to_owned(), "100755".to_owned())));
		assert!(DIFF[parts[4].hunks.clone()].ends_with("-b\n"));
	}

	#[test]
	fn paths_with_spaces_and_quotes_keep_whole() {
		let parts = split(
			"diff --git a/docs/a b.md b/docs/a b.md\n--- a/docs/a b.md\n+++ b/docs/a b.md\n@@ -1 +1 \
			 @@\n-x\n+y\ndiff --git \"a/t\\303\\251.txt\" \"b/t\\303\\251.txt\"\nnew file mode \
			 100644\n",
		);
		assert_eq!(parts[0].path, "docs/a b.md");
		assert_eq!(parts[0].from, None);
		assert_eq!(parts[1].path, "t\\303\\251.txt");
		assert_eq!(parts[1].from, None);
	}

	#[test]
	fn generated_large_and_late_files_start_held() {
		let mut files = vec![("Cargo.lock", 10, 10), ("web/app.min.js", 3, 3)];
		files.extend(["a", "b", "c", "d"].map(|p| (p, 200, 700)));
		files.extend([("big.rs", 900, 900), ("h", 200, 700), ("i", 50, 150)]);
		let mut want = vec![Some(Held::Generated), Some(Held::Generated)];
		want.extend([None; 4]);
		want.extend([Some(Held::Large), Some(Held::Many), None]);
		assert_eq!(holds(files.into_iter()), want);
	}

	#[test]
	fn a_hand_fold_outranks_viewed_and_held() {
		assert_eq!(show(None, false, None), Show::Open);
		assert_eq!(show(None, true, None), Show::Shut);
		assert_eq!(show(None, false, Some(Held::Large)), Show::Held(Held::Large));
		assert_eq!(show(Some(false), true, Some(Held::Large)), Show::Open);
		assert_eq!(show(Some(true), false, None), Show::Shut);
	}

	#[test]
	fn the_tree_folds_single_directory_chains() {
		let paths =
			["Cargo.lock", "app/tern/src/a.rs", "app/tern/src/view/b.rs", "lib/x/c.rs", "lib/y/d.rs"];
		let mut shut = HashSet::default();
		let rows = |shut: &HashSet<String>| -> Vec<(u16, String)> {
			tree(paths.into_iter(), shut)
				.into_iter()
				.map(|r| (r.depth, r.name))
				.collect()
		};
		let row = |d: u16, n: &str| (d, n.to_owned());
		assert_eq!(rows(&shut), [
			row(0, "app/tern/src"),
			row(1, "view"),
			row(2, "b.rs"),
			row(1, "a.rs"),
			row(0, "lib"),
			row(1, "x"),
			row(2, "c.rs"),
			row(1, "y"),
			row(2, "d.rs"),
			row(0, "Cargo.lock"),
		]);
		shut.insert("lib/".to_owned());
		assert_eq!(rows(&shut)[4..], [row(0, "lib"), row(0, "Cargo.lock")]);
	}
}
