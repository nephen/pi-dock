use serde::{Deserialize, Serialize};

fn default_mouse() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paint {
    pub text: String,
    pub fg: Option<[u8; 3]>,
    pub bg: Option<[u8; 3]>,
    pub bold: bool,
    pub reverse: bool,
    #[serde(default)]
    pub width: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Card {
    pub id: u64,
    /// 这个 tab 的进程树 RSS（MB）。0 表示还没启动。显示格式由 client 决定。
    #[serde(default)]
    pub memory_mb: u64,
    /// 会话是 bot（原始 cwd 在 ~/.pi/agent/bots/<name>）。侧栏名字行加 🤖 前缀，
    /// 与显示名独立：手动改名后仍认得出是 bot。旧 daemon 不发此字段，默认 false。
    #[serde(default)]
    pub bot: bool,
    /// 置顶标记（★）；旧 daemon 不发，默认 false。
    #[serde(default)]
    pub pinned: bool,
    /// bot 目录名（仅 bot 卡有值）：显示名 π 化后 CLI 按 bot 名寻址靠它
    /// （coordinator 派发流程依赖 send <bot名>）；显示不用它。旧 daemon 不发默认空。
    #[serde(default)]
    pub bot_name: String,
    pub name: String,
    pub state: String,
    pub model: String,
    pub activity: String,
    pub summary: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClientMsg {
    Attach {
        cols: u16,
        rows: u16,
        /// 这台屏幕的名字（pi-dock --view desk）。空 = "default"。
        #[serde(default)]
        view: String,
    },
    Input { data: String },
    /// 尺寸必须是**扣掉侧栏之后**的 pane 宽度；attach 里带的是终端全宽，
    /// 两条都发就会让 PTY 在同一帧里先撑大再缩回（实测 105→79、252→226）。
    Resize {
        cols: u16,
        rows: u16,
        #[serde(default)]
        view: String,
    },
    Focus { id: u64 },
    New { args: String },
    Close,
    Rename { name: String },
    /// 置顶/取消置顶（toggle）：侧栏排序置顶优先，卡片带 ★。
    Pin { id: u64 },
    Sidebar { visible: bool, width: u16 },
    Detach,
    Stop,
    /// 只要一份当前 cards，不注册成 client、不改 pane 尺寸。给 `pi-dock update` 用。
    List,
    /// 开始交接：暂停所有读线程、开 handoff socket，等新 daemon 来领 fd。
    HandoffStart,
    /// 订阅任务事件（task.fired/skipped/done/missed）：连接不退，daemon 推 NDJSON。
    /// tasks 空数组 = 订全部。给 `pi-dock watch` 和外部生产者用。
    Events {
        tasks: Vec<String>,
    },
    /// 一次性 op（同 List：不注册成 client，回一行 ack 就收线）。给 `pi-dock send` 用：
    /// 往目标 tab 的 PTY 原样写 text（调用方负责结尾的 \r）。tab 寻址在 CLI 层解，
    /// 协议只认 id（冻结稿：协议层零语义）。
    Inject {
        tab: u64,
        text: String,
    },
    TaskAdd {
        task: crate::tasks::Task,
    },
    TaskRm {
        name: String,
    },
    /// 面板里的暂停/恢复：paused 直给目标态；恢复时重排 next_ms（不然过期时钟立刻补火）。
    TaskToggle {
        name: String,
        paused: bool,
    },
    TaskList,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ScreenRow {
    Runs(Vec<Paint>),
    Plain(String),
}

/// 已装的 pi 扩展（`pi-dock install-hook` 写的 pi-dock-agent-state.ts）往同一个 socket 写
/// `{"method":"pi_dock.report_session", ...}`，和 client 的 `{"op": ...}` 并存。
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub enum Inbound {
    Op(ClientMsg),
    Report(ReportMsg),
}

#[derive(Debug, Deserialize)]
pub struct ReportMsg {
    pub method: String,
    #[serde(default)]
    pub params: ReportParams,
}

/// 状态不在这里报：pi 自己会用 OSC 7501 把 working/blocked/done/error 打到终端流里。
#[derive(Debug, Default, Deserialize)]
pub struct ReportParams {
    #[serde(default)]
    pub pane_id: String,
    #[serde(default)]
    pub seq: Option<u64>,
    #[serde(default)]
    pub agent_session_path: Option<String>,
    /// hook 的 task_ack / task_done 用：任务名（匹配键 (task, seq)，冻结稿八-2）。
    #[serde(default)]
    pub task: Option<String>,
    /// task_ack 的状态："accepted" | "skipped"
    #[serde(default)]
    pub state: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ServerMsg {
    Layout {
        cards: Vec<Card>,
        sidebar_visible: bool,
        sidebar_width: u16,
        focused: u64,
        /// 侧栏第二行的任务摘要（"任务 2 · 下次 09:00"），无任务时空串。
        #[serde(default)]
        task_summary: String,
    },
    /// 任务事件推送（只给 Events 订阅连接）。op 固定 "event"，kind 在 event 字段。
    Event {
        event: String,
        task: String,
        tab: u64,
        seq: u64,
        #[serde(default)]
        detail: String,
    },
    /// 一次性 op 的 ack（task_* 带全量任务表）。UI 任务面板靠它刷新。
    #[serde(rename = "ack")]
    Ack {
        ok: bool,
        #[serde(default)]
        tasks: Vec<crate::tasks::Task>,
        #[serde(default)]
        error: String,
    },
    Screen {
        cursor: [u16; 2],
        hide_cursor: bool,
        #[serde(default = "default_mouse")]
        mouse: bool,
        rows: Vec<ScreenRow>,
    },
    /// 旧 daemon 已准备交接：新 daemon 拿这两个值去 import。
    HandoffReady { sock: String, token: String },
    Bye,
}
