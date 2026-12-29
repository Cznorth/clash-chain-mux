//! 极简 HTTP/1.x 响应解析，只给“出口检测”用。

use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

pub const MAX_BODY: usize = 2 * 1024 * 1024;

#[derive(Debug)]
pub struct Response {
    pub status: u16,
    #[allow(dead_code)]
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).trim().to_string()
    }
}

/// 读一个完整响应（Content-Length / chunked / 读到 EOF 都支持）。
pub async fn read_response<T: AsyncRead + Unpin>(
    stream: &mut T,
    limit: usize,
    timeout: Duration,
) -> Result<Response, String> {
    let mut reader = BufReader::new(stream);

    let mut head = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = tokio::time::timeout(timeout, read_line(&mut reader, &mut line))
            .await
            .map_err(|_| "读取响应超时".to_string())?
            .map_err(|e| format!("读取响应失败：{e}"))?;
        if n == 0 && head.is_empty() {
            return Err("连接在响应之前被关闭".into());
        }
        if line == b"\r\n" || line == b"\n" {
            break;
        }
        head.extend_from_slice(&line);
        if head.len() > 64 * 1024 {
            return Err("响应头过大".into());
        }
        if n == 0 {
            return Err("响应头不完整".into());
        }
    }

    let head_text = String::from_utf8_lossy(&head);
    let mut lines = head_text.split("\r\n");
    let status_line = lines.next().unwrap_or("").trim();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/") {
        return Err(format!("不是 HTTP 响应：{status_line}"));
    }
    let status: u16 = parts
        .next()
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| format!("状态码不合法：{status_line}"))?;

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let get = |name: &str| -> Option<String> {
        headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.clone())
    };

    let mut body = Vec::new();
    let chunked = get("transfer-encoding")
        .map(|v| v.to_ascii_lowercase().contains("chunked"))
        .unwrap_or(false);
    if status == 204 || status == 304 || status < 200 {
        // 没有 body
    } else if chunked {
        loop {
            let mut line = Vec::new();
            tokio::time::timeout(timeout, read_line(&mut reader, &mut line))
                .await
                .map_err(|_| "读取 chunk 超时".to_string())?
                .map_err(|e| format!("读取 chunk 失败：{e}"))?;
            let size_text = String::from_utf8_lossy(&line);
            let size_text = size_text.trim().split(';').next().unwrap_or("");
            let size = usize::from_str_radix(size_text, 16)
                .map_err(|_| format!("chunk 长度不合法：{size_text}"))?;
            if size == 0 {
                // 吃掉 trailer
                loop {
                    let mut t = Vec::new();
                    let n = tokio::time::timeout(timeout, read_line(&mut reader, &mut t))
                        .await
                        .map_err(|_| "读取 chunk 结尾超时".to_string())?
                        .map_err(|e| format!("读取 chunk 结尾失败：{e}"))?;
                    if n == 0 || t == b"\r\n" {
                        break;
                    }
                }
                break;
            }
            if body.len() + size > limit {
                return Err("响应体过大".into());
            }
            let mut chunk = vec![0u8; size];
            tokio::time::timeout(timeout, reader.read_exact(&mut chunk))
                .await
                .map_err(|_| "读取响应体超时".to_string())?
                .map_err(|e| format!("读取响应体失败：{e}"))?;
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = tokio::time::timeout(timeout, reader.read_exact(&mut crlf)).await;
        }
    } else if let Some(len) = get("content-length") {
        let len: usize = len
            .trim()
            .parse()
            .map_err(|_| "Content-Length 不合法".to_string())?;
        if len > limit {
            return Err("响应体过大".into());
        }
        if len > 0 {
            let mut body_buf = vec![0u8; len];
            tokio::time::timeout(timeout, reader.read_exact(&mut body_buf))
                .await
                .map_err(|_| "读取响应体超时".to_string())?
                .map_err(|e| format!("读取响应体失败：{e}"))?;
            body = body_buf;
        }
    } else {
        let mut buf = Vec::new();
        tokio::time::timeout(timeout, reader.read_to_end(&mut buf))
            .await
            .map_err(|_| "读取响应体超时".to_string())?
            .map_err(|e| format!("读取响应体失败：{e}"))?;
        if buf.len() > limit {
            return Err("响应体过大".into());
        }
        body = buf;
    }

    Ok(Response {
        status,
        headers,
        body,
    })
}

async fn read_line<T: AsyncRead + Unpin>(reader: &mut BufReader<&mut T>, out: &mut Vec<u8>) -> std::io::Result<usize> {
    let n = reader.read_until(b'\n', out).await?;
    Ok(n)
}
