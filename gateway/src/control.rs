// SPDX-License-Identifier: AGPL-3.0-only
//! The control port: JSON requests and responses, one per line, over TCP.
//! Each connection gets a thread; a slow request (waking a console) only
//! holds up its own connection. A connection that starts with an HTTP
//! request is the ops page's (`http`).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use gwproto::api::{self, ErrorCode, MAX_LINE, Request, Response};

use crate::gateway::Gateway;
use crate::http;
use crate::media::allowed_peer;

pub fn bind(port: u16) -> std::io::Result<TcpListener> {
    TcpListener::bind(("::", port)).or_else(|_| TcpListener::bind(("0.0.0.0", port)))
}

pub fn serve(listener: TcpListener, gateway: Arc<Gateway>) {
    for conn in listener.incoming() {
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                log::warn!("control: {e}");
                continue;
            }
        };
        let Ok(peer) = conn.peer_addr() else { continue };
        if !allowed_peer(peer.ip()) {
            log::warn!("control: refusing {peer}, not on the LAN or the tailnet");
            continue;
        }
        let gateway = gateway.clone();
        let _ = std::thread::Builder::new()
            .name("control".into())
            .spawn(move || {
                if let Err(e) = connection(conn, &gateway) {
                    log::debug!("control {peer}: {e}");
                }
            });
    }
}

fn connection(conn: TcpStream, gateway: &Gateway) -> std::io::Result<()> {
    conn.set_read_timeout(Some(Duration::from_secs(60)))?;
    let mut first = [0u8; 1];
    if conn.peek(&mut first)? > 0 && http::looks_like_http(&first) {
        return http::serve(conn, gateway);
    }
    let mut writer = conn.try_clone()?;
    let mut reader = BufReader::new(conn);
    loop {
        let mut line = Vec::new();
        let n = (&mut reader)
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if n == 0 {
            return Ok(());
        }
        let answer = if line.len() > MAX_LINE {
            Response::error(ErrorCode::BadRequest, "line too long")
        } else {
            match serde_json::from_slice::<Request>(&line) {
                Ok(req) => {
                    log::debug!("control: {req:?}");
                    gateway.handle(req)
                }
                Err(e) => Response::error(ErrorCode::BadRequest, e.to_string()),
            }
        };
        let mut out = api::encode(&answer);
        out.push(b'\n');
        writer.write_all(&out)?;
        if line.len() > MAX_LINE {
            return Ok(());
        }
    }
}
