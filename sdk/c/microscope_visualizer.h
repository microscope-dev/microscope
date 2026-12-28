/* SPDX-License-Identifier: MIT OR Apache-2.0 */
/* Freestanding C11/C17 SDK for Microscope Wasm visualizers (microscope_visual_v1).
 *
 * Zero libc dependency, dynamic Wasm linear memory growth, full zero-copy
 * input/context/theme/state decoder, all 9 wire shapes with full styling,
 * nested groups with deferred mark-count patching, interactive controls,
 * and last_panic reporting.
 *
 * Compile with zig cc:
 *   zig cc --target=wasm32-freestanding -Os -nostdlib \
 *     -Wl,--no-entry -Wl,--export-dynamic -Wl,-z,stack-size=65536 \
 *     -Isdk/c my_viz.c -o my_viz.wasm
 *
 * Or with clang (requires wasm-ld):
 *   clang --target=wasm32 -Os -nostdlib \
 *     -Wl,--no-entry -Wl,--export-dynamic -Wl,-z,stack-size=65536 \
 *     -Isdk/c my_viz.c -o my_viz.wasm
 */
#ifndef MICROSCOPE_VISUALIZER_H
#define MICROSCOPE_VISUALIZER_H

#if defined(__wasm__) && defined(__UINT8_TYPE__) && defined(__SIZE_TYPE__)
/* Freestanding integer & size types without pulling in host libc headers
 * (e.g. avoids glibc <gnu/stubs-32.h> under Nix clang-wrapper --target=wasm32). */
#ifndef _STDINT_H
#ifndef __CLANG_STDINT_H
typedef __INT8_TYPE__    int8_t;
typedef __UINT8_TYPE__   uint8_t;
typedef __INT16_TYPE__   int16_t;
typedef __UINT16_TYPE__  uint16_t;
typedef __INT32_TYPE__   int32_t;
typedef __UINT32_TYPE__  uint32_t;
typedef __INT64_TYPE__   int64_t;
typedef __UINT64_TYPE__  uint64_t;
typedef __UINTPTR_TYPE__ uintptr_t;
typedef __INTPTR_TYPE__  intptr_t;
#endif
#endif
#ifndef _STDDEF_H
#ifndef __CLANG_STDDEF_H
typedef __SIZE_TYPE__    size_t;
#endif
#endif
#ifndef NULL
#define NULL ((void *)0)
#endif
#else
#include <stddef.h>
#include <stdint.h>
#endif

#ifdef __cplusplus
extern "C" {
#endif

/* -------------------------------------------------------------------------
 * Custom section & limits
 * ------------------------------------------------------------------------- */

#define MV__SEC_LINE_1(a)       ".ascii \"" a "\\n\"\n"
#define MV__SEC_LINE_2(a, ...)  ".ascii \"" a "\\n\"\n" MV__SEC_LINE_1(__VA_ARGS__)
#define MV__SEC_LINE_3(a, ...)  ".ascii \"" a "\\n\"\n" MV__SEC_LINE_2(__VA_ARGS__)
#define MV__SEC_LINE_4(a, ...)  ".ascii \"" a "\\n\"\n" MV__SEC_LINE_3(__VA_ARGS__)
#define MV__SEC_LINE_5(a, ...)  ".ascii \"" a "\\n\"\n" MV__SEC_LINE_4(__VA_ARGS__)
#define MV__SEC_LINE_6(a, ...)  ".ascii \"" a "\\n\"\n" MV__SEC_LINE_5(__VA_ARGS__)
#define MV__SEC_LINE_7(a, ...)  ".ascii \"" a "\\n\"\n" MV__SEC_LINE_6(__VA_ARGS__)
#define MV__SEC_LINE_8(a, ...)  ".ascii \"" a "\\n\"\n" MV__SEC_LINE_7(__VA_ARGS__)
#define MV__SEC_LINE_9(a, ...)  ".ascii \"" a "\\n\"\n" MV__SEC_LINE_8(__VA_ARGS__)
#define MV__SEC_LINE_10(a, ...) ".ascii \"" a "\\n\"\n" MV__SEC_LINE_9(__VA_ARGS__)
#define MV__SEC_LINE_11(a, ...) ".ascii \"" a "\\n\"\n" MV__SEC_LINE_10(__VA_ARGS__)
#define MV__SEC_LINE_12(a, ...) ".ascii \"" a "\\n\"\n" MV__SEC_LINE_11(__VA_ARGS__)
#define MV__SEC_LINE_13(a, ...) ".ascii \"" a "\\n\"\n" MV__SEC_LINE_12(__VA_ARGS__)
#define MV__SEC_LINE_14(a, ...) ".ascii \"" a "\\n\"\n" MV__SEC_LINE_13(__VA_ARGS__)
#define MV__SEC_LINE_15(a, ...) ".ascii \"" a "\\n\"\n" MV__SEC_LINE_14(__VA_ARGS__)
#define MV__SEC_LINE_16(a, ...) ".ascii \"" a "\\n\"\n" MV__SEC_LINE_15(__VA_ARGS__)

#define MV__SEC_PICK(_1,_2,_3,_4,_5,_6,_7,_8,_9,_10,_11,_12,_13,_14,_15,_16,N,...) N
#define MV__SEC_LINES(...) \
    MV__SEC_PICK(__VA_ARGS__, \
        MV__SEC_LINE_16, MV__SEC_LINE_15, MV__SEC_LINE_14, MV__SEC_LINE_13, \
        MV__SEC_LINE_12, MV__SEC_LINE_11, MV__SEC_LINE_10, MV__SEC_LINE_9,  \
        MV__SEC_LINE_8,  MV__SEC_LINE_7,  MV__SEC_LINE_6,  MV__SEC_LINE_5,  \
        MV__SEC_LINE_4,  MV__SEC_LINE_3,  MV__SEC_LINE_2,  MV__SEC_LINE_1)(__VA_ARGS__)

#define MICROSCOPE_VISUALIZERS(...)                                            \
    __asm__(".section .custom_section.microscope.visualizers,\"\",@\n"         \
            MV__SEC_LINES(__VA_ARGS__)                                         \
            ".text\n");

#define MV_MAX_DEPTH         32u
#define MV_MAX_CONTROLS      32u
#define MV_MAX_CHOICES       32u
#define MV_MAX_PALETTE_SLOTS 16u
#define MV_MAX_VALUE_DEPTH   64u
#define MV_MAX_PANIC_BYTES   4096u

/* -------------------------------------------------------------------------
 * Freestanding memory intrinsics (prevents env.memcpy/memset/memmove imports)
 * ------------------------------------------------------------------------- */

#if !defined(MV_NO_MEMOPS) && defined(__wasm__)
__attribute__((weak))
void *memcpy(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;
    for (size_t i = 0; i < n; i++) {
        d[i] = s[i];
        __asm__ volatile("" ::: "memory");
    }
    return dst;
}

__attribute__((weak))
void *memmove(void *dst, const void *src, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    const uint8_t *s = (const uint8_t *)src;
    if (d < s) {
        for (size_t i = 0; i < n; i++) {
            d[i] = s[i];
            __asm__ volatile("" ::: "memory");
        }
    } else if (d > s) {
        for (size_t i = n; i > 0; i--) {
            d[i - 1] = s[i - 1];
            __asm__ volatile("" ::: "memory");
        }
    }
    return dst;
}

__attribute__((weak))
void *memset(void *dst, int c, size_t n) {
    uint8_t *d = (uint8_t *)dst;
    uint8_t v = (uint8_t)c;
    for (size_t i = 0; i < n; i++) {
        d[i] = v;
        __asm__ volatile("" ::: "memory");
    }
    return dst;
}
#endif

/* -------------------------------------------------------------------------
 * Panic reporting (last_panic export)
 * ------------------------------------------------------------------------- */

static char mv__panic_buf[MV_MAX_PANIC_BYTES];
static uint32_t mv__panic_len = 0;

__attribute__((export_name("last_panic")))
uint64_t last_panic(void) {
    return ((uint64_t)(uintptr_t)mv__panic_buf << 32) | (uint64_t)mv__panic_len;
}

static inline uint32_t mv_strlen(const char *s) {
    if (s == NULL) return 0;
    uint32_t n = 0;
    while (s[n] != '\0') n++;
    return n;
}

static inline void mv_set_panic_n(const char *msg, uint32_t len) {
    if (msg == NULL) {
        mv__panic_len = 0;
        return;
    }
    if (len > MV_MAX_PANIC_BYTES) len = MV_MAX_PANIC_BYTES;
    for (uint32_t i = 0; i < len; i++) {
        mv__panic_buf[i] = msg[i];
    }
    mv__panic_len = len;
}

static inline void mv_set_panic(const char *msg) {
    mv_set_panic_n(msg, mv_strlen(msg));
}

_Noreturn static inline void mv_panic_n(const char *msg, uint32_t len) {
    if (msg != NULL && len > 0) {
        mv_set_panic_n(msg, len);
    } else {
        mv_set_panic_n("visualizer panicked", 19u);
    }
    __builtin_trap();
}

_Noreturn static inline void mv_panic(const char *msg) {
    mv_panic_n(msg, mv_strlen(msg));
}

/* -------------------------------------------------------------------------
 * Dynamic Wasm linear memory bump allocator & reserve() export
 * ------------------------------------------------------------------------- */

extern unsigned char __heap_base;

static uintptr_t mv__heap_cur = 0;
static uintptr_t mv__heap_end = 0;

static uint8_t *mv__input_buf = NULL;
static uint32_t mv__input_cap = 0;
static uint32_t mv__input_len = 0;

static inline void mv__heap_init(void) {
    if (mv__heap_cur == 0) {
        mv__heap_cur = ((uintptr_t)&__heap_base + 7u) & ~(uintptr_t)7u;
        mv__heap_end = (uintptr_t)__builtin_wasm_memory_size(0) * 65536u;
    }
}

static inline void *mv_alloc(size_t size) {
    mv__heap_init();
    size_t aligned = (size + 7u) & ~(size_t)7u;
    if (aligned < size) mv_panic("allocation size overflow");
    if (aligned == 0) aligned = 8u;
    if (mv__heap_cur > (uintptr_t)(~(size_t)0) - aligned) {
        mv_panic("allocation address overflow");
    }
    uintptr_t next = mv__heap_cur + aligned;
    if (next > mv__heap_end) {
        size_t deficit = (size_t)(next - mv__heap_end);
        size_t pages = (deficit + 65535u) / 65536u;
        size_t prev = __builtin_wasm_memory_grow(0, pages);
        if (prev == (size_t)-1) {
            mv_panic("out of wasm linear memory");
        }
        mv__heap_end = (uintptr_t)(prev + pages) * 65536u;
    }
    void *ptr = (void *)mv__heap_cur;
    mv__heap_cur = next;
    return ptr;
}

__attribute__((export_name("reserve")))
uint32_t reserve(uint32_t bytes) {
    mv__heap_init();
    mv__input_len = bytes;
    if (bytes == 0) {
        return (uint32_t)mv__heap_cur;
    }
    if (bytes > mv__input_cap) {
        mv__input_buf = (uint8_t *)mv_alloc((size_t)bytes);
        mv__input_cap = bytes;
    }
    return (uint32_t)(uintptr_t)mv__input_buf;
}

static inline const uint8_t *mv_input_bytes(uint32_t *out_len) {
    if (out_len != NULL) *out_len = mv__input_len;
    return mv__input_buf;
}

/* -------------------------------------------------------------------------
 * Freestanding math & scalar helpers
 * ------------------------------------------------------------------------- */

static inline int mv_isfinite(double x) {
    union { double d; uint64_t u; } u;
    u.d = x;
    return ((u.u >> 52) & 0x7ffu) != 0x7ffu;
}

static inline double mv_fabs(double x) {
    return __builtin_fabs(x);
}

static inline double mv_sqrt(double x) {
    return __builtin_sqrt(x);
}

static inline double mv_hypot(double x, double y) {
    double ax = mv_fabs(x);
    double ay = mv_fabs(y);
    if (ax < ay) {
        double tmp = ax;
        ax = ay;
        ay = tmp;
    }
    if (ax == 0.0) return 0.0;
    double r = ay / ax;
    return ax * mv_sqrt(1.0 + r * r);
}

static inline double mv_clamp(double v, double lo, double hi) {
    if (v < lo) return lo;
    if (v > hi) return hi;
    return v;
}

static inline double mv_floor(double x) {
    return __builtin_floor(x);
}

static inline double mv_round(double x) {
    return (x >= 0.0) ? mv_floor(x + 0.5) : -mv_floor(-x + 0.5);
}

static inline void mv_sincos(double x, double *out_sin, double *out_cos) {
    const double TWO_PI = 6.283185307179586476925286766559;
    const double PI     = 3.1415926535897932384626433832795;
    const double HALF_PI = 1.5707963267948966192313216916398;

    /* Range reduce to [-pi, pi] */
    double k = mv_floor((x + PI) / TWO_PI);
    double r = x - k * TWO_PI;

    /* Further reduce to [-pi/2, pi/2] tracking cosine sign */
    int cos_sign = 1;
    if (r > HALF_PI) {
        r = PI - r;
        cos_sign = -1;
    } else if (r < -HALF_PI) {
        r = -PI - r;
        cos_sign = -1;
    }

    double r2 = r * r;
    /* Degree-13 Taylor for sin, degree-14 for cos (error < 1e-13 on [-pi/2, pi/2]) */
    double s = r * (1.0
        + r2 * (-1.0 / 6.0
        + r2 * (1.0 / 120.0
        + r2 * (-1.0 / 5040.0
        + r2 * (1.0 / 362880.0
        + r2 * (-1.0 / 39916800.0
        + r2 * (1.0 / 6227020800.0)))))));
    double c = 1.0
        + r2 * (-1.0 / 2.0
        + r2 * (1.0 / 24.0
        + r2 * (-1.0 / 720.0
        + r2 * (1.0 / 40320.0
        + r2 * (-1.0 / 3628800.0
        + r2 * (1.0 / 479001600.0
        + r2 * (-1.0 / 87178291200.0)))))));

    if (out_sin != NULL) *out_sin = s;
    if (out_cos != NULL) *out_cos = (double)cos_sign * c;
}

/* Portable 128-bit integer representations for wasm32 */
typedef struct {
    uint64_t lo;
    int64_t hi;
} mv_i128;

typedef struct {
    uint64_t lo;
    uint64_t hi;
} mv_u128;

static inline mv_i128 mv_i128_from_i64(int64_t v) {
    mv_i128 out;
    out.lo = (uint64_t)v;
    out.hi = (v < 0) ? -1 : 0;
    return out;
}

static inline mv_i128 mv_i128_from_u64(uint64_t v) {
    mv_i128 out;
    out.lo = v;
    out.hi = 0;
    return out;
}

static inline int mv_i128_to_i64(mv_i128 v, int64_t *out) {
    int64_t lo_s = (int64_t)v.lo;
    if ((lo_s < 0 && v.hi == -1) || (lo_s >= 0 && v.hi == 0)) {
        if (out != NULL) *out = lo_s;
        return 1;
    }
    return 0;
}

static inline int mv_i128_to_u64(mv_i128 v, uint64_t *out) {
    if (v.hi == 0) {
        if (out != NULL) *out = v.lo;
        return 1;
    }
    return 0;
}

static inline double mv_i128_to_f64(mv_i128 v) {
    return (double)v.hi * 18446744073709551616.0 + (double)v.lo;
}

static inline double mv_u128_to_f64(mv_u128 v) {
    return (double)v.hi * 18446744073709551616.0 + (double)v.lo;
}

static inline int mv_i128_lt(mv_i128 a, mv_i128 b) {
    if (a.hi != b.hi) return a.hi < b.hi;
    return a.lo < b.lo;
}

/* -------------------------------------------------------------------------
 * String view & growable byte buffer
 * ------------------------------------------------------------------------- */

typedef struct {
    const char *ptr;
    uint32_t len;
} mv_str_view;

static inline mv_str_view mv_str_from_cstr(const char *s) {
    mv_str_view v = { s, mv_strlen(s) };
    return v;
}

static inline int mv_str_eq_n(mv_str_view a, const char *b, uint32_t b_len) {
    if (a.len != b_len) return 0;
    for (uint32_t i = 0; i < a.len; i++) {
        if (a.ptr[i] != b[i]) return 0;
    }
    return 1;
}

static inline int mv_str_eq(mv_str_view a, const char *cstr) {
    return mv_str_eq_n(a, cstr, mv_strlen(cstr));
}

static inline int mv_str_starts_with(const char *s, uint32_t len, const char *prefix) {
    uint32_t plen = mv_strlen(prefix);
    if (len < plen) return 0;
    for (uint32_t i = 0; i < plen; i++) {
        if (s[i] != prefix[i]) return 0;
    }
    return 1;
}

typedef struct {
    uint8_t *data;
    uint32_t len;
    uint32_t cap;
} mv_buf;

static inline void mv_buf_init(mv_buf *b) {
    b->data = NULL;
    b->len = 0;
    b->cap = 0;
}

static inline void mv_buf_clear(mv_buf *b) {
    b->len = 0;
}

static inline mv_str_view mv_buf_view(const mv_buf *b) {
    mv_str_view v = { (const char *)b->data, b->len };
    return v;
}

static inline void mv_buf_reserve(mv_buf *b, uint32_t extra) {
    if (extra > 0xffffffffu - b->len) mv_panic("buffer length overflow");
    uint32_t need = b->len + extra;
    if (need <= b->cap) return;
    uint32_t new_cap = b->cap == 0 ? 4096u : b->cap;
    while (new_cap < need) {
        if (new_cap > 0x7fffffffu) {
            new_cap = need;
            break;
        }
        new_cap *= 2u;
    }
    uint8_t *next = (uint8_t *)mv_alloc((size_t)new_cap);
    for (uint32_t i = 0; i < b->len; i++) {
        next[i] = b->data[i];
    }
    b->data = next;
    b->cap = new_cap;
}

static inline void mv_buf_write(mv_buf *b, const void *src, uint32_t n) {
    if (n == 0) return;
    mv_buf_reserve(b, n);
    const uint8_t *p = (const uint8_t *)src;
    for (uint32_t i = 0; i < n; i++) {
        b->data[b->len++] = p[i];
    }
}

static inline void mv_buf_u8(mv_buf *b, uint8_t v) {
    mv_buf_reserve(b, 1u);
    b->data[b->len++] = v;
}

static inline void mv_buf_u32(mv_buf *b, uint32_t v) {
    uint8_t tmp[4];
    tmp[0] = (uint8_t)(v & 0xffu);
    tmp[1] = (uint8_t)((v >> 8) & 0xffu);
    tmp[2] = (uint8_t)((v >> 16) & 0xffu);
    tmp[3] = (uint8_t)((v >> 24) & 0xffu);
    mv_buf_write(b, tmp, 4u);
}

static inline void mv_buf_patch_u32(mv_buf *b, uint32_t offset, uint32_t v) {
    if (offset > b->len || b->len - offset < 4u) mv_panic("patch offset out of bounds");
    b->data[offset + 0] = (uint8_t)(v & 0xffu);
    b->data[offset + 1] = (uint8_t)((v >> 8) & 0xffu);
    b->data[offset + 2] = (uint8_t)((v >> 16) & 0xffu);
    b->data[offset + 3] = (uint8_t)((v >> 24) & 0xffu);
}

static inline void mv_buf_u64(mv_buf *b, uint64_t v) {
    uint8_t tmp[8];
    for (int i = 0; i < 8; i++) tmp[i] = (uint8_t)((v >> (i * 8)) & 0xffu);
    mv_buf_write(b, tmp, 8u);
}

static inline void mv_buf_i128(mv_buf *b, mv_i128 v) {
    mv_buf_u64(b, v.lo);
    mv_buf_u64(b, (uint64_t)v.hi);
}

static inline void mv_buf_f64(mv_buf *b, double v) {
    union { double d; uint64_t u; } u;
    u.d = v;
    mv_buf_u64(b, u.u);
}

static inline void mv_buf_bytes(mv_buf *b, const void *src, uint32_t n) {
    mv_buf_u32(b, n);
    mv_buf_write(b, src, n);
}

static inline void mv_buf_str_n(mv_buf *b, const char *s, uint32_t n) {
    mv_buf_u32(b, n);
    mv_buf_write(b, s, n);
}

static inline void mv_buf_str(mv_buf *b, const char *s) {
    mv_buf_str_n(b, s, mv_strlen(s));
}

static inline void mv_buf_cstr(mv_buf *b, const char *s) {
    mv_buf_write(b, s, mv_strlen(s));
}

/* Freestanding number formatting into mv_buf (for tooltips, labels, paths) */
static inline void mv_buf_fmt_u64(mv_buf *b, uint64_t v) {
    char tmp[24];
    uint32_t n = 0;
    if (v == 0) {
        mv_buf_u8(b, '0');
        return;
    }
    while (v > 0) {
        tmp[n++] = (char)('0' + (v % 10u));
        v /= 10u;
    }
    for (uint32_t i = n; i > 0; i--) {
        mv_buf_u8(b, (uint8_t)tmp[i - 1]);
    }
}

static inline void mv_buf_fmt_i64(mv_buf *b, int64_t v) {
    if (v < 0) {
        mv_buf_u8(b, '-');
        uint64_t mag = (uint64_t)(-(v + 1)) + 1u;
        mv_buf_fmt_u64(b, mag);
    } else {
        mv_buf_fmt_u64(b, (uint64_t)v);
    }
}

static inline void mv_buf_fmt_f64(mv_buf *b, double v, uint32_t max_decimals) {
    if (!mv_isfinite(v)) {
        mv_buf_u8(b, '0');
        return;
    }
    if (v < 0.0) {
        mv_buf_u8(b, '-');
        v = -v;
    }
    if (v == 0.0) {
        mv_buf_u8(b, '0');
        return;
    }
    if (max_decimals > 6u) max_decimals = 6u;
    double scale = 1.0;
    for (uint32_t i = 0; i < max_decimals; i++) scale *= 10.0;
    if (v >= 1e15) {
        /* Large values: integer approximation */
        mv_buf_fmt_u64(b, (uint64_t)v);
        return;
    }
    uint64_t scaled = (uint64_t)mv_round(v * scale);
    uint64_t int_part = scaled / (uint64_t)scale;
    uint64_t frac_part = scaled % (uint64_t)scale;
    mv_buf_fmt_u64(b, int_part);
    if (max_decimals > 0 && frac_part > 0) {
        char frac[8];
        uint32_t len = max_decimals;
        for (uint32_t i = max_decimals; i > 0; i--) {
            frac[i - 1] = (char)('0' + (frac_part % 10u));
            frac_part /= 10u;
        }
        while (len > 0 && frac[len - 1] == '0') len--;
        if (len > 0) {
            mv_buf_u8(b, '.');
            mv_buf_write(b, frac, len);
        }
    }
}

/* -------------------------------------------------------------------------
 * Colors
 * ------------------------------------------------------------------------- */

#define MV_COLOR_NONE        ((uint32_t)1u << 24)
#define MV_COLOR_TRANSPARENT ((uint32_t)2u << 24)

static inline uint32_t mv_rgb(uint8_t r, uint8_t g, uint8_t b) {
    return ((uint32_t)r << 16) | ((uint32_t)g << 8) | (uint32_t)b;
}

static inline uint32_t mv_hex(uint32_t rgb) {
    return rgb & 0x00ffffffu;
}

typedef struct {
    uint32_t color;
    double opacity;
} mv_rgba_color;

static inline mv_rgba_color mv_rgba(uint8_t r, uint8_t g, uint8_t b, double alpha) {
    mv_rgba_color c;
    c.color = mv_rgb(r, g, b);
    c.opacity = mv_clamp(alpha, 0.0, 1.0);
    return c;
}

static inline int mv_hex_nibble(char c) {
    if (c >= '0' && c <= '9') return c - '0';
    if (c >= 'a' && c <= 'f') return 10 + (c - 'a');
    if (c >= 'A' && c <= 'F') return 10 + (c - 'A');
    return -1;
}

static inline int mv_color_parse(const char *s, uint32_t len, uint32_t *out) {
    if (s == NULL || len != 7u || s[0] != '#') return 0;
    uint32_t val = 0;
    for (uint32_t i = 1; i < 7u; i++) {
        int nib = mv_hex_nibble(s[i]);
        if (nib < 0) return 0;
        val = (val << 4) | (uint32_t)nib;
    }
    if (out != NULL) *out = val;
    return 1;
}

/* -------------------------------------------------------------------------
 * Zero-copy microscope_visual_v1 input value decoder
 * ------------------------------------------------------------------------- */

typedef enum {
    MV_VAL_NULL      = 0,
    MV_VAL_BOOL      = 1,
    MV_VAL_NUM       = 3,
    MV_VAL_INT       = 4,
    MV_VAL_WIDE      = 5,
    MV_VAL_STR       = 6,
    MV_VAL_LIST      = 7,
    MV_VAL_RECORD    = 8,
    MV_VAL_ARRAY     = 9,
    MV_VAL_TABLE     = 10,
    MV_VAL_ENUM      = 11,
    MV_VAL_MAP       = 12,
    MV_VAL_TABLE_ROW = 13,
    MV_VAL_INVALID   = 255
} mv_val_kind;

typedef enum {
    MV_ARR_U8         = 0,
    MV_ARR_U8_CLAMPED = 1,
    MV_ARR_I8         = 2,
    MV_ARR_U16        = 3,
    MV_ARR_I16        = 4,
    MV_ARR_U32        = 5,
    MV_ARR_I32        = 6,
    MV_ARR_U64        = 7,
    MV_ARR_I64        = 8,
    MV_ARR_F32        = 9,
    MV_ARR_F64        = 10
} mv_array_kind;

typedef struct {
    const uint8_t *buf;
    uint32_t buf_len;
    uint32_t start;
    uint32_t end;
    uint8_t kind;        /* mv_val_kind */
    uint8_t inline_kind; /* 0 = wire, 1 = bool, 2 = f64, 3 = i128, 4 = str, 5 = table_row */
    uint8_t bool_val;
    uint8_t array_kind;
    uint32_t table_row;
    double num_val;
    mv_i128 int_val;
    mv_str_view str_val;
} mv_val;

static inline mv_val mv_val_invalid(void) {
    mv_val v;
    v.buf = NULL;
    v.buf_len = 0;
    v.start = 0;
    v.end = 0;
    v.kind = MV_VAL_INVALID;
    v.inline_kind = 0;
    v.bool_val = 0;
    v.array_kind = 0;
    v.table_row = 0;
    v.num_val = 0.0;
    v.int_val.lo = 0;
    v.int_val.hi = 0;
    v.str_val.ptr = NULL;
    v.str_val.len = 0;
    return v;
}

static inline mv_val mv_val_null(void) {
    mv_val v = mv_val_invalid();
    v.kind = MV_VAL_NULL;
    v.inline_kind = 1;
    return v;
}

static inline uint16_t mv__read_u16_le(const uint8_t *p) {
    return (uint16_t)p[0] | ((uint16_t)p[1] << 8);
}

static inline uint32_t mv__read_u32_le(const uint8_t *p) {
    return (uint32_t)p[0]
         | ((uint32_t)p[1] << 8)
         | ((uint32_t)p[2] << 16)
         | ((uint32_t)p[3] << 24);
}

static inline uint64_t mv__read_u64_le(const uint8_t *p) {
    return (uint64_t)mv__read_u32_le(p)
         | ((uint64_t)mv__read_u32_le(p + 4) << 32);
}

static inline double mv__read_f64_le(const uint8_t *p) {
    union { uint64_t u; double d; } u;
    u.u = mv__read_u64_le(p);
    return u.d;
}

static inline float mv__read_f32_le(const uint8_t *p) {
    union { uint32_t u; float f; } u;
    u.u = mv__read_u32_le(p);
    return u.f;
}

static inline mv_i128 mv__read_i128_le(const uint8_t *p) {
    mv_i128 v;
    v.lo = mv__read_u64_le(p);
    v.hi = (int64_t)mv__read_u64_le(p + 8);
    return v;
}

static inline mv_u128 mv__read_u128_le(const uint8_t *p) {
    mv_u128 v;
    v.lo = mv__read_u64_le(p);
    v.hi = mv__read_u64_le(p + 8);
    return v;
}

static inline uint32_t mv__array_elem_size(uint8_t kind) {
    switch (kind) {
        case MV_ARR_U8:
        case MV_ARR_U8_CLAMPED:
        case MV_ARR_I8:
            return 1u;
        case MV_ARR_U16:
        case MV_ARR_I16:
            return 2u;
        case MV_ARR_U32:
        case MV_ARR_I32:
        case MV_ARR_F32:
            return 4u;
        case MV_ARR_U64:
        case MV_ARR_I64:
        case MV_ARR_F64:
            return 8u;
        default:
            return 0u;
    }
}

static inline int mv__take(uint32_t len, uint32_t *at, uint32_t n) {
    if (n > len - *at) return 0;
    *at += n;
    return 1;
}

static inline int mv__skip_str(const uint8_t *buf, uint32_t len, uint32_t *at, mv_str_view *out) {
    if (len - *at < 4u) return 0;
    uint32_t n = mv__read_u32_le(buf + *at);
    *at += 4u;
    if (n > len - *at) return 0;
    if (out != NULL) {
        out->ptr = (const char *)(buf + *at);
        out->len = n;
    }
    *at += n;
    return 1;
}

static inline int mv__skip_validity(const uint8_t *buf, uint32_t len, uint32_t *at,
                                    uint32_t row_count, const uint8_t **out_bits) {
    if (*at >= len) return 0;
    uint8_t flag = buf[(*at)++];
    if (flag == 0) {
        if (out_bits != NULL) *out_bits = NULL;
        return 1;
    }
    if (flag == 1) {
        uint32_t bitmap_len = (row_count + 7u) / 8u;
        if (bitmap_len > len - *at) return 0;
        if (out_bits != NULL) *out_bits = buf + *at;
        *at += bitmap_len;
        return 1;
    }
    return 0;
}

static inline int mv__skip_value(const uint8_t *buf, uint32_t len, uint32_t *at, uint32_t depth);

static inline int mv__skip_column(const uint8_t *buf, uint32_t len, uint32_t *at,
                                  uint32_t row_count, uint32_t depth) {
    if (*at >= len) return 0;
    uint8_t col_kind = buf[(*at)++];
    switch (col_kind) {
        case 0: /* Nulls */
            return 1;
        case 1: /* F64 */
            if (!mv__skip_validity(buf, len, at, row_count, NULL)) return 0;
            if (row_count > (len - *at) / 8u) return 0;
            *at += row_count * 8u;
            return 1;
        case 2: /* I128 */
            if (!mv__skip_validity(buf, len, at, row_count, NULL)) return 0;
            if (row_count > (len - *at) / 16u) return 0;
            *at += row_count * 16u;
            return 1;
        case 3: { /* Bool */
            if (!mv__skip_validity(buf, len, at, row_count, NULL)) return 0;
            uint32_t bits_len = (row_count + 7u) / 8u;
            return mv__take(len, at, bits_len);
        }
        case 4: { /* Str */
            if (!mv__skip_validity(buf, len, at, row_count, NULL)) return 0;
            if (row_count == 0xffffffffu) return 0;
            uint32_t offset_count = row_count + 1u;
            if (offset_count > (len - *at) / 4u) return 0;
            const uint8_t *offsets = buf + *at;
            *at += offset_count * 4u;
            uint32_t total = mv__read_u32_le(offsets + row_count * 4u);
            return mv__take(len, at, total);
        }
        case 5: /* Any */
            for (uint32_t r = 0; r < row_count; r++) {
                if (!mv__skip_value(buf, len, at, depth + 1u)) return 0;
            }
            return 1;
        default:
            return 0;
    }
}

static inline int mv__skip_value(const uint8_t *buf, uint32_t len, uint32_t *at, uint32_t depth) {
    if (depth > MV_MAX_VALUE_DEPTH || *at >= len) return 0;
    uint8_t tag = buf[(*at)++];
    switch (tag) {
        case 0: /* Null */
        case 1: /* Bool(false) */
        case 2: /* Bool(true) */
            return 1;
        case 3: /* Num(f64) */
            return mv__take(len, at, 8u);
        case 4: /* Int(i128) */
        case 5: /* Wide(u128) */
            return mv__take(len, at, 16u);
        case 6: /* Str */
            return mv__skip_str(buf, len, at, NULL);
        case 7: { /* List */
            if (len - *at < 4u) return 0;
            uint32_t n = mv__read_u32_le(buf + *at);
            *at += 4u;
            for (uint32_t i = 0; i < n; i++) {
                if (!mv__skip_value(buf, len, at, depth + 1u)) return 0;
            }
            return 1;
        }
        case 8: { /* Record */
            if (len - *at < 4u) return 0;
            uint32_t n = mv__read_u32_le(buf + *at);
            *at += 4u;
            for (uint32_t i = 0; i < n; i++) {
                if (!mv__skip_str(buf, len, at, NULL)) return 0;
                if (!mv__skip_value(buf, len, at, depth + 1u)) return 0;
            }
            return 1;
        }
        case 9: { /* Array */
            if (*at >= len) return 0;
            uint8_t ak = buf[(*at)++];
            if (ak > MV_ARR_F64) return 0;
            if (len - *at < 4u) return 0;
            uint32_t n = mv__read_u32_le(buf + *at);
            *at += 4u;
            return mv__take(len, at, n);
        }
        case 10: { /* Table */
            if (len - *at < 8u) return 0;
            uint32_t rows = mv__read_u32_le(buf + *at);
            uint32_t cols = mv__read_u32_le(buf + *at + 4u);
            *at += 8u;
            for (uint32_t c = 0; c < cols; c++) {
                if (!mv__skip_str(buf, len, at, NULL)) return 0;
                if (!mv__skip_column(buf, len, at, rows, depth)) return 0;
            }
            return 1;
        }
        case 11: { /* Enum */
            if (*at >= len) return 0;
            uint8_t has_name = buf[(*at)++];
            if (has_name == 1) {
                if (!mv__skip_str(buf, len, at, NULL)) return 0;
            } else if (has_name != 0) {
                return 0;
            }
            return mv__skip_value(buf, len, at, depth + 1u);
        }
        case 12: { /* Map */
            if (len - *at < 4u) return 0;
            uint32_t n = mv__read_u32_le(buf + *at);
            *at += 4u;
            for (uint32_t i = 0; i < n; i++) {
                if (!mv__skip_value(buf, len, at, depth + 1u)) return 0;
                if (!mv__skip_value(buf, len, at, depth + 1u)) return 0;
            }
            return 1;
        }
        default:
            return 0;
    }
}

static inline mv_val mv__parse_val_at(const uint8_t *buf, uint32_t len, uint32_t *at) {
    uint32_t start = *at;
    if (!mv__skip_value(buf, len, at, 0)) return mv_val_invalid();
    mv_val v = mv_val_invalid();
    v.buf = buf;
    v.buf_len = len;
    v.start = start;
    v.end = *at;
    uint8_t tag = buf[start];
    if (tag == 1 || tag == 2) {
        v.kind = MV_VAL_BOOL;
        v.bool_val = (tag == 2) ? 1 : 0;
    } else {
        v.kind = tag;
        if (tag == 9) {
            v.array_kind = buf[start + 1];
        }
    }
    return v;
}

static inline mv_val mv_val_parse(const uint8_t *buf, uint32_t len) {
    if (buf == NULL || len == 0) return mv_val_invalid();
    uint32_t at = 0;
    return mv__parse_val_at(buf, len, &at);
}

static inline int mv_val_is_valid(mv_val v) { return v.kind != MV_VAL_INVALID; }
static inline int mv_val_is_null(mv_val v) { return v.kind == MV_VAL_NULL; }

static inline int mv_val_as_bool(mv_val v, int *out) {
    if (v.kind != MV_VAL_BOOL) return 0;
    if (out != NULL) *out = (int)v.bool_val;
    return 1;
}

static inline int mv_val_as_f64(mv_val v, double *out) {
    if (v.kind == MV_VAL_NUM) {
        double d = (v.inline_kind == 2) ? v.num_val : mv__read_f64_le(v.buf + v.start + 1);
        if (out != NULL) *out = d;
        return 1;
    }
    if (v.kind == MV_VAL_INT) {
        mv_i128 iv = (v.inline_kind == 3) ? v.int_val : mv__read_i128_le(v.buf + v.start + 1);
        if (out != NULL) *out = mv_i128_to_f64(iv);
        return 1;
    }
    if (v.kind == MV_VAL_WIDE) {
        mv_u128 uv = mv__read_u128_le(v.buf + v.start + 1);
        if (out != NULL) *out = mv_u128_to_f64(uv);
        return 1;
    }
    return 0;
}

static inline int mv_val_as_i128(mv_val v, mv_i128 *out) {
    if (v.kind == MV_VAL_INT) {
        mv_i128 iv = (v.inline_kind == 3) ? v.int_val : mv__read_i128_le(v.buf + v.start + 1);
        if (out != NULL) *out = iv;
        return 1;
    }
    if (v.kind == MV_VAL_NUM) {
        double d = (v.inline_kind == 2) ? v.num_val : mv__read_f64_le(v.buf + v.start + 1);
        if (mv_isfinite(d) && mv_floor(d) == d && mv_fabs(d) < 9007199254740992.0) {
            if (out != NULL) *out = mv_i128_from_i64((int64_t)d);
            return 1;
        }
    }
    return 0;
}

static inline int mv_val_as_u128(mv_val v, mv_u128 *out) {
    if (v.kind == MV_VAL_WIDE) {
        if (out != NULL) *out = mv__read_u128_le(v.buf + v.start + 1);
        return 1;
    }
    mv_i128 iv;
    if (mv_val_as_i128(v, &iv) && iv.hi >= 0) {
        if (out != NULL) {
            out->lo = iv.lo;
            out->hi = (uint64_t)iv.hi;
        }
        return 1;
    }
    return 0;
}

static inline int mv_val_as_i64(mv_val v, int64_t *out) {
    mv_i128 iv;
    if (!mv_val_as_i128(v, &iv)) return 0;
    return mv_i128_to_i64(iv, out);
}

static inline int mv_val_as_u64(mv_val v, uint64_t *out) {
    mv_u128 uv;
    if (!mv_val_as_u128(v, &uv) || uv.hi != 0) return 0;
    if (out != NULL) *out = uv.lo;
    return 1;
}

static inline int mv_val_as_str(mv_val v, mv_str_view *out) {
    if (v.kind != MV_VAL_STR) return 0;
    if (v.inline_kind == 4) {
        if (out != NULL) *out = v.str_val;
        return 1;
    }
    uint32_t slen = mv__read_u32_le(v.buf + v.start + 1);
    if (out != NULL) {
        out->ptr = (const char *)(v.buf + v.start + 5);
        out->len = slen;
    }
    return 1;
}

static inline int mv_val_as_bytes(mv_val v, const uint8_t **out_ptr, uint32_t *out_len,
                                uint8_t *out_array_kind) {
    if (v.kind == MV_VAL_ARRAY) {
        uint8_t ak = v.buf[v.start + 1];
        uint32_t blen = mv__read_u32_le(v.buf + v.start + 2);
        if (out_ptr != NULL) *out_ptr = v.buf + v.start + 6;
        if (out_len != NULL) *out_len = blen;
        if (out_array_kind != NULL) *out_array_kind = ak;
        return 1;
    }
    if (v.kind == MV_VAL_STR) {
        mv_str_view sv;
        if (!mv_val_as_str(v, &sv)) return 0;
        if (out_ptr != NULL) *out_ptr = (const uint8_t *)sv.ptr;
        if (out_len != NULL) *out_len = sv.len;
        if (out_array_kind != NULL) *out_array_kind = MV_ARR_U8;
        return 1;
    }
    return 0;
}

static inline uint32_t mv_val_len(mv_val v) {
    switch (v.kind) {
        case MV_VAL_LIST:
        case MV_VAL_RECORD:
        case MV_VAL_MAP:
        case MV_VAL_TABLE:
            return mv__read_u32_le(v.buf + v.start + 1);
        case MV_VAL_ARRAY: {
            uint8_t ak = v.buf[v.start + 1];
            uint32_t sz = mv__array_elem_size(ak);
            if (sz == 0) return 0;
            return mv__read_u32_le(v.buf + v.start + 2) / sz;
        }
        case MV_VAL_TABLE_ROW:
            return mv__read_u32_le(v.buf + v.start + 5);
        default:
            return 0;
    }
}

static inline mv_val mv__array_at(mv_val v, uint32_t idx) {
    uint8_t ak = v.buf[v.start + 1];
    uint32_t sz = mv__array_elem_size(ak);
    uint32_t blen = mv__read_u32_le(v.buf + v.start + 2);
    if (sz == 0 || idx >= blen / sz) return mv_val_invalid();
    const uint8_t *p = v.buf + v.start + 6 + idx * sz;
    mv_val out = mv_val_invalid();
    switch (ak) {
        case MV_ARR_U8:
        case MV_ARR_U8_CLAMPED:
            out.kind = MV_VAL_NUM; out.inline_kind = 2; out.num_val = (double)p[0]; return out;
        case MV_ARR_I8:
            out.kind = MV_VAL_NUM; out.inline_kind = 2; out.num_val = (double)(int8_t)p[0]; return out;
        case MV_ARR_U16:
            out.kind = MV_VAL_NUM; out.inline_kind = 2; out.num_val = (double)mv__read_u16_le(p); return out;
        case MV_ARR_I16:
            out.kind = MV_VAL_NUM; out.inline_kind = 2; out.num_val = (double)(int16_t)mv__read_u16_le(p); return out;
        case MV_ARR_U32:
            out.kind = MV_VAL_NUM; out.inline_kind = 2; out.num_val = (double)mv__read_u32_le(p); return out;
        case MV_ARR_I32:
            out.kind = MV_VAL_NUM; out.inline_kind = 2; out.num_val = (double)(int32_t)mv__read_u32_le(p); return out;
        case MV_ARR_F32:
            out.kind = MV_VAL_NUM; out.inline_kind = 2; out.num_val = (double)mv__read_f32_le(p); return out;
        case MV_ARR_F64:
            out.kind = MV_VAL_NUM; out.inline_kind = 2; out.num_val = mv__read_f64_le(p); return out;
        case MV_ARR_U64:
            out.kind = MV_VAL_INT; out.inline_kind = 3; out.int_val = mv_i128_from_u64(mv__read_u64_le(p)); return out;
        case MV_ARR_I64:
            out.kind = MV_VAL_INT; out.inline_kind = 3; out.int_val = mv_i128_from_i64((int64_t)mv__read_u64_le(p)); return out;
        default:
            return mv_val_invalid();
    }
}

static inline mv_val mv__table_read_cell(const uint8_t *buf, uint32_t end,
                                         uint32_t col_data_at, uint32_t row_count,
                                         uint32_t row) {
    uint32_t at = col_data_at;
    if (at >= end || row >= row_count) return mv_val_invalid();
    uint8_t col_kind = buf[at++];
    const uint8_t *valid_bits = NULL;
    mv_val out = mv_val_invalid();
    switch (col_kind) {
        case 0: /* Nulls */
            return mv_val_null();
        case 1: /* F64 */
            if (!mv__skip_validity(buf, end, &at, row_count, &valid_bits)) return mv_val_invalid();
            if (valid_bits != NULL && (((valid_bits[row / 8u] >> (row % 8u)) & 1u) == 0)) {
                return mv_val_null();
            }
            out.kind = MV_VAL_NUM;
            out.inline_kind = 2;
            out.num_val = mv__read_f64_le(buf + at + row * 8u);
            return out;
        case 2: /* I128 */
            if (!mv__skip_validity(buf, end, &at, row_count, &valid_bits)) return mv_val_invalid();
            if (valid_bits != NULL && (((valid_bits[row / 8u] >> (row % 8u)) & 1u) == 0)) {
                return mv_val_null();
            }
            out.kind = MV_VAL_INT;
            out.inline_kind = 3;
            out.int_val = mv__read_i128_le(buf + at + row * 16u);
            return out;
        case 3: /* Bool */
            if (!mv__skip_validity(buf, end, &at, row_count, &valid_bits)) return mv_val_invalid();
            if (valid_bits != NULL && (((valid_bits[row / 8u] >> (row % 8u)) & 1u) == 0)) {
                return mv_val_null();
            }
            out.kind = MV_VAL_BOOL;
            out.inline_kind = 1;
            out.bool_val = (uint8_t)((buf[at + row / 8u] >> (row % 8u)) & 1u);
            return out;
        case 4: { /* Str */
            if (!mv__skip_validity(buf, end, &at, row_count, &valid_bits)) return mv_val_invalid();
            if (valid_bits != NULL && (((valid_bits[row / 8u] >> (row % 8u)) & 1u) == 0)) {
                return mv_val_null();
            }
            const uint8_t *offsets = buf + at;
            const uint8_t *data = offsets + (row_count + 1u) * 4u;
            uint32_t o0 = mv__read_u32_le(offsets + row * 4u);
            uint32_t o1 = mv__read_u32_le(offsets + (row + 1u) * 4u);
            if (o1 < o0 || (size_t)(data - buf) + o1 > end) return mv_val_invalid();
            out.kind = MV_VAL_STR;
            out.inline_kind = 4;
            out.str_val.ptr = (const char *)(data + o0);
            out.str_val.len = o1 - o0;
            return out;
        }
        case 5: { /* Any */
            for (uint32_t r = 0; r < row; r++) {
                if (!mv__skip_value(buf, end, &at, 1u)) return mv_val_invalid();
            }
            return mv__parse_val_at(buf, end, &at);
        }
        default:
            return mv_val_invalid();
    }
}

static inline mv_val mv_val_at(mv_val v, uint32_t idx) {
    if (v.kind == MV_VAL_LIST) {
        uint32_t count = mv__read_u32_le(v.buf + v.start + 1);
        if (idx >= count) return mv_val_invalid();
        uint32_t at = v.start + 5u;
        for (uint32_t i = 0; i < idx; i++) {
            if (!mv__skip_value(v.buf, v.end, &at, 1u)) return mv_val_invalid();
        }
        return mv__parse_val_at(v.buf, v.end, &at);
    }
    if (v.kind == MV_VAL_ARRAY) {
        return mv__array_at(v, idx);
    }
    if (v.kind == MV_VAL_TABLE) {
        uint32_t rows = mv__read_u32_le(v.buf + v.start + 1);
        if (idx >= rows) return mv_val_invalid();
        mv_val row = mv_val_invalid();
        row.buf = v.buf;
        row.buf_len = v.buf_len;
        row.start = v.start;
        row.end = v.end;
        row.kind = MV_VAL_TABLE_ROW;
        row.inline_kind = 5;
        row.table_row = idx;
        return row;
    }
    return mv_val_invalid();
}

static inline mv_val mv_val_member_n(mv_val v, const char *key, uint32_t key_len) {
    if (v.kind == MV_VAL_RECORD) {
        uint32_t count = mv__read_u32_le(v.buf + v.start + 1);
        uint32_t at = v.start + 5u;
        for (uint32_t i = 0; i < count; i++) {
            mv_str_view k;
            if (!mv__skip_str(v.buf, v.end, &at, &k)) return mv_val_invalid();
            if (mv_str_eq_n(k, key, key_len)) {
                return mv__parse_val_at(v.buf, v.end, &at);
            }
            if (!mv__skip_value(v.buf, v.end, &at, 1u)) return mv_val_invalid();
        }
        return mv_val_invalid();
    }
    if (v.kind == MV_VAL_TABLE_ROW) {
        uint32_t rows = mv__read_u32_le(v.buf + v.start + 1);
        uint32_t cols = mv__read_u32_le(v.buf + v.start + 5);
        uint32_t at = v.start + 9u;
        for (uint32_t c = 0; c < cols; c++) {
            mv_str_view cname;
            if (!mv__skip_str(v.buf, v.end, &at, &cname)) return mv_val_invalid();
            if (mv_str_eq_n(cname, key, key_len)) {
                return mv__table_read_cell(v.buf, v.end, at, rows, v.table_row);
            }
            if (!mv__skip_column(v.buf, v.end, &at, rows, 0)) return mv_val_invalid();
        }
        return mv_val_invalid();
    }
    return mv_val_invalid();
}

static inline mv_val mv_val_member(mv_val v, const char *key) {
    return mv_val_member_n(v, key, mv_strlen(key));
}

/* Returns field if present and not null (matches Rust Value::get). */
static inline mv_val mv_val_get_n(mv_val v, const char *key, uint32_t key_len) {
    mv_val m = mv_val_member_n(v, key, key_len);
    return (m.kind == MV_VAL_NULL) ? mv_val_invalid() : m;
}

static inline mv_val mv_val_get(mv_val v, const char *key) {
    return mv_val_get_n(v, key, mv_strlen(key));
}

static inline int mv_val_enum_name(mv_val v, mv_str_view *out) {
    if (v.kind != MV_VAL_ENUM) return 0;
    uint32_t at = v.start + 1u;
    if (at >= v.end || v.buf[at] != 1u) return 0;
    at++;
    return mv__skip_str(v.buf, v.end, &at, out);
}

static inline mv_val mv_val_enum_value(mv_val v) {
    if (v.kind != MV_VAL_ENUM) return mv_val_invalid();
    uint32_t at = v.start + 1u;
    if (at >= v.end) return mv_val_invalid();
    uint8_t has_name = v.buf[at++];
    if (has_name == 1u) {
        if (!mv__skip_str(v.buf, v.end, &at, NULL)) return mv_val_invalid();
    } else if (has_name != 0u) {
        return mv_val_invalid();
    }
    return mv__parse_val_at(v.buf, v.end, &at);
}

/* O(N) iterators for List/Array/Table, Record/TableRow, and Map */
typedef struct {
    mv_val parent;
    uint32_t index;
    uint32_t count;
    uint32_t at;
} mv_list_iter;

static inline mv_list_iter mv_list_iter_init(mv_val v) {
    mv_list_iter it;
    it.parent = v;
    it.index = 0;
    it.count = 0;
    it.at = 0;
    if (v.kind == MV_VAL_LIST) {
        it.count = mv__read_u32_le(v.buf + v.start + 1);
        it.at = v.start + 5u;
    } else if (v.kind == MV_VAL_ARRAY || v.kind == MV_VAL_TABLE) {
        it.count = mv_val_len(v);
    }
    return it;
}

static inline int mv_list_iter_next(mv_list_iter *it, mv_val *out) {
    if (it->index >= it->count) return 0;
    if (it->parent.kind == MV_VAL_LIST) {
        mv_val v = mv__parse_val_at(it->parent.buf, it->parent.end, &it->at);
        if (!mv_val_is_valid(v)) return 0;
        if (out != NULL) *out = v;
        it->index++;
        return 1;
    }
    mv_val v = mv_val_at(it->parent, it->index);
    if (!mv_val_is_valid(v)) return 0;
    if (out != NULL) *out = v;
    it->index++;
    return 1;
}

typedef struct {
    mv_val parent;
    uint32_t index;
    uint32_t count;
    uint32_t at;
    uint32_t table_rows;
} mv_record_iter;

static inline mv_record_iter mv_record_iter_init(mv_val v) {
    mv_record_iter it;
    it.parent = v;
    it.index = 0;
    it.count = 0;
    it.at = 0;
    it.table_rows = 0;
    if (v.kind == MV_VAL_RECORD) {
        it.count = mv__read_u32_le(v.buf + v.start + 1);
        it.at = v.start + 5u;
    } else if (v.kind == MV_VAL_TABLE_ROW) {
        it.table_rows = mv__read_u32_le(v.buf + v.start + 1);
        it.count = mv__read_u32_le(v.buf + v.start + 5);
        it.at = v.start + 9u;
    }
    return it;
}

static inline int mv_record_iter_next(mv_record_iter *it, mv_str_view *out_key, mv_val *out_val) {
    if (it->index >= it->count) return 0;
    mv_str_view key;
    if (!mv__skip_str(it->parent.buf, it->parent.end, &it->at, &key)) return 0;
    mv_val val;
    if (it->parent.kind == MV_VAL_RECORD) {
        val = mv__parse_val_at(it->parent.buf, it->parent.end, &it->at);
    } else {
        val = mv__table_read_cell(it->parent.buf, it->parent.end, it->at,
                                  it->table_rows, it->parent.table_row);
        if (!mv__skip_column(it->parent.buf, it->parent.end, &it->at, it->table_rows, 0)) {
            return 0;
        }
    }
    if (!mv_val_is_valid(val)) return 0;
    if (out_key != NULL) *out_key = key;
    if (out_val != NULL) *out_val = val;
    it->index++;
    return 1;
}

typedef struct {
    mv_val parent;
    uint32_t index;
    uint32_t count;
    uint32_t at;
} mv_map_iter;

static inline mv_map_iter mv_map_iter_init(mv_val v) {
    mv_map_iter it;
    it.parent = v;
    it.index = 0;
    it.count = 0;
    it.at = 0;
    if (v.kind == MV_VAL_MAP) {
        it.count = mv__read_u32_le(v.buf + v.start + 1);
        it.at = v.start + 5u;
    }
    return it;
}

static inline int mv_map_iter_next(mv_map_iter *it, mv_val *out_key, mv_val *out_val) {
    if (it->index >= it->count) return 0;
    mv_val k = mv__parse_val_at(it->parent.buf, it->parent.end, &it->at);
    mv_val v = mv__parse_val_at(it->parent.buf, it->parent.end, &it->at);
    if (!mv_val_is_valid(k) || !mv_val_is_valid(v)) return 0;
    if (out_key != NULL) *out_key = k;
    if (out_val != NULL) *out_val = v;
    it->index++;
    return 1;
}

/* -------------------------------------------------------------------------
 * Theme, Context, State, Message
 * ------------------------------------------------------------------------- */

typedef struct {
    uint32_t ink;
    uint32_t ink2;
    uint32_t ink3;
    uint32_t paper;
    uint32_t surface;
    uint32_t line;
    uint32_t accent;
    uint32_t changed;
    uint32_t good;
    uint32_t bad;
    uint8_t dark;
    uint32_t series[MV_MAX_PALETTE_SLOTS];
    uint32_t series_len;
    uint32_t heat[MV_MAX_PALETTE_SLOTS];
    uint32_t heat_len;
} mv_theme;

static inline mv_theme mv_theme_default(void) {
    mv_theme t;
    t.ink     = mv_hex(0x1b2230);
    t.ink2    = mv_hex(0x3f4756);
    t.ink3    = mv_hex(0x565e6d);
    t.paper   = mv_hex(0xf6f7f9);
    t.surface = mv_hex(0xffffff);
    t.line    = mv_hex(0xd8dce3);
    t.accent  = mv_hex(0x2463c4);
    t.changed = mv_hex(0xa85b00);
    t.good    = mv_hex(0x1f7a4d);
    t.bad     = mv_hex(0xc0322b);
    t.dark    = 0;
    t.series[0] = mv_hex(0x2463c4);
    t.series[1] = mv_hex(0xd97b1c);
    t.series[2] = mv_hex(0x3b8f4e);
    t.series[3] = mv_hex(0xc9a21b);
    t.series[4] = mv_hex(0x8a54c2);
    t.series[5] = mv_hex(0x1c97a0);
    t.series[6] = mv_hex(0xd977a8);
    t.series[7] = mv_hex(0x6a5a3a);
    t.series_len = 8u;
    t.heat[0] = mv_hex(0xf2f5fb);
    t.heat[1] = mv_hex(0xd2dff3);
    t.heat[2] = mv_hex(0xa8c1e8);
    t.heat[3] = mv_hex(0x7a9fdb);
    t.heat[4] = mv_hex(0x2463c4);
    t.heat[5] = mv_hex(0x214f95);
    t.heat[6] = mv_hex(0x1e3966);
    t.heat_len = 7u;
    return t;
}

static inline uint32_t mv_theme_series(const mv_theme *t, uint32_t nth) {
    if (nth < t->series_len) return t->series[nth];
    return t->ink3;
}

static inline uint32_t mv_theme_heat(const mv_theme *t, double amount) {
    if (t->heat_len == 0) return t->accent;
    if (t->heat_len == 1) return t->heat[0];
    double clamped = mv_isfinite(amount) ? mv_clamp(amount, 0.0, 1.0) : 0.0;
    double scaled = clamped * (double)(t->heat_len - 1u);
    uint32_t step = (uint32_t)scaled;
    if (step >= t->heat_len - 1u) return t->heat[t->heat_len - 1u];
    double frac = scaled - (double)step;
    uint32_t a = t->heat[step];
    uint32_t b = t->heat[step + 1u];
    uint8_t ar = (uint8_t)((a >> 16) & 0xffu), ag = (uint8_t)((a >> 8) & 0xffu), ab = (uint8_t)(a & 0xffu);
    uint8_t br = (uint8_t)((b >> 16) & 0xffu), bg = (uint8_t)((b >> 8) & 0xffu), bb = (uint8_t)(b & 0xffu);
    uint8_t r = (uint8_t)mv_round((double)ar + ((double)br - (double)ar) * frac);
    uint8_t g = (uint8_t)mv_round((double)ag + ((double)bg - (double)ag) * frac);
    uint8_t bl = (uint8_t)mv_round((double)ab + ((double)bb - (double)ab) * frac);
    return mv_rgb(r, g, bl);
}

static inline void mv__read_palette_color(mv_val palette, const char *name, uint32_t *dst) {
    mv_str_view sv;
    uint32_t c;
    if (mv_val_as_str(mv_val_get(palette, name), &sv) && mv_color_parse(sv.ptr, sv.len, &c)) {
        *dst = c;
    }
}

static inline void mv__read_palette_list(mv_val palette, const char *name,
                                         uint32_t *dst, uint32_t *dst_len) {
    mv_val list = mv_val_get(palette, name);
    if (list.kind != MV_VAL_LIST) return;
    mv_list_iter it = mv_list_iter_init(list);
    mv_val item;
    uint32_t n = 0;
    while (n < MV_MAX_PALETTE_SLOTS && mv_list_iter_next(&it, &item)) {
        mv_str_view sv;
        uint32_t c;
        if (mv_val_as_str(item, &sv) && mv_color_parse(sv.ptr, sv.len, &c)) {
            dst[n++] = c;
        }
    }
    if (n > 0) *dst_len = n;
}

typedef struct {
    double width;
    double height;
    mv_theme theme;
    mv_val previous;
    mv_val paths;
    mv_val path_offsets;
    mv_val zones;
    mv_val state;
    mv_val controls;
    mv_str_view selected;
    int has_selected;
    mv_str_view hover;
    int has_hover;
    mv_val raw;
} mv_context;

typedef struct {
    mv_val root;
    mv_val input;
    mv_context ctx;
    mv_val state;
} mv_message;

static inline int mv_parse_message_bytes(const uint8_t *buf, uint32_t len, mv_message *out) {
    out->root = mv_val_invalid();
    out->input = mv_val_invalid();
    out->state = mv_val_invalid();
    out->ctx.width = 640.0;
    out->ctx.height = 240.0;
    out->ctx.theme = mv_theme_default();
    out->ctx.previous = mv_val_invalid();
    out->ctx.paths = mv_val_invalid();
    out->ctx.path_offsets = mv_val_invalid();
    out->ctx.zones = mv_val_invalid();
    out->ctx.state = mv_val_invalid();
    out->ctx.controls = mv_val_invalid();
    out->ctx.selected.ptr = NULL;
    out->ctx.selected.len = 0;
    out->ctx.has_selected = 0;
    out->ctx.hover.ptr = NULL;
    out->ctx.hover.len = 0;
    out->ctx.has_hover = 0;
    out->ctx.raw = mv_val_invalid();

    if (buf == NULL || len == 0) return 0;
    mv_val root = mv_val_parse(buf, len);
    if (!mv_val_is_valid(root) || root.kind != MV_VAL_RECORD) return 0;

    out->root = root;
    out->input = mv_val_get(root, "input");
    out->state = mv_val_get(root, "state");
    out->ctx.state = out->state;

    mv_val ctx = mv_val_get(root, "context");
    out->ctx.raw = ctx;
    if (mv_val_is_valid(ctx)) {
        double w, h;
        if (mv_val_as_f64(mv_val_get(ctx, "width"), &w) && mv_isfinite(w) && w >= 1.0) {
            out->ctx.width = w;
        }
        if (mv_val_as_f64(mv_val_get(ctx, "height"), &h) && mv_isfinite(h) && h >= 1.0) {
            out->ctx.height = h;
        }
        mv_str_view theme_name;
        if (mv_val_as_str(mv_val_get(ctx, "theme"), &theme_name)) {
            out->ctx.theme.dark = mv_str_eq(theme_name, "dark") ? 1 : 0;
        }
        mv_val pal = mv_val_get(ctx, "palette");
        if (mv_val_is_valid(pal)) {
            mv__read_palette_color(pal, "ink",     &out->ctx.theme.ink);
            mv__read_palette_color(pal, "ink2",    &out->ctx.theme.ink2);
            mv__read_palette_color(pal, "ink3",    &out->ctx.theme.ink3);
            mv__read_palette_color(pal, "paper",   &out->ctx.theme.paper);
            mv__read_palette_color(pal, "surface", &out->ctx.theme.surface);
            mv__read_palette_color(pal, "line",    &out->ctx.theme.line);
            mv__read_palette_color(pal, "accent",  &out->ctx.theme.accent);
            mv__read_palette_color(pal, "changed", &out->ctx.theme.changed);
            mv__read_palette_color(pal, "good",    &out->ctx.theme.good);
            mv__read_palette_color(pal, "bad",     &out->ctx.theme.bad);
            mv__read_palette_list(pal, "series", out->ctx.theme.series, &out->ctx.theme.series_len);
            mv__read_palette_list(pal, "heat",   out->ctx.theme.heat,   &out->ctx.theme.heat_len);
        }
        out->ctx.previous     = mv_val_get(ctx, "previous");
        out->ctx.paths        = mv_val_get(ctx, "paths");
        out->ctx.path_offsets = mv_val_get(ctx, "path_offsets");
        out->ctx.zones        = mv_val_get(ctx, "zones");
    }

    if (mv_val_is_valid(out->state)) {
        double sh;
        if (mv_val_as_f64(mv_val_get(out->state, "height"), &sh) && mv_isfinite(sh) && sh >= 1.0) {
            out->ctx.height = sh;
        }
        out->ctx.controls = mv_val_get(out->state, "controls");
        if (mv_val_as_str(mv_val_get(out->state, "selected"), &out->ctx.selected)) {
            out->ctx.has_selected = 1;
        }
        if (mv_val_as_str(mv_val_get(out->state, "hover"), &out->ctx.hover)) {
            out->ctx.has_hover = 1;
        }
    }
    return 1;
}

static inline int mv_parse_message(mv_message *out) {
    return mv_parse_message_bytes(mv__input_buf, mv__input_len, out);
}

static inline int mv_context_is_selected(const mv_context *ctx, const char *path) {
    return ctx->has_selected && mv_str_eq(ctx->selected, path);
}

static inline int mv_context_is_hovered(const mv_context *ctx, const char *path) {
    return ctx->has_hover && mv_str_eq(ctx->hover, path);
}

/* -------------------------------------------------------------------------
 * Look / Styling & Text options
 * ------------------------------------------------------------------------- */

typedef enum {
    MV_MEANING_NONE  = 0,
    MV_MEANING_SHOWS = 1,
    MV_MEANING_TIME  = 2
} mv_meaning_kind;

typedef struct {
    int has_fill;
    uint32_t fill;
    int has_stroke;
    uint32_t stroke;
    int has_stroke_width;
    double stroke_width;
    const double *dash;
    uint32_t dash_len;
    int has_opacity;
    double opacity;
    const char *tooltip;
    uint32_t tooltip_len;
    uint8_t tooltip_has_len;
    uint8_t meaning_kind;
    const char *shows;
    uint32_t shows_len;
    uint8_t shows_has_len;
    mv_i128 time_start;
    mv_i128 time_end;
} mv_look;

static inline mv_look mv_look_default(void) {
    mv_look l;
    l.has_fill = 0;
    l.fill = 0;
    l.has_stroke = 0;
    l.stroke = 0;
    l.has_stroke_width = 0;
    l.stroke_width = 1.0;
    l.dash = NULL;
    l.dash_len = 0;
    l.has_opacity = 0;
    l.opacity = 1.0;
    l.tooltip = NULL;
    l.tooltip_len = 0;
    l.tooltip_has_len = 0;
    l.meaning_kind = MV_MEANING_NONE;
    l.shows = NULL;
    l.shows_len = 0;
    l.shows_has_len = 0;
    l.time_start.lo = 0;
    l.time_start.hi = 0;
    l.time_end.lo = 0;
    l.time_end.hi = 0;
    return l;
}

static inline mv_look mv_look_fill(uint32_t color) {
    mv_look l = mv_look_default();
    l.has_fill = 1;
    l.fill = color;
    return l;
}

static inline mv_look mv_look_fill_rgba(mv_rgba_color c) {
    mv_look l = mv_look_default();
    l.has_fill = 1;
    l.fill = c.color;
    l.has_opacity = 1;
    l.opacity = c.opacity;
    return l;
}

static inline mv_look mv_look_stroke(uint32_t color, double width) {
    mv_look l = mv_look_default();
    l.has_stroke = 1;
    l.stroke = color;
    l.has_stroke_width = 1;
    l.stroke_width = width;
    return l;
}

static inline mv_look mv_look_with_fill(mv_look l, uint32_t color) {
    l.has_fill = 1;
    l.fill = color;
    return l;
}

static inline mv_look mv_look_with_stroke(mv_look l, uint32_t color, double width) {
    l.has_stroke = 1;
    l.stroke = color;
    l.has_stroke_width = 1;
    l.stroke_width = width;
    return l;
}

static inline mv_look mv_look_with_dash(mv_look l, const double *dash, uint32_t len) {
    l.dash = dash;
    l.dash_len = len;
    return l;
}

static inline mv_look mv_look_with_opacity(mv_look l, double opacity) {
    l.has_opacity = 1;
    l.opacity = opacity;
    return l;
}

static inline mv_look mv_look_with_tooltip_n(mv_look l, const char *text, uint32_t len) {
    l.tooltip = text;
    l.tooltip_len = len;
    l.tooltip_has_len = 1;
    return l;
}

static inline mv_look mv_look_with_tooltip(mv_look l, const char *text) {
    return mv_look_with_tooltip_n(l, text, mv_strlen(text));
}

static inline mv_look mv_look_with_shows_n(mv_look l, const char *path, uint32_t len) {
    l.meaning_kind = MV_MEANING_SHOWS;
    l.shows = path;
    l.shows_len = len;
    l.shows_has_len = 1;
    return l;
}

static inline mv_look mv_look_with_shows(mv_look l, const char *path) {
    return mv_look_with_shows_n(l, path, mv_strlen(path));
}

static inline mv_look mv_look_with_time(mv_look l, mv_i128 start_ns, mv_i128 end_ns) {
    l.meaning_kind = MV_MEANING_TIME;
    l.time_start = start_ns;
    l.time_end = end_ns;
    return l;
}

static inline mv_look mv_look_with_time_i64(mv_look l, int64_t start_ns, int64_t end_ns) {
    return mv_look_with_time(l, mv_i128_from_i64(start_ns), mv_i128_from_i64(end_ns));
}

typedef enum {
    MV_ANCHOR_LEFT            = 0, /* start, middle baseline */
    MV_ANCHOR_CENTER          = 1, /* middle, middle baseline */
    MV_ANCHOR_RIGHT           = 2, /* end, middle baseline */
    MV_ANCHOR_BASELINE_LEFT   = 3, /* start, alphabetic baseline */
    MV_ANCHOR_BASELINE_CENTER = 4, /* middle, alphabetic baseline */
    MV_ANCHOR_BASELINE_RIGHT  = 5  /* end, alphabetic baseline */
} mv_anchor;

typedef struct {
    double size;       /* 0.0 -> default (12.0) */
    uint16_t weight;   /* 0 -> default, 1..=1000 */
    mv_anchor anchor;
    int mono;          /* 0 = sans, 1 = monospace */
} mv_text_opts;

static inline mv_text_opts mv_text_opts_default(void) {
    mv_text_opts o;
    o.size = 12.0;
    o.weight = 0;
    o.anchor = MV_ANCHOR_LEFT;
    o.mono = 0;
    return o;
}

/* -------------------------------------------------------------------------
 * SVG Path Step Builder
 * ------------------------------------------------------------------------- */

typedef struct {
    mv_buf buf;
    double cur_x;
    double cur_y;
    int has_cur;
} mv_path_builder;

static inline void mv_path_init(mv_path_builder *p) {
    mv_buf_init(&p->buf);
    p->cur_x = 0.0;
    p->cur_y = 0.0;
    p->has_cur = 0;
}

static inline void mv_path_move(mv_path_builder *p, double x, double y) {
    mv_buf_u8(&p->buf, 'M');
    mv_buf_fmt_f64(&p->buf, x, 4u);
    mv_buf_u8(&p->buf, ' ');
    mv_buf_fmt_f64(&p->buf, y, 4u);
    p->cur_x = x;
    p->cur_y = y;
    p->has_cur = 1;
}

static inline void mv_path_line(mv_path_builder *p, double x, double y) {
    mv_buf_u8(&p->buf, 'L');
    mv_buf_fmt_f64(&p->buf, x, 4u);
    mv_buf_u8(&p->buf, ' ');
    mv_buf_fmt_f64(&p->buf, y, 4u);
    p->cur_x = x;
    p->cur_y = y;
    p->has_cur = 1;
}

static inline void mv_path_curve(mv_path_builder *p,
                                 double x1, double y1,
                                 double x2, double y2,
                                 double x, double y) {
    mv_buf_u8(&p->buf, 'C');
    mv_buf_fmt_f64(&p->buf, x1, 4u);
    mv_buf_u8(&p->buf, ' ');
    mv_buf_fmt_f64(&p->buf, y1, 4u);
    mv_buf_u8(&p->buf, ' ');
    mv_buf_fmt_f64(&p->buf, x2, 4u);
    mv_buf_u8(&p->buf, ' ');
    mv_buf_fmt_f64(&p->buf, y2, 4u);
    mv_buf_u8(&p->buf, ' ');
    mv_buf_fmt_f64(&p->buf, x, 4u);
    mv_buf_u8(&p->buf, ' ');
    mv_buf_fmt_f64(&p->buf, y, 4u);
    p->cur_x = x;
    p->cur_y = y;
    p->has_cur = 1;
}

static inline void mv_path_arc(mv_path_builder *p, double cx, double cy, double turn_rad) {
    double fx = p->has_cur ? p->cur_x : cx;
    double fy = p->has_cur ? p->cur_y : cy;
    double dx = fx - cx;
    double dy = fy - cy;
    double radius = mv_hypot(dx, dy);
    int cw = turn_rad > 0.0 ? 1 : 0;
    const double parts[2] = { 0.5, 1.0 };
    for (int i = 0; i < 2; i++) {
        double s, c;
        mv_sincos(turn_rad * parts[i], &s, &c);
        double tx = cx + dx * c - dy * s;
        double ty = cy + dx * s + dy * c;
        mv_buf_u8(&p->buf, 'A');
        mv_buf_fmt_f64(&p->buf, radius, 4u);
        mv_buf_u8(&p->buf, ' ');
        mv_buf_fmt_f64(&p->buf, radius, 4u);
        mv_buf_cstr(&p->buf, " 0 0 ");
        mv_buf_u8(&p->buf, cw ? '1' : '0');
        mv_buf_u8(&p->buf, ' ');
        mv_buf_fmt_f64(&p->buf, tx, 4u);
        mv_buf_u8(&p->buf, ' ');
        mv_buf_fmt_f64(&p->buf, ty, 4u);
        p->cur_x = tx;
        p->cur_y = ty;
        p->has_cur = 1;
    }
}

static inline void mv_path_close(mv_path_builder *p) {
    mv_buf_u8(&p->buf, 'Z');
}

/* -------------------------------------------------------------------------
 * Controls & Drawing Encoder with Deferred mark_count Patching
 * ------------------------------------------------------------------------- */

typedef struct {
    uint8_t kind; /* 0 = slider, 1 = toggle, 2 = choice */
    const char *name;
    uint32_t name_len;
    double least;
    double most;
    double now_f64;
    uint8_t now_bool;
    uint32_t now_choice;
    const char *const *options;
    uint32_t option_count;
} mv__control;

typedef struct {
    uint32_t count_off;
    uint32_t count;
} mv__group_frame;

typedef struct {
    mv_buf body;
    mv__group_frame stack[MV_MAX_DEPTH + 2u];
    uint32_t depth;
    mv__control controls[MV_MAX_CONTROLS];
    uint32_t control_count;
    const char *err_msg;
    uint32_t err_len;
} mv_drawing;

static inline void mv_drawing_init(mv_drawing *d) {
    mv_buf_init(&d->body);
    d->depth = 0;
    d->control_count = 0;
    d->err_msg = NULL;
    d->err_len = 0;
}

static inline mv_drawing mv_drawing_new(void) {
    mv_drawing d;
    mv_drawing_init(&d);
    return d;
}

static inline void mv__set_err(mv_drawing *d, const char *msg) {
    if (d->err_msg == NULL) {
        d->err_msg = msg;
        d->err_len = mv_strlen(msg);
    }
}

static inline int mv__control_equal(const mv__control *a, const mv__control *b) {
    if (a->kind != b->kind) return 0;
    if (a->kind == 0) {
        return a->least == b->least && a->most == b->most && a->now_f64 == b->now_f64;
    }
    if (a->kind == 1) return a->now_bool == b->now_bool;
    if (a->now_choice != b->now_choice || a->option_count != b->option_count) return 0;
    for (uint32_t i = 0; i < a->option_count; i++) {
        if (!mv_str_eq(mv_str_from_cstr(a->options[i]), b->options[i])) return 0;
    }
    return 1;
}

static inline void mv__register_control(mv_drawing *d, mv__control ctrl) {
    for (uint32_t i = 0; i < d->control_count; i++) {
        mv_str_view existing = { d->controls[i].name, d->controls[i].name_len };
        if (mv_str_eq_n(existing, ctrl.name, ctrl.name_len)) {
            if (!mv__control_equal(&d->controls[i], &ctrl)) {
                mv__set_err(d, "two different controls share the same name");
            }
            return;
        }
    }
    if (d->control_count >= MV_MAX_CONTROLS) {
        mv__set_err(d, "too many controls");
        return;
    }
    d->controls[d->control_count++] = ctrl;
}

static inline double mv_slider(mv_drawing *d, const mv_context *ctx,
                               const char *name, double least, double most, double start) {
    if (!mv_isfinite(least) || !mv_isfinite(most) || !mv_isfinite(start)
        || !(least <= start && start <= most)) {
        mv__set_err(d, "invalid slider range or start value");
        return start;
    }
    double now = start;
    if (ctx != NULL && mv_val_is_valid(ctx->controls)) {
        double held;
        if (mv_val_as_f64(mv_val_get(ctx->controls, name), &held) && mv_isfinite(held)) {
            now = held;
        }
    }
    now = mv_clamp(now, least, most);
    if (least < most) {
        mv__control ctrl;
        ctrl.kind = 0;
        ctrl.name = name;
        ctrl.name_len = mv_strlen(name);
        ctrl.least = least;
        ctrl.most = most;
        ctrl.now_f64 = now;
        ctrl.now_bool = 0;
        ctrl.now_choice = 0;
        ctrl.options = NULL;
        ctrl.option_count = 0;
        mv__register_control(d, ctrl);
    }
    return now;
}

static inline int mv_toggle(mv_drawing *d, const mv_context *ctx,
                            const char *name, int start) {
    int now = start ? 1 : 0;
    if (ctx != NULL && mv_val_is_valid(ctx->controls)) {
        int held;
        if (mv_val_as_bool(mv_val_get(ctx->controls, name), &held)) {
            now = held ? 1 : 0;
        }
    }
    mv__control ctrl;
    ctrl.kind = 1;
    ctrl.name = name;
    ctrl.name_len = mv_strlen(name);
    ctrl.least = 0.0;
    ctrl.most = 0.0;
    ctrl.now_f64 = 0.0;
    ctrl.now_bool = (uint8_t)now;
    ctrl.now_choice = 0;
    ctrl.options = NULL;
    ctrl.option_count = 0;
    mv__register_control(d, ctrl);
    return now;
}

static inline uint32_t mv_choice(mv_drawing *d, const mv_context *ctx,
                                 const char *name,
                                 const char *const *options, uint32_t option_count) {
    if (options == NULL || option_count == 0 || option_count > MV_MAX_CHOICES) {
        mv__set_err(d, "choice control must have 1 to 32 options");
        return 0;
    }
    uint32_t now = 0;
    if (ctx != NULL && mv_val_is_valid(ctx->controls)) {
        mv_str_view held;
        if (mv_val_as_str(mv_val_get(ctx->controls, name), &held)) {
            for (uint32_t i = 0; i < option_count; i++) {
                if (mv_str_eq(held, options[i])) {
                    now = i;
                    break;
                }
            }
        }
    }
    mv__control ctrl;
    ctrl.kind = 2;
    ctrl.name = name;
    ctrl.name_len = mv_strlen(name);
    ctrl.least = 0.0;
    ctrl.most = 0.0;
    ctrl.now_f64 = 0.0;
    ctrl.now_bool = 0;
    ctrl.now_choice = now;
    ctrl.options = options;
    ctrl.option_count = option_count;
    mv__register_control(d, ctrl);
    return now;
}

static inline void mv_begin_drawing_n(mv_drawing *d, double width, double height,
                                      const char *caption, uint32_t caption_len) {
    mv_buf_init(&d->body);
    d->depth = 0;
    mv_buf_u8(&d->body, 0u); /* tag = Drawing */
    mv_buf_f64(&d->body, width);
    mv_buf_f64(&d->body, height);
    if (caption != NULL) {
        mv_buf_u8(&d->body, 1u);
        mv_buf_str_n(&d->body, caption, caption_len);
    } else {
        mv_buf_u8(&d->body, 0u);
    }
    uint32_t count_off = d->body.len;
    mv_buf_u32(&d->body, 0u); /* patched in mv_finish */
    d->stack[0].count_off = count_off;
    d->stack[0].count = 0;
    d->depth = 1u;
}

static inline void mv_begin_drawing(mv_drawing *d, double width, double height,
                                    const char *caption) {
    mv_begin_drawing_n(d, width, height, caption, caption ? mv_strlen(caption) : 0u);
}

static inline void mv__write_look(mv_buf *b, mv_look look, int is_closed_shape) {
    int seen = look.has_fill || look.has_stroke;
    int is_time = (look.meaning_kind == MV_MEANING_TIME);
    uint32_t shows_len = (look.shows != NULL)
        ? (look.shows_has_len ? look.shows_len : mv_strlen(look.shows))
        : 0u;
    int is_invisible_row_hit = !seen
        && look.meaning_kind == MV_MEANING_SHOWS
        && look.shows != NULL
        && mv_str_starts_with(look.shows, shows_len, "rows[");

    /* Fill */
    if (look.has_fill) {
        mv_buf_u8(b, 1u);
        mv_buf_u32(b, look.fill);
    } else if (is_closed_shape && !is_time && !is_invisible_row_hit) {
        mv_buf_u8(b, 1u);
        mv_buf_u32(b, seen ? MV_COLOR_NONE : MV_COLOR_TRANSPARENT);
    } else {
        mv_buf_u8(b, 0u);
    }

    /* Stroke */
    if (look.has_stroke) {
        mv_buf_u8(b, 1u);
        mv_buf_u32(b, look.stroke);
    } else {
        mv_buf_u8(b, 0u);
    }

    /* Stroke width (omit when default 1.0, matching Rust SDK) */
    if (look.has_stroke && look.has_stroke_width && look.stroke_width != 1.0) {
        mv_buf_u8(b, 1u);
        mv_buf_f64(b, look.stroke_width);
    } else {
        mv_buf_u8(b, 0u);
    }

    /* Opacity */
    if (look.has_opacity) {
        mv_buf_u8(b, 1u);
        mv_buf_f64(b, look.opacity);
    } else {
        mv_buf_u8(b, 0u);
    }

    /* Dash array */
    if (look.has_stroke && look.dash != NULL && look.dash_len > 0) {
        mv_buf_u32(b, look.dash_len);
        for (uint32_t i = 0; i < look.dash_len; i++) {
            mv_buf_f64(b, look.dash[i]);
        }
    } else {
        mv_buf_u32(b, 0u);
    }

    /* Tooltip */
    if (look.tooltip != NULL) {
        uint32_t tlen = look.tooltip_has_len ? look.tooltip_len : mv_strlen(look.tooltip);
        mv_buf_u8(b, 1u);
        mv_buf_str_n(b, look.tooltip, tlen);
    } else {
        mv_buf_u8(b, 0u);
    }

    /* Meaning */
    if (look.meaning_kind == MV_MEANING_SHOWS && look.shows != NULL && shows_len > 0) {
        mv_buf_u8(b, 1u);
        mv_buf_str_n(b, look.shows, shows_len);
    } else if (look.meaning_kind == MV_MEANING_TIME) {
        mv_buf_u8(b, 2u);
        mv_buf_i128(b, look.time_start);
        mv_buf_i128(b, look.time_end);
    } else {
        mv_buf_u8(b, 0u);
    }
}

static inline void mv__bump(mv_drawing *d) {
    if (d->depth == 0) {
        mv__set_err(d, "shape added before mv_begin_drawing");
        return;
    }
    d->stack[d->depth - 1u].count++;
}

/* Shape 0: Rect */
static inline void mv_rect(mv_drawing *d,
                           double x, double y, double width, double height, double radius,
                           mv_look look) {
    if (d->depth == 0) { mv__set_err(d, "shape added before mv_begin_drawing"); return; }
    mv__write_look(&d->body, look, 1);
    mv_buf_u8(&d->body, 0u);
    mv_buf_f64(&d->body, x);
    mv_buf_f64(&d->body, y);
    mv_buf_f64(&d->body, width);
    mv_buf_f64(&d->body, height);
    mv_buf_f64(&d->body, radius);
    mv__bump(d);
}

static inline void mv_rect_time(mv_drawing *d,
                                double x, double y, double width, double height,
                                mv_i128 start_ns, mv_i128 end_ns) {
    mv_rect(d, x, y, width, height, 0.0, mv_look_with_time(mv_look_default(), start_ns, end_ns));
}

/* Shape 1: Circle / Dot */
static inline void mv_circle(mv_drawing *d, double cx, double cy, double r, mv_look look) {
    if (d->depth == 0) { mv__set_err(d, "shape added before mv_begin_drawing"); return; }
    mv__write_look(&d->body, look, 1);
    mv_buf_u8(&d->body, 1u);
    mv_buf_f64(&d->body, cx);
    mv_buf_f64(&d->body, cy);
    mv_buf_f64(&d->body, r);
    mv__bump(d);
}

static inline void mv_dot(mv_drawing *d, double x, double y, double size, mv_look look) {
    mv_circle(d, x, y, size * 0.5, look);
}

/* Shape 4: Polygon (declared before arrow helper) */
static inline void mv_polygon(mv_drawing *d,
                              const double *xy, uint32_t point_count,
                              mv_look look) {
    if (d->depth == 0) { mv__set_err(d, "shape added before mv_begin_drawing"); return; }
    if (xy == NULL || point_count < 3u) {
        mv__set_err(d, "polygon requires at least 3 points");
        return;
    }
    mv__write_look(&d->body, look, 1);
    mv_buf_u8(&d->body, 4u);
    uint32_t coords = point_count * 2u;
    mv_buf_u32(&d->body, coords);
    for (uint32_t i = 0; i < coords; i++) {
        mv_buf_f64(&d->body, xy[i]);
    }
    mv__bump(d);
}

static inline void mv__emit_arrowhead(mv_drawing *d,
                                      double fx, double fy, double tx, double ty,
                                      mv_look look) {
    if (!look.has_stroke) return;
    double sw = look.has_stroke_width ? look.stroke_width : 1.0;
    double dx = tx - fx;
    double dy = ty - fy;
    double len = mv_hypot(dx, dy);
    if (len < 1e-9) len = 1e-9;
    double ux = dx / len;
    double uy = dy / len;
    double size = 4.0 + sw * 2.0;
    double bx = tx - ux * size;
    double by = ty - uy * size;
    double half = size * 0.5;
    double tri[6] = {
        tx, ty,
        bx - uy * half, by + ux * half,
        bx + uy * half, by - ux * half
    };
    mv_look head_look = mv_look_fill(look.stroke);
    if (look.has_opacity) {
        head_look = mv_look_with_opacity(head_look, look.opacity);
    }
    mv_polygon(d, tri, 3u, head_look);
}

/* Shape 2: Line (2-point) */
static inline void mv_line(mv_drawing *d,
                           double x1, double y1, double x2, double y2,
                           mv_look look) {
    if (d->depth == 0) { mv__set_err(d, "shape added before mv_begin_drawing"); return; }
    mv__write_look(&d->body, look, 0);
    mv_buf_u8(&d->body, 2u);
    mv_buf_f64(&d->body, x1);
    mv_buf_f64(&d->body, y1);
    mv_buf_f64(&d->body, x2);
    mv_buf_f64(&d->body, y2);
    mv__bump(d);
}

static inline void mv_line_arrow(mv_drawing *d,
                                 double x1, double y1, double x2, double y2,
                                 mv_look look) {
    mv__emit_arrowhead(d, x1, y1, x2, y2, look);
    mv_line(d, x1, y1, x2, y2, look);
}

/* Shape 3: Polyline (emits Line tag=2 when point_count==2, matching Rust SDK) */
static inline void mv_polyline(mv_drawing *d,
                               const double *xy, uint32_t point_count,
                               mv_look look) {
    if (d->depth == 0) { mv__set_err(d, "shape added before mv_begin_drawing"); return; }
    if (xy == NULL || point_count < 2u) {
        mv__set_err(d, "polyline requires at least 2 points");
        return;
    }
    if (point_count == 2u) {
        mv_line(d, xy[0], xy[1], xy[2], xy[3], look);
        return;
    }
    mv__write_look(&d->body, look, 0);
    mv_buf_u8(&d->body, 3u);
    uint32_t coords = point_count * 2u;
    mv_buf_u32(&d->body, coords);
    for (uint32_t i = 0; i < coords; i++) {
        mv_buf_f64(&d->body, xy[i]);
    }
    mv__bump(d);
}

static inline void mv_polyline_arrow(mv_drawing *d,
                                     const double *xy, uint32_t point_count,
                                     mv_look look) {
    if (xy != NULL && point_count >= 2u) {
        uint32_t last = (point_count - 1u) * 2u;
        mv__emit_arrowhead(d, xy[last - 2u], xy[last - 1u], xy[last], xy[last + 1u], look);
    }
    mv_polyline(d, xy, point_count, look);
}

/* Shape 5: Path (raw SVG d or mv_path_builder) */
static inline void mv_path_raw_n(mv_drawing *d, const char *svg_d, uint32_t len, mv_look look) {
    if (d->depth == 0) { mv__set_err(d, "shape added before mv_begin_drawing"); return; }
    mv__write_look(&d->body, look, 1);
    mv_buf_u8(&d->body, 5u);
    mv_buf_str_n(&d->body, svg_d, len);
    mv__bump(d);
}

static inline void mv_path_raw(mv_drawing *d, const char *svg_d, mv_look look) {
    mv_path_raw_n(d, svg_d, mv_strlen(svg_d), look);
}

static inline void mv_path(mv_drawing *d, const mv_path_builder *pb, mv_look look) {
    mv_path_raw_n(d, (const char *)pb->buf.data, pb->buf.len, look);
}

/* Shape 6: Text */
static inline void mv_text_n(mv_drawing *d,
                             double x, double y,
                             const char *text, uint32_t len,
                             mv_text_opts opts, mv_look look) {
    if (d->depth == 0) { mv__set_err(d, "shape added before mv_begin_drawing"); return; }
    mv__write_look(&d->body, look, 0);
    mv_buf_u8(&d->body, 6u);
    mv_buf_f64(&d->body, x);
    mv_buf_f64(&d->body, y);
    mv_buf_str_n(&d->body, text, len);
    mv_buf_f64(&d->body, opts.size);
    mv_buf_u32(&d->body, (uint32_t)opts.weight);
    uint8_t anchor_code = 0;
    uint8_t middle_baseline = 0;
    switch (opts.anchor) {
        case MV_ANCHOR_LEFT:            anchor_code = 0; middle_baseline = 1; break;
        case MV_ANCHOR_CENTER:          anchor_code = 1; middle_baseline = 1; break;
        case MV_ANCHOR_RIGHT:           anchor_code = 2; middle_baseline = 1; break;
        case MV_ANCHOR_BASELINE_LEFT:   anchor_code = 0; middle_baseline = 0; break;
        case MV_ANCHOR_BASELINE_CENTER: anchor_code = 1; middle_baseline = 0; break;
        case MV_ANCHOR_BASELINE_RIGHT:  anchor_code = 2; middle_baseline = 0; break;
    }
    uint8_t flags = (uint8_t)((opts.mono ? 1u : 0u)
                              | ((anchor_code & 3u) << 1)
                              | (middle_baseline ? 8u : 0u));
    mv_buf_u8(&d->body, flags);
    mv__bump(d);
}

static inline void mv_text(mv_drawing *d,
                           double x, double y,
                           const char *text,
                           mv_text_opts opts, mv_look look) {
    mv_text_n(d, x, y, text, mv_strlen(text), opts, look);
}

/* Shape 7: Group (nested marks with deferred count patching) */
static inline void mv_begin_group(mv_drawing *d, double x, double y, mv_look look) {
    if (d->depth == 0) { mv__set_err(d, "group added before mv_begin_drawing"); return; }
    if (d->depth > MV_MAX_DEPTH) {
        mv__set_err(d, "groups nest deeper than 32");
        return;
    }
    mv__write_look(&d->body, look, 0);
    mv_buf_u8(&d->body, 7u);
    mv_buf_f64(&d->body, x);
    mv_buf_f64(&d->body, y);
    uint32_t count_off = d->body.len;
    mv_buf_u32(&d->body, 0u); /* patched in mv_end_group */
    d->stack[d->depth].count_off = count_off;
    d->stack[d->depth].count = 0;
    d->depth++;
}

static inline void mv_end_group(mv_drawing *d) {
    if (d->depth <= 1u) {
        mv__set_err(d, "mv_end_group without matching mv_begin_group");
        return;
    }
    d->depth--;
    mv__group_frame frame = d->stack[d->depth];
    mv_buf_patch_u32(&d->body, frame.count_off, frame.count);
    d->stack[d->depth - 1u].count++;
}

/* Shape 8: Image (RGBA pixel buffer + smooth flag) */
static inline void mv_image(mv_drawing *d,
                            double x, double y, double width, double height,
                            uint32_t columns, uint32_t rows, int smooth,
                            const uint8_t *rgba, uint32_t rgba_len,
                            mv_look look) {
    if (d->depth == 0) { mv__set_err(d, "shape added before mv_begin_drawing"); return; }
    mv__write_look(&d->body, look, 0);
    mv_buf_u8(&d->body, 8u);
    mv_buf_f64(&d->body, x);
    mv_buf_f64(&d->body, y);
    mv_buf_f64(&d->body, width);
    mv_buf_f64(&d->body, height);
    mv_buf_u32(&d->body, columns);
    mv_buf_u32(&d->body, rows);
    mv_buf_u8(&d->body, smooth ? 1u : 0u);
    mv_buf_bytes(&d->body, rgba, rgba_len);
    mv__bump(d);
}

/* -------------------------------------------------------------------------
 * Finalization (prepends tag=2 controls if declared, returns packed ptr|len)
 * ------------------------------------------------------------------------- */

static inline uint64_t mv__pack_buf(const mv_buf *b) {
    return ((uint64_t)(uintptr_t)b->data << 32) | (uint64_t)b->len;
}

static inline void mv__write_controls(mv_buf *out, const mv_drawing *d) {
    mv_buf_u8(out, 2u); /* tag = Controls */
    mv_buf_u32(out, d->control_count);
    for (uint32_t i = 0; i < d->control_count; i++) {
        const mv__control *c = &d->controls[i];
        mv_buf_str_n(out, c->name, c->name_len);
        mv_buf_u8(out, c->kind);
        if (c->kind == 0) {
            mv_buf_f64(out, c->least);
            mv_buf_f64(out, c->most);
            mv_buf_f64(out, c->now_f64);
        } else if (c->kind == 1) {
            mv_buf_u8(out, c->now_bool);
        } else {
            mv_buf_u32(out, c->now_choice);
            mv_buf_u32(out, c->option_count);
            for (uint32_t j = 0; j < c->option_count; j++) {
                mv_buf_str(out, c->options[j]);
            }
        }
    }
}

static inline uint64_t mv_finish_error_n(const mv_drawing *d, const char *msg, uint32_t len) {
    mv_buf out;
    mv_buf_init(&out);
    if (d != NULL && d->control_count > 0) {
        mv__write_controls(&out, d);
    }
    mv_buf_u8(&out, 1u); /* tag = Error */
    mv_buf_write(&out, msg, len);
    return mv__pack_buf(&out);
}

static inline uint64_t mv_finish_error(const mv_drawing *d, const char *msg) {
    return mv_finish_error_n(d, msg, mv_strlen(msg));
}

static inline uint64_t mv_error(const char *msg) {
    return mv_finish_error_n(NULL, msg, mv_strlen(msg));
}

static inline uint64_t mv_finish(mv_drawing *d) {
    if (d->err_msg != NULL) {
        return mv_finish_error_n(d, d->err_msg, d->err_len);
    }
    if (d->depth == 0) {
        return mv_finish_error(d, "mv_finish called without mv_begin_drawing");
    }
    if (d->depth != 1u) {
        return mv_finish_error(d, "unclosed group before mv_finish");
    }
    mv_buf_patch_u32(&d->body, d->stack[0].count_off, d->stack[0].count);
    if (d->control_count == 0) {
        return mv__pack_buf(&d->body);
    }
    mv_buf out;
    mv_buf_init(&out);
    mv__write_controls(&out, d);
    mv_buf_write(&out, d->body.data, d->body.len);
    return mv__pack_buf(&out);
}

#ifdef __cplusplus
}
#endif

#endif /* MICROSCOPE_VISUALIZER_H */
