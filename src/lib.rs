pub mod daemon;
pub mod handoff;
pub mod hook;
pub mod skill;
pub mod import_herdr;
pub mod jsonl;
pub mod layout;
pub mod osc;
pub mod proto;
pub mod pty;
pub mod screen;
pub mod tasks;
pub mod ui;
pub mod update;

use std::path::PathBuf;

/// 用户主目录。全项目只在这里兜底一次：HOME 没设（裸服务、cron 之类）才退回 /root。
pub fn home_dir() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/root"))
}

/// 一套独立的 pi-dock：自己的 daemon、layout、socket。
/// 本地一套、ssh 远程一套，界面设置和窗口尺寸就完全不相干。
pub fn instance_dir(name: &str) -> PathBuf {
    let home = home_dir();
    home.join(format!(".config/pi-dock-{name}"))
}

pub fn dock_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("PI_DOCK_DIR") {
        return PathBuf::from(dir);
    }
    let home = home_dir();
    home.join(".config/pi-dock")
}
