//! What the console and the helper on the machines have in common.

/// Of the whole workspace: both binaries are built from it.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A fingerprint of the helper's code, the same in both binaries when they were built from the same: so
/// the console can tell a machine that runs another build of the same version.
pub const CODE: &str = env!("CODE");

/// Where the helper is on a machine.
pub const HELPER: &str = "/opt/gh-runners/runner-helper";
