//! The wire run: a server over the open database, the client's connections to it and the
//! outcomes of their replies; and the outcomes of in-process calls in the same terms.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[cfg(feature = "scripts")]
use adtb::Registered;
use adtb::runtime::{Addr, Creds};
use adtb::{Database, DynRows, Error, TextResults};
use adtb_client::{Client, Error as ClientError, Options, Reply};
use adtb_server::{Config, Server, Settings, Wire};
use adtb_sim::SimRuntime;
use adtb_wire::wire::{self, Bind, End, Type, Writer};

use super::{Completion, Item, Outcome};

/// The listener the server's peer mappings are kept under.
const LISTENER: &str = "local";

/// How long a shutdown sends the replies of calls still running.
const DRAIN: Duration = Duration::from_millis(50);

/// A connection of the wire run: its role and the bundle it is bound to, none for an ad hoc
/// session.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Conn {
    pub(crate) role: String,
    pub(crate) bundle: Option<String>,
}

impl Conn {
    pub(crate) fn ad_hoc(role: &str) -> Conn {
        Conn {
            role: role.to_owned(),
            bundle: None,
        }
    }
}

/// The server of the open database and the client's connections to it.
#[derive(Default)]
pub(crate) struct WireLeg {
    server: Option<Server<SimRuntime>>,
    addr: Option<Addr>,
    conns: BTreeMap<Conn, Client<SimRuntime>>,
    /// The OS user id each role connects as.
    users: BTreeMap<String, u32>,
}

impl WireLeg {
    /// Start a server over `db`, which opened. Returns why it does not listen.
    pub(crate) fn opened(
        &mut self,
        rt: &SimRuntime,
        db: &Database<SimRuntime>,
    ) -> Result<(), String> {
        let config = Arc::new(Config {
            db: db.clone(),
            database: "app".into(),
            release: "adtb parity".into(),
            max_frame: 1 << 16,
            max_streams: 256,
            max_message: 1 << 24,
        });
        let sched = db.scheduler().map_err(|e| crate::refusal_text(&e))?;
        let server = Server::new(rt.clone(), sched, move || {
            Box::new(Wire::new(config.clone()))
        });
        let addr = Addr::Unix(PathBuf::from("/run/adtb/parity.sock"));
        let addr = server
            .listen(addr, Settings::default())
            .map_err(|e| format!("the server does not listen: {e:?}"))?;
        self.server = Some(server);
        self.addr = Some(addr);
        Ok(())
    }

    /// Close every connection and shut the server down, before its database closes.
    pub(crate) fn closing(&mut self) {
        for (_, c) in std::mem::take(&mut self.conns) {
            if c.goodbye().is_err() {
                // The connection already ended: the server closed it, as on a fatal failure.
            }
        }
        if let Some(server) = self.server.take() {
            server.shutdown(DRAIN);
        }
        self.addr = None;
    }

    /// Returns whether connection `conn` is open.
    #[cfg(feature = "scripts")]
    pub(crate) fn has(&self, conn: &Conn) -> bool {
        self.conns.contains_key(conn)
    }

    /// Leak the server and connections of a process that ended without closing them, as a
    /// crash ends it: their threads and sockets went with it.
    #[cfg(feature = "scripts")]
    pub(crate) fn lost(&mut self) {
        for (_, c) in std::mem::take(&mut self.conns) {
            std::mem::forget(c);
        }
        if let Some(server) = self.server.take() {
            std::mem::forget(server);
        }
        self.addr = None;
    }

    /// Close connection `conn`, if open.
    pub(crate) fn forget(&mut self, conn: &Conn) {
        if let Some(c) = self.conns.remove(conn)
            && c.goodbye().is_err()
        {
            // The connection already ended.
        }
    }

    fn connect(
        &mut self,
        rt: &SimRuntime,
        db: &Database<SimRuntime>,
        role: &str,
        bind: Option<Bind>,
    ) -> Result<Client<SimRuntime>, Outcome> {
        let Some(addr) = self.addr.clone() else {
            return Err(Outcome::Unrun("no server listens".into()));
        };
        let next = 2000 + u32::try_from(self.users.len()).expect("few roles");
        let uid = *self.users.entry(role.to_owned()).or_insert(next);
        let user = format!("parity-{uid}");
        let authority = db.role_authority();
        let mapped = authority
            .peer_role(LISTENER, &user)
            .map_err(|e| unrun(&e))?;
        if mapped.as_deref() != Some(role) {
            authority.map_peer(&user, LISTENER, role).map_err(|e| {
                Outcome::Unrun(format!("no peer mapping: {}", crate::refusal_text(&e)))
            })?;
        }
        rt.set_creds(Creds {
            uid,
            gid: uid,
            pid: 1,
        });
        rt.set_user(uid, &user);
        let mut opts = Options::peer(role, bind);
        opts.database = "app".into();
        Client::connect(rt, &addr, &opts).map_err(|e| match e {
            ClientError::Handshake(r) => Outcome::Unbound(format!("{:?}", r.reason)),
            e => Outcome::Unrun(format!("the connection fails: {e}")),
        })
    }
}

/// Returns the connection `conn` of `leg`, connecting it first when it has none or `fresh` asks
/// for a new one: as its role by peer authentication, bound to `bind`. Returns the outcome of a
/// connection that fails.
pub(crate) fn client<'l>(
    leg: &'l mut WireLeg,
    (rt, db): (&SimRuntime, &Database<SimRuntime>),
    conn: &Conn,
    bind: Option<Bind>,
    fresh: bool,
) -> Result<&'l mut Client<SimRuntime>, Outcome> {
    if fresh {
        leg.forget(conn);
    }
    if !leg.conns.contains_key(conn) {
        let c = leg.connect(rt, db, &conn.role, bind)?;
        leg.conns.insert(conn.clone(), c);
    }
    Ok(leg
        .conns
        .get_mut(conn)
        .expect("the connection was just made"))
}

fn unrun(e: &Error) -> Outcome {
    Outcome::Unrun(crate::refusal_text(e))
}

/// Returns the outcome of error `e` in process.
pub(crate) fn failed(e: &Error) -> Outcome {
    match e.encoded() {
        Ok(value) => Outcome::Failed {
            value,
            shown: crate::refusal_text(e),
        },
        Err(w) => Outcome::Unrun(format!("the error does not encode: {w:?}")),
    }
}

/// Returns the outcome of a reply over the wire. `ty` reads the rows of a result with no
/// ResultType, a registered call's.
pub(crate) fn replied(r: Result<Reply, ClientError>, ty: Option<&Type>) -> Outcome {
    let reply = match r {
        Ok(reply) => reply,
        Err(ClientError::Server(f)) => {
            return Outcome::Failed {
                shown: format!(
                    "{:?} reason {} ({})",
                    f.class,
                    f.reason,
                    super::hex(&f.value)
                ),
                value: f.value,
            };
        }
        Err(e) => return Outcome::Unrun(format!("the request fails: {e}")),
    };
    let mut items = Vec::new();
    for r in &reply.results {
        let described = match r.described() {
            Some(Ok(d)) => Some(d.ty),
            Some(Err(e)) => return Outcome::Unrun(format!("a ResultType does not read: {e:?}")),
            None => None,
        };
        let Some(ty) = described.as_ref().or(ty) else {
            return Outcome::Unrun("a result has no type to read it by".into());
        };
        let rows = match r.elements(ty) {
            Ok(vs) => vs.iter().map(|v| encoded(ty, v)).collect(),
            Err(e) => return Outcome::Unrun(format!("the rows do not read: {e:?}")),
        };
        items.push(Item {
            result_type: r.result_type.clone(),
            rows,
            ordered: None,
            ty: Some(ty.clone()),
            unread: None,
        });
    }
    ended(items, &reply.end)
}

/// Returns the outcome of End `end` after `items`.
pub(crate) fn ended(items: Vec<Item>, end: &End) -> Outcome {
    let completion = match (end.commit, end.snapshot) {
        (Some(p), _) => Completion::Commit((p.epoch, p.lsn)),
        (None, Some(p)) => Completion::Read((p.epoch, p.lsn)),
        (None, None) => Completion::Neither,
    };
    Outcome::Done {
        items,
        completion: Some(completion),
        attempts: Some(end.attempts),
    }
}

fn encoded(ty: &Type, v: &wire::Value) -> Vec<u8> {
    let mut w = Writer::new();
    match wire::encode(ty, v, &mut w) {
        Ok(()) => w.into_bytes(),
        Err(_) => Vec::new(),
    }
}

/// Returns the item of ad hoc text's result `rows` in process.
pub(crate) fn text_item(db: &Database<SimRuntime>, rows: &DynRows) -> Result<Item, Error> {
    let mut unread = None;
    Ok(Item {
        result_type: Some(rows.result_type()?),
        rows: match rows.wire_rows(&db.schema()) {
            Ok(encoded) => encoded,
            Err(e) => {
                unread = Some(crate::refusal_text(&e));
                vec![Vec::new(); rows.len()]
            }
        },
        ordered: Some(rows.ordered()),
        ty: None,
        unread,
    })
}

/// Returns the item of the result `rows` of a call of `ordinal` of `reg` in process.
#[cfg(feature = "scripts")]
pub(crate) fn call_item(
    reg: &Registered<SimRuntime>,
    ordinal: u32,
    rows: &DynRows,
) -> Result<Item, Error> {
    Ok(Item {
        result_type: None,
        rows: reg.wire_rows(rows)?,
        ordered: Some(rows.ordered()),
        ty: reg.wire_result(ordinal),
        unread: None,
    })
}

/// Returns the outcome of ad hoc text run as a transaction of its own in process.
pub(crate) fn texted(db: &Database<SimRuntime>, got: Result<TextResults, Error>) -> Outcome {
    let r = match got {
        Ok(r) => r,
        Err(e) => return failed(&e),
    };
    let items: Result<Vec<Item>, Error> = r.items.iter().map(|i| text_item(db, i)).collect();
    let completion = match (r.commit, r.snapshot) {
        (Some(p), _) => Completion::Commit((p.epoch, p.lsn)),
        (None, Some(p)) => Completion::Read((p.epoch, p.lsn)),
        (None, None) => Completion::Neither,
    };
    match items {
        Err(e) => failed(&e),
        Ok(items) => Outcome::Done {
            items,
            completion: Some(completion),
            attempts: Some(u64::from(r.attempts)),
        },
    }
}

/// Returns the outcome of ad hoc text run as one call of an interactive transaction in process,
/// which states no completion.
pub(crate) fn texted_in(db: &Database<SimRuntime>, got: Result<Vec<DynRows>, Error>) -> Outcome {
    match got.and_then(|rs| {
        rs.iter()
            .map(|r| text_item(db, r))
            .collect::<Result<Vec<_>, _>>()
    }) {
        Ok(items) => Outcome::Done {
            items,
            completion: None,
            attempts: None,
        },
        Err(e) => failed(&e),
    }
}
