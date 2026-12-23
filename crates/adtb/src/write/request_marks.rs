//! The rows of `sys::request_marks`, each a client's marks as `catalog::requests` holds them now.

use std::collections::{BTreeMap, BTreeSet};

use adtb_lang::ids::{CatFieldId, engine_ctor as k, engine_field as f, engine_rel};

use crate::catalog::engine_relation;
use crate::exec::Val;
use crate::runtime::Runtime;

use super::{Broken, Database, EngineRow, Error};

const REQUEST: [CatFieldId; 7] = [
    f::REQUEST_CLIENT,
    f::REQUEST_NUMBER,
    f::REQUEST_CALL,
    f::REQUEST_POSITION,
    f::REQUEST_ATTEMPTS,
    f::REQUEST_COMMITTED,
    f::REQUEST_REPLY,
];

const MARK: [CatFieldId; 4] = [
    f::REQUEST_MARK_ID,
    f::REQUEST_MARK_CLIENT,
    f::REQUEST_MARK_LOW,
    f::REQUEST_MARK_RECORDED,
];

impl<R: Runtime> Database<R> {
    /// Returns a row of `sys::request_marks` for each client `catalog::requests` holds a row of,
    /// read now: the client id in lowercase hex, its low-water mark, one above the number of its
    /// row without a reply, else 0, and how many of its rows hold a reply. Keys follow the
    /// clients' order from 1.
    ///
    /// Fail with `Broken` naming a row of `catalog::requests` whose client or number is not of
    /// its type.
    pub(super) fn request_marks(&self) -> Result<BTreeSet<Val>, Error> {
        let request = EngineRow::new(&self.schema, k::REQUEST, REQUEST)?;
        let mark = EngineRow::new(&self.schema, k::REQUEST_MARK, MARK)?;
        let rel = engine_relation(&self.schema, engine_rel::REQUESTS);
        let tx = self.begin_untracked()?;
        let rows = self.relation_rows(&tx, rel, None);
        self.end_untracked(tx);
        let mut clients: BTreeMap<Vec<u8>, (i64, i64)> = BTreeMap::new();
        for row in rows? {
            let unread = || {
                Error::from(Broken::EngineCtor {
                    ctor: k::REQUEST,
                    detail: "holds a row whose client or number is not of its type".into(),
                })
            };
            let (Some(Val::Bytes(client)), Some(Val::Int(number)), Some(reply)) = (
                request.get(&row, 0),
                request.get(&row, 1),
                request.get(&row, 6),
            ) else {
                return Err(unread());
            };
            let (low, recorded) = clients.entry(client.to_vec()).or_default();
            if *reply == Val::none() {
                *low = (*low).max(number.saturating_add(1));
            } else {
                *recorded += 1;
            }
        }
        Ok((1..)
            .zip(clients)
            .map(|(id, (client, (low, recorded)))| {
                let hex: String = client.iter().map(|b| format!("{b:02x}")).collect();
                mark.row([
                    Val::Int(id),
                    Val::Text(hex.into()),
                    Val::Int(low),
                    Val::Int(recorded),
                ])
            })
            .collect())
    }
}
