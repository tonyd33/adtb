//! A client of the wire protocol over the runtime's socket ops: TLS, the handshake with peer,
//! certificate or SCRAM authentication and binding, calls, text calls, interactive transactions,
//! writes carrying request numbers, Credit, Cancel, Ping and Goodbye, on the real runtime and on
//! the simulator alike.
#![forbid(unsafe_code)]

#[cfg(test)]
extern crate adtb_heap_cap as _;

mod error;
pub mod prelude;
mod request;
mod socket;
mod streams;
mod tls;

use std::time::Duration;

use adtb_sys::runtime::{Addr, Runtime};
use adtb_wire::scram::{self, NONCE};
use adtb_wire::wire::{
    self, Begin, Bind, Call, CallOptions, CallText, Commit, End, Format, HANDSHAKE_FRAME, Hello,
    Kind, LEAST_CREDIT, Limits, PREFACE, Param, Ready, Refusal, Refused, ResultType, Type, Value,
    Writer, read_nonce, read_opened,
};

pub use error::{Class, Error, Failure};
pub use request::{Numbers, Request};
pub use tls::{Auth, Password, Tls};

use socket::Socket;
use streams::PROTO;

/// How a client connects and what each of its requests asks for.
#[derive(Clone, Debug)]
pub struct Options {
    pub role: String,
    pub auth: Auth,
    /// The TLS a TCP connection begins with.
    pub tls: Option<Tls>,
    pub binding: Option<Bind>,
    /// The database served; empty for the listener's default.
    pub database: String,
    /// The client id its Hello states, all zeros for none: a request number needs one.
    pub client_id: [u8; 16],
    pub client_name: String,
    /// The largest frame body it accepts, at least 16384.
    pub max_frame: u32,
    /// The result credit each request grants first, at least 16384. The client grants each
    /// data frame's bytes back as it arrives.
    pub credit: u64,
    /// How long it waits for the server's next bytes.
    pub wait: Duration,
}

impl Options {
    /// Returns the options of a connection of `role` by peer authentication, bound to
    /// `binding`.
    pub fn peer(role: &str, binding: Option<Bind>) -> Options {
        Options {
            role: role.to_owned(),
            auth: Auth::Peer,
            tls: None,
            binding,
            database: String::new(),
            client_id: [0; 16],
            client_name: "adtb-client".to_owned(),
            max_frame: 1 << 16,
            credit: LEAST_CREDIT,
            wait: Duration::from_secs(30),
        }
    }
}

/// One result of a reply: a CallText item's ResultType body, none for a Call, and the bodies
/// of its Rows messages.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Results {
    pub result_type: Option<Vec<u8>>,
    pub rows: Vec<Vec<u8>>,
}

impl Results {
    /// Returns the ResultType, none for a Call's result.
    pub fn described(&self) -> Option<Result<ResultType, wire::Error>> {
        let body = self.result_type.as_deref()?;
        let mut r = wire::Reader::new(body, limits(body));
        Some(ResultType::read(&mut r).and_then(|t| r.finish().map(|()| t)))
    }

    /// Returns each element of its Rows messages, read as values of `ty`. The client that received
    /// them read their counts alone, so elements that do not read leave its connection open.
    ///
    /// Errors: those of decoding a value, `TrailingBytes`, and `Limit` for a count more than one
    /// past the bytes of its message, which a set, holding at most one element of no bytes, never
    /// states.
    pub fn elements(&self, ty: &Type) -> Result<Vec<Value>, wire::Error> {
        let mut out = Vec::new();
        for body in &self.rows {
            let mut r = wire::Reader::new(body, limits(body));
            out.extend(r.list(|r| wire::decode(ty, r))?);
            r.finish()?;
        }
        Ok(out)
    }
}

fn limits(body: &[u8]) -> Limits {
    Limits {
        bytes: body.len(),
        items: body.len().saturating_add(1),
    }
}

/// The reply to a request that ended with End.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
    pub results: Vec<Results>,
    pub end: End,
}

/// What an interactive transaction run by [`Client::transact`] returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Committed<T> {
    pub value: T,
    /// The End of its Commit.
    pub end: End,
    /// The transactions it began, 1 when not run again.
    pub attempts: u32,
}

/// A connection after Ready.
pub struct Client<R: Runtime> {
    rt: R,
    socket: Socket<R>,
    ready: Ready,
    /// The id of the last stream it opened.
    last: u32,
    credit: u64,
}

impl<R: Runtime> std::fmt::Debug for Client<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Client")
            .field("ready", &self.ready)
            .field("last", &self.last)
            .finish_non_exhaustive()
    }
}

impl<R: Runtime> Client<R> {
    /// Connect to `addr`, send the preface and Hello, and wait for Ready.
    ///
    /// Errors: `Plaintext` for SCRAM over TCP without TLS, before any connect; `Io` when the
    /// connect fails; `Unbindable` for SCRAM with channel binding to a certificate whose binding
    /// data cannot be derived, before Hello; `Handshake` with the server's refusal; and those of
    /// a reply.
    pub fn connect(rt: &R, addr: &Addr, opts: &Options) -> Result<Client<R>, Error> {
        let password = opts.auth.password();
        if password.is_some() && matches!(addr, Addr::Tcp(_)) && opts.tls.is_none() {
            return Err(Error::Plaintext);
        }
        let scram = password.map(|p| {
            let mut nonce = [0; NONCE];
            rt.fill(&mut nonce);
            (scram::Client::first(&nonce, opts.auth.binds()), p)
        });
        let max_frame = opts.max_frame.max(HANDSHAKE_FRAME);
        let mut socket = Socket::connect(
            rt,
            addr,
            max_frame,
            scram.is_some(),
            opts.wait,
            opts.tls.as_ref(),
        )?;
        let channel = if opts.auth.binds() {
            socket.binding()
        } else {
            Ok(Vec::new())
        };
        let channel = match channel {
            Ok(channel) => channel,
            Err(e) => {
                // The refusal is the answer; the socket is released either way.
                let _closed = socket.close();
                return Err(e);
            }
        };
        let hello = Hello {
            proto_min: PROTO,
            proto_max: PROTO,
            features: Vec::new(),
            codecs: Vec::new(),
            max_frame,
            client_id: opts.client_id,
            client_name: opts.client_name.clone(),
            database: opts.database.clone(),
            binding: opts.binding.clone(),
            mechanism: opts.auth.name().to_owned(),
            role: opts.role.clone(),
            initial: scram
                .as_ref()
                .map(|((_, first), _)| first.clone())
                .unwrap_or_default(),
            edition: None,
        };
        let mut exchange = scram.map(|((c, _), p)| (c, p));
        let mut handshake = || -> Result<Ready, Error> {
            let mut bytes = PREFACE.to_vec();
            let hello = hello.write().map_err(Error::Unencoded)?;
            bytes.extend(socket.framed(0, Kind::Hello, &hello));
            socket.send(&bytes)?;
            loop {
                let m = socket.next(0)?;
                match (m.kind, &mut exchange) {
                    (Kind::AuthChallenge, Some((c, password))) => {
                        let challenge = wire::read_auth(&m.body)?;
                        let last = c.last(password, &challenge, &channel);
                        let body = wire::auth_body(&last.map_err(Error::Scram)?);
                        let bytes = socket.framed(0, Kind::AuthResponse, &body);
                        socket.send(&bytes)?;
                        socket.streams.answered();
                    }
                    (Kind::Ready, _) => {
                        let ready = Ready::read(&m.body)?;
                        if let Some((c, _)) = &exchange {
                            c.verify(&ready.last).map_err(Error::Scram)?;
                        }
                        return Ok(ready);
                    }
                    (Kind::Error, _) => {
                        let mut refused = Refused::read(&m.body)?;
                        // A server of protocol 1.0 names no version but its own.
                        if refused.reason == Refusal::UnsupportedProtocol
                            && !refused.message.contains("the client offers")
                        {
                            let own =
                                format!(", and this client speaks {PROTO}: upgrade the server");
                            refused.message += &own;
                        }
                        return Err(Error::Handshake(refused));
                    }
                    (kind, _) => return Err(Error::Unexpected { stream: 0, kind }),
                }
            }
        };
        let ready = match handshake() {
            Ok(r) => r,
            Err(e) => {
                // The handshake's failure is the answer; the socket is released either way.
                let _closed = socket.close();
                return Err(e);
            }
        };
        socket.ready(&ready);
        Ok(Client {
            rt: rt.clone(),
            socket,
            ready,
            last: 0,
            credit: opts.credit.max(LEAST_CREDIT),
        })
    }

    pub fn ready(&self) -> &Ready {
        &self.ready
    }

    /// Open a stream with request `body` of `kind`. Returns the stream's id.
    pub fn request(&mut self, kind: Kind, body: &[u8]) -> Result<u32, Error> {
        self.open(kind, body, false)
    }

    /// Open a stream with request `body` of `kind`, with Cancel on it in the same write when
    /// `cancel`. Returns the stream's id.
    fn open(&mut self, kind: Kind, body: &[u8], cancel: bool) -> Result<u32, Error> {
        self.last += 1;
        let mut bytes = self.socket.framed(self.last, kind, body);
        if cancel {
            bytes.extend(self.socket.framed(self.last, Kind::Cancel, &[]));
        }
        self.socket.streams.opened(self.last, kind);
        self.socket.send(&bytes)?;
        Ok(self.last)
    }

    /// Send Call of `ordinal` with `args`, each argument's encoding concatenated. Returns the
    /// stream's id.
    pub fn send_call(
        &mut self,
        ordinal: u64,
        args: Vec<u8>,
        options: CallOptions,
    ) -> Result<u32, Error> {
        let body = self.call_body(ordinal, args, options)?;
        self.open(Kind::Call, &body, false)
    }

    /// Send Call as [`send_call`](Client::send_call) does, and Cancel on its stream in the same
    /// write. Returns the stream's id.
    pub fn send_call_cancelled(
        &mut self,
        ordinal: u64,
        args: Vec<u8>,
        options: CallOptions,
    ) -> Result<u32, Error> {
        let body = self.call_body(ordinal, args, options)?;
        self.open(Kind::Call, &body, true)
    }

    fn call_body(
        &self,
        ordinal: u64,
        args: Vec<u8>,
        options: CallOptions,
    ) -> Result<Vec<u8>, Error> {
        let call = Call {
            ordinal,
            format: Format::Rows,
            credit: self.credit,
            args,
            options,
        };
        call.write().map_err(Error::Unencoded)
    }

    /// Send CallText of `text` with `params`. Returns the stream's id.
    pub fn send_text(
        &mut self,
        text: &str,
        params: Vec<Param>,
        options: CallOptions,
    ) -> Result<u32, Error> {
        let body = self.text_body(text, params, options)?;
        self.open(Kind::CallText, &body, false)
    }

    /// Send CallText as [`send_text`](Client::send_text) does, and Cancel on its stream in the
    /// same write. Returns the stream's id.
    pub fn send_text_cancelled(
        &mut self,
        text: &str,
        params: Vec<Param>,
        options: CallOptions,
    ) -> Result<u32, Error> {
        let body = self.text_body(text, params, options)?;
        self.open(Kind::CallText, &body, true)
    }

    fn text_body(
        &self,
        text: &str,
        params: Vec<Param>,
        options: CallOptions,
    ) -> Result<Vec<u8>, Error> {
        let call = CallText {
            text: text.to_owned(),
            format: Format::Rows,
            credit: self.credit,
            params,
            options,
        };
        call.write().map_err(Error::Unencoded)
    }

    /// Returns Call of `ordinal` with `args` under the next number of `numbers`, granting this
    /// client's credit.
    pub fn call_request(
        &self,
        numbers: &mut Numbers,
        ordinal: u64,
        args: Vec<u8>,
        options: CallOptions,
    ) -> Result<Request, Error> {
        Request::drawn(numbers, Kind::Call, |n| {
            let options = CallOptions {
                request: Some(n),
                ..options
            };
            self.call_body(ordinal, args, options)
        })
    }

    /// Returns CallText of `text` with `params` under the next number of `numbers`, granting this
    /// client's credit.
    pub fn text_request(
        &self,
        numbers: &mut Numbers,
        text: &str,
        params: Vec<Param>,
        options: CallOptions,
    ) -> Result<Request, Error> {
        Request::drawn(numbers, Kind::CallText, |n| {
            let options = CallOptions {
                request: Some(n),
                ..options
            };
            self.text_body(text, params, options)
        })
    }

    /// Send `request` and wait for its reply. Send it again, on a new connection of the same
    /// client id when this one is lost, while its failure [is
    /// unsettled](Error::is_unsettled).
    pub fn send(&mut self, request: &Request) -> Result<Reply, Error> {
        let stream = self.request(request.kind(), request.body())?;
        self.reply(stream)
    }

    /// Call `ordinal` of the bound bundle with `args` and wait for the reply.
    pub fn call(
        &mut self,
        ordinal: u64,
        args: Vec<u8>,
        options: CallOptions,
    ) -> Result<Reply, Error> {
        let stream = self.send_call(ordinal, args, options)?;
        self.reply(stream)
    }

    /// Run `text` with `params` and wait for the reply.
    pub fn call_text(
        &mut self,
        text: &str,
        params: Vec<Param>,
        options: CallOptions,
    ) -> Result<Reply, Error> {
        let stream = self.send_text(text, params, options)?;
        self.reply(stream)
    }

    /// Begin an interactive transaction. Returns its id.
    pub fn begin(&mut self, begin: &Begin) -> Result<u64, Error> {
        let stream = self.request(Kind::Begin, &begin.write())?;
        let m = self.socket.next(stream)?;
        match m.kind {
            Kind::TxnOpened => Ok(read_opened(&m.body)?),
            Kind::Error => Err(Error::Server(Failure::read(&m.body)?)),
            kind => Err(Error::Unexpected { stream, kind }),
        }
    }

    /// Commit a transaction. Returns the End carrying its commit position.
    pub fn commit(&mut self, commit: &Commit) -> Result<End, Error> {
        let stream = self.request(Kind::Commit, &commit.write())?;
        Ok(self.reply(stream)?.end)
    }

    /// Roll back transaction `txn`.
    pub fn rollback(&mut self, txn: u64) -> Result<End, Error> {
        let mut w = Writer::new();
        w.u64(txn);
        let stream = self.request(Kind::Rollback, &w.into_bytes())?;
        Ok(self.reply(stream)?.end)
    }

    /// Run `f` in a new interactive transaction and commit it, running it again in a fresh
    /// transaction while a call of it or its Commit fails with `Retry { Serialization }`, at
    /// most `attempts` times in all. A failure of `f` that ends no transaction rolls it back.
    /// With `numbers`, each Commit carries the next of them, and a Commit whose failure [is
    /// unsettled](Error::is_unsettled) is not run again but returned as `Unsettled`. After any
    /// other failure of `f` or of a numbered Commit nothing was committed.
    ///
    /// Preconditions: `f` has no effect outside the database.
    pub fn transact<T>(
        &mut self,
        begin: &Begin,
        attempts: u32,
        mut numbers: Option<&mut Numbers>,
        mut f: impl FnMut(&mut Client<R>, u64) -> Result<T, Error>,
    ) -> Result<Committed<T>, Error> {
        let mut attempt = 1;
        loop {
            let txn = self.begin(begin)?;
            let value = match f(self, txn) {
                Ok(value) => value,
                Err(Error::Server(e)) if e.is_serialization() && attempt < attempts => {
                    attempt += 1;
                    continue;
                }
                Err(e @ Error::Server(_)) => {
                    return Err(match self.rollback(txn) {
                        Ok(_) | Err(Error::Server(_)) => e,
                        Err(lost) => lost,
                    });
                }
                Err(e) => return Err(e),
            };
            let request = (numbers.as_deref_mut()).map(|n| Request::commit(n, txn, None));
            let ended = match &request {
                Some(r) => self.send(r).map(|reply| reply.end),
                None => self.commit(&Commit {
                    txn,
                    request: None,
                    durability: None,
                }),
            };
            match ended {
                Ok(end) => {
                    return Ok(Committed {
                        value,
                        end,
                        attempts: attempt,
                    });
                }
                Err(Error::Server(e)) if e.is_serialization() && attempt < attempts => {
                    attempt += 1;
                }
                Err(cause) => {
                    return Err(match request {
                        Some(request) if cause.is_unsettled() => Error::Unsettled {
                            request: Box::new(request),
                            cause: Box::new(cause),
                        },
                        _ => cause,
                    });
                }
            }
        }
    }

    /// Send Cancel on `stream`.
    pub fn cancel(&mut self, stream: u32) -> Result<(), Error> {
        let bytes = self.socket.framed(stream, Kind::Cancel, &[]);
        self.socket.send(&bytes)
    }

    /// Wait for the reply on `stream`: its results, then End.
    ///
    /// Errors: `Server` when the stream ends in Error, its partial results discarded, `Ended` when
    /// the connection does, and those of receiving.
    pub fn reply(&mut self, stream: u32) -> Result<Reply, Error> {
        let mut results: Vec<Results> = Vec::new();
        loop {
            let m = self.socket.next(stream)?;
            match m.kind {
                Kind::ResultType => results.push(Results {
                    result_type: Some(m.body),
                    rows: Vec::new(),
                }),
                Kind::Rows => match results.last_mut() {
                    Some(r) => r.rows.push(m.body),
                    None => results.push(Results {
                        result_type: None,
                        rows: vec![m.body],
                    }),
                },
                Kind::End => {
                    return Ok(Reply {
                        results,
                        end: End::read(&m.body)?,
                    });
                }
                Kind::Error => return Err(Error::Server(Failure::read(&m.body)?)),
                kind => return Err(Error::Unexpected { stream, kind }),
            }
        }
    }

    /// Send Ping and wait for its Pong.
    pub fn ping(&mut self) -> Result<(), Error> {
        let nonce = self.rt.next_u64();
        let mut w = Writer::new();
        w.u64(nonce);
        let bytes = self.socket.framed(0, Kind::Ping, &w.into_bytes());
        self.socket.streams.pinged(nonce);
        self.socket.send(&bytes)?;
        // The Pong of an earlier Ping, which failed before it came, may come first.
        while read_nonce(&self.socket.next(0)?.body)? != nonce {}
        Ok(())
    }

    /// Returns what the server ended the connection with: an Error on stream 0, or a message that
    /// breaks the protocol, which may have come after the last reply taken.
    pub fn failed(&self) -> Option<&Error> {
        self.socket.failed()
    }

    /// Send Goodbye, wait for the server to end the connection and release the socket.
    ///
    /// Errors: those of receiving but `Ended`, a message that breaks the protocol among them.
    pub fn goodbye(mut self) -> Result<(), Error> {
        let bytes = self.socket.framed(0, Kind::Goodbye, &[]);
        let drained = self.socket.send(&bytes).and_then(|()| self.socket.drain());
        drained.and(self.socket.close())
    }

    /// Release the socket without Goodbye.
    pub fn close(self) -> Result<(), Error> {
        self.socket.close()
    }
}
