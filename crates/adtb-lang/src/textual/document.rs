use std::collections::BTreeSet;

use super::cursor::Reader;
use super::read::ParseError;
use super::{Form, PrintError, Textual, print};
use crate::ast::{Ident, QName};
use crate::resolve::{Visible, lookup_relation};
use crate::schema::Schema;
use crate::span::Span;
use crate::types::RelId;

/// The first line of a versioned document: the edition of the textual syntax and the schema
/// version, with its hash, that its names are written at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub edition: String,
    pub version: u64,
    pub hash: String,
}

/// A text document holding rows of one relation variable. A document with no header is written
/// at the reader's version.
#[derive(Clone, Debug, PartialEq)]
pub struct Document<V> {
    pub header: Option<Header>,
    pub relation: RelId,
    pub rows: BTreeSet<V>,
}

impl Reader<'_> {
    fn header(&mut self) -> Result<Header, ParseError> {
        self.ws();
        let start = self.mark();
        let year = self.some_digits()?;
        if !self.glued("-") {
            return self.fail("expected an edition, `YYYY-MM`");
        }
        let month = self.some_digits()?;
        if year.len() != 4 || month.len() != 2 {
            return self.fail_at(start, "expected an edition, `YYYY-MM`");
        }
        let edition = self.since(&start).to_string();
        if self.ident()? != "pins" {
            return self.fail("expected `pins`");
        }
        self.ws();
        let at = self.mark();
        let version = (self.some_digits()?.parse())
            .or_else(|_| self.fail_at(at, "a version out of range"))?;
        self.expect("(")?;
        let at = self.mark();
        let hash = self.run(|c| c.is_ascii_hexdigit()).to_string();
        if hash.len() != 64 {
            return self.fail_at(at, "expected a hash of 64 hex digits");
        }
        self.expect(")")?;
        Ok(Header {
            edition,
            version,
            hash,
        })
    }
}

/// Read a document: an optional header line `text EDITION pins VERSION (HASH)`, then
/// `data RELATION`, then the rows of the relation in the textual syntax, in any order. An
/// unqualified relation name resolves as in ad hoc text.
pub fn read_document<V: Textual>(schema: &Schema, text: &str) -> Result<Document<V>, ParseError> {
    let mut r = Reader::new(text);
    r.ws();
    let at = r.mark();
    let mut header = None;
    if r.ident()? == "text" {
        header = Some(r.header()?);
    } else {
        r.reset(at);
    }
    if r.ident()? != "data" {
        return r.fail("expected `data`");
    }
    let at = r.mark();
    let ident = |text: &str| Ident {
        text: text.to_string(),
        span: Span::default(),
    };
    let first = ident(r.ident()?);
    let name = if r.glued("::") {
        QName {
            module: Some(first),
            name: ident(r.ident()?),
        }
    } else {
        QName {
            module: None,
            name: first,
        }
    };
    let rel = match lookup_relation(schema, &Visible::all(schema), &name) {
        Ok(rel) => rel,
        Err(e) => return r.fail_at(at, e.to_string()),
    };
    let form = Form::of(schema, &schema.relation(rel).elem);
    let mut rows = BTreeSet::new();
    while !r.at_end() {
        rows.insert(r.value(&form)?);
    }
    Ok(Document {
        header,
        relation: rel,
        rows,
    })
}

/// Returns `doc` as text: its header, its `data` line, and one row per line in ascending order.
pub fn print_document<V: Textual>(
    schema: &Schema,
    doc: &Document<V>,
) -> Result<String, PrintError> {
    let r = schema.relation(doc.relation);
    let form = Form::of(schema, &r.elem);
    let mut out = String::new();
    if let Some(h) = &doc.header {
        out.push_str(&format!(
            "text {} pins {} ({})\n",
            h.edition, h.version, h.hash
        ));
    }
    out.push_str(&format!(
        "data {}::{}\n",
        schema.module(r.module).name,
        r.name
    ));
    for row in &doc.rows {
        out.push_str(&print(row, &form)?);
        out.push('\n');
    }
    Ok(out)
}
