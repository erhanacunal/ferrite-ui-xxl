//! A process's threads (docs/plan.md, step 11): four that count under a lock, yielding while
//! they hold it (so the others wait for it), joined with their codes; one that sleeps; a wait
//! that times out, one refused, one woken by another thread; a detached one; slots used again;
//! the time a turn takes from one thread to another and back. On two cores (docs/threads.md,
//! step 11): two threads' work at once in the time of one's, counting by atomics and under a
//! lock fought over, pages mapped and unmapped by two threads at once.

#![no_std]
#![no_main]

use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicU32, Ordering};

use ferrite_sys::abi::{Error, prot};
use ferrite_sys::thread::{self, Lock, STACK};
use ferrite_sys::{println, time_us};

ferrite_sys::entry!(main);

/// A count only the lock's holder changes.
struct Counted(UnsafeCell<u32>);
// SAFETY: changed under `LOCK` only.
unsafe impl Sync for Counted {}

static LOCK: Lock = Lock::new();
static COUNT: Counted = Counted(UnsafeCell::new(0));
static WORD: AtomicU32 = AtomicU32::new(0);
static PING: AtomicU32 = AtomicU32::new(0);

const ROUNDS: u32 = 10_000;

static ADDED: AtomicU32 = AtomicU32::new(0);
static FOUGHT: Lock = Lock::new();
static FOUGHT_COUNT: Counted = Counted(UnsafeCell::new(0));

/// `n` rounds of a computation: its low bits the code.
extern "C" fn work(n: u32, _: u32) -> ! {
    let mut x = 1u32;
    for _ in 0..n {
        x = core::hint::black_box(x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223));
    }
    thread::exit((x & 0x7F) as i32)
}

extern "C" fn adder(n: u32, _: u32) -> ! {
    for _ in 0..n {
        ADDED.fetch_add(1, Ordering::Relaxed);
    }
    thread::exit(0)
}

/// `n` counts under `FOUGHT`, never yielding: the other core's thread waits for it in the
/// kernel, or spins past it.
extern "C" fn fighter(n: u32, _: u32) -> ! {
    for _ in 0..n {
        FOUGHT.lock();
        // SAFETY: under the lock.
        unsafe { *FOUGHT_COUNT.0.get() += 1 };
        FOUGHT.unlock();
    }
    thread::exit(0)
}

/// A page at `at` mapped, written, read back and unmapped `n` times: how many went wrong.
extern "C" fn mapper(n: u32, at: u32) -> ! {
    let mut wrong = 0;
    for i in 0..n {
        if ferrite_sys::map(at as usize, 4096, prot::WRITE).is_err() {
            wrong += 1;
            continue;
        }
        let w = at as *mut u32;
        // SAFETY: the page just mapped, this thread's alone.
        unsafe {
            w.write_volatile(i);
            wrong += (w.read_volatile() != i) as i32;
        }
        wrong += ferrite_sys::unmap(at as usize, 4096).is_err() as i32;
    }
    thread::exit(wrong)
}

extern "C" fn counter(n: u32, id: u32) -> ! {
    for i in 0..n {
        LOCK.lock();
        // SAFETY: under the lock.
        let v = unsafe { *COUNT.0.get() };
        if i % 100 == 0 {
            // (the lock held while others run: they wait for it)
            ferrite_sys::yield_now();
        }
        // SAFETY: under the lock.
        unsafe { *COUNT.0.get() = v + 1 };
        LOCK.unlock();
    }
    thread::exit(id as i32 * 10)
}

extern "C" fn sleeper(us: u32, code: u32) -> ! {
    ferrite_sys::sleep_us(u64::from(us));
    thread::exit(code as i32)
}

extern "C" fn waker(us: u32, _: u32) -> ! {
    ferrite_sys::sleep_us(u64::from(us));
    WORD.store(1, Ordering::Release);
    thread::wake(&WORD, 1);
    thread::exit(0)
}

/// Answers each ping (an odd `PING`) with a pong (even).
extern "C" fn ponger(_: u32, _: u32) -> ! {
    for i in 0..ROUNDS {
        let ping = 2 * i + 1;
        while PING.load(Ordering::Acquire) != ping {
            let _ = thread::wait(&PING, 2 * i, None);
        }
        PING.store(ping + 1, Ordering::Release);
        thread::wake(&PING, 1);
    }
    thread::exit(0)
}

fn check(what: &str, ok: bool) -> bool {
    println!("threads: {what}: {}", if ok { "ok" } else { "FAILED" });
    ok
}

fn main() -> i32 {
    let mut ok = check("the first is 0", thread::id() == 0);
    // four counting under the lock
    let t0 = time_us();
    let tids: [u32; 4] = core::array::from_fn(|i| thread::spawn_raw(counter, 2000, i as u32 + 1, STACK).unwrap_or(0));
    let codes: [i32; 4] = core::array::from_fn(|i| thread::join(tids[i]).unwrap_or(-1));
    // SAFETY: the counters have ended.
    let count = unsafe { *COUNT.0.get() };
    println!("threads: {tids:?} counted {count} in {} us, codes {codes:?}", time_us() - t0);
    ok &= check("counted under the lock", count == 8000 && codes == [10, 20, 30, 40]);
    // one that sleeps
    let t0 = time_us();
    let s = thread::spawn_raw(sleeper, 50_000, 5, STACK).unwrap_or(0);
    let code = thread::join(s);
    let took = time_us() - t0;
    ok &= check("a sleeper joined", code == Ok(5) && (50_000..80_000).contains(&took));
    // waits
    let t0 = time_us();
    let r = thread::wait(&WORD, 0, Some(20_000));
    let took = time_us() - t0;
    ok &= check("a wait timed out", r == Err(Error::TimedOut) && (20_000..40_000).contains(&took));
    ok &= check("a wait refused", thread::wait(&WORD, 7, None) == Err(Error::Again));
    let w = thread::spawn_raw(waker, 10_000, 0, STACK).unwrap_or(0);
    while WORD.load(Ordering::Acquire) == 0 {
        let _ = thread::wait(&WORD, 0, None);
    }
    ok &= check("a wait woken", thread::join(w) == Ok(0));
    // detached: never joined, its slot free again; slots used again and again
    let d = thread::spawn_raw(sleeper, 1_000, 9, STACK).unwrap_or(0);
    ok &= check("detached", thread::detach(d).is_ok() && thread::join(d).is_err());
    let mut again = true;
    for _ in 0..100 {
        let t = thread::spawn_raw(sleeper, 0, 3, 16 * 1024);
        again &= t.is_ok_and(|t| thread::join(t) == Ok(3));
    }
    ok &= check("100 one after another", again);
    // as many as it may have
    let mut many = [0u32; 40];
    let mut n = 0;
    while n < many.len() {
        match thread::spawn_raw(sleeper, 20_000, 1, 16 * 1024) {
            Ok(t) => many[n] = t,
            Err(_) => break,
        }
        n += 1;
    }
    let joined = many[..n].iter().all(|&t| thread::join(t) == Ok(1));
    println!("threads: {n} at once");
    ok &= check("the most at once", (30..=31).contains(&n) && joined);
    ok &= check("a stack too large refused", thread::spawn_raw(sleeper, 0, 0, 1 << 20).is_err());
    // two at once: in about the time of one, on two cores
    const WORK: u32 = 20_000_000;
    let t0 = time_us();
    let one = thread::spawn_raw(work, WORK, 0, STACK).and_then(thread::join);
    let alone = time_us() - t0;
    let t0 = time_us();
    let pair = [0, 1].map(|_| thread::spawn_raw(work, WORK, 0, STACK).unwrap_or(0));
    let codes = pair.map(|t| thread::join(t));
    let both = time_us() - t0;
    println!("threads: work alone {alone} us, two at once {both} us");
    ok &= check("two at once", one.is_ok() && codes == [one, one] && both * 2 < alone * 3);
    let tids = [0; 4].map(|_| thread::spawn_raw(adder, 250_000, 0, STACK).unwrap_or(0));
    let joined = tids.iter().all(|&t| thread::join(t) == Ok(0));
    ok &= check("counted by atomics", joined && ADDED.load(Ordering::Relaxed) == 1_000_000);
    let t0 = time_us();
    let tids = [0; 2].map(|_| thread::spawn_raw(fighter, 100_000, 0, STACK).unwrap_or(0));
    let joined = tids.iter().all(|&t| thread::join(t) == Ok(0));
    // SAFETY: the fighters have ended.
    let count = unsafe { *FOUGHT_COUNT.0.get() };
    println!("threads: a lock fought over: {count} in {} us", time_us() - t0);
    ok &= check("counted under a lock fought over", joined && count == 200_000);
    let tids = [0x3000_0000, 0x3000_1000].map(|at| thread::spawn_raw(mapper, 2_000, at, STACK).unwrap_or(0));
    let codes = tids.map(|t| thread::join(t));
    ok &= check("mapped and unmapped by two at once", codes == [Ok(0), Ok(0)]);
    // a turn from one to the other and back
    let p = thread::spawn_raw(ponger, 0, 0, STACK).unwrap_or(0);
    let t0 = time_us();
    for i in 0..ROUNDS {
        PING.store(2 * i + 1, Ordering::Release);
        thread::wake(&PING, 1);
        while PING.load(Ordering::Acquire) != 2 * i + 2 {
            let _ = thread::wait(&PING, 2 * i + 1, None);
        }
    }
    let us = time_us() - t0;
    ok &= check("ping-pong", thread::join(p) == Ok(0));
    println!("threads: a round trip between two threads {} ns", us * 1000 / u64::from(ROUNDS));
    println!("threads: {}", if ok { "all ok" } else { "something FAILED" });
    if ok { 0 } else { 1 }
}
