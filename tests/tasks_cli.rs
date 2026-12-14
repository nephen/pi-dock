//! P1 端到端：一次性 op（inject / task_*）打真 daemon，验证 ack 协议、tick 触发、tasks.json 持久。
mod common;

use common::Daemon;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// 连上发一行、读一行 ack 就收线（与 daemon 的 Ev::Once 契约一致）。
fn rpc(d: &Daemon, msg: &str) -> Value {
    let mut sock = UnixStream::connect(d.dir.join("pi-dock.sock")).expect("连 daemon");
    sock.set_read_timeout(Some(Duration::from_secs(10))).ok();
    sock.write_all(format!("{msg}\n").as_bytes()).unwrap();
    sock.flush().ok();
    let mut line = String::new();
    BufReader::new(sock).read_line(&mut line).expect("读 ack");
    serde_json::from_str(line.trim()).expect("ack 是合法 JSON")
}

fn task_json(name: &str, tab: u64, every: u64, when_idle: &str) -> String {
    format!(
        "{{\"op\":\"task_add\",\"task\":{{\"name\":\"{name}\",\"tab\":{tab},\"message\":\"做测试\",\"every_ms\":{every},\"at\":null,\"when_idle\":\"{when_idle}\",\"next_ms\":0}}}}"
    )
}

#[test]
fn one_shot_ops_round_trip_and_task_fires_into_pane() {
    let dir = std::env::temp_dir().join(format!("pi-dock-it-tasks-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    // 预置一个 shell tab（PI_DOCK_PI=/bin/true，无 session → pane 里只有 shell，state 恒 idle）。
    std::fs::write(
        dir.join("layout.json"),
        format!("{{\"version\":1,\"tabs\":[{{\"id\":1,\"cwd\":\"{}\",\"session\":null,\"manual_name\":null,\"auto_title\":\"\",\"args\":[],\"last_seq\":0,\"last_state\":\"idle\",\"last_summary\":\"\"}}],\"views\":{{}},\"screens\":{{}},\"next_id\":2,\"focused\":1,\"sidebar_visible\":true,\"sidebar_width\":26}}", dir.display()),
    )
    .unwrap();
    let d = Daemon::spawn(dir);

    // inject：活 tab 收、不存在的 tab 报错。
    let ok = rpc(&d, "{\"op\":\"inject\",\"tab\":1,\"text\":\"echo hi\\r\"}");
    assert_eq!(ok["ok"], true, "inject 该成功: {ok}");
    let bad = rpc(&d, "{\"op\":\"inject\",\"tab\":42,\"text\":\"x\"}");
    assert_eq!(bad["ok"], false, "不存在的 tab 该拒: {bad}");

    // task_add：成功、重名、野 tab 各验一遍。
    let add = rpc(&d, &task_json("morning", 1, 5_000, "skip"));
    assert_eq!(add["ok"], true, "task_add 该成功: {add}");
    // next_ms 由 daemon 说了算（不信任发送方的 0），ack 带全表。
    assert!(add["tasks"][0]["next_ms"].as_u64().unwrap() > 0);
    let dup = rpc(&d, &task_json("morning", 1, 5_000, "skip"));
    assert_eq!(dup["ok"], false, "重名该拒: {dup}");
    let ghost = rpc(&d, &task_json("ghost", 999, 5_000, "skip"));
    assert_eq!(ghost["ok"], false, "tab 不存在该拒: {ghost}");
    let junk = rpc(&d, &task_json("bad name", 1, 5_000, "skip"));
    assert_eq!(junk["ok"], false, "名字带空格破坏 [dock-task 头]，该拒: {junk}");

    // tasks.json 落了盘。
    assert!(d.dir.join("tasks.json").is_file(), "task_add 后 tasks.json 该存在");

    // tick：等到 fired（每 5s 一轮，最多等 12s）。
    let deadline = Instant::now() + Duration::from_secs(12);
    let mut result = String::new();
    while Instant::now() < deadline {
        let list = rpc(&d, "{\"op\":\"task_list\"}");
        result = list["tasks"][0]["last_result"].as_str().unwrap_or("").to_string();
        if result.starts_with("fired") {
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(result.starts_with("fired"), "shell 空闲时到点该注入: {result}");
    let fired_at = rpc(&d, "{\"op\":\"task_list\"}")["tasks"][0]["last_fire_ms"].clone();
    assert!(fired_at.as_u64().is_some(), "fired 要记账 last_fire_ms");

    // rm 之后列表空、盘上也空。
    let rm = rpc(&d, "{\"op\":\"task_rm\",\"name\":\"morning\"}");
    assert_eq!(rm["ok"], true, "rm 该成功: {rm}");
    let list = rpc(&d, "{\"op\":\"task_list\"}");
    assert_eq!(list["tasks"].as_array().unwrap().len(), 0);

    // TaskToggle：暂停直给+在飞清理；恢复重排 next 到未来。
    let add2 = rpc(&d, &task_json("pauseme", 1, 5_000, "skip"));
    assert_eq!(add2["ok"], true);
    let tg = rpc(&d, "{\"op\":\"task_toggle\",\"name\":\"pauseme\",\"paused\":true}");
    assert_eq!(tg["ok"], true, "toggle 该成功: {tg}");
    assert_eq!(tg["tasks"][0]["paused"], true);
    let next_paused = tg["tasks"][0]["next_ms"].as_u64().unwrap();
    let tg2 = rpc(&d, "{\"op\":\"task_toggle\",\"name\":\"pauseme\",\"paused\":false}");
    assert_eq!(tg2["tasks"][0]["paused"], false);
    assert!(tg2["tasks"][0]["next_ms"].as_u64().unwrap() > next_paused, "恢复必须重排 next");
    assert!(rpc(&d, "{\"op\":\"task_toggle\",\"name\":\"nobody\",\"paused\":true}")["ok"] == false, "不存在的任务该拒");

    // missed 语义：pane 不在（on-demand 没起或已关）→ 冻结稿要求 missed 而不是塞缓冲。
    let d2dir = std::env::temp_dir().join(format!("pi-dock-it-tasks2-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d2dir);
    std::fs::create_dir_all(&d2dir).unwrap();
    std::fs::write(
        d2dir.join("layout.json"),
        "{\"version\":1,\"tabs\":[{\"id\":1,\"cwd\":\"/tmp\",\"session\":null,\"manual_name\":\"活的\",\"auto_title\":\"\",\"args\":[],\"last_seq\":0,\"last_state\":\"idle\",\"last_summary\":\"\"},{\"id\":2,\"cwd\":\"/tmp\",\"session\":null,\"manual_name\":\"没启动\",\"auto_title\":\"\",\"args\":[],\"last_seq\":0,\"last_state\":\"idle\",\"last_summary\":\"\"}],\"views\":{},\"screens\":{},\"next_id\":3,\"focused\":1,\"sidebar_visible\":true,\"sidebar_width\":26}",
    ).unwrap();
    // 已到期的任务写在 spawn 之前：daemon 只在启动时 load tasks.json。
    let past = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        - 1_000;
    std::fs::write(
        d2dir.join("tasks.json"),
        format!("[{{\"name\":\"late\",\"tab\":2,\"message\":\"m\",\"every_ms\":5000,\"at\":null,\"when_idle\":\"skip\",\"next_ms\":{past},\"last_fire_ms\":null,\"last_result\":\"\",\"paused\":false}}]"),
    ).unwrap();
    // PI_DOCK_ON_DEMAND=1 + last_state 非 working → tab 1 不启动，任务找不到 pane。
    let d2 = Daemon::spawn_env(d2dir, &[("PI_DOCK_ON_DEMAND", "1")]);
    // lazy tab 语义（本轮修正）：tab 在布局里但 on-demand 未拉起 → 每轮 skipped:not-started 重试，
    // 不该暂停；只有 tab 被删/pane 已退才 missed+暂停。
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut seen = Value::Null;
    while Instant::now() < deadline {
        seen = rpc(&d2, "{\"op\":\"task_list\"}");
        let r = seen["tasks"][0]["last_result"].as_str().unwrap_or("");
        if r == "skipped:not-started" {
            break;
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    assert_eq!(seen["tasks"][0]["last_result"], "skipped:not-started", "lazy tab 该跳过而非误杀: {seen}");
    assert_eq!(seen["tasks"][0]["paused"], false, "没启动不等于死，不该暂停");
}
