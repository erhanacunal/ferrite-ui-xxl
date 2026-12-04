/*
 * Native libraries for ferrite-ui-xxl's apps, in C (docs/plan.md, "Native libraries";
 * Android's jni.h). The definition is crates/abi/src/native.rs; this is its C form.
 *
 * A library: an ARM ELF shared object, built for the Cortex-A9 with hard float, position
 * independent. fr build builds the .c files of a package's c/<name>/ into lib<name>.so (gcc's
 * arm-none-eabi-gcc on PATH, linked by rust-lld with its libgcc); a library built elsewhere
 * goes in the package's lib/. What it uses and doesn't define is found when it loads: in the
 * app's libraries loaded before it, else the runtime's (below: malloc, memcpy, ...).
 *
 * An `extern` method of class `Namespace.Class` named `Method` is bound to the function
 * `fr_Namespace_Class_Method` (a `_` in a name is `_1`; any other character but an ASCII
 * letter or digit `_0` and six hex digits of its code point), called with the FrEnv first, then the receiver of an instance method,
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

#include <stddef.h>

#define FR_VERSION 2

/* An object, string or array: the VM's handle (0: null). */
typedef uint32_t FrRef;

/* class_(), method(), field(): none of that name */
#define FR_NONE 0xffffffffu
/* call(): the method threw (the exception pending: exception()) */
#define FR_THREW (-1)
/* call(), get_field(), set_field(), element(), set_element(): refused */
#define FR_REFUSED (-2)
/* natives called from natives (through the VM's methods), one inside the other, at most */
#define FR_DEPTH_MAX 16
/* class_of() a string, an int[] / float[] / bool[] / char[], an array of references, a byte[] */
#define FR_CLASS_STRING 0xffffff02u
#define FR_CLASS_WORDS 0xffffff00u
#define FR_CLASS_REFS 0xffffff01u
#define FR_CLASS_BYTES 0xffffff03u

typedef struct FrEnv FrEnv;

/*
 * What a native may ask of the VM during its call. The place an array's elements or a
 * string's text are given at stays theirs until the native returns, makes an object (new_*:
 * the heap may grow, and everything in it moves) or calls a method (call: it may collect);
 * after one of those an array may be asked for again. Every handle it has (its arguments,
 * what it makes, results, fields' values) stays valid until it returns. An exception a method
 * it calls doesn't catch is pending: thrown where the native was called when it returns,
 * unless cleared.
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
    /* a Ferrite.Exception with this message pending: thrown where the native was called when
       it returns (its result ignored) */
    void (*throw_)(FrEnv *env, const char *utf8, int32_t len);
    /* a line for the log */
    void (*log)(FrEnv *env, const char *utf8, int32_t len);

    /* version 2 */
    /* a class by its full name (Namespace.Class); FR_NONE: none */
    uint32_t (*class_)(FrEnv *env, const char *name, int32_t len);
    /* an object's class (FR_CLASS_*: the VM's own); FR_NONE: null or not one */
    uint32_t (*class_of)(FrEnv *env, FrRef r);
    /* 1: r is an instance of the class (a subclass, an implementation), else 0 */
    int32_t (*instance_of)(FrEnv *env, FrRef r, uint32_t cls);
    /* method name of the class or its superclasses (no overloads; get_X / set_X, .ctor) */
    uint32_t (*method)(FrEnv *env, uint32_t cls, const char *name, int32_t len);
    /* calls it with n words (an instance method's receiver first; a float its bits): a virtual
       or interface method its receiver's class's; its result at *result unless NULL;
       0, FR_THREW, FR_REFUSED */
    int32_t (*call)(FrEnv *env, uint32_t method, const uint32_t *args, int32_t n, uint32_t *result);
    /* field name of the class or its superclasses */
    uint32_t (*field)(FrEnv *env, uint32_t cls, const char *name, int32_t len);
    /* a field of obj (an instance of its class) at *value: 0, FR_REFUSED */
    int32_t (*get_field)(FrEnv *env, FrRef obj, uint32_t field, uint32_t *value);
    /* a field of obj set (a reference field's: 0 or a handle): 0, FR_REFUSED */
    int32_t (*set_field)(FrEnv *env, FrRef obj, uint32_t field, uint32_t value);
    /* the exception pending, 0: none */
    FrRef (*exception)(FrEnv *env);
    /* none pending any more */
    void (*clear)(FrEnv *env);
    /* a new object of the class, its fields zeroed, no constructor run (call .ctor); 0: an
       interface, abstract, or no room */
    FrRef (*new_object)(FrEnv *env, uint32_t cls);
    /* a new array of n null references; 0: no room */
    FrRef (*new_refs)(FrEnv *env, int32_t n);
    /* element i of an array of references at *value: 0, FR_REFUSED */
    int32_t (*element)(FrEnv *env, FrRef array, int32_t i, FrRef *value);
    /* element i set (0 or a handle): 0, FR_REFUSED */
    int32_t (*set_element)(FrEnv *env, FrRef array, int32_t i, FrRef value);
};

/* The runtime's, for every library: the process's heap, and C's few. */
void *malloc(size_t n);
void *calloc(size_t n, size_t size);
void *realloc(void *p, size_t n);
void free(void *p);
void *aligned_alloc(size_t align, size_t n);
void *memcpy(void *d, const void *s, size_t n);
void *memmove(void *d, const void *s, size_t n);
void *memset(void *d, int c, size_t n);
int memcmp(const void *a, const void *b, size_t n);
size_t strlen(const char *s);

/*
 * Threads (docs/plan.md, step 11): the process's take turns on its core (one runs at a time).
 * None may use an FrEnv: the VM is the thread's the native was called on (another that uses
 * one ends the process). Errors are below 0: -11 the word wasn't expected, -110 timed out,
 * -22 refused, -12 no room.
 */
/* a thread running f(arg) on a stack of `stack` bytes (0: 64 KiB): its id, or an error */
int32_t ferrite_thread_create(int32_t (*f)(void *arg), void *arg, size_t stack);
/* waits for its end: what f returned at *code (unless NULL); 0, or an error */
int32_t ferrite_thread_join(uint32_t tid, int32_t *code);
/* forgotten when it ends (never joined) */
int32_t ferrite_thread_detach(uint32_t tid);
/* the calling thread's (the process's first: 0) */
uint32_t ferrite_thread_id(void);
/* waits while *word is expected, until ferrite_wake or us µs (0xffffffff: no time) */
int32_t ferrite_wait(const uint32_t *word, uint32_t expected, uint32_t us);
/* wakes at most n threads waiting at word: how many */
int32_t ferrite_wake(const uint32_t *word, uint32_t n);
/* a lock in a word (0: free) */
void ferrite_mutex_lock(uint32_t *m);
void ferrite_mutex_unlock(uint32_t *m);
void ferrite_sleep_us(uint32_t us);
void ferrite_yield(void);
uint64_t ferrite_time_us(void);

#endif
