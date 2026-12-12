//! Minimal blocking RFCOMM client socket on Linux (AF_BLUETOOTH), used by the
//! vendor adapters. No root needed: RFCOMM client sockets are unprivileged.

use anyhow::{anyhow, Context, Result};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

const AF_BLUETOOTH: libc::c_int = 31;
const BTPROTO_RFCOMM: libc::c_int = 3;

#[repr(C)]
struct SockaddrRc {
    rc_family: libc::sa_family_t,
    rc_bdaddr: [u8; 6],
    rc_channel: u8,
}

/// "AA:BB:CC:DD:EE:FF" -> kernel byte order (little-endian: FF EE DD CC BB AA).
pub fn parse_bdaddr(address: &str) -> Result<[u8; 6]> {
    let parts: Vec<&str> = address.split(':').collect();
    if parts.len() != 6 {
        return Err(anyhow!("bad Bluetooth address '{address}'"));
    }
    let mut out = [0u8; 6];
    for (i, p) in parts.iter().enumerate() {
        out[5 - i] = u8::from_str_radix(p, 16)
            .with_context(|| format!("bad Bluetooth address '{address}'"))?;
    }
    Ok(out)
}

pub struct RfcommSocket {
    fd: OwnedFd,
}

impl RfcommSocket {
    /// Blocking connect. The kernel applies its own connection timeout
    /// (a few seconds) when the device is out of range.
    pub fn connect(address: &str, channel: u8, io_timeout: Duration) -> Result<Self> {
        let bdaddr = parse_bdaddr(address)?;
        // SAFETY: plain socket(2) call; the fd is owned immediately below.
        let raw = unsafe {
            libc::socket(
                AF_BLUETOOTH,
                libc::SOCK_STREAM | libc::SOCK_CLOEXEC,
                BTPROTO_RFCOMM,
            )
        };
        if raw < 0 {
            return Err(io::Error::last_os_error()).context("creating RFCOMM socket");
        }
        // SAFETY: raw is a valid, freshly created fd that nothing else owns.
        let fd = unsafe { OwnedFd::from_raw_fd(raw) };
        let addr = SockaddrRc {
            rc_family: AF_BLUETOOTH as libc::sa_family_t,
            rc_bdaddr: bdaddr,
            rc_channel: channel,
        };
        // SAFETY: addr is a properly laid out sockaddr_rc and the length matches.
        let rc = unsafe {
            libc::connect(
                fd.as_raw_fd(),
                &addr as *const SockaddrRc as *const libc::sockaddr,
                std::mem::size_of::<SockaddrRc>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("connecting RFCOMM channel {channel} on {address}"));
        }
        let s = RfcommSocket { fd };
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

    /// Receive with the socket timeout; `Ok(0)` means the peer closed.
    pub fn recv(&self, buf: &mut [u8], nonblocking: bool) -> io::Result<usize> {
        let flags = if nonblocking { libc::MSG_DONTWAIT } else { 0 };
        // SAFETY: buf is valid for writes of its length.
        let n = unsafe {
            libc::recv(
                self.fd.as_raw_fd(),
                buf.as_mut_ptr() as *mut libc::c_void,
                buf.len(),
                flags,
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
    fn bdaddr_is_reversed_for_the_kernel() {
        assert_eq!(
            parse_bdaddr("00:11:22:33:44:55").unwrap(),
            [0x55, 0x44, 0x33, 0x22, 0x11, 0x00]
        );
        assert!(parse_bdaddr("00:11:22").is_err());
        assert!(parse_bdaddr("zz:11:22:33:44:55").is_err());
    }

    #[test]
    fn sockaddr_layout_matches_bluetooth_h() {
        assert_eq!(std::mem::size_of::<SockaddrRc>(), 10);
        assert_eq!(std::mem::offset_of!(SockaddrRc, rc_bdaddr), 2);
        assert_eq!(std::mem::offset_of!(SockaddrRc, rc_channel), 8);
    }
}
