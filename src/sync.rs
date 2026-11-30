//! Clipboard gossip over UDP — the "shared" half of the shared clipboard.
//!
//! Clint sent one datagram per new entry, containing the raw UTF-8 text, to
//! every configured node. Three consequences, all of which worked against it
//! in practice:
//!
//! * a payload over the path MTU relied on IP fragmentation, and over 65507
//!   bytes `writeDatagram` fails with no visible error at all;
//! * a node receiving an entry set its clipboard, its poller saw the change,
//!   added the entry, and re-sent it to every node — so with three nodes each
//!   copy crossed the network up to nine times;
//! * any host that could reach the port could write your clipboard.
//!
//! This module keeps the same shape (fire-and-forget UDP, no connection
//! state, works with no server) and fixes those three: messages are
//! fragmented and reassembled with a length-checked header, a node ignores
//! datagrams carrying its own node id and never re-broadcasts what it
//! received, and the receiver only accepts from resolved peers (or loopback)
//! unless `accept_from_peers_only` is turned off.
//!
//! Wire format, all integers little-endian:
//!
//! ```text
//! offset  size  field
//! 0       4     magic "CLNT"
//! 4       1     version (1)
//! 5       1     message type (1 = clipboard text, UTF-8)
//! 6       8     node id   — sender identity, used to ignore our own datagrams
//! 14      8     message id — groups fragments, random per message
//! 22      2     fragment index
//! 24      2     fragment count
//! 26      4     total message length in bytes
//! 30      ..    fragment payload
//! ```

use std::collections::{HashMap, HashSet};
use std::io;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const MAGIC: [u8; 4] = *b"CLNT";
pub const VERSION: u8 = 1;
pub const MSG_CLIP: u8 = 1;
pub const HEADER_LEN: usize = 30;
/// Payload bytes per datagram. Small enough that the whole datagram fits in
/// any sane MTU without IP fragmentation.
pub const FRAG_PAYLOAD: usize = 1200;
pub const MAX_FRAGMENTS: usize = u16::MAX as usize;
pub const MAX_MESSAGE: usize = MAX_FRAGMENTS * FRAG_PAYLOAD;

/// How long a half-received message waits for its missing fragments.
const REASSEMBLY_TTL: Duration = Duration::from_secs(30);
/// Cap on concurrently reassembling messages, so a flood cannot grow memory
/// without bound.
const MAX_PENDING: usize = 32;
/// How often peer names are re-resolved. DNS can move; a laptop that changes
/// network should not need a restart.
const RESOLVE_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub node_id: u64,
    pub msg_id: u64,
    pub frag_index: u16,
    pub frag_count: u16,
    pub total_len: u32,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    Short,
    Magic,
    Version(u8),
    UnknownType(u8),
    FragmentShape,
    ImplausibleLength,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Short => write!(f, "datagram shorter than the header"),
            Self::Magic => write!(f, "wrong magic"),
            Self::Version(v) => write!(f, "unsupported version {v}"),
            Self::UnknownType(t) => write!(f, "unknown message type {t}"),
            Self::FragmentShape => write!(f, "fragment index outside its count"),
            Self::ImplausibleLength => write!(f, "implausible total length"),
        }
    }
}

/// Split `payload` into ready-to-send datagrams. Returns an empty vector when
/// the payload cannot be represented, which the caller should treat as "not
/// sent" rather than "sent empty".
pub fn datagrams(node_id: u64, msg_id: u64, payload: &[u8]) -> Vec<Vec<u8>> {
    if payload.len() > MAX_MESSAGE {
        return Vec::new();
    }
    let frag_count = payload.len().div_ceil(FRAG_PAYLOAD).max(1);
    let total_len = payload.len() as u32;
    let mut out = Vec::with_capacity(frag_count);
    for index in 0..frag_count {
        let start = index * FRAG_PAYLOAD;
        let end = (start + FRAG_PAYLOAD).min(payload.len());
        let chunk = &payload[start..end];
        let mut buf = Vec::with_capacity(HEADER_LEN + chunk.len());
        buf.extend_from_slice(&MAGIC);
        buf.push(VERSION);
        buf.push(MSG_CLIP);
        buf.extend_from_slice(&node_id.to_le_bytes());
        buf.extend_from_slice(&msg_id.to_le_bytes());
        buf.extend_from_slice(&(index as u16).to_le_bytes());
        buf.extend_from_slice(&(frag_count as u16).to_le_bytes());
        buf.extend_from_slice(&total_len.to_le_bytes());
        buf.extend_from_slice(chunk);
        out.push(buf);
    }
    out
}

pub fn decode(buf: &[u8]) -> Result<Frame, DecodeError> {
    if buf.len() < HEADER_LEN {
        return Err(DecodeError::Short);
    }
    if buf[0..4] != MAGIC {
        return Err(DecodeError::Magic);
    }
    let version = buf[4];
    if version != VERSION {
        return Err(DecodeError::Version(version));
    }
    let msg_type = buf[5];
    if msg_type != MSG_CLIP {
        return Err(DecodeError::UnknownType(msg_type));
    }
    let node_id = u64::from_le_bytes(buf[6..14].try_into().unwrap());
    let msg_id = u64::from_le_bytes(buf[14..22].try_into().unwrap());
    let frag_index = u16::from_le_bytes(buf[22..24].try_into().unwrap());
    let frag_count = u16::from_le_bytes(buf[24..26].try_into().unwrap());
    let total_len = u32::from_le_bytes(buf[26..30].try_into().unwrap());
    if frag_count == 0 || frag_index >= frag_count {
        return Err(DecodeError::FragmentShape);
    }
    if total_len as usize > MAX_MESSAGE {
        return Err(DecodeError::ImplausibleLength);
    }
    // A fragment claiming more bytes than the datagram could carry, or a set
    // claiming fewer bytes in total than one fragment holds, is malformed.
    let payload = buf[HEADER_LEN..].to_vec();
    if payload.len() > FRAG_PAYLOAD {
        return Err(DecodeError::ImplausibleLength);
    }
    let expected_max = frag_count as usize * FRAG_PAYLOAD;
    if total_len as usize > expected_max || total_len as usize + FRAG_PAYLOAD < expected_max {
        return Err(DecodeError::ImplausibleLength);
    }
    Ok(Frame {
        node_id,
        msg_id,
        frag_index,
        frag_count,
        total_len,
        payload,
    })
}

#[derive(Debug, PartialEq, Eq)]
pub enum Reassembled {
    /// A fragment was stored; more are needed.
    Waiting,
    /// The message is complete.
    Complete(Vec<u8>),
    /// Rejected: too large, malformed, or the assembly failed a check.
    Dropped,
}

#[derive(Debug)]
struct Pending {
    fragments: Vec<Option<Vec<u8>>>,
    have: usize,
    total_len: u32,
    first_seen: Instant,
}

/// Collects fragments per (source, message) and hands back whole messages.
#[derive(Debug, Default)]
pub struct Reassembler {
    pending: HashMap<(IpAddr, u64, u64), Pending>,
    max_bytes: usize,
}

impl Reassembler {
    pub fn new(max_bytes: usize) -> Self {
        Self {
            pending: HashMap::new(),
            max_bytes,
        }
    }

    pub fn accept(&mut self, from: IpAddr, frame: Frame, now: Instant) -> Reassembled {
        if frame.total_len as usize > self.max_bytes {
            return Reassembled::Dropped;
        }
        let key = (from, frame.node_id, frame.msg_id);
        if !self.pending.contains_key(&key) {
            if self.pending.len() >= MAX_PENDING {
                self.reap(now);
                if self.pending.len() >= MAX_PENDING {
                    return Reassembled::Dropped;
                }
            }
            self.pending.insert(
                key,
                Pending {
                    fragments: vec![None; frame.frag_count as usize],
                    have: 0,
                    total_len: frame.total_len,
                    first_seen: now,
                },
            );
        }
        let pending = self.pending.get_mut(&key).expect("just inserted");
        if pending.total_len != frame.total_len
            || pending.fragments.len() != frame.frag_count as usize
        {
            // The same (node, message) id with a different shape: discard the
            // half-assembled original rather than mixing two messages.
            self.pending.remove(&key);
            return Reassembled::Dropped;
        }
        let slot = frame.frag_index as usize;
        if pending.fragments[slot].is_none() {
            pending.fragments[slot] = Some(frame.payload);
            pending.have += 1;
        }
        if pending.have < pending.fragments.len() {
            return Reassembled::Waiting;
        }
        let pending = self.pending.remove(&key).expect("present");
        let mut out = Vec::with_capacity(pending.total_len as usize);
        for fragment in pending.fragments {
            match fragment {
                Some(bytes) => out.extend_from_slice(&bytes),
                None => return Reassembled::Dropped,
            }
        }
        if out.len() != pending.total_len as usize {
            return Reassembled::Dropped;
        }
        Reassembled::Complete(out)
    }

    fn reap(&mut self, now: Instant) {
        self.pending
            .retain(|_, p| now.duration_since(p.first_seen) < REASSEMBLY_TTL);
    }

    #[cfg(test)]
    fn pending_count(&self) -> usize {
        self.pending.len()
    }
}

/// What one incoming datagram did. Kept separate from the socket so the
/// accept-or-refuse logic can be tested without a network.
#[derive(Debug, PartialEq, Eq)]
pub enum Ingest {
    /// Came from us; a peer list that includes this host.
    OwnDatagram,
    /// Malformed or unknown.
    Malformed,
    /// A valid datagram from an address we do not accept.
    Refused,
    /// Fragment stored.
    Waiting,
    /// Whole message ready.
    Message(Vec<u8>),
    /// Valid but rejected on size or assembly grounds.
    Dropped,
}

#[allow(clippy::too_many_arguments)]
pub fn ingest(
    accept_from_peers_only: bool,
    accepted: &HashSet<IpAddr>,
    own_node_id: u64,
    from: IpAddr,
    datagram: &[u8],
    reassembler: &mut Reassembler,
    now: Instant,
) -> Ingest {
    let frame = match decode(datagram) {
        Ok(frame) => frame,
        Err(_) => return Ingest::Malformed,
    };
    if frame.node_id == own_node_id {
        return Ingest::OwnDatagram;
    }
    if accept_from_peers_only && !from.is_loopback() && !accepted.contains(&from) {
        return Ingest::Refused;
    }
    match reassembler.accept(from, frame, now) {
        Reassembled::Waiting => Ingest::Waiting,
        Reassembled::Complete(bytes) => Ingest::Message(bytes),
        Reassembled::Dropped => Ingest::Dropped,
    }
}

/// Counters and resolved state, shared with the UI.
#[derive(Debug, Default)]
pub struct SyncState {
    pub peers: Vec<SocketAddr>,
    pub sent: u64,
    pub waiting: u64,
    pub dropped: u64,
    pub last_rx: Option<String>,
    pub last_error: Option<String>,
}

pub struct SyncHandle {
    pub node_id: u64,
    /// Send a message payload to every peer.
    pub outbound: Sender<Vec<u8>>,
}

/// Parse one peer specification into sieve-ready addresses.
///
/// Accepted: `host`, `1.2.3.4`, `host:port`, `1.2.3.4:port`, `[::1]:port`.
pub fn parse_peer(spec: &str, default_port: u16) -> Result<Vec<SocketAddr>, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("empty peer".to_string());
    }
    // `host:port` and `[v6]:port` both end in a numeric segment after a colon.
    let (host, port) = match spec.rsplit_once(':') {
        Some((host, port)) if port.chars().all(|c| c.is_ascii_digit()) && !port.is_empty() => {
            let port: u16 = port
                .parse()
                .map_err(|_| format!("peer '{spec}': '{port}' is not a port"))?;
            (host.trim_start_matches('[').trim_end_matches(']'), port)
        }
        _ => (
            spec.trim_start_matches('[').trim_end_matches(']'),
            default_port,
        ),
    };
    if host.is_empty() {
        return Err(format!("peer '{spec}': no host"));
    }
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|e| format!("peer '{spec}': {e}"))?
        .collect();
    if addrs.is_empty() {
        return Err(format!("peer '{spec}': resolved to nothing"));
    }
    Ok(addrs)
}

fn resolve_all(peers: &[String], default_port: u16) -> (Vec<SocketAddr>, Vec<String>) {
    let mut addrs = Vec::new();
    let mut errors = Vec::new();
    for peer in peers {
        match parse_peer(peer, default_port) {
            Ok(mut found) => addrs.append(&mut found),
            Err(e) => errors.push(e),
        }
    }
    (addrs, errors)
}

/// Bind the receiving socket and start the send/receive threads.
///
/// `incoming` receives whole message payloads; the caller decides what to do
/// with them (this module never touches the clipboard).
pub fn spawn(
    config: &crate::config::Config,
    node_id: u64,
    incoming: Sender<Vec<u8>>,
    state: Arc<Mutex<SyncState>>,
) -> io::Result<SyncHandle> {
    let socket = UdpSocket::bind(("0.0.0.0", config.port))?;
    socket.set_read_timeout(Some(Duration::from_millis(100)))?;
    // Broadcast is on so that a `255.255.255.255` peer works; sending to a
    // unicast address is unaffected.
    let _ = socket.set_broadcast(true);

    let (outbound, outbox) = channel::<Vec<u8>>();

    // One thread for the socket, one for sends, so a slow DNS lookup on the
    // send side cannot delay an incoming message. The socket is bound once
    // and duplicated: two binds on one port would collide.
    let reader = socket.try_clone()?;
    {
        let state = Arc::clone(&state);
        let config = config.clone();
        thread::spawn(move || sender_loop(socket, outbox, state, config, node_id));
    }
    {
        let state = Arc::clone(&state);
        let config = config.clone();
        thread::spawn(move || receiver_loop(reader, incoming, state, config, node_id));
    }
    Ok(SyncHandle { node_id, outbound })
}

fn sender_loop(
    socket: UdpSocket,
    outbox: Receiver<Vec<u8>>,
    state: Arc<Mutex<SyncState>>,
    config: crate::config::Config,
    node_id: u64,
) {
    let mut peers: Vec<SocketAddr> = Vec::new();
    let mut last_resolve = Instant::now() - RESOLVE_INTERVAL;
    let mut last_error: Option<String> = None;
    loop {
        if last_resolve.elapsed() >= RESOLVE_INTERVAL {
            let (resolved, errors) = resolve_all(&config.peers, config.port);
            peers = resolved;
            last_resolve = Instant::now();
            let joined = errors.join("; ");
            let error_now = if errors.is_empty() {
                None
            } else {
                Some(joined.clone())
            };
            // Log only on change, so an unreachable peer does not write a
            // line every minute forever.
            if error_now != last_error {
                match &error_now {
                    Some(e) => crate::logln!("sync: peer error: {e}"),
                    None => crate::logln!("sync: {} peer address(es) resolved", peers.len()),
                }
                last_error = error_now;
            }
            if let Ok(mut s) = state.lock() {
                s.peers = peers.clone();
                s.last_error = last_error.clone();
            }
        }

        match outbox.recv_timeout(Duration::from_millis(250)) {
            Ok(payload) => {
                if payload.len() > config.max_sync_bytes {
                    crate::logln!(
                        "sync: {} bytes exceeds max_sync_bytes ({}), not sending",
                        payload.len(),
                        config.max_sync_bytes
                    );
                    if let Ok(mut s) = state.lock() {
                        s.dropped += 1;
                    }
                    continue;
                }
                if peers.is_empty() {
                    continue;
                }
                let msg_id = random_u64();
                let parts = datagrams(node_id, msg_id, &payload);
                if parts.is_empty() {
                    continue;
                }
                let mut deliveries = 0u64;
                for peer in &peers {
                    for part in &parts {
                        match socket.send_to(part, peer) {
                            Ok(_) => deliveries += 1,
                            Err(e) => {
                                crate::logln!("sync: send to {peer} failed: {e}");
                            }
                        }
                    }
                }
                if let Ok(mut s) = state.lock() {
                    s.sent += deliveries;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn receiver_loop(
    socket: UdpSocket,
    incoming: Sender<Vec<u8>>,
    state: Arc<Mutex<SyncState>>,
    config: crate::config::Config,
    node_id: u64,
) {
    let mut reassembler = Reassembler::new(config.max_sync_bytes);
    let mut buf = vec![0u8; FRAG_PAYLOAD + HEADER_LEN + 64];
    loop {
        match socket.recv_from(&mut buf) {
            Ok((n, from)) => {
                // Snapshot the accepted set; holding the state lock across a
                // syscall would be worse than copying a few addresses.
                let accepted: HashSet<IpAddr> = state
                    .lock()
                    .map(|s| s.peers.iter().map(|p| p.ip()).collect())
                    .unwrap_or_default();
                let outcome = ingest(
                    config.accept_from_peers_only,
                    &accepted,
                    node_id,
                    from.ip(),
                    &buf[..n],
                    &mut reassembler,
                    Instant::now(),
                );
                match outcome {
                    Ingest::Message(bytes) => match String::from_utf8(bytes) {
                        Ok(text) => {
                            if let Ok(mut s) = state.lock() {
                                s.last_rx = Some(from.ip().to_string());
                            }
                            if incoming.send(text.into_bytes()).is_err() {
                                return;
                            }
                        }
                        Err(_) => {
                            crate::logln!("sync: message from {} is not UTF-8", from.ip());
                            if let Ok(mut s) = state.lock() {
                                s.dropped += 1;
                            }
                        }
                    },
                    Ingest::Refused => {
                        crate::logln!(
                            "sync: refused datagram from {} (not a configured peer)",
                            from.ip()
                        );
                        if let Ok(mut s) = state.lock() {
                            s.dropped += 1;
                        }
                    }
                    Ingest::Dropped => {
                        if let Ok(mut s) = state.lock() {
                            s.dropped += 1;
                        }
                    }
                    Ingest::Waiting => {
                        if let Ok(mut s) = state.lock() {
                            s.waiting += 1;
                        }
                    }
                    Ingest::Malformed | Ingest::OwnDatagram => {}
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => {
            }
            Err(e) => {
                crate::logln!("sync: receive failed: {e}");
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

/// A node id needs to differ between machines, so /dev/urandom first and a
/// derived fallback second — never a constant, which would make two nodes
/// silently ignore each other.
pub fn random_u64() -> u64 {
    use std::fs::File;
    use std::io::Read;
    if let Ok(mut f) = File::open("/dev/urandom") {
        let mut bytes = [0u8; 8];
        if f.read_exact(&mut bytes).is_ok() {
            let value = u64::from_le_bytes(bytes);
            if value != 0 {
                return value;
            }
        }
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    use std::hash::{Hash, Hasher};
    std::process::id().hash(&mut hasher);
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .hash(&mut hasher);
    std::env::var("HOSTNAME")
        .unwrap_or_default()
        .hash(&mut hasher);
    hasher.finish() | 1
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn loopback() -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))
    }

    fn peer(ip: &str) -> IpAddr {
        ip.parse().unwrap()
    }

    #[test]
    fn single_fragment_round_trips() {
        let parts = datagrams(7, 99, b"hello");
        assert_eq!(parts.len(), 1);
        let frame = decode(&parts[0]).unwrap();
        assert_eq!(frame.node_id, 7);
        assert_eq!(frame.msg_id, 99);
        assert_eq!(frame.frag_index, 0);
        assert_eq!(frame.frag_count, 1);
        assert_eq!(frame.total_len, 5);
        assert_eq!(frame.payload, b"hello");
    }

    #[test]
    fn a_message_larger_than_one_fragment_is_split_and_rebuilds_exactly() {
        let text = "é".repeat(2000); // multi-byte, 4000 bytes
        let payload = text.as_bytes();
        let parts = datagrams(1, 2, payload);
        assert!(parts.len() > 1, "should have been fragmented");
        let mut reassembler = Reassembler::new(1 << 20);
        let now = Instant::now();
        let mut done = None;
        for part in &parts {
            let frame = decode(part).unwrap();
            if let Reassembled::Complete(bytes) = reassembler.accept(loopback(), frame, now) {
                done = Some(bytes);
            }
        }
        assert_eq!(done.as_deref(), Some(payload));
    }

    #[test]
    fn fragments_arriving_out_of_order_still_reassemble() {
        let payload: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let mut parts = datagrams(1, 3, &payload);
        parts.reverse();
        let mut reassembler = Reassembler::new(1 << 20);
        let now = Instant::now();
        let mut done = None;
        for part in &parts {
            if let Reassembled::Complete(bytes) =
                reassembler.accept(loopback(), decode(part).unwrap(), now)
            {
                done = Some(bytes);
            }
        }
        assert_eq!(done, Some(payload));
    }

    #[test]
    fn a_duplicated_fragment_does_not_corrupt_or_duplicate_bytes() {
        let payload: Vec<u8> = (0..3000u32).map(|i| (i % 97) as u8).collect();
        let parts = datagrams(1, 4, &payload);
        let mut reassembler = Reassembler::new(1 << 20);
        let now = Instant::now();
        let mut done = None;
        // Send fragment 0 three times before the rest.
        for _ in 0..3 {
            if let Reassembled::Complete(_) =
                reassembler.accept(loopback(), decode(&parts[0]).unwrap(), now)
            {
                panic!("completed too early");
            }
        }
        for part in &parts[1..] {
            if let Reassembled::Complete(bytes) =
                reassembler.accept(loopback(), decode(part).unwrap(), now)
            {
                done = Some(bytes);
            }
        }
        assert_eq!(done, Some(payload));
    }

    #[test]
    fn a_missing_fragment_leaves_the_message_incomplete() {
        let payload = vec![b'x'; 4000];
        let parts = datagrams(1, 5, &payload);
        assert!(parts.len() >= 3);
        let mut reassembler = Reassembler::new(1 << 20);
        let now = Instant::now();
        for part in parts.iter().skip(1) {
            assert_ne!(
                reassembler.accept(loopback(), decode(part).unwrap(), now),
                Reassembled::Complete(payload.clone())
            );
        }
    }

    #[test]
    fn truncated_and_corrupt_datagrams_are_rejected() {
        assert_eq!(decode(&[]), Err(DecodeError::Short));
        assert_eq!(decode(&[0u8; HEADER_LEN - 1]), Err(DecodeError::Short));
        let mut bad_magic = datagrams(1, 1, b"x").remove(0);
        bad_magic[0] = b'X';
        assert_eq!(decode(&bad_magic), Err(DecodeError::Magic));
        let mut bad_version = datagrams(1, 1, b"x").remove(0);
        bad_version[4] = 2;
        assert_eq!(decode(&bad_version), Err(DecodeError::Version(2)));
        let mut bad_type = datagrams(1, 1, b"x").remove(0);
        bad_type[5] = 9;
        assert_eq!(decode(&bad_type), Err(DecodeError::UnknownType(9)));
    }

    #[test]
    fn a_fragment_index_outside_its_count_is_rejected() {
        let mut datagram = datagrams(1, 1, b"x").remove(0);
        datagram[22..24].copy_from_slice(&5u16.to_le_bytes()); // index 5
        datagram[24..26].copy_from_slice(&2u16.to_le_bytes()); // of 2
        assert_eq!(decode(&datagram), Err(DecodeError::FragmentShape));
    }

    #[test]
    fn a_zero_fragment_count_is_rejected() {
        let mut datagram = datagrams(1, 1, b"x").remove(0);
        datagram[24..26].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(decode(&datagram), Err(DecodeError::FragmentShape));
    }

    #[test]
    fn a_claimed_total_length_that_cannot_match_the_fragments_is_rejected() {
        let mut datagram = datagrams(1, 1, b"x").remove(0);
        datagram[26..30].copy_from_slice(&(MAX_MESSAGE as u32 + 1).to_le_bytes());
        assert_eq!(decode(&datagram), Err(DecodeError::ImplausibleLength));
    }

    #[test]
    fn a_message_longer_than_the_protocol_allows_produces_no_datagrams() {
        // Rather than a datagram that silently cannot be sent.
        assert!(datagrams(1, 1, &vec![0u8; MAX_MESSAGE + 1]).is_empty());
    }

    #[test]
    fn our_own_datagrams_are_recognised_and_dropped() {
        let mut reassembler = Reassembler::new(1 << 20);
        let accepted = HashSet::new();
        let datagram = datagrams(42, 1, b"mine").remove(0);
        assert_eq!(
            ingest(
                true,
                &accepted,
                42,
                loopback(),
                &datagram,
                &mut reassembler,
                Instant::now()
            ),
            Ingest::OwnDatagram
        );
    }

    #[test]
    fn a_stranger_is_refused_when_only_peers_are_accepted() {
        let mut reassembler = Reassembler::new(1 << 20);
        let mut accepted = HashSet::new();
        accepted.insert(peer("10.0.0.5"));
        let datagram = datagrams(1, 1, b"hi").remove(0);
        assert_eq!(
            ingest(
                true,
                &accepted,
                2,
                peer("10.0.0.9"),
                &datagram,
                &mut reassembler,
                Instant::now()
            ),
            Ingest::Refused
        );
    }

    #[test]
    fn a_configured_peer_is_accepted() {
        let mut reassembler = Reassembler::new(1 << 20);
        let mut accepted = HashSet::new();
        accepted.insert(peer("10.0.0.5"));
        let datagram = datagrams(1, 1, b"hi").remove(0);
        assert_eq!(
            ingest(
                true,
                &accepted,
                2,
                peer("10.0.0.5"),
                &datagram,
                &mut reassembler,
                Instant::now()
            ),
            Ingest::Message(b"hi".to_vec())
        );
    }

    #[test]
    fn loopback_is_always_accepted_so_two_local_instances_can_talk() {
        let mut reassembler = Reassembler::new(1 << 20);
        let datagram = datagrams(1, 1, b"hi").remove(0);
        assert_eq!(
            ingest(
                true,
                &HashSet::new(),
                2,
                loopback(),
                &datagram,
                &mut reassembler,
                Instant::now()
            ),
            Ingest::Message(b"hi".to_vec())
        );
    }

    #[test]
    fn an_open_receiver_accepts_a_stranger_when_configured_to() {
        let mut reassembler = Reassembler::new(1 << 20);
        let datagram = datagrams(1, 1, b"hi").remove(0);
        assert_eq!(
            ingest(
                false,
                &HashSet::new(),
                2,
                peer("10.0.0.9"),
                &datagram,
                &mut reassembler,
                Instant::now()
            ),
            Ingest::Message(b"hi".to_vec())
        );
    }

    #[test]
    fn a_message_over_the_configured_limit_is_dropped_not_bufferered() {
        let mut reassembler = Reassembler::new(64);
        let mut accepted = HashSet::new();
        accepted.insert(loopback());
        let datagram = datagrams(1, 1, &vec![b'x'; 500]).remove(0);
        assert_eq!(
            ingest(
                true,
                &accepted,
                2,
                loopback(),
                &datagram,
                &mut reassembler,
                Instant::now()
            ),
            Ingest::Dropped
        );
        assert_eq!(reassembler.pending_count(), 0);
    }

    #[test]
    fn stale_partial_messages_are_reaped() {
        let mut reassembler = Reassembler::new(1 << 20);
        let payload = vec![b'y'; 4000];
        let parts = datagrams(1, 7, &payload);
        let now = Instant::now();
        reassembler.accept(loopback(), decode(&parts[0]).unwrap(), now);
        assert_eq!(reassembler.pending_count(), 1);
        // Advance past the TTL by asking a fresh message to be accepted.
        let later = now + REASSEMBLY_TTL + Duration::from_secs(1);
        reassembler.accept(
            loopback(),
            decode(&datagrams(1, 8, b"new").remove(0)).unwrap(),
            later,
        );
        assert_eq!(
            reassembler.pending_count(),
            1,
            "the stale entry should be gone"
        );
    }

    #[test]
    fn a_flood_of_partial_messages_is_bounded() {
        let mut reassembler = Reassembler::new(1 << 20);
        let payload = vec![b'z'; 4000];
        let first = datagrams(1, 0, &payload).remove(0);
        let now = Instant::now();
        for i in 0..(MAX_PENDING as u64 + 10) {
            let mut frame = decode(&first).unwrap();
            frame.msg_id = i;
            // Same instant, so nothing is reaped: the cap must hold.
            reassembler.accept(loopback(), frame, now);
        }
        assert!(reassembler.pending_count() <= MAX_PENDING);
    }

    #[test]
    fn peer_specs_parse_in_every_documented_form() {
        assert_eq!(
            parse_peer("10.0.0.5", 34123).unwrap(),
            vec!["10.0.0.5:34123".parse().unwrap()]
        );
        assert_eq!(
            parse_peer("10.0.0.5:9000", 34123).unwrap(),
            vec!["10.0.0.5:9000".parse().unwrap()]
        );
        assert_eq!(
            parse_peer("[::1]:9000", 34123).unwrap(),
            vec!["[::1]:9000".parse().unwrap()]
        );
        assert_eq!(
            parse_peer("localhost", 34123).unwrap()[0].port(),
            34123,
            "a bare name takes the default port"
        );
    }

    #[test]
    fn a_bad_peer_is_an_error_not_a_silent_skip() {
        assert!(parse_peer("", 1).is_err());
        assert!(parse_peer(":", 1).is_err());
        assert!(parse_peer("10.0.0.5:notaport", 1).is_err());
    }

    #[test]
    fn node_ids_differ_between_calls() {
        let a = random_u64();
        let b = random_u64();
        assert_ne!(a, 0);
        assert_ne!(a, b);
    }
}
