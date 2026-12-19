//! 任务身份锚（方案 A）+ 双写守卫的回归钉。
//!
//! 钉的是 2026-12-20 定位的生产事故：`tidy-coordinator` 注册在 pi-dock-dev 的 tab 上，
//! 离线唤醒把 coordinator 的 pi 拉进了那个 tab，新 pi 继承 pane 的 PI_DOCK_PANE_ID 后用
//! **别人的 tab 号**上报自己的 session，handle_report 的 is_descendant 照样通过 →
//! layout.session 被改写、tab 身份永久翻转；此后任务双向串门，重启时两个 tab 还会
//! `pi --session` 同一个 jsonl（同会话双 pane 双写）。
//!
//! 手动复现见 scripts/repro_tab_identity_flip.py（在 v0.1.2.52 上 5 秒翻转）。

mod common;

use common::Daemon;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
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

/// 造一个 bot 的会话文件：路径按 pi 的编码规则放在 `--root-.pi-agent-bots-<bot>--/` 下，
/// 内容带 cwd 行——这样"活 tab 看 summary.cwd"和"离线 tab 反解路径"两条身份来源都成立。
fn bot_session(dir: &Path, bot: &str, file: &str) -> PathBuf {
    let d = dir.join("sessions").join(format!("--root-.pi-agent-bots-{bot}--"));
    std::fs::create_dir_all(&d).unwrap();
    let p = d.join(file);
    std::fs::write(
        &p,
        format!("{{\"type\":\"session\",\"cwd\":\"/root/.pi/agent/bots/{bot}\",\"id\":\"aa000001\"}}\n"),
    )
    .unwrap();
    p
}

fn write_layout(dir: &Path, tabs: &[(u64, Option<&Path>)]) {
    let items: Vec<String> = tabs
        .iter()
        .map(|(id, sess)| {
            format!(
                r#"{{"id":{id},"cwd":"/tmp","session":{sess},"manual_name":null,"auto_title":"","args":[],"last_seq":0,"last_state":"idle","last_summary":""}}"#,
                sess = match sess {
                    Some(p) => format!("\"{}\"", p.display()),
                    None => "null".into(),
                }
            )
        })
        .collect();
    std::fs::write(
        dir.join("layout.json"),
        format!(
            r#"{{"version":1,"tabs":[{}],"views":{{}},"screens":{{}},"next_id":{},"focused":1,"sidebar_visible":true,"sidebar_width":26}}"#,
            items.join(","),
            tabs.len() + 1
        ),
    )
    .unwrap();
}

/// 干净的测试目录。**先建目录、再放会话文件、最后才起 daemon**：早先的版本在 start 里
/// remove_dir_all，把调用方刚造的 session jsonl 一起删了，守卫的 is_file 判定就永远 false。
fn fresh_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pi-dock-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn start_in(dir: &Path, tabs: &[(u64, Option<&Path>)], tasks_json: Option<&str>) -> Daemon {
    write_layout(dir, tabs);
    if let Some(t) = tasks_json {
        std::fs::write(dir.join("tasks.json"), t).unwrap();
    }
    Daemon::spawn_env(
        dir.to_path_buf(),
        &[("PI_DOCK_STARTUP_DELAY_MS", "0"), ("PI_DOCK_SPAWN_WAIT_MS", "1500")],
    )
}

fn layout_of(d: &Daemon) -> Value {
    serde_json::from_str(&std::fs::read_to_string(d.dir.join("layout.json")).unwrap()).unwrap()
}

fn wait_for<F>(what: &str, within: Duration, mut f: F) -> bool
where
    F: FnMut() -> bool,
{
    let end = Instant::now() + within;
    while Instant::now() < end {
        if f() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
    panic!("超时没等到 {what}");
}

fn log_of(d: &Daemon) -> String {
    std::fs::read_to_string(d.dir.join("pi-dock.log")).unwrap_or_default()
}

#[test]
fn task_add_anchors_identity_from_the_spawn_argv() {
    let base = fresh_dir("anchor");
    let dev = bot_session(&base, "pi-dock-dev", "dev.jsonl");
    let d = start_in(&base, &[(1, Some(&dev))], None);
    // spawn argv 声明的主人才是锚（目标 tab 此刻坐着 pi-dock-dev，按 tab 记锚就记错成受害者了）
    let ack = rpc(
        &d,
        r#"{"op":"task_add","task":{"name":"tidy-coordinator","tab":1,"message":"整理","every_ms":60000,"at":null,"on":null,"when_idle":"skip","spawn":"pi --bot coordinator --new-session","next_ms":1}}"#,
    );
    assert_eq!(ack["ok"], Value::Bool(true), "task_add 应成功: {ack}");
    let t = &ack["tasks"][0];
    assert_eq!(t["bot"].as_str(), Some("coordinator"), "锚要取 spawn 声明的主人: {t}");
    assert_eq!(
        t["session"].as_str().map(|s| s.contains("pi-dock-dev")),
        Some(true),
        "同时记下 add 时目标 tab 的会话供诊断: {t}"
    );
}

#[test]
fn task_retargets_to_its_own_bot_and_never_touches_the_victim_tab() {
    let base = fresh_dir("retarget");
    let dev = bot_session(&base, "pi-dock-dev", "dev.jsonl");
    let coord = bot_session(&base, "coordinator", "coord.jsonl");
    let tasks = format!(
        r#"[{{"name":"tidy-coordinator","tab":1,"message":"整理","every_ms":5000,"at":null,"on":null,"bot":"coordinator","session":null,"when_idle":"skip","spawn":"/bin/true --bot coordinator","next_ms":1,"last_fire_ms":null,"last_result":"","paused":false}}]"#
    );
    let d = start_in(&base, &[(1, Some(&dev)), (2, Some(&coord))], Some(&tasks));
    // 自愈：任务应该改指到 coordinator 真正在的 tab 2，并且绝不往 tab 1 注入/拉起
    wait_for("任务自愈改指 tab 2", Duration::from_secs(25), || {
        rpc(&d, r#"{"op":"task_list"}"#)["tasks"][0]["tab"] == Value::from(2u64)
    });
    let t = rpc(&d, r#"{"op":"task_list"}"#)["tasks"][0].clone();
    assert_ne!(
        t["last_result"].as_str().unwrap_or(""),
        "missed:tab-identity-changed",
        "找到本人 tab 后就该正常投递，而不是一直 miss: {t}"
    );
    assert!(!t["paused"].as_bool().unwrap_or(true), "方案 A 不暂停任务（夜间没人盯）: {t}");
    // 受害者 tab 的身份没被改写
    let tabs = layout_of(&d)["tabs"].as_array().unwrap().clone();
    let t1 = tabs.iter().find(|x| x["id"] == Value::from(1u64)).unwrap();
    assert_eq!(
        t1["session"].as_str().unwrap_or(""),
        dev.to_str().unwrap(),
        "tab1 的会话被改写了（身份翻转没被挡住）: {t1}"
    );
    assert!(log_of(&d).contains("自愈改指 tab #2"), "日志要留下自愈痕迹:\n{}", log_of(&d));
}

#[test]
fn task_with_no_home_tab_is_missed_and_never_injected() {
    let base = fresh_dir("nohome");
    let dev = bot_session(&base, "pi-dock-dev", "dev.jsonl");
    let tasks = r#"[{"name":"tidy-ghost","tab":1,"message":"整理","every_ms":5000,"at":null,"on":null,"bot":"ghost-bot","session":null,"when_idle":"skip","spawn":"/bin/true --bot ghost-bot","next_ms":1,"last_fire_ms":null,"last_result":"","paused":false}]"#;
    let d = start_in(&base, &[(1, Some(&dev))], Some(tasks));
    wait_for("任务记 missed:tab-identity-changed", Duration::from_secs(25), || {
        rpc(&d, r#"{"op":"task_list"}"#)["tasks"][0]["last_result"]
            == Value::from("missed:tab-identity-changed")
    });
    let t = rpc(&d, r#"{"op":"task_list"}"#)["tasks"][0].clone();
    assert_eq!(t["tab"], Value::from(1u64), "找不到本人时不许乱改指: {t}");
    assert!(!t["paused"].as_bool().unwrap_or(true), "不暂停，下个排期再试: {t}");
    let tabs = layout_of(&d)["tabs"].as_array().unwrap().clone();
    assert_eq!(
        tabs[0]["session"].as_str().unwrap_or(""),
        dev.to_str().unwrap(),
        "tab1 身份不该被改写: {}",
        tabs[0]
    );
    assert!(
        !log_of(&d).contains("拉起"),
        "身份不符时绝不能 wake_spawn 往别人 tab 里拉进程:\n{}",
        log_of(&d)
    );
}

#[test]
fn old_tasks_get_anchored_on_startup_so_they_keep_firing() {
    // 升级兼容：v52 及以前的 tasks.json 没有锚。不补锚的话，升级后所有指向 bot tab 的
    // 老任务都会因为 (None, Some) 规则集体 missed —— 那等于把夜间链路全停掉。
    let base = fresh_dir("backfill");
    let coord = bot_session(&base, "coordinator", "coord.jsonl");
    let tasks = r#"[{"name":"tidy-legacy","tab":1,"message":"整理","every_ms":5000,"at":null,"on":null,"when_idle":"skip","spawn":null,"next_ms":1,"last_fire_ms":null,"last_result":"","paused":false}]"#;
    let d = start_in(&base, &[(1, Some(&coord))], Some(tasks));
    wait_for("老任务被补上身份锚", Duration::from_secs(20), || {
        rpc(&d, r#"{"op":"task_list"}"#)["tasks"][0]["bot"] == Value::from("coordinator")
    });
    wait_for("补锚后照常投递（不是 missed:tab-identity-changed）", Duration::from_secs(25), || {
        let r = rpc(&d, r#"{"op":"task_list"}"#)["tasks"][0]["last_result"].as_str().unwrap_or("").to_string();
        !r.is_empty() && r != "missed:tab-identity-changed"
    });
}

#[test]
fn second_live_tab_cannot_claim_a_session_someone_else_is_running() {
    // 双写守卫：tab2 里的进程拿 tab-2 的 pane 号去上报 tab1 正在跑的会话文件 → 拒绝改写。
    let base = fresh_dir("dupwrite");
    let coord = bot_session(&base, "coordinator", "coord.jsonl");
    let dev = bot_session(&base, "pi-dock-dev", "dev.jsonl");
    let d = start_in(&base, &[(1, Some(&coord)), (2, Some(&dev))], None);
    // 等两个 pane 真的起来（读 layout 文件不算：那本来就写着 2 个 tab）。
    // 守卫只拦"**活着的** tab 已持有该会话"，pane 没起来时 tab1 不在 self.tabs 里 → 拦不住。
    wait_for("两个 pane 都启动", Duration::from_secs(25), || {
        let cards = rpc(&d, r#"{"op":"list"}"#)["cards"].as_array().cloned().unwrap_or_default();
        cards.len() == 2 && cards.iter().all(|c| c["state"].as_str() != Some("未启动"))
    });
    std::thread::sleep(Duration::from_millis(500));
    let reporter = base.join("reporter.py");
    let marker = base.join("reporter-ran");
    std::fs::write(
        &reporter,
        "import json, os, socket, time\n".to_string()
            + &format!("open({marker:?}, 'w').write('ran ' + os.environ.get('PI_DOCK_PANE_ID', '?'))\n")
            + "msg = {'method': 'pi_dock.report_session', 'params': {'pane_id': os.environ['PI_DOCK_PANE_ID'], 'seq': 999999, 'agent_session_path': "
            + &format!("{coord:?}")
            + "}}\n"
            + "s = socket.socket(socket.AF_UNIX); s.connect(os.environ['PI_DOCK_SOCKET_PATH'])\n"
            + "s.sendall((json.dumps(msg) + '\\n').encode())\n"
            + "time.sleep(12)\n"
            + "s.close()\n",
    )
    .unwrap();
    let cmd = format!("python3 {}", reporter.display());
    // inject 不会自动补回车（CLI 的 send 才补），命令要以 \r 结尾才会被提交
    rpc(&d, &format!(r#"{{"op":"inject","tab":2,"text":{}}}"#, serde_json::Value::String(cmd + "\r")));
    let ok = {
        let end = Instant::now() + Duration::from_secs(25);
        loop {
            if log_of(&d).contains("拒绝改写") {
                break true;
            }
            if Instant::now() >= end {
                break false;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    assert!(
        ok,
        "守卫没拦下。reporter 是否执行: {:?}\n日志:\n{}\nlayout: {}",
        std::fs::read_to_string(&marker).unwrap_or_else(|_| "没跑".into()),
        log_of(&d),
        layout_of(&d)
    );
    let tabs = layout_of(&d)["tabs"].as_array().unwrap().clone();
    let t2 = tabs.iter().find(|x| x["id"] == Value::from(2u64)).unwrap();
    assert_eq!(
        t2["session"].as_str().unwrap_or(""),
        dev.to_str().unwrap(),
        "tab2 的会话被改写成 tab1 正在跑的那个了（双写守卫失效）: {t2}"
    );
}
