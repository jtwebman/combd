//! The wire between fleet nodes: one hub thread runs every peer connection on
//! one `mio` poll, with mutual TLS.
//!
//! Each node has a certificate for `node<N>.combd`, signed by the fleet's CA
//! (`make_certs`). A node accepts a connection only from a client with a
//! certificate from that CA, and checks the server it dials against the exact
//! name `node<N>.combd`, so no node can pass itself off as another.
//! Without certificates, a node refuses to join a fleet unless
//! `COMBD_WIRE_INSECURE=1` asks for plain TCP.
//!
//! Frames (`fleet::Frame`) go in both directions on a connection: forwards
//! and peer calls out, replies back. If a connection breaks, every request
//! waiting on it gets a 503 at once, and every peer call hears "lost".

use crate::fleet::{Frame, MAX_FRAME};
use crate::msg::{CellReq, Reply};
use crate::own::{Node, PeerCall, PeerRes};
use mio::net::{TcpListener, TcpStream};
use mio::{Events, Interest, Poll, Token, Waker};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

/// The top half of a 0.2 node's boot number: it takes bodies that aren't
/// text. A 0.1 node's is random, and it drops a connection that brings it
/// one. (Its heartbeat has no room for another field: it refuses a longer
/// one.) Goes when nothing runs 0.1.
const BYTES_BOOT: u64 = 0x6279_7465 << 32; // "byte"

/// And of one that takes requests with their headers, too.
const HEADERS_BOOT: u64 = 0x6865_6164 << 32; // "head"

/// A boot number for this process, from random bits.
pub fn boot_number(random: u64) -> u64 {
    HEADERS_BOOT | (random & 0xffff_ffff)
}

fn takes_bytes(boot: u64) -> bool {
    boot >> 32 == BYTES_BOOT >> 32 || takes_headers(boot)
}

fn takes_headers(boot: u64) -> bool {
    boot >> 32 == HEADERS_BOOT >> 32
}

/// How long to wait to connect to a peer. (Longer in the tests, as
/// `s3::CONNECT` is.)
const DIAL: Duration = Duration::from_millis(if cfg!(test) { 10_000 } else { 500 });
const LISTENER: Token = Token(usize::MAX);
const WAKE: Token = Token(usize::MAX - 1);

pub struct Tls {
    server: Arc<rustls::ServerConfig>,
    client: Arc<rustls::ClientConfig>,
}

pub(crate) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    crate::tls::provider(false)
}

pub fn server_name(n: Node) -> String {
    format!("node{n}.combd")
}

/// This node's TLS setup, from `dir`: `ca.pem`, `node<N>.pem`, `node<N>.key`.
pub fn load_tls(dir: &Path, node: Node) -> Result<Tls, String> {
    load_tls_with(dir, node, crate::tls::pq().wire)
}

/// `pq`: only post-quantum key exchange (`tls::Pq`).
fn load_tls_with(dir: &Path, node: Node, pq: bool) -> Result<Tls, String> {
    let e = |what: &str, x: &dyn std::fmt::Display| format!("{what}: {x}");
    let ca: Vec<CertificateDer> = CertificateDer::pem_file_iter(dir.join("ca.pem")).map_err(|x| e("ca.pem", &x))?.collect::<Result<_, _>>().map_err(|x| e("ca.pem", &x))?;
    let mut roots = rustls::RootCertStore::empty();
    for c in ca {
        roots.add(c).map_err(|x| e("ca.pem", &x))?;
    }
    let roots = Arc::new(roots);
    let cert_file = dir.join(format!("node{node}.pem"));
    let certs: Vec<CertificateDer> = CertificateDer::pem_file_iter(&cert_file).map_err(|x| e("node cert", &x))?.collect::<Result<_, _>>().map_err(|x| e("node cert", &x))?;
    let key = || PrivateKeyDer::from_pem_file(dir.join(format!("node{node}.key"))).map_err(|x| e("node key", &x));
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(roots.clone(), provider()).build().map_err(|x| e("client verifier", &x))?;
    let server = crate::tls::server(pq)
        .with_client_cert_verifier(verifier)
        .with_single_cert(certs.clone(), key()?)
        .map_err(|x| e("server cert", &x))?;
    let client = crate::tls::client(pq)
        .with_root_certificates(roots)
        .with_client_auth_cert(certs, key()?)
        .map_err(|x| e("client cert", &x))?;
    Ok(Tls { server: Arc::new(server), client: Arc::new(client) })
}

#[cfg(test)]
/// The admin API's TLS: this node's certificate, and no client
/// certificate (clients show a token instead).
pub fn admin_tls(dir: &Path, node: Node) -> Result<Arc<rustls::ServerConfig>, String> {
    admin_tls_with(dir, node, None)
}

/// The admin API's TLS: the fleet's certificate for its own names
/// (`node0.combd`, what the CLI checks), and with `public` (the node's
/// public certificate and key files), that one for every other name, so a
/// browser can open the panel. ponytail: the public one as it was at start;
/// a renewal reaches the panel at the next restart.
pub fn admin_tls_with(dir: &Path, node: Node, public: Option<(&Path, &Path)>) -> Result<Arc<rustls::ServerConfig>, String> {
    let e = |what: &str, x: &dyn std::fmt::Display| format!("{what}: {x}");
    let load = |cert: &Path, key: &Path| -> Result<Arc<rustls::sign::CertifiedKey>, String> {
        let certs: Vec<CertificateDer> = CertificateDer::pem_file_iter(cert).map_err(|x| e("cert", &x))?.collect::<Result<_, _>>().map_err(|x| e("cert", &x))?;
        let key = PrivateKeyDer::from_pem_file(key).map_err(|x| e("key", &x))?;
        let signer = provider().key_provider.load_private_key(key).map_err(|x| e("key", &x))?;
        Ok(Arc::new(rustls::sign::CertifiedKey::new(certs, signer)))
    };
    let fleet = load(&dir.join(format!("node{node}.pem")), &dir.join(format!("node{node}.key")))?;
    let public = public.map(|(c, k)| load(c, k)).transpose()?;
    let c = rustls::ServerConfig::builder_with_provider(provider()).with_safe_default_protocol_versions().map_err(|x| e("tls", &x))?.with_no_client_auth().with_cert_resolver(Arc::new(AdminCerts { fleet, public }));
    Ok(Arc::new(c))
}

#[derive(Debug)]
struct AdminCerts {
    fleet: Arc<rustls::sign::CertifiedKey>,
    public: Option<Arc<rustls::sign::CertifiedKey>>,
}

impl rustls::server::ResolvesServerCert for AdminCerts {
    fn resolve(&self, hello: rustls::server::ClientHello<'_>) -> Option<Arc<rustls::sign::CertifiedKey>> {
        let fleet_name = hello.server_name().is_none_or(|n| n.ends_with(".combd"));
        Some(if fleet_name { self.fleet.clone() } else { self.public.clone().unwrap_or_else(|| self.fleet.clone()) })
    }
}

/// A client for the admin API that trusts the fleet CA in `ca`.
pub fn admin_client(ca: &Path) -> Result<Arc<rustls::ClientConfig>, String> {
    let e = |x: &dyn std::fmt::Display| format!("{}: {x}", ca.display());
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_file_iter(ca).map_err(|x| e(&x))? {
        roots.add(c.map_err(|x| e(&x))?).map_err(|x| e(&x))?;
    }
    let c = rustls::ClientConfig::builder_with_provider(provider()).with_safe_default_protocol_versions().map_err(|x| e(&x))?.with_root_certificates(roots).with_no_client_auth();
    Ok(Arc::new(c))
}

/// A fleet CA and a certificate for each of `nodes` nodes, into `dir`.
pub fn make_certs(dir: &Path, nodes: u32) -> Result<(), String> {
    let e = |x: rcgen::Error| x.to_string();
    std::fs::create_dir_all(dir).map_err(|x| x.to_string())?;
    let ca_key = rcgen::KeyPair::generate().map_err(e)?;
    let mut ca = rcgen::CertificateParams::new(Vec::<String>::new()).map_err(e)?;
    ca.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    ca.distinguished_name.push(rcgen::DnType::CommonName, "combd fleet CA");
    let ca_cert = ca.self_signed(&ca_key).map_err(e)?;
    let write = |name: String, body: String| std::fs::write(dir.join(name), body).map_err(|x| x.to_string());
    write("ca.pem".into(), ca_cert.pem())?;
    write("ca.key".into(), ca_key.serialize_pem())?;
    for n in 0..nodes {
        let key = rcgen::KeyPair::generate().map_err(e)?;
        let mut p = rcgen::CertificateParams::new(vec![server_name(n)]).map_err(e)?;
        p.distinguished_name.push(rcgen::DnType::CommonName, server_name(n));
        let cert = p.signed_by(&key, &ca_cert, &ca_key).map_err(e)?;
        write(format!("node{n}.pem"), cert.pem())?;
        write(format!("node{n}.key"), key.serialize_pem())?;
    }
    Ok(())
}

/// Where the hub hands what arrives.
pub trait Sink: Send + 'static {
    /// A peer forwarded us a request; answer with `Wire::reply(conn, ..)`.
    /// `from`: the node at the other end, once it has sent a heartbeat.
    fn forward(&self, conn: usize, id: u64, name: String, req: CellReq, from: Option<Node>);
    /// The answer to a request loop `back` forwarded (a 503 if the link broke).
    fn reply(&self, back: usize, id: u64, reply: Reply);
    /// A peer called our peer store; answer with `Wire::reply(conn, ..)`.
    fn peer(&self, conn: usize, id: u64, call: PeerCall);
    /// The answer to a peer call loop `back` made (`None`: lost).
    fn peer_reply(&self, back: usize, id: u64, res: Option<PeerRes>);
    /// A node asks us to send on one of our WebSockets.
    fn ws_push(&self, name: String, sock: u64, op: u8, payload: Vec<u8>);
    /// A push of ours couldn't reach its node: the socket is as good as gone.
    fn ws_lost(&self, name: String, sock: u64);
    /// A node pushed us a catalog entry.
    fn catalog(&self, seq: u64, entry: Vec<u8>);
    /// A node says it's alive.
    fn heartbeat(&self, node: Node, boot: u64);
    /// A pool message from another node (`pg.rs`).
    fn pool(&self, body: Vec<u8>);
}

/// To a request, or for an answer, that isn't text, where the other node is
/// on 0.1 (or hasn't been heard yet).
const NOT_TEXT: &str = "{\"error\":\"a node is still updating: try again\"}";

enum Cmd {
    Send { node: Node, frame: Frame, back: usize },
    Reply { conn: usize, frame: Frame },
    /// One way: no answer is waited for.
    Push { node: Node, frame: Frame },
}

/// The handle the event loops use.
#[derive(Clone)]
pub struct Wire {
    cmds: Sender<Cmd>,
    waker: Arc<Waker>,
}

impl Wire {
    /// Forward a request to `node`; its reply goes to loop `back`.
    pub fn send(&self, node: Node, frame: Frame, back: usize) {
        let _ = self.cmds.send(Cmd::Send { node, frame, back });
        let _ = self.waker.wake();
    }

    /// Send a one-way frame (a `WsPush`) to `node`.
    pub fn push(&self, node: Node, frame: Frame) {
        let _ = self.cmds.send(Cmd::Push { node, frame });
        let _ = self.waker.wake();
    }

    /// Answer a request a peer forwarded on connection `conn`.
    pub fn reply(&self, conn: usize, frame: Frame) {
        let _ = self.cmds.send(Cmd::Reply { conn, frame });
        let _ = self.waker.wake();
    }
}

struct Conn {
    sock: TcpStream,
    /// `None`: plain TCP (only with COMBD_WIRE_INSECURE=1).
    tls: Option<rustls::Connection>,
    rbuf: Vec<u8>,
    /// Plain mode only: bytes not written yet.
    wbuf: Vec<u8>,
    /// Outgoing links: the node, and calls waiting for a reply (id -> loop,
    /// and whether it's a peer call).
    node: Option<Node>,
    /// Incoming links: the node at the other end, once it has sent a
    /// heartbeat (every frame of a node comes on its one link).
    from: Option<Node>,
    waiting: HashMap<u64, (usize, bool)>,
    writing: bool,
}

/// Start the hub on `port`. `peers`: every node's wire address.
pub fn start(port: u16, peers: HashMap<Node, String>, tls: Option<Tls>, sink: impl Sink) -> std::io::Result<Wire> {
    let poll = Poll::new()?;
    let waker = Arc::new(Waker::new(poll.registry(), WAKE)?);
    let mut listener = TcpListener::bind(([0, 0, 0, 0], port).into())?;
    poll.registry().register(&mut listener, LISTENER, Interest::READABLE)?;
    let (tx, rx) = channel();
    let mut hub = Hub { poll, listener, peers, tls, sink, rx, conns: HashMap::new(), links: HashMap::new(), bytes: HashSet::new(), headless: HashSet::new(), next: 0 };
    std::thread::spawn(move || {
        if let Err(e) = hub.run() {
            eprintln!("wire: the hub stopped: {e}");
        }
    });
    Ok(Wire { cmds: tx, waker })
}

struct Hub<S: Sink> {
    poll: Poll,
    listener: TcpListener,
    peers: HashMap<Node, String>,
    tls: Option<Tls>,
    sink: S,
    rx: Receiver<Cmd>,
    conns: HashMap<usize, Conn>,
    /// Our open connection to each node.
    links: HashMap<Node, usize>,
    /// Nodes whose last heartbeat said they take bytes (`BYTES_BOOT`).
    bytes: HashSet<Node>,
    /// Nodes whose last heartbeat said they don't take headers. (One not
    /// heard from yet most likely runs what we do.)
    headless: HashSet<Node>,
    next: usize,
}

impl<S: Sink> Hub<S> {
    fn run(&mut self) -> std::io::Result<()> {
        let mut events = Events::with_capacity(256);
        loop {
            match self.poll.poll(&mut events, None) {
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                r => r?,
            }
            for ev in events.iter() {
                match ev.token() {
                    LISTENER => self.accept(),
                    WAKE => {
                        while let Ok(c) = self.rx.try_recv() {
                            self.command(c);
                        }
                    }
                    Token(id) => {
                        if ev.is_readable() || ev.is_read_closed() {
                            self.read(id);
                        }
                        if ev.is_writable() {
                            self.flush(id);
                        }
                    }
                }
            }
        }
    }

    fn add(&mut self, mut sock: TcpStream, mut tls: Option<rustls::Connection>, node: Option<Node>) -> Option<usize> {
        // No cap on what waits to be sent, as in plain mode: rustls's
        // default (64 KB) made any bigger frame (a fence's tails, a large
        // append) fail and drop the connection. Frames are capped instead.
        if let Some(t) = &mut tls {
            t.set_buffer_limit(None);
        }
        let id = self.next;
        self.next += 1;
        self.poll.registry().register(&mut sock, Token(id), Interest::READABLE).ok()?;
        let _ = sock.set_nodelay(true);
        self.conns.insert(id, Conn { sock, tls, rbuf: vec![], wbuf: vec![], node, from: None, waiting: HashMap::new(), writing: false });
        Some(id)
    }

    fn accept(&mut self) {
        while let Ok((sock, _)) = self.listener.accept() {
            let tls = match &self.tls {
                Some(t) => match rustls::ServerConnection::new(t.server.clone()) {
                    Ok(c) => Some(rustls::Connection::Server(c)),
                    Err(_) => continue,
                },
                None => None,
            };
            self.add(sock, tls, None);
        }
    }

    fn command(&mut self, c: Cmd) {
        match c {
            Cmd::Reply { conn, frame } => {
                let ok = self.conns.get(&conn).and_then(|c| c.from).is_some_and(|n| self.bytes.contains(&n));
                match frame {
                    Frame::Reply { id, reply } if !ok && std::str::from_utf8(&reply.body).is_err() => self.queue(conn, &Frame::Reply { id, reply: Reply::new(503, NOT_TEXT) }.encode()),
                    f => self.queue(conn, &f.encode()),
                }
            }
            Cmd::Push { node, frame } => {
                let conn = match self.links.get(&node) {
                    Some(&c) => Some(c),
                    None => self.connect(node),
                };
                match (conn, frame) {
                    (Some(c), f) => self.queue(c, &f.encode()),
                    (None, Frame::WsPush { name, sock, .. }) => self.sink.ws_lost(name, sock),
                    (None, _) => {}
                }
            }
            Cmd::Send { node, mut frame, back } => {
                if let (true, Frame::Forward { req, .. }) = (self.headless.contains(&node), &mut frame) {
                    *req = std::mem::take(req).without_head();
                }
                let (id, peer) = (frame.id(), matches!(frame, Frame::Peer { .. }));
                if matches!(&frame, Frame::Forward { req, .. } if !self.bytes.contains(&node) && std::str::from_utf8(&req.0).is_err()) {
                    return self.sink.reply(back, id, Reply::new(503, NOT_TEXT));
                }
                let conn = match self.links.get(&node) {
                    Some(&c) => Some(c),
                    None => self.connect(node),
                };
                let Some(conn) = conn else {
                    if peer {
                        self.sink.peer_reply(back, id, None);
                    } else {
                        self.sink.reply(back, id, Reply::new(503, "{\"error\":\"owner unreachable\"}"));
                    }
                    return;
                };
                self.conns.get_mut(&conn).unwrap().waiting.insert(id, (back, peer));
                self.queue(conn, &frame.encode());
            }
        }
    }

    /// ponytail: the dial is blocking (`DIAL` at most per address), on the
    /// hub thread.
    fn connect(&mut self, node: Node) -> Option<usize> {
        use std::net::ToSocketAddrs;
        let addr = self.peers.get(&node)?;
        // Try every address the name gives (localhost may be IPv6 first).
        let s = addr.to_socket_addrs().ok()?.find_map(|a| std::net::TcpStream::connect_timeout(&a, DIAL).ok());
        let Some(s) = s else {
            eprintln!("wire: can't reach node {node} at {addr}");
            return None;
        };
        s.set_nonblocking(true).ok()?;
        let tls = match &self.tls {
            Some(t) => {
                let name = ServerName::try_from(server_name(node)).ok()?;
                Some(rustls::Connection::Client(rustls::ClientConnection::new(t.client.clone(), name).ok()?))
            }
            None => None,
        };
        let id = self.add(TcpStream::from_std(s), tls, Some(node))?;
        self.links.insert(node, id);
        Some(id)
    }

    fn queue(&mut self, id: usize, bytes: &[u8]) {
        let Some(c) = self.conns.get_mut(&id) else { return };
        match &mut c.tls {
            Some(t) => {
                if t.writer().write_all(bytes).is_err() {
                    return self.fail(id);
                }
            }
            None => c.wbuf.extend_from_slice(bytes),
        }
        self.flush(id);
    }

    fn flush(&mut self, id: usize) {
        let Some(c) = self.conns.get_mut(&id) else { return };
        let broke = match &mut c.tls {
            Some(t) => loop {
                if !t.wants_write() {
                    break false;
                }
                match t.write_tls(&mut c.sock) {
                    Ok(0) => break true,
                    Ok(_) => {}
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break false,
                    Err(_) => break true,
                }
            },
            None => loop {
                if c.wbuf.is_empty() {
                    break false;
                }
                match c.sock.write(&c.wbuf) {
                    Ok(0) => break true,
                    Ok(n) => {
                        c.wbuf.drain(..n);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break false,
                    Err(_) => break true,
                }
            },
        };
        if broke {
            return self.fail(id);
        }
        let want = c.tls.as_ref().map_or(!c.wbuf.is_empty(), |t| t.wants_write());
        if want != c.writing {
            let i = if want { Interest::READABLE | Interest::WRITABLE } else { Interest::READABLE };
            let _ = self.poll.registry().reregister(&mut c.sock, Token(id), i);
            c.writing = want;
        }
    }

    fn read(&mut self, id: usize) {
        let Some(c) = self.conns.get_mut(&id) else { return };
        let mut buf = [0u8; 16 * 1024];
        let broke = match &mut c.tls {
            Some(t) => loop {
                match t.read_tls(&mut c.sock) {
                    Ok(0) => break true,
                    Ok(_) => {
                        if t.process_new_packets().is_err() {
                            break true; // a bad certificate, or garbage
                        }
                        loop {
                            match t.reader().read(&mut buf) {
                                Ok(0) => break,
                                Ok(n) => c.rbuf.extend_from_slice(&buf[..n]),
                                Err(_) => break, // WouldBlock: no more plaintext yet
                            }
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break false,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break true,
                }
            },
            None => loop {
                match c.sock.read(&mut buf) {
                    Ok(0) => break true,
                    Ok(n) => c.rbuf.extend_from_slice(&buf[..n]),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break false,
                    Err(e) if e.kind() == ErrorKind::Interrupted => {}
                    Err(_) => break true,
                }
            },
        };
        // Whole frames first: a peer may send its last reply and close.
        loop {
            let c = self.conns.get_mut(&id).unwrap();
            if c.rbuf.len() < 4 {
                break;
            }
            let n = u32::from_le_bytes(c.rbuf[..4].try_into().unwrap()) as usize;
            if c.rbuf.len() < 4 + n {
                if n > MAX_FRAME {
                    return self.fail(id);
                }
                break;
            }
            let frame = Frame::read(&mut &c.rbuf[..4 + n]);
            c.rbuf.drain(..4 + n);
            match frame {
                Ok(Frame::Forward { id: fid, name, req }) if c.node.is_none() => self.sink.forward(id, fid, name, req, c.from),
                Ok(Frame::Reply { id: fid, reply }) if c.node.is_some() => {
                    if let Some((back, _)) = c.waiting.remove(&fid) {
                        self.sink.reply(back, fid, reply);
                    }
                }
                Ok(Frame::Peer { id: fid, call }) if c.node.is_none() => self.sink.peer(id, fid, call),
                Ok(Frame::WsPush { name, sock, op, payload }) if c.node.is_none() => self.sink.ws_push(name, sock, op, payload),
                Ok(Frame::Catalog { seq, entry }) if c.node.is_none() => self.sink.catalog(seq, entry),
                Ok(Frame::Heartbeat { node, boot }) if c.node.is_none() => {
                    c.from = Some(node);
                    if takes_bytes(boot) {
                        self.bytes.insert(node);
                    } else {
                        self.bytes.remove(&node);
                    }
                    if takes_headers(boot) {
                        self.headless.remove(&node);
                    } else {
                        self.headless.insert(node);
                    }
                    self.sink.heartbeat(node, boot)
                }
                Ok(Frame::Pool { body }) if c.node.is_none() => self.sink.pool(body),
                Ok(Frame::PeerReply { id: fid, res }) if c.node.is_some() => {
                    if let Some((back, _)) = c.waiting.remove(&fid) {
                        self.sink.peer_reply(back, fid, Some(res));
                    }
                }
                _ => return self.fail(id), // garbage, or a frame going the wrong way
            }
        }
        if broke {
            self.fail(id);
        } else {
            // TLS may have something to send back (handshake, key updates).
            self.flush(id);
        }
    }

    /// A connection broke: everything waiting on it gets a 503 now.
    fn fail(&mut self, id: usize) {
        let Some(mut c) = self.conns.remove(&id) else { return };
        let _ = self.poll.registry().deregister(&mut c.sock);
        if let Some(n) = c.node {
            if self.links.get(&n) == Some(&id) {
                self.links.remove(&n);
            }
        }
        for (fid, (back, peer)) in c.waiting {
            if peer {
                self.sink.peer_reply(back, fid, None);
            } else {
                self.sink.reply(back, fid, Reply::new(503, "{\"error\":\"owner went away\"}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// Answers every forward with 200 and its request; collects replies.
    struct Echo {
        wire: Arc<Mutex<Option<Wire>>>,
        got: Sender<(u64, Reply)>,
    }

    impl Sink for Echo {
        fn forward(&self, conn: usize, id: u64, name: String, req: CellReq, _: Option<Node>) {
            if let Some(w) = self.wire.lock().unwrap().as_ref() {
                w.reply(conn, Frame::Reply { id, reply: Reply::new(200, [name.as_bytes(), b":", &req.0].concat()) });
            }
        }
        fn reply(&self, _back: usize, id: u64, reply: Reply) {
            let _ = self.got.send((id, reply));
        }
        /// Answers every peer call with `Have(id)`.
        fn peer(&self, conn: usize, id: u64, _call: PeerCall) {
            if let Some(w) = self.wire.lock().unwrap().as_ref() {
                w.reply(conn, Frame::PeerReply { id, res: PeerRes::Have(id) });
            }
        }
        fn ws_push(&self, _: String, _: u64, _: u8, _: Vec<u8>) {}
        fn ws_lost(&self, _: String, _: u64) {}
        fn catalog(&self, _: u64, _: Vec<u8>) {}
        fn heartbeat(&self, _: Node, _: u64) {}
        fn pool(&self, _: Vec<u8>) {}
        fn peer_reply(&self, _back: usize, id: u64, res: Option<PeerRes>) {
            let status = match res {
                Some(PeerRes::Have(n)) if n == id => 200,
                _ => 503,
            };
            let _ = self.got.send((id, Reply::new(status, "peer")));
        }
    }

    /// A node still on an older version gets requests without their headers,
    /// and one that takes them, or hasn't said, with.
    #[test]
    fn headers_go_to_nodes_that_take_them() {
        let port = crate::tests::free_ports(2);
        let peers: HashMap<Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", port[n as usize]))).collect();
        let (a, ra) = hub(port[0], &peers, None);
        let (b, _rb) = hub(port[1], &peers, None);
        let with = CellReq::with_head("do GET /".into(), "a: b\n", b"");
        let mut id = 0;
        let mut ask = || {
            id += 1;
            a.send(1, Frame::Forward { id, name: "r".into(), req: with.clone() }, 0);
            ra.recv_timeout(Duration::from_secs(60)).unwrap().1.body
        };
        let (whole, bare) = (b"r:do GET /\na: b\n\n".to_vec(), b"r:do GET /".to_vec());
        assert_eq!(ask(), whole);
        for (boot, want) in [(7, &bare), (boot_number(7), &whole), (BYTES_BOOT | 7, &bare)] {
            b.push(0, Frame::Heartbeat { node: 1, boot });
            let t = std::time::Instant::now();
            while ask() != *want {
                assert!(t.elapsed() < Duration::from_secs(60), "{boot:x}");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert!(takes_bytes(boot_number(7)) && takes_bytes(BYTES_BOOT | 7));
    }

    fn hub(port: u16, peers: &HashMap<Node, String>, tls: Option<Tls>) -> (Wire, Receiver<(u64, Reply)>) {
        let (got, rx) = channel();
        let slot = Arc::new(Mutex::new(None));
        let w = start(port, peers.clone(), tls, Echo { wire: slot.clone(), got }).unwrap();
        *slot.lock().unwrap() = Some(w.clone());
        (w, rx)
    }

    #[test]
    fn mtls_carries_frames_and_refuses_strangers() {
        let dir = crate::store::tempdir::Dir::new();
        make_certs(&dir.0.join("fleet"), 2).unwrap();
        make_certs(&dir.0.join("other"), 2).unwrap(); // another fleet's CA
        let port = crate::tests::free_ports(4);
        let peers: HashMap<Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", port[n as usize]))).collect();
        let (a, ra) = hub(port[0], &peers, Some(load_tls(&dir.0.join("fleet"), 0).unwrap()));
        let (_b, _rb) = hub(port[1], &peers, Some(load_tls(&dir.0.join("fleet"), 1).unwrap()));
        a.send(1, Frame::Forward { id: 7, name: "room".into(), req: "do GET /count".into() }, 0);
        assert_eq!(ra.recv_timeout(Duration::from_secs(60)).unwrap(), (7, Reply::new(200, "room:do GET /count")));
        // Big frames both ways (rustls's default 64 KB send cap broke them).
        let big = "x".repeat(1 << 20);
        a.send(1, Frame::Forward { id: 12, name: "room".into(), req: big.as_str().into() }, 0);
        assert_eq!(ra.recv_timeout(Duration::from_secs(60)).unwrap(), (12, Reply::new(200, format!("room:{big}"))));
        a.send(1, Frame::Peer { id: 10, call: PeerCall::Fence { obj: 1, epoch: 2 } }, 0);
        assert_eq!(ra.recv_timeout(Duration::from_secs(60)).unwrap(), (10, Reply::new(200, "peer")));

        {
            // The other end can't do post-quantum, and this one insists: nothing
            // gets through. Two that insist talk.
            let port = crate::tests::free_ports(4);
            for (at, plain, status) in [(0, true, 503), (2, false, 200)] {
                let peers: HashMap<Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", port[at + n as usize]))).collect();
                let mut other = load_tls_with(&dir.0.join("fleet"), 1, true).unwrap();
                if plain {
                    let mut c = (*load_tls_with(&dir.0.join("fleet"), 1, false).unwrap().server).clone();
                    let mut p = (**c.crypto_provider()).clone();
                    p.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
                    // (A config's provider can't be changed once it's made.)
                    let (certs, key) = (CertificateDer::pem_file_iter(dir.0.join("fleet/node1.pem")).unwrap().map(Result::unwrap).collect(), PrivateKeyDer::from_pem_file(dir.0.join("fleet/node1.key")).unwrap());
                    c = rustls::ServerConfig::builder_with_provider(Arc::new(p)).with_safe_default_protocol_versions().unwrap().with_no_client_auth().with_single_cert(certs, key).unwrap();
                    other.server = Arc::new(c);
                }
                let (a, ra) = hub(port[at], &peers, Some(load_tls_with(&dir.0.join("fleet"), 0, true).unwrap()));
                let (_b, _rb) = hub(port[at + 1], &peers, Some(other));
                a.send(1, Frame::Forward { id: 9, name: "room".into(), req: "do GET /".into() }, 0);
                assert_eq!(ra.recv_timeout(Duration::from_secs(60)).unwrap().1.status, status, "plain: {plain}");
            }
        }

        // A node with a certificate from another CA gets nothing through.
        let (x, rx) = hub(port[2], &peers, Some(load_tls(&dir.0.join("other"), 0).unwrap()));
        x.send(1, Frame::Forward { id: 8, name: "room".into(), req: "do GET /count".into() }, 0);
        let (id, Reply { status, .. }) = rx.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!((id, status), (8, 503), "a stranger's request must fail");
        x.send(1, Frame::Peer { id: 11, call: PeerCall::Fence { obj: 1, epoch: 2 } }, 0);
        assert_eq!(rx.recv_timeout(Duration::from_secs(60)).unwrap(), (11, Reply::new(503, "peer")), "a stranger's peer call is lost");

        // Nor does a plain-TCP node.
        let (p, rp) = hub(port[3], &peers, None);
        p.send(1, Frame::Forward { id: 9, name: "room".into(), req: "do GET /count".into() }, 0);
        let (id, Reply { status, .. }) = rp.recv_timeout(Duration::from_secs(60)).unwrap();
        assert_eq!((id, status), (9, 503), "a plain-TCP request must fail");
    }

    /// While a fleet moves from 0.1 to 0.2: a body that isn't text goes only
    /// to a node that said it takes one. To another it's a 503, and the
    /// connection, with everything else on it, stays.
    #[test]
    fn bytes_go_only_to_nodes_that_take_them() {
        let port = crate::tests::free_ports(2);
        let peers: HashMap<Node, String> = (0..2).map(|n| (n, format!("127.0.0.1:{}", port[n as usize]))).collect();
        let (a, ra) = hub(port[0], &peers, None);
        let (b, _rb) = hub(port[1], &peers, None);
        let mut id = 0;
        let mut ask = |body: &[u8]| {
            id += 1;
            a.send(1, Frame::Forward { id, name: "r".into(), req: CellReq(body.to_vec()) }, 0);
            let (got, reply) = ra.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(got, id);
            reply
        };
        let (new, old) = (boot_number(7), 7);
        assert!(!takes_bytes(old));
        // Each node's heartbeats, and whether bytes get there and back.
        for (from_a, from_b, ok) in [(None, None, false), (Some(old), Some(new), false), (Some(new), Some(new), true), (Some(new), Some(old), false), (Some(new), Some(new), true)] {
            for (w, node, boot) in [(&a, 0, from_a), (&b, 1, from_b)] {
                if let Some(boot) = boot {
                    w.push(1 - node, Frame::Heartbeat { node, boot });
                }
            }
            // A heartbeat of b's comes on a connection of its own: until it's
            // here, the last one stands.
            let t = std::time::Instant::now();
            let mut r = ask(b"\0\xff");
            while (r.status == 200) != ok && t.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(5));
                r = ask(b"\0\xff");
            }
            let want = if ok { Reply::new(200, b"r:\0\xff".to_vec()) } else { Reply::new(503, NOT_TEXT) };
            assert_eq!(r, want, "{from_a:?} {from_b:?}");
            assert_eq!(ask(b"text"), Reply::new(200, "r:text"), "text always goes");
        }
    }
}
