//! A minimal HTTP/1.1 client for stream checks.
//!
//! It replaces `reqwest` for one reason: the TCP receive buffer. A stream
//! server sends a burst of audio on connect, and whatever fits in our receive
//! window arrives whether we read it or not. A small `SO_RCVBUF`, set before
//! connecting, cut the traffic of a check by ~58% on the VPS (issue #4,
//! tools/rcvbuf-spike). `reqwest` cannot set it.
//!
//! What it does: GET with `Icy-MetaData: 1` and `Connection: close`, up to 5
//! redirects, TLS through rustls with the platform verifier (as `reqwest` did),
//! `ICY 200 OK` status lines (Shoutcast v1), and chunked bodies. Nothing else:
//! no keep-alive, no compression, no proxies.
//!
//! SSRF: every hop's URL goes through `net::url_allowed` and every resolved
//! address through `net::is_public_ip`, so a station URL or a redirect can
//! never reach the VPS or its internal network.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use url::{Host, Position, Url};

use crate::config::Config;
use crate::net::{is_public_ip, url_allowed};

const MAX_REDIRECTS: usize = 5;
const MAX_HEAD: usize = 16 * 1024;
const READ_CHUNK: usize = 16 * 1024;

#[derive(Debug, PartialEq)]
pub enum Error {
    /// The URL, a redirect target or every resolved address is not public.
    NotAllowed,
    InvalidUrl,
    TooManyRedirects,
    Connect,
    Tls,
    /// The server sent something that is not an HTTP response.
    BadResponse(&'static str),
    Read,
}

impl Error {
    /// The short form stored in `checks.error`.
    pub fn short(&self) -> String {
        match self {
            Error::NotAllowed => "address not allowed".into(),
            Error::InvalidUrl => "invalid url".into(),
            Error::TooManyRedirects => "redirect refused".into(),
            Error::Connect => "connect failed".into(),
            Error::Tls => "tls failed".into(),
            Error::BadResponse(what) => format!("bad response: {what}"),
            Error::Read => "read failed".into(),
        }
    }
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

pub struct StreamClient {
    tls: Arc<rustls::ClientConfig>,
    user_agent: String,
    /// `SO_RCVBUF` in bytes; 0 leaves the system default (autotuning).
    recv_buffer: u32,
    allow_private: bool,
    connect_timeout: Duration,
}

impl StreamClient {
    pub fn new(cfg: &Config) -> Self {
        use rustls_platform_verifier::ConfigVerifierExt;
        let tls = rustls::ClientConfig::with_platform_verifier().expect("TLS configuration");
        StreamClient {
            tls: Arc::new(tls),
            user_agent: cfg.user_agent.clone(),
            recv_buffer: cfg.stream_recv_buffer,
            allow_private: cfg.allow_private_networks,
            connect_timeout: Duration::from_secs(5),
        }
    }

    /// GETs `url`, following redirects, and returns once the response head is
    /// read. Every byte read is added to `received`.
    pub async fn get(&self, mut url: Url, received: &AtomicU64) -> Result<Response, Error> {
        let mut hops = Vec::new();
        for _ in 0..=MAX_REDIRECTS {
            if !url_allowed(&url, self.allow_private) {
                return Err(Error::NotAllowed);
            }
            let mut io = self.connect(&url).await?;
            io.write_all(request(&url, &self.user_agent).as_bytes()).await.map_err(|_| Error::Connect)?;

            let mut buf = Vec::with_capacity(READ_CHUNK);
            let head_len = loop {
                if let Some(i) = find(&buf, b"\r\n\r\n") {
                    break i + 4;
                }
                if buf.len() > MAX_HEAD {
                    return Err(Error::BadResponse("headers too long"));
                }
                let n = read_some(&mut io, &mut buf, received).await?;
                if n == 0 {
                    return Err(Error::BadResponse("closed before headers"));
                }
            };
            let (status, headers) = parse_head(&buf[..head_len])?;
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let location = headers.get("location").and_then(|v| v.to_str().ok()).ok_or(Error::BadResponse("redirect without location"))?;
                hops.push((url.to_string(), status));
                url = url.join(location).map_err(|_| Error::InvalidUrl)?;
                continue;
            }
            let chunked = headers
                .get("transfer-encoding")
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
            let rest = buf.split_off(head_len);
            let mut body = Body { io, chunked: chunked.then(Dechunk::default), pending: Vec::new() };
            body.push(&rest)?;
            return Ok(Response { status, headers, body, url: url.to_string(), hops });
        }
        Err(Error::TooManyRedirects)
    }

    async fn connect(&self, url: &Url) -> Result<Box<dyn Io>, Error> {
        let host = url.host().ok_or(Error::InvalidUrl)?;
        let port = url.port_or_known_default().ok_or(Error::InvalidUrl)?;
        let host_str = match &host {
            Host::Domain(d) => d.to_string(),
            Host::Ipv4(ip) => ip.to_string(),
            Host::Ipv6(ip) => ip.to_string(),
        };
        let resolved: Vec<SocketAddr> = tokio::net::lookup_host((host_str.as_str(), port)).await.map_err(|_| Error::Connect)?.collect();
        let addrs = allowed_addrs(resolved, self.allow_private);
        if addrs.is_empty() {
            return Err(Error::NotAllowed);
        }
        let mut tcp = None;
        for addr in addrs {
            let Ok(socket) = socket_for(addr, self.recv_buffer) else { continue };
            if let Ok(Ok(s)) = tokio::time::timeout(self.connect_timeout, socket.connect(addr)).await {
                tcp = Some(s);
                break;
            }
        }
        let tcp: TcpStream = tcp.ok_or(Error::Connect)?;
        let _ = tcp.set_nodelay(true);
        if url.scheme() == "https" {
            let name = rustls::pki_types::ServerName::try_from(host_str).map_err(|_| Error::InvalidUrl)?;
            let tls = tokio_rustls::TlsConnector::from(self.tls.clone()).connect(name, tcp).await.map_err(|_| Error::Tls)?;
            Ok(Box::new(tls))
        } else {
            Ok(Box::new(tcp))
        }
    }
}

/// Public addresses only (unless private networks are allowed), IPv4 first:
/// a host with broken IPv6 then costs no connect timeout.
fn allowed_addrs(mut addrs: Vec<SocketAddr>, allow_private: bool) -> Vec<SocketAddr> {
    addrs.retain(|a| allow_private || is_public_ip(a.ip()));
    addrs.sort_by_key(|a| a.is_ipv6());
    addrs
}

/// A socket with the receive buffer set. It must be set before `connect`:
/// the window scale is fixed in the SYN.
fn socket_for(addr: SocketAddr, recv_buffer: u32) -> std::io::Result<TcpSocket> {
    let s = if addr.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    if recv_buffer > 0 {
        s.set_recv_buffer_size(recv_buffer)?;
    }
    Ok(s)
}

fn request(url: &Url, user_agent: &str) -> String {
    let target = &url[Position::BeforePath..Position::AfterQuery];
    let target = if target.is_empty() { "/" } else { target };
    let host = url.host_str().unwrap_or_default();
    let host = match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host.to_string(),
    };
    format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: {user_agent}\r\nAccept: */*\r\nIcy-MetaData: 1\r\nConnection: close\r\n\r\n")
}

/// Status and headers from a response head (status line to the empty line).
/// Accepts Shoutcast v1's `ICY 200 OK`. Header values that are not valid
/// HTTP (control characters) are skipped; Latin-1 bytes are kept.
fn parse_head(head: &[u8]) -> Result<(u16, HeaderMap), Error> {
    let fixed;
    let head = if head.starts_with(b"ICY ") {
        fixed = [b"HTTP/1.0 ".as_slice(), &head[4..]].concat();
        &fixed[..]
    } else {
        head
    };
    let mut raw = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut raw);
    match resp.parse(head) {
        Ok(httparse::Status::Complete(_)) => {}
        _ => return Err(Error::BadResponse("not http")),
    }
    let status = resp.code.ok_or(Error::BadResponse("no status"))?;
    let mut headers = HeaderMap::new();
    for h in resp.headers.iter() {
        if let (Ok(name), Ok(value)) = (HeaderName::from_bytes(h.name.as_bytes()), HeaderValue::from_bytes(h.value)) {
            headers.append(name, value);
        }
    }
    Ok((status, headers))
}

fn find(h: &[u8], needle: &[u8]) -> Option<usize> {
    h.windows(needle.len()).position(|w| w == needle)
}

async fn read_some(io: &mut Box<dyn Io>, buf: &mut Vec<u8>, received: &AtomicU64) -> Result<usize, Error> {
    let start = buf.len();
    buf.resize(start + READ_CHUNK, 0);
    let n = io.read(&mut buf[start..]).await.map_err(|_| Error::Read)?;
    buf.truncate(start + n);
    received.fetch_add(n as u64, Ordering::Relaxed);
    Ok(n)
}

pub struct Response {
    pub status: u16,
    pub headers: HeaderMap,
    body: Body,
    /// The URL that answered, after redirects.
    pub url: String,
    /// The redirects followed: (URL, status).
    pub hops: Vec<(String, u16)>,
}

impl Response {
    /// The next piece of the body (chunked encoding removed), or `None` at its end.
    pub async fn chunk(&mut self, received: &AtomicU64) -> Result<Option<Vec<u8>>, Error> {
        self.body.next(received).await
    }
}

struct Body {
    io: Box<dyn Io>,
    chunked: Option<Dechunk>,
    /// Body bytes decoded but not yet returned.
    pending: Vec<u8>,
}

impl Body {
    fn push(&mut self, raw: &[u8]) -> Result<(), Error> {
        match &mut self.chunked {
            Some(d) => d.feed(raw, &mut self.pending),
            None => {
                self.pending.extend_from_slice(raw);
                Ok(())
            }
        }
    }

    async fn next(&mut self, received: &AtomicU64) -> Result<Option<Vec<u8>>, Error> {
        loop {
            if !self.pending.is_empty() {
                return Ok(Some(std::mem::take(&mut self.pending)));
            }
            if self.chunked.as_ref().is_some_and(|d| d.done) {
                return Ok(None);
            }
            let mut raw = Vec::new();
            if read_some(&mut self.io, &mut raw, received).await? == 0 {
                return Ok(None);
            }
            self.push(&raw)?;
        }
    }
}

/// Decodes `Transfer-Encoding: chunked` incrementally.
#[derive(Default)]
struct Dechunk {
    /// Undecoded input.
    raw: Vec<u8>,
    /// Bytes left in the current chunk; `None` while reading a size line.
    left: Option<usize>,
    /// The CRLF after a chunk's data is still to come.
    crlf: bool,
    done: bool,
}

impl Dechunk {
    fn feed(&mut self, input: &[u8], out: &mut Vec<u8>) -> Result<(), Error> {
        self.raw.extend_from_slice(input);
        let mut at = 0;
        while !self.done {
            if self.crlf {
                if self.raw.len() - at < 2 {
                    break;
                }
                if &self.raw[at..at + 2] != b"\r\n" {
                    return Err(Error::BadResponse("bad chunk"));
                }
                at += 2;
                self.crlf = false;
            }
            match self.left {
                None => {
                    let Some(eol) = find(&self.raw[at..], b"\r\n") else {
                        if self.raw.len() - at > 1024 {
                            return Err(Error::BadResponse("bad chunk"));
                        }
                        break;
                    };
                    let line = std::str::from_utf8(&self.raw[at..at + eol]).map_err(|_| Error::BadResponse("bad chunk"))?;
                    let size = usize::from_str_radix(line.split(';').next().unwrap_or("").trim(), 16).map_err(|_| Error::BadResponse("bad chunk"))?;
                    at += eol + 2;
                    if size == 0 {
                        self.done = true; // trailers are ignored
                    } else {
                        self.left = Some(size);
                    }
                }
                Some(left) => {
                    let n = left.min(self.raw.len() - at);
                    if n == 0 {
                        break;
                    }
                    out.extend_from_slice(&self.raw[at..at + n]);
                    at += n;
                    if n == left {
                        self.left = None;
                        self.crlf = true;
                    } else {
                        self.left = Some(left - n);
                    }
                }
            }
        }
        self.raw.drain(..at);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icy;
    use tokio::net::TcpListener;

    #[test]
    fn parses_heads() {
        let (s, h) = parse_head(b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\nicy-metaint: 16000\r\nicy-name: Caf\xe9 FM\r\n\r\n").unwrap();
        assert_eq!(s, 200);
        assert_eq!(h.get("icy-metaint").unwrap(), "16000");
        assert_eq!(icy::decode(h.get("icy-name").unwrap().as_bytes()), "Café FM");
        // Shoutcast v1.
        let (s, h) = parse_head(b"ICY 200 OK\r\nicy-metaint: 8192\r\n\r\n").unwrap();
        assert_eq!((s, h.get("icy-metaint").unwrap().to_str().unwrap()), (200, "8192"));
        assert_eq!(parse_head(b"SSH-2.0-OpenSSH\r\n\r\n").unwrap_err(), Error::BadResponse("not http"));
    }

    #[test]
    fn builds_requests() {
        let r = request(&Url::parse("http://s.example.com:8000/live?x=1").unwrap(), "UA");
        assert!(r.starts_with("GET /live?x=1 HTTP/1.1\r\nHost: s.example.com:8000\r\n"), "{r}");
        assert!(r.contains("Icy-MetaData: 1\r\n") && r.ends_with("\r\n\r\n"));
        let r = request(&Url::parse("https://s.example.com").unwrap(), "UA");
        assert!(r.starts_with("GET / HTTP/1.1\r\nHost: s.example.com\r\n"), "{r}");
    }

    #[test]
    fn decodes_chunks_in_any_split() {
        let wire = b"5\r\nhello\r\n7;ext=1\r\n, world\r\n0\r\n\r\n";
        for split in 1..wire.len() {
            let (mut d, mut out) = (Dechunk::default(), Vec::new());
            for part in wire.chunks(split) {
                d.feed(part, &mut out).unwrap();
            }
            assert_eq!(out, b"hello, world", "split {split}");
            assert!(d.done);
        }
        assert!(Dechunk::default().feed(b"zz\r\n", &mut Vec::new()).is_err());
    }

    #[test]
    fn keeps_public_addresses_ipv4_first() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let addrs = vec![a("[2606:4700::1111]:80"), a("127.0.0.1:80"), a("1.1.1.1:80"), a("[::1]:80"), a("10.0.0.1:80")];
        assert_eq!(allowed_addrs(addrs.clone(), false), vec![a("1.1.1.1:80"), a("[2606:4700::1111]:80")]);
        assert_eq!(allowed_addrs(addrs, true).len(), 5);
    }

    #[test]
    fn sets_the_receive_buffer() {
        let s = socket_for("1.1.1.1:80".parse().unwrap(), 4096).unwrap();
        // Linux doubles the value; other systems keep it.
        assert!(s.recv_buffer_size().unwrap() <= 8192);
        let d = socket_for("1.1.1.1:80".parse().unwrap(), 0).unwrap();
        assert!(d.recv_buffer_size().unwrap() > 8192);
    }

    // ---------- against a local server ----------

    fn client(allow_private: bool) -> StreamClient {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
        let mut cfg = crate::config::Config::from_env();
        cfg.allow_private_networks = allow_private;
        StreamClient::new(&cfg)
    }

    /// An ICY body: `metaint` bytes of audio, then a metadata block.
    fn icy_body(metaint: usize, title: &str) -> Vec<u8> {
        let meta = format!("StreamTitle='{title}';");
        let blocks = meta.len().div_ceil(16);
        let mut b = vec![0xAA; metaint];
        b.push(blocks as u8);
        b.extend_from_slice(meta.as_bytes());
        b.resize(metaint + 1 + blocks * 16, 0);
        b.extend_from_slice(&[0xAA; 64]);
        b
    }

    fn chunked(body: &[u8], size: usize) -> Vec<u8> {
        let mut out = Vec::new();
        for c in body.chunks(size) {
            out.extend_from_slice(format!("{:x}\r\n", c.len()).as_bytes());
            out.extend_from_slice(c);
            out.extend_from_slice(b"\r\n");
        }
        out
    }

    /// Serves canned responses by path; keeps each connection open like a stream.
    async fn server() -> String {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            loop {
                let (mut s, _) = l.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut req = vec![0u8; 2048];
                    let n = s.read(&mut req).await.unwrap();
                    let req = String::from_utf8_lossy(&req[..n]).to_string();
                    assert!(req.contains("\r\nIcy-MetaData: 1\r\n"));
                    let path = req.split_whitespace().nth(1).unwrap().to_string();
                    let mut out: Vec<u8> = match path.as_str() {
                        "/icy" => b"HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\nicy-name: Test FM\r\nicy-metaint: 100\r\n\r\n".to_vec(),
                        "/v1" => b"ICY 200 OK\r\ncontent-type: audio/mpeg\r\nicy-metaint: 100\r\n\r\n".to_vec(),
                        "/chunked" => b"HTTP/1.1 200 OK\r\nContent-Type: audio/aac\r\nTransfer-Encoding: chunked\r\nicy-metaint: 100\r\n\r\n".to_vec(),
                        "/empty-first" | "/empty" => b"HTTP/1.0 200 OK\r\nContent-Type: audio/mpeg\r\nicy-metaint: 100\r\n\r\n".to_vec(),
                        "/plain" => b"HTTP/1.1 200 OK\r\nContent-Type: audio/mpeg\r\n\r\n".to_vec(),
                        "/missing" => b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec(),
                        "/r1" => b"HTTP/1.1 302 Found\r\nLocation: /icy\r\nContent-Length: 0\r\n\r\n".to_vec(),
                        p if p.starts_with("/loop") => format!("HTTP/1.1 302 Found\r\nLocation: {p}x\r\n\r\n").into_bytes(),
                        _ => b"HTTP/1.1 500 Oops\r\n\r\n".to_vec(),
                    };
                    match path.as_str() {
                        "/icy" | "/v1" => out.extend(icy_body(100, "Daft Punk - One More Time")),
                        "/chunked" => out.extend(chunked(&icy_body(100, "Daft Punk - One More Time"), 7)),
                        // An empty first metadata block, then the title (radiojar).
                        "/empty-first" => {
                            out.extend([0xAA; 100]);
                            out.push(0);
                            out.extend(icy_body(100, "Daft Punk - One More Time"));
                        }
                        // Two empty blocks: the title is not looked for any further.
                        "/empty" => {
                            out.extend([0xAA; 100]);
                            out.push(0);
                            out.extend([0xAA; 100]);
                            out.push(0);
                            out.extend(icy_body(100, "Daft Punk - One More Time"));
                        }
                        "/plain" => out.extend([0xAA; 512]),
                        _ => {}
                    }
                    s.write_all(&out).await.unwrap();
                    tokio::time::sleep(Duration::from_millis(500)).await;
                });
            }
        });
        base
    }

    async fn probe(c: &StreamClient, url: &str) -> icy::Probe {
        icy::probe(c, url, Duration::from_secs(5), 131_072, c.allow_private, true).await
    }

    #[tokio::test]
    async fn checks_streams() {
        let base = server().await;
        let c = client(true);
        for path in ["/icy", "/v1", "/chunked", "/r1"] {
            let p = probe(&c, &format!("{base}{path}")).await;
            assert!(p.ok, "{path}: {:?}", p.error);
            assert_eq!(p.title.as_deref(), Some("Daft Punk - One More Time"), "{path}");
            assert_eq!(p.info.as_ref().unwrap().kind, "icy", "{path}");
            assert!(p.bytes > 100, "{path}: {} bytes", p.bytes);
        }
        let p = probe(&c, &format!("{base}/icy")).await;
        assert_eq!(p.info.unwrap().icy_name.as_deref(), Some("Test FM"));

        let p = probe(&c, &format!("{base}/empty-first")).await;
        assert!(p.ok, "{:?}", p.error);
        assert_eq!(p.title.as_deref(), Some("Daft Punk - One More Time"));
        let p = probe(&c, &format!("{base}/empty")).await;
        assert!(p.ok && p.title.is_none(), "{:?} {:?}", p.error, p.title);
        // Not asked for: the empty first block is the result.
        let p = icy::probe(&c, &format!("{base}/empty-first"), Duration::from_secs(5), 131_072, true, false).await;
        assert!(p.ok && p.title.is_none(), "{:?} {:?}", p.error, p.title);

        let p = probe(&c, &format!("{base}/plain")).await;
        assert!(p.ok && p.title.is_none());
        assert_eq!(p.info.unwrap().kind, "no-icy");

        let p = probe(&c, &format!("{base}/missing")).await;
        assert_eq!((p.ok, p.http_status, p.error.as_deref()), (false, Some(404), Some("http 404")));

        let p = probe(&c, &format!("{base}/loop")).await;
        assert_eq!(p.error.as_deref(), Some("redirect refused"));

        // The admin's probe: what was seen on the way.
        let (p, t) = icy::probe_traced(&c, &format!("{base}/r1"), Duration::from_secs(5), 131_072, true, true).await;
        assert!(p.ok, "{:?}", p.error);
        assert_eq!(t.hops.len(), 1, "{:?}", t.hops);
        assert!(t.url.ends_with("/icy"), "{}", t.url);
        assert!(t.headers.iter().any(|(k, v)| k == "icy-name" && v == "Test FM"), "{:?}", t.headers);
        assert_eq!(t.meta_blocks, vec!["StreamTitle='Daft Punk - One More Time';".to_string()]);
        let (_, t) = icy::probe_traced(&c, &format!("{base}/empty-first"), Duration::from_secs(5), 131_072, true, true).await;
        assert_eq!(t.meta_blocks.len(), 2, "{:?}", t.meta_blocks);
    }

    #[tokio::test]
    async fn refuses_private_addresses() {
        let base = server().await;
        let c = client(false);
        let p = probe(&c, &format!("{base}/icy")).await;
        assert_eq!(p.error.as_deref(), Some("address not allowed"));
        // Also when only the client is asked, not through probe's own check.
        let err = c.get(Url::parse(&format!("{base}/icy")).unwrap(), &AtomicU64::new(0)).await.err();
        assert_eq!(err, Some(Error::NotAllowed));
        // A name that resolves to loopback.
        let err = c.get(Url::parse("http://localhost./").unwrap(), &AtomicU64::new(0)).await.err();
        assert_eq!(err, Some(Error::NotAllowed));
    }
}
