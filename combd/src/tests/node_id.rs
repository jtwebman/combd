//! A node that starts asks its peers whether its id is taken
//! (`http::node_id_free`).

use super::*;
use std::sync::OnceLock;

const LEASE: u64 = 1500;

/// A peer that answers `says` after `late`, or never (`None`).
struct Peer {
    wire: OnceLock<wire::Wire>,
    says: Option<(&'static str, Duration)>,
}

impl wire::Sink for Arc<Peer> {
    fn forward(&self, conn: usize, id: u64, name: String, _: msg::CellReq, _: Option<own::Node>) {
        assert_eq!(name, "_combd/node");
        let (me, Some((says, late))) = (self.clone(), self.says) else { return };
        std::thread::spawn(move || {
            std::thread::sleep(late);
            me.wire.wait().reply(conn, fleet::Frame::Reply { id, reply: msg::Reply::new(200, says) });
        });
    }
    fn reply(&self, _: usize, _: u64, _: msg::Reply) {}
    fn peer(&self, _: usize, _: u64, _: own::PeerCall) {}
    fn peer_reply(&self, _: usize, _: u64, _: Option<own::PeerRes>) {}
    fn ws_push(&self, _: String, _: u64, _: u8, _: Vec<u8>) {}
    fn ws_lost(&self, _: String, _: u64) {}
    fn catalog(&self, _: u64, _: Vec<u8>) {}
    fn heartbeat(&self, _: own::Node, _: u64) {}
    fn pool(&self, _: Vec<u8>) {}
}

/// Node 0 starts, with these for peers: whether it may, and how long it took.
fn starts(says: &[Option<(&'static str, Duration)>]) -> (Result<(), String>, Duration) {
    let ports = free_ports(says.len());
    let mut peers = HashMap::from([(0, "127.0.0.1:1".to_string())]);
    for (i, (&port, &says)) in ports.iter().zip(says).enumerate() {
        let peer = Arc::new(Peer { wire: OnceLock::new(), says });
        let w = wire::start(port, HashMap::new(), None, peer.clone()).unwrap();
        assert!(peer.wire.set(w).is_ok());
        peers.insert(i as own::Node + 1, format!("127.0.0.1:{port}"));
    }
    let s3 = s3::S3 { host: String::new(), tls: false, pool: Arc::default(), bucket: String::new(), key: String::new(), secret: String::new(), region: String::new(), google: false, lent: None };
    let fc = fleet::FleetCfg { node: 0, lease_ms: LEASE, replicas: 0, s3, peers, wire_port: 0, wire_certs: None, insecure: true, upload_ms: 0, upload_bytes: 1 << 20, read_lease: true, regions: HashMap::new(), place_ms: 0, areas: HashMap::new() };
    let t = Instant::now();
    (http::node_id_free(&fc, 12345), t.elapsed())
}

#[test]
fn a_peer_that_says_nothing_yet_hasnt_said_the_id_is_free() {
    const TAKEN: &str = "{\"boot\":1,\"ms\":100}";
    let (soon, late, lease) = (Duration::ZERO, Duration::from_millis(LEASE * 2 / 3), Duration::from_millis(LEASE));
    // Busy, and it answers after a round of asking is over.
    assert!(starts(&[Some((TAKEN, late))]).0.unwrap_err().contains("already in use"));
    // One of two saying it's free is enough: a node that's down mustn't hold
    // up every start.
    assert!(starts(&[Some(("{}", soon)), None]).0.is_ok());
    assert!(starts(&[Some(("{}", soon))]).0.is_ok());
    // Nobody there, as when a whole fleet starts: a lease, and then it does.
    let (r, took) = starts(&[None, None]);
    assert!(r.is_ok() && took >= lease, "{r:?} {took:?}");
}
