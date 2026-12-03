//! Native libraries for ferrite-ui-xxl's apps, in Rust (docs/plan.md, "Native libraries";
//! Android's NDK). A library is a `cdylib` built for this crate's target
//! (`armv7a-ferrite-ndk.json`: position independent, a shared object), packed into its app's
//! package from the package's `native/` crate or `lib/*.so` by `fr build`. Its functions bind
//! to the app's `extern` methods by name ([`ferrite_abi::native`]):
//!
//! ```ignore
//! // class Demo.Plasma { static extern void Fill(int[] pixels, int width, int height, float t); }
//! #[unsafe(no_mangle)]
//! pub extern "C" fn fr_Demo_Plasma_Fill(env: &mut Env, pixels: Ref, w: i32, h: i32, t: f32) {
//!     let Some(px) = env.ints(pixels) else { return env.throw("no pixels") };
//!     // ...
//! }
//! ```
//!
//! A native runs in its app's process, in user mode: it may do anything the process may (the
//! kernel's calls, [`sys`]), and nothing else; one that faults ends its process, one that
//! never returns is stopped by the kernel ("isn't responding").

#![no_std]

pub use ferrite_abi::native::Ref;
use ferrite_abi::native::{self as abi, VERSION};

/// What a native gets first: the VM, for the call (see [`ferrite_abi::native::Env`]).
///
/// The slices it gives borrow it; making an object takes it whole (`&mut`), so no slice can
/// outlive the place it was given at (the heap may move when it grows). An array is given at
/// most once during a call (the second time: None), so two slices never alias.
#[repr(transparent)]
pub struct Env(core::cell::UnsafeCell<abi::Env>);

impl Env {
    /// (the functions take the pointer they were given: the runtime's state behind it changes
    /// under a shared borrow, hence the cell)
    fn raw(&self) -> *mut abi::Env {
        self.0.get()
    }

    /// Its functions.
    fn f(&self) -> &abi::Env {
        // SAFETY: the runtime never changes the table while a native runs.
        unsafe { &*self.0.get() }
    }

    /// The version of the runtime's `Env` ([`VERSION`] or later).
    pub fn version(&self) -> u32 {
        self.f().version
    }

    /// An array's length, or a string's in chars; None: null, or neither.
    pub fn length(&self, r: Ref) -> Option<usize> {
        // SAFETY: the runtime's function, its own `Env`.
        let n = unsafe { (self.f().length)(self.raw(), r) };
        usize::try_from(n).ok()
    }

    /// An `int[]`'s elements, in place.
    #[allow(clippy::mut_from_ref)]
    pub fn ints(&self, r: Ref) -> Option<&mut [i32]> {
        let n = self.length(r)?;
        // SAFETY: the runtime gives an array's words once a call (never aliased), valid while
        // nothing is allocated (`&mut self` to allocate: this borrow ends first) and the call
        // lasts (the borrow of `Env`, the call's).
        unsafe {
            let p = (self.f().words)(self.raw(), r);
            (!p.is_null()).then(|| core::slice::from_raw_parts_mut(p.cast::<i32>(), n))
        }
    }

    /// A `float[]`'s elements, in place.
    #[allow(clippy::mut_from_ref)]
    pub fn floats(&self, r: Ref) -> Option<&mut [f32]> {
        let n = self.length(r)?;
        // SAFETY: as `ints`'; a float is its bits in a word.
        unsafe {
            let p = (self.f().words)(self.raw(), r);
            (!p.is_null()).then(|| core::slice::from_raw_parts_mut(p.cast::<f32>(), n))
        }
    }

    /// A `byte[]`'s bytes, in place.
    #[allow(clippy::mut_from_ref)]
    pub fn bytes(&self, r: Ref) -> Option<&mut [u8]> {
        let n = self.length(r)?;
        // SAFETY: as `ints`'.
        unsafe {
            let p = (self.f().bytes)(self.raw(), r);
            (!p.is_null()).then(|| core::slice::from_raw_parts_mut(p, n))
        }
    }

    /// A string's text, in place.
    pub fn text(&self, r: Ref) -> Option<&str> {
        let mut len = 0;
        // SAFETY: the runtime's text of a string (UTF-8, immutable), valid as `ints`'.
        unsafe {
            let p = (self.f().text)(self.raw(), r, &mut len);
            if p.is_null() {
                return None;
            }
            core::str::from_utf8(core::slice::from_raw_parts(p, len as usize)).ok()
        }
    }

    /// A new string; None: no room.
    pub fn new_string(&mut self, s: &str) -> Option<Ref> {
        // SAFETY: the runtime's function; `s`'s bytes for the call.
        let r = unsafe { (self.f().new_string)(self.raw(), s.as_ptr(), s.len() as i32) };
        (r != 0).then_some(r)
    }

    /// A new `int[]` (or `float[]`) of `n` zeros; None: no room.
    pub fn new_ints(&mut self, n: usize) -> Option<Ref> {
        let n = i32::try_from(n).ok()?;
        // SAFETY: the runtime's function.
        let r = unsafe { (self.f().new_words)(self.raw(), n) };
        (r != 0).then_some(r)
    }

    /// A new `byte[]` of `n` zeros; None: no room.
    pub fn new_bytes(&mut self, n: usize) -> Option<Ref> {
        let n = i32::try_from(n).ok()?;
        // SAFETY: the runtime's function.
        let r = unsafe { (self.f().new_bytes)(self.raw(), n) };
        (r != 0).then_some(r)
    }

    /// When the native returns, a `Ferrite.Exception` with `message` is thrown where it was
    /// called (what it returns is ignored).
    pub fn throw(&mut self, message: &str) {
        // SAFETY: the runtime's function; the bytes for the call.
        unsafe { (self.f().throw)(self.raw(), message.as_ptr(), message.len() as i32) }
    }

    /// A line for the log (as `Debug.Log`'s).
    pub fn log(&self, line: &str) {
        // SAFETY: as `throw`'s.
        unsafe { (self.f().log)(self.raw(), line.as_ptr(), line.len() as i32) }
    }
}

const _: () = assert!(VERSION == 1, "the wrappers above are version 1's");

/// The kernel's calls a native may make itself (`ferrite_abi::call`): its process's.
pub mod sys {
    use core::arch::asm;
    use ferrite_abi::call;

    /// A call: number `n`, arguments r0-r2; r0, r1 after it.
    #[inline(always)]
    pub fn syscall(n: u32, a: [u32; 3]) -> (u32, u32) {
        let (r0, r1);
        // SAFETY: `svc` goes to the kernel, which changes r0 and r1 only and no memory of this
        // process but what the call says.
        unsafe {
            asm!(
                "svc #0",
                inlateout("r0") a[0] => r0,
                inlateout("r1") a[1] => r1,
                in("r2") a[2],
                in("r7") n,
                options(nostack),
            );
        }
        (r0, r1)
    }

    /// The time since boot (µs).
    pub fn time_us() -> u64 {
        let (lo, hi) = syscall(call::TIME, [0; 3]);
        u64::from(lo) | u64::from(hi) << 32
    }

    /// Bytes for the log (a line each `\n`; at most 4096).
    pub fn log(bytes: &[u8]) {
        syscall(call::LOG, [bytes.as_ptr() as u32, bytes.len().min(4096) as u32, 0]);
    }

    /// Ends the process (its app stopped) with exit code `code`.
    pub fn exit(code: i32) -> ! {
        syscall(call::EXIT, [code as u32, 0, 0]);
        loop {
            core::hint::spin_loop();
        }
    }
}

/// Collects what is formatted and sends it to the log a line (or 256 bytes) at a time.
pub struct Log {
    buf: [u8; 256],
    len: usize,
}

impl Log {
    /// An empty one.
    pub const fn new() -> Self {
        Self { buf: [0; 256], len: 0 }
    }

    /// Sends what it has.
    pub fn flush(&mut self) {
        if self.len > 0 {
            sys::log(&self.buf[..self.len]);
            self.len = 0;
        }
    }
}

impl Default for Log {
    fn default() -> Self {
        Self::new()
    }
}

impl core::fmt::Write for Log {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for &b in s.as_bytes() {
            if b == b'\n' {
                self.flush();
                continue;
            }
            if self.len == self.buf.len() {
                self.flush();
            }
            self.buf[self.len] = b;
            self.len += 1;
        }
        Ok(())
    }
}

/// Prints a line to the log.
#[macro_export]
macro_rules! println {
    ($($t:tt)*) => {{
        use core::fmt::Write as _;
        let mut log = $crate::Log::new();
        let _ = writeln!(log, $($t)*);
        log.flush();
    }};
}

#[cfg(feature = "panic-handler")]
#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    use core::fmt::Write as _;
    let mut log = Log::new();
    let _ = write!(log, "panic in a native library: {info}");
    log.flush();
    sys::exit(101)
}
