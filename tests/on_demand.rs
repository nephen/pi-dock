//! 按需恢复：daemon 不该为每个布局里的 tab 都拉起一个 pi 进程。
//! 12 个 tab 全恢复 = 12 个 node 进程 ≈ 3 GB，实测会把机器顶到卡死。

mod common;

use common::Daemon;
use std::io::{BufRead, BufReader, Write};
use std::time::Duration;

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
            let comm = comm.trim();
            matches!(comm, "zsh" | "bash" | "sh" | "dash" | "fish")
        })
        .collect()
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

/// 发 focus 并等 pane 数变成期望值：spawn 是异步的，固定 sleep 会抖。
fn focus_and_wait(d: &Daemon, id: u64, want: usize) {
    let before = panes(d.child.id()).len();
    let mut c = d.connect();
    c.write_all(format!(r#"{{"op":"focus","id":{id}}}
"#).as_bytes()).unwrap();
    c.flush().ok();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while panes(d.child.id()).len() < before.max(want) && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    std::thread::sleep(Duration::from_millis(200));
}

fn state_of(list: &[serde_json::Value], id: u64) -> String {
    list.iter()
        .find(|c| c.get("id").and_then(|i| i.as_u64()) == Some(id))
        .and_then(|c| c.get("state").and_then(|s| s.as_str()).map(str::to_string))
        .unwrap_or_default()
}

#[test]
fn idle_tabs_do_not_get_a_process_until_you_switch_to_them() {
    let dir = std::env::temp_dir().join(format!("pi-dock-ondemand-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("layout.json"), layout(&[("1", "idle"), ("2", "idle"), ("3", "idle")], 1)).unwrap();
    let d = Daemon::spawn(dir);

    // 只该有 focused 那一个 pane 进程。
    assert_eq!(panes(d.child.id()).len(), 1, "3 个 idle tab 不该拉起 3 个进程");

    let got = cards(&d);
    assert_eq!(got.len(), 3, "未启动的 tab 也必须出现在侧栏，否则切不过去");
    assert_ne!(state_of(&got, 1), "未启动");
    assert_eq!(state_of(&got, 2), "未启动");
    assert_eq!(state_of(&got, 3), "未启动");

    // 未启动的 tab 还得能认出自己是谁（靠 last_summary）。
    let idle = got.iter().find(|c| c.get("id").and_then(|i| i.as_u64()) == Some(2)).unwrap();
    assert!(idle["summary"].as_str().unwrap().contains("第 2 句"), "摘要丢了: {idle}");

    // 切过去 → 才 spawn。
    focus_and_wait(&d, 2, 2);
    assert_eq!(panes(d.child.id()).len(), 2, "切到 tab 2 后应该多一个进程");
    assert_ne!(state_of(&cards(&d), 2), "未启动");
}

#[test]
fn tabs_that_were_working_get_restarted() {
    let dir = std::env::temp_dir().join(format!("pi-dock-ondemand-work-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // focused 是 1，但 tab 3 上次正在跑：两个都该自动拉起。
    std::fs::write(dir.join("layout.json"), layout(&[("1", "idle"), ("2", "idle"), ("3", "working")], 1)).unwrap();
    let d = Daemon::spawn(dir);
    assert_eq!(panes(d.child.id()).len(), 2, "focused + 上次 working 的 tab 该自动拉起");
    assert_eq!(state_of(&cards(&d), 2), "未启动");
    assert_ne!(state_of(&cards(&d), 3), "未启动");
}

#[test]
fn started_tabs_report_their_memory() {
    let dir = std::env::temp_dir().join(format!("pi-dock-ondemand-mem-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("layout.json"), layout(&[("1", "idle"), ("2", "idle")], 1)).unwrap();
    let d = Daemon::spawn(dir);
    let got = cards(&d);
    let started = got.iter().find(|c| c.get("id").and_then(|i| i.as_u64()) == Some(1)).unwrap();
    let mem = started["memory"].as_str().unwrap_or_default();
    assert!(mem.ends_with('M') || mem.ends_with('G'), "已启动的 tab 该报内存: {started}");
    let idle = got.iter().find(|c| c.get("id").and_then(|i| i.as_u64()) == Some(2)).unwrap();
    assert_eq!(idle["memory"].as_str().unwrap_or_default(), "", "未启动的 tab 不该有内存数字");
}
