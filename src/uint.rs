//! Minimal unsigned 256-bit integer, sufficient for proof-of-work and
//! difficulty arithmetic.

use std::cmp::Ordering;
use std::ops::{Add, Not, Shl, Shr, Sub};

/// Little-endian limbs: `0[0]` is the least significant 64 bits.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct U256(pub [u64; 4]);

impl U256 {
    pub const ZERO: U256 = U256([0; 4]);
    pub const ONE: U256 = U256([1, 0, 0, 0]);

    pub fn from_u64(v: u64) -> U256 {
        U256([v, 0, 0, 0])
    }

    /// Interpret 32 bytes as a little-endian integer (how block hashes are
    /// compared against targets).
    pub fn from_le_bytes(b: &[u8; 32]) -> U256 {
        let mut limbs = [0u64; 4];
        for (i, limb) in limbs.iter_mut().enumerate() {
            *limb = u64::from_le_bytes(b[i * 8..i * 8 + 8].try_into().unwrap());
        }
        U256(limbs)
    }

    pub fn from_be_hex(s: &str) -> Option<U256> {
        if s.len() != 64 {
            return None;
        }
        let mut limbs = [0u64; 4];
        for i in 0..4 {
            let chunk = &s[i * 16..i * 16 + 16];
            limbs[3 - i] = u64::from_str_radix(chunk, 16).ok()?;
        }
        Some(U256(limbs))
    }

    pub fn is_zero(&self) -> bool {
        self.0.iter().all(|&l| l == 0)
    }

    pub fn low_u64(&self) -> u64 {
        self.0[0]
    }

    /// Approximate value as a float.
    pub fn to_f64(&self) -> f64 {
        self.0
            .iter()
            .rev()
            .fold(0.0, |acc, &l| acc * 18446744073709551616.0 + l as f64)
    }

    /// Number of significant bits.
    pub fn bits(&self) -> u32 {
        for i in (0..4).rev() {
            if self.0[i] != 0 {
                return 64 * i as u32 + (64 - self.0[i].leading_zeros());
            }
        }
        0
    }

    /// Multiply by a u64, returning `None` on overflow.
    pub fn checked_mul_u64(&self, m: u64) -> Option<U256> {
        let mut out = [0u64; 4];
        let mut carry: u128 = 0;
        for (i, limb) in out.iter_mut().enumerate() {
            let v = self.0[i] as u128 * m as u128 + carry;
            *limb = v as u64;
            carry = v >> 64;
        }
        if carry != 0 { None } else { Some(U256(out)) }
    }

    pub fn div_u64(&self, d: u64) -> U256 {
        assert!(d != 0, "division by zero");
        let mut out = [0u64; 4];
        let mut rem: u128 = 0;
        for i in (0..4).rev() {
            let cur = (rem << 64) | self.0[i] as u128;
            out[i] = (cur / d as u128) as u64;
            rem = cur % d as u128;
        }
        U256(out)
    }

    /// Full 256-bit division (shift-subtract long division).
    pub fn div(&self, d: U256) -> U256 {
        assert!(!d.is_zero(), "division by zero");
        if *self < d {
            return U256::ZERO;
        }
        let shift = self.bits() - d.bits();
        let mut div = d << shift;
        let mut num = *self;
        let mut quot = U256::ZERO;
        for s in (0..=shift).rev() {
            if num >= div {
                num = num - div;
                quot.0[(s / 64) as usize] |= 1 << (s % 64);
            }
            div = div >> 1;
        }
        quot
    }

    /// Decode Bitcoin's "compact" target representation (nBits).
    /// Returns (value, negative, overflow), mirroring `arith_uint256::SetCompact`.
    pub fn from_compact(compact: u32) -> (U256, bool, bool) {
        let size = compact >> 24;
        let mut word = compact & 0x007f_ffff;
        let value = if size <= 3 {
            word >>= 8 * (3 - size);
            U256::from_u64(word as u64)
        } else {
            let shift = 8 * (size - 3);
            if shift >= 256 {
                U256::ZERO
            } else {
                U256::from_u64(word as u64) << shift
            }
        };
        let negative = word != 0 && (compact & 0x0080_0000) != 0;
        let overflow =
            word != 0 && (size > 34 || (word > 0xff && size > 33) || (word > 0xffff && size > 32));
        (value, negative, overflow)
    }

    /// Encode to the compact representation, mirroring `arith_uint256::GetCompact`.
    pub fn to_compact(&self) -> u32 {
        let mut size = self.bits().div_ceil(8);
        let mut compact: u32 = if size <= 3 {
            (self.low_u64() << (8 * (3 - size))) as u32
        } else {
            (*self >> (8 * (size - 3))).low_u64() as u32
        };
        if compact & 0x0080_0000 != 0 {
            compact >>= 8;
            size += 1;
        }
        compact | (size << 24)
    }
}

impl Ord for U256 {
    fn cmp(&self, other: &Self) -> Ordering {
        for i in (0..4).rev() {
            match self.0[i].cmp(&other.0[i]) {
                Ordering::Equal => continue,
                o => return o,
            }
        }
        Ordering::Equal
    }
}

impl PartialOrd for U256 {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Add for U256 {
    type Output = U256;
    /// Wrapping addition.
    fn add(self, rhs: U256) -> U256 {
        let mut out = [0u64; 4];
        let mut carry = false;
        for (i, limb) in out.iter_mut().enumerate() {
            let (s1, c1) = self.0[i].overflowing_add(rhs.0[i]);
            let (s2, c2) = s1.overflowing_add(carry as u64);
            *limb = s2;
            carry = c1 || c2;
        }
        U256(out)
    }
}

impl Sub for U256 {
    type Output = U256;
    /// Wrapping subtraction.
    fn sub(self, rhs: U256) -> U256 {
        let mut out = [0u64; 4];
        let mut borrow = false;
        for (i, limb) in out.iter_mut().enumerate() {
            let (d1, b1) = self.0[i].overflowing_sub(rhs.0[i]);
            let (d2, b2) = d1.overflowing_sub(borrow as u64);
            *limb = d2;
            borrow = b1 || b2;
        }
        U256(out)
    }
}

impl Not for U256 {
    type Output = U256;
    fn not(self) -> U256 {
        U256([!self.0[0], !self.0[1], !self.0[2], !self.0[3]])
    }
}

impl Shl<u32> for U256 {
    type Output = U256;
    fn shl(self, shift: u32) -> U256 {
        if shift >= 256 {
            return U256::ZERO;
        }
        let limb = (shift / 64) as usize;
        let bits = shift % 64;
        let mut out = [0u64; 4];
        for i in (limb..4).rev() {
            out[i] = self.0[i - limb] << bits;
            if bits > 0 && i > limb {
                out[i] |= self.0[i - limb - 1] >> (64 - bits);
            }
        }
        U256(out)
    }
}

impl Shr<u32> for U256 {
    type Output = U256;
    fn shr(self, shift: u32) -> U256 {
        if shift >= 256 {
            return U256::ZERO;
        }
        let limb = (shift / 64) as usize;
        let bits = shift % 64;
        let mut out = [0u64; 4];
        for (i, out_limb) in out.iter_mut().enumerate().take(4 - limb) {
            *out_limb = self.0[i + limb] >> bits;
            if bits > 0 && i + limb + 1 < 4 {
                *out_limb |= self.0[i + limb + 1] << (64 - bits);
            }
        }
        U256(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_roundtrip() {
        for c in [
            0x1d00ffffu32,
            0x1e0377ae,
            0x1b0404cb,
            0x170331db,
            0x1903a30c,
        ] {
            let (v, neg, ovf) = U256::from_compact(c);
            assert!(!neg && !ovf);
            assert_eq!(v.to_compact(), c);
        }
        let (v, _, _) = U256::from_compact(0x1d00ffff);
        assert_eq!(
            v,
            U256::from_be_hex("00000000ffff0000000000000000000000000000000000000000000000000000")
                .unwrap()
        );
    }

    #[test]
    fn division() {
        let a =
            U256::from_be_hex("00000000ffff0000000000000000000000000000000000000000000000000000")
                .unwrap();
        assert_eq!(a.div(U256::from_u64(0xffff)), U256::ONE << 208);
        assert_eq!(a.div_u64(0xffff), U256::ONE << 208);
        // Genesis block work is 0x100010001.
        let work = (!a).div(a + U256::ONE) + U256::ONE;
        assert_eq!(work, U256::from_u64(0x1_0001_0001));
    }
}
