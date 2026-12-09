//! Kong patch: one socket per physical interface for an IP transport bound to
//! the unspecified address. See [`crate::socket::kong::DirectInterfaces`].
//!
//! The transport's own socket is pinned to the first interface listed. Every
//! other interface gets a socket of its own, bound to the unspecified address
//! on a port of its own and pinned to that interface. All of them are read,
//! and each packet is sent on the socket of the interface it belongs to
//! ([`crate::socket::kong::interface_for`]).

use std::{
    io::{self, IoSliceMut},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, OnceLock, RwLock,
        atomic::{AtomicU32, AtomicU64, Ordering},
    },
    task::{Context, Poll},
};

use futures_util::task::AtomicWaker;
use netwatch::{BindOptions, IpFamily, UdpSender, UdpSocket};
use tracing::{debug, warn};

use crate::socket::kong::{DirectInterface, DirectInterfaces, interface_for};

/// The sockets of one IP transport on the physical interfaces.
#[derive(Debug)]
pub(crate) struct InterfaceSockets {
    family: IpFamily,
    interfaces: Arc<dyn DirectInterfaces>,
    /// The interface the transport's own socket is pinned to, 0 for none.
    /// That socket's bind hook reads it, so a rebind pins it to the
    /// interface listed last.
    main_index: Arc<AtomicU32>,
    /// The transport's own socket, for its port.
    main: OnceLock<Arc<UdpSocket>>,
    members: RwLock<Arc<Members>>,
    /// Bumped whenever `members` changes.
    generation: AtomicU64,
    /// Woken when `members` changes, so the receiver reads the new sockets.
    recv_waker: AtomicWaker,
}

/// The interfaces of one transport, the first being that of the transport's
/// own socket, and the sockets on the others.
#[derive(Debug, Default)]
struct Members {
    ifaces: Vec<DirectInterface>,
    /// The socket on `ifaces[k + 1]`.
    others: Vec<Arc<UdpSocket>>,
}

impl Members {
    /// The other socket a packet from `src` to `dst` leaves on, as an index
    /// into `others`, or `None` for the transport's own socket.
    fn pick(&self, src: Option<IpAddr>, dst: IpAddr) -> Option<usize> {
        interface_for(&self.ifaces, src, dst).checked_sub(1)
    }
}

impl InterfaceSockets {
    pub(crate) fn new(family: IpFamily, interfaces: Arc<dyn DirectInterfaces>) -> Arc<Self> {
        Arc::new(Self {
            family,
            interfaces,
            main_index: Arc::new(AtomicU32::new(0)),
            main: OnceLock::new(),
            members: RwLock::new(Arc::default()),
            generation: AtomicU64::new(0),
            recv_waker: AtomicWaker::new(),
        })
    }

    pub(crate) fn family(&self) -> IpFamily {
        self.family
    }

    /// The bind options of the transport's own socket: pinned to the first
    /// interface of the latest [`Self::relist`].
    pub(crate) fn main_bind_options(&self) -> BindOptions {
        let interfaces = self.interfaces.clone();
        let index = self.main_index.clone();
        BindOptions::new().configure_socket(move |socket, family| {
            match index.load(Ordering::Acquire) {
                0 => Ok(()),
                i => interfaces.pin(socket, family, i),
            }
        })
    }

    /// Lists the interfaces. The transport's own socket is bound, or
    /// rebound, after this and before [`Self::settle`] with the list.
    pub(crate) fn relist(&self) -> Vec<DirectInterface> {
        let mut list = self.interfaces.list(self.family);
        let mut seen = std::collections::HashSet::new();
        list.retain(|i| seen.insert(i.index));
        self.main_index
            .store(list.first().map_or(0, |i| i.index), Ordering::Release);
        list
    }

    /// Records the transport's own socket once it is bound.
    pub(crate) fn set_main(&self, socket: Arc<UdpSocket>) {
        let _ = self.main.set(socket);
    }

    /// Opens a socket on every listed interface after the first, rebinding
    /// the ones already open and closing those on interfaces gone.
    pub(crate) fn settle(&self, list: Vec<DirectInterface>) {
        let old = self.members();
        let mut ifaces = Vec::with_capacity(list.len());
        let mut others = Vec::with_capacity(list.len().saturating_sub(1));
        let mut list = list.into_iter();
        if let Some(main) = list.next() {
            ifaces.push(main);
        }
        for iface in list {
            let index = iface.index;
            let open = old
                .ifaces
                .iter()
                .skip(1)
                .zip(&old.others)
                .find(|(i, _)| i.index == index)
                .map(|(_, s)| s.clone());
            let socket = match open {
                Some(socket) => {
                    if let Err(err) = socket.rebind() {
                        debug!(index, "interface socket rebind failed: {err:#}");
                    }
                    socket
                }
                None => {
                    let interfaces = self.interfaces.clone();
                    let opts = BindOptions::new().configure_socket(move |socket, family| {
                        interfaces.pin(socket, family, index)
                    });
                    let addr = SocketAddr::new(self.family.unspecified_addr(), 0);
                    match UdpSocket::bind_with(addr, opts) {
                        Ok(socket) => {
                            debug!(index, local = ?socket.local_addr().ok(), "interface socket bound");
                            Arc::new(socket)
                        }
                        Err(err) => {
                            warn!(index, "interface socket bind failed: {err:#}");
                            continue;
                        }
                    }
                }
            };
            ifaces.push(iface);
            others.push(socket);
        }
        *self.members.write().expect("poisoned") = Arc::new(Members { ifaces, others });
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.recv_waker.wake();
    }

    fn members(&self) -> Arc<Members> {
        self.members.read().expect("poisoned").clone()
    }

    /// Each interface's addresses with the port of its socket, or `None`
    /// when no interface is listed.
    pub(crate) fn local_addrs(&self) -> Option<Vec<SocketAddr>> {
        let members = self.members();
        let (main, rest) = members.ifaces.split_first()?;
        let main_socket = self.main.get().map(Arc::as_ref);
        let mut out = Vec::new();
        let sockets = std::iter::once(main_socket).chain(members.others.iter().map(|s| Some(&**s)));
        for (iface, socket) in std::iter::once(main).chain(rest).zip(sockets) {
            let Some(port) = socket.and_then(|s| s.local_addr().ok()).map(|a| a.port()) else {
                continue;
            };
            out.extend(iface.nets.iter().map(|n| SocketAddr::new(n.addr(), port)));
        }
        Some(out)
    }

    /// Receives on the transport's own socket `main` and on every other
    /// interface socket, taking turns.
    pub(crate) fn poll_recv(
        &self,
        cache: &mut RecvSockets,
        main: &UdpSocket,
        cx: &mut Context,
        bufs: &mut [IoSliceMut<'_>],
        metas: &mut [noq_udp::RecvMeta],
    ) -> Poll<io::Result<usize>> {
        // Registered before the generation is read, so a change made after
        // the read still wakes this task.
        self.recv_waker.register(cx.waker());
        let generation = self.generation.load(Ordering::Acquire);
        if cache.generation != generation {
            cache.sockets = self.members().others.clone();
            cache.generation = generation;
        }
        let n = cache.sockets.len() + 1;
        let start = cache.next % n;
        for k in 0..n {
            let i = (start + k) % n;
            let socket = if i == 0 { main } else { &cache.sockets[i - 1] };
            match socket.poll_recv_noq(cx, bufs, metas) {
                Poll::Ready(Ok(count)) => {
                    cache.next = i + 1;
                    return Poll::Ready(Ok(count));
                }
                Poll::Ready(Err(err)) if i == 0 => return Poll::Ready(Err(err)),
                Poll::Ready(Err(err)) => debug!("interface socket recv failed: {err:#}"),
                Poll::Pending => {}
            }
        }
        Poll::Pending
    }
}

/// The interface sockets a transport's receiver reads, as of a generation.
#[derive(Debug, Default)]
pub(crate) struct RecvSockets {
    generation: u64,
    sockets: Vec<Arc<UdpSocket>>,
    next: usize,
}

/// A sender's view of the interface sockets, refreshed when they change.
#[derive(Debug, Clone)]
pub(crate) struct InterfaceSenders {
    set: Arc<InterfaceSockets>,
    generation: u64,
    members: Arc<Members>,
    senders: Vec<UdpSender>,
}

impl InterfaceSenders {
    pub(crate) fn new(set: Arc<InterfaceSockets>) -> Self {
        Self {
            set,
            generation: 0,
            members: Arc::default(),
            senders: Vec::new(),
        }
    }

    /// The sender of the other interface socket a packet from `src` to `dst`
    /// leaves on, or `None` for the transport's own socket.
    pub(crate) fn pick(&mut self, src: Option<IpAddr>, dst: IpAddr) -> Option<&mut UdpSender> {
        let generation = self.set.generation.load(Ordering::Acquire);
        if generation != self.generation {
            self.members = self.set.members();
            self.senders = self
                .members
                .others
                .iter()
                .map(|s| s.clone().create_sender())
                .collect();
            self.generation = generation;
        }
        let k = self.members.pick(src, dst)?;
        self.senders.get_mut(k)
    }
}
