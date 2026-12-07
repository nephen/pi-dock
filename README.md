# pi-dock

A terminal dock for [`pi`](https://pi.dev) coding sessions: one background daemon owns the
PTYs, and any number of terminals attach to the *same* live sessions. Close the window, lose
SSH, upgrade the binary — the session inside keeps running.

pi-dock 是一个终端会话坞。常驻 daemon 持有每个 tab 的 PTY，你在多个终端里 attach 同一批会话：
断线、关窗口、升级二进制都不会打断里面正在跑的 agent。它是为 [`pi`](https://pi.dev) 这类
终端 coding agent 设计的，不是通用 tmux 复刻。

> 状态：v0.1.x，我自己每天在用（8 个并发 pi 会话、两台屏幕、手机接管）。没有测试覆盖不到的
> 平台承诺，Linux x86-64 是唯一有预编译产物的平台。

![pi-dock 运行效果：左侧 8 个会话卡片，右侧是快捷键面板](docs/screenshot.png)

截图里能看到的：侧栏每张卡片是**标题 + 模型 + 内存条 + 最近一句话摘要**，顶部两行是系统状态和
会话汇总；左下角那行「快捷键」是常驻入口（点它或按 `Ctrl+b ?` 打开面板）。会话名和摘要已换成
化名，真机上那里是你自己的项目名。

## 它解决什么

| 场景 | 没有 pi-dock | 有 pi-dock |
|---|---|---|
| 同时跑多个 agent | 开 N 个终端，切窗口找 | 一个界面，侧栏显示每个会话在干什么 |
| 会话在做什么 | 得切进去看 | 侧栏直接显示最近一句话摘要 + `working` / `done` 状态 |
| SSH 断了 / 关窗口 | 里面的进程跟着死 | daemon 活着，重开就接上 |
| 升级管理器自身 | 杀掉所有会话 | `pi-dock update --handoff` 把 PTY 交给新 daemon，**不打断** |
| 多台屏幕（本机 + 远程） | 各自一套，互不可见 | 同一 daemon 两个视图，可各看各的 tab |

## 安装

### 预编译产物（Linux x86-64）

```bash
curl -fsSL https://github.com/nephen/pi-dock/releases/latest/download/pi-dock-x86_64-linux.tar.gz \
  | tar xz -C /tmp && install -m 755 /tmp/pi-dock ~/.local/bin/pi-dock
```

### 从源码

```bash
git clone https://github.com/nephen/pi-dock && cd pi-dock
cargo build --release          # 需要较新的 stable Rust（我在 1.88 上构建）
install -m 755 target/release/pi-dock ~/.local/bin/pi-dock
```

### 从 herdr 迁过来

```bash
pi-dock import-herdr --yes     # 停 herdr，把它的 session.json 写成 pi-dock 的 layout
```

## 开始用

```bash
pi-dock
```

第一次会拉起 daemon 并建一个 tab。在里面直接跑 `pi`，或跑任何你喜欢的程序。
`Ctrl+b c` 新建终端，`Ctrl+b 1..9` 跳过去。

没有 daemon 时 `pi-dock` 会自动拉起它；`pi-dock stop` 停掉 daemon（tab 里的进程跟着结束，
`layout.json` 保留，重开还会恢复成同样的 tab）。

## 界面与快捷键

所有快捷键要先按前缀 `Ctrl+b`（tmux 一样），再按一个键：

| 键 | 作用 |
|---|---|
| `1`..`9` | 跳到第 N 个 tab |
| `n` / `p` | 下一个 / 上一个 tab |
| `c` | 新建终端（默认跑 `$SHELL`，在里面自己起 `pi`） |
| `x` | 关闭当前 tab（连带里面的进程） |
| `,` | 重命名当前 tab |
| `b` | 显示 / 隐藏侧栏 |
| `m` | 把鼠标交给 pane 里的程序（在 pi 里要自己拖选文本时用），再按一次收回 |
| `?` 或 `h` | 快捷键面板 |
| `d` 或 `q` | 离开这个终端，**daemon 和会话继续跑** |

不用前缀的部分：

鼠标（不用前缀）：

- **直接按住拖动**就是框选复制（无需 Shift），复制结果右上角提示 2 秒。
- **双击**选中光标下的整个词并复制，和拖动走同一条链路（高亮、toast、OSC 52/本地工具兜底都一致）。路径 `/root/.config/pi-dock/layout.json`、URL `https://x.com/a?b=c` 一次拿整条不被切开；引号括号算边界，所以双击 `open(file.txt)` 拿到的是 `file.txt`。第一击仍会照常上报给 pane 里的程序（终端本来就会发两次 press，撤不回），这点和 tmux 一样。
- 拖侧栏和 pane 之间的**分隔条**改侧栏宽度（改的是这台屏幕自己的设置）。
- 点侧栏里的卡片切到那个 tab；点侧栏**最顶行**隐藏侧栏；点**最底行**开关快捷键面板。
- 滚轮默认转交给 pane 里的程序（在 `pi` 里翻页要用它）。

侧栏每张卡片是这个会话的：标题（来自 agent 自报或 jsonl 摘要）、状态、cwd、内存占用；顶部是
系统状态（CPU / 内存 / 磁盘）。`memory_mb == 0` 只表示这个 tab 里的程序没在报内存，不是"没启动"。

## 多台屏幕

两个终端连同一个 daemon 时，它们看到的是**同一批会话**，界面设置各管各的：

- **焦点（在看哪个 tab）** — 每台屏幕独立，记在 `layout.json` 的 `views` 里。
- **侧栏开关和宽度** — 每台屏幕独立，记在 `screens` 里，一台改不影响另一台。
- **PTY 尺寸** — 跟着**正在敲键盘的那台**：它拿到完美排版，另一台拿到重排后的内容。

屏幕身份自动用终端尺寸（`220x67`、`80x28`）识别，不需要你配。想给屏幕起个名字就
`pi-dock --view desk`，之后重开仍回到它自己那个 tab。

> 一个 PTY 只有一个 `winsize`，所以"两台屏幕看同一个 tab 且两边都完美排版"做不到。
> 要两边都完美，就让它们各看各的 tab（`Ctrl+b 数字`切一次，之后永久记住）。

想彻底隔离成两套（各自 daemon、各自会话、互不相干）：

```bash
pi-dock --instance desk     # 本机
pi-dock --instance remote   # ssh 进来那台
```

每个 instance 有自己的 `~/.config/pi-dock-<name>/`。代价是 pane 里的进程翻倍，注意内存。

## 让会话自己报标题：pi hook

```bash
pi-dock install-hook      # 装一个 pi 扩展；重启 daemon 生效
pi-dock uninstall-hook
```

装了之后每个 `pi` 会话会主动把 session jsonl 路径、状态、标题报给自己的 pane，侧栏标题就是
agent 真正在说的那句话，而不是靠猜窗口标题。它同时给 pane 注入这些环境变量：

| 变量 | 含义 |
|---|---|
| `PI_DOCK_SOCKET_PATH` | 这个 pane 所属 daemon 的 socket |
| `PI_DOCK_PANE_ID` | pane 标识（`tab-7`） |
| `PI_DOCK_TAB_ID` | tab id |
| `PI_DOCK_ON_DEMAND` / `PI_DOCK_STARTUP_DELAY_MS` | 见下表（daemon 设的，会往下传） |

上报走 Unix socket 的 `SO_PEERCRED` 校验：只有同机、能对上 pane 身份的进程才改得动那块卡片。

## 更新

```bash
pi-dock update              # 从 GitHub Releases 下载产物，换二进制，重启 daemon
pi-dock update --handoff    # 不打断任何会话：把 PTY 的 fd 交给新 daemon
pi-dock update --source     # 从本地源码 cargo build（没网/要改代码时用）
```

`update` 默认走预编译产物，目标机器不需要 Rust。下载失败会自动回落本地源码构建。
版本没变时它什么都不做，`PI_DOCK_FORCE=1` 可以强制重装。

> **访问 GitHub 要走代理的机器**（国内直连 `objects.githubusercontent.com` 经常超时）：
> `update` 底层用 curl，所以 `export HTTPS_PROXY=http://127.0.0.1:8888` 就生效；也可以用
> `PI_DOCK_PROXY=http://127.0.0.1:8888 pi-dock update` 只对这次生效。下载失败会自动重试
> 3 次（含 `SSL_read: unexpected eof` 这类抽风），都失败才回落源码构建。
> 如果报的是"`cargo` 存在但跑不起来"，那是 rustup 没设 default toolchain 或 `HOME` 不对，
> 不是没装 Rust。

有 tab 正在跑的时候，普通 `update` 会**先拦下来**告诉你是哪几个（重启会打断它们），要么等它
答完，要么明确加 `--yes`，要么用 `--handoff` 不打断。替换是原子的（同目录写临时文件再
`rename`，绝不 truncate 正在运行的 inode），换之前会备份 `layout.json`。

## 配置

状态都在 `~/.config/pi-dock/layout.json`（跟着 `PI_DOCK_DIR` 走）。字段：

```json
{
  "version": 1,
  "focused": 10,
  "sidebar_visible": true,
  "sidebar_width": 26,
  "tabs": [{ "id": 1, "cwd": "/srv/app", "session": "...jsonl", "manual_name": "api", "args": [] }],
  "views":  { "220x67": 10, "80x28": 3 },
  "screens": { "80x28": { "sidebar_visible": false, "sidebar_width": 18 } }
}
```

一般不用手改（daemon 会重写）。排障时可以看同目录的 `pi-dock.log`，多屏幕尺寸切换、tab 归属
都写在里面。

### 环境变量

| 变量 | 默认 | 作用 |
|---|---|---|
| `PI_DOCK_DIR` | `~/.config/pi-dock` | 状态目录（`--instance` 会设它） |
| `PI_DOCK_PI` | 自动找 `pi` | tab 里默认跑什么 |
| `PI_DOCK_ON_DEMAND` | 未设置 | 设 `1` 则 tab 里的进程等你真的 attach 才起。**手机接管要用就别开**——手机只列已经在跑的会话 |
| `PI_DOCK_STARTUP_DELAY_MS` | `100` | 同时恢复很多 tab 时逐个启动的间隔，防止十几个 agent 一起 fork 把机器打死 |
| `PI_DOCK_SRC` | `~/pi-dock` | 源码构建用的目录 |
| `PI_DOCK_PROXY` | 无 | 下载产物走哪个代理 |
| `PI_DOCK_FORCE` | 无 | 设任意值则 `update` 不跳过同版本 |
| `PI_DOCK_HOOK_DIR` | 自动 | `install-hook` 写扩展的位置 |

## 开发

```bash
cargo test --release     # 75 个用例
```

测试是真起 daemon、真开 Unix socket 客户端跑的，不是单测桩：

- `multi_screen.rs` — 多屏幕：小屏不许裁掉大屏内容、侧栏各存一份、谁敲键盘谁拿排版、
  重开后回到自己的 tab
- `handoff_live.rs` — 升级交接后 pane 里的进程 pid 不变（这是这个功能唯一有意义的断言）
- `on_demand.rs` — tab 启动、`PI_DOCK_ON_DEMAND`、启动延迟
- `update_safety.rs` — 原子替换不许碰正在运行的 inode、busy 检查、布局备份
- `summary_shapes.rs` — 各种 session jsonl 形状下的摘要提取（含长会话头尾取样）
- `client_handshake.rs`、`clipboard_copy.rs` — 握手与剪贴板链路

代码里的注释基本都是中文，写的是"为什么这么改"和踩过什么坑，不是复述代码。

## 已知的硬限制

- **一个 PTY 只有一个 `winsize`**，所以同一 tab 在两台不同尺寸的屏幕上不可能同时完美排版。
  给它两台独立 PTY 就意味着两个进程写同一份 session 文件，会话会分叉写坏——比排版乱严重得多，
  所以故意不做。
- 预编译产物只有 Linux x86-64（glibc）。其他平台请 `--source` 或自己 build。
- 剪贴板在 WSL2 里靠 `powershell.exe` 兜底，需要 WSL 集成可用；纯 Linux 走 OSC 52。
- 鼠标框选复制会走终端自己的选择逻辑，某些终端（Windows Terminal 旧版）行为不一致。

## License

MIT — 见 [LICENSE](LICENSE)。
