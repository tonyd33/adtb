use super::*;
use crate::kernel::IndexFieldAt;

impl Program {
    /// Returns the arena of every body.
    pub fn terms(&self) -> &Terms {
        &self.terms
    }

    /// Returns each function's term, a `Lam` over its parameters; `None` for Wasm and host
    /// functions.
    pub fn functions(&self) -> &[Option<Tm>] {
        &self.functions
    }

    /// Returns each newtype's domain predicate over its `self` variable.
    pub fn domains(&self) -> &BTreeMap<TypeId, (Var, Tm)> {
        &self.domains
    }

    /// Returns each relation's `on delete retag` new value, a `Lam` over the referrer's row.
    pub fn retags(&self) -> &BTreeMap<RelId, Tm> {
        &self.retags
    }

    /// Returns each index field, its value a `Lam` over the row, keyed by relation, index
    /// position and field position.
    pub fn index_fields(&self) -> &BTreeMap<IndexFieldAt<RelId>, IndexField> {
        &self.index_fields
    }

    /// Returns each user-defined aggregate's parts, by position among `Schema::aggregates`.
    pub fn aggregates(&self) -> &[Option<AggregateTerms>] {
        &self.aggregates
    }
}

impl Adhoc {
    pub fn terms(&self) -> &Terms {
        &self.terms
    }

    /// Returns the term of each query, write and `transact` block, in the order of the text.
    pub fn items(&self) -> &[Tm] {
        &self.items
    }

    /// Returns each command, in the order of the text.
    pub fn commands(&self) -> &[AdhocCommand] {
        &self.commands
    }

    /// Returns the variable of each parameter, by name.
    pub fn params(&self) -> &BTreeMap<String, Var> {
        &self.params
    }

    /// Returns the schema the terms were checked against when the text declares temp relations:
    /// the given schema with each temp relation appended to its relations in the temp module.
    pub fn temps(&self) -> Option<&Committed> {
        self.temps.as_ref()
    }
}
