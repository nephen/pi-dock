use std::fs;
use std::path::PathBuf;

/// 写在扩展文件第一行，用来判断"这是我们维护的文件"，避免覆盖用户自己的扩展。
pub const SENTINEL: &str = "// installed by pi-dock";
pub const HOOK_FILE: &str = "pi-dock-agent-state.ts";

/// pi 扩展：把当前会话文件路径报给 pi-dock daemon。状态不用报——pi 自己会用
/// OSC 7501 把 working/blocked/done/error 打到终端流里，daemon 解析那个更准。
pub const SOURCE: &str = r##"// installed by pi-dock
// managed by pi-dock; re-run `pi-dock install-hook` to update this file.
// add your own hooks in a separate file beside this one.
// @ts-nocheck

import net from "node:net";
import path from "node:path";

const socketPath = process.env.PI_DOCK_SOCKET_PATH;
const paneId = process.env.PI_DOCK_PANE_ID;

function enabled() {
  return process.env.PI_DOCK_ENV === "1" && !!socketPath && !!paneId;
}

let seq = Date.now() * 1000;

function nextSeq() {
  seq += 1;
  return seq;
}

function attempt(request, timeoutMs) {
  return new Promise((resolve) => {
    let done = false;
    const finish = (ok) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      sock.destroy();
      resolve(ok);
    };
    const sock = net.createConnection(socketPath);
    const timer = setTimeout(() => finish(false), timeoutMs);
    timer.unref?.();
    sock.on("error", () => finish(false));
    sock.on("connect", () => sock.write(JSON.stringify(request) + "\n"));
    sock.on("data", () => finish(true));
    sock.on("end", () => finish(false));
  });
}

async function send(request) {
  if (await attempt(request, 400)) return;
  await attempt(request, 1200);
}

function sessionFile(ctx) {
  let file;
  try {
    file = ctx?.sessionManager?.getSessionFile?.();
  } catch {
    return undefined;
  }
  if (typeof file !== "string") return undefined;
  if (!(path.posix.isAbsolute(file) || path.win32.isAbsolute(file))) return undefined;
  return file;
}

function report(ctx, reason) {
  const file = sessionFile(ctx);
  if (!file) return Promise.resolve();
  return send({
    method: "pi_dock.report_session",
    params: { pane_id: paneId, seq: nextSeq(), reason, agent_session_path: file },
  });
}

export default function (pi) {
  if (!enabled()) return;

  // 只有 TUI 模式有 pi-dock 能显示的 PTY；RPC/print 模式跳过。
  const gate = (name) => (event, ctx) => {
    if (ctx?.mode !== "tui") return;
    void report(ctx, name === "session_start" ? event?.reason ?? name : name);
  };

  pi.on("session_start", gate("session_start"));
  pi.on("agent_start", gate("agent_start"));
  pi.on("session_tree", gate("session_tree"));
  pi.on("session_compact", gate("session_compact"));
}
"##;

pub fn hook_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("PI_DOCK_HOOK_DIR") {
        return PathBuf::from(dir).join(HOOK_FILE);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/root"));
    home.join(".pi/agent/extensions").join(HOOK_FILE)
}

/// 幂等写入。已存在但不是我们写的（首行没 sentinel）就拒绝，绝不覆盖用户自己的扩展。
pub fn install() -> Result<(PathBuf, bool), String> {
    let path = hook_path();
    fs::create_dir_all(path.parent().ok_or("扩展路径没有父目录")?).map_err(|e| e.to_string())?;
    match fs::read_to_string(&path) {
        Ok(text) if text.starts_with(SENTINEL) && text == SOURCE => return Ok((path, false)),
        Ok(text) if !text.starts_with(SENTINEL) => {
            return Err(format!("{} 已存在且不是 pi-dock 写的，不动它", path.display()));
        }
        Ok(_) => {}
        Err(_) => {}
    }
    fs::write(&path, SOURCE).map_err(|e| format!("写 {}: {e}", path.display()))?;
    Ok((path, true))
}

/// 只删自己写的文件。
pub fn uninstall() -> Result<Option<PathBuf>, String> {
    let path = hook_path();
    match fs::read_to_string(&path) {
        Ok(text) if text.starts_with(SENTINEL) => {
            fs::remove_file(&path).map_err(|e| e.to_string())?;
            Ok(Some(path))
        }
        Ok(_) => Err(format!("{} 不是 pi-dock 写的，不删", path.display())),
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hook_source_uses_only_pi_dock_variables() {
        // 解耦要求：源码里不能出现 HERDR_，且三个变量名必须和 daemon 注入的一致。
        assert!(!SOURCE.contains("HERDR"));
        for var in ["PI_DOCK_ENV", "PI_DOCK_SOCKET_PATH", "PI_DOCK_PANE_ID"] {
            assert!(SOURCE.contains(var), "hook 少了 {var}");
        }
        assert!(SOURCE.contains("pi_dock.report_session"));
    }

    #[test]
    fn install_is_idempotent_and_refuses_foreign_files() {
        let dir = std::env::temp_dir().join(format!("pi-dock-hook-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        std::env::set_var("PI_DOCK_HOOK_DIR", &dir);
        let (path, wrote) = install().unwrap();
        assert!(wrote);
        assert!(fs::read_to_string(&path).unwrap().starts_with(SENTINEL));
        let (_, wrote) = install().unwrap();
        assert!(!wrote, "重复安装不该再写");
        fs::write(&path, "// 用户自己的扩展\n").unwrap();
        assert!(install().is_err(), "不能覆盖非 pi-dock 的扩展");
        assert!(uninstall().is_err(), "不能删非 pi-dock 的扩展");
        fs::write(&path, SOURCE).unwrap();
        assert_eq!(uninstall().unwrap().as_deref(), Some(path.as_path()));
        assert!(!path.exists());
        std::env::remove_var("PI_DOCK_HOOK_DIR");
        let _ = fs::remove_dir_all(&dir);
    }
}
