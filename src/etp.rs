//! ETP server: a 4-byte little-endian length followed by that many bytes of
//! UTF-8 JSON, in both directions. A connection may carry many requests.
//!
//! This is the framing fixed in HANDOFF section 10.9. It is not wire-compatible
//! with voidtools ETP, which is FTP plus a `SITE EVERYTHING` extension.

use crate::api::{self, Request};
use crate::index::FileIndex;
use anyhow::Result;
use serde_json::{Value, json};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;

pub const DEFAULT_PORT: u16 = 2111;
/// Largest request accepted; replies are not limited.
const MAX_REQUEST: u32 = 1 << 20;

/// None when the peer closed the connection between frames.
pub fn read_frame(r: &mut impl Read, max: u32) -> io::Result<Option<Vec<u8>>> {
    let mut head = [0u8; 4];
    match r.read(&mut head)? {
        0 => return Ok(None),
        n => r.read_exact(&mut head[n..])?,
    }
    let len = u32::from_le_bytes(head);
    if len > max {
        return Err(io::Error::new(io::ErrorKind::InvalidData, format!("frame of {len} bytes exceeds {max}")));
    }
    let mut body = vec![0u8; len as usize];
    r.read_exact(&mut body)?;
    Ok(Some(body))
}

pub fn write_frame(w: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let len = u32::try_from(body.len()).map_err(|_| io::Error::other("reply too large"))?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&len.to_le_bytes());
    frame.extend_from_slice(body);
    w.write_all(&frame)?;
    w.flush()
}

fn reply(index: &FileIndex, body: &[u8]) -> Value {
    let run = || -> Result<Value> {
        let request = Request::from_json(&serde_json::from_slice(body)?)?;
        api::answer(index, &request)
    };
    run().unwrap_or_else(|e| json!({ "error": e.to_string() }))
}

fn handle(mut s: TcpStream, index: &FileIndex) -> io::Result<()> {
    loop {
        match read_frame(&mut s, MAX_REQUEST) {
            Ok(Some(body)) => write_frame(&mut s, reply(index, &body).to_string().as_bytes())?,
            Ok(None) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                return write_frame(&mut s, json!({ "error": e.to_string() }).to_string().as_bytes());
            }
            Err(e) => return Err(e),
        }
    }
}

/// Accept connections on a background thread.
pub fn serve(listener: TcpListener, index: Arc<FileIndex>) {
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            let index = Arc::clone(&index);
            std::thread::spawn(move || handle(s, &index));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_bytes_are_exact() {
        let mut out = Vec::new();
        write_frame(&mut out, b"{\"a\":\"\xC3\xA9\"}").unwrap();
        assert_eq!(out[0..4], [0x0A, 0, 0, 0]);
        assert_eq!(&out[4..], b"{\"a\":\"\xC3\xA9\"}");

        let mut long = Vec::new();
        write_frame(&mut long, &[b' '; 0x0102]).unwrap();
        assert_eq!(long[0..4], [0x02, 0x01, 0, 0]);

        assert_eq!(read_frame(&mut &out[..], 100).unwrap().unwrap(), &out[4..]);
        assert!(read_frame(&mut &b""[..], 100).unwrap().is_none());
        assert!(read_frame(&mut &out[..7], 100).is_err(), "truncated body");
        assert!(read_frame(&mut &[0xFF, 0xFF, 0xFF, 0xFF][..], 100).is_err(), "oversized");
    }

    #[test]
    fn round_trips_over_tcp() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        serve(l, Arc::new(api::tests::sample()));
        let mut c = TcpStream::connect(addr).unwrap();
        let mut ask = |body: &[u8]| -> Value {
            write_frame(&mut c, body).unwrap();
            serde_json::from_slice(&read_frame(&mut c, u32::MAX).unwrap().unwrap()).unwrap()
        };
        let v = ask(br#"{"search":"reporter","path":1,"size":true}"#);
        assert_eq!(v["totalResults"], 1);
        assert_eq!(v["results"][0], json!({"type":"file","name":"reporter.md","path":"F:\\b","size":"20"}));
        // Errors are replies; the connection stays usable.
        assert!(ask(b"not json")["error"].is_string());
        assert_eq!(ask(br#"{"search":"report"}"#)["totalResults"], 3);
    }
}
