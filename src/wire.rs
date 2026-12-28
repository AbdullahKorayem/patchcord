//! The encrypted connection between two PCs.
//!
//! Noise XX handshake, then a 6-digit code both PCs can compare, then a stream of
//! messages. A message is: kind (1 byte), length (4 bytes), body.
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use snow::StatelessTransportState;
use std::{
    io::{self, Read, Write},
    net::TcpStream,
    sync::Arc,
    time::Duration,
};

const PATTERN: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const PROLOGUE: &[u8] = b"patchcord-2";
const FRAME: usize = 65535;
const TAG: usize = 16;
const PLAIN: usize = FRAME - TAG;
/// A transfer counts as disconnected after this long without a sign of life.
pub const SILENCE: Duration = Duration::from_secs(15);

pub mod kind {
    pub const OFFER: u8 = 1;
    pub const ANSWER: u8 = 2;
    pub const ALIVE: u8 = 3;
    pub const LIST: u8 = 4;
    pub const PLAN: u8 = 5;
    pub const FILE: u8 = 6;
    pub const DATA: u8 = 7;
    pub const FILE_END: u8 = 8;
    pub const FILE_FAILED: u8 = 9;
    pub const ALL_SENT: u8 = 10;
    pub const PROGRESS: u8 = 11;
    pub const SUMMARY: u8 = 12;
    pub const STOP: u8 = 13;
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Offer {
    pub transfer: [u8; 16],
    pub sender: String,
    pub title: String,
    pub files: u64,
    pub bytes: u64,
}

#[derive(Serialize, Deserialize, Debug, PartialEq)]
pub enum Answer {
    Accepted,
    Declined,
    Busy,
}

/// For each entry: SKIP, or how many bytes the receiver already has.
pub const SKIP: u64 = u64::MAX;

#[derive(Serialize, Deserialize, Debug)]
pub struct Progress {
    /// Everything that is in place, including what was already there.
    pub bytes: u64,
    /// Only what travelled over the cable in this session. Used for the speed.
    pub moved: u64,
    pub files: u64,
    /// Entry being written and how much of it is there.
    pub now: Option<(u32, u64)>,
    /// Entries that failed since the last report.
    pub failed: Vec<(u32, String)>,
}

#[derive(Serialize, Deserialize, Debug, Default)]
pub struct Summary {
    pub failed: Vec<String>,
    /// Files whose contents didn't match and must be sent again from the start.
    pub again: u64,
}

/// What went wrong. The window turns this into a title, advice and a button.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq)]
pub enum Cause {
    /// The other PC is visible but doesn't accept connections.
    Blocked,
    Busy,
    NoSpace,
    /// The chosen folder can't be used.
    Folder,
    Lost,
    Version,
    NothingToSend,
    Other,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Fault {
    pub cause: Cause,
    pub text: String,
}

impl Fault {
    pub fn new(cause: Cause, text: impl Into<String>) -> Fault {
        Fault { cause, text: text.into() }
    }
    pub fn from_io(e: &io::Error) -> Fault {
        let cause = if e.kind() == io::ErrorKind::Unsupported { Cause::Version } else { Cause::Other };
        Fault::new(cause, crate::send::sentence(&crate::paths::explain(e)))
    }
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Stop {
    /// None when the person pressed Cancel.
    pub reason: Option<Fault>,
}

fn noise(e: snow::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("secure connection failed: {e}"))
}
pub fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

pub struct Sender {
    tcp: TcpStream,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    plain: Vec<u8>,
    out: Vec<u8>,
}

pub struct Receiver {
    tcp: TcpStream,
    noise: Arc<StatelessTransportState>,
    nonce: u64,
    raw: Vec<u8>,
    plain: Vec<u8>,
    pos: usize,
}

pub struct Secure {
    pub tx: Sender,
    pub rx: Receiver,
    pub peer: [u8; 32],
    /// Same six digits on both PCs unless someone is sitting in the middle.
    pub code: String,
}

pub fn public_key(private: &[u8; 32]) -> [u8; 32] {
    use snow::resolvers::{CryptoResolver, DefaultResolver};
    let mut dh = DefaultResolver.resolve_dh(&snow::params::DHChoice::Curve25519).expect("built in");
    dh.set(private);
    dh.pubkey().try_into().expect("32 bytes")
}

pub fn secure(mut tcp: TcpStream, key: &[u8; 32], initiator: bool) -> io::Result<Secure> {
    tcp.set_nodelay(true)?;
    tcp.set_read_timeout(Some(SILENCE))?;
    let b = snow::Builder::new(PATTERN.parse().map_err(noise)?)
        .local_private_key(key)
        .and_then(|b| b.prologue(PROLOGUE))
        .map_err(noise)?;
    let mut hs = if initiator { b.build_initiator() } else { b.build_responder() }.map_err(noise)?;
    let mut buf = vec![0u8; 1024];
    let mut mine = initiator;
    while !hs.is_handshake_finished() {
        if mine {
            let n = hs.write_message(&[], &mut buf[2..]).map_err(noise)?;
            buf[..2].copy_from_slice(&(n as u16).to_be_bytes());
            tcp.write_all(&buf[..n + 2])?;
        } else {
            let mut len = [0u8; 2];
            tcp.read_exact(&mut len)?;
            let n = u16::from_be_bytes(len) as usize;
            if n > 512 {
                return Err(bad("this is not a Patchcord connection"));
            }
            let mut msg = vec![0u8; n];
            tcp.read_exact(&mut msg)?;
            hs.read_message(&msg, &mut buf).map_err(noise)?;
        }
        mine = !mine;
    }
    let peer: [u8; 32] = hs.get_remote_static().and_then(|k| k.try_into().ok()).ok_or_else(|| bad("no key"))?;
    let hash = hs.get_handshake_hash().to_vec();
    let noise = Arc::new(hs.into_stateless_transport_mode().map_err(noise)?);
    let mut tx = Sender {
        tcp: tcp.try_clone()?,
        noise: noise.clone(),
        nonce: 0,
        plain: Vec::with_capacity(PLAIN),
        out: Vec::with_capacity(20 * (FRAME + 2)),
    };
    let mut rx = Receiver { tcp, noise, nonce: 0, raw: vec![0; FRAME], plain: vec![], pos: 0 };

    // The code: the initiator commits to its random number before it sees the other one,
    // so nobody can search for a key that produces matching digits.
    let mut own = [0u8; 32];
    getrandom::fill(&mut own).map_err(|e| io::Error::other(e.to_string()))?;
    let mut other = [0u8; 32];
    let digits = |a: &[u8; 32], b: &[u8; 32]| {
        let mut h = blake3::Hasher::new_derive_key("patchcord 2026 comparison code");
        h.update(&hash).update(a).update(b);
        let n = u32::from_be_bytes(h.finalize().as_bytes()[..4].try_into().unwrap()) % 1_000_000;
        format!("{:03} {:03}", n / 1000, n % 1000)
    };
    let code = if initiator {
        tx.put(blake3::hash(&own).as_bytes())?;
        tx.flush()?;
        rx.read_exact(&mut other)?;
        tx.put(&own)?;
        tx.flush()?;
        digits(&own, &other)
    } else {
        let mut promise = [0u8; 32];
        rx.read_exact(&mut promise)?;
        tx.put(&own)?;
        tx.flush()?;
        rx.read_exact(&mut other)?;
        if blake3::hash(&other) != promise {
            return Err(bad("secure connection failed: codes changed"));
        }
        digits(&other, &own)
    };
    Ok(Secure { tx, rx, peer, code })
}

impl Sender {
    fn put(&mut self, mut data: &[u8]) -> io::Result<()> {
        while !data.is_empty() {
            let n = (PLAIN - self.plain.len()).min(data.len());
            self.plain.extend_from_slice(&data[..n]);
            data = &data[n..];
            if self.plain.len() == PLAIN {
                self.seal()?;
                if self.out.len() >= 16 * (FRAME + 2) {
                    self.push()?;
                }
            }
        }
        Ok(())
    }

    fn seal(&mut self) -> io::Result<()> {
        if self.plain.is_empty() {
            return Ok(());
        }
        let at = self.out.len();
        let n = self.plain.len() + TAG;
        self.out.resize(at + 2 + n, 0);
        self.out[at..at + 2].copy_from_slice(&(n as u16).to_be_bytes());
        self.noise.write_message(self.nonce, &self.plain, &mut self.out[at + 2..]).map_err(noise)?;
        self.nonce += 1;
        self.plain.clear();
        Ok(())
    }

    fn push(&mut self) -> io::Result<()> {
        let r = self.tcp.write_all(&self.out);
        self.out.clear();
        r
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.seal()?;
        self.push()
    }

    /// Queues a message. Call `flush` when the other side should get it now.
    pub fn raw(&mut self, kind: u8, body: &[u8]) -> io::Result<()> {
        let len = u32::try_from(body.len()).map_err(|_| bad("message too long"))?;
        let mut head = [kind, 0, 0, 0, 0];
        head[1..].copy_from_slice(&len.to_be_bytes());
        self.put(&head)?;
        self.put(body)
    }

    pub fn send<T: Serialize>(&mut self, kind: u8, body: &T) -> io::Result<()> {
        let b = postcard::to_stdvec(body).map_err(io::Error::other)?;
        self.raw(kind, &b)?;
        self.flush()
    }

    /// A handle that can break the connection from another thread.
    pub fn breaker(&self) -> io::Result<TcpStream> {
        self.tcp.try_clone()
    }

    /// Says nothing more will be sent, while still letting queued data arrive.
    pub fn finish(&mut self) {
        let _ = self.flush();
        let _ = self.tcp.shutdown(std::net::Shutdown::Write);
    }
}

impl Read for Receiver {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos == self.plain.len() {
            let mut len = [0u8; 2];
            self.tcp.read_exact(&mut len)?;
            let n = u16::from_be_bytes(len) as usize;
            if n <= TAG {
                return Err(bad("damaged data"));
            }
            self.tcp.read_exact(&mut self.raw[..n])?;
            self.plain.resize(n - TAG, 0);
            self.noise.read_message(self.nonce, &self.raw[..n], &mut self.plain).map_err(noise)?;
            self.nonce += 1;
            self.pos = 0;
        }
        let n = buf.len().min(self.plain.len() - self.pos);
        buf[..n].copy_from_slice(&self.plain[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Receiver {
    /// Next message, no longer than `limit` bytes.
    pub fn next(&mut self, limit: usize) -> io::Result<(u8, Vec<u8>)> {
        let mut head = [0u8; 5];
        self.read_exact(&mut head)?;
        let len = u32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
        if len > limit {
            return Err(bad("message too long"));
        }
        // Grows as data arrives, so a false length can't reserve lots of memory.
        let mut body = Vec::with_capacity(len.min(1 << 20));
        (&mut *self).take(len as u64).read_to_end(&mut body)?;
        if body.len() != len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok((head[0], body))
    }

    /// Reads and ignores what is left, so the last message we sent isn't lost.
    pub fn drain(&mut self) {
        let _ = self.tcp.set_read_timeout(Some(Duration::from_millis(500)));
        let end = std::time::Instant::now() + Duration::from_secs(3);
        let mut b = [0u8; 65536];
        while std::time::Instant::now() < end {
            match self.tcp.read(&mut b) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}

pub fn decode<T: DeserializeOwned>(b: &[u8]) -> io::Result<T> {
    postcard::from_bytes(b)
        .map_err(|_| io::Error::new(io::ErrorKind::Unsupported, "the other computer runs a different version of Patchcord"))
}
