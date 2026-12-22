// Programs in which a sample that mixes two moments shows calls nobody made.
#include <stdlib.h>
#include <string.h>

#define NOINLINE __attribute__((noinline))

// Eight siblings, none of which calls another. Each costs what its loop does.
#define SIBLING(name, rounds)                                    \
    NOINLINE unsigned name(unsigned x) {                         \
        for (int i = 0; i < rounds; i++) {                       \
            x = x * 1664525u + 1013904223u;                      \
            __asm__ volatile("" : "+r"(x));                      \
        }                                                        \
        return x;                                                \
    }
SIBLING(sibling_20, 20)
SIBLING(sibling_40, 40)
SIBLING(sibling_60, 60)
SIBLING(sibling_80, 80)
SIBLING(sibling_100, 100)
SIBLING(sibling_120, 120)
SIBLING(sibling_140, 140)
SIBLING(sibling_240, 240)

NOINLINE static unsigned siblings(long turns) {
    unsigned x = 1;
    for (long i = 0; i < turns; i++) {
        x = sibling_20(x);
        x = sibling_40(x);
        x = sibling_60(x);
        x = sibling_80(x);
        x = sibling_100(x);
        x = sibling_120(x);
        x = sibling_140(x);
        x = sibling_240(x);
    }
    return x;
}

// Two paths to a system call, with their own frame sizes and saved registers.
#define PATH(name, size, tag)                                                         \
    NOINLINE long name##_call(void) {                                                 \
        long result;                                                                  \
        __asm__ volatile("mov %1, %%rbx\n mov %1, %%r12\n mov $110, %%eax\n syscall\n" \
                         : "=&a"(result)                                              \
                         : "i"(tag)                                                   \
                         : "rbx", "r12", "rcx", "r11", "memory");                     \
        return result;                                                                \
    }                                                                                 \
    NOINLINE long name##_path(void) {                                                 \
        volatile char pad[size];                                                      \
        pad[0] = 1;                                                                   \
        return name##_call() + pad[0];                                                \
    }
#if defined(__x86_64__)
PATH(alpha, 512, 0xa1a1)
PATH(beta, 2048, 0xb2b2)

NOINLINE static unsigned paths(long turns) {
    long sum = 0;
    for (long i = 0; i < turns; i++) {
        sum += alpha_path();
        sum += beta_path();
    }
    return (unsigned)sum;
}
#endif

// A stack deeper than any copy of it.
NOINLINE static unsigned descend(int depth, long turns) {
    volatile char pad[1000];
    memset((char *)pad, depth, sizeof pad);
    unsigned x = depth ? descend(depth - 1, turns) : siblings(turns);
    return x + pad[7];
}

int main(int count, char **arguments) {
    if (count != 3)
        return 2;
    long turns = atol(arguments[2]);
    if (!strcmp(arguments[1], "siblings"))
        return siblings(turns) == 7;
    if (!strcmp(arguments[1], "deep"))
        return descend(80, turns) == 7;
#if defined(__x86_64__)
    if (!strcmp(arguments[1], "paths"))
        return paths(turns) == 7;
#endif
    return 2;
}
