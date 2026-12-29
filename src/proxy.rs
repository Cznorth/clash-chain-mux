//! 代理行解析：把各种粘贴进来的写法统一成 `Proxy`。
//!
//! 支持的行格式（前后空白、行尾“ #注释”会被忽略）：
//! ```text
//! socks5://user:pass@1.2.3.4:1080
//! http://1.2.3.4:8080
//! 1.2.3.4:1080              # 使用默认协议
//! 1.2.3.4:1080:user:pass    # 常见“host:port:user:pass”式列表
//! user:pass@1.2.3.4:1080
//! [2001:db8::1]:1080
//! ```

use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Http,
    Https,
    Socks5,
    Socks4,
}

impl Kind {
    pub const ALL: [Kind; 3] = [Kind::Socks5, Kind::Http, Kind::Socks4];

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Http => "http",
            Kind::Https => "https",
            Kind::Socks5 => "socks5",
            Kind::Socks4 => "socks4",
        }
    }

    pub fn display(self) -> &'static str {
        match self {
            Kind::Http => "HTTP",
            Kind::Https => "HTTPS",
            Kind::Socks5 => "SOCKS5",
            Kind::Socks4 => "SOCKS4",
        }
    }

    fn parse(scheme: &str) -> Result<Kind, String> {
        let s = scheme.to_ascii_lowercase();
        match s.as_str() {
            "http" | "http-proxy" | "httpproxy" => Ok(Kind::Http),
            // 到代理本身的 TLS 需要额外的证书策略，当前版本暂不实现，解析期就明确报错
            "https" | "https-proxy" => {
                Err("暂不支持 https:// 上游代理，请改用 http:// 或 socks5://".into())
            }
            "socks5" | "socks5h" | "socks" => Ok(Kind::Socks5),
            "socks4" | "socks4a" => Ok(Kind::Socks4),
            other => Err(format!("不支持的协议：{other}")),
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.display())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Proxy {
    pub kind: Kind,
    pub host: String,
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
}

impl Proxy {
    /// `host:port`，IPv6 自动加方括号。
    pub fn addr(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// 带协议的可读形式，密码打码。
    pub fn display(&self) -> String {
        format!("{}://{}", self.kind.as_str(), self.addr())
    }

    /// 默认备注名。
    pub fn default_name(&self) -> String {
        self.addr()
    }

    /// 可被再次解析的完整写法（账号密码会原样带上）。
    pub fn to_line(&self) -> String {
        if self.username.is_empty() {
            format!("{}://{}", self.kind.as_str(), self.addr())
        } else {
            format!(
                "{}://{}:{}@{}",
                self.kind.as_str(),
                percent_encode(&self.username),
                percent_encode(&self.password),
                self.addr()
            )
        }
    }

    pub fn same_node(&self, other: &Proxy) -> bool {
        self.kind == other.kind
            && self.host.eq_ignore_ascii_case(&other.host)
            && self.port == other.port
            && self.username == other.username
    }
}

/// 解析一行代理。失败时返回可直接展示给用户的中文错误。
pub fn parse_line(text: &str, default_kind: Kind) -> Result<Proxy, String> {
    let mut s = text.trim();
    if s.is_empty() {
        return Err("空行".into());
    }
    // 行尾 “  # 注释”
    if let Some(idx) = s.find(" #") {
        s = s[..idx].trim();
    }
    if s.is_empty() {
        return Err("空行".into());
    }

    let mut kind = default_kind;
    let mut body = s.to_string();

    if let Some(pos) = body.find("://") {
        let scheme = body[..pos].to_string();
        if scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c)) {
            kind = Kind::parse(&scheme)?;
            body = body[pos + 3..].to_string();
        }
    }

    // 去掉路径 / 查询串
    if let Some(idx) = body.find(['/', '?', '#']) {
        body.truncate(idx);
    }
    let body = body.trim().trim_end_matches([',', ';', '，', '；', '、', '|']).trim();
    if body.is_empty() {
        return Err("缺少主机".into());
    }

    let (creds, hostport) = match body.rfind('@') {
        Some(idx) => (Some(body[..idx].to_string()), body[idx + 1..].to_string()),
        None => (None, body.to_string()),
    };

    let mut username = String::new();
    let mut password = String::new();
    if let Some(creds) = &creds {
        match creds.split_once(':') {
            Some((u, p)) => {
                username = percent_decode(u);
                password = percent_decode(p);
            }
            None => username = percent_decode(creds),
        }
    }

    let (host, port, extra) = split_host_port(&hostport)?;
    if host.is_empty() {
        return Err("缺少主机".into());
    }
    if !looks_like_host(&host) {
        return Err(format!("主机名不合法：{host}"));
    }
    if creds.is_none() && !extra.is_empty() {
        // host:port:user:pass
        username = extra[0].clone();
        password = extra.get(1).cloned().unwrap_or_default();
    }

    Ok(Proxy {
        kind,
        host,
        port,
        username,
        password,
    })
}

/// 拆 `host:port[:u[:p]]`，兼容 `[IPv6]:port`。
fn split_host_port(body: &str) -> Result<(String, u16, Vec<String>), String> {
    let (host, rest) = if let Some(stripped) = body.strip_prefix('[') {
        let end = stripped
            .find(']')
            .ok_or_else(|| "IPv6 地址缺少 ]".to_string())?;
        let host = stripped[..end].to_string();
        let rest = stripped[end + 1..].trim_start_matches(':').to_string();
        (host, rest)
    } else {
        match body.split_once(':') {
            Some((h, r)) => (h.to_string(), r.to_string()),
            None => return Err("缺少端口".into()),
        }
    };

    let mut parts = rest.split(':');
    let port_text = parts.next().unwrap_or("").trim();
    if port_text.is_empty() {
        return Err("缺少端口".into());
    }
    let port: u16 = port_text
        .parse()
        .map_err(|_| format!("端口不合法：{port_text}"))?;
    if port == 0 {
        return Err(format!("端口不合法：{port_text}"));
    }
    let extra = parts
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    Ok((host.trim().to_string(), port, extra))
}

fn looks_like_host(host: &str) -> bool {
    if host.is_empty() || host.len() > 253 {
        return false;
    }
    if host.parse::<std::net::IpAddr>().is_ok() {
        return true;
    }
    host.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.as_bytes() {
        let c = *byte as char;
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~') {
            out.push(c);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(v) = u8::from_str_radix(hex, 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

/// 批量解析：返回 (成功的, [(行号, 原文, 错误)])。
pub fn parse_lines(lines: &[String], default_kind: Kind) -> (Vec<Proxy>, Vec<(usize, String, String)>) {
    let mut ok = Vec::new();
    let mut errs = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        match parse_line(line, default_kind) {
            Ok(p) => ok.push(p),
            Err(e) => errs.push((idx + 1, line.trim().to_string(), e)),
        }
    }
    (ok, errs)
}

/// 按 协议+地址+账号 去重，保留首次出现的顺序。
pub fn dedupe(proxies: &[Proxy]) -> Vec<Proxy> {
    let mut out: Vec<Proxy> = Vec::new();
    for p in proxies {
        if !out.iter().any(|q| q == p) {
            out.push(p.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_url_form() {
        let p = parse_line("socks5://u:p%40ss@1.2.3.4:1080/", Kind::Socks5).unwrap();
        assert_eq!(p.kind, Kind::Socks5);
        assert_eq!(p.host, "1.2.3.4");
        assert_eq!(p.port, 1080);
        assert_eq!(p.username, "u");
        assert_eq!(p.password, "p@ss");
    }

    #[test]
    fn parses_hostport_userpass() {
        let p = parse_line("1.2.3.4:8080:user:pass", Kind::Http).unwrap();
        assert_eq!(p.kind, Kind::Http);
        assert_eq!(p.username, "user");
        assert_eq!(p.password, "pass");
    }

    #[test]
    fn parses_plain_and_ipv6() {
        let p = parse_line("example.com:3128", Kind::Http).unwrap();
        assert_eq!(p.host, "example.com");
        assert_eq!(p.port, 3128);
        let v6 = parse_line("[2001:db8::1]:1080", Kind::Socks5).unwrap();
        assert_eq!(v6.host, "2001:db8::1");
        assert_eq!(v6.port, 1080);
    }

    #[test]
    fn parses_cred_at_form() {
        let p = parse_line("user:pass@10.0.0.1:1080", Kind::Socks5).unwrap();
        assert_eq!(p.username, "user");
        assert_eq!(p.password, "pass");
    }

    #[test]
    fn rejects_garbage() {
        assert!(parse_line("hello", Kind::Socks5).is_err());
        assert!(parse_line("1.2.3.4:99999", Kind::Socks5).is_err());
        assert!(parse_line("ss://abc", Kind::Socks5).is_err());
        assert!(parse_line("https://1.2.3.4:443", Kind::Socks5).is_err());
    }
}
