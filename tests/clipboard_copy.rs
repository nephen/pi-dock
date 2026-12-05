//! 框选复制的真链路。之前的 bug：copy_text 只试 wl-copy，WSL2 上根本没装，
//! spawn 失败就静默什么都不做——界面看起来"复制了"，剪贴板是空的。

use pi_dock::ui::{copy_text, which};

#[test]
fn which_does_not_execute_the_candidate() {
    assert!(which("/bin/sh"));
    assert!(!which("pi-dock-不存在-的工具"));
    // 带路径的要走 is_file 分支
    assert!(!which("/nonexistent/clip.exe"));
}

#[test]
fn empty_selection_is_reported_not_silently_dropped() {
    assert_eq!(copy_text("").unwrap_err(), "没选中内容");
}

/// 有 clip.exe 的机器（WSL）上真写一次剪贴板，再读回来验证中文没乱码。
/// 注意这条测试会覆盖系统剪贴板。
#[test]
fn copy_text_actually_lands_in_the_windows_clipboard() {
    if !which("powershell.exe") {
        eprintln!("跳过：本机没有 powershell.exe（非 WSL）");
        return;
    }
    let marker = format!("pi-dock-clip-测试-{}", std::process::id());
    let report = copy_text(&marker).expect("复制该返回成功方式");
    assert!(report.contains("已复制"), "提示该说清走了哪条路: {report}");
    // WSL 上 powershell.exe 冷启动可能要几百毫秒，写入未必立刻可见 —— 轮询读回。
    let mut got = String::new();
    for _ in 0..25 {
        std::thread::sleep(std::time::Duration::from_millis(200));
        // Get-Clipboard 的 stdout 默认按控制台代码页（这台是 GBK）输出，必须显式要 UTF-8。
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; Get-Clipboard"])
            .output()
            .expect("跑 powershell");
        got = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n").trim_end().to_string();
        if got == marker {
            return;
        }
    }
    panic!("剪贴板内容不对（编码或写入链路有问题）：读回 {got:?}，期望 {marker:?}");
}
