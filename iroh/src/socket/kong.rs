//! Kong patches to iroh 1.5.0. See `third_party/iroh/KONG-PATCHES.md`.
//!
//! - A hook that configures every IP transport socket before it is bound,
//!   including the rebinds after a major network change, so Kong can pin
//!   direct sockets to the physical interface on every platform.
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

use netwatch::{BindOptions, IpFamily, SocketRef};

type Configurator = Arc<dyn Fn(SocketRef<'_>, IpFamily) -> io::Result<()> + Send + Sync>;

static CONFIGURATOR: RwLock<Option<Configurator>> = RwLock::new(None);

/// Sets the hook run on every IP transport socket just before it is bound.
///
/// Endpoints bound after this call use it; it also applies to the rebinds of
/// sockets of endpoints bound earlier.
pub fn set_ip_socket_configurator(
    configure: impl Fn(SocketRef<'_>, IpFamily) -> io::Result<()> + Send + Sync + 'static,
) {
    *CONFIGURATOR.write().expect("poisoned") = Some(Arc::new(configure));
}

/// Bind options carrying the configurator, looked up at every bind.
pub(crate) fn bind_options() -> BindOptions {
    BindOptions::new().configure_socket(|socket, family| {
        let configure = CONFIGURATOR.read().expect("poisoned").clone();
        match configure {
            Some(f) => f(socket, family),
            None => Ok(()),
        }
    })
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
