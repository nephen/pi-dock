use crate::jsonl::{self, Summary};
use crate::layout::{self, Layout};
use crate::osc::{self, Seen, StatusState, Watch};
use crate::proto::{Card, ClientMsg, ScreenRow, ServerMsg};
use crate::screen;
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

const SOCK_NAME: &str = "pi-dock.sock";
const LOCK_NAME: &str = "pi-dock.lock";
const LAYOUT_NAME: &str = "layout.json";

enum Ev {
    Msg(ClientMsg),
    Pty(u64, Vec<u8>),
    PtyEof(u64),
}

struct PtyTab {
    id: u64,
    master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
    writer: Box<dyn Write + Send>,
    parser: vt100::Parser,
    watch: Watch,
    state: String,
    summary: Summary,
    mtime: Option<SystemTime>,
    summary_len: u64,
    next_scan: Instant,
}

struct World {
    layout: Layout,
    path: PathBuf,
    tabs: HashMap<u64, PtyTab>,
    order: Vec<u64>,
    clients: Vec<UnixStream>,
    pane: (u16, u16),
    tx: Sender<Ev>,
    rx: Receiver<Ev>,
    dirty_layout: bool,
    dirty_screen: bool,
    exit: bool,
}

pub fn run_server(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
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

    let sock_path = dir.join(SOCK_NAME);
    let _ = fs::remove_file(&sock_path);
    let listener = UnixListener::bind(&sock_path).map_err(|e| e.to_string())?;
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;

    let stop = Arc::new(AtomicBool::new(false));
    {
        let flag = stop.clone();
        let _ = ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst));
    }

    let (tx, rx) = mpsc::channel();
    let path = dir.join(LAYOUT_NAME);
    let mut world = World {
        layout: layout::load(&path),
        path,
        tabs: HashMap::new(),
        order: Vec::new(),
        clients: Vec::new(),
        pane: (100, 40),
        tx,
        rx,
        dirty_layout: false,
        dirty_screen: false,
        exit: false,
    };
    let specs: Vec<_> = world
        .layout
        .tabs
        .iter()
        .map(|t| (t.id, t.cwd.clone(), t.session.clone()))
        .collect();
    if specs.is_empty() {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/root"));
        world.spawn(cwd.to_string_lossy().into_owned(), None, Vec::new())?;
    } else {
        for (id, cwd, session) in specs {
            if let Err(err) = world.spawn_existing(id, cwd, session) {
                eprintln!("pi-dock: 标签 {id} 没拉起来: {err}");
            }
        }
    }

    while !stop.load(Ordering::SeqCst) {
        if let Ok((stream, _)) = listener.accept() {
            world.attach(stream);
        }
        while let Ok(ev) = world.rx.try_recv() {
            world.on_event(ev);
        }
        world.scan();
        if world.exit {
            break;
        }
        if world.dirty_layout {
            world.persist();
            world.push_layout();
        }
        if world.dirty_screen {
            world.dirty_screen = false;
            world.push_screen();
        }
        thread::sleep(Duration::from_millis(15));
    }
    world.persist();
    let _ = fs::remove_file(&sock_path);
    Ok(())
}

impl World {
    fn attach(&mut self, stream: UnixStream) {
        let Ok(read) = stream.try_clone() else {
            return;
        };
        let tx = self.tx.clone();
        thread::spawn(move || {
            let mut lines = BufReader::new(read);
            let mut line = String::new();
            loop {
                line.clear();
                match lines.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(msg) = serde_json::from_str::<ClientMsg>(line.trim_end()) {
                            if tx.send(Ev::Msg(msg)).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        });
        self.clients.push(stream);
        self.dirty_layout = true;
        self.dirty_screen = true;
    }

    fn spawn(&mut self, cwd: String, session: Option<String>, args: Vec<String>) -> Result<(), String> {
        let id = self.layout.alloc(cwd.clone(), session.clone());
        if let Some(tab) = self.layout.tabs.iter_mut().find(|t| t.id == id) {
            tab.args = args;
        }
        self.spawn_existing(id, cwd, session)?;
        self.dirty_layout = true;
        Ok(())
    }

    fn spawn_existing(&mut self, id: u64, cwd: String, session: Option<String>) -> Result<(), String> {
        let pty = native_pty_system();
        let (cols, rows) = self.pane;
        let pair = pty
            .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
            .map_err(|e| e.to_string())?;
        let mut cmd = CommandBuilder::new(user_shell());
        if Path::new(&cwd).is_dir() {
            cmd.cwd(&cwd);
        }
        cmd.env("PI_PROGRAM_STATUS", "1");
        cmd.env("TERM", "xterm-256color");
        let child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
        drop(pair.slave);
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let mut writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        if let Some(path) = session.as_deref().filter(|path| Path::new(path).is_file()) {
            let line = format!("{} --session {}\n", shell_quote(&pi_bin()), shell_quote(path));
            let _ = writer.write_all(line.as_bytes());
        }
        let tx = self.tx.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            loop {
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
        self.tabs.insert(
            id,
            PtyTab {
                id,
                master: pair.master,
                child,
                writer,
                parser: vt100::Parser::new(rows, cols, 0),
                watch: Watch::new(),
                state: "idle".into(),
                summary: empty_summary(),
                mtime: None,
                summary_len: 0,
                next_scan: Instant::now(),
            },
        );
        if !self.order.contains(&id) {
            self.order.push(id);
        }
        Ok(())
    }

    fn on_event(&mut self, ev: Ev) {
        match ev {
            Ev::Msg(msg) => self.handle(msg),
            Ev::Pty(id, bytes) => {
                if let Some(tab) = self.tabs.get_mut(&id) {
                    let events = tab.watch.feed(&bytes);
                    tab.parser.process(&bytes);
                    if apply_events(tab, &events, &mut self.layout) {
                        self.dirty_layout = true;
                    }
                    if self.focused() == Some(id) {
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

    fn handle(&mut self, msg: ClientMsg) {
        match msg {
            ClientMsg::Attach { cols, rows } | ClientMsg::Resize { cols, rows } => {
                self.pane = (cols.max(1), rows.max(1));
                if let Some(id) = self.focused() {
                    self.resize_one(id);
                }
                self.dirty_screen = true;
            }
            ClientMsg::Input { data } => {
                if let Some(id) = self.focused() {
                    if let Some(tab) = self.tabs.get_mut(&id) {
                        tab.state = osc::after_input(&tab.state).to_string();
                        let _ = tab.writer.write_all(data.as_bytes());
                        self.dirty_layout = true;
                    }
                }
            }
            ClientMsg::Focus { id } => {
                if self.tabs.contains_key(&id) {
                    self.layout.focused = id;
                    self.resize_one(id);
                    self.dirty_layout = true;
                    self.dirty_screen = true;
                }
            }
            ClientMsg::New { args } => {
                let cwd = self.focused_cwd();
                let _ = self.spawn(cwd, None, split_args(&args));
                self.dirty_screen = true;
            }
            ClientMsg::Close => self.close_focused(),
            ClientMsg::Rename { name } => {
                let name = name.trim().to_string();
                if let Some(id) = self.focused() {
                    if let Some(tab) = self.layout.tabs.iter_mut().find(|t| t.id == id) {
                        tab.manual_name = if name.is_empty() { None } else { Some(name) };
                        self.dirty_layout = true;
                    }
                }
            }
            ClientMsg::Sidebar { visible, width } => {
                self.layout.sidebar_visible = visible;
                if width > 0 {
                    self.layout.sidebar_width = width.clamp(16, 120);
                }
                self.dirty_layout = true;
            }
            ClientMsg::Detach => {}
            ClientMsg::Stop => self.exit = true,
        }
    }

    fn focused(&self) -> Option<u64> {
        if self.tabs.contains_key(&self.layout.focused) {
            Some(self.layout.focused)
        } else {
            self.order.last().copied()
        }
    }

    fn focused_cwd(&self) -> String {
        let id = self.focused();
        self.layout
            .tabs
            .iter()
            .find(|t| Some(t.id) == id)
            .map(|t| t.cwd.clone())
            .unwrap_or_else(|| "/root".into())
    }

    fn resize_one(&mut self, id: u64) {
        let (cols, rows) = self.pane;
        let Some(tab) = self.tabs.get_mut(&id) else {
            return;
        };
        let (cur_rows, cur_cols) = tab.parser.screen().size();
        if cur_rows == rows && cur_cols == cols {
            return;
        }
        let _ = tab.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        tab.parser.set_size(rows, cols);
    }

    fn close_focused(&mut self) {
        let Some(id) = self.focused() else {
            return;
        };
        if let Some(mut tab) = self.tabs.remove(&id) {
            if let Some(pid) = tab.child.process_id() {
                unsafe { libc::kill(pid as i32, libc::SIGHUP) };
            }
            let start = Instant::now();
            while start.elapsed() < Duration::from_millis(400) {
                if matches!(tab.child.try_wait(), Ok(Some(_))) {
                    break;
                }
                thread::sleep(Duration::from_millis(40));
            }
            let _ = tab.child.kill();
        }
        self.order.retain(|x| *x != id);
        self.layout.tabs.retain(|t| t.id != id);
        self.layout.focused = self.order.last().copied().unwrap_or(0);
        self.dirty_layout = true;
        self.dirty_screen = true;
    }

    fn scan(&mut self) {
        let now = Instant::now();
        let ids: Vec<u64> = self.order.clone();
        for id in ids {
            let due = self.tabs.get(&id).map(|t| now >= t.next_scan).unwrap_or(false);
            if !due {
                continue;
            }
            let wait = if self.focused() == Some(id) { 150 } else { 800 };
            if let Some(tab) = self.tabs.get_mut(&id) {
                tab.next_scan = now + Duration::from_millis(wait);
            }
            self.discover(id);
            if self.load_summary(id) {
                self.dirty_layout = true;
            }
        }
    }

    fn discover(&mut self, id: u64) {
        let Some(pid) = self.tabs.get(&id).and_then(|t| t.child.process_id()) else {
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
        tab.summary = next;
        if !name.is_empty() {
            if let Some(meta) = self.layout.tabs.iter_mut().find(|t| t.id == id) {
                if meta.auto_title.is_empty() {
                    meta.auto_title = name;
                }
            }
        }
        changed
    }

    fn persist(&mut self) {
        if layout::save(&self.path, &self.layout).is_ok() {
            self.dirty_layout = false;
        }
    }

    fn cards(&self) -> Vec<Card> {
        let now = SystemTime::now();
        let mut ids = self.order.clone();
        ids.sort_by(|a, b| {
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
                let tab = self.tabs.get(id)?;
                let meta = self.layout.tabs.iter().find(|t| t.id == *id)?;
                let name = meta
                    .manual_name
                    .clone()
                    .filter(|s| !s.is_empty())
                    .or_else(|| osc::useful_title(&meta.auto_title))
                    .or_else(|| osc::useful_title(&tab.summary.session_name))
                    .unwrap_or_else(|| id.to_string());
                let summary = if tab.summary.last_user.is_empty() { "新会话".into() } else { tab.summary.last_user.clone() };
                Some(Card {
                    id: *id,
                    name,
                    state: if tab.state.contains("已退出") { "dead".into() } else { tab.state.clone() },
                    model: tab.summary.model.clone(),
                    activity: jsonl::activity(tab.mtime, tab.state.contains("已退出"), now),
                    summary,
                })
            })
            .collect()
    }

    fn push_layout(&mut self) {
        self.send(&ServerMsg::Layout {
            cards: self.cards(),
            sidebar_visible: self.layout.sidebar_visible,
            sidebar_width: self.layout.sidebar_width,
            focused: self.focused().unwrap_or(0),
        });
    }

    fn push_screen(&mut self) {
        let Some(id) = self.focused() else {
            return;
        };
        let Some(tab) = self.tabs.get(&id) else {
            return;
        };
        let screen = tab.parser.screen();
        let (rows, cols) = screen.size();
        let lines = (0..rows).map(|row| ScreenRow::Runs(screen::row_runs(screen, row, cols))).collect();
        let (y, x) = screen.cursor_position();
        self.send(&ServerMsg::Screen {
            cursor: [x, y],
            hide_cursor: screen.hide_cursor(),
            mouse: screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None,
            rows: lines,
        });
    }

    fn send(&mut self, msg: &ServerMsg) {
        let Ok(mut line) = serde_json::to_string(msg) else {
            return;
        };
        line.push('\n');
        let bytes = line.into_bytes();
        let mut dead = Vec::new();
        for (i, stream) in self.clients.iter_mut().enumerate() {
            if stream.write_all(&bytes).is_err() {
                dead.push(i);
            }
        }
        for i in dead.into_iter().rev() {
            self.clients.remove(i);
        }
    }
}

fn apply_events(tab: &mut PtyTab, events: &[Seen], layout: &mut Layout) -> bool {
    let mut dirty = false;
    for ev in events {
        match ev {
            Seen::Title(title) => {
                if let Some(meta) = layout.tabs.iter_mut().find(|t| t.id == tab.id) {
                    if meta.auto_title != *title {
                        meta.auto_title = title.clone();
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
    use super::{shell_quote, split_args};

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
    std::env::var("PI_DOCK_PI").unwrap_or_else(|_| {
        if Path::new("/root/.pi/agent/bin/pi").exists() {
            "/root/.pi/agent/bin/pi".into()
        } else {
            "pi".into()
        }
    })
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
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let sock = dir.join(SOCK_NAME);
    if sock.exists() && UnixStream::connect(&sock).is_ok() {
        return Ok(());
    }
    let bin = std::env::current_exe().map_err(|e| e.to_string())?;
    // setsid before exec so closing the UI terminal does not SIGHUP the daemon.
    let mut cmd = Command::new("setsid");
    cmd.arg(bin).arg("--server").env("PI_DOCK_DIR", dir);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    cmd.spawn().map_err(|e| e.to_string())?;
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
