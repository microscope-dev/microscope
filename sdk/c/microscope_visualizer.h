/* SPDX-License-Identifier: MIT OR Apache-2.0 */
/* Freestanding C SDK for Microscope Wasm visualizers (microscope_visual_v1).
 *
 * Compile with:
 *   zig cc --target=wasm32-freestanding -Os -nostdlib \
 *     -Wl,--no-entry -Wl,--export-dynamic -Wl,-z,stack-size=65536 \
 *     -Isdk/c my_viz.c -o my_viz.wasm
 */
#ifndef MICROSCOPE_VISUALIZER_H
#define MICROSCOPE_VISUALIZER_H

#include <stddef.h>
#include <stdint.h>

#define MICROSCOPE_VISUALIZERS(names_literal)                                           \
    __asm__(".section .custom_section.microscope.visualizers,\"\",@\n"                  \
            ".ascii \"" names_literal "\\n\"\n"                                         \
            ".text\n");

#ifndef MICROSCOPE_VISUAL_INPUT_CAP
#define MICROSCOPE_VISUAL_INPUT_CAP (256 * 1024)
#endif
#ifndef MICROSCOPE_VISUAL_OUTPUT_CAP
#define MICROSCOPE_VISUAL_OUTPUT_CAP (256 * 1024)
#endif

static uint8_t microscope_vis_input_buf[MICROSCOPE_VISUAL_INPUT_CAP];
static uint32_t microscope_vis_input_len = 0;
static uint8_t microscope_vis_output_buf[MICROSCOPE_VISUAL_OUTPUT_CAP];

__attribute__((export_name("reserve")))
uint32_t reserve(uint32_t bytes) {
    if (bytes > MICROSCOPE_VISUAL_INPUT_CAP) {
        __builtin_trap();
    }
    microscope_vis_input_len = bytes;
    return (uint32_t)(uintptr_t)microscope_vis_input_buf;
}

typedef struct {
    uint8_t *buf;
    uint32_t cap;
    uint32_t len;
    int overflow;
} mv_writer;

static inline void mv_writer_init(mv_writer *w) {
    w->buf = microscope_vis_output_buf;
    w->cap = MICROSCOPE_VISUAL_OUTPUT_CAP;
    w->len = 0;
    w->overflow = 0;
}

static inline void mv_write_bytes(mv_writer *w, const void *src, uint32_t n) {
    if (w->overflow || n > w->cap - w->len) {
        w->overflow = 1;
        return;
    }
    const uint8_t *p = (const uint8_t *)src;
    for (uint32_t i = 0; i < n; i++) {
        w->buf[w->len++] = p[i];
    }
}

static inline void mv_u8(mv_writer *w, uint8_t v) { mv_write_bytes(w, &v, 1); }
static inline void mv_u32(mv_writer *w, uint32_t v) { mv_write_bytes(w, &v, 4); }
static inline void mv_f64(mv_writer *w, double v) { mv_write_bytes(w, &v, 8); }

static inline uint32_t mv_strlen(const char *s) {
    uint32_t n = 0;
    while (s[n] != '\0') n++;
    return n;
}

static inline void mv_str(mv_writer *w, const char *s) {
    uint32_t n = mv_strlen(s);
    mv_u32(w, n);
    mv_write_bytes(w, s, n);
}

static inline uint32_t mv_rgb(uint8_t r, uint8_t g, uint8_t b) {
    return ((uint32_t)r << 16) | ((uint32_t)g << 8) | (uint32_t)b;
}

static inline uint64_t mv_finish(const mv_writer *w) {
    if (w->overflow) {
        static const char msg[] = "\x01output buffer overflow";
        return ((uint64_t)(uintptr_t)msg << 32) | (uint64_t)(sizeof(msg) - 1);
    }
    return ((uint64_t)(uintptr_t)w->buf << 32) | (uint64_t)w->len;
}

static inline uint64_t mv_error(mv_writer *w, const char *msg) {
    mv_writer_init(w);
    mv_u8(w, 1);
    mv_write_bytes(w, msg, mv_strlen(msg));
    return mv_finish(w);
}

static inline void mv_begin_drawing(
    mv_writer *w,
    double width,
    double height,
    const char *caption,
    uint32_t mark_count
) {
    mv_writer_init(w);
    mv_u8(w, 0);
    mv_f64(w, width);
    mv_f64(w, height);
    if (caption != NULL) {
        mv_u8(w, 1);
        mv_str(w, caption);
    } else {
        mv_u8(w, 0);
    }
    mv_u32(w, mark_count);
}

static inline void mv_rect(
    mv_writer *w,
    double x,
    double y,
    double width,
    double height,
    double radius,
    uint32_t fill_rgb,
    const char *tooltip,
    const char *shows
) {
    mv_u8(w, 1); mv_u32(w, fill_rgb); /* fill */
    mv_u8(w, 0);                      /* no stroke */
    mv_u8(w, 0);                      /* no stroke_width */
    mv_u8(w, 0);                      /* no opacity */
    mv_u32(w, 0);                     /* no dash */
    if (tooltip != NULL) { mv_u8(w, 1); mv_str(w, tooltip); } else { mv_u8(w, 0); }
    if (shows != NULL) { mv_u8(w, 1); mv_str(w, shows); } else { mv_u8(w, 0); }
    mv_u8(w, 0);                      /* shape = Rect */
    mv_f64(w, x);
    mv_f64(w, y);
    mv_f64(w, width);
    mv_f64(w, height);
    mv_f64(w, radius);
}

static inline void mv_circle(
    mv_writer *w,
    double x,
    double y,
    double r,
    uint32_t fill_rgb,
    const char *tooltip,
    const char *shows
) {
    mv_u8(w, 1); mv_u32(w, fill_rgb);
    mv_u8(w, 0);
    mv_u8(w, 0);
    mv_u8(w, 0);
    mv_u32(w, 0);
    if (tooltip != NULL) { mv_u8(w, 1); mv_str(w, tooltip); } else { mv_u8(w, 0); }
    if (shows != NULL) { mv_u8(w, 1); mv_str(w, shows); } else { mv_u8(w, 0); }
    mv_u8(w, 1); /* shape = Circle */
    mv_f64(w, x);
    mv_f64(w, y);
    mv_f64(w, r);
}

static inline void mv_text(
    mv_writer *w,
    double x,
    double y,
    const char *text,
    double size,
    uint32_t fill_rgb
) {
    mv_u8(w, 1); mv_u32(w, fill_rgb);
    mv_u8(w, 0);
    mv_u8(w, 0);
    mv_u8(w, 0);
    mv_u32(w, 0);
    mv_u8(w, 0); /* no tooltip */
    mv_u8(w, 0); /* no meaning */
    mv_u8(w, 6); /* shape = Text */
    mv_f64(w, x);
    mv_f64(w, y);
    mv_str(w, text);
    mv_f64(w, size);
    mv_u32(w, 0); /* default weight */
    mv_u8(w, 8);  /* middle baseline, start anchor, sans */
}

/* Minimal tagged-value reader for inspecting input records/numbers in C. */
typedef struct {
    const uint8_t *buf;
    uint32_t len;
    uint32_t at;
} mv_reader;

static inline mv_reader mv_input(void) {
    mv_reader r = { microscope_vis_input_buf, microscope_vis_input_len, 0 };
    return r;
}

static inline int mv_read_u8(mv_reader *r, uint8_t *out) {
    if (r->at >= r->len) return 0;
    *out = r->buf[r->at++];
    return 1;
}

static inline int mv_read_u32(mv_reader *r, uint32_t *out) {
    if (r->len - r->at < 4) return 0;
    *out = (uint32_t)r->buf[r->at]
         | ((uint32_t)r->buf[r->at + 1] << 8)
         | ((uint32_t)r->buf[r->at + 2] << 16)
         | ((uint32_t)r->buf[r->at + 3] << 24);
    r->at += 4;
    return 1;
}

static inline int mv_read_f64(mv_reader *r, double *out) {
    if (r->len - r->at < 8) return 0;
    union { uint8_t b[8]; double d; } u;
    for (int i = 0; i < 8; i++) u.b[i] = r->buf[r->at++];
    *out = u.d;
    return 1;
}

#endif /* MICROSCOPE_VISUALIZER_H */
