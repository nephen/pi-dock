//! 统一定时任务（P1）：daemon 内建 tick，到点走 PTY 注入 `[dock-task <name>] <message>\r`。
//! 协议与 pibot-dev 冻结稿见 bot 笔记 memory/pi-dock-scheduler-proposal.md（六~八节）。
//! (c) 主通道（hook 长驻 + task_fire）在 P2 落地，届时 reschedule 不动，只换触发端。

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub const TASKS_NAME: &str = "tasks.json";
/// 注入文本上限：防把 pane 输入缓冲塞爆（cron 拼出来的怪消息也挡在这）。
pub const MESSAGE_MAX: usize = 2000;
/// 最短间隔 5s：tick 是 15ms 循环，不设下限等于自造刷屏器。
pub const EVERY_MIN_MS: u64 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Task {
    pub name: String,
    pub tab: u64,
    pub message: String,
    /// 间隔毫秒。与 at 同时给时 at 优先（协议原样收，不做静默改写）。
    #[serde(default)]
    pub every_ms: Option<u64>,
    /// 每天本地时刻 "HH:MM"。
    #[serde(default)]
    pub at: Option<String>,
    /// 身份锚（方案 A）：bot 卡记 bot 名——它跨 /new-session 稳定，是"这个 tab 里跑的是谁"
    /// 的唯一可靠键。fire/wake_spawn 前校验，不符就 missed:tab-identity-changed 并按 bot 名
    /// 自愈重解析（任务跟人走，不跟编号走）。空 = 老任务（v52 及以前写的 tasks.json），
    /// 不校验、行为不变。
    #[serde(default)]
    pub bot: Option<String>,
    /// add 时目标 tab 的 session 路径，只做诊断与双写守卫的参照，不用来拦普通任务
    /// （用户在同一 tab 里 /new 换会话是合法的，拦了就是误杀）。
    #[serde(default)]
    pub session: Option<String>,
    /// 选中日 "w1,3,5"（每周，周一=1…周日=7）或 "m1,15"（每月几号；当月没这天则跳过，
    /// 如 31 号在 2 月不触发）。必配 at。None=每天（只有 at）或纯间隔（只有 every）。
    #[serde(default)]
    pub on: Option<String>,
    /// "skip"（默认）| "queue"
    #[serde(default)]
    pub when_idle: String,
    /// 离线唤醒：目标 tab 不在时按这段 argv 拉新 tab（如 "pi --bot pibot-dev"）。
    /// 协议零语义：daemon 只懂 argv，不懂 bot；无 spawn 的任务行为不变。
    #[serde(default)]
    pub spawn: Option<String>,
    /// 下次触发（epoch 毫秒）。
    pub next_ms: u64,
    #[serde(default)]
    pub last_fire_ms: Option<u64>,
    /// fired | skipped:busy | missed:... —— 语义：done=唤醒周期结束，成败留给生产者。
    #[serde(default)]
    pub last_result: String,
    #[serde(default)]
    pub paused: bool,
    /// 已 spawn、等新 pane 的 hook_hello（内存态，不落盘：daemon 重启后 tab
    /// 要么活着照常 fire，要么没了下次再 spawn）。
    #[serde(skip)]
    pub spawn_wait: Option<std::time::Instant>,
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    let i = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let (num, unit) = s.split_at(i);
    let n: u64 = num.parse().ok().filter(|n| *n > 0)?;
    let mult = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => return None,
    };
    n.checked_mul(mult)
}

/// "9:05" / "09:05" -> (9, 5)。
pub fn parse_at(s: &str) -> Option<(u32, u32)> {
    let (h, m) = s.trim().split_once(':')?;
    let h: u32 = h.trim().parse().ok()?;
    let m: u32 = m.trim().parse().ok()?;
    (h < 24 && m < 60).then_some((h, m))
}

/// "w1,3,5" / "m1,15" -> (kind, days)。w=1..7（周一=1），m=1..31。
pub fn parse_on(s: &str) -> Option<(char, Vec<u32>)> {
    let s = s.trim();
    let kind = s.chars().next()?;
    if !matches!(kind, 'w' | 'm') {
        return None;
    }
    let mut days: Vec<u32> = Vec::new();
    for p in s[1..].split(',') {
        let n: u32 = p.trim().parse().ok()?;
        let ok = if kind == 'w' { (1..=7).contains(&n) } else { (1..=31).contains(&n) };
        if !ok || days.contains(&n) {
            return None;
        }
        days.push(n);
    }
    (!days.is_empty()).then_some((kind, days))
}

/// 严格晚于 from_ms 的下一次「选中日 + 本地 HH:MM」。逐日前推（周≤7 天、月≤62 天一轮），
/// 月内不存在的日自然跳过（31 号遇短月=顺延到有 31 的月份）。DST 交给 mktime 归一。
pub fn next_on(on: &str, h: u32, m: u32, from_ms: u64) -> Option<u64> {
    let (kind, days) = parse_on(on)?;
    let span = if kind == 'w' { 8 } else { 63 };
    for ahead in 0..span {
        let mut tm = local_parts(from_ms + ahead as u64 * 86_400_000)?;
        let ours = match kind {
            'w' => { let w = tm.tm_wday; if w == 0 { 7 } else { w as u32 } }
            _ => tm.tm_mday as u32,
        };
        if !days.contains(&ours) {
            continue;
        }
        tm.tm_hour = h as i32;
        tm.tm_min = m as i32;
        tm.tm_sec = 0;
        if let Some(ms) = epoch_ms_of(tm) {
            if ms > from_ms {
                return Some(ms);
            }
        }
    }
    None
}

/// 人话排期（列表/面板/CLI 共用一个源）：周/月/每天/间隔。
pub fn sched_text(t: &Task) -> String {
    let at = t.at.as_deref().unwrap_or("");
    match t.on.as_deref().and_then(parse_on) {
        Some(('w', ds)) => format!("每周 {} {at}", ds.iter().map(|d| format!("周{d}")).collect::<Vec<_>>().join(",")),
        Some(('m', ds)) => format!("每月 {}日 {at}", ds.iter().map(|d| d.to_string()).collect::<Vec<_>>().join(",")),
        Some(_) => format!("每天 {at}"), // parse_on 只产 w/m，这里防御性兜底
        None if !at.is_empty() => format!("每天 {at}"),
        None => match t.every_ms {
            Some(e) if e % 86_400_000 == 0 => format!("每 {}d", e / 86_400_000),
            Some(e) if e % 3_600_000 == 0 => format!("每 {}h", e / 3_600_000),
            Some(e) if e % 60_000 == 0 => format!("每 {}m", e / 60_000),
            Some(e) => format!("每 {}s", e / 1000),
            None => "一次性?".into(),
        },
    }
}

fn local_parts(ms: u64) -> Option<libc::tm> {
    let t = (ms / 1000) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::localtime_r(&t, &mut tm) };
    (ok == &mut tm as *mut libc::tm).then_some(tm)
}

fn epoch_ms_of(mut tm: libc::tm) -> Option<u64> {
    tm.tm_isdst = -1; // DST 二义交给 libc 归一
    let t = unsafe { libc::mktime(&mut tm) };
    if t < 0 {
        None
    } else {
        Some(t as u64 * 1_000)
    }
}

/// 严格晚于 from_ms 的下一次本地 HH:MM。跨月由 mktime 归一。
/// shortcut: 按本地钟点走，DST 当天该任务落在 23h/25h——对"每天 9 点"这正是想要的语义。
pub fn next_daily(h: u32, m: u32, from_ms: u64) -> Option<u64> {
    let mut tm = local_parts(from_ms)?;
    tm.tm_hour = h as i32;
    tm.tm_min = m as i32;
    tm.tm_sec = 0;
    let today = epoch_ms_of(tm)?;
    if today > from_ms {
        return Some(today);
    }
    let mut tm = local_parts(from_ms)?;
    tm.tm_hour = h as i32;
    tm.tm_min = m as i32;
    tm.tm_sec = 0;
    tm.tm_mday += 1;
    epoch_ms_of(tm)
}

/// 从 spawn argv 里取"这个任务是给谁的"：`pi --bot coordinator --new-session` → coordinator。
/// spawn 命令是任务主人最可靠的声明——比"目标 tab 此刻坐着谁"可靠（事故就是任务建在了
/// 别人的 tab 上，按 tab 记锚会把锚记成受害者）。
pub fn bot_from_spawn(argv: &str) -> Option<String> {
    let args: Vec<&str> = argv.split_whitespace().collect();
    for (i, a) in args.iter().enumerate() {
        if *a == "--bot" {
            return args.get(i + 1).map(|s| s.to_string()).filter(|s| !s.is_empty());
        }
        if let Some(v) = a.strip_prefix("--bot=") {
            return (!v.is_empty()).then(|| v.to_string());
        }
    }
    None
}

/// 身份判定：任务的 bot 锚 vs tab 当前实际 bot。
pub enum Identity {
    /// 一致，或无从判断（老任务/pane 只是 shell）——照常 fire。
    Ok,
    /// tab 已被别的 bot 占据：不许往里注入（会串门，还会让新 bot 用别人的 tab 号上报，
    /// 把 layout.session 改写掉=身份永久翻转，见 scripts/repro_tab_identity_flip.py）。
    Mismatch,
}

pub fn identity_verdict(task_bot: Option<&str>, current_bot: Option<&str>) -> Identity {
    match (task_bot, current_bot) {
        (Some(a), Some(b)) if a != b => Identity::Mismatch,
        // 任务没记身份（老任务）但 tab 现在是某个 bot 的：同样不许注入。
        (None, Some(_)) => Identity::Mismatch,
        // pane 只是 shell / 未启动 / 身份相同：放行（离线唤醒正是要在这种情况下拉起本人）。
        _ => Identity::Ok,
    }
}

/// 校验 spec 并生成可入库的 Task。at 非法、every 过短、双空日程都在这里拦下。
pub fn new_task(name: &str, tab: u64, message: &str, every_ms: Option<u64>, at: Option<&str>, on: Option<&str>, when_idle: &str, spawn: Option<&str>, now: u64) -> Result<Task, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("任务名不能为空".into());
    }
    if name.contains(' ') || name.contains(']') {
        return Err("任务名不能含空格或 ]（会破坏 [dock-task <name>] 头）".into());
    }
    let message = message.trim();
    if message.is_empty() {
        return Err("消息不能为空".into());
    }
    if message.chars().count() > MESSAGE_MAX {
        return Err(format!("消息超过 {MESSAGE_MAX} 字"));
    }
    let wi = if when_idle.is_empty() { "skip" } else { when_idle };
    if wi != "skip" && wi != "queue" {
        return Err(format!("when_idle 只认 skip/queue，收到 {wi}"));
    }
    let at_s = at.map(|a| a.trim().to_string()).filter(|a| !a.is_empty());
    let on_s = on.map(|o| o.trim().to_string()).filter(|o| !o.is_empty());
    let next_ms = match (&on_s, &at_s, every_ms) {
        (Some(o), Some(a), _) => {
            let (h, m) = parse_at(a).ok_or_else(|| format!("at 要 HH:MM，收到 {a}"))?;
            parse_on(o).ok_or_else(|| format!("on 要 w1,3,5（周 1-7）或 m1,15（月 1-31），收到 {o}"))?;
            next_on(o, h, m, now).ok_or("算不出下次触发时刻（时区数据缺失？）")?
        }
        (Some(_), None, _) => return Err("--weekly/--monthly 需要配 --at HH:MM".into()),
        (None, Some(a), _) => {
            let (h, m) = parse_at(a).ok_or_else(|| format!("at 要 HH:MM，收到 {a}"))?;
            next_daily(h, m, now).ok_or("算不出下次触发时刻（时区数据缺失？）")?
        }
        (None, None, Some(e)) if e >= EVERY_MIN_MS => now + e,
        (None, None, Some(e)) => return Err(format!("every 至少 {EVERY_MIN_MS} ms，收到 {e}")),
        (None, None, None) => return Err("every/at/weekly/monthly 至少给一个".into()),
    };
    let spawn_s = spawn.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    if spawn.map(|s| s.trim().is_empty()) == Some(true) {
        return Err("spawn 模板不能是空串".into());
    }
    Ok(Task {
        name: name.to_string(),
        tab,
        message: message.to_string(),
        every_ms,
        at: at_s,
        on: on_s,
        bot: None,
        session: None,
        when_idle: wi.to_string(),
        spawn: spawn_s,
        next_ms,
        last_fire_ms: None,
        last_result: String::new(),
        paused: false,
        spawn_wait: None,
    })
}

impl Task {
    /// 身份锚由 daemon 在 TaskAdd 时按目标卡的真实身份填（单一权威，socket/CLI 两条入口都覆盖）。
    pub fn with_identity(mut self, bot: Option<String>, session: Option<String>) -> Self {
        self.bot = bot.filter(|s| !s.is_empty());
        self.session = session.filter(|s| !s.is_empty());
        self
    }
}

/// fire/skip/miss 之后的下次排期。interval 不补跑宕机期间漏掉的轮次
/// （shortcut: 补跑语义 P2 与 done 回执一起定，先按"从现在重新计时"）。
pub fn reschedule(t: &mut Task, now: u64) {
    // on 存在但 at 缺（new_task 拒绝，只可能是手改盘文件）→ 退化按每天/间隔走。
    t.next_ms = match (t.on.as_deref().and_then(parse_on), t.at.as_deref().and_then(parse_at), t.every_ms) {
        (Some(_), Some((h, m)), _) => t.on.as_deref().and_then(|o| next_on(o, h, m, now)).unwrap_or(now + 60_000),
        (_, Some((h, m)), _) => next_daily(h, m, now).unwrap_or(now + 60_000),
        (_, None, Some(e)) => now + e,
        _ => now + 3_600_000,
    };
}

/// 注入给 pane 的一行：文本头不以斜杠开头（未知斜杠命令会被 extension command 吞掉，
/// 冻结稿 Q1），以 \r 结尾提交。
pub fn task_line(name: &str, message: &str) -> String {
    format!("[dock-task {name}] {message}\r")
}

pub fn load(dir: &Path) -> Vec<Task> {
    let path = dir.join(TASKS_NAME);
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    match serde_json::from_str::<Vec<Task>>(&text) {
        Ok(ts) => ts,
        Err(e) => {
            // 坏文件不静默清空：改名留着，现场还在。
            let bad = dir.join(format!("{TASKS_NAME}.bad-{}", now_ms()));
            let _ = fs::rename(&path, &bad);
            eprintln!("tasks.json 解析失败（{e}），已挪到 {}", bad.display());
            Vec::new()
        }
    }
}

pub fn save(dir: &Path, tasks: &[Task]) -> Result<(), String> {
    // 原子写：临时文件 + rename，绝不 truncate 旧 inode（同 swap_binary 的教训）。
    let tmp = dir.join(format!("{TASKS_NAME}.tmp"));
    let text = serde_json::to_string_pretty(tasks).map_err(|e| e.to_string())?;
    fs::write(&tmp, text).map_err(|e| e.to_string())?;
    fs::rename(&tmp, dir.join(TASKS_NAME)).map_err(|e| e.to_string())
}

/// World 只持有 layout 文件路径；从它反推目录再存。
pub fn save_tasks(layout_path: &Path, tasks: &[Task]) -> Result<(), String> {
    let dir = layout_path.parent().ok_or("layout 路径没有父目录")?;
    save(dir, tasks)
}

/// 本地钟点显示（CLI 回显下次触发时间用）。
pub fn fmt_local(ms: u64) -> String {
    match local_parts(ms) {
        Some(tm) => format!("{:02}-{:02} {:02}:{:02}", tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min),
        None => format!("{ms}ms"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_at() {
        assert_eq!(parse_duration("90s"), Some(90_000));
        assert_eq!(parse_duration("10m"), Some(600_000));
        assert_eq!(parse_duration("6h"), Some(21_600_000));
        assert_eq!(parse_duration("2d"), Some(172_800_000));
        assert_eq!(parse_duration("0s"), None);
        assert_eq!(parse_duration("5"), None);
        assert_eq!(parse_duration("wk"), None);
        assert_eq!(parse_at("9:05"), Some((9, 5)));
        assert_eq!(parse_at("09:05"), Some((9, 5)));
        assert_eq!(parse_at("24:00"), None);
        assert_eq!(parse_at("9:60"), None);
        assert_eq!(parse_at("9"), None);
    }

    #[test]
    fn next_daily_is_strictly_future_within_a_day() {
        let now = now_ms();
        let (h, m) = (3, 17);
        let next = next_daily(h, m, now).unwrap();
        assert!(next > now, "必须严格在未来");
        assert!(next - now <= 86_400_000 + 2_000, "最迟明天同一时刻: {}ms 后", next - now);
        let tm = local_parts(next).unwrap();
        assert_eq!((tm.tm_hour as u32, tm.tm_min as u32), (h, m), "落点必须是本地 {h}:{m:02}");
    }

    #[test]
    fn new_task_validation_and_schedule() {
        let now = 1_700_000_000_000;
        let ok = new_task("morning", 3, "做晨报", Some(3_600_000), None, None, "", None, now).unwrap();
        assert_eq!(ok.next_ms, now + 3_600_000);
        assert_eq!(ok.when_idle, "skip", "缺省 skip");
        assert!(new_task("morning", 3, "x", Some(1000), None, None, "", None, now).is_err(), "every 下限");
        assert!(new_task("morning", 3, "x", None, None, None, "", None, now).is_err(), "双空日程");
        assert!(new_task("bad name", 3, "x", Some(6_000), None, None, "", None, now).is_err(), "名字带空格破坏文本头");
        // at 合法时能建出来：
        assert!(new_task("ok", 3, "x", None, Some("09:00"), None, "queue", None, now).is_ok());
        // spawn 模板：存下、空串拒收
        let with_spawn = new_task("tidy", 3, "x", None, Some("03:22"), None, "queue", Some(" pi --bot foo "), now).unwrap();
        assert_eq!(with_spawn.spawn.as_deref(), Some("pi --bot foo"), "spawn 该 trim 后存下");
        assert!(new_task("tidy", 3, "x", None, Some("03:22"), None, "", Some("   "), now).is_err(), "空串 spawn 该拒");
        // at 合法时 next 必须算得出来（此时区机器上）；非法格式必须报错：
        assert!(new_task("ok", 3, "x", None, Some("99:99"), None, "", None, now).is_err());
        let long = "字".repeat(MESSAGE_MAX + 1);
        assert!(new_task("ok", 3, &long, Some(6_000), None, None, "", None, now).is_err());
    }

    #[test]
    fn reschedule_prefers_at_and_moves_forward() {
        let mut t = Task {
            name: "a".into(),
            tab: 1,
            message: "m".into(),
            every_ms: Some(60_000),
            at: Some("09:00".into()),
            on: None, bot: None, session: None, when_idle: "skip".into(),
            spawn: None,
            next_ms: 0,
            last_fire_ms: None,
            last_result: String::new(),
            paused: false,
            spawn_wait: None,
        };
        let now = now_ms();
        reschedule(&mut t, now);
        assert!(t.next_ms > now);
        t.at = None;
        reschedule(&mut t, now);
        assert_eq!(t.next_ms, now + 60_000, "没 at 才走 every");
    }

    #[test]
    fn task_line_shape() {
        // 冻结稿：不以斜杠开头、\r 提交。
        assert_eq!(task_line("morning", "做晨报"), "[dock-task morning] 做晨报\r");
    }

    #[test]
    fn save_is_atomic_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("pd-tasks-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let t = new_task("morning", 3, "做晨报", Some(3_600_000), None, None, "queue", None, 1_700_000_000_000).unwrap();
        save(&dir, &[t.clone()]).unwrap();
        assert_eq!(load(&dir), vec![t]);
        // 坏文件：改名保留，不静默清空。
        fs::write(dir.join(TASKS_NAME), b"{ broken").unwrap();
        assert!(load(&dir).is_empty());
        assert!(fs::read_dir(&dir).unwrap().flatten().any(|e| e.file_name().to_string_lossy().starts_with("tasks.json.bad")));
        let _ = fs::remove_dir_all(&dir);
    }
}
