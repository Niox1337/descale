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

/// Writes a table whose columns are each preceded by two spaces.
pub fn table<const N: usize>(
    out: &mut String,
    header: &[&str; N],
    rows: &[[String; N]],
    right_aligned: &[bool; N],
    styles: &Styles,
) {
    let mut widths = header.map(|cell| cell.chars().count());
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let line = |cells: [&str; N]| -> String {
        let mut line = String::new();
        for (index, cell) in cells.iter().enumerate() {
            let padding = widths[index] - cell.chars().count();
            line.push_str("  ");
            if right_aligned[index] {
                line.push_str(&" ".repeat(padding));
                line.push_str(cell);
            } else if index + 1 == N {
                line.push_str(cell);
            } else {
                line.push_str(cell);
                line.push_str(&" ".repeat(padding));
            }
        }
        line
    };
    let _ = writeln!(out, "{}", styles.paint(styles.dim, &line(header.map(|cell| cell))));
    for row in rows {
        let _ = writeln!(out, "{}", line(std::array::from_fn(|index| row[index].as_str())));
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
