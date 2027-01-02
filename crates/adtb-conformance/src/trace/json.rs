//! The JSON a trace and an observed file hold: descriptors read as a consumer reads them, wire
//! values rendered by their type, and the outcome of each operation.

use std::collections::BTreeMap;
use std::sync::LazyLock;

use adtb_wire::wire::{self, Ctor, Field, Limits, Reader, ResultType, Type, Value};
use serde_json::{Map, Value as Json, json};

use crate::parity::{Completion, Item, Outcome, Pos, hex, type_hex};

/// One callable of a bundle descriptor.
#[derive(Clone, Debug)]
pub(crate) struct Call {
    pub(crate) name: String,
    pub(crate) params: Vec<(String, Type)>,
    pub(crate) result: Type,
}

/// A bundle a descriptor describes.
#[derive(Clone, Debug)]
pub(crate) struct DescribedBundle {
    pub(crate) name: String,
    /// Its callables by ordinal.
    pub(crate) calls: BTreeMap<u32, Call>,
}

/// A descriptor read: the prelude's `Error` and, for a bundle's, the bundle.
#[derive(Clone, Debug)]
pub(crate) struct Descriptor {
    pub(crate) error: Type,
    pub(crate) bundle: Option<DescribedBundle>,
}

/// Returns the JSON `text` holds, nested to any depth: a descriptor or a trace nests a level or
/// more for each level of a wire type, which nests to 256.
pub(crate) fn parsed(text: &str) -> Result<Json, String> {
    let mut d = serde_json::Deserializer::from_str(text);
    d.disable_recursion_limit();
    let mut values = d.into_iter::<Json>();
    match (values.next(), values.next()) {
        (Some(json), None) => json.map_err(|e| e.to_string()),
        (None, _) => Err("no JSON value".into()),
        (Some(_), Some(_)) => Err("more than one JSON value".into()),
    }
}

/// Returns the type of the prelude sum `Error` of the newest edition.
pub(crate) fn error_type() -> Result<&'static Type, String> {
    static ERROR: LazyLock<Result<Type, String>> = LazyLock::new(|| {
        let edition = adtb::edition_descriptor(adtb::EDITIONS[0])?;
        Ok(descriptor(&edition)?.error)
    });
    ERROR.as_ref().map_err(Clone::clone)
}

/// Returns the descriptor `text` holds, refusing one whose `format` is another or whose `version`
/// is not the newest, or that lacks a key that version requires or holds one or a `kind` it does
/// not define.
pub(crate) fn descriptor(text: &str) -> Result<Descriptor, String> {
    let all = parsed(text).map_err(|e| format!("the descriptor: {e}"))?;
    let top = keyed(
        &all,
        &["format", "version", "edition", "prelude", "bundle"],
        "a descriptor",
    )?;
    if top["format"] != "adtb-descriptor" {
        return Err(format!("format {} is not `adtb-descriptor`", top["format"]));
    }
    if top["version"].as_u64() != Some(adtb::NEWEST_DESCRIPTOR.into()) {
        return Err(format!(
            "descriptor version {} is not {}",
            top["version"],
            adtb::NEWEST_DESCRIPTOR
        ));
    }
    text_of(&top["edition"], "edition")?;
    let prelude = keyed(
        &top["prelude"],
        &["error", "notice", "principal", "bool", "option"],
        "prelude",
    )?;
    ty(&prelude["notice"])?;
    ty(&prelude["principal"])?;
    let bundle = match &top["bundle"] {
        Json::Null => None,
        b => {
            let b = keyed(b, &["name", "pins", "catalog", "calls"], "bundle")?;
            let pins = keyed(&b["pins"], &["position", "hash"], "pins")?;
            if !b["catalog"].is_null() {
                keyed(&b["catalog"], &["position", "hash"], "catalog")?;
            }
            let mut calls = BTreeMap::new();
            for c in b["calls"].as_array().ok_or("calls is no array")? {
                let c = keyed(
                    c,
                    &["ordinal", "name", "kind", "params", "result"],
                    "a call",
                )?;
                let ordinal = (c["ordinal"].as_u64()).and_then(|o| u32::try_from(o).ok());
                let mut params = Vec::new();
                for p in c["params"].as_array().ok_or("params is no array")? {
                    let p = keyed(p, &["name", "type"], "a parameter")?;
                    params.push((text_of(&p["name"], "name")?, ty(&p["type"])?));
                }
                let call = Call {
                    name: text_of(&c["name"], "name")?,
                    params,
                    result: ty(&c["result"])?,
                };
                calls.insert(ordinal.ok_or("an ordinal is no integer")?, call);
            }
            let name = text_of(&b["name"], "name")?;
            decimal(&pins["position"])?;
            text_of(&pins["hash"], "hash")?;
            Some(DescribedBundle { name, calls })
        }
    };
    Ok(Descriptor {
        error: ty(&prelude["error"])?,
        bundle,
    })
}

/// Returns the members of object `j`, refusing one whose keys are not exactly `keys`.
fn keyed<'j>(j: &'j Json, keys: &[&str], what: &str) -> Result<&'j Map<String, Json>, String> {
    let o = j
        .as_object()
        .ok_or_else(|| format!("{what} is no object"))?;
    let mut held: Vec<&str> = o.keys().map(String::as_str).collect();
    let mut want = keys.to_vec();
    held.sort_unstable();
    want.sort_unstable();
    if held != want {
        return Err(format!("{what} holds keys {held:?}, not {want:?}"));
    }
    Ok(o)
}

fn text_of(j: &Json, what: &str) -> Result<String, String> {
    j.as_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("{what} is no string"))
}

fn decimal(j: &Json) -> Result<u64, String> {
    (j.as_str().and_then(|s| s.parse().ok())).ok_or_else(|| format!("{j} is no decimal string"))
}

/// Returns the kind of the type or type argument `j`.
fn kind_of(j: &Json) -> Result<&str, String> {
    let kind = j.get("kind").and_then(Json::as_str);
    kind.ok_or_else(|| "a type has no kind".to_owned())
}

/// Returns the members of the type or type argument `j` of kind `kind`, refusing one whose keys
/// beside its kind are not exactly `keys`.
fn only<'j>(j: &'j Json, kind: &str, keys: &[&str]) -> Result<&'j Map<String, Json>, String> {
    keyed(j, &[&["kind"], keys].concat(), &format!("type {kind}"))
}

fn array<'j>(j: &'j Json, what: &str) -> Result<&'j [Json], String> {
    let all = j.as_array().map(Vec::as_slice);
    all.ok_or_else(|| format!("{what} is no array"))
}

/// Check the type arguments `j` of a declared type. A wire type states none, so none is kept.
fn arguments(j: &Json) -> Result<(), String> {
    array(j, "args")?.iter().try_for_each(argument)
}

fn argument(j: &Json) -> Result<(), String> {
    let kind = kind_of(j)?;
    let only = |keys: &[&str]| only(j, kind, keys);
    let fields = |j: &Json| {
        array(j, "fields")?.iter().try_for_each(|f| {
            let f = keyed(f, &["name", "type"], "a field")?;
            text_of(&f["name"], "name")?;
            argument(&f["type"])
        })
    };
    let chosen = |j: &Json| match j {
        Json::Null => Ok(()),
        j => (array(j, "ctors")?.iter()).try_for_each(|c| text_of(c, "a name").map(drop)),
    };
    match kind {
        "record" => fields(&only(&["fields"])?["fields"]),
        "sum" => (array(&only(&["ctors"])?["ctors"], "ctors")?.iter()).try_for_each(|c| {
            let c = keyed(c, &["tag", "name", "fields"], "a constructor")?;
            decimal(&c["tag"])?;
            text_of(&c["name"], "name")?;
            fields(&c["fields"])
        }),
        "set" => argument(&only(&["element"])?["element"]),
        "tag" => argument(&only(&["of"])?["of"]),
        "key" => {
            let o = only(&["relation", "ctors"])?;
            text_of(&o["relation"], "relation")?;
            chosen(&o["ctors"])
        }
        "declared" => {
            let o = only(&["name", "args", "ctors"])?;
            text_of(&o["name"], "name")?;
            arguments(&o["args"])?;
            chosen(&o["ctors"])
        }
        "newtype" => Err("a type argument states a newtype as declared".into()),
        // A base type is stated as it is where it is no argument.
        _ => ty(j).map(drop),
    }
}

/// Returns the wire type the JSON form `j` describes.
pub(crate) fn ty(j: &Json) -> Result<Type, String> {
    let kind = kind_of(j)?;
    let only = |keys: &[&str]| only(j, kind, keys);
    let fields = |f: &Json| -> Result<Vec<Field>, String> {
        (f.as_array().ok_or("fields is no array")?.iter())
            .map(|f| {
                let f = keyed(f, &["name", "type"], "a field")?;
                Ok(Field {
                    name: text_of(&f["name"], "name")?,
                    ty: ty(&f["type"])?,
                })
            })
            .collect()
    };
    let base = |t: Type| only(&[]).map(|_| t);
    match kind {
        "I8" => base(Type::I8),
        "I16" => base(Type::I16),
        "I32" => base(Type::I32),
        "I64" => base(Type::I64),
        "F32" => base(Type::F32),
        "F64" => base(Type::F64),
        "Text" => base(Type::Text),
        "Bytes" => base(Type::Bytes),
        "Instant" => base(Type::Instant),
        "Date" => base(Type::Date),
        "Time" => base(Type::Time),
        "DateTime" => base(Type::DateTime),
        "ZonedDateTime" => base(Type::ZonedDateTime),
        "Duration" => base(Type::Duration),
        "Period" => base(Type::Period),
        "SortKey" => base(Type::SortKey),
        "Uuid" => base(Type::Uuid),
        "Decimal" => {
            let o = only(&["scale"])?;
            let scale = o["scale"].as_u64().and_then(|s| u8::try_from(s).ok());
            Ok(Type::Decimal(scale.ok_or("a scale is no byte")?))
        }
        "record" => {
            let o = only(&["name", "args", "fields"])?;
            arguments(&o["args"])?;
            Ok(Type::Record {
                name: text_of(&o["name"], "name")?,
                fields: fields(&o["fields"])?,
            })
        }
        "sum" => {
            let o = only(&["name", "args", "ctors"])?;
            arguments(&o["args"])?;
            let mut ctors = Vec::new();
            for c in o["ctors"].as_array().ok_or("ctors is no array")? {
                let c = keyed(c, &["tag", "name", "fields"], "a constructor")?;
                ctors.push(Ctor {
                    tag: decimal(&c["tag"])?,
                    name: text_of(&c["name"], "name")?,
                    fields: fields(&c["fields"])?,
                });
            }
            Ok(Type::Sum {
                name: text_of(&o["name"], "name")?,
                ctors: ctors.into_iter().collect(),
            })
        }
        "set" => Ok(Type::Set(Box::new(ty(&only(&["element"])?["element"])?))),
        "key" => {
            let o = only(&["relation", "ctors", "value"])?;
            let ctors = (o["ctors"].as_array().ok_or("ctors is no array")?.iter())
                .map(decimal)
                .collect::<Result<_, _>>()?;
            Ok(Type::Key {
                relation: text_of(&o["relation"], "relation")?,
                ctors,
                value: Box::new(ty(&o["value"])?),
            })
        }
        "newtype" => {
            let o = only(&["name", "args", "inner"])?;
            arguments(&o["args"])?;
            Ok(Type::Newtype {
                name: text_of(&o["name"], "name")?,
                inner: Box::new(ty(&o["inner"])?),
            })
        }
        k => Err(format!("kind `{k}` is not one a descriptor defines")),
    }
}

/// Returns the JSON rendering of `v`, a value of `t`, or `None` when it is no value of `t`.
pub(crate) fn value(t: &Type, v: &Value) -> Option<Json> {
    let s = |n: i64| Some(json!(n.to_string()));
    let named = |fs: &[Field], vs: &[Value]| -> Option<Json> {
        if fs.len() != vs.len() {
            return None;
        }
        let mut o = Map::new();
        for (f, v) in fs.iter().zip(vs) {
            o.insert(f.name.clone(), value(&f.ty, v)?);
        }
        Some(Json::Object(o))
    };
    match (t, v) {
        (Type::I8 | Type::I16 | Type::I32, Value::Int(n)) => Some(json!(n)),
        (Type::I64, Value::Int(n))
        | (Type::Instant, Value::Instant(n))
        | (Type::Time, Value::Time(n))
        | (Type::DateTime, Value::DateTime(n))
        | (Type::Duration, Value::Duration(n)) => s(*n),
        (Type::F32, Value::F32(f)) => Some(json!(format!("{:08x}", f.to_bits()))),
        (Type::F64, Value::F64(f)) => Some(json!(format!("{:016x}", f.to_bits()))),
        (Type::Decimal(_), Value::Decimal(d)) => Some(json!(d.to_string())),
        (Type::Text, Value::Text(t)) => Some(json!(t)),
        (Type::Bytes, Value::Bytes(b)) | (Type::SortKey, Value::SortKey(b)) => Some(json!(hex(b))),
        (Type::Uuid, Value::Uuid(b)) => Some(json!(hex(b))),
        (Type::Date, Value::Date(d)) => Some(json!(d)),
        (
            Type::ZonedDateTime,
            Value::Zoned {
                local,
                zone,
                offset,
            },
        ) => Some(json!({"local": local.to_string(), "zone": zone, "offset": offset})),
        (Type::Period, Value::Period { months, days }) => {
            Some(json!({"months": months, "days": days}))
        }
        (Type::Record { fields, .. }, Value::Record(vs)) => named(fields, vs),
        (Type::Sum { ctors, .. }, Value::Ctor { tag, fields }) => {
            let c = ctors.iter().find(|c| c.tag == *tag)?;
            Some(json!({"ctor": c.name, "fields": named(&c.fields, fields)?}))
        }
        (Type::Sum { ctors, .. }, Value::Record(fields)) if ctors.len() == 1 => {
            Some(json!({"ctor": ctors[0].name, "fields": named(&ctors[0].fields, fields)?}))
        }
        (Type::Set(e), Value::Set(vs)) => vs.iter().map(|v| value(e, v)).collect(),
        (Type::Key { value: inner, .. } | Type::Newtype { inner, .. }, v) => value(inner, v),
        _ => None,
    }
}

fn limits(bytes: &[u8]) -> Limits {
    Limits {
        bytes: bytes.len(),
        items: bytes.len().saturating_add(1),
    }
}

/// Returns the bytes the hexadecimal `s` spells, `None` when it spells none.
pub(crate) fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len() / 2)
        .map(|i| u8::from_str_radix(s.get(2 * i..2 * i + 2)?, 16).ok())
        .collect()
}

/// Returns each value `bytes` holds, the values of `types` in order, `None` when they do not
/// read or bytes remain.
pub(crate) fn values(types: &[&Type], bytes: &[u8]) -> Option<Vec<Value>> {
    let mut r = Reader::new(bytes, limits(bytes));
    let vs = (types.iter())
        .map(|t| wire::decode(t, &mut r).ok())
        .collect();
    r.finish().ok()?;
    vs
}

/// Returns the type the body of a ResultType message `body` describes.
pub(crate) fn described(body: &[u8]) -> Option<Type> {
    ResultType::read(&mut Reader::new(body, limits(body)))
        .ok()
        .map(|r| r.ty)
}

/// The class and reason names of an error.
pub(crate) struct ErrorNames {
    pub(crate) class: String,
    pub(crate) reason: String,
}

/// Returns the class and reason names of the error whose value of the prelude sum `Error`,
/// `error`, has the encoding `value`.
pub(crate) fn error_names(error: &Type, value: &[u8]) -> Option<ErrorNames> {
    let v = values(&[error], value)?.pop()?;
    let rendered = self::value(error, &v)?;
    let reason = rendered["fields"]["reason"]["ctor"].as_str()?;
    Some(ErrorNames {
        class: rendered["ctor"].as_str()?.to_owned(),
        reason: reason.to_owned(),
    })
}

/// Returns the JSON of outcome `o`, each row with its value rendered and each error with its
/// class and reason named by `error`, the prelude sum's type; or why the operation was not made,
/// which is no outcome of it.
pub(crate) fn outcome(o: &Outcome, error: &Type) -> Result<Json, String> {
    Ok(match o {
        Outcome::Failed { value, .. } => {
            let names = error_names(error, value);
            json!({"failed": {
                "value": hex(value),
                "class": names.as_ref().map(|n| &n.class),
                "reason": names.as_ref().map(|n| &n.reason),
            }})
        }
        Outcome::Unbound(r) => json!({"unbound": r}),
        Outcome::Bound => json!("bound"),
        Outcome::Opened => json!("opened"),
        Outcome::Unsent => json!("unsent"),
        Outcome::Unrun(why) => return Err(why.clone()),
        Outcome::Done {
            items,
            completion,
            attempts,
        } => {
            let pos = |p: Pos| json!([p.epoch, p.lsn, p.history].map(|n| n.to_string()));
            let completion = match completion {
                None => Json::Null,
                Some(Completion::Read(p)) => json!({"read": pos(*p)}),
                Some(Completion::Commit(p)) => json!({"commit": pos(*p)}),
                Some(Completion::Neither) => json!("neither"),
            };
            json!({"done": {
                "items": items.iter().map(item).collect::<Vec<_>>(),
                "completion": completion,
                "attempts": attempts,
            }})
        }
    })
}

fn item(i: &Item) -> Json {
    let ty =
        i.ty.clone()
            .or_else(|| described(i.result_type.as_deref()?));
    let rows: Vec<Json> = (i.rows.iter())
        .map(|r| {
            let v = ty.as_ref().and_then(|t| value(t, &values(&[t], r)?.pop()?));
            json!({"bytes": hex(r), "value": v})
        })
        .collect();
    json!({
        "result_type": i.result_type.as_deref().map(hex),
        "ordered": i.ordered,
        "type": i.ty.as_ref().map(type_hex),
        "unread": i.unread,
        "rows": rows,
    })
}

/// Returns the outcome [`outcome`] wrote as `j`, or why it does not read.
pub(crate) fn outcome_of(j: &Json) -> Result<Outcome, String> {
    let unread = || format!("an outcome does not read: {j}");
    let hexed = |j: &Json| j.as_str().and_then(unhex).ok_or_else(unread);
    Ok(match j {
        Json::String(s) if s == "bound" => Outcome::Bound,
        Json::String(s) if s == "opened" => Outcome::Opened,
        Json::String(s) if s == "unsent" => Outcome::Unsent,
        Json::Object(o) => match o.iter().next() {
            Some((k, f)) if k == "failed" && o.len() == 1 => Outcome::Failed {
                value: hexed(&f["value"])?,
                shown: String::new(),
            },
            Some((k, Json::String(r))) if k == "unbound" => Outcome::Unbound(r.clone()),
            Some((k, d)) if k == "done" => {
                let pos = |p: &Json| -> Option<Pos> {
                    let at = |i: usize| p.get(i)?.as_str()?.parse().ok();
                    Some(Pos {
                        epoch: at(0)?,
                        lsn: at(1)?,
                        history: at(2)?,
                    })
                };
                let c = &d["completion"];
                let completion = match (c, c.get("read"), c.get("commit")) {
                    (Json::Null, ..) => None,
                    (Json::String(s), ..) if s == "neither" => Some(Completion::Neither),
                    (_, Some(p), None) => Some(Completion::Read(pos(p).ok_or_else(unread)?)),
                    (_, None, Some(p)) => Some(Completion::Commit(pos(p).ok_or_else(unread)?)),
                    _ => return Err(unread()),
                };
                let items = (d["items"].as_array().ok_or_else(unread)?.iter())
                    .map(|i| item_of(i).ok_or_else(unread))
                    .collect::<Result<_, _>>()?;
                Outcome::Done {
                    items,
                    completion,
                    attempts: d["attempts"].as_u64(),
                }
            }
            _ => return Err(unread()),
        },
        _ => return Err(unread()),
    })
}

fn item_of(j: &Json) -> Option<Item> {
    let opt_hex = |j: &Json| match j {
        Json::Null => Some(None),
        j => j.as_str().and_then(unhex).map(Some),
    };
    let rows = (j["rows"].as_array()?.iter())
        .map(|r| r["bytes"].as_str().and_then(unhex))
        .collect::<Option<_>>()?;
    Some(Item {
        result_type: opt_hex(&j["result_type"])?,
        rows,
        ordered: j["ordered"].as_bool(),
        ty: match opt_hex(&j["type"])? {
            None => None,
            Some(b) => Some(described(&b)?),
        },
        unread: j["unread"].as_str().map(str::to_owned),
    })
}
