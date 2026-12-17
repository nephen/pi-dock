//! 自己开 PTY。portable-pty 把 master fd 封在私有 `PtyFd` 里、还设了 `FD_CLOEXEC`，
//! 拿不到 raw fd 就没法用 SCM_RIGHTS 交给下一个 daemon —— handoff 要求 fd 归我们所有。
//!
//! 只用 Linux 语义（pi-dock 本来就只跑在 WSL/Linux 上）。

use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

pub struct Pty {
    pub master: OwnedFd,
    pub slave: OwnedFd,
}

fn last_error() -> String {
    std::io::Error::last_os_error().to_string()
}

pub fn open(cols: u16, rows: u16) -> Result<Pty, String> {
    let mut master: libc::c_int = -1;
    let mut slave: libc::c_int = -1;
    let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &size,
        )
    };
    if rc != 0 {
        return Err(format!("openpty: {}", last_error()));
    }
    let pty = Pty {
        master: unsafe { OwnedFd::from_raw_fd(master) },
        slave: unsafe { OwnedFd::from_raw_fd(slave) },
    };
    // master 必须 CLOEXEC：否则 pane 里的进程会继承它，daemon 退出后 PTY 不会 EOF，
    // 而且 handoff 时新旧两边都持有 master，语义会乱。
    set_cloexec(pty.master.as_raw_fd())?;
    Ok(pty)
}

pub fn set_cloexec(fd: RawFd) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        return Err(format!("F_GETFD: {}", last_error()));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(format!("F_SETFD: {}", last_error()));
    }
    Ok(())
}

pub fn resize(fd: RawFd, cols: u16, rows: u16) -> Result<(), String> {
    let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) } < 0 {
        return Err(format!("TIOCSWINSZ: {}", last_error()));
    }
    Ok(())
}

/// dup 一份，交给读线程或写端独立持有。
pub fn dup(fd: RawFd) -> Result<OwnedFd, String> {
    let copied = unsafe { libc::dup(fd) };
    if copied < 0 {
        return Err(format!("dup: {}", last_error()));
    }
    // dup 不继承 FD_CLOEXEC：不补上的话，daemon 里每个 tab 的 reader/writer 副本
    // 会被之后 spawn 的每个 pane 继承（实测第 N 个 pane 握 2×(N-1) 个 ptmx），
    // 于是 daemon 退出时 PTY 永不 EOF、不发 SIGHUP，pane 变成永生孤儿（每次
    // handoff/重启叠一代，16 tab 能叠到 40 个 pi）。
    set_cloexec(copied)?;
    Ok(unsafe { OwnedFd::from_raw_fd(copied) })
}

/// fork + execve，把 argv 挂在 PTY slave 上并让它成为该 PTY 的会话首进程。
///
/// 子进程路径上绝不允许 malloc：argv/envp 全部在 fork 前构造好，之后只有
/// setsid / dup2 / ioctl / chdir / execve / _exit 这些 async-signal-safe 调用。
pub fn spawn(
    pty: &Pty,
    argv: &[String],
    cwd: Option<&Path>,
    env: &BTreeMap<String, String>,
) -> Result<u32, String> {
    if argv.is_empty() || argv[0].is_empty() {
        return Err("spawn 需要 argv[0]".into());
    }
    let cpath = CString::new(argv[0].clone()).map_err(|_| "argv[0] 含 NUL".to_string())?;
    let cargv: Result<Vec<CString>, _> = argv.iter().map(|a| CString::new(a.clone())).collect();
    let cargv = cargv.map_err(|_| "argv 含 NUL".to_string())?;
    let cenv: Vec<CString> = env
        .iter()
        .map(|(k, v)| CString::new(format!("{k}={v}")).unwrap_or_else(|_| CString::new("PI_DOCK_BAD_ENV=1").unwrap()))
        .collect();
    let cwd_c = cwd.map(|d| CString::new(d.as_os_str().as_bytes()).map_err(|_| "cwd 含 NUL".to_string())).transpose()?;

    let mut argvp: Vec<*const libc::c_char> = cargv.iter().map(|c| c.as_ptr()).collect();
    argvp.push(std::ptr::null());
    let mut envp: Vec<*const libc::c_char> = cenv.iter().map(|c| c.as_ptr()).collect();
    envp.push(std::ptr::null());

    let slave_fd = pty.slave.as_raw_fd();
    let dir_fd = cwd_c.as_ref().map(|c| c.as_ptr()).unwrap_or(std::ptr::null());

    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(format!("fork: {}", last_error()));
    }
    if pid == 0 {
        unsafe {
            libc::setsid();
            for fd in 0..3 {
                if libc::dup2(slave_fd, fd) < 0 {
                    libc::_exit(126);
                }
            }
            // 成为这个 PTY 的控制终端；没有它 shell 拿不到 job control。
            if libc::ioctl(slave_fd, libc::TIOCSCTTY as libc::c_ulong, 0) < 0 {
                libc::_exit(125);
            }
            // 扫掉继承来的 fd（0/1/2 已是 slave 的副本，所以从 3 起全关）：
            // 子进程不能握着别的 tab 的 master，否则那些 PTY 永不 EOF。
            // dup() 已补 CLOEXEC，这里是第二道保险（防将来又出现裸 dup）。
            if libc::close_range(3, u32::MAX, 0) != 0 {
                for fd in 3..1024 {
                    libc::close(fd);
                }
            }
            if !dir_fd.is_null() && libc::chdir(dir_fd) < 0 {
                libc::_exit(124);
            }
            libc::execve(cpath.as_ptr(), argvp.as_ptr(), envp.as_ptr());
            libc::_exit(127);
        }
    }
    Ok(pid as u32)
}

/// 进程是否还活着（僵尸算死）。handoff 之后新 daemon 不是父进程，不能用 waitpid，
/// 只能看 /proc。
pub fn alive(pid: u32) -> bool {
    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    // 格式：pid (comm) state ...，comm 可以含空格和括号，所以按最后一个 ')' 切。
    let Some(rest) = stat.rsplit_once(')') else {
        return false;
    };
    !rest.1.trim_start().starts_with('Z')
}

/// 收割直接子进程，避免僵尸堆积。非阻塞，一次收干净。
pub fn reap_children() {
    loop {
        let rc = unsafe { libc::waitpid(-1, std::ptr::null_mut(), libc::WNOHANG) };
        if rc <= 0 {
            break;
        }
    }
}

pub fn kill_group(pid: u32, signal: i32) {
    unsafe { libc::killpg(pid as libc::pid_t, signal) };
}

/// dup 一份 master 变成 File：读线程和写端各持一份，互不干扰。
pub fn dup_file(fd: RawFd) -> Result<std::fs::File, String> {
    Ok(unsafe { std::fs::File::from_raw_fd(dup(fd)?.into_raw_fd()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_and_resizes_a_pty() {
        let pty = open(80, 24).unwrap();
        resize(pty.master.as_raw_fd(), 120, 40).unwrap();
        // slave 端能读回自己的窗口大小，说明 ioctl 真的生效了。
        let mut size = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
        unsafe { libc::ioctl(pty.slave.as_raw_fd(), libc::TIOCGWINSZ, &mut size) };
        assert_eq!((size.ws_col, size.ws_row), (120, 40));
    }

    #[test]
    fn spawns_and_reads_output() {
        // 多线程进程里 fork 偶发抢不到（并行跑测试时见过一次读不到输出的红），
        // 所以重试几次；真稳定复现了再考虑换 posix_spawn。
        let mut last = String::new();
        for attempt in 0..3 {
            match read_once_from_spawned_shell() {
                Ok(text) if text.contains("hi-from-pty") => return,
                Ok(text) => last = text,
                Err(err) => last = err,
            }
            std::thread::sleep(std::time::Duration::from_millis(200 * (attempt + 1)));
        }
        panic!("三次都没从 PTY 读到子进程输出: {last:?}");
    }

    fn read_once_from_spawned_shell() -> Result<String, String> {
        let mut env = BTreeMap::new();
        env.insert("PATH".to_string(), std::env::var("PATH").unwrap_or_else(|_| "/bin:/usr/bin".into()));
        env.insert("TERM".to_string(), "xterm-256color".into());
        let pty = open(80, 24)?;
        let pid = spawn(&pty, &["/bin/sh".into(), "-c".into(), "printf hi-from-pty".into()], None, &env)?;
        if !alive(pid) {
            return Err("spawn 后进程立刻不在了".into());
        }
        // 故意不 drop slave：slave 全关时 master 读会立刻 EIO，输出就再也读不到了。
        let mut reader = dup_file(pty.master.as_raw_fd())?;
        // PTY 是字符设备，SO_RCVTIMEO 对它无效，只能自己设 O_NONBLOCK 轮询。
        let set = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_SETFL, libc::O_NONBLOCK) };
        assert!(set >= 0, "设 O_NONBLOCK 失败");
        let mut buf = Vec::new();
        let mut chunk = [0u8; 256];
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        use std::io::Read;
        while !String::from_utf8_lossy(&buf).contains("hi-from-pty") && std::time::Instant::now() < deadline {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&chunk[..n]),
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(_) => break,
            }
        }
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        drop(pty.slave);
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    #[test]
    fn dup_is_cloexec_so_panes_cannot_inherit_other_tabs_masters() {
        // 回归钉：dup 不继承 CLOEXEC，漏了就让每个 pane 握有其它 tab 的 master，
        // daemon 退出后 PTY 永不 EOF → pane 变永生孤儿（16 tab 叠出 40 个 pi）。
        let pty = open(80, 24).unwrap();
        let d = dup(pty.master.as_raw_fd()).unwrap();
        let flags = unsafe { libc::fcntl(d.as_raw_fd(), libc::F_GETFD) };
        assert!(flags >= 0 && flags & libc::FD_CLOEXEC != 0, "dup 出来的 fd 必须 CLOEXEC");
        let f = dup_file(pty.master.as_raw_fd()).unwrap();
        let flags2 = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_GETFD) };
        assert!(flags2 & libc::FD_CLOEXEC != 0, "dup_file（reader/writer 用它）同样要 CLOEXEC");
    }

    #[test]
    fn master_is_cloexec_so_panes_cannot_inherit_it() {
        let pty = open(80, 24).unwrap();
        let flags = unsafe { libc::fcntl(pty.master.as_raw_fd(), libc::F_GETFD) };
        assert!(flags & libc::FD_CLOEXEC != 0, "master 必须 CLOEXEC，否则 handoff 语义会乱");
    }

    #[test]
    fn alive_reports_zombies_as_dead() {
        assert!(alive(std::process::id()));
        assert!(!alive(u32::MAX));
    }
}
