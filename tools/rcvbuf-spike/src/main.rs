//! Spike for issue #4. Checks the same stations the way the service does
//! (GET with `Icy-MetaData: 1`, read up to the first metadata block, close),
//! once per receive buffer size, and compares what was received:
//!
//! - `app`: bytes the check read (headers and body), what the service counts as `streams`.
//! - `tcp`: bytes the kernel received on the connection (`TCP_INFO`), read just before closing.
//! - `iface`: the container's interface counter for the whole batch, which also catches
//!   data that arrives after the close, packet headers, DNS and timed-out checks.
//!
//! Usage: rcvbuf-spike stations.json [rounds] [sizes] [concurrency]
//!   stations.json: a Radio Browser station list (stationuuid, name, url_resolved)
//!   sizes: comma separated SO_RCVBUF values in bytes; 0 = system default (autotuning)

use std::io;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::Semaphore;
use url::Url;

#[derive(Deserialize)]
struct Station {
    url_resolved: String,
}

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

#[derive(Default, Clone)]
struct Res {
    ok: bool,
    title: bool,
    kind: &'static str,
    app: u64,
    tcp: u64,
    ms: u64,
    err: Option<String>,
}

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_READ: usize = 131_072;

/// Bytes the kernel received on this socket, or 0 when unknown.
fn tcp_bytes_received(fd: i32) -> u64 {
    #[cfg(target_os = "linux")]
    unsafe {
        let mut info: libc::tcp_info = std::mem::zeroed();
        let mut len = std::mem::size_of::<libc::tcp_info>() as libc::socklen_t;
        if libc::getsockopt(fd, libc::IPPROTO_TCP, libc::TCP_INFO, &mut info as *mut _ as *mut libc::c_void, &mut len) == 0 {
            return info.tcpi_bytes_received;
        }
    }
    let _ = fd;
    0
}

/// SO_RCVBUF as the kernel reports it after setting `size` (Linux doubles it).
fn effective_rcvbuf(size: u32) -> io::Result<u32> {
    let s = TcpSocket::new_v4()?;
    if size > 0 {
        s.set_recv_buffer_size(size)?;
    }
    s.recv_buffer_size()
}

async fn connect(host: &str, port: u16, size: u32) -> io::Result<TcpStream> {
    let mut last = io::Error::other("no address");
    for addr in tokio::net::lookup_host((host, port)).await? {
        let s = if addr.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
        if size > 0 {
            // Before connect, so the window scale in the SYN reflects it.
            s.set_recv_buffer_size(size)?;
        }
        match tokio::time::timeout(Duration::from_secs(5), s.connect(addr)).await {
            Ok(Ok(c)) => return Ok(c),
            Ok(Err(e)) => last = e,
            Err(_) => last = io::Error::other("connect timeout"),
        }
    }
    Err(last)
}

fn find(h: &[u8], needle: &[u8]) -> Option<usize> {
    h.windows(needle.len()).position(|w| w == needle)
}

async fn probe(url: &str, size: u32, tls: Arc<rustls::ClientConfig>) -> Res {
    let start = Instant::now();
    let mut r = Res { kind: "?", ..Default::default() };
    let out = tokio::time::timeout(TIMEOUT, probe_inner(url, size, tls, &mut r)).await;
    match out {
        Ok(Ok(())) => r.ok = true,
        Ok(Err(e)) => r.err = Some(e),
        Err(_) => r.err = Some("timeout".into()),
    }
    r.ms = start.elapsed().as_millis() as u64;
    r
}

async fn probe_inner(url: &str, size: u32, tls: Arc<rustls::ClientConfig>, r: &mut Res) -> Result<(), String> {
    let mut url = Url::parse(url).map_err(|e| e.to_string())?;
    for _ in 0..5 {
        let host = url.host_str().ok_or("no host")?.to_string();
        let port = url.port_or_known_default().ok_or("no port")?;
        let tcp = connect(&host, port, size).await.map_err(|e| format!("connect: {e}"))?;
        let fd = tcp.as_raw_fd();
        let mut io: Box<dyn Io> = match url.scheme() {
            "http" => Box::new(tcp),
            "https" => {
                let name = rustls::pki_types::ServerName::try_from(host.clone()).map_err(|e| e.to_string())?;
                Box::new(tokio_rustls::TlsConnector::from(tls.clone()).connect(name, tcp).await.map_err(|e| format!("tls: {e}"))?)
            }
            s => return Err(format!("scheme {s}")),
        };
        let path = match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_string(),
        };
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nIcy-MetaData: 1\r\nUser-Agent: ViboplrRadioAPI-rcvbuf-spike/0.0 (+https://radio.viboplr.com)\r\nAccept: */*\r\nConnection: close\r\n\r\n"
        );
        io.write_all(req.as_bytes()).await.map_err(|e| format!("write: {e}"))?;

        let mut buf = Vec::with_capacity(32 * 1024);
        let mut chunk = vec![0u8; 16 * 1024];
        let head_end = loop {
            if let Some(i) = find(&buf, b"\r\n\r\n") {
                break i + 4;
            }
            if buf.len() > 16 * 1024 {
                return Err("headers too long".into());
            }
            let n = io.read(&mut chunk).await.map_err(|e| format!("read: {e}"))?;
            if n == 0 {
                return Err("closed in headers".into());
            }
            r.app += n as u64;
            buf.extend_from_slice(&chunk[..n]);
        };
        let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
        let mut lines = head.lines();
        let status: u16 = lines.next().and_then(|l| l.split_whitespace().nth(1)).and_then(|c| c.parse().ok()).ok_or("bad status line")?;
        let header = |name: &str| {
            head.lines().skip(1).find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.trim().eq_ignore_ascii_case(name).then(|| v.trim().to_string())
            })
        };
        if (300..400).contains(&status) {
            let loc = header("location").ok_or("redirect without location")?;
            r.tcp += tcp_bytes_received(fd);
            url = url.join(&loc).map_err(|e| e.to_string())?;
            continue;
        }
        if !(200..300).contains(&status) {
            r.tcp += tcp_bytes_received(fd);
            return Err(format!("http {status}"));
        }
        let ctype = header("content-type").unwrap_or_default().to_ascii_lowercase();
        if ctype.contains("mpegurl") || url.path().ends_with(".m3u8") {
            r.kind = "hls";
            r.tcp += tcp_bytes_received(fd);
            return Ok(());
        }
        if header("transfer-encoding").is_some_and(|v| v.eq_ignore_ascii_case("chunked")) {
            r.kind = "chunked";
            r.tcp += tcp_bytes_received(fd);
            return Ok(());
        }
        let Some(metaint) = header("icy-metaint").and_then(|v| v.parse::<usize>().ok()).filter(|m| *m > 0 && *m < MAX_READ) else {
            r.kind = "no-icy";
            r.tcp += tcp_bytes_received(fd);
            return Ok(());
        };
        r.kind = "icy";
        let mut body = buf[head_end..].to_vec();
        loop {
            if body.len() > metaint {
                let len = body[metaint] as usize * 16;
                if body.len() >= metaint + 1 + len {
                    r.title = len > 0;
                    r.tcp += tcp_bytes_received(fd);
                    return Ok(());
                }
            }
            if body.len() > MAX_READ {
                r.tcp += tcp_bytes_received(fd);
                return Err("metadata not found".into());
            }
            let n = io.read(&mut chunk).await.map_err(|e| format!("read: {e}"))?;
            if n == 0 {
                return Err("stream ended".into());
            }
            r.app += n as u64;
            body.extend_from_slice(&chunk[..n]);
        }
    }
    Err("too many redirects".into())
}

/// Bytes received on all interfaces but loopback.
fn iface_rx() -> u64 {
    std::fs::read_to_string("/proc/self/net/dev")
        .unwrap_or_default()
        .lines()
        .skip(2)
        .filter_map(|l| l.split_once(':'))
        .filter(|(n, _)| n.trim() != "lo")
        .filter_map(|(_, rest)| rest.split_whitespace().next()?.parse::<u64>().ok())
        .sum()
}

#[derive(Default)]
struct Agg {
    checks: u64,
    ok: u64,
    icy: u64,
    title: u64,
    timeouts: u64,
    app: u64,
    tcp: u64,
    iface: u64,
    ms: Vec<u64>,
    errors: std::collections::BTreeMap<String, u64>,
}

#[tokio::main]
async fn main() {
    #[allow(deprecated)] // as in the service: ring avoids aws-lc build deps
    let _ = rustls::crypto::ring::default_provider().install_default();
    let args: Vec<String> = std::env::args().collect();
    let stations: Vec<Station> = serde_json::from_str(&std::fs::read_to_string(&args[1]).expect("stations file")).expect("stations json");
    let rounds: usize = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(3);
    let sizes: Vec<u32> = args.get(3).map(|v| v.split(',').filter_map(|s| s.parse().ok()).collect()).unwrap_or(vec![0, 8192, 16384, 32768, 65536]);
    let conc: usize = args.get(4).and_then(|v| v.parse().ok()).unwrap_or(32);
    let urls: Vec<String> = stations.into_iter().map(|s| s.url_resolved).filter(|u| !u.is_empty()).collect();

    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    #[allow(deprecated)]
    let tls = Arc::new(rustls::ClientConfig::builder().with_root_certificates(roots).with_no_client_auth());

    println!("stations: {}, rounds: {rounds}, concurrency: {conc}", urls.len());
    println!("tcp_rmem: {}", std::fs::read_to_string("/proc/sys/net/ipv4/tcp_rmem").unwrap_or_default().trim());
    for &s in &sizes {
        println!("SO_RCVBUF {s} -> kernel reports {:?}", effective_rcvbuf(s).ok());
    }

    let mut agg: Vec<Agg> = sizes.iter().map(|_| Agg::default()).collect();
    for round in 0..rounds {
        // Rotate the order so no size always runs first or last.
        let mut order: Vec<usize> = (0..sizes.len()).collect();
        order.rotate_left(round % sizes.len());
        for i in order {
            let size = sizes[i];
            let sem = Arc::new(Semaphore::new(conc));
            let rx0 = iface_rx();
            let tasks: Vec<_> = urls
                .iter()
                .cloned()
                .map(|u| {
                    let (sem, tls) = (sem.clone(), tls.clone());
                    tokio::spawn(async move {
                        let _p = sem.acquire_owned().await.unwrap();
                        probe(&u, size, tls).await
                    })
                })
                .collect();
            let mut results = Vec::new();
            for t in tasks {
                results.push(t.await.unwrap());
            }
            // Let data in flight at close time arrive before reading the counter.
            tokio::time::sleep(Duration::from_secs(3)).await;
            let iface = iface_rx() - rx0;
            let a = &mut agg[i];
            for r in &results {
                a.checks += 1;
                a.ok += r.ok as u64;
                a.icy += (r.kind == "icy") as u64;
                a.title += r.title as u64;
                a.timeouts += (r.err.as_deref() == Some("timeout")) as u64;
                a.app += r.app;
                a.tcp += r.tcp;
                a.ms.push(r.ms);
                if let Some(e) = &r.err {
                    let key = e.split(':').next().unwrap_or(e).chars().take(30).collect::<String>();
                    *a.errors.entry(key).or_default() += 1;
                }
            }
            a.iface += iface;
            let n = results.len() as u64;
            println!(
                "round {round} size {size:>6}: ok {}/{n} titles {} app {:>6} B/check tcp {:>6} B/check iface {:>6} B/check",
                results.iter().filter(|r| r.ok).count(),
                results.iter().filter(|r| r.title).count(),
                results.iter().map(|r| r.app).sum::<u64>() / n,
                results.iter().map(|r| r.tcp).sum::<u64>() / n,
                iface / n,
            );
        }
    }

    println!("\n| SO_RCVBUF | checks | ok | icy | with title | timeouts | app B/check | tcp B/check | iface B/check | median ms | p90 ms |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for (i, a) in agg.iter_mut().enumerate() {
        a.ms.sort();
        let pct = |p: f64| a.ms.get(((a.ms.len() as f64 - 1.0) * p) as usize).copied().unwrap_or(0);
        let label = if sizes[i] == 0 { "default".to_string() } else { format!("{} KB", sizes[i] / 1024) };
        println!(
            "| {label} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            a.checks, a.ok, a.icy, a.title, a.timeouts, a.app / a.checks, a.tcp / a.checks, a.iface / a.checks, pct(0.5), pct(0.9)
        );
    }
    println!();
    for (i, a) in agg.iter().enumerate() {
        println!("errors at {}: {:?}", sizes[i], a.errors);
    }
}
