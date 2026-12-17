//! 真交接验收：pane 里的进程必须活过 daemon 替换。
//! 这是 handoff 唯一有意义的标准——进程没死、输出继续、屏幕还在。

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pi-dock")
}

fn wait_sock(path: &PathBuf, want: bool, within: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(within);
    while Instant::now() < deadline {
        if path.exists() == want {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

fn children(pid: u32) -> Vec<u32> {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) else {
        return Vec::new();
    };
    text.split_whitespace().filter_map(|x| x.parse().ok()).collect()
}

fn alive(pid: u32) -> bool {
    pi_dock::pty::alive(pid)
}

/// 断言失败（panic 展开）也要把子进程收走：importer 一旦留下就是握着 PTY 的野生 daemon，
/// 本机曾经一次跑出 15 个 `--import-handoff` 残留。
struct Reap(Vec<Child>);
impl Drop for Reap {
    fn drop(&mut self) {
        for c in self.0.iter_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn wait_gone(pid: u32, secs: u64) -> bool {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    !alive(pid)
}

/// 读到指定 op 的消息为止（中间可能夹着 screen/layout 推送）。
/// 这条连接上没有 SCM_RIGHTS，可以放心用 BufReader。
fn read_op(stream: &mut UnixStream, want: &str, within: Duration) -> Option<serde_json::Value> {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    reader.get_mut().set_read_timeout(Some(within)).ok();
    let deadline = Instant::now() + within;
    let mut line = String::new();
    while Instant::now() < deadline {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    if v.get("op").and_then(|o| o.as_str()) == Some(want) {
                        return Some(v);
                    }
                }
            }
        }
    }
    None
}

fn send(stream: &mut UnixStream, msg: &str) {
    stream.write_all(format!("{msg}\n").as_bytes()).unwrap();
    stream.flush().ok();
}

/// 读到第一份 layout。返回是否成功。
fn warm(stream: &mut UnixStream) -> bool {
    send(stream, r#"{"op":"resize","cols":90,"rows":28}"#);
    stream.set_read_timeout(Some(Duration::from_secs(6))).ok();
    let mut buf = Vec::new();
    let mut chunk = [0u8; 65536];
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(_) => break,
        }
        if String::from_utf8_lossy(&buf).contains("\"op\":\"layout\"") {
            return true;
        }
    }
    false
}

/// 屏幕里出现过的所有 tick 序号（去重排序）。
fn tick_set(blob: &[u8]) -> Vec<u32> {
    let text = String::from_utf8_lossy(blob);
    let mut out: Vec<u32> = Vec::new();
    for (idx, _) in text.match_indices("tick-") {
        let digits: String = text[idx + 5..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u32>() {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out.sort_unstable();
    out
}

/// 从已读到的字节里挑出最大 tick 数字。
fn max_tick(blob: &[u8]) -> u32 {
    let text = String::from_utf8_lossy(blob);
    let mut out = 0u32;
    for (idx, _) in text.match_indices("tick-") {
        let digits: String = text[idx + 5..].chars().take_while(|c| c.is_ascii_digit()).collect();
        if let Ok(n) = digits.parse::<u32>() {
            out = out.max(n);
        }
    }
    out
}

#[test]
fn pane_processes_survive_a_daemon_handoff() {
    let dir = std::env::temp_dir().join(format!("pi-dock-live-handoff-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("pi-dock.sock");
    let old = Command::new(bin())
        .arg("--server")
        .env("PI_DOCK_DIR", &dir)
        .env("PI_DOCK_PI", "/bin/true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_sock(&sock, true, 15), "旧 daemon 没起");
    let old_pid = old.id();
    let mut reap = Reap(vec![old]);

    let mut c = UnixStream::connect(&sock).unwrap();
    assert!(warm(&mut c), "旧 daemon 没回 layout");
    send(
        &mut c,
        // 每 50ms 一行：慢到 28 行的屏幕窗口能覆盖住连续区间，缺号才说明真出了问题。
        // 提速反而让断言失效（高速时屏幕只是滑动窗，帧间滚掉的行本来就是缺号）。
        r#"{"op":"input","data":"for i in $(seq 1 400); do echo tick-$i; sleep 0.05; done\n"}"#,
    );
    std::thread::sleep(Duration::from_secs(2));
    let shell = *children(old_pid).first().expect("旧 daemon 应该有 pane 子进程");
    assert!(alive(shell), "pane shell 应该在跑");

    send(&mut c, r#"{"op":"handoff_start"}"#);
    let v = read_op(&mut c, "handoff_ready", Duration::from_secs(10)).expect("没拿到 handoff_ready");
    let handoff_sock = PathBuf::from(v.get("sock").and_then(|s| s.as_str()).unwrap());
    let token = v.get("token").and_then(|s| s.as_str()).unwrap().to_string();

    let fresh = Command::new(bin())
        .args(["--import-handoff", handoff_sock.to_str().unwrap(), &token])
        .env("PI_DOCK_DIR", &dir)
        .env("PI_DOCK_PI", "/bin/true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    // 旧 daemon 交完 fd 会退出并删掉 handoff socket。
    assert!(wait_sock(&handoff_sock, false, 30), "交接没在 30 秒内完成");
    let fresh_pid = fresh.id();
    reap.0.push(fresh);
    assert!(wait_gone(old_pid, 15), "旧 daemon 该退出了");
    assert!(alive(shell), "★ pane 进程必须活过交接（handoff 的全部意义）");

    // 新 daemon 继续读同一个 PTY：tick 数字要能超过交接时的值。
    let mut c2 = UnixStream::connect(&sock).unwrap();
    assert!(warm(&mut c2), "新 daemon 没回 layout");
    let mut blob = Vec::new();
    let mut chunk = [0u8; 65536];
    let deadline = Instant::now() + Duration::from_secs(6);
    while Instant::now() < deadline {
        match c2.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => blob.extend_from_slice(&chunk[..n]),
        }
    }
    let tick = max_tick(&blob);
    assert!(tick > 0, "新 daemon 没读到 pane 输出");
    // 断言：tick 序号连续。交接时若没暂停旧端读线程，两边会瓜分同一个 PTY 的字节流，
    // 行会被撕成 "tic" / "k-7"，序号就出现缺号。
    // 注意：pause 这条本身没被这个断言稳定钉住 —— 新旧读线程的重叠窗口只有几十毫秒，
    // 慢速输出下撕碎的残行会滚出 28 行的屏幕窗口。它是靠设计（commit 前必须 pause）
    // 和手工端到端验证（tick 32..102 无缺号）保证的。
    let nums = tick_set(&blob);
    assert!(nums.len() >= 3, "屏幕里 tick 太少，无法判断连续性: {nums:?}");
    let missing: Vec<u32> = (nums[0]..=nums[nums.len() - 1]).filter(|n| !nums.contains(n)).collect();
    assert!(missing.is_empty(), "交接期间输出被瓜分或丢字节，缺号: {missing:?}");

    send(&mut c2, r#"{"op":"stop"}"#);
    assert!(wait_gone(fresh_pid, 15), "stop 之后新 daemon 该退出（留着就是野生 importer）");
    drop(reap);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn wrong_token_leaves_the_old_daemon_serving() {
    // 回滚路径：token 不对时旧 daemon 必须恢复读线程、继续服务，不能退出。
    let dir = std::env::temp_dir().join(format!("pi-dock-handoff-rollback-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sock = dir.join("pi-dock.sock");
    let old = Command::new(bin())
        .arg("--server")
        .env("PI_DOCK_DIR", &dir)
        .env("PI_DOCK_PI", "/bin/true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_sock(&sock, true, 15), "daemon 没起");
    let old_pid = old.id();
    let mut reap = Reap(vec![old]);

    let mut c = UnixStream::connect(&sock).unwrap();
    assert!(warm(&mut c), "daemon 没回 layout");
    send(&mut c, r#"{"op":"handoff_start"}"#);
    let v = read_op(&mut c, "handoff_ready", Duration::from_secs(8)).expect("没拿到 handoff_ready");
    let handoff_sock = PathBuf::from(v.get("sock").and_then(|s| s.as_str()).unwrap());

    // 用错 token 去领 fd，并且故意不等到超时：直接把它当子进程杀掉。
    let bad = Command::new(bin())
        .args(["--import-handoff", handoff_sock.to_str().unwrap(), "错的token"])
        .env("PI_DOCK_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let bad_pid = bad.id();
    reap.0.push(bad);
    assert!(wait_gone(bad_pid, 15), "错 token 的 importer 应该自己退出");
    assert!(alive(old_pid), "旧 daemon 不该因为交接失败就退出");
    // 恢复后还能正常服务：新连接照样能拿到 layout。
    let mut c3 = UnixStream::connect(&sock).unwrap();
    assert!(warm(&mut c3), "交接失败后旧 daemon 应该继续服务");
    send(&mut c3, r#"{"op":"stop"}"#);
    assert!(wait_gone(old_pid, 15), "stop 之后旧 daemon 该退出");
    drop(reap);
    let _ = std::fs::remove_dir_all(&dir);
}
