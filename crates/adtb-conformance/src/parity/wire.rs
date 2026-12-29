//! The wire run: a server over the open database, the client's connections to it and the
//! outcomes of their replies; and the outcomes of in-process calls in the same terms.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use adtb::runtime::{Addr, Creds, Runtime};
use adtb::{
    AdHocTransaction, Completion as Done, Database, DynRows, Error, Layout, Registered,
    RejectReason, RoleAuthority, TextResults,
};
use adtb_client::{Client, Error as ClientError, Options, Reply};
use adtb_server::{Config, Endpoint, Server, Settings, Wire};
use adtb_sim::SimRuntime;
use adtb_wire::cert::Presented;
use adtb_wire::wire::{self, Bind, End, Type, Writer};
use serde_json::{Value as Json, json};

use super::{Completion, Item, Outcome, Pos};

/// The name of the server's listener, apart from those the cases map peers on, whose ordinals the
/// mappings of the run so leave as they are.
const LISTENER: &str = "parity";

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
    authority: Option<RoleAuthority<SimRuntime>>,
    conns: BTreeMap<Conn, Client<SimRuntime>>,
    /// The OS user id each role connects as, as an OS user named as the role.
    users: BTreeMap<String, u32>,
    /// Each operation the client made, in order, as a trace states it, an operation whose
    /// outcome the run observes marked `observed`.
    pub(crate) sent: Vec<Json>,
    /// The line of the step making operations.
    pub(crate) line: usize,
    /// How the server first broke the protocol on a connection that has ended, which fails the run.
    pub(crate) broken: Option<String>,
}

/// What [`client`] sends once it holds the connection.
pub(crate) enum Sent {
    /// Nothing: the connect itself is the operation observed, a Hello.
    Hello,
    /// The request of this trace operation, whose outcome the run observes.
    Op(Json),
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
        let at = Endpoint::Unix(PathBuf::from("/run/adtb/parity.sock"));
        let settings = Settings {
            name: LISTENER.into(),
            ..Settings::default()
        };
        let addr = server
            .listen(at, settings)
            .map_err(|e| format!("the server does not listen: {e:?}"))?;
        self.server = Some(server);
        self.addr = Some(addr);
        self.authority = Some(db.role_authority());
        Ok(())
    }

    /// Close every connection and shut the server down, before its database closes.
    pub(crate) fn closing(&mut self) {
        for (conn, c) in std::mem::take(&mut self.conns) {
            self.leave(&conn, c);
        }
        if let Some(server) = self.server.take() {
            server.shutdown(DRAIN);
        }
        self.addr = None;
        self.authority = None;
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
        for (conn, c) in std::mem::take(&mut self.conns) {
            self.note(&conn, unbroken(&c));
            std::mem::forget(c);
        }
        if let Some(server) = self.server.take() {
            std::mem::forget(server);
        }
        self.addr = None;
        self.authority = None;
    }

    /// Close connection `conn`, if open.
    pub(crate) fn forget(&mut self, conn: &Conn) {
        if let Some(c) = self.conns.remove(conn) {
            self.leave(conn, c);
        }
    }

    /// Say Goodbye on the connection `conn` of `c`.
    fn leave(&mut self, conn: &Conn, c: Client<SimRuntime>) {
        self.record(conn, json!({"op": "close"}), false);
        self.note(conn, left(c));
    }

    fn note(&mut self, conn: &Conn, ended: Result<(), String>) {
        if let Err(why) = ended {
            let on = conn.bundle.as_deref().unwrap_or("no bundle");
            let broken = || format!("the connection of {} bound to {on}: {why}", conn.role);
            self.broken.get_or_insert_with(broken);
        }
    }

    /// Record operation `op` of connection `conn` as the step running makes it, `observed` when
    /// the run observes its outcome.
    pub(crate) fn record(&mut self, conn: &Conn, mut op: Json, observed: bool) {
        if let Json::Object(o) = &mut op {
            o.insert("line".into(), json!(self.line));
            o.insert("role".into(), json!(conn.role));
            o.insert("bundle".into(), json!(conn.bundle));
            o.insert("observed".into(), json!(observed));
        }
        self.sent.push(op);
    }

    /// Write the peer mapping of the OS user `role` to the role of that name, unless a rule
    /// matches the user or the role does not exist, whose connection the server then refuses.
    /// Returns why it is not written.
    fn mapped(&self, role: &str) -> Result<(), String> {
        let Some(authority) = &self.authority else {
            return Err("no server listens".into());
        };
        let written = match authority.peer_role(LISTENER, Presented::User(role)) {
            Ok(None) => authority.map_peer(role, LISTENER, role),
            ruled => ruled.map(drop),
        };
        match written {
            Err(Error::Rejected {
                reason: RejectReason::Invalid { .. },
            })
            | Ok(()) => Ok(()),
            Err(e) => Err(format!(
                "the peer mapping of `{role}` is not written: {}",
                crate::refusal_text(&e)
            )),
        }
    }

    fn connect(
        &mut self,
        rt: &SimRuntime,
        role: &str,
        bind: Option<Bind>,
    ) -> Result<Client<SimRuntime>, Outcome> {
        let Some(addr) = self.addr.clone() else {
            return Err(Outcome::Unrun("no server listens".into()));
        };
        let next = 2000 + u32::try_from(self.users.len()).expect("few roles");
        let uid = *self.users.entry(role.to_owned()).or_insert(next);
        rt.set_creds(Creds {
            uid,
            gid: uid,
            pid: 1,
        });
        rt.set_user(uid, role);
        self.mapped(role).map_err(Outcome::Unrun)?;
        let mut opts = Options::peer(role, bind);
        opts.database = "app".into();
        opts.client_id = super::CLIENT;
        Client::connect(rt, &addr, &opts).map_err(|e| refused(e, "the connection"))
    }
}

/// Returns the connection `conn` of `leg`, connecting it first when it has none or `fresh` asks
/// for a new one: as its role by peer authentication, bound to `bind`, then recording `sent`.
/// Returns the outcome of a connection that fails.
pub(crate) fn client<'l>(
    leg: &'l mut WireLeg,
    rt: &SimRuntime,
    conn: &Conn,
    bind: Option<Bind>,
    fresh: bool,
    sent: Sent,
) -> Result<&'l mut Client<SimRuntime>, Outcome> {
    if fresh {
        leg.forget(conn);
    }
    let mut connected = Ok(());
    if !leg.conns.contains_key(conn) {
        let binding = bind.as_ref().map(|b| {
            let hash: String = b.version.hash.iter().map(|x| format!("{x:02x}")).collect();
            json!({"bundle": b.bundle, "pins": b.version.number.to_string(), "hash": hash})
        });
        let hello = matches!(sent, Sent::Hello);
        leg.record(conn, json!({"op": "connect", "bind": binding}), hello);
        match leg.connect(rt, &conn.role, bind) {
            Ok(c) => {
                leg.conns.insert(conn.clone(), c);
            }
            Err(o) => connected = Err(o),
        }
    }
    if let Sent::Op(op) = sent {
        leg.record(conn, op, true);
    }
    connected?;
    Ok(leg
        .conns
        .get_mut(conn)
        .expect("the connection was just made"))
}

/// Fail when the server broke the protocol on the connection of `c`.
pub(crate) fn unbroken<R: Runtime>(c: &Client<R>) -> Result<(), String> {
    match c.failed() {
        Some(e) if e.is_malformed() => Err(format!("the server broke the protocol: {e}")),
        _ => Ok(()),
    }
}

/// Say Goodbye on the connection of `c`, which the server may have ended before. Fails when it
/// broke the protocol, before the Goodbye or after, and when it does not close the connection.
pub(crate) fn left<R: Runtime>(c: Client<R>) -> Result<(), String> {
    unbroken(&c)?;
    match c.goodbye() {
        Err(e) if e.is_malformed() || e == ClientError::TimedOut => {
            Err(format!("the Goodbye fails: {e}"))
        }
        _ => Ok(()),
    }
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

/// Returns the outcome of `what`, a request or a connection, that failed with `e`.
pub(crate) fn refused(e: ClientError, what: &str) -> Outcome {
    match e {
        ClientError::Server(f) => Outcome::Failed {
            shown: format!(
                "{:?} reason {} ({})",
                f.class,
                f.reason,
                super::hex(&f.value)
            ),
            value: f.value,
        },
        ClientError::Handshake(r) => Outcome::Unbound(format!("{:?}", r.reason)),
        ClientError::Unencoded(_) => Outcome::Unsent,
        e => Outcome::Unrun(format!("{what} fails: {e}")),
    }
}

/// Returns the outcome of a reply over the wire: of a registered call when `ty`, its one result's
/// rows read at `ty` across every Rows message, none for an empty result; else of ad hoc text,
/// one result for each ResultType.
pub(crate) fn replied(r: Result<Reply, ClientError>, ty: Option<&Type>) -> Outcome {
    let reply = match r {
        Ok(reply) => reply,
        Err(e) => return refused(e, "the request"),
    };
    if let Some(ty) = ty {
        let mut rows = Vec::new();
        for r in &reply.results {
            match r.elements(ty) {
                Ok(vs) => rows.extend(vs.iter().map(|v| encoded(ty, v))),
                Err(e) => return Outcome::Unrun(format!("the rows do not read: {e:?}")),
            }
        }
        let item = Item {
            result_type: None,
            rows,
            ordered: None,
            ty: Some(ty.clone()),
            unread: None,
        };
        return ended(vec![item], &reply.end);
    }
    let mut items = Vec::new();
    for r in &reply.results {
        let described = match r.described() {
            Some(Ok(d)) => Some(d.ty),
            Some(Err(e)) => return Outcome::Unrun(format!("a ResultType does not read: {e:?}")),
            None => None,
        };
        let Some(ty) = described.as_ref() else {
            return Outcome::Unrun("a result of ad hoc text has no ResultType".into());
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
        (Some(p), _) => Completion::Commit(Pos {
            epoch: p.epoch,
            lsn: p.lsn,
            history: p.history,
        }),
        (None, Some(p)) => Completion::Read(Pos {
            epoch: p.epoch,
            lsn: p.lsn,
            history: p.history,
        }),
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
pub(crate) fn text_item(
    rows: &DynRows,
    encoded: impl Fn(&DynRows) -> Result<Vec<Vec<u8>>, Error>,
) -> Result<Item, Error> {
    let mut unread = None;
    Ok(Item {
        result_type: Some(rows.result_type()?),
        rows: match encoded(rows) {
            Ok(encoded) => encoded,
            Err(e) => {
                unread = Some(crate::refusal_text(&e));
                Vec::new()
            }
        },
        ordered: Some(rows.ordered()),
        ty: None,
        unread,
    })
}

/// Returns the item of the result `rows` of a call of `ordinal` of `reg` in process.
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
pub(crate) fn texted<R: Runtime>(db: &Database<R>, got: &Result<TextResults, Error>) -> Outcome {
    let r = match got {
        Ok(r) => r,
        Err(e) => return failed(e),
    };
    let items: Result<Vec<Item>, Error> = r
        .items
        .iter()
        .map(|i| text_item(i, |r| r.wire_rows(&db.schema())))
        .collect();
    let completion = match (r.commit, r.snapshot) {
        (Some(p), _) => Completion::Commit(Pos {
            epoch: p.epoch,
            lsn: p.lsn,
            history: p.history,
        }),
        (None, Some(p)) => Completion::Read(Pos {
            epoch: p.epoch,
            lsn: p.lsn,
            history: p.history,
        }),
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
pub(crate) fn texted_in<R: Runtime>(
    t: &AdHocTransaction<'_, R>,
    got: &Result<Vec<DynRows>, Error>,
) -> Outcome {
    let items = match got {
        Ok(rs) => rs
            .iter()
            .map(|r| text_item(r, |r| t.wire_rows(r)))
            .collect(),
        Err(e) => Err(e.clone()),
    };
    match items {
        Ok(items) => Outcome::Done {
            items,
            completion: None,
            attempts: None,
        },
        Err(e) => failed(&e),
    }
}

/// Returns the item a task's result laid out as `l` starts, its ResultType kept when `text`.
pub(crate) fn laid(l: &Layout, text: bool) -> Item {
    let described = l.result_type().map(<[u8]>::to_vec);
    let ty = described.as_deref().and_then(|body| {
        let limits = wire::Limits {
            bytes: body.len(),
            items: body.len() + 1,
        };
        wire::ResultType::read(&mut wire::Reader::new(body, limits)).ok()
    });
    Item {
        result_type: if text { described } else { None },
        rows: Vec::new(),
        ordered: Some(l.ordered()),
        ty: ty.map(|t| t.ty),
        unread: None,
    }
}

/// Returns the outcome of a task in process that completed as `c` after the results `items`.
pub(crate) fn drained(items: Vec<Item>, c: &Done) -> Outcome {
    let completion = match c {
        Done::Failed(e) => return failed(e),
        Done::Read { snapshot } => Completion::Read(Pos {
            epoch: snapshot.epoch,
            lsn: snapshot.lsn,
            history: snapshot.history,
        }),
        Done::Committed { position, .. } => Completion::Commit(Pos {
            epoch: position.epoch,
            lsn: position.lsn,
            history: position.history,
        }),
        _ => Completion::Neither,
    };
    let attempts = match c {
        Done::Committed { attempts, .. } => u64::from(*attempts),
        _ => 1,
    };
    Outcome::Done {
        items,
        completion: Some(completion),
        attempts: Some(attempts),
    }
}

/// Returns the outcome of a bind refused with `e`, by the reason the table of refusals before
/// Ready names.
pub(crate) fn unbound(e: &Error) -> Outcome {
    Outcome::Unbound(crate::engine::name(e))
}

/// Returns the hexadecimal of the body of a ResultType message describing unordered elements of
/// type `t`, empty when it does not encode.
pub(crate) fn type_hex(t: &Type) -> String {
    let mut w = Writer::new();
    let described = wire::ResultType {
        ty: t.clone(),
        ordered: false,
    };
    match described.write(&mut w) {
        Ok(()) => super::hex(&w.into_bytes()),
        Err(_) => String::new(),
    }
}
