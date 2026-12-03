//! The host's network for `Ferrite.Http` (`fr run`, `fr sim`): each
//! request on a thread of its own, std's sockets under `ferrite_net`'s
//! client (HTTPS by the same rustls as the boards'); the outcomes kept for
//! the loop that runs the processes ([`take`]), which [`on_done`] wakes.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use ferrite_net::client::{self, Io, Net};
use ferrite_net::{Outcome, Request};

/// An outcome come for process `pid`'s request `id`.
pub struct Done {
    pub pid: u32,
    pub id: u32,
    pub outcome: Outcome,
}

static DONE: Mutex<Vec<Done>> = Mutex::new(Vec::new());
type Notify = Box<dyn Fn() + Send + Sync>;
static NOTIFY: Mutex<Option<Notify>> = Mutex::new(None);

/// `f` called (from a request's thread) whenever an outcome comes.
pub fn on_done(f: Notify) {
    *NOTIFY.lock().unwrap() = Some(f);
}

/// Process `pid`'s request `id` sent; its outcome comes by [`take`].
pub fn start(pid: u32, id: u32, request: Request) {
    std::thread::spawn(move || {
        let outcome = fetch(&request);
        DONE.lock().unwrap().push(Done { pid, id, outcome });
        if let Some(f) = NOTIFY.lock().unwrap().as_ref() {
            f();
        }
    });
}

/// The outcomes come since (`pid`: only that process's).
pub fn take(pid: Option<u32>) -> Vec<Done> {
    let mut all = DONE.lock().unwrap();
    let (mine, rest) = std::mem::take(&mut *all).into_iter().partition(|d| pid.is_none_or(|p| d.pid == p));
    *all = rest;
    mine
}

/// `fr run`'s system: the network alone.
pub struct NetOnly;

pub static NET_ONLY: NetOnly = NetOnly;

impl ferrite_vm::System for NetOnly {
    fn start(&self, _: &str) -> Option<u32> {
        None
    }
    fn front(&self, _: u32) -> bool {
        false
    }
    fn home(&self) {}
    fn recents(&self) {}
    fn http_start(&self, pid: u32, id: u32, request: Request) -> bool {
        start(pid, id, request);
        true
    }
}

/// `request` done here, on this thread.
pub fn fetch(request: &Request) -> Outcome {
    let ms = if request.timeout_ms == 0 { ferrite_net::TIMEOUT_MS } else { request.timeout_ms };
    let mut net = StdNet {
        deadline: Instant::now() + Duration::from_millis(u64::from(ms)),
    };
    block_on(client::fetch(&mut net, Some(tls()), request))
}

fn tls() -> &'static Arc<client::ClientConfig> {
    static TLS: OnceLock<Arc<client::ClientConfig>> = OnceLock::new();
    TLS.get_or_init(|| {
        client::tls_config(|| SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).ok().map(|d| d.as_secs()))
    })
}

/// std's sockets, every wait bounded by the request's deadline.
struct StdNet {
    deadline: Instant,
}

impl StdNet {
    fn left(&self) -> Result<Duration, String> {
        let left = self.deadline.saturating_duration_since(Instant::now());
        if left.is_zero() { Err(String::from("Timed out")) } else { Ok(left) }
    }
}

struct StdIo<'a> {
    net: &'a StdNet,
    socket: TcpStream,
}

impl Net for StdNet {
    type Io<'a> = StdIo<'a>;

    async fn connect(&mut self, host: &str, port: u16) -> Result<StdIo<'_>, String> {
        let addrs: Vec<_> = (host, port)
            .to_socket_addrs()
            .map_err(|_| format!("Couldn't find host {host}"))?
            .collect();
        let mut last = format!("Couldn't find host {host}");
        for a in addrs {
            match TcpStream::connect_timeout(&a, self.left()?) {
                Ok(socket) => return Ok(StdIo { net: self, socket }),
                Err(e) => last = connect_error(host, &e),
            }
        }
        Err(last)
    }
}

impl Io for StdIo<'_> {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        self.socket.set_read_timeout(Some(self.net.left()?)).map_err(|e| e.to_string())?;
        self.socket.read(buf).map_err(|e| io_error(&e))
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), String> {
        self.socket.set_write_timeout(Some(self.net.left()?)).map_err(|e| e.to_string())?;
        self.socket.write_all(data).map_err(|e| io_error(&e))
    }

    async fn close(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
    }
}

fn connect_error(host: &str, e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        ConnectionRefused => format!("{host} refused the connection"),
        TimedOut | WouldBlock => String::from("Timed out"),
        _ => format!("Couldn't connect to {host}: {e}"),
    }
}

fn io_error(e: &std::io::Error) -> String {
    use std::io::ErrorKind::*;
    match e.kind() {
        TimedOut | WouldBlock => String::from("Timed out"),
        ConnectionReset | ConnectionAborted => String::from("The server closed the connection"),
        _ => e.to_string(),
    }
}

/// Polls `f` to its end: everything under it blocks rather than waits.
fn block_on<F: Future>(f: F) -> F::Output {
    use std::task::{Context, Poll, Waker};
    let mut cx = Context::from_waker(Waker::noop());
    let mut f = std::pin::pin!(f);
    loop {
        if let Poll::Ready(r) = f.as_mut().poll(&mut cx) {
            return r;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A server on this machine that answers each connection with the
    /// next of `answers` once it has read a request's head.
    fn serve(answers: Vec<&'static str>) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let t = std::thread::spawn(move || {
            let mut got = Vec::new();
            for a in answers {
                let (mut s, _) = l.accept().unwrap();
                let mut req = Vec::new();
                let mut buf = [0; 1024];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    let n = s.read(&mut buf).unwrap();
                    req.extend_from_slice(&buf[..n]);
                }
                got.push(String::from_utf8_lossy(&req).into_owned());
                s.write_all(a.as_bytes()).unwrap();
            }
            got
        });
        (port, t)
    }

    #[test]
    fn fetches_from_a_server() {
        let (port, server) = serve(vec![
            "HTTP/1.1 301 Moved\r\nLocation: /two\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
        ]);
        let r = fetch(&Request {
            method: "GET".into(),
            url: format!("http://127.0.0.1:{port}/one"),
            ..Request::default()
        })
        .unwrap();
        assert_eq!((r.status, r.body.as_slice()), (200, &b"hello"[..]));
        assert_eq!(r.url, format!("http://127.0.0.1:{port}/two"));
        let got = server.join().unwrap();
        assert!(got[0].starts_with("GET /one HTTP/1.1\r\n"));
        assert!(got[1].starts_with("GET /two HTTP/1.1\r\n"));
    }

    /// A real server's certificate checked (needs the internet).
    #[test]
    #[ignore]
    fn fetches_over_https() {
        let r = fetch(&Request {
            method: "GET".into(),
            url: "https://example.com/".into(),
            ..Request::default()
        })
        .unwrap();
        assert_eq!(r.status, 200);
        assert!(String::from_utf8_lossy(&r.body).contains("Example Domain"));
        let e = fetch(&Request {
            method: "GET".into(),
            url: "https://expired.badssl.com/".into(),
            ..Request::default()
        });
        assert!(e.is_err_and(|e| e.contains("expired")));
    }

    #[test]
    fn says_why_not() {
        // nothing listens there
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        drop(l);
        let e = fetch(&Request {
            method: "GET".into(),
            url: format!("http://127.0.0.1:{port}/"),
            ..Request::default()
        });
        assert!(e.is_err_and(|e| e.contains("127.0.0.1")));
        // an answer that never comes
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let t0 = Instant::now();
        let e = fetch(&Request {
            method: "GET".into(),
            url: format!("http://127.0.0.1:{port}/"),
            timeout_ms: 300,
            ..Request::default()
        });
        assert_eq!(e, Err(String::from("Timed out")));
        assert!(t0.elapsed() < Duration::from_secs(5));
        drop(l);
    }
}
