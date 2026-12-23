//! Bounded text reads. All scanning happens next to the file, with no shared
//! index or path-keyed state. A reader can cancel between slices, and even an
//! EOF jump requires only one window before the first rows are displayed.

use std::{
	borrow::Cow,
	io::{self, Read, Seek, SeekFrom},
	ops::Range,
	path::Path,
};

use bytes::Bytes;
use encoding_rs::{Encoding, UTF_16BE, UTF_16LE};
use prost::Message;
use stencil_code::cells;
use stencil_editor::file::{PageTarget, TextPage, TextSource};
use stencil_textbuf::{
	Rope, lines,
	search::{Matcher, Query},
};

use super::{disk, reader::Reader};
use crate::pb::files::{
	TextFind, TextGoto, TextRequest, TextResponse, file_view, text_request::Op,
};

const PAGE: usize = 64 * 1024;
const BLOCK: usize = 256 * 1024;
const SCAN: u64 = 16 << 20;
const MAX_PATTERN: usize = 4096;
const MAX_HIT: usize = PAGE / 4;
const MAX_TAB: u32 = u8::MAX as u32;

fn invalid() -> io::Error {
	io::ErrorKind::InvalidData.into()
}

fn valid_position(offset: u64, line: u64, cells: u64, tab: u32) -> bool {
	line <= offset
		&& cells <= i64::MAX as u64
		&& cells <= (offset - line).saturating_mul(u64::from(tab))
}

pub(super) fn serve(path: &Path, request: TextRequest) -> io::Result<Bytes> {
	let mut file = disk::open_regular(path)?;
	let size = file.metadata()?.len();
	let tab = if request.tab == 0 { 4 } else { request.tab };
	if size > i64::MAX as u64
		|| tab > MAX_TAB
		|| !valid_position(request.cursor, request.line, request.cells, tab)
	{
		return Err(invalid());
	}
	let pos = Position { at: request.cursor, line: request.line, cells: request.cells, tab };
	let response = match request.op.ok_or_else(invalid)? {
		Op::Page(at) => {
			let at = at.min(size);
			window(&mut file, size, at..at)?
		},
		Op::Goto(target) => locate(&mut file, size, size, pos, Some(target))?,
		Op::CountTo(end) => locate(&mut file, size, end.min(size), pos, None)?,
		Op::Find(find) => search(&mut file, size, find)?,
		Op::LastLine(candidate) => last_line(&mut file, size, request.cursor, candidate)?,
	};
	Ok(response.encode_to_vec().into())
}

/// Original bytes stay on the wire. Each UTF-16 unit (even a malformed
/// surrogate) maps to one UTF-16 unit in the rope. An invalid UTF-8 byte maps
/// to one ASCII question mark, not a three-byte replacement character.
#[derive(Clone, Copy)]
struct Codec {
	utf16:      bool,
	big_endian: bool,
}

impl Codec {
	fn sniff(file: &mut (impl Read + Seek), size: u64) -> io::Result<(Self, u64)> {
		let mut head = [0; 3];
		let head = &mut head[..size.min(3) as usize];
		file.rewind()?;
		file.read_exact(head)?;
		let (encoding, len) = Encoding::for_bom(head).unwrap_or((encoding_rs::UTF_8, 0));
		let big_endian = encoding == UTF_16BE;
		Ok((Self { utf16: big_endian || encoding == UTF_16LE, big_endian }, len as u64))
	}

	fn text(self, data: &[u8]) -> Cow<'_, str> {
		if self.utf16 {
			let encoding = if self.big_endian { UTF_16BE } else { UTF_16LE };
			// Treat a byte still being written as its own partial unit,
			// even if the preceding unit is an unpaired high surrogate.
			let even = data.len() & !1;
			let mut text = encoding.decode_without_bom_handling(&data[..even]).0;
			if even != data.len() {
				text.to_mut().push(char::REPLACEMENT_CHARACTER);
			}
			return text;
		}
		if let Ok(s) = std::str::from_utf8(data) {
			return Cow::Borrowed(s);
		}
		let mut display = String::with_capacity(data.len());
		for chunk in data.utf8_chunks() {
			display.push_str(chunk.valid());
			display.extend(std::iter::repeat_n('?', chunk.invalid().len()));
		}
		Cow::Owned(display)
	}

	fn raw_len(self, text: &str) -> usize {
		if self.utf16 {
			lines::utf16_count(text.as_bytes()) * 2
		} else {
			text.len()
		}
	}

	fn local(self, text: &Rope, raw: usize) -> usize {
		if self.utf16 {
			text.utf16_to_byte(raw / 2)
		} else {
			text.floor_char(raw)
		}
	}

	fn raw(self, text: &Rope, local: usize) -> usize {
		if self.utf16 {
			text.byte_to_utf16(local) * 2
		} else {
			local
		}
	}

	/// Do not cut a valid character or CRLF. Callers read up to four
	/// context bytes past each proposed cut, but never past physical EOF.
	fn floor(self, bytes: &[u8], at: usize, keep_crlf: bool) -> usize {
		if at == bytes.len() {
			return at;
		}
		if self.utf16 {
			let at = at & !1;
			if at < 2 || at + 2 > bytes.len() {
				return at;
			}
			let unit = |i: usize| {
				let pair = [bytes[i], bytes[i + 1]];
				if self.big_endian {
					u16::from_be_bytes(pair)
				} else {
					u16::from_le_bytes(pair)
				}
			};
			let pair = (unit(at - 2), unit(at));
			if matches!(pair, (0xd800..=0xdbff, 0xdc00..=0xdfff)) || keep_crlf && pair == (13, 10) {
				return at - 2;
			}
			return at;
		} else if keep_crlf && at > 0 && bytes[at - 1] == b'\r' && bytes[at] == b'\n' {
			return at - 1;
		} else if bytes[at] & 0xc0 == 0x80 {
			for start in (at.saturating_sub(3)..at).rev() {
				let width = match bytes[start] {
					0xc2..=0xdf => 2,
					0xe0..=0xef => 3,
					0xf0..=0xf4 => 4,
					_ => continue,
				};
				if start + width > at
					&& bytes
						.get(start..start + width)
						.is_some_and(|s| std::str::from_utf8(s).is_ok())
				{
					return start;
				}
			}
		}
		at
	}
}

fn read_into(
	file: &mut (impl Read + Seek),
	range: Range<u64>,
	buf: &mut Vec<u8>,
) -> io::Result<()> {
	file.seek(SeekFrom::Start(range.start))?;
	buf.resize((range.end - range.start) as usize, 0);
	file.read_exact(buf)
}

/// Keep the viewport well inside both edges. Prefer a complete first line,
/// but never expand the read to fit a giant (or unterminated) record.
fn window(file: &mut (impl Read + Seek), size: u64, focus: Range<u64>) -> io::Result<TextResponse> {
	let (codec, head) = Codec::sniff(file, size)?;
	let mut start = focus
		.start
		.saturating_sub((PAGE / 2) as u64)
		.min(size.saturating_sub(PAGE as u64))
		.max(head);
	// The client treats offsets 0..=3 as the beginning (possibly a BOM).
	if start > head && start <= 3 {
		start = 4;
	}
	let base = (start.saturating_sub(4) & !u64::from(codec.utf16)).max(head);
	let end = (start + PAGE as u64).min(size);
	let mut data = Vec::new();
	read_into(file, base..(end + 4).min(size), &mut data)?;
	let mut left = (start - base) as usize;
	while codec.floor(&data, left, true) != left {
		left += 1;
	}
	let right = codec.floor(&data, (end - base) as usize, true);
	let at = codec.floor(&data, (focus.start.max(head) - base) as usize, focus.is_empty());
	let mut clipped = start > head && !codec.text(&data[..left]).ends_with(['\r', '\n']);
	if clipped {
		let limit = (left + PAGE / 8).min(at);
		let first = codec.text(&data[left..codec.floor(&data, limit, true)]);
		if let Some(brk) = lines::next_break(first.as_bytes(), 0) {
			left += codec.raw_len(&first[..brk.end]);
			clipped = false;
		}
	}
	let at = base + at as u64;
	Ok(TextResponse {
		at: Some(at),
		end: if focus.is_empty() { at } else { focus.end },
		size,
		offset: base + left as u64,
		data: Bytes::from(data).slice(left..right),
		first_line: (start == head).then_some(0),
		utf16: codec.utf16,
		big_endian: codec.big_endian,
		clipped,
		..Default::default()
	})
}

/// Vim G needs the first nonblank, not a byte in the final viewport.
/// Each earlier nonblank supersedes the candidate in the suffix. This
/// needs only one backward pass even for a line with enormous indentation.
fn last_line(
	file: &mut std::fs::File,
	size: u64,
	cursor: u64,
	mut candidate: u64,
) -> io::Result<TextResponse> {
	let (codec, head) = Codec::sniff(file, size)?;
	let mut at = if cursor == 0 {
		if candidate != 0 {
			return Err(invalid());
		}
		candidate = size;
		size
	} else {
		if cursor <= head
			|| candidate < cursor
			|| candidate >= size
			|| codec.utf16 && (cursor | candidate) % 2 != 0
		{
			return Err(invalid());
		}
		cursor
	};
	let stop = at.saturating_sub(SCAN).max(head);
	let mut buf = Vec::new();
	while at > stop {
		let start = at.saturating_sub(BLOCK as u64).max(stop);
		let base = (start.saturating_sub(4) & !u64::from(codec.utf16)).max(head);
		read_into(file, base..at, &mut buf)?;
		let left = codec.floor(&buf, (start - base) as usize, true);
		let text = codec.text(&buf[left..]);
		let bytes = text.as_bytes();
		let brk = lines::last_break_before(bytes, bytes.len());
		let line = brk.as_ref().map_or(0, |r| r.end);
		if let Some(i) = bytes[line..]
			.iter()
			.position(|b| !matches!(*b, b' ' | b'\t'))
		{
			candidate = base + left as u64 + codec.raw_len(&text[..line + i]) as u64;
		} else if at == size && line < bytes.len() {
			// Vim stops on the last space or tab of a blank line. A final
			// newline instead creates an empty line whose position is EOF.
			candidate = size - if codec.utf16 { 2 } else { 1 };
		}
		at = base + left as u64;
		if brk.is_some() {
			return window(file, size, candidate..candidate);
		}
	}
	if at == head {
		return window(file, size, candidate..candidate);
	}
	Ok(TextResponse { next: Some(at), end: candidate, size, ..Default::default() })
}

#[derive(Clone, Copy)]
struct Position {
	at:    u64,
	line:  u64,
	cells: u64,
	tab:   u32,
}

impl Position {
	fn advance(&mut self, text: &str, raw_len: usize) {
		let bytes = text.as_bytes();
		let tail = if let Some(brk) = lines::last_break_before(bytes, bytes.len()) {
			self.line += lines::count(bytes) as u64;
			self.cells = 0;
			&text[brk.end..]
		} else {
			&text[..]
		};
		// Only the residue is needed for tab stops. A single line can
		// exceed u32::MAX cells; the bounded block never can.
		let residue = (self.cells % u64::from(self.tab)) as u32;
		let width = if tail.is_ascii() && !tail.contains('\t') {
			tail.len() as u64
		} else {
			u64::from(cells::col_from(tail, (0, residue), tail.len(), self.tab) - residue)
		};
		self.cells = self.cells.saturating_add(width);
		self.at += raw_len as u64;
	}
}

/// A checkpoint one block back suffices for the whole page. If a jump
/// lands immediately after an RPC boundary, let the normal deferred prefix
/// count supply the origin rather than guessing a clipped first column.
fn located(
	file: &mut std::fs::File,
	size: u64,
	at: u64,
	mut before: Position,
	codec: Codec,
	buf: &mut Vec<u8>,
) -> io::Result<TextResponse> {
	let mut page = window(file, size, at..at)?;
	if page.first_line.is_none() && before.at <= page.offset {
		read_into(file, before.at..page.offset, buf)?;
		before.advance(&codec.text(buf), buf.len());
		page.first_line = Some(before.line);
		page.cells = before.cells;
	}
	Ok(page)
}

/// Count line starts or locate a line and character column. One slice uses
/// constant memory; even a column spanning many slices carries only a count.
fn locate(
	file: &mut std::fs::File,
	size: u64,
	end: u64,
	mut pos: Position,
	mut target: Option<TextGoto>,
) -> io::Result<TextResponse> {
	let (codec, head) = Codec::sniff(file, size)?;
	if pos.at > end || codec.utf16 && pos.at % 2 != 0 && pos.at != size {
		return Err(invalid());
	}
	pos.at = pos.at.max(head);
	let mut before = pos;
	let stop = (pos.at + SCAN).min(end);
	let mut buf = Vec::new();
	while pos.at < stop {
		let limit = (pos.at + BLOCK as u64).min(stop);
		read_into(file, pos.at..(limit + 4).min(size), &mut buf)?;
		let n = codec.floor(&buf, (limit - pos.at) as usize, true);
		let text = codec.text(&buf[..n]);
		if let Some(goto) = &mut target {
			let bytes = text.as_bytes();
			let skip = goto.line.saturating_sub(pos.line);
			if skip <= bytes.len() as u64
				&& let Some(start) = lines::nth_end(bytes, skip as usize)
			{
				let brk = lines::next_break(bytes, start);
				let last = brk.as_ref().map_or(text.len(), |r| r.start);
				let line = &text[start..last];
				let chars = line.chars().count() as u64;
				if goto.column <= chars || brk.is_some() {
					let col = line
						.char_indices()
						.nth(goto.column.min(chars) as usize)
						.map_or(line.len(), |(i, _)| i);
					let at = pos.at + (codec.raw_len(&text[..start + col]).min(n) as u64);
					drop(text);
					return located(file, size, at, before, codec, &mut buf);
				}
				goto.column -= chars;
			}
		}
		before = pos;
		pos.advance(&text, n);
		if limit == stop {
			break;
		}
	}
	if end == stop && target.is_some() {
		return located(file, size, size, before, codec, &mut buf);
	}
	Ok(TextResponse {
		size,
		next: (stop < end).then_some(pos.at),
		line: pos.line,
		cells: pos.cells,
		column: target.map_or(0, |t| t.column),
		..Default::default()
	})
}

/// Search decoded blocks with the same matcher as the editor. Context on
/// both sides keeps word edges and regex line anchors off artificial cuts.
/// Starts belong to exactly one block, including during a reverse scan.
fn search(file: &mut std::fs::File, size: u64, find: TextFind) -> io::Result<TextResponse> {
	if find.pattern.is_empty()
		|| find.pattern.len() > MAX_PATTERN
		|| find.start > find.end
		|| find.match_end.is_some_and(|limit| limit < find.end)
	{
		return Err(invalid());
	}
	// The editor's byte regex assumes every match is a char range. Reject
	// byte-mode patterns that can violate that invariant on untrusted input.
	if find.regex && find.pattern.contains("(?") && find.pattern.contains('u') {
		regex::Regex::new(&find.pattern).map_err(|_| invalid())?;
	}
	let matcher = Matcher::new(&Query {
		pattern: find.pattern,
		case:    find.case_sensitive,
		regex:   find.regex,
		word:    find.word,
		within:  None,
	})
	.map_err(|_| invalid())?;
	let (codec, head) = Codec::sniff(file, size)?;
	let end = find.end.min(size).max(head);
	let start = find.start.max(head).min(end);
	let match_end = find.match_end.unwrap_or(end).min(size);
	let mut at = if find.back { end } else { start };
	let stop = if find.back {
		end.saturating_sub(SCAN).max(start)
	} else {
		(start + SCAN).min(end)
	};
	let mut buf = Vec::new();
	while at != stop {
		let (lo, hi) = if find.back {
			(at.saturating_sub(BLOCK as u64).max(stop), at)
		} else {
			(at, (at + BLOCK as u64).min(stop))
		};
		let base = (lo.saturating_sub(8) & !u64::from(codec.utf16)).max(head);
		let through = (hi + MAX_HIT as u64 + 8).min(size);
		read_into(file, base..through, &mut buf)?;
		let text = Rope::from(codec.text(&buf).as_ref());
		let local = |raw: u64| codec.local(&text, (raw.min(through) - base) as usize);
		let raw = |i| (base + codec.raw(&text, i) as u64).min(through);
		let mut from = local(lo);
		if raw(from) < lo {
			from += text.chars_at(from).next().map_or(0, char::len_utf8);
		}
		let bound = if match_end >= through {
			text.len()
		} else {
			local(match_end)
		};
		let mut best = None;
		for hit in matcher.matches(&text, from..bound) {
			let first = raw(hit.start);
			if first >= hi {
				break;
			}
			let last = raw(hit.end);
			if last - first <= MAX_HIT as u64 {
				best = Some(first..last);
				if !find.back {
					break;
				}
			}
		}
		if let Some(found) = best {
			return window(file, size, found);
		}
		at = if find.back { lo } else { hi };
	}
	let more = if find.back { at > start } else { at < end };
	Ok(TextResponse { next: more.then_some(at), size, ..Default::default() })
}

fn decode(page: TextResponse) -> io::Result<TextPage> {
	let at = page.at.ok_or_else(invalid)?;
	let len = page.data.len();
	if len > PAGE
		|| page.size > i64::MAX as u64
		|| page.offset > at
		|| at > page.end
		|| page.end > page.size
		|| page.end - page.offset > len as u64
		|| page.offset + len as u64 > page.size
		|| len == 0 && page.size > 3
		|| page.big_endian && !page.utf16
		|| page.utf16
			&& (page.offset < 2
				|| page.offset % 2 != 0
				|| len % 2 != 0 && page.offset + len as u64 != page.size)
		|| !valid_position(page.offset, page.first_line.unwrap_or(0), page.cells, MAX_TAB)
		|| page.first_line.is_none() && page.cells != 0
	{
		return Err(invalid());
	}
	let codec = Codec { utf16: page.utf16, big_endian: page.big_endian };
	let text = Rope::from(codec.text(&page.data).as_ref());
	let local = |absolute| {
		let raw = (absolute - page.offset) as usize;
		if raw == len {
			return Ok(text.len());
		}
		let local = codec.local(&text, raw);
		if codec.raw(&text, local) != raw {
			return Err(invalid());
		}
		Ok(local)
	};
	Ok(TextPage {
		offset: page.offset,
		size: page.size,
		utf16: page.utf16,
		first_line: page.first_line,
		first_column: if page.first_line.is_none() && page.clipped {
			u64::MAX
		} else {
			page.cells
		},
		focus: local(at)?..local(page.end)?,
		text,
	})
}

/// Resume bounded host work off the UI thread. The only state retained
/// across RPCs belongs to this read, not the path or another viewer.
fn request(
	reader: &Reader,
	mut request: TextRequest,
	canceled: &dyn Fn() -> bool,
) -> io::Result<TextResponse> {
	loop {
		if canceled() {
			return Err(io::ErrorKind::Interrupted.into());
		}
		let bytes = reader.query_cancelable(file_view::Op::Text(request.clone()), canceled)?;
		if bytes.len() > PAGE + 128 {
			return Err(invalid());
		}
		let response = TextResponse::decode(bytes).map_err(|_| invalid())?;
		if response.size > i64::MAX as u64
			|| response.at.is_some()
				&& !valid_position(
					response.offset,
					response.first_line.unwrap_or(0),
					response.cells,
					request.tab,
				) {
			return Err(invalid());
		}
		let Some(next) = response.next else {
			match request.op.as_ref().ok_or_else(invalid)? {
				Op::Find(find) => {
					if let Some(at) = response.at
						&& (at < find.start
							|| at >= find.end
							|| response.end <= at
							|| response.end > find.match_end.unwrap_or(find.end)
							|| response.end - at > MAX_HIT as u64)
					{
						return Err(invalid());
					}
				},
				Op::CountTo(end) => {
					let offset = (*end).min(response.size);
					if !valid_position(offset, response.line, response.cells, request.tab)
						|| response.line < request.line
						|| offset < request.cursor
						|| offset - request.cursor > SCAN + 3
						|| response.at.is_some()
						|| !response.data.is_empty()
					{
						return Err(invalid());
					}
				},
				Op::Page(at) => {
					let requested = (*at).min(response.size);
					if response
						.at
						.is_none_or(|actual| actual.abs_diff(requested) > 3)
						|| response.at != Some(response.end)
					{
						return Err(invalid());
					}
				},
				Op::LastLine(candidate) => {
					let end = if request.cursor == 0 {
						response.size
					} else {
						request.cursor
					};
					if response.at != Some(response.end)
						|| response.end < end.saturating_sub(SCAN + 3)
						|| (request.cursor != 0
							&& response.end >= request.cursor
							&& response.end != *candidate)
					{
						return Err(invalid());
					}
				},
				Op::Goto(_) => {
					if response.at != Some(response.end)
						|| response.end < request.cursor
						|| response.end - request.cursor > SCAN + 3
					{
						return Err(invalid());
					}
				},
			}
			return Ok(response);
		};
		if next >= response.size || response.at.is_some() || !response.data.is_empty() {
			return Err(invalid());
		}
		match request.op.as_mut().ok_or_else(invalid)? {
			Op::Find(find) => {
				let step = if find.back {
					find.end.min(response.size).checked_sub(next)
				} else {
					next.checked_sub(find.start)
				};
				if next <= find.start
					|| next >= find.end
					|| !matches!(step, Some(n) if (SCAN..=SCAN+3).contains(&n))
				{
					return Err(invalid());
				}
				if find.back {
					find.end = next;
				} else {
					find.start = next;
				}
			},
			Op::LastLine(candidate) => {
				let end = if request.cursor == 0 {
					response.size
				} else {
					request.cursor
				};
				if next == 0
					|| !(SCAN..=SCAN + 3).contains(&end.saturating_sub(next))
					|| response.end < next
					|| response.end >= response.size
					|| response.end >= end && response.end != *candidate
				{
					return Err(invalid());
				}
				request.cursor = next;
				*candidate = response.end;
			},
			Op::Goto(_) | Op::CountTo(_) => {
				if !(SCAN - 3..=SCAN + 3).contains(&next.saturating_sub(request.cursor))
					|| !valid_position(next, response.line, response.cells, request.tab)
					|| response.line < request.line
					|| response.line - request.line > next - request.cursor
					|| matches!(request.op, Some(Op::CountTo(end)) if next >= end)
				{
					return Err(invalid());
				}
				request.cursor = next;
				request.line = response.line;
				request.cells = response.cells;
				if let Some(Op::Goto(target)) = &mut request.op {
					if response.column > target.column || response.line > target.line {
						return Err(invalid());
					}
					target.column = response.column;
				}
			},
			Op::Page(_) => return Err(invalid()),
		}
	}
}

/// Previous first excludes matches crossing the caret. On wrap the last
/// hit may itself straddle the caret, so retry from the full scope's end.
fn find_intervals(range: Range<u64>, from: u64, back: bool) -> [(Range<u64>, u64); 2] {
	let from = from.clamp(range.start, range.end);
	let end = range.end;
	if back {
		let first = from.saturating_sub(MAX_HIT as u64).max(range.start);
		let wrap = if from == end { end..end } else { first..end };
		[(range.start..from, from), (wrap, end)]
	} else {
		[(from..end, end), (range.start..from, end)]
	}
}

impl TextSource for Reader {
	fn size(&self) -> u64 {
		self.len()
	}

	fn read(
		&self,
		target: &PageTarget,
		tab: u32,
		canceled: &dyn Fn() -> bool,
	) -> io::Result<Option<TextPage>> {
		let run =
			|op| request(self, TextRequest { op: Some(op), tab, ..Default::default() }, canceled);
		let response = match target {
			PageTarget::Jump(at) | PageTarget::Scroll(at) => run(Op::Page(*at))?,
			PageTarget::LastLine => run(Op::LastLine(0))?,
			PageTarget::Goto(line, column) => {
				run(Op::Goto(TextGoto { line: *line, column: u64::from(*column) }))?
			},
			PageTarget::Find { query, from, back } => {
				let range = query
					.within
					.as_ref()
					.map_or(0..self.len(), |r| r.start as u64..r.end as u64);
				if range.start > range.end || range.end > i64::MAX as u64 {
					return Err(invalid());
				}
				for (interval, bound) in find_intervals(range, *from, *back) {
					if interval.is_empty() {
						continue;
					}
					let response = run(Op::Find(TextFind {
						start:          interval.start,
						end:            interval.end,
						match_end:      Some(bound),
						back:           *back,
						pattern:        query.pattern.clone(),
						regex:          query.regex,
						word:           query.word,
						case_sensitive: query.case,
					}))?;
					if response.at.is_some() {
						return decode(response).map(Some);
					}
				}
				return Ok(None);
			},
			PageTarget::Cancel => return Err(io::ErrorKind::Interrupted.into()),
		};
		decode(response).map(Some)
	}

	fn line(&self, offset: u64, tab: u32, canceled: &dyn Fn() -> bool) -> io::Result<(u64, u64)> {
		let req = TextRequest { op: Some(Op::CountTo(offset)), tab, ..Default::default() };
		let response = request(self, req, canceled)?;
		Ok((response.line, response.cells))
	}
}

#[cfg(test)]
mod tests {
	use std::io::{Cursor, Write as _};

	use tempfile::NamedTempFile;

	use super::*;

	fn query(file: &NamedTempFile, op: Op) -> TextResponse {
		let bytes = serve(file.path(), TextRequest { op: Some(op), ..Default::default() }).unwrap();
		TextResponse::decode(bytes).unwrap()
	}

	/// The read can already include an append when its watch notification
	/// arrives. The viewport starts inside the preceding oversized record.
	#[test]
	fn a_refresh_keeps_the_jump_and_match_below_a_clipped_record() {
		use stencil_code::{CodeView, Document, FileMeta, Kind, Layout, paged::Landing};
		use stencil_thread::Wake;

		let mut file = NamedTempFile::new().unwrap();
		file.as_file_mut().seek(SeekFrom::Start(131_072)).unwrap();
		file.write_all(b"\nneedle\nappended\n").unwrap();
		let size = file.as_file().metadata().unwrap().len();
		for (landing, op, expected) in [
			(Landing::Jump, Op::Goto(TextGoto { line: 1, column: 0 }), 131_073..131_073),
			(
				Landing::Find,
				Op::Find(TextFind { pattern: "needle".into(), end: size, ..Default::default() }),
				131_073..131_079,
			),
		] {
			let mut ui = stencil_ui::Document::new();
			let body = ui.body();
			let mut view = CodeView::mount(&mut ui, body, Layout::Block);
			let meta = FileMeta::new("log", Kind::Code, size, Default::default(), false);
			let mut doc = Document::new(Rope::new(), meta, &Wake::Noop);
			view.begin_pages(&mut ui, size);
			view.install_page(&mut ui, &mut doc, landing, decode(query(&file, op)).unwrap());
			assert_eq!(view.page_selection(&doc).range(), expected);
			if landing == Landing::Find {
				file.write_all(b"new record\n").unwrap();
			}
			let PageTarget::Scroll(at) =
				view.refresh_target(&doc, file.as_file().metadata().unwrap().len())
			else {
				panic!("a watch refresh must not move the destination to EOF");
			};
			let page = decode(query(&file, Op::Page(at))).unwrap();
			view.install_page(&mut ui, &mut doc, Landing::Scroll, page);
			assert_eq!(view.page_selection(&doc).range(), expected);
		}
	}

	#[test]
	fn bom_logs_map_search_and_goto_to_original_bytes() {
		for big in [false, true] {
			let mut file = NamedTempFile::new().unwrap();
			for unit in "\u{feff}a界\u{10400}\r\n[ERROR]\rdone".encode_utf16() {
				file
					.write_all(&if big {
						unit.to_be_bytes()
					} else {
						unit.to_le_bytes()
					})
					.unwrap();
			}
			let head = decode(query(&file, Op::Page(0))).unwrap();
			assert!(head.utf16);
			assert_eq!(head.offset, 2);
			assert_eq!(head.text, "a界\u{10400}\r\n[ERROR]\rdone");
			let inside = decode(query(&file, Op::Page(9))).unwrap();
			assert_eq!(inside.focus, 4..4);
			let found = query(
				&file,
				Op::Find(TextFind {
					pattern: "[error]".into(),
					word: true,
					end: u64::MAX,
					..Default::default()
				}),
			);
			assert_eq!((found.at, found.end), (Some(14), 28));
			let page = decode(found).unwrap();
			assert_eq!(page.text.text(page.focus), "[ERROR]");
			assert_eq!(query(&file, Op::Goto(TextGoto { line: 0, column: 3 })).at, Some(10));
			assert_eq!(query(&file, Op::Goto(TextGoto { line: 2, column: 1 })).at, Some(32));
			let count = query(&file, Op::CountTo(30));
			assert_eq!((count.line, count.cells), (2, 0));
		}
	}

	#[test]
	fn incomplete_utf16_at_live_eof_keeps_each_original_unit() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"\xff\xfeA\0\0\xd8B").unwrap();
		let page = decode(query(&file, Op::Page(u64::MAX))).unwrap();
		assert_eq!(page.text, "A\u{fffd}\u{fffd}");
		assert_eq!(page.focus, 7..7);
		assert_eq!(page.size, 7);
	}

	#[test]
	fn page_edges_preserve_bom_crlf_and_surrogates() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"\xef\xbb\xbfhello").unwrap();
		let head = decode(query(&file, Op::Page(0))).unwrap();
		assert_eq!((head.offset, head.text.to_string()), (3, "hello".into()));
		for pair in ["\r\n", "\u{10400}"] {
			let mut file = NamedTempFile::new().unwrap();
			file.write_all(b"\xff\xfe").unwrap();
			file.write_all(&[b'a', 0].repeat(PAGE / 2 - 1)).unwrap();
			for unit in pair.encode_utf16() {
				file.write_all(&unit.to_le_bytes()).unwrap();
			}
			file.write_all(&[b'b', 0].repeat(PAGE / 2)).unwrap();
			let head = query(&file, Op::Page(0));
			assert_eq!(head.data.len(), PAGE - 2);
			let tail = decode(query(&file, Op::Page(u64::MAX))).unwrap();
			assert!(tail.text.to_string().chars().all(|c| c == 'b'));
		}
	}

	#[test]
	fn clipped_left_edges_do_not_begin_on_lf_or_a_utf8_continuation() {
		for (pair, cut) in [("\r\n", 1), ("界", 2)] {
			let mut file = NamedTempFile::new().unwrap();
			file.write_all(&[b'A'; 100]).unwrap();
			file.write_all(pair.as_bytes()).unwrap();
			file
				.write_all(&vec![b'b'; PAGE - (pair.len() - cut)])
				.unwrap();
			let page = query(&file, Op::Page(u64::MAX));
			assert_eq!(page.offset, 100 + pair.len() as u64);
			assert!(page.data.iter().all(|&b| b == b'b'));
		}
	}

	#[test]
	fn split_utf8_and_utf16_characters_preserve_goto_across_blocks() {
		for utf16 in [false, true] {
			let mut file = NamedTempFile::new().unwrap();
			let prefix = if utf16 { BLOCK / 2 - 2 } else { BLOCK - 1 };
			if utf16 {
				file.write_all(b"\xff\xfe").unwrap();
				file.write_all(&[b'x', 0].repeat(prefix)).unwrap();
				for unit in "\u{10400}tail".encode_utf16() {
					file.write_all(&unit.to_le_bytes()).unwrap();
				}
			} else {
				file.write_all(&vec![b'x'; prefix]).unwrap();
				file.write_all("\u{10400}tail".as_bytes()).unwrap();
			}
			let at = BLOCK as u64 + if utf16 { 2 } else { 3 };
			let got = query(&file, Op::Goto(TextGoto { line: 0, column: prefix as u64 + 1 }));
			assert_eq!(got.at, Some(at));
			let hit = query(
				&file,
				Op::Find(TextFind {
					pattern: "\u{10400}tail".into(),
					end: u64::MAX,
					..Default::default()
				}),
			);
			assert_eq!(hit.at, Some(at - 4));
			let page = decode(hit).unwrap();
			assert_eq!(page.text.text(page.focus), "\u{10400}tail");
		}
	}

	#[test]
	fn delayed_counts_distinguish_clipped_and_complete_first_records() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(&vec![b'a'; 2 * PAGE]).unwrap();
		let tail = decode(query(&file, Op::Page(u64::MAX))).unwrap();
		assert_eq!((tail.first_line, tail.first_column), (None, u64::MAX));
		file.seek(SeekFrom::Start(PAGE as u64 - 1)).unwrap();
		file.write_all(b"\r").unwrap();
		let tail = decode(query(&file, Op::Page(u64::MAX))).unwrap();
		assert_eq!((tail.first_line, tail.first_column), (None, 0));
	}

	#[test]
	fn clipped_positions_use_requested_tab_stops_through_block_boundaries() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"\t").unwrap();
		file.write_all(&vec![b'x'; BLOCK - 1]).unwrap();
		file.write_all(b"\t").unwrap();
		file.write_all(&vec![b'y'; 2 * PAGE]).unwrap();
		let read = |op| {
			let req = TextRequest { op: Some(op), tab: 8, ..Default::default() };
			TextResponse::decode(serve(file.path(), req).unwrap()).unwrap()
		};
		let point = read(Op::CountTo(BLOCK as u64 + 1));
		assert_eq!((point.line, point.cells), (0, BLOCK as u64 + 8));
		let page = read(Op::Goto(TextGoto { line: 0, column: (BLOCK + PAGE) as u64 }));
		assert_eq!(page.cells, page.offset + 7);
		let req = TextRequest { op: Some(Op::CountTo(1)), tab: u32::MAX, ..Default::default() };
		assert!(serve(file.path(), req).is_err());
	}

	#[test]
	fn last_line_reaches_the_first_nonblank_of_an_oversized_record() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"head\r\n \t").unwrap();
		file.write_all(&vec![b'x'; BLOCK + PAGE]).unwrap();
		let page = query(&file, Op::LastLine(0));
		assert_eq!(page.at, Some(8));
		assert!(page.data.len() <= PAGE);
		file.write_all(b"\r\n\t  ").unwrap();
		let tail = query(&file, Op::LastLine(0));
		assert_eq!(tail.at, Some(tail.size - 1));
		file.write_all(b"\n").unwrap();
		let empty = query(&file, Op::LastLine(0));
		assert_eq!(empty.at, Some(empty.size));
	}

	#[test]
	fn last_line_preserves_utf16_and_whitespace_across_reverse_blocks() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"\xfe\xff\0a\0\r").unwrap();
		file.write_all(&[0, b' '].repeat(BLOCK / 2 + 1)).unwrap();
		for unit in "\u{10400}text".encode_utf16() {
			file.write_all(&unit.to_be_bytes()).unwrap();
		}
		let tail = query(&file, Op::LastLine(0));
		assert_eq!(tail.at, Some(BLOCK as u64 + 8));
		let page = decode(tail).unwrap();
		assert_eq!(page.text.text(page.focus.start..page.text.len()), "\u{10400}text");
	}

	#[test]
	fn last_line_carries_a_distant_first_nonblank_across_scan_slices() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"head\r\n").unwrap();
		let block = vec![b' '; BLOCK];
		for _ in 0..=SCAN / BLOCK as u64 {
			file.write_all(&block).unwrap();
		}
		let at = file.stream_position().unwrap();
		file.write_all(b"Z").unwrap();
		let first = query(&file, Op::LastLine(0));
		assert!(first.data.is_empty());
		let req = TextRequest {
			op: Some(Op::LastLine(first.end)),
			cursor: first.next.unwrap(),
			..Default::default()
		};
		let tail = TextResponse::decode(serve(file.path(), req).unwrap()).unwrap();
		assert_eq!(tail.at, Some(at));
	}

	#[test]
	fn clipped_columns_count_display_cells_while_goto_counts_characters() {
		let mut file = NamedTempFile::new().unwrap();
		write!(file, "head\rx\t界{}", "z".repeat(120_000)).unwrap();
		let page = decode(query(&file, Op::Goto(TextGoto { line: 1, column: 70_000 }))).unwrap();
		assert_eq!(page.first_line, Some(1));
		assert_eq!(page.first_column + page.focus.start as u64, 70_003);
		let count = query(&file, Op::CountTo(page.offset));
		assert_eq!((count.line, count.cells), (1, page.first_column));
	}

	#[test]
	fn lone_cr_and_split_crlf_count_once_across_blocks_and_scan_slices() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"a\rb\nc").unwrap();
		file.seek(SeekFrom::Start(BLOCK as u64 - 1)).unwrap();
		file.write_all(b"\r\nZ").unwrap();
		file.seek(SeekFrom::Start(SCAN - 1)).unwrap();
		file.write_all(b"\r\nW").unwrap();
		for (line, at) in [(1, 2), (2, 4), (3, BLOCK as u64 + 1)] {
			assert_eq!(query(&file, Op::Goto(TextGoto { line, column: 0 })).at, Some(at));
		}
		assert_eq!(query(&file, Op::CountTo(BLOCK as u64)).line, 2);
		let first = query(&file, Op::CountTo(u64::MAX));
		let bytes = serve(file.path(), TextRequest {
			op:     Some(Op::CountTo(u64::MAX)),
			cursor: first.next.unwrap(),
			line:   first.line,
			cells:  first.cells,
			tab:    4,
		})
		.unwrap();
		let tail = TextResponse::decode(bytes).unwrap();
		assert_eq!((tail.line, tail.cells), (4, 1));
	}

	#[test]
	fn remote_search_uses_the_editors_word_edges_and_line_context() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b" [ERROR] \ra\nb\rend").unwrap();
		let search = |pattern: &str, regex| {
			query(
				&file,
				Op::Find(TextFind {
					pattern: pattern.into(),
					regex,
					word: true,
					end: u64::MAX,
					..Default::default()
				}),
			)
			.at
		};
		assert_eq!(search("[error]", false), Some(1));
		assert_eq!(search("^a$", true), Some(10));
		assert_eq!(search(r"a\sb", true), None);
		assert_eq!(search("a\nb", false), Some(10));
	}

	#[test]
	fn previous_excludes_a_crossing_hit_until_wrap() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"foo ... foo").unwrap();
		let find = |size| {
			find_intervals(0..size, 1, true)
				.into_iter()
				.find_map(|(range, bound)| {
					query(
						&file,
						Op::Find(TextFind {
							pattern: "foo".into(),
							back: true,
							start: range.start,
							end: range.end,
							match_end: Some(bound),
							..Default::default()
						}),
					)
					.at
				})
		};
		assert_eq!(find(11), Some(8));
		assert_eq!(find(3), Some(0));
	}

	#[test]
	fn invalid_peer_offsets_counts_and_partial_code_units_are_rejected() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"\xff\xfeA\x00B\x00").unwrap();
		let page = query(&file, Op::Page(0));
		assert!(decode(TextResponse { size: u64::MAX, ..page.clone() }).is_err());
		assert!(decode(TextResponse { at: Some(3), end: 3, ..page.clone() }).is_err());
		assert!(decode(TextResponse { cells: u64::MAX, ..page.clone() }).is_err());
		assert!(decode(TextResponse { first_line: Some(3), ..page }).is_err());
		let request = TextRequest { op: Some(Op::CountTo(10)), line: u64::MAX, ..Default::default() };
		assert!(serve(file.path(), request).is_err());
		let unsafe_match = TextFind {
			pattern: r"(?-u:\x80)".into(),
			regex: true,
			word: true,
			end: u64::MAX,
			..Default::default()
		};
		let req = TextRequest { op: Some(Op::Find(unsafe_match)), ..Default::default() };
		assert!(serve(file.path(), req).is_err());
	}

	#[test]
	fn first_screen_reads_only_a_window() {
		let mut input = Cursor::new(b"entry\n".repeat(200_000));
		let page = window(&mut input, 1_200_000, 0..0).unwrap();
		assert!(input.position() <= 128 * 1024);
		assert!(page.data.starts_with(b"entry\n"));
		assert!(page.data.len() < 128 * 1024);
		assert_eq!(page.offset, 0);
	}

	#[test]
	fn end_jump_append_and_truncation_above_two_gib() {
		let mut file = NamedTempFile::new().unwrap();
		file.seek(SeekFrom::Start(3 << 30)).unwrap();
		file.write_all(b"first\n").unwrap();
		let tail = query(&file, Op::Page(u64::MAX));
		assert!(tail.offset > 1 << 31);
		assert!(tail.data.ends_with(b"first\n"));
		file.write_all(b"last").unwrap();
		let grown = query(&file, Op::Page(u64::MAX));
		assert!(grown.data.ends_with(b"first\nlast"));
		file.as_file().set_len(0).unwrap();
		std::fs::write(file.path(), "rotated").unwrap();
		let short = query(&file, Op::Page(tail.offset));
		assert_eq!(short.offset, 0);
		assert_eq!(short.data.as_ref(), b"rotated");
	}

	#[test]
	fn oversized_line_keeps_character_boundaries_and_goto_columns() {
		let mut file = NamedTempFile::new().unwrap();
		writeln!(file, "head").unwrap();
		let text = "文".repeat(100_000);
		write!(file, "{text}\r\nnext").unwrap();
		let page = query(&file, Op::Goto(TextGoto { line: 1, column: 50_000 }));
		assert_eq!(page.at, Some(150_005));
		assert!(page.data.len() < 128 * 1024);
		assert!(
			std::str::from_utf8(&page.data)
				.unwrap()
				.chars()
				.all(|c| c == '文')
		);
		let clamped = query(&file, Op::Goto(TextGoto { line: 1, column: u64::MAX }));
		assert_eq!(clamped.at, Some(300_005));
		let next = query(&file, Op::Goto(TextGoto { line: 2, column: 2 }));
		assert_eq!(next.at, Some(300_009));
	}

	#[test]
	fn search_crosses_a_read_boundary_in_both_directions() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(&vec![b' '; BLOCK - 2]).unwrap();
		file.write_all(b"FiNd42\nfind42xx\nfind43").unwrap();
		let mut find = TextFind {
			pattern: "find[0-9]+".into(),
			regex: true,
			word: true,
			end: u64::MAX,
			..Default::default()
		};
		let first = query(&file, Op::Find(find.clone()));
		assert_eq!(first.at, Some(BLOCK as u64 - 2));
		assert_eq!(first.end, BLOCK as u64 + 4);
		find.start = first.end;
		let second = query(&file, Op::Find(find.clone()));
		assert_eq!(second.at, Some(BLOCK as u64 + 14));
		find.back = true;
		find.start = 0;
		find.end = second.at.unwrap();
		assert_eq!(query(&file, Op::Find(find)).at, first.at);
	}

	#[test]
	fn counting_resumes_at_the_exact_scan_boundary() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"a\nb\n").unwrap();
		file.seek(SeekFrom::Start(SCAN - 1)).unwrap();
		file.write_all(b"\n\nlast").unwrap();
		let first = query(&file, Op::CountTo(u64::MAX));
		assert_eq!((first.next, first.line), (Some(SCAN), 3));
		let bytes = serve(file.path(), TextRequest {
			op:     Some(Op::CountTo(u64::MAX)),
			cursor: SCAN,
			line:   first.line,
			cells:  first.cells,
			tab:    4,
		})
		.unwrap();
		let second = TextResponse::decode(bytes).unwrap();
		assert_eq!((second.next, second.line), (None, 4));
	}

	#[test]
	fn clipped_utf8_and_invalid_input_do_not_shift_offsets() {
		let mut data = vec![b'a'; PAGE - 1];
		data.extend_from_slice("文".as_bytes());
		data.extend_from_slice(b"\xffend");
		let size = data.len() as u64;
		let mut cursor = Cursor::new(data);
		let head = window(&mut cursor, size, 0..0).unwrap();
		assert_eq!(head.data.len(), PAGE - 1);
		let tail = decode(window(&mut cursor, size, size - 3..size).unwrap()).unwrap();
		assert_eq!(tail.text.text(tail.focus), "end");
		assert_eq!(tail.offset + tail.text.len() as u64, size);
	}

	#[test]
	fn reverse_search_keeps_matches_straddling_a_continuation() {
		let mut file = NamedTempFile::new().unwrap();
		file.write_all(b"xxneedle").unwrap();
		let find = TextFind {
			pattern: "needle".into(),
			back: true,
			end: 4,
			match_end: Some(8),
			..Default::default()
		};
		assert_eq!(query(&file, Op::Find(find)).at, Some(2));
	}
	#[test]
	fn rejects_non_regular_files_and_oversized_queries() {
		let dir = tempfile::tempdir().unwrap();
		assert!(
			serve(dir.path(), TextRequest { op: Some(Op::Page(0)), ..Default::default() }).is_err()
		);
		let file = NamedTempFile::new().unwrap();
		let find = TextFind { pattern: "a".repeat(65_536), ..Default::default() };
		assert!(
			serve(file.path(), TextRequest { op: Some(Op::Find(find)), ..Default::default() })
				.is_err()
		);
	}
}
