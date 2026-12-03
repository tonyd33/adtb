//! The page edits of `scribble`, and the probes of the holding `verify` and of a heap's pages.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

use adtb::key::Tid;
use adtb::testing::{Edit, Flags, Header, Laid, Object, PageKind, Pid, Plant, Slot, Testing, Xid};
use adtb::{Database, Value};
use adtb_lang::ids::{engine_field, engine_rel};
use adtb_lang::schema::ValueDef;
use adtb_lang::textual::{Form, print};
use adtb_lang::types::{Ty, TypeId};
use adtb_sim::SimRuntime;

use super::fault::Page;
use super::role::typed;

/// The names of the flags of a version, in bit order.
const FLAGS: [(Flags, &str); 5] = [
    (Flags::MOVED, "MOVED"),
    (Flags::RETAGGED_IN, "RETAGGED_IN"),
    (Flags::HOT_UPDATED, "HOT_UPDATED"),
    (Flags::HEAP_ONLY, "HEAP_ONLY"),
    (Flags::KEPT, "KEPT"),
];

/// Make the edit `body` states to page `pid`, which `page` names: on a heap, directory or store
/// page `kind KIND`, `entry N names PAGE`, `no map`, or `slot N` followed by `broken`,
/// `deleter unreserved`, `inserter unreserved`, `writer unreserved` or `count C`; on an index `entry N again at slot S`, entry N of the
/// index added again naming slot S of its page, or `leftmost leaf ends its level`. Names in `names` the page the edit names besides
/// and the transaction id it writes.
pub(super) fn scribble(
    t: Testing<'_, SimRuntime>,
    page: &Page,
    pid: Pid,
    body: &str,
    names: &mut Names,
) -> Result<(), String> {
    let text = body.trim();
    let bad = || format!("`{text}` is no edit");
    let words: Vec<&str> = text.split(' ').collect();
    let unreserved = t.unreserved();
    let edit = match words[..] {
        ["entry", at, "again", "at", "slot", slot] => {
            let at: usize = at.parse().map_err(|_| bad())?;
            let slot = slot.parse().map_err(|_| bad())?;
            let (held, name) = again(t, page, at, slot)?;
            names.name_page(held, name);
            return Ok(());
        }
        ["leftmost", "leaf", "ends", "its", "level"] => {
            let Page::Index { relation, clause } = page else {
                return Err(format!("`{page}` names no index"));
            };
            let index = t.index(relation, clause).ok_or("no such index")?;
            let planted = t.plant(Plant::EndLeftmostLeaf { index });
            let leaf = planted.map_err(|e| format!("the edit is not made: {e:?}"))?;
            let leaf = leaf.page().ok_or("the edit answers no page")?;
            names.name_page(leaf, format!("the leftmost leaf of {page}"));
            return Ok(());
        }
        ["kind", kind] => Edit::Kind(kind_named(kind).ok_or_else(bad)?),
        ["no", "map"] => Edit::NoMap,
        ["entry", at, "names", ..] => {
            let other = text.splitn(4, ' ').nth(3).ok_or_else(bad)?;
            let other = Page::parse(other).ok_or_else(bad)?;
            let named = other.pid(t)?;
            let at = at.parse().map_err(|_| bad())?;
            names.name_page(named, other.to_string());
            Edit::Entry { at, names: named }
        }
        ["slot", slot, ref rest @ ..] => {
            let slot = slot.parse().map_err(|_| bad())?;
            match rest {
                ["broken"] => Edit::Broken(slot),
                ["deleter", "unreserved"] => Edit::Deleter {
                    slot,
                    by: unreserved,
                },
                ["inserter", "unreserved"] => Edit::Inserter {
                    slot,
                    by: unreserved,
                },
                ["writer", "unreserved"] => Edit::Writer {
                    slot,
                    by: unreserved,
                },
                ["count", count] => Edit::Count {
                    slot,
                    count: count.parse().map_err(|_| bad())?,
                },
                _ => return Err(bad()),
            }
        }
        _ => return Err(bad()),
    };
    let writes = matches!(
        edit,
        Edit::Deleter { .. } | Edit::Inserter { .. } | Edit::Writer { .. }
    );
    t.scribble(pid, edit)
        .map_err(|e| format!("the edit is not made: {e:?}"))?;
    if writes {
        names
            .xids
            .insert(unreserved, "the first id past the reservation".to_owned());
    }
    Ok(())
}

/// Add entry `at` of the index `page` names again, naming slot `slot` of the page its TID names.
/// Returns that page, with its name.
fn again(
    t: Testing<'_, SimRuntime>,
    page: &Page,
    at: usize,
    slot: u16,
) -> Result<(Pid, String), String> {
    let Page::Index { relation, clause } = page else {
        return Err(format!("`{page}` names no index"));
    };
    let index = t.index(relation, clause).ok_or("no such index")?;
    let entries = t.all_entries(index).map_err(|e| format!("{e:?}"))?;
    let mut entry = entries
        .get(at)
        .cloned()
        .ok_or("the index has no such entry")?;
    let held = entry.tid.page();
    entry.tid = Tid::new(held, slot).ok_or("no such slot")?;
    t.plant(Plant::AddEntry { index, entry })
        .map_err(|e| format!("the entry is not added: {e:?}"))?;
    Ok((Pid(held), format!("the page entry {at} of {page} names")))
}

fn kind_named(name: &str) -> Option<PageKind> {
    (1..=u16::MAX)
        .map_while(PageKind::from_u16)
        .find(|k| format!("{k:?}") == name)
}

/// The names a script gives the numbers the engine writes: each page a fault named or
/// allocated, and each transaction id a scribble wrote.
#[derive(Default)]
pub(super) struct Names {
    pages: BTreeMap<Pid, String>,
    xids: BTreeMap<Xid, String>,
}

/// What a number after a phrase of the engine's finding text identifies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Page,
    Heap,
    Store,
    Index,
    Tree,
    Xid,
    Width,
}

/// Each phrase of the engine's finding text a number follows, what the number identifies, and
/// whether the phrase stays before the number's name.
const SAID: [(&str, Kind, bool); 15] = [
    ("page ", Kind::Page, false),
    ("Pid(", Kind::Page, true),
    ("heap ", Kind::Heap, false),
    ("directory page of ", Kind::Heap, true),
    ("large-value store ", Kind::Store, false),
    ("store ", Kind::Store, false),
    ("index ", Kind::Index, false),
    ("tree ", Kind::Tree, false),
    ("unreserved deleter ", Kind::Xid, true),
    ("unreserved inserter ", Kind::Xid, true),
    ("unreserved writer ", Kind::Xid, true),
    ("running ", Kind::Xid, true),
    ("ids from ", Kind::Xid, true),
    (" of width ", Kind::Width, false),
    (" and tuples from ", Kind::Width, false),
];

impl Names {
    pub(super) fn name_page(&mut self, pid: Pid, name: String) {
        self.pages.insert(pid, name);
    }

    /// Returns the name of `pid`.
    pub(super) fn role(&self, pid: Pid) -> String {
        self.pages
            .get(&pid)
            .cloned()
            .unwrap_or_else(|| "a page no fault names".to_owned())
    }

    /// Returns the names of the numbers the engine writes in the open database `db`.
    pub(super) fn seen<'s>(&'s self, db: &'s Database<SimRuntime>) -> Seen<'s> {
        Seen {
            names: self,
            db,
            findings: OnceCell::new(),
            owners: OnceCell::new(),
        }
    }
}

/// The names of the numbers the engine writes, as one open database holds them.
pub(super) struct Seen<'s> {
    names: &'s Names,
    db: &'s Database<SimRuntime>,
    /// The type of the rows of `sys::verify_findings`.
    findings: OnceCell<Result<TypeId, String>>,
    /// The names of the heap, store and index ids, read once a text names one.
    owners: OnceCell<Result<Owners, String>>,
}

/// The name of each heap, store and index id, by what kind of structure the id is written as.
type Owners = BTreeMap<(Kind, u64), String>;

impl Seen<'_> {
    /// Returns `value` of type `ty` and form `form`, when `ty` is the type of the rows of
    /// `sys::verify_findings`, with each text field but `witness` written as [`Seen::written`]
    /// writes it; any other value as it is.
    pub(super) fn value(&self, value: Value, ty: &Ty, form: &Form) -> Result<Value, String> {
        let def = self.findings()?;
        let (Ty::Data { def: of, .. }, Form::Sum { ctors, .. }, Value::Ctor(c, fields)) =
            (ty, form, &value)
        else {
            return Ok(value);
        };
        if of != def {
            return Ok(value);
        }
        let schema = self.db.schema();
        let td = schema.ty(*def);
        let names = &ctors.get(*c as usize).ok_or("no such finding")?.fields;
        let mut out = Vec::new();
        for ((name, _), field) in names.iter().zip(fields.iter()) {
            let id = td
                .field(td.ctor_at(*c), name)
                .and_then(|f| schema.ids().field_id(f));
            out.push(match field {
                Value::Text(text) if id != Some(engine_field::VERIFY_FINDINGS_WITNESS) => {
                    Value::Text(self.written(text)?.into())
                }
                other => other.clone(),
            });
        }
        Ok(Value::Ctor(*c, out.into()))
    }

    /// Returns finding text `text` with each number after a phrase of [`SAID`] written as the
    /// name of what it identifies, and each width and tuple offset dropped with its phrase. A
    /// page no fault names is `a page no fault names`. Fails on any other number with no name.
    fn written(&self, text: &str) -> Result<String, String> {
        let mut out = String::new();
        let mut rest = text;
        while let Some((at, phrase, kind, kept, digits)) = next_said(rest) {
            let number = &rest[at + phrase.len()..][..digits];
            let n: u64 = number.parse().map_err(|_| format!("`{number}` is no id"))?;
            let unnamed = || format!("`{phrase}{n}` names nothing the script names");
            out.push_str(&rest[..at]);
            if kept {
                out.push_str(phrase);
            }
            match kind {
                Kind::Page => out.push_str(&self.names.role(Pid(n))),
                Kind::Xid => out.push_str(self.names.xids.get(&Xid(n)).ok_or_else(unnamed)?),
                Kind::Width => {}
                Kind::Heap | Kind::Store | Kind::Index | Kind::Tree => {
                    out.push_str(self.owners()?.get(&(kind, n)).ok_or_else(unnamed)?);
                }
            }
            rest = &rest[at + phrase.len() + digits..];
        }
        out.push_str(rest);
        Ok(out)
    }

    fn findings(&self) -> Result<&TypeId, String> {
        let read = || {
            let schema = self.db.schema();
            let rel = schema.ids().relation_of(engine_rel::VERIFY_FINDINGS.id());
            rel.map(|r| schema.relation(r).elem_def)
                .ok_or_else(|| "the schema declares no verify findings".to_owned())
        };
        self.findings
            .get_or_init(read)
            .as_ref()
            .map_err(Clone::clone)
    }

    fn owners(&self) -> Result<&Owners, String> {
        let read = || owners(self.db);
        self.owners.get_or_init(read).as_ref().map_err(Clone::clone)
    }
}

/// Returns the name of each heap, history heap, large-value store, index and history key index
/// of `db` by what it holds, by its kind and id.
fn owners(db: &Database<SimRuntime>) -> Result<Owners, String> {
    let t = db.testing();
    let schema = db.schema();
    let mut owners = BTreeMap::new();
    let mut own = |kind: Kind, object: Object, name: String| {
        let owner = t
            .owner(object)
            .map_err(|e| format!("the owner of `{name}` is not read: {e:?}"))?;
        match owners.insert((kind, u64::from(owner)), name.clone()) {
            Some(other) if other != name => Err(format!("`{other}` and `{name}` share an id")),
            _ => Ok(()),
        }
    };
    for m in &schema.modules {
        for (name, value) in &m.values {
            let &ValueDef::Relation(r) = value else {
                continue;
            };
            let relation = format!("{}::{name}", m.name);
            for c in schema.ty(schema.relation(r).elem_def).ctors() {
                let ctor = c.name.clone();
                let Some(heap) = t.heap(&relation, &ctor) else {
                    continue;
                };
                if let Some(history) = t.history(&relation, &ctor) {
                    let named = Page::History {
                        relation: relation.clone(),
                        ctor: ctor.clone(),
                    };
                    own(Kind::Heap, history, named.to_string())?;
                }
                if let Some(large) = t.large(&relation, &ctor) {
                    own(Kind::Store, large, "the large-value store".to_owned())?;
                }
                let named = Page::Heap {
                    relation: relation.clone(),
                    ctor,
                };
                own(Kind::Heap, heap, named.to_string())?;
            }
            for clause in t.index_clauses(&relation) {
                let Some(index) = t.index(&relation, &clause) else {
                    continue;
                };
                let named = Page::Index {
                    relation: relation.clone(),
                    clause,
                };
                own(Kind::Index, index, named.to_string())?;
            }
            if let Some(index) = t.history_index(&relation) {
                let named = Page::HistoryIndex {
                    relation: relation.clone(),
                };
                own(Kind::Index, index, named.to_string())?;
            }
        }
    }
    own(
        Kind::Heap,
        Object::CatalogRows,
        "the catalog's rows".to_owned(),
    )?;
    Ok(owners)
}

/// Returns where the first phrase of [`SAID`] that starts a word and is followed by a whole
/// number starts in `text`, with the phrase, what the number identifies, whether the phrase
/// stays, and the number's length.
fn next_said(text: &str) -> Option<(usize, &'static str, Kind, bool, usize)> {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    SAID.iter()
        .filter_map(|&(phrase, kind, kept)| {
            let whole = |&(at, _): &(usize, &str)| {
                let after = &text[at + phrase.len()..];
                let digits =
                    after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                let starts = phrase.starts_with(' ') || !word(text[..at].chars().next_back());
                let ends = !word(after[digits..].chars().next());
                (starts && digits > 0 && ends).then_some((at, phrase, kind, kept, digits))
            };
            text.match_indices(phrase).find_map(|m| whole(&m))
        })
        .min_by_key(|&(at, ..)| at)
}

/// Returns each row of the run of `verify` that holds the database, its finding text written as
/// `seen` writes it, printed and sorted.
pub(super) fn held(t: Testing<'_, SimRuntime>, seen: &Seen<'_>) -> Result<Vec<String>, String> {
    let (ty, form, rows) = match t.verify_holding().and_then(typed) {
        Ok(found) => found,
        Err(e) => return Ok(vec![format!("verify fails: {e:?}")]),
    };
    let mut out = Vec::new();
    for row in rows {
        let row = seen.value(row, &ty, &form)?;
        out.push(print(&row, &form).unwrap_or_else(|e| e.message));
    }
    out.sort();
    Ok(out)
}

/// Returns the layout of the heap of `ctor` of `relation`: a line for each position of its
/// directory with the number of slots of the page there, then, unless `pages`, one for each of
/// those slots. A transaction id is `xN`, by rank among the ids the layout names; a TID is
/// `POSITION.SLOT`, `elsewhere` off the heap's pages.
pub(super) fn laid(
    t: Testing<'_, SimRuntime>,
    relation: &str,
    ctor: &str,
    pages: bool,
) -> Vec<String> {
    let Some(heap) = t.heap(relation, ctor) else {
        return vec!["no such constructor".to_owned()];
    };
    let laid = match t.layout(heap) {
        Ok(laid) => laid,
        Err(e) => return vec![format!("the layout is not read: {e:?}")],
    };
    let mut positions = BTreeMap::new();
    let mut xids = BTreeSet::new();
    for (i, l) in laid.iter().enumerate() {
        if let Laid::Page { pid, slots, .. } = l {
            positions.insert(*pid, i);
            for h in slots.iter().filter_map(|(_, h)| h.as_ref()) {
                xids.insert(h.writers.inserter());
                xids.extend(h.writers.deleter());
            }
        }
    }
    let ranks: BTreeMap<Xid, usize> = xids.into_iter().zip(0..).collect();
    let mut out = Vec::new();
    for (i, l) in laid.iter().enumerate() {
        let Laid::Page {
            kind,
            format,
            flagged,
            mapped,
            slots,
            ..
        } = l
        else {
            out.push(format!("{i}: hole"));
            continue;
        };
        let kind = kind.map_or_else(|| "no kind".to_owned(), |k| format!("{k:?}"));
        let mut line = format!("{i}: {kind} format {format}, {} slots", slots.len());
        if *flagged {
            line.push_str(", flagged all visible");
        }
        if *mapped {
            line.push_str(", mapped all visible");
        }
        out.push(line);
        if pages {
            continue;
        }
        let tid = |page: u64, slot: u16| {
            positions
                .get(&Pid(page))
                .map_or_else(|| "elsewhere".to_owned(), |p| format!("{p}.{slot}"))
        };
        for (s, (slot, header)) in slots.iter().enumerate() {
            let shown = match (slot, header) {
                (Slot::Normal { flags, .. }, Some(h)) => normal(*flags, h, &ranks, &tid),
                (Slot::Redirect(to), _) => format!("Redirect {i}.{to}"),
                (Slot::Normal { .. }, None) => "Normal".to_owned(),
                (Slot::Unused, _) => "Unused".to_owned(),
                (Slot::Dead, _) => "Dead".to_owned(),
            };
            out.push(format!("{i}.{s}: {shown}"));
        }
    }
    out
}

fn normal(
    flags: Flags,
    h: &Header,
    ranks: &BTreeMap<Xid, usize>,
    tid: &dyn Fn(u64, u16) -> String,
) -> String {
    let names: Vec<&str> = FLAGS
        .iter()
        .filter(|(f, _)| flags.contains(*f))
        .map(|(_, n)| *n)
        .collect();
    let mut out = format!(
        "Normal {}, x{}",
        if names.is_empty() {
            "NONE".to_owned()
        } else {
            names.join("|")
        },
        ranks[&h.writers.inserter()]
    );
    if let Some(d) = h.writers.deleter() {
        out.push_str(&format!(" to x{}", ranks[&d]));
    }
    if let Some(next) = h.next {
        out.push_str(&format!(", next {}", tid(next.page(), next.slot())));
    }
    out
}
