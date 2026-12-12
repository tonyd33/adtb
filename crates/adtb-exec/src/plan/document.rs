//! A reader of the JSON text [`super::explain::Node::document`] writes.

/// A JSON value.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Json {
    Null,
    /// A number, as its text.
    Number(String),
    Text(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    /// Returns the number this holds when it is a whole number at least 0.
    pub(super) fn whole(&self) -> Option<u64> {
        match self {
            Json::Number(x) => x.parse().ok(),
            _ => None,
        }
    }
}

/// Returns the value `text` holds, `None` when `text` is not one JSON value with nothing after
/// it, or holds a form the writer never writes: `true`, `false`, or a number that is not finite.
pub(super) fn read(text: &str) -> Option<Json> {
    let mut r = Reader {
        b: text.as_bytes(),
        at: 0,
    };
    let v = r.value()?;
    r.space();
    (r.at == r.b.len()).then_some(v)
}

struct Reader<'t> {
    b: &'t [u8],
    at: usize,
}

impl Reader<'_> {
    fn space(&mut self) {
        while self.b.get(self.at).is_some_and(u8::is_ascii_whitespace) {
            self.at += 1;
        }
    }

    fn eat(&mut self, c: u8) -> bool {
        self.space();
        let here = self.b.get(self.at) == Some(&c);
        if here {
            self.at += 1;
        }
        here
    }

    fn value(&mut self) -> Option<Json> {
        self.space();
        match *self.b.get(self.at)? {
            b'n' => {
                let rest = self.b.get(self.at..self.at + 4)?;
                self.at += 4;
                (rest == b"null").then_some(Json::Null)
            }
            b'"' => self.string().map(Json::Text),
            b'[' => {
                self.at += 1;
                let mut xs = Vec::new();
                if self.eat(b']') {
                    return Some(Json::Array(xs));
                }
                loop {
                    xs.push(self.value()?);
                    if self.eat(b']') {
                        return Some(Json::Array(xs));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            b'{' => {
                self.at += 1;
                let mut ms = Vec::new();
                if self.eat(b'}') {
                    return Some(Json::Object(ms));
                }
                loop {
                    self.space();
                    let name = self.string()?;
                    if !self.eat(b':') {
                        return None;
                    }
                    ms.push((name, self.value()?));
                    if self.eat(b'}') {
                        return Some(Json::Object(ms));
                    }
                    if !self.eat(b',') {
                        return None;
                    }
                }
            }
            _ => self.number(),
        }
    }

    fn number(&mut self) -> Option<Json> {
        let start = self.at;
        while self
            .b
            .get(self.at)
            .is_some_and(|c| c.is_ascii_digit() || matches!(c, b'-' | b'+' | b'.' | b'e' | b'E'))
        {
            self.at += 1;
        }
        let t = std::str::from_utf8(&self.b[start..self.at]).ok()?;
        let x = t.parse::<f64>().ok()?;
        x.is_finite().then(|| Json::Number(t.to_string()))
    }

    fn string(&mut self) -> Option<String> {
        if self.b.get(self.at) != Some(&b'"') {
            return None;
        }
        self.at += 1;
        let mut out = Vec::new();
        loop {
            match *self.b.get(self.at)? {
                b'"' => {
                    self.at += 1;
                    return String::from_utf8(out).ok();
                }
                b'\\' => {
                    let c = *self.b.get(self.at + 1)?;
                    self.at += 2;
                    let ch = match c {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let hex =
                                std::str::from_utf8(self.b.get(self.at..self.at + 4)?).ok()?;
                            self.at += 4;
                            char::from_u32(u32::from_str_radix(hex, 16).ok()?)?
                        }
                        _ => return None,
                    };
                    let mut buf = [0u8; 4];
                    out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                }
                c => {
                    out.push(c);
                    self.at += 1;
                }
            }
        }
    }
}
