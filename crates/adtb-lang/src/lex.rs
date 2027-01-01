//! Split source text into tokens and hold the keyword table.

use std::str::Chars;

use crate::span::{Diag, Span};
use unicode_normalization::UnicodeNormalization;

#[cfg(test)]
#[path = "tests/lex.rs"]
mod tests;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kw {
    And,
    Bundle,
    By,
    Check,
    Constraint,
    Delete,
    Else,
    Exists,
    Fail,
    False,
    Fix,
    Fn,
    For,
    From,
    Group,
    If,
    Import,
    In,
    Insert,
    Into,
    Key,
    Let,
    Match,
    Module,
    Not,
    Or,
    Order,
    Ordered,
    Query,
    Relation,
    Return,
    Schema,
    Select,
    Set,
    Skip,
    Temp,
    Then,
    Top,
    Transact,
    True,
    Try,
    Txn,
    Type,
    Union,
    Update,
    Where,
    With,
}

macro_rules! keywords {
    ($($word:literal => $kw:ident,)*) => {
        impl Kw {
            pub const WORDS: &[(&str, Kw)] = &[$(($word, Kw::$kw)),*];

            pub fn from_word(s: &str) -> Option<Kw> {
                Some(match s {
                    $($word => Kw::$kw,)*
                    _ => return None,
                })
            }
        }
    };
}

keywords! {
    "and" => And,
    "bundle" => Bundle,
    "by" => By,
    "check" => Check,
    "constraint" => Constraint,
    "delete" => Delete,
    "else" => Else,
    "exists" => Exists,
    "fail" => Fail,
    "false" => False,
    "fix" => Fix,
    "fn" => Fn,
    "for" => For,
    "from" => From,
    "group" => Group,
    "if" => If,
    "import" => Import,
    "in" => In,
    "insert" => Insert,
    "into" => Into,
    "key" => Key,
    "let" => Let,
    "match" => Match,
    "module" => Module,
    "not" => Not,
    "or" => Or,
    "order" => Order,
    "ordered" => Ordered,
    "query" => Query,
    "relation" => Relation,
    "return" => Return,
    "schema" => Schema,
    "select" => Select,
    "set" => Set,
    "skip" => Skip,
    "temp" => Temp,
    "then" => Then,
    "top" => Top,
    "transact" => Transact,
    "true" => True,
    "try" => Try,
    "txn" => Txn,
    "type" => Type,
    "union" => Union,
    "update" => Update,
    "where" => Where,
    "with" => With,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tok {
    Lower,
    Upper,
    Kw(Kw),
    Int,
    Decimal,
    Float,
    Text,
    Duration,
    EqEq,
    NotEq,
    Lt,
    Le,
    Gt,
    Ge,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    PlusPlus,
    Eq,
    Colon,
    ColonColon,
    Comma,
    Dot,
    DotLt,
    Arrow,
    Bar,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    Underscore,
    Error,
    Eof,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Token {
    pub tok: Tok,
    pub span: Span,
    /// Whitespace or a comment separates this token from the previous one.
    pub spaced: bool,
}

pub const DURATION_UNITS: [&str; 6] = ["us", "ms", "min", "s", "h", "d"];

fn is_ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// Split source text into tokens, ending with one `Eof` token.
pub fn lex(src: &str) -> (Vec<Token>, Vec<Diag>) {
    let bytes = src.as_bytes();
    let mut toks = Vec::new();
    let mut diags = Vec::new();
    let mut i = 0;
    let mut spaced = true;
    while i < bytes.len() {
        let c = bytes[i];
        if c == b' ' || c == b'\t' || c == b'\r' || c == b'\n' {
            i += 1;
            spaced = true;
            continue;
        }
        if c == b'-' && bytes.get(i + 1) == Some(&b'-') {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            spaced = true;
            continue;
        }
        let start = i;
        let tok = if c.is_ascii_lowercase() || c.is_ascii_uppercase() {
            while i < bytes.len() && is_ident_char(bytes[i]) {
                i += 1;
            }
            let word = &src[start..i];
            if c.is_ascii_uppercase() {
                Tok::Upper
            } else if let Some(kw) = Kw::from_word(word) {
                Tok::Kw(kw)
            } else {
                Tok::Lower
            }
        } else if c.is_ascii_digit() {
            lex_number(bytes, &mut i)
        } else if c == b'"' {
            lex_text(src, &mut i, &mut diags)
        } else if c == b'_' {
            i += 1;
            if i < bytes.len() && is_ident_char(bytes[i]) {
                while i < bytes.len() && is_ident_char(bytes[i]) {
                    i += 1;
                }
                diags.push(Diag::new(
                    Span::new(start, i),
                    "an identifier must start with a letter",
                ));
                Tok::Error
            } else {
                Tok::Underscore
            }
        } else {
            let next = bytes.get(i + 1).copied();
            let (tok, len) = match (c, next) {
                (b'=', Some(b'=')) => (Tok::EqEq, 2),
                (b'!', Some(b'=')) => (Tok::NotEq, 2),
                (b'<', Some(b'=')) => (Tok::Le, 2),
                (b'>', Some(b'=')) => (Tok::Ge, 2),
                (b'+', Some(b'+')) => (Tok::PlusPlus, 2),
                (b':', Some(b':')) => (Tok::ColonColon, 2),
                (b'.', Some(b'<')) => (Tok::DotLt, 2),
                (b'-', Some(b'>')) => (Tok::Arrow, 2),
                (b'<', _) => (Tok::Lt, 1),
                (b'>', _) => (Tok::Gt, 1),
                (b'+', _) => (Tok::Plus, 1),
                (b'-', _) => (Tok::Minus, 1),
                (b'*', _) => (Tok::Star, 1),
                (b'/', _) => (Tok::Slash, 1),
                (b'%', _) => (Tok::Percent, 1),
                (b'=', _) => (Tok::Eq, 1),
                (b':', _) => (Tok::Colon, 1),
                (b',', _) => (Tok::Comma, 1),
                (b'.', _) => (Tok::Dot, 1),
                (b'|', _) => (Tok::Bar, 1),
                (b'(', _) => (Tok::LParen, 1),
                (b')', _) => (Tok::RParen, 1),
                (b'{', _) => (Tok::LBrace, 1),
                (b'}', _) => (Tok::RBrace, 1),
                (b'[', _) => (Tok::LBracket, 1),
                (b']', _) => (Tok::RBracket, 1),
                _ => {
                    let len = src[i..].chars().next().map_or(1, char::len_utf8);
                    diags.push(Diag::new(
                        Span::new(i, i + len),
                        format!("unexpected character {:?}", &src[i..i + len]),
                    ));
                    (Tok::Error, len)
                }
            };
            i += len;
            tok
        };
        toks.push(Token {
            tok,
            span: Span::new(start, i),
            spaced,
        });
        spaced = false;
    }
    toks.push(Token {
        tok: Tok::Eof,
        span: Span::new(bytes.len(), bytes.len()),
        spaced: true,
    });
    (toks, diags)
}

fn lex_number(bytes: &[u8], i: &mut usize) -> Tok {
    let digits = |i: &mut usize| {
        while *i < bytes.len() && bytes[*i].is_ascii_digit() {
            *i += 1;
        }
    };
    digits(i);
    let mut tok = Tok::Int;
    if bytes.get(*i) == Some(&b'.') && bytes.get(*i + 1).is_some_and(u8::is_ascii_digit) {
        *i += 1;
        digits(i);
        tok = Tok::Decimal;
    }
    if matches!(bytes.get(*i), Some(b'e' | b'E')) {
        let mut j = *i + 1;
        if matches!(bytes.get(j), Some(b'+' | b'-')) {
            j += 1;
        }
        if bytes.get(j).is_some_and(u8::is_ascii_digit) {
            *i = j;
            digits(i);
            return Tok::Float;
        }
    }
    if tok == Tok::Int {
        let mut j = *i;
        while j < bytes.len() && is_ident_char(bytes[j]) {
            j += 1;
        }
        let word = &bytes[*i..j];
        if DURATION_UNITS.iter().any(|u| u.as_bytes() == word) {
            *i = j;
            return Tok::Duration;
        }
    }
    tok
}

fn lex_text(src: &str, i: &mut usize, diags: &mut Vec<Diag>) -> Tok {
    let bytes = src.as_bytes();
    let start = *i;
    *i += 1;
    loop {
        match bytes.get(*i) {
            None | Some(b'\n') => {
                diags.push(Diag::new(Span::new(start, *i), "unterminated text literal"));
                return Tok::Error;
            }
            Some(b'"') => {
                *i += 1;
                return Tok::Text;
            }
            Some(b'\\') if *i + 1 == bytes.len() => *i += 1,
            Some(b'\\') => {
                let at = *i;
                let mut rest = src[at + 1..].chars();
                let read = escape(&mut rest);
                *i = src.len() - rest.as_str().len();
                if let Err(why) = read {
                    diags.push(Diag::new(Span::new(at, *i), why));
                }
            }
            Some(_) => *i += src[*i..].chars().next().map_or(1, char::len_utf8),
        }
    }
}

/// Returns the character the escape at the start of `rest` names, past its backslash, or why it
/// names none. Consumes the escape, and of a malformed one what was read of it.
pub(crate) fn escape(rest: &mut Chars<'_>) -> Result<char, &'static str> {
    match rest.next() {
        Some(c @ ('"' | '\\')) => Ok(c),
        Some('n') => Ok('\n'),
        Some('r') => Ok('\r'),
        Some('t') => Ok('\t'),
        Some('u') if rest.as_str().starts_with('{') => {
            let hex = &rest.as_str()[1..];
            let after = hex.trim_start_matches(|c: char| c.is_ascii_hexdigit());
            let hex = &hex[..hex.len() - after.len()];
            *rest = after.chars();
            if hex.is_empty() || !after.starts_with('}') {
                return Err("malformed \\u{...} escape");
            }
            rest.next();
            (u32::from_str_radix(hex, 16).ok())
                .and_then(char::from_u32)
                .ok_or("escape names no Unicode scalar value")
        }
        _ => Err("unknown escape"),
    }
}

/// Returns the value of a text literal the lexer accepted, in NFC, quotes included in `raw`.
pub fn decode_text(raw: &str) -> String {
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
        } else if let Ok(c) = escape(&mut chars) {
            out.push(c);
        }
    }
    out.nfc().collect()
}
