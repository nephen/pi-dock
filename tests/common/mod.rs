//! 集成测试共用的真 daemon 起停。
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub struct Daemon {
    pub child: Child,
    pub dir: PathBuf,
}

impl Daemon {
    pub fn start(tag: &str) -> Daemon {
        let dir = std::env::temp_dir().join(format!("pi-dock-it-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Daemon::spawn(dir)
    }

    /// 带预置 layout.json 起 daemon 时用这个。
    pub fn spawn(dir: PathBuf) -> Daemon {
        Daemon::spawn_env(dir, &[])
    }

    /// 额外环境变量（测 PI_DOCK_ON_DEMAND / 错峰间隔用）。
    pub fn spawn_env(dir: PathBuf, extra: &[(&str, &str)]) -> Daemon {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_pi-dock"));
        cmd.arg("--server").env("PI_DOCK_DIR", &dir)
            .env("PI_DOCK_PI", "/bin/true")
            .env("PI_DOCK_STARTUP_DELAY_MS", "0")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (key, value) in extra {
            cmd.env(key, value);
        }
        let child = cmd
            // 恢复命令里的 pi 换成 /bin/true：测试不需要真起会话。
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

    pub fn connect(&self) -> UnixStream {
        UnixStream::connect(self.dir.join("pi-dock.sock")).expect("连 daemon")
    }

    pub fn write_layout(&self, text: &str) {
        std::fs::write(self.dir.join("layout.json"), text).unwrap();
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

pub fn send(sock: &mut UnixStream, msg: &str) {
    sock.write_all(format!("{msg}\n").as_bytes()).expect("写消息");
    sock.flush().ok();
}

/// 在 within 内是否收到某个 op 的服务端消息。超时就当“没收到”返回 false。
pub fn recv_op(sock: &mut UnixStream, want: &str, within: Duration) -> bool {
    let mut reader = BufReader::new(sock.try_clone().expect("clone"));
    reader.get_mut().set_read_timeout(Some(within)).ok();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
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
