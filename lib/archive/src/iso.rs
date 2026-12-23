//! ISO 9660 disc image reader supporting Primary Volume Descriptors, Joliet
//! UTF-16BE Supplementary Volume Descriptors, Rock Ridge SUSP extensions
//! (`SP`, `CE`, `NM`, `PX`, `SL`, `ST`), multi-extent and interleaved files,
//! cycle detection, and resource [`Limits`].

use std::{
	borrow::Cow,
	collections::{BTreeMap, BTreeSet},
};

use crate::{
	Entry, EntryKind, Error, Limits, Method, normalize_path,
	util::{
		check_entry_count, check_entry_size, check_total_size, civil_to_unix, decode_utf16be, u16_be,
		u16_le, u32_be, u32_le,
	},
};

const SECTOR_SIZE: usize = 2048;
const VD_START: usize = 16 * SECTOR_SIZE;
pub(crate) const SNIFF_LEN: usize = VD_START + 6;
const MAX_DIR_DEPTH: usize = 256;
const MAX_SUSP_CONT: usize = 32;

/// Returns whether `bytes` contains the ISO 9660 `CD001` signature at sector
/// 16.
pub fn sniff(bytes: &[u8]) -> bool {
	bytes.get(VD_START + 1..SNIFF_LEN) == Some(b"CD001")
}

#[derive(Clone)]
struct IsoExtent {
	start:               usize,
	size:                usize,
	file_unit_size:      usize,
	interleave_gap_size: usize,
}

#[derive(Clone)]
struct IsoRecord<'a> {
	extent:          u32,
	size:            u32,
	ext_attr_blocks: u8,
	modified:        Option<i64>,
	flags:           u8,
	file_unit_size:  u8,
	interleave_gap:  u8,
	identifier:      &'a [u8],
	system_use:      &'a [u8],
}

struct IsoVolume<'a> {
	block_size:      usize,
	root:            IsoRecord<'a>,
	joliet:          bool,
	rock_ridge_root: Option<IsoRecord<'a>>,
}

struct SuspData {
	name:       Option<String>,
	symlink:    Option<String>,
	relocation: bool,
}

#[derive(Clone)]
struct IsoEntryData {
	path:    String,
	kind:    EntryKind,
	size:    u64,
	extents: Vec<IsoExtent>,
}

/// Opened ISO 9660 disc image.
pub struct IsoArchive<'a> {
	bytes:      &'a [u8],
	block_size: usize,
	records:    Vec<IsoEntryData>,
}

impl<'a> IsoArchive<'a> {
	/// Opens an ISO 9660 image from `bytes`, enforcing `limits`.
	pub(crate) fn open(bytes: &'a [u8], limits: Limits) -> Result<(Self, Vec<Entry>), Error> {
		let volume = read_volume(bytes)?;

		struct Work<'a> {
			record:    IsoRecord<'a>,
			parent:    String,
			depth:     usize,
			ancestors: Vec<(u32, u32)>,
		}

		let mut map: BTreeMap<String, (Entry, IsoEntryData)> = BTreeMap::new();
		let mut work = vec![Work {
			ancestors: vec![(volume.root.extent, volume.root.size)],
			record:    volume.root,
			parent:    String::new(),
			depth:     0,
		}];
		let mut susp_skip: Option<usize> = None;
		let mut total_size = 0u64;

		while let Some(dir) = work.pop() {
			if dir.depth > MAX_DIR_DEPTH {
				return Err(Error::Malformed("ISO 9660 directory depth exceeded".into()));
			}
			let dir_records = read_directory_records(bytes, &dir.record, volume.block_size, limits)?;
			if dir.depth == 0 {
				susp_skip = root_susp_skip(&dir_records);
			}

			let mut idx = 0usize;
			while idx < dir_records.len() {
				let rec = &dir_records[idx];
				if rec.identifier.len() == 1 && matches!(rec.identifier[0], 0 | 1) {
					idx += 1;
					continue;
				}
				let mut parts = vec![rec];
				if rec.flags & 0x80 != 0 {
					if rec.flags & 0x02 != 0 {
						return Err(Error::Malformed("ISO 9660 multi-extent directory".into()));
					}
					while parts.last().is_some_and(|p| p.flags & 0x80 != 0) {
						idx += 1;
						let next = dir_records.get(idx).ok_or_else(|| {
							Error::Malformed("unterminated ISO 9660 multi-extent file".into())
						})?;
						if next.identifier != rec.identifier {
							return Err(Error::Malformed(
								"non-contiguous ISO 9660 multi-extent file".into(),
							));
						}
						parts.push(next);
					}
				}
				idx += 1;

				let susp = parse_susp(bytes, rec, susp_skip, volume.block_size)?;
				if susp.relocation {
					return Err(Error::Unsupported("Rock Ridge relocated directory".into()));
				}
				let raw_name = match susp.name {
					Some(name) => name,
					None => decode_identifier(rec.identifier, volume.joliet)?,
				};
				let joined = if dir.parent.is_empty() {
					raw_name
				} else {
					format!("{}/{raw_name}", dir.parent)
				};
				let path = normalize_path(&joined);
				if path.is_empty() {
					continue;
				}

				if let Some(link_target) = susp.symlink {
					check_entry_count(map.len() + 1, limits)?;
					let entry = Entry::new(
						path.clone(),
						EntryKind::Symlink,
						0,
						None,
						Method::Stored,
						false,
						rec.modified,
						Some(link_target),
						0,
					);
					let data = IsoEntryData {
						path:    path.clone(),
						kind:    EntryKind::Symlink,
						size:    0,
						extents: Vec::new(),
					};
					map.insert(path, (entry, data));
					continue;
				}

				let is_dir = rec.flags & 0x02 != 0;
				if is_dir {
					check_entry_count(map.len() + 1, limits)?;
					let entry = Entry::new(
						path.clone(),
						EntryKind::Directory,
						0,
						None,
						Method::Stored,
						false,
						rec.modified,
						None,
						0,
					);
					let data = IsoEntryData {
						path:    path.clone(),
						kind:    EntryKind::Directory,
						size:    0,
						extents: Vec::new(),
					};
					map.insert(path.clone(), (entry, data));

					let child_key = (rec.extent, rec.size);
					if dir.ancestors.contains(&child_key) {
						return Err(Error::Malformed(format!("ISO 9660 cyclic directory at '{path}'")));
					}
					let mut next_anc = dir.ancestors.clone();
					next_anc.push(child_key);
					work.push(Work {
						record:    rec.clone(),
						parent:    path,
						depth:     dir.depth + 1,
						ancestors: next_anc,
					});
					continue;
				}

				let mut size_sum = 0u64;
				for part in &parts {
					size_sum = size_sum
						.checked_add(u64::from(part.size))
						.ok_or_else(|| Error::Malformed("ISO 9660 file size overflow".into()))?;
				}
				let mut extents = Vec::new();
				if size_sum > 0 {
					for part in &parts {
						let ext = extent_for_record(part, volume.block_size, bytes.len())?;
						extents.push(ext);
					}
				}

				check_entry_count(map.len() + 1, limits)?;
				total_size = total_size.saturating_add(size_sum);
				check_total_size(total_size, limits)?;

				let entry = Entry::new(
					path.clone(),
					EntryKind::File,
					size_sum,
					Some(size_sum),
					Method::Stored,
					false,
					rec.modified,
					None,
					0,
				);
				let data =
					IsoEntryData { path: path.clone(), kind: EntryKind::File, size: size_sum, extents };
				map.insert(path, (entry, data));
			}
		}

		// Merge Rock Ridge symlinks from primary tree when Joliet was selected.
		if let Some(rr_root) = volume.rock_ridge_root {
			merge_rock_ridge_symlinks(bytes, rr_root, volume.block_size, limits, &mut map)?;
		}

		let mut entries = Vec::with_capacity(map.len());
		let mut records = Vec::with_capacity(map.len());
		for (_, (mut entry, data)) in map {
			let idx = records.len();
			entry.set_index(idx);
			entries.push(entry);
			records.push(data);
		}

		Ok((Self { bytes, block_size: volume.block_size, records }, entries))
	}

	/// Reads the file entry at `index` under `limits`.
	pub(crate) fn read_entry(&self, index: usize, limits: Limits) -> Result<Cow<'a, [u8]>, Error> {
		let rec = self
			.records
			.get(index)
			.ok_or_else(|| Error::Malformed("invalid ISO 9660 entry index".into()))?;
		if rec.kind == EntryKind::Directory || rec.size == 0 {
			return Ok(Cow::Borrowed(&[]));
		}
		check_entry_size(rec.size, limits, &rec.path)?;
		if rec.extents.len() == 1 && rec.extents[0].file_unit_size == 0 {
			let ext = &rec.extents[0];
			let end = ext
				.start
				.checked_add(ext.size)
				.ok_or_else(|| Error::Malformed("ISO 9660 extent overflow".into()))?;
			let slice = self
				.bytes
				.get(ext.start..end)
				.ok_or_else(|| Error::Malformed("truncated ISO 9660 extent".into()))?;
			return Ok(Cow::Borrowed(slice));
		}

		let total = usize::try_from(rec.size).map_err(|_| {
			Error::TooLarge(stencil_i18n::tr!(
				"error.entry_exceeds_size_limit",
				name = rec.path.as_str()
			))
		})?;
		let mut out = Vec::with_capacity(total);
		for ext in &rec.extents {
			if ext.file_unit_size == 0 {
				let end = ext
					.start
					.checked_add(ext.size)
					.ok_or_else(|| Error::Malformed("ISO 9660 extent overflow".into()))?;
				let slice = self
					.bytes
					.get(ext.start..end)
					.ok_or_else(|| Error::Malformed("truncated ISO 9660 extent".into()))?;
				out.extend_from_slice(slice);
			} else {
				let unit = ext.file_unit_size * self.block_size;
				let stride = unit + ext.interleave_gap_size * self.block_size;
				let mut remaining = ext.size;
				let mut pos = ext.start;
				while remaining > 0 {
					let take = unit.min(remaining);
					let end = pos
						.checked_add(take)
						.ok_or_else(|| Error::Malformed("ISO 9660 interleaved overflow".into()))?;
					let slice = self.bytes.get(pos..end).ok_or_else(|| {
						Error::Malformed("truncated ISO 9660 interleaved extent".into())
					})?;
					out.extend_from_slice(slice);
					remaining -= take;
					pos = pos
						.checked_add(stride)
						.ok_or_else(|| Error::Malformed("ISO 9660 interleaved overflow".into()))?;
				}
			}
		}
		if out.len() != total {
			return Err(Error::Malformed("ISO 9660 multi-extent size mismatch".into()));
		}
		Ok(Cow::Owned(out))
	}
}

fn read_volume(bytes: &[u8]) -> Result<IsoVolume<'_>, Error> {
	if bytes.len() < VD_START + SECTOR_SIZE {
		return Err(Error::Malformed("truncated ISO 9660 volume descriptors".into()));
	}
	let mut primary: Option<IsoVolume<'_>> = None;
	let mut joliet: Option<IsoVolume<'_>> = None;
	let mut terminated = false;
	let mut pos = VD_START;

	while pos + SECTOR_SIZE <= bytes.len() {
		let desc = &bytes[pos..pos + SECTOR_SIZE];
		pos += SECTOR_SIZE;
		if &desc[1..6] != b"CD001" {
			continue;
		}
		if !matches!(desc[6], 1 | 2) {
			return Err(Error::Malformed("unsupported ISO 9660 descriptor version".into()));
		}
		match desc[0] {
			1 => primary = Some(parse_volume_descriptor(desc, false)?),
			2 if desc[88] == 0x25 && desc[89] == 0x2f && matches!(desc[90], 0x40 | 0x43 | 0x45) => {
				joliet = Some(parse_volume_descriptor(desc, true)?);
			},
			255 => {
				terminated = true;
				break;
			},
			_ => {},
		}
	}

	if !terminated {
		return Err(Error::Malformed("missing ISO 9660 volume descriptor terminator".into()));
	}
	if let Some(mut j) = joliet {
		j.rock_ridge_root = primary.map(|p| p.root);
		return Ok(j);
	}
	primary.ok_or_else(|| Error::Malformed("missing ISO 9660 primary volume descriptor".into()))
}

fn parse_volume_descriptor(desc: &[u8], joliet: bool) -> Result<IsoVolume<'_>, Error> {
	let _vol_space = both_endian_32(desc, 80)?;
	let block_size = usize::from(both_endian_16(desc, 128)?);
	if block_size != SECTOR_SIZE {
		return Err(Error::Unsupported(format!("ISO 9660 logical block size {block_size}")));
	}
	let root = parse_record(&desc[156..])?;
	if root.flags & 0x02 == 0 || root.size == 0 || root.identifier != [0] {
		return Err(Error::Malformed("invalid ISO 9660 root directory record".into()));
	}
	Ok(IsoVolume { block_size, root, joliet, rock_ridge_root: None })
}

fn parse_record(slice: &[u8]) -> Result<IsoRecord<'_>, Error> {
	if slice.len() < 34 {
		return Err(Error::Malformed("short ISO 9660 directory record".into()));
	}
	let len = usize::from(slice[0]);
	if len < 34 || len > slice.len() {
		return Err(Error::Malformed("invalid ISO 9660 directory record length".into()));
	}
	let id_len = usize::from(slice[32]);
	let pad = usize::from(id_len.is_multiple_of(2));
	let su_off = 33 + id_len + pad;
	if id_len == 0 || su_off > len {
		return Err(Error::Malformed("invalid ISO 9660 directory identifier".into()));
	}
	let extent = both_endian_32(slice, 2)?;
	let size = both_endian_32(slice, 10)?;
	let _vol_seq = both_endian_16(slice, 28)?;
	let file_unit_size = slice[26];
	let interleave_gap = slice[27];
	if (file_unit_size == 0) != (interleave_gap == 0) {
		return Err(Error::Malformed("invalid ISO 9660 interleave configuration".into()));
	}
	Ok(IsoRecord {
		extent,
		size,
		ext_attr_blocks: slice[1],
		modified: recording_time(&slice[18..25]),
		flags: slice[25],
		file_unit_size,
		interleave_gap,
		identifier: &slice[33..33 + id_len],
		system_use: &slice[su_off..len],
	})
}

fn read_directory_records<'a>(
	bytes: &'a [u8],
	rec: &IsoRecord<'a>,
	block_size: usize,
	limits: Limits,
) -> Result<Vec<IsoRecord<'a>>, Error> {
	let block = usize::try_from(rec.extent)
		.ok()
		.and_then(|e| e.checked_add(usize::from(rec.ext_attr_blocks)))
		.ok_or_else(|| Error::Malformed("ISO 9660 directory block overflow".into()))?;
	let start = block
		.checked_mul(block_size)
		.ok_or_else(|| Error::Malformed("ISO 9660 directory offset overflow".into()))?;
	let end = start
		.checked_add(rec.size as usize)
		.ok_or_else(|| Error::Malformed("ISO 9660 directory end overflow".into()))?;
	let dir_bytes = bytes
		.get(start..end)
		.ok_or_else(|| Error::Malformed("truncated ISO 9660 directory extent".into()))?;

	let mut out = Vec::new();
	let mut off = 0usize;
	while off < dir_bytes.len() {
		let sector_rem = block_size - (off % block_size);
		let len = usize::from(dir_bytes[off]);
		if len == 0 {
			off += sector_rem;
			continue;
		}
		if len > sector_rem || len > dir_bytes.len() - off {
			return Err(Error::Malformed("ISO 9660 directory record crosses sector".into()));
		}
		out.push(parse_record(&dir_bytes[off..off + len])?);
		check_entry_count(out.len(), limits)?;
		off += len;
	}
	Ok(out)
}

fn root_susp_skip(records: &[IsoRecord<'_>]) -> Option<usize> {
	let first = records.first()?;
	if first.identifier != [0] {
		return None;
	}
	let su = first.system_use;
	let mut off = 0usize;
	while off + 7 <= su.len() {
		let len = usize::from(su[off + 2]);
		if len < 4 || off + len > su.len() {
			return None;
		}
		if &su[off..off + 2] == b"SP" && len == 7 && su[off + 4] == 0xbe && su[off + 5] == 0xef {
			return Some(usize::from(su[off + 6]));
		}
		off += len;
	}
	None
}

fn parse_susp(
	bytes: &[u8],
	rec: &IsoRecord<'_>,
	skip: Option<usize>,
	block_size: usize,
) -> Result<SuspData, Error> {
	let Some(skip) = skip else {
		return Ok(SuspData { name: None, symlink: None, relocation: false });
	};
	if skip > rec.system_use.len() {
		return Ok(SuspData { name: None, symlink: None, relocation: false });
	}
	let mut queue: Vec<&[u8]> = vec![&rec.system_use[skip..]];
	let mut seen_ce: BTreeSet<(usize, usize)> = BTreeSet::new();
	let mut name_parts: Vec<String> = Vec::new();
	let mut link_parts: Vec<String> = Vec::new();
	let mut link_continues = false;
	let mut relocation = false;

	let mut q_idx = 0;
	while q_idx < queue.len() {
		let area = queue[q_idx];
		q_idx += 1;
		let mut off = 0usize;
		while off + 4 <= area.len() {
			let sig = &area[off..off + 2];
			let len = usize::from(area[off + 2]);
			if len < 4 || off + len > area.len() {
				return Err(Error::Malformed("malformed ISO 9660 SUSP record".into()));
			}
			let data = &area[off + 4..off + len];
			match sig {
				b"ST" => break,
				b"CE" => {
					if data.len() < 24 {
						return Err(Error::Malformed("short ISO 9660 SUSP CE record".into()));
					}
					let block = both_endian_32(data, 0)? as usize;
					let block_off = both_endian_32(data, 8)? as usize;
					let cont_len = both_endian_32(data, 16)? as usize;
					let start = block
						.checked_mul(block_size)
						.and_then(|v| v.checked_add(block_off))
						.ok_or_else(|| Error::Malformed("SUSP CE offset overflow".into()))?;
					let end = start
						.checked_add(cont_len)
						.ok_or_else(|| Error::Malformed("SUSP CE end overflow".into()))?;
					if seen_ce.contains(&(start, end)) || seen_ce.len() >= MAX_SUSP_CONT {
						return Err(Error::Malformed("cyclic or excessive SUSP CE".into()));
					}
					seen_ce.insert((start, end));
					let slice = bytes
						.get(start..end)
						.ok_or_else(|| Error::Malformed("truncated SUSP CE area".into()))?;
					queue.push(slice);
				},
				b"NM" if !data.is_empty() => {
					let flags = data[0];
					if flags & 0x06 == 0 {
						name_parts.push(String::from_utf8_lossy(&data[1..]).into_owned());
					} else if flags & 0x02 != 0 {
						name_parts.push(".".into());
					} else if flags & 0x04 != 0 {
						name_parts.push("..".into());
					}
				},
				b"RE" | b"CL" | b"PL" => relocation = true,
				b"SL" if !data.is_empty() => {
					let mut pos = 1usize;
					while pos < data.len() {
						if pos + 2 > data.len() {
							return Err(Error::Malformed("malformed Rock Ridge SL".into()));
						}
						let flags = data[pos];
						let comp_len = usize::from(data[pos + 1]);
						pos += 2;
						if pos + comp_len > data.len() {
							return Err(Error::Malformed("malformed Rock Ridge SL component".into()));
						}
						let comp = if flags & 0x08 != 0 {
							String::new()
						} else if flags & 0x04 != 0 {
							"..".into()
						} else if flags & 0x02 != 0 {
							".".into()
						} else {
							String::from_utf8_lossy(&data[pos..pos + comp_len]).into_owned()
						};
						if link_continues && let Some(last) = link_parts.last_mut() {
							last.push_str(&comp);
						} else {
							link_parts.push(comp);
						}
						link_continues = flags & 0x01 != 0;
						pos += comp_len;
					}
				},
				_ => {},
			}
			off += len;
		}
	}

	let name = if name_parts.is_empty() {
		None
	} else {
		Some(name_parts.concat())
	};
	let symlink = if link_parts.is_empty() {
		None
	} else if link_parts[0].is_empty() {
		Some(format!("/{}", link_parts[1..].join("/")))
	} else {
		Some(link_parts.join("/"))
	};
	Ok(SuspData { name, symlink, relocation })
}

fn merge_rock_ridge_symlinks<'a>(
	bytes: &'a [u8],
	root: IsoRecord<'a>,
	block_size: usize,
	limits: Limits,
	map: &mut BTreeMap<String, (Entry, IsoEntryData)>,
) -> Result<(), Error> {
	struct Work<'a> {
		record:    IsoRecord<'a>,
		parent:    String,
		depth:     usize,
		ancestors: Vec<(u32, u32)>,
	}
	let mut work = vec![Work {
		ancestors: vec![(root.extent, root.size)],
		record:    root,
		parent:    String::new(),
		depth:     0,
	}];
	let mut susp_skip: Option<usize> = None;

	while let Some(dir) = work.pop() {
		if dir.depth > MAX_DIR_DEPTH {
			return Err(Error::Malformed("ISO 9660 directory depth exceeded".into()));
		}
		let dir_records = read_directory_records(bytes, &dir.record, block_size, limits)?;
		if dir.depth == 0 {
			susp_skip = root_susp_skip(&dir_records);
		}
		for rec in &dir_records {
			if rec.identifier.len() == 1 && matches!(rec.identifier[0], 0 | 1) {
				continue;
			}
			let susp = parse_susp(bytes, rec, susp_skip, block_size)?;
			let raw_name = match susp.name {
				Some(name) => name,
				None => decode_identifier(rec.identifier, false)?,
			};
			let joined = if dir.parent.is_empty() {
				raw_name
			} else {
				format!("{}/{raw_name}", dir.parent)
			};
			let path = normalize_path(&joined);
			if path.is_empty() {
				continue;
			}
			if let Some(link_target) = susp.symlink {
				check_entry_count(map.len() + 1, limits)?;
				let entry = Entry::new(
					path.clone(),
					EntryKind::Symlink,
					0,
					None,
					Method::Stored,
					false,
					rec.modified,
					Some(link_target),
					0,
				);
				let data = IsoEntryData {
					path:    path.clone(),
					kind:    EntryKind::Symlink,
					size:    0,
					extents: Vec::new(),
				};
				map.insert(path, (entry, data));
				continue;
			}
			if rec.flags & 0x02 != 0 {
				let key = (rec.extent, rec.size);
				if !dir.ancestors.contains(&key) {
					let mut next_anc = dir.ancestors.clone();
					next_anc.push(key);
					work.push(Work {
						record:    rec.clone(),
						parent:    path,
						depth:     dir.depth + 1,
						ancestors: next_anc,
					});
				}
			}
		}
	}
	Ok(())
}

fn extent_for_record(
	rec: &IsoRecord<'_>,
	block_size: usize,
	total_bytes: usize,
) -> Result<IsoExtent, Error> {
	let block = (rec.extent as usize)
		.checked_add(usize::from(rec.ext_attr_blocks))
		.ok_or_else(|| Error::Malformed("ISO 9660 extent block overflow".into()))?;
	let start = block
		.checked_mul(block_size)
		.ok_or_else(|| Error::Malformed("ISO 9660 extent offset overflow".into()))?;
	let size = rec.size as usize;
	let end = start
		.checked_add(size)
		.ok_or_else(|| Error::Malformed("ISO 9660 extent end overflow".into()))?;
	if rec.file_unit_size == 0 && end > total_bytes {
		return Err(Error::Malformed("ISO 9660 file extent extends past image".into()));
	}
	Ok(IsoExtent {
		start,
		size,
		file_unit_size: usize::from(rec.file_unit_size),
		interleave_gap_size: usize::from(rec.interleave_gap),
	})
}

fn decode_identifier(id: &[u8], joliet: bool) -> Result<String, Error> {
	let raw = if joliet {
		decode_utf16be(id)?
	} else {
		String::from_utf8_lossy(id).into_owned()
	};
	Ok(raw.strip_suffix(";1").unwrap_or(&raw).to_owned())
}

fn recording_time(bytes: &[u8]) -> Option<i64> {
	if bytes.len() < 7 {
		return None;
	}
	let year = i64::from(bytes[0]) + 1900;
	let month = i64::from(bytes[1]);
	let day = i64::from(bytes[2]);
	let hour = i64::from(bytes[3]);
	let minute = i64::from(bytes[4]);
	let second = i64::from(bytes[5]);
	let zone = i64::from(bytes[6] as i8);
	if !(-48..=52).contains(&zone) {
		return None;
	}
	let utc = civil_to_unix(year, month, day, hour, minute, second)?;
	Some(utc - zone * 15 * 60)
}

fn both_endian_16(bytes: &[u8], off: usize) -> Result<u16, Error> {
	let le = u16_le(bytes, off).ok_or_else(|| Error::Malformed("short ISO 9660 field".into()))?;
	let be =
		u16_be(bytes, off + 2).ok_or_else(|| Error::Malformed("short ISO 9660 field".into()))?;
	if le != be {
		return Err(Error::Malformed("ISO 9660 mismatched both-endian u16".into()));
	}
	Ok(le)
}

fn both_endian_32(bytes: &[u8], off: usize) -> Result<u32, Error> {
	let le = u32_le(bytes, off).ok_or_else(|| Error::Malformed("short ISO 9660 field".into()))?;
	let be =
		u32_be(bytes, off + 4).ok_or_else(|| Error::Malformed("short ISO 9660 field".into()))?;
	if le != be {
		return Err(Error::Malformed("ISO 9660 mismatched both-endian u32".into()));
	}
	Ok(le)
}
