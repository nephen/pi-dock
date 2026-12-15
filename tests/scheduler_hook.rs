//! (c) 主通道端到端：假 hook 长驻连接收 task_fire、回 ack/done，events 订阅推事件，超时降级 PTY。
mod common;

use common::Daemon;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

fn rpc(d: &Daemon, msg: &str) -> Value {
    let mut sock = UnixStream::connect(d.dir.join("pi-dock.sock")).expect("连 daemon");
    sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
    sock.write_all(format!("{msg}\n").as_bytes()).unwrap();
    sock.flush().ok();
    let mut line = String::new();
    BufReader::new(sock).read_line(&mut line).expect("读 ack");
    serde_json::from_str(line.trim()).expect("ack JSON")
}

/// 带预置单 shell tab 的 daemon。
fn daemon_with_shell(tag: &str, extra: &[(&str, &str)]) -> Daemon {
    let dir = std::env::temp_dir().join(format!("pi-dock-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("layout.json"),
        format!("{{\"version\":1,\"tabs\":[{{\"id\":1,\"cwd\":\"{}\",\"session\":null,\"manual_name\":null,\"auto_title\":\"\",\"args\":[],\"last_seq\":0,\"last_state\":\"idle\",\"last_summary\":\"\"}}],\"views\":{{}},\"screens\":{{}},\"next_id\":2,\"focused\":1,\"sidebar_visible\":true,\"sidebar_width\":26}}", dir.display()),
    ).unwrap();
    Daemon::spawn_env(dir, extra)
}

fn add_task(d: &Daemon, name: &str) -> Value {
    rpc(d, &format!("{{\"op\":\"task_add\",\"task\":{{\"name\":\"{name}\",\"tab\":1,\"message\":\"做事\",\"every_ms\":5000,\"at\":null,\"when_idle\":\"skip\",\"next_ms\":0}}}}"))
}

fn next_line(sock: &mut BufReader<UnixStream>, budget: Duration) -> Option<Value> {
    let end = Instant::now() + budget;
    while Instant::now() < end {
        let mut line = String::new();
        match sock.read_line(&mut line) {
            Ok(0) | Err(_) => return None,
            Ok(_) => {
                if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                    return Some(v);
                }
            }
        }
    }
    None
}

#[test]
fn hook_channel_delivers_fire_and_accounts_ack_done() {
    let d = daemon_with_shell("hook", &[]);
    // 假 hook：长驻连接 + hello 注册（写用原流，读用克隆的 BufReader）。
    let mut hook_sock = UnixStream::connect(d.dir.join("pi-dock.sock")).expect("hook 连");
    hook_sock.write_all(b"{\"method\":\"pi_dock.hook_hello\",\"params\":{\"pane_id\":\"tab-1\"}}\n").unwrap();
    let mut hook = BufReader::new(hook_sock.try_clone().expect("dup hook"));
    // events 订阅者（空过滤 = 订全部）。
    let mut ev_stream = UnixStream::connect(d.dir.join("pi-dock.sock")).expect("events 连");
    ev_stream.write_all(b"{\"op\":\"events\",\"tasks\":[]}\n").unwrap();
    let mut ev = BufReader::new(ev_stream);
    let sub_ack = next_line(&mut ev, Duration::from_secs(3)).expect("events ack");
    assert_eq!(sub_ack["ok"], true);

    add_task(&d, "morning");

    // ① 到点收到 task_fire，字段齐全。
    let fire = loop {
        let v = next_line(&mut hook, Duration::from_secs(10)).expect("等 task_fire");
        if v["method"] == "pi_dock.task_fire" {
            break v;
        }
    };
    let p = &fire["params"];
    assert_eq!(p["task"], "morning");
    assert_eq!(p["message"], "做事");
    assert_eq!(p["pane_id"], "tab-1");
    let fseq = p["seq"].as_u64().expect("fire 带 seq");
    // 事件同步推给了订阅者。
    let seen = next_line(&mut ev, Duration::from_secs(3)).expect("该有事件");
    assert_eq!(seen["op"], "event");
    assert_eq!(seen["event"], "task.fired");
    assert_eq!(seen["seq"], fseq, "事件和 fire 同 seq（匹配键 (task,seq)）");

    // ② ack accepted → fired:hook。
    hook_sock.write_all(format!("{{\"method\":\"pi_dock.task_ack\",\"params\":{{\"pane_id\":\"tab-1\",\"task\":\"morning\",\"seq\":{fseq},\"state\":\"accepted\"}}}}\n").as_bytes()).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let list = rpc(&d, "{\"op\":\"task_list\"}");
        if list["tasks"][0]["last_result"] == "fired:hook" {
            break;
        }
        assert!(Instant::now() < end, "ack 后该转 fired:hook: {}", list["tasks"][0]["last_result"]);
        std::thread::sleep(Duration::from_millis(200));
    }

    // ③ done（agent_settled 语义）→ 记账 done，事件 task.done。
    hook_sock.write_all(format!("{{\"method\":\"pi_dock.task_done\",\"params\":{{\"pane_id\":\"tab-1\",\"task\":\"morning\",\"seq\":{fseq}}}}}\n").as_bytes()).unwrap();
    loop {
        let list = rpc(&d, "{\"op\":\"task_list\"}");
        if list["tasks"][0]["last_result"] == "done" {
            break;
        }
        assert!(Instant::now() < end, "done 没落账: {}", list["tasks"][0]["last_result"]);
        std::thread::sleep(Duration::from_millis(200));
    }
    let seen = loop {
        let v = next_line(&mut ev, Duration::from_secs(3)).expect("等 task.done 事件");
        if v["event"] == "task.done" {
            break v;
        }
    };
    assert_eq!(seen["task"], "morning");

    // ④ skipped ack：busy 时 hook 拒收 → skipped:busy:hook，不误报 fired。
    //    先把 next 拉到近处再回，避免等 5s：直接等下一次 fire。
    let fire2 = loop {
        let v = next_line(&mut hook, Duration::from_secs(10)).expect("第二轮 fire");
        if v["method"] == "pi_dock.task_fire" {
            break v;
        }
    };
    let s2 = fire2["params"]["seq"].as_u64().unwrap();
    hook_sock.write_all(format!("{{\"method\":\"pi_dock.task_ack\",\"params\":{{\"pane_id\":\"tab-1\",\"task\":\"morning\",\"seq\":{s2},\"state\":\"skipped\"}}}}\n").as_bytes()).unwrap();
    loop {
        let list = rpc(&d, "{\"op\":\"task_list\"}");
        if list["tasks"][0]["last_result"] == "skipped:busy:hook" {
            break;
        }
        assert!(Instant::now() < end + Duration::from_secs(10), "skipped 没落账");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn hook_down_reports_hook_down_not_pty_noise() {
    // 发现 B：曾注册、连接断开后 fire 该报 missed:hook-down，不往裸 shell 注 [dock-task]。
    let d = daemon_with_shell("hookdown", &[]);
    let mut hook = UnixStream::connect(d.dir.join("pi-dock.sock")).expect("hook 连");
    hook.write_all(b"{\"method\":\"pi_dock.hook_hello\",\"params\":{\"pane_id\":\"tab-1\"}}\n").unwrap();
    std::thread::sleep(Duration::from_millis(400));
    drop(hook); // pane 里 pi 退了：连接断，zsh 还在
    std::thread::sleep(Duration::from_millis(600));
    add_task(&d, "ghostfire");
    let end = Instant::now() + Duration::from_secs(12);
    loop {
        let list = rpc(&d, "{\"op\":\"task_list\"}");
        let r = list["tasks"][0]["last_result"].as_str().unwrap_or("").to_string();
        if r == "missed:hook-down" {
            break;
        }
        assert!(!r.starts_with("fired:pty"), "曾注册的 tab 掉线不该降级 PTY: {r}");
        assert!(Instant::now() < end, "该出 missed:hook-down，停在 {r}");
        std::thread::sleep(Duration::from_millis(300));
    }
}

#[test]
fn stale_done_is_ignored() {
    // 发现 C：daemon 重启后 seq 重排；对不上 pending 的陈旧 task_done 不得把新一轮错记成 done。
    let d = daemon_with_shell("staledone", &[]);
    let mut hook_sock = UnixStream::connect(d.dir.join("pi-dock.sock")).expect("hook 连");
    hook_sock.write_all(b"{\"method\":\"pi_dock.hook_hello\",\"params\":{\"pane_id\":\"tab-1\"}}\n").unwrap();
    let mut hook = BufReader::new(hook_sock.try_clone().unwrap());
    add_task(&d, "对账测");
    let fire = loop {
        let v = next_line(&mut hook, Duration::from_secs(10)).expect("等 fire");
        if v["method"] == "pi_dock.task_fire" {
            break v;
        }
    };
    let seq = fire["params"]["seq"].as_u64().unwrap();
    // 先送一个对不上号的陈旧 done → 应被忽略
    hook_sock.write_all("{\"method\":\"pi_dock.task_done\",\"params\":{\"pane_id\":\"tab-1\",\"task\":\"对账测\",\"seq\":99999}}\n".as_bytes()).unwrap();
    std::thread::sleep(Duration::from_millis(600));
    let list = rpc(&d, "{\"op\":\"task_list\"}");
    assert_ne!(list["tasks"][0]["last_result"], "done", "陈旧 done 不该落账");
    // 再送真 seq → 正常 done
    hook_sock.write_all(format!("{{\"method\":\"pi_dock.task_ack\",\"params\":{{\"pane_id\":\"tab-1\",\"task\":\"对账测\",\"seq\":{seq},\"state\":\"accepted\"}}}}\n").as_bytes()).unwrap();
    hook_sock.write_all(format!("{{\"method\":\"pi_dock.task_done\",\"params\":{{\"pane_id\":\"tab-1\",\"task\":\"对账测\",\"seq\":{seq}}}}}\n").as_bytes()).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        let list = rpc(&d, "{\"op\":\"task_list\"}");
        if list["tasks"][0]["last_result"] == "done" {
            break;
        }
        assert!(Instant::now() < end, "真 seq 的 done 该落账");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn spawn_wakes_a_dead_target_and_defers_until_hello() {
    // 离线唤醒全链：目标 tab 已删 → fire 时按 spawn 拉新 pane（spawning，不暂停）
    // → 新 pane 的 hook hello 到达 → 立即补发 task_fire → ack/done 正常对账。
    let d = daemon_with_shell("spawnwake", &[("PI_DOCK_SPAWN_WAIT_MS", "20000")]);
    // tasks.json 在启动时 load、退出时 save：先 stop 再写，否则会被旧 daemon 的空表覆盖。
    let mut s = d.connect();
    s.write_all(b"{\"op\":\"stop\"}\n").unwrap();
    drop(s);
    std::thread::sleep(Duration::from_millis(800));
    // 预置一个指向不存在 tab=77、带 spawn 的已到期任务（spawn 目标用 /bin/sh，隔离环境里没有真 pi）。
    let past = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        - 1_000;
    std::fs::write(
        d.dir.join("tasks.json"),
        format!("[{{\"name\":\"tidy-x\",\"tab\":77,\"message\":\"整理记忆\",\"every_ms\":60000,\"at\":null,\"when_idle\":\"queue\",\"spawn\":\"/bin/sh\",\"next_ms\":{past},\"last_fire_ms\":null,\"last_result\":\"\",\"paused\":false}}]"),
    ).unwrap();
    let d = Daemon::spawn_env(d.dir.clone(), &[("PI_DOCK_SPAWN_WAIT_MS", "20000")]);

    // 等 tick 处理到期任务：应转 spawning，tab 回写成新 id（非 77）。
    let end = Instant::now() + Duration::from_secs(10);
    let mut list = Value::Null;
    loop {
        list = rpc(&d, "{\"op\":\"task_list\"}");
        let r = list["tasks"][0]["last_result"].as_str().unwrap_or("");
        if r == "spawning" || r.starts_with("fired") || r.starts_with("missed") {
            break;
        }
        assert!(Instant::now() < end, "该转 spawning，停在 {r}");
        std::thread::sleep(Duration::from_millis(300));
    }
    assert_eq!(list["tasks"][0]["last_result"], "spawning", "带 spawn 的死了目标该拉起而非 missed: {list}");
    assert_eq!(list["tasks"][0]["paused"], false, "离线唤醒不该暂停");
    let new_tab = list["tasks"][0]["tab"].as_u64().unwrap();
    assert_ne!(new_tab, 77, "tab 归属该回写成新拉起的 id");

    // 新 pane 的假 hook 发 hello → 任务 next_ms 置 0，下轮 tick 补发 task_fire。
    let mut hook_sock = UnixStream::connect(d.dir.join("pi-dock.sock")).expect("hook 连");
    hook_sock
        .write_all(format!("{{\"method\":\"pi_dock.hook_hello\",\"params\":{{\"pane_id\":\"tab-{new_tab}\"}}}}\n").as_bytes())
        .unwrap();
    let mut hook = BufReader::new(hook_sock.try_clone().unwrap());
    let fire = loop {
        let v = next_line(&mut hook, Duration::from_secs(10)).expect("hello 后该补发 task_fire");
        if v["method"] == "pi_dock.task_fire" {
            break v;
        }
    };
    assert_eq!(fire["params"]["task"], "tidy-x");
    assert_eq!(fire["params"]["message"], "整理记忆", "deferred 补发的必须是原消息");
    let seq = fire["params"]["seq"].as_u64().unwrap();
    hook_sock
        .write_all(format!("{{\"method\":\"pi_dock.task_ack\",\"params\":{{\"pane_id\":\"tab-{new_tab}\",\"task\":\"tidy-x\",\"seq\":{seq},\"state\":\"accepted\"}}}}\n").as_bytes())
        .unwrap();
    let end2 = Instant::now() + Duration::from_secs(5);
    loop {
        let l = rpc(&d, "{\"op\":\"task_list\"}");
        if l["tasks"][0]["last_result"] == "fired:hook" {
            break;
        }
        assert!(Instant::now() < end2, "补发后该 fired:hook: {}", l["tasks"][0]["last_result"]);
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn hook_silence_falls_back_to_pty() {
    // 超时调短：hook 收了 fire 但不回执 → 1s 后降级 PTY 并摘掉坏 hook。
    let d = daemon_with_shell("fallback", &[("PI_DOCK_HOOK_FIRE_TIMEOUT_MS", "1000")]);
    let mut hook = UnixStream::connect(d.dir.join("pi-dock.sock")).expect("hook 连");
    hook.write_all(b"{\"method\":\"pi_dock.hook_hello\",\"params\":{\"pane_id\":\"tab-1\"}}\n").unwrap();
    // 故意不读不回：等超时降级。
    add_task(&d, "mute");
    let end = Instant::now() + Duration::from_secs(12);
    loop {
        let list = rpc(&d, "{\"op\":\"task_list\"}");
        let r = list["tasks"][0]["last_result"].as_str().unwrap_or("").to_string();
        // pending 也可能还没超时，继续等 fired:pty 终态。
        if r == "fired:pty" {
            break;
        }
        assert!(Instant::now() < end, "超时该降级 fired:pty，停在 {r}");
        std::thread::sleep(Duration::from_millis(300));
    }
}
