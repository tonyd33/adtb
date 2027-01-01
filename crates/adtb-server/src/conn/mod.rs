//! The wire protocol over one connection: the preface, Hello and Ready, then calls on streams,
//! their credit, cancellation and idle limit, Ping, Goodbye and shutdown.

mod auth;
mod replies;
mod stream;

use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use adtb::runtime::{FatalIo, Instant, Length, Runtime};
use adtb::{
    CallOptions, Database, Error, FatalReason, Format, Login, Pins, RejectReason, RequestId,
    RetryReason, RoleBinding, RoleSession, Task, TaskOptions, TxnId, TxnOptions,
};
use adtb_wire::cert::Presented;
use adtb_wire::wire::{
    self, Call, CallText, ClientMessage, Decoder, Direction, FAIR_CHUNK, HANDSHAKE_FRAME, Header,
    Hello, Kind, Message, MessageLimits, PREFACE, Proto, Ready, Reassembler, Refusal, Refused,
    StreamId,
};

use crate::link::{Origin, Served, Service, Turn};
use auth::{Challenge, Mechanism, failed};
use replies::Replies;
use stream::{Msg, Stop, Stream, shutdown};

/// The credit of a Begin, Commit or Rollback stream, whose replies consume none.
const CONTROL_CREDIT: u64 = u64::MAX;

/// The only protocol version served.
const PROTO: Proto = Proto { major: 2, minor: 0 };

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

impl<R: Runtime> Config<R> {
    /// Returns the bytes a connection may make the server hold under no call's grant: the partial
    /// messages, the requests waiting and, of as much as the two, the replies.
    fn most_held(&self) -> usize {
        self.max_message.saturating_mul(4)
    }
}

/// A message that opens a stream.
enum Request {
    Call(Call),
    CallText(CallText),
    Begin(wire::Begin),
    Commit(wire::Commit),
    Rollback(u64),
}

impl Request {
    /// Returns whether a Cancel stops it: each other request runs to its own reply.
    fn is_call(&self) -> bool {
        match self {
            Request::Call(_) | Request::CallText(_) => true,
            Request::Begin(_) | Request::Commit(_) | Request::Rollback(_) => false,
        }
    }

    /// Returns whether it names an open transaction.
    fn is_within(&self) -> bool {
        match self {
            Request::Call(Call { options, .. }) | Request::CallText(CallText { options, .. }) => {
                options.txn.is_some()
            }
            Request::Begin(_) => false,
            Request::Commit(_) | Request::Rollback(_) => true,
        }
    }

    /// Returns the deadline of a call or a Begin.
    fn deadline(&self) -> Option<SystemTime> {
        let deadline = match self {
            Request::Call(Call { options, .. }) | Request::CallText(CallText { options, .. }) => {
                options.deadline
            }
            Request::Begin(b) => b.deadline,
            Request::Commit(_) | Request::Rollback(_) => None,
        };
        deadline.map(instant)
    }
}

/// A request the engine has not let in yet.
struct Waiting {
    stream: StreamId,
    request: Request,
    /// The bytes of its message.
    bytes: usize,
    /// The credit that arrived since.
    credit: u64,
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
    /// The requests the engine has not let in yet, in order.
    waiting: VecDeque<Waiting>,
    /// The highest stream id a request used.
    highest: u32,
    /// The stream whose frame the next round sends first.
    turn: u32,
    /// The failure a fatal stop of the database answers every request with.
    failed: Option<Error>,
}

impl<R: Runtime> Session<R> {
    /// Returns the bytes of the requests waiting.
    fn waiting(&self) -> usize {
        self.waiting.iter().map(|w| w.bytes).sum()
    }
}

enum Phase<R: Runtime> {
    Preface,
    Hello,
    /// A Hello received, waiting for its peer's user name when it names `peer`.
    Authenticating(Box<Hello>),
    /// A SCRAM challenge sent, waiting for the client's final message.
    Challenged(Box<Challenge>),
    /// A SCRAM exchange ended: the role it proved with the server-final message, or why none.
    Proven(Box<(Hello, Proven)>),
    Serving(Box<Session<R>>),
    /// Its last message queued; nothing more is read.
    Ended,
}

/// The role a mechanism proved with the SCRAM server-final message, or why it proved none.
type Proven = Result<(String, Vec<u8>), Error>;

/// The wire protocol's service of one connection.
pub struct Wire<R: Runtime> {
    config: Arc<Config<R>>,
    phase: Phase<R>,
    decoder: Decoder,
    messages: Reassembler,
    /// Messages of no stream's call, sent ahead of every stream's.
    ctl: Replies,
    /// The bytes appended to the connection's output, counted from the first.
    appended: u64,
    /// The bytes of it the client had taken by the last turn.
    taken: u64,
    /// When the client last took a byte, or the first it has not taken was appended; `None` with
    /// none left to take.
    untaken: Option<Instant>,
    /// Set once Ready or the refusal of the handshake is queued.
    settled: bool,
    /// The bytes at the front of the input whose frames were taken, past which reading resumes.
    consumed: usize,
    /// The stream whose request is being opened.
    opening: Option<u32>,
}

adtb_sys::debug_name!([R: Runtime] Wire<R>);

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
            ctl: Replies::default(),
            appended: 0,
            taken: 0,
            untaken: None,
            settled: false,
            consumed: 0,
            opening: None,
        }
    }

    /// Returns the bytes it holds under no call's grant, and those under one.
    fn held(&self) -> (usize, usize) {
        let Wire {
            phase,
            messages,
            ctl,
            config: _,
            decoder: _,
            appended: _,
            taken: _,
            untaken: _,
            settled: _,
            consumed: _,
            opening: _,
        } = self;
        let own = messages.buffered_bytes() + ctl.held();
        match phase {
            Phase::Serving(s) => {
                let results = s.streams.values().map(Stream::held).sum();
                (own + s.waiting(), results)
            }
            Phase::Preface
            | Phase::Hello
            | Phase::Authenticating(_)
            | Phase::Challenged(_)
            | Phase::Proven(_)
            | Phase::Ended => (own, 0),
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
        self.ctl.push(0, Kind::Error, body);
        self.phase = Phase::Ended;
        self.settled = true;
    }

    /// Queue `e` on stream 0 after Ready and end the connection.
    fn fail(&mut self, e: &Error) {
        self.ctl.error(0, e);
        self.phase = Phase::Ended;
    }

    /// Read the preface and the frames that have arrived, as far as the phase and the bound on the
    /// replies not yet sent allow.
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
        while self.ctl.held() < turn.bound
            && matches!(
                self.phase,
                Phase::Hello | Phase::Challenged(_) | Phase::Serving(_)
            )
        {
            match self.decoder.next(&mut input) {
                Ok(Some(frame)) => {
                    let header = frame.header;
                    self.consumed = turn.inbound.len() - input.len();
                    match self.messages.push(frame) {
                        Ok(Some(m)) => self.message(m, turn),
                        Ok(None) => {}
                        Err(e) => {
                            (self.messages).discard(header.stream, header.kind, header.more);
                            self.malformed(header.stream, e.to_string());
                            if self.messages.partial_streams() > self.config.max_streams as usize {
                                self.malformed(StreamId(0), "too many unfinished messages".into());
                            }
                        }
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
                s.streams.remove(&stream.0);
                s.waiting.retain(|w| w.stream != stream);
                s.highest = s.highest.max(stream.0);
                self.ctl.error(stream.0, &malformed(detail));
            }
            Phase::Serving(_) => self.fail(&malformed(detail)),
            _ => self.refuse(Refusal::Malformed, &detail),
        }
    }

    fn message(&mut self, m: Message, turn: &Turn<'_>) {
        let read = ClientMessage::read(m.kind, &m.body);
        match (&self.phase, read) {
            (Phase::Hello, Ok(ClientMessage::Hello(h))) => self.phase = Phase::Authenticating(h),
            (Phase::Hello, Ok(_)) => {
                self.refuse(Refusal::Malformed, "the first message is not Hello");
            }
            (Phase::Challenged(c), read) => {
                let proven = match read {
                    Ok(ClientMessage::AuthResponse(last)) => c.finish(&last, turn.origin),
                    Err(e) if m.kind == Kind::AuthResponse => Err(malformed(e.to_string())),
                    _ => {
                        let why = "only AuthResponse comes before Ready";
                        return self.refuse(Refusal::Malformed, why);
                    }
                };
                let hello = c.hello.clone();
                let proven = proven.map(|last| (hello.role.clone(), last));
                self.phase = Phase::Proven(Box::new((hello, proven)));
            }
            (Phase::Serving(_), Ok(read)) => self.serving(m.stream, read, m.body.len(), turn),
            (_, Err(e)) => self.malformed(m.stream, e.to_string()),
            (
                Phase::Preface | Phase::Authenticating(_) | Phase::Proven(_) | Phase::Ended,
                Ok(_),
            ) => {}
        }
    }

    /// Take the message `m` of `bytes` on `stream` after Ready.
    fn serving(&mut self, stream: StreamId, m: ClientMessage, bytes: usize, turn: &Turn<'_>) {
        let Phase::Serving(s) = &mut self.phase else {
            return;
        };
        let request = match m {
            ClientMessage::Ping(n) => {
                return self.ctl.push(0, Kind::Pong, n.to_le_bytes().to_vec());
            }
            ClientMessage::Goodbye => {
                s.streams.clear();
                s.waiting.clear();
                self.phase = Phase::Ended;
                return;
            }
            ClientMessage::Credit(n) => {
                if let Some(st) = s.streams.get_mut(&stream.0) {
                    st.credit(u64::from(n));
                } else if let Some(w) = s.waiting.iter_mut().find(|w| w.stream == stream) {
                    w.credit = w.credit.saturating_add(u64::from(n));
                }
                return;
            }
            ClientMessage::Cancel => {
                if let Some(st) = s.streams.get_mut(&stream.0) {
                    st.stop(Stop::Cancel);
                } else if let Some(at) = (s.waiting.iter()).position(
                    |Waiting {
                         stream: id,
                         request: r,
                         ..
                     }| *id == stream && r.is_call(),
                ) {
                    s.waiting.remove(at);
                    self.ctl.error(stream.0, &rejected(RejectReason::Cancelled));
                }
                return;
            }
            ClientMessage::Hello(_) | ClientMessage::AuthResponse(_) => {
                return self.malformed(StreamId(0), "a handshake message after Ready".into());
            }
            ClientMessage::Feeds => {
                return self.malformed(stream, "the feature `feeds` was not granted".into());
            }
            ClientMessage::Arrow => {
                return self.malformed(stream, "the feature `arrow` was not granted".into());
            }
            ClientMessage::Call(c) => Request::Call(c),
            ClientMessage::CallText(c) => Request::CallText(c),
            ClientMessage::Begin(b) => Request::Begin(b),
            ClientMessage::Commit(c) => Request::Commit(c),
            ClientMessage::Rollback(txn) => Request::Rollback(txn),
        };
        self.request(stream, request, bytes, turn);
    }

    /// Open `stream` with the request `r` of `bytes` once the engine lets it in, or answer it with its final
    /// message.
    fn request(&mut self, stream: StreamId, r: Request, bytes: usize, turn: &Turn<'_>) {
        let Phase::Serving(s) = &mut self.phase else {
            return;
        };
        let id = stream.0;
        if id <= s.highest {
            return self.malformed(
                stream,
                format!("stream {id} is not above every stream used"),
            );
        }
        s.highest = id;
        let answered = s.failed.is_some() || turn.draining;
        let open = s.streams.len() + s.waiting.len();
        let full = s.waiting() > 0 && s.waiting() + bytes > self.config.max_message;
        if !answered && (full || open >= self.config.max_streams as usize) {
            let reason = RetryReason::Overloaded {
                retry_after: Duration::ZERO,
            };
            return self.ctl.error(id, &Error::Retry { reason });
        }
        s.waiting.push_back(Waiting {
            stream,
            request: r,
            bytes,
            credit: 0,
        });
        self.open(turn);
    }

    /// Open the stream of each request waiting that the engine lets in, or answer it with its final
    /// message, those naming a transaction in order.
    /// Returns how soon to try again where the engine lets no request in yet.
    fn open(&mut self, turn: &Turn<'_>) -> Option<Duration> {
        let Phase::Serving(s) = &mut self.phase else {
            return None;
        };
        let mut again = None;
        // How soon to try the requests of open transactions, which go in in order.
        let mut within = None;
        let mut at = 0;
        while let Some(Waiting {
            stream,
            request: r,
            bytes,
            credit,
        }) = s.waiting.remove(at)
        {
            let id = stream.0;
            let opened = if let Some(e) = &s.failed {
                Err(e.clone())
            } else if turn.draining {
                Err(shutdown())
            } else {
                let authority = self.config.db.role_authority();
                let open =
                    || (authority.stream_idle_limit()).and_then(|limit| open_stream(s, &r, limit));
                self.opening = Some(id);
                let opened = match (r.is_within(), within) {
                    (true, Some(after)) => Ok(Err(after)),
                    (true, None) => Ok(authority.step(open)),
                    (false, _) => s.role.step(r.deadline(), open),
                };
                self.opening = None;
                match opened {
                    Ok(Ok(opened)) => opened,
                    Err(ended) => Err(ended),
                    Ok(Err(after)) => {
                        let waiting = Waiting {
                            stream,
                            request: r,
                            bytes,
                            credit,
                        };
                        within = within.or(waiting.request.is_within().then_some(after));
                        again = Some(after);
                        s.waiting.insert(at, waiting);
                        at += 1;
                        continue;
                    }
                }
            };
            match opened {
                Ok(mut st) => {
                    st.credit(credit);
                    s.streams.insert(id, st);
                }
                Err(e) => self.ctl.error(id, &e),
            }
        }
        again
    }

    /// Take the handshake as far as what has arrived allows. Returns how soon to try again where
    /// the engine lets no login in yet.
    fn handshake(&mut self, turn: &mut Turn<'_>) -> Option<Duration> {
        self.read(turn);
        while matches!(self.phase, Phase::Authenticating(_) | Phase::Proven(_)) {
            let authority = self.config.db.role_authority();
            if let Err(after) = authority.step(|| self.authenticate(turn)) {
                return Some(after);
            }
            if matches!(self.phase, Phase::Authenticating(_)) {
                return None;
            }
            self.read(turn);
        }
        None
    }

    /// Authenticate the Hello waiting, and bind it once its role is proven.
    fn authenticate(&mut self, turn: &Turn<'_>) {
        if let Phase::Proven(p) = &self.phase {
            let (hello, proven) = (**p).clone();
            return self.settle(&hello, turn.origin, proven);
        }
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
                        self.ctl.push(0, Kind::AuthChallenge, body);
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
    fn settle(&mut self, hello: &Hello, origin: &Origin, proven: Proven) {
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
                self.ctl.push(0, Kind::Ready, body);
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
            let Hello {
                proto_min: min,
                proto_max: max,
                ..
            } = hello;
            let older = if *max < PROTO { "client" } else { "server" };
            let versions = format!(
                "{PROTO}..{PROTO}, and the client offers {min}..{max}: upgrade the {older}"
            );
            return Err((Refusal::UnsupportedProtocol, versions));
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
                    version: Some((
                        b.version.number,
                        adtb::key::hex_digits(&b.version.hash).to_string(),
                    )),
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
            waiting: VecDeque::new(),
            highest: 0,
            turn: 0,
            failed: None,
        };
        Ok((ready, session))
    }

    /// Take each stream's results, stop the streams idle past the limit or stopped by shutdown,
    /// and queue the final message of each stream that has settled.
    fn pump(&mut self, turn: &Turn<'_>) {
        let untaken = self.untaken(turn);
        let Phase::Serving(s) = &mut self.phase else {
            return;
        };
        let mut settled = Vec::new();
        for (&id, st) in &mut s.streams {
            if turn.draining {
                st.stop(Stop::Shutdown);
            }
            st.pump(turn.waker, turn.sent);
            let idle = st.idle_at(turn.now, turn.sent, untaken);
            if idle.is_some_and(|at| at <= turn.now) {
                st.stop(Stop::Idle);
                st.pump(turn.waker, turn.sent);
            }
            if let Some(last) = st.last() {
                settled.push((id, last));
            }
        }
        for (id, (kind, body)) in settled {
            s.streams.remove(&id);
            self.ctl.push(id, kind, body);
        }
    }

    /// Returns since when the client has taken none of the bytes appended for it, `None` when it
    /// has taken them all.
    fn untaken(&mut self, turn: &Turn<'_>) -> Option<Instant> {
        if self.appended == turn.sent {
            self.untaken = None;
        } else if self.untaken.is_none() || self.taken < turn.sent {
            self.untaken = Some(turn.now);
        }
        self.taken = turn.sent;
        self.untaken
    }

    /// Returns when it next needs a turn for a stream's idle limit.
    fn idle_at(&mut self, turn: &Turn<'_>) -> Option<Instant> {
        let untaken = self.untaken(turn);
        let Phase::Serving(s) = &mut self.phase else {
            return None;
        };
        (s.streams.values_mut())
            .filter_map(|st| st.idle_at(turn.now, turn.sent, untaken))
            .min()
    }

    /// Frame what is queued into `out` while it has room: the messages of no stream's call
    /// whole, then one frame of each stream with a message in turn.
    fn write(&mut self, out: &mut Vec<u8>, bound: usize) {
        let max = match &self.phase {
            Phase::Serving(s) => s.max_frame.min(FAIR_CHUNK),
            _ => HANDSHAKE_FRAME,
        };
        while let Some((id, msg)) = self.ctl.front() {
            if frame(out, bound, &mut self.appended, *id, msg, max).is_none() {
                return;
            }
            if msg.at == msg.body.len() {
                self.ctl.pop();
            }
        }
        let Phase::Serving(s) = &mut self.phase else {
            return;
        };
        loop {
            let (before, after): (Vec<u32>, Vec<u32>) =
                s.streams.keys().partition(|&&id| id < s.turn);
            let mut any = false;
            for id in after.into_iter().chain(before) {
                let st = s
                    .streams
                    .get_mut(&id)
                    .expect("the id was listed from the map");
                match st.frame_data(id, out, bound, &mut self.appended, max) {
                    None => continue,
                    Some(true) => {}
                    Some(false) => {
                        s.turn = id;
                        return;
                    }
                }
                s.turn = id.wrapping_add(1);
                any = true;
            }
            if !any {
                return;
            }
        }
    }
}

impl<R: Runtime> Service for Wire<R> {
    fn serve(&mut self, turn: &mut Turn<'_>) -> Served {
        let after = self.handshake(turn).or_else(|| self.open(turn));
        let again = after.map(|d| turn.now + d);
        self.pump(turn);
        self.write(turn.out, turn.bound);
        let wake_at = self.idle_at(turn).into_iter().chain(again).min();
        let (own, results) = self.held();
        if own > self.config.most_held() {
            turn.out.clear();
            self.ctl = Replies::default();
            self.phase = Phase::Ended;
        }
        let (open, failed) = match &self.phase {
            Phase::Serving(s) => {
                let open = !s.streams.is_empty() || !s.waiting.is_empty();
                (open, s.failed.is_some())
            }
            _ => (after.is_some(), false),
        };
        let done = self.ctl.held() == 0
            && (matches!(self.phase, Phase::Ended) || !open && (turn.draining || failed));
        Served {
            settled: self.settled,
            done,
            wake_at,
            replies: self.ctl.held(),
            held: own + results,
        }
    }

    fn fatal(&mut self, failure: &FatalIo) {
        let e = Error::stopped(failure);
        let Phase::Serving(s) = &mut self.phase else {
            self.phase = Phase::Ended;
            return;
        };
        if let Some(id) = self.opening.take() {
            self.ctl.error(id, &e);
        }
        for st in s.streams.values_mut() {
            st.stop(Stop::Failed(Box::new(e.clone())));
        }
        s.failed = Some(e);
    }
}

/// Append the next frame of `msg` on stream `id`, at most `max` bytes of body, when `out` has
/// room for it within `bound`. Returns the bytes of body it holds, `None` without room.
fn frame(
    out: &mut Vec<u8>,
    bound: usize,
    appended: &mut u64,
    id: u32,
    msg: &mut Msg,
    max: u32,
) -> Option<usize> {
    let left = msg.body.len() - msg.at;
    let len = left.min(max as usize);
    if out.len() + 12 + len > bound {
        return None;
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
    Some(len)
}

/// Returns the stream of the request `m`, its task submitted and blocked on credit for at most
/// `limit`, or the error to answer it with.
fn open_stream<R: Runtime>(
    s: &Session<R>,
    r: &Request,
    limit: Duration,
) -> Result<Stream<R>, Error> {
    match r {
        Request::Call(call) => {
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
        Request::CallText(text) => {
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
        Request::Begin(begin) => {
            let opts = begin_options(begin)?;
            let task = match &s.binding {
                Some(b) => b.begin(&opts)?,
                None => s.role.begin(&opts)?,
            };
            Ok(Stream::new(task, false, CONTROL_CREDIT, limit))
        }
        Request::Commit(commit) => {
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
        Request::Rollback(id) => {
            let task = match &s.binding {
                Some(b) => b.rollback(txn(*id)?)?,
                None => s.role.rollback(txn(*id)?)?,
            };
            Ok(Stream::new(task, false, CONTROL_CREDIT, limit))
        }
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
        limit: o.limit.map(limit).transpose()?,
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
        limit: b.limit.map(limit).transpose()?,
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

/// Returns the statement limit `n` microseconds state, one past the longest as the longest, which
/// no statement reaches, or the error to answer one below 0 with.
fn limit(n: i64) -> Result<Duration, Error> {
    let limit = Length::of(n.min(Length::MOST.micros())).ok_or_else(|| {
        rejected(RejectReason::Invalid {
            detail: format!("the option `limit` is {n} microseconds, below 0"),
        })
    })?;
    Ok(limit.into())
}

fn instant(at: i64) -> SystemTime {
    let from_epoch = Duration::from_micros(at.unsigned_abs());
    if at >= 0 {
        SystemTime::UNIX_EPOCH + from_epoch
    } else {
        SystemTime::UNIX_EPOCH - from_epoch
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
        history: p.history,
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
            | RejectReason::HistoryForgotten { .. }
            | RejectReason::WrongVersion { .. }
            | RejectReason::ReadOnlyReplica { .. }
            | RejectReason::RequestExpired
            | RejectReason::RequestReused
            | RejectReason::RequestCommitted { .. }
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
