pub mod daemon;
pub mod handoff;
pub mod hook;
pub mod import_herdr;
pub mod jsonl;
pub mod layout;
pub mod osc;
pub mod proto;
pub mod pty;
pub mod screen;
pub mod ui;
pub mod update;

use std::path::PathBuf;

pub fn dock_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("PI_DOCK_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/root"));
    home.join(".config/pi-dock")
}
