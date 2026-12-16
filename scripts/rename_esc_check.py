# 自检：右键改名态的 ESC 断包处理（scripts 用法同 daemon_gone_check.py）
#   1) 鼠标序在 ESC 处断包不许杀改名；2) 真 Esc 必须仍能退出；3) 菜单关了要写 ?1003l
import fcntl, json, os, select, signal, struct, subprocess, sys, termios, time
BIN = os.environ.get("PI_DOCK_BIN", "/root/pi-dock/target/release/pi-dock")
def scenario(name, fn):
    D=f"/tmp/pd-esc2-{name}"
    subprocess.run(["rm","-rf",D]); os.makedirs(D)
    lay={"version":1,"next_id":2,"focused":1,"sidebar_visible":True,"sidebar_width":26,
         "tabs":[{"id":1,"cwd":"/tmp","session":None,"manual_name":None,"auto_title":"t1","args":["cat"]}]}
    json.dump(lay,open(f"{D}/layout.json","w"))
    pid,fd=os.forkpty()
    if pid==0: os.environ["PI_DOCK_DIR"]=D; os.execv(BIN,["pi-dock"])
    fcntl.ioctl(fd,termios.TIOCSWINSZ,struct.pack("HHHH",30,100,0,0))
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
    drain(2.0)
    def open_rename():
        os.write(fd,b"\x1b[<2;5;6M\x1b[<2;5;6m"); drain(0.8)
        os.write(fd,b"\x1b[<0;5;6M\x1b[<0;5;6m"); drain(0.8)
    r=fn(fd,drain,open_rename,D)
    alive=os.waitpid(pid,os.WNOHANG)[0]==0
    if alive: os.kill(pid,signal.SIGKILL); os.waitpid(pid,0)
    os.close(fd)
    for p in os.listdir("/proc"):
        if not p.isdigit():continue
        try:
            e=open(f"/proc/{p}/environ","rb").read();c=open(f"/proc/{p}/cmdline","rb").read()
        except OSError:continue
        if ("PI_DOCK_DIR="+D).encode() in e and b"pi-dock" in c: os.kill(int(p),signal.SIGTERM)
    subprocess.run(["rm","-rf",D])
    print(name, "→", r)

def s1(fd,drain,open_rename,D):  # 断包存活
    open_rename(); os.write(fd,"名字".encode()); drain(0.5)
    os.write(fd,b"\x1b"); time.sleep(0.04); os.write(fd,b"[<35;40;10M")
    os.write(fd,"乙".encode()); drain(0.5); os.write(fd,b"\r"); drain(1.2)
    return json.load(open(f"{D}/layout.json"))["tabs"][0].get("manual_name")=="名字乙"

def s2(fd,drain,open_rename,D):  # 真 Esc 仍能退（无后续字节，>30ms）
    open_rename(); os.write(fd,"半截".encode()); drain(0.4)
    os.write(fd,b"\x1b"); drain(0.3)
    os.write(fd,b"\r"); drain(0.8)
    return json.load(open(f"{D}/layout.json"))["tabs"][0].get("manual_name") is None

def s3(fd,drain,open_rename,D):  # 菜单开→左键别处关→屏上出现 ?1003l
    open_rename()                      # 进改名…先测菜单开关：改用不点 item 的路径
    os.write(fd,b"\x1b"); drain(0.3)   # Esc 退出改名
    os.write(fd,b"\x1b[<2;5;6M\x1b[<2;5;6m"); drain(0.8)          # 开菜单
    out=drain(0.4)
    opened=b"?1003h" in out
    os.write(fd,b"\x1b[<0;60;9M\x1b[<0;60;9m"); out2=drain(0.8)   # 左键 pane 区=关菜单
    return opened and b"?1003l" in out2

s1_=s1; 
scenario("split_esc", s1); scenario("esc_still_cancels", s2); scenario("1003_off_after_menu", s3)
