//! A TCP relay between a client and a PostgreSQL server that counts round trips at the socket and
//! may delay each direction, so a test holds a bound on messages without a clock and a
//! measurement sees a far server.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const NOBODY: u8 = 0;
const CLIENT: u8 = 1;
const SERVER: u8 = 2;

/// A relay to one server. A round trip is a burst of bytes from the client that follows bytes
/// from the server (or the start of a connection): a pipelined run of statements sent without
/// waiting for an answer is one.
#[derive(Debug)]
pub struct Relay {
    address: SocketAddr,
    trips: Arc<AtomicU64>,
    connections: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    refuse: Arc<AtomicBool>,
}

impl Relay {
    /// Relays to `server` (`host:port`), each direction delayed by `delay`.
    pub fn start(server: &str, delay: Duration) -> Relay {
        let listener = TcpListener::bind("127.0.0.1:0").expect("a port for the relay");
        let address = listener.local_addr().expect("its address");
        let relay = Relay {
            address,
            trips: Arc::default(),
            connections: Arc::default(),
            stop: Arc::default(),
            refuse: Arc::default(),
        };
        let (trips, connections, stop, refuse) = (
            relay.trips.clone(),
            relay.connections.clone(),
            relay.stop.clone(),
            relay.refuse.clone(),
        );
        let server = server.to_owned();
        thread::spawn(move || {
            for client in listener.incoming() {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let Ok(client) = client else { continue };
                let Ok(upstream) = TcpStream::connect(&server) else {
                    continue;
                };
                connections.fetch_add(1, Ordering::Relaxed);
                pump(client, upstream, delay, trips.clone(), refuse.clone());
            }
        });
        relay
    }

    /// `location` with its host and port replaced by the relay's.
    pub fn through(&self, location: &str) -> String {
        let (scheme, rest) = location.split_once("://").expect("a URL");
        let (user, host) = rest
            .split_once('@')
            .map_or(("", rest), |(user, host)| (user, host));
        let tail = host.find(['/', '?']).map_or("", |at| &host[at..]);
        let user = if user.is_empty() {
            String::new()
        } else {
            format!("{user}@")
        };
        format!("{scheme}://{user}{}{tail}", self.address)
    }

    /// The round trips since the start or the last [`reset`](Self::reset), once nothing has
    /// moved for a moment (a statement sent and not waited for has been seen by then).
    pub fn trips(&self) -> u64 {
        let mut last = self.trips.load(Ordering::SeqCst);
        loop {
            thread::sleep(Duration::from_millis(150));
            let now = self.trips.load(Ordering::SeqCst);
            if now == last {
                return now;
            }
            last = now;
        }
    }

    /// From now on, answers a startup message that names `options` as a pooler that does not take
    /// it does, with a fatal error, and goes on relaying every other.
    pub fn refuse_startup_options(&self) {
        self.refuse.store(true, Ordering::Relaxed);
    }

    /// The connections made through the relay.
    pub fn connections(&self) -> u64 {
        self.connections.load(Ordering::Relaxed)
    }

    /// Counts from nothing again.
    pub fn reset(&self) {
        let _ = self.trips();
        self.trips.store(0, Ordering::SeqCst);
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.address);
    }
}

/// The two directions of one connection, each on a pair of threads: one reads and stamps when
/// the bytes may leave, one waits until then and writes.
fn pump(
    client: TcpStream,
    server: TcpStream,
    delay: Duration,
    trips: Arc<AtomicU64>,
    refuse: Arc<AtomicBool>,
) {
    let _ = client.set_nodelay(true);
    let _ = server.set_nodelay(true);
    let last = Arc::new(AtomicU8::new(NOBODY));
    for (from, to, who) in [
        (client.try_clone(), server.try_clone(), CLIENT),
        (server.try_clone(), client.try_clone(), SERVER),
    ] {
        let (Ok(mut from), Ok(mut to)) = (from, to) else {
            return;
        };
        let (send, receive) = mpsc::channel::<(Instant, Vec<u8>)>();
        let (last, trips, refuse) = (last.clone(), trips.clone(), refuse.clone());
        let closing = (from.try_clone(), to.try_clone());
        let trace = std::env::var_os("COQUI_RELAY_TRACE").is_some();
        thread::spawn(move || {
            let mut buffer = vec![0_u8; 64 * 1024];
            while let Ok(read) = from.read(&mut buffer) {
                if read == 0 {
                    break;
                }
                if who == CLIENT && refuse.load(Ordering::Relaxed) && has_options(&buffer[..read]) {
                    let _ = from.write_all(&unsupported_startup_parameter());
                    let _ = from.shutdown(Shutdown::Both);
                    break;
                }
                let before = last.swap(who, Ordering::SeqCst);
                if who == CLIENT && before != CLIENT {
                    trips.fetch_add(1, Ordering::SeqCst);
                }
                if trace {
                    let head = String::from_utf8_lossy(&buffer[..read.min(60)])
                        .replace(|c: char| c.is_control(), ".");
                    eprintln!(
                        "RELAY {} {read} bytes {head}",
                        if who == CLIENT { "->" } else { "<-" }
                    );
                }
                if send
                    .send((Instant::now() + delay, buffer[..read].to_vec()))
                    .is_err()
                {
                    break;
                }
            }
        });
        thread::spawn(move || {
            while let Ok((due, bytes)) = receive.recv() {
                if let Some(wait) = due.checked_duration_since(Instant::now()) {
                    thread::sleep(wait);
                }
                if to.write_all(&bytes).is_err() {
                    break;
                }
            }
            if let (Ok(from), Ok(to)) = closing {
                let _ = from.shutdown(Shutdown::Both);
                let _ = to.shutdown(Shutdown::Both);
            }
        });
    }
}

/// The `host:port` of a PostgreSQL URL.
pub fn server_of(url: &str) -> String {
    let (_, rest) = url.split_once("://").expect("a URL");
    let host = rest.split_once('@').map_or(rest, |(_, host)| host);
    host[..host.find(['/', '?']).unwrap_or(host.len())].to_owned()
}

/// Whether `bytes` are a startup message that names the `options` parameter.
fn has_options(bytes: &[u8]) -> bool {
    bytes.windows(9).any(|window| window == b"\0options\0")
}

/// What a pooler that does not take a startup parameter answers: a fatal `ErrorResponse`.
fn unsupported_startup_parameter() -> Vec<u8> {
    let mut fields = Vec::new();
    for (code, text) in [
        (b'S', "FATAL"),
        (b'V', "FATAL"),
        (b'C', "08P01"),
        (b'M', "unsupported startup parameter: options"),
    ] {
        fields.push(code);
        fields.extend_from_slice(text.as_bytes());
        fields.push(0);
    }
    fields.push(0);
    let mut message = vec![b'E'];
    message.extend_from_slice(&u32::try_from(fields.len() + 4).unwrap().to_be_bytes());
    message.extend_from_slice(&fields);
    message
}
