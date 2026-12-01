use super::*;

impl Granted {
    pub fn privilege(&self) -> Privilege {
        match self {
            Granted::Read(..) => Privilege::Read,
            Granted::Insert(_) => Privilege::Insert,
            Granted::Update(..) => Privilege::Update,
            Granted::Delete(_) => Privilege::Delete,
            Granted::Retag(..) => Privilege::Retag,
            Granted::CallFn(_) => Privilege::Call,
        }
    }

    /// Returns what the privilege is granted on, in the current names of `schema`: the
    /// relation as `module::name`, then `.C`, `.(C | D)` or `.S` for a constructor list or a
    /// named set. A `read` or `update` follows with its fields, `(f, C.g)` when it lists them and
    /// `frozen (f, C.g)` when it does not, a field of a header or of a type of one constructor by
    /// its name and any other by its constructor's. A `retag` is `a -> b`, then `except (C -> D, ...)` when it excepts pairs.
    /// A `call` is the function as `module::name`. `None` when it names an object `schema`
    /// lacks.
    pub fn target_text(&self, schema: &Schema) -> Option<String> {
        self.text(&SchemaNames(schema), true)
    }

    /// Returns the privilege word and target of a revoke of this grant, `read t (f, C.g)`, as
    /// [`Granted::target_text`] writes the target in the names `names` gives: the field list
    /// only when the grant lists it, and a retag without its `except` pairs. `None` for a call
    /// or when `names` lacks an object the grant names.
    pub fn revoked(&self, names: &dyn GrantNames) -> Option<String> {
        let word = match self {
            Granted::Read(..) => "read",
            Granted::Update(..) => "update",
            Granted::Insert(_) => "insert",
            Granted::Delete(_) => "delete",
            Granted::Retag(..) => "retag",
            Granted::CallFn(_) => return None,
        };
        Some(format!("{word} {}", self.text(names, false)?))
    }

    /// Returns [`Granted::revoked`] in the current names of `schema`.
    pub fn revoked_in(&self, schema: &Schema) -> Option<String> {
        self.revoked(&SchemaNames(schema))
    }

    /// Returns the target text in `names`; with `whole`, a frozen field list and a retag's
    /// `except` pairs are written too.
    fn text(&self, names: &dyn GrantNames, whole: bool) -> Option<String> {
        Some(match self {
            Granted::Read(t, fs) | Granted::Update(t, fs) => {
                let target = target(names, t)?;
                if !fs.listed && !whole {
                    return Some(target);
                }
                let fields = fs
                    .ids
                    .iter()
                    .map(|&id| names.field(id))
                    .collect::<Option<Vec<_>>>()?
                    .join(", ");
                let frozen = if fs.listed { "" } else { "frozen " };
                format!("{target} {frozen}({fields})")
            }
            Granted::Insert(t) | Granted::Delete(t) => target(names, t)?,
            Granted::Retag(a, b, except) => {
                let mut out = format!("{} -> {}", target(names, a)?, target(names, b)?);
                if whole && !except.is_empty() {
                    let pairs = except
                        .iter()
                        .map(|&(x, y)| Some(format!("{} -> {}", names.ctor(x)?, names.ctor(y)?)))
                        .collect::<Option<Vec<_>>>()?;
                    out.push_str(&format!(" except ({})", pairs.join(", ")));
                }
                out
            }
            Granted::CallFn(id) => names.function(*id)?,
        })
    }

    /// Returns the privilege `privilege` on the target `text`, as
    /// [`Granted::target_text`] writes it over `schema`; `None` when `text` is not of that form
    /// or names an object `schema` lacks.
    pub fn read_target(schema: &Schema, privilege: Privilege, text: &str) -> Option<Granted> {
        let mut r = Reader {
            toks: tokens(text)?,
            at: 0,
        };
        let out = match privilege {
            Privilege::Read | Privilege::Update => {
                let (rel, t) = r.target(schema)?;
                let listed = !r.eat("frozen");
                let ids = r.fields(schema, rel)?;
                let fs = GrantFields {
                    ids: ids.into_iter().collect(),
                    listed,
                };
                if privilege == Privilege::Read {
                    Granted::Read(t, fs)
                } else {
                    Granted::Update(t, fs)
                }
            }
            Privilege::Insert => Granted::Insert(r.target(schema)?.1),
            Privilege::Delete => Granted::Delete(r.target(schema)?.1),
            Privilege::Retag => {
                let (rel, a) = r.target(schema)?;
                r.expect("->")?;
                let (to, b) = r.target(schema)?;
                let mut except = Vec::new();
                if r.eat("except") {
                    r.expect("(")?;
                    loop {
                        let x = ctor_id(schema, rel, &r.word()?)?;
                        r.expect("->")?;
                        let y = ctor_id(schema, to, &r.word()?)?;
                        except.push((x, y));
                        if !r.eat(",") {
                            break;
                        }
                    }
                    r.expect(")")?;
                }
                Granted::Retag(a, b, except.into_iter().collect())
            }
            Privilege::Call => {
                let word = r.word()?;
                let (module, name) = qualified(&word)?;
                let (_, id) = schema.ids().function_ids().find(|&(f, _)| {
                    let fd = schema.function(f);
                    fd.name == name && schema.module(fd.module).name == module
                })?;
                Granted::CallFn(id.raw())
            }
            Privilege::Capability(_) => return None,
        };
        (r.at == r.toks.len()).then_some(out)
    }
}

/// The names a grant's target text is written in, each by catalog id; `None` for an id it lacks.
pub trait GrantNames {
    /// Returns the relation variable's name as a grant writes it.
    fn relation(&self, id: u64) -> Option<String>;
    fn set(&self, id: u64) -> Option<String>;
    fn ctor(&self, id: u64) -> Option<String>;
    /// Returns the field's name, `C.f` for a field of constructor `C` of a type of several.
    fn field(&self, id: u64) -> Option<String>;
    /// Returns the function as `module::name`.
    fn function(&self, id: u64) -> Option<String>;
}

/// The current names of a schema.
struct SchemaNames<'a>(&'a Schema);

impl GrantNames for SchemaNames<'_> {
    fn relation(&self, id: u64) -> Option<String> {
        let schema = self.0;
        let rel = schema.ids().relation_of(CatRelId::from_raw(id))?;
        let rd = schema.relation(rel);
        Some(format!("{}::{}", schema.module(rd.module).name, rd.name))
    }

    fn set(&self, id: u64) -> Option<String> {
        let (_, set) = self.0.ids().set_of(CatSetId::from_raw(id))?;
        Some(set.to_string())
    }

    fn ctor(&self, id: u64) -> Option<String> {
        ctor_name(self.0, id)
    }

    fn field(&self, id: u64) -> Option<String> {
        let schema = self.0;
        let f = schema.ids().field_of(CatFieldId::from_raw(id))?;
        let td = schema.ty(f.def());
        let name = &td.field_def(f).name;
        Some(match f.ctor() {
            Some(c) if td.ctors().len() > 1 => format!("{}.{name}", td.ctors()[c as usize].name),
            _ => name.clone(),
        })
    }

    fn function(&self, id: u64) -> Option<String> {
        let schema = self.0;
        let f = schema.ids().function_of(CatFunctionId::from_raw(id))?;
        let fd = schema.function(f);
        Some(format!("{}::{}", schema.module(fd.module).name, fd.name))
    }
}

fn target(names: &dyn GrantNames, t: &GrantTarget) -> Option<String> {
    let name = names.relation(t.relation)?;
    Some(match &t.sel {
        GrantSel::Whole => name,
        GrantSel::Set(s) => format!("{name}.{}", names.set(*s)?),
        GrantSel::Ctors(cs) => {
            let names = cs
                .iter()
                .map(|&c| names.ctor(c))
                .collect::<Option<Vec<_>>>()?;
            match names.as_slice() {
                [one] => format!("{name}.{one}"),
                _ => format!("{name}.({})", names.join(" | ")),
            }
        }
    })
}

fn ctor_name(schema: &Schema, id: u64) -> Option<String> {
    let c = schema.ids().ctor_of(CatCtorId::from_raw(id))?;
    Some(schema.ty(c.def()).ctor_def(c).name.clone())
}

fn ctor_id(schema: &Schema, rel: RelId, name: &str) -> Option<u64> {
    let def = schema.relation(rel).elem_def;
    let c = schema.ty(def).ctor_named(name)?;
    schema.ids().ctor_id(c).map(CatCtorId::raw)
}

fn qualified(word: &str) -> Option<(&str, &str)> {
    word.rsplit_once("::")
}

/// Returns the tokens of `text`: words, which may hold `::`, and the punctuation `.`, `(`,
/// `)`, `|`, `,` and `->`.
fn tokens(text: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut chars = text.char_indices().peekable();
    while let Some((i, ch)) = chars.next() {
        match ch {
            c if c.is_whitespace() => {}
            '.' | '(' | ')' | '|' | ',' => out.push(ch.to_string()),
            '-' if chars.next_if(|&(_, c)| c == '>').is_some() => out.push("->".into()),
            c if c.is_alphanumeric() || c == '_' => {
                let mut end = i + c.len_utf8();
                while let Some(&(j, c)) = chars.peek() {
                    if c.is_alphanumeric() || c == '_' || c == ':' {
                        end = j + c.len_utf8();
                        chars.next();
                    } else {
                        break;
                    }
                }
                out.push(text[i..end].to_string());
            }
            _ => return None,
        }
    }
    Some(out)
}

struct Reader {
    toks: Vec<String>,
    at: usize,
}

impl Reader {
    fn eat(&mut self, tok: &str) -> bool {
        let found = self.toks.get(self.at).is_some_and(|t| t == tok);
        if found {
            self.at += 1;
        }
        found
    }

    fn expect(&mut self, tok: &str) -> Option<()> {
        self.eat(tok).then_some(())
    }

    fn word(&mut self) -> Option<String> {
        let t = self.toks.get(self.at)?;
        if !t.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
            return None;
        }
        self.at += 1;
        Some(t.clone())
    }

    fn target(&mut self, schema: &Schema) -> Option<(RelId, GrantTarget)> {
        let word = self.word()?;
        let (module, name) = qualified(&word)?;
        let (rel, relation) = schema.ids().relation_ids().find(|&(r, _)| {
            let rd = schema.relation(r);
            rd.name == name && schema.module(rd.module).name == module
        })?;
        let relation = relation.raw();
        if !self.eat(".") {
            let sel = GrantSel::Whole;
            return Some((rel, GrantTarget { relation, sel }));
        }
        let sel = if self.eat("(") {
            let mut cs = Vec::new();
            loop {
                cs.push(ctor_id(schema, rel, &self.word()?)?);
                if !self.eat("|") {
                    break;
                }
            }
            self.expect(")")?;
            GrantSel::Ctors(cs.into_iter().collect())
        } else {
            let word = self.word()?;
            match ctor_id(schema, rel, &word) {
                Some(c) => GrantSel::Ctors([c].into_iter().collect()),
                None => GrantSel::Set(schema.ids().set_id(rel, &word)?.raw()),
            }
        };
        Some((rel, GrantTarget { relation, sel }))
    }

    fn fields(&mut self, schema: &Schema, rel: RelId) -> Option<Vec<u64>> {
        let td = schema.ty(schema.relation(rel).elem_def);
        self.expect("(")?;
        let mut ids = Vec::new();
        if self.eat(")") {
            return Some(ids);
        }
        loop {
            let first = self.word()?;
            let f = if self.eat(".") {
                let c = td.ctor_named(&first)?;
                td.field(Some(c), &self.word()?)
                    .filter(|f| f.ctor() == Some(c.index()))
            } else if td.ctors().len() == 1 {
                td.field(td.ctor_at(0), &first)
            } else {
                td.field(None, &first)
            };
            ids.push(schema.ids().field_id(f?)?.raw());
            if !self.eat(",") {
                break;
            }
        }
        self.expect(")")?;
        Some(ids)
    }
}
