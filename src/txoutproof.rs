//! `txoutproof` messages: a partial Merkle tree proof that some
//! transactions are included in a block (Bitcoin Core `gettxoutproof`).
//!
//! Wire format (Bitcoin Core `CTxOutProof`, BIP37): the transaction
//! count as a little-endian `u32`, a CompactSize count followed by
//! that many 32-byte hashes, then the flag bits as a byte string
//! (CompactSize length + bytes, least-significant bit first). A
//! `merkleblock` message is an 80-byte header followed by this proof.
//! Rebuilding the tree from the flags and hashes gives the block's
//! Merkle root; if it equals the Merkle root of a header in our chain,
//! the matched transaction ids are proven to be in that block.

use crate::chain::{HeaderChain, HeaderInfo};
use crate::encode::{DecodeError, Reader};
use crate::hash::{Hash256, sha256d};
use crate::header::{BlockHeader, HEADER_SIZE};
use std::fmt;
use std::ops::Range;

/// Most transactions a block can materially hold (Core: a block must
/// fit at least a coinbase plus this many minimal transactions).
const MAX_TRANSACTIONS: u32 = 4_000_000 / (100 + 1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TxOutProofError {
    /// Odd-length or non-hex characters in the input text.
    InvalidHex,
    /// The wire bytes are truncated or use a non-canonical varint.
    Decode(DecodeError),
    /// Bytes follow the three proof fields.
    TrailingData(usize),
    /// Transaction count is zero.
    ZeroTransactions,
    /// Transaction count exceeds what a block can contain.
    TooManyTransactions(u32),
    /// More hashes supplied than the transaction count allows.
    TooManyHashes { hashes: usize, tx_count: u32 },
    /// Fewer flag bits than the supplied hashes need.
    TooFewBits { bits: usize, hashes: usize },
    /// Tree traversal ran out of flag bits.
    MissingBit,
    /// Tree traversal ran out of hashes.
    MissingHash,
    /// Hashes remain after the tree was rebuilt.
    UnusedHashes(usize),
    /// An internal node combines two identical children that could not
    /// have come from distinct transactions (mutated Merkle tree).
    MutatedMerkle,
}

impl fmt::Display for TxOutProofError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TxOutProofError::InvalidHex => write!(f, "input is not valid hex"),
            TxOutProofError::Decode(e) => write!(f, "malformed proof: {}", e),
            TxOutProofError::TrailingData(n) => {
                write!(f, "{} unexpected byte(s) after the proof fields", n)
            }
            TxOutProofError::ZeroTransactions => {
                write!(f, "transaction count is zero")
            }
            TxOutProofError::TooManyTransactions(n) => write!(
                f,
                "transaction count {} exceeds the maximum possible in a block ({})",
                n, MAX_TRANSACTIONS
            ),
            TxOutProofError::TooManyHashes { hashes, tx_count } => write!(
                f,
                "{} hashes supplied but the block has only {} transaction(s)",
                hashes, tx_count
            ),
            TxOutProofError::TooFewBits { bits, hashes } => write!(
                f,
                "only {} flag bit(s) supplied for {} hash(es)",
                bits, hashes
            ),
            TxOutProofError::MissingBit => {
                write!(f, "ran out of flag bits while rebuilding the tree")
            }
            TxOutProofError::MissingHash => {
                write!(f, "ran out of hashes while rebuilding the tree")
            }
            TxOutProofError::UnusedHashes(n) => {
                write!(f, "{} hash(es) left over after rebuilding the tree", n)
            }
            TxOutProofError::MutatedMerkle => write!(
                f,
                "identical child hashes under an internal node (mutated Merkle tree)"
            ),
        }
    }
}

impl std::error::Error for TxOutProofError {}

impl From<DecodeError> for TxOutProofError {
    fn from(e: DecodeError) -> Self {
        TxOutProofError::Decode(e)
    }
}

/// A parsed proof, with the byte range of each of its three fields in
/// the original wire bytes (for a colour-coded display).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxOutProof {
    /// Total transactions in the block this proof refers to.
    pub tx_count: u32,
    /// Merkle nodes supplied by the prover, in traversal order.
    pub hashes: Vec<Hash256>,
    /// Flag bits, packed least-significant bit first per byte.
    pub bits: Vec<u8>,
    /// `(transaction count, hashes, bits)` byte ranges in the input.
    pub spans: (Range<usize>, Range<usize>, Range<usize>),
}

/// How a rebuilt tree node was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeKind {
    /// A leaf transaction id proven to be in the block (flag set).
    MatchedTx,
    /// A hash taken directly from the proof; its subtree is not expanded.
    SuppliedHash,
    /// Recomputed from its two children.
    Internal,
}

/// One node of the rebuilt partial Merkle tree, in traversal order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofNode {
    /// 0 at the transaction leaves, tree height at the root.
    pub height: u32,
    /// Position within its level, left to right.
    pub index: u32,
    pub hash: Hash256,
    /// The flag bit consumed for this node.
    pub flag: bool,
    pub kind: NodeKind,
}

/// One internal-node calculation: `sha256d(left || right) = result`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CalcStep {
    /// Height and position of the computed node.
    pub height: u32,
    pub index: u32,
    pub left: Hash256,
    pub right: Hash256,
    pub result: Hash256,
    /// The right child was missing (odd transaction count) and the
    /// left hash was duplicated in its place, per Core's rule.
    pub right_duplicated: bool,
}

/// Result of rebuilding the tree from a proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Extraction {
    /// Merkle root recomputed from the proof.
    pub root: Hash256,
    /// Transaction ids proven included in the block, in block order.
    pub matched: Vec<Hash256>,
    /// Every rebuilt node, in traversal (preorder) order.
    pub nodes: Vec<ProofNode>,
    /// Every internal-node hash calculation, in the order performed
    /// (children before their parent).
    pub steps: Vec<CalcStep>,
    /// How many of the supplied hashes the traversal consumed.
    pub hashes_used: usize,
    /// How many flag bits the traversal consumed.
    pub bits_used: usize,
    /// Height of the tree (0 for a single-transaction block).
    pub tree_height: u32,
}

/// Decode hex text (whitespace and an optional `0x` prefix are allowed).
pub fn decode_hex(text: &str) -> Result<Vec<u8>, TxOutProofError> {
    let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let cleaned = cleaned.strip_prefix("0x").unwrap_or(&cleaned);
    if cleaned.len() % 2 != 0 {
        return Err(TxOutProofError::InvalidHex);
    }
    let mut bytes = Vec::with_capacity(cleaned.len() / 2);
    let raw = cleaned.as_bytes();
    for pair in raw.chunks_exact(2) {
        let hi = err_hex(pair[0])?;
        let lo = err_hex(pair[1])?;
        bytes.push((hi << 4) | lo);
    }
    Ok(bytes)
}

/// Parse hex text into a standalone proof (as returned by Core's
/// `gettxoutproof`).
pub fn parse_hex(text: &str) -> Result<TxOutProof, TxOutProofError> {
    parse(&decode_hex(text)?)
}

/// Parse hex text into either a standalone proof or a `merkleblock`
/// (80-byte header followed by a proof), whichever it is.
pub fn parse_hex_input(text: &str) -> Result<ProofInput, TxOutProofError> {
    parse_input(&decode_hex(text)?)
}

fn err_hex(b: u8) -> Result<u8, TxOutProofError> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(TxOutProofError::InvalidHex),
    }
}

/// Parse the wire format of a `txoutproof` message.
pub fn parse(data: &[u8]) -> Result<TxOutProof, TxOutProofError> {
    let mut r = Reader::new(data);
    let pos = |r: &Reader| data.len() - r.remaining();

    let start = pos(&r);
    // Core/BIP37 encode the transaction count as a little-endian u32.
    let tx_count = r.u32_le()?;
    let tx_count_span = start..pos(&r);

    let hashes_start = pos(&r);
    let n_hashes = r.varint()?;
    if n_hashes > (r.remaining() / 32) as u64 {
        return Err(TxOutProofError::Decode(DecodeError::UnexpectedEnd));
    }
    let mut hashes = Vec::with_capacity(n_hashes as usize);
    for _ in 0..n_hashes {
        hashes.push(r.hash()?);
    }
    let hashes_span = hashes_start..pos(&r);

    let bits_start = pos(&r);
    let bits = r.var_bytes(data.len())?.to_vec();
    let bits_span = bits_start..pos(&r);

    if r.remaining() > 0 {
        return Err(TxOutProofError::TrailingData(r.remaining()));
    }
    Ok(TxOutProof {
        tx_count,
        hashes,
        bits,
        spans: (tx_count_span, hashes_span, bits_span),
    })
}

/// A `merkleblock` message: a block header followed by a proof.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MerkleBlock {
    pub header: BlockHeader,
    pub proof: TxOutProof,
}

/// User input, either a standalone proof or a full `merkleblock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofInput {
    TxOutProof(TxOutProof),
    MerkleBlock(MerkleBlock),
}

/// Parse a `merkleblock`: 80-byte header, then a proof whose spans
/// are shifted to address the whole input.
pub fn parse_merkle_block(data: &[u8]) -> Result<MerkleBlock, TxOutProofError> {
    if data.len() <= HEADER_SIZE {
        return Err(TxOutProofError::Decode(DecodeError::UnexpectedEnd));
    }
    let header = BlockHeader::from_bytes(data[..HEADER_SIZE].try_into().unwrap());
    let mut proof = parse(&data[HEADER_SIZE..])?;
    for span in [&mut proof.spans.0, &mut proof.spans.1, &mut proof.spans.2] {
        span.start += HEADER_SIZE;
        span.end += HEADER_SIZE;
    }
    Ok(MerkleBlock { header, proof })
}

/// Parse either input form: a standalone proof when the bytes parse
/// as one, otherwise a `merkleblock` when they are longer than a header.
pub fn parse_input(data: &[u8]) -> Result<ProofInput, TxOutProofError> {
    match parse(data) {
        Ok(proof) => Ok(ProofInput::TxOutProof(proof)),
        Err(e) => {
            if data.len() > HEADER_SIZE {
                match parse_merkle_block(data) {
                    Ok(mb) => Ok(ProofInput::MerkleBlock(mb)),
                    Err(_) => Err(e),
                }
            } else {
                Err(e)
            }
        }
    }
}

/// Transactions under the node at (`height`, `index`).
fn subtree_tx_count(tx_count: u32, height: u32, index: u32) -> u64 {
    let start = (index as u64) << height;
    (1u64 << height).min((tx_count as u64).saturating_sub(start))
}

/// Number of nodes at `height` in a tree over `tx_count` transactions.
fn tree_width(tx_count: u32, height: u32) -> u64 {
    let tx_count = tx_count as u64;
    (tx_count + (1u64 << height) - 1) >> height
}

/// Rebuild the partial Merkle tree and collect the matched transactions.
pub fn extract(proof: &TxOutProof) -> Result<Extraction, TxOutProofError> {
    if proof.tx_count == 0 {
        return Err(TxOutProofError::ZeroTransactions);
    }
    if proof.tx_count > MAX_TRANSACTIONS {
        return Err(TxOutProofError::TooManyTransactions(proof.tx_count));
    }
    if proof.hashes.len() > proof.tx_count as usize {
        return Err(TxOutProofError::TooManyHashes {
            hashes: proof.hashes.len(),
            tx_count: proof.tx_count,
        });
    }
    if proof.bits.len() < proof.hashes.len().div_ceil(8) {
        return Err(TxOutProofError::TooFewBits {
            bits: proof.bits.len() * 8,
            hashes: proof.hashes.len(),
        });
    }

    let mut tree_height = 0;
    while tree_width(proof.tx_count, tree_height) > 1 {
        tree_height += 1;
    }
    let mut state = State {
        proof,
        hashes_used: 0,
        bits_used: 0,
        matched: Vec::new(),
        nodes: Vec::new(),
        steps: Vec::new(),
    };
    let root = state.traverse(tree_height, 0)?;
    if state.hashes_used != proof.hashes.len() {
        return Err(TxOutProofError::UnusedHashes(
            proof.hashes.len() - state.hashes_used,
        ));
    }
    Ok(Extraction {
        root,
        matched: state.matched,
        nodes: state.nodes,
        steps: state.steps,
        hashes_used: state.hashes_used,
        bits_used: state.bits_used,
        tree_height,
    })
}

struct State<'a> {
    proof: &'a TxOutProof,
    hashes_used: usize,
    bits_used: usize,
    matched: Vec<Hash256>,
    nodes: Vec<ProofNode>,
    steps: Vec<CalcStep>,
}

impl State<'_> {
    fn next_bit(&mut self) -> Result<bool, TxOutProofError> {
        let byte = self.bits_used / 8;
        if byte >= self.proof.bits.len() {
            return Err(TxOutProofError::MissingBit);
        }
        let bit = (self.proof.bits[byte] >> (self.bits_used % 8)) & 1;
        self.bits_used += 1;
        Ok(bit == 1)
    }

    fn next_hash(&mut self) -> Result<Hash256, TxOutProofError> {
        let hash = self
            .proof
            .hashes
            .get(self.hashes_used)
            .copied()
            .ok_or(TxOutProofError::MissingHash)?;
        self.hashes_used += 1;
        Ok(hash)
    }

    fn traverse(&mut self, height: u32, index: u32) -> Result<Hash256, TxOutProofError> {
        let flag = self.next_bit()?;
        // Core's shortcut: at a leaf, or when this subtree holds no
        // matched transaction and both children cover equally many
        // transactions, the hash comes straight from the proof.
        let shortcut = height > 0
            && !flag
            && subtree_tx_count(self.proof.tx_count, height - 1, index * 2)
                == subtree_tx_count(self.proof.tx_count, height - 1, index * 2 + 1);
        if height == 0 || shortcut {
            let hash = self.next_hash()?;
            let matched = height == 0 && flag;
            if matched {
                self.matched.push(hash);
            }
            self.nodes.push(ProofNode {
                height,
                index,
                hash,
                flag,
                kind: if matched {
                    NodeKind::MatchedTx
                } else {
                    NodeKind::SuppliedHash
                },
            });
            return Ok(hash);
        }
        // Reserve this node's slot first so `nodes` stays in preorder.
        let slot = self.nodes.len();
        self.nodes.push(ProofNode {
            height,
            index,
            hash: Hash256::ZERO,
            flag,
            kind: NodeKind::Internal,
        });
        let left = self.traverse(height - 1, index * 2)?;
        let right_duplicated =
            (index as u64) * 2 + 1 >= tree_width(self.proof.tx_count, height - 1);
        let right = if right_duplicated {
            left
        } else {
            self.traverse(height - 1, index * 2 + 1)?
        };
        if !flag && left == right {
            return Err(TxOutProofError::MutatedMerkle);
        }
        let mut joined = [0u8; 64];
        joined[..32].copy_from_slice(&left.0);
        joined[32..].copy_from_slice(&right.0);
        let hash = sha256d(&joined);
        self.nodes[slot].hash = hash;
        self.steps.push(CalcStep {
            height,
            index,
            left,
            right,
            result: hash,
            right_duplicated,
        });
        Ok(hash)
    }
}

/// Find the best-chain block whose Merkle root equals `root`, if the
/// chain already contains it.
pub fn find_by_merkle_root(chain: &HeaderChain, root: &Hash256) -> Option<HeaderInfo> {
    (0..=chain.height()).find_map(|h| {
        let info = chain.get(h)?;
        (info.header.merkle_root == *root).then_some(info)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::write_varint;
    use crate::params::Network;
    use std::path::PathBuf;

    fn txid(n: u8) -> Hash256 {
        Hash256([n; 32])
    }

    fn pair(a: Hash256, b: Hash256) -> Hash256 {
        let mut joined = [0u8; 64];
        joined[..32].copy_from_slice(&a.0);
        joined[32..].copy_from_slice(&b.0);
        sha256d(&joined)
    }

    fn encode(tx_count: u64, hashes: &[Hash256], bits: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        // Core/BIP37: transaction count is a little-endian u32, the
        // hash count and the bit string length are CompactSize.
        out.extend_from_slice(&(tx_count as u32).to_le_bytes());
        write_varint(&mut out, hashes.len() as u64);
        for h in hashes {
            out.extend_from_slice(&h.0);
        }
        crate::encode::write_var_bytes(&mut out, bits);
        out
    }

    #[test]
    fn genesis_proof_matches_genesis_header() {
        // Mainnet genesis: one transaction (the coinbase), flag set.
        let coinbase =
            Hash256::from_hex("4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b")
                .unwrap();
        let bytes = encode(1, &[coinbase], &[0x01]);
        let proof = parse(&bytes).unwrap();
        assert_eq!(proof.tx_count, 1);
        let ex = extract(&proof).unwrap();
        assert_eq!(ex.root, coinbase);
        assert_eq!(ex.matched, vec![coinbase]);
        assert_eq!(ex.tree_height, 0);

        let dir: PathBuf =
            std::env::temp_dir().join(format!("bithead-test-txoutproof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let chain = HeaderChain::open(Network::Mainnet.params(), &dir).unwrap();
        let found = find_by_merkle_root(&chain, &ex.root).unwrap();
        assert_eq!(found.height, 0);
        assert_eq!(found.header.merkle_root, coinbase);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn extracts_one_tx_from_four() {
        let (t0, t1, t2, t3) = (txid(1), txid(2), txid(3), txid(4));
        let left = pair(t0, t1);
        let right = pair(t2, t3);
        // Flags preorder: root=1, left=0 (hash supplied), right=1,
        // t2=1 (matched), t3=0. Packed LSB first: 0b00001101.
        let bytes = encode(4, &[left, t2, t3], &[0x0d]);
        let proof = parse(&bytes).unwrap();
        let ex = extract(&proof).unwrap();
        assert_eq!(ex.root, pair(left, right));
        // Calculation steps, children before parents: first the right
        // subtree from t2/t3, then the root from left/right.
        assert_eq!(ex.steps.len(), 2);
        assert_eq!(ex.steps[0].left, t2);
        assert_eq!(ex.steps[0].right, t3);
        assert_eq!(ex.steps[0].result, right);
        assert!(!ex.steps[0].right_duplicated);
        assert_eq!(ex.steps[1].left, left);
        assert_eq!(ex.steps[1].right, right);
        assert_eq!(ex.steps[1].result, ex.root);
        assert_eq!(ex.matched, vec![t2]);
        assert_eq!(ex.hashes_used, 3);
        assert_eq!(ex.bits_used, 5);
        assert_eq!(
            ex.nodes
                .iter()
                .filter(|n| n.kind == NodeKind::MatchedTx)
                .count(),
            1
        );
        assert_eq!(
            ex.nodes
                .iter()
                .filter(|n| n.kind == NodeKind::Internal)
                .count(),
            2
        );
    }

    #[test]
    fn odd_tx_count_duplicates_last_leaf_on_the_right() {
        let (t0, t1, t2) = (txid(1), txid(2), txid(3));
        let left = pair(t0, t1);
        // t2 alone on the right: its sibling is itself (Core's rule).
        let right = pair(t2, t2);
        // Flags preorder: root=1, left=0, right=1, t2=1 -> 0b1101 = 0x0d.
        // No flag/hash is consumed for the duplicated right sibling.
        let bytes = encode(3, &[left, t2], &[0x0d]);
        let proof = parse(&bytes).unwrap();
        let ex = extract(&proof).unwrap();
        assert_eq!(ex.root, pair(left, right));
        assert_eq!(ex.matched, vec![t2]);
        assert_eq!(ex.steps.len(), 2);
        assert!(ex.steps[0].right_duplicated);
        assert_eq!(ex.steps[0].left, t2);
        assert_eq!(ex.steps[0].right, t2);
    }

    #[test]
    fn rejects_malformed_proofs() {
        // Zero transactions.
        let bytes = encode(0, &[], &[0xff]);
        assert_eq!(
            extract(&parse(&bytes).unwrap()),
            Err(TxOutProofError::ZeroTransactions)
        );
        // Trailing byte after the fields.
        let mut bytes = encode(1, &[txid(1)], &[0x01]);
        bytes.push(0x00);
        assert!(matches!(
            parse(&bytes),
            Err(TxOutProofError::TrailingData(1))
        ));
        // Truncated hash.
        let bytes = encode(1, &[txid(1)], &[0x01]);
        assert!(parse(&bytes[..10]).is_err());
        // Supplied hash never consumed.
        let bytes = encode(
            4,
            &[pair(txid(1), txid(2)), txid(3), txid(4), txid(9)],
            &[0x0d],
        );
        assert!(matches!(
            extract(&parse(&bytes).unwrap()),
            Err(TxOutProofError::UnusedHashes(1))
        ));
        // Flag stream ends before the tree is complete.
        let bytes = encode(4, &[pair(txid(1), txid(2)), txid(3), txid(4)], &[]);
        assert!(matches!(
            extract(&parse(&bytes).unwrap()),
            Err(TxOutProofError::TooFewBits { .. })
        ));
        // Invalid hex does not parse.
        assert_eq!(parse_hex("0xzz").unwrap_err(), TxOutProofError::InvalidHex);
        assert_eq!(parse_hex("abc").unwrap_err(), TxOutProofError::InvalidHex);
    }

    /// Generate (hashes, flag bits) for `matched` the way Core builds a
    /// partial tree: preorder flags, stopping at supplied hashes.
    fn build_proof(
        levels: &[Vec<Hash256>],
        tx_count: u32,
        matched: &[u32],
        height: u32,
        index: u32,
        hashes: &mut Vec<Hash256>,
        bits: &mut Vec<bool>,
    ) {
        let start = index << height;
        let flag = matched
            .iter()
            .any(|m| *m >= start && *m < start + (1 << height));
        bits.push(flag);
        let shortcut = height > 0
            && !flag
            && subtree_tx_count(tx_count, height - 1, index * 2)
                == subtree_tx_count(tx_count, height - 1, index * 2 + 1);
        if height == 0 || shortcut {
            hashes.push(levels[height as usize][index as usize]);
            return;
        }
        build_proof(
            levels,
            tx_count,
            matched,
            height - 1,
            index * 2,
            hashes,
            bits,
        );
        if (index * 2 + 1) < levels[(height - 1) as usize].len() as u32 {
            build_proof(
                levels,
                tx_count,
                matched,
                height - 1,
                index * 2 + 1,
                hashes,
                bits,
            );
        }
    }

    #[test]
    fn core_proof_with_200_transactions() {
        // The count encoding matters above 127 transactions: Core
        // writes 200 as a little-endian u32 (c8 00 00 00), not CompactSize.
        let txs: Vec<Hash256> = (0..200u32).map(|i| sha256d(&i.to_le_bytes())).collect();
        let mut levels = vec![txs.clone()];
        while levels.last().unwrap().len() > 1 {
            let cur = levels.last().unwrap();
            let mut next = Vec::new();
            for chunk in cur.chunks(2) {
                let right = if chunk.len() > 1 { chunk[1] } else { chunk[0] };
                next.push(pair(chunk[0], right));
            }
            levels.push(next);
        }
        let root = levels.last().unwrap()[0];
        let tree_height = (levels.len() - 1) as u32;
        let matched = [57u32, 199];
        let (mut hashes, mut bits) = (Vec::new(), Vec::new());
        build_proof(
            &levels,
            200,
            &matched,
            tree_height,
            0,
            &mut hashes,
            &mut bits,
        );
        let mut bit_bytes = vec![0u8; bits.len().div_ceil(8)];
        for (i, b) in bits.iter().enumerate() {
            if *b {
                bit_bytes[i / 8] |= 1 << (i % 8);
            }
        }
        let bytes = encode(200, &hashes, &bit_bytes);
        assert_eq!(
            &bytes[..4],
            &[0xc8, 0x00, 0x00, 0x00],
            "Core u32 count for 200"
        );
        let proof = parse(&bytes).unwrap();
        assert_eq!(proof.tx_count, 200);
        assert_eq!(proof.spans.0, 0..4);
        let ex = extract(&proof).unwrap();
        assert_eq!(ex.root, root);
        assert_eq!(ex.matched, vec![txs[57], txs[199]]);
    }

    #[test]
    fn parse_hex_accepts_spaced_formatting() {
        let bytes = encode(1, &[txid(7)], &[0x01]);
        let hex: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
        let spaced = format!("0x{} {}", &hex[..4], &hex[4..]);
        let proof = parse_hex(&spaced).unwrap();
        assert_eq!(proof.tx_count, 1);
        assert_eq!(proof.spans.0, 0..4);
        assert_eq!(proof.spans.1, 4..37);
        assert_eq!(proof.spans.2, 37..39);
    }

    #[test]
    fn real_merkleblock_example() {
        // A merkleblock (header + proof) for a 2-transaction mainnet
        // block from 2010: the second transaction is proven included.
        let hex = "01000000ba8b9cda965dd8e536670f9ddec10e53aab14b20bacad27b9137190000000000190760b278fe7b8565fda3b968b918d5fd997f993b23674c0af3b6fde300b38f33a5914ce6ed5b1b01e32f570200000002252bf9d75c4f481ebb6278d708257d1f12beb6dd30301d26c623f789b2ba6fc0e2d32adb5f8ca820731dff234a84e78ec30bce4ec69dbd562d0b2b8266bf4e5a0105";
        let input = parse_hex_input(hex).unwrap();
        let ProofInput::MerkleBlock(mb) = input else {
            panic!("expected a merkleblock");
        };
        assert_eq!(
            mb.header.hash().to_string(),
            "000000000043a8c0fd1d6f726790caa2a406010d19efd2780db27bdbbd93baf6"
        );
        assert_eq!(mb.proof.tx_count, 2);
        assert_eq!(mb.proof.hashes.len(), 2);
        assert_eq!(mb.proof.bits, vec![0x05]);
        assert_eq!(mb.proof.spans.0, 80..84);
        let ex = extract(&mb.proof).unwrap();
        assert_eq!(ex.root, mb.header.merkle_root);
        assert_eq!(ex.steps.len(), 1);
        assert_eq!(ex.steps[0].result, ex.root);
        assert_eq!(
            ex.matched,
            vec![
                Hash256::from_hex(
                    "5a4ebf66822b0b2d56bd9dc64ece0bc38ee7844a23ff1d7320a88c5fdb2ad3e2"
                )
                .unwrap()
            ]
        );
    }
}
