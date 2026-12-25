//! Host functions: bodies the embedding program supplies, each called once per batch of rows.

use std::collections::BTreeMap;
use std::fmt;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;

use crate::batch::{self, Batch, BatchBuilder};
use crate::key::Value;
use crate::ranks;

use super::store::{Conv, from_stored};
use super::{Error, Fault, Val, datum};

/// Why a host function's body failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostError(pub String);

impl fmt::Display for HostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for HostError {}

impl From<batch::TooLarge> for HostError {
    fn from(_: batch::TooLarge) -> HostError {
        HostError("a batch column passes 2^31 elements or value bytes".into())
    }
}

/// A host function's body. It takes a batch of one column per parameter and returns a batch of
/// one column of the result type, with as many rows.
pub type HostBody = dyn Fn(&Batch) -> Result<Batch, HostError> + Send + Sync;

/// The bodies of the host functions bound to an open database, with the version each is
/// supplied at, by the name their declarations register them under.
#[derive(Clone, Default)]
pub struct Hosts(BTreeMap<String, (String, Arc<HostBody>)>);

impl fmt::Debug for Hosts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

impl Hosts {
    pub fn insert(
        &mut self,
        name: impl Into<String>,
        version: impl Into<String>,
        body: Arc<HostBody>,
    ) {
        self.0.insert(name.into(), (version.into(), body));
    }
}

/// A call of one host function, as code runs it.
#[derive(Clone, Debug)]
pub(super) struct HostCall {
    /// The function's name in the schema.
    pub function: String,
    /// The name its body is registered under.
    pub symbol: String,
    /// The version its declaration names.
    pub version: String,
    pub params: Vec<batch::Type>,
    pub result: batch::Type,
    pub conv: Conv,
}

impl HostCall {
    /// Call the body bound for this function once with `rows`, the arguments of each row.
    /// Returns the result of each row, or the fault of every row when the body fails, panics, or
    /// returns a batch of another type or length or a value outside its type's domain.
    ///
    /// Fail with `MissingFunction` when no body is bound, and with `OtherVersion` when the body
    /// bound is supplied at another version than the declaration names.
    pub(super) fn call(
        &self,
        hosts: &Hosts,
        rows: &[Vec<&Val>],
    ) -> Result<Result<Vec<Val>, Fault>, Error> {
        let (version, body) = hosts
            .0
            .get(&self.symbol)
            .ok_or_else(|| Error::MissingFunction(self.function.clone()))?;
        if *version != self.version {
            return Err(Error::OtherVersion(self.symbol.clone()));
        }
        let mut b = BatchBuilder::new(batch::Schema::new(self.params.clone()));
        for row in rows {
            let ds = self
                .params
                .iter()
                .zip(row)
                .map(|(t, v)| datum(t, v))
                .collect::<Result<Vec<_>, _>>()?;
            b.push_datums(&ds)?;
        }
        let args = b.finish();
        if let Some(held) = adtb_sys::lock::held_beside(&[ranks::UNDER_A_BODY]) {
            panic!("a host function is called under {held}, which a call it makes may wait for");
        }
        let ran = catch_unwind(AssertUnwindSafe(|| {
            let _outside = adtb_sys::outside::outside();
            body(&args)
        }));
        let out = match ran {
            Err(payload) if payload.is::<crate::runtime::FatalIo>() => resume_unwind(payload),
            Ok(Ok(out)) => out,
            Ok(Err(_)) | Err(_) => return Ok(Err(Fault::FunctionFailed)),
        };
        let fits = out.len() == rows.len() && out.schema().fields() == [self.result.clone()];
        let admitted = fits
            .then(|| {
                (0..out.len())
                    .map(|i| admit(&self.conv, out.value(0, i)))
                    .collect::<Option<Vec<_>>>()
            })
            .flatten();
        Ok(admitted.ok_or(Fault::FunctionFailed))
    }
}

/// Returns the value of stored value `v` at `conv` with every text normalized to NFC, as
/// construction normalizes it, or `None` when it lies outside its type's domain or is not of
/// its shape.
pub fn admit(conv: &Conv, v: Value) -> Option<Val> {
    let v = v.normalized();
    if !v.in_domain() {
        return None;
    }
    from_stored(conv, &v).ok()
}
