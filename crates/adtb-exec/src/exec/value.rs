use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, LazyLock};

use adtb_lang::schema::ctor;

use super::memory::{Footprint, shared};
use super::{Broken, Error};

/// An `F32` with `-0.0` replaced by `0.0` and every NaN by one NaN, ordered with NaN greatest.
#[derive(Clone, Copy, Debug)]
pub struct F32(f32);

/// An `F64` with `-0.0` replaced by `0.0` and every NaN by one NaN, ordered with NaN greatest.
#[derive(Clone, Copy, Debug)]
pub struct F64(f64);

impl F32 {
    pub fn new(x: f32) -> F32 {
        if x.is_nan() {
            F32(f32::NAN)
        } else {
            F32(x + 0.0)
        }
    }

    pub fn get(self) -> f32 {
        self.0
    }
}

impl F64 {
    pub fn new(x: f64) -> F64 {
        if x.is_nan() {
            F64(f64::NAN)
        } else {
            F64(x + 0.0)
        }
    }

    pub fn get(self) -> f64 {
        self.0
    }
}

fn float_cmp(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        (false, false) => a.partial_cmp(&b).expect("two numbers compare"),
    }
}

impl PartialEq for F32 {
    fn eq(&self, other: &F32) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for F32 {}

impl PartialOrd for F32 {
    fn partial_cmp(&self, other: &F32) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for F32 {
    fn cmp(&self, other: &F32) -> Ordering {
        float_cmp(f64::from(self.0), f64::from(other.0))
    }
}

impl Hash for F32 {
    fn hash<H: Hasher>(&self, h: &mut H) {
        self.0.to_bits().hash(h);
    }
}

impl PartialEq for F64 {
    fn eq(&self, other: &F64) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for F64 {}

impl PartialOrd for F64 {
    fn partial_cmp(&self, other: &F64) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for F64 {
    fn cmp(&self, other: &F64) -> Ordering {
        float_cmp(self.0, other.0)
    }
}

impl Hash for F64 {
    fn hash<H: Hasher>(&self, h: &mut H) {
        self.0.to_bits().hash(h);
    }
}

/// A value of the language, as the executor computes with it.
///
/// Invariants:
/// - Every integer type's value is an `Int`, every `Key r.S` the value of its key fields, and
///   every newtype its representation's value.
/// - A `Ctor` is a value of a declared sum, a declared record included, its fields the sum's
///   header fields then the constructor's own, each in declaration order; or of an anonymous sum
///   or a tag type, its constructor in name order and its fields sorted by name.
/// - A `Record` is an anonymous record, its fields sorted by name.
/// - A `Decimal` is its unscaled digits; its scale is its type's.
/// - Values of one ordered type compare by the language's order, except decimals of different
///   scales, which only the comparison primitives compare.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Val {
    Int(i64),
    F32(F32),
    F64(F64),
    Decimal(i128),
    Text(Arc<str>),
    Bytes(Arc<[u8]>),
    SortKey(Arc<[u8]>),
    Instant(i64),
    Date(i32),
    Time(i64),
    DateTime(i64),
    Zoned {
        local: i64,
        zone: Arc<str>,
    },
    Duration(i64),
    Period {
        months: i32,
        days: i32,
    },
    Ctor(u32, Arc<[Val]>),
    Record(Arc<[Val]>),
    Set(Arc<BTreeSet<Val>>),
    /// A final result in its presented order.
    List(Arc<[Val]>),
    /// A fresh value not yet drawn, at the type of the `Fresh` it stands for: its occurrence's
    /// number and the values of the variables bound around it.
    Placeholder {
        occurrence: u32,
        scope: Arc<[Val]>,
    },
}

static NO_FIELDS: LazyLock<Arc<[Val]>> = LazyLock::new(|| Arc::from(Vec::new()));
static EMPTY_SET: LazyLock<Arc<BTreeSet<Val>>> = LazyLock::new(|| Arc::new(BTreeSet::new()));

impl Val {
    /// Returns the nullary constructor `ctor`.
    pub fn tag(ctor: u32) -> Val {
        Val::Ctor(ctor, NO_FIELDS.clone())
    }

    pub fn ctor(ctor: u32, fields: Vec<Val>) -> Val {
        if fields.is_empty() {
            return Val::tag(ctor);
        }
        Val::Ctor(ctor, Arc::from(fields))
    }

    pub fn record(fields: Vec<Val>) -> Val {
        Val::Record(Arc::from(fields))
    }

    pub fn bool(b: bool) -> Val {
        Val::tag(ctor::bool(b))
    }

    pub fn none() -> Val {
        Val::tag(ctor::NONE)
    }

    pub fn some(v: Val) -> Val {
        Val::ctor(ctor::SOME, vec![v])
    }

    pub fn empty_set() -> Val {
        Val::Set(EMPTY_SET.clone())
    }

    pub fn set(elems: BTreeSet<Val>) -> Val {
        if elems.is_empty() {
            return Val::empty_set();
        }
        Val::Set(Arc::new(elems))
    }

    pub fn text(t: &str) -> Val {
        if unicode_normalization::is_nfc(t) {
            Val::Text(Arc::from(t))
        } else {
            Val::Text(Arc::from(super::prim::unicode::nfc(t)))
        }
    }

    /// Returns whether this is `True`.
    ///
    /// Errors:
    /// - It is not a `Bool`.
    pub fn truth(&self) -> Result<bool, Error> {
        match self {
            Val::Ctor(c @ (ctor::FALSE | ctor::TRUE), fs) if fs.is_empty() => Ok(*c == ctor::TRUE),
            v => Err(mistyped("a Bool", v)),
        }
    }

    /// Returns the constructor of a constructor value.
    ///
    /// Errors:
    /// - It is not a constructor value.
    pub fn ctor_of(&self) -> Result<u32, Error> {
        match self {
            Val::Ctor(c, _) => Ok(*c),
            v => Err(mistyped("a constructor value", v)),
        }
    }

    /// Returns the fields of a constructor value or a record.
    ///
    /// Errors:
    /// - It is neither a constructor value nor a record.
    pub fn fields(&self) -> Result<&[Val], Error> {
        match self {
            Val::Ctor(_, fs) | Val::Record(fs) => Ok(fs),
            v => Err(mistyped("a value with fields", v)),
        }
    }

    /// Errors:
    /// - It is not a set.
    pub fn as_set(&self) -> Result<&BTreeSet<Val>, Error> {
        match self {
            Val::Set(s) => Ok(s),
            v => Err(mistyped("a set", v)),
        }
    }

    /// Errors:
    /// - It is not a text.
    pub fn as_text(&self) -> Result<&str, Error> {
        match self {
            Val::Text(t) => Ok(t),
            v => Err(mistyped("a Text", v)),
        }
    }

    /// Errors:
    /// - It is not an integer.
    pub fn int(&self) -> Result<i64, Error> {
        match self {
            Val::Int(i) => Ok(*i),
            v => Err(mistyped("an integer", v)),
        }
    }

    /// Add to `out` each placeholder the value holds, a placeholder's scope not searched.
    pub fn placeholders(&self, out: &mut BTreeSet<Val>) {
        match self {
            Val::Placeholder { .. } => {
                out.insert(self.clone());
            }
            Val::Ctor(_, fs) | Val::Record(fs) | Val::List(fs) => {
                fs.iter().for_each(|v| v.placeholders(out));
            }
            Val::Set(s) => s.iter().for_each(|v| v.placeholders(out)),
            _ => {}
        }
    }

    /// Returns the bytes the value is charged where it takes a slot of its own size.
    pub fn size(&self) -> usize {
        size_of::<Val>() + self.footprint()
    }
}

impl Footprint for Val {
    fn footprint(&self) -> usize {
        match self {
            Val::Text(t) | Val::Zoned { zone: t, .. } => shared(t.len()),
            Val::Bytes(b) | Val::SortKey(b) => shared(b.len()),
            Val::Ctor(_, fs) if fs.is_empty() => 0,
            Val::Ctor(_, fs)
            | Val::Record(fs)
            | Val::List(fs)
            | Val::Placeholder { scope: fs, .. } => shared(size_of_val(&**fs)) + fs.footprint(),
            Val::Set(s) if s.is_empty() => 0,
            Val::Set(s) => shared(size_of_val(&**s)) + s.footprint(),
            _ => 0,
        }
    }
}

pub(crate) fn mistyped(want: &'static str, v: &Val) -> Error {
    Broken::Mistyped {
        want,
        found: v.clone(),
    }
    .into()
}

impl std::fmt::Display for Val {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let list = |f: &mut std::fmt::Formatter<'_>, vs: &mut dyn Iterator<Item = &Val>| {
            f.write_str("(")?;
            for (at, v) in vs.enumerate() {
                if at > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{v}")?;
            }
            f.write_str(")")
        };
        match self {
            Val::Int(n) => write!(f, "{n}"),
            Val::F32(x) => write!(f, "{}", x.get()),
            Val::F64(x) => write!(f, "{}", x.get()),
            Val::Decimal(n) => write!(f, "decimal {n}"),
            Val::Text(t) => write!(f, "`{t}`"),
            Val::Bytes(b) => write!(f, "bytes {}", crate::key::hex(b)),
            Val::SortKey(b) => write!(f, "sort key {}", crate::key::hex(b)),
            Val::Instant(t) => write!(f, "instant {t}"),
            Val::Date(d) => write!(f, "date {d}"),
            Val::Time(t) => write!(f, "time {t}"),
            Val::DateTime(t) => write!(f, "date-time {t}"),
            Val::Zoned { local, zone } => write!(f, "date-time {local} in `{zone}`"),
            Val::Duration(d) => write!(f, "duration {d}"),
            Val::Period { months, days } => write!(f, "period of {months} months {days} days"),
            Val::Ctor(c, fields) => {
                write!(f, "constructor {c} of ")?;
                list(f, &mut fields.iter())
            }
            Val::Record(fields) => list(f, &mut fields.iter()),
            Val::Set(items) => {
                f.write_str("the set ")?;
                list(f, &mut items.iter())
            }
            Val::List(items) => {
                f.write_str("the list ")?;
                list(f, &mut items.iter())
            }
            Val::Placeholder { occurrence, .. } => write!(f, "fresh value {occurrence}"),
        }
    }
}
