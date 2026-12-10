use crate::encode::{DecodeResult, Reader};
use crate::hash::{Hash256, sha256d};
use crate::uint::U256;

pub const HEADER_SIZE: usize = 80;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockHeader {
    pub version: i32,
    pub prev_blockhash: Hash256,
    pub merkle_root: Hash256,
    pub time: u32,
    pub bits: u32,
    pub nonce: u32,
}

impl BlockHeader {
    pub fn serialize(&self) -> [u8; HEADER_SIZE] {
        let mut out = [0u8; HEADER_SIZE];
        out[0..4].copy_from_slice(&self.version.to_le_bytes());
        out[4..36].copy_from_slice(&self.prev_blockhash.0);
        out[36..68].copy_from_slice(&self.merkle_root.0);
        out[68..72].copy_from_slice(&self.time.to_le_bytes());
        out[72..76].copy_from_slice(&self.bits.to_le_bytes());
        out[76..80].copy_from_slice(&self.nonce.to_le_bytes());
        out
    }

    pub fn decode(r: &mut Reader) -> DecodeResult<BlockHeader> {
        Ok(BlockHeader {
            version: r.i32_le()?,
            prev_blockhash: r.hash()?,
            merkle_root: r.hash()?,
            time: r.u32_le()?,
            bits: r.u32_le()?,
            nonce: r.u32_le()?,
        })
    }

    pub fn from_bytes(b: &[u8; HEADER_SIZE]) -> BlockHeader {
        BlockHeader::decode(&mut Reader::new(b)).expect("80 bytes is a full header")
    }

    pub fn hash(&self) -> Hash256 {
        sha256d(&self.serialize())
    }

    /// Target encoded by `bits`, or `None` if it is negative, zero or overflows.
    pub fn target(&self) -> Option<U256> {
        let (target, negative, overflow) = U256::from_compact(self.bits);
        if negative || overflow || target.is_zero() {
            None
        } else {
            Some(target)
        }
    }

    /// Difficulty relative to the 0x1d00ffff target, as reported by
    /// Bitcoin Core's `getdifficulty` (on every network).
    pub fn difficulty(&self) -> f64 {
        let mut shift = (self.bits >> 24) & 0xff;
        let mut diff = 0x0000ffff as f64 / (self.bits & 0x00ff_ffff) as f64;
        while shift < 29 {
            diff *= 256.0;
            shift += 1;
        }
        while shift > 29 {
            diff /= 256.0;
            shift -= 1;
        }
        diff
    }

    /// Expected number of hashes to produce this header: 2^256 / (target + 1).
    pub fn work(&self) -> U256 {
        match self.target() {
            Some(t) => (!t).div(t + U256::ONE) + U256::ONE,
            None => U256::ZERO,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn difficulty() {
        let mut h = crate::params::Network::Mainnet.params().genesis;
        assert_eq!(h.difficulty(), 1.0);
        h.bits = 0x1b0404cb;
        assert!((h.difficulty() - 16307.420938523983).abs() < 1e-6);
    }
}
