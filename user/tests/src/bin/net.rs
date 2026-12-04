//! The kernel's connections (docs/plan.md, step 11): random bytes; a host not there; a port
//! nobody listens at; an HTTP GET over plain TCP, its answer read to the end; two connections
//! at once from two threads; the limit; the time a call waits counted.

#![no_std]
#![no_main]

use ferrite_sys::abi::Error;
use ferrite_sys::net::{self, Conn};
use ferrite_sys::thread::{self, STACK};
use ferrite_sys::{println, time_us};

ferrite_sys::entry!(main);

const HOST: &str = "example.com";

fn check(what: &str, ok: bool) -> bool {
    println!("net: {what}: {}", if ok { "ok" } else { "FAILED" });
    ok
}

/// `GET /` from `host`: the answer's first line's status and its bytes.
fn get(host: &str) -> Result<(u32, usize), Error> {
    let c = Conn::connect(host, 80, 0)?;
    let mut req = [0u8; 128];
    let mut n = 0;
    for part in ["GET / HTTP/1.1\r\nHost: ", host, "\r\nConnection: close\r\n\r\n"] {
        req[n..n + part.len()].copy_from_slice(part.as_bytes());
        n += part.len();
    }
    c.send(&req[..n], 0)?;
    let mut buf = [0u8; 4096];
    let (mut total, mut status) = (0, 0);
    loop {
        let got = c.recv(&mut buf, 0)?;
        if got == 0 {
            break;
        }
        if total == 0 && got >= 12 {
            // "HTTP/1.1 200"
            status = buf[9..12].iter().fold(0, |s, &d| s * 10 + u32::from(d.wrapping_sub(b'0')));
        }
        total += got;
    }
    Ok((status, total))
}

extern "C" fn getter(_: u32, _: u32) -> ! {
    thread::exit(match get(HOST) {
        Ok((200, _)) => 0,
        Ok((s, _)) => s as i32,
        Err(e) => e as i32,
    })
}

fn main() -> i32 {
    let mut a = [0u8; 300];
    let mut b = [0u8; 300];
    let mut ok = check("random", net::random(&mut a).is_ok() && net::random(&mut b).is_ok() && a != b);
    let t0 = time_us();
    let r = Conn::connect("no-such-host.invalid", 80, 0).err();
    println!("net: no such host: {r:?} in {} ms", (time_us() - t0) / 1000);
    ok &= check("no such host", r == Some(Error::NoHost));
    let t0 = time_us();
    let r = get(HOST);
    println!("net: GET {HOST}: {r:?} in {} ms", (time_us() - t0) / 1000);
    ok &= check("a GET", matches!(r, Ok((200, n)) if n > 500));
    // a port nobody answers at (dropped, not refused): its time
    let t0 = time_us();
    let r = Conn::connect(HOST, 81, 1500).err();
    let took = (time_us() - t0) / 1000;
    println!("net: port 81: {r:?} in {took} ms");
    ok &= check("timed out", r == Some(Error::TimedOut) && (1400..2500).contains(&took));
    // two at once, in threads
    let t0 = time_us();
    let ts = [thread::spawn_raw(getter, 0, 0, STACK), thread::spawn_raw(getter, 0, 0, STACK)];
    let codes = ts.map(|t| t.map_or(-1, |t| thread::join(t).unwrap_or(-1)));
    println!("net: two at once: {codes:?} in {} ms", (time_us() - t0) / 1000);
    ok &= check("two threads", codes == [0, 0]);
    // the limit: four a process (the kernel's six free again: those closed linger up to 1 s)
    ferrite_sys::sleep_us(1_500_000);
    let held: [Result<Conn, Error>; 5] = core::array::from_fn(|_| Conn::connect(HOST, 80, 0));
    let made = held.iter().filter(|c| c.is_ok()).count();
    ok &= check("four at most", made == 4 && held[4].as_ref().err() == Some(&Error::TooMany));
    drop(held);
    ok &= check("closed: more again", Conn::connect(HOST, 80, 0).is_ok());
    println!("net: {}", if ok { "all ok" } else { "something FAILED" });
    if ok { 0 } else { 1 }
}
