use super::emulator::Emulator;
use alacritty_terminal::{
    Grid,
    grid::Dimensions,
    index::{Column, Line, Point as GridPoint},
    term::cell::{Cell, Flags, Hyperlink, LineLength},
};
use url::Url;

const MAX_WRAP_LINES: usize = 16;
const PREFIXES: [&str; 4] = ["https://", "http://", "mailto:", "www."];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalLink {
    pub start: GridPoint,
    pub end: GridPoint,
    pub uri: String,
    pub explicit: bool,
}

impl TerminalLink {
    pub fn contains(&self, point: GridPoint) -> bool {
        point >= self.start && point <= self.end
    }
}

/// Only allow external schemes that cannot execute local commands or read local files.
pub fn sanitize_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let parsed = Url::parse(trimmed).ok()?;
    match parsed.scheme() {
        "http" | "https" => {
            let host = parsed.host_str()?;
            if host.is_empty() {
                return None;
            }
            Some(trimmed.to_owned())
        }
        "mailto" => {
            let (user, domain) = parsed.path().split_once('@')?;
            if user.is_empty() || domain.is_empty() || !domain.contains('.') {
                return None;
            }
            Some(trimmed.to_owned())
        }
        _ => None,
    }
}

/// Insert zero-width break opportunities so long unbroken URLs wrap cleanly in narrow UI cards.
pub fn wrappable_uri(uri: &str) -> String {
    let mut out = String::with_capacity(uri.len() + uri.len() / 8);
    let mut run = 0usize;
    for ch in uri.chars() {
        out.push(ch);
        if matches!(ch, '/' | '?' | '&' | '=' | '#' | '-' | '_' | '.') {
            out.push('\u{200b}');
            run = 0;
        } else {
            run += 1;
            if run >= 24 {
                out.push('\u{200b}');
                run = 0;
            }
        }
    }
    out
}

fn cell_hyperlink(grid: &Grid<Cell>, point: GridPoint) -> Option<Hyperlink> {
    let flags = grid[point].flags;
    if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
        return None;
    }
    if flags.contains(Flags::WIDE_CHAR_SPACER) && point.column.0 > 0 {
        return grid[GridPoint::new(point.line, point.column - 1)].hyperlink();
    }
    grid[point].hyperlink()
}

fn prev_cell(grid: &Grid<Cell>, point: GridPoint, min_line: Line) -> Option<GridPoint> {
    let last_col = grid.last_column();
    if point.column.0 > 0 {
        let prev = GridPoint::new(point.line, point.column - 1);
        if grid[prev].flags.contains(Flags::WIDE_CHAR_SPACER) && prev.column.0 > 0 {
            return Some(GridPoint::new(prev.line, prev.column - 1));
        }
        return Some(prev);
    }
    if point.line <= min_line {
        return None;
    }
    let mut prev = GridPoint::new(point.line - 1i32, last_col);
    if grid[prev].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) && prev.column.0 > 0 {
        prev.column -= 1;
    }
    if grid[prev].flags.contains(Flags::WIDE_CHAR_SPACER) && prev.column.0 > 0 {
        prev.column -= 1;
    }
    Some(prev)
}

fn next_cell(grid: &Grid<Cell>, point: GridPoint, max_line: Line) -> Option<GridPoint> {
    let last_col = grid.last_column();
    let step = if grid[point].flags.contains(Flags::WIDE_CHAR) && point.column < last_col {
        2
    } else {
        1
    };
    let next_col = point.column.0 + step;
    if next_col <= last_col.0 {
        let next = GridPoint::new(point.line, Column(next_col));
        if !grid[next].flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
            return Some(next);
        }
    }
    if point.line >= max_line {
        return None;
    }
    Some(GridPoint::new(point.line + 1i32, Column(0)))
}

fn osc8_link_at(grid: &Grid<Cell>, point: GridPoint) -> Option<TerminalLink> {
    let target = cell_hyperlink(grid, point)?;
    let uri = sanitize_uri(target.uri())?;
    let min_line = (point.line - MAX_WRAP_LINES as i32).max(grid.topmost_line());
    let max_line = (point.line + MAX_WRAP_LINES as i32).min(grid.bottommost_line());
    let last_col = grid.last_column();

    let mut start = point;
    while let Some(prev) = prev_cell(grid, start, min_line) {
        if cell_hyperlink(grid, prev).as_ref() != Some(&target) {
            break;
        }
        start = prev;
    }
    let mut end = point;
    while let Some(next) = next_cell(grid, end, max_line) {
        if cell_hyperlink(grid, next).as_ref() != Some(&target) {
            break;
        }
        end = next;
    }
    if grid[start].flags.contains(Flags::WIDE_CHAR_SPACER) && start.column.0 > 0 {
        start.column -= 1;
    }
    if grid[end].flags.contains(Flags::WIDE_CHAR) && end.column < last_col {
        end.column += 1;
    }
    Some(TerminalLink {
        start,
        end,
        uri,
        explicit: true,
    })
}

fn is_url_stopper(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || matches!(
            ch,
            '<' | '>'
                | '"'
                | '`'
                | '\u{2500}'..='\u{259f}'
                | '\u{e0a0}'..='\u{e0b3}'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '「'
                | '」'
                | '『'
                | '』'
                | '，'
                | '。'
                | '；'
                | '：'
                | '！'
                | '？'
                | '、'
                | '“'
                | '”'
                | '‘'
                | '’'
        )
}

fn trim_url_candidate(mut candidate: &str) -> &str {
    loop {
        let before = candidate.len();
        candidate = candidate.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'', '"']);
        for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
            while candidate.ends_with(close) {
                let opens = candidate.chars().filter(|&c| c == open).count();
                let closes = candidate.chars().filter(|&c| c == close).count();
                if closes > opens {
                    candidate = &candidate[..candidate.len() - close.len_utf8()];
                } else {
                    break;
                }
            }
        }
        if candidate.len() == before {
            break;
        }
    }
    candidate
}

fn has_valid_prefix_boundary(text: &str, start: usize, prefix: &str) -> bool {
    let Some(prev) = text[..start].chars().next_back() else {
        return true;
    };
    if prefix == "www." {
        !prev.is_ascii_alphanumeric() && !matches!(prev, '.' | '-' | '_' | '/' | '@')
    } else {
        !prev.is_ascii_alphanumeric()
    }
}

fn find_url_at_byte(text: &str, target_byte: usize) -> Option<(usize, usize, String)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &text[i..];
        let matched_prefix = PREFIXES.iter().copied().find(|prefix| {
            rest.len() > prefix.len()
                && rest.is_char_boundary(prefix.len())
                && rest[..prefix.len()].eq_ignore_ascii_case(prefix)
                && has_valid_prefix_boundary(text, i, prefix)
        });
        if let Some(prefix) = matched_prefix {
            let start_body = i + prefix.len();
            let mut end = start_body;
            for (offset, ch) in text[start_body..].char_indices() {
                if is_url_stopper(ch) {
                    end = start_body + offset;
                    break;
                }
                end = start_body + offset + ch.len_utf8();
            }
            let trimmed = trim_url_candidate(&text[i..end]);
            let match_end = i + trimmed.len();
            if target_byte >= i && target_byte < match_end {
                let normalized = if prefix == "www." {
                    let after_www = &trimmed[prefix.len()..];
                    let host = after_www.split(['/', '?', '#', ':']).next().unwrap_or("");
                    if !host.contains('.') || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
                        i = match_end.max(i + 1);
                        continue;
                    }
                    format!("https://{trimmed}")
                } else {
                    trimmed.to_owned()
                };
                if let Some(uri) = sanitize_uri(&normalized) {
                    return Some((i, match_end, uri));
                }
            }
            i = match_end.max(i + 1);
            continue;
        }
        let ch = rest.chars().next()?;
        i += ch.len_utf8();
    }
    None
}

fn breaks_token(cell: &Cell) -> bool {
    !cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
        && (cell.flags.contains(Flags::HIDDEN) || is_url_stopper(cell.c))
}

// Programs that draw each row separately lose WRAPLINE. Only skip padding
// at a likely wrap. Return the end (exclusive) and start columns at the seam.
fn row_join(grid: &Grid<Cell>, line: Line) -> Option<(usize, usize)> {
    let upper = &grid[line];
    let lower = &grid[line + 1i32];
    if upper[grid.last_column()].flags.contains(Flags::WRAPLINE) {
        return Some((grid.columns(), 0));
    }

    let end = upper.line_length().0;
    let last = &upper[Column(end.checked_sub(1)?)];
    let start = lower[..].iter().position(|cell| cell.c != ' ')?;
    let tail = &lower[Column(start)..];
    let first = &tail[0];
    if breaks_token(last) || breaks_token(first)
        || last.hyperlink().is_some() || first.hyperlink().is_some()
    {
        return None;
    }

    let word = &tail[..tail.iter().position(breaks_token).unwrap_or(tail.len())];
    let another_link = PREFIXES.iter().any(|prefix| {
        word.windows(prefix.len()).any(|cells| {
            cells.iter().zip(prefix.chars()).all(|(cell, ch)| cell.c.eq_ignore_ascii_case(&ch))
        })
    });
    if another_link || word.iter().any(|cell| cell.c == '@')
        || matches!(last.c, ',' | ';' | '!' | ')' | ']' | '}')
        || matches!(word.last()?.c, '$' | '%' | '#' | ':')
        || matches!(first.c, '$' | '|')
    {
        return None;
    }

    // A full row can break inside any token. Away from the right margin
    // require a path, query or fragment rather than joining ordinary words.
    let near_margin = grid.columns() - end <= 2;
    let url_syntax = word.iter().any(|cell| matches!(cell.c, '/' | '?' | '&' | '=' | '#'));
    let more_words = tail[word.len()..].iter().any(|cell| !cell.c.is_whitespace());
    let open_segment = matches!(last.c, '/' | '?' | '&' | '=' | '%' | '-' | '_');
    if (!near_margin && last.c == '.') || (more_words && !url_syntax) {
        return None;
    }
    if !near_margin && !open_segment && !url_syntax {
        return None;
    }
    Some((end, start))
}

impl Emulator {
    /// Detect an explicit OSC 8 hyperlink or plain-text URL at viewport `(row, col_x)`.
    pub fn link_at(&self, row: usize, col_x: f32) -> Option<TerminalLink> {
        let grid = self.term.grid();
        if row >= self.term.screen_lines()
            || col_x < 0.
            || col_x >= grid.columns() as f32
        {
            return None;
        }
        let col = col_x.floor() as usize;
        let line = self.view_line(row);
        let mut point = GridPoint::new(line, Column(col));
        let flags = grid[point].flags;
        if flags.contains(Flags::LEADING_WIDE_CHAR_SPACER) {
            return None;
        }
        if flags.contains(Flags::WIDE_CHAR_SPACER) && point.column.0 > 0 {
            point.column -= 1;
        }

        if let Some(link) = osc8_link_at(grid, point) {
            return Some(link);
        }

        let last_col = grid.last_column();
        if is_url_stopper(grid[point].c) || flags.contains(Flags::HIDDEN) {
            return None;
        }
        // Bound the work in cells rather than rows so long tokens still work
        // in narrow phone terminals. Only follow the token under the pointer.
        let cols = grid.columns();
        let max_rows = (16 * 1024 / cols).max(1);
        let mut rows = vec![(line, 0..cols)];
        let mut top = line;
        while top > grid.topmost_line() && rows.len() < max_rows {
            let Some((end, start)) = row_join(grid, top - 1i32) else { break };
            let row = &mut rows.last_mut()?.1;
            let to = if top == line { point.column.0 } else { row.end };
            if start > to || grid[top][Column(start)..Column(to)].iter().any(breaks_token) {
                break;
            }
            row.start = start;
            top -= 1;
            rows.push((top, 0..end));
        }
        rows.reverse();
        let mut bottom = line;
        while bottom < grid.bottommost_line() && rows.len() < max_rows {
            let Some((end, start)) = row_join(grid, bottom) else { break };
            let row = &mut rows.last_mut()?.1;
            let from = if bottom == line { point.column.0 } else { row.start };
            if end <= from || grid[bottom][Column(from)..Column(end)].iter().any(breaks_token) {
                break;
            }
            row.end = end;
            bottom += 1;
            rows.push((bottom, start..cols));
        }

        let mut text = String::new();
        let mut cells: Vec<(usize, usize, GridPoint, bool)> = Vec::new();
        let mut target_byte = None;
        for (line, columns) in rows {
            for c in columns {
                let p = GridPoint::new(line, Column(c));
                let cell = &grid[p];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let byte_start = text.len();
                if cell.flags.contains(Flags::HIDDEN) {
                    text.push(' ');
                } else {
                    text.push(if cell.c == '\t' { ' ' } else { cell.c });
                    if let Some(marks) = cell.zerowidth() {
                        text.extend(marks);
                    }
                }
                let byte_end = text.len();
                if p == point {
                    target_byte = Some(byte_start);
                }
                cells.push((byte_start, byte_end, p, cell.flags.contains(Flags::WIDE_CHAR)));
            }
        }
        let target_byte = target_byte?;
        let (match_start, match_end, uri) = find_url_at_byte(&text, target_byte)?;
        let first = cells.iter().find(|(_, end, _, _)| *end > match_start)?;
        let last = cells.iter().rev().find(|(start, _, _, _)| *start < match_end)?;
        let mut end = last.2;
        if last.3 && end.column < last_col {
            end.column += 1;
        }
        Some(TerminalLink {
            start: first.2,
            end,
            uri,
            explicit: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::terminal::emulator::GridSize;

    fn term(rows: u16, cols: u16, data: &[u8]) -> Emulator {
        let mut em = Emulator::new(GridSize { rows, cols });
        em.process(data);
        em
    }

    #[test]
    fn detects_plain_urls_with_punctuation_brackets_and_cjk_neighbors() {
        let em = term(
            4,
            80,
            "See (https://en.wikipedia.org/wiki/Rust_(programming_language)).\r\n\
             打开https://example.com/a?x=1&y=2，然后继续\r\n\
             │https://localhost:8080/health│ mailto:dev@example.com; www.rust-lang.org!"
                .as_bytes(),
        );
        let wiki = em.link_at(0, 12.).unwrap();
        assert_eq!(
            wiki.uri,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert!(!wiki.explicit);
        assert_eq!(wiki.start, GridPoint::new(Line(0), Column(5)));
        assert_eq!(wiki.end, GridPoint::new(Line(0), Column(61)));
        assert!(em.link_at(0, 4.).is_none());
        assert!(em.link_at(0, 62.).is_none());

        let cjk = em.link_at(1, 10.).unwrap();
        assert_eq!(cjk.uri, "https://example.com/a?x=1&y=2");
        assert_eq!(cjk.start, GridPoint::new(Line(1), Column(4)));

        let box_url = em.link_at(2, 5.).unwrap();
        assert_eq!(box_url.uri, "https://localhost:8080/health");
        assert_eq!(box_url.start, GridPoint::new(Line(2), Column(1)));
        assert_eq!(box_url.end, GridPoint::new(Line(2), Column(29)));

        let mail = em.link_at(2, 35.).unwrap();
        assert_eq!(mail.uri, "mailto:dev@example.com");

        let www = em.link_at(2, 60.).unwrap();
        assert_eq!(www.uri, "https://www.rust-lang.org");
    }

    #[test]
    fn detects_soft_wrapped_urls_across_multiple_rows() {
        let em = term(
            4,
            20,
            b"go https://example.com/very/long/path?token=123456 done",
        );
        let on_first_row = em.link_at(0, 10.).unwrap();
        let on_second_row = em.link_at(1, 5.).unwrap();
        let on_third_row = em.link_at(2, 3.).unwrap();
        assert_eq!(on_first_row, on_second_row);
        assert_eq!(on_second_row, on_third_row);
        assert_eq!(
            on_first_row.uri,
            "https://example.com/very/long/path?token=123456"
        );
        assert_eq!(on_first_row.start, GridPoint::new(Line(0), Column(3)));
        assert_eq!(on_first_row.end, GridPoint::new(Line(2), Column(9)));
        assert!(em.link_at(2, 12.).is_none());
    }

    #[test]
    fn joins_redrawn_rows_and_indented_query_continuations_from_either_side() {
        let em = term(5, 30, b"go https://example.com/abcdefg\r\n  hijk?token=\r\n  1234&lang=en. done\r\n$ echo");
        let link = em.link_at(0, 4.).unwrap();
        assert_eq!(link.uri, "https://example.com/abcdefghijk?token=1234&lang=en");
        assert_eq!(link.start, GridPoint::new(Line(0), Column(3)));
        assert_eq!(link.end, GridPoint::new(Line(2), Column(13)));
        assert_eq!(em.link_at(1, 7.).as_ref(), Some(&link));
        assert_eq!(em.link_at(2, 2.).as_ref(), Some(&link));
        for (row, col) in [(1, 0.), (1, 23.), (2, 1.), (2, 14.), (2, 16.), (3, 1.)] {
            assert!(em.link_at(row, col).is_none());
        }
    }

    #[test]
    fn follows_long_soft_wraps_in_history_and_wide_characters_at_the_margin() {
        let uri = format!("https://example.org/{}", "ab".repeat(120));
        let em = term(4, 10, uri.as_bytes());
        assert_eq!(em.link_at(3, 2.).unwrap().uri, uri);
        let em = term(4, 12, "https://ab/中文test".as_bytes());
        for (row, col) in [(0, 1.), (1, 1.), (1, 5.)] {
            assert_eq!(em.link_at(row, col).unwrap().uri, "https://ab/中文test");
        }
    }

    #[test]
    fn hard_breaks_separate_prompts_prose_and_independent_links() {
        for next in ["$ ls", "user@host:~$ ls", "Next line", "https://other.org", "www.other.org", "", "@other.org"] {
            let em = term(4, 20, format!("https://example.org/\r\n{next}").as_bytes());
            assert_eq!(em.link_at(0, 5.).unwrap().uri, "https://example.org/", "{next}");
        }
        let em = term(4, 80, b"https://example.org\r\nDone\r\nhttps://other.org/path");
        assert_eq!(em.link_at(0, 1.).unwrap().uri, "https://example.org");
        assert!(em.link_at(1, 1.).is_none());
        assert_eq!(em.link_at(2, 1.).unwrap().uri, "https://other.org/path");
    }

    #[test]
    fn detects_osc8_hyperlinks_including_wide_labels_and_rejects_unsafe_schemes() {
        let em = term(
            3,
            30,
            "A \x1b]8;;https://paxri.dev/docs\x1b\\打开文档\x1b]8;;\x1b\\ B\r\n\
             \x1b]8;;file:///etc/passwd\x1b\\secret\x1b]8;;\x1b\\ \
             \x1b]8;;javascript:alert(1)\x1b\\xss\x1b]8;;\x1b\\"
                .as_bytes(),
        );
        let link = em.link_at(0, 3.).unwrap();
        assert!(link.explicit);
        assert_eq!(link.uri, "https://paxri.dev/docs");
        assert_eq!(link.start, GridPoint::new(Line(0), Column(2)));
        assert_eq!(link.end, GridPoint::new(Line(0), Column(9)));
        assert_eq!(em.link_at(0, 9.), Some(link));
        assert!(em.link_at(0, 1.).is_none());
        assert!(em.link_at(0, 10.).is_none());

        assert!(em.link_at(1, 2.).is_none());
        assert!(em.link_at(1, 9.).is_none());
    }

    #[test]
    fn rejects_invalid_or_unsafe_uris_and_inserts_wrap_breaks() {
        assert!(sanitize_uri("file:///tmp/a").is_none());
        assert!(sanitize_uri("javascript:void(0)").is_none());
        assert!(sanitize_uri("mailto:not-an-email").is_none());
        assert_eq!(
            sanitize_uri("https://example.com/a").as_deref(),
            Some("https://example.com/a")
        );
        let wrapped = wrappable_uri("https://example.com/a/b?c=1&d=2");
        assert!(wrapped.contains('\u{200b}'));
        assert_eq!(wrapped.replace('\u{200b}', ""), "https://example.com/a/b?c=1&d=2");
    }
}
