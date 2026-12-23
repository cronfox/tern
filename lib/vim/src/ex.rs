//! Ex command-line (`:`) parser and buffer-transforming command executor.

use std::ops::Range;

use regex::RegexBuilder;
use stencil_textbuf::{ChangeSet, Rope, Selections};

use crate::motion::{first_non_blank, line_span_with_break};

/// Editor option changed by `:set`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VimOption {
	/// `:set wrap` / `:set nowrap`.
	Wrap(bool),
	/// `:set number` / `:set nonumber`.
	Number(bool),
	/// `:set relativenumber` / `:set norelativenumber`.
	RelativeNumber(bool),
}

/// Host-side Ex command emitted by the Vim state machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExCommand {
	/// `:w [path]`
	Write {
		/// Optional destination path.
		path: Option<String>,
	},
	/// `:q` / `:q!`
	Quit {
		/// Force close without save prompt.
		force: bool,
	},
	/// `:wq` / `:x`
	WriteQuit,
	/// `:e <path>`
	Edit(String),
	/// `:vs [path]` / `:vsplit [path]` / `:sp [path]` / `:split [path]`
	Split {
		/// Vertical split (`:vs` / `:vsplit`) vs horizontal (`:sp` / `:split`).
		vertical: bool,
		/// Optional file path to open in the split.
		path:     Option<String>,
	},
	/// `:set ...`
	SetOption(VimOption),
	/// `:noh` / `:nohlsearch`
	NoHlSearch,
}

/// Result of executing an Ex command line.
#[derive(Clone, Debug, Default)]
pub struct ExOutcome {
	/// Optional host-level command (`:w`, `:q`, `:e`, `:vs`, `:sp`, `:set`,
	/// `:noh`).
	pub command: Option<ExCommand>,
	/// Optional document edits (`:s`, `:%s`, `:'<,'>s`, `:sort`).
	pub changes: Option<ChangeSet>,
	/// Optional updated selections (`:<number>`, `:s`, `:sort`).
	pub sels:    Option<Selections>,
	/// Requested one-based line (`:<number>`), before clamping to the rope.
	pub jump:    Option<usize>,
	/// Status or error message for the command bar.
	pub message: Option<String>,
	/// Whether `message` is an error.
	pub error:   bool,
}

/// Parses and executes `input` (without the leading `:`) against `rope`.
///
/// `cur_line` is the 0-based current line; `visual_lines` is the 0-based
/// inclusive line range of the last/current visual selection (for `:'<,'>`).
#[must_use]
pub fn execute(
	input: &str,
	rope: &Rope,
	cur_line: usize,
	visual_lines: Option<(usize, usize)>,
	eol: &str,
) -> ExOutcome {
	let raw = input.trim();
	if raw.is_empty() {
		return ExOutcome::default();
	}

	// Pure line number: `:<number>`.
	if let Ok(line_num) = raw.parse::<usize>() {
		let line = line_num
			.saturating_sub(1)
			.min(rope.len_lines().saturating_sub(1));
		return ExOutcome {
			sels: Some(Selections::caret(first_non_blank(rope, line))),
			jump: Some(line_num.max(1)),
			..ExOutcome::default()
		};
	}

	// Parse optional range prefix (`%`, `'<,'>`, `n,m`, `.`, `$`).
	let (range, rest) = parse_range(raw, rope.len_lines(), cur_line, visual_lines);
	let rest = rest.trim_start();

	// Substitution: `s/pat/rep/[flags]` or `substitute/...`.
	if let Some(sub_rest) = strip_substitute(rest) {
		let lines = range.unwrap_or(cur_line..=cur_line);
		return run_substitute(rope, lines, sub_rest);
	}

	// Sort: `[range]sort [r][i][u]`.
	if let Some(flags) = strip_cmd(rest, "sort", "sor") {
		let lines = range.unwrap_or_else(|| 0..=rope.len_lines().saturating_sub(1));
		return run_sort(rope, lines, flags.trim(), eol);
	}

	// Split command word and argument.
	let (cmd, arg) = match rest.find(char::is_whitespace) {
		Some(i) => (&rest[..i], rest[i..].trim()),
		None => (rest, ""),
	};

	match cmd {
		"w" | "write" => ExOutcome {
			command: Some(ExCommand::Write { path: (!arg.is_empty()).then(|| arg.to_owned()) }),
			..ExOutcome::default()
		},
		"q" | "quit" => {
			ExOutcome { command: Some(ExCommand::Quit { force: false }), ..ExOutcome::default() }
		},
		"q!" | "quit!" => {
			ExOutcome { command: Some(ExCommand::Quit { force: true }), ..ExOutcome::default() }
		},
		"wq" | "wq!" | "x" | "x!" | "xit" => {
			ExOutcome { command: Some(ExCommand::WriteQuit), ..ExOutcome::default() }
		},
		"e" | "edit" => {
			if arg.is_empty() {
				ExOutcome {
					message: Some(String::from("E32: No file name")),
					error: true,
					..ExOutcome::default()
				}
			} else {
				ExOutcome { command: Some(ExCommand::Edit(arg.to_owned())), ..ExOutcome::default() }
			}
		},
		"vs" | "vsp" | "vsplit" => ExOutcome {
			command: Some(ExCommand::Split {
				vertical: true,
				path:     (!arg.is_empty()).then(|| arg.to_owned()),
			}),
			..ExOutcome::default()
		},
		"sp" | "split" => ExOutcome {
			command: Some(ExCommand::Split {
				vertical: false,
				path:     (!arg.is_empty()).then(|| arg.to_owned()),
			}),
			..ExOutcome::default()
		},
		"noh" | "nohlsearch" => {
			ExOutcome { command: Some(ExCommand::NoHlSearch), ..ExOutcome::default() }
		},
		"set" | "se" => parse_set(arg),
		_ => ExOutcome {
			message: Some(format!("E492: Not an editor command: {raw}")),
			error: true,
			..ExOutcome::default()
		},
	}
}

fn parse_set(arg: &str) -> ExOutcome {
	let opt = match arg {
		"wrap" => VimOption::Wrap(true),
		"nowrap" => VimOption::Wrap(false),
		"number" | "nu" => VimOption::Number(true),
		"nonumber" | "nonu" => VimOption::Number(false),
		"relativenumber" | "rnu" => VimOption::RelativeNumber(true),
		"norelativenumber" | "nornu" => VimOption::RelativeNumber(false),
		_ => {
			return ExOutcome {
				message: Some(format!("E518: Unknown option: {arg}")),
				error: true,
				..ExOutcome::default()
			};
		},
	};
	ExOutcome { command: Some(ExCommand::SetOption(opt)), ..ExOutcome::default() }
}

fn strip_cmd<'a>(s: &'a str, full: &str, short: &str) -> Option<&'a str> {
	for name in [full, short] {
		if let Some(rest) = s.strip_prefix(name)
			&& (rest.is_empty() || rest.starts_with(char::is_whitespace) || rest.starts_with('!'))
		{
			return Some(rest);
		}
	}
	None
}

fn strip_substitute(s: &str) -> Option<&str> {
	let rest = if let Some(r) = s.strip_prefix("substitute") {
		r
	} else {
		s.strip_prefix('s')?
	};
	// Must be followed by a non-alphanumeric delimiter (e.g. `/`, `#`, `|`).
	let first = rest.chars().next()?;
	if first.is_alphanumeric() || first.is_whitespace() {
		return None;
	}
	Some(rest)
}

fn parse_range(
	s: &str,
	len_lines: usize,
	cur_line: usize,
	visual: Option<(usize, usize)>,
) -> (Option<std::ops::RangeInclusive<usize>>, &str) {
	let max_line = len_lines.saturating_sub(1);
	if let Some(rest) = s.strip_prefix('%') {
		return (Some(0..=max_line), rest);
	}
	if let Some(rest) = s.strip_prefix("'<,'>") {
		let (a, b) = visual.unwrap_or((cur_line, cur_line));
		return (Some(a.min(max_line)..=b.min(max_line)), rest);
	}
	if let Some((a, rest)) = parse_addr(s, max_line, cur_line) {
		if let Some(after_comma) = rest.strip_prefix(',')
			&& let Some((b, rest2)) = parse_addr(after_comma, max_line, cur_line)
		{
			let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
			return (Some(lo..=hi), rest2);
		}
		return (Some(a..=a), rest);
	}
	(None, s)
}

fn parse_addr(s: &str, max_line: usize, cur_line: usize) -> Option<(usize, &str)> {
	if let Some(rest) = s.strip_prefix('.') {
		return Some((cur_line.min(max_line), rest));
	}
	if let Some(rest) = s.strip_prefix('$') {
		return Some((max_line, rest));
	}
	let digits = s.bytes().take_while(u8::is_ascii_digit).count();
	if digits > 0
		&& let Ok(n) = s[..digits].parse::<usize>()
	{
		return Some((n.saturating_sub(1).min(max_line), &s[digits..]));
	}
	None
}

fn run_substitute(
	rope: &Rope,
	lines: std::ops::RangeInclusive<usize>,
	sub_rest: &str,
) -> ExOutcome {
	let Some(delim) = sub_rest.chars().next() else {
		return ExOutcome {
			message: Some(String::from("E486: Pattern not found")),
			error: true,
			..ExOutcome::default()
		};
	};
	let parts = split_escaped(&sub_rest[delim.len_utf8()..], delim);
	let pattern = parts.first().map_or("", String::as_str);
	let replacement = parts.get(1).map_or("", String::as_str);
	let flags = parts.get(2).map_or("", String::as_str);
	if pattern.is_empty() {
		return ExOutcome {
			message: Some(String::from("E35: No previous regular expression")),
			error: true,
			..ExOutcome::default()
		};
	}
	let global = flags.contains('g');
	let ignore_case = flags.contains('i');
	let re = match RegexBuilder::new(pattern)
		.case_insensitive(ignore_case)
		.build()
	{
		Ok(r) => r,
		Err(e) => {
			return ExOutcome {
				message: Some(format!("Invalid regex: {e}")),
				error: true,
				..ExOutcome::default()
			};
		},
	};
	let rep_rust = convert_vim_replacement(replacement);

	let max_line = rope.len_lines().saturating_sub(1);
	let first = (*lines.start()).min(max_line);
	let last = (*lines.end()).min(max_line);

	let mut b = ChangeSet::builder(rope.len());
	let mut total_subs = 0usize;
	let mut lines_changed = 0usize;
	let mut last_changed_line = first;

	for line in first..=last {
		let range = rope.line_range(line);
		let text = rope.text(range.clone());
		let mut line_subs = 0usize;
		let replaced = if global {
			let mut out = String::new();
			let mut last_end = 0usize;
			for caps in re.captures_iter(&text) {
				let Some(m) = caps.get(0) else {
					continue;
				};
				out.push_str(&text[last_end..m.start()]);
				caps.expand(&rep_rust, &mut out);
				last_end = m.end();
				line_subs += 1;
			}
			if line_subs > 0 {
				out.push_str(&text[last_end..]);
			}
			out
		} else if let Some(caps) = re.captures(&text)
			&& let Some(m) = caps.get(0)
		{
			let mut out = String::new();
			out.push_str(&text[..m.start()]);
			caps.expand(&rep_rust, &mut out);
			out.push_str(&text[m.end()..]);
			line_subs = 1;
			out
		} else {
			String::new()
		};
		if line_subs > 0 {
			total_subs += line_subs;
			lines_changed += 1;
			last_changed_line = line;
			b.replace(range, replaced);
		}
	}

	if total_subs == 0 {
		return ExOutcome {
			message: Some(format!("E486: Pattern not found: {pattern}")),
			error: true,
			..ExOutcome::default()
		};
	}

	let changes = b.finish();
	let mut after = rope.clone();
	after.apply(&changes);
	let caret = first_non_blank(&after, last_changed_line);
	let msg = format!(
		"{total_subs} substitution{} on {lines_changed} line{}",
		if total_subs == 1 { "" } else { "s" },
		if lines_changed == 1 { "" } else { "s" },
	);
	ExOutcome {
		changes: Some(changes),
		sels: Some(Selections::caret(caret)),
		message: Some(msg),
		..ExOutcome::default()
	}
}

fn run_sort(
	rope: &Rope,
	lines: std::ops::RangeInclusive<usize>,
	flags: &str,
	eol: &str,
) -> ExOutcome {
	let max_line = rope.len_lines().saturating_sub(1);
	let first = (*lines.start()).min(max_line);
	let mut last = (*lines.end()).min(max_line);
	// If sorting through EOF and the file ends with a trailing newline, keep
	// the trailing empty line at the end rather than sorting it to the top.
	if last == max_line
		&& last > first
		&& rope.line_range(last).is_empty()
		&& rope.line_end_len(last) == 0
	{
		last -= 1;
	}
	if first >= last {
		return ExOutcome::default();
	}
	let reverse = flags.contains('!') || flags.contains('r');
	let ignore_case = flags.contains('i');
	let unique = flags.contains('u');

	let mut collected: Vec<String> = (first..=last)
		.map(|l| rope.text(rope.line_range(l)).into_owned())
		.collect();
	collected.sort_by(|a, b| {
		let ord = if ignore_case {
			a.to_lowercase().cmp(&b.to_lowercase())
		} else {
			a.cmp(b)
		};
		if reverse { ord.reverse() } else { ord }
	});
	if unique {
		if ignore_case {
			collected.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
		} else {
			collected.dedup();
		}
	}

	let span: Range<usize> = line_span_with_break(rope, first, last);
	let had_trailing = rope.line_end_len(last) > 0;
	let mut joined = collected.join(eol);
	if had_trailing {
		joined.push_str(eol);
	}
	let changes = ChangeSet::replace(rope.len(), span, joined);
	let mut after = rope.clone();
	after.apply(&changes);
	let caret = first_non_blank(&after, first);
	ExOutcome {
		changes: (!changes.is_empty()).then_some(changes),
		sels: Some(Selections::caret(caret)),
		..ExOutcome::default()
	}
}

fn split_escaped(s: &str, delim: char) -> Vec<String> {
	let mut out = Vec::new();
	let mut cur = String::new();
	let mut escaped = false;
	for ch in s.chars() {
		if escaped {
			if ch != delim {
				cur.push('\\');
			}
			cur.push(ch);
			escaped = false;
		} else if ch == '\\' {
			escaped = true;
		} else if ch == delim {
			out.push(std::mem::take(&mut cur));
		} else {
			cur.push(ch);
		}
	}
	if escaped {
		cur.push('\\');
	}
	out.push(cur);
	out
}

/// Converts Vim replacement escapes (`\1`, `&`, `\t`, `\n`) into `regex` crate
/// syntax (`$1`, `$0`).
fn convert_vim_replacement(rep: &str) -> String {
	let mut out = String::with_capacity(rep.len());
	let mut chars = rep.chars();
	while let Some(c) = chars.next() {
		match c {
			'&' => out.push_str("$0"),
			'$' => out.push_str("$$"),
			'\\' => match chars.next() {
				Some(d @ '0'..='9') => {
					out.push('$');
					out.push(d);
				},
				Some('t') => out.push('\t'),
				Some('n') => out.push('\n'),
				Some('r') => out.push('\r'),
				Some('&') => out.push('&'),
				Some('\\') => out.push('\\'),
				Some(other) => {
					out.push('\\');
					out.push(other);
				},
				None => out.push('\\'),
			},
			other => out.push(other),
		}
	}
	out
}
