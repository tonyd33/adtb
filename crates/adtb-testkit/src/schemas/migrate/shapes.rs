//! The shapes of [`Reach::STRUCTURAL`] that `shapes.txt` beside this file states, each drawn
//! over a relation, its type and a second sum that its migration adds, so that no clause of the
//! case decides its outcome.
//!
//! `shapes.txt` holds a block for each way to draw a shape: a line `shape REACH KIND OUTCOME`,
//! then the migration's operators, an indented line continuing an operator, then each migration
//! after it, after a line `then`, or `refused` when it is refused. The last operator of kind
//! KIND reaches the shape, else the first. OUTCOME is `refused`, or `commits` and the
//! constructors of the relation it keeps, each its name and fields, `k` of the second sum, `q`
//! an optional reference to the relation, `q.I.J` one selecting the constructors of indexes I
//! and J, and any other `I64`, then after `; ` a `check`, a
//! `unique` or a `default` of value 1 over a field of constructors by index. Texts write `{t}` for the relation's type,
//! `{r}` for the relation, `{k}` for the second sum, `{c}` for a check, `{g}` for a function,
//! `{v}` for the migration's version and `{w}` for the version two after it. An operator
//! `drop type {k}` is drawn, in the shape or after it in its migration, only while
//! `SEARCH_DROP_UNNESTED_TYPE` holds.

use std::fmt::Debug;
use std::sync::OnceLock;

use super::super::{Action, Clause, Ctor, Field, Rel, SET, Scope, Stage, Ty};
use super::rows::Effect;
use super::{Kind, Model, Op, Reach, data, op};
use crate::Rng;

/// One way to draw a shape.
struct Drawn {
    reach: Reach,
    kind: Kind,
    /// What it keeps when it commits; `None` when refused.
    kept: Option<String>,
    ops: Vec<String>,
    /// The migrations after it, each with whether it is refused.
    then: Vec<(String, bool)>,
}

/// The kind of an operator by the words its text starts with.
const KINDS: [(&str, Kind); 14] = [
    ("add type", Kind::AddType),
    ("add field", Kind::AddField),
    ("add relation", Kind::AddRelation),
    ("add check", Kind::AddCheck),
    ("add unique", Kind::AddUnique),
    ("add default", Kind::AddDefault),
    ("define fn", Kind::DefineFn),
    ("redefine fn", Kind::RedefineFn),
    ("split", Kind::Split),
    ("merge", Kind::Merge),
    ("nest", Kind::Nest),
    ("unnest", Kind::Unnest),
    ("rename field", Kind::RenameField),
    ("drop type", Kind::DropType),
];

/// Returns the one of `all` whose name is `name`.
fn named<T: Copy + Debug>(all: &[T], name: Option<&str>) -> T {
    let found = all.iter().find(|x| Some(format!("{x:?}").as_str()) == name);
    *found.unwrap_or_else(|| panic!("`{name:?}` names nothing `shapes.txt` may name"))
}

/// Returns the ways to draw a shape `shapes.txt` states.
fn shapes() -> &'static [Drawn] {
    static SHAPES: OnceLock<Vec<Drawn>> = OnceLock::new();
    SHAPES.get_or_init(|| {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/src/schemas/migrate/shapes.txt"
        );
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut out: Vec<Drawn> = Vec::new();
        for line in text
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
        {
            if let Some(head) = line.strip_prefix("shape ") {
                let mut words = head.splitn(4, ' ');
                let (reach, kind) = (words.next(), words.next());
                let kept = match (words.next(), words.next()) {
                    (Some("refused"), None) => None,
                    (Some("commits"), kept) => Some(kept.unwrap_or_default().to_owned()),
                    other => panic!("`{other:?}` is no outcome of a shape"),
                };
                out.push(Drawn {
                    reach: named(&Reach::STRUCTURAL, reach),
                    kind: named(&Kind::ALL, kind),
                    kept,
                    ops: Vec::new(),
                    then: Vec::new(),
                });
                continue;
            }
            let d = out.last_mut().expect("a `shape` line before every other");
            if line == "then" || line == "refused" {
                d.then.push((String::new(), line == "refused"));
            } else if let Some((t, _)) = d.then.last_mut() {
                *t = if t.is_empty() {
                    line.to_owned()
                } else {
                    format!("{t}\n{line}")
                };
            } else if line.starts_with(' ') {
                let t = d
                    .ops
                    .last_mut()
                    .expect("an operator an indented line continues");
                *t = format!("{t}\n{line}");
            } else if super::super::SEARCH_DROP_UNNESTED_TYPE || line != "drop type {k}" {
                d.ops.push(line.to_owned());
            }
        }
        out
    })
}

/// A way to draw a shape: the shape, its kind, whether it commits, its operators and each
/// migration after it with whether it is refused.
pub type Stated = (
    Reach,
    Kind,
    bool,
    &'static [String],
    &'static [(String, bool)],
);

/// Returns each way to draw a shape `shapes.txt` states, in its order.
pub fn stated() -> impl Iterator<Item = Stated> {
    (shapes().iter()).map(|d| (d.reach, d.kind, d.kept.is_some(), &d.ops[..], &d.then[..]))
}

impl Reach {
    /// Returns the kinds a shape of [`Reach::STRUCTURAL`] is drawn as.
    pub fn kinds(self) -> Vec<Kind> {
        let mut out: Vec<Kind> = shapes()
            .iter()
            .filter(|d| d.reach == self)
            .map(|d| d.kind)
            .collect();
        out.dedup();
        out
    }
}

impl Model {
    /// Returns the operators of shape `reach` drawn as an operator of `kind`, applying them to
    /// the model when the shape commits; `None` when it is not drawn as `kind`.
    pub(super) fn shape(&mut self, rng: &mut Rng, kind: Kind, reach: Reach) -> Option<Vec<Op>> {
        let can: Vec<&Drawn> = shapes()
            .iter()
            .filter(|d| d.reach == reach && d.kind == kind)
            .collect();
        let d = match self.way {
            Some(k) => *can.get(k)?,
            None => *rng.pick_some(&can)?,
        };
        let n = self.fresh("");
        let names = |text: &str| {
            [
                ("{t}", format!("Ts{n}")),
                ("{r}", format!("rs{n}")),
                ("{k}", format!("Ks{n}")),
                ("{c}", format!("cs{n}")),
                ("{g}", format!("gs{n}")),
                ("{v}", format!("{:04}", self.version)),
                ("{w}", format!("{:04}", self.version + 2)),
            ]
            .iter()
            .fold(text.to_owned(), |t, (from, to)| t.replace(from, to))
        };
        let mut out: Vec<Op> = Vec::new();
        for text in d.ops.iter().map(|t| names(t)) {
            let at = KINDS.iter().find(|(words, _)| text.starts_with(words));
            let (_, kind) = at.unwrap_or_else(|| panic!("`{text}` is no operator a shape draws"));
            out.push(match kind {
                Kind::AddCheck | Kind::AddUnique => data(*kind, text),
                Kind::AddRelation => op(*kind, text).with(Effect::AddRel(format!("rs{n}"))),
                _ => op(*kind, text),
            });
        }
        let at = out.iter().rposition(|o| o.kind == kind).unwrap_or(0);
        let o = &mut out[at];
        o.reach = Some(reach);
        o.broken = d.kept.is_none();
        o.then = d.then.iter().map(|(t, r)| (names(t), *r)).collect();
        if let Some(kept) = &d.kept {
            self.keep(&out, kept, &n);
        }
        Some(out)
    }

    /// Add to the model what operators `ops` of a shape keep, named by `n`: the second sum they
    /// declare unless they drop it, and the relation `kept` states with its check or unique.
    fn keep(&mut self, ops: &[Op], kept: &str, n: &str) {
        let k = format!("Ks{n}");
        let declared = format!("add type {k}");
        let (head, sum) = ops
            .iter()
            .find_map(|o| {
                let (params, cs) = o.text.strip_prefix(&declared)?.split_once(" = ")?;
                Some((
                    format!("{k}{params}"),
                    cs.split(" | ").map(str::to_owned).collect::<Vec<_>>(),
                ))
            })
            .unwrap_or_default();
        if !sum.is_empty() && !ops.iter().any(|o| o.text == format!("drop type {k}")) {
            self.s.extra.types.push((head, sum.clone()));
            if !super::super::SEARCH_DROP_UNNESTED_TYPE
                && ops.iter().any(|o| o.kind == Kind::Unnest)
            {
                self.unnested.push(k.clone());
            }
        }
        if kept.is_empty() {
            return;
        }
        let (ctors, clause) = kept.split_once("; ").unwrap_or((kept, ""));
        let i = self.s.rels.len();
        let field = |f: &str| match f.split('.').collect::<Vec<_>>().as_slice() {
            ["k"] => Field::new(f, Ty::Tag(k.clone(), sum.clone())),
            ["q", at @ ..] => {
                let at = at.iter().map(|c| c.parse().expect("a constructor index"));
                let scope = if at.len() == 0 {
                    Scope::All
                } else {
                    Scope::Ctors(at.collect())
                };
                Field {
                    action: Action::Clear,
                    ..Field::new("q", Ty::OptRef(i, scope))
                }
            }
            _ => Field::new(f, Ty::Int),
        };
        let ctors: Vec<Ctor> = ctors
            .split(" | ")
            .map(|c| {
                let mut words = c.split(' ');
                let name = words.next().unwrap_or(c).to_owned();
                let fields = words.map(field).collect();
                Ctor { name, fields }
            })
            .collect();
        let mut rel = Rel {
            name: format!("rs{n}"),
            ty: format!("Ts{n}"),
            sum: true,
            keys: 0,
            header: vec![Field::new("n", Ty::Int)],
            states: vec![Stage::Enabled; ctors.len()],
            ctors,
            retag: None,
            set: None,
            set_name: SET.to_owned(),
            uniques: Vec::new(),
            indexes: Vec::new(),
            checks: Vec::new(),
            defaults: Vec::new(),
        };
        if let [what, field, at @ ..] = clause.split(' ').collect::<Vec<_>>().as_slice() {
            let ctors: Vec<usize> = at
                .iter()
                .map(|c| c.parse().expect("a constructor index"))
                .collect();
            let mut clause = Clause {
                field: (*field).to_owned(),
                ctors: Some(ctors.clone()),
                name: String::new(),
            };
            match *what {
                "check" => {
                    clause.name = format!("cs{n}");
                    rel.checks.push(clause);
                }
                "unique" => rel.uniques.push(clause),
                "default" => {
                    let fill = |c| (c, clause.field.clone(), "1".to_owned());
                    rel.defaults.extend(ctors.into_iter().map(fill));
                }
                other => unreachable!("`{other}` is no clause a shape keeps"),
            }
        }
        self.s.rels.push(rel);
        self.keys.add();
    }
}
