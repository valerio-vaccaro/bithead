//! Peer discovery and the multi-peer sync loop.

use crate::chain::ChainError;
use crate::sync::{self, Phase, SharedChain, SyncError, SyncOptions, lock, log};
use std::collections::{HashSet, VecDeque};
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// Peers held open in parallel when `SyncOptions::peers` is `0`.
/// This is only the default: the maximum number of simultaneous peers is
/// settable above it (see `SyncOptions::peers` / `--max-peers`), up to the
/// hard safety cap `MAX_PEERS`.
pub const DEFAULT_PEERS: usize = 8;
/// Hard safety cap on simultaneous peers, whatever limit is requested.
pub const MAX_PEERS: usize = 256;

/// Effective simultaneous-peer limit for a requested value:
/// `0` means `DEFAULT_PEERS`, anything else is clamped to `1..=MAX_PEERS`.
pub fn effective_peers(requested: usize) -> usize {
    if requested == 0 {
        DEFAULT_PEERS
    } else {
        requested.clamp(1, MAX_PEERS)
    }
}

/// Supplies peer addresses, from manual `connect` entries or DNS seeds.
struct AddrSource {
    manual: Vec<String>,
    seeds: &'static [&'static str],
    port: u16,
    queue: VecDeque<SocketAddr>,
}

impl AddrSource {
    /// Next queued address, refilling the queue first if it is empty.
    fn pop(&mut self) -> Option<SocketAddr> {
        if self.queue.is_empty() {
            self.refill();
        }
        self.queue.pop_front()
    }

    fn refill(&mut self) {
        let jobs: Vec<String> = if !self.manual.is_empty() {
            self.manual
                .iter()
                .map(|host| {
                    if host.parse::<SocketAddr>().is_ok() || has_port(host) {
                        host.clone()
                    } else {
                        format!(
                            "{}:{}",
                            host.trim_start_matches('[').trim_end_matches(']'),
                            self.port
                        )
                    }
                })
                .collect()
        } else {
            self.seeds
                .iter()
                .map(|seed| format!("{}:{}", seed, self.port))
                .collect()
        };
        // Resolve every seed in parallel: DNS latency is paid once, not per seed.
        let resolved = resolve_all(&jobs);
        let mut found = Vec::new();
        for (job, result) in jobs.iter().zip(resolved) {
            match result {
                Ok(addrs) => {
                    if self.manual.is_empty() {
                        log(&format!(
                            "dns seed {} returned {} address(es)",
                            job,
                            addrs.len()
                        ));
                        found.extend(addrs);
                    } else {
                        found.extend(addrs.into_iter().take(1));
                    }
                }
                Err(e) => {
                    if self.manual.is_empty() {
                        log(&format!("dns seed {} failed: {}", job, e));
                    } else {
                        log(&format!("cannot resolve {}: {}", job, e));
                    }
                }
            }
        }
        if self.manual.is_empty() {
            shuffle(&mut found);
            // Prefer IPv4, which is reachable from more hosts.
            found.sort_by_key(|a| a.is_ipv6());
        }
        let mut seen = HashSet::new();
        self.queue
            .extend(found.into_iter().filter(|a| seen.insert(*a)));
    }
}

/// Resolve host names on one thread per name when there are several.
fn resolve_all(jobs: &[String]) -> Vec<std::io::Result<Vec<SocketAddr>>> {
    let one = |job: &String| resolve(job).map_err(|e| std::io::Error::new(e.kind(), e.to_string()));
    if jobs.len() <= 1 {
        return jobs.iter().map(one).collect();
    }
    thread::scope(|s| {
        let workers: Vec<_> = jobs.iter().map(|job| s.spawn(|| one(job))).collect();
        workers
            .into_iter()
            .map(|w| w.join().expect("resolver thread panicked"))
            .collect()
    })
}

fn has_port(host: &str) -> bool {
    match host.rsplit_once(':') {
        Some((h, p)) => !h.contains(':') && p.parse::<u16>().is_ok(),
        None => false,
    }
}

fn resolve(hostport: &str) -> std::io::Result<Vec<SocketAddr>> {
    Ok(hostport.to_socket_addrs()?.collect())
}

fn shuffle<T>(v: &mut [T]) {
    for i in (1..v.len()).rev() {
        let j = (sync::random_u64() % (i as u64 + 1)) as usize;
        v.swap(i, j);
    }
}

/// Sleep in short steps; returns false if the stop flag was raised.
fn sleep_unless_stopped(total: Duration, opts: &SyncOptions) -> bool {
    let step = Duration::from_millis(200);
    let mut slept = Duration::ZERO;
    while slept < total {
        if opts.stopped() {
            return false;
        }
        thread::sleep(step);
        slept += step;
    }
    !opts.stopped()
}

/// Next peer address from the shared source, waiting while none is known.
fn next_addr(addrs: &Mutex<AddrSource>, opts: &SyncOptions) -> Option<SocketAddr> {
    loop {
        if opts.stopped() {
            return None;
        }
        if let Some(a) = lock(addrs).pop() {
            return Some(a);
        }
        log("no peer addresses available, retrying in 10s");
        if !sleep_unless_stopped(Duration::from_secs(10), opts) {
            return None;
        }
    }
}

/// Sync from several peers in parallel, moving on whenever a peer fails.
///
/// Peers race on the same tip: the fastest peer's batch is connected first
/// and the slower copies are then skipped as duplicates, so wall-clock sync
/// tracks the fastest node instead of one arbitrary node. Returns `Ok(())`
/// when synced (with `exit_on_sync`) or when the stop flag is raised, and
/// `Err` on a local storage failure.
pub fn run(
    chain: &SharedChain,
    connect: Vec<String>,
    opts: &SyncOptions,
) -> Result<(), ChainError> {
    let params = lock(chain).params().clone();
    let manual = !connect.is_empty();
    let requested = effective_peers(opts.peers);
    if opts.peers > MAX_PEERS {
        log(&format!(
            "requested {} peers, capped at the {} peer safety limit",
            opts.peers, MAX_PEERS
        ));
    }
    let peers = if manual {
        requested.min(connect.len())
    } else {
        requested
    };
    let addrs = Arc::new(Mutex::new(AddrSource {
        manual: connect,
        seeds: params.dns_seeds,
        port: params.default_port,
        queue: VecDeque::new(),
    }));
    let fatal: Arc<Mutex<Option<ChainError>>> = Arc::new(Mutex::new(None));
    let synced = Arc::new(AtomicBool::new(false));
    log(&format!("syncing from up to {} peer(s) in parallel", peers));

    thread::scope(|s| {
        for _ in 0..peers {
            let addrs = Arc::clone(&addrs);
            let fatal = Arc::clone(&fatal);
            let synced = Arc::clone(&synced);
            s.spawn(move || {
                loop {
                    if opts.stopped() || lock(&fatal).is_some() {
                        break;
                    }
                    opts.set_phase(Phase::Connecting);
                    let Some(addr) = next_addr(&addrs, opts) else {
                        break;
                    };
                    match sync::sync_with_peer(chain, addr, opts) {
                        Ok(()) => {
                            synced.store(true, Ordering::Relaxed);
                            opts.stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        Err(SyncError::Stopped) => break,
                        Err(SyncError::Fatal(e)) => {
                            *lock(&fatal) = Some(e);
                            opts.stop.store(true, Ordering::Relaxed);
                            break;
                        }
                        Err(e) => {
                            log(&format!("peer {}: {}", addr, e));
                            if manual && !sleep_unless_stopped(Duration::from_secs(5), opts) {
                                break;
                            }
                        }
                    }
                }
            });
        }
    });

    let result = match lock(&fatal).take() {
        Some(e) => Err(e),
        None => Ok(()),
    };
    let mut st = lock(&opts.status);
    st.phase = if result.is_ok()
        && (synced.load(Ordering::Relaxed) || (st.phase == Phase::Synced && !opts.stopped()))
    {
        Phase::Synced
    } else {
        Phase::Stopped
    };
    st.peer = None;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chain::HeaderChain;
    use crate::header::BlockHeader;
    use crate::p2p::{
        MSG_HEADER_SIZE, Message, MessageHeader, NODE_NETWORK, PROTOCOL_VERSION, VersionMessage,
    };
    use crate::params::Network;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering as AtomicOrdering;

    // Mainnet blocks 1 and 2 (same vectors as in chain::tests).
    const BLOCK1: &str = "010000006fe28c0ab6f1b372c1a6a246ae63f74f931e8365e15a089c68d6190000000000982051fd1e4ba744bbbe680e1fee14677ba1a3c3540bf7b1cdb606e857233e0e61bc6649ffff001d01e36299";
    const BLOCK2: &str = "010000004860eb18bf1b1620e37e9490fc8a427514416fd75159ab86688e9a8300000000d5fdcc541e25de1c7a5addedf24858b8bb665c9f36ef744ee42c316022c90f9bb0bc6649ffff001d08d2bd61";

    fn header(hex: &str) -> BlockHeader {
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        BlockHeader::from_bytes(bytes[..80].try_into().unwrap())
    }

    fn read_msg(stream: &mut std::net::TcpStream, magic: [u8; 4]) -> Option<Message> {
        let mut head = [0u8; MSG_HEADER_SIZE];
        stream.read_exact(&mut head).ok()?;
        let hdr = MessageHeader::decode(&head, magic).ok()?;
        let mut payload = vec![0u8; hdr.length as usize];
        stream.read_exact(&mut payload).ok()?;
        Message::decode(&hdr.command, &payload).ok()
    }

    /// Serve blocks 1-2 to one connecting client, then close on disconnect.
    fn fake_peer(magic: [u8; 4], headers: Vec<BlockHeader>) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            let (mut stream, peer) = listener.accept().unwrap();
            while let Some(msg) = read_msg(&mut stream, magic) {
                match msg {
                    Message::Version(_) => {
                        let version = Message::Version(VersionMessage {
                            version: PROTOCOL_VERSION,
                            services: NODE_NETWORK,
                            timestamp: 0,
                            receiver: peer,
                            nonce: 1,
                            user_agent: "/fake/".into(),
                            start_height: 2,
                            relay: false,
                        });
                        if stream.write_all(&version.encode(magic)).is_err()
                            || stream.write_all(&Message::Verack.encode(magic)).is_err()
                        {
                            return;
                        }
                    }
                    Message::GetHeaders { .. } => {
                        // On failure the next read fails and ends the loop.
                        let _ = stream.write_all(&Message::Headers(headers.clone()).encode(magic));
                    }
                    _ => {}
                }
            }
        });
        addr
    }

    #[test]
    fn effective_peers_default_is_not_the_maximum() {
        assert_eq!(effective_peers(0), DEFAULT_PEERS);
        assert_eq!(DEFAULT_PEERS, 8);
        assert_eq!(effective_peers(1), 1);
        assert_eq!(effective_peers(32), 32);
        assert_eq!(effective_peers(MAX_PEERS), MAX_PEERS);
        assert_eq!(effective_peers(MAX_PEERS + 1), MAX_PEERS);
    }

    #[test]
    fn syncs_from_two_peers_in_parallel() {
        let dir: PathBuf =
            std::env::temp_dir().join(format!("bithead-test-nodes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let params = Network::Mainnet.params();
        let chain = Arc::new(Mutex::new(HeaderChain::open(params.clone(), &dir).unwrap()));
        let headers = vec![header(BLOCK1), header(BLOCK2)];
        let addrs: Vec<String> = (0..2)
            .map(|_| fake_peer(params.magic, headers.clone()).to_string())
            .collect();

        let opts = SyncOptions {
            exit_on_sync: true,
            peers: 2,
            ..Default::default()
        };
        let run_opts = opts.clone();
        let run_chain = Arc::clone(&chain);
        let handle = thread::spawn(move || run(&run_chain, addrs, &run_opts));
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !handle.is_finished() && std::time::Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        if !handle.is_finished() {
            opts.stop.store(true, AtomicOrdering::Relaxed);
            panic!("multi-peer sync did not finish in 15s");
        }
        handle.join().unwrap().unwrap();
        assert_eq!(lock(&chain).height(), 2);
        let status = lock(&opts.status);
        assert_eq!(status.peers.len(), 2, "both fake peers should be tracked");
        for p in &status.peers {
            assert_eq!(p.state, crate::sync::PeerState::Disconnected);
        }
        // The faster peer may finish and stop the slower one before it serves
        // anything, so only the aggregate is deterministic.
        let served: usize = status.peers.iter().map(|p| p.headers_received).sum();
        assert!(served >= 2, "peers served {} headers", served);
        assert!(
            status
                .peers
                .iter()
                .any(|p| p.user_agent == "/fake/" && p.version == PROTOCOL_VERSION),
            "at least one peer should complete its handshake: {:?}",
            status
                .peers
                .iter()
                .map(|p| &p.user_agent)
                .collect::<Vec<_>>()
        );
        drop(status);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
