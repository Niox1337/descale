//! Shared helpers for terminal output.

use std::fmt::Write as _;
use std::io::{self, Write as _};
use std::path::Path;

use anstyle::{AnsiColor, Style};

use crate::error::Error;

/// Writes `text` to standard output, removing colors when it is not a terminal.
/// A closed pipe ends the output quietly.
pub fn print(text: &str) -> Result<(), Error> {
    let mut stdout = anstream::stdout().lock();
    match stdout
        .write_all(text.as_bytes())
        .and_then(|()| stdout.flush())
    {
        Err(source) if source.kind() != io::ErrorKind::BrokenPipe => Err(Error::Io {
            context: "failed to write to standard output".to_owned(),
            source,
        }),
        _ => Ok(()),
    }
}

/// Formats a byte count with decimal units.
pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["kB", "MB", "GB", "TB", "PB"];
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64 / 1000.0;
    let mut unit = 0;
    while value >= 999.95 && unit + 1 < UNITS.len() {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// Writes a table whose columns are each preceded by two spaces. The header decides the
/// number of columns. Missing cells are empty, extra cells are left out, and columns without
/// an alignment are aligned left.
pub fn table<R: AsRef<[String]>>(
    out: &mut String,
    header: &[&str],
    rows: &[R],
    right_aligned: &[bool],
    styles: &Styles,
) {
    fn cell<R: AsRef<[String]>>(row: &R, index: usize) -> &str {
        row.as_ref().get(index).map_or("", String::as_str)
    }
    let columns = header.len();
    let mut widths: Vec<usize> = header.iter().map(|cell| display_width(cell)).collect();
    for row in rows {
        for (index, width) in widths.iter_mut().enumerate() {
            *width = (*width).max(display_width(cell(row, index)));
        }
    }
    let line = |cells: &mut dyn Iterator<Item = &str>| -> String {
        let mut line = String::new();
        for (index, cell) in cells.enumerate().take(columns) {
            let padding = widths[index].saturating_sub(display_width(cell));
            line.push_str("  ");
            if right_aligned.get(index).copied().unwrap_or(false) {
                line.push_str(&" ".repeat(padding));
                line.push_str(cell);
            } else if index + 1 == columns {
                line.push_str(cell);
            } else {
                line.push_str(cell);
                line.push_str(&" ".repeat(padding));
            }
        }
        line.trim_end().to_owned()
    };
    let _ = writeln!(
        out,
        "{}",
        styles.paint(styles.dim, &line(&mut header.iter().copied()))
    );
    for row in rows {
        let _ = writeln!(
            out,
            "{}",
            line(&mut (0..columns).map(|index| cell(row, index)))
        );
    }
}

/// Number of terminal columns `text` occupies. East Asian wide characters count as two,
/// combining and zero width characters as none, and ANSI color sequences take no space.
///
/// shortcut: the wide and zero width ranges cover the common scripts and emoji blocks only,
/// upgrade to a full width table when a user reports a misaligned script.
pub fn display_width(text: &str) -> usize {
    let mut width = 0;
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            // A color sequence runs from the escape to its final letter.
            for next in chars.by_ref() {
                if next.is_ascii_alphabetic() {
                    break;
                }
            }
            continue;
        }
        width += match u32::from(ch) {
            0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F | 0x20D0..=0x20FF => 0,
            0x1100..=0x115F
            | 0x2E80..=0xA4CF
            | 0xAC00..=0xD7A3
            | 0xF900..=0xFAFF
            | 0xFE30..=0xFE6F
            | 0xFF00..=0xFF60
            | 0xFFE0..=0xFFE6
            | 0x1F300..=0x1F64F
            | 0x1F900..=0x1F9FF
            | 0x20000..=0x3FFFD => 2,
            _ => 1,
        };
    }
    width
}

/// Narrowest width the layout accepts, anything below is treated as unknown.
const MIN_COLUMNS: usize = 20;

/// Width of the terminal that standard output is attached to, read from the terminal itself.
/// Output that is not a terminal has no width unless `COLUMNS` names one, so pipes and CI logs
/// keep every path whole.
pub fn terminal_width() -> Option<usize> {
    use std::io::IsTerminal as _;
    let tty = io::stdout().is_terminal();
    if let Some(columns) = tty.then(tty_columns).flatten() {
        return Some(columns);
    }
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|columns| *columns >= MIN_COLUMNS)
        .or(tty.then_some(80))
}

#[cfg(unix)]
fn tty_columns() -> Option<usize> {
    // SAFETY: TIOCGWINSZ only writes a `winsize` into the struct that is passed.
    let size = unsafe {
        let mut size: libc::winsize = std::mem::zeroed();
        (libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut size) == 0).then_some(size)
    }?;
    let columns = usize::from(size.ws_col);
    (columns >= MIN_COLUMNS).then_some(columns)
}

#[cfg(not(unix))]
fn tty_columns() -> Option<usize> {
    None
}

/// Whether the locale announces UTF-8, so box and block characters can be drawn.
pub fn utf8_locale() -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .is_none_or(|value| {
            let value = value.to_ascii_lowercase();
            value.contains("utf-8") || value.contains("utf8")
        })
}

/// Parses a size such as `500MB`, `1.5 GB` or `2000000` into bytes. Units are decimal.
pub fn parse_size(text: &str) -> Option<u64> {
    let text = text.trim();
    let split = text
        .find(|ch: char| !(ch.is_ascii_digit() || ch == '.'))
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let value: f64 = number.parse().ok()?;
    let factor = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "kb" | "k" => 1e3,
        "mb" | "m" => 1e6,
        "gb" | "g" => 1e9,
        "tb" | "t" => 1e12,
        _ => return None,
    };
    let bytes = value * factor;
    (bytes.is_finite() && bytes >= 0.0 && bytes < u64::MAX as f64).then_some(bytes as u64)
}

/// The mark that replaces cut text.
fn ellipsis() -> &'static str {
    if utf8_locale() { "\u{2026}" } else { "..." }
}

/// The longest start of `text` that is at most `budget` columns wide.
fn head(text: &str, budget: usize) -> &str {
    let mut used = 0;
    for (index, ch) in text.char_indices() {
        let width = display_width(ch.encode_utf8(&mut [0; 4]));
        if used + width > budget {
            return &text[..index];
        }
        used += width;
    }
    text
}

/// The longest end of `text` that is at most `budget` columns wide.
fn tail(text: &str, budget: usize) -> &str {
    let mut used = 0;
    for (index, ch) in text.char_indices().rev() {
        let width = display_width(ch.encode_utf8(&mut [0; 4]));
        if used + width > budget {
            return &text[index + ch.len_utf8()..];
        }
        used += width;
    }
    text
}

/// Cuts `text` to at most `max` columns, keeping its start and ending in an ellipsis.
pub fn truncate_end(text: &str, max: usize) -> String {
    if display_width(text) <= max {
        return text.to_owned();
    }
    let mark = ellipsis();
    let room = max.saturating_sub(display_width(mark));
    format!("{}{mark}", head(text, room))
}

/// Cuts `text` to at most `max` columns, keeping both ends and putting an ellipsis between them.
/// The end gets the larger part because the last component is what identifies a path.
pub fn truncate_middle(text: &str, max: usize) -> String {
    if display_width(text) <= max {
        return text.to_owned();
    }
    let mark = ellipsis();
    let room = max.saturating_sub(display_width(mark));
    format!(
        "{}{mark}{}",
        head(text, room / 3),
        tail(text, room - room / 3)
    )
}

/// Breaks `text` into lines of at most `width` columns, `first` starts the first line and `rest`
/// every other one. Text between backticks stays on one line so a command can be copied whole.
/// Without a width the text is only prefixed. The result has no trailing newline.
pub fn wrap(text: &str, width: Option<usize>, first: &str, rest: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    for ch in text.chars() {
        match ch {
            '`' => {
                quoted = !quoted;
                word.push(ch);
            }
            ' ' if !quoted => words.push(std::mem::take(&mut word)),
            _ => word.push(ch),
        }
    }
    words.push(word);
    words.retain(|word| !word.is_empty());
    // A size never breaks between its number and its unit.
    let mut joined: Vec<String> = Vec::new();
    for word in words {
        let unit = matches!(
            word.trim_end_matches(['.', ',']),
            "B" | "kB" | "MB" | "GB" | "TB" | "PB"
        );
        match joined.last_mut() {
            Some(last) if unit && last.starts_with(|ch: char| ch.is_ascii_digit()) => {
                last.push(' ');
                last.push_str(&word);
            }
            _ => joined.push(word),
        }
    }
    let words = joined;

    let mut lines: Vec<String> = Vec::new();
    let mut line = first.to_owned();
    let mut fresh = true;
    for word in words {
        let fits =
            width.is_none_or(|width| display_width(&line) + 1 + display_width(&word) <= width);
        if fresh {
            line.push_str(&word);
            fresh = false;
        } else if fits {
            line.push(' ');
            line.push_str(&word);
        } else {
            lines.push(std::mem::replace(&mut line, format!("{rest}{word}")));
        }
    }
    lines.push(line);
    lines.join("\n")
}

/// One column of a table that adapts to the width of the terminal.
#[derive(Debug, Clone, Copy)]
pub struct Col {
    pub header: &'static str,
    pub right: bool,
    /// When the table is too wide, columns with a higher rank are dropped first. Rank 0 stays.
    pub rank: u8,
    /// Narrowest width the column is cut to before columns are dropped, `None` for no cutting.
    pub min: Option<usize>,
    /// Cut in the middle, which suits paths, instead of at the end.
    pub middle: bool,
    /// Cells are already drawn at the final width, must be the last column and are never cut.
    pub raw: bool,
}

impl Col {
    pub const fn new(header: &'static str) -> Self {
        Self {
            header,
            right: false,
            rank: 0,
            min: None,
            middle: false,
            raw: false,
        }
    }
    pub const fn right(mut self) -> Self {
        self.right = true;
        self
    }
    pub const fn rank(mut self, rank: u8) -> Self {
        self.rank = rank;
        self
    }
    pub const fn cut(mut self, min: usize) -> Self {
        self.min = Some(min);
        self
    }
    pub const fn middle(mut self) -> Self {
        self.middle = true;
        self
    }
    pub const fn raw(mut self) -> Self {
        self.raw = true;
        self
    }
}

/// Widest cell of each column, including its header.
pub fn natural_widths<R: AsRef<[String]>>(cols: &[Col], rows: &[R]) -> Vec<usize> {
    cols.iter()
        .enumerate()
        .map(|(index, col)| {
            rows.iter()
                .filter_map(|row| row.as_ref().get(index))
                .map(|cell| display_width(cell))
                .fold(display_width(col.header), usize::max)
        })
        .collect()
}

/// Chooses the width of each column, 0 for a dropped one, so that the table fits in `width`.
///
/// The tightest layout is the one that keeps the columns of rank 0 and cuts the others to their
/// minimum. Starting from all columns, the highest rank is dropped until the minimums fit, then
/// columns are cut from the right to the left until the rest fits.
pub fn fit_widths(cols: &[Col], natural: &[usize], width: Option<usize>) -> Vec<usize> {
    let Some(width) = width else {
        return natural.to_vec();
    };
    let floor = |index: usize| {
        cols[index]
            .min
            .unwrap_or(natural[index])
            .min(natural[index])
    };
    let top = cols.iter().map(|col| col.rank).max().unwrap_or(0);
    for kept in (0..=top).rev() {
        let keep = |index: usize| cols[index].rank <= kept;
        let tightest: usize = (0..cols.len())
            .filter(|&index| keep(index))
            .map(|index| 2 + floor(index))
            .sum();
        if tightest > width && kept > 0 {
            continue;
        }
        let mut widths: Vec<usize> = (0..cols.len())
            .map(|index| if keep(index) { natural[index] } else { 0 })
            .collect();
        let mut excess = (0..cols.len())
            .filter(|&index| keep(index))
            .map(|index| 2 + widths[index])
            .sum::<usize>()
            .saturating_sub(width);
        for index in (0..cols.len()).rev().filter(|&index| keep(index)) {
            let cut = excess.min(widths[index] - floor(index));
            widths[index] -= cut;
            excess -= cut;
        }
        return widths;
    }
    natural.to_vec()
}

/// Writes a table with the column widths chosen by [`fit_widths`]. Every column is preceded by
/// two spaces and cells wider than their column are cut.
pub fn render_table<R: AsRef<[String]>>(
    out: &mut String,
    cols: &[Col],
    rows: &[R],
    widths: &[usize],
    styles: &Styles,
) {
    let line = |cells: &mut dyn Iterator<Item = String>| -> String {
        let mut line = String::new();
        for (index, cell) in cells.enumerate() {
            let col = &cols[index];
            let width = widths[index];
            if width == 0 {
                continue;
            }
            let cell = if col.raw {
                cell
            } else if col.middle {
                truncate_middle(&cell, width)
            } else {
                truncate_end(&cell, width)
            };
            let padding = width.saturating_sub(display_width(&cell));
            line.push_str("  ");
            if col.right {
                line.push_str(&" ".repeat(padding));
                line.push_str(&cell);
            } else {
                line.push_str(&cell);
                line.push_str(&" ".repeat(padding));
            }
        }
        line.trim_end().to_owned()
    };
    let header = line(&mut cols.iter().map(|col| col.header.to_owned()));
    let _ = writeln!(out, "{}", styles.paint(styles.dim, &header));
    for row in rows {
        let row = row.as_ref();
        let text =
            line(&mut (0..cols.len()).map(|index| row.get(index).cloned().unwrap_or_default()));
        let _ = writeln!(out, "{text}");
    }
}

pub fn display_path(path: &Path, home: Option<&Path>) -> String {
    let text = path.display().to_string();
    let verbatim = text.strip_prefix(r"\\?\");
    let path = verbatim.map_or(path, |plain| Path::new(plain));
    if let Some(home) = home {
        if let Ok(rest) = path.strip_prefix(home) {
            return if rest.as_os_str().is_empty() {
                "~".to_owned()
            } else {
                format!("~/{}", rest.display())
            };
        }
    }
    path.display().to_string()
}

pub struct Styles {
    pub headline: Style,
    pub warn: Style,
    pub good: Style,
    pub section: Style,
    pub dim: Style,
}

impl Styles {
    pub fn new(color: bool) -> Self {
        if color {
            Self {
                headline: Style::new().bold(),
                warn: Style::new().bold().fg_color(Some(AnsiColor::Yellow.into())),
                good: Style::new().bold().fg_color(Some(AnsiColor::Green.into())),
                section: Style::new().bold(),
                dim: Style::new().dimmed(),
            }
        } else {
            Self {
                headline: Style::new(),
                warn: Style::new(),
                good: Style::new(),
                section: Style::new(),
                dim: Style::new(),
            }
        }
    }

    pub fn paint(&self, style: Style, text: &str) -> String {
        format!("{style}{text}{style:#}")
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Col, display_width, fit_widths, format_bytes, parse_size, truncate_end, truncate_middle,
        wrap,
    };

    #[test]
    fn cuts_text_to_the_width_and_keeps_the_end_of_paths() {
        assert_eq!(truncate_end("short", 10), "short");
        assert_eq!(display_width(&truncate_end("feature/long-branch", 10)), 10);
        let path = truncate_middle("/home/user/bench/targets/wt-x", 20);
        assert_eq!(display_width(&path), 20);
        assert!(path.starts_with("/home/"), "{path}");
        assert!(path.ends_with("targets/wt-x"), "{path}");
        // Wide characters are never split.
        assert!(display_width(&truncate_end("空格空格空格", 7)) <= 7);
    }

    #[test]
    fn wraps_words_but_keeps_commands_and_sizes_whole() {
        let text = "Run `descale cache sweep --dry-run` to free 2.5 GB of old builds";
        let wrapped = wrap(text, Some(30), "- ", "  ");
        for line in wrapped.lines() {
            assert!(
                display_width(line) <= 30 || line.contains('`'),
                "line was: {line}"
            );
        }
        assert!(wrapped.contains("`descale cache sweep --dry-run`"));
        assert!(wrapped.contains("2.5 GB"));
        assert!(wrapped.starts_with("- Run"));
        assert_eq!(wrap(text, None, "", ""), text);
    }

    #[test]
    fn drops_the_highest_rank_before_cutting_what_must_stay() {
        let cols = [
            Col::new("PATH").cut(8).middle(),
            Col::new("EXTRA").rank(1),
            Col::new("SIZE").right(),
        ];
        let natural = [30, 12, 8];

        assert_eq!(fit_widths(&cols, &natural, None), [30, 12, 8]);
        assert_eq!(fit_widths(&cols, &natural, Some(80)), [30, 12, 8]);
        // The table is 56 columns wide, cutting 16 from the path makes it fit.
        assert_eq!(fit_widths(&cols, &natural, Some(40)), [14, 12, 8]);
        // Even the shortest path leaves no room for the extra column.
        assert_eq!(fit_widths(&cols, &natural, Some(24)), [12, 0, 8]);
    }

    #[test]
    fn counts_wide_characters_as_two_columns() {
        assert_eq!(display_width("bat"), 3);
        assert_eq!(display_width("空格"), 4);
        assert_eq!(display_width("e\u{301}"), 1);
    }

    #[test]
    fn parses_sizes_with_decimal_units() {
        assert_eq!(parse_size("500MB"), Some(500_000_000));
        assert_eq!(parse_size("1.5 GB"), Some(1_500_000_000));
        assert_eq!(parse_size("2000"), Some(2000));
        assert_eq!(parse_size("0"), Some(0));
        assert_eq!(parse_size("MB"), None);
        assert_eq!(parse_size("5 parsecs"), None);
    }

    #[test]
    fn formats_decimal_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_000), "1.0 kB");
        assert_eq!(format_bytes(38_200_000_000), "38.2 GB");
        assert_eq!(format_bytes(999_960_000), "1.0 GB");
    }
}
