use base64::{engine::general_purpose::{STANDARD, STANDARD_NO_PAD}, Engine};

const SPIN: &[char] = &['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏', '×', '·'];

/// Drop the braille / done / error mark `pi-tab-title` puts in front of the name.
pub fn strip_run_icon(title: &str) -> String {
    let t = title.trim();
    let mut chars = t.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    if SPIN.contains(&first) {
        let rest: String = chars.collect();
        if let Some(rest) = rest.strip_prefix(' ') {
            return rest.trim().to_string();
        }
        if rest.is_empty() {
            return String::new();
        }
    }
    t.to_string()
}

pub fn useful_title(title: &str) -> Option<String> {
    let name = strip_run_icon(title);
    if name.is_empty() || name == "π" || name == "pi" {
        return None;
    }
    // pi 刚启动时终端标题就是它自己的命令行（`pi --session /…/x.jsonl`），不是会话名。
    if name.contains(".jsonl") || name.contains(" --") {
        return None;
    }
    Some(name)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatusState {
    Idle,
    Working,
    Blocked,
    Done,
    Error,
    Clear,
}

impl StatusState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle | Self::Clear => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
            Self::Done => "done",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Seen {
    Title(String),
    Status(StatusState),
    /// Root record only. `None` msg is fine. Child records are not emitted.
    QueryStatus,
    QueryDa1,
    QueryDa2,
    QueryCpr,
    PromptStart,
}

#[derive(Debug)]
enum St {
    Ground,
    Esc,
    Osc,
    OscEsc,
    Csi,
}

pub struct Watch {
    st: St,
    buf: Vec<u8>,
    discard: bool,
}

impl Default for Watch {
    fn default() -> Self {
        Self { st: St::Ground, buf: Vec::new(), discard: false }
    }
}

impl Watch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Vec<Seen> {
        let mut out = Vec::new();
        for &b in bytes {
            if let Some(ev) = self.byte(b) {
                out.push(ev);
            }
        }
        out
    }

    fn byte(&mut self, b: u8) -> Option<Seen> {
        match self.st {
            St::Ground => {
                if b == 0x1b {
                    self.st = St::Esc;
                }
                None
            }
            St::Esc => {
                self.st = match b {
                    b']' => {
                        self.buf.clear();
                        self.discard = false;
                        St::Osc
                    }
                    b'[' => {
                        self.buf.clear();
                        St::Csi
                    }
                    _ => St::Ground,
                };
                None
            }
            St::Osc => {
                if b == 0x07 {
                    return self.finish_osc();
                }
                if b == 0x1b {
                    self.st = St::OscEsc;
                    return None;
                }
                if self.buf.len() >= 4096 {
                    self.discard = true;
                } else {
                    self.buf.push(b);
                }
                None
            }
            St::OscEsc => {
                if b == b'\\' {
                    return self.finish_osc();
                }
                self.discard = true;
                self.st = St::Ground;
                self.buf.clear();
                None
            }
            St::Csi => {
                self.buf.push(b);
                if self.buf.len() > 64 {
                    self.buf.clear();
                    self.st = St::Ground;
                    return None;
                }
                if (0x40..=0x7e).contains(&b) {
                    let csi = String::from_utf8_lossy(&self.buf).into_owned();
                    self.buf.clear();
                    self.st = St::Ground;
                    return csi_event(&csi);
                }
                None
            }
        }
    }

    fn finish_osc(&mut self) -> Option<Seen> {
        let discard = self.discard;
        let raw = String::from_utf8_lossy(&self.buf).into_owned();
        self.buf.clear();
        self.discard = false;
        self.st = St::Ground;
        if discard || raw.len() > 4096 {
            return None;
        }
        osc_event(&raw)
    }
}

fn csi_event(csi: &str) -> Option<Seen> {
    match csi {
        "c" | "0c" => Some(Seen::QueryDa1),
        ">c" | ">0c" => Some(Seen::QueryDa2),
        "6n" => Some(Seen::QueryCpr),
        _ => None,
    }
}

fn osc_event(body: &str) -> Option<Seen> {
    if let Some(title) = body.strip_prefix("0;").or_else(|| body.strip_prefix("2;")) {
        return Some(Seen::Title(title.to_string()));
    }
    if let Some(rest) = body.strip_prefix("133;") {
        if rest == "A" || rest.starts_with("A;") {
            return Some(Seen::PromptStart);
        }
        return None;
    }
    let rest = body.strip_prefix("7501;")?;
    if rest == "?" {
        return Some(Seen::QueryStatus);
    }
    let report = parse_7501(rest)?;
    if report.child {
        return None;
    }
    if report.prompt {
        return Some(Seen::PromptStart);
    }
    Some(Seen::Status(report.state))
}

struct Report {
    state: StatusState,
    child: bool,
    prompt: bool,
}

fn parse_7501(body: &str) -> Option<Report> {
    let mut state: Option<StatusState> = None;
    let mut child = false;
    let mut msg_bad = false;
    for pair in body.split(':') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let k = k.trim();
        let v = v.trim();
        if k.is_empty() || k.len() > 16 || !k.bytes().all(|b| b.is_ascii_lowercase()) {
            continue;
        }
        if !v.bytes().all(|b| {
            matches!(b, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'_' | b'.' | b',' | b'+' | b'/' | b'=' | b'-')
        }) {
            continue;
        }
        match k {
            "state" => {
                state = Some(match v {
                    "idle" => StatusState::Idle,
                    "working" => StatusState::Working,
                    "blocked" => StatusState::Blocked,
                    "done" => StatusState::Done,
                    "error" => StatusState::Error,
                    "clear" => StatusState::Clear,
                    _ => return None,
                });
            }
            "id" => child = true,
            "msg" | "title" => {
                if v.len() > 2732 || decode_text(v).is_none() {
                    msg_bad = true;
                }
            }
            _ => {}
        }
    }
    if msg_bad {
        return None;
    }
    Some(Report { state: state?, child, prompt: false })
}

fn decode_text(v: &str) -> Option<String> {
    let bytes = STANDARD.decode(v).or_else(|_| STANDARD_NO_PAD.decode(v)).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    if text.chars().any(|c| {
        let u = c as u32;
        u < 0x20 || u == 0x7f || (0x80..0xa0).contains(&u)
    }) {
        return None;
    }
    Some(text)
}

pub fn after_input(state: &str) -> &str {
    match state {
        "done" | "error" => "idle",
        other => other,
    }
}

pub fn after_prompt(state: &str) -> &str {
    match state {
        "working" | "blocked" => "idle",
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_spinner_and_ignores_pi_mark() {
        assert_eq!(strip_run_icon("⠹ 重写 herdr"), "重写 herdr");
        assert_eq!(strip_run_icon("× 失败"), "失败");
        assert_eq!(strip_run_icon("· 完成"), "完成");
        assert_eq!(useful_title("π"), None);
        assert_eq!(useful_title("hello").as_deref(), Some("hello"));
    }

    #[test]
    fn parses_status_title_and_queries() {
        let mut w = Watch::new();
        let ev = w.feed(b"\x1b]0;Hello\x07\x1b]7501;state=working\x1b\\\x1b[6n\x1b[c\x1b[>c\x1b]7501;?\x07");
        assert!(ev.contains(&Seen::Title("Hello".into())));
        assert!(ev.contains(&Seen::Status(StatusState::Working)));
        assert!(ev.contains(&Seen::QueryCpr));
        assert!(ev.contains(&Seen::QueryDa1));
        assert!(ev.contains(&Seen::QueryDa2));
        assert!(ev.contains(&Seen::QueryStatus));
    }

    #[test]
    fn skips_bad_pairs_and_rejects_limits() {
        let mut w = Watch::new();
        let ev = w.feed(b"\x1b]7501;state=blocked:nope:kind=question\x07");
        assert_eq!(ev, vec![Seen::Status(StatusState::Blocked)]);

        let msg = base64::engine::general_purpose::STANDARD.encode("Apply 3");
        let seq = format!("\x1b]7501;state=blocked:msg={msg}\x07");
        let ev = w.feed(seq.as_bytes());
        assert_eq!(ev, vec![Seen::Status(StatusState::Blocked)]);

        let ev = w.feed(b"\x1b]7501;state=nope\x07");
        assert!(ev.is_empty());

        let ev = w.feed(b"\x1b]7501;state=working:id=build\x07");
        assert!(ev.is_empty(), "child records do not drive the card");

        let huge = format!("\x1b]7501;{}state=working\x07", "x".repeat(5000));
        assert!(w.feed(huge.as_bytes()).is_empty());
    }

    #[test]
    fn prompt_clears_only_running_states() {
        assert_eq!(after_prompt("working"), "idle");
        assert_eq!(after_prompt("blocked"), "idle");
        assert_eq!(after_prompt("done"), "done");
        assert_eq!(after_input("done"), "idle");
        assert_eq!(after_input("error"), "idle");
        assert_eq!(after_input("working"), "working");
    }

    #[test]
    fn osc_133_prompt_is_prompt_start() {
        let mut w = Watch::new();
        assert_eq!(w.feed(b"\x1b]133;A\x07"), vec![Seen::PromptStart]);
        assert!(w.feed(b"\x1b]133;C\x07").is_empty());
    }
}
