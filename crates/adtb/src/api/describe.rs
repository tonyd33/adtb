//! Descriptors: the JSON a client generator reads in place of the schema language, holding each
//! callable of a bundle with its ordinal and the wire form of each type it takes and returns.

use std::fmt::Write as _;

use adtb_lang::ast::Version;
use adtb_lang::evolve::Failed;
use adtb_lang::parse::parse_bundle;
use adtb_lang::schema::{self, Schema, ctor};
use adtb_lang::signature::{self, CallKind, ReplayError};
use adtb_lang::translate::OfLog;
use adtb_lang::types::{Ty, TypeId};
use adtb_wire::wire::{Field, Type};

use crate::catalog::{result_type, wire_tag};

use super::bundle::EDITION;
use super::text::parse_new;

/// The descriptor format versions this engine writes, the newest last.
pub const DESCRIPTOR_FORMATS: [u32; 2] = [1, NOTICES];

/// The newest of [`DESCRIPTOR_FORMATS`].
pub const NEWEST_DESCRIPTOR: u32 = DESCRIPTOR_FORMATS[DESCRIPTOR_FORMATS.len() - 1];

/// The format that added the prelude's `Notice`.
const NOTICES: u32 = 2;

/// The editions this engine implements.
pub const EDITIONS: [&str; 1] = [EDITION];

/// Returns the wire type a server encodes values of `ty` at, read at `schema`, the schema of a
/// replayed log or a bundle checked over one. Returns `None` for a type no value of a result
/// takes.
pub fn wire_type(schema: &Schema, ty: &Ty) -> Option<Type> {
    result_type(schema, ty)
}

/// Returns the descriptor, in format `format`, of the bundle file `bundle` checked at the version
/// it pins of the migration log `log`.
///
/// Preconditions: the hash the bundle pins its version with is that version's hash in `log`; this
/// function writes it as the bundle states it.
///
/// Fail, naming the cause, on a format this engine does not write, a log that does not replay to
/// the pinned version, a bundle that does not check, a parameter or result with no wire type, a
/// pinned version or catalog version without a hash and an edition this engine does not
/// implement.
pub fn bundle_descriptor(log: &[&str], bundle: &str, format: u32) -> Result<String, String> {
    formatted(format)?;
    let new = parse_new(bundle, std::iter::empty(), parse_bundle)?;
    let header = &new
        .parsed()
        .as_ref()
        .map_err(|ds| joined(ds.iter().map(|d| d.message.as_str())))?
        .header;
    edition(&header.edition)?;
    let pins = header.pins.number;
    let at = usize::try_from(pins)
        .ok()
        .filter(|&n| n <= log.len())
        .ok_or_else(|| {
            format!(
                "the bundle pins version {pins}, and the log holds {} migrations",
                log.len()
            )
        })?;
    let source = signature::replay(log[..at].iter().copied()).map_err(|e| unreplayed(&e))?;
    let hash = stated_hash("version", &header.pins)?;
    let catalog = match &header.catalog {
        Some(c) => Some((c.number, stated_hash("catalog version", c)?)),
        None => None,
    };
    let checked = signature::bundle(&source, bundle, &OfLog::new(&source)).map_err(failed_text)?;
    let schema: &Schema = &checked.schema;
    let mut calls = Vec::new();
    for c in &checked.calls {
        let typed = |what: String, ty: &Ty| {
            wire_type(schema, ty)
                .map(|w| type_json(&w))
                .ok_or_else(|| format!("{what} of `{}` has no wire type", c.name))
        };
        let mut params = Vec::new();
        for (name, ty) in &c.params {
            let t = typed(format!("parameter `{name}`"), ty)?;
            params.push(Json::Obj(vec![("name", Json::text(name)), ("type", t)]));
        }
        let kind = match c.kind {
            CallKind::Query => "query",
            CallKind::Txn => "txn",
            CallKind::Fn => "fn",
        };
        calls.push(Json::Obj(vec![
            ("ordinal", Json::Num(u64::from(c.ordinal))),
            ("name", Json::text(&c.name)),
            ("kind", Json::text(kind)),
            ("params", Json::Arr(params)),
            ("result", typed("the result".into(), &c.result)?),
        ]));
    }
    let version = |n: u64, hash: String| {
        Json::Obj(vec![
            ("position", Json::Str(n.to_string())),
            ("hash", Json::Str(hash)),
        ])
    };
    let principal = Ty::Data {
        def: schema.principal,
        args: Vec::new(),
        ctors: None,
    };
    let principal =
        wire_type(schema, &principal).ok_or("the schema's `Principal` has no wire type")?;
    let bundle = Json::Obj(vec![
        (
            "name",
            Json::Str(format!("{}-{}", header.name.family, header.name.version)),
        ),
        ("pins", version(pins, hash)),
        (
            "catalog",
            catalog.map_or(Json::Null, |(n, h)| version(n, h)),
        ),
        ("calls", Json::Arr(calls)),
    ]);
    Ok(descriptor(
        format,
        &header.edition,
        type_json(&principal),
        bundle,
    ))
}

/// Returns the descriptor, in format `format`, of edition `edition` alone, which a client of an
/// ad hoc session reads.
///
/// Fail, naming the cause, on a format this engine does not write and an edition it does not
/// implement.
pub fn edition_descriptor(edition_name: &str, format: u32) -> Result<String, String> {
    formatted(format)?;
    edition(edition_name)?;
    let prelude = prelude_schema()?;
    let principal = data(prelude.prelude().principal());
    let principal =
        wire_type(&prelude, &principal).ok_or("the prelude's `Principal` has no wire type")?;
    Ok(descriptor(
        format,
        edition_name,
        type_json(&principal),
        Json::Null,
    ))
}

fn formatted(format: u32) -> Result<(), String> {
    if DESCRIPTOR_FORMATS.contains(&format) {
        return Ok(());
    }
    let formats: Vec<String> = DESCRIPTOR_FORMATS.iter().map(u32::to_string).collect();
    Err(format!(
        "descriptor format {format} is not one this engine writes: {}",
        formats.join(", ")
    ))
}

fn edition(name: &str) -> Result<(), String> {
    if name == EDITION {
        return Ok(());
    }
    Err(format!(
        "edition \"{name}\" is not the edition \"{EDITION}\" this engine implements"
    ))
}

/// Returns the schema of the prelude alone, at which errors are encoded.
fn prelude_schema() -> Result<schema::Committed, String> {
    schema::build(&[]).map_err(|_| "the prelude does not build".to_owned())
}

/// Returns the whole descriptor of format `format` around `principal` and `bundle`.
fn descriptor(format: u32, edition: &str, principal: Json, bundle: Json) -> String {
    let (error, notice, bool_ids, option_ids) = match prelude_schema() {
        Ok(p) => {
            let sum = |def| wire_type(&p, &data(def)).map_or(Json::Null, |w| type_json(&w));
            let ids = |def: TypeId, ctors: [(&'static str, u32); 2]| {
                Json::Obj(
                    ctors
                        .into_iter()
                        .map(|(n, at)| {
                            let id = wire_tag(&p, def, at).unwrap_or_default();
                            (n, Json::Str(id.to_string()))
                        })
                        .collect(),
                )
            };
            (
                sum(p.prelude().error()),
                sum(p.prelude().notice()),
                ids(
                    p.prelude().bool(),
                    [("False", ctor::FALSE), ("True", ctor::TRUE)],
                ),
                ids(
                    p.prelude().option(),
                    [("None", ctor::NONE), ("Some", ctor::SOME)],
                ),
            )
        }
        Err(_) => (Json::Null, Json::Null, Json::Null, Json::Null),
    };
    let mut prelude = vec![
        ("error", error),
        ("principal", principal),
        ("bool", bool_ids),
        ("option", option_ids),
    ];
    if format >= NOTICES {
        prelude.insert(1, ("notice", notice));
    }
    let all = Json::Obj(vec![
        ("format", Json::text("adtb-descriptor")),
        ("version", Json::Num(u64::from(format))),
        ("edition", Json::text(edition)),
        ("prelude", Json::Obj(prelude)),
        ("bundle", bundle),
    ]);
    let mut out = String::new();
    all.write(&mut out, 0);
    out.push('\n');
    out
}

fn data(def: TypeId) -> Ty {
    Ty::Data {
        def,
        args: Vec::new(),
        ctors: None,
    }
}

/// Returns the hash `v` states, lowercase, refusing a version `what` names that states none.
fn stated_hash(what: &str, v: &Version) -> Result<String, String> {
    v.hash
        .as_ref()
        .map(|h| h.to_ascii_lowercase())
        .ok_or_else(|| format!("the bundle pins {what} {} without a hash", v.number))
}

fn unreplayed(e: &ReplayError) -> String {
    match e {
        ReplayError::Refused { migration, message } => {
            format!("migration {migration} does not apply: {message}")
        }
        ReplayError::Broken { migration, message } => {
            format!("the engine fails internally on migration {migration}: {message}")
        }
    }
}

fn failed_text(f: Failed<String>) -> String {
    match f {
        Failed::Refused(why) => why,
        Failed::Broken(d) => format!("the engine fails internally: {}", d.message),
    }
}

fn joined<'a>(ms: impl Iterator<Item = &'a str>) -> String {
    ms.collect::<Vec<_>>().join("; ")
}

/// Returns the JSON form of wire type `t`, one object per descriptor node keyed by `kind`.
fn type_json(t: &Type) -> Json {
    let fields = |fs: &[Field]| {
        Json::Arr(
            fs.iter()
                .map(|f| {
                    Json::Obj(vec![
                        ("name", Json::text(&f.name)),
                        ("type", type_json(&f.ty)),
                    ])
                })
                .collect(),
        )
    };
    let kind = |k: &'static str, mut rest: Vec<(&'static str, Json)>| {
        rest.insert(0, ("kind", Json::text(k)));
        Json::Obj(rest)
    };
    match t {
        Type::I8 => kind("I8", vec![]),
        Type::I16 => kind("I16", vec![]),
        Type::I32 => kind("I32", vec![]),
        Type::I64 => kind("I64", vec![]),
        Type::F32 => kind("F32", vec![]),
        Type::F64 => kind("F64", vec![]),
        Type::Decimal(s) => kind("Decimal", vec![("scale", Json::Num(u64::from(*s)))]),
        Type::Text => kind("Text", vec![]),
        Type::Bytes => kind("Bytes", vec![]),
        Type::Instant => kind("Instant", vec![]),
        Type::Date => kind("Date", vec![]),
        Type::Time => kind("Time", vec![]),
        Type::DateTime => kind("DateTime", vec![]),
        Type::ZonedDateTime => kind("ZonedDateTime", vec![]),
        Type::Duration => kind("Duration", vec![]),
        Type::Period => kind("Period", vec![]),
        Type::SortKey => kind("SortKey", vec![]),
        Type::Uuid => kind("Uuid", vec![]),
        Type::Record { name, fields: fs } => kind(
            "record",
            vec![("name", Json::text(name)), ("fields", fields(fs))],
        ),
        Type::Sum { name, ctors } => {
            let ctors = ctors
                .iter()
                .map(|c| {
                    Json::Obj(vec![
                        ("tag", Json::Str(c.tag.to_string())),
                        ("name", Json::text(&c.name)),
                        ("fields", fields(&c.fields)),
                    ])
                })
                .collect();
            kind(
                "sum",
                vec![("name", Json::text(name)), ("ctors", Json::Arr(ctors))],
            )
        }
        Type::Set(e) => kind("set", vec![("element", type_json(e))]),
        Type::Key {
            relation,
            ctors,
            value,
        } => {
            let ctors = ctors.iter().map(|c| Json::Str(c.to_string())).collect();
            kind(
                "key",
                vec![
                    ("relation", Json::text(relation)),
                    ("ctors", Json::Arr(ctors)),
                    ("value", type_json(value)),
                ],
            )
        }
        Type::Newtype { name, inner } => kind(
            "newtype",
            vec![("name", Json::text(name)), ("inner", type_json(inner))],
        ),
    }
}

/// A JSON value as a descriptor writes it, each object's keys in the order given.
enum Json {
    Null,
    Num(u64),
    Str(String),
    Arr(Vec<Json>),
    Obj(Vec<(&'static str, Json)>),
}

impl Json {
    fn text(s: &str) -> Json {
        Json::Str(s.to_owned())
    }

    /// Write this value at indent `depth`, two spaces a level, each array and object member on
    /// a line of its own.
    fn write(&self, out: &mut String, depth: usize) {
        let pad = |out: &mut String, d: usize| out.extend(std::iter::repeat_n("  ", d));
        match self {
            Json::Null => out.push_str("null"),
            Json::Num(n) => write!(out, "{n}").expect("a String takes writes"),
            Json::Str(s) => quoted(out, s),
            Json::Arr(xs) if xs.is_empty() => out.push_str("[]"),
            Json::Obj(xs) if xs.is_empty() => out.push_str("{}"),
            Json::Arr(xs) => {
                out.push_str("[\n");
                for (i, x) in xs.iter().enumerate() {
                    pad(out, depth + 1);
                    x.write(out, depth + 1);
                    out.push_str(if i + 1 < xs.len() { ",\n" } else { "\n" });
                }
                pad(out, depth);
                out.push(']');
            }
            Json::Obj(xs) => {
                out.push_str("{\n");
                for (i, (k, x)) in xs.iter().enumerate() {
                    pad(out, depth + 1);
                    quoted(out, k);
                    out.push_str(": ");
                    x.write(out, depth + 1);
                    out.push_str(if i + 1 < xs.len() { ",\n" } else { "\n" });
                }
                pad(out, depth);
                out.push('}');
            }
        }
    }
}

/// Write `s` as a JSON string, escaping the quote, the backslash and every control character.
fn quoted(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if u32::from(c) < 0x20 => {
                write!(out, "\\u{:04x}", u32::from(c)).expect("a String takes writes");
            }
            c => out.push(c),
        }
    }
    out.push('"');
}
