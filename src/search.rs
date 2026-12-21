//! Search across every agent's scrollback.
//!
//! Rows that the terminal soft-wrapped are joined back into one logical line,
//! so a match that wrapped on screen is still found. One hit per matching
//! line, newest first. A query with no capitals ignores case; any capital
//! makes it exact ("smart case").

use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line, Point};
use alacritty_terminal::term::Term;
use alacritty_terminal::term::cell::{Flags, LineLength};

/// Most hits kept per agent, so one chatty pane can't drown the rest.
pub const PER_AGENT: usize = 200;

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub agent: u32,
    /// First and last cell of the match, in grid coordinates at search time.
    pub start: Point,
    pub end: Point,
    /// The whole logical line, and where in it (in chars) the match is.
    pub text: String,
    pub at: usize,
    pub len: usize,
    /// Lines between the match and the bottom of the screen.
    pub from_bottom: usize,
    /// Scrollback size at search time, to correct for output since.
    pub history: usize,
}

/// Smart case: does this query want an exact-case match?
fn exact(query: &str) -> bool {
    query.chars().any(char::is_uppercase)
}

fn fold(c: char, exact: bool) -> char {
    if exact {
        c
    } else if c.is_ascii() {
        c.to_ascii_lowercase()
    } else {
        c.to_lowercase().next().unwrap_or(c)
    }
}

/// Where the already folded `needle` first occurs in the already folded
/// `hay`: the fast path for scanning the whole scrollback.
fn find_folded(hay: &[char], needle: &[char]) -> Option<usize> {
    let (&first, rest) = needle.split_first()?;
    if needle.len() > hay.len() {
        return None;
    }
    (0..=hay.len() - needle.len()).find(|&i| hay[i] == first && hay[i + 1..i + needle.len()] == *rest)
}

/// One logical line: its characters and the cell each one sits in.
struct Logical {
    chars: Vec<char>,
    points: Vec<Point>,
}

impl Logical {
    fn text(&self) -> String {
        let mut text: String = self.chars.iter().collect();
        text.truncate(text.trim_end().len());
        text
    }
}

/// Walk back over soft wraps to the start of this logical line.
fn first_row<T>(term: &Term<T>, last: i32) -> i32 {
    let grid = term.grid();
    let top = -(grid.history_size() as i32);
    let cols = grid.columns();
    let mut first = last;
    while first > top && grid[Line(first - 1)][Column(cols - 1)].flags.contains(Flags::WRAPLINE) {
        first -= 1;
    }
    first
}

/// Search, links and read all see one character per non-spacer cell.
/// Padding at the end can be skipped unless it might be part of a match.
fn cells<T>(term: &Term<T>, first: i32, last: i32, padding: bool) -> impl Iterator<Item = (char, Point)> {
    let grid = term.grid();
    (first..=last).flat_map(move |row| {
        let r = &grid[Line(row)];
        let len = if padding || row < last { grid.columns() } else { r.line_length().0 };
        r[..Column(len)].iter().enumerate().filter_map(move |(col, cell)| {
            if cell.flags.intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER) {
                return None;
            }
            let ch = if cell.c == '\0' || cell.c == '\t' { ' ' } else { cell.c };
            Some((ch, Point::new(Line(row), Column(col))))
        })
    })
}

fn logical_ending_at<T>(term: &Term<T>, last: i32) -> Logical {
    let first = first_row(term, last);
    let (chars, points) = cells(term, first, last, true).unzip();
    Logical { chars, points }
}

/// A Ctrl+click follows an OSC 8 target in preference to its visible label.
/// For plain text, find the URL across soft wraps using the same cell mapping
/// as scrollback search. Never pass other URI schemes to the desktop opener.
pub fn link_at<T>(term: &Term<T>, mut p: Point) -> Option<String> {
    let grid = term.grid();
    if p.line < grid.topmost_line() || p.line > grid.bottommost_line() || p.column >= grid.columns() {
        return None;
    }
    if grid[p].flags.contains(Flags::WIDE_CHAR_SPACER) && p.column.0 > 0 {
        p.column.0 -= 1;
    }
    if grid[p].flags.contains(Flags::HIDDEN) {
        return None;
    }
    if let Some(link) = grid[p].hyperlink() {
        return web_url(link.uri()).then(|| link.uri().to_owned());
    }

    let line = logical_ending_at(term, term.line_search_right(p).line.0);
    let at = line.points.iter().position(|&point| point == p)?;
    let boundary = |c: &char| c.is_whitespace() || matches!(c, '<' | '>' | '"' | '`' | '│');
    let left = line.chars[..at].iter().rposition(boundary).map_or(0, |i| i + 1);
    let right = line.chars[at..].iter().position(boundary).map_or(line.chars.len(), |i| at + i);
    let word: String = line.chars[left..right].iter().collect();
    // In raw Markdown the label may share the word with the destination.
    // Leave a ]( inside the URL itself alone.
    let target = match word.split_once("](") {
        Some((label, dest)) if !label.contains("://") => dest,
        _ => word.as_str(),
    };
    let target = target.trim_start_matches(['(', '[', '{', '\'']);
    let first = right - target.chars().count();
    // Drop surrounding punctuation, keeping balanced parentheses and IPv6 hosts.
    let mut url = target.trim_end_matches(['.', ',', ';', ':', '!', '?', '\'']);
    for (open, close) in [('(', ')'), ('[', ']'), ('{', '}')] {
        if url.ends_with(close) && url.matches(close).count() > url.matches(open).count() {
            url = &url[..url.len() - 1];
        }
    }
    let end = first + url.chars().count();
    if !(first..end).contains(&at) || line.points[first..end].iter().any(|&p| grid[p].flags.contains(Flags::HIDDEN)) {
        return None;
    }
    // The search index has one base character per cell. Read the actual
    // target from those cells so combining marks survive unchanged.
    let url = term.bounds_to_string(line.points[first], line.points[end - 1]);
    web_url(&url).then_some(url)
}

fn web_url(url: &str) -> bool {
    let Some((scheme, rest)) = url.split_once("://") else { return false };
    (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        && !rest.is_empty() && !rest.starts_with(['/', '?', '#'])
        && url.len() <= 8192
        && !url.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '\\' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
}

/// The last `n` logical lines of a terminal (scrollback and screen), oldest
/// first, without the blank rows below the last output.
pub fn tail<T>(term: &Term<T>, n: usize) -> Vec<String> {
    let grid = term.grid();
    let top = -(grid.history_size() as i32);
    let mut last = grid.screen_lines() as i32 - 1;
    let mut out = Vec::new();
    while last >= top && out.len() < n {
        let first = first_row(term, last);
        // read only needs the text. Avoid allocating a map of every cell
        // and an intermediate character buffer while holding the pane lock.
        let mut text = String::with_capacity(grid.columns());
        text.extend(cells(term, first, last, false).map(|(ch, _)| ch));
        text.truncate(text.trim_end().len());
        if !(out.is_empty() && text.is_empty()) {
            out.push(text);
        }
        last = first - 1;
    }
    out.reverse();
    out
}

/// Every matching line in one terminal, newest first, at most `limit`.
pub fn search_term<T>(term: &Term<T>, agent: u32, query: &str, limit: usize) -> Vec<Hit> {
    if query.trim().is_empty() {
        return Vec::new();
    }
    let exact = exact(query);
    let needle: Vec<char> = query.chars().map(|c| fold(c, exact)).collect();
    // Only a final space can match the blank cells past line_length.
    let padding = query.ends_with(' ');
    let grid = term.grid();
    let history = grid.history_size();
    let bottom = grid.screen_lines() as i32 - 1;
    let top = -(history as i32);
    let cols = grid.columns();
    let mut hits = Vec::new();
    // Most lines don't match: check each one with a reused buffer of folded
    // chars, and build the full line (text and cell positions) only for hits.
    let mut hay: Vec<char> = Vec::with_capacity(cols);
    // Walk up one logical line at a time, from the bottom of the screen.
    let mut last = bottom;
    while last >= top && hits.len() < limit {
        let first = first_row(term, last);
        hay.clear();
        hay.extend(cells(term, first, last, padding).map(|(ch, _)| fold(ch, exact)));
        if let Some(at) = find_folded(&hay, &needle) {
            // The folded match already gives the character offsets. Map
            // just its endpoints back to cells while collecting the text.
            let (mut start, mut end) = (Point::default(), Point::default());
            let mut text = String::with_capacity(hay.len());
            for (i, (ch, point)) in cells(term, first, last, padding).enumerate() {
                if i == at { start = point; }
                if i == at + needle.len() - 1 { end = point; }
                text.push(ch);
            }
            text.truncate(text.trim_end().len());
            hits.push(Hit {
                agent,
                start,
                end,
                text,
                at,
                len: needle.len(),
                from_bottom: (bottom - end.line.0) as usize,
                history,
            });
        }
        last = first - 1;
    }
    hits
}

/// Where `hit` is now. Output since the search pushes lines up into the
/// scrollback; when the scrollback is full the oldest fall off instead, so
/// check the text and look for the same line nearby if it moved. `None` when
/// it's gone.
pub fn relocate<T>(term: &Term<T>, hit: &Hit, query: &str) -> Option<Hit> {
    let grid = term.grid();
    let history = grid.history_size();
    let shift = history as i32 - hit.history as i32;
    let moved = |p: Point| Point::new(Line(p.line.0 - shift), p.column);
    let guess = Hit { start: moved(hit.start), end: moved(hit.end), history, ..hit.clone() };
    let top = -(history as i32);
    let bottom = grid.screen_lines() as i32 - 1;
    // The scrollback can shrink too (cleared, or reflowed by a resize), which
    // moves the guess down, possibly past the last line.
    if guess.start.line.0 >= top && guess.end.line.0 <= bottom {
        let line = logical_ending_at(term, guess.end.line.0);
        if line.text() == hit.text && line.points.get(hit.at) == Some(&guess.start) {
            return Some(Hit { from_bottom: (bottom - guess.end.line.0) as usize, ..guess });
        }
    }
    search_term(term, hit.agent, query, usize::MAX)
        .into_iter()
        .filter(|h| h.text == hit.text)
        .min_by_key(|h| (h.start.line.0 - guess.start.line.0).abs())
}

/// The display offset that shows `line`: none when it's on the live screen,
/// otherwise enough to put it about a third of the way down.
pub fn offset_for(line: i32, screen_lines: usize, history: usize) -> usize {
    if line >= 0 {
        return 0;
    }
    let want = screen_lines as i32 / 3 - line;
    want.clamp(0, history as i32) as usize
}

/// A slice of `text` of at most `width` chars that shows the match, and the
/// match's position within it.
pub fn snippet(text: &str, at: usize, len: usize, width: usize) -> (String, usize) {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= width {
        return (text.to_string(), at);
    }
    // Some context before the match, but never cut the match itself.
    let lead = (width.saturating_sub(len) / 3).min(at);
    let start = (at - lead).min(chars.len().saturating_sub(width));
    let shown: String = chars[start..(start + width).min(chars.len())].iter().collect();
    (shown, at - start)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alacritty_terminal::event::VoidListener;
    use alacritty_terminal::term::Config;
    use alacritty_terminal::vte::ansi::Processor;

    struct Size(usize, usize);
    impl Dimensions for Size {
        fn total_lines(&self) -> usize {
            self.1
        }
        fn screen_lines(&self) -> usize {
            self.1
        }
        fn columns(&self) -> usize {
            self.0
        }
    }

    fn term(cols: usize, lines: usize, output: &str) -> Term<VoidListener> {
        let mut t = Term::new(Config { scrolling_history: 1000, ..Config::default() }, &Size(cols, lines), VoidListener);
        feed(&mut t, output);
        t
    }
    fn feed(t: &mut Term<VoidListener>, output: &str) {
        let mut p: Processor = Processor::new();
        p.advance(t, output.replace('\n', "\r\n").as_bytes());
    }

    #[test]
    fn links_follow_soft_wraps_and_respect_cell_boundaries() {
        let t = term(14, 8, "猫 (https://example.com/a(b)).\nhttp://[::1]:80\n");
        let at = |row, col| link_at(&t, Point::new(Line(row), Column(col)));
        assert_eq!(at(0, 4).as_deref(), Some("https://example.com/a(b)"));
        assert_eq!(at(1, 3), at(0, 4));
        assert!(at(0, 3).is_none());
        assert!(at(2, 0).is_none());
        assert_eq!(at(3, 2).as_deref(), Some("http://[::1]:80"));
    }

    #[test]
    fn plain_links_keep_internal_apostrophes() {
        let url = "https://example.com/O'Reilly";
        for text in [url.to_owned(), format!("'{url}'.")] {
            let t = term(50, 4, &text);
            let start = text.find(url).unwrap();
            for col in start..start + url.len() {
                assert_eq!(link_at(&t, Point::new(Line(0), Column(col))).as_deref(), Some(url), "{text} at {col}");
            }
        }
    }

    #[test]
    fn markdown_links_exclude_the_label_and_outer_parentheses() {
        for (label, url) in [("Docs", "https://example.com/docs"), ("Read more", "http://example.com/a(b)")] {
            let text = format!("[{label}]({url})");
            let t = term(50, 4, &text);
            let start = text.find(url).unwrap();
            for col in 0..text.len() {
                let expected = (start..start + url.len()).contains(&col).then_some(url);
                assert_eq!(link_at(&t, Point::new(Line(0), Column(col))).as_deref(), expected, "{text} at {col}");
            }
        }
    }

    #[test]
    fn plain_links_keep_combining_marks_across_soft_wraps() {
        let url = "https://example.com/cafe\u{301}";
        let t = term(15, 4, url);
        for p in [Point::new(Line(0), Column(4)), Point::new(Line(1), Column(8))] {
            assert_eq!(link_at(&t, p).as_deref(), Some(url));
        }
        let t = term(50, 4, "https://example.com/cafe\u{301}/menu");
        assert_eq!(link_at(&t, Point::new(Line(0), Column(28))).as_deref(), Some("https://example.com/cafe\u{301}/menu"));
    }

    #[test]
    fn only_web_targets_are_offered_even_when_an_osc8_label_looks_like_a_url() {
        for url in ["file:///tmp/a", "javascript:alert(1)", "https://", "https://foo bar", "https://host/\u{202e}abc"] {
            assert!(!web_url(url));
        }
        let t = term(50, 4, "\x1b]8;;file:///tmp/test\x07https://example.com\x1b]8;;\x07");
        assert!(link_at(&t, Point::new(Line(0), Column(7))).is_none());
    }

    #[test]
    fn tail_reads_back_through_scrollback() {
        let out: String = (1..=30).map(|i| format!("line {i}\n")).collect();
        let t = term(20, 5, &out);
        assert_eq!(tail(&t, 3), ["line 28", "line 29", "line 30"], "blank rows below the output are skipped");
        assert_eq!(tail(&t, 100).len(), 30);
        let t = term(10, 5, "0123456789abcdef\nend\n");
        assert_eq!(tail(&t, 2), ["0123456789abcdef", "end"], "wrapped rows come back as one line");
    }
    fn texts(hits: &[Hit]) -> Vec<&str> {
        hits.iter().map(|h| h.text.as_str()).collect()
    }

    #[test]
    fn read_and_search_agree_on_wrapped_wide_text_and_padding() {
        // One cell left before the wide character: a spacer, then a wrap.
        let t = term(6, 6, "12345猫Éa\n\nfooXfoo\n");
        assert_eq!(tail(&t, 3), ["12345猫Éa", "", "fooXfoo"]);
        let h = &search_term(&t, 1, "5猫éa  ", 1)[0];
        assert_eq!((h.text.as_str(), h.at, h.len), ("12345猫Éa", 4, 6));
        assert_eq!(h.start, Point::new(Line(0), Column(4)));
        assert_eq!(h.end, Point::new(Line(1), Column(5)));
        assert!(search_term(&t, 1, "5猫éa   ", 1).is_empty());
        assert_eq!(search_term(&t, 1, "foo ", 1)[0].at, 4, "the first foo lacks a space");
    }

    #[test]
    fn finds_lines_newest_first() {
        let t = term(40, 5, "error one\nfine\nERROR two\nok\nerror three\n");
        assert_eq!(texts(&search_term(&t, 1, "error", 10)), ["error three", "ERROR two", "error one"]);
    }

    #[test]
    fn smart_case() {
        let t = term(40, 5, "Error a\nerror b\n");
        assert_eq!(search_term(&t, 1, "error", 10).len(), 2);
        assert_eq!(texts(&search_term(&t, 1, "Error", 10)), ["Error a"]);
    }

    #[test]
    fn searches_the_scrollback_too() {
        let out: String = (0..300).map(|i| format!("line {i}\n")).collect();
        let t = term(20, 10, &out);
        assert!(t.grid().history_size() > 200);
        let h = &search_term(&t, 1, "line 7", 100);
        // "line 7", "line 70".."line 79" — newest first.
        assert_eq!(h.first().unwrap().text, "line 79");
        assert_eq!(h.last().unwrap().text, "line 7");
        assert!(h.last().unwrap().start.line.0 < 0, "found above the screen");
        assert_eq!(h.len(), 11);
    }

    #[test]
    fn one_hit_per_line_and_the_limit() {
        let t = term(40, 5, "aa aa aa\naa\naa\n");
        let h = search_term(&t, 1, "aa", 10);
        assert_eq!(h.len(), 3);
        assert_eq!(search_term(&t, 1, "aa", 2).len(), 2);
        assert!(search_term(&t, 1, "  ", 10).is_empty(), "blank queries find nothing");
        assert!(search_term(&t, 1, "", 10).is_empty());
    }

    #[test]
    fn matches_across_a_soft_wrap() {
        // 10 columns: "0123456789abcdef" wraps after the 9.
        let t = term(10, 5, "0123456789abcdef\n");
        let h = search_term(&t, 1, "89ab", 10);
        assert_eq!(h.len(), 1);
        assert_eq!(h[0].text, "0123456789abcdef");
        assert_eq!((h[0].start.line.0, h[0].start.column.0), (0, 8));
        assert_eq!((h[0].end.line.0, h[0].end.column.0), (1, 1));
        assert_eq!(h[0].at, 8);
    }

    #[test]
    fn positions_with_wide_characters() {
        let t = term(20, 3, "日本 error\n");
        let h = search_term(&t, 1, "error", 10);
        assert_eq!(h[0].at, 3, "chars, not cells");
        assert_eq!(h[0].start.column.0, 5, "cells: each wide char takes two");
    }

    #[test]
    fn a_query_ending_in_a_blank_still_matches_at_the_end_of_a_line() {
        let t = term(20, 5, "an error\nerrors here\n");
        let hits = search_term(&t, 1, "error ", 10);
        assert_eq!(hits.iter().map(|h| h.text.as_str()).collect::<Vec<_>>(), ["an error"]);
        assert_eq!(search_term(&t, 1, "ERROR", 10), vec![], "a capital means exact case");
        assert_eq!(search_term(&t, 1, "Error", 10).len(), 0);
        assert_eq!(search_term(&t, 1, "errors", 10)[0].text, "errors here");
    }

    #[test]
    fn relocate_after_the_scrollback_was_cleared() {
        let out: String = (0..50).map(|i| format!("x{i}\n")).collect();
        let mut t = term(20, 5, &out);
        let hit = search_term(&t, 1, "x40", 10).remove(0);
        assert!(hit.start.line.0 < 0, "found in the scrollback");
        feed(&mut t, "\x1b[3J");
        assert_eq!(t.grid().history_size(), 0);
        // Must not read past the screen; it's gone, so nothing to jump to.
        assert_eq!(relocate(&t, &hit, "x40"), None);
    }

    #[test]
    fn relocate_follows_new_output() {
        let mut t = term(20, 5, "target here\n");
        let hit = search_term(&t, 1, "target", 10).remove(0);
        let out: String = (0..50).map(|i| format!("more {i}\n")).collect();
        feed(&mut t, &out);
        let now = relocate(&t, &hit, "target").unwrap();
        assert_eq!(now.text, "target here");
        assert!(now.start.line.0 < hit.start.line.0, "it moved up into the scrollback");
        let line = logical_ending_at(&t, now.end.line.0);
        assert_eq!(line.text(), "target here");
    }

    #[test]
    fn relocate_when_the_scrollback_is_full() {
        let mut t = Term::new(Config { scrolling_history: 20, ..Config::default() }, &Size(20, 5), VoidListener);
        let out: String = (0..40).map(|i| format!("x{i}\n")).collect();
        feed(&mut t, &out);
        feed(&mut t, "needle\n");
        let hit = search_term(&t, 1, "needle", 10).remove(0);
        // History is full now, so the size stays put while lines move.
        feed(&mut t, "a\nb\nc\n");
        let now = relocate(&t, &hit, "needle").unwrap();
        let line = logical_ending_at(&t, now.end.line.0);
        assert_eq!(line.text(), "needle");
        // Pushed out entirely: gone.
        let out: String = (0..60).map(|i| format!("y{i}\n")).collect();
        feed(&mut t, &out);
        assert_eq!(relocate(&t, &hit, "needle"), None);
    }

    #[test]
    fn scroll_offset_puts_the_line_in_view() {
        assert_eq!(offset_for(5, 30, 1000), 0, "on the live screen: no scrolling");
        assert_eq!(offset_for(0, 30, 1000), 0);
        assert_eq!(offset_for(-1, 30, 1000), 11);
        assert_eq!(offset_for(-100, 30, 1000), 110);
        assert_eq!(offset_for(-1000, 30, 1000), 1000, "never past the top");
    }

    #[test]
    fn snippets_keep_the_match_in_view() {
        assert_eq!(snippet("short line", 6, 4, 40), ("short line".into(), 6));
        let long = format!("{}MATCH{}", "a".repeat(100), "b".repeat(100));
        let (s, at) = snippet(&long, 100, 5, 30);
        assert_eq!(s.chars().count(), 30);
        assert_eq!(&s[at..at + 5], "MATCH");
        // Near the end: the window slides back instead of running short.
        let (s, at) = snippet(&format!("{}END", "a".repeat(100)), 100, 3, 20);
        assert_eq!((s.chars().count(), &s[at..]), (20, "END"));
    }
}
