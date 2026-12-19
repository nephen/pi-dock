//! pi-dock 自带的 agent 技能：SKILL.md 内嵌在二进制里，和 hook 一样由 update 自动落盘到
//! ~/.pi/agent/skills/pi-dock/SKILL.md——任何机器 `pi-dock update` 之后，机器上的 agent
//! 就"会用" task/send/watch，不需要谁再去抄一份用法。
use std::fs;
use std::path::PathBuf;

/// 正文里的归属标记：install/uninstall 只认带这个的文件；别人手写的同名文件绝不覆盖。
const SENTINEL: &str = "maintained-by: pi-dock";

pub const SOURCE: &str = r#"---
name: pi-dock
description: |
  操作 pi-dock（Rust 写的终端会话坞：daemon 管多个 PTY tab，每个 tab 里跑着 pi 或 shell）。
  用于：给某个会话 tab 定时的中文/英文任务（task add 每日/间隔/离线唤醒）、往指定 tab 注入一行命令（send）、
  订阅任务事件（watch）、改名与会话名同步、以及查看/诊断 dock 状态。
  触发词：pi-dock、dock、定时任务、task add、send 到某个 tab、watch 任务事件、接管会话、dock-task。
  与本机 pi-dock 源码开发无关（那在 pi-dock-dev bot）；这里只覆盖"用"。
---
<!-- maintained-by: pi-dock -->

# pi-dock 常用操作

## 这是什么

一个常驻 daemon 管着一组终端 tab（layout.json 记录），人从多台屏幕 `pi-dock` attach 看同一批 tab。
状态目录默认 `~/.config/pi-dock/`（layout.json、tasks.json、pi-dock.sock、pi-dock.log）。
环境变量 `PI_DOCK_DIR` 可整体换目录；`--instance <名>` 起独立一套（daemon+目录都隔离）。
在 pane 里跑的进程会看到 `PI_DOCK_ENV=1`、`PI_DOCK_PANE_ID=tab-<id>`、`PI_DOCK_SOCKET_PATH`。

## 命令

```bash
pi-dock task add <tab> <任务名> [--every 6h | --at 09:00 | --weekly 1,3,5 --at 09:00 | --monthly 1,15 --at 09:00] [--queue] [--spawn 'pi --bot x'] <消息...>
pi-dock task list          # 名字/排期/目标 tab/上次结果/[离线唤醒]
pi-dock task rm <任务名>
pi-dock send <tab|名字> <文本...>     # 往目标 pane 注入一行并回车（手动 fire/调试）
pi-dock watch [任务名...]             # NDJSON 订阅 task.fired/skipped/done/missed，Ctrl-C 退出
pi-dock update --handoff   # 无感升级：PTY 交接给新 daemon，pane 进程不打断
pi-dock stop               # 停 daemon（会打断所有 tab，慎）
```

- tab 寻址：id、bot 名、显示名都行；优先级 bot名精确 > bot名子串 > 显示名精确 > 显示名子串。
- 排期：`--at 09:00` 每天本地时刻；`--weekly 1,3,5 --at 09:00` 每周选中日（周一=1…周日=7）；`--monthly 1,15 --at 09:00` 每月几号（当月无此日则跳过，如 31 号遇 2 月顺延到 3 月）；`--every 6h`（s/m/h/d）间隔；都不给 = 一次性（配合手动或 --spawn）。--weekly/--monthly 必须配 --at。
- 到点行为：往目标会话注入一条 custom 消息，首行 `[dock-task 任务名]`；**bot 端约定：这类消息是调度任务不是人话，不要写进记忆**。
- 身份锚（v0.1.2.53 起）：add 时自动记下任务的主人——优先取 `--spawn` 里 `--bot <名>` 声明的 bot，其次取目标 tab 当时的身份。fire 前校验：tab 里坐的不是本人就**绝不注入**，记 `missed:tab-identity-changed` 并按 bot 名自愈改指到本人所在 tab（事件 `task.retargeted`，tasks.json 的 tab 字段随之更新）；找不到唯一的本人 tab（比如两个 tab 都声称是同一个 bot）就本轮不投递、不暂停，下个排期再试并 loud log。老 tasks.json 没锚的，daemon 启动时按 tab 当时身份补锚。
- 目标正忙：默认 skip（记 missed）；`--queue` 排队等空闲。
- 目标不在线：带 `--spawn` 才拉起新会话补发（离线唤醒）；不带则记 missed。
- done 回执由 pane 内 pi 的 pi-dock 扩展在回合落定时发；`task list` 的"上次结果"即对账依据。
- 双写守卫：同一个会话 jsonl 已被别的**活** tab 持有时，daemon 拒绝再记第二个写者（上报侧拒绝改写 layout.session、resume 侧只起裸 shell），并写日志——两个 pane 各 `pi --session` 同一文件会让会话树状态分叉。
- 任务持久化在 `$PI_DOCK_DIR/tasks.json`，daemon 重启自动续排。
- `task list` 与界面面板显示的是同一份人话排期（每周 周1,周3 09:00 / 每月 1,15日 09:00 / 每天 09:00 / 每 1h）；界面新建向导第 3 步也认「周1,3,5 09:00」「月1 09:00」。

## 改名与会话名

界面里右键卡片→重命名（或 Ctrl+b ,）：弹窗改名会 ① 往会话 jsonl 追加 session_info（等价 pi 里 /tabname，/resume、手机列表、重开后的 pi 即刻见新名）；② 若 pane 里 pi 的扩展是新版且加载过，运行中的终端活标题也即时刷。旧扩展收不到②属正常降级。

## 诊断

- `tail -n 50 ~/.config/pi-dock/pi-dock.log`：fire/skip/done/落盘名都留痕。
- 扩展没生效先确认：`pi-dock install-hook`（也管 skill 落盘），pane 内 `/reload` 或重开 pi。
- 绝不要用 pkill 杀 daemon：会连坐正在跑的会话；要重启用 `pi-dock update --handoff`。
- 命令行显式 `--instance`/参数优先于继承来的 `PI_DOCK_DIR`（pane 里环境是从宿主 tab 带来的）。
"#;

pub fn skill_path() -> PathBuf {
    if let Some(dir) = std::env::var_os("PI_DOCK_SKILL_DIR") {
        return PathBuf::from(dir).join("SKILL.md");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".pi/agent/skills/pi-dock/SKILL.md")
}

/// 幂等落盘：内容一致不动；不是自己写的拒绝覆盖。返回 (路径, 是否写入)。
pub fn install() -> Result<(PathBuf, bool), String> {
    let path = skill_path();
    fs::create_dir_all(path.parent().ok_or("技能路径没有父目录")?).map_err(|e| e.to_string())?;
    match fs::read_to_string(&path) {
        Ok(text) if text.contains(SENTINEL) && text == SOURCE => return Ok((path, false)),
        Ok(text) if !text.contains(SENTINEL) => {
            return Err(format!("{} 已存在且不是 pi-dock 写的，不动它", path.display()));
        }
        _ => {}
    }
    fs::write(&path, SOURCE).map_err(|e| format!("写 {}: {e}", path.display()))?;
    Ok((path, true))
}

/// 只删自己写的。
pub fn uninstall() -> Result<Option<PathBuf>, String> {
    let path = skill_path();
    match fs::read_to_string(&path) {
        Ok(text) if text.contains(SENTINEL) => {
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
    fn install_is_idempotent_and_refuses_foreign_files() {
        let dir = std::env::temp_dir().join(format!("pi-dock-skill-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        std::env::set_var("PI_DOCK_SKILL_DIR", &dir);
        let (path, wrote) = install().unwrap();
        assert!(wrote && path.is_file());
        let (_, wrote2) = install().unwrap();
        assert!(!wrote2, "内容一致不该重写");
        // 别人的同名文件：拒绝覆盖
        fs::remove_file(&path).unwrap();
        fs::write(&path, "hand written skill").unwrap();
        assert!(install().is_err());
        assert!(uninstall().is_err(), "外来的不许删");
        fs::write(&path, SOURCE).unwrap();
        assert!(uninstall().unwrap().is_some());
        std::env::remove_var("PI_DOCK_SKILL_DIR");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn skill_doc_covers_the_cli_surface() {
        // 与 main.rs 帮助同步的最低集合：漏了就是文档欠账（联调踩过"文档≠实现"的坑）。
        for token in ["task add", "send <", "watch", "update --handoff", "dock-task", "--spawn", "--queue", "--weekly", "--monthly", "missed:tab-identity-changed", "task.retargeted", "PI_DOCK_DIR", "maintained-by: pi-dock"] {
            assert!(SOURCE.contains(token), "skill 缺 {token}");
        }
        assert!(SOURCE.starts_with("---\nname: pi-dock"), "frontmatter 首行必须是 ---");
    }
}
