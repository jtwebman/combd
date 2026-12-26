//! TLS ended here, with buffers we own (rustls's unbuffered API). rustls's
//! own buffering keeps a 4 KB read buffer for every connection, idle or not;
//! here the encrypted bytes in and out live in two `Vec`s that are given back
//! once empty, so an idle connection holds only rustls's state: its keys and
//! where it is in the protocol.
//!
//! `read` takes what the socket has and decrypts it into the plaintext the
//! parser reads; `write` encrypts plaintext (once the handshake allows) and
//! sends what it can. Both go through `pump`, which runs rustls's state
//! machine until it needs more bytes or has nothing more to do.

use rustls::server::UnbufferedServerConnection;
use rustls::unbuffered::{ConnectionState, EncodeError, EncryptError, UnbufferedStatus};
use std::io::{ErrorKind, Read, Write};
use std::sync::Arc;

/// What an empty buffer keeps: past this it's given back.
const IDLE: usize = 1024;
/// The most encrypted bytes waiting for the socket: past it, `write` stops
/// taking plaintext, so a slow reader's backlog stays with the caller.
const OUT_MAX: usize = 64 << 10;
/// Plaintext encrypted at a time (a TLS record holds 16 KB).
const CHUNK: usize = 16 << 10;

/// Which connections must have a key exchange that a quantum computer can't
/// undo later (X25519MLKEM768, in TLS 1.3): `COMBD_TLS_PQ`, a list of `edge`,
/// `wire`, and `fetch`. Everywhere else it's asked for first, and one that
/// can't still gets X25519.
#[derive(Default, Clone, Copy, Debug, PartialEq)]
pub struct Pq {
    pub edge: bool,
    pub wire: bool,
    pub fetch: bool,
}

impl Pq {
    fn parse(s: &str) -> Result<Pq, String> {
        let mut p = Pq::default();
        for at in s.split(',').map(str::trim).filter(|x| !x.is_empty()) {
            match at {
                "edge" => p.edge = true,
                "wire" => p.wire = true,
                "fetch" => p.fetch = true,
                _ => return Err(format!("COMBD_TLS_PQ: {at:?}: want edge, wire, or fetch, with commas between")),
            }
        }
        Ok(p)
    }
}

/// As the environment says. One it can't read stops the node: it must never
/// take less than was asked for.
pub fn pq() -> Pq {
    static P: std::sync::OnceLock<Pq> = std::sync::OnceLock::new();
    *P.get_or_init(|| {
        Pq::parse(&std::env::var("COMBD_TLS_PQ").unwrap_or_default()).unwrap_or_else(|e| {
            eprintln!("combd     {e}");
            std::process::exit(1)
        })
    })
}

pub fn provider(pq: bool) -> Arc<rustls::crypto::CryptoProvider> {
    let mut p = rustls::crypto::aws_lc_rs::default_provider();
    if pq {
        p.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    }
    Arc::new(p)
}

fn versions(pq: bool) -> &'static [&'static rustls::SupportedProtocolVersion] {
    // (1.2 has no such exchange.)
    static ONLY_13: [&rustls::SupportedProtocolVersion; 1] = [&rustls::version::TLS13];
    if pq { &ONLY_13 } else { rustls::DEFAULT_VERSIONS }
}

pub fn server(pq: bool) -> rustls::ConfigBuilder<rustls::ServerConfig, rustls::WantsVerifier> {
    rustls::ServerConfig::builder_with_provider(provider(pq)).with_protocol_versions(versions(pq)).expect("TLS versions")
}

pub fn client(pq: bool) -> rustls::ConfigBuilder<rustls::ClientConfig, rustls::WantsVerifier> {
    rustls::ClientConfig::builder_with_provider(provider(pq)).with_protocol_versions(versions(pq)).expect("TLS versions")
}

/// For connections to one server that an app has its own CA for: only the
/// certificates in `pem` vouch for it, not the public roots. Never one
/// config for two CAs: a session it keeps skips the check when it's resumed.
pub fn trusting(pem: &str, pq: bool) -> Result<Arc<rustls::ClientConfig>, String> {
    use rustls::pki_types::{pem::PemObject, CertificateDer};
    if pem.contains("PRIVATE KEY") {
        return Err("there's a private key in it: only the CA's certificate goes there".into());
    }
    let mut roots = rustls::RootCertStore::empty();
    for c in CertificateDer::pem_slice_iter(pem.as_bytes()) {
        roots.add(c.map_err(|_| "it isn't whole PEM")?).map_err(|_| "a certificate in it can't be read")?;
    }
    if roots.is_empty() {
        return Err("there's no certificate in it (PEM, -----BEGIN CERTIFICATE-----)".into());
    }
    Ok(Arc::new(client(pq).with_root_certificates(roots).with_no_client_auth()))
}

pub struct Tls {
    conn: UnbufferedServerConnection,
    /// Encrypted bytes from the socket, not processed yet.
    incoming: Vec<u8>,
    /// Encrypted bytes for the socket, not sent yet.
    outgoing: Vec<u8>,
    /// The client sent close_notify: it's done sending.
    peer_closed: bool,
    /// Its handshake has been told of (`shook`).
    told: bool,
}

impl Tls {
    pub fn new(cfg: Arc<rustls::ServerConfig>) -> Result<Tls, rustls::Error> {
        Ok(Tls { conn: UnbufferedServerConnection::new(cfg)?, incoming: Vec::new(), outgoing: Vec::new(), peer_closed: false, told: false })
    }

    pub fn is_handshaking(&self) -> bool {
        self.conn.is_handshaking()
    }

    /// Once, when its handshake is over: was the key exchange post-quantum?
    pub fn shook(&mut self) -> Option<bool> {
        if self.told || self.conn.is_handshaking() {
            return None;
        }
        self.told = true;
        Some(self.conn.negotiated_key_exchange_group().is_some_and(|g| g.name() == rustls::NamedGroup::X25519MLKEM768))
    }

    /// Encrypted bytes still to go out (the handshake writes before any answer).
    pub fn wants_write(&self) -> bool {
        !self.outgoing.is_empty()
    }

    /// Read what the socket has, and decrypt it onto `plain`. `None`: keep
    /// going. `Some(true)`: the peer is done (gone, closed TLS, or broke it).
    /// `Some(false)`: past `limit`, while it may still be sending.
    pub fn read(&mut self, s: &mut impl Read, plain: &mut Vec<u8>, limit: usize) -> Option<bool> {
        let mut buf = [0u8; 16 * 1024];
        let (mut eof, mut over) = (false, false);
        loop {
            match s.read(&mut buf) {
                Ok(0) => {
                    eof = true;
                    break;
                }
                Ok(n) => {
                    self.incoming.extend_from_slice(&buf[..n]);
                    // Encrypted bytes pile up only while a record is partial:
                    // a record is at most 16 KB and change.
                    // What's here is still decrypted: a big upload's head
                    // may be in it.
                    if self.incoming.len() > limit + (32 << 10) {
                        over = true;
                        break;
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => return Some(true),
            }
        }
        let broken = self.pump(plain, &[], &mut 0).is_err();
        if broken || eof || self.peer_closed {
            Some(true)
        } else {
            (over || plain.len() > limit).then_some(false)
        }
    }

    /// Encrypt what it can of `wbuf[*wpos..]` (advancing `wpos`), and send
    /// what it can. Anything decrypted on the way lands on `plain`. `true`:
    /// the socket is gone, or TLS broke.
    pub fn write(&mut self, s: &mut impl Write, plain: &mut Vec<u8>, wbuf: &[u8], wpos: &mut usize) -> bool {
        if self.pump(plain, wbuf, wpos).is_err() {
            return true;
        }
        let mut sent = 0;
        let gone = loop {
            if sent == self.outgoing.len() {
                break false;
            }
            match s.write(&self.outgoing[sent..]) {
                Ok(0) => break true,
                Ok(n) => sent += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => break false,
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break true,
            }
        };
        self.outgoing.drain(..sent);
        if self.outgoing.is_empty() && self.outgoing.capacity() > IDLE {
            self.outgoing = Vec::new();
        }
        gone
    }

    /// Run the state machine on what's in `incoming` until it wants more bytes
    /// or there's nothing left to do: decrypt into `plain`, answer the
    /// handshake into `outgoing`, and once traffic flows, encrypt
    /// `wbuf[*wpos..]` while `outgoing` has room.
    fn pump(&mut self, plain: &mut Vec<u8>, wbuf: &[u8], wpos: &mut usize) -> Result<(), ()> {
        loop {
            let UnbufferedStatus { mut discard, state } = self.conn.process_tls_records(&mut self.incoming);
            let more = match state.map_err(|_| ())? {
                ConnectionState::ReadTraffic(mut r) => {
                    while let Some(rec) = r.next_record() {
                        let rec = rec.map_err(|_| ())?;
                        discard += rec.discard;
                        plain.extend_from_slice(rec.payload);
                    }
                    true
                }
                ConnectionState::PeerClosed => {
                    self.peer_closed = true;
                    true
                }
                ConnectionState::Closed => {
                    self.peer_closed = true;
                    false
                }
                // Early data is off (rustls's default): never offered, never taken.
                ConnectionState::ReadEarlyData(_) => return Err(()),
                ConnectionState::EncodeTlsData(mut e) => {
                    let at = self.outgoing.len();
                    let mut room = 2048;
                    loop {
                        self.outgoing.resize(at + room, 0);
                        match e.encode(&mut self.outgoing[at..]) {
                            Ok(n) => {
                                self.outgoing.truncate(at + n);
                                break;
                            }
                            Err(EncodeError::InsufficientSize(s)) => room = s.required_size,
                            Err(EncodeError::AlreadyEncoded) => {
                                self.outgoing.truncate(at);
                                break;
                            }
                        }
                    }
                    true
                }
                // Encoded already, in `outgoing`, which goes out in order.
                ConnectionState::TransmitTlsData(t) => {
                    t.done();
                    true
                }
                ConnectionState::BlockedHandshake => false,
                ConnectionState::WriteTraffic(mut w) => {
                    while *wpos < wbuf.len() && self.outgoing.len() < OUT_MAX {
                        let data = &wbuf[*wpos..(*wpos + CHUNK).min(wbuf.len())];
                        let at = self.outgoing.len();
                        let mut room = data.len() + 64;
                        loop {
                            self.outgoing.resize(at + room, 0);
                            match w.encrypt(data, &mut self.outgoing[at..]) {
                                Ok(n) => {
                                    self.outgoing.truncate(at + n);
                                    break;
                                }
                                Err(EncryptError::InsufficientSize(s)) => room = s.required_size,
                                Err(EncryptError::EncryptExhausted) => return Err(()),
                            }
                        }
                        *wpos += data.len();
                    }
                    false
                }
                _ => false,
            };
            self.incoming.drain(..discard);
            if !more {
                break;
            }
        }
        if self.incoming.is_empty() && self.incoming.capacity() > IDLE {
            self.incoming = Vec::new();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_it_cant_read_is_an_error() {
        let p = |edge, wire, fetch| Ok(Pq { edge, wire, fetch });
        assert_eq!(Pq::parse(""), p(false, false, false));
        assert_eq!(Pq::parse("edge"), p(true, false, false));
        assert_eq!(Pq::parse(" fetch, wire,"), p(false, true, true));
        for bad in ["1", "Edge", "edge wire", "edge,wires", "require"] {
            assert!(Pq::parse(bad).is_err(), "{bad}");
        }
    }
}

/// CAs for tests, and servers with certificates from them.
#[cfg(test)]
pub mod test_ca {
    use super::*;

    pub struct Ca {
        cert: rcgen::Certificate,
        key: rcgen::KeyPair,
    }

    pub trait Both: Read + Write {}
    impl<T: Read + Write> Both for T {}

    impl Ca {
        /// (Each with the same name, so only its key tells one from another.)
        pub fn new() -> Ca {
            let mut p = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
            p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            p.distinguished_name.push(rcgen::DnType::CommonName, "a CA of our own");
            let key = rcgen::KeyPair::generate().unwrap();
            Ca { cert: p.self_signed(&key).unwrap(), key }
        }

        pub fn pem(&self) -> String {
            self.cert.pem()
        }

        /// A server at a port of 127.0.0.1, with a certificate for `name`:
        /// `f` has each connection, once its handshake is done.
        pub fn serve(&self, name: &str, ended: bool, f: impl Fn(&mut dyn Both) + Send + 'static) -> u16 {
            self.serve_after(name, ended, |_| {}, f)
        }

        /// The same, with `before` on the bare socket first.
        pub fn serve_after(&self, name: &str, ended: bool, before: impl Fn(&mut std::net::TcpStream) + Send + 'static, f: impl Fn(&mut dyn Both) + Send + 'static) -> u16 {
            let key = rcgen::KeyPair::generate().unwrap();
            let mut p = rcgen::CertificateParams::new(vec![name.to_string()]).unwrap();
            if ended {
                p.not_after = rcgen::date_time_ymd(2026, 1, 1);
            }
            let cert = p.signed_by(&key, &self.cert, &self.key).unwrap();
            let key = rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der());
            let cfg = Arc::new(server(false).with_no_client_auth().with_single_cert(vec![cert.der().clone()], key.into()).unwrap());
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = l.local_addr().unwrap().port();
            std::thread::spawn(move || {
                for s in l.incoming() {
                    let Ok(mut s) = s else { return };
                    before(&mut s);
                    let mut c = rustls::ServerConnection::new(cfg.clone()).unwrap();
                    while c.is_handshaking() && c.complete_io(&mut s).is_ok() {}
                    if !c.is_handshaking() {
                        f(&mut rustls::StreamOwned::new(c, s));
                    }
                }
            });
            port
        }
    }

    #[test]
    fn a_ca_is_read_strictly() {
        let (a, b) = (Ca::new().pem(), Ca::new().pem());
        assert!(trusting(&a, false).is_ok() && trusting(&format!("# old\n{a}\n# new\n{b}"), true).is_ok());
        let key = rcgen::KeyPair::generate().unwrap().serialize_pem();
        let half = &a[..a.len() / 2];
        let odd = "-----BEGIN CERTIFICATE-----\naGVsbG8=\n-----END CERTIFICATE-----\n";
        for (bad, why) in [("", "no certificate"), ("ca.pem", "no certificate"), (half, "whole PEM"), (odd, "can't be read"), (&key, "private key"), (&format!("{a}{key}"), "private key"), (&format!("{a}{odd}"), "can't be read"), (&format!("{a}{half}"), "whole PEM")] {
            let e = trusting(bad, false).err().unwrap_or_else(|| panic!("{bad} was taken"));
            assert!(e.contains(why) && !e.contains("aGVs"), "{e}");
        }
    }
}
