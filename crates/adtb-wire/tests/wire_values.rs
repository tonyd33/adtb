extern crate adtb_heap_cap as _;

use std::collections::BTreeMap;

use adtb_testkit::profile;
use adtb_wire::wire::{
    Ctor, DEPTH, Error, Field, Limits, Reader, ResultType, TextCall, Type, Value, Writer, decode,
    encode,
};

const LIMITS: Limits = Limits {
    bytes: 1 << 20,
    items: 1 << 16,
};

/// The cases of a run in the default profile, each a generated type and a value of it.
const CASES: u64 = 3000;

/// The altered copies of each descriptor and value read, each with one bit flipped.
const ALTERED: usize = 8;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn int(&mut self, min: i64, max: i64) -> i64 {
        match self.below(4) {
            0 => min,
            1 => max,
            _ => {
                let span = max.abs_diff(min).saturating_add(1);
                min.wrapping_add_unsigned(if span == 0 {
                    self.next()
                } else {
                    self.below(span)
                })
            }
        }
    }

    fn name(&mut self) -> String {
        const PARTS: [&str; 6] = ["a", "b", "é", "zz", "ñame", "x1"];
        (0..=self.below(2))
            .map(|_| PARTS[self.below(6) as usize])
            .collect()
    }
}

/// Returns the name of `ty`'s kind, which the floors count.
fn kind(ty: &Type) -> &'static str {
    match ty {
        Type::I8 => "I8",
        Type::I16 => "I16",
        Type::I32 => "I32",
        Type::I64 => "I64",
        Type::F32 => "F32",
        Type::F64 => "F64",
        Type::Decimal(_) => "Decimal",
        Type::Text => "Text",
        Type::Bytes => "Bytes",
        Type::Instant => "Instant",
        Type::Date => "Date",
        Type::Time => "Time",
        Type::DateTime => "DateTime",
        Type::ZonedDateTime => "ZonedDateTime",
        Type::Duration => "Duration",
        Type::Period => "Period",
        Type::SortKey => "SortKey",
        Type::Uuid => "Uuid",
        Type::Record { .. } => "Record",
        Type::Sum { ctors, .. } if ctors.len() == 1 => "Sum1",
        Type::Sum { .. } => "Sum",
        Type::Set(_) => "Set",
        Type::Key { .. } => "Key",
        Type::Newtype { .. } => "Newtype",
    }
}

const KINDS: [&str; 25] = [
    "I8",
    "I16",
    "I32",
    "I64",
    "F32",
    "F64",
    "Decimal",
    "Text",
    "Bytes",
    "Instant",
    "Date",
    "Time",
    "DateTime",
    "ZonedDateTime",
    "Duration",
    "Period",
    "SortKey",
    "Uuid",
    "Record",
    "Sum1",
    "Sum",
    "Set",
    "Key",
    "Newtype",
    "Unit",
];

fn gen_fields(rng: &mut Rng, depth: u32) -> Vec<Field> {
    (0..rng.below(4))
        .map(|i| Field {
            name: format!("{}{i}", rng.name()),
            ty: gen_type(rng, depth + 1),
        })
        .collect()
}

fn gen_type(rng: &mut Rng, depth: u32) -> Type {
    let leaf = depth >= 4;
    match rng.below(if leaf { 18 } else { 24 }) {
        0 => Type::I8,
        1 => Type::I16,
        2 => Type::I32,
        3 => Type::I64,
        4 => Type::F32,
        5 => Type::F64,
        6 => Type::Decimal(rng.below(39) as u8),
        7 => Type::Text,
        8 => Type::Bytes,
        9 => Type::Instant,
        10 => Type::Date,
        11 => Type::Time,
        12 => Type::DateTime,
        13 => Type::ZonedDateTime,
        14 => Type::Duration,
        15 => Type::Period,
        16 => Type::SortKey,
        17 => Type::Uuid,
        18 | 19 => Type::Record {
            name: if rng.below(2) == 0 {
                String::new()
            } else {
                rng.name()
            },
            fields: gen_fields(rng, depth),
        },
        20 => {
            let mut tags: Vec<u64> = Vec::new();
            while tags.len() < 1 + rng.below(4) as usize {
                let t = [1, 2, 3, 127, 128, 1040, 16384, u64::MAX][rng.below(8) as usize];
                if !tags.contains(&t) {
                    tags.push(t);
                }
            }
            Type::Sum {
                name: rng.name(),
                ctors: tags
                    .into_iter()
                    .map(|tag| Ctor {
                        tag,
                        name: rng.name(),
                        fields: gen_fields(rng, depth),
                    })
                    .collect(),
            }
        }
        21 => Type::Set(Box::new(gen_type(rng, depth + 1))),
        22 => Type::Key {
            relation: rng.name(),
            ctors: (0..rng.below(3)).map(|i| 1024 + i).collect(),
            value: Box::new(gen_type(rng, depth + 1)),
        },
        _ => Type::Newtype {
            name: rng.name(),
            inner: Box::new(gen_type(rng, depth + 1)),
        },
    }
}

fn gen_text(rng: &mut Rng) -> String {
    (0..rng.below(4)).map(|_| rng.name()).collect()
}

fn gen_bytes(rng: &mut Rng) -> Vec<u8> {
    (0..rng.below(5)).map(|_| rng.next() as u8).collect()
}

fn gen_value(rng: &mut Rng, ty: &Type) -> Value {
    match ty {
        Type::I8 => Value::Int(rng.int(i8::MIN.into(), i8::MAX.into())),
        Type::I16 => Value::Int(rng.int(i16::MIN.into(), i16::MAX.into())),
        Type::I32 => Value::Int(rng.int(i32::MIN.into(), i32::MAX.into())),
        Type::I64 => Value::Int(rng.int(i64::MIN, i64::MAX)),
        Type::F32 => Value::F32(
            [f32::NAN, f32::INFINITY, 0.0, -1.5, f32::MIN_POSITIVE][rng.below(5) as usize],
        ),
        Type::F64 => {
            Value::F64([f64::NAN, f64::NEG_INFINITY, 0.0, 2.25, f64::MAX][rng.below(5) as usize])
        }
        Type::Decimal(_) => Value::Decimal(i128::from(rng.int(i64::MIN, i64::MAX)) << 32),
        Type::Text => Value::Text(gen_text(rng)),
        Type::Bytes => Value::Bytes(gen_bytes(rng)),
        Type::SortKey => Value::SortKey(gen_bytes(rng)),
        Type::Instant => Value::Instant(rng.int(i64::MIN, i64::MAX)),
        Type::Date => Value::Date(rng.int(i32::MIN.into(), i32::MAX.into()) as i32),
        Type::Time => Value::Time(rng.int(0, 86_399_999_999)),
        Type::DateTime => Value::DateTime(rng.int(i64::MIN, i64::MAX)),
        Type::ZonedDateTime => Value::Zoned {
            local: rng.int(i64::MIN, i64::MAX),
            zone: ["UTC", "Europe/Paris", "America/St_Johns"][rng.below(3) as usize].to_owned(),
            offset: rng.int(-50_400, 50_400) as i32,
        },
        Type::Duration => Value::Duration(rng.int(i64::MIN, i64::MAX)),
        Type::Period => Value::Period {
            months: rng.int(i32::MIN.into(), i32::MAX.into()) as i32,
            days: rng.int(-31, 31) as i32,
        },
        Type::Uuid => Value::Uuid(std::array::from_fn(|_| rng.next() as u8)),
        Type::Record { fields, .. } => {
            Value::Record(fields.iter().map(|f| gen_value(rng, &f.ty)).collect())
        }
        Type::Sum { ctors, .. } => {
            let c = &ctors[rng.below(ctors.len() as u64) as usize];
            Value::Ctor {
                tag: c.tag,
                fields: c.fields.iter().map(|f| gen_value(rng, &f.ty)).collect(),
            }
        }
        Type::Set(elem) => {
            let mut xs: Vec<Value> = Vec::new();
            for _ in 0..rng.below(4) {
                let x = gen_value(rng, elem);
                if !xs.contains(&x) {
                    xs.push(x);
                }
            }
            Value::Set(xs)
        }
        Type::Key { value, .. } => gen_value(rng, value),
        Type::Newtype { inner, .. } => gen_value(rng, inner),
    }
}

/// Returns whether `a` and `b` are one value, each set compared as a set.
fn same(a: &Value, b: &Value) -> bool {
    let all = |xs: &[Value], ys: &[Value]| {
        xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| same(x, y))
    };
    match (a, b) {
        (Value::Set(xs), Value::Set(ys)) => {
            xs.len() == ys.len() && xs.iter().all(|x| ys.iter().any(|y| same(x, y)))
        }
        (Value::Record(xs), Value::Record(ys)) => all(xs, ys),
        (Value::Ctor { tag: s, fields: xs }, Value::Ctor { tag: t, fields: ys }) => {
            s == t && all(xs, ys)
        }
        _ => a == b,
    }
}

fn walk(ty: &Type, f: &mut impl FnMut(&Type)) {
    f(ty);
    match ty {
        Type::Record { fields, .. } => fields.iter().for_each(|x| walk(&x.ty, f)),
        Type::Sum { ctors, .. } => ctors
            .iter()
            .flat_map(|c| &c.fields)
            .for_each(|x| walk(&x.ty, f)),
        Type::Set(t) | Type::Key { value: t, .. } | Type::Newtype { inner: t, .. } => walk(t, f),
        _ => {}
    }
}

fn encoded(ty: &Type, v: &Value) -> Vec<u8> {
    let mut w = Writer::new();
    encode(ty, v, &mut w).unwrap_or_else(|e| panic!("{v:?} of {ty:?} encodes: {e}"));
    w.into_bytes()
}

fn described(ty: &Type) -> Vec<u8> {
    let mut w = Writer::new();
    ty.write(&mut w)
        .unwrap_or_else(|e| panic!("{ty:?} is described: {e}"));
    w.into_bytes()
}

fn result_type(t: &ResultType) -> Vec<u8> {
    let mut w = Writer::new();
    t.write(&mut w)
        .unwrap_or_else(|e| panic!("{t:?} is written: {e}"));
    w.into_bytes()
}

/// Returns whether `names` are not in name order, as a written order can list them.
fn unsorted<'a>(names: impl IntoIterator<Item = &'a String>) -> bool {
    let names: Vec<&String> = names.into_iter().collect();
    names.windows(2).any(|p| p[0] > p[1])
}

/// Returns what `read` makes of `bytes`, with the bytes it consumed.
fn read_whole<T>(
    bytes: &[u8],
    read: impl FnOnce(&mut Reader<'_>) -> Result<T, Error>,
) -> Result<(T, usize), Error> {
    let mut r = Reader::new(bytes, LIMITS);
    let x = read(&mut r)?;
    Ok((x, bytes.len() - r.remaining().len()))
}

/// Check that `read` refuses every strict prefix of `whole` as incomplete, and that each of
/// [`ALTERED`] copies with one bit flipped is refused or read as bytes that encode again to
/// themselves, counting each outcome in `outcomes`.
fn damage(
    seed: u64,
    rng: &mut Rng,
    whole: &[u8],
    read: impl Fn(&[u8]) -> Result<(Vec<u8>, usize), Error>,
    outcomes: &mut BTreeMap<String, usize>,
) {
    for cut in 0..whole.len() {
        let r = read(&whole[..cut]);
        let Err(Error::Incomplete { needed }) = r else {
            panic!("seed {seed}: a prefix of {cut} bytes of {whole:02x?} reads as {r:?}");
        };
        assert!(
            (1..=whole.len() - cut).contains(&needed),
            "seed {seed}: a prefix of {cut} bytes of {whole:02x?} needs {needed} more"
        );
    }
    if whole.is_empty() {
        return;
    }
    for _ in 0..ALTERED {
        let mut altered = whole.to_vec();
        let at = rng.below(whole.len() as u64) as usize;
        altered[at] ^= 1 << rng.below(8);
        let name = match read(&altered) {
            Ok((again, n)) => {
                assert_eq!(again, altered[..n], "seed {seed}: {altered:02x?}");
                "read".to_owned()
            }
            Err(e) => {
                let name = format!("{e:?}");
                name.split([' ', '(', '{']).next().unwrap_or("").to_owned()
            }
        };
        *outcomes.entry(name).or_default() += 1;
    }
}

/// Each generated type's ResultType, its descriptor in the order written and its ordered flag, and
/// each generated value of it read back as written, every strict prefix of either is refused as
/// incomplete, and bytes with one byte altered are either refused with a typed error or read as
/// a value whose encoding is the bytes read, so no input has two readings and none panics.
#[test]
fn values_and_descriptors_round_trip_and_altered_bytes_refuse_or_reencode() {
    let mut reached: BTreeMap<&str, usize> = BTreeMap::new();
    let mut outcomes: BTreeMap<String, usize> = BTreeMap::new();
    for seed in 0..profile::deep(CASES) {
        let mut rng = Rng(seed);
        let ty = gen_type(&mut rng, 0);
        let v = gen_value(&mut rng, &ty);
        walk(&ty, &mut |t| {
            *reached.entry(kind(t)).or_default() += 1;
            if matches!(t, Type::Record { fields, .. } if fields.is_empty()) {
                *reached.entry("Unit").or_default() += 1;
            }
            let written = match t {
                Type::Record { fields, .. } => unsorted(fields.iter().map(|f| &f.name)),
                Type::Sum { ctors, .. } => unsorted(ctors.iter().map(|c| &c.name)),
                _ => false,
            };
            if written {
                *reached.entry("WrittenOrder").or_default() += 1;
            }
        });
        let t = ResultType {
            ty: ty.clone(),
            ordered: rng.below(2) == 1,
        };
        *reached
            .entry(if t.ordered { "Ordered" } else { "Unordered" })
            .or_default() += 1;

        let desc = result_type(&t);
        let (back, used) = read_whole(&desc, ResultType::read).expect("a ResultType reads back");
        assert_eq!((back, used), (t, desc.len()), "seed {seed}");
        let bytes = encoded(&ty, &v);
        let (got, used) =
            read_whole(&bytes, |r| decode(&ty, r)).unwrap_or_else(|e| panic!("seed {seed}: {e}"));
        assert!(same(&got, &v), "seed {seed}: {got:?} read back as {v:?}");
        assert_eq!(used, bytes.len(), "seed {seed}");

        for (whole, is_desc) in [(&desc, true), (&bytes, false)] {
            let read = |b: &[u8]| {
                if is_desc {
                    read_whole(b, ResultType::read).map(|(t, n)| (result_type(&t), n))
                } else {
                    read_whole(b, |r| decode(&ty, r)).map(|(x, n)| (encoded(&ty, &x), n))
                }
            };
            damage(seed, &mut rng, whole, read, &mut outcomes);
        }
    }
    for k in KINDS
        .iter()
        .chain(&["WrittenOrder", "Ordered", "Unordered"])
    {
        profile::assert_reached(k, reached.get(k).copied().unwrap_or(0), 50);
    }
    for o in [
        "read",
        "Incomplete",
        "UnknownTag",
        "NonCanonicalFloat",
        "SetOrder",
        "InvalidUtf8",
        "UnknownDescriptor",
        "InvalidOrdered",
    ] {
        profile::assert_reached(o, outcomes.get(o).copied().unwrap_or(0), 10);
    }
}

/// Contract: the parameters of a text are read up to 65,536 of them, each of a type of at most 65,536
/// bytes, and no more memory than the reader may take is taken for them.
#[test]
fn a_text_holds_no_more_parameters_or_bytes_of_a_type_than_its_limits() {
    let read = |count: usize, params: &[u8], most: usize| {
        let mut w = Writer::new();
        w.text("").expect("no text");
        w.u8(0);
        w.u64(1 << 14);
        w.uvarint(0);
        w.uvarint(count as u64);
        w.fixed(params);
        let call = TextCall::read(&w.into_bytes()).expect("its head reads");
        call.params(most).map(|params| params.len())
    };
    let over = |resource| Error::Limit {
        resource,
        actual: 65_537,
        max: 65_536,
    };
    let flag = [0, 1, 0];
    let most = usize::MAX;
    assert_eq!(Ok(65_536), read(65_536, &flag.repeat(65_536), most));
    assert_eq!(Err(over("parameters")), read(65_537, &[], most));
    let typed = |bytes: usize| {
        let ty = |name: usize| Type::Record {
            name: "n".repeat(name),
            fields: Vec::new(),
        };
        let name = bytes - (described(&ty(1 << 14)).len() - (1 << 14));
        let ty = described(&ty(name));
        assert_eq!(bytes, ty.len());
        [&[0][..], &ty].concat()
    };
    assert_eq!(Ok(1), read(1, &typed(65_536), most));
    assert_eq!(Err(over("type descriptor")), read(1, &typed(65_537), most));

    let set = Type::Set(Box::new(Type::I8));
    let value = Value::Set((0..100).map(Value::Int).collect());
    let set = [vec![0], described(&set), encoded(&set, &value)].concat();
    let most = 100 * size_of::<Value>();
    assert_eq!(Err(Error::Memory { most }), read(1, &set, most));
    assert_eq!(Ok(1), read(1, &set, 2 * most));
}

/// The examples of the wire value encoding, written from the specification by hand.
#[test]
fn the_specification_examples_encode_as_written() {
    let text = |s: &str| Value::Text(s.into());
    let key_uuid = Type::Key {
        relation: "auth::identities".into(),
        ctors: vec![],
        value: Box::new(Type::Uuid),
    };
    let key_seq = Type::Key {
        relation: "auth::users".into(),
        ctors: vec![],
        value: Box::new(Type::I64),
    };
    let field = |name: &str, ty: Type| Field {
        name: name.into(),
        ty,
    };
    let identity = Type::Sum {
        name: "auth::Identity".into(),
        ctors: [(1040, "Apple"), (1041, "EmailPass"), (1042, "Google")]
            .map(|(tag, name)| Ctor {
                tag,
                name: name.into(),
                fields: vec![
                    field("id", key_uuid.clone()),
                    field("user", key_seq.clone()),
                    field("gid", Type::Text),
                ],
            })
            .into_iter()
            .collect(),
    };
    let k = [0xab; 16];
    let google = Value::Ctor {
        tag: 1042,
        fields: vec![Value::Uuid(k), Value::Int(7), text("g-123")],
    };
    let mut want = vec![0x92, 0x08];
    want.extend(k);
    want.extend([7, 0, 0, 0, 0, 0, 0, 0, 5, b'g', b'-', b'1', b'2', b'3']);
    assert_eq!(encoded(&identity, &google), want);

    let login = Type::Sum {
        name: String::new(),
        ctors: vec![
            Ctor {
                tag: 1,
                name: "ByEmail".into(),
                fields: vec![field("email", Type::Text)],
            },
            Ctor {
                tag: 2,
                name: "ByGoogle".into(),
                fields: vec![field("gid", Type::Text)],
            },
        ]
        .into_iter()
        .collect(),
    };
    let by_google = Value::Ctor {
        tag: 2,
        fields: vec![text("g-123")],
    };
    assert_eq!(encoded(&login, &by_google), b"\x02\x05g-123");

    let logins = Type::Record {
        name: String::new(),
        fields: vec![
            field("name", Type::Text),
            field("logins", Type::Set(Box::new(Type::Text))),
        ],
    };
    let ann = Value::Record(vec![
        text("ann"),
        Value::Set(vec![text("a@example.com"), text("g-123")]),
    ]);
    assert_eq!(
        encoded(&logins, &ann),
        b"\x03ann\x02\x05g-123\x0da@example.com"
    );

    let unit = Type::Record {
        name: String::new(),
        fields: vec![],
    };
    assert_eq!(described(&unit), [0x20, 0x00, 0x00]);
    let report = ResultType {
        ty: unit.clone(),
        ordered: false,
    };
    assert_eq!(result_type(&report), [0x20, 0x00, 0x00, 0x00]);
    assert_eq!(
        read_whole(&[0x04, 0x02], ResultType::read).map(|_| ()),
        Err(Error::InvalidOrdered(2))
    );
    assert_eq!(encoded(&unit, &Value::Record(vec![])), b"");
    let mut w = Writer::new();
    key_uuid.write(&mut w).expect("a key describes");
    let mut want = vec![0x23, 16];
    want.extend(b"auth::identities");
    want.extend([0x00, 0x12]);
    assert_eq!(w.into_bytes(), want);
}

/// A value not of its type, or not canonical, is refused rather than written.
#[test]
fn values_outside_their_type_are_refused() {
    let refused = |ty: Type, v: Value| {
        let mut w = Writer::new();
        encode(&ty, &v, &mut w).expect_err("refused")
    };
    assert_eq!(refused(Type::I8, Value::Int(128)), Error::NotOfType);
    assert_eq!(
        refused(Type::I32, Value::Text("1".into())),
        Error::NotOfType
    );
    assert_eq!(
        refused(Type::F64, Value::F64(-0.0)),
        Error::NonCanonicalFloat
    );
    assert_eq!(
        refused(Type::F32, Value::F32(f32::from_bits(0x7fc0_0001))),
        Error::NonCanonicalFloat
    );
    assert_eq!(
        refused(Type::Text, Value::Text("e\u{301}".into())),
        Error::NonNfcText
    );
    assert_eq!(
        refused(
            Type::Set(Box::new(Type::I64)),
            Value::Set(vec![Value::Int(1), Value::Int(1)])
        ),
        Error::NotOfType
    );
    let one = Type::Sum {
        name: "m::S".into(),
        ctors: vec![Ctor {
            tag: 5,
            name: "A".into(),
            fields: vec![],
        }]
        .into_iter()
        .collect(),
    };
    assert_eq!(
        refused(
            one,
            Value::Ctor {
                tag: 6,
                fields: vec![]
            }
        ),
        Error::NotOfType
    );
}

/// A descriptor nesting [`DEPTH`] types reads; one nesting deeper is refused at the limit. A type
/// nesting [`DEPTH`] levels through each kind that nests writes and reads back, as does a value of
/// it, and one a level deeper is refused before it is written.
#[test]
fn descriptors_nest_to_the_depth_limit_and_no_deeper() {
    let nested = |n: usize| {
        let mut b = vec![0x22; n - 1];
        b.push(0x04);
        b
    };
    let past = Error::Limit {
        resource: "depth",
        actual: DEPTH as u64 + 1,
        max: DEPTH as u64,
    };
    let ok = nested(DEPTH);
    assert_eq!(read_whole(&ok, Type::read).map(|(_, n)| n), Ok(ok.len()));
    assert_eq!(
        read_whole(&nested(DEPTH + 1), Type::read).map(|_| ()),
        Err(past.clone())
    );
    fn field(ty: Type) -> Vec<Field> {
        vec![Field {
            name: "f".into(),
            ty,
        }]
    }
    type Wrap = (&'static str, fn(Type) -> Type, fn(Value) -> Value);
    let wraps: [Wrap; 5] = [
        (
            "Record",
            |t| Type::Record {
                name: String::new(),
                fields: field(t),
            },
            |v| Value::Record(vec![v]),
        ),
        (
            "Sum",
            |t| Type::Sum {
                name: "s".into(),
                ctors: vec![Ctor {
                    tag: 1,
                    name: "A".into(),
                    fields: field(t),
                }]
                .into_iter()
                .collect(),
            },
            |v| Value::Ctor {
                tag: 1,
                fields: vec![v],
            },
        ),
        ("Set", |t| Type::Set(Box::new(t)), |v| Value::Set(vec![v])),
        (
            "Key",
            |t| Type::Key {
                relation: "r".into(),
                ctors: vec![1024],
                value: Box::new(t),
            },
            |v| v,
        ),
        (
            "Newtype",
            |t| Type::Newtype {
                name: "n".into(),
                inner: Box::new(t),
            },
            |v| v,
        ),
    ];
    for (kind, wrap, wrap_value) in wraps {
        let deepest = (1..DEPTH).fold(Type::I64, |t, _| wrap(t));
        let desc = described(&deepest);
        assert_eq!(
            read_whole(&desc, Type::read),
            Ok((deepest.clone(), desc.len())),
            "{kind}"
        );
        let value = (1..DEPTH).fold(Value::Int(7), |v, _| wrap_value(v));
        let mut w = Writer::new();
        encode(&deepest, &value, &mut w).expect("a value of the type encodes");
        let bytes = w.into_bytes();
        assert_eq!(
            read_whole(&bytes, |r| decode(&deepest, r)),
            Ok((value, bytes.len())),
            "{kind}"
        );
        let mut w = Writer::new();
        assert_eq!(wrap(deepest).write(&mut w), Err(past.clone()), "{kind}");
        assert_eq!(w.into_bytes(), Vec::<u8>::new(), "{kind}");
    }
    let dup = [0x21, 0, 2, 1, 1, b'A', 0, 1, 1, b'B', 0];
    assert_eq!(
        read_whole(&dup, Type::read).map(|_| ()),
        Err(Error::DuplicateTag(1))
    );
    assert_eq!(
        read_whole(&[0x21, 0, 0], Type::read).map(|_| ()),
        Err(Error::EmptySum)
    );
}
