//! HTTPS/HTTP client with rustls + Mozilla roots, POST, Range, redirects, and keep-alive reuse.
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

const MAX_BODY: usize = 16 << 20;
const MAX_REDIRECTS: usize = 6;

pub const WEB_UA: &str = "Mozilla/5.0 (Linux; Android 14; Moto G Play) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Mobile Safari/537.36";

pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn tls_config() -> Arc<rustls::ClientConfig> {
    static CONFIG: OnceLock<Arc<rustls::ClientConfig>> = OnceLock::new();
    CONFIG
        .get_or_init(|| {
            let roots = rustls::RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            };
            let c = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::ring::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .expect("TLS versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
            Arc::new(c)
        })
        .clone()
}

pub fn parse_url(url: &str) -> io::Result<(bool, String, u16, String)> {
    let (https, rest) = if let Some(r) = url.strip_prefix("https://") {
        (true, r)
    } else if let Some(r) = url.strip_prefix("http://") {
        (false, r)
    } else {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid URL"));
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let default_port = if https { 443 } else { 80 };
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) => (
            h.to_string(),
            p.parse::<u16>()
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad port"))?,
        ),
        None => (authority.to_string(), default_port),
    };
    Ok((https, host, port, path.to_string()))
}

pub fn resolve_url(base: &str, rel: &str) -> String {
    let rel = rel.trim();
    if rel.starts_with("https://") || rel.starts_with("http://") {
        return rel.to_string();
    }
    let Ok((https, host, port, base_path)) = parse_url(base) else {
        return rel.to_string();
    };
    let scheme = if https { "https" } else { "http" };
    let default_port = if https { 443 } else { 80 };
    let origin = if port == default_port {
        format!("{scheme}://{host}")
    } else {
        format!("{scheme}://{host}:{port}")
    };
    if rel.starts_with("//") {
        return format!("{scheme}:{rel}");
    }
    if rel.starts_with('/') {
        return format!("{origin}{rel}");
    }
    let path_only = base_path.split('?').next().unwrap_or("/");
    let dir = match path_only.rfind('/') {
        Some(i) => &path_only[..=i],
        None => "/",
    };
    format!("{origin}{dir}{rel}")
}

pub fn get(url: &str, headers: &[(&str, &str)]) -> io::Result<Response> {
    request("GET", url, headers, None, 20)
}

pub fn post_json(url: &str, headers: &[(&str, &str)], body: &[u8]) -> io::Result<Response> {
    request("POST", url, headers, Some(body), 20)
}

fn request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_secs: u64,
) -> io::Result<Response> {
    let mut current = url.to_string();
    let mut cur_method = method;
    let mut cur_body = body;
    for _ in 0..=MAX_REDIRECTS {
        let resp = exchange_once(cur_method, &current, headers, cur_body, timeout_secs)?;
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            if let Some(loc) = resp.header("location") {
                current = resolve_url(&current, loc);
                if resp.status == 303 {
                    cur_method = "GET";
                    cur_body = None;
                }
                continue;
            }
        }
        return Ok(resp);
    }
    Err(io::Error::other("too many redirects"))
}

fn build_http_req(
    method: &str,
    host: &str,
    port: u16,
    https: bool,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    keep_alive: bool,
) -> Vec<u8> {
    let host_hdr = if (https && port == 443) || (!https && port == 80) {
        host.to_string()
    } else {
        format!("{host}:{port}")
    };
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_hdr}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: {conn}\r\n"
    );
    let mut has_ua = false;
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("user-agent") {
            has_ua = true;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if !has_ua {
        req.push_str(&format!("User-Agent: {WEB_UA}\r\n"));
    }
    if let Some(b) = body {
        req.push_str(&format!("Content-Length: {}\r\n", b.len()));
    }
    req.push_str("\r\n");
    let mut bytes = req.into_bytes();
    if let Some(b) = body {
        bytes.extend_from_slice(b);
    }
    bytes
}

fn exchange_once(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout_secs: u64,
) -> io::Result<Response> {
    let (https, host, port, path) = parse_url(url)?;
    let sock = TcpStream::connect((host.as_str(), port))?;
    let _ = sock.set_read_timeout(Some(Duration::from_secs(timeout_secs)));
    let _ = sock.set_write_timeout(Some(Duration::from_secs(timeout_secs)));
    let _ = sock.set_nodelay(true);
    let req_bytes = build_http_req(method, &host, port, https, &path, headers, body, false);

    if https {
        let name = rustls::pki_types::ServerName::try_from(host)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        let conn = rustls::ClientConnection::new(tls_config(), name).map_err(io::Error::other)?;
        let mut tls = rustls::StreamOwned::new(conn, sock);
        tls.write_all(&req_bytes)?;
        tls.flush()?;
        let (resp, _) = read_response(&mut BufReader::with_capacity(32 << 10, tls))?;
        Ok(resp)
    } else {
        let mut s = sock;
        s.write_all(&req_bytes)?;
        s.flush()?;
        let (resp, _) = read_response(&mut BufReader::with_capacity(32 << 10, s))?;
        Ok(resp)
    }
}

fn read_response<R: Read>(r: &mut BufReader<R>) -> io::Result<(Response, bool)> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty response"));
    }
    let status = line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| io::Error::other(format!("bad status: {line:?}")))?;

    let mut headers = Vec::new();
    loop {
        line.clear();
        if r.read_line(&mut line)? == 0 {
            break;
        }
        let l = line.trim_end();
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let find = |name: &str| {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };
    let close = find("connection").is_some_and(|v| v.to_ascii_lowercase().contains("close"));

    let mut body = Vec::new();
    let reusable;
    if let Some(n) = find("content-length").and_then(|v| v.parse::<usize>().ok()) {
        if n > MAX_BODY {
            return Err(io::Error::other("response too large"));
        }
        body.resize(n, 0);
        r.read_exact(&mut body)?;
        reusable = !close;
    } else if find("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        loop {
            line.clear();
            r.read_line(&mut line)?;
            let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or("0"), 16)
                .map_err(io::Error::other)?;
            if size == 0 {
                loop {
                    line.clear();
                    if r.read_line(&mut line)? == 0 || line.trim_end().is_empty() {
                        break;
                    }
                }
                break;
            }
            if body.len() + size > MAX_BODY {
                return Err(io::Error::other("chunked response too large"));
            }
            let at = body.len();
            body.resize(at + size, 0);
            r.read_exact(&mut body[at..])?;
            line.clear();
            r.read_line(&mut line)?;
        }
        reusable = !close;
    } else {
        match r.read_to_end(&mut body) {
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !body.is_empty() => {}
            Err(e) => return Err(e),
        }
        reusable = false;
    }

    Ok((Response { status, headers, body }, reusable))
}

/// Single-socket persistent HTTPS keep-alive client for rapid DASH Range fetches.
/// Keeps at most ONE TCP socket open to respect VioletOS's 32-slot socket pool.
type TlsConn = BufReader<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>;

pub struct KeepAliveClient {
    host: String,
    port: u16,
    conn: Option<TlsConn>,
}

impl KeepAliveClient {
    pub fn new() -> Self {
        Self {
            host: String::new(),
            port: 0,
            conn: None,
        }
    }

    pub fn close(&mut self) {
        self.conn = None;
        self.host.clear();
        self.port = 0;
    }

    pub fn get_full(&mut self, url: &str, ua: &str) -> io::Result<Vec<u8>> {
        let headers = [("User-Agent", ua)];
        let mut current = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            let resp = self.get_once(&current, &headers)?;
            if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = resp.header("location") {
                    current = resolve_url(&current, loc);
                    continue;
                }
            }
            if resp.status == 200 || resp.status == 206 {
                return Ok(resp.body);
            }
            return Err(io::Error::other(format!("HTTP {}", resp.status)));
        }
        Err(io::Error::other("too many redirects"))
    }

    pub fn get_range_with_total(
        &mut self,
        url: &str,
        start: u64,
        end: u64,
        ua: &str,
    ) -> io::Result<(Vec<u8>, Option<u64>)> {
        let range = format!("bytes={start}-{end}");
        let headers = [("User-Agent", ua), ("Range", range.as_str())];
        let mut current = url.to_string();
        for _ in 0..=MAX_REDIRECTS {
            let resp = self.get_once(&current, &headers)?;
            if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
                if let Some(loc) = resp.header("location") {
                    current = resolve_url(&current, loc);
                    continue;
                }
            }
            if resp.status == 200 || resp.status == 206 {
                let total = resp
                    .header("content-range")
                    .and_then(|cr| cr.rsplit_once('/'))
                    .and_then(|(_, tot)| tot.trim().parse::<u64>().ok())
                    .or_else(|| {
                        if resp.status == 200 {
                            Some(resp.body.len() as u64)
                        } else {
                            None
                        }
                    });
                return Ok((resp.body, total));
            }
            return Err(io::Error::other(format!("HTTP {}", resp.status)));
        }
        Err(io::Error::other("too many redirects"))
    }

    fn get_once(&mut self, url: &str, headers: &[(&str, &str)]) -> io::Result<Response> {
        let (https, host, port, path) = parse_url(url)?;
        if !https {
            return exchange_once("GET", url, headers, None, 20);
        }
        let req_bytes = build_http_req("GET", &host, port, true, &path, headers, None, true);
        for attempt in 0..2 {
            let fresh = if attempt == 0 && self.host == host && self.port == port && self.conn.is_some() {
                false
            } else {
                self.close();
                let sock = TcpStream::connect((host.as_str(), port))?;
                let _ = sock.set_read_timeout(Some(Duration::from_secs(20)));
                let _ = sock.set_write_timeout(Some(Duration::from_secs(20)));
                let _ = sock.set_nodelay(true);
                let name = rustls::pki_types::ServerName::try_from(host.clone())
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
                let tls = rustls::ClientConnection::new(tls_config(), name).map_err(io::Error::other)?;
                self.conn = Some(BufReader::with_capacity(
                    64 << 10,
                    rustls::StreamOwned::new(tls, sock),
                ));
                self.host = host.clone();
                self.port = port;
                true
            };

            let res = {
                let c = self.conn.as_mut().unwrap();
                c.get_mut()
                    .write_all(&req_bytes)
                    .and_then(|_| c.get_mut().flush())
                    .and_then(|_| read_response(c))
            };
            match res {
                Ok((resp, reusable)) => {
                    if !reusable {
                        self.close();
                    }
                    return Ok(resp);
                }
                Err(e) => {
                    self.close();
                    if fresh {
                        return Err(e);
                    }
                }
            }
        }
        Err(io::Error::other("keep-alive failed"))
    }
}
