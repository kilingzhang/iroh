//! Kong patches to iroh 1.5.0. See `KONG-PATCHES.md` at the root of this repository.
//!
//! - The physical interfaces direct sockets use: one socket per interface,
//!   each pinned to it, so the link never enters a VPN, a proxy's TUN or the
//!   Tailscale interface, and reaches devices on every network the computer
//!   is on.
//! - Address ranges that are never direct candidates: the tailnet
//!   (100.64.0.0/10, fd7a:115c:a1e0::/48) and local proxy fake IPs
//!   (198.18.0.0/15). Traffic to a tailnet peer travels on Kong's own tailnet
//!   transport instead, so it is measured and selected as its own path.

use std::{
    io,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use ipnet::IpNet;
use netwatch::{IpFamily, SocketRef};

/// One physical interface direct sockets may use, with its networks of one
/// address family.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectInterface {
    /// The OS interface index.
    pub index: u32,
    /// Its addresses of the family asked for, with their prefix lengths.
    pub nets: Vec<IpNet>,
}

/// The physical interfaces an endpoint's direct sockets use.
///
/// With it set (see [`crate::endpoint::Builder::direct_interfaces`]), each
/// IP transport bound to the unspecified address keeps one socket per listed
/// interface, each pinned to its interface. The first interface listed, the
/// one that reaches the internet, gets the transport's own socket; every
/// other one gets a socket of its own. A packet leaves from the interface
/// whose address it is sent from, else from the one whose network holds its
/// destination, else from the first. Each interface's addresses are offered
/// with its own socket's port. The interfaces are listed again at every
/// rebind after a major network change.
pub trait DirectInterfaces: Send + Sync + std::fmt::Debug + 'static {
    /// The interfaces with addresses of `family`, the one that reaches the
    /// internet first.
    fn list(&self, family: IpFamily) -> Vec<DirectInterface>;

    /// Pins `socket` to the interface `index`, before it is bound. An error
    /// fails the bind.
    fn pin(&self, socket: SocketRef<'_>, family: IpFamily, index: u32) -> io::Result<()>;
}

/// Which of `interfaces`, the one that reaches the internet first, a packet
/// from `src` to `dst` leaves on, as an index into them.
///
/// A packet sent from an address leaves on the interface holding it. One
/// without a source leaves on the interface whose network holds the
/// destination most narrowly, the first interface winning a tie. Every other
/// packet leaves on the first.
pub fn interface_for(interfaces: &[DirectInterface], src: Option<IpAddr>, dst: IpAddr) -> usize {
    if let Some(src) = src {
        let src = src.to_canonical();
        return interfaces
            .iter()
            .position(|i| i.nets.iter().any(|n| n.addr() == src))
            .unwrap_or(0);
    }
    let dst = dst.to_canonical();
    let mut best: Option<(u8, usize)> = None;
    for (k, i) in interfaces.iter().enumerate() {
        if let Some(p) = i
            .nets
            .iter()
            .filter(|n| n.contains(&dst))
            .map(|n| n.prefix_len())
            .max()
            && best.is_none_or(|(b, _)| p > b)
        {
            best = Some((p, k));
        }
    }
    best.map_or(0, |(_, k)| k)
}

/// What the send filter does with one IP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendVerdict {
    /// Send it now.
    Pass,
    /// Drop it.
    Drop,
    /// Send it after this delay.
    Delay(std::time::Duration),
}

/// Asked with the destination and the size in bytes of one send.
type SendFilter = Arc<dyn Fn(SocketAddr, usize) -> SendVerdict + Send + Sync>;

static SEND_FILTER: RwLock<Option<SendFilter>> = RwLock::new(None);
static SEND_FILTER_SET: AtomicBool = AtomicBool::new(false);

/// Sets (or clears) a filter asked before every IP transport send. For
/// Kong's mesh tests only: it injects loss and delay and blocks paths
/// in-process.
pub fn set_ip_send_filter(filter: Option<SendFilter>) {
    let mut slot = SEND_FILTER.write().expect("poisoned");
    SEND_FILTER_SET.store(filter.is_some(), Ordering::Release);
    *slot = filter;
}

pub(crate) fn judge_ip_packet(dst: SocketAddr, len: usize) -> SendVerdict {
    if !SEND_FILTER_SET.load(Ordering::Acquire) {
        return SendVerdict::Pass;
    }
    match SEND_FILTER.read().expect("poisoned").as_ref() {
        Some(f) => f(dst, len),
        None => SendVerdict::Pass,
    }
}

/// Reports whether `ip` lies in a range that is never a direct path.
pub fn is_excluded_direct_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            (o[0] == 100 && (o[1] & 0b1100_0000) == 64) || (o[0] == 198 && (o[1] & 0xfe) == 18)
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        }
    }
}

/// Reports whether `addr` may be offered or used as a direct path.
pub(crate) fn is_direct_candidate(addr: &SocketAddr) -> bool {
    !is_excluded_direct_ip(addr.ip())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excluded_ranges() {
        for ip in ["100.64.0.1", "100.127.255.254", "198.18.0.1", "198.19.255.1", "fd7a:115c:a1e0::1", "::ffff:100.100.1.1"] {
            assert!(is_excluded_direct_ip(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["100.63.0.1", "100.128.0.1", "198.17.0.1", "198.20.0.1", "192.168.1.2", "2001:db8::1", "fd7a:115c:a1e1::1"] {
            assert!(!is_excluded_direct_ip(ip.parse().unwrap()), "{ip}");
        }
    }
}
