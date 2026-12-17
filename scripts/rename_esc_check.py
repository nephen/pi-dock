# 自检：改名态 ESC 断包 + 鼠标基础功能回归（用法同 daemon_gone_check.py，自己 forkpty）
#   1) 改名中鼠标序在 ESC 处断包不许杀改名；2) 真 Esc（两拍无续字节）仍能退出且不误存
#   3) 稳态屏上不许出现 ?1003l——每帧写它会让部分终端把鼠标上报整个退掉（用户实测回归）
#   4) 左键点第二张卡片要能切视图；5) pane 开了鼠标上报后滚轮要转发进去
import fcntl, json, os, select, signal, struct, subprocess, sys, termios, time

BIN = os.environ.get("PI_DOCK_BIN", "/root/pi-dock/target/release/pi-dock")

# pane 用这段 shell：开 1000/1002/1006 上报后 exec cat，滚轮转发的 SGR 会被原样回显
MOUSE_SH = "printf '\\033[?1000h\\033[?1002h\\033[?1006h'; exec cat"


def scenario(name, fn):
    D = f"/tmp/pd-esc-{name}"
    subprocess.run(["rm", "-rf", D])
    os.makedirs(D)
    lay = {"version": 1, "next_id": 3, "focused": 1, "sidebar_visible": True, "sidebar_width": 26,
           "tabs": [{"id": 1, "cwd": "/tmp", "session": None, "manual_name": None, "auto_title": "t1", "args": []},
                    {"id": 2, "cwd": "/tmp", "session": None, "manual_name": None, "auto_title": "t2", "args": []}]}
    json.dump(lay, open(f"{D}/layout.json", "w"))
    pid, fd = os.forkpty()
    if pid == 0:
        os.environ["PI_DOCK_DIR"] = D
        os.execv(BIN, ["pi-dock"])
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))

    def drain(s):
        d = b""
        e = time.time() + s
        while time.time() < e:
            r, _, _ = select.select([fd], [], [], 0.1)
            if r:
                try:
                    c = os.read(fd, 65536)
                except OSError:
                    break
                if not c:
                    break
                d += c
        return d

    def open_rename():
        os.write(fd, b"\x1b[<2;5;6M\x1b[<2;5;6m")
        drain(0.8)
        os.write(fd, b"\x1b[<0;5;6M\x1b[<0;5;6m")
        drain(0.8)

    drain(2.0)
    try:
        r = fn(fd, drain, open_rename, D)
    except Exception as err:
        r = f"异常 {err}"
    alive = os.waitpid(pid, os.WNOHANG)[0] == 0
    if alive:
        os.kill(pid, signal.SIGKILL)
        os.waitpid(pid, 0)
    os.close(fd)
    for p in os.listdir("/proc"):
        if not p.isdigit():
            continue
        try:
            e = open(f"/proc/{p}/environ", "rb").read()
            c = open(f"/proc/{p}/cmdline", "rb").read()
        except OSError:
            continue
        if ("PI_DOCK_DIR=" + D).encode() in e and b"pi-dock" in c:
            os.kill(int(p), signal.SIGTERM)
    subprocess.run(["rm", "-rf", D])
    print(name, "→", r)


def s1(fd, drain, open_rename, D):  # 断包存活：ESC 与续字节隔 40ms（>15ms tick，旧码必死）
    open_rename()
    os.write(fd, "名字".encode())
    drain(0.5)
    os.write(fd, b"\x1b")
    time.sleep(0.04)
    os.write(fd, b"[<35;40;10M")
    os.write(fd, "乙".encode())
    drain(0.5)
    os.write(fd, b"\r")
    drain(1.2)
    return json.load(open(f"{D}/layout.json"))["tabs"][0].get("manual_name") == "名字乙"


def s2(fd, drain, open_rename, D):  # 真 Esc 仍能退，半截名不落盘
    open_rename()
    os.write(fd, "半截".encode())
    drain(0.4)
    os.write(fd, b"\x1b")
    drain(0.3)
    os.write(fd, b"\r")
    drain(0.8)
    return json.load(open(f"{D}/layout.json"))["tabs"][0].get("manual_name") is None


def s3(fd, drain, open_rename, D):  # 回归钉：稳态（没开过菜单）绝不出 ?1003l
    return b"?1003l" not in drain(1.5)


def s4(fd, drain, open_rename, D):  # 左键点第二张卡片切视图
    os.write(fd, b"\x1b[<0;5;11M\x1b[<0;5;11m")
    drain(1.0)
    return "视图 -> tab 2".encode() in open(f"{D}/pi-dock.log", "rb").read()


def s5(fd, drain, open_rename, D):
    # args 不改 pane 启动命令（daemon 固定 user_shell），在 shell 里手打：开上报 → exec tee 落盘。
    # 断言 tee 文件收到滚轮 SGR 且列=60-26=34（client 已把侧栏扣除换成 pane 坐标）。
    T = "/tmp/pd-tee-s5.bin"
    subprocess.run(["rm", "-f", T])
    os.write(fd, b"printf $'\\e[?1000h\\e[?1002h\\e[?1006h'; exec tee " + T.encode() + b"\n")
    drain(1.2)
    os.write(fd, b"HELLO\n")
    drain(0.8)
    os.write(fd, b"\x1b[<64;60;9M\x1b[<64;60;9m\n")
    drain(1.0)
    data = open(T, "rb").read() if os.path.exists(T) else b""
    subprocess.run(["rm", "-f", T])
    return b"HELLO" in data and b"<64;34;9M" in data


def s6(fd, drain, open_rename, D):
    # 方向键不再退出弹窗，光标可移动、可在中间插入：AB →左移→ C →Home→ Z = ZACB
    open_rename()
    os.write(fd, b"AB"); drain(0.3)
    os.write(fd, b"\x1b[D"); drain(0.3)          # Left
    os.write(fd, b"C"); drain(0.3)
    os.write(fd, b"\x1b[H"); drain(0.3)          # Home
    os.write(fd, b"Z"); drain(0.3)
    os.write(fd, b"\r"); drain(1.2)
    return json.load(open(f"{D}/layout.json"))["tabs"][0].get("manual_name") == "ZACB"


def s7(fd, drain, open_rename, D):
    # 中文输入后终端真实光标（CUP 坐标）要落在字之后，不盖字。
    # 终端 100x30：弹窗 rect x=26 y=12，输入行行号(1-based)=12+2+1=15；
    # 「 名字 」宽 6 → 打「中文」后光标列 = 26+1(框)+6+4+1 = 38。
    open_rename()
    os.write(fd, "中文".encode())
    out = drain(1.0)
    return b"\x1b[15;38H" in out


scenario("split_esc", s1)
scenario("esc_still_cancels", s2)
scenario("no_1003l_steady", s3)
scenario("click_switch", s4)
scenario("pane_scroll_forwarded", s5)
scenario("arrow_edit", s6)
scenario("caret_after_cjk", s7)

def open_close_menu(fd, drain, col=5, row=11):
    # 右键第二张卡(row≈11) 开菜单 → 点第三项"关闭"（menu y=点击行, item2 = +2 行）
    os.write(fd, f"\x1b[<2;{col};{row}M\x1b[<2;{col};{row}m".encode())
    drain(0.8)
    os.write(fd, f"\x1b[<0;{col};{row + 2}M\x1b[<0;{col};{row + 2}m".encode())
    drain(0.8)

def s8(fd, drain, open_rename, D):
    # 菜单点关闭 → 出确认窗 → Esc 取消：tab 必须还在
    open_close_menu(fd, drain)
    os.write(fd, b"\x1b")
    drain(0.6)
    return len(json.load(open(f"{D}/layout.json"))["tabs"]) == 2


def s9(fd, drain, open_rename, D):
    # 再走一遍并回车确认：目标 tab #2 被关，剩 1 张
    open_close_menu(fd, drain)
    os.write(fd, b"\r")
    drain(1.5)
    tabs = json.load(open(f"{D}/layout.json"))["tabs"]
    return len(tabs) == 1 and tabs[0]["id"] == 1


scenario("close_confirm_esc", s8)
scenario("close_confirm_enter", s9)
