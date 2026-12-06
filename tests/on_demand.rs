//! tab 恢复策略：默认全部拉起（pi-mobile 要能在手机上接管所有会话），
//! PI_DOCK_ON_DEMAND=1 才走省内存的按需模式。

mod common;

use common::Daemon;
use std::io::{BufRead, BufReader, Write};
use std::time::{Duration, Instant};

fn layout(tabs: &[(&str, &str)], focused: u64) -> String {
    let mut items = Vec::new();
    for (i, (id, last_state)) in tabs.iter().enumerate() {
        items.push(format!(
            r#"{{"id":{id},"cwd":"/root","session":"/etc/hostname","manual_name":null,"auto_title":"标签{id}","args":[],"last_seq":0,"last_state":"{last_state}","last_summary":"上次说到第 {} 句"}}"#,
            i + 1
        ));
    }
    let next = tabs.len() as u64 + 1;
    format!(
        r#"{{"version":1,"next_id":{next},"focused":{focused},"sidebar_visible":true,"sidebar_width":32,"tabs":[{}]}}"#,
        items.join(",")
    )
}

/// 只数 pane 的 shell 进程：zsh 启动瞬间可能有临时子进程，直接数 children 会抖。
fn panes(pid: u32) -> Vec<u32> {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")) else {
        return Vec::new();
    };
    text.split_whitespace()
        .filter_map(|x| x.parse::<u32>().ok())
        .filter(|p| {
            let Ok(comm) = std::fs::read_to_string(format!("/proc/{p}/comm")) else { return false };
            matches!(comm.trim(), "zsh" | "bash" | "sh" | "dash" | "fish")
        })
        .collect()
}

fn wait_panes(pid: u32, want: usize, secs: u64) -> usize {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while panes(pid).len() < want && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    panes(pid).len()
}

/// 进程启动时刻（ms，自开机算）。用内核的 starttime 而不是"我什么时候观察到"，
/// 后者会被 zsh 自身启动耗时糊掉，测不出错峰。
fn pane_start_ms(pid: u32) -> u64 {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else { return 0 };
    let Some(rest) = stat.rsplit_once(')') else { return 0 };
    let Some(field) = rest.1.split_whitespace().nth(19) else { return 0 };
    let Ok(jiffies) = field.parse::<u64>() else { return 0 };
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
    jiffies * 1000 / hz
}

/// 已启动 pane 的启动时刻跨度（ms）。
fn pane_spread(pid: u32) -> u64 {
    let mut times: Vec<u64> = panes(pid).iter().map(|p| pane_start_ms(*p)).collect();
    if times.len() < 2 {
        return 0;
    }
    times.sort_unstable();
    times.last().unwrap() - times[0]
}

/// 手工起的 daemon 必须 RAII 收尾：断言失败 panic 时也要停掉，
/// 否则测试 daemon 会泄漏成常驻进程，还在 /tmp 留下没人听的 socket。
struct StaggerGuard {
    child: Option<std::process::Child>,
    dir: std::path::PathBuf,
}

impl StaggerGuard {
    fn pid(&self) -> u32 {
        self.child.as_ref().map(|c| c.id()).unwrap_or(0)
    }
}

impl Drop for StaggerGuard {
    fn drop(&mut self) {
        let sock = self.dir.join("pi-dock.sock");
        if let Ok(mut c) = std::os::unix::net::UnixStream::connect(&sock) {
            let _ = c.write_all(b"{\"op\":\"stop\"}\n");
            let _ = c.flush();
        }
        if let Some(mut child) = self.child.take() {
            let deadline = Instant::now() + Duration::from_secs(3);
            while child.try_wait().ok().flatten().is_none() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn cards(d: &Daemon) -> Vec<serde_json::Value> {
    let mut c = d.connect();
    c.write_all(b"{\"op\":\"list\"}\n").unwrap();
    c.flush().ok();
    c.set_read_timeout(Some(Duration::from_secs(6))).ok();
    let mut line = String::new();
    BufReader::new(c).read_line(&mut line).unwrap();
    let v: serde_json::Value = serde_json::from_str(line.trim()).expect("list 回包");
    v.get("cards").and_then(|c| c.as_array()).cloned().unwrap_or_default()
}

fn state_of(list: &[serde_json::Value], id: u64) -> String {
    list.iter()
        .find(|c| c.get("id").and_then(|i| i.as_u64()) == Some(id))
        .and_then(|c| c.get("state").and_then(|s| s.as_str()).map(str::to_string))
        .unwrap_or_default()
}

fn dir_for(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pi-dock-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn every_tab_gets_a_process_by_default() {
    // 回归：按需恢复会让未切过去的 tab 没有活进程，pi-mobile 在手机上就找不到那些会话。
    let dir = dir_for("restore-all");
    std::fs::write(dir.join("layout.json"), layout(&[("1", "idle"), ("2", "idle"), ("3", "idle")], 1)).unwrap();
    let d = Daemon::spawn(dir);
    assert_eq!(wait_panes(d.child.id(), 3, 10), 3, "默认必须把每个 tab 都拉起来");
    let got = cards(&d);
    assert_eq!(got.len(), 3);
    for id in [1, 2, 3] {
        assert_ne!(state_of(&got, id), "未启动", "默认模式下不该有未启动的 tab");
    }
}

#[test]
fn on_demand_mode_is_behind_an_env_flag() {
    let dir = dir_for("restore-ondemand");
    std::fs::write(dir.join("layout.json"), layout(&[("1", "idle"), ("2", "idle"), ("3", "idle")], 1)).unwrap();
    let d = Daemon::spawn_env(dir, &[("PI_DOCK_ON_DEMAND", "1")]);
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(panes(d.child.id()).len(), 1, "按需模式只该起 focused");
    let got = cards(&d);
    assert_eq!(got.len(), 3, "未启动的 tab 也要出现在侧栏");
    assert_eq!(state_of(&got, 2), "未启动");
    let idle = got.iter().find(|c| c.get("id").and_then(|i| i.as_u64()) == Some(2)).unwrap();
    assert!(idle["summary"].as_str().unwrap().contains("第 2 句"), "未启动的 tab 该还能认出自己: {idle}");

    let mut c = d.connect();
    c.write_all(b"{\"op\":\"focus\",\"id\":2}\n").unwrap();
    c.flush().ok();
    assert_eq!(wait_panes(d.child.id(), 2, 10), 2, "focus 过去该拉起进程");
    assert_ne!(state_of(&cards(&d), 2), "未启动");
}

#[test]
fn startup_is_staggered_so_twelve_pis_do_not_fire_at_once() {
    // 十几个 pi 同时 fork 再各自读几十 MB 会话文件，峰值会把机器顶死。
    // 不能走 Daemon::spawn：socket 是全部 spawn 完才 bind 的，等得到 socket 就说明
    // 已经起完了；而"我什么时候观察到"会被 zsh 自身启动耗时糊掉，所以比的是
    // 内核记录的进程启动时刻跨度。
    let dir = dir_for("restore-stagger");
    std::fs::write(
        dir.join("layout.json"),
        layout(&[("1", "idle"), ("2", "idle"), ("3", "idle"), ("4", "idle")], 1),
    )
    .unwrap();
    let child = std::process::Command::new(env!("CARGO_BIN_EXE_pi-dock"))
        .arg("--server")
        .env("PI_DOCK_DIR", &dir)
        .env("PI_DOCK_PI", "/bin/true")
        .env("PI_DOCK_STARTUP_DELAY_MS", "400")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let mut guard = StaggerGuard { child: Some(child), dir: dir.clone() };
    let pid = guard.pid();

    let sock = dir.join("pi-dock.sock");
    let deadline = Instant::now() + Duration::from_secs(20);
    while std::os::unix::net::UnixStream::connect(&sock).is_err() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(wait_panes(pid, 4, 10), 4, "错峰之后仍要全部拉起");
    let spread = pane_spread(pid);
    assert!(spread >= 900, "4 个 tab 的启动时刻只跨了 {spread}ms，错峰没生效");
}

#[test]
fn started_tabs_report_their_memory() {
    let dir = dir_for("restore-memory");
    std::fs::write(dir.join("layout.json"), layout(&[("1", "idle"), ("2", "idle")], 1)).unwrap();
    let d = Daemon::spawn(dir);
    let deadline = Instant::now() + Duration::from_secs(10);
    let got = loop {
        let got = cards(&d);
        if got.iter().all(|c| c["memory_mb"].as_u64().unwrap_or(0) > 0) || Instant::now() > deadline {
            break got;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    for card in &got {
        let mb = card["memory_mb"].as_u64().unwrap_or(0);
        // daemon 只传数字，格式化（312M / 1.5G）是显示层的事。
        assert!(mb > 0, "每个 tab 都该报内存 MB: {card}");
    }
}
