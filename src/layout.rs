use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

pub const DEFAULT_WIDTH: u16 = 32;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Layout {
    pub version: u32,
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
}

impl Layout {
    pub fn fresh() -> Self {
        Self {
            version: 1,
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
}
