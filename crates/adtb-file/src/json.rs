//! NDJSON files: one JSON value per line, read by the JSON mapping.

use std::borrow::Cow;

use adtb_lang::textual::Textual;

use crate::flat::{Field, Node, Of, bool, named};

/// The arrays and objects a record nests at most, itself among them: two for each of the 256
/// levels a type nests, since a constructor with fields is an object holding an object.
const DEPTH: usize = 512;

type R<T> = Result<T, String>;

/// Returns the row the line `text` holds, by the map `node` of its type.
pub(crate) fn row<V: Textual>(text: &str, node: &Node) -> R<V> {
    let mut p = Parser {
        text,
        at: 0,
        open: 0,
    };
    let v = p.read(node)?;
    p.skip_space();
    if p.at < text.len() {
        return p.fail("text after the value");
    }
    Ok(v)
}

struct Parser<'t> {
    text: &'t str,
    at: usize,
    /// The arrays and objects open at `at`.
    open: usize,
}

impl<'t> Parser<'t> {
    fn read<V: Textual>(&mut self, node: &Node) -> R<V> {
        self.skip_space();
        match (node, self.peek()) {
            (Node::Key(value), _) => Ok(V::of_key(self.read(value)?)),
            (Node::Fields(fs, make), _) => Ok(make.value(self.members(&[], fs)?)),
            (Node::Cell(_, Of::Bool), _) => {
                for (word, b) in [("true", true), ("false", false)] {
                    if self.word(word) {
                        return Ok(bool(b));
                    }
                }
                self.fail("not a Bool")
            }
            (Node::Cell(_, of @ Of::Form(_, true)), Some(b'-' | b'0'..=b'9')) => {
                of.read(self.number()?)
            }
            (Node::Cell(_, of), Some(b'"')) => of.read(&self.string()?),
            (Node::Cell(..), _) => self.fail("not a value of its type"),
            (Node::Sum { header, ctors, .. }, Some(b'"')) => {
                let name = self.string()?;
                let c = named(ctors, &name)?;
                match header.is_empty() && ctors[c as usize].fields.is_empty() {
                    true => Ok(V::of_ctor(c, Vec::new())),
                    false => Err(format!("`{name}` has fields")),
                }
            }
            (Node::Sum { header, ctors, .. }, _) => {
                let mut read = None;
                self.object(&mut |p, name| {
                    let c = named(ctors, name)?;
                    let fields = p.members(header, &ctors[c as usize].fields);
                    let fields = fields.map_err(|e| format!("`{name}`: {e}"))?;
                    if read.replace(V::of_ctor(c, fields)).is_some() {
                        return p.fail("a constructor after another");
                    }
                    Ok(())
                })?;
                read.ok_or_else(|| "an object that names no constructor".to_owned())
            }
        }
    }

    /// Read an object holding the fields `header` then `own`, one of an `Option` `None` where
    /// it has no member.
    fn members<'n, V: Textual>(
        &mut self,
        header: &'n [Field],
        own: &'n [Field],
    ) -> R<Vec<(&'n str, V)>> {
        let fields: Vec<&Field> = header.iter().chain(own).collect();
        let mut read: Vec<Option<V>> = fields.iter().map(|_| None).collect();
        let mut next = 0;
        self.object(&mut |p, name| {
            let n = fields.len();
            match (next..n).chain(0..next).find(|i| fields[*i].0 == name) {
                Some(i) => {
                    next = i + 1;
                    let v = p.read(&fields[i].1);
                    read[i] = Some(v.map_err(|e| format!("member `{name}`: {e}"))?);
                    Ok(())
                }
                None => p.skip(),
            }
        })?;
        let value = |((name, node), v): (&&'n Field, Option<V>)| match v {
            Some(v) => Ok((name.as_str(), v)),
            None if node.is_option() => Ok((name.as_str(), V::of_ctor(0, Vec::new()))),
            None => Err(format!("no member `{name}`")),
        };
        fields.iter().zip(read).map(value).collect()
    }

    fn fail<T>(&self, what: &str) -> R<T> {
        Err(format!("column {}: {what}", self.at + 1))
    }

    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }

    fn skip_space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, b: u8) -> bool {
        self.skip_space();
        let eaten = self.peek() == Some(b);
        self.at += usize::from(eaten);
        eaten
    }

    fn word(&mut self, word: &str) -> bool {
        let met = self.text[self.at..].starts_with(word);
        self.at += if met { word.len() } else { 0 };
        met
    }

    /// Read a value of any kind and leave it out.
    fn skip(&mut self) -> R<()> {
        self.skip_space();
        match self.peek() {
            Some(b'{') => self.object(&mut |p, _| p.skip()),
            Some(b'[') => self.nested(b']', &mut Self::skip),
            Some(b'"') => self.string().map(drop),
            Some(b'-' | b'0'..=b'9') => self.number().map(drop),
            _ if ["true", "false", "null"].iter().any(|w| self.word(w)) => Ok(()),
            _ => self.fail("not a JSON value"),
        }
    }

    /// Read an object, each of its members' values by `member`, given its name.
    fn object(&mut self, member: &mut dyn FnMut(&mut Self, &str) -> R<()>) -> R<()> {
        self.skip_space();
        if self.peek() != Some(b'{') {
            return self.fail("not an object");
        }
        let mut names = Vec::new();
        self.nested(b'}', &mut |p| {
            p.skip_space();
            if p.peek() != Some(b'"') {
                return p.fail("a member name");
            }
            let name = p.string()?;
            if !p.eat(b':') {
                return p.fail("`:` after a member name");
            }
            member(p, &name)?;
            names.push(name);
            Ok(())
        })?;
        names.sort_unstable();
        match names.windows(2).find(|w| w[0] == w[1]) {
            Some(w) => Err(format!("member `{}` twice", w[0])),
            None => Ok(()),
        }
    }

    /// Read the elements between the bracket at hand and `close`, each by `element`.
    fn nested(&mut self, close: u8, element: &mut dyn FnMut(&mut Self) -> R<()>) -> R<()> {
        if self.open == DEPTH {
            return self.fail(&format!("the record nests more than {DEPTH} levels deep"));
        }
        self.open += 1;
        self.at += 1;
        if !self.eat(close) {
            element(self)?;
            while self.eat(b',') {
                element(self)?;
            }
            if !self.eat(close) {
                return self.fail(&format!("`,` or `{}`", char::from(close)));
            }
        }
        self.open -= 1;
        Ok(())
    }

    fn digits(&mut self) -> R<()> {
        let from = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        match self.at > from {
            true => Ok(()),
            false => self.fail("a digit"),
        }
    }

    fn number(&mut self) -> R<&'t str> {
        let from = self.at;
        self.word("-");
        if !self.word("0") {
            self.digits()?;
        }
        if self.word(".") {
            self.digits()?;
        }
        if self.word("e") || self.word("E") {
            let _ = self.word("+") || self.word("-");
            self.digits()?;
        }
        Ok(&self.text[from..self.at])
    }

    fn string(&mut self) -> R<Cow<'t, str>> {
        self.at += 1;
        let mut out = Cow::Borrowed("");
        loop {
            let rest = &self.text[self.at..];
            let plain = rest
                .bytes()
                .position(|b| b < 0x20 || matches!(b, b'"' | b'\\'));
            let plain = plain.unwrap_or(rest.len());
            self.at += plain;
            match &mut out {
                Cow::Borrowed("") => out = Cow::Borrowed(&rest[..plain]),
                out => out.to_mut().push_str(&rest[..plain]),
            }
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(out);
                }
                Some(b'\\') => {
                    self.at += 1;
                    let c = self.escape()?;
                    out.to_mut().push(c);
                }
                Some(_) => return self.fail("a control character in a string"),
                None => return self.fail("an unclosed string"),
            }
        }
    }

    fn escape(&mut self) -> R<char> {
        let Some(e) = self.peek() else {
            return self.fail("an unfinished escape");
        };
        self.at += 1;
        Ok(match e {
            b'"' => '"',
            b'\\' => '\\',
            b'/' => '/',
            b'b' => '\u{8}',
            b'f' => '\u{c}',
            b'n' => '\n',
            b'r' => '\r',
            b't' => '\t',
            b'u' => {
                let hi = self.hex4()?;
                let code = if (0xd800..0xdc00).contains(&hi) {
                    if !self.text[self.at..].starts_with("\\u") {
                        return self.fail("a lone surrogate");
                    }
                    self.at += 2;
                    let lo = self.hex4()?;
                    if !(0xdc00..0xe000).contains(&lo) {
                        return self.fail("a lone surrogate");
                    }
                    0x10000 + ((hi - 0xd800) << 10) + (lo - 0xdc00)
                } else {
                    hi
                };
                match char::from_u32(code) {
                    Some(c) => c,
                    None => return self.fail("a lone surrogate"),
                }
            }
            _ => return self.fail("an unknown escape"),
        })
    }

    fn hex4(&mut self) -> R<u32> {
        let digits = self.text.get(self.at..self.at + 4).unwrap_or_default();
        match u32::from_str_radix(digits, 16) {
            Ok(n) if digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_hexdigit()) => {
                self.at += 4;
                Ok(n)
            }
            _ => self.fail("four hex digits after `\\u`"),
        }
    }
}
