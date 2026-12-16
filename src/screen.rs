use crate::proto::{Paint, ScreenRow};
use vt100::Color;

pub fn row_runs(screen: &vt100::Screen, row: u16, cols: u16) -> Vec<Paint> {
    let mut runs = Vec::new();
    let mut col = 0;
    while col < cols {
        let cell = screen.cell(row, col);
        let (text, fg, bg, bold, reverse, width) = match cell {
            Some(cell) if cell.is_wide_continuation() => {
                col += 1;
                continue;
            }
            Some(cell) => {
                let text = cell.contents();
                let width = if cell.is_wide() {
                    2
                } else {
                    unicode_width::UnicodeWidthStr::width(text.as_str()).max(1) as u16
                };
                let text = if text.is_empty() { " ".into() } else { text };
                (text, color_rgb(cell.fgcolor()), color_rgb(cell.bgcolor()), cell.bold(), cell.inverse(), width)
            }
            None => (" ".into(), None, None, false, false, 1),
        };
        push_run(&mut runs, &text, fg, bg, bold, reverse, width);
        col += width;
    }
    runs
}

/// 按目标尺寸生成推给某个客户端的屏幕帧。PTY 拿的是 controller 的尺寸，
/// 比它窄的客户端要拿到折行重排后的内容，而不是右边被裁掉一截。
/// 返回 (行, 光标 [x, y], 是否隐藏光标, 鼠标上报是否开着)。
pub fn frame(screen: &vt100::Screen, cols: u16, rows: u16) -> (Vec<ScreenRow>, [u16; 2], bool, bool) {
    let (src_rows, src_cols) = screen.size();
    let cols = cols.max(1);
    let mut out: Vec<Vec<Paint>> = Vec::new();
    let mut row_start: Vec<usize> = Vec::new();
    for row in 0..src_rows {
        let runs = row_runs(screen, row, src_cols);
        row_start.push(out.len());
        if cols >= src_cols {
            out.push(runs);
        } else {
            out.extend(split_runs(&runs, cols));
        }
    }
    let (cy, cx) = screen.cursor_position();
    let base = row_start.get(cy as usize).copied().unwrap_or(out.len());
    let cursor_row = base as u32 + (cx as usize / cols as usize) as u32;
    let cursor_col = cx % cols;
    // 去掉尾部空段，然后分两种情况：内容超过一屏就取**最后** rows 段（贴底，
    // 看到的是最新输出），不满一屏就**贴顶**、空行补在后面。
    // 曾经无条件底部对齐（空行插到开头 + 光标加 extra），结果新开 shell 时 prompt
    // 被顶到最后一行、上面二十几行全空——真终端刚开 shell 是贴顶的。
    let blank = |runs: &Vec<Paint>| runs.iter().all(|r| r.text.trim().is_empty());
    while out.last().map(blank).unwrap_or(false) {
        out.pop();
    }
    let skip = out.len().saturating_sub(rows as usize);
    let mut lines: Vec<Vec<Paint>> = out[skip..].to_vec();
    while lines.len() < rows as usize {
        lines.push(Vec::new());
    }
    let y = cursor_row.saturating_sub(skip as u32).min(rows.saturating_sub(1) as u32) as u16;
    (
        lines.into_iter().map(ScreenRow::Runs).collect(),
        [cursor_col, y],
        screen.hide_cursor(),
        screen.mouse_protocol_mode() != vt100::MouseProtocolMode::None,
    )
}

/// 把一行 runs 按目标宽度折成多行，保留每段的颜色属性。
fn split_runs(runs: &[Paint], width: u16) -> Vec<Vec<Paint>> {
    let width = width.max(1);
    let mut lines: Vec<Vec<Paint>> = Vec::new();
    let mut current: Vec<Paint> = Vec::new();
    let mut used = 0u16;
    for run in runs {
        for ch in run.text.chars() {
            let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1).max(1) as u16;
            // 宽字符塞不进最后一列时整段换行，否则会切出半个字。
            if used + w > width {
                lines.push(std::mem::take(&mut current));
                used = 0;
            }
            push_run(&mut current, &ch.to_string(), run.fg, run.bg, run.bold, run.reverse, w);
            used += w;
        }
    }
    lines.push(current);
    lines
}

fn push_run(runs: &mut Vec<Paint>, text: &str, fg: Option<[u8; 3]>, bg: Option<[u8; 3]>, bold: bool, reverse: bool, width: u16) {
    if let Some(last) = runs.last_mut() {
        if last.fg == fg && last.bg == bg && last.bold == bold && last.reverse == reverse {
            last.text.push_str(text);
            last.width = last.width.saturating_add(width);
            return;
        }
    }
    runs.push(Paint { text: text.to_string(), fg, bg, bold, reverse, width });
}

fn color_rgb(color: Color) -> Option<[u8; 3]> {
    match color {
        Color::Default => None,
        Color::Idx(i) => Some(idx(i)),
        Color::Rgb(r, g, b) => Some([r, g, b]),
    }
}

fn idx(i: u8) -> [u8; 3] {
    const BASE: [[u8; 3]; 16] = [
        [0, 0, 0],
        [205, 49, 49],
        [13, 188, 121],
        [229, 229, 16],
        [36, 114, 200],
        [188, 63, 188],
        [17, 168, 205],
        [229, 229, 229],
        [102, 102, 102],
        [241, 76, 76],
        [35, 209, 139],
        [245, 245, 67],
        [59, 142, 234],
        [214, 112, 214],
        [41, 184, 219],
        [255, 255, 255],
    ];
    if i < 16 {
        return BASE[i as usize];
    }
    if (16..232).contains(&i) {
        let n = i - 16;
        let r = n / 36;
        let g = (n % 36) / 6;
        let b = n % 6;
        let level = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
        return [level(r), level(g), level(b)];
    }
    let v = 8 + 10 * (i - 232);
    [v, v, v]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_background_and_merges_runs() {
        let mut parser = vt100::Parser::new(2, 8, 0);
        parser.process(b"\x1b[41;37mhi\x1b[0m");
        let runs = row_runs(parser.screen(), 0, 8);
        assert_eq!(runs[0].text, "hi");
        assert_eq!(runs[0].width, 2);
        assert_eq!(runs[0].bg, Some(idx(1)));
        assert_ne!(runs[1].bg, runs[0].bg);
    }

        fn feed(rows: u16, cols: u16, text: &str) -> vt100::Parser {
            let mut p = vt100::Parser::new(rows, cols, 0);
            p.process(text.as_bytes());
            p
        }

        fn cell_text(rows: &[super::ScreenRow], i: usize) -> String {
            match &rows[i] {
                super::ScreenRow::Runs(runs) => runs.iter().map(|r| r.text.as_str()).collect::<String>(),
                super::ScreenRow::Plain(t) => t.clone(),
            }
        }

        #[test]
        fn a_fresh_shell_prompt_sits_at_the_top_not_the_bottom() {
            // 回归：frame() 以前把不足一屏的内容底部对齐，刚开的 shell prompt 落到最后一行、
            // 上面二十几行空白；真终端里 shell 启动是贴顶的。
            let p = feed(30, 100, "\r\x1b[J\x1b[01;32m\u{279c}  \x1b[36m~\x1b[00m \x1b[K");
            let (lines, cursor, _, _) = frame(&p.screen(), 100, 30);
            assert_eq!(lines.len(), 30);
            assert!(cell_text(&lines, 0).contains('\u{279c}'), "prompt 该在第 0 行，实际 {lines:?}");
            assert_eq!(cursor[1], 0, "光标该跟 prompt 一起在顶部，实际 {cursor:?}");
            assert!(cell_text(&lines, 29).trim().is_empty(), "最后一行不该有东西");
        }

        #[test]
        fn long_output_still_keeps_the_tail_of_the_screen() {
            // 内容超过一屏时仍要贴底（看到最新输出），别把老内容留下。
            let mut text = String::new();
            for i in 0..60 {
                text.push_str(&format!("line {i}\r\n"));
            }
            let p = feed(20, 40, &text);
            let (lines, _, _, _) = frame(&p.screen(), 40, 20);
            let joined: Vec<String> = (0..lines.len()).map(|i| cell_text(&lines, i)).collect();
            let body = joined.join("\n");
            assert!(body.contains("line 59"), "该看到最新一行，实际 {joined:?}");
            assert!(!body.contains("line 0\n") && !body.ends_with("line 0"), "不该还留着最早那行");
            assert_eq!(lines.len(), 20, "帧高必须凑满，客户端才不用自己补行");
        }

        #[test]
        fn narrow_screen_wraps_instead_of_cutting() {
            // 窄屏幕拿到的是重排后的内容，宽度不许超过自己。
            let long = "x".repeat(120);
            let p = feed(10, 120, &format!("{long}\r\n"));
            let (lines, _, _, _) = frame(&p.screen(), 60, 10);
            let wide: Vec<usize> = lines
                .iter()
                .enumerate()
                .map(|(i, _)| (i, cell_text(&lines, i).chars().count()))
                .filter(|(_, w)| *w > 60)
                .map(|(i, _)| i)
                .collect();
            assert!(wide.is_empty(), "这些行超出目标宽度: {wide:?}");
        }
}

#[cfg(test)]
mod mouse_tests {
    use super::frame;
    #[test]
    fn frame_reports_mouse_mode_after_1000h() {
        let mut p = vt100::Parser::new(30, 100, 0);
        p.process(b"\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        let (_, _, _, mouse) = frame(p.screen(), 100, 30);
        assert!(mouse, "pane 开上报后 frame 必须带 mouse=true");
    }
}
