//! 置顶：op:pin toggle、侧栏排序置顶优先、layout.json 持久化。
mod common;

use common::Daemon;
use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

fn rpc(d: &Daemon, msg: &str) -> Value {
    let mut sock = UnixStream::connect(d.dir.join("pi-dock.sock")).expect("连 daemon");
    sock.set_read_timeout(Some(Duration::from_secs(5))).ok();
    sock.write_all(format!("{msg}\n").as_bytes()).unwrap();
    sock.flush().ok();
    let mut line = String::new();
    BufReader::new(sock).read_line(&mut line).expect("读回包");
    serde_json::from_str(line.trim()).expect("合法 JSON")
}

fn two_tab_daemon(tag: &str) -> Daemon {
    let dir = std::env::temp_dir().join(format!("pi-dock-it-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("layout.json"),
        format!(
            "{{\"version\":1,\"tabs\":[\
              {{\"id\":1,\"cwd\":\"{d}\",\"session\":null,\"manual_name\":null,\"auto_title\":\"\",\"args\":[],\"last_seq\":0,\"last_state\":\"idle\",\"last_summary\":\"\"}},\
              {{\"id\":2,\"cwd\":\"{d}\",\"session\":null,\"manual_name\":null,\"auto_title\":\"\",\"args\":[],\"last_seq\":0,\"last_state\":\"idle\",\"last_summary\":\"\"}}],\
              \"views\":{{}},\"screens\":{{}},\"next_id\":3,\"focused\":1,\"sidebar_visible\":true,\"sidebar_width\":26}}",
            d = dir.display()
        ),
    )
    .unwrap();
    Daemon::spawn(dir)
}

#[test]
fn pin_toggles_orders_first_and_persists() {
    let d = two_tab_daemon("pin");
    // pin 是普通 client op：先 attach 一个连接再发（模拟 UI client）。
    let mut client = d.connect();
    client.write_all(b"{\"op\":\"attach\",\"cols\":80,\"rows\":24,\"view\":\"\"}\n").unwrap();
    client.flush().ok();
    std::thread::sleep(Duration::from_millis(300));

    client.write_all(b"{\"op\":\"pin\",\"id\":2}\n").unwrap();
    client.flush().ok();
    std::thread::sleep(Duration::from_millis(500));

    let list = rpc(&d, "{\"op\":\"list\"}");
    let cards = list["cards"].as_array().unwrap();
    assert_eq!(cards[0]["id"], 2, "置顶的 tab2 该排第一: {cards:?}");
    assert_eq!(cards[0]["pinned"], true);
    assert_eq!(cards[1]["pinned"], false);

    // 落盘：layout.json 里 tab2 pinned=true（daemon persist 有节流，多等一会）。
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut saved = false;
    while std::time::Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(d.dir.join("layout.json")) {
            if let Ok(v) = serde_json::from_str::<Value>(&text) {
                if v["tabs"].as_array().unwrap().iter().any(|t| t["id"] == 2 && t["pinned"] == true) {
                    saved = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    assert!(saved, "pinned 该写进 layout.json");

    // 再发一次 = 取消置顶（toggle），顺序回到无置顶态。
    client.write_all(b"{\"op\":\"pin\",\"id\":2}\n").unwrap();
    client.flush().ok();
    std::thread::sleep(Duration::from_millis(500));
    let list = rpc(&d, "{\"op\":\"list\"}");
    let cards = list["cards"].as_array().unwrap();
    assert!(cards.iter().all(|c| c["pinned"] == false), "toggle 该取消: {cards:?}");
}
