//! Minimal blocking L2CAP client socket on Linux (AF_BLUETOOTH, SEQPACKET),
//! used by the Apple adapter. No root needed: L2CAP client sockets on a PSM
//! above the reserved range are unprivileged.

use super::rfcomm::parse_bdaddr;
use anyhow::{Context, Result};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

const AF_BLUETOOTH: libc::c_int = 31;
const BTPROTO_L2CAP: libc::c_int = 0;
const BDADDR_BREDR: u8 = 0;

#[repr(C)]
struct SockaddrL2 {
    l2_family: libc::sa_family_t,
    /// Little-endian on the wire, as the kernel expects (`__le16`).
    l2_psm: u16,
    l2_bdaddr: [u8; 6],
    l2_cid: u16,
    l2_bdaddr_type: u8,
}

pub struct L2capSocket {
    fd: OwnedFd,
}

impl L2capSocket {
    /// Blocking connect over BR/EDR. The kernel applies its own connection
    /// timeout when the device is out of range.
    pub fn connect(address: &str, psm: u16, io_timeout: Duration) -> Result<Self> {
        let bdaddr = parse_bdaddr(address)?;
        // SAFETY: plain socket(2) call; the fd is owned immediately below.
        let raw = unsafe {
            libc::socket(
                AF_BLUETOOTH,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                BTPROTO_L2CAP,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error()).context("creating L2CAP socket");
        }
        // SAFETY: raw is a valid, freshly created fd that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let addr = SockaddrL2 {
            l2_family: AF_BLUETOOTH as libc::sa_family_t,
            l2_psm: psm.to_le(),
            l2_bdaddr: bdaddr,
            l2_cid: 0,
            l2_bdaddr_type: BDADDR_BREDR,
        };
        // SAFETY: addr is a properly laid out sockaddr_l2 and the length matches.
        let rc = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                &addr as *const SockaddrL2 as *const libc::sockaddr,
                std::mem::size_of::<SockaddrL2>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("connecting L2CAP PSM 0x{psm:04x} on {address}"));
        }
        let s = L2capSocket { fd };
        s.set_timeout(io_timeout)?;
        Ok(s)
    }

    pub fn set_timeout(&self, d: Duration) -> Result<()> {
        let tv = libc::timeval {
            tv_sec: d.as_secs() as libc::time_t,
            tv_usec: d.subsec_micros() as libc::suseconds_t,
        };
        for opt in [libc::SO_RCVTIMEO, libc::SO_SNDTIMEO] {
            // SAFETY: tv is a valid timeval and the length is passed along.
            let rc = unsafe {
                libc::setsockopt(
                    self.fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    opt,
                    &tv as *const libc::timeval as *const libc::c_void,
                    std::mem::size_of::<libc::timeval>() as libc::socklen_t,
                )
            };
            if rc != 0 {
                return Err(io::Error::last_os_error()).context("setting socket timeout");
            }
        }
        Ok(())
    }

    pub fn send(&self, buf: &[u8]) -> io::Result<usize> {
        // SAFETY: buf is valid for its length.
        let n = unsafe {
            libc::send(
                self.fd.as_raw_fd(),
                buf.as_ptr() as *const libc::c_void,
                buf.len(),
                libc::MSG_NOSIGNAL,
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    /// Receive one datagram with the socket timeout; `Ok(0)` means the peer
    /// closed, `WouldBlock`/`TimedOut` that nothing arrived in time.
    pub fn recv(&self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: buf is valid for writes of its length.
        let n = unsafe {
            libc::recv(
                self.fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                0,
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sockaddr_layout_matches_bluetooth_h() {
        assert_eq!(std::mem::size_of::<SockaddrL2>(), 14);
        assert_eq!(std::mem::offset_of!(SockaddrL2, l2_psm), 2);
        assert_eq!(std::mem::offset_of!(SockaddrL2, l2_bdaddr), 4);
        assert_eq!(std::mem::offset_of!(SockaddrL2, l2_cid), 10);
        assert_eq!(std::mem::offset_of!(SockaddrL2, l2_bdaddr_type), 12);
    }
}
