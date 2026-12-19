use std::net::SocketAddr;
use std::path::PathBuf;

/// Where a socket listens or connects.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Addr {
    /// A Unix stream socket at this path, absolute on the host and never relative to the
    /// runtime's directory. A relative path fails the op with `Failed`.
    Unix(PathBuf),
    /// A numeric TCP address and port; port 0 binds a free port.
    Tcp(SocketAddr),
}

/// The user, group and process the kernel recorded for a Unix socket's peer when it connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Creds {
    pub uid: u32,
    pub gid: u32,
    pub pid: i32,
}

/// The peer of an accepted socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Peer {
    Unix(Creds),
    Tcp(SocketAddr),
}

/// Which sides of a connected socket a `Shutdown` shuts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shut {
    /// The sending side: the peer receives what was sent, then the end of the stream.
    Send,
    Both,
}
