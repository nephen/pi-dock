//! pi-dock update 的安全件：不打断正在跑的 tab、备份布局、原子换二进制。

mod common;

use common::{recv_op, send, Daemon};
use pi_dock::update::{backup_layout, busy, cards, restart, swap_binary};
use serde_json::json;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

#[test]
fn update_refuses_while_a_tab_is_answering() {
    let list = vec![
        json!({"id":1,"name":"写代码","state":"working"}),
        json!({"id":2,"name":"闲着的","state":"idle"}),
        json!({"id":3,"name":"等确认","state":"blocked"}),
        json!({"id":4,"name":"跑完了","state":"done"}),
    ];
    // 只有真在生成的会被打断；idle/blocked/done 重启后靠 pi --session 接得回来。
    assert_eq!(busy(&list), vec!["#1 写代码".to_string()]);
    assert!(busy(&[]).is_empty());
}

#[test]
fn list_reads_cards_without_registering_as_client() {
    let d = Daemon::start("update-cards");
    let got = cards(&d.dir).expect("op:list 该拿到 cards");
    assert_eq!(got.len(), 1, "新 daemon 默认一个 tab");
    assert!(busy(&got).is_empty(), "刚起的 shell 不该算 working");

    // 关键：读 cards 不能把连接变成 client，否则 update 会顺手改用户正在用的 pane 尺寸。
    let mut c = d.connect();
    send(&mut c, r#"{"op":"list"}"#);
    assert!(recv_op(&mut c, "layout", Duration::from_secs(3)), "list 该回一份 layout");
    assert!(
        !recv_op(&mut c, "screen", Duration::from_millis(1200)),
        "发 list 的连接不该继续收屏幕推送"
    );
}

#[test]
fn swap_binary_replaces_without_truncating_the_running_one() {
    let dir = std::env::temp_dir().join(format!("pi-dock-swap-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let from = dir.join("new");
    let to = dir.join("pi-dock");
    std::fs::write(&from, b"NEW-BINARY").unwrap();
    std::fs::write(&to, b"OLD-BINARY").unwrap();
    swap_binary(&from, &to).unwrap();
    assert_eq!(std::fs::read_to_string(&to).unwrap(), "NEW-BINARY");
    assert_eq!(std::fs::metadata(&to).unwrap().permissions().mode() & 0o777, 0o755);
    assert!(!dir.join("pi-dock.new").exists(), "不该留下 .new 垃圾");

    // 源文件不可读时要把错误传出来，而不是悄悄留着旧二进制。
    assert!(swap_binary(&dir.join("没有这个文件"), &to).is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn restart_after_replacing_the_binary_uses_the_explicit_path() {
    // 回归：ensure_server 里用 current_exe()，而 update 刚把自身二进制 rename 掉，
    // Linux 上 /proc/self/exe 变成 `… (deleted)`，setsid exec 失败 → daemon 起不来。
    let dir = std::env::temp_dir().join(format!("pi-dock-restart-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("pi-dock");
    std::fs::copy(env!("CARGO_BIN_EXE_pi-dock"), &bin).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();

    pi_dock::daemon::ensure_server_at(&dir, &bin).expect("第一次起 daemon");
    let before = cards(&dir).expect("cards").len();

    // 模拟 update：同路径换二进制，然后重启。
    let fresh = dir.join("fresh");
    std::fs::copy(env!("CARGO_BIN_EXE_pi-dock"), &fresh).unwrap();
    swap_binary(&fresh, &bin).unwrap();
    restart(&dir, &bin).expect("换完二进制后必须能用显式路径重启");
    let after = cards(&dir).expect("重启后 cards").len();
    assert_eq!(before, after, "tab 数不该变");

    if let Ok(mut s) = std::os::unix::net::UnixStream::connect(dir.join("pi-dock.sock")) {
        use std::io::Write;
        let _ = s.write_all(b"{\"op\":\"stop\"}\n");
    }
    std::thread::sleep(Duration::from_millis(500));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn layout_is_backed_up_before_anything_moves() {
    let dir = std::env::temp_dir().join(format!("pi-dock-backup-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    assert!(backup_layout(&dir).unwrap().is_none(), "没有 layout 就不该造备份");
    std::fs::write(dir.join("layout.json"), r#"{"version":1,"tabs":[]}"#).unwrap();
    let backup = backup_layout(&dir).unwrap().expect("该有备份路径");
    assert!(backup.is_file());
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), r#"{"version":1,"tabs":[]}"#);
    let _ = std::fs::remove_dir_all(&dir);
}
