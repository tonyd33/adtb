//! Numbers of each type, printed and read back by the engine as a literal, a pattern, a key's
//! value, the text of `parse` and a cell of a file. Each reaches the engine as a parameter too,
//! which no text writes, and equals what each text reads as.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use adtb::Value as Val;
use adtb_lang::textual::{Form, Scalar, Textual};
use adtb_lang::types::{Base, Ty};
use adtb_testkit::draw::draw;
use adtb_testkit::scratch::Scratch;

use super::{
    CallOptions, Config, Database, Got, Log, OpenOptions, Rng, Sim, SimRuntime, Value, close,
    creating, engine_failed, got_of, process, profile, textual,
};

/// Numbers drawn of each type in the default profile.
const DRAWS: u64 = 40;

const TYPES: [(&str, Base); 11] = [
    ("I8", Base::I8),
    ("I16", Base::I16),
    ("I32", Base::I32),
    ("I64", Base::I64),
    ("Decimal 0", Base::Decimal(0)),
    ("Decimal 2", Base::Decimal(2)),
    ("Decimal 20", Base::Decimal(20)),
    ("Decimal 38", Base::Decimal(38)),
    ("F32", Base::F32),
    ("F64", Base::F64),
    ("Duration", Base::Duration),
];

/// The ends of each float type and numbers that a second rounding moves.
const EDGES: [f64; 12] = [
    0.976_976_156_052_906_1,
    33_710_362_093.000_042,
    f64::MAX,
    f64::MIN,
    f64::MIN_POSITIVE,
    5e-324,
    f32::MAX as f64,
    f32::MIN_POSITIVE as f64,
    1e-45,
    7.038_531e-26,
    0.1,
    1e16,
];

/// Returns number `i` drawn of type `b`: an integer's or a decimal's ends among them.
fn number<V: Textual>(rng: &mut Rng, b: Base, i: usize) -> V {
    let unit = (rng.next_u64() >> 11) as f64 / (1u64 << 53) as f64;
    let wide = match EDGES.get(i) {
        Some(x) => *x,
        None => unit * 10f64.powi(rng.below(20) as i32 - 5),
    };
    match b {
        Base::F64 if i % 4 != 3 => V::of_scalar(Scalar::F64(wide), b),
        Base::F32 if i % 4 != 3 => {
            let x = wide as f32;
            V::of_scalar(Scalar::F32(if x.is_finite() { x } else { f32::MIN }), b)
        }
        _ => draw(rng, &Form::Base(b)),
    }
}

/// Returns the literals that write `v` other than as it prints: the number the standard library
/// formats with an exponent, and with a point and none.
fn respelled(v: &Value) -> Vec<String> {
    let point = |s: String| if s.contains('.') { s } else { s + ".0" };
    match v {
        Value::F64(x) => vec![format!("{x:e}"), point(format!("{x}"))],
        Value::F32(x) => vec![format!("{x:e}"), point(format!("{x}"))],
        _ => Vec::new(),
    }
}

/// The numbers drawn of one type, by how each prints.
struct Drawn {
    ty: Ty,
    numbers: Vec<(String, Value, Val)>,
}

impl Drawn {
    /// Returns the rows of `text`, `p0`, `p1` and so on the numbers.
    fn rows(&self, db: &Database<SimRuntime>, text: &str) -> Vec<Value> {
        let names: Vec<String> = (0..self.numbers.len()).map(|i| format!("p{i}")).collect();
        let given: Vec<(&str, Ty, Val)> = names
            .iter()
            .zip(&self.numbers)
            .map(|(n, (.., v))| (n.as_str(), self.ty.clone(), v.clone()))
            .collect();
        let got = match db.query_text(text, &given, &CallOptions::default()) {
            Ok(mut r) => r.items.pop().map_or(Got::Rows(Vec::new()), got_of),
            Err(e) => engine_failed(e),
        };
        match got {
            Got::Rows(r) => r,
            other => panic!("{other:?}: {text}"),
        }
    }

    /// Fail naming each number `i` that `query`, which reads them by `way`, does not select.
    fn all_read(&self, db: &Database<SimRuntime>, way: &str, query: &str) {
        let got = self.rows(db, query);
        let lost: Vec<&str> = (0..)
            .zip(&self.numbers)
            .filter(|(i, _)| !got.contains(&Value::Int(*i)))
            .map(|(_, (t, ..))| t.as_str())
            .collect();
        assert!(lost.is_empty(), "{way} reads another number than {lost:?}");
    }

    /// Fail unless `holds` is true of each literal of each finite number `pI`, given its place.
    fn each_literal(
        &self,
        db: &Database<SimRuntime>,
        way: &str,
        holds: &dyn Fn(usize, &str) -> String,
    ) {
        let tests: Vec<String> = (self.numbers.iter().enumerate())
            .map(|(i, (printed, v, _))| {
                let finite = !matches!(printed.as_str(), "NaN" | "inf" | "-inf");
                let mut all = "true".to_owned();
                if finite {
                    for l in [printed.clone()].into_iter().chain(respelled(v)) {
                        write!(all, " and ({})", holds(i, &l)).expect("a String takes every write");
                    }
                }
                format!("{{ i: {i}, ok: {all} }}")
            })
            .collect();
        let query = format!("from x in [{}] where x.ok select x.i", tests.join(", "));
        self.all_read(db, way, &query);
    }
}

#[test]
fn a_number_reads_back_as_itself_however_it_is_written() {
    let mut decls = String::from("module app\nadd module app\n");
    for (k, (t, _)) in TYPES.iter().enumerate() {
        writeln!(
            decls,
            "add type R{k} = {{ v: {t}, i: I64 }}\nadd relation r{k} : R{k} key v\n\
             define fn same{k} (x: {t}) -> {t} = x"
        )
        .expect("a String takes every write");
    }
    let root = Scratch::new("differential", "numbers");
    let mut rng = Rng::new(0x9e37_0001);
    let mut long = 0;
    process(&mut Sim::new(0, Config::default()), |rt| {
        let options = OpenOptions {
            file_root: Some(root.to_path_buf()),
            ..creating()
        };
        let db = Database::open_in(rt.clone(), "numbers.adt", &Log::new([decls]), &options)
            .expect("the database opens");
        for (k, (t, b)) in TYPES.into_iter().enumerate() {
            let form = Form::Base(b);
            let mut numbers = BTreeMap::new();
            for i in 0..profile::deep(DRAWS) as usize {
                let mut again = rng.clone();
                let v: Value = number(&mut rng, b, i);
                let of_engine: Val = number(&mut again, b, i);
                let printed = textual::print(&v, &form).expect("a number prints");
                numbers.insert(printed, (v, of_engine));
            }
            let d = Drawn {
                ty: Ty::Base(b),
                numbers: (numbers.into_iter()).map(|(t, (v, e))| (t, v, e)).collect(),
            };
            let digits = |t: &str| t.bytes().filter(u8::is_ascii_digit).count();
            if matches!(b, Base::F64) {
                long += d
                    .numbers
                    .iter()
                    .filter(|(t, ..)| t.contains('.') && digits(t) > 16)
                    .count();
            }
            assert!(d.numbers.len() > 8, "{} numbers of {t}", d.numbers.len());

            d.each_literal(&db, &format!("a literal of {t}"), &|i, l| {
                format!("p{i} == same{k}({l})")
            });
            if !matches!(b, Base::Duration) {
                d.each_literal(&db, &format!("a pattern of {t}"), &|i, l| {
                    format!("match p{i} | {l} -> true | _ -> false")
                });
            }
            let rows: Vec<String> = (0..d.numbers.len())
                .map(|i| format!("R{k} {{ v: p{i}, i: {i} }}"))
                .collect();
            d.rows(&db, &format!("insert r{k} from [{}]", rows.join(", ")));
            d.each_literal(&db, &format!("a key of {t}"), &|i, l| {
                format!("r{k}.key({l}).i == {i}")
            });
            let parsed: Vec<String> = (d.numbers.iter().enumerate())
                .map(|(i, (l, ..))| {
                    format!("{{ i: {i}, ok: ({t}).parse(\"{l}\") == Some {{ value: p{i} }} }}")
                })
                .collect();
            let parsed = parsed.join(", ");
            let query = format!("from x in [{parsed}] where x.ok select x.i");
            d.all_read(&db, &format!("`parse` of {t}"), &query);

            let (mut csv, mut json) = ("v,i\n".to_owned(), String::new());
            let bare = matches!(b, Base::I8 | Base::I16 | Base::I32 | Base::F32 | Base::F64);
            for (i, (l, ..)) in d.numbers.iter().enumerate() {
                let finite = l.ends_with(|c: char| c.is_ascii_digit());
                let cell = if bare && finite {
                    l.clone()
                } else {
                    format!("\"{l}\"")
                };
                writeln!(csv, "{l},{i}").expect("a String takes every write");
                writeln!(json, "{{\"v\":{cell},\"i\":\"{i}\"}}")
                    .expect("a String takes every write");
            }
            for (scan, text) in [("read_csv", csv), ("read_ndjson", json)] {
                std::fs::write(root.join(format!("{k}.{scan}")), text)
                    .expect("the file is written");
                rt.take_in(&root, &|_| true);
                let query = format!(
                    "from x in {scan}(\"{k}.{scan}\", R{k}), y in r{k} \
                     where x.v == y.v and x.i == y.i select x.i"
                );
                d.all_read(&db, &format!("{scan} of {t}"), &query);
            }
        }
        close(db);
    });
    profile::assert_reached("an F64 of over 16 digits and a point", long, 12);
}
