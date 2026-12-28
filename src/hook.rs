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

// ---- (c) 主通道：长驻连接接 task_fire ----
let piRef = null;
let hook = null;
let busy = false;
const pending = new Map(); // `${task}|${seq}` -> { task, seq }
let reconnect = null;

function hookSend(obj) {
  try {
    hook?.write(JSON.stringify(obj) + "\n");
  } catch {}
}

function connectHook() {
  if (hook || !enabled()) return;
  const sock = net.createConnection(socketPath);
  let buf = "";
  sock.on("connect", () => {
    hook = sock;
    // 发现 C（pibot-dev 定案）：daemon 重启后 seq 从 1 重排，旧 pending 的 done 只会对不上账；
    // 重连即新周期，清掉。
    pending.clear();
    hookSend({ method: "pi_dock.hook_hello", params: { pane_id: paneId } });
  });
  sock.on("data", (d) => {
    buf += d.toString("utf8");
    let i;
    while ((i = buf.indexOf("\n")) >= 0) {
      const line = buf.slice(0, i).trim();
      buf = buf.slice(i + 1);
      if (!line) continue;
      let msg;
      try { msg = JSON.parse(line); } catch { continue; }
      if (msg.method === "pi_dock.task_fire") fireTask(msg.params || {});
      // 改名活标题的加分通道：盘上 session_info 才是权威（daemon 直接追加，任何机器 update 即生效）；
      // 这里只在 hook 在位时顺手刷 pi 内存态（pi 核心公开 API），旧 hook 收不到也无副作用。
      if (msg.method === "pi_dock.rename") {
        const n = String((msg.params && msg.params.name) || "").trim();
        if (n && typeof piRef?.setSessionName === "function") {
          try { if (piRef.getSessionName?.() !== n) piRef.setSessionName(n); } catch {}
        }
      }
    }
  });
  const down = () => {
    if (hook === sock) hook = null;
    sock.destroy();
    // daemon 交接/重启后靠重连恢复；pending 在 hello 清空（重连即新周期，旧 seq 不再对账，ddc5ef3/C）。
    if (!reconnect) reconnect = setTimeout(() => { reconnect = null; connectHook(); }, 2000);
    reconnect?.unref?.();
  };
  sock.on("error", down);
  sock.on("close", down);
  sock.unref?.();
}

async function fireTask(p) {
  const { task, seq: fireSeq, message, when_idle } = p;
  if (!task || typeof fireSeq !== "number" || typeof message !== "string") return;
  if (busy && when_idle !== "queue") {
    hookSend({ method: "pi_dock.task_ack", params: { pane_id: paneId, task, seq: fireSeq, state: "skipped" } });
    return;
  }
  // pi-bot 挂的空闲判断：上次 tidy/look 之后没有用户消息就不叫醒模型。
  try {
    const skip = globalThis.__piBotMaintShouldSkip;
    if (typeof skip === "function" && await skip(task)) {
      hookSend({ method: "pi_dock.task_ack", params: { pane_id: paneId, task, seq: fireSeq, state: "skipped" } });
      return;
    }
  } catch {}
  // 先记 pending 再 ack：sendMessage 抛错时回撤，done 归属按 (task, seq) 对账。
  pending.set(`${task}|${fireSeq}`, { task, seq: fireSeq });
  try {
    // content 必带 [dock-task 头]：pi 的 convertToLlm 把 custom 转成裸 user 文本，
    // customType/details 对模型不可见——不带头，记忆防污 addendum 在 (c) 通道就是空转。
    piRef.sendMessage(
      { customType: "dock-task", content: `[dock-task ${task}] ${message}`, display: true, details: { task, seq: fireSeq } },
      { triggerTurn: true, deliverAs: "followUp" },
    );
  } catch {
    pending.delete(`${task}|${fireSeq}`);
    hookSend({ method: "pi_dock.task_ack", params: { pane_id: paneId, task, seq: fireSeq, state: "skipped" } });
    return;
  }
  hookSend({ method: "pi_dock.task_ack", params: { pane_id: paneId, task, seq: fireSeq, state: "accepted" } });
}

// ---- 给其它扩展用的 SDK（import 本文件即可）----
export function selfTabId() {
  return paneId;
}

/// 短连接发一个 op、读一行 JSON。task_add 这类一次性 op 的 daemon 侧不注册 client，安全。
function oneshot(request) {
  return new Promise((resolve) => {
    if (!enabled()) return resolve(null);
    let out = "";
    let settled = false;
    const finish = (v) => { if (!settled) { settled = true; resolve(v); sock.destroy(); } };
    const sock = net.createConnection(socketPath);
    const timer = setTimeout(() => finish(null), 2000);
    timer.unref?.();
    sock.on("error", () => finish(null));
    sock.on("connect", () => sock.write(JSON.stringify(request) + "\n"));
    sock.on("data", (d) => {
      out += d.toString("utf8");
      const nl = out.indexOf("\n");
      if (nl >= 0) {
        let v = null;
        try { v = JSON.parse(out.slice(0, nl)); } catch {}
        finish(v);
      }
    });
  });
}

export async function dockTaskAdd(spec) {
  const task = {
    name: spec.name,
    tab: Number(String(spec.tab ?? "").replace(/^tab-/, "")) || spec.tab,
    message: spec.message,
    every_ms: spec.everyMs ?? null,
    at: spec.at ?? null,
    when_idle: spec.queue ? "queue" : "skip",
    next_ms: 0,
  };
  return oneshot({ op: "task_add", task });
}

export async function dockTaskList() {
  return oneshot({ op: "task_list" });
}

export function dockTaskDone(task, fireSeq) {
  hookSend({ method: "pi_dock.task_done", params: { pane_id: paneId, task, seq: fireSeq } });
}

export default function (pi) {
  if (!enabled()) return;
  piRef = pi;

  // 只有 TUI 模式有 pi-dock 能显示的 PTY；RPC/print 模式跳过。
  const gate = (name) => (event, ctx) => {
    if (ctx?.mode !== "tui") return;
    void report(ctx, name === "session_start" ? event?.reason ?? name : name);
  };

  pi.on("session_start", gate("session_start"));
  pi.on("agent_start", gate("agent_start"));
  pi.on("session_tree", gate("session_tree"));
  pi.on("session_compact", gate("session_compact"));

  // ---- 统一定时任务 (c) 主通道 ----
  // busy 窗口从 before_agent_start 起算（文档 336 行：run 启动含 compaction check 这段时间
  // daemon-OSC 可能还显 idle），agent_settled 才是最终 idle。
  pi.on("before_agent_start", () => { busy = true; });
  pi.on("agent_settled", () => {
    busy = false;
    for (const { task, seq: fireSeq } of pending.values()) {
      hookSend({ method: "pi_dock.task_done", params: { pane_id: paneId, task, seq: fireSeq } });
    }
    pending.clear();
  });
  connectHook();
  pi.on("session_start", () => connectHook());
}
"##;

pub fn hook_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("PI_DOCK_HOOK_DIR") {
        return PathBuf::from(dir).join(HOOK_FILE);
    }
    let home = crate::home_dir();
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
        // (c) 主通道协议面：长驻 hello、fire 接收、ack/done 回执、busy 起算点、SDK。
        for token in ["pi_dock.hook_hello", "pi_dock.task_fire", "pi_dock.rename", "pi_dock.task_ack", "pi_dock.task_done", "before_agent_start", "agent_settled", "dock-task", "export function selfTabId", "export async function dockTaskAdd"] {
            assert!(SOURCE.contains(token), "hook 少了 {token}");
        }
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
