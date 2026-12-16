//! 改名同步两条腿的钉：① 权威=会话 jsonl 追加 session_info 行；② 加分=推给在位的
//! hook 刷新运行中 pi 的活标题。两条同值幂等；hook 旧/不在只影响②，不影响①。

mod common;

use common::{send, Daemon};
use std::io::{BufRead, BufReader};
use std::time::Duration;

#[test]
fn rename_syncs_via_file_and_hook_push() {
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

    // ② hook 在位时应收到活标题推送。
    let mut reader = BufReader::new(hook.try_clone().unwrap());
    reader.get_mut().set_read_timeout(Some(Duration::from_secs(2))).ok();
    let mut got = String::new();
    loop {
        got.clear();
        match reader.read_line(&mut got) {
            Ok(0) | Err(_) => break,
            Ok(_) if got.contains("pi_dock.rename") => {
                assert!(got.contains("改名同步试验"), "推送内容与落盘同值: {got}");
                return;
            }
            Ok(_) => {}
        }
    }
    panic!("hook 在位却没收到 pi_dock.rename——活标题同步腿断了");
}
