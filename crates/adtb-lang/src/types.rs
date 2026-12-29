//! Define the resolved types and the ids of types, relations, functions and modules.

use std::collections::BTreeSet;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TypeId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RelId(pub u32);

/// What adds a relation variable the migration being applied expects.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Adder {
    /// The operator at this position of the migration.
    Operator(usize),
    /// The inverse at this index of the step at this position of a revert.
    Inverse(usize, usize),
}

/// The relation variable a key type names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RelRef {
    Declared(RelId),
    /// The one a later operator of the migration being applied adds, by what adds it.
    Ahead(Adder),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FnId(pub u32);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ModuleId(pub u32);

/// A constraint of a schema, by its position among the schema's constraints.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConstraintIdx(u32);

impl ConstraintIdx {
    pub(crate) fn at(i: usize) -> ConstraintIdx {
        ConstraintIdx(i as u32)
    }

    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// A row check of a schema, by its position among the schema's checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct CheckIdx(u32);

impl CheckIdx {
    pub(crate) fn at(i: usize) -> CheckIdx {
        CheckIdx(i as u32)
    }

    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// A constraint or a row check of a schema: the two kinds that share the constraint id space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DenialIdx {
    Constraint(ConstraintIdx),
    Check(CheckIdx),
}

/// Constructor indices into a type's declaration order, sorted and distinct.
pub type CtorSet = Vec<u32>;

/// Whether two key selections of a relation are alike, `None` to compare them as written.
pub(crate) type KeysAlike<'a> = dyn Fn(&RelRef, (&KeyCtors, &KeyCtors)) -> Option<bool> + 'a;

/// The constructors a row check's declaration selects. A selection of every constructor ranges
/// over the same rows and reads the same fields as none; the two differ only in the declaration's
/// text.
#[derive(Clone, Debug, PartialEq)]
pub enum CheckScope {
    /// No selection: the check ranges over the type.
    Type,
    /// The constructors the selection names, every one of them when it lists every constructor.
    Named(CtorSet),
}

impl CheckScope {
    /// Returns the constructors the selection names; `None` when there is none.
    pub fn named(&self) -> Option<&CtorSet> {
        match self {
            CheckScope::Type => None,
            CheckScope::Named(cs) => Some(cs),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Base {
    I8,
    I16,
    I32,
    I64,
    Decimal(u8),
    F32,
    F64,
    Text,
    Bytes,
    SortKey,
    Instant,
    Date,
    Time,
    DateTime,
    ZonedDateTime,
    Duration,
    Period,
}

/// The least and greatest values of an integer type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IntRange {
    pub lo: i64,
    pub hi: i64,
}

impl Base {
    pub fn from_name(name: &str) -> Option<Base> {
        Some(match name {
            "I8" => Base::I8,
            "I16" => Base::I16,
            "I32" => Base::I32,
            "I64" => Base::I64,
            "F32" => Base::F32,
            "F64" => Base::F64,
            "Text" => Base::Text,
            "Bytes" => Base::Bytes,
            "SortKey" => Base::SortKey,
            "Instant" => Base::Instant,
            "Date" => Base::Date,
            "Time" => Base::Time,
            "DateTime" => Base::DateTime,
            "ZonedDateTime" => Base::ZonedDateTime,
            "Duration" => Base::Duration,
            "Period" => Base::Period,
            _ => return None,
        })
    }

    pub fn is_ordered(self) -> bool {
        !matches!(self, Base::ZonedDateTime | Base::Period)
    }

    pub fn is_num(self) -> bool {
        matches!(
            self,
            Base::I8 | Base::I16 | Base::I32 | Base::I64 | Base::Decimal(_) | Base::F32 | Base::F64
        )
    }

    /// Returns the range of an integer type.
    pub fn int_range(self) -> Option<IntRange> {
        Some(match self {
            Base::I8 => IntRange {
                lo: i64::from(i8::MIN),
                hi: i64::from(i8::MAX),
            },
            Base::I16 => IntRange {
                lo: i64::from(i16::MIN),
                hi: i64::from(i16::MAX),
            },
            Base::I32 => IntRange {
                lo: i64::from(i32::MIN),
                hi: i64::from(i32::MAX),
            },
            Base::I64 => IntRange {
                lo: i64::MIN,
                hi: i64::MAX,
            },
            _ => return None,
        })
    }

    /// Returns `v` when it is a value of this integer type.
    pub fn fit_int(self, v: i128) -> Option<i64> {
        let IntRange { lo, hi } = self.int_range()?;
        i64::try_from(v).ok().filter(|v| (lo..=hi).contains(v))
    }
}

const DECIMAL_LIMIT: u128 = 10u128.pow(38);

/// Returns whether an unscaled coefficient names a `Decimal`.
pub fn decimal_in_range(coefficient: i128) -> bool {
    coefficient.unsigned_abs() < DECIMAL_LIMIT
}

/// Built-in type and bound names; no type or type parameter may take one.
pub const RESERVED_TYPE_NAMES: &[&str] = &["Set", "Key", "Group", "Eq", "Ord", "Hash", "Num"];

macro_rules! prelude_functions {
    ($($family:ident($ty:ident) { $($v:ident = $name:literal,)* })*) => {
        $(
            #[derive(Clone, Copy, Debug, PartialEq, Eq)]
            pub enum $ty {
                $($v,)*
            }

            impl $ty {
                pub fn name(self) -> &'static str {
                    match self {
                        $($ty::$v => $name,)*
                    }
                }
            }
        )*

        /// A prelude function or built-in form written as a call, by the checker's family of it.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum PreludeFn {
            $($family($ty),)*
        }

        impl PreludeFn {
            /// Returns the function a call of `name` with no module names; `None` when none.
            pub fn named(name: &str) -> Option<PreludeFn> {
                match name {
                    $($($name => Some(PreludeFn::$family($ty::$v)),)*)*
                    _ => None,
                }
            }

            pub fn name(self) -> &'static str {
                match self {
                    $(PreludeFn::$family(f) => f.name(),)*
                }
            }
        }

        /// Prelude functions and built-in forms written as calls; no schema or bundle may declare one.
        pub const PRELUDE_FUNCTIONS: &[&str] = &[$($($name,)*)*];
    };
}

prelude_functions! {
    Span(SpanFn) {
        Span = "span",
        Start = "start",
        End = "end",
        Overlaps = "overlaps",
        Covers = "covers",
    }
    Text(TextFn) {
        Uuid = "uuid",
        Text = "text",
        BytesLen = "bytes_len",
        ScalarLen = "scalar_len",
        GraphemeLen = "grapheme_len",
        Utf8 = "utf8",
        Bytes = "bytes",
    }
    Checked(CheckedFn) {
        Add = "checked_add",
        Sub = "checked_sub",
        Mul = "checked_mul",
        Div = "checked_div",
        Rem = "checked_rem",
        Neg = "checked_neg",
    }
    Decimal(DecimalFn) {
        Div = "div",
        Round = "round",
        Rescale = "rescale",
        Abs = "abs",
    }
    Convert(ConvertFn) {
        I8 = "i8",
        I16 = "i16",
        I32 = "i32",
        I64 = "i64",
        CheckedI8 = "checked_i8",
        CheckedI16 = "checked_i16",
        CheckedI32 = "checked_i32",
        CheckedI64 = "checked_i64",
        Decimal = "decimal",
        CheckedDecimal = "checked_decimal",
        F32 = "f32",
        F64 = "f64",
        CheckedF32 = "checked_f32",
        Unwrap = "unwrap",
        Value = "value",
    }
    String(StringFn) {
        StartsWith = "starts_with",
        EndsWith = "ends_with",
        Contains = "contains",
        Matches = "matches",
        Lower = "lower",
        Upper = "upper",
        Fold = "fold",
        Collate = "collate",
    }
    Time(TimeFn) {
        Micros = "micros",
        Millis = "millis",
        Seconds = "seconds",
        Minutes = "minutes",
        Hours = "hours",
        Days = "days",
        Weeks = "weeks",
        Months = "months",
        Years = "years",
        AddPeriod = "add_period",
        Zoned = "zoned",
        InZone = "in_zone",
        ToInstant = "to_instant",
    }
    Change(ChangeFn) {
        Tag = "tag",
        Print = "print",
        Inserted = "inserted",
        Deleted = "deleted",
        Prior = "prior",
    }
    Aggregate(AggregateFn) {
        Count = "count",
        Sum = "sum",
        Min = "min",
        Max = "max",
        Avg = "avg",
    }
    File(FileFn) {
        Csv = "read_csv",
        Ndjson = "read_ndjson",
        Parquet = "read_parquet",
        Arrow = "read_arrow",
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Bound {
    Eq,
    Ord,
    Hash,
    Num,
}

impl Bound {
    pub fn from_name(name: &str) -> Option<Bound> {
        Some(match name {
            "Eq" => Bound::Eq,
            "Ord" => Bound::Ord,
            "Hash" => Bound::Hash,
            "Num" => Bound::Num,
            _ => return None,
        })
    }
}

/// The constructors of its relation a key type admits.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum KeyCtors {
    All,
    Only(CtorSet),
    /// A selection that resolves when the migration being applied ends.
    Late(LateSel),
}

/// A key selection that resolves when the migration being applied ends: the constructors and
/// named sets it lists, one selection whatever their order, and the list as written for display.
#[derive(Clone, Debug)]
pub struct LateSel {
    names: BTreeSet<String>,
    written: Vec<String>,
}

impl LateSel {
    /// Returns the selection listing `written`, in that order.
    pub fn new(written: Vec<String>) -> LateSel {
        LateSel {
            names: written.iter().cloned().collect(),
            written,
        }
    }
}

impl PartialEq for LateSel {
    fn eq(&self, other: &LateSel) -> bool {
        self.names == other.names
    }
}

impl Eq for LateSel {}

impl std::hash::Hash for LateSel {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.names.hash(state);
    }
}

impl std::fmt::Display for LateSel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.written.as_slice() {
            [one] => f.write_str(one),
            many => write!(f, "({})", many.join(" | ")),
        }
    }
}

impl KeyCtors {
    /// Returns the constructors a key of a committed schema admits, `None` for every one.
    ///
    /// Preconditions: `self` is a selection of a type of a committed schema.
    pub fn committed(&self) -> Option<&CtorSet> {
        match self {
            KeyCtors::All => None,
            KeyCtors::Only(cs) => Some(cs),
            KeyCtors::Late(_) => panic!("a committed schema holds no late selection"),
        }
    }

    /// Returns the constructors listed, `None` for the relation itself or a late selection.
    pub fn listed(&self) -> Option<CtorSet> {
        match self {
            KeyCtors::All | KeyCtors::Late(_) => None,
            KeyCtors::Only(cs) => Some(cs.clone()),
        }
    }

    /// Returns the selection of the keys of rows of a row type selecting `ctors`.
    pub fn of_row(ctors: Option<CtorSet>) -> KeyCtors {
        match ctors {
            Some(cs) => KeyCtors::Only(cs),
            None => KeyCtors::All,
        }
    }
}

/// How an index element keys its row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyForm {
    /// One entry, keyed by the element's value.
    Value,
    /// One entry for each element of the set the element gives.
    Entries,
}

/// The order a list of named items was written in: the position in name order of each item,
/// listed in the order written, or none when that is name order.
#[derive(Clone, Default)]
struct Written(Option<Arc<[u32]>>);

impl Written {
    /// Returns the positions in name order of the `len` items, in the order written.
    fn positions(&self, len: usize) -> impl Iterator<Item = usize> {
        let listed = self.0.as_deref().unwrap_or_default();
        (0..len).map(move |i| listed.get(i).map_or(i, |&at| at as usize))
    }
}

/// Returns `items` in name order, and the order they were given in.
fn by_name<T>(items: impl IntoIterator<Item = (String, T)>) -> (Vec<(String, T)>, Written) {
    let mut items: Vec<(u32, (String, T))> = (0..).zip(items).collect();
    items.sort_by(|a, b| a.1.0.cmp(&b.1.0));
    let mut written = vec![0; items.len()];
    for (at, (given, _)) in (0..).zip(&items) {
        written[*given as usize] = at;
    }
    let sorted = (0..).zip(&written).all(|(i, &at)| i == at);
    let written = Written((!sorted).then(|| Arc::from(written)));
    (items.into_iter().map(|(_, x)| x).collect(), written)
}

/// The fields of an anonymous record or of a constructor of an anonymous sum, in name order,
/// with the order they were written in, which equality and hashing ignore.
#[derive(Clone, Default)]
pub struct Fields {
    fields: Vec<(String, Ty)>,
    written: Written,
}

impl Fields {
    /// Returns `fields` in name order, written in the order given.
    pub fn new(fields: impl IntoIterator<Item = (String, Ty)>) -> Fields {
        let (fields, written) = by_name(fields);
        Fields { fields, written }
    }

    /// Returns `fields` in the order given in place of name order, as a value of a composite key
    /// holds them. No term has a type of such fields.
    pub fn listed(fields: impl IntoIterator<Item = (String, Ty)>) -> Fields {
        Fields {
            fields: fields.into_iter().collect(),
            written: Written::default(),
        }
    }

    /// Returns the fields in the order written, each with its position in name order.
    pub fn written(&self) -> impl Iterator<Item = (usize, &(String, Ty))> {
        (self.written.positions(self.fields.len())).map(|at| (at, &self.fields[at]))
    }

    /// Returns the fields written in the order `like` writes them.
    ///
    /// Preconditions: `like` names the same fields.
    #[must_use]
    pub fn written_as(self, like: &Fields) -> Fields {
        Fields {
            written: like.written.clone(),
            ..self
        }
    }

    /// Returns the fields with each type mapped by `f`, in the same orders.
    #[must_use]
    pub fn map(&self, mut f: impl FnMut(&Ty) -> Ty) -> Fields {
        Fields {
            fields: (self.fields.iter())
                .map(|(n, t)| (n.clone(), f(t)))
                .collect(),
            written: self.written.clone(),
        }
    }

    /// Returns the fields with each type mapped by `f`, failing as the first failing type fails.
    pub fn try_map<E>(&self, mut f: impl FnMut(&Ty) -> Result<Ty, E>) -> Result<Fields, E> {
        let fields = (self.fields.iter())
            .map(|(n, t)| Ok((n.clone(), f(t)?)))
            .collect::<Result<_, E>>()?;
        Ok(Fields {
            fields,
            written: self.written.clone(),
        })
    }
}

impl PartialEq for Fields {
    fn eq(&self, other: &Fields) -> bool {
        self.fields == other.fields
    }
}

impl Eq for Fields {}

impl std::hash::Hash for Fields {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.fields.hash(state);
    }
}

impl std::fmt::Debug for Fields {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Fields").field(&self.fields).finish()
    }
}

impl std::ops::Deref for Fields {
    type Target = [(String, Ty)];

    fn deref(&self) -> &[(String, Ty)] {
        &self.fields
    }
}

impl FromIterator<(String, Ty)> for Fields {
    fn from_iter<I: IntoIterator<Item = (String, Ty)>>(fields: I) -> Fields {
        Fields::new(fields)
    }
}

impl IntoIterator for Fields {
    type Item = (String, Ty);
    type IntoIter = std::vec::IntoIter<(String, Ty)>;

    fn into_iter(self) -> Self::IntoIter {
        self.fields.into_iter()
    }
}

impl<'a> IntoIterator for &'a Fields {
    type Item = &'a (String, Ty);
    type IntoIter = std::slice::Iter<'a, (String, Ty)>;

    fn into_iter(self) -> Self::IntoIter {
        self.fields.iter()
    }
}

/// One of the anonymous sums a statement's joins unite, by its place among them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct SumClass(u32);

impl SumClass {
    /// The class of an expression of which nothing is known yet.
    pub(crate) const UNKNOWN: SumClass = SumClass(u32::MAX);

    pub(crate) fn new(i: u32) -> SumClass {
        SumClass(i)
    }

    pub(crate) fn index(self) -> usize {
        self.0 as usize
    }
}

/// An anonymous sum still being inferred: its class, which alone holds the fields of its
/// constructors, and the names of those a value of the type may have.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct OpenSum {
    pub(crate) class: SumClass,
    /// In name order.
    pub(crate) names: Arc<[String]>,
    /// Whether the value stands, or was read, where one type alone is taken: it then has every
    /// constructor of a whole class.
    pub(crate) equal: bool,
}

impl OpenSum {
    /// Stop at a sum still being inferred where only types of declarations and checked terms come.
    ///
    /// # Panics
    ///
    /// Always: the types the inference gives out hold none, each refused as it is given.
    pub(crate) fn escaped(&self) -> ! {
        unreachable!("{self:?} is outside the inference of its statement")
    }
}

/// The constructors of an anonymous sum, in name order, each with its fields, with the order they
/// were written in, which equality and hashing ignore.
#[derive(Clone, Default)]
pub struct Ctors {
    held: Arc<Held>,
    /// Where each constructor was first written.
    places: Arc<[Place]>,
}

/// The constructors of an anonymous sum, which every copy of its type shares.
#[derive(Debug, Default, PartialEq, Eq, Hash)]
struct Held {
    ctors: Vec<(String, Fields)>,
    /// How many nodes the constructors and the types of their fields have.
    nodes: usize,
    /// How many levels of types the fields hold in one another.
    height: u32,
    /// Whether the type of a field holds a sum still being inferred.
    open: bool,
}

impl Held {
    fn new(ctors: Vec<(String, Fields)>) -> Held {
        let fields = || ctors.iter().flat_map(|(_, fs)| fs).map(|(_, t)| t);
        let nodes = fields().map(Ty::nodes);
        Held {
            nodes: nodes.fold(ctors.len(), usize::saturating_add),
            height: fields().map(|t| 1 + t.height()).max().unwrap_or(0),
            open: fields().any(mentions_open),
            ctors,
        }
    }
}

/// Where a text first writes a constructor of an anonymous sum: where the expression that gives it
/// starts, and its turn among those a type or a function that expression names lists.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Place {
    start: u32,
    turn: u32,
}

impl Ctors {
    /// Returns `ctors` in name order, written in the order given.
    pub fn new(ctors: impl IntoIterator<Item = (String, Fields)>) -> Ctors {
        let places = (0..).map(|turn| Place { start: 0, turn });
        Ctors::at_places(places.zip(ctors))
    }

    /// Returns the constructors, each written at the place given.
    pub(crate) fn placed_at(ctors: impl IntoIterator<Item = (u32, (String, Fields))>) -> Ctors {
        let place = |start| Place { start, turn: 0 };
        Ctors::at_places(ctors.into_iter().map(|(at, c)| (place(at), c)))
    }

    pub(crate) fn at_places(ctors: impl IntoIterator<Item = (Place, (String, Fields))>) -> Ctors {
        let mut ctors: Vec<_> = ctors.into_iter().collect();
        ctors.sort_by(|(_, (a, _)), (_, (b, _))| a.cmp(b));
        let (places, ctors): (Vec<Place>, _) = ctors.into_iter().unzip();
        Ctors {
            held: Arc::new(Held::new(ctors)),
            places: places.into(),
        }
    }

    /// Returns the constructors, in the order written, as written by an expression at `start`.
    #[must_use]
    pub(crate) fn written_at(mut self, start: u32) -> Ctors {
        let mut places = self.places.to_vec();
        for (turn, at) in (0..).zip(self.order()) {
            places[at] = Place { start, turn };
        }
        self.places = places.into();
        self
    }

    /// Returns the constructors of both, each with the first of the places the two write it at and
    /// the fields of the one that writes it there.
    #[must_use]
    pub(crate) fn first_written(&self, other: &Ctors) -> Ctors {
        if self.shares(other) && self.places == other.places {
            return self.clone();
        }
        let mut out: Vec<(Place, (String, Fields))> = self.placed().collect();
        for (place, c) in other.placed() {
            match out.iter_mut().find(|(_, (name, _))| *name == c.0) {
                Some(had) if place < had.0 => *had = (place, c),
                Some(_) => {}
                None => out.push((place, c)),
            }
        }
        Ctors::at_places(out)
    }

    /// Returns the constructors, each with where it was first written.
    pub(crate) fn placed(&self) -> impl Iterator<Item = (Place, (String, Fields))> {
        self.places.iter().copied().zip(self.iter().cloned())
    }

    /// Returns the positions in name order of the constructors, in the order written.
    fn order(&self) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.len()).collect();
        order.sort_by_key(|at| self.places[*at]);
        order
    }

    /// Returns the fields of the constructor `name`.
    pub(crate) fn named(&self, name: &str) -> Option<&Fields> {
        let at = self.binary_search_by(|(c, _)| c.as_str().cmp(name));
        at.ok().map(|at| &self[at].1)
    }

    /// Returns the constructors in the order written, each with its position in name order.
    pub fn written(&self) -> impl Iterator<Item = (usize, &(String, Fields))> {
        (self.order().into_iter()).map(|at| (at, &self[at]))
    }

    /// Returns the constructors with each field type mapped by `f`, in the same orders.
    #[must_use]
    pub fn map(&self, mut f: impl FnMut(&Ty) -> Ty) -> Ctors {
        let ctors = self.iter().map(|(c, fs)| (c.clone(), fs.map(&mut f)));
        Ctors {
            held: Arc::new(Held::new(ctors.collect())),
            places: self.places.clone(),
        }
    }

    /// Returns the constructors with each field type mapped by `f`, failing as the first failing
    /// type fails.
    pub fn try_map<E>(&self, mut f: impl FnMut(&Ty) -> Result<Ty, E>) -> Result<Ctors, E> {
        let ctors = self
            .iter()
            .map(|(c, fs)| Ok((c.clone(), fs.try_map(&mut f)?)))
            .collect::<Result<_, E>>()?;
        Ok(Ctors {
            held: Arc::new(Held::new(ctors)),
            places: self.places.clone(),
        })
    }
}

impl Ctors {
    /// Returns whether the two are copies of one sum.
    pub(crate) fn shares(&self, other: &Ctors) -> bool {
        Arc::ptr_eq(&self.held, &other.held)
    }
}

impl PartialEq for Ctors {
    fn eq(&self, other: &Ctors) -> bool {
        self.shares(other) || self.held == other.held
    }
}

impl Eq for Ctors {}

impl std::hash::Hash for Ctors {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.held.ctors.hash(state);
    }
}

impl std::fmt::Debug for Ctors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        (f.debug_struct("Ctors"))
            .field("ctors", &self.held.ctors)
            .finish()
    }
}

impl std::ops::Deref for Ctors {
    type Target = [(String, Fields)];

    fn deref(&self) -> &[(String, Fields)] {
        &self.held.ctors
    }
}

impl From<Fields> for Vec<(String, Ty)> {
    fn from(fields: Fields) -> Vec<(String, Ty)> {
        fields.fields
    }
}

impl FromIterator<(String, Fields)> for Ctors {
    fn from_iter<I: IntoIterator<Item = (String, Fields)>>(ctors: I) -> Ctors {
        Ctors::new(ctors)
    }
}

impl<'a> IntoIterator for &'a Ctors {
    type Item = &'a (String, Fields);
    type IntoIter = std::slice::Iter<'a, (String, Fields)>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Ty {
    Base(Base),
    /// A declared type at arguments; `ctors` restricts it to a constructor-set row type.
    Data {
        def: TypeId,
        args: Vec<Ty>,
        ctors: Option<CtorSet>,
    },
    /// The type parameter at this position of the enclosing declaration or function.
    Param(u32),
    Key {
        rel: RelRef,
        ctors: KeyCtors,
    },
    Set(Box<Ty>),
    /// A nonempty set, the rows of a group; a subtype of `Set`.
    NonEmpty(Box<Ty>),
    Group(Box<Ty>, Box<Ty>),
    Tag(Box<Ty>),
    Record(Fields),
    /// An anonymous sum; `sel` restricts it to a constructor-set row type.
    Sum {
        ctors: Ctors,
        sel: Option<CtorSet>,
    },
    Fn(Box<Ty>, Box<Ty>),
    Unit,
    Change,
    /// The type of an expression while the sums of its statement are inferred, which no term has.
    Open(OpenSum),
}

impl Ty {
    /// Returns the type of an expression of which nothing is known yet while the sums of a
    /// statement are inferred.
    pub(crate) fn unknown() -> Ty {
        Ty::Open(OpenSum {
            class: SumClass::UNKNOWN,
            names: Arc::default(),
            equal: false,
        })
    }

    pub(crate) fn is_unknown(&self) -> bool {
        matches!(self, Ty::Open(open) if open.class == SumClass::UNKNOWN)
    }

    /// Returns how an index element of the type keys its row, `None` when it has no key form.
    pub fn key_form(&self) -> Option<KeyForm> {
        match self {
            Ty::Set(t) | Ty::NonEmpty(t) if t.keyed_whole() => Some(KeyForm::Entries),
            t if t.keyed_whole() => Some(KeyForm::Value),
            _ => None,
        }
    }

    /// Returns whether no set, group or function type occurs in the type at any depth, and no
    /// type parameter or write.
    fn keyed_whole(&self) -> bool {
        match self {
            Ty::Base(_) | Ty::Key { .. } | Ty::Tag(_) | Ty::Unit => true,
            Ty::Data { args, .. } => args.iter().all(Ty::keyed_whole),
            Ty::Record(fields) => fields.iter().all(|(_, f)| f.keyed_whole()),
            Ty::Sum { ctors, .. } => ctors
                .iter()
                .flat_map(|(_, fs)| fs)
                .all(|(_, f)| f.keyed_whole()),
            Ty::Set(_)
            | Ty::NonEmpty(_)
            | Ty::Group(..)
            | Ty::Fn(..)
            | Ty::Param(_)
            | Ty::Change
            | Ty::Open(_) => false,
        }
    }

    /// Returns how many nodes the type's tree has, each constructor of an anonymous sum one of
    /// them.
    pub fn nodes(&self) -> usize {
        match self {
            Ty::Sum { ctors, .. } => return ctors.held.nodes.saturating_add(1),
            Ty::Base(_) | Ty::Param(_) | Ty::Key { .. } | Ty::Unit | Ty::Change => return 1,
            Ty::Open(open) => return 1 + open.names.len(),
            Ty::Data { args, .. } if args.is_empty() => return 1,
            Ty::Set(t) => return 1 + t.nodes(),
            _ => {}
        }
        let nodes = self.children().into_iter().map(Ty::nodes);
        nodes.fold(1, usize::saturating_add)
    }

    /// Returns how many nodes a copy of the type makes: those of its tree, an anonymous sum one,
    /// whose constructors every copy shares.
    pub(crate) fn copied_nodes(&self) -> usize {
        match self {
            Ty::Sum { .. } => 1,
            _ => {
                1 + (self.children().into_iter())
                    .map(Ty::copied_nodes)
                    .sum::<usize>()
            }
        }
    }

    /// Returns the type with each type it holds directly mapped by `f`, failing as the first
    /// failing one fails.
    pub(crate) fn try_map<E>(&self, mut f: impl FnMut(&Ty) -> Result<Ty, E>) -> Result<Ty, E> {
        let mut go = |t: &Ty| f(t).map(Box::new);
        Ok(match self {
            Ty::Base(_) | Ty::Param(_) | Ty::Key { .. } | Ty::Unit | Ty::Change | Ty::Open(_) => {
                self.clone()
            }
            Ty::Data { def, args, ctors } => Ty::Data {
                def: *def,
                args: args.iter().map(f).collect::<Result<_, E>>()?,
                ctors: ctors.clone(),
            },
            Ty::Set(t) => Ty::Set(go(t)?),
            Ty::NonEmpty(t) => Ty::NonEmpty(go(t)?),
            Ty::Group(k, t) => Ty::Group(go(k)?, go(t)?),
            Ty::Tag(t) => Ty::Tag(go(t)?),
            Ty::Record(fs) => Ty::Record(fs.try_map(f)?),
            Ty::Sum { ctors, sel } => Ty::Sum {
                ctors: ctors.try_map(f)?,
                sel: sel.clone(),
            },
            Ty::Fn(a, b) => Ty::Fn(go(a)?, go(b)?),
        })
    }

    /// Returns the type with each type it holds directly mapped by `f`.
    pub(crate) fn map(&self, mut f: impl FnMut(&Ty) -> Ty) -> Ty {
        let Ok(ty) = self.try_map(|t| Ok::<_, std::convert::Infallible>(f(t)));
        ty
    }

    /// Returns the type with each key in it a key of its relation whole.
    pub(crate) fn of_whole_keys(&self) -> Ty {
        match self {
            Ty::Key { rel, .. } => Ty::Key {
                rel: *rel,
                ctors: KeyCtors::All,
            },
            ty => ty.map(Ty::of_whole_keys),
        }
    }

    /// Returns how many levels of types the type holds in one another.
    pub(crate) fn height(&self) -> u32 {
        match self {
            Ty::Sum { ctors, .. } => ctors.held.height,
            _ => (self.children().into_iter())
                .map(|t| 1 + t.height())
                .max()
                .unwrap_or(0),
        }
    }

    /// Returns the types the type holds directly, in the order it writes them.
    pub fn children(&self) -> Vec<&Ty> {
        let mut out = Vec::new();
        self.any_child(|t| {
            out.push(t);
            false
        });
        out
    }

    /// Returns whether `f` holds of a type the type holds directly, asked in the order it writes
    /// them up to the first it holds of.
    fn any_child<'a>(&'a self, mut f: impl FnMut(&'a Ty) -> bool) -> bool {
        match self {
            Ty::Base(_) | Ty::Param(_) | Ty::Key { .. } | Ty::Unit | Ty::Change | Ty::Open(_) => {
                false
            }
            Ty::Data { args, .. } => args.iter().any(f),
            Ty::Set(x) | Ty::NonEmpty(x) | Ty::Tag(x) => f(x),
            Ty::Group(a, b) | Ty::Fn(a, b) => f(a) || f(b),
            Ty::Record(fields) => fields.iter().any(|(_, t)| f(t)),
            Ty::Sum { ctors, .. } => ctors.iter().any(|(_, fs)| fs.iter().any(|(_, t)| f(t))),
        }
    }

    pub fn subst(&self, args: &[Ty]) -> Ty {
        match self {
            Ty::Param(i) => args.get(*i as usize).cloned().unwrap_or(Ty::Param(*i)),
            Ty::Base(_) | Ty::Key { .. } | Ty::Unit | Ty::Change | Ty::Open(_) => self.clone(),
            Ty::Data {
                def,
                args: a,
                ctors,
            } => Ty::Data {
                def: *def,
                args: a.iter().map(|t| t.subst(args)).collect(),
                ctors: ctors.clone(),
            },
            Ty::Set(t) => Ty::Set(Box::new(t.subst(args))),
            Ty::NonEmpty(t) => Ty::NonEmpty(Box::new(t.subst(args))),
            Ty::Group(k, t) => Ty::Group(Box::new(k.subst(args)), Box::new(t.subst(args))),
            Ty::Tag(t) => Ty::Tag(Box::new(t.subst(args))),
            Ty::Record(fs) => Ty::Record(fs.map(|t| t.subst(args))),
            Ty::Sum { ctors, sel } => Ty::Sum {
                ctors: ctors.map(|t| t.subst(args)),
                sel: sel.clone(),
            },
            Ty::Fn(a, b) => Ty::Fn(Box::new(a.subst(args)), Box::new(b.subst(args))),
        }
    }

    /// Returns the first key type in `self` whose selection resolves when the migration being
    /// applied ends.
    pub fn late_key(&self) -> Option<&Ty> {
        match self {
            Ty::Key {
                ctors: KeyCtors::Late(_),
                ..
            } => Some(self),
            Ty::Key {
                ctors: KeyCtors::All | KeyCtors::Only(_),
                ..
            }
            | Ty::Base(_)
            | Ty::Param(_)
            | Ty::Unit
            | Ty::Change => None,
            Ty::Open(open) => open.escaped(),
            Ty::Data { args, .. } => args.iter().find_map(Ty::late_key),
            Ty::Set(t) | Ty::NonEmpty(t) | Ty::Tag(t) => t.late_key(),
            Ty::Group(a, b) | Ty::Fn(a, b) => a.late_key().or_else(|| b.late_key()),
            Ty::Record(fs) => fs.iter().find_map(|(_, t)| t.late_key()),
            Ty::Sum { ctors, .. } => ctors
                .iter()
                .find_map(|(_, fs)| fs.iter().find_map(|(_, t)| t.late_key())),
        }
    }

    /// Returns whether `self` and `other` are equal when a late key selection counts as every
    /// constructor.
    pub fn alike(&self, other: &Ty) -> bool {
        self.alike_keyed(other, &|_, _| None)
    }

    /// Returns whether `self` and `other` are alike as [`Ty::alike`] states, except that two key
    /// selections of one relation are alike as `keys` returns where it returns `Some`.
    pub(crate) fn alike_keyed(&self, other: &Ty, keys: &KeysAlike<'_>) -> bool {
        let eq = |x: &Ty, y: &Ty| x.alike_keyed(y, keys);
        let all = |a: &[Ty], b: &[Ty]| a.len() == b.len() && a.iter().zip(b).all(|(x, y)| eq(x, y));
        let fields = |a: &[(String, Ty)], b: &[(String, Ty)]| {
            a.len() == b.len() && a.iter().zip(b).all(|((m, x), (n, y))| m == n && eq(x, y))
        };
        match (self, other) {
            (Ty::Key { rel: r1, ctors: c1 }, Ty::Key { rel: r2, ctors: c2 }) => {
                r1 == r2
                    && keys(r1, (c1, c2)).unwrap_or(match (c1, c2) {
                        (KeyCtors::Only(a), KeyCtors::Only(b)) => a == b,
                        (KeyCtors::All | KeyCtors::Late(_), KeyCtors::All | KeyCtors::Late(_)) => {
                            true
                        }
                        (KeyCtors::Only(_), KeyCtors::All | KeyCtors::Late(_))
                        | (KeyCtors::All | KeyCtors::Late(_), KeyCtors::Only(_)) => false,
                    })
            }
            (
                Ty::Data {
                    def: d1,
                    args: a1,
                    ctors: c1,
                },
                Ty::Data {
                    def: d2,
                    args: a2,
                    ctors: c2,
                },
            ) => d1 == d2 && c1 == c2 && all(a1, a2),
            (Ty::Set(x), Ty::Set(y))
            | (Ty::NonEmpty(x), Ty::NonEmpty(y))
            | (Ty::Tag(x), Ty::Tag(y)) => eq(x, y),
            (Ty::Group(k1, t1), Ty::Group(k2, t2)) | (Ty::Fn(k1, t1), Ty::Fn(k2, t2)) => {
                eq(k1, k2) && eq(t1, t2)
            }
            (Ty::Record(x), Ty::Record(y)) => fields(x, y),
            (Ty::Sum { ctors: x, sel: s1 }, Ty::Sum { ctors: y, sel: s2 }) => {
                s1 == s2
                    && x.len() == y.len()
                    && x.iter()
                        .zip(y)
                        .all(|((c, f), (d, g))| c == d && fields(f, g))
            }
            _ => self == other,
        }
    }

    /// Returns one past the greatest type parameter the type names, 0 when it names none.
    pub fn params_named(&self) -> u32 {
        match self {
            Ty::Param(i) => i + 1,
            t => t
                .children()
                .into_iter()
                .map(Ty::params_named)
                .max()
                .unwrap_or(0),
        }
    }

    /// Returns the type with each anonymous sum it names as an expression at `start` writes it.
    #[must_use]
    pub(crate) fn written_at(&self, start: u32) -> Ty {
        if !self.mentions(&|t| matches!(t, Ty::Sum { .. })) {
            return self.clone();
        }
        match self.map(|t| t.written_at(start)) {
            Ty::Sum { ctors, sel } => Ty::Sum {
                ctors: ctors.written_at(start),
                sel,
            },
            ty => ty,
        }
    }

    /// Returns this type with the constructors of each anonymous sum in the order they are first
    /// written in it or, where `other` has the same constructors, in `other`.
    #[must_use]
    pub(crate) fn first_written(&self, other: &Ty) -> Ty {
        let fields = |x: &Fields, y: &Fields| -> Fields {
            let ty = |n: &str| y.iter().find(|(m, _)| m == n).map(|(_, t)| t);
            (x.iter())
                .map(|(n, t)| {
                    (
                        n.clone(),
                        ty(n).map_or_else(|| t.clone(), |u| t.first_written(u)),
                    )
                })
                .collect::<Fields>()
                .written_as(x)
        };
        match (self, other) {
            (Ty::Sum { ctors: x, .. }, Ty::Sum { ctors: y, .. })
                if x.shares(y) && x.places == y.places =>
            {
                self.clone()
            }
            (Ty::Sum { ctors: x, sel }, Ty::Sum { ctors: y, .. })
                if x.len() == y.len() && x.iter().zip(y).all(|((c, _), (d, _))| c == d) =>
            {
                let places = x.places.iter().zip(y.places.iter());
                let both = places
                    .zip(x.iter().zip(y))
                    .map(|((p, q), ((c, a), (_, b)))| {
                        let (at, fs) = if q < p {
                            (*q, fields(b, a))
                        } else {
                            (*p, fields(a, b))
                        };
                        (at, (c.clone(), fs))
                    });
                Ty::Sum {
                    ctors: Ctors::at_places(both),
                    sel: sel.clone(),
                }
            }
            (Ty::Set(x), Ty::Set(y) | Ty::NonEmpty(y)) => Ty::Set(Box::new(x.first_written(y))),
            (Ty::NonEmpty(x), Ty::Set(y) | Ty::NonEmpty(y)) => {
                Ty::NonEmpty(Box::new(x.first_written(y)))
            }
            (Ty::Tag(x), Ty::Tag(y)) => Ty::Tag(Box::new(x.first_written(y))),
            (Ty::Group(k, x), Ty::Group(l, y)) => {
                Ty::Group(Box::new(k.first_written(l)), Box::new(x.first_written(y)))
            }
            (Ty::Fn(p, x), Ty::Fn(q, y)) => {
                Ty::Fn(Box::new(p.first_written(q)), Box::new(x.first_written(y)))
            }
            (Ty::Record(x), Ty::Record(y)) => Ty::Record(fields(x, y)),
            (
                Ty::Data {
                    def,
                    args: x,
                    ctors,
                },
                Ty::Data {
                    def: d, args: y, ..
                },
            ) if def == d => Ty::Data {
                def: *def,
                args: x.iter().zip(y).map(|(x, y)| x.first_written(y)).collect(),
                ctors: ctors.clone(),
            },
            _ => self.clone(),
        }
    }

    pub fn mentions_fn(&self) -> bool {
        self.mentions(&|t| matches!(t, Ty::Fn(..)))
    }

    /// Returns whether `part` holds of this type or of a type it holds.
    pub fn mentions(&self, part: &impl Fn(&Ty) -> bool) -> bool {
        part(self) || self.any_child(|t| t.mentions(part))
    }
}

/// Returns whether `ty` holds a sum still being inferred.
pub(crate) fn mentions_open(ty: &Ty) -> bool {
    match ty {
        Ty::Open(_) => true,
        Ty::Sum { ctors, .. } => ctors.held.open,
        _ => ty.children().into_iter().any(mentions_open),
    }
}
