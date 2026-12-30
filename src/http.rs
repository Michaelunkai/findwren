//! HTTP server: `GET /?search=<query>&json=1` answers with JSON.

use crate::api::{self, Request};
use crate::index::FileIndex;
use anyhow::{Result, anyhow};
use serde_json::json;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_PORT: u16 = 3030;
const MAX_HEAD: u64 = 64 * 1024;

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'%', Some(hi), Some(lo)) => {
                out.push((hi * 16 + lo) as u8);
                i += 2;
            }
            (b'+', ..) => out.push(b' '),
            (c, ..) => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query(query: &str) -> Result<Request> {
    let mut r = Request::default();
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        r.set(&percent_decode(k), &percent_decode(v))?;
    }
    Ok(r)
}

/// While bound to loopback, refuse foreign host names, so a web page cannot
/// reach the index by pointing its own domain at 127.0.0.1.
fn host_allowed(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    name.is_empty() || name.eq_ignore_ascii_case("localhost") || name.parse::<IpAddr>().is_ok()
}

/// Status line and JSON body for one request.
fn respond(index: &FileIndex, method: &str, target: &str) -> (&'static str, String) {
    let error = |e: &dyn std::fmt::Display| json!({ "error": e.to_string() }).to_string();
    if method != "GET" && method != "HEAD" {
        return ("405 Method Not Allowed", error(&"only GET is supported"));
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != "/" {
        return ("404 Not Found", error(&"not found"));
    }
    match parse_query(query).and_then(|r| api::answer(index, &r)) {
        Ok(v) => ("200 OK", v.to_string()),
        Err(e) => ("400 Bad Request", error(&e)),
    }
}

fn handle(mut s: TcpStream, index: &FileIndex) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    let loopback = s.local_addr()?.ip().is_loopback();
    let mut head = BufReader::new(s.try_clone()?.take(MAX_HEAD));
    let mut line = String::new();
    head.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err(anyhow!("malformed request line"));
    };
    let mut host = String::new();
    loop {
        let mut h = String::new();
        if head.read_line(&mut h)? == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.eq_ignore_ascii_case("host") {
                host = v.trim().to_string();
            }
        }
    }
    let (status, body) = if loopback && !host_allowed(&host) {
        ("403 Forbidden", json!({ "error": "host not allowed" }).to_string())
    } else {
        respond(index, method, target)
    };
    write!(
        s,
        "HTTP/1.1 {status}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )?;
    if method != "HEAD" {
        s.write_all(body.as_bytes())?;
    }
    s.flush()?;
    Ok(())
}

/// Accept connections on a background thread.
pub fn serve(listener: TcpListener, index: Arc<FileIndex>) -> io::Result<()> {
    std::thread::Builder::new().name("http".into()).spawn(move || {
        for s in listener.incoming().flatten() {
            let index = Arc::clone(&index);
            std::thread::spawn(move || handle(s, &index));
        }
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn query_string_decodes() {
        let r = parse_query("search=caf%C3%A9+%22a+b%22&json=1&path=1&name=1&size=1&created=1&modified=0&count=5").unwrap();
        assert_eq!(r.search, "café \"a b\"");
        assert_eq!(r.count, 5);
        assert!(r.columns.path && r.columns.size && r.columns.created && !r.columns.modified);
        assert_eq!(percent_decode("100%&%zz%4"), "100%&%zz%4");
    }

    #[test]
    fn host_names_are_checked() {
        for ok in ["localhost:3030", "127.0.0.1:3030", "[::1]:3030", ""] {
            assert!(host_allowed(ok), "{ok}");
        }
        assert!(!host_allowed("evil.example:3030"));
    }

    #[test]
    fn serves_json_over_tcp() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        serve(l, Arc::new(api::tests::sample())).unwrap();
        let get = |line: &str, host: &str| {
            let mut c = TcpStream::connect(addr).unwrap();
            write!(c, "{line} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
            let mut s = String::new();
            c.read_to_string(&mut s).unwrap();
            s
        };
        let ok = get("GET /?search=reporter&json=1&size=1", "localhost");
        let (head, body) = ok.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 200 OK\r\n"), "{head}");
        assert!(head.contains(&format!("Content-Length: {}\r\n", body.len())));
        let v: Value = serde_json::from_str(body).unwrap();
        assert_eq!(v, json!({"totalResults":1,"results":[{"type":"file","name":"reporter.md","size":"20"}]}));

        assert!(get("GET /?count=x", "localhost").starts_with("HTTP/1.1 400"));
        assert!(get("GET /other", "localhost").starts_with("HTTP/1.1 404"));
        assert!(get("POST /", "localhost").starts_with("HTTP/1.1 405"));
        assert!(get("GET /", "evil.example").starts_with("HTTP/1.1 403"));
    }
}
