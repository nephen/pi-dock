//! pi-dock 改名 → 同步推给 pane 内 hook（等价 /tabname）的链路钉。
//! 假 hook 连接发 hello 注册写端，client 发 rename，hook 侧必须收到 pi_dock.rename。

mod common;

use common::{send, Daemon};
use std::io::{BufRead, BufReader};
use std::time::Duration;

#[test]
fn rename_pushes_pi_dock_rename_to_hook() {
    let dir = std::env::temp_dir().join(format!("pi-dock-it-renamesync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("layout.json"),
        r#"{"version":1,"next_id":2,"focused":1,"sidebar_visible":true,"sidebar_width":26,
           "tabs":[{"id":1,"cwd":"/tmp","session":null,"manual_name":null,"auto_title":"","args":[]}]}"#,
    )
    .unwrap();
    let d = Daemon::spawn(dir);

    // 假 hook：同用户 socket 边界，hello 不做进程树校验（与 task_fire 同级）。
    let mut hook = d.connect();
    send(&mut hook, r#"{"method":"pi_dock.hook_hello","params":{"pane_id":"tab-1"}}"#);
    std::thread::sleep(Duration::from_millis(400)); // 等 hello 登记进 hooks

    let mut c = d.connect();
    send(&mut c, r#"{"op":"resize","cols":100,"rows":30}"#);
    send(&mut c, r#"{"op":"rename","name":"改名同步试验"}"#);

    let mut reader = BufReader::new(hook.try_clone().unwrap());
    reader.get_mut().set_read_timeout(Some(Duration::from_secs(4))).ok();
    let mut got = String::new();
    loop {
        got.clear();
        match reader.read_line(&mut got) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if got.contains("pi_dock.rename") {
                    assert!(got.contains("\"改名同步试验\""), "非 bot 卡应推全名: {got}");
                    return;
                }
            }
        }
    }
    panic!("hook 没收到 pi_dock.rename——改名与 /tabname 断链");
}
