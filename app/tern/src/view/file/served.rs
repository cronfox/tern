//! A remote host's files for this window's web views and native decoders.
//!
//! The route of a block on the host ([`addresses`]) has its pages load
//! `file:` addresses from
//! the host's loopback server on this machine (`crate::daemon::remote`'s
//! `origin`), whose reads come here ([`poll`]) and go through the host's
//! file hub as a file block's do, piece by piece back to the page.

use stencil_webview::WebAddresses;

use super::*;
use crate::session::{
	Session,
	hosts::{HostId, on_this_machine},
};

/// The route of the pages of blocks on `host`; `None` on this machine, or a
/// host not attached.
///
/// It loads the host's files, and its `localhost` where its service forwards
/// connections and Settings › Hosts sends `localhost` there
/// ([`crate::settings::Settings::remote_localhost`]).
pub fn host_addresses(session: &Session, host: HostId) -> Option<WebAddresses> {
	if on_this_machine(host) {
		return None;
	}
	session
		.host(host)?
		.link
		.client()?
		.page_addresses(session.settings.remote_localhost)
}

/// The route of block `id`'s pages ([`host_addresses`] of its host).
pub fn addresses(session: &Session, id: u64) -> Option<WebAddresses> {
	host_addresses(session, crate::session::hosts::host_of(id))
}

/// Reads the files the remote hosts' pages asked for, each handed to its
/// page as its pieces come (`Fetching::Page`).
pub fn poll(app: &mut Tern) {
	// Hangup and revocation wake us even when the hub is busy. Dropping
	// queued reads here keeps a flurry of seeks from accumulating fetches.
	let files = &mut app.files;
	files.fetches.retain(|fetch| {
		if let Fetching::Page(ask) = &fetch.what
			&& !ask.wanted()
		{
			files.client.cancel_bytes(fetch.ticket);
			return false;
		}
		true
	});
	let asked: Vec<_> = app
		.session
		.hosts()
		.iter()
		.filter(|host| !on_this_machine(host.id))
		.filter_map(|host| Some((host.id, host.link.client()?.page_asks())))
		.filter(|(_, asks)| !asks.is_empty())
		.collect();
	for (host, asks) in asked {
		for ask in asks {
			let ticket = app.files.client.page_bytes(host, &ask);
			app.files.fetches.push(Fetch {
				ticket,
				what: Fetching::Page(ask),
				bytes: Vec::new(),
				size: 0,
			});
		}
	}
}
