//! HTTP/1.1's bytes: a request's head ([`head`]) and an answer read from
//! what has come so far ([`parse`]).

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::url::Url;

/// The longest head of an answer taken.
pub const HEAD_MAX: usize = 64 * 1024;

/// Headers the client writes itself: the app's are left out.
const OWN: [&str; 5] = ["host", "content-length", "connection", "transfer-encoding", "te"];

/// The request's head for `url` (`Connection: close`; a `Content-Length`
/// when there is a body or the method has one), or why it can't be sent.
pub fn head(method: &str, url: &Url, headers: &[(String, String)], body_len: usize) -> Result<String, String> {
    if method.is_empty() || !method.bytes().all(|b| b.is_ascii_alphabetic() || b == b'-') {
        return Err(format!("Bad method: {method}"));
    }
    let mut h = format!("{method} {} HTTP/1.1\r\nHost: {}\r\n", url.target, url.authority());
    let has = |name: &str| headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(name));
    for (n, v) in headers {
        let name_ok = !n.is_empty() && (n.bytes()).all(|b| b.is_ascii_graphic() && b != b':');
        if !name_ok || v.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0) {
            return Err(format!("Bad header: {n}"));
        }
        if OWN.iter().any(|o| n.eq_ignore_ascii_case(o)) {
            continue;
        }
        h.push_str(&format!("{n}: {v}\r\n"));
    }
    if !has("user-agent") {
        h.push_str("User-Agent: Ferrite/1.0\r\n");
    }
    if !has("accept") {
        h.push_str("Accept: */*\r\n");
    }
    // nothing to unpack
    if !has("accept-encoding") {
        h.push_str("Accept-Encoding: identity\r\n");
    }
    if body_len > 0 || matches!(method, "POST" | "PUT" | "PATCH") {
        h.push_str(&format!("Content-Length: {body_len}\r\n"));
    }
    h.push_str("Connection: close\r\n\r\n");
    Ok(h)
}

/// An answer's head.
#[derive(Debug, PartialEq, Eq)]
pub struct Head {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

/// The answer in `buf`, all that came so far (`eof`: the connection has
/// ended): None while more is to come; `head_only` for a `HEAD` request
/// (no body follows its head); `limit` the largest body taken. Ok: the
/// head and the body.
pub fn parse(buf: &[u8], eof: bool, head_only: bool, limit: usize) -> Result<Option<(Head, Vec<u8>)>, String> {
    let mut at = 0;
    // 1xx heads (100 Continue, 103 Early Hints) before the answer's
    let (head, start) = loop {
        let Some(end) = find(&buf[at..], b"\r\n\r\n") else {
            if buf.len() - at > HEAD_MAX {
                return Err(String::from("The server's answer is too long"));
            }
            if eof {
                return Err(String::from(if buf.is_empty() {
                    "The server closed the connection without answering"
                } else {
                    "The server's answer was cut off"
                }));
            }
            return Ok(None);
        };
        let head = read_head(&buf[at..at + end])?;
        at += end + 4;
        if !(100..200).contains(&head.status) {
            break (head, at);
        }
    };
    let body = &buf[start..];
    let get = |name: &str| (head.headers.iter()).find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str());
    if head_only || head.status == 204 || head.status == 304 {
        return Ok(Some((head, Vec::new())));
    }
    let chunked = get("transfer-encoding").is_some_and(|t| t.to_ascii_lowercase().contains("chunked"));
    if chunked {
        return match dechunk(body, limit)? {
            Some(b) => Ok(Some((head, b))),
            None if eof => Err(String::from("The server's answer was cut off")),
            None => Ok(None),
        };
    }
    if let Some(len) = get("content-length") {
        let len: usize = (len.trim().parse()).map_err(|_| String::from("The server sent a bad Content-Length"))?;
        if len > limit {
            return Err(String::from("The answer is too large"));
        }
        if body.len() >= len {
            return Ok(Some((head, body[..len].to_vec())));
        }
        if eof {
            return Err(String::from("The server's answer was cut off"));
        }
        return Ok(None);
    }
    // to the connection's end
    if body.len() > limit {
        return Err(String::from("The answer is too large"));
    }
    Ok(eof.then(|| (head, body.to_vec())))
}

fn read_head(h: &[u8]) -> Result<Head, String> {
    let bad = || String::from("The server's answer isn't HTTP");
    let text = core::str::from_utf8(h).map_err(|_| bad())?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().ok_or_else(bad)?;
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") {
        return Err(bad());
    }
    let status = (parts.next())
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|s| (100..1000).contains(s))
        .ok_or_else(bad)?;
    let headers = lines
        .filter_map(|l| {
            let (n, v) = l.split_once(':')?;
            Some((n.trim().to_string(), v.trim().to_string()))
        })
        .collect();
    Ok(Head { status, headers })
}

/// A chunked body (RFC 9112 7.1) whole, None while its last chunk hasn't
/// come.
fn dechunk(mut b: &[u8], limit: usize) -> Result<Option<Vec<u8>>, String> {
    let bad = || String::from("The server sent a bad chunked body");
    let mut out = Vec::new();
    loop {
        let Some(eol) = find(b, b"\r\n") else {
            return if b.len() > 1024 { Err(bad()) } else { Ok(None) };
        };
        let line = core::str::from_utf8(&b[..eol]).map_err(|_| bad())?;
        let size = line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size, 16).map_err(|_| bad())?;
        b = &b[eol + 2..];
        if size == 0 {
            // the trailers, up to an empty line
            loop {
                let Some(eol) = find(b, b"\r\n") else { return Ok(None) };
                b = &b[eol + 2..];
                if eol == 0 {
                    return Ok(Some(out));
                }
            }
        }
        if out.len() + size > limit {
            return Err(String::from("The answer is too large"));
        }
        if b.len() < size + 2 {
            return Ok(None);
        }
        if &b[size..size + 2] != b"\r\n" {
            return Err(bad());
        }
        out.extend_from_slice(&b[..size]);
        b = &b[size + 2..];
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Whether an answer of `status` sends the client on, and the method it
/// goes on with (`303`, and `301` / `302` after a `POST`: `GET` without
/// the body, as browsers do).
pub fn redirect(status: u16, method: &str) -> Option<(String, bool)> {
    match status {
        301 | 302 if method == "POST" => Some((String::from("GET"), false)),
        303 if method != "HEAD" => Some((String::from("GET"), false)),
        301 | 302 | 303 | 307 | 308 => Some((method.to_string(), true)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn p(s: &[u8], eof: bool) -> Result<Option<(Head, Vec<u8>)>, String> {
        parse(s, eof, false, 1000)
    }

    #[test]
    fn writes_a_head() {
        let url = Url::parse("http://h:8080/x?y").unwrap();
        let hs = vec![
            (String::from("Accept"), String::from("text/plain")),
            (String::from("Host"), String::from("evil")),
        ];
        assert_eq!(
            head("POST", &url, &hs, 3).unwrap(),
            "POST /x?y HTTP/1.1\r\nHost: h:8080\r\nAccept: text/plain\r\nUser-Agent: Ferrite/1.0\r\n\
             Accept-Encoding: identity\r\nContent-Length: 3\r\nConnection: close\r\n\r\n"
        );
        let bad = vec![(String::from("X"), String::from("a\r\nInjected: 1"))];
        assert!(head("GET", &url, &bad, 0).is_err());
        assert!(head("G T", &url, &[], 0).is_err());
    }

    #[test]
    fn reads_by_length() {
        let a = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX: y\r\n\r\nhel";
        assert_eq!(p(a, false).unwrap(), None);
        assert!(p(a, true).is_err());
        let (h, b) = p(b"HTTP/1.1 404 Not Found\r\nContent-Length: 5\r\n\r\nhello", false).unwrap().unwrap();
        assert_eq!((h.status, b.as_slice()), (404, &b"hello"[..]));
        assert!(p(b"HTTP/1.1 200 OK\r\nContent-Length: 5000\r\n\r\n", false).is_err());
    }

    #[test]
    fn reads_chunks_and_to_the_end() {
        let a = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;x=1\r\nabc\r\n2\r\nde\r\n";
        assert_eq!(p(a, false).unwrap(), None);
        let mut whole = a.to_vec();
        whole.extend_from_slice(b"0\r\nT: 1\r\n\r\n");
        assert_eq!(p(&whole, false).unwrap().unwrap().1, b"abcde");
        let c = b"HTTP/1.0 200 OK\r\n\r\nall of it";
        assert_eq!(p(c, false).unwrap(), None);
        assert_eq!(p(c, true).unwrap().unwrap().1, b"all of it");
        // 100 Continue first; HEAD and 204 without a body
        let d = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 204 No Content\r\n\r\n";
        assert_eq!(p(d, false).unwrap().unwrap().0.status, 204);
        let e = b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n";
        assert_eq!(parse(e, false, true, 10).unwrap().unwrap().1, b"");
        assert!(p(b"SSH-2.0\r\n\r\n", false).is_err());
        assert!(p(b"", true).is_err());
    }

    #[test]
    fn redirects() {
        assert_eq!(redirect(302, "POST"), Some((String::from("GET"), false)));
        assert_eq!(redirect(307, "POST"), Some((String::from("POST"), true)));
        assert_eq!(redirect(301, "GET"), Some((String::from("GET"), true)));
        assert_eq!(redirect(200, "GET"), None);
    }
}
