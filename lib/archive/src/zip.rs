//! ZIP archives (PKWARE APPNOTE 6.3), read-only, plus an in-memory [`Builder`].
//!
//! Reads the central directory with its ZIP64 extensions, stored and deflated
//! entries checked against their CRC-32, and enforces [`Limits`] before
//! allocating output buffers.
//!
//! The central directory is the authority: entries written with a data
//! descriptor (sizes after the data) read the same as any other, archive
//! comments and bytes prepended to the archive (self-extractors) are skipped.

mod builder;
#[cfg(test)]
mod tests;

use std::{
	borrow::Cow,
	io::{Read, Seek},
};

use aes::{Aes128, Aes192, Aes256};
pub use builder::Builder;
use ctr::{
	Ctr128LE,
	cipher::{KeyIvInit, StreamCipher},
};
use hmac::{Hmac, KeyInit, Mac};
use miniz_oxide::inflate::{
	TINFLStatus,
	core::{DecompressorOxide, decompress, inflate_flags},
};
use sha1::Sha1;

use crate::{
	EntryKind, Error, Limits, Method, codecs,
	gzip::{crc32, crc32_byte},
	normalize_path,
	seek::{self, Output, Reader, Source},
	util::{ct_eq, pbkdf2_hmac_sha1},
};

/// Signature of a local file header.
const LOCAL: u32 = 0x0403_4b50;
/// Signature of a central directory file header.
const CENTRAL: u32 = 0x0201_4b50;
/// Signature of the end of central directory record.
const END: u32 = 0x0605_4b50;
/// Signature of the ZIP64 end of central directory record.
const END64: u32 = 0x0606_4b50;
/// Signature of the ZIP64 end of central directory locator.
const LOCATOR64: u32 = 0x0706_4b50;

/// Fixed length of the end of central directory record.
const END_LEN: usize = 22;
/// Fixed length of the ZIP64 end of central directory record.
const END64_LEN: usize = 56;
/// Length of the ZIP64 end of central directory locator.
const LOCATOR64_LEN: usize = 20;
/// Fixed length of a central directory file header.
const CENTRAL_LEN: usize = 46;
/// Fixed length of a local file header.
const LOCAL_LEN: usize = 30;
/// Longest archive comment (its length is 16 bits).
const MAX_COMMENT: usize = 0xffff;

/// General purpose flag: the entry is encrypted.
const ENCRYPTED: u16 = 1;
/// General purpose flag: data descriptor follows payload.
const DATA_DESCRIPTOR: u16 = 1 << 3;
/// General purpose flag: name and comment are UTF-8 (else code page 437).
const UTF8: u16 = 1 << 11;
/// Compression method: stored as is.
const STORED: u16 = 0;
/// Compression method: deflate.
const DEFLATED: u16 = 8;
/// Compression method: bzip2.
const BZIP2: u16 = 12;
/// Compression method: Zstandard.
const ZSTD: u16 = 93;
/// Compression method: XZ.
const XZ: u16 = 95;
/// Compression method: `WinZip` AES encryption wrapper.
const WINZIP_AES: u16 = 99;
/// Extra field: ZIP64 extended information.
const ZIP64_EXTRA: u16 = 0x0001;
/// Extra field: Info-ZIP Unicode path.
const UNICODE_PATH: u16 = 0x7075;
/// Extra field: `WinZip` AES encryption metadata.
const WINZIP_AES_EXTRA: u16 = 0x9901;
/// A 32-bit size or offset field whose value is in the ZIP64 extra field.
const MASK32: u32 = 0xffff_ffff;
/// Deflate's best compression ratio: a declared size beyond it is a lie.
const MAX_RATIO: u64 = 1032;

/// Code page 437 characters for bytes 0x80..=0xff: names of entries without
/// the UTF-8 flag that are not valid UTF-8 are in it (DOS-era tools).
const CP437_HIGH: &str = concat!(
	"ÇüéâäàåçêëèïîìÄÅÉæÆôöòûùÿÖÜ¢£¥₧ƒáíóúñÑªº¿⌐¬½¼¡«»",
	"░▒▓│┤╡╢╖╕╣║╗╝╜╛┐└┴┬├─┼╞╟╚╔╩╦╠═╬╧╨╤╥╙╘╒╓╫╪┘┌█▄▌▐▀",
	"αßΓπΣσµτΦΘΩδ∞φε∩≡±≥≤⌠⌡÷≈°∙·√ⁿ²■\u{a0}",
);

/// A ZIP archive's entries, listed from its central directory.
pub struct Archive<'a> {
	/// The whole archive.
	bytes:   &'a [u8],
	/// Its entries in central directory order.
	entries: Vec<Entry>,
}

/// Parsed `WinZip` AES extra field (`0x9901`).
#[derive(Clone, Copy, Debug)]
struct AesInfo {
	/// AE format version (`1` = AE-1 with CRC-32, `2` = AE-2 without CRC-32).
	version:       u16,
	/// Key strength (`1` = AES-128, `2` = AES-192, `3` = AES-256).
	strength:      u8,
	/// Underlying compression method code (`0` = stored, `8` = deflate, …).
	actual_method: u16,
}

/// An entry in a ZIP [`Archive`].
#[derive(Clone, Debug)]
pub struct Entry {
	/// Its normalized path in the archive (`/` separators, no leading `./` or
	/// `/`).
	pub name:   String,
	/// Whether this entry is a file, directory, or symlink.
	kind:       EntryKind,
	/// General purpose bit flags.
	flags:      u16,
	/// Raw ZIP compression method code.
	method:     u16,
	/// Raw DOS modification time (used for `ZipCrypto` check byte when bit 3 is
	/// set).
	mod_time:   u16,
	/// CRC-32 of the uncompressed bytes.
	crc:        u32,
	/// Bytes stored in the archive.
	compressed: u64,
	/// Bytes once uncompressed.
	size:       u64,
	/// Offset of its local file header in the archive's bytes.
	offset:     u64,
	/// Last modification timestamp (Unix seconds UTC), if valid.
	modified:   Option<i64>,
	/// `WinZip` AES metadata when `method == 99`.
	aes:        Option<AesInfo>,
}

impl Entry {
	/// Its size once uncompressed, as the central directory says
	/// ([`Archive::read`] checks it).
	pub const fn size(&self) -> u64 {
		self.size
	}

	/// Its compressed size in the archive.
	pub const fn compressed(&self) -> u64 {
		self.compressed
	}

	/// Its compression method.
	pub const fn method(&self) -> Method {
		let code = match self.aes {
			Some(info) if self.method == WINZIP_AES => info.actual_method,
			_ => self.method,
		};
		match code {
			STORED => Method::Stored,
			DEFLATED => Method::Deflate,
			BZIP2 => Method::Bzip2,
			ZSTD => Method::Zstd,
			XZ => Method::Xz,
			other => Method::Other(other),
		}
	}

	/// Whether the entry's general-purpose encryption bit is set.
	pub const fn is_encrypted(&self) -> bool {
		self.flags & ENCRYPTED != 0
	}

	/// Its last modification time as Unix seconds (UTC), when present and valid.
	pub const fn modified(&self) -> Option<i64> {
		self.modified
	}

	/// Whether this entry is a regular file, directory, or symlink.
	pub const fn kind(&self) -> EntryKind {
		self.kind
	}

	/// Offset of this entry's local file header.
	pub(crate) const fn offset(&self) -> u64 {
		self.offset
	}

	/// Raw ZIP compression method identifier.
	pub(crate) const fn raw_method(&self) -> u16 {
		self.method
	}
}

impl<'a> Archive<'a> {
	/// Reads the central directory of the ZIP archive `bytes` under
	/// [`Limits::DEFAULT`], omitting directory entries.
	///
	/// Errors with [`Error::Malformed`] when there is no end of central
	/// directory record or the directory does not lie within `bytes`, and
	/// [`Error::TooLarge`] when [`Limits::DEFAULT`] is exceeded.
	pub fn open(bytes: &'a [u8]) -> Result<Self, Error> {
		Self::open_internal(bytes, Limits::DEFAULT, false)
	}

	/// Reads the central directory of the ZIP archive `bytes` under `limits`,
	/// omitting directory entries.
	pub fn open_with_limits(bytes: &'a [u8], limits: Limits) -> Result<Self, Error> {
		Self::open_internal(bytes, limits, false)
	}

	/// Reads the central directory under `limits`, optionally keeping directory
	/// entries for format-agnostic archive browsing.
	pub(crate) fn open_internal(
		bytes: &'a [u8],
		limits: Limits,
		include_dirs: bool,
	) -> Result<Self, Error> {
		let mut source = bytes;
		let entries = Self::index(&mut source, limits, include_dirs)?;
		Ok(Self { bytes, entries })
	}

	fn index(
		source: &mut impl Source,
		limits: Limits,
		include_dirs: bool,
	) -> Result<Vec<Entry>, Error> {
		let tail_len = source.len().min(END_LEN + MAX_COMMENT);
		let base = source.len() - tail_len;
		let tail = source.at(base, tail_len)?;
		let end = find_end(tail)
			.ok_or_else(|| malformed(stencil_i18n::tr!("error.it_is_not_a_zip_archive")))?;
		let size = u64::from(u32_at(tail, end + 12).ok_or_else(early)?);
		let offset = u64::from(u32_at(tail, end + 16).ok_or_else(early)?);
		let end = base + end;
		let (size, offset, directory_end) =
			zip64_directory(source, end)?.unwrap_or((size, offset, end));
		let size = usize::try_from(size).map_err(|_| early())?;
		let start = directory_end.checked_sub(size).ok_or_else(early)?;
		let directory = source.at(start, size)?;
		// Bytes before the archive (a self-extractor stub) shift every offset;
		// the directory ends right before the end record either way.
		let shift = match usize::try_from(offset) {
			Ok(at) if at == start => 0,
			_ if u32_at(directory, 0) == Some(CENTRAL) || size == 0 => {
				u64::try_from(start).map_or_default(|s| s.saturating_sub(offset))
			},
			_ => {
				return Err(malformed(stencil_i18n::tr!("error.its_zip_central_directory_is_missing")));
			},
		};
		let cap = (directory.len() / CENTRAL_LEN).min(limits.max_entries);
		let mut entries = Vec::with_capacity(cap);
		let mut count = 0usize;
		let mut total_size = 0u64;
		let mut at = 0;
		while at < directory.len() {
			count += 1;
			if count > limits.max_entries {
				return Err(Error::TooLarge(stencil_i18n::tr!(
					"error.too_many_entries",
					limit = limits.max_entries.to_string()
				)));
			}
			let (entry, len) = central(&directory[at..], shift)?;
			at += len;
			total_size = total_size.saturating_add(entry.size);
			if total_size > limits.max_total_size {
				return Err(Error::TooLarge(
					stencil_i18n::tr!("error.total_size_exceeds_limit").into_owned(),
				));
			}
			if !include_dirs && entry.kind == EntryKind::Directory {
				continue;
			}
			if include_dirs && entry.kind == EntryKind::Directory && entry.name.is_empty() {
				continue;
			}
			entries.push(entry);
		}
		Ok(entries)
	}

	/// Its entries in central directory order.
	pub fn entries(&self) -> &[Entry] {
		&self.entries
	}

	/// The first regular file stored: the one whose data comes first in the
	/// archive (USDZ's default layer).
	pub fn first(&self) -> Option<&Entry> {
		self
			.entries
			.iter()
			.filter(|entry| entry.kind == EntryKind::File)
			.min_by_key(|entry| entry.offset)
	}

	/// The entry at `path` (normalized via [`normalize_path`]); a name
	/// differing only in ASCII case when no name matches exactly (packages
	/// assembled on case-insensitive file systems).
	pub fn find(&self, path: &str) -> Option<&Entry> {
		let path = normalize_path(path);
		self
			.entries
			.iter()
			.find(|entry| entry.name == path)
			.or_else(|| {
				self
					.entries
					.iter()
					.find(|entry| entry.name.eq_ignore_ascii_case(&path))
			})
	}

	/// The bytes of `entry`, borrowed when stored, inflated when deflated,
	/// enforcing [`Limits::DEFAULT`].
	///
	/// Errors with [`Error::Malformed`] when its data does not lie within the
	/// archive, does not inflate to its size or fails its CRC check,
	/// [`Error::Encrypted`] for encrypted entries, [`Error::Unsupported`] for
	/// compression methods other than stored and deflate, and
	/// [`Error::TooLarge`] when [`Limits::DEFAULT`] is exceeded.
	pub fn read(&self, entry: &Entry) -> Result<Cow<'a, [u8]>, Error> {
		self.read_with_limits(entry, Limits::DEFAULT)
	}

	/// The bytes of `entry` under `limits`, borrowed when stored, inflated when
	/// deflated.
	pub fn read_with_limits(&self, entry: &Entry, limits: Limits) -> Result<Cow<'a, [u8]>, Error> {
		if entry.flags & ENCRYPTED != 0 {
			return Err(Error::Encrypted(entry.name.clone()));
		}
		self.read_with_password(entry, limits, None)
	}

	/// The bytes of `entry` under `limits`, decrypting with `password` when
	/// encrypted (`ZipCrypto` or `WinZip` AES-128/192/256).
	pub fn read_with_password(
		&self,
		entry: &Entry,
		limits: Limits,
		password: Option<&str>,
	) -> Result<Cow<'a, [u8]>, Error> {
		let mut source = self.bytes;
		let (start, len, aes) = Self::payload_range(&mut source, entry, limits, password)?;
		let data = self
			.bytes
			.get(start..)
			.and_then(|tail| tail.get(..len))
			.ok_or_else(early)?;
		Self::decode(Cow::Borrowed(data), entry, aes, limits, password)
	}

	fn payload_range(
		source: &mut impl Source,
		entry: &Entry,
		limits: Limits,
		password: Option<&str>,
	) -> Result<(usize, usize, Option<AesInfo>), Error> {
		let name = &entry.name;
		let encrypted = entry.flags & ENCRYPTED != 0;
		if encrypted && password.is_none() {
			return Err(Error::PasswordRequired);
		}
		let max_size = limits.max_entry_size.min(limits.max_total_size);
		if entry.size > max_size {
			return Err(Error::TooLarge(stencil_i18n::tr!(
				"error.entry_exceeds_size_limit",
				name = name.as_str()
			)));
		}
		let at = usize::try_from(entry.offset).map_err(|_| early())?;
		let header = source.at(at, LOCAL_LEN)?;
		if u32_at(header, 0) != Some(LOCAL) {
			return Err(malformed(stencil_i18n::tr!(
				"error.the_zip_entry_has_no_local_header",
				name = name.as_str()
			)));
		}
		let name_len = u16_at(header, 26).ok_or_else(early)?;
		let extra_len = u16_at(header, 28).ok_or_else(early)?;
		let local_extra_start = at
			.checked_add(LOCAL_LEN)
			.and_then(|pos| pos.checked_add(usize::from(name_len)))
			.ok_or_else(early)?;
		let data_start = local_extra_start
			.checked_add(usize::from(extra_len))
			.ok_or_else(early)?;
		let len = usize::try_from(entry.compressed).map_err(|_| early())?;
		let aes = if encrypted && entry.method == WINZIP_AES && entry.aes.is_none() {
			parse_winzip_aes_from_extra(source.at(local_extra_start, usize::from(extra_len))?)
		} else {
			entry.aes
		};
		Ok((data_start, len, aes))
	}

	fn decode(
		data: Cow<'a, [u8]>,
		entry: &Entry,
		aes: Option<AesInfo>,
		limits: Limits,
		password: Option<&str>,
	) -> Result<Cow<'a, [u8]>, Error> {
		let name = &entry.name;
		if entry.is_encrypted() {
			let pw = password.ok_or(Error::PasswordRequired)?;
			if entry.method == WINZIP_AES {
				let aes = aes.ok_or_else(|| {
					malformed(stencil_i18n::tr!("error.the_zip_entry_is_corrupt", name = name.as_str()))
				})?;
				let decrypted = decrypt_winzip_aes(&data, pw, aes)?;
				let out = decompress_payload(&decrypted, aes.actual_method, entry, limits)?;
				if aes.version == 1 && (entry.crc != 0 || entry.size >= 20) && crc32(&out) != entry.crc
				{
					return Err(malformed(stencil_i18n::tr!(
						"error.the_zip_entry_fails_its_crc_check",
						name = name.as_str()
					)));
				}
				return Ok(Cow::Owned(out));
			}
			let decrypted = decrypt_zipcrypto(&data, pw, entry)?;
			let out =
				decompress_payload(&decrypted, entry.method, entry, limits).map_err(
					|err| match err {
						Error::TooLarge(_) | Error::Unsupported(_) => err,
						_ => Error::WrongPassword,
					},
				)?;
			if crc32(&out) != entry.crc {
				return Err(Error::WrongPassword);
			}
			return Ok(Cow::Owned(out));
		}

		let bytes = match entry.method {
			STORED if entry.compressed == entry.size => data,
			STORED => {
				return Err(malformed(stencil_i18n::tr!(
					"error.the_stored_zip_entry_has_two_sizes",
					name = name.as_str()
				)));
			},
			other => Cow::Owned(decompress_payload(&data, other, entry, limits)?),
		};
		if crc32(&bytes) != entry.crc {
			return Err(malformed(stencil_i18n::tr!(
				"error.the_zip_entry_fails_its_crc_check",
				name = name.as_str()
			)));
		}
		Ok(bytes)
	}
}

/// Decompresses `data` using ZIP compression `method` for `entry` under
/// `limits`.
fn decompress_payload(
	data: &[u8],
	method: u16,
	entry: &Entry,
	limits: Limits,
) -> Result<Vec<u8>, Error> {
	let name = &entry.name;
	match method {
		STORED => {
			if data.len() as u64 != entry.size {
				return Err(malformed(stencil_i18n::tr!(
					"error.the_stored_zip_entry_has_two_sizes",
					name = name.as_str()
				)));
			}
			Ok(data.to_vec())
		},
		DEFLATED => inflate(data, entry, limits),
		BZIP2 => {
			let out = codecs::decompress_bzip2(data, limits)?;
			if out.len() as u64 != entry.size {
				return Err(malformed(stencil_i18n::tr!(
					"error.the_zip_entry_does_not_inflate_to_its",
					name = name.as_str()
				)));
			}
			Ok(out)
		},
		ZSTD => {
			let out = codecs::decompress_zstd(data, limits)?;
			if out.len() as u64 != entry.size {
				return Err(malformed(stencil_i18n::tr!(
					"error.the_zip_entry_does_not_inflate_to_its",
					name = name.as_str()
				)));
			}
			Ok(out)
		},
		XZ => {
			let out = codecs::decompress_xz(data, limits)?;
			if out.len() as u64 != entry.size {
				return Err(malformed(stencil_i18n::tr!(
					"error.the_zip_entry_does_not_inflate_to_its",
					name = name.as_str()
				)));
			}
			Ok(out)
		},
		other => Err(Error::Unsupported(stencil_i18n::tr!(
			"error.zip_compression_method",
			method = other.to_string()
		))),
	}
}

/// Traditional PKWARE `ZipCrypto` key update.
const fn zipcrypto_update(keys: &mut [u32; 3], byte: u8) {
	keys[0] = crc32_byte(keys[0], byte);
	keys[1] = keys[1]
		.wrapping_add(keys[0] & 0xff)
		.wrapping_mul(134_775_813)
		.wrapping_add(1);
	keys[2] = crc32_byte(keys[2], (keys[1] >> 24) as u8);
}

/// Traditional PKWARE `ZipCrypto` stream key byte.
const fn zipcrypto_byte(keys: &[u32; 3]) -> u8 {
	let temp = (keys[2] | 2) as u16;
	(((temp as u32) * ((temp ^ 1) as u32)) >> 8) as u8
}

/// Decrypts a Traditional PKWARE `ZipCrypto` payload (12-byte header + body).
fn decrypt_zipcrypto(data: &[u8], password: &str, entry: &Entry) -> Result<Vec<u8>, Error> {
	if data.len() < 12 {
		return Err(early());
	}
	let mut keys = [0x1234_5678u32, 0x2345_6789, 0x3456_7890];
	for &b in password.as_bytes() {
		zipcrypto_update(&mut keys, b);
	}
	let mut header = [0u8; 12];
	for (dst, &src) in header.iter_mut().zip(&data[..12]) {
		let plain = src ^ zipcrypto_byte(&keys);
		zipcrypto_update(&mut keys, plain);
		*dst = plain;
	}
	let expected_check = if entry.flags & DATA_DESCRIPTOR != 0 {
		(entry.mod_time >> 8) as u8
	} else {
		(entry.crc >> 24) as u8
	};
	if header[11] != expected_check {
		return Err(Error::WrongPassword);
	}
	let mut out = Vec::with_capacity(data.len() - 12);
	for &src in &data[12..] {
		let plain = src ^ zipcrypto_byte(&keys);
		zipcrypto_update(&mut keys, plain);
		out.push(plain);
	}
	Ok(out)
}

/// Decrypts a `WinZip` AES-128/192/256 payload and verifies both the 2-byte
/// password verifier and the 10-byte HMAC-SHA1 authentication tag.
fn decrypt_winzip_aes(data: &[u8], password: &str, aes: AesInfo) -> Result<Vec<u8>, Error> {
	let (key_len, salt_len) = match aes.strength {
		1 => (16usize, 8usize),
		2 => (24usize, 12usize),
		3 => (32usize, 16usize),
		other => {
			return Err(Error::Unsupported(format!("WinZip AES strength {other}")));
		},
	};
	let overhead = salt_len + 2 + 10;
	if data.len() < overhead {
		return Err(early());
	}
	let salt = &data[..salt_len];
	let pw_verify = &data[salt_len..salt_len + 2];
	let ciphertext = &data[salt_len + 2..data.len() - 10];
	let auth_tag = &data[data.len() - 10..];

	let mut derived = [0u8; 66];
	let derived = &mut derived[..2 * key_len + 2];
	pbkdf2_hmac_sha1(password.as_bytes(), salt, 1000, derived);
	let enc_key = &derived[..key_len];
	let mac_key = &derived[key_len..2 * key_len];
	let expected_verify = &derived[2 * key_len..2 * key_len + 2];

	if !ct_eq(pw_verify, expected_verify) {
		return Err(Error::WrongPassword);
	}

	type HmacSha1 = Hmac<Sha1>;
	let mut mac = HmacSha1::new_from_slice(mac_key).expect("HMAC accepts any key length");
	mac.update(ciphertext);
	let tag = mac.finalize().into_bytes();
	if !ct_eq(&tag[..10], auth_tag) {
		return Err(Error::WrongPassword);
	}

	let mut iv = [0u8; 16];
	iv[0] = 1;
	let mut out = ciphertext.to_vec();
	match aes.strength {
		1 => {
			let key: [u8; 16] = enc_key.try_into().expect("16-byte AES-128 key");
			let mut cipher = Ctr128LE::<Aes128>::new(&key.into(), &iv.into());
			cipher.apply_keystream(&mut out);
		},
		2 => {
			let key: [u8; 24] = enc_key.try_into().expect("24-byte AES-192 key");
			let mut cipher = Ctr128LE::<Aes192>::new(&key.into(), &iv.into());
			cipher.apply_keystream(&mut out);
		},
		3 => {
			let key: [u8; 32] = enc_key.try_into().expect("32-byte AES-256 key");
			let mut cipher = Ctr128LE::<Aes256>::new(&key.into(), &iv.into());
			cipher.apply_keystream(&mut out);
		},
		_ => unreachable!(),
	}
	Ok(out)
}

/// Parses a `WinZip` AES extra field (`0x9901`) from a raw extra-field slice.
fn parse_winzip_aes_from_extra(mut fields: &[u8]) -> Option<AesInfo> {
	while let (Some(id), Some(data_len)) = (u16_at(fields, 0), u16_at(fields, 2)) {
		let data = fields.get(4..4 + usize::from(data_len))?;
		if id == WINZIP_AES_EXTRA {
			return parse_winzip_aes_data(data);
		}
		fields = &fields[4 + usize::from(data_len)..];
	}
	None
}

/// Parses the 7-byte body of a `WinZip` AES extra field (`0x9901`).
fn parse_winzip_aes_data(data: &[u8]) -> Option<AesInfo> {
	if data.len() < 7 || &data[2..4] != b"AE" {
		return None;
	}
	let version = u16::from_le_bytes([data[0], data[1]]);
	let strength = data[4];
	let actual_method = u16::from_le_bytes([data[5], data[6]]);
	if !matches!(version, 1 | 2) || !matches!(strength, 1..=3) {
		return None;
	}
	Some(AesInfo { version, strength, actual_method })
}

/// Where the end of central directory record starts: the last signature
/// within the trailing comment's reach whose comment fits in `bytes`.
pub(crate) fn find_end(bytes: &[u8]) -> Option<usize> {
	let last = bytes.len().checked_sub(END_LEN)?;
	let first = last.saturating_sub(MAX_COMMENT);
	(first..=last).rev().find(|&at| {
		u32_at(bytes, at) == Some(END)
			&& u16_at(bytes, at + 20).is_some_and(|len| at + END_LEN + usize::from(len) <= bytes.len())
	})
}

/// ZIP64 directory size, recorded offset and absolute end. A prepended
/// self-extractor can shift the recorded offset; try the adjacent record too.
fn zip64_directory(
	source: &mut impl Source,
	end: usize,
) -> Result<Option<(u64, u64, usize)>, Error> {
	let Some(locator) = end.checked_sub(LOCATOR64_LEN) else {
		return Ok(None);
	};
	let bytes = source.at(locator, LOCATOR64_LEN)?;
	if u32_at(bytes, 0) != Some(LOCATOR64) {
		return Ok(None);
	}
	let stated = u64_at(bytes, 8).and_then(|at| usize::try_from(at).ok());
	let adjacent = locator.checked_sub(END64_LEN);
	for at in [stated, adjacent].into_iter().flatten() {
		if at.checked_add(END64_LEN).is_none_or(|stop| stop > locator) {
			continue;
		}
		let record = source.at(at, END64_LEN)?;
		if u32_at(record, 0) == Some(END64) {
			return Ok(Some((
				u64_at(record, 40).ok_or_else(early)?,
				u64_at(record, 48).ok_or_else(early)?,
				at,
			)));
		}
	}
	Ok(None)
}

pub(crate) fn has_directory(source: &mut impl Source) -> Result<bool, Error> {
	let len = source.len().min(END_LEN + MAX_COMMENT);
	Ok(find_end(source.at(source.len() - len, len)?).is_some())
}

pub(crate) fn query(
	mut source: Reader<impl Read + Seek>,
	member: Option<&str>,
	password: Option<&str>,
	limits: Limits,
) -> Result<Output, Error> {
	let entries = Archive::index(&mut source, seek::index_limits(limits), true)?;
	if let Some(path) = member {
		let entry = entries
			.iter()
			.rev()
			.find(|e| e.name == path && e.kind != EntryKind::Directory)
			.filter(|e| e.kind == EntryKind::File)
			.ok_or_else(|| Error::NotFound(path.into()))?;
		let (start, len, aes) = Archive::payload_range(&mut source, entry, limits, password)?;
		let data = source.payload(start, len)?;
		let bytes = Archive::decode(Cow::Owned(data), entry, aes, limits, password)?;
		return Ok(Output::Member(bytes.into_owned()));
	}
	// A stored ZIP symlink's short payload is its display target. Treat it
	// as metadata, never as a filesystem path or an extraction destination.
	let mut link_target = |entry: &Entry| -> Option<String> {
		if entry.kind != EntryKind::Symlink
			|| entry.method != STORED
			|| entry.is_encrypted()
			|| entry.size > 4096
			|| entry.compressed != entry.size
		{
			return None;
		}
		let (start, len, _) = Archive::payload_range(&mut source, entry, limits, None).ok()?;
		let bytes = source.at(start, len).ok()?;
		if crc32(bytes) != entry.crc {
			return None;
		}
		std::str::from_utf8(bytes).ok().map(str::to_owned)
	};
	let entries = entries
		.into_iter()
		.enumerate()
		.map(|(index, entry)| crate::Entry {
			kind: entry.kind,
			size: entry.size,
			compressed: Some(entry.compressed),
			method: entry.method(),
			encrypted: entry.is_encrypted(),
			modified: entry.modified,
			link_target: link_target(&entry),
			path: entry.name,
			index,
		})
		.collect();
	Ok(Output::Listing { format: crate::Format::Zip, entries })
}

/// The central directory file header at the start of `record`: the entry
/// and the header's length. `shift` is added to the local header offset.
fn central(record: &[u8], shift: u64) -> Result<(Entry, usize), Error> {
	if u32_at(record, 0) != Some(CENTRAL) {
		return Err(malformed(stencil_i18n::tr!("error.its_zip_central_directory_is_corrupt")));
	}
	let fixed = record.get(..CENTRAL_LEN).ok_or_else(early)?;
	let field16 = |at: usize| u16::from_le_bytes([fixed[at], fixed[at + 1]]);
	let field32 =
		|at: usize| u32::from_le_bytes([fixed[at], fixed[at + 1], fixed[at + 2], fixed[at + 3]]);
	let version_made_by = field16(4);
	let flags = field16(8);
	let mod_time = field16(12);
	let mod_date = field16(14);
	let (compressed, size, offset) = (field32(20), field32(24), field32(42));
	let name_len = usize::from(field16(28));
	let extra_len = usize::from(field16(30));
	let comment_len = usize::from(field16(32));
	let external_attr = field32(38);
	let len = CENTRAL_LEN + name_len + extra_len + comment_len;
	if len > record.len() {
		return Err(early());
	}
	let raw_name = record
		.get(CENTRAL_LEN..CENTRAL_LEN + name_len)
		.ok_or_else(early)?;
	let extra = record
		.get(CENTRAL_LEN + name_len..CENTRAL_LEN + name_len + extra_len)
		.ok_or_else(early)?;
	let mut entry = Entry {
		name: String::new(),
		kind: EntryKind::File,
		flags,
		method: field16(10),
		mod_time,
		crc: field32(16),
		compressed: u64::from(compressed),
		size: u64::from(size),
		offset: u64::from(offset),
		modified: dos_timestamp(mod_time, mod_date),
		aes: None,
	};
	let mut unicode = None;
	let mut fields = extra;
	while let (Some(id), Some(data_len)) = (u16_at(fields, 0), u16_at(fields, 2)) {
		let Some(data) = fields.get(4..4 + usize::from(data_len)) else {
			break;
		};
		match id {
			ZIP64_EXTRA => {
				// Only the fields whose 32-bit value is saturated are present, in
				// this order.
				let mut values = data
					.as_chunks::<8>()
					.0
					.iter()
					.map(|b| u64::from_le_bytes(*b));
				let mut take = |field: &mut u64, short: u32| {
					if short == MASK32 {
						let Some(value) = values.next() else {
							return Err(early());
						};
						*field = value;
					}
					Ok(())
				};
				take(&mut entry.size, size)?;
				take(&mut entry.compressed, compressed)?;
				take(&mut entry.offset, offset)?;
			},
			UNICODE_PATH => {
				let checked = u32_at(data, 1).is_some_and(|crc| crc == crc32(raw_name));
				if data.first() == Some(&1) && checked {
					unicode = std::str::from_utf8(&data[5..]).ok();
				}
			},
			WINZIP_AES_EXTRA => {
				entry.aes = parse_winzip_aes_data(data);
			},
			_ => {},
		}
		fields = &fields[4 + usize::from(data_len)..];
	}
	let name = match (unicode, std::str::from_utf8(raw_name)) {
		(Some(name), _) => Cow::Borrowed(name),
		(None, Ok(name)) => Cow::Borrowed(name),
		(None, Err(_)) if flags & UTF8 != 0 => String::from_utf8_lossy(raw_name),
		(None, Err(_)) => Cow::Owned(cp437(raw_name)),
	};
	let host_os = version_made_by >> 8;
	let unix_mode = if matches!(host_os, 3 | 19) {
		(external_attr >> 16) & 0o170_000
	} else {
		0
	};
	entry.kind = if name.ends_with('/') || name.ends_with('\\') || unix_mode == 0o040_000 {
		EntryKind::Directory
	} else if unix_mode == 0o120_000 {
		EntryKind::Symlink
	} else {
		EntryKind::File
	};
	entry.name = normalize_path(&name);
	entry.offset = entry.offset.checked_add(shift).ok_or_else(early)?;
	Ok((entry, len))
}

/// Converts a DOS time/date pair from a ZIP header into Unix seconds (UTC),
/// returning `None` when the date is zero or any field is out of range.
const fn dos_timestamp(time: u16, date: u16) -> Option<i64> {
	if date == 0 {
		return None;
	}
	let second = ((time & 0x1f) as i64) * 2;
	let minute = ((time >> 5) & 0x3f) as i64;
	let hour = ((time >> 11) & 0x1f) as i64;
	let day = (date & 0x1f) as i64;
	let month = ((date >> 5) & 0x0f) as i64;
	let year = ((date >> 9) & 0x7f) as i64 + 1980;
	if hour > 23 || minute > 59 || second > 59 || !matches!(month, 1..=12) || !matches!(day, 1..=31)
	{
		return None;
	}
	// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
	let y = year - (month <= 2) as i64;
	let era = y.div_euclid(400);
	let yoe = y - era * 400;
	let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
	let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
	let days = era * 146_097 + doe - 719_468;
	Some(days * 86_400 + hour * 3600 + minute * 60 + second)
}

/// `bytes` decoded as code page 437.
fn cp437(bytes: &[u8]) -> String {
	bytes
		.iter()
		.map(|&b| match b {
			0..0x80 => char::from(b),
			_ => CP437_HIGH
				.chars()
				.nth(usize::from(b - 0x80))
				.unwrap_or('\u{fffd}'),
		})
		.collect()
}

/// The deflated `data` of `entry` inflated to its declared size under `limits`.
fn inflate(data: &[u8], entry: &Entry, limits: Limits) -> Result<Vec<u8>, Error> {
	let name = &entry.name;
	if limits.max_ratio != 0 && limits.max_ratio != u64::MAX {
		let ratio_limit = (data.len() as u64)
			.saturating_mul(limits.max_ratio)
			.saturating_add(64);
		if entry.size > ratio_limit {
			return Err(Error::TooLarge(stencil_i18n::tr!(
				"error.entry_exceeds_ratio_limit",
				name = name.as_str()
			)));
		}
	}
	// Even with Limits::NONE, deflate cannot physically exceed 1032:1.
	let physical_limit = (data.len() as u64)
		.saturating_mul(MAX_RATIO)
		.saturating_add(64);
	if entry.size > physical_limit {
		return Err(malformed(stencil_i18n::tr!(
			"error.the_zip_entry_claims_an_impossible_size",
			name = name.as_str()
		)));
	}
	let max_size = limits.max_entry_size.min(limits.max_total_size);
	if entry.size > max_size {
		return Err(Error::TooLarge(stencil_i18n::tr!(
			"error.entry_exceeds_size_limit",
			name = name.as_str()
		)));
	}
	let size = usize::try_from(entry.size).map_err(|_| {
		Error::TooLarge(stencil_i18n::tr!("error.entry_exceeds_size_limit", name = name.as_str()))
	})?;
	let mut out = vec![0; size];
	let mut state = Box::<DecompressorOxide>::default();
	let flags = inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF;
	let (status, _, wrote) = decompress(&mut state, data, &mut out, 0, flags);
	match status {
		TINFLStatus::Done if wrote == size => Ok(out),
		TINFLStatus::Done | TINFLStatus::HasMoreOutput => Err(malformed(stencil_i18n::tr!(
			"error.the_zip_entry_does_not_inflate_to_its",
			name = name.as_str()
		))),
		_ => {
			Err(malformed(stencil_i18n::tr!("error.the_zip_entry_is_corrupt", name = name.as_str())))
		},
	}
}

/// [`Error::Malformed`] for `why`.
fn malformed(why: impl Into<String>) -> Error {
	Error::Malformed(why.into())
}

/// [`Error::Malformed`]: the archive ends before a structure it announces.
fn early() -> Error {
	malformed(stencil_i18n::tr!("error.the_zip_archive_ends_early"))
}

/// The little-endian `u16` at `at`.
fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
	Some(u16::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// The little-endian `u32` at `at`.
fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
	Some(u32::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}

/// The little-endian `u64` at `at`.
fn u64_at(bytes: &[u8], at: usize) -> Option<u64> {
	Some(u64::from_le_bytes(*bytes.get(at..)?.first_chunk()?))
}
