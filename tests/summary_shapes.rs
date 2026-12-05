//! read_summary 在真实 session 文件形状下的取数行为。
//! 之前的 bug 就是因为测试数据形状是我随手造的（名字和最后一条用户消息挨太近），
//! 而 pi 真实写出来的 jsonl 是：会话名在 150–170KB，命名之后又能跑几兆输出。

use pi_dock::jsonl::read_summary;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;

fn tmp(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pi-dock-shape-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn bulk(n: usize) -> String {
    "z".repeat(n)
}

/// 写一条 assistant 长输出，模拟工具结果/模型输出把窗口撑开。
fn assistant(f: &mut File, n: usize) {
    writeln!(
        f,
        r#"{{"type":"message","message":{{"role":"assistant","content":[{{"type":"text","text":"{}"}}]}}}}"#,
        bulk(n)
    )
    .unwrap();
}

fn user(f: &mut File, text: &str) {
    writeln!(f, r#"{{"type":"message","message":{{"role":"user","content":"{text}"}}}}"#).unwrap();
}

fn header(f: &mut File) {
    writeln!(f, r#"{{"type":"session","cwd":"/root","id":"abc"}}"#).unwrap();
    writeln!(f, r#"{{"type":"model_change","modelId":"grok-4.7"}}"#).unwrap();
}

/// pi 给会话命名时写的条目（fold_line 里 session_info 和 auto-tab-name 都算名字）。
fn named(f: &mut File, name: &str) {
    writeln!(f, r#"{{"type":"custom","customType":"auto-tab-name:v1","data":{{"title":"{name}"}}}}"#).unwrap();
    writeln!(f, r#"{{"type":"session_info","name":"{name}"}}"#).unwrap();
}

#[test]
fn real_shape_name_at_150kb_and_last_user_at_the_tail() {
    // 线上十个 tab 里九个就是这个形状：名字在 150–170KB，之后又跑了一大段输出。
    let dir = tmp("midname");
    let path = dir.join("s.jsonl");
    let mut f = File::create(&path).unwrap();
    header(&mut f);
    assistant(&mut f, 150 * 1024);
    named(&mut f, "重写 herdr 的标签");
    assistant(&mut f, 2 * 1024 * 1024);
    user(&mut f, "标题怎么没了");
    assistant(&mut f, 300 * 1024);
    drop(f);
    let sum = read_summary(&path);
    assert_eq!(sum.session_name, "重写 herdr 的标签", "head 窗口够不到早期名字条目");
    assert_eq!(sum.last_user, "标题怎么没了");
    assert_eq!(sum.model, "grok-4.7");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn name_written_far_before_the_tail_is_known_unreachable() {
    // 钉住已知限制（线上 tab 1 就是这种：82MB 会话，命名在 3.4MB 处）。
    // head 256KB 和 4MB 反向回看都够不着，卡片名只能靠 OSC 标题那条路。
    let dir = tmp("farname");
    let path = dir.join("s.jsonl");
    let mut f = File::create(&path).unwrap();
    header(&mut f);
    assistant(&mut f, 300 * 1024);
    named(&mut f, "千岛");
    assistant(&mut f, 5 * 1024 * 1024);
    user(&mut f, "我加一档后，设置好 保存 了 然后没了");
    assistant(&mut f, 200 * 1024);
    drop(f);
    let sum = read_summary(&path);
    assert_eq!(sum.session_name, "", "这条限制变了就说明窗口改了，同步更新注释");
    assert_eq!(sum.last_user, "我加一档后，设置好 保存 了 然后没了", "最后一条用户消息仍要拿到");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn small_files_are_read_whole() {
    let dir = tmp("small");
    let path = dir.join("s.jsonl");
    let mut f = File::create(&path).unwrap();
    header(&mut f);
    user(&mut f, "第一句");
    named(&mut f, "小会话");
    user(&mut f, "最后一句");
    drop(f);
    assert!(path.metadata().unwrap().len() < 512 * 1024);
    let sum = read_summary(&path);
    assert_eq!(sum.session_name, "小会话");
    assert_eq!(sum.last_user, "最后一句");
    let _ = fs::remove_dir_all(&dir);
}
