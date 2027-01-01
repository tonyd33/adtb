//! Contract: a file scan gives the rows a file holds, whatever the order of its columns, its
//! quotes and its line ends, and an export writes a file that holds its rows and reads back as
//! them. The files are written here, from the forms the specification gives each type, by
//! nothing the engine reads or writes files with.

use std::collections::BTreeSet;

use adtb::{Database, Log, OpenOptions};
use adtb_sim::SimRuntime;
use adtb_simkit::api::{query, result};
use adtb_simkit::open::{self, options};
use adtb_testkit::Rng;
use adtb_testkit::process::once;
use adtb_testkit::scratch::Scratch;

const DECLS: &str = "module test
add module test
add type Name = new Text
add type Cents = new I64
add type U = { id: Text }
add relation us : U key id
add type Level = Low | High
add type M = { a: I64, b: Text }
add relation ms : M key (a, b)
";

/// How many row types are drawn, and the files of each.
const TYPES: usize = 48;
const FILES: usize = 4;

type Fields = Vec<(String, Ty)>;

#[derive(Clone)]
enum Ty {
    /// Its name, the textual form of some of its values, and the one it wraps each in.
    Scalar(&'static str, &'static [&'static str], &'static str),
    Text,
    Opt(Box<Ty>),
    /// A record or a key of several fields, its name and what its value's text starts with.
    Rec(String, String, Fields),
    /// A sum, its header fields and its constructors.
    Sum(String, Fields, Vec<(String, Fields)>),
}

#[derive(Clone)]
enum Val {
    Text(&'static str),
    Opt(Option<Box<Val>>),
    Rec(Vec<Val>),
    Sum(usize, Vec<Val>),
}

/// The cells of a row, each by its column, `None` for an empty one.
type Row = Vec<(String, Option<String>)>;

const SCALARS: [Ty; 19] = {
    const fn of(name: &'static str, values: &'static [&'static str]) -> Ty {
        Ty::Scalar(name, values, "@")
    }
    [
        Ty::Text,
        of("Bool", &["true", "false"]),
        of("I64", &["-9223372036854775808", "0", "9223372036854775807"]),
        of("I8", &["-128", "127"]),
        of("F64", &["NaN", "inf", "-inf", "0.0", "0.1"]),
        of("F32", &["NaN", "-0.5"]),
        of(
            "Decimal 2",
            &["-999999999999999999999999999999999999.99", "0.00"],
        ),
        of("Bytes", &["0x", "0xff00"]),
        of("Instant", &["2026-01-01T00:00:00.000000Z"]),
        of("DateTime", &["2026-01-01T00:00:00.000001"]),
        of("Date", &["2024-02-29"]),
        of("Time", &["23:59:59.999999"]),
        of("Duration", &["-1us", "0s"]),
        of("Period", &["P1M-2D"]),
        of(
            "ZonedDateTime",
            &["2026-10-25T02:30:00.000000[Europe/Paris]"],
        ),
        of(
            "Uuid",
            &[
                r#"uuid("0190a4b2-7c3e-7d4f-9a21-5b6c7d8e9f01")"#,
                "Uuid(0x78)",
            ],
        ),
        of("Span I64", &["span(3, 7)"]),
        of("Level", &["Low", "High"]),
        Ty::Scalar("Cents", &["5", "-7"], "Cents(@)"),
    ]
};

const TEXTS: [&str; 12] = [
    "",
    " ",
    " a ",
    "a,b",
    "\"",
    "a\nb",
    "a\rb",
    "None",
    "0x",
    "\\\u{1f600}",
    "é\t",
    "\u{feff}#",
];

fn join(at: &str, name: &str) -> String {
    if at.is_empty() {
        name.into()
    } else {
        format!("{at}.{name}")
    }
}

/// Returns `t` as a literal.
fn quoted(t: &str) -> String {
    let mut out = String::from("\"");
    for c in t.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out + "\""
}

/// The types drawn so far, each record and sum of them declared in `decls`.
struct Types {
    rng: Rng,
    decls: String,
    made: usize,
}

impl Types {
    fn name(&mut self) -> String {
        self.made += 1;
        format!("T{}", self.made)
    }

    fn fields(&mut self, most: u64, depth: u64) -> Fields {
        let n = 1 + self.rng.below(most);
        (0..n).map(|i| (format!("f{i}"), self.ty(depth))).collect()
    }

    /// Returns the type of a field, a key only when it is a row's own.
    fn ty(&mut self, depth: u64) -> Ty {
        match self.rng.below(depth * 3 + 1) {
            0..3 => self.rng.pick(&SCALARS).clone(),
            3 | 4 => Ty::Opt(Box::new(self.ty((depth - 1).min(1)))),
            5 => self.record(depth - 1),
            6 | 7 => self.sum(depth - 1),
            _ => {
                let of = vec![("a".into(), SCALARS[2].clone()), ("b".into(), Ty::Text)];
                let key = match self.rng.below(2) {
                    0 => Ty::Scalar("Key us", &["z", "", "a,b"], "us.key(\"@\")"),
                    _ => Ty::Rec("Key ms".into(), "ms.key(@)".into(), of),
                };
                match self.rng.below(2) {
                    0 => key,
                    _ => Ty::Opt(Box::new(key)),
                }
            }
        }
    }

    fn declared(fields: &Fields) -> String {
        let of = fields.iter().map(|(n, t)| format!("{n}: {}", t.name()));
        of.collect::<Vec<_>>().join(", ")
    }

    fn record(&mut self, depth: u64) -> Ty {
        let fields = self.fields(3, depth);
        self.named(fields)
    }

    /// Returns the record of `fields`.
    fn named(&mut self, fields: Fields) -> Ty {
        let name = self.name();
        self.decls += &format!("add type {name} = {{ {} }}\n", Self::declared(&fields));
        Ty::Rec(name.clone(), format!("{name} {{ @ }}"), fields)
    }

    /// Returns a sum of two constructors, one with fields, that may have a header.
    fn sum(&mut self, depth: u64) -> Ty {
        let (own, name) = (self.fields(2, depth), self.name());
        let header: Fields = match self.rng.below(2) {
            0 => Vec::new(),
            _ => vec![("h".into(), self.ty(depth))],
        };
        let head = match &header[..] {
            [] => String::new(),
            _ => format!("{{ {} }}", Self::declared(&header)),
        };
        let declared = Self::declared(&own);
        self.decls += &format!("add type {name} {head} = A {{ {declared} }} | B\n");
        Ty::Sum(
            name,
            header,
            vec![("A".into(), own), ("B".into(), Vec::new())],
        )
    }
}

impl Ty {
    fn name(&self) -> String {
        match self {
            Ty::Scalar(n, ..) => (*n).into(),
            Ty::Text => "Text".into(),
            Ty::Opt(t) => format!("Option ({})", t.name()),
            Ty::Rec(n, ..) | Ty::Sum(n, ..) => n.clone(),
        }
    }

    fn draw(&self, rng: &mut Rng) -> Val {
        let all = |rng: &mut Rng, fs: &Fields| fs.iter().map(|f| f.1.draw(rng)).collect();
        match self {
            Ty::Scalar(_, values, _) => Val::Text(rng.pick(values)),
            Ty::Text => Val::Text(rng.pick(&TEXTS)),
            Ty::Opt(t) => Val::Opt((rng.below(2) == 0).then(|| Box::new(t.draw(rng)))),
            Ty::Rec(.., fs) => Val::Rec(all(rng, fs)),
            Ty::Sum(.., cs) => {
                let c = rng.below(cs.len() as u64) as usize;
                Val::Sum(c, all(rng, &self.own(c)))
            }
        }
    }

    /// Returns the fields of constructor `c` of a sum, its header's first.
    fn own(&self, c: usize) -> Fields {
        match self {
            Ty::Sum(_, header, cs) => [&header[..], &cs[c].1].concat(),
            _ => unreachable!("only a sum has constructors"),
        }
    }

    /// Returns the literal of `v`.
    fn literal(&self, v: &Val) -> String {
        let all = |fs: &Fields, vs: &[Val]| {
            let of = fs
                .iter()
                .zip(vs)
                .map(|((n, t), v)| format!("{n}: {}", t.literal(v)));
            of.collect::<Vec<_>>().join(", ")
        };
        match (self, v) {
            (Ty::Scalar("Bool", ..), Val::Text("true")) => "True".into(),
            (Ty::Scalar("Bool", ..), _) => "False".into(),
            (Ty::Scalar(.., form), Val::Text(t)) => form.replace('@', t),
            (Ty::Text, Val::Text(t)) => quoted(t),
            (Ty::Opt(_), Val::Opt(None)) => "None".into(),
            (Ty::Opt(t), Val::Opt(Some(v))) => format!("Some {{ value: {} }}", t.literal(v)),
            (Ty::Rec(_, form, fs), Val::Rec(vs)) => form.replace('@', &all(fs, vs)),
            (Ty::Sum(.., cs), Val::Sum(c, vs)) if vs.is_empty() => cs[*c].0.clone(),
            (Ty::Sum(.., cs), Val::Sum(c, vs)) => {
                format!("{} {{ {} }}", cs[*c].0, all(&self.own(*c), vs))
            }
            _ => unreachable!("a value is of its type"),
        }
    }

    /// Returns whether a value may leave each of its columns empty.
    fn hollow(&self) -> bool {
        match self {
            Ty::Opt(t) => !t.hollow(),
            Ty::Rec(.., fs) => fs.iter().all(|f| f.1.hollow()),
            Ty::Scalar(..) | Ty::Text | Ty::Sum(..) => false,
        }
    }

    /// Add to `row` the cells of `v`, all empty without one, in the columns of field `at`, a sum
    /// with payloads in one text cell when `text`.
    fn cells(&self, at: &str, v: Option<&Val>, text: bool, row: &mut Row) {
        let all = |at: &str, fs: &Fields, vs: Option<&[Val]>, row: &mut Row| {
            for (i, (n, t)) in fs.iter().enumerate() {
                t.cells(&join(at, n), vs.map(|vs| &vs[i]), text, row);
            }
        };
        match (self, v) {
            (Ty::Scalar(..) | Ty::Text, None) => row.push((at.into(), None)),
            (Ty::Scalar(..) | Ty::Text, Some(Val::Text(t))) => {
                row.push((at.into(), Some((*t).into())));
            }
            (Ty::Rec(.., fs), None) => all(at, fs, None, row),
            (Ty::Rec(.., fs), Some(Val::Rec(vs))) => all(at, fs, Some(vs), row),
            (Ty::Opt(t), _) if !t.hollow() => {
                let held = match v {
                    Some(Val::Opt(Some(v))) => Some(&**v),
                    _ => None,
                };
                t.cells(at, held, text, row);
            }
            _ if text && !at.is_empty() => row.push((at.into(), v.map(|v| self.literal(v)))),
            (Ty::Opt(t), _) => {
                let (tag, held) = match v {
                    Some(Val::Opt(Some(v))) => (Some("Some"), Some(&**v)),
                    Some(_) => (Some("None"), None),
                    None => (None, None),
                };
                row.push((join(at, "tag"), tag.map(Into::into)));
                t.cells(&join(at, "Some.value"), held, text, row);
            }
            (Ty::Sum(_, header, cs), _) => {
                let (c, vs) = match v {
                    Some(Val::Sum(c, vs)) => (Some(*c), Some(vs.split_at(header.len()))),
                    _ => (None, None),
                };
                all(at, header, vs.map(|vs| vs.0), row);
                row.push((join(at, "tag"), c.map(|c| cs[c].0.clone())));
                for (i, (n, fs)) in cs.iter().enumerate() {
                    all(
                        &join(at, n),
                        fs,
                        vs.filter(|_| c == Some(i)).map(|vs| vs.1),
                        row,
                    );
                }
            }
            _ => unreachable!("a value is of its type"),
        }
    }

    fn json(&self, v: &Val) -> String {
        let all = |fs: &Fields, vs: &[Val]| {
            let of = fs
                .iter()
                .zip(vs)
                .rev()
                .map(|((n, t), v)| format!("\"{n}\":{}", t.json(v)));
            format!("{{{}}}", of.collect::<Vec<_>>().join(", "))
        };
        match (self, v) {
            (Ty::Scalar("Bool", ..), Val::Text(t)) => (*t).into(),
            (Ty::Scalar("F64" | "F32" | "I8", ..), Val::Text(t))
                if !t.contains('n') && *t != "NaN" =>
            {
                (*t).into()
            }
            (Ty::Scalar(..) | Ty::Text, Val::Text(t)) => quoted(t),
            (Ty::Opt(_), Val::Opt(None)) => "\"None\"".into(),
            (Ty::Opt(t), Val::Opt(Some(v))) => format!(r#"{{"Some": {{"value": {}}}}}"#, t.json(v)),
            (Ty::Rec(.., fs), Val::Rec(vs)) => all(fs, vs),
            (Ty::Sum(.., cs), Val::Sum(c, vs)) if vs.is_empty() => quoted(&cs[*c].0),
            (Ty::Sum(.., cs), Val::Sum(c, vs)) => {
                format!("{{\"{}\": {}}}", cs[*c].0, all(&self.own(*c), vs))
            }
            _ => unreachable!("a value is of its type"),
        }
    }
}

/// Returns the line of `cells`, each quoted that must be, or that can be when `every`.
fn line(cells: impl Iterator<Item = Option<String>>, every: bool) -> String {
    let cell = |c: Option<String>| match c {
        None => String::new(),
        Some(c) if every || c.is_empty() || c.contains([',', '"', '\n', '\r']) => {
            format!("\"{}\"", c.replace('"', "\"\""))
        }
        Some(c) => c,
    };
    cells.map(cell).collect::<Vec<_>>().join(",")
}

/// Returns the lines of the file of `rows`, each a list of the same columns.
fn lines(rows: &[Row], every: bool) -> Vec<String> {
    let header = rows[0].iter().map(|c| Some(c.0.clone()));
    let cells = rows
        .iter()
        .map(|r| line(r.iter().map(|c| c.1.clone()), every));
    [line(header, every)].into_iter().chain(cells).collect()
}

/// Assert that the export of `rows` holds each line of `want` after its first, in some order.
fn assert_holds(file: &str, want: &[String], what: &str) {
    let mut left: BTreeSet<&String> = want[1..].iter().collect();
    let mut rest = file.strip_prefix(&format!("{}\n", want[0]));
    while let Some(text) = rest.filter(|t| !t.is_empty()) {
        let next = |l: &&&String| text.starts_with(&format!("{l}\n"));
        let line = *left
            .iter()
            .find(next)
            .unwrap_or_else(|| panic!("{what}: {file:?} for {want:?}"));
        left.remove(line);
        rest = Some(&text[line.len() + 1..]);
    }
    assert!(
        rest.is_some() && left.is_empty(),
        "{what}: {file:?} for {want:?}"
    );
}

/// The text of an export's or a scan's source that holds `rows` of type `ty`.
fn source(ty: &Ty, rows: &[String]) -> String {
    let (ty, rows) = (ty.name(), quoted(&format!("[{}]", rows.join(", "))));
    format!(
        "(from s in (match (Set {ty}).parse({rows}) | Some v -> [v.value] | None -> []), r in s select r)"
    )
}

/// Returns the text of a file of `lines`, in one of the ways a CSV file may be written.
fn laid(rng: &mut Rng, lines: &[String]) -> String {
    let end = *rng.pick(&["\n", "\r\n", "\r"]);
    let mark = *rng.pick(&["", "\u{feff}"]);
    let mut file = format!("{mark}{}{end}", lines.join(end));
    if rng.below(2) == 0 && lines.last().is_some_and(|l| !l.is_empty()) {
        file.truncate(file.len() - end.len());
    }
    file
}

#[test]
fn files_read_as_the_rows_they_hold_and_exports_read_back() {
    let dir = Scratch::new("files", "search");
    let mut types = Types {
        rng: Rng::new(7),
        decls: String::new(),
        made: 0,
    };
    let drawn: Vec<Ty> = (0..TYPES)
        .map(|i| match i % 8 {
            0 => {
                let one = Ty::Opt(Box::new(types.ty(0)));
                types.named(vec![("f0".into(), one)])
            }
            1 | 2 => types.sum(3),
            _ => types.record(3),
        })
        .collect();
    let schema = format!("{DECLS}{}", types.decls);
    let (mut rng, mut alone) = (types.rng, 0);
    once(0, |rt| {
        let opts = OpenOptions {
            file_root: Some(dir.to_path_buf()),
            ..options(2)
        };
        let db: Database<SimRuntime> =
            open::open(&rt, "files.adt", &Log::new([&*schema]), &opts).expect("the database opens");
        for (i, ty) in drawn.iter().enumerate() {
            for n in 0..FILES {
                let what = format!("file {n} of {}: {schema}", ty.name());
                let vals: Vec<Val> = (0..=rng.below(6)).map(|_| ty.draw(&mut rng)).collect();
                let texts: Vec<String> = vals.iter().map(|v| ty.literal(v)).collect();
                let want: BTreeSet<String> = texts.iter().cloned().collect();
                let want = Vec::from_iter(want);
                let text = n % 2 == 1;
                let rows = vals.iter().map(|v| {
                    let mut row = Row::new();
                    ty.cells("", Some(v), text, &mut row);
                    row
                });
                let mut rows = Vec::from_iter(rows);

                let sums = if text { "sums text" } else { "" };
                let out = format!("{i}-{n}-out.csv");
                result(
                    &db,
                    &format!("export {} to \"{out}\" {sums}", source(ty, &texts)),
                );
                let file = std::fs::read_to_string(dir.join(&out)).expect("the export");
                assert_holds(&file, &lines(&rows, false), &what);
                let scan = |file: &str, format: &str| {
                    query(&db, &format!("read_{format}(\"{file}\", {})", ty.name()))
                };
                assert_eq!(want, scan(&out, "csv"), "the export of {what}");

                if rng.below(2) == 0 {
                    let to = rng.below(rows[0].len() as u64 + 1) as usize;
                    let other = ("other".to_owned(), Some("\"\n".to_owned()));
                    rows.iter_mut().for_each(|r| r.insert(to, other.clone()));
                    let by = rng.below(rows[0].len() as u64) as usize;
                    rows.iter_mut().for_each(|r| r.rotate_left(by));
                }
                let lines = lines(&rows, rng.below(2) == 0);
                alone += usize::from(lines[1..].contains(&String::new()));
                let (csv, json) = (format!("{i}-{n}.csv"), format!("{i}-{n}.ndjson"));
                std::fs::write(dir.join(&csv), laid(&mut rng, &lines)).expect("the file");
                assert_eq!(want, scan(&csv, "csv"), "{what}");
                let objects = vals.iter().map(|v| ty.json(v) + "\n");
                std::fs::write(dir.join(&json), objects.collect::<String>()).expect("the file");
                assert_eq!(want, scan(&json, "ndjson"), "{what}");
            }
        }
    });
    assert!(alone > 0, "no file holds an empty line alone");
}
