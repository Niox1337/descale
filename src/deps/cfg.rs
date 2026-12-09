//! Evaluation of the platform conditions of target specific dependencies, such as
//! `x86_64-pc-windows-msvc` or `cfg(all(unix, not(target_os = "macos")))`.

use std::collections::HashSet;

/// The `--cfg` flags of `CARGO_ENCODED_RUSTFLAGS` or `RUSTFLAGS`, which Cargo passes to rustc.
pub fn rustflags_cfgs() -> Vec<String> {
    let flags: Vec<String> = match std::env::var("CARGO_ENCODED_RUSTFLAGS") {
        Ok(encoded) if !encoded.is_empty() => encoded.split('\x1f').map(str::to_owned).collect(),
        _ => std::env::var("RUSTFLAGS")
            .unwrap_or_default()
            .split_whitespace()
            .map(str::to_owned)
            .collect(),
    };
    let mut cfgs = Vec::new();
    let mut flags = flags.into_iter();
    while let Some(flag) = flags.next() {
        if flag == "--cfg" {
            cfgs.extend(flags.next());
        } else if let Some(cfg) = flag.strip_prefix("--cfg=") {
            cfgs.push(cfg.to_owned());
        }
    }
    cfgs
}

/// The configuration of one target as printed by `rustc --print cfg`.
#[derive(Debug, Clone)]
pub struct TargetCfg {
    triple: String,
    /// Entries such as `unix` or `target_os="linux"`, values without quotes.
    cfgs: HashSet<(String, Option<String>)>,
}

impl TargetCfg {
    /// Reads the lines of `rustc --print cfg`, for example `unix` and `target_os="linux"`.
    pub fn parse(triple: &str, printed: &str) -> Self {
        let cfgs = printed
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| match line.split_once('=') {
                Some((key, value)) => (
                    key.trim().to_owned(),
                    Some(value.trim().trim_matches('"').to_owned()),
                ),
                None => (line.to_owned(), None),
            })
            .collect();
        Self {
            triple: triple.to_owned(),
            cfgs,
        }
    }

    /// Whether a dependency declared for `platform` applies to this target. Conditions that
    /// cannot be parsed apply.
    pub fn matches(&self, platform: &str) -> bool {
        let platform = platform.trim();
        let Some(rest) = platform.strip_prefix("cfg(") else {
            return platform == self.triple;
        };
        let Some(inner) = rest.strip_suffix(')') else {
            return true;
        };
        let tokens = tokenize(inner);
        let mut position = 0;
        match self.expression(&tokens, &mut position) {
            Some(result) if position == tokens.len() => result,
            _ => true,
        }
    }

    fn expression(&self, tokens: &[Token], position: &mut usize) -> Option<bool> {
        let Token::Ident(name) = tokens.get(*position)? else {
            return None;
        };
        *position += 1;
        match (name.as_str(), tokens.get(*position)) {
            ("all" | "any" | "not", Some(Token::Open)) => {
                *position += 1;
                let mut values = Vec::new();
                while tokens.get(*position) != Some(&Token::Close) {
                    values.push(self.expression(tokens, position)?);
                    if tokens.get(*position) == Some(&Token::Comma) {
                        *position += 1;
                    }
                }
                *position += 1;
                match name.as_str() {
                    "all" => Some(values.iter().all(|value| *value)),
                    "any" => Some(values.iter().any(|value| *value)),
                    _ => match values.as_slice() {
                        [value] => Some(!value),
                        _ => None,
                    },
                }
            }
            (_, Some(Token::Equals)) => {
                let Some(Token::Text(value)) = tokens.get(*position + 1) else {
                    return None;
                };
                *position += 2;
                Some(self.cfgs.contains(&(name.clone(), Some(value.clone()))))
            }
            _ => Some(self.cfgs.contains(&(name.clone(), None))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Ident(String),
    Text(String),
    Open,
    Close,
    Comma,
    Equals,
}

fn tokenize(text: &str) -> Vec<Token> {
    let mut tokens = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '(' => tokens.push(Token::Open),
            ')' => tokens.push(Token::Close),
            ',' => tokens.push(Token::Comma),
            '=' => tokens.push(Token::Equals),
            '"' => {
                let mut value = String::new();
                for next in chars.by_ref() {
                    if next == '"' {
                        break;
                    }
                    value.push(next);
                }
                tokens.push(Token::Text(value));
            }
            ch if ch.is_whitespace() => {}
            ch => {
                let mut ident = String::from(ch);
                while let Some(&next) = chars.peek() {
                    if next.is_alphanumeric() || next == '_' {
                        ident.push(next);
                        chars.next();
                    } else {
                        break;
                    }
                }
                tokens.push(Token::Ident(ident));
            }
        }
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::TargetCfg;

    fn linux() -> TargetCfg {
        TargetCfg::parse(
            "x86_64-unknown-linux-gnu",
            "debug_assertions\npanic=\"unwind\"\ntarget_arch=\"x86_64\"\ntarget_family=\"unix\"\ntarget_os=\"linux\"\nunix\n",
        )
    }

    #[test]
    fn evaluates_cfg_expressions_and_triples() {
        let cfg = linux();
        assert!(cfg.matches("x86_64-unknown-linux-gnu"));
        assert!(!cfg.matches("x86_64-pc-windows-msvc"));
        assert!(cfg.matches("cfg(unix)"));
        assert!(!cfg.matches("cfg(windows)"));
        assert!(cfg.matches(r#"cfg(all(unix, not(target_os = "macos")))"#));
        assert!(!cfg.matches(r#"cfg(any(target_os = "windows", target_os = "macos"))"#));
        assert!(!cfg.matches("cfg(any())"), "an empty any() never applies");
        assert!(cfg.matches("cfg(all())"));
        assert!(
            cfg.matches("cfg(all(unix,"),
            "a malformed condition applies"
        );
    }
}
