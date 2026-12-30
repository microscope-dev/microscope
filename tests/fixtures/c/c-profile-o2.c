#define _GNU_SOURCE
#include <stdlib.h>
#include <string.h>
#include <time.h>

// --- deep ---
enum { DEEP_DEPTH = 200 };

volatile unsigned long deep_sink;

__attribute__((noinline)) void leaf(unsigned long iterations) {
    for (unsigned long i = 0; i < iterations; ++i) {
        deep_sink += i;
    }
}

__attribute__((noinline)) void deep(int depth, unsigned long iterations) {
    volatile char frame[64];
    frame[0] = (char)depth;
    if (depth > 0) {
        deep(depth - 1, iterations);
    } else {
        leaf(iterations);
    }
    deep_sink += (unsigned long)frame[0];
}

// --- vdso ---
volatile long vdso_sink;

__attribute__((noinline)) void read_clock(long reads) {
    struct timespec now;
    for (long i = 0; i < reads; ++i) {
        clock_gettime(CLOCK_MONOTONIC, &now);
        vdso_sink += now.tv_nsec;
    }
}

int main(int argc, char **argv) {
    if (argc < 2) {
        return 99;
    }
    const char *mode = argv[1];
    if (strcmp(mode, "deep") == 0) {
        unsigned long iterations = argc > 2 ? strtoul(argv[2], NULL, 10) : 1;
        deep(DEEP_DEPTH, iterations);
        return 0;
    }
    if (strcmp(mode, "vdso") == 0) {
        read_clock(argc > 2 ? atol(argv[2]) : 1);
        return 0;
    }
    return 99;
}
