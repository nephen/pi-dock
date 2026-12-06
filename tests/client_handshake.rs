//! 起真 daemon 走真实 socket，钉住 client / hook 两种连接的注册行为。
//! 之前这两条只能靠我手写的 python 探针，而探针复刻的是我想象中的客户端行为
//! （发 op:attach），真实 ui.rs 发的是 resize —— 于是回归没被测出来。

mod common;

use common::{recv_op, send, Daemon};
use std::time::Duration;

#[test]
fn client_registers_on_the_message_ui_actually_sends() {
    let d = Daemon::start("handshake");
    let mut c = d.connect();
    // ui.rs 的第一条消息是 send_resize，不是 attach。绑在 attach 上就会卡在「连接中…」。
    send(&mut c, r#"{"op":"resize","cols":100,"rows":30}"#);
    assert!(
        recv_op(&mut c, "layout", Duration::from_secs(4)),
        "只发 resize 的 client 收不到 layout，界面会一直显示「连接中…」"
    );
}

#[test]
fn hook_connection_is_never_treated_as_client() {
    let d = Daemon::start("hook");
    let mut h = d.connect();
    send(
        &mut h,
        r#"{"method":"pi_dock.report_session","params":{"pane_id":"tab-1","seq":7,"agent_session_path":"/etc/hostname"}}"#,
    );
    assert!(
        !recv_op(&mut h, "screen", Duration::from_millis(1500)),
        "hook 连接被当成 client，会收到屏幕推送"
    );
}

#[test]
fn layout_survives_a_daemon_restart() {
    // 线上 layout.json 是用户全部 tab 的会话路径，读不了就会被改名 .bak 并重建空布局。
    let dir = std::env::temp_dir().join(format!("pi-dock-it-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("layout.json"),
        r#"{"version":1,"next_id":2,"focused":1,"sidebar_visible":true,"sidebar_width":32,
           "tabs":[{"id":1,"cwd":"/root","session":"/etc/hostname","manual_name":null,"auto_title":"千岛","args":[]}]}"#,
    )
    .unwrap();
    let d = Daemon::spawn(dir); // Drop 里统一收尾，断言失败也不会漏临时目录
    let mut stream = d.connect();
    send(&mut stream, r#"{"op":"resize","cols":100,"rows":30}"#);
    assert!(recv_op(&mut stream, "layout", Duration::from_secs(4)), "旧格式 layout 读不进来");
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.dir.join("layout.json")).unwrap()).unwrap();
    let tabs = saved["tabs"].as_array().unwrap();
    assert_eq!(tabs.len(), 1, "旧格式 layout 的 tab 不该丢：{saved}");
    assert_eq!(tabs[0]["session"].as_str(), Some("/etc/hostname"), "会话路径丢了：{saved}");
    assert!(!d.dir.join("layout.json.bak").exists(), "layout 被当成坏文件改名了");
    // auto_title 不锁：新 pane 起来后 shell/pi 会发自己的真实标题并覆盖它，那是预期行为。
}
