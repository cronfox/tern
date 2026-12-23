//! Generates the daemon protocol's messages from `proto/*.proto` into
//! `OUT_DIR` (`src/pb.rs` includes them): protox compiles the schema in pure
//! Rust, so no `protoc` is needed, and prost-build writes the Rust with
//! every `bytes` field as a `bytes::Bytes` (a payload decodes as a slice of
//! the frame it came in, not a copy) and every map as a `BTreeMap`.
//!
//! On Windows targets it also embeds Tern's icon (`assets/icon/tern.ico`)
//! in the executable as icon resource 1: the icon Explorer, pinned taskbar
//! buttons, shortcuts and file-type `DefaultIcon`s (`"<exe>",0`) show.
//! `rc.exe` compiles it on Windows, `llvm-rc` when cross-compiling
//! (cargo-xwin sets it up; `RC` or `RC_<target>` pick another). Without a
//! resource compiler the executable builds without the icon and Cargo
//! prints a warning.
//!
//! Nothing of the web client (`app/tern-web`) goes into the executable: a
//! release's `tern web serve` takes its JS glue and the wasm's digest from
//! the release's signed manifest on the build service at run time
//! (`src/daemon/web.rs`), so building `tern` never waits for the web build.
//!
//! On Apple targets with `TERN_NO_EXPORTS` set (macOS release packaging,
//! `tools/build/package-tern.sh`; iOS release builds, `tools/ios/build.sh`)
//! `tern` links with `-no_exported_symbols` (tern-tray's build script
//! does the same for `tern-tray`): no dyld export trie, which stripping the
//! symbol table leaves in place. It goes to this package's binary alone; as
//! a global link argument it reached dependencies' cdylibs too, where
//! ld64.lld refuses it beside rustc's export list.
//!
//! `cfg(cloud)` marks builds that offer Send to cloud: the `cloud` feature on
//! a desktop target (neither wasm nor iOS).
//!
//! `cfg(workplane)` marks builds that offer the Workplane: the `workplane`
//! feature on a native target. Never the web client: wasm-pack builds
//! tern-web, and workspace feature unification (.cargo/config.toml)
//! gives a workspace crate the build doesn't select, as this one there, its
//! default features.

use std::env;

use embed_resource::CompilationResult;

/// The protocol schema: the daemon's file importing the file hub's and the
/// canvas hub's, and the network service's handshake importing the
/// daemon's.
const PROTOS: [&str; 7] = [
	"proto/daemon.proto",
	"proto/canvas.proto",
	"proto/files.proto",
	"proto/remote.proto",
	"proto/archive.proto",
	"proto/hex.proto",
	"proto/text_pages.proto",
];

fn main() {
	protocol();
	icon();
	exports();
	stencil_cfg::emit();
	cloud();
	workplane();
}

/// Sets `cfg(cloud)` when the `cloud` feature is on and the target is a
/// desktop, the hosts that send tabs to cloud machines.
fn cloud() {
	println!("cargo::rustc-check-cfg=cfg(cloud)");
	if stencil_cfg::is_desktop() && env::var_os("CARGO_FEATURE_CLOUD").is_some() {
		println!("cargo::rustc-cfg=cloud");
	}
}

/// Sets `cfg(workplane)` when the `workplane` feature is on and the target
/// is native (the web's build can't leave the feature out: module docs).
fn workplane() {
	println!("cargo::rustc-check-cfg=cfg(workplane)");
	if !stencil_cfg::is_wasm() && env::var_os("CARGO_FEATURE_WORKPLANE").is_some() {
		println!("cargo::rustc-cfg=workplane");
	}
}

/// Links `tern` without dyld exports when packaging for Apple
/// targets asks (`TERN_NO_EXPORTS`); nothing otherwise.
fn exports() {
	println!("cargo::rerun-if-env-changed=TERN_NO_EXPORTS");
	if env::var("CARGO_CFG_TARGET_VENDOR").as_deref() != Ok("apple") {
		return;
	}
	if env::var_os("TERN_NO_EXPORTS").is_some_and(|value| !value.is_empty() && value != "0") {
		println!("cargo::rustc-link-arg-bins=-Wl,-no_exported_symbols");
	}
}

/// Writes `tern.daemon.rs`, `tern.canvas.rs`, `tern.files.rs` and
/// `tern.remote.rs` to `OUT_DIR`.
fn protocol() {
	for proto in PROTOS {
		println!("cargo::rerun-if-changed={proto}");
	}
	let descriptors = protox::compile(PROTOS, ["proto"])
		.unwrap_or_else(|error| panic!("the daemon protocol schema does not compile:\n{error:?}"));
	prost_build::Config::new()
		.bytes(["."])
		.btree_map(["."])
		.skip_debug([".tern.files.ArchiveRequest"])
		.compile_fds(descriptors)
		.expect("writing the daemon protocol's messages");
}

/// Embeds the Windows icon resource; nothing on other targets.
fn icon() {
	println!("cargo::rerun-if-changed=assets/icon/tern.ico");
	println!("cargo::rerun-if-changed=tern.rc");
	if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
		return;
	}
	match embed_resource::compile_for("tern.rc", ["tern"], embed_resource::NONE) {
		CompilationResult::Ok => {},
		result => println!("cargo::warning=tern.exe is built without its icon ({result})"),
	}
}
