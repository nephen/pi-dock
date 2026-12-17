# 复现：handoff 前后 client 画面是否变形/丢色（隔离实例，不碰生产）
import fcntl, json, os, re, select, signal, socket, struct, subprocess, sys, termios, time
import os
BIN=os.environ.get("PI_DOCK_BIN","/root/pi-dock/target/release/pi-dock"); D="/tmp/pd-ho"
ROWS,COLS=30,100
subprocess.run(["rm","-rf",D]); os.makedirs(D)
json.dump({"version":1,"next_id":2,"focused":1,"sidebar_visible":True,"sidebar_width":26,
 "tabs":[{"id":1,"cwd":"/tmp","session":None,"manual_name":None,"auto_title":"t1","args":[]}]},
 open(f"{D}/layout.json","w"))
subprocess.Popen([BIN,"--server"],env=dict(os.environ,PI_DOCK_DIR=D),start_new_session=True); time.sleep(1.0)
pid,fd=os.forkpty()
if pid==0:
    os.environ["PI_DOCK_DIR"]=D; os.execv(BIN,["pi-dock"])
fcntl.ioctl(fd,termios.TIOCSWINSZ,struct.pack("HHHH",ROWS,COLS,0,0))
def drain(s):
    d=b"";e=time.time()+s
    while time.time()<e:
        r,_,_=select.select([fd],[],[],0.1)
        if r:
            try:c=os.read(fd,65536)
            except OSError:break
            if not c:break
            d+=c
    return d
# 极简终端仿真：只跟 CUP + 可打印字符，够看"文字有没有错位/重叠"
grid=[[" "]*COLS for _ in range(ROWS)]; cx=cy=0
def feed(b):
    global cx,cy
    s=b.decode("utf8","replace"); i=0
    while i<len(s):
        if s[i]=="\x1b":
            m=re.match(r"\x1b\[([0-9;?]*)([A-Za-z~@`])", s[i:])
            if m:
                if m.group(2)=="H":
                    r=[int(x) for x in m.group(1).split(";") if x]
                    cy=(r[0]-1 if r else 0); cx=(r[1]-1 if len(r)>1 else 0)
                i+=m.end(); continue
            m2=re.match(r"\x1b\][^\x07\x1b]*(\x07|\x1b\\)", s[i:])
            if m2: i+=m2.end(); continue
            i+=1; continue
        if s[i]=="\r": cx=0
        elif s[i]=="\n": cy=min(cy+1,ROWS-1)
        elif ord(s[i])>=32:
            if cx<COLS: grid[cy][cx]=s[i]
            cx+=1
        i+=1
def snap(): return [" "+"|"+"|".join("".join(r[i:i+1]) for r in grid[26:30]) for i in range(0,1)][0] if False else [" "+"".join(r) for r in grid]
drain(2.0)
# 在 pane 里画一屏带颜色/宽字符/表格线的内容（模拟 pi TUI 那种满屏绘制）
cmd = ("printf '\\033[31m红色警告\\033[0m \\033[1m粗体\\033[0m\\n';"
       "printf '┌────────────┬──────┐\\n';"
       "printf '│ 会话名中文 │ 1234 │\\n';"
       "printf '├────────────┼──────┤\\n';"
       "printf '│ 第二行内容 │ 5678 │\\n';"
       "printf '└────────────┴──────┘\\n';"
       "printf '\\033[38;2;137;180;250m真彩色一行\\033[0m\\n'\r")
os.write(fd, cmd.encode()); raw_before=drain(2.0); feed(raw_before)
before=snap()
print("=== handoff 前（pane 区，行 0-8） ===")
for l in before[0:9]: print(repr(l[26:70]))
COLOR=re.compile(rb"\x1b\[(?:0;)?(?:3[0-7]|9[0-7]|38;[25];|4[0-7];|48;[25];)")
print("交接前带色 SGR 段数:", len(COLOR.findall(raw_before)))
# 真 handoff：handoff_start → 起新 daemon 领 fd
s=socket.socket(socket.AF_UNIX); s.connect(f"{D}/pi-dock.sock")
s.sendall(b'{"op":"handoff_start"}\n'); s.settimeout(10)
resp=json.loads(s.recv(65536).decode().strip()); s.close()
print("handoff_ready:", resp.get("op"), "sock=", os.path.basename(resp.get("sock","")), "token=", resp.get("token","")[:8])
subprocess.Popen([BIN,"--import-handoff",resp["sock"],resp["token"]],env=dict(os.environ,PI_DOCK_DIR=D),start_new_session=True)
time.sleep(3.0)
# client 应自动重连；再收一段画面
raw_after=drain(3.0); feed(raw_after)
after=snap()
print("=== handoff 后（同一 pane 区） ===")
for l in after[0:9]: print(repr(l[26:70]))
print("交接后带色 SGR 段数:", len(COLOR.findall(raw_after)), "（为 0 就是颜色全丢=白字）")
print("client 还活着:", os.waitpid(pid,os.WNOHANG)[0]==0)
print("画面是否完全一致:", before==after)
diff=[(i,b.strip(),a.strip()) for i,(b,a) in enumerate(zip(before,after)) if b!=a]
print("不同行数:", len(diff))
for i,b,a in diff[:6]: print(f"  行{i}: 前={b[26:60]!r} 后={a[26:60]!r}")
alive=os.waitpid(pid,os.WNOHANG)[0]==0
if alive: os.kill(pid,signal.SIGKILL); os.waitpid(pid,0)
os.close(fd)
for p in os.listdir("/proc"):
    if not p.isdigit():continue
    try:
        e=open(f"/proc/{p}/environ","rb").read();c=open(f"/proc/{p}/cmdline","rb").read()
    except OSError:continue
    if ("PI_DOCK_DIR="+D).encode() in e and b"pi-dock" in c: os.kill(int(p),signal.SIGTERM)
time.sleep(0.5); subprocess.run(["rm","-rf",D])
