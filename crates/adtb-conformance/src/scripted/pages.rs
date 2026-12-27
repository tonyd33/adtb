//! The page edits of `scribble`, and the probes of the holding `verify` and of a heap's pages.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};

use adtb::key::Tid;
use adtb::testing::{Edit, Flags, Header, Laid, PageKind, Pid, Plant, Slot, Testing, Xid};
use adtb::{Database, Value};
use adtb_lang::ids::{engine_field, engine_rel};
use adtb_lang::textual::{Form, print};
use adtb_lang::types::{Ty, TypeId};
use adtb_sim::SimRuntime;

use super::fault::Page;
use super::role::{Typed, typed};

/// The names of the flags of a version, in bit order.
const FLAGS: [(Flags, &str); 5] = [
    (Flags::MOVED, "MOVED"),
    (Flags::RETAGGED_IN, "RETAGGED_IN"),
    (Flags::HOT_UPDATED, "HOT_UPDATED"),
    (Flags::HEAP_ONLY, "HEAP_ONLY"),
    (Flags::KEPT, "KEPT"),
];

/// Make the edit `body` states to page `pid`, which `page` names: on a heap, directory or store
/// page `kind KIND`, `format N`, `entry N names PAGE`, `no map`, or `slot N` followed by `broken`,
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
    let unreserved = {
        let next = t.transactions().next().get();
        let log = t.transactions().commit_log();
        let mut ids = (next..).map(Xid::from_raw);
        ids.find(|x| !log.reserves(*x)).expect("a reservation ends")
    };
    let edit = match words[..] {
        ["entry", at, "again", "at", "slot", slot] => {
            let at: usize = at.parse().map_err(|_| bad())?;
            let slot = slot.parse().map_err(|_| bad())?;
            let (held, name) = again(t, page, at, slot)?;
            names.name_page(held, name)?;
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
            names.name_page(leaf, format!("the leftmost leaf of {page}"))?;
            return Ok(());
        }
        ["kind", kind] => Edit::Kind(kind_named(kind).ok_or_else(bad)?),
        ["format", format] => Edit::Format(format.parse().map_err(|_| bad())?),
        ["no", "map"] => Edit::NoMap,
        ["entry", at, "names", ..] => {
            let other = text.splitn(4, ' ').nth(3).ok_or_else(bad)?;
            let other = Page::parse(other).ok_or_else(bad)?;
            let named = other.pid(t)?;
            let at = at.parse().map_err(|_| bad())?;
            names.name_page(named, other.to_string())?;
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
    Ok((
        Pid::from_raw(held),
        format!("the page entry {at} of {page} names"),
    ))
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
    /// A structure's storage id, which a finding names by what it stores instead.
    Owner,
    Xid,
    Width,
}

/// Each phrase of the engine's finding text a number follows, what the number identifies, and
/// whether the phrase stays before the number's name.
const SAID: [(&str, Kind, bool); 14] = [
    ("page ", Kind::Page, false),
    ("Pid(", Kind::Page, true),
    ("heap ", Kind::Owner, true),
    ("large-value store ", Kind::Owner, true),
    ("store ", Kind::Owner, true),
    ("index ", Kind::Owner, true),
    ("tree ", Kind::Owner, true),
    ("unreserved deleter ", Kind::Xid, true),
    ("unreserved inserter ", Kind::Xid, true),
    ("unreserved writer ", Kind::Xid, true),
    ("running ", Kind::Xid, true),
    ("ids from ", Kind::Xid, true),
    (" of width ", Kind::Width, false),
    (" and tuples from ", Kind::Width, false),
];

impl Names {
    /// Name page `pid` `name`. Fails when another name already names it.
    pub(super) fn name_page(&mut self, pid: Pid, name: String) -> Result<(), String> {
        match self.pages.get(&pid) {
            Some(old) if *old != name => Err(format!(
                "`{name}` is page {} that `{old}` names already",
                pid.get()
            )),
            _ => {
                self.pages.insert(pid, name);
                Ok(())
            }
        }
    }

    /// Returns the name of `pid`.
    pub(super) fn role(&self, pid: Pid) -> String {
        self.pages
            .get(&pid)
            .cloned()
            .unwrap_or_else(|| "a page no fault names".to_owned())
    }

    /// Returns `text` with each `page NAME` written `page N`, NAME the name a fault gave page
    /// N. A name matches only whole: the text ends after it, or a character no name continues
    /// with follows it. Of names that both match, the longer is taken.
    pub(super) fn numbered(&self, text: &str) -> String {
        const PHRASE: &str = "page ";
        let word = |c: char| c.is_alphanumeric() || c == '_' || c == ':';
        let mut named: Vec<(&str, Pid)> =
            self.pages.iter().map(|(p, n)| (n.as_str(), *p)).collect();
        named.sort_by_key(|(n, _)| std::cmp::Reverse(n.len()));
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find(PHRASE) {
            out.push_str(&rest[..at]);
            let starts = !out.chars().next_back().is_some_and(word);
            out.push_str(PHRASE);
            let after = &rest[at + PHRASE.len()..];
            rest = after;
            if !starts {
                continue;
            }
            let whole =
                |n: &&(&str, Pid)| after.starts_with(n.0) && !after[n.0.len()..].starts_with(word);
            if let Some((name, pid)) = named.iter().find(whole) {
                out.push_str(&pid.get().to_string());
                rest = &after[name.len()..];
            }
        }
        out.push_str(rest);
        out
    }

    /// Returns the names of the numbers the engine writes in the open database `db`.
    pub(super) fn seen<'s>(&'s self, db: &'s Database<SimRuntime>) -> Seen<'s> {
        Seen {
            names: self,
            db,
            findings: OnceCell::new(),
        }
    }
}

/// The names of the numbers the engine writes, as one open database holds them.
pub(super) struct Seen<'s> {
    names: &'s Names,
    db: &'s Database<SimRuntime>,
    /// The type of the rows of `sys::verify_findings`.
    findings: OnceCell<Result<TypeId, String>>,
}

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
        while let Some(Said {
            at,
            phrase,
            kind,
            kept,
            digits,
        }) = next_said(rest)
        {
            let number = &rest[at + phrase.len()..][..digits];
            let n: u64 = number.parse().map_err(|_| format!("`{number}` is no id"))?;
            let unnamed = || format!("`{phrase}{n}` names nothing the script names");
            out.push_str(&rest[..at]);
            if kept {
                out.push_str(phrase);
            }
            match kind {
                Kind::Page => out.push_str(&self.names.role(Pid::from_raw(n))),
                Kind::Xid => {
                    out.push_str(self.names.xids.get(&Xid::from_raw(n)).ok_or_else(unnamed)?);
                }
                Kind::Width => {}
                Kind::Owner => return Err(unnamed()),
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
}

/// A phrase of [`SAID`] in a text, followed by a number.
struct Said {
    /// Where it starts.
    at: usize,
    phrase: &'static str,
    /// What the number identifies.
    kind: Kind,
    /// Whether the phrase stays.
    kept: bool,
    /// The number's length.
    digits: usize,
}

/// Returns the first phrase of [`SAID`] in `text` that starts a word and is followed by a whole
/// number.
fn next_said(text: &str) -> Option<Said> {
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    SAID.iter()
        .filter_map(|&(phrase, kind, kept)| {
            let whole = |&(at, _): &(usize, &str)| {
                let after = &text[at + phrase.len()..];
                let digits =
                    after.len() - after.trim_start_matches(|c: char| c.is_ascii_digit()).len();
                let starts = phrase.starts_with(' ') || !word(text[..at].chars().next_back());
                let ends = !word(after[digits..].chars().next());
                (starts && digits > 0 && ends).then_some(Said {
                    at,
                    phrase,
                    kind,
                    kept,
                    digits,
                })
            };
            text.match_indices(phrase).find_map(|m| whole(&m))
        })
        .min_by_key(|s| s.at)
}

/// Returns each row of the run of `verify` that holds the database, its finding text written as
/// `seen` writes it, printed and sorted.
pub(super) fn held(t: Testing<'_, SimRuntime>, seen: &Seen<'_>) -> Result<Vec<String>, String> {
    let Typed { ty, form, rows, .. } = match t.verify_holding().and_then(typed) {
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
                .get(&Pid::from_raw(page))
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
