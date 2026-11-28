//! Shared modules for the Fleetglass binaries (overlay + settings UI).

pub mod ipc;

use std::path::PathBuf;

/// `~/.config/fleetglass/` — settings, thumbnail positions, shortcut
/// credential. Migrated from the Python app's `podsight` dir.
pub fn config_dir() -> PathBuf {
    PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/".into()))
        .join(".config/fleetglass")
}
