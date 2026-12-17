//! handoff 孤儿进程验收：交接后 pane 进程数必须 == tab 数，连续两次不叠加，
//! 且除了正在服务的那个 daemon，不许留下任何 `--import-handoff` 进程。
//!
//! 钉的是这个真实事故（2026-12-17，本机 16 tab 叠出 40 个 pi）：`pty::dup` 出来的
//! reader/writer 没有 CLOEXEC，`pty::spawn` 的子进程又不关继承来的 fd，于是第 N 个
//! pane 握着前面 N-1 个 tab 的 master（实测 0/2/4/6/8/10 个 ptmx）。daemon 一退出，
//! PTY 因为 pane 自己还握着 master 而永不 EOF、不发 SIGHUP → 上一代 pane 变成 ppid=1
//! 的永生孤儿；新 daemon 按 layout 又拉起一代 → 每次 handoff/重启叠一层。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_pi-dock")
}

/// 系统里所有 PI_DOCK_DIR 精确等于 dir 的 pi-dock 进程：(pid, cmdline)。
fn dock_procs(dir: &Path) -> Vec<(u32, String)> {
    let want = format!("PI_DOCK_DIR={}", dir.display());
    let mut out = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap() {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else { continue };
        if !env.windows(want.len()).any(|w| w == want.as_bytes()) {
            continue;
        }
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline"))
            .map(|b| b.split(|c| *c == 0).filter(|s| !s.is_empty()).map(String::from_utf8_lossy).collect::<Vec<_>>().join(" "))
            .unwrap_or_default();
        // 只算 pi-dock 自己：pane（zsh/pi）的 environ 里同样有 PI_DOCK_DIR。
        if !cmd.contains("pi-dock") {
            continue;
        }
        out.push((pid, cmd));
    }
    out
}

/// 属于这个测试目录的 pane 进程（daemon 给每个 pane 注入了 PI_DOCK_PANE_ID）。
fn pane_procs(dir: &Path) -> Vec<(u32, String)> {
    let want_dir = format!("PI_DOCK_DIR={}", dir.display());
    let mut out = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap() {
        let Ok(entry) = entry else { continue };
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else {
            continue;
        };
        let Ok(env) = std::fs::read(format!("/proc/{pid}/environ")) else { continue };
        let hit = |needle: &str| env.windows(needle.len()).any(|w| w == needle.as_bytes());
        // 排除 pi-dock 自己：从 dock 的 pane 里跑测试时，daemon 会继承 PI_DOCK_PANE_ID，
        // 不清掉就会被当成 pane（这个测试第一版就是这么假的 4 个 pane）。
        let cmd = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
        if cmd.windows("pi-dock".len()).any(|w| w == b"pi-dock") {
            continue;
        }
        if hit(&want_dir) && env.windows("PI_DOCK_PANE_ID=".len()).any(|w| w == b"PI_DOCK_PANE_ID=") {
            let pane = String::from_utf8_lossy(&env)
                .split('\0')
                .find(|s| s.starts_with("PI_DOCK_PANE_ID="))
                .unwrap_or_default()
                .to_string();
            out.push((pid, pane));
        }
    }
    out.sort();
    out
}

/// pane 进程握着几个 PTY master（/dev/ptmx）。健康值是 0——它只该有 slave 当 0/1/2。
fn ptmx_count(pid: u32) -> usize {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return 0 };
    fds.filter_map(|e| e.ok())
        .filter(|e| std::fs::read_link(e.path()).map(|t| t.to_string_lossy().contains("ptmx")).unwrap_or(false))
        .count()
}

fn alive(pid: u32) -> bool {
    pi_dock::pty::alive(pid)
}

fn send(sock: &mut UnixStream, msg: &str) {
    sock.write_all(format!("{msg}\n").as_bytes()).unwrap();
    sock.flush().ok();
}

fn read_op(stream: &mut UnixStream, want: &str, within: Duration) -> Option<serde_json::Value> {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    reader.get_mut().set_read_timeout(Some(within)).ok();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(line.trim()) {
                    if v.get("op").and_then(|o| o.as_str()) == Some(want) {
                        return Some(v);
                    }
                }
            }
        }
    }
}

fn warm(sock: &mut UnixStream) -> bool {
    send(sock, r#"{"op":"resize","cols":100,"rows":30}"#);
    read_op(sock, "layout", Duration::from_secs(10)).is_some()
}

/// 断言失败也要把子进程收干净，否则测试自己就成了"残留 import 进程"的制造者。
struct Guard(Vec<Child>);
impl Drop for Guard {
    fn drop(&mut self) {
        for c in self.0.iter_mut() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn handoff(dir: &Path, guard: &mut Guard) -> u32 {
    let mut c = UnixStream::connect(dir.join("pi-dock.sock")).unwrap();
    assert!(warm(&mut c), "daemon 没回 layout");
    send(&mut c, r#"{"op":"handoff_start"}"#);
    let v = read_op(&mut c, "handoff_ready", Duration::from_secs(10)).expect("没拿到 handoff_ready");
    let handoff_sock = v.get("sock").and_then(|s| s.as_str()).unwrap().to_string();
    let token = v.get("token").and_then(|s| s.as_str()).unwrap().to_string();
    let child = Command::new(bin())
        .args(["--import-handoff", &handoff_sock, &token])
        .env("PI_DOCK_DIR", dir)
        .env("PI_DOCK_PI", "/bin/true")
        .env_remove("PI_DOCK_PANE_ID")
        .env_remove("PI_DOCK_ENV")
        .env_remove("PI_DOCK_SOCKET_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    guard.0.push(child);
    // 旧 daemon 交完会删掉 handoff socket 并退出
    let deadline = Instant::now() + Duration::from_secs(30);
    while Path::new(&handoff_sock).exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!Path::new(&handoff_sock).exists(), "交接没在 30 秒内完成");
    // 新 daemon 要能服务
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Ok(mut s) = UnixStream::connect(dir.join("pi-dock.sock")) {
            if warm(&mut s) {
                return pid;
            }
        }
        assert!(Instant::now() < deadline, "新 daemon 没接管 socket");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn handoff_never_leaves_orphan_panes_or_importers() {
    let dir = std::env::temp_dir().join(format!("pi-dock-it-orphans-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let tabs: Vec<String> = (1..=3)
        .map(|id| format!(r#"{{"id":{id},"cwd":"/tmp","session":null,"manual_name":null,"auto_title":"t{id}","args":[]}}"#))
        .collect();
    std::fs::write(
        dir.join("layout.json"),
        format!(r#"{{"version":1,"next_id":4,"focused":1,"sidebar_visible":true,"sidebar_width":26,"tabs":[{}]}}"#, tabs.join(",")),
    )
    .unwrap();

    let mut guard = Guard(Vec::new());
    let old = Command::new(bin())
        .arg("--server")
        .env("PI_DOCK_DIR", &dir)
        .env("PI_DOCK_PI", "/bin/true")
        .env("PI_DOCK_STARTUP_DELAY_MS", "0")
        // 在 dock 的 pane 里跑测试时，这三个变量会被继承进 daemon 再传给每个 pane，
        // 污染 pane 身份判定（hook 也会去连生产 socket）。一律清掉。
        .env_remove("PI_DOCK_PANE_ID")
        .env_remove("PI_DOCK_ENV")
        .env_remove("PI_DOCK_SOCKET_PATH")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    guard.0.push(old);
    assert!(
        {
            let deadline = Instant::now() + Duration::from_secs(15);
            while Instant::now() < deadline {
                if UnixStream::connect(dir.join("pi-dock.sock")).is_ok() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            UnixStream::connect(dir.join("pi-dock.sock")).is_ok()
        },
        "daemon 没起来"
    );

    // 等三个 pane 都起来
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if pane_procs(&dir).len() == 3 {
            break;
        }
        assert!(Instant::now() < deadline, "pane 没起满 3 个: {:?}", pane_procs(&dir));
        std::thread::sleep(Duration::from_millis(100));
    }
    let gen1: Vec<u32> = pane_procs(&dir).iter().map(|(p, _)| *p).collect();

    // ★ 根因断言：pane 不许握任何 PTY master（修复前第 N 个 pane 握 2×(N-1) 个）
    for (pid, pane) in pane_procs(&dir) {
        assert_eq!(ptmx_count(pid), 0, "{pane}(pid {pid}) 继承了别的 tab 的 master fd → daemon 退出后它会变永生孤儿");
    }

    // 连续两次交接：pane 必须是同一代、数量不涨、只留一个在服务
    let mut prev = gen1.clone();
    for round in 1..=2 {
        handoff(&dir, &mut guard);
        std::thread::sleep(Duration::from_millis(400));
        let now = pane_procs(&dir);
        assert_eq!(now.len(), 3, "第 {round} 次交接后 pane 数变了（叠加了新一代）: {now:?}");
        let pids: Vec<u32> = now.iter().map(|(p, _)| *p).collect();
        assert_eq!(pids, prev, "第 {round} 次交接后 pane 进程换了（说明没接住 fd，重新拉起了）");
        for (pid, pane) in &now {
            assert_eq!(ptmx_count(*pid), 0, "第 {round} 次交接后 {pane} 仍握着 master");
        }
        let docks = dock_procs(&dir);
        let importers: Vec<_> = docks.iter().filter(|(_, c)| c.contains("--import-handoff")).collect();
        assert_eq!(importers.len(), 1, "第 {round} 次交接后应只有 1 个在服务，实际: {docks:?}");
        assert_eq!(docks.len(), 1, "第 {round} 次交接后不许有第二个 pi-dock 进程: {docks:?}");
        prev = pids;
    }

    // ★ 交接来的 master 不许泄漏给之后新开的 tab（SCM_RIGHTS 收到的 fd 不带 CLOEXEC）
    {
        let mut c = UnixStream::connect(dir.join("pi-dock.sock")).unwrap();
        assert!(warm(&mut c));
        send(&mut c, r#"{"op":"new","args":""}"#);
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if pane_procs(&dir).len() == 4 {
                break;
            }
            assert!(Instant::now() < deadline, "新 tab 没起来: {:?}", pane_procs(&dir));
            std::thread::sleep(Duration::from_millis(100));
        }
        for (pid, pane) in pane_procs(&dir) {
            assert_eq!(ptmx_count(pid), 0, "交接后新开的 {pane}(pid {pid}) 又继承了 master（收到的 fd 缺 CLOEXEC）");
        }
    }

    // ★ 收尾断言：停掉 daemon 后 pane 必须全死——留一个就是孤儿
    let mut c = UnixStream::connect(dir.join("pi-dock.sock")).unwrap();
    send(&mut c, r#"{"op":"stop"}"#);
    drop(c);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let left = pane_procs(&dir).iter().filter(|(p, _)| alive(*p)).map(|(p, n)| (*p, n.clone())).collect::<Vec<_>>();
        if left.is_empty() {
            break;
        }
        assert!(Instant::now() < deadline, "daemon 停了还有 pane 活着（孤儿）: {left:?}");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(dock_procs(&dir).is_empty() || {
        std::thread::sleep(Duration::from_millis(500));
        dock_procs(&dir).is_empty()
    }, "停服后仍残留 pi-dock 进程: {:?}", dock_procs(&dir));

    drop(guard);
    let _ = std::fs::remove_dir_all(&dir);
}
