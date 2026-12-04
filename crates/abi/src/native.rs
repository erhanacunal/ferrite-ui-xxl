//! What a native library and the runtime agree on (docs/plan.md, "Native libraries"; JNI's
//! `JNIEnv` and its names): the symbol an `extern` method is bound to, how it is called, and
//! the [`Env`] it gets.
//!
//! # A native
//!
//! An `extern` method of an app's class `Namespace.Class`, named `Method`, is bound to the
//! function its package's libraries export as [`symbol`]`("Namespace.Class", "Method")`:
//! `fr_Namespace_Class_Method` (a `_` in a name is `_1`, any character but an ASCII letter or
//! digit `_0` and six hex digits of its code point). It is called as a C function (AAPCS,
//! hard float) with the [`Env`] first, then the receiver of an instance method, then the
//! parameters: an `int`, `char`, `byte` or `bool` as an `int32_t`, a `float` as a `float`, an
//! object, string or array as a [`Ref`] (a handle, never an address: the collector moves
//! objects). It returns the same way (`void`: nothing). At most 16 `float` parameters.
//!
//! # The VM from a native (version 2)
//!
//! A native may find the app's classes, methods and fields by name ([`Env::class`],
//! [`Env::method`], [`Env::field`]: ids, valid for the process's life), call a method (the
//! VM runs it there and then, [`Env::call`], natives it calls in turn too, [`DEPTH_MAX`] deep
//! at most) and read and write an object's fields. Every handle it is given (its arguments,
//! what it makes, a call's result, a field's value) stays valid until it returns: the VM
//! keeps them (a call may collect). An exception a method it calls doesn't catch is pending
//! ([`Env::exception`]): it goes on being thrown where the native was called when it returns,
//! unless the native clears it ([`Env::clear`]).
//!
//! # What the runtime gives a library
//!
//! A library may use symbols it doesn't define: another library's of the app (loaded first,
//! `DT_NEEDED` or not) or the runtime's ([`EXPORTS`]: an allocator, C's `malloc` / `free`
//! (the process's heap), `memcpy` and its kind).

/// The version of [`Env`] (its `version` field): a field added is a new one.
pub const VERSION: u32 = 2;

/// An object, string or array: the VM's handle (0: null).
pub type Ref = u32;

/// No class, method or field of that name.
pub const NONE: u32 = u32::MAX;
/// [`Env::call`]: the method threw (the exception pending, [`Env::exception`]).
pub const THREW: i32 = -1;
/// [`Env::call`], [`Env::get_field`], [`Env::set_field`]: refused (not a method or field, a
/// count or an argument not of its kind, a receiver null or of another class, too deep).
pub const REFUSED: i32 = -2;
/// Natives called from natives (through the VM's methods) at most, one inside the other.
pub const DEPTH_MAX: u32 = 16;

/// The symbols the runtime defines for libraries (what a library uses and doesn't define is
/// looked for among the app's libraries, then here). `ferrite_alloc(size, align)`,
/// `ferrite_free(p, size, align)`, `ferrite_realloc(p, size, align, new_size)`: a Rust
/// allocator's (the layout given back as it was asked for); `malloc` and its kind: C's.
pub const EXPORTS: &[&str] = &[
    "ferrite_alloc",
    "ferrite_free",
    "ferrite_realloc",
    "malloc",
    "calloc",
    "realloc",
    "free",
    "aligned_alloc",
    "memcpy",
    "memmove",
    "memset",
    "memcmp",
    "strlen",
    // threads (step 11; none may use an `Env`): `ferrite_thread_create(f, arg, stack)`,
    // `_join(tid, *code)`, `_detach(tid)`, `_id()`, `ferrite_wait(word, expected, us)`,
    // `ferrite_wake(word, n)`, `ferrite_mutex_lock(word)` / `_unlock`, `ferrite_sleep_us`,
    // `ferrite_yield`, `ferrite_time_us`
    "ferrite_thread_create",
    "ferrite_thread_join",
    "ferrite_thread_detach",
    "ferrite_thread_id",
    "ferrite_wait",
    "ferrite_wake",
    "ferrite_mutex_lock",
    "ferrite_mutex_unlock",
    "ferrite_sleep_us",
    "ferrite_yield",
    "ferrite_time_us",
];

/// What a native may ask of the VM during its call: each function takes the `Env` it was
/// given. The place an array's elements or a string's text are given at stays theirs until
/// the native returns, makes an object (`new_*`: the heap may grow, and everything in it
/// moves) or calls a method (it may collect); after one of those, an array may be asked for
/// again. Every handle it has stays valid until it returns.
#[repr(C)]
pub struct Env {
    /// [`VERSION`].
    pub version: u32,
    /// An array's length, or a string's in chars; -1: null, or neither.
    pub length: unsafe extern "C" fn(env: *mut Env, r: Ref) -> i32,
    /// An `int[]`'s elements (a `float[]`'s, `bool[]`'s or `char[]`'s: a word each), in place;
    /// null: not one of those, or given already during this call (once each, so two places
    /// never alias).
    pub words: unsafe extern "C" fn(env: *mut Env, r: Ref) -> *mut u32,
    /// A `byte[]`'s bytes, in place (as `words`).
    pub bytes: unsafe extern "C" fn(env: *mut Env, r: Ref) -> *mut u8,
    /// A string's text, UTF-8, in place (not NUL-terminated), its length in bytes at `len`;
    /// null: not a string.
    pub text: unsafe extern "C" fn(env: *mut Env, r: Ref, len: *mut i32) -> *const u8,
    /// A new string of `len` bytes of UTF-8 at `utf8`; 0: not UTF-8, or no room.
    pub new_string: unsafe extern "C" fn(env: *mut Env, utf8: *const u8, len: i32) -> Ref,
    /// A new `int[]` (or `float[]`, ...) of `n` zeros; 0: no room.
    pub new_words: unsafe extern "C" fn(env: *mut Env, n: i32) -> Ref,
    /// A new `byte[]` of `n` zeros; 0: no room.
    pub new_bytes: unsafe extern "C" fn(env: *mut Env, n: i32) -> Ref,
    /// A `Ferrite.Exception` with this message (`len` bytes of UTF-8) pending: when the native
    /// returns, it is thrown where it was called (its result ignored). The last one counts.
    pub throw: unsafe extern "C" fn(env: *mut Env, utf8: *const u8, len: i32),
    /// A line for the log (`len` bytes of UTF-8), as `Debug.Log`'s.
    pub log: unsafe extern "C" fn(env: *mut Env, utf8: *const u8, len: i32),

    // version 2
    /// A class by its full name (`Namespace.Class`, `len` bytes): its id; [`NONE`]: none.
    pub class: unsafe extern "C" fn(env: *mut Env, name: *const u8, len: i32) -> u32,
    /// An object's class (a string's, an array's: the VM's own); [`NONE`]: null, or not one.
    pub class_of: unsafe extern "C" fn(env: *mut Env, r: Ref) -> u32,
    /// Whether `r` is an instance of class `class` (the class, a subclass, an implementation
    /// of the interface): 1, else 0 (null: 0).
    pub instance_of: unsafe extern "C" fn(env: *mut Env, r: Ref, class: u32) -> i32,
    /// Method `name` of class `class` or its superclasses (a name is a method's along the
    /// chain: no overloads): its id; [`NONE`]: none. A property's accessors are `get_X` /
    /// `set_X`, a constructor `.ctor`.
    pub method: unsafe extern "C" fn(env: *mut Env, class: u32, name: *const u8, len: i32) -> u32,
    /// Calls method `method` with the `n` words at `args`: an instance method's receiver
    /// first, then its parameters, as a native is given them (a `float` its bits, an object a
    /// handle). A virtual or interface method runs its receiver's class's (as the language
    /// calls it). Its result (a word: a `float`'s bits, a handle; `void` 0) at `result`
    /// unless null. 0: done; [`THREW`]; [`REFUSED`].
    pub call: unsafe extern "C" fn(env: *mut Env, method: u32, args: *const u32, n: i32, result: *mut u32) -> i32,
    /// Field `name` of class `class` or its superclasses: its id; [`NONE`]: none.
    pub field: unsafe extern "C" fn(env: *mut Env, class: u32, name: *const u8, len: i32) -> u32,
    /// Field `field` of object `obj` (an instance of the field's class) at `value`: 0, or
    /// [`REFUSED`].
    pub get_field: unsafe extern "C" fn(env: *mut Env, obj: Ref, field: u32, value: *mut u32) -> i32,
    /// Field `field` of object `obj` set to `value` (a reference field's: null or a handle):
    /// 0, or [`REFUSED`].
    pub set_field: unsafe extern "C" fn(env: *mut Env, obj: Ref, field: u32, value: u32) -> i32,
    /// The exception pending (a method it called threw it, or `throw`), 0: none.
    pub exception: unsafe extern "C" fn(env: *mut Env) -> Ref,
    /// No exception pending any more.
    pub clear: unsafe extern "C" fn(env: *mut Env),
    /// A new object of class `class`, its fields zeroed, no constructor run (call its `.ctor`
    /// with it then); 0: not a class to make (an interface, abstract, a delegate's), or no
    /// room.
    pub new_object: unsafe extern "C" fn(env: *mut Env, class: u32) -> Ref,
    /// A new array of `n` references (an `object[]`, a `string[]`, ...), all null; 0: no room.
    pub new_refs: unsafe extern "C" fn(env: *mut Env, n: i32) -> Ref,
    /// Element `i` of an array of references at `value`: 0, or [`REFUSED`] (not one, or `i`
    /// outside it).
    pub element: unsafe extern "C" fn(env: *mut Env, array: Ref, i: i32, value: *mut Ref) -> i32,
    /// Element `i` of an array of references set to `value` (null or a handle): 0, or
    /// [`REFUSED`].
    pub set_element: unsafe extern "C" fn(env: *mut Env, array: Ref, i: i32, value: Ref) -> i32,
}

/// [`Env::class_of`] a string.
pub const CLASS_STRING: u32 = 0xFFFF_FF02;
/// [`Env::class_of`] an `int[]`, `float[]`, `bool[]` or `char[]` ([`Env::words`]).
pub const CLASS_WORDS: u32 = 0xFFFF_FF00;
/// [`Env::class_of`] an array of references ([`Env::element`]).
pub const CLASS_REFS: u32 = 0xFFFF_FF01;
/// [`Env::class_of`] a `byte[]` ([`Env::bytes`]).
pub const CLASS_BYTES: u32 = 0xFFFF_FF03;

/// The symbol `class`'s method `method` is bound to, a byte at a time.
pub fn symbol<'a>(class: &'a str, method: &'a str) -> impl Iterator<Item = u8> + 'a {
    fn escape(name: &str, dots: bool) -> impl Iterator<Item = u8> + '_ {
        name.chars().flat_map(move |c| {
            let mut b = [0u8; 8];
            let n = match c {
                '.' if dots => {
                    b[0] = b'_';
                    1
                }
                '_' => {
                    b[..2].copy_from_slice(b"_1");
                    2
                }
                c if c.is_ascii_alphanumeric() => {
                    b[0] = c as u8;
                    1
                }
                c => {
                    b[..2].copy_from_slice(b"_0");
                    for i in 0..6 {
                        let d = (c as u32 >> (20 - 4 * i)) & 0xf;
                        b[2 + i] = b"0123456789abcdef"[d as usize];
                    }
                    8
                }
            };
            b.into_iter().take(n)
        })
    }
    b"fr_".iter().copied().chain(escape(class, true)).chain(core::iter::once(b'_')).chain(escape(method, false))
}

/// Whether `name` is the symbol of `class`'s `method`.
pub fn is_symbol(name: &str, class: &str, method: &str) -> bool {
    name.bytes().eq(symbol(class, method))
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::string::String;

    fn name(class: &str, method: &str) -> String {
        String::from_utf8(symbol(class, method).collect()).unwrap()
    }

    #[test]
    fn names() {
        assert_eq!(name("Demo.Plasma", "Fill"), "fr_Demo_Plasma_Fill");
        assert_eq!(name("Plasma", "get_Speed"), "fr_Plasma_get_1Speed");
        assert_eq!(name("A_B.C", "D"), "fr_A_1B_C_D");
        assert_eq!(name("Ü", "x"), "fr__00000dc_x");
        assert!(is_symbol("fr_Demo_Plasma_Fill", "Demo.Plasma", "Fill"));
        assert!(!is_symbol("fr_Demo_Plasma_Fil", "Demo.Plasma", "Fill"));
        // (no two methods share one: `A.B_C` vs `A_B.C`)
        assert_ne!(name("A", "B_C"), name("A_B", "C"));
    }
}
