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
//! A native may call the app's methods and read and write its objects' fields ([`Env::class`],
//! [`Env::method`], [`Env::call`], [`Env::field`]); it may use the process's heap
//! ([`Allocator`], a `#[global_allocator]` for `alloc`'s types) and functions of the app's
//! other libraries (an `extern "C"` block: found when it loads).
//!
//! A native runs in its app's process, in user mode: it may do anything the process may (the
//! kernel's calls, [`sys`]), and nothing else; one that faults ends its process, one that
//! never returns is stopped by the kernel ("isn't responding").

#![no_std]

#[cfg(feature = "alloc")]
extern crate alloc;

pub mod thread;

pub use ferrite_abi::native::Ref;
use ferrite_abi::native::{self as abi, NONE, THREW, VERSION};

/// A class of the app (or the framework), by [`Env::class`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Class(pub u32);

/// A method, by [`Env::method`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Method(pub u32);

/// A field, by [`Env::field`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Field(pub u32);

/// Why [`Env::call`] has no result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallError {
    /// The method threw this (pending: thrown on where the native was called when it returns,
    /// unless [`Env::clear`]ed).
    Threw(Ref),
    /// Not called: a count or an argument not of its kind, a receiver null or of another
    /// class, too deep; or the runtime is older than this crate.
    Refused,
}

/// A value as the VM has it: a word (an argument to [`Env::call`], its result, a field's).
pub trait Word: Copy {
    fn word(self) -> u32;
    fn from_word(w: u32) -> Self;
}

impl Word for u32 {
    fn word(self) -> u32 {
        self
    }
    fn from_word(w: u32) -> u32 {
        w
    }
}

impl Word for i32 {
    fn word(self) -> u32 {
        self as u32
    }
    fn from_word(w: u32) -> i32 {
        w as i32
    }
}

impl Word for f32 {
    fn word(self) -> u32 {
        self.to_bits()
    }
    fn from_word(w: u32) -> f32 {
        f32::from_bits(w)
    }
}

impl Word for bool {
    fn word(self) -> u32 {
        self as u32
    }
    fn from_word(w: u32) -> bool {
        w != 0
    }
}

impl Word for () {
    fn word(self) -> u32 {
        0
    }
    fn from_word(_: u32) {}
}

/// What a native gets first: the VM, for the call (see [`ferrite_abi::native::Env`]). On the
/// thread the native was called on only (not `Send`): another of the process's threads that
/// uses one ends the process.
///
/// The slices it gives borrow it; making an object or calling a method takes it whole (`&mut`),
/// so no slice can outlive the place it was given at (the heap may move). An array is given
/// at most once between those (the second time: None), so two slices never alias. Every
/// handle it has stays valid until the native returns.
#[repr(transparent)]
pub struct Env(core::cell::UnsafeCell<abi::Env>, core::marker::PhantomData<*mut ()>);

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

    /// A `Ferrite.Exception` with `message` pending: when the native returns, it is thrown
    /// where it was called (what it returns is ignored).
    pub fn throw(&mut self, message: &str) {
        // SAFETY: the runtime's function; the bytes for the call.
        unsafe { (self.f().throw)(self.raw(), message.as_ptr(), message.len() as i32) }
    }

    /// A line for the log (as `Debug.Log`'s).
    pub fn log(&self, line: &str) {
        // SAFETY: as `throw`'s.
        unsafe { (self.f().log)(self.raw(), line.as_ptr(), line.len() as i32) }
    }

    /// Whether the runtime has version 2's functions (the VM's classes, methods, fields).
    fn v2(&self) -> bool {
        self.version() >= 2
    }

    /// A class by its full name (`Namespace.Class`).
    pub fn class(&self, name: &str) -> Option<Class> {
        if !self.v2() {
            return None;
        }
        // SAFETY: the runtime's function (version 2); the bytes for the call.
        let c = unsafe { (self.f().class)(self.raw(), name.as_ptr(), name.len() as i32) };
        (c != NONE).then_some(Class(c))
    }

    /// Whether `r` is an instance of `class` (null: not).
    pub fn instance_of(&self, r: Ref, class: Class) -> bool {
        // SAFETY: the runtime's function (version 2).
        self.v2() && unsafe { (self.f().instance_of)(self.raw(), r, class.0) } != 0
    }

    /// Method `name` of `class` or its superclasses (a property's accessors `get_X` / `set_X`,
    /// a constructor `.ctor`).
    pub fn method(&self, class: Class, name: &str) -> Option<Method> {
        if !self.v2() {
            return None;
        }
        // SAFETY: as `class`'.
        let m = unsafe { (self.f().method)(self.raw(), class.0, name.as_ptr(), name.len() as i32) };
        (m != NONE).then_some(Method(m))
    }

    /// Field `name` of `class` or its superclasses.
    pub fn field(&self, class: Class, name: &str) -> Option<Field> {
        if !self.v2() {
            return None;
        }
        // SAFETY: as `class`'.
        let f = unsafe { (self.f().field)(self.raw(), class.0, name.as_ptr(), name.len() as i32) };
        (f != NONE).then_some(Field(f))
    }

    /// Calls `method` with `args` (an instance method's receiver first; [`Word::word`] each):
    /// the VM runs it now (a virtual or interface method its receiver's class's). Its result
    /// as `R` (a reference: [`Ref`] = `u32`; `void`: `()`). Every place given before is gone
    /// (the heap may move): `&mut`.
    pub fn call<R: Word>(&mut self, method: Method, args: &[u32]) -> Result<R, CallError> {
        if !self.v2() {
            return Err(CallError::Refused);
        }
        let mut result = 0;
        // SAFETY: the runtime's function (version 2); the words and the result's place for
        // the call.
        let r = unsafe { (self.f().call)(self.raw(), method.0, args.as_ptr(), args.len() as i32, &mut result) };
        match r {
            0 => Ok(R::from_word(result)),
            THREW => Err(CallError::Threw(self.exception().unwrap_or(0))),
            _ => Err(CallError::Refused),
        }
    }

    /// Field `field` of `obj` (None: `obj` null or not of its class).
    pub fn get<T: Word>(&self, obj: Ref, field: Field) -> Option<T> {
        let mut v = 0;
        // SAFETY: the runtime's function (version 2); the value's place for the call.
        let r = self.v2().then(|| unsafe { (self.f().get_field)(self.raw(), obj, field.0, &mut v) });
        (r == Some(0)).then(|| T::from_word(v))
    }

    /// Field `field` of `obj` set to `v`: false if `obj` is null or not of its class (or a
    /// reference field given what isn't a handle).
    pub fn set<T: Word>(&self, obj: Ref, field: Field, v: T) -> bool {
        // SAFETY: as `get`'s.
        self.v2() && unsafe { (self.f().set_field)(self.raw(), obj, field.0, v.word()) } == 0
    }

    /// The exception pending, if any.
    pub fn exception(&self) -> Option<Ref> {
        // SAFETY: the runtime's function (version 2).
        let e = if self.v2() { unsafe { (self.f().exception)(self.raw()) } } else { 0 };
        (e != 0).then_some(e)
    }

    /// No exception pending any more (it won't be thrown when the native returns).
    pub fn clear(&mut self) {
        if self.v2() {
            // SAFETY: the runtime's function (version 2).
            unsafe { (self.f().clear)(self.raw()) }
        }
    }

    /// A new object of `class`, its fields zeroed, no constructor run (call its `.ctor`);
    /// None: an interface, abstract, or no room.
    pub fn new_object(&mut self, class: Class) -> Option<Ref> {
        // SAFETY: the runtime's function (version 2).
        let r = if self.v2() { unsafe { (self.f().new_object)(self.raw(), class.0) } } else { 0 };
        (r != 0).then_some(r)
    }

    /// A new array of `n` null references (`object[]`, `string[]`, ...).
    pub fn new_refs(&mut self, n: usize) -> Option<Ref> {
        let n = i32::try_from(n).ok()?;
        // SAFETY: the runtime's function (version 2).
        let r = if self.v2() { unsafe { (self.f().new_refs)(self.raw(), n) } } else { 0 };
        (r != 0).then_some(r)
    }

    /// Element `i` of an array of references (None: not one, or outside it).
    pub fn element(&self, array: Ref, i: usize) -> Option<Ref> {
        let (i, mut v) = (i32::try_from(i).ok()?, 0);
        // SAFETY: the runtime's function (version 2); the value's place for the call.
        let r = self.v2().then(|| unsafe { (self.f().element)(self.raw(), array, i, &mut v) });
        (r == Some(0)).then_some(v)
    }

    /// Element `i` of an array of references set to `v`: false if not one, or outside it.
    pub fn set_element(&self, array: Ref, i: usize, v: Ref) -> bool {
        let Ok(i) = i32::try_from(i) else { return false };
        // SAFETY: as `element`'s.
        self.v2() && unsafe { (self.f().set_element)(self.raw(), array, i, v) } == 0
    }
}

const _: () = assert!(VERSION == 2, "the wrappers above are version 2's");

/// The process's heap (the runtime's allocator, `ferrite_alloc`): a library's
/// `#[global_allocator]`, for `alloc`'s `Vec`, `String`, `Box`:
///
/// ```ignore
/// #[global_allocator]
/// static HEAP: ferrite_ndk::Allocator = ferrite_ndk::Allocator;
/// ```
pub struct Allocator;

unsafe extern "C" {
    fn ferrite_alloc(size: usize, align: usize) -> *mut u8;
    fn ferrite_free(p: *mut u8, size: usize, align: usize);
    fn ferrite_realloc(p: *mut u8, size: usize, align: usize, new: usize) -> *mut u8;
}

// SAFETY: the runtime's allocator: blocks of the layouts asked for, given back as asked for.
unsafe impl core::alloc::GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        // SAFETY: the runtime's function.
        unsafe { ferrite_alloc(layout.size(), layout.align()) }
    }

    unsafe fn dealloc(&self, p: *mut u8, layout: core::alloc::Layout) {
        // SAFETY: `p` its block of this layout (the caller's).
        unsafe { ferrite_free(p, layout.size(), layout.align()) }
    }

    unsafe fn realloc(&self, p: *mut u8, layout: core::alloc::Layout, new: usize) -> *mut u8 {
        // SAFETY: as `dealloc`'s.
        unsafe { ferrite_realloc(p, layout.size(), layout.align(), new) }
    }
}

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

    /// A call with four arguments (r0-r3).
    #[inline(always)]
    pub fn syscall4(n: u32, a: [u32; 4]) -> (u32, u32) {
        let (r0, r1);
        // SAFETY: as `syscall`'s.
        unsafe {
            asm!(
                "svc #0",
                inlateout("r0") a[0] => r0,
                inlateout("r1") a[1] => r1,
                in("r2") a[2],
                in("r3") a[3],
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
