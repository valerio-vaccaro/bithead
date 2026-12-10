//! Bitcoin P2P message framing and the subset of messages needed for header sync.

use crate::encode::{DecodeError, DecodeResult, Reader, write_var_bytes, write_varint};
use crate::hash::{Hash256, sha256d};
use crate::header::BlockHeader;
use std::net::{IpAddr, SocketAddr};

pub const PROTOCOL_VERSION: i32 = 70016;
/// Peers older than this don't support `sendheaders` (BIP130).
pub const MIN_PEER_VERSION: i32 = 70012;
pub const MAX_HEADERS_RESULTS: usize = 2000;
pub const MAX_MESSAGE_SIZE: u32 = 4_000_000;
pub const MSG_HEADER_SIZE: usize = 24;

pub const NODE_NETWORK: u64 = 1;
pub const NODE_NETWORK_LIMITED: u64 = 1 << 10;

const INV_BLOCK: u32 = 2;
const INV_WITNESS_BLOCK: u32 = 0x4000_0002;

#[derive(Debug, Clone)]
pub struct VersionMessage {
    pub version: i32,
    pub services: u64,
    pub timestamp: i64,
    pub receiver: SocketAddr,
    pub nonce: u64,
    pub user_agent: String,
    pub start_height: i32,
    pub relay: bool,
}

#[derive(Debug, Clone)]
pub enum Message {
    Version(VersionMessage),
    Verack,
    Ping(u64),
    Pong(u64),
    SendHeaders,
    GetHeaders {
        locator: Vec<Hash256>,
        stop: Hash256,
    },
    Headers(Vec<BlockHeader>),
    /// Block hashes announced via `inv`; other inventory types are dropped.
    InvBlocks(Vec<Hash256>),
    /// Any message we don't need to interpret.
    Other(String),
}

impl Message {
    pub fn command(&self) -> &str {
        match self {
            Message::Version(_) => "version",
            Message::Verack => "verack",
            Message::Ping(_) => "ping",
            Message::Pong(_) => "pong",
            Message::SendHeaders => "sendheaders",
            Message::GetHeaders { .. } => "getheaders",
            Message::Headers(_) => "headers",
            Message::InvBlocks(_) => "inv",
            Message::Other(c) => c,
        }
    }

    fn payload(&self) -> Vec<u8> {
        let mut out = Vec::new();
        match self {
            Message::Version(v) => {
                out.extend_from_slice(&v.version.to_le_bytes());
                out.extend_from_slice(&v.services.to_le_bytes());
                out.extend_from_slice(&v.timestamp.to_le_bytes());
                write_net_addr(&mut out, 0, &v.receiver);
                write_net_addr(&mut out, v.services, &SocketAddr::from(([0, 0, 0, 0], 0)));
                out.extend_from_slice(&v.nonce.to_le_bytes());
                write_var_bytes(&mut out, v.user_agent.as_bytes());
                out.extend_from_slice(&v.start_height.to_le_bytes());
                out.push(v.relay as u8);
            }
            Message::Ping(n) | Message::Pong(n) => out.extend_from_slice(&n.to_le_bytes()),
            Message::GetHeaders { locator, stop } => {
                out.extend_from_slice(&(PROTOCOL_VERSION as u32).to_le_bytes());
                write_varint(&mut out, locator.len() as u64);
                for h in locator {
                    out.extend_from_slice(&h.0);
                }
                out.extend_from_slice(&stop.0);
            }
            Message::Headers(headers) => {
                write_varint(&mut out, headers.len() as u64);
                for h in headers {
                    out.extend_from_slice(&h.serialize());
                    out.push(0);
                }
            }
            Message::InvBlocks(hashes) => {
                write_varint(&mut out, hashes.len() as u64);
                for h in hashes {
                    out.extend_from_slice(&INV_BLOCK.to_le_bytes());
                    out.extend_from_slice(&h.0);
                }
            }
            Message::Verack | Message::SendHeaders | Message::Other(_) => {}
        }
        out
    }

    /// Full wire encoding: 24-byte header followed by the payload.
    pub fn encode(&self, magic: [u8; 4]) -> Vec<u8> {
        let payload = self.payload();
        let mut out = Vec::with_capacity(MSG_HEADER_SIZE + payload.len());
        out.extend_from_slice(&magic);
        let mut command = [0u8; 12];
        command[..self.command().len()].copy_from_slice(self.command().as_bytes());
        out.extend_from_slice(&command);
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&sha256d(&payload).0[..4]);
        out.extend_from_slice(&payload);
        out
    }

    pub fn decode(command: &str, payload: &[u8]) -> DecodeResult<Message> {
        let mut r = Reader::new(payload);
        let msg = match command {
            "version" => {
                let version = r.i32_le()?;
                let services = r.u64_le()?;
                let timestamp = r.i64_le()?;
                let (_, receiver) = read_net_addr(&mut r)?;
                let _sender = read_net_addr(&mut r)?;
                let nonce = r.u64_le()?;
                let user_agent = String::from_utf8_lossy(r.var_bytes(256)?).into_owned();
                let start_height = r.i32_le()?;
                let relay = if r.remaining() > 0 {
                    r.u8()? != 0
                } else {
                    true
                };
                Message::Version(VersionMessage {
                    version,
                    services,
                    timestamp,
                    receiver,
                    nonce,
                    user_agent,
                    start_height,
                    relay,
                })
            }
            "verack" => Message::Verack,
            "ping" => Message::Ping(r.u64_le()?),
            "pong" => Message::Pong(r.u64_le()?),
            "sendheaders" => Message::SendHeaders,
            "getheaders" => {
                let _version = r.u32_le()?;
                let count = r.varint()?;
                if count > 101 {
                    return Err(DecodeError::InvalidData("locator too long"));
                }
                let locator = (0..count).map(|_| r.hash()).collect::<DecodeResult<_>>()?;
                Message::GetHeaders {
                    locator,
                    stop: r.hash()?,
                }
            }
            "headers" => {
                let count = r.varint()?;
                if count > MAX_HEADERS_RESULTS as u64 {
                    return Err(DecodeError::InvalidData("too many headers"));
                }
                let mut headers = Vec::with_capacity(count as usize);
                for _ in 0..count {
                    headers.push(BlockHeader::decode(&mut r)?);
                    if r.varint()? != 0 {
                        return Err(DecodeError::InvalidData(
                            "headers message with transactions",
                        ));
                    }
                }
                Message::Headers(headers)
            }
            "inv" => {
                let count = r.varint()?;
                if count > 50_000 {
                    return Err(DecodeError::InvalidData("inv too large"));
                }
                let mut blocks = Vec::new();
                for _ in 0..count {
                    let kind = r.u32_le()?;
                    let hash = r.hash()?;
                    if kind == INV_BLOCK || kind == INV_WITNESS_BLOCK {
                        blocks.push(hash);
                    }
                }
                Message::InvBlocks(blocks)
            }
            other => Message::Other(other.to_string()),
        };
        Ok(msg)
    }
}

fn write_net_addr(out: &mut Vec<u8>, services: u64, addr: &SocketAddr) {
    out.extend_from_slice(&services.to_le_bytes());
    let ip = match addr.ip() {
        IpAddr::V4(v4) => v4.to_ipv6_mapped(),
        IpAddr::V6(v6) => v6,
    };
    out.extend_from_slice(&ip.octets());
    out.extend_from_slice(&addr.port().to_be_bytes());
}

fn read_net_addr(r: &mut Reader) -> DecodeResult<(u64, SocketAddr)> {
    let services = r.u64_le()?;
    let ip = std::net::Ipv6Addr::from(r.array::<16>()?);
    let port = u16::from_be_bytes(r.array()?);
    let ip = match ip.to_ipv4_mapped() {
        Some(v4) => IpAddr::V4(v4),
        None => IpAddr::V6(ip),
    };
    Ok((services, SocketAddr::new(ip, port)))
}

/// Parsed 24-byte message header.
pub struct MessageHeader {
    pub command: String,
    pub length: u32,
    pub checksum: [u8; 4],
}

impl MessageHeader {
    pub fn decode(buf: &[u8; MSG_HEADER_SIZE], magic: [u8; 4]) -> DecodeResult<MessageHeader> {
        if buf[0..4] != magic {
            return Err(DecodeError::InvalidData("wrong network magic"));
        }
        let raw = &buf[4..16];
        let end = raw.iter().position(|&b| b == 0).unwrap_or(12);
        if raw[end..].iter().any(|&b| b != 0) || !raw[..end].iter().all(|b| b.is_ascii_graphic()) {
            return Err(DecodeError::InvalidData("malformed command"));
        }
        let command = String::from_utf8(raw[..end].to_vec()).unwrap();
        let length = u32::from_le_bytes(buf[16..20].try_into().unwrap());
        if length > MAX_MESSAGE_SIZE {
            return Err(DecodeError::InvalidData("message too large"));
        }
        Ok(MessageHeader {
            command,
            length,
            checksum: buf[20..24].try_into().unwrap(),
        })
    }

    pub fn verify(&self, payload: &[u8]) -> bool {
        sha256d(payload).0[..4] == self.checksum
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::params::Network;

    #[test]
    fn roundtrip_headers_and_getheaders() {
        let params = Network::Testnet4.params();
        let msg = Message::Headers(vec![params.genesis, params.genesis]);
        let wire = msg.encode(params.magic);
        let hdr = MessageHeader::decode(wire[..24].try_into().unwrap(), params.magic).unwrap();
        assert_eq!(hdr.command, "headers");
        assert!(hdr.verify(&wire[24..]));
        match Message::decode(&hdr.command, &wire[24..]).unwrap() {
            Message::Headers(h) => assert_eq!(h, vec![params.genesis, params.genesis]),
            m => panic!("unexpected {:?}", m),
        }

        let msg = Message::GetHeaders {
            locator: vec![params.genesis_hash],
            stop: Hash256::ZERO,
        };
        let wire = msg.encode(params.magic);
        match Message::decode("getheaders", &wire[24..]).unwrap() {
            Message::GetHeaders { locator, stop } => {
                assert_eq!(locator, vec![params.genesis_hash]);
                assert_eq!(stop, Hash256::ZERO);
            }
            m => panic!("unexpected {:?}", m),
        }
    }

    #[test]
    fn version_roundtrip() {
        let v = VersionMessage {
            version: PROTOCOL_VERSION,
            services: 0,
            timestamp: 1_700_000_000,
            receiver: "1.2.3.4:8333".parse().unwrap(),
            nonce: 42,
            user_agent: "/bithead:test/".into(),
            start_height: 10,
            relay: false,
        };
        let wire = Message::Version(v).encode([0xf9, 0xbe, 0xb4, 0xd9]);
        match Message::decode("version", &wire[24..]).unwrap() {
            Message::Version(d) => {
                assert_eq!(d.receiver, "1.2.3.4:8333".parse().unwrap());
                assert_eq!(d.user_agent, "/bithead:test/");
                assert_eq!(d.start_height, 10);
                assert!(!d.relay);
            }
            m => panic!("unexpected {:?}", m),
        }
    }
}
