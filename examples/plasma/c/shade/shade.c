/*
 * The plasma's C library (docs/plan.md, "Native libraries"): its palette, and a colour mix
 * the Rust library (native/) uses. Built by fr build into libshade.so; malloc, memcpy and
 * free are the runtime's, the division libgcc's.
 */
#include <ferrite.h>

/* a and b (ARGB) mixed: t of 255 of b */
uint32_t shade_mix(uint32_t a, uint32_t b, int32_t t) {
    uint32_t out = 0xff000000u;
    for (int s = 0; s < 24; s += 8) {
        int32_t x = (a >> s) & 0xff, y = (b >> s) & 0xff;
        out |= (uint32_t)((x * (255 - t) + y * t) / 255) << s;
    }
    return out;
}

/* colour i of n around the wheel, deep blue to orange */
static uint32_t wheel(int32_t i, int32_t n) {
    int32_t h = i * 1536 / n, f = h % 256;
    int32_t r, g, b;
    switch (h / 256) {
    case 0: r = 255; g = f; b = 0; break;
    case 1: r = 255 - f; g = 255; b = 0; break;
    case 2: r = 0; g = 255; b = f; break;
    case 3: r = 0; g = 255 - f; b = 255; break;
    case 4: r = f; g = 0; b = 255; break;
    default: r = 255; g = 0; b = 255 - f; break;
    }
    return shade_mix(0xff000000u | (uint32_t)r << 16 | (uint32_t)g << 8 | (uint32_t)b, 0xff101828u, 64);
}

/* static extern void Palette(int[] palette): the wheel into it */
void fr_PlasmaDemo_Native_Palette(FrEnv *env, FrRef palette) {
    int32_t n = env->length(env, palette);
    uint32_t *p = env->words(env, palette);
    if (p == NULL || n < 1) {
        env->throw_(env, "Palette: no palette", 19);
        return;
    }
    uint32_t *colours = malloc((size_t)n * 4);
    if (colours == NULL) {
        env->throw_(env, "Palette: no memory", 18);
        return;
    }
    for (int32_t i = 0; i < n; i++) {
        colours[i] = wheel(i, n);
    }
    memcpy(p, colours, (size_t)n * 4);
    free(colours);
}

/* static extern int Count(Program program, string field): the program's int field, by a
   native in C: its class, the field, read */
int32_t fr_PlasmaDemo_Native_Count(FrEnv *env, FrRef program, FrRef field) {
    int32_t len = 0;
    const char *name = env->text(env, field, &len);
    uint32_t cls = env->class_(env, "PlasmaDemo.Program", 18);
    uint32_t f = name ? env->field(env, cls, name, len) : FR_NONE;
    uint32_t v = 0;
    if (f == FR_NONE || env->get_field(env, program, f, &v) != 0) {
        env->throw_(env, "Count: no such field", 20);
        return 0;
    }
    return (int32_t)v;
}

/* Threads from C: three sum their thirds of 1..n into one total under a lock. */
static uint32_t total_lock;
static int64_t total;

struct part {
    int32_t from, to;
};

static int32_t sum_part(void *arg) {
    struct part *p = arg;
    for (int32_t i = p->from; i <= p->to; i++) {
        ferrite_mutex_lock(&total_lock);
        total += i;
        ferrite_mutex_unlock(&total_lock);
    }
    return (int32_t)ferrite_thread_id();
}

/* static extern int SumInThreads(int n): 1 + ... + n by three threads (mod 2^31) */
int32_t fr_PlasmaDemo_Native_SumInThreads(FrEnv *env, int32_t n) {
    struct part parts[3];
    int32_t tids[3];
    total = 0;
    for (int k = 0; k < 3; k++) {
        parts[k].from = n * k / 3 + 1;
        parts[k].to = n * (k + 1) / 3;
        tids[k] = ferrite_thread_create(sum_part, &parts[k], 0);
        if (tids[k] < 0) {
            env->throw_(env, "SumInThreads: no thread", 23);
            return 0;
        }
    }
    for (int k = 0; k < 3; k++) {
        int32_t code = 0;
        ferrite_thread_join((uint32_t)tids[k], &code);
    }
    return (int32_t)(total & 0x7fffffff);
}
