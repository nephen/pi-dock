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
    pub name: String,
    pub state: String,
    pub model: String,
    pub activity: String,
    pub summary: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ClientMsg {
    Attach { cols: u16, rows: u16 },
    Input { data: String },
    Resize { cols: u16, rows: u16 },
    Focus { id: u64 },
    New { args: String },
    Close,
    Rename { name: String },
    Sidebar { visible: bool, width: u16 },
    Detach,
    Stop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ScreenRow {
    Runs(Vec<Paint>),
    Plain(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ServerMsg {
    Layout {
        cards: Vec<Card>,
        sidebar_visible: bool,
        sidebar_width: u16,
        focused: u64,
    },
    Screen {
        cursor: [u16; 2],
        hide_cursor: bool,
        #[serde(default = "default_mouse")]
        mouse: bool,
        rows: Vec<ScreenRow>,
    },
    Bye,
}
