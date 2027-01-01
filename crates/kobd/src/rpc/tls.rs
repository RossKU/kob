//! Blocking TLS and a minimal HTTP/1.1 GET.
//!
//! The callers need them outside the async WebSocket client. They are the HTTPS API of the Kaspa
//! resolver (`rpc::resolver`), the KAS/USD price fetch (`api::price`), and the blocking node
//! client of the x402 facilitator (`x402::node`) on a `wss://` node.
//!
//! TLS is rustls with the ring provider and the webpki roots compiled in, as the async client
//! (`tokio-tungstenite`) uses. There is no system OpenSSL and no system certificate store. The
//! trust is the same on every platform and in a container with nothing installed.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

/// The client configuration: ring, the safe default protocol versions and the webpki roots.
fn config() -> Arc<rustls::ClientConfig> {
    static CFG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CFG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .expect("ring supports the default protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(cfg)
    })
    .clone()
}

/// The TCP connection under a [`Stream`].
///
/// With a deadline, no read and no write waits past it. It is checked here, under TLS: one read of a TLS stream takes as
/// many reads of the socket as its record needs, each with a timeout of its own.
pub struct Tcp {
    socket: TcpStream,
    /// The most one read or write waits.
    wait: Duration,
    deadline: Option<Instant>,
    /// Bytes per second that move the deadline on, and the last deadline, see [`connect_paced`].
    pace: Option<(u64, Instant)>,
}

impl Tcp {
    /// The most the next read or write may wait. `None` without a deadline, when the timeouts of the socket hold.
    fn left(&self) -> std::io::Result<Option<Duration>> {
        let Some(deadline) = self.deadline else { return Ok(None) };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "the deadline passed"));
        }
        Ok(Some(left.min(self.wait)))
    }
}

impl Read for Tcp {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if let Some(left) = self.left()? {
            self.socket.set_read_timeout(Some(left))?;
        }
        let n = self.socket.read(buf)?;
        if let (Some(deadline), Some((rate, end))) = (&mut self.deadline, self.pace) {
            let worth = Duration::from_nanos(n as u64 * 1_000_000_000 / rate);
            *deadline = (*deadline + worth).min(Instant::now() + self.wait).min(end);
        }
        Ok(n)
    }
}

impl Write for Tcp {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if let Some(left) = self.left()? {
            self.socket.set_write_timeout(Some(left))?;
        }
        self.socket.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.socket.flush()
    }
}

/// A plain or TLS stream over TCP.
pub enum Stream {
    /// A TCP stream.
    Plain(Tcp),
    /// A TCP stream under TLS.
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Tcp>>),
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
        }
    }
}

/// The parts of a URL that a connection needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Whether the connection uses TLS.
    pub tls: bool,
    /// The host, without brackets for IPv6.
    pub host: String,
    /// The port.
    pub port: u16,
    /// The path with the query. It is `/` when empty.
    pub path: String,
}

/// Splits an `http(s)://` or `ws(s)://` URL into a [`Target`].
///
/// The default ports are 80 and 443. User information is left out of the target, because the
/// WebSocket handshake takes it from the URL. No error text carries it or a query, see
/// `redact_url`.
pub fn target(url: &str) -> Result<Target, String> {
    let shown = crate::rpc::redact_url(url);
    let (scheme, rest) = url.split_once("://").ok_or_else(|| format!("{shown}: not a URL"))?;
    let tls = match scheme {
        "https" | "wss" => true,
        "http" | "ws" => false,
        _ => return Err(format!("{shown}: unsupported scheme")),
    };
    let (authority, path) = kob_protocol::redact::url_host(rest);
    if authority.is_empty() {
        return Err(format!("{shown}: no host"));
    }
    let (host, port) = match authority.strip_prefix('[') {
        // The form `[v6]:port`.
        Some(v6) => {
            let (h, p) = v6.split_once(']').ok_or_else(|| format!("{shown}: bad IPv6 host"))?;
            (h.to_string(), p.strip_prefix(':'))
        }
        None => match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p)),
            None => (authority.to_string(), None),
        },
    };
    let port = match port {
        Some(p) => p.parse().map_err(|_| format!("{shown}: bad port"))?,
        None if tls => 443,
        None => 80,
    };
    let path = if path.is_empty() {
        "/".to_string()
    } else if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_string()
    };
    Ok(Target { tls, host, port, path })
}

/// Connects to `t` with read and write timeouts, and wraps the connection in TLS when `t.tls`.
///
/// The TLS server name is the host. Every address that the host resolves to is tried in turn
/// until one takes the connection, all of them within `timeout`.
pub fn connect(t: &Target, timeout: Duration) -> Result<Stream, String> {
    connect_until(t, Instant::now() + timeout, timeout, None, None)
}

/// [`connect`] for one exchange that is over by `deadline`, whatever the peer sends. No single read or write waits longer
/// than `wait`.
pub fn connect_by(t: &Target, deadline: Instant, wait: Duration) -> Result<Stream, String> {
    connect_until(t, deadline, wait, Some(deadline), None)
}

/// [`connect`] for a transfer of at most `bytes` from a peer that must send `rate` bytes per second. It fails once the peer
/// is `wait` behind, whether it stalls or sends a byte now and then. In all it has the time of `bytes` at this rate and
/// `wait`, also where TLS pads them.
pub fn connect_paced(t: &Target, bytes: u64, rate: u64, wait: Duration) -> Result<Stream, String> {
    let (rate, deadline) = (rate.max(1), Instant::now() + wait);
    connect_until(t, deadline, wait, Some(deadline), Some((rate, deadline + Duration::from_secs(bytes / rate))))
}

fn connect_until(
    t: &Target,
    by: Instant,
    wait: Duration,
    deadline: Option<Instant>,
    pace: Option<(u64, Instant)>,
) -> Result<Stream, String> {
    let addrs: Vec<SocketAddr> =
        (t.host.as_str(), t.port).to_socket_addrs().map_err(|e| format!("resolve {}: {e}", t.host))?.collect();
    let tcp = connect_any(&addrs, by).map_err(|e| format!("connect {}: {e}", t.host))?;
    tcp.set_read_timeout(Some(wait)).map_err(|e| e.to_string())?;
    tcp.set_write_timeout(Some(wait)).map_err(|e| e.to_string())?;
    let _ = tcp.set_nodelay(true);
    let tcp = Tcp { socket: tcp, wait, deadline, pace };
    if !t.tls {
        return Ok(Stream::Plain(tcp));
    }
    let name = rustls::pki_types::ServerName::try_from(t.host.clone()).map_err(|e| format!("{}: {e}", t.host))?;
    let conn = rustls::ClientConnection::new(config(), name).map_err(|e| format!("TLS {}: {e}", t.host))?;
    Ok(Stream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp))))
}

/// A failed connection attempt as an English phrase where its kind says enough.
///
/// The text of the operating system comes in the language of the system.
fn connect_error(e: &std::io::Error) -> String {
    use std::io::ErrorKind as K;
    match e.kind() {
        K::ConnectionRefused => "connection refused".into(),
        K::TimedOut | K::WouldBlock => "timed out".into(),
        K::ConnectionReset | K::ConnectionAborted => "connection reset".into(),
        K::AddrNotAvailable | K::NetworkUnreachable | K::HostUnreachable => "unreachable".into(),
        _ => e.to_string(),
    }
}

/// Connects to the first of `addrs` that takes a TCP connection before `deadline`.
///
/// A host whose first address does not answer, such as an IPv6 one on an IPv4-only link, is
/// reached on the next. Each try gets an equal share of the time left, at least a second and
/// never past the deadline. One address that never answers does not use it all up.
pub fn connect_any(addrs: &[SocketAddr], deadline: Instant) -> Result<TcpStream, String> {
    if addrs.is_empty() {
        return Err("no address".into());
    }
    let mut errors = vec![];
    for (k, addr) in addrs.iter().enumerate() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            errors.push(format!("{addr}: the deadline passed"));
            break;
        }
        let share = (left / (addrs.len() - k) as u32).max(Duration::from_secs(1)).min(left);
        match TcpStream::connect_timeout(addr, share) {
            Ok(s) => return Ok(s),
            Err(e) => errors.push(format!("{addr}: {}", connect_error(&e))),
        }
    }
    Err(errors.join("; "))
}

/// The most a GET answer of [`http_get`] may be, in bytes. The answers of the resolver are small.
const MAX_BODY: usize = 64 * 1024;

/// Makes a `GET url` over HTTP/1.1 with `Connection: close`.
///
/// It returns the status code and the body, with chunked transfer decoded. The whole GET takes at
/// most `timeout`, with every address of the host tried and the answer read. A server that
/// answers a byte at a time does not hold it longer.
pub fn http_get(url: &str, timeout: Duration) -> Result<(u16, String), String> {
    http_get_up_to(url, timeout, MAX_BODY)
}

/// [`http_get`] of an answer of at most `max` bytes, its headers included.
pub fn http_get_up_to(url: &str, timeout: Duration, max: usize) -> Result<(u16, String), String> {
    let t = target(url)?;
    let deadline = Instant::now() + timeout;
    let mut s = connect_by(&t, deadline, timeout)?;
    let host = if (t.tls && t.port == 443) || (!t.tls && t.port == 80) { t.host.clone() } else { format!("{}:{}", t.host, t.port) };
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: kobd/{}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        t.path,
        kob_protocol::VERSION
    );
    s.write_all(req.as_bytes()).map_err(|e| format!("GET {url}: {e}"))?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        if Instant::now() >= deadline {
            return Err(format!("GET {url}: no complete answer within {timeout:?}"));
        }
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                raw.extend_from_slice(&buf[..n]);
                if raw.len() > max {
                    return Err(format!("GET {url}: answer larger than {max} bytes"));
                }
            }
            // A TLS peer that closes without close_notify. What was read is the answer, because of
            // `Connection: close`.
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => break,
            Err(e) => return Err(format!("GET {url}: {e}")),
        }
    }
    parse_response(&raw).map_err(|e| format!("GET {url}: {e}"))
}

/// Parses an HTTP/1.1 response into the status code and the body.
///
/// The body is taken by `Content-Length`, chunked, or to the end.
pub fn parse_response(raw: &[u8]) -> Result<(u16, String), String> {
    let end = raw.windows(4).position(|w| w == b"\r\n\r\n").ok_or("no end of headers")?;
    let head = std::str::from_utf8(&raw[..end]).map_err(|_| "headers are not text")?;
    let mut lines = head.split("\r\n");
    let status_line = lines.next().ok_or("no status line")?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(format!("not HTTP/1.x: {status_line}"));
    }
    let status: u16 = parts.next().and_then(|c| c.parse().ok()).ok_or_else(|| format!("bad status line: {status_line}"))?;
    let (mut chunked, mut length) = (false, None);
    for l in lines {
        let Some((k, v)) = l.split_once(':') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim());
        if k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked") {
            chunked = true;
        } else if k == "content-length" {
            length = Some(v.parse::<usize>().map_err(|_| format!("bad Content-Length {v}"))?);
        }
    }
    let rest = &raw[end + 4..];
    let body = if chunked {
        dechunk(rest)?
    } else if let Some(n) = length {
        rest.get(..n).ok_or_else(|| format!("body of {} bytes, Content-Length {n}", rest.len()))?.to_vec()
    } else {
        rest.to_vec()
    };
    Ok((status, String::from_utf8_lossy(&body).into_owned()))
}

fn dechunk(mut rest: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    loop {
        let eol = rest.windows(2).position(|w| w == b"\r\n").ok_or("chunk size without end of line")?;
        let size_text = std::str::from_utf8(&rest[..eol]).map_err(|_| "chunk size is not text")?;
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| format!("bad chunk size {size_text}"))?;
        rest = &rest[eol + 2..];
        if size == 0 {
            return Ok(out);
        }
        let chunk = rest.get(..size).ok_or("chunk shorter than its size")?;
        out.extend_from_slice(chunk);
        rest = rest.get(size + 2..).ok_or("chunk without its end of line")?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_split_into_targets() {
        assert_eq!(
            target("https://eric.kaspa.stream/v2/kaspa/mainnet/tls/wrpc/borsh").unwrap(),
            Target { tls: true, host: "eric.kaspa.stream".into(), port: 443, path: "/v2/kaspa/mainnet/tls/wrpc/borsh".into() }
        );
        assert_eq!(
            target("wss://alpha-10.kaspa.stream/kaspa/testnet-10/wrpc/borsh").unwrap(),
            Target { tls: true, host: "alpha-10.kaspa.stream".into(), port: 443, path: "/kaspa/testnet-10/wrpc/borsh".into() }
        );
        assert_eq!(
            target("http://127.0.0.1:8888").unwrap(),
            Target { tls: false, host: "127.0.0.1".into(), port: 8888, path: "/".into() }
        );
        assert_eq!(
            target("ws://[::1]:17210/x?y").unwrap(),
            Target { tls: false, host: "::1".into(), port: 17210, path: "/x?y".into() }
        );
        assert_eq!(target("ws://h?q=1").unwrap().path, "/?q=1");
        // User information is not part of the target, and errors never show it.
        assert_eq!(
            target("wss://user:pw@h.example:8443/p").unwrap(),
            Target { tls: true, host: "h.example".into(), port: 8443, path: "/p".into() }
        );
        for bad in ["ftp://x", "x", "https://", "http://h:99999/", "ws://user:hunter2@h:bad"] {
            let e = target(bad).unwrap_err();
            assert!(!e.contains("hunter2"), "{e}");
        }
    }

    /// A peer that sends a byte now and then keeps every single read short of its timeout.
    #[test]
    fn an_exchange_ends_at_its_deadline() {
        let peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let t = target(&format!("http://{}", peer.local_addr().unwrap())).unwrap();
        let drip = std::thread::spawn(move || {
            let (mut s, _) = peer.accept().unwrap();
            while s.write_all(b"x").is_ok() {
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        let started = Instant::now();
        let mut s = connect_by(&t, started + Duration::from_millis(400), Duration::from_secs(30)).unwrap();
        let mut got = Vec::new();
        assert!(s.read_to_end(&mut got).is_err());
        assert!(!got.is_empty() && started.elapsed() < Duration::from_secs(10));
        drop(s);
        drip.join().unwrap();
    }

    #[test]
    fn a_paced_transfer_lasts_as_long_as_its_peer_keeps_up() {
        // Sends `bytes` every 20 ms, 150 times.
        let from = |bytes: usize, most: u64, wait: Duration| {
            let peer = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let t = target(&format!("http://{}", peer.local_addr().unwrap())).unwrap();
            let sender = std::thread::spawn(move || {
                let (mut s, _) = peer.accept().unwrap();
                for _ in 0..150 {
                    if s.write_all(&vec![b'x'; bytes]).is_err() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
            });
            let mut got = Vec::new();
            let result = connect_paced(&t, most, 5_000, wait).unwrap().read_to_end(&mut got);
            sender.join().unwrap();
            (result.is_ok(), got.len())
        };
        // Three seconds in all. Ten times the rate is enough although that is longer than the wait, a hundredth is not.
        assert_eq!(from(1_000, 150_000, Duration::from_secs(2)), (true, 150_000));
        let (whole, got) = from(1, 150_000, Duration::from_millis(400));
        assert!(!whole && got < 150);
        // Nor does it last when more comes than there should be.
        let (whole, got) = from(1_000, 5_000, Duration::from_millis(400));
        assert!(!whole && got < 150_000);
    }

    #[test]
    fn responses_parse_with_length_chunks_or_to_the_end() {
        let r = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 11\r\n\r\n{\"url\":\"x\"}trailing";
        assert_eq!(parse_response(r).unwrap(), (200, "{\"url\":\"x\"}".into()));
        let r = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n4\r\n{\"a\"\r\n3;ext=1\r\n:1}\r\n0\r\n\r\n";
        assert_eq!(parse_response(r).unwrap(), (200, "{\"a\":1}".into()));
        let r = b"HTTP/1.0 404 Not Found\r\n\r\nNOT FOUND";
        assert_eq!(parse_response(r).unwrap(), (404, "NOT FOUND".into()));
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nshort").is_err());
        assert!(parse_response(b"SSH-2.0 hello\r\n\r\n").is_err());
        assert!(parse_response(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n").is_err());
        assert!(parse_response(b"HTTP/1.1 200").is_err());
    }

    /// Every address of a host is tried until one takes the connection, here after the first
    /// refuses it. A deadline that passed tries none.
    #[test]
    fn every_address_is_tried_within_the_deadline() {
        let open = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap() // closed when `l` drops
        };
        let addrs = [closed, open.local_addr().unwrap()];
        let s = connect_any(&addrs, Instant::now() + Duration::from_secs(30)).expect("the second address");
        assert_eq!(s.peer_addr().unwrap(), open.local_addr().unwrap());
        let e = connect_any(&addrs, Instant::now() - Duration::from_secs(1)).unwrap_err();
        assert!(e.contains("the deadline passed"), "{e}");
        assert_eq!(connect_any(&[], Instant::now() + Duration::from_secs(1)).unwrap_err(), "no address");
    }

    /// A GET against a local server, plain HTTP end to end. The TLS path is the same request over
    /// rustls.
    #[test]
    fn a_get_against_a_local_server() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let srv = std::thread::spawn(move || {
            let (mut c, _) = l.accept().unwrap();
            let mut req = vec![0u8; 1024];
            let n = c.read(&mut req).unwrap();
            let req = String::from_utf8_lossy(&req[..n]).into_owned();
            c.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").unwrap();
            req
        });
        let (status, body) =
            http_get(&format!("http://127.0.0.1:{port}/v2/kaspa/mainnet/tls/wrpc/borsh"), Duration::from_secs(5)).unwrap();
        assert_eq!((status, body.as_str()), (200, "ok"));
        let req = srv.join().unwrap();
        assert!(req.starts_with("GET /v2/kaspa/mainnet/tls/wrpc/borsh HTTP/1.1\r\n"), "{req}");
        assert!(req.contains(&format!("Host: 127.0.0.1:{port}\r\n")) && req.contains("Connection: close"), "{req}");
    }
}
