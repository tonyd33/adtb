//! One connected socket of a client: its sends, and the frames it receives within a wait.

use std::collections::{BTreeMap, VecDeque};
use std::io::{Read, Write};
use std::time::Duration;

use adtb_sys::runtime::{
    Addr, AlignedBuf, Completion, Done, Instant, Io, IoError, Op, Runtime, SocketId, Ticket,
};
use adtb_wire::wire::{
    Chunks, Decoder, Direction, Frame, HANDSHAKE_FRAME, Kind, Message, MessageLimits, Ready,
    Reassembler, StreamId,
};
use rustls::ClientConnection;

use crate::error::Error;
use crate::streams::Streams;
use crate::tls::{self, Tls};

/// The bytes one `Recv` asks for.
const RECV: usize = 16 << 10;

pub(crate) struct Socket<R: Runtime> {
    rt: R,
    io: R::Io,
    socket: SocketId,
    /// Timers it stopped waiting for, whose completions it skips.
    stale: Vec<Ticket>,
    decoder: Decoder,
    /// The largest frame body it sends.
    max_frame: u32,
    ended: bool,
    /// Whether it released the socket.
    closed: bool,
    /// Why the connection ended: an Error on stream 0, or a message that breaks the protocol.
    failed: Option<Error>,
    messages: Reassembler,
    /// What it takes of the server next.
    pub(crate) streams: Streams,
    /// Messages received and not yet taken, in order.
    inbox: VecDeque<Message>,
    /// How long it waits for the server's next bytes.
    wait: Duration,
    /// The TLS session its bytes pass through, none without TLS.
    tls: Option<Box<ClientConnection>>,
    /// The bytes received after TLS, those before `decoded` decoded.
    plain: Vec<u8>,
    decoded: usize,
}

impl<R: Runtime> Socket<R> {
    /// Returns a socket connected to `addr`, through a completed TLS handshake when `tls` is
    /// given, that takes frames of at most `accepted` bytes from Ready on, begins a SCRAM exchange
    /// when `scram`, and waits at most `wait` for the server's next bytes.
    pub(crate) fn connect(
        rt: &R,
        addr: &Addr,
        accepted: u32,
        scram: bool,
        wait: Duration,
        tls: Option<&Tls>,
    ) -> Result<Socket<R>, Error> {
        let mut io = rt.io();
        let t = io.submit(Op::Connect { addr: addr.clone() });
        let c = loop {
            if let Some(c) = io.poll() {
                break c;
            }
            rt.park();
        };
        assert_eq!(t, c.ticket, "a fresh queue completes only its Connect");
        let socket = match c.result {
            Ok(Done::Connected { socket }) => socket,
            Ok(other) => panic!("a Connect completes as Connected, not {other:?}"),
            Err(e) => return Err(Error::Io(e)),
        };
        let session = tls.map(Tls::connection).transpose().map_err(Error::Tls)?;
        let mut s = Socket {
            rt: rt.clone(),
            io,
            socket,
            stale: Vec::new(),
            decoder: Decoder::greeted(accepted),
            max_frame: HANDSHAKE_FRAME,
            ended: false,
            closed: false,
            failed: None,
            messages: Reassembler::new(MessageLimits {
                message_bytes: 1 << 26,
                buffered_bytes: 1 << 26,
                partial_streams: 1 << 10,
            }),
            streams: Streams::new(scram),
            inbox: VecDeque::new(),
            wait,
            tls: session.map(Box::new),
            plain: Vec::new(),
            decoded: 0,
        };
        if s.tls.is_some()
            && let Err(e) = s.handshake()
        {
            // The handshake's failure is the answer; the socket is released either way.
            let _closed = s.close();
            return Err(e);
        }
        Ok(s)
    }

    /// Run the TLS handshake to its end.
    fn handshake(&mut self) -> Result<(), Error> {
        let by = self.rt.now() + self.wait;
        loop {
            self.flush()?;
            if self.tls.as_ref().is_none_or(|c| !c.is_handshaking()) {
                return Ok(());
            }
            self.pull(by)?;
        }
    }

    /// Returns the `tls-server-end-point` binding data of its TLS session, empty without one.
    ///
    /// Errors: `Unbindable` when the server's certificate is missing or its binding data cannot
    /// be derived.
    pub(crate) fn binding(&self) -> Result<Vec<u8>, Error> {
        let Some(c) = &self.tls else {
            return Ok(Vec::new());
        };
        let leaf = c.peer_certificates().and_then(|chain| chain.first());
        leaf.and_then(|c| adtb_wire::cert::end_point(c))
            .ok_or(Error::Unbindable)
    }

    /// Send the records its TLS session has to send.
    fn flush(&mut self) -> Result<(), Error> {
        let mut raw = Vec::new();
        if let Some(c) = &mut self.tls {
            while c.wants_write() {
                c.write_tls(&mut raw)
                    .map_err(|e| Error::Tls(e.to_string()))?;
            }
        }
        self.put(&raw)
    }

    /// Send frames within the largest frame `ready` admits from now on.
    pub(crate) fn ready(&mut self, ready: &Ready) {
        self.max_frame = ready.max_frame;
    }

    /// Returns the completion of the first of `tickets` to complete.
    fn wait(&mut self, tickets: &[Ticket]) -> Result<Completion, Error> {
        loop {
            while let Some(c) = self.io.poll() {
                if let Some(i) = self.stale.iter().position(|t| *t == c.ticket) {
                    self.stale.swap_remove(i);
                    continue;
                }
                assert!(
                    tickets.contains(&c.ticket),
                    "a client's queue completes only the ops it waits on"
                );
                return Ok(c);
            }
            self.rt.park();
        }
    }

    pub(crate) fn send(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let Some(c) = &mut self.tls else {
            return self.put(bytes);
        };
        c.writer()
            .write_all(bytes)
            .map_err(|e| Error::Tls(e.to_string()))?;
        self.flush()
    }

    /// Send `bytes` on the socket as they are.
    fn put(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if self.closed && !bytes.is_empty() {
            return Err(Error::Unwritten(IoError::Reset));
        }
        let mut at = 0;
        while at < bytes.len() {
            let t = self.io.submit(Op::Send {
                socket: self.socket,
                buf: AlignedBuf::from_slice(&bytes[at..]),
                bytes: 0..bytes.len() - at,
            });
            match self.wait(&[t])?.result {
                Ok(Done::Sent(n)) => at += n,
                Ok(other) => panic!("a Send completes as Sent, not {other:?}"),
                Err(e) if at == 0 => return Err(Error::Unwritten(e)),
                Err(e) => return Err(Error::Io(e)),
            }
        }
        Ok(())
    }

    /// Returns the frames of message `body` of `kind` on `stream`, headers and bodies.
    pub(crate) fn framed(&self, stream: u32, kind: Kind, body: &[u8]) -> Vec<u8> {
        let chunks = Chunks::new(
            StreamId(stream),
            kind,
            body,
            Direction::Client,
            self.max_frame,
        )
        .expect("a client message is of a kind a client sends on its stream");
        let mut out = Vec::new();
        for f in chunks {
            let head = (f.header.encode(Direction::Client, self.max_frame))
                .expect("a frame within the client's bound encodes");
            out.extend_from_slice(&head);
            out.extend_from_slice(&f.body);
        }
        out
    }

    /// Returns the next frame of the bytes received, none until more arrive.
    ///
    /// Errors: `Malformed` for bytes that are no frame.
    fn frame(&mut self) -> Result<Option<Frame>, Error> {
        let mut input = &self.plain[self.decoded..];
        let f = self.decoder.next(&mut input)?;
        self.decoded = self.plain.len() - input.len();
        if f.is_none() {
            self.plain.clear();
            self.decoded = 0;
        }
        Ok(f)
    }

    /// Receive once, waiting until `by` at most, into its undecoded bytes.
    fn pull(&mut self, by: Instant) -> Result<(), Error> {
        if self.ended {
            return Err(Error::Closed);
        }
        if self.rt.now() >= by {
            return Err(Error::TimedOut);
        }
        let recv = self.io.submit(Op::Recv {
            socket: self.socket,
            buf: AlignedBuf::zeroed(RECV),
        });
        let timer = self.io.submit(Op::Timer { at: by });
        let mut c = self.wait(&[recv, timer])?;
        if c.ticket == timer {
            let cancel = self.io.submit(Op::Cancel { target: recv });
            let first = self.wait(&[recv, cancel])?;
            let second = self.wait(&[recv, cancel])?;
            c = if first.ticket == recv { first } else { second };
        } else {
            self.stale.push(timer);
        }
        match c.result {
            Err(IoError::Canceled) => Ok(()),
            Ok(Done::Received(0)) => {
                self.ended = true;
                Ok(())
            }
            Err(e) => {
                self.ended = true;
                Err(Error::Io(e))
            }
            Ok(Done::Received(n)) => {
                let buf = c.buf.expect("a Recv returns its buffer");
                self.take(&buf[..n])
            }
            Ok(other) => panic!("a Recv completes as Received, not {other:?}"),
        }
    }

    /// Take the received bytes `bytes`, through its TLS session when it has one.
    fn take(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        let Some(c) = &mut self.tls else {
            self.plain.extend_from_slice(bytes);
            return Ok(());
        };
        let failed = |e: std::io::Error| Error::Tls(e.to_string());
        let mut chunk = [0; 4096];
        while !bytes.is_empty() && !self.ended {
            c.read_tls(&mut bytes).map_err(failed)?;
            c.process_new_packets()
                .map_err(|e| Error::Tls(tls::failure(&e)))?;
            loop {
                match c.reader().read(&mut chunk) {
                    Ok(0) => {
                        self.ended = true;
                        break;
                    }
                    Ok(n) => self.plain.extend_from_slice(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => return Err(failed(e)),
                }
            }
        }
        self.flush()
    }

    /// Returns the next message on `stream`, receiving while none is in the inbox.
    ///
    /// Errors: those of receiving. `Ended`, `Malformed` and `Unexpected` close the connection, and
    /// each is what every stream fails with once the messages received before it are taken.
    pub(crate) fn next(&mut self, stream: u32) -> Result<Message, Error> {
        loop {
            let at = self.inbox.iter().position(|m| m.stream.0 == stream);
            if let Some(i) = at {
                return Ok(self.inbox.remove(i).expect("the position is in the inbox"));
            }
            if let Some(e) = &self.failed {
                return Err(e.clone());
            }
            match self.receive() {
                Err(e @ (Error::Ended(_) | Error::Malformed(_) | Error::Unexpected { .. })) => {
                    self.failed = Some(e);
                    // The failure is the answer; the socket is released either way.
                    let _closed = self.release();
                }
                received => received?,
            }
        }
    }

    /// Receive until at least one frame has come, granting each data frame's bytes back as
    /// credit.
    ///
    /// Errors: those of [`arrived`](Socket::arrived) and of sending.
    fn receive(&mut self) -> Result<(), Error> {
        for (stream, bytes) in self.arrived()? {
            let increment = u32::try_from(bytes).unwrap_or(u32::MAX);
            let bytes = self.framed(stream, Kind::Credit, &increment.to_le_bytes());
            self.send(&bytes)?;
        }
        Ok(())
    }

    /// Receive until at least one frame has come. Returns the bytes of the data frames that came,
    /// by stream.
    ///
    /// Errors: `TimedOut` when none came within the wait, `Closed` once the server has closed,
    /// `Io` when the connection fails, `Tls` when its TLS session fails, `Malformed` for bytes
    /// that are no frame or join to no message, and those of [`Streams::takes`] and
    /// [`Streams::admit`].
    fn arrived(&mut self) -> Result<BTreeMap<u32, u64>, Error> {
        let by = self.rt.now() + self.wait;
        let mut first = self.frame()?;
        while first.is_none() {
            self.pull(by)?;
            first = self.frame()?;
        }
        let mut owed: BTreeMap<u32, u64> = BTreeMap::new();
        while let Some(f) = first.take().map_or_else(|| self.frame(), |f| Ok(Some(f)))? {
            self.streams.takes(f.header.stream.0, f.header.kind)?;
            let data = matches!(
                f.header.kind,
                Kind::ResultType | Kind::Rows | Kind::ArrowSchema | Kind::ArrowBatch
            );
            if data {
                *owed.entry(f.header.stream.0).or_default() += u64::from(f.header.length);
            }
            let Some(m) = self.messages.push(f)? else {
                continue;
            };
            if self.streams.admit(&m)? {
                self.inbox.push_back(m);
            }
        }
        Ok(owed)
    }

    /// Receive and drop what arrives until the server ends the connection.
    ///
    /// Errors: those of [`arrived`](Socket::arrived) but `Closed` and `Ended`.
    pub(crate) fn drain(&mut self) -> Result<(), Error> {
        loop {
            match self.arrived() {
                Ok(_) => self.inbox.clear(),
                Err(Error::Closed | Error::Ended(_)) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    /// Returns why the server ended the connection, once what it sent did.
    pub(crate) fn failed(&self) -> Option<&Error> {
        self.failed.as_ref()
    }

    /// Release the socket. No op of it is in flight between the client's calls.
    pub(crate) fn close(mut self) -> Result<(), Error> {
        self.release()
    }

    /// Release the socket unless it is released, after which nothing is sent or received.
    fn release(&mut self) -> Result<(), Error> {
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        self.ended = true;
        let t = self.io.submit(Op::CloseSocket {
            socket: self.socket,
        });
        match self.wait(&[t])?.result {
            Ok(_) => Ok(()),
            Err(e) => Err(Error::Io(e)),
        }
    }
}
