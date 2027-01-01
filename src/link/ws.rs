//! The little of WebSocket (RFC 6455) a JSON-RPC client needs, over a Unix socket:
//! the upgrade handshake, masked text frames out, and whole messages in. Codex's
//! app-server speaks JSON-RPC over WebSocket on its `unix://` listener, and mmux has
//! no async runtime to hang a library on — blocking reads on a thread of their own
//! are all this takes.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A message larger than this is a protocol error rather than something to buffer.
const MAX_MESSAGE: u64 = 64 * 1024 * 1024;
/// How long a write may block before the connection counts as stuck. Writes happen
/// on the UI thread, so this bounds what a wedged server can cost a frame.
const WRITE_WAIT: Duration = Duration::from_secs(2);

/// The sending half: cloneable, so the UI thread can write requests while the reader
/// thread answers pings.
#[derive(Clone)]
pub struct Sender {
    stream: Arc<Mutex<UnixStream>>,
}

/// The receiving half, owned by the reader thread.
pub struct Receiver {
    stream: UnixStream,
    pong: Sender,
}

/// Connect to the WebSocket server listening on the Unix socket at `path`.
pub fn connect(path: &Path) -> io::Result<(Sender, Receiver)> {
    let mut stream = UnixStream::connect(path)?;
    stream.set_write_timeout(Some(WRITE_WAIT))?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let key = base64(&random_bytes::<16>());
    write!(
        stream,
        "GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    )?;
    // Read the response head byte by byte: anything after it is already a frame.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 {
            return Err(bad("oversized handshake response"));
        }
        stream.read_exact(&mut byte)?;
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head);
    let status = head.lines().next().unwrap_or_default();
    if status.split_whitespace().nth(1) != Some("101") {
        return Err(bad(&format!("not a WebSocket endpoint ({status})")));
    }
    stream.set_read_timeout(None)?;
    let sender = Sender {
        stream: Arc::new(Mutex::new(stream.try_clone()?)),
    };
    Ok((
        sender.clone(),
        Receiver {
            stream,
            pong: sender,
        },
    ))
}

impl Sender {
    /// Send one text message.
    pub fn send(&self, text: &str) -> io::Result<()> {
        self.frame(0x1, text.as_bytes())
    }

    /// Say goodbye and shut the socket down, which also ends the reader's blocked read.
    pub fn close(&self) {
        let _ = self.frame(0x8, &[]);
        if let Ok(stream) = self.stream.lock() {
            let _ = stream.shutdown(std::net::Shutdown::Both);
        }
    }

    /// One final frame with `opcode`. A client masks everything it sends.
    fn frame(&self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut out = Vec::with_capacity(payload.len() + 14);
        out.push(0x80 | opcode);
        match payload.len() {
            n if n < 126 => out.push(0x80 | n as u8),
            n if n <= u16::MAX as usize => {
                out.push(0x80 | 126);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                out.push(0x80 | 127);
                out.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        let mask = random_bytes::<4>();
        out.extend_from_slice(&mask);
        out.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        let mut stream = self.stream.lock().map_err(|_| bad("writer poisoned"))?;
        stream.write_all(&out)
    }
}

impl Receiver {
    /// The next whole text (or binary) message. Pings are answered and fragments
    /// joined on the way; a close frame or a dropped connection is an error.
    pub fn recv(&mut self) -> io::Result<String> {
        let mut message: Vec<u8> = Vec::new();
        loop {
            let mut head = [0u8; 2];
            self.stream.read_exact(&mut head)?;
            let (fin, opcode) = (head[0] & 0x80 != 0, head[0] & 0x0f);
            let masked = head[1] & 0x80 != 0;
            let len = match head[1] & 0x7f {
                126 => {
                    let mut b = [0u8; 2];
                    self.stream.read_exact(&mut b)?;
                    u16::from_be_bytes(b) as u64
                }
                127 => {
                    let mut b = [0u8; 8];
                    self.stream.read_exact(&mut b)?;
                    u64::from_be_bytes(b)
                }
                n => n as u64,
            };
            if len + message.len() as u64 > MAX_MESSAGE {
                return Err(bad("oversized message"));
            }
            let mut mask = [0u8; 4];
            if masked {
                self.stream.read_exact(&mut mask)?;
            }
            let mut payload = vec![0u8; len as usize];
            self.stream.read_exact(&mut payload)?;
            if masked {
                for (i, b) in payload.iter_mut().enumerate() {
                    *b ^= mask[i % 4];
                }
            }
            match opcode {
                0x0..=0x2 => {
                    message.extend_from_slice(&payload);
                    if fin {
                        return Ok(String::from_utf8_lossy(&message).into_owned());
                    }
                }
                0x8 => return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "closed")),
                0x9 => self.pong.frame(0xA, &payload)?,
                _ => {}
            }
        }
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Random bytes for the handshake key and frame masks. Neither is a secret — the mask
/// only has to be unpredictable to intermediaries, and there are none on a Unix
/// socket — so a clock-seeded fallback is fine when `/dev/urandom` can't be read.
fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .is_ok();
    if !ok {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
            .to_le_bytes();
        for (i, x) in b.iter_mut().enumerate() {
            *x = nanos[i % nanos.len()];
        }
    }
    b
}

fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, &b)| n | (b as u32) << (16 - 8 * i));
        for i in 0..4 {
            match i <= chunk.len() {
                true => out.push(ALPHABET[(n >> (18 - 6 * i)) as usize & 63] as char),
                false => out.push('='),
            }
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::os::unix::net::UnixListener;

    /// The server side of the handshake, for fixtures: read the request head and
    /// accept. (The accept key isn't computed — the client doesn't check it.)
    pub(crate) fn accept(stream: &mut UnixStream) {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            head.push(byte[0]);
        }
        assert!(String::from_utf8_lossy(&head).contains("Sec-WebSocket-Key: "));
        stream
            .write_all(
                b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
            )
            .unwrap();
    }

    /// An unmasked server frame.
    pub(crate) fn server_frame(opcode: u8, fin: bool, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![opcode | if fin { 0x80 } else { 0 }];
        match payload.len() {
            n if n < 126 => out.push(n as u8),
            n if n <= u16::MAX as usize => {
                out.push(126);
                out.extend_from_slice(&(n as u16).to_be_bytes());
            }
            n => {
                out.push(127);
                out.extend_from_slice(&(n as u64).to_be_bytes());
            }
        }
        out.extend_from_slice(payload);
        out
    }

    /// Read one masked client frame as `(opcode, payload)`.
    pub(crate) fn client_frame(stream: &mut UnixStream) -> io::Result<(u8, Vec<u8>)> {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head)?;
        assert!(head[1] & 0x80 != 0, "client frames are masked");
        let len = match head[1] & 0x7f {
            126 => {
                let mut b = [0u8; 2];
                stream.read_exact(&mut b)?;
                u16::from_be_bytes(b) as usize
            }
            127 => {
                let mut b = [0u8; 8];
                stream.read_exact(&mut b)?;
                u64::from_be_bytes(b) as usize
            }
            n => n as usize,
        };
        let mut mask = [0u8; 4];
        stream.read_exact(&mut mask)?;
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload)?;
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i % 4];
        }
        Ok((head[0] & 0x0f, payload))
    }

    pub(crate) fn socket_path(tag: &str) -> std::path::PathBuf {
        // Short on purpose: a Unix socket path is capped near 104 bytes.
        std::path::PathBuf::from(format!(
            "/tmp/mmux-{tag}-{}.sock",
            &crate::agent::mint_uuid()[..8]
        ))
    }

    #[test]
    fn base64_pads_like_the_rfc() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn messages_round_trip_with_fragments_pings_and_long_payloads() {
        let path = socket_path("ws");
        let listener = UnixListener::bind(&path).unwrap();
        let long = "x".repeat(70_000);
        let expect = long.clone();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            accept(&mut s);
            assert_eq!(client_frame(&mut s).unwrap(), (1, b"hello".to_vec()));
            assert_eq!(client_frame(&mut s).unwrap(), (1, expect.into_bytes()));
            s.write_all(&server_frame(0x1, false, b"{\"a\":")).unwrap();
            s.write_all(&server_frame(0x9, true, b"p")).unwrap();
            s.write_all(&server_frame(0x0, true, b"1}")).unwrap();
            assert_eq!(client_frame(&mut s).unwrap(), (0xA, b"p".to_vec()));
            s.write_all(&server_frame(0x1, true, &[b'y'; 300])).unwrap();
            s.write_all(&server_frame(0x8, true, b"")).unwrap();
        });
        let (tx, mut rx) = connect(&path).unwrap();
        tx.send("hello").unwrap();
        tx.send(&long).unwrap();
        assert_eq!(rx.recv().unwrap(), "{\"a\":1}");
        assert_eq!(rx.recv().unwrap(), "y".repeat(300));
        assert!(rx.recv().is_err(), "a close frame ends the stream");
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_plain_http_answer_is_refused() {
        let path = socket_path("wsbad");
        let listener = UnixListener::bind(&path).unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 512];
            let _ = s.read(&mut buf);
            s.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").unwrap();
        });
        assert!(connect(&path).is_err());
        server.join().unwrap();
        let _ = std::fs::remove_file(&path);
    }
}
