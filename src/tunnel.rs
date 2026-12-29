//! 上游协议客户端 + 链式建连。
//!
//! 两种形态：
//! 1. 只有 tail：直连目标代理，由它 CONNECT 到网站。
//! 2. head + tail：先连 head（通常就是本机 Clash 的 mixed 端口），
//!    让 head 帮我们 CONNECT 到 tail 的地址形成隧道，
//!    再在隧道里和 tail 握手去连网站。
//!
//! 这样 Clash 只是链路中的一跳，完全不用改它的配置。

use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream};
use tokio::net::TcpStream;

use crate::proxy::{Kind, Proxy};

const BUF_CAP: usize = 16 * 1024;
const HEAD_LIMIT: usize = 128 * 1024;

pub trait Stream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Stream for T {}

pub type BoxStream = Box<dyn Stream>;

async fn read_exact_to<S: AsyncRead + Unpin + ?Sized>(
    stream: &mut S,
    len: usize,
    timeout: Duration,
    what: &str,
) -> Result<Vec<u8>, String> {
    let mut buf = vec![0u8; len];
    match tokio::time::timeout(timeout, stream.read_exact(&mut buf)).await {
        Ok(Ok(_)) => Ok(buf),
        Ok(Err(e)) => Err(format!("{what}：{e}")),
        Err(_) => Err(format!("{what}超时")),
    }
}

async fn write_all_to<S: AsyncWrite + Unpin + ?Sized>(
    stream: &mut S,
    data: &[u8],
    timeout: Duration,
    what: &str,
) -> Result<(), String> {
    // BufStream 会先把数据放进写缓冲，必须 flush 才真的发出去
    let fut = async {
        stream.write_all(data).await?;
        stream.flush().await
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(e)) => Err(format!("{what}：{e}")),
        Err(_) => Err(format!("{what}超时")),
    }
}

/// 逐字节读到空行为止（内层是 BufStream，所以不会真的每次系统调用）。
async fn read_http_head<S: AsyncRead + Unpin + ?Sized>(
    stream: &mut S,
    limit: usize,
    timeout: Duration,
    what: &str,
) -> Result<Vec<u8>, String> {
    let mut buf: Vec<u8> = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    loop {
        match tokio::time::timeout(timeout, stream.read_exact(&mut byte)).await {
            Ok(Ok(_)) => {}
            Ok(Err(e)) => return Err(format!("{what}：{e}")),
            Err(_) => return Err(format!("{what}超时")),
        }
        buf.push(byte[0]);
        if buf.len() >= 4 && buf[buf.len() - 4..] == *b"\r\n\r\n" {
            return Ok(buf);
        }
        if buf.len() > limit {
            return Err(format!("{what}：响应头过大"));
        }
    }
}

fn http_status(raw: &[u8]) -> Result<u16, String> {
    let text = String::from_utf8_lossy(raw);
    let first = text.lines().next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let version = parts.next().unwrap_or("");
    let code = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(format!("不是 HTTP 响应：{first}"));
    }
    code.parse::<u16>()
        .map_err(|_| format!("状态码不合法：{first}"))
}

// --------------------------------------------------------------------------- //
// HTTP CONNECT
// --------------------------------------------------------------------------- //
async fn http_connect<S: AsyncRead + AsyncWrite + Unpin + ?Sized>(
    stream: &mut S,
    proxy: &Proxy,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(), String> {
    let authority = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut req = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nProxy-Connection: keep-alive\r\nUser-Agent: clash-chain-mux/0.1\r\n"
    );
    if !proxy.username.is_empty() {
        let token = base64(format!("{}:{}", proxy.username, proxy.password).as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {token}\r\n"));
    }
    req.push_str("\r\n");

    write_all_to(stream, req.as_bytes(), timeout, "发送 CONNECT 请求").await?;
    let head = read_http_head(stream, HEAD_LIMIT, timeout, "HTTP 代理回复").await?;
    let status = http_status(&head)?;
    if status != 200 {
        let first = String::from_utf8_lossy(&head);
        let line = first.lines().next().unwrap_or("").to_string();
        return Err(format!("HTTP 代理拒绝 CONNECT：{line}"));
    }
    Ok(())
}

fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

// --------------------------------------------------------------------------- //
// SOCKS5
// --------------------------------------------------------------------------- //
fn encode_socks_addr(host: &str) -> Result<(u8, Vec<u8>), String> {
    if let Ok(ip) = host.parse::<std::net::IpAddr>() {
        match ip {
            std::net::IpAddr::V4(v4) => return Ok((1, v4.octets().to_vec())),
            std::net::IpAddr::V6(v6) => return Ok((4, v6.octets().to_vec())),
        }
    }
    let raw = host.as_bytes();
    if raw.len() > 255 {
        return Err("域名过长".into());
    }
    let mut out = vec![raw.len() as u8];
    out.extend_from_slice(raw);
    Ok((3, out))
}

async fn socks5_connect<S: AsyncRead + AsyncWrite + Unpin + ?Sized>(
    stream: &mut S,
    proxy: &Proxy,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(), String> {
    let greeting: &[u8] = if proxy.username.is_empty() {
        b"\x05\x01\x00"
    } else {
        b"\x05\x02\x00\x02"
    };
    write_all_to(stream, greeting, timeout, "SOCKS5 握手").await?;

    let reply = read_exact_to(stream, 2, timeout, "SOCKS5 握手回复").await?;
    if reply[0] != 5 {
        return Err(format!("不是 SOCKS5 服务端（ver={}）", reply[0]));
    }
    match reply[1] {
        0x00 => {}
        0x02 => {
            if proxy.username.is_empty() {
                return Err("SOCKS5 需要账号密码，但未填写".into());
            }
            let user = proxy.username.as_bytes();
            let pass = proxy.password.as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err("SOCKS5 账号或密码过长".into());
            }
            let mut req = vec![0x01, user.len() as u8];
            req.extend_from_slice(user);
            req.push(pass.len() as u8);
            req.extend_from_slice(pass);
            write_all_to(stream, &req, timeout, "SOCKS5 认证").await?;
            let ar = read_exact_to(stream, 2, timeout, "SOCKS5 认证回复").await?;
            if ar[1] != 0 {
                return Err("SOCKS5 账号或密码错误".into());
            }
        }
        0xff => return Err("SOCKS5 服务端不接受任何认证方式".into()),
        other => return Err(format!("SOCKS5 返回了不支持的认证方式（{other}）")),
    }

    let (atyp, addr) = encode_socks_addr(host)?;
    let mut req = vec![0x05, 0x01, 0x00, atyp];
    req.extend_from_slice(&addr);
    req.extend_from_slice(&port.to_be_bytes());
    write_all_to(stream, &req, timeout, "SOCKS5 连接请求").await?;

    let head = read_exact_to(stream, 4, timeout, "SOCKS5 连接回复").await?;
    if head[0] != 5 {
        return Err(format!("SOCKS5 响应版本异常（{}）", head[0]));
    }
    if head[1] != 0 {
        return Err(format!("SOCKS5 连接被拒绝（code={}）", head[1]));
    }
    match head[3] {
        1 => {
            read_exact_to(stream, 4 + 2, timeout, "SOCKS5 回复地址").await?;
        }
        3 => {
            let len = read_exact_to(stream, 1, timeout, "SOCKS5 回复地址").await?[0] as usize;
            read_exact_to(stream, len + 2, timeout, "SOCKS5 回复地址").await?;
        }
        4 => {
            read_exact_to(stream, 16 + 2, timeout, "SOCKS5 回复地址").await?;
        }
        other => return Err(format!("SOCKS5 地址类型异常（{other}）")),
    }
    Ok(())
}

// --------------------------------------------------------------------------- //
// SOCKS4 / SOCKS4a
// --------------------------------------------------------------------------- //
async fn socks4_connect<S: AsyncRead + AsyncWrite + Unpin + ?Sized>(
    stream: &mut S,
    proxy: &Proxy,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(), String> {
    let user = proxy.username.as_bytes();
    let mut req: Vec<u8> = vec![0x04, 0x01];
    req.extend_from_slice(&port.to_be_bytes());
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) => {
            req.extend_from_slice(&ip.octets());
            req.extend_from_slice(user);
            req.push(0);
        }
        Err(_) => {
            // SOCKS4a：让代理侧解析域名
            req.extend_from_slice(&[0, 0, 0, 1]);
            req.extend_from_slice(user);
            req.push(0);
            req.extend_from_slice(host.as_bytes());
            req.push(0);
        }
    }
    write_all_to(stream, &req, timeout, "SOCKS4 请求").await?;
    let reply = read_exact_to(stream, 8, timeout, "SOCKS4 回复").await?;
    if reply[1] != 0x5a {
        return Err(format!("SOCKS4 连接被拒绝（code=0x{:02x}）", reply[1]));
    }
    Ok(())
}

// --------------------------------------------------------------------------- //
// 统一入口
// --------------------------------------------------------------------------- //
pub async fn negotiate<S: AsyncRead + AsyncWrite + Unpin + ?Sized>(
    stream: &mut S,
    proxy: &Proxy,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(), String> {
    match proxy.kind {
        Kind::Http => http_connect(stream, proxy, host, port, timeout).await,
        Kind::Https => Err("暂不支持 https 上游代理（请改用 http 或 socks5）".into()),
        Kind::Socks5 => socks5_connect(stream, proxy, host, port, timeout).await,
        Kind::Socks4 => socks4_connect(stream, proxy, host, port, timeout).await,
    }
}

async fn connect_tcp(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let addr = format!("{host}:{port}");
    match tokio::time::timeout(timeout, TcpStream::connect(&addr)).await {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            Ok(stream)
        }
        Ok(Err(e)) => Err(format!("连接 {addr} 失败：{e}")),
        Err(_) => Err(format!("连接 {addr} 超时")),
    }
}

/// 建立 `本地 → (head) → tail → host:port` 的隧道。
pub async fn dial_chain(
    head: Option<&Proxy>,
    tail: &Proxy,
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<BoxStream, String> {
    match head {
        Some(h) => {
            // 先连 head，让它把我们送到 tail
            let raw = connect_tcp(&h.host, h.port, timeout).await?;
            let mut stream = BufStream::with_capacity(BUF_CAP, BUF_CAP, raw);
            negotiate(&mut stream, h, &tail.host, tail.port, timeout).await?;
            negotiate(&mut stream, tail, host, port, timeout).await?;
            Ok(Box::new(stream))
        }
        None => {
            let raw = connect_tcp(&tail.host, tail.port, timeout).await?;
            let mut stream = BufStream::with_capacity(BUF_CAP, BUF_CAP, raw);
            negotiate(&mut stream, tail, host, port, timeout).await?;
            Ok(Box::new(stream))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn b64() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
    }
}
