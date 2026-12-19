use crate::handoff::{self, PaneState};
use crate::jsonl::{self, Summary};
use crate::layout::{self, Layout, ScreenConfig};
use crate::osc::{self, Seen, StatusState, Watch};
use crate::proto::{Card, ClientMsg, Inbound, ReportParams, ServerMsg};
use crate::tasks::{self, Task};
use crate::pty;
use crate::screen;
use std::collections::HashMap;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const SOCK_NAME: &str = "pi-dock.sock";
const HANDOFF_SOCK_NAME: &str = "handoff.sock";
const LOG_NAME: &str = "pi-dock.log";
/// 日志上限：上次调试代码无限追加到 /tmp 的教训不能重演。
const LOG_MAX_BYTES: u64 = 1_000_000;
const LOCK_NAME: &str = "pi-dock.lock";
const LAYOUT_NAME: &str = "layout.json";
/// 最近这段时间里 hook 报过，才让 /proc 扫描下岗；过期就重新扫。
const REPORT_TRUST: Duration = Duration::from_secs(600);

enum Ev {
    Msg(u64, ClientMsg),
    /// hook 长驻消息：hello 带可写副本，ack/done 不带。
    HookMsg(u64, String, crate::proto::ReportParams, Option<UnixStream>),
    /// 某个连接的第一条 op：把写端一并交给 World，这时才注册成 client。
    /// hook 连接只发 method，不会走到这里，所以不会被当成客户端收到屏幕推送。
    Open(u64, UnixStream, ClientMsg),
    Closed(u64),
    Reply(UnixStream),
    /// send / task_* 这类一次性 op：不注册 client，处理完回一行 ack 就收线（同 List 的 once 写端）。
    Once(UnixStream, ClientMsg),
    /// 长驻订阅：推 task 事件，连接不关。
    Subscribe(u64, UnixStream, Vec<String>),
    Handoff(UnixStream),
    HandoffDone(bool),
    Report(u64, ReportParams, u32),
    Pty(u64, Vec<u8>),
    PtyEof(u64),
}

struct PtyTab {
    id: u64,
    master: OwnedFd,
    pid: u32,
    writer: File,
    parser: vt100::Parser,
    watch: Watch,
    state: String,
    /// 这个 tab 当前 PTY 的真实尺寸（= 看它的屏幕里最大的那个）。
    cols: u16,
    rows: u16,
    /// 最后一次收到这个 tab 里 pi 上报的时刻。超过时效就重新启用 /proc 扫描。
    last_report: Option<Instant>,
    summary: Summary,
    mtime: Option<SystemTime>,
    summary_len: u64,
    next_scan: Instant,
    /// 交接期间暂停读：两边同时读同一个 PTY 会把输出瓜分开，屏幕直接花掉。
    pause: Arc<AtomicBool>,
}

struct Client {
    id: u64,
    stream: UnixStream,
    cols: u16,
    rows: u16,
    /// 这个客户端正在看的 tab。多屏幕各看各的，不再共用一个全局焦点。
    view: u64,
    /// 最后一次收到它输入的时刻 —— 谁在敲键盘，PTY 就跟谁的尺寸。
    last_active: Instant,
    /// 这台屏幕的名字（--view），用来记住它上次在看哪个 tab。
    name: String,
}

#[derive(Clone)]
struct PendingFire {
    task: String,
    seq: u64,
    tab: u64,
    deadline: std::time::Instant,
    /// hook 已 ack（accepted）：不再受"无回执→降级"的超时管，等 done 对账。
    acked: bool,
}

struct World {
    layout: Layout,
    path: PathBuf,
    tabs: HashMap<u64, PtyTab>,
    order: Vec<u64>,
    clients: Vec<Client>,
    next_client: u64,
    /// 每个 tab 当前由哪台屏幕主导尺寸（最后敲键盘的那台）。
    active: HashMap<u64, u64>,
    pane: (u16, u16),
    tx: Sender<Ev>,
    rx: Receiver<Ev>,
    dirty_layout: bool,
    dirty_screen: bool,
    tasks: Vec<Task>,
    dirty_tasks: bool,
    /// (c) 主通道：pane 内 hook 扩展的长驻连接（tab → 可写副本）。
    hooks: HashMap<u64, UnixStream>,
    /// 本次 daemon 生命周期内曾注册过 hook 的 tab：掉线后 fire 报 missed:hook-down，
    /// 不再降级 PTY（发现 B，pibot-dev 定案：PTY 降级只服务"从来没有 hook 的 pane"）。
    /// shortcut: 重启后集合清空，头几秒的 fire 可能误走 PTY；交接窗口内 pane 本就不该有 fire。
    hook_seen: std::collections::HashSet<u64>,
    /// 已下发未回执的 fire：超时降级走 PTY（冻结稿：(a) 是降级通道）。
    pending: Vec<PendingFire>,
    fire_seq: u64,
    fire_timeout: Duration,
    /// {"op":"events"} 订阅者：(连接 id, 写端, 任务名过滤，空=全部)。
    event_clients: Vec<(u64, UnixStream, Vec<String>)>,
    /// spawn 唤醒后等 hook_hello 的窗口；超时退 (a) PTY 或记 missed:spawn-timeout。
    spawn_wait_timeout: Duration,
    exit: bool,
    /// 交接成功时主 socket 文件已经属于新 daemon，旧的退出不能删它。
    keep_socket: bool,
}

/// daemon 启动方式。
pub enum Start {
    Fresh,
    /// 从旧 daemon 手里接 PTY，pane 里的进程不死。
    Import { from: PathBuf, token: String },
}

pub fn run_server(dir: &Path) -> Result<(), String> {
    run_server_at(dir, Start::Fresh)
}

pub fn run_server_at(dir: &Path, start: Start) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    // Import 模式不加 flock：锁还在旧 daemon 手里，它交完 fd 就退。
    if matches!(start, Start::Fresh) {
        let lock = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(dir.join(LOCK_NAME))
            .map_err(|e| e.to_string())?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err("daemon 已在运行".into());
        }
        std::mem::forget(lock);
    }

    // socket 要等交接完成之后再 bind。Import 模式下先 unlink 会在交接失败时留下
    // 一个没人听的 stale socket，而旧 daemon 的 socket 文件已经被删掉了。
    let (tx, rx) = mpsc::channel();
    let path = dir.join(LAYOUT_NAME);
    let mut world = World {
        layout: Layout::fresh(),
        path,
        tabs: HashMap::new(),
        order: Vec::new(),
        clients: Vec::new(),
        pane: (100, 40),
        tx,
        rx,
        dirty_layout: false,
        dirty_screen: false,
        tasks: Vec::new(),
        dirty_tasks: false,
        hooks: HashMap::new(),
        hook_seen: std::collections::HashSet::new(),
        pending: Vec::new(),
        fire_seq: 0,
        fire_timeout: Duration::from_millis(
            std::env::var("PI_DOCK_HOOK_FIRE_TIMEOUT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(15_000),
        ),
        event_clients: Vec::new(),
        spawn_wait_timeout: Duration::from_millis(
            std::env::var("PI_DOCK_SPAWN_WAIT_MS").ok().and_then(|v| v.parse().ok()).unwrap_or(120_000),
        ),
        exit: false,
        keep_socket: false,
        next_client: 1,
        active: HashMap::new(),
    };
    match &start {
        Start::Fresh => {
            world.layout = layout::load(&world.path.clone());
            let specs: Vec<_> = world
                .layout
                .tabs
                .iter()
                .map(|t| (t.id, t.cwd.clone(), t.session.clone(), t.last_state.clone()))
                .collect();
            if specs.is_empty() {
                let cwd = std::env::current_dir().unwrap_or_else(|_| crate::home_dir());
                world.spawn(cwd.to_string_lossy().into_owned(), None, Vec::new())?;            } else {
                // 默认全部恢复：pi-mobile 要能在手机上看到并接管所有会话，
                // 只留 focused 的话其他会话就没有活进程。
                // 想省内存可以 PI_DOCK_ON_DEMAND=1 切回按需（代价是未启动的 tab 不活跃）。
                world.order = specs.iter().map(|s| s.0).collect();
                let on_demand = std::env::var("PI_DOCK_ON_DEMAND").is_ok_and(|v| v == "1");
                let focus = world.layout.focused;
                let delay = std::env::var("PI_DOCK_STARTUP_DELAY_MS")
                    .ok()
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(100);
                let mut to_start: Vec<_> = specs
                    .iter()
                    .filter(|(id, _, _, st)| !on_demand || *id == focus || st == "working")
                    .cloned()
                    .collect();
                if to_start.is_empty() {
                    if let Some(first) = specs.first() {
                        to_start.push(first.clone());
                    }
                }
                for (index, (id, cwd, session, _)) in to_start.iter().enumerate() {
                    if let Err(err) = world.spawn_existing(*id, cwd.clone(), session.clone()) {
                        eprintln!("pi-dock: 标签 {id} 没拉起来: {err}");
                        continue;
                    }
                    // 错峰启动：十几个 pi 同时 fork 再各自读几十 MB 的会话文件，
                    // CPU/IO 峰值会把机器顶死。herdr 的 startup_per_agent_delay_ms 同理。
                    if delay > 0 && index + 1 < to_start.len() {
                        thread::sleep(Duration::from_millis(delay));
                    }
                }
            }
            // layout 重载点：Fresh 启动 tabs 本就 ⊆ layout，no-op 保险。
            world.reconcile_orphans();
        }
        Start::Import { from, token } => {
            let mut taken: Option<(handoff::Manifest, Vec<(handoff::PaneState, OwnedFd, File, File)>)> = None;
            handoff::import(from, token, Duration::from_secs(30), |manifest, fds| {
                if fds.len() != manifest.panes.len() {
                    return Err(format!("fd {} 个不等于 pane {} 个", fds.len(), manifest.panes.len()));
                }
                let mut rows = Vec::new();
                for (pane, fd) in manifest.panes.iter().zip(fds) {
                    // 在发 restored 之前把读写端都 dup 好：这一步失败就不发 ready，
                    // 旧 daemon 会恢复读线程继续服务。
                    let reader = pty::dup_file(fd.as_raw_fd())?;
                    let writer = pty::dup_file(fd.as_raw_fd())?;
                    rows.push((pane.clone(), fd, reader, writer));
                }
                taken = Some((manifest, rows));
                Ok(())
            })?;
            let (manifest, rows) = taken.ok_or_else(|| "交接没拿到 manifest".to_string())?;
            world.layout = manifest.layout;
            world.pane = manifest.pane;
            for (pane, master, reader, writer) in rows {
                world.adopt(pane, master, reader, writer);
            }
            // handoff 是幽灵 pane 的唯一入口：adopt 完立刻收口。
            world.reconcile_orphans();
        }
    }

    let sock_path = dir.join(SOCK_NAME);
    // 任务不随交接传 fd，新 daemon 从目录里接着读：重启/升级后续跑就是这条保证。
    world.tasks = tasks::load(dir);
    world.backfill_task_identity();
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    let stop = Arc::new(AtomicBool::new(false));
    {
        let flag = stop.clone();
        let _ = ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst));
    }

    while !stop.load(Ordering::SeqCst) {
        if let Ok((stream, _)) = listener.accept() {
            world.attach(stream);
        }
        while let Ok(ev) = world.rx.try_recv() {
            world.on_event(ev);
        }
        world.scan();
        world.tick_tasks();
        if world.exit {
            break;
        }
        if world.dirty_layout {
            world.persist();
            world.push_layout();
        }
        if world.dirty_tasks {
            world.dirty_tasks = false;
            if let Err(err) = tasks::save(dir, &world.tasks) {
                world.log(&format!("tasks.json 保存失败: {err}"));
            }
        }
        if world.dirty_screen {
            world.dirty_screen = false;
            world.push_screen();
        }
        thread::sleep(Duration::from_millis(15));
    }
    world.persist();
    let _ = tasks::save(dir, &world.tasks);
    if !world.keep_socket {
        let _ = fs::remove_file(&sock_path);
    }
    Ok(())
}

impl World {
    fn attach(&mut self, stream: UnixStream) {
        let Ok(read) = stream.try_clone() else {
            return;
        };
        let Ok(write) = stream.try_clone() else {
            return;
        };
        // 一次性回包用的写端（op:list / op:handoff_start）。不能和 write 共用一个
        // take()：已注册成 client 的连接再发 list / handoff_start 会被静默吞掉。
        let Ok(once) = stream.try_clone() else {
            return;
        };
        // 对端 pid 用 SO_PEERCRED 拿，同用户外部进程伪不了。herdr 用 hook authority
        // 字符串，这里直接校进程树。
        let peer = peer_pid(&stream).unwrap_or(0);
        // 每个连接一个稳定 id：视图和尺寸都挂在它上面。
        let cid = self.next_client;
        self.next_client += 1;
        let tx = self.tx.clone();
        thread::spawn(move || {
            let mut lines = BufReader::new(read);
            let mut line = String::new();
            let mut write = Some(write);
            let mut once = Some(once);
            loop {
                line.clear();
                match lines.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        match serde_json::from_str::<Inbound>(line.trim_end()) {
                            // 发 op 的是 client（第一条往往就是 resize，不是 attach），
                            // 发 method 的是 hook。只按这个区分，别绑具体 op。
                            Ok(Inbound::Op(ClientMsg::HandoffStart)) => {
                                if let Some(w) = once.as_mut().and_then(|s| s.try_clone().ok()) {
                                    let _ = tx.send(Ev::Handoff(w));
                                }
                            }
                            Ok(Inbound::Op(ClientMsg::List)) => {
                                if let Some(w) = once.as_mut().and_then(|s| s.try_clone().ok()) {
                                    let _ = tx.send(Ev::Reply(w));
                                }
                            }
                            // 一次性 op：走 once 回包，不能落进下面的通用分支把连接注册成 client
                            // （否则外部 send 会收到屏幕推送，还占一个 view）。
                            Ok(Inbound::Op(ClientMsg::Events { tasks })) => {
                                if let Some(w) = once.as_mut().and_then(|s| s.try_clone().ok()) {
                                    let _ = tx.send(Ev::Subscribe(cid, w, tasks));
                                }
                            }
                            Ok(Inbound::Op(msg @ (ClientMsg::Inject { .. } | ClientMsg::TaskAdd { .. } | ClientMsg::TaskRm { .. } | ClientMsg::TaskToggle { .. } | ClientMsg::TaskList))) => {
                                if let Some(w) = once.as_mut().and_then(|s| s.try_clone().ok()) {
                                    let _ = tx.send(Ev::Once(w, msg));
                                }
                            }
                            Ok(Inbound::Op(msg)) => {
                                match write.take() {
                                    Some(w) => {
                                        if tx.send(Ev::Open(cid, w, msg)).is_err() {
                                            break;
                                        }
                                    }
                                    None => {
                                        if tx.send(Ev::Msg(cid, msg)).is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                            Ok(Inbound::Report(report)) if report.method == "pi_dock.report_session" => {
                                let Some(id) = pane_id_to_tab(&report.params.pane_id) else {
                                    continue;
                                };
                                if tx.send(Ev::Report(id, report.params, peer)).is_err() {
                                    break;
                                }
                            }
                            // hook 长驻通道：hello 带写端注册；ack/done 只按 (task, seq) 对账。
                            // shortcut: 同用户 socket 边界，hello 不做进程树校验（和 P1 op 同级）；要硬隔离上 token 字段。
                            Ok(Inbound::Report(report))
                                if matches!(report.method.as_str(), "pi_dock.hook_hello" | "pi_dock.task_ack" | "pi_dock.task_done") =>
                            {
                                let stream = if report.method == "pi_dock.hook_hello" {
                                    once.as_mut().and_then(|s| s.try_clone().ok())
                                } else {
                                    None
                                };
                                let (method, params) = (report.method.clone(), report.params);
                                match pane_id_to_tab(&params.pane_id) {
                                    Some(id) => {
                                        if tx.send(Ev::HookMsg(id, method, params, stream)).is_err() {
                                            break;
                                        }
                                    }
                                    None => continue,
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            let _ = tx.send(Ev::Closed(cid));
        });
    }

    fn spawn(&mut self, cwd: String, session: Option<String>, args: Vec<String>) -> Result<u64, String> {
        let id = self.layout.alloc(cwd.clone(), session.clone());
        if let Some(tab) = self.layout.tabs.iter_mut().find(|t| t.id == id) {
            tab.args = args;
        }
        self.spawn_existing(id, cwd, session)?;
        self.dirty_layout = true;
        Ok(id)
    }

    fn spawn_existing(&mut self, id: u64, cwd: String, session: Option<String>) -> Result<(), String> {
        let (cols, rows) = self.pane;
        let pty = pty::open(cols, rows)?;
        let mut env: BTreeMap<String, String> = std::env::vars().collect();
        env.insert("PI_PROGRAM_STATUS".into(), "1".into());
        env.insert("TERM".into(), "xterm-256color".into());
        // 自带 hook（pi-dock install-hook 写的 pi 扩展）：看到这三个变量就会把会话
        // 文件路径报回来。不依赖 herdr 装的那份扩展。
        env.insert("PI_DOCK_ENV".into(), "1".into());
        env.insert("PI_DOCK_PANE_ID".into(), format!("tab-{id}"));
        if let Some(dir) = self.path.parent() {
            env.insert(
                "PI_DOCK_SOCKET_PATH".into(),
                dir.join(SOCK_NAME).to_string_lossy().into_owned(),
            );
        }
        let cwd_dir = if Path::new(&cwd).is_dir() { Some(PathBuf::from(&cwd)) } else { None };
        let pid = pty::spawn(&pty, &[user_shell()], cwd_dir.as_deref(), &env)?;
        let master = pty.master;
        let pause = Arc::new(AtomicBool::new(false));
        let mut writer = pty::dup_file(master.as_raw_fd())?;
        let reader = pty::dup_file(master.as_raw_fd())?;
        drop(pty.slave);
        if let Some(path) = session.as_deref().filter(|path| Path::new(path).is_file()) {
            // 双写守卫：别的**活** tab 已经在跑这个会话文件 → 不再起第二个写者，只给一个裸 shell。
            // 两个 pane 各 `pi --session` 同一 jsonl 会让树状态（leaf/branch）读改写分叉。
            let dup = self.tabs.iter().any(|(other, _)| {
                *other != id
                    && self.layout.tabs.iter().any(|t| t.id == *other && t.session.as_deref() == Some(path))
            });
            if dup {
                self.log(&format!("tab #{id} 要 resume 的会话已被别的活 tab 持有，只起裸 shell 防双写: {path}"));
            } else {
                let line = format!("{} --session {}\n", shell_arg(&pi_bin()), shell_arg(path));
                let _ = writer.write_all(line.as_bytes());
            }
        }
        start_reader(reader, pause.clone(), self.tx.clone(), id);
        self.tabs.insert(
            id,
            PtyTab {
                id,
                master,
                pid,
                writer,
                parser: vt100::Parser::new(rows, cols, 0),
                watch: Watch::new(),
                state: "idle".into(),
                cols,
                rows,
                last_report: None,
                summary: empty_summary(),
                mtime: None,
                summary_len: 0,
                next_scan: Instant::now(),
                pause,
            },
        );
        if !self.order.contains(&id) {
            self.order.push(id);
        }
        Ok(())
    }

    fn on_event(&mut self, ev: Ev) {
        match ev {
            Ev::Open(id, stream, msg) => {
                let (cols, rows, name) = match &msg {
                    ClientMsg::Attach { cols, rows, view } => (*cols, *rows, view.clone()),
                    ClientMsg::Resize { cols, rows, view } => (*cols, *rows, view.clone()),
                    _ => (self.pane.0, self.pane.1, String::new()),
                };
                self.open_client(id, stream, cols, rows, name);
                self.client_msg(id, msg);
            }
            Ev::Closed(id) => {
                self.clients.retain(|c| c.id != id);
                self.event_clients.retain(|(cid, _, _)| *cid != id);
                self.dirty_layout = true;
                self.dirty_screen = true;
            }
            Ev::Msg(from, msg) => self.client_msg(from, msg),
            Ev::Once(stream, msg) => self.one_shot(stream, msg),
            Ev::Subscribe(cid, stream, tasks) => {
                if let Ok(dup) = stream.try_clone() {
                    self.event_clients.push((cid, dup, tasks));
                }
                let mut stream = stream;
                let _ = writeln!(stream, "{{\"op\":\"ack\",\"ok\":true}}");
            }
            Ev::HookMsg(tab, method, params, stream) => self.hook_msg(tab, &method, params, stream),
            Ev::Reply(mut stream) => {
                let msg = self.layout_msg();
                let _ = writeln!(stream, "{}", serde_json::to_string(&msg).unwrap_or_default());
                // stream 在这里被 drop，不进 clients。
            }
            Ev::Handoff(stream) => {
                if let Err(err) = self.begin_handoff(stream) {
                    eprintln!("pi-dock: 交接准备失败: {err}");
                }
            }
            Ev::HandoffDone(ok) => {
                if ok {
                    self.exit = true;
                    self.keep_socket = true;
                    if let Some(dir) = self.path.parent() {
                        // handoff socket 是一次性的，成功了也要清掉，别留垃圾。
                        let _ = fs::remove_file(dir.join(HANDOFF_SOCK_NAME));
                    }
                } else {
                    // 没接住：恢复读线程继续服务，不留 handoff socket。
                    for tab in self.tabs.values() {
                        tab.pause.store(false, Ordering::SeqCst);
                    }
                    if let Some(dir) = self.path.parent() {
                        let _ = fs::remove_file(dir.join(HANDOFF_SOCK_NAME));
                    }
                }
            }
            Ev::Report(id, params, peer) => self.handle_report(id, params, peer),
            Ev::Pty(id, bytes) => {
                if let Some(tab) = self.tabs.get_mut(&id) {
                    let events = tab.watch.feed(&bytes);
                    tab.parser.process(&bytes);
                    if apply_events(tab, &events, &mut self.layout) {
                        self.dirty_layout = true;
                    }
                    if self.any_view_is(id) {
                        self.dirty_screen = true;
                    }
                }
            }
            Ev::PtyEof(id) => {
                if let Some(tab) = self.tabs.get_mut(&id) {
                    if !tab.state.contains("已退出") {
                        if tab.state == "working" || tab.state == "blocked" {
                            tab.state = "idle".into();
                        }
                        tab.state = format!("{} 已退出", tab.state);
                        self.dirty_layout = true;
                    }
                }
            }
        }
    }

    /// 所有客户端都在看的 tab 集合里有没有这个（屏幕要推给它们）。
    /// 诊断日志：多屏幕尺寸/焦点问题靠它分辨“谁改了 PTY”和“谁被忽略”。
    /// 写入失败绝不影响主流程。
    fn log(&self, what: &str) {
        let Some(dir) = self.path.parent() else { return };
        let path = dir.join(LOG_NAME);
        if path.metadata().map(|m| m.len() > LOG_MAX_BYTES).unwrap_or(false) {
            let _ = fs::remove_file(&path);
        }
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let Ok(mut file) = OpenOptions::new().create(true).append(true).mode(0o600).open(&path) else {
            return;
        };
        let _ = writeln!(file, "{stamp} {what}");
    }

    /// 拖过窗口、换过全屏之后尺寸不会精确相等：按宽度找最接近的一条记忆（差 60 列以内）。
fn nearest_view(views: &std::collections::HashMap<String, u64>, cols: u16) -> Option<u64> {
    let mut best: Option<(i64, u64)> = None;
    for (key, tab) in views {
        let Some(width) = key.split('x').next().and_then(|w| w.parse::<i64>().ok()) else { continue };
        let diff = (width - cols as i64).abs();
        if diff > 60 {
            continue;
        }
        if best.is_none_or(|(bd, _)| diff < bd) {
            best = Some((diff, *tab));
        }
    }
    best.map(|(_, tab)| tab)
}

/// 谁在敲键盘，PTY 就跟谁的尺寸（tmux / herdr 的 foreground 语义）。
    /// 之前是“先到先得”：笔记本先连就把台式机锁在 80 列，右边全是空白。
    /// PTY 尺寸跟着**正在敲键盘的那台屏幕**：它拿到完美排版，另一台拿到重排内容。
    /// 只在活动屏幕真的换了时才改 PTY，同一台连续敲不会重复 resize（上一版就是
    /// 被 attach/resize 双写搞成一帧改两次，来回抖）。
    fn note_activity(&mut self, from: u64, tab: u64) {
        if let Some(client) = self.clients.iter_mut().find(|c| c.id == from) {
            client.last_active = Instant::now();
        }
        if self.active_of(tab) == Some(from) {
            return;
        }
        let Some((cols, rows)) = self.clients.iter().find(|c| c.id == from).map(|c| (c.cols, c.rows)) else {
            return;
        };
        self.log(&format!("tab {tab} 活动屏幕切到 client {from}，PTY 定为 {cols}x{rows}"));
        self.active.insert(tab, from);
        self.resize_tab(tab, cols, rows);
    }

    fn active_of(&self, tab: u64) -> Option<u64> {
        let owner = self.active.get(&tab).copied()?;
        self.clients.iter().any(|c| c.id == owner).then_some(owner)
    }

    /// 同一个 tab 被多台不同尺寸的屏幕看着时，取最大尺寸：大屏完整，小屏拿到重排
    /// 后的内容。这是“一个 PTY 只有一个 winsize”下唯一稳定的选择 —— 稳定比
    /// “跟着最后敲的人”重要，否则两边来回重排。
    /// 该 tab 现在该用哪个尺寸：活动屏幕的，否则所有观看者里最大的。
    fn desired_size(&self, tab: u64) -> Option<(u16, u16)> {
        if let Some(owner) = self.active_of(tab) {
            if let Some(client) = self.clients.iter().find(|c| c.id == owner) {
                return Some((client.cols, client.rows));
            }
        }
        self.max_size_of_viewers(tab)
    }

    fn max_size_of_viewers(&self, tab: u64) -> Option<(u16, u16)> {
        let mut best: Option<(u16, u16)> = None;
        for client in self.clients.iter().filter(|c| c.view == tab) {
            best = Some(match best {
                Some((w, h)) => (w.max(client.cols), h.max(client.rows)),
                None => (client.cols, client.rows),
            });
        }
        best
    }

    fn client_name(&self, from: u64) -> String {
        self.clients
            .iter()
            .find(|c| c.id == from)
            .map(|c| c.name.clone())
            .unwrap_or_else(|| "default".into())
    }

    /// 这台屏幕的侧栏状态：自己的配置优先，没设过才用全局默认。
    fn screen_sidebar(&self, name: &str) -> (bool, u16) {
        let empty = ScreenConfig::default();
        let cfg = self.layout.screens.get(name).unwrap_or(&empty);
        (
            cfg.sidebar_visible.unwrap_or(self.layout.sidebar_visible),
            cfg.sidebar_width.unwrap_or(self.layout.sidebar_width).clamp(16, 120),
        )
    }

    /// 第一个没有活跃观看者的 tab。
    fn unclaimed_tab(&self) -> Option<u64> {
        self.order.iter().find(|tab| !self.clients.iter().any(|c| c.view == **tab)).copied()
    }

    fn any_view_is(&self, id: u64) -> bool {
        self.clients.iter().any(|c| c.view == id)
    }

    fn client_size(&self, from: u64) -> (u16, u16) {
        self.clients
            .iter()
            .find(|c| c.id == from)
            .map(|c| (c.cols, c.rows))
            .unwrap_or(self.pane)
    }

    /// 注册一个客户端。没有客户端时 layout.focused 是默认视图。
    fn open_client(&mut self, id: u64, stream: UnixStream, cols: u16, rows: u16, name: String) {
        let (cols, rows) = (cols.max(20), rows.max(6));
        self.pane = (cols, rows);
        // 屏幕身份自动取终端尺寸：需要区分的正是"尺寸不同"的屏幕，而尺寸相同的两台
        // 落到同一个 tab 也不会抢尺寸。--view 只作为可选覆盖。
        let name = if name.is_empty() { format!("{cols}x{rows}") } else { name };
        // 先看这台屏幕上次在看哪个 tab；没有记忆才用全局 focused。
        // 否则两台屏幕一重开就叠在同一个 tab 上抢尺寸。
        let remembered = self
            .layout
            .views
            .get(&name)
            .copied()
            .or_else(|| Self::nearest_view(&self.layout.views, cols));
        let view = match remembered {
            Some(tab) if self.order.contains(&tab) => tab,
            // 没有记忆时，尽量挑一个还没被别的屏幕占着的 tab：两台屏幕一上来就
            // 各看各的，从根上避免抢同一个 PTY 的尺寸。
            _ => self.unclaimed_tab().unwrap_or(self.layout.focused),
        };
        self.log(&format!("client {id} 屏幕 {name} 初始视图 tab {view}（记忆 {:?}）", remembered));
        if remembered.is_none() {
            self.layout.views.insert(name.clone(), view);
        }
        self.log(&format!("client {id} open cols={cols} rows={rows} view={view}"));
        self.clients.push(Client { id, stream, cols, rows, view, last_active: Instant::now(), name });
        self.touch_geometry(id, view, cols, rows);
        // 新客户端必须立刻拿到一份 layout，否则 view.ready 一直 false，
        // 界面就卡在「连接中…」（重构后差点漏掉这条，是 handoff_live 拓出来的）。
        self.dirty_layout = true;
        self.dirty_screen = true;
    }

    /// 客户端尺寸变化后重算该 tab 的 PTY 尺寸（取所有观看者里最大的）。
    fn touch_geometry(&mut self, from: u64, tab: u64, _cols: u16, _rows: u16) {
        let _ = from;
        let Some((cols, rows)) = self.desired_size(tab) else { return };
        self.resize_tab(tab, cols, rows);
    }

    fn resize_tab(&mut self, id: u64, cols: u16, rows: u16) {
        let Some(tab) = self.tabs.get_mut(&id) else { return };
        if tab.cols == cols && tab.rows == rows {
            return;
        }
        let _ = pty::resize(tab.master.as_raw_fd(), cols, rows);
        tab.parser.set_size(rows, cols);
        tab.cols = cols;
        tab.rows = rows;
        self.log(&format!("tab {id} PTY 改为 {cols}x{rows}"));
        self.dirty_screen = true;
    }

    fn set_view(&mut self, from: u64, tab: u64) {
        self.log(&format!("client {from} 视图 -> tab {tab}"));
        let name = self
            .clients
            .iter_mut()
            .find(|client| client.id == from)
            .map(|client| {
                client.view = tab;
                client.name.clone()
            })
            .unwrap_or_default();
        if !name.is_empty() {
            self.layout.views.insert(name, tab);
        }
        // 切 tab 也算“在看这个 tab”，拿回尺寸话语权。
        self.note_activity(from, tab);
        // 全局 focused 仍跟着走：layout.json 的 focused 决定重启时哪个 tab 自动拉起。
        self.layout.focused = tab;
        let (cols, rows) = self.client_size(from);
        self.touch_geometry(from, tab, cols, rows);
        self.dirty_layout = true;
        self.dirty_screen = true;
    }

    fn view_of(&self, from: u64) -> Option<u64> {
        let view = self.clients.iter().find(|c| c.id == from)?.view;
        if self.tabs.contains_key(&view) {
            Some(view)
        } else {
            self.order.last().copied()
        }
    }

    fn resize_view(&mut self, from: u64, cols: u16, rows: u16) {
        let (cols, rows) = (cols.max(20), rows.max(6));
        let Some(client) = self.clients.iter_mut().find(|c| c.id == from) else {
            return;
        };
        client.cols = cols;
        client.rows = rows;
        let view = client.view;
        self.touch_geometry(from, view, cols, rows);
        self.dirty_screen = true;
    }

    /// 15ms 主循环里顺便到点触发：只碰 PTY 写端，不注册 client、不动布局。
    /// (c) 主通道（hook 长驻 + task_fire）在 P2 接入时只换这里的 fire 动作，排期/记账不动。
    /// tab 当前实际在跑哪个 bot（None = 不是 bot / 只是 shell）。
    /// 与卡片 bot_name 同源（summary.cwd 由 load_summary 从会话 jsonl 的 cwd 行填），不另外猜。
    fn current_bot_of(&self, id: u64) -> Option<String> {
        self.tabs.get(&id).and_then(|t| bot_name(&t.summary.cwd))
    }

    /// 身份判定用的 bot：活 tab 看 summary.cwd；pane 不在（离线/未启动）时从 layout 记的
    /// session 路径反解——否则"我的 pi 刚退出、tab 只剩 shell"这种最该拦的时刻反而放行。
    fn tab_bot(&self, id: u64) -> Option<String> {
        self.current_bot_of(id).or_else(|| {
            self.layout
                .tabs
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.session.as_deref())
                .and_then(bot_of_session_path)
        })
    }

    /// 按 bot 名找它真正的 tab（方案 A 的自愈重解析）。**多个 tab 都声称是同一个 bot 时拒绝猜**：
    /// 依次看"恰好一个活着且有 hook"→"恰好一个活着"→"恰好一个 last_report 更新"，仍并列就
    /// 返回 None 让任务本轮 missed——生产上 tab33/tab36 同为 coordinator 就是这个形态，
    /// 随便挑一个等于继续串门。候选取自 layout（含未启动的 tab），身份判定走 tab_bot。
    fn find_tab_by_bot(&self, bot: &str) -> Option<u64> {
        let hits: Vec<(u64, bool, bool, Option<Instant>)> = self
            .layout
            .tabs
            .iter()
            .filter(|t| self.tab_bot(t.id).as_deref() == Some(bot))
            .map(|t| {
                (
                    t.id,
                    self.tabs.contains_key(&t.id),
                    self.hooks.contains_key(&t.id),
                    self.tabs.get(&t.id).and_then(|x| x.last_report),
                )
            })
            .collect();
        match hits.len() {
            0 => None,
            1 => Some(hits[0].0),
            _ => {
                let uniq = |pick: &dyn Fn(&(u64, bool, bool, Option<Instant>)) -> bool| -> Option<u64> {
                    let mut it = hits.iter().filter(|h| pick(h));
                    let first = it.next()?;
                    it.next().is_none().then_some(first.0)
                };
                uniq(&|h| h.1 && h.2).or_else(|| uniq(&|h| h.1)).or_else(|| {
                    let mut sorted = hits.clone();
                    sorted.sort_by(|a, b| b.3.cmp(&a.3).then(a.0.cmp(&b.0)));
                    match (sorted[0].3, sorted[1].3) {
                        (Some(a), Some(b)) if a != b => Some(sorted[0].0),
                        _ => None,
                    }
                })
            }
        }
    }

    /// 升级兼容：老 tasks.json 没有身份锚。启动时按 tab **当时的真实身份**补锚（谁在里面就认谁），
    /// 否则升级后所有夜间任务会因为"无锚 + tab 是 bot"集体 missed:tab-identity-changed。
    /// 补不上的（tab 只是 shell / 普通会话）留空——之后若有 bot 搬进来，(None, Some) 规则会拦住注入。
    fn backfill_task_identity(&mut self) {
        let fills: Vec<(usize, Option<String>, Option<String>)> = self
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| t.bot.is_none() && t.session.is_none())
            .map(|(i, t)| {
                let sess = self.layout.tabs.iter().find(|x| x.id == t.tab).and_then(|x| x.session.clone());
                // 与 TaskAdd 同一规则：spawn argv 声明的主人才是锚，tab 当前身份只是兜底
                // （事故形态就是任务建在了别人的 tab 上，按 tab 记锚会记成受害者）。
                let bot = t.spawn.as_deref().and_then(tasks::bot_from_spawn).or_else(|| self.tab_bot(t.tab));
                (i, bot, sess)
            })
            .filter(|(_, bot, sess)| bot.is_some() || sess.is_some())
            .collect();
        if fills.is_empty() {
            return;
        }
        let mut lines = Vec::new();
        for (i, bot, sess) in fills {
            if let Some(t) = self.tasks.get_mut(i) {
                lines.push(format!("task {}: 补身份锚 bot={bot:?}（按 tab #{} 当前身份）", t.name, t.tab));
                t.bot = bot;
                t.session = sess;
            }
        }
        for l in lines {
            self.log(&l);
        }
        self.dirty_tasks = true;
        let _ = tasks::save_tasks(&self.path, &self.tasks);
    }

    fn tick_tasks(&mut self) {
        let now = tasks::now_ms();
        // acked 条目等 done 对账；done 丢了就成僵尸——15min TTL 回收。
        self.pending.retain(|p| !p.acked || p.deadline.elapsed() < Duration::from_secs(900));
        // 离线唤醒超时：hello 迟迟不来（spawn 命令错了/pi 起不来）——pane 活着就退一次
        // (a) PTY 注入兜底，pane 也没了记 missed；两者都不暂停（下个周期再试，夜间任务的语义）。
        let spawn_expired: Vec<usize> = (0..self.tasks.len())
            .filter(|&i| self.tasks[i].spawn_wait.is_some_and(|w| w.elapsed() >= self.spawn_wait_timeout))
            .collect();
        for i in spawn_expired {
            self.tasks[i].spawn_wait = None;
            let (tab, name) = (self.tasks[i].tab, self.tasks[i].name.clone());
            let alive = matches!(self.tabs.get(&tab), Some(t) if !t.state.contains("已退出"));
            let mut r = if alive {
                let r = self.inject_pty(tab, &name);
                if r == "fired:pty" { "fired:pty-deferred".to_string() } else { r }
            } else {
                // 带 argv[0]：超时多半是命令在 shell 里没解析到（PATH 坑）。
                let a0 = self.tasks[i].spawn.as_deref().map(split_args).and_then(|v| v.first().cloned()).unwrap_or_default();
                format!("missed:spawn-timeout:{a0}")
            };
            if r.starts_with("fired") {
                self.tasks[i].last_fire_ms = Some(now);
            }
            self.tasks[i].last_result.clone_from(&r);
            self.dirty_tasks = true;
            self.dirty_layout = true;
            let evt = if r.starts_with("fired") { "task.fired" } else { "task.missed" };
            r.push_str(":spawn-wait-timeout");
            self.push_event(evt, &name, tab, 0, &r);
            self.log(&format!("task {name}: spawn 等待超时（{}ms），{evt}", self.spawn_wait_timeout.as_millis()));
        }
        // 先处理超时未回执的 hook 下发：降级走 PTY（(c) 主、(a) 降，冻结稿六）。
        if !self.pending.is_empty() {
            let expired: Vec<PendingFire> = self
                .pending
                .iter()
                .filter(|p| !p.acked && p.deadline.elapsed() >= self.fire_timeout)
                .cloned()
                .collect();
            for p in expired {
                self.pending.retain(|x| !(x.task == p.task && x.seq == p.seq));
                self.hooks.remove(&p.tab);
                let r = self.inject_pty(p.tab, &p.task);
                if let Some(t) = self.tasks.iter_mut().find(|t| t.name == p.task) {
                    t.last_result.clone_from(&r);
                    if r.starts_with("fired") {
                        t.last_fire_ms = Some(tasks::now_ms());
                    }
                    self.dirty_tasks = true;
                    self.dirty_layout = true;
                }
                let evt = if r.starts_with("fired") { "task.fired" } else { "task.skipped" };
                self.push_event(evt, &p.task, p.tab, p.seq, "hook-timeout");
                self.log(&format!("task {} hook 超时，降级 {r}", p.task));
            }
        }
        if self.tasks.iter().all(|t| t.paused || t.next_ms > now) {
            return;
        }
        let mut log_lines: Vec<String> = Vec::new();
        for i in 0..self.tasks.len() {
            if self.tasks[i].paused || self.tasks[i].next_ms > now {
                continue;
            }
            if self.tasks[i].spawn_wait.is_some() {
                continue; // 已拉起、在等 hello 补发，不重复 spawn
            }
            let (tab_id, name, message, queue, wi) = {
                let t = &self.tasks[i];
                (t.tab, t.name.clone(), t.message.clone(), t.when_idle == "queue", t.when_idle.clone())
            };
            let has_spawn = self.tasks[i].spawn.is_some();
            // 身份闸门（方案 A）：tab 里跑的不是任务的主人 → 绝不注入、绝不 spawn 进去。
            // 少了这道闸，--spawn 会把别的 bot 拉进这个 tab，新 pi 继承 PI_DOCK_PANE_ID 后
            // 用别人的 tab 号上报自己的 session，layout 里的身份就被永久改写（串门+双写）。
            let cur_bot = self.tab_bot(tab_id);
            let task_bot = self.tasks[i].bot.clone();
            if matches!(tasks::identity_verdict(task_bot.as_deref(), cur_bot.as_deref()), tasks::Identity::Mismatch) {
                match task_bot.as_deref().and_then(|b| self.find_tab_by_bot(b)) {
                    Some(new_id) if new_id != tab_id => {
                        self.tasks[i].tab = new_id;
                        self.dirty_tasks = true;
                        self.dirty_layout = true;
                        self.log(&format!(
                            "task {name}: tab #{tab_id} 现在是 {} 的，任务属于 {} → 自愈改指 tab #{new_id}",
                            cur_bot.as_deref().unwrap_or("别的 bot"),
                            task_bot.as_deref().unwrap_or("?")
                        ));
                        self.push_event("task.retargeted", &name, new_id, 0, &format!("from:{tab_id}"));
                        continue; // 不 reschedule：next_ms 仍在过去，下一轮立刻在正确的 tab 上 fire
                    }
                    _ => {
                        self.log(&format!(
                            "task {name}: tab #{tab_id} 现在是 {}，任务属于 {}，且找不到唯一的本人 tab → 本轮不注入（不暂停，下个排期再试）",
                            cur_bot.as_deref().unwrap_or("别的 bot"),
                            task_bot.as_deref().unwrap_or("未记身份的老任务")
                        ));
                        let t = &mut self.tasks[i];
                        t.last_result = "missed:tab-identity-changed".into();
                        tasks::reschedule(t, now);
                        self.dirty_tasks = true;
                        self.push_event("task.missed", &name, tab_id, 0, "tab-identity-changed");
                        log_lines.push(format!("task {name} -> tab #{tab_id}: missed:tab-identity-changed"));
                        continue;
                    }
                }
            }
            let pane_dead = matches!(self.tabs.get(&tab_id), Some(tab) if tab.state.contains("已退出"));
            let tab_gone = !self.tabs.contains_key(&tab_id) && !self.layout.tabs.iter().any(|t| t.id == tab_id);
            let (result, pause) = if (pane_dead || tab_gone) && has_spawn {
                // 离线唤醒：带 spawn 的任务不再 missed+暂停，"死了就拉起来"。
                self.wake_spawn(i)
            } else if pane_dead {
                ("missed:pane-dead".to_string(), true)
            } else if !self.tabs.contains_key(&tab_id) {
                if self.layout.tabs.iter().any(|t| t.id == tab_id) {
                    // tab 还在布局里只是没拉起（on-demand/懒加载）：本轮跳过，下轮重试；
                    // 把任务暂停掉等于误杀 lazy tab 的排期。
                    ("skipped:not-started".to_string(), false)
                } else {
                    // tab 已被删除：missed + 暂停，不塞缓冲等复活（冻结稿）。
                    ("missed:tab-gone".to_string(), true)
                }
            } else if self.hooks.contains_key(&tab_id) {
                // (c) 主通道：hook 知道 pi 真实忙闲（busy 从 before_agent_start 起算），判定在它侧。
                self.fire_seq += 1;
                let seq = self.fire_seq;
                let line = serde_json::json!({
                    "method": "pi_dock.task_fire",
                    "params": {"pane_id": format!("tab-{tab_id}"), "task": name.clone(), "seq": seq, "message": message.clone(), "fired_at": now, "when_idle": wi.clone()},
                });
                let ok = match self.hooks.get_mut(&tab_id) {
                    Some(h) => writeln!(h, "{line}").is_ok(),
                    None => false,
                };
                if ok {
                    self.pending.push(PendingFire { task: name.clone(), seq, tab: tab_id, deadline: std::time::Instant::now(), acked: false });
                    ("fired:hook-pending".to_string(), false)
                } else {
                    // 写失败 = hook 断流：摘连接，按"曾注册掉线"处理（发现 B），不往裸 shell 注垃圾。
                    self.hooks.remove(&tab_id);
                    ("missed:hook-down".to_string(), false)
                }
            } else if self.hook_seen.contains(&tab_id) {
                // 发现 B：曾注册、当前掉线（pi 退了 zsh 还活着之类）→ skip 本轮报 hook-down，
                // 不往裸 shell 注垃圾；pane 里重开 pi 会自动重连接住下一轮。
                // 带 spawn 的任务例外：shell 活着，直接把 argv 注进去把 pi 拉回来。
                if has_spawn {
                    self.wake_spawn(i)
                } else {
                    ("missed:hook-down".to_string(), false)
                }
            } else if queue || !self.busy_by_osc(tab_id) {
                (self.inject_pty(tab_id, &name), false)
            } else {
                ("skipped:busy".to_string(), false)
            };
            let t = &mut self.tasks[i];
            if result.starts_with("fired") {
                t.last_fire_ms = Some(now);
            }
            if pause {
                t.paused = true;
            }
            t.last_result.clone_from(&result);
            tasks::reschedule(t, now);
            self.dirty_tasks = true;
            self.dirty_layout = true;
            let evt = if result.starts_with("fired") {
                "task.fired"
            } else if result.starts_with("skipped") {
                "task.skipped"
            } else {
                "task.missed"
            };
            let seq = self.pending.iter().rev().find(|p| p.task == name).map(|p| p.seq).unwrap_or(0);
            self.push_event(evt, &name, tab_id, seq, &result);
            log_lines.push(format!("task {name} -> tab #{tab_id}: {result}"));
        }
        for l in log_lines {
            self.log(&l);
        }
    }

    fn busy_by_osc(&self, tab: u64) -> bool {
        self.tabs
            .get(&tab)
            .map(|t| t.state.contains("working") || t.state.contains("blocked"))
            .unwrap_or(false)
    }

    /// (a) 降级通道：PTY 注入 [dock-task 头]。返回 last_result 取值。
    fn inject_pty(&mut self, tab: u64, name: &str) -> String {
        let line = match self.tasks.iter().find(|t| t.name == name) {
            Some(t) => tasks::task_line(&t.name, &t.message),
            None => return "missed:task-gone".into(),
        };
        match self.tabs.get_mut(&tab) {
            Some(tab) => match tab.writer.write_all(line.as_bytes()) {
                Ok(()) => "fired:pty".into(),
                Err(e) => format!("missed:write({e})"),
            },
            None => "missed:not-running".into(),
        }
    }

    /// handoff 遗留的活 pane 可能进了 self.tabs 却不在 layout（幽灵 card 30 事故）：
    /// 旧 daemon 的 tabs 比 layout 多时，manifest 会把孤儿 pane 一起交过来。
    fn orphans_of(tab_ids: &[u64], layout_ids: &[u64]) -> Vec<u64> {
        tab_ids.iter().copied().filter(|id| !layout_ids.contains(id)).collect()
    }

    /// 收口 layout↔tabs 不一致（Import adopt 完 / Fresh spawn 完各调一次）：
    /// 不在 layout 的 tab 一律注销——drop PtyTab 关 master fd，孤儿 shell/pi 收 SIGHUP 退出；
    /// hooks/pending/order 一并销账。选注销不选收编：收编要给孤儿编 layout 条目，
    /// 可能把同一会话挂成第二个 tab（双写 jsonl 比幽灵卡危险得多）。
    fn reconcile_orphans(&mut self) {
        let layout_ids: Vec<u64> = self.layout.tabs.iter().map(|t| t.id).collect();
        let tab_ids: Vec<u64> = self.tabs.keys().copied().collect();
        for id in Self::orphans_of(&tab_ids, &layout_ids) {
            self.tabs.remove(&id);
            self.hooks.remove(&id);
            self.pending.retain(|p| p.tab != id);
            self.order.retain(|o| *o != id);
            self.log(&format!("reconcile: tab #{id} 不在 layout，注销孤儿 pane"));
        }
    }

    /// 离线唤醒：目标不在线时按 task.spawn 把它拉起来。
    /// shell 活着（hook-down）→ 原地注入命令行；pane 死/懒 → spawn_existing 重拉该 tab；
    /// tab 已删 → 新建。拉起后置 spawn_wait 等新 pane 的 hook_hello，hello 到达才补发
    /// 本轮消息（走 (c)）；超时在 tick 里兜底。失败 = 配置错，paused 防风暴。
    fn wake_spawn(&mut self, idx: usize) -> (String, bool) {
        let (argv, tab_id, name) = {
            let t = &self.tasks[idx];
            (t.spawn.clone().unwrap_or_default(), t.tab, t.name.clone())
        };
        let args = split_args(&argv);
        if args.is_empty() {
            return ("missed:spawn-failed(empty)".into(), true);
        }
        // 失败/超时 reason 带 argv[0]：最常见的坑是 PATH 里没有这个命令（shell 里
        // command-not-found → hook 永不到 → 超时），排查时一眼看到是哪个命令没解析到。
        let a0 = &args[0];
        let cmd = args.iter().map(|a| shell_arg(a)).collect::<Vec<_>>().join(" ") + "\n";
        let alive_shell = matches!(self.tabs.get(&tab_id), Some(t) if !t.state.contains("已退出"));
        let in_layout = self.layout.tabs.iter().any(|t| t.id == tab_id);
        let target = if alive_shell {
            Some(tab_id)
        } else if in_layout {
            let cwd = self.layout.tabs.iter().find(|t| t.id == tab_id).map(|t| t.cwd.clone()).unwrap_or_default();
            self.spawn_existing(tab_id, cwd, None).ok().map(|()| tab_id)
        } else {
            let cwd = crate::home_dir().to_string_lossy().into_owned();
            self.spawn(cwd, None, Vec::new()).ok()
        };
        let Some(id) = target else {
            self.log(&format!("task {name}: spawn 失败 [{argv}]"));
            return (format!("missed:spawn-failed:{a0}"), true);
        };
        if let Some(tab) = self.tabs.get_mut(&id) {
            let _ = tab.writer.write_all(cmd.as_bytes());
        }
        if let Some(t) = self.tasks.get_mut(idx) {
            t.tab = id;
            t.spawn_wait = Some(std::time::Instant::now());
        }
        self.dirty_tasks = true;
        self.dirty_layout = true;
        self.push_event("task.spawned", &name, id, 0, &argv);
        self.log(&format!("task {name}: 拉起 [{argv}] → tab #{id}，等 hook hello"));
        ("spawning".into(), false)
    }

    /// hook 长驻消息：hello 登记写端；ack/done 按 (task, seq) 对账（冻结稿八-2）。
    fn hook_msg(&mut self, tab: u64, method: &str, params: crate::proto::ReportParams, stream: Option<UnixStream>) {
        match method {
            "pi_dock.hook_hello" => {
                // 孤儿 pane（layout 无此 tab）的 hello 不收：不给它留推 task_fire 的口子，
                // 连接随 stream drop 关闭，对方 hook 会安静重连直到进程退。
                if !self.layout.tabs.iter().any(|t| t.id == tab) {
                    self.log(&format!("忽略非 layout tab #{tab} 的 hook hello（孤儿 pane）"));
                    return;
                }
                if let Some(s) = stream {
                    self.hooks.insert(tab, s);
                    self.hook_seen.insert(tab);
                    self.log(&format!("tab #{tab} hook 长驻连接就绪"));
                    // 离线唤醒：新 pane 的 hook 到了，把等它的任务 next_ms 置 0，
                    // 下一轮 tick 立即重 fire（走 (c) 正常通道）。
                    let mut woke = false;
                    for t in self.tasks.iter_mut() {
                        if t.tab == tab && t.spawn_wait.take().is_some() {
                            t.next_ms = 0;
                            woke = true;
                        }
                    }
                    if woke {
                        self.dirty_tasks = true;
                        self.log(&format!("tab #{tab} hello 到达，deferred 任务立即重发"));
                    }
                }
            }
            "pi_dock.task_ack" | "pi_dock.task_done" => {
                let (Some(name), Some(seq)) = (params.task.clone(), params.seq) else { return };
                if method == "pi_dock.task_done" {
                    // 发现 C：done 只认在飞 pending 的 (task,seq)；对不上就静默丢弃
                    //（daemon 重启后的陈旧 done 不该把新一轮错记成 done）。
                    let known = self.pending.iter().any(|p| p.task == name && p.seq == seq);
                    if !known {
                        self.log(&format!("忽略未知 task_done {name}|{seq}"));
                        return;
                    }
                    self.pending.retain(|p| !(p.task == name && p.seq == seq));
                    let Some(t) = self.tasks.iter_mut().find(|t| t.name == name) else { return };
                    t.last_result = "done".into();
                    self.dirty_tasks = true;
                    self.dirty_layout = true;
                    self.push_event("task.done", &name, tab, seq, "");
                    self.log(&format!("task {name} seq {seq}: done (hook)"));
                    return;
                }
                let skipped = params.state.as_deref() == Some("skipped");
                if skipped {
                    self.pending.retain(|p| !(p.task == name && p.seq == seq));
                } else if let Some(p) = self.pending.iter_mut().find(|p| p.task == name && p.seq == seq) {
                    // accepted：等 done，不再触发无回执降级；done 丢了也不会永挂（新 pending 同名同任务会被重发，旧条目靠 TTL 收）。
                    p.acked = true;
                }
                let Some(t) = self.tasks.iter_mut().find(|t| t.name == name) else { return };
                let result = if method == "pi_dock.task_done" {
                    "done".to_string()
                } else if skipped {
                    "skipped:busy:hook".to_string()
                } else {
                    "fired:hook".to_string()
                };
                t.last_result.clone_from(&result);
                self.dirty_tasks = true;
                self.dirty_layout = true;
                let evt = match result.as_str() {
                    "done" => "task.done",
                    "fired:hook" => "task.fired",
                    _ => "task.skipped",
                };
                self.push_event(evt, &name, tab, seq, &result);
                self.log(&format!("task {name} seq {seq}: {result} (hook)"));
            }
            _ => {}
        }
    }

    /// 推任务事件给匹配的订阅者；写失败只摘订阅者，绝不因一个死连接影响 tick。
    fn push_event(&mut self, event: &str, task: &str, tab: u64, seq: u64, detail: &str) {
        let msg = ServerMsg::Event {
            event: event.to_string(),
            task: task.to_string(),
            tab,
            seq,
            detail: detail.to_string(),
        };
        let text = match serde_json::to_string(&msg) {
            Ok(t) => t,
            Err(_) => return,
        };
        let mut dead: Vec<u64> = Vec::new();
        for (cid, stream, names) in self.event_clients.iter_mut() {
            if !names.is_empty() && !names.iter().any(|n| n == task) {
                continue;
            }
            if writeln!(stream, "{text}").is_err() {
                dead.push(*cid);
            }
        }
        if !dead.is_empty() {
            self.event_clients.retain(|(cid, _, _)| !dead.contains(cid));
        }
    }

    /// 侧栏第二行的任务摘要；无任务时空串（client 直接不拼）。
    fn task_summary(&self) -> String {
        let live: Vec<&Task> = self.tasks.iter().filter(|t| !t.paused).collect();
        if live.is_empty() {
            return if self.tasks.is_empty() { String::new() } else { "任务全部暂停".into() };
        }
        let next = live.iter().map(|t| t.next_ms).min().unwrap_or(0);
        format!("任务 {} · 下次 {}", live.len(), tasks::fmt_local(next))
    }

    /// 一次性 op（send / task_*）：回一行 ack 就收线，绝不注册 client。
    fn one_shot(&mut self, mut stream: UnixStream, msg: ClientMsg) {
        use serde_json::json;
        let now = tasks::now_ms();
        let ack = match msg {
            ClientMsg::Inject { tab, text } => {
                if text.chars().count() > tasks::MESSAGE_MAX * 4 {
                    json!({"op": "ack", "ok": false, "error": "text 过长"})
                } else if text.contains('\u{0}') {
                    json!({"op": "ack", "ok": false, "error": "text 含 NUL"})
                } else {
                    match self.tabs.get_mut(&tab) {
                        None => json!({"op": "ack", "ok": false, "error": format!("tab #{tab} 未在运行")}),
                        Some(t) if t.state.contains("已退出") => {
                            json!({"op": "ack", "ok": false, "error": format!("tab #{tab} 的 pane 已退出")})
                        }
                        Some(t) => match t.writer.write_all(text.as_bytes()) {
                            Ok(()) => json!({"op": "ack", "ok": true, "injected": tab}),
                            Err(e) => json!({"op": "ack", "ok": false, "error": format!("写入失败: {e}")}),
                        },
                    }
                }
            }
            ClientMsg::TaskAdd { task } => match tasks::new_task(
                &task.name,
                task.tab,
                &task.message,
                task.every_ms,
                task.at.as_deref(),
                task.on.as_deref(),
                &task.when_idle,
                task.spawn.as_deref(),
                now,
            ) {
                Err(e) => json!({"op": "ack", "ok": false, "error": e}),
                Ok(mut t) => {
                    // 身份锚（方案 A）：按目标 tab 的**真实身份**填，不信发送方——
                    // CLI 与 socket 两条入口都覆盖，老客户端发来的无锚任务也在这里补上。
                    if t.bot.is_none() && t.session.is_none() {
                        let bot = t
                            .spawn
                            .as_deref()
                            .and_then(tasks::bot_from_spawn)
                            .or_else(|| self.tab_bot(t.tab));
                        let sess = self.layout.tabs.iter().find(|x| x.id == t.tab).and_then(|x| x.session.clone());
                        t = t.with_identity(bot, sess);
                    }
                    // next_ms 以 daemon 自己算的为准：不信任发送方时钟。
                    if self.tasks.iter().any(|x| x.name == t.name) {
                        json!({"op": "ack", "ok": false, "error": format!("任务名 {} 已占用", t.name)})
                    } else if t.spawn.is_none() && !self.layout.tabs.iter().any(|x| x.id == t.tab) {
                        // 带 spawn 的任务允许 tab 已关：离线唤醒的语义就是"不在就拉起"。
                        json!({"op": "ack", "ok": false, "error": format!("tab #{} 不存在（先新建 tab）", t.tab)})
                    } else {
                        t.next_ms = now + (t.next_ms.saturating_sub(now)).max(1_000);
                        self.tasks.push(t.clone());
                        self.dirty_tasks = true;
                        self.dirty_layout = true;
                        let _ = tasks::save_tasks(&self.path, &self.tasks);
                        json!({"op": "ack", "ok": true, "tasks": self.tasks})
                    }
                }
            },
            ClientMsg::TaskRm { name } => match self.tasks.iter().position(|t| t.name == name) {
                Some(i) => {
                    self.tasks.remove(i);
                    self.pending.retain(|p| p.task != name);
                    self.dirty_tasks = true;
                    self.dirty_layout = true;
                    let _ = tasks::save_tasks(&self.path, &self.tasks);
                    json!({"op": "ack", "ok": true, "tasks": self.tasks})
                }
                None => json!({"op": "ack", "ok": false, "error": format!("没有任务 {name}")}),
            },
            ClientMsg::TaskToggle { name, paused } => match self.tasks.iter_mut().find(|t| t.name == name) {
                Some(t) => {
                    t.paused = paused;
                    if !paused {
                        tasks::reschedule(t, now);
                    }
                    self.dirty_tasks = true;
                    self.dirty_layout = true;
                    let _ = tasks::save_tasks(&self.path, &self.tasks);
                    json!({"op": "ack", "ok": true, "tasks": self.tasks})
                }
                None => json!({"op": "ack", "ok": false, "error": format!("没有任务 {name}")}),
            },
            ClientMsg::TaskList => json!({"op": "ack", "ok": true, "tasks": self.tasks}),
            _ => json!({"op": "ack", "ok": false, "error": "不是一次性 op"}),
        };
        let _ = writeln!(stream, "{ack}");
    }

    fn client_msg(&mut self, from: u64, msg: ClientMsg) {
        let view = self.view_of(from);
        match msg {
            ClientMsg::Attach { cols, rows, .. } | ClientMsg::Resize { cols, rows, .. } => {
                self.resize_view(from, cols, rows);
            }
            ClientMsg::Input { data } => {
                if let Some(id) = view {
                    self.note_activity(from, id);
                    if let Some(tab) = self.tabs.get_mut(&id) {
                        tab.state = osc::after_input(&tab.state).to_string();
                        let _ = tab.writer.write_all(data.as_bytes());
                        self.dirty_layout = true;
                    }
                }
            }
            ClientMsg::Focus { id } => {
                if !self.tabs.contains_key(&id) {
                    // 按需恢复的 tab 是“只有布局、没有进程”的：切过来才拉起。
                    let spec = self
                        .layout
                        .tabs
                        .iter()
                        .find(|t| t.id == id)
                        .map(|t| (t.cwd.clone(), t.session.clone()));
                    let Some((cwd, session)) = spec else { return };
                    if let Err(err) = self.spawn_existing(id, cwd, session) {
                        eprintln!("pi-dock: 标签 {id} 没拉起来: {err}");
                        return;
                    }
                }
                self.set_view(from, id);
            }
            ClientMsg::New { args } => {
                let cwd = self.cwd_of(view);
                if let Ok(id) = self.spawn(cwd, None, split_args(&args)) {
                    self.set_view(from, id);
                }
                self.dirty_screen = true;
            }
            ClientMsg::Close => self.close_view(from),
            ClientMsg::Rename { name } => {
                let name = name.trim().to_string();
                if let Some(id) = view {
                    if let Some(tab) = self.layout.tabs.iter_mut().find(|t| t.id == id) {
                        tab.manual_name = if name.is_empty() { None } else { Some(name.clone()) };
                        self.dirty_layout = true;
                    }
                    // 改名同步 pi 的 tab 名，两条腿：① 权威=往会话 jsonl 追加 session_info（pi.setSessionName
                    // 同款落盘形态），别的机器 update 完 daemon 就生效；② 加分=推 hook 刷运行中 pi 的
                    // 活标题（pi 核心公开 API；update 会自动带新 hook 文件，旧进程没 /reload 也只是暂不刷，
                    // 不影响①）。bot 卡剥前缀只写任务名；清除手动名不动会话名。
                    if !name.is_empty() {
                        let bot = self.tabs.get(&id).and_then(|t| bot_name(&t.summary.cwd));
                        if let Some(task) = session_rename_name(&name, bot.as_deref()) {
                            if let Some(h) = self.hooks.get_mut(&id) {
                                let line = serde_json::json!({"method": "pi_dock.rename", "params": {"name": task}});
                                if writeln!(h, "{line}").is_err() {
                                    self.hooks.remove(&id);
                                }
                            }
                            let sp = self.layout.tabs.iter().find(|t| t.id == id).and_then(|t| t.session.clone());
                            if let Some(sp) = sp.filter(|p| Path::new(p).is_file()) {
                                if append_session_info(Path::new(&sp), &task).is_some() {
                                    if let Some(tab) = self.tabs.get_mut(&id) {
                                        tab.summary.session_name = task.clone();
                                    }
                                    self.log(&format!("tab #{id} 会话名落盘: {task}"));
                                } else {
                                    self.log(&format!("tab #{id} 会话名落盘失败（jsonl 尾部不可解/不可写）"));
                                }
                            }
                        }
                    }
                }
            }
            ClientMsg::Pin { id } => {
                // toggle：菜单/快捷键两处入口都不带当前态，翻转放 daemon 侧才不会双客户端打架。
                if let Some(tab) = self.layout.tabs.iter_mut().find(|t| t.id == id) {
                    tab.pinned = !tab.pinned;
                }
                self.dirty_layout = true;
                let on = self.layout.tabs.iter().find(|t| t.id == id).map(|t| t.pinned);
                if let Some(on) = on {
                    self.log(&format!("tab #{id} 置顶={on}"));
                }
            }
            ClientMsg::Sidebar { visible, width } => {
                // 写这台屏幕自己的配置，不再动全局：单 daemon 多屏幕时一台改侧栏
                // 不该带着另一台一起变。全局字段只作为没设过时的默认值。
                let name = self.client_name(from);
                let entry = self.layout.screens.entry(name).or_default();
                entry.sidebar_visible = Some(visible);
                if width > 0 {
                    entry.sidebar_width = Some(width.clamp(16, 120));
                }
                self.dirty_layout = true;
                self.dirty_screen = true;
            }
            ClientMsg::Detach => {}
            // 已在 attach 线程里用 Ev::Handoff 处理；已注册 client 再发就忽略。
            ClientMsg::HandoffStart => {}
            ClientMsg::Stop => self.exit = true,
            // 已在 attach 线程里用 Ev::Reply 回过；已注册的 client 再发就忽略。
            // 已在 attach 线程里用 Ev::Once 回过；已注册的连接再发就忽略，不当普通消息劫持。
            ClientMsg::Inject { .. } | ClientMsg::TaskAdd { .. } | ClientMsg::TaskRm { .. } | ClientMsg::TaskToggle { .. } | ClientMsg::TaskList | ClientMsg::Events { .. } => {}
            ClientMsg::List => {}
        }
    }

    /// 只关这个客户端正在看的 tab；其他客户端若也在看，视图一并挪到下一个。
    fn close_view(&mut self, from: u64) {
        let Some(id) = self.view_of(from) else { return };
        // tab 关了，hook 长驻连接和在途 pending 都得销账，不然超时降级往死的 PTY 里写。
        self.hooks.remove(&id);
        self.pending.retain(|p| p.tab != id);
        // spawn_wait 不取消：被关的若是刚拉起的 tab，超时兜底会记 missed:spawn-timeout，
        // 下个周期再试（带 spawn 的任务语义就是"不在就拉"）。
        let next = self.order.iter().find(|x| **x != id).copied().unwrap_or(0);
        if let Some(tab) = self.tabs.remove(&id) {
            let pid = tab.pid;
            unsafe { libc::kill(pid as i32, libc::SIGHUP) };
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(400) {
                if !pty::alive(pid) {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            unsafe { libc::kill(pid as i32, libc::SIGKILL) };
        }
        self.order.retain(|x| *x != id);
        self.layout.tabs.retain(|t| t.id != id);
        self.active.remove(&id);
        for client in self.clients.iter_mut() {
            if client.view == id {
                client.view = next;
            }
        }
        self.layout.focused = next;
        if next != 0 {
            let (cols, rows) = self.client_size(from);
            self.touch_geometry(from, next, cols, rows);
        }
        self.dirty_layout = true;
        self.dirty_screen = true;
    }

    fn cwd_of(&self, view: Option<u64>) -> String {
        let id = view.or(self.order.last().copied());
        self.layout
            .tabs
            .iter()
            .find(|t| Some(t.id) == id)
            .map(|t| t.cwd.clone())
            .unwrap_or_else(|| crate::home_dir().to_string_lossy().into_owned())
    }

    fn scan(&mut self) {
        pty::reap_children();
        let now = Instant::now();
        let ids: Vec<u64> = self.order.clone();
        for id in ids {
            let due = self.tabs.get(&id).map(|t| now >= t.next_scan).unwrap_or(false);
            if !due {
                continue;
            }
            let wait = if self.any_view_is(id) { 150 } else { 800 };
            if let Some(tab) = self.tabs.get_mut(&id) {
                tab.next_scan = now + Duration::from_millis(wait);
            }
            self.discover(id);
            if self.load_summary(id) {
                self.dirty_layout = true;
            }
        }
    }

    /// hook 上报：会话路径以扩展报的为准。只接受该 tab 进程树里发来的连接。
    fn handle_report(&mut self, id: u64, params: ReportParams, peer: u32) {
        let Some(shell_pid) = self.tabs.get(&id).map(|t| t.pid) else {
            return;
        };
        if !is_descendant(peer, shell_pid) {
            return; // 不是这个 tab 的子孙进程发的，当伪造丢掉
        }
        let mut fresh = false;
        // 双写守卫的准备：活着的 tab 各自持着哪个 session（在可变借用 layout 之前取好）。
        let live_sessions: Vec<(u64, Option<String>)> = self
            .tabs
            .keys()
            .filter_map(|tid| self.layout.tabs.iter().find(|t| &t.id == tid).map(|t| (t.id, t.session.clone())))
            .collect();
        let mut refused_dup: Option<String> = None;
        if let Some(meta) = self.layout.tabs.iter_mut().find(|t| t.id == id) {
            if !seq_is_fresh(params.seq, meta.last_seq) {
                return;
            }
            meta.last_seq = params.seq.unwrap_or(meta.last_seq);
            if let Some(path) = params.agent_session_path.as_deref().filter(|p| Path::new(p).is_file()) {
                // 同一个会话文件已经被另一个**活着的** tab 持有 → 拒绝改写：两个 pane 各自
                // `pi --session` 同一 jsonl 会让树状态（leaf/branch）读改写分叉，会话历史错乱。
                // 宁可这张卡暂时不显示会话名，也不制造第二个写者。
                if live_sessions.iter().any(|(other, s)| *other != id && s.as_deref() == Some(path)) {
                    refused_dup = Some(path.to_string());
                } else if meta.session.as_deref() != Some(path) {
                    meta.session = Some(path.to_string());
                    fresh = true;
                }
            }
        }
        if let Some(path) = refused_dup {
            self.log(&format!("tab #{id} 上报的会话已被别的活 tab 持有，拒绝改写（防同会话双 pane 双写）: {path}"));
        }
        if fresh {
            self.dirty_layout = true;
        }
        if let Some(tab) = self.tabs.get_mut(&id) {
            tab.last_report = Some(Instant::now());
        }
    }

    /// 接住旧 daemon 交来的 PTY：不 spawn，用已有 fd 和导出屏幕重建 tab。
    fn adopt(&mut self, pane: PaneState, master: OwnedFd, reader: File, writer: File) {
        let id = pane.id;
        // SCM_RIGHTS 收到的 fd 不带 CLOEXEC：不补上的话，这个 daemon 之后新开的 tab
        // 会把交接来的 master 继承走，孤儿问题就跟着交接传下去。
        let _ = crate::pty::set_cloexec(master.as_raw_fd());
        let mut parser = vt100::Parser::new(pane.rows.max(1), pane.cols.max(1), 0);
        parser.process(replay_ansi(&pane.screen).as_bytes());
        let pause = Arc::new(AtomicBool::new(false));
        self.tabs.insert(
            id,
            PtyTab {
                id,
                master,
                pid: pane.pid,
                writer,
                parser,
                watch: Watch::new(),
                state: pane.state,
                cols: pane.cols,
                rows: pane.rows,
                last_report: None,
                summary: empty_summary(),
                mtime: None,
                summary_len: 0,
                next_scan: Instant::now(),
                pause: pause.clone(),
            },
        );
        if !self.order.contains(&id) {
            self.order.push(id);
        }
        start_reader(reader, pause, self.tx.clone(), id);
    }

    /// 准备交接：暂停所有读线程、开 handoff socket、把 token 和路径告诉请求者，
    /// 然后在另一个线程里阻塞等新 daemon 来领 fd。
    fn begin_handoff(&mut self, mut stream: UnixStream) -> Result<(), String> {
        let dir = self.path.parent().ok_or("layout 路径没有父目录")?.to_path_buf();
        let token = random_token()?;
        let sock = dir.join(HANDOFF_SOCK_NAME);
        let _ = fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).map_err(|e| format!("开 handoff socket: {e}"))?;
        for tab in self.tabs.values() {
            tab.pause.store(true, Ordering::SeqCst);
        }
        // 读线程最多还有一个 20ms poll 周期在途：等它停到 pause 检查上，再把队列里的
        // 事件（尤其 PTY 输出）吃进 parser，然后才导出。少这一步，交接后屏幕会缺一段。
        thread::sleep(Duration::from_millis(40));
        while let Ok(ev) = self.rx.try_recv() {
            self.on_event(ev);
        }
        let mut panes = Vec::new();
        let mut fds = Vec::new();
        for id in self.order.clone() {
            let Some(tab) = self.tabs.get(&id) else { continue };
            let (rows, cols) = tab.parser.screen().size();
            panes.push(PaneState {
                id: tab.id,
                pid: tab.pid,
                cols,
                rows,
                state: tab.state.clone(),
                screen: screen_styled(&tab.parser),
            });
            fds.push(tab.master.as_raw_fd());
        }
        let manifest = handoff::Manifest { version: handoff::VERSION, layout: self.layout.clone(), pane: self.pane, panes };
        let msg = ServerMsg::HandoffReady { sock: sock.to_string_lossy().into_owned(), token: token.clone() };
        let _ = writeln!(stream, "{}", serde_json::to_string(&msg).unwrap_or_default());
        let tx = self.tx.clone();
        thread::spawn(move || {
            let ok = handoff::export(&listener, &manifest, &fds, &token, Duration::from_secs(60)).unwrap_or(false);
            let _ = tx.send(Ev::HandoffDone(ok));
        });
        Ok(())
    }

    fn discover(&mut self, id: u64) {
        let trusted = self
            .tabs
            .get(&id)
            .and_then(|t| t.last_report)
            .is_some_and(|at| at.elapsed() < REPORT_TRUST);
        if trusted && self.layout.tabs.iter().find(|t| t.id == id).is_some_and(hook_owns_session) {
            return; // hook 活着且报了路径，不再从 /proc 猜
        }
        let Some(pid) = self.tabs.get(&id).map(|t| t.pid) else {
            return;
        };
        let Some(path) = session_of_tree(pid) else {
            return;
        };
        if let Some(meta) = self.layout.tabs.iter_mut().find(|t| t.id == id) {
            if meta.session.as_deref() != Some(path.as_str()) {
                meta.session = Some(path);
                self.dirty_layout = true;
            }
        }
    }

    fn load_summary(&mut self, id: u64) -> bool {
        let Some(path) = self.layout.tabs.iter().find(|t| t.id == id).and_then(|t| t.session.clone()) else {
            return false;
        };
        let meta = fs::metadata(&path).ok();
        let mtime = meta.as_ref().and_then(|m| m.modified().ok());
        let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let tab = self.tabs.get_mut(&id);
        let Some(tab) = tab else {
            return false;
        };
        // 文件没动就不可能凭空多出一条用户消息，所以不再因为摘要是空的就反复重读：
        // 大文件一次回看最多 4MB，每 150/800ms 重读会把磁盘打满。
        if mtime == tab.mtime && len == tab.summary_len {
            return false;
        }
        tab.mtime = mtime;
        tab.summary_len = len;
        let next = jsonl::read_summary(Path::new(&path));
        let changed = next != tab.summary;
        let name = next.session_name.clone();
        let new_bot = bot_name(&next.cwd);
        tab.summary = next;
        if !name.is_empty() {
            if let Some(meta) = self.layout.tabs.iter_mut().find(|t| t.id == id) {
                if meta.auto_title.is_empty() {
                    meta.auto_title = name;
                }
            }
        }
        // 身份纠偏（coordinator 拍板连带做）：tab 的 bot 变了而手动名还挂着旧 bot 前缀
        // （生产活标本：tab36 显示「pi-dock-dev · pi-dock开发」，实际坐的是 coordinator），
        // 就是显示名与身份脱钩 → 清掉手动名，让卡片回落到自动链（bot · 会话名），并 loud log。
        if let Some(b) = new_bot.as_deref() {
            let stale = self
                .layout
                .tabs
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.manual_name.clone())
                .filter(|m| m.split_once(" · ").is_some_and(|(prefix, _)| prefix != b));
            if let Some(manual) = stale {
                if let Some(meta) = self.layout.tabs.iter_mut().find(|t| t.id == id) {
                    meta.manual_name = None;
                }
                self.dirty_layout = true;
                self.log(&format!("tab #{id} 现在是 bot {b}，手动名「{manual}」前缀不符 → 已清除，回落自动命名"));
            }
        }
        changed
    }

    fn persist(&mut self) {
        // 落盘前把运行态抄进布局：重启时靠 last_state 决定哪几个 tab 要自动拉起，
        // 靠 last_summary 让未启动的 tab 在侧栏还认得出自己是谁。
        for meta in self.layout.tabs.iter_mut() {
            if let Some(tab) = self.tabs.get(&meta.id) {
                meta.last_state = tab.state.clone();
                if !tab.summary.last_user.is_empty() {
                    meta.last_summary = tab.summary.last_user.clone();
                }
            }
        }
        if layout::save(&self.path, &self.layout).is_ok() {
            self.dirty_layout = false;
        }
    }

    fn cards(&self) -> Vec<Card> {
        let now = SystemTime::now();
        let mut ids = self.order.clone();
        ids.sort_by(|a, b| {
            // 置顶永远排前；同组内再按活跃度（mtime 新在前）。
            let pinned = |id: u64| self.layout.tabs.iter().find(|t| t.id == id).map(|t| t.pinned).unwrap_or(false);
            let by_pin = pinned(*b).cmp(&pinned(*a));
            if by_pin != std::cmp::Ordering::Equal {
                return by_pin;
            }
            let stamp = |id: u64| self.tabs.get(&id).and_then(|tab| tab.mtime);
            match (stamp(*a), stamp(*b)) {
                (Some(a), Some(b)) => b.cmp(&a),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
        });
        ids.iter()
            .filter_map(|id| {
                let meta = self.layout.tabs.iter().find(|t| t.id == *id)?;
                let Some(tab) = self.tabs.get(id) else {
                    // 未启动的 tab 也必须出现在侧栏，否则用户切不过去。
                    // shortcut: bot 钉名只作用于已启动 tab（靠 jsonl 里的会话原始 cwd）；
                    // 未启动的只能吃上次保存的 auto_title；旧存盘可能还是 π 格式，card_name 会剥前缀重拼。
                    let name = meta
                        .manual_name
                        .clone()
                        .filter(|s| !s.is_empty())
                        .or_else(|| osc::useful_title(&meta.auto_title))
                        .or_else(|| osc::useful_title(&meta.last_summary))
                        .unwrap_or_else(|| id.to_string());
                    let summary = if meta.last_summary.is_empty() {
                        "切过来才拉起 pi".to_string()
                    } else {
                        meta.last_summary.clone()
                    };
                    return Some(Card {
                        id: *id,
                        name,
                        state: "未启动".into(),
                        model: String::new(),
                        activity: "—".into(),
                        summary,
                        memory_mb: 0,
                        bot: false,
                        pinned: meta.pinned,
                        // 未启动 tab 没有 summary.cwd 可判 bot；其持久 auto_title 通常含
                        // bot 名（新格式尾段含 bot 名），显示名匹配能兜住寻址。
                        bot_name: String::new(),
                    });
                };
                let pinned = bot_name(&tab.summary.cwd);
                let name = card_display_name(
                    &meta.manual_name,
                    &meta.auto_title,
                    &tab.summary.session_name,
                    &tab.summary.cwd,
                    &meta.cwd,
                    tab.last_report.is_some(),
                    *id,
                );
                let summary = if tab.summary.last_user.is_empty() { "新会话".into() } else { tab.summary.last_user.clone() };
                Some(Card {
                    id: *id,
                    name,
                    state: if tab.state.contains("已退出") { "dead".into() } else { tab.state.clone() },
                    model: tab.summary.model.clone(),
                    activity: jsonl::activity(tab.mtime, tab.state.contains("已退出"), now),
                    summary,
                    memory_mb: rss_of_tree(tab.pid) / 1024,
                    bot: pinned.is_some(),
                    pinned: meta.pinned,
                    bot_name: pinned.unwrap_or_default(),
                })
            })
            .collect()
    }

    fn push_layout(&mut self) {
        // 每个客户端收自己那份：focused 是它自己的视图，不是全局焦点。
        let cards = self.cards();
        for index in 0..self.clients.len() {
            let (sidebar_visible, sidebar_width) = self.screen_sidebar(&self.clients[index].name.clone());
            let msg = ServerMsg::Layout {
                cards: cards.clone(),
                sidebar_visible,
                sidebar_width,
                focused: self.clients[index].view,
                task_summary: self.task_summary(),
            };
            self.write_to_index(index, &msg);
        }
    }

    fn layout_msg(&self) -> ServerMsg {
        ServerMsg::Layout {
            cards: self.cards(),
            sidebar_visible: self.layout.sidebar_visible,
            sidebar_width: self.layout.sidebar_width,
            focused: self.layout.focused,
            task_summary: self.task_summary(),
        }
    }

    fn push_screen(&mut self) {
        for index in 0..self.clients.len() {
            let (id, cols, rows) = {
                let client = &self.clients[index];
                (client.view, client.cols, client.rows)
            };
            let Some(tab) = self.tabs.get(&id) else { continue };
            let screen = tab.parser.screen();
            // 按这个客户端的宽度重排：PTY 是观看者里最大的尺寸，窄屏幕不该被拉伸或裁掉。
            let (lines, cursor, hide_cursor, mouse) = screen::frame(&screen, cols, rows);
            let msg = ServerMsg::Screen {
                cursor,
                hide_cursor,
                mouse,
                rows: lines,
            };
            self.write_to_index(index, &msg);
        }
    }

    fn write_to_index(&mut self, index: usize, msg: &ServerMsg) {
        let Ok(line) = serde_json::to_string(msg) else {
            return;
        };
        let bytes = format!("{line}\n").into_bytes();
        let _ = self.clients[index].stream.write_all(&bytes);
    }

}

fn apply_events(tab: &mut PtyTab, events: &[Seen], layout: &mut Layout) -> bool {
    let mut dirty = false;
    for ev in events {
        match ev {
            Seen::Title(title) => {
                if let Some(meta) = layout.tabs.iter_mut().find(|t| t.id == tab.id) {
                    if let Some(clean) = merge_title(&meta.auto_title, title) {
                        meta.auto_title = clean;
                        dirty = true;
                    }
                }
            }
            Seen::Status(state) => {
                tab.state = match state {
                    StatusState::Clear => "idle".into(),
                    other => other.as_str().into(),
                };
                dirty = true;
            }
            Seen::PromptStart => {
                let next = osc::after_prompt(&tab.state).to_string();
                if next != tab.state {
                    tab.state = next;
                    dirty = true;
                }
            }
            Seen::QueryStatus => {
                let _ = tab.writer.write_all(
                    b"\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\",
                );
            }
            Seen::QueryDa1 => {
                let _ = tab.writer.write_all(b"\x1b[?1;2c");
            }
            Seen::QueryDa2 => {
                let _ = tab.writer.write_all(b"\x1b[>0;115;0c");
            }
            Seen::QueryCpr => {
                let (y, x) = tab.parser.screen().cursor_position();
                let _ = write!(tab.writer, "\x1b[{};{}R", y + 1, x + 1);
            }
        }
    }
    dirty
}

fn empty_summary() -> Summary {
    jsonl::read_summary(Path::new("/no/such/session.jsonl"))
}

fn split_args(raw: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    for ch in raw.chars() {
        match quote {
            Some(mark) if ch == mark => quote = None,
            Some(_) => current.push(ch),
            None if ch == '\'' || ch == '"' => quote = Some(ch),
            None if ch.is_whitespace() => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            None => current.push(ch),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

#[cfg(test)]
mod tests {
    use super::{append_session_info, bot_name, bot_of_session_path, card_display_name, card_name, replay_ansi, screen_styled, hook_owns_session, is_descendant, last_entry_id, merge_title, pane_id_to_tab, parent_of, peer_pid, seq_is_fresh, session_rename_name, shell_arg, shell_quote, split_args};
    use crate::proto::{ClientMsg, Inbound};

    #[test]
    fn proc_scan_yields_only_when_hook_reported_a_path() {
        let mut meta = crate::layout::Tab {
            id: 1,
            cwd: "/root".into(),
            session: None,
            manual_name: None,
            auto_title: String::new(),
            args: Vec::new(),
            last_seq: 0,
            last_state: String::new(),
            last_summary: String::new(),
            pinned: false,
        };
        assert!(!hook_owns_session(&meta)); // 还没上报：继续扫
        meta.last_seq = 100;
        assert!(!hook_owns_session(&meta)); // 只报了状态：仍继续扫
        meta.session = Some("/tmp/a.jsonl".into());
        assert!(hook_owns_session(&meta)); // 报了路径：扫描让位
    }

    #[test]
    fn parses_hook_reports() {
        // 真实 payload 形状，由 ~/.pi/agent/extensions/herdr-agent-state.ts 发出
        let line = r#"{"method":"pi_dock.report_session","params":{"pane_id":"tab-7","seq":1700000000001001,"reason":"resume","agent_session_path":"/root/.pi/agent/sessions/--root--/x.jsonl"}}"#;
        let inbound: Inbound = serde_json::from_str(line).unwrap();
        match inbound {
            Inbound::Report(r) => {
                assert_eq!(r.method, "pi_dock.report_session");
                assert_eq!(r.params.pane_id, "tab-7");
                assert_eq!(pane_id_to_tab(&r.params.pane_id), Some(7));
                assert_eq!(r.params.seq, Some(1700000000001001));
                assert!(r.params.agent_session_path.as_deref().unwrap().ends_with("x.jsonl"));
            }
            other => panic!("hook 上报被当成 client 消息: {other:?}"),
        }
        let no_path = r#"{"method":"pi_dock.report_session","params":{"pane_id":"tab-3","seq":42}}"#;
        match serde_json::from_str::<Inbound>(no_path).unwrap() {
            Inbound::Report(r) => assert!(r.params.agent_session_path.is_none()),
            _ => panic!("没路径的上报解析失败"),
        }
    }

    #[test]
    fn command_line_title_never_overwrites_a_real_one() {
        // 回归：daemon 重启后 pi 启动瞬间的标题是命令行，曾经把十个 tab 的标题全刷成
        // "pi --session "，而 last_seq 的 gate 又拦住了之后的真实标题。
        assert_eq!(merge_title("安装 pi-dock 替代 herdr", "pi --session /root/a.jsonl"), None);
        assert_eq!(merge_title("", "pi --session /root/a.jsonl"), None);
        assert_eq!(merge_title("", "⠸ 安装 pi-dock 替代 herdr").as_deref(), Some("安装 pi-dock 替代 herdr"));
        assert_eq!(merge_title("安装 pi-dock 替代 herdr", "⠼ 安装 pi-dock 替代 herdr"), None, "spinner 帧不该写盘");
        assert_eq!(merge_title("旧名", "⠹ 新名").as_deref(), Some("新名"));
    }

    #[test]
    fn append_session_info_matches_pi_entry_shape() {
        let dir = std::env::temp_dir().join(format!("pi-dock-sinfo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("s.jsonl");
        std::fs::write(&f, "{\"type\":\"session_info\",\"id\":\"aaaa1111\",\"parentId\":null,\"name\":\"旧名\"}\n").unwrap();
        append_session_info(&f, " 新\n名 ").unwrap();
        let all = std::fs::read_to_string(&f).unwrap();
        let lines: Vec<&str> = all.lines().collect();
        assert_eq!(lines.len(), 2);
        let v: serde_json::Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(v["type"], "session_info");
        assert_eq!(v["parentId"], "aaaa1111", "父要接在末尾条目后");
        assert_eq!(v["name"], "新 名", "换行洗掉+trim");
        assert_eq!(v["id"].as_str().unwrap().len(), 8, "pi 同款 8 位 id");
        assert!(v["timestamp"].as_str().unwrap().ends_with('Z'));
        // 尾行是半截垃圾：跳过它接上一条有效 id
        std::fs::write(&f, "{\"type\":\"x\",\"id\":\"bbbb2222\"}\n{\"broken\":").unwrap();
        assert_eq!(last_entry_id(&f).as_deref(), Some("bbbb2222"));
        append_session_info(&f, "n").unwrap();
        let all2 = std::fs::read_to_string(&f).unwrap();
        let v2: serde_json::Value = serde_json::from_str(all2.lines().last().unwrap()).unwrap();
        assert_eq!(v2["parentId"], "bbbb2222", "半截尾行被隔离成独立坏行，新行自成一行");
        // 空名不写
        let before = std::fs::read_to_string(&f).unwrap();
        assert!(append_session_info(&f, "  ").is_none());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), before);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn handoff_screen_export_roundtrips() {
        // 交接的画面导出必须逐格可重建：cell() 参数写反（按列读当行写）会让新 daemon
        // 重建成一屏碎片——用户报的"handoff 后乱码"就是这个。
        let mut p = vt100::Parser::new(6, 24, 0);
        p.process(b"\r\n\xe4\xb8\xad\xe6\x96\x87\xe8\xa1\xa8\xe6\xa0\xbc\r\n");
        p.process("┌──┬──┐
│甲│乙│
".as_bytes());
        let lines = screen_styled(&p);
        assert!(lines.iter().any(|l| l.contains("中文表格")), "导出应保留原行文本: {lines:?}");
        assert!(lines.iter().any(|l| l.contains("│甲│乙│")), "表格线要成行: {lines:?}");
        let mut q = vt100::Parser::new(6, 24, 0);
        q.process(replay_ansi(&lines).as_bytes());
        assert_eq!(screen_styled(&q), lines, "重建后逐格一致（含宽字符）");
    }

    #[test]
    fn handoff_export_keeps_colors_and_attrs() {
        // 交接后满屏变白字就是这个回归：导出只带文字、丢了 fg/bg/bold。
        let mut p = vt100::Parser::new(4, 24, 0);
        p.process(b"\x1b[31m\xe7\xba\xa2\xe8\x89\xb2\x1b[0m \x1b[1m\xe7\xb2\x97\x1b[0m\r\n");
        p.process(b"\x1b[38;2;137;180;250mtrue\x1b[0m \x1b[44m\xe5\xba\x95\xe8\x89\xb2\x1b[0m\r\n");
        let lines = screen_styled(&p);
        // 基础色走短码（Idx(1) -> 31），逐格比对才是真断言
        assert!(lines[0].contains("[0;31m红色"), "导出要带前景色 SGR: {:?}", lines[0]);
        assert!(lines[1].contains("38;2;137;180;250"), "真彩色要原样带走: {:?}", lines[1]);
        let mut q = vt100::Parser::new(4, 24, 0);
        q.process(replay_ansi(&lines).as_bytes());
        // 逐格比对文字与样式
        let (rows, cols) = p.screen().size();
        let cell_at = |s: &vt100::Screen, r: u16, c: u16| {
            let cell = s.cell(r, c).unwrap();
            (cell.contents(), cell.fgcolor(), cell.bgcolor(), cell.bold())
        };
        for r in 0..rows {
            for c in 0..cols {
                assert_eq!(cell_at(p.screen(), r, c), cell_at(q.screen(), r, c), "格 ({r},{c}) 样式/文字不一致");
            }
        }
        // 行尾空白不带样式（导出体积与折行风险）
        assert!(!lines[0].ends_with(' '), "尾部空格要裁掉");
    }

    #[test]
    fn bot_of_session_path_decodes_pi_session_dirs() {
        assert_eq!(
            bot_of_session_path("/root/.pi/agent/sessions/--root-.pi-agent-bots-coordinator--/2026-12-15T19-20-04-646Z_01a27b25.jsonl").as_deref(),
            Some("coordinator")
        );
        assert_eq!(bot_of_session_path("/root/.pi/agent/sessions/--root--/x.jsonl"), None, "普通会话不是 bot");
        assert_eq!(bot_of_session_path("relative/x.jsonl"), None);
    }

    #[test]
    fn session_rename_strips_locked_bot_prefix() {
        // bot 卡：manual 存的是「bot · 任务」，pi 会话名只要任务部分
        assert_eq!(session_rename_name("xops · X 引流", Some("xops")).as_deref(), Some("X 引流"));
        // 裸旧名（没有前缀）：整段当任务名推过去
        assert_eq!(session_rename_name("test", Some("xops")).as_deref(), Some("test"));
        // 名字只剩 bot 名：不回推（推空名会把 pi-tab-title 洗掉，不如不动）
        assert_eq!(session_rename_name("xops", Some("xops")), None);
        // 普通卡：全名即任务名
        assert_eq!(session_rename_name(" 千岛定价 ", None).as_deref(), Some("千岛定价"));
        assert_eq!(session_rename_name("", None), None);
    }

    #[test]
    fn bot_name_is_fallback_in_display_chain() {
        // bot_name 解析规则不变。
        assert_eq!(bot_name("/root/.pi/agent/bots/pi-dock-dev").as_deref(), Some("pi-dock-dev"));
        assert_eq!(bot_name("/x/y/bots/n/").as_deref(), Some("n"), "尾斜杠不影响");
        assert_eq!(bot_name("/root/.pi/agent/bots").as_deref(), None, "bots 目录本身不是 bot");
        let bots_cwd = "/root/.pi/agent/bots/pibot-dev";
        // 格式再修（用户 2026-12-16 拍板，覆盖 9c80253 尾段方案）：bot 卡前缀形态「bot · 任务」，
        // 侧栏宽度截尾时先保 bot 名。
        assert_eq!(
            card_display_name(&None, "", "重写 herdr 会话坞", bots_cwd, "/root", true, 23),
            "pibot-dev · 重写 herdr 会话坞",
            "bot 卡前缀形态"
        );
        // 布局 cwd 空 → 退会话 cwd，bot 判定不变。
        assert_eq!(
            card_display_name(&None, "", "重写 herdr", bots_cwd, "", true, 23),
            "pibot-dev · 重写 herdr"
        );
        // OSC 透传遇 9c80253 存盘旧形态「任务 - bot」→ 转前缀，防双拼。
        assert_eq!(
            card_display_name(&None, "X 日更运营 - xops", "", "/root/.pi/agent/bots/xops", "/root", false, 29),
            "xops · X 日更运营",
            "盘上旧尾段形态要能转新前缀形态"
        );
        // OSC 透传遇旧 π 形态「π - X - bot」→ 同样转前缀。
        assert_eq!(
            card_display_name(&None, "π - X 日更 - xops", "", "/root/.pi/agent/bots/xops", "/root", false, 29),
            "xops · X 日更",
            "π 旧形态剥前缀剥尾段再拼"
        );
        // 无会话名、标题就是 π - bot → 只显 bot 名，不拼「bot · bot」。
        assert_eq!(
            card_display_name(&None, "π - pibot-dev", "", bots_cwd, "/root", false, 23),
            "pibot-dev"
        );
        // 无会话名无标题 → bot 名兜底。
        assert_eq!(card_display_name(&None, "", "", bots_cwd, bots_cwd, false, 23), "pibot-dev");
        // manual_name 仍最高。
        assert_eq!(card_display_name(&Some("我的名字".into()), "", "会话名", bots_cwd, bots_cwd, true, 23), "我的名字");
        // 什么都没有 → id。
        assert_eq!(card_display_name(&None, "", "", "/root", "/root", false, 7), "7");
        // 普通卡在家目录（本机 HOME=/root）省略尾段。
        assert_eq!(card_display_name(&None, "", "千岛", "/root", "/root", true, 1), "千岛");
        // 普通卡在非家目录留目录名尾段。
        assert_eq!(card_display_name(&None, "", "千岛", "/data/proj", "/data/proj", true, 1), "千岛 - proj");
    }

    #[test]
    fn card_name_tail_uses_bot_home_or_dir() {
        // 普通卡尾段形态（用户 2026-12-16 拍板）：家目录省略 / 目录名；bot 卡已改前缀形态。
        assert_eq!(card_name("⠸ 安装 pi-dock", "重写 herdr", "/root", Some("xops"), true).as_deref(), Some("xops · 重写 herdr"), "bot 卡前缀形态");
        assert_eq!(card_name("", "千岛", "/root", None, true).as_deref(), Some("千岛"), "家目录普通卡省略尾段");
        assert_eq!(card_name("", "千岛", "/root/proj/x/", None, true).as_deref(), Some("千岛 - x"), "尾斜杠不影响 basename");
        // 无会话名 → 退回 OSC 标题，家目录不拼尾段。
        assert_eq!(card_name("⠸ 安装 pi-dock", "", "/root", None, true).as_deref(), Some("安装 pi-dock"));
        // OSC 透传路径：「π - 」开头的标题剥前缀（连旧尾段）再拼新尾段。
        assert_eq!(card_name("π - 千岛 - root", "千岛", "/root", None, false).as_deref(), Some("千岛"));
        assert_eq!(card_name("π - 重写 herdr - xops", "", "/root", Some("xops"), false).as_deref(), Some("xops · 重写 herdr"), "旧 π 形态 bot 尾段转前缀");
        assert_eq!(card_name("⠸ 安装 pi-dock", "重写 herdr", "/root", None, false).as_deref(), Some("安装 pi-dock"));
        // 非 hook 但 auto_title 是裸名兜底（== 会话名）→ 两条路径收敛同形态。
        assert_eq!(card_name("重写 herdr", "重写 herdr", "/data/proj", None, false).as_deref(), Some("重写 herdr - proj"));
        // spinner 帧不拼进名字（useful_title 先剥）。
        assert_eq!(card_name("", "⠸ 重写 herdr", "/root", None, true).as_deref(), Some("重写 herdr"));
        // shell 自设标题（与会话名不同、非 π 格式）不被误拼。
        assert_eq!(card_name("vim notes.md", "重写 herdr", "/root", None, false).as_deref(), Some("vim notes.md"));
        // cwd 为空 → 只留任务名。
        assert_eq!(card_name("", "千岛", "", None, true).as_deref(), Some("千岛"));
        // 9c80253 存盘旧形态「任务 - bot」（非 π）也转前缀，防双拼。
        assert_eq!(card_name("X 日更运营 - xops", "", "/root", Some("xops"), false).as_deref(), Some("xops · X 日更运营"));
    }

    #[test]
    fn orphans_of_finds_tabs_missing_from_layout() {
        // 幽灵 card 30 事故的回归钉：tabs 有、layout 无 = 孤儿，reconcile 该注销。
        assert_eq!(super::World::orphans_of(&[1, 30, 2], &[1, 2]), vec![30]);
        assert_eq!(super::World::orphans_of(&[1, 2], &[1, 2, 3]), Vec::<u64>::new(), "layout 多不算孤儿");
        assert_eq!(super::World::orphans_of(&[], &[1]), Vec::<u64>::new());
    }

    #[test]
    fn peer_pid_and_process_tree_checks_work() {
        let me = std::process::id();
        let dad = parent_of(me).expect("读不到自己的父进程");
        assert!(is_descendant(me, me));
        assert!(is_descendant(me, dad));
        assert!(!is_descendant(me, u32::MAX));
        assert!(!is_descendant(0, dad), "拿不到对端 pid 时当伪造丢");
        let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
        assert_eq!(peer_pid(&a), Some(me));
    }

    #[test]
    fn client_messages_still_parse() {
        match serde_json::from_str::<Inbound>("{\"op\":\"attach\",\"cols\":120,\"rows\":40}").unwrap() {
            Inbound::Op(ClientMsg::Attach { cols, rows, view }) => {
                assert_eq!((cols, rows), (120, 40));
                // 旧 client 不发 view：必须能解析并落到空串（daemon 会当成 default）。
                assert_eq!(view, "");
            }
            _ => panic!("client 消息被当成 hook 上报"),
        }
    }

    #[test]
    fn stale_report_seq_is_dropped() {
        assert!(!seq_is_fresh(Some(10), 10));
        assert!(!seq_is_fresh(Some(9), 10));
        assert!(seq_is_fresh(Some(11), 10));
        assert!(seq_is_fresh(None, 10));
    }

    #[test]
    fn resume_command_avoids_quoting_a_plain_path() {
        assert_eq!(shell_arg("pi"), "pi");
        assert_eq!(shell_arg("/root/.pi/agent/sessions/--root--/a.jsonl"), "/root/.pi/agent/sessions/--root--/a.jsonl");
        assert_eq!(shell_arg("/tmp/a b.jsonl"), "'/tmp/a b.jsonl'");
    }

    #[test]
    fn quotes_session_path() {
        assert_eq!(shell_quote("/tmp/a b.jsonl"), "'/tmp/a b.jsonl'");
    }

    #[test]
    fn splits_ssh_target() {
        assert_eq!(split_args("--ssh 170-container:/data/jax"), vec!["--ssh", "170-container:/data/jax"]);
        assert_eq!(split_args("--ssh '170 container:/data/jax'"), vec!["--ssh", "170 container:/data/jax"]);
    }
}

/// 只接受清洗后有效的标题，且真变了才写。pi 启动瞬间的标题是它自己的命令行，
/// 不能当会话名存下来；spinner 每帧都变，比较清洗后的值才不会反复写盘。
fn merge_title(current: &str, incoming: &str) -> Option<String> {
    let clean = osc::useful_title(incoming)?;
    if clean == current {
        None
    } else {
        Some(clean)
    }
}

/// 剥掉旧 pi 终端标题 / 旧存盘标题的 π 格式前缀；OSC 透传路径先剥再拼（用户 2026-12-16 定调：
/// 侧栏靠 🤖 徽标/state 区分身份，π 前缀纯浪费宽度）。
fn strip_pi_prefix(p: &str) -> &str {
    p.strip_prefix("π - ")
        .or_else(|| p.strip_prefix("π-"))
        .or_else(|| p.strip_prefix("pi - "))
        .unwrap_or(p)
}

/// 家目录判定：普通 pi 卡在家目录省略尾段。HOME 运行时取；取不到当非家目录（退目录名尾段）。
fn is_home_dir(cwd: &str) -> bool {
    match std::env::var("HOME") {
        Ok(h) => !h.is_empty() && h.trim_end_matches('/') == cwd.trim_end_matches('/'),
        Err(_) => false,
    }
}

/// 卡片名（用户 2026-12-16 格式修订定调）：bot 卡 =「<任务名> - <bot名>」；普通 pi 卡在家目录 =
/// 「<任务名>」，其他目录 =「<任务名> - <目录名>」。hook 报过会话时 jsonl 会话名比 OSC 标题靠谱
/// （标题带 spinner）；OSC 透传路径遇到「π - 」开头的标题先剥前缀（连同旧尾段）再拼；
/// shell 自设标题（与会话名不同、非 π 格式）原样透传不拼尾段。spinner 帧在 useful_title 里已剥。
fn card_name(auto_title: &str, session_name: &str, cwd: &str, bot: Option<&str>, from_hook: bool) -> Option<String> {
    let title = osc::useful_title(auto_title);
    let named = osc::useful_title(session_name);
    let pick = if from_hook { named.clone().or(title) } else { title.or(named.clone()) };
    pick.map(|p| {
        let prefixed = p.starts_with("π - ") || p.starts_with("π-") || p.starts_with("pi - ");
        // shell 自设标题（非 π、与会话名不同）原样透传——仅限普通卡；
        // bot 卡一律走下面的前缀形态，否则盘上旧形态（"任务 - bot"）永远转不过来。
        if bot.is_none() && !from_hook && !prefixed && named.as_deref() != Some(p.as_str()) {
            return p;
        }
        // 任务名提取：剥 π 前缀，再剥旧尾段（" - <bot>" / " - <目录>"，含 9c80253 存盘的"任务 - bot"）防双拼。
        let bare = if prefixed { strip_pi_prefix(&p) } else { p.as_str() };
        let task = match bare.rsplit_once(" - ") {
            Some((n, t)) if Some(t) == bot || Some(t) == cwd_basename(cwd).as_deref() => n.to_string(),
            _ => bare.to_string(),
        };
        match bot {
            // 用户拍板：bot 卡前缀形态「bot · 任务」，侧栏截断先保 bot 名；无任务名只显 bot 名。
            Some(b) => {
                if task.is_empty() || task == b {
                    b.to_string()
                } else {
                    format!("{b} · {task}")
                }
            }
            // 普通卡维持 9c80253：家目录省略尾段，其他目录留目录名。
            None => match cwd_basename(cwd).filter(|_| !is_home_dir(cwd)) {
                Some(d) => format!("{task} - {d}"),
                None => task,
            },
        }
    })
}

/// cwd 的最后一段目录名（pi 终端标题里的 cwdBasename 同款）；根 "/" 或空串不给。
fn cwd_basename(cwd: &str) -> Option<String> {
    let base = cwd.trim_end_matches('/').rsplit('/').next()?;
    (!base.is_empty()).then(|| base.to_string())
}

/// 卡片显示名优先级链：manual_name > 新格式标题（会话名/OSC，沿用 card_name）>
/// bot_name 仅作无会话名时兜底 > id。bot 布尔字段与 🤖 徽标独立看 bot_name，不受显示名影响。
fn card_display_name(
    manual_name: &Option<String>,
    auto_title: &str,
    session_name: &str,
    summary_cwd: &str,
    layout_cwd: &str,
    from_hook: bool,
    id: u64,
) -> String {
    // cwd 取**tab 的**（布局记录的 pane 起始目录，用户截图定调 - root）；
    // 布局没有才退会话 cwd（pi 标题同款来源）。
    let name_cwd = if layout_cwd.is_empty() { summary_cwd } else { layout_cwd };
    let bot = bot_name(summary_cwd);
    manual_name
        .clone()
        .filter(|s| !s.is_empty())
        .or_else(|| card_name(auto_title, session_name, name_cwd, bot.as_deref(), from_hook))
        .or_else(|| bot)
        .unwrap_or_else(|| id.to_string())
}

/// 从会话文件路径反解 bot 名：pi 把 cwd 编码成 sessions 目录名（`/`→`-`，首尾补 `-`），
/// bot 会话形如 `…/sessions/--root-.pi-agent-bots-coordinator--/xxx.jsonl`。
/// shortcut: 只认「-bots- 与结尾 -- 之间」这一段；bot 名里若自带 "-bots-" 会解错，
/// 而 bot 名规则是小写字母数字-_，实际不可能，升级方向是读 jsonl 的 cwd 行。
fn bot_of_session_path(path: &str) -> Option<String> {
    let dir = Path::new(path).parent()?.file_name()?.to_string_lossy();
    let rest = dir.rsplit_once("-bots-")?.1;
    let name = rest.strip_suffix("--").unwrap_or(rest);
    (!name.is_empty()).then(|| name.to_string())
}

/// bot 会话的原始 cwd 是 ~/.pi/agent/bots/<name>（pi 把 bot 目录当工作目录）。卡片名
/// 钉成 bot 名，主题名再晚也不挤掉它；pi-dock 里手动改名仍优先。
/// shortcut: 只按「倒数第二段目录叫 bots」的约定识别，agent 目录若自定义到别处要连这里一起改。
fn bot_name(cwd: &str) -> Option<String> {
    let (parent, name) = cwd.trim_end_matches('/').rsplit_once('/')?;
    (parent.rsplit_once('/').map_or(parent, |(_, last)| last) == "bots").then(|| name.to_string())
}

/// 往会话 jsonl 追加一行 session_info，和 pi.setSessionName 落盘的同款形态——通用盘上同步：
/// 不依赖 pane 里 hook 的版本、不需要 /reload，重开后的 pi、/resume 列表、手机会话列表立刻
/// 看到新名；运行中 pi 的活标题由 hook 推送另行刷新（两边同值幂等，顺序无关）。
/// shortcut: 取不到末尾条目 id 就不写（防孤条目断父链把名字藏进死分支）；要硬同步上文件锁。
fn append_session_info(path: &Path, name: &str) -> Option<()> {
    let name = name.replace(['\r', '\n'], " ").trim().to_string();
    if name.is_empty() {
        return None;
    }
    let parent = last_entry_id(path)?;
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let secs = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::gmtime_r(&secs, &mut tm) };
    let id = format!("{:08x}", ((ms as u64) ^ ((std::process::id() as u64) << 32)) & 0xffff_ffff);
    let line = serde_json::json!({
        "type": "session_info",
        "id": id,
        "parentId": parent,
        "timestamp": format!("{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec, ms % 1000),
        "name": name,
    });
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut f = fs::OpenOptions::new().read(true).append(true).open(path).ok()?;
    // pi 半截写（文件末尾没换行）时直接追加会把两行 JSON 粘成双废——先补行尾。
    if f.seek(SeekFrom::End(-1)).is_ok() {
        let mut last = [0u8; 1];
        if f.read(&mut last).unwrap_or(0) == 1 && last[0] != b'\n' {
            f.write_all(b"\n").ok()?;
        }
    }
    f.write_all(format!("{line}\n").as_bytes()).ok()?;
    Some(())
}

/// 文件尾部找最后一条能解析出 id 的行（半截尾行解析失败自然跳过）。
fn last_entry_id(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = fs::File::open(path).ok()?;
    let len = f.metadata().ok()?.len();
    f.seek(SeekFrom::Start(len.saturating_sub(65536))).ok()?;
    let mut tail = Vec::new();
    f.read_to_end(&mut tail).ok()?;
    for line in tail.split(|b| *b == b'\n').rev() {
        if line.len() < 12 {
            continue;
        }
        if let Ok(v) = serde_json::from_slice::<serde_json::Value>(line) {
            if let Some(id) = v.get("id").and_then(|i| i.as_str()) {
                return Some(id.to_string());
            }
        }
    }
    None
}

/// pi-dock 改名同步给 pi 会话名（/tabname 那侧）时推什么：bot 卡剥掉锁定的
/// 「bot · 」前缀只给任务名（pi-tab-title 约定，否则 π 链会拼回双前缀）；普通卡给全名。
/// 剥完为空（名字只剩 bot 名）则不回推，返回 None。
fn session_rename_name(name: &str, bot: Option<&str>) -> Option<String> {
    let task = match bot {
        Some(b) => name.strip_prefix(&format!("{b} · ")).unwrap_or(name),
        None => name,
    }
    .trim()
    .to_string();
    if task.is_empty() || Some(task.as_str()) == bot.map(|b| b as &str) {
        return None;
    }
    Some(task)
}

fn peer_pid(stream: &UnixStream) -> Option<u32> {
    let mut cred: libc::ucred = unsafe { std::mem::zeroed() };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut _ as *mut libc::c_void,
            &mut len,
        )
    };
    (rc == 0 && cred.pid > 0).then_some(cred.pid as u32)
}

fn parent_of(pid: u32) -> Option<u32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    // comm 可以含空格和括号，取最后一个 ')' 之后的字段。
    let rest = stat.rsplit_once(')')?.1;
    rest.split_whitespace().nth(1).and_then(|p| p.parse().ok())
}

/// pid 是否长在 root 的子树里（hook 跑在 pane 的 pi 进程里，必然是 shell 的子孙）。
fn is_descendant(pid: u32, root: u32) -> bool {
    let mut cur = pid;
    for _ in 0..32 {
        if cur == root {
            return true;
        }
        if cur <= 1 {
            return false;
        }
        match parent_of(cur) {
            Some(dad) => cur = dad,
            None => return false,
        }
    }
    false
}

/// hook 报过会话路径才让 /proc 扫描下岗。只报状态不报路径时（新会话在第一条消息
/// 前还没落盘 session 文件）必须继续扫，否则新 tab 会比没有 hook 时更差。
fn hook_owns_session(meta: &crate::layout::Tab) -> bool {
    meta.last_seq > 0 && meta.session.is_some()
}

/// hook 回传的 pane_id 是我们注入的 `tab-<id>`。
fn pane_id_to_tab(pane_id: &str) -> Option<u64> {
    pane_id.strip_prefix("tab-")?.parse::<u64>().ok()
}

/// hook 的 seq 是 Date.now()*1000 起递增；小的就是过期/乱序，丢。不带 seq 当新鲜。
fn seq_is_fresh(seq: Option<u64>, last: u64) -> bool {
    match seq {
        Some(s) if s != 0 => s > last,
        _ => true,
    }
}

/// 这个 tab 的进程树 RSS 合计（KB）。侧栏用它告诉你哪个 tab 在吃内存。
fn rss_of_tree(pid: u32) -> u64 {
    let mut stack = vec![pid];
    let mut total = 0u64;
    let mut guard = 0usize;
    while let Some(p) = stack.pop() {
        guard += 1;
        if guard > 64 {
            break; // 防住意外的深树
        }
        total += rss_of_pid(p);
        if let Ok(text) = fs::read_to_string(format!("/proc/{p}/task/{p}/children")) {
            for child in text.split_whitespace().filter_map(|x| x.parse::<u32>().ok()) {
                stack.push(child);
            }
        }
    }
    total
}

fn rss_of_pid(pid: u32) -> u64 {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return 0;
    };
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            return rest.trim().trim_end_matches("kB").trim().parse().unwrap_or(0);
        }
    }
    0
}

/// PTY 读线程。交接时靠 pause 标志停读，避免两边瓜分输出。
/// 必须用带超时的 poll 而不是直接阻塞 read()：pause 是在 read() 之外检查的，线程一旦
/// 已经卡在 read() 里，置 pause 也拦不住它偷走一批字节——而那批字节在导出之后才入队，
/// manifest 里没有，交接完屏幕就少一段（tests/handoff_live.rs 的"缺号"即此）。
fn start_reader(mut reader: File, pause: Arc<AtomicBool>, tx: Sender<Ev>, id: u64) {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let raw = reader.as_raw_fd();
        loop {
            while pause.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(10));
            }
            let mut pfd = libc::pollfd { fd: raw, events: libc::POLLIN, revents: 0 };
            let rc = unsafe { libc::poll(&mut pfd, 1, 20) };
            if rc < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                let _ = tx.send(Ev::PtyEof(id));
                break;
            }
            // 超时/无关事件都要回到 pause 检查，绝不能顺手阻塞在 read() 上。
            if rc == 0 || pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR) == 0 {
                continue;
            }
            match reader.read(&mut buf) {
                Ok(0) => {
                    let _ = tx.send(Ev::PtyEof(id));
                    break;
                }
                Ok(n) => {
                    if tx.send(Ev::Pty(id, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
                Err(_) => {
                    let _ = tx.send(Ev::PtyEof(id));
                    break;
                }
            }
        }
    });
}

/// 导出屏幕纯文本。vt100::Parser 的状态不可序列化，只能文本重建，代价是丢颜色。
/// 交接导出：每行按样式分段带上 SGR，新 daemon replay 之后颜色/粗体/下划线/反显都在。
/// 早先只导 `contents()`（纯文字），交接完整个屏幕变成默认白字（用户报）。
/// 走格子的方式与 screen::row_runs 一致：宽字符续格跳过，空格子补一个空格。
fn screen_styled(parser: &vt100::Parser) -> Vec<String> {
    let screen = parser.screen();
    let (rows, cols) = screen.size();
    (0..rows)
        .map(|row| {
            // (SGR, 文本) 分段收集：行尾的空白段直接丢掉（带色空格不可见，留着还会撑折行）。
            let mut pieces: Vec<(String, String)> = Vec::new();
            let mut col = 0;
            while col < cols {
                match screen.cell(row, col) {
                    Some(cell) if cell.is_wide_continuation() => col += 1,
                    Some(cell) => {
                        let text = {
                            let t = cell.contents();
                            if t.is_empty() {
                                " ".to_string()
                            } else {
                                t
                            }
                        };
                        let width = if cell.is_wide() {
                            2
                        } else {
                            unicode_width::UnicodeWidthStr::width(text.as_str()).max(1) as u16
                        };
                        // 相邻同样式合并成一段：否则每格一条 SGR，导出体积翻十几倍。
                        let sgr = sgr_of(&cell, text.trim().is_empty());
                        match pieces.last_mut() {
                            Some(last) if last.0 == sgr => last.1.push_str(&text),
                            _ => pieces.push((sgr, text)),
                        }
                        col += width;
                    }
                    None => {
                        match pieces.last_mut() {
                            Some(last) if last.0.is_empty() => last.1.push(' '),
                            _ => pieces.push((String::new(), " ".into())),
                        }
                        col += 1;
                    }
                }
            }
            while pieces.last().is_some_and(|(_, t)| t.trim().is_empty()) {
                pieces.pop();
            }
            let mut line = String::new();
            let mut active = false;
            for (sgr, text) in pieces {
                if sgr.is_empty() {
                    // 无样式段必须显式 reset，否则空格子会继承上一段的颜色（逐格比对抓到过）。
                    if active {
                        line.push_str("\x1b[0m");
                        active = false;
                    }
                } else {
                    line.push_str(&sgr);
                    active = true;
                }
                line.push_str(&text);
            }
            if active {
                line.push_str("\x1b[0m");
            }
            line
        })
        .collect()
}

/// 一个格子的样式 → SGR 前缀（默认色/无属性时返回空串）。
/// 两个省字节的讲究，因为 manifest 是逐字节读的（见 handoff.rs 的 read_line 注释），
/// 导出体积直接决定交接窗口长短：
/// - 空白格只带背景色：前景色/粗体/下划线在空格上不可见，TUI 里这类填充格最多；
/// - 16 基础色走 30/90 系短码，不用 38;5;N 长码。
fn sgr_of(cell: &vt100::Cell, blank: bool) -> String {
    let color = |c: vt100::Color, base: u8, bright: u8| match c {
        vt100::Color::Default => None,
        vt100::Color::Idx(i) if i < 8 => Some(format!("{}", base + i)),
        vt100::Color::Idx(i) if i < 16 => Some(format!("{}", bright + i - 8)),
        vt100::Color::Idx(i) => Some(format!("{base};5;{i}")),
        vt100::Color::Rgb(r, g, b) => Some(format!("{};2;{r};{g};{b}", base + 8)),
    };
    let mut parts: Vec<String> = Vec::new();
    if !blank {
        parts.extend(color(cell.fgcolor(), 30, 90));
    }
    parts.extend(color(cell.bgcolor(), 40, 100));
    if !blank {
        if cell.bold() {
            parts.push("1".into());
        }
        if cell.underline() {
            parts.push("4".into());
        }
        if cell.inverse() {
            parts.push("7".into());
        }
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("\x1b[0;{}m", parts.join(";"))
    }
}

fn replay_ansi(lines: &[String]) -> String {
    let mut out = String::from("\x1b[2J\x1b[H");
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            out.push_str("\r\n");
        }
        out.push_str(line);
    }
    out
}

fn random_token() -> Result<String, String> {
    let file = File::open("/dev/urandom").map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(file);
    let mut buf = [0u8; 16];
    reader.read_exact(&mut buf).map_err(|e| e.to_string())?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn shell_quote(value: &str) -> String {
    let mut out = String::from("'");
    for ch in value.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// 恢复命令是 type 进 shell 的，绝对路径加引号在不同 shell 里行为不一致（herdr 为此
/// 强制要求裸命令名），所以安分字符不加引号。
fn shell_arg(value: &str) -> String {
    let plain = !value.is_empty()
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-' | ':' | '+' | '@' | '='));
    if plain {
        value.to_string()
    } else {
        shell_quote(value)
    }
}

fn user_shell() -> String {
    if let Some(shell) = std::env::var_os("SHELL") {
        let path = PathBuf::from(&shell);
        if path.is_file() {
            return path.to_string_lossy().into_owned();
        }
    }
    for candidate in ["/bin/zsh", "/bin/bash", "/bin/sh"] {
        if Path::new(candidate).is_file() {
            return candidate.to_string();
        }
    }
    "sh".into()
}

fn pi_bin() -> String {
    if let Some(bin) = std::env::var_os("PI_DOCK_PI") {
        return bin.to_string_lossy().into_owned();
    }
    // 优先裸命令名，PATH 里找不到才退回绝对路径。
    let in_path = std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join("pi").is_file()))
        .unwrap_or(false);
    if in_path {
        return "pi".into();
    }
    // 有些安装方式不把 pi 放进 PATH（pi 自己装在 ~/.pi/agent/bin）。
    let under_home = crate::home_dir().join(".pi/agent/bin/pi");
    if under_home.is_file() {
        under_home.to_string_lossy().into_owned()
    } else {
        "pi".into()
    }
}

fn session_of_tree(pid: u32) -> Option<String> {
    if let Some(path) = session_of_pid(pid) {
        return Some(path);
    }
    let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).ok()?;
    for child in children.split_whitespace() {
        let Ok(child) = child.parse::<u32>() else { continue };
        if let Some(path) = session_of_tree(child) {
            return Some(path);
        }
    }
    None
}

fn session_of_pid(pid: u32) -> Option<String> {
    let dir = PathBuf::from(format!("/proc/{pid}/fd"));
    let entries = fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let text = target.to_string_lossy();
        if text.contains("/.pi/agent/sessions/") && text.ends_with(".jsonl") {
            return Some(target.to_string_lossy().into_owned());
        }
        if text.contains("/.pi/agent/traces/") && text.ends_with("events.jsonl") {
            if let Some(path) = session_from_trace_file(Path::new(target.as_os_str())) {
                return Some(path);
            }
        }
    }
    None
}

fn session_from_trace_file(path: &Path) -> Option<String> {
    let file = File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    if reader.read_line(&mut line).ok()? == 0 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(&line).ok()?;
    let session = value.get("sessionFile").and_then(|v| v.as_str())?;
    if session.contains("/.pi/agent/sessions/") && session.ends_with(".jsonl") {
        Some(session.to_string())
    } else {
        None
    }
}

pub fn ensure_server(dir: &Path) -> Result<(), String> {
    let bin = std::env::current_exe().map_err(|e| e.to_string())?;
    ensure_server_at(dir, &bin)
}

/// bin 要由调用方给明确路径。`pi-dock update` 换掉自身二进制后，current_exe() 会返回
/// `… (deleted)`，拿它 exec 根本起不了 daemon。
pub fn ensure_server_at(dir: &Path, bin: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let sock = dir.join(SOCK_NAME);
    if sock.exists() && UnixStream::connect(&sock).is_ok() {
        return Ok(());
    }
    // setsid before exec so closing the UI terminal does not SIGHUP the daemon.
    // --fork + 等 setsid 退出：daemon 成为 init 的孩子。少了这步 daemon 就是 client 的
    // 直接子进程，而界面 client 长命又不 wait —— 交接后旧 daemon 挂成僵尸（state=Z）
    // 赖在进程表里（本机实测过：每次 handoff 多一个 Z）。
    let mut cmd = Command::new("setsid");
    cmd.arg("--fork").arg(bin).arg("--server").env("PI_DOCK_DIR", dir);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let status = cmd.status().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(format!("setsid 起 daemon 失败: {status}"));
    }
    for _ in 0..50 {
        if UnixStream::connect(&sock).is_ok() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(40));
    }
    Err("daemon 没有起来".into())
}

pub fn sock_path(dir: &Path) -> PathBuf {
    dir.join(SOCK_NAME)
}
