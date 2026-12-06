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

/// 一套独立的 pi-dock：自己的 daemon、layout、socket。
/// 本地一套、ssh 远程一套，界面设置和窗口尺寸就完全不相干。
pub fn instance_dir(name: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/root"));
    home.join(format!(".config/pi-dock-{name}"))
}

pub fn dock_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("PI_DOCK_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/root"));
    home.join(".config/pi-dock")
}
