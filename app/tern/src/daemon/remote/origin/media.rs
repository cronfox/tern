//! A native decoder receives a bearer URL, not a page's folder grant. Only the
//! issuing connection may serve it, and only while the player holds it.

use std::{fmt, path::Path};

use stencil_filetype::{Class, FileType};

use super::*;

pub(super) const MEDIA: &str = "/.tern-media/";

/// A loopback URL for the original bytes of one remote file. Retain this
/// until the decoder closes; dropping it also shuts down active responses.
pub struct MediaUrl {
	url:     String,
	target:  Arc<str>,
	tunnels: Weak<Tunnels>,
}

impl MediaUrl {
	/// The private HTTP address to hand to the decoder. Never log or persist it.
	pub fn as_str(&self) -> &str {
		&self.url
	}
}

impl fmt::Debug for MediaUrl {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("MediaUrl").finish_non_exhaustive()
	}
}

impl Drop for MediaUrl {
	fn drop(&mut self) {
		if let Some(tunnels) = self.tunnels.upgrade()
			&& let Some(grants) = tunnels.origins().media.lock().as_mut()
		{
			grants.retain(|grant| !Arc::ptr_eq(&grant.target, &self.target));
		}
	}
}

pub(super) struct MediaGrant {
	target: Arc<str>,
	path:   String,
	/// Closed when the player drops the URL or the link drops this connection.
	live:   watch::Sender<()>,
}

impl Origins {
	/// A fresh login never inherits access issued by an earlier one.
	pub(in crate::daemon::remote) fn set_connected(&self, connected: bool) {
		*self.media.lock() = connected.then(Vec::new);
	}

	pub(in crate::daemon::remote) fn media_url(
		tunnels: &Arc<Tunnels>,
		path: &str,
		wake: impl FnOnce() -> stencil_thread::Wake,
	) -> io::Result<MediaUrl> {
		let origins = tunnels.origins();
		let mut media = origins.media.lock();
		let grants = media.as_mut().ok_or(io::ErrorKind::NotConnected)?;
		origins.wake.get_or_init(wake);
		let origin = tunnels.origin()?;
		let mut target = format!("{MEDIA}{}", token()?);
		// Some native players select a reader by extension. Only ever expose
		// a known media suffix, never a user-chosen name or arbitrary URL data.
		if let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str())
			&& FileType::from_extension(ext)
				.is_some_and(|kind| matches!(kind.class(), Class::Video | Class::Audio))
			&& ext.len() <= 10
			&& ext.bytes().all(|c| c.is_ascii_alphanumeric())
		{
			target.push('.');
			target.push_str(ext);
		}
		target.make_ascii_lowercase();
		let url = format!("http://127.0.0.1:{}{target}", origin.port);
		let target: Arc<str> = target.into();
		grants.push(MediaGrant {
			target: Arc::clone(&target),
			path:   path.to_owned(),
			live:   watch::Sender::new(()),
		});
		Ok(MediaUrl { url, target, tunnels: Arc::downgrade(tunnels) })
	}

	pub(super) fn media_file(&self, target: &str) -> Option<(String, watch::Receiver<()>)> {
		let media = self.media.lock();
		let grant = media
			.as_ref()?
			.iter()
			.find(|grant| token_matches(target, &grant.target))?;
		Some((grant.path.clone(), grant.live.subscribe()))
	}
}
