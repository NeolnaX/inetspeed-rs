use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use crate::config::VERSION;

pub fn user_agent() -> String {
    format!("inetspeed-rs/{VERSION}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedUrl {
    pub https: bool,
    pub host: String,
    pub port: u16,
    pub path_and_query: String,
}

impl ParsedUrl {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let s = raw.trim();
        let (https, rest) = if let Some(r) = s.strip_prefix("https://") {
            (true, r)
        } else if let Some(r) = s.strip_prefix("http://") {
            (false, r)
        } else {
            return Err(format!("URL must start with http:// or https://: '{raw}'"));
        };

        let (authority, path_and_query) = match rest.find('/') {
            Some(i) => (&rest[..i], rest[i..].to_string()),
            None => (rest, "/".to_string()),
        };
        if authority.is_empty() {
            return Err(format!("URL missing host: '{raw}'"));
        }

        let default_port = if https { 443 } else { 80 };
        let (host, port) = if authority.starts_with('[') {
            let close = authority
                .find(']')
                .ok_or_else(|| format!("unclosed IPv6 literal in URL: '{raw}'"))?;
            let h = authority[1..close].to_string();
            let tail = &authority[close + 1..];
            let p = if let Some(ps) = tail.strip_prefix(':') {
                ps.parse::<u16>()
                    .map_err(|_| format!("invalid port in URL: '{raw}'"))?
            } else if tail.is_empty() {
                default_port
            } else {
                return Err(format!("malformed IPv6 authority in URL: '{raw}'"));
            };
            (h, p)
        } else if let Some((h, ps)) = authority.rsplit_once(':') {
            let p = ps
                .parse::<u16>()
                .map_err(|_| format!("invalid port in URL: '{raw}'"))?;
            (h.to_string(), p)
        } else {
            (authority.to_string(), default_port)
        };

        if host.is_empty() {
            return Err(format!("empty host in URL: '{raw}'"));
        }
        Ok(Self {
            https,
            host,
            port,
            path_and_query,
        })
    }

    pub fn host_header(&self) -> String {
        let is_default = (self.https && self.port == 443) || (!self.https && self.port == 80);
        let h = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        if is_default {
            h
        } else {
            format!("{h}:{}", self.port)
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct BindOptions {
    pub iface: Option<String>,
    pub bind_ip: Option<IpAddr>,
}

pub fn build_tls_config() -> Result<Arc<ClientConfig>, String> {
    let root_store = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    // `ring` avoids aws-lc's cmake/bindgen cross-compile requirements on OpenWrt targets.
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol init failed: {e}"))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
    // Explicitly negotiate HTTP/1.1 so each worker thread maintains its own independent TCP socket.
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

pub enum HttpStream {
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    Plain(TcpStream),
}

impl HttpStream {
    pub fn connect(
        target_ip: IpAddr,
        port: u16,
        sni_host: &str,
        https: bool,
        tls_cfg: &Arc<ClientConfig>,
        bind: &BindOptions,
        connect_timeout: Duration,
        io_timeout: Duration,
    ) -> Result<Self, String> {
        let domain = match target_ip {
            IpAddr::V4(_) => Domain::IPV4,
            IpAddr::V6(_) => Domain::IPV6,
        };
        let sock = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))
            .map_err(|e| format!("socket create failed: {e}"))?;
        let _ = sock.set_nodelay(true);

        if let Some(ref dev) = bind.iface {
            bind_socket_to_device(&sock, dev)?;
        }
        if let Some(local_ip) = bind.bind_ip {
            if local_ip.is_ipv4() == target_ip.is_ipv4() {
                let local_addr = SocketAddr::new(local_ip, 0);
                sock.bind(&SockAddr::from(local_addr))
                    .map_err(|e| format!("bind local IP {local_ip} failed: {e}"))?;
            }
        }

        let remote = SocketAddr::new(target_ip, port);
        sock.connect_timeout(&SockAddr::from(remote), connect_timeout)
            .map_err(|e| format!("TCP connect {remote} failed: {e}"))?;

        let tcp: TcpStream = sock.into();
        let _ = tcp.set_read_timeout(Some(io_timeout));
        let _ = tcp.set_write_timeout(Some(io_timeout));

        if https {
            let server_name = ServerName::try_from(sni_host.to_string())
                .map_err(|e| format!("invalid TLS server name '{sni_host}': {e}"))?;
            let conn = ClientConnection::new(Arc::clone(tls_cfg), server_name)
                .map_err(|e| format!("TLS client init failed: {e}"))?;
            let mut tls = StreamOwned::new(conn, tcp);
            // Complete TLS handshake immediately so connect errors surface before timing starts.
            while tls.conn.is_handshaking() {
                tls.conn
                    .complete_io(&mut tls.sock)
                    .map_err(|e| format!("TLS handshake with {sni_host} ({target_ip}) failed: {e}"))?;
            }
            Ok(HttpStream::Tls(Box::new(tls)))
        } else {
            Ok(HttpStream::Plain(tcp))
        }
    }

    pub fn set_io_timeout(&self, timeout: Option<Duration>) {
        match self {
            HttpStream::Tls(s) => {
                let _ = s.sock.set_read_timeout(timeout);
                let _ = s.sock.set_write_timeout(timeout);
            }
            HttpStream::Plain(s) => {
                let _ = s.set_read_timeout(timeout);
                let _ = s.set_write_timeout(timeout);
            }
        }
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) {
        match self {
            HttpStream::Tls(s) => {
                let _ = s.sock.set_read_timeout(timeout);
            }
            HttpStream::Plain(s) => {
                let _ = s.set_read_timeout(timeout);
            }
        }
    }

    pub fn set_write_timeout(&self, timeout: Option<Duration>) {
        match self {
            HttpStream::Tls(s) => {
                let _ = s.sock.set_write_timeout(timeout);
            }
            HttpStream::Plain(s) => {
                let _ = s.set_write_timeout(timeout);
            }
        }
    }
}

impl Read for HttpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            HttpStream::Tls(s) => s.read(buf),
            HttpStream::Plain(s) => s.read(buf),
        }
    }
}

impl Write for HttpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            HttpStream::Tls(s) => s.write(buf),
            HttpStream::Plain(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            HttpStream::Tls(s) => s.flush(),
            HttpStream::Plain(s) => s.flush(),
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn bind_socket_to_device(sock: &Socket, dev: &str) -> Result<(), String> {
    sock.bind_device(Some(dev.as_bytes()))
        .map_err(|e| format!("SO_BINDTODEVICE '{dev}' failed (requires root/CAP_NET_RAW): {e}"))
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn bind_socket_to_device(_sock: &Socket, dev: &str) -> Result<(), String> {
    Err(format!(
        "--iface '{dev}' (SO_BINDTODEVICE) is only supported on Linux/OpenWrt; use --bind <local-ip> on this OS"
    ))
}

#[derive(Debug)]
pub struct ResponseHead {
    pub status: u16,
    pub content_length: Option<u64>,
    pub chunked: bool,
    pub close_after: bool,
    pub leftover: Vec<u8>,
}

/// Reads HTTP/1.1 response headers and returns parsed metadata plus any body bytes already read.
pub fn read_response_head(stream: &mut HttpStream) -> io::Result<ResponseHead> {
    let mut buf = Vec::with_capacity(2048);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = stream.read(&mut tmp)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "EOF while reading HTTP response headers",
            ));
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_crlfcrlf(&buf) {
            break pos;
        }
        if buf.len() > 65_536 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP response headers exceeded 64 KiB",
            ));
        }
    };

    let header_str = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF8 HTTP headers"))?;
    let mut lines = header_str.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("malformed HTTP status line: '{status_line}'"),
            )
        })?;

    let mut content_length = None;
    let mut chunked = false;
    let mut close_after = false;

    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "content-length" => {
                    if let Ok(cl) = val.parse::<u64>() {
                        content_length = Some(cl);
                    }
                }
                "transfer-encoding" => {
                    if val.to_ascii_lowercase().contains("chunked") {
                        chunked = true;
                    }
                }
                "connection" => {
                    if val.to_ascii_lowercase().contains("close") {
                        close_after = true;
                    }
                }
                _ => {}
            }
        }
    }

    let leftover = buf[header_end + 4..].to_vec();
    Ok(ResponseHead {
        status,
        content_length,
        chunked,
        close_after,
        leftover,
    })
}

fn find_crlfcrlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Reads an entire small HTTP/1.1 response body (for JSON / DoH / latency probes) up to `max_bytes`.
pub fn read_small_body(
    stream: &mut HttpStream,
    head: &ResponseHead,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    if head.chunked {
        return read_chunked_body(stream, &head.leftover, max_bytes);
    }
    if let Some(cl) = head.content_length {
        let target = (cl as usize).min(max_bytes);
        let mut out = Vec::with_capacity(target);
        let take_left = head.leftover.len().min(target);
        out.extend_from_slice(&head.leftover[..take_left]);
        let mut remaining = (cl as usize).saturating_sub(head.leftover.len());
        let mut scratch = [0u8; 4096];
        while remaining > 0 {
            let to_read = remaining.min(scratch.len());
            let n = stream.read(&mut scratch[..to_read])?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF before Content-Length satisfied",
                ));
            }
            if out.len() < max_bytes {
                let keep = (max_bytes - out.len()).min(n);
                out.extend_from_slice(&scratch[..keep]);
            }
            remaining -= n;
        }
        return Ok(out);
    }

    // Read until EOF (connection: close)
    let mut out = Vec::new();
    let take_left = head.leftover.len().min(max_bytes);
    out.extend_from_slice(&head.leftover[..take_left]);
    let mut scratch = [0u8; 4096];
    loop {
        let n = stream.read(&mut scratch)?;
        if n == 0 {
            break;
        }
        if out.len() < max_bytes {
            let keep = (max_bytes - out.len()).min(n);
            out.extend_from_slice(&scratch[..keep]);
        }
    }
    Ok(out)
}

fn read_chunked_body(
    stream: &mut HttpStream,
    leftover: &[u8],
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
    let mut raw = leftover.to_vec();
    let mut cursor = 0usize;
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];

    loop {
        // Ensure we have the chunk size line ending with \r\n
        let line_end = loop {
            if let Some(rel) = raw[cursor..].windows(2).position(|w| w == b"\r\n") {
                break cursor + rel;
            }
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF in chunked size line",
                ));
            }
            raw.extend_from_slice(&tmp[..n]);
        };

        let size_line = std::str::from_utf8(&raw[cursor..line_end])
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid chunk size"))?;
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("bad chunk hex '{hex_part}'"),
            )
        })?;
        cursor = line_end + 2;

        if chunk_len == 0 {
            // Consume trailing CRLF (or trailers ending with CRLF)
            while !raw[cursor..].ends_with(b"\r\n") && raw.len().saturating_sub(cursor) < 2 {
                let n = stream.read(&mut tmp)?;
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&tmp[..n]);
            }
            break;
        }

        // Need chunk_len + 2 bytes (\r\n)
        let need = chunk_len + 2;
        while raw.len() - cursor < need {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF inside chunk payload",
                ));
            }
            raw.extend_from_slice(&tmp[..n]);
        }

        if out.len() < max_bytes {
            let keep = (max_bytes - out.len()).min(chunk_len);
            out.extend_from_slice(&raw[cursor..cursor + keep]);
        }
        cursor += need;

        // Compact consumed bytes so buffer never grows unbounded
        if cursor > 8192 {
            raw.drain(..cursor);
            cursor = 0;
        }
    }

    Ok(out)
}

/// Performs a single one-shot HTTP GET request and returns `(status, body, elapsed_ms)`.
pub fn http_get_once(
    target_ip: IpAddr,
    url: &ParsedUrl,
    extra_headers: &str,
    tls_cfg: &Arc<ClientConfig>,
    bind: &BindOptions,
    timeout: Duration,
    max_body: usize,
) -> Result<(u16, Vec<u8>, f64), String> {
    let start = Instant::now();
    let mut stream = HttpStream::connect(
        target_ip,
        url.port,
        &url.host,
        url.https,
        tls_cfg,
        bind,
        timeout,
        timeout,
    )?;
    let req = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: {}\r\nAccept: */*\r\n{}Connection: close\r\n\r\n",
        url.path_and_query,
        url.host_header(),
        user_agent(),
        extra_headers
    );
    stream
        .write_all(req.as_bytes())
        .map_err(|e| format!("HTTP GET write failed: {e}"))?;
    let head = read_response_head(&mut stream)
        .map_err(|e| format!("HTTP GET header read failed: {e}"))?;
    let body = read_small_body(&mut stream, &head, max_body)
        .map_err(|e| format!("HTTP GET body read failed: {e}"))?;
    let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    Ok((head.status, body, elapsed_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_http_https_and_ipv6_urls() {
        let u = ParsedUrl::parse("https://mensura.cdn-apple.com/api/v1/gm/large").unwrap();
        assert!(u.https);
        assert_eq!(u.host, "mensura.cdn-apple.com");
        assert_eq!(u.port, 443);
        assert_eq!(u.path_and_query, "/api/v1/gm/large");
        assert_eq!(u.host_header(), "mensura.cdn-apple.com");

        let u2 = ParsedUrl::parse("http://127.0.0.1:8080/test?x=1").unwrap();
        assert!(!u2.https);
        assert_eq!(u2.host, "127.0.0.1");
        assert_eq!(u2.port, 8080);
        assert_eq!(u2.path_and_query, "/test?x=1");
        assert_eq!(u2.host_header(), "127.0.0.1:8080");

        let u3 = ParsedUrl::parse("https://[2403:300:a0a:f000::139]:8443/small").unwrap();
        assert_eq!(u3.host, "2403:300:a0a:f000::139");
        assert_eq!(u3.port, 8443);
        assert_eq!(u3.host_header(), "[2403:300:a0a:f000::139]:8443");
    }
}
