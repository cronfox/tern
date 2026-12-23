//! The host lists an archive or reads one member. The window retains the
//! tree and password prompt, never a downloaded copy of the container.

use std::fmt;

use crate::pb::files::ArchiveRequest;

// prost-build skips this message's Debug implementation. In particular,
// tracing a containing request must not print the password.
impl fmt::Debug for ArchiveRequest {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("ArchiveRequest")
			.field("member", &self.member)
			.finish_non_exhaustive()
	}
}

#[cfg(native)]
pub(super) use native::serve;

#[cfg(native)]
mod native {
	use std::{collections::HashSet, io, path::Path, sync::Arc};

	use bytes::Bytes;
	use prost::Message;
	use stencil_archive::{EntryKind, Error, Limits, seek};
	use stencil_editor::archive_view::{ArchiveFailure, ArchiveMember, ArchiveSource, ArchiveTree};

	use crate::{
		files::{disk, reader::Reader, views::MAX_RESULT},
		pb::files::{
			ArchiveEntry, ArchiveListing, ArchiveRequest, ArchiveResponse, archive_entry::Kind,
			archive_response::Result as Reply, file_view::Op,
		},
	};

	const MAX_LISTING: usize = 16 << 20;

	/// The tree uses '/' as its only separator. Never let a peer select a
	/// different name through normalization, case folding or path traversal.
	fn safe_path(path: &str) -> bool {
		!path.is_empty()
			&& path.len() <= 4096
			&& path.trim() == path
			&& !path.contains(['\\', '\0'])
			&& path.as_bytes().get(1) != Some(&b':')
			&& path
				.split('/')
				.enumerate()
				.all(|(i, part)| i < 128 && !matches!(part, "" | "." | ".."))
	}

	/// Serve one request on the host's file worker, using only the handle
	/// validated by the disk layer. A member path is never used as a disk path.
	pub(in crate::files) fn serve(path: &Path, request: ArchiveRequest) -> io::Result<Bytes> {
		if request
			.member
			.as_deref()
			.is_some_and(|name| !safe_path(name))
			|| request
				.password
				.as_ref()
				.is_some_and(|password| password.len() > 4096)
		{
			return Err(io::ErrorKind::InvalidInput.into());
		}
		let mut file = disk::open_regular(path)?;
		let output = seek::read(
			&mut file,
			&path.to_string_lossy(),
			request.member.as_deref(),
			request.password.as_deref(),
			Limits::DEFAULT,
		);
		let result = match output {
			Ok(seek::Output::Listing { format, entries }) => {
				let mut encoded = Vec::new();
				for entry in entries.into_iter().filter(|e| safe_path(&e.path)) {
					let kind = match entry.kind {
						EntryKind::Directory => Kind::Directory,
						EntryKind::File => Kind::File,
						EntryKind::Symlink => Kind::Symlink,
					};
					let row = ArchiveEntry {
						path:        entry.path,
						kind:        kind as i32,
						size:        entry.size,
						compressed:  entry.compressed,
						method:      entry.method.label().into_owned(),
						encrypted:   entry.encrypted,
						link_target: entry.link_target,
					};
					let len = row.encoded_len();
					if len + prost::length_delimiter_len(len) > MAX_LISTING - encoded.len() {
						return Err(io::ErrorKind::FileTooLarge.into());
					}
					row.encode_length_delimited(&mut encoded)
						.expect("Vec accepts the checked entry");
				}
				Reply::Listing(ArchiveListing {
					format:  format.label().to_owned(),
					entries: encoded.into(),
				})
			},
			Ok(seek::Output::Member(bytes)) => {
				if bytes.len() as u64 > Limits::DEFAULT.max_entry_size {
					return Err(io::ErrorKind::FileTooLarge.into());
				}
				Reply::Content(bytes.into())
			},
			Err(Error::Encrypted(_) | Error::PasswordRequired) => {
				Reply::WrongPassword(request.password.is_some())
			},
			Err(Error::WrongPassword) => Reply::WrongPassword(true),
			Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData, error)),
		};
		let response = ArchiveResponse { result: Some(result) };
		let max = if request.member.is_some() {
			MAX_RESULT as usize
		} else {
			MAX_LISTING
		};
		if response.encoded_len() > max {
			return Err(io::ErrorKind::FileTooLarge.into());
		}
		Ok(response.encode_to_vec().into())
	}

	impl ArchiveSource for Reader {
		fn list(
			&self,
			password: Option<&str>,
			canceled: &dyn Fn() -> bool,
		) -> Result<ArchiveTree, ArchiveFailure> {
			let bytes = query(self, None, password, canceled)?;
			decode_listing(bytes, self.len())
		}

		fn extract(
			&self,
			path: &str,
			password: Option<&str>,
			canceled: &dyn Fn() -> bool,
		) -> Result<Arc<[u8]>, ArchiveFailure> {
			decode_member(query(self, Some(path), password, canceled)?)
		}
	}

	fn query(
		reader: &Reader,
		member: Option<&str>,
		password: Option<&str>,
		canceled: &dyn Fn() -> bool,
	) -> Result<Bytes, ArchiveFailure> {
		reader
			.query_cancelable(
				Op::Archive(ArchiveRequest {
					member:   member.map(str::to_owned),
					password: password.map(str::to_owned),
				}),
				canceled,
			)
			.map_err(|err| ArchiveFailure::Error(err.to_string()))
	}

	fn invalid_response() -> ArchiveFailure {
		ArchiveFailure::Error(io::Error::from(io::ErrorKind::InvalidData).to_string())
	}

	fn decode(bytes: Bytes) -> Result<Reply, ArchiveFailure> {
		let response = ArchiveResponse::decode(bytes).map_err(|_| invalid_response())?;
		match response.result {
			Some(Reply::WrongPassword(wrong)) => {
				Err(ArchiveFailure::PasswordRequired(wrong.then(|| Error::WrongPassword.to_string())))
			},
			Some(reply) => Ok(reply),
			None => Err(invalid_response()),
		}
	}

	fn decode_listing(bytes: Bytes, len: u64) -> Result<ArchiveTree, ArchiveFailure> {
		if bytes.len() > MAX_LISTING {
			return Err(invalid_response());
		}
		let Reply::Listing(mut listing) = decode(bytes)? else {
			return Err(invalid_response());
		};
		let mut members = Vec::new();
		while !listing.entries.is_empty() {
			if members.len() >= Limits::DEFAULT.max_entries {
				return Err(invalid_response());
			}
			let entry = ArchiveEntry::decode_length_delimited(&mut listing.entries)
				.map_err(|_| invalid_response())?;
			if !safe_path(&entry.path) {
				return Err(invalid_response());
			}
			let kind = match entry.kind() {
				Kind::Directory => EntryKind::Directory,
				Kind::Symlink => EntryKind::Symlink,
				Kind::File => EntryKind::File,
				Kind::Unspecified => return Err(invalid_response()),
			};
			members.push(ArchiveMember {
				kind,
				path: entry.path,
				size: entry.size,
				compressed: entry.compressed,
				method: entry.method,
				encrypted: entry.encrypted,
				link_target: entry.link_target,
			});
		}
		check_prefixes(&members)?;
		Ok(ArchiveTree::from_members(listing.format, members.into_iter(), len, None))
	}

	/// Each distinct directory prefix becomes a node retaining its full
	/// path. Count shared prefixes only once, before allocating the tree.
	fn check_prefixes(members: &[ArchiveMember]) -> Result<(), ArchiveFailure> {
		let mut dirs = HashSet::new();
		let mut remaining = MAX_LISTING;
		for member in members {
			for (i, _) in member.path.rmatch_indices('/') {
				let prefix = &member.path[..i];
				if !dirs.insert(prefix) {
					// All ancestors of a known prefix have been accounted for.
					break;
				}
				if dirs.len() > Limits::DEFAULT.max_entries || prefix.len() > remaining {
					return Err(invalid_response());
				}
				remaining -= prefix.len();
			}
		}
		Ok(())
	}

	fn decode_member(bytes: Bytes) -> Result<Arc<[u8]>, ArchiveFailure> {
		let Reply::Content(data) = decode(bytes)? else {
			return Err(invalid_response());
		};
		if data.len() as u64 > Limits::DEFAULT.max_entry_size {
			return Err(invalid_response());
		}
		Ok(Arc::from(data.as_ref()))
	}

	#[cfg(test)]
	mod tests {
		use std::io::{Seek, SeekFrom, Write};

		use stencil_archive::{Method, zip::Builder};
		use tempfile::NamedTempFile;

		use super::*;

		fn request(member: Option<&str>, password: Option<&str>) -> ArchiveRequest {
			ArchiveRequest {
				member:   member.map(str::to_owned),
				password: password.map(str::to_owned),
			}
		}

		#[test]
		fn lists_sparse_zip64_and_extracts_only_the_selected_member() {
			let mut file = NamedTempFile::with_suffix(".zip").unwrap();
			file.seek(SeekFrom::Start(512 << 20)).unwrap();
			let zip = Builder::new()
				.zip64()
				.stored("ignored", &[42; 4096])
				.deflated("src/logo.bin", &[0, 255, 128, 42])
				.finish(b"comments");
			file.write_all(&zip).unwrap();
			let listing = serve(file.path(), request(None, None)).unwrap();
			assert!(listing.len() < 512);
			let tree = decode_listing(listing, file.as_file().metadata().unwrap().len()).unwrap();
			assert_eq!(tree.format_label, "ZIP");
			assert_eq!(tree.total_size, 4100);
			assert_eq!(tree.roots[0].children[0].path, "src/logo.bin");
			let bytes = serve(file.path(), request(Some("src/logo.bin"), None)).unwrap();
			assert_eq!(decode_member(bytes).unwrap().as_ref(), &[0, 255, 128, 42]);
		}

		#[test]
		fn encrypted_member_prompts_without_exposing_password() {
			let mut file = NamedTempFile::new().unwrap();
			let zip = Builder::new()
				.entry(b"locked", b"classified", Method::Stored, 1)
				.finish(b"");
			file.write_all(&zip).unwrap();
			let bytes = serve(file.path(), request(Some("locked"), None)).unwrap();
			assert!(matches!(decode_member(bytes), Err(ArchiveFailure::PasswordRequired(None))));
			let retry = request(Some("locked"), Some("private phrase"));
			assert!(!format!("{retry:?}").contains("private phrase"));
		}

		fn listing(paths: impl IntoIterator<Item = String>) -> Bytes {
			let mut entries = Vec::new();
			for path in paths {
				ArchiveEntry { kind: Kind::File as i32, path, ..ArchiveEntry::default() }
					.encode_length_delimited(&mut entries)
					.unwrap();
			}
			ArchiveResponse {
				result: Some(Reply::Listing(ArchiveListing {
					format:  "ZIP".into(),
					entries: entries.into(),
				})),
			}
			.encode_to_vec()
			.into()
		}

		#[test]
		fn rejects_malicious_entry_counts_and_directory_expansion() {
			let duplicates = listing((0..=Limits::DEFAULT.max_entries).map(|_| "item".into()));
			assert!(decode_listing(duplicates, 0).is_err());
			let deep = listing((0..1024).map(|id| format!("{id}/{}file", "d/".repeat(120))));
			assert!(decode_listing(deep, 0).is_err());
			let shared = listing((0..1024).map(|id| format!("{}{id}", "d/".repeat(120))));
			assert_eq!(decode_listing(shared, 0).unwrap().dir_count, 120);
		}

		#[test]
		fn rejects_oversized_slice_inputs_and_malformed_listing_names() {
			let file = NamedTempFile::with_suffix(".7z").unwrap();
			file.as_file().set_len(512 << 20).unwrap();
			let err = serve(file.path(), request(None, None)).unwrap_err();
			assert!(matches!(
				err.get_ref()
					.and_then(|source| source.downcast_ref::<Error>()),
				Some(Error::TooLarge(_))
			));

			assert!(decode_listing(listing(["a/".repeat(500) + "file"]), 1024).is_err());
		}

		#[test]
		fn rejects_special_files_unsafe_names_and_unknown_members() {
			let dir = tempfile::tempdir().unwrap();
			assert!(serve(dir.path(), request(None, None)).is_err());
			#[cfg(unix)]
			assert!(serve(Path::new("/dev/null"), request(None, None)).is_err());
			let mut file = NamedTempFile::new().unwrap();
			let zip = Builder::new()
				.stored("../escape", b"secret")
				.stored("safe", b"ok")
				.finish(b"");
			file.write_all(&zip).unwrap();
			for path in ["../escape", "/safe", "./safe", "missing", ""] {
				assert!(serve(file.path(), request(Some(path), None)).is_err(), "{path}");
			}
			let listing = serve(file.path(), request(None, None)).unwrap();
			let tree = decode_listing(listing, zip.len() as u64).unwrap();
			assert_eq!(tree.file_count, 1);
			assert_eq!(tree.roots[0].name, "safe");
		}
	}
}
