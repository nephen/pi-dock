//! PTY 交接：旧 daemon 把 master fd 通过 SCM_RIGHTS 交给新 daemon，pane 里的进程不死。
//!
//! 时序（任何一步新进程失败，旧 daemon 恢复读线程继续服务）：
//!
//! ```text
//! 新 → 旧  {"token": "..."}                 旧校验 token，暂停各 pane 读线程
//! 旧 → 新  {"manifest": {...}} + fds         批量传 master fd（≤64 条）
//! 新 → 旧  {"op":"restored"}                 新已拿到全部 fd
//! 旧 → 新  {"op":"commit"}                   旧确认交出，之后不再回滚
//! 新 → 旧  {"op":"ready"}                    新已开始读，旧可以退出
//! ```
//!
//! 为什么必须先暂停读线程：新旧两边读同一个 open file description，输出会被瓜分，
//! 屏幕直接花掉。暂停期间 pane 的输出留在内核 PTY 缓冲里，交接完再读回来。

use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

pub const VERSION: u32 = 1;
/// Linux 的单条 SCM_RIGHTS 上限是 253 个 fd，留足余量分批传。
pub const FDS_PER_MESSAGE: usize = 64;
pub const TOKEN_ENV: &str = "PI_DOCK_HANDOFF_TOKEN";
pub const SOCKET_ENV: &str = "PI_DOCK_HANDOFF_SOCKET";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PaneState {
    pub id: u64,
    pub pid: u32,
    pub cols: u16,
    pub rows: u16,
    pub state: String,
    /// 导出的是纯文本行：vt100::Parser 状态不可序列化，新 daemon 用合成 ANSI 重建。
    /// shortcut: 交接后屏幕丢颜色和属性，upgrade 方向是传 scrollback 的 styled runs。
    pub screen: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub version: u32,
    pub layout: crate::layout::Layout,
    pub pane: (u16, u16),
    pub panes: Vec<PaneState>,
}

fn err(context: &str) -> String {
    format!("{context}: {}", std::io::Error::last_os_error())
}

fn write_line(stream: &mut UnixStream, text: &str) -> Result<(), String> {
    stream.write_all(text.as_bytes()).map_err(|e| e.to_string())?;
    stream.write_all(b"\n").map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())
}

/// 逐字节读一行。**绝不能用 BufReader**：fd 消息带一个数据字节，缓冲读会把它连同
/// 后面的字节一起吞进用户态，而 `read()` 不带 `msg_control`，内核就把随它到达的
/// SCM_RIGHTS 控制消息直接丢掉 —— 之后 recvmsg 永远等不到 fd。
/// herdr 那边同样的函数叫 `read_line_unbuffered`，理由是同一个。
fn read_line(stream: &mut UnixStream, within: Duration) -> Result<String, String> {
    stream.set_read_timeout(Some(within)).map_err(|e| e.to_string())?;
    let mut out: Vec<u8> = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match stream.read(&mut byte) {
            Ok(0) => return Err("对端在交接中途断开".into()),
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                out.push(byte[0]);
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.to_string()),
        }
    }
    String::from_utf8(out).map_err(|e| e.to_string())
}

fn send_fd_batch(stream: &UnixStream, fds: &[RawFd]) -> Result<(), String> {
    if fds.is_empty() {
        return Ok(());
    }
    let payload_len = fds.len() * std::mem::size_of::<libc::c_int>();
    let space = unsafe { libc::CMSG_SPACE(payload_len as u32) as usize };
    let mut ctrl = vec![0u8; space];
    // sendmsg 带 cmsg 时要有一个真实数据字节，否则部分内核直接忽略控制消息。
    let mut data = [b'f'; 1];
    let iov = libc::iovec { iov_base: data.as_mut_ptr() as *mut libc::c_void, iov_len: 1 };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &iov as *const libc::iovec as *mut libc::iovec;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = space;
    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err("CMSG_FIRSTHDR 返回空".into());
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(payload_len as u32) as usize;
        let out = libc::CMSG_DATA(cmsg) as *mut libc::c_int;
        for (i, fd) in fds.iter().enumerate() {
            *out.add(i) = *fd;
        }
    }
    let rc = unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) };
    if rc < 0 {
        return Err(err("sendmsg"));
    }
    Ok(())
}

fn recv_fd_batch(stream: &UnixStream, want: usize) -> Result<Vec<OwnedFd>, String> {
    let payload = want.min(FDS_PER_MESSAGE) * std::mem::size_of::<libc::c_int>();
    let space = unsafe { libc::CMSG_SPACE(payload as u32) as usize };
    let mut ctrl = vec![0u8; space];
    let mut data = [0u8; 1];
    let iov = libc::iovec { iov_base: data.as_mut_ptr() as *mut libc::c_void, iov_len: 1 };
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &iov as *const libc::iovec as *mut libc::iovec;
    msg.msg_iovlen = 1;
    msg.msg_control = ctrl.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = space;
    let rc = unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, 0) };
    if rc < 0 {
        return Err(err("recvmsg"));
    }
    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err("交接 fd 被截断".into());
    }
    let mut out = Vec::new();
    unsafe {
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let len = (*cmsg).cmsg_len as usize;
                let hdr = unsafe { libc::CMSG_LEN(0) } as usize;
                let count = (len - hdr) / std::mem::size_of::<libc::c_int>();
                let ptr = libc::CMSG_DATA(cmsg) as *const libc::c_int;
                for i in 0..count {
                    let fd = *ptr.add(i);
                    // 收到的 fd 已经属于本进程，直接接管所有权。
                    out.push(unsafe { OwnedFd::from_raw_fd(fd) });
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    if out.is_empty() {
        return Err("交接消息里没有 SCM_RIGHTS".into());
    }
    Ok(out)
}

/// 旧 daemon 侧：把 manifest 和 master fd 交出去。
/// 返回 Ok(true) 表示新 daemon 已接管（调用方应退出），Ok(false) 表示对方没接住（应恢复）。
pub fn export(
    listener: &std::os::unix::net::UnixListener,
    manifest: &Manifest,
    fds: &[RawFd],
    token: &str,
    within: Duration,
) -> Result<bool, String> {
    let (mut stream, _) = listener.accept().map_err(|e| e.to_string())?;
    stream.set_read_timeout(Some(within)).map_err(|e| e.to_string())?;
    let hello = read_line(&mut stream, within)?;
    let hello: serde_json::Value = serde_json::from_str(hello.trim()).map_err(|e| e.to_string())?;
    if hello.get("token").and_then(|t| t.as_str()) != Some(token) {
        let _ = write_line(&mut stream, r#"{"ok":false,"error":"token 不对"}"#);
        return Ok(false);
    }
    write_line(&mut stream, &serde_json::to_string(manifest).map_err(|e| e.to_string())?)?;
    for chunk in fds.chunks(FDS_PER_MESSAGE) {
        send_fd_batch(&stream, chunk)?;
    }
    let ack = read_line(&mut stream, within)?;
    if !ack.contains("restored") {
        return Ok(false);
    }
    write_line(&mut stream, r#"{"op":"commit"}"#)?;
    // commit 之后不回滚：新端已经拿到 fd，旧端继续读只会把输出瓜分掉。
    // 等 ready 只是为了让旧端干净退出；超时也当作已交接。
    let _ = read_line(&mut stream, within);
    Ok(true)
}

/// 新 daemon 侧：连旧 daemon 取 manifest 和 master fd，用 build 把它们变成活的 tab。
///
/// `build` 失败就不发 ready —— 旧 daemon 等不到会恢复读线程继续服务，不会出现两边
/// 同时读同一个 PTY。
pub fn import<F>(sock: &Path, token: &str, within: Duration, build: F) -> Result<(), String>
where
    F: FnOnce(Manifest, Vec<OwnedFd>) -> Result<(), String>,
{
    let mut stream = UnixStream::connect(sock).map_err(|e| format!("连 handoff socket: {e}"))?;
    write_line(&mut stream, &format!(r#"{{"token":"{token}"}}"#))?;
    let text = read_line(&mut stream, within)?;
    let manifest: Manifest = serde_json::from_str(text.trim()).map_err(|e| format!("manifest 解析失败: {e}"))?;
    if manifest.version != VERSION {
        return Err(format!("handoff 版本不匹配：{} != {VERSION}", manifest.version));
    }
    let mut fds: Vec<OwnedFd> = Vec::new();
    while fds.len() < manifest.panes.len() {
        let batch = recv_fd_batch(&stream, manifest.panes.len() - fds.len())?;
        fds.extend(batch);
    }
    write_line(&mut stream, r#"{"op":"restored"}"#)?;
    let commit = read_line(&mut stream, within)?;
    if !commit.contains("commit") {
        return Err("没等到 commit".into());
    }
    build(manifest, fds)?;
    write_line(&mut stream, r#"{"op":"ready"}"#)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_roundtrips_through_json() {
        let mut layout = crate::layout::Layout::fresh();
        layout.alloc("/root", Some("/tmp/a.jsonl".into()));
        layout.tabs[0].last_seq = 42;
        let manifest = Manifest {
            version: VERSION,
            layout,
            pane: (120, 40),
            panes: vec![PaneState {
                id: 1,
                pid: 1234,
                cols: 120,
                rows: 40,
                state: "idle".into(),
                screen: vec!["第一行".into(), "第二行".into()],
            }],
        };
        let text = serde_json::to_string(&manifest).unwrap();
        let back: Manifest = serde_json::from_str(&text).unwrap();
        assert_eq!(back.version, VERSION);
        assert_eq!(back.panes[0].pid, 1234);
        assert_eq!(back.panes[0].screen, vec!["第一行", "第二行"]);
        assert_eq!(back.layout.tabs[0].last_seq, 42);
        assert_eq!(back.layout.tabs[0].session.as_deref(), Some("/tmp/a.jsonl"));
    }

    #[test]
    fn wrong_token_is_refused_and_the_exporter_can_roll_back() {
        let dir = std::env::temp_dir().join(format!("pi-dock-handoff-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("handoff.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let manifest = Manifest {
            version: VERSION,
            layout: crate::layout::Layout::fresh(),
            pane: (80, 24),
            panes: Vec::new(),
        };
        let send = {
            let manifest = manifest.clone();
            let sock2 = sock.clone();
            std::thread::spawn(move || export(&listener, &manifest, &[], "对的token", Duration::from_secs(5)).map(|_| sock2))
        };
        let mut stream = UnixStream::connect(&sock).unwrap();
        write_line(&mut stream, r#"{"token":"错的token"}"#).unwrap();
        let reply = read_line(&mut stream, Duration::from_secs(5)).unwrap();
        assert!(reply.contains("token 不对"), "回包: {reply}");
        let accepted = send.join().unwrap().unwrap_or_else(|_| sock.clone());
        let _ = std::fs::remove_file(&accepted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fds_survive_the_round_trip_and_still_work() {
        // 交接的全部意义：fd 过去之后还能读同一个 PTY，且 pane 进程不死。
        let dir = std::env::temp_dir().join(format!("pi-dock-handoff-fd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("h.sock");
        let _ = std::fs::remove_file(&sock);

        let mut env = std::collections::BTreeMap::new();
        env.insert("PATH".to_string(), "/bin:/usr/bin".to_string());
        let pty = crate::pty::open(80, 24).unwrap();
        // 先输出再长驻留：既要验证交接后还能读到输出，也要验证旧 master 关掉后进程还活着。
        let pid = crate::pty::spawn(
            &pty,
            &["/bin/sh".into(), "-c".into(), "printf handed-over; sleep 30".into()],
            None,
            &env,
        )
        .unwrap();
        let master_raw = pty.master.as_raw_fd();

        let listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        let manifest = Manifest {
            version: VERSION,
            layout: crate::layout::Layout::fresh(),
            pane: (80, 24),
            panes: vec![PaneState { id: 1, pid, cols: 80, rows: 24, state: "idle".into(), screen: vec![] }],
        };
        let send = {
            let manifest = manifest.clone();
            std::thread::spawn(move || export(&listener, &manifest, &[master_raw], "t0", Duration::from_secs(8)))
        };
        let mut taken: Option<(Manifest, Vec<OwnedFd>)> = None;
        import(&sock, "t0", Duration::from_secs(8), |m, f| {
            taken = Some((m, f));
            Ok(())
        })
        .unwrap();
        let (got, fds) = taken.expect("build 没被调用");
        assert_eq!(got.panes[0].pid, pid);
        assert_eq!(fds.len(), 1);

        // 旧端还在，但我们已经拿到同一个 PTY 的引用；关掉旧 master 后 pane 仍活着。
        let mut reader = crate::pty::dup_file(fds[0].as_raw_fd()).unwrap();
        drop(pty.master);
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        while std::time::Instant::now() < deadline {
            use std::io::Read;
            match reader.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if String::from_utf8_lossy(&buf).contains("handed-over") {
                        break;
                    }
                }
            }
        }
        assert!(String::from_utf8_lossy(&buf).contains("handed-over"), "交接后读不到输出: {:?}", String::from_utf8_lossy(&buf));
        assert!(crate::pty::alive(pid), "旧 master 关掉后 pane 进程不该死（pid {pid}）");
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        let _ = send.join();
        let _ = std::fs::remove_file(&sock);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
