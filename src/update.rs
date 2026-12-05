use crate::daemon;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 源码目录。pi-dock 没有发布服务器，update = 本地重新构建。
pub fn source_dir() -> Result<PathBuf, String> {
    let dir = std::env::var_os("PI_DOCK_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/root/pi-dock"));
    if dir.join("Cargo.toml").is_file() {
        Ok(dir)
    } else {
        Err(format!("{} 不是 pi-dock 源码目录（用 PI_DOCK_SRC 指定）", dir.display()))
    }
}

fn cargo_bin() -> Result<PathBuf, String> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/root"));
    for cand in [home.join(".cargo/bin/cargo"), PathBuf::from("/root/.cargo/bin/cargo"), PathBuf::from("cargo")] {
        let ok = Command::new(&cand)
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            return Ok(cand);
        }
    }
    Err("找不到 cargo，装 Rust 工具链或手动 build 后再跑".into())
}

pub fn build(src: &Path, cargo: &Path) -> Result<PathBuf, String> {
    let status = Command::new(cargo)
        .args(["build", "--release"])
        .current_dir(src)
        .status()
        .map_err(|e| format!("跑 cargo: {e}"))?;
    if !status.success() {
        return Err("cargo build --release 失败".into());
    }
    let bin = src.join("target/release/pi-dock");
    if !bin.is_file() {
        return Err(format!("构建没产出 {}", bin.display()));
    }
    Ok(bin)
}

/// 向 daemon 要一份 cards。用 op:list：不注册成 client，也不会改 pane 尺寸。
pub fn cards(dir: &Path) -> Result<Vec<serde_json::Value>, String> {
    let mut sock = UnixStream::connect(dir.join("pi-dock.sock")).map_err(|e| format!("连不上 daemon: {e}"))?;
    sock.set_read_timeout(Some(Duration::from_secs(3))).ok();
    sock.write_all(b"{\"op\":\"list\"}\n").map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(sock).read_line(&mut line).map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(line.trim()).map_err(|e| format!("回包解析失败: {e}"))?;
    Ok(v.get("cards").and_then(|c| c.as_array()).cloned().unwrap_or_default())
}

/// 正在跑的 tab——重启 daemon 会把它们的答案打断，必须先问用户。
pub fn busy(cards: &[serde_json::Value]) -> Vec<String> {
    cards
        .iter()
        .filter(|c| c.get("state").and_then(|s| s.as_str()) == Some("working"))
        .map(|c| format!("#{} {}", c.get("id").and_then(|i| i.as_u64()).unwrap_or(0), c.get("name").and_then(|n| n.as_str()).unwrap_or("")))
        .collect()
}

pub fn backup_layout(dir: &Path) -> Result<Option<PathBuf>, String> {
    let src = dir.join("layout.json");
    if !src.is_file() {
        return Ok(None);
    }
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let dst = dir.join(format!("layout.json.before-update-{stamp}"));
    std::fs::copy(&src, &dst).map_err(|e| e.to_string())?;
    Ok(Some(dst))
}

/// 原子替换：先写同目录临时文件再 rename。绝不 truncate 正在运行的 inode。
pub fn swap_binary(from: &Path, to: &Path) -> Result<(), String> {
    let tmp = to.with_extension("new");
    std::fs::copy(from, &tmp).map_err(|e| format!("写 {}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, to).map_err(|e| format!("换 {}: {e}", to.display()))?;
    Ok(())
}

fn wait_socket_gone(dir: &Path, within: Duration) -> bool {
    let sock = dir.join("pi-dock.sock");
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if !sock.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !sock.exists()
}

/// 停旧 daemon、用**给定路径**起新的，等 cards 可读。路径必须显式传：
/// 换完自身二进制后 current_exe() 是 `… (deleted)`，拿它 exec 起不来。
pub fn restart(dir: &Path, bin: &Path) -> Result<(), String> {
    if let Ok(mut sock) = UnixStream::connect(dir.join("pi-dock.sock")) {
        let _ = sock.write_all(b"{\"op\":\"stop\"}\n");
        let _ = sock.flush();
    }
    if !wait_socket_gone(dir, Duration::from_secs(10)) {
        return Err("旧 daemon 没退出，新二进制没生效；先 pi-dock stop 再试".into());
    }
    daemon::ensure_server_at(dir, bin)?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if cards(dir).is_ok() {
            return Ok(());
        }
        if Instant::now() > deadline {
            return Err("新 daemon 起来了但读不到 cards".into());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub fn run(assume_yes: bool) -> Result<(), String> {
    let dir = crate::dock_dir();
    let src = source_dir()?;
    let cargo = cargo_bin()?;

    let before = cards(&dir).unwrap_or_default();
    if before.is_empty() {
        println!("daemon 没在跑或没有 tab，直接更新。");
    } else {
        println!("当前 {} 个 tab。", before.len());
        let busy = busy(&before);
        if !busy.is_empty() && !assume_yes {
            return Err(format!(
                "这些 tab 正在跑，重启 daemon 会打断它们：\n  {}\n等它们答完，或确认要打断就加 --yes",
                busy.join("\n  ")
            ));
        }
        if !busy.is_empty() {
            println!("按 --yes 打断 {} 个正在跑的 tab。", busy.len());
        }
    }

    println!("构建 {} …", src.display());
    let built = build(&src, &cargo)?;
    let current = std::env::current_exe().map_err(|e| e.to_string())?;
    if let Some(backup) = backup_layout(&dir)? {
        println!("已备份布局：{}", backup.display());
    }
    swap_binary(&built, &current)?;
    println!("已替换 {}", current.display());
    restart(&dir, &current)?;
    let after = cards(&dir).unwrap_or_default();
    if before.len() != after.len() {
        println!("注意：更新前 {} 个 tab，更新后 {} 个。", before.len(), after.len());
    } else {
        println!("完成：{} 个 tab 已按 layout.json 恢复会话。", after.len());
    }
    Ok(())
}
