//! Socket setup.

use std::net::SocketAddr;
use std::os::fd::{AsFd, OwnedFd};

#[cfg(all(test, sim))]
use crate::sim::shim::rx as rustix;
use rustix::io::Errno;
use rustix::net::{self, AddressFamily, SocketAddrAny, SocketAddrUnix, SocketType};

const BACKLOG: i32 = 128;

fn family_of(addr: SocketAddr) -> AddressFamily {
    match addr {
        SocketAddr::V4(_) => AddressFamily::INET,
        SocketAddr::V6(_) => AddressFamily::INET6,
    }
}

fn socket(addr: SocketAddr, kind: SocketType) -> Result<OwnedFd, Errno> {
    socket_of(family_of(addr), kind)
}

/// A non-blocking, close-on-exec socket.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn socket_of(family: AddressFamily, kind: SocketType) -> Result<OwnedFd, Errno> {
    use rustix::net::SocketFlags;
    net::socket_with(
        family,
        kind,
        SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
        None,
    )
}

/// A non-blocking, close-on-exec socket. Darwin sets the flags after `socket(2)`.
#[cfg(target_vendor = "apple")]
fn socket_of(family: AddressFamily, kind: SocketType) -> Result<OwnedFd, Errno> {
    let fd = net::socket(family, kind, None)?;
    cloexec_nonblock(&fd)?;
    Ok(fd)
}

#[cfg(target_vendor = "apple")]
fn cloexec_nonblock(fd: &OwnedFd) -> Result<(), Errno> {
    rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
    rustix::io::ioctl_fionbio(fd, true)
}

/// Bind a TCP socket and listen. Port zero picks one, see [`local_addr`].
pub fn tcp_listen(addr: SocketAddr) -> Result<OwnedFd, Errno> {
    tcp_listen_with(addr, false, BACKLOG)
}

/// [`tcp_listen`] with `SO_REUSEPORT` and a backlog. The kernel clamps
/// `backlog` to `net.core.somaxconn`.
pub fn tcp_listen_with(addr: SocketAddr, reuse_port: bool, backlog: i32) -> Result<OwnedFd, Errno> {
    let fd = socket(addr, SocketType::STREAM)?;
    // Rebind while old connections sit in TIME_WAIT.
    net::sockopt::set_socket_reuseaddr(&fd, true)?;
    if reuse_port {
        net::sockopt::set_socket_reuseport(&fd, true)?;
    }
    net::bind(&fd, &addr)?;
    net::listen(&fd, backlog)?;
    Ok(fd)
}

/// Accept one connection, non-blocking and close-on-exec.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn accept(listener: impl AsFd) -> Result<OwnedFd, Errno> {
    use rustix::net::SocketFlags;
    net::accept_with(listener, SocketFlags::NONBLOCK | SocketFlags::CLOEXEC)
}

/// Accept one connection, non-blocking and close-on-exec. Darwin sets the flags after
/// `accept(2)`.
#[cfg(target_vendor = "apple")]
pub fn accept(listener: impl AsFd) -> Result<OwnedFd, Errno> {
    let fd = net::accept(listener)?;
    cloexec_nonblock(&fd)?;
    Ok(fd)
}

/// Bind an unconnected datagram socket.
pub fn udp_bind(addr: SocketAddr) -> Result<OwnedFd, Errno> {
    let fd = socket(addr, SocketType::DGRAM)?;
    net::bind(&fd, &addr)?;
    Ok(fd)
}

/// Local address of a bound internet socket. A socket of another family is an error.
pub fn local_addr(fd: impl AsFd) -> Result<SocketAddr, Errno> {
    SocketAddr::try_from(net::getsockname(fd)?)
}

/// Peer of a connected socket, if it is an internet one.
pub fn peer_addr(fd: impl AsFd) -> Option<SocketAddr> {
    let any = net::getpeername(fd).ok()??;
    SocketAddr::try_from(any).ok()
}

/// `None` unless an internet address.
pub fn to_socket_addr(any: Option<SocketAddrAny>) -> Option<SocketAddr> {
    SocketAddr::try_from(any?).ok()
}

/// How far a connect got before returning. More outcomes may come, so a match needs a
/// wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Started {
    /// Connected inside the syscall, as loopback often does.
    Done,
    /// Wait for writable.
    Pending,
    /// The connect failed at once, with this error.
    Failed(Errno),
}

/// Start a non-blocking TCP connect. Errors only if no socket could be made,
/// connect failures are [`Started::Failed`].
pub fn tcp_connect(addr: SocketAddr) -> Result<(OwnedFd, Started), Errno> {
    let fd = socket(addr, SocketType::STREAM)?;
    let started = match net::connect(&fd, &addr) {
        Ok(()) => Started::Done,
        Err(Errno::INPROGRESS) => Started::Pending,
        Err(e) => Started::Failed(e),
    };
    Ok((fd, started))
}

/// Address of a local stream socket to connect to. More kinds may come, so a match needs a
/// wildcard arm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnixAddr<'p> {
    /// Filesystem path, no terminator.
    Path(&'p [u8]),
    /// Abstract name, no leading NUL. Linux only, `EOPNOTSUPP` elsewhere.
    Abstract(&'p [u8]),
}

/// As [`tcp_connect`] for a local stream socket. A full backlog is [`Started::Failed`].
pub fn unix_connect(to: UnixAddr<'_>) -> Result<(OwnedFd, Started), Errno> {
    let addr = match to {
        UnixAddr::Path(p) => SocketAddrUnix::new(p)?,
        UnixAddr::Abstract(n) => abstract_name(n)?,
    };
    let fd = socket_of(AddressFamily::UNIX, SocketType::STREAM)?;
    let started = match net::connect(&fd, &addr) {
        Ok(()) => Started::Done,
        Err(Errno::INPROGRESS) => Started::Pending,
        Err(e) => Started::Failed(e),
    };
    Ok((fd, started))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn abstract_name(name: &[u8]) -> Result<SocketAddrUnix, Errno> {
    SocketAddrUnix::new_abstract_name(name)
}

/// Darwin has no abstract namespace.
#[cfg(target_vendor = "apple")]
fn abstract_name(_name: &[u8]) -> Result<SocketAddrUnix, Errno> {
    Err(Errno::OPNOTSUPP)
}

/// Outcome of a pending connect once the socket polls writable, which alone does not mean
/// success. A connected socket has a peer. One without says why by its pending error, or
/// gives `ENOTCONN` when another call took that.
pub fn connect_result(fd: impl AsFd) -> Result<(), Errno> {
    let peer = net::getpeername(&fd).map(drop);
    if peer.is_err() {
        net::sockopt::socket_error(&fd)??;
    }
    peer
}

/// Whether a receive of zero bytes on `fd` was an empty datagram and more may follow. A
/// datagram socket shut down for reading would block instead, so zero is never its end.
pub(crate) fn is_datagram(fd: impl AsFd) -> bool {
    matches!(net::sockopt::socket_type(fd), Ok(SocketType::DGRAM))
}

/// Datagram socket with a fixed peer. The kernel drops packets from other addresses.
pub fn udp_connect(addr: SocketAddr) -> Result<OwnedFd, Errno> {
    let fd = socket(addr, SocketType::DGRAM)?;
    net::connect(&fd, &addr)?;
    Ok(fd)
}
