use crate::{daemon, home_dir};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// 发布仓库和产物名。`pi-dock update` 默认从这里下载预编译二进制，
/// 目标机器不需要 Rust 工具链。
pub const REPO: &str = "nephen/pi-dock";
pub const ASSET: &str = "pi-dock-x86_64-linux.tar.gz";

/// 源码目录，只在使用 `pi-dock update --source` 或下载失败回落时才需要。
pub fn source_dir() -> Result<PathBuf, String> {
    let dir = std::env::var_os("PI_DOCK_SRC")
        .map(PathBuf::from)
        .unwrap_or_else(|| home_dir().join("pi-dock"));
    if dir.join("Cargo.toml").is_file() {
        Ok(dir)
    } else {
        Err(format!("{} 不是 pi-dock 源码目录（用 PI_DOCK_SRC 指定）", dir.display()))
    }
}

fn cargo_bin() -> Result<PathBuf, String> {
    // "跑不起来"和"没装"要分开报：rustup 的 cargo 是 shim，HOME 或 default toolchain
    // 不对时它能启动但退出码非 0，笼统说"找不到 cargo"会把人查到别处去。
    let mut present_but_broken: Option<(PathBuf, String)> = None;
    for cand in [home_dir().join(".cargo/bin/cargo"), PathBuf::from("cargo")] {
        let mut cmd = Command::new(&cand);
        cmd.arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
        match cmd.output() {
            Err(_) => continue,
            Ok(out) if out.status.success() => return Ok(cand),
            Ok(out) => {
                let err = String::from_utf8_lossy(&out.stderr).trim().lines().next().unwrap_or("").to_string();
                present_but_broken = Some((cand, err));
            }
        }
    }
    if let Some((cand, err)) = present_but_broken {
        return Err(format!("{} 存在但跑不起来：{err}", cand.display()));
    }
    Err("找不到 cargo：源码构建需要 Rust 工具链（默认走预编译产物下载，不需要它）".into())
}

/// 从 `--version` 的输出里取版本号。"pi-dock 0.1.2+31" -> "0.1.2+31"。
/// update 靠它判断"是不是已经最新"，解析错了就会白装或漏装。
pub fn parse_version(text: &str) -> Option<String> {
    // 只认数字开头的 token。否则某个不打印版本号的二进制（老版本没有 --version）
    // 会把程序名 "pi-dock" 当成版本，两边相等 → update 永远误判"已是最新"。
    let last = text.trim().split_whitespace().last()?.trim();
    last.chars().next().filter(|c| c.is_ascii_digit())?;
    Some(last.to_string())
}

/// 跑 `bin --version`，拿到版本号。
pub fn version_of(bin: &Path) -> Option<String> {
    let out = Command::new(bin)
        .arg("--version")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    parse_version(&String::from_utf8_lossy(&out.stdout))
}

/// 从 GitHub Releases 下载最新产物并解出来，返回可执行文件路径。
/// 代理交给 curl：它会读 HTTPS_PROXY，也可以用 PI_DOCK_PROXY 显式指定。
pub fn download() -> Result<PathBuf, String> {
    let url = format!("https://github.com/{REPO}/releases/latest/download/{ASSET}");
    let tmp = std::env::temp_dir().join(format!("pi-dock-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).map_err(|e| format!("建临时目录: {e}"))?;
    let archive = tmp.join(ASSET);

    if Command::new("curl").arg("--version").stdout(Stdio::null()).status().is_err() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err("没有 curl".into());
    }
    let mut cmd = Command::new("curl");
    // --retry 默认只对 transient 错误重试；国内访问 GitHub 最常见的是 SSL EOF /
    // 连接重置（curl 56），不加 --retry-all-errors 就是试一次直接放弃。
    cmd.args(["-fsSL", "--retry", "3", "--retry-all-errors", "--connect-timeout", "8", "--max-time", "120"]);
    if let Some(proxy) = std::env::var_os("PI_DOCK_PROXY") {
        cmd.arg("--proxy").arg(proxy);
    }
    let status = cmd
        .arg("-o")
        .arg(&archive)
        .arg(&url)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("跑 curl: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(format!("下载失败：{url}"));
    }
    let status = Command::new("tar")
        .args(["xzf"])
        .arg(&archive)
        .arg("-C")
        .arg(&tmp)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("跑 tar: {e}"))?;
    if !status.success() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err("产物解压失败（包可能坏了）".into());
    }
    let bin = tmp.join("pi-dock");
    if !bin.is_file() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err("产物里没有 pi-dock 可执行文件".into());
    }
    // 立刻验一次：平台不对（比如 macOS 上下了 Linux 包）在这里就拦住，
    // 而不是换完二进制才发现 daemon 起不来。
    if version_of(&bin).is_none() {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err("下载的二进制跑不起来（平台不对？）".into());
    }
    Ok(bin)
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

pub fn run(assume_yes: bool, via_handoff: bool, from_source: bool) -> Result<(), String> {
    let dir = crate::dock_dir();
    let current = std::env::current_exe().map_err(|e| e.to_string())?;
    let now = version_of(&current).unwrap_or_else(|| "未知".into());

    // 新二进制先拿到手：下载/构建都不会影响正在跑的会话，等真要替换时才检查 busy。
    let new_bin = if from_source {
        let (src, cargo) = (source_dir()?, cargo_bin()?);
        println!("从源码构建 {} …", src.display());
        build(&src, &cargo)?
    } else {
        println!("下载最新产物（github.com/{REPO}）…  当前版本 {now}");
        match download() {
            Ok(bin) => bin,
            Err(e) => {
                println!("下载没成（{e}），改用本地源码构建。");
                let (src, cargo) = (source_dir()?, cargo_bin()?);
                build(&src, &cargo)?
            }
        }
    };
    let got = version_of(&new_bin).unwrap_or_default();
    if !from_source && got == now && std::env::var_os("PI_DOCK_FORCE").is_none() {
        let _ = std::fs::remove_dir_all(new_bin.parent().unwrap_or(std::path::Path::new("/tmp")));
        println!("已经是 {now}，什么都没动。（要重装就 PI_DOCK_FORCE=1 pi-dock update，要源码构建用 --source）");
        return Ok(());
    }
    println!("新版本：{now} → {got}");

    let before = cards(&dir).unwrap_or_default();
    let busy = busy(&before);
    if before.is_empty() {
        println!("daemon 没在跑或没有 tab，直接更新。");
    } else if via_handoff {
        let extra = if busy.is_empty() { String::new() } else { format!("（其中 {} 个正在跑）", busy.len()) };
        println!("当前 {} 个 tab{extra}，走交接：pane 里的进程不会被打断。", before.len());
    } else {
        println!("当前 {} 个 tab。", before.len());
        if !busy.is_empty() && !assume_yes {
            return Err(format!(
                "这些 tab 正在跑，重启 daemon 会打断它们：\n  {}\n等它们答完，或确认要打断就加 --yes（用 --handoff 可以不打断）",
                busy.join("\n  ")
            ));
        }
        if !busy.is_empty() {
            println!("按 --yes 打断 {} 个正在跑的 tab。", busy.len());
        }
    }

    if let Some(backup) = backup_layout(&dir)? {
        println!("已备份布局：{}", backup.display());
    }

    if via_handoff && !before.is_empty() {
        // 顺序很重要：先让旧 daemon 暂停读线程并开 handoff socket，再换二进制、
        // 起新 daemon 去领 fd。旧 daemon 只有在 new 端把读写端都 dup 好之后才会 commit。
        let (handoff_sock, token) = begin_handoff(&dir)?;
        swap_binary(&new_bin, &current)?;
        println!("已替换 {}", current.display());
        spawn_import(&current, &dir, &handoff_sock, &token)?;
        return wait_taken(&dir, &handoff_sock, before.len());
    }

    swap_binary(&new_bin, &current)?;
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

/// 告诉旧 daemon 准备交接，拿回 handoff socket 和 token。
fn begin_handoff(dir: &Path) -> Result<(PathBuf, String), String> {
    let mut sock = UnixStream::connect(dir.join("pi-dock.sock")).map_err(|e| format!("连不上 daemon: {e}"))?;
    sock.write_all(b"{\"op\":\"handoff_start\"}\n").map_err(|e| e.to_string())?;
    sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
    let mut line = String::new();
    BufReader::new(sock).read_line(&mut line).map_err(|e| e.to_string())?;
    let v: serde_json::Value = serde_json::from_str(line.trim()).map_err(|e| format!("交接回包解析失败: {e}"))?;
    if v.get("op").and_then(|o| o.as_str()) != Some("handoff_ready") {
        return Err(format!("daemon 没准备好交接：{}", line.trim()));
    }
    let sock_path = v.get("sock").and_then(|s| s.as_str()).unwrap_or_default().to_string();
    let token = v.get("token").and_then(|s| s.as_str()).unwrap_or_default().to_string();
    if sock_path.is_empty() || token.is_empty() {
        return Err("交接回包缺 sock/token".into());
    }
    Ok((PathBuf::from(sock_path), token))
}

fn spawn_import(bin: &Path, dir: &Path, handoff_sock: &Path, token: &str) -> Result<(), String> {
    let mut cmd = Command::new("setsid");
    cmd.arg(bin)
        .arg("--import-handoff")
        .arg(handoff_sock)
        .arg(token)
        .env("PI_DOCK_DIR", dir);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn().map_err(|e| format!("起新 daemon: {e}"))?;
    Ok(())
}

/// 等新 daemon 把主 socket 接过去（旧 daemon 交完会退，handoff socket 会被删）。
fn wait_taken(dir: &Path, handoff_sock: &Path, expected: usize) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if !handoff_sock.exists() {
            if let Ok(after) = cards(dir) {
                if after.len() != expected {
                    return Err(format!("交接后 tab 数变了：{expected} → {}", after.len()));
                }
                println!("交接完成：{} 个 tab 的进程没被打断。", after.len());
                return Ok(());
            }
        }
        if Instant::now() > deadline {
            return Err("交接超时：新 daemon 没接住（旧 daemon 应该已恢复服务）".into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
