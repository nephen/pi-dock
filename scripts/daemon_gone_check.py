# 自检：daemon 死后 client 的两条路
#   A) 真被 stop（没人接手）-> 屏上给一句话 + 干净退出，报的是人话不是 Broken pipe
#   B) 有 daemon 接手（模拟 update --handoff）-> 重连继续用，不许报错退出
import fcntl, os, select, signal, struct, subprocess, sys, termios, time

# 为什么需要这个脚本：这台机器上 agent 没有真 TTY，`script -qec` 在非终端 stdin 下
# 打的是 [<not executed on terminal>]，client 压根不会渲染界面 —— 用它验证鼠标/按键
# 行为会得到假阴性。自己 forkpty 才有可信的端到端。
# 用法: python3 scripts/daemon_gone_check.py
BIN = os.environ.get("PI_DOCK_BIN", "/root/pi-dock/target/release/pi-dock")
HUMAN = "daemon 已退出，pane 里的会话都跟着断了".encode()
TOAST = "daemon 已退出，会话中断".encode()


def find_server(dirpath, needle=b"--server"):
    want = ("PI_DOCK_DIR=" + dirpath).encode()
    out = []
    for p in os.listdir("/proc"):
        if not p.isdigit():
            continue
        try:
            env = open(f"/proc/{p}/environ", "rb").read()
            cmd = open(f"/proc/{p}/cmdline", "rb").read()
        except OSError:
            continue
        if want in env and needle in cmd:
            out.append(int(p))
    return out


def drain(fd, seconds):
    data = b""
    end = time.time() + seconds
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.1)
        if not r:
            continue
        try:
            chunk = os.read(fd, 65536)
        except OSError:
            break
        if not chunk:
            break
        data += chunk
    return data


def start_client(dirpath):
    subprocess.run(["rm", "-rf", dirpath])
    os.makedirs(dirpath)
    pid, fd = os.forkpty()
    if pid == 0:
        os.environ["PI_DOCK_DIR"] = dirpath
        os.execv(BIN, ["pi-dock"])
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    drain(fd, 2.0)
    assert find_server(dirpath), "测试 daemon 没起来"
    return pid, fd


def stop_server(dirpath):
    for v in find_server(dirpath):
        os.kill(v, signal.SIGTERM)


def case_a():
    pid, fd = start_client("/tmp/pd-msg-a")
    stop_server("/tmp/pd-msg-a")
    tail = drain(fd, 4.0)
    alive = os.waitpid(pid, os.WNOHANG)[0] == 0
    print("A) daemon 被 stop，没人接手")
    print("   client 退出:", not alive)
    print("   屏上 toast:", TOAST in tail)
    print("   人话提示:", HUMAN in tail)
    print("   还冒 Broken pipe:", b"Broken pipe" in tail)
    print("   退出备用屏 + 关鼠标:", b"\x1b[?1049l" in tail and b"\x1b[?1000l" in tail)
    cleanup(pid, alive, "/tmp/pd-msg-a")


def case_b():
    d = "/tmp/pd-msg-b"
    pid, fd = start_client(d)
    stop_server(d)
    time.sleep(0.2)
    # 立刻起一个新 daemon 接手（handoff 之后新 daemon 就是这个状态）
    env = dict(os.environ, PI_DOCK_DIR=d)
    subprocess.Popen([BIN, "--server"], env=env, start_new_session=True)
    tail = drain(fd, 4.0)
    alive = os.waitpid(pid, os.WNOHANG)[0] == 0
    print("B) 有新 daemon 接手（模拟 update --handoff）")
    print("   client 还活着:", alive)
    print("   没报人话提示:", HUMAN not in tail)
    print("   没冒 Broken pipe:", b"Broken pipe" not in tail)
    print("   重连后还在画界面:", b"\x1b[?1000h" in tail)
    if alive:
        os.kill(pid, signal.SIGTERM)
        os.waitpid(pid, 0)
    os.close(fd)
    for v in find_server(d):
        os.kill(v, signal.SIGTERM)
    subprocess.run(["rm", "-rf", d])


def cleanup(pid, alive, d):
    if alive:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
    for v in find_server(d):
        os.kill(v, signal.SIGTERM)
    subprocess.run(["rm", "-rf", d])


case_a()
sys.stdout.flush()
case_b()
