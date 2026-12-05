//! 起真 daemon 走真实 socket，钉住 client / hook 两种连接的注册行为。
//! 之前这两条只能靠我手写的 python 探针，而探针复刻的是我想象中的客户端行为
//! （发 op:attach），真实 ui.rs 发的是 resize —— 于是回归没被测出来。

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Daemon {
    child: Child,
    dir: PathBuf,
}

impl Daemon {
    fn start(tag: &str) -> Daemon {
        let dir = std::env::temp_dir().join(format!("pi-dock-it-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Daemon::spawn(dir)
    }

    fn spawn(dir: PathBuf) -> Daemon {
        let child = Command::new(env!("CARGO_BIN_EXE_pi-dock"))
            .arg("--server")
            .env("PI_DOCK_DIR", &dir)
            // 恢复命令里的 pi 换成 /bin/true：测试不需要真起会话。
            .env("PI_DOCK_PI", "/bin/true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("起 daemon");
        let sock = dir.join("pi-dock.sock");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if UnixStream::connect(&sock).is_ok() {
                return Daemon { child, dir };
            }
            assert!(Instant::now() < deadline, "daemon 15 秒内没起 socket");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn connect(&self) -> UnixStream {
        UnixStream::connect(self.dir.join("pi-dock.sock")).expect("连 daemon")
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        if let Ok(mut s) = UnixStream::connect(self.dir.join("pi-dock.sock")) {
            let _ = s.write_all(b"{\"op\":\"stop\"}\n");
            let _ = s.flush();
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn send(sock: &mut UnixStream, msg: &str) {
    sock.write_all(format!("{msg}\n").as_bytes()).expect("写消息");
    sock.flush().ok();
}

/// 在 within 内是否收到某个 op 的服务端消息。超时就当“没收到”返回 false。
fn recv_op(sock: &mut UnixStream, want: &str, within: Duration) -> bool {
    let mut reader = BufReader::new(sock.try_clone().expect("clone"));
    reader.get_mut().set_read_timeout(Some(within)).ok();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            // 超时 / 对端关掉 都算没收到。
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if line.contains(&format!("\"op\":\"{want}\"")) || line.contains(&format!("\"op\": \"{want}\"")) {
                    return true;
                }
            }
        }
    }
    false
}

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
    let saved = std::fs::read_to_string(d.dir.join("layout.json")).unwrap();
    assert!(saved.contains("千岛"), "重启后 auto_title 丢了：{saved}");
    assert!(!d.dir.join("layout.json.bak").exists(), "layout 被当成坏文件改名了");
}
