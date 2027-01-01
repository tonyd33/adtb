//! Contract: an export reads back as the rows it holds, whatever their type.

use std::collections::BTreeSet;
use std::path::Path;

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
    /// A sum, its header fields and those of `A`, the first of its constructors `A` and `B`.
    Sum(String, Fields, Fields),
}

#[derive(Clone)]
enum Val {
    Text(&'static str),
    Opt(Option<Box<Val>>),
    Rec(Vec<Val>),
    /// The fields of `A` or `B`, the header's first.
    Sum(&'static str, Vec<Val>),
}

const SCALARS: [Ty; 15] = {
    const fn of(name: &'static str, values: &'static [&'static str]) -> Ty {
        Ty::Scalar(name, values, "@")
    }
    [
        Ty::Text,
        of("Bool", &["true", "false"]),
        of("I64", &["-9223372036854775808", "0", "9223372036854775807"]),
        of("I8", &["-128", "127"]),
        of("F64", &["NaN", "inf", "-inf", "0.0", "0.1"]),
        of(
            "Decimal 2",
            &["-999999999999999999999999999999999999.99", "0.00"],
        ),
        of("Bytes", &["0x", "0xff00"]),
        of("Instant", &["2026-01-01T00:00:00.000000Z"]),
        of("Date", &["2024-02-29"]),
        of("Duration", &["-1us", "0s"]),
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
            0..=2 => self.rng.pick(&SCALARS).clone(),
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
        Ty::Sum(name, header, own)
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
            Ty::Sum(..) => {
                let c = *rng.pick(&["A", "B"]);
                Val::Sum(c, all(rng, &self.own(c)))
            }
        }
    }

    /// Returns the fields of constructor `c` of a sum, its header's first.
    fn own(&self, c: &str) -> Fields {
        match self {
            Ty::Sum(_, header, own) if c == "A" => [&header[..], own].concat(),
            Ty::Sum(_, header, _) => header.clone(),
            _ => unreachable!("only a sum has constructors"),
        }
    }

    /// Returns the literal of `v`.
    fn literal(&self, v: &Val) -> String {
        let all = |fs: &Fields, vs: &[Val]| {
            let of = (fs.iter().zip(vs)).map(|((n, t), v)| format!("{n}: {}", t.literal(v)));
            of.collect::<Vec<_>>().join(", ")
        };
        match (self, v) {
            (Ty::Scalar("Bool", ..), Val::Text(t)) => {
                if *t == "true" { "True" } else { "False" }.into()
            }
            (Ty::Scalar(.., form), Val::Text(t)) => form.replace('@', t),
            (Ty::Text, Val::Text(t)) => quoted(t),
            (Ty::Opt(t), Val::Opt(Some(v))) => format!("Some {{ value: {} }}", t.literal(v)),
            (Ty::Rec(_, form, fs), Val::Rec(vs)) => form.replace('@', &all(fs, vs)),
            (Ty::Sum(..), Val::Sum(c, vs)) if vs.is_empty() => (*c).into(),
            (Ty::Sum(..), Val::Sum(c, vs)) => format!("{c} {{ {} }}", all(&self.own(c), vs)),
            _ => "None".into(),
        }
    }
}

/// The text of an export's or a scan's source that holds `rows` of type `ty`.
fn source(ty: &Ty, rows: &[String]) -> String {
    let (ty, rows) = (ty.name(), quoted(&format!("[{}]", rows.join(", "))));
    format!(
        "(from s in (match (Set {ty}).parse({rows}) | Some v -> [v.value] | None -> []), r in s select r)"
    )
}

/// Run `body` on a database of `schema` whose files are in `dir`.
fn with_db(dir: &Path, schema: &str, body: impl FnOnce(&SimRuntime, &Database<SimRuntime>)) {
    let opts = OpenOptions {
        file_root: Some(dir.to_path_buf()),
        ..options(2)
    };
    once(0, |rt| {
        let db = open::open(&rt, "files.adt", &Log::new([schema]), &opts);
        body(&rt, &db.expect("the database opens"));
    });
}

#[test]
fn an_export_reads_back_as_the_rows_it_holds() {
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
    with_db(&dir, &schema, |rt, db| {
        for (i, ty) in drawn.iter().enumerate() {
            for n in 0..FILES {
                let rows = (0..=rng.below(6)).map(|_| ty.literal(&ty.draw(&mut rng)));
                let want = Vec::from_iter(rows.collect::<BTreeSet<_>>());
                let (name, sums) = (ty.name(), ["", "sums text"][n % 2]);
                let out = format!("{i}-{n}.csv");
                let text = format!("export {} to \"{out}\" {sums}", source(ty, &want));
                result(db, &text);
                rt.take_in(&dir, &|path| path.ends_with(&out));
                let got = query(db, &format!("read_csv(\"{out}\", {name})"));
                assert_eq!(want, got, "file {n} of {name}: {schema}");
                let file = std::fs::read_to_string(dir.join(&out)).expect("the export");
                alone += usize::from(file.contains("\n\n"));
            }
        }
    });
    assert!(alone > 0, "no file holds an empty line alone");
}

/// Contract: an export writes each field in the columns and the form interop.md 2.2 and 2.3 give
/// its type.
#[test]
fn an_export_writes_the_columns_and_the_cells_the_specification_gives() {
    let dir = Scratch::new("files", "export");
    let schema = format!(
        "{DECLS}add type S {{ h: I8 }} = A {{ t: Text }} | B
add type R = {{ b: Bool, c: Cents, k: Key us, m: Option (Key ms), e: Option Text, n: Option Text, l: Level, o: Option (Option I64), s: S }}
"
    );
    let row = r#"R { b: True, c: Cents(5), k: us.key("z"), m: Some { value: ms.key(a: 1, b: "x") }, e: Some { value: "" }, n: None, l: High, o: Some { value: None }, s: A { h: 1, t: "a,\"b" } }"#;
    with_db(&dir, &schema, |_, db| {
        for (sums, want) in [
            (
                "",
                "b,c,k,m.a,m.b,e,n,l,o.tag,o.Some.value,s.h,s.tag,s.A.t\n\
                 true,5,z,1,x,\"\",,High,Some,,1,A,\"a,\"\"b\"\n",
            ),
            (
                "sums text",
                "b,c,k,m.a,m.b,e,n,l,o,s\n\
                 true,5,z,1,x,\"\",,High,Some { value: None },\"A { h: 1, t: \"\"a,\\\"\"b\"\" }\"\n",
            ),
        ] {
            let out = format!("out{}.csv", sums.len());
            let ty = Ty::Rec("R".into(), String::new(), Vec::new());
            let text = format!("export {} to \"{out}\" {sums}", source(&ty, &[row.into()]));
            result(db, &text);
            let got = std::fs::read_to_string(dir.join(&out)).expect("the export");
            assert_eq!(want, got, "{sums}");
        }
    });
}
