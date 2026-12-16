//! 改名同步的钉：只走会话 jsonl（和 pi.setSessionName 同款 session_info 行），
//! hook 连接必须【收不到】任何推送——插件间零耦合是用户定案（89ed846 的
//! pi_dock.rename 通道已按此删除）。

mod common;

use common::{send, Daemon};
use std::io::{BufRead, BufReader};
use std::time::Duration;

#[test]
fn rename_syncs_via_session_file_only() {
    let dir = std::env::temp_dir().join(format!("pi-dock-it-renamesync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sess = dir.join("s.jsonl");
    std::fs::write(
        &sess,
        "{\"type\":\"session_info\",\"id\":\"cc0011aa\",\"parentId\":null,\"name\":\"旧标签\"}\n",
    )
    .unwrap();
    std::fs::write(
        dir.join("layout.json"),
        format!(
            r#"{{"version":1,"next_id":2,"focused":1,"sidebar_visible":true,"sidebar_width":26,
           "tabs":[{{"id":1,"cwd":"/tmp","session":"{}","manual_name":null,"auto_title":"","args":[]}}]}}"#,
            sess.display()
        ),
    )
    .unwrap();
    let d = Daemon::spawn(dir);

    // 假 hook 注册长驻连接：改名后它不该再收到任何 pi_dock.* 推送。
    let mut hook = d.connect();
    send(&mut hook, r#"{"method":"pi_dock.hook_hello","params":{"pane_id":"tab-1"}}"#);
    std::thread::sleep(Duration::from_millis(400));

    let mut c = d.connect();
    send(&mut c, r#"{"op":"resize","cols":100,"rows":30}"#);
    send(&mut c, r#"{"op":"rename","name":"改名同步试验"}"#);
    std::thread::sleep(Duration::from_millis(500));

    // ① 盘上：session_info 追加一条，接旧尾行。
    let jsonl = std::fs::read_to_string(&sess).unwrap();
    let lines: Vec<&str> = jsonl.lines().collect();
    assert_eq!(lines.len(), 2, "应只追加一行: {jsonl}");
    assert!(lines[1].contains("\"session_info\"") && lines[1].contains("改名同步试验") && lines[1].contains("cc0011aa"), "新行=同款条目: {}", lines[1]);

    // ② hook 零耦合：改名之后连接上不许出现 pi_dock.rename。
    let mut reader = BufReader::new(hook.try_clone().unwrap());
    reader.get_mut().set_read_timeout(Some(Duration::from_millis(800))).ok();
    let mut got = String::new();
    while reader.read_line(&mut got).is_ok() && !got.is_empty() {
        assert!(!got.contains("pi_dock.rename"), "改名不该再推 hook（插件零耦合）: {got}");
        got.clear();
    }
}
