//! Phone Drop's web server: the page a phone's browser opens from the QR code, and the few requests it makes. Plain `std` (one
//! thread for the listener, one per connection), no dependency, and nothing in here ever connects anywhere: it only answers.
//!
//! WHO GETS IN. A session is started by the user and lives until it is stopped or nobody asked anything for [`IDLE_LIMIT`].
//! Every request must carry the session's secret (128 random bits, in the path) and come from this network: a peer outside the
//! private, link-local and loopback ranges is cut off before a byte is read. The `Host` must be an IP address (a DNS name is how a
//! web page elsewhere would reach this server through the phone, "DNS rebinding"), a write must come from this page's own origin,
//! and the page sends no referrer, so the secret is never handed to another site.
//!
//! WHAT IT CAN DO. Only what the user put here: download the files the user shared (by number, never by path), upload files into
//! the one folder the session was started for, and pass text both ways. An uploaded name is cleaned to a plain file name, nothing
//! is ever overwritten, and every received file is marked as coming from another computer (Zone.Identifier, as a browser marks a
//! download), so Windows SmartScreen and Office's Protected View treat it as they treat a download.
//!
//! THE LIMIT OF PLAIN HTTP. The page is plain HTTP on the local network (a phone shows a page with a certificate it does not know
//! as an error, and an app on the phone is what this avoids). Someone who can watch the Wi-Fi's traffic can read what goes over it;
//! the Settings note says so. On a home network that is the router's owner.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// A session nobody used for this long ends by itself.
pub const IDLE_LIMIT: Duration = Duration::from_secs(30 * 60);
const MAX_HEAD: usize = 16 * 1024;
const MAX_TEXT: usize = 1024 * 1024;
const MAX_UPLOAD: u64 = 64 * 1024 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 16;
const IO_TIMEOUT: Duration = Duration::from_secs(60);

const PAGE: &str = include_str!("page.html");
const SCRIPT: &str = include_str!("page.js");
const STYLE: &str = include_str!("page.css");

/// What the server tells the app, from its own threads.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    /// A file arrived and was saved as `path`.
    Received { path: PathBuf, bytes: u64 },
    /// The phone sent this text.
    Text(String),
    /// A device opened the page for the first time in this session.
    Visitor(IpAddr),
    /// The session ended because nobody used it for [`IDLE_LIMIT`].
    Idle,
}

#[derive(Clone)]
struct SharedFile {
    path: PathBuf,
    name: String,
    size: u64,
}

struct State {
    files: Vec<SharedFile>,
    /// The text the PC offers the phone, numbered so the page knows when it changed.
    pc_text: Option<(u64, String)>,
    last_used: Instant,
    visitors: HashSet<IpAddr>,
}

struct Ctx {
    token: String,
    inbox: PathBuf,
    pc_name: String,
    state: Mutex<State>,
    stop: AtomicBool,
    active: AtomicUsize,
    on_event: Box<dyn Fn(Event) + Send + Sync>,
}

pub struct Server {
    pub port: u16,
    ctx: Arc<Ctx>,
}

impl Server {
    /// Starts listening on every interface on a free port (`local_only`: 127.0.0.1, for tests). `token` must be secret and random.
    pub fn start(token: String, inbox: PathBuf, pc_name: String, local_only: bool, on_event: impl Fn(Event) + Send + Sync + 'static) -> io::Result<Server> {
        let listener = TcpListener::bind(if local_only { "127.0.0.1:0" } else { "0.0.0.0:0" })?;
        listener.set_nonblocking(true)?;
        let port = listener.local_addr()?.port();
        let ctx = Arc::new(Ctx {
            token,
            inbox,
            pc_name,
            state: Mutex::new(State { files: Vec::new(), pc_text: None, last_used: Instant::now(), visitors: HashSet::new() }),
            stop: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            on_event: Box::new(on_event),
        });
        let c = ctx.clone();
        std::thread::Builder::new().name("phone-drop".into()).spawn(move || accept_loop(listener, c))?;
        Ok(Server { port, ctx })
    }

    /// Adds files the phone may download (folders and anything that is not a readable file are left out). Returns how many were added.
    pub fn share(&self, paths: &[PathBuf]) -> usize {
        let mut added = 0;
        let mut st = lock(&self.ctx.state);
        for p in paths {
            let Ok(meta) = fs::metadata(p) else { continue };
            if !meta.is_file() || st.files.iter().any(|f| &f.path == p) {
                continue;
            }
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "file".into());
            st.files.push(SharedFile { path: p.clone(), name, size: meta.len() });
            added += 1;
        }
        added
    }

    pub fn shared_names(&self) -> Vec<String> {
        lock(&self.ctx.state).files.iter().map(|f| f.name.clone()).collect()
    }

    /// The text the phone's page shows with a Copy button.
    pub fn offer_text(&self, text: String) {
        let mut st = lock(&self.ctx.state);
        let next = st.pc_text.as_ref().map_or(1, |(n, _)| n + 1);
        st.pc_text = Some((next, text));
    }

    pub fn visitors(&self) -> usize {
        lock(&self.ctx.state).visitors.len()
    }

    pub fn stop(&self) {
        self.ctx.stop.store(true, Ordering::Release);
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn accept_loop(listener: TcpListener, ctx: Arc<Ctx>) {
    loop {
        if ctx.stop.load(Ordering::Acquire) {
            return;
        }
        if lock(&ctx.state).last_used.elapsed() > IDLE_LIMIT {
            ctx.stop.store(true, Ordering::Release);
            (ctx.on_event)(Event::Idle);
            return;
        }
        match listener.accept() {
            Ok((stream, peer)) => {
                if !allowed_peer(peer.ip()) {
                    continue;
                }
                if ctx.active.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                    ctx.active.fetch_sub(1, Ordering::AcqRel);
                    continue;
                }
                let c = ctx.clone();
                let spawned = std::thread::Builder::new().name("phone-drop-conn".into()).spawn(move || {
                    if let Err(e) = handle(stream, peer, &c) {
                        log::debug!("phone drop: {e}");
                    }
                    c.active.fetch_sub(1, Ordering::AcqRel);
                });
                if spawned.is_err() {
                    ctx.active.fetch_sub(1, Ordering::AcqRel);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(Duration::from_millis(80)),
            Err(e) => {
                log::warn!("phone drop: accept: {e}");
                std::thread::sleep(Duration::from_millis(250));
            }
        }
    }
}

/// Loopback, the private ranges, link-local and IPv6 unique-local: the devices of this network. Anything else never gets an answer.
pub fn allowed_peer(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return allowed_peer(IpAddr::V4(v4));
            }
            let first = v6.segments()[0];
            v6.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
        }
    }
}

struct Request {
    method: String,
    path: String,
    query: String,
    headers: Vec<(String, String)>,
    /// Body bytes that came in with the head.
    early: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

fn read_head(stream: &mut TcpStream) -> io::Result<Option<Request>> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    let end = loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Ok(None);
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).into_owned();
    let early = buf[end + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let method = first.next().unwrap_or("").to_string();
    let target = first.next().unwrap_or("").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    Ok(Some(Request { method, path, query, headers, early }))
}

/// Compares without stopping at the first difference, so the time an answer takes says nothing about the secret.
fn same_secret(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// The `Host` header's host part, when it is an IP address.
fn ip_host(host: &str) -> Option<IpAddr> {
    let h = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next()?
    } else {
        host.rsplit_once(':').map_or(host, |(h, port)| if port.bytes().all(|b| b.is_ascii_digit()) { h } else { host })
    };
    h.parse().ok()
}

fn handle(mut stream: TcpStream, peer: SocketAddr, ctx: &Ctx) -> io::Result<()> {
    // (on Windows an accepted socket takes the listener's non-blocking mode)
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let Some(req) = read_head(&mut stream)? else { return Ok(()) };
    let Some(host) = req.header("host").map(str::to_string) else { return status(&mut stream, 400, "Bad request") };
    if ip_host(&host).is_none() {
        return status(&mut stream, 421, "Misdirected request");
    }
    // /<token>[/rest]
    let after = req.path.strip_prefix('/').unwrap_or("");
    let (given, rest) = match after.split_once('/') {
        Some((t, r)) => (t, Some(r)),
        None => (after, None),
    };
    if !same_secret(given, &ctx.token) {
        return status(&mut stream, 404, "Not found");
    }
    if req.method != "GET" {
        // a write must come from the page itself
        let own = format!("http://{host}");
        if req.header("origin").is_some_and(|o| o != own) {
            return status(&mut stream, 403, "Forbidden");
        }
    }
    let first_visit = {
        let mut st = lock(&ctx.state);
        st.last_used = Instant::now();
        st.visitors.insert(peer.ip())
    };
    if first_visit {
        (ctx.on_event)(Event::Visitor(peer.ip()));
    }
    let Some(rest) = rest else {
        if req.method != "GET" {
            return status(&mut stream, 404, "Not found");
        }
        // the page's links are relative: it needs the trailing slash
        let location = format!("/{}/", ctx.token);
        return write_head(&mut stream, 308, "Permanent redirect", "text/plain", 0, &[("Location", &location)]);
    };
    match (req.method.as_str(), rest) {
        ("GET", "" | "index.html") => send(&mut stream, "text/html; charset=utf-8", PAGE.as_bytes()),
        ("GET", "app.js") => send(&mut stream, "text/javascript; charset=utf-8", SCRIPT.as_bytes()),
        ("GET", "app.css") => send(&mut stream, "text/css; charset=utf-8", STYLE.as_bytes()),
        ("GET", "state") => {
            let body = state_json(ctx);
            send(&mut stream, "application/json", body.as_bytes())
        }
        ("GET", r) if r.starts_with("file/") => download(&mut stream, ctx, &r[5..]),
        ("PUT", "upload") => upload(&mut stream, ctx, &req),
        ("POST", "text") => text(&mut stream, ctx, &req),
        _ => status(&mut stream, 404, "Not found"),
    }
}

fn state_json(ctx: &Ctx) -> String {
    let st = lock(&ctx.state);
    let files: Vec<serde_json::Value> =
        st.files.iter().enumerate().map(|(i, f)| serde_json::json!({ "id": i, "name": f.name, "size": f.size })).collect();
    let text = st.pc_text.as_ref().map(|(n, t)| serde_json::json!({ "id": n, "value": t }));
    let folder = ctx.inbox.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| ctx.inbox.to_string_lossy().into_owned());
    serde_json::json!({ "pc": ctx.pc_name, "folder": folder, "files": files, "text": text }).to_string()
}

fn download(stream: &mut TcpStream, ctx: &Ctx, id: &str) -> io::Result<()> {
    let file = id.parse::<usize>().ok().and_then(|i| lock(&ctx.state).files.get(i).cloned());
    let Some(f) = file else { return status(stream, 404, "Not found") };
    let Ok(mut src) = File::open(&f.path) else { return status(stream, 410, "Gone") };
    let len = src.metadata().map(|m| m.len()).unwrap_or(f.size);
    let disposition = content_disposition(&f.name);
    write_head(stream, 200, "OK", "application/octet-stream", len, &[("Content-Disposition", &disposition)])?;
    io::copy(&mut (&mut src).take(len), stream)?;
    lock(&ctx.state).last_used = Instant::now();
    Ok(())
}

/// `attachment` with an ASCII fallback name and the real one in RFC 5987 form.
fn content_disposition(name: &str) -> String {
    let ascii: String = name.chars().map(|c| if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' { c } else { '_' }).collect();
    let encoded: String = name
        .bytes()
        .map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") })
        .collect();
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{encoded}")
}

fn content_length(req: &Request) -> Option<u64> {
    if req.header("transfer-encoding").is_some() {
        return None;
    }
    req.header("content-length")?.parse().ok()
}

fn upload(stream: &mut TcpStream, ctx: &Ctx, req: &Request) -> io::Result<()> {
    let Some(len) = content_length(req) else { return status(stream, 411, "Length required") };
    if len > MAX_UPLOAD {
        return status(stream, 413, "Too large");
    }
    let raw = query_value(&req.query, "name").unwrap_or_default();
    let name = clean_name(&raw);
    let secret = crate::phone_drop::random_hex(6).unwrap_or_else(|| "part".into());
    let part = ctx.inbox.join(format!("{name}.{secret}.rfpart"));
    let mut out = match OpenOptions::new().write(true).create_new(true).open(&part) {
        Ok(f) => f,
        Err(e) => {
            log::warn!("phone drop: cannot write in the folder: {e}");
            return status(stream, 507, "Cannot save here");
        }
    };
    let result = (|| -> io::Result<u64> {
        let early = &req.early[..req.early.len().min(len as usize)];
        out.write_all(early)?;
        let rest = len - early.len() as u64;
        let copied = io::copy(&mut (&mut *stream).take(rest), &mut out)?;
        out.flush()?;
        Ok(early.len() as u64 + copied)
    })();
    drop(out);
    let got = match result {
        Ok(n) if n == len => n,
        _ => {
            let _ = fs::remove_file(&part);
            return status(stream, 400, "Incomplete");
        }
    };
    let Some(path) = place(&part, &ctx.inbox, &name) else {
        let _ = fs::remove_file(&part);
        return status(stream, 507, "Cannot save here");
    };
    mark_from_elsewhere(&path);
    lock(&ctx.state).last_used = Instant::now();
    (ctx.on_event)(Event::Received { path: path.clone(), bytes: got });
    let saved = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    send(stream, "application/json", serde_json::json!({ "name": saved }).to_string().as_bytes())
}

/// Renames the finished part to `name`, or "name (2).ext" and so on: an existing file is never replaced.
fn place(part: &Path, dir: &Path, name: &str) -> Option<PathBuf> {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((s, e)) if !s.is_empty() => (s.to_string(), format!(".{e}")),
        _ => (name.to_string(), String::new()),
    };
    for n in 1..1000 {
        let candidate = if n == 1 { dir.join(name) } else { dir.join(format!("{stem} ({n}){ext}")) };
        if candidate.exists() {
            continue;
        }
        // (a hard link fails when the name exists, so two uploads of the same name cannot take the same file)
        if fs::hard_link(part, &candidate).is_ok() {
            let _ = fs::remove_file(part);
            return Some(candidate);
        }
        if !candidate.exists() && fs::rename(part, &candidate).is_ok() {
            return Some(candidate);
        }
    }
    None
}

/// Marks the file as a download from another computer (the Internet zone), as browsers do; ignored where streams do not exist.
fn mark_from_elsewhere(path: &Path) {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":Zone.Identifier");
    let _ = fs::write(PathBuf::from(stream), "[ZoneTransfer]\r\nZoneId=3\r\n");
}

fn text(stream: &mut TcpStream, ctx: &Ctx, req: &Request) -> io::Result<()> {
    let Some(len) = content_length(req) else { return status(stream, 411, "Length required") };
    if len as usize > MAX_TEXT {
        return status(stream, 413, "Too large");
    }
    let mut body = req.early[..req.early.len().min(len as usize)].to_vec();
    let rest = len as usize - body.len();
    (&mut *stream).take(rest as u64).read_to_end(&mut body)?;
    if body.len() != len as usize {
        return status(stream, 400, "Incomplete");
    }
    let Ok(text) = String::from_utf8(body) else { return status(stream, 400, "Not text") };
    if !text.trim().is_empty() {
        (ctx.on_event)(Event::Text(text));
    }
    write_head(stream, 204, "No content", "text/plain", 0, &[])
}

/// A plain file name from what the phone sent: no folders, no characters Windows refuses, no device names, not too long.
pub fn clean_name(raw: &str) -> String {
    let last = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let mut name: String = last.chars().filter(|c| !c.is_control() && !"<>:\"|?*".contains(*c)).collect();
    name = name.trim().trim_end_matches(['.', ' ']).to_string();
    if name.chars().count() > 180 {
        let (stem, ext) = match name.rsplit_once('.') {
            Some((s, e)) if e.chars().count() <= 16 => (s.to_string(), format!(".{e}")),
            _ => (name.clone(), String::new()),
        };
        name = stem.chars().take(180 - ext.chars().count()).collect::<String>() + &ext;
    }
    if name.is_empty() || name.chars().all(|c| c == '.') {
        return "file".into();
    }
    let stem = name.split('.').next().unwrap_or("").trim().to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.len() == 4 && stem.as_bytes()[3].is_ascii_digit());
    if reserved { format!("_{name}") } else { name }
}

fn query_value(query: &str, key: &str) -> Option<String> {
    query.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == key).map(|(_, v)| percent_decode(v))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => match (hex(b[i + 1]), hex(b[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push(h << 4 | l);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex(c: u8) -> Option<u8> {
    (c as char).to_digit(16).map(|d| d as u8)
}

fn send(stream: &mut TcpStream, ctype: &str, body: &[u8]) -> io::Result<()> {
    write_head(stream, 200, "OK", ctype, body.len() as u64, &[])?;
    stream.write_all(body)
}

fn status(stream: &mut TcpStream, code: u16, reason: &str) -> io::Result<()> {
    write_head(stream, code, reason, "text/plain; charset=utf-8", reason.len() as u64, &[])?;
    stream.write_all(reason.as_bytes())
}

fn write_head(stream: &mut TcpStream, code: u16, reason: &str, ctype: &str, len: u64, extra: &[(&str, &str)]) -> io::Result<()> {
    let mut h = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ctype}\r\nContent-Length: {len}\r\nConnection: close\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nCross-Origin-Resource-Policy: same-origin\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; img-src 'self'; \
         base-uri 'none'; form-action 'none'; frame-ancestors 'none'\r\n"
    );
    for (k, v) in extra {
        h.push_str(&format!("{k}: {v}\r\n"));
    }
    h.push_str("\r\n");
    stream.write_all(h.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn server(inbox: &Path) -> (Server, mpsc::Receiver<Event>) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let s = Server::start("0123456789abcdef0123456789abcdef".into(), inbox.to_path_buf(), "PC".into(), true, move |e| {
            let _ = lock(&tx).send(e);
        })
        .unwrap();
        (s, rx)
    }

    /// One raw request; the whole answer as text (bodies here are small).
    fn ask(port: u16, raw: &[u8]) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(raw).unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).unwrap();
        String::from_utf8_lossy(&out).into_owned()
    }

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rf-phone-drop-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    const T: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn names_are_cleaned_to_a_plain_file_name() {
        assert_eq!(clean_name("../../Windows/evil.dll"), "evil.dll");
        assert_eq!(clean_name("..\\..\\a.txt"), "a.txt");
        assert_eq!(clean_name("con.txt"), "_con.txt");
        assert_eq!(clean_name("COM1"), "_COM1");
        assert_eq!(clean_name("COMMON.txt"), "COMMON.txt");
        assert_eq!(clean_name("a<b>:c\"|?*.jpg"), "abc.jpg");
        assert_eq!(clean_name("photo.jpg. . "), "photo.jpg");
        assert_eq!(clean_name(".."), "file");
        assert_eq!(clean_name(""), "file");
        assert_eq!(clean_name("x\u{0}y\u{1b}.png"), "xy.png");
        let long = "a".repeat(300) + ".heic";
        let cleaned = clean_name(&long);
        assert!(cleaned.ends_with(".heic") && cleaned.chars().count() == 180, "{cleaned}");
    }

    #[test]
    fn only_this_networks_devices_are_let_in() {
        for ok in ["127.0.0.1", "10.1.2.3", "172.16.0.9", "192.168.1.20", "169.254.3.4", "::1", "fe80::1", "fd12::3", "::ffff:192.168.0.2"] {
            assert!(allowed_peer(ok.parse().unwrap()), "{ok}");
        }
        for no in ["8.8.8.8", "172.32.0.1", "100.64.0.1", "2001:db8::1", "::ffff:1.1.1.1"] {
            assert!(!allowed_peer(no.parse().unwrap()), "{no}");
        }
    }

    #[test]
    fn the_host_must_be_an_address() {
        assert!(ip_host("192.168.1.2:8080").is_some());
        assert!(ip_host("[fe80::1]:8080").is_some());
        assert!(ip_host("evil.example:8080").is_none());
        assert!(ip_host("localhost").is_none());
    }

    #[test]
    fn percent_decoding_reads_utf8_and_leaves_broken_escapes() {
        assert_eq!(percent_decode("%C5%9Eehir%20foto.jpg"), "Şehir foto.jpg");
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("100%"), "100%");
    }

    #[test]
    fn without_the_secret_nothing_is_served() {
        let dir = temp("secret");
        let (s, _rx) = server(&dir);
        let r = ask(s.port, b"GET /state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 404"), "{r}");
        let r = ask(s.port, b"GET /0123456789abcdef0123456789abcdee/state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(r.starts_with("HTTP/1.1 404"), "{r}");
        let r = ask(s.port, format!("GET /{T}/state HTTP/1.1\r\nHost: rebind.example\r\n\r\n").as_bytes());
        assert!(r.starts_with("HTTP/1.1 421"), "{r}");
        let r = ask(s.port, format!("GET /{T}/state HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes());
        assert!(r.starts_with("HTTP/1.1 200") && r.contains("\"files\":[]"), "{r}");
        assert!(r.contains("Referrer-Policy: no-referrer") && r.contains("Content-Security-Policy"), "{r}");
    }

    #[test]
    fn an_upload_lands_in_the_folder_without_replacing_anything() {
        let dir = temp("upload");
        fs::write(dir.join("a.txt"), "old").unwrap();
        let (s, rx) = server(&dir);
        let body = "hello phone";
        let r = ask(
            s.port,
            format!("PUT /{T}/upload?name=..%2F..%2Fa.txt HTTP/1.1\r\nHost: 127.0.0.1:1\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes(),
        );
        assert!(r.starts_with("HTTP/1.1 200") && r.contains("a (2).txt"), "{r}");
        assert_eq!(fs::read_to_string(dir.join("a.txt")).unwrap(), "old");
        assert_eq!(fs::read_to_string(dir.join("a (2).txt")).unwrap(), body);
        let mut got = Vec::new();
        while let Ok(e) = rx.recv_timeout(Duration::from_secs(2)) {
            got.push(e);
            if matches!(got.last(), Some(Event::Received { .. })) {
                break;
            }
        }
        assert!(got.contains(&Event::Received { path: dir.join("a (2).txt"), bytes: body.len() as u64 }), "{got:?}");
        assert!(fs::read_dir(&dir).unwrap().all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".rfpart")));
    }

    #[test]
    fn a_write_from_another_site_is_refused() {
        let dir = temp("origin");
        let (s, _rx) = server(&dir);
        let r = ask(s.port, format!("POST /{T}/text HTTP/1.1\r\nHost: 127.0.0.1:5\r\nOrigin: http://evil.example\r\nContent-Length: 2\r\n\r\nhi").as_bytes());
        assert!(r.starts_with("HTTP/1.1 403"), "{r}");
        let r = ask(s.port, format!("POST /{T}/text HTTP/1.1\r\nHost: 127.0.0.1:5\r\nOrigin: http://127.0.0.1:5\r\nContent-Length: 2\r\n\r\nhi").as_bytes());
        assert!(r.starts_with("HTTP/1.1 204"), "{r}");
    }

    #[test]
    fn only_shared_files_can_be_downloaded() {
        let dir = temp("download");
        let f = dir.join("report é.pdf");
        fs::write(&f, b"%PDF-1").unwrap();
        let (s, _rx) = server(&dir);
        assert_eq!(s.share(&[f.clone(), dir.clone()]), 1);
        let r = ask(s.port, format!("GET /{T}/file/0 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes());
        assert!(r.starts_with("HTTP/1.1 200") && r.ends_with("%PDF-1") && r.contains("filename*=UTF-8''report%20%C3%A9.pdf"), "{r}");
        let r = ask(s.port, format!("GET /{T}/file/1 HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes());
        assert!(r.starts_with("HTTP/1.1 404"), "{r}");
        let r = ask(s.port, format!("GET /{T}/file/..%2F..%2Fx HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").as_bytes());
        assert!(r.starts_with("HTTP/1.1 404"), "{r}");
    }
}
