//! Rows of stored values a `raw` step writes into a heap, past every check.

use adtb::key::{F64, Value};

/// Returns the rows `body` states, one per line, or why a line does not read.
pub(super) fn rows(body: &str) -> Result<Vec<Vec<Value>>, String> {
    body.lines()
        .map(|line| {
            let mut r = Reader { rest: line.trim() };
            let row = r.values(None)?;
            match r.rest {
                "" => Ok(row),
                rest => Err(format!("`{rest}` follows the row `{line}`")),
            }
        })
        .collect()
}

struct Reader<'a> {
    rest: &'a str,
}

impl Reader<'_> {
    /// Returns the values up to `close`, or up to the end with none, separated by `, `.
    fn values(&mut self, close: Option<char>) -> Result<Vec<Value>, String> {
        let mut out = Vec::new();
        loop {
            if close.is_some_and(|c| self.rest.starts_with(c)) && out.is_empty() {
                break;
            }
            out.push(self.value()?);
            if self.take(", ") {
                continue;
            }
            break;
        }
        if let Some(c) = close
            && !self.take(&c.to_string())
        {
            return Err(self.unclosed(c));
        }
        Ok(out)
    }

    fn value(&mut self) -> Result<Value, String> {
        let name_len = self.rest.find('(').ok_or_else(|| self.no_value())?;
        let name = &self.rest[..name_len];
        self.rest = &self.rest[name_len + 1..];
        let v = match name {
            "Text" => Value::Text(self.text()?),
            "Sum" => {
                let ctor = self.number()?;
                if !self.take(", [") {
                    return Err(self.no_value());
                }
                let fields = self.values(Some(']'))?;
                Value::Sum { ctor, fields }
            }
            "Record" => {
                if !self.take("[") {
                    return Err(self.no_value());
                }
                Value::Record(self.values(Some(']'))?)
            }
            "Bytes" => Value::Bytes(self.hex()?),
            "F64" => {
                let x: f64 = self.word().parse().map_err(|e| format!("{e}"))?;
                Value::F64(F64::new(x))
            }
            "I8" => Value::I8(self.number()?),
            "I16" => Value::I16(self.number()?),
            "I32" => Value::I32(self.number()?),
            "I64" => Value::I64(self.number()?),
            "Decimal" => Value::Decimal(self.number()?),
            "Instant" => Value::Instant(self.number()?),
            "Date" => Value::Date(self.number()?),
            "Time" => Value::Time(self.number()?),
            "DateTime" => Value::DateTime(self.number()?),
            "Duration" => Value::Duration(self.number()?),
            other => return Err(format!("`{other}` is no stored value")),
        };
        if self.take(")") {
            Ok(v)
        } else {
            Err(self.unclosed(')'))
        }
    }

    fn unclosed(&self, close: char) -> String {
        match self.rest {
            "" => format!("the line ends before `{close}`"),
            rest => format!("`{rest}` stands where `{close}` closes"),
        }
    }

    fn no_value(&self) -> String {
        format!("`{}` is no stored value", self.rest)
    }

    /// Returns the text up to the next `,`, `)` or `]`, leaving the rest at it.
    fn word(&mut self) -> &str {
        let end = self.rest.find([',', ')', ']']).unwrap_or(self.rest.len());
        let (word, rest) = self.rest.split_at(end);
        self.rest = rest;
        word
    }

    fn number<T: std::str::FromStr>(&mut self) -> Result<T, String> {
        let word = self.word();
        word.parse().map_err(|_| format!("`{word}` is no number"))
    }

    /// Returns the bytes of the hex digits up to the next `,`, `)` or `]`, two per byte.
    fn hex(&mut self) -> Result<Vec<u8>, String> {
        let word = self.word();
        let odd = || format!("`{word}` is no even run of hex digits");
        if !word.len().is_multiple_of(2) {
            return Err(odd());
        }
        (0..word.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(word.get(i..i + 2).ok_or_else(odd)?, 16).map_err(|_| odd()))
            .collect()
    }

    /// Returns the quoted text that starts the rest, `\"` and `\\` its escapes.
    fn text(&mut self) -> Result<String, String> {
        let start = self.rest;
        let unquoted = || format!("`{start}` is no quoted text");
        let mut chars = start.strip_prefix('"').ok_or_else(unquoted)?.char_indices();
        let mut out = String::new();
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    self.rest = &start[i + 2..];
                    return Ok(out);
                }
                '\\' => match chars.next().ok_or_else(unquoted)?.1 {
                    e @ ('"' | '\\') => out.push(e),
                    e => return Err(format!("`\\{e}` is no escape of quoted text")),
                },
                c => out.push(c),
            }
        }
        Err(unquoted())
    }

    /// Returns whether the rest starts with `prefix`, moving past it when it does.
    fn take(&mut self, prefix: &str) -> bool {
        match self.rest.strip_prefix(prefix) {
            Some(rest) => {
                self.rest = rest;
                true
            }
            None => false,
        }
    }
}
