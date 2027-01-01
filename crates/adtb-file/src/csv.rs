//! CSV files of RFC 4180 with a header row, columns matched by name.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

use adtb_lang::textual::{PrintError, Textual};

use crate::flat::{Column, Field, Flat, Make, Node, Tag, named};

/// A cell, by its place from its record's start, its quotes left out.
#[derive(Clone, Debug)]
pub(crate) struct Cell {
    text: Range<usize>,
    quoted: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum State {
    #[default]
    Start,
    Plain,
    Quoted,
    /// Past a quote that ends a quoted cell unless another follows it.
    Closed,
    /// Past the fault, in search of the line's end.
    Faulty,
}

/// The cells of the record in hand, read as its bytes arrive.
#[derive(Debug, Default)]
pub(crate) struct Cells {
    cells: Vec<Cell>,
    /// The most cells kept, and how many there are.
    most: usize,
    pub(crate) count: usize,
    state: State,
    /// Where the cell in hand starts.
    from: usize,
    /// How many bytes of the record are read.
    seen: usize,
    /// What makes the record no CSV, and where.
    pub(crate) fault: Option<(usize, &'static str)>,
}

impl Cells {
    /// Returns what keeps the first `most` cells of a record and counts them all.
    pub(crate) fn new(most: usize) -> Cells {
        Cells {
            most,
            ..Cells::default()
        }
    }

    /// Read on in `record`, which holds the record from its first byte. Returns where it ends,
    /// `None` when `record` ends first. A line feed and a carriage return each end a record.
    pub(crate) fn end(&mut self, record: &[u8]) -> Option<usize> {
        use State as S;
        while let Some(&b) = record.get(self.seen) {
            match (self.state, b) {
                (S::Quoted, _) => {
                    let rest = &record[self.seen..];
                    match rest.iter().position(|b| *b == b'"') {
                        Some(i) => (self.seen, self.state) = (self.seen + i, S::Closed),
                        None => self.seen = record.len() - 1,
                    }
                }
                (_, b'\n' | b'\r') => {
                    self.close();
                    return Some(self.seen);
                }
                (S::Faulty, _) => {}
                (S::Start, b'"') => (self.from, self.state) = (self.seen + 1, S::Quoted),
                (S::Closed, b'"') => self.state = S::Quoted,
                (_, b',') => {
                    self.close();
                    (self.from, self.state) = (self.seen + 1, S::Start);
                }
                (S::Closed, _) => self.fail("a quoted cell ends before its separator"),
                (_, b'"') => self.fail("a quote inside an unquoted cell"),
                _ => self.state = S::Plain,
            }
            self.seen += 1;
        }
        None
    }

    fn fail(&mut self, why: &'static str) {
        self.state = State::Faulty;
        self.fault = Some((self.seen, why));
    }

    /// End the cell in hand where the bytes read end.
    pub(crate) fn close(&mut self) {
        let quoted = self.state == State::Closed;
        self.count += 1;
        if self.count <= self.most {
            self.cells.push(Cell {
                text: self.from..self.seen - usize::from(quoted),
                quoted,
            });
        }
    }

    /// Returns where the quote opens of the quoted cell the bytes read end in, and whether their
    /// last quote may end it.
    pub(crate) fn quoted(&self) -> Option<(usize, bool)> {
        match self.state {
            State::Quoted => Some((self.from - 1, false)),
            State::Closed => Some((self.from - 1, true)),
            State::Start | State::Plain | State::Faulty => None,
        }
    }
}

/// Returns the text of `cell` of `record`.
fn text<'r>(record: &'r str, cell: &Cell) -> Cow<'r, str> {
    let text = &record[cell.text.clone()];
    match cell.quoted && text.contains('"') {
        true => text.replace("\"\"", "\"").into(),
        false => text.into(),
    }
}

/// Which cell of a record holds each column of a map.
#[derive(Debug)]
pub(crate) struct Header {
    at: Vec<Option<usize>>,
    pub(crate) cells: usize,
}

impl Header {
    /// Returns the header `record` writes, of `count` cells. Fail when it names a column of `flat` twice.
    pub(crate) fn of(flat: &Flat, record: &str, count: usize) -> Result<Header, String> {
        let mut all = Cells::new(count);
        if all.end(record.as_bytes()).is_none() {
            all.close();
        }
        let columns: BTreeMap<&str, usize> = (flat.columns.iter().map(|c| c.name.as_str()))
            .zip(0..)
            .collect();
        let mut at = vec![None; flat.columns.len()];
        for (i, cell) in all.cells.iter().enumerate() {
            let name = text(record, cell);
            if let Some(&c) = columns.get(&*name)
                && at[c].replace(i).is_some()
            {
                return Err(format!("the header names column `{name}` twice"));
            }
        }
        Ok(Header { at, cells: count })
    }

    /// Returns whether an empty line is a record, which holds `None`.
    pub(crate) fn empty_is_none(&self, flat: &Flat) -> bool {
        self.cells == 1
            && self
                .at
                .iter()
                .zip(&flat.columns)
                .any(|(at, c)| at.is_some() && c.null)
    }
}

/// A record of a file, its cells found by `header`.
pub(crate) struct Row<'r> {
    pub(crate) flat: &'r Flat,
    pub(crate) header: &'r Header,
    pub(crate) record: &'r str,
    pub(crate) cells: &'r Cells,
}

impl Row<'_> {
    pub(crate) fn value<V: Textual>(&self) -> Result<V, String> {
        if self.cells.count != self.header.cells {
            return Err(format!(
                "the record has {} fields and the header {}",
                self.cells.count, self.header.cells
            ));
        }
        self.read(&self.flat.root)
    }

    fn name(&self, column: usize) -> &str {
        &self.flat.columns[column].name
    }

    fn text(&self, column: usize) -> Result<Cow<'_, str>, String> {
        match self.header.at[column] {
            Some(i) => Ok(text(self.record, &self.cells.cells[i])),
            None => Err(format!("the file has no column `{}`", self.name(column))),
        }
    }

    /// Returns the first of `columns` the file has whose cell is not empty and unquoted.
    fn set(&self, mut columns: Range<usize>) -> Option<usize> {
        columns.find(|c| {
            self.header.at[*c].is_some_and(|i| {
                let cell = &self.cells.cells[i];
                cell.quoted || !cell.text.is_empty()
            })
        })
    }

    fn fields<'n, V: Textual>(
        &self,
        fields: impl Iterator<Item = &'n Field>,
    ) -> Result<Vec<(&'n str, V)>, String> {
        fields
            .map(|(n, node)| Ok((n.as_str(), self.read(node)?)))
            .collect()
    }

    fn read<V: Textual>(&self, node: &Node) -> Result<V, String> {
        let within = |c: usize, e: String| format!("column `{}`: {e}", self.name(c));
        Ok(match node {
            Node::Cell(c, of) => of.read(&self.text(*c)?).map_err(|e| within(*c, e))?,
            Node::Key(value) => V::of_key(self.read(value)?),
            Node::Fields(fs, make) => make.value(self.fields(fs.iter())?),
            Node::Sum {
                text: Some((c, of)),
                ..
            } if self.header.at[*c].is_some() => {
                of.read(&self.text(*c)?).map_err(|e| within(*c, e))?
            }
            Node::Sum {
                tag,
                header,
                ctors,
                option,
                ..
            } => {
                let c = match tag {
                    Tag::Only => 0,
                    Tag::Null(columns) => self.set(columns.clone()).is_some().into(),
                    Tag::Column(c) if *option && self.header.at[*c].is_none() => 0,
                    Tag::Column(c) => named(ctors, &self.text(*c)?).map_err(|e| within(*c, e))?,
                };
                for (_, other) in (0..).zip(ctors).filter(|(i, _)| *i != c) {
                    if let Some(set) = self.set(other.columns.clone()) {
                        let name = &ctors[c as usize].name;
                        return Err(within(set, format!("it is set but the tag is `{name}`")));
                    }
                }
                let own = &ctors[c as usize].fields;
                V::of_ctor(c, self.fields(header.iter().chain(own))?)
            }
        })
    }
}

/// The lines of a CSV file of rows of `flat`.
#[derive(Debug)]
pub struct Writer<'f> {
    pub flat: &'f Flat,
    /// Whether a value-level sum is written as a text cell.
    pub sums_text: bool,
}

/// What takes a column and its cell, `None` for an empty one.
type Emit<'e> = dyn FnMut(&Column, Option<&str>) + 'e;

impl Writer<'_> {
    /// Returns the line that names the columns, or that holds `row`.
    pub fn line<V: Textual>(&self, row: Option<&V>) -> Result<String, PrintError> {
        let mut out = String::new();
        self.walk(&self.flat.root, row, &mut |column, cell| {
            let cell = row.map_or(Some(column.name.as_str()), |_| cell);
            match cell {
                Some(t) if t.is_empty() || t.contains([',', '"', '\n', '\r']) => {
                    out.push('"');
                    out.push_str(&t.replace('"', "\"\""));
                    out.push('"');
                }
                cell => out.push_str(cell.unwrap_or_default()),
            }
            out.push(',');
        })?;
        out.pop();
        out.push('\n');
        Ok(out)
    }

    /// Write the cells of `fields`, whose values are the next of `vs`.
    fn walk_all<'v, V: Textual + 'v>(
        &self,
        fields: &[Field],
        vs: &mut dyn Iterator<Item = &'v V>,
        emit: &mut Emit<'_>,
    ) -> Result<(), PrintError> {
        (fields.iter()).try_for_each(|(_, n)| self.walk(n, vs.next(), emit))
    }

    fn walk<V: Textual>(
        &self,
        node: &Node,
        v: Option<&V>,
        emit: &mut Emit<'_>,
    ) -> Result<(), PrintError> {
        let columns = &self.flat.columns;
        match node {
            Node::Cell(c, of) => {
                let cell = v.map(|v| of.write(v)).transpose()?;
                emit(&columns[*c], cell.as_deref());
                Ok(())
            }
            Node::Key(value) => self.walk(value, v.and_then(V::key), emit),
            Node::Fields(fs, make) => {
                let v = match make {
                    Make::Key => v.and_then(V::key),
                    Make::Record | Make::Declared => v,
                };
                self.walk_all(fs, &mut v.and_then(V::fields).into_iter().flatten(), emit)
            }
            Node::Sum {
                text: Some((c, of)),
                ..
            } if self.sums_text => {
                let cell = v.map(|v| of.write(v)).transpose()?;
                emit(&columns[*c], cell.as_deref());
                Ok(())
            }
            Node::Sum {
                tag, header, ctors, ..
            } => {
                let c = v.and_then(V::ctor);
                let mut vs = v.and_then(V::fields).into_iter().flatten();
                self.walk_all(header, &mut vs, emit)?;
                if let Tag::Column(at) = tag {
                    emit(
                        &columns[*at],
                        c.and_then(|c| ctors.get(c as usize))
                            .map(|c| c.name.as_str()),
                    );
                }
                (0..).zip(ctors).try_for_each(|(i, k)| match c {
                    Some(c) if c == i => self.walk_all(&k.fields, &mut vs, emit),
                    _ => self.walk_all::<V>(&k.fields, &mut None.into_iter(), emit),
                })
            }
        }
    }
}
