//! The sharing node: listens for other computers, keeps the device list, runs
//! pairing and transfers, and reports everything as events.
//!
//! Security model, in short:
//! - Every connection is TLS 1.3 with both sides' certificates.
//! - A device ID is derived from its certificate, so it can't be spoofed.
//! - Pairing shows a code derived from the TLS session on both screens; both
//!   users must approve. Only then is the device ID stored as trusted.
//! - Transfers are accepted only from trusted device IDs, only after the
//!   receiving user approves, and only into the folder they chose. Paths in
//!   an offer are sanitised; files are written to `.fporter-part` and renamed
//!   only after their BLAKE3 hash matches.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use fp_core::dto::{
    ConflictPolicy, Device, DeviceState, Os, PairingStarted, PickedItems, TransferDirection,
    TransferItemSummary, TransferStarted, TransferState, TransferSummary,
};
use fp_core::events::{
    self as ev, emit, DeviceEvent, DeviceLost, EventSink, PairIncoming, PairOutcome, PairResult,
    TransferConflict, TransferIncoming, TransferProgress, TransferStateChanged,
};
use fp_core::{ids, time, AppError, ErrorCode, PROTOCOL_VERSION};
use fp_store::devices::DeviceRecord;
use fp_store::Store;
use tokio::io::{AsyncReadExt, AsyncWriteExt, WriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;
use tokio_rustls::{TlsAcceptor, TlsConnector, TlsStream};
use tokio_util::sync::CancellationToken;

use crate::discovery::{Discovery, Found};
use crate::identity::{device_id_of, fingerprint_of, Identity};
use crate::paths::{keep_both_path, move_to_trash, part_path, sanitize_rel};
use crate::selection::Selection;
use crate::tls;
use crate::wire::{
    read_msg, spawn_reader, write_msg, Hello, Msg, Offer, Purpose, WireError, WireFile, WireItem,
    CHUNK,
};

pub const DEFAULT_PORT: u16 = 47800;
const PAIRING_TTL: Duration = Duration::from_secs(120);
const APPROVAL_TTL: Duration = Duration::from_secs(600);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const PROGRESS_EVERY: Duration = Duration::from_millis(100);
const MAX_FILES: usize = 200_000;

type Stream = TlsStream<TcpStream>;
type Wr = WriteHalf<Stream>;
type Rx = mpsc::Receiver<Result<Msg, WireError>>;

pub struct NodeConfig {
    /// Where the identity lives (the app data folder).
    pub data_dir: PathBuf,
    /// Where the device key is kept.
    pub key_store: crate::identity::KeyStore,
    pub store: Arc<Store>,
    pub events: Arc<dyn EventSink>,
    pub name: String,
    pub os_version: Option<String>,
    /// Preferred listening port; falls back to any free port. 0 = any.
    pub port: u16,
    /// Default save location for received files.
    pub downloads_dir: PathBuf,
    /// Advertise and browse with mDNS (off in tests).
    pub discovery: bool,
    /// Advertise this device ("Visible to nearby computers").
    pub discoverable: bool,
    /// Where Replace puts the user's existing file.
    pub trash: Trash,
}

/// Where replaced files go.
#[derive(Debug, Clone)]
pub enum Trash {
    /// The OS Trash / Recycle Bin.
    System,
    /// A plain folder (tests).
    Folder(PathBuf),
}

impl Trash {
    fn put(&self, path: &Path) -> Result<(), String> {
        match self {
            Trash::System => move_to_trash(path).map(|_| ()),
            Trash::Folder(dir) => fp_fs::trash::move_to_folder(dir, path).map(|_| ()),
        }
    }
}

#[derive(Clone)]
pub struct Node(Arc<Inner>);

struct Peer {
    name: String,
    os: Os,
    os_version: Option<String>,
    addr: SocketAddr,
    last_seen: String,
}

struct PairSlot {
    device_id: String,
    decide: Option<oneshot::Sender<bool>>,
    cancel: CancellationToken,
}

enum Decision {
    Accept(PathBuf),
    Decline,
}

type ConflictKey = (String, String);

struct Inner {
    id: Identity,
    acceptor: TlsAcceptor,
    connector: TlsConnector,
    store: Arc<Store>,
    events: Arc<dyn EventSink>,
    name: Mutex<String>,
    os_version: Option<String>,
    port: u16,
    downloads_dir: PathBuf,
    trash: Trash,
    peers: Mutex<HashMap<String, Peer>>,
    pairings: Mutex<HashMap<String, PairSlot>>,
    approvals: Mutex<HashMap<String, oneshot::Sender<Decision>>>,
    conflicts: Mutex<HashMap<ConflictKey, oneshot::Sender<(ConflictPolicy, bool)>>>,
    running: Mutex<HashMap<String, CancellationToken>>,
    selections: Mutex<HashMap<String, Arc<Selection>>>,
    sent_from: Mutex<HashMap<String, String>>,
    discovery: Mutex<Option<Discovery>>,
    visible: std::sync::atomic::AtomicBool,
    shutdown: CancellationToken,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// Names come from other computers: keep them short and printable.
fn clean_name(name: &str) -> String {
    let n: String = name.chars().filter(|c| !c.is_control()).take(64).collect();
    let n = n.trim();
    if n.is_empty() {
        "Unknown computer".into()
    } else {
        n.to_string()
    }
}

fn later(d: Duration) -> String {
    time::to_rfc3339(SystemTime::now() + d)
}

fn unreachable_err(who: &str) -> AppError {
    AppError::new(
        ErrorCode::PeerDisconnected,
        format!("Couldn't reach {who}. Check that both computers are on the same network and FilePorter is open on both."),
    )
}

fn disconnected(who: &str) -> AppError {
    AppError::new(
        ErrorCode::PeerDisconnected,
        format!("The connection to {who} was lost."),
    )
}

fn mismatch() -> AppError {
    AppError::new(
        ErrorCode::ProtocolMismatch,
        "The other computer runs a different version of FilePorter. Update both to the same version.",
    )
}

fn reject_msg(e: &AppError) -> Msg {
    Msg::Reject {
        code: e.code.as_str().to_string(),
        message: e.message.clone(),
    }
}

fn from_reject(code: &str, message: String) -> AppError {
    let code = serde_json::from_value(serde_json::Value::String(code.into()))
        .unwrap_or(ErrorCode::PeerDisconnected);
    AppError::new(code, message)
}

async fn put(wr: &mut Wr, m: &Msg, who: &str) -> Result<(), AppError> {
    write_msg(wr, m).await.map_err(|_| disconnected(who))
}

/// Write; if the connection is gone, report the reason the peer gave
/// (e.g. the receiver cancelled) rather than a bare "connection lost".
async fn put_or_why(wr: &mut Wr, msgs: &mut Rx, m: &Msg, who: &str) -> Result<(), AppError> {
    if write_msg(wr, m).await.is_ok() {
        return Ok(());
    }
    match timeout(Duration::from_millis(500), msgs.recv()).await {
        Ok(m) => Err(peer_msg(m, who).err().unwrap_or_else(|| disconnected(who))),
        Err(_) => Err(disconnected(who)),
    }
}

/// After telling the peer why we stopped, keep reading briefly so closing
/// the socket with unread data doesn't reset the connection and lose the
/// message.
async fn linger(wr: &mut Wr, msgs: &mut Rx) {
    let _ = wr.shutdown().await;
    let _ = timeout(Duration::from_secs(2), async {
        while msgs.recv().await.is_some() {}
    })
    .await;
}

struct Session {
    stream: Stream,
    peer_id: String,
    hello: Hello,
    code: String,
    /// The peer's listening address.
    addr: SocketAddr,
}

/// A failure while receiving; `tell_peer` says whether the sender still
/// needs to hear about it (not when the sender caused it).
struct Fail(AppError, bool);

impl Node {
    pub async fn start(cfg: NodeConfig) -> Result<Node, AppError> {
        let id = Identity::load(&cfg.data_dir, &cfg.key_store).map_err(|e| {
            tracing::error!(error = %e, "identity");
            AppError::internal("FilePorter couldn't set up this computer's sharing identity.")
        })?;
        let listener = match TcpListener::bind(("0.0.0.0", cfg.port)).await {
            Ok(l) => Ok(l),
            Err(_) if cfg.port != 0 => TcpListener::bind(("0.0.0.0", 0)).await,
            Err(e) => Err(e),
        }
        .map_err(|e| {
            tracing::error!(error = %e, "listen");
            AppError::internal("FilePorter couldn't start listening for other computers.")
        })?;
        let port = listener.local_addr().map(|a| a.port()).unwrap_or(0);
        let (acceptor, connector) = tls::endpoints(&id);
        tracing::info!(port, device = %id.device_id, "sharing node listening");

        let node = Node(Arc::new(Inner {
            id,
            acceptor,
            connector,
            store: cfg.store,
            events: cfg.events,
            name: Mutex::new(cfg.name),
            os_version: cfg.os_version,
            port,
            downloads_dir: cfg.downloads_dir,
            trash: cfg.trash,
            peers: Default::default(),
            pairings: Default::default(),
            approvals: Default::default(),
            conflicts: Default::default(),
            running: Default::default(),
            selections: Default::default(),
            sent_from: Default::default(),
            discovery: Default::default(),
            visible: std::sync::atomic::AtomicBool::new(cfg.discoverable),
            shutdown: CancellationToken::new(),
        }));

        let weak = Arc::downgrade(&node.0);
        let stop = node.0.shutdown.clone();
        tokio::spawn(async move {
            loop {
                let (tcp, remote) = tokio::select! {
                    _ = stop.cancelled() => break,
                    r = listener.accept() => match r {
                        Ok(x) => x,
                        Err(e) => {
                            tracing::warn!(error = %e, "accept failed");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            continue;
                        }
                    },
                };
                let Some(inner) = weak.upgrade() else { break };
                tokio::spawn(Node(inner).handle_incoming(tcp, remote));
            }
        });

        if cfg.discovery {
            if let Err(e) = node.discover_start() {
                tracing::warn!(error = %e.message, "discovery not started");
            }
        }
        Ok(node)
    }

    pub fn device_id(&self) -> &str {
        &self.0.id.device_id
    }

    pub fn port(&self) -> u16 {
        self.0.port
    }

    fn name(&self) -> String {
        lock(&self.0.name).clone()
    }

    /// Device name changed in Settings: used for new connections and
    /// re-advertised on the network at once.
    pub fn set_name(&self, name: &str) {
        *lock(&self.0.name) = name.to_string();
        if let Some(d) = lock(&self.0.discovery).as_mut() {
            if let Err(e) = d.set_name(name) {
                tracing::warn!(error = %e.message, "couldn't re-advertise the new name");
            }
        }
    }

    /// "Visible to nearby computers" setting. Hidden: not advertised, and
    /// pairing requests from new computers are refused. Trusted computers
    /// can still connect, and this computer still sees others.
    pub fn set_discoverable(&self, visible: bool) {
        self.0
            .visible
            .store(visible, std::sync::atomic::Ordering::SeqCst);
        if let Some(d) = lock(&self.0.discovery).as_mut() {
            if let Err(e) = d.set_visible(visible) {
                tracing::warn!(error = %e.message, "couldn't change visibility");
            }
        }
    }

    pub fn is_discoverable(&self) -> bool {
        self.0.visible.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn shutdown(&self) {
        self.0.shutdown.cancel();
        lock(&self.0.discovery).take();
    }

    fn emit<T: serde::Serialize>(&self, name: &str, payload: &T) {
        emit(self.0.events.as_ref(), name, payload);
    }

    fn hello(&self, purpose: Purpose) -> Msg {
        Msg::Hello(Hello {
            protocol: PROTOCOL_VERSION,
            name: self.name(),
            os: Os::current(),
            os_version: self.0.os_version.clone(),
            port: self.0.port,
            purpose,
        })
    }

    // ------------------------------------------------------------ devices

    pub fn discover_start(&self) -> Result<(), AppError> {
        let mut slot = lock(&self.0.discovery);
        if slot.is_none() {
            let weak = Arc::downgrade(&self.0);
            *slot = Some(Discovery::start(
                &self.0.id.device_id,
                &self.name(),
                Os::current(),
                self.0.port,
                self.is_discoverable(),
                move |f| {
                    if let Some(inner) = weak.upgrade() {
                        Node(inner).on_found(f);
                    }
                },
            )?);
        }
        Ok(())
    }

    fn on_found(&self, f: Found) {
        match f {
            Found::Up {
                device_id,
                name,
                os,
                addr,
            } => {
                // Keep the OS version learned over TLS, if any.
                let os_version = lock(&self.0.peers)
                    .get(&device_id)
                    .and_then(|p| p.os_version.clone());
                self.remember(&device_id, &name, os, os_version, addr);
            }
            Found::Down { device_id } => {
                if lock(&self.0.peers).remove(&device_id).is_none() {
                    return;
                }
                match self.device(&device_id) {
                    Some(d) => self.emit(ev::DEVICE_UPDATED, &DeviceEvent { device: d }),
                    None => self.emit(ev::DEVICE_LOST, &DeviceLost { device_id }),
                }
            }
        }
    }

    /// Record a sighting and tell the UI.
    fn remember(&self, id: &str, name: &str, os: Os, os_version: Option<String>, addr: SocketAddr) {
        if id == self.0.id.device_id {
            return;
        }
        let name = clean_name(name);
        let now = time::now();
        let new = lock(&self.0.peers)
            .insert(
                id.to_string(),
                Peer {
                    name: name.clone(),
                    os,
                    os_version,
                    addr,
                    last_seen: now.clone(),
                },
            )
            .is_none();
        let _ = self
            .0
            .store
            .device_seen(id, &name, Some(&addr.to_string()), &now);
        if new {
            tracing::info!(device = %id, %addr, "device found");
        }
        if let Some(d) = self.device(id) {
            let event = if new && d.state == DeviceState::New {
                ev::DEVICE_FOUND
            } else {
                ev::DEVICE_UPDATED
            };
            self.emit(event, &DeviceEvent { device: d });
        }
    }

    fn device(&self, id: &str) -> Option<Device> {
        let peer = lock(&self.0.peers).get(id).map(|p| {
            (
                p.name.clone(),
                p.os,
                p.os_version.clone(),
                p.addr,
                p.last_seen.clone(),
            )
        });
        let pairing = lock(&self.0.pairings).values().any(|s| s.device_id == id);
        let trusted = self.0.store.device_get(id).ok().flatten();
        match (trusted, peer) {
            (Some(t), p) => Some(Device {
                device_id: t.id.clone(),
                name: p.as_ref().map(|p| p.0.clone()).unwrap_or(t.name),
                os: t.os,
                os_version: t.os_version,
                state: if p.is_some() {
                    DeviceState::Trusted
                } else {
                    DeviceState::Unavailable
                },
                address: p.as_ref().map(|p| p.3.ip().to_string()).or_else(|| {
                    t.last_address
                        .and_then(|a| a.parse::<SocketAddr>().ok())
                        .map(|a| a.ip().to_string())
                }),
                last_seen_at: p.map(|p| p.4).or(t.last_seen_at),
                fingerprint: t.fingerprint,
            }),
            (None, Some((name, os, os_version, addr, seen))) => Some(Device {
                device_id: id.to_string(),
                name,
                os,
                os_version,
                state: if pairing {
                    DeviceState::Pairing
                } else {
                    DeviceState::New
                },
                address: Some(addr.ip().to_string()),
                last_seen_at: Some(seen),
                fingerprint: fingerprint_of(id),
            }),
            (None, None) => None,
        }
    }

    /// Paired devices (reachable or not) and unpaired devices seen on the
    /// network. Paired first, then by name.
    pub fn devices_list(&self) -> Vec<Device> {
        let mut ids: Vec<String> = lock(&self.0.peers).keys().cloned().collect();
        if let Ok(trusted) = self.0.store.devices_trusted() {
            ids.extend(trusted.into_iter().map(|d| d.id));
        }
        ids.sort();
        ids.dedup();
        let mut out: Vec<Device> = ids.iter().filter_map(|id| self.device(id)).collect();
        out.sort_by_key(|d| {
            let paired = matches!(d.state, DeviceState::Trusted | DeviceState::Unavailable);
            (!paired, d.name.to_lowercase())
        });
        out
    }

    fn display_name(&self, id: &str) -> String {
        lock(&self.0.peers)
            .get(id)
            .map(|p| p.name.clone())
            .or_else(|| self.0.store.device_get(id).ok().flatten().map(|d| d.name))
            .unwrap_or_else(|| "the other computer".into())
    }

    fn address_of(&self, id: &str) -> Option<SocketAddr> {
        lock(&self.0.peers).get(id).map(|p| p.addr).or_else(|| {
            self.0
                .store
                .device_get(id)
                .ok()
                .flatten()?
                .last_address?
                .parse()
                .ok()
        })
    }

    /// Fallback when discovery is blocked: connect to an address directly.
    pub async fn add_manual(&self, host: &str, port: Option<u16>) -> Result<Device, AppError> {
        let host = host.trim();
        if host.is_empty() {
            return Err(AppError::invalid_input(
                "Enter the other computer's IP address or name.",
            ));
        }
        let port = port.unwrap_or(DEFAULT_PORT);
        let not_found = || {
            AppError::new(
                ErrorCode::PeerDisconnected,
                format!("Couldn't find a computer called \"{host}\" on this network."),
            )
        };
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .map_err(|_| not_found())?
            .collect();
        // We listen on IPv4; prefer it (e.g. "localhost" may list ::1 first).
        let addr = addrs
            .iter()
            .find(|a| a.is_ipv4())
            .or(addrs.first())
            .copied()
            .ok_or_else(not_found)?;
        let sess = self.connect(addr, Purpose::Probe, host).await?;
        if sess.peer_id == self.0.id.device_id {
            return Err(AppError::invalid_input("That address is this computer."));
        }
        self.remember(
            &sess.peer_id,
            &sess.hello.name,
            sess.hello.os,
            sess.hello.os_version.clone(),
            addr,
        );
        self.device(&sess.peer_id)
            .ok_or_else(|| AppError::internal("Device list update failed."))
    }

    /// Unpair. The device stays in the list as New while it's on the network.
    pub fn forget(&self, id: &str) -> Result<(), AppError> {
        let was_trusted = self.0.store.device_forget(id)?;
        if !was_trusted {
            return Err(AppError::not_found("That computer isn't paired."));
        }
        match self.device(id) {
            Some(d) => self.emit(ev::DEVICE_UPDATED, &DeviceEvent { device: d }),
            None => self.emit(
                ev::DEVICE_LOST,
                &DeviceLost {
                    device_id: id.to_string(),
                },
            ),
        }
        Ok(())
    }

    // ---------------------------------------------------------- connections

    async fn connect(
        &self,
        addr: SocketAddr,
        purpose: Purpose,
        who: &str,
    ) -> Result<Session, AppError> {
        let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr))
            .await
            .map_err(|_| unreachable_err(who))?
            .map_err(|_| unreachable_err(who))?;
        let _ = tcp.set_nodelay(true);
        let tls = timeout(
            HANDSHAKE_TIMEOUT,
            self.0.connector.connect(tls::server_name(), tcp),
        )
        .await
        .map_err(|_| unreachable_err(who))?
        .map_err(|e| {
            tracing::warn!(error = %e, "TLS handshake failed");
            unreachable_err(who)
        })?;
        let (peer_id, code) = {
            let conn = tls.get_ref().1;
            let peer = conn
                .peer_certificates()
                .and_then(|c| c.first())
                .map(|c| device_id_of(c));
            let code = tls::pairing_code(|out, label| {
                conn.export_keying_material(out, label, None).map(|_| ())
            });
            (peer, code)
        };
        let (Some(peer_id), Some(code)) = (peer_id, code) else {
            return Err(unreachable_err(who));
        };
        let mut stream: Stream = tls.into();
        write_msg(&mut stream, &self.hello(purpose))
            .await
            .map_err(|_| unreachable_err(who))?;
        match timeout(HANDSHAKE_TIMEOUT, read_msg(&mut stream)).await {
            Ok(Ok(Msg::Hello(h))) if h.protocol == PROTOCOL_VERSION => Ok(Session {
                stream,
                peer_id,
                hello: h,
                code,
                addr,
            }),
            Ok(Ok(Msg::Hello(_))) => Err(mismatch()),
            Ok(Ok(Msg::Reject { code, message })) => Err(from_reject(&code, message)),
            _ => Err(unreachable_err(who)),
        }
    }

    async fn handle_incoming(self, tcp: TcpStream, remote: SocketAddr) {
        let _ = tcp.set_nodelay(true);
        let tls = match timeout(HANDSHAKE_TIMEOUT, self.0.acceptor.accept(tcp)).await {
            Ok(Ok(t)) => t,
            _ => {
                tracing::debug!(%remote, "incoming TLS handshake failed");
                return;
            }
        };
        let (peer_id, code) = {
            let conn = tls.get_ref().1;
            let peer = conn
                .peer_certificates()
                .and_then(|c| c.first())
                .map(|c| device_id_of(c));
            let code = tls::pairing_code(|out, label| {
                conn.export_keying_material(out, label, None).map(|_| ())
            });
            (peer, code)
        };
        let (Some(peer_id), Some(code)) = (peer_id, code) else {
            return;
        };
        let mut stream: Stream = tls.into();
        let hello = match timeout(HANDSHAKE_TIMEOUT, read_msg(&mut stream)).await {
            Ok(Ok(Msg::Hello(h))) => h,
            _ => return,
        };
        if hello.protocol != PROTOCOL_VERSION {
            let _ = write_msg(&mut stream, &reject_msg(&mismatch())).await;
            return;
        }
        if peer_id == self.0.id.device_id {
            return;
        }
        let addr = SocketAddr::new(remote.ip(), hello.port);
        match hello.purpose {
            Purpose::Probe => {
                self.remember(
                    &peer_id,
                    &hello.name,
                    hello.os,
                    hello.os_version.clone(),
                    addr,
                );
                let _ = write_msg(&mut stream, &self.hello(Purpose::Probe)).await;
            }
            Purpose::Pair if !self.is_discoverable() => {
                let e = AppError::new(
                    ErrorCode::PairingFailed,
                    "That computer is hidden from nearby computers. Turn on “Visible to nearby computers” in its Settings, then try again.",
                );
                let _ = write_msg(&mut stream, &reject_msg(&e)).await;
            }
            Purpose::Pair => {
                self.remember(
                    &peer_id,
                    &hello.name,
                    hello.os,
                    hello.os_version.clone(),
                    addr,
                );
                if write_msg(&mut stream, &self.hello(Purpose::Pair))
                    .await
                    .is_err()
                {
                    return;
                }
                let pid = ids::new_id(ids::PAIRING);
                let (rx, cancel) = self.register_pairing(&pid, &peer_id);
                let device = self.device(&peer_id);
                if let Some(device) = device {
                    self.emit(
                        ev::DEVICE_UPDATED,
                        &DeviceEvent {
                            device: device.clone(),
                        },
                    );
                    self.emit(
                        ev::PAIR_INCOMING,
                        &PairIncoming {
                            pairing_id: pid.clone(),
                            device,
                            code: code.clone(),
                            expires_at: later(PAIRING_TTL),
                        },
                    );
                }
                self.pairing_session(
                    Session {
                        stream,
                        peer_id,
                        hello,
                        code,
                        addr,
                    },
                    pid,
                    rx,
                    cancel,
                )
                .await;
            }
            Purpose::Transfer => match self.0.store.device_get(&peer_id).ok().flatten() {
                Some(dev) => {
                    if write_msg(&mut stream, &self.hello(Purpose::Transfer))
                        .await
                        .is_ok()
                    {
                        self.remember(
                            &peer_id,
                            &hello.name,
                            hello.os,
                            hello.os_version.clone(),
                            addr,
                        );
                        self.run_receive(stream, dev).await;
                    }
                }
                None => {
                    let e = AppError::new(
                        ErrorCode::NotPaired,
                        "This computer isn't paired with yours any more. Pair them again to send files.",
                    );
                    let _ = write_msg(&mut stream, &reject_msg(&e)).await;
                }
            },
        }
    }

    // ------------------------------------------------------------- pairing

    fn register_pairing(
        &self,
        pid: &str,
        device_id: &str,
    ) -> (oneshot::Receiver<bool>, CancellationToken) {
        let (tx, rx) = oneshot::channel();
        let cancel = CancellationToken::new();
        lock(&self.0.pairings).insert(
            pid.to_string(),
            PairSlot {
                device_id: device_id.to_string(),
                decide: Some(tx),
                cancel: cancel.clone(),
            },
        );
        (rx, cancel)
    }

    /// Start pairing with a device in the list. Show the returned code and
    /// ask the user to confirm it matches the other screen.
    pub async fn pair_request(&self, device_id: &str) -> Result<PairingStarted, AppError> {
        let who = self.display_name(device_id);
        let addr = self
            .address_of(device_id)
            .ok_or_else(|| AppError::not_found("That computer isn't on the network any more."))?;
        let sess = self
            .connect(addr, Purpose::Pair, &who)
            .await
            .map_err(|e| match e.code {
                ErrorCode::PeerDisconnected => AppError::new(ErrorCode::PairingFailed, e.message),
                _ => e,
            })?;
        if sess.peer_id != device_id {
            return Err(AppError::new(
                ErrorCode::PairingFailed,
                "A different computer answered at that address. Refresh the device list and try again.",
            ));
        }
        let pid = ids::new_id(ids::PAIRING);
        let started = PairingStarted {
            pairing_id: pid.clone(),
            device_id: device_id.to_string(),
            code: sess.code.clone(),
            expires_at: later(PAIRING_TTL),
        };
        let (rx, cancel) = self.register_pairing(&pid, device_id);
        if let Some(d) = self.device(device_id) {
            self.emit(ev::DEVICE_UPDATED, &DeviceEvent { device: d });
        }
        let node = self.clone();
        tokio::spawn(async move { node.pairing_session(sess, pid, rx, cancel).await });
        Ok(started)
    }

    /// The local user's verdict after comparing codes.
    pub fn pair_respond(&self, pairing_id: &str, accept: bool) -> Result<(), AppError> {
        let tx = lock(&self.0.pairings)
            .get_mut(pairing_id)
            .and_then(|s| s.decide.take())
            .ok_or_else(|| {
                AppError::new(
                    ErrorCode::PairingFailed,
                    "This pairing request has expired. Start pairing again.",
                )
            })?;
        let _ = tx.send(accept);
        Ok(())
    }

    pub fn pair_cancel(&self, pairing_id: &str) {
        if let Some(s) = lock(&self.0.pairings).get(pairing_id) {
            s.cancel.cancel();
        }
    }

    async fn pairing_session(
        &self,
        sess: Session,
        pid: String,
        mut rx: oneshot::Receiver<bool>,
        cancel: CancellationToken,
    ) {
        let Session {
            stream,
            peer_id,
            hello,
            addr,
            ..
        } = sess;
        let who = clean_name(&hello.name);
        let (rd, mut wr) = tokio::io::split(stream);
        let mut msgs = spawn_reader(rd);
        let deadline = tokio::time::sleep(PAIRING_TTL);
        tokio::pin!(deadline);
        let (mut local, mut remote) = (None::<bool>, None::<bool>);

        let (outcome, error) = loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    let _ = write_msg(&mut wr, &Msg::PairDecision { accept: false }).await;
                    break (PairOutcome::Rejected, None);
                }
                r = &mut rx, if local.is_none() => {
                    let v = r.unwrap_or(false);
                    local = Some(v);
                    if write_msg(&mut wr, &Msg::PairDecision { accept: v }).await.is_err() {
                        break (PairOutcome::Failed, Some(AppError::new(ErrorCode::PairingFailed, format!("The connection to {who} was lost."))));
                    }
                    if !v {
                        break (PairOutcome::Rejected, None);
                    }
                }
                m = msgs.recv(), if remote.is_none() => match m {
                    Some(Ok(Msg::PairDecision { accept })) => {
                        remote = Some(accept);
                        if !accept {
                            break (PairOutcome::Rejected, None);
                        }
                    }
                    _ => break (PairOutcome::Failed, Some(AppError::new(ErrorCode::PairingFailed, format!("{who} stopped responding.")))),
                },
                _ = &mut deadline => break (PairOutcome::TimedOut, None),
            }
            if local == Some(true) && remote == Some(true) {
                break (PairOutcome::Approved, None);
            }
        };
        let _ = wr.shutdown().await;
        lock(&self.0.pairings).remove(&pid);

        let (outcome, error) = if outcome == PairOutcome::Approved {
            let now = time::now();
            let rec = DeviceRecord {
                id: peer_id.clone(),
                name: who.clone(),
                os: hello.os,
                os_version: hello.os_version.clone(),
                fingerprint: fingerprint_of(&peer_id),
                trusted_at: now.clone(),
                last_seen_at: Some(now),
                last_address: Some(addr.to_string()),
            };
            match self.0.store.device_trust(&rec) {
                Ok(()) => (outcome, None),
                Err(e) => (PairOutcome::Failed, Some(AppError::from(e))),
            }
        } else {
            (outcome, error)
        };
        tracing::info!(?outcome, peer = %peer_id, "pairing finished");
        self.emit(
            ev::PAIR_RESULT,
            &PairResult {
                pairing_id: pid,
                device_id: peer_id.clone(),
                outcome,
                error,
            },
        );
        if let Some(d) = self.device(&peer_id) {
            self.emit(ev::DEVICE_UPDATED, &DeviceEvent { device: d });
        }
    }

    // ------------------------------------------------------- transfer state

    fn track(&self, tid: &str) -> CancellationToken {
        let t = CancellationToken::new();
        lock(&self.0.running).insert(tid.to_string(), t.clone());
        t
    }

    fn set_state(&self, tid: &str, state: TransferState, verified: bool, error: Option<AppError>) {
        if let Err(e) = self
            .0
            .store
            .transfer_set_state(tid, state, verified, error.as_ref())
        {
            tracing::error!(error = %e, "transfer state not saved");
        }
        self.emit(
            ev::TRANSFER_STATE,
            &TransferStateChanged {
                transfer_id: tid.to_string(),
                state,
                error,
            },
        );
    }

    fn finish(&self, tid: &str, res: Result<(), AppError>) {
        let (state, verified, err) = match res {
            Ok(()) => (TransferState::Completed, true, None),
            Err(e) => {
                let s = match e.code {
                    ErrorCode::Cancelled => TransferState::Cancelled,
                    ErrorCode::TransferDeclined => TransferState::Declined,
                    _ => TransferState::Failed,
                };
                (s, false, Some(e))
            }
        };
        tracing::info!(transfer = tid, ?state, "transfer finished");
        self.set_state(tid, state, verified, err);
        lock(&self.0.running).remove(tid);
    }

    /// Cancel a transfer in either direction. Idempotent.
    pub fn transfer_cancel(&self, tid: &str) {
        if let Some(t) = lock(&self.0.running).get(tid) {
            t.cancel();
        }
    }

    // --------------------------------------------------------------- sending

    pub fn add_selection(&self, sel: Selection) -> PickedItems {
        let id = ids::new_id("sel");
        let picked = PickedItems {
            selection_id: Some(id.clone()),
            items: sel.items.clone(),
            total_bytes: sel.total_bytes,
        };
        lock(&self.0.selections).insert(id, Arc::new(sel));
        picked
    }

    pub async fn send(
        &self,
        device_id: &str,
        selection_id: &str,
    ) -> Result<TransferStarted, AppError> {
        let sel = lock(&self.0.selections)
            .get(selection_id)
            .cloned()
            .ok_or_else(|| AppError::not_found("Pick the files to send again."))?;
        let dev = self.0.store.device_get(device_id)?.ok_or_else(|| {
            AppError::new(
                ErrorCode::NotPaired,
                "Pair with this computer before sending files to it.",
            )
        })?;
        let tid = ids::new_id(ids::TRANSFER);
        self.0.store.transfer_insert(&TransferSummary {
            transfer_id: tid.clone(),
            direction: TransferDirection::Sent,
            device_id: dev.id.clone(),
            device_name: self.display_name(&dev.id),
            title: sel.title(),
            file_count: sel.files.len() as u32,
            total_bytes: sel.total_bytes,
            state: TransferState::Queued,
            verified: false,
            started_at: time::now(),
            finished_at: None,
            error: None,
        })?;
        lock(&self.0.sent_from).insert(tid.clone(), selection_id.to_string());
        if let Err(e) = self.0.store.transfer_set_source(&tid, &sel.roots) {
            tracing::warn!(error = %e, "couldn't save what was sent (Retry after restart won't work)");
        }
        let token = self.track(&tid);
        let node = self.clone();
        let id = tid.clone();
        tokio::spawn(async move {
            let res = node.do_send(&id, &dev, &sel, &token).await;
            node.finish(&id, res);
        });
        Ok(TransferStarted { transfer_id: tid })
    }

    /// Send the same files again (from the beginning), as a new transfer.
    pub async fn retry(&self, tid: &str) -> Result<TransferStarted, AppError> {
        let t = self
            .0
            .store
            .transfer_get(tid)?
            .ok_or_else(|| AppError::not_found("That transfer no longer exists."))?;
        if t.direction != TransferDirection::Sent {
            return Err(AppError::invalid_input(
                "Only the sender can retry a transfer.",
            ));
        }
        let in_memory = lock(&self.0.sent_from)
            .get(tid)
            .cloned()
            .filter(|sel| lock(&self.0.selections).contains_key(sel));
        let sel = match in_memory {
            Some(sel) => sel,
            // After a restart: rebuild from what was picked, as it is now.
            None => {
                let roots = self
                    .0
                    .store
                    .transfer_source(tid)?
                    .filter(|r| !r.is_empty())
                    .ok_or_else(|| AppError::not_found("Pick the files again to resend them."))?;
                let rebuilt = Selection::build(&roots)?;
                self.add_selection(rebuilt).selection_id.unwrap_or_default()
            }
        };
        self.send(&t.device_id, &sel).await
    }

    /// Wait for the next message from the peer, or local cancel.
    async fn next(
        &self,
        msgs: &mut Rx,
        wr: &mut Wr,
        token: &CancellationToken,
        who: &str,
    ) -> Result<Msg, AppError> {
        tokio::select! {
            _ = token.cancelled() => {
                let _ = write_msg(wr, &Msg::Cancel).await;
                Err(AppError::cancelled())
            }
            m = msgs.recv() => peer_msg(m, who),
        }
    }

    async fn do_send(
        &self,
        tid: &str,
        dev: &DeviceRecord,
        sel: &Selection,
        token: &CancellationToken,
    ) -> Result<(), AppError> {
        self.set_state(tid, TransferState::Connecting, false, None);
        let who = self.display_name(&dev.id);
        let addr = self.address_of(&dev.id).ok_or_else(|| {
            AppError::new(
                ErrorCode::PeerDisconnected,
                format!("{who} isn't available right now."),
            )
        })?;
        let sess = tokio::select! {
            _ = token.cancelled() => return Err(AppError::cancelled()),
            r = self.connect(addr, Purpose::Transfer, &who) => r?,
        };
        // The pin: whoever answered must hold the paired device's key.
        if sess.peer_id != dev.id {
            return Err(AppError::new(
                ErrorCode::NotPaired,
                format!("The computer answering at {who}'s address isn't the one you paired with, so nothing was sent."),
            ));
        }
        let (rd, mut wr) = tokio::io::split(sess.stream);
        let mut msgs = spawn_reader(rd);

        let offer = Offer {
            transfer_id: tid.to_string(),
            title: sel.title(),
            items: sel
                .items
                .iter()
                .map(|i| WireItem {
                    name: i.name.clone(),
                    is_folder: i.is_folder,
                    file_count: i.file_count,
                    size_bytes: i.size_bytes,
                })
                .collect(),
            files: sel
                .files
                .iter()
                .enumerate()
                .map(|(i, f)| WireFile {
                    id: i as u32,
                    rel_path: f.rel.clone(),
                    size_bytes: f.size,
                })
                .collect(),
        };
        put(&mut wr, &Msg::Offer(offer), &who).await?;
        self.set_state(tid, TransferState::AwaitingApproval, false, None);

        match self.next(&mut msgs, &mut wr, token, &who).await? {
            Msg::OfferReply { accept: true } => {}
            Msg::OfferReply { accept: false } => {
                return Err(AppError::new(
                    ErrorCode::TransferDeclined,
                    format!("{who} declined the transfer."),
                ))
            }
            _ => return Err(mismatch()),
        }
        let skip: HashSet<u32> = match self.next(&mut msgs, &mut wr, token, &who).await? {
            Msg::Plan { skip } => skip.into_iter().collect(),
            _ => return Err(mismatch()),
        };
        self.set_state(tid, TransferState::Transferring, false, None);

        let planned: Vec<(u32, &crate::selection::SelFile)> = sel
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| (i as u32, f))
            .filter(|(i, _)| !skip.contains(i))
            .collect();
        let mut prog = Progress::new(
            tid,
            &dev.id,
            planned.iter().map(|(_, f)| f.size).sum(),
            planned.len() as u32,
        );
        let mut unreadable = 0usize;
        let mut buf = vec![0u8; CHUNK];

        for (id, f) in &planned {
            check_peer(&mut msgs, &who)?;
            if token.is_cancelled() {
                let _ = write_msg(&mut wr, &Msg::Cancel).await;
                return Err(AppError::cancelled());
            }
            let mut file = match tokio::fs::File::open(&f.abs).await {
                Ok(fh) => fh,
                Err(e) => {
                    tracing::warn!(error = %e, "file to send can't be opened");
                    unreadable += 1;
                    put_or_why(&mut wr, &mut msgs, &Msg::FileFailed { id: *id }, &who).await?;
                    prog.file_done(self);
                    continue;
                }
            };
            put_or_why(&mut wr, &mut msgs, &Msg::FileStart { id: *id }, &who).await?;
            let mut hasher = blake3::Hasher::new();
            let mut read_ok = true;
            loop {
                let n = match file.read(&mut buf).await {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) => {
                        tracing::warn!(error = %e, "file to send couldn't be read");
                        read_ok = false;
                        break;
                    }
                };
                hasher.update(&buf[..n]);
                put_or_why(&mut wr, &mut msgs, &Msg::Chunk(buf[..n].to_vec()), &who).await?;
                prog.add(self, n as u64, &f.rel);
                if token.is_cancelled() {
                    let _ = write_msg(&mut wr, &Msg::Cancel).await;
                    return Err(AppError::cancelled());
                }
                check_peer(&mut msgs, &who)?;
            }
            // A failed read sends a hash that can't match, so the receiver
            // discards the partial file.
            let hash = if read_ok {
                *hasher.finalize().as_bytes()
            } else {
                [0u8; 32]
            };
            put_or_why(&mut wr, &mut msgs, &Msg::FileEnd { blake3: hash }, &who).await?;
            prog.file_done(self);
        }
        put_or_why(&mut wr, &mut msgs, &Msg::AllSent, &who).await?;
        prog.emit_now(self);
        self.set_state(tid, TransferState::Verifying, false, None);

        let failed = match self.next(&mut msgs, &mut wr, token, &who).await? {
            Msg::Done { failed } => failed.len(),
            _ => return Err(mismatch()),
        };
        let _ = wr.shutdown().await;
        let bad = failed.max(unreadable);
        if bad > 0 {
            return Err(AppError::new(
                ErrorCode::IntegrityFailed,
                format!(
                    "{bad} of {} files didn't arrive intact. Try sending again.",
                    planned.len()
                ),
            ));
        }
        Ok(())
    }

    // ------------------------------------------------------------- receiving

    /// Accept an incoming transfer into `dest` (a granted folder or Downloads).
    pub fn transfer_accept(&self, tid: &str, dest: PathBuf) -> Result<(), AppError> {
        let tx = lock(&self.0.approvals).remove(tid).ok_or_else(|| {
            AppError::not_found("This transfer is no longer waiting for an answer.")
        })?;
        let _ = tx.send(Decision::Accept(dest));
        Ok(())
    }

    /// Idempotent.
    pub fn transfer_decline(&self, tid: &str) {
        if let Some(tx) = lock(&self.0.approvals).remove(tid) {
            let _ = tx.send(Decision::Decline);
        }
    }

    pub fn resolve_conflict(
        &self,
        tid: &str,
        item_id: &str,
        choice: ConflictPolicy,
        apply_to_all: bool,
    ) -> Result<(), AppError> {
        let tx = lock(&self.0.conflicts)
            .remove(&(tid.to_string(), item_id.to_string()))
            .ok_or_else(|| AppError::not_found("This conflict was already answered."))?;
        let _ = tx.send((choice, apply_to_all));
        Ok(())
    }

    pub fn downloads_dir(&self) -> &Path {
        &self.0.downloads_dir
    }

    async fn run_receive(&self, stream: Stream, dev: DeviceRecord) {
        let who = self.display_name(&dev.id);
        let (rd, mut wr) = tokio::io::split(stream);
        let mut msgs = spawn_reader(rd);
        let offer = match timeout(HANDSHAKE_TIMEOUT, msgs.recv()).await {
            Ok(Some(Ok(Msg::Offer(o)))) => o,
            _ => return,
        };
        let files = match validate_offer(&offer) {
            Ok(f)
                if self
                    .0
                    .store
                    .transfer_get(&offer.transfer_id)
                    .ok()
                    .flatten()
                    .is_none() =>
            {
                f
            }
            _ => {
                let e = AppError::invalid_input(
                    "The transfer request was malformed, so it was refused.",
                );
                let _ = write_msg(&mut wr, &reject_msg(&e)).await;
                return;
            }
        };
        let tid = offer.transfer_id.clone();
        let total: u64 = offer
            .files
            .iter()
            .map(|f| f.size_bytes)
            .fold(0, u64::saturating_add);
        let items: Vec<TransferItemSummary> = offer
            .items
            .iter()
            .map(|i| TransferItemSummary {
                name: clean_name(&i.name),
                is_folder: i.is_folder,
                file_count: i.file_count,
                size_bytes: i.size_bytes,
            })
            .collect();
        if let Err(e) = self.0.store.transfer_insert(&TransferSummary {
            transfer_id: tid.clone(),
            direction: TransferDirection::Received,
            device_id: dev.id.clone(),
            device_name: who.clone(),
            title: crate::selection::title_of(&items),
            file_count: offer.files.len() as u32,
            total_bytes: total,
            state: TransferState::AwaitingApproval,
            verified: false,
            started_at: time::now(),
            finished_at: None,
            error: None,
        }) {
            tracing::error!(error = %e, "incoming transfer not recorded");
            return;
        }
        let token = self.track(&tid);
        let res = self
            .receive_inner(
                &tid, &dev, &who, &offer, items, total, files, &mut wr, &mut msgs, &token,
            )
            .await;
        let res = match res {
            Ok(()) => Ok(()),
            Err(Fail(e, tell_peer)) => {
                if tell_peer {
                    let m = if e.code == ErrorCode::Cancelled {
                        Msg::Cancel
                    } else {
                        reject_msg(&e)
                    };
                    let _ = write_msg(&mut wr, &m).await;
                    linger(&mut wr, &mut msgs).await;
                }
                Err(e)
            }
        };
        let _ = wr.shutdown().await;
        self.finish(&tid, res);
    }

    /// Make every file in `batch` durable with one flush, then put each in
    /// place. A file only ever appears under its real name after it matched
    /// the sender's hash and reached the disk.
    async fn commit(
        &self,
        batch: &mut Batch,
        choices: &HashMap<u32, ConflictPolicy>,
        failed: &mut Vec<u32>,
    ) {
        if batch.files.is_empty() {
            return;
        }
        let synced = match batch.last.take() {
            Some(f) => full_sync(f).await,
            None => Ok(()),
        };
        batch.bytes = 0;
        for v in std::mem::take(&mut batch.files) {
            if let Err(e) = &synced {
                tracing::warn!(error = %e, "received files couldn't be flushed to disk");
                let _ = std::fs::remove_file(&v.part);
                failed.push(v.id);
                continue;
            }
            let exists = std::fs::symlink_metadata(&v.target).is_ok();
            let replace = exists
                && choices.get(&v.id) == Some(&ConflictPolicy::Replace)
                && !v.target.is_dir();
            // Replace = the user's file goes to the Trash first. If
            // that fails, keep both rather than lose anything.
            let trashed = replace && {
                let (t, trash) = (v.target.clone(), self.0.trash.clone());
                match tokio::task::spawn_blocking(move || trash.put(&t)).await {
                    Ok(Ok(())) => true,
                    other => {
                        tracing::warn!(
                            ?other,
                            "couldn't move the replaced file to the Trash; keeping both"
                        );
                        false
                    }
                }
            };
            let final_path = if exists && !trashed {
                keep_both_path(&v.target)
            } else {
                v.target.clone()
            };
            if let Err(e) = std::fs::rename(&v.part, &final_path) {
                tracing::warn!(error = %e, "received file couldn't be put in place");
                let _ = std::fs::remove_file(&v.part);
                failed.push(v.id);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn receive_inner(
        &self,
        tid: &str,
        dev: &DeviceRecord,
        who: &str,
        offer: &Offer,
        items: Vec<TransferItemSummary>,
        total: u64,
        files: Vec<PathBuf>,
        wr: &mut Wr,
        msgs: &mut Rx,
        token: &CancellationToken,
    ) -> Result<(), Fail> {
        let device = self.device(&dev.id).unwrap_or_else(|| Device {
            device_id: dev.id.clone(),
            name: who.to_string(),
            os: dev.os,
            os_version: dev.os_version.clone(),
            state: DeviceState::Trusted,
            address: None,
            last_seen_at: dev.last_seen_at.clone(),
            fingerprint: dev.fingerprint.clone(),
        });
        let (tx, rx) = oneshot::channel();
        lock(&self.0.approvals).insert(tid.to_string(), tx);
        self.emit(
            ev::TRANSFER_INCOMING,
            &TransferIncoming {
                transfer_id: tid.to_string(),
                device,
                items,
                file_count: offer.files.len() as u32,
                total_bytes: total,
                default_dest: self.0.downloads_dir.to_string_lossy().into_owned(),
            },
        );

        let decision = tokio::select! {
            d = rx => d.unwrap_or(Decision::Decline),
            _ = token.cancelled() => Decision::Decline,
            _ = tokio::time::sleep(APPROVAL_TTL) => Decision::Decline,
            m = msgs.recv() => {
                lock(&self.0.approvals).remove(tid);
                return Err(Fail(peer_msg(m, who).err().unwrap_or_else(mismatch), false));
            }
        };
        lock(&self.0.approvals).remove(tid);
        let dest = match decision {
            Decision::Decline => {
                let _ = write_msg(wr, &Msg::OfferReply { accept: false }).await;
                return Err(Fail(
                    AppError::new(ErrorCode::TransferDeclined, "You declined this transfer."),
                    false,
                ));
            }
            Decision::Accept(d) => d,
        };
        let io = |e: std::io::Error| Fail(AppError::from_io(&e), true);
        std::fs::create_dir_all(&dest).map_err(io)?;
        let dest = std::fs::canonicalize(&dest).map_err(io)?;
        put(wr, &Msg::OfferReply { accept: true }, who)
            .await
            .map_err(|e| Fail(e, false))?;

        // Conflicts are settled before any data moves.
        let mut choices: HashMap<u32, ConflictPolicy> = HashMap::new();
        let mut skip = Vec::new();
        let mut for_all: Option<ConflictPolicy> = None;
        for (f, rel) in offer.files.iter().zip(&files) {
            let Ok(meta) = std::fs::symlink_metadata(dest.join(rel)) else {
                continue;
            };
            let choice = match for_all {
                Some(c) => c,
                None => {
                    let item_id = format!("item-{}", f.id);
                    let key = (tid.to_string(), item_id.clone());
                    let (ctx, crx) = oneshot::channel();
                    lock(&self.0.conflicts).insert(key.clone(), ctx);
                    self.emit(
                        ev::TRANSFER_CONFLICT,
                        &TransferConflict {
                            transfer_id: tid.to_string(),
                            item_id,
                            name: f.rel_path.clone(),
                            incoming_size_bytes: f.size_bytes,
                            existing_size_bytes: meta.len(),
                            existing_modified_at: meta.modified().ok().map(time::to_rfc3339),
                        },
                    );
                    let answer = tokio::select! {
                        r = crx => r.ok(),
                        _ = token.cancelled() => None,
                        m = msgs.recv() => {
                            lock(&self.0.conflicts).remove(&key);
                            return Err(Fail(peer_msg(m, who).err().unwrap_or_else(mismatch), false));
                        }
                    };
                    lock(&self.0.conflicts).remove(&key);
                    let Some((c, all)) = answer else {
                        return Err(Fail(AppError::cancelled(), true));
                    };
                    if all {
                        for_all = Some(c);
                    }
                    c
                }
            };
            match choice {
                ConflictPolicy::Skip => skip.push(f.id),
                // A folder in the way can't be replaced by a file.
                ConflictPolicy::Replace if meta.is_dir() => {
                    choices.insert(f.id, ConflictPolicy::KeepBoth);
                }
                c => {
                    choices.insert(f.id, c);
                }
            }
        }
        put(wr, &Msg::Plan { skip: skip.clone() }, who)
            .await
            .map_err(|e| Fail(e, false))?;
        self.set_state(tid, TransferState::Transferring, false, None);

        let by_id: HashMap<u32, (&WireFile, &PathBuf)> = offer
            .files
            .iter()
            .zip(&files)
            .map(|(f, p)| (f.id, (f, p)))
            .collect();
        let skip: HashSet<u32> = skip.into_iter().collect();
        let planned: Vec<&WireFile> = offer
            .files
            .iter()
            .filter(|f| !skip.contains(&f.id))
            .collect();
        let mut prog = Progress::new(
            tid,
            &dev.id,
            planned.iter().map(|f| f.size_bytes).sum(),
            planned.len() as u32,
        );
        let mut failed: Vec<u32> = Vec::new();
        let mut cur: Option<Incoming> = None;
        let protocol = |cur: &mut Option<Incoming>| {
            discard(cur);
            Fail(mismatch(), true)
        };
        // Verified files waiting for one shared flush to disk before they're
        // put in place (see `commit`).
        let mut batch = Batch::default();

        let outcome: Result<(), Fail> = async {
        loop {
            let m = tokio::select! {
                _ = token.cancelled() => {
                    discard(&mut cur);
                    return Err(Fail(AppError::cancelled(), true));
                }
                m = msgs.recv() => m,
            };
            match m {
                Some(Ok(Msg::FileStart { id })) => {
                    let Some((wf, rel)) = by_id
                        .get(&id)
                        .filter(|_| !skip.contains(&id) && cur.is_none())
                    else {
                        return Err(protocol(&mut cur));
                    };
                    let target = dest.join(rel);
                    let parent = target.parent().unwrap_or(&dest).to_path_buf();
                    std::fs::create_dir_all(&parent).map_err(io)?;
                    // Never write outside the chosen folder, even through a
                    // symlinked folder that was already there.
                    if !std::fs::canonicalize(&parent)
                        .map(|p| p.starts_with(&dest))
                        .unwrap_or(false)
                    {
                        return Err(Fail(AppError::new(ErrorCode::PathNotAllowed, "A file in this transfer would have been saved outside the folder you chose, so the transfer was stopped."), true));
                    }
                    let part = part_path(&target);
                    let file = tokio::fs::File::create(&part).await.map_err(io)?;
                    cur = Some(Incoming {
                        id,
                        target,
                        part,
                        file,
                        hasher: blake3::Hasher::new(),
                        written: 0,
                        expected: wf.size_bytes,
                    });
                }
                Some(Ok(Msg::Chunk(data))) => {
                    let Some(c) = cur.as_mut() else {
                        return Err(protocol(&mut cur));
                    };
                    // Never write more than the user approved.
                    if c.written + data.len() as u64 > c.expected {
                        return Err(protocol(&mut cur));
                    }
                    if let Err(e) = c.file.write_all(&data).await {
                        discard(&mut cur);
                        return Err(io(e));
                    }
                    c.hasher.update(&data);
                    c.written += data.len() as u64;
                    let name = by_id
                        .get(&c.id)
                        .map(|(f, _)| f.rel_path.clone())
                        .unwrap_or_default();
                    prog.add(self, data.len() as u64, &name);
                }
                Some(Ok(Msg::FileEnd { blake3 })) => {
                    let Some(mut c) = cur.take() else {
                        return Err(protocol(&mut cur));
                    };
                    let flushed = match c.file.flush().await {
                        Ok(()) => light_sync(&c.file).await,
                        Err(e) => Err(e),
                    };
                    let ok = flushed.is_ok()
                        && c.written == c.expected
                        && c.hasher.finalize().as_bytes() == &blake3;
                    if ok {
                        batch.bytes += c.written;
                        batch.files.push(Verified { id: c.id, target: c.target, part: c.part });
                        batch.last = Some(c.file);
                        if batch.files.len() >= BATCH_FILES || batch.bytes >= BATCH_BYTES {
                            self.commit(&mut batch, &choices, &mut failed).await;
                        }
                    } else {
                        drop(c.file);
                        tracing::warn!(file = c.id, "received file failed verification");
                        let _ = std::fs::remove_file(&c.part);
                        failed.push(c.id);
                    }
                    prog.file_done(self);
                }
                Some(Ok(Msg::FileFailed { id })) => {
                    failed.push(id);
                    prog.file_done(self);
                }
                Some(Ok(Msg::AllSent)) => {
                    if cur.is_some() {
                        return Err(protocol(&mut cur));
                    }
                    self.commit(&mut batch, &choices, &mut failed).await;
                    self.set_state(tid, TransferState::Verifying, false, None);
                    put(
                        wr,
                        &Msg::Done {
                            failed: failed.clone(),
                        },
                        who,
                    )
                    .await
                    .map_err(|e| Fail(e, false))?;
                    prog.emit_now(self);
                    break;
                }
                other => {
                    discard(&mut cur);
                    let e = match other {
                        Some(Ok(Msg::Cancel))
                        | Some(Ok(Msg::Reject { .. }))
                        | None
                        | Some(Err(_)) => peer_msg(other, who)
                            .err()
                            .unwrap_or_else(|| disconnected(who)),
                        _ => return Err(Fail(mismatch(), true)),
                    };
                    return Err(Fail(e, false));
                }
            }
        }
        Ok(())
        }
        .await;
        // Files already verified are kept even if the transfer then stopped,
        // as they were before batching.
        self.commit(&mut batch, &choices, &mut failed).await;
        outcome?;
        if failed.is_empty() {
            Ok(())
        } else {
            Err(Fail(
                AppError::new(
                    ErrorCode::IntegrityFailed,
                    format!("{} of {} files didn't arrive intact and weren't saved. Ask the sender to try again.", failed.len(), planned.len()),
                ),
                false,
            ))
        }
    }
}

struct Incoming {
    id: u32,
    target: PathBuf,
    part: PathBuf,
    file: tokio::fs::File,
    hasher: blake3::Hasher,
    written: u64,
    expected: u64,
}

/// Flush a received file in groups: up to this many files or bytes share one
/// full disk flush. Flushing each 4 KB file on its own capped transfers at
/// ~200 files/s on macOS (each full flush is ~5 ms).
const BATCH_FILES: usize = 256;
const BATCH_BYTES: u64 = 64 * 1024 * 1024;

/// A received file that matched its hash, waiting to be put in place.
struct Verified {
    id: u32,
    target: PathBuf,
    part: PathBuf,
}

#[derive(Default)]
struct Batch {
    files: Vec<Verified>,
    bytes: u64,
    /// The newest file's handle, used for the batch's full flush.
    last: Option<tokio::fs::File>,
}

/// Per-file step of the two-step flush.
/// macOS: plain `fsync` hands the file's data to the drive (cheap); the
/// batch's `F_FULLFSYNC` then empties the drive's cache for all of them.
/// Linux: nothing here; the batch's `syncfs` writes every file at once.
/// Elsewhere (Windows): a full flush per file, as before.
async fn light_sync(f: &tokio::fs::File) -> std::io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        use std::os::fd::AsRawFd;
        let std = f.try_clone().await?.into_std().await;
        return tokio::task::spawn_blocking(move || {
            // SAFETY: `std` owns a valid descriptor for the whole call.
            if unsafe { libc::fsync(std.as_raw_fd()) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        })
        .await
        .map_err(std::io::Error::other)?;
    }
    #[cfg(target_os = "linux")]
    {
        let _ = f;
        return Ok(());
    }
    #[allow(unreachable_code)]
    f.sync_all().await
}

/// Batch step of the two-step flush; see [`light_sync`].
async fn full_sync(f: tokio::fs::File) -> std::io::Result<()> {
    #[cfg(target_vendor = "apple")]
    {
        // std's sync_all is F_FULLFSYNC on Apple platforms.
        return f.sync_all().await;
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let std = f.into_std().await;
        return tokio::task::spawn_blocking(move || {
            // SAFETY: `std` owns a valid descriptor for the whole call.
            if unsafe { libc::syncfs(std.as_raw_fd()) } == 0 {
                Ok(())
            } else {
                Err(std::io::Error::last_os_error())
            }
        })
        .await
        .map_err(std::io::Error::other)?;
    }
    #[allow(unreachable_code)]
    {
        drop(f);
        Ok(())
    }
}

fn discard(cur: &mut Option<Incoming>) {
    if let Some(c) = cur.take() {
        drop(c.file);
        let _ = std::fs::remove_file(&c.part);
    }
}

/// Turn what the peer sent into the next message or the reason it ended.
fn peer_msg(m: Option<Result<Msg, WireError>>, who: &str) -> Result<Msg, AppError> {
    match m {
        Some(Ok(Msg::Cancel)) => Err(AppError::new(
            ErrorCode::Cancelled,
            format!("{who} cancelled the transfer."),
        )),
        Some(Ok(Msg::Reject { code, message })) => Err(from_reject(&code, message)),
        Some(Ok(m)) => Ok(m),
        _ => Err(disconnected(who)),
    }
}

/// Non-blocking check for a cancel or error from the peer mid-stream.
fn check_peer(msgs: &mut Rx, who: &str) -> Result<(), AppError> {
    match msgs.try_recv() {
        Ok(m) => peer_msg(Some(m), who).map(|_| ()),
        Err(mpsc::error::TryRecvError::Empty) => Ok(()),
        Err(mpsc::error::TryRecvError::Disconnected) => Err(disconnected(who)),
    }
}

/// Sanitised relative paths, one per file, or Err if the offer is unsafe.
fn validate_offer(o: &Offer) -> Result<Vec<PathBuf>, ()> {
    let id_ok = o.transfer_id.len() <= 64
        && o.transfer_id.starts_with("tx-")
        && o.transfer_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !id_ok || o.files.is_empty() || o.files.len() > MAX_FILES || o.items.len() > MAX_FILES {
        return Err(());
    }
    let mut ids = HashSet::new();
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(o.files.len());
    for f in &o.files {
        let p = sanitize_rel(&f.rel_path).ok_or(())?;
        // Two entries mapping to one file (e.g. "a:b" and "a_b") would race.
        if !ids.insert(f.id) || !seen.insert(p.to_string_lossy().to_lowercase()) {
            return Err(());
        }
        out.push(p);
    }
    Ok(out)
}

struct Progress {
    tid: String,
    device_id: String,
    total: u64,
    file_count: u32,
    bytes: u64,
    files: u32,
    started: Instant,
    last: Option<Instant>,
    current: Option<String>,
}

impl Progress {
    fn new(tid: &str, device_id: &str, total: u64, file_count: u32) -> Self {
        Self {
            tid: tid.into(),
            device_id: device_id.into(),
            total,
            file_count,
            bytes: 0,
            files: 0,
            started: Instant::now(),
            last: None,
            current: None,
        }
    }

    fn add(&mut self, node: &Node, n: u64, item: &str) {
        self.bytes += n;
        if self.current.as_deref() != Some(item) {
            self.current = Some(item.to_string());
        }
        if self.last.is_none_or(|l| l.elapsed() >= PROGRESS_EVERY) {
            self.emit_now(node);
        }
    }

    fn file_done(&mut self, node: &Node) {
        self.files += 1;
        if self.last.is_none_or(|l| l.elapsed() >= PROGRESS_EVERY) {
            self.emit_now(node);
        }
    }

    fn emit_now(&mut self, node: &Node) {
        self.last = Some(Instant::now());
        let secs = self.started.elapsed().as_secs_f64();
        node.emit(
            ev::TRANSFER_PROGRESS,
            &TransferProgress {
                transfer_id: self.tid.clone(),
                device_id: self.device_id.clone(),
                bytes_done: self.bytes,
                total_bytes: self.total,
                files_done: self.files,
                file_count: self.file_count,
                bytes_per_second: (secs > 0.2).then(|| (self.bytes as f64 / secs) as u64),
                current_item: self.current.clone(),
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn offer(paths: &[&str]) -> Offer {
        Offer {
            transfer_id: "tx-123".into(),
            title: "t".into(),
            items: vec![],
            files: paths
                .iter()
                .enumerate()
                .map(|(i, p)| WireFile {
                    id: i as u32,
                    rel_path: p.to_string(),
                    size_bytes: 1,
                })
                .collect(),
        }
    }

    #[test]
    fn offers_with_unsafe_or_colliding_paths_are_refused() {
        assert!(validate_offer(&offer(&["a/b.txt", "c.txt"])).is_ok());
        assert!(validate_offer(&offer(&["../evil"])).is_err());
        assert!(validate_offer(&offer(&["/etc/passwd"])).is_err());
        assert!(
            validate_offer(&offer(&["a:b", "a_b"])).is_err(),
            "collide after sanitising"
        );
        assert!(
            validate_offer(&offer(&["A.txt", "a.txt"])).is_err(),
            "collide on case-insensitive disks"
        );
        assert!(validate_offer(&offer(&[])).is_err());
        let mut o = offer(&["x"]);
        o.transfer_id = "../../x".into();
        assert!(validate_offer(&o).is_err());
    }
}
