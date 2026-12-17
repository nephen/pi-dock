use pi_dock::{daemon, dock_dir, import_herdr, instance_dir, layout, ui, update};
use std::io::Write;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            ui::teardown();
            eprintln!("pi-dock: {err}");
            ExitCode::from(1)
        }
    }
}

fn dispatch() -> Result<(), String> {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    // --view <名字>：告诉 daemon 这是哪台屏幕，好让它重开后回到自己那个 tab。
    let mut screen = String::new();
    let mut i = 0;
    while i + 1 < argv.len() {
        if argv[i] == "--view" {
            screen = argv.remove(i + 1);
            argv.remove(i);
        } else {
            i += 1;
        }
    }
    // --instance <名字>：起一套完全独立的 pi-dock（独立 daemon、layout、socket）。
    // 本地一套、ssh 远程一套时，两边的尺寸/侧栏/焦点就不可能再互相影响。
    let mut j = 0;
    while j + 1 < argv.len() {
        if argv[j] == "--instance" {
            let name = argv.remove(j + 1);
            argv.remove(j);
            // 显式参数盖过 PI_DOCK_DIR：环境变量可能是从外层（daemon 环境、pane）
            // 继承来的，不盖就会默默连到别人的 socket 上去。
            std::env::set_var("PI_DOCK_DIR", instance_dir(&name));
        } else {
            j += 1;
        }
    }
    let mut args = argv.into_iter();
    match args.next().as_deref() {
        Some("--server") => daemon::run_server(&dock_dir()),
        Some("stop") => stop(),
        Some("install-hook") => install_hook(),
        Some("uninstall-hook") => uninstall_hook(),
        Some("clip-test") => clip_test(args.next()),
        Some("send") => {
            let target = args.next().ok_or("用法: pi-dock send <tab-id|名字> <文本...>")?;
            let text = args.collect::<Vec<_>>().join(" ");
            if text.is_empty() {
                return Err("文本为空".into());
            }
            update::send(&target, &text)
        }
        Some("task") => {
            let sub = args.next().ok_or("用法: pi-dock task add|list|rm")?;
            let rest: Vec<String> = args.collect();
            update::task(&sub, &rest)
        }
        Some("watch") => update::watch(args.collect::<Vec<_>>()),
        Some("update") => {
            let rest: Vec<String> = args.collect();
            let (yes, handoff) = flags(&rest);
            let from_source = rest.iter().any(|a| a == "--source");
            update::run(yes, handoff, from_source)
        }
        // 内部用：新 daemon 去旧 daemon 手里领 PTY。
        Some("--import-handoff") => {
            let from = args.next().ok_or("--import-handoff 后面要 handoff socket 路径")?;
            let token = args.next().ok_or("--import-handoff 后面要 token")?;
            daemon::run_server_at(&dock_dir(), daemon::Start::Import { from: PathBuf::from(from), token })
        }
        Some("import-herdr") => import(args.any(|a| a == "--yes")),
        Some("--version") => {
            println!("pi-dock {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        Some("-h") | Some("--help") => {
            println!(
                "pi-dock\n  打开界面，没有 daemon 时拉起它\n  stop\n  clip-test [文本]  诊断剪贴板链路（写一次再读回比对）\n  --view <名字>   标记这是哪台屏幕，重开后回到它自己的 tab（多屏幕各看各的）\n  --instance <名> 起一套独立的 pi-dock（独立 daemon+layout+socket），本地和远程各一套互不干扰\n  install-hook    装 pi 会话扩展 + agent 技能（skill），让会话自报路径、agent 会用 task/send\n  update            从 GitHub Releases 下载产物→换二进制→重启 daemon→顺带刷新会话扩展 hook（有 tab 在跑会先拦一下）\n  update --handoff      同上但不打断：把 PTY 交给新 daemon\n  update --source       改用本地源码 cargo build（没网、或你改过代码）\n  --version             打印版本号\n  uninstall-hook\n  import-herdr --yes   停掉 Herdr，把 session.json 写成 layout\n  send <tab|名字> <文本>  往目标 pane 的 PTY 注入一行并回车（统一定时任务的手动 fire/调试口）\n  task add|list|rm      定期任务：add <tab> <名字> [--every 6h|--at 09:00|--weekly 1,3,5 --at 09:00|--monthly 1,15 --at 09:00] [--queue] [--spawn 'pi --bot x'] <消息...>，到点注入 [dock-task 名字] 头；--spawn = 目标不在线时按该命令拉起新 pane 再补发（离线唤醒）；tasks.json 随 daemon 目录持久\n  watch [任务名...]     订阅任务事件（task.fired/skipped/done/missed，NDJSON 逐行），Ctrl-C 退出\n  install-hook         装/更新 pi 会话扩展（含 (c) 主通道 hook_hello，新版需重启 daemon 才推 task_fire）\n\n界面里 Ctrl+b c 新建终端。在里面自己运行 pi，例如 pi --ssh 170-container:/data/jax"
            );
            Ok(())
        }
        Some(other) => Err(format!("未知参数 {other}")),
        None => open_ui(screen),
    }
}

fn open_ui(screen: String) -> Result<(), String> {
    let dir = dock_dir();
    daemon::ensure_server(&dir)?;
    let sock = std::os::unix::net::UnixStream::connect(daemon::sock_path(&dir)).map_err(|e| e.to_string())?;
    ui::run(sock, screen)
}

fn stop() -> Result<(), String> {
    let path = daemon::sock_path(&dock_dir());
    if let Ok(mut sock) = std::os::unix::net::UnixStream::connect(&path) {
        let _ = sock.write_all(b"{\"op\":\"stop\"}\n");
        drop(sock);
        for _ in 0..30 {
            if !path.exists() {
                println!("已停止");
                return Ok(());
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    } else if !path.exists() {
        return Err("daemon 没在跑".into());
    }
    // 旧 daemon 不认识 stop，按命令行结束它。
    let mut stopped = false;
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let pid = entry.file_name();
            let Ok(pid) = pid.to_string_lossy().parse::<i32>() else { continue };
            let Ok(cmd) = std::fs::read(format!("/proc/{pid}/cmdline")) else { continue };
            let text = String::from_utf8_lossy(&cmd);
            if text.contains("pi-dock") && text.contains("--server") {
                unsafe { libc::kill(pid, libc::SIGTERM) };
                stopped = true;
            }
        }
    }
    if stopped {
        println!("已停止");
        Ok(())
    } else {
        Err("daemon 没在跑".into())
    }
}

/// 解析开关。`args.any()` 会耗掉迭代器，连着两个 any 第二个永远是 false —— 先收集再查。
fn flags(rest: &[String]) -> (bool, bool) {
    (rest.iter().any(|a| a == "--yes"), rest.iter().any(|a| a == "--handoff"))
}

#[cfg(test)]
mod tests {
    use super::flags;

    #[test]
    fn both_flags_are_seen_at_the_same_time() {
        let v: Vec<String> = ["--handoff", "--yes"].iter().map(|s| s.to_string()).collect();
        assert_eq!(flags(&v), (true, true));
        let only: Vec<String> = ["--handoff"].iter().map(|s| s.to_string()).collect();
        assert_eq!(flags(&only), (false, true));
        assert_eq!(flags(&[]), (false, false));
    }

    #[test]
    fn each_instance_gets_its_own_directory() {
        let desk = pi_dock::instance_dir("desk");
        let remote = pi_dock::instance_dir("ssh");
        assert!(desk.to_string_lossy().ends_with("/.config/pi-dock-desk"));
        assert_ne!(desk, remote);
    }
}

/// 诊断剪贴板链路：真走一次 copy_text，再把剪贴板读回来对比。
/// 界面里复制不灵时先跑这个，能分清是选区取文本的问题还是写剪贴板的问题。
fn clip_test(given: Option<String>) -> Result<(), String> {
    use std::time::Duration;
    let text = given.unwrap_or_else(|| format!("pi-dock 剪贴板自检 中文 {}", std::process::id()));
    println!("准备复制 {} 字: {text:?}", text.chars().count());
    println!("PATH 里有 powershell.exe: {}", pi_dock::ui::which("powershell.exe"));
    println!("PATH 里有 wl-copy/xclip/xsel: {}", ["wl-copy", "xclip", "xsel"].iter().any(|t| pi_dock::ui::which(t)));
    let report = pi_dock::ui::copy_text(&text)?;
    println!("copy_text 返回: {report}");
    if !pi_dock::ui::which("powershell.exe") {
        println!("本机没 powershell.exe，没法读回验证（非 WSL）");
        return Ok(());
    }
    std::thread::sleep(Duration::from_millis(400));
    let out = std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-Command", "[Console]::OutputEncoding=[System.Text.Encoding]::UTF8; Get-Clipboard"])
        .output()
        .map_err(|e| format!("跑 powershell 读回: {e}"))?;
    let got = String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n").trim_end().to_string();
    if got == text {
        println!("✓ 剪贴板内容逐字一致，复制链路是通的");
    } else {
        println!("✗ 剪贴板不是刚写的东西：读回 {got:?}");
        println!("  要么写入失败，要么被别的工具（外层终端自己的选择）盖掉了");
    }
    Ok(())
}

fn install_hook() -> Result<(), String> {
    let (path, wrote) = pi_dock::hook::install()?;
    println!("{}: {}", if wrote { "已安装" } else { "已是最新" }, path.display());
    match pi_dock::skill::install() {
        Ok((sp, sw)) => println!("{}: {}", if sw { "已安装" } else { "已是最新" }, sp.display()),
        Err(e) => println!("注意：agent 技能未落盘（{e}）"),
    }
    println!("新开的 pi 会话即用新版：标题上报即时生效；task_fire 长驻通道要等 daemon 重启（或 pi-dock update --handoff）后才会被推。");
    Ok(())
}

fn uninstall_hook() -> Result<(), String> {
    match pi_dock::hook::uninstall()? {
        Some(path) => {
            println!("已删除 {}", path.display());
            Ok(())
        }
        None => {
            println!("没装过，无需删除");
            Ok(())
        }
    }
}

fn import(yes: bool) -> Result<(), String> {
    if !yes {
        return Err("这会先执行 herdr server stop。确认后加 --yes".into());
    }
    let src = pi_dock::home_dir().join(".config/herdr/session.json");
    let text = std::fs::read_to_string(&src).map_err(|e| format!("读 {src:?}: {e}"))?;
    let imported = import_herdr::layout_from_herdr(&text)?;
    import_herdr::stop_herdr();
    let dir = dock_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    layout::save(&dir.join("layout.json"), &imported)?;
    println!("已写入 {} 个标签。先不要同时开着 Herdr。直接运行 pi-dock。", imported.tabs.len());
    Ok(())
}

