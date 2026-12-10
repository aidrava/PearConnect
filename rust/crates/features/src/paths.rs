//! Same locations as protocol.DATA_DIR / desktop_notify.ICON_DIR.

use std::path::PathBuf;

pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"))
}

/// `~/.local/share/pearconnect`
pub fn data_dir() -> PathBuf {
    home_dir().join(".local").join("share").join("pearconnect")
}

/// `~/.cache/pearconnect`
pub fn cache_dir() -> PathBuf {
    home_dir().join(".cache").join("pearconnect")
}
