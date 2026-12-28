//! Host OS socket and capability adapters for `microscope-telemetry`.
//!
//! Isolates Linux-specific `SO_RXQ_OVFL` / `SCM_CREDENTIALS` ancillaries and
//! kernel telemetry feature defaults behind a single host module so all other
//! modules in `microscope-telemetry` remain free of `cfg(target_os)`.

use std::io;
use std::net::IpAddr;
use std::os::unix::net::UnixDatagram as StdUnixDatagram;
#[cfg(target_os = "linux")]
use std::{io::IoSliceMut, os::fd::AsRawFd as _};

use nix::sys::socket::{setsockopt, sockopt::RcvBuf};
#[cfg(target_os = "linux")]
use nix::{
    cmsg_space,
    sys::socket::{
        ControlMessageOwned, MsgFlags, SockaddrStorage, UnixCredentials, recvmsg,
        sockopt::{PassCred, RxqOvfl},
    },
};
use tokio::net::UdpSocket;

/// Whether the host kernel exposes Linux `journald`, `/dev/kmsg`, `/proc`,
/// and eBPF lifecycle telemetry collectors by default.
pub const SUPPORTS_LINUX_KERNEL_TELEMETRY: bool = cfg!(target_os = "linux");

/// Configures `SO_RCVBUF` (and `SO_RXQ_OVFL` on Linux) on the `StatsD` UDP socket.
pub fn configure_statsd_udp_socket(socket: &UdpSocket) -> crate::Result<()> {
    #[cfg(target_os = "linux")]
    {
        setsockopt(socket, RcvBuf, &(3 * 1024 * 1024))?;
        setsockopt(socket, RxqOvfl, &1)?;
    }
    #[cfg(not(target_os = "linux"))]
    {
        // macOS caps SO_RCVBUF below 3 MiB by default (kern.ipc.maxsockbuf).
        let _ = setsockopt(socket, RcvBuf, &(3 * 1024 * 1024));
    }
    Ok(())
}

/// Receives one UDP datagram, returning `(bytes, peer_ip, optional_rxq_overflow_count)`.
#[cfg(target_os = "linux")]
pub fn recv_udp(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<(usize, IpAddr, Option<u32>)> {
    let mut iov = [IoSliceMut::new(buf)];
    let mut control = cmsg_space!(u32);
    let msg = recvmsg::<SockaddrStorage>(
        socket.as_raw_fd(),
        &mut iov,
        Some(&mut control),
        MsgFlags::empty(),
    )?;
    let peer = msg
        .address
        .and_then(|addr| {
            addr.as_sockaddr_in()
                .map(|a| IpAddr::V4(a.ip()))
                .or_else(|| addr.as_sockaddr_in6().map(|a| IpAddr::V6(a.ip())))
        })
        .ok_or_else(|| io::Error::other("missing UDP peer"))?;
    let overflow = msg.cmsgs()?.find_map(|msg| match msg {
        ControlMessageOwned::RxqOvfl(n) => Some(n),
        _ => None,
    });
    Ok((msg.bytes, peer, overflow))
}

/// Receives one UDP datagram on non-Linux hosts.
#[cfg(not(target_os = "linux"))]
pub fn recv_udp(socket: &UdpSocket, buf: &mut [u8]) -> io::Result<(usize, IpAddr, Option<u32>)> {
    let (len, peer) = socket.try_recv_from(buf)?;
    Ok((len, peer.ip(), None))
}

/// Enables `SO_PASSCRED` on a bound Unix datagram socket where supported (Linux).
#[cfg_attr(
    not(target_os = "linux"),
    allow(
        clippy::unnecessary_wraps,
        clippy::missing_const_for_fn,
        reason = "non-Linux builds keep the same fallible signature as Linux SO_PASSCRED setup"
    )
)]
pub fn enable_uds_credentials(sock: &StdUnixDatagram) -> crate::Result<()> {
    #[cfg(target_os = "linux")]
    setsockopt(sock, PassCred, &true)?;
    #[cfg(not(target_os = "linux"))]
    let _ = sock;
    Ok(())
}

/// Reads a single datagram + kernel-verified `SCM_CREDENTIALS` PID (on Linux)
/// from a Unix datagram socket.
#[cfg(target_os = "linux")]
pub fn recv_uds_with_cred(
    sock: &StdUnixDatagram,
    buf: &mut [u8],
) -> io::Result<(usize, Option<u32>)> {
    let mut iov = [IoSliceMut::new(buf)];
    let mut cmsg_buf = cmsg_space!(UnixCredentials);
    let msg = recvmsg::<SockaddrStorage>(
        sock.as_raw_fd(),
        &mut iov,
        Some(&mut cmsg_buf),
        MsgFlags::empty(),
    )
    .map_err(io::Error::from)?;
    let mut pid = None;
    if let Ok(cmsgs) = msg.cmsgs() {
        for cmsg in cmsgs {
            if let ControlMessageOwned::ScmCredentials(cred) = cmsg {
                pid = u32::try_from(cred.pid()).ok();
            }
        }
    }
    Ok((msg.bytes, pid))
}

/// Reads a single datagram from a Unix datagram socket on non-Linux hosts.
#[cfg(not(target_os = "linux"))]
pub fn recv_uds_with_cred(
    sock: &StdUnixDatagram,
    buf: &mut [u8],
) -> io::Result<(usize, Option<u32>)> {
    let bytes = sock.recv(buf)?;
    Ok((bytes, None))
}
