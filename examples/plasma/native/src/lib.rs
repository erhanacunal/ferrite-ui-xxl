//! The plasma's natives (`PlasmaDemo.Native`'s `extern` methods): the picture filled, and a
//! few that try what a native may do (strings, floats, an exception), and what it mustn't
//! (fault, never return: the kernel ends the process).

#![no_std]

use ferrite_ndk::{Env, Ref};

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
