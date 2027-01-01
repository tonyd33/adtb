//! The map of a row type to the columns and members that hold it. The one map both writes a value
//! and reads it back.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::ops::Range;

use adtb_lang::kernel::FileFormat;
use adtb_lang::schema::{Committed, FieldDef, TypeDefKind, key_ty};
use adtb_lang::textual::{Form, PrintError, Scalar, Textual, parse, print};
use adtb_lang::types::{Base, CtorSet, Ty};
use unicode_normalization::{UnicodeNormalization, is_nfc};

type R<T> = Result<T, String>;
pub(crate) type Field = (String, Node);

/// Where each part of a value of one row type stands in a file.
#[derive(Debug)]
pub struct Flat {
    pub(crate) format: FileFormat,
    pub(crate) root: Node,
    /// Each column a file of the type may have.
    pub(crate) columns: Vec<Column>,
}

#[derive(Clone, Debug)]
pub(crate) struct Column {
    pub(crate) name: String,
    /// Whether an `Option` is `None` where this and its other columns are empty.
    pub(crate) null: bool,
}

#[derive(Debug)]
pub(crate) enum Node {
    Cell(usize, Of),
    Key(Box<Node>),
    Fields(Vec<Field>, Make),
    Sum {
        /// The column of its text cell, which a row's own sum lacks.
        text: Option<(usize, Of)>,
        tag: Tag,
        header: Vec<Field>,
        ctors: Vec<Ctor>,
        option: bool,
    },
}

/// What the text of one cell is.
#[derive(Debug)]
pub(crate) enum Of {
    Text,
    Bool,
    Names(Vec<Ctor>),
    /// The textual syntax, and whether JSON writes it as a number.
    Form(Form, bool),
}

/// What a value of several fields is.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Make {
    Record,
    Declared,
    Key,
}

/// What tells the constructor of a sum.
#[derive(Debug)]
pub(crate) enum Tag {
    Column(usize),
    /// The sum has one constructor.
    Only,
    /// The sum is an `Option` whose `Some` fills one of these columns.
    Null(Range<usize>),
}

#[derive(Debug)]
pub(crate) struct Ctor {
    pub(crate) name: String,
    allowed: bool,
    pub(crate) fields: Vec<Field>,
    pub(crate) columns: Range<usize>,
}

/// Returns the position of the constructor `name` of `ctors`, which the type must allow.
pub(crate) fn named(ctors: &[Ctor], name: &str) -> R<u32> {
    match (0..).zip(ctors).find(|(_, c)| c.name == name) {
        Some((i, c)) if c.allowed => Ok(i),
        Some(_) if !name.is_empty() => {
            Err(format!("constructor `{name}` is not one the type allows"))
        }
        _ => Err(format!("`{name}` is not a constructor")),
    }
}

impl Make {
    pub(crate) fn value<V: Textual>(self, fields: Vec<(&str, V)>) -> V {
        match self {
            Make::Record => V::of_record(fields),
            Make::Declared => V::of_ctor(0, fields),
            Make::Key => V::of_key_fields(fields),
        }
    }
}

impl Of {
    /// Returns the value the text `t` of a cell or a JSON string holds.
    pub(crate) fn read<V: Textual>(&self, t: &str) -> R<V> {
        match self {
            Of::Text => {
                let t = match is_nfc(t) {
                    true => Cow::Borrowed(t),
                    false => Cow::Owned(t.nfc().collect()),
                };
                Ok(V::of_scalar(Scalar::Text(&t), Base::Text))
            }
            Of::Bool if matches!(t, "true" | "false") => Ok(bool(t == "true")),
            Of::Bool => Err(format!("`{t}` is not `true` or `false`")),
            Of::Names(ctors) => Ok(V::of_ctor(named(ctors, t)?, Vec::new())),
            Of::Form(form, _) => parse(t, form).map_err(|e| e.to_string()),
        }
    }

    pub(crate) fn write<'v, V: Textual>(&'v self, v: &'v V) -> Result<Cow<'v, str>, PrintError> {
        let name = |ctors: &'v [Ctor]| v.ctor().and_then(|c| ctors.get(c as usize));
        Ok(match (self, v.scalar(), v.ctor()) {
            (Of::Text, Some(Scalar::Text(t)), _) => t.into(),
            (Of::Bool, _, Some(c)) => if c == 0 { "false" } else { "true" }.into(),
            (Of::Names(ctors), ..) if let Some(c) = name(ctors) => c.name.as_str().into(),
            (Of::Form(form, _), ..) => print(v, form)?.into(),
            _ => {
                return Err(PrintError {
                    message: format!("{v:?} is not a value of its column"),
                });
            }
        })
    }
}

pub(crate) fn bool<V: Textual>(b: bool) -> V {
    V::of_ctor(b.into(), Vec::new())
}

impl Node {
    pub(crate) fn is_option(&self) -> bool {
        matches!(self, Node::Sum { option: true, .. })
    }

    /// Returns whether a value may leave each of its cells empty.
    fn may_be_empty(&self) -> bool {
        match self {
            Node::Cell(..) => false,
            Node::Key(n) => n.may_be_empty(),
            Node::Fields(fs, _) => fs.iter().all(|(_, n)| n.may_be_empty()),
            Node::Sum { tag, .. } => matches!(tag, Tag::Null(_)),
        }
    }
}

fn join(at: &str, name: &str) -> String {
    match at {
        "" => name.to_owned(),
        _ => format!("{at}.{name}"),
    }
}

/// The parts of a sum type.
struct Sum {
    header: Vec<(String, Ty)>,
    ctors: Vec<(String, Vec<(String, Ty)>)>,
    allowed: Option<CtorSet>,
    record: bool,
}

struct Map<'s> {
    schema: &'s Committed,
    columns: Vec<Column>,
}

impl Map<'_> {
    fn column(&mut self, name: &str) -> usize {
        self.columns.push(Column {
            name: name.to_owned(),
            null: false,
        });
        self.columns.len() - 1
    }

    fn fields(&mut self, at: &str, fields: &[(String, Ty)]) -> R<Vec<Field>> {
        let node = |(n, t): &(String, Ty)| Ok((n.clone(), self.node(&join(at, n), t)?));
        fields.iter().map(node).collect()
    }

    /// Returns the sum `ty` is, `None` when it is no sum.
    fn sum(&self, ty: &Ty) -> Option<Sum> {
        match ty {
            Ty::Sum { ctors, sel } => Some(Sum {
                header: Vec::new(),
                ctors: (ctors.iter())
                    .map(|(c, fs)| (c.clone(), fs.to_vec()))
                    .collect(),
                allowed: sel.clone(),
                record: false,
            }),
            Ty::Data { def, args, ctors } => {
                let d = self.schema.ty(*def);
                let TypeDefKind::Sum { record, .. } = d.kind else {
                    return None;
                };
                let fields = |fs: &[FieldDef]| {
                    (fs.iter())
                        .map(|f| (f.name.clone(), f.ty.subst(args)))
                        .collect()
                };
                Some(Sum {
                    header: fields(d.header()),
                    ctors: (d.ctors().iter())
                        .map(|c| (c.name.clone(), fields(&c.fields)))
                        .collect(),
                    allowed: ctors.clone(),
                    record,
                })
            }
            _ => None,
        }
    }

    fn ctor(&self, name: String, allowed: bool, fields: Vec<Field>, from: usize) -> Ctor {
        Ctor {
            allowed: allowed && !name.is_empty(),
            name,
            fields,
            columns: from..self.columns.len(),
        }
    }

    /// Returns the cell that holds the name of one of `ctors`.
    fn names(&self, ctors: Vec<(String, Vec<(String, Ty)>)>, allowed: Option<&CtorSet>) -> Of {
        let ctor = |(i, (name, _)): (u32, (String, _))| {
            let allowed = allowed.is_none_or(|s| s.contains(&i));
            self.ctor(name, allowed, Vec::new(), 0)
        };
        Of::Names((0..).zip(ctors).map(ctor).collect())
    }

    /// Lay out `sum` at `at`, its text cell, if it has one, of form `text`.
    fn tagged(&mut self, at: &str, sum: Sum, text: Option<Of>, option: bool) -> R<Node> {
        let only = text.is_none() && sum.ctors.len() == 1;
        let text = text.map(|of| (self.column(at), of));
        let tag = match only {
            true => Tag::Only,
            false => Tag::Column(self.column(&join(at, "tag"))),
        };
        let header = self.fields(at, &sum.header)?;
        let mut ctors = Vec::new();
        for (i, (name, fields)) in (0..).zip(sum.ctors) {
            let from = self.columns.len();
            let fields = match name.as_str() {
                "" => Vec::new(),
                _ if only => self.fields(at, &fields)?,
                _ => self.fields(&join(at, &name), &fields)?,
            };
            let allowed = sum.allowed.as_ref().is_none_or(|s| s.contains(&i));
            ctors.push(self.ctor(name, allowed, fields, from));
        }
        Ok(Node::Sum {
            text,
            tag,
            header,
            ctors,
            option,
        })
    }

    fn refused<T>(&self, at: &str, ty: &Ty) -> R<T> {
        let ty = self.schema.show_ty(ty);
        Err(match at {
            "" => format!("a row of type `{ty}` has no columns in a file"),
            _ => format!("field `{at}` has type `{ty}`, which has no form in a file"),
        })
    }

    fn node(&mut self, at: &str, ty: &Ty) -> R<Node> {
        let (schema, p) = (self.schema, self.schema.prelude());
        let form = |number| Of::Form(Form::of(schema, ty), number);
        let of = match ty {
            Ty::Base(Base::Text) => Of::Text,
            Ty::Base(b) => {
                use Base as B;
                form(matches!(b, B::I8 | B::I16 | B::I32 | B::F32 | B::F64))
            }
            Ty::Unit => form(false),
            Ty::Key { rel, .. } => {
                return Ok(match key_ty(schema, schema.declared(*rel)) {
                    Ty::Record(fs) => Node::Fields(self.fields(at, &fs)?, Make::Key),
                    one => Node::Key(Box::new(self.node(at, &one)?)),
                });
            }
            Ty::Record(fs) => return Ok(Node::Fields(self.fields(at, fs)?, Make::Record)),
            Ty::Tag(of) => match self.sum(of) {
                Some(s) => self.names(s.ctors, None),
                None => return self.refused(at, ty),
            },
            Ty::Data { def, .. } if *def == p.bool() => Of::Bool,
            Ty::Data { def, .. } if [p.uuid(), p.span()].contains(def) => form(false),
            Ty::Data { def, args, .. } if *def == p.option() => {
                let from = self.columns.len();
                let value = self.node(at, &args[0])?;
                if !value.may_be_empty() {
                    self.columns[from..].iter_mut().for_each(|c| c.null = true);
                    return Ok(Node::Sum {
                        text: None,
                        tag: Tag::Null(from..self.columns.len()),
                        header: Vec::new(),
                        ctors: vec![
                            self.ctor("None".into(), true, Vec::new(), self.columns.len()),
                            self.ctor("Some".into(), true, vec![("value".into(), value)], from),
                        ],
                        option: true,
                    });
                }
                self.columns.truncate(from);
                let sum = self.sum(ty).expect("an `Option` is a sum");
                return self.tagged(at, sum, Some(form(false)), true);
            }
            _ => match self.sum(ty) {
                Some(s) if s.record => {
                    let all = s
                        .header
                        .into_iter()
                        .chain(s.ctors.into_iter().flat_map(|c| c.1));
                    let fields = self.fields(at, &all.collect::<Vec<_>>())?;
                    return Ok(Node::Fields(fields, Make::Declared));
                }
                Some(s) if s.header.is_empty() && s.ctors.iter().all(|c| c.1.is_empty()) => {
                    self.names(s.ctors, s.allowed.as_ref())
                }
                Some(s) => return self.tagged(at, s, Some(form(false)), false),
                None => match ty {
                    Ty::Data { def, args, .. } => match &schema.ty(*def).kind {
                        TypeDefKind::Newtype { base, .. } => {
                            return self.node(at, &base.subst(args));
                        }
                        TypeDefKind::Sum { .. } => return self.refused(at, ty),
                    },
                    _ => return self.refused(at, ty),
                },
            },
        };
        Ok(Node::Cell(self.column(at), of))
    }
}

impl Flat {
    /// Returns the map of the rows of type `ty` in files of `format`, or which field of it has no
    /// form in one.
    pub fn of(schema: &Committed, format: FileFormat, ty: &Ty) -> Result<Flat, String> {
        let columns = Vec::new();
        let mut map = Map { schema, columns };
        let root = match map.sum(ty) {
            Some(sum) if !sum.record => map.tagged("", sum, None, false)?,
            _ => map.node("", ty)?,
        };
        let mut met = BTreeSet::new();
        let twice = (map.columns.iter()).find(|c| !met.insert(c.name.as_str()));
        match twice {
            Some(c) if format == FileFormat::Csv => Err(format!(
                "field `{}` and another field have one column",
                c.name
            )),
            _ if met.is_empty() || met.contains("") => map.refused("", ty),
            _ => Ok(Flat {
                format,
                root,
                columns: map.columns,
            }),
        }
    }
}
