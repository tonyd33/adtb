//! What a server reads of the engine to accept a connection: the role a peer maps to, the
//! scheduler its connections run on and the file's limits it states in Ready.

use std::sync::Arc;
use std::time::Duration;

use crate::api::entered::Enters;
use crate::exec::Scheduler;
use crate::runtime::Runtime;

use super::super::bundle::EDITION;
use super::super::{Database, Error, OWNER_ROLE};
use super::tables::{PeerRow, Tables};
use super::{RoleAuthority, role_name};

/// The file's limits on interactive transactions, as a connection's Ready states them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TxnLimits {
    /// The `TransactionLimit` setting, `None` for no limit.
    pub transaction: Option<Duration>,
    /// The `IdleLimit` setting, `None` for no limit.
    pub idle: Option<Duration>,
}

impl<R: Runtime> Database<R> {
    /// Returns the scheduler whose workers run submitted tasks, starting it on the first call.
    pub fn scheduler(&self) -> Result<Arc<Scheduler<R>>, Error> {
        Ok(self.engine.call()?.scheduler())
    }
}

impl<R: Runtime> RoleAuthority<R> {
    /// Append the rule of `listener` mapping the peers `pattern` matches to `role`, with the
    /// listener's next ordinal. Refuse a role that does not exist with `Invalid` naming it.
    pub fn map_peer(&self, pattern: &str, listener: &str, role: &str) -> Result<(), Error> {
        let role = role_name(role)?;
        self.access(true, |e, tx, id, changes| {
            let t = Tables::new(e.schema(), id, None);
            t.named_role(e, tx, &role)?;
            let last = t
                .peer_rules(e, tx, listener)?
                .last()
                .map_or(0, |p| p.ordinal);
            let rule = PeerRow {
                listener: listener.to_owned(),
                ordinal: last + 1,
                pattern: pattern.to_owned(),
                role: role.clone(),
            };
            t.add_peer(changes, &rule)?;
            let quoted = pattern.replace('\\', "\\\\").replace('"', "\\\"");
            let statement = format!("map peer \"{quoted}\" on {listener} to {role}");
            t.audit(e, changes, OWNER_ROLE, statement)
        })
    }

    /// Returns the role the first rule of `listener`, in ordinal order, whose pattern matches
    /// `user` names, or `None` when no rule matches. A `*` in a pattern matches any run of
    /// characters.
    pub fn peer_role(&self, listener: &str, user: &str) -> Result<Option<String>, Error> {
        self.access(false, |e, tx, id, _| {
            let t = Tables::new(e.schema(), id, None);
            let rules = t.peer_rules(e, tx, listener)?;
            let rule = rules.into_iter().find(|p| matches(&p.pattern, user));
            #[cfg(any(test, feature = "testing"))]
            if rule.is_none() && e.options.testing.peers_named() {
                return Ok(Some(user.to_owned()));
            }
            Ok(rule.map(|p| p.role))
        })
    }

    /// Returns the newest edition the engine implements.
    pub fn edition(&self) -> &'static str {
        EDITION
    }

    /// Returns the file's limits on interactive transactions.
    pub fn txn_limits(&self) -> Result<TxnLimits, Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        let e = &e.call()?;
        let s = *e.settings.lock(&e.rt);
        Ok(TxnLimits {
            transaction: s.transaction(),
            idle: s.idle(),
        })
    }

    /// Returns the file's `StreamIdleLimit`: how long a result stream may stay blocked on credit.
    pub fn stream_idle_limit(&self) -> Result<Duration, Error> {
        let e = self.engine.upgrade().ok_or_else(Error::closed)?;
        let e = &e.call()?;
        Ok(e.settings.lock(&e.rt).stream_idle())
    }
}

/// Returns whether `pattern`, in which `*` matches any run of characters, matches all of `text`.
fn matches(pattern: &str, text: &str) -> bool {
    let mut parts = pattern.split('*');
    let first = parts.next().unwrap_or_default();
    let Some(mut rest) = text.strip_prefix(first) else {
        return false;
    };
    let parts: Vec<&str> = parts.collect();
    let Some((last, middle)) = parts.split_last() else {
        return rest.is_empty();
    };
    for part in middle {
        match rest.find(part) {
            Some(at) => rest = &rest[at + part.len()..],
            None => return false,
        }
    }
    rest.len() >= last.len() && rest.ends_with(last)
}

#[cfg(test)]
mod tests {
    use super::matches;

    /// Returns whether `p` matches all of `t`, `*` matching any run, by trying every split.
    fn reference(p: &[u8], t: &[u8]) -> bool {
        match p.split_first() {
            None => t.is_empty(),
            Some((b'*', rest)) => (0..=t.len()).any(|i| reference(rest, &t[i..])),
            Some((c, rest)) => t.first() == Some(c) && reference(rest, &t[1..]),
        }
    }

    /// Returns every string of at most `n` bytes drawn from `alphabet`.
    fn strings(alphabet: &[u8], n: usize) -> Vec<String> {
        let mut all = vec![String::new()];
        let mut last = vec![String::new()];
        for _ in 0..n {
            last = (last.iter())
                .flat_map(|s| alphabet.iter().map(move |&c| format!("{s}{}", c as char)))
                .collect();
            all.extend(last.iter().cloned());
        }
        all
    }

    #[test]
    fn a_pattern_matches_exactly_the_texts_some_split_of_its_stars_covers() {
        let (patterns, texts) = (strings(b"ab*", 5), strings(b"ab", 5));
        let mut both = [0; 2];
        for p in &patterns {
            for t in &texts {
                let want = reference(p.as_bytes(), t.as_bytes());
                assert_eq!(want, matches(p, t), "{p:?} against {t:?}");
                both[usize::from(want)] += 1;
            }
        }
        assert!(
            both.iter().all(|&n| n > 1000),
            "matches and misses: {both:?}"
        );
    }
}
