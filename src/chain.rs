//! Header chain: contextual validation, best-chain selection and on-disk storage.
//!
//! Headers are stored as raw 80-byte records (genesis first) in
//! `<datadir>/<network>/headers.dat`, so the file offset of a header is
//! `height * 80`.

use crate::hash::Hash256;
use crate::header::{BlockHeader, HEADER_SIZE};
use crate::params::Params;
use crate::sync::log;
use crate::uint::U256;
use std::collections::HashMap;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const MEDIAN_TIME_SPAN: usize = 11;
/// Parallel tasks spawned per thread when re-verifying the store; more tasks
/// than threads keeps every core busy when one task hits a costly retarget.
const VERIFY_TASKS_PER_THREAD: usize = 8;
/// Persisted headers written before an `fsync` is forced. A crash loses at
/// most this tail, which the next startup check discards like any corrupt tail.
const FLUSH_HEADERS: usize = 32_768;
/// Below this many headers, hashing stays on the calling thread.
const PARALLEL_MIN: usize = 512;
const MAX_FUTURE_BLOCK_TIME: u32 = 2 * 60 * 60;
/// BIP94: the first block of a period may not be more than this before its parent.
const MAX_TIMEWARP: u32 = 600;

#[derive(Debug)]
pub enum ChainError {
    /// The first header's parent is unknown.
    Unconnected(Hash256),
    /// Headers in the batch do not form a chain.
    NonContinuous,
    Invalid {
        height: u32,
        hash: Hash256,
        reason: String,
    },
    Io(io::Error),
}

impl fmt::Display for ChainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChainError::Unconnected(h) => {
                write!(f, "headers do not connect (unknown parent {})", h)
            }
            ChainError::NonContinuous => write!(f, "headers are not continuous"),
            ChainError::Invalid {
                height,
                hash,
                reason,
            } => {
                write!(
                    f,
                    "invalid header {} at height {}: {}",
                    hash, height, reason
                )
            }
            ChainError::Io(e) => write!(f, "storage error: {}", e),
        }
    }
}

impl std::error::Error for ChainError {}

impl From<io::Error> for ChainError {
    fn from(e: io::Error) -> Self {
        ChainError::Io(e)
    }
}

#[derive(Clone, Copy)]
struct Entry {
    header: BlockHeader,
    hash: Hash256,
    chainwork: U256,
}

/// A best-chain header with its derived data.
#[derive(Clone, Debug)]
pub struct HeaderInfo {
    pub height: u32,
    pub header: BlockHeader,
    pub hash: Hash256,
    /// Cumulative work up to and including this header.
    pub chainwork: U256,
}

/// Result of feeding a batch of headers to the chain.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AcceptOutcome {
    /// Number of headers newly added to the best chain.
    pub added: usize,
    /// Number of best-chain headers disconnected by a reorganization.
    pub reorged: usize,
    /// Height where a valid branch split from the best chain, when that
    /// branch was ignored because it has no more work than the best chain.
    /// `height() - fork_height` is how deep the split is.
    pub fork_height: Option<u32>,
}

/// Fast hasher for the hash index. Keys are SHA-256 outputs, so they are
/// already uniformly distributed and do not need SipHash's keyed mixing.
#[derive(Default)]
struct Hash256Hasher(u64);

impl std::hash::Hasher for Hash256Hasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        let mut state = if self.0 == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            self.0
        };
        for chunk in bytes.chunks_exact(8) {
            state = (state ^ u64::from_le_bytes(chunk.try_into().unwrap()))
                .wrapping_mul(0x9e37_79b9_7f4a_7c15);
            state ^= state >> 29;
        }
        for &b in &bytes[bytes.len() / 8 * 8..] {
            state = (state ^ b as u64).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            state ^= state >> 32;
        }
        self.0 = state;
    }
}

type Index = HashMap<Hash256, u32, std::hash::BuildHasherDefault<Hash256Hasher>>;

pub struct HeaderChain {
    params: Params,
    entries: Vec<Entry>,
    index: Index,
    file: File,
    path: PathBuf,
    threads: usize,
    unsynced: usize,
}

/// Resolve a thread count: `0` means one thread per available core.
pub fn resolve_threads(threads: usize) -> usize {
    if threads > 0 {
        threads
    } else {
        thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
    }
}

impl Drop for HeaderChain {
    fn drop(&mut self) {
        if self.unsynced > 0 {
            let _ = self.file.sync_data();
        }
    }
}

impl HeaderChain {
    /// Open (or create) the header store and re-validate everything in it.
    pub fn open(params: Params, datadir: &Path) -> Result<HeaderChain, ChainError> {
        Self::open_with_threads(params, datadir, 0)
    }

    /// Like [`Self::open`], with an explicit worker-thread count (`0` = cores).
    pub fn open_with_threads(
        params: Params,
        datadir: &Path,
        threads: usize,
    ) -> Result<HeaderChain, ChainError> {
        let dir = datadir.join(params.network.name());
        fs::create_dir_all(&dir)?;
        let path = dir.join("headers.dat");
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;

        let started = Instant::now();
        let mut raw = Vec::new();
        file.read_to_end(&mut raw)?;
        let total_records = raw.len() / HEADER_SIZE;
        log(&format!(
            "read {} ({} bytes, {} record(s){})",
            path.display(),
            raw.len(),
            total_records,
            if raw.len() % HEADER_SIZE != 0 {
                ", trailing partial record"
            } else {
                ""
            }
        ));

        let threads = resolve_threads(threads);
        let genesis = params.genesis;
        let mut chain = HeaderChain {
            entries: vec![Entry {
                header: genesis,
                hash: params.genesis_hash,
                chainwork: genesis.work(),
            }],
            index: {
                let mut index = Index::default();
                index.insert(params.genesis_hash, 0);
                index
            },
            params,
            file,
            path,
            threads,
            unsynced: 0,
        };

        let first_ok = raw.len() >= HEADER_SIZE
            && BlockHeader::from_bytes(raw[..HEADER_SIZE].try_into().unwrap()) == genesis;

        if first_ok {
            let stored = &raw[HEADER_SIZE..total_records * HEADER_SIZE];
            log(&format!(
                "verifying {} stored header(s) against {} rules on {} thread(s)…",
                stored.len() / HEADER_SIZE,
                chain.params.network,
                threads
            ));
            chain.verify_stored(stored);
        } else if !raw.is_empty() {
            log(&format!(
                "warning: {} does not start with the {} genesis header, resetting it",
                chain.path.display(),
                chain.params.network
            ));
        } else {
            log(&format!(
                "{} is empty, starting from the {} genesis header",
                chain.path.display(),
                chain.params.network
            ));
        }

        // Rewrite the file if it held anything beyond the validated chain.
        let valid_len = chain.entries.len() as u64 * HEADER_SIZE as u64;
        if raw.len() as u64 != valid_len {
            log(&format!(
                "rewriting {}: keeping {} of {} record(s), dropping {} byte(s)",
                chain.path.display(),
                chain.entries.len(),
                total_records,
                (raw.len() as u64).saturating_sub(valid_len)
            ));
            chain.truncate_file(0)?;
            let bytes: Vec<u8> = chain
                .entries
                .iter()
                .flat_map(|e| e.header.serialize())
                .collect();
            chain.file.write_all(&bytes)?;
            chain.file.sync_data()?;
        }
        log(&format!(
            "header store ready: {} header(s), tip {} at height {} (opened in {:.2}s)",
            chain.entries.len(),
            chain.tip_hash(),
            chain.height(),
            started.elapsed().as_secs_f64()
        ));
        Ok(chain)
    }

    /// Worker threads used for hashing and for the startup check.
    pub fn threads(&self) -> usize {
        self.threads
    }

    /// Force any deferred persisted headers to disk.
    pub fn flush(&mut self) -> Result<(), ChainError> {
        if self.unsynced > 0 {
            self.file.sync_data()?;
            self.unsynced = 0;
        }
        Ok(())
    }

    /// Re-validate raw stored records (everything after the genesis record).
    /// Parsing, hashing and the contextual checks all run in parallel; only
    /// the cumulative-work prefix sum and the index build stay sequential.
    /// A corrupt tail loses only the suffix from the first bad header.
    fn verify_stored(&mut self, stored: &[u8]) {
        let total = stored.len() / HEADER_SIZE;
        if total == 0 {
            return;
        }
        let threads = self.threads;
        let prepared = prepare_records(stored, threads);

        // Sequential prefix sum: one 256-bit addition per header.
        let genesis = self.entries[0];
        let mut entries: Vec<Entry> = Vec::with_capacity(total + 1);
        entries.push(Entry {
            header: genesis.header,
            hash: genesis.hash,
            chainwork: genesis.chainwork,
        });
        let mut chainwork = genesis.chainwork;
        for p in &prepared {
            chainwork = chainwork + p.work;
            entries.push(Entry {
                header: p.header,
                hash: p.hash,
                chainwork,
            });
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as u32)
            .unwrap_or(0);
        let first_bad = validate_entries(&self.params, &entries, threads, now);
        let valid = match first_bad {
            Some((height, hash, reason)) => {
                log(&format!(
                    "warning: discarding stored headers from height {}: invalid header {} at height {}: {}",
                    height, hash, height, reason
                ));
                height as usize
            }
            None => entries.len(),
        };
        entries.truncate(valid);
        log(&format!(
            "verified {}/{} stored header(s), height {}",
            valid - 1,
            total,
            valid - 1
        ));

        self.index.reserve(valid);
        for (height, e) in entries.iter().enumerate().skip(1) {
            self.index.insert(e.hash, height as u32);
        }
        self.entries = entries;
    }

    pub fn params(&self) -> &Params {
        &self.params
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn height(&self) -> u32 {
        (self.entries.len() - 1) as u32
    }

    pub fn tip_hash(&self) -> Hash256 {
        self.entries.last().unwrap().hash
    }

    pub fn tip_header(&self) -> &BlockHeader {
        &self.entries.last().unwrap().header
    }

    pub fn tip_chainwork(&self) -> U256 {
        self.entries.last().unwrap().chainwork
    }

    pub fn contains(&self, hash: &Hash256) -> bool {
        self.index.contains_key(hash)
    }

    pub fn height_of(&self, hash: &Hash256) -> Option<u32> {
        self.index.get(hash).copied()
    }

    pub fn get(&self, height: u32) -> Option<HeaderInfo> {
        self.entries.get(height as usize).map(|e| HeaderInfo {
            height,
            header: e.header,
            hash: e.hash,
            chainwork: e.chainwork,
        })
    }

    /// Block locator: the last 10 hashes, then exponentially sparser, ending with genesis.
    pub fn locator(&self) -> Vec<Hash256> {
        let mut out = Vec::new();
        let mut height = self.height() as i64;
        let mut step = 1i64;
        while height > 0 {
            out.push(self.entries[height as usize].hash);
            if out.len() >= 10 {
                step *= 2;
            }
            height -= step;
        }
        out.push(self.params.genesis_hash);
        out
    }

    /// Hash and work for a batch, computed on `threads` workers. Callers that
    /// hold no chain lock (the sync loop) run this before locking, so hashing
    /// never blocks other peers or readers.
    pub fn prepare_headers(headers: &[BlockHeader], threads: usize) -> Vec<Prepared> {
        prepare(headers, resolve_threads(threads))
    }

    /// Validate and connect a batch of consecutive headers received from a peer.
    pub fn accept(&mut self, headers: &[BlockHeader]) -> Result<AcceptOutcome, ChainError> {
        let prepared = prepare(headers, self.threads);
        self.connect(&prepared, true)
    }

    /// Connect a batch already hashed by [`Self::prepare_headers`].
    pub fn accept_prepared(&mut self, headers: &[Prepared]) -> Result<AcceptOutcome, ChainError> {
        self.connect(headers, true)
    }

    fn connect(
        &mut self,
        headers: &[Prepared],
        persist: bool,
    ) -> Result<AcceptOutcome, ChainError> {
        // Skip headers we already have on the best chain.
        let mut skip = 0;
        let mut fork_height = match headers.first() {
            None => return Ok(AcceptOutcome::default()),
            Some(h) => *self
                .index
                .get(&h.header.prev_blockhash)
                .ok_or(ChainError::Unconnected(h.header.prev_blockhash))?,
        };
        for h in headers {
            match self.entries.get(fork_height as usize + 1) {
                Some(e) if e.header == h.header => {
                    fork_height += 1;
                    skip += 1;
                }
                _ => break,
            }
        }
        let new_headers = &headers[skip..];
        if new_headers.is_empty() {
            return Ok(AcceptOutcome::default());
        }

        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as u32)
            .unwrap_or(0);
        let mut branch: Vec<Entry> = Vec::with_capacity(new_headers.len());
        for header in new_headers {
            let prev_height = fork_height + branch.len() as u32;
            let height = prev_height + 1;
            let view = BranchView {
                base: &self.entries[..=fork_height as usize],
                branch: &branch,
            };
            let prev = view.get(prev_height);
            let hash = header.hash;
            if header.header.prev_blockhash != prev.hash {
                return Err(ChainError::NonContinuous);
            }
            if let Err(reason) =
                check_header(&self.params, &view, &header.header, &hash, height, now)
            {
                return Err(ChainError::Invalid {
                    height,
                    hash,
                    reason,
                });
            }
            let chainwork = prev.chainwork + header.work;
            branch.push(Entry {
                header: header.header,
                hash,
                chainwork,
            });
        }

        let reorged = self.height() - fork_height;
        if reorged > 0 && branch.last().unwrap().chainwork <= self.tip_chainwork() {
            // Valid but not more work than our best chain: ignore it, and
            // report the split so the caller can spot a peer on a fork.
            return Ok(AcceptOutcome {
                fork_height: Some(fork_height),
                ..Default::default()
            });
        }

        for e in self.entries.drain(fork_height as usize + 1..) {
            self.index.remove(&e.hash);
        }
        if persist {
            self.truncate_file(fork_height as u64 + 1)?;
            let mut bytes = Vec::with_capacity(branch.len() * HEADER_SIZE);
            for e in &branch {
                bytes.extend_from_slice(&e.header.serialize());
            }
            self.file.write_all(&bytes)?;
            // Defer the fsync: it dominated batch cost during initial sync.
            self.unsynced += branch.len();
            if self.unsynced >= FLUSH_HEADERS {
                self.file.sync_data()?;
                self.unsynced = 0;
            }
        }
        let added = branch.len();
        for e in branch {
            self.index.insert(e.hash, self.entries.len() as u32);
            self.entries.push(e);
        }
        Ok(AcceptOutcome {
            added,
            reorged: reorged as usize,
            fork_height: None,
        })
    }

    fn truncate_file(&mut self, headers: u64) -> io::Result<()> {
        let len = headers * HEADER_SIZE as u64;
        self.file.set_len(len)?;
        self.file.seek(SeekFrom::Start(len))?;
        Ok(())
    }
}

/// A header with the context-free values (hash and work) already computed.
#[derive(Clone, Copy)]
pub struct Prepared {
    header: BlockHeader,
    hash: Hash256,
    work: U256,
}

impl Prepared {
    fn new(header: &BlockHeader, work_cache: &mut HashMap<u32, U256>) -> Prepared {
        // Work depends only on `bits`, and a difficulty period shares one
        // `bits` for up to 2016 headers, so the costly 256-bit division that
        // `work()` performs runs once per distinct `bits` per worker.
        let work = *work_cache
            .entry(header.bits)
            .or_insert_with(|| header.work());
        Prepared {
            header: *header,
            hash: header.hash(),
            work,
        }
    }
}

fn prepare_chunk(headers: &[BlockHeader]) -> Vec<Prepared> {
    let mut cache = HashMap::new();
    headers
        .iter()
        .map(|h| Prepared::new(h, &mut cache))
        .collect()
}

/// Compute hashes and work for `headers`, spreading the (CPU-bound) work over
/// `threads` cores. Output order matches input order.
fn prepare(headers: &[BlockHeader], threads: usize) -> Vec<Prepared> {
    if threads <= 1 || headers.len() < PARALLEL_MIN {
        return prepare_chunk(headers);
    }
    let per = headers.len().div_ceil(threads);
    thread::scope(|s| {
        let workers: Vec<_> = headers
            .chunks(per)
            .map(|hs| s.spawn(move || prepare_chunk(hs)))
            .collect();
        let mut out = Vec::with_capacity(headers.len());
        for w in workers {
            out.extend(w.join().expect("hashing thread panicked"));
        }
        out
    })
}

/// Records per parallel task: several tasks per thread for load balancing.
fn task_len(total: usize, threads: usize) -> usize {
    total
        .div_ceil(threads.max(1) * VERIFY_TASKS_PER_THREAD)
        .max(1)
}

/// Parse, hash and price raw stored records in parallel.
fn prepare_records(stored: &[u8], threads: usize) -> Vec<Prepared> {
    let total = stored.len() / HEADER_SIZE;
    if threads <= 1 || total < PARALLEL_MIN {
        let mut cache = HashMap::new();
        return stored
            .chunks_exact(HEADER_SIZE)
            .map(|r| Prepared::new(&BlockHeader::from_bytes(r.try_into().unwrap()), &mut cache))
            .collect();
    }
    let records_per_task = task_len(total, threads);
    let byte_per_task = records_per_task * HEADER_SIZE;
    thread::scope(|s| {
        let workers: Vec<_> = stored
            .chunks(byte_per_task)
            .map(|bytes| {
                s.spawn(move || {
                    let mut cache = HashMap::new();
                    bytes
                        .chunks_exact(HEADER_SIZE)
                        .map(|r| {
                            Prepared::new(
                                &BlockHeader::from_bytes(r.try_into().unwrap()),
                                &mut cache,
                            )
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let mut out = Vec::with_capacity(total);
        for w in workers {
            out.extend(w.join().expect("hashing thread panicked"));
        }
        out
    })
}

/// Contextually validate `entries[1..]` in parallel, returning the first bad
/// `(height, hash, reason)`. Every check reads only headers below its own
/// height, so workers share the entry slice read-only; the testnet
/// min-difficulty walk-back stays inside each worker's sequential scan.
fn validate_entries(
    params: &Params,
    entries: &[Entry],
    threads: usize,
    now: u32,
) -> Option<(u32, Hash256, String)> {
    let total = entries.len().saturating_sub(1);
    if total == 0 {
        return None;
    }
    let check_range = |start: usize, end: usize| -> Option<(u32, Hash256, String)> {
        let view = BranchView {
            base: entries,
            branch: &[],
        };
        for height in start as u32 + 1..=end as u32 {
            let entry = &entries[height as usize];
            if entry.header.prev_blockhash != entries[height as usize - 1].hash {
                return Some((height, entry.hash, "headers are not continuous".into()));
            }
            if let Err(reason) =
                check_header(params, &view, &entry.header, &entry.hash, height, now)
            {
                return Some((height, entry.hash, reason));
            }
        }
        None
    };
    if threads <= 1 || total < PARALLEL_MIN {
        return check_range(0, total);
    }
    let per = task_len(total, threads);
    let results: Vec<_> = thread::scope(|s| {
        let workers: Vec<_> = (0..total)
            .step_by(per)
            .map(|start| s.spawn(move || check_range(start, (start + per).min(total))))
            .collect();
        workers
            .into_iter()
            .map(|w| w.join().expect("validation thread panicked"))
            .collect()
    });
    results
        .into_iter()
        .flatten()
        .min_by_key(|(height, _, _)| *height)
}

/// The best chain up to a fork point followed by a candidate branch.
struct BranchView<'a> {
    base: &'a [Entry],
    branch: &'a [Entry],
}

impl BranchView<'_> {
    fn get(&self, height: u32) -> &Entry {
        let h = height as usize;
        if h < self.base.len() {
            &self.base[h]
        } else {
            &self.branch[h - self.base.len()]
        }
    }
}

fn median_time_past(view: &BranchView, height: u32) -> u32 {
    let start = (height as usize + 1).saturating_sub(MEDIAN_TIME_SPAN) as u32;
    let mut times = [0u32; MEDIAN_TIME_SPAN];
    let n = (height - start) as usize + 1;
    for (slot, h) in times.iter_mut().zip(start..=height) {
        *slot = view.get(h).header.time;
    }
    let times = &mut times[..n];
    times.sort_unstable();
    times[n / 2]
}

/// Contextual header checks, following Bitcoin Core's CheckBlockHeader and
/// ContextualCheckBlockHeader.
fn check_header(
    params: &Params,
    view: &BranchView,
    header: &BlockHeader,
    hash: &Hash256,
    height: u32,
    now: u32,
) -> Result<(), String> {
    let prev = &view.get(height - 1).header;

    let target = header.target().ok_or("invalid nBits")?;
    if target > params.pow_limit {
        return Err("target above proof-of-work limit".into());
    }
    if U256::from_le_bytes(&hash.0) > target {
        return Err("hash does not meet target".into());
    }

    let expected = next_work_required(params, view, height - 1, header);
    if header.bits != expected {
        return Err(format!(
            "bad difficulty bits {:08x}, expected {:08x}",
            header.bits, expected
        ));
    }

    if header.time <= median_time_past(view, height - 1) {
        return Err("timestamp not after median time past".into());
    }
    if params.enforce_bip94
        && height % params.difficulty_adjustment_interval() == 0
        && header.time < prev.time.saturating_sub(MAX_TIMEWARP)
    {
        return Err("timewarp attack (BIP94)".into());
    }
    if header.time > now.saturating_add(MAX_FUTURE_BLOCK_TIME) {
        return Err("timestamp too far in the future".into());
    }

    let min_version = if height >= params.bip65_height {
        4
    } else if height >= params.bip66_height {
        3
    } else if height >= params.bip34_height {
        2
    } else {
        0
    };
    if header.version < min_version {
        return Err(format!("obsolete version {}", header.version));
    }
    Ok(())
}

/// Port of Bitcoin Core's GetNextWorkRequired / CalculateNextWorkRequired.
fn next_work_required(
    params: &Params,
    view: &BranchView,
    prev_height: u32,
    header: &BlockHeader,
) -> u32 {
    let interval = params.difficulty_adjustment_interval();
    let prev = &view.get(prev_height).header;
    let pow_limit_bits = params.pow_limit_bits();

    if (prev_height + 1) % interval != 0 {
        if params.allow_min_difficulty_blocks {
            // A block more than 20 minutes after its parent may be min-difficulty.
            if header.time > prev.time + params.pow_target_spacing * 2 {
                return pow_limit_bits;
            }
            // Otherwise use the last non-min-difficulty block's bits.
            let mut h = prev_height;
            while h > 0 && h % interval != 0 && view.get(h).header.bits == pow_limit_bits {
                h -= 1;
            }
            return view.get(h).header.bits;
        }
        return prev.bits;
    }

    let first = &view.get(prev_height + 1 - interval).header;
    let timespan = params.pow_target_timespan as i64;
    let actual = (prev.time as i64 - first.time as i64).clamp(timespan / 4, timespan * 4);

    // BIP94: the first block of a period can never be a min-difficulty block,
    // so it carries the period's real difficulty.
    let base_bits = if params.enforce_bip94 {
        first.bits
    } else {
        prev.bits
    };
    let (base, _, _) = U256::from_compact(base_bits);
    let new_target = base
        .checked_mul_u64(actual as u64)
        .map(|t| t.div_u64(timespan as u64))
        .unwrap_or(params.pow_limit);
    new_target.min(params.pow_limit).to_compact()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::Network;

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("bithead-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    // Mainnet blocks 1 and 2.
    const BLOCK1: &str = "010000006fe28c0ab6f1b372c1a6a246ae63f74f931e8365e15a089c68d6190000000000982051fd1e4ba744bbbe680e1fee14677ba1a3c3540bf7b1cdb606e857233e0e61bc6649ffff001d01e36299";
    const BLOCK2: &str = "010000004860eb18bf1b1620e37e9490fc8a427514416fd75159ab86688e9a8300000000d5fdcc541e25de1c7a5addedf24858b8bb665c9f36ef744ee42c316022c90f9bb0bc6649ffff001d08d2bd61";

    fn header(hex: &str) -> BlockHeader {
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        BlockHeader::from_bytes(bytes[..80].try_into().unwrap())
    }

    #[test]
    fn connect_and_reload() {
        let dir = temp_dir("connect");
        let mut chain = HeaderChain::open(Network::Mainnet.params(), &dir).unwrap();
        assert_eq!(chain.height(), 0);
        let h1 = header(BLOCK1);
        let h2 = header(BLOCK2);
        assert_eq!(
            chain.accept(&[h1, h2]).unwrap(),
            AcceptOutcome {
                added: 2,
                reorged: 0,
                fork_height: None
            }
        );
        assert_eq!(
            chain.tip_hash().to_string(),
            "000000006a625f06636b8bb6ac7b960a8d03705d1ace08b1a19da3fdcc99ddbd"
        );
        // Duplicates are ignored.
        assert_eq!(chain.accept(&[h2]).unwrap(), AcceptOutcome::default());
        drop(chain);

        let chain = HeaderChain::open(Network::Mainnet.params(), &dir).unwrap();
        assert_eq!(chain.height(), 2);
        assert_eq!(chain.locator().len(), 3);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn parallel_verify_discards_corrupt_tail() {
        // More stored records than PARALLEL_MIN, so the parallel check runs;
        // every record after block 1 repeats block 1 and cannot connect.
        let dir = temp_dir("parallel-verify");
        let mut chain = HeaderChain::open(Network::Mainnet.params(), &dir).unwrap();
        chain.accept(&[header(BLOCK1)]).unwrap();
        drop(chain);
        let path = dir.join("mainnet").join("headers.dat");
        let mut bytes = fs::read(&path).unwrap();
        for _ in 0..600 {
            bytes.extend_from_slice(&header(BLOCK1).serialize());
        }
        fs::write(&path, &bytes).unwrap();

        let chain = HeaderChain::open_with_threads(Network::Mainnet.params(), &dir, 4).unwrap();
        assert_eq!(chain.height(), 1);
        assert_eq!(chain.entries.len(), 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn rejects_bad_pow_and_unconnected() {
        let dir = temp_dir("reject");
        let mut chain = HeaderChain::open(Network::Mainnet.params(), &dir).unwrap();
        let mut bad = header(BLOCK1);
        bad.nonce ^= 1;
        assert!(matches!(
            chain.accept(&[bad]),
            Err(ChainError::Invalid { .. })
        ));
        assert!(matches!(
            chain.accept(&[header(BLOCK2)]),
            Err(ChainError::Unconnected(_))
        ));
        assert_eq!(chain.height(), 0);
        fs::remove_dir_all(&dir).unwrap();
    }
}
