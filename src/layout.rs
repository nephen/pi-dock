use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_WIDTH: u16 = 32;

/// 一台屏幕自己的界面设置。用 Option 区分"没设过"和"设成 false"：
/// 没设过的屏幕回落到 Layout 里的全局默认，老 layout.json 照旧能用。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScreenConfig {
    #[serde(default)]
    pub sidebar_visible: Option<bool>,
    #[serde(default)]
    pub sidebar_width: Option<u16>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Layout {
    pub version: u32,
    /// 每台屏幕上次在看哪个 tab：{ "desk": 10, "laptop": 3 }。
    /// 没有它时新客户端会全部落到 focused，两台叠在同一个 tab 上抢尺寸。
    #[serde(default)]
    pub views: std::collections::HashMap<String, u64>,
    /// 每台屏幕自己的界面设置（侧栏开关/宽度），key 同 views。
    /// 单 daemon 多屏幕时，一台改侧栏不该带着另一台一起变。
    #[serde(default)]
    pub screens: std::collections::HashMap<String, ScreenConfig>,
    pub next_id: u64,
    pub focused: u64,
    pub sidebar_visible: bool,
    pub sidebar_width: u16,
    pub tabs: Vec<Tab>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tab {
    pub id: u64,
    pub cwd: String,
    pub session: Option<String>,
    pub manual_name: Option<String>,
    pub auto_title: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// agent hook 最后一次上报的 seq；>0 表示 hook 在报，路径和状态以上报为准，
    /// 不再靠 /proc 扫描和屏幕猜。
    #[serde(default)]
    pub last_seq: u64,
    /// 上次退出 daemon 时的状态。"working" 的 tab 重启后会自动拉起，
    /// 其余按需启动（切过去才 spawn），省内存。
    #[serde(default)]
    pub last_state: String,
    /// 上次的最后一条用户消息，未启动的 tab 也能在侧栏认出自己是谁。
    #[serde(default)]
    pub last_summary: String,
    /// 置顶：侧栏排序永远在前，卡片带 ★ 标识。旧 layout.json 无此字段默认 false。
    #[serde(default)]
    pub pinned: bool,
}

impl Layout {
    pub fn fresh() -> Self {
        Self {
            version: 1,
            views: std::collections::HashMap::new(),
            screens: std::collections::HashMap::new(),
            next_id: 1,
            focused: 0,
            sidebar_visible: true,
            sidebar_width: DEFAULT_WIDTH,
            tabs: Vec::new(),
        }
    }

    pub fn alloc(&mut self, cwd: impl Into<String>, session: Option<String>) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.tabs.push(Tab {
            id,
            cwd: cwd.into(),
            session,
            manual_name: None,
            auto_title: String::new(),
            args: Vec::new(),
            last_seq: 0,
            last_state: String::new(),
            last_summary: String::new(),
            pinned: false,
        });
        self.focused = id;
        id
    }
}

pub fn load(path: &Path) -> Layout {
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(_) => return Layout::fresh(),
    };
    match serde_json::from_str::<Layout>(&text) {
        Ok(mut layout) if layout.version == 1 => {
            layout.sidebar_width = layout.sidebar_width.clamp(16, 120);
            if layout.next_id == 0 {
                layout.next_id = layout.tabs.iter().map(|t| t.id).max().unwrap_or(0) + 1;
            }
            layout
        }
        _ => {
            let _ = fs::rename(path, backup(path));
            Layout::fresh()
        }
    }
}

fn backup(path: &Path) -> PathBuf {
    let mut bak = path.as_os_str().to_os_string();
    bak.push(".bak");
    PathBuf::from(bak)
}

pub fn save(path: &Path, layout: &Layout) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let data = serde_json::to_vec_pretty(layout).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut f = File::create(&tmp).map_err(|e| e.to_string())?;
        f.write_all(&data).map_err(|e| e.to_string())?;
        f.write_all(b"\n").map_err(|e| e.to_string())?;
        f.sync_all().map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_roundtrip() {
        let dir = std::env::temp_dir().join(format!("pi-dock-layout-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("layout.json");
        let mut layout = Layout::fresh();
        layout.alloc("/root", Some("/tmp/a.jsonl".into()));
        layout.sidebar_visible = false;
        save(&path, &layout).unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.tabs.len(), 1);
        assert!(!loaded.sidebar_visible);
        assert_eq!(loaded.tabs[0].session.as_deref(), Some("/tmp/a.jsonl"));
        fs::write(&path, b"not json").unwrap();
        let fresh = load(&path);
        assert!(fresh.tabs.is_empty());
        assert!(backup(&path).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn loads_layouts_without_last_seq() {
        // 线上 layout.json 没有 last_seq；缺字段必须能读，否则 load() 会把它改名 .bak
        // 并重建空布局，用户所有 tab 的会话路径就丢了。
        let text = r#"{"version":1,"next_id":3,"focused":2,"sidebar_visible":true,"sidebar_width":32,
          "tabs":[{"id":1,"cwd":"/root","session":"/tmp/a.jsonl","manual_name":null,"auto_title":"x","args":[]},
                  {"id":2,"cwd":"/tmp","session":null,"manual_name":null,"auto_title":"","args":[]}]}"#;
        let layout: Layout = serde_json::from_str(text).expect("旧格式 layout 读不了");
        assert_eq!(layout.tabs.len(), 2);
        assert_eq!(layout.tabs[0].last_seq, 0);
        assert_eq!(layout.tabs[0].session.as_deref(), Some("/tmp/a.jsonl"));
    }
}
