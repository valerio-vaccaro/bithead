//! Header synchronization with a single peer.

use crate::announce::Announcer;
use crate::chain::{ChainError, HeaderChain};
use crate::hash::Hash256;
use crate::header::BlockHeader;
use crate::p2p::{
    MAX_HEADERS_RESULTS, MIN_PEER_VERSION, Message, NODE_NETWORK, NODE_NETWORK_LIMITED,
    PROTOCOL_VERSION, VersionMessage,
};
use crate::peer::Peer;
use std::fmt;
use std::io::IsTerminal;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(30);
/// How long we wait for a `headers` reply to a `getheaders`.
const HEADERS_RESPONSE_TIMEOUT: Duration = Duration::from_secs(120);
const PING_INTERVAL: Duration = Duration::from_secs(120);
const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// Unconnecting header announcements tolerated before dropping the peer.
const MAX_UNCONNECTED_HEADERS: u32 = 10;

pub const USER_AGENT: &str = concat!("/bithead:", env!("CARGO_PKG_VERSION"), "/");

/// A header chain shared between the sync thread and readers (e.g. a GUI).
pub type SharedChain = Arc<Mutex<HeaderChain>>;

/// Lock a mutex, ignoring poisoning (the data stays consistent between calls).
pub fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug)]
pub enum SyncError {
    /// Something wrong with this peer; try another one.
    Peer(String),
    /// Local failure (e.g. disk); stop syncing.
    Fatal(ChainError),
    /// The stop flag was raised.
    Stopped,
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SyncError::Peer(m) => f.write_str(m),
            SyncError::Fatal(e) => write!(f, "fatal: {}", e),
            SyncError::Stopped => f.write_str("stopped"),
        }
    }
}

impl From<std::io::Error> for SyncError {
    fn from(e: std::io::Error) -> Self {
        SyncError::Peer(e.to_string())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Connecting,
    Syncing,
    Synced,
    Stopped,
}

/// A peer is ignored as fork-following when its branch splits at least this
/// many blocks below our tip.
pub const FORK_MIN_DEPTH: u32 = 10;
/// …and at least this many other peers support our chain at our tip.
pub const FORK_MIN_OTHERS: usize = 2;

/// Whether a branch split `depth` blocks below our tip, backed by
/// `supporting_others` other peers, marks its peer as following a fork.
pub fn should_ignore_fork(depth: u32, supporting_others: usize) -> bool {
    depth >= FORK_MIN_DEPTH && supporting_others >= FORK_MIN_OTHERS
}

/// Connection state of one peer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PeerState {
    #[default]
    Connecting,
    Syncing,
    Synced,
    Disconnected,
    /// Peer is following a fork: marked not correct and ignored.
    Fork,
}

impl PeerState {
    pub fn label(&self) -> &'static str {
        match self {
            PeerState::Connecting => "connecting",
            PeerState::Syncing => "syncing",
            PeerState::Synced => "synced",
            PeerState::Disconnected => "disconnected",
            PeerState::Fork => "not correct (fork)",
        }
    }

    /// Whether the peer is currently connected to us.
    pub fn connected(&self) -> bool {
        matches!(
            self,
            PeerState::Connecting | PeerState::Syncing | PeerState::Synced
        )
    }
}

/// Information about one peer, for display in a peer list.
#[derive(Clone, Debug)]
pub struct PeerInfo {
    pub addr: SocketAddr,
    /// Client version string from the peer's `version` message, e.g. `/Satoshi:28.0/`.
    pub user_agent: String,
    /// Protocol version from the peer's `version` message (0 until the handshake).
    pub version: i32,
    pub services: u64,
    /// Best height advertised or served by this peer.
    pub start_height: u32,
    /// Highest block this peer is known to have: its advertised height, or
    /// the tip of the newest batch it served us.
    pub best_height: u32,
    pub state: PeerState,
    pub connected_at: Instant,
    pub last_seen: Instant,
    /// Total headers received from this peer.
    pub headers_received: usize,
    /// Why the peer disconnected, if it did.
    pub error: String,
}

impl PeerInfo {
    fn new(addr: SocketAddr) -> PeerInfo {
        let now = Instant::now();
        PeerInfo {
            addr,
            user_agent: String::new(),
            version: 0,
            services: 0,
            start_height: 0,
            best_height: 0,
            state: PeerState::Connecting,
            connected_at: now,
            last_seen: now,
            headers_received: 0,
            error: String::new(),
        }
    }
}

/// Tracked-peer list cap; above the simultaneous-peer cap in `node`.
const MAX_TRACKED_PEERS: usize = 512;

/// Live sync state, readable from other threads.
#[derive(Clone, Debug, Default)]
pub struct SyncStatus {
    pub phase: Phase,
    pub peer: Option<SocketAddr>,
    pub peer_agent: String,
    /// Best height known from the peer (its advertised height or our tip).
    pub peer_height: u32,
    /// Every peer seen by this sync run, connected or not.
    pub peers: Vec<PeerInfo>,
}

#[derive(Clone, Default)]
pub struct SyncOptions {
    /// Return as soon as the peer reports no more headers.
    pub exit_on_sync: bool,
    /// Raise to make the sync return promptly.
    pub stop: Arc<AtomicBool>,
    pub status: Arc<Mutex<SyncStatus>>,
    /// Announces blocks that extend the tip once synced (silent by default).
    pub announce: Announcer,
    /// Maximum peers connected in parallel (`0` = `node::DEFAULT_PEERS`;
    /// the default is not a ceiling, any value up to `node::MAX_PEERS` works).
    pub peers: usize,
    /// Peers marked as following a fork; never used again in this run.
    pub ignored_peers: Arc<Mutex<std::collections::HashSet<SocketAddr>>>,
}

impl SyncOptions {
    pub fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    pub fn set_phase(&self, phase: Phase) {
        lock(&self.status).phase = phase;
    }

    /// Record a peer connection attempt, resetting any older entry for it.
    pub fn register_peer(&self, addr: SocketAddr) {
        let mut st = lock(&self.status);
        if let Some(p) = st.peers.iter_mut().find(|p| p.addr == addr) {
            *p = PeerInfo::new(addr);
            return;
        }
        if st.peers.len() >= MAX_TRACKED_PEERS {
            if let Some(i) = st
                .peers
                .iter()
                .position(|p| p.state == PeerState::Disconnected)
            {
                st.peers.remove(i);
            }
        }
        st.peers.push(PeerInfo::new(addr));
    }

    /// Update one tracked peer in place, if it is still tracked.
    pub fn update_peer(&self, addr: SocketAddr, update: impl FnOnce(&mut PeerInfo)) {
        let mut st = lock(&self.status);
        if let Some(p) = st.peers.iter_mut().find(|p| p.addr == addr) {
            update(p);
        }
    }

    /// Mark a peer as disconnected, keeping its info visible in the peer list.
    /// A peer already marked as following a fork keeps that mark.
    pub fn disconnect_peer(&self, addr: SocketAddr, error: String) {
        self.update_peer(addr, |p| {
            if p.state != PeerState::Fork {
                p.state = PeerState::Disconnected;
            }
            if !error.is_empty() {
                p.error = error;
            }
        });
    }

    /// Mark a peer as following a fork and never use it again in this run.
    pub fn ignore_peer(&self, addr: SocketAddr, reason: String) {
        lock(&self.ignored_peers).insert(addr);
        self.update_peer(addr, |p| {
            p.state = PeerState::Fork;
            p.error = reason;
        });
    }

    pub fn is_ignored(&self, addr: &SocketAddr) -> bool {
        lock(&self.ignored_peers).contains(addr)
    }

    /// Connected peers, other than `addr`, whose best height reaches `tip`:
    /// the peers backing our chain for a fork decision.
    pub fn supporting_peers(&self, addr: SocketAddr, tip: u32) -> usize {
        lock(&self.status)
            .peers
            .iter()
            .filter(|p| p.addr != addr && p.state.connected() && p.best_height >= tip)
            .count()
    }
}

/// Sync headers from `addr`. Returns `Ok(())` once synced if `exit_on_sync`
/// is set; otherwise keeps following new blocks until the connection fails
/// or the stop flag is raised.
pub fn sync_with_peer(
    chain: &SharedChain,
    addr: SocketAddr,
    opts: &SyncOptions,
) -> Result<(), SyncError> {
    if opts.is_ignored(&addr) {
        return Err(SyncError::Peer("ignored: peer is following a fork".into()));
    }
    opts.register_peer(addr);
    let result = sync_with_peer_inner(chain, addr, opts);
    let error = match &result {
        Ok(()) => String::new(),
        Err(e) => e.to_string(),
    };
    opts.disconnect_peer(addr, error);
    result
}

fn sync_with_peer_inner(
    chain: &SharedChain,
    addr: SocketAddr,
    opts: &SyncOptions,
) -> Result<(), SyncError> {
    let (magic, our_height) = {
        let c = lock(chain);
        (c.params().magic, c.height())
    };
    {
        let mut st = lock(&opts.status);
        st.phase = Phase::Connecting;
        st.peer = Some(addr);
    }
    log(&format!("connecting to {}", addr));
    let mut peer = Peer::connect(addr, magic, CONNECT_TIMEOUT)?;
    let their_version = handshake(&mut peer, our_height, opts)?;
    log(&format!(
        "connected to {} ({}, protocol {}, height {})",
        addr, their_version.user_agent, their_version.version, their_version.start_height
    ));
    peer.send(&Message::SendHeaders)?;

    opts.update_peer(addr, |p| {
        p.user_agent.clone_from(&their_version.user_agent);
        p.version = their_version.version;
        p.services = their_version.services;
        p.start_height = their_version.start_height.max(0) as u32;
        p.best_height = p.start_height;
        p.state = PeerState::Syncing;
        p.last_seen = Instant::now();
    });
    let mut state = SyncState {
        peer_height: their_version.start_height.max(0) as u32,
        awaiting_headers: None,
        synced: false,
        unconnected: 0,
        last_ping: Instant::now(),
        last_recv: Instant::now(),
        last_progress_log: Instant::now() - Duration::from_secs(60),
    };
    {
        let mut st = lock(&opts.status);
        st.phase = Phase::Syncing;
        st.peer_agent = their_version.user_agent.clone();
        st.peer_height = state.peer_height.max(our_height);
    }
    state.request_headers(&mut peer, chain)?;

    loop {
        if opts.stopped() {
            return Err(SyncError::Stopped);
        }
        let msg = match peer.recv()? {
            Some(m) => m,
            None => {
                state.on_idle(&mut peer)?;
                continue;
            }
        };
        state.last_recv = Instant::now();
        opts.update_peer(addr, |p| p.last_seen = state.last_recv);
        match msg {
            Message::Ping(n) => peer.send(&Message::Pong(n))?,
            Message::Headers(headers) => {
                let synced = state.on_headers(&mut peer, chain, headers, opts)?;
                opts.update_peer(addr, |p| {
                    p.state = if state.synced {
                        PeerState::Synced
                    } else {
                        PeerState::Syncing
                    };
                    p.start_height = p.start_height.max(state.peer_height);
                });
                {
                    let mut st = lock(&opts.status);
                    st.peer_height = state.peer_height;
                    st.phase = if state.synced {
                        Phase::Synced
                    } else {
                        Phase::Syncing
                    };
                }
                if synced && opts.exit_on_sync {
                    return Ok(());
                }
            }
            Message::InvBlocks(hashes) => {
                let unknown = {
                    let c = lock(chain);
                    hashes.iter().any(|h| !c.contains(h))
                };
                if state.awaiting_headers.is_none() && unknown {
                    state.request_headers(&mut peer, chain)?;
                }
            }
            Message::GetHeaders { .. } => {
                // We are not a full node; answer politely with nothing.
                peer.send(&Message::Headers(Vec::new()))?;
            }
            _ => {}
        }
    }
}

struct SyncState {
    peer_height: u32,
    awaiting_headers: Option<Instant>,
    synced: bool,
    unconnected: u32,
    last_ping: Instant,
    last_recv: Instant,
    last_progress_log: Instant,
}

impl SyncState {
    fn request_headers(&mut self, peer: &mut Peer, chain: &SharedChain) -> Result<(), SyncError> {
        let locator = lock(chain).locator();
        peer.send(&Message::GetHeaders {
            locator,
            stop: Hash256::ZERO,
        })?;
        self.awaiting_headers = Some(Instant::now());
        Ok(())
    }

    fn on_idle(&mut self, peer: &mut Peer) -> Result<(), SyncError> {
        if let Some(t) = self.awaiting_headers {
            if t.elapsed() > HEADERS_RESPONSE_TIMEOUT {
                return Err(SyncError::Peer("timed out waiting for headers".into()));
            }
        }
        if self.last_recv.elapsed() > INACTIVITY_TIMEOUT {
            return Err(SyncError::Peer("peer inactive".into()));
        }
        if self.last_ping.elapsed() > PING_INTERVAL {
            peer.send(&Message::Ping(random_u64()))?;
            self.last_ping = Instant::now();
        }
        Ok(())
    }

    /// Process a `headers` message. Returns true when the peer has no more
    /// headers for us (we are synced with it).
    fn on_headers(
        &mut self,
        peer: &mut Peer,
        chain: &SharedChain,
        headers: Vec<BlockHeader>,
        opts: &SyncOptions,
    ) -> Result<bool, SyncError> {
        let was_requested = self.awaiting_headers.take().is_some();
        let received = headers.len();
        let full_batch = received == MAX_HEADERS_RESULTS;

        // Hash outside the chain lock: with several peers connected, hashing
        // under the lock would serialize them and stall readers. Split the
        // cores between the peers so parallel peers do not oversubscribe.
        let peers = if opts.peers == 0 {
            crate::node::DEFAULT_PEERS
        } else {
            opts.peers
        }
        .max(1);
        let threads = (lock(chain).threads() / peers).max(1);
        let prepared = crate::chain::HeaderChain::prepare_headers(&headers, threads);
        // Tip of the branch this batch serves, if its parent is known to us.
        let served_tip = headers
            .first()
            .and_then(|h| lock(chain).height_of(&h.prev_blockhash))
            .map(|fork| fork + received as u32)
            .unwrap_or(0);
        let outcome = lock(chain).accept_prepared(&prepared);
        let mut fork_split: Option<(u32, u32)> = None;
        match outcome {
            Ok(outcome) => {
                opts.update_peer(peer.addr, |p| {
                    p.headers_received += received;
                    p.best_height = p.best_height.max(served_tip);
                });
                if let Some(fork_height) = outcome.fork_height {
                    let tip = lock(chain).height();
                    fork_split = Some((fork_height, tip.saturating_sub(fork_height)));
                }
                self.unconnected = 0;
                let c = lock(chain);
                if outcome.reorged > 0 {
                    log(&format!(
                        "reorg: disconnected {} header(s), connected {}",
                        outcome.reorged, outcome.added
                    ));
                }
                self.peer_height = self.peer_height.max(c.height());
                if outcome.added > 0 {
                    if self.synced {
                        log_tip("new tip", &c);
                        opts.announce.new_block(c.height());
                    } else if !full_batch
                        || self.last_progress_log.elapsed() >= Duration::from_secs(2)
                    {
                        log_progress(&c, self.peer_height);
                        self.last_progress_log = Instant::now();
                    }
                }
            }
            Err(ChainError::Unconnected(_)) => {
                // Typically a block announcement on a branch we haven't seen:
                // ask for the missing headers using our locator.
                self.unconnected += 1;
                if self.unconnected > MAX_UNCONNECTED_HEADERS {
                    return Err(SyncError::Peer("too many unconnecting headers".into()));
                }
                self.request_headers(peer, chain)?;
                return Ok(false);
            }
            Err(e @ ChainError::Io(_)) => return Err(SyncError::Fatal(e)),
            Err(e) => return Err(SyncError::Peer(format!("peer sent bad headers: {}", e))),
        }

        // A valid branch that split deep below our tip and lost to our chain
        // means this peer is following a fork. Mark it not correct and ignore
        // it for the rest of the run, but only with at least two other peers
        // backing our chain at our tip.
        if let Some((fork_height, depth)) = fork_split {
            let tip = lock(chain).height();
            let others = opts.supporting_peers(peer.addr, tip);
            if should_ignore_fork(depth, others) {
                let reason = format!(
                    "following a fork: split at height {} ({} blocks below our tip), {} other peer(s) support our chain",
                    fork_height, depth, others
                );
                log(&format!("peer {} {}", peer.addr, reason));
                opts.ignore_peer(peer.addr, reason.clone());
                return Err(SyncError::Peer(reason));
            }
        }

        if full_batch {
            self.request_headers(peer, chain)?;
            return Ok(false);
        }
        if !self.synced && (was_requested || headers.is_empty()) {
            self.synced = true;
            if let Err(e) = lock(chain).flush() {
                return Err(SyncError::Fatal(e));
            }
            log_tip("synced", &lock(chain));
        }
        Ok(self.synced)
    }
}

fn handshake(
    peer: &mut Peer,
    our_height: u32,
    opts: &SyncOptions,
) -> Result<VersionMessage, SyncError> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    peer.send(&Message::Version(VersionMessage {
        version: PROTOCOL_VERSION,
        services: 0,
        timestamp: now,
        receiver: peer.addr,
        nonce: random_u64(),
        user_agent: USER_AGENT.to_string(),
        start_height: our_height as i32,
        relay: false,
    }))?;

    let started = Instant::now();
    let mut their_version = None;
    let mut got_verack = false;
    while their_version.is_none() || !got_verack {
        if opts.stopped() {
            return Err(SyncError::Stopped);
        }
        if started.elapsed() > HANDSHAKE_TIMEOUT {
            return Err(SyncError::Peer("handshake timed out".into()));
        }
        match peer.recv()? {
            Some(Message::Version(v)) => {
                if v.version < MIN_PEER_VERSION {
                    return Err(SyncError::Peer(format!(
                        "peer protocol version {} too old",
                        v.version
                    )));
                }
                if v.services & (NODE_NETWORK | NODE_NETWORK_LIMITED) == 0 {
                    return Err(SyncError::Peer("peer does not serve the chain".into()));
                }
                peer.send(&Message::Verack)?;
                their_version = Some(v);
            }
            Some(Message::Verack) => got_verack = true,
            Some(Message::Ping(n)) => peer.send(&Message::Pong(n))?,
            _ => {}
        }
    }
    Ok(their_version.unwrap())
}

pub fn random_u64() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut h = RandomState::new().build_hasher();
    h.write_u128(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    );
    h.finish()
}

fn log_progress(chain: &HeaderChain, peer_height: u32) {
    let height = chain.height();
    let pct = if peer_height > 0 {
        100.0 * height as f64 / peer_height.max(height) as f64
    } else {
        100.0
    };
    log(&format!(
        "height {:>7} ({:5.1}%)  {}  {}",
        height,
        pct,
        format_time(chain.tip_header().time),
        chain.tip_hash()
    ));
}

fn log_tip(what: &str, chain: &HeaderChain) {
    log(&format!(
        "{}: height {} hash {} time {}",
        what,
        chain.height(),
        chain.tip_hash(),
        format_time(chain.tip_header().time)
    ));
}

type LogSink = Box<dyn Fn(&str) + Send + Sync>;
static LOG_SINK: OnceLock<LogSink> = OnceLock::new();

/// Route log lines to `sink` instead of stdout. Only the first call has effect.
pub fn set_log_sink(sink: impl Fn(&str) + Send + Sync + 'static) {
    let _ = LOG_SINK.set(Box::new(sink));
}

pub fn log(msg: &str) {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let line = format!("[{}] {}", format_time(now as u32), msg);
    match LOG_SINK.get() {
        Some(sink) => sink(&line),
        None => println!("{}", colorize(&line)),
    }
}

/// Whether CLI log lines should carry ANSI colours: stdout must be a terminal
/// and `NO_COLOR` must be unset (https://no-color.org).
fn use_color() -> bool {
    static USE: OnceLock<bool> = OnceLock::new();
    *USE.get_or_init(|| std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none())
}

/// Wrap a formatted log line in ANSI colours. The timestamp is dim; the message
/// takes a colour from its severity (red failures, yellow warnings, green
/// milestones, blue network/storage activity). Within a message, hashes are
/// magenta and standalone numbers bold cyan.
fn colorize(line: &str) -> String {
    if !use_color() {
        return line.to_string();
    }
    const DIM: &str = "\x1b[2m";
    const RED: &str = "\x1b[31m";
    const YELLOW: &str = "\x1b[33m";
    const GREEN: &str = "\x1b[32m";
    const BLUE: &str = "\x1b[34m";
    const MAGENTA: &str = "\x1b[35m";
    const NUMBER: &str = "\x1b[1;36m";
    const RESET: &str = "\x1b[0m";

    let (ts, msg) = match line.find("] ") {
        Some(i) if line.starts_with('[') => (&line[..=i], &line[i + 2..]),
        _ => ("", line),
    };
    let lower = msg.to_ascii_lowercase();
    let has = |keys: &[&str]| keys.iter().any(|k| lower.contains(k));
    let base = if has(&[
        "cannot", "failed", "error", "panicked", "stopped", "invalid", "rejected",
    ]) {
        RED
    } else if has(&[
        "warning",
        "discarding",
        "rewriting",
        "resetting",
        "retrying",
        "no peer",
    ]) {
        YELLOW
    } else if has(&[
        "ready",
        "loaded",
        "synced",
        "new tip",
        "connected",
        "sync started",
        "starting",
    ]) {
        GREEN
    } else if has(&[
        "connecting",
        "dns seed",
        "network",
        "peer",
        "read ",
        "verif",
        "opening",
        "header store",
    ]) {
        BLUE
    } else {
        ""
    };

    // Colour hashes and numbers inside the message, then return to the base colour.
    let mut body = String::with_capacity(msg.len() + 32);
    if !base.is_empty() {
        body.push_str(base);
    }
    for token in msg.split_inclusive(' ') {
        let core = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let colour = if core.len() == 64 && core.bytes().all(|b| b.is_ascii_hexdigit()) {
            MAGENTA
        } else if !core.is_empty() && core.bytes().all(|b| b.is_ascii_digit()) {
            NUMBER
        } else {
            ""
        };
        if colour.is_empty() {
            body.push_str(token);
        } else {
            body.push_str(&token.replacen(core, &format!("{colour}{core}{RESET}{base}"), 1));
        }
    }
    if !base.is_empty() {
        body.push_str(RESET);
    }
    if ts.is_empty() {
        body
    } else {
        format!("{DIM}{ts}{RESET} {body}")
    }
}

/// Format a unix timestamp as `YYYY-MM-DD HH:MM:SS` (UTC).
pub fn format_time(ts: u32) -> String {
    let secs = ts as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + (month <= 2) as i64;
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        year,
        month,
        day,
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fork_rule_needs_depth_and_two_others() {
        assert!(!should_ignore_fork(9, 5));
        assert!(!should_ignore_fork(10, 1));
        assert!(should_ignore_fork(10, 2));
        assert!(should_ignore_fork(25, 3));
    }

    #[test]
    fn fork_peer_is_marked_and_ignored() {
        let opts = SyncOptions::default();
        let fork: SocketAddr = "1.2.3.4:8333".parse().unwrap();
        let others: Vec<SocketAddr> = ["5.6.7.8:8333", "9.10.11.12:8333", "13.14.15.16:8333"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        opts.register_peer(fork);
        for addr in &others {
            opts.register_peer(*addr);
            opts.update_peer(*addr, |p| {
                p.state = PeerState::Synced;
                p.best_height = 100;
            });
        }
        // Only peers at our tip count, and never the peer itself.
        assert_eq!(opts.supporting_peers(fork, 100), 3);
        assert_eq!(opts.supporting_peers(fork, 101), 0);

        opts.ignore_peer(fork, "following a fork".into());
        assert!(opts.is_ignored(&fork));
        let st = lock(&opts.status);
        let p = st.peers.iter().find(|p| p.addr == fork).unwrap();
        assert_eq!(p.state, PeerState::Fork);
        assert_eq!(p.state.label(), "not correct (fork)");
        assert!(!p.state.connected());
        drop(st);
        // A later disconnect (dropping the connection) keeps the fork mark.
        opts.disconnect_peer(fork, "connection closed".into());
        let st = lock(&opts.status);
        assert_eq!(
            st.peers.iter().find(|p| p.addr == fork).unwrap().state,
            PeerState::Fork
        );
    }

    #[test]
    fn format_time() {
        assert_eq!(super::format_time(1231006505), "2009-01-03 18:15:05");
        assert_eq!(super::format_time(0), "1970-01-01 00:00:00");
    }
}
