//! The plasma's natives (`PlasmaDemo.Native`'s `extern` methods): the picture filled, and a
//! few that try what a native may do (strings, floats, an exception; the program's methods
//! and fields, an exception caught or let through, objects kept while the VM collects; the
//! C library's function, the process's heap), and what it mustn't (fault, never return: the
//! kernel ends the process).

#![no_std]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use ferrite_ndk::{CallError, Env, Ref, Word, thread};

#[global_allocator]
static HEAP: ferrite_ndk::Allocator = ferrite_ndk::Allocator;

unsafe extern "C" {
    /// The C library's (`c/shade`, libshade.so): `a` and `b` mixed, `t` of 255 of `b`.
    fn shade_mix(a: u32, b: u32, t: i32) -> u32;
}

/// `static extern void Fill(int[] pixels, int width, int height, int t, int[] palette,
/// int[] sine, float scale)`: the plasma at time `t` into `pixels` (`width` x `height`),
/// its colours `palette`'s (256), its waves `sine`'s (256 steps of 0..=255).
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Fill(
    env: &mut Env,
    pixels: Ref,
    width: i32,
    height: i32,
    t: i32,
    palette: Ref,
    sine: Ref,
    scale: f32,
) {
    let (Some(px), Some(pal), Some(sin)) = (env.ints(pixels), env.ints(palette), env.ints(sine)) else {
        return env.throw("Fill: an array missing");
    };
    let (w, h) = (width.max(0) as usize, height.max(0) as usize);
    if px.len() < w * h || pal.len() < 256 || sin.len() < 256 {
        return env.throw("Fill: an array too short");
    }
    let s = |i: i32| sin[(i & 255) as usize];
    for y in 0..h {
        let ys = (y as f32 * scale) as i32;
        let row = &mut px[y * w..][..w];
        let (a, b) = (s(ys * 2 - t * 2), ys * ys);
        for (x, p) in row.iter_mut().enumerate() {
            let xs = (x as f32 * scale) as i32;
            let v = s(xs * 3 + t) + a + s((xs + ys) * 2 + t) + s(((xs * xs + b) >> 6) + t * 3);
            *p = pal[((v >> 2) + t) as usize & 255];
        }
    }
}

/// `static extern string Greet(string name)`: a string made here.
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Greet(env: &mut Env, name: Ref) -> Ref {
    let mut buf = [0u8; 160];
    let mut n = 0;
    let who = env.text(name).unwrap_or("nobody");
    for part in ["Hello, ", who, ", from a native library"] {
        for &b in part.as_bytes() {
            if n < buf.len() {
                buf[n] = b;
                n += 1;
            }
        }
    }
    // (cut at a character's start)
    while core::str::from_utf8(&buf[..n]).is_err() {
        n -= 1;
    }
    let text = core::str::from_utf8(&buf[..n]).unwrap_or("");
    env.new_string(text).unwrap_or(0)
}

/// `static extern float Average(float[] values)`.
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Average(env: &mut Env, values: Ref) -> f32 {
    match env.floats(values) {
        Some(v) if !v.is_empty() => v.iter().sum::<f32>() / v.len() as f32,
        _ => 0.0,
    }
}

/// `static extern int Checked(int v)`: `v`, or an exception when it is negative.
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Checked(env: &mut Env, v: i32) -> i32 {
    if v < 0 {
        env.throw("a negative number, refused by the native");
    }
    v
}

/// `static extern void Crash()`: writes where nothing is (the kernel ends the process).
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Crash(env: &mut Env) {
    env.log("Crash: writing to address 0");
    // SAFETY: none: the point is that the kernel stops this.
    unsafe { core::ptr::write_volatile(core::ptr::null_mut::<u32>(), 1) };
}

/// `static extern void Hang()`: never returns (the kernel stops the process: it doesn't look
/// at its mail).
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Hang(env: &mut Env) {
    env.log("Hang: spinning forever");
    loop {
        core::hint::spin_loop();
    }
}

/// `static extern string Visit(Program program)`: the program's methods and fields from here:
/// `Twice` (an int), `Name` (a string made here), `visits` read and written, `shape.Sides()`
/// (a virtual method: the receiver's class's), the C library's mix, a `Vec` on the heap.
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Visit(env: &mut Env, program: Ref) -> Ref {
    let mut out = String::new();
    let Some(cls) = env.class("PlasmaDemo.Program") else {
        env.throw("Visit: no class PlasmaDemo.Program");
        return 0;
    };
    let (twice, name) = (env.method(cls, "Twice"), env.method(cls, "Name"));
    if let Some(m) = twice {
        let r: Result<i32, _> = env.call(m, &[program, 21.word()]);
        let _ = write!(out, "Twice(21) {r:?}");
    }
    if let (Some(m), Some(s)) = (name, env.new_string("a native's")) {
        let r: Result<Ref, _> = env.call(m, &[program, s]);
        let _ = write!(out, ", Name {:?}", r.ok().and_then(|r| env.text(r)));
    }
    if let Some(f) = env.field(cls, "visits") {
        let v: i32 = env.get(program, f).unwrap_or(-1);
        env.set(program, f, v + 1);
        let _ = write!(out, ", visits {v} -> {}", env.get::<i32>(program, f).unwrap_or(-1));
    }
    let shape = env.field(cls, "shape").and_then(|f| env.get::<Ref>(program, f));
    let sides = env.class("PlasmaDemo.Shape").and_then(|c| env.method(c, "Sides"));
    if let (Some(shape), Some(m)) = (shape, sides) {
        let r: Result<i32, _> = env.call(m, &[shape]);
        let _ = write!(out, ", shape.Sides() {r:?}");
    }
    // SAFETY: the C library's function, as its source declares it.
    let mixed = unsafe { shade_mix(0xff00_0000, 0xffff_ffff, 128) };
    let squares: Vec<i32> = (1..=10).map(|i| i * i).collect();
    let _ = write!(out, ", mix {mixed:#010x}, squares {}", squares.iter().sum::<i32>());
    env.new_string(&out).unwrap_or(0)
}

/// `static extern int Guard(Program program, bool letThrough)`: calls `Fail`, which throws:
/// caught here (its message read, then cleared: 1), or let through (thrown on where this was
/// called).
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Guard(env: &mut Env, program: Ref, let_through: bool) -> i32 {
    let cls = env.class("PlasmaDemo.Program");
    let Some(fail) = cls.and_then(|c| env.method(c, "Fail")) else {
        return -1;
    };
    let Some(why) = env.new_string("thrown by the program, for a native") else {
        return -1;
    };
    match env.call::<()>(fail, &[program, why]) {
        Ok(()) => 0,
        Err(CallError::Threw(e)) if !let_through => {
            let message = env
                .class("Ferrite.Exception")
                .and_then(|c| env.field(c, "message"))
                .and_then(|f| env.get::<Ref>(e, f))
                .and_then(|m| env.text(m).map(String::from));
            env.log(&alloc::format!("Guard: caught \"{}\"", message.as_deref().unwrap_or("?")));
            env.clear();
            1
        }
        Err(_) => 2,
    }
}

/// `static extern int Churn(Program program, int n)`: `n` times an array made here and the
/// program's `Garbage` (which makes the VM collect): the string made first and every array
/// still there after (the VM keeps a native's handles). `n`, or -1 if one was lost.
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Churn(env: &mut Env, program: Ref, n: i32) -> i32 {
    let garbage = env.class("PlasmaDemo.Program").and_then(|c| env.method(c, "Garbage"));
    let (Some(garbage), Some(first)) = (garbage, env.new_string("made first")) else {
        return -1;
    };
    let mut arrays = Vec::new();
    for i in 0..n {
        let Some(a) = env.new_ints(1000) else { return -1 };
        if let Some(w) = env.ints(a) {
            w[0] = i;
        }
        arrays.push(a);
        if env.call::<()>(garbage, &[program, 4000.word()]).is_err() {
            return -1;
        }
    }
    // (each of its length; the last 16 by what they hold: an array is given in place once
    // between calls, 16 at most)
    let kept = arrays.iter().all(|&a| env.length(a) == Some(1000))
        && arrays.iter().enumerate().rev().take(16).all(|(i, &a)| env.ints(a).is_some_and(|w| w[0] == i as i32));
    if env.text(first) != Some("made first") || !kept {
        return -1;
    }
    n
}

// Threads (docs/plan.md, step 11): a native's own, beside the app's looper; they take turns
// on the process's core.

/// Primes found so far by the background thread, and whether it is done.
static PRIMES: AtomicI32 = AtomicI32::new(0);
static PRIMES_DONE: AtomicBool = AtomicBool::new(false);

/// `static extern int StartPrimes(int limit)`: a thread that counts the primes under `limit`
/// (by trial division: seconds of work) while the app goes on; its id, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_StartPrimes(_env: &mut Env, limit: i32) -> i32 {
    PRIMES.store(0, Ordering::Relaxed);
    PRIMES_DONE.store(false, Ordering::Relaxed);
    let worker = thread::spawn(move || {
        let t0 = ferrite_ndk::sys::time_us();
        let mut found = 0;
        for n in 2..limit.max(2) {
            if (2..).take_while(|d| d * d <= n).all(|d| n % d != 0) {
                found += 1;
                PRIMES.store(found, Ordering::Relaxed);
            }
        }
        PRIMES_DONE.store(true, Ordering::Release);
        ferrite_ndk::println!("primes: {found} under {limit} in {} ms (thread {})", (ferrite_ndk::sys::time_us() - t0) / 1000, thread::id());
    });
    // (nobody joins it: detached when the handle goes)
    worker.map_or(-1, |w| w.id() as i32)
}

/// `static extern int Primes()`: the primes found so far; negated once the thread is done.
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Primes(_env: &mut Env) -> i32 {
    let n = PRIMES.load(Ordering::Relaxed);
    if PRIMES_DONE.load(Ordering::Acquire) { -n } else { n }
}

/// `static extern int Counted(int threads, int each)`: `threads` threads each adding 1 `each`
/// times to a count under a lock (yielding now and then while they hold it), joined: the
/// count, or -1.
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_Counted(_env: &mut Env, threads: i32, each: i32) -> i32 {
    static COUNT: thread::Mutex<i32> = thread::Mutex::new(0);
    *COUNT.lock() = 0;
    let handles: Vec<_> = (0..threads)
        .map(|_| {
            thread::spawn(move || {
                for i in 0..each {
                    let mut c = COUNT.lock();
                    let v = *c;
                    if i % 50 == 0 {
                        thread::yield_now();
                    }
                    *c = v + 1;
                }
                thread::id()
            })
        })
        .collect();
    let mut ok = true;
    for h in handles {
        ok &= h.is_ok_and(|h| h.join().is_ok());
    }
    if ok { *COUNT.lock() } else { -1 }
}

/// `static extern void ThreadCrash()`: a thread of the native's writes where nothing is: the
/// process ends, as when its first thread does.
#[unsafe(no_mangle)]
pub extern "C" fn fr_PlasmaDemo_Native_ThreadCrash(env: &mut Env) {
    env.log("ThreadCrash: a thread writing to address 0");
    let _ = thread::spawn(|| {
        // SAFETY: none: the point is that the kernel stops this.
        unsafe { core::ptr::write_volatile(core::ptr::null_mut::<u32>(), 2) };
    });
}
