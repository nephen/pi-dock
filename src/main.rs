use pi_dock::{daemon, dock_dir, import_herdr, layout, ui};
use std::io::Write;
use std::process::ExitCode;

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("pi-dock: {err}");
            ExitCode::from(1)
        }
    }
}

fn dispatch() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    match args.next().as_deref() {
        Some("--server") => daemon::run_server(&dock_dir()),
        Some("stop") => stop(),
        Some("import-herdr") => import(args.any(|a| a == "--yes")),
        Some("-h") | Some("--help") => {
            println!(
                "pi-dock\n  打开界面，没有 daemon 时拉起它\n  stop\n  import-herdr --yes   停掉 Herdr，把 session.json 写成 layout\n\n界面里 Ctrl+b c 新建终端。在里面自己运行 pi，例如 pi --ssh 170-container:/data/jax"
            );
            Ok(())
        }
        Some(other) => Err(format!("未知参数 {other}")),
        None => open_ui(),
    }
}

fn open_ui() -> Result<(), String> {
    let dir = dock_dir();
    daemon::ensure_server(&dir)?;
    let sock = std::os::unix::net::UnixStream::connect(daemon::sock_path(&dir)).map_err(|e| e.to_string())?;
    ui::run(sock)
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

fn import(yes: bool) -> Result<(), String> {
    if !yes {
        return Err("这会先执行 herdr server stop。确认后加 --yes".into());
    }
    let src = std::path::PathBuf::from("/root/.config/herdr/session.json");
    let text = std::fs::read_to_string(&src).map_err(|e| format!("读 {src:?}: {e}"))?;
    let imported = import_herdr::layout_from_herdr(&text)?;
    import_herdr::stop_herdr();
    let dir = dock_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    layout::save(&dir.join("layout.json"), &imported)?;
    println!("已写入 {} 个标签。先不要同时开着 Herdr。直接运行 pi-dock。", imported.tabs.len());
    Ok(())
}

