// SPDX-License-Identifier: AGPL-3.0-only
//! The ops page (FR-GW-02), on the control port: a connection that starts
//! with an HTTP request gets a page instead of JSON lines. Read-only: GET
//! and HEAD, one request per connection. The page is static; it polls
//! `/api/status` and shows what it says.
//!
//! The control port only answers the LAN and the tailnet; on top of that
//! a request must name the gateway by address or by a home or tailnet host
//! name, so a web page elsewhere can't read the status through DNS
//! rebinding.

use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream};
use std::time::Duration;

use crate::gateway::Gateway;
use crate::ops;

const MAX_HEAD: usize = 16 * 1024;

const INDEX: &str = include_str!("web/index.html");
const SCRIPT: &str = include_str!("web/app.js");
const STYLE: &str = include_str!("web/app.css");
const ICON: &str = include_str!("web/icon.svg");

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
                   connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Whether `first` (the first bytes of a connection) starts an HTTP
/// request. Control requests are JSON, which never starts with a capital.
pub fn looks_like_http(first: &[u8]) -> bool {
    first.first().is_some_and(u8::is_ascii_uppercase)
}

pub struct Request {
    pub method: String,
    pub path: String,
    pub host: Option<String>,
}

/// The request line and the Host header of a request head.
pub fn parse(head: &str) -> Option<Request> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?.to_owned();
    let target = first.next()?;
    if !first.next()?.starts_with("HTTP/1.") {
        return None;
    }
    let path = target.split(['?', '#']).next().unwrap_or("/").to_owned();
    let host = lines
        .take_while(|l| !l.is_empty())
        .filter_map(|l| l.split_once(':'))
        .find(|(k, _)| k.trim().eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.trim().to_owned());
    Some(Request { method, path, host })
}

/// Names a browser at home or on the tailnet would use for the gateway: an
/// address, a bare host name, or a home or tailnet domain.
pub fn allowed_host(host: &str) -> bool {
    let name = if let Some(rest) = host.strip_prefix('[') {
        // [v6]:port
        return rest
            .split(']')
            .next()
            .is_some_and(|ip| ip.parse::<IpAddr>().is_ok());
    } else {
        match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => host,
        }
    };
    if name.parse::<IpAddr>().is_ok() {
        return true;
    }
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.')
    {
        return false;
    }
    !name.contains('.')
        || [
            ".local",
            ".lan",
            ".home",
            ".internal",
            ".localdomain",
            ".home.arpa",
            ".ts.net",
        ]
        .iter()
        .any(|d| name.ends_with(d))
}

struct Answer {
    status: &'static str,
    kind: &'static str,
    body: Vec<u8>,
}

fn answer(status: &'static str, kind: &'static str, body: impl Into<Vec<u8>>) -> Answer {
    Answer {
        status,
        kind,
        body: body.into(),
    }
}

fn route(req: &Request, gateway: &Gateway) -> Answer {
    if req.method != "GET" && req.method != "HEAD" {
        return answer(
            "405 Method Not Allowed",
            "text/plain; charset=utf-8",
            "read-only\n",
        );
    }
    if req.host.as_deref().is_some_and(|h| !allowed_host(h)) {
        return answer(
            "421 Misdirected Request",
            "text/plain; charset=utf-8",
            "open the gateway by its address or host name\n",
        );
    }
    match req.path.as_str() {
        "/" | "/index.html" => answer("200 OK", "text/html; charset=utf-8", INDEX),
        "/app.js" => answer("200 OK", "text/javascript; charset=utf-8", SCRIPT),
        "/app.css" => answer("200 OK", "text/css; charset=utf-8", STYLE),
        "/icon.svg" => answer("200 OK", "image/svg+xml", ICON),
        "/api/status" => answer(
            "200 OK",
            "application/json",
            serde_json::to_vec(&ops::status(gateway)).unwrap_or_default(),
        ),
        _ => answer("404 Not Found", "text/plain; charset=utf-8", "not found\n"),
    }
}

fn write(conn: &mut TcpStream, a: &Answer, head_only: bool) -> io::Result<()> {
    let head = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\n\
         Content-Security-Policy: {CSP}\r\nConnection: close\r\n\r\n",
        a.status,
        a.kind,
        a.body.len()
    );
    conn.write_all(head.as_bytes())?;
    if !head_only {
        conn.write_all(&a.body)?;
    }
    conn.flush()
}

/// Answers one request on `conn`.
pub fn serve(mut conn: TcpStream, gateway: &Gateway) -> io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(10)))?;
    conn.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut head = Vec::new();
    let mut buf = [0u8; 2048];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        if head.len() > MAX_HEAD {
            let a = answer(
                "431 Request Header Fields Too Large",
                "text/plain; charset=utf-8",
                "",
            );
            return write(&mut conn, &a, false);
        }
        let n = conn.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        head.extend_from_slice(&buf[..n]);
    }
    let Some(req) = std::str::from_utf8(&head).ok().and_then(parse) else {
        let a = answer(
            "400 Bad Request",
            "text/plain; charset=utf-8",
            "bad request\n",
        );
        return write(&mut conn, &a, false);
    };
    let a = route(&req, gateway);
    write(&mut conn, &a, req.method == "HEAD")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tells_http_from_control_lines() {
        assert!(looks_like_http(b"GET / HTTP/1.1"));
        assert!(looks_like_http(b"HEAD"));
        assert!(!looks_like_http(b"{\"op\":\"hello\"}"));
        assert!(!looks_like_http(b""));
    }

    #[test]
    fn parses_a_request_head() {
        let r = parse(
            "GET /api/status?x=1 HTTP/1.1\r\nUser-Agent: t\r\nhost:  192.168.3.2:9420 \r\n\r\n",
        )
        .unwrap();
        assert_eq!(r.method, "GET");
        assert_eq!(r.path, "/api/status");
        assert_eq!(r.host.as_deref(), Some("192.168.3.2:9420"));
        assert!(parse("GET /\r\n\r\n").is_none());
        assert!(parse("GET / SPDY/3\r\n\r\n").is_none());
        assert!(parse("GET / HTTP/1.0\r\n\r\n").unwrap().host.is_none());
    }

    #[test]
    fn only_home_and_tailnet_names() {
        for ok in [
            "192.168.3.2:9420",
            "100.85.155.69",
            "[fd7a:115c:a1e0::1]:9420",
            "[::1]",
            "pi:9420",
            "localhost",
            "home-gw.local",
            "pi.tail1234.ts.net:9420",
            "gw.home.arpa.",
        ] {
            assert!(allowed_host(ok), "{ok}");
        }
        for no in [
            "evil.example.com",
            "gateway.attacker.net:9420",
            "",
            "a b",
            "[nope]:1",
        ] {
            assert!(!allowed_host(no), "{no}");
        }
    }
}
