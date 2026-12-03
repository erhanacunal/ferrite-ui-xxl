//! The fetch: a connection the host makes ([`Net`]), TLS over it by
//! rustls' unbuffered client (no_std: the records go through buffers of
//! ours), the request written, the answer read ([`crate::http`]), the
//! redirects followed. The host bounds the time (the board: embassy's
//! `with_timeout`; the host: its sockets').

#![allow(async_fn_in_trait)]

use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::{ServerName, UnixTime};
use rustls::time_provider::TimeProvider;
use rustls::unbuffered::{
    ConnectionState, EncodeError, EncryptError, InsufficientSizeError, UnbufferedStatus,
};
use rustls::RootCertStore;
/// The TLS client's settings ([`tls_config`]).
pub use rustls::ClientConfig;

use crate::http;
use crate::url::Url;
use crate::{BODY_MAX, Outcome, REDIRECTS, Request, Response};

/// A connection's two directions.
pub trait Io {
    /// Some bytes into `buf`: how many (0: the other side has ended).
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, String>;
    /// All of `data`.
    async fn write(&mut self, data: &[u8]) -> Result<(), String>;
    /// Ends it (what was written sent first).
    async fn close(&mut self) {}
}

/// Who makes connections (embassy-net's stack, std's sockets).
pub trait Net {
    type Io<'a>: Io
    where
        Self: 'a;
    /// A TCP connection to `host` (a name or an IPv4 address) at `port`,
    /// or why not ("Couldn't find host x", ...).
    async fn connect(&mut self, host: &str, port: u16) -> Result<Self::Io<'_>, String>;
}

/// The TLS client's settings: Mozilla's roots, TLS 1.2 and 1.3,
/// RustCrypto's algorithms; `now` the wall clock (a certificate's dates).
pub fn tls_config(now: fn() -> Option<u64>) -> Arc<ClientConfig> {
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let provider = Arc::new(rustls_rustcrypto::provider());
    let config = ClientConfig::builder_with_details(provider, Arc::new(Clock(now)))
        .with_safe_default_protocol_versions()
        .expect("the provider's versions")
        .with_root_certificates(roots)
        .with_no_client_auth();
    Arc::new(config)
}

/// The wall clock in Unix seconds, for rustls (None: not known: no
/// certificate is taken).
#[derive(Debug)]
struct Clock(fn() -> Option<u64>);

impl TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        (self.0)().map(|s| UnixTime::since_unix_epoch(core::time::Duration::from_secs(s)))
    }
}

/// `req` sent through `net` (`tls` for `https://`; None: no HTTPS here)
/// and its answer read, following up to [`REDIRECTS`] redirects.
pub async fn fetch<N: Net>(net: &mut N, tls: Option<&Arc<ClientConfig>>, req: &Request) -> Outcome {
    let mut url = Url::parse(&req.url)?;
    let mut method = req.method.clone();
    let mut body: &[u8] = &req.body;
    for _ in 0..=REDIRECTS {
        let head = http::head(&method, &url, &req.headers, body.len())?;
        let mut out = head.into_bytes();
        out.extend_from_slice(body);
        let (h, b) = exchange(net, tls, &url, &out, method == "HEAD").await?;
        let location = (h.headers.iter())
            .find(|(n, _)| n.eq_ignore_ascii_case("location"))
            .map(|(_, v)| v.clone());
        match (http::redirect(h.status, &method), location) {
            (Some((m, keep_body)), Some(to)) => {
                url = url.join(&to)?;
                method = m;
                if !keep_body {
                    body = &[];
                }
            }
            _ => {
                return Ok(Response {
                    status: h.status,
                    url: url.to_string(),
                    headers: h.headers,
                    body: b,
                });
            }
        }
    }
    Err(String::from("Too many redirects"))
}

/// One request on a connection of its own: `out` written, the answer read.
async fn exchange<N: Net>(
    net: &mut N,
    tls: Option<&Arc<ClientConfig>>,
    url: &Url,
    out: &[u8],
    head_only: bool,
) -> Result<(http::Head, Vec<u8>), String> {
    let tls = match (url.https, tls) {
        (true, Some(c)) => Some(c.clone()),
        (true, None) => return Err(String::from("HTTPS isn't available here")),
        (false, _) => None,
    };
    let mut io = net.connect(&url.host, url.port).await?;
    let r = match tls {
        None => talk(&mut Plain(&mut io), out, head_only).await,
        Some(config) => {
            let name = ServerName::try_from(url.host.clone()).map_err(|_| format!("Bad host: {}", url.host))?;
            let conn = UnbufferedClientConnection::new(config, name).map_err(|e| tls_error(&e))?;
            let mut t = Tls::new(&mut io, conn);
            talk(&mut t, out, head_only).await
        }
    };
    io.close().await;
    r
}

/// A connection the request goes over: in the clear or by TLS.
trait Stream {
    async fn send(&mut self, data: &[u8]) -> Result<(), String>;
    /// Some more of the answer added to `to`; false: it has ended.
    async fn receive(&mut self, to: &mut Vec<u8>) -> Result<bool, String>;
}

async fn talk<S: Stream>(s: &mut S, out: &[u8], head_only: bool) -> Result<(http::Head, Vec<u8>), String> {
    s.send(out).await?;
    let mut got = Vec::new();
    loop {
        let more = s.receive(&mut got).await?;
        if let Some(answer) = http::parse(&got, !more, head_only, BODY_MAX)? {
            return Ok(answer);
        }
    }
}

struct Plain<'a, I: Io>(&'a mut I);

impl<I: Io> Stream for Plain<'_, I> {
    async fn send(&mut self, data: &[u8]) -> Result<(), String> {
        self.0.write(data).await
    }

    async fn receive(&mut self, to: &mut Vec<u8>) -> Result<bool, String> {
        let mut buf = vec![0; 4096];
        let n = self.0.read(&mut buf).await?;
        to.extend_from_slice(&buf[..n]);
        Ok(n > 0)
    }
}

/// The largest buffer of records coming in (a record is at most ~16.6 KB).
const TLS_IN_MAX: usize = 64 * 1024;

/// rustls' unbuffered client over `io`: records in through `incoming`, out
/// through `outgoing`; the application's data that came, in `plain`.
struct Tls<'a, I: Io> {
    io: &'a mut I,
    conn: Box<UnbufferedClientConnection>,
    incoming: Vec<u8>,
    used: usize,
    outgoing: Vec<u8>,
    plain: Vec<u8>,
    /// the server closed (close_notify or the connection's end)
    ended: bool,
    /// the handshake is done
    ready: bool,
}

/// What a state asks of the connection, once the state has let go.
enum Then {
    Again,
    Read,
    /// the request is out: done sending
    Sent,
    /// the application's data came
    Got,
    Ended,
}

impl<'a, I: Io> Tls<'a, I> {
    fn new(io: &'a mut I, conn: UnbufferedClientConnection) -> Self {
        Tls {
            io,
            conn: Box::new(conn),
            incoming: vec![0; 18 * 1024],
            used: 0,
            outgoing: Vec::new(),
            plain: Vec::new(),
            ended: false,
            ready: false,
        }
    }

    /// Runs the connection until `send` is out (Some) or some data came
    /// in, or it ended (None).
    async fn drive(&mut self, mut send: Option<&[u8]>) -> Result<(), String> {
        loop {
            let Tls {
                io,
                conn,
                incoming,
                used,
                outgoing,
                plain,
                ended,
                ready,
            } = self;
            let UnbufferedStatus { mut discard, state } = conn.process_tls_records(&mut incoming[..*used]);
            let then = match state.map_err(|e| tls_error(&e))? {
                ConnectionState::ReadTraffic(mut r) => {
                    while let Some(record) = r.next_record() {
                        let record = record.map_err(|e| tls_error(&e))?;
                        discard += record.discard;
                        plain.extend_from_slice(record.payload);
                    }
                    if send.is_none() { Then::Got } else { Then::Again }
                }
                ConnectionState::EncodeTlsData(mut e) => {
                    let at = outgoing.len();
                    let n = loop {
                        match e.encode(&mut outgoing[at..]) {
                            Ok(n) => break n,
                            Err(EncodeError::InsufficientSize(InsufficientSizeError { required_size })) => {
                                outgoing.resize(at + required_size, 0);
                            }
                            Err(e) => return Err(format!("TLS: {e}")),
                        }
                    };
                    outgoing.truncate(at + n);
                    Then::Again
                }
                ConnectionState::TransmitTlsData(t) => {
                    io.write(outgoing).await?;
                    outgoing.clear();
                    t.done();
                    Then::Again
                }
                ConnectionState::BlockedHandshake => Then::Read,
                ConnectionState::WriteTraffic(mut w) => {
                    *ready = true;
                    match send.take() {
                        Some(data) => {
                            let mut sealed = vec![0; data.len() + 1024];
                            let n = loop {
                                match w.encrypt(data, &mut sealed) {
                                    Ok(n) => break n,
                                    Err(EncryptError::InsufficientSize(InsufficientSizeError { required_size })) => {
                                        sealed.resize(required_size, 0);
                                    }
                                    Err(e) => return Err(format!("TLS: {e}")),
                                }
                            };
                            io.write(&sealed[..n]).await?;
                            Then::Sent
                        }
                        None => Then::Read,
                    }
                }
                ConnectionState::PeerClosed | ConnectionState::Closed => {
                    *ended = true;
                    Then::Ended
                }
                _ => return Err(String::from("TLS: unexpected state")),
            };
            if discard > 0 {
                incoming.copy_within(discard..*used, 0);
                *used -= discard;
            }
            match then {
                Then::Again => {}
                Then::Sent | Then::Got => return Ok(()),
                // the end: the caller sees it
                Then::Ended if send.is_none() => return Ok(()),
                Then::Ended => return Err(String::from("The server closed the connection")),
                Then::Read => {
                    if *used == incoming.len() {
                        if incoming.len() >= TLS_IN_MAX {
                            return Err(String::from("TLS: record too large"));
                        }
                        incoming.resize(incoming.len() + 16 * 1024, 0);
                    }
                    let n = io.read(&mut incoming[*used..]).await?;
                    if n == 0 {
                        if !*ready {
                            return Err(String::from("The server closed the connection during the TLS handshake"));
                        }
                        // without close_notify: the framing tells a cut answer
                        *ended = true;
                        if send.is_none() {
                            return Ok(());
                        }
                        return Err(String::from("The server closed the connection"));
                    }
                    *used += n;
                }
            }
        }
    }
}

impl<I: Io> Stream for Tls<'_, I> {
    async fn send(&mut self, data: &[u8]) -> Result<(), String> {
        self.drive(Some(data)).await
    }

    async fn receive(&mut self, to: &mut Vec<u8>) -> Result<bool, String> {
        while self.plain.is_empty() && !self.ended {
            self.drive(None).await?;
        }
        let had = !self.plain.is_empty();
        to.append(&mut self.plain);
        Ok(had || !self.ended)
    }
}

/// rustls' error for the user: a certificate's in words.
fn tls_error(e: &rustls::Error) -> String {
    use rustls::{CertificateError, Error};
    match e {
        Error::InvalidCertificate(c) => match c {
            CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                String::from("The server's certificate has expired (or the clock is wrong)")
            }
            CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
                String::from("The server's certificate isn't valid yet (or the clock is wrong)")
            }
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
                String::from("The server's certificate is for another name")
            }
            CertificateError::UnknownIssuer => String::from("The server's certificate isn't trusted"),
            _ => format!("The server's certificate was refused ({c:?})"),
        },
        Error::FailedToGetCurrentTime => String::from("The clock isn't set: certificates can't be checked"),
        other => format!("TLS: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::VecDeque;

    /// A connection that answers from `answers`, one a connection, a few
    /// bytes a read, and keeps what was written.
    struct Fake {
        answers: VecDeque<&'static [u8]>,
        sent: Vec<(String, Vec<u8>)>,
    }

    struct FakeIo<'a> {
        net: &'a mut Fake,
        answer: &'static [u8],
    }

    impl Io for FakeIo<'_> {
        async fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
            let n = self.answer.len().min(buf.len()).min(7);
            buf[..n].copy_from_slice(&self.answer[..n]);
            self.answer = &self.answer[n..];
            Ok(n)
        }
        async fn write(&mut self, data: &[u8]) -> Result<(), String> {
            self.net.sent.last_mut().unwrap().1.extend_from_slice(data);
            Ok(())
        }
    }

    impl Net for Fake {
        type Io<'a> = FakeIo<'a>;
        async fn connect(&mut self, host: &str, port: u16) -> Result<FakeIo<'_>, String> {
            let answer = self.answers.pop_front().ok_or_else(|| format!("Couldn't connect to {host}"))?;
            self.sent.push((format!("{host}:{port}"), Vec::new()));
            Ok(FakeIo { net: self, answer })
        }
    }

    /// Polls `f` to its end (the fake never waits).
    fn run<F: core::future::Future>(f: F) -> F::Output {
        use core::task::{Context, Poll, RawWaker, RawWakerVTable, Waker};
        fn raw() -> RawWaker {
            RawWaker::new(core::ptr::null(), &VTABLE)
        }
        static VTABLE: RawWakerVTable = RawWakerVTable::new(|_| raw(), |_| {}, |_| {}, |_| {});
        let waker = unsafe { Waker::from_raw(raw()) };
        let mut cx = Context::from_waker(&waker);
        let mut f = core::pin::pin!(f);
        loop {
            if let Poll::Ready(r) = f.as_mut().poll(&mut cx) {
                return r;
            }
        }
    }

    fn req(method: &str, url: &str, body: &[u8]) -> Request {
        Request {
            method: method.into(),
            url: url.into(),
            body: body.to_vec(),
            ..Request::default()
        }
    }

    #[test]
    fn follows_redirects() {
        let mut net = Fake {
            answers: VecDeque::from([
                &b"HTTP/1.1 302 Found\r\nLocation: /b\r\nContent-Length: 0\r\n\r\n"[..],
                &b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nX-Y: z\r\n\r\nhi"[..],
            ]),
            sent: Vec::new(),
        };
        let r = run(fetch(&mut net, None, &req("POST", "http://h:81/a", b"data"))).unwrap();
        assert_eq!((r.status, r.url.as_str(), r.body.as_slice()), (200, "http://h:81/b", &b"hi"[..]));
        assert_eq!(r.header("x-y"), Some("z"));
        assert_eq!(net.sent[0].0, "h:81");
        assert!(net.sent[0].1.starts_with(b"POST /a HTTP/1.1\r\n") && net.sent[0].1.ends_with(b"\r\n\r\ndata"));
        // the POST goes on as a GET without its body
        assert!(net.sent[1].1.starts_with(b"GET /b HTTP/1.1\r\n") && net.sent[1].1.ends_with(b"\r\n\r\n"));
    }

    #[test]
    fn says_why() {
        let mut net = Fake {
            answers: VecDeque::new(),
            sent: Vec::new(),
        };
        assert_eq!(run(fetch(&mut net, None, &req("GET", "http://h/", b""))), Err("Couldn't connect to h".into()));
        assert_eq!(
            run(fetch(&mut net, None, &req("GET", "https://h/", b""))),
            Err("HTTPS isn't available here".into())
        );
        let loops = [&b"HTTP/1.1 301 Moved\r\nLocation: /\r\n\r\n"[..]; 6];
        let mut net = Fake {
            answers: VecDeque::from(loops),
            sent: Vec::new(),
        };
        assert_eq!(run(fetch(&mut net, None, &req("GET", "http://h/", b""))), Err("Too many redirects".into()));
    }
}
