use crate::hash::Hash256;
use crate::header::BlockHeader;
use crate::uint::U256;
use std::fmt;
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
    Mainnet,
    Testnet3,
    Testnet4,
    Signet,
}

impl Network {
    pub fn name(&self) -> &'static str {
        match self {
            Network::Mainnet => "mainnet",
            Network::Testnet3 => "testnet3",
            Network::Testnet4 => "testnet4",
            Network::Signet => "signet",
        }
    }

    pub fn params(&self) -> Params {
        Params::new(*self)
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

impl FromStr for Network {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "mainnet" | "main" | "bitcoin" => Ok(Network::Mainnet),
            "testnet" | "testnet3" | "test" => Ok(Network::Testnet3),
            "testnet4" => Ok(Network::Testnet4),
            "signet" => Ok(Network::Signet),
            other => Err(format!(
                "unknown network '{}' (expected mainnet, testnet3, testnet4 or signet)",
                other
            )),
        }
    }
}

/// Consensus and network parameters relevant to header sync.
#[derive(Clone, Debug)]
pub struct Params {
    pub network: Network,
    pub magic: [u8; 4],
    pub default_port: u16,
    pub dns_seeds: &'static [&'static str],
    pub genesis: BlockHeader,
    pub genesis_hash: Hash256,
    pub pow_limit: U256,
    pub pow_target_timespan: u32,
    pub pow_target_spacing: u32,
    /// Testnet rule: a block more than 2*spacing after its parent may use pow_limit.
    pub allow_min_difficulty_blocks: bool,
    /// BIP94 (testnet4): retarget from the period's first block and limit time warp.
    pub enforce_bip94: bool,
    /// Heights from which block versions below 2, 3 and 4 are rejected (BIP34/66/65).
    pub bip34_height: u32,
    pub bip66_height: u32,
    pub bip65_height: u32,
}

impl Params {
    pub fn difficulty_adjustment_interval(&self) -> u32 {
        self.pow_target_timespan / self.pow_target_spacing
    }

    pub fn pow_limit_bits(&self) -> u32 {
        self.pow_limit.to_compact()
    }

    #[allow(clippy::type_complexity)]
    pub fn new(network: Network) -> Params {
        let satoshi_merkle =
            Hash256::from_hex("4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b")
                .unwrap();
        let pow_limit_main =
            U256::from_be_hex("00000000ffffffffffffffffffffffffffffffffffffffffffffffffffffffff")
                .unwrap();
        let genesis = |merkle_root, time, bits, nonce| BlockHeader {
            version: 1,
            prev_blockhash: Hash256::ZERO,
            merkle_root,
            time,
            bits,
            nonce,
        };

        let (magic, default_port, dns_seeds, genesis, pow_limit, min_diff, bip94, bip_heights): (
            [u8; 4],
            u16,
            &'static [&'static str],
            BlockHeader,
            U256,
            bool,
            bool,
            (u32, u32, u32),
        ) = match network {
            Network::Mainnet => (
                [0xf9, 0xbe, 0xb4, 0xd9],
                8333,
                &[
                    "seed.bitcoin.sipa.be",
                    "dnsseed.bluematt.me",
                    "seed.bitcoin.jonasschnelli.ch",
                    "seed.btc.petertodd.net",
                    "seed.bitcoin.sprovoost.nl",
                    "dnsseed.emzy.de",
                    "seed.bitcoin.wiz.biz",
                    "seed.mainnet.achownodes.xyz",
                ],
                genesis(satoshi_merkle, 1231006505, 0x1d00ffff, 2083236893),
                pow_limit_main,
                false,
                false,
                (227931, 363725, 388381),
            ),
            Network::Testnet3 => (
                [0x0b, 0x11, 0x09, 0x07],
                18333,
                &[
                    "testnet-seed.bitcoin.jonasschnelli.ch",
                    "seed.tbtc.petertodd.net",
                    "seed.testnet.bitcoin.sprovoost.nl",
                    "testnet-seed.bluematt.me",
                    "seed.testnet.achownodes.xyz",
                ],
                genesis(satoshi_merkle, 1296688602, 0x1d00ffff, 414098458),
                pow_limit_main,
                true,
                false,
                (21111, 330776, 581885),
            ),
            Network::Testnet4 => (
                [0x1c, 0x16, 0x3f, 0x28],
                48333,
                &[
                    "seed.testnet4.bitcoin.sprovoost.nl",
                    "seed.testnet4.wiz.biz",
                ],
                genesis(
                    Hash256::from_hex(
                        "7aa0a7ae1e223414cb807e40cd57e667b718e42aaf9306db9102fe28912b7b4e",
                    )
                    .unwrap(),
                    1714777860,
                    0x1d00ffff,
                    393743547,
                ),
                pow_limit_main,
                true,
                true,
                (1, 1, 1),
            ),
            Network::Signet => (
                [0x0a, 0x03, 0xcf, 0x40],
                38333,
                &[
                    "seed.signet.bitcoin.sprovoost.nl",
                    "seed.signet.achownodes.xyz",
                ],
                genesis(satoshi_merkle, 1598918400, 0x1e0377ae, 52613770),
                U256::from_be_hex(
                    "00000377ae000000000000000000000000000000000000000000000000000000",
                )
                .unwrap(),
                false,
                false,
                (1, 1, 1),
            ),
        };

        Params {
            network,
            magic,
            default_port,
            dns_seeds,
            genesis_hash: genesis.hash(),
            genesis,
            pow_limit,
            pow_target_timespan: 14 * 24 * 60 * 60,
            pow_target_spacing: 10 * 60,
            allow_min_difficulty_blocks: min_diff,
            enforce_bip94: bip94,
            bip34_height: bip_heights.0,
            bip66_height: bip_heights.1,
            bip65_height: bip_heights.2,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genesis_hashes() {
        let cases = [
            (
                Network::Mainnet,
                "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f",
            ),
            (
                Network::Testnet3,
                "000000000933ea01ad0ee984209779baaec3ced90fa3f408719526f8d77f4943",
            ),
            (
                Network::Testnet4,
                "00000000da84f2bafbbc53dee25a72ae507ff4914b867c565be350b0da8bf043",
            ),
            (
                Network::Signet,
                "00000008819873e925422c1ff0f99f7cc9bbb232af63a077a480a3633bee1ef6",
            ),
        ];
        for (net, hash) in cases {
            assert_eq!(net.params().genesis_hash.to_string(), hash, "{}", net);
        }
    }

    #[test]
    fn pow_limit_bits() {
        assert_eq!(Network::Mainnet.params().pow_limit_bits(), 0x1d00ffff);
        assert_eq!(Network::Signet.params().pow_limit_bits(), 0x1e0377ae);
    }
}
