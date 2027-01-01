use super::*;

/// The write state of each constructor that is not enabled, by catalog id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct States {
    relations: BTreeMap<(CatRelId, CatCtorId), Stage>,
    values: BTreeMap<CatCtorId, Stage>,
    /// The constraints, checks, uniques and newtypes of each rule the version enforces and does not
    /// promise.
    deprecated: BTreeSet<Obj>,
}

impl States {
    /// Set the write state of constructor `ctor` in relation variable `rel`.
    pub fn set_relation(&mut self, rel: CatRelId, ctor: CatCtorId, stage: Stage) {
        self.relations.insert((rel, ctor), stage);
    }

    /// Set the write state of value-level constructor `ctor`.
    pub fn set_value(&mut self, ctor: CatCtorId, stage: Stage) {
        self.values.insert(ctor, stage);
    }

    /// Enforce the rule each of `rules` states without promising it.
    pub fn deprecate(&mut self, rules: &BTreeSet<Obj>) {
        self.deprecated.extend(rules);
    }
}

/// The catalog ids of a built schema, given the schema with its ids in declaration order.
pub(crate) type AssignIds<'a> = &'a dyn Fn(&Schema) -> CatalogIds;

/// Returns the schema [`build_ahead`] builds, its catalog ids those `ids` returns and its write
/// states `states`.
pub fn build_with(
    files: &[(FileId, ast::SchemaFile)],
    ahead: &[Ahead],
    ids: &dyn Fn(&Schema) -> CatalogIds,
    states: &States,
) -> Result<Schema, Vec<FileDiag>> {
    Ok(build_ahead(files, ahead)?.relabelled(ids, states))
}

impl Schema {
    /// Returns the write state of each constructor that is not enabled, by catalog id; one
    /// whose ids the schema lacks is left out.
    pub fn states(&self) -> States {
        let ctor = |t: TypeId, c: u32| self.ty(t).ctor_at(c).and_then(|c| self.ids.ctor_id(c));
        let relations = self
            .stages
            .iter()
            .filter_map(|(&(r, c), &s)| {
                let rel = self.ids.relation_id(r)?;
                Some(((rel, ctor(self.relation(r).elem_def, c)?), s))
            })
            .collect();
        let values = self
            .value_stages
            .iter()
            .filter_map(|(&(t, c), &s)| Some((ctor(t, c)?, s)))
            .collect();
        States {
            relations,
            values,
            deprecated: self.deprecated.clone(),
        }
    }

    /// Returns whether the version enforces the rule `rule`, a constraint, check, unique or newtype,
    /// states and does not promise it.
    pub fn is_deprecated(&self, rule: Obj) -> bool {
        self.deprecated.contains(&rule)
    }

    /// Returns the constraint id, declared or generated, of each rule the version enforces and does
    /// not promise.
    pub fn deprecated(&self) -> BTreeSet<CatConstraintId> {
        let ids = &self.ids;
        let marked = self.deprecated.iter();
        marked.filter_map(|&o| ids.constraint_of(o)).collect()
    }

    /// Returns the schema [`build_with`] builds from the files and ahead relations this schema was
    /// built from.
    ///
    /// Preconditions: the schema is one [`build_ahead`] returned.
    pub(crate) fn relabelled(&self, ids: AssignIds, states: &States) -> Schema {
        self.clone().labelled(ids(self), states)
    }

    /// Returns the schema with catalog ids `ids` and write states `states`.
    pub(crate) fn labelled(self, ids: CatalogIds, states: &States) -> Schema {
        let mut stages = BTreeMap::new();
        for (&(rel, ctor), &s) in &states.relations {
            if let (Some(r), Some(c)) = (ids.relation_of(rel), ids.ctor_of(ctor))
                && s != Stage::Enabled
                && c.def() == self.relation(r).elem_def
            {
                stages.insert((r, c.index()), s);
            }
        }
        let mut value_stages = BTreeMap::new();
        for (&ctor, &s) in &states.values {
            if let Some(c) = ids.ctor_of(ctor)
                && s != Stage::Enabled
            {
                value_stages.insert((c.def(), c.index()), s);
            }
        }
        let ids = Arc::new(besides(&self, ids));
        let mut defs = self.defs;
        if !(self.deprecated.is_empty() && states.deprecated.is_empty()) {
            for (r, rel) in (0..).zip(&mut Arc::make_mut(&mut defs).relations) {
                for (i, x) in Arc::make_mut(rel).indexes.iter_mut().enumerate() {
                    let id = ids.index_id(RelId(r), i).map(|i| Space::Index.obj(i.raw()));
                    x.unique = match x.unique {
                        Uniqueness::Plain => Uniqueness::Plain,
                        _ if id.is_some_and(|o| states.deprecated.contains(&o)) => {
                            Uniqueness::Deprecated
                        }
                        _ => Uniqueness::Promised,
                    };
                }
            }
        }
        Schema {
            defs,
            ids,
            stages,
            value_stages,
            deprecated: states.deprecated.clone(),
            temps: BTreeMap::new(),
        }
    }
}
