//! `Ferrite.Http` in the process (docs/plan.md, step 11): each request on a thread of its own
//! running `ferrite_net`'s fetch (HTTPS by rustls, here) over the kernel's connections
//! (`ferrite_sys::net`); its outcome left for the looper, which the thread wakes
//! (`ferrite_sys::net::poke`). The VM's `HttpStart` / `HttpCancel` never reach the kernel:
//! [`intercept`] answers them.

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::future::Future;
use core::pin::pin;
use core::task::{Context, Poll, Waker};

use ferrite_abi::msg::{Answer, Call};
use ferrite_net::client::{ClientConfig, Io, Net};
use ferrite_net::{Outcome, Request};
use ferrite_sys::abi::Error;
use ferrite_sys::net::Conn;
use ferrite_sys::thread::Lock;

/// A request's thread's stack (rustls' handshake: certificates checked, keys made).
const STACK: usize = 256 * 1024;

/// What the threads and the looper share, under a lock.
struct Shared {
    /// outcomes the looper hasn't taken: (id, outcome)
    done: Vec<(u32, Outcome)>,
    /// requests the app no longer waits for
    cancelled: Vec<u32>,
    tls: Option<Arc<ClientConfig>>,
}

struct Guarded(UnsafeCell<Shared>, Lock);

// SAFETY: the value is touched under the lock only (`with`).
unsafe impl Sync for Guarded {}

static SHARED: Guarded = Guarded(UnsafeCell::new(Shared { done: Vec::new(), cancelled: Vec::new(), tls: None }), Lock::new());

fn with<R>(f: impl FnOnce(&mut Shared) -> R) -> R {
    SHARED.1.lock();
    // SAFETY: under the lock.
    let r = f(unsafe { &mut *SHARED.0.get() });
    SHARED.1.unlock();
    r
}

/// The answer to `bytes` (a `msg::Call`) if it is the VM's HTTP, done here.
pub fn intercept(bytes: &[u8]) -> Option<Vec<u8>> {
    // (the tags of HttpStart and HttpCancel: no decoding of the others)
    if !matches!(bytes.first(), Some(20 | 21)) {
        return None;
    }
    Some(match Call::decode(bytes)? {
        Call::HttpStart(id, request) => Answer::Bool(start(id, request)).encode(),
        Call::HttpCancel(id) => {
            with(|s| {
                s.done.retain(|d| d.0 != id);
                if s.cancelled.len() >= 64 {
                    s.cancelled.remove(0);
                }
                s.cancelled.push(id);
            });
            Answer::Unit.encode()
        }
        _ => return None,
    })
}

/// The outcomes come since the last look.
pub fn take() -> Vec<(u32, Outcome)> {
    with(|s| core::mem::take(&mut s.done))
}

struct Job {
    id: u32,
    request: Request,
}

fn start(id: u32, request: Request) -> bool {
    let job = Box::into_raw(Box::new(Job { id, request }));
    match ferrite_sys::thread::spawn_raw(worker, job as u32, 0, STACK) {
        Ok(tid) => {
            let _ = ferrite_sys::thread::detach(tid);
            true
        }
        Err(_) => {
            // SAFETY: the thread never started: the box is still ours.
            drop(unsafe { Box::from_raw(job) });
            false
        }
    }
}

extern "C" fn worker(job: u32, _: u32) -> ! {
    // SAFETY: the box `start` gave this thread.
    let job = unsafe { Box::from_raw(job as *mut Job) };
    let tls = with(|s| s.tls.clone()).unwrap_or_else(|| {
        let c = ferrite_net::client::tls_config(unix_seconds);
        with(|s| s.tls.get_or_insert(c).clone())
    });
    let ms = match job.request.timeout_ms {
        0 => ferrite_net::TIMEOUT_MS,
        ms => ms,
    };
    let t0 = ferrite_sys::time_us();
    let mut net = Calls { deadline: t0 + u64::from(ms) * 1000 };
    let outcome = block_on(ferrite_net::client::fetch(&mut net, Some(&tls), &job.request));
    let took = (ferrite_sys::time_us() - t0) / 1000;
    let r = &job.request;
    match &outcome {
        Ok(a) => ferrite_sys::println!("http {} {} {}: {} bytes, {took} ms", r.method, a.url, a.status, a.body.len()),
        Err(e) => ferrite_sys::println!("http {} {}: {e} ({took} ms)", r.method, r.url),
    }
    let id = job.id;
    let wanted = with(|s| match s.cancelled.iter().position(|&c| c == id) {
        Some(i) => {
            s.cancelled.remove(i);
            false
        }
        None => {
            s.done.push((id, outcome));
            true
        }
    });
    if wanted {
        ferrite_sys::net::poke();
    }
    ferrite_sys::thread::exit(0)
}

/// The wall clock in Unix seconds, for the certificates' dates.
fn unix_seconds() -> Option<u64> {
    // 2000-01-01 in Unix seconds
    const UNIX_2000: i64 = 946_684_800;
    let us = ferrite_sys::time_us() as i64 + ferrite_sys::clocks().wall_offset_us;
    u64::try_from(us / 1_000_000 + UNIX_2000).ok()
}

/// A future run to its end: every call it awaits is the kernel's, done when it returns.
fn block_on<F: Future>(f: F) -> F::Output {
    let mut f = pin!(f);
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
            return v;
        }
        ferrite_sys::yield_now();
    }
}

/// The kernel's connections for the fetch, each call bounded by what is left of the
/// request's time.
struct Calls {
    deadline: u64,
}

impl Calls {
    fn left(deadline: u64) -> Result<u32, String> {
        match deadline.checked_sub(ferrite_sys::time_us()) {
            Some(us) if us >= 1000 => Ok((us / 1000).min(u64::from(u32::MAX)) as u32),
            _ => Err(String::from("Timed out")),
        }
    }
}

fn why(e: Error, host: &str) -> String {
    match e {
        Error::NoHost => format!("Couldn't find host {host}"),
        Error::Refused => format!("{host} refused the connection"),
        Error::Unreachable => format!("No route to {host}"),
        Error::TimedOut => String::from("Timed out"),
        Error::NoNetwork => String::from("Not connected to a network"),
        Error::NotPermitted => String::from("Not permitted: the app hasn't the internet permission"),
        Error::TooMany => String::from("Too many connections at once"),
        Error::Closed => String::from("The server closed the connection"),
        e => format!("Couldn't connect to {host} ({e:?})"),
    }
}

struct CallIo {
    conn: Conn,
    deadline: u64,
}

impl Net for Calls {
    type Io<'a> = CallIo;

    async fn connect(&mut self, host: &str, port: u16) -> Result<CallIo, String> {
        let ms = Calls::left(self.deadline)?;
        let conn = Conn::connect(host, port, ms).map_err(|e| why(e, host))?;
        Ok(CallIo { conn, deadline: self.deadline })
    }
}

impl Io for CallIo {
    async fn read(&mut self, buf: &mut [u8]) -> Result<usize, String> {
        let ms = Calls::left(self.deadline)?;
        self.conn.recv(buf, ms).map_err(|e| why(e, ""))
    }

    async fn write(&mut self, data: &[u8]) -> Result<(), String> {
        let ms = Calls::left(self.deadline)?;
        self.conn.send(data, ms).map_err(|e| why(e, ""))
    }
}
