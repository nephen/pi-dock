use crate::layout::Layout;
use serde_json::Value;
use std::process::Command;

pub fn layout_from_herdr(text: &str) -> Result<Layout, String> {
    let root: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let ws = root
        .get("workspaces")
        .and_then(|w| w.as_array())
        .and_then(|a| a.first())
        .ok_or("session.json 里没有 workspace")?;
    let tabs = ws.get("tabs").and_then(|t| t.as_array()).ok_or("没有 tabs")?;
    let mut layout = Layout::fresh();
    for tab in tabs {
        let pane = first_pane(tab);
        let cwd = pane
            .and_then(|p| p.get("cwd"))
            .and_then(|c| c.as_str())
            .unwrap_or("/root");
        let session = pane.and_then(session_path);
        layout.alloc(cwd, session);
    }
    if let Some(active) = ws.get("active_tab").and_then(|n| n.as_u64()) {
        if let Some(tab) = layout.tabs.get(active as usize) {
            layout.focused = tab.id;
        }
    }
    Ok(layout)
}

fn first_pane(tab: &Value) -> Option<&Value> {
    let panes = tab.get("panes")?.as_object()?;
    // shortcut: a herdr tab with several panes keeps only the first, upgrade if split layouts show up in session.json
    panes.values().next()
}

fn session_path(pane: &Value) -> Option<String> {
    let session = pane.get("agent_session")?;
    if session.get("kind").and_then(|k| k.as_str()) != Some("path") {
        return None;
    }
    let value = session.get("value").and_then(|v| v.as_str())?;
    if value.is_empty() { None } else { Some(value.to_string()) }
}

pub fn stop_herdr() {
    let user_bin = crate::home_dir().join(".local/bin/herdr");
    let bin = if user_bin.is_file() {
        user_bin.to_string_lossy().into_owned()
    } else {
        "herdr".into()
    };
    let _ = Command::new(bin).args(["server", "stop"]).status();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_sessions_and_skips_missing() {
        let text = r#"{
          "workspaces": [{
            "active_tab": 1,
            "tabs": [
              {"panes": {"1": {"cwd": "/root", "agent_session": {"kind": "path", "value": "/tmp/a.jsonl"}}}},
              {"panes": {"2": {"cwd": "/tmp"}}}
            ]
          }]
        }"#;
        let layout = layout_from_herdr(text).unwrap();
        assert_eq!(layout.tabs.len(), 2);
        assert_eq!(layout.tabs[0].session.as_deref(), Some("/tmp/a.jsonl"));
        assert!(layout.tabs[1].session.is_none());
        assert_eq!(layout.tabs[1].cwd, "/tmp");
        assert_eq!(layout.focused, layout.tabs[1].id);
    }
}
