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

/// 向 daemon 发一次性 op（inject/task_*）：连上→发一行→读一行 ack。不注册 client。
fn one_shot(msg: &crate::proto::ClientMsg) -> Result<serde_json::Value, String> {
    let dir = crate::dock_dir();
    let mut sock = UnixStream::connect(dir.join("pi-dock.sock")).map_err(|e| format!("连不上 daemon: {e}"))?;
    sock.set_read_timeout(Some(Duration::from_secs(5))).ok();
    let line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
    sock.write_all(format!("{line}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut got = String::new();
    BufReader::new(sock).read_line(&mut got).map_err(|e| format!("读 ack: {e}"))?;
    serde_json::from_str(got.trim()).map_err(|e| format!("ack 解析失败: {e}；原文 {}", got.trim()))
}

/// 目标解析（冻结稿：协议零语义，bot 名能命中是因为侧栏已把 bot 卡钉成 bot 名）。
/// 优先级：纯数字=id > 名字全等 > 名字唯一子串；歧义报错让人改敲 id。
pub fn resolve_card(cards: &[serde_json::Value], target: &str) -> Result<u64, String> {
    let target = target.trim();
    if let Ok(id) = target.parse::<u64>() {
        if cards.iter().any(|c| c.get("id").and_then(|v| v.as_u64()) == Some(id)) {
            return Ok(id);
        }
        return Err(format!("没有 tab #{id}"));
    }
    let hit = name_of;
    let ids = |list: Vec<&serde_json::Value>| -> Vec<u64> {
        list.into_iter().filter_map(|c| c.get("id").and_then(|v| v.as_u64())).collect()
    };
    // 寻址四级优先（coordinator 定案）：bot 名精确 > 显示名精确 > bot 名子串 > 显示名子串。
    // 显示名去 π 化后尾段含 bot 名，但寻址仍优先 bot_name 字段（精确级 + 未启动卡兜底）。
    let exact_bot: Vec<_> = cards.iter().filter(|c| bot_name_of(c) == Some(target)).collect();
    if exact_bot.len() == 1 {
        return Ok(ids(exact_bot)[0]);
    }
    if exact_bot.len() > 1 {
        return Err(format!("{target} 命中 {} 个同名 bot，用 id", exact_bot.len()));
    }
    let sub_bot: Vec<_> = cards.iter().filter(|c| bot_name_of(c).is_some_and(|n| n.contains(target))).collect();
    if sub_bot.len() == 1 {
        return Ok(ids(sub_bot)[0]);
    }
    if sub_bot.len() > 1 {
        return Err(format!("{target} 匹配到 {} 个 bot 名，用 id 吧", sub_bot.len()));
    }
    let exact: Vec<_> = cards.iter().filter(|c| hit(c) == Some(target)).collect();
    if exact.len() == 1 {
        return Ok(ids(exact)[0]);
    }
    if exact.len() > 1 {
        return Err(format!("{target} 命中 {} 个同名 tab，用 id", exact.len()));
    }
    let sub: Vec<_> = cards.iter().filter(|c| hit(c).is_some_and(|n| n.contains(target))).collect();
    match sub.len() {
        1 => Ok(ids(sub)[0]),
        0 => Err(format!("找不到会话 {target}")),
        n => Err(format!("{target} 匹配到 {n} 个 tab（{}），用 id 吧", sub.iter().filter_map(|c| hit(c)).collect::<Vec<_>>().join("、"))),
    }
}

/// 卡片名字段（闭包写不了这个生命期，普通函数可以）。
fn name_of(c: &serde_json::Value) -> Option<&str> {
    c.get("name").and_then(|n| n.as_str())
}

/// bot 目录名字段（仅 bot 卡非空）：按 bot 名寻址的第一/二级靠它，显示名尾段只是人眼可读。
fn bot_name_of(c: &serde_json::Value) -> Option<&str> {
    c.get("bot_name").and_then(|n| n.as_str()).filter(|s| !s.is_empty())
}

/// `pi-dock send <tab-id|名字> <文本...>`：原样写进目标 PTY 并以回车提交。
pub fn send(target: &str, text: &str) -> Result<(), String> {
    let cards = cards(&crate::dock_dir())?;
    let tab = resolve_card(&cards, target)?;
    let ack = one_shot(&crate::proto::ClientMsg::Inject { tab, text: format!("{text}\r") })?;
    print_ack(&ack)
}

/// `pi-dock task add` 的参数拆分：flag 吃掉自己的值，其余按位置落 pos。
/// 抽成纯函数是为了钉住回归：flag 值泄进 message 曾经只在真联调里暴露。
#[allow(clippy::type_complexity)]
pub fn task_add_args(rest: &[String]) -> Result<(Vec<String>, Option<u64>, Option<String>, bool, Option<String>, Option<String>), String> {
    let (mut pos, mut every, mut at, mut queue, mut spawn, mut on) = (Vec::new(), None, None, false, None, None);
    let mut i = 0;
    while i < rest.len() {
        match rest[i].as_str() {
            "--every" => {
                let v = rest.get(i + 1).ok_or("--every 缺参数")?;
                every = Some(crate::tasks::parse_duration(v).ok_or(format!("时长看不懂: {v}（认 90s/10m/6h/2d）"))?);
                i += 2;
            }
            "--at" => {
                at = Some(rest.get(i + 1).ok_or("--at 缺参数")?.clone());
                i += 2;
            }
            "--weekly" => {
                on = Some(format!("w{}", rest.get(i + 1).ok_or("--weekly 缺参数（如 1,3,5）")?));
                i += 2;
            }
            "--monthly" => {
                on = Some(format!("m{}", rest.get(i + 1).ok_or("--monthly 缺参数（如 1,15）")?));
                i += 2;
            }
            "--spawn" => {
                spawn = Some(rest.get(i + 1).ok_or("--spawn 缺参数")?.clone());
                i += 2;
            }
            "--queue" => {
                queue = true;
                i += 1;
            }
            o => {
                pos.push(o.to_string());
                i += 1;
            }
        }
    }
    Ok((pos, every, at, queue, spawn, on))
}

/// `pi-dock task add|list|rm`。add 的日程/文本校验在 tasks::new_task，daemon 会再校一遍。
pub fn task(sub: &str, rest: &[String]) -> Result<(), String> {
    match sub {
        "add" => {
            let (pos, every, at, queue, spawn, on) = task_add_args(rest)?;
            if pos.len() < 3 {
                return Err("用法: pi-dock task add <tab> <名字> [--every 6h|--at 09:00] [--queue] [--spawn 'pi --bot x'] <消息...>".into());
            }
            let cards = cards(&crate::dock_dir())?;
            let tab = resolve_card(&cards, &pos[0])?;
            let task = crate::tasks::new_task(&pos[1], tab, &pos[2..].join(" "), every, at.as_deref(), on.as_deref(), if queue { "queue" } else { "" }, spawn.as_deref(), crate::tasks::now_ms())?;
            let ack = one_shot(&crate::proto::ClientMsg::TaskAdd { task: task.clone() })?;
            if ack.get("ok").and_then(|v| v.as_bool()) == Some(true) {
                let sched = crate::tasks::sched_text(&task);
                let next = ack["tasks"].as_array().and_then(|l| l.iter().find(|t| t["name"] == task.name).and_then(|t| t["next_ms"].as_u64())).unwrap_or(task.next_ms);
                println!("已添加 {}：tab #{}，{sched}，下次 {}", task.name, task.tab, crate::tasks::fmt_local(next));
                Ok(())
            } else {
                Err(ack.get("error").and_then(|e| e.as_str()).unwrap_or("未知错误").to_string())
            }
        }
        "list" => {
            let ack = one_shot(&crate::proto::ClientMsg::TaskList)?;
            let Some(list) = ack.get("tasks").and_then(|t| t.as_array()) else { return print_ack(&ack) };
            if list.is_empty() {
                println!("没有定时任务");
                return Ok(());
            }
            for t in list {
                // 反序列化回 Task 再走 sched_text：否则周/月任务会被误显成「每天 HH:MM」。
                let sched = serde_json::from_value::<crate::tasks::Task>(t.clone())
                    .map(|tk| crate::tasks::sched_text(&tk))
                    .unwrap_or_else(|_| "?".into());
                let pause = if t["paused"].as_bool().unwrap_or(false) { " [暂停]" } else { "" };
                let wake = if t["spawn"].as_str().is_some() { " [离线唤醒]" } else { "" };
                println!("{}  tab #{}  {sched}  下次 {}  上次 {}{wake}{pause}", t["name"].as_str().unwrap_or("?"), t["tab"], crate::tasks::fmt_local(t["next_ms"].as_u64().unwrap_or(0)), t["last_result"].as_str().unwrap_or("未触发"));
            }
            Ok(())
        }
        "rm" => {
            let name = rest.first().ok_or("用法: pi-dock task rm <名字>")?;
            let ack = one_shot(&crate::proto::ClientMsg::TaskRm { name: name.clone() })?;
            print_ack(&ack)
        }
        other => Err(format!("未知 task 子命令 {other}（add/list/rm）")),
    }
}

/// 订阅任务事件：连上→发 events→逐行打印 NDJSON，Ctrl-C 退出。给外部生产者和人用。
pub fn watch(names: Vec<String>) -> Result<(), String> {
    let dir = crate::dock_dir();
    let mut sock = UnixStream::connect(dir.join("pi-dock.sock")).map_err(|e| format!("连不上 daemon: {e}"))?;
    let msg = serde_json::to_string(&crate::proto::ClientMsg::Events { tasks: names }).map_err(|e| e.to_string())?;
    sock.write_all(format!("{msg}\n").as_bytes()).map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(sock);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return Ok(()),
            Ok(_) => {
                let t = line.trim_end();
                if t.contains("\"op\":\"ack\"") {
                    println!("订阅就绪（Ctrl-C 退出）");
                } else if !t.is_empty() {
                    println!("{t}");
                }
            }
        }
    }
}

fn print_ack(ack: &serde_json::Value) -> Result<(), String> {
    if ack.get("ok").and_then(|v| v.as_bool()) == Some(true) {
        Ok(())
    } else {
        Err(ack.get("error").and_then(|e| e.as_str()).unwrap_or("daemon 拒绝").to_string())
    }
}

/// 版本比较：剥 v 前缀，`.` 与 `+` 统一当段分隔（tag v0.1.2.43 vs Cargo 0.1.2+43 同值），逐段数值比。
pub fn version_newer(latest: &str, current: &str) -> bool {
    let parse = |s: &str| -> Vec<u64> {
        s.trim()
            .trim_start_matches('v')
            .split(|c| c == '.' || c == '+')
            .filter_map(|p| p.parse::<u64>().ok())
            .collect()
    };
    let (a, b) = (parse(latest), parse(current));
    for i in 0..a.len().max(b.len()) {
        let x = a.get(i).copied().unwrap_or(0);
        let y = b.get(i).copied().unwrap_or(0);
        if x != y {
            return x > y;
        }
    }
    false
}

/// 启动查版缓存：TTL 内不重复打网络（每次开界面都查太勤）。
const CHECK_TTL_MS: u64 = 6 * 3_600_000;
pub const CHECK_CACHE_NAME: &str = "update-check.json";

pub fn read_check_cache(dir: &std::path::Path) -> Option<(u64, String)> {
    let text = std::fs::read_to_string(dir.join(CHECK_CACHE_NAME)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let at = v.get("at_ms").and_then(|x| x.as_u64())?;
    let latest = v.get("latest").and_then(|x| x.as_str())?.to_string();
    Some((at, latest))
}

pub fn write_check_cache(dir: &std::path::Path, latest: &str) {
    let v = serde_json::json!({ "at_ms": crate::tasks::now_ms(), "latest": latest });
    let _ = std::fs::write(dir.join(CHECK_CACHE_NAME), v.to_string());
}

pub fn check_cache_fresh(at_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(at_ms) < CHECK_TTL_MS
}

/// 查 GitHub 最新 tag：无凭据、短超时；失败由调用方静默跳过（离线/墙都不该吵用户）。
pub fn latest_tag() -> Result<String, String> {
    let mut cmd = Command::new("curl");
    cmd.args([
        "-fsSL",
        "--connect-timeout",
        "4",
        "--max-time",
        "8",
        &format!("https://api.github.com/repos/{REPO}/releases/latest"),
    ]);
    if let Some(proxy) = std::env::var_os("PI_DOCK_PROXY") {
        cmd.arg("--proxy").arg(proxy);
    }
    let out = cmd.stdin(Stdio::null()).output().map_err(|e| format!("跑 curl: {e}"))?;
    if !out.status.success() {
        return Err(format!("curl 退出 {}", out.status));
    }
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).map_err(|e| format!("解析: {e}"))?;
    v.get("tag_name")
        .and_then(|t| t.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| "回包无 tag_name".into())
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
        let r = wait_taken(&dir, &handoff_sock, before.len());
        if r.is_ok() {
            refresh_companions();
        }
        return r;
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
    refresh_companions();
    Ok(())
}

/// 升级自带 companion 同步：二进制换新后把内嵌的会话扩展（hook）与 agent 技能（skill）
/// 都刷成同版本（各自幂等、拒覆盖他人文件）。用户痛点（别的机器要手动 install-hook/抄用法）
/// 根子就在这。运行中的 pi 进程仍需 /reload 才加载新 hook；新开的自动跟上。
fn refresh_companions() {
    match crate::hook::install() {
        Ok((path, true)) => println!("已同步会话扩展（新开的 pi 即生效，运行中的要 /reload）：{}", path.display()),
        Ok((_, false)) => {}
        Err(e) => println!("注意：会话扩展未更新（{e}）——改名活标题同步要新 hook，可手动 pi-dock install-hook"),
    }
    match crate::skill::install() {
        Ok((path, true)) => println!("已同步 agent 技能：{}", path.display()),
        Ok((_, false)) => {}
        Err(e) => println!("注意：agent 技能未更新（{e}）"),
    }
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
    // --fork + status()：新 daemon 归 init，update 这个短命 caller 不留僵尸子进程。
    let mut cmd = Command::new("setsid");
    cmd.arg("--fork")
        .arg(bin)
        .arg("--import-handoff")
        .arg(handoff_sock)
        .arg(token)
        .env("PI_DOCK_DIR", dir);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let status = cmd.status().map_err(|e| format!("起新 daemon: {e}"))?;
    if !status.success() {
        return Err(format!("setsid 起新 daemon 失败: {status}"));
    }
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

/// 寻址解析的契约：协议只认 id，名字/子串是 CLI 层的事。
#[cfg(test)]
mod cli_tests {
    use super::{resolve_card, task_add_args};
    use serde_json::json;

    fn cards() -> Vec<serde_json::Value> {
        vec![
            json!({"id": 1, "name": "pi-dock-dev"}),
            json!({"id": 3, "name": "letter-mp-ops"}),
            json!({"id": 8, "name": "独立站迁移方案"}),
            json!({"id": 9, "name": "ops 日报"}),
        ]
    }

    #[test]
    fn resolve_targets_id_exact_and_unique_substring() {
        let c = cards();
        assert_eq!(resolve_card(&c, "3"), Ok(3));
        assert_eq!(resolve_card(&c, " 3 "), Ok(3));
        assert_eq!(resolve_card(&c, "pi-dock-dev"), Ok(1), "全等命中显示名（此 fixture 无 bot_name 字段）");
        assert_eq!(resolve_card(&c, "独立站"), Ok(8), "唯一子串");
        assert_eq!(resolve_card(&c, "7"), Err("没有 tab #7".into()));
        let err = resolve_card(&c, "ops").unwrap_err();
        assert!(err.contains("匹配到"), "歧义要明说: {err}");
        assert!(resolve_card(&c, "nope").is_err());
        let dup = vec![json!({"id": 2, "name": "x"}), json!({"id": 5, "name": "x"})];
        assert!(resolve_card(&dup, "x").unwrap_err().contains("同名"));
    }

    #[test]
    fn resolve_prefers_bot_name_over_pi_display_name() {
        // fixture 用旧 π 格式存盘名：resolver 仍应先 hit bot_name 字段，再退显示名匹配。
        let c = vec![
            json!({"id": 29, "name": "π - Home Suggestions - root", "bot_name": "xops"}),
            json!({"id": 30, "name": "π - Home suggestions update - root", "bot_name": "gzh-ops"}),
            json!({"id": 8, "name": "π - 独立站迁移方案 - root", "bot_name": ""}),
        ];
        assert_eq!(resolve_card(&c, "xops"), Ok(29), "bot 名精确");
        assert_eq!(resolve_card(&c, "gzh-ops"), Ok(30));
        assert_eq!(resolve_card(&c, "gzh"), Ok(30), "bot 名子串");
        assert_eq!(resolve_card(&c, "迁移方案"), Ok(8), "显示名子串兜底");
        assert_eq!(resolve_card(&c, "Home Suggestions"), Ok(29), "显示名子串也中");
        let err = resolve_card(&c, "ops").unwrap_err();
        assert!(err.contains("bot 名"), "bot 名子串歧义要明说: {err}");
    }

    #[test]
    fn version_newer_compares_tag_and_cargo_forms() {
        use super::version_newer;
        assert!(version_newer("v0.1.2.43", "0.1.2+42"), "tag 四段 vs Cargo build 号");
        assert!(!version_newer("v0.1.2.42", "0.1.2+43"), "旧于当前不该报新");
        assert!(!version_newer("v0.1.2.43", "0.1.2+43"), "相等不报");
        assert!(version_newer("v0.2.0.1", "0.1.9+99"), "高位段优先");
        assert!(!version_newer("garbage", "0.1.2+43"), "解析不出段不报新");
    }

    #[test]
    fn task_add_args_flag_values_stay_out_of_message() {
        // 回归：--every 的值曾经泄进消息（"5s 做晨报"）。
        let v = |s: &[&str]| -> Vec<String> { s.iter().map(|x| x.to_string()).collect() };
        let (pos, every, at, queue, spawn, on) = task_add_args(&v(&["1", "morning", "--every", "5s", "做晨报"])).unwrap();
        assert_eq!(pos, v(&["1", "morning", "做晨报"]));
        assert_eq!(every, Some(5_000));
        assert_eq!(at, None);
        assert!(!queue);
        assert_eq!(spawn, None);
        assert_eq!(on, None, "没给 --weekly/--monthly 就是每天/间隔");
        let (pos, every, at, queue, spawn, on) = task_add_args(&v(&["bot:x", "n", "--at", "09:00", "--queue", "a b", "--every", "6h", "--spawn", "pi --bot x"])).unwrap();
        assert_eq!(pos, v(&["bot:x", "n", "a b"]), "flag 夹在消息中间也要被吃掉");
        assert_eq!((every, at.as_deref(), queue), (Some(21_600_000), Some("09:00"), true));
        assert_eq!(spawn.as_deref(), Some("pi --bot x"));
        assert_eq!(on, None);
        // 周/月：值进 on（带协议前缀），不泄进消息
        let (pos, _, at, _, _, on) = task_add_args(&v(&["3", "周报", "--weekly", "1,3,5", "--at", "09:00", "写周报"])).unwrap();
        assert_eq!((pos, at.as_deref(), on.as_deref()), (v(&["3", "周报", "写周报"]), Some("09:00"), Some("w1,3,5")));
        let (_, _, _, _, _, on) = task_add_args(&v(&["3", "月结", "--monthly", "1,15", "--at", "18:30", "对账"])).unwrap();
        assert_eq!(on.as_deref(), Some("m1,15"));
        assert!(task_add_args(&v(&["1", "n", "m", "--weekly"])).is_err(), "--weekly 缺值");
        assert!(task_add_args(&v(&["1", "n", "m", "--every"])).is_err(), "--every 缺值");
        assert!(task_add_args(&v(&["1", "n", "m", "--every", "wk"])).is_err(), "坏时长");
    }
}
