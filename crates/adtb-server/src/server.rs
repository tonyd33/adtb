//! The server's listeners and reaper, as daemons, and the order it shuts down in.

use std::sync::Arc;
use std::time::Duration;

use adtb::Scheduler;
use adtb::daemon::{Daemon, Role, Running};
use adtb::runtime::{Addr, Done, Io, IoError, Op, Runtime, SocketId, Ticket};
use adtb_sys::lock::Lock;

use crate::link::{Bounds, DRAIN, Hub, Origin, Service};

/// The open-time settings of a listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Settings {
    /// The name its peer mappings are kept under.
    pub name: Arc<str>,
    /// How long a connection has to complete its first frame before it is closed without a
    /// reply.
    pub handshake: Duration,
    /// How long a connection whose sending side is shut reads and drops what its peer still
    /// sends, waiting for the peer to end, before it closes.
    pub linger: Duration,
    pub bounds: Bounds,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            name: Arc::from("local"),
            handshake: Duration::from_secs(10),
            linger: Duration::from_secs(2),
            bounds: Bounds {
                read: 256 << 10,
                out: 256 << 10,
            },
        }
    }
}

/// How long a listener waits after a failed `Accept` before it accepts again.
const NAP: Duration = Duration::from_millis(10);

/// Listeners whose connections run on one scheduler's workers.
pub struct Server<R: Runtime> {
    rt: R,
    hub: Arc<Hub<R>>,
    listeners: Lock<Vec<Arc<Daemon<R>>>>,
    reaper: Arc<Daemon<R>>,
}

impl<R: Runtime> std::fmt::Debug for Server<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Server").finish_non_exhaustive()
    }
}

impl<R: Runtime> Server<R> {
    /// Returns a server listening nowhere whose connections run on `sched`, each serving a
    /// service `make` returns, with its reaper started.
    pub fn new(
        rt: R,
        sched: Arc<Scheduler<R>>,
        make: impl Fn() -> Box<dyn Service> + Send + Sync + 'static,
    ) -> Server<R> {
        let hub = Arc::new(Hub::new(rt.clone(), sched, Box::new(make)));
        let reaper = Daemon::new(rt.clone(), Role::ConnReaper);
        let h = hub.clone();
        reaper.start(move |run| reap(run, &h));
        *hub.reaper.lock(&rt) = reaper.poker();
        Server {
            rt,
            hub,
            listeners: Lock::new(Vec::new()),
            reaper,
        }
    }

    /// Listen at `addr` with `settings`, on the calling thread. Returns the address bound, or
    /// the error of its `Listen`.
    pub fn listen(&self, addr: Addr, settings: Settings) -> Result<Addr, IoError> {
        let mut io = self.rt.io();
        let ticket = io.submit(Op::Listen { addr });
        let done = loop {
            if let Some(c) = io.poll() {
                assert_eq!(ticket, c.ticket, "a fresh queue completes only its Listen");
                break c.result?;
            }
            self.rt.park();
        };
        let Done::Listening { socket, addr } = done else {
            panic!("a Listen completed as {done:?}");
        };
        let listener = Daemon::new(self.rt.clone(), Role::Listener);
        let hub = self.hub.clone();
        listener.start(move |run| listen(run, &hub, socket, settings));
        self.listeners.lock(&self.rt).push(listener);
        Ok(addr)
    }

    /// Returns the most bytes one connection has held in its buffers.
    pub fn most_held(&self) -> usize {
        self.hub.held()
    }

    /// Shut down: stop each listener; end each connection, sending its replies until `drain`
    /// from now, and wait for it to close its socket; stop the reaper; then shut the scheduler
    /// down, whose workers return with no op in flight.
    pub fn shutdown(&self, drain: Duration) {
        let listeners = std::mem::take(&mut *self.listeners.lock(&self.rt));
        let stopping: Vec<&Daemon<R>> = listeners.iter().map(|l| &**l).collect();
        Daemon::stop_all(&stopping);
        self.hub.drain(self.rt.now() + drain);
        self.hub.wait_closed();
        self.reaper.stop();
        self.hub.sched().shutdown();
    }
}

impl<R: Runtime> Drop for Server<R> {
    fn drop(&mut self) {
        self.shutdown(DRAIN);
    }
}

/// Wait on `run`'s queue for each of `tickets`, its only ops in flight. Returns their results in
/// the order of `tickets`.
fn settle<R: Runtime, const N: usize>(
    run: &mut Running<R>,
    tickets: [Ticket; N],
) -> [Result<Done, IoError>; N] {
    let mut got: [Option<Result<Done, IoError>>; N] = std::array::from_fn(|_| None);
    while got.iter().any(Option::is_none) {
        while let Some(c) = run.completed() {
            let i = (tickets.iter().position(|&t| t == c.ticket)).unwrap_or_else(|| {
                panic!("a listener polled {:?}, which it did not submit", c.ticket)
            });
            got[i] = Some(c.result);
        }
        if got.iter().any(Option::is_none) {
            run.park();
        }
    }
    got.map(|r| r.expect("every ticket completed"))
}

/// Keep one `Accept` in flight on `socket`, handing each accepted socket to `hub`, until
/// stopped; then cancel it and close `socket`.
fn listen<R: Runtime>(run: &mut Running<R>, hub: &Arc<Hub<R>>, socket: SocketId, s: Settings) {
    let mut accept = None;
    let mut nap = None;
    loop {
        while let Some(c) = run.completed() {
            if accept == Some(c.ticket) {
                accept = None;
                match c.result {
                    Ok(Done::Accepted { socket, peer }) => {
                        let origin = Origin {
                            listener: s.name.clone(),
                            peer,
                            user: None,
                        };
                        if !hub.attach(socket, origin, run.now() + s.handshake, s.linger, s.bounds)
                        {
                            close(run, socket);
                        }
                    }
                    Err(e) => {
                        debug_assert_ne!(e, IoError::Canceled, "only a stop cancels an Accept");
                        nap = Some(run.timer(run.now() + NAP));
                    }
                    Ok(other) => panic!("an Accept completed as {other:?}"),
                }
            } else if nap == Some(c.ticket) {
                nap = None;
            } else {
                panic!("a listener polled {:?}, which it did not submit", c.ticket);
            }
        }
        if run.stopped() {
            break;
        }
        if accept.is_none() && nap.is_none() {
            accept = Some(run.submit(Op::Accept { socket }));
        }
        run.park();
    }
    if let Some(target) = accept {
        let cancel = run.submit(Op::Cancel { target });
        let [accepted, settled] = settle(run, [target, cancel]);
        assert_eq!(Ok(Done::Settled), settled, "a Cancel settles");
        if let Ok(Done::Accepted { socket, .. }) = accepted {
            close(run, socket);
        }
    }
    if let Some(t) = nap {
        let [fired] = settle(run, [t]);
        assert_eq!(Ok(Done::Fired), fired, "a timer fires");
    }
    close(run, socket);
}

fn close<R: Runtime>(run: &mut Running<R>, socket: SocketId) {
    let ticket = run.submit(Op::CloseSocket { socket });
    let [closed] = settle(run, [ticket]);
    assert_eq!(Ok(Done::Closed), closed, "a CloseSocket closes");
}

/// Wake each connection as its handshake or drain deadline passes, until stopped.
fn reap<R: Runtime>(run: &mut Running<R>, hub: &Hub<R>) {
    while !run.stopped() {
        match hub.reap(run.now()) {
            Some(at) => run.sleep(at),
            None => {
                run.park();
                run.poked();
            }
        }
    }
}
