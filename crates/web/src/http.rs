//! 极简的 HTTP/1.1 服务：每个连接一个线程，一个请求一个响应，然后关闭连接。

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::Duration;

pub const MAX_BODY: u64 = 1 << 30;

pub struct Request {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
    pub body: Box<dyn Read>,
    pub body_len: u64,
    /// 连接是不是来自本机。
    pub peer_loopback: bool,
}

/// 大响应体边读边写：长度，和把内容写到连接里的函数。
pub type Streamer = (u64, Box<dyn FnOnce(&mut dyn Write) -> std::io::Result<()>>);

pub struct Response {
    pub status: u16,
    pub content_type: String,
    pub extra: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// 有值时忽略 `body`，不把整个内容放进内存。
    pub stream: Option<Streamer>,
}

impl Response {
    pub fn json(status: u16, body: String) -> Self {
        Self {
            status,
            content_type: "application/json; charset=utf-8".into(),
            extra: vec![],
            body: body.into_bytes(),
            stream: None,
        }
    }

    pub fn error(status: u16, msg: &str) -> Self {
        Self::json(
            status,
            crate::json::object(&[("error", crate::json::string(msg))]),
        )
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                let h = std::str::from_utf8(&b[i + 1..i + 3])
                    .ok()
                    .and_then(|h| u8::from_str_radix(h, 16).ok());
                match h {
                    Some(v) => {
                        out.push(v);
                        i += 3;
                    }
                    None => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(q: &str) -> HashMap<String, String> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

/// 读一个请求；格式不对返回 `Err(要回的状态码)`。
pub fn read_request(stream: &TcpStream) -> Result<Request, u16> {
    stream.set_read_timeout(Some(Duration::from_secs(30))).ok();
    let mut r = BufReader::new(stream.try_clone().map_err(|_| 500u16)?);
    let mut line = String::new();
    r.by_ref()
        .take(8192)
        .read_line(&mut line)
        .map_err(|_| 400u16)?;
    let mut parts = line.split_whitespace();
    let (method, target) = (parts.next().ok_or(400u16)?, parts.next().ok_or(400u16)?);
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = HashMap::new();
    let mut total = 0;
    loop {
        let mut h = String::new();
        let n = r
            .by_ref()
            .take(8192)
            .read_line(&mut h)
            .map_err(|_| 400u16)?;
        total += n;
        if n == 0 || total > 65536 {
            return Err(431);
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let body_len: u64 = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if body_len > MAX_BODY {
        return Err(413);
    }
    Ok(Request {
        method: method.to_string(),
        path: percent_decode(path),
        query: parse_query(query),
        headers,
        body: Box::new(r.take(body_len)),
        body_len,
        peer_loopback: stream.peer_addr().is_ok_and(|a| a.ip().is_loopback()),
    })
}

pub fn write_response(mut stream: &TcpStream, resp: Response) {
    let reason = match resp.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        206 => "Partial Content",
        207 => "Multi-Status",
        401 => "Unauthorized",
        412 => "Precondition Failed",
        416 => "Range Not Satisfiable",
        423 => "Locked",
        507 => "Insufficient Storage",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        _ => "Error",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n",
        resp.status,
        resp.content_type,
        resp.stream.as_ref().map_or(resp.body.len() as u64, |s| s.0)
    );
    for (k, v) in &resp.extra {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    match resp.stream {
        Some((_, f)) => {
            let _ = f(&mut stream);
        }
        None => {
            let _ = stream.write_all(&resp.body);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_percent_escapes_and_queries() {
        assert_eq!(percent_decode("/a%20b/%E4%B8%AD"), "/a b/中");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz%4"), "%zz%4");
        let q = parse_query("path=%2Fx%2Fy&flag=1&e=");
        assert_eq!(q["path"], "/x/y");
        assert_eq!(q["e"], "");
    }
}
