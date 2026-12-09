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
    match stdout.write_all(text.as_bytes()).and_then(|()| stdout.flush()) {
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
    let mut widths: Vec<usize> = header.iter().map(|cell| cell.chars().count()).collect();
    for row in rows {
        for (index, width) in widths.iter_mut().enumerate() {
            *width = (*width).max(cell(row, index).chars().count());
        }
    }
    let line = |cells: &mut dyn Iterator<Item = &str>| -> String {
        let mut line = String::new();
        for (index, cell) in cells.enumerate().take(columns) {
            let padding = widths[index].saturating_sub(cell.chars().count());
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
        line
    };
    let _ = writeln!(out, "{}", styles.paint(styles.dim, &line(&mut header.iter().copied())));
    for row in rows {
        let _ = writeln!(out, "{}", line(&mut (0..columns).map(|index| cell(row, index))));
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
    use super::format_bytes;

    #[test]
    fn formats_decimal_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_000), "1.0 kB");
        assert_eq!(format_bytes(38_200_000_000), "38.2 GB");
        assert_eq!(format_bytes(999_960_000), "1.0 GB");
    }
}
