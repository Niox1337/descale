//! A tolerant tokenizer for Rust source code.
//!
//! It produces identifiers, string literal contents and single punctuation characters and drops
//! everything else, which is enough to find attributes, items and paths without a full parser.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Ident(String),
    /// Contents of a string literal without the quotes, escapes are kept as written.
    Str(String),
    Punct(char),
    /// Numbers, character literals and lifetimes.
    Other,
}

impl Token {
    pub fn is_ident(&self, name: &str) -> bool {
        matches!(self, Token::Ident(ident) if ident == name)
    }

    pub fn is_punct(&self, c: char) -> bool {
        matches!(self, Token::Punct(p) if *p == c)
    }

    pub fn ident(&self) -> Option<&str> {
        match self {
            Token::Ident(ident) => Some(ident),
            _ => None,
        }
    }
}

/// A token list with the index of the matching delimiter of every bracket.
pub struct Tokens {
    pub tokens: Vec<Token>,
    /// For an opening or closing delimiter the index of its partner, otherwise `usize::MAX`.
    pub partner: Vec<usize>,
}

impl Tokens {
    pub fn new(tokens: Vec<Token>) -> Self {
        let mut partner = vec![usize::MAX; tokens.len()];
        let mut stack: Vec<(usize, char)> = Vec::new();
        for (index, token) in tokens.iter().enumerate() {
            let Token::Punct(c) = token else { continue };
            match c {
                '(' | '[' | '{' => stack.push((index, *c)),
                ')' | ']' | '}' => {
                    let open = match c {
                        ')' => '(',
                        ']' => '[',
                        _ => '{',
                    };
                    // An unbalanced closer is ignored, a mismatched one closes the innermost group.
                    if let Some(position) = stack.iter().rposition(|(_, kind)| *kind == open) {
                        stack.truncate(position + 1);
                        let (start, _) = stack.pop().unwrap_or((index, open));
                        partner[start] = index;
                        partner[index] = start;
                    }
                }
                _ => {}
            }
        }
        Self { tokens, partner }
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn get(&self, index: usize) -> Option<&Token> {
        self.tokens.get(index)
    }

    /// Index of the closing delimiter of the group opened at `open`, or the end of the list.
    pub fn close(&self, open: usize) -> usize {
        match self.partner.get(open) {
            Some(&close) if close != usize::MAX && close > open => close,
            _ => self.tokens.len(),
        }
    }

    pub fn is_ident(&self, index: usize, name: &str) -> bool {
        self.get(index).is_some_and(|token| token.is_ident(name))
    }

    pub fn is_punct(&self, index: usize, c: char) -> bool {
        self.get(index).is_some_and(|token| token.is_punct(c))
    }

    pub fn ident(&self, index: usize) -> Option<&str> {
        self.get(index).and_then(Token::ident)
    }

    pub fn is_open(&self, index: usize) -> bool {
        self.is_punct(index, '(') || self.is_punct(index, '[') || self.is_punct(index, '{')
    }
}

/// Splits `src` into tokens. With `docs` the contents of doc comments are tokenized as code.
pub fn tokenize(src: &str, docs: bool) -> Vec<Token> {
    let mut out = Vec::new();
    lex(src, docs, &mut out);
    out
}

fn lex(src: &str, docs: bool, out: &mut Vec<Token>) {
    let b = src.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'/') {
            let end = src[i..].find('\n').map_or(b.len(), |offset| i + offset);
            let text = &src[i + 2..end];
            let doc = (text.starts_with('/') && !text.starts_with("//")) || text.starts_with('!');
            if docs && doc {
                lex(&text[1..], false, out);
            }
            i = end;
            continue;
        }
        if c == b'/' && b.get(i + 1) == Some(&b'*') {
            let start = i + 2;
            let mut depth = 1;
            i += 2;
            while i < b.len() && depth > 0 {
                if b[i] == b'/' && b.get(i + 1) == Some(&b'*') {
                    depth += 1;
                    i += 2;
                } else if b[i] == b'*' && b.get(i + 1) == Some(&b'/') {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if docs {
                let end = if depth == 0 { i - 2 } else { b.len() };
                if let Some(text) = src.get(start..end.max(start)) {
                    let doc =
                        (text.starts_with('*') && !text.starts_with("**")) || text.starts_with('!');
                    if doc {
                        lex(&text[1..], false, out);
                    }
                }
            }
            continue;
        }
        if let Some((quote, raw)) = string_start(b, i) {
            let (content, end) = if raw {
                raw_string(src, quote)
            } else {
                quoted(src, quote)
            };
            out.push(Token::Str(content));
            i = end;
            continue;
        }
        if c == b'b' && b.get(i + 1) == Some(&b'\'') {
            i = char_literal(src, i + 1).unwrap_or(i + 2);
            out.push(Token::Other);
            continue;
        }
        if c == b'r'
            && b.get(i + 1) == Some(&b'#')
            && b.get(i + 2).is_some_and(|&n| is_ident_start(n))
        {
            let end = ident_end(b, i + 2);
            out.push(Token::Ident(src[i + 2..end].to_owned()));
            i = end;
            continue;
        }
        if is_ident_start(c) {
            let end = ident_end(b, i);
            out.push(Token::Ident(src[i..end].to_owned()));
            i = end;
            continue;
        }
        if c.is_ascii_digit() {
            while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                i += 1;
            }
            out.push(Token::Other);
            continue;
        }
        if c == b'\'' {
            match char_literal(src, i) {
                Some(end) => i = end,
                None => {
                    i += 1;
                    if i < b.len() && is_ident_start(b[i]) {
                        i = ident_end(b, i);
                    }
                }
            }
            out.push(Token::Other);
            continue;
        }
        if c < 0x80 {
            out.push(Token::Punct(c as char));
            i += 1;
        } else {
            // Stray non-ASCII outside identifiers, skip the whole character.
            i += src[i..].chars().next().map_or(1, char::len_utf8);
        }
    }
}

fn is_ident_start(c: u8) -> bool {
    c == b'_' || c.is_ascii_alphabetic() || c >= 0x80
}

fn ident_end(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && (b[i] == b'_' || b[i].is_ascii_alphanumeric() || b[i] >= 0x80) {
        i += 1;
    }
    i
}

/// Detects the start of a string literal at `i`. Returns the index of the first `"` or `#`
/// and whether the literal is raw.
fn string_start(b: &[u8], i: usize) -> Option<(usize, bool)> {
    let raw_at = |j: usize| -> bool {
        let mut k = j;
        while b.get(k) == Some(&b'#') {
            k += 1;
        }
        b.get(k) == Some(&b'"') && (k > j || b.get(j) == Some(&b'"'))
    };
    match b[i] {
        b'"' => Some((i, false)),
        b'r' if raw_at(i + 1) => Some((i + 1, true)),
        b'b' | b'c' => {
            if b.get(i + 1) == Some(&b'"') {
                Some((i + 1, false))
            } else if b.get(i + 1) == Some(&b'r') && raw_at(i + 2) {
                Some((i + 2, true))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn quoted(src: &str, quote: usize) -> (String, usize) {
    let b = src.as_bytes();
    let mut i = quote + 1;
    while i < b.len() {
        match b[i] {
            b'\\' => i += 2,
            b'"' => return (src[quote + 1..i].to_owned(), i + 1),
            _ => i += 1,
        }
    }
    (src.get(quote + 1..).unwrap_or("").to_owned(), b.len())
}

fn raw_string(src: &str, start: usize) -> (String, usize) {
    let b = src.as_bytes();
    let mut hashes = 0;
    let mut i = start;
    while b.get(i) == Some(&b'#') {
        hashes += 1;
        i += 1;
    }
    let body = i + 1;
    let mut j = body;
    while j < b.len() {
        if b[j] == b'"'
            && b[j + 1..]
                .iter()
                .take(hashes)
                .filter(|&&h| h == b'#')
                .count()
                == hashes
        {
            return (src[body..j].to_owned(), j + 1 + hashes);
        }
        j += 1;
    }
    (src.get(body..).unwrap_or("").to_owned(), b.len())
}

/// Returns the end of a character literal that starts with the quote at `i`, or `None` for a lifetime.
fn char_literal(src: &str, i: usize) -> Option<usize> {
    let b = src.as_bytes();
    if b.get(i + 1) == Some(&b'\\') {
        let mut j = i + 2;
        while j < b.len() && j < i + 16 {
            if b[j] == b'\'' && j > i + 2 {
                return Some(j + 1);
            }
            j += 1;
        }
        return None;
    }
    let ch = src.get(i + 1..)?.chars().next()?;
    let after = i + 1 + ch.len_utf8();
    (b.get(after) == Some(&b'\'')).then_some(after + 1)
}

#[cfg(test)]
mod tests {
    use super::{Token, tokenize};

    fn idents(src: &str, docs: bool) -> Vec<String> {
        tokenize(src, docs)
            .into_iter()
            .filter_map(|token| match token {
                Token::Ident(name) => Some(name),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn skips_comments_strings_and_lifetimes() {
        let src = r##"
            // tokio::net
            /* outer /* nested */ still comment */
            fn f<'a>(x: &'a str) -> char { let _ = r#"tokio::fs "quoted""#; let _ = "a\"b"; 'x' }
        "##;
        assert_eq!(
            idents(src, false),
            ["fn", "f", "x", "str", "char", "let", "_", "let", "_"]
        );
        let strings: Vec<Token> = tokenize(src, false)
            .into_iter()
            .filter(|token| matches!(token, Token::Str(_)))
            .collect();
        assert_eq!(
            strings,
            [
                Token::Str("tokio::fs \"quoted\"".into()),
                Token::Str("a\\\"b".into())
            ]
        );
    }

    #[test]
    fn reads_doc_comments_as_code_when_asked() {
        let src = "/// tokio::spawn(x)\n//! use serde::Deserialize;\n//// not a doc\nfn f() {}\n";
        assert_eq!(
            idents(src, true),
            [
                "tokio",
                "spawn",
                "x",
                "use",
                "serde",
                "Deserialize",
                "fn",
                "f"
            ]
        );
        assert_eq!(idents(src, false), ["fn", "f"]);
    }

    #[test]
    fn handles_raw_identifiers_and_byte_literals() {
        assert_eq!(
            idents("r#type b'x' b\"y\" br#\"z\"# c\"w\"", false),
            ["type"]
        );
    }
}
