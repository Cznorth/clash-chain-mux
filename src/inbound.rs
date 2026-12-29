//! 入站服务端：每个代理一个本地端口，同时接受 HTTP 与 SOCKS5 客户端。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use crate::http1;
use crate::proxy::Proxy;
use crate::tunnel::{dial_chain, BoxStream};

pub const DIAL_TIMEOUT: Duration = Duration::from_secs(20);
const READ_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_HEAD: usize = 64 * 1024;
pub const DEFAULT_PROBE_URL: &str =
    "http://ip-api.com/json/?fields=status,message,query,country,regionName,city";

// --------------------------------------------------------------------------- //
// 每个端口的运行时状态
// --------------------------------------------------------------------------- //
#[derive(Default)]
pub struct Stats {
    pub up: AtomicU64,
    pub down: AtomicU64,
    pub conns: AtomicU64,
    pub fails: AtomicU64,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub enum ProbeState {
    #[default]
    Idle,
    Testing,
    Ok,
    Fail,
}

#[derive(Clone, Default, Debug)]
pub struct ProbeInfo {
    pub state: ProbeState,
    pub exit_ip: String,
    pub region: String,
    pub latency_ms: Option<u64>,
    pub message: String,
}

pub struct Entry {
    pub id: u64,
    pub proxy: Proxy,
    pub port: u16,
    pub name: String,
    pub stats: Stats,
    pub probe: Mutex<ProbeInfo>,
    pub running: AtomicBool,
    pub last_error: Mutex<String>,
}

impl Entry {
    pub fn new(id: u64, proxy: Proxy, port: u16, name: String) -> Arc<Self> {
        Arc::new(Self {
            id,
            proxy,
            port,
            name,
            stats: Stats::default(),
            probe: Mutex::new(ProbeInfo::default()),
            running: AtomicBool::new(false),
            last_error: Mutex::new(String::new()),
        })
    }

    /// 只记录错误，不动探针结果：单次连接失败（目标网站挂了）不应该
    /// 把已经测出的出口 IP 抹掉。
    pub fn set_error(&self, msg: impl Into<String>) {
        *self.last_error.lock().unwrap() = msg.into();
    }

    pub fn last_error(&self) -> String {
        self.last_error.lock().unwrap().clone()
    }

    pub fn probe_info(&self) -> ProbeInfo {
        self.probe.lock().unwrap().clone()
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }
}

// --------------------------------------------------------------------------- //
// 服务本体
// --------------------------------------------------------------------------- //
pub struct MuxService {
    pub entries: Vec<Arc<Entry>>,
    pub head: Option<Proxy>,
    pub listen_lan: bool,
    pub logs: Arc<Mutex<Vec<String>>>,
    handles: Mutex<Vec<JoinHandle<()>>>,
}

impl MuxService {
    pub fn new(
        entries: Vec<Arc<Entry>>,
        head: Option<Proxy>,
        listen_lan: bool,
        logs: Arc<Mutex<Vec<String>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            entries,
            head,
            listen_lan,
            logs,
            handles: Mutex::new(Vec::new()),
        })
    }

    pub fn log(&self, msg: impl Into<String>) {
        push_log(&self.logs, msg.into());
    }

    pub async fn start(self: Arc<Self>) {
        let bind_host = if self.listen_lan { "0.0.0.0" } else { "127.0.0.1" };
        for entry in &self.entries {
            let svc = Arc::clone(&self);
            let entry = Arc::clone(entry);
            let bind_host = bind_host.to_string();
            let handle = tokio::spawn(async move {
                match TcpListener::bind((bind_host.as_str(), entry.port)).await {
                    Ok(listener) => {
                        entry.running.store(true, Ordering::Relaxed);
                        svc.log(format!(
                            "#{} {} 监听 {}:{}  →  {}",
                            entry.id,
                            entry.name,
                            bind_host,
                            entry.port,
                            entry.proxy.display()
                        ));
                        loop {
                            match listener.accept().await {
                                Ok((stream, _peer)) => {
                                    let entry = Arc::clone(&entry);
                                    let head = svc.head.clone();
                                    tokio::spawn(async move {
                                        handle_client(stream, entry, head).await;
                                    });
                                }
                                Err(e) => {
                                    svc.log(format!("#{} accept 失败：{e}", entry.id));
                                    tokio::time::sleep(Duration::from_millis(200)).await;
                                }
                            }
                        }
                    }
                    Err(e) => {
                        entry.running.store(false, Ordering::Relaxed);
                        entry.set_error(format!("绑定 {bind_host}:{} 失败：{e}", entry.port));
                        svc.log(format!("#{} 绑定 {bind_host}:{} 失败：{e}", entry.id, entry.port));
                    }
                }
            });
            self.handles.lock().unwrap().push(handle);
        }
    }

    pub fn stop(&self) {
        let mut handles = self.handles.lock().unwrap();
        for handle in handles.drain(..) {
            handle.abort();
        }
        for entry in &self.entries {
            entry.running.store(false, Ordering::Relaxed);
        }
        self.log("已停止所有本地端口");
    }
}

pub fn push_log(logs: &Arc<Mutex<Vec<String>>>, msg: String) {
    let mut guard = logs.lock().unwrap();
    guard.push(format!("{}  {msg}", chrono_like_now()));
    let len = guard.len();
    if len > 500 {
        guard.drain(..len - 500);
    }
}

fn chrono_like_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let (h, m, s) = ((secs / 3600) % 24, (secs / 60) % 60, secs % 60);
    format!("{h:02}:{m:02}:{s:02}")
}

// --------------------------------------------------------------------------- //
// 连接分发
// --------------------------------------------------------------------------- //
async fn handle_client(mut stream: TcpStream, entry: Arc<Entry>, head: Option<Proxy>) {
    entry.stats.conns.fetch_add(1, Ordering::Relaxed);
    let mut first = [0u8; 1];
    match tokio::time::timeout(READ_TIMEOUT, stream.read_exact(&mut first)).await {
        Ok(Ok(_)) => {}
        _ => return,
    }
    if first[0] == 0x05 {
        serve_socks5(stream, entry, head).await;
    } else {
        serve_http(stream, first[0], entry, head).await;
    }
}

async fn read_exact_timeout(stream: &mut TcpStream, len: usize) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; len];
    match tokio::time::timeout(READ_TIMEOUT, stream.read_exact(&mut buf)).await {
        Ok(Ok(_)) => Ok(buf),
        Ok(Err(e)) => Err(e.to_string()),
        Err(_) => Err("读取超时".into()),
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// 读到 `\r\n\r\n` 为止，返回 (请求头, 多读出来的部分)。
async fn read_until_headers(
    stream: &mut TcpStream,
    buf: &mut Vec<u8>,
    limit: usize,
) -> Result<(Vec<u8>, Vec<u8>), String> {
    loop {
        if let Some(pos) = find_subslice(buf, b"\r\n\r\n") {
            let rest = buf[pos + 4..].to_vec();
            buf.truncate(pos + 4);
            return Ok((std::mem::take(buf), rest));
        }
        if buf.len() > limit {
            return Err("请求头过大".into());
        }
        let mut chunk = [0u8; 4096];
        match tokio::time::timeout(READ_TIMEOUT, stream.read(&mut chunk)).await {
            Ok(Ok(0)) => return Err("连接已关闭".into()),
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
            Ok(Err(e)) => return Err(e.to_string()),
            Err(_) => return Err("读取超时".into()),
        }
    }
}

// --------------------------------------------------------------------------- //
// HTTP 入站
// --------------------------------------------------------------------------- //
async fn serve_http(mut stream: TcpStream, first: u8, entry: Arc<Entry>, head: Option<Proxy>) {
    let mut buf = vec![first];
    let (header, rest) = match read_until_headers(&mut stream, &mut buf, MAX_HEAD).await {
        Ok(v) => v,
        Err(e) => {
            respond_error(&mut stream, 400, &e).await;
            return;
        }
    };
    let text = String::from_utf8_lossy(&header).to_string();
    let request_line = text.lines().next().unwrap_or("").to_string();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let target = parts.next().unwrap_or("").to_string();
    if target.is_empty() {
        respond_error(&mut stream, 400, "请求行不完整").await;
        return;
    }

    if method == "CONNECT" {
        let (host, port) = match split_authority(&target) {
            Ok(v) => v,
            Err(e) => {
                respond_error(&mut stream, 400, &e).await;
                return;
            }
        };
        match dial_chain(head.as_ref(), &entry.proxy, &host, port, DIAL_TIMEOUT).await {
            Ok(mut up) => {
                let _ = stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\nProxy-Agent: clash-chain-mux\r\n\r\n")
                    .await;
                if !rest.is_empty() {
                    let _ = up.write_all(&rest).await;
                }
                let _ = up.flush().await;
                pipe_both(stream, up, entry).await;
            }
            Err(e) => {
                entry.stats.fails.fetch_add(1, Ordering::Relaxed);
                entry.set_error(e.clone());
                respond_error(&mut stream, 502, &e).await;
            }
        }
        return;
    }

    // 普通 HTTP 请求（代理形式是绝对 URI）
    let (host, port, path) = match parse_absolute_url(&target) {
        Ok(v) => v,
        Err(e) => {
            respond_error(&mut stream, 400, &e).await;
            return;
        }
    };
    let mut up = match dial_chain(head.as_ref(), &entry.proxy, &host, port, DIAL_TIMEOUT).await {
        Ok(v) => v,
        Err(e) => {
            entry.stats.fails.fetch_add(1, Ordering::Relaxed);
            entry.set_error(e.clone());
            respond_error(&mut stream, 502, &e).await;
            return;
        }
    };

    let out = rebuild_request(&text, &host, port, &path);
    if up.write_all(out.as_bytes()).await.is_err() {
        respond_error(&mut stream, 502, "写入上游失败").await;
        return;
    }
    if let Err(e) = forward_request_body(&mut stream, &mut up, &text).await {
        respond_error(&mut stream, 400, &e).await;
        return;
    }
    let _ = up.flush().await;

    let mut rbuf = [0u8; 16 * 1024];
    loop {
        match tokio::time::timeout(READ_TIMEOUT, up.read(&mut rbuf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                entry.stats.down.fetch_add(n as u64, Ordering::Relaxed);
                if stream.write_all(&rbuf[..n]).await.is_err() {
                    break;
                }
            }
            _ => break,
        }
    }
    let _ = stream.shutdown().await;
}

fn split_authority(text: &str) -> Result<(String, u16), String> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix('[') {
        let end = rest.find(']').ok_or("IPv6 地址缺少 ]")?;
        let host = rest[..end].to_string();
        let port_text = rest[end + 1..].trim_start_matches(':');
        let port = port_text.parse::<u16>().map_err(|_| "端口不合法")?;
        return Ok((host, port));
    }
    match text.rsplit_once(':') {
        Some((host, port)) if !host.is_empty() => {
            let port = port.parse::<u16>().map_err(|_| "端口不合法")?;
            Ok((host.to_string(), port))
        }
        _ => Err(format!("目标不合法：{text}")),
    }
}

fn parse_absolute_url(url: &str) -> Result<(String, u16, String), String> {
    let (scheme, rest) = match url.split_once("://") {
        Some(v) => v,
        None => return Err("只支持代理形式的绝对 URI（http://host/...）".into()),
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return Err(format!("不支持的协议：{scheme}（HTTPS 请用 CONNECT）"));
    }
    let (authority, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    let authority = authority.rsplit_once('@').map(|(_, b)| b).unwrap_or(authority);
    let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let end = stripped.find(']').ok_or("IPv6 地址缺少 ]")?;
        let host = stripped[..end].to_string();
        let port_text = stripped[end + 1..].trim_start_matches(':');
        let port = if port_text.is_empty() {
            80
        } else {
            port_text.parse::<u16>().map_err(|_| "端口不合法")?
        };
        (host, port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse::<u16>().map_err(|_| "端口不合法")?),
            None => (authority.to_string(), 80),
        }
    };
    if host.is_empty() {
        return Err("缺少目标主机".into());
    }
    Ok((host, port, path.to_string()))
}

fn rebuild_request(header: &str, host: &str, port: u16, path: &str) -> String {
    let mut out = String::with_capacity(header.len() + 64);
    let mut lines = header.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let method = request_line.split_whitespace().next().unwrap_or("GET");
    out.push_str(&format!("{method} {path} HTTP/1.1\r\n"));
    let mut has_host = false;
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((name, _)) = line.split_once(':') {
            let lname = name.trim().to_ascii_lowercase();
            match lname.as_str() {
                "proxy-connection" | "proxy-authorization" | "connection" | "keep-alive" => continue,
                "host" => has_host = true,
                _ => {}
            }
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    if !has_host {
        if port == 80 {
            out.push_str(&format!("Host: {host}\r\n"));
        } else {
            out.push_str(&format!("Host: {host}:{port}\r\n"));
        }
    }
    out.push_str("Connection: close\r\n\r\n");
    out
}

fn header_of(header: &str, name: &str) -> Option<String> {
    for line in header.split("\r\n") {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case(name) {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

async fn forward_request_body(
    client: &mut TcpStream,
    up: &mut BoxStream,
    header: &str,
) -> Result<(), String> {
    if let Some(len) = header_of(header, "content-length") {
        let mut remain: u64 = len.parse().map_err(|_| "Content-Length 不合法")?;
        let mut buf = [0u8; 8192];
        while remain > 0 {
            let want = remain.min(buf.len() as u64) as usize;
            match tokio::time::timeout(READ_TIMEOUT, client.read(&mut buf[..want])).await {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    up.write_all(&buf[..n])
                        .await
                        .map_err(|e| format!("写入上游失败：{e}"))?;
                    remain -= n as u64;
                }
                Ok(Err(e)) => return Err(e.to_string()),
                Err(_) => return Err("读取请求体超时".into()),
            }
        }
    } else if header_of(header, "transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false)
    {
        loop {
            let line = read_line_raw(client, 8192).await?;
            up.write_all(&line)
                .await
                .map_err(|e| format!("写入上游失败：{e}"))?;
            let size_text = String::from_utf8_lossy(&line);
            let size_text = size_text.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|_| format!("chunk 长度不合法：{size_text}"))?;
            if size == 0 {
                // trailer 直到空行
                loop {
                    let t = read_line_raw(client, 8192).await?;
                    up.write_all(&t)
                        .await
                        .map_err(|e| format!("写入上游失败：{e}"))?;
                    if t == b"\r\n" || t.is_empty() {
                        break;
                    }
                }
                break;
            }
            let mut chunk = vec![0u8; size + 2];
            match tokio::time::timeout(READ_TIMEOUT, client.read_exact(&mut chunk)).await {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => return Err(e.to_string()),
                Err(_) => return Err("读取请求体超时".into()),
            }
            up.write_all(&chunk)
                .await
                .map_err(|e| format!("写入上游失败：{e}"))?;
        }
    }
    Ok(())
}

async fn read_line_raw(stream: &mut TcpStream, limit: usize) -> Result<Vec<u8>, String> {
    let mut out = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match tokio::time::timeout(READ_TIMEOUT, stream.read_exact(&mut byte)).await {
            Ok(Ok(_)) => out.push(byte[0]),
            Ok(Err(e)) => return Err(e.to_string()),
            Err(_) => return Err("读取超时".into()),
        }
        if out.last() == Some(&b'\n') || out.len() > limit {
            break;
        }
    }
    Ok(out)
}

async fn respond_error(stream: &mut TcpStream, status: u16, message: &str) {
    let reason = match status {
        400 => "Bad Request",
        502 => "Bad Gateway",
        _ => "Error",
    };
    let body = format!("{message}\n");
    let text = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(text.as_bytes()).await;
    let _ = stream.shutdown().await;
}

// --------------------------------------------------------------------------- //
// SOCKS5 入站
// --------------------------------------------------------------------------- //
async fn serve_socks5(mut stream: TcpStream, entry: Arc<Entry>, head: Option<Proxy>) {
    // 已经读过 ver = 5
    let n = match read_exact_timeout(&mut stream, 1).await {
        Ok(v) => v[0] as usize,
        Err(_) => return,
    };
    if n == 0 || read_exact_timeout(&mut stream, n).await.is_err() {
        return;
    }
    if stream.write_all(b"\x05\x00").await.is_err() {
        return;
    }

    let req = match read_exact_timeout(&mut stream, 4).await {
        Ok(v) => v,
        Err(_) => return,
    };
    let cmd = req[1];
    let atyp = req[3];
    let host = match atyp {
        0x01 => match read_exact_timeout(&mut stream, 4).await {
            Ok(b) => format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3]),
            Err(_) => return,
        },
        0x03 => {
            let len = match read_exact_timeout(&mut stream, 1).await {
                Ok(b) => b[0] as usize,
                Err(_) => return,
            };
            match read_exact_timeout(&mut stream, len).await {
                Ok(b) => String::from_utf8_lossy(&b).to_string(),
                Err(_) => return,
            }
        }
        0x04 => match read_exact_timeout(&mut stream, 16).await {
            Ok(b) => {
                let mut octets = [0u8; 16];
                octets.copy_from_slice(&b);
                std::net::Ipv6Addr::from(octets).to_string()
            }
            Err(_) => return,
        },
        other => {
            let _ = stream
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            let _ = entry.id;
            let _ = other;
            return;
        }
    };
    let port = match read_exact_timeout(&mut stream, 2).await {
        Ok(b) => u16::from_be_bytes([b[0], b[1]]),
        Err(_) => return,
    };

    if cmd != 0x01 {
        let _ = stream
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await;
        return;
    }

    match dial_chain(head.as_ref(), &entry.proxy, &host, port, DIAL_TIMEOUT).await {
        Ok(up) => {
            let _ = stream
                .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
            pipe_both(stream, up, entry).await;
        }
        Err(e) => {
            entry.stats.fails.fetch_add(1, Ordering::Relaxed);
            entry.set_error(e);
            let _ = stream
                .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await;
        }
    }
}

// --------------------------------------------------------------------------- //
// 双向转发
// --------------------------------------------------------------------------- //
async fn pipe_both(stream: TcpStream, up: BoxStream, entry: Arc<Entry>) {
    // copy_bidirectional 会在两个方向都 EOF 后返回，并正确地向对端 shutdown 写端，
    // 比手动 select 更不容易截断响应。
    let mut client = stream;
    let mut up = up;
    let (up_bytes, down_bytes) = match tokio::io::copy_bidirectional(&mut client, &mut up).await {
        Ok(v) => v,
        Err(_) => (0, 0),
    };
    entry.stats.up.fetch_add(up_bytes, Ordering::Relaxed);
    entry.stats.down.fetch_add(down_bytes, Ordering::Relaxed);
}

// --------------------------------------------------------------------------- //
// 出口检测
// --------------------------------------------------------------------------- //
pub async fn probe_entry(entry: Arc<Entry>, url: String) {
    {
        let mut info = entry.probe.lock().unwrap();
        info.state = ProbeState::Testing;
        info.message.clear();
    }
    let started = Instant::now();
    let result = probe_inner(entry.port, &url).await;
    let mut info = ProbeInfo::default();
    match result {
        Ok((ip, region)) => {
            info.state = ProbeState::Ok;
            info.exit_ip = ip;
            info.region = region;
            info.latency_ms = Some(started.elapsed().as_millis() as u64);
            *entry.last_error.lock().unwrap() = String::new();
        }
        Err(e) => {
            info.state = ProbeState::Fail;
            info.message = e.clone();
            *entry.last_error.lock().unwrap() = e;
        }
    }
    *entry.probe.lock().unwrap() = info;
}

async fn probe_inner(port: u16, url: &str) -> Result<(String, String), String> {
    let (host, _, _) = parse_absolute_url(url)?;
    let mut stream = match tokio::time::timeout(DIAL_TIMEOUT, TcpStream::connect(("127.0.0.1", port)))
        .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return Err(format!("连接本地端口失败：{e}")),
        Err(_) => return Err("连接本地端口超时".into()),
    };
    let req = format!(
        "GET {url} HTTP/1.1\r\nHost: {host}\r\nAccept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\nUser-Agent: clash-chain-mux/0.1\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("发送请求失败：{e}"))?;
    let resp = http1::read_response(&mut stream, http1::MAX_BODY, DIAL_TIMEOUT).await?;
    if resp.status != 200 {
        return Err(format!("检测接口返回 HTTP {}", resp.status));
    }
    let text = resp.text();
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
        if let Some(status) = v.get("status").and_then(|x| x.as_str()) {
            if status != "success" {
                let msg = v
                    .get("message")
                    .and_then(|x| x.as_str())
                    .unwrap_or("检测接口返回失败");
                return Err(msg.to_string());
            }
        }
        let get = |key: &str| {
            v.get(key)
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .to_string()
        };
        let ip = get("query");
        if ip.is_empty() {
            return Err("检测接口没有返回 IP".into());
        }
        let mut region = get("country");
        let city = get("city");
        if !city.is_empty() {
            if !region.is_empty() {
                region.push(' ');
            }
            region.push_str(&city);
        }
        return Ok((ip, region));
    }
    // 不是 JSON（比如 ipify 这种纯文本接口）
    let line = text.lines().next().unwrap_or("").trim().to_string();
    if line.is_empty() {
        return Err("检测接口返回空内容".into());
    }
    Ok((line, String::new()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::Kind;

    // ------------------------------------------------------------------ //
    // 测试用的最小服务端
    // ------------------------------------------------------------------ //

    /// 最终目标网站：任何请求都回 200 + "OK"。
    async fn spawn_target() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = client.read(&mut buf).await;
                    let _ = client
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nOK",
                        )
                        .await;
                    let _ = client.shutdown().await;
                });
            }
        });
        port
    }

    /// 最小 HTTP CONNECT 代理，模拟本机 Clash 的 mixed 端口。
    async fn spawn_http_proxy() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf: Vec<u8> = Vec::new();
                    let mut byte = [0u8; 1];
                    loop {
                        if client.read_exact(&mut byte).await.is_err() {
                            return;
                        }
                        buf.push(byte[0]);
                        if buf.len() >= 4 && buf[buf.len() - 4..] == *b"\r\n\r\n" {
                            break;
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let Some(target) = text.split_whitespace().nth(1).map(str::to_string) else {
                        return;
                    };
                    let Ok(upstream) = TcpStream::connect(&target).await else {
                        let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\n\r\n").await;
                        return;
                    };
                    let _ = client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;
                    let (mut cr, mut cw) = client.into_split();
                    let (mut ur, mut uw) = upstream.into_split();
                    let up_task = tokio::spawn(async move {
                        let _ = tokio::io::copy(&mut cr, &mut uw).await;
                    });
                    let _ = tokio::io::copy(&mut ur, &mut cw).await;
                    let _ = cw.shutdown().await;
                    up_task.abort();
                });
            }
        });
        port
    }

    /// 最小 SOCKS5 代理（无认证），模拟目标代理。
    async fn spawn_socks5_proxy() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    if read_exact_timeout(&mut client, 2).await.is_err() {
                        return;
                    }
                    let methods = match read_exact_timeout(&mut client, 1).await {
                        Ok(b) => b[0] as usize,
                        Err(_) => return,
                    };
                    if read_exact_timeout(&mut client, methods).await.is_err() {
                        return;
                    }
                    if client.write_all(&[0x05, 0x00]).await.is_err() {
                        return;
                    }
                    let Ok(req) = read_exact_timeout(&mut client, 4).await else {
                        return;
                    };
                    let host = match req[3] {
                        0x01 => {
                            let Ok(b) = read_exact_timeout(&mut client, 4).await else {
                                return;
                            };
                            format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
                        }
                        0x03 => {
                            let Ok(l) = read_exact_timeout(&mut client, 1).await else {
                                return;
                            };
                            let Ok(b) = read_exact_timeout(&mut client, l[0] as usize).await else {
                                return;
                            };
                            String::from_utf8_lossy(&b).to_string()
                        }
                        _ => return,
                    };
                    let Ok(pb) = read_exact_timeout(&mut client, 2).await else {
                        return;
                    };
                    let target_port = u16::from_be_bytes([pb[0], pb[1]]);
                    let Ok(upstream) = TcpStream::connect((host.as_str(), target_port)).await else {
                        let _ = client
                            .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                            .await;
                        return;
                    };
                    let _ = client
                        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                        .await;
                    let (mut cr, mut cw) = client.into_split();
                    let (mut ur, mut uw) = upstream.into_split();
                    let up_task = tokio::spawn(async move {
                        let _ = tokio::io::copy(&mut cr, &mut uw).await;
                    });
                    let _ = tokio::io::copy(&mut ur, &mut cw).await;
                    let _ = cw.shutdown().await;
                    up_task.abort();
                });
            }
        });
        port
    }

    fn proxy(kind: Kind, port: u16) -> Proxy {
        Proxy {
            kind,
            host: "127.0.0.1".into(),
            port,
            username: String::new(),
            password: String::new(),
        }
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    /// 建一条 本地端口 → head(HTTP) → tail(SOCKS5) → 目标 的链路。
    async fn start_mux(head_port: u16, tail_port: u16) -> (Arc<Entry>, Arc<MuxService>, u16) {
        let local = free_port();
        let entry = Entry::new(1, proxy(Kind::Socks5, tail_port), local, "测试".into());
        let logs = Arc::new(Mutex::new(Vec::new()));
        let svc = MuxService::new(
            vec![Arc::clone(&entry)],
            Some(proxy(Kind::Http, head_port)),
            false,
            Arc::clone(&logs),
        );
        Arc::clone(&svc).start().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(entry.is_running(), "本地端口没有起来");
        (entry, svc, local)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn chain_http_head_then_socks5_tail() {
        let target = spawn_target().await;
        let head_port = spawn_http_proxy().await;
        let tail_port = spawn_socks5_proxy().await;

        let head = proxy(Kind::Http, head_port);
        let tail = proxy(Kind::Socks5, tail_port);
        let mut stream = crate::tunnel::dial_chain(
            Some(&head),
            &tail,
            "127.0.0.1",
            target,
            Duration::from_secs(5),
        )
        .await
        .expect("链式建连失败");

        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        stream.flush().await.unwrap();
        tokio::time::timeout(Duration::from_secs(8), stream.read_to_end(&mut resp))
            .await
            .expect("等待目标响应超时")
            .unwrap();
        assert!(
            String::from_utf8_lossy(&resp).contains("OK"),
            "响应不对：{:?}",
            String::from_utf8_lossy(&resp)
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn local_port_serves_http_and_socks5() {
        let target = spawn_target().await;
        let head_port = spawn_http_proxy().await;
        let tail_port = spawn_socks5_proxy().await;
        let (_entry, svc, local) = start_mux(head_port, tail_port).await;

        // 1) HTTP 入站（绝对 URI）
        let mut client = TcpStream::connect(("127.0.0.1", local)).await.unwrap();
        let req = format!(
            "GET http://127.0.0.1:{target}/ HTTP/1.1\r\nHost: 127.0.0.1:{target}\r\nConnection: close\r\n\r\n"
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        let text = String::from_utf8_lossy(&resp);
        assert!(text.contains("200"), "HTTP 入站失败：{text}");
        assert!(text.contains("OK"), "HTTP 入站没有拿到目标内容：{text}");

        // 2) HTTP 入站（CONNECT 隧道）
        let mut client = TcpStream::connect(("127.0.0.1", local)).await.unwrap();
        let req = format!(
            "CONNECT 127.0.0.1:{target} HTTP/1.1\r\nHost: 127.0.0.1:{target}\r\n\r\n"
        );
        client.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 4096];
        let n = client.read(&mut buf).await.unwrap();
        let head = String::from_utf8_lossy(&buf[..n]).to_string();
        assert!(head.contains("200"), "CONNECT 失败：{head}");
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp).contains("OK"));

        // 3) SOCKS5 入站
        let mut client = TcpStream::connect(("127.0.0.1", local)).await.unwrap();
        client.write_all(&[5, 1, 0]).await.unwrap();
        let mut greeting = [0u8; 2];
        client.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 0]);
        let mut req = vec![5, 1, 0, 1, 127, 0, 0, 1];
        req.extend_from_slice(&target.to_be_bytes());
        client.write_all(&req).await.unwrap();
        let mut reply = [0u8; 10];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[1], 0, "SOCKS5 入站拒绝连接");
        client
            .write_all(b"GET / HTTP/1.1\r\nHost: t\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = Vec::new();
        client.read_to_end(&mut resp).await.unwrap();
        assert!(String::from_utf8_lossy(&resp).contains("OK"));

        svc.stop();
    }

    /// 真实环境验证（需要本机 127.0.0.1:7890 的 Clash mixed 端口）：
    /// ```text
    /// cargo test live_clash -- --ignored --nocapture
    /// ```
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn live_clash_mixed_as_head_and_tail() {
        let head = proxy(Kind::Http, 7890);
        let tail = proxy(Kind::Socks5, 7890);
        let mut stream = crate::tunnel::dial_chain(
            Some(&head),
            &tail,
            "ip-api.com",
            80,
            Duration::from_secs(10),
        )
        .await
        .expect("链式建连失败");
        stream
            .write_all(
                b"GET /json/?fields=status,query,country HTTP/1.1\r\nHost: ip-api.com\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
        stream.flush().await.unwrap();
        let mut resp = Vec::new();
        tokio::time::timeout(Duration::from_secs(15), stream.read_to_end(&mut resp))
            .await
            .expect("等待响应超时")
            .unwrap();
        let text = String::from_utf8_lossy(&resp).to_string();
        println!("---- 出口检测 ----\n{text}");
        assert!(text.contains("query"), "没有拿到出口 IP：{text}");
    }

    /// 同样的链路，但走本地端口 + 内置探针，验证端到端体验。
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn live_local_port_and_probe() {
        let (entry, svc, local) = start_mux(7890, 7890).await;
        println!("本地端口：{local}");
        probe_entry(Arc::clone(&entry), DEFAULT_PROBE_URL.to_string()).await;
        let info = entry.probe_info();
        println!("出口：{info:?}");
        assert_eq!(info.state, ProbeState::Ok, "探针失败：{}", info.message);
        svc.stop();
    }

    #[test]
    fn authority_parsing() {
        assert_eq!(split_authority("a.com:443").unwrap(), ("a.com".into(), 443));
        assert_eq!(split_authority("[::1]:8443").unwrap(), ("::1".into(), 8443));
        assert!(split_authority("a.com").is_err());
    }

    #[test]
    fn absolute_url_parsing() {
        assert_eq!(
            parse_absolute_url("http://a.com/x?y=1").unwrap(),
            ("a.com".into(), 80, "/x?y=1".into())
        );
        assert_eq!(
            parse_absolute_url("http://a.com:8080").unwrap(),
            ("a.com".into(), 8080, "/".into())
        );
        assert!(parse_absolute_url("https://a.com/").is_err());
    }

    /// 手动验证用：本地端口固定 28888，保持 30 秒，方便用 curl 从外部测试。
    /// ```text
    /// cargo test live_hold_port -- --ignored --nocapture
    /// curl -x http://127.0.0.1:28888  https://www.google.com -o /dev/null -w "%{http_code}"
    /// curl -x socks5h://127.0.0.1:28888 https://www.google.com -o /dev/null -w "%{http_code}"
    /// ```
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore]
    async fn live_hold_port_for_curl() {
        let entry = Entry::new(1, proxy(Kind::Socks5, 7890), 28888, "curl".into());
        let logs = Arc::new(Mutex::new(Vec::new()));
        let svc = MuxService::new(
            vec![Arc::clone(&entry)],
            Some(proxy(Kind::Http, 7890)),
            false,
            logs,
        );
        Arc::clone(&svc).start().await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        svc.stop();
    }
}
