use crate::proto::Paint;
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
}
