//! One connected socket of a client: its sends, and the frames it receives within a wait.

use std::collections::{BTreeMap, VecDeque};
use std::time::Duration;

use adtb_sys::runtime::{
    Addr, AlignedBuf, Completion, Done, Io, IoError, Op, Runtime, SocketId, Ticket,
};
use adtb_wire::wire::{
    Chunks, Decoder, Direction, Frame, HANDSHAKE_FRAME, Kind, Message, MessageLimits, Ready,
    Reassembler, StreamId,
};

use crate::error::Error;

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
    messages: Reassembler,
    /// Messages received and not yet taken, in order.
    inbox: VecDeque<Message>,
    /// How long it waits for the server's next bytes.
    wait: Duration,
}

impl<R: Runtime> Socket<R> {
    /// Returns a socket connected to `addr` that decodes frames of at most `max_frame` bytes and
    /// waits at most `wait` for the server's next bytes.
    pub(crate) fn connect(
        rt: &R,
        addr: &Addr,
        max_frame: u32,
        wait: Duration,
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
        Ok(Socket {
            rt: rt.clone(),
            io,
            socket,
            stale: Vec::new(),
            decoder: Decoder::new(Direction::Server, max_frame),
            max_frame: HANDSHAKE_FRAME,
            ended: false,
            messages: Reassembler::new(MessageLimits {
                message_bytes: 1 << 26,
                buffered_bytes: 1 << 26,
                partial_streams: 1 << 10,
            }),
            inbox: VecDeque::new(),
            wait,
        })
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

    /// Returns the frames that arrive next, waiting at most `d` for one.
    ///
    /// Errors: `TimedOut` when none arrived within `d`, `Closed` once the server has closed,
    /// `Io` when the connection fails, and `Malformed` for bytes that are no frame.
    fn frames(&mut self, d: Duration) -> Result<Vec<Frame>, Error> {
        let by = self.rt.now() + d;
        loop {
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
                Err(IoError::Canceled) => continue,
                Ok(Done::Received(0)) => self.ended = true,
                Err(e) => {
                    self.ended = true;
                    return Err(Error::Io(e));
                }
                Ok(Done::Received(n)) => {
                    let buf = c.buf.expect("a Recv returns its buffer");
                    let mut input = &buf[..n];
                    let mut out = Vec::new();
                    while let Some(f) = self.decoder.next(&mut input)? {
                        out.push(f);
                    }
                    if !out.is_empty() {
                        return Ok(out);
                    }
                }
                Ok(other) => panic!("a Recv completes as Received, not {other:?}"),
            }
        }
    }

    /// Returns the next message on `stream`, receiving while none is in the inbox. An Error on
    /// stream 0 after Ready, which ends the connection, answers every stream.
    pub(crate) fn next(&mut self, stream: u32) -> Result<Message, Error> {
        loop {
            let at = self.inbox.iter().position(|m| {
                m.stream.0 == stream || (m.stream.0 == 0 && m.kind == Kind::Error && stream != 0)
            });
            if let Some(i) = at {
                return Ok(self.inbox.remove(i).expect("the position is in the inbox"));
            }
            self.receive()?;
        }
    }

    /// Receive the frames that arrive next, granting each data frame's bytes back as credit.
    fn receive(&mut self) -> Result<(), Error> {
        let frames = self.frames(self.wait)?;
        let mut owed: BTreeMap<u32, u64> = BTreeMap::new();
        for f in frames {
            let data = matches!(
                f.header.kind,
                Kind::ResultType | Kind::Rows | Kind::ArrowSchema | Kind::ArrowBatch
            );
            if data {
                *owed.entry(f.header.stream.0).or_default() += u64::from(f.header.length);
            }
            if let Some(m) = self.messages.push(f)? {
                self.inbox.push_back(m);
            }
        }
        for (stream, bytes) in owed {
            let increment = u32::try_from(bytes).unwrap_or(u32::MAX);
            let bytes = self.framed(stream, Kind::Credit, &increment.to_le_bytes());
            self.send(&bytes)?;
        }
        Ok(())
    }

    /// Receive and drop what arrives until the server closes the connection.
    pub(crate) fn drain(&mut self) -> Result<(), Error> {
        loop {
            match self.frames(self.wait) {
                Ok(_) => {}
                Err(Error::Closed) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    /// Release the socket. No op of it is in flight between the client's calls.
    pub(crate) fn close(mut self) -> Result<(), Error> {
        let t = self.io.submit(Op::CloseSocket {
            socket: self.socket,
        });
        match self.wait(&[t])?.result {
            Ok(_) => Ok(()),
            Err(e) => Err(Error::Io(e)),
        }
    }
}
