//! The wire protocol over one connection: the preface, Hello and Ready, then calls on streams,
//! their credit, cancellation and idle limit, Ping, Goodbye and shutdown.

mod auth;
mod stream;

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use adtb::runtime::{FatalIo, Instant, Runtime};
use adtb::{
    CallOptions, Database, Error, FatalReason, Format, Login, Pins, RejectReason, RequestId,
    RetryReason, RoleBinding, RoleSession, Task, TaskOptions, TxnId, TxnOptions,
};
use adtb_wire::cert::Presented;
use adtb_wire::wire::{
    self, Call, CallText, Decoder, Direction, FAIR_CHUNK, HANDSHAKE_FRAME, Header, Hello, Kind,
    Message, MessageLimits, PREFACE, Proto, Ready, Reassembler, Refusal, Refused, StreamId,
};

use crate::link::{Origin, Served, Service, Turn};
use auth::{Challenge, Mechanism, failed};
use stream::{Msg, Stop, Stream, error, shutdown};

/// The credit of a Begin, Commit or Rollback stream, whose replies consume none.
const CONTROL_CREDIT: u64 = u64::MAX;

/// The only protocol version served.
const PROTO: Proto = Proto { major: 1, minor: 0 };

/// What a wire connection serves and its limits.
#[derive(Clone, Debug)]
pub struct Config<R: Runtime> {
    pub db: Database<R>,
    /// The name of the database served, which a Hello's empty `database` names too.
    pub database: String,
    /// The server release Ready names.
    pub release: String,
    /// The largest frame body it accepts after Ready.
    pub max_frame: u32,
    pub max_streams: u32,
    /// The most bytes of one request message, and of the partial messages buffered at once.
    pub max_message: usize,
}

/// A connection's session once Ready is sent.
struct Session<R: Runtime> {
    role: RoleSession<R>,
    binding: Option<RoleBinding<R>>,
    /// The client id the Hello states, all zeros for none.
    client: [u8; 16],
    /// The largest frame body the client accepts.
    max_frame: u32,
    streams: BTreeMap<u32, Stream<R>>,
    /// The highest stream id a request used.
    highest: u32,
    /// The stream whose frame the next round sends first.
    turn: u32,
    /// The failure a fatal stop of the database answers every request with.
    failed: Option<Error>,
}

enum Phase<R: Runtime> {
    Preface,
    Hello,
    /// A Hello received, waiting for its peer's user name when it names `peer`.
    Authenticating(Box<Hello>),
    /// A SCRAM challenge sent, waiting for the client's final message.
    Challenged(Box<Challenge>),
    Serving(Box<Session<R>>),
    /// Its last message queued; nothing more is read.
    Ended,
}

/// The wire protocol's service of one connection.
pub struct Wire<R: Runtime> {
    config: Arc<Config<R>>,
    phase: Phase<R>,
    decoder: Decoder,
    messages: Reassembler,
    /// Messages of no stream's call, sent ahead of every stream's.
    ctl: VecDeque<(u32, Msg)>,
    /// The bytes appended to the connection's output, counted from the first.
    appended: u64,
    /// Set once Ready or the refusal of the handshake is queued.
    settled: bool,
    /// The bytes at the front of the input whose frames were taken, past which reading resumes.
    consumed: usize,
    /// The stream whose request is being opened.
    opening: Option<u32>,
}

impl<R: Runtime> std::fmt::Debug for Wire<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Wire").finish_non_exhaustive()
    }
}

impl<R: Runtime> Wire<R> {
    pub fn new(config: Arc<Config<R>>) -> Wire<R> {
        let limits = MessageLimits {
            message_bytes: config.max_message,
            buffered_bytes: config.max_message,
            partial_streams: usize::try_from(config.max_streams).unwrap_or(usize::MAX),
        };
        Wire {
            config,
            phase: Phase::Preface,
            decoder: Decoder::new(Direction::Client, HANDSHAKE_FRAME),
            messages: Reassembler::new(limits),
            ctl: VecDeque::new(),
            appended: 0,
            settled: false,
            consumed: 0,
            opening: None,
        }
    }

    /// Queue `reason` before Ready and end the connection.
    fn refuse(&mut self, reason: Refusal, message: &str) {
        let refused = Refused {
            reason,
            message: message.to_owned(),
        };
        let body = refused.write().unwrap_or_else(|_| {
            let plain = Refused {
                reason,
                message: String::new(),
            };
            plain.write().expect("an empty message is NFC")
        });
        self.ctl.push_back((0, Msg::new(Kind::Error, body)));
        self.phase = Phase::Ended;
        self.settled = true;
    }

    /// Queue `e` on stream 0 after Ready and end the connection.
    fn fail(&mut self, e: &Error) {
        let (kind, body) = error(e);
        self.ctl.push_back((0, Msg::new(kind, body)));
        self.phase = Phase::Ended;
    }

    /// Read the preface and the frames that have arrived, as far as the phase allows.
    fn read(&mut self, turn: &mut Turn<'_>) {
        turn.inbound.drain(..std::mem::take(&mut self.consumed));
        if matches!(self.phase, Phase::Preface) {
            if turn.inbound.len() < PREFACE.len() {
                return;
            }
            if turn.inbound[..PREFACE.len()] != PREFACE {
                turn.inbound.clear();
                self.phase = Phase::Ended;
                return;
            }
            turn.inbound.drain(..PREFACE.len());
            self.phase = Phase::Hello;
        }
        let mut input: &[u8] = turn.inbound;
        while matches!(
            self.phase,
            Phase::Hello | Phase::Challenged(_) | Phase::Serving(_)
        ) {
            match self.decoder.next(&mut input) {
                Ok(Some(frame)) => {
                    let header = frame.header;
                    self.consumed = turn.inbound.len() - input.len();
                    match self.messages.push(frame) {
                        Ok(Some(m)) => self.message(m, turn),
                        Ok(None) => {}
                        Err(e) => self.malformed(header.stream, e.to_string()),
                    }
                }
                Ok(None) => break,
                Err(e) => self.malformed(StreamId(0), e.to_string()),
            }
        }
        let used = turn.inbound.len() - input.len();
        turn.inbound.drain(..used);
        self.consumed = 0;
        if matches!(self.phase, Phase::Ended) {
            turn.inbound.clear();
        }
    }

    /// Answer a malformed message on `stream`: on stream 0 or before Ready, end the connection.
    fn malformed(&mut self, stream: StreamId, detail: String) {
        match &mut self.phase {
            Phase::Serving(s) if stream.0 != 0 => {
                self.messages.discard(stream);
                s.streams.remove(&stream.0);
                s.highest = s.highest.max(stream.0);
                let (kind, body) = error(&malformed(detail));
                self.ctl.push_back((stream.0, Msg::new(kind, body)));
            }
            Phase::Serving(_) => self.fail(&malformed(detail)),
            _ => self.refuse(Refusal::Malformed, &detail),
        }
    }

    fn message(&mut self, m: Message, turn: &Turn<'_>) {
        if matches!(self.phase, Phase::Hello) {
            if m.kind != Kind::Hello {
                return self.refuse(Refusal::Malformed, "the first message is not Hello");
            }
            match Hello::read(&m.body) {
                Ok(h) => self.phase = Phase::Authenticating(Box::new(h)),
                Err(e) => self.refuse(Refusal::Malformed, &e.to_string()),
            }
            return;
        }
        if let Phase::Challenged(c) = &self.phase {
            if m.kind != Kind::AuthResponse {
                return self.refuse(Refusal::Malformed, "only AuthResponse comes before Ready");
            }
            let proven = match wire::read_auth(&m.body) {
                Ok(last) => c.finish(&last, turn.origin),
                Err(e) => Err(malformed(e.to_string())),
            };
            let hello = c.hello.clone();
            let proven = proven.map(|last| (hello.role.clone(), last));
            return self.settle(&hello, turn.origin, proven);
        }
        let Phase::Serving(s) = &mut self.phase else {
            return;
        };
        let body = &m.body;
        let id = m.stream.0;
        match m.kind {
            Kind::Ping => match wire::read_nonce(body) {
                Ok(n) => self
                    .ctl
                    .push_back((0, Msg::new(Kind::Pong, n.to_le_bytes().to_vec()))),
                Err(e) => self.malformed(m.stream, e.to_string()),
            },
            Kind::Goodbye => {
                s.streams.clear();
                self.phase = Phase::Ended;
            }
            Kind::Credit => match wire::read_credit_increment(body) {
                Ok(n) => {
                    if let Some(st) = s.streams.get_mut(&id) {
                        st.credit(n);
                    }
                }
                Err(e) => self.malformed(m.stream, e.to_string()),
            },
            Kind::Cancel => match wire::read_empty(body) {
                Ok(()) => {
                    if let Some(st) = s.streams.get_mut(&id) {
                        st.stop(Stop::Cancel);
                    }
                }
                Err(e) => self.malformed(m.stream, e.to_string()),
            },
            Kind::Hello | Kind::AuthResponse => {
                self.fail(&malformed("a handshake message after Ready".into()));
            }
            _ => self.request(&m, turn),
        }
    }

    /// Open stream `m.stream` with the request `m`, or answer it with its final message.
    fn request(&mut self, m: &Message, turn: &Turn<'_>) {
        let Phase::Serving(s) = &mut self.phase else {
            return;
        };
        let id = m.stream.0;
        if id <= s.highest {
            return self.malformed(
                m.stream,
                format!("stream {id} is not above every stream used"),
            );
        }
        s.highest = id;
        let open = s.streams.len();
        let opened = if let Some(e) = &s.failed {
            Err(e.clone())
        } else if turn.draining {
            Err(shutdown())
        } else if open >= usize::try_from(self.config.max_streams).unwrap_or(usize::MAX) {
            Err(Error::Retry {
                reason: RetryReason::Overloaded {
                    retry_after: Duration::ZERO,
                },
            })
        } else {
            self.opening = Some(id);
            let opened = (self.config.db.role_authority().stream_idle_limit())
                .and_then(|limit| open_stream(s, m, limit));
            self.opening = None;
            opened
        };
        match opened {
            Ok(st) => {
                s.streams.insert(id, st);
            }
            Err(e) => {
                let (kind, body) = error(&e);
                self.ctl.push_back((id, Msg::new(kind, body)));
            }
        }
    }

    /// Authenticate the Hello waiting, and bind it once its role is proven.
    fn authenticate(&mut self, turn: &Turn<'_>) {
        let Phase::Authenticating(hello) = &self.phase else {
            return;
        };
        let hello = (**hello).clone();
        if let Err(r) = self.admit(&hello) {
            return self.refuse(r.0, &r.1);
        }
        let origin = turn.origin;
        let proven = match Mechanism::of(&hello.mechanism, origin) {
            None => Err(failed()),
            Some(Mechanism::Peer) => match &origin.user {
                None => return,
                Some(user) => {
                    let user = user.as_deref().ok().map(Presented::User);
                    self.mapped(&origin.listener, user)
                }
            },
            Some(Mechanism::Certificate) => {
                let subject = origin.tls.as_ref().and_then(|t| t.client.as_ref());
                self.mapped(&origin.listener, subject.map(Presented::Subject))
            }
            Some(Mechanism::Scram { plus }) => {
                match Challenge::new(&self.config.db, hello.clone(), plus) {
                    Ok(c) => {
                        let body = wire::auth_body(c.server_first());
                        self.ctl.push_back((0, Msg::new(Kind::AuthChallenge, body)));
                        self.phase = Phase::Challenged(Box::new(c));
                        return;
                    }
                    Err(e) => Err(e),
                }
            }
        };
        self.settle(&hello, origin, proven.map(|role| (role, Vec::new())));
    }

    /// Returns the role the rule of `listener` matching `credential` maps it to.
    fn mapped(&self, listener: &str, credential: Option<Presented<'_>>) -> Result<String, Error> {
        let Some(credential) = credential else {
            return Err(failed());
        };
        let authority = self.config.db.role_authority();
        authority
            .peer_role(listener, credential)?
            .ok_or_else(failed)
    }

    /// End the authentication of `hello` from `origin`: `proven` is the role its mechanism proved
    /// with the SCRAM server-final message, or why it proved none. Record the attempt's one
    /// `Login` row, then answer Ready once the role proven is the Hello's and has a session and
    /// its binding holds, else the refusal.
    fn settle(&mut self, hello: &Hello, origin: &Origin, proven: Result<(String, Vec<u8>), Error>) {
        let authority = self.config.db.role_authority();
        let session = proven.and_then(|(role, last)| {
            if role != hello.role {
                return Err(failed());
            }
            match authority.session(&role) {
                Ok(session) => Ok((session, last)),
                Err(Error::Rejected {
                    reason: RejectReason::Denied { .. },
                }) => Err(failed()),
                Err(e) => Err(e),
            }
        });
        let login = Login {
            role: &hello.role,
            source: &hello.mechanism,
            listener: &origin.listener,
            failed: session.as_ref().err(),
        };
        if let Err(e) = authority.login(&login) {
            let (reason, message) = refusal(&e);
            return self.refuse(reason, &message);
        }
        match session {
            Ok((session, last)) => self.ready(self.accept(hello, session, last)),
            Err(e) => {
                let (reason, message) = refusal(&e);
                self.refuse(reason, &message);
            }
        }
    }

    /// Queue Ready and serve the session `accepted`, or its refusal.
    fn ready(&mut self, accepted: Result<(Ready, Session<R>), (Refusal, String)>) {
        match accepted {
            Ok((ready, session)) => {
                let body = ready.write().expect("Ready holds NFC text");
                self.ctl.push_back((0, Msg::new(Kind::Ready, body)));
                self.decoder = Decoder::new(Direction::Client, self.config.max_frame);
                self.phase = Phase::Serving(Box::new(session));
                self.settled = true;
            }
            Err((reason, message)) => self.refuse(reason, &message),
        }
    }

    /// Refuse a Hello of a protocol or database the server does not serve, or that carries
    /// initial bytes its mechanism takes none of.
    fn admit(&self, hello: &Hello) -> Result<(), (Refusal, String)> {
        if !(hello.proto_min <= PROTO && PROTO <= hello.proto_max) {
            return Err((Refusal::UnsupportedProtocol, "1.0..1.0".into()));
        }
        if !(hello.database.is_empty() || hello.database == self.config.database) {
            return Err((Refusal::UnknownDatabase, hello.database.clone()));
        }
        if !hello.initial.is_empty() && matches!(hello.mechanism.as_str(), "peer" | "certificate") {
            return Err((
                Refusal::Malformed,
                format!("{} takes no initial bytes", hello.mechanism),
            ));
        }
        Ok(())
    }

    /// Returns Ready, carrying the SCRAM server-final message `last`, and the session of `hello`
    /// once authentication proved its role and issued `session`, or the refusal to answer it with.
    fn accept(
        &self,
        hello: &Hello,
        session: RoleSession<R>,
        last: Vec<u8>,
    ) -> Result<(Ready, Session<R>), (Refusal, String)> {
        let c = &self.config;
        let authority = c.db.role_authority();
        let binding = match &hello.binding {
            None => None,
            Some(b) => {
                if hello.edition.is_some() {
                    return Err((Refusal::EditionLocked, String::new()));
                }
                let pins = Pins {
                    version: Some((b.version.number, hex(&b.version.hash))),
                    catalog: b.catalog.map(|v| v.number),
                    catalog_exact: true,
                };
                let bound = authority.bind(&session, &b.bundle, &pins);
                Some(bound.map_err(|e| refusal(&e))?)
            }
        };
        let edition = match (&binding, &hello.edition) {
            (Some(b), _) => b.binding().edition.clone(),
            (None, Some(e)) if e != authority.edition() => {
                return Err((Refusal::UnknownEdition, e.clone()));
            }
            (None, _) => authority.edition().to_owned(),
        };
        let limits = authority.txn_limits().map_err(|e| refusal(&e))?;
        let stream_idle = authority.stream_idle_limit().map_err(|e| refusal(&e))?;
        let micros = |d: Duration| i64::try_from(d.as_micros()).unwrap_or(i64::MAX);
        let ready = Ready {
            proto: PROTO,
            features: Vec::new(),
            codec: String::new(),
            max_frame: c.max_frame,
            max_streams: c.max_streams,
            connection: session.id(),
            server: c.release.clone(),
            edition,
            last,
            lease_until: binding.as_ref().and_then(|b| b.binding().lease_until),
            stream_idle: micros(stream_idle),
            txn_limit: limits.transaction.map(micros),
            idle_limit: limits.idle.map(micros),
        };
        let session = Session {
            role: session,
            binding,
            client: hello.client_id,
            max_frame: hello.max_frame,
            streams: BTreeMap::new(),
            highest: 0,
            turn: 0,
            failed: None,
        };
        Ok((ready, session))
    }

    /// Take each stream's results, stop the streams idle past the limit or stopped by shutdown,
    /// and queue the final message of each stream that has settled. Returns when it next needs a
    /// turn for a stream's idle limit.
    fn pump(&mut self, turn: &Turn<'_>) -> Option<Instant> {
        let Phase::Serving(s) = &mut self.phase else {
            return None;
        };
        let mut wake: Option<Instant> = None;
        let mut settled = Vec::new();
        for (&id, st) in &mut s.streams {
            if turn.draining {
                st.stop(Stop::Shutdown);
            }
            if let Err(e) = st.pump(turn.waker, turn.sent) {
                st.stop(Stop::Cancel);
                settled.push((id, error(&e)));
                continue;
            }
            match st.idle_at(turn.now) {
                Some(at) if at <= turn.now => {
                    st.stop(Stop::Idle);
                    if let Err(e) = st.pump(turn.waker, turn.sent) {
                        settled.push((id, error(&e)));
                        continue;
                    }
                }
                Some(at) => wake = Some(wake.map_or(at, |w| w.min(at))),
                None => {}
            }
            if let Some(last) = st.last() {
                settled.push((id, last));
            }
        }
        for (id, (kind, body)) in settled {
            s.streams.remove(&id);
            self.ctl.push_back((id, Msg::new(kind, body)));
        }
        wake
    }

    /// Frame what is queued into `out` while it has room: the messages of no stream's call
    /// whole, then one frame of each stream with a message in turn.
    fn write(&mut self, out: &mut Vec<u8>, bound: usize) {
        let max = match &self.phase {
            Phase::Serving(s) => s.max_frame.min(FAIR_CHUNK),
            _ => HANDSHAKE_FRAME,
        };
        while let Some((id, msg)) = self.ctl.front_mut() {
            if !frame(out, bound, &mut self.appended, (*id, msg), max) {
                return;
            }
            if msg.at == msg.body.len() {
                self.ctl.pop_front();
            }
        }
        let Phase::Serving(s) = &mut self.phase else {
            return;
        };
        loop {
            let ids: Vec<u32> = (s.streams.range(s.turn..).chain(s.streams.range(..s.turn)))
                .filter(|(_, st)| !st.msgs.is_empty())
                .map(|(&id, _)| id)
                .collect();
            if ids.is_empty() {
                return;
            }
            for id in ids {
                let st = s
                    .streams
                    .get_mut(&id)
                    .expect("the id was listed from the map");
                let msg = st
                    .msgs
                    .front_mut()
                    .expect("the stream was listed with a message");
                if !frame(out, bound, &mut self.appended, (id, msg), max) {
                    s.turn = id;
                    return;
                }
                if msg.at == msg.body.len() {
                    let msg = st.msgs.pop_front().expect("the front message was framed");
                    st.framed(self.appended, &msg);
                }
                s.turn = id.wrapping_add(1);
            }
        }
    }
}

impl<R: Runtime> Service for Wire<R> {
    fn serve(&mut self, turn: &mut Turn<'_>) -> Served {
        self.read(turn);
        if matches!(self.phase, Phase::Authenticating(_)) {
            self.authenticate(turn);
            self.read(turn);
        }
        let wake_at = self.pump(turn);
        self.write(turn.out, turn.bound);
        let (open, failed) = match &self.phase {
            Phase::Serving(s) => (!s.streams.is_empty(), s.failed.is_some()),
            _ => (false, false),
        };
        let done = self.ctl.is_empty()
            && (matches!(self.phase, Phase::Ended) || !open && (turn.draining || failed));
        Served {
            settled: self.settled,
            done,
            wake_at,
        }
    }

    fn fatal(&mut self, failure: &FatalIo) {
        let e = Error::stopped(failure);
        let Phase::Serving(s) = &mut self.phase else {
            self.phase = Phase::Ended;
            return;
        };
        if let Some(id) = self.opening.take() {
            let (kind, body) = error(&e);
            self.ctl.push_back((id, Msg::new(kind, body)));
        }
        for st in s.streams.values_mut() {
            st.stop(Stop::Fatal(Box::new(e.clone())));
        }
        s.failed = Some(e);
    }
}

/// Append the next frame of `msg` on stream `id`, at most `max` bytes of body, when `out` has
/// room for it within `bound`. Returns whether it did.
fn frame(
    out: &mut Vec<u8>,
    bound: usize,
    appended: &mut u64,
    (id, msg): (u32, &mut Msg),
    max: u32,
) -> bool {
    let left = msg.body.len() - msg.at;
    let len = left.min(max as usize);
    if out.len() + 12 + len > bound {
        return false;
    }
    let header = Header {
        length: u32::try_from(len).expect("a frame body is at most max_frame"),
        stream: StreamId(id),
        kind: msg.kind,
        more: len < left,
        compressed: false,
    };
    let head = header
        .encode(Direction::Server, max)
        .expect("a server frame of a kind the server sends on its stream encodes");
    out.extend_from_slice(&head);
    out.extend_from_slice(&msg.body[msg.at..msg.at + len]);
    msg.at += len;
    *appended += (12 + len) as u64;
    true
}

/// Returns the stream of the request `m`, its task submitted and blocked on credit for at most
/// `limit`, or the error to answer it with.
fn open_stream<R: Runtime>(
    s: &Session<R>,
    m: &Message,
    limit: Duration,
) -> Result<Stream<R>, Error> {
    match m.kind {
        Kind::Call => {
            let call = Call::read(&m.body).map_err(|e| malformed(e.to_string()))?;
            let Some(binding) = &s.binding else {
                return Err(rejected(RejectReason::UnknownQuery));
            };
            let opts = options(&call.options, call.format, s.client)?;
            let ordinal =
                u32::try_from(call.ordinal).map_err(|_| rejected(RejectReason::UnknownQuery))?;
            let args = binding.arguments(ordinal, &call.args)?;
            let task: Task<R> = match call.options.txn {
                Some(t) => binding.submit_in(txn(t)?, ordinal, args, opts)?,
                None => binding.submit(ordinal, args, opts)?,
            };
            Ok(Stream::new(task, false, call.credit, limit))
        }
        Kind::CallText => {
            let text = CallText::read(&m.body).map_err(|e| malformed(e.to_string()))?;
            let opts = options(&text.options, text.format, s.client)?;
            let params = s.role.text_params(&text.params)?;
            let named: Vec<_> = (params.iter())
                .map(|(n, t, v)| (n.as_str(), t.clone(), v.clone()))
                .collect();
            let t = &text.text;
            let task = match (text.options.txn, &s.binding) {
                (None, _) => s.role.submit_text(t, &named, opts)?,
                (Some(n), Some(b)) => b.submit_text_in(txn(n)?, t, &named, opts)?,
                (Some(n), None) => s.role.submit_text_in(txn(n)?, t, &named, opts)?,
            };
            Ok(Stream::new(task, true, text.credit, limit))
        }
        Kind::Begin => {
            let begin = wire::Begin::read(&m.body).map_err(|e| malformed(e.to_string()))?;
            let opts = begin_options(&begin)?;
            let task = match &s.binding {
                Some(b) => b.begin(&opts)?,
                None => s.role.begin(&opts)?,
            };
            Ok(Stream::new(task, false, CONTROL_CREDIT, limit))
        }
        Kind::Commit => {
            let commit = wire::Commit::read(&m.body).map_err(|e| malformed(e.to_string()))?;
            let request = (commit.request)
                .map(|n| RequestId::new(s.client, n))
                .transpose()?;
            let (id, level) = (txn(commit.txn)?, commit.durability.map(durability));
            let task = match &s.binding {
                Some(b) => b.commit(id, level, request)?,
                None => s.role.commit(id, level, request)?,
            };
            Ok(Stream::new(task, false, CONTROL_CREDIT, limit))
        }
        Kind::Rollback => {
            let id = wire::read_txn(&m.body).map_err(|e| malformed(e.to_string()))?;
            let task = match &s.binding {
                Some(b) => b.rollback(txn(id)?)?,
                None => s.role.rollback(txn(id)?)?,
            };
            Ok(Stream::new(task, false, CONTROL_CREDIT, limit))
        }
        Kind::Subscribe | Kind::FeedAck => {
            Err(malformed("the feature `feeds` was not granted".into()))
        }
        Kind::Append | Kind::AppendData | Kind::AppendEnd => {
            Err(malformed("the feature `arrow` was not granted".into()))
        }
        _ => Err(rejected(RejectReason::Denied {
            detail: format!("this server does not serve {:?} yet", m.kind),
        })),
    }
}

/// Returns the task options of a call's `o`, its request number one of client `client`, or the
/// error to answer it with.
fn options(
    o: &wire::CallOptions,
    format: wire::Format,
    client: [u8; 16],
) -> Result<TaskOptions, Error> {
    if format == wire::Format::Arrow {
        return Err(malformed("the feature `arrow` was not granted".into()));
    }
    let request = (o.request).map(|n| RequestId::new(client, n)).transpose()?;
    if o.assert.is_some() {
        return Err(unserved("assert"));
    }
    let call = CallOptions {
        deadline: o.deadline.map(instant),
        limit: o.limit.map(micros),
        priority: o.priority,
        durability: o.durability.map(durability).unwrap_or_default(),
        after: o.after.map(position),
        retry: o.retry.map(|n| u32::try_from(n).unwrap_or(u32::MAX)),
        ..CallOptions::default()
    };
    Ok(TaskOptions {
        call,
        format: Format::Rows,
        request,
    })
}

/// Returns the options of the transaction Begin `b` opens, or the error to answer it with.
fn begin_options(b: &wire::Begin) -> Result<TxnOptions, Error> {
    if b.assert.is_some() {
        return Err(unserved("assert"));
    }
    Ok(TxnOptions {
        read_only: b.read_only,
        deferrable: b.deferrable,
        deadline: b.deadline.map(instant),
        limit: b.limit.map(micros),
        priority: b.priority,
        durability: b.durability.map(durability).unwrap_or_default(),
        after: b.after.map(position),
        assert: None,
    })
}

/// Returns the transaction a request names by `n`; one no transaction can take is unknown.
fn txn(n: u64) -> Result<TxnId, Error> {
    TxnId::from_wire(n).ok_or_else(|| rejected(RejectReason::UnknownTransaction))
}

fn unserved(option: &str) -> Error {
    rejected(RejectReason::Invalid {
        detail: format!("this server does not take the option `{option}` yet"),
    })
}

fn micros(n: i64) -> Duration {
    Duration::from_micros(n.unsigned_abs())
}

fn instant(at: i64) -> SystemTime {
    if at >= 0 {
        SystemTime::UNIX_EPOCH + micros(at)
    } else {
        SystemTime::UNIX_EPOCH - micros(at)
    }
}

fn durability(d: wire::Durability) -> adtb::Durability {
    match d {
        wire::Durability::Local => adtb::Durability::Local,
        wire::Durability::Quorum => adtb::Durability::Quorum,
    }
}

fn position(p: wire::Position) -> adtb::Position {
    adtb::Position {
        epoch: p.epoch,
        lsn: p.lsn,
    }
}

fn rejected(reason: RejectReason) -> Error {
    Error::Rejected { reason }
}

fn malformed(detail: String) -> Error {
    Error::Fatal {
        reason: FatalReason::Malformed { detail },
    }
}

/// Returns the pre-Ready refusal answering `e`: a reason with a code of its own keeps it, a closed
/// database answers `Shutdown` and every other reason `Internal`. `AuthFailed` carries no detail.
fn refusal(e: &Error) -> (Refusal, String) {
    let detail = e.to_string();
    let reason = match e {
        Error::Rejected { reason } => match reason {
            RejectReason::UnknownBundle { .. } => Refusal::UnknownBundle,
            RejectReason::VersionMismatch { .. } => Refusal::VersionMismatch,
            RejectReason::CatalogMismatch { .. } => Refusal::CatalogMismatch,
            RejectReason::Retired { .. } => Refusal::Retired,
            RejectReason::BundleExpired { .. } => Refusal::BundleExpired,
            RejectReason::BundleSuperseded { .. } => Refusal::BundleSuperseded,
            RejectReason::Denied { .. } => Refusal::Denied,
            RejectReason::AuthFailed => return (Refusal::AuthFailed, String::new()),
            RejectReason::UnsupportedProtocol { .. } => Refusal::UnsupportedProtocol,
            RejectReason::UnknownDatabase { .. } => Refusal::UnknownDatabase,
            RejectReason::EditionLocked => Refusal::EditionLocked,
            RejectReason::UnknownEdition { .. } => Refusal::UnknownEdition,
            RejectReason::Closed => Refusal::Shutdown,
            RejectReason::Violated { .. }
            | RejectReason::KeyViolation { .. }
            | RejectReason::KeyChanged { .. }
            | RejectReason::NotOpen { .. }
            | RejectReason::UserError { .. }
            | RejectReason::Faulted { .. }
            | RejectReason::Invalid { .. }
            | RejectReason::SchemaRefused { .. }
            | RejectReason::Untranslatable { .. }
            | RejectReason::BadInput { .. }
            | RejectReason::SchemaMismatch { .. }
            | RejectReason::Cancelled
            | RejectReason::Terminated
            | RejectReason::DeadlineExceeded
            | RejectReason::StatementLimit { .. }
            | RejectReason::TransactionExpired { .. }
            | RejectReason::TransactionBusy
            | RejectReason::MixedVersions
            | RejectReason::UnknownQuery
            | RejectReason::UnknownTransaction
            | RejectReason::BundleStale { .. }
            | RejectReason::DowngradeRefused { .. }
            | RejectReason::TooOld { .. }
            | RejectReason::HistoryUnavailable { .. }
            | RejectReason::PositionNotOnHistory { .. }
            | RejectReason::WrongVersion { .. }
            | RejectReason::ReadOnlyReplica { .. }
            | RejectReason::RequestExpired
            | RejectReason::RequestReused
            | RejectReason::MigrationInProgress
            | RejectReason::DumpDamaged { .. }
            | RejectReason::BackupDamaged { .. }
            | RejectReason::RestorePointUnavailable { .. }
            | RejectReason::Internal { .. }
            | RejectReason::RowTooLarge { .. }
            | RejectReason::KeyTooLarge { .. } => Refusal::Internal,
        },
        Error::Retry { reason } => match reason {
            RetryReason::Serialization { .. } => Refusal::Serialization,
            RetryReason::SafePointTimeout { .. } => Refusal::SafePointTimeout,
            RetryReason::Overloaded { .. } => Refusal::Overloaded,
            RetryReason::StreamIdle { .. } => Refusal::StreamIdle,
            RetryReason::FileChanged { .. } => Refusal::FileChanged,
            RetryReason::Fenced => Refusal::Fenced,
            RetryReason::ReplayConflict { .. } => Refusal::ReplayConflict,
            RetryReason::Shutdown => Refusal::Shutdown,
        },
        Error::Fatal { reason } => match reason {
            FatalReason::Malformed { .. } => Refusal::Malformed,
            FatalReason::Quarantined { .. }
            | FatalReason::MissingFunction { .. }
            | FatalReason::Storage { .. } => Refusal::Internal,
        },
    };
    (reason, detail)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}
