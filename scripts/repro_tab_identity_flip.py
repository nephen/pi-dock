#!/usr/bin/env python3
"""复现「dock-task 把别的 bot spawn 进你的 tab → tab 身份翻转」的最小隔离实验。

用法：python3 scripts/repro_tab_identity_flip.py
退出码 0 = 发生身份翻转（v0.1.2.52 及以前的行为）；2 = 没翻转（方案 A 修复生效）。
只碰 /tmp/pd-flip-repro，绝不连生产 socket；收尾只杀 PI_DOCK_DIR 精确等于测试目录的进程。

链条（行号对应 v0.1.2.52 的 src/daemon.rs）：
  1. Task 只存数字 tab id（src/tasks.rs:19），与「里面跑的是谁」零绑定；
  2. pane 死 / tab 不在 → tick_tasks 走 wake_spawn（src/daemon.rs:1006）：alive_shell 就把
     --spawn 的 argv 直接写进那个 tab 的 PTY（1029-1031），否则 spawn_existing 复用同一 tab id；
  3. 被注入的新 pi 继承 pane 环境里的 PI_DOCK_PANE_ID / PI_DOCK_SOCKET_PATH
     （spawn_existing 的 env 注入），于是用**别人的 tab 号**上报自己的 session 路径；
  4. handle_report（src/daemon.rs:1413-1424）只校验 is_descendant(peer, tab.pid)——它确实是
     这个 tab 的子孙，校验通过 → meta.session 被改写（1420-1421）并落盘，tab 身份永久翻转；
  5. 此后 tick_tasks 注入分支只认 tab id → 任务双向串门；重启时 spawn_existing 写
     `pi --session <layout.session>`，两个 tab 指同一 jsonl = 同会话双 pane 双写。

踩过的坑：假 bot 必须**保持连接存活**再退出。daemon 是在事件循环里才走 /proc/<peer>/stat
上溯父链的，一发完就退的短命进程会因 /proc 已消失被 is_descendant 判拒（真 hook 是长连接，
所以永远活着）——第一版复现就这么假阴性过。
"""
import json, os, signal, subprocess, time

BIN = os.environ.get("PI_DOCK_BIN", "/root/.local/bin/pi-dock")
D = "/tmp/pd-flip-repro"
# 会话路径按 pi 的编码规则放在 --root-.pi-agent-bots-<bot>-- 目录下，这样"离线 tab 反解
# 路径"也能得出身份——和生产事故同形（tab 里坐着 pi-dock-dev，任务却声明 --bot coordinator）。
SESS = "/tmp/repro-sessions"
OWNER = SESS + "/--root-.pi-agent-bots-pi-dock-dev--/owner.jsonl"     # tab1 的原主人
OTHER = SESS + "/--root-.pi-agent-bots-coordinator--/other.jsonl"     # 被 --spawn 进来的 bot
BOT_PY, BOT_SH = "/tmp/repro_report.py", "/tmp/repro_tab_flip.sh"


def write_fake_bot():
    open(BOT_PY, "w").write(
        'import json, os, socket, time\n'
        'pane = os.environ["PI_DOCK_PANE_ID"]\n'
        'msg = {"method": "pi_dock.report_session", "params": {"pane_id": pane, "seq": 999999,'
        ' "agent_session_path": "%s"}}\n'
        's = socket.socket(socket.AF_UNIX); s.connect(os.environ["PI_DOCK_SOCKET_PATH"])\n'
        's.sendall((json.dumps(msg) + "\\n").encode())\n'
        'print("已上报", pane)\n'
        'time.sleep(20)\ns.close()\n' % OTHER)
    open(BOT_SH, "w").write("#!/bin/sh\necho fake-other-bot pane=$PI_DOCK_PANE_ID\npython3 %s\nsleep 200\n" % BOT_PY)
    os.chmod(BOT_SH, 0o755)


def panes():
    out = []
    for p in os.listdir("/proc"):
        if not p.isdigit():
            continue
        try:
            e = open("/proc/%s/environ" % p, "rb").read(); c = open("/proc/%s/cmdline" % p, "rb").read()
        except OSError:
            continue
        if ("PI_DOCK_DIR=" + D).encode() in e and b"PI_DOCK_PANE_ID=tab-1" in e and b"pi-dock" not in c:
            out.append(int(p))
    return out


def cleanup():
    for p in panes():
        os.kill(p, signal.SIGKILL)
    for p in os.listdir("/proc"):
        if not p.isdigit():
            continue
        try:
            e = open("/proc/%s/environ" % p, "rb").read(); c = open("/proc/%s/cmdline" % p, "rb").read()
        except OSError:
            continue
        if ("PI_DOCK_DIR=" + D).encode() in e and b"pi-dock" in c:
            os.kill(int(p), signal.SIGTERM)
    time.sleep(0.4)
    subprocess.run(["rm", "-rf", D, SESS, BOT_PY, BOT_SH])


def main():
    subprocess.run(["rm", "-rf", D, SESS]); os.makedirs(D)
    write_fake_bot()
    for f, bot in ((OWNER, "pi-dock-dev"), (OTHER, "coordinator")):
        os.makedirs(os.path.dirname(f), exist_ok=True)
        open(f, "w").write('{"type":"session","cwd":"/root/.pi/agent/bots/%s","id":"aa000001"}\n' % bot)
    json.dump({"version": 1, "next_id": 2, "focused": 1, "sidebar_visible": True, "sidebar_width": 26,
               "tabs": [{"id": 1, "cwd": "/tmp", "session": OWNER, "manual_name": None,
                         "auto_title": "pi-dock-dev · 开发", "args": [], "last_seq": 0}]},
              open(D + "/layout.json", "w"))
    env = dict(os.environ, PI_DOCK_DIR=D, PI_DOCK_PI="/bin/true", PI_DOCK_STARTUP_DELAY_MS="0")
    for k in ("PI_DOCK_PANE_ID", "PI_DOCK_ENV", "PI_DOCK_SOCKET_PATH"):
        env.pop(k, None)
    subprocess.Popen([BIN, "--server"], env=env, start_new_session=True)
    for _ in range(60):
        if os.path.exists(D + "/pi-dock.sock"):
            break
        time.sleep(0.2)
    time.sleep(2.0)
    print("① tab1 起始 session =", json.load(open(D + "/layout.json"))["tabs"][0]["session"])
    # spawn argv 里的 --bot 才是任务主人的声明（daemon 从这里取身份锚）
    subprocess.run([BIN, "task", "add", "1", "tidy-coordinator", "--every", "5s", "--spawn", BOT_SH + " --bot coordinator", "msg"],
                   env=env, capture_output=True)
    print("② 已加 tidy-coordinator（tab=1=pi-dock-dev 的 tab，--spawn 声明 --bot coordinator）；杀 tab1 pane 触发离线唤醒")
    for p in panes():
        os.kill(p, signal.SIGKILL)
    flip = None
    for i in range(30):
        time.sleep(1.0)
        if json.load(open(D + "/layout.json"))["tabs"][0]["session"] == OTHER:
            flip = i + 1
            break
    t = json.load(open(D + "/layout.json"))["tabs"][0]
    print("③ session 现在 =", t["session"], "| last_seq =", t.get("last_seq"))
    print("   ★ 身份翻转:", "是（%ds）" % flip if flip else "否")
    for line in open(D + "/pi-dock.log", errors="replace").read().splitlines():
        if any(k in line for k in ("拉起", "spawning", "自愈改指", "tab-identity-changed", "不注入")):
            print("   log:", line[:130])
    print("   判读：翻转=修复前的行为（v0.1.2.52 及以前）；不翻转+日志有『自愈改指』或『不注入』=方案 A 生效")
    cleanup()
    print("④ 清理完毕")
    # 退出码：0 = 发生了身份翻转（旧版行为）；2 = 没翻转（修复生效）
    return 0 if flip else 2


if __name__ == "__main__":
    raise SystemExit(main())
