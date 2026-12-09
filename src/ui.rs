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

/// Width of a table made of `header` and `rows`, counting the two spaces before each column.
pub fn table_width<R: AsRef<[String]>>(header: &[&str], rows: &[R]) -> usize {
    (0..header.len())
        .map(|index| {
            let widest = rows
                .iter()
                .map(|row| {
                    row.as_ref()
                        .get(index)
                        .map_or(0, |cell| display_width(cell))
                })
                .max()
                .unwrap_or(0);
            2 + widest.max(display_width(header[index]))
        })
        .sum()
}

/// Number of terminal columns `text` occupies. East Asian wide characters count as two,
/// combining and zero width characters as none.
///
/// shortcut: the wide and zero width ranges cover the common scripts and emoji blocks only,
/// upgrade to a full width table when a user reports a misaligned script.
pub fn display_width(text: &str) -> usize {
    text.chars()
        .map(|ch| match u32::from(ch) {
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
        })
        .sum()
}

/// Width of the terminal as announced by `COLUMNS`, `fallback` when it is unknown.
pub fn terminal_columns(fallback: usize) -> usize {
    std::env::var("COLUMNS")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|columns| *columns >= 20)
        .unwrap_or(fallback)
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
    pub section: Style,
    pub dim: Style,
}

impl Styles {
    pub fn new(color: bool) -> Self {
        if color {
            Self {
                headline: Style::new().bold(),
                warn: Style::new().bold().fg_color(Some(AnsiColor::Yellow.into())),
                section: Style::new().bold(),
                dim: Style::new().dimmed(),
            }
        } else {
            Self {
                headline: Style::new(),
                warn: Style::new(),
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
    use super::{display_width, format_bytes, parse_size};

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
