//! HTTP for `Ferrite.Http`: a request and its answer ([`Request`],
//! [`Response`]), URLs ([`url`]), the bytes of HTTP/1.1 ([`http`]: a
//! request written, an answer read: `Content-Length`, chunked, or to the
//! connection's end), and with the feature `client` the whole fetch
//! ([`client::fetch`]): over a connection the host makes ([`client::Net`]:
//! embassy-net's TCP on the boards, std's on the host), TLS by rustls,
//! redirects followed. One connection a request (`Connection: close`).
//!
//! `no_std` + alloc.

#![no_std]

extern crate alloc;

pub mod http;
pub mod url;

#[cfg(feature = "client")]
pub mod client;

use alloc::string::String;
use alloc::vec::Vec;

/// An HTTP request (`Ferrite.HttpRequest`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    /// `GET`, `POST`, ...
    pub method: String,
    /// `http://` or `https://`
    pub url: String,
    /// the app's own, in its order (`Host`, `Content-Length`, `Connection`
    /// are the client's)
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// the whole request, redirects included (0: [`TIMEOUT_MS`])
    pub timeout_ms: u32,
}

/// An answer (`Ferrite.HttpResponse`): any status, 404 too.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Response {
    pub status: u16,
    /// where it came from, after the redirects
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// Header `name`'s first value (names in any case).
    pub fn header(&self, name: &str) -> Option<&str> {
        (self.headers.iter())
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// An answer, or why there is none (for the user: "Couldn't find host
/// example.org", ...).
pub type Outcome = Result<Response, String>;

/// A request's time unless it says otherwise.
pub const TIMEOUT_MS: u32 = 30_000;
/// The largest body taken (a process's heap holds it as a `byte[]`).
pub const BODY_MAX: usize = 8 << 20;
/// Redirects followed.
pub const REDIRECTS: u32 = 5;

/// `text`'s `Name: value` lines as headers (`Ferrite.HttpRequest`'s), in
/// order; a line without a colon is left out.
pub fn headers_from_text(text: &str) -> Vec<(String, String)> {
    (text.split('\n'))
        .filter_map(|line| {
            let (n, v) = line.split_once(':')?;
            let n = n.trim();
            (!n.is_empty()).then(|| (String::from(n), String::from(v.trim())))
        })
        .collect()
}

/// Headers as `Name: value` lines, each ended by `\n`.
pub fn headers_to_text(headers: &[(String, String)]) -> String {
    let mut s = String::new();
    for (n, v) in headers {
        s.push_str(n);
        s.push_str(": ");
        s.push_str(v);
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_as_text_and_back() {
        let h = headers_from_text("Accept: text/plain\nbad line\nX-A:  1 \n\n");
        assert_eq!(
            h,
            [
                (String::from("Accept"), String::from("text/plain")),
                (String::from("X-A"), String::from("1"))
            ]
        );
        assert_eq!(headers_to_text(&h), "Accept: text/plain\nX-A: 1\n");
    }
}
