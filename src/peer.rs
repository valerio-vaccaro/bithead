//! A single blocking TCP connection to a Bitcoin node.

use crate::p2p::{MSG_HEADER_SIZE, Message, MessageHeader};
use std::io::{self, ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

/// How long a blocking read waits before reporting an idle tick.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// How long a partially received message may stall before we give up.
const READ_STALL_TIMEOUT: Duration = Duration::from_secs(60);

pub struct Peer {
    stream: TcpStream,
    pub addr: SocketAddr,
    magic: [u8; 4],
}

impl Peer {
    pub fn connect(addr: SocketAddr, magic: [u8; 4], timeout: Duration) -> io::Result<Peer> {
        let stream = TcpStream::connect_timeout(&addr, timeout)?;
        stream.set_read_timeout(Some(POLL_INTERVAL))?;
        stream.set_write_timeout(Some(Duration::from_secs(30)))?;
        stream.set_nodelay(true)?;
        Ok(Peer {
            stream,
            addr,
            magic,
        })
    }

    pub fn send(&mut self, msg: &Message) -> io::Result<()> {
        self.stream.write_all(&msg.encode(self.magic))
    }

    /// Receive the next message. Returns `Ok(None)` when nothing arrived within
    /// the poll interval, so the caller can run its timers.
    pub fn recv(&mut self) -> io::Result<Option<Message>> {
        let mut head = [0u8; MSG_HEADER_SIZE];
        if !self.read_full(&mut head, true)? {
            return Ok(None);
        }
        let header = MessageHeader::decode(&head, self.magic)
            .map_err(|e| io::Error::new(ErrorKind::InvalidData, e))?;
        let mut payload = vec![0u8; header.length as usize];
        self.read_full(&mut payload, false)?;
        if !header.verify(&payload) {
            return Err(io::Error::new(
                ErrorKind::InvalidData,
                "bad message checksum",
            ));
        }
        Message::decode(&header.command, &payload)
            .map(Some)
            .map_err(|e| {
                io::Error::new(ErrorKind::InvalidData, format!("{}: {}", header.command, e))
            })
    }

    /// Fill `buf` completely. If `idle_ok` and no byte arrived before the read
    /// timeout, returns `Ok(false)`.
    fn read_full(&mut self, buf: &mut [u8], idle_ok: bool) -> io::Result<bool> {
        let mut filled = 0;
        let started = Instant::now();
        while filled < buf.len() {
            match self.stream.read(&mut buf[filled..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "connection closed by peer",
                    ));
                }
                Ok(n) => filled += n,
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if filled == 0 && idle_ok {
                        return Ok(false);
                    }
                    if started.elapsed() > READ_STALL_TIMEOUT {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "peer stalled mid-message",
                        ));
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }
}
