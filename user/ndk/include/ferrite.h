/*
 * Native libraries for ferrite-ui-xxl's apps, in C (docs/plan.md, "Native libraries";
 * Android's jni.h). The definition is crates/abi/src/native.rs; this is its C form.
 *
 * A library: an ARM ELF shared object, built for the Cortex-A9 with hard float, position
 * independent, self-contained (no other library, no C library: what it needs, it has), e.g.
 *
 *     arm-none-eabi-gcc -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard -fPIC -shared \
 *         -nostdlib -ffreestanding -Wl,-z,max-page-size=4096 -Wl,--hash-style=both \
 *         -o lib/libdemo.so demo.c -lgcc
 *
 * put in the package's lib/ (fr build packs it). An `extern` method of class
 * `Namespace.Class` named `Method` is bound to the function `fr_Namespace_Class_Method` (a `_`
 * in a name is `_1`; any other character but an ASCII letter or digit `_0` and six hex digits
 * of its code point), called with the FrEnv first, then the receiver of an instance method,
 * then its parameters: int, char, byte, bool as int32_t; float as float; an object, string or
 * array as an FrRef (a handle, never an address). At most 16 float parameters.
 *
 *     // class Demo.Plasma { static extern int Sum(int[] values); }
 *     int32_t fr_Demo_Plasma_Sum(FrEnv *env, FrRef values) {
 *         int32_t n = env->length(env, values);
 *         int32_t *v = (int32_t *)env->words(env, values);
 *         if (!v) { env->throw_(env, "no values", 9); return 0; }
 *         int32_t s = 0;
 *         for (int32_t i = 0; i < n; i++) s += v[i];
 *         return s;
 *     }
 *
 * A native runs in its app's process in user mode: one that faults ends the process, one that
 * never returns is stopped by the kernel ("isn't responding").
 */
#ifndef FERRITE_H
#define FERRITE_H

#include <stdint.h>

#define FR_VERSION 1

/* An object, string or array: the VM's handle (0: null). */
typedef uint32_t FrRef;

typedef struct FrEnv FrEnv;

/*
 * What a native may ask of the VM during its call. The place an array's elements or a
 * string's text are given at stays theirs until the native returns or makes an object (new_*:
 * the heap may grow, and everything in it moves); no collection runs during the call, so every
 * handle stays valid.
 */
struct FrEnv {
    /* FR_VERSION */
    uint32_t version;
    /* an array's length, or a string's in chars; -1: null, or neither */
    int32_t (*length)(FrEnv *env, FrRef r);
    /* an int[]'s elements (float[], bool[], char[]: a word each), in place; NULL: not one, or
       given already during this call */
    uint32_t *(*words)(FrEnv *env, FrRef r);
    /* a byte[]'s bytes, in place (as words) */
    uint8_t *(*bytes)(FrEnv *env, FrRef r);
    /* a string's UTF-8 text, in place, not NUL-terminated; its length in bytes at *len; NULL:
       not a string */
    const char *(*text)(FrEnv *env, FrRef r, int32_t *len);
    /* a new string of len bytes of UTF-8; 0: not UTF-8, or no room */
    FrRef (*new_string)(FrEnv *env, const char *utf8, int32_t len);
    /* a new int[] (float[], ...) of n zeros; 0: no room */
    FrRef (*new_words)(FrEnv *env, int32_t n);
    /* a new byte[] of n zeros; 0: no room */
    FrRef (*new_bytes)(FrEnv *env, int32_t n);
    /* when the native returns, a Ferrite.Exception with this message is thrown where it was
       called (its result ignored) */
    void (*throw_)(FrEnv *env, const char *utf8, int32_t len);
    /* a line for the log */
    void (*log)(FrEnv *env, const char *utf8, int32_t len);
};

#endif
