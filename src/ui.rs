use base64::Engine;

use crate::proto::{Card, ClientMsg, Paint, ScreenRow, ServerMsg};
use crossterm::event::{KeyModifiers, MouseButton, MouseEventKind};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::Terminal;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::time::Duration;

struct View {
    cards: Vec<Card>,
    /// 侧栏第二行末尾的任务摘要（"任务 2 · 下次 09:00"），无任务时空串。
    task_summary: String,
    /// daemon 那一头的连接断了（读到 EOF 或真报错）。主循环每拍都查。
    daemon_gone: bool,
    sidebar_visible: bool,
    sidebar_width: u16,
    focused: u64,
    rows: Vec<Vec<Paint>>,
    help: bool,
    cursor: [u16; 2],
    hide_cursor: bool,
    mouse: bool,
    scroll: u16,
    side: u16,
    ready: bool,
    raw: Vec<u8>,
    prefix: bool,
    dragging: bool,
    selecting: Option<((u16, u16), (u16, u16), bool)>,
    /// 按下的位置。到底算点击还是拖动，要等松手才知道，所以按下时不先交给程序。
    pending_click: Option<(u16, u16)>,
    /// 上一次"按下但没拖动"的位置和时间，用来认双击（crossterm 不给 click_count）。
    last_click: Option<(u16, u16, std::time::Instant)>,
    /// 鼠标全权交给 pane 里的程序（pi 自己拖选文本时用 prefix+m 切）。
    mouse_passthrough: bool,
    /// 复制反馈是成功还是失败，决定 toast 的边框颜色。
    status_ok: bool,
    selection: Option<(u16, u16, u16, u16)>,
    /// 选区文本快照：高亮锚在屏幕坐标上，pane 内容一滚动就错位——
    /// 新帧到达时重抽选区文本比对，变了就清高亮（用户反馈：滚动后高亮盖错字）。
    selection_text: String,
    /// 启动后台查版结果：有新版时侧栏底部提示行内容（如 v0.1.2.44）。
    update_hint: Option<String>,
    /// 复制结果的提示，几秒后自动消失。
    status: String,
    status_at: Option<std::time::Instant>,
    renaming: bool,
    rename_buf: Vec<u8>,
    /// 光标在 rename_buf 里的字节偏移（永远落在字符边界）。方向键/Home/End 移动它，
    /// 输入/删除都发生在这里（用户：按方向键直接退出、光标盖在字上没法中段插入）。
    rename_pos: usize,
    /// bot 卡改名的锁定前缀（bot 名）：只改 bot 后面的任务名，bot 身份不被改名抹掉。
    /// 非 bot 卡恒空。daemon 的 bot_name/🤖 徽标字段本就独立于显示名，这里只是把前缀
    /// 写回 manual_name，保住侧栏「bot · 任务」形态。
    rename_prefix: String,
    menu: Option<(u64, u16, u16, u16)>,
    menu_hover: u8,
    /// 关闭会话的二次确认弹窗目标 tab（None=没开）。关 tab 不可逆（SIGHUP 杀进程），
    /// 误触菜单"关闭"/prefix+x 直接执行太危险（用户报）。
    close_confirm: Option<u64>,
    /// 任务面板（Ctrl+b t / 点摘要行）：看/删/暂停/建，编辑=删重建。
    task_panel: bool,
    tasks: Vec<crate::tasks::Task>,
    task_sel: usize,
    /// 新建向导步骤：0 无，1 目标，2 名字，3 日程，4 消息。
    task_wiz: u8,
    task_buf: Vec<u8>,
    task_target: u64,
    task_name: String,
    task_at: Option<String>,
    /// 向导第 3 步解析出的选中日（"w1,3,5"/"m1,15"），配 task_at 用；None=每天。
    task_on: Option<String>,
    task_every: Option<u64>,
    task_err: String,
    /// Enter/重复点选中行展开：消息全文与完整字段。
    task_detail: bool,
    /// 删除二次确认：d 第一次只亮提示，再按 d 才真删，其它键取消。
    /// 没确认前误触 d 就把唯一任务删了（真实事故：用户 2026-12-15 丢了 mp-stock-check）。
    task_confirm_del: bool,
}

impl View {
    fn new() -> Self {
        Self {
            cards: Vec::new(),
            task_summary: String::new(),
            daemon_gone: false,
            sidebar_visible: true,
            sidebar_width: 32,
            focused: 0,
            rows: Vec::new(),
            cursor: [0, 0],
            hide_cursor: false,
            mouse: false,
            scroll: 0,
            side: 0,
            ready: false,
            help: false,
            raw: Vec::new(),
            prefix: false,
            dragging: false,
            selecting: None,
            pending_click: None,
            last_click: None,
            mouse_passthrough: false,
            status_ok: true,
            selection: None,
            selection_text: String::new(),
            update_hint: None,
            status: String::new(),
            status_at: None,
            renaming: false,
            rename_buf: Vec::new(),
            rename_pos: 0,
            rename_prefix: String::new(),
            menu: None,
            menu_hover: 0,
            close_confirm: None,
            task_panel: false,
            tasks: Vec::new(),
            task_sel: 0,
            task_wiz: 0,
            task_buf: Vec::new(),
            task_target: 0,
            task_name: String::new(),
            task_at: None,
            task_on: None,
            task_every: None,
            task_err: String::new(),
            task_detail: false,
            task_confirm_del: false,
        }
    }
}

/// daemon 没了的人话提示。以前这里直接冒 `Broken pipe (os error 32)`，
/// 用户看不出是谁干的、下一步该做什么。
const DAEMON_GONE: &str =
    "daemon 已退出，pane 里的会话都跟着断了（多半是别的进程跑了 `pi-dock stop`，或 update 没走 --handoff）；直接再跑一次 `pi-dock` 重开。";

/// client 有没有接管过终端（raw mode + 备用屏 + 鼠标上报）。
static TOOK_OVER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 关掉 raw mode、退出备用屏、关鼠标上报与括号粘贴。
/// 出错 / panic 退出也必须跑一次：否则 shell 会继承这些模式——鼠标事件被当成命令执行
/// （`zsh: command not found: 120`），屏幕还停在最后一帧。
/// 幂等：只有接管过终端才真正写转义序列，`swap` 保证只跑一次。
pub fn teardown() {
    if !TOOK_OVER.swap(false, std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    disable_raw_mode().ok();
    let mut out = std::io::stdout();
    let _ = write!(out, "\x1b[?1003l\x1b[?2004l\x1b[?1006l\x1b[?1002l\x1b[?1000l\x1b[?1049l\x1b[?25h");
    let _ = out.flush();
}

pub fn run(mut sock: std::os::unix::net::UnixStream, screen: String) -> Result<(), String> {
    // daemon 被 `pi-dock stop` 掉时 send() 会 EPIPE 直接冒出去，走不到末尾的 teardown。
    std::panic::set_hook(Box::new(|info| {
        teardown();
        eprintln!("pi-dock: panic: {info}");
    }));
    sock.set_nonblocking(true).map_err(|e| e.to_string())?;
    enable_raw_mode().map_err(|e| e.to_string())?;
    let mut stdout = std::io::stdout();
    execute!(stdout, EnterAlternateScreen).map_err(|e| e.to_string())?;
    // 1000/1002/1006 report clicks and drags. 1003 is any-event tracking and hides the pointer.
    write!(stdout, "\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?1003l\x1b[?2004h").map_err(|e| e.to_string())?;
    stdout.flush().map_err(|e| e.to_string())?;
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut term = Terminal::new(backend).map_err(|e| e.to_string())?;
    TOOK_OVER.store(true, std::sync::atomic::Ordering::SeqCst);
    let mut view = View::new();
    // 启动查新版：后台线程，缓存优先（TTL 6h），网络失败静默——离线/墙都不吵用户。
    let (utx, urx) = std::sync::mpsc::channel::<String>();
    {
        let dir = crate::dock_dir();
        std::thread::spawn(move || {
            let current = env!("CARGO_PKG_VERSION");
            let now = crate::tasks::now_ms();
            if let Some((at, latest)) = crate::update::read_check_cache(&dir) {
                if crate::update::check_cache_fresh(at, now) {
                    if crate::update::version_newer(&latest, current) {
                        let _ = utx.send(latest);
                    }
                    return;
                }
            }
            if let Ok(tag) = crate::update::latest_tag() {
                crate::update::write_check_cache(&dir, &tag);
                if crate::update::version_newer(&tag, current) {
                    let _ = utx.send(tag);
                }
            }
        });
    }
    // 第一条消息就要用 pane 宽度（扣掉侧栏）并带上屏幕名。
    // 之前先发 attach（终端全宽）再发 resize，PTY 会在同一帧里被撑大又缩回。
    let screen_name = screen;
    {
        let size = term.size().unwrap_or(ratatui::layout::Size { width: 80, height: 24 });
        send(&mut sock, &ClientMsg::Resize {
            cols: pane_cols(size.width, view.sidebar_visible, view.sidebar_width),
            rows: size.height,
            view: screen_name.clone(),
        })?;
    }
    let ready_at = std::time::Instant::now();
    while !view.ready && ready_at.elapsed() < Duration::from_millis(500) {
        read_sock(&mut sock, &mut view);
        if !view.ready {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // The first size report is often the outer terminal's default, not the real window.
    for delay in [0, 80, 200] {
        if delay > 0 {
            std::thread::sleep(Duration::from_millis(delay));
        }
        let _ = term.autoresize();
        send_resize(&mut sock, &term, &view)?;
    }

    let mut quit = false;
    let mut pending = Vec::new();
    let mut size = (0u16, 0u16);
    let mut stall = 0u8;
    set_nonblocking(std::io::stdin().as_raw_fd());
    while !quit {
        read_sock(&mut sock, &mut view);
        if let Ok(tag) = urx.try_recv() {
            view.update_hint = Some(tag);
        }
        if view.daemon_gone {
            view.daemon_gone = false;
            match reopen() {
                Some(new) => {
                    sock = new;
                    view.raw.clear();
                    view.ready = false;
                    let size = term.size().unwrap_or(ratatui::layout::Size { width: 80, height: 24 });
                    send(&mut sock, &ClientMsg::Resize {
                        cols: pane_cols(size.width, view.sidebar_visible, view.sidebar_width),
                        rows: size.height,
                        view: screen_name.clone(),
                    })?;
                }
                None => {
                    // 重连不上 = daemon 真没了。先在屏上画一句话让人看到，再干净退出。
                    view.status = "daemon 已退出，会话中断".into();
                    view.status_at = Some(std::time::Instant::now());
                    term.draw(|f| draw(f, &mut view)).ok();
                    let _ = term.backend_mut().flush();
                    std::thread::sleep(Duration::from_millis(900));
                    teardown();
                    return Err(DAEMON_GONE.into());
                }
            }
        }
        term.draw(|f| draw(f, &mut view)).ok();
        // draw 里永远报了光标位置（给 IME 当 caret）；pane 程序要隐藏时这里补 Hide，
        // 本地输入态（向导/改名）保持可见。顺序：先 Hide 再写鼠标序列一起 flush。
        if view.hide_cursor && view.task_wiz == 0 && !view.renaming {
            use crossterm::cursor::Hide;
            use crossterm::QueueableCommand;
            let _ = term.backend_mut().queue(Hide);
        }
        // 注意：这里绝不能稳态写 ?1003l——部分终端会把模式关闭当「退掉鼠标上报」处理，
        // 每帧一条 = 全盘鼠标死（用户实测：卡片点不动、pane 滚不动）。菜单关闭的
        // any-motion 残留不在这里治，靠改名/向导态的 ESC 断包守卫兜住输入。hover 用
        // 1002 的按钮拖拽上报也能刷，不依赖 1003。
        let motion = if view.menu.is_some() { "\x1b[?1003h" } else { "" };
        let _ = write!(term.backend_mut(), "\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?2004h{motion}");
        let _ = term.backend_mut().flush();
        let now = term_size();
        if now != size && now.0 > 0 {
            size = now;
            send(&mut sock, &ClientMsg::Resize { cols: pane_cols(size.0, view.sidebar_visible, view.sidebar_width), rows: size.1, view: String::new() })?;
        }
        let mut buf = [0u8; 1024];
        let before = pending.len();
        match std::io::stdin().read(&mut buf) {
            Ok(0) => quit = true,
            Ok(n) => pending.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(_) => quit = true,
        }
        stall = if pending.len() == before { stall.saturating_add(1) } else { 0 };
        quit |= take_input(&mut sock, &mut term, &mut view, &mut pending, stall)?;
        std::thread::sleep(Duration::from_millis(15));
    }
    send(&mut sock, &ClientMsg::Detach).ok();
    teardown();
    let _ = term;
    Ok(())
}

fn on_mouse(
    sock: &mut std::os::unix::net::UnixStream,
    term: &mut Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    view: &mut View,
    m: crossterm::event::MouseEvent,
) -> Result<(), String> {
                    let cols = term.size().map(|s| s.width).unwrap_or(0);
                    let side = drawn_sidebar(view.sidebar_visible, view.sidebar_width, cols);
                    let on_split = side > 0 && m.column + 1 == side;
                    let on_sidebar = side > 0 && m.column < side.saturating_sub(1);
                    if on_sidebar {
                        view.selecting = None;
                        view.selection = None;
                    }
                    if view.menu.is_some() {
                        if let Some((_, x, y, width)) = view.menu {
                            if let Some((_, item)) = menu_hit(0, x, y, width, m.column, m.row) {
                                view.menu_hover = item;
                            }
                        }
                    }
                    if view.menu.is_some() && matches!(m.kind, MouseEventKind::Down(MouseButton::Left)) {
                        let hit = view.menu.and_then(|(id, x, y, width)| menu_hit(id, x, y, width, m.column, m.row));
                        view.menu = None;
                        if let Some((id, item)) = hit {
                            send(sock, &ClientMsg::Focus { id })?;
                            match item {
                                0 => {
                                    begin_rename(view, id);
                                }
                                1 => {
                                    send(sock, &ClientMsg::Pin { id })?;
                                }
                                _ => {
                                    view.close_confirm = Some(id);
                                }
                            }
                            return Ok(());
                        }
                    }
                    // 任务面板开着时优先吃面板内点击：行=选中，同行再点=切详情，面板外=关闭；
                    // 不这样会漏到背后的卡片，一点就误切 tab。
                    if view.task_panel && matches!(m.kind, MouseEventKind::Down(_)) {
                        let (cols, rows) = term.size().map(|s| (s.width, s.height)).unwrap_or((80, 24));
                        let rect = task_panel_rect(cols, rows, view);
                        let inside = m.column >= rect.x && m.column < rect.x + rect.width && m.row >= rect.y && m.row < rect.y + rect.height;
                        if !inside {
                            view.task_panel = false;
                            view.task_detail = false;
                            view.task_confirm_del = false;
                            view.task_wiz = 0;
                        } else if m.row > rect.y {
                            let idx = (m.row - rect.y - 1) as usize;
                            if idx < view.tasks.len() {
                                if view.task_sel == idx {
                                    view.task_detail = !view.task_detail;
                                } else {
                                    view.task_sel = idx;
                                }
                                view.task_confirm_del = false;
                            }
                        }
                        return Ok(());
                    }
                    match m.kind {
                        MouseEventKind::Down(MouseButton::Right) if on_sidebar => {
                            if let Some(card) = card_at(view, m.row) {
                                    let rows = term.size().map(|s| s.height).unwrap_or(24);
                                view.menu_hover = 0;
                                let width = side.saturating_sub(1).clamp(8, 24);
                                view.menu = Some((card, 0, m.row.min(rows.saturating_sub(3)), width));
                            } else {
                                view.menu = None;
                            }
                        }
                        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown if on_sidebar => {
                            let height = term.size().map(|s| s.height).unwrap_or(24);
                            let max = max_scroll(view.cards.len(), height, if view.update_hint.is_some() { 1 } else { 0 });
                            view.scroll = if matches!(m.kind, MouseEventKind::ScrollUp) {
                                view.scroll.saturating_sub(1)
                            } else {
                                view.scroll.saturating_add(1).min(max)
                            };
                        }
                        MouseEventKind::Down(MouseButton::Left) if on_sidebar && !view.dragging => {
                            view.dragging = false;
                            if m.row == 0 && m.column + 3 >= side {
                                // × 在顶栏右上角：只认右侧 2 格（× 本体 + 一格容错），
                                // 左侧系统信息区不可点，更不会误关。
                                view.sidebar_visible = false;
                                send(sock, &ClientMsg::Sidebar { visible: false, width: view.sidebar_width })?;
                                send_resize(sock, term, view)?;
                            } else if term.size().is_ok_and(|s| s.height > 1 && m.row + 1 == s.height) {
                                view.help = !view.help;
                            } else if m.row == 2 {
                                // 任务行（第三行）：开任务面板（无任务也开，里面能建）。
                                view.task_panel = true;
                                view.task_wiz = 0;
                                view.task_detail = false;
                                view.task_confirm_del = false;
                                view.task_buf.clear();
                                send(sock, &ClientMsg::TaskList)?;
                            } else if let Some(card) = card_at(view, m.row) {
                                send(sock, &ClientMsg::Focus { id: card })?;
                            }
                        }
                        MouseEventKind::Down(MouseButton::Left) if on_split => view.dragging = true,
                        MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Moved if view.dragging => {
                            let width = (m.column + 1).clamp(16, cols.saturating_sub(20).max(16));
                            if width != view.sidebar_width {
                                view.sidebar_width = width;
                                send(sock, &ClientMsg::Sidebar { visible: true, width })?;
                                send_resize(sock, term, view)?;
                            }
                        }
                        MouseEventKind::Up(MouseButton::Left) if view.dragging => view.dragging = false,
                        // 滚轮：程序开着鼠标上报就直接转交，pi 里翻页要用它。
                        kind if view.mouse
                            && matches!(kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown)
                            && pane_pos(m.column, m.row, view).is_some() =>
                        {
                            if let Some((col, row)) = pane_pos(m.column, m.row, view) {
                                let data = match kind {
                                    MouseEventKind::ScrollUp => mouse_report(64, col, row, false),
                                    _ => mouse_report(65, col, row, false),
                                };
                                send(sock, &ClientMsg::Input { data })?;
                            }
                        }
                        // prefix+m 穿透模式：所有 pane 内事件原样交给程序。
                        kind if view.mouse_passthrough && pane_pos(m.column, m.row, view).is_some() => {
                            if let Some((col, row)) = pane_pos(m.column, m.row, view) {
                                if let Some(data) = pane_mouse_report(kind, col, row) {
                                    send(sock, &ClientMsg::Input { data })?;
                                }
                            }
                        }
                        // 按下：先记下位置。是点击还是拖动，要等松手才知道，所以不先发给程序。
                        MouseEventKind::Down(MouseButton::Left) if m.column >= side => {
                            let click = pane_pos(m.column, m.row, view);
                            view.pending_click = click;
                            view.selecting = Some(((m.column, m.row), (m.column, m.row), false));
                            view.selection = None;
                        }
                        MouseEventKind::Drag(MouseButton::Left) if view.selecting.is_some() && m.column >= side => {
                            if let Some((anchor, _, _)) = view.selecting {
                                let pos = (m.column, m.row);
                                view.selecting = Some((anchor, pos, pos != anchor));
                                set_selection(view, norm(anchor, pos), side);
                            }
                        }
                        // 松手：拖过就框选复制；没拖过就把这一次点击补发给程序。
                        MouseEventKind::Up(MouseButton::Left) if view.selecting.is_some() => {
                            let taken = view.selecting.take();
                            let click = view.pending_click.take();
                            if let Some((anchor, end, moved)) = taken {
                                if moved {
                                    let area = norm(anchor, end);
                                    report_copy(view, copy_text(&selected_text(&view.rows, shift_area(area, side))));
                                    set_selection(view, area, side);
                                    view.last_click = None;
                                } else if let Some((col, row)) = click {
                                    // 双击 = 选中光标下的整个词并复制，和拖动共用一条路径
                                    // （高亮、toast、OSC 52/本地工具兜底全都一致）。
                                    if is_double_click(view.last_click, col, row, std::time::Instant::now(), std::time::Duration::from_millis(400)) {
                                        // anchor 是屏幕坐标；click 是 pane 坐标，别混用。
                                        if let Some(area) = double_click_area(&view.rows, side, anchor.0, anchor.1) {
                                            report_copy(view, copy_text(&selected_text(&view.rows, shift_area(area, side))));
                                            set_selection(view, area, side);
                                        }
                                        view.last_click = None;
                                    } else {
                                        view.last_click = Some((col, row, std::time::Instant::now()));
                                        send(sock, &ClientMsg::Input { data: mouse_report(0, col, row, false) })?;
                                        send(sock, &ClientMsg::Input { data: mouse_report(0, col, row, true) })?;
                                    }
                                }
                            }
                        }
                        kind if !view.mouse && m.column >= side => {
                            let pos = (m.column, m.row);
                            match kind {
                                MouseEventKind::Down(MouseButton::Left) => {
                                    view.selecting = Some((pos, pos, false));
                                    view.selection = None;
                                }
                                MouseEventKind::Drag(MouseButton::Left) => {
                                    if let Some((anchor, _, _)) = view.selecting {
                                        view.selecting = Some((anchor, pos, pos != anchor));
                                        set_selection(view, norm(anchor, pos), side);
                                    }
                                }
                                MouseEventKind::Up(MouseButton::Left) => {
                                    if let Some((anchor, end, moved)) = view.selecting.take() {
                                        if moved {
                                            let area = norm(anchor, end);
                                            report_copy(view, copy_text(&selected_text(&view.rows, shift_area(area, side))));
                                            set_selection(view, area, side);
                                            view.last_click = None;
                                        } else if is_double_click(view.last_click, pos.0, pos.1, std::time::Instant::now(), std::time::Duration::from_millis(400)) {
                                            if let Some(area) = double_click_area(&view.rows, side, pos.0, pos.1) {
                                                report_copy(view, copy_text(&selected_text(&view.rows, shift_area(area, side))));
                                                set_selection(view, area, side);
                                            }
                                            view.last_click = None;
                                        } else {
                                            view.last_click = Some((pos.0, pos.1, std::time::Instant::now()));
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                        _ => {}
                    }
    Ok(())
}

fn take_input(
    sock: &mut std::os::unix::net::UnixStream,
    term: &mut Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    view: &mut View,
    pending: &mut Vec<u8>,
    stall: u8,
) -> Result<bool, String> {
    loop {
        if pending.is_empty() {
            return Ok(false);
        }
        if let Some(target) = view.close_confirm {
            if pending.starts_with(b"\x1b[<") {
                if let Some(len) = complete_mouse(pending) {
                    pending.drain(..len);
                    continue;
                }
                if stall < 2 {
                    return Ok(false);
                }
                pending.remove(0);
                continue;
            }
            if esc_may_continue(pending, stall) {
                return Ok(false);
            }
            match pending.remove(0) {
                b'\n' | b'\r' | b'y' | b'Y' => {
                    view.close_confirm = None;
                    pending.clear();
                    send(sock, &ClientMsg::Focus { id: target })?;
                    if apply_action(sock, term, view, Action::Wire(ClientMsg::Close))? {
                        return Ok(true);
                    }
                }
                _ => {
                    view.close_confirm = None;
                    if pending.first() == Some(&0x1b) {
                        pending.clear();
                    }
                }
            }
            continue;
        }
        if view.renaming {
            // 鼠标残序（开改名那次点击的 Up 半截）不能当输入吃：首字节 0x1b 会被
            // 当 Esc 瞬间取消改名。但守卫只认"已经是 \x1b[< 开头"的序列——
            // 裸 Esc 单字节也是鼠标序的真前缀，若用 mouse_prefix 会把 Esc 当残序
            // 吞掉导致改名退不出去（9627d52 的回归，用户报）。
            if pending.starts_with(b"\x1b[<") {
                if let Some(len) = complete_mouse(pending) {
                    pending.drain(..len);
                    continue;
                }
                if stall < 2 {
                    return Ok(false);
                }
                pending.remove(0);
                continue;
            }
            if esc_may_continue(pending, stall) {
                return Ok(false);
            }
            // CSI 编辑键：←/→/Home/End/Del/Ctrl+←→。不认的话序列首字节 ESC 会被当
            // 取消键——方向键一按弹窗就没了（用户报）。其他 CSI（功能键/括号粘贴标记）
            // 一律吞掉，也不许误判成 Esc。
            if let Some((len, key)) = parse_edit_key(pending) {
                pending.drain(..len);
                apply_edit_key(view, key);
                continue;
            }
            // 按字节累积，Enter 时才转字符串：中文一个字的 3 字节不论怎么分批都丢不了。
            match pending.remove(0) {
                0x1b => {
                    view.renaming = false;
                    view.rename_buf.clear();
                    view.rename_pos = 0;
                    view.rename_prefix.clear();
                    pending.clear();
                }
                b'\n' | b'\r' => {
                    view.renaming = false;
                    let task = String::from_utf8_lossy(std::mem::take(&mut view.rename_buf).as_slice()).into_owned();
                    view.rename_pos = 0;
                    let name = compose_rename(&view.rename_prefix, &task);
                    view.rename_prefix.clear();
                    pending.clear();
                    if apply_action(sock, term, view, Action::Wire(ClientMsg::Rename { name }))? {
                        return Ok(true);
                    }
                }
                0x7f | 0x08 => view.rename_pos = del_before(&mut view.rename_buf, view.rename_pos),
                b => {
                    view.rename_buf.insert(view.rename_pos.min(view.rename_buf.len()), b);
                    view.rename_pos = (view.rename_pos + 1).min(view.rename_buf.len());
                }
            }
            continue;
        }
        if view.task_panel && overlay_takes_key(pending, stall) {
            if view.task_wiz > 0 {
                // 同 renaming：只认 \x1b[< 开头的鼠标残序，裸 Esc 必须能撤向导。
                if pending.starts_with(b"\x1b[<") {
                    if let Some(len) = complete_mouse(pending) {
                        pending.drain(..len);
                        continue;
                    }
                    if stall < 2 {
                        return Ok(false);
                    }
                    pending.remove(0);
                    continue;
                }
                if esc_may_continue(pending, stall) {
                    return Ok(false);
                }
                if let Some((len, _key)) = parse_edit_key(pending) {
                    pending.drain(..len);
                    continue;
                }
                // 向导同 renaming：按字节累积，不靠时序。只认 Esc 撤整个向导。
                match pending.remove(0) {
                    0x1b => {
                        view.task_wiz = 0;
                        view.task_buf.clear();
                        view.task_err.clear();
                    }
                    b'\n' | b'\r' => {
                        if let Err(err) = wiz_advance(sock, term, view) {
                            view.task_err = err;
                        }
                    }
                    0x7f | 0x08 => pop_utf8_char(&mut view.task_buf),
                    b => view.task_buf.push(b),
                }
                continue;
            }
            let byte = pending.remove(0);
            match byte {
                0x1b | b'q' => {
                    view.task_panel = false;
                    view.task_err.clear();
                    view.task_detail = false;
                    view.task_confirm_del = false;
                    view.task_wiz = 0;
                }
                b'j' | b'k' => {
                    view.task_sel = if byte == b'j' { (view.task_sel + 1).min(view.tasks.len().saturating_sub(1)) } else { view.task_sel.saturating_sub(1) };
                    view.task_confirm_del = false;
                }
                b'\r' | b'\n' => {
                    view.task_detail = !view.task_detail;
                    view.task_confirm_del = false;
                }
                b'r' => {
                    view.task_confirm_del = false;
                    if apply_action(sock, term, view, Action::Wire(ClientMsg::TaskList))? {
                        return Ok(true);
                    }
                }
                b'n' => {
                    view.task_wiz = 1;
                    view.task_detail = false;
                    view.task_confirm_del = false;
                    view.task_buf.clear();
                    view.task_err.clear();
                }
                b'd' | b'p' => {
                    // d 二次确认：面板里忘打 prefix 直接按 d（用户习惯的 detach 键）
                    // 曾把唯一任务直接删掉；第一次只亮提示，再按 d 才真删。
                    if byte == b'd' && !view.task_confirm_del {
                        if view.tasks.get(view.task_sel).is_some() {
                            view.task_confirm_del = true;
                        }
                        continue;
                    }
                    view.task_confirm_del = false;
                    let wire = if byte == b'd' {
                        view.tasks.get(view.task_sel).map(|t| ClientMsg::TaskRm { name: t.name.clone() })
                    } else {
                        view.tasks.get(view.task_sel).map(|t| ClientMsg::TaskToggle { name: t.name.clone(), paused: !t.paused })
                    };
                    if let Some(m) = wire {
                        if apply_action(sock, term, view, Action::Wire(m))? {
                            return Ok(true);
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        // 括号粘贴（?2004h 已开）：整段原样交给当前 pane，内容里的 0x02/\x1b[<…M
        // 一律不再进快捷键/鼠标解析——粘一段带 Ctrl+b 或 SGR 序列的文本曾被拆着
        // 当按键吃（误触前缀、侧栏焦点乱跳）。
        if let Some(step) = paste_step(pending, stall) {
            match step {
                // 没收齐必须 return 交还外层补字节：stall 是进本函数时的快照，
                // 原地 continue 永远等不来更新。
                PasteStep::Wait => return Ok(false),
                PasteStep::Drain(len) => {
                    let seq: Vec<u8> = pending.drain(..len).collect();
                    forward(sock, &seq)?;
                    continue;
                }
                PasteStep::FlushAll => {
                    // 起始标出现后两拍仍等不到 201~（终端断在半路/不支持）：
                    // 照旧整段直通，宁可花字不误解析成键。
                    let seq: Vec<u8> = pending.drain(..).collect();
                    forward(sock, &seq)?;
                    continue;
                }
            }
        }
        if PASTE_START.starts_with(pending) && stall < 2 {
            // 连起始标都没收齐（读边界切在 "\x1b[2" 这类半截）：return 等续字节。
            // 两拍凑不齐就不是粘贴，落回原分支（裸 ESC 语义不变）。
            return Ok(false);
        }
        if view.prefix {
            let byte = pending.remove(0);
            view.prefix = false;
            if let Some(msg) = prefix_action(view, byte) {
                if apply_action(sock, term, view, msg)? {
                    return Ok(true);
                }
            }
            continue;
        }
        if view.help && overlay_takes_key(pending, stall) {
            let byte = pending.remove(0);
            if byte == 0x1b || byte == b'\r' || byte == b'\n' {
                view.help = false;
                pending.clear();
            }
            continue;
        }
        if view.menu.is_some() && overlay_takes_key(pending, stall) {
            let byte = pending.remove(0);
            if byte == 0x1b {
                view.menu = None;
            }
            continue;
        }
        if pending[0] == 0x02 {
            pending.remove(0);
            view.prefix = true;
            continue;
        }
        if mouse_prefix(pending) {
            if let Some(len) = complete_mouse(pending) {
                let seq: Vec<u8> = pending.drain(..len).collect();
                if let Some(ev) = parse_sgr(&seq) {
                    if view.help {
                        if matches!(ev.kind, MouseEventKind::Down(MouseButton::Left)) && help_click_closes(ev.column, ev.row) {
                            view.help = false;
                        }
                        continue;
                    }
                    let cols = term.size().map(|s| s.width).unwrap_or(0);
                    let side = drawn_sidebar(view.sidebar_visible, view.sidebar_width, cols);
                    let sidebar = side > 0 && ev.column < side.saturating_sub(1);
                    let split = side > 0 && ev.column + 1 >= side.saturating_sub(1) && ev.column <= side;
                    if view.dragging
                        || sidebar
                        || split
                        || view.mouse_passthrough
                        || !view.mouse
                        || matches!(
                            ev.kind,
                            MouseEventKind::Down(MouseButton::Left)
                                | MouseEventKind::Drag(MouseButton::Left)
                                | MouseEventKind::Up(MouseButton::Left)
                        )
                    {
                        on_mouse(sock, term, view, ev)?;
                    } else if let Some((col, row)) = pane_pos(ev.column, ev.row, view) {
                        let button = match ev.kind {
                            MouseEventKind::Drag(MouseButton::Left) => 32,
                            MouseEventKind::ScrollUp => 64,
                            MouseEventKind::ScrollDown => 65,
                            MouseEventKind::Up(_) => 0,
                            _ => 0,
                        };
                        let release = matches!(ev.kind, MouseEventKind::Up(_));
                        forward(sock, mouse_report(button, col, row, release).as_bytes())?;
                    }
                }
                continue;
            }
            if stall < 2 {
                return Ok(false);
            }
        }
        let end = pending.iter().position(|b| *b == 0x02).unwrap_or(pending.len());
        let cut = if end == 0 { 1 } else { end };
        let raw: Vec<u8> = pending.drain(..cut).collect();
        let bytes = legacy_keys(&raw);
        // 中文一个字符 3 字节可能被终端分批发到；只发完整 UTF-8 前缀，
        // 半成品字节送回 pending 等下一轮——不这样 from_utf8_lossy 会把跨批的字拆成乱码。
        let n = complete_utf8_len(&bytes);
        if n > 0 {
            forward(sock, &bytes[..n])?;
        }
        if n < bytes.len() {
            if stall >= 2 {
                // 等了两拍还补不齐：不是拆分，是坏字节，直通总比吞键好。
                forward(sock, &bytes[n..])?;
            } else {
                // 半成品必须 return 交还外层：stall 在本函数内不更新，
                // splice 回同缓冲再 continue 是原地死循环——take_input 永不返回，
                // 外层读不到 stdin，键堆积在 tty（用户报的「卡在 take_input」）。
                pending.splice(0..0, bytes[n..].iter().copied());
                return Ok(false);
            }
        }
    }
}

/// 断包在 ESC 处的鼠标序（"\x1b" / "\x1b[" 恰好是 read 边界收尾）：等两拍（约 30ms）看
/// 后续字节再定性。裸 ESC 立刻按键会让改名/向导被误杀（用户报"右键改名没反应"：真网
/// 络下 SGR 序列常在 ESC 后断包）；人手按 Esc 两拍内不会有续字节，取消仍生效。
fn esc_may_continue(pending: &[u8], stall: u8) -> bool {
    pending.first() == Some(&0x1b) && stall < 2 && (pending.len() < 3 || csi_body_pending(pending))
}

fn mouse_prefix(buf: &[u8]) -> bool {
    b"\x1b[<".starts_with(buf) || buf.starts_with(b"\x1b[<")
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

#[derive(Debug)]
enum PasteStep {
    Wait,
    Drain(usize),
    FlushAll,
}

/// 已见完整起始标时的处置（纯函数便于钉测试）；起始标本身没收齐的情形
/// 在 take_input 里用 PASTE_START.starts_with 兜，不进这里。
fn paste_step(buf: &[u8], stall: u8) -> Option<PasteStep> {
    if !buf.starts_with(PASTE_START) {
        return None;
    }
    match buf[PASTE_START.len()..].windows(PASTE_END.len()).position(|w| w == PASTE_END) {
        Some(rel) => Some(PasteStep::Drain(PASTE_START.len() + rel + PASTE_END.len())),
        None if stall < 2 => Some(PasteStep::Wait),
        None => Some(PasteStep::FlushAll),
    }
}

/// 弹窗（快捷键 / 右键菜单）打开时，这段输入该不该当按键吃。裸 ESC 也是 SGR 鼠标序列
/// `\x1b[<…` 的开头，所以要等两拍（约 30ms 没新字节）才认定它是真的 Esc 键。
/// shortcut: 鼠标序列分包超过 30ms 到齐会被误当 Esc，升级方向是读循环里用超时区分。
fn overlay_takes_key(buf: &[u8], stall: u8) -> bool {
    !buf.is_empty() && (!mouse_prefix(buf) || stall >= 2)
}

fn complete_mouse(buf: &[u8]) -> Option<usize> {
    if !buf.starts_with(b"\x1b[<") {
        return None;
    }
    buf.iter().skip(3).position(|b| *b == b'M' || *b == b'm').map(|i| i + 4)
}

fn parse_sgr(seq: &[u8]) -> Option<crossterm::event::MouseEvent> {
    let text = std::str::from_utf8(seq).ok()?;
    let release = text.ends_with('m');
    let body = text.strip_prefix("\u{1b}[<")?.trim_end_matches(['M', 'm']);
    let mut parts = body.split(';');
    let cb: u16 = parts.next()?.parse().ok()?;
    let column = parts.next()?.parse::<u16>().ok()?.saturating_sub(1);
    let row = parts.next()?.parse::<u16>().ok()?.saturating_sub(1);
    let mut modifiers = KeyModifiers::empty();
    if cb & 4 != 0 { modifiers |= KeyModifiers::SHIFT; }
    if cb & 8 != 0 { modifiers |= KeyModifiers::ALT; }
    if cb & 16 != 0 { modifiers |= KeyModifiers::CONTROL; }
    let button = match cb & 3 {
        1 => MouseButton::Middle,
        2 => MouseButton::Right,
        _ => MouseButton::Left,
    };
    let kind = if cb & 32 != 0 && cb & 3 == 3 {
        MouseEventKind::Moved
    } else if cb & 64 != 0 {
        if cb & 1 == 0 { MouseEventKind::ScrollUp } else { MouseEventKind::ScrollDown }
    } else if release {
        MouseEventKind::Up(button)
    } else if cb & 32 != 0 {
        MouseEventKind::Drag(button)
    } else {
        MouseEventKind::Down(button)
    };
    Some(crossterm::event::MouseEvent { kind, column, row, modifiers })
}

fn legacy_keys(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if let Some((len, key)) = kitty_ctrl(&bytes[i..]) {
                out.push(key);
                i += len;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

fn kitty_ctrl(bytes: &[u8]) -> Option<(usize, u8)> {
    if bytes.len() < 6 || !bytes.starts_with(b"\x1b[") {
        return None;
    }
    let end = bytes.iter().position(|b| *b == b'u')?;
    let body = std::str::from_utf8(&bytes[2..end]).ok()?;
    let (code, mods) = body.split_once(';')?;
    let code: u32 = code.parse().ok()?;
    let mods: u32 = mods.parse().ok()?;
    if mods & 4 == 0 || !(97..=122).contains(&code) {
        return None;
    }
    Some((end + 1, (code - 96) as u8))
}

fn forward(sock: &mut std::os::unix::net::UnixStream, bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Ok(());
    }
    send(sock, &ClientMsg::Input { data: String::from_utf8_lossy(bytes).into_owned() })
}

/// 字节流里"已经完整"的 UTF-8 前缀长度：尾部半成品字符不算
///（from_utf8 报 incomplete 时 valid_up_to 正好停在字符边界）。
fn complete_utf8_len(bytes: &[u8]) -> usize {
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(e) => e.valid_up_to(),
    }
}

/// 从字节缓冲尾部删掉一个完整字符：UTF-8 续字节是 10xxxxxx（0x80..=0xBF），
/// 主字节都 ≥0xC0 或 <0x80；删到主字节就停。
fn pop_utf8_char(buf: &mut Vec<u8>) {
    let Some(mut last) = buf.pop() else { return };
    while (0x80..=0xBF).contains(&last) {
        match buf.pop() {
            Some(b) => last = b,
            None => break,
        }
    }
}

/// 向导第 1 步的目标解析：纯数字=tab id；否则按卡片名全等/唯一子串。
/// 与 CLI 的 update::resolve_card 同优先级（数据源不同：这里用内存卡片）。
fn resolve_tab_input(view: &View, input: &str) -> Result<u64, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("目标不能为空".into());
    }
    if let Ok(id) = input.parse::<u64>() {
        return view.cards.iter().filter(|c| c.id == id).map(|c| c.id).next().ok_or(format!("没有 tab #{id}"));
    }
    let exact: Vec<u64> = view.cards.iter().filter(|c| display_name(&c.name) == input || c.name == input).map(|c| c.id).collect();
    if exact.len() == 1 {
        return Ok(exact[0]);
    }
    if exact.len() > 1 {
        return Err(format!("{input} 命中 {} 个同名 tab，用编号", exact.len()));
    }
    let sub: Vec<u64> = view.cards.iter().filter(|c| c.name.contains(input)).map(|c| c.id).collect();
    match sub.len() {
        1 => Ok(sub[0]),
        0 => Err(format!("找不到会话 {input}")),
        n => Err(format!("{input} 匹配到 {n} 个 tab，用编号")),
    }
}

/// 向导第 3 步：一行日程。HH:MM → 每天；90s/10m/6h/2d → 间隔。
/// 向导第 3 步：返回 (every, at, on)。纯 at = 每天；"w1,3,5 09:00" / "周1,3,5 09:00"
/// = 每周选中日；"m1,15 09:00" / "月1 09:00" = 每月几号。中文前缀自动转成协议里的 w/m。
fn wiz_schedule(input: &str) -> Result<(Option<u64>, Option<String>, Option<String>), String> {
    let s = input.trim();
    if crate::tasks::parse_at(s).is_some() {
        return Ok((None, Some(s.to_string()), None));
    }
    if let Some(ms) = crate::tasks::parse_duration(s) {
        return Ok((Some(ms), None, None));
    }
    let (on, at) = s.split_once(char::is_whitespace).ok_or_else(|| {
        format!("看不懂 {s}：09:00（每天）· 6h/30m（间隔）· 周1,3,5 09:00 · 月1,15 09:00")
    })?;
    let on = on.replace('周', "w").replace('月', "m").replace('，', ",");
    let at = at.trim();
    if crate::tasks::parse_on(&on).is_none() {
        return Err(format!("选中日看不懂 {on}：要 w1,3,5（周 1-7）或 m1,15（月 1-31）"));
    }
    if crate::tasks::parse_at(at).is_none() {
        return Err(format!("时刻看不懂 {at}：要 HH:MM"));
    }
    Ok((None, Some(at.to_string()), Some(on)))
}

fn wiz_prompt(step: u8) -> &'static str {
    match step {
        1 => "目标 tab（编号或名字）:",
        2 => "任务名（不能含空格）:",
        3 => "日程（09:00=每天 · 6h=每隔 · 周1,3,5 09:00 · 月1 09:00）:",
        4 => "消息内容:",
        _ => "",
    }
}

/// 向导回车：校验当前步、推进；第 4 步落 task_add。失败回 Err 留在本步。
fn wiz_advance(
    sock: &mut std::os::unix::net::UnixStream,
    term: &mut Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    view: &mut View,
) -> Result<(), String> {
    match view.task_wiz {
        1 => {
            let s = String::from_utf8_lossy(&view.task_buf).into_owned();
            view.task_target = resolve_tab_input(view, &s)?;
            view.task_buf.clear();
            view.task_wiz = 2;
        }
        2 => {
            let name = String::from_utf8_lossy(&view.task_buf).trim().to_string();
            if name.is_empty() || name.contains(' ') || name.contains(']') {
                return Err("任务名不能为空、含空格或 ]（会破坏 [dock-task 头]）".into());
            }
            view.task_name = name;
            view.task_buf.clear();
            view.task_wiz = 3;
        }
        3 => {
            let s = String::from_utf8_lossy(&view.task_buf).into_owned();
            let (every, at, on) = wiz_schedule(&s)?;
            view.task_every = every;
            view.task_at = at;
            view.task_on = on;
            view.task_buf.clear();
            view.task_wiz = 4;
        }
        4 => {
            let message = String::from_utf8_lossy(&view.task_buf).trim().to_string();
            let task = crate::tasks::new_task(
                &view.task_name,
                view.task_target,
                &message,
                view.task_every,
                view.task_at.as_deref(),
                view.task_on.as_deref(),
                "skip",
                None,
                crate::tasks::now_ms(),
            )?;
            view.task_wiz = 0;
            view.task_buf.clear();
            view.task_on = None;
            if apply_action(sock, term, view, Action::Wire(ClientMsg::TaskAdd { task }))? {
                return Ok(());
            }
        }
        _ => view.task_wiz = 0,
    }
    view.task_err.clear();
    Ok(())
}

fn prefix_action(view: &mut View, byte: u8) -> Option<Action> {
    match byte {
        b'?' | b'h' => {
            view.help = true;
            None
        }
        b'b' => {
            view.sidebar_visible = !view.sidebar_visible;
            Some(Action::Wire(ClientMsg::Sidebar { visible: view.sidebar_visible, width: view.sidebar_width }))
        }
        b'c' => Some(Action::Wire(ClientMsg::New { args: String::new() })),
        b'x' => {
            view.close_confirm = Some(view.focused);
            None
        }
        b'n' => Some(Action::Wire(ClientMsg::Focus { id: neighbor(view, 1) })),
        b't' => {
            view.task_panel = !view.task_panel;
            if view.task_panel {
                view.task_wiz = 0;
                view.task_detail = false;
                view.task_confirm_del = false;
                view.task_buf.clear();
                return Some(Action::Wire(ClientMsg::TaskList));
            }
            view.task_detail = false;
            view.task_confirm_del = false;
            None
        }
        b'p' => Some(Action::Wire(ClientMsg::Focus { id: neighbor(view, -1) })),
        b',' => {
            begin_rename(view, view.focused);
            None
        }
        b'P' => {
            // 置顶/取消置顶当前 tab（toggle 在 daemon 侧，双客户端不打架）。
            if view.focused > 0 {
                Some(Action::Wire(ClientMsg::Pin { id: view.focused }))
            } else {
                None
            }
        }
        b'm' => {
            view.mouse_passthrough = !view.mouse_passthrough;
            None
        }
        b'd' | b'q' => Some(Action::Quit),
        b'1'..=b'9' => {
            let n = (byte - b'1') as usize;
            view.cards.get(n).map(|card| Action::Wire(ClientMsg::Focus { id: card.id }))
        }
        _ => None,
    }
}

fn apply_action(
    sock: &mut std::os::unix::net::UnixStream,
    term: &mut Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    view: &mut View,
    msg: Action,
) -> Result<bool, String> {
    match msg {
        Action::Quit => Ok(true),
        Action::Wire(msg) => {
            send(sock, &msg)?;
            if matches!(msg, ClientMsg::Sidebar { .. } | ClientMsg::New { .. }) {
                send_resize(sock, term, view)?;
            }
            Ok(false)
        }
    }
}

fn set_nonblocking(fd: std::os::fd::RawFd) {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags >= 0 {
        unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK); }
    }
}

fn term_size() -> (u16, u16) {
    let mut size = libc::winsize { ws_row: 24, ws_col: 80, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0 {
        (size.ws_col, size.ws_row)
    } else {
        (80, 24)
    }
}

enum Action {
    Quit,
    Wire(ClientMsg),
}

/// 选中任务的详情块：标题行 + 状态行 + 消息全文（按显示宽度回行）。
/// rect 高度与面板渲染共用，两边不会算不一致。
fn task_detail_lines(view: &View, width: usize) -> Vec<String> {
    let Some(t) = view.tasks.get(view.task_sel) else { return Vec::new() };
    let target = view.cards.iter().find(|c| c.id == t.tab).map(|c| display_name(&c.name).to_string()).unwrap_or_default();
    let fired = t.last_fire_ms.map(crate::tasks::fmt_local).map(|s| format!("上次触发 {s}")).unwrap_or_else(|| "尚未触发".into());
    let head = format!("  {}{}  →  tab #{}", t.name, if target.is_empty() { String::new() } else { format!(" ({target})") }, t.tab);
    let meta = format!("  {} · {} · {fired} · 下次 {}{}", task_sched_text(t), t.when_idle, crate::tasks::fmt_local(t.next_ms), if t.last_result.is_empty() { String::new() } else { format!(" · 结果 {}", t.last_result) });
    let mut out = vec![head, meta, "  消息:".into()];
    let budget = width.saturating_sub(2).max(12);
    let mut cur = String::from("  ");
    let mut curw = 2usize;
    for ch in t.message.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if curw + w > budget {
            out.push(std::mem::take(&mut cur));
            cur = String::from("  ");
            curw = 2;
        }
        cur.push(ch);
        curw += w;
    }
    if curw > 2 {
        out.push(cur);
    }
    out
}

fn task_panel_rect(cols: u16, rows: u16, view: &View) -> Rect {
    let list_rows = view.tasks.len().max(1) as u16;
    let w = (cols.saturating_sub(4)).min(72);
    let detail = if view.task_detail { task_detail_lines(view, w as usize).len() as u16 } else { 0 };
    let confirm = u16::from(view.task_confirm_del);
    let mut h = 3 + list_rows + detail + confirm + if view.task_wiz > 0 { 1 } else { 0 } + if view.task_err.is_empty() { 0 } else { 1 };
    h = h.min(rows.saturating_sub(2)).max(5);
    Rect::new(cols.saturating_sub(w) / 2, rows.saturating_sub(h) / 2, w, h)
}

/// 排期人话文本的唯一来源在 tasks::sched_text（周/月/每天/间隔一处算）。
fn task_sched_text(t: &crate::tasks::Task) -> String {
    crate::tasks::sched_text(t)
}

fn task_panel(view: &View, width: u16, height: u16) -> Paragraph<'static> {
    let key = Style::default().fg(Color::Rgb(137, 180, 250)).add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(Color::Rgb(140, 145, 165));
    let text = Style::default().fg(Color::Rgb(205, 214, 244));
    let mut lines = vec![Line::from(vec![
        Span::styled(format!(" ⏱ 定时任务 {} ", view.tasks.len()), key),
        Span::styled("j/k选 ⏎详情 n建 d删 p停 r刷新 Esc关", dim),
    ])
    .style(Style::default().bg(Color::Rgb(24, 26, 40)))];
    if view.tasks.is_empty() {
        lines.push(Line::from(Span::styled("  还没有任务；按 n 新建，或用 pi-dock task add", text)).style(Style::default().bg(Color::Rgb(24, 26, 40))));
    }
    for (i, t) in view.tasks.iter().enumerate() {
        let mark = if i == view.task_sel { "▸" } else { " " };
        let state = if t.paused { " ⏸" } else { "" };
        let line = format!("  {mark} {}  #{}  {}  下次 {}  {}{}", t.name, t.tab, task_sched_text(t), crate::tasks::fmt_local(t.next_ms), t.last_result, state);
        let style = if t.paused { dim } else { text };
        lines.push(Line::from(Span::styled(fit(&line, width as usize), style)).style(Style::default().bg(Color::Rgb(24, 26, 40))));
    }
    if view.task_detail {
        let detail = task_detail_lines(view, width as usize);
        for (i, dl) in detail.iter().enumerate() {
            let style = if i == 0 { key } else { text };
            lines.push(Line::from(Span::styled(fit(dl, width as usize), style)).style(Style::default().bg(Color::Rgb(24, 26, 40))));
        }
    }
    if view.task_confirm_del {
        let name = view.tasks.get(view.task_sel).map(|t| t.name.as_str()).unwrap_or("");
        let line = fit(&format!("  ⚠ 再按 d 确认删除「{name}」；其它键取消"), width as usize);
        lines.push(Line::from(Span::styled(line, Style::default().fg(Color::Rgb(249, 226, 175)))).style(Style::default().bg(Color::Rgb(24, 26, 40))));
    }
    if view.task_wiz > 0 {
        let wiz_text = String::from_utf8_lossy(&view.task_buf).into_owned();
        let line = format!("  {} {}_", wiz_prompt(view.task_wiz), wiz_text);
        lines.push(Line::from(Span::styled(fit(&line, width as usize), key)).style(Style::default().bg(Color::Rgb(24, 26, 40))));
    }
    if !view.task_err.is_empty() {
        let line = fit(&format!("  ✗ {}", view.task_err), width as usize);
        lines.push(Line::from(Span::styled(line, Style::default().fg(Color::Rgb(243, 139, 168)))).style(Style::default().bg(Color::Rgb(24, 26, 40))));
    }
    while (lines.len() as u16) < height {
        lines.push(Line::from(""));
    }
    Paragraph::new(lines).style(Style::default().bg(Color::Rgb(24, 26, 40)))
}

fn clear_cells(buf: &mut ratatui::buffer::Buffer, rect: Rect) {
    let right = rect.x.saturating_add(rect.width);
    let bottom = rect.y.saturating_add(rect.height);
    if rect.x > 0 {
        for y in rect.y..bottom {
            let symbol = buf[(rect.x, y)].symbol().to_string();
            if unicode_width::UnicodeWidthStr::width(symbol.as_str()) > 1 {
                buf[(rect.x - 1, y)].set_symbol(" ").set_style(Style::default());
            }
        }
    }
    for y in rect.y..bottom {
        for x in rect.x..right {
            buf[(x, y)].set_symbol(" ").set_style(Style::default());
        }
    }
}

fn rename_rect(cols: u16, rows: u16) -> Rect {
    let w = cols.saturating_sub(8).clamp(30, 48).min(cols.max(10));
    let h = if rows >= 7 { 5 } else { rows };
    Rect::new((cols.saturating_sub(w)) / 2, (rows.saturating_sub(h)) / 2, w, h)
}

/// 改名弹窗：居中、带框、输入行+提示行。之前输入落在侧栏尾行，14 张卡时被挤出屏外，
/// 用户看不到任何反馈（「右键改名没反应」）；弹窗在任意屏上都必须显眼。
/// 弹窗内可放的「当前名」宽度（按终端尺寸现算，Paragraph 拿不到 area）。
fn cur_w() -> usize {
    let (cols, _) = term_size();
    (rename_rect(cols, 30).width as usize).saturating_sub(9).max(4)
}

fn rename_dialog(view: &View) -> Paragraph<'static> {
    let bg = Style::default().bg(Color::Rgb(24, 26, 40));
    let buf = String::from_utf8_lossy(&view.rename_buf).into_owned();
    let (lock_seg, lock_hint) = if view.rename_prefix.is_empty() {
        (String::new(), " Enter 确认 · Esc 取消 · 空名=恢复自动标题")
    } else {
        (format!("{} · ", view.rename_prefix), " Enter 确认 · Esc 取消 · bot 名前缀锁定")
    };
    let cur = view.cards.iter().find(|c| c.id == view.focused).map(|c| c.name.clone()).unwrap_or_default();
    let lines = vec![
        Line::from(Span::styled(format!(" 当前：{}", fit(&cur, cur_w())), Style::default().fg(Color::DarkGray))).style(bg),
        Line::from(vec![
            Span::styled(RENAME_LABEL, Style::default().fg(Color::Rgb(137, 180, 250)).add_modifier(Modifier::BOLD)),
            Span::styled(lock_seg, Style::default().fg(Color::Rgb(100, 140, 200)).add_modifier(Modifier::BOLD)),
            Span::styled(buf, Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
        ])
        .style(bg),
        Line::from(Span::styled(
            lock_hint.to_string(),
            Style::default().fg(Color::DarkGray),
        ))
        .style(bg),
    ];
    Paragraph::new(lines).block(
        Block::bordered()
            .title(format!(" 重命名 tab #{} ", view.focused))
            .title_alignment(ratatui::layout::Alignment::Center)
            .border_style(Style::default().fg(Color::Rgb(137, 180, 250))),
    )
}

/// 改名输入行的标签。宽度和弹窗渲染共用同一个源——写死数字会差列（「 名字 」实宽 6，
/// 之前按 5 算，光标正好盖在第一个字上，中文全宽时最显眼，用户报「没考虑中文」）。
const RENAME_LABEL: &str = " 名字 ";

/// 关闭会话的确认弹窗：红框警示，写明目标与后果；Enter/y 确认，Esc 或任意其他键取消。
fn close_confirm_dialog(view: &View) -> Paragraph<'static> {
    let bg = Style::default().bg(Color::Rgb(40, 24, 30));
    let id = view.close_confirm.unwrap_or(0);
    let cur = view.cards.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_default();
    let lines = vec![
        Line::from(Span::styled(format!(" 会话：{}", fit(&cur, cur_w())), Style::default().fg(Color::DarkGray))).style(bg),
        Line::from(Span::styled(" 关闭后 pane 进程会被终止，未保存的输入丢失。".to_string(), Style::default().fg(Color::Rgb(249, 226, 175)))).style(bg),
        Line::from(Span::styled(" y/Enter 确认关闭 · Esc 或任意键取消".to_string(), Style::default().fg(Color::DarkGray))).style(bg),
    ];
    Paragraph::new(lines).block(
        Block::bordered()
            .title(format!(" ⚠ 关闭 tab #{} ", id))
            .title_alignment(ratatui::layout::Alignment::Center)
            .border_style(Style::default().fg(Color::Rgb(243, 139, 168))),
    )
}

fn rename_caret(view: &View, area: Rect) -> (u16, u16) {
    let rect = rename_rect(area.width, area.height);
    // 输入行 = 框内第 2 行；x = 框边 1 + 标签宽 + 锁定段宽 + 光标前文本宽（均按 ratatui
    // 同源的 unicode 宽度，保证光标和格子而不是和终端字体一致）。
    use unicode_width::UnicodeWidthStr;
    let lock = if view.rename_prefix.is_empty() { 0 } else { UnicodeWidthStr::width(format!("{} · ", view.rename_prefix).as_str()) as u16 };
    let before = String::from_utf8_lossy(view.rename_buf.get(..view.rename_pos.min(view.rename_buf.len())).unwrap_or_default()).into_owned();
    let x = rect.x + 1 + UnicodeWidthStr::width(RENAME_LABEL) as u16 + lock + UnicodeWidthStr::width(before.as_str()) as u16;
    (x.min(area.width.saturating_sub(1)), rect.y + 2)
}

/// 打开改名：bot 卡锁住「bot名 · 」前缀，预填只给 bot 后面的任务名；普通卡无前缀。
fn begin_rename(view: &mut View, id: u64) {
    view.renaming = true;
    view.rename_buf.clear();
    view.rename_pos = 0;
    view.rename_prefix.clear();
    if let Some(card) = view.cards.iter().find(|c| c.id == id) {
        if !card.bot_name.is_empty() {
            view.rename_prefix = card.bot_name.clone();
            // 旧名剥前缀预填；剥不到（bot 锁上线前存的裸名，如 'test'）就把整段旧名当任务名，
            // 否则直接回车会把任务名洗没。名字本来就等于 bot 名时预填空（提交只留 bot 名）。
            let sep = format!("{} · ", card.bot_name);
            let task = match card.name.strip_prefix(&sep) {
                Some(t) => t.to_string(),
                None if card.name == card.bot_name => String::new(),
                None => card.name.clone(),
            };
            view.rename_buf.extend(task.bytes());
            view.rename_pos = view.rename_buf.len();
        }
    }
}

/// 提交拼名：有 bot 前缀时把「bot · 任务名」整串存进 manual_name（任务清空就只留 bot 名）；
/// 无前缀时空名=清除手动名（恢复自动标题）。
fn compose_rename(prefix: &str, task: &str) -> String {
    let task = task.trim();
    if prefix.is_empty() {
        return task.to_string();
    }
    if task.is_empty() {
        return prefix.to_string();
    }
    format!("{prefix} · {task}")
}

/// 弹窗文本编辑键（终端 CSI 序）。
#[derive(Debug, PartialEq, Eq)]
enum EditKey {
    Left,
    Right,
    WordLeft,
    WordRight,
    Home,
    End,
    Del,
    /// 其他完整 CSI（功能键/括号粘贴标记等）：吞掉，不许误当 Esc。
    Ignore,
}

/// 解析缓冲区开头的 CSI 序：None = 还不完整（继续等）；Some((消耗长度, 键))。
/// 调用前必须已过 \x1b[< 鼠标分支。ESC O A–D（应用光标模式）也认。
fn parse_edit_key(buf: &[u8]) -> Option<(usize, EditKey)> {
    if buf.starts_with(b"\x1bO") && buf.len() >= 3 {
        let key = match buf[2] {
            b'D' => EditKey::Left,
            b'C' => EditKey::Right,
            b'A' | b'B' => EditKey::Ignore,
            _ => EditKey::Ignore,
        };
        return Some((3, key));
    }
    if !buf.starts_with(b"\x1b[") {
        return None;
    }
    let end = (2..buf.len()).find(|&i| (0x40..=0x7e).contains(&buf[i]))?;
    let body = &buf[2..end];
    let n = end + 1;
    let key = match (buf[end], body) {
        (b'D', b"") => EditKey::Left,
        (b'C', b"") => EditKey::Right,
        (b'D', b"1;5") => EditKey::WordLeft,
        (b'C', b"1;5") => EditKey::WordRight,
        (b'H', b"") | (b'~', b"1") | (b'~', b"7") => EditKey::Home,
        (b'F', b"") | (b'~', b"4") | (b'~', b"8") => EditKey::End,
        (b'~', b"3") => EditKey::Del,
        _ => EditKey::Ignore,
    };
    Some((n, key))
}

/// 半截 CSI（\x1b[ 后面还没到终结字节）：不能直接当按键吃，否则参数被拆成
/// 乱字符塞进名字里。限制长度防无终结字节的垃圾死等。
fn csi_body_pending(buf: &[u8]) -> bool {
    buf.starts_with(b"\x1b[") && buf.len() < 12 && !buf[2..].iter().any(|b| (0x40..=0x7e).contains(b))
}

fn char_start_before(buf: &[u8], pos: usize) -> usize {
    let mut i = pos.saturating_sub(1);
    while i > 0 && buf[i] & 0xC0 == 0x80 {
        i -= 1;
    }
    if pos == 0 {
        return 0;
    }
    i
}

fn char_end_after(buf: &[u8], pos: usize) -> usize {
    let mut i = pos;
    if i < buf.len() {
        i += 1;
        while i < buf.len() && buf[i] & 0xC0 == 0x80 {
            i += 1;
        }
    }
    i
}

fn del_before(buf: &mut Vec<u8>, pos: usize) -> usize {
    let start = char_start_before(buf, pos);
    if start == pos && pos == 0 {
        return 0;
    }
    let start = if pos == 0 { 0 } else { start };
    buf.drain(start..pos);
    start
}

fn apply_edit_key(view: &mut View, key: EditKey) {
    let buf = &view.rename_buf;
    let pos = view.rename_pos.min(buf.len());
    view.rename_pos = match key {
        EditKey::Left => char_start_before(buf, pos),
        EditKey::Right => char_end_after(buf, pos),
        EditKey::Home => 0,
        EditKey::End => buf.len(),
        EditKey::Del => char_end_after(buf, pos),
        EditKey::WordRight => {
            let mut i = pos;
            while i < buf.len() && buf[i] == b' ' { i += 1; }
            while i < buf.len() && buf[i] != b' ' { i = char_end_after(buf, i); }
            i
        }
        EditKey::WordLeft => {
            let mut i = pos;
            while i > 0 && buf[i - 1] == b' ' { i -= 1; }
            while i > 0 && buf[i - 1] != b' ' { i = char_start_before(buf, i); }
            i
        }
        EditKey::Ignore => pos,
    };
    if let EditKey::Del = key {
        let end = view.rename_pos;
        view.rename_buf.drain(pos..end);
        view.rename_pos = pos;
    }
}

fn menu_hit(id: u64, x: u16, y: u16, width: u16, column: u16, row: u16) -> Option<(u64, u8)> {
    if column < x || column >= x + width {
        return None;
    }
    if row == y {
        Some((id, 0))
    } else if row == y + 1 {
        Some((id, 1))
    } else if row == y + 2 {
        Some((id, 2))
    } else {
        None
    }
}

fn tab_menu(hover: u8, width: u16, pinned: bool) -> Paragraph<'static> {
    let row = |label: &str, on: bool| {
        let style = if on {
            Style::default().fg(Color::Rgb(20, 24, 36)).bg(Color::Rgb(130, 170, 230))
        } else {
            Style::default().fg(Color::Rgb(205, 214, 244)).bg(Color::Rgb(30, 32, 48))
        };
        Line::from(Span::styled(fit(&format!(" {label}"), width as usize), style))
    };
    let pin_label = if pinned { "取消置顶" } else { "📌 置顶" };
    Paragraph::new(vec![row("重命名", hover == 0), row(pin_label, hover == 1), row("关闭", hover == 2)])
}

fn card_at(view: &View, row: u16) -> Option<u64> {
    let row = row as usize;
    if row < HEADER_ROWS {
        return None;
    }
    let index = view.scroll as usize + (row - HEADER_ROWS) / CARD_ROWS;
    view.cards.get(index).map(|card| card.id)
}

fn display_name(name: &str) -> &str {
    let name = name.trim();
    name.strip_prefix("π - ")
        .or_else(|| name.strip_prefix("π-"))
        .or_else(|| name.strip_prefix("pi - "))
        .filter(|rest| !rest.trim().is_empty())
        .unwrap_or(name)
}

#[cfg(test)]
mod card_tests {
    use super::*;

    #[test]
    fn click_row_maps_to_card() {
        let mut view = View::new();
        view.cards = vec![
            Card { id: 1, name: "a".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: false, pinned: false, bot_name: String::new() },
            Card { id: 5, name: "b".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: false, pinned: false, bot_name: String::new() },
        ];
        // 头四行是系统状态/会话/任务/分隔线，卡片从第 4 行开始，每张 5 行。
        assert_eq!(card_at(&view, 0), None);
        assert_eq!(card_at(&view, 1), None);
        assert_eq!(card_at(&view, 2), None);
        assert_eq!(card_at(&view, 3), None);
        assert_eq!(card_at(&view, 4), Some(1));
        assert_eq!(card_at(&view, 8), Some(1));
        assert_eq!(card_at(&view, 9), Some(5));
        assert_eq!(display_name("π - Simple Greeting Hello"), "Simple Greeting Hello");
        assert_eq!(display_name("π - Simple Greeting Hello"), "Simple Greeting Hello");
        assert_eq!(display_name("π"), "π");
        assert_eq!(legacy_keys(b"\x1b[118;5u"), b"\x16");
    }
}

fn neighbor(view: &View, delta: isize) -> u64 {
    let pos = view.cards.iter().position(|c| c.id == view.focused).unwrap_or(0) as isize;
    let next = (pos + delta).rem_euclid(view.cards.len().max(1) as isize) as usize;
    view.cards.get(next).map(|c| c.id).unwrap_or(view.focused)
}

fn drawn_sidebar(visible: bool, width: u16, cols: u16) -> u16 {
    if !visible || cols < 2 {
        0
    } else {
        width.clamp(16, 120).min(cols.saturating_sub(1))
    }
}

fn pane_cols(total: u16, visible: bool, width: u16) -> u16 {
    let side = drawn_sidebar(visible, width, total);
    total.saturating_sub(side).max(1)
}

/// daemon 那头断了以后重连一次。`update --handoff` 期间新旧 daemon 交接，
/// 旧连接必然断，但 pane 里的进程还活着——那种情况不能当事故报。
fn reopen() -> Option<std::os::unix::net::UnixStream> {
    let path = crate::daemon::sock_path(&crate::dock_dir());
    for _ in 0..15 {
        if let Ok(sock) = std::os::unix::net::UnixStream::connect(&path) {
            if sock.set_nonblocking(true).is_ok() {
                return Some(sock);
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    None
}

fn read_sock(sock: &mut std::os::unix::net::UnixStream, view: &mut View) {
    let mut tmp = [0u8; 65536];
    match sock.read(&mut tmp) {
        Ok(0) => view.daemon_gone = true,
        Ok(n) => {
            view.raw.extend_from_slice(&tmp[..n]);
            while let Some(i) = view.raw.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = view.raw.drain(..=i).collect();
                if let Ok(msg) = serde_json::from_slice::<ServerMsg>(&line) {
                    apply(view, msg);
                }
            }
        }
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock || err.kind() == std::io::ErrorKind::TimedOut => {}
        Err(_) => view.daemon_gone = true,
    }
}

fn apply(view: &mut View, msg: ServerMsg) {
    match msg {
        // 交接回包只有 `pi-dock update --handoff` 的发起者会读，UI 忽略。
        ServerMsg::HandoffReady { .. } => {}
        // 任务事件只进 `pi-dock watch`，UI 不订，收到也忽略。
        ServerMsg::Event { .. } => {}
        // 任务面板的刷新源：任何 task_* op 的 ack 都带全量表。
        ServerMsg::Ack { ok, tasks, error } => {
            if view.task_panel {
                if ok {
                    view.tasks = tasks;
                    view.task_err.clear();
                } else {
                    view.task_err = error;
                }
                view.task_confirm_del = false;
                if view.task_sel >= view.tasks.len() {
                    view.task_sel = view.tasks.len().saturating_sub(1);
                }
            }
        }
        ServerMsg::Layout { cards, sidebar_visible, sidebar_width, focused, task_summary } => {
            view.cards = cards;
            view.task_summary = task_summary;
            view.sidebar_visible = sidebar_visible;
            view.sidebar_width = sidebar_width;
            view.focused = focused;
            view.ready = true;
        }
        ServerMsg::Screen { cursor, hide_cursor, mouse, rows } => {
            view.cursor = cursor;
            view.hide_cursor = hide_cursor;
            view.mouse = mouse;
            view.rows = rows.into_iter().map(flatten_row).collect();
            // 高亮锚在屏幕坐标：内容滚动/变化后旧高亮必然错位——选区文本与快照
            // 不一致就清；内容没动（如别处 spinner）则保留。
            if let Some(area) = view.selection {
                if selected_text(&view.rows, shift_area(area, view.side)) != view.selection_text {
                    view.selection = None;
                    view.selection_text.clear();
                }
            }
        }
        ServerMsg::Bye => {}
    }
}

fn draw(f: &mut ratatui::Frame, view: &mut View) {
    let area = f.area();
    let side = if view.sidebar_visible { view.sidebar_width.min(area.width.saturating_sub(1)) } else { 0 };
    view.side = side;
    if side > 0 {
        let rect = Rect::new(0, 0, side, area.height);
        f.render_widget(sidebar(view, side, area.height), rect);
    }
    let pane = Rect::new(side, 0, area.width.saturating_sub(side), area.height);
    f.render_widget(screen_para(view), pane);
    mark_selection(f.buffer_mut(), view.selection, area.width, area.height, side);
    if view.prefix {
        let rect = Rect::new(0, area.height.saturating_sub(1), area.width, 1);
        f.render_widget(prefix_bar(), rect);
    }
    if view.help {
        render_help(f, help_rect(area.width, area.height));
    }
    if view.task_panel {
        let rect = task_panel_rect(area.width, area.height, view);
        clear_cells(f.buffer_mut(), rect);
        f.render_widget(task_panel(view, rect.width, rect.height), rect);
    }
    if let Some((menu_id, x, y, width)) = view.menu {
        let rect = Rect::new(x, y, width.min(area.width.saturating_sub(x)), 3.min(area.height.saturating_sub(y)));
        let pinned = view.cards.iter().find(|c| c.id == menu_id).map(|c| c.pinned).unwrap_or(false);
        clear_cells(f.buffer_mut(), rect);
        f.render_widget(tab_menu(view.menu_hover, rect.width, pinned), rect);
    }
    if view.renaming {
        // 改名弹窗盖在其他浮层之上：输入态必须最显眼。
        let rect = rename_rect(area.width, area.height);
        clear_cells(f.buffer_mut(), rect);
        f.render_widget(rename_dialog(view), rect);
    }
    if view.close_confirm.is_some() {
        let rect = rename_rect(area.width, area.height);
        clear_cells(f.buffer_mut(), rect);
        f.render_widget(close_confirm_dialog(view), rect);
    }
    if !view.status.is_empty() && view.status_at.is_some_and(|at| at.elapsed() < COPY_TOAST_SECS) {
        // 基准是 pane 内容区，不是整个终端：herdr 用的是 layout.pane_surface，
        // 拿整屏宽算居中会被左侧侧栏挤偏。
        render_copy_toast(f, copy_toast_rect(pane, &view.status), &view.status, view.status_ok);
    } else if view.mouse_passthrough {
        let rect = Rect::new(side, area.height.saturating_sub(1), area.width.saturating_sub(side), 1);
        f.render_widget(
            Paragraph::new("鼠标已交给程序：prefix+m 切回拖动框选")
                .style(Style::default().fg(Color::Black).bg(Color::Rgb(137, 180, 250))),
            rect,
        );
    }
    // 光标位置与可见性解耦：IME 候选窗位置取自终端 caret，隐藏光标又不报位置时
    // Windows IME 回退 (0,0)，候选窗跳左上角（用户截图实锤）。所以这里永远报位置，
    // 可见性由主循环在 draw 后按 pane 意图补 Hide；两个本地输入态（向导/改名）
    // 把 caret 放到输入行尾并显示——用户正在打字。
    if view.task_wiz > 0 {
        let rect = task_panel_rect(area.width, area.height, view);
        let detail = if view.task_detail { task_detail_lines(view, rect.width as usize).len() as u16 } else { 0 };
        let confirm = u16::from(view.task_confirm_del);
        let wiz_row = rect.y + 1 + view.tasks.len().max(1) as u16 + detail + confirm;
        let buf = String::from_utf8_lossy(&view.task_buf).into_owned();
        let col = rect.x + 2 + unicode_width::UnicodeWidthStr::width(wiz_prompt(view.task_wiz)) as u16 + 1 + unicode_width::UnicodeWidthStr::width(buf.as_str()) as u16;
        f.set_cursor_position((col.min(area.width.saturating_sub(1)), wiz_row.min(area.height.saturating_sub(1))));
    } else if view.renaming {
        let (x, y) = rename_caret(view, area);
        f.set_cursor_position((x, y));
    } else if !view.rows.is_empty() && !view.help {
        let x = pane.x + view.cursor[0].min(pane.width.saturating_sub(1));
        let y = pane.y + view.cursor[1].min(pane.height.saturating_sub(1));
        f.set_cursor_position((x, y));
    }
}

fn max_scroll(cards: usize, height: u16, extra_bottom: usize) -> u16 {
    let visible = (height as usize).saturating_sub(HEADER_ROWS + 1 + extra_bottom) / CARD_ROWS;
    cards.saturating_sub(visible.max(1)) as u16
}

/// 侧栏顶部占四行（系统状态 + 会话汇总 + 任务 + 分隔线），每张卡片固定五行。
/// card_at / max_scroll / 这里的渲染必须共用同一组常量，否则点击会选错 tab。
const HEADER_ROWS: usize = 4;
const CARD_ROWS: usize = 5;

fn sidebar(view: &View, width: u16, height: u16) -> Paragraph<'static> {
    let muted = Color::DarkGray;
    let text_w = width.saturating_sub(1) as usize;
    let limit = height.saturating_sub(1) as usize;
    let mut lines = vec![
        // × 靠右上角（用户反馈：放行首会破坏四行左缘对齐）：系统信息顶格开头，
        // fit 补满后×贴在 │ 前；点击区同步挪到右上角（on_mouse 的 row==0 分支）。
        side_line(&format!("{} ×", fit(&system_line(), text_w.saturating_sub(2))), Style::default().fg(muted), text_w),
        side_line(&totals_line(view), Style::default().fg(muted), text_w),
        // 任务独立一行（用户反馈：挤在会话行尾会被窄侧栏截掉）；点击此行开面板。
        side_line(&task_header(view), Style::default().fg(muted), text_w),
        // 顶栏与卡片的视觉分隔（用户反馈：顶栏和标签之间要有距离）。
        // 用 ASCII 连字符：─ 是 East Asian Ambiguous，CJK 字体下可能渲染成宽 2 把边框顶歪。
        side_line(&"-".repeat(text_w), Style::default().fg(muted), text_w),
    ];
    let start = view.scroll as usize;
    // 底部更新提示行占一行，卡片循环要给它让位（不然快捷键行被顶出屏）。
    let reserved = if view.update_hint.is_some() { 1 } else { 0 };
    for card in view.cards.iter().skip(start) {
        if lines.len() + CARD_ROWS > limit - reserved {
            break;
        }
        let on = card.id == view.focused;
        let title = if on {
            Style::default().fg(Color::Black).bg(Color::White).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::Gray)
        };
        let sub = if on { Style::default().fg(Color::Black).bg(Color::White) } else { Style::default().fg(muted) };
        let marker = if card.bot { "🤖 " } else { "" };
        let name_txt = format!("{} {}{}", icon(&card.state), marker, display_name(&card.name));
        if card.pinned {
            // 📌 放行尾当角标（右侧贴 │）：左侧排版与普通卡完全一致，名字截到 text_w-2 给图钉留位。
            // emoji 自带颜色，fg 无效；只在选中反白时补 bg 保持高亮条连续。
            let pin_style = if on {
                Style::default().bg(Color::White)
            } else {
                Style::default()
            };
            lines.push(Line::from(vec![
                Span::styled(fit(&name_txt, text_w.saturating_sub(2)), title),
                Span::styled("📌", pin_style),
                Span::styled("│", Style::default().fg(Color::DarkGray)),
            ]));
        } else {
            lines.push(side_line(&name_txt, title, text_w));
        }
        let mid = match (card.model.is_empty(), card.activity.as_str()) {
            (true, "" | "—") => String::new(),
            (true, activity) => activity.to_string(),
            (false, "" | "—") => card.model.clone(),
            (false, activity) => format!("{}  {}", card.model, activity),
        };
        lines.push(side_line(&format!("  {mid}"), sub, text_w));
        lines.push(side_line(&memory_line(card.memory_mb, card.state != "未启动"), sub, text_w));
        lines.push(side_line(&format!("  {}", card.summary), sub, text_w));
        lines.push(side_line("", Style::default(), text_w));
    }
    // 改名不再有侧栏尾行：改叫弹窗 rename_dialog（见 draw）。
    // 底部固定一行「快捷键」入口。点击区（侧栏最后一行）一直都在，文字被我那次
    // 排版改动顺手删掉了 —— 能点但看不见，等于没有。先补满空白再压上这一行，
    // 保证它始终贴着侧栏底边。更新提示行贴在它上面一行（用户指定底部位置）。
    let bottom = if view.update_hint.is_some() { limit.saturating_sub(1) } else { limit };
    while lines.len() < bottom {
        lines.push(side_line("", Style::default(), text_w));
    }
    if let Some(h) = &view.update_hint {
        lines.push(side_line(
            &format!("↑ 新版本 {h} · 可更新"),
            Style::default().fg(Color::Rgb(249, 226, 175)),
            text_w,
        ));
    }
    lines.push(side_line("快捷键", Style::default().fg(muted), text_w));
    Paragraph::new(lines)
}

/// 内存单独一行：条形按 1.5G 满格（pi 进程常见区间）。
///
/// 「未启动」只能由 state 判定：`memory_mb` 为 0 也可能只是旧 daemon 没传这个字段
/// （daemon 没重启时十个 tab 会全被误标成未启动）。
fn memory_line(mb: u64, started: bool) -> String {
    if !started {
        return "  ◌ 未启动".to_string();
    }
    if mb == 0 {
        return "  —".to_string();
    }
    let full = ((mb as f64 / 1536.0) * 8.0).clamp(0.0, 8.0).round() as usize;
    format!("  {}{}{}", "▓".repeat(full), "░".repeat(8 - full), memory_text(mb))
}

fn memory_text(mb: u64) -> String {
    if mb >= 1024 {
        format!(" {:.1}G", mb as f64 / 1024.0)
    } else {
        format!(" {mb}M")
    }
}

/// 汇总行：已启动/总数 + 这些会话合计吃多少内存。左缘顶格，与卡片图标对齐。
/// 全部存活时只显一个数（默认配置下分数几乎恒为 N/N，纯噪音，用户反馈）；
/// 有未启动/拉失败的 tab 才显分数，一眼看出差几个。
fn totals_line(view: &View) -> String {
    let started = view.cards.iter().filter(|c| c.memory_mb > 0).count();
    let total: u64 = view.cards.iter().map(|c| c.memory_mb).sum();
    let count = if started == view.cards.len() {
        view.cards.len().to_string()
    } else {
        format!("{started}/{}", view.cards.len())
    };
    // 分隔符与任务行统一用 ·（用户反馈）；3.9G 是全部会话进程树 RSS 合计，加"内存"标签。
    format!("会话 {count} · 内存 {}", memory_text(total).trim())
}

/// 任务行：侧栏第三行，点击开任务面板。以汉字"任务"开头与"会话"行同格对齐——
/// 不用 ⏱：它是宽度不定字符（unicode-width 算 1 列，CJK 终端字体常渲染成 2 列 emoji），
/// 排版宽度与实际渲染不一致会把整行顶歪（用户反馈：左边缘对不齐）。
fn task_header(view: &View) -> String {
    if view.task_summary.is_empty() {
        "任务 无".to_string()
    } else {
        view.task_summary.clone()
    }
}

/// 顶部系统状态：已用/总内存 + 1 分钟负载。
/// 顶栏第一行：机器状态。汉字"系统"开头与"会话""任务"同格对齐；
/// 负载带中文标签（用户反馈：⌁0.51 看不懂）。
fn system_line() -> String {
    let (total_kb, avail_kb) = mem_kb();
    if total_kb == 0 {
        return format!("系统  {}", load_line());
    }
    let used_kb = total_kb.saturating_sub(avail_kb);
    format!(
        "系统 {:.1}G/{:.0}G · {}",
        used_kb as f64 / 1_048_576.0,
        total_kb as f64 / 1_048_576.0,
        load_line()
    )
}

fn load_line() -> String {
    let Ok(text) = std::fs::read_to_string("/proc/loadavg") else {
        return String::new();
    };
    match text.split_whitespace().next() {
        Some(load) => format!("负载 {load}"),
        None => String::new(),
    }
}

fn mem_kb() -> (u64, u64) {
    let Ok(text) = std::fs::read_to_string("/proc/meminfo") else {
        return (0, 0);
    };
    let mut total = 0u64;
    let mut avail = 0u64;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("MemTotal:") {
            total = rest.trim().trim_end_matches("kB").trim().parse().unwrap_or(0);
        } else if let Some(rest) = line.strip_prefix("MemAvailable:") {
            avail = rest.trim().trim_end_matches("kB").trim().parse().unwrap_or(0);
        }
    }
    (total, avail)
}

fn side_line(text: &str, style: Style, text_w: usize) -> Line<'static> {
    Line::from(vec![
        Span::styled(fit(text, text_w), style),
        Span::styled("│", Style::default().fg(Color::DarkGray)),
    ])
}

fn flatten_row(row: ScreenRow) -> Vec<Paint> {
    match row {
        ScreenRow::Runs(runs) => runs,
        ScreenRow::Plain(text) => vec![Paint { text, fg: None, bg: None, bold: false, reverse: false, width: 0 }],
    }
}

fn screen_para(view: &View) -> Paragraph<'static> {
    if view.rows.is_empty() {
        return Paragraph::new("连接中…");
    }
    let lines = view.rows.iter().map(|runs| Line::from(paint_line(runs))).collect::<Vec<_>>();
    Paragraph::new(lines)
}

/// 选区高亮与其文本快照一起落：新帧到达时 apply() 重抽选区文本比对，
/// 不一致（内容被滚走/变化）即清高亮，避免高亮盖在错位内容上。
fn set_selection(view: &mut View, area: (u16, u16, u16, u16), side: u16) {
    view.selection_text = selected_text(&view.rows, shift_area(area, side));
    view.selection = Some(area);
}

/// 把选区涂成反白。`side` = 侧栏宽度：高亮一律不许越过它，否则多行选区会把
/// 标签栏整片盖掉（用户报）。area 存的是屏幕坐标，中间行从 side 起、首行从锚点起。
fn mark_selection(buf: &mut ratatui::buffer::Buffer, selection: Option<(u16, u16, u16, u16)>, cols: u16, rows: u16, side: u16) {
    let Some((r1, c1, r2, c2)) = selection else {
        return;
    };
    for row in r1..=r2 {
        if row >= rows {
            break;
        }
        let from = (if row == r1 { c1 } else { side }).max(side);
        let to = if row == r2 { c2.max(side) } else { cols.saturating_sub(1) };
        let mut col = from;
        while col <= to && col < cols {
            let cell = &mut buf[(col, row)];
            cell.set_style(cell.style().add_modifier(Modifier::REVERSED));
            col += cell.symbol().chars().next().and_then(unicode_width::UnicodeWidthChar::width).unwrap_or(1).max(1) as u16;
        }
    }
}

/// 双击选词的边界：空白和成对/结束标点断开，`_ - . / : @ #` 留着 ——
/// 路径和 URL 被切开的话，双击复制就没意义了。按**显示宽度**走，中文占两格。
pub fn word_range(line: &str, col: usize) -> Option<(usize, usize)> {
    let mut cells: Vec<(usize, char, usize)> = Vec::new();
    let mut x = 0usize;
    for c in line.chars() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(1).max(1);
        cells.push((x, c, w));
        x += w;
    }
    let idx = cells.iter().position(|&(sx, _, w)| col < sx + w)?;
    if cells[idx].1.is_whitespace() {
        return None;
    }
    let boundary = |c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | '<' | '>')
    };
    let mut a = idx;
    while a > 0 && !boundary(cells[a - 1].1) {
        a -= 1;
    }
    let mut b = idx;
    while b + 1 < cells.len() && !boundary(cells[b + 1].1) {
        b += 1;
    }
    Some((cells[a].0, cells[b].0 + cells[b].2))
}

/// 两次同位置的按下、间隔在 `gap` 内，就算双击。
pub fn is_double_click(last: Option<(u16, u16, std::time::Instant)>, col: u16, row: u16, now: std::time::Instant, gap: std::time::Duration) -> bool {
    match last {
        Some((c, r, t)) if c == col && r == row => now.duration_since(t) <= gap,
        _ => false,
    }
}

/// 双击要复制的那块区域，**用屏幕坐标**（闭区间），和拖动 `norm()` 的结果同系：
/// 高亮直接拿它画，复制前才由调用方 `shift_area(area, side)` 转回 pane 坐标。
/// 传进来的 `screen_col` 也必须是屏幕列（不是 pane_pos 那种已经减过侧栏的列）——
/// 真机上就栽在这里：主分支传 pane 坐标进来又被减一次，高亮偏左两个侧栏宽。
pub fn double_click_area(rows: &[Vec<Paint>], side: u16, screen_col: u16, row: u16) -> Option<(u16, u16, u16, u16)> {
    let runs = rows.get(row as usize)?;
    let line = slice_row(runs, 0, u16::MAX);
    let (a, b) = word_range(&line, (screen_col as usize).saturating_sub(side as usize))?;
    if b <= a {
        return None;
    }
    Some((row, a as u16 + side, row, (b - 1) as u16 + side))
}

fn shift_area(area: (u16, u16, u16, u16), side: u16) -> (u16, u16, u16, u16) {
    let (r1, c1, r2, c2) = area;
    (r1, c1.saturating_sub(side), r2, c2.saturating_sub(side))
}

fn paint_line(runs: &[Paint]) -> Vec<Span<'static>> {
    runs.iter().map(|run| Span::styled(run.text.clone(), paint_style(run))).collect()
}

fn paint_style(run: &Paint) -> Style {
    let mut style = Style::default();
    if let Some([r, g, b]) = run.fg {
        style = style.fg(Color::Rgb(r, g, b));
    }
    if let Some([r, g, b]) = run.bg {
        style = style.bg(Color::Rgb(r, g, b));
    }
    if run.bold {
        style = style.add_modifier(Modifier::BOLD);
    }
    if run.reverse {
        style = style.add_modifier(Modifier::REVERSED);
    }
    style
}

fn pane_pos(column: u16, row: u16, view: &View) -> Option<(u16, u16)> {
    let side = drawn_sidebar(view.sidebar_visible, view.sidebar_width, term_size().0);
    if column < side {
        None
    } else {
        Some((column - side, row))
    }
}

fn norm(a: (u16, u16), b: (u16, u16)) -> (u16, u16, u16, u16) {
    if (a.1, a.0) <= (b.1, b.0) { (a.1, a.0, b.1, b.0) } else { (b.1, b.0, a.1, a.0) }
}

/// 把 pane 内的鼠标事件翻译成给程序的 SGR 上报。
fn pane_mouse_report(kind: MouseEventKind, col: u16, row: u16) -> Option<String> {
    match kind {
        MouseEventKind::Down(MouseButton::Left) => Some(mouse_report(0, col, row, false)),
        MouseEventKind::Drag(MouseButton::Left) => Some(mouse_report(32, col, row, false)),
        MouseEventKind::Up(MouseButton::Left) => Some(mouse_report(0, col, row, true)),
        MouseEventKind::ScrollUp => Some(mouse_report(64, col, row, false)),
        MouseEventKind::ScrollDown => Some(mouse_report(65, col, row, false)),
        _ => None,
    }
}

fn mouse_report(button: u8, col: u16, row: u16, release: bool) -> String {
    let end = if release { 'm' } else { 'M' };
    format!("\x1b[<{button};{};{}{end}", col + 1, row + 1)
}

fn selected_text(rows: &[Vec<Paint>], area: (u16, u16, u16, u16)) -> String {
    let (r1, c1, r2, c2) = area;
    rows.iter()
        .enumerate()
        .filter(|(i, _)| {
            let row = *i as u16;
            row >= r1 && row <= r2
        })
        .map(|(i, runs)| {
            let row = i as u16;
            let from = if row == r1 { c1 } else { 0 };
            let to = if row == r2 { c2 } else { u16::MAX };
            slice_row(runs, from, to)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn slice_row(runs: &[Paint], from: u16, to: u16) -> String {
    let mut out = String::new();
    let mut col = 0u16;
    for run in runs {
        for ch in run.text.chars() {
            let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0) as u16;
            let next = col.saturating_add(w.max(1));
            if col >= from && col <= to {
                out.push(ch);
            }
            col = next;
        }
    }
    out.trim_end().to_string()
}

/// 复制反馈：pane 内容区（`layout.pane_surface` 的等价物）的**右上角**，
/// 宽 = 文案显示宽度 + 4，高 3 行，绿色全边框，`● 加粗文案`，持续 2 秒
/// （herdr 的 copy_feedback_deadline = now + 2s）。位置算法同 herdr 的 TopRight 一档：
/// x = 右边界 - 宽，y = 区域顶部。
const COPY_TOAST_SECS: Duration = Duration::from_secs(2);

fn copy_toast_rect(area: Rect, message: &str) -> Rect {
    if area.width == 0 || area.height == 0 {
        return Rect::default();
    }
    // +4 = 左右边框 2 + `● ` 前缀 2，和 herdr 的 content_width + 4 对应；
    // 但必须按显示宽度算：一个汉字占 2 列，用字符数会窄一半。
    let content = unicode_width::UnicodeWidthStr::width(message) as u16;
    let width = (content + 4).min(area.width);
    let height = 3u16.min(area.height);
    Rect::new(
        area.x + area.width.saturating_sub(width),
        area.y,
        width,
        height,
    )
}

fn render_copy_toast(f: &mut ratatui::Frame, rect: Rect, message: &str, ok: bool) {
    if rect.width < 2 || rect.height < 3 {
        return;
    }
    // 底色沿用最早那版提示条的黄底黑字（用户就是靠它判断拖动有没有生效）；
    // 失败时转红底，避免"看起来像成功"。
    let panel = if ok { Color::Yellow } else { Color::Rgb(243, 139, 168) };
    let edge = Color::Black; // 边框用黑色才有轮廓：黄底配黄边会糊成一块。
    let text = Color::Black;
    // 先清格子：不清的话 toast 会和底下的 pane 内容叠在一起（help 面板踩过同一个坑）。
    clear_cells(f.buffer_mut(), rect);
    let block = Block::bordered()
        .border_style(Style::default().fg(edge))
        .style(Style::default().bg(panel));
    let inner = block.inner(rect);
    f.render_widget(block, rect);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    let line = Line::from(vec![
        Span::styled("●", Style::default().fg(Color::Black).bg(panel)),
        Span::raw(" "),
        Span::styled(message.to_string(), Style::default().fg(text).bg(panel).add_modifier(Modifier::BOLD)),
    ]);
    f.render_widget(Paragraph::new(line), inner);
}

fn report_copy(view: &mut View, result: Result<String, String>) {
    let (message, ok) = match result {
        Ok(_) => ("已复制到剪贴板".to_string(), true),
        Err(err) => (err, false),
    };
    view.status = message;
    view.status_ok = ok;
    view.status_at = Some(std::time::Instant::now());
}

pub fn copy_text(text: &str) -> Result<String, String> {
    if text.is_empty() {
        return Err("没选中内容".into());
    }
    // 1) OSC 52：只在 stdout 真的是终端时发。往管道/非终端里写 OSC 序列会被当普通
    // 文本打印出来，把输出搅乱（实测 Windows Terminal 就不执行它）。
    let osc_ok = stdout_is_tty() && {
        let b64 = base64::engine::general_purpose::STANDARD_NO_PAD.encode(text.as_bytes());
        let mut out = std::io::stdout();
        out.write_all(format!("\x1b]52;c;{b64}\x07").as_bytes())
            .and_then(|_| out.flush())
            .is_ok()
    };
    // 2) 本地工具兜底。WSL2 里 wl-copy/xclip 常常根本没装，只有 powershell.exe。
    //    工具写成功了就以工具为准报：OSC 52 能不能真落剪贴板我们无从知道（终端可能不执行）。
    let tool = copy_via_tool(text);
    match (tool, osc_ok) {
        (Some(t), _) => Ok(format!("已复制 {} 字（{t}）", text.chars().count())),
        (None, true) => Ok(format!("已交给外层终端 {} 字（OSC 52，能否生效取决于终端）", text.chars().count())),
        (None, false) => Err("复制失败：终端不支持 OSC 52，本机也没有可用的剪贴板工具".into()),
    }
}

fn stdout_is_tty() -> bool {
    unsafe { libc::isatty(1) == 1 }
}

/// 本地剪贴板工具兜底。
///
/// 不用 `clip.exe`：中文 Windows 上它按 ANSI(GBK) 解释输入字节，UTF-8 喂进去读回来是
/// `UTF8璺緞-娴嬭瘯`；喂 UTF-16LE+BOM 也会把 BOM 当字符。实测可靠的是 powershell 的
/// `Set-Clipboard`，配 `[Console]::InputEncoding=UTF8` 从 stdin 收 UTF-8。
fn copy_via_tool(text: &str) -> Option<&'static str> {
    const POWERSHELL_CMD: &str = "[Console]::InputEncoding=[System.Text.Encoding]::UTF8; Set-Clipboard -Value ([Console]::In.ReadToEnd())";
    for tool in ["wl-copy", "xclip", "xsel", "powershell.exe"] {
        if !which(tool) {
            continue;
        }
        let args: Vec<&str> = match tool {
            "wl-copy" => vec![],
            "xclip" => vec!["-selection", "clipboard"],
            "xsel" => vec!["--clipboard", "--input"],
            _ => vec!["-NoProfile", "-Command", POWERSHELL_CMD],
        };
        let mut child = match std::process::Command::new(tool)
            .args(&args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(_) => continue,
        };
        if let Some(stdin) = child.stdin.as_mut() {
            let _ = stdin.write_all(text.as_bytes());
        }
        if child.stdin.take().is_some() && child.wait().map(|s| s.success()).unwrap_or(false) {
            return Some(tool);
        }
    }
    None
}

pub fn which(tool: &str) -> bool {
    // 不能用 `tool --help` 探测：clip.exe 会把 --help 当输入写进剪贴板。
    if tool.contains('/') {
        return std::path::Path::new(tool).is_file();
    }
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).any(|dir| dir.join(tool).is_file()))
        .unwrap_or(false)
}

fn prefix_bar() -> Paragraph<'static> {
    let mode = Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD);
    let key = Style::default().fg(Color::Cyan).bg(Color::Black);
    let text = Style::default().fg(Color::White).bg(Color::Black);
    Paragraph::new(Line::from(vec![
        Span::styled(" PREFIX ", mode),
        Span::styled(" esc", key),
        Span::styled(" 取消  ", text),
        Span::styled("b", key),
        Span::styled(" 侧栏  ", text),
        Span::styled("c", key),
        Span::styled(" 新建  ", text),
        Span::styled("x", key),
        Span::styled(" 关闭  ", text),
        Span::styled("n/p", key),
        Span::styled(" 切换  ", text),
        Span::styled("t", key),
        Span::styled(" 定时任务  ", text),
        Span::styled(",", key),
        Span::styled(" 改名  ", text),
        Span::styled("P", key),
        Span::styled(" 置顶  ", text),
        Span::styled("d", key),
        Span::styled(" 离开  ", text),
        Span::styled("?", key),
        Span::styled(" 快捷键", text),
    ]))
}

fn render_help(f: &mut ratatui::Frame, rect: Rect) {
    // Block 只填样式不填字符；不清掉旧格子，快捷键面板会和底下的终端内容叠在一起。
    clear_cells(f.buffer_mut(), rect);
    f.render_widget(help_panel(rect.width, rect.height), rect);
}

fn help_rect(cols: u16, rows: u16) -> Rect {
    let w = cols.min(78).max(40).min(cols);
    let h = 25.min(rows);
    Rect::new(cols.saturating_sub(w) / 2, rows.saturating_sub(h) / 2, w, h)
}

fn help_click_closes(column: u16, row: u16) -> bool {
    let (cols, rows) = term_size();
    let rect = help_rect(cols, rows);
    let inside = column >= rect.x && column < rect.x + rect.width && row >= rect.y && row < rect.y + rect.height;
    if !inside {
        return true;
    }
    let close_w = unicode_width::UnicodeWidthStr::width(" esc 关闭 ") as u16;
    row == rect.y + 1 && column + close_w + 1 >= rect.x + rect.width
}

fn help_panel(width: u16, height: u16) -> Paragraph<'static> {
    let bg = Color::Rgb(24, 24, 37);
    let text = Style::default().fg(Color::Rgb(205, 214, 244)).bg(bg);
    let key = Style::default().fg(Color::Rgb(203, 166, 247)).bg(bg);
    let group = Style::default().fg(Color::Rgb(137, 180, 250)).bg(bg);
    let dim = Style::default().fg(Color::Rgb(108, 112, 134)).bg(bg);
    let close = Style::default().fg(Color::Rgb(24, 24, 37)).bg(Color::Rgb(137, 180, 250));
    let inner = width.saturating_sub(2) as usize;
    let close_label = " esc 关闭 ";
    let gap = inner.saturating_sub(
        unicode_width::UnicodeWidthStr::width(" keybinds") + unicode_width::UnicodeWidthStr::width(close_label),
    );
    let row = |k: &str, label: &str| {
        Line::from(vec![
            Span::styled(format!(" {k:<28}"), key),
            Span::styled(label.to_string(), text),
        ])
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled(" keybinds", text.add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(gap), text),
            Span::styled(close_label, close),
        ]),
        Line::from(Span::styled("", text)),
        Line::from(Span::styled(" 标签", group)),
        row("prefix+b", "收起或打开侧栏"),
        row("prefix+c", "新建终端"),
        row("prefix+x", "关闭当前"),
        row("prefix+n / p", "下一个 / 上一个"),
        row("prefix+1..9", "切到第几个"),
        row("prefix+," , "改名"),
        row("prefix+P", "置顶/取消置顶（置顶排最前、行尾带 📌）"),
        row("prefix+d", "离开，会话继续跑"),
        row("prefix+?", "本页"),
        Line::from(Span::styled("", text)),
        Line::from(Span::styled(" Pi", group)),
        row("拖动", "框选并复制（不用按 shift）"),
        row("双击", "选中整个词并复制"),
        row("单击", "交给里面的程序，不受影响"),
        row("prefix+m", "鼠标全交给程序（pi 里要拖选时用）"),
        Line::from(Span::styled("", text)),
        Line::from(Span::styled(" 定时任务", group)),
        row("prefix+t", "任务面板：n建 d删 p停 ⏎详情 r刷"),
        row("j / k", "面板内选择；新建向导里 Esc 退回上一步"),
    ];
    let inner_h = height.saturating_sub(2) as usize;
    while lines.len() + 1 < inner_h {
        lines.push(Line::from(Span::styled("", text)));
    }
    lines.push(Line::from(Span::styled(" 关闭 esc", dim)));
    Paragraph::new(lines)
    .block(
        Block::bordered()
            .border_style(Style::default().fg(Color::Rgb(137, 180, 250)))
            .style(Style::default().bg(bg)),
    )
}

fn icon(state: &str) -> &'static str {
    match state {
        "working" => "●",
        "blocked" => "‖",
        "done" | "error" => "✓",
        "dead" => "×",
        "未启动" => "◌",
        _ => "○",
    }
}

fn fit(s: &str, width: usize) -> String {
    let width_of = |ch: char| unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
    let full: usize = s.chars().map(width_of).sum();
    let mut out = String::new();
    let mut used = 0usize;
    if full > width {
        let keep = width.saturating_sub(3);
        for ch in s.chars() {
            let w = width_of(ch);
            if used + w > keep {
                break;
            }
            out.push(ch);
            used += w;
        }
        if width >= 3 {
            out.push_str("...");
            used += 3;
        }
    } else {
        for ch in s.chars() {
            out.push(ch);
            used += width_of(ch);
        }
    }
    while used < width {
        out.push(' ');
        used += 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{
        apply, apply_edit_key, begin_rename, compose_rename, copy_toast_rect, del_before, double_click_area, esc_may_continue, fit, is_double_click, memory_line, memory_text, close_confirm_dialog, csi_body_pending, mark_selection, parse_edit_key, rename_caret, rename_dialog, rename_rect, shift_area, slice_row,
        mouse_prefix, overlay_takes_key, pane_mouse_report, paste_step, PasteStep, PASTE_START, render_copy_toast, render_help,
        sidebar, system_line, task_sched_text, totals_line, word_range, Card, EditKey, Paint, View,
        clear_cells, pop_utf8_char, resolve_tab_input, set_selection, task_detail_lines, task_header, task_panel, task_panel_rect, wiz_schedule,
        complete_utf8_len, menu_hit, tab_menu,
    };
    use crate::proto::{ScreenRow, ServerMsg};
    use ratatui::buffer::Buffer;
    use ratatui::widgets::Widget;
    use crossterm::event::{MouseButton, MouseEventKind};
    use ratatui::backend::TestBackend;
    use ratatui::layout::Rect;
    use ratatui::style::{Color, Style};
    use ratatui::Terminal;

    fn paint_row(text: &str) -> Vec<Paint> {
        let w = text.chars().map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(1).max(1) as u16).sum();
        vec![Paint { text: text.into(), fg: None, bg: None, bold: false, reverse: false, width: w }]
    }

    #[test]
    fn double_click_selects_the_whole_word() {
        assert_eq!(word_range("cargo build --release", 8), Some((6, 11)), "该拿到 build");
        assert_eq!(word_range("cargo build --release", 13), Some((12, 21)), "该拿到 --release");
        assert_eq!(word_range("hello world", 4), Some((0, 5)));
        assert_eq!(word_range("a  b", 1), None, "点在空白上不该选中东西");
        // 路径和 URL 是最需要双击拿的东西，不能被 . / : ? = 切开。
        let path = "/root/.config/pi-dock/layout.json";
        assert_eq!(word_range(path, 3), Some((0, path.chars().count())));
        let url = "see https://x.com/a?b=c for info";
        assert_eq!(word_range(url, 10), Some((4, 23)));
        // 括号算边界：双击函数调用里的参数名不该把括号带进剪贴板。
        assert_eq!(word_range("open(file.txt)", 6), Some((5, 13)), "该拿到 file.txt，不带括号");
    }

    #[test]
    fn double_click_counts_cjk_by_display_width() {
        // 「会话」占 4 列：光标落在第 1、2、3 列都该拿到整个词，不是半个汉字。
        assert_eq!(word_range("会话 1/2", 1), Some((0, 4)));
        assert_eq!(word_range("会话 1/2", 3), Some((0, 4)));
        assert_eq!(word_range("会话 1/2", 4), None, "空格是边界");
        assert_eq!(word_range("会话 1/2", 5), Some((5, 8)));
    }

    #[test]
    fn double_click_shares_the_drag_selection_coordinate_system() {
        // 契约测试：高亮用 view.selection（屏幕坐标），复制前才 shift_area 减侧栏。
        // 双击必须同系，否则"双击的位置"和"高亮的位置"会错开一个侧栏宽度。
        let rows = vec![paint_row("cargo build --release")];
        let side = 20u16;
        let area = double_click_area(&rows, side, side + 8, 0).expect("该选中 build");
        assert_eq!(area, (0, 26, 0, 30), "返回屏幕坐标");
        let pane = shift_area(area, side);
        assert_eq!((pane.1, pane.3), (6, 10), "shift 回 pane 坐标后要正好盖住那个词");
        assert_eq!(slice_row(&rows[0], pane.1, pane.3 + 1), "build");
    }

    #[test]
    fn double_click_needs_the_same_cell_and_a_short_gap() {
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        assert!(is_double_click(Some((9, 3, t0)), 9, 3, t0 + Duration::from_millis(300), Duration::from_millis(400)));
        assert!(!is_double_click(Some((9, 3, t0)), 9, 3, t0 + Duration::from_millis(600), Duration::from_millis(400)), "隔太久是两次独立点击");
        assert!(!is_double_click(Some((9, 3, t0)), 10, 3, t0 + Duration::from_millis(100), Duration::from_millis(400)), "换了格子不算双击");
        assert!(!is_double_click(None, 9, 3, t0, Duration::from_millis(400)));
    }

    #[test]
    fn double_click_area_accounts_for_the_sidebar_offset() {
        let rows = vec![paint_row("cargo build --release")];
        assert_eq!(double_click_area(&rows, 0, 8, 0), Some((0, 6, 0, 10)), "闭区间，末列是字符起点");
        assert_eq!(double_click_area(&rows, 20, 28, 0), Some((0, 26, 0, 30)), "屏幕坐标：要加回侧栏");
        assert_eq!(double_click_area(&rows, 0, 5, 0), None, "点在空格上");
        assert_eq!(double_click_area(&rows, 0, 8, 9), None, "行不存在");
    }

    #[test]
    fn clips_with_ellipsis() {
        let shown = fit("重写 herdr 的标签", 8);
        assert!(shown.trim_end().ends_with("..."));
        assert_eq!(unicode_width::UnicodeWidthStr::width(shown.as_str()), 8);
        assert_eq!(fit("短", 4).trim_end(), "短");
    }

    #[test]
    fn help_panel_covers_old_cells() {
        let rect = Rect::new(0, 0, 78, 24);
        let mut term = Terminal::new(TestBackend::new(78, 24)).unwrap();
        term.draw(|f| {
            // 先铺满底下的终端内容，再开弹窗，模拟 help 盖在旧帧上
            for row in 0..rect.height {
                f.buffer_mut().set_string(0, row, &"X".repeat(78), Style::default());
            }
            render_help(f, rect);
        })
        .unwrap();
        let buf = term.backend().buffer();
        for row in 0..rect.height {
            for col in 0..rect.width {
                assert_ne!(buf[(col, row)].symbol(), "X", "({col},{row}) 透出底下的终端内容");
            }
        }
        assert_eq!(buf[(30, 12)].bg, Color::Rgb(24, 24, 37));
        // 快捷键面板必须自解释：任务面板的入口和键位得在页上（用户反馈过找不到说明）。
        let text: String = (0..rect.height)
            .flat_map(|row| (0..rect.width).map(move |col| (row, col)))
            .map(|(row, col)| buf[(col, row)].symbol().to_string())
            // 宽字符后面的 spacer 格子是空格，不去掉会拼成"定 时 任 务"对不上断言
            .filter(|s| s != " ")
            .collect();
        assert!(text.contains("定时任务"), "help 少了定时任务分组");
        assert!(text.contains("prefix+t") || text.contains("prefix"), "help 少了 prefix+t 行");
        assert!(text.contains("n建") && text.contains("p停"), "面板键位说明要在");
    }

    #[test]
    fn prefix_m_toggles_passthrough_without_wiring_anything() {
        let mut view = View::new();
        assert!(!view.mouse_passthrough);
        assert!(super::prefix_action(&mut view, b'm').is_none(), "切穿透模式不该往 pane 发消息");
        assert!(view.mouse_passthrough);
        assert!(super::prefix_action(&mut view, b'm').is_none());
        assert!(!view.mouse_passthrough);
    }

    #[test]
    fn pane_mouse_reports_map_to_the_right_buttons() {
        // 单击要能原样补发给程序：按下和松开的编码不能错，否则 pi 里的点击会失灵。
        assert_eq!(pane_mouse_report(MouseEventKind::Down(MouseButton::Left), 3, 4).as_deref(), Some("\x1b[<0;4;5M"));
        assert_eq!(pane_mouse_report(MouseEventKind::Up(MouseButton::Left), 3, 4).as_deref(), Some("\x1b[<0;4;5m"));
        assert_eq!(pane_mouse_report(MouseEventKind::Drag(MouseButton::Left), 0, 0).as_deref(), Some("\x1b[<32;1;1M"));
        assert_eq!(pane_mouse_report(MouseEventKind::ScrollDown, 0, 0).as_deref(), Some("\x1b[<65;1;1M"));
        assert_eq!(pane_mouse_report(MouseEventKind::Moved, 0, 0), None);
    }

    /// 真渲染一遍侧栏，钉住排版：头两行系统状态，卡片固定五行。
    #[test]
    fn sidebar_renders_header_then_five_row_cards() {
        let mut view = View::new();
        view.cards = vec![
            Card { id: 1, name: "重写 herdr".into(), state: "working".into(), model: "grok-4.7".into(), activity: "刚刚".into(), summary: "标签排版不好看".into(), memory_mb: 312, bot: false, pinned: false, bot_name: String::new() },
            // 未启动的 tab：daemon 给的 activity 是 "—"，"未启动"只出现在内存行一次。
            Card { id: 2, name: "千岛".into(), state: "未启动".into(), model: String::new(), activity: "—".into(), summary: "上次说到第 2 句".into(), memory_mb: 0, bot: false, pinned: false, bot_name: String::new() },
        ];
        view.focused = 1;
        view.task_summary = "任务 2 · 下次 09:00".into();
        let area = Rect::new(0, 0, 32, 15);
        let mut buf = Buffer::empty(area);
        sidebar(&view, 32, 15).render(area, &mut buf);
        // 宽字符会占两格，第二格是 spacer；按显示宽度推进才不会在中文之间多出空格。
        let lines: Vec<String> = (0..15u16)
            .map(|row| {
                let mut line = String::new();
                let mut col = 0u16;
                while col < 32 {
                    let sym = buf[(col, row)].symbol();
                    let w = unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
                    line.push_str(sym);
                    col += w;
                }
                line.trim_end().to_string()
            })
            .collect();
        eprintln!("── 侧栏实际渲染 ──\n{}\n────────────────", lines.join("\n"));
        assert!(lines[0].contains('G') && lines[0].contains("负载"), "第一行该有内存和负载: {:?}", lines[0]);
        assert!(lines[0].starts_with("系统"), "第一行汉字开头与二三行同格: {:?}", lines[0]);
        // × 在右上角：系统信息之后、紧贴 │。
        let l0 = lines[0].trim_end_matches('│').trim_end();
        assert!(l0.ends_with('×'), "× 该在行尾右上角: {:?}", lines[0]);
        assert!(!lines[0].starts_with('×'), "行首不再放 ×，四行左缘对齐: {:?}", lines[0]);
        assert!(lines[1].starts_with("会话 1/2"), "第二行该是汇总、汉字顶格开头: {:?}", lines[1]);
        assert!(!lines[1].contains("任务"), "会话行不再拼任务: {:?}", lines[1]);
        assert!(lines[2].starts_with("任务 2 · 下次 09:00"), "第三行独立任务行、汉字开头与会话行同格: {:?}", lines[2]);
        assert!(lines[3].contains('-'), "第四行该是分隔线: {:?}", lines[3]);
        assert!(lines[4].contains("重写 herdr"), "第五行该是第一张卡的标题: {:?}", lines[4]);
        assert!(lines[6].contains('▓') && lines[6].contains("312M"), "卡内第三行该是内存条: {:?}", lines[6]);
        assert!(lines[7].contains("标签排版不好看"), "卡内第四行该是摘要: {:?}", lines[7]);
        assert_eq!(lines[8].replace('│', "").trim(), "", "卡间该有间隔行: {:?}", lines[8]);
        assert!(lines[9].contains("千岛"), "第二张卡该从第十行开始: {:?}", lines[9]);
        assert!(lines[11].contains("未启动"), "未启动的 tab 内存行要标出来: {:?}", lines[11]);
        assert!(!lines[10].contains("未启动"), "「未启动」不该重复出现在 activity 行: {:?}", lines[10]);
        // 回归：侧栏底部那行「快捷键」入口在排版重构时被删掉了，点击区始终还在，
        // 但没文字就没人知道能点 —— 必须贴底常驻。
        assert_eq!(lines[14].replace('│', "").trim(), "快捷键", "侧栏最后一行该是快捷键入口: {:?}", lines[14]);
    }

    /// bot 卡片的名字行带 🤖 前缀，普通卡片不带；前缀占两格也不能顶穿侧栏宽度。
    #[test]
    fn bot_card_gets_a_marker_without_breaking_the_rail() {
        let mut view = View::new();
        view.cards = vec![
            Card { id: 1, name: "pi-dock-dev".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: true, pinned: false, bot_name: String::new() },
            Card { id: 2, name: "千岛".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: false, pinned: false, bot_name: String::new() },
        ];
        view.focused = 1;
        let area = Rect::new(0, 0, 24, 15);
        let mut buf = Buffer::empty(area);
        sidebar(&view, 24, 15).render(area, &mut buf);
        let row = |r: u16| {
            let mut s = String::new();
            let mut col = 0u16;
            while col < 24 {
                let sym = buf[(col, r)].symbol();
                col += unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
                s.push_str(sym);
            }
            s
        };
        let name0 = row(4);
        assert!(name0.contains("🤖") && name0.contains("pi-dock-dev"), "bot 卡该有标记: {name0:?}");
        assert_eq!(name0.matches('│').count(), 1, "右边框不能被顶出第二根: {name0:?}");
        assert!(!row(9).contains('🤖'), "普通卡不该带标记");
    }

    /// 更新提示行：压在快捷键行上面，卡片多时也不把快捷键顶出屏。
    #[test]
    fn update_hint_sits_above_shortcuts_without_pushing_them_off() {
        let mut view = View::new();
        view.cards = (1..=6u64)
            .map(|i| Card { id: i, name: format!("t{i}"), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 10, bot: false, pinned: false, bot_name: String::new() })
            .collect();
        view.update_hint = Some("v9.9.9".into());
        let area = Rect::new(0, 0, 30, 15);
        let mut buf = Buffer::empty(area);
        sidebar(&view, 30, 15).render(area, &mut buf);
        let row = |r: u16| {
            let mut s = String::new();
            let mut col = 0u16;
            while col < 30 {
                let sym = buf[(col, r)].symbol();
                col += unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
                s.push_str(sym);
            }
            s.trim_end().to_string()
        };
        assert!(row(14).trim_start().starts_with("快捷键"), "最后一行还得是快捷键: {:?}", row(14));
        assert!(row(13).contains("新版本 v9.9.9") && row(13).contains("可更新"), "倒数第二行是更新提示: {:?}", row(13));
        // 无提示时快捷键行位置不变
        view.update_hint = None;
        let mut buf2 = Buffer::empty(area);
        sidebar(&view, 30, 15).render(area, &mut buf2);
        assert!(row(14).trim_start().starts_with("快捷键"));
    }

    #[test]
    fn panel_shows_weekly_monthly_schedule() {
        use crate::tasks::Task;
        // 面板/详情的排期文本必须走 tasks::sched_text，否则周任务会被显示成「每天 09:00」。
        let mk = |on: Option<&str>, at: &str| Task {
            name: "x".into(), tab: 1, message: "m".into(), every_ms: None, at: Some(at.into()),
            on: on.map(|s| s.to_string()), bot: None, session: None, when_idle: "skip".into(), spawn: None, next_ms: 0,
            last_fire_ms: None, last_result: String::new(), paused: false, spawn_wait: None,
        };
        assert_eq!(task_sched_text(&mk(Some("w1,5"), "09:00")), "每周 周1,周5 09:00");
        assert_eq!(task_sched_text(&mk(Some("m15"), "18:30")), "每月 15日 18:30");
        assert_eq!(task_sched_text(&mk(None, "07:30")), "每天 07:30");
        let mut view = View::new();
        view.tasks = vec![mk(Some("w5"), "09:00")];
        let txt = task_panel(&view, 60, 8);
        let mut buf = Buffer::empty(Rect::new(0, 0, 60, 8));
        txt.render(Rect::new(0, 0, 60, 8), &mut buf);
        let s: String = buf.content().iter().map(|c| c.symbol()).collect::<String>().replace(' ', "");
        assert!(s.contains("每周"), "面板列表要显示周排期: {s}");
    }

    #[test]
    fn task_header_is_its_own_row() {
        let mut view = View::new();
        view.cards = vec![Card { id: 1, name: "a".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: false, pinned: false, bot_name: String::new() }];
        // 无任务：任务行显占位，会话行永不拼任务。
        assert_eq!(task_header(&view), "任务 无");
        assert!(!totals_line(&view).contains("任务"));
        view.task_summary = "任务 2 · 下次 09:00".into();
        assert_eq!(task_header(&view), "任务 2 · 下次 09:00");
        assert!(totals_line(&view).starts_with("会话"), "会话行保持纯净: {:?}", totals_line(&view));
        assert!(!totals_line(&view).contains("任务 2"), "会话行不再拼任务");
    }

    /// 面板辅助：目标解析同 CLI 优先级；日程一行双形态；坏输入必须拒得明明白白。
    #[test]
    fn wizard_parsers() {
        let mut view = View::new();
        view.cards = vec![
            Card { id: 3, name: "letter-mp-ops".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: true, pinned: false, bot_name: String::new() },
            Card { id: 8, name: "独立站迁移方案".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: false, pinned: false, bot_name: String::new() },
        ];
        assert_eq!(resolve_tab_input(&view, "3"), Ok(3));
        assert_eq!(resolve_tab_input(&view, "letter-mp-ops"), Ok(3), "bot 钉名即目标");
        assert_eq!(resolve_tab_input(&view, "独立站"), Ok(8), "唯一子串");
        assert!(resolve_tab_input(&view, "9").is_err());
        assert!(resolve_tab_input(&view, "").is_err());
        assert!(resolve_tab_input(&view, "i").is_err(), "多命中要报错不猜（ops/独立站 都含… 不含；这里无匹配）");

        assert_eq!(wiz_schedule("09:00"), Ok((None, Some("09:00".into()), None)));
        assert_eq!(wiz_schedule("6h"), Ok((Some(21_600_000), None, None)));
        assert_eq!(wiz_schedule("30m"), Ok((Some(1_800_000), None, None)));
        // 每周/每月：中文前缀与协议前缀都认，逗号中英文都认
        assert_eq!(wiz_schedule("周1,3,5 09:00"), Ok((None, Some("09:00".into()), Some("w1,3,5".into()))));
        assert_eq!(wiz_schedule("w1,3,5 09:00"), Ok((None, Some("09:00".into()), Some("w1,3,5".into()))));
        assert_eq!(wiz_schedule("月1，15 18:30"), Ok((None, Some("18:30".into()), Some("m1,15".into()))));
        assert_eq!(wiz_schedule("m15 09:00"), Ok((None, Some("09:00".into()), Some("m15".into()))));
        assert!(wiz_schedule("周9 09:00").is_err(), "周 9 非法");
        assert!(wiz_schedule("周1 99:99").is_err(), "坏时刻");
        assert!(wiz_schedule("周1").is_err(), "选中日必须带时刻");
        assert!(wiz_schedule("每天早九点").is_err());
        assert!(wiz_schedule("0.5d").is_err());
    }

    /// 面板真渲染：标题/选中符/暂停符/向导行/错误行；高度够得着，不叠底下内容。
    #[test]
    fn task_panel_renders_rows_and_wizard() {
        use crate::tasks::Task;
        let mut view = View::new();
        view.task_panel = true;
        view.tasks = vec![
            Task { name: "早会".into(), tab: 3, message: "m".into(), every_ms: None, at: Some("09:00".into()), on: None, bot: None, session: None, when_idle: "skip".into(), spawn: None, next_ms: 1, last_fire_ms: None, last_result: "done".into(), paused: false, spawn_wait: None },
            Task { name: "巡检".into(), tab: 8, message: "m".into(), every_ms: Some(1_800_000), at: None, on: None, bot: None, session: None, when_idle: "skip".into(), spawn: None, next_ms: 2, last_fire_ms: None, last_result: "skipped:busy".into(), paused: true, spawn_wait: None },
        ];
        view.task_sel = 1;
        view.task_wiz = 3;
        view.task_buf = "6h".as_bytes().to_vec();
        view.task_err = "任务名已占用".into();
        let area = Rect::new(0, 0, 68, 12);
        let mut buf = Buffer::empty(area);
        let rect = task_panel_rect(68, 12, &view);
        clear_cells(&mut buf, rect);
        task_panel(&view, rect.width, rect.height).render(rect, &mut buf);
        let row = |r: u16| {
            let mut s = String::new();
            let mut col = 0u16;
            while col < rect.width {
                let sym = buf[(rect.x + col, rect.y + r)].symbol();
                col += unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
                s.push_str(sym);
            }
            s
        };
        let head = row(0);
        assert!(head.contains("定时任务 2") && head.contains("n建"), "标题行: {head:?}");
        assert!(row(1).contains("早会") && row(1).contains("每天 09:00") && !row(1).contains('▸'), "首行未选: {:?}", row(1));
        let second = row(2);
        assert!(second.contains('▸') && second.contains("巡检") && second.contains('⏸') && second.contains("每 30m"), "选中+暂停行: {second:?}");
        let wiz = row(3);
        assert!(wiz.contains("日程") && wiz.contains("6h_"), "向导行带光标: {wiz:?}");
        assert!(row(4).contains("任务名已占用"), "错误行: {:?}", row(4));
    }

    /// UTF-8 拆包修复的契约：前缀切在字符边界；半个字符等下一轮而非拆成乱码。
    #[test]
    fn utf8_split_safe() {
        let 中 = "中文".as_bytes();
        assert_eq!(complete_utf8_len(中), 6, "完整串全收");
        assert_eq!(complete_utf8_len(&中[..3]), 3, "第二个字只到一半 → 只收第一个");
        assert_eq!(complete_utf8_len(&中[..4]), 3, "中间断也守边界");
        assert_eq!(complete_utf8_len(b"ab\xe4"), 2, "孤儿前导字节不发");
        // 缓冲按字节累积 + 退格删整字：模拟"早会"逐字节入再删
        let mut buf: Vec<u8> = Vec::new();
        for b in "早会".as_bytes() {
            buf.push(*b);
        }
        assert_eq!(String::from_utf8_lossy(&buf), "早会");
        pop_utf8_char(&mut buf);
        assert_eq!(String::from_utf8_lossy(&buf), "早");
        pop_utf8_char(&mut buf);
        assert!(buf.is_empty());
        // ASCII 退格只删一个
        buf.extend_from_slice(b"ab");
        pop_utf8_char(&mut buf);
        assert_eq!(buf, b"a");
    }

    /// 详情块：标题/元信息/消息全文回行；rect 高度跟着长。
    #[test]
    fn task_detail_block_shows_full_message() {
        use crate::tasks::Task;
        let mut view = View::new();
        view.cards = vec![Card { id: 3, name: "letter-mp-ops".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: true, pinned: false, bot_name: String::new() }];
        view.task_panel = true;
        view.task_detail = true;
        view.tasks = vec![Task {
            name: "周复盘".into(),
            tab: 3,
            message: "把本周渠道数据拉一遍，按选题库格式写复盘要点并推送到微信，注意脱敏服务器信息".into(),
            every_ms: None,
            at: Some("21:00".into()),
            on: None, bot: None, session: None, when_idle: "skip".into(),
            spawn: None,
            next_ms: 1,
            last_fire_ms: Some(2),
            last_result: "done".into(),
            paused: false,
            spawn_wait: None,
        }];
        let lines = task_detail_lines(&view, 60);
        let joined = lines.join("\n");
        assert!(joined.contains("周复盘") && joined.contains("(letter-mp-ops)"), "标题带目标: {joined}");
        assert!(joined.contains("每天 21:00") && joined.contains("上次触发") && joined.contains("结果 done"), "元信息行: {joined}");
        // 长消息必须被回行且一字不少
        let msg_part: String = lines[3..].iter().map(|l| l.trim()).collect();
        assert!(msg_part.contains("把本周渠道数据拉一遍") && msg_part.contains("注意脱敏服务器信息"), "消息全文: {msg_part}");
        assert!(lines[3..].iter().all(|l| unicode_width::UnicodeWidthStr::width(l.as_str()) <= 60), "回行不超宽");
        // rect 随详情长高
        let r1 = task_panel_rect(80, 30, &view);
        view.task_detail = false;
        let r0 = task_panel_rect(80, 30, &view);
        assert!(r1.height > r0.height, "详情要撑高面板 {:?} vs {:?}", r1.height, r0.height);
    }

    /// 置顶卡：名字行行尾带 📌，普通卡不带；菜单第二行是置顶/取消置顶。
    #[test]
    fn pinned_card_gets_star_and_menu_has_pin_row() {
        let mut view = View::new();
        view.cards = vec![
            Card { id: 1, name: "重要会话".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: false, pinned: true, bot_name: String::new() },
            Card { id: 2, name: "普通".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: false, pinned: false, bot_name: String::new() },
        ];
        view.focused = 1;
        let area = Rect::new(0, 0, 24, 15);
        let mut buf = Buffer::empty(area);
        sidebar(&view, 24, 15).render(area, &mut buf);
        let row = |r: u16| {
            let mut s = String::new();
            let mut col = 0u16;
            while col < 24 {
                let sym = buf[(col, r)].symbol();
                col += unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
                s.push_str(sym);
            }
            s
        };
        assert!(row(4).contains("📌") && row(4).contains("重要会话"), "置顶卡该带 📌: {:?}", row(4));
        // 📌 必须在行尾角标位：名字之后、紧贴右边框，不挤左侧排版。
        let r2 = row(4);
        assert!(r2.find("📌").unwrap() > r2.find("重要会话").unwrap(), "📌 该在名字后面: {r2:?}");
        assert!(!row(9).contains("📌"), "普通卡不带 📌: {:?}", row(9));
        // 菜单：未置顶显"📌 置顶"，已置顶显"取消置顶"；第三行命中 item 2。
        let render_menu = |pinned: bool| -> String {
            let mut b = Buffer::empty(Rect::new(0, 0, 16, 3));
            tab_menu(1, 16, pinned).render(Rect::new(0, 0, 16, 3), &mut b);
            (0..3)
                .map(|r| {
                    let mut s = String::new();
                    let mut col = 0u16;
                    while col < 16 {
                        let sym = b[(col, r)].symbol();
                        col += unicode_width::UnicodeWidthStr::width(sym).max(1) as u16;
                        s.push_str(sym);
                    }
                    s
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let m = render_menu(false);
        assert!(m.contains("重命名") && m.contains("📌 置顶") && m.contains("关闭"), "菜单三行: {m:?}");
        assert!(render_menu(true).contains("取消置顶"), "已置顶显取消");
        assert_eq!(menu_hit(9, 0, 5, 16, 3, 7), Some((9, 2)), "第三行该是 item 2");
        assert_eq!(menu_hit(9, 0, 5, 16, 3, 8), None, "第四行不在菜单里");
    }

    /// 选区高亮锚在屏幕坐标：内容被滚走/变化后必须消失，内容没动则保留。
    #[test]
    fn selection_clears_when_content_scrolls() {
        let mut view = View::new();
        view.side = 0;
        let frame = |text: &str| ServerMsg::Screen {
            cursor: [0, 0],
            hide_cursor: false,
            mouse: false,
            rows: vec![ScreenRow::Plain(text.to_string())],
        };
        apply(&mut view, frame("hello world"));
        set_selection(&mut view, (0, 0, 0, 4), 0);
        assert!(view.selection.is_some());
        assert!(!view.selection_text.is_empty(), "快照该非空");
        // 同内容新帧（如别处 spinner 重绘）：高亮保留，不误杀。
        apply(&mut view, frame("hello world"));
        assert!(view.selection.is_some(), "内容没动高亮该保留");
        // 内容被滚走：选区位文本变了 → 高亮清掉。
        apply(&mut view, frame("world hello"));
        assert!(view.selection.is_none(), "内容滚走后高亮该清");
        assert!(view.selection_text.is_empty(), "快照一并清，不留脏状态");
    }

    #[test]
    fn memory_line_and_totals_format_stably() {
        assert_eq!(memory_line(0, false), "  ◌ 未启动");
        // 旧 daemon 不传 memory_mb：显示 "—"，绝不能误标成未启动。
        assert_eq!(memory_line(0, true), "  —");
        assert_eq!(memory_line(312, true).trim(), "▓▓░░░░░░ 312M");
        assert_eq!(memory_line(1536, true).trim(), "▓▓▓▓▓▓▓▓ 1.5G");
        assert_eq!(memory_text(999), " 999M");
        assert_eq!(memory_text(2048), " 2.0G");
        let mut view = View::new();
        view.cards = vec![
            Card { id: 1, name: "a".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 300, bot: false, pinned: false, bot_name: String::new() },
            Card { id: 2, name: "b".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: false, pinned: false, bot_name: String::new() },
        ];
        assert_eq!(totals_line(&view), "会话 1/2 · 内存 300M");
        // 全部存活时不显分数（噪音）：
        let mut all = View::new();
        all.cards = vec![
            Card { id: 1, name: "a".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 100, bot: false, pinned: false, bot_name: String::new() },
            Card { id: 2, name: "b".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 200, bot: false, pinned: false, bot_name: String::new() },
        ];
        assert_eq!(totals_line(&all), "会话 2 · 内存 300M", "全活时只显一个数");
        // 顶部系统状态在 Linux 上必须真读得到数，不能是空串。
        let line = system_line();
        assert!(line.contains('G') && line.contains("负载"), "系统状态行: {line:?}");
        assert!(line.starts_with("系统"), "汉字开头: {line:?}");
    }

    #[test]
    fn copy_toast_size_follows_herdr_plus_four_rule() {
        let area = Rect::new(0, 0, 100, 30);
        let rect = copy_toast_rect(area, "已复制到剪贴板");
        // 7 个汉字 = 14 列，加 `● ` 2 列和边框 2 列 = 18。
        assert_eq!(rect.width, 18);
        assert_eq!(rect.height, 3);
        assert_eq!(rect.x, 100 - 18, "右上角：贴右边界");
        assert_eq!(rect.y, 0);
        assert_eq!(rect.top(), 0);
        // 英文短文案也按同样的 +4 规则。
        assert_eq!(copy_toast_rect(area, "copied").width, 10);
    }

    #[test]
    fn copy_toast_sits_in_the_top_right_of_the_pane() {
        // 基准必须是 pane：拿整屏算的话侧栏一开位置就偏。右上角贴 pane 右边界和顶部。
        let pane = Rect::new(32, 0, 100 - 32, 30);
        let rect = copy_toast_rect(pane, "已复制到剪贴板");
        assert_eq!(rect.x, 100 - 18);
        assert_eq!(rect.y, 0);
        assert!(rect.x >= pane.x && rect.right() <= pane.right(), "toast 该整个落在 pane 里");
        assert_eq!(rect.right(), pane.right(), "右上角要贴 pane 右边界");
    }

    #[test]
    fn copy_toast_covers_old_cells() {
        let mut term = Terminal::new(TestBackend::new(60, 20)).unwrap();
        let message = "已复制到剪贴板";
        term.draw(|f| {
            for row in 0..f.area().height {
                f.buffer_mut().set_string(0, row, &"X".repeat(60), Style::default());
            }
            let rect = copy_toast_rect(f.area(), message);
            render_copy_toast(f, rect, message, true);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let rect = copy_toast_rect(Rect::new(0, 0, 60, 20), message);
        for row in rect.y..rect.bottom() {
            for col in rect.x..rect.right() {
                assert_ne!(buf[(col, row)].symbol(), "X", "toast ({col},{row}) 透出底下的内容");
            }
        }
    }

    #[test]
    fn bracketed_paste_forwarded_whole_not_parsed() {
        // 粘贴内容里夹 Ctrl+b 和整条 SGR 鼠标序：必须识别成一整段直通（带标记，
        // pane 里的 pi 自己开 2004 会按粘贴处理），内部字节不得进快捷键/鼠标解析。
        let buf = b"\x1b[200~a\x02\x1b[<0;5;5Mz\x1b[201~tail";
        match paste_step(buf, 0) {
            Some(PasteStep::Drain(n)) => assert_eq!(n, buf.len() - 4, "只吃 201~ 为止，tail 留给下一轮"),
            other => panic!("完整粘贴应 Drain， got {other:?}"),
        }
        assert!(matches!(paste_step(b"\x1b[200~\x1b[201~", 0), Some(PasteStep::Drain(12))));
        // 尾标未到：两拍内等续字节，两拍后整段直通（不得落回逐字节按键解析）。
        assert!(matches!(paste_step(b"\x1b[200~abc", 0), Some(PasteStep::Wait)));
        assert!(matches!(paste_step(b"\x1b[200~abc", 2), Some(PasteStep::FlushAll)));
        // 鼠标序/普通键不受影响；半截起始标由 take_input 里的 starts_with 分支兜。
        assert!(paste_step(b"\x1b[<0;1;1M", 0).is_none());
        assert!(PASTE_START.starts_with(b"\x1b[20"));
    }

    #[test]
    fn bare_escape_closes_overlay_after_waiting() {
        // 回归：mouse_prefix 把裸 ESC 当成鼠标序列开头，esc 永远关不了弹窗
        assert!(mouse_prefix(b"\x1b"));
        assert!(!overlay_takes_key(b"\x1b", 0));
        assert!(overlay_takes_key(b"\x1b", 2));
        assert!(overlay_takes_key(b"\r", 0));
        assert!(!overlay_takes_key(b"\x1b[<0;5;5M", 0));
        assert!(!overlay_takes_key(b"", 5));
    }

    fn bot_card() -> Card {
        Card { id: 9, name: "xops · X 日更运营".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: true, pinned: false, bot_name: "xops".into() }
    }

    #[test]
    fn bot_rename_locks_prefix_and_composes() {
        let mut view = View::new();
        view.cards = vec![bot_card()];
        begin_rename(&mut view, 9);
        assert_eq!(view.rename_prefix, "xops");
        assert_eq!(String::from_utf8_lossy(&view.rename_buf).as_ref(), "X 日更运营", "预填只给 bot 后面的任务名");
        // 弹窗渲染：锁定段可见，光标让开锁定段
        view.renaming = true;
        let mut buf = Buffer::empty(Rect::new(0, 0, 100, 30));
        rename_dialog(&view).render(rename_rect(100, 30), &mut buf);
        let txt: String = buf.content().iter().map(|c| c.symbol()).collect::<String>().replace(' ', "");
        assert!(txt.contains("名字xops·X日更运营"), "锁定前缀+任务名同现: {txt}");
        let (cx, _) = rename_caret(&view, Rect::new(0, 0, 100, 30));
        assert!(cx > rename_rect(100, 30).x + 6, "光标要让开锁定段: {cx}");
        // 裸旧名（bot 锁上线前存的 manual_name 如 'test'）：整段当任务名预填，回车后拼回前缀
        view.cards[0].name = "test".into();
        begin_rename(&mut view, 9);
        assert_eq!(String::from_utf8_lossy(&view.rename_buf).as_ref(), "test");
        assert_eq!(compose_rename(&view.rename_prefix, "test"), "xops · test");
        // 名字就是 bot 名：预填空，提交只留 bot
        view.cards[0].name = "xops".into();
        begin_rename(&mut view, 9);
        assert!(view.rename_buf.is_empty(), "bot 名本身不重复进任务位");
        // 编辑任务名后提交：整串带前缀落盘，bot 名不动
        assert_eq!(compose_rename(&view.rename_prefix, " X 引流作战 "), "xops · X 引流作战");
        // 任务名清空提交：只留 bot 名
        assert_eq!(compose_rename(&view.rename_prefix, ""), "xops");
        // 普通卡：无前缀，空名=清除手动名（恢复自动标题）
        assert_eq!(compose_rename("", " 随便 "), "随便");
        assert_eq!(compose_rename("", ""), "");
    }

    #[test]
    fn selection_highlight_never_covers_the_sidebar() {
        // 多行选区：中间行以前从第 0 列开始涂，把标签栏整片盖掉（用户报）。
        let area = Rect::new(0, 0, 60, 10);
        let mut buf = Buffer::empty(area);
        let side = 26;
        // 三行选区：首行锚在 pane 内 col 30，末行到 col 40
        mark_selection(&mut buf, Some((2, 30, 4, 40)), 60, 10, side);
        let reversed = |x: u16, y: u16| is_reversed(&buf, x, y);
        for y in 2..=4 {
            for x in 0..side {
                assert!(!reversed(x, y), "侧栏 ({x},{y}) 不该被高亮");
            }
        }
        assert!(reversed(35, 3), "中间行的 pane 部分要高亮");
        assert!(reversed(32, 2) && !reversed(28, 2), "首行只从锚点起");
        assert!(reversed(40, 4) && !reversed(42, 4), "末行到锚点止");
        // 锚点异常落在侧栏里也要被夹回来，不许涂到卡片上
        let mut buf2 = Buffer::empty(area);
        mark_selection(&mut buf2, Some((1, 3, 3, 50)), 60, 10, side);
        for y in 1..=3 {
            for x in 0..side {
                assert!(!is_reversed(&buf2, x, y), "越界锚点也不许涂侧栏 ({x},{y})");
            }
        }
    }

    /// 反白判定：再加一次 REVERSED 若样式不变，说明本来就有。
    /// 别用 remove_modifier（它往 sub_modifier 里加，对任何格子都"不相等"），
    /// 也别和 Style::default() 比（Buffer::empty 的格子带 Color::Reset）。
    fn is_reversed(buf: &Buffer, x: u16, y: u16) -> bool {
        let st = buf[(x, y)].style();
        st.add_modifier(ratatui::style::Modifier::REVERSED) == st
    }

    #[test]
    fn close_confirm_dialog_warns_with_target() {
        let mut view = View::new();
        view.cards = vec![Card { id: 7, name: "千岛".into(), state: "idle".into(), model: String::new(), activity: String::new(), summary: String::new(), memory_mb: 0, bot: false, pinned: false, bot_name: String::new() }];
        view.close_confirm = Some(7);
        let rect = rename_rect(100, 30);
        let mut buf = Buffer::empty(rect);
        close_confirm_dialog(&view).render(rect, &mut buf);
        let txt: String = buf.content().iter().map(|c| c.symbol()).collect::<String>().replace(' ', "");
        assert!(txt.contains("⚠关闭tab#7"), "标题点名目标: {txt}");
        assert!(txt.contains("千岛"), "写明将被关的会话");
        assert!(txt.contains("确认关闭") && txt.contains("取消"), "两个出口都写明");
    }

    #[test]
    fn rename_dialog_renders_centered_with_input() {
        let mut view = View::new();
        view.renaming = true;
        view.focused = 33;
        view.rename_buf.extend("新名字".bytes());
        let rect = rename_rect(100, 30);
        assert_eq!((rect.width, rect.height), (48, 5));
        let mut buf = Buffer::empty(Rect::new(0, 0, 100, 30));
        rename_dialog(&view).render(rect, &mut buf);
        // 宽字符每格一字后跟占位空格，拼回去再查
        let txt: String = buf.content().iter().map(|c| c.symbol()).collect::<String>().replace(' ', "");
        assert!(txt.contains("重命名tab#33") && txt.contains("新名字") && txt.contains("Enter确认"), "弹窗内容: {txt}");
        let (cx, _) = rename_caret(&view, Rect::new(0, 0, 100, 30));
        assert!(cx > rect.x && cx < rect.x + rect.width, "光标在框内");
    }

    #[test]
    fn rename_caret_matches_rendered_cells() {
        // 光标列必须落在「格子」上：从渲染出的 buffer 找输入行里"岛"的实际列，
        // 光标停在"千"后=该列。标签宽曾写死 5（实际 " 名字 "=6），中文全宽时正好盖字。
        let mut view = View::new();
        view.renaming = true;
        view.rename_buf.extend("千岛".bytes());
        view.rename_pos = "千".len();
        let area = Rect::new(0, 0, 100, 30);
        let rect = rename_rect(100, 30);
        let mut buf = Buffer::empty(area);
        rename_dialog(&view).render(rect, &mut buf);
        let (cx, cy) = rename_caret(&view, area);
        let row = rect.y + 2;
        assert_eq!(cy, row, "光标要在输入行");
        let island = (rect.x..rect.x + rect.width)
            .find(|&x| buf[(x, row)].symbol() == "岛")
            .expect("岛在输入行");
        assert_eq!(cx, island, "光标应紧贴 千 之后");
        // 光标移到行尾：停在 岛 之后一格
        view.rename_pos = view.rename_buf.len();
        assert_eq!(rename_caret(&view, area).0, island + 2);
        // bot 锁定段：重渲染（带前缀），pos=0 光标要落在任务名第一字「千」所在列
        view.rename_prefix = "xops".into();
        view.rename_pos = 0;
        let mut buf2 = Buffer::empty(area);
        rename_dialog(&view).render(rect, &mut buf2);
        let qian = (rect.x..rect.x + rect.width)
            .find(|&x| buf2[(x, row)].symbol() == "千")
            .expect("千在输入行");
        assert_eq!(rename_caret(&view, area).0, qian, "锁定段后光标贴着任务名首字");
    }

    #[test]
    fn csi_edit_keys_parse_and_move_cursor() {        assert_eq!(parse_edit_key(b"\x1b[D"), Some((3, EditKey::Left)));
        assert_eq!(parse_edit_key(b"\x1b[1;5C"), Some((6, EditKey::WordRight)));
        assert_eq!(parse_edit_key(b"\x1b[1~"), Some((4, EditKey::Home)));
        assert_eq!(parse_edit_key(b"\x1b[3~"), Some((4, EditKey::Del)));
        assert_eq!(parse_edit_key(b"\x1b[200~"), Some((6, EditKey::Ignore)), "括号粘贴标记不许被当按键吃");
        assert_eq!(parse_edit_key(b"\x1b[1;"), None, "半截序列继续等");
        assert!(csi_body_pending(b"\x1b[1;") && esc_may_continue(b"\x1b[1;", 0), "半截 CSI 必须等续字节");
        assert!(!esc_may_continue(b"\x1b[1;", 2), "两拍无续才放行");
    }

    #[test]
    fn rename_editing_middle_insert_delete() {
        let mut view = View::new();
        view.renaming = true;
        view.rename_buf.extend("AB中".bytes());
        view.rename_pos = view.rename_buf.len();
        apply_edit_key(&mut view, EditKey::Left);
        assert_eq!(view.rename_pos, "AB".len(), "左移跨过一个宽字符");
        apply_edit_key(&mut view, EditKey::Left);
        assert_eq!(view.rename_pos, 1);
        // 光标在 A|B 之间退格 → 删掉 A（del_before 自己完成删除并返回新位置）
        assert_eq!(del_before(&mut view.rename_buf, view.rename_pos), 0);
        view.rename_pos = 0;
        assert_eq!(String::from_utf8_lossy(&view.rename_buf).as_ref(), "B中");
        view.rename_buf.insert(0, b'X'); // X|B中
        assert_eq!(String::from_utf8_lossy(&view.rename_buf).as_ref(), "XB中");
        apply_edit_key(&mut view, EditKey::End);
        assert_eq!(view.rename_pos, view.rename_buf.len());
        // Del 删光标后面的字（宽字符整删）
        let before = view.rename_buf.clone();
        apply_edit_key(&mut view, EditKey::Left);
        apply_edit_key(&mut view, EditKey::Del);
        assert_eq!(String::from_utf8_lossy(&view.rename_buf).as_ref(), "XB", "Del 删掉整字 {before:?}");
    }

    #[test]
    fn split_esc_hold_rules() {
        // 断包在 ESC 处的鼠标序：等两拍定性，不许立刻当按键杀改名态（用户报回归）。
        assert!(esc_may_continue(b"\x1b", 0));
        assert!(esc_may_continue(b"\x1b[", 1));
        assert!(!esc_may_continue(b"\x1b", 2), "真 Esc 两拍无续字节照旧能退");
        assert!(!esc_may_continue(b"\x1b[<35;1;1M", 0), "整段鼠标序由前一支守卫处理");
        assert!(!esc_may_continue(b"a", 0));
    }

    #[test]
    fn selection_keeps_reading_order() {
        let rows = vec![
            vec![crate::proto::Paint { text: "hello".into(), fg: None, bg: None, bold: false, reverse: false, width: 5 }],
            vec![crate::proto::Paint { text: "world".into(), fg: None, bg: None, bold: false, reverse: false, width: 5 }],
        ];
        assert_eq!(super::selected_text(&rows, (0, 1, 1, 2)), "ello\nwor");
    }
}

fn send_resize(
    sock: &mut std::os::unix::net::UnixStream,
    term: &Terminal<ratatui::backend::CrosstermBackend<std::io::Stdout>>,
    view: &View,
) -> Result<(), String> {
    let size = term.size().unwrap_or(ratatui::layout::Size { width: 80, height: 24 });
    send(sock, &ClientMsg::Resize {
        cols: pane_cols(size.width, view.sidebar_visible, view.sidebar_width),
        rows: size.height,
        view: String::new(),
    })
}

fn send(sock: &mut std::os::unix::net::UnixStream, msg: &ClientMsg) -> Result<(), String> {
    let mut line = serde_json::to_string(msg).map_err(|e| e.to_string())?;
    line.push('\n');
    sock.set_nonblocking(false).map_err(|e| e.to_string())?;
    sock.set_write_timeout(Some(Duration::from_secs(2))).map_err(|e| e.to_string())?;
    let result = sock
        .write_all(line.as_bytes())
        .map_err(|e| if e.kind() == std::io::ErrorKind::BrokenPipe { DAEMON_GONE.to_string() } else { e.to_string() });
    let _ = sock.set_nonblocking(true);
    result
}


