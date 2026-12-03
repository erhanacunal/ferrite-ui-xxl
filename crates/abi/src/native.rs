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

/// The version of [`Env`] (its `version` field): a field added is a new one.
pub const VERSION: u32 = 1;

/// An object, string or array: the VM's handle (0: null).
pub type Ref = u32;

/// What a native may ask of the VM during its call: each function takes the `Env` it was
/// given. The place an array's elements or a string's text are given at stays theirs until
/// the native returns or makes an object (`new_*`: the heap may grow, and everything in it
/// moves); no collection runs during the call, so every handle it has stays valid.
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
    /// When the native returns, a `Ferrite.Exception` with this message (`len` bytes of UTF-8)
    /// is thrown where it was called (its result ignored). The last one asked for counts.
    pub throw: unsafe extern "C" fn(env: *mut Env, utf8: *const u8, len: i32),
    /// A line for the log (`len` bytes of UTF-8), as `Debug.Log`'s.
    pub log: unsafe extern "C" fn(env: *mut Env, utf8: *const u8, len: i32),
}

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
