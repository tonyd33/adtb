//! Authenticating a Hello: the mechanisms each transport accepts, and the SCRAM exchange.

use adtb::runtime::{Peer, Runtime};
use adtb::{Credential, Database, Error, RejectReason};
use adtb_wire::scram::{self, NONCE};
use adtb_wire::wire::Hello;

use crate::link::Origin;

/// How a Hello authenticates, among the mechanisms its connection's transport accepts.
pub(super) enum Mechanism {
    Peer,
    Certificate,
    Scram { plus: bool },
}

impl Mechanism {
    /// Returns the mechanism named `name` when a connection from `origin` accepts it: peer and
    /// SCRAM without channel binding on a Unix socket, certificate and SCRAM with channel
    /// binding over TLS, and none on a TCP connection without TLS.
    pub(super) fn of(name: &str, origin: &Origin) -> Option<Mechanism> {
        let unix = matches!(origin.peer, Peer::Unix(_));
        match (name, unix, origin.tls.is_some()) {
            ("peer", true, false) => Some(Mechanism::Peer),
            ("SCRAM-SHA-256", true, false) => Some(Mechanism::Scram { plus: false }),
            ("SCRAM-SHA-256-PLUS", false, true) => Some(Mechanism::Scram { plus: true }),
            ("certificate", false, true) => Some(Mechanism::Certificate),
            _ => None,
        }
    }
}

/// Returns the one error of every failed authentication.
pub(super) fn failed() -> Error {
    Error::Rejected {
        reason: RejectReason::AuthFailed,
    }
}

/// A SCRAM exchange between its challenge and the client's final message.
pub(super) struct Challenge {
    pub(super) hello: Hello,
    exchange: scram::Server,
    /// Whether the exchange runs against the role's stored verifier, not its decoy.
    stored: bool,
}

impl Challenge {
    /// Returns the challenge answering `hello`'s client-first message under the role's verifier,
    /// or under its decoy when it has none, so either answers alike.
    pub(super) fn new<R: Runtime>(
        db: &Database<R>,
        hello: Hello,
        plus: bool,
    ) -> Result<Challenge, Error> {
        let (verifier, stored) = match db.role_authority().verifier(&hello.role)? {
            Credential::Stored(v) => (v, true),
            Credential::Decoy(v) => (v, false),
        };
        let mut nonce = [0; NONCE];
        let sched = db.scheduler()?;
        sched.runtime().fill(&mut nonce);
        let exchange = scram::Server::challenge(&hello.initial, verifier, &nonce, plus)
            .map_err(|_| failed())?;
        Ok(Challenge {
            hello,
            exchange,
            stored,
        })
    }

    pub(super) fn server_first(&self) -> &[u8] {
        self.exchange.server_first()
    }

    /// Returns the server-final message when the client-final message `last` proves the role's
    /// stored verifier and binds the channel of `origin`. Check the proof against the decoy of a
    /// role without a verifier as against a stored one, and fail only after.
    pub(super) fn finish(&self, last: &[u8], origin: &Origin) -> Result<Vec<u8>, Error> {
        let channel = origin.tls.as_ref().map_or(&[][..], |t| &t.binding[..]);
        match self.exchange.finish(last, channel) {
            Ok(server_final) if self.stored => Ok(server_final),
            _ => Err(failed()),
        }
    }
}
