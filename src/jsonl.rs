use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub model: String,
    pub last_user: String,
    pub session_name: String,
    pub cwd: String,
}

impl Summary {
    fn empty() -> Self {
        Self {
            model: String::new(),
            last_user: String::new(),
            session_name: String::new(),
            cwd: String::new(),
        }
    }
}

const HEAD: u64 = 256 * 1024;
const CHUNK: u64 = 256 * 1024;
const LOOKBACK: u64 = 4 * 1024 * 1024;

pub fn read_summary(path: &Path) -> Summary {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return Summary::empty(),
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut sum = Summary::empty();
    if len <= HEAD + CHUNK {
        let all = read_at(&mut file, 0, len);
        apply(&all, &mut sum);
        return sum;
    }
    apply(&read_at(&mut file, 0, HEAD), &mut sum);
    // 从尾部逐块往前，找到第一个带用户消息的块就停。会话结尾常常是几兆的模型输出和
    // 工具结果，只看固定尾部窗口会把用户消息挤出去，卡片就突然显示成「新会话」。
    // shortcut: 最后一条用户消息距文件尾超过 LOOKBACK 时仍会显示「新会话」。
    let floor = len.saturating_sub(LOOKBACK).max(HEAD);
    let mut cut = floor;
    let mut end = len;
    while end > floor {
        let start = end.saturating_sub(CHUNK).max(floor);
        if has_user(&read_at(&mut file, start, end)) {
            cut = start;
            break;
        }
        end = start;
    }
    // cut 不是行首，这一块的开头半行 JSON 解不开会被跳过；它不可能是最后一条用户消息，
    // 后面的完整行会覆盖掉需要的字段。
    apply(&read_at(&mut file, cut, len), &mut sum);
    sum
}

fn apply(bytes: &[u8], into: &mut Summary) {
    let text = String::from_utf8_lossy(bytes);
    for line in text.split('\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        fold_line(&v, into);
    }
}

fn has_user(bytes: &[u8]) -> bool {
    let mut probe = Summary::empty();
    apply(bytes, &mut probe);
    !probe.last_user.is_empty()
}

fn read_at(file: &mut File, start: u64, end: u64) -> Vec<u8> {
    if end <= start {
        return Vec::new();
    }
    let mut buf = vec![0u8; (end - start) as usize];
    if file.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut got = 0usize;
    while got < buf.len() {
        match file.read(&mut buf[got..]) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(ref err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    buf.truncate(got);
    buf
}

fn fold_line(v: &serde_json::Value, into: &mut Summary) {
    let typ = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
    match typ {
        "model_change" => {
            if let Some(m) = v.get("modelId").and_then(|m| m.as_str()) {
                if !m.is_empty() {
                    into.model = m.to_string();
                }
            }
        }
        "session" => {
            if into.cwd.is_empty() {
                if let Some(c) = v.get("cwd").and_then(|c| c.as_str()) {
                    into.cwd = c.to_string();
                }
            }
        }
        "session_info" => {
            if let Some(n) = v.get("name").and_then(|n| n.as_str()) {
                if !n.is_empty() {
                    into.session_name = n.to_string();
                }
            }
        }
        "custom" => {
            if v.get("customType").and_then(|t| t.as_str()) == Some("auto-tab-name:v1") {
                if let Some(t) = v.pointer("/data/title").and_then(|t| t.as_str()) {
                    if !t.is_empty() {
                        into.session_name = t.to_string();
                    }
                }
            }
        }
        "message" => {
            if let Some(text) = user_text(v) {
                into.last_user = clip(&text, 200);
            }
        }
        _ => {}
    }
}

fn user_text(v: &serde_json::Value) -> Option<String> {
    let msg = v.get("message")?;
    if msg.get("role").and_then(|r| r.as_str()) != Some("user") {
        return None;
    }
    let content = msg.get("content")?;
    let text = if let Some(s) = content.as_str() {
        s.to_string()
    } else {
        content
            .as_array()?
            .iter()
            .filter_map(|p| {
                if p.get("type").and_then(|t| t.as_str()) == Some("text") {
                    p.get("text").and_then(|t| t.as_str()).map(|s| s.to_string())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.is_empty() { None } else { Some(one) }
}

fn clip(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn activity(mtime: Option<SystemTime>, dead: bool, now: SystemTime) -> String {
    if dead {
        return "已退出".into();
    }
    let Some(mtime) = mtime else {
        return "—".into();
    };
    let secs = now.duration_since(mtime).map(|d| d.as_secs()).unwrap_or(0);
    if secs < 10 {
        "刚刚".into()
    } else if secs < 60 {
        format!("{secs}秒前")
    } else if secs < 3600 {
        format!("{}分钟前", secs / 60)
    } else if secs < 86400 {
        format!("{}小时前", secs / 3600)
    } else {
        format!("{}天前", secs / 86400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn reads_model_name_and_last_user_not_tools() {
        let dir = std::env::temp_dir().join(format!("pi-dock-jsonl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.jsonl");
        let mut f = File::create(&path).unwrap();
        writeln!(f, r#"{{"type":"session","cwd":"/root","id":"abc"}}"#).unwrap();
        writeln!(f, r#"{{"type":"model_change","modelId":"old"}}"#).unwrap();
        writeln!(f, r#"{{"type":"session_info","name":"重写 herdr"}}"#).unwrap();
        writeln!(
            f,
            r#"{{"type":"message","message":{{"role":"user","content":[{{"type":"text","text":"第一句"}}]}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"message","message":{{"role":"toolResult","content":[{{"type":"text","text":"工具输出"}}]}}}}"#
        )
        .unwrap();
        writeln!(f, r#"{{"type":"model_change","modelId":"grok-4.7"}}"#).unwrap();
        writeln!(
            f,
            r#"{{"type":"message","message":{{"role":"user","content":"现在这个herdr\n我感觉不太好用"}}}}"#
        )
        .unwrap();
        let sum = read_summary(&path);
        assert_eq!(sum.model, "grok-4.7");
        assert_eq!(sum.session_name, "重写 herdr");
        assert_eq!(sum.last_user, "现在这个herdr 我感觉不太好用");
        assert_eq!(sum.cwd, "/root");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_user_message_outside_the_fixed_windows() {
        // 回归：用户消息被挤到 head 64KB 和 tail 256KB 之外时，卡片会显示「新会话」
        let dir = std::env::temp_dir().join(format!("pi-dock-jsonl-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.jsonl");
        let mut f = File::create(&path).unwrap();
        let bulk = |n: usize| "x".repeat(n);
        writeln!(f, r#"{{"type":"session","cwd":"/root","id":"abc"}}"#).unwrap();
        writeln!(f, r#"{{"type":"model_change","modelId":"grok-4.7"}}"#).unwrap();
        writeln!(f, r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"{}"}}]}}}}"#, bulk(100 * 1024)).unwrap();
        writeln!(f, r#"{{"type":"message","message":{{"role":"user","content":"夹在中间的一句"}}}}"#).unwrap();
        writeln!(f, r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"{}"}}]}}}}"#, bulk(600 * 1024)).unwrap();
        drop(f);
        let sum = read_summary(&path);
        assert_eq!(sum.last_user, "夹在中间的一句");
        assert_eq!(sum.model, "grok-4.7");
        assert_eq!(sum.cwd, "/root");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_session_name_sitting_past_the_head() {
        // 回归：pi 把会话名（session_info / auto-tab-name）写在文件早期，实测落在
        // 170KB 处；head 只有 64KB 时 session_name 永远为空，标题就没有兵底。
        let dir = std::env::temp_dir().join(format!("pi-dock-jsonl-name-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("named.jsonl");
        let mut f = File::create(&path).unwrap();
        let bulk = |n: usize| "y".repeat(n);
        writeln!(f, r#"{{"type":"session","cwd":"/root","id":"abc"}}"#).unwrap();
        writeln!(f, r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"{}"}}]}}}}"#, bulk(120 * 1024)).unwrap();
        writeln!(f, r#"{{"type":"session_info","name":"重写标签标题"}}"#).unwrap();
        // 命名之后又跑了大量输出，最后一条用户消息被挤到 1MB 外：反向回看只会从那里
        // 往後读，早期名字条目就只剩 head 窗口能拿到。
        writeln!(f, r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"{}"}}]}}}}"#, bulk(900 * 1024)).unwrap();
        writeln!(f, r#"{{"type":"message","message":{{"role":"user","content":"就这个"}}}}"#).unwrap();
        writeln!(f, r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"{}"}}]}}}}"#, bulk(300 * 1024)).unwrap();
        drop(f);
        assert!(path.metadata().unwrap().len() > HEAD + CHUNK);
        let sum = read_summary(&path);
        assert_eq!(sum.session_name, "重写标签标题");
        assert_eq!(sum.last_user, "就这个");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_activity() {
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(10_000);
        let mtime = now - std::time::Duration::from_secs(120);
        assert_eq!(activity(Some(mtime), false, now), "2分钟前");
        assert_eq!(activity(Some(mtime), true, now), "已退出");
    }
}
