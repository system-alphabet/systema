//! Peer-authorization policy for the staging area.
//!
//! Staging areas are system-wide and identified by name only, so only root or
//! the UID running System A (or the per-user System A instance) may submit,
//! query or commit them.

/// The UID of the running System A (or per-user) instance.
pub fn current_uid() -> u32 {
    // SAFETY: `getuid` takes no arguments, cannot fail, and only reads the
    // calling process's real UID.
    unsafe { libc::getuid() }
}

/// Whether `peer_uid` may access staging areas.
///
/// Only UID 0 (root) and the UID running this instance are allowed.
pub fn can_access_staging(peer_uid: u32) -> bool {
    peer_uid == 0 || peer_uid == current_uid()
}
