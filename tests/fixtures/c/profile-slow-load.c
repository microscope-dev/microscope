// A slow load, a branch on it the processor cannot guess, and work behind the branch.
// "without" leaves the load out: the difference in run time is what slow_load costs.
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#define NOINLINE __attribute__((noinline))
enum { SIZE = 1 << 25 };
static uint32_t *table;

NOINLINE uint32_t slow_load(uint32_t at) { return table[at]; }

NOINLINE uint32_t work(uint32_t x) {
    for (int i = 0; i < 150; i++) {
        x = x * 1664525u + 1013904223u;
        __asm__ volatile("" : "+r"(x));
    }
    return x;
}

int main(int count, char **arguments) {
    if (count != 3)
        return 2;
    int with = !strcmp(arguments[1], "with");
    long turns = atol(arguments[2]);
    table = malloc(sizeof *table * SIZE);
    if (!table)
        return 2;
    for (uint32_t i = 0; i < SIZE; i++)
        table[i] = i * 2654435761u >> 7;
    uint32_t x = 1;
    for (long i = 0; i < turns; i++) {
        x = work(x + 1);
        if (with && slow_load(x % SIZE) & 1)
            x++;
    }
    return x == 7;
}
