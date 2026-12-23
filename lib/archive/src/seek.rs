//! One-shot archive browsing over a seekable input. ZIP and plain TAR skip
//! payloads when listing. Other codecs need a contiguous input; bound that
//! allocation separately from the decompressed output.

use std::io::{self, Read, Seek, SeekFrom};

use crate::{Archive, Entry, EntryKind, Error, Format, Inner, Limits, tar, util, zip};

/// The directory or the uncompressed bytes of the requested file.
pub enum Output {
	/// Metadata in archive order, without payloads.
	Listing {
		/// Detected container format.
		format:  Format,
		/// Members in archive order.
		entries: Vec<Entry>,
	},
	/// Exactly one member's bytes.
	Member(Vec<u8>),
}

/// Bounds for the compressed input to a slice-based codec and for metadata
/// scanned while indexing (a ZIP directory or TAR headers, respectively).
const MAX_INPUT: usize = 256 << 20;
pub(crate) const MAX_INDEX: usize = 64 << 20;

fn io_error(err: io::Error) -> Error {
	Error::Malformed(err.to_string())
}

pub(crate) fn too_large() -> Error {
	Error::TooLarge(stencil_i18n::tr!("error.it_exceeds_the_size_limit").into_owned())
}

/// A slice and a file expose the same parser input. File-backed slices last
/// until the next read, so indexers retain only decoded metadata.
pub(crate) trait Source {
	fn len(&self) -> usize;
	fn at(&mut self, start: usize, len: usize) -> Result<&[u8], Error>;
}

impl Source for &[u8] {
	fn len(&self) -> usize {
		<[u8]>::len(self)
	}

	fn at(&mut self, start: usize, len: usize) -> Result<&[u8], Error> {
		self
			.get(start..)
			.and_then(|tail| tail.get(..len))
			.ok_or_else(|| Error::Malformed("archive ends early".into()))
	}
}

pub(crate) struct Reader<R> {
	file:   R,
	len:    usize,
	buf:    Vec<u8>,
	budget: usize,
}

impl<R: Read + Seek> Source for Reader<R> {
	fn len(&self) -> usize {
		self.len
	}

	fn at(&mut self, start: usize, len: usize) -> Result<&[u8], Error> {
		self.budget = self.budget.checked_sub(len).ok_or_else(too_large)?;
		if start > self.len || len > self.len - start {
			return Err(Error::Malformed("archive ends early".into()));
		}
		self
			.file
			.seek(SeekFrom::Start(start as u64))
			.map_err(io_error)?;
		self.buf.resize(len, 0);
		self.file.read_exact(&mut self.buf).map_err(io_error)?;
		Ok(&self.buf)
	}
}

impl<R: Read + Seek> Reader<R> {
	/// Read the last requested range without retaining the index scratch buffer.
	pub(crate) fn payload(mut self, offset: usize, len: usize) -> Result<Vec<u8>, Error> {
		self.budget = MAX_INPUT;
		self.buf = Vec::new();
		self.at(offset, len)?;
		Ok(self.buf)
	}
}

/// ZIP and plain TAR indexers skip unselected payloads entirely. Only the
/// requested entry counts toward output limits, not the declared sum of
/// unrelated entries. The index still has byte and entry-count budgets.
pub(crate) const fn index_limits(limits: Limits) -> Limits {
	Limits { max_total_size: u64::MAX, ..limits }
}

/// Lists `file` or reads one exact, normalized regular-file name. A duplicate
/// name selects the last entry, as in the archive viewer's folder tree.
pub fn read(
	file: &mut (impl Read + Seek),
	name: &str,
	member: Option<&str>,
	password: Option<&str>,
	limits: Limits,
) -> Result<Output, Error> {
	let len =
		usize::try_from(file.seek(SeekFrom::End(0)).map_err(io_error)?).map_err(|_| too_large())?;
	let mut source = Reader { file, len, buf: Vec::new(), budget: MAX_INDEX };
	// Commit to the seek path only on positive signatures. Suffix-only
	// hints are resolved below after checking the full input (including SFX).
	let mut format = Format::sniff_head(source.at(0, len.min(512))?);
	if format.is_none() && len > 512 {
		format = Format::sniff_head(source.at(0, len.min(crate::iso::SNIFF_LEN))?);
	}
	if format == Some(Format::Tar) {
		return tar::query(source, member, limits);
	}
	if format == Some(Format::Zip) || (format.is_none() && zip::has_directory(&mut source)?) {
		return zip::query(source, member, password, limits);
	}
	let bytes = source.payload(0, len)?;
	let format = Format::detect(name, &bytes).ok_or_else(|| Error::Unsupported(name.into()))?;
	let mut archive = Archive::open_with_password(&bytes, format, limits, password)?;
	// A stream without an embedded name still has a stable member identity.
	if let [entry] = archive.entries.as_mut_slice()
		&& entry.path.is_empty()
		&& entry.kind == EntryKind::File
	{
		let leaf = name.rsplit(['/', '\\']).next().unwrap_or_default();
		entry.path = leaf
			.rsplit_once('.')
			.map(|(stem, _)| stem)
			.filter(|stem| !stem.is_empty())
			.unwrap_or("content")
			.to_owned();
	}
	let Some(path) = member else {
		return Ok(Output::Listing { format, entries: archive.entries });
	};
	let entry = find(&archive.entries, path)?;
	if let Inner::Single { data, compressed_len } = &mut archive.inner {
		util::check_ratio_and_size(*compressed_len, data.len() as u64, limits, path)?;
		return Ok(Output::Member(std::mem::take(data)));
	}
	let data = archive.read_entry_with_password(entry, limits, password)?;
	Ok(Output::Member(data.into_owned()))
}

pub(crate) fn find<'a>(entries: &'a [Entry], path: &str) -> Result<&'a Entry, Error> {
	entries
		.iter()
		.rev()
		.find(|e| e.kind != EntryKind::Directory && e.path == path)
		.filter(|e| e.kind == EntryKind::File)
		.ok_or_else(|| Error::NotFound(path.to_owned()))
}
