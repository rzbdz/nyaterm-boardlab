//! Native update HTTP adapter; invoked off the render thread.
//!
//! This fork has one update source: the GitHub releases of
//! `rzbdz/nyaterm-boardlab`. The upstream signed manifest
//! (`downloads.nyaterm.app`) is not published for this fork and is never
//! contacted; a repository with no release yet is reported as up to date.

pub fn check_native_update() -> Result<nyaterm_core::NativeUpdateInfo, String> {
    nyaterm_updater::github::check_native_update(env!("CARGO_PKG_VERSION"))
}
