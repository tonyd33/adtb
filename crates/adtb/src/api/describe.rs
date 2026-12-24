//! Descriptors: the JSON a client generator reads in place of the schema language, holding each
//! callable of a bundle with its ordinal and the wire form of each type it takes and returns.

use std::fmt::Write as _;

use adtb_lang::ast::Version;
use adtb_lang::evolve::Failed;
use adtb_lang::parse::parse_bundle;
use adtb_lang::schema::{self, Schema, TypeDefKind, ctor};
use adtb_lang::signature::{self, CallKind, ReplayError};
use adtb_lang::translate::OfLog;
use adtb_lang::types::{Fields, KeyCtors, RelRef, Ty, TypeId};
use adtb_wire::wire::{DEPTH, Type, levels};

use crate::catalog::{
    Build, BuiltCtor, TypeHead, base, relation_name, result_type, type_name, walk, wire_tag,
};

use super::bundle::EDITION;
use super::text::parse_new;

/// The descriptor format versions this engine writes, the newest last.
pub const DESCRIPTOR_FORMATS: [u32; 3] = [1, NOTICES, ARGUMENTS];

/// The newest of [`DESCRIPTOR_FORMATS`].
pub const NEWEST_DESCRIPTOR: u32 = DESCRIPTOR_FORMATS[DESCRIPTOR_FORMATS.len() - 1];

/// The format that added the prelude's `Notice`.
const NOTICES: u32 = 2;

/// The format that added the type arguments of declared types.
const ARGUMENTS: u32 = 3;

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
        let typed = |what: String, ty: &Ty, result: bool| {
            type_json(schema, ty, format, result)
                .map_err(|why| format!("{what} of `{}` {why}", c.name))
        };
        let mut params = Vec::new();
        for (name, ty) in &c.params {
            let t = typed(format!("parameter `{name}`"), ty, false)?;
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
            ("result", typed("the result".into(), &c.result, true)?),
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
    let principal = type_json(schema, &principal, format, false)
        .map_err(|why| format!("the schema's `Principal` {why}"))?;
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
    descriptor(format, &header.edition, principal, bundle)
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
    let principal = type_json(&prelude, &principal, format, false)
        .map_err(|why| format!("the prelude's `Principal` {why}"))?;
    descriptor(format, edition_name, principal, Json::Null)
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

/// Returns the whole descriptor of format `format` around `principal` and `bundle`, or why the
/// prelude has no form in it.
fn descriptor(format: u32, edition: &str, principal: Json, bundle: Json) -> Result<String, String> {
    let p = prelude_schema()?;
    let sum = |name: &str, def| {
        type_json(&p, &data(def), format, false)
            .map_err(|why| format!("the prelude's `{name}` {why}"))
    };
    let ids = |def: TypeId, ctors: [(&'static str, u32); 2]| -> Result<Json, String> {
        let id = |(name, at)| {
            let id = wire_tag(&p, def, at).ok_or_else(|| format!("`{name}` has no id"))?;
            Ok((name, Json::Str(id.to_string())))
        };
        ctors
            .into_iter()
            .map(id)
            .collect::<Result<_, String>>()
            .map(Json::Obj)
    };
    let mut prelude = vec![("error", sum("Error", p.prelude().error())?)];
    if format >= NOTICES {
        prelude.push(("notice", sum("Notice", p.prelude().notice())?));
    }
    let bool_ids = [("False", ctor::FALSE), ("True", ctor::TRUE)];
    let option_ids = [("None", ctor::NONE), ("Some", ctor::SOME)];
    prelude.extend([
        ("principal", principal),
        ("bool", ids(p.prelude().bool(), bool_ids)?),
        ("option", ids(p.prelude().option(), option_ids)?),
    ]);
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
    Ok(out)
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

/// The JSON of a type or of a type argument, with the levels it nests as [`DEPTH`] counts them, a
/// type argument a level below the type that takes it.
#[derive(Clone)]
struct Node {
    json: Json,
    depth: usize,
}

/// The forms of a declared type's arguments, in the order of its parameters.
#[derive(Default)]
struct Args(Vec<Node>);

/// The builder of the JSON form of types, one object per node of the wire type keyed by `kind`,
/// each declared type with its arguments when `args`.
struct Forms {
    args: bool,
}

/// Returns the node of kind `kind` whose members beside it are `rest`, over nodes of `depths`.
fn node(
    kind: &'static str,
    mut rest: Vec<(&'static str, Json)>,
    depths: impl IntoIterator<Item = usize>,
) -> Node {
    rest.insert(0, ("kind", Json::text(kind)));
    Node {
        json: Json::Obj(rest),
        depth: levels(depths),
    }
}

/// Returns the JSON of `fields` and the depth of each.
fn fields_json(fields: Vec<(String, Node)>) -> (Json, Vec<usize>) {
    let depths = fields.iter().map(|(_, n)| n.depth).collect();
    let all = (fields.into_iter())
        .map(|(name, n)| Json::Obj(vec![("name", Json::Str(name)), ("type", n.json)]))
        .collect();
    (Json::Arr(all), depths)
}

/// Returns the JSON of `ctors` and the depth of each of their fields.
fn ctors_json(ctors: Vec<BuiltCtor<Node>>) -> (Json, Vec<usize>) {
    let mut depths = Vec::new();
    let all = (ctors.into_iter())
        .map(|c| {
            let (fields, below) = fields_json(c.fields);
            depths.extend(below);
            Json::Obj(vec![
                ("tag", Json::Str(c.tag.to_string())),
                ("name", Json::Str(c.name)),
                ("fields", fields),
            ])
        })
        .collect();
    (Json::Arr(all), depths)
}

impl Forms {
    /// Returns the node of kind `kind` of the type `head`, its members after its name and arguments
    /// `rest`.
    fn of(
        &self,
        kind: &'static str,
        head: TypeHead<Args>,
        rest: (&'static str, Json),
        mut depths: Vec<usize>,
    ) -> Node {
        let mut members = vec![("name", Json::Str(head.name))];
        if self.args {
            let Args(args) = head.args;
            depths.extend(args.iter().map(|a| a.depth));
            let args = args.into_iter().map(|a| a.json).collect();
            members.push(("args", Json::Arr(args)));
        }
        members.push(rest);
        node(kind, members, depths)
    }
}

impl Build for Forms {
    type Out = Node;
    type Args = Args;

    fn args(&mut self, schema: &Schema, args: &[Ty]) -> Option<Args> {
        if !self.args {
            return Some(Args::default());
        }
        let all = args.iter().map(|a| argument(schema, a));
        all.collect::<Option<_>>().map(Args)
    }

    fn base(&mut self, ty: Type) -> Node {
        base_node(&ty)
    }

    fn record_type(&mut self, head: TypeHead<Args>, fields: Vec<(String, Node)>) -> Node {
        let (fields, depths) = fields_json(fields);
        self.of("record", head, ("fields", fields), depths)
    }

    fn sum(&mut self, head: TypeHead<Args>, ctors: Vec<BuiltCtor<Node>>) -> Node {
        let (ctors, depths) = ctors_json(ctors);
        self.of("sum", head, ("ctors", ctors), depths)
    }

    fn set(&mut self, elem: Node) -> Node {
        node("set", vec![("element", elem.json)], [elem.depth])
    }

    fn key(&mut self, relation: String, ctors: Vec<u64>, value: Node) -> Node {
        let ctors = ctors.iter().map(|c| Json::Str(c.to_string())).collect();
        let members = vec![
            ("relation", Json::Str(relation)),
            ("ctors", Json::Arr(ctors)),
            ("value", value.json),
        ];
        node("key", members, [value.depth])
    }

    fn newtype(&mut self, head: TypeHead<Args>, inner: Node) -> Node {
        self.of("newtype", head, ("inner", inner.json), vec![inner.depth])
    }
}

/// Returns the form of type argument `ty`: which type it is, a declared one by its name, its own
/// arguments and its constructors, and never what it holds. Returns `None` for a type no value of a
/// result takes.
fn argument(schema: &Schema, ty: &Ty) -> Option<Node> {
    let named = |fs: &Fields| -> Option<Vec<(String, Node)>> {
        (fs.written())
            .map(|(_, (name, ty))| Some((name.clone(), argument(schema, ty)?)))
            .collect()
    };
    Some(match ty {
        Ty::Base(b) => base_node(&base(*b)),
        Ty::Data { def, args, ctors } => {
            let args: Vec<Node> = (args.iter())
                .map(|a| argument(schema, a))
                .collect::<Option<_>>()?;
            let depths: Vec<usize> = args.iter().map(|a| a.depth).collect();
            let args = args.into_iter().map(|a| a.json).collect();
            let members = vec![
                ("name", Json::Str(type_name(schema, *def))),
                ("args", Json::Arr(args)),
                ("ctors", chosen(schema, *def, ctors.as_deref())?),
            ];
            node("declared", members, depths)
        }
        Ty::Key {
            rel: RelRef::Declared(rel),
            ctors,
        } => {
            let only = match ctors {
                KeyCtors::All => None,
                KeyCtors::Only(set) => Some(&set[..]),
                KeyCtors::Late(_) => return None,
            };
            let ctors = chosen(schema, schema.relation(*rel).elem_def, only)?;
            let relation = Json::Str(relation_name(schema, *rel));
            node("key", vec![("relation", relation), ("ctors", ctors)], [])
        }
        Ty::Tag(of) => {
            let of = argument(schema, of)?;
            node("tag", vec![("of", of.json)], [of.depth])
        }
        Ty::Set(t) | Ty::NonEmpty(t) => {
            let element = argument(schema, t)?;
            node("set", vec![("element", element.json)], [element.depth])
        }
        Ty::Unit => node("record", vec![("fields", Json::Arr(Vec::new()))], []),
        Ty::Record(fs) => {
            let (fields, depths) = fields_json(named(fs)?);
            node("record", vec![("fields", fields)], depths)
        }
        Ty::Sum { ctors, sel } => {
            let mut built = Vec::new();
            for ((at, (name, fs)), tag) in ctors.written().zip(1..) {
                if sel.as_ref().is_none_or(|s| s.contains(&(at as u32))) {
                    let (name, fields) = (name.clone(), named(fs)?);
                    built.push(BuiltCtor { tag, name, fields });
                }
            }
            let (ctors, depths) = ctors_json(built);
            node("sum", vec![("ctors", ctors)], depths)
        }
        Ty::Param(_)
        | Ty::Key {
            rel: RelRef::Ahead(_),
            ..
        }
        | Ty::Group(..)
        | Ty::Fn(..)
        | Ty::Change => return None,
    })
}

/// Returns the names of the constructors `only` of declared type `def`, null for every one.
fn chosen(schema: &Schema, def: TypeId, only: Option<&[u32]>) -> Option<Json> {
    let (Some(only), TypeDefKind::Sum { ctors, .. }) = (only, &schema.ty(def).kind) else {
        return Some(Json::Null);
    };
    if only.len() == ctors.len() {
        return Some(Json::Null);
    }
    let name = |c: &u32| Some(Json::text(&ctors.get(*c as usize)?.name));
    only.iter().map(name).collect::<Option<_>>().map(Json::Arr)
}

/// Returns the node of base type `t`.
///
/// Preconditions: `t` holds no other type.
fn base_node(t: &Type) -> Node {
    let kind = match t {
        Type::I8 => "I8",
        Type::I16 => "I16",
        Type::I32 => "I32",
        Type::I64 => "I64",
        Type::F32 => "F32",
        Type::F64 => "F64",
        Type::Decimal(scale) => {
            let scale = Json::Num(u64::from(*scale));
            return node("Decimal", vec![("scale", scale)], []);
        }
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
        Type::Record { .. }
        | Type::Sum { .. }
        | Type::Set(_)
        | Type::Key { .. }
        | Type::Newtype { .. } => panic!("a walk gives no base type that holds another"),
    };
    node(kind, Vec::new(), [])
}

/// Returns the JSON form of `ty` in format `format`, or why it has none. The set a `result` is
/// counts no level, as it counts none on the wire.
fn type_json(schema: &Schema, ty: &Ty, format: u32, result: bool) -> Result<Json, String> {
    let mut forms = Forms {
        args: format >= ARGUMENTS,
    };
    let all = walk(&mut forms, schema, ty).ok_or("has no wire type")?;
    let depth = all.depth - usize::from(result && matches!(ty, Ty::Set(_) | Ty::NonEmpty(_)));
    if depth > DEPTH {
        return Err(format!(
            "nests {depth} levels deep with its type arguments, past the limit of {DEPTH}"
        ));
    }
    Ok(all.json)
}

/// A JSON value as a descriptor writes it, each object's keys in the order given.
#[derive(Clone)]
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

#[cfg(test)]
#[path = "tests/describe.rs"]
mod tests;
