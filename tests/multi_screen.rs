//! 多屏幕验收：两个不同尺寸的客户端同时连同一个 daemon。
//! 三档都要真验：controller 锁（不互踩尺寸）、per-client 焦点（各看各的 tab）、
//! per-client 重排（窄屏幕拿到的是折行后的内容，不是被裁掉右边）。

mod common;

use common::Daemon;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::time::{Duration, Instant};

/// 一个"屏幕"：有自己的终端尺寸，独立收发。
struct Screen {
    stream: UnixStream,
    buf: Vec<u8>,
    cols: u16,
    rows: u16,
    /// 最近收到的 screen/layout 要缓存：screen 只在有变化时推，
    /// 读走一次再找就只剩空帧了。
    frame: Option<serde_json::Value>,
    layout: Option<serde_json::Value>,
}

impl Screen {
    fn open(dir: &std::path::Path, cols: u16, rows: u16) -> Screen {
        Screen::open_named(dir, cols, rows, "")
    }

    /// 带屏幕名字（--view 的等价物）：daemon 会按名字恢复这台屏幕上次在看的 tab。
    fn open_named(dir: &std::path::Path, cols: u16, rows: u16, name: &str) -> Screen {
        let mut stream = UnixStream::connect(dir.join("pi-dock.sock")).unwrap();
        stream.set_nonblocking(true).ok();
        let mut s = Screen { stream, buf: Vec::new(), cols, rows, frame: None, layout: None };
        s.send(&format!(r#"{{"op":"attach","cols":{cols},"rows":{rows},"view":"{name}"}}"#));
        s.send(&format!(r#"{{"op":"resize","cols":{cols},"rows":{rows}}}"#));
        std::thread::sleep(Duration::from_millis(300));
        s.pump(1.0);
        s
    }

    fn send(&mut self, msg: &str) {
        self.stream.set_nonblocking(false).ok();
        let _ = self.stream.write_all(format!("{msg}\n").as_bytes());
        let _ = self.stream.flush();
        self.stream.set_nonblocking(true).ok();
    }

    fn input(&mut self, text: &str) {
        self.send(&format!(r#"{{"op":"input","data":"{text}\n"}}"#));
    }

    /// 收干当前缓冲，返回解析出的消息。
    fn pump(&mut self, secs: f32) -> Vec<serde_json::Value> {
        let end = Instant::now() + Duration::from_secs_f32(secs);
        let mut chunk = [0u8; 65536];
        while Instant::now() < end {
            match self.stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => self.buf.extend_from_slice(&chunk[..n]),
                Err(_) => std::thread::sleep(Duration::from_millis(30)),
            }
        }
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.buf.drain(..=pos).collect();
            if let Ok(v) = serde_json::from_slice::<serde_json::Value>(&line) {
                match v.get("op").and_then(|o| o.as_str()) {
                    Some("screen") => self.frame = Some(v.clone()),
                    Some("layout") => self.layout = Some(v.clone()),
                    _ => {}
                }
                out.push(v);
            }
        }
        out
    }

    /// 先等一帧新的（输入命令一定会让 daemon 重推），等不到就退回最近缓存的那帧。
    /// 之前写成"有缓存就直接返回"，结果拿到的是输入命令之前的旧屏，断言全假通过/假失败。
    fn last_of(&mut self, op: &str, secs: f32) -> Option<serde_json::Value> {
        let stale = match op {
            "screen" => self.frame.clone(),
            "layout" => self.layout.clone(),
            _ => None,
        };
        let mut fresh = None;
        for _ in 0..8 {
            for msg in self.pump(secs / 8.0) {
                if msg.get("op").and_then(|o| o.as_str()) == Some(op) {
                    fresh = Some(msg.clone());
                }
            }
            if fresh.is_some() {
                break;
            }
        }
        fresh.or(stale)
    }

    /// 屏幕全文（把 runs 拼回文本行）。
    fn text(&mut self) -> String {
        let screen = self.last_of("screen", 1.5).expect("该有 screen 帧");
        screen["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| match row {
                serde_json::Value::String(s) => s.clone(),
                other => other
                    .as_array()
                    .map(|runs| runs.iter().filter_map(|r| r["text"].as_str()).collect::<String>())
                    .unwrap_or_default(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 每行的显示宽度。
    fn widths(&mut self) -> Vec<usize> {
        let screen = self.last_of("screen", 1.5).expect("该有 screen 帧");
        screen["rows"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| match row {
                serde_json::Value::String(s) => s.chars().count(),
                other => other
                    .as_array()
                    .map(|runs| {
                        runs.iter()
                            .filter_map(|r| r["text"].as_str())
                            .map(|t| unicode_width::UnicodeWidthStr::width(t))
                            .sum()
                    })
                    .unwrap_or(0),
            })
            .collect()
    }

    /// (sidebar_visible, sidebar_width)，来自 daemon 推给这台屏幕的那份 layout。
    fn sidebar(&mut self) -> (bool, u16) {
        let m = self.last_of("layout", 1.5).expect("该有 layout");
        (
            m["sidebar_visible"].as_bool().unwrap_or(true),
            m["sidebar_width"].as_u64().unwrap_or(0) as u16,
        )
    }

    fn focused(&mut self) -> u64 {
        self.last_of("layout", 1.5).expect("该有 layout")["focused"]
            .as_u64()
            .unwrap_or(0)
    }
}

/// 目录必须带 tag：测试并行跑，共用一个目录时先结束的会把别人的 socket 删掉。
fn dir_for(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pi-dock-multiscreen-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn daemon_with_two_tabs(tag: &str) -> (Daemon, Vec<u64>) {
    // 目录必须带 tag：三个测试并行跑，共用一个目录时先结束的会把别人的 socket 删掉。
    let dir = std::env::temp_dir().join(format!("pi-dock-multiscreen-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let d = Daemon::spawn(dir);
    let mut big = Screen::open(&d.dir, 100, 30);
    big.input("echo 屏幕A");
    std::thread::sleep(Duration::from_millis(600));
    big.send(r#"{"op":"new","args":""}"#);
    std::thread::sleep(Duration::from_millis(800));
    big.input("echo 屏幕B");
    std::thread::sleep(Duration::from_millis(600));
    let ids: Vec<u64> = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(d.dir.join("layout.json")).unwrap())
        .unwrap()["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_u64().unwrap())
        .collect();
    (d, ids)
}

#[test]
fn a_second_smaller_screen_does_not_shrink_the_shared_pty() {
    // controller 锁：PTY 尺寸属于第一个 attach 的客户端，小屏幕接进来不许改它。
    let (d, _ids) = daemon_with_two_tabs("a");
    let mut big = Screen::open(&d.dir, 100, 30);
    big.input("stty size");
    std::thread::sleep(Duration::from_millis(700));
    let before = big.text();
    assert!(before.contains("30 100"), "controller 尺寸下 stty 该报 30 100：\n{before}");

    let small = Screen::open(&d.dir, 60, 20);
    std::thread::sleep(Duration::from_millis(800));
    drop(small);

    big.input("stty size");
    std::thread::sleep(Duration::from_millis(700));
    let after = big.text();
    assert!(
        after.contains("30 100"),
        "controller 尺寸下 stty 该报 30 100：\n{after}"
    );
    // 光查 contains("30 100") 会假通过：第一次 stty 的输出还在屏上。
    // 必须同时确认没被小屏幕改成 20 60。
    assert!(
        !after.contains("20 60"),
        "小屏幕接进来后 PTY 被改了（controller 锁失效）：\n{after}"
    );
}

#[test]
fn each_screen_can_follow_its_own_tab() {
    // per-client 焦点：两个屏幕看不同 tab，内容互不干扰。
    let (d, ids) = daemon_with_two_tabs("b");
    assert!(ids.len() >= 2, "该有两个 tab，实际 {ids:?}");

    let mut a = Screen::open(&d.dir, 100, 30);
    let mut b = Screen::open(&d.dir, 60, 20);
    a.send(&format!(r#"{{"op":"focus","id":{}}}"#, ids[0]));
    b.send(&format!(r#"{{"op":"focus","id":{}}}"#, ids[1]));
    std::thread::sleep(Duration::from_millis(900));

    assert_eq!(a.focused(), ids[0], "屏幕 A 的焦点被别的屏幕抢了");
    assert_eq!(b.focused(), ids[1], "屏幕 B 的焦点被别的屏幕抢了");

    let text_a = a.text();
    let text_b = b.text();
    assert!(text_a.contains("屏幕A") && !text_a.contains("屏幕B"), "屏幕 A 该只看 tab{}\n{}", ids[0], text_a);
    assert!(text_b.contains("屏幕B") && !text_b.contains("屏幕A"), "屏幕 B 该只看 tab{}\n{}", ids[1], text_b);
}

#[test]
fn each_screen_reopens_on_its_own_tab() {
    // 回归：新客户端一律落到全局 focused，两台屏幕一重开就叠在同一个 tab 上抢尺寸
    // （用户截图里 client 2 和 client 20 都是 view=10）。
    let dir = dir_for("viewmemory");
    std::fs::write(
        dir.join("layout.json"),
        r#"{"version":1,"next_id":3,"focused":1,"sidebar_visible":true,"sidebar_width":32,
           "views":{"140x40":2,"60x20":1},
           "tabs":[{"id":1,"cwd":"/root","session":null,"manual_name":null,"auto_title":"","args":[]},
                   {"id":2,"cwd":"/root","session":null,"manual_name":null,"auto_title":"","args":[]}]}"#,
    )
    .unwrap();
    let d = Daemon::spawn(dir);
    std::thread::sleep(Duration::from_secs(4));
    let mut desk = Screen::open_named(&d.dir, 140, 40, "");
    let mut laptop = Screen::open_named(&d.dir, 60, 20, "");
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(desk.focused(), 2, "140 列的屏幕该回到它自己的 tab 2");
    assert_eq!(laptop.focused(), 1, "60 列的屏幕该回到它自己的 tab 1");

    // 拖过窗口、尺寸不再精确相等时，按最接近的宽度认人。
    let mut dragged = Screen::open_named(&d.dir, 132, 40, "");
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(dragged.focused(), 2, "宽度 132 该认到 140x40 那条记忆");
}

#[test]
fn each_screen_keeps_its_own_sidebar_settings() {
    // 回归：侧栏开关和宽度原来存在全局 layout 里，一台改了另一台被迫跟着变。
    // 单 daemon 多屏幕时它们只是同一批会话的两个视图，界面设置该各管各的。
    let dir = dir_for("sidebar");
    let d = Daemon::spawn(dir);
    let mut big = Screen::open(&d.dir, 140, 40);
    let mut small = Screen::open(&d.dir, 60, 20);
    std::thread::sleep(Duration::from_millis(800));

    big.send(r#"{"op":"sidebar","visible":true,"width":50}"#);
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(big.sidebar(), (true, 50), "大屏该拿到自己设的宽度");
    assert_eq!(small.sidebar(), (true, 32), "小屏不该被大屏带跑（回落全局默认）");

    small.send(r#"{"op":"sidebar","visible":false,"width":20}"#);
    std::thread::sleep(Duration::from_millis(900));
    assert_eq!(small.sidebar(), (false, 20), "小屏自己的设置");
    assert_eq!(big.sidebar(), (true, 50), "大屏不该被小屏带跑");

    // 两份设置都要落盘，重启后各回各的。
    let saved: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(d.dir.join("layout.json")).unwrap()).unwrap();
    let screens = saved["screens"].as_object().expect("layout 里该有 screens map");
    assert_eq!(screens.len(), 2, "两台屏幕各一份配置，实际 {screens:?}");
}

#[test]
fn the_screen_you_are_typing_on_gets_the_perfect_layout() {
    // 一个 PTY 只有一个 winsize，所以"两台都完美"只能理解成：
    // 谁在敲键盘谁拿到完美排版，另一台拿重排内容。
    // 关键是切换要有意义、不来回抖：同一台连续输入不该重复 resize。
    let dir = dir_for("active");
    let d = Daemon::spawn(dir);
    std::thread::sleep(Duration::from_secs(4));
    let mut laptop = Screen::open(&d.dir, 60, 20);
    let mut desk = Screen::open(&d.dir, 140, 40);

    laptop.input("stty size");
    std::thread::sleep(Duration::from_millis(1200));
    assert!(laptop.text().contains("20 60"), "笔记本敲键盘该拿到自己的尺寸");

    desk.input("stty size");
    std::thread::sleep(Duration::from_millis(1200));
    assert!(desk.text().contains("40 140"), "台式机敲键盘该接管尺寸");

    // 同一台再敲两次，尺寸不许来回跳（上一版就是 attach 全宽 + resize 扣侧栏，
    // 一帧里改两次，画面来回抖）。
    desk.input("stty size");
    std::thread::sleep(Duration::from_millis(700));
    desk.input("stty size");
    std::thread::sleep(Duration::from_millis(1200));
    let stable = desk.text();
    assert!(stable.contains("40 140"), "台式机连续输入后尺寸被抖走了：\n{stable}");
    assert!(!stable.contains("20 60\n"), "不该又变回笔记本的尺寸：\n{stable}");

    // 笔记本此时拿到的是重排后的内容，行宽不超过自己的 60 列。
    let widths = laptop.widths();
    let too_wide: Vec<usize> = widths.iter().copied().filter(|w| *w > 60).collect();
    assert!(too_wide.is_empty(), "笔记本收到了超过自己宽度的行（没重排）: {too_wide:?}");

    // 笔记本再敲，尺寸回到它那边。
    laptop.input("stty size");
    std::thread::sleep(Duration::from_millis(1400));
    assert!(laptop.text().contains("20 60"), "笔记本敲键盘该拿回尺寸");
}

#[test]
fn narrow_screen_gets_wrapped_rows_not_a_cut_off_view() {
    // per-client 重排：PTY 是 100 列，60 列的屏幕必须收到折行后的行，
    // 而不是右边被切掉的同一份。
    let (d, _ids) = daemon_with_two_tabs("a");
    let mut wide = Screen::open(&d.dir, 100, 30);
    wide.input("echo 这是一段很长的中文内容用来验证折行aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    std::thread::sleep(Duration::from_millis(800));

    let mut small = Screen::open(&d.dir, 60, 20);
    let widths = small.widths();
    assert!(!widths.is_empty(), "窄屏没收到 screen");
    let too_wide: Vec<usize> = widths.iter().copied().filter(|w| *w > 60).collect();
    assert!(too_wide.is_empty(), "窄屏收到了超过自己宽度的行（没重排）: {too_wide:?}");

    let text = small.text();
    let head = "这是一段很长的中文内容用来验证折行";
    assert!(text.contains(&head[..head.len().min(18)]), "窄屏里连长行的开头都没有：\n{text}");
    assert!(text.contains("aaaa"), "长行被裁掉了：\n{text}");
}
